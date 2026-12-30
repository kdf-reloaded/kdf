//! CRD ch.51 R50A tests T26, T27 and T28: the terminal swap-status report is made for every legacy swap end
//! (privacy coins included), its redaction touches exactly the specified fields, and a receiver stores only the
//! author's own persistent key.
//!
//! The tests run the real load/redact, store and publish steps of [`broadcast_my_swap_status`] (the price
//! fetch of the live path is replaced by a canned price-service response) and read the published payload from
//! the P2P command channel. The price tests of CRD ch.62 R62.7.1 run the real `broadcast_my_swap_status` against
//! loopback price services.

use super::*;
use crate::mm2::database::init_and_migrate_db;
use crate::mm2::lp_network::P2PContext;
use crate::mm2::lp_ordermatch::price_service::stub_server::{dead_url, price_document, serve, OK};
use crate::mm2::lp_swap::maker_swap::{MakerSavedEvent, MakerSwapData, MakerSwapEvent, TakerNegotiationData};
use crate::mm2::lp_swap::taker_swap::{MakerNegotiationData, TakerPaymentSpentData, TakerSavedEvent, TakerSwapData,
                                      TakerSwapEvent};
use coins::swap_evidence::strip_node_names;
use common::block_on;
use crypto::privkey::SerializableSecp256k1Keypair;
use db_common::sqlite::rusqlite::Connection;
use futures::channel::mpsc;
use mm2_core::mm_ctx::MmCtxBuilder;
use mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd;
use rpc::v1::types::{Bytes as BytesJson, H256 as H256Json, H264 as H264Json};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

fn maker_persistent_key() -> String { format!("02{}", "11".repeat(32)) }
fn taker_persistent_key() -> String { format!("03{}", "22".repeat(32)) }
fn maker_wire_key() -> String { "11".repeat(32) }
fn taker_wire_key() -> String { "22".repeat(32) }
fn zero_32() -> String { "00".repeat(32) }
fn zero_33() -> String { "00".repeat(33) }

/// The canned price-service response: the three coins of the tests, from a recognized provider.
pub(super) fn price_response() -> String {
    price_document(&[
        ("ARRR", "1.5", "binance", 1_794_066_000),
        ("RIN", "0.02", "livecoinwatch", 1_794_066_000),
        ("KMD", "0.25", "coingecko", 1_794_066_000),
    ])
}

fn key33(hex: &str) -> H264Json { hex.parse().unwrap() }

fn key32(hex: &str) -> H256Json { hex.parse().unwrap() }

