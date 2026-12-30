//! Finished legacy taker swaps whose maker payment may still be unclaimed (CRD ch.51 R137, status notes of 2026-12-17
//! at the end of §51.6M).
//!
//! An older run ended the claim stage of a taker on a failure that was not final: a claim send that failed, or a claim
//! whose confirmation was not seen, before the maker's refund was known. Such a swap is finished, and the maker payment
//! may still wait for its claim. At the start of the node every such record is collected once, without a look and
//! without a coin; one task in the background then checks the swaps one at a time, each when both of its coins are
//! activated:
//!
//! - the maker payment is unspent and worth its claim: the record is saved without its finish, and the ordinary
//!   kick-start resumes the swap at its claim stage;
//! - it is spent by the claim or refunded to the maker, and that is final: the record keeps its events and gets the
//!   member `maker_payment_settled`, so that the next start does not look at it again; a claim is written to the
//!   recovery record as well, so that a wallet is shown the money that came later;
//! - it is refunded to the maker, that is final, and the taker payment is unspent (the maker's spend of it that the
//!   record holds never got into the chain): the record gets the member and loses its finish in one write, and the
//!   kick-start resumes the swap at the refund of the taker payment;
//! - every other answer: the swap is looked at again in the next round.
//!
//! A check holds the swap lock and the mark of a running recovery for itself only, and writes nothing once the lock is
//! lost.

use super::taker_claim::TakerPaymentLook;
use super::*;
use crate::mm2::lp_swap::evidence_wait::refund_in_text;
use crate::mm2::lp_swap::legacy_claim_wait::identifier;
use crate::mm2::lp_swap::recovery_record::record_confirmed_claim;
use crate::mm2::lp_swap::swap_lock::run_until_lock_lost;
use crate::mm2::lp_swap::swap_v2_common::RecoveryInFlight;
use coins::TransactionEnum;
use common::log::id_for_log;
use futures::future::BoxFuture;

/// How far back the lock time of the maker payment may be for a finished swap to be looked at, in seconds. The
/// watcher's wait for the secret of a spend whose read stays undetermined uses it too, counted from the taker
/// payment's lock time (`swap_watcher.rs`, CRD ch.51 §51.6G R100 items 3 and 9).
pub(crate) const REOPEN_LOOKBACK_SECS: u64 = 30 * 24 * 60 * 60;

/// How the maker payment of a finished swap was settled, as the saved swap says it ([`MakerPaymentSettled`]).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MakerPaymentSettlement {
    /// A claim of the maker payment is confirmed.
    Claimed,
    /// The maker's refund of its payment is confirmed.
    Refunded,
}

/// The member `maker_payment_settled` of a taker's saved swap: how the maker payment was settled after the claim
/// failed, and when the node saw that, in milliseconds since the epoch.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MakerPaymentSettled {
    pub result: MakerPaymentSettlement,
    pub at: u64,
}

/// The two endings of a finished record that the start looks at once more.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReopenEnding {
    /// The claim was never recorded and its send failed: `MakerPaymentSpendFailed`, then the finish.
    SendFailed,
    /// The claim was recorded and its confirmation failed: `MakerPaymentSpendConfirmFailed`, then the finish.
    ConfirmFailed,
}

/// A finished swap that the start looks at once more, with its two coins.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ReopenCandidate {
    pub(crate) uuid: Uuid,
    pub(crate) maker_coin: String,
    pub(crate) taker_coin: String,
}

