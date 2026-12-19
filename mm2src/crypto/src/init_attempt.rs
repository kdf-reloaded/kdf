//! The state of a context that one initialisation attempt at a time fills: the hardware-wallet context and the
//! MetaMask session (CRD ch.55, status note of 2026-12-18 after R55.11.8; ch.47, status note of 2026-12-18 after
//! R47.4.3).
//!
//! An attempt is named by the id of the RPC task that runs it. It marks the context as initialising for itself
//! ([`InitCell::begin`]), makes it ready only while the context is still marked as its own
//! ([`InitAttempt::complete`]), and returns it to not-initialised when it ends in any other way (the guard is
//! dropped) or when a cancel abandons it ([`InitCell::abandon`]). Neither of the last two ever touches the context
//! of another attempt.

use parking_lot::RwLock;

/// The id of an initialisation attempt: the id of the RPC task that runs it. Task ids are unique within a process.
pub type InitAttemptId = u64;

/// Another attempt is initialising the context.
#[derive(Debug, PartialEq)]
pub struct InitializingAlready;

/// The attempt no longer owns the context: a cancel abandoned it, so it must not make the context ready.
#[derive(Debug, PartialEq)]
pub struct InitAttemptAbandoned;

enum InitState<T> {
    NotInitialized,
    Initializing {
        attempt: InitAttemptId,
    },
    Ready {
        value: T,
        /// The attempt that made the context ready; `None` for a context installed without an attempt.
        attempt: Option<InitAttemptId>,
    },
}

/// A context that initialisation attempts fill, one at a time.
pub(crate) struct InitCell<T> {
    state: RwLock<InitState<T>>,
}

impl<T: Clone> InitCell<T> {
    pub(crate) fn new() -> Self {
        InitCell {
            state: RwLock::new(InitState::NotInitialized),
        }
    }

    /// The ready context, if there is one.
    pub(crate) fn ready(&self) -> Option<T> {
        match &*self.state.read() {
            InitState::Ready { value, .. } => Some(value.clone()),
            InitState::NotInitialized | InitState::Initializing { .. } => None,
        }
    }

    /// Begins the attempt `attempt`: the context is marked as initialising for it. A ready context is replaced from
    /// then on.
    ///
    /// # Errors
    ///
    /// [`InitializingAlready`] while another attempt is initialising; nothing changes.
    pub(crate) fn begin(&self, attempt: InitAttemptId) -> Result<InitAttempt<'_, T>, InitializingAlready> {
        let mut state = self.state.write();
        if let InitState::Initializing { .. } = &*state {
            return Err(InitializingAlready);
        }
        *state = InitState::Initializing { attempt };
        Ok(InitAttempt {
            cell: self,
            attempt,
            completed: false,
        })
    }

    /// Returns the context to not-initialised if it is initialising for `attempt`, or was made ready by it. A cancel
    /// handler calls it for the attempt of the task it cancelled. A context of another attempt, or one installed
    /// without an attempt, stays as it is.
    pub(crate) fn abandon(&self, attempt: InitAttemptId) {
        let mut state = self.state.write();
        let own = match &*state {
            InitState::Initializing { attempt: current } => *current == attempt,
            InitState::Ready {
                attempt: Some(current), ..
            } => *current == attempt,
            InitState::NotInitialized | InitState::Ready { attempt: None, .. } => false,
        };
        if own {
            *state = InitState::NotInitialized;
        }
    }

    /// Returns the context to not-initialised, whatever its state.
    #[cfg(any(test, feature = "test-helpers"))]
    pub(crate) fn reset(&self) { *self.state.write() = InitState::NotInitialized; }

    /// Makes `value` the ready context without an attempt.
    #[cfg(any(test, feature = "test-helpers"))]
    pub(crate) fn install_ready(&self, value: T) { *self.state.write() = InitState::Ready { value, attempt: None }; }
}

impl<T> InitCell<T> {
    /// The end of an attempt that did not complete: back to not-initialised only while it is still initialising for
    /// `attempt`.
    fn end_unfinished(&self, attempt: InitAttemptId) {
        let mut state = self.state.write();
        if let InitState::Initializing { attempt: current } = &*state {
            if *current == attempt {
                *state = InitState::NotInitialized;
            }
        }
    }
}

