//! A refund of the node's own payment of a swap of version two sent on one host's answer (CRD ch.52, the status note
//! of 2026-12-22 after R34, items 1 to 10; the legacy rule is CRD ch.51 §51.6G, status note of 2026-12-19, which this
//! module follows where it does not say otherwise).
//!
//! - The taker's refund of its funding before the funding lock time reveals the taker's own secret: it is never sent
//!   on one answer. Its attempt runs strict, also inside a relaxing scope ([`on_funding_branch`]).
//! - The maker's look at the taker payment reads the counterparty's payment and stays strict ([`strict`]).
//! - A refund step of a swap's run allows one more attempt in a relaxing scope at the bound of its wait, only when
//!   the reads of its last attempt waited for too few answers ([`one_more_attempt_at_bound`]). A refund sent in it
//!   ends the run with its existing abort reason, whose text names the refund ([`refund_sent_on_one_host`]); a send
//!   in it that failed with a kept transaction writes the entry of a legacy run ([`refund_send_failed_on_one_host`]).
//!   A refund gate that one host answers with "not yet" in that attempt is a wait with growing pauses, until 30 days
//!   after the lock time of the refunded payment ([`waited_on_single_not_yet`]).
//! - The follow-up looks at such refunds of finished swaps of version two too, and at their claims until an agreed
//!   read shows them confirmed ([`V2FollowFacts`]).
//! - `recovered_later` is given for a finished swap of version two that failed; a claim counts only once confirmed,
//!   and the filter of the claims depends on the role ([`recovered_later_of_v2`]).

use super::maker_swap_v2::{MakerSwapDbRepr, MakerSwapEvent};
use super::one_host_followup::{one_host_refund_text, OneHostTry};
use super::recovery_record::{load_attempts, log_error, record_run_refund_failure, recovered_later_of,
                             run_refund_on_one_host, write_run_refund_on_one_host, RecoveredLater, RecoveryEntry};
use super::swap_v2_common::{AbortReason, CappedRead, FundingRefundBranch, MakerSwapStorage, TakerSwapStorage,
                            REFUND_RETRY_SECS};
use super::taker_swap_v2::{TakerSwapDbRepr, TakerSwapEvent};
use super::{RecoveredSwapAction, RecoveryStages, MAKER_SWAP_V2_TYPE, TAKER_SWAP_V2_TYPE};
use coins::one_host_refund::{within, OneHostScope};
use coins::{Transaction, TransactionEnum, TransactionErr};
use common::executor::Timer;
use common::log::id_for_log;
use mm2_core::mm_ctx::MmArc;
use mm2_state_machine::storable_state_machine::StateMachineStorage;
use std::future::Future;
use uuid::Uuid;

/// Runs `read` strict: inside a watching scope of its own, so that no read of it takes a single host's answer, also
/// when it is polled inside a relaxing scope. Its single answers and the reasons of its undetermined reads are counted
/// in that scope of its own only.
pub(super) async fn strict<F: Future>(read: F) -> F::Output { within(OneHostScope::watching(), read).await }

/// Runs `attempt`, one attempt of the taker's refund of its funding on `branch`, which the attempt decided before its
/// first read. The refund before the funding lock time reveals the taker's own secret: its attempt runs strict
/// ([`strict`]), never counts as a try on one host's answer and never carries `sent_on_one_host`. The timelock refund
/// runs in the scope it is polled in.
pub(super) async fn on_funding_branch<F: Future>(branch: &FundingRefundBranch, attempt: F) -> F::Output {
    match branch {
        FundingRefundBranch::Secret => strict(attempt).await,
        FundingRefundBranch::Timelock => attempt.await,
    }
}

/// Asked by a refund step of a swap's run once the bound of its wait is reached: `true` once, when the last attempt
/// gave no answer the step may act on only because its reads were undetermined for too few answers
/// ([`OneHostTry::start_at_cap`]); the step then makes one more attempt, in a relaxing scope. `plain_unanswered` is
/// `false` for an attempt that ended otherwise: a spend without the secret and saved events without the read's inputs
/// end the step as before.
pub(super) fn one_more_attempt_at_bound(one_host: &mut OneHostTry, plain_unanswered: bool) -> bool {
    plain_unanswered && one_host.start_at_cap()
}