/// The ending of `saved` when it is a record that the start looks at once more at `now` (seconds since the epoch);
/// `None` otherwise. Such a record:
///
/// - is not a redacted copy;
/// - holds the maker's spend of the taker payment and no refund of the taker payment;
/// - ends with a failed claim send and the finish, and holds no claim, or ends with a failed confirmation and the
///   finish, and holds a claim;
/// - has a maker payment whose lock time is at most [`REOPEN_LOOKBACK_SECS`] ago;
/// - holds no `maker_payment_settled`.
pub(crate) fn reopen_ending(saved: &TakerSavedSwap, now: u64) -> Option<ReopenEnding> {
    if saved.maker_payment_settled.is_some() {
        return None;
    }
    match saved.events.first().map(|first| &first.event) {
        Some(TakerSwapEvent::Started(data)) if !data.is_redacted() => (),
        _ => return None,
    }
    let len = saved.events.len();
    if len < 2 || saved.events[len - 1].event != TakerSwapEvent::Finished {
        return None;
    }
    let mut taker_payment_spent = false;
    let mut claim_recorded = false;
    let mut lock = None;
    for saved in saved.events.iter() {
        match &saved.event {
            TakerSwapEvent::Negotiated(data) => lock = Some(data.maker_payment_locktime),
            TakerSwapEvent::TakerPaymentSpent(_) => taker_payment_spent = true,
            TakerSwapEvent::MakerPaymentSpent(_) | TakerSwapEvent::MakerPaymentSpentByWatcher(_) => {
                claim_recorded = true
            },
            TakerSwapEvent::TakerPaymentRefunded(_)
            | TakerSwapEvent::TakerPaymentRefundedByWatcher(_)
            | TakerSwapEvent::TakerPaymentRefundFinished => return None,
            _ => (),
        }
    }
    if !taker_payment_spent || lock?.saturating_add(REOPEN_LOOKBACK_SECS) < now {
        return None;
    }
    match (&saved.events[len - 2].event, claim_recorded) {
        (TakerSwapEvent::MakerPaymentSpendFailed(_), false) => Some(ReopenEnding::SendFailed),
        (TakerSwapEvent::MakerPaymentSpendConfirmFailed(_), true) => Some(ReopenEnding::ConfirmFailed),
        _ => None,
    }
}

/// The candidate of `swap`, a record of the start, at `now` (seconds since the epoch): a taker record with an ending of
/// [`reopen_ending`]. Neither a look nor a coin is needed.
pub(crate) fn reopen_candidate(swap: &SavedSwap, now: u64) -> Option<ReopenCandidate> {
    let SavedSwap::Taker(saved) = swap else {
        return None;
    };
    reopen_ending(saved, now)?;
    Some(ReopenCandidate {
        uuid: saved.uuid,
        maker_coin: saved.maker_coin().ok()?,
        taker_coin: saved.taker_coin().ok()?,
    })
}

/// The waits of the checks, which a test shortens, and where the reopened swaps go.
#[derive(Clone, Copy)]
pub(crate) struct ReopenPace {
    /// The time after which a check that gave no final answer is made again.
    pub(crate) round_secs: u64,
    /// The wait between two looks for activated coins.
    pub(crate) coin_poll_secs: f64,
    /// The refresh of the swap lock during a check.
    pub(crate) lock_touch_secs: f64,
    /// The bound of one look at the maker payment.
    pub(crate) look_bound_secs: f64,
    /// The clock, in seconds since the epoch.
    pub(crate) now_secs: fn() -> u64,
    /// One wait; the argument is its length in seconds.
    pub(crate) sleep: fn(f64) -> BoxFuture<'static, ()>,
    /// Where the lines of the checks go.
    pub(crate) report: fn(Level, String),
    /// Hands a reopened swap to the ordinary kick-start.
    pub(crate) hand_over: fn(MmArc, Uuid, MmCoinEnum, MmCoinEnum),
}

/// The waits of a node.
pub(crate) const REOPEN_PACE: ReopenPace = ReopenPace {
    round_secs: 15 * 60,
    coin_poll_secs: 5.,
    lock_touch_secs: 30.,
    look_bound_secs: CLAIM_WAIT_PACING.look_bound_secs,
    now_secs: clock_secs,
    sleep: |secs| Timer::sleep(secs).boxed(),
    report: log_reopen_line,
    hand_over: super::super::swap_rpc::spawn_taker_kick_start,
};