#[derive(Clone, Copy, Debug)]
pub(crate) enum Role {
    Maker,
    Taker,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Outcome {
    Success,
    NegotiationRefusal,
    PaymentStageFailure,
    /// The send of the role's own payment failed; the failure event holds the transaction of the send
    /// ([`failed_send_error`]`(1)`).
    PaymentSendFailure,
    /// The send of the role's claim failed and then the send of its refund; each failure event holds the
    /// transaction of its send ([`failed_send_error`]`(2)` and `(3)`).
    ClaimAndRefundSendFailure,
}

pub(super) const ROLES: [Role; 2] = [Role::Maker, Role::Taker];
const OUTCOMES: [Outcome; 3] = [
    Outcome::Success,
    Outcome::NegotiationRefusal,
    Outcome::PaymentStageFailure,
];

/// The outcomes whose records hold the member `failed_tx` (CRD ch.51, status note of 2026-12-14 after R50A): the
/// records of the two outcomes hold, for each role, its three send-failure events with the member.
pub(super) const SEND_FAILURE_OUTCOMES: [Outcome; 2] =
    [Outcome::PaymentSendFailure, Outcome::ClaimAndRefundSendFailure];

fn tx_id() -> TransactionIdentifier { json::from_value(json!({"tx_hex": "0a0b0c", "tx_hash": "0d0e0f"})).unwrap() }

fn swap_error() -> SwapError { SwapError::from("test error") }

/// The transaction of the failed send number `n`: 40 bytes `0xf0 + n` and the id of 32 bytes `0xe0 + n`. Neither
/// text is found anywhere else in a record of the builder.
pub(super) fn failed_tx(n: u8) -> TransactionIdentifier {
    TransactionIdentifier {
        tx_hex: BytesJson::from(vec![0xf0 + n; 40]),
        tx_hash: BytesJson::from(vec![0xe0 + n; 32]),
        chain_refund: None,
    }
}

/// The error of a send-failure event that holds the member [`failed_tx`]`(n)`.
pub(super) fn failed_send_error(n: u8) -> SwapError {
    SwapError {
        failed_tx: Some(failed_tx(n)),
        ..swap_error()
    }
}

/// The type names of the three send-failure events of `role`: the payment, the claim and the refund.
pub(super) fn send_failure_events(role: Role) -> [&'static str; 3] {
    match role {
        Role::Maker => [
            "MakerPaymentTransactionFailed",
            "TakerPaymentSpendFailed",
            "MakerPaymentRefundFailed",
        ],
        Role::Taker => [
            "TakerPaymentTransactionFailed",
            "MakerPaymentSpendFailed",
            "TakerPaymentRefundFailed",
        ],
    }
}

/// The members `failed_tx` of the record `swap` (its JSON), in the order of the events: the type name of the event,
/// the text of `tx_hash` and the text of `tx_hex`.
pub(super) fn failed_tx_members(swap: &Value) -> Vec<(String, String, String)> {
    let events = swap["events"].as_array().expect("the record has events");
    events
        .iter()
        .filter_map(|saved| {
            let member = saved.pointer("/event/data/failed_tx")?;
            let name = saved.pointer("/event/type")?.as_str()?;
            Some((
                name.to_owned(),
                member["tx_hash"].as_str()?.to_owned(),
                member["tx_hex"].as_str()?.to_owned(),
            ))
        })
        .collect()
}

fn maker_started(uuid: Uuid, maker_coin: &str, taker_coin: &str, ephemeral: bool) -> MakerSwapData {
    MakerSwapData {
        taker_coin: taker_coin.into(),
        maker_coin: maker_coin.into(),
        taker: key32(&taker_wire_key()),
        secret: key32(&"ab".repeat(32)),
        secret_hash: Some(BytesJson::from(vec![0x5e; 20])),
        my_persistent_pub: key33(&maker_persistent_key()),
        lock_duration: 7800,
        maker_amount: "1.25".parse().unwrap(),
        taker_amount: "2.5".parse().unwrap(),
        maker_payment_confirmations: 1,
        maker_payment_requires_nota: Some(false),
        taker_payment_confirmations: 2,
        taker_payment_requires_nota: Some(true),
        maker_payment_lock: 1_700_000_000,
        uuid,
        started_at: 1_699_990_000,
        maker_coin_start_block: 11,
        taker_coin_start_block: 12,
        maker_payment_trade_fee: Some(SavedTradeFee::default()),
        taker_payment_spend_trade_fee: Some(SavedTradeFee::default()),
        maker_coin_swap_contract_address: Some(BytesJson::from(vec![0x01; 20])),
        taker_coin_swap_contract_address: Some(BytesJson::from(vec![0x02; 20])),
        maker_coin_htlc_privkey: Some(SerializableSecp256k1Keypair::new([7; 32]).unwrap()),
        maker_coin_htlc_pubkey: Some(key33(&maker_persistent_key())),
        taker_coin_htlc_privkey: Some(SerializableSecp256k1Keypair::new([8; 32]).unwrap()),
        taker_coin_htlc_pubkey: Some(key33(&taker_persistent_key())),
        p2p_privkey: ephemeral.then(|| SerializableSecp256k1Keypair::new([9; 32]).unwrap()),
        maker_lock_multiplied: false,
    }
}

fn taker_started(uuid: Uuid, maker_coin: &str, taker_coin: &str, ephemeral: bool) -> TakerSwapData {
    TakerSwapData {
        taker_coin: taker_coin.into(),
        maker_coin: maker_coin.into(),
        maker: key32(&maker_wire_key()),
        my_persistent_pub: key33(&taker_persistent_key()),
        lock_duration: 7800,
        maker_amount: "1.25".parse().unwrap(),
        taker_amount: "2.5".parse().unwrap(),
        maker_payment_confirmations: 1,
        maker_payment_requires_nota: Some(false),
        taker_payment_confirmations: 2,
        taker_payment_requires_nota: Some(true),
        taker_payment_lock: 1_700_000_000,
        uuid,
        started_at: 1_699_990_000,
        maker_payment_wait: 1_699_995_000,
        maker_coin_start_block: 11,
        taker_coin_start_block: 12,
        fee_to_send_taker_fee: Some(SavedTradeFee::default()),
        taker_payment_trade_fee: Some(SavedTradeFee::default()),
        maker_payment_spend_trade_fee: Some(SavedTradeFee::default()),
        maker_coin_swap_contract_address: Some(BytesJson::from(vec![0x01; 20])),
        taker_coin_swap_contract_address: Some(BytesJson::from(vec![0x02; 20])),
        maker_coin_htlc_privkey: Some(SerializableSecp256k1Keypair::new([7; 32]).unwrap()),
        maker_coin_htlc_pubkey: Some(key33(&maker_persistent_key())),
        taker_coin_htlc_privkey: Some(SerializableSecp256k1Keypair::new([8; 32]).unwrap()),
        taker_coin_htlc_pubkey: Some(key33(&taker_persistent_key())),
        p2p_privkey: ephemeral.then(|| SerializableSecp256k1Keypair::new([9; 32]).unwrap()),
        maker_lock_multiplied: false,
    }
}

fn maker_negotiated() -> TakerNegotiationData {
    TakerNegotiationData {
        taker_payment_locktime: 1_699_999_000,
        taker_pubkey: key33(&taker_persistent_key()),
        maker_coin_swap_contract_addr: Some(BytesJson::from(vec![0x03; 20])),
        taker_coin_swap_contract_addr: Some(BytesJson::from(vec![0x04; 20])),
        maker_coin_htlc_pubkey: Some(key33(&taker_persistent_key())),
        taker_coin_htlc_pubkey: Some(key33(&taker_persistent_key())),
    }
}

fn taker_negotiated() -> MakerNegotiationData {
    MakerNegotiationData {
        maker_payment_locktime: 1_699_999_000,
        maker_pubkey: key33(&maker_persistent_key()),
        secret_hash: BytesJson::from(vec![0x5e; 20]),
        maker_coin_swap_contract_addr: Some(BytesJson::from(vec![0x03; 20])),
        taker_coin_swap_contract_addr: Some(BytesJson::from(vec![0x04; 20])),
        maker_coin_htlc_pubkey: Some(key33(&maker_persistent_key())),
        taker_coin_htlc_pubkey: Some(key33(&maker_persistent_key())),
    }
}

fn maker_events(started: MakerSwapData, outcome: Outcome) -> Vec<MakerSavedEvent> {
    use MakerSwapEvent::*;
    let tail = match outcome {
        Outcome::Success => vec![
            Negotiated(maker_negotiated()),
            TakerFeeValidated(tx_id()),
            MakerPaymentSent(tx_id()),
            TakerPaymentReceived(tx_id()),
            TakerPaymentWaitConfirmStarted,
            TakerPaymentValidatedAndConfirmed,
            TakerPaymentSpent(tx_id()),
            TakerPaymentSpendConfirmStarted,
            TakerPaymentSpendConfirmed,
            Finished,
        ],
        Outcome::NegotiationRefusal => vec![NegotiateFailed(swap_error()), Finished],
        Outcome::PaymentStageFailure => vec![
            Negotiated(maker_negotiated()),
            TakerFeeValidated(tx_id()),
            MakerPaymentSent(tx_id()),
            TakerPaymentValidateFailed(swap_error()),
            Finished,
        ],
        Outcome::PaymentSendFailure => vec![
            Negotiated(maker_negotiated()),
            TakerFeeValidated(tx_id()),
            MakerPaymentTransactionFailed(failed_send_error(1)),
            Finished,
        ],
        Outcome::ClaimAndRefundSendFailure => vec![
            Negotiated(maker_negotiated()),
            TakerFeeValidated(tx_id()),
            MakerPaymentSent(tx_id()),
            TakerPaymentReceived(tx_id()),
            TakerPaymentWaitConfirmStarted,
            TakerPaymentValidatedAndConfirmed,
            TakerPaymentSpendFailed(failed_send_error(2)),
            MakerPaymentWaitRefundStarted {
                wait_until: 1_700_003_700,
            },
            MakerPaymentRefundFailed(failed_send_error(3)),
            Finished,
        ],
    };
    std::iter::once(Started(started))
        .chain(tail)
        .enumerate()
        .map(|(i, event)| MakerSavedEvent {
            timestamp: 1_699_990_000_000 + i as u64 * 1000,
            event,
        })
        .collect()
}

fn taker_events(started: TakerSwapData, outcome: Outcome) -> Vec<TakerSavedEvent> {
    use TakerSwapEvent::*;
    let tail = match outcome {
        Outcome::Success => vec![
            Negotiated(taker_negotiated()),
            TakerFeeSent(tx_id()),
            MakerPaymentReceived(tx_id()),
            MakerPaymentWaitConfirmStarted,
            MakerPaymentValidatedAndConfirmed,
            TakerPaymentSent(tx_id()),
            MakerPaymentSpent(tx_id()),
            MakerPaymentSpendConfirmed,
            Finished,
        ],
        Outcome::NegotiationRefusal => vec![NegotiateFailed(swap_error()), Finished],
        Outcome::PaymentStageFailure => vec![
            Negotiated(taker_negotiated()),
            TakerFeeSent(tx_id()),
            MakerPaymentReceived(tx_id()),
            MakerPaymentValidateFailed(swap_error()),
            Finished,
        ],
        Outcome::PaymentSendFailure => vec![
            Negotiated(taker_negotiated()),
            TakerFeeSent(tx_id()),
            MakerPaymentReceived(tx_id()),
            MakerPaymentWaitConfirmStarted,
            MakerPaymentValidatedAndConfirmed,
            TakerPaymentTransactionFailed(failed_send_error(1)),
            Finished,
        ],
        Outcome::ClaimAndRefundSendFailure => vec![
            Negotiated(taker_negotiated()),
            TakerFeeSent(tx_id()),
            MakerPaymentReceived(tx_id()),
            MakerPaymentWaitConfirmStarted,
            MakerPaymentValidatedAndConfirmed,
            TakerPaymentSent(tx_id()),
            TakerPaymentSpent(TakerPaymentSpentData {
                transaction: tx_id(),
                secret: key32(&"cd".repeat(32)),
            }),
            MakerPaymentSpendFailed(failed_send_error(2)),
            TakerPaymentWaitRefundStarted {
                wait_until: 1_700_003_700,
            },
            TakerPaymentRefundFailed(failed_send_error(3)),
            Finished,
        ],
    };
    std::iter::once(Started(started))
        .chain(tail)
        .enumerate()
        .map(|(i, event)| TakerSavedEvent {
            timestamp: 1_699_990_000_000 + i as u64 * 1000,
            event,
        })
        .collect()
}

/// The signed payment that a record of the builder holds outside its events: bytes found nowhere else in the record.
pub(super) fn signed_payment() -> Vec<u8> { vec![0xd7; 40] }

/// A finished saved swap of `role` for the coin pair, with every start-event field set to a non-default value.
/// `ephemeral` is whether the swap signed its peer-to-peer traffic with a per-swap key.
pub(crate) fn record(
    uuid: Uuid,
    role: Role,
    maker_coin: &str,
    taker_coin: &str,
    outcome: Outcome,
    ephemeral: bool,
) -> SavedSwap {
    let success_events = vec!["Started".to_string(), "Finished".to_string()];
    let error_events = vec!["StartFailed".to_string(), "NegotiateFailed".to_string()];
    match role {
        Role::Maker => SavedSwap::Maker(MakerSavedSwap {
            uuid,
            my_order_uuid: Some(uuid),
            events: maker_events(maker_started(uuid, maker_coin, taker_coin, ephemeral), outcome),
            maker_amount: Some("1.25".parse().unwrap()),
            maker_coin: Some(maker_coin.into()),
            taker_amount: Some("2.5".parse().unwrap()),
            taker_coin: Some(taker_coin.into()),
            gui: Some("test-gui".into()),
            mm_version: Some("test-version".into()),
            success_events,
            error_events,
            signed_payment: Some(signed_payment().into()),
            maker_coin_usd_price: None,
            taker_coin_usd_price: None,
        }),
        Role::Taker => SavedSwap::Taker(TakerSavedSwap {
            uuid,
            my_order_uuid: Some(uuid),
            events: taker_events(taker_started(uuid, maker_coin, taker_coin, ephemeral), outcome),
            maker_amount: Some("1.25".parse().unwrap()),
            maker_coin: Some(maker_coin.into()),
            taker_amount: Some("2.5".parse().unwrap()),
            taker_coin: Some(taker_coin.into()),
            gui: Some("test-gui".into()),
            mm_version: Some("test-version".into()),
            success_events,
            error_events,
            signed_taker_fee: None,
            claim_retry: None,
            signed_payment: Some(signed_payment().into()),
            maker_payment_settled: None,
            maker_coin_usd_price: None,
            taker_coin_usd_price: None,
        }),
    }
}

/// A node: an in-memory SQLite store, a database directory, and a P2P command channel the test reads from.
pub(super) struct TestNode {
    pub(super) ctx: MmArc,
    rx: mpsc::Receiver<AdexBehaviourCmd>,
    dir: std::path::PathBuf,
}

impl TestNode {
    pub(super) fn new() -> TestNode { TestNode::with_conf(json!({})) }

