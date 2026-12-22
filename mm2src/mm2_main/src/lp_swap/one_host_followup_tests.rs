//! A refund sent on one host's answer (CRD ch.51 §51.6G, status note of 2026-12-19, T83): the entry of a manual
//! recovery, and the follow-up that confirms such refunds, sends their recorded bytes again and warns once.
//!
//! The swaps are taker swaps of the parent module, finished after their refund failed; the stub coin stands for the
//! coin of the refund, and the clock is the scripted one.

use super::*;
use crate::mm2::lp_swap::one_host_followup::{followup_candidate, read_of_two_hosts, FollowUp, FollowUpPace};
use crate::mm2::lp_swap::recovery_record::{logged_lines_naming, record_run_refund_on_one_host, recorded_attempt,
                                           recovered_later_of, unconfirmed_one_host_refunds, RecoveryBroadcast};
use crate::mm2::lp_swap::{RecoveredSwap, RecoveredSwapAction, RecoveryStage, RecoveryStages};
use coins::broadcast_watch::{hand_over_built, hand_over_outcome, BroadcastOutcome, RecordedRebroadcast};
use coins::{CoinsContext, KeptTransactionState};
use futures::FutureExt;
use std::sync::atomic::{AtomicUsize, Ordering};

const DAY: u64 = 24 * HOUR;

/// The pace of the follow-up in these tests: the scripted clock and a window of `window_secs`.
fn pace_with_window(window_secs: u64) -> FollowUpPace {
    FollowUpPace {
        round_secs: 15 * MINUTE,
        stop_poll_secs: 5.,
        window_secs,
        now_secs: clock,
        sleep: |_| futures::future::ready(()).boxed(),
    }
}

fn pace() -> FollowUpPace { pace_with_window(30 * DAY) }

fn add_the_coin(node: &Node) {
    let coins_ctx = CoinsContext::from_ctx(&node.ctx).unwrap();
    block_on(coins_ctx.add_coin(MmCoinEnum::Test(TestCoin::default()))).unwrap();
}

/// A node whose taker swap ended after its refund failed, with a taker payment whose lock time is `age` seconds before
/// the clock. The stub coin is not enabled yet.
fn finished_without_the_coin(age: u64) -> Node { finished_without_the_coin_at_count(age, None) }

/// [`finished_without_the_coin`], with the swap's own confirmation count of both coins set to `count` when given.
fn finished_without_the_coin_at_count(age: u64, count: Option<u64>) -> Node {
    start_clock();
    let node = Node::new(clock())
        .after(TakerSwapEvent::TakerPaymentRefundFailed(
            ERRL!("the refund was sent on one host's answer").into(),
        ))
        .after(TakerSwapEvent::Finished);
    let mut saved = node.record();
    if let TakerSwapEvent::Started(data) = &mut saved.events[0].event {
        data.taker_payment_lock = clock() - age;
        // The stub coin stands for the coin of the taker payment.
        data.taker_coin = "ticker".to_owned();
        if let Some(count) = count {
            data.taker_payment_confirmations = count;
            data.maker_payment_confirmations = count;
        }
    }
    block_on(SavedSwap::Taker(saved).save_to_db(&node.ctx)).unwrap();
    node
}

/// [`finished_without_the_coin`] with the coin enabled.
fn finished(age: u64) -> Node {
    let node = finished_without_the_coin(age);
    add_the_coin(&node);
    node
}

/// The record of `node` gets the refund [`MY_REFUND`] that the run sent on one host's answer.
fn sent_on_one_host(node: &Node) {
    block_on(record_run_refund_on_one_host(
        &node.ctx,
        &node.uuid,
        "ticker",
        &tx(MY_REFUND),
    ));
}

/// The search of the own payment answers `answer`; the answer is the number of searches so far.
fn own_payment_counted(answer: OwnAnswer) -> Rc<std::cell::Cell<usize>> { own_payment_in_order(vec![answer]) }

