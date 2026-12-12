//! Pacing of the reconnects to a failing relay (chapter 22 §22.5.2, status note of 2026-12-12).
//!
//! [`RelayPacing`] counts the relay's failures in a row, gives the wait before the next connect attempt, and decides
//! the level and text of the log lines of the reconnect path. It reads no clock: every call takes the present time
//! as a [`Duration`] since an origin of the caller's choice, so it can be tested on its figures alone.

use std::time::Duration;

/// The figures of the reconnect pacing, in one place so that a test can run the inbound loop with scaled values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PacingTimings {
    /// The wait after the first failure of a row; it doubles with each further failure.
    pub(crate) first_wait: Duration,
    /// The longest wait before an attempt.
    pub(crate) max_wait: Duration,
    /// How long a connection must have been open for its loss to start a new row.
    pub(crate) settled: Duration,
    /// The shortest time between the first and the second "keeps failing" line of a row; it doubles after each line.
    pub(crate) warn_first_wait: Duration,
    /// The cap of that doubling time.
    pub(crate) warn_max_wait: Duration,
}

/// The production figures: 1 s, 60 s, 30 s, 300 s and 3600 s.
pub(crate) const RELAY_PACING: PacingTimings = PacingTimings {
    first_wait: Duration::from_secs(1),
    max_wait: Duration::from_secs(60),
    settled: Duration::from_secs(30),
    warn_first_wait: Duration::from_secs(300),
    warn_max_wait: Duration::from_secs(3600),
};

/// From this failure of a row on, the lines of the reconnect path are written at debug level and the
/// "keeps failing" line is written instead.
const QUIET_FROM_FAILURE: u32 = 3;

/// A connection opened after at least this many failures in a row gets the "restored after" line once it has been
/// open for [`PacingTimings::settled`].
const RESTORED_LINE_FROM_FAILURES: u32 = 2;

/// `first * 2^doublings`, capped at `max`.
fn doubled(first: Duration, max: Duration, doublings: u32) -> Duration {
    1u32.checked_shl(doublings)
        .and_then(|factor| first.checked_mul(factor))
        .map_or(max, |wait| wait.min(max))
}

impl PacingTimings {
    /// The wait before the attempt that follows the `failures`-th failure of a row (counted from 1).
    pub(crate) fn wait_after(&self, failures: u32) -> Duration {
        doubled(self.first_wait, self.max_wait, failures.saturating_sub(1))
    }

    /// The shortest time after the `lines`-th "keeps failing" line of a row (counted from 1) before the next one.
    fn warn_wait_after(&self, lines: u32) -> Duration {
        doubled(self.warn_first_wait, self.warn_max_wait, lines.saturating_sub(1))
    }
}

/// The level of a log line of the reconnect path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineLevel {
    Debug,
    Info,
    Warn,
}

/// A log line of the reconnect path, decided but not yet written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LogLine {
    pub(crate) level: LineLevel,
    pub(crate) text: String,
}

impl LogLine {
    fn new(level: LineLevel, text: String) -> Self { LogLine { level, text } }

    /// Writes the line to the node log at its level.
    pub(crate) fn write(&self) {
        match self.level {
            LineLevel::Debug => common::log::debug!("{}", self.text),
            LineLevel::Info => common::log::info!("{}", self.text),
            LineLevel::Warn => common::log::warn!("{}", self.text),
        }
    }
}

/// The pacing state of the relay connection.
pub(crate) struct RelayPacing {
    timings: PacingTimings,
    /// The relay's failures in a row: lost connections and failed connect attempts.
    failures: u32,
    /// When the present connection (or, between a loss and the next opened connection, the last one) was opened.
    opened_at: Duration,
    /// Whether the present connection still owes the "restored after" line.
    restored_line_due: bool,
    /// The "keeps failing" lines written in this row.
    warn_lines: u32,
    /// When the last "keeps failing" line of this row was written.
    last_warn_at: Option<Duration>,
}

