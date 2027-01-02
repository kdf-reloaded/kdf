//! The decisions of a taker that keeps claiming the maker payment until its claim is in or the maker's refund is
//! confirmed (CRD ch.51 §51.6L R137, §51.6M R145), and the member of the saved swap that shows the state of these
//! tries.
//!
//! The functions are free of I/O: how long a pause is, whether a look may be followed by a send, and whether a claim
//! is signed again or the kept one is asked about again. The stages that use them are in `taker_claim.rs`. The maker's
//! claim and the refunds do not use this module.

use super::kept_send_follow::{with_wait_end, KeptSendEnd, STATE_NOT_READ};
use super::legacy_claim_wait::ClaimLook;
use coins::swap_evidence::undetermined_reason_kind;
use coins::utxo::min_fee_retry::{closing_clause, parse_refusal};
use coins::utxo::utxo_common::signature_refusal;
use coins::TransactionErr;
use rpc::v1::types::Bytes as BytesJson;

/// The number of tries that follow each other quickly.
pub(super) const QUICK_TRIES: u32 = 3;
/// The pause after each of the quick tries but the last one.
const QUICK_PAUSE_SECS: u64 = 15;
/// The pauses after the quick tries, in order; the last one repeats.
const LATER_PAUSES_SECS: [u64; 5] = [60, 120, 300, 600, 900];
/// How long before the lock time of the maker payment the maker's refund is near enough that a try is always made.
pub(super) const LEAD_BEFORE_LOCK_SECS: u64 = 30 * 60;
/// The pauses are short until this long after the lock time.
const SHORT_PAUSES_AFTER_LOCK_SECS: u64 = 60 * 60;
/// The longest pause around the lock time, and between two looks at a refund that is not confirmed.
const SHORT_PAUSE_SECS: u64 = 5 * 60;
/// From this long after the lock time on, the tries are [`HOURLY_SECS`] apart.
const HOURLY_AFTER_LOCK_SECS: u64 = 24 * 60 * 60;
const HOURLY_SECS: u64 = 60 * 60;
/// A look without an agreed answer is repeated this quickly, for [`QUICK_LOOKS_SECS`].
const QUICK_LOOK_PAUSE_SECS: u64 = 30;
const QUICK_LOOKS_SECS: u64 = 10 * 60;

/// The state of the tries to send the taker's claim, a member of the saved swap. It is written from the third failed
/// try on and removed when the claim is recorded or the maker's refund ends the stage. The times are in seconds since
/// the epoch.
///
/// The member is written whole and only by the claim stage of the swap's own run: the record is read, changed and
/// written back, and only the order of the run and the swap lock keep two writes apart.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ClaimRetry {
    /// The failed tries so far, over all runs of the swap since the member was written.
    pub attempts: u32,
    pub first_failed_at: u64,
    pub last_tried_at: u64,
    pub next_try_at: u64,
    /// The kind of the last failure ([`claim_failure_kind`]). It holds no address of a server and no transaction.
    pub last_error: String,
}

/// The moment [`LEAD_BEFORE_LOCK_SECS`] before the lock time of the maker payment.
pub(super) fn lead_moment(lock: u64) -> u64 { lock.saturating_sub(LEAD_BEFORE_LOCK_SECS) }

/// `at`, or the moment [`LEAD_BEFORE_LOCK_SECS`] before the lock time `lock` when that moment is ahead of `now` and
/// earlier than `at`: no pause runs past it.
pub(super) fn not_past_the_lead(now: u64, at: u64, lock: u64) -> u64 {
    if now < lead_moment(lock) {
        at.min(lead_moment(lock))
    } else {
        at
    }
}

/// The pause after the failed try number `tries` (counted from 1) that ended at `now`, in seconds; `lock` is the lock
/// time of the maker payment. While the race is open (`race_open`: the maker coin's refund gate answers "can refund
/// now" and the claim is not confirmed) no pause grows past [`SHORT_PAUSE_SECS`], and the hourly step of the tries
/// long after the lock time is not taken (plan `claim-care-by-chain-time`, decision 13); the quick tries stay.
pub(super) fn claim_pause_secs(tries: u32, now: u64, lock: u64, race_open: bool) -> u64 {
    let pause = match tries.checked_sub(QUICK_TRIES) {
        None => QUICK_PAUSE_SECS,
        Some(_) if !race_open && now >= lock.saturating_add(HOURLY_AFTER_LOCK_SECS) => HOURLY_SECS,
        Some(later) => {
            let place = (later as usize).min(LATER_PAUSES_SECS.len() - 1);
            let pause = LATER_PAUSES_SECS[place];
            if race_open || (now >= lead_moment(lock) && now < lock.saturating_add(SHORT_PAUSES_AFTER_LOCK_SECS)) {
                pause.min(SHORT_PAUSE_SECS)
            } else {
                pause
            }
        },
    };
    not_past_the_lead(now, now + pause, lock) - now
}

