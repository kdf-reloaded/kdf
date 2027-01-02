//! The stop of the node at the end of a swap step.
//!
//! When a step of a swap ends and the stop flag of the node is set (`MmArc::is_stopping`):
//!
//! 1. a failure the step returns is not saved, except as rules 3 and 4 say; what the step returned before the
//!    failure is saved as always, and the run ends. At the next start the swap resumes at that step from its saved
//!    record;
//! 2. the run saves what rule 1 lets it save and then ends instead of starting the next step;
//! 3. a failure of a send that carries the kept signed transaction is saved as always (legacy swaps, the member
//!    `failed_tx` of the send-failure events), because following that transaction needs it. In a v2 swap the two
//!    sends that pay from the wallet (the maker payment and the taker funding) save their abort as always, unless
//!    the error of the send carries the marker that the send signed nothing because the node is stopping
//!    ([`coins::swap_evidence::SEND_STOPPED_BEFORE_SIGNING`]);
//! 4. two legacy events are saved as always for another reason. `StartFailed` is the first event of a swap that
//!    could not start: a record that does not begin with its start event cannot be loaded, so the run saves it and
//!    goes on to its end, where the swap is finished and reported. `TakerFeeSendFailed` is saved unless the step
//!    that ran it can be run again at the next start without signing a second fee (the answer of the fee step).
//!
//! An event that is not saved has no other effect either. The decisions here are free of I/O: the legacy run loops
//! and the hook of the v2 machines ask them before any effect of an event.

use super::swap_v2_common::SwapStateMachineError;
use common::log::id_for_log;
use mm2_err_handle::prelude::*;
use mm2_state_machine::storable_state_machine::TransitionAnswer;
use uuid::Uuid;

/// What a legacy run does after the batch of events of a step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RunEnd {
    /// The run goes on as it does when the node is not stopping: the next step, or the terminal report when the
    /// swap has no next step. While the node is stopping this is also the answer for a batch with a kept
    /// `StartFailed`, whose record no later start can finish.
    Continues,
    /// A failure of the batch is not saved, and the run ends without a terminal report.
    UnsavedFailure,
    /// The batch is saved and the run ends instead of starting the next step.
    BeforeNextStep,
}

/// The decision of a legacy run for the batch of events of a step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct BatchDecision {
    /// How many events from the start of the batch go through the effects of the run (dispatch, save, ban or
    /// penalty, status line, swap-status stream, apply). The events after them are dropped.
    pub keep: usize,
    pub end: RunEnd,
}

/// Decides what a legacy run does with `events`, the batch a step returned, when the stop flag is `stopping`.
/// `has_next_step` says whether the step returned a command for a next step. `is_unsaved_failure` says whether an
/// event is a failure that is not saved while the node is stopping: a failure without a kept transaction.
/// `cannot_resume` says whether a kept event is one that a later start cannot resume from (the record of a swap
/// that could not start, which does not begin with its start event).
///
/// While the node is not stopping every event is kept and the run continues. While it is stopping the events before
/// the first unsaved failure are kept and the run ends there; a batch without one is kept, and the run ends instead
/// of starting the next step, or continues with the terminal report when there is no next step. The exception is a
/// batch with a kept event that cannot be resumed: the run then continues to its end, so that the swap is finished
/// and reported now, because no later start can finish it.
pub(super) fn decide_batch<E>(
    events: &[E],
    has_next_step: bool,
    stopping: bool,
    is_unsaved_failure: impl Fn(&E) -> bool,
    cannot_resume: impl Fn(&E) -> bool,
) -> BatchDecision {
    if !stopping {
        return BatchDecision {
            keep: events.len(),
            end: RunEnd::Continues,
        };
    }
    if let Some(at) = events.iter().position(is_unsaved_failure) {
        return BatchDecision {
            keep: at,
            end: RunEnd::UnsavedFailure,
        };
    }
    BatchDecision {
        keep: events.len(),
        end: if has_next_step && !events.iter().any(cannot_resume) {
            RunEnd::BeforeNextStep
        } else {
            RunEnd::Continues
        },
    }
}

/// The line of a run that does not save the event `event`.
pub(crate) fn unsaved_event_line(uuid: &Uuid, event: &str) -> String {
    format!(
        "swap {}: the node is stopping, the event {event} is not saved, the swap resumes at this step at the \
         next start",
        id_for_log(uuid)
    )
}

/// The line of a run that ends before its next step.
pub(crate) fn stops_before_next_step_line(uuid: &Uuid) -> String {
    format!(
        "swap {}: the node is stopping, the swap stops before its next step",
        id_for_log(uuid)
    )
}

/// How a transition of a v2 swap counts for the stop of the node.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum V2Transition {
    /// A transition that is not a failure and whose next state runs a step.
    Success,
    /// A transition into a terminal state that is not a failure (the swap completed, or its payment was refunded).
    /// The next state only finishes the swap, so no step is left to stop before.
    SuccessFinal,
    /// A transition into `Aborted`, or into a state whose name ends in `RefundRequired`.
    Failure,
}

/// What a failed send that pays from the wallet (the maker payment, the taker funding) says about its error: the
/// machine remembers it from the send to the transition into `Aborted`, and never persists it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WalletSendFailure {
    /// The error of the send does not carry the marker of the stop.
    WithoutMarker,
    /// The error of the send carries the marker: the send signed nothing because the node is stopping.
    WithMarker,
    /// The send saved its transaction before the broadcast, or broadcast a saved one again
    /// (`swap_v2_signed_store.rs`): the state, run again, signs nothing new, since it either finds no saved bytes,
    /// and so nothing was broadcast, or broadcasts the saved ones again. While the node is stopping the abort is not
    /// stored, whatever the error.
    SavedFirst,
    /// Not a send: the saved transactions of the swap could not be read, so the state did not send. The abort is
    /// never stored, whether or not the node is stopping, and the swap resumes at this state at the next start.
    SavedSendsNotRead,
}