/// A running initialisation attempt. Dropped without [`InitAttempt::complete`] (an error, a panic, a dropped future),
/// it returns the context to not-initialised, but only while the context is still initialising for this attempt.
#[must_use = "an attempt that is dropped at once returns the context to not-initialised"]
pub struct InitAttempt<'a, T> {
    cell: &'a InitCell<T>,
    attempt: InitAttemptId,
    completed: bool,
}

impl<T: Clone> InitAttempt<'_, T> {
    /// The id of this attempt.
    pub fn id(&self) -> InitAttemptId { self.attempt }

    /// Makes `value` the ready context, only while the context is still initialising for this attempt.
    ///
    /// # Errors
    ///
    /// [`InitAttemptAbandoned`] if a cancel abandoned the attempt; the context is not touched.
    pub fn complete(mut self, value: T) -> Result<(), InitAttemptAbandoned> {
        self.completed = true;
        let mut state = self.cell.state.write();
        match &*state {
            InitState::Initializing { attempt } if *attempt == self.attempt => {
                *state = InitState::Ready {
                    value,
                    attempt: Some(self.attempt),
                };
                Ok(())
            },
            InitState::NotInitialized | InitState::Initializing { .. } | InitState::Ready { .. } => {
                Err(InitAttemptAbandoned)
            },
        }
    }
}

