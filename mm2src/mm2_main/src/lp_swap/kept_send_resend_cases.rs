//! The cases of a claim step and of the two refund steps that send their transaction once more, because another
//! transaction of the address used the nonce of the kept one ([`KeptSendEnd::NonceUsed`]): a scripted row of sends and
//! of looks at the other payment, and what every such step has in common. The steps themselves are run by the tests of
//! `maker_swap.rs` and `taker_swap.rs`.
//!
//! [`KeptSendEnd::NonceUsed`]: super::KeptSendEnd::NonceUsed

use super::scripted::{asked_about, coin_answers_about, kept_tx, send_error_keeping, Coin, Read, COIN, SEND_ERROR};
use super::{FollowedStep, NONCE_TAKEN};
use crate::mm2::lp_swap::evidence_wait::clock_secs;
use crate::mm2::lp_swap::legacy_claim_wait::{ClaimWaitPacing, CLAIM_WAIT_PACING};
use crate::mm2::lp_swap::recovery_record::{load_attempts, RecoveryEntry};
use coins::swap_evidence::{send_stopped_before_signing_text, undetermined};
use coins::{CanRefundHtlc, FoundSwapTxSpend, MarketCoinOps, PaymentRebroadcast, SwapOps, TestCoin, TransactionEnum,
            TransactionErr, TransactionFut};
use futures::{FutureExt, TryFutureExt};
use mm2_core::mm_ctx::MmArc;
use mocktopus::mocking::*;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use uuid::Uuid;

/// The transaction of the second send of a step.
pub(crate) fn second_tx() -> TransactionEnum { tx_with_lock_time(51_143) }

/// The transaction a look finds at the other payment.
pub(crate) fn found_tx() -> TransactionEnum { tx_with_lock_time(51_144) }

fn tx_with_lock_time(lock_time: u32) -> TransactionEnum {
    coins::utxo::UtxoTx {
        lock_time,
        ..Default::default()
    }
    .into()
}

/// What a look at the other payment finds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum OtherLook {
    Nothing,
    Spent,
    Refunded,
    Undetermined,
}

/// One run of a step: what its sends, the coin and the looks answer.
pub(crate) struct Case {
    /// What the sends of the step give, in order. A send beyond them fails the test.
    pub sends: Vec<Result<TransactionEnum, TransactionErr>>,
    /// What the coin answers about [`kept_tx`], the transaction of the first send.
    pub first: Coin,
    /// What the coin answers about [`second_tx`].
    pub second: Coin,
    /// What the looks at the other payment made after the first send find, in order, and "nothing" after the last
    /// one. The looks before the first send find nothing.
    pub looks: Vec<OtherLook>,
    /// How far each of these looks moves the clock of the looks before a new claim, in seconds.
    pub look_secs: u64,
    /// Whether the node begins to stop when the step makes its second send.
    pub stops_at_the_second_send: bool,
}

/// How a step ended.
#[derive(Debug, PartialEq)]
pub(crate) enum End {
    /// With its success event, which holds the transaction of this hash.
    Sent(Vec<u8>),
    /// With its failure event: the stored text and the hash of the transaction the event holds.
    Failed(String, Option<Vec<u8>>),
    /// With the events of a spend that a look found at the other payment.
    OtherSpent,
}

/// What a step did.
pub(crate) struct Outcome {
    pub end: End,
    /// The entries of R118 of the swap after the step.
    pub entries: Vec<RecoveryEntry>,
    /// Whether the run saves every event of the step: the answer of its decision for the batch, asked as the run loop
    /// asks it.
    pub saved: bool,
}

/// A step that may make its send once more.
pub(crate) struct ResendStep {
    /// Runs the step. It installs the case with [`install`] and gives the sends of the coin with [`next_send`].
    pub run: fn(Case) -> Outcome,
    pub step: FollowedStep,
}