/// When the next try or look of the send stage comes, after one that ended at `now`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct NextTry {
    /// In seconds since the epoch, and never before `now`.
    pub(super) at: u64,
    /// Whether the try or look that ended was a requested one that leaves the node's own pauses as they were.
    pub(super) own_pauses_go_on: bool,
}

/// The next try after a try or look that ended at `now`; `pause` is the pause after it as a try of the run's own, in
/// seconds. `planned` is the end of the pause that a request ended early, when the try was a requested one: a moment
/// that is still ahead stays. One that has passed was taken by the requested try, which then counts as the run's own.
pub(super) fn next_try(planned: Option<u64>, now: u64, pause: u64) -> NextTry {
    match planned {
        Some(at) if at > now => NextTry {
            at,
            own_pauses_go_on: true,
        },
        _ => NextTry {
            at: now + pause,
            own_pauses_go_on: false,
        },
    }
}

/// The looks in a row that gave no agreed answer and were not followed by a send.
#[derive(Clone, Default)]
pub(super) struct UnansweredLooks {
    /// The moment of the first of them.
    since: Option<u64>,
    /// How many of them were made after [`QUICK_LOOKS_SECS`].
    later: u32,
}

impl UnansweredLooks {
    /// Counts a look that ended at `now`, and answers the pause after it in seconds; `race_open` is as for
    /// [`claim_pause_secs`].
    pub(super) fn pause_after(&mut self, now: u64, lock: u64, race_open: bool) -> u64 {
        let since = *self.since.get_or_insert(now);
        let pause = unanswered_look_pause_secs(since, self.later, now, lock, race_open);
        if now >= since.saturating_add(QUICK_LOOKS_SECS) {
            self.later = self.later.saturating_add(1);
        }
        pause
    }

    /// A look was answered.
    pub(super) fn answered(&mut self) { *self = UnansweredLooks::default(); }
}

/// The pause after a look without an agreed answer that is not followed by a send. `since` is the moment of the first
/// of these looks in a row, and `later_looks` the number of those made after [`QUICK_LOOKS_SECS`].
fn unanswered_look_pause_secs(since: u64, later_looks: u32, now: u64, lock: u64, race_open: bool) -> u64 {
    if now < since.saturating_add(QUICK_LOOKS_SECS) {
        not_past_the_lead(now, now + QUICK_LOOK_PAUSE_SECS, lock) - now
    } else {
        claim_pause_secs(QUICK_TRIES.saturating_add(later_looks), now, lock, race_open)
    }
}

/// The pause after look number `looks` (counted from 1) in a row that found a refund of the maker payment without a
/// confirmation.
pub(super) fn unconfirmed_refund_pause_secs(looks: u32, now: u64, lock: u64) -> u64 {
    claim_pause_secs((QUICK_TRIES - 1).saturating_add(looks), now, lock, false).min(SHORT_PAUSE_SECS)
}

/// When a claim that was mined and failed may be sent again after `resends` resends of the run, or a claim whose state
/// cannot be read may be replaced again after `resends` such replacements of the run, the last one at `now`: the first
/// [`QUICK_TRIES`] follow the reads, the later ones are [`HOURLY_SECS`] apart, and one is made at the moment
/// [`LEAD_BEFORE_LOCK_SECS`] before the lock time. While the race with the counterparty's refund is open
/// (`race_open`; plan `claim-care-by-chain-time`, Part C) the later ones are [`RACE_RESEND_SECS`] apart, as the
/// broadcasts of R138 are.
pub(super) fn next_resend_at(resends: u32, now: u64, lock: u64, race_open: bool) -> u64 {
    if resends < QUICK_TRIES {
        now
    } else {
        let pause = if race_open { RACE_RESEND_SECS } else { HOURLY_SECS };
        not_past_the_lead(now, now + pause, lock)
    }
}

