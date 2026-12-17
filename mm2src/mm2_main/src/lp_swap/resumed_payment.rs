//! The question whether a legacy swap's own payment is on chain, asked again within a bound when it cannot be
//! decided (CRD ch.39 §39.11.5A, status note of 2026-11-22; CRD ch.51, status note of 2026-11-28 after R29).
//!
//! A swap restored from a saved log that ends just before the role's payment event may have broadcast its
//! payment before the stop. When the already-sent question cannot be decided (the coin answers an error),
//! such a swap asks again within a bound instead of finishing as unsent. After the bound it treats the
//! payment as possibly sent: it sends nothing, keeps asking at a slower pace, and adopts a payment it finds,
//! so that the ordinary refund chain can recover it.
//!
//! A swap that was not resumed at this step does the same for an answer the coin marks as undetermined
//! ([`coins::swap_evidence::is_undetermined`]); any other error ends its step at once (CRD ch.39 R39.11.19).
//!
//! A payment send that ended with an error which kept the signed transaction is followed in the same way: the
//! coin's read for such a send is asked at the same pace, no new payment is signed, and the step ends as unsent
//! only when that read answers "not sent" twice in a row ([`ask_after_failed_send`]). While the read answers that
//! no node returns the kept transaction and its nonce is unused, the same transaction is broadcast again within a
//! bound. A send that every asked node refused is not broadcast again; for it that answer of the read is "not
//! sent". The wait of a maker payment ends when the read keeps giving that answer after the bound.
//!
//! A coin that saves its payment before the broadcast (the UTXO coins and their tokens) has no such read. Its payment
//! has a wait of its own, `payment_retry.rs`, which can sign a new payment once the first one can no longer be mined.
//!
//! The same wait follows a fee, claim or refund send that ended with such an error (CRD ch.51 §51.6M R142;
//! `kept_send_follow.rs`): [`ask_after_failed_send`] takes the name of the step for its lines. A claim and a refund
//! also end it when another transaction of the address has the nonce of the kept one, and their transaction is still
//! broadcast after the bound while it could not be broadcast again before ([`FailedSendWait::claim_or_refund`]).

use coins::swap_evidence::{is_failed_send_nonce_unused, is_undetermined, undetermined_reason_kind};
use coins::{FailedBroadcastKind, PaymentRebroadcast, TransactionEnum};
use common::executor::Timer;
use common::log::log_crate::Level;
use common::log::{debug, id_for_log, info, warn};
use common::now_ms;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use uuid::Uuid;

/// The wait between two attempts of the fast phase: the pace the refund stages use after a failed read.
const FAST_INTERVAL_SECS: f64 = 30.;
/// The attempts of the fast phase, the first one included: long enough for a node that is catching up, short
/// enough that an answer of "not sent" can still be followed by a send inside the step's deadline. The last one
/// starts at least 330 s after the first, so the fast phase outlasts one hold of 300 s of an Electrum server
/// after a resource refusal.
const FAST_ATTEMPTS: usize = 12;
/// No attempt of the fast phase starts later than this after the step began, so slow answers cannot stretch
/// the phase beyond a known length.
const FAST_WINDOW_SECS: f64 = 600.;
/// The wait between two attempts of the slow phase: nothing is sent in it, so it only has to find a payment
/// well before the refund deadline.
const SLOW_INTERVAL_SECS: f64 = 120.;

/// The waits of [`ask_already_sent_resumed`], given so a test can shorten them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ResumedPaymentPacing {
    pub fast_interval_secs: f64,
    pub fast_attempts: usize,
    pub fast_window_secs: f64,
    pub slow_interval_secs: f64,
}

/// The pacing a running swap uses.
pub(crate) const RESUMED_PAYMENT_PACING: ResumedPaymentPacing = ResumedPaymentPacing {
    fast_interval_secs: FAST_INTERVAL_SECS,
    fast_attempts: FAST_ATTEMPTS,
    fast_window_secs: FAST_WINDOW_SECS,
    slow_interval_secs: SLOW_INTERVAL_SECS,
};

/// Which question [`ask_already_sent_resumed`] asks, and so which answers it asks again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PaymentQuestion {
    /// The already-sent question of a swap resumed at its payment step: every error is asked again.
    Resumed,
    /// The already-sent question of a swap that was not resumed at its payment step: only an error the coin marks
    /// as undetermined is asked again; any other error ends the question at once.
    NotResumed,
    /// The coin's read for a payment whose send ended with an error which kept the signed transaction: every
    /// error is asked again, and "not sent" must be answered twice in a row.
    FailedSend,
}

/// How the question of [`ask_already_sent_resumed`] ended.
pub(crate) enum ResumedPaymentAnswer {
    /// The coin returned the payment; the swap adopts it.
    Found(Box<TransactionEnum>),
    /// The fast phase got the answer "not sent". For the already-sent question the step goes on to its deadline
    /// check and the send; for a failed send (two such answers in a row) the step fails with the send's error.
    NotSent,
    /// The slow phase got the answer "not sent" (for a failed send: the second of two in a row): nothing is sent
    /// any more, the step fails.
    NotSentAfterBound,
    /// The question stayed undetermined until `cap_until`; the text is the coin's last error.
    UndeterminedAtCap(String),
    /// [`PaymentQuestion::NotResumed`] only: the coin answered an error it does not mark as undetermined. The
    /// step fails with this error, as it always did.
    Failed(String),
    /// A failed send of a maker payment only ([`FailedSendWait::ends_after_asks`]): after the re-broadcast bound
    /// the read answered that many times in a row that no node returns the transaction and its nonce is unused.
    NoNodeTookIt,
    /// A failed claim or refund only ([`FailedSendWait::claim_or_refund`]): at [`NONCE_TAKEN_ASKS`] asks in a row
    /// the coin answered that another transaction of the address has the nonce of the kept one.
    NonceTaken,
}

/// This many asks in a row, at each of which the coin answered that another transaction of the address has the nonce
/// of the kept transaction, end the wait of a claim or a refund.
const NONCE_TAKEN_ASKS: usize = 2;

/// What the wait after a payment send that ended with an error knows besides the coin's read.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FailedSendWait {
    /// How the asked nodes answered the broadcast of the send, when the send's error says it.
    pub kind: Option<FailedBroadcastKind>,
    /// The kept transaction is not broadcast again later than this (seconds since the epoch).
    pub rebroadcast_until: u64,
    /// `Some` for a maker payment: this many asks in a row, made after `rebroadcast_until`, that answer that no
    /// node returns the transaction and its nonce is unused end the wait. `None` for a taker payment, whose wait
    /// runs to the refund deadline.
    pub ends_after_asks: Option<usize>,
    /// Whether `cap_until` of the wait also bounds its fast phase: no pause runs past `cap_until`, and a wait that
    /// reaches it ends there. `false` for the two payments, whose fast phase runs its attempts and whose slow phase
    /// alone ends at the refund deadline; `true` for a fee, a claim and a refund (CRD ch.51 §51.6M R142 item 5).
    pub cap_ends_fast_phase: bool,
    /// Whether the kept transaction is a claim or a refund. Such a wait:
    ///
    /// - ends as [`ResumedPaymentAnswer::NonceTaken`] when another transaction has the nonce at
    ///   [`NONCE_TAKEN_ASKS`] asks in a row;
    /// - does not use up the time for broadcasting the transaction again while the coin could not broadcast it:
    ///   until one second broadcast was really made, the transaction is still broadcast after `rebroadcast_until`,
    ///   and no ask counts towards `ends_after_asks`.
    ///
    /// `false` for a fee and for the two payments.
    pub claim_or_refund: bool,
}

/// What a wait after a failed send has seen of the second broadcasts so far.
#[derive(Default)]
struct RebroadcastsSeen {
    /// Whether the coin really broadcast the transaction again at least once.
    made: AtomicBool,
    /// At how many asks in a row, up to the last one, another transaction had the nonce of the kept one.
    nonce_taken_in_a_row: AtomicUsize,
}

