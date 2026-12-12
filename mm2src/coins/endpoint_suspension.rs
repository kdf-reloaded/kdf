//! # Purpose
//!
//! The suspension backoff shared by the Electrum pool and the lightwalletd backend (CRD ch.38 R38.6.4d item 1,
//! ch.39 R39.11.31): a server that keeps failing stays out of the way for a growing time, and one answer from it
//! brings it back at once.
//!
//! # Public exports
//!
//! - [`Suspension`] — the state of one server.
//! - [`SUSPENSION_BASE`] / [`SUSPENSION_CAP`] — the schedule both backends use: 20 s, doubling, up to 12 hours. The
//!   Electrum pool gives the base as the cap for a suspension that starts while fewer than three of its usable
//!   servers are free of a hold, so that such a suspension is not a doubled one.
//!
//! # Invariants
//!
//! - The state is a pure function of the failures it has seen and of the times they happened, so the cap is tested
//!   by feeding it timestamps instead of waiting.
//! - Nothing here knows what a failure is. The caller decides which failures suspend (a transport-level failure)
//!   and which never do (a service-level answer).

use std::time::Duration;

/// The first suspension of a server.
pub const SUSPENSION_BASE: Duration = Duration::from_secs(20);

/// The longest suspension of a server.
pub const SUSPENSION_CAP: Duration = Duration::from_secs(12 * 60 * 60);

/// The time a failing server stays suspended.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Suspension {
    /// Disconnections and failed attempts since the last successful answer.
    failures: u32,
    /// The time (seconds since the epoch) the suspension lapses.
    until: f64,
}

impl Suspension {
    /// Records a failed attempt at `now` and returns the length of the suspension in seconds: `base` for the
    /// first failure, doubled by each further one, never more than `cap`.
    pub(crate) fn on_failure(&mut self, now: f64, base: Duration, cap: Duration) -> f64 {
        let doubled = base.as_secs_f64() * 2f64.powi(self.failures.min(60) as i32);
        let secs = doubled.min(cap.as_secs_f64());
        self.failures = self.failures.saturating_add(1);
        self.until = now + secs;
        secs
    }

    /// A successful answer resets the server: its next suspension is the base one again.
    pub(crate) fn on_success(&mut self) { *self = Suspension::default(); }

    /// Ends the running suspension and keeps the count of failures, so that the next failure doubles from it. The
    /// Electrum pool calls it when it establishes a connection to the server: a connected server is not suspended, and
    /// the establishment does not start its count of failures in a row over (CRD ch.38, status note of 2026-12-12
    /// before R38.6.4g, items (a) and (g)). The lightwalletd backend does not call it.
    pub(crate) fn lift(&mut self) { self.until = 0.; }

    pub(crate) fn is_suspended(&self, now: f64) -> bool { now < self.until }

    /// The time (seconds since the epoch) the suspension lapses.
    #[cfg(test)]
    pub(crate) fn until(&self) -> f64 { self.until }

    /// Disconnections and failed attempts since the last successful answer (for the Electrum pool: since its count of
    /// failures in a row last started over, CRD ch.38 status note of 2026-12-12 before R38.6.4g).
    pub(crate) fn failures(&self) -> u32 { self.failures }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles_from_the_base_up_to_the_cap_and_resets_on_success() {
        let mut suspension = Suspension::default();
        assert!(!suspension.is_suspended(0.));
        assert_eq!(suspension.on_failure(0., SUSPENSION_BASE, SUSPENSION_CAP), 20.);
        assert_eq!(suspension.on_failure(0., SUSPENSION_BASE, SUSPENSION_CAP), 40.);
        assert!(suspension.is_suspended(39.5));
        assert!(!suspension.is_suspended(40.));
        for _ in 0..40 {
            suspension.on_failure(0., SUSPENSION_BASE, SUSPENSION_CAP);
        }
        assert_eq!(
            suspension.on_failure(0., SUSPENSION_BASE, SUSPENSION_CAP) as u64,
            12 * 3600
        );
        suspension.on_success();
        assert!(!suspension.is_suspended(0.));
        assert_eq!(suspension.on_failure(0., SUSPENSION_BASE, SUSPENSION_CAP), 20.);
    }

    /// CRD ch.38 T38.6.4.16 (i): the suspension the lightwalletd backend uses (ch.39 R39.11.31) is unchanged by the
    /// reconnect pacing of the Electrum pool: 20 s doubling with each failure up to 12 hours, and one success brings
    /// the next suspension back to 20 s at once.
    #[test]
    fn t38_6_4_16_i_the_lightwalletd_suspension_is_unchanged() {
        let mut suspension = Suspension::default();
        let lengths: Vec<u64> = (0..13)
            .map(|_| suspension.on_failure(1_000., SUSPENSION_BASE, SUSPENSION_CAP) as u64)
            .collect();
        assert_eq!(lengths, [
            20, 40, 80, 160, 320, 640, 1_280, 2_560, 5_120, 10_240, 20_480, 40_960, 43_200
        ]);
        assert_eq!(suspension.failures(), 13);
        assert!(suspension.is_suspended(1_000. + 43_199.));
        suspension.on_success();
        assert_eq!(suspension.failures(), 0);
        assert!(!suspension.is_suspended(1_001.));
        assert_eq!(suspension.on_failure(2_000., SUSPENSION_BASE, SUSPENSION_CAP), 20.);
        assert!(suspension.is_suspended(2_019.9) && !suspension.is_suspended(2_020.));
    }

    /// Lifting a suspension ends it at once and keeps the count, so that the next failure doubles from the kept count.
    #[test]
    fn lifting_ends_the_suspension_and_keeps_the_count() {
        let mut suspension = Suspension::default();
        suspension.on_failure(1_000., SUSPENSION_BASE, SUSPENSION_CAP);
        assert_eq!(suspension.on_failure(1_000., SUSPENSION_BASE, SUSPENSION_CAP), 40.);
        assert!(suspension.is_suspended(1_001.));
        suspension.lift();
        assert!(!suspension.is_suspended(1_001.));
        assert_eq!(suspension.failures(), 2);
        assert_eq!(suspension.on_failure(1_002., SUSPENSION_BASE, SUSPENSION_CAP), 80.);
        assert_eq!(suspension.failures(), 3);
        assert!(suspension.is_suspended(1_081.9) && !suspension.is_suspended(1_082.));
    }
}