/// The pause between the resends of a claim that was mined and failed while the race is open.
pub(super) const RACE_RESEND_SECS: u64 = 600;

/// Whether a look at the maker payment may be followed by a send: of the claim in the send stage, of a new claim or of
/// the bytes of a UTXO claim in the confirm stage.
///
/// - The payment is unspent: yes.
/// - The look gave no agreed answer: yes on a coin whose claim is a UTXO transaction (`claim_is_utxo`), because such a
///   claim costs nothing when the payment is spent already; on every other coin only for the first send of a swap that
///   resumed at its claim (`first_send_after_restart`).
/// - The payment is spent or refunded: no.
pub(super) fn look_may_be_followed_by_a_send(
    look: &ClaimLook,
    claim_is_utxo: bool,
    first_send_after_restart: bool,
) -> bool {
    match look {
        ClaimLook::Nothing => true,
        ClaimLook::Undetermined(_) => claim_is_utxo || first_send_after_restart,
        ClaimLook::Spent(_) | ClaimLook::Refunded(_) => false,
    }
}

/// What follows the end of a wait for a kept claim.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AfterKeptClaim {
    /// A node holds the claim: it counts as sent.
    Sent,
    /// A new claim is signed, after a look that allows it.
    Sign,
    /// Nothing is signed; the same claim is asked about again at the next pause.
    AskAgain,
}

/// What follows `end`, the end of a wait for a kept claim, at `now`. A claim whose state could not be read is asked
/// about again until [`LEAD_BEFORE_LOCK_SECS`] before the lock time `lock`. From that moment on a new claim is signed:
/// the state can stay unreadable for good, a second claim can cost its gas, and a missing one costs the payment.
pub(super) fn after_kept_claim(end: &KeptSendEnd, now: u64, lock: u64) -> AfterKeptClaim {
    match end {
        KeptSendEnd::Held(_) => AfterKeptClaim::Sent,
        end if state_was_not_read(end) && now < lead_moment(lock) => AfterKeptClaim::AskAgain,
        KeptSendEnd::NotHeld(_) | KeptSendEnd::NonceUsed(_) => AfterKeptClaim::Sign,
    }
}

/// Whether the wait ended because the state of the kept claim could not be read.
pub(super) fn state_was_not_read(end: &KeptSendEnd) -> bool {
    matches!(end, KeptSendEnd::NotHeld(Some(phrase)) if *phrase == STATE_NOT_READ)
}

/// The line for the operator when the state of the kept claim `hash` could not be read and no new claim is signed
/// ([`AfterKeptClaim::AskAgain`]), without the swap. `lock` is the lock time of the maker payment.
pub(super) fn unread_claim_text(ticker: &str, hash: &BytesJson, lock: u64) -> String {
    format!(
        "the state of the {ticker} claim {hash:02x} could not be read, so no new claim is signed; the claim is asked \
         about again, and a new one can be signed from {} (seconds since the epoch) on",
        lead_moment(lock)
    )
}