impl FailedSendWait {
    /// Whether every asked node refused the transaction at the broadcast of the send: no node took it. Such a
    /// transaction is not broadcast again, and "no node returns it and its nonce is unused" reads as "not sent".
    fn refused_by_every_node(&self) -> bool { self.kind == Some(FailedBroadcastKind::EveryNodeRefused) }
}

/// The fixed phrase of the kind of a send failure; it carries no text of a node.
pub(crate) fn send_failure_phrase(kind: Option<FailedBroadcastKind>) -> &'static str {
    match kind {
        Some(kind) => kind.phrase(),
        None => "the coin named no kind",
    }
}

/// The step of a swap that a wait after a failed send belongs to, as its lines name it: the role ("maker" or
/// "taker") and the step ("payment", or "fee", "claim", "refund" for the sends of CRD ch.51 §51.6M).
#[derive(Clone, Copy, Debug)]
pub(crate) struct FailedSendStep<'a> {
    pub role: &'a str,
    pub step: &'a str,
}

impl<'a> FailedSendStep<'a> {
    /// The payment step of `role`.
    pub(crate) fn payment(role: &'a str) -> Self { FailedSendStep { role, step: "payment" } }
}

/// The lines the waits after a failed send wrote at the warning and the information level, for the tests.
#[cfg(test)]
pub(crate) static WAIT_LINES: std::sync::Mutex<Vec<(Level, String)>> = std::sync::Mutex::new(Vec::new());

/// The lines of [`WAIT_LINES`] that name the swap `uuid`, in the order they were written.
#[cfg(test)]
pub(crate) fn wait_lines_naming(uuid: &Uuid) -> Vec<(Level, String)> {
    let uuid = uuid.to_string();
    WAIT_LINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(_, line)| line.contains(&uuid))
        .cloned()
        .collect()
}

/// Writes a line of a wait after a failed send at `level` (and keeps it for the tests).
pub(crate) fn say(level: Level, line: String) {
    #[cfg(test)]
    WAIT_LINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((level, line.clone()));
    match level {
        Level::Warn => warn!("{}", line),
        _ => info!("{}", line),
    }
}

/// The WARN line that starts the wait after a failed send. It names the kind of the send failure by its fixed
/// phrase and takes nothing from the send's error text.
pub(crate) fn failed_send_start_line(
    swap_uuid: &Uuid,
    step: FailedSendStep,
    ticker: &str,
    wait: &FailedSendWait,
) -> String {
    let broadcast_again = if wait.refused_by_every_node() {
        "the signed transaction is not broadcast again"
    } else {
        "the signed transaction is broadcast again within a bound while no node holds it"
    };
    format!(
        "Swap {} ({} {}, {}): the {} send ended with an error after the transaction was signed; kind of \
         the send failure: {}; no new {} is signed, {}, and the chain is asked whether the {} exists",
        id_for_log(swap_uuid),
        step.role,
        step.step,
        ticker,
        step.step,
        send_failure_phrase(wait.kind),
        step.step,
        broadcast_again,
        step.step
    )
}

/// The WARN line that starts the wait of a kept transaction that is asked about again later, when no send has just
/// ended: the read answered that no node holds it, or that its nonce is used.
pub(crate) fn later_ask_start_line(swap_uuid: &Uuid, step: FailedSendStep, ticker: &str) -> String {
    format!(
        "Swap {} ({} {}, {}): the transaction of an earlier {} send was asked about again, and no node holds it or \
         its nonce is used; no new {} is signed while the chain is asked, and the signed transaction is broadcast \
         again within a bound while no node holds it",
        id_for_log(swap_uuid),
        step.role,
        step.step,
        ticker,
        step.step,
        step.step
    )
}

/// The INFO line of the first re-broadcast of a swap: the pace and the bound.
pub(crate) fn rebroadcast_started_line(
    swap_uuid: &Uuid,
    step: FailedSendStep,
    ticker: &str,
    pacing: &ResumedPaymentPacing,
    secs_left: u64,
) -> String {
    format!(
        "Swap {} ({} {}, {}): no node holds the transaction of the failed send; it was broadcast again to the \
         nodes of the coin, and it is broadcast again at each check while no node holds it (every {} s, later every \
         {} s), for at most {} s more",
        id_for_log(swap_uuid),
        step.role,
        step.step,
        ticker,
        pacing.fast_interval_secs,
        pacing.slow_interval_secs,
        secs_left
    )
}

/// The INFO line of the first re-broadcast of a claim or a refund that could only be made after the re-broadcast
/// bound ([`FailedSendWait::claim_or_refund`]).
pub(crate) fn rebroadcast_after_bound_line(swap_uuid: &Uuid, step: FailedSendStep, ticker: &str) -> String {
    format!(
        "Swap {} ({} {}, {}): no node holds the transaction of the failed send; it could not be broadcast again \
         within the bound, and it was broadcast again now",
        id_for_log(swap_uuid),
        step.role,
        step.step,
        ticker
    )
}

/// The WARN line of the first ask of a wait at which another transaction of the address has the nonce of the kept
/// transaction, so that the kept one was not broadcast again.
pub(crate) fn nonce_taken_line(swap_uuid: &Uuid, step: FailedSendStep, ticker: &str) -> String {
    format!(
        "Swap {} ({} {}, {}): another transaction of the address has the nonce of the transaction of the failed \
         send; that transaction was not sent again",
        id_for_log(swap_uuid),
        step.role,
        step.step,
        ticker
    )
}

/// The INFO line of the first check after the re-broadcast bound that finds the transaction held by no node.
pub(crate) fn rebroadcast_bound_passed_line(swap_uuid: &Uuid, step: FailedSendStep, ticker: &str) -> String {
    format!(
        "Swap {} ({} {}, {}): no node holds the transaction of the failed send, and the bound for broadcasting \
         it again has passed; it is not broadcast any more",
        id_for_log(swap_uuid),
        step.role,
        step.step,
        ticker
    )
}

/// The INFO line of a re-broadcast that a node took.
pub(crate) fn rebroadcast_held_line(swap_uuid: &Uuid, step: FailedSendStep, ticker: &str) -> String {
    format!(
        "Swap {} ({} {}, {}): a node took the transaction of the failed send at a re-broadcast; the {} \
         counts as sent",
        id_for_log(swap_uuid),
        step.role,
        step.step,
        ticker,
        step.step
    )
}

/// The WARN line of the wait of a payment after a failed send whose fast phase ended undetermined. `kind` is the
/// kind of the last error of the read ([`shown_error`]); the line takes nothing else from it.
fn failed_send_slow_phase_line(
    swap_uuid: &Uuid,
    role: &str,
    ticker: &str,
    pacing: &ResumedPaymentPacing,
    kind: &str,
) -> String {
    format!(
        "Swap {} ({} payment, {}): whether the payment of the failed send exists stayed undetermined; no new \
         payment is signed, and the chain is asked every {} s; kind of the last error: {}",
        id_for_log(swap_uuid),
        role,
        ticker,
        pacing.slow_interval_secs,
        kind
    )
}

/// What a log line or a stored reason shows of the last error of the question. An error the coin marks as
/// undetermined is named by its kind, which carries no text of a node; so is every error of the read for a failed
/// send. Any other error of the already-sent question of a resumed swap is shown as the coin gave it.
fn shown_error(question: PaymentQuestion, error: &str) -> String {
    match undetermined_reason_kind(error) {
        Some(kind) => kind.to_owned(),
        None if question == PaymentQuestion::FailedSend && error.is_empty() => "none".to_owned(),
        None if question == PaymentQuestion::FailedSend => "the read failed".to_owned(),
        None => error.to_owned(),
    }
}

