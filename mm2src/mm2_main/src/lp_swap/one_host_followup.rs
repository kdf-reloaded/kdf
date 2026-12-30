//! A refund of the node's own payment sent on one host's answer (CRD ch.51 §51.6G, status note of 2026-12-19).
//!
//! - [`OneHostTry`] is the scope of the reads of a swap's refund step. At the cap of the step, when its reads waited
//!   only because too few hosts answered, it allows one more attempt in which a read toward the send may take a single
//!   host's answer. Inside that attempt, a refund gate that one host answers with "not yet" is a wait with growing
//!   pauses, which ends 30 days after the lock time of the refunded payment.
//! - The follow-up is one task of the node. Every round it looks at the refunds of legacy swaps that were sent on one
//!   host's answer and are not confirmed yet ([`unconfirmed_one_host_refunds`]):
//!   - a refund that agreed reads show confirmed gets `confirmed_at`;
//!   - a refund that no host that answers knows is broadcast again from its recorded bytes; nothing is built or signed;
//!   - a refund that an agreed read shows mined and failed, and a payment that an agreed read shows spent by another
//!     transaction, get one warning each and are left alone until the node stops;
//!   - every other answer waits for the next round. A refund whose look at the own payment ended in an error in
//!     [`FAILED_LOOKS_BEFORE_WARNING`] rounds in a row gets one warning in this run of the node, and is still looked
//!     at.
//!
//!   A refund of a swap of version two is confirmed only by the agreed read of its own confirmation; when that read
//!   does not show it confirmed, it is handled as a refund whose own payment is not spent (CRD ch.52, the status
//!   note of 2026-12-22 after R34, item 7).
//!
//!   A claim of a swap of version two that failed is read the same way until an agreed read shows it confirmed; only
//!   then does it count in `recovered_later` (item 8). Nothing is sent for a claim, and a claim that was mined and
//!   failed gets one warning and is left alone.
//!
//!   The task needs only the coin of the refund and waits while it is not enabled. A check holds the mark of a running
//!   recovery and not the swap lock, and writes only the recovery record. An entry whose own payment has a lock time
//!   more than the window ago is not looked at.

use super::evidence_wait::{doubling_pause_secs, SECRET_REREAD_CAP_SECS};
use super::one_host_v2::{load_v2_follow_facts, v2_swap_type};
use super::recovery_record::{load_attempts, log_info, log_warn, record_confirmed_claim, record_confirmed_refund,
                             unconfirmed_claims, unconfirmed_one_host_refunds, warn_one_host, RecordedTx};
use super::swap_v2_common::RecoveryInFlight;
use super::taker_swap::{spend_is_final, REOPEN_LOOKBACK_SECS};
use super::{lock_ignoring_poison, MakerSwap, MakerSwapEvent, SavedSwap, SavedSwapIo, SwapsContext, TakerSwap,
            TakerSwapEvent, TransactionIdentifier, WAIT_CONFIRM_INTERVAL};
use coins::broadcast_watch::RecordedRebroadcast;
use coins::one_host_refund::{within, OneHostScope};
use coins::swap_evidence::{is_failed_send_nonce_unused, is_mined_and_failed};
use coins::{lp_coinfind, FoundSwapTxSpend, KeptTransactionState, MmCoinEnum};
use common::executor::Timer;
use common::log::{debug, id_for_log};
use common::now_ms;
use futures::compat::Future01CompatExt;
use futures::future::{BoxFuture, FutureExt};
use mm2_core::mm_ctx::MmArc;
use rpc::v1::types::Bytes as BytesJson;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use uuid::Uuid;

/// The scope of the reads of one refund step of a swap's run, and its one more attempt on one host's answer.
pub(super) struct OneHostTry {
    scope: Arc<OneHostScope>,
    /// Whether the one more attempt has started.
    tried: bool,
    /// Whether the warning of a single answer is logged.
    warned: bool,
    /// The number of pauses so far of the one more attempt's wait on one host's "not yet" of the refund gate: 1 with
    /// the first wait of the attempt, 0 before it.
    not_yet_round: u32,
    /// Whether that wait reached its end ([`single_not_yet_wait_ends`]).
    not_yet_ended: bool,
}

/// Whether the wait of the one more attempt on one host's "not yet" of the refund gate
/// ([`OneHostTry::waits_on_single_not_yet`]) ends at `now`: at and after [`REOPEN_LOOKBACK_SECS`] (30 days) after
/// `lock_time`, the lock time of the payment the step refunds (both in seconds since the epoch). It is measured from
/// the lock time and not from the start of the wait, so a restart of the node does not move it. This is the one place
/// that decides the end of that wait; before it, the wait ends only when the gate opens or a read ends in another way.
pub(super) fn single_not_yet_wait_ends(lock_time: u64, now: u64) -> bool {
    now >= lock_time.saturating_add(REOPEN_LOOKBACK_SECS)
}

