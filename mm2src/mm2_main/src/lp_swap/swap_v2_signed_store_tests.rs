//! CRD ch.52 T2 at the level of the swap: the file of the saved sends of a version-two swap
//! (`swap_v2_signed_store.rs`), and the steps the states `Negotiated` and `TakerFundingReceived` run through it, with a
//! real file in a temporary database directory and a closure coin that counts its signatures and broadcasts. The
//! two machines cannot be built in a unit test, so their wiring is pinned at the source level, as in
//! `swap_step_stop.rs`.

use super::swap_step_stop::{answer_for_transition, WalletSendFailure, SAVED_SENDS_NOT_READ};
use super::swap_v2_common::{AbortReason, StoredTxPreimage, SwapStateMachineError};
use super::swap_v2_signed_store::*;
use super::taker_swap_v2::TakerSwapEvent;
use super::{maker_swap_v2::MakerSwapEvent, my_swaps_dir};
use coins::saved_fee::SaveSignedFee;
use coins::TransactionErr;
use common::block_on;
use mm2_core::mm_ctx::{MmArc, MmCtxBuilder};
use mm2_state_machine::storable_state_machine::TransitionAnswer;
use serde_json::json;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// A test node with a database directory of its own, removed when it is dropped.
struct Node {
    ctx: MmArc,
    dbdir: std::path::PathBuf,
}

impl Drop for Node {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dbdir); }
}

fn node() -> Node {
    let dbdir = std::env::temp_dir().join(format!("kdf-v2-signed-sends-{}", Uuid::new_v4()));
    let ctx = MmCtxBuilder::default()
        .with_conf(json!({ "dbdir": dbdir.to_string_lossy() }))
        .into_mm_arc();
    std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
    Node { ctx, dbdir }
}

fn preimage(seed: u8) -> StoredTxPreimage {
    StoredTxPreimage {
        preimage: vec![seed; 8].into(),
        signature: vec![seed + 1; 8].into(),
    }
}

fn save(save: &SendSave, bytes: &[u8]) -> Result<(), String> { block_on((save.save())(bytes.to_vec())) }

fn saved_funding(ctx: &MmArc, uuid: &Uuid) -> Option<Vec<u8>> { block_on(saved_taker_funding(ctx, uuid)).unwrap() }

/// A transaction of the closure coin: its signed bytes.
#[derive(Clone, Debug, PartialEq)]
struct TestTx(Vec<u8>);

/// A name of the transaction `bytes` that is not its bytes.
fn test_hash(bytes: &[u8]) -> Option<String> { bytes.first().map(|first| format!("tx-{first}")) }

/// A coin of closures: it signs a new transaction at each signature, and its nodes show what they took.
#[derive(Clone, Default)]
struct ClosureCoin {
    signatures: Arc<AtomicUsize>,
    broadcasts: Arc<Mutex<Vec<Vec<u8>>>>,
    /// The nodes hold these transactions: those they took, and those a test gave them.
    held: Arc<Mutex<Vec<Vec<u8>>>>,
    /// Set: the run ends after the save, before the broadcast.
    ends_after_the_save: Arc<AtomicBool>,
}

impl ClosureCoin {
    /// The send of a coin that saves first: it signs, saves and only then broadcasts.
    async fn send_saved_first(&self, save: SaveSignedFee) -> Option<Result<TestTx, TransactionErr>> {
        let n = self.signatures.fetch_add(1, Ordering::SeqCst) as u8;
        let bytes = vec![0x70 + n; 16];
        if let Err(e) = save(bytes.clone()).await {
            return Some(Err(TransactionErr::Plain(format!("not saved: {e}"))));
        }
        if self.ends_after_the_save.load(Ordering::SeqCst) {
            return Some(Err(TransactionErr::Plain("the run ended".to_owned())));
        }
        Some(Ok(self.broadcast(bytes)))
    }

    fn broadcast(&self, bytes: Vec<u8>) -> TestTx {
        self.broadcasts.lock().unwrap().push(bytes.clone());
        self.held.lock().unwrap().push(bytes.clone());
        TestTx(bytes)
    }