/// The INFO line of the fast phase when it starts to wait, or `None` when the answer of `attempt` that is asked
/// again does not start a wait that the log has to show.
///
/// The line is written for the already-sent question ([`PaymentQuestion::Resumed`] and
/// [`PaymentQuestion::NotResumed`]) at its first attempt, when the fast phase has more than one attempt. Every
/// other answer of the first attempt ends that question, so its first answer that is asked again is the answer of
/// the first attempt, and the line is written once. [`PaymentQuestion::FailedSend`] writes a WARN line when it
/// starts, and with one attempt the WARN line of the slow phase follows at once.
///
/// The line names the swap, the step and the coin, the pace and the bound. It takes nothing from the coin's error.
fn fast_wait_line(
    swap_uuid: &Uuid,
    role: &str,
    ticker: &str,
    question: PaymentQuestion,
    pacing: &ResumedPaymentPacing,
    attempt: usize,
) -> Option<String> {
    if question == PaymentQuestion::FailedSend || attempt != 1 || pacing.fast_attempts <= 1 {
        return None;
    }
    Some(format!(
        "Swap {} ({} payment, {}): the already-sent check is undetermined; nothing is sent while the swap waits and \
         asks again every {} s, at most {} attempts in all within {} s",
        id_for_log(swap_uuid),
        role,
        ticker,
        pacing.fast_interval_secs,
        pacing.fast_attempts,
        pacing.fast_window_secs
    ))
}

/// Asks whether the swap's own payment is on chain until the question is decided or `cap_until` (seconds since
/// the epoch) has passed. `ask` runs one query; `question` says which answers are asked again. `role` is
/// "maker" or "taker" and, like `ticker`, is only used in the log lines.
///
/// When the fast phase of the already-sent question starts to wait, one INFO line says so and gives the pace and
/// the bound ([`fast_wait_line`]).
pub(crate) async fn ask_already_sent_resumed<F, Fut>(
    swap_uuid: &Uuid,
    role: &str,
    ticker: &str,
    question: PaymentQuestion,
    pacing: ResumedPaymentPacing,
    cap_until: u64,
    ask: F,
) -> ResumedPaymentAnswer
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Option<TransactionEnum>, String>>,
{
    let step = FailedSendStep::payment(role);
    ask_paced(swap_uuid, step, ticker, question, pacing, cap_until, None, ask).await
}

/// Asks the coin's read for a payment whose send ended with an error which kept the signed transaction `kept_tx`,
/// at the pace of [`ask_already_sent_resumed`], until it is decided or `cap_until` has passed. `read` runs the
/// coin's read once ([`coins::SwapOps::check_if_my_payment_sent_after_failed_send`]); `rebroadcast` broadcasts
/// `kept_tx` once more ([`coins::SwapOps::rebroadcast_payment_after_failed_send`]).
///
/// `step` names the step in the lines of the wait. For a fee, a claim and a refund (CRD ch.51 §51.6M R142) `read`
/// and `rebroadcast` are the ops of a kept transaction ([`coins::SwapOps::read_kept_transaction`],
/// [`coins::SwapOps::rebroadcast_kept_transaction`]), and the texts of the lines of a payment are unchanged.
///
/// When the read answers that no node returns the transaction and its nonce is unused
/// ([`is_failed_send_nonce_unused`]), and no other answer does this:
///
/// - for a send that every asked node refused, the answer is "not sent", and nothing is broadcast again;
/// - for any other send, the transaction is broadcast again when the time is not past `wait.rebroadcast_until`.
///   A re-broadcast that a node took ends the question as found, with `kept_tx`: the payment counts as sent. Any
///   other end of it leaves the answer of the read as it was.
///
/// The wait of a maker payment also ends when [`FailedSendWait::ends_after_asks`] asks in a row, made after that
/// bound, gave that answer ([`ResumedPaymentAnswer::NoNodeTookIt`]).
///
/// A coin can answer a re-broadcast without having made it: another transaction has the nonce, or whether the nonce
/// is free is not known ([`PaymentRebroadcast::was_made`]). Both leave the answer of the read as it was, and neither
/// writes a line that the transaction was broadcast. What they mean for a claim and a refund is said at
/// [`FailedSendWait::claim_or_refund`].
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ask_after_failed_send<R, RFut, B, BFut>(
    swap_uuid: &Uuid,
    step: FailedSendStep<'_>,
    ticker: &str,
    pacing: ResumedPaymentPacing,
    cap_until: u64,
    wait: FailedSendWait,
    kept_tx: &TransactionEnum,
    read: R,
    rebroadcast: B,
) -> ResumedPaymentAnswer
where
    R: FnMut() -> RFut,
    RFut: Future<Output = Result<Option<TransactionEnum>, String>>,
    B: Fn() -> BFut,
    BFut: Future<Output = Option<PaymentRebroadcast>>,
{
    say(Level::Warn, failed_send_start_line(swap_uuid, step, ticker, &wait));
    ask_about_kept_transaction(
        swap_uuid,
        step,
        ticker,
        pacing,
        cap_until,
        wait,
        kept_tx,
        read,
        rebroadcast,
    )
    .await
}

/// The wait of [`ask_after_failed_send`] without its start line, for a caller that starts it at another moment than
/// the error of a send and says so in a line of its own.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn ask_about_kept_transaction<R, RFut, B, BFut>(
    swap_uuid: &Uuid,
    step: FailedSendStep<'_>,
    ticker: &str,
    pacing: ResumedPaymentPacing,
    cap_until: u64,
    wait: FailedSendWait,
    kept_tx: &TransactionEnum,
    mut read: R,
    rebroadcast: B,
) -> ResumedPaymentAnswer
where
    R: FnMut() -> RFut,
    RFut: Future<Output = Result<Option<TransactionEnum>, String>>,
    B: Fn() -> BFut,
    BFut: Future<Output = Option<PaymentRebroadcast>>,
{
    // The lines of the first re-broadcast, of the passed bound and of a taken nonce are written once in a swap's
    // wait.
    let seen = RebroadcastsSeen::default();
    let bound_passed_said = AtomicBool::new(false);
    let nonce_taken_said = AtomicBool::new(false);
    let ask = || {
        let reading = read();
        let (rebroadcast, seen) = (&rebroadcast, &seen);
        let (bound_passed_said, nonce_taken_said) = (&bound_passed_said, &nonce_taken_said);
        async move {
            // Every ask that does not answer that the nonce is taken starts the count again.
            let nonce_taken_before = seen.nonce_taken_in_a_row.swap(0, Ordering::Relaxed);
            let answer = reading.await;
            if !matches!(&answer, Err(e) if is_failed_send_nonce_unused(e)) {
                return answer;
            }
            if wait.refused_by_every_node() {
                return Ok(None);
            }
            let now = now_ms() / 1000;
            // A claim or a refund that the coin could not broadcast again so far is broadcast after the bound too,
            // until the wait ends.
            let still_owed = wait.claim_or_refund && !seen.made.load(Ordering::Relaxed);
            if still_owed && now > cap_until {
                return answer;
            }
            if now > wait.rebroadcast_until && !still_owed {
                if !bound_passed_said.swap(true, Ordering::Relaxed) {
                    say(Level::Info, rebroadcast_bound_passed_line(swap_uuid, step, ticker));
                }
                return answer;
            }
            // `None`: the coin has no such op for this transaction, so nothing was broadcast.
            let Some(outcome) = rebroadcast().await else {
                return answer;
            };
            if outcome.was_made() && !seen.made.swap(true, Ordering::Relaxed) {
                let line = match wait.rebroadcast_until.checked_sub(now) {
                    Some(secs_left) => rebroadcast_started_line(swap_uuid, step, ticker, &pacing, secs_left),
                    None => rebroadcast_after_bound_line(swap_uuid, step, ticker),
                };
                say(Level::Info, line);
            }
            match outcome {
                PaymentRebroadcast::Held => {
                    say(Level::Info, rebroadcast_held_line(swap_uuid, step, ticker));
                    Ok(Some(kept_tx.clone()))
                },
                PaymentRebroadcast::NonceTaken => {
                    seen.nonce_taken_in_a_row
                        .store(nonce_taken_before + 1, Ordering::Relaxed);
                    if !nonce_taken_said.swap(true, Ordering::Relaxed) {
                        say(Level::Warn, nonce_taken_line(swap_uuid, step, ticker));
                    }
                    answer
                },
                PaymentRebroadcast::Refused | PaymentRebroadcast::Open | PaymentRebroadcast::NotMade => answer,
            }
        }
    };
    let question = PaymentQuestion::FailedSend;
    let followed = Some((&wait, &seen));
    ask_paced(swap_uuid, step, ticker, question, pacing, cap_until, followed, ask).await
}