fn refunded_by_my_refund() -> Result<Option<FoundSwapTxSpend>, String> {
    Ok(Some(FoundSwapTxSpend::Refunded(tx(MY_REFUND))))
}

fn not_spent() -> Result<Option<FoundSwapTxSpend>, String> { Ok(None) }

/// Counts the broadcasts of recorded bytes; each is accepted when the bytes are those of [`MY_REFUND`].
fn rebroadcasts_counted(covered: bool) -> &'static AtomicUsize {
    let rebroadcasts: &'static AtomicUsize = Box::leak(Box::default());
    TestCoin::legacy_htlc_spend_is_covered.mock_safe(move |_| MockResult::Return(covered));
    TestCoin::rebroadcast_recorded_spend.mock_safe(move |_, bytes| {
        rebroadcasts.fetch_add(1, Ordering::SeqCst);
        let answer = match bytes == tx(MY_REFUND).tx_hex() {
            true => RecordedRebroadcast::Accepted,
            false => RecordedRebroadcast::Unknown("other bytes than the recorded ones".to_owned()),
        };
        MockResult::Return(Box::pin(futures::future::ready(answer)))
    });
    rebroadcasts
}

/// The read of a kept transaction answers `state`; the answer is the number of reads so far.
fn kept_read_answers(state: KeptTransactionState) -> &'static AtomicUsize {
    let reads: &'static AtomicUsize = Box::leak(Box::default());
    TestCoin::read_kept_transaction.mock_safe(move |_, _| {
        reads.fetch_add(1, Ordering::SeqCst);
        let read: Box<dyn futures01::Future<Item = KeptTransactionState, Error = String> + Send> =
            Box::new(futures01::future::ok(state));
        MockResult::Return(Some(read))
    });
    reads
}

/// Every send of a refund is counted; the follow-up never makes one.
fn refunds_built() -> Rc<std::cell::Cell<usize>> {
    TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
        MockResult::Return(Box::new(futures01::future::err(TransactionErr::Plain(
            "the follow-up built a refund".to_owned(),
        ))))
    });
    refunds_of_the_taker_payment()
}

fn the_refund_entry(node: &Node) -> RecoveryEntry {
    let entries = node.entries();
    let [entry] = entries.as_slice() else {
        panic!("the record does not hold exactly one entry");
    };
    entry.clone()
}

fn warnings_with(node: &Node, words: &str) -> usize {
    logged_lines_naming(&node.uuid)
        .into_iter()
        .filter(|line| line.contains(words))
        .count()
}

#[test]
fn t83_the_followup_confirms_a_refund_only_once_it_is_confirmed() {
    let node = finished(HOUR);
    sent_on_one_host(&node);
    utxo_coin();
    script(Chain {
        reads: vec![pending(), Ok(())].into(),
        ..Chain::default()
    });
    own_payment_counted(refunded_by_my_refund);
    let built = refunds_built();
    // The entry joins the follow-up without a restart.
    let mut follow_up = FollowUp::new(pace(), Vec::new());

    block_on(follow_up.round(&node.ctx));
    let entry = the_refund_entry(&node);
    assert!(entry.sent_on_one_host);
    assert_eq!(
        entry.confirmed_at, None,
        "a refund without its confirmation is confirmed"
    );
    assert_eq!(recovered_later_of(&node.entries(), false), None);

    block_on(follow_up.round(&node.ctx));
    let entry = the_refund_entry(&node);
    assert!(entry.confirmed_at.is_some());
    assert_eq!(entry.broadcast, RecoveryBroadcast::Found);
    let shown = recovered_later_of(&node.entries(), false).expect("the confirmed refund is shown");
    assert_eq!(shown.action, RecoveredSwapAction::RefundedMyPayment);
    assert!(shown.tx_hash == tx(MY_REFUND).tx_hash(), "not the hash of the refund");

    block_on(follow_up.round(&node.ctx));
    assert!(!follow_up.follows(&node.uuid), "a confirmed refund is still followed");
    assert_eq!(built.get(), 0);
}

