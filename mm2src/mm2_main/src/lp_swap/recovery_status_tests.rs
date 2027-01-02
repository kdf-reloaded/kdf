//! Tests of the recovery record at the end of `recover_funds_of_swap` and of `my_swap_recovery_status` (CRD ch.51
//! §51.6H; T44 items 2 and 10, T45, T46). No coin is activated, no network is used.

use super::maker_swap_v2::MakerSwapEvent as MakerV2Event;
use super::recovery_record::{load_attempts, logged_lines_naming, record_attempt, RecoveryBroadcast, RecoveryEntry,
                             RecoveryOrigin, RefusedTx};
use super::recovery_status::{FailedSend, RecordedSource, RecordedTransaction, SwapRecordVersion,
                             SwapRecoveryStatusError, SwapRole};
use super::swap_v2_common::{AbortReason, MakerSwapStorage, RecoveryInFlight, StoredTx, RECOVERY_IN_FLIGHT};
use super::taker_swap::{TakerSavedEvent, TakerSwapEvent};
use super::terminal_report_tests::{record, Outcome, Role};
use super::*;
use common::block_on;
use db_common::sqlite::rusqlite::Connection;
use mm2_core::mm_ctx::MmCtxBuilder;
use mm2_state_machine::storable_state_machine::StateMachineStorage;
use serde_json::json;
use std::sync::{Arc, Mutex};

#[path = "one_host_v2_tests.rs"] mod one_host_v2;

/// A node with an in-memory swap index and a directory for the swap records, removed when it is dropped.
struct Node {
    ctx: MmArc,
    dbdir: std::path::PathBuf,
}

impl Node {
    fn new() -> Node { Node::build(MmCtxBuilder::default()) }

    /// A node with a key pair and the stub coins RIN and KMD activated, so that an attempt reaches the coins.
    fn with_coins() -> Node {
        let key_pair = crypto::privkey::key_pair_from_seed("a node whose recovery reaches the stub coins").unwrap();
        let node = Node::build(MmCtxBuilder::default().with_secp256k1_key_pair(key_pair));
        let coins_ctx = coins::CoinsContext::from_ctx(&node.ctx).unwrap();
        for ticker in ["RIN", "KMD"] {
            block_on(coins_ctx.add_coin(coins::MmCoinEnum::Test(coins::TestCoin::new(ticker)))).unwrap();
        }
        node
    }

    fn build(builder: MmCtxBuilder) -> Node {
        let dbdir = std::env::temp_dir().join(format!("kdf-recovery-status-{}", Uuid::new_v4()));
        let ctx = builder
            .with_conf(json!({ "netid": 8762, "dbdir": dbdir.to_string_lossy() }))
            .into_mm_arc();
        let _ = ctx
            .sqlite_connection
            .pin(Arc::new(Mutex::new(Connection::open_in_memory().unwrap())));
        block_on(crate::mm2::database::init_and_migrate_db(&ctx)).unwrap();
        std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
        Node { ctx, dbdir }
    }

    /// Saves a finished legacy swap of `role` for RIN (maker coin) and KMD (taker coin) and returns its uuid.
    fn save_legacy(&self, role: Role) -> Uuid {
        let uuid = Uuid::new_v4();
        block_on(record(uuid, role, "RIN", "KMD", Outcome::Success, false).save_to_db(&self.ctx)).unwrap();
        uuid
    }

    fn saved_bytes(&self, uuid: &Uuid) -> Vec<u8> { std::fs::read(my_swap_file_path(&self.ctx, uuid)).unwrap() }

    fn record_path(&self, uuid: &Uuid) -> std::path::PathBuf {
        self.ctx
            .dbdir()
            .join("SWAPS")
            .join("RECOVERY")
            .join(format!("{uuid}.json"))
    }

    fn recover(&self, uuid: &Uuid) -> Result<Response<Vec<u8>>, String> {
        block_on(recover_funds_of_swap(
            self.ctx.clone(),
            json!({ "params": { "uuid": uuid } }),
        ))
    }

    fn status(&self, uuid: &Uuid) -> Result<recovery_status::SwapRecoveryStatus, MmError<SwapRecoveryStatusError>> {
        block_on(swap_recovery_status_core(
            self.ctx.clone(),
            recovery_status::SwapRecoveryStatusRequest {
                uuid: *uuid,
                options: Default::default(),
            },
        ))
    }

    fn entries(&self, uuid: &Uuid) -> Vec<RecoveryEntry> { block_on(load_attempts(&self.ctx, uuid)).unwrap() }

    /// Every file under `SWAPS` of the node's database directory with its bytes, by path.
    fn files_under_swaps(&self) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
        fn collect(dir: &std::path::Path, files: &mut std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect(&path, files);
                } else {
                    files.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        let mut files = std::collections::BTreeMap::new();
        collect(&self.ctx.dbdir().join("SWAPS"), &mut files);
        files
    }
}

impl Drop for Node {
    fn drop(&mut self) { std::fs::remove_dir_all(&self.dbdir).ok(); }
}

/// T44 items 2, 10 and 11, maker and taker: a call that ends before its first stage (a coin of the swap is not
/// activated) writes an entry without `stage`, with `broadcast` `none` and the answered text; the saved swap keeps its
/// bytes.
#[test]
fn an_attempt_without_an_activated_coin_is_recorded_without_a_stage() {
    let node = Node::new();
    for role in [Role::Maker, Role::Taker] {
        let uuid = node.save_legacy(role);
        let saved_before = node.saved_bytes(&uuid);
        let text = match node.recover(&uuid) {
            Ok(_) => panic!("a coin is not activated, the call is refused"),
            Err(text) => text,
        };
        assert!(text.ends_with("Coin RIN is not activated"));
        let entries = node.entries(&uuid);
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.stage, None);
        assert_eq!(entry.broadcast, RecoveryBroadcast::None);
        assert_eq!(entry.error.as_deref(), Some(text.as_str()));
        assert!(entry.action.is_none() && entry.coin.is_none() && entry.tx_hash.is_none() && entry.tx_hex.is_none());
        assert_eq!(logged_lines_naming(&uuid), vec![entry.recorded_line(&uuid)]);
        assert_eq!(
            entry.recorded_line(&uuid),
            format!("Swap {uuid}: recovery attempt recorded: broadcast none")
        );
        assert_eq!(node.saved_bytes(&uuid), saved_before);
    }
}

/// T44 item 6 through the call: three equal refusals in a row leave one entry with `repeats` 3, the `started_at` of
/// the first and the `ended_at` of the third.
#[test]
fn equal_refusals_through_the_call_are_one_entry() {
    let node = Node::new();
    let uuid = node.save_legacy(Role::Maker);
    let mut first_started_at = None;
    for _ in 0..3 {
        assert!(node.recover(&uuid).is_err());
        first_started_at.get_or_insert(node.entries(&uuid)[0].started_at);
    }
    let entries = node.entries(&uuid);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].repeats, 3);
    assert_eq!(Some(entries[0].started_at), first_started_at);
    assert!(entries[0].ended_at >= entries[0].started_at);
    assert_eq!(logged_lines_naming(&uuid).len(), 3);
}

/// T45: a second call while an attempt of the same legacy swap runs is answered at once with the text of the guard,
/// writes no entry and changes nothing; after the first has ended a further call runs. `recovery_running` follows the
/// guard (T46).
#[test]
fn a_second_call_while_one_runs_is_refused_and_writes_nothing() {
    let node = Node::new();
    let uuid = node.save_legacy(Role::Taker);
    let saved_before = node.saved_bytes(&uuid);
    let running = RecoveryInFlight::enter(uuid).unwrap();
    assert!(node.status(&uuid).unwrap().recovery_running);
    match node.recover(&uuid) {
        Ok(_) => panic!("the second call is refused"),
        Err(text) => assert_eq!(text, RECOVERY_IN_FLIGHT),
    }
    assert!(!node.record_path(&uuid).exists());
    assert!(logged_lines_naming(&uuid).is_empty());
    assert_eq!(node.saved_bytes(&uuid), saved_before);
    drop(running);

    assert!(!node.status(&uuid).unwrap().recovery_running);
    assert!(node.recover(&uuid).is_err());
    assert_eq!(node.entries(&uuid).len(), 1);
    assert!(!node.status(&uuid).unwrap().recovery_running);
}

fn tx_id(hex: &str, hash: &str) -> TransactionIdentifier {
    serde_json::from_value(json!({ "tx_hex": hex, "tx_hash": hash })).unwrap()
}

fn entry(started_at: u64, broadcast: RecoveryBroadcast, error: Option<&str>) -> RecoveryEntry {
    RecoveryEntry {
        started_at,
        ended_at: started_at + 1,
        stage: Some(RecoveryStage::CheckRefundGate),
        broadcast,
        action: None,
        coin: None,
        tx_hash: None,
        tx_hex: None,
        refused_before: Vec::new(),
        error: error.map(str::to_owned),
        repeats: 1,
        origin: RecoveryOrigin::Recovery,
        confirmed_at: None,
        sent_on_one_host: false,
    }
}

/// T46, legacy maker: every member of R105, `refund_not_before` the own payment's lock time plus 3700, the claim of
/// the saved events with its source, and the entries of the record in order. The method changes no file. The request
/// has no `include_claim_bytes`, so the claim has its id and an empty `tx_hex` (CRD ch.51, status note of 2026-12-14
/// after R105, item 11).
#[test]
fn the_status_of_a_legacy_maker_swap() {
    let node = Node::new();
    let uuid = node.save_legacy(Role::Maker);
    let first = entry(10, RecoveryBroadcast::None, Some("Too early to refund"));
    let second = entry(
        20,
        RecoveryBroadcast::None,
        Some("Cannot tell whether the chain allows the refund yet"),
    );
    block_on(record_attempt(&node.ctx, &uuid, first.clone()));
    block_on(record_attempt(&node.ctx, &uuid, second.clone()));
    let saved_before = node.saved_bytes(&uuid);
    let record_before = std::fs::read(node.record_path(&uuid)).unwrap();
    let files_before = node.files_under_swaps();
    assert!(files_before.contains_key(&node.record_path(&uuid)));

    let saved = block_on(SavedSwap::load_my_swap_from_db(&node.ctx, uuid))
        .unwrap()
        .unwrap();
    let status = node.status(&uuid).unwrap();
    assert_eq!(status.uuid, uuid);
    assert_eq!(status.role, SwapRole::Maker);
    assert_eq!(status.version, SwapRecordVersion::Legacy);
    assert!(status.finished);
    assert_eq!(status.recoverable, saved.is_recoverable());
    assert_eq!(status.refund_not_before, Some(1_700_000_000 + 3700));
    assert_eq!(status.recorded_by_swap, vec![RecordedTransaction {
        action: RecoveredSwapAction::SpentOtherPayment,
        coin: "KMD".to_owned(),
        tx_hash: Some(BytesJson::from(vec![0x0d, 0x0e, 0x0f])),
        tx_hex: BytesJson::default(),
        source: RecordedSource::Swap,
    }]);
    assert!(!status.recovery_running);
    assert_eq!(status.attempts, vec![first, second]);

    let body: Json = {
        let answer = block_on(swap_recovery_status(
            node.ctx.clone(),
            json!({ "params": { "uuid": uuid } }),
        ))
        .unwrap();
        serde_json::from_slice(answer.body()).unwrap()
    };
    assert_eq!(
        body["result"]["recorded_by_swap"],
        json!([{ "action": "SpentOtherPayment", "coin": "KMD", "tx_hash": "0d0e0f", "tx_hex": "", "source": "swap" }])
    );
    assert_eq!(body["result"]["role"], "maker");
    assert_eq!(body["result"]["version"], "legacy");
    assert_eq!(body["result"]["refund_not_before"], 1_700_003_700u64);
    assert_eq!(body["result"]["recovery_running"], false);
    assert_eq!(body["result"]["attempts"][0]["stage"], "check_refund_gate");
    assert_eq!(body["result"]["attempts"][0]["broadcast"], "none");
    assert_eq!(body["result"]["attempts"][0]["repeats"], 1);

    assert_eq!(node.saved_bytes(&uuid), saved_before);
    assert_eq!(std::fs::read(node.record_path(&uuid)).unwrap(), record_before);
    // T46, last sentence: no file under SWAPS changed, and no file was added or removed.
    assert_eq!(node.files_under_swaps(), files_before);
}