    /// The broadcast of saved bytes: a transaction the nodes hold counts as sent without a broadcast.
    async fn send_again(&self, bytes: Vec<u8>) -> Option<Result<TestTx, TransactionErr>> {
        if self.held.lock().unwrap().contains(&bytes) {
            return Some(Ok(TestTx(bytes)));
        }
        Some(Ok(self.broadcast(bytes)))
    }

    async fn plain(&self) -> Result<TestTx, TransactionErr> {
        panic!("the plain send is used although the coin saves first")
    }

    fn signatures(&self) -> usize { self.signatures.load(Ordering::SeqCst) }

    fn broadcasts(&self) -> Vec<Vec<u8>> { self.broadcasts.lock().unwrap().clone() }
}

fn sent(end: SendEnd<TestTx>) -> TestTx {
    match end {
        SendEnd::Sent(tx) => tx,
        SendEnd::Failed { text, .. } => panic!("the send failed: {text}"),
    }
}

fn failed(end: SendEnd<TestTx>) -> (String, WalletSendFailure) {
    match end {
        SendEnd::Sent(tx) => panic!("the send counts as sent: {tx:?}"),
        SendEnd::Failed { text, failure } => (text, failure),
    }
}

/// The two roles of T2 and their saves.
#[derive(Clone, Copy, Debug)]
enum Role {
    Taker,
    Maker,
}

const ROLES: [Role; 2] = [Role::Taker, Role::Maker];

fn role_save(ctx: &MmArc, uuid: Uuid, role: Role) -> Option<SendSave> {
    match role {
        Role::Taker => taker_funding_save(ctx, uuid),
        Role::Maker => maker_payment_save(ctx, uuid, preimage(0x41)),
    }
}

/// What the state of `role` finds saved: the bytes, and the preimage for the maker.
fn role_saved(ctx: &MmArc, uuid: &Uuid, role: Role) -> Option<(Vec<u8>, Option<StoredTxPreimage>)> {
    match role {
        Role::Taker => saved_funding(ctx, uuid).map(|bytes| (bytes, None)),
        Role::Maker => block_on(saved_maker_payment(ctx, uuid))
            .unwrap()
            .map(|saved| (saved.tx_bytes, Some(saved.funding_spend_preimage))),
    }
}

/// One run of the state of `role` as the states run it: the saved bytes are read first and sent again; with none,
/// the coin sends a new one, saved first.
fn run_state(ctx: &MmArc, uuid: Uuid, role: Role, coin: &ClosureCoin) -> (SendEnd<TestTx>, Option<StoredTxPreimage>) {
    match role_saved(ctx, &uuid, role) {
        Some((bytes, preimage)) => {
            let end = block_on(send_saved_again(bytes, |bytes| coin.send_again(bytes), test_hash));
            (end, preimage)
        },
        None => {
            let end = block_on(first_send(
                role_save(ctx, uuid, role),
                |save| coin.send_saved_first(save),
                || coin.plain(),
                test_hash,
            ));
            (end, matches!(role, Role::Maker).then_some(preimage(0x41)))
        },
    }
}

// The store ----------------------------------------------------------------------