/// The pause after the wait number `round` (counted from 1) on one host's "not yet" of the refund gate: `first_secs`,
/// the pause of the step's other waits on that gate, doubled with each round, and at most [`SECRET_REREAD_CAP_SECS`].
pub(super) fn single_not_yet_pause_secs(first_secs: f64, round: u32) -> f64 {
    doubling_pause_secs(first_secs, round, SECRET_REREAD_CAP_SECS)
}

impl OneHostTry {
    /// A watching scope: nothing is relaxed until [`OneHostTry::start_at_cap`] says so.
    pub(super) fn new() -> Self {
        OneHostTry {
            scope: OneHostScope::watching(),
            tried: false,
            warned: false,
            not_yet_round: 0,
            not_yet_ended: false,
        }
    }

    /// Asked by a refund step at the time `now` (seconds) after a read of its refund gate that gave no answer the step
    /// may act on; `lock_time` is the lock time of the payment the step refunds, and `first_pause_secs` the pause of
    /// the step's other waits on its gate. `Some(pause)` when the read belongs to the one more attempt and ended
    /// undetermined only because exactly one host answered, with no answer against it, and that host said that the
    /// lock time has not passed: inside the one more attempt that is a wait, as a determined "not yet" is (CRD ch.51
    /// §51.6G, status note of 2026-12-19, item 2, which CRD ch.52, the status note of 2026-12-22 after R34, keeps).
    /// The step then sleeps `pause` seconds and reads the gate again in the relaxing scope, and does not end at its
    /// bound. The pauses grow ([`single_not_yet_pause_secs`]) and never run past the end of the wait. The first wait
    /// of the step is logged at info, naming the swap `uuid` and `coin`, the later ones at debug.
    ///
    /// `None`: the step goes on as without that wait. So it does once the wait has reached its end
    /// ([`single_not_yet_wait_ends`]): it then ends as at the end of its one more attempt. That end is logged once at
    /// info.
    pub(super) fn waits_on_single_not_yet(
        &mut self,
        uuid: &Uuid,
        coin: &str,
        lock_time: u64,
        now: u64,
        first_pause_secs: f64,
    ) -> Option<f64> {
        if self.not_yet_ended
            || !self.tried
            || !self.scope.one_answer_not_toward_send()
            || !self.scope.only_too_few_answers()
        {
            return None;
        }
        if single_not_yet_wait_ends(lock_time, now) {
            self.not_yet_ended = true;
            log_info(format!(
                "Swap {}: the wait on the answer of one host that the lock time of the refund on {} has not passed \
                 ended {} days after that lock time; the step ends as at the end of its one more attempt",
                id_for_log(uuid),
                coin,
                REOPEN_LOOKBACK_SECS / (24 * 60 * 60)
            ));
            return None;
        }
        self.not_yet_round = self.not_yet_round.saturating_add(1);
        let line = format!(
            "Swap {}: the lock time of the refund on {} has not passed yet, by the answer of one host, the only one \
             that answered; the step waits and reads the refund gate again",
            id_for_log(uuid),
            coin
        );
        if self.not_yet_round == 1 {
            log_info(line);
        } else {
            debug!("{}", line);
        }
        let left = lock_time.saturating_add(REOPEN_LOOKBACK_SECS).saturating_sub(now) as f64;
        Some(single_not_yet_pause_secs(first_pause_secs, self.not_yet_round).min(left))
    }

    /// The scope of the next read, with the reasons noted by the reads before it forgotten.
    pub(super) fn scope_for_read(&self) -> Arc<OneHostScope> {
        self.scope.clear_reasons();
        self.scope.clone()
    }

    /// Asked at the cap of the step: `true` once, when every read since the last [`OneHostTry::scope_for_read`] that
    /// ended undetermined did so because too few hosts answered. From then on the reads are made in a relaxing scope.
    pub(super) fn start_at_cap(&mut self) -> bool {
        if self.tried || !self.scope.only_too_few_answers() {
            return false;
        }
        self.tried = true;
        self.scope = OneHostScope::relaxing();
        true
    }

    /// Whether a read of the step took a single host's answer. The first time it is so, the warning naming the swap
    /// `uuid` and `coin` is logged.
    pub(super) fn took_single(&mut self, uuid: &Uuid, coin: &str) -> bool {
        let took = self.scope.single_answers() > 0;
        if took && !self.warned {
            self.warned = true;
            warn_one_host(uuid, Some(coin));
        }
        took
    }
}

