//! Tests of the stored record of a version-two swap (CRD ch.52 §52.10A, rows T25–T29 and T31). The fixture rows are
//! built from the tables of §52.10A items 2–4; no database file of another node is used.

use super::maker_swap_v2::{maker_payment_fee_reservable, MakerSwapEvent, MakerSwapStateMachine};
use super::swap_v2_common::{AbortReason, MakerSwapStorage, StoredTradeFee, StoredTx, SwapRecreateCtx,
                            SwapStateMachineError, TakerSwapStorage};
use super::swap_v2_record::*;
use super::swap_v2_rpcs::my_swap_status_rpc;
use super::taker_swap_v2::{taker_payment_fee_reservable, TakerSwapEvent, TakerSwapStateMachine};
use super::{get_locked_amount, my_swaps_dir, swap_kick_starts, MAKER_SWAP_V2_TYPE, TAKER_SWAP_V2_TYPE};
use coins::utxo::utxo_standard::UtxoStandardCoin;
use coins::{MarketCoinOps, MmCoinEnum};
use common::block_on;
use common::mm_number::MmNumber;
use crypto::secret_hash_algo::SecretHashAlgo;
use db_common::sqlite::rusqlite::{params, Connection};
use mm2_core::mm_ctx::{MmArc, MmCtxBuilder};
use mm2_state_machine::storable_state_machine::{StateMachineStorage, StorableStateMachine};
use serde_json::{json, Value as Json};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

// Fixtures ---------------------------------------------------------------------

/// The compressed generator point of secp256k1: a valid `other_p2p_pub`.
const VALID_POINT: [u8; 33] = [
    0x02, 0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce, 0x87, 0x0b, 0x07, 0x02, 0x9b,
    0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81, 0x5b, 0x16, 0xf8, 0x17, 0x98,
];

/// The swap's own value of the `secret` column.
const OWN_VALUE: [u8; 32] = [0x5a; 32];

/// A signed UTXO transaction (from this repository's coin tests); its identifier, as the coin computes it, is
/// [`UTXO_TX_ID`].
pub(super) const UTXO_TX_HEX: &str =
    "01000000017f6af57604a18438921d5a1ce0c62af7e6f372fdf8c31a654796903f613145e6030000006b483045\
022100c335dd0f22e047b806a9d84e02b70aab609093e960888f6f1878e605a173e3da02201c274ce4983d8e519a47c4bd17aeca897b084954ce7\
a9d77033100e06aa999304121036879df230663db4cd083c8eeb0f293f46abc460ad3c299b0089b72e6d472202cffffffff0280969800000000001\
976a914eed5d3ad264ffc68fc0a6454e1696a30d8f405be88acbe0dae00000000001976a9148cfffc2409d063437d6aa8b75a009b9ba51b71fc88ac\
7a361261";
const UTXO_TX_ID: &str = "e5c9ec5013fca3a62fdf880d1a98f1096a00d20ceaeb6a4cb88ddbea6f1e185a";

/// A test node; its database directory is removed when it is dropped.
struct Node {
    ctx: MmArc,
    dbdir: std::path::PathBuf,
}

impl std::ops::Deref for Node {
    type Target = MmArc;
    fn deref(&self) -> &MmArc { &self.ctx }
}

impl Drop for Node {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dbdir); }
}

/// A node with a migrated in-memory database, the coins `M`, `T` (UTXO, 8 decimals) and the token `TKN` of the
/// platform `ETH` in its coins configuration, and a directory of saved swaps.
fn node() -> Node {
    let dbdir = std::env::temp_dir().join(format!("kdf-swap-record-v2-{}", Uuid::new_v4()));
    let ctx = MmCtxBuilder::default()
        .with_conf(json!({
            "netid": 8762,
            "dbdir": dbdir.to_str().unwrap(),
            "coins": [
                { "coin": "M", "asset": "M", "decimals": 8, "protocol": { "type": "UTXO" } },
                { "coin": "T", "asset": "T", "decimals": 8, "protocol": { "type": "UTXO" } },
                { "coin": "TKN", "decimals": 6, "protocol": { "type": "ERC20", "protocol_data": {
                    "platform": "ETH", "contract_address": "0x0000000000000000000000000000000000000001" } } },
            ],
        }))
        .with_secp256k1_key_pair(keys::KeyPair::random_compressed())
        .into_mm_arc();
    let conn = Connection::open_in_memory().unwrap();
    let _ = ctx.sqlite_connection.pin(Arc::new(Mutex::new(conn)));
    block_on(crate::mm2::database::init_and_migrate_db(&ctx)).unwrap();
    std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
    Node { ctx, dbdir }
}

/// The UTXO coin `ticker` of the node, built over a daemon that answers only the wallet questions of an activation.
fn utxo_coin(ctx: &MmArc, ticker: &str) -> UtxoStandardCoin {
    let confpath = std::env::temp_dir().join(format!("kdf-swap-record-v2-{}.conf", Uuid::new_v4()));
    let port = super::chain_places::chain_places_tests::wallet_daemon();
    std::fs::write(
        &confpath,
        format!("rpcuser=user\nrpcpassword=password\nrpcport={port}\n"),
    )
    .unwrap();
    let conf = json!({
        "coin": ticker, "asset": ticker, "txfee": 1000, "decimals": 8, "confpath": confpath.to_str().unwrap(),
    });
    let params = coins::utxo::UtxoActivationParams::from_legacy_req(&json!({ "method": "enable" })).unwrap();
    let coin = block_on(coins::utxo::utxo_standard::utxo_standard_coin_with_priv_key(
        ctx, ticker, &conf, &params, &[1; 32],
    ))
    .unwrap();
    std::fs::remove_file(confpath).unwrap();
    coin
}

/// The columns of one `my_swaps` row of a version-two swap.
#[derive(Clone)]
struct FixtureRow {
    swap_type: u8,
    my_coin: &'static str,
    other_coin: &'static str,
    events: Json,
    /// `maker_volume`, `taker_volume`, `premium`, `dex_fee`, `dex_fee_burn`.
    amounts: [&'static str; 5],
    secret: Vec<u8>,
    secret_hash: Vec<u8>,
    algo: i64,
    p2p_privkey: Vec<u8>,
    other_p2p_pub: Vec<u8>,
}

fn insert_row(ctx: &MmArc, uuid: &Uuid, row: &FixtureRow) {
    let conn = ctx.sqlite_connection();
    conn.execute(
        "INSERT INTO my_swaps (
            my_coin, other_coin, uuid, started_at, swap_type, is_finished, events_json,
            maker_volume, taker_volume, premium, dex_fee, dex_fee_burn,
            secret, secret_hash, secret_hash_algo, p2p_privkey, lock_duration,
            maker_coin_confs, maker_coin_nota, taker_coin_confs, taker_coin_nota,
            other_p2p_pub, swap_version
        ) VALUES (?1,?2,?3,?4,?5,0,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22)",
        params![
            row.my_coin,
            row.other_coin,
            uuid.to_string(),
            1_700_000_000i64,
            row.swap_type as i64,
            row.events.to_string(),
            row.amounts[0],
            row.amounts[1],
            row.amounts[2],
            row.amounts[3],
            row.amounts[4],
            row.secret,
            row.secret_hash,
            row.algo,
            row.p2p_privkey,
            7200i64,
            1i64,
            0i64,
            1i64,
            0i64,
            row.other_p2p_pub,
            2i64,
        ],
    )
    .unwrap();
}

/// The text columns and the code of a row as stored.
fn stored_columns(ctx: &MmArc, uuid: &Uuid) -> (Vec<String>, i64, Vec<u8>, String) {
    let conn = ctx.sqlite_connection();
    conn.query_row(
        "SELECT maker_volume, taker_volume, premium, dex_fee, dex_fee_burn, secret_hash_algo, p2p_privkey,
                events_json FROM my_swaps WHERE uuid = ?1",
        params![uuid.to_string()],
        |row| {
            Ok((
                vec![row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?],
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
            ))
        },
    )
    .unwrap()
}

fn stored_events(ctx: &MmArc, uuid: &Uuid) -> Vec<Json> { serde_json::from_str(&stored_columns(ctx, uuid).3).unwrap() }

fn event(name: &str, data: Json) -> Json { json!({ "event_type": name, "event_data": data }) }

fn tx(bytes: u8) -> Json { json!({ "tx_hex": hex::encode([bytes; 4]), "tx_hash": hex::encode([bytes; 32]) }) }

fn trade_fee(coin: &str, amount: &str, paid_from_trading_vol: bool) -> Json {
    json!({ "coin": coin, "amount": amount, "paid_from_trading_vol": paid_from_trading_vol })
}