/// The asks in a row that count toward the end of the wait of `wait`, after one more ask made at `asked_at`
/// (seconds since the epoch) answered the error `error`; `before` is the count before that ask. An ask counts when
/// it was made after the re-broadcast bound and answered that no node returns the transaction and its nonce is
/// unused; any other ask starts the count again. `broadcast_before` says whether the transaction had been broadcast
/// again before that ask: for a claim or a refund an ask without one does not count.
fn unheld_asks_in_a_row(
    wait: Option<&FailedSendWait>,
    broadcast_before: bool,
    before: usize,
    asked_at: u64,
    error: &str,
) -> usize {
    match wait {
        Some(wait) if wait.claim_or_refund && !broadcast_before => 0,
        Some(wait) if asked_at > wait.rebroadcast_until && is_failed_send_nonce_unused(error) => before + 1,
        _ => 0,
    }
}

/// How the wait of `wait` ends after an ask that did not decide the question, if it does: after `unheld_asks` asks
/// in a row that no node held the transaction, or, for a claim or a refund, after the asks of `seen` at which another
/// transaction had its nonce.
fn end_of_an_open_wait(
    wait: Option<&FailedSendWait>,
    seen: Option<&RebroadcastsSeen>,
    unheld_asks: usize,
) -> Option<ResumedPaymentAnswer> {
    let wait = wait?;
    let nonce_taken_asks = seen.map_or(0, |seen| seen.nonce_taken_in_a_row.load(Ordering::Relaxed));
    if wait.claim_or_refund && nonce_taken_asks >= NONCE_TAKEN_ASKS {
        return Some(ResumedPaymentAnswer::NonceTaken);
    }
    let asks = wait.ends_after_asks?;
    (unheld_asks >= asks).then_some(ResumedPaymentAnswer::NoNodeTookIt)
}

/// The question of [`ask_already_sent_resumed`] and of [`ask_after_failed_send`]. `followed` is `Some` for
/// [`PaymentQuestion::FailedSend`] only: the wait, and what `ask` has seen of the second broadcasts.
#[allow(clippy::too_many_arguments)]
async fn ask_paced<F, Fut>(
    swap_uuid: &Uuid,
    step: FailedSendStep<'_>,
    ticker: &str,
    question: PaymentQuestion,
    pacing: ResumedPaymentPacing,
    cap_until: u64,
    followed: Option<(&FailedSendWait, &RebroadcastsSeen)>,
    mut ask: F,
) -> ResumedPaymentAnswer
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Option<TransactionEnum>, String>>,
{
    let FailedSendStep { role, step: step_name } = step;
    let failed_send = question == PaymentQuestion::FailedSend;
    let (wait, seen) = followed.unzip();
    let broadcast_so_far = || seen.is_some_and(|seen| seen.made.load(Ordering::Relaxed));
    // CRD ch.51 §51.6M R142 item 5: the wait of a fee, a claim or a refund ends at `cap_until` in either phase.
    let capped = wait.is_some_and(|wait| wait.cap_ends_fast_phase);
    let started_ms = now_ms();
    let mut last_error = String::new();
    // A failed send only: the answer before this one was "not sent".
    let mut not_sent_once = false;
    // A failed send only: see `unheld_asks_in_a_row`.
    let mut unheld_asks = 0;
    for attempt in 1..=pacing.fast_attempts {
        if attempt > 1 {
            let mut pause_secs = pacing.fast_interval_secs;
            if capped {
                let now = now_ms() / 1000;
                if now >= cap_until {
                    return ResumedPaymentAnswer::UndeterminedAtCap(last_error);
                }
                pause_secs = pause_secs.min((cap_until - now) as f64);
            }
            Timer::sleep(pause_secs).await;
            let elapsed_secs = now_ms().saturating_sub(started_ms) as f64 / 1000.;
            if elapsed_secs >= pacing.fast_window_secs {
                break;
            }
        }
        let (asked_at, broadcast_before) = (now_ms() / 1000, broadcast_so_far());
        match ask().await {
            Ok(Some(tx)) => return ResumedPaymentAnswer::Found(Box::new(tx)),
            Ok(None) if failed_send && !not_sent_once => {
                not_sent_once = true;
                unheld_asks = 0;
            },
            Ok(None) => return ResumedPaymentAnswer::NotSent,
            Err(e) if question == PaymentQuestion::NotResumed && !is_undetermined(&e) => {
                return ResumedPaymentAnswer::Failed(e)
            },
            Err(e) => {
                debug!(
                    "Swap {} ({} {}, {}): the already-sent check is undetermined (attempt {}): {}",
                    id_for_log(swap_uuid),
                    role,
                    step_name,
                    ticker,
                    attempt,
                    e
                );
                if let Some(line) = fast_wait_line(swap_uuid, role, ticker, question, &pacing, attempt) {
                    info!("{}", line);
                }
                unheld_asks = unheld_asks_in_a_row(wait, broadcast_before, unheld_asks, asked_at, &e);
                if let Some(end) = end_of_an_open_wait(wait, seen, unheld_asks) {
                    return end;
                }
                last_error = e;
                not_sent_once = false;
            },
        }
    }

    if capped && now_ms() / 1000 >= cap_until {
        return ResumedPaymentAnswer::UndeterminedAtCap(last_error);
    }
    if failed_send {
        // The lines of the wait of a fee, a claim or a refund are those of CRD ch.51 §51.6M R142 item 6; this
        // line is not one of them.
        if !capped {
            let kind = shown_error(question, &last_error);
            warn!(
                "{}",
                failed_send_slow_phase_line(swap_uuid, role, ticker, &pacing, &kind)
            );
        }
    } else {
        warn!(
            "Swap {} ({} payment, {}): the already-sent check stayed undetermined; the payment is treated as \
             possibly sent, nothing is sent, and the check is repeated every {} s until the refund deadline: {}",
            id_for_log(swap_uuid),
            role,
            ticker,
            pacing.slow_interval_secs,
            shown_error(question, &last_error)
        );
    }
    loop {
        let now = now_ms() / 1000;
        if now >= cap_until {
            return ResumedPaymentAnswer::UndeterminedAtCap(last_error);
        }
        // A "not sent" of a failed send is asked once more after one fast interval.
        let interval_secs = if not_sent_once {
            pacing.fast_interval_secs
        } else {
            pacing.slow_interval_secs
        };
        Timer::sleep(interval_secs.min((cap_until - now) as f64)).await;
        let (asked_at, broadcast_before) = (now_ms() / 1000, broadcast_so_far());
        match ask().await {
            Ok(Some(tx)) => return ResumedPaymentAnswer::Found(Box::new(tx)),
            Ok(None) if failed_send && !not_sent_once => {
                not_sent_once = true;
                unheld_asks = 0;
            },
            Ok(None) => return ResumedPaymentAnswer::NotSentAfterBound,
            Err(e) if question == PaymentQuestion::NotResumed && !is_undetermined(&e) => {
                return ResumedPaymentAnswer::Failed(e)
            },
            Err(e) => {
                debug!(
                    "Swap {} ({} {}, {}): the already-sent check is still undetermined: {}",
                    id_for_log(swap_uuid),
                    role,
                    step_name,
                    ticker,
                    e
                );
                unheld_asks = unheld_asks_in_a_row(wait, broadcast_before, unheld_asks, asked_at, &e);
                if let Some(end) = end_of_an_open_wait(wait, seen, unheld_asks) {
                    return end;
                }
                last_error = e;
                not_sent_once = false;
            },
        }
    }
}