/// One read of two hosts under the two-node rule, as a coin makes it, for the tests of the swap steps: `answers` are
/// what the two hosts say (`None` for a host that does not answer), and the answer `true` leads toward the send of
/// the refund.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(super) async fn read_of_two_hosts(answers: [Option<bool>; 2]) -> Result<bool, String> {
    use coins::swap_evidence::{agree_toward_send, Agreement, SwapEvidencePolicy};
    let policy = SwapEvidencePolicy::TwoNodes {
        hosts: vec!["a.test".to_owned(), "b.test".to_owned()],
    };
    let nodes = [("a.test", answers[0]), ("b.test", answers[1])];
    let read = agree_toward_send(
        &policy,
        &nodes,
        |(label, _)| (*label).to_owned(),
        |(_, answer)| {
            let answer = answer.ok_or_else(|| "no answer".to_owned());
            async move { answer }
        },
        |decision: &bool| *decision,
        |_| false,
        |_| None,
        0,
        |decision: &bool| *decision,
    );
    match read.await {
        Agreement::Agreed { decision, .. } => Ok(decision),
        Agreement::Undetermined(undetermined) => Err(undetermined.to_err_string()),
    }
}

/// The text of the refund-failed event of a run whose refund on `ticker` was sent on one host's answer; it ends with
/// the hash of the refund.
pub(super) fn one_host_refund_text(ticker: &str, tx_hash: &BytesJson) -> String {
    format!(
        "the refund on {} was sent on one host's answer and waits for its confirmation by agreed reads; transaction \
         {:02x}",
        ticker, tx_hash
    )
}

/// Tells the follow-up of `ctx` that the record of `uuid` got a refund sent on one host's answer, or a claim of a swap
/// of version two that is not confirmed yet; the next round looks at it.
pub(super) fn note_new_entry(ctx: &MmArc, uuid: Uuid) {
    match SwapsContext::from_ctx(ctx) {
        Ok(swaps_ctx) => {
            lock_ignoring_poison(&swaps_ctx.one_host_refunds).insert(uuid);
        },
        Err(e) => debug!(
            "Swap {}: the follow-up of a refund sent on one host's answer was not told of it: {}",
            id_for_log(&uuid),
            e
        ),
    }
}

/// The swaps noted by [`note_new_entry`] since the last call.
fn take_new_entries(ctx: &MmArc) -> Vec<Uuid> {
    match SwapsContext::from_ctx(ctx) {
        Ok(swaps_ctx) => lock_ignoring_poison(&swaps_ctx.one_host_refunds).drain().collect(),
        Err(_) => Vec::new(),
    }
}

/// The pace and the window of the follow-up, which a test shortens.
#[derive(Clone, Copy)]
pub(crate) struct FollowUpPace {
    /// The time between two rounds.
    pub(crate) round_secs: u64,
    /// The wait between two looks whether the node stops, within the time between two rounds.
    pub(crate) stop_poll_secs: f64,
    /// How long after the lock time of its own payment a swap is looked at.
    pub(crate) window_secs: u64,
    /// The clock, in seconds since the epoch.
    pub(crate) now_secs: fn() -> u64,
    /// One wait; the argument is its length in seconds.
    pub(crate) sleep: fn(f64) -> BoxFuture<'static, ()>,
}

/// The pace of a node: a round every 15 minutes, within 30 days after the lock time of the own payment.
pub(crate) const FOLLOWUP_PACE: FollowUpPace = FollowUpPace {
    round_secs: 15 * 60,
    stop_poll_secs: 5.,
    window_secs: 30 * 24 * 60 * 60,
    now_secs: || now_ms() / 1000,
    sleep: |secs| Timer::sleep(secs).boxed(),
};

/// The swap `swap`, a record of the start, when the follow-up looks at it at `now` (seconds since the epoch): a
/// finished legacy swap that failed, is not a redacted copy, and whose own payment has a lock time at most
/// `window_secs` ago. Its recovery record is read by the task, not here.
pub(crate) fn followup_candidate(swap: &SavedSwap, now: u64, window_secs: u64) -> Option<Uuid> {
    if !swap.is_finished() || swap.is_finished_and_success() || swap.is_redacted_copy() {
        return None;
    }
    let lock = match swap {
        SavedSwap::Maker(saved) => match &saved.events.first()?.event {
            MakerSwapEvent::Started(data) => data.maker_payment_lock,
            _ => return None,
        },
        SavedSwap::Taker(saved) => match &saved.events.first()?.event {
            TakerSwapEvent::Started(data) => data.taker_payment_lock,
            _ => return None,
        },
    };
    (lock.saturating_add(window_secs) >= now).then_some(*swap.uuid())
}