/// T46, legacy taker: a claim of the node's own run and a refund of a watcher, each with its source; no record gives
/// an empty list of attempts. The request has no `include_claim_bytes`, so the claim has its id and an empty `tx_hex`
/// and the refund has its bytes (CRD ch.51, status note of 2026-12-14 after R105, item 11).
#[test]
fn the_status_of_a_legacy_taker_swap_names_a_watcher_transaction() {
    let node = Node::new();
    let uuid = Uuid::new_v4();
    let mut swap = record(uuid, Role::Taker, "RIN", "KMD", Outcome::Success, false);
    if let SavedSwap::Taker(saved) = &mut swap {
        let at = saved.events.len() - 1;
        saved.events.insert(at, TakerSavedEvent {
            timestamp: 1_700_000_500_000,
            event: TakerSwapEvent::TakerPaymentRefundedByWatcher(tx_id("0102", "0304")),
        });
    }
    block_on(swap.save_to_db(&node.ctx)).unwrap();

    let status = node.status(&uuid).unwrap();
    assert_eq!(status.role, SwapRole::Taker);
    assert_eq!(status.refund_not_before, Some(1_700_000_000 + 3700));
    assert_eq!(status.recorded_by_swap, vec![
        RecordedTransaction {
            action: RecoveredSwapAction::SpentOtherPayment,
            coin: "RIN".to_owned(),
            tx_hash: Some(BytesJson::from(vec![0x0d, 0x0e, 0x0f])),
            tx_hex: BytesJson::default(),
            source: RecordedSource::Swap,
        },
        RecordedTransaction {
            action: RecoveredSwapAction::RefundedMyPayment,
            coin: "KMD".to_owned(),
            tx_hash: Some(BytesJson::from(vec![0x03, 0x04])),
            tx_hex: BytesJson::from(vec![0x01, 0x02]),
            source: RecordedSource::Watcher,
        },
    ]);
    assert!(status.attempts.is_empty());
    assert!(!node.record_path(&uuid).exists());
}

/// T46, version two: the role and the claim and refund of the saved events; `finished` from the finished flag of the
/// stored record; no `refund_not_before`, and a recorded transaction without `tx_hash`, which the events do not hold.
#[test]
fn the_status_of_a_version_two_swap_has_no_refund_time_and_no_hash() {
    let node = Node::new();
    let (uuid, mut storage) = node.store_v2_maker();
    block_on(storage.store_event(uuid, MakerV2Event::MakerPaymentRefunded {
        maker_payment: StoredTx::with_fixed_hash(vec![0x01]),
        maker_payment_refund: StoredTx::with_fixed_hash(vec![0x02, 0x03]),
        reason: AbortReason::FailedToSendTx("test".to_owned()),
    }))
    .unwrap();

    // `finished` is the flag of the stored record, which `my_swap_status` answers, not the last event.
    assert!(!node.status(&uuid).unwrap().finished);
    block_on(storage.mark_finished(uuid)).unwrap();

    let status = node.status(&uuid).unwrap();
    assert_eq!(status.role, SwapRole::Maker);
    assert_eq!(status.version, SwapRecordVersion::V2);
    assert!(status.finished);
    assert!(!status.recoverable);
    assert_eq!(status.refund_not_before, None);
    assert_eq!(status.recorded_by_swap, vec![RecordedTransaction {
        action: RecoveredSwapAction::RefundedMyPayment,
        coin: "DOC".to_owned(),
        tx_hash: None,
        tx_hex: BytesJson::from(vec![0x02, 0x03]),
        source: RecordedSource::Swap,
    }]);
    let body = serde_json::to_value(&status).unwrap();
    assert!(body.get("refund_not_before").is_none());
    assert_eq!(
        body["recorded_by_swap"],
        json!([{ "action": "RefundedMyPayment", "coin": "DOC", "tx_hex": "0203", "source": "swap" }])
    );
}

/// T46: a uuid without a saved swap is an error; in the legacy form its text is the text `recover_funds_of_swap`
/// answers for it, behind the `file:line] ` token.
#[test]
fn a_uuid_without_a_saved_swap_is_an_error() {
    let node = Node::new();
    let uuid = Uuid::new_v4();
    match node.status(&uuid) {
        Err(e) => assert!(matches!(e.get_inner(), SwapRecoveryStatusError::NoSwapWithUuid(u) if *u == uuid)),
        Ok(_) => panic!("no saved swap"),
    }
    let legacy = match block_on(swap_recovery_status(
        node.ctx.clone(),
        json!({ "params": { "uuid": uuid } }),
    )) {
        Err(text) => text,
        Ok(_) => panic!("no saved swap"),
    };
    let recover = match node.recover(&uuid) {
        Err(text) => text,
        Ok(_) => panic!("no saved swap"),
    };
    let after_token = |text: &str| text.split_once("] ").map(|(_, rest)| rest.to_owned());
    assert_eq!(after_token(&legacy), Some("swap data is not found".to_owned()));
    assert_eq!(after_token(&legacy), after_token(&recover));
    assert!(!node.record_path(&uuid).exists());
}

/// T44 items 3, 4 and 10 through `recover_funds_of_swap`: a refund sent by the stub coin writes its entry, and the bytes
/// of the saved swap file are the same before and after; so are they after a refusal (see also
/// `an_attempt_without_an_activated_coin_is_recorded_without_a_stage`).
#[test]
fn a_sent_refund_through_the_call_keeps_the_saved_swap_bytes() {
    use coins::{MmCoin, SwapOps, TestCoin, TransactionErr};
    use mocktopus::mocking::*;
    let node = Node::with_coins();
    let uuid = Uuid::new_v4();
    let mut swap = record(uuid, Role::Maker, "RIN", "KMD", Outcome::PaymentStageFailure, false);
    // The swap recorded this node's key as its persistent key and as its HTLC key, so that it is resumed for the
    // recovery and the refund is signed with that key.
    let node_pub: rpc::v1::types::H264 = H264::from(&**node.ctx.secp256k1_key_pair().public()).into();
    if let SavedSwap::Maker(saved) = &mut swap {
        if let super::maker_swap::MakerSwapEvent::Started(data) = &mut saved.events[0].event {
            data.my_persistent_pub = node_pub;
            data.maker_coin_htlc_pubkey = Some(node_pub);
            data.taker_coin_htlc_pubkey = Some(node_pub);
        }
    }
    block_on(swap.save_to_db(&node.ctx)).unwrap();
    let saved_before = node.saved_bytes(&uuid);
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    TestCoin::search_for_swap_tx_spend_my
        .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
    TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
        MockResult::Return(Box::new(futures01::future::err(TransactionErr::Plain(
            "the node refused".to_string(),
        ))))
    });

    let text = match node.recover(&uuid) {
        Ok(_) => panic!("the send of the refund ends with an error"),
        Err(text) => text,
    };
    let entries = node.entries(&uuid);
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.stage, Some(RecoveryStage::RefundMyPayment), "{text}");
    assert_eq!(entry.broadcast, RecoveryBroadcast::Unknown);
    assert_eq!(entry.action, Some(RecoveredSwapAction::RefundedMyPayment));
    assert_eq!(entry.coin.as_deref(), Some("RIN"));
    assert_eq!(entry.error.as_deref(), Some(text.as_str()));
    assert_eq!(node.saved_bytes(&uuid), saved_before);

    // A refusal: the search for a spend of the own payment ends with an error, so nothing is sent.
    TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
        MockResult::Return(Box::pin(futures::future::ready(Err(
            "the server did not answer".to_string()
        ))))
    });
    assert!(node.recover(&uuid).is_err());
    assert_eq!(node.entries(&uuid).len(), 2);
    assert_eq!(node.entries(&uuid)[1].broadcast, RecoveryBroadcast::None);
    assert_eq!(node.entries(&uuid)[1].stage, Some(RecoveryStage::SearchSpend));
    assert_eq!(node.saved_bytes(&uuid), saved_before);
}

/// A record file that exists but is not valid JSON: the attempt answers as without it, one error line names the uuid,
/// the file is left as it is, and the status answers an internal error. This is the behavior as it is, not changed.
#[test]
fn a_record_file_that_cannot_be_read() {
    let node = Node::new();
    let uuid = node.save_legacy(Role::Maker);
    let expected = match node.recover(&uuid) {
        Ok(_) => panic!("a coin is not activated, the call is refused"),
        Err(text) => text,
    };
    let other = node.save_legacy(Role::Maker);
    std::fs::create_dir_all(node.record_path(&other).parent().unwrap()).unwrap();
    std::fs::write(node.record_path(&other), b"not a record").unwrap();

    let answer = match node.recover(&other) {
        Ok(_) => panic!("a coin is not activated, the call is refused"),
        Err(text) => text,
    };
    assert_eq!(answer, expected.replace(&uuid.to_string(), &other.to_string()));
    let lines = logged_lines_naming(&other);
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].starts_with(&format!("Swap {other}: the recovery attempt could not be recorded: ")),
        "{}",
        lines[0]
    );
    assert_eq!(std::fs::read(node.record_path(&other)).unwrap(), b"not a record");
    match node.status(&other) {
        Err(e) => assert!(matches!(e.get_inner(), SwapRecoveryStatusError::InternalError(_))),
        Ok(_) => panic!("the record cannot be read"),
    }
}