/// The time limit of the swap lock that a check takes, in seconds: the limit of a run's lock.
const CHECK_LOCK_TTL_SECS: f64 = 40.;

fn log_reopen_line(level: Level, line: String) {
    match level {
        Level::Error => error!("{}", line),
        Level::Warn => warn!("{}", line),
        Level::Info => info!("{}", line),
        _ => debug!("{}", line),
    }
}

/// Starts the one task that checks `candidates`, after one line for each of them. Nothing is started without a
/// candidate.
pub(crate) fn spawn_reopen_checks(ctx: MmArc, candidates: Vec<ReopenCandidate>) {
    if candidates.is_empty() {
        return;
    }
    announce_candidates(&candidates, REOPEN_PACE);
    #[cfg(not(target_arch = "wasm32"))]
    std::thread::spawn(move || common::block_on(check_candidates(ctx, candidates, REOPEN_PACE)));
    #[cfg(target_arch = "wasm32")]
    common::executor::spawn(async move { check_candidates(ctx, candidates, REOPEN_PACE).await });
}

/// The line of each candidate at the start.
pub(crate) fn announce_candidates(candidates: &[ReopenCandidate], pace: ReopenPace) {
    for candidate in candidates {
        (pace.report)(
            Level::Info,
            format!(
                "Swap {} ({}/{}) is finished and its maker payment may be unclaimed or its taker payment unrefunded; \
                 it is looked at when both coins are activated",
                candidate.uuid, candidate.maker_coin, candidate.taker_coin
            ),
        );
    }
}

/// How the check of one candidate ended.
enum CheckEnd {
    /// Nothing more is done for the swap in this run of the node.
    Done,
    /// The swap is looked at again in the next round.
    Again,
    /// The record was saved without its finish; the swap goes to the kick-start with these coins (maker coin, taker
    /// coin).
    Reopened(Box<(MmCoinEnum, MmCoinEnum)>),
}

/// Checks the candidates one at a time until each has a final answer or the node stops. A candidate is checked when
/// both of its coins are activated and its round is due; one whose coins are not there does not hold up the others.
pub(crate) async fn check_candidates(ctx: MmArc, candidates: Vec<ReopenCandidate>, pace: ReopenPace) {
    let mut waiting: Vec<(ReopenCandidate, u64)> = candidates.into_iter().map(|candidate| (candidate, 0)).collect();
    while !waiting.is_empty() {
        if ctx.is_stopping() {
            return;
        }
        let now = (pace.now_secs)();
        let mut picked = None;
        for (place, (candidate, due_at)) in waiting.iter().enumerate() {
            if *due_at > now {
                continue;
            }
            if let Some(coins) = both_coins(&ctx, candidate).await {
                picked = Some((place, coins));
                break;
            }
        }
        let Some((place, (maker_coin, taker_coin))) = picked else {
            (pace.sleep)(pace.coin_poll_secs).await;
            continue;
        };
        let candidate = waiting[place].0.clone();
        match check_one(&ctx, &candidate, maker_coin, taker_coin, pace).await {
            CheckEnd::Done => {
                waiting.remove(place);
            },
            CheckEnd::Again => waiting[place].1 = (pace.now_secs)() + pace.round_secs,
            CheckEnd::Reopened(coins) => {
                let (maker_coin, taker_coin) = *coins;
                waiting.remove(place);
                (pace.hand_over)(ctx.clone(), candidate.uuid, maker_coin, taker_coin);
            },
        }
    }
}

/// The two coins of `candidate` when both are activated.
async fn both_coins(ctx: &MmArc, candidate: &ReopenCandidate) -> Option<(MmCoinEnum, MmCoinEnum)> {
    let maker_coin = lp_coinfind(ctx, &candidate.maker_coin).await.ok().flatten()?;
    let taker_coin = lp_coinfind(ctx, &candidate.taker_coin).await.ok().flatten()?;
    Some((maker_coin, taker_coin))
}

