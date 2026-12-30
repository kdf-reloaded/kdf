//! How `recover_funds_of_swap` asks the claim stages of a running legacy taker swap for a try, and what it answers.
//!
//! The run of the swap is the only one that looks, signs and sends. A call reads the state of the stage and, while the
//! claim is not sent, leaves the sending half of a channel in the same hold of the mutex; the run answers it with the
//! end of a try. So a request is either seen by the pause the run is in or served by the try that follows, and none is
//! lost between the two. The mutex is never held across an await.
//!
//! The stages that use this module are in `taker_claim.rs`; the calls are in `swap_rpc.rs`.

use super::evidence_wait::FIX_HINT;
use super::lock_ignoring_poison;
use coins::TransactionEnum;
use futures::channel::oneshot;
use rpc::v1::types::Bytes as BytesJson;
use std::sync::Mutex;

/// Where the run of a taker swap is, as far as its claim is concerned.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ClaimStage {
    /// The run is in neither claim stage, or the future of the stage was dropped.
    #[default]
    NotInStage,
    /// A try of the send stage: the look, the question about a kept claim and the send.
    Trying,
    /// The pause after a try or a look that ended without a claim.
    Pausing,
    /// This claim is sent or found, and its confirmation is waited for.
    Confirming(BytesJson),
    /// A claim stage ended for good: the maker's refund is confirmed, or the claim is.
    Ending,
}

impl ClaimStage {
    /// Why no try follows a request in this state; `None` in the other states.
    pub(super) fn refusal(&self) -> Option<NoClaim> {
        match self {
            ClaimStage::Confirming(claim) => Some(NoClaim::NotConfirmed(claim.clone())),
            ClaimStage::Ending => Some(NoClaim::Finishing),
            ClaimStage::NotInStage | ClaimStage::Trying | ClaimStage::Pausing => None,
        }
    }
}

/// Why a request was answered without a claim. The moments are in seconds since the epoch.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum NoClaim {
    /// The claim was signed or built and its send failed; `kind` is the kind of the failure
    /// ([`super::claim_retry::claim_failure_kind`]).
    SendFailed { kind: String, next_try_at: u64 },
    /// The look at the maker payment had no agreed answer, and nothing was sent.
    NoAgreedAnswer { next_look_at: u64 },
    /// The state of an earlier claim could not be read, so no new one was signed.
    EarlierClaimUnread { new_claim_from: u64 },
    /// The maker's refund is seen and not confirmed; nothing was sent.
    RefundNotConfirmed { next_look_at: u64 },
    /// The maker's refund is confirmed.
    Refunded,
    /// This claim is sent and not confirmed yet.
    NotConfirmed(BytesJson),
    /// A claim stage ended and the run ends the swap.
    Finishing,
    /// No try ended within this many seconds.
    NoResultWithin(u64),
    /// The node is stopping.
    NodeStopping,
    /// The run was interrupted while the node is not stopping: its swap lock was lost.
    Interrupted,
}