/// The saved bytes read back; the same bytes saved again are a success; other bytes are refused unless the same send
/// saved the held ones; the maker's preimage is written with its payment.
#[test]
fn t52_2_the_store_round_trips_and_refuses_other_bytes() {
    let node = node();
    let uuid = Uuid::new_v4();
    assert_eq!(saved_funding(&node.ctx, &uuid), None, "a new swap holds a funding");

    let first_run = taker_funding_save(&node.ctx, uuid).unwrap();
    save(&first_run, &[1; 10]).unwrap();
    assert_eq!(saved_funding(&node.ctx, &uuid), Some(vec![1; 10]));
    save(&first_run, &[1; 10]).expect("the same bytes saved again are refused");

    let next_run = taker_funding_save(&node.ctx, uuid).unwrap();
    let refused = save(&next_run, &[2; 10]).expect_err("another run saved other bytes over the held ones");
    assert!(!refused.contains(&uuid.to_string()), "the text names the swap");
    assert_eq!(
        saved_funding(&node.ctx, &uuid),
        Some(vec![1; 10]),
        "a refusal changed the file"
    );
    save(&next_run, &[1; 10]).expect("the held bytes saved by another run are refused");

    // The repeat of the same send at a raised fee rate replaces its own earlier version.
    save(&first_run, &[3; 10]).expect("the repeat of the same send is refused");
    assert_eq!(saved_funding(&node.ctx, &uuid), Some(vec![3; 10]));
    assert_eq!(first_run.last_saved(), Some(vec![3; 10]));

    let maker_uuid = Uuid::new_v4();
    let maker = maker_payment_save(&node.ctx, maker_uuid, preimage(5)).unwrap();
    assert!(block_on(saved_maker_payment(&node.ctx, &maker_uuid)).unwrap().is_none());
    save(&maker, &[9; 12]).unwrap();
    let saved = block_on(saved_maker_payment(&node.ctx, &maker_uuid)).unwrap().unwrap();
    assert_eq!(saved.tx_bytes, vec![9; 12]);
    assert_eq!(saved.funding_spend_preimage.preimage, preimage(5).preimage);
    assert_eq!(saved.funding_spend_preimage.signature, preimage(5).signature);
    assert_eq!(
        saved_funding(&node.ctx, &maker_uuid),
        None,
        "the maker file holds a funding"
    );
}

/// The file is `SWAPS/V2_SIGNED/<uuid>.json`, beside `SWAPS/MY` and not in it, with no temporary file left; the
/// directory of the saved swaps stays empty.
#[test]
fn t52_2_the_store_lives_outside_the_saved_swaps_dir() {
    let node = node();
    let uuid = Uuid::new_v4();
    save(&taker_funding_save(&node.ctx, uuid).unwrap(), &[1; 10]).unwrap();

    let dir = signed_sends_dir(&node.ctx);
    assert_eq!(dir, node.ctx.dbdir().join("SWAPS").join("V2_SIGNED"));
    let files: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files, vec![format!("{uuid}.json")]);
    assert!(signed_sends_path(&node.ctx, &uuid).is_file());
    assert_eq!(std::fs::read_dir(my_swaps_dir(&node.ctx)).unwrap().count(), 0);
}

/// A file that does not parse, and a maker file with a payment and no preimage, answer an error, never "nothing
/// saved": the state then does not send.
#[test]
fn t52_2_an_unreadable_store_answers_an_error_not_none() {
    let node = node();
    let uuid = Uuid::new_v4();
    std::fs::create_dir_all(signed_sends_dir(&node.ctx)).unwrap();
    std::fs::write(signed_sends_path(&node.ctx, &uuid), b"{ not json").unwrap();
    assert!(block_on(saved_taker_funding(&node.ctx, &uuid)).is_err());
    assert!(block_on(saved_maker_payment(&node.ctx, &uuid)).is_err());
    let refused = save(&taker_funding_save(&node.ctx, uuid).unwrap(), &[1; 10]);
    assert!(refused.is_err(), "a save over a file that does not parse is a success");

    let without_preimage = Uuid::new_v4();
    let file = json!({ "maker_payment": { "tx_hex": "0102" } });
    std::fs::write(signed_sends_path(&node.ctx, &without_preimage), file.to_string()).unwrap();
    assert!(block_on(saved_maker_payment(&node.ctx, &without_preimage)).is_err());
}

// T2 ---------------------------------------------------------------------------