impl Node {
    fn status_checking(
        &self,
        uuid: &Uuid,
    ) -> Result<recovery_status::SwapRecoveryStatus, MmError<SwapRecoveryStatusError>> {
        block_on(swap_recovery_status_core(
            self.ctx.clone(),
            recovery_status::SwapRecoveryStatusRequest {
                uuid: *uuid,
                options: recovery_status::SwapRecoveryStatusOptions {
                    include_recovery_preview: true,
                    ..Default::default()
                },
            },
        ))
    }

    /// The status of a request whose member `include_claim_bytes` is `include_claim_bytes`.
    fn status_with_claim_bytes(
        &self,
        uuid: &Uuid,
        include_claim_bytes: bool,
    ) -> Result<recovery_status::SwapRecoveryStatus, MmError<SwapRecoveryStatusError>> {
        block_on(swap_recovery_status_core(
            self.ctx.clone(),
            recovery_status::SwapRecoveryStatusRequest {
                uuid: *uuid,
                options: recovery_status::SwapRecoveryStatusOptions {
                    include_claim_bytes,
                    ..Default::default()
                },
            },
        ))
    }

    /// The legacy form of the status method with `params`, as the body of its answer or its error text.
    fn legacy_status(&self, params: serde_json::Value) -> Result<serde_json::Value, String> {
        block_on(swap_recovery_status(self.ctx.clone(), json!({ "params": params })))
            .map(|answer| serde_json::from_slice(answer.body()).unwrap())
    }

    /// Saves a legacy maker swap of this node for RIN and KMD whose payment is sent, with the lock time `lock`, and
    /// returns its uuid; the refund is signed with this node's key.
    fn save_maker_before_its_refund(&self, lock: u64) -> Uuid {
        let uuid = Uuid::new_v4();
        let mut swap = record(uuid, Role::Maker, "RIN", "KMD", Outcome::PaymentStageFailure, false);
        let node_pub: rpc::v1::types::H264 = H264::from(&**self.ctx.secp256k1_key_pair().public()).into();
        if let SavedSwap::Maker(saved) = &mut swap {
            if let super::maker_swap::MakerSwapEvent::Started(data) = &mut saved.events[0].event {
                data.my_persistent_pub = node_pub;
                data.maker_coin_htlc_pubkey = Some(node_pub);
                data.taker_coin_htlc_pubkey = Some(node_pub);
                data.maker_payment_lock = lock;
            }
        }
        block_on(swap.save_to_db(&self.ctx)).unwrap();
        uuid
    }

    /// Stores a version-two maker swap and returns its uuid and its storage.
    fn store_v2_maker(&self) -> (Uuid, MakerSwapStorage) {
        use super::maker_swap_v2::{MakerSwapDbRepr, SerializableKeypairBytes};
        let uuid = Uuid::new_v4();
        let repr = MakerSwapDbRepr {
            maker_coin: "DOC".into(),
            maker_volume: MmNumber::from("10"),
            maker_secret: H256Json::from([0xABu8; 32]),
            maker_secret_hash: BytesJson::from(vec![1u8; 20]),
            secret_hash_algo: crypto::secret_hash_algo::SecretHashAlgo::DHASH160,
            started_at: 1_700_000_000,
            lock_duration: 7200,
            taker_coin: "MARTY".into(),
            taker_volume: MmNumber::from("20"),
            taker_premium: MmNumber::from("0.1"),
            dex_fee_amount: MmNumber::from("0.01"),
            dex_fee_burn: MmNumber::from("0.005"),
            conf_settings: SwapConfirmationsSettings {
                maker_coin_confs: 1,
                maker_coin_nota: false,
                taker_coin_confs: 1,
                taker_coin_nota: false,
            },
            uuid,
            p2p_keypair: Some(SerializableKeypairBytes(vec![0xDE; 32])),
            events: vec![],
            taker_p2p_pub: BytesJson::from(vec![0x02; 33]),
            swap_version: 2,
        };
        let mut storage = MakerSwapStorage::new(self.ctx.clone());
        block_on(storage.store_repr(uuid, repr)).unwrap();
        (uuid, storage)
    }
}

/// CRD ch.51 T47 item 5: a record whose last entry reads `sending`, read with no attempt running, is answered by the
/// status method as it is stored.
#[test]
fn a_sending_entry_is_answered_as_it_is_stored() {
    let node = Node::new();
    let uuid = node.save_legacy(Role::Maker);
    let mut sending = entry(10, RecoveryBroadcast::Sending, None);
    sending.stage = Some(RecoveryStage::RefundMyPayment);
    sending.action = Some(RecoveredSwapAction::RefundedMyPayment);
    sending.coin = Some("RIN".to_owned());
    sending.tx_hash = Some(BytesJson::from(vec![0x0d; 32]));
    sending.tx_hex = Some(BytesJson::from(vec![0x0a; 4]));
    block_on(record_attempt(&node.ctx, &uuid, sending.clone()));
    let status = node.status(&uuid).unwrap();
    assert!(!status.recovery_running);
    assert_eq!(status.attempts, vec![sending]);
    let body = node.legacy_status(json!({ "uuid": uuid })).unwrap();
    assert_eq!(body["result"]["attempts"][0]["broadcast"], "sending");
    assert_eq!(body["result"]["attempts"][0]["origin"], "recovery");
}

/// T83 (CRD ch.51 §51.6G, status note of 2026-12-19, item 6): the status method shows `sent_on_one_host` in
/// `attempts` on the entry of a refund sent on one host's answer, and no such member on any other entry.
#[test]
fn t83_the_status_method_shows_a_refund_sent_on_one_hosts_answer() {
    let node = Node::new();
    let uuid = node.save_legacy(Role::Maker);
    let before = entry(10, RecoveryBroadcast::None, Some("Too early to refund"));
    let mut refund = entry(20, RecoveryBroadcast::Accepted, None);
    refund.stage = Some(RecoveryStage::RefundMyPayment);
    refund.action = Some(RecoveredSwapAction::RefundedMyPayment);
    refund.coin = Some("RIN".to_owned());
    refund.tx_hash = Some(BytesJson::from(vec![0x0d; 32]));
    refund.tx_hex = Some(BytesJson::from(vec![0x0a; 4]));
    refund.sent_on_one_host = true;
    block_on(record_attempt(&node.ctx, &uuid, before.clone()));
    block_on(record_attempt(&node.ctx, &uuid, refund.clone()));

    assert_eq!(node.status(&uuid).unwrap().attempts, vec![before, refund]);
    let body = node.legacy_status(json!({ "uuid": uuid })).unwrap();
    let attempts = &body["result"]["attempts"];
    assert!(attempts[0].get("sent_on_one_host").is_none(), "{attempts}");
    assert_eq!(attempts[1]["sent_on_one_host"], true);
    assert_eq!(attempts[1]["broadcast"], "accepted");
}

/// CRD ch.51 T48 through the status method, legacy maker: without the member, and with it false, there is no
/// `recovery_preview` and no coin is reached; with it, the check would send the refund, nothing is sent, no entry is
/// written and no file changes; while an attempt runs it would refuse with the text of R104, and while it runs a
/// call of `recover_funds_of_swap` is refused with that text; before the refund time it would refuse with the text
/// the call answers then. The log lines of R116 appear.
#[test]
fn t48_the_recovery_preview_of_the_status_method() {
    use super::recovery_status::RecoveryPreview;
    use coins::{MmCoin, SwapOps, TestCoin};
    use mocktopus::mocking::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEARCHES: AtomicUsize = AtomicUsize::new(0);
    static SENDS: AtomicUsize = AtomicUsize::new(0);
    static REFUSED_WHILE_CHECKING: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let node = Node::with_coins();
    let uuid = node.save_maker_before_its_refund(1_700_000_000);
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    // While the check runs, the guard of `recover_funds_of_swap` refuses a call (R104).
    TestCoin::search_for_swap_tx_spend_my.mock_safe(move |_, _, _, _, _, _, _, _| {
        SEARCHES.fetch_add(1, Ordering::SeqCst);
        if let Err(text) = RecoveryInFlight::enter(uuid) {
            REFUSED_WHILE_CHECKING.lock().unwrap().push(text);
        }
        MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
    });
    TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
        SENDS.fetch_add(1, Ordering::SeqCst);
        MockResult::Return(Box::new(futures01::future::err(coins::TransactionErr::Plain(
            "not sent".to_owned(),
        ))))
    });

    assert!(node.status(&uuid).unwrap().recovery_preview.is_none());
    let body = node
        .legacy_status(json!({ "uuid": uuid, "include_recovery_preview": false }))
        .unwrap();
    assert!(body["result"].get("recovery_preview").is_none());
    assert_eq!(SEARCHES.load(Ordering::SeqCst), 0);

    let files_before = node.files_under_swaps();
    let status = node.status_checking(&uuid).unwrap();
    assert_eq!(
        status.recovery_preview,
        Some(RecoveryPreview::WouldSend {
            action: RecoveredSwapAction::RefundedMyPayment,
            coin: "RIN".to_owned()
        })
    );
    assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    assert_eq!(node.files_under_swaps(), files_before);
    assert!(!node.record_path(&uuid).exists());
    assert_eq!(*REFUSED_WHILE_CHECKING.lock().unwrap(), vec![
        RECOVERY_IN_FLIGHT.to_owned()
    ]);
    assert_eq!(logged_lines_naming(&uuid), vec![
        format!("Swap {uuid}: recovery preview started; nothing is sent"),
        format!("Swap {uuid}: recovery preview: would send RefundedMyPayment on RIN"),
    ]);
    let body = node
        .legacy_status(json!({ "uuid": uuid, "include_recovery_preview": true }))
        .unwrap();
    assert_eq!(
        body["result"]["recovery_preview"],
        json!({ "outcome": "would_send", "action": "RefundedMyPayment", "coin": "RIN" })
    );

    let running = RecoveryInFlight::enter(uuid).unwrap();
    assert_eq!(
        node.status_checking(&uuid).unwrap().recovery_preview,
        Some(RecoveryPreview::WouldRefuse {
            error: RECOVERY_IN_FLIGHT.to_owned()
        })
    );
    drop(running);
    assert!(logged_lines_naming(&uuid).contains(&format!(
        "Swap {uuid}: recovery preview: would refuse: {RECOVERY_IN_FLIGHT}"
    )));

    let early = node.save_maker_before_its_refund(common::now_ms() / 1000 + 100_000);
    let check = node.status_checking(&early).unwrap().recovery_preview;
    let answered = node.recover(&early).unwrap_err();
    assert_eq!(check, Some(RecoveryPreview::WouldRefuse { error: answered }));
    assert_eq!(SENDS.load(Ordering::SeqCst), 0);
}