/// Starts the follow-up of the node with the swaps `uuids` found at the start. It runs until the node stops, also
/// without a swap, since a refund sent later joins it.
pub(crate) fn spawn_one_host_followup(ctx: MmArc, uuids: Vec<Uuid>) {
    let follow_up = FollowUp::new(FOLLOWUP_PACE, uuids);
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || common::block_on(follow_up.run(ctx)));
    #[cfg(target_arch = "wasm32")]
    common::executor::spawn(async move { follow_up.run(ctx).await });
}

/// What the follow-up does with a swap after a round.
#[derive(Debug, PartialEq)]
enum SwapEnd {
    /// The swap is looked at again in the next round.
    Again,
    /// The swap has nothing left to follow, or is past the window: it is not looked at again in this run of the node.
    Done,
}

/// What is known of a refund that [`FollowUp::not_spent`] handles; it sets the text of its log lines.
#[derive(Clone, Copy, Debug, PartialEq)]
enum NotShown {
    /// A legacy refund whose own payment is not spent: no host knows the refund.
    Unknown,
    /// A refund of a swap of version two whose agreed read does not show it confirmed yet; nothing else is known.
    NotConfirmed,
}

/// What the follow-up reads of a swap of version two: its unconfirmed refunds sent on one host's answer and its
/// unconfirmed claims, both without those left alone.
#[derive(Clone, Copy)]
struct V2Pending<'a> {
    refunds: &'a [RecordedTx],
    claims: &'a [RecordedTx],
}

/// The own side of a swap, loaded with the coin of its own payment only.
enum OwnSide {
    Maker(Box<MakerSwap>),
    Taker(Box<TakerSwap>),
}

impl OwnSide {
    /// The ticker of the own payment of `saved`.
    fn ticker(saved: &SavedSwap) -> Result<String, String> {
        match saved {
            SavedSwap::Maker(_) => saved.maker_coin_ticker(),
            SavedSwap::Taker(_) => saved.taker_coin_ticker(),
        }
    }

    /// `saved` loaded with `coin` in the place of both coins; only the own payment is read from it.
    fn load(ctx: &MmArc, coin: MmCoinEnum, saved: SavedSwap) -> Result<OwnSide, String> {
        match saved {
            SavedSwap::Maker(saved) => {
                let (swap, _) = MakerSwap::load_from_saved(ctx.clone(), coin.clone(), coin, saved)?;
                Ok(OwnSide::Maker(Box::new(swap)))
            },
            SavedSwap::Taker(saved) => {
                let (swap, _) = TakerSwap::load_from_saved(ctx.clone(), coin.clone(), coin, saved)?;
                Ok(OwnSide::Taker(Box::new(swap)))
            },
        }
    }

    fn lock(&self) -> u64 {
        match self {
            OwnSide::Maker(swap) => swap.own_payment_lock(),
            OwnSide::Taker(swap) => swap.own_payment_lock(),
        }
    }

    async fn spend(&self) -> Result<Option<FoundSwapTxSpend>, String> {
        match self {
            OwnSide::Maker(swap) => swap.own_payment_spend().await,
            OwnSide::Taker(swap) => swap.own_payment_spend().await,
        }
    }
}

/// The number of rounds in a row whose look at the own payment of a refund ended in an error, at which the refund
/// gets its warning that it cannot be checked.
const FAILED_LOOKS_BEFORE_WARNING: u32 = 4;

/// How long one read of the confirmation of a refund of a swap of version two may wait, in seconds.
const V2_CONFIRMATION_READ_SECS: u64 = 60;

/// The state of the follow-up in this run of the node.
pub(crate) struct FollowUp {
    pace: FollowUpPace,
    /// The swaps whose records are looked at in the next round.
    swaps: BTreeSet<Uuid>,
    /// The refunds that got their warning and are left alone until the node stops, by swap and transaction.
    left_alone: HashSet<(Uuid, BytesJson)>,
    /// The rounds in a row whose look at the own payment of a refund ended in an error, by swap and transaction.
    failed_looks: HashMap<(Uuid, BytesJson), u32>,
    /// The refunds that got their warning that they cannot be checked, by swap and transaction.
    warned_unchecked: HashSet<(Uuid, BytesJson)>,
}

impl FollowUp {
    pub(crate) fn new(pace: FollowUpPace, uuids: Vec<Uuid>) -> Self {
        FollowUp {
            pace,
            swaps: uuids.into_iter().collect(),
            left_alone: HashSet::new(),
            failed_looks: HashMap::new(),
            warned_unchecked: HashSet::new(),
        }
    }