/// A refund sent on one host's answer is confirmed by the rule of a found refund, not by the swap's own confirmation
/// count: on a UTXO-based coin at one confirmation, on any other coin on the agreed read of the chain state without a
/// confirmation read. The swap asks for three confirmations of both coins, and the refund has one.
#[test]
fn t83_the_followup_confirms_a_refund_at_one_confirmation_whatever_the_swaps_count() {
    for utxo in [true, false] {
        let node = finished_without_the_coin_at_count(HOUR, Some(3));
        add_the_coin(&node);
        sent_on_one_host(&node);
        TestCoin::claim_is_utxo_transaction.mock_safe(move |_| MockResult::Return(utxo));
        let asked = Rc::new(std::cell::RefCell::new(Vec::new()));
        let noted = asked.clone();
        TestCoin::wait_for_confirmations.mock_safe(move |_, _, confirmations, _, _, _| {
            noted.borrow_mut().push(confirmations);
            let answer = if confirmations <= 1 { Ok(()) } else { pending() };
            MockResult::Return(Box::new(futures01::future::result(answer)))
        });
        own_payment_counted(refunded_by_my_refund);
        let mut follow_up = FollowUp::new(pace(), Vec::new());

        block_on(follow_up.round(&node.ctx));

        assert!(
            the_refund_entry(&node).confirmed_at.is_some(),
            "the refund waits for the swap's own count"
        );
        let expected: Vec<u64> = if utxo { vec![1] } else { Vec::new() };
        assert_eq!(*asked.borrow(), expected, "utxo {utxo}");
    }
}

/// CRD ch.51 §51.6G, status note of 2026-12-19, item 9: an agreed read of the swap contract that shows the own payment
/// refunded without the refund's transaction confirms the entry, since only the payment's sender can refund it. The
/// entry gets `confirmed_at` and `recovered_later` shows it; nothing is read for a confirmation, sent again or built,
/// and no warning is logged.
#[test]
fn t83_the_followup_confirms_a_refund_the_contract_shows_without_its_transaction() {
    let node = finished(HOUR);
    sent_on_one_host(&node);
    own_payment_counted(|| Ok(Some(FoundSwapTxSpend::RefundedWithoutTx)));
    let confirmation_reads: &'static AtomicUsize = Box::leak(Box::default());
    TestCoin::wait_for_confirmations.mock_safe(move |_, _, _, _, _, _| {
        confirmation_reads.fetch_add(1, Ordering::SeqCst);
        MockResult::Return(Box::new(futures01::future::result(pending())))
    });
    let rebroadcasts = rebroadcasts_counted(true);
    let built = refunds_built();
    let mut follow_up = FollowUp::new(pace(), Vec::new());

    block_on(follow_up.round(&node.ctx));

    let entry = the_refund_entry(&node);
    assert!(
        entry.confirmed_at.is_some(),
        "the refund shown by the contract is not confirmed"
    );
    let shown = recovered_later_of(&node.entries(), false).expect("the confirmed refund is shown");
    assert_eq!(shown.action, RecoveredSwapAction::RefundedMyPayment);
    assert!(shown.tx_hash == tx(MY_REFUND).tx_hash(), "not the hash of the refund");
    assert_eq!(confirmation_reads.load(Ordering::SeqCst), 0);
    assert_eq!(rebroadcasts.load(Ordering::SeqCst), 0);
    assert_eq!(built.get(), 0);
    assert_eq!(warnings_with(&node, "recover_funds_of_swap"), 0);
    assert_eq!(warnings_with(&node, "check it by hand"), 0);
    block_on(follow_up.round(&node.ctx));
    assert!(!follow_up.follows(&node.uuid), "a confirmed refund is still followed");
}