fn maker_negotiation() -> Json {
    json!({
        "taker_payment_locktime": 1_700_003_600u64,
        "taker_funding_locktime": 1_700_007_200u64,
        "maker_coin_htlc_pub_from_taker": hex::encode(VALID_POINT),
        "taker_coin_htlc_pub_from_taker": hex::encode(VALID_POINT),
        "taker_secret_hash": hex::encode([0x33; 20]),
        "maker_coin_swap_contract": null,
        "taker_coin_swap_contract": null,
    })
}

fn taker_negotiation() -> Json {
    json!({
        "maker_payment_locktime": 1_700_014_400u64,
        "maker_secret_hash": hex::encode([0x44; 20]),
        "taker_coin_maker_address": "RmakerAddress",
        "maker_coin_htlc_pub_from_maker": hex::encode(VALID_POINT),
        "taker_coin_htlc_pub_from_maker": hex::encode(VALID_POINT),
        "maker_coin_swap_contract": null,
        "taker_coin_swap_contract": null,
    })
}

fn blocks() -> (u64, u64) { (100, 200) }

fn maker_initialized(paid_from_trading_vol: bool) -> Json {
    let (mb, tb) = blocks();
    event(
        "Initialized",
        json!({
            "maker_coin_start_block": mb,
            "taker_coin_start_block": tb,
            "maker_payment_trade_fee": trade_fee("M", "0.00000274", paid_from_trading_vol),
            "taker_payment_spend_trade_fee": trade_fee("T", "0.00000226", false),
        }),
    )
}

fn maker_waiting(paid_from_trading_vol: bool) -> Json {
    let (mb, tb) = blocks();
    event(
        "WaitingForTakerFunding",
        json!({
            "maker_coin_start_block": mb,
            "taker_coin_start_block": tb,
            "negotiation_data": maker_negotiation(),
            "maker_payment_trade_fee": trade_fee("M", "0.00000274", paid_from_trading_vol),
        }),
    )
}

fn taker_initialized(paid_from_trading_vol: bool) -> Json {
    let (mb, tb) = blocks();
    event(
        "Initialized",
        json!({
            "maker_coin_start_block": mb,
            "taker_coin_start_block": tb,
            "taker_payment_fee": trade_fee("T", "0.00000274", paid_from_trading_vol),
            "maker_payment_spend_fee": trade_fee("M", "0.00000226", false),
        }),
    )
}

fn taker_negotiated(paid_from_trading_vol: bool) -> Json {
    let (mb, tb) = blocks();
    event(
        "Negotiated",
        json!({
            "maker_coin_start_block": mb,
            "taker_coin_start_block": tb,
            "negotiation_data": taker_negotiation(),
            "taker_payment_fee": trade_fee("T", "0.00000274", paid_from_trading_vol),
            "maker_payment_spend_fee": trade_fee("M", "0.00000226", false),
        }),
    )
}

/// A row in the reference form (CRD ch.52 §52.10A item 2): rational amounts with `1/777`, 32 zero bytes of own key,
/// the reference events, and the algorithm `algo` with its code.
fn reference_row(swap_type: u8, events: Json, algo: SecretHashAlgo) -> FixtureRow {
    let (my_coin, other_coin) = if swap_type == MAKER_SWAP_V2_TYPE {
        ("M", "T")
    } else {
        ("T", "M")
    };
    FixtureRow {
        swap_type,
        my_coin,
        other_coin,
        events,
        amounts: ["1", "2", "0", "1/777", "0"],
        secret: OWN_VALUE.to_vec(),
        secret_hash: algo.hash_secret(&OWN_VALUE),
        algo: match algo {
            SecretHashAlgo::DHASH160 => 1,
            SecretHashAlgo::SHA256 => 2,
        },
        p2p_privkey: vec![0; 32],
        other_p2p_pub: VALID_POINT.to_vec(),
    }
}

fn reference_maker_row(algo: SecretHashAlgo, paid_from_trading_vol: bool) -> FixtureRow {
    let events = json!([
        maker_initialized(paid_from_trading_vol),
        maker_waiting(paid_from_trading_vol)
    ]);
    reference_row(MAKER_SWAP_V2_TYPE, events, algo)
}

fn reference_taker_row(algo: SecretHashAlgo, paid_from_trading_vol: bool) -> FixtureRow {
    let events = json!([
        taker_initialized(paid_from_trading_vol),
        taker_negotiated(paid_from_trading_vol)
    ]);
    reference_row(TAKER_SWAP_V2_TYPE, events, algo)
}

fn is_stored_record_parse<T: std::fmt::Debug>(
    result: Result<T, mm2_err_handle::prelude::MmError<SwapStateMachineError>>,
) -> bool {
    matches!(
        result.map_err(|e| e.into_inner()),
        Err(SwapStateMachineError::StoredRecordParse(_))
    )
}

/// The form of one stored event: an object whose first member is `event_type` and whose only other member is
/// `event_data`, missing exactly for `Completed`.
fn has_reference_envelope(event: &Json) -> bool {
    let Some(members) = event.as_object() else { return false };
    let keys: Vec<&str> = members.keys().map(|k| k.as_str()).collect();
    match keys.as_slice() {
        ["event_type"] => event["event_type"] == "Completed",
        ["event_type", "event_data"] => event["event_type"] != "Completed",
        _ => false,
    }
}

/// Whether `stored` is the event `written` with at most members added inside `event_data`, which CRD ch.52 §52.10A
/// item 7.7 allows.
fn keeps_every_member(stored: &Json, written: &Json) -> bool {
    if stored["event_type"] != written["event_type"] || !has_reference_envelope(stored) {
        return false;
    }
    match (written.get("event_data"), stored.get("event_data")) {
        (None, None) => true,
        (Some(Json::Object(written)), Some(Json::Object(stored))) => {
            written.iter().all(|(key, value)| stored.get(key) == Some(value))
        },
        _ => false,
    }
}

fn keeps_every_event(stored: &[Json], written: &[Json]) -> bool {
    stored.len() == written.len() && stored.iter().zip(written).all(|(s, w)| keeps_every_member(s, w))
}