/// CRD ch.51 T48: a coin that is not activated gives `would_refuse` with the text of that case.
#[test]
fn t48_a_coin_that_is_not_activated_would_refuse() {
    use super::recovery_status::RecoveryPreview;
    let node = Node::new();
    let uuid = node.save_legacy(Role::Maker);
    match node.status_checking(&uuid).unwrap().recovery_preview {
        Some(RecoveryPreview::WouldRefuse { error: text }) => {
            assert!(text.ends_with("Coin RIN is not activated"), "{text}")
        },
        other => panic!("{other:?}"),
    }
    assert!(!node.record_path(&uuid).exists());
}

/// CRD ch.51 T48 and T49 item 8, version two: `include_recovery_preview` true is an error with the text of R116 in both
/// forms of the status method; `use_recorded_tx` true is refused with the text of R117 and its entry is `none`.
#[test]
fn t48_t49_a_version_two_swap_refuses_both_members() {
    let node = Node::new();
    let (uuid, _storage) = node.store_v2_maker();
    match node.status_checking(&uuid) {
        Err(e) => {
            assert!(matches!(e.get_inner(), SwapRecoveryStatusError::RecoveryPreviewNotAvailable(u) if *u == uuid))
        },
        Ok(_) => panic!("the recovery preview is not available"),
    }
    let text = node
        .legacy_status(json!({ "uuid": uuid, "include_recovery_preview": true }))
        .unwrap_err();
    assert!(
        text.contains("The recovery preview is not available for a swap of version two"),
        "{text}"
    );
    assert!(node
        .legacy_status(json!({ "uuid": uuid, "include_recovery_preview": false }))
        .is_ok());

    let text = match block_on(recover_funds_of_swap(
        node.ctx.clone(),
        json!({ "params": { "uuid": uuid, "use_recorded_tx": true } }),
    )) {
        Err(text) => text,
        Ok(_) => panic!("use_recorded_tx is refused"),
    };
    assert!(
        text.ends_with("use_recorded_tx is not available for a swap of version two; call again without it"),
        "{text}"
    );
    let entries = node.entries(&uuid);
    assert_eq!(entries.len(), 1);
    assert_eq!(
        (entries[0].stage, entries[0].broadcast),
        (None, RecoveryBroadcast::None)
    );
}

/// CRD ch.51 T49 item 7: a recorded transaction on a coin that is not covered refuses `use_recorded_tx` with the text
/// of R117 item 2, before any stage; the entry is `none`. Without the member the attempt runs.
#[test]
fn t49_a_recorded_transaction_on_a_coin_that_is_not_covered_refuses_use_recorded_tx() {
    use coins::{MmCoin, SwapOps, TestCoin};
    use mocktopus::mocking::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEARCHES: AtomicUsize = AtomicUsize::new(0);
    let node = Node::with_coins();
    let uuid = node.save_maker_before_its_refund(1_700_000_000);
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
        SEARCHES.fetch_add(1, Ordering::SeqCst);
        MockResult::Return(Box::pin(futures::future::ready(Err("not asked".to_owned()))))
    });
    let mut sent = entry(10, RecoveryBroadcast::Unknown, Some("the refund failed"));
    sent.stage = Some(RecoveryStage::RefundMyPayment);
    sent.action = Some(RecoveredSwapAction::RefundedMyPayment);
    sent.coin = Some("RIN".to_owned());
    sent.tx_hash = Some(BytesJson::from(vec![0x0d; 32]));
    sent.tx_hex = Some(BytesJson::from(vec![0x0a; 4]));
    block_on(record_attempt(&node.ctx, &uuid, sent));

    let text = match block_on(recover_funds_of_swap(
        node.ctx.clone(),
        json!({ "params": { "uuid": uuid, "use_recorded_tx": true } }),
    )) {
        Err(text) => text,
        Ok(_) => panic!("use_recorded_tx is refused"),
    };
    assert!(
        text.ends_with("use_recorded_tx is not available for RIN; call again without it"),
        "{text}"
    );
    assert_eq!(SEARCHES.load(Ordering::SeqCst), 0);
    let entries = node.entries(&uuid);
    assert_eq!(entries.len(), 2);
    assert_eq!(
        (entries[1].stage, entries[1].broadcast),
        (None, RecoveryBroadcast::None)
    );

    assert!(node.recover(&uuid).is_err());
    assert_eq!(SEARCHES.load(Ordering::SeqCst), 1);
}

/// CRD ch.51 T49 item 7, second case: a record that exists and cannot be read refuses `use_recorded_tx` before any
/// stage with the second text of R117 item 2; the file is left as it is. Without the member the attempt runs.
#[test]
fn t49_a_record_that_cannot_be_read_refuses_use_recorded_tx() {
    use coins::{MmCoin, SwapOps, TestCoin};
    use mocktopus::mocking::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEARCHES: AtomicUsize = AtomicUsize::new(0);
    let node = Node::with_coins();
    let uuid = node.save_maker_before_its_refund(1_700_000_000);
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
        SEARCHES.fetch_add(1, Ordering::SeqCst);
        MockResult::Return(Box::pin(futures::future::ready(Err("not asked".to_owned()))))
    });
    std::fs::create_dir_all(node.record_path(&uuid).parent().unwrap()).unwrap();
    std::fs::write(node.record_path(&uuid), b"not a record").unwrap();

    let text = match block_on(recover_funds_of_swap(
        node.ctx.clone(),
        json!({ "params": { "uuid": uuid, "use_recorded_tx": true } }),
    )) {
        Err(text) => text,
        Ok(_) => panic!("use_recorded_tx is refused"),
    };
    assert!(
        text.ends_with(
            "] use_recorded_tx is not available: the recovery record of this swap cannot be read; call again without it"
        ),
        "{text}"
    );
    assert_eq!(SEARCHES.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(node.record_path(&uuid)).unwrap(), b"not a record");

    assert!(node.recover(&uuid).is_err());
    assert_eq!(SEARCHES.load(Ordering::SeqCst), 1);
}

/// CRD ch.51 T69 item 5 (§51.6J, status note of 2026-12-14, item 3): a recorded transaction on a coin that answers that
/// its legacy claim and refund are covered, as an EVM coin and an ERC20 token answer, does not refuse `use_recorded_tx`
/// before the first stage. The recorded transaction is a signed EVM transaction, read back as an EVM coin reads it. A
/// refund that the recovery finds with the recorded id is answered and the entry is `found`; when the recovery reaches
/// its own refund, the recorded bytes are broadcast again, nothing is built, and the entry is `accepted`. Every outcome
/// of the second broadcast is shown with the same kind of transaction by
/// `t49_maker_recorded_refund_is_broadcast_again` and its taker counterpart.
#[test]
fn t69_a_recorded_evm_transaction_on_a_covered_coin_is_found_and_broadcast_again_through_the_call() {
    use coins::broadcast_watch::RecordedRebroadcast;
    use coins::eth::signed_eth_tx_from_bytes;
    use coins::{FoundSwapTxSpend, MarketCoinOps, MmCoin, SwapOps, TestCoin, TransactionEnum, TransactionErr};
    use mocktopus::mocking::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SEARCHES: AtomicUsize = AtomicUsize::new(0);
    static REBROADCASTS: AtomicUsize = AtomicUsize::new(0);
    static BUILDS: AtomicUsize = AtomicUsize::new(0);
    /// The bytes of a signed legacy EVM transaction.
    const EVM_TX: &str = "f8690284ee6b280082520894d8997941dd1346e9231118d5685d866294f59e5b865af3107a4000801ca0743d\
                          2b7c9fad65805d882179062012261be328d7628ae12ee08eff8d7657d993a07eecbd051f49d35279416778faa4\
                          664962726d516ce65e18755c9b9406a9c2fd";
    fn evm_tx() -> TransactionEnum { signed_eth_tx_from_bytes(&hex::decode(EVM_TX).unwrap()).unwrap().into() }

    let node = Node::with_coins();
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    TestCoin::legacy_htlc_spend_is_covered.mock_safe(|_| MockResult::Return(true));
    TestCoin::tx_enum_from_bytes
        .mock_safe(|_, bytes| MockResult::Return(signed_eth_tx_from_bytes(bytes).map(TransactionEnum::from)));
    TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
        BUILDS.fetch_add(1, Ordering::SeqCst);
        MockResult::Return(Box::new(futures01::future::err(TransactionErr::Plain(
            "not asked".to_owned(),
        ))))
    });
    TestCoin::rebroadcast_recorded_spend.mock_safe(|_, bytes| {
        REBROADCASTS.fetch_add(1, Ordering::SeqCst);
        let answer = if bytes == evm_tx().tx_hex() {
            RecordedRebroadcast::Accepted
        } else {
            RecordedRebroadcast::Unknown("other bytes than the recorded ones".to_owned())
        };
        MockResult::Return(Box::pin(futures::future::ready(answer)))
    });
    // A maker swap before its refund whose record holds a refund that was sent and whose outcome is not known.
    let with_a_recorded_refund = || {
        let uuid = node.save_maker_before_its_refund(1_700_000_000);
        let mut sent = entry(10, RecoveryBroadcast::Unknown, Some("the refund failed"));
        sent.stage = Some(RecoveryStage::RefundMyPayment);
        sent.action = Some(RecoveredSwapAction::RefundedMyPayment);
        sent.coin = Some("RIN".to_owned());
        sent.tx_hash = Some(evm_tx().tx_hash());
        sent.tx_hex = Some(BytesJson::from(evm_tx().tx_hex()));
        block_on(record_attempt(&node.ctx, &uuid, sent));
        uuid
    };
    let recover_with_the_record = |uuid: &Uuid| -> serde_json::Value {
        let answer = block_on(recover_funds_of_swap(
            node.ctx.clone(),
            json!({ "params": { "uuid": uuid, "use_recorded_tx": true } }),
        ));
        let Ok(answer) = answer else {
            panic!("use_recorded_tx did not answer the recorded transaction of a covered coin");
        };
        serde_json::from_slice(answer.body()).unwrap()
    };
    let the_recorded_refund = json!({
        "result": {
            "action": "RefundedMyPayment",
            "coin": "RIN",
            "tx_hash": evm_tx().tx_hash(),
            "tx_hex": BytesJson::from(evm_tx().tx_hex()),
        }
    });

    // The recovery finds its payment refunded by the recorded transaction.
    TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
        SEARCHES.fetch_add(1, Ordering::SeqCst);
        MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Refunded(
            evm_tx(),
        ))))))
    });
    let uuid = with_a_recorded_refund();
    assert_eq!(recover_with_the_record(&uuid), the_recorded_refund);
    assert_eq!(
        SEARCHES.load(Ordering::SeqCst),
        1,
        "the attempt did not reach its first stage"
    );
    let entries = node.entries(&uuid);
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].broadcast, RecoveryBroadcast::Found);
    assert_eq!(entries[1].tx_hash, Some(evm_tx().tx_hash()));
    assert_eq!(REBROADCASTS.load(Ordering::SeqCst), 0);

    // The payment is not spent: the recovery reaches its refund and broadcasts the recorded bytes again.
    TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
        SEARCHES.fetch_add(1, Ordering::SeqCst);
        MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
    });
    let uuid = with_a_recorded_refund();
    assert_eq!(recover_with_the_record(&uuid), the_recorded_refund);
    assert_eq!(SEARCHES.load(Ordering::SeqCst), 2);
    assert_eq!(REBROADCASTS.load(Ordering::SeqCst), 1);
    let entries = node.entries(&uuid);
    assert_eq!(entries.len(), 2);
    assert_eq!(
        (entries[1].stage, entries[1].broadcast),
        (Some(RecoveryStage::SendRecordedAgain), RecoveryBroadcast::Accepted)
    );
    assert_eq!(entries[1].tx_hash, Some(evm_tx().tx_hash()));
    assert_eq!(entries[1].tx_hex, Some(BytesJson::from(evm_tx().tx_hex())));
    assert_eq!(BUILDS.load(Ordering::SeqCst), 0, "a transaction was built");
}