struct Script {
    sends: VecDeque<Result<TransactionEnum, TransactionErr>>,
    looks: VecDeque<OtherLook>,
    look_secs: u64,
    stops_at_the_second_send: bool,
    /// The record of the swap, whose entries are counted at each send.
    record: Option<(MmArc, Uuid)>,
}

thread_local! {
    static SCRIPT: RefCell<Script> = const {
        RefCell::new(Script {
            sends: VecDeque::new(),
            looks: VecDeque::new(),
            look_secs: 0,
            stops_at_the_second_send: false,
            record: None,
        })
    };
    /// The number of entries of R118 at each send so far.
    static ENTRIES_AT_SENDS: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
    static SENDS: Cell<usize> = const { Cell::new(0) };
    static LOOKS_AFTER_A_SEND: Cell<usize> = const { Cell::new(0) };
    static GATES_AFTER_A_SEND: Cell<usize> = const { Cell::new(0) };
    static CLOCK_AHEAD_SECS: Cell<u64> = const { Cell::new(0) };
}

/// Installs the sends, the looks and the coin of `case` for the swap `uuid`, whose record is kept in the directory of
/// `ctx`, and starts the counts again. The coin lets a refund be sent at every time, and the questions whether it may
/// be sent are counted.
pub(crate) fn install(case: Case, ctx: &MmArc, uuid: Uuid) {
    coin_answers_about(&[(&kept_tx(), case.first), (&second_tx(), case.second)]);
    SCRIPT.with(|script| {
        *script.borrow_mut() = Script {
            sends: case.sends.into(),
            looks: case.looks.into(),
            look_secs: case.look_secs,
            stops_at_the_second_send: case.stops_at_the_second_send,
            record: Some((ctx.clone(), uuid)),
        }
    });
    ENTRIES_AT_SENDS.with(|entries| entries.borrow_mut().clear());
    for count in [&SENDS, &LOOKS_AFTER_A_SEND, &GATES_AFTER_A_SEND] {
        count.with(|c| c.set(0));
    }
    CLOCK_AHEAD_SECS.with(|c| c.set(0));
    TestCoin::can_refund_htlc.mock_safe(|_, _| {
        if sends() > 0 {
            GATES_AFTER_A_SEND.with(|c| c.set(c.get() + 1));
        }
        MockResult::Return(Box::new(futures01::future::ok(CanRefundHtlc::CanRefundNow)))
    });
    TestCoin::search_for_swap_tx_spend_my
        .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(next_look()))));
    TestCoin::search_for_swap_tx_spend_other
        .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(next_look()))));
    TestCoin::wait_for_confirmations
        .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
}

fn next_look() -> Result<Option<FoundSwapTxSpend>, String> {
    if sends() == 0 {
        return Ok(None);
    }
    LOOKS_AFTER_A_SEND.with(|c| c.set(c.get() + 1));
    let (look, look_secs) = SCRIPT.with(|script| {
        let mut script = script.borrow_mut();
        (script.looks.pop_front().unwrap_or(OtherLook::Nothing), script.look_secs)
    });
    CLOCK_AHEAD_SECS.with(|c| c.set(c.get() + look_secs));
    match look {
        OtherLook::Nothing => Ok(None),
        OtherLook::Spent => Ok(Some(FoundSwapTxSpend::Spent(found_tx()))),
        OtherLook::Refunded => Ok(Some(FoundSwapTxSpend::Refunded(found_tx()))),
        OtherLook::Undetermined => Err(undetermined("the nodes disagree", &["node-a.example:8545"])),
    }
}

/// The next send of the step. It notes how many entries of R118 the swap had when the send ran.
pub(crate) fn next_send() -> TransactionFut {
    SENDS.with(|c| c.set(c.get() + 1));
    let (answer, record, stops) = SCRIPT.with(|script| {
        let mut script = script.borrow_mut();
        let stops = script.stops_at_the_second_send && sends() == 2;
        (script.sends.pop_front(), script.record.clone(), stops)
    });
    let answer = answer.expect("the step sends no more often than the case says");
    let (ctx, uuid) = record.expect("the case is installed");
    if stops {
        ctx.stop().expect("the node begins to stop");
    }
    let send = async move {
        let entries = load_attempts(&ctx, &uuid).await.expect("the record is read").len();
        ENTRIES_AT_SENDS.with(|e| e.borrow_mut().push(entries));
        answer
    };
    Box::new(send.boxed().compat())
}