    /// Rounds until the node stops.
    async fn run(mut self, ctx: MmArc) {
        loop {
            if ctx.is_stopping() {
                return;
            }
            self.round(&ctx).await;
            let due = (self.pace.now_secs)().saturating_add(self.pace.round_secs);
            while (self.pace.now_secs)() < due {
                if ctx.is_stopping() {
                    return;
                }
                (self.pace.sleep)(self.pace.stop_poll_secs).await;
            }
        }
    }

    /// One round: the swaps noted since the last round join, and each swap is looked at once.
    pub(crate) async fn round(&mut self, ctx: &MmArc) {
        self.swaps.extend(take_new_entries(ctx));
        let swaps: Vec<Uuid> = self.swaps.iter().copied().collect();
        for uuid in swaps {
            if ctx.is_stopping() {
                return;
            }
            if self.check_swap(ctx, uuid).await == SwapEnd::Done {
                self.swaps.remove(&uuid);
            }
        }
    }

    /// Whether the follow-up still looks at `uuid` (for the tests).
    #[cfg(test)]
    pub(crate) fn follows(&self, uuid: &Uuid) -> bool { self.swaps.contains(uuid) }

    /// One look at the unconfirmed refunds of `uuid`.
    async fn check_swap(&mut self, ctx: &MmArc, uuid: Uuid) -> SwapEnd {
        let attempts = match load_attempts(ctx, &uuid).await {
            Ok(attempts) => attempts,
            Err(e) => {
                debug!(
                    "Swap {}: the recovery record could not be read, so it is looked at in the next round: {}",
                    id_for_log(&uuid),
                    e
                );
                return SwapEnd::Again;
            },
        };
        let not_left = |tx: &RecordedTx| !self.left_alone.contains(&(uuid, tx.tx_hash.clone()));
        let pending: Vec<RecordedTx> = unconfirmed_one_host_refunds(&attempts)
            .into_iter()
            .filter(not_left)
            .collect();
        // The claims are read for a swap of version two only (CRD ch.52, the status note of 2026-12-22 after R34,
        // item 8).
        let claims: Vec<RecordedTx> = unconfirmed_claims(&attempts).into_iter().filter(not_left).collect();
        if pending.is_empty() && claims.is_empty() {
            return SwapEnd::Done;
        }
        let saved = match SavedSwap::load_my_swap_from_db(ctx, uuid).await {
            Ok(Some(saved)) if !saved.is_redacted_copy() => saved,
            // A swap of version two has no legacy record (CRD ch.52, the status note of 2026-12-22 after R34, item 7).
            Ok(None) => match v2_swap_type(ctx, &uuid).await {
                Some(swap_type) => {
                    let pending = V2Pending {
                        refunds: &pending,
                        claims: &claims,
                    };
                    return self.check_v2_swap(ctx, uuid, swap_type, pending).await;
                },
                None => return SwapEnd::Done,
            },
            Ok(_) => return SwapEnd::Done,
            Err(e) => {
                debug!(
                    "Swap {}: the saved swap could not be read, so it is looked at in the next round: {}",
                    id_for_log(&uuid),
                    e
                );
                return SwapEnd::Again;
            },
        };
        // A legacy swap is followed for its refunds only.
        if pending.is_empty() {
            return SwapEnd::Done;
        }
        let Ok(ticker) = OwnSide::ticker(&saved) else {
            return SwapEnd::Done;
        };
        // The coin of the refund is waited for.
        let Some(coin) = lp_coinfind(ctx, &ticker).await.ok().flatten() else {
            return SwapEnd::Again;
        };
        // CRD ch.51 R104: a check holds the mark of a running recovery, and a recovery that runs puts it off.
        let Ok(_in_flight) = RecoveryInFlight::enter(uuid) else {
            return SwapEnd::Again;
        };
        let side = match OwnSide::load(ctx, coin.clone(), saved) {
            Ok(side) => side,
            Err(e) => {
                debug!(
                    "Swap {}: the saved swap could not be restored, so its refund is not followed: {}",
                    id_for_log(&uuid),
                    e
                );
                return SwapEnd::Done;
            },
        };
        if side.lock().saturating_add(self.pace.window_secs) < (self.pace.now_secs)() {
            return SwapEnd::Done;
        }
        // A read toward the send of the refund may take one host's answer here too: a single "not spent" is a host
        // that does not know the refund, and leads only to the broadcast of the recorded bytes. A spend or a refund is
        // taken only from agreed reads.
        let found = within(OneHostScope::relaxing(), side.spend()).await;
        for refund in pending.iter().filter(|refund| refund.coin == ticker) {
            self.check_refund(ctx, uuid, &coin, refund, &found).await;
        }
        SwapEnd::Again
    }