/// The failure of a claim send as [`ClaimRetry::last_error`] holds it: the kind of the error by a fixed phrase, the
/// closing clause of a refused fee (CRD ch.38 R38.6.6o item 10), and `wait_end`, the fixed phrase of how the wait for
/// the kept claim ended. No other part of the error text is taken, because it can name a server or hold the
/// transaction.
///
/// A refusal of the claim's signatures gives the phrase of CRD ch.51 §51.6M, status note of 2026-12-29 (item 3), for
/// `ticker`, the coin of the claim:
/// - with a refusal for the fee in the same text, for example a claim sent again at a raised fee and then refused for
///   its signatures, the phrase comes first and the kind for the fee follows it, after "; ";
/// - without one, the phrase takes the place of the two phrases of any other error.
///
/// The kind of a failed broadcast and of a fee cap below the base fee come before it: the coin sets them in the type
/// of the error, not in a node's text. The kind of an undetermined answer stays ahead of the phrase alone, as it is
/// ahead of those two phrases. Every text without a refusal of the signatures keeps the kind it had before the note.
/// With a refusal for the fee, a refusal of the signatures and the marker of an undetermined answer in one text, the
/// kind for the fee wins over the undetermined kind and carries the phrase first (status note of 2026-12-30, item 4).
pub(super) fn claim_failure_kind(err: &TransactionErr, wait_end: Option<&'static str>, ticker: &str) -> String {
    let text = err.get_plain_text_format();
    let signature = signature_refusal(&text).map(|refusal| refusal.phrase(ticker));
    let fee = if let Some(clause) = closing_clause(&text) {
        Some(format!("the claim was refused for its fee {clause}"))
    } else if parse_refusal(&text).is_some() {
        Some("the claim was refused for its fee".to_owned())
    } else {
        None
    };
    let kind = if let Some(kind) = err.failed_broadcast_kind() {
        kind.phrase().to_owned()
    } else if matches!(err, TransactionErr::FeeCapBelowBaseFee { .. }) {
        "the fee cap of the claim is below the base fee of the block".to_owned()
    } else if let Some(fee) = fee {
        match signature {
            Some(phrase) => format!("{phrase}; {fee}"),
            None => fee,
        }
    } else if let Some(kind) = undetermined_reason_kind(&text) {
        kind.to_owned()
    } else if let Some(phrase) = signature {
        phrase
    } else if err.get_tx().is_some() {
        "the send ended with an error after the claim was signed".to_owned()
    } else {
        "the send of the claim ended with an error".to_owned()
    };
    with_wait_end(kind, wait_end)
}