/// How many sends the step made.
pub(crate) fn sends() -> usize { SENDS.with(|c| c.get()) }

/// How many looks at the other payment came after the first send.
pub(crate) fn looks_after_a_send() -> usize { LOOKS_AFTER_A_SEND.with(|c| c.get()) }

/// How many questions whether a refund may be sent came after the first send.
fn gates_after_a_send() -> usize { GATES_AFTER_A_SEND.with(|c| c.get()) }

fn entries_at_sends() -> Vec<usize> { ENTRIES_AT_SENDS.with(|entries| entries.borrow().clone()) }

pub(crate) fn look_clock() -> u64 { clock_secs() + CLOCK_AHEAD_SECS.with(|c| c.get()) }

/// The pace of the looks before a new claim, with short waits and the clock that the looks of the case move.
pub(crate) const QUICK_LOOKS: ClaimWaitPacing = ClaimWaitPacing {
    look_retry_secs: 0.01,
    now_secs: look_clock,
    ..CLAIM_WAIT_PACING
};

// ---- the answers of the coin about a kept transaction ----

/// Its nonce is taken at every second broadcast.
pub(crate) const TAKEN: Coin = Coin {
    then: Read::NotTaken,
    broadcasts: Some(&[PaymentRebroadcast::NonceTaken; 8]),
    ..COIN
};

/// Another transaction used its nonce, as the read says.
pub(crate) const GONE: Coin = Coin {
    then: Read::Gone,
    ..COIN
};

pub(crate) fn failing_with(tx: &TransactionEnum) -> Result<TransactionEnum, TransactionErr> {
    Err(send_error_keeping(tx, None))
}

/// A send that ended without a signed transaction, with this text.
const NOTHING_SIGNED: &str = "the payment is not in the state a refund needs";

fn nothing_signed() -> Result<TransactionEnum, TransactionErr> { Err(TransactionErr::Plain(NOTHING_SIGNED.to_owned())) }

/// A case in which the coin answers `first` about the transaction of the first send, whose error kept it, and the
/// second send gives `second`.
pub(crate) fn case(first: Coin, second: Result<TransactionEnum, TransactionErr>) -> Case {
    Case {
        sends: vec![failing_with(&kept_tx()), second],
        first,
        second: COIN,
        looks: Vec::new(),
        look_secs: 0,
        stops_at_the_second_send: false,
    }
}

fn hash_of(tx: &TransactionEnum) -> Vec<u8> { tx.tx_hash().0 }

fn assert_sent(outcome: &Outcome, tx: &TransactionEnum) {
    assert!(
        outcome.end == End::Sent(hash_of(tx)),
        "the step did not end with the success event of the expected transaction"
    );
}

/// The text of the failure event, which holds `tx`.
fn failed_with(outcome: &Outcome, tx: &TransactionEnum) -> String {
    let End::Failed(text, kept) = &outcome.end else {
        panic!("the step did not end with its failure event");
    };
    assert!(
        kept.as_ref() == Some(&hash_of(tx)),
        "the failure event does not hold the expected transaction"
    );
    text.clone()
}

/// Asserts that the entries of R118 are those of `txs`, in this order.
fn assert_entries(outcome: &Outcome, txs: &[TransactionEnum]) {
    let recorded: Vec<_> = outcome
        .entries
        .iter()
        .map(|entry| entry.tx_hash.clone().map(|hash| hash.0))
        .collect();
    let expected: Vec<_> = txs.iter().map(|tx| Some(hash_of(tx))).collect();
    assert_eq!(recorded, expected, "the record holds the entries of other transactions");
}