/// One check of `candidate` under its swap lock and the mark of a running recovery, which are given back when the check
/// ends. A lock or a mark that somebody else holds puts the check off to the next round.
async fn check_one(
    ctx: &MmArc,
    candidate: &ReopenCandidate,
    maker_coin: MmCoinEnum,
    taker_coin: MmCoinEnum,
    pace: ReopenPace,
) -> CheckEnd {
    let uuid = candidate.uuid;
    let Ok(_in_flight) = RecoveryInFlight::enter(uuid) else {
        (pace.report)(
            Level::Debug,
            format!(
                "Swap {}: a recovery of the swap is running, so it is looked at in the next round",
                uuid
            ),
        );
        return CheckEnd::Again;
    };
    let lock = match SwapLock::lock(ctx, uuid, CHECK_LOCK_TTL_SECS).await {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            (pace.report)(
                Level::Debug,
                format!(
                    "Swap {}: its swap lock is held, so it is looked at in the next round",
                    uuid
                ),
            );
            return CheckEnd::Again;
        },
        Err(e) => {
            (pace.report)(
                Level::Debug,
                format!(
                    "Swap {}: its swap lock could not be taken, so it is looked at in the next round: {}",
                    uuid, e
                ),
            );
            return CheckEnd::Again;
        },
    };
    let look = look_and_settle(ctx, uuid, maker_coin, taker_coin, pace);
    match run_until_lock_lost(look, lock, uuid, pace.lock_touch_secs).await {
        Ok(end) => end,
        Err(reason) => {
            (pace.report)(
                Level::Warn,
                format!(
                    "Swap {}: the look at the finished swap stopped because its swap lock was lost ({}); nothing was \
                     written, and the swap is looked at again in the next round",
                    uuid, reason
                ),
            );
            CheckEnd::Again
        },
    }
}

/// The saved taker record of `uuid`; `Ok(None)` when there is none.
async fn load_taker_record(ctx: &MmArc, uuid: Uuid) -> Result<Option<TakerSavedSwap>, String> {
    match SavedSwap::load_my_swap_from_db(ctx, uuid)
        .await
        .map_err(|e| e.to_string())?
    {
        Some(SavedSwap::Taker(saved)) => Ok(Some(saved)),
        _ => Ok(None),
    }
}

/// The record of `uuid` changed by `change` and saved whole, when it is still a record of [`reopen_ending`].
async fn change_candidate_record(
    ctx: &MmArc,
    uuid: Uuid,
    now: u64,
    change: impl FnOnce(&mut TakerSavedSwap),
) -> Result<(), String> {
    let mut saved = match load_taker_record(ctx, uuid).await? {
        Some(saved) if reopen_ending(&saved, now).is_some() => saved,
        _ => return ERR!("the record is no longer that of a finished swap with an unclaimed maker payment"),
    };
    change(&mut saved);
    SavedSwap::Taker(saved).save_to_db(ctx).await.map_err(|e| e.to_string())
}