#[test]
fn t83_a_search_without_an_answer_confirms_nothing() {
    let node = finished(HOUR);
    sent_on_one_host(&node);
    own_payment_counted(|| Err(undetermined("the nodes differ", &["node.example:443"])));
    let rebroadcasts = rebroadcasts_counted(true);
    let mut follow_up = FollowUp::new(pace(), Vec::new());

    block_on(follow_up.round(&node.ctx));

    assert_eq!(the_refund_entry(&node).confirmed_at, None);
    assert_eq!(rebroadcasts.load(Ordering::SeqCst), 0);
    assert!(follow_up.follows(&node.uuid));
}

fn no_answer() -> Result<Option<FoundSwapTxSpend>, String> {
    Err(undetermined("the nodes differ", &["node.example:443"]))
}

/// A refund whose look at the own payment ends in an error in four rounds in a row gets one warning, and is still
/// looked at; a round with an answer starts the count again.
#[test]
fn t83_a_refund_that_cannot_be_checked_gets_one_warning_after_four_rounds_in_a_row() {
    let node = finished(HOUR);
    sent_on_one_host(&node);
    let looks = own_payment_counted(no_answer);
    let mut follow_up = FollowUp::new(pace(), Vec::new());

    for _ in 0..3 {
        block_on(follow_up.round(&node.ctx));
    }
    assert_eq!(warnings_with(&node, "cannot be checked"), 0);
    block_on(follow_up.round(&node.ctx));
    assert_eq!(warnings_with(&node, "cannot be checked"), 1);
    let line = logged_lines_naming(&node.uuid)
        .into_iter()
        .find(|line| line.contains("cannot be checked"))
        .unwrap();
    assert!(line.contains("the refund on ticker of swap"), "{line}");
    assert!(line.contains(&hash_of(&tx(MY_REFUND))), "{line}");
    assert!(line.contains("check it by hand"), "{line}");
    for _ in 0..4 {
        block_on(follow_up.round(&node.ctx));
    }
    assert_eq!(warnings_with(&node, "cannot be checked"), 1);
    assert_eq!(looks.get(), 8);
    assert!(follow_up.follows(&node.uuid));
    assert_eq!(the_refund_entry(&node).confirmed_at, None);

    let node = finished(HOUR);
    sent_on_one_host(&node);
    rebroadcasts_counted(false);
    own_payment_in_order(vec![no_answer, no_answer, no_answer, not_spent, no_answer]);
    let mut follow_up = FollowUp::new(pace(), Vec::new());
    for _ in 0..7 {
        block_on(follow_up.round(&node.ctx));
    }
    assert_eq!(warnings_with(&node, "cannot be checked"), 0);
    assert!(follow_up.follows(&node.uuid));
}

#[test]
fn t83_the_followup_sends_the_recorded_bytes_again_when_no_host_knows_them() {
    let node = finished(HOUR);
    sent_on_one_host(&node);
    own_payment_counted(not_spent);
    let rebroadcasts = rebroadcasts_counted(true);
    let built = refunds_built();
    let mut follow_up = FollowUp::new(pace(), Vec::new());

    block_on(follow_up.round(&node.ctx));
    block_on(follow_up.round(&node.ctx));

    assert_eq!(rebroadcasts.load(Ordering::SeqCst), 2, "one broadcast in each round");
    assert_eq!(the_refund_entry(&node).confirmed_at, None);
    assert_eq!(built.get(), 0);
    assert!(follow_up.follows(&node.uuid));

    // A coin whose node holds the refund, and a coin whose recorded bytes cannot be broadcast again, send nothing.
    let held = kept_read_answers(KeptTransactionState::Held);
    block_on(follow_up.round(&node.ctx));
    assert_eq!(held.load(Ordering::SeqCst), 1);
    assert_eq!(rebroadcasts.load(Ordering::SeqCst), 2);
    TestCoin::read_kept_transaction.mock_safe(|_, _| MockResult::Return(None));
    let not_covered = rebroadcasts_counted(false);
    let entries = node.entries();
    block_on(follow_up.round(&node.ctx));
    assert_eq!(not_covered.load(Ordering::SeqCst), 0);
    assert_eq!(built.get(), 0);
    assert!(node.entries() == entries, "the follow-up changed the record");
}