// ---------------------------------------------------------------------------------------------------------
// T68 item 5: the transactions of the failed sends (CRD ch.51, status note of 2026-12-14 after R105, item 9)
// ---------------------------------------------------------------------------------------------------------

/// The item of `failed_sends` for the event `event` on `coin` whose member is the transaction of the failed send
/// number `n` of the record builder: 40 bytes `0xf0 + n` and the id of 32 bytes `0xe0 + n`.
fn failed_send(event: &str, coin: &str, n: u8) -> FailedSend {
    FailedSend {
        event: event.to_owned(),
        coin: coin.to_owned(),
        tx_hash: BytesJson::from(vec![0xe0 + n; 32]),
        tx_hex: BytesJson::from(vec![0xf0 + n; 40]),
    }
}

/// The item of [`failed_send`] as the answer carries it.
fn failed_send_json(event: &str, coin: &str, n: u8) -> Json {
    json!({
        "event": event,
        "coin": coin,
        "tx_hash": format!("e{n}").repeat(32),
        "tx_hex": format!("f{n}").repeat(40),
    })
}

/// T68 item 5, maker and taker: `failed_sends` has one item per send-failure event that holds the member, in the
/// order of the events, with the type name of the event, the ticker of the coin the transaction is of, the id and the
/// bytes in full. A payment and a refund are of the node's own coin, a claim is of the other side's coin. The method
/// changes no file. The request sets `include_claim_bytes`, so that the item of a claim has its bytes too (CRD ch.51,
/// status note of 2026-12-14 after R105, item 10); the request without the member is checked in
/// [`t68_the_bytes_of_a_claim_are_answered_on_request`].
///
/// No assertion message carries a value or an answer: the messages are fixed texts.
#[test]
fn t68_the_status_lists_the_failed_sends_in_event_order_with_the_bytes() {
    let node = Node::new();
    // An expected item: the type name of the event, the ticker of the coin and the number of the fixture's member.
    type Item = (&'static str, &'static str, u8);
    // RIN is the maker coin and KMD is the taker coin.
    let cases: [(Role, Outcome, &[Item]); 4] = [
        (Role::Maker, Outcome::PaymentSendFailure, &[(
            "MakerPaymentTransactionFailed",
            "RIN",
            1,
        )]),
        (Role::Maker, Outcome::ClaimAndRefundSendFailure, &[
            ("TakerPaymentSpendFailed", "KMD", 2),
            ("MakerPaymentRefundFailed", "RIN", 3),
        ]),
        (Role::Taker, Outcome::PaymentSendFailure, &[(
            "TakerPaymentTransactionFailed",
            "KMD",
            1,
        )]),
        (Role::Taker, Outcome::ClaimAndRefundSendFailure, &[
            ("MakerPaymentSpendFailed", "RIN", 2),
            ("TakerPaymentRefundFailed", "KMD", 3),
        ]),
    ];
    for (role, outcome, items) in cases {
        let uuid = Uuid::new_v4();
        block_on(record(uuid, role, "RIN", "KMD", outcome, false).save_to_db(&node.ctx)).unwrap();
        let files_before = node.files_under_swaps();

        let Ok(status) = node.status_with_claim_bytes(&uuid, true) else {
            panic!("the status of a saved swap is answered");
        };
        let expected: Vec<FailedSend> = items
            .iter()
            .map(|(event, coin, n)| failed_send(event, coin, *n))
            .collect();
        assert!(
            status.failed_sends == expected,
            "the failed sends are listed in the order of the events with the id and the bytes in full"
        );
        assert!(
            status.version == SwapRecordVersion::Legacy && status.finished && status.attempts.is_empty(),
            "the other members of the status are those of the saved swap"
        );

        let Ok(body) = node.legacy_status(json!({ "uuid": uuid, "include_claim_bytes": true })) else {
            panic!("the legacy form answers the status of a saved swap");
        };
        let expected: Vec<Json> = items
            .iter()
            .map(|(event, coin, n)| failed_send_json(event, coin, *n))
            .collect();
        assert!(
            body["result"]["failed_sends"] == Json::Array(expected),
            "the answer carries the failed sends with the four members of an item"
        );
        assert!(
            body["result"]["recorded_by_swap"] == serde_json::to_value(&status.recorded_by_swap).unwrap(),
            "the claims and refunds of the success events are answered as before"
        );

        assert!(node.files_under_swaps() == files_before, "the method changes no file");
    }
}

/// T68 item 7 (CRD ch.51, status note of 2026-12-14 after R105, item 10), maker and taker: the bytes of a claim are
/// answered on request. Without `include_claim_bytes`, and with it false, the item of a claim has its id and an empty
/// `tx_hex`, while the items of a payment and of a refund have their bytes; with it true every item has its bytes.
/// The event, the coin and the order of the items, and every other member of the result, are the same for each form
/// of the request. A swap of version two answers the empty list with the member. The method changes no file.
///
/// No assertion message carries a value or an answer: the messages are fixed texts.
#[test]
fn t68_the_bytes_of_a_claim_are_answered_on_request() {
    let node = Node::new();
    // An expected item: the type name of the event, the ticker of the coin, the number of the fixture's member and
    // whether the event is a claim.
    type Item = (&'static str, &'static str, u8, bool);
    // RIN is the maker coin and KMD is the taker coin.
    let cases: [(Role, Outcome, &[Item]); 4] = [
        (Role::Maker, Outcome::PaymentSendFailure, &[(
            "MakerPaymentTransactionFailed",
            "RIN",
            1,
            false,
        )]),
        (Role::Maker, Outcome::ClaimAndRefundSendFailure, &[
            ("TakerPaymentSpendFailed", "KMD", 2, true),
            ("MakerPaymentRefundFailed", "RIN", 3, false),
        ]),
        (Role::Taker, Outcome::PaymentSendFailure, &[(
            "TakerPaymentTransactionFailed",
            "KMD",
            1,
            false,
        )]),
        (Role::Taker, Outcome::ClaimAndRefundSendFailure, &[
            ("MakerPaymentSpendFailed", "RIN", 2, true),
            ("TakerPaymentRefundFailed", "KMD", 3, false),
        ]),
    ];
    let mut claims_checked = 0;
    for (role, outcome, items) in cases {
        let uuid = Uuid::new_v4();
        block_on(record(uuid, role, "RIN", "KMD", outcome, false).save_to_db(&node.ctx)).unwrap();
        let files_before = node.files_under_swaps();
        let mut other_members: Option<Json> = None;

        // The request without the member, with it false and with it true.
        for member in [None, Some(false), Some(true)] {
            let with_claim_bytes = member == Some(true);
            let Ok(status) = node.status_with_claim_bytes(&uuid, with_claim_bytes) else {
                panic!("the status of a saved swap is answered");
            };
            assert!(
                status.failed_sends.len() == items.len(),
                "the list has one item per send-failure event with the member"
            );
            for (item, (event, coin, n, is_claim)) in status.failed_sends.iter().zip(items) {
                let stored = failed_send(event, coin, *n);
                assert!(
                    item.event == stored.event && item.coin == stored.coin && item.tx_hash == stored.tx_hash,
                    "an item keeps its event, its coin and its id"
                );
                if !*is_claim {
                    assert!(
                        item.tx_hex == stored.tx_hex,
                        "the item of a payment or of a refund does not have its bytes"
                    );
                } else if with_claim_bytes {
                    assert!(
                        item.tx_hex == stored.tx_hex,
                        "the item of a claim does not have its bytes on request"
                    );
                    claims_checked += 1;
                } else {
                    assert!(
                        item.tx_hex.0.is_empty(),
                        "the item of a claim has its bytes without the request for them"
                    );
                    claims_checked += 1;
                }
            }

            let mut params = json!({ "uuid": uuid });
            if let Some(member) = member {
                params["include_claim_bytes"] = json!(member);
            }
            let Ok(mut body) = node.legacy_status(params) else {
                panic!("the legacy form answers the status of a saved swap");
            };
            assert!(
                body["result"]["failed_sends"] == serde_json::to_value(&status.failed_sends).unwrap(),
                "the legacy form answers the items of the typed form"
            );
            let Some(result) = body["result"].as_object_mut() else {
                panic!("the result is an object");
            };
            assert!(
                result.remove("failed_sends").is_some(),
                "the list is present in every form of the request"
            );
            let others = Json::Object(result.clone());
            match &other_members {
                Some(first) => assert!(
                    *first == others,
                    "the member of the request changes another member of the result"
                ),
                None => other_members = Some(others),
            }
        }

        assert!(node.files_under_swaps() == files_before, "the method changes no file");
    }
    // The claim of a maker and the claim of a taker, each in the three forms of the request.
    assert!(claims_checked == 6, "the claim items of both roles were checked");

    let (uuid, _storage) = node.store_v2_maker();
    for member in [false, true] {
        let Ok(status) = node.status_with_claim_bytes(&uuid, member) else {
            panic!("the status of a swap of version two is answered");
        };
        assert!(
            status.version == SwapRecordVersion::V2 && status.failed_sends.is_empty(),
            "a swap of version two answers no failed send"
        );
        let Ok(body) = node.legacy_status(json!({ "uuid": uuid, "include_claim_bytes": member })) else {
            panic!("the legacy form answers the status of a swap of version two");
        };
        assert!(
            body["result"]["failed_sends"] == json!([]),
            "the list of a swap of version two is present and empty"
        );
    }
}