    /// A node whose `MM2.json` sets the key `price_urls` to `price_urls`.
    pub(super) fn with_price_urls(price_urls: Value) -> TestNode {
        TestNode::with_conf(json!({ "price_urls": price_urls }))
    }

    pub(super) fn with_conf(extra: Value) -> TestNode {
        let dir = std::env::temp_dir().join(format!("kdf-terminal-report-{}", Uuid::new_v4()));
        let mut conf = json!({"netid": 8762, "dbdir": dir.to_str().unwrap()});
        if let (Some(conf), Some(extra)) = (conf.as_object_mut(), extra.as_object()) {
            conf.extend(extra.clone());
        }
        let ctx = MmCtxBuilder::default().with_conf(conf).into_mm_arc();
        let _ = ctx
            .sqlite_connection
            .pin(Arc::new(Mutex::new(Connection::open_in_memory().unwrap())));
        block_on(init_and_migrate_db(&ctx)).unwrap();
        let (tx, rx) = mpsc::channel(64);
        P2PContext::new(tx).store_to_mm_arc(&ctx);
        for path in [
            my_swaps_dir(&ctx),
            crate::mm2::lp_swap::maker_swap::stats_maker_swap_dir(&ctx),
            crate::mm2::lp_swap::taker_swap::stats_taker_swap_dir(&ctx),
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        TestNode { ctx, rx, dir }
    }

    /// The node's own persisted record, as the run loop leaves it before the terminal report.
    pub(super) fn store_own_record(&self, swap: &SavedSwap) { block_on(swap.save_to_db(&self.ctx)).unwrap(); }

    /// Makes the terminal report as [`broadcast_my_swap_status`] does (load and redact, store natively, publish);
    /// the live path's price fetch is replaced by the canned price-service response, and the live path's write of the
    /// prices into the saved record (CRD ch.51 §51.10A item 3.3) is left out: the tests of that write use
    /// [`TestNode::report_for_real`].
    pub(super) fn report(&self, uuid: Uuid) {
        block_on(async {
            let status = load_redacted_my_swap(&self.ctx, uuid).await.unwrap();
            let fiat = fiat_snapshot_from_price_response(&status, &price_response());
            save_stats_swap_with_snapshot(&self.ctx, &status, fiat.as_ref())
                .await
                .unwrap();
            publish_swap_status(&self.ctx, status);
        });
    }

    /// Makes the terminal report with the real [`broadcast_my_swap_status`], which prices a successful swap once.
    pub(super) fn report_for_real(&self, uuid: Uuid) { block_on(broadcast_my_swap_status(&self.ctx, uuid)).unwrap(); }

    /// Everything published since the last call, as `(topics, payload)`.
    pub(super) fn published(&mut self) -> Vec<(Vec<String>, Vec<u8>)> {
        let mut published = vec![];
        while let Ok(cmd) = self.rx.try_recv() {
            match cmd {
                AdexBehaviourCmd::PublishMsg { topics, msg, .. } => published.push((topics, msg)),
                _ => panic!("only publications are expected on the command channel"),
            }
        }
        published
    }

    fn stats_rows(&self) -> i64 {
        self.ctx
            .sqlite_connection()
            .query_row("SELECT COUNT(*) FROM stats_swaps", [], |row| row.get(0))
            .unwrap()
    }

    /// `(maker_pubkey, taker_pubkey, maker_coin_usd_price, taker_coin_usd_price)` of the row for `uuid`.
    #[allow(clippy::type_complexity)]
    pub(super) fn stats_row(&self, uuid: Uuid) -> (Option<String>, Option<String>, Option<String>, Option<String>) {
        self.ctx
            .sqlite_connection()
            .query_row(
                "SELECT maker_pubkey, taker_pubkey, CAST(maker_coin_usd_price AS TEXT), \
                 CAST(taker_coin_usd_price AS TEXT) FROM stats_swaps WHERE uuid = ?1",
                [uuid.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap()
    }

    /// A payload of another node arrives: decode it as the status object (CRD ch.51 R49) and store it, with the
    /// prices of the canned price-service response.
    fn receive(&self, payload: &[u8]) {
        let status: SwapStatus = json::from_slice(payload).unwrap();
        let fiat = fiat_snapshot_from_price_response(&status.data, &price_response());
        let mut data = status.data;
        let fiat = match snapshot_prices(fiat.as_ref()) {
            Some(prices) => {
                data.set_usd_prices(Some(prices));
                fiat
            },
            None => carried_snapshot(&data),
        };
        block_on(save_stats_swap_with_snapshot(&self.ctx, &data, fiat.as_ref())).unwrap();
    }
}

impl Drop for TestNode {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
}

pub(super) fn only_publication(published: Vec<(Vec<String>, Vec<u8>)>, uuid: Uuid) -> Vec<u8> {
    assert_eq!(published.len(), 1, "exactly one report per termination");
    let (topics, payload) = published.into_iter().next().unwrap();
    assert_eq!(topics, vec![swap_topic(&uuid)]);
    payload
}

// ---------------------------------------------------------------------------------------------------------
// T26
// ---------------------------------------------------------------------------------------------------------

/// T26: the report is made whichever side holds a privacy coin, for every outcome and both roles.
#[test]
fn t26_report_is_published_for_privacy_and_transparent_swaps_alike() {
    // (maker coin, taker coin): privacy coin on the maker side, on the taker side, and transparent only.
    let pairs = [("ARRR", "RIN"), ("RIN", "ARRR"), ("RIN", "KMD")];
    for (maker_coin, taker_coin) in pairs {
        let privacy_swap = maker_coin == "ARRR" || taker_coin == "ARRR";
        for role in ROLES {
            for outcome in OUTCOMES {
                let mut node = TestNode::new();
                let uuid = Uuid::new_v4();
                // The role's own coin being the privacy coin means the swap signed with a per-swap key.
                let own_coin_is_privacy = match role {
                    Role::Maker => maker_coin == "ARRR",
                    Role::Taker => taker_coin == "ARRR",
                };
                let own = record(uuid, role, maker_coin, taker_coin, outcome, own_coin_is_privacy);
                node.store_own_record(&own);

                node.report(uuid);

                let ctx_line = format!(
                    "{:?} {:?} {}/{} privacy={}",
                    role, outcome, maker_coin, taker_coin, privacy_swap
                );
                let payload = only_publication(node.published(), uuid);
                let published: Value = json::from_slice(&payload).unwrap();
                let object = published.as_object().unwrap();
                assert_eq!(object.len(), 2, "{}: exactly two members", ctx_line);
                assert_eq!(object["method"], "swapstatus", "{}", ctx_line);
                assert_eq!(object["data"]["uuid"], uuid.to_string(), "{}", ctx_line);
                assert_eq!(
                    object["data"]["type"],
                    match role {
                        Role::Maker => "Maker",
                        Role::Taker => "Taker",
                    },
                    "{}",
                    ctx_line
                );
                // The swap is marked finished before the report is made.
                let last_event = object["data"]["events"].as_array().unwrap().last().unwrap().clone();
                assert_eq!(last_event["event"]["type"], "Finished", "{}", ctx_line);
                // Native: the redacted record was stored in the node's own statistics store.
                assert_eq!(node.stats_rows(), 1, "{}", ctx_line);
            }
        }
    }
}

/// The body of the function `name` in `source`: from its signature to the first closing brace in column 0.
fn function_body<'a>(source: &'a str, name: &str) -> &'a str {
    let start = source.find(name).unwrap();
    let len = source[start..].find("\n}\n").unwrap();
    &source[start..start + len]
}

/// T26 (structure guard): the terminal arm of both legacy run loops makes the report unconditionally. A
/// condition on the coins (the former privacy-coin suppression) must not come back. The run loops need a full
/// swap harness to execute, so this guards their source.
#[test]
fn t26_run_loops_report_without_a_coin_condition() {
    for (name, source, run_fn) in [
        (
            "maker_swap.rs",
            include_str!("maker_swap.rs"),
            "pub async fn run_maker_swap",
        ),
        (
            "taker_swap.rs",
            include_str!("taker_swap.rs"),
            "pub async fn run_taker_swap",
        ),
    ] {
        let body = function_body(source, run_fn);
        assert!(
            !body.contains("is_privacy"),
            "{} must not branch on a privacy coin",
            name
        );
        assert!(!body.contains("to_broadcast"), "{} must not gate the report", name);
        assert_eq!(
            body.matches("broadcast_my_swap_status(&ctx,").count(),
            1,
            "{} makes the report in exactly one place",
            name
        );
        // From the terminal arm to the report, the only construct is the logging of a failure.
        let call = body.find("broadcast_my_swap_status(&ctx,").unwrap();
        let arm = body[..call].rfind("None => {").unwrap();
        let between = body[arm..call].replace("if let Err(e) = ", "");
        assert!(
            !between.contains("if ") && !between.contains("match "),
            "{}: nothing may make the report conditional",
            name
        );
    }
}

// ---------------------------------------------------------------------------------------------------------
// T27
// ---------------------------------------------------------------------------------------------------------

fn start_event_data(swap: &mut Value) -> &mut serde_json::Map<String, Value> {
    swap["events"][0]["event"]["data"].as_object_mut().unwrap()
}

/// The names of the start-event fields that the redaction blanks in a record of `role` (CRD ch.51 R50A item 3);
/// `ephemeral` is whether the swap signed its peer-to-peer traffic with a per-swap key.
pub(super) fn redaction_set(role: Role, ephemeral: bool) -> Vec<&'static str> {
    let mut fields = match role {
        Role::Maker => vec!["secret", "taker"],
        Role::Taker => vec!["maker"],
    };
    if ephemeral {
        fields.push("my_persistent_pub");
    }
    fields.extend(["maker_coin_htlc_privkey", "taker_coin_htlc_privkey", "p2p_privkey"]);
    fields
}

/// The JSON of the redacted record: `stored` with exactly the fields of [`redaction_set`] set to their blank
/// values, each field in its place, and with the bytes of the member `failed_tx` emptied in every event that holds
/// the member (CRD ch.51, status notes of 2026-12-14 after R50A and in §51.6I): the id and every other member of
/// those events are the stored ones. The signed payment that the record holds outside its events is left out.
pub(super) fn with_redaction_set_blanked(stored: &Value, role: Role, ephemeral: bool) -> Value {
    let mut expected = stored.clone();
    let data = start_event_data(&mut expected);
    for field in redaction_set(role, ephemeral) {
        let blank = match field {
            "secret" | "taker" | "maker" => json!(zero_32()),
            "my_persistent_pub" => json!(zero_33()),
            _ => Value::Null,
        };
        data.insert(field.into(), blank);
    }
    if let Some(record) = expected.as_object_mut() {
        // A record of an older build holds none.
        record.remove("signed_payment");
    }
    if let Some(events) = expected.pointer_mut("/events").and_then(Value::as_array_mut) {
        for saved in events {
            if let Some(tx_hex) = saved.pointer_mut("/event/data/failed_tx/tx_hex") {
                *tx_hex = json!("");
            }
        }
    }
    expected
}

/// The JSON of the terminal report's copy of `stored`: [`with_redaction_set_blanked`], with both fiat price keys
/// present, as stored or `null` when the record holds none (CRD ch.51 R50C item 1.1), and a `WatcherMessageSent`
/// without `data` written with two `null` slots (R50D item 2.4).
pub(super) fn report_form(stored: &Value, role: Role, ephemeral: bool) -> Value {
    let mut expected = with_redaction_set_blanked(stored, role, ephemeral);
    if let Some(record) = expected.as_object_mut() {
        for member in ["maker_coin_usd_price", "taker_coin_usd_price"] {
            record.entry(member).or_insert(Value::Null);
        }
    }
    if let Some(events) = expected.pointer_mut("/events").and_then(Value::as_array_mut) {
        for saved in events {
            if saved["event"]["type"] == "WatcherMessageSent" && saved["event"].get("data").is_none() {
                saved["event"]["data"] = json!([null, null]);
            }
        }
    }
    expected
}

/// T27: the redaction touches exactly the specified fields of the start event, nothing else.
#[test]
fn t27_redaction_set_is_exact() {
    for role in ROLES {
        for ephemeral in [true, false] {
            let uuid = Uuid::new_v4();
            let stored = record(uuid, role, "RIN", "KMD", Outcome::Success, ephemeral);
            let stored_json = json::to_value(&stored).unwrap();

            let mut redacted = record(uuid, role, "RIN", "KMD", Outcome::Success, ephemeral);
            redacted.hide_secrets();
            let redacted_json = json::to_value(&redacted).unwrap();

            // The expected record: the stored one with exactly the specified fields changed.
            let expected = with_redaction_set_blanked(&stored_json, role, ephemeral);
            assert_eq!(redacted_json, expected, "{:?} ephemeral={}", role, ephemeral);

            // The listed fields, one by one, in the published record.
            let published_start = redacted_json["events"][0]["event"]["data"].clone();
            let stored_start = stored_json["events"][0]["event"]["data"].clone();
            assert_eq!(published_start["maker_coin_htlc_privkey"], Value::Null);
            assert_eq!(published_start["taker_coin_htlc_privkey"], Value::Null);
            assert_eq!(published_start["p2p_privkey"], Value::Null);
            assert_ne!(
                stored_start["maker_coin_htlc_privkey"],
                Value::Null,
                "fixture sets a value"
            );
            assert_ne!(
                stored_start["taker_coin_htlc_privkey"],
                Value::Null,
                "fixture sets a value"
            );
            match role {
                Role::Maker => {
                    assert_eq!(published_start["secret"], zero_32());
                    assert_eq!(published_start["taker"], zero_32());
                    assert_ne!(stored_start["secret"], zero_32(), "fixture sets a value");
                    assert_ne!(stored_start["taker"], zero_32(), "fixture sets a value");
                },
                Role::Taker => {
                    assert_eq!(published_start["maker"], zero_32());
                    assert_ne!(stored_start["maker"], zero_32(), "fixture sets a value");
                },
            }
            if ephemeral {
                assert_eq!(published_start["my_persistent_pub"], zero_33());
            } else {
                assert_eq!(published_start["my_persistent_pub"], stored_start["my_persistent_pub"]);
                assert_ne!(published_start["my_persistent_pub"], zero_33());
            }

            // Every other event, the negotiation event's key fields included, is byte-equal.
            assert_eq!(
                redacted_json["events"].as_array().unwrap()[1..],
                stored_json["events"].as_array().unwrap()[1..]
            );
        }
    }
}

/// The signed payment that the payment step saved is in the node's own record only: not in the published report, not in
/// the statistics copy, and not in a redacted copy, for either role.
#[test]
fn the_signed_payment_is_in_no_report_and_no_redacted_copy() {
    for role in ROLES {
        let mut node = TestNode::new();
        let uuid = Uuid::new_v4();
        node.store_own_record(&record(uuid, role, "RIN", "KMD", Outcome::PaymentSendFailure, false));
        node.report(uuid);

        let published = String::from_utf8(only_publication(node.published(), uuid)).unwrap();
        let stats_dir = match role {
            Role::Maker => crate::mm2::lp_swap::maker_swap::stats_maker_swap_dir(&node.ctx),
            Role::Taker => crate::mm2::lp_swap::taker_swap::stats_taker_swap_dir(&node.ctx),
        };
        let stats_copy = std::fs::read_to_string(stats_dir.join(format!("{uuid}.json"))).unwrap();
        let redacted = block_on(SavedSwap::load_my_swap_secrets_hidden(&node.ctx, uuid))
            .unwrap()
            .unwrap();
        let redacted = json::to_string(&redacted).unwrap();
        let payment_hex = hex::encode(signed_payment());
        for (what, text) in [
            ("report", published),
            ("statistics", stats_copy),
            ("redacted", redacted),
        ] {
            assert!(
                !text.contains("signed_payment"),
                "{role:?}: the {what} copy has the field"
            );
            assert!(!text.contains(&payment_hex), "{role:?}: the {what} copy has the bytes");
        }
        let own = std::fs::read_to_string(my_swap_file_path(&node.ctx, &uuid)).unwrap();
        assert!(own.contains(&payment_hex), "{role:?}: the node's own record keeps them");
    }
}

/// The redaction of a record that an old build wrote. `record_text` is the file of the record as that build left
/// it, for a swap of `role` that signed its peer-to-peer traffic with the node's own key. The text is written as
/// the node's own record and loaded with [`SavedSwap::load_my_swap_secrets_hidden`]: the loaded copy is the record
/// with exactly the redaction set blanked, and the file is unchanged.
///
/// No assertion message carries a value or a record: the messages are fixed texts.
pub(crate) fn assert_old_record_is_redacted_on_load(record_text: &str, role: Role) {
    let stored: SavedSwap = json::from_str(record_text).unwrap_or_else(|_| panic!("the old record is read"));
    assert!(
        matches!(
            (&stored, role),
            (SavedSwap::Maker(_), Role::Maker) | (SavedSwap::Taker(_), Role::Taker)
        ),
        "the old record is of the given role"
    );
    let uuid = *stored.uuid();
    let node = TestNode::new();
    let path = my_swap_file_path(&node.ctx, &uuid);
    std::fs::write(&path, record_text).unwrap();

    let Ok(Some(redacted)) = block_on(SavedSwap::load_my_swap_secrets_hidden(&node.ctx, uuid)) else {
        panic!("the node holds the old record");
    };
    assert!(
        !stored.is_redacted_copy(),
        "the old record is not a redacted copy before the redaction"
    );
    assert!(redacted.is_redacted_copy(), "the loaded record is a redacted copy");

    let stored_json = json::to_value(&stored).unwrap();
    let redacted_json = json::to_value(&redacted).unwrap();
    let stored_start = &stored_json["events"][0]["event"]["data"];
    let redacted_start = &redacted_json["events"][0]["event"]["data"];
    let zeroed: &[&str] = match role {
        Role::Maker => &["secret", "taker"],
        Role::Taker => &["maker"],
    };
    for field in zeroed {
        assert!(
            stored_start[*field].is_string() && stored_start[*field] != zero_32(),
            "the old record sets the field to a value that is not all-zero"
        );
        assert!(
            redacted_start[*field] == zero_32(),
            "the redacted record carries a stored value"
        );
    }
    for field in ["maker_coin_htlc_privkey", "taker_coin_htlc_privkey", "p2p_privkey"] {
        assert!(
            redacted_start[field].is_null(),
            "the redacted record holds a per-swap key"
        );
    }
    // An old record has no per-swap peer-to-peer key, so the node's own persistent key stays.
    assert!(
        stored_start["p2p_privkey"].is_null(),
        "the old record has no per-swap peer-to-peer key"
    );
    assert!(
        redacted_start["my_persistent_pub"] == stored_start["my_persistent_pub"]
            && redacted_start["my_persistent_pub"] != zero_33(),
        "the node's own persistent key of the old record is unchanged"
    );
    assert!(
        redacted_json == with_redaction_set_blanked(&stored_json, role, false),
        "the redacted record is the old record with exactly the redaction set blanked"
    );
    assert!(
        std::fs::read(&path).unwrap() == record_text.as_bytes(),
        "the file of the old record is unchanged"
    );
}

/// T27: the node's own stored record (its `my_swaps` copy) is not redacted by making the report, and the
/// published payload is the redacted copy.
#[test]
fn t27_own_stored_record_is_not_redacted_by_the_report() {
    for role in ROLES {
        let mut node = TestNode::new();
        let uuid = Uuid::new_v4();
        let own = record(uuid, role, "ARRR", "RIN", Outcome::Success, true);
        let own_json = json::to_value(&own).unwrap();
        node.store_own_record(&own);

        node.report(uuid);

        let reloaded = block_on(SavedSwap::load_my_swap_from_db(&node.ctx, uuid))
            .unwrap()
            .unwrap();
        assert_eq!(json::to_value(&reloaded).unwrap(), own_json, "{:?}", role);

        let published: Value = json::from_slice(&only_publication(node.published(), uuid)).unwrap();
        let start = &published["data"]["events"][0]["event"]["data"];
        assert_eq!(start["p2p_privkey"], Value::Null);
        assert_eq!(start["maker_coin_htlc_privkey"], Value::Null);
        assert_eq!(start["taker_coin_htlc_privkey"], Value::Null);
        assert_eq!(start["my_persistent_pub"], zero_33());
        assert_ne!(own_json["events"][0]["event"]["data"]["p2p_privkey"], Value::Null);
    }
}

// ---------------------------------------------------------------------------------------------------------
// Prices (CRD ch.62 R62.7.1, R62.7.2)
// ---------------------------------------------------------------------------------------------------------

/// R62.7.1: the report of a successful own swap fetches the prices once, from each price source once, stores them,
/// and the publication makes no second fetch.
#[test]
fn a_successful_own_swap_is_priced_once_and_publication_fetches_nothing() {
    for role in ROLES {
        let (first, first_hits) = serve(OK, price_response());
        let (second, second_hits) = serve(OK, price_response());
        let mut node = TestNode::with_price_urls(json!([first, [second]]));
        let uuid = Uuid::new_v4();
        node.store_own_record(&record(uuid, role, "RIN", "KMD", Outcome::Success, false));

        node.report_for_real(uuid);

        assert_eq!(first_hits.load(Ordering::SeqCst), 1, "{:?}: one fetch per source", role);
        assert_eq!(
            second_hits.load(Ordering::SeqCst),
            1,
            "{:?}: one fetch per source",
            role
        );
        only_publication(node.published(), uuid);
        let (_, _, maker_price, taker_price) = node.stats_row(uuid);
        assert_eq!(maker_price.as_deref(), Some("0.02"), "{:?}", role);
        assert_eq!(taker_price.as_deref(), Some("0.25"), "{:?}", role);
    }
}

/// R62.7.1: a failed own swap is stored and published without prices, and no price request is made for it.
#[test]
fn a_failed_own_swap_gets_no_prices_and_no_fetch() {
    for outcome in [Outcome::NegotiationRefusal, Outcome::PaymentStageFailure] {
        let (source, hits) = serve(OK, price_response());
        let mut node = TestNode::with_price_urls(json!([source]));
        let uuid = Uuid::new_v4();
        node.store_own_record(&record(uuid, Role::Maker, "RIN", "KMD", outcome, false));

        node.report_for_real(uuid);

        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "{:?}: no fetch for a failed swap",
            outcome
        );
        only_publication(node.published(), uuid);
        assert_eq!(node.stats_rows(), 1, "{:?}: the failed swap is still stored", outcome);
        let (_, _, maker_price, taker_price) = node.stats_row(uuid);
        assert_eq!(maker_price.as_deref(), Some(""), "{:?}", outcome);
        assert_eq!(taker_price.as_deref(), Some(""), "{:?}", outcome);
    }
}

