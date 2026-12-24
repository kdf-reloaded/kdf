//! The scope of a refund that may be sent on one host's answer (CRD ch.51 §51.6M, status note "A refund sent on one
//! host's answer").
//!
//! A refund attempt of a legacy swap runs its reads inside a relaxing scope ([`OneHostScope::relaxing`] and
//! [`within`]). Inside it, an agreeing read under a `TwoNodes` or an `Insufficient` policy that got exactly one
//! answer, with no answer against it, takes that answer when its call site marks the answer as one that leads toward
//! the send of the refund (see [`crate::swap_evidence::agree_toward_send`]). Every other read, and every read outside
//! the scope, decides as before. The scope counts the reads that took a single answer. A read in it that got exactly
//! one answer, with no answer against it, whose answer does not lead toward the send stays undetermined; the scope
//! notes it ([`OneHostScope::one_answer_not_toward_send`]), so a refund step can tell a refund gate that one host
//! answers with "not yet".
//!
//! A watching scope ([`OneHostScope::watching`]) relaxes nothing: it only notes the reasons of the reads that ended
//! undetermined, so a swap run can tell whether its refund step waited only for too few answers.
//!
//! The scope is a thread-local slot that is set around each poll of the scoped future and restored to its previous
//! value after the poll. It follows the future from thread to thread and needs no runtime, so it works in a browser
//! build as well. A task spawned from the scoped future does not see it.
//!
//! Warning: because the scope is thread-local and set per poll, no in-flight deduplication and no cache of agreement
//! results may ever be shared across tasks. Otherwise a result read under the relaxed rule could reach a waiter that
//! needs the normal rule.

use crate::swap_evidence::UndeterminedReason;
use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

/// The scope of one refund attempt, or of the reads of one refund step.
#[derive(Debug, Default)]
pub struct OneHostScope {
    relaxes: bool,
    single_answers: AtomicUsize,
    /// One bit per [`UndeterminedReason`] noted since the last [`OneHostScope::clear_reasons`].
    reasons: AtomicU8,
    /// Whether a read since the last [`OneHostScope::clear_reasons`] got exactly one answer, with no answer against
    /// it, that does not lead toward the send.
    single_not_toward_send: AtomicBool,
}

impl OneHostScope {
    /// A scope in which a read toward the send may take a single answer.
    pub fn relaxing() -> Arc<Self> {
        Arc::new(OneHostScope {
            relaxes: true,
            ..OneHostScope::default()
        })
    }

    /// A scope that relaxes nothing and only notes why its reads ended undetermined.
    pub fn watching() -> Arc<Self> { Arc::new(OneHostScope::default()) }

    /// How many reads inside the scope took a single answer.
    pub fn single_answers(&self) -> usize { self.single_answers.load(Ordering::SeqCst) }

    /// Forgets the reasons noted so far, and the single answers that did not lead toward the send.
    pub fn clear_reasons(&self) {
        self.reasons.store(0, Ordering::SeqCst);
        self.single_not_toward_send.store(false, Ordering::SeqCst);
    }

    /// Whether a read of this relaxing scope since the last [`OneHostScope::clear_reasons`] got exactly one answer,
    /// with no answer against it, whose answer does not lead toward the send (a refund gate's "not yet"). Such a read
    /// stays undetermined; a watching scope never notes it.
    pub fn one_answer_not_toward_send(&self) -> bool { self.single_not_toward_send.load(Ordering::SeqCst) }

    /// Whether at least one read ended undetermined since the last [`OneHostScope::clear_reasons`], and every such
    /// read ended so because too few nodes answered.
    pub fn only_too_few_answers(&self) -> bool {
        self.reasons.load(Ordering::SeqCst) == reason_bit(UndeterminedReason::TooFewAnswers)
    }
}