/// Asked by a refund step of a swap's run after an attempt whose read `read` gave no answer the step may act on,
/// before the step counts it toward its bound; `lock_time` is the lock time of the payment the step refunds. `true`,
/// after a pause, when `read` is the refund gate and its single host's "not yet" is a wait of the one more attempt
/// ([`OneHostTry::waits_on_single_not_yet`], which logs it naming the swap `uuid` and `ticker`): the step then makes
/// its next attempt in the same relaxing scope. The first pause is [`REFUND_RETRY_SECS`], as for the step's other
/// waits, and the later ones grow. A pause is slept in steps of [`REFUND_RETRY_SECS`]; once the node of `ctx` is
/// stopping, it ends after its current step, so the step reads no less often than its other waits do. `false`: the
/// step goes on as before, also once the wait has reached its end.
pub(super) async fn waited_on_single_not_yet(
    ctx: &MmArc,
    one_host: &mut OneHostTry,
    read: CappedRead,
    uuid: &Uuid,
    ticker: &str,
    lock_time: u64,
) -> bool {
    if !read.is_gate() {
        return false;
    }
    let step = REFUND_RETRY_SECS as f64;
    let Some(mut left) = one_host.waits_on_single_not_yet(uuid, ticker, lock_time, common::now_ms() / 1000, step)
    else {
        return false;
    };
    while left > 0. {
        let slice = left.min(step);
        Timer::sleep(slice).await;
        left -= slice;
        if ctx.is_stopping() {
            break;
        }
    }
    true
}

/// Asked by a refund step of a swap's run after the refund `refund` on `ticker` was sent and a server accepted it.
/// When a read of the step took a single host's answer, the run writes the entry of the refund (origin `swap`,
/// `accepted`, with `sent_on_one_host`), notes it for the follow-up, and the answer is the text of the abort the step
/// ends with: its existing reason, whose text names the refund and says that it waits for its confirmation. The one
/// warning of the step is logged by [`OneHostTry::took_single`]. `None`: the step goes on as before.
pub(super) async fn refund_sent_on_one_host<Tx: Transaction + Sync>(
    ctx: &MmArc,
    uuid: &Uuid,
    ticker: &str,
    one_host: &mut OneHostTry,
    refund: &Tx,
) -> Option<String> {
    if !one_host.took_single(uuid, ticker) {
        return None;
    }
    let text = one_host_refund_text(ticker, &refund.tx_hash());
    write_run_refund_on_one_host(ctx, uuid, run_refund_on_one_host(ticker, refund)).await;
    Some(text)
}

/// Asked by a refund step of a swap's run after the send of its refund failed (`failed`). When a read of the step took
/// a single host's answer, the step's one warning is logged ([`OneHostTry::took_single`]) and, when the error kept the
/// transaction, the run writes its entry as a legacy run does ([`record_run_refund_failure`]): origin `swap`,
/// `unknown`, with `sent_on_one_host`, the kept transaction and the text of the abort reason, noted for the
/// follow-up. A failed send on agreed reads writes nothing, as before.
pub(super) async fn refund_send_failed_on_one_host(
    ctx: &MmArc,
    uuid: &Uuid,
    ticker: &str,
    one_host: &mut OneHostTry,
    failed: &FailedRefundSend,
) {
    if !one_host.took_single(uuid, ticker) {
        return;
    }
    let text = failed.reason.to_string();
    record_run_refund_failure(ctx, uuid, ticker, failed.kept.clone(), &text, true).await;
}

/// A refund send of a swap of version two that failed: the abort reason of the step and the transaction the error of
/// the send kept, if any (a node that did not answer may still have taken it).
pub(super) struct FailedRefundSend {
    pub(super) reason: AbortReason,
    pub(super) kept: Option<TransactionEnum>,
}

impl FailedRefundSend {
    /// The failure of a refund send that ended with `error`; `reason` builds the abort reason from the error's text.
    /// It is boxed, as the attempt variants that hold it are much larger than the others.
    pub(super) fn of(error: &TransactionErr, reason: impl FnOnce(String) -> AbortReason) -> Box<FailedRefundSend> {
        Box::new(FailedRefundSend {
            reason: reason(format!("{:?}", error)),
            kept: error.get_tx(),
        })
    }

    /// Notes the failed send of the refund on `ticker` in `trace`, with the kept transaction, so that the entry of the
    /// attempt (`unknown`) holds it (CRD ch.51 R101 item 3, R115 item 3).
    pub(super) fn note_in(&self, trace: &RecoveryStages, ticker: &str) {
        trace.send_failed(RecoveredSwapAction::RefundedMyPayment, ticker, self.kept.clone());
    }
}

/// What the follow-up of refunds sent on one host's answer needs of a swap of version two.
#[derive(Debug, PartialEq)]
pub(super) struct V2FollowFacts {
    /// The ticker of the node's own payment: the maker coin of a maker swap, the taker coin of a taker swap.
    pub(super) ticker: String,
    /// The lock time of the refunded payment, in seconds since the epoch: the maker payment at twice the lock
    /// duration after the start, the taker funding at three times, the taker payment at once.
    pub(super) lock: u64,
    /// Whether the swap failed: its last event is not `Completed`. `Aborted` and the refunded ends count as failed.
    pub(super) failed: bool,
    /// The ticker of the counterparty's payment, on which a claim is made: the taker coin of a maker swap, the maker
    /// coin of a taker swap.
    pub(super) claim_ticker: String,
    /// The lock time of the maker payment, in seconds since the epoch: twice the lock duration after the start. The
    /// window of a claim starts at it.
    pub(super) claim_lock: u64,
}