/// Unsets the member `failed_tx` of every send-failure event of the record.
fn without_failed_tx(swap: &mut SavedSwap) {
    use super::maker_swap::MakerSwapEvent;
    match swap {
        SavedSwap::Maker(saved) => {
            for saved_event in saved.events.iter_mut() {
                if let MakerSwapEvent::MakerPaymentTransactionFailed(error)
                | MakerSwapEvent::TakerPaymentSpendFailed(error)
                | MakerSwapEvent::MakerPaymentRefundFailed(error) = &mut saved_event.event
                {
                    error.failed_tx = None;
                }
            }
        },
        SavedSwap::Taker(saved) => {
            for saved_event in saved.events.iter_mut() {
                if let TakerSwapEvent::TakerPaymentTransactionFailed(error)
                | TakerSwapEvent::MakerPaymentSpendFailed(error)
                | TakerSwapEvent::TakerPaymentRefundFailed(error) = &mut saved_event.event
                {
                    error.failed_tx = None;
                }
            }
        },
    }
}

/// T68 item 5: `failed_sends` is present and empty for a record without a send-failure event, for a record whose
/// send-failure events hold no member, and for a swap of version two.
#[test]
fn t68_the_status_answers_an_empty_list_without_a_failed_send() {
    let node = Node::new();
    for role in [Role::Maker, Role::Taker] {
        let mut records = vec![
            record(Uuid::new_v4(), role, "RIN", "KMD", Outcome::Success, false),
            record(Uuid::new_v4(), role, "RIN", "KMD", Outcome::PaymentStageFailure, false),
        ];
        for outcome in [Outcome::PaymentSendFailure, Outcome::ClaimAndRefundSendFailure] {
            let mut swap = record(Uuid::new_v4(), role, "RIN", "KMD", outcome, false);
            without_failed_tx(&mut swap);
            records.push(swap);
        }
        for swap in records {
            let uuid = *swap.uuid();
            block_on(swap.save_to_db(&node.ctx)).unwrap();
            let Ok(status) = node.status(&uuid) else {
                panic!("the status of a saved swap is answered");
            };
            assert!(
                status.failed_sends.is_empty(),
                "a record without the member answers no failed send"
            );
            let Ok(body) = node.legacy_status(json!({ "uuid": uuid })) else {
                panic!("the legacy form answers the status of a saved swap");
            };
            assert!(
                body["result"]["failed_sends"] == json!([]),
                "the list is present and empty"
            );
        }
    }

    let (uuid, _storage) = node.store_v2_maker();
    let Ok(status) = node.status(&uuid) else {
        panic!("the status of a swap of version two is answered");
    };
    assert!(
        status.version == SwapRecordVersion::V2 && status.failed_sends.is_empty(),
        "a swap of version two answers no failed send"
    );
    let Ok(body) = node.legacy_status(json!({ "uuid": uuid })) else {
        panic!("the legacy form answers the status of a swap of version two");
    };
    assert!(
        body["result"]["failed_sends"] == json!([]),
        "the list of a swap of version two is present and empty"
    );
}

// ---------------------------------------------------------------------------------------------------------
// T68: the bytes of a claim in `attempts` and in `recorded_by_swap` (CRD ch.51, status note of 2026-12-14 after R105,
// item 11)
// ---------------------------------------------------------------------------------------------------------

/// An entry of the record with a transaction of `action` on `coin`: the id is 32 bytes `n` and the transaction is 40
/// bytes `n + 1`. Each byte `r` of `replaced` gives one replaced transaction with the id of 32 bytes `r` and 40 bytes
/// `r + 1`.
fn entry_with_tx(started_at: u64, action: RecoveredSwapAction, coin: &str, n: u8, replaced: &[u8]) -> RecoveryEntry {
    let mut entry = entry(started_at, RecoveryBroadcast::Unknown, Some("the send failed"));
    entry.stage = Some(match action {
        RecoveredSwapAction::SpentOtherPayment => RecoveryStage::SpendOtherPayment,
        RecoveredSwapAction::RefundedMyPayment => RecoveryStage::RefundMyPayment,
    });
    entry.action = Some(action);
    entry.coin = Some(coin.to_owned());
    entry.tx_hash = Some(BytesJson::from(vec![n; 32]));
    entry.tx_hex = Some(BytesJson::from(vec![n + 1; 40]));
    entry.refused_before = replaced
        .iter()
        .map(|r| RefusedTx {
            tx_hash: BytesJson::from(vec![*r; 32]),
            tx_hex: BytesJson::from(vec![*r + 1; 40]),
            error: "the broadcast was refused".to_owned(),
        })
        .collect();
    entry
}

/// The request of the legacy form for `uuid`: without `include_claim_bytes` for `None`, with it otherwise.
fn params_with_claim_bytes(uuid: &Uuid, member: Option<bool>) -> Json {
    let mut params = json!({ "uuid": uuid });
    if let Some(member) = member {
        params["include_claim_bytes"] = json!(member);
    }
    params
}

/// T68, `attempts` (CRD ch.51, status note of 2026-12-14 after R105, item 11): without `include_claim_bytes`, and
/// with it false, a claim entry keeps its id, has an empty `tx_hex`, and each of its replaced transactions keeps its
/// id and its error and has an empty `tx_hex`; with it true the entry is answered as stored. An entry without an
/// action is answered like a claim entry: one with `tx_hex` and a replaced transaction, and one with replaced
/// transactions only, which gets no `tx_hex`. A refund entry and an entry without a transaction are answered as
/// stored in every case, and an entry without the member `tx_hex` gets none. The record file, the saved swap and
/// what `load_attempts` reads are the same after the calls.
///
/// No assertion message carries a value or an answer: the messages are fixed texts.
#[test]
fn t68_the_claim_entries_of_attempts_have_their_bytes_on_request() {
    let node = Node::new();
    let uuid = node.save_legacy(Role::Maker);
    let claim = entry_with_tx(10, RecoveredSwapAction::SpentOtherPayment, "KMD", 0xc1, &[0xc3, 0xc5]);
    let refund = entry_with_tx(20, RecoveredSwapAction::RefundedMyPayment, "RIN", 0xd1, &[0xd3]);
    let without_tx = entry(30, RecoveryBroadcast::None, Some("Too early to refund"));
    let mut claim_without_bytes = entry_with_tx(40, RecoveredSwapAction::SpentOtherPayment, "KMD", 0xc7, &[]);
    claim_without_bytes.tx_hex = None;
    // Two entries without an action: one with its transaction and a replaced one, one with replaced ones only.
    let mut unnamed = entry_with_tx(50, RecoveredSwapAction::RefundedMyPayment, "RIN", 0xe1, &[0xe3]);
    unnamed.action = None;
    unnamed.stage = None;
    let mut unnamed_replaced_only =
        entry_with_tx(60, RecoveredSwapAction::RefundedMyPayment, "RIN", 0xe5, &[0xe7, 0xe9]);
    unnamed_replaced_only.action = None;
    unnamed_replaced_only.stage = None;
    unnamed_replaced_only.tx_hash = None;
    unnamed_replaced_only.tx_hex = None;
    let stored = vec![
        claim.clone(),
        refund.clone(),
        without_tx.clone(),
        claim_without_bytes.clone(),
        unnamed.clone(),
        unnamed_replaced_only.clone(),
    ];
    for entry in &stored {
        block_on(record_attempt(&node.ctx, &uuid, entry.clone()));
    }
    assert!(
        node.entries(&uuid) == stored,
        "the record holds the six entries as they were written"
    );
    let record_before = std::fs::read(node.record_path(&uuid)).unwrap();
    let saved_before = node.saved_bytes(&uuid);
    let files_before = node.files_under_swaps();

    // The entries as an answer without the request for the bytes carries them.
    let mut hidden_claim = claim.clone();
    hidden_claim.tx_hex = Some(BytesJson::default());
    for replaced in hidden_claim.refused_before.iter_mut() {
        replaced.tx_hex = BytesJson::default();
    }
    let mut hidden_unnamed = unnamed.clone();
    hidden_unnamed.tx_hex = Some(BytesJson::default());
    for replaced in hidden_unnamed.refused_before.iter_mut() {
        replaced.tx_hex = BytesJson::default();
    }
    let mut hidden_unnamed_replaced_only = unnamed_replaced_only.clone();
    for replaced in hidden_unnamed_replaced_only.refused_before.iter_mut() {
        replaced.tx_hex = BytesJson::default();
    }
    let hidden = vec![
        hidden_claim,
        refund.clone(),
        without_tx.clone(),
        claim_without_bytes.clone(),
        hidden_unnamed,
        hidden_unnamed_replaced_only,
    ];
    let claim_bytes = ["c2".repeat(40), "c4".repeat(40), "c6".repeat(40)];
    let refund_bytes = ["d2".repeat(40), "d4".repeat(40)];
    let unnamed_bytes = ["e2".repeat(40), "e4".repeat(40), "e8".repeat(40), "ea".repeat(40)];

    for member in [None, Some(false), Some(true)] {
        let with_claim_bytes = member == Some(true);
        let expected = if with_claim_bytes { &stored } else { &hidden };
        let Ok(status) = node.status_with_claim_bytes(&uuid, with_claim_bytes) else {
            panic!("the status of a saved swap is answered");
        };
        let answered = &status.attempts;
        assert!(answered.len() == 6, "the answer holds every entry of the record");
        assert!(
            answered[0].tx_hash == claim.tx_hash,
            "a claim entry does not keep its id"
        );
        if with_claim_bytes {
            assert!(
                answered[0].tx_hex == claim.tx_hex,
                "a claim entry does not have its bytes on request"
            );
            assert!(
                answered[0].refused_before == claim.refused_before,
                "the replaced transactions of a claim entry are not answered as stored on request"
            );
        } else {
            assert!(
                answered[0].tx_hex == Some(BytesJson::default()),
                "a claim entry has its bytes without the request for them"
            );
            assert!(
                answered[0].refused_before.len() == claim.refused_before.len(),
                "a claim entry does not keep its replaced transactions"
            );
            for (replaced, stored) in answered[0].refused_before.iter().zip(&claim.refused_before) {
                assert!(
                    replaced.tx_hash == stored.tx_hash && replaced.error == stored.error,
                    "a replaced transaction of a claim entry does not keep its id and its error"
                );
                assert!(
                    replaced.tx_hex.0.is_empty(),
                    "a replaced transaction of a claim entry has its bytes without the request for them"
                );
            }
        }
        assert!(answered[1] == refund, "a refund entry is not answered as stored");
        assert!(
            answered[2] == without_tx,
            "an entry without a transaction is not answered as stored"
        );
        assert!(
            answered[3] == claim_without_bytes,
            "a claim entry without the member tx_hex is not answered as stored"
        );
        assert!(
            answered[4].tx_hash == unnamed.tx_hash && answered[5].tx_hash == unnamed_replaced_only.tx_hash,
            "an entry without an action does not keep its id as stored"
        );
        assert!(
            answered[5].tx_hex.is_none(),
            "an entry without an action and without the member tx_hex got one"
        );
        if with_claim_bytes {
            assert!(
                answered[4] == unnamed && answered[5] == unnamed_replaced_only,
                "an entry without an action is not answered as stored on request"
            );
        } else {
            assert!(
                answered[4].tx_hex == Some(BytesJson::default()),
                "an entry without an action has its bytes without the request for them"
            );
            for (answered, stored) in [(&answered[4], &unnamed), (&answered[5], &unnamed_replaced_only)] {
                assert!(
                    answered.refused_before.len() == stored.refused_before.len(),
                    "an entry without an action does not keep its replaced transactions"
                );
                for (replaced, stored) in answered.refused_before.iter().zip(&stored.refused_before) {
                    assert!(
                        replaced.tx_hash == stored.tx_hash && replaced.error == stored.error,
                        "a replaced transaction of an entry without an action does not keep its id and its error"
                    );
                    assert!(
                        replaced.tx_hex.0.is_empty(),
                        "a replaced transaction of an entry without an action has its bytes without the request"
                    );
                }
            }
        }
        assert!(
            answered == expected,
            "another member of an entry differs from the stored one"
        );

        let Ok(body) = node.legacy_status(params_with_claim_bytes(&uuid, member)) else {
            panic!("the legacy form answers the status of a saved swap");
        };
        let attempts = &body["result"]["attempts"];
        assert!(
            *attempts == serde_json::to_value(expected).unwrap(),
            "the legacy form answers the entries of the typed form"
        );
        assert!(
            attempts[2].get("tx_hex").is_none()
                && attempts[3].get("tx_hex").is_none()
                && attempts[5].get("tx_hex").is_none(),
            "an entry without the member tx_hex got one"
        );
        if !with_claim_bytes {
            assert!(
                attempts[0]["tx_hex"] == ""
                    && attempts[0]["refused_before"][0]["tx_hex"] == ""
                    && attempts[0]["refused_before"][1]["tx_hex"] == "",
                "the hidden bytes of a claim entry are not an empty tx_hex"
            );
            assert!(
                attempts[4]["tx_hex"] == ""
                    && attempts[4]["refused_before"][0]["tx_hex"] == ""
                    && attempts[5]["refused_before"][0]["tx_hex"] == ""
                    && attempts[5]["refused_before"][1]["tx_hex"] == "",
                "the hidden bytes of an entry without an action are not an empty tx_hex"
            );
        }
        let text = body.to_string();
        for bytes in &unnamed_bytes {
            assert!(
                text.contains(bytes.as_str()) == with_claim_bytes,
                "the bytes of an entry without an action are not in the answer exactly on request"
            );
        }
        for bytes in &claim_bytes {
            assert!(
                text.contains(bytes.as_str()) == with_claim_bytes,
                "the bytes of a claim entry are not in the answer exactly on request"
            );
        }
        for bytes in &refund_bytes {
            assert!(
                text.contains(bytes.as_str()),
                "the bytes of a refund entry are not in the answer"
            );
        }
    }

    assert!(
        std::fs::read(node.record_path(&uuid)).unwrap() == record_before,
        "the record file is not byte for byte the one before the calls"
    );
    assert!(
        node.saved_bytes(&uuid) == saved_before && node.files_under_swaps() == files_before,
        "the method changes a file"
    );
    assert!(
        node.entries(&uuid) == stored,
        "the record is not read as stored after the calls"
    );
}