impl WalletSendFailure {
    /// What the error text of a failed wallet send says. The text is the one of the send's error value, before it
    /// is formatted into an abort reason.
    pub(super) fn of_error_text(err: &str) -> WalletSendFailure {
        if coins::swap_evidence::is_send_stopped_before_signing(err) {
            WalletSendFailure::WithMarker
        } else {
            WalletSendFailure::WithoutMarker
        }
    }
}

/// The answer of a v2 machine to a transition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum V2Answer {
    /// Apply and store the event, and go on to the next state.
    StoreAndGo,
    /// Apply and store the event, then end the run: the next state does not run.
    StoreAndEnd,
    /// Neither apply nor store the event, and end the run.
    EndWithoutStoring,
}

/// Decides what a v2 machine does with a transition when the stop flag is `stopping`. `wallet_send` is what the
/// machine remembered of a failed send that pays from the wallet, and is `Some` only for the transition into
/// `Aborted` that follows such a send.
pub(super) fn decide_v2_transition(
    transition: V2Transition,
    wallet_send: Option<WalletSendFailure>,
    stopping: bool,
) -> V2Answer {
    if wallet_send == Some(WalletSendFailure::SavedSendsNotRead) {
        return V2Answer::EndWithoutStoring;
    }
    if !stopping {
        return V2Answer::StoreAndGo;
    }
    match (transition, wallet_send) {
        // The abort after a plain wallet send that has no marker is saved as without a stop: such a send, run
        // again, sends without looking for an earlier send. A send that saves its transaction first is not.
        (V2Transition::Failure, Some(WalletSendFailure::WithoutMarker)) => V2Answer::StoreAndGo,
        (V2Transition::Failure, _) => V2Answer::EndWithoutStoring,
        (V2Transition::Success, _) => V2Answer::StoreAndEnd,
        (V2Transition::SuccessFinal, _) => V2Answer::StoreAndGo,
    }
}

/// The error of a run that ended because the saved transactions of its swap could not be read.
pub(super) const SAVED_SENDS_NOT_READ: &str =
    "the saved signed transactions of the swap could not be read, nothing was sent, and the swap resumes at this step \
     at the next start";