/// The text of the payment-failed event when the slow phase got the answer "not sent".
pub(crate) fn not_sent_after_bound_text(role: &str, ticker: &str) -> String {
    format!(
        "the already-sent check of the {} payment on {} was undetermined and now reports no payment; nothing was sent",
        role, ticker
    )
}

/// The text of the payment-failed event when the question stayed undetermined until the refund deadline.
/// `question` is [`PaymentQuestion::Resumed`] or [`PaymentQuestion::NotResumed`]; an error the coin marks as
/// undetermined is named by its kind only.
pub(crate) fn undetermined_at_cap_text(
    role: &str,
    ticker: &str,
    question: PaymentQuestion,
    last_error: &str,
) -> String {
    format!(
        "the already-sent check of the {} payment on {} stayed undetermined until the refund deadline; nothing was \
         sent; if a payment exists, recover_funds_of_swap recovers it; last error: {}",
        role,
        ticker,
        shown_error(question, last_error)
    )
}

/// The text of the payment-failed event when, after a payment send that ended with an error, the question
/// whether the payment reached the chain stayed undetermined until the refund deadline. `last_error` only decides
/// the kind that is named; no part of it is in the text.
pub(crate) fn failed_send_undetermined_at_cap_text(role: &str, ticker: &str, last_error: &str) -> String {
    format!(
        "the send of the {} payment on {} ended with an error, and whether the payment reached the chain stayed \
         undetermined until the refund deadline; no new payment was signed; if a payment exists, \
         recover_funds_of_swap recovers it; kind of the last error: {}",
        role,
        ticker,
        shown_error(PaymentQuestion::FailedSend, last_error)
    )
}