/// The check itself: the record is read again, the wallet's keys are checked, and the maker payment is looked at.
async fn look_and_settle(
    ctx: &MmArc,
    uuid: Uuid,
    maker_coin: MmCoinEnum,
    taker_coin: MmCoinEnum,
    pace: ReopenPace,
) -> CheckEnd {
    let report = pace.report;
    let saved = match load_taker_record(ctx, uuid).await {
        Ok(Some(saved)) => saved,
        Ok(None) => return CheckEnd::Done,
        Err(e) => {
            report(
                Level::Debug,
                format!(
                    "Swap {}: the saved swap could not be read, so it is looked at in the next round: {}",
                    uuid, e
                ),
            );
            return CheckEnd::Again;
        },
    };
    if reopen_ending(&saved, (pace.now_secs)()).is_none() {
        return CheckEnd::Done;
    }
    let coins = (maker_coin.clone(), taker_coin.clone());
    let swap = match TakerSwap::load_from_saved(ctx.clone(), maker_coin, taker_coin, saved) {
        Ok((swap, _)) => swap,
        Err(e) => {
            report(
                Level::Warn,
                format!(
                    "Swap {}: the finished swap could not be restored, so it is not looked at: {}",
                    uuid, e
                ),
            );
            return CheckEnd::Done;
        },
    };
    // CRD ch.39 R39.5.11: the re-derived HTLC key must be the one the swap negotiated.
    if let Err(e) = swap.check_rederived_htlc_keys() {
        report(
            Level::Warn,
            format!(
                "{} Hint: start the node with the wallet (seed and key policy) the swap was started with; its maker \
                 payment is then looked at, and the swap is resumed when the payment is unclaimed.",
                e
            ),
        );
        return CheckEnd::Done;
    }
    let ticker = swap.maker_coin.ticker().to_owned();
    match swap.look_at_claimed_payment(pace.look_bound_secs).await {
        ClaimLook::Nothing => {
            match swap.claim_is_worth_its_fee().await {
                Ok(true) => (),
                Ok(false) => {
                    report(
                        Level::Warn,
                        format!(
                            "Swap {}: the {} maker payment is unclaimed, but it is worth less than the fee of its \
                             claim and the dust limit; the swap stays finished",
                            uuid, ticker
                        ),
                    );
                    return CheckEnd::Done;
                },
                Err(e) => {
                    report(
                        Level::Debug,
                        format!(
                            "Swap {}: the fee of the {} claim could not be read, so the swap is looked at in the next \
                             round: {}",
                            uuid, ticker, e
                        ),
                    );
                    return CheckEnd::Again;
                },
            }
            if ctx.is_stopping() {
                return CheckEnd::Again;
            }
            let reopened = change_candidate_record(ctx, uuid, (pace.now_secs)(), |saved| {
                saved.events.pop();
            });
            if let Err(e) = reopened.await {
                report(
                    Level::Error,
                    format!("Swap {}: the finished swap could not be reopened: {}", uuid, e),
                );
                return CheckEnd::Again;
            }
            report(
                Level::Info,
                format!(
                    "Swap {}: the {} maker payment is unclaimed; the swap is reopened and resumed at its claim",
                    uuid, ticker
                ),
            );
            CheckEnd::Reopened(Box::new(coins))
        },
        ClaimLook::Spent(claim) => {
            if !swap.claim_of_maker_payment_is_final(&claim, (pace.now_secs)()).await || ctx.is_stopping() {
                return CheckEnd::Again;
            }
            record_confirmed_claim(ctx, &uuid, &ticker, &identifier(&claim), now_ms()).await;
            if ctx.is_stopping() {
                return CheckEnd::Again;
            }
            settle(ctx, uuid, MakerPaymentSettlement::Claimed, &claim, &ticker, pace).await
        },
        ClaimLook::Refunded(refund) => {
            if !swap.spend_of_maker_payment_is_final(&refund, (pace.now_secs)()).await || ctx.is_stopping() {
                return CheckEnd::Again;
            }
            // The maker payment cannot be claimed any more; the taker payment can still be refunded when the maker's
            // spend of it never got into the chain. The value of the maker payment does not matter for that.
            match swap.look_at_taker_payment(pace.look_bound_secs).await {
                TakerPaymentLook::Spent | TakerPaymentLook::NoPayment => (),
                TakerPaymentLook::Unspent | TakerPaymentLook::Refunded => {
                    if ctx.is_stopping() {
                        return CheckEnd::Again;
                    }
                    return reopen_for_refund(ctx, uuid, &refund, &ticker, swap.taker_coin.ticker(), coins, pace).await;
                },
                TakerPaymentLook::NoAnswer => {
                    report(
                        Level::Debug,
                        format!(
                            "Swap {}: the look at the {} taker payment gave no answer, so it is looked at in the next \
                             round",
                            uuid,
                            swap.taker_coin.ticker()
                        ),
                    );
                    return CheckEnd::Again;
                },
            }
            settle(ctx, uuid, MakerPaymentSettlement::Refunded, &refund, &ticker, pace).await
        },
        ClaimLook::Undetermined(reason) => {
            report(
                Level::Debug,
                format!(
                    "Swap {}: the look at the {} maker payment gave no answer, so it is looked at in the next round: {}",
                    uuid,
                    ticker,
                    swap.without_node_names(&reason)
                ),
            );
            CheckEnd::Again
        },
    }
}