/// R62.7.3: with no price source answering, the successful swap is still stored and published, without prices.
#[test]
fn a_successful_own_swap_without_a_price_source_is_stored_and_published_unpriced() {
    let mut node = TestNode::with_price_urls(json!([dead_url()]));
    let uuid = Uuid::new_v4();
    node.store_own_record(&record(uuid, Role::Taker, "RIN", "KMD", Outcome::Success, false));

    node.report_for_real(uuid);

    only_publication(node.published(), uuid);
    assert_eq!(node.stats_rows(), 1);
    let (_, _, maker_price, taker_price) = node.stats_row(uuid);
    assert_eq!(maker_price.as_deref(), Some(""));
    assert_eq!(taker_price.as_deref(), Some(""));
}

/// R62.7.2: a received report is priced at receive time, whether the swap succeeded or not, with one fetch each.
#[test]
fn a_received_report_is_priced_at_receive_time_whatever_the_outcome() {
    for outcome in OUTCOMES {
        let mut author = TestNode::new();
        let uuid = Uuid::new_v4();
        author.store_own_record(&record(uuid, Role::Maker, "RIN", "KMD", outcome, false));
        author.report(uuid);
        let report = only_publication(author.published(), uuid);

        let (source, hits) = serve(OK, price_response());
        let receiver = TestNode::with_price_urls(json!([source]));
        let status: SwapStatus = json::from_slice(&report).unwrap();
        block_on(save_stats_swap(&receiver.ctx, status.data)).unwrap();

        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "{:?}: one fetch at receive time",
            outcome
        );
        let (_, _, maker_price, taker_price) = receiver.stats_row(uuid);
        assert_eq!(maker_price.as_deref(), Some("0.02"), "{:?}", outcome);
        assert_eq!(taker_price.as_deref(), Some("0.25"), "{:?}", outcome);
    }
}