    /// One look at `refund` on `coin`, by what the search of the own payment `found`.
    async fn check_refund(
        &mut self,
        ctx: &MmArc,
        uuid: Uuid,
        coin: &MmCoinEnum,
        refund: &RecordedTx,
        found: &Result<Option<FoundSwapTxSpend>, String>,
    ) {
        let ticker = coin.ticker();
        if found.is_ok() {
            self.failed_looks.remove(&(uuid, refund.tx_hash.clone()));
        }
        match found {
            Ok(Some(FoundSwapTxSpend::Refunded(spend))) if spend.tx_hash() == refund.tx_hash => {
                if !spend_is_final(coin, spend, (self.pace.now_secs)()).await {
                    return;
                }
                confirm_refund(ctx, uuid, ticker, refund, "").await;
            },
            // An agreed read of the swap contract shows the own payment refunded, and no node returned the refund's
            // transaction (CRD ch.51, status note of 2026-12-19 after R118). Only the payment's sender can refund it,
            // so this confirms the entry; nothing is sent again.
            Ok(Some(FoundSwapTxSpend::RefundedWithoutTx)) => {
                let how = "; the swap contract shows the own payment refunded";
                confirm_refund(ctx, uuid, ticker, refund, how).await;
            },
            Ok(Some(FoundSwapTxSpend::Refunded(spend) | FoundSwapTxSpend::Spent(spend))) => {
                self.left_alone.insert((uuid, refund.tx_hash.clone()));
                log_warn(format!(
                    "Swap {}: the own payment on {} is spent by {:02x}, not by the refund {:02x} that was sent on one \
                     host's answer; the record stays as it is, and recover_funds_of_swap tells the state of the swap",
                    id_for_log(&uuid),
                    ticker,
                    spend.tx_hash(),
                    refund.tx_hash
                ));
            },
            Ok(None) => self.not_spent(uuid, coin, refund, NotShown::Unknown).await,
            Err(e) => {
                debug!(
                    "Swap {}: the look at the own payment on {} gave no answer, so the refund is looked at in the \
                     next round: {}",
                    id_for_log(&uuid),
                    ticker,
                    e
                );
                self.note_failed_look(uuid, ticker, refund);
            },
        }
    }

    /// Counts one more round in a row whose look at the own payment of `refund` ended in an error. When the count
    /// reaches [`FAILED_LOOKS_BEFORE_WARNING`], the refund gets its warning, once in this run of the node.
    fn note_failed_look(&mut self, uuid: Uuid, ticker: &str, refund: &RecordedTx) {
        let key = (uuid, refund.tx_hash.clone());
        let failed = self.failed_looks.entry(key.clone()).or_insert(0);
        *failed = failed.saturating_add(1);
        if *failed >= FAILED_LOOKS_BEFORE_WARNING && self.warned_unchecked.insert(key) {
            log_warn(format!(
                "the refund on {} of swap {} was sent on one host's answer but cannot be checked; transaction {:02x}; \
                 check it by hand",
                ticker,
                id_for_log(&uuid),
                refund.tx_hash
            ));
        }
    }