/// The text of the payment-failed event of a maker payment whose send ended with an error and whose transaction no
/// node held after the taker's wait for the maker payment ([`ResumedPaymentAnswer::NoNodeTookIt`]). It names the
/// kind of the send failure by its fixed phrase and carries no text of a node.
pub(crate) fn no_node_took_it_text(ticker: &str, kind: Option<FailedBroadcastKind>) -> String {
    format!(
        "the send of the maker payment on {} ended with an error (kind of the send failure: {}), and no node took \
         the transaction within the taker's wait for the maker payment; nothing more is sent; if a payment appears \
         later, recover_funds_of_swap recovers it",
        ticker,
        send_failure_phrase(kind)
    )
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use coins::swap_evidence::undetermined;
    use std::cell::Cell;

    const NODE: &str = "node-a.example:8545";
    const PLAIN: &str = "connection refused by node-b.example:8545";

    /// The least hold of an Electrum server after a resource refusal, in seconds: `slow_down` of the default
    /// `NodeHoldSettings` of the `coins` crate.
    const ELECTRUM_BASE_HOLD_SECS: f64 = 300.;

    /// The fast phase of a running swap outlasts one base hold of an Electrum server: its last attempt starts more
    /// than 300 s after the first, and within the fast window, so the window does not cut it off.
    #[test]
    fn the_fast_phase_outlasts_one_base_hold_of_an_electrum_server() {
        let pacing = RESUMED_PAYMENT_PACING;
        let last_attempt_starts_secs = (pacing.fast_attempts - 1) as f64 * pacing.fast_interval_secs;
        assert!(
            last_attempt_starts_secs > ELECTRUM_BASE_HOLD_SECS,
            "the last attempt of the fast phase starts within one base hold of an Electrum server"
        );
        assert!(
            last_attempt_starts_secs < pacing.fast_window_secs,
            "the last attempt of the fast phase starts outside the fast window"
        );
    }

    /// An error the coin marks as undetermined is shown by its kind for every question: a reason the core knows by
    /// its phrase, any other reason as "undetermined", and never with the node the coin named.
    #[test]
    fn a_marked_error_is_shown_by_its_kind_only() {
        let known = undetermined("the nodes disagree", &[NODE]);
        let free = undetermined("the read of the payment state failed", &[NODE]);
        let questions = [
            PaymentQuestion::Resumed,
            PaymentQuestion::NotResumed,
            PaymentQuestion::FailedSend,
        ];
        for question in questions {
            assert_eq!(shown_error(question, &known), "the nodes disagree");
            assert_eq!(shown_error(question, &free), "undetermined");
        }
    }

    /// A plain error of the already-sent question of a resumed swap is shown as the coin gave it, as before; the
    /// read for a failed send names the kind of a plain error only.
    #[test]
    fn a_plain_error_is_shown_in_full_only_for_a_resumed_swap() {
        assert_eq!(shown_error(PaymentQuestion::Resumed, PLAIN), PLAIN);
        assert_eq!(shown_error(PaymentQuestion::FailedSend, PLAIN), "the read failed");
        assert_eq!(shown_error(PaymentQuestion::FailedSend, ""), "none");
    }

    /// The texts of the payment-failed event at the refund deadline name the manual recovery, and carry no part
    /// of a marked error but its kind.
    #[test]
    fn the_cap_texts_name_the_manual_recovery_and_no_node() {
        let marked = undetermined("the nodes disagree", &[NODE]);
        let already_sent = undetermined_at_cap_text("maker", "ETH", PaymentQuestion::NotResumed, &marked);
        let failed_send = failed_send_undetermined_at_cap_text("taker", "ETH", PLAIN);
        for text in [&already_sent, &failed_send] {
            assert!(
                text.contains("recover_funds_of_swap"),
                "a cap text does not name the manual recovery"
            );
            assert!(
                !text.contains("node-a.example") && !text.contains("node-b.example"),
                "a cap text names a node"
            );
        }
        assert!(
            already_sent.ends_with("last error: the nodes disagree"),
            "the cap text of the already-sent question does not end with the kind of the last error"
        );
        assert!(
            failed_send.contains("no new payment was signed")
                && !failed_send.contains("nothing more was sent")
                && failed_send.ends_with("kind of the last error: the read failed"),
            "the cap text of a failed send does not say that no new payment was signed, or does not end with the kind"
        );
    }

    /// A pacing whose numbers differ from one another and from those of a running swap.
    const LINE_PACING: ResumedPaymentPacing = ResumedPaymentPacing {
        fast_interval_secs: 7.,
        fast_attempts: 5,
        fast_window_secs: 41.,
        slow_interval_secs: 13.,
    };

    const ALREADY_SENT_QUESTIONS: [PaymentQuestion; 2] = [PaymentQuestion::Resumed, PaymentQuestion::NotResumed];

    /// The number of lines of the fast wait that one call writes when every attempt of its fast phase is asked
    /// again.
    fn fast_wait_lines_of_a_call(question: PaymentQuestion, pacing: &ResumedPaymentPacing) -> usize {
        let uuid = Uuid::new_v4();
        (1..=pacing.fast_attempts)
            .filter(|attempt| fast_wait_line(&uuid, "maker", "ETH", question, pacing, *attempt).is_some())
            .count()
    }

    /// The line of the fast wait names the swap, the step, the coin, the pace and the bound of the pacing it is
    /// given, and it is the same line for both forms of the already-sent question.
    #[test]
    fn the_fast_wait_line_names_the_swap_the_step_the_coin_the_pace_and_the_bound() {
        let uuid = Uuid::new_v4();
        let line = fast_wait_line(&uuid, "taker", "RIN", PaymentQuestion::Resumed, &LINE_PACING, 1)
            .expect("the first answer of a resumed swap that is asked again starts the wait");
        let swap_step_and_coin = format!("Swap {uuid} (taker payment, RIN): the already-sent check is undetermined");
        assert!(line.starts_with(&swap_step_and_coin), "{line}");
        assert!(
            line.contains("nothing is sent while the swap waits and asks again"),
            "{line}"
        );
        assert!(line.contains("every 7 s"), "{line}");
        assert!(line.ends_with("at most 5 attempts in all within 41 s"), "{line}");
        assert_eq!(
            fast_wait_line(&uuid, "taker", "RIN", PaymentQuestion::NotResumed, &LINE_PACING, 1),
            Some(line)
        );

        let running = fast_wait_line(
            &uuid,
            "maker",
            "ETH",
            PaymentQuestion::Resumed,
            &RESUMED_PAYMENT_PACING,
            1,
        )
        .expect("the pacing of a running swap has a fast wait");
        assert!(
            running.ends_with("asks again every 30 s, at most 12 attempts in all within 600 s"),
            "{running}"
        );
    }

    /// One call writes the line once for the already-sent question, at its first attempt, and never for the read
    /// of a failed send. A fast phase of one attempt has no wait, so no line is written for any question.
    #[test]
    fn the_fast_wait_line_is_written_once_and_only_for_the_already_sent_question() {
        let one_attempt = ResumedPaymentPacing {
            fast_attempts: 1,
            ..LINE_PACING
        };
        let uuid = Uuid::new_v4();
        for pacing in [LINE_PACING, RESUMED_PAYMENT_PACING] {
            for question in ALREADY_SENT_QUESTIONS {
                assert_eq!(fast_wait_lines_of_a_call(question, &pacing), 1, "{question:?}");
                assert!(
                    fast_wait_line(&uuid, "maker", "ETH", question, &pacing, 1).is_some(),
                    "{question:?}: the line is not written at the first attempt"
                );
            }
            assert_eq!(fast_wait_lines_of_a_call(PaymentQuestion::FailedSend, &pacing), 0);
        }
        for question in [
            PaymentQuestion::Resumed,
            PaymentQuestion::NotResumed,
            PaymentQuestion::FailedSend,
        ] {
            assert_eq!(fast_wait_lines_of_a_call(question, &one_attempt), 0, "{question:?}");
        }
    }

    /// The line of the fast wait holds no part of an error the coin gave, marked or plain: it is built from the
    /// swap, the step, the coin and the pacing only.
    #[test]
    fn the_fast_wait_line_holds_no_part_of_the_error_of_the_coin() {
        let uuid = Uuid::new_v4();
        let marked = undetermined("the nodes disagree", &[NODE]);
        let parts = [
            marked.as_str(),
            NODE,
            PLAIN,
            "node-a.example",
            "node-b.example",
            "the nodes disagree",
            "connection refused",
        ];
        for question in ALREADY_SENT_QUESTIONS {
            let line = fast_wait_line(&uuid, "maker", "ETH", question, &RESUMED_PAYMENT_PACING, 1)
                .expect("the pacing of a running swap has a fast wait");
            for part in parts {
                assert!(
                    !line.contains(part),
                    "the line of the fast wait holds a part of the error of the coin"
                );
            }
        }
    }

    // ---- the wait after a failed send: its lines, the re-broadcast and its ends ----

    const KINDS: [Option<FailedBroadcastKind>; 4] = [
        None,
        Some(FailedBroadcastKind::EveryNodeRefused),
        Some(FailedBroadcastKind::NotEveryNodeAnswered),
        Some(FailedBroadcastKind::NodeAlreadyHasIt),
    ];

    /// A wait whose re-broadcast bound lies `bound_in_secs` from now (in the past when negative).
    fn wait_of(
        kind: Option<FailedBroadcastKind>,
        bound_in_secs: i64,
        ends_after_asks: Option<usize>,
    ) -> FailedSendWait {
        FailedSendWait {
            kind,
            rebroadcast_until: (now_ms() / 1000).saturating_add_signed(bound_in_secs),
            ends_after_asks,
            cap_ends_fast_phase: false,
            claim_or_refund: false,
        }
    }

    const MAKER_PAYMENT: FailedSendStep = FailedSendStep {
        role: "maker",
        step: "payment",
    };
    const TAKER_PAYMENT: FailedSendStep = FailedSendStep {
        role: "taker",
        step: "payment",
    };

    /// The kind of a send failure is named by a fixed phrase of its own, and a send whose error names no kind has
    /// a phrase too.
    #[test]
    fn every_kind_of_a_send_failure_has_a_fixed_phrase_of_its_own() {
        assert_eq!(
            send_failure_phrase(Some(FailedBroadcastKind::EveryNodeRefused)),
            "every asked node refused the transaction"
        );
        assert_eq!(
            send_failure_phrase(Some(FailedBroadcastKind::NotEveryNodeAnswered)),
            "not every asked node answered"
        );
        assert_eq!(
            send_failure_phrase(Some(FailedBroadcastKind::NodeAlreadyHasIt)),
            "an asked node answered that it already has the transaction"
        );
        assert_eq!(send_failure_phrase(None), "the coin named no kind");
        for (i, kind) in KINDS.into_iter().enumerate() {
            for other in &KINDS[i + 1..] {
                assert_ne!(
                    send_failure_phrase(kind),
                    send_failure_phrase(*other),
                    "two kinds share a phrase"
                );
            }
        }
    }

    /// The WARN line that starts the wait names the swap, the step, the coin and the kind of the send failure, and
    /// says whether the signed transaction is broadcast again. It is built from the wait only, so it holds no text
    /// of the send's error.
    #[test]
    fn the_line_that_starts_the_wait_names_the_kind_of_the_send_failure() {
        let uuid = Uuid::new_v4();
        let line = |kind| failed_send_start_line(&uuid, MAKER_PAYMENT, "ETH", &wait_of(kind, 600, Some(5)));
        let expected = |phrase: &str, again: &str| {
            format!(
                "Swap {uuid} (maker payment, ETH): the payment send ended with an error after the transaction was \
                 signed; kind of the send failure: {phrase}; no new payment is signed, {again}, and the chain is \
                 asked whether the payment exists"
            )
        };
        let again = "the signed transaction is broadcast again within a bound while no node holds it";
        assert_eq!(
            line(Some(FailedBroadcastKind::NotEveryNodeAnswered)),
            expected("not every asked node answered", again)
        );
        assert_eq!(
            line(Some(FailedBroadcastKind::NodeAlreadyHasIt)),
            expected("an asked node answered that it already has the transaction", again)
        );
        assert_eq!(line(None), expected("the coin named no kind", again));
        assert_eq!(
            line(Some(FailedBroadcastKind::EveryNodeRefused)),
            expected(
                "every asked node refused the transaction",
                "the signed transaction is not broadcast again"
            )
        );
        let taker = failed_send_start_line(&uuid, TAKER_PAYMENT, "RIN", &wait_of(None, 600, None));
        assert!(
            taker.starts_with(&format!("Swap {uuid} (taker payment, RIN): ")),
            "the line does not name the step and the coin it is given"
        );
    }

    /// The lines of the re-broadcast name the swap, the step and the coin; the first one gives the pace and the
    /// bound.
    #[test]
    fn the_lines_of_the_rebroadcast_give_the_pace_and_the_bound() {
        let uuid = Uuid::new_v4();
        assert_eq!(
            rebroadcast_started_line(&uuid, MAKER_PAYMENT, "ETH", &LINE_PACING, 412),
            format!(
                "Swap {uuid} (maker payment, ETH): no node holds the transaction of the failed send; it was broadcast \
                 again to the nodes of the coin, and it is broadcast again at each check while no node holds it \
                 (every 7 s, later every 13 s), for at most 412 s more"
            )
        );
        assert_eq!(
            rebroadcast_bound_passed_line(&uuid, TAKER_PAYMENT, "RIN"),
            format!(
                "Swap {uuid} (taker payment, RIN): no node holds the transaction of the failed send, and the bound \
                 for broadcasting it again has passed; it is not broadcast any more"
            )
        );
        assert_eq!(
            rebroadcast_held_line(&uuid, MAKER_PAYMENT, "ETH"),
            format!(
                "Swap {uuid} (maker payment, ETH): a node took the transaction of the failed send at a re-broadcast; \
                 the payment counts as sent"
            )
        );
    }

    /// The text of the payment-failed event of a maker wait that ended because no node took the transaction: it
    /// says that the send failed, names the kind by its phrase and the manual recovery, and says that nothing more
    /// is sent.
    #[test]
    fn the_text_of_a_wait_that_no_node_ended_names_the_kind_and_the_manual_recovery() {
        assert_eq!(
            no_node_took_it_text("ETH", Some(FailedBroadcastKind::NotEveryNodeAnswered)),
            "the send of the maker payment on ETH ended with an error (kind of the send failure: not every asked \
             node answered), and no node took the transaction within the taker's wait for the maker payment; \
             nothing more is sent; if a payment appears later, recover_funds_of_swap recovers it"
        );
        for kind in KINDS {
            let text = no_node_took_it_text("ETH", kind);
            assert!(
                text.contains(send_failure_phrase(kind)),
                "the text does not name the kind of the send failure"
            );
            assert!(
                text.contains("recover_funds_of_swap"),
                "the text does not name the manual recovery"
            );
        }
    }

    /// The pacing of the waits below: three attempts of the fast phase, a few milliseconds apart.
    const QUICK: ResumedPaymentPacing = ResumedPaymentPacing {
        fast_interval_secs: 0.01,
        fast_attempts: 3,
        fast_window_secs: 600.,
        slow_interval_secs: 0.01,
    };

    /// One answer of the scripted read for a failed send.
    #[derive(Clone, Copy)]
    enum Read {
        /// The payment.
        Found,
        /// "Not sent".
        NotSent,
        /// A plain error.
        Fails,
        /// An answer the coin marks as undetermined, with another reason than the unused nonce.
        Undetermined,
        /// The marked answer that no node returns the kept transaction and its nonce is unused.
        NonceUnused,
    }

    /// How a scripted wait ended, and what it asked of the coin.
    struct Run {
        answer: &'static str,
        reads: usize,
        rebroadcasts: usize,
    }

    fn name_of(answer: &ResumedPaymentAnswer) -> &'static str {
        match answer {
            ResumedPaymentAnswer::Found(_) => "found",
            ResumedPaymentAnswer::NotSent => "not sent",
            ResumedPaymentAnswer::NotSentAfterBound => "not sent after the bound",
            ResumedPaymentAnswer::UndeterminedAtCap(_) => "undetermined at the cap",
            ResumedPaymentAnswer::Failed(_) => "failed",
            ResumedPaymentAnswer::NoNodeTookIt => "no node took it",
            ResumedPaymentAnswer::NonceTaken => "nonce taken",
        }
    }

    /// Runs the wait `wait` after a failed send, with the refund deadline `cap_in_secs` ahead. The read answers
    /// `script` in order and `then` for ever after it. The re-broadcast answers `rebroadcasts` in order and "open"
    /// after the last one; with `None` the coin has no such op. `Run::rebroadcasts` counts the times the coin was
    /// asked for a re-broadcast.
    fn run_wait(
        wait: FailedSendWait,
        cap_in_secs: u64,
        script: &[Read],
        then: Read,
        rebroadcasts: Option<&[PaymentRebroadcast]>,
    ) -> Run {
        let reads = Cell::new(0usize);
        let asked_to_rebroadcast = Cell::new(0usize);
        let kept = TransactionEnum::from(coins::utxo::UtxoTx::default());
        let cap_until = now_ms() / 1000 + cap_in_secs;
        let answer = common::block_on(ask_after_failed_send(
            &Uuid::new_v4(),
            MAKER_PAYMENT,
            "ETH",
            QUICK,
            cap_until,
            wait,
            &kept,
            || {
                let asked = reads.replace(reads.get() + 1);
                let answer = match script.get(asked).copied().unwrap_or(then) {
                    Read::Found => Ok(Some(kept.clone())),
                    Read::NotSent => Ok(None),
                    Read::Fails => Err(PLAIN.to_owned()),
                    Read::Undetermined => Err(undetermined("the nodes disagree", &[NODE])),
                    Read::NonceUnused => Err(undetermined(coins::swap_evidence::FAILED_SEND_NONCE_UNUSED, &[NODE])),
                };
                async move { answer }
            },
            || {
                let call = asked_to_rebroadcast.replace(asked_to_rebroadcast.get() + 1);
                let outcome = rebroadcasts.map(|script| script.get(call).copied().unwrap_or(PaymentRebroadcast::Open));
                async move { outcome }
            },
        ));
        Run {
            answer: name_of(&answer),
            reads: reads.get(),
            rebroadcasts: asked_to_rebroadcast.get(),
        }
    }

    const UNANSWERED: Option<FailedBroadcastKind> = Some(FailedBroadcastKind::NotEveryNodeAnswered);
    const REFUSED_BY_ALL: Option<FailedBroadcastKind> = Some(FailedBroadcastKind::EveryNodeRefused);
    /// The asks that end the wait of a maker payment in the tests below.
    const ASKS: usize = 5;

    /// Within the bound, a re-broadcast that a node took ends the wait as found, for every kind of the send
    /// failure but "every asked node refused"; a re-broadcast that no node took leaves the wait going.
    #[test]
    fn a_rebroadcast_that_a_node_took_counts_as_the_payment_sent() {
        for kind in [None, UNANSWERED, Some(FailedBroadcastKind::NodeAlreadyHasIt)] {
            let held = [PaymentRebroadcast::Held];
            let run = run_wait(
                wait_of(kind, 1000, Some(ASKS)),
                100_000,
                &[Read::NonceUnused],
                Read::Fails,
                Some(&held),
            );
            assert_eq!((run.answer, run.reads, run.rebroadcasts), ("found", 1, 1));

            // Refused and open leave the answer of the read as it was; the third re-broadcast is taken, after the
            // fast phase.
            let later = [
                PaymentRebroadcast::Refused,
                PaymentRebroadcast::Open,
                PaymentRebroadcast::Open,
                PaymentRebroadcast::Held,
            ];
            let run = run_wait(
                wait_of(kind, 1000, Some(ASKS)),
                100_000,
                &[],
                Read::NonceUnused,
                Some(&later),
            );
            assert_eq!((run.answer, run.reads, run.rebroadcasts), ("found", 4, 4));
        }
    }

    /// Only the answer of an unused nonce is followed by a re-broadcast: a plain error, another undetermined
    /// answer, "not sent" and a found payment are not.
    #[test]
    fn only_the_answer_of_an_unused_nonce_is_followed_by_a_rebroadcast() {
        let held = [PaymentRebroadcast::Held];
        let script = [Read::Fails, Read::Undetermined, Read::NotSent, Read::Fails, Read::Found];
        let run = run_wait(
            wait_of(UNANSWERED, 1000, Some(ASKS)),
            100_000,
            &script,
            Read::Fails,
            Some(&held),
        );
        assert_eq!((run.answer, run.reads, run.rebroadcasts), ("found", 5, 0));

        let script = [Read::Undetermined, Read::NotSent, Read::NotSent];
        let run = run_wait(
            wait_of(UNANSWERED, 1000, Some(ASKS)),
            100_000,
            &script,
            Read::Fails,
            Some(&held),
        );
        assert_eq!((run.answer, run.reads, run.rebroadcasts), ("not sent", 3, 0));
    }

    /// A payment keeps its ends when the coin answers that another transaction has the nonce, or that the broadcast
    /// was not made: the read alone ends the wait within the bound, and the asks after the bound end the wait of a
    /// maker payment without a broadcast.
    #[test]
    fn a_payment_that_is_not_broadcast_again_keeps_the_ends_of_its_wait() {
        for answer in [PaymentRebroadcast::NonceTaken, PaymentRebroadcast::NotMade] {
            let script = [Read::NonceUnused; 7].into_iter().chain([Read::Found]);
            let script: Vec<Read> = script.collect();
            let answers = [answer; 8];
            let run = run_wait(
                wait_of(UNANSWERED, 1000, Some(ASKS)),
                100_000,
                &script,
                Read::Fails,
                Some(&answers),
            );
            assert_eq!((run.answer, run.reads, run.rebroadcasts), ("found", 8, 7));

            let run = run_wait(
                wait_of(UNANSWERED, -10, Some(ASKS)),
                100_000,
                &[],
                Read::NonceUnused,
                Some(&answers),
            );
            assert_eq!((run.answer, run.reads, run.rebroadcasts), ("no node took it", ASKS, 0));
        }
    }

    /// The two lines of a claim or a refund that could not be broadcast again at once name the swap, the step and
    /// the coin.
    #[test]
    fn the_lines_of_a_rebroadcast_that_was_not_made_at_once() {
        let uuid = Uuid::new_v4();
        let claim = FailedSendStep {
            role: "maker",
            step: "claim",
        };
        assert_eq!(
            rebroadcast_after_bound_line(&uuid, claim, "ETH"),
            format!(
                "Swap {uuid} (maker claim, ETH): no node holds the transaction of the failed send; it could not be \
                 broadcast again within the bound, and it was broadcast again now"
            )
        );
        assert_eq!(
            nonce_taken_line(&uuid, claim, "ETH"),
            format!(
                "Swap {uuid} (maker claim, ETH): another transaction of the address has the nonce of the transaction \
                 of the failed send; that transaction was not sent again"
            )
        );
    }

    /// A coin without the op broadcasts nothing, and the wait goes on with the answers of the read.
    #[test]
    fn a_coin_without_the_rebroadcast_keeps_the_answers_of_the_read() {
        let script = [Read::NonceUnused, Read::NonceUnused, Read::Found];
        let run = run_wait(
            wait_of(UNANSWERED, 1000, Some(ASKS)),
            100_000,
            &script,
            Read::Fails,
            None,
        );
        assert_eq!((run.answer, run.reads, run.rebroadcasts), ("found", 3, 2));
    }

    /// A send that every asked node refused is never broadcast again, and the answer of an unused nonce reads as
    /// "not sent" for it: two of them in a row end the wait, within the bound and after it, and any other answer
    /// between them starts the two again.
    #[test]
    fn a_send_that_every_node_refused_is_not_broadcast_again_and_reads_as_not_sent() {
        let held = [PaymentRebroadcast::Held];
        for bound_in_secs in [1000, -10] {
            let wait = wait_of(REFUSED_BY_ALL, bound_in_secs, Some(ASKS));
            let run = run_wait(wait, 100_000, &[], Read::NonceUnused, Some(&held));
            assert_eq!((run.answer, run.reads, run.rebroadcasts), ("not sent", 2, 0));

            let script = [Read::NonceUnused, Read::Fails];
            let run = run_wait(wait, 100_000, &script, Read::NonceUnused, Some(&held));
            assert_eq!(
                (run.answer, run.reads, run.rebroadcasts),
                ("not sent after the bound", 4, 0)
            );

            let script = [Read::NonceUnused, Read::Found];
            let run = run_wait(wait, 100_000, &script, Read::NonceUnused, Some(&held));
            assert_eq!((run.answer, run.reads, run.rebroadcasts), ("found", 2, 0));
        }
    }

    /// After the bound nothing is broadcast again, and the wait of a maker payment ends when the read answered the
    /// unused nonce the given number of times in a row.
    #[test]
    fn after_the_bound_nothing_is_broadcast_again_and_a_maker_wait_ends_after_its_asks() {
        let held = [PaymentRebroadcast::Held];
        for kind in [None, UNANSWERED, Some(FailedBroadcastKind::NodeAlreadyHasIt)] {
            let run = run_wait(
                wait_of(kind, -10, Some(ASKS)),
                100_000,
                &[],
                Read::NonceUnused,
                Some(&held),
            );
            assert_eq!((run.answer, run.reads, run.rebroadcasts), ("no node took it", ASKS, 0));
        }
    }

    /// Any other answer of the read starts the count of the asks again.
    #[test]
    fn another_answer_starts_the_count_of_the_asks_again() {
        let unused = Read::NonceUnused;
        for other in [Read::Fails, Read::Undetermined, Read::NotSent] {
            let script = [unused, unused, unused, unused, other];
            let run = run_wait(wait_of(UNANSWERED, -10, Some(ASKS)), 100_000, &script, unused, None);
            assert_eq!(
                (run.answer, run.reads),
                ("no node took it", ASKS + 4 + 1),
                "another answer did not start the count again"
            );
        }
        let script = [unused, unused, unused, unused, Read::Found];
        let run = run_wait(wait_of(UNANSWERED, -10, Some(ASKS)), 100_000, &script, unused, None);
        assert_eq!((run.answer, run.reads), ("found", 5));
    }

    /// An ask made within the bound does not count: the transaction is broadcast again at each of them, and the
    /// wait of a maker payment does not end after its number of asks.
    #[test]
    fn asks_within_the_bound_are_followed_by_a_rebroadcast_and_do_not_count() {
        let run = run_wait(
            wait_of(UNANSWERED, 1000, Some(ASKS)),
            2,
            &[],
            Read::NonceUnused,
            Some(&[]),
        );
        assert_eq!(run.answer, "undetermined at the cap");
        assert!(
            run.reads > 4 * ASKS,
            "the wait did not ask well above its number of asks"
        );
        assert_eq!(
            run.rebroadcasts, run.reads,
            "an ask within the bound was not followed by a re-broadcast"
        );
    }

    /// The wait of a taker payment has no number of asks that ends it: after the bound it goes on to the refund
    /// deadline, and nothing is broadcast again.
    #[test]
    fn a_wait_without_a_number_of_asks_runs_to_the_refund_deadline() {
        let held = [PaymentRebroadcast::Held];
        let run = run_wait(wait_of(UNANSWERED, -10, None), 2, &[], Read::NonceUnused, Some(&held));
        assert_eq!(run.answer, "undetermined at the cap");
        assert!(
            run.reads > 4 * ASKS,
            "the wait did not ask well above the asks of a maker payment"
        );
        assert_eq!(run.rebroadcasts, 0);
    }

    /// The WARN line of the slow phase of the wait of a payment after a failed send has the text it had.
    #[test]
    fn the_line_of_the_slow_phase_of_a_payment_keeps_its_text() {
        let uuid = Uuid::new_v4();
        assert_eq!(
            failed_send_slow_phase_line(&uuid, "maker", "ETH", &LINE_PACING, "the nodes disagree"),
            format!(
                "Swap {uuid} (maker payment, ETH): whether the payment of the failed send exists stayed \
                 undetermined; no new payment is signed, and the chain is asked every 13 s; kind of the last error: \
                 the nodes disagree"
            )
        );
    }

    /// CRD ch.51 §51.6M R142 item 5: the wait of a fee, a claim or a refund ends at its cap in the fast phase,
    /// before the next pause. The wait of a payment runs the attempts of its fast phase as it did, and ends at the
    /// cap in its slow phase.
    #[test]
    fn a_wait_whose_cap_bounds_the_fast_phase_ends_there() {
        let payment = wait_of(UNANSWERED, 1000, Some(ASKS));
        let run = run_wait(payment, 0, &[], Read::Undetermined, None);
        assert_eq!(
            (run.answer, run.reads),
            ("undetermined at the cap", QUICK.fast_attempts)
        );

        let capped = FailedSendWait {
            cap_ends_fast_phase: true,
            ..payment
        };
        let run = run_wait(capped, 0, &[], Read::Undetermined, None);
        assert_eq!((run.answer, run.reads), ("undetermined at the cap", 1));

        // An answer that decides the question ends the wait at the cap as anywhere.
        let run = run_wait(capped, 0, &[Read::Found], Read::Undetermined, None);
        assert_eq!((run.answer, run.reads), ("found", 1));

        // Ahead of the cap the wait runs both phases.
        let undetermined = Read::Undetermined;
        let script = [undetermined, undetermined, undetermined, undetermined, Read::Found];
        let run = run_wait(capped, 100_000, &script, Read::Fails, None);
        assert_eq!((run.answer, run.reads), ("found", 5));
    }
}