/// The nonce of the transaction is taken at two asks in a row, or the read answers that it was used: the entry of R118
/// is written, then the step sends once more, after one more look at the other payment, and the success event holds the
/// transaction of the new send. A refund step also asks the coin once more whether the refund may be sent. A new send
/// that ends with an error is followed as the first one.
pub(crate) fn check_a_used_nonce_gives_one_new_send(step: &ResendStep) {
    for first in [TAKEN, GONE] {
        let outcome = (step.run)(case(first, Ok(second_tx())));
        assert_sent(&outcome, &second_tx());
        assert_eq!(
            entries_at_sends(),
            [0, 1],
            "the entry of the first send is not written before the new send"
        );
        assert_entries(&outcome, &[kept_tx()]);
        assert!(
            looks_after_a_send() >= 1,
            "the other payment is not looked at before the new send"
        );
        assert_eq!(
            gates_after_a_send(),
            usize::from(step.step == FollowedStep::Refund),
            "a new refund is sent without the question whether it may be sent"
        );

        let second = Coin {
            then: Read::Held,
            ..COIN
        };
        let outcome = (step.run)(Case {
            second,
            ..case(first, failing_with(&second_tx()))
        });
        assert_sent(&outcome, &second_tx());
        assert_eq!((sends(), asked_about(&second_tx())), (2, (1, 0)));
        assert_entries(&outcome, &[kept_tx()]);
    }
}

/// The nonce is taken at one ask and free at the next: the kept transaction is broadcast, and nothing is signed again.
pub(crate) fn check_a_nonce_taken_once_gives_no_new_send(step: &ResendStep) {
    let first = Coin {
        then: Read::NotTaken,
        broadcasts: Some(&[PaymentRebroadcast::NonceTaken, PaymentRebroadcast::Held]),
        ..COIN
    };
    let outcome = (step.run)(case(first, Ok(second_tx())));
    assert_sent(&outcome, &kept_tx());
    assert_eq!(sends(), 1, "a nonce that was taken at one ask only gave a new send");
    assert_entries(&outcome, &[]);
}

/// A transaction that is mined and failed used its own nonce: no new send. The claim is held, the refund fails.
pub(crate) fn check_mined_and_failed_gives_no_new_send(step: &ResendStep) {
    let first = Coin {
        then: Read::MinedFailed,
        ..COIN
    };
    let outcome = (step.run)(case(first, Ok(second_tx())));
    if step.step == FollowedStep::Claim {
        assert_sent(&outcome, &kept_tx());
    } else {
        failed_with(&outcome, &kept_tx());
    }
    assert_eq!(sends(), 1, "a transaction that is mined and failed gave a new send");
}

/// The second send ends as the first one: the step ends as a failed send ends, after two sends, with an entry for
/// each. The failure event holds the transaction of the second send, and its text says how the last wait ended.
pub(crate) fn check_a_second_used_nonce_ends_the_step(step: &ResendStep) {
    for (first, second, phrase) in [
        (TAKEN, TAKEN, Some(NONCE_TAKEN)),
        (GONE, TAKEN, Some(NONCE_TAKEN)),
        (TAKEN, GONE, None),
        (GONE, GONE, None),
    ] {
        let outcome = (step.run)(Case {
            second,
            ..case(first, failing_with(&second_tx()))
        });
        let text = failed_with(&outcome, &second_tx());
        assert!(
            text.contains(SEND_ERROR),
            "the stored text does not carry the send's error"
        );
        assert_eq!(
            phrase.is_some(),
            text.ends_with(NONCE_TAKEN),
            "the stored text does not say how the last wait ended"
        );
        assert_eq!(sends(), 2, "the step did not make two sends");
        assert_entries(&outcome, &[kept_tx(), second_tx()]);
    }
}