impl<T> Drop for InitAttempt<'_, T> {
    fn drop(&mut self) {
        if !self.completed {
            self.cell.end_unfinished(self.attempt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;

    fn cell() -> InitCell<&'static str> { InitCell::new() }

    fn assert_initializing(cell: &InitCell<&'static str>) {
        assert_eq!(cell.ready(), None);
        assert!(
            matches!(cell.begin(u64::MAX), Err(InitializingAlready)),
            "the context is initialising"
        );
    }

    fn assert_not_initialized(cell: &InitCell<&'static str>) {
        assert_eq!(cell.ready(), None);
        let probe = cell.begin(u64::MAX).expect("a new attempt begins");
        // The probe is dropped unfinished, which returns the context to not-initialised again.
        drop(probe);
        assert_eq!(cell.ready(), None);
    }

    /// Item 2 and item 3: an attempt begins, initialises and makes the context ready.
    #[test]
    fn an_attempt_begins_and_completes() {
        let cell = cell();
        let attempt = cell.begin(1).unwrap();
        assert_eq!(attempt.id(), 1);
        assert_initializing(&cell);
        attempt.complete("one").unwrap();
        assert_eq!(cell.ready(), Some("one"));
    }

    /// Item 2: a second attempt is refused while one is initialising, and the first one goes on.
    #[test]
    fn a_begin_while_another_attempt_initialises_is_refused() {
        let cell = cell();
        let first = cell.begin(1).unwrap();
        assert!(matches!(cell.begin(2), Err(InitializingAlready)));
        first.complete("one").unwrap();
        assert_eq!(cell.ready(), Some("one"));
    }

    /// Item 2: a ready context is replaced from the begin of a new attempt on.
    #[test]
    fn a_begin_replaces_a_ready_context() {
        let cell = cell();
        cell.install_ready("old");
        let attempt = cell.begin(1).unwrap();
        assert_eq!(cell.ready(), None);
        attempt.complete("new").unwrap();
        assert_eq!(cell.ready(), Some("new"));
    }

    /// T55.24 (b): an attempt that fails (its guard is dropped) returns the context to not-initialised, also after
    /// it replaced a ready one; a following attempt begins.
    #[test]
    fn t55_24_b_a_failed_attempt_returns_to_not_initialised() {
        for with_ready in [false, true] {
            let cell = cell();
            if with_ready {
                cell.install_ready("old");
            }
            let attempt = cell.begin(1).unwrap();
            drop(attempt);
            assert_not_initialized(&cell);
        }
    }

    /// T55.24 (b): a panic inside the attempt returns the context to not-initialised.
    #[test]
    fn t55_24_b_a_panic_returns_to_not_initialised() {
        let cell = cell();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _attempt = cell.begin(1).unwrap();
            panic!("the attempt fails");
        }));
        assert!(result.is_err());
        assert_not_initialized(&cell);
    }

    /// T55.24 (b): a future that holds an attempt and is dropped before it completes returns the context to
    /// not-initialised.
    #[test]
    fn t55_24_b_a_dropped_future_returns_to_not_initialised() {
        let cell = cell();
        let (device_tx, device_rx) = futures::channel::oneshot::channel::<&'static str>();
        let mut fut = Box::pin(async {
            let attempt = cell.begin(1).unwrap();
            let value = device_rx.await.unwrap();
            attempt.complete(value).unwrap();
        });
        assert!(
            fut.as_mut().now_or_never().is_none(),
            "the attempt waits for its device"
        );
        assert_initializing(&cell);
        drop(fut);
        assert_not_initialized(&cell);
        drop(device_tx);
    }

    /// T55.24 (c): an abandon of an attempt that is initialising returns the context to not-initialised at once.
    #[test]
    fn t55_24_c_an_abandon_of_an_initialising_attempt_resets() {
        let cell = cell();
        cell.install_ready("old");
        let attempt = cell.begin(1).unwrap();
        cell.abandon(1);
        assert_not_initialized(&cell);
        drop(attempt);
        assert_not_initialized(&cell);
    }

    /// T55.24 (a), the state side: an abandon of an attempt that has not begun changes nothing, so a ready context, a
    /// not-initialised one and another attempt that initialises all stay.
    #[test]
    fn t55_24_a_an_abandon_of_an_attempt_that_has_not_begun_changes_nothing() {
        let cell = cell();
        cell.install_ready("old");
        cell.abandon(7);
        assert_eq!(cell.ready(), Some("old"));

        let ready_by_attempt = cell.begin(1).unwrap();
        ready_by_attempt.complete("one").unwrap();
        cell.abandon(7);
        assert_eq!(cell.ready(), Some("one"));

        let other = cell.begin(2).unwrap();
        cell.abandon(7);
        assert_initializing(&cell);
        drop(other);

        cell.abandon(7);
        assert_not_initialized(&cell);
    }

    /// T55.24 (d): the end of an old attempt after a newer one began leaves the newer one as it is, initialising or
    /// ready.
    #[test]
    fn t55_24_d_an_old_attempt_ending_late_leaves_the_newer_one() {
        for newer_completes in [false, true] {
            let cell = cell();
            let old = cell.begin(1).unwrap();
            cell.abandon(1);
            let newer = cell.begin(2).unwrap();
            if newer_completes {
                newer.complete("two").unwrap();
                drop(old);
                assert_eq!(cell.ready(), Some("two"));
            } else {
                drop(old);
                assert_initializing(&cell);
                newer.complete("two").unwrap();
                assert_eq!(cell.ready(), Some("two"));
            }
        }
    }

    /// T55.24 (d): an attempt reset by a cancel never makes its context ready, also when a newer attempt began in
    /// between; the newer one stays as it is.
    #[test]
    fn t55_24_d_an_abandoned_attempt_never_completes() {
        let cell = cell();
        let old = cell.begin(1).unwrap();
        cell.abandon(1);
        assert_eq!(old.complete("one"), Err(InitAttemptAbandoned));
        assert_not_initialized(&cell);

        let old = cell.begin(1).unwrap();
        cell.abandon(1);
        let newer = cell.begin(2).unwrap();
        assert_eq!(old.complete("one"), Err(InitAttemptAbandoned));
        assert_initializing(&cell);
        newer.complete("two").unwrap();

        let old = cell.begin(3).unwrap();
        cell.abandon(3);
        cell.install_ready("installed");
        assert_eq!(old.complete("three"), Err(InitAttemptAbandoned));
        assert_eq!(cell.ready(), Some("installed"));
    }

    /// Item 5: a cancel that succeeds after the attempt completed, before the task's result was recorded, still
    /// returns the context of that attempt to not-initialised; a ready context of another attempt or one installed
    /// without an attempt stays.
    #[test]
    fn an_abandon_resets_the_ready_context_of_its_own_attempt_only() {
        let cell = cell();
        cell.begin(1).unwrap().complete("one").unwrap();
        cell.abandon(2);
        assert_eq!(cell.ready(), Some("one"));
        cell.abandon(1);
        assert_not_initialized(&cell);

        cell.install_ready("installed");
        cell.abandon(1);
        assert_eq!(cell.ready(), Some("installed"));
    }
}
