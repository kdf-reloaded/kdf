//! # Purpose
//! The block lock figures of a legacy swap's payments under the swap's lock choice (CRD ch.18 §18.11.22, R18.11.81 --
//! R18.11.84). A coin whose payment lock is a block count turns the seconds figure that the swap machine holds into
//! blocks with its own block time; no other coin reads the figure.
//!
//! # Public exports
//! - [`lock_choice_name`] — the word of the choice for the log line of R18.11.85.
//! - [`maker_payment_block_lock`] — the figure of the maker payment, for the maker sending it.
//! - [`taker_payment_block_lock`] — the figure of the taker payment, for both sides.
//! - [`maker_payment_block_lock_to_validate`] — the figure the taker asks of the maker payment.
//!
//! # Invariants
//! - The figure is never an absolute locktime minus the current time (R18.11.83). Base: the lock duration of the
//!   swap for both payments. Multiplied: the maker payment locktime minus the swap's start time for the maker
//!   payment, the lock duration for the taker payment.
//! - A record that names no choice reads as base (R18.11.82).

use coins::PaymentBlockLock;

/// The maker payment locktime of the legacy swap as a multiple of the lock duration (CRD ch.51 R10). The maker
/// machine sets its payment locktime with it, the taker machine checks the maker's payment locktime with it, and
/// the figure the taker asks of a multiplied maker payment uses it.
pub(super) const MAKER_PAYMENT_LOCKTIME_MULTIPLIER: u64 = 2;

/// The word of a lock choice, for the debug line at swap start (R18.11.85).
pub(super) fn lock_choice_name(multiplied: bool) -> &'static str {
    if multiplied {
        "multiplied"
    } else {
        "base"
    }
}

/// The figure of the maker payment as the maker sends it (R18.11.83): the lock duration under the base choice, the
/// maker payment locktime minus the swap's start time under the multiplied one.
pub(super) fn maker_payment_block_lock(
    multiplied: bool,
    lock_duration: u64,
    maker_payment_lock: u64,
    started_at: u64,
) -> PaymentBlockLock {
    let seconds = if multiplied {
        maker_payment_lock.saturating_sub(started_at)
    } else {
        lock_duration
    };
    PaymentBlockLock {
        seconds,
        at_least: false,
    }
}

/// The figure of the taker payment, the same under both choices (R18.11.83): the lock duration. The side that
/// validates the payment asks for exactly it (R18.11.84).
pub(super) fn taker_payment_block_lock(lock_duration: u64) -> PaymentBlockLock {
    PaymentBlockLock {
        seconds: lock_duration,
        at_least: false,
    }
}

/// The figure the taker asks of the maker payment (R18.11.84): exactly the lock duration under the base choice; under
/// the multiplied choice at least the lock duration times the maker locktime multiplier. The taker does not know the
/// maker's start time, and the negotiation fixes the maker payment locktime at that multiple of the lock duration
/// from it, so the two figures are the same.
pub(super) fn maker_payment_block_lock_to_validate(multiplied: bool, lock_duration: u64) -> PaymentBlockLock {
    if multiplied {
        PaymentBlockLock {
            seconds: lock_duration.saturating_mul(MAKER_PAYMENT_LOCKTIME_MULTIPLIER),
            at_least: true,
        }
    } else {
        PaymentBlockLock {
            seconds: lock_duration,
            at_least: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CRD ch.18 R18.11.83: the figures of both payments under each choice.
    #[test]
    fn the_figures_follow_the_choice() {
        let (lock_duration, started_at) = (7_800, 1_700_000_000);
        let maker_lock = started_at + lock_duration * MAKER_PAYMENT_LOCKTIME_MULTIPLIER;

        let base = maker_payment_block_lock(false, lock_duration, maker_lock, started_at);
        assert_eq!((base.seconds, base.at_least), (7_800, false));
        let multiplied = maker_payment_block_lock(true, lock_duration, maker_lock, started_at);
        assert_eq!((multiplied.seconds, multiplied.at_least), (15_600, false));
        // The taker payment is the same under both choices.
        assert_eq!(taker_payment_block_lock(lock_duration).seconds, 7_800);
        assert!(!taker_payment_block_lock(lock_duration).at_least);
    }

    /// CRD ch.18 R18.11.83: the figure does not move with the clock, only the saved start parameters count.
    #[test]
    fn the_figure_does_not_depend_on_the_time_of_the_send() {
        let first = maker_payment_block_lock(true, 7_800, 1_700_015_600, 1_700_000_000);
        let again = maker_payment_block_lock(true, 7_800, 1_700_015_600, 1_700_000_000);
        assert_eq!(first, again);
    }

    /// CRD ch.18 R18.11.84: what the taker asks of the maker payment, and that it is the figure the maker sends.
    #[test]
    fn the_taker_asks_the_figure_the_maker_sends() {
        for lock_duration in [7_800, 31_200] {
            let started_at = 1_700_000_000;
            let maker_lock = started_at + lock_duration * MAKER_PAYMENT_LOCKTIME_MULTIPLIER;
            let sent = maker_payment_block_lock(true, lock_duration, maker_lock, started_at);
            let asked = maker_payment_block_lock_to_validate(true, lock_duration);
            assert_eq!(asked.seconds, sent.seconds);
            assert!(asked.at_least);

            let sent = maker_payment_block_lock(false, lock_duration, maker_lock, started_at);
            let asked = maker_payment_block_lock_to_validate(false, lock_duration);
            assert_eq!(asked.seconds, sent.seconds);
            assert!(!asked.at_least);
        }
    }

    /// CRD ch.18 R18.11.74 (T18.11.22): the lock duration of a pair with a Tendermint coin is the base value of 7,800
    /// seconds, four times it when the other coin is `BTC` under the settings form, and four times it when a
    /// notarization flag is set; the Tendermint coin adds no input of its own.
    #[test]
    fn the_lock_duration_of_a_pair_with_a_tendermint_coin_is_the_pair_rule() {
        use crate::mm2::lp_swap::{lp_atomic_locktime, AtomicLocktimeVersion, SwapConfirmationsSettings};

        let settings = |nota: bool| SwapConfirmationsSettings {
            maker_coin_confs: 1,
            maker_coin_nota: nota,
            taker_coin_confs: 1,
            taker_coin_nota: false,
        };
        let v2 = |mine: bool, other: bool| AtomicLocktimeVersion::V2 {
            my_conf_settings: settings(mine),
            other_conf_settings: settings(other),
        };
        assert_eq!(lp_atomic_locktime("IRIS", "KMD", v2(false, false)), 7_800);
        assert_eq!(lp_atomic_locktime("KMD", "IRIS", v2(false, false)), 7_800);
        assert_eq!(lp_atomic_locktime("IRIS", "BTC", v2(false, false)), 31_200);
        assert_eq!(lp_atomic_locktime("BTC", "IRIS-NYAN", v2(false, false)), 31_200);
        assert_eq!(lp_atomic_locktime("IRIS", "KMD", v2(true, false)), 31_200);
        assert_eq!(lp_atomic_locktime("IRIS", "KMD", v2(false, true)), 31_200);
    }

    #[test]
    fn the_choice_has_a_name() {
        assert_eq!(lock_choice_name(true), "multiplied");
        assert_eq!(lock_choice_name(false), "base");
    }
}