#[test]
fn t83_the_followup_leaves_a_mined_and_failed_refund_alone_after_one_warning() {
    let node = finished(HOUR);
    sent_on_one_host(&node);
    own_payment_counted(not_spent);
    let reads = kept_read_answers(KeptTransactionState::MinedFailed);
    let rebroadcasts = rebroadcasts_counted(true);
    let built = refunds_built();
    let mut follow_up = FollowUp::new(pace(), Vec::new());

    for _ in 0..3 {
        block_on(follow_up.round(&node.ctx));
    }

    assert_eq!(warnings_with(&node, "was mined and failed"), 1);
    assert_eq!(
        reads.load(Ordering::SeqCst),
        1,
        "the refund is read again after its warning"
    );
    assert_eq!(rebroadcasts.load(Ordering::SeqCst), 0);
    assert_eq!(the_refund_entry(&node).confirmed_at, None);
    assert!(!follow_up.follows(&node.uuid));
    assert_eq!(built.get(), 0);
}

#[test]
fn t83_the_followup_warns_once_on_a_payment_spent_by_another_transaction() {
    let node = finished(HOUR);
    sent_on_one_host(&node);
    own_payment_counted(|| Ok(Some(FoundSwapTxSpend::Spent(tx(SPENT_BY)))));
    let rebroadcasts = rebroadcasts_counted(true);
    let mut follow_up = FollowUp::new(pace(), Vec::new());

    for _ in 0..3 {
        block_on(follow_up.round(&node.ctx));
    }

    assert_eq!(warnings_with(&node, "not by the refund"), 1);
    let line = logged_lines_naming(&node.uuid)
        .into_iter()
        .find(|line| line.contains("not by the refund"))
        .unwrap();
    assert!(line.contains("recover_funds_of_swap"), "{line}");
    assert!(line.contains(&hash_of(&tx(MY_REFUND))), "{line}");
    assert_eq!(the_refund_entry(&node).confirmed_at, None);
    assert_eq!(rebroadcasts.load(Ordering::SeqCst), 0);
}

#[test]
fn t83_the_followup_skips_an_entry_past_its_window_and_waits_for_its_coin() {
    let node = finished(2 * DAY);
    sent_on_one_host(&node);
    let looks = own_payment_counted(not_spent);
    let mut follow_up = FollowUp::new(pace_with_window(DAY), Vec::new());
    block_on(follow_up.round(&node.ctx));
    assert_eq!(looks.get(), 0);
    assert!(!follow_up.follows(&node.uuid));

    let node = finished_without_the_coin(HOUR);
    sent_on_one_host(&node);
    let looks = own_payment_counted(not_spent);
    let mut follow_up = FollowUp::new(pace(), Vec::new());
    block_on(follow_up.round(&node.ctx));
    assert_eq!(looks.get(), 0);
    assert!(
        follow_up.follows(&node.uuid),
        "a swap whose coin is not enabled is dropped"
    );
    add_the_coin(&node);
    block_on(follow_up.round(&node.ctx));
    assert_eq!(looks.get(), 1);
}

#[test]
fn t83_the_followup_finds_its_entries_again_after_a_restart() {
    let mut node = finished(HOUR);
    sent_on_one_host(&node);
    own_payment_counted(refunded_by_my_refund);
    node.ctx = context(&node.dir);
    add_the_coin(&node);

    let swaps = block_on(SavedSwap::load_all_my_swaps_from_db(&node.ctx)).unwrap();
    let found: Vec<Uuid> = swaps
        .iter()
        .filter_map(|swap| followup_candidate(swap, clock(), 30 * DAY))
        .collect();
    assert_eq!(found, vec![node.uuid]);
    let past: Vec<Uuid> = swaps
        .iter()
        .filter_map(|swap| followup_candidate(swap, clock() + 31 * DAY, 30 * DAY))
        .collect();
    assert!(past.is_empty());

    let mut follow_up = FollowUp::new(pace(), found);
    block_on(follow_up.round(&node.ctx));
    assert!(the_refund_entry(&node).confirmed_at.is_some());
}