    /// One look at the unconfirmed refunds and claims `pending` of the swap of version two `uuid` of `swap_type` (CRD
    /// ch.52, the status note of 2026-12-22 after R34, items 7 and 8).
    ///
    /// - No read of a swap of version two answers "refunded", so a refund is confirmed only by the agreed read of its
    ///   own confirmation; a refund that is not confirmed is read or broadcast again as a legacy refund whose own
    ///   payment is not spent ([`FollowUp::not_spent`], with its own log texts [`NotShown::NotConfirmed`]).
    /// - A claim is confirmed only by the agreed read of its own confirmation as well ([`FollowUp::check_v2_claim`]).
    ///
    /// Each check has its own window and waits for its own coin: the refunds count from the lock time of the refunded
    /// payment, on the own coin; the claims from the lock time of the maker payment, on the counterparty's coin. The
    /// swap is not looked at again once neither has anything pending within its window.
    async fn check_v2_swap(&mut self, ctx: &MmArc, uuid: Uuid, swap_type: u8, pending: V2Pending<'_>) -> SwapEnd {
        let facts = match load_v2_follow_facts(ctx, uuid, swap_type).await {
            Ok(facts) => facts,
            Err(e) => {
                debug!(
                    "Swap {}: the saved swap could not be read, so it is looked at in the next round: {}",
                    id_for_log(&uuid),
                    e
                );
                return SwapEnd::Again;
            },
        };
        // CRD ch.51 R104: a check holds the mark of a running recovery, and a recovery that runs puts it off.
        let Ok(_in_flight) = RecoveryInFlight::enter(uuid) else {
            return SwapEnd::Again;
        };
        let now = (self.pace.now_secs)();
        let within = |lock: u64| lock.saturating_add(self.pace.window_secs) >= now;
        let refunds = if within(facts.lock) { pending.refunds } else { &[] };
        let claims = if within(facts.claim_lock) { pending.claims } else { &[] };
        if refunds.is_empty() && claims.is_empty() {
            return SwapEnd::Done;
        }
        // The coin of the refunds is waited for.
        if !refunds.is_empty() {
            if let Some(coin) = lp_coinfind(ctx, &facts.ticker).await.ok().flatten() {
                for refund in refunds.iter().filter(|refund| refund.coin == facts.ticker) {
                    self.check_v2_refund(ctx, uuid, &coin, refund).await;
                }
            }
        }
        // The coin of the claims is waited for, also while the coin of the refunds is not enabled.
        if !claims.is_empty() {
            if let Some(coin) = lp_coinfind(ctx, &facts.claim_ticker).await.ok().flatten() {
                for claim in claims.iter().filter(|claim| claim.coin == facts.claim_ticker) {
                    self.check_v2_claim(ctx, uuid, &coin, claim).await;
                }
            }
        }
        SwapEnd::Again
    }

    /// One look at the claim `claim` of a swap of version two on `coin`: the agreed read of its own confirmation, at
    /// one confirmation, as for a refund. A claim is never sent again, built or signed here.
    ///
    /// - Confirmed: the entry gets `confirmed_at`, and the claim counts in `recovered_later`.
    /// - Mined and failed: one warning, and the claim is left alone until the node stops; it never counts.
    /// - Any other answer, also an answer of one host alone: nothing is written, and the claim is read again in the
    ///   next round.
    async fn check_v2_claim(&mut self, ctx: &MmArc, uuid: Uuid, coin: &MmCoinEnum, claim: &RecordedTx) {
        let ticker = coin.ticker();
        let wait_until = (self.pace.now_secs)().saturating_add(V2_CONFIRMATION_READ_SECS);
        let read = coin.wait_for_confirmations(&claim.tx_hex.0, 1, false, wait_until, WAIT_CONFIRM_INTERVAL);
        match read.compat().await {
            Ok(()) => {
                let identifier = TransactionIdentifier {
                    tx_hex: claim.tx_hex.clone(),
                    tx_hash: claim.tx_hash.clone(),
                    chain_refund: None,
                };
                record_confirmed_claim(ctx, &uuid, ticker, &identifier, now_ms()).await;
                log_info(format!(
                    "Swap {}: the claim {:02x} on {} is confirmed by agreed reads; it is shown as recovered_later",
                    id_for_log(&uuid),
                    claim.tx_hash,
                    ticker
                ));
            },
            Err(e) if is_mined_and_failed(&e) => {
                self.left_alone.insert((uuid, claim.tx_hash.clone()));
                log_warn(format!(
                    "Swap {}: the claim {:02x} on {} was mined and failed; it did not take the payment and is not \
                     shown as recovered_later",
                    id_for_log(&uuid),
                    claim.tx_hash,
                    ticker
                ));
            },
            Err(e) => debug!(
                "Swap {}: the claim {:02x} on {} is not shown confirmed yet, so it is read again in the next round: {}",
                id_for_log(&uuid),
                claim.tx_hash,
                ticker,
                e
            ),
        }
    }

    /// One look at `refund` of a swap of version two on `coin`: the agreed read of its own confirmation, one
    /// confirmation on a UTXO-based coin as on every other coin. Confirmed: the entry gets `confirmed_at`. Mined and
    /// failed: one warning, and the refund is left alone. Any other answer: [`FollowUp::not_spent`] with
    /// [`NotShown::NotConfirmed`].
    async fn check_v2_refund(&mut self, ctx: &MmArc, uuid: Uuid, coin: &MmCoinEnum, refund: &RecordedTx) {
        let ticker = coin.ticker();
        let wait_until = (self.pace.now_secs)().saturating_add(V2_CONFIRMATION_READ_SECS);
        let read = coin.wait_for_confirmations(&refund.tx_hex.0, 1, false, wait_until, WAIT_CONFIRM_INTERVAL);
        match read.compat().await {
            Ok(()) => confirm_refund(ctx, uuid, ticker, refund, "").await,
            Err(e) if is_mined_and_failed(&e) => {
                self.left_alone.insert((uuid, refund.tx_hash.clone()));
                log_warn(format!(
                    "Swap {}: the refund {:02x} on {}, sent on one host's answer, was mined and failed; the own \
                     payment is not refunded, see recover_funds_of_swap",
                    id_for_log(&uuid),
                    refund.tx_hash,
                    ticker
                ));
            },
            Err(e) => {
                debug!(
                    "Swap {}: the refund {:02x} on {}, sent on one host's answer, is not shown confirmed: {}",
                    id_for_log(&uuid),
                    refund.tx_hash,
                    ticker,
                    e
                );
                self.not_spent(uuid, coin, refund, NotShown::NotConfirmed).await;
            },
        }
    }