fn reason_bit(reason: UndeterminedReason) -> u8 {
    match reason {
        UndeterminedReason::Disagree => 1,
        UndeterminedReason::TooFewAnswers => 2,
        UndeterminedReason::TrustedNodeSilent => 4,
        UndeterminedReason::TipGap => 8,
    }
}

thread_local! {
    static SCOPED: RefCell<Option<Arc<OneHostScope>>> = const { RefCell::new(None) };
}

/// A future that runs with a scope set (see [`within`]).
pub struct Scoped<F> {
    scope: Arc<OneHostScope>,
    inner: Pin<Box<F>>,
}

/// Runs `fut` with `scope` set: the reads that `fut` polls on its own see it.
pub fn within<F: Future>(scope: Arc<OneHostScope>, fut: F) -> Scoped<F> {
    Scoped {
        scope,
        inner: Box::pin(fut),
    }
}

/// Puts back the scope that was set before a poll, also when the poll unwinds.
struct Restore(Option<Arc<OneHostScope>>);

impl Drop for Restore {
    fn drop(&mut self) {
        let previous = self.0.take();
        SCOPED.with(|slot| *slot.borrow_mut() = previous);
    }
}

impl<F: Future> Future for Scoped<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let this = self.get_mut();
        let previous = SCOPED.with(|slot| slot.borrow_mut().replace(this.scope.clone()));
        let _restore = Restore(previous);
        this.inner.as_mut().poll(cx)
    }
}

fn scoped() -> Option<Arc<OneHostScope>> { SCOPED.with(|slot| slot.borrow().clone()) }

/// Whether the scope set now is a relaxing one.
pub fn relaxes() -> bool { scoped().is_some_and(|scope| scope.relaxes) }

/// Notes in the scope set now that a read took a single answer.
pub(crate) fn note_single_answer() {
    if let Some(scope) = scoped() {
        scope.single_answers.fetch_add(1, Ordering::SeqCst);
    }
}

/// Notes in the scope set now that a read got exactly one answer, with no answer against it, that does not lead
/// toward the send.
pub(crate) fn note_single_not_toward_send() {
    if let Some(scope) = scoped() {
        scope.single_not_toward_send.store(true, Ordering::SeqCst);
    }
}

/// Notes in the scope set now that a read ended undetermined for `reason`.
pub fn note_undetermined(reason: UndeterminedReason) {
    if let Some(scope) = scoped() {
        scope.reasons.fetch_or(reason_bit(reason), Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use futures::future::poll_fn;

    #[test]
    fn the_scope_is_seen_only_inside_and_restored_after_each_poll() {
        assert!(!relaxes());
        let outer = OneHostScope::watching();
        let inner = OneHostScope::relaxing();
        let seen = block_on(within(outer.clone(), async move {
            let before = relaxes();
            let during = within(inner, async { relaxes() }).await;
            let after = relaxes();
            (before, during, after)
        }));
        assert_eq!(seen, (false, true, false));
        assert!(!relaxes());
    }

    #[test]
    fn a_pending_poll_leaves_the_previous_scope_in_place() {
        let mut polled = 0;
        let mut waiting = Box::pin(within(
            OneHostScope::relaxing(),
            poll_fn(move |_| {
                polled += 1;
                if polled < 2 {
                    Poll::Pending
                } else {
                    Poll::Ready(relaxes())
                }
            }),
        ));
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        assert!(!relaxes());
        assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Ready(true));
        assert!(!relaxes());
    }

    #[test]
    fn the_reasons_tell_a_wait_for_too_few_answers_only() {
        let scope = OneHostScope::watching();
        block_on(within(scope.clone(), async {
            note_undetermined(UndeterminedReason::TooFewAnswers);
        }));
        assert!(scope.only_too_few_answers());
        block_on(within(scope.clone(), async {
            note_undetermined(UndeterminedReason::Disagree);
        }));
        assert!(!scope.only_too_few_answers());
        scope.clear_reasons();
        assert!(!scope.only_too_few_answers());
    }
}