/// The new send ends without a signed transaction: the failure event and the one entry hold the transaction of the
/// first send, and the text of the event names the last send.
pub(crate) fn check_a_new_send_that_signs_nothing_keeps_the_first_transaction(step: &ResendStep) {
    for first in [TAKEN, GONE] {
        let outcome = (step.run)(case(first, nothing_signed()));
        let text = failed_with(&outcome, &kept_tx());
        assert!(
            text.contains(NOTHING_SIGNED) && !text.contains(SEND_ERROR),
            "the stored text does not name the last send"
        );
        assert_eq!(sends(), 2);
        assert_entries(&outcome, &[kept_tx()]);
    }
}

/// The node begins to stop when the step makes its new send. When that send keeps no transaction, the failure event
/// holds none, so the run does not save it and the swap resumes at this step; the entry of the first send stays. When
/// the new send kept its own transaction, the event holds that one and is saved. While the node is not stopping, the
/// event holds the transaction of the first send and is saved.
pub(crate) fn check_a_stop_of_the_node_at_the_new_send(step: &ResendStep) {
    let stopped = Err(TransactionErr::Plain(send_stopped_before_signing_text("TEST")));
    for first in [TAKEN, GONE] {
        for second_send in [stopped.clone(), nothing_signed()] {
            let case_with = |stops_at_the_second_send| Case {
                stops_at_the_second_send,
                ..case(first, second_send.clone())
            };
            let outcome = (step.run)(case_with(true));
            assert!(
                matches!(outcome.end, End::Failed(_, None)),
                "the failure event of a stopping node holds a transaction that can never be mined"
            );
            assert!(
                !outcome.saved,
                "a failure without a transaction is saved while the node is stopping"
            );
            assert_eq!(sends(), 2);
            assert_entries(&outcome, &[kept_tx()]);

            let outcome = (step.run)(case_with(false));
            failed_with(&outcome, &kept_tx());
            assert!(
                outcome.saved,
                "a failure is not saved although the node is not stopping"
            );
        }

        let outcome = (step.run)(Case {
            second: TAKEN,
            stops_at_the_second_send: true,
            ..case(first, failing_with(&second_tx()))
        });
        failed_with(&outcome, &second_tx());
        assert!(
            outcome.saved,
            "a failure that holds the transaction of the new send is not saved"
        );
        assert_entries(&outcome, &[kept_tx(), second_tx()]);
    }
}

/// The refund steps: the other payment was spent between the two sends, so the checks before the new send end the step
/// with that spend, and no second refund is sent.
pub(crate) fn check_a_spend_found_before_the_new_refund_stops_it(step: &ResendStep) {
    for first in [TAKEN, GONE] {
        let outcome = (step.run)(Case {
            looks: vec![OtherLook::Undetermined, OtherLook::Spent],
            ..case(first, Ok(second_tx()))
        });
        assert!(
            outcome.end == End::OtherSpent,
            "the step did not end with the spend the look found"
        );
        assert_eq!(
            (sends(), looks_after_a_send()),
            (1, 2),
            "the step sent a second refund of a payment whose counterpart is spent"
        );
        assert_entries(&outcome, &[kept_tx()]);
    }
}

/// The refund step of the taker, whose look after a failed send ends at a cap: the failure event holds no transaction.
/// When the look before the new send ends at its cap, the record holds the entry of the first refund once. When the new
/// refund fails too and the look after it ends at its cap, the record holds one entry for each refund, and the second
/// one carries the text of the event.
pub(crate) fn check_a_look_at_its_cap_records_each_refund_once(step: &ResendStep) {
    const PAST_THE_CAP_SECS: u64 = 4_000;

    for first in [TAKEN, GONE] {
        for (looks, recorded) in [
            (vec![OtherLook::Undetermined], vec![kept_tx()]),
            (vec![OtherLook::Nothing, OtherLook::Undetermined], vec![
                kept_tx(),
                second_tx(),
            ]),
        ] {
            let expected_looks = looks.len();
            let outcome = (step.run)(Case {
                second: GONE,
                looks,
                look_secs: PAST_THE_CAP_SECS,
                ..case(first, failing_with(&second_tx()))
            });
            let End::Failed(text, None) = &outcome.end else {
                panic!("the step did not end with a failure event without a transaction");
            };
            assert_eq!(
                (sends(), looks_after_a_send()),
                (recorded.len(), expected_looks),
                "the step did not end at the cap of the expected look"
            );
            assert_entries(&outcome, &recorded);
            let texts: Vec<_> = outcome
                .entries
                .iter()
                .map(|entry| entry.error.as_deref().unwrap_or_default())
                .collect();
            assert!(
                texts[0].contains(SEND_ERROR),
                "the first entry does not carry the send's error"
            );
            assert!(
                texts[1..].iter().all(|entry_text| entry_text == text),
                "the second entry does not carry the text of the event"
            );
        }
    }
}