// ---------------------------------------------------------------------------------------------------------
// T28
// ---------------------------------------------------------------------------------------------------------

/// T28: a maker report creates the row with the maker's own key only; the matching taker report creates no
/// second row and adds the taker's own key only.
#[test]
fn t28_receiver_stores_own_role_keys_only() {
    let mut maker_node = TestNode::new();
    let mut taker_node = TestNode::new();
    let receiver = TestNode::new();
    let uuid = Uuid::new_v4();

    maker_node.store_own_record(&record(uuid, Role::Maker, "RIN", "KMD", Outcome::Success, false));
    taker_node.store_own_record(&record(uuid, Role::Taker, "RIN", "KMD", Outcome::Success, false));
    maker_node.report(uuid);
    taker_node.report(uuid);
    let maker_report = only_publication(maker_node.published(), uuid);
    let taker_report = only_publication(taker_node.published(), uuid);

    // The authors' own stores already hold their own key only.
    assert_eq!(
        maker_node.stats_row(uuid).0.as_deref(),
        Some(maker_persistent_key().as_str()),
        "maker's own store"
    );
    assert_eq!(maker_node.stats_row(uuid).1, None, "maker's own store");
    assert_eq!(taker_node.stats_row(uuid).0, None, "taker's own store");
    assert_eq!(
        taker_node.stats_row(uuid).1.as_deref(),
        Some(taker_persistent_key().as_str()),
        "taker's own store"
    );

    receiver.receive(&maker_report);
    assert_eq!(receiver.stats_rows(), 1);
    let (maker_pubkey, taker_pubkey, maker_price, taker_price) = receiver.stats_row(uuid);
    assert_eq!(maker_pubkey.as_deref(), Some(maker_persistent_key().as_str()));
    assert_eq!(taker_pubkey, None);
    assert_eq!(maker_price.as_deref(), Some("0.02"));
    assert_eq!(taker_price.as_deref(), Some("0.25"));

    receiver.receive(&taker_report);
    assert_eq!(receiver.stats_rows(), 1, "no second row");
    let (maker_pubkey, taker_pubkey, maker_price, taker_price) = receiver.stats_row(uuid);
    assert_eq!(
        maker_pubkey.as_deref(),
        Some(maker_persistent_key().as_str()),
        "maker key unchanged"
    );
    assert_eq!(taker_pubkey.as_deref(), Some(taker_persistent_key().as_str()));
    assert_eq!(maker_price.as_deref(), Some("0.02"));
    assert_eq!(taker_price.as_deref(), Some("0.25"));
}