impl NoClaim {
    /// The error text of `recover_funds_of_swap`; `ticker` is the coin of the maker payment.
    pub(super) fn text(&self, ticker: &str) -> String {
        match self {
            NoClaim::SendFailed { kind, next_try_at } => format!(
                "The claim of the {ticker} maker payment could not be sent: {kind}; the node keeps trying, and the \
                 next try is at {next_try_at} (seconds since the epoch)"
            ),
            NoClaim::NoAgreedAnswer { next_look_at } => format!(
                "The state of the {ticker} maker payment could not be determined, so nothing was sent; {FIX_HINT}; \
                 the node looks at the payment again at {next_look_at} (seconds since the epoch)"
            ),
            NoClaim::EarlierClaimUnread { new_claim_from } => format!(
                "The state of an earlier {ticker} claim could not be read, so no new claim was signed; the node asks \
                 about that claim again, and a new one can be signed from {new_claim_from} (seconds since the epoch) on"
            ),
            NoClaim::RefundNotConfirmed { next_look_at } => format!(
                "The maker's refund of its {ticker} payment is seen but not confirmed, so nothing was sent; the node \
                 looks at the payment again at {next_look_at} (seconds since the epoch)"
            ),
            NoClaim::Refunded => format!(
                "The maker refunded its {ticker} payment, and the refund is confirmed; the maker payment cannot be \
                 claimed"
            ),
            NoClaim::NotConfirmed(claim) => format!(
                "The {ticker} claim {claim:02x} is sent and not confirmed yet; the node waits for its confirmation"
            ),
            NoClaim::Finishing => "The swap is finishing; call recover_funds_of_swap again".to_owned(),
            NoClaim::NoResultWithin(secs) => format!(
                "The try to claim the {ticker} maker payment gave no result within {secs} s; its outcome is not known \
                 yet, and the swap goes on"
            ),
            NoClaim::NodeStopping => {
                "The node is stopping, so there is no result of a try; the swap goes on after the next start".to_owned()
            },
            NoClaim::Interrupted => "The run of the swap was interrupted, so there is no result of a try; the node \
                                     starts the swap again by itself, at its next start at the latest"
                .to_owned(),
        }
    }
}

/// The error text of `recover_funds_of_swap` with `use_recorded_tx` for a swap whose claim stage runs.
pub(super) const RECORDED_TX_IS_WITH_THE_RUN: &str =
    "use_recorded_tx is not available while the swap is running: the run handles its recorded claims itself; call \
     again without it";

/// The end of a try: the claim, or why there is none.
pub(super) type TryEnd = Result<TransactionEnum, NoClaim>;

/// What a request for a try gets at once.
pub(super) enum Asked {
    /// The run is in no claim stage.
    NotHere,
    /// The end of the try comes through this channel. A channel that closes without it counts as
    /// [`NoClaim::Interrupted`].
    Waits(oneshot::Receiver<TryEnd>),
    /// No try follows.
    Refused(NoClaim),
}

#[derive(Default)]
struct Requests {
    stage: ClaimStage,
    /// One for each caller that waits. There is none in a state other than `Trying` and `Pausing`.
    waiting: Vec<oneshot::Sender<TryEnd>>,
}

/// The state of the claim stages of one run and the callers that wait for the end of a try.
#[derive(Default)]
pub struct ClaimRequests(Mutex<Requests>);

impl ClaimRequests {
    pub(super) fn stage(&self) -> ClaimStage { lock_ignoring_poison(&self.0).stage.clone() }

    /// Asks the run for a try.
    pub(super) fn ask_for_try(&self) -> Asked {
        let mut requests = lock_ignoring_poison(&self.0);
        if let Some(refusal) = requests.stage.refusal() {
            return Asked::Refused(refusal);
        }
        if requests.stage == ClaimStage::NotInStage {
            return Asked::NotHere;
        }
        let (sender, receiver) = oneshot::channel();
        requests.waiting.push(sender);
        Asked::Waits(receiver)
    }

    /// Whether a caller waits that did not go away.
    pub(super) fn is_waited_for(&self) -> bool {
        let requests = lock_ignoring_poison(&self.0);
        requests.waiting.iter().any(|sender| !sender.is_canceled())
    }

    /// The send stage begins, with its first try.
    pub(super) fn enter_send_stage(&self) -> ClaimStageGuard<'_> {
        self.set(ClaimStage::Trying);
        ClaimStageGuard {
            requests: self,
            ended: false,
        }
    }

    /// The confirm stage begins, with the claim `claim`.
    pub(super) fn enter_confirm_stage(&self, claim: BytesJson) -> ClaimStageGuard<'_> {
        self.set(ClaimStage::Confirming(claim));
        ClaimStageGuard {
            requests: self,
            ended: false,
        }
    }

    /// The next state; the callers that wait stay.
    fn set(&self, stage: ClaimStage) { lock_ignoring_poison(&self.0).stage = stage; }

    /// The next state; the callers that wait are taken out in the same hold of the mutex and get `end`.
    fn set_and_answer(&self, stage: ClaimStage, end: TryEnd) {
        let waiting = {
            let mut requests = lock_ignoring_poison(&self.0);
            requests.stage = stage;
            std::mem::take(&mut requests.waiting)
        };
        for sender in waiting {
            // A caller that went away needs no answer.
            let _ = sender.send(end.clone());
        }
    }
}