#[test]
fn t83_a_swap_that_is_not_finished_or_succeeded_is_no_candidate() {
    start_clock();
    let node = Node::new(clock());
    let swap = SavedSwap::Taker(node.record());
    assert_eq!(followup_candidate(&swap, clock(), 30 * DAY), None);
}

/// The attempt of `recover_funds_of_swap` on `node` whose one read is made from two hosts that say `answers`, and
/// which answers the refund [`MY_REFUND`] when the read lets it go on.
fn manual_refund(node: &Node, stages: RecoveryStages, answers: [Option<bool>; 2]) -> Result<RecoveredSwap, String> {
    block_on(recorded_attempt(&node.ctx, node.uuid, stages, |_| async move {
        read_of_two_hosts(answers).await?;
        Ok(RecoveredSwap {
            action: RecoveredSwapAction::RefundedMyPayment,
            coin: "ticker".to_owned(),
            transaction: tx(MY_REFUND),
        })
    }))
}

#[test]
fn t83_a_manual_refund_on_one_hosts_answer_carries_the_member_and_one_warning() {
    let node = finished(HOUR);
    let answer = manual_refund(&node, RecoveryStages::for_legacy(Vec::new()), [Some(true), None]);

    let recovered = answer.expect("the refund is answered as before");
    assert_eq!(recovered.action, RecoveredSwapAction::RefundedMyPayment);
    let entry = the_refund_entry(&node);
    assert!(entry.sent_on_one_host);
    assert_eq!(entry.broadcast, RecoveryBroadcast::Accepted);
    assert_eq!(entry.confirmed_at, None);
    assert_eq!(recovered_later_of(&node.entries(), false), None);
    assert_eq!(warnings_with(&node, "took the answer of one host"), 1);

    // The follow-up learns of the refund without a restart.
    own_payment_counted(refunded_by_my_refund);
    let mut follow_up = FollowUp::new(pace(), Vec::new());
    block_on(follow_up.round(&node.ctx));
    assert!(the_refund_entry(&node).confirmed_at.is_some());
}

/// The refund stage of a manual attempt on one host's answer that hands over the refund [`MY_REFUND`], as the send
/// path of the coin does before its broadcast.
async fn refund_handed_over(stages: &RecoveryStages) -> Result<(), String> {
    read_of_two_hosts([Some(true), None]).await?;
    let coin = MmCoinEnum::Test(TestCoin::default());
    stages.enter(RecoveryStage::RefundMyPayment, &coin, None, None);
    hand_over_built(|| tx(MY_REFUND)).await;
    Ok(())
}

fn assert_holds_my_refund(entry: &RecoveryEntry) {
    assert_eq!(entry.action, Some(RecoveredSwapAction::RefundedMyPayment));
    assert!(entry.sent_on_one_host);
    assert_eq!(entry.confirmed_at, None);
    assert!(
        entry.tx_hash == Some(tx(MY_REFUND).tx_hash()),
        "not the hash of the refund"
    );
    assert!(
        entry.tx_hex.as_ref().map(|hex| &hex.0) == Some(&tx(MY_REFUND).tx_hex()),
        "not the bytes of the refund"
    );
    assert_eq!(unconfirmed_one_host_refunds(std::slice::from_ref(entry)).len(), 1);
}