/// The refund steps: the new refund fails and the first one is then read as held, so the refund event holds the first
/// one and no failure is recorded. A first refund that is mined and failed, or gone, leaves the failure.
pub(crate) fn check_a_failed_new_refund_finds_the_first_one_held(step: &ResendStep) {
    let after_two_gone = |then| Coin {
        reads: &[Read::Gone, Read::Gone],
        then,
        ..COIN
    };
    for second_send in [nothing_signed(), failing_with(&second_tx())] {
        let case_with = |then| Case {
            second: GONE,
            ..case(after_two_gone(then), second_send.clone())
        };
        let outcome = (step.run)(case_with(Read::Held));
        assert_sent(&outcome, &kept_tx());
        assert_eq!((sends(), asked_about(&kept_tx()).0), (2, 3));
        assert_entries(&outcome, &[kept_tx()]);

        for then in [Read::MinedFailed, Read::Gone, Read::Undetermined, Read::Fails] {
            let outcome = (step.run)(case_with(then));
            assert!(
                matches!(outcome.end, End::Failed(..)),
                "a first refund that is not held ended the step as sent"
            );
            assert_eq!((sends(), asked_about(&kept_tx()).0), (2, 3));
        }
    }
}

/// The claim step, when the nonce of its claim was used: the look at the taker payment decides. A spend is recorded as
/// the claim, without a failure and without a new send; a refund sends nothing; an undetermined look sends nothing and
/// is made again, until it finds nothing and the claim is sent, or until the deadline of the step has passed.
pub(crate) fn check_the_look_before_a_new_claim(step: &ResendStep) {
    use OtherLook::{Nothing, Refunded, Spent, Undetermined};
    const PAST_THE_DEADLINE_SECS: u64 = 100_000;

    let run = |looks: &[OtherLook], look_secs| {
        (step.run)(Case {
            looks: looks.to_vec(),
            look_secs,
            ..case(TAKEN, Ok(second_tx()))
        })
    };

    for looks in [&[Spent][..], &[Undetermined, Undetermined, Spent][..]] {
        let outcome = run(looks, 0);
        assert_sent(&outcome, &found_tx());
        assert_eq!((sends(), looks_after_a_send()), (1, looks.len()));
    }

    let outcome = run(&[Refunded], 0);
    failed_with(&outcome, &kept_tx());
    assert_eq!(
        (sends(), looks_after_a_send()),
        (1, 1),
        "a claim of a refunded payment is sent"
    );

    let outcome = run(&[Undetermined, Undetermined, Nothing], 0);
    assert_sent(&outcome, &second_tx());
    assert_eq!(
        (sends(), looks_after_a_send()),
        (2, 3),
        "an undetermined look did not wait for the next one"
    );

    // The deadline passes while the looks do not decide, and during a look that finds nothing.
    for look in [Undetermined, Nothing] {
        let outcome = run(&[look], PAST_THE_DEADLINE_SECS);
        failed_with(&outcome, &kept_tx());
        assert_eq!(
            (sends(), looks_after_a_send()),
            (1, 1),
            "a claim is sent past the deadline of the step"
        );
        assert_entries(&outcome, &[kept_tx()]);
    }
}