/// T2, both roles, the stop after the save and before the broadcast: the next run finds the saved bytes, broadcasts
/// them once as they are, signs nothing, and its next event holds the same transaction (and, for the maker, the
/// saved preimage).
#[test]
fn t52_2_reentry_after_the_save_before_the_broadcast_sends_the_saved_bytes() {
    for role in ROLES {
        let node = node();
        let uuid = Uuid::new_v4();
        let coin = ClosureCoin::default();
        coin.ends_after_the_save.store(true, Ordering::SeqCst);
        let _ended = run_state(&node.ctx, uuid, role, &coin);
        assert!(coin.broadcasts().is_empty(), "{role:?}: the first run broadcast");
        let (saved, _) = role_saved(&node.ctx, &uuid, role).expect("nothing was saved");

        coin.ends_after_the_save.store(false, Ordering::SeqCst);
        let (end, preimage_of_event) = run_state(&node.ctx, uuid, role, &coin);

        assert_eq!(sent(end), TestTx(saved.clone()), "{role:?}: another transaction");
        assert_eq!(coin.signatures(), 1, "{role:?}: a second transaction was signed");
        assert_eq!(coin.broadcasts(), vec![saved], "{role:?}: not the saved bytes, once");
        if let Role::Maker = role {
            let preimage_of_event = preimage_of_event.expect("the maker event has no preimage");
            assert_eq!(preimage_of_event.preimage, preimage(0x41).preimage);
        }
    }
}

/// T2, both roles, the stop after the broadcast and before the event: the next run finds the saved bytes, the nodes
/// hold them, so they count as sent without a broadcast, nothing is signed, and the next event holds the same
/// transaction (and, for the maker, the saved preimage).
#[test]
fn t52_2_reentry_after_the_broadcast_before_the_event_counts_it_as_sent() {
    for role in ROLES {
        let node = node();
        let uuid = Uuid::new_v4();
        let coin = ClosureCoin::default();
        let first = sent(run_state(&node.ctx, uuid, role, &coin).0);
        // The run ends here: the event of the next state is not stored.

        let (end, preimage_of_event) = run_state(&node.ctx, uuid, role, &coin);

        assert_eq!(sent(end), first, "{role:?}: another transaction");
        assert_eq!(coin.signatures(), 1, "{role:?}: a second transaction was signed");
        assert_eq!(coin.broadcasts(), vec![first.0], "{role:?}: broadcast again");
        if let Role::Maker = role {
            let preimage_of_event = preimage_of_event.expect("the maker event has no preimage");
            assert_eq!(preimage_of_event.signature, preimage(0x41).signature);
        }
    }
}

// Outcomes ------------------------------------------------------------------------

/// A broadcast of the saved bytes that fails, or a coin that cannot make it: the swap aborts with nothing signed;
/// the text names the hash of the saved transaction and carries none of its bytes. The states put it in the
/// reasons of today's failed sends.
#[test]
fn t52_2_a_failed_rebroadcast_aborts_with_the_existing_reason_and_a_placeholder() {
    let bytes = vec![0x5a; 16];
    let quoting = |bytes: Vec<u8>| async move {
        let text = format!("the node refused {}", hex::encode(&bytes));
        Some(Err::<TestTx, _>(TransactionErr::Plain(text)))
    };
    let (text, failure) = failed(block_on(send_saved_again(bytes.clone(), quoting, test_hash)));
    assert_eq!(failure, WalletSendFailure::SavedFirst);
    assert!(
        text.contains("tx-90") && text.contains("<signed payment transaction>"),
        "{text}"
    );
    assert!(!text.contains(&hex::encode(&bytes)), "the text carries the bytes");

    let none = |_: Vec<u8>| async { None::<Result<TestTx, TransactionErr>> };
    let (text, failure) = failed(block_on(send_saved_again(bytes, none, test_hash)));
    assert_eq!(failure, WalletSendFailure::SavedFirst);
    assert!(
        text.contains("tx-90") && text.contains("no other one was signed"),
        "{text}"
    );

    // The first send failed after its save: the text names the saved transaction, not its bytes.
    let node = node();
    let uuid = Uuid::new_v4();
    let coin = ClosureCoin::default();
    coin.ends_after_the_save.store(true, Ordering::SeqCst);
    let (end, _) = run_state(&node.ctx, uuid, Role::Taker, &coin);
    let (text, failure) = failed(end);
    assert_eq!(failure, WalletSendFailure::SavedFirst);
    assert!(text.contains("tx-112 was saved before its broadcast"), "{text}");

    // A coin without a saved-first send sends as before, and its failure keeps the rule of its marker.
    let plain = || async { Err::<TestTx, _>(TransactionErr::Plain("connection refused".to_owned())) };
    let no_saved_first = |_: SaveSignedFee| async { None };
    let save = taker_funding_save(&node.ctx, Uuid::new_v4());
    let (text, failure) = failed(block_on(first_send(save, no_saved_first, plain, test_hash)));
    assert_eq!(failure, WalletSendFailure::WithoutMarker);
    assert!(text.contains("connection refused"), "{text}");

    // The reasons of the two states are the ones of today's failed sends.
    let taker_reason = "AbortReason::FailedToSendPayment(format!(\"Failed to send taker funding: {text}\"))";
    let maker_reason = "AbortReason::FailedToSendTx(format!(\"Maker payment send failed: {text}\"))";
    assert!(include_str!("taker_swap_v2.rs").contains(taker_reason));
    assert!(include_str!("maker_swap_v2.rs").contains(maker_reason));
}

