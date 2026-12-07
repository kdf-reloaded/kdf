//! Tests of the recovery record at the end of `recover_funds_of_swap` and of `my_swap_recovery_status` (CRD ch.51
//! §51.6H; T44 items 2 and 10, T45, T46). No coin is activated, no network is used.

use super::maker_swap_v2::MakerSwapEvent as MakerV2Event;
use super::recovery_record::{load_attempts, logged_lines_naming, record_attempt, RecoveryBroadcast, RecoveryEntry};
use super::recovery_status::{RecordedSource, RecordedTransaction, SwapRecordVersion, SwapRecoveryStatusError, SwapRole};
use super::swap_v2_common::{AbortReason, MakerSwapStorage, RecoveryInFlight, RECOVERY_IN_FLIGHT};
use super::taker_swap::{TakerSavedEvent, TakerSwapEvent};
use super::terminal_report_tests::{record, Outcome, Role};
use super::*;
use common::block_on;
use db_common::sqlite::rusqlite::Connection;
use mm2_core::mm_ctx::MmCtxBuilder;
use mm2_state_machine::storable_state_machine::StateMachineStorage;
use serde_json::json;
use std::sync::{Arc, Mutex};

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
            recovery_status::SwapRecoveryStatusRequest { uuid: *uuid },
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
        error: error.map(str::to_owned),
        repeats: 1,
    }
}

/// T46, legacy maker: every member of R105, `refund_not_before` the own payment's lock time plus 3700, the claim of
/// the saved events with its source, and the entries of the record in order. The method changes no file.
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
        tx_hex: BytesJson::from(vec![0x0a, 0x0b, 0x0c]),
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
        json!([{ "action": "SpentOtherPayment", "coin": "KMD", "tx_hash": "0d0e0f", "tx_hex": "0a0b0c", "source": "swap" }])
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

/// T46, legacy taker: a claim of the node's own run and one of a watcher, each with its source; no record gives an
/// empty list of attempts.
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
            tx_hex: BytesJson::from(vec![0x0a, 0x0b, 0x0c]),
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
    use super::maker_swap_v2::{MakerSwapDbRepr, SerializableKeypairBytes};
    let node = Node::new();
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
    let mut storage = MakerSwapStorage::new(node.ctx.clone());
    block_on(storage.store_repr(uuid, repr)).unwrap();
    block_on(storage.store_event(uuid, MakerV2Event::MakerPaymentRefunded {
        maker_payment: BytesJson::from(vec![0x01]),
        maker_payment_refund: BytesJson::from(vec![0x02, 0x03]),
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