/// A manual refund on one host's answer whose receipt is never agreed: the bound of the call ends it while the send
/// waits, so its error keeps no transaction. The entry has the transaction that was handed over, and the follow-up
/// confirms it on an agreed answer.
#[test]
fn t83_a_manual_refund_ended_by_the_bound_keeps_its_transaction_and_is_confirmed_later() {
    let node = finished(HOUR);
    let stages = RecoveryStages::for_legacy(Vec::new());
    let answer = block_on(recorded_attempt(&node.ctx, node.uuid, stages, |stages| async move {
        refund_handed_over(&stages).await?;
        hand_over_outcome(|| BroadcastOutcome::Accepted);
        Err::<RecoveredSwap, String>("the call did not finish within its bound".to_owned())
    }));

    assert!(answer.is_err());
    let entry = the_refund_entry(&node);
    assert_eq!(entry.broadcast, RecoveryBroadcast::Unknown);
    assert_holds_my_refund(&entry);
    assert_eq!(recovered_later_of(&node.entries(), false), None);

    own_payment_counted(refunded_by_my_refund);
    let mut follow_up = FollowUp::new(pace(), Vec::new());
    block_on(follow_up.round(&node.ctx));
    let entry = the_refund_entry(&node);
    assert!(entry.confirmed_at.is_some(), "the refund is not confirmed");
    assert_eq!(entry.broadcast, RecoveryBroadcast::Found);
    assert!(recovered_later_of(&node.entries(), false).is_some());
}

/// A node that stops between the hand-over of a manual refund and its broadcast leaves the entry `sending`. After the
/// start the follow-up looks at it. While the own payment is not spent and the coin does not send recorded bytes again,
/// nothing is sent or built, the record stays as it is and no warning is logged.
#[test]
fn t83_a_refund_left_before_its_broadcast_changes_nothing_after_a_restart() {
    let node = finished(HOUR);
    let (handed_over, stopped) = futures::channel::oneshot::channel::<()>();
    let stages = RecoveryStages::for_legacy(Vec::new());
    let attempt = recorded_attempt(&node.ctx, node.uuid, stages, |stages| async move {
        refund_handed_over(&stages).await?;
        handed_over.send(()).ok();
        futures::future::pending::<Result<RecoveredSwap, String>>().await
    });
    // The attempt is dropped where it stands, as the stop of the node leaves it.
    block_on(futures::future::select(Box::pin(attempt), stopped));

    let entry = the_refund_entry(&node);
    assert_eq!(entry.broadcast, RecoveryBroadcast::Sending);
    assert_holds_my_refund(&entry);

    let looks = own_payment_counted(not_spent);
    let rebroadcasts = rebroadcasts_counted(false);
    let built = refunds_built();
    let entries = node.entries();
    let logged = logged_lines_naming(&node.uuid).len();
    let mut follow_up = FollowUp::new(pace(), vec![node.uuid]);
    block_on(follow_up.round(&node.ctx));
    block_on(follow_up.round(&node.ctx));

    assert_eq!(looks.get(), 2);
    assert_eq!(rebroadcasts.load(Ordering::SeqCst), 0);
    assert_eq!(built.get(), 0);
    assert!(node.entries() == entries, "the follow-up changed the record");
    assert_eq!(logged_lines_naming(&node.uuid).len(), logged);
}

/// Two refunds of one payment sent on one host's answer, of which the chain has the newer one: the follow-up confirms
/// that one only. The other keeps its entry without a confirmation, gets one warning and is left alone.
#[test]
fn t83_the_followup_confirms_only_the_refund_that_was_mined() {
    const NOT_MINED: u32 = 73;
    let node = finished(HOUR);
    let not_mined = tx(NOT_MINED);
    block_on(record_run_refund_on_one_host(
        &node.ctx, &node.uuid, "ticker", &not_mined,
    ));
    sent_on_one_host(&node);
    own_payment_counted(refunded_by_my_refund);
    let mut follow_up = FollowUp::new(pace(), Vec::new());

    for _ in 0..3 {
        block_on(follow_up.round(&node.ctx));
    }

    let confirmed: Vec<(bool, bool)> = node
        .entries()
        .iter()
        .map(|entry| {
            let mined = entry.tx_hash == Some(tx(MY_REFUND).tx_hash());
            (mined, entry.confirmed_at.is_some())
        })
        .collect();
    assert_eq!(confirmed, vec![(false, false), (true, true)]);
    assert_eq!(warnings_with(&node, "not by the refund"), 1);
    assert!(!follow_up.follows(&node.uuid));
}