/// An amount as this project's older records stored it: the serialised rational.
fn rational(text: &'static str) -> Json { serde_json::to_value(MmNumber::from(text)).unwrap() }

/// The swap-status answer of `request`, as JSON.
fn status_answer(ctx: &MmArc, request: super::swap_v2_rpcs::MySwapStatusRequest) -> Json {
    match block_on(my_swap_status_rpc(ctx.clone(), request)) {
        Ok(answer) => serde_json::to_value(answer).unwrap(),
        Err(_) => panic!("the status request fails"),
    }
}

// T25 --------------------------------------------------------------------------

/// T25: a maker row and a taker row in the reference form read, and the swaps resume at the state of their last
/// event with the stored algorithm; the rebuilt secret hash is the stored one (code `1`, and a code-`2` maker row).
#[test]
fn t52_25_reference_rows_read_and_resume_with_the_stored_algorithm() {
    let ctx = node();
    for algo in [SecretHashAlgo::DHASH160, SecretHashAlgo::SHA256] {
        let uuid = Uuid::new_v4();
        let row = reference_maker_row(algo, false);
        insert_row(&ctx, &uuid, &row);
        let storage = MakerSwapStorage::new(ctx.clone());
        let repr = block_on(storage.get_repr(uuid)).unwrap();
        assert_eq!(repr.secret_hash_algo, algo);
        assert_eq!(repr.dex_fee_amount, MmNumber::from((1, 777)));
        assert!(repr.p2p_keypair.is_none(), "32 zero bytes are no own key");
        assert_eq!(repr.events.len(), 2);
        assert!(matches!(
            repr.events.last(),
            Some(MakerSwapEvent::WaitingForTakerFunding { .. })
        ));

        let recreate_ctx = SwapRecreateCtx {
            maker_coin: utxo_coin(&ctx, "M"),
            taker_coin: utxo_coin(&ctx, "T"),
        };
        let (machine, _state) = block_on(MakerSwapStateMachine::recreate_machine(
            uuid,
            storage,
            repr,
            recreate_ctx,
        ))
        .unwrap();
        let machine = machine.into_inner();
        assert_eq!(machine.secret_hash_algo, algo);
        assert_eq!(
            machine.secret_hash(),
            row.secret_hash,
            "the rebuilt hash is the stored one"
        );
    }

    let uuid = Uuid::new_v4();
    let row = reference_taker_row(SecretHashAlgo::DHASH160, false);
    insert_row(&ctx, &uuid, &row);
    let storage = TakerSwapStorage::new(ctx.clone());
    let repr = block_on(storage.get_repr(uuid)).unwrap();
    assert!(matches!(repr.events.last(), Some(TakerSwapEvent::Negotiated { .. })));
    match repr.events.last() {
        Some(TakerSwapEvent::Negotiated { negotiation_data, .. }) => {
            assert_eq!(negotiation_data.taker_coin_address, "RmakerAddress");
        },
        _ => panic!("the last event is Negotiated"),
    }
    let recreate_ctx = SwapRecreateCtx {
        maker_coin: utxo_coin(&ctx, "M"),
        taker_coin: utxo_coin(&ctx, "T"),
    };
    let (machine, _state) = block_on(TakerSwapStateMachine::recreate_machine(
        uuid,
        storage,
        repr,
        recreate_ctx,
    ))
    .unwrap();
    let machine = machine.into_inner();
    assert_eq!(machine.secret_hash_algo, SecretHashAlgo::DHASH160);
    assert_eq!(machine.taker_secret_hash(), row.secret_hash);
}

// T26 --------------------------------------------------------------------------

/// The value kinds of the reason tables of CRD ch.52 §52.10A item 4.
#[derive(Clone, Copy)]
enum Value {
    None,
    Text,
    Integer,
    Secret,
}

fn reason(discriminant: &str, value: Value) -> Json {
    match value {
        Value::None => json!(discriminant),
        Value::Text => json!({ discriminant: "a reason text" }),
        Value::Integer => json!({ discriminant: 7 }),
        Value::Secret => json!({ discriminant: hex::encode([0x77; 32]) }),
    }
}

const MAKER_ABORT: &[(&str, Value)] = &[
    ("FailedToGetMakerCoinBlock", Value::Text),
    ("FailedToGetTakerCoinBlock", Value::Text),
    ("FailedToGetMakerPaymentFee", Value::Text),
    ("FailedToGetTakerPaymentSpendFee", Value::Text),
    ("BalanceCheckFailure", Value::Text),
    ("DidNotReceiveTakerNegotiation", Value::Text),
    ("TakerAbortedNegotiation", Value::Text),
    ("ReceivedInvalidTakerNegotiation", Value::None),
    ("TooLargeStartedAtDiff", Value::Integer),
    ("TakerProvidedInvalidFundingLocktime", Value::Integer),
    ("TakerProvidedInvalidPaymentLocktime", Value::Integer),
    ("FailedToParsePubkey", Value::Text),
    ("DidNotReceiveTakerFundingInfo", Value::Text),
    ("FailedToParseTakerFunding", Value::Text),
    ("TakerFundingValidationFailed", Value::Text),
    ("FailedToGenerateFundingSpend", Value::Text),
    ("FailedToSendMakerPayment", Value::Text),
    ("MakerPaymentRefundFailed", Value::Text),
];

const MAKER_REFUND: &[(&str, Value)] = &[
    ("DidNotGetTakerPayment", Value::Text),
    ("FailedToParseTakerPayment", Value::Text),
    ("TakerPaymentNotConfirmedInTime", Value::Text),
    ("DidNotGetTakerPaymentSpendPreimage", Value::Text),
    ("TakerPaymentSpendPreimageIsNotValid", Value::Text),
    ("TakerPaymentSpendNotConfirmedInTime", Value::Text),
    ("FailedToParseTakerPreimage", Value::Text),
    ("FailedToParseTakerSignature", Value::Text),
    ("TakerPaymentSpendBroadcastFailed", Value::Text),
    ("TakerFundingNotSpentInTime", Value::None),
    ("TakerFundingReclaimedTimelock", Value::None),
    ("TakerFundingReclaimedSecret", Value::Secret),
    ("ErrorOnTakerFundingSpendSearch", Value::Text),
];

const TAKER_ABORT: &[(&str, Value)] = &[
    ("FailedToGetMakerCoinBlock", Value::Text),
    ("FailedToGetTakerCoinBlock", Value::Text),
    ("FailedToGetTakerPaymentFee", Value::Text),
    ("FailedToGetMakerPaymentSpendFee", Value::Text),
    ("BalanceCheckFailure", Value::Text),
    ("DidNotReceiveMakerNegotiation", Value::Text),
    ("TooLargeStartedAtDiff", Value::Integer),
    ("FailedToParsePubkey", Value::Text),
    ("FailedToParseAddress", Value::Text),
    ("MakerProvidedInvalidLocktime", Value::Integer),
    ("SecretHashUnexpectedLen", Value::Integer),
    ("DidNotReceiveMakerNegotiated", Value::Text),
    ("MakerDidNotNegotiate", Value::Text),
    ("FailedToSendTakerFunding", Value::Text),
    ("CouldNotExtractSecret", Value::Text),
    ("FailedToSpendMakerPayment", Value::Text),
    ("TakerFundingRefundFailed", Value::Text),
    ("TakerPaymentRefundFailed", Value::Text),
];

const FUNDING_REFUND: &[(&str, Value)] = &[
    ("DidNotReceiveMakerPayment", Value::Text),
    ("FailedToParseFundingSpendPreimg", Value::Text),
    ("FailedToParseFundingSpendSig", Value::Text),
    ("FailedToSendTakerPayment", Value::Text),
    ("MakerPaymentValidationFailed", Value::Text),
    ("FundingSpendPreimageValidationFailed", Value::Text),
    ("FailedToParseMakerPayment", Value::Text),
    ("MakerPaymentNotConfirmedInTime", Value::Text),
];

const PAYMENT_REFUND: &[(&str, Value)] = &[
    ("MakerPaymentNotConfirmedInTime", Value::Text),
    ("MakerPaymentSpendNotConfirmedInTime", Value::Text),
    ("FailedToGenerateSpendPreimage", Value::Text),
    ("MakerDidNotSpendInTime", Value::Text),
];

/// Every maker event of the table of CRD ch.52 §52.10A item 4, in the reference form, with `reason` in each reason
/// member.
fn all_maker_events(refund_reason: Json, abort_reason: Json) -> Vec<Json> {
    let (mb, tb) = blocks();
    let preimage = json!({ "preimage": "cc", "signature": "dd" });
    vec![
        maker_initialized(false),
        maker_waiting(false),
        event(
            "TakerFundingReceived",
            json!({ "maker_coin_start_block": mb, "taker_coin_start_block": tb,
                    "negotiation_data": maker_negotiation(), "taker_funding": tx(0xa1),
                    "maker_payment_trade_fee": trade_fee("M", "0.00000274", false) }),
        ),
        event(
            "MakerPaymentSentFundingSpendGenerated",
            json!({ "maker_coin_start_block": mb, "taker_coin_start_block": tb,
                    "negotiation_data": maker_negotiation(), "maker_payment": tx(0xa2), "taker_funding": tx(0xa1),
                    "funding_spend_preimage": preimage }),
        ),
        event(
            "MakerPaymentRefundRequired",
            json!({ "maker_coin_start_block": mb, "taker_coin_start_block": tb,
                    "negotiation_data": maker_negotiation(), "maker_payment": tx(0xa2),
                    "reason": refund_reason.clone() }),
        ),
        event(
            "MakerPaymentRefunded",
            json!({ "maker_payment": tx(0xa2), "maker_payment_refund": tx(0xa3), "reason": refund_reason }),
        ),
        event(
            "TakerPaymentReceived",
            json!({ "maker_coin_start_block": mb, "taker_coin_start_block": tb,
                    "negotiation_data": maker_negotiation(), "maker_payment": tx(0xa2), "taker_payment": tx(0xa4) }),
        ),
        event(
            "TakerPaymentReceivedAndPreimageValidationSkipped",
            json!({ "maker_coin_start_block": mb, "taker_coin_start_block": tb,
                    "negotiation_data": maker_negotiation(), "maker_payment": tx(0xa2), "taker_payment": tx(0xa4) }),
        ),
        event(
            "TakerPaymentSpent",
            json!({ "maker_coin_start_block": mb, "taker_coin_start_block": tb, "maker_payment": tx(0xa2),
                    "taker_payment": tx(0xa4), "taker_payment_spend": tx(0xa5),
                    "negotiation_data": maker_negotiation() }),
        ),
        event("Aborted", json!({ "reason": abort_reason })),
        json!({ "event_type": "Completed" }),
    ]
}

/// Every taker event of the table of CRD ch.52 §52.10A item 4, in the reference form.
fn all_taker_events(funding_reason: Json, payment_reason: Json, abort_reason: Json) -> Vec<Json> {
    let (mb, tb) = blocks();
    let preimage = json!({ "preimage": "cc", "signature": "dd" });
    let received = json!({ "maker_coin_start_block": mb, "taker_coin_start_block": tb,
                           "negotiation_data": taker_negotiation(), "taker_funding": tx(0xb1),
                           "maker_payment": tx(0xb2), "funding_spend_preimage": preimage });
    let sent = json!({ "maker_coin_start_block": mb, "taker_coin_start_block": tb, "taker_payment": tx(0xb3),
                       "maker_payment": tx(0xb2), "negotiation_data": taker_negotiation() });
    vec![
        taker_initialized(false),
        taker_negotiated(false),
        event(
            "TakerFundingSent",
            json!({ "maker_coin_start_block": mb, "taker_coin_start_block": tb,
                    "negotiation_data": taker_negotiation(), "taker_funding": tx(0xb1) }),
        ),
        event(
            "TakerFundingRefundRequired",
            json!({ "maker_coin_start_block": mb, "taker_coin_start_block": tb,
                    "negotiation_data": taker_negotiation(), "taker_funding": tx(0xb1),
                    "reason": funding_reason.clone() }),
        ),
        event("MakerPaymentAndFundingSpendPreimgReceived", received.clone()),
        event("MakerPaymentConfirmed", received),
        event("TakerPaymentSent", sent.clone()),
        event("TakerPaymentSentAndPreimageSendingSkipped", sent),
        event(
            "TakerPaymentRefundRequired",
            json!({ "taker_payment": tx(0xb3), "negotiation_data": taker_negotiation(),
                    "reason": payment_reason.clone() }),
        ),
        event(
            "TakerPaymentSpent",
            json!({ "maker_coin_start_block": mb, "taker_coin_start_block": tb, "maker_payment": tx(0xb2),
                    "taker_payment": tx(0xb3), "taker_payment_spend": tx(0xb4),
                    "negotiation_data": taker_negotiation() }),
        ),
        event(
            "MakerPaymentSpent",
            json!({ "maker_coin_start_block": mb, "taker_coin_start_block": tb, "maker_payment": tx(0xb2),
                    "taker_payment": tx(0xb3), "taker_payment_spend": tx(0xb4), "maker_payment_spend": tx(0xb5),
                    "negotiation_data": taker_negotiation() }),
        ),
        event(
            "TakerFundingRefunded",
            json!({ "funding_tx": tx(0xb1), "funding_tx_refund": tx(0xb6), "reason": funding_reason }),
        ),
        event(
            "TakerPaymentRefunded",
            json!({ "taker_payment": tx(0xb3), "taker_payment_refund": tx(0xb7), "reason": payment_reason }),
        ),
        event("Aborted", json!({ "reason": abort_reason })),
        json!({ "event_type": "Completed" }),
    ]
}

fn fee_coins() -> FeeCoins {
    FeeCoins {
        maker: "M".to_owned(),
        taker: "T".to_owned(),
    }
}

/// The reason member of each event of `events` that has one, as `events` serialize again.
fn reasons_written<E: serde::Serialize>(events: &[E]) -> Vec<Json> {
    events
        .iter()
        .filter_map(|e| serde_json::to_value(e).unwrap()["event_data"].get("reason").cloned())
        .collect()
}

/// T26: every event of both tables and every discriminant of the five reason vocabularies reads in its own event
/// members, and serializes back to the same reason; an unknown `event_data` member is ignored; an unknown event
/// name and an unknown discriminant refuse the array.
#[test]
fn t52_26_every_event_and_every_reason_discriminant_reads() {
    let fee_coins = fee_coins();
    let max_len = MAKER_ABORT.len().max(MAKER_REFUND.len());
    for i in 0..max_len {
        let (refund, refund_kind) = MAKER_REFUND[i % MAKER_REFUND.len()];
        let (abort, abort_kind) = MAKER_ABORT[i % MAKER_ABORT.len()];
        let (refund, abort) = (reason(refund, refund_kind), reason(abort, abort_kind));
        let array = Json::from(all_maker_events(refund.clone(), abort.clone()));
        let events: Vec<MakerSwapEvent> = events_from_json(&array.to_string(), &fee_coins).unwrap();
        assert_eq!(events.len(), 11, "every maker event reads");
        assert_eq!(reasons_written(&events), vec![refund.clone(), refund, abort]);
    }
    let max_len = TAKER_ABORT.len().max(FUNDING_REFUND.len()).max(PAYMENT_REFUND.len());
    for i in 0..max_len {
        let (funding, funding_kind) = FUNDING_REFUND[i % FUNDING_REFUND.len()];
        let (payment, payment_kind) = PAYMENT_REFUND[i % PAYMENT_REFUND.len()];
        let (abort, abort_kind) = TAKER_ABORT[i % TAKER_ABORT.len()];
        let funding = reason(funding, funding_kind);
        let payment = reason(payment, payment_kind);
        let abort = reason(abort, abort_kind);
        let array = Json::from(all_taker_events(funding.clone(), payment.clone(), abort.clone()));
        let events: Vec<TakerSwapEvent> = events_from_json(&array.to_string(), &fee_coins).unwrap();
        assert_eq!(events.len(), 15, "every taker event reads");
        assert_eq!(reasons_written(&events), vec![
            funding.clone(),
            payment.clone(),
            funding,
            payment,
            abort
        ]);
    }

    // An unknown member inside `event_data` is ignored.
    let mut with_unknown = maker_waiting(false);
    with_unknown["event_data"]["member_of_a_later_version"] = json!(1);
    let array = Json::from(vec![maker_initialized(false), with_unknown]);
    let events: Vec<MakerSwapEvent> = events_from_json(&array.to_string(), &fee_coins).unwrap();
    assert_eq!(events.len(), 2);

    // An unknown event name and an unknown discriminant refuse the array.
    let array = Json::from(vec![event("EventOfNoTable", json!({}))]);
    assert!(events_from_json::<MakerSwapEvent>(&array.to_string(), &fee_coins).is_err());
    let array = Json::from(vec![event("Aborted", json!({ "reason": "DiscriminantOfNoTable" }))]);
    assert!(events_from_json::<MakerSwapEvent>(&array.to_string(), &fee_coins).is_err());
}

/// The reasons this node writes for a failed read of the first state (CRD ch.52 R12): those of the maker's list
/// (R22) and those of the taker's list (R36), each with its text.
fn start_read_reasons(swap_type: u8) -> [(&'static str, AbortReason); 4] {
    let text = || "a read error".to_owned();
    let fee_reasons = if swap_type == MAKER_SWAP_V2_TYPE {
        [
            (
                "FailedToGetMakerPaymentFee",
                AbortReason::FailedToGetMakerPaymentFee(text()),
            ),
            (
                "FailedToGetTakerPaymentSpendFee",
                AbortReason::FailedToGetTakerPaymentSpendFee(text()),
            ),
        ]
    } else {
        [
            (
                "FailedToGetTakerPaymentFee",
                AbortReason::FailedToGetTakerPaymentFee(text()),
            ),
            (
                "FailedToGetMakerPaymentSpendFee",
                AbortReason::FailedToGetMakerPaymentSpendFee(text()),
            ),
        ]
    };
    let [send_fee, receive_fee] = fee_reasons;
    [
        (
            "FailedToGetMakerCoinBlock",
            AbortReason::FailedToGetMakerCoinBlock(text()),
        ),
        (
            "FailedToGetTakerCoinBlock",
            AbortReason::FailedToGetTakerCoinBlock(text()),
        ),
        send_fee,
        receive_fee,
    ]
}

/// CRD ch.52 R12 with §52.10A items 4 and 7: the `Aborted` event of each first-state read reason is appended in the
/// reference form (a one-member object with the text), reads back with the same reason, and the record refuses
/// resume, for both roles.
#[test]
fn every_start_read_reason_is_written_in_the_reference_form_and_refuses_resume() {
    let ctx = node();
    for swap_type in [MAKER_SWAP_V2_TYPE, TAKER_SWAP_V2_TYPE] {
        for (discriminant, reason) in start_read_reasons(swap_type) {
            let uuid = Uuid::new_v4();
            let recreate_ctx = SwapRecreateCtx {
                maker_coin: utxo_coin(&ctx, "M"),
                taker_coin: utxo_coin(&ctx, "T"),
            };
            let refused = if swap_type == MAKER_SWAP_V2_TYPE {
                insert_row(&ctx, &uuid, &reference_maker_row(SecretHashAlgo::DHASH160, false));
                let mut storage = MakerSwapStorage::new(ctx.clone());
                let aborted = MakerSwapEvent::Aborted { reason: reason.clone() };
                block_on(storage.store_event(uuid, aborted.clone())).unwrap();
                let repr = block_on(storage.get_repr(uuid)).unwrap();
                assert_eq!(
                    repr.events.last().map(|e| serde_json::to_value(e).unwrap()),
                    Some(serde_json::to_value(&aborted).unwrap()),
                    "{discriminant}"
                );
                block_on(MakerSwapStateMachine::recreate_machine(
                    uuid,
                    storage,
                    repr,
                    recreate_ctx,
                ))
                .err()
                .map(|e| e.to_string())
            } else {
                insert_row(&ctx, &uuid, &reference_taker_row(SecretHashAlgo::DHASH160, false));
                let mut storage = TakerSwapStorage::new(ctx.clone());
                let aborted = TakerSwapEvent::Aborted { reason: reason.clone() };
                block_on(storage.store_event(uuid, aborted.clone())).unwrap();
                let repr = block_on(storage.get_repr(uuid)).unwrap();
                assert_eq!(
                    repr.events.last().map(|e| serde_json::to_value(e).unwrap()),
                    Some(serde_json::to_value(&aborted).unwrap()),
                    "{discriminant}"
                );
                block_on(TakerSwapStateMachine::recreate_machine(
                    uuid,
                    storage,
                    repr,
                    recreate_ctx,
                ))
                .err()
                .map(|e| e.to_string())
            };
            assert_eq!(
                stored_events(&ctx, &uuid).last(),
                Some(&event("Aborted", json!({ "reason": { discriminant: "a read error" } }))),
                "{discriminant}"
            );
            match refused {
                Some(error) => assert!(
                    error.contains("Cannot recreate from Aborted"),
                    "{discriminant}: the recreate error names the Aborted record"
                ),
                None => panic!("{discriminant}: the aborted record resumed"),
            }
        }
    }
}

// T27 --------------------------------------------------------------------------

/// T27: the row a swap of this node writes has rational amounts, the reference code and 32 zero bytes for no own
/// key; every append keeps the whole array in the reference form, also on a reference row, whose earlier events stay
/// as they were.
#[test]
fn t52_27_appends_keep_the_reference_form() {
    use super::maker_swap_v2::MakerSwapDbRepr;
    use super::SwapConfirmationsSettings;
    use rpc::v1::types::{Bytes as BytesJson, H256 as H256Json};

    let ctx = node();
    for (algo, code) in [(SecretHashAlgo::DHASH160, 1), (SecretHashAlgo::SHA256, 2)] {
        let uuid = Uuid::new_v4();
        let repr = MakerSwapDbRepr {
            maker_coin: "M".into(),
            maker_volume: MmNumber::from((3, 2)),
            maker_secret: H256Json::from(OWN_VALUE),
            maker_secret_hash: BytesJson::from(algo.hash_secret(&OWN_VALUE)),
            secret_hash_algo: algo,
            started_at: 1_700_000_000,
            lock_duration: 7200,
            taker_coin: "T".into(),
            taker_volume: MmNumber::from(2),
            taker_premium: MmNumber::from("-0.25"),
            dex_fee_amount: MmNumber::from((1, 777)),
            dex_fee_burn: MmNumber::from(0),
            conf_settings: SwapConfirmationsSettings {
                maker_coin_confs: 1,
                maker_coin_nota: false,
                taker_coin_confs: 1,
                taker_coin_nota: false,
            },
            uuid,
            p2p_keypair: None,
            events: vec![],
            taker_p2p_pub: BytesJson::from(VALID_POINT.to_vec()),
            swap_version: 2,
        };
        let mut storage = MakerSwapStorage::new(ctx.clone());
        block_on(storage.store_repr(uuid, repr)).unwrap();
        let (amounts, stored_code, p2p_privkey, _) = stored_columns(&ctx, &uuid);
        assert_eq!(amounts, vec!["3/2", "2", "-1/4", "1/777", "0"]);
        assert_eq!(stored_code, code);
        assert_eq!(p2p_privkey, vec![0; 32]);

        let (mb, tb) = blocks();
        let negotiation_data: super::swap_v2_common::StoredMakerNegotiationData =
            serde_json::from_value(maker_negotiation()).unwrap();
        for event in [
            MakerSwapEvent::Initialized {
                maker_coin_start_block: mb,
                taker_coin_start_block: tb,
                maker_payment_trade_fee: StoredTradeFee::of_coin("M", MmNumber::from("0.00000274")),
                taker_payment_spend_trade_fee: StoredTradeFee::of_coin("T", MmNumber::from("0.00000226")),
                taker_payment_spend_headroom: MmNumber::from("0.00000226"),
                maker_payment_trade_fee_reservable: Some(MmNumber::from("0.00000274")),
            },
            MakerSwapEvent::TakerFundingReceived {
                maker_coin_start_block: mb,
                taker_coin_start_block: tb,
                negotiation_data,
                taker_funding: StoredTx::with_fixed_hash(vec![0xa1; 4]),
                maker_payment_trade_fee: StoredTradeFee::of_coin("M", MmNumber::from("0.00000274")),
                taker_funding_arrived_at: Some(1_700_000_000),
            },
            MakerSwapEvent::Completed,
        ] {
            block_on(storage.store_event(uuid, event)).unwrap();
        }
        let events = stored_events(&ctx, &uuid);
        assert_eq!(events.len(), 3);
        assert!(events.iter().all(has_reference_envelope), "{events:?}");
        assert_eq!(
            events[0]["event_data"]["maker_payment_trade_fee"],
            trade_fee("M", "0.00000274", false)
        );
        assert_eq!(
            events[1]["event_data"]["taker_funding"],
            json!({
                "tx_hex": "a1a1a1a1",
                "tx_hash": hex::encode([0xab; 32]),
            })
        );
        // This project's additive member, with the arrival time of the taker funding in seconds.
        assert_eq!(
            events[1]["event_data"]["taker_funding_arrived_at"],
            json!(1_700_000_000)
        );
        let negotiation = events[1]["event_data"]["negotiation_data"].as_object().unwrap();
        assert!(negotiation.contains_key("taker_coin_htlc_pub_from_taker"));
        assert!(negotiation.contains_key("maker_coin_htlc_pub_from_taker"));
    }

    // An append to a reference row keeps every earlier event as it was stored.
    let uuid = Uuid::new_v4();
    let row = reference_maker_row(SecretHashAlgo::DHASH160, false);
    insert_row(&ctx, &uuid, &row);
    let mut storage = MakerSwapStorage::new(ctx.clone());
    block_on(storage.store_event(uuid, MakerSwapEvent::Aborted {
        reason: AbortReason::TakerAbortedNegotiation("stopped".into()),
    }))
    .unwrap();
    let events = stored_events(&ctx, &uuid);
    assert!(
        keeps_every_event(&events[..2], row.events.as_array().unwrap()),
        "the earlier events keep their members"
    );
    assert_eq!(
        events[2],
        event("Aborted", json!({ "reason": { "TakerAbortedNegotiation": "stopped" } }))
    );
    let (amounts, code, p2p_privkey, _) = stored_columns(&ctx, &uuid);
    assert_eq!((amounts[3].as_str(), code, p2p_privkey), ("1/777", 1, vec![0; 32]));
}

// T28 --------------------------------------------------------------------------

/// T28: a row with a column of a wrong width, an invalid point, a code without meaning, a hash that is not the
/// stored secret's, or an amount that is neither rational nor decimal refuses with the parse failure; its
/// kick-start records no event, takes no reservation and leaves the swap unfinished.
#[test]
fn t52_28_wrong_widths_and_codes_refuse() {
    let base = reference_maker_row(SecretHashAlgo::DHASH160, false);
    let mut bad_rows = Vec::new();
    for secret in [vec![0x5a; 31], vec![0x5a; 33]] {
        let mut row = base.clone();
        row.secret_hash = SecretHashAlgo::DHASH160.hash_secret(&secret);
        row.secret = secret;
        bad_rows.push(row);
    }
    for p2p_privkey in [vec![0x11; 31], vec![0x11; 33]] {
        bad_rows.push(FixtureRow {
            p2p_privkey,
            ..base.clone()
        });
    }
    let mut invalid_point = VALID_POINT.to_vec();
    invalid_point[0] = 0x05;
    for other_p2p_pub in [VALID_POINT[..32].to_vec(), invalid_point] {
        bad_rows.push(FixtureRow {
            other_p2p_pub,
            ..base.clone()
        });
    }
    for algo in [3, -1] {
        bad_rows.push(FixtureRow { algo, ..base.clone() });
    }
    bad_rows.push(FixtureRow {
        secret_hash: vec![0x99; 20],
        ..base.clone()
    });
    bad_rows.push(FixtureRow {
        amounts: ["1", "2", "0", "1/0", "0"],
        ..base.clone()
    });
    bad_rows.push(FixtureRow {
        amounts: ["1", "2", "0", "1.5/3", "0"],
        ..base.clone()
    });

    let ctx = node();
    let mut uuids = Vec::new();
    for row in &bad_rows {
        let uuid = Uuid::new_v4();
        insert_row(&ctx, &uuid, row);
        let storage = MakerSwapStorage::new(ctx.clone());
        assert!(
            is_stored_record_parse(block_on(storage.get_repr(uuid))),
            "a bad row refuses"
        );
        uuids.push(uuid);
    }

    let needed = block_on(swap_kick_starts(ctx.clone())).unwrap();
    assert!(needed.is_empty(), "no coin is asked for a refused row");
    assert_eq!(get_locked_amount(&ctx, "M"), MmNumber::from(0));
    assert_eq!(get_locked_amount(&ctx, "T"), MmNumber::from(0));
    let unfinished = block_on(MakerSwapStorage::new(ctx.clone()).get_unfinished()).unwrap();
    for (uuid, row) in uuids.iter().zip(&bad_rows) {
        assert!(unfinished.contains(uuid), "a refused row stays unfinished");
        assert_eq!(
            stored_events(&ctx, uuid),
            *row.events.as_array().unwrap(),
            "no event is recorded"
        );
    }
}

// T29 --------------------------------------------------------------------------

/// T29: the status answer of the reference rows returns `1/777` with `decimal` cut at the coin's decimals and with
/// `rational` and `fraction` exact, and their events in the reference form.
#[test]
fn t52_29_the_status_answer_reads_rational_amounts() {
    let ctx = node();
    for row in [
        reference_maker_row(SecretHashAlgo::DHASH160, false),
        reference_taker_row(SecretHashAlgo::DHASH160, false),
    ] {
        let uuid = Uuid::new_v4();
        insert_row(&ctx, &uuid, &row);
        let request = serde_json::from_value(json!({ "uuid": uuid })).unwrap();
        let answer = status_answer(&ctx, request);
        let dex_fee = &answer["swap_data"]["dex_fee"];
        assert_eq!(dex_fee["decimal"], "0.001287");
        assert_eq!(dex_fee["rational"], json!([[1, [1]], [1, [777]]]));
        assert_eq!(dex_fee["fraction"], json!({ "numer": "1", "denom": "777" }));
        let events = answer["swap_data"]["events"].as_array().unwrap();
        assert!(
            keeps_every_event(events, row.events.as_array().unwrap()),
            "the answer events are in the reference form"
        );
    }
}

// T31 --------------------------------------------------------------------------

/// T31: an older-shape row of this project reads (decimal amounts, code `0`, empty own key, one-member events with
/// bare hex, bare-number trade fees and the old member names), and the next append rewrites its events in the
/// newest form with the transaction identifiers filled in by the coin; the columns stay as written (CRD ch.52, the
/// status note of 2026-12-22 after §52.10A, items 2 and 3).
#[test]
fn t52_31_an_older_row_reads_and_its_events_are_rewritten_at_the_next_append() {
    let ctx = node();
    let old_negotiation = json!({
        "taker_payment_locktime": 1_700_003_600u64,
        "taker_funding_locktime": 1_700_007_200u64,
        "maker_coin_htlc_pub": hex::encode(VALID_POINT),
        "taker_coin_htlc_pub": hex::encode(VALID_POINT),
        "taker_secret_hash": hex::encode([0x33; 20]),
        "maker_coin_swap_contract": null,
        "taker_coin_swap_contract": null,
    });
    let events = json!([
        { "Initialized": { "maker_coin_start_block": 100, "taker_coin_start_block": 200,
                           "maker_payment_trade_fee": rational("0.00000274"),
                           "taker_payment_spend_trade_fee": rational("0.00000226"),
                           "taker_payment_spend_headroom": rational("0.00000226"),
                           "maker_payment_trade_fee_reservable": rational("0.00000274") } },
        { "TakerFundingReceived": { "maker_coin_start_block": 100, "taker_coin_start_block": 200,
                                    "negotiation_data": old_negotiation, "taker_funding": UTXO_TX_HEX,
                                    "maker_payment_trade_fee": rational("0.00000274") } },
    ]);
    let row = FixtureRow {
        swap_type: MAKER_SWAP_V2_TYPE,
        my_coin: "M",
        other_coin: "T",
        events,
        amounts: ["0.1", "0.2", "0", "0.0001", "0"],
        secret: OWN_VALUE.to_vec(),
        secret_hash: SecretHashAlgo::DHASH160.hash_secret(&OWN_VALUE),
        algo: 0,
        p2p_privkey: Vec::new(),
        other_p2p_pub: VALID_POINT.to_vec(),
    };
    let uuid = Uuid::new_v4();
    insert_row(&ctx, &uuid, &row);
    let before = stored_columns(&ctx, &uuid);

    let mut storage = MakerSwapStorage::new(ctx.clone());
    let repr = block_on(storage.get_repr(uuid)).unwrap();
    assert_eq!(repr.secret_hash_algo, SecretHashAlgo::DHASH160);
    assert_eq!(repr.maker_volume, MmNumber::from("0.1"));
    assert!(repr.p2p_keypair.is_none());

    // The running swap has its coins.
    let taker_coin = utxo_coin(&ctx, "T");
    let coins_ctx = coins::CoinsContext::from_ctx(&ctx).unwrap();
    block_on(coins_ctx.add_coin(MmCoinEnum::UtxoCoin(taker_coin.clone()))).unwrap();
    let expected_id = taker_coin
        .tx_enum_from_bytes(&hex::decode(UTXO_TX_HEX).unwrap())
        .unwrap()
        .tx_hash();

    block_on(storage.store_event(uuid, MakerSwapEvent::Aborted {
        reason: AbortReason::TakerAbortedNegotiation("stopped".into()),
    }))
    .unwrap();
    let after = stored_columns(&ctx, &uuid);
    assert_eq!(
        (&after.0, after.1, &after.2),
        (&before.0, before.1, &before.2),
        "the columns stay as written"
    );
    let events = stored_events(&ctx, &uuid);
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(has_reference_envelope), "{events:?}");
    assert_eq!(
        events[0]["event_data"]["maker_payment_trade_fee"],
        trade_fee("M", "0.00000274", false)
    );
    assert_eq!(
        events[0]["event_data"]["taker_payment_spend_trade_fee"],
        trade_fee("T", "0.00000226", false)
    );
    assert_eq!(events[1]["event_data"]["taker_funding"]["tx_hex"], UTXO_TX_HEX);
    assert_eq!(
        events[1]["event_data"]["taker_funding"]["tx_hash"],
        json!(hex::encode(&expected_id.0))
    );
    assert_eq!(events[1]["event_data"]["taker_funding"]["tx_hash"], UTXO_TX_ID);
    let negotiation = events[1]["event_data"]["negotiation_data"].as_object().unwrap();
    assert!(negotiation.contains_key("maker_coin_htlc_pub_from_taker"));
    assert!(!negotiation.contains_key("maker_coin_htlc_pub"));
}

/// T31: a bare-number trade fee of an older record reads with the platform coin of its leg, by the coins
/// configuration (CRD ch.52, the status note of 2026-12-22 after §52.10A, item 2).
#[test]
fn t52_31_an_older_trade_fee_reads_with_the_platform_coin_of_its_leg() {
    let ctx = node();
    let fee_coins = FeeCoins::from_conf(&ctx, "M", "TKN");
    assert_eq!((fee_coins.maker.as_str(), fee_coins.taker.as_str()), ("M", "ETH"));
    let older = json!([{ "Initialized": { "maker_coin_start_block": 1, "taker_coin_start_block": 2,
                                          "taker_payment_fee": rational("0.5"),
                                          "maker_payment_spend_fee": "0.25" } }]);
    let events = normalized_events(&older.to_string(), &fee_coins).unwrap();
    assert_eq!(
        events[0]["event_data"]["taker_payment_fee"],
        trade_fee("ETH", "0.5", false)
    );
    assert_eq!(
        events[0]["event_data"]["maker_payment_spend_fee"],
        trade_fee("M", "0.25", false)
    );
}

/// T31: the algorithm code is read in its reference meaning first, then in this project's old meaning, and refused
/// when the stored hash matches neither (CRD ch.52 §52.10A item 7.2; the status note of 2026-12-22 after §52.10A,
/// item 4).
#[test]
fn t52_31_the_algorithm_code_is_checked_against_the_stored_hash() {
    let ripemd = SecretHashAlgo::DHASH160.hash_secret(&OWN_VALUE);
    let sha256 = SecretHashAlgo::SHA256.hash_secret(&OWN_VALUE);
    let read = |code, hash: &[u8]| secret_hash_algo_from_row(code, &OWN_VALUE, hash);
    assert_eq!(
        read(1, &ripemd),
        Ok(SecretHashAlgo::DHASH160),
        "code 1 with a reference hash"
    );
    assert_eq!(
        read(1, &sha256),
        Ok(SecretHashAlgo::SHA256),
        "code 1 in the old meaning"
    );
    assert_eq!(read(0, &ripemd), Ok(SecretHashAlgo::DHASH160), "code 0");
    assert_eq!(read(2, &sha256), Ok(SecretHashAlgo::SHA256), "code 2");
    assert!(read(1, &[0x99; 20]).is_err(), "a hash that matches neither");
    assert!(read(0, &sha256).is_err(), "code 0 has no SHA-256 meaning");
    assert!(read(2, &ripemd).is_err(), "code 2 has no RIPEMD-160 meaning");
    assert!(read(3, &ripemd).is_err(), "code 3 has no meaning");
}

/// T31: the amount columns: rational text written in lowest terms, read as rational text or as an older decimal
/// (CRD ch.52 §52.10A item 7.1; the status note of 2026-12-22 after §52.10A, item 2).
#[test]
fn t52_31_the_amount_columns_are_rational_text() {
    assert_eq!(amount_to_text(&MmNumber::from((2, 1554))), "1/777");
    assert_eq!(amount_to_text(&MmNumber::from("-1.5")), "-3/2");
    assert_eq!(amount_to_text(&MmNumber::from(5)), "5");
    assert_eq!(amount_to_text(&MmNumber::from("0.1")), "1/10");
    assert_eq!(amount_from_text("1/777"), Ok(MmNumber::from((1, 777))));
    assert_eq!(amount_from_text("0.1"), Ok(MmNumber::from((1, 10))));
    assert!(amount_from_text("1/0").is_err());
    assert!(amount_from_text("one").is_err());
}

/// T31: a resumed reference swap takes the reservable part of its fee from the trade-fee object: zero when the fee
/// is paid out of the trading volume, the amount otherwise; the headroom is zero (CRD ch.52 §52.10A item 7.4; the
/// status note of 2026-12-22 after §52.10A, item 5). Its volume is reserved again at the kick-start.
#[test]
fn t52_31_a_resumed_reference_swap_reserves_by_paid_from_trading_vol() {
    for paid_from_trading_vol in [false, true] {
        let expected_fee = if paid_from_trading_vol {
            MmNumber::from(0)
        } else {
            MmNumber::from("0.00000274")
        };

        let ctx = node();
        let uuid = Uuid::new_v4();
        insert_row(
            &ctx,
            &uuid,
            &reference_maker_row(SecretHashAlgo::DHASH160, paid_from_trading_vol),
        );
        let storage = MakerSwapStorage::new(ctx.clone());
        let repr = block_on(storage.get_repr(uuid)).unwrap();
        match &repr.events[0] {
            MakerSwapEvent::Initialized {
                maker_payment_trade_fee,
                maker_payment_trade_fee_reservable,
                taker_payment_spend_headroom,
                ..
            } => {
                assert_eq!(*taker_payment_spend_headroom, MmNumber::from(0));
                assert_eq!(
                    maker_payment_fee_reservable(maker_payment_trade_fee, maker_payment_trade_fee_reservable),
                    expected_fee
                );
            },
            _ => panic!("the first event is Initialized"),
        }
        let last = repr.events.last().unwrap().clone();
        let recreate_ctx = SwapRecreateCtx {
            maker_coin: utxo_coin(&ctx, "M"),
            taker_coin: utxo_coin(&ctx, "T"),
        };
        let (machine, _) = block_on(MakerSwapStateMachine::recreate_machine(
            uuid,
            storage,
            repr,
            recreate_ctx,
        ))
        .unwrap();
        let mut machine = machine.into_inner();
        assert_eq!(machine.maker_payment_trade_fee_reservable, expected_fee);
        assert_eq!(machine.taker_payment_spend_headroom, MmNumber::from(0));
        machine.on_kickstart_event(last);
        assert!(
            get_locked_amount(&ctx, "M") >= MmNumber::from(1),
            "the maker volume is reserved"
        );
        assert_eq!(get_locked_amount(&ctx, "T"), MmNumber::from(0));

        let ctx = node();
        let uuid = Uuid::new_v4();
        insert_row(
            &ctx,
            &uuid,
            &reference_taker_row(SecretHashAlgo::DHASH160, paid_from_trading_vol),
        );
        let storage = TakerSwapStorage::new(ctx.clone());
        let repr = block_on(storage.get_repr(uuid)).unwrap();
        match &repr.events[0] {
            TakerSwapEvent::Initialized {
                taker_payment_fee,
                taker_payment_fee_reservable: stored_part,
                ..
            } => assert_eq!(
                taker_payment_fee_reservable(taker_payment_fee, stored_part),
                expected_fee
            ),
            _ => panic!("the first event is Initialized"),
        }
        let last = repr.events.last().unwrap().clone();
        let recreate_ctx = SwapRecreateCtx {
            maker_coin: utxo_coin(&ctx, "M"),
            taker_coin: utxo_coin(&ctx, "T"),
        };
        let (machine, _) = block_on(TakerSwapStateMachine::recreate_machine(
            uuid,
            storage,
            repr,
            recreate_ctx,
        ))
        .unwrap();
        let mut machine = machine.into_inner();
        assert_eq!(machine.taker_payment_fee_reservable, expected_fee);
        machine.on_kickstart_event(last);
        assert!(
            get_locked_amount(&ctx, "T") >= MmNumber::from(2),
            "the taker volume is reserved"
        );
        assert_eq!(get_locked_amount(&ctx, "M"), MmNumber::from(0));
    }
}

/// T31: `TakerFundingReclaimedSecret` reads, shows in the status answer as stored, and is printed by neither the
/// display nor the debug form of the reason or its event (CRD ch.52, the status note of 2026-12-22 after §52.10A,
/// item 6).
#[test]
fn t52_31_the_reclaimed_funding_secret_reads_and_is_not_printed() {
    let ctx = node();
    let revealed = hex::encode([0x77; 32]);
    let refunded = event(
        "MakerPaymentRefunded",
        json!({ "maker_payment": tx(0xa2), "maker_payment_refund": tx(0xa3),
                "reason": { "TakerFundingReclaimedSecret": revealed } }),
    );
    let events = json!([maker_initialized(false), refunded]);
    let uuid = Uuid::new_v4();
    insert_row(
        &ctx,
        &uuid,
        &reference_row(MAKER_SWAP_V2_TYPE, events, SecretHashAlgo::DHASH160),
    );

    let repr = block_on(MakerSwapStorage::new(ctx.clone()).get_repr(uuid)).unwrap();
    let last = repr.events.last().unwrap();
    let reason = match last {
        MakerSwapEvent::MakerPaymentRefunded { reason, .. } => reason,
        _ => panic!("the last event is MakerPaymentRefunded"),
    };
    assert!(matches!(reason, AbortReason::TakerFundingReclaimedSecret(_)));
    for printed in [format!("{}", reason), format!("{:?}", reason), format!("{:?}", last)] {
        assert!(!printed.contains(&revealed), "the secret is not printed");
    }

    let request = serde_json::from_value(json!({ "uuid": uuid })).unwrap();
    let answer = status_answer(&ctx, request);
    assert_eq!(
        answer["swap_data"]["events"][1]["event_data"]["reason"]["TakerFundingReclaimedSecret"],
        json!(revealed)
    );
}

// T2: the saved sends beside the record ----------------------------------------------------

/// A maker row in the reference form whose last event is `TakerFundingReceived`: the state that sends the maker
/// payment.
fn reference_maker_row_at_the_payment(algo: SecretHashAlgo) -> FixtureRow {
    let (mb, tb) = blocks();
    let received = event(
        "TakerFundingReceived",
        json!({ "maker_coin_start_block": mb, "taker_coin_start_block": tb,
                "negotiation_data": maker_negotiation(), "taker_funding": tx(0xa1),
                "maker_payment_trade_fee": trade_fee("M", "0.00000274", false) }),
    );
    let events = json!([maker_initialized(false), maker_waiting(false), received]);
    reference_row(MAKER_SWAP_V2_TYPE, events, algo)
}

/// Every column of the row of the swap `uuid`, as stored.
fn whole_row(ctx: &MmArc, uuid: &Uuid) -> Vec<db_common::sqlite::rusqlite::types::Value> {
    let conn = ctx.sqlite_connection();
    conn.query_row(
        "SELECT * FROM my_swaps WHERE uuid = ?1",
        params![uuid.to_string()],
        |row| (0..row.as_ref().column_count()).map(|i| row.get(i)).collect(),
    )
    .unwrap()
}

/// T2 with a record of another node: a reference taker row whose last event is `Negotiated` and a reference maker
/// row whose last event is `TakerFundingReceived` resume at the state that sends, and the file of the saved sends
/// answers that nothing is saved, so the state sends a new transaction, saved first.
#[test]
fn t52_2_a_reference_row_at_a_send_state_resumes_with_no_saved_send() {
    use super::swap_v2_signed_store::{saved_maker_payment, saved_taker_funding, signed_sends_dir};

    let ctx = node();
    let taker_uuid = Uuid::new_v4();
    insert_row(&ctx, &taker_uuid, &reference_taker_row(SecretHashAlgo::DHASH160, false));
    let storage = TakerSwapStorage::new(ctx.clone());
    let repr = block_on(storage.get_repr(taker_uuid)).unwrap();
    assert!(matches!(repr.events.last(), Some(TakerSwapEvent::Negotiated { .. })));
    let recreate_ctx = SwapRecreateCtx {
        maker_coin: utxo_coin(&ctx, "M"),
        taker_coin: utxo_coin(&ctx, "T"),
    };
    block_on(TakerSwapStateMachine::recreate_machine(
        taker_uuid,
        storage,
        repr,
        recreate_ctx,
    ))
    .unwrap();
    assert!(block_on(saved_taker_funding(&ctx, &taker_uuid)).unwrap().is_none());

    let maker_uuid = Uuid::new_v4();
    insert_row(
        &ctx,
        &maker_uuid,
        &reference_maker_row_at_the_payment(SecretHashAlgo::DHASH160),
    );
    let storage = MakerSwapStorage::new(ctx.clone());
    let repr = block_on(storage.get_repr(maker_uuid)).unwrap();
    assert!(matches!(
        repr.events.last(),
        Some(MakerSwapEvent::TakerFundingReceived { .. })
    ));
    let recreate_ctx = SwapRecreateCtx {
        maker_coin: utxo_coin(&ctx, "M"),
        taker_coin: utxo_coin(&ctx, "T"),
    };
    block_on(MakerSwapStateMachine::recreate_machine(
        maker_uuid,
        storage,
        repr,
        recreate_ctx,
    ))
    .unwrap();
    assert!(block_on(saved_maker_payment(&ctx, &maker_uuid)).unwrap().is_none());
    assert!(!signed_sends_dir(&ctx).exists(), "a resume wrote a file of saved sends");
}

/// A save of the funding and of the maker payment leaves every column of both rows, `events_json` among them,
/// byte-identical: an older node, and a reader in the reference form, see the record of today.
#[test]
fn t52_2_a_saved_send_leaves_the_row_and_its_events_unchanged() {
    use super::swap_v2_common::StoredTxPreimage;
    use super::swap_v2_signed_store::{maker_payment_save, signed_sends_path, taker_funding_save};

    let ctx = node();
    let (taker_uuid, maker_uuid) = (Uuid::new_v4(), Uuid::new_v4());
    insert_row(&ctx, &taker_uuid, &reference_taker_row(SecretHashAlgo::DHASH160, false));
    insert_row(
        &ctx,
        &maker_uuid,
        &reference_maker_row_at_the_payment(SecretHashAlgo::SHA256),
    );
    let before = (whole_row(&ctx, &taker_uuid), whole_row(&ctx, &maker_uuid));

    let taker_save = taker_funding_save(&ctx, taker_uuid).unwrap().save();
    block_on(taker_save(hex::decode(UTXO_TX_HEX).unwrap())).unwrap();
    let preimage = StoredTxPreimage {
        preimage: vec![0xcc; 4].into(),
        signature: vec![0xdd; 4].into(),
    };
    let maker_save = maker_payment_save(&ctx, maker_uuid, preimage).unwrap().save();
    block_on(maker_save(hex::decode(UTXO_TX_HEX).unwrap())).unwrap();

    assert!(signed_sends_path(&ctx, &taker_uuid).is_file() && signed_sends_path(&ctx, &maker_uuid).is_file());
    let after = (whole_row(&ctx, &taker_uuid), whole_row(&ctx, &maker_uuid));
    assert_eq!(after, before, "a save changed a row");
    let file = std::fs::read_to_string(signed_sends_path(&ctx, &taker_uuid)).unwrap();
    assert!(!stored_columns(&ctx, &taker_uuid).3.contains(UTXO_TX_HEX) && file.contains(UTXO_TX_HEX));
}

// The premium the status shows ----------------------------------------------------------------

/// The `premium` of the status answer and of the list of recent swaps for the only swap `uuid` of the node, as
/// decimal text.
fn shown_premiums(ctx: &MmArc, uuid: &Uuid) -> (Json, Json) {
    let request = serde_json::from_value(json!({ "uuid": uuid })).unwrap();
    let status = status_answer(ctx, request);
    let recent = match block_on(super::swap_v2_rpcs::my_recent_swaps_rpc(
        ctx.clone(),
        serde_json::from_value(json!({})).unwrap(),
    )) {
        Ok(answer) => serde_json::to_value(answer).unwrap(),
        Err(_) => panic!("the list of recent swaps fails"),
    };
    (
        status["swap_data"]["premium"]["decimal"].clone(),
        recent["swaps"][0]["swap_data"]["premium"]["decimal"].clone(),
    )
}

/// A reference taker row whose `Initialized` event holds the premium `premium` (none when `None`), with the premium
/// column `column`.
fn taker_row_with_premium(premium: Option<&str>, column: &'static str) -> FixtureRow {
    let mut initialized = taker_initialized(false);
    if let Some(premium) = premium {
        initialized["event_data"]["taker_premium"] = json!(premium);
    }
    let mut row = reference_row(
        TAKER_SWAP_V2_TYPE,
        json!([initialized, taker_negotiated(false)]),
        SecretHashAlgo::DHASH160,
    );
    row.amounts[2] = column;
    row
}

/// A reference maker row whose last event is `MakerPaymentSentFundingSpendGenerated`, holding the premium of the
/// validated funding `premium` (none when `None`), with the premium column `column`.
fn maker_row_with_premium(premium: Option<&str>, column: &'static str) -> FixtureRow {
    let (mb, tb) = blocks();
    let mut sent = event(
        "MakerPaymentSentFundingSpendGenerated",
        json!({ "maker_coin_start_block": mb, "taker_coin_start_block": tb,
                "negotiation_data": maker_negotiation(), "maker_payment": tx(0xb1), "taker_funding": tx(0xa1),
                "funding_spend_preimage": { "preimage": hex::encode([0xcc; 4]), "signature": hex::encode([0xdd; 4]) } }),
    );
    if let Some(premium) = premium {
        sent["event_data"]["taker_funding_premium"] = json!(premium);
    }
    let mut row = reference_row(
        MAKER_SWAP_V2_TYPE,
        json!([maker_initialized(false), maker_waiting(false), sent]),
        SecretHashAlgo::DHASH160,
    );
    row.amounts[2] = column;
    row
}

/// The taker's status and list show the premium of its `Initialized` event; a record whose event has no premium, or
/// one of zero, shows the column as before. The record is not changed by the answer.
#[test]
fn the_taker_status_and_list_show_the_premium_of_the_initialized_event() {
    for (row, expected) in [
        (taker_row_with_premium(Some("0.00000496"), "0"), "0.00000496"),
        (taker_row_with_premium(None, "0.1"), "0.1"),
        (taker_row_with_premium(Some("0"), "0.1"), "0.1"),
        (taker_row_with_premium(None, "0"), "0"),
    ] {
        let ctx = node();
        let uuid = Uuid::new_v4();
        insert_row(&ctx, &uuid, &row);
        let before = whole_row(&ctx, &uuid);
        let (status, recent) = shown_premiums(&ctx, &uuid);
        assert!(status == json!(expected), "the taker status shows another premium");
        assert!(recent == json!(expected), "the taker list shows another premium");
        assert!(whole_row(&ctx, &uuid) == before, "the answer changed the record");
    }
}

/// The maker's status and list show the premium its `MakerPaymentSentFundingSpendGenerated` event holds; a record
/// whose event has none, or that has no such event, shows the column as before.
#[test]
fn the_maker_status_and_list_show_the_premium_of_the_validated_funding() {
    for (row, expected) in [
        (maker_row_with_premium(Some("0.00000500"), "0"), "0.000005"),
        (maker_row_with_premium(None, "0.1"), "0.1"),
        (reference_maker_row(SecretHashAlgo::DHASH160, false), "0"),
    ] {
        let ctx = node();
        let uuid = Uuid::new_v4();
        insert_row(&ctx, &uuid, &row);
        let before = whole_row(&ctx, &uuid);
        let (status, recent) = shown_premiums(&ctx, &uuid);
        assert!(status == json!(expected), "the maker status shows another premium");
        assert!(recent == json!(expected), "the maker list shows another premium");
        assert!(whole_row(&ctx, &uuid) == before, "the answer changed the record");
    }
}

/// The maker's `MakerPaymentSentFundingSpendGenerated` event writes the premium only when it has one, and an event
/// written without it reads as none.
#[test]
fn the_maker_premium_member_is_additive() {
    let row = maker_row_with_premium(None, "0");
    let sent = row.events[2].clone();
    let event: MakerSwapEvent = serde_json::from_value(sent).unwrap();
    assert!(matches!(
        &event,
        MakerSwapEvent::MakerPaymentSentFundingSpendGenerated {
            taker_funding_premium: None,
            ..
        }
    ));
    let written = serde_json::to_value(&event).unwrap();
    assert!(
        written["event_data"].get("taker_funding_premium").is_none(),
        "an event without the premium writes the member"
    );
    let row = maker_row_with_premium(Some("0.00000500"), "0");
    let event: MakerSwapEvent = serde_json::from_value(row.events[2].clone()).unwrap();
    assert!(matches!(
        &event,
        MakerSwapEvent::MakerPaymentSentFundingSpendGenerated {
            taker_funding_premium: Some(premium),
            ..
        } if *premium == MmNumber::from("0.000005")
    ));
}