/// The lock time of the maker payment of a swap of version two started at `started_at` with `lock_duration`.
fn maker_payment_lock(started_at: u64, lock_duration: u64) -> u64 {
    started_at.saturating_add(lock_duration.saturating_mul(2))
}

/// The facts of a maker swap of version two.
pub(super) fn maker_follow_facts(repr: &MakerSwapDbRepr) -> V2FollowFacts {
    V2FollowFacts {
        ticker: repr.maker_coin.clone(),
        lock: maker_payment_lock(repr.started_at, repr.lock_duration),
        failed: !matches!(repr.events.last(), Some(MakerSwapEvent::Completed)),
        claim_ticker: repr.taker_coin.clone(),
        claim_lock: maker_payment_lock(repr.started_at, repr.lock_duration),
    }
}

/// The facts of a taker swap of version two. The refunded payment is the one of the last refund-required event: the
/// taker payment, or the funding; a swap without such an event takes the funding, whose lock time is the later one.
pub(super) fn taker_follow_facts(repr: &TakerSwapDbRepr) -> V2FollowFacts {
    let times = repr
        .events
        .iter()
        .rev()
        .find_map(|event| match event {
            TakerSwapEvent::TakerPaymentRefundRequired { .. } => Some(1),
            TakerSwapEvent::TakerFundingRefundRequired { .. } => Some(3),
            _ => None,
        })
        .unwrap_or(3);
    V2FollowFacts {
        ticker: repr.taker_coin.clone(),
        lock: repr.started_at.saturating_add(repr.lock_duration.saturating_mul(times)),
        failed: !matches!(repr.events.last(), Some(TakerSwapEvent::Completed)),
        claim_ticker: repr.maker_coin.clone(),
        claim_lock: maker_payment_lock(repr.started_at, repr.lock_duration),
    }
}

/// Whether the swap of `facts` is a candidate of the follow-up at `now` (seconds since the epoch): it failed, and the
/// lock time of its refunded payment, or the lock time of the maker payment for a pending claim, is at most
/// `window_secs` ago. Its recovery record is read by the follow-up, which leaves a swap that has neither a pending
/// refund nor a pending claim.
pub(super) fn v2_followup_candidate(facts: &V2FollowFacts, now: u64, window_secs: u64) -> bool {
    let within = |lock: u64| lock.saturating_add(window_secs) >= now;
    facts.failed && (within(facts.lock) || within(facts.claim_lock))
}

/// The type of the swap `uuid` when it is a swap of version two. A node without the swap index answers `None`.
pub(super) async fn v2_swap_type(ctx: &MmArc, uuid: &Uuid) -> Option<u8> {
    #[cfg(not(target_arch = "wasm32"))]
    ctx.sqlite_connection.as_option()?;
    let swap_type = super::swap_v2_rpcs::get_swap_type(ctx, uuid).await.ok().flatten()?;
    (swap_type == MAKER_SWAP_V2_TYPE || swap_type == TAKER_SWAP_V2_TYPE).then_some(swap_type)
}

/// The facts of the swap of version two `uuid` of `swap_type`, read from its stored record.
pub(super) async fn load_v2_follow_facts(ctx: &MmArc, uuid: Uuid, swap_type: u8) -> Result<V2FollowFacts, String> {
    if swap_type == MAKER_SWAP_V2_TYPE {
        let repr = MakerSwapStorage::new(ctx.clone())
            .get_repr(uuid)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(maker_follow_facts(&repr));
    }
    let repr = TakerSwapStorage::new(ctx.clone())
        .get_repr(uuid)
        .await
        .map_err(|e| e.to_string())?;
    Ok(taker_follow_facts(&repr))
}

/// The finished swaps of version two that the follow-up looks at from the start of the node at `now` (seconds since
/// the epoch), by [`v2_followup_candidate`]. A swap whose record cannot be read is left out.
#[cfg(not(target_arch = "wasm32"))]
pub(super) async fn v2_followup_candidates(ctx: &MmArc, now: u64, window_secs: u64) -> Vec<Uuid> {
    if ctx.sqlite_connection.as_option().is_none() {
        return Vec::new();
    }
    let finished = match super::swap_v2_common::get_finished_v2_swap_uuids(ctx) {
        Ok(finished) => finished,
        Err(e) => {
            common::log::debug!(
                "the finished swaps of version two could not be listed for the follow-up: {}",
                e
            );
            return Vec::new();
        },
    };
    let mut candidates = Vec::new();
    for (uuid, swap_type) in finished {
        if let Ok(facts) = load_v2_follow_facts(ctx, uuid, swap_type).await {
            if v2_followup_candidate(&facts, now, window_secs) {
                candidates.push(uuid);
            }
        }
    }
    candidates
}