/// An item of `recorded_by_swap` of a legacy swap.
fn recorded(
    action: RecoveredSwapAction,
    coin: &str,
    tx_hash: &[u8],
    tx_hex: &[u8],
    source: RecordedSource,
) -> RecordedTransaction {
    RecordedTransaction {
        action,
        coin: coin.to_owned(),
        tx_hash: Some(BytesJson::from(tx_hash.to_vec())),
        tx_hex: BytesJson::from(tx_hex.to_vec()),
        source,
    }
}

/// `items` as an answer without the request for the bytes carries them: the claim items have an empty `tx_hex`.
fn with_claim_bytes_hidden(items: &[RecordedTransaction]) -> Vec<RecordedTransaction> {
    items
        .iter()
        .cloned()
        .map(|mut item| {
            if item.action == RecoveredSwapAction::SpentOtherPayment {
                item.tx_hex = BytesJson::default();
            }
            item
        })
        .collect()
}

/// Checks `recorded_by_swap` of the swap `uuid`, whose saved events hold `stored`, in the three forms of the request:
/// without `include_claim_bytes`, and with it false, a claim item keeps every member but the bytes and has an empty
/// `tx_hex`; with it true every item is the stored one. An item of another action is the stored one in every case.
fn check_recorded_by_swap(node: &Node, uuid: &Uuid, stored: &[RecordedTransaction]) {
    let hidden = with_claim_bytes_hidden(stored);
    for member in [None, Some(false), Some(true)] {
        let with_claim_bytes = member == Some(true);
        let expected = if with_claim_bytes { stored } else { &hidden[..] };
        let Ok(status) = node.status_with_claim_bytes(uuid, with_claim_bytes) else {
            panic!("the status of a saved swap is answered");
        };
        let answered = &status.recorded_by_swap;
        assert!(
            answered.len() == stored.len(),
            "the answer holds every claim and refund of the saved events"
        );
        for (item, stored) in answered.iter().zip(stored) {
            assert!(
                item.action == stored.action
                    && item.coin == stored.coin
                    && item.tx_hash == stored.tx_hash
                    && item.source == stored.source,
                "an item does not keep its action, its coin, its id and its source"
            );
            if stored.action != RecoveredSwapAction::SpentOtherPayment {
                assert!(item.tx_hex == stored.tx_hex, "a refund item does not have its bytes");
            } else if with_claim_bytes {
                assert!(
                    item.tx_hex == stored.tx_hex,
                    "a claim item does not have its bytes on request"
                );
            } else {
                assert!(
                    item.tx_hex.0.is_empty(),
                    "a claim item has its bytes without the request for them"
                );
            }
        }

        let Ok(body) = node.legacy_status(params_with_claim_bytes(uuid, member)) else {
            panic!("the legacy form answers the status of a saved swap");
        };
        assert!(
            body["result"]["recorded_by_swap"] == serde_json::to_value(expected).unwrap(),
            "the legacy form answers the items of the typed form"
        );
    }
}

/// T68, `recorded_by_swap` (CRD ch.51, status note of 2026-12-14 after R105, item 11): a claim item of a legacy maker
/// record and of a legacy taker record, sent by the swap and sent by a watcher, has its id and an empty `tx_hex`
/// without `include_claim_bytes` and its bytes with it; a refund item has its bytes in every case. A claim item of a
/// swap of version two follows the same rule and has no `tx_hash`, as before. The saved swaps are the same files
/// after the calls.
///
/// No assertion message carries a value or an answer: the messages are fixed texts.
#[test]
fn t68_the_claim_items_of_recorded_by_swap_have_their_bytes_on_request() {
    use super::maker_swap::{MakerSavedEvent, MakerSwapEvent};
    use super::swap_v2_common::StoredMakerNegotiationData;
    use RecordedSource::{Swap, Watcher};
    use RecoveredSwapAction::{RefundedMyPayment, SpentOtherPayment};
    let node = Node::new();

    // A maker record: the claim of the swap's own run, which the builder gives, and a refund.
    let maker = Uuid::new_v4();
    let mut swap = record(maker, Role::Maker, "RIN", "KMD", Outcome::Success, false);
    if let SavedSwap::Maker(saved) = &mut swap {
        let at = saved.events.len() - 1;
        saved.events.insert(at, MakerSavedEvent {
            timestamp: 1_700_000_500_000,
            event: MakerSwapEvent::MakerPaymentRefunded(Some(tx_id("b1b2", "b3b4"))),
        });
    }
    block_on(swap.save_to_db(&node.ctx)).unwrap();
    let maker_file = node.saved_bytes(&maker);
    check_recorded_by_swap(&node, &maker, &[
        recorded(SpentOtherPayment, "KMD", &[0x0d, 0x0e, 0x0f], &[0x0a, 0x0b, 0x0c], Swap),
        recorded(RefundedMyPayment, "RIN", &[0xb3, 0xb4], &[0xb1, 0xb2], Swap),
    ]);
    assert!(
        node.saved_bytes(&maker) == maker_file,
        "the method changes the saved swap"
    );

    // A taker record: the claim of the swap's own run, which the builder gives, a claim of a watcher and a refund.
    let taker = Uuid::new_v4();
    let mut swap = record(taker, Role::Taker, "RIN", "KMD", Outcome::Success, false);
    if let SavedSwap::Taker(saved) = &mut swap {
        let at = saved.events.len() - 1;
        saved.events.insert(at, TakerSavedEvent {
            timestamp: 1_700_000_500_000,
            event: TakerSwapEvent::MakerPaymentSpentByWatcher(tx_id("a1a2", "a3a4")),
        });
        saved.events.insert(at + 1, TakerSavedEvent {
            timestamp: 1_700_000_501_000,
            event: TakerSwapEvent::TakerPaymentRefunded(Some(tx_id("b5b6", "b7b8"))),
        });
    }
    block_on(swap.save_to_db(&node.ctx)).unwrap();
    let taker_file = node.saved_bytes(&taker);
    check_recorded_by_swap(&node, &taker, &[
        recorded(SpentOtherPayment, "RIN", &[0x0d, 0x0e, 0x0f], &[0x0a, 0x0b, 0x0c], Swap),
        recorded(SpentOtherPayment, "RIN", &[0xa3, 0xa4], &[0xa1, 0xa2], Watcher),
        recorded(RefundedMyPayment, "KMD", &[0xb7, 0xb8], &[0xb5, 0xb6], Swap),
    ]);
    assert!(
        node.saved_bytes(&taker) == taker_file,
        "the method changes the saved swap"
    );

    // A maker swap of version two: its claim and its refund, each without `tx_hash`.
    let (uuid, mut storage) = node.store_v2_maker();
    block_on(storage.store_event(uuid, MakerV2Event::TakerPaymentSpent {
        maker_coin_start_block: 1,
        taker_coin_start_block: 2,
        maker_payment: StoredTx::with_fixed_hash(vec![0x01]),
        taker_payment: StoredTx::with_fixed_hash(vec![0x02]),
        taker_payment_spend: StoredTx::with_fixed_hash(vec![0xe1, 0xe2]),
        negotiation_data: StoredMakerNegotiationData {
            taker_secret_hash: BytesJson::from(vec![0x03; 20]),
            taker_coin_htlc_pub: BytesJson::from(vec![0x02; 33]),
            maker_coin_htlc_pub: BytesJson::from(vec![0x03; 33]),
            taker_coin_swap_contract: None,
            maker_coin_swap_contract: None,
            taker_payment_locktime: 1_700_003_600,
            taker_funding_locktime: 1_700_007_200,
            taker_coin_maker_address: None,
        },
    }))
    .unwrap();
    block_on(storage.store_event(uuid, MakerV2Event::MakerPaymentRefunded {
        maker_payment: StoredTx::with_fixed_hash(vec![0x01]),
        maker_payment_refund: StoredTx::with_fixed_hash(vec![0xe3, 0xe4]),
        reason: AbortReason::FailedToSendTx("test".to_owned()),
    }))
    .unwrap();
    let claim = RecordedTransaction {
        action: SpentOtherPayment,
        coin: "MARTY".to_owned(),
        tx_hash: None,
        tx_hex: BytesJson::from(vec![0xe1, 0xe2]),
        source: Swap,
    };
    let refund = RecordedTransaction {
        action: RefundedMyPayment,
        coin: "DOC".to_owned(),
        tx_hash: None,
        tx_hex: BytesJson::from(vec![0xe3, 0xe4]),
        source: Swap,
    };
    check_recorded_by_swap(&node, &uuid, &[claim, refund]);
    let Ok(body) = node.legacy_status(json!({ "uuid": uuid })) else {
        panic!("the legacy form answers the status of a swap of version two");
    };
    assert!(
        body["result"]["version"] == "v2"
            && body["result"]["recorded_by_swap"]
                == json!([
                    { "action": "SpentOtherPayment", "coin": "MARTY", "tx_hex": "", "source": "swap" },
                    { "action": "RefundedMyPayment", "coin": "DOC", "tx_hex": "e3e4", "source": "swap" },
                ]),
        "the claim item of a swap of version two is not answered without its bytes and without tx_hash"
    );
}