impl RelayPacing {
    /// The state for a connection opened at `now` with no failure before it.
    pub(crate) fn new(timings: PacingTimings, now: Duration) -> Self {
        RelayPacing {
            timings,
            failures: 0,
            opened_at: now,
            restored_line_due: false,
            warn_lines: 0,
            last_warn_at: None,
        }
    }

    /// The relay's failures in a row.
    #[cfg(test)]
    pub(crate) fn failures(&self) -> u32 { self.failures }

    /// The wait before the next connect attempt.
    pub(crate) fn wait(&self) -> Duration { self.timings.wait_after(self.failures) }

    fn quiet(&self) -> bool { self.failures >= QUIET_FROM_FAILURE }

    /// The level of the line of a failed re-subscription after a connection was opened.
    pub(crate) fn resubscribe_failure_level(&self) -> LineLevel {
        if self.quiet() {
            LineLevel::Debug
        } else {
            LineLevel::Warn
        }
    }

    /// The present connection was lost at `now`, for `reason`. A connection that had been open for
    /// [`PacingTimings::settled`] starts a new row first. Returns the lines to write.
    pub(crate) fn lost(&mut self, now: Duration, reason: &str) -> Vec<LogLine> {
        let age = now.saturating_sub(self.opened_at);
        self.restored_line_due = false;
        if age >= self.timings.settled {
            self.start_over();
        }
        self.fail(
            now,
            format!("walletconnect: relay connection lost ({reason}), reconnecting"),
            format!("connection lost after {} s: {reason}", age.as_secs()),
        )
    }

    /// Connect attempt number `attempt` (counted from 1 after each loss) failed at `now` with `error`. Returns the
    /// lines to write.
    pub(crate) fn attempt_failed(&mut self, now: Duration, attempt: u32, error: &str) -> Vec<LogLine> {
        self.fail(
            now,
            format!("walletconnect: relay reconnect attempt {attempt} failed: {error}"),
            error.to_string(),
        )
    }

    /// Counts one failure; `line` is the line of the failure itself, `failure` its description for the
    /// "keeps failing" line.
    fn fail(&mut self, now: Duration, line: String, failure: String) -> Vec<LogLine> {
        self.failures = self.failures.saturating_add(1);
        let level = if self.quiet() {
            LineLevel::Debug
        } else {
            LineLevel::Warn
        };
        let mut lines = vec![LogLine::new(level, line)];
        if self.quiet() && self.warn_due(now) {
            lines.push(LogLine::new(
                LineLevel::Warn,
                format!(
                    "walletconnect: the relay keeps failing: {} failures in a row (last: {failure})",
                    self.failures
                ),
            ));
            self.warn_lines = self.warn_lines.saturating_add(1);
            self.last_warn_at = Some(now);
        }
        lines
    }

    fn warn_due(&self, now: Duration) -> bool {
        match self.last_warn_at {
            None => true,
            Some(last) => now.saturating_sub(last) >= self.timings.warn_wait_after(self.warn_lines),
        }
    }

    fn start_over(&mut self) {
        self.failures = 0;
        self.warn_lines = 0;
        self.last_warn_at = None;
    }

    /// Connect attempt number `attempt` opened a connection at `now`. The count stays as it is. Returns the line of
    /// the restored connection.
    pub(crate) fn opened(&mut self, now: Duration, attempt: u32) -> LogLine {
        self.opened_at = now;
        self.restored_line_due = self.failures >= RESTORED_LINE_FROM_FAILURES;
        let level = if self.quiet() {
            LineLevel::Debug
        } else {
            LineLevel::Info
        };
        LogLine::new(
            level,
            format!("walletconnect: relay connection restored (attempt {attempt})"),
        )
    }

    /// When the "restored after" line of the present connection is due, if it owes one.
    pub(crate) fn restored_line_at(&self) -> Option<Duration> {
        self.restored_line_due
            .then(|| self.opened_at.saturating_add(self.timings.settled))
    }