/// A file that cannot be read ends the run without an event, with or without a stop: the abort that carries it is
/// never stored, and the state did not send.
#[test]
fn t52_2_an_unreadable_store_ends_the_run_without_an_event() {
    let node = node();
    let uuid = Uuid::new_v4();
    std::fs::create_dir_all(signed_sends_dir(&node.ctx)).unwrap();
    std::fs::write(signed_sends_path(&node.ctx, &uuid), b"[").unwrap();
    assert!(block_on(saved_taker_funding(&node.ctx, &uuid)).is_err());

    let taker = TakerSwapEvent::Aborted {
        reason: AbortReason::InternalError("x".to_owned()),
    };
    let maker = MakerSwapEvent::Aborted {
        reason: AbortReason::InternalError("x".to_owned()),
    };
    for class in [taker.stop_class(), maker.stop_class()] {
        for stopping in [false, true] {
            match answer_for_transition(class, Some(WalletSendFailure::SavedSendsNotRead), stopping) {
                TransitionAnswer::EndWithoutStoring(e) => assert!(
                    matches!(e.into_inner(), SwapStateMachineError::Storage(text) if text == SAVED_SENDS_NOT_READ),
                    "the end does not say that the saved sends were not read"
                ),
                _ => panic!("the abort after an unread file is stored"),
            }
        }
    }
}

// Wiring ---------------------------------------------------------------------------

/// The text of the `on_changed` of the state whose impl header is `header`, up to the next impl.
fn state_body<'a>(source: &'a str, header: &str) -> &'a str {
    let at = source.find(header).expect("the state is missing");
    let body = &source[at + header.len()..];
    let end = body.find("\nimpl").unwrap_or(body.len());
    &body[..end]
}

/// Each state reads its saved bytes first, before every other step; it sends again with the saved bytes, and through
/// the step of the module otherwise, where the plain send is the fallback only.
#[test]
fn t52_2_the_two_states_read_their_saved_bytes_first() {
    let cases = [
        (
            include_str!("taker_swap_v2.rs"),
            " State for Negotiated<M, T> {",
            "saved_taker_funding(",
            &["try_derive_htlc_pubkey_v2_bytes(", "net_config_for(", "first_send("][..],
            "broadcast_saved_taker_funding(",
            "send_taker_funding_saved_first(",
            "|| taker_coin.send_taker_funding(",
        ),
        (
            include_str!("maker_swap_v2.rs"),
            " State for TakerFundingReceived<M, T> {",
            "saved_maker_payment(",
            &[
                "parse_tx(&self.taker_funding",
                "validate_taker_funding(",
                "wait_for_confirmations(",
                "gen_taker_funding_spend_preimage(",
                "first_send(",
            ][..],
            "broadcast_saved_maker_payment_v2(",
            "send_maker_payment_v2_saved_first(",
            "|| maker_coin.send_maker_payment_v2(",
        ),
    ];
    for (source, header, read, steps, again, saved_first, plain) in cases {
        let body = state_body(source, header);
        let read_at = body.find(read).expect("the state does not read its saved bytes");
        for step in steps {
            let at = body.find(step).unwrap_or_else(|| panic!("{step} is missing"));
            assert!(read_at < at, "{step} runs before the read of the saved bytes");
        }
        assert!(body.contains(again), "the state does not send its saved bytes again");
        assert!(body.contains(saved_first), "the state does not save first");
        assert_eq!(
            body.matches(plain).count(),
            1,
            "the plain send is not the fallback alone"
        );
        assert!(
            body.contains("SavedSendsNotRead"),
            "an unread file is not handed to the machine"
        );
    }
}