/// CRD ch.51, status note of 2026-12-22 after R117: what the recovery reads from the record to hold a new refund
/// back, and what it does when the record is not there to read.
mod earlier_refunds {
    use super::saved_swap::hold_back_for_earlier_refunds;
    use super::*;
    use coins::SwapOps;
    use mocktopus::mocking::*;

    const REFUND_HEX: [u8; 2] = [0x0a, 0x01];
    const REFUND_HASH: [u8; 2] = [0xf1, 0x01];

    fn stub_coin(claim_expiry_bound: Option<u64>) -> coins::MmCoinEnum {
        coins::TestCoin::claim_expiry_bound_secs.mock_safe(move |_| MockResult::Return(claim_expiry_bound));
        // The coin holds back every recorded transaction for a minute.
        coins::TestCoin::recorded_refund_blocks_until_ms
            .mock_safe(|_, _, now_ms| MockResult::Return(Some(now_ms + 60_000)));
        coins::MmCoinEnum::Test(coins::TestCoin::new("RIN"))
    }

    fn recorded(
        started_at: u64,
        broadcast: RecoveryBroadcast,
        origin: RecoveryOrigin,
        action: RecoveredSwapAction,
        coin: &str,
    ) -> RecoveryEntry {
        RecoveryEntry {
            action: Some(action),
            coin: Some(coin.to_owned()),
            tx_hash: Some(REFUND_HASH.to_vec().into()),
            tx_hex: Some(REFUND_HEX.to_vec().into()),
            origin,
            ..entry(started_at, broadcast, None)
        }
    }

    /// What a refund of the own payment on RIN is answered after the record was read for `coin`: the text of the
    /// refusal, or `None` when the refund goes on.
    fn refund_answer(
        coin: &coins::MmCoinEnum,
        stages: &RecoveryStages,
        uuid: &Uuid,
    ) -> Option<Result<RecoveredSwap, String>> {
        block_on(stages.before_send(uuid, coin, RecoveredSwapAction::RefundedMyPayment, &[]))
    }

    fn held_back(answer: Option<Result<RecoveredSwap, String>>) -> bool {
        match answer {
            Some(Err(text)) => text.contains("Too early to refund again"),
            _ => false,
        }
    }

    /// (c) An entry left as `sending` (node stop) and an entry of the swap's own run hold a refund back as an entry of
    /// a recovery does; a recorded claim and a refund on another coin do not.
    #[test]
    fn sending_entries_and_entries_of_the_run_hold_a_refund_back() {
        let coin = stub_coin(Some(150));
        for (broadcast, origin) in [
            (RecoveryBroadcast::Sending, RecoveryOrigin::Recovery),
            (RecoveryBroadcast::Unknown, RecoveryOrigin::Swap),
            (RecoveryBroadcast::Accepted, RecoveryOrigin::Recovery),
        ] {
            let node = Node::new();
            let uuid = Uuid::new_v4();
            block_on(record_attempt(
                &node.ctx,
                &uuid,
                recorded(10, broadcast, origin, RecoveredSwapAction::RefundedMyPayment, "RIN"),
            ));
            let stages = RecoveryStages::for_legacy(Vec::new());
            block_on(hold_back_for_earlier_refunds(&node.ctx, &uuid, &coin, &stages));
            assert!(
                held_back(refund_answer(&coin, &stages, &uuid)),
                "{broadcast:?} {origin:?}"
            );
        }

        // A recorded claim, and a refund on another coin, hold nothing back.
        let node = Node::new();
        let uuid = Uuid::new_v4();
        block_on(record_attempt(
            &node.ctx,
            &uuid,
            recorded(
                10,
                RecoveryBroadcast::Sending,
                RecoveryOrigin::Recovery,
                RecoveredSwapAction::SpentOtherPayment,
                "RIN",
            ),
        ));
        block_on(record_attempt(
            &node.ctx,
            &uuid,
            recorded(
                20,
                RecoveryBroadcast::Sending,
                RecoveryOrigin::Recovery,
                RecoveredSwapAction::RefundedMyPayment,
                "KMD",
            ),
        ));
        let stages = RecoveryStages::for_legacy(Vec::new());
        block_on(hold_back_for_earlier_refunds(&node.ctx, &uuid, &coin, &stages));
        assert!(refund_answer(&coin, &stages, &uuid).is_none());
    }

    /// (g) A record that cannot be read does not stop the refund: nothing is held back, and the call goes on.
    #[test]
    fn a_record_that_cannot_be_read_does_not_hold_the_refund_back() {
        let coin = stub_coin(Some(150));
        let node = Node::new();
        let uuid = Uuid::new_v4();
        std::fs::create_dir_all(node.ctx.dbdir().join("SWAPS").join("RECOVERY")).unwrap();
        std::fs::write(node.record_path(&uuid), b"this is not a record").unwrap();
        assert!(block_on(load_attempts(&node.ctx, &uuid)).is_err());
        let stages = RecoveryStages::for_legacy(Vec::new());
        block_on(hold_back_for_earlier_refunds(&node.ctx, &uuid, &coin, &stages));
        assert!(refund_answer(&coin, &stages, &uuid).is_none());
    }

    /// (h) A coin without `claim_expiry_bound_secs`: the record is not read, so a recorded refund holds nothing back
    /// and a record that cannot be read changes nothing.
    #[test]
    fn a_coin_without_a_claim_expiry_bound_does_not_read_the_record() {
        let coin = stub_coin(None);
        let node = Node::new();
        let uuid = Uuid::new_v4();
        block_on(record_attempt(
            &node.ctx,
            &uuid,
            recorded(
                10,
                RecoveryBroadcast::Sending,
                RecoveryOrigin::Recovery,
                RecoveredSwapAction::RefundedMyPayment,
                "RIN",
            ),
        ));
        let stages = RecoveryStages::for_legacy(Vec::new());
        block_on(hold_back_for_earlier_refunds(&node.ctx, &uuid, &coin, &stages));
        assert!(refund_answer(&coin, &stages, &uuid).is_none());
    }
}

/// T89 (CRD ch.51 §51.10A item 3.1): the status of a legacy record whose refund event has `"data": null` equals that
/// of the same record whose refund event carries the empty identifier of R14, for a maker record and a taker record:
/// the refund is listed with an empty `tx_hash` and an empty `tx_hex`, in the typed form and in the legacy form.
#[test]
fn t51_89_the_status_of_a_null_refund_equals_that_of_the_empty_identifier() {
    use super::maker_swap::{MakerSavedEvent, MakerSwapEvent};
    let node = Node::new();
    let with_refund = |role: Role, refund: Option<TransactionIdentifier>| {
        let uuid = Uuid::new_v4();
        let mut swap = record(uuid, role, "RIN", "KMD", Outcome::Success, false);
        match &mut swap {
            SavedSwap::Maker(saved) => {
                let at = saved.events.len() - 1;
                saved.events.insert(at, MakerSavedEvent {
                    timestamp: 1_700_000_500_000,
                    event: MakerSwapEvent::MakerPaymentRefunded(refund),
                });
            },
            SavedSwap::Taker(saved) => {
                let at = saved.events.len() - 1;
                saved.events.insert(at, TakerSavedEvent {
                    timestamp: 1_700_000_500_000,
                    event: TakerSwapEvent::TakerPaymentRefunded(refund),
                });
            },
        }
        block_on(swap.save_to_db(&node.ctx)).unwrap();
        uuid
    };
    let legacy_recorded = |uuid: Uuid| {
        let Ok(body) = node.legacy_status(json!({ "uuid": uuid })) else {
            panic!("the legacy form answers the status of a saved swap");
        };
        body["result"]["recorded_by_swap"].clone()
    };
    for role in [Role::Maker, Role::Taker] {
        let null = with_refund(role, None);
        let empty = with_refund(role, Some(TransactionIdentifier::empty()));
        let (null_status, empty_status) = (node.status(&null).unwrap(), node.status(&empty).unwrap());
        assert!(
            null_status.recorded_by_swap == empty_status.recorded_by_swap,
            "the null refund is listed as the empty identifier"
        );
        assert!(
            null_status
                .recorded_by_swap
                .iter()
                .any(|item| item.action == RecoveredSwapAction::RefundedMyPayment
                    && item.tx_hash.as_ref().is_some_and(|hash| hash.0.is_empty())
                    && item.tx_hex.0.is_empty()),
            "the refund is listed with an empty hash and no bytes"
        );
        assert!(
            (
                null_status.finished,
                null_status.recoverable,
                null_status.refund_not_before
            ) == (
                empty_status.finished,
                empty_status.recoverable,
                empty_status.refund_not_before
            ),
            "the other members of the status are equal"
        );
        assert!(
            legacy_recorded(null) == legacy_recorded(empty),
            "the legacy form lists the two refunds alike"
        );
    }
}