    /// The own payment is not spent (legacy), or the refund is not shown confirmed yet (version two, `shown`): the
    /// refund is read when the coin can read a kept transaction, and its recorded bytes are broadcast again when no
    /// host knows it. `shown` sets the text of the log lines only.
    async fn not_spent(&mut self, uuid: Uuid, coin: &MmCoinEnum, refund: &RecordedTx, shown: NotShown) {
        let ticker = coin.ticker();
        if let Ok(kept) = coin.tx_enum_from_bytes(&refund.tx_hex.0) {
            if let Some(read) = coin.read_kept_transaction(&kept) {
                // One answering host that does not know the refund is enough to send its bytes again; a host that
                // knows it, and "mined and failed", come from the coin's reads as before.
                match within(OneHostScope::relaxing(), read.compat()).await {
                    Ok(KeptTransactionState::MinedFailed) => {
                        self.left_alone.insert((uuid, refund.tx_hash.clone()));
                        log_warn(format!(
                            "Swap {}: the refund {:02x} on {}, sent on one host's answer, was mined and failed; the \
                             own payment is not refunded, see recover_funds_of_swap",
                            id_for_log(&uuid),
                            refund.tx_hash,
                            ticker
                        ));
                        return;
                    },
                    Ok(state @ (KeptTransactionState::Held | KeptTransactionState::Gone)) => {
                        if shown == NotShown::NotConfirmed {
                            let what = match state {
                                KeptTransactionState::Held => "a node returns its transaction",
                                _ => "no node returns its transaction and its nonce is used",
                            };
                            debug!(
                                "Swap {}: the refund {:02x} on {}, sent on one host's answer, is not shown confirmed \
                                 yet; its recorded transaction was read: {}",
                                id_for_log(&uuid),
                                refund.tx_hash,
                                ticker,
                                what
                            );
                        }
                        return;
                    },
                    Err(e) if is_failed_send_nonce_unused(&e) => (),
                    Err(_) => return,
                }
            }
        }
        if !coin.legacy_htlc_spend_is_covered() {
            return;
        }
        let outcome = match coin.rebroadcast_recorded_spend(&refund.tx_hex.0).await {
            RecordedRebroadcast::Accepted => "a server accepted it".to_owned(),
            RecordedRebroadcast::Refused { text, .. } => format!("it was refused: {text}"),
            RecordedRebroadcast::Unknown(reason) => format!("its outcome is not known: {reason}"),
            RecordedRebroadcast::NotMade(reason) => format!("it was not made: {reason}"),
        };
        match shown {
            NotShown::Unknown => log_info(format!(
                "Swap {}: no host knows the refund {:02x} on {}, sent on one host's answer; its recorded bytes were \
                 broadcast again and {}",
                id_for_log(&uuid),
                refund.tx_hash,
                ticker,
                outcome
            )),
            NotShown::NotConfirmed => log_info(format!(
                "Swap {}: the refund {:02x} on {}, sent on one host's answer, is not shown confirmed yet; its recorded \
                 bytes were broadcast again and {}",
                id_for_log(&uuid),
                refund.tx_hash,
                ticker,
                outcome
            )),
        }
    }
}

/// Sets `confirmed_at` on the entry of `refund` and logs the confirmation; `how` is added to the line.
async fn confirm_refund(ctx: &MmArc, uuid: Uuid, ticker: &str, refund: &RecordedTx, how: &str) {
    let identifier = TransactionIdentifier {
        tx_hex: refund.tx_hex.clone(),
        tx_hash: refund.tx_hash.clone(),
        chain_refund: None,
    };
    record_confirmed_refund(ctx, &uuid, ticker, &identifier, now_ms()).await;
    log_info(format!(
        "Swap {}: the refund {:02x} on {}, sent on one host's answer, is confirmed{}",
        id_for_log(&uuid),
        refund.tx_hash,
        ticker,
        how
    ));
}