/// Decision B of the plan, CRD ch.52 R28 and T21: the funding-info message is repeated in `TakerFundingSent`, for
/// its whole wait for the maker payment, also after a resume at that state; `Negotiated` no longer starts it.
#[test]
fn t52_21_the_funding_info_repeat_runs_in_taker_funding_sent() {
    let source = include_str!("taker_swap_v2.rs");
    let negotiated = state_body(source, " State for Negotiated<M, T> {");
    assert!(
        !negotiated.contains("broadcast_swap_v2_msg_every(")
            && !negotiated.contains("broadcast_swap_v2_msg_two_phase("),
        "Negotiated still starts the repeat"
    );
    let sent = state_body(source, " State for TakerFundingSent<M, T> {");
    let repeat_at = sent
        .find("let _funding_info_repeat = super::broadcast_swap_v2_msg_two_phase(")
        .expect("TakerFundingSent does not start the repeat with a handle kept for the state");
    let message_at = sent
        .find("TakerFundingInfo(TakerFundingInfo {")
        .expect("the message is missing");
    assert!(
        sent[message_at..].contains("tx_bytes: self.taker_funding.tx_hex.0.clone()"),
        "the message does not carry the funding of the event"
    );
    let wait_at = sent
        .find("recv_swap_v2_msg(")
        .expect("the wait for the maker payment is missing");
    assert!(
        message_at < repeat_at && repeat_at < wait_at,
        "the repeat starts after the wait"
    );
}

/// The taker repeats its funding information and its payment-spend preimage on the two-phase schedule (30 s for the
/// first 180 s, then 600 s); the maker's payment-information repeat keeps the flat 600 s interval.
#[test]
fn the_two_taker_repeats_use_the_two_phase_schedule_and_the_maker_keeps_600_s() {
    let taker = include_str!("taker_swap_v2.rs");
    let cases = [
        (" State for TakerFundingSent<M, T> {", "funding_info_msg,"),
        (" State for TakerPaymentSent<M, T> {", "preimage_msg,"),
    ];
    for (header, message) in cases {
        let body = state_body(taker, header);
        let at = body
            .find("super::broadcast_swap_v2_msg_two_phase(")
            .expect("a taker repeat is not on the two-phase schedule");
        let call = &body[at..];
        let call = &call[..call.find(");").expect("the repeat call does not end")];
        assert!(
            call.contains(message),
            "the two-phase repeat does not carry its message"
        );
        assert!(
            !body.contains("broadcast_swap_v2_msg_every("),
            "a taker state still repeats on a flat interval"
        );
    }
    assert!(
        !taker.contains("TX_INFO_SEND_INTERVAL"),
        "a taker repeat is back on the flat 600 s interval"
    );

    let maker = include_str!("maker_swap_v2.rs");
    assert!(
        !maker.contains("broadcast_swap_v2_msg_two_phase("),
        "a maker repeat is on the two-phase schedule"
    );
    assert_eq!(
        maker.matches("super::TX_INFO_SEND_INTERVAL").count(),
        1,
        "the maker no longer has its one 600 s repeat"
    );
    let payment_sent = state_body(maker, " State\n    for MakerPaymentSentFundingSpendGenerated<M, T>\n{");
    let at = payment_sent
        .find("super::broadcast_swap_v2_msg_every(")
        .expect("the maker payment-information repeat is missing");
    let call = &payment_sent[at..];
    let call = &call[..call.find(");").expect("the repeat call does not end")];
    assert!(
        call.contains("payment_info_msg,") && call.contains("super::TX_INFO_SEND_INTERVAL"),
        "the maker payment-information repeat is not on the flat 600 s interval"
    );
}