/// Held by a claim stage while it runs. Dropped before [`ClaimStageGuard::finish`] (the node stops, the swap lock is
/// lost, a panic), it sets [`ClaimStage::NotInStage`] and tells the callers that the run was interrupted.
pub(super) struct ClaimStageGuard<'a> {
    requests: &'a ClaimRequests,
    ended: bool,
}

impl ClaimStageGuard<'_> {
    /// A pause ended. A caller that came during it is served by this try.
    pub(super) fn begin_try(&self) { self.requests.set(ClaimStage::Trying); }

    /// The try ended without a claim, and a pause follows.
    pub(super) fn pause(&self, end: NoClaim) { self.requests.set_and_answer(ClaimStage::Pausing, Err(end)); }

    /// The confirm stage waits for the claim `claim` from now on.
    pub(super) fn confirming(&self, claim: BytesJson) { self.requests.set(ClaimStage::Confirming(claim)); }

    /// The stage ends in order.
    pub(super) fn finish(&mut self, stage: ClaimStage, end: TryEnd) {
        self.ended = true;
        self.requests.set_and_answer(stage, end);
    }

    pub(super) fn is_waited_for(&self) -> bool { self.requests.is_waited_for() }
}

impl Drop for ClaimStageGuard<'_> {
    fn drop(&mut self) {
        if !self.ended {
            self.requests
                .set_and_answer(ClaimStage::NotInStage, Err(NoClaim::Interrupted));
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use coins::utxo::UtxoTx;

    /// A panic while the mutex is held poisons it. The guard that is dropped afterwards still answers the caller.
    #[test]
    fn a_poisoned_mutex_does_not_stop_the_guard() {
        let requests = ClaimRequests::default();
        let guard = requests.enter_send_stage();
        let Asked::Waits(mut answer) = requests.ask_for_try() else {
            panic!("the stage tries");
        };
        let held = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = requests.0.lock().unwrap();
            panic!("a panic with the mutex held");
        }));
        assert!(held.is_err() && requests.0.is_poisoned());
        drop(guard);
        assert!(matches!(answer.try_recv(), Ok(Some(Err(NoClaim::Interrupted)))));
        assert_eq!(requests.stage(), ClaimStage::NotInStage);
    }

    /// The stage and its callers on two threads: the stage goes from pause to try and back as fast as it can, and each
    /// of a thousand requests is answered once, whatever it meets.
    #[test]
    fn a_thousand_requests_from_another_thread_are_answered() {
        let requests = std::sync::Arc::new(ClaimRequests::default());
        let asked = requests.clone();
        // The stage runs before the first request.
        let mut guard = requests.enter_send_stage();
        let callers = std::thread::spawn(move || {
            for number in 0..1_000 {
                let Asked::Waits(answer) = asked.ask_for_try() else {
                    panic!("request {number}: the stage runs");
                };
                let end = common::block_on(answer).expect("the stage answers");
                assert!(matches!(end, Err(NoClaim::NoAgreedAnswer { .. })));
            }
        });
        let mut tries = 0;
        while !callers.is_finished() {
            tries += 1;
            guard.pause(NoClaim::NoAgreedAnswer { next_look_at: tries });
            guard.begin_try();
        }
        callers.join().unwrap();
        guard.finish(ClaimStage::Ending, Ok(UtxoTx::default().into()));
        assert!(matches!(requests.ask_for_try(), Asked::Refused(NoClaim::Finishing)));
    }
}