/// Saves the member `maker_payment_settled` with the result `refunded` and removes the finish of the record of `uuid`
/// in one write, and hands the swap to the kick-start: it resumes at the refund of the taker payment. `refund` is the
/// maker's refund of the maker payment on `maker_ticker`.
async fn reopen_for_refund(
    ctx: &MmArc,
    uuid: Uuid,
    refund: &TransactionEnum,
    maker_ticker: &str,
    taker_ticker: &str,
    coins: (MmCoinEnum, MmCoinEnum),
    pace: ReopenPace,
) -> CheckEnd {
    let settled = MakerPaymentSettled {
        result: MakerPaymentSettlement::Refunded,
        at: now_ms(),
    };
    let reopened = change_candidate_record(ctx, uuid, (pace.now_secs)(), |saved| {
        saved.maker_payment_settled = Some(settled);
        saved.events.pop();
    });
    if let Err(e) = reopened.await {
        (pace.report)(
            Level::Error,
            format!("Swap {}: the finished swap could not be reopened: {}", uuid, e),
        );
        return CheckEnd::Again;
    }
    (pace.report)(
        Level::Info,
        format!(
            "Swap {}: the {} maker payment was refunded to the maker in {} and the {} taker payment is not spent \
             by the maker; the swap is reopened and resumed at the refund of the taker payment",
            id_for_log(&uuid),
            maker_ticker,
            refund_in_text(refund),
            taker_ticker
        ),
    );
    CheckEnd::Reopened(Box::new(coins))
}

/// Saves `result` as the member `maker_payment_settled` of the record of `uuid`; the events stay as they are.
async fn settle(
    ctx: &MmArc,
    uuid: Uuid,
    result: MakerPaymentSettlement,
    spend: &TransactionEnum,
    ticker: &str,
    pace: ReopenPace,
) -> CheckEnd {
    let settled = MakerPaymentSettled { result, at: now_ms() };
    let saved = change_candidate_record(ctx, uuid, (pace.now_secs)(), |saved| {
        saved.maker_payment_settled = Some(settled)
    });
    if let Err(e) = saved.await {
        (pace.report)(
            Level::Error,
            format!(
                "Swap {}: how its maker payment was settled could not be saved: {}",
                uuid, e
            ),
        );
        return CheckEnd::Again;
    }
    let how = match result {
        MakerPaymentSettlement::Claimed => "claimed",
        MakerPaymentSettlement::Refunded => "refunded to the maker",
    };
    (pace.report)(
        Level::Info,
        format!(
            "Swap {}: the {} maker payment was {} in {:02x}; the finished swap is not looked at again",
            uuid,
            ticker,
            how,
            spend.tx_hash()
        ),
    );
    CheckEnd::Done
}

impl TakerSwap {
    /// Whether the maker payment is worth more than the normal fee of its claim and the dust limit of the maker coin.
    /// The two are compared only when the fee is paid in the maker coin; a token payment is always worth its claim.
    async fn claim_is_worth_its_fee(&self) -> Result<bool, String> {
        let fee = self
            .maker_coin
            .get_receiver_trade_fee(FeeApproxStage::WithoutApprox)
            .compat()
            .await
            .map_err(|e| e.to_string())?;
        if fee.coin != self.maker_coin.ticker() {
            return Ok(true);
        }
        let amount = MmNumber::from(self.r().data.maker_amount.clone());
        let least = &fee.amount + &MmNumber::from(self.maker_coin.min_tx_amount());
        Ok(amount > least)
    }
}