/// T28: a report whose author signed with a per-swap key (a privacy-coin author) carries an all-zero own key,
/// and the column stays unset (NULL, not an all-zero string); the same for a taker author.
#[test]
fn t28_zeroed_own_key_leaves_the_column_unset() {
    for (role, maker_coin, taker_coin) in [(Role::Maker, "ARRR", "RIN"), (Role::Taker, "RIN", "ARRR")] {
        let mut author = TestNode::new();
        let receiver = TestNode::new();
        let uuid = Uuid::new_v4();
        author.store_own_record(&record(uuid, role, maker_coin, taker_coin, Outcome::Success, true));
        author.report(uuid);
        let report = only_publication(author.published(), uuid);

        receiver.receive(&report);

        assert_eq!(receiver.stats_rows(), 1, "{:?}: the row is still created", role);
        let (maker_pubkey, taker_pubkey, ..) = receiver.stats_row(uuid);
        assert_eq!(maker_pubkey, None, "{:?}", role);
        assert_eq!(taker_pubkey, None, "{:?}", role);
        assert_eq!(author.stats_row(uuid).0, None, "{:?}: author's own store", role);
        assert_eq!(author.stats_row(uuid).1, None, "{:?}: author's own store", role);
    }
}

/// T28: a payload that is neither the signed envelope nor the status object is dropped with no store change.
#[test]
fn t28_undecodable_payload_is_dropped() {
    let receiver = TestNode::new();
    let uuid = Uuid::new_v4();
    for payload in [
        b"not a message".as_slice(),
        br#"{"method":"swapstatus"}"#.as_slice(),
        br#"{"method":"swapstatus","data":{"type":"Nobody"}}"#.as_slice(),
    ] {
        block_on(process_msg(receiver.ctx.clone(), &uuid.to_string(), payload));
        assert_eq!(receiver.stats_rows(), 0);
    }
}