#[test]
fn t83_a_manual_refund_on_agreed_reads_has_no_member() {
    let node = finished(HOUR);
    let answer = manual_refund(&node, RecoveryStages::for_legacy(Vec::new()), [Some(true), Some(true)]);

    assert!(answer.is_ok());
    assert!(!the_refund_entry(&node).sent_on_one_host);
    assert_eq!(warnings_with(&node, "took the answer of one host"), 0);
    assert!(recovered_later_of(&node.entries(), false).is_some());
}

/// A manual attempt whose refund read took one host's answer and that ended in a claim, or that tried no send, has
/// no member: only a refund entry carries it. The warning of the single answer is logged all the same.
#[test]
fn t83_a_manual_attempt_that_ends_in_a_claim_or_in_nothing_has_no_member() {
    let claimed = finished(HOUR);
    let answer = block_on(recorded_attempt(
        &claimed.ctx,
        claimed.uuid,
        RecoveryStages::for_legacy(Vec::new()),
        |_| async move {
            read_of_two_hosts([Some(true), None]).await?;
            Ok(RecoveredSwap {
                action: RecoveredSwapAction::SpentOtherPayment,
                coin: "ticker".to_owned(),
                transaction: tx(SPENT_BY),
            })
        },
    ));
    assert!(answer.is_ok());
    let entry = the_refund_entry(&claimed);
    assert_eq!(entry.action, Some(RecoveredSwapAction::SpentOtherPayment));
    assert!(!entry.sent_on_one_host);
    assert_eq!(warnings_with(&claimed, "took the answer of one host"), 1);
    assert!(recovered_later_of(&claimed.entries(), false).is_some());

    let nothing = finished(HOUR);
    let answer = block_on(recorded_attempt(
        &nothing.ctx,
        nothing.uuid,
        RecoveryStages::for_legacy(Vec::new()),
        |_| async move {
            read_of_two_hosts([Some(true), None]).await?;
            Err::<RecoveredSwap, String>("nothing to recover".to_owned())
        },
    ));
    assert!(answer.is_err());
    let entry = the_refund_entry(&nothing);
    assert_eq!(entry.action, None);
    assert!(!entry.sent_on_one_host);
    assert_eq!(warnings_with(&nothing, "took the answer of one host"), 1);
}

/// CRD ch.52 T30 (CRD ch.52, the status note of 2026-12-22 after R34, item 1): the attempt of a swap of version two
/// runs its reads in a relaxing scope without a watcher: a refund on one host's answer carries the member and one
/// warning. An attempt with the plain tracker is not relaxed.
#[test]
fn t52_30_a_recovery_of_a_swap_of_version_two_is_relaxed_without_a_watcher() {
    let node = finished(HOUR);
    let answer = manual_refund(&node, RecoveryStages::for_v2(), [Some(true), None]);

    assert!(answer.is_ok());
    let entry = the_refund_entry(&node);
    assert!(entry.sent_on_one_host);
    assert_eq!(entry.broadcast, RecoveryBroadcast::Accepted);
    assert_eq!(entry.confirmed_at, None);
    assert_eq!(recovered_later_of(&node.entries(), false), None);
    assert_eq!(warnings_with(&node, "took the answer of one host"), 1);

    let plain = finished(HOUR);
    let answer = manual_refund(&plain, RecoveryStages::default(), [Some(true), None]);
    assert!(answer.is_err());
    assert!(!the_refund_entry(&plain).sent_on_one_host);
    assert_eq!(warnings_with(&plain, "took the answer of one host"), 0);
}