/// The answer of `recover_funds_of_swap` for an unfinished swap whose tries are in `retry`; `ticker` is the coin of
/// the maker payment.
pub(super) fn still_claiming_text(ticker: &str, retry: &ClaimRetry) -> String {
    format!(
        "Swap must be finished before recover funds attempt: the node keeps trying to claim the {ticker} maker \
         payment until the claim is in or the maker's refund is confirmed; failed tries: {}, last error: {}, next \
         try at {} (seconds since the epoch)",
        retry.attempts, retry.last_error, retry.next_try_at
    )
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::mm2::lp_swap::kept_send_follow::{NONCE_TAKEN, NO_NODE_HELD_IT};
    use coins::swap_evidence::undetermined;
    use coins::utxo::UtxoTx;
    use coins::{FailedBroadcastKind, TransactionEnum};

    const LOCK: u64 = 1_000_000;
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;

    fn tx() -> TransactionEnum { UtxoTx::default().into() }

    #[test]
    fn the_pause_follows_the_try_and_the_lock_time() {
        let far = LOCK - 10 * HOUR;
        // (try, now, the pause)
        let cases = [
            // Far from the lock time: the quick tries, then the later pauses.
            (1, far, 15),
            (2, far, 15),
            (3, far, MINUTE),
            (4, far, 2 * MINUTE),
            (5, far, 5 * MINUTE),
            (6, far, 10 * MINUTE),
            (7, far, 15 * MINUTE),
            (8, far, 15 * MINUTE),
            (500, far, 15 * MINUTE),
            // A pause is cut short at 30 minutes before the lock time.
            (7, LOCK - 46 * MINUTE, 15 * MINUTE),
            (7, LOCK - 45 * MINUTE, 15 * MINUTE),
            (7, LOCK - 44 * MINUTE, 14 * MINUTE),
            (4, LOCK - 31 * MINUTE, MINUTE),
            (3, LOCK - 30 * MINUTE - 1, 1),
            (1, LOCK - 30 * MINUTE - 5, 5),
            // Around the lock time no pause is longer than 5 minutes.
            (7, LOCK - 30 * MINUTE, 5 * MINUTE),
            (6, LOCK, 5 * MINUTE),
            (3, LOCK, MINUTE),
            (2, LOCK, 15),
            (7, LOCK + HOUR - 1, 5 * MINUTE),
            (7, LOCK + HOUR, 15 * MINUTE),
            (7, LOCK + 24 * HOUR - 1, 15 * MINUTE),
            // From 24 hours after it the tries are an hour apart.
            (7, LOCK + 24 * HOUR, HOUR),
            (3, LOCK + 24 * HOUR, HOUR),
            (2, LOCK + 24 * HOUR, 15),
            (900, LOCK + 300 * HOUR, HOUR),
        ];
        for (tries, now, pause) in cases {
            assert_eq!(
                claim_pause_secs(tries, now, LOCK, false),
                pause,
                "try {tries} at {} s from the lock time",
                now as i64 - LOCK as i64
            );
        }
        // A lock time that is not known (zero) leaves the hourly tries.
        assert_eq!(claim_pause_secs(7, LOCK, 0, false), HOUR);
    }

    /// Plan `claim-care-by-chain-time`, decision 13: while the race is open the pauses of the tries stay at five minutes,
    /// near the lock time, long after it and past 24 hours, and the quick tries stay.
    #[test]
    fn with_the_race_open_no_pause_of_the_tries_grows_past_5_minutes() {
        for now in [LOCK - 10 * HOUR, LOCK, LOCK + HOUR, LOCK + 24 * HOUR, LOCK + 300 * HOUR] {
            // The quick tries stay as they are.
            for tries in 1..QUICK_TRIES {
                assert_eq!(
                    claim_pause_secs(tries, now, LOCK, true),
                    claim_pause_secs(tries, now, LOCK, false)
                );
            }
            for tries in QUICK_TRIES..60 {
                let pause = claim_pause_secs(tries, now, LOCK, true);
                // A pause is cut short at the moment 30 minutes before the lock time, as without the race.
                assert!(
                    pause <= 5 * MINUTE,
                    "try {tries} at {} s from the lock: {pause} s",
                    now as i64 - LOCK as i64
                );
            }
        }
        // From the lock time on, past 24 hours: five minutes where the hourly step was.
        assert_eq!(claim_pause_secs(7, LOCK + 24 * HOUR, LOCK, true), 5 * MINUTE);
        assert_eq!(claim_pause_secs(900, LOCK + 300 * HOUR, LOCK, true), 5 * MINUTE);
        // A look without an agreed answer follows the same cap once its quick looks are over.
        let start = LOCK + 30 * HOUR;
        for later_looks in 0..30 {
            let pause = unanswered_look_pause_secs(start, later_looks, start + 10 * MINUTE, LOCK, true);
            assert!(pause <= 5 * MINUTE, "{later_looks}: {pause}");
        }
        // The hourly pause and the long ones come back without the race.
        assert_eq!(claim_pause_secs(7, LOCK + 24 * HOUR, LOCK, false), HOUR);
    }

    #[test]
    fn a_look_without_an_answer_is_repeated_every_30_seconds_for_10_minutes_and_then_at_the_pauses() {
        let start = LOCK - 10 * HOUR;
        assert_eq!(unanswered_look_pause_secs(start, 0, start, LOCK, false), 30);
        assert_eq!(
            unanswered_look_pause_secs(start, 0, start + 10 * MINUTE - 1, LOCK, false),
            30
        );
        for (later_looks, pause) in [(0, 1), (1, 2), (2, 5), (3, 10), (4, 15), (5, 15)] {
            let now = start + 10 * MINUTE;
            assert_eq!(
                unanswered_look_pause_secs(start, later_looks, now, LOCK, false),
                pause * MINUTE
            );
        }
        let near = LOCK - 30 * MINUTE - 10;
        assert_eq!(unanswered_look_pause_secs(near, 0, near, LOCK, false), 10);
    }

    #[test]
    fn a_refund_without_a_confirmation_is_looked_at_again_within_5_minutes() {
        for now in [LOCK - 10 * HOUR, LOCK, LOCK + 5 * HOUR, LOCK + 48 * HOUR] {
            for looks in 1..20 {
                let pause = unconfirmed_refund_pause_secs(looks, now, LOCK);
                assert!((1..=5 * MINUTE).contains(&pause), "look {looks}: {pause} s");
            }
        }
        assert_eq!(unconfirmed_refund_pause_secs(1, LOCK, LOCK), MINUTE);
    }

    #[test]
    fn a_requested_try_leaves_the_planned_moment_until_it_has_passed() {
        // (the planned moment, now, the next try, the own pauses go on)
        let cases = [
            (None, 100, 160, false),
            (Some(101), 100, 101, true),
            (Some(500), 100, 500, true),
            (Some(100), 100, 160, false),
            (Some(99), 100, 160, false),
        ];
        for (planned, now, at, own_pauses_go_on) in cases {
            assert_eq!(next_try(planned, now, 60), NextTry { at, own_pauses_go_on });
        }
    }

    #[test]
    fn a_failed_claim_is_sent_again_once_an_hour_after_three_resends() {
        let far = LOCK - 10 * HOUR;
        for resends in 0..3 {
            assert_eq!(next_resend_at(resends, far, LOCK, false), far);
        }
        assert_eq!(next_resend_at(3, far, LOCK, false), far + HOUR);
        // With the race open the later resends are 600 s apart; the quick ones are as before.
        assert_eq!(next_resend_at(3, far, LOCK, true), far + 10 * MINUTE);
        assert_eq!(next_resend_at(9, far, LOCK, true), far + 10 * MINUTE);
        assert_eq!(next_resend_at(1, far, LOCK, true), far);
        assert_eq!(next_resend_at(9, far, LOCK, false), far + HOUR);
        assert_eq!(next_resend_at(3, LOCK - HOUR, LOCK, false), LOCK - 30 * MINUTE);
        assert_eq!(next_resend_at(3, LOCK - 30 * MINUTE, LOCK, false), LOCK + 30 * MINUTE);
    }

    #[test]
    fn only_an_unspent_payment_or_a_utxo_claim_or_a_restart_lets_a_send_follow_a_look() {
        let no_answer = || ClaimLook::Undetermined("the nodes differ".to_owned());
        // (look, a UTXO claim, the first send after a restart, a send may follow)
        let cases = [
            (ClaimLook::Nothing, false, false, true),
            (ClaimLook::Nothing, true, false, true),
            (no_answer(), false, false, false),
            (no_answer(), true, false, true),
            (no_answer(), false, true, true),
            (no_answer(), true, true, true),
            (ClaimLook::Spent(tx()), true, true, false),
            (ClaimLook::Refunded(tx()), true, true, false),
        ];
        for (place, (look, utxo, restarted, expected)) in cases.iter().enumerate() {
            assert_eq!(
                look_may_be_followed_by_a_send(look, *utxo, *restarted),
                *expected,
                "case {place}"
            );
        }
    }

    #[test]
    fn the_end_of_the_wait_for_a_kept_claim_decides_what_follows() {
        use AfterKeptClaim::{AskAgain, Sent, Sign};
        let lead = LOCK - 30 * MINUTE;
        let unread = || KeptSendEnd::NotHeld(Some(STATE_NOT_READ));
        let cases = [
            (KeptSendEnd::Held(Box::new(tx())), 0, Sent),
            (KeptSendEnd::Held(Box::new(tx())), LOCK, Sent),
            (KeptSendEnd::NonceUsed(None), 0, Sign),
            (KeptSendEnd::NonceUsed(Some(NONCE_TAKEN)), 0, Sign),
            (KeptSendEnd::NotHeld(None), 0, Sign),
            (KeptSendEnd::NotHeld(Some(NO_NODE_HELD_IT)), 0, Sign),
            (unread(), 0, AskAgain),
            (unread(), lead - 1, AskAgain),
            (unread(), lead, Sign),
            (unread(), LOCK + 48 * HOUR, Sign),
        ];
        for (place, (end, now, expected)) in cases.iter().enumerate() {
            assert_eq!(after_kept_claim(end, *now, LOCK), *expected, "case {place}");
        }
    }

    #[test]
    fn the_kind_of_a_failure_holds_no_text_of_a_server() {
        const HOST: &str = "node-a.example:50002";
        let clause = "(fee below the node's minimum: sent again at 3895 base units per kilobyte and refused again)";
        let refused = format!("utxo.rs:1] {HOST}: min relay fee not met, 200 < 1000 {clause}");
        let cases = [
            (
                TransactionErr::TxRecoverable(tx(), refused),
                None,
                format!("the claim was refused for its fee {clause}"),
            ),
            (
                TransactionErr::Plain(format!("{HOST}: min relay fee not met, 200 < 1000")),
                None,
                "the claim was refused for its fee".to_owned(),
            ),
            (
                TransactionErr::BroadcastFailed {
                    tx: tx(),
                    text: format!("refused by {HOST}"),
                    kind: FailedBroadcastKind::EveryNodeRefused,
                },
                None,
                "every asked node refused the transaction".to_owned(),
            ),
            (
                TransactionErr::TxRecoverable(tx(), format!("no answer of {HOST}")),
                Some(NO_NODE_HELD_IT),
                format!("the send ended with an error after the claim was signed; {NO_NODE_HELD_IT}"),
            ),
            (
                TransactionErr::Plain(undetermined("the nodes disagree", &[HOST])),
                None,
                "the nodes disagree".to_owned(),
            ),
            (
                TransactionErr::Plain(format!("no answer of {HOST}")),
                None,
                "the send of the claim ended with an error".to_owned(),
            ),
        ];
        for (err, wait_end, expected) in cases {
            let kind = claim_failure_kind(&err, wait_end, "RIN");
            assert_eq!(kind, expected);
            assert!(!kind.contains("example"));
        }
    }

    /// The error of a claim broadcast that an Electrum server at `host` refused with the node's `reason`, followed by
    /// the transaction in hex.
    fn refused_by_electrum(host: &str, reason: &str) -> String {
        format!(
            "utxo_common_tx.rs:1] JsonRpcError {{ client_info: \"coin: RIN\", request: \
             \"blockchain.transaction.broadcast\", error: Response(\"{host}\", Object({{\"code\": Number(1), \
             \"message\": String(\"the transaction was rejected by network rules.\\n\\n{reason}\\n[{TX_HEX}]\")}})) }}"
        )
    }

    const TX_HEX: &str = "0100000001e9a54be30d6481d6e4b9e943cfb8d7e7b908c6909d762c59f94b6b23533bbe3202000000";
    const SIGNATURE_TYPE_PHRASE: &str = "the node refused the signature type of the transaction; check fork_id and \
                                         signature_version of RIN in the coins file";
    const SIGNATURE_PHRASE: &str = "the node refused a signature of the transaction; if RIN needs another signature \
                                    type, check fork_id and signature_version of RIN in the coins file";

    /// CRD ch.51 T91 (§51.6M, status note of 2026-12-29, item 3): a refusal of the claim's signatures is the kind of
    /// the failure, ahead of the two phrases of any other error. When the text also holds a refusal for the fee, the
    /// phrase comes first and the kind for the fee follows it (the maintainer's decision of 2026-12-29). A refusal for
    /// the fee alone keeps its kind, and the end of the wait goes last.
    #[test]
    fn t91_the_kind_of_a_claim_refused_for_its_signatures_is_the_phrase() {
        const HOST: &str = "node-a.example:50002";
        let sig_type = refused_by_electrum(HOST, "old-style-sig-fork-id");
        let signature = refused_by_electrum(
            HOST,
            "mandatory-script-verify-flag-failed (Signature must be zero for failed CHECK(MULTI)SIG operation)",
        );
        let clause = "(fee below the node's minimum: sent again at 3895 base units per kilobyte and refused again)";
        let cases = [
            (
                TransactionErr::TxRecoverable(tx(), sig_type.clone()),
                None,
                SIGNATURE_TYPE_PHRASE.to_owned(),
            ),
            (
                TransactionErr::Plain(signature.clone()),
                None,
                SIGNATURE_PHRASE.to_owned(),
            ),
            (
                TransactionErr::TxRecoverable(tx(), sig_type.clone()),
                Some(NO_NODE_HELD_IT),
                format!("{SIGNATURE_TYPE_PHRASE}; {NO_NODE_HELD_IT}"),
            ),
            // With a refusal for the fee in the same text, the phrase comes first and the kind for the fee follows.
            (
                TransactionErr::TxRecoverable(tx(), format!("{signature} {clause}")),
                None,
                format!("{SIGNATURE_PHRASE}; the claim was refused for its fee {clause}"),
            ),
            (
                TransactionErr::TxRecoverable(tx(), format!("{sig_type} {clause}")),
                None,
                format!("{SIGNATURE_TYPE_PHRASE}; the claim was refused for its fee {clause}"),
            ),
            (
                TransactionErr::TxRecoverable(tx(), format!("{sig_type}; min relay fee not met, 200 < 1000")),
                None,
                format!("{SIGNATURE_TYPE_PHRASE}; the claim was refused for its fee"),
            ),
            // The end of the wait goes last.
            (
                TransactionErr::TxRecoverable(tx(), format!("{sig_type} {clause}")),
                Some(NO_NODE_HELD_IT),
                format!("{SIGNATURE_TYPE_PHRASE}; the claim was refused for its fee {clause}; {NO_NODE_HELD_IT}"),
            ),
            // A refusal for the fee alone keeps its kind.
            (
                TransactionErr::TxRecoverable(
                    tx(),
                    format!(
                        "{} {clause}",
                        refused_by_electrum(HOST, "min relay fee not met, 200 < 1000")
                    ),
                ),
                None,
                format!("the claim was refused for its fee {clause}"),
            ),
            (
                TransactionErr::Plain(refused_by_electrum(HOST, "min relay fee not met, 200 < 1000")),
                None,
                "the claim was refused for its fee".to_owned(),
            ),
            // The kind of an undetermined answer stays ahead of the phrase alone.
            (
                TransactionErr::Plain(format!("{} {sig_type}", undetermined("the nodes disagree", &[HOST]))),
                None,
                "the nodes disagree".to_owned(),
            ),
            // Any other refusal keeps the phrase it had.
            (
                TransactionErr::TxRecoverable(
                    tx(),
                    refused_by_electrum(
                        HOST,
                        "mandatory-script-verify-flag-failed (Script failed an OP_EQUALVERIFY operation)",
                    ),
                ),
                None,
                "the send ended with an error after the claim was signed".to_owned(),
            ),
            (
                TransactionErr::Plain(refused_by_electrum(HOST, "bad-txns-inputs-missingorspent")),
                None,
                "the send of the claim ended with an error".to_owned(),
            ),
        ];
        for (place, (err, wait_end, expected)) in cases.into_iter().enumerate() {
            assert_eq!(claim_failure_kind(&err, wait_end, "RIN"), expected, "case {place}");
        }
    }

    /// CRD ch.51 T92 (§51.6M, status note of 2026-12-30, item 4): a text with a refusal for the fee, a refusal of the
    /// signatures and the marker of an undetermined answer gives the kind for the fee with the phrase first, not the
    /// undetermined kind; the end of the wait goes last.
    #[test]
    fn t92_the_fee_kind_wins_over_the_undetermined_kind_with_the_phrase_first() {
        const HOST: &str = "node-a.example:50002";
        let clause = "(fee below the node's minimum: sent again at 3895 base units per kilobyte and refused again)";
        let text = format!(
            "{} {} {clause}",
            undetermined("the nodes disagree", &[HOST]),
            refused_by_electrum(HOST, "old-style-sig-fork-id")
        );
        assert_eq!(
            claim_failure_kind(&TransactionErr::TxRecoverable(tx(), text), Some(NO_NODE_HELD_IT), "RIN"),
            format!("{SIGNATURE_TYPE_PHRASE}; the claim was refused for its fee {clause}; {NO_NODE_HELD_IT}")
        );
    }

    /// CRD ch.51 T91, no leak: for a refusal whose server text holds a host name, a URL and a transaction in hex, the
    /// kind of the failure and both answers of `recover_funds_of_swap` that name it hold none of them.
    #[test]
    fn t91_the_answers_about_a_refused_signature_hold_no_part_of_the_server_text() {
        use crate::mm2::lp_swap::claim_request::NoClaim;

        const HOST: &str = "leaky-host.example";
        const URL: &str = "https://leaky-host.example:50002/electrum";
        let text = format!("{} via {URL}", refused_by_electrum(HOST, "new-style-sig-fork-id"));
        let kind = claim_failure_kind(&TransactionErr::TxRecoverable(tx(), text), None, "RIN");
        assert!(
            kind == SIGNATURE_TYPE_PHRASE,
            "the kind does not name the refusal of the signature type"
        );
        let retry = ClaimRetry {
            attempts: 3,
            first_failed_at: 1,
            last_tried_at: 2,
            next_try_at: 3,
            last_error: kind.clone(),
        };
        let answers = [
            kind.clone(),
            still_claiming_text("RIN", &retry),
            NoClaim::SendFailed { kind, next_try_at: 3 }.text("RIN"),
        ];
        for answer in answers {
            assert!(
                answer.contains(SIGNATURE_TYPE_PHRASE),
                "the answer does not name the refusal"
            );
            for part in [HOST, URL, TX_HEX, &TX_HEX[..16], "sig-fork-id"] {
                assert!(!answer.contains(part), "the answer holds a part of the server text");
            }
        }
    }
}