/// The answer of a v2 machine to a transition whose event is named `event` and counts as `transition`: the decision
/// of [`decide_v2_transition`] with the error the run ends with.
pub(super) fn answer_for_transition(
    (event, transition): (&'static str, V2Transition),
    wallet_send: Option<WalletSendFailure>,
    stopping: bool,
) -> TransitionAnswer<MmError<SwapStateMachineError>> {
    match decide_v2_transition(transition, wallet_send, stopping) {
        V2Answer::StoreAndGo => TransitionAnswer::StoreAndGo,
        V2Answer::StoreAndEnd => TransitionAnswer::StoreAndEnd(MmError::new(SwapStateMachineError::StopBeforeNextStep)),
        V2Answer::EndWithoutStoring if wallet_send == Some(WalletSendFailure::SavedSendsNotRead) => {
            TransitionAnswer::EndWithoutStoring(MmError::new(SwapStateMachineError::Storage(
                SAVED_SENDS_NOT_READ.to_owned(),
            )))
        },
        V2Answer::EndWithoutStoring => {
            TransitionAnswer::EndWithoutStoring(MmError::new(SwapStateMachineError::StopEventNotSaved { event }))
        },
    }
}

#[cfg(test)]
mod tests {
    use super::super::maker_swap::MakerSwapEvent;
    use super::super::maker_swap_v2::MakerSwapEvent as MakerV2Event;
    use super::super::swap_rpc::SwapError;
    use super::super::swap_v2_common::{AbortReason, StoredMakerNegotiationData, StoredTakerNegotiationData,
                                       StoredTradeFee, StoredTx};
    use super::super::taker_swap::TakerSwapEvent;
    use super::super::taker_swap_v2::TakerSwapEvent as TakerV2Event;
    use super::super::TransactionIdentifier;
    use super::*;
    use common::mm_number::MmNumber;
    use rpc::v1::types::Bytes as BytesJson;

    /// A batch of one success, one failure with a kept transaction, or one failure without, as numbers.
    const SUCCESS: u8 = 0;
    const FAILURE_NO_TX: u8 = 1;
    const FAILURE_KEPT_TX: u8 = 2;
    /// A failure that is saved while stopping and whose record no later start can finish.
    const START_FAILED: u8 = 3;

    fn decide(events: &[u8], has_next: bool, stopping: bool) -> BatchDecision {
        decide_batch(
            events,
            has_next,
            stopping,
            |e| *e == FAILURE_NO_TX,
            |e| *e == START_FAILED,
        )
    }

    #[test]
    fn a_stopping_node_saves_a_start_failure_and_the_run_goes_on_to_its_end() {
        for stopping in [true, false] {
            let decision = decide(&[START_FAILED], true, stopping);
            assert_eq!((decision.keep, decision.end), (1, RunEnd::Continues));
        }
        let decision = decide(&[SUCCESS], false, true);
        assert_eq!((decision.keep, decision.end), (1, RunEnd::Continues));
    }

    #[test]
    fn a_node_that_is_not_stopping_keeps_every_event_and_continues() {
        for events in [vec![SUCCESS], vec![FAILURE_NO_TX], vec![SUCCESS, FAILURE_NO_TX], vec![
            FAILURE_KEPT_TX,
        ]] {
            for has_next in [true, false] {
                let decision = decide(&events, has_next, false);
                assert_eq!(decision.keep, events.len(), "an event was dropped");
                assert_eq!(decision.end, RunEnd::Continues, "the run did not continue");
            }
        }
    }

    #[test]
    fn a_stopping_node_saves_a_success_and_ends_before_the_next_step() {
        let decision = decide(&[SUCCESS], true, true);
        assert_eq!((decision.keep, decision.end), (1, RunEnd::BeforeNextStep));
        // No next step: the swap is over, and the run goes on to its terminal report as it does today.
        let decision = decide(&[SUCCESS], false, true);
        assert_eq!((decision.keep, decision.end), (1, RunEnd::Continues));
    }

    #[test]
    fn a_stopping_node_does_not_save_a_failure_without_a_kept_transaction() {
        for has_next in [true, false] {
            let decision = decide(&[FAILURE_NO_TX], has_next, true);
            assert_eq!((decision.keep, decision.end), (0, RunEnd::UnsavedFailure));
        }
    }

    #[test]
    fn a_stopping_node_saves_what_came_before_a_failure_and_drops_the_rest() {
        let decision = decide(&[SUCCESS, FAILURE_NO_TX], true, true);
        assert_eq!((decision.keep, decision.end), (1, RunEnd::UnsavedFailure));
        let decision = decide(&[SUCCESS, SUCCESS, FAILURE_NO_TX, SUCCESS], false, true);
        assert_eq!((decision.keep, decision.end), (2, RunEnd::UnsavedFailure));
    }

    #[test]
    fn a_stopping_node_saves_a_failure_with_a_kept_transaction() {
        let decision = decide(&[FAILURE_KEPT_TX], true, true);
        assert_eq!((decision.keep, decision.end), (1, RunEnd::BeforeNextStep));
        let decision = decide(&[SUCCESS, FAILURE_KEPT_TX], true, true);
        assert_eq!((decision.keep, decision.end), (2, RunEnd::BeforeNextStep));
    }

    fn ident() -> TransactionIdentifier {
        TransactionIdentifier {
            tx_hex: BytesJson::default(),
            tx_hash: BytesJson::default(),
            chain_refund: None,
        }
    }

    fn failed(with_tx: bool) -> SwapError {
        SwapError {
            error: "failed".to_owned(),
            failed_tx: with_tx.then(ident),
        }
    }

    /// Every failure variant of the maker, by name, built with the error `error`.
    fn maker_failures(error: impl Fn() -> SwapError) -> Vec<(&'static str, MakerSwapEvent)> {
        vec![
            ("StartFailed", MakerSwapEvent::StartFailed(error())),
            ("NegotiateFailed", MakerSwapEvent::NegotiateFailed(error())),
            (
                "TakerFeeValidateFailed",
                MakerSwapEvent::TakerFeeValidateFailed(error()),
            ),
            (
                "MakerPaymentTransactionFailed",
                MakerSwapEvent::MakerPaymentTransactionFailed(error()),
            ),
            (
                "MakerPaymentDataSendFailed",
                MakerSwapEvent::MakerPaymentDataSendFailed(error()),
            ),
            (
                "MakerPaymentWaitConfirmFailed",
                MakerSwapEvent::MakerPaymentWaitConfirmFailed(error()),
            ),
            (
                "TakerPaymentValidateFailed",
                MakerSwapEvent::TakerPaymentValidateFailed(error()),
            ),
            (
                "TakerPaymentWaitConfirmFailed",
                MakerSwapEvent::TakerPaymentWaitConfirmFailed(error()),
            ),
            (
                "TakerPaymentSpendFailed",
                MakerSwapEvent::TakerPaymentSpendFailed(error()),
            ),
            (
                "TakerPaymentSpendConfirmFailed",
                MakerSwapEvent::TakerPaymentSpendConfirmFailed(error()),
            ),
            (
                "MakerPaymentRefundFailed",
                MakerSwapEvent::MakerPaymentRefundFailed(error()),
            ),
        ]
    }

    /// Every variant of the maker that is not a failure and that a test can build without a swap.
    fn maker_successes() -> Vec<MakerSwapEvent> {
        vec![
            MakerSwapEvent::MakerPaymentInstructionsReceived(None),
            MakerSwapEvent::TakerFeeValidated(ident()),
            MakerSwapEvent::MakerPaymentSent(ident()),
            MakerSwapEvent::TakerPaymentReceived(ident()),
            MakerSwapEvent::TakerPaymentWaitConfirmStarted,
            MakerSwapEvent::TakerPaymentValidatedAndConfirmed,
            MakerSwapEvent::TakerPaymentSpent(ident()),
            MakerSwapEvent::TakerPaymentSpendConfirmStarted,
            MakerSwapEvent::TakerPaymentSpendConfirmed,
            MakerSwapEvent::MakerPaymentWaitRefundStarted { wait_until: 0 },
            MakerSwapEvent::MakerPaymentRefundStarted,
            MakerSwapEvent::MakerPaymentRefunded(Some(ident())),
            MakerSwapEvent::MakerPaymentRefundFinished,
            MakerSwapEvent::Finished,
        ]
    }

    /// Every failure variant of the taker, by name, built with the error `error`.
    fn taker_failures(error: impl Fn() -> SwapError) -> Vec<(&'static str, TakerSwapEvent)> {
        vec![
            ("StartFailed", TakerSwapEvent::StartFailed(error())),
            ("NegotiateFailed", TakerSwapEvent::NegotiateFailed(error())),
            ("TakerFeeSendFailed", TakerSwapEvent::TakerFeeSendFailed(error())),
            (
                "MakerPaymentValidateFailed",
                TakerSwapEvent::MakerPaymentValidateFailed(error()),
            ),
            (
                "MakerPaymentWaitConfirmFailed",
                TakerSwapEvent::MakerPaymentWaitConfirmFailed(error()),
            ),
            (
                "TakerPaymentTransactionFailed",
                TakerSwapEvent::TakerPaymentTransactionFailed(error()),
            ),
            (
                "TakerPaymentDataSendFailed",
                TakerSwapEvent::TakerPaymentDataSendFailed(error()),
            ),
            (
                "TakerPaymentWaitConfirmFailed",
                TakerSwapEvent::TakerPaymentWaitConfirmFailed(error()),
            ),
            (
                "TakerPaymentWaitForSpendFailed",
                TakerSwapEvent::TakerPaymentWaitForSpendFailed(error()),
            ),
            (
                "MakerPaymentSpendConfirmFailed",
                TakerSwapEvent::MakerPaymentSpendConfirmFailed(error()),
            ),
            (
                "MakerPaymentSpendFailed",
                TakerSwapEvent::MakerPaymentSpendFailed(error()),
            ),
            (
                "TakerPaymentRefundFailed",
                TakerSwapEvent::TakerPaymentRefundFailed(error()),
            ),
        ]
    }

    /// Every variant of the taker that is not a failure and that a test can build without a swap.
    fn taker_successes() -> Vec<TakerSwapEvent> {
        vec![
            TakerSwapEvent::TakerFeeSent(ident()),
            TakerSwapEvent::TakerPaymentInstructionsReceived(None),
            TakerSwapEvent::MakerPaymentReceived(ident()),
            TakerSwapEvent::MakerPaymentWaitConfirmStarted,
            TakerSwapEvent::MakerPaymentValidatedAndConfirmed,
            TakerSwapEvent::TakerPaymentSent(ident()),
            TakerSwapEvent::WatcherMessageSent(None),
            TakerSwapEvent::MakerPaymentSpent(ident()),
            TakerSwapEvent::MakerPaymentSpendConfirmed,
            TakerSwapEvent::MakerPaymentSpentByWatcher(ident()),
            TakerSwapEvent::TakerPaymentWaitRefundStarted { wait_until: 0 },
            TakerSwapEvent::TakerPaymentRefundStarted,
            TakerSwapEvent::TakerPaymentRefunded(Some(ident())),
            TakerSwapEvent::TakerPaymentRefundFinished,
            TakerSwapEvent::TakerPaymentRefundedByWatcher(ident()),
            TakerSwapEvent::Finished,
        ]
    }

    /// The batches the brief names, for one role: a success only, a failure without a kept transaction only, a
    /// success followed by that failure, and a send failure with a kept transaction, each with the node stopping and
    /// not stopping.
    #[test]
    fn the_maker_run_decides_each_batch_by_the_stop_flag() {
        let success = MakerSwapEvent::TakerPaymentWaitConfirmStarted;
        let failure = MakerSwapEvent::MakerPaymentTransactionFailed(failed(false));
        let kept = MakerSwapEvent::MakerPaymentTransactionFailed(failed(true));
        let decide = |events: &[MakerSwapEvent], stopping| MakerSwapEvent::decide_batch(events, true, stopping);

        for events in [
            vec![success.clone()],
            vec![failure.clone()],
            vec![success.clone(), failure.clone()],
            vec![kept.clone()],
        ] {
            let not_stopping = decide(&events, false);
            assert_eq!((not_stopping.keep, not_stopping.end), (events.len(), RunEnd::Continues));
        }
        let stopping = decide(std::slice::from_ref(&success), true);
        assert_eq!((stopping.keep, stopping.end), (1, RunEnd::BeforeNextStep));
        let stopping = decide(std::slice::from_ref(&failure), true);
        assert_eq!((stopping.keep, stopping.end), (0, RunEnd::UnsavedFailure));
        let stopping = decide(&[success, failure], true);
        assert_eq!((stopping.keep, stopping.end), (1, RunEnd::UnsavedFailure));
        let stopping = decide(&[kept], true);
        assert_eq!((stopping.keep, stopping.end), (1, RunEnd::BeforeNextStep));
    }

    #[test]
    fn the_taker_run_decides_each_batch_by_the_stop_flag() {
        let success = TakerSwapEvent::MakerPaymentWaitConfirmStarted;
        let failure = TakerSwapEvent::TakerPaymentTransactionFailed(failed(false));
        let kept = TakerSwapEvent::TakerPaymentTransactionFailed(failed(true));
        let decide = |events: &[TakerSwapEvent], stopping| TakerSwapEvent::decide_batch(events, true, stopping, false);

        for events in [
            vec![success.clone()],
            vec![failure.clone()],
            vec![success.clone(), failure.clone()],
            vec![kept.clone()],
        ] {
            let not_stopping = decide(&events, false);
            assert_eq!((not_stopping.keep, not_stopping.end), (events.len(), RunEnd::Continues));
        }
        let stopping = decide(std::slice::from_ref(&success), true);
        assert_eq!((stopping.keep, stopping.end), (1, RunEnd::BeforeNextStep));
        let stopping = decide(std::slice::from_ref(&failure), true);
        assert_eq!((stopping.keep, stopping.end), (0, RunEnd::UnsavedFailure));
        let stopping = decide(&[success, failure], true);
        assert_eq!((stopping.keep, stopping.end), (1, RunEnd::UnsavedFailure));
        let stopping = decide(&[kept], true);
        assert_eq!((stopping.keep, stopping.end), (1, RunEnd::BeforeNextStep));
    }

    /// A swap that could not start: its record does not begin with the start event, so the run saves `StartFailed`
    /// and goes on to the end, also while stopping, and then `Finished`. Every other saved failure still ends the run
    /// before its next step.
    #[test]
    fn the_maker_run_goes_on_to_the_end_after_a_start_failure_only() {
        let decide = |events: &[MakerSwapEvent], has_next, stopping| {
            let decision = MakerSwapEvent::decide_batch(events, has_next, stopping);
            (decision.keep, decision.end)
        };
        let start_failed = [MakerSwapEvent::StartFailed(failed(false))];
        assert_eq!(decide(&start_failed, true, true), (1, RunEnd::Continues));
        assert_eq!(decide(&start_failed, true, false), (1, RunEnd::Continues));
        assert_eq!(decide(&[MakerSwapEvent::Finished], false, true), (1, RunEnd::Continues));
        for (name, event) in maker_failures(|| failed(true)) {
            if name != "StartFailed" {
                assert_eq!(
                    decide(&[event], true, true),
                    (1, RunEnd::BeforeNextStep),
                    "a saved maker failure does not end the run before its next step"
                );
            }
        }
    }

    #[test]
    fn the_taker_run_goes_on_to_the_end_after_a_start_failure_only() {
        let decide = |events: &[TakerSwapEvent], has_next, stopping| {
            let decision = TakerSwapEvent::decide_batch(events, has_next, stopping, false);
            (decision.keep, decision.end)
        };
        let start_failed = [TakerSwapEvent::StartFailed(failed(false))];
        assert_eq!(decide(&start_failed, true, true), (1, RunEnd::Continues));
        assert_eq!(decide(&start_failed, true, false), (1, RunEnd::Continues));
        assert_eq!(decide(&[TakerSwapEvent::Finished], false, true), (1, RunEnd::Continues));
        for (name, event) in taker_failures(|| failed(true)) {
            if name != "StartFailed" {
                assert_eq!(
                    decide(&[event], true, true),
                    (1, RunEnd::BeforeNextStep),
                    "a saved taker failure does not end the run before its next step"
                );
            }
        }
        // The fee failure without an answer of the fee step is saved, and the run ends before its next step.
        let fee_failed = [TakerSwapEvent::TakerFeeSendFailed(failed(false))];
        assert_eq!(decide(&fee_failed, true, true), (1, RunEnd::BeforeNextStep));
    }

    /// The eleven failure variants of the maker and the twelve of the taker: each is a failure with its name, is not
    /// saved while stopping without a kept transaction, and is saved with one. The variants that are no failure are
    /// not.
    #[test]
    fn every_failure_variant_is_decided_and_no_other_variant_is_a_failure() {
        let makers = maker_failures(|| failed(false));
        assert_eq!(makers.len(), 11, "the maker has another number of failure variants");
        for (name, event) in &makers {
            assert_eq!(
                event.failure().map(|(n, _)| n),
                Some(*name),
                "a failure has another name"
            );
            // `StartFailed` is the one exception: it is the first event of a swap, so it is saved.
            assert_eq!(
                event.is_unsaved_while_stopping(),
                *name != "StartFailed",
                "a maker failure is decided wrongly while stopping"
            );
        }
        for (name, event) in maker_failures(|| failed(true)) {
            assert_eq!(
                event.failure().map(|(n, _)| n),
                Some(name),
                "a failure has another name"
            );
            assert!(
                !event.is_unsaved_while_stopping(),
                "a maker failure with a kept tx is not saved"
            );
        }
        for event in maker_successes() {
            assert!(event.failure().is_none(), "a maker event that is no failure is one");
            assert!(!event.is_unsaved_while_stopping(), "a maker success is not saved");
        }

        let takers = taker_failures(|| failed(false));
        assert_eq!(takers.len(), 12, "the taker has another number of failure variants");
        for (name, event) in &takers {
            assert_eq!(
                event.failure().map(|(n, _)| n),
                Some(*name),
                "a failure has another name"
            );
            // `StartFailed` is saved always; `TakerFeeSendFailed` is unsaved only when the fee step says so; every
            // other failure is unsaved.
            match *name {
                "StartFailed" => {
                    for resumes in [false, true] {
                        assert!(
                            !event.is_unsaved_while_stopping(resumes),
                            "the start failure of a taker is not saved"
                        );
                    }
                },
                "TakerFeeSendFailed" => {
                    assert!(
                        event.is_unsaved_while_stopping(true),
                        "the fee failure that resumes is saved"
                    );
                    assert!(
                        !event.is_unsaved_while_stopping(false),
                        "the fee failure without an answer is not saved"
                    );
                },
                _ => {
                    for resumes in [false, true] {
                        assert!(
                            event.is_unsaved_while_stopping(resumes),
                            "a taker failure is saved while stopping"
                        );
                    }
                },
            }
        }
        for (name, event) in taker_failures(|| failed(true)) {
            assert_eq!(
                event.failure().map(|(n, _)| n),
                Some(name),
                "a failure has another name"
            );
            for resumes in [false, true] {
                assert!(
                    !event.is_unsaved_while_stopping(resumes),
                    "a taker failure with a kept tx is not saved"
                );
            }
        }
        for event in taker_successes() {
            assert!(event.failure().is_none(), "a taker event that is no failure is one");
            assert!(!event.is_unsaved_while_stopping(true), "a taker success is not saved");
        }
    }

    /// The decision of a v2 machine for its transitions: kind of the answer, as a short text.
    fn kind(answer: &TransitionAnswer<MmError<SwapStateMachineError>>) -> &'static str {
        match answer {
            TransitionAnswer::StoreAndGo => "store and go",
            TransitionAnswer::StoreAndEnd(_) => "store and end",
            TransitionAnswer::EndWithoutStoring(_) => "end without storing",
        }
    }

    fn maker_aborted() -> MakerV2Event {
        MakerV2Event::Aborted {
            reason: AbortReason::InternalError("x".to_owned()),
        }
    }

    fn taker_aborted() -> TakerV2Event {
        TakerV2Event::Aborted {
            reason: AbortReason::InternalError("x".to_owned()),
        }
    }

    fn maker_refund_required() -> MakerV2Event {
        MakerV2Event::MakerPaymentRefundRequired {
            maker_coin_start_block: 0,
            taker_coin_start_block: 0,
            negotiation_data: maker_negotiation(),
            maker_payment: StoredTx::default(),
            reason: AbortReason::InternalError("x".to_owned()),
        }
    }

    fn maker_negotiation() -> StoredMakerNegotiationData {
        StoredMakerNegotiationData {
            taker_secret_hash: BytesJson::default(),
            taker_coin_htlc_pub: BytesJson::default(),
            maker_coin_htlc_pub: BytesJson::default(),
            taker_coin_swap_contract: None,
            maker_coin_swap_contract: None,
            taker_payment_locktime: 0,
            taker_funding_locktime: 0,
            taker_coin_maker_address: None,
        }
    }

    fn taker_negotiation() -> StoredTakerNegotiationData {
        StoredTakerNegotiationData {
            maker_secret_hash: BytesJson::default(),
            maker_coin_htlc_pub: BytesJson::default(),
            taker_coin_htlc_pub: BytesJson::default(),
            maker_coin_swap_contract: None,
            taker_coin_swap_contract: None,
            maker_payment_locktime: 0,
            taker_coin_address: String::new(),
        }
    }

    fn maker_success() -> MakerV2Event {
        MakerV2Event::WaitingForTakerFunding {
            maker_coin_start_block: 0,
            taker_coin_start_block: 0,
            negotiation_data: maker_negotiation(),
            maker_payment_trade_fee: StoredTradeFee {
                coin: String::new(),
                amount: MmNumber::default(),
                paid_from_trading_vol: false,
            },
        }
    }

    fn taker_success() -> TakerV2Event {
        TakerV2Event::TakerFundingSent {
            maker_coin_start_block: 0,
            taker_coin_start_block: 0,
            negotiation_data: taker_negotiation(),
            taker_funding: StoredTx::default(),
        }
    }

    /// Both v2 machines: a transition into `Aborted` while stopping is not stored and ends the run; a success
    /// transition while stopping is stored and ends the run; a transition into a terminal state that is no failure
    /// is stored and finishes the swap; nothing changes while the node is not stopping.
    #[test]
    fn the_v2_machines_answer_each_transition_by_the_stop_flag() {
        let maker: [(MakerV2Event, &str); 4] = [
            (maker_aborted(), "end without storing"),
            (maker_refund_required(), "end without storing"),
            (maker_success(), "store and end"),
            (MakerV2Event::Completed, "store and go"),
        ];
        for (event, expected) in &maker {
            let answer = answer_for_transition(event.stop_class(), None, true);
            assert_eq!(
                kind(&answer),
                *expected,
                "a maker transition has another answer while stopping"
            );
            let answer = answer_for_transition(event.stop_class(), None, false);
            assert_eq!(
                kind(&answer),
                "store and go",
                "a maker transition changed without a stop"
            );
        }
        let taker_refund_funding = TakerV2Event::TakerFundingRefundRequired {
            maker_coin_start_block: 0,
            taker_coin_start_block: 0,
            negotiation_data: taker_negotiation(),
            taker_funding: StoredTx::default(),
            reason: AbortReason::InternalError("x".to_owned()),
        };
        let taker_refund_payment = TakerV2Event::TakerPaymentRefundRequired {
            taker_payment: StoredTx::default(),
            negotiation_data: taker_negotiation(),
            reason: AbortReason::InternalError("x".to_owned()),
        };
        let taker: [(TakerV2Event, &str); 5] = [
            (taker_aborted(), "end without storing"),
            (taker_refund_funding, "end without storing"),
            (taker_refund_payment, "end without storing"),
            (taker_success(), "store and end"),
            (TakerV2Event::Completed, "store and go"),
        ];
        for (event, expected) in &taker {
            let answer = answer_for_transition(event.stop_class(), None, true);
            assert_eq!(
                kind(&answer),
                *expected,
                "a taker transition has another answer while stopping"
            );
            let answer = answer_for_transition(event.stop_class(), None, false);
            assert_eq!(
                kind(&answer),
                "store and go",
                "a taker transition changed without a stop"
            );
        }
    }

    /// The two sends that pay from the wallet, for both machines: an abort after a failure without the marker is
    /// stored while stopping (the swap aborts); an abort after a failure with the marker is not stored and ends the
    /// run, as any other failure does.
    #[test]
    fn the_abort_after_a_wallet_send_follows_the_marker_of_its_error() {
        let stopped = coins::swap_evidence::send_stopped_before_signing_text("ETH");
        let cases = [
            (maker_aborted().stop_class(), "maker"),
            (taker_aborted().stop_class(), "taker"),
        ];
        for (class, role) in cases {
            for (text, expected) in [
                ("connection refused", "store and go"),
                (stopped.as_str(), "end without storing"),
            ] {
                let send = Some(WalletSendFailure::of_error_text(text));
                let answer = answer_for_transition(class, send, true);
                assert_eq!(
                    kind(&answer),
                    expected,
                    "the {role} abort after a send has another answer"
                );
                let answer = answer_for_transition(class, send, false);
                assert_eq!(kind(&answer), "store and go", "the {role} abort changed without a stop");
            }
        }
    }

    /// CRD ch.52 T24 item 4 with the send that saves its transaction first (`swap_v2_signed_store.rs`): its failure
    /// is not stored while the node is stopping, whatever its error, since the state run again signs nothing new;
    /// without a stop the abort is stored. A failure of the plain send keeps the rule of its marker.
    #[test]
    fn a_failed_saved_first_send_is_not_stored_while_stopping() {
        let cases = [
            (maker_aborted().stop_class(), "maker"),
            (taker_aborted().stop_class(), "taker"),
        ];
        for (class, role) in cases {
            let send = Some(WalletSendFailure::SavedFirst);
            let answer = answer_for_transition(class, send, true);
            assert_eq!(
                kind(&answer),
                "end without storing",
                "the {role} abort after a saved-first send is stored while stopping"
            );
            match answer {
                TransitionAnswer::EndWithoutStoring(e) => assert!(e.get_inner().is_node_stop()),
                _ => unreachable!(),
            }
            let answer = answer_for_transition(class, send, false);
            assert_eq!(kind(&answer), "store and go", "the {role} abort changed without a stop");

            let plain = Some(WalletSendFailure::of_error_text("connection refused"));
            assert_eq!(kind(&answer_for_transition(class, plain, true)), "store and go");
        }
    }

    /// The saved transactions of the swap could not be read: the abort that carries it is never stored, with or
    /// without a stop, and the run ends with a storage error, not a stop.
    #[test]
    fn an_unread_store_of_saved_sends_ends_the_run_without_an_event() {
        let cases = [
            (maker_aborted().stop_class(), "maker"),
            (taker_aborted().stop_class(), "taker"),
        ];
        for (class, role) in cases {
            for stopping in [false, true] {
                let answer = answer_for_transition(class, Some(WalletSendFailure::SavedSendsNotRead), stopping);
                match answer {
                    TransitionAnswer::EndWithoutStoring(e) => {
                        assert!(!e.get_inner().is_node_stop(), "the {role} end is told as a stop");
                        let told = matches!(
                            e.into_inner(),
                            SwapStateMachineError::Storage(text) if text == SAVED_SENDS_NOT_READ
                        );
                        assert!(told, "the {role} end does not say that the saved sends were not read");
                    },
                    _ => panic!("the {role} abort after an unread store is stored (stopping: {stopping})"),
                }
            }
        }
    }

    /// The texts of the v2 stop errors are the texts of the lines of the legacy runs.
    #[test]
    fn the_v2_stop_errors_read_as_the_lines_of_the_legacy_runs() {
        let uuid = Uuid::nil();
        let not_saved = SwapStateMachineError::StopEventNotSaved { event: "Aborted" };
        assert_eq!(
            format!("swap {uuid}: {not_saved}"),
            unsaved_event_line(&uuid, "Aborted")
        );
        let stops = SwapStateMachineError::StopBeforeNextStep;
        assert_eq!(format!("swap {uuid}: {stops}"), stops_before_next_step_line(&uuid));
        assert!(
            not_saved.is_node_stop() && stops.is_node_stop(),
            "a stop is not told as one"
        );
        assert!(
            !SwapStateMachineError::Storage("x".to_owned()).is_node_stop(),
            "a storage error is told as a stop"
        );
    }

    /// The loop of a run, from the call of the step to the end of the loop: the text of `source` from the start of
    /// the run function `run_fn` to the line that follows the loop.
    fn loop_of<'a>(source: &'a str, run_fn: &str) -> &'a str {
        let start = source.find(run_fn).expect("the run function is missing");
        let rest = &source[start..];
        let end = rest
            .find("let mut shutdown_fut")
            .expect("the end of the loop is missing");
        &rest[..end]
    }

    /// A run cannot be driven in a unit test (it needs a coin, a database and the network), so the order is pinned
    /// at the source level: in each run loop the decision is asked after the step returned and before any effect of
    /// an event, the events that go through the effects are those the decision keeps, and the run ends by the
    /// decision before it starts its next step or makes its terminal report.
    #[test]
    fn each_legacy_run_loop_asks_the_decision_before_any_effect() {
        let maker = include_str!("maker_swap.rs");
        let taker = include_str!("taker_swap.rs");
        let loops = [
            (
                "maker",
                loop_of(maker, "pub async fn run_maker_swap("),
                &[
                    "dispatch_async(",
                    "save_my_maker_swap_event(",
                    "ban_pubkey_on_failed_swap(",
                    "status.status(",
                    "send_fn(",
                    "apply_event(",
                ][..],
            ),
            (
                "taker",
                loop_of(taker, "pub async fn run_taker_swap("),
                &[
                    "save_my_taker_swap_event(",
                    "penalise_maker_if_due(",
                    "status.status(",
                    "send_fn(",
                    "apply_event(",
                ][..],
            ),
        ];
        for (role, text, effects) in loops {
            let step = text.find("handle_command(").expect("the step is not called");
            let decide = text.find("decide_batch(").expect("the decision is not asked");
            assert!(
                step < decide,
                "the {role} run asks the decision before the step returned"
            );
            for effect in effects {
                let at = text.find(effect).expect("an effect is missing");
                assert!(decide < at, "the {role} run has an effect before the decision");
            }
            if role == "taker" {
                assert!(
                    text.contains("running_swap.decide_batch("),
                    "the taker run does not ask the decision of the swap, which reads the answer of the fee step"
                );
            }
            assert!(
                text.contains(".take(decision.keep)"),
                "the {role} run does not keep only the events of the decision"
            );
            let ends = text.find("decision.end").expect("the end of the run is not decided");
            let next = text.find("command = c;").expect("the next step is missing");
            let report = text
                .find("broadcast_my_swap_status(")
                .expect("the terminal report is missing");
            assert!(
                ends < next && ends < report,
                "the {role} run decides its end after its next step"
            );
        }
    }

    /// The two v2 machines cannot be built in a unit test, so the hand-over of the failure is pinned at the source
    /// level. In the state that sends the wallet payment, the saved transactions are read before the send, the send
    /// goes through the step of `swap_v2_signed_store.rs`, which reads the error value of a plain send
    /// (`WalletSendFailure::of_error_text`), and the member `wallet_send_failure` is set from the answer of the step
    /// before the first transition that follows the call; the hook of the machine takes the member.
    #[test]
    fn each_v2_wallet_send_hands_the_marker_to_its_machine_before_the_transition() {
        let machines = [
            (
                "maker",
                include_str!("maker_swap_v2.rs"),
                " State for TakerFundingReceived<M, T> {",
                "saved_maker_payment(",
                ".send_maker_payment_v2(",
            ),
            (
                "taker",
                include_str!("taker_swap_v2.rs"),
                " State for Negotiated<M, T> {",
                "saved_taker_funding(",
                ".send_taker_funding(",
            ),
        ];
        for (role, source, state, read, call) in machines {
            // The state, not an import, a comment or a test: its impl header, then the first call after it.
            let state_at = source.find(state).expect("the state of the send is missing");
            let in_state = &source[state_at..];
            let read_at = in_state
                .find(read)
                .expect("the saved transactions are not read in the state");
            let call_at = in_state.find(call).expect("the send is not called in its state");
            assert!(
                read_at < call_at,
                "the {role} state sends before it reads the saved transactions"
            );
            let after_call = &in_state[call_at..];
            let sets_at = after_call
                .find("wallet_send_failure = Some(failure)")
                .expect("the member is not set after the send");
            let transition_at = after_call
                .find("change_state(")
                .expect("no transition follows the send");
            assert!(
                sets_at < transition_at,
                "the {role} machine sets the member after the first transition that follows its send"
            );
            let hook_at = source.find("fn before_store(").expect("the hook is missing");
            let hook = &source[hook_at..];
            let hook_end = hook.find("fn on_event(").expect("the hook is not followed by on_event");
            assert!(
                hook[..hook_end].contains("wallet_send_failure.take()"),
                "the {role} hook does not take the member"
            );
        }
        let step = include_str!("swap_v2_signed_store.rs");
        let plain_at = step.find("match plain().await").expect("the plain send is missing");
        assert!(
            step[plain_at..].contains("WalletSendFailure::of_error_text(&e.get_plain_text_format())"),
            "the step does not read the error value of the plain send"
        );
    }

    #[test]
    fn the_lines_name_the_swap_and_the_resume() {
        let uuid = Uuid::nil();
        let unsaved = unsaved_event_line(&uuid, "SomeFailed");
        assert!(
            unsaved.contains(&uuid.to_string())
                && unsaved.contains("SomeFailed")
                && unsaved.contains("resumes at this step"),
            "the line of an unsaved event lost a fact"
        );
        let stops = stops_before_next_step_line(&uuid);
        assert!(
            stops.contains(&uuid.to_string()) && stops.contains("stops before its next step"),
            "the line of a run that stops lost a fact"
        );
    }

    #[test]
    fn a_v2_transition_while_stopping_follows_its_class() {
        use V2Answer::*;
        use V2Transition::*;
        use WalletSendFailure::*;
        // Not stopping: every answer is store and go.
        for transition in [Success, SuccessFinal, Failure] {
            for send in [None, Some(WithoutMarker), Some(WithMarker), Some(SavedFirst)] {
                assert_eq!(decide_v2_transition(transition, send, false), StoreAndGo);
            }
        }
        assert_eq!(decide_v2_transition(Success, None, true), StoreAndEnd);
        assert_eq!(decide_v2_transition(SuccessFinal, None, true), StoreAndGo);
        assert_eq!(decide_v2_transition(Failure, None, true), EndWithoutStoring);
        // A failed wallet send: stored without the marker, not stored with it.
        assert_eq!(decide_v2_transition(Failure, Some(WithoutMarker), true), StoreAndGo);
        assert_eq!(decide_v2_transition(Failure, Some(WithMarker), true), EndWithoutStoring);
        // A failed send that saved first is not stored while stopping; an unread store is never stored.
        assert_eq!(decide_v2_transition(Failure, Some(SavedFirst), true), EndWithoutStoring);
        assert_eq!(
            decide_v2_transition(Failure, Some(SavedSendsNotRead), true),
            EndWithoutStoring
        );
        assert_eq!(
            decide_v2_transition(Failure, Some(SavedSendsNotRead), false),
            EndWithoutStoring
        );
    }

    #[test]
    fn a_wallet_send_failure_is_read_from_the_error_text_of_the_send() {
        let stopped = coins::swap_evidence::send_stopped_before_signing_text("ETH");
        assert_eq!(
            WalletSendFailure::of_error_text(&stopped),
            WalletSendFailure::WithMarker
        );
        assert_eq!(
            WalletSendFailure::of_error_text("connection refused"),
            WalletSendFailure::WithoutMarker
        );
    }
}