// ---------------------------------------------------------------------------------------------------------
// Node names in the published report
// ---------------------------------------------------------------------------------------------------------

const LABELLED_ERROR: &str =
    "lp_swap:1888] eth:654] RIN payment validate failed via host.example:50002 and 203.0.113.7 (taker_swap.rs:1599)";
const STRIPPED_ERROR: &str =
    "lp_swap:1888] eth:654] RIN payment validate failed via <node> and <node> (taker_swap.rs:1599)";

/// Sets the error text of every failure event of the record to `text`; returns how many it set.
fn set_error_texts(swap: &mut SavedSwap, text: &str) -> usize {
    let mut set = 0;
    match swap {
        SavedSwap::Maker(swap) => {
            for event in swap.events.iter_mut() {
                if let Some(error) = event.event.error_text_mut() {
                    *error = text.to_owned();
                    set += 1;
                }
            }
        },
        SavedSwap::Taker(swap) => {
            for event in swap.events.iter_mut() {
                if let Some(error) = event.event.error_text_mut() {
                    *error = text.to_owned();
                    set += 1;
                }
            }
        },
    }
    set
}

/// The error texts of the record's events, in order.
fn error_texts(swap: &mut SavedSwap) -> Vec<String> {
    let mut texts = vec![];
    match swap {
        SavedSwap::Maker(swap) => texts.extend(
            swap.events
                .iter_mut()
                .filter_map(|e| e.event.error_text_mut().map(|t| t.clone())),
        ),
        SavedSwap::Taker(swap) => texts.extend(
            swap.events
                .iter_mut()
                .filter_map(|e| e.event.error_text_mut().map(|t| t.clone())),
        ),
    }
    texts
}

/// The published report names no node of the user; the ticker and the kind phrase stay; the secrets stay hidden.
#[test]
fn the_redacted_record_names_no_node_in_any_event_error() {
    for role in ROLES {
        for outcome in [Outcome::NegotiationRefusal, Outcome::PaymentStageFailure] {
            let node = TestNode::new();
            let uuid = Uuid::new_v4();
            let mut own = record(uuid, role, "RIN", "KMD", outcome, false);
            assert!(
                set_error_texts(&mut own, LABELLED_ERROR) >= 1,
                "the record has a failure event"
            );
            node.store_own_record(&own);

            let mut redacted = block_on(load_redacted_my_swap(&node.ctx, uuid)).unwrap();

            for text in error_texts(&mut redacted) {
                assert_eq!(
                    text, STRIPPED_ERROR,
                    "{:?} {:?}: error text of the report",
                    role, outcome
                );
            }
            let started = json::to_value(&redacted).unwrap()["events"][0]["event"]["data"].clone();
            let (secret_field, secret_zero) = match role {
                Role::Maker => ("secret", zero_32()),
                Role::Taker => ("maker", zero_32()),
            };
            assert_eq!(
                started[secret_field], secret_zero,
                "{:?}: the secrets stay hidden",
                role
            );
        }
    }
}

/// The node's own stored record, and the local swap file, still hold the host after the terminal report.
#[test]
fn the_local_record_keeps_the_node_name_after_the_report() {
    for role in ROLES {
        let mut node = TestNode::with_price_urls(json!([dead_url()]));
        let uuid = Uuid::new_v4();
        let mut own = record(uuid, role, "RIN", "KMD", Outcome::PaymentStageFailure, false);
        set_error_texts(&mut own, LABELLED_ERROR);
        node.store_own_record(&own);

        node.report_for_real(uuid);

        let published = only_publication(node.published(), uuid);
        let published = String::from_utf8(published).unwrap();
        assert!(
            !published.contains("host.example") && !published.contains("50002") && !published.contains("203.0.113.7"),
            "{:?}: the published report names no node",
            role
        );
        let mut stored = block_on(SavedSwap::load_my_swap_from_db(&node.ctx, uuid))
            .unwrap()
            .unwrap();
        assert!(
            error_texts(&mut stored).iter().any(|text| text == LABELLED_ERROR),
            "{:?}: the stored record is unchanged",
            role
        );
    }
}