    /// The "restored after" line, once, when it is due at `now` and the present connection still owes it.
    pub(crate) fn settled(&mut self, now: Duration) -> Option<LogLine> {
        if now < self.restored_line_at()? {
            return None;
        }
        self.restored_line_due = false;
        Some(LogLine::new(
            LineLevel::Info,
            format!(
                "walletconnect: relay connection restored after {} failures",
                self.failures
            ),
        ))
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    fn s(secs: u64) -> Duration { Duration::from_secs(secs) }

    fn levels(lines: &[LogLine]) -> Vec<LineLevel> { lines.iter().map(|line| line.level).collect() }

    #[test]
    fn production_figures_are_pinned() {
        assert_eq!(RELAY_PACING.first_wait, s(1));
        assert_eq!(RELAY_PACING.max_wait, s(60));
        assert_eq!(RELAY_PACING.settled, s(30));
        assert_eq!(RELAY_PACING.warn_first_wait, s(300));
        assert_eq!(RELAY_PACING.warn_max_wait, s(3600));
    }

    #[test]
    fn warn_waits_double_from_300_s_up_to_3600_s() {
        let waits: Vec<u64> = (1..=7)
            .map(|lines| RELAY_PACING.warn_wait_after(lines).as_secs())
            .collect();
        assert_eq!(waits, [300, 600, 1200, 2400, 3600, 3600, 3600]);
        assert_eq!(RELAY_PACING.warn_wait_after(u32::MAX), s(3600));
    }

    #[test]
    fn opened_connections_alone_do_not_start_the_row_over() {
        let mut pacing = RelayPacing::new(RELAY_PACING, s(0));
        let mut now = s(0);
        let mut waits = Vec::new();
        for _ in 0..9 {
            pacing.lost(now, "closed");
            let wait = pacing.wait();
            waits.push(wait.as_secs());
            now += wait;
            pacing.opened(now, 1);
        }
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
        assert_eq!(pacing.failures(), 9);
    }

    #[test]
    fn failed_attempts_and_early_losses_count_into_one_row() {
        let mut pacing = RelayPacing::new(RELAY_PACING, s(0));
        pacing.lost(s(0), "closed");
        pacing.attempt_failed(s(1), 1, "refused");
        pacing.opened(s(3), 2);
        pacing.lost(s(32), "closed"); // open for 29 s: still the same row
        assert_eq!(pacing.failures(), 3);
        assert_eq!(pacing.wait(), s(4));
    }

    #[test]
    fn a_loss_after_30_s_open_starts_a_new_row() {
        let mut pacing = RelayPacing::new(RELAY_PACING, s(0));
        for i in 0..5 {
            pacing.attempt_failed(s(i), 1, "refused");
        }
        pacing.opened(s(10), 6);
        let lines = pacing.lost(s(40), "closed by the relay");
        assert_eq!(pacing.failures(), 1);
        assert_eq!(pacing.wait(), s(1));
        assert_eq!(lines, [LogLine::new(
            LineLevel::Warn,
            "walletconnect: relay connection lost (closed by the relay), reconnecting".to_string()
        )]);
    }

    #[test]
    fn the_first_two_failures_keep_their_lines_then_debug_and_one_warn() {
        let mut pacing = RelayPacing::new(RELAY_PACING, s(0));
        let first = pacing.lost(s(0), "closed");
        assert_eq!(first, [LogLine::new(
            LineLevel::Warn,
            "walletconnect: relay connection lost (closed), reconnecting".to_string()
        )]);
        assert_eq!(pacing.resubscribe_failure_level(), LineLevel::Warn);
        let restored = pacing.opened(s(1), 1);
        assert_eq!(
            restored,
            LogLine::new(
                LineLevel::Info,
                "walletconnect: relay connection restored (attempt 1)".to_string()
            )
        );
        let second = pacing.attempt_failed(s(1), 1, "refused");
        assert_eq!(second, [LogLine::new(
            LineLevel::Warn,
            "walletconnect: relay reconnect attempt 1 failed: refused".to_string()
        )]);
        assert_eq!(pacing.opened(s(3), 2).level, LineLevel::Info);

        let third = pacing.lost(s(5), "closed");
        assert_eq!(third, [
            LogLine::new(
                LineLevel::Debug,
                "walletconnect: relay connection lost (closed), reconnecting".to_string()
            ),
            LogLine::new(
                LineLevel::Warn,
                "walletconnect: the relay keeps failing: 3 failures in a row \
                     (last: connection lost after 2 s: closed)"
                    .to_string()
            ),
        ]);
        assert_eq!(pacing.resubscribe_failure_level(), LineLevel::Debug);
        assert_eq!(pacing.opened(s(9), 1).level, LineLevel::Debug);
        assert_eq!(levels(&pacing.attempt_failed(s(9), 1, "refused")), [LineLevel::Debug]);
        // No second warning before 300 s have passed since the first one.
        assert_eq!(levels(&pacing.attempt_failed(s(304), 2, "refused")), [LineLevel::Debug]);
        let second_warn = pacing.attempt_failed(s(305), 3, "refused");
        assert_eq!(
            second_warn[1].text,
            "walletconnect: the relay keeps failing: 6 failures in a row (last: refused)"
        );
    }

    #[test]
    fn keeps_failing_lines_come_at_the_doubling_waits() {
        // A relay that drops every connection at once, with the production figures.
        let mut pacing = RelayPacing::new(RELAY_PACING, s(0));
        let mut now = s(0);
        let mut warn_times = Vec::new();
        while now < s(12_000) {
            let lines = pacing.lost(now, "closed");
            if lines.len() == 2 {
                assert_eq!(lines[1].level, LineLevel::Warn);
                warn_times.push(now.as_secs());
            }
            now += pacing.wait();
            pacing.opened(now, 1);
        }
        // Losses at 0, 1, 3, 7, 15, 31, 63 and every 60 s after: the warnings come at the third failure (3 s), then
        // at the first failure 300, 600, 1200, 2400, 3600 and 3600 s after the previous warning.
        assert_eq!(warn_times, [3, 303, 903, 2103, 4503, 8103, 11703]);
    }

    #[test]
    fn the_warn_state_starts_over_with_the_count() {
        let mut pacing = RelayPacing::new(RELAY_PACING, s(0));
        for i in 0..3 {
            pacing.attempt_failed(s(i), 1, "refused");
        }
        pacing.opened(s(10), 4);
        pacing.lost(s(50), "closed"); // a new row
        pacing.attempt_failed(s(51), 1, "refused");
        let third = pacing.attempt_failed(s(52), 2, "refused");
        assert_eq!(
            levels(&third),
            [LineLevel::Debug, LineLevel::Warn],
            "the new row warns at once"
        );
    }

    #[test]
    fn restored_after_line_once_after_30_s_only_after_two_or_more_failures() {
        // One failure: no such line.
        let mut pacing = RelayPacing::new(RELAY_PACING, s(0));
        pacing.lost(s(0), "closed");
        pacing.opened(s(1), 1);
        assert_eq!(pacing.restored_line_at(), None);
        assert_eq!(pacing.settled(s(100)), None);

        // Two failures: the present INFO line and, after 30 s, the "restored after" line.
        pacing.attempt_failed(s(1), 1, "refused");
        assert_eq!(pacing.opened(s(3), 2).level, LineLevel::Info);
        assert_eq!(pacing.restored_line_at(), Some(s(33)));
        assert_eq!(pacing.settled(s(32)), None);
        assert_eq!(
            pacing.settled(s(33)),
            Some(LogLine::new(
                LineLevel::Info,
                "walletconnect: relay connection restored after 2 failures".to_string()
            ))
        );
        assert_eq!(pacing.settled(s(60)), None, "once");

        // A quietly opened connection lost before 30 s owes no line.
        let mut pacing = RelayPacing::new(RELAY_PACING, s(0));
        for i in 0..4 {
            pacing.attempt_failed(s(i), 1, "refused");
        }
        assert_eq!(pacing.opened(s(10), 5).level, LineLevel::Debug);
        pacing.lost(s(39), "closed");
        assert_eq!(pacing.restored_line_at(), None);
        assert_eq!(pacing.settled(s(40)), None);
    }
}