/// The browser build has no stored records of swaps of version two.
#[cfg(target_arch = "wasm32")]
pub(super) async fn v2_followup_candidates(_ctx: &MmArc, _now: u64, _window_secs: u64) -> Vec<Uuid> { Vec::new() }

/// Whether a swap of version two whose stored record is finished as `finished` and whose last event is `Completed` as
/// `last_completed` failed: it is finished and its last event is not `Completed`. `Aborted` and the refunded ends count
/// as failed, as a refunded legacy swap does; the transition kinds of the run are not asked.
pub(super) fn v2_swap_failed(finished: bool, last_completed: bool) -> bool { finished && !last_completed }

/// Whether `event` is the `Completed` end of a maker swap of version two.
pub(super) fn maker_completed(event: Option<&MakerSwapEvent>) -> bool {
    matches!(event, Some(MakerSwapEvent::Completed))
}

/// Whether `event` is the `Completed` end of a taker swap of version two.
pub(super) fn taker_completed(event: Option<&TakerSwapEvent>) -> bool {
    matches!(event, Some(TakerSwapEvent::Completed))
}

/// The member `recovered_later` from the entries `attempts` of a finished swap of version two that failed (CRD ch.52,
/// the status note of 2026-12-22 after R34, item 8), of the swap type `swap_type` ([`MAKER_SWAP_V2_TYPE`] or
/// [`TAKER_SWAP_V2_TYPE`]).
///
/// The claim filter of a swap of version two is this one place. A claim counts only once an agreed read showed it
/// confirmed (`confirmed_at`, set by the follow-up): only then did it take the counterparty's payment. A claim is an
/// entry of the claim action with a recorded transaction.
///
/// - The taker: its recovery sends the claim of the maker payment only after the maker spent the taker payment, so
///   every refund of a swap whose record holds a claim lost. Such a record shows only a confirmed claim, whatever its
///   `broadcast`, and never a refund.
/// - The maker: since claim care by chain time, step A2, the maker's recovery also sends a claim, the recorded claim
///   of the taker payment at the 30-day end of its care, so the earlier premise that the maker's recovery of version
///   two sends refunds only no longer holds. Its recovery refunds the maker payment only after the taker's refund of
///   the taker payment is confirmed, that is after the claim lost. So a confirmed claim is the member; otherwise the
///   claims that are not confirmed are left out, and the refund after a lost claim shows.
///
/// Without such a claim the entries are taken as for a legacy swap ([`recovered_later_of`]): the newest confirmed
/// one, else the newest `accepted` or `found` one; an entry with `sent_on_one_host` only once it has `confirmed_at`.
/// A type that is not the maker's takes the taker's rule, the stricter one.
pub(super) fn recovered_later_of_v2(attempts: &[RecoveryEntry], swap_type: u8) -> Option<RecoveredLater> {
    let is_claim =
        |entry: &RecoveryEntry| entry.action == Some(RecoveredSwapAction::SpentOtherPayment) && entry.tx_hash.is_some();
    if !attempts.iter().any(is_claim) {
        return recovered_later_of(attempts, false);
    }
    let confirmed: Vec<RecoveryEntry> = attempts
        .iter()
        .filter(|entry| is_claim(entry) && entry.confirmed_at.is_some())
        .cloned()
        .collect();
    if swap_type == MAKER_SWAP_V2_TYPE && confirmed.is_empty() {
        let without_claims: Vec<RecoveryEntry> = attempts.iter().filter(|entry| !is_claim(entry)).cloned().collect();
        return recovered_later_of(&without_claims, false);
    }
    recovered_later_of(&confirmed, false)
}

/// The member `recovered_later` of an answer that carries the swap of version two `uuid` of the swap type
/// `swap_type`: present for a swap that `failed` ([`v2_swap_failed`]) and whose recovery record holds such an entry
/// ([`recovered_later_of_v2`], whose claim filter depends on the role). The record is read for such a swap only. A
/// record that cannot be read gives no member and one log line; the answer is given all the same.
pub(super) async fn recovered_later_for_v2_answer(
    ctx: &MmArc,
    uuid: &Uuid,
    swap_type: u8,
    failed: bool,
) -> Option<RecoveredLater> {
    if !failed {
        return None;
    }
    match load_attempts(ctx, uuid).await {
        Ok(attempts) => recovered_later_of_v2(&attempts, swap_type),
        Err(reason) => {
            log_error(format!(
                "Swap {}: the recovery record could not be read, so the answer has no member recovered_later: {}",
                id_for_log(uuid),
                reason
            ));
            None
        },
    }
}