// ---------------------------------------------------------------------------------------------------------
// T68: the transaction of a failed send in the report
// ---------------------------------------------------------------------------------------------------------

/// The file of the copy of the swap in the node's own statistics store, as text.
fn stats_file_text(node: &TestNode, uuid: Uuid, role: Role) -> String {
    let path = match role {
        Role::Maker => crate::mm2::lp_swap::maker_swap::stats_maker_swap_file_path(&node.ctx, &uuid),
        Role::Taker => crate::mm2::lp_swap::taker_swap::stats_taker_swap_file_path(&node.ctx, &uuid),
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        panic!("the statistics store holds the copy of the swap");
    };
    text
}

/// T68 item 4, the published report (CRD ch.51, status note of 2026-12-14 after R50A, item 3): the report of a
/// record whose send-failure events hold the member `failed_tx` keeps the id of each member and holds no bytes, for
/// each of the six events and both roles. Its error texts name no node, and every other member is the stored one.
/// The copy in the node's own statistics store is the same, and the node's own record is unchanged.
///
/// No assertion message carries a value or a record: the messages are fixed texts.
#[test]
fn t68_the_report_keeps_the_id_and_holds_no_bytes_of_a_failed_send() {
    let mut seen = Vec::new();
    for role in ROLES {
        for outcome in SEND_FAILURE_OUTCOMES {
            for ephemeral in [false, true] {
                let mut node = TestNode::new();
                let uuid = Uuid::new_v4();
                let mut own = record(uuid, role, "RIN", "KMD", outcome, ephemeral);
                set_error_texts(&mut own, LABELLED_ERROR);
                let own_json = json::to_value(&own).unwrap();
                let stored_members = failed_tx_members(&own_json);
                assert!(!stored_members.is_empty(), "the stored record holds the member");
                node.store_own_record(&own);

                node.report(uuid);

                // The expected copy: the stored record with the redaction set blanked, the bytes of the members
                // emptied and the node names of the error texts replaced.
                let mut stripped = record(uuid, role, "RIN", "KMD", outcome, ephemeral);
                set_error_texts(&mut stripped, STRIPPED_ERROR);
                let expected = report_form(&json::to_value(&stripped).unwrap(), role, ephemeral);

                let Ok(report) = String::from_utf8(only_publication(node.published(), uuid)) else {
                    panic!("the report is UTF-8");
                };
                let stats = stats_file_text(&node, uuid, role);
                for (_, _, tx_hex) in &stored_members {
                    assert!(
                        tx_hex.len() == 80 && !report.contains(tx_hex.as_str()),
                        "the report holds the bytes of a failed send"
                    );
                    assert!(
                        !stats.contains(tx_hex.as_str()),
                        "the copy in the statistics store holds the bytes of a failed send"
                    );
                }

                let Ok(published) = json::from_str::<Value>(&report) else {
                    panic!("the report is JSON");
                };
                assert!(
                    published["data"] == expected,
                    "the report is the stored record with the redaction set blanked, no bytes and no node name"
                );
                let published_members = failed_tx_members(&published["data"]);
                assert!(
                    published_members.len() == stored_members.len(),
                    "the report holds the member in each event that the stored record holds it in"
                );
                for (published, stored) in published_members.iter().zip(&stored_members) {
                    assert!(
                        published.0 == stored.0 && published.1 == stored.1 && published.1.len() == 64,
                        "the report keeps the id of the member in its event"
                    );
                    assert!(published.2.is_empty(), "the report holds the bytes of a failed send");
                    assert!(
                        send_failure_events(role).contains(&published.0.as_str()),
                        "an event of another type holds the member"
                    );
                    if !ephemeral {
                        seen.push(published.0.clone());
                    }
                }

                // The copy in the statistics store is the record of the report.
                let Ok(stats) = json::from_str::<Value>(&stats) else {
                    panic!("the copy in the statistics store is JSON");
                };
                assert!(
                    stats == expected,
                    "the copy in the statistics store is the record of the report"
                );

                let Ok(Some(reloaded)) = block_on(SavedSwap::load_my_swap_from_db(&node.ctx, uuid)) else {
                    panic!("the node holds its own record");
                };
                assert!(
                    json::to_value(&reloaded).unwrap() == own_json,
                    "the node's own record is unchanged by the report"
                );
            }
        }
    }
    seen.sort();
    let mut six: Vec<&str> = ROLES.into_iter().flat_map(send_failure_events).collect();
    six.sort();
    assert!(seen == six, "the reports cover each of the six events once");
}

/// Every error-carrying event variant of both sides gives its error text to the redaction, and every other
/// variant gives none. The lists are checked against the `error_text_mut` match, which has no wildcard arm.
#[test]
fn every_error_event_variant_is_redacted() {
    use maker_swap::MakerSwapEvent as M;
    use taker_swap::TakerSwapEvent as T;
    let makers: Vec<fn(SwapError) -> M> = vec![
        M::StartFailed,
        M::NegotiateFailed,
        M::TakerFeeValidateFailed,
        M::MakerPaymentTransactionFailed,
        M::MakerPaymentDataSendFailed,
        M::MakerPaymentWaitConfirmFailed,
        M::TakerPaymentValidateFailed,
        M::TakerPaymentWaitConfirmFailed,
        M::TakerPaymentSpendFailed,
        M::TakerPaymentSpendConfirmFailed,
        M::MakerPaymentRefundFailed,
    ];
    let takers: Vec<fn(SwapError) -> T> = vec![
        T::StartFailed,
        T::NegotiateFailed,
        T::TakerFeeSendFailed,
        T::MakerPaymentValidateFailed,
        T::MakerPaymentWaitConfirmFailed,
        T::TakerPaymentTransactionFailed,
        T::TakerPaymentDataSendFailed,
        T::TakerPaymentWaitConfirmFailed,
        T::TakerPaymentWaitForSpendFailed,
        T::MakerPaymentSpendConfirmFailed,
        T::MakerPaymentSpendFailed,
        T::TakerPaymentRefundFailed,
    ];
    for make in makers {
        let mut event = make(SwapError::from(LABELLED_ERROR));
        let text = event
            .error_text_mut()
            .expect("a maker failure event carries an error text");
        *text = strip_node_names(text, &["RIN"]);
        assert_eq!(event.error_text_mut().unwrap().as_str(), STRIPPED_ERROR);
    }
    for make in takers {
        let mut event = make(SwapError::from(LABELLED_ERROR));
        let text = event
            .error_text_mut()
            .expect("a taker failure event carries an error text");
        *text = strip_node_names(text, &["RIN"]);
        assert_eq!(event.error_text_mut().unwrap().as_str(), STRIPPED_ERROR);
    }
    assert!(M::Finished.error_text_mut().is_none());
    assert!(M::TakerPaymentWaitConfirmStarted.error_text_mut().is_none());
    assert!(T::Finished.error_text_mut().is_none());
    assert!(T::WatcherMessageSent(None).error_text_mut().is_none());
}
