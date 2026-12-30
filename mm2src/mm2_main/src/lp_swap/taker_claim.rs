//! The two claim stages of a legacy taker: the send of the claim of the maker payment and the wait for its
//! confirmation (CRD ch.51 §51.6L R128 to R138, §51.6M R140 to R146).
//!
//! Neither stage has a deadline. Once the maker has spent the taker payment, the maker payment is the taker's, and the
//! claim is the only way to it. So the send stage tries until a claim is in or the maker's refund is confirmed, and
//! the confirm stage reads the claim until it is confirmed or the maker's refund is. The order of every step is the
//! same: a look at the maker payment, then the claim the stage still has (on a coin that has the read of a kept
//! transaction), then the send. The pauses and the decisions are the functions of `claim_retry.rs`.
//!
//! A stage that ends on the maker's confirmed refund looks at the taker payment first. Only a spend of it ends the swap;
//! otherwise the run goes on into the refund stage of the taker payment, because the maker's spend that the record holds
//! never got into the chain.
//!
//! A call of `recover_funds_of_swap` can ask for a try (`claim_request.rs`): it ends the pause of the send stage, and the
//! stage itself looks, signs and sends as in every other try. The node's own pauses stay as they are without the call.
//!
//! A stop of the node ends either stage without an event, so the next start resumes at the same stage. What that start
//! needs is in the saved swap and in the recovery record.

use super::{TakerSwap, TakerSwapCommand, TakerSwapEvent};
use crate::mm2::lp_swap::claim_fee_raise::{raise_pending_claim, start_raise, ClaimRaise, RaiseAsk, RaiseEnd};
use crate::mm2::lp_swap::claim_request::{ClaimStage, ClaimStageGuard, NoClaim};
use crate::mm2::lp_swap::claim_retry::{after_kept_claim, claim_failure_kind, claim_pause_secs, lead_moment,
                                       look_may_be_followed_by_a_send, next_resend_at, next_try, not_past_the_lead,
                                       state_was_not_read, unconfirmed_refund_pause_secs, unread_claim_text,
                                       AfterKeptClaim, ClaimRetry, UnansweredLooks, QUICK_TRIES};
use crate::mm2::lp_swap::evidence_wait::{refund_in_text, spend_in_text, Read, WaitLog};
use crate::mm2::lp_swap::kept_send_follow::{ask_again, followed_send, wait_if_followed, with_wait_end, FollowedStep,
                                            KeptSendEnd, KeptSendPacing, KEPT_SEND_PACING, STATE_NOT_READ};
use crate::mm2::lp_swap::legacy_claim_wait::{claim_adopted_line, claim_care_limit_text, claim_send_limit_text,
                                             identifier, race_open_line, read_ended_line, rebroadcast_line,
                                             send_failed_claim_again, ClaimLook, ClaimWaitPacing, OwnClaim,
                                             CLAIM_WAIT_PACING};
use crate::mm2::lp_swap::recovery_record::{newest_claim_after, newest_kept_claim, record_claim_variant,
                                           record_confirmed_claim, record_taker_claim_failure};
use crate::mm2::lp_swap::signature_refusal::{say_refused_signature, say_refused_signature_once, with_signature_phrase,
                                             CLAIM_BROADCAST_STEP};
use crate::mm2::lp_swap::swap_v2_common::OWN_CLAIM_NOT_CONFIRMED_PHRASE;
use crate::mm2::lp_swap::{broadcast_p2p_tx_msg, tx_helper_topic, SavedSwap, SavedSwapIo, TransactionIdentifier,
                          WAIT_CONFIRM_INTERVAL};
use coins::eth::addr_from_str;
use coins::swap_evidence::{is_mined_and_failed, is_send_stopped_before_signing, strip_node_names};
use coins::utxo::min_fee_retry::parse_refusal;
use coins::{FoundSwapTxSpend, RawTransactionError, RawTransactionRequest, TransactionEnum, TransactionErr};
use common::custom_futures::FutureTimerExt;
use common::log::id_for_log;
use common::log::log_crate::Level;
use common::now_ms;
use futures::compat::Future01CompatExt;
use std::sync::atomic::Ordering;

/// How long one read may wait for the first confirmation of the maker's refund, in seconds.
const REFUND_READ_SECS: u64 = 60;

/// Whether `spend` of a swap payment on `coin`, which a look found (a claim or a refund), is final; `now` is the time
/// of the look in seconds since the epoch. A look at a UTXO-based coin sees the pool of unconfirmed transactions too,
/// so there the spend needs one confirmation. The look of every other coin reads the state of the chain, which is the
/// answer already. The end of the taker's claim stage and the follow-up of a refund sent on one host's answer decide
/// by this rule.
pub(crate) async fn spend_is_final(coin: &coins::MmCoinEnum, spend: &TransactionEnum, now: u64) -> bool {
    if !coin.claim_is_utxo_transaction() {
        return true;
    }
    let read = coin.wait_for_confirmations(&spend.tx_hex(), 1, false, now + REFUND_READ_SECS, WAIT_CONFIRM_INTERVAL);
    read.compat().await.is_ok()
}

/// Whether `refund`, the counterparty's refund of a swap payment on `coin` that a look found, has `confirmations` of the
/// swap, at least one, read at `now` in seconds since the epoch (plan `claim-care-by-chain-time`, Part A: the care of an
/// own claim is lost). At one confirmation it is [`spend_is_final`]. Above one the confirmations are read on every coin,
/// except for a refund by the chain, which has no transaction and is the state of the chain already.
pub(crate) async fn refund_is_final(
    coin: &coins::MmCoinEnum,
    refund: &TransactionEnum,
    confirmations: u64,
    now: u64,
) -> bool {
    if confirmations <= 1 {
        return spend_is_final(coin, refund, now).await;
    }
    if refund.chain_refund().is_some() {
        return true;
    }
    let read = coin.wait_for_confirmations(
        &refund.tx_hex(),
        confirmations,
        false,
        now + REFUND_READ_SECS,
        WAIT_CONFIRM_INTERVAL,
    );
    read.compat().await.is_ok()
}

/// A claim is signed only within this time of the look at the maker payment; after it the payment is looked at again.
const LOOK_VALID_SECS: u64 = 120;
/// A kept claim that was asked about within this time is not asked about again before the next send.
const ASK_VALID_SECS: u64 = 60;
/// A pause at least this long is shown as the next try in the saved swap.
const SHOWN_PAUSE_SECS: u64 = 60;

/// The result of a stage.
type StageEnd = (Option<TakerSwapCommand>, Vec<TakerSwapEvent>);

/// What one look at the taker payment found, once the maker's spend of it is recorded.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum TakerPaymentLook {
    /// A spend of the taker payment is in the chain.
    Spent,
    /// The taker payment is unspent, with the agreement of the taker coin.
    Unspent,
    /// A refund of the taker payment is in the chain.
    Refunded,
    /// The look failed, gave no agreed answer or did not end within its bound.
    NoAnswer,
    /// The swap holds no taker payment, so there is nothing to look at or to refund.
    NoPayment,
}

/// The waits of a stage, which a test shortens.
#[derive(Clone, Copy)]
struct Pace {
    claim: ClaimWaitPacing,
    follow: KeptSendPacing,
}

impl Pace {
    fn now(&self) -> u64 { (self.claim.now_secs)() }

    fn report(&self, level: Level, line: String) { (self.claim.report)(level, line) }
}

/// The claim that the stage still has: signed, and not known to be in or impossible.
struct KeptClaim {
    tx: TransactionEnum,
    /// When the coin last answered about it in this run; `None` when it was not asked yet.
    asked_at: Option<u64>,
    /// What followed the last answer.
    last: Option<AfterKeptClaim>,
    /// Whether the last answer was that its state could not be read.
    unread: bool,
    /// Whether the last answer lets a new claim be signed and no pause has passed since: the claim is not asked about
    /// again when the maker payment is looked at once more before the send.
    cleared: bool,
}

impl KeptClaim {
    fn not_asked_yet(tx: TransactionEnum) -> Self {
        KeptClaim {
            tx,
            asked_at: None,
            last: None,
            unread: false,
            cleared: false,
        }
    }
}

/// What the stage does about its kept claim before a send.
enum BeforeSend {
    /// The stage has no kept claim, or the coin has no read for it.
    NoKeptClaim,
    /// A node holds the kept claim: it counts as sent.
    Held(Box<TransactionEnum>),
    /// Nothing is signed now.
    AskAgain,
    /// A new claim may be signed.
    Sign,
}

/// How the send stage was entered.
#[derive(Clone, Copy)]
enum SendStage {
    /// From `TakerPaymentSpent`.
    Claim,
    /// From a record that ends with a failed claim send.
    AfterFailedSend,
}

impl SendStage {
    /// The end of the stage when the node is stopping: no event, and the stage itself as the next step, so that the
    /// run does not report the swap as over.
    fn stopped(self) -> StageEnd {
        let command = match self {
            SendStage::Claim => TakerSwapCommand::SpendMakerPayment,
            SendStage::AfterFailedSend => TakerSwapCommand::SpendMakerPaymentAfterFailedSend,
        };
        (Some(command), Vec::new())
    }
}

/// What chooses the next pause of the send stage. A requested try that leaves the run's own pauses as they were gives
/// these counts back as it found them.
#[derive(Clone, Default)]
struct PauseCounts {
    /// The place in the pauses after a failed try: the failed tries without the requested ones. After a restart it
    /// comes from [`ClaimRetry::attempts`], which counts the requested ones as well.
    tries: u32,
    unanswered: UnansweredLooks,
    /// The looks in a row that found the maker's refund without a confirmation.
    refund_looks: u32,
    /// The answers since the last try that let nothing be signed.
    open_asks: u32,
}

/// What a request found when it ended a pause.
struct PausedAt {
    /// The end of that pause.
    planned: u64,
    counts: PauseCounts,
}

/// How a pause ended.
enum PauseEnd {
    /// The node is stopping.
    Stopping,
    /// Its time has passed.
    Passed,
    /// Somebody waits for a try.
    Requested,
}

/// What the send stage knows between two tries.
struct SendRun {
    /// The failed tries: those of the saved swap and those of this run, the requested ones included.
    attempts: u32,
    counts: PauseCounts,
    /// Set while a requested try runs.
    requested: Option<PausedAt>,
    first_failed_at: Option<u64>,
    /// The state of the tries as the saved swap holds it.
    shown: Option<ClaimRetry>,
    kept: Option<KeptClaim>,
    /// Whether the next send comes after a look at the maker payment: every send but the first one of a swap that was
    /// not resumed.
    looks_first: bool,
    /// Whether the swap resumed at its claim and has made no send since.
    first_send_after_restart: bool,
    /// The looks without an agreed answer after which nothing was sent.
    wait_log: WaitLog,
    /// Whether the stage has warned that the state of its kept claim could not be read.
    unread_claim_warned: bool,
    /// Whether the race between the claim and the maker's refund is open: the maker coin's refund gate answered "can
    /// refund now" in this run (plan `claim-care-by-chain-time`, Part A and decision 13).
    race_open: bool,
}

impl SendRun {
    /// When the next try or look comes, after one that ended at `now`; `pause` is the pause after it as a try of the
    /// run's own, in seconds, with its counts in [`SendRun::counts`] already.
    ///
    /// After a requested try that leaves the planned one in its place, the counts are as they were before it, and the
    /// kept claim is asked about in the planned try too: that one can come sooner after this one than
    /// [`ASK_VALID_SECS`].
    fn next_try_at(&mut self, now: u64, pause: u64) -> u64 {
        let paused = self.requested.take();
        let next = next_try(paused.as_ref().map(|paused| paused.planned), now, pause);
        if let (true, Some(paused)) = (next.own_pauses_go_on, paused) {
            self.counts = paused.counts;
            self.ask_about_the_kept_claim_first();
        }
        next.at
    }

    /// The kept claim is asked about before the next send, however short the time since the last answer.
    fn ask_about_the_kept_claim_first(&mut self) {
        if let Some(kept) = self.kept.as_mut() {
            kept.asked_at = None;
        }
    }
}

/// What the confirm stage knows between two reads.
struct ConfirmRun<'a> {
    stage: ClaimStageGuard<'a>,
    /// Changed by [`ConfirmRun::set_claim`] only.
    claim: TransactionIdentifier,
    kept: Option<KeptClaim>,
    /// A claim of the recovery record that is another transaction than the recorded one and newer than the event that
    /// recorded it, such as one a call of `recover_funds_of_swap` sent: it is asked about before every new signature.
    /// A node that holds it makes it the current claim; until then the recorded claim stays the stage's claim.
    extra: Option<KeptClaim>,
    /// Whether the current claim can never be mined and no new one was sent yet.
    new_claim_due: bool,
    /// For a coin whose claim expires ([`SwapOps::claim_expiry_bound_secs`]): when this run signed its last claim, or,
    /// after a restart, when a look first agreed that the payment is unspent. A new claim waits for the bound from here (the expiry of
    /// the claim, a grace for node lag and the lag of the solidified state a look reads).
    claim_expiry_from: Option<u64>,
    /// The resends of a claim that was mined and failed, in this run.
    resends: u32,
    next_resend_at: u64,
    next_look_at: u64,
    /// A resend makes no look before this moment: the last look had no agreed answer, or found the maker's refund
    /// without a confirmation.
    quiet_until: u64,
    /// The new claims of this run that took the place of a claim whose state could not be read.
    unread_replacements: u32,
    next_unread_replacement_at: u64,
    unanswered: UnansweredLooks,
    refund_looks: u32,
    /// The looks without an agreed answer after which nothing was sent.
    wait_log: WaitLog,
    /// Whether the stage has warned that the state of its kept claim could not be read.
    unread_claim_warned: bool,
    /// The raise of the claim's fee, on a coin that raises the fee of a pending claim (plan
    /// `legacy-claim-finality-and-fee-raise`, part 3).
    raise: Option<ClaimRaise>,
    /// Whether the race between the claim and the maker's refund is open (see [`SendRun::race_open`]).
    race_open: bool,
    /// Whether the line of a broadcast of R138 refused for its signatures was written in this run (CRD ch.51 §51.6M,
    /// status note of 2026-12-30, item 3).
    broadcast_refusal_said: bool,
}

impl ConfirmRun<'_> {
    /// `claim` is the current claim from now on, also for a caller that asks for a try.
    fn set_claim(&mut self, claim: TransactionIdentifier) {
        self.stage.confirming(claim.tx_hash.clone());
        self.claim = claim;
    }

    /// When the next look at the maker payment is due. `failed` says that the current claim was mined and failed: then
    /// a resend, which a look comes before, can be due earlier.
    fn look_due_at(&self, failed: bool) -> u64 {
        if failed {
            self.next_look_at.min(self.next_resend_at.max(self.quiet_until))
        } else {
            self.next_look_at
        }
    }
}

/// The text of a claim that ends because the maker's refund `refund_hash` is confirmed.
fn refunded_text(ticker: &str, refund: &str, unspent: &str) -> String {
    format!("The maker refunded its {ticker} payment in {refund}; the maker payment cannot be claimed{unspent}")
}

/// The text of a recorded claim that is not confirmed and cannot be any more (R131 item 3): the fixed opening phrase,
/// the coin, the claim and the maker's refund.
fn refunded_after_claim_text(ticker: &str, claim: &TransactionIdentifier, refund: &str, unspent: &str) -> String {
    format!(
        "{OWN_CLAIM_NOT_CONFIRMED_PHRASE}the {ticker} claim {:02x} is not confirmed and the maker refunded its payment \
         in {refund}{unspent}",
        claim.tx_hash
    )
}

impl TakerSwap {
    pub(super) async fn spend_maker_payment(&self) -> Result<StageEnd, String> {
        self.spend_maker_payment_following(CLAIM_WAIT_PACING, KEPT_SEND_PACING)
            .await
    }

    /// [`TakerSwap::spend_maker_payment`] with the waits of the claim stage and of the follow-up of a failed send
    /// given, so a test can shorten them.
    ///
    /// A swap that was not resumed here makes its first send without a look: the maker spent the taker payment a
    /// moment ago. A swap that was resumed here may have sent its claim before the stop, so it looks first.
    pub(super) async fn spend_maker_payment_following(
        &self,
        pacing: ClaimWaitPacing,
        follow: KeptSendPacing,
    ) -> Result<StageEnd, String> {
        let pace = Pace { claim: pacing, follow };
        let guard = self.claim_requests.enter_send_stage();
        let run = if self.resumed_at_claim_step.load(Ordering::Relaxed) {
            SendRun {
                first_send_after_restart: true,
                ..self.resumed_send_run(pace).await
            }
        } else {
            SendRun {
                attempts: 0,
                counts: PauseCounts::default(),
                requested: None,
                first_failed_at: None,
                shown: None,
                kept: None,
                looks_first: false,
                first_send_after_restart: false,
                wait_log: WaitLog::new(),
                unread_claim_warned: false,
                race_open: false,
            }
        };
        Ok(self.send_claim_until_in(run, guard, pace, SendStage::Claim).await)
    }

    /// `STAGE-SPEND-MAKER-PAYMENT` of a swap resumed after a failed claim send (CRD ch.51 §51.6L R137): a look at
    /// the maker payment comes before each send.
    pub(super) async fn spend_maker_payment_after_failed_send(
        &self,
        pacing: ClaimWaitPacing,
        follow: KeptSendPacing,
    ) -> Result<StageEnd, String> {
        let pace = Pace { claim: pacing, follow };
        let guard = self.claim_requests.enter_send_stage();
        let run = self.resumed_send_run(pace).await;
        Ok(self
            .send_claim_until_in(run, guard, pace, SendStage::AfterFailedSend)
            .await)
    }

    /// The send stage of a resumed swap: the tries go on from the saved swap, and the claim that an earlier run signed
    /// and could not send comes from the recovery record.
    ///
    /// Known limit: the entry of a failed send is written after the wait for its kept claim. A stop of the node during
    /// that wait loses the claim, and the next start can sign a second one while the first one still waits in a pool.
    /// Only one of the two can succeed; the other one costs its gas, never the payment.
    async fn resumed_send_run(&self, pace: Pace) -> SendRun {
        let shown = self.restored_claim_retry.clone();
        let kept = match newest_kept_claim(&self.ctx, &self.uuid, self.maker_coin.ticker()).await {
            // Bytes that the coin cannot read count as no kept claim.
            Ok(bytes) => bytes.and_then(|bytes| self.maker_coin.tx_enum_from_bytes(&bytes).ok()),
            Err(e) => {
                pace.report(
                    Level::Warn,
                    format!(
                        "Swap {}: the recovery record could not be read, so no earlier claim is asked about: {}",
                        id_for_log(&self.uuid),
                        e
                    ),
                );
                None
            },
        };
        let attempts = shown.as_ref().map_or(0, |retry| retry.attempts);
        SendRun {
            attempts,
            counts: PauseCounts {
                tries: attempts,
                ..PauseCounts::default()
            },
            requested: None,
            first_failed_at: shown.as_ref().map(|retry| retry.first_failed_at),
            shown,
            kept: kept.map(KeptClaim::not_asked_yet),
            looks_first: true,
            first_send_after_restart: false,
            wait_log: WaitLog::new(),
            unread_claim_warned: false,
            race_open: false,
        }
    }

    /// Asks the maker coin's refund gate about the maker payment while the race is not open, and opens it when the gate
    /// answers "can refund now": one log line, and no end of any wait (plan `claim-care-by-chain-time`, Part A). A gate
    /// that cannot be read counts as "not yet". `claim` is the claim the stage holds, if one was sent.
    async fn note_race(&self, race_open: &mut bool, claim: Option<&TransactionIdentifier>, pace: Pace) {
        if *race_open || !self.claimed_payment_can_be_refunded(pace.claim.look_bound_secs).await {
            return;
        }
        *race_open = true;
        pace.report(Level::Info, race_open_line(&self.uuid, self.maker_coin.ticker(), claim));
    }

    /// Sends the claim of the maker payment until it is in or the maker's refund is confirmed (R137, R145).
    async fn send_claim_until_in(
        &self,
        mut run: SendRun,
        mut guard: ClaimStageGuard<'_>,
        pace: Pace,
        stage: SendStage,
    ) -> StageEnd {
        let uuid = id_for_log(&self.uuid);
        let ticker = self.maker_coin.ticker();
        let lock = self.maker_payment_lock.load(Ordering::Relaxed);
        loop {
            if self.ctx.is_stopping() {
                return stage.stopped();
            }
            // The 30 days after the swap's last lock time end the tries with the failed event of the stage: nothing
            // is sent after it, and `recover_funds_of_swap` stays available (plan `claim-care-by-chain-time`, Part C).
            if pace.now() >= self.claim_care_end(pace.claim.care_limit_secs) {
                guard.finish(ClaimStage::Ending, Err(NoClaim::Finishing));
                return (Some(TakerSwapCommand::Finish), vec![
                    TakerSwapEvent::MakerPaymentSpendFailed(claim_send_limit_text(ticker).into()),
                ]);
            }
            self.note_race(&mut run.race_open, None, pace).await;
            // Why the look gave no agreed answer, when it gave none.
            let mut unanswered = None;
            let mut looked_at = pace.now();
            if run.looks_first {
                let look = self.look_at_claimed_payment(pace.claim.look_bound_secs).await;
                looked_at = pace.now();
                let may_send = look_may_be_followed_by_a_send(
                    &look,
                    self.maker_coin.claim_is_utxo_transaction(),
                    run.first_send_after_restart,
                );
                match look {
                    ClaimLook::Spent(tx) => {
                        pace.report(
                            Level::Info,
                            format!(
                                "Swap {}: the {} maker payment is spent by {}, which carries the swap's secret; recording it as the claim",
                                uuid,
                                ticker,
                                spend_in_text(&tx)
                            ),
                        );
                        let claim = identifier(&tx);
                        guard.finish(ClaimStage::Confirming(claim.tx_hash.clone()), Ok(tx));
                        return (Some(TakerSwapCommand::ConfirmMakerPaymentSpend), vec![
                            TakerSwapEvent::MakerPaymentSpent(claim),
                        ]);
                    },
                    ClaimLook::Refunded(refund) => {
                        if self.refund_is_confirmed(&refund, pace).await {
                            let look = self.look_at_taker_payment(pace.claim.look_bound_secs).await;
                            let unspent = self.unspent_taker_payment_note(look);
                            let text = refunded_text(ticker, &refund_in_text(&refund), unspent.as_str());
                            guard.finish(ClaimStage::Ending, Err(NoClaim::Refunded));
                            return self
                                .end_on_confirmed_refund(look, TakerSwapEvent::MakerPaymentSpendFailed(text.into()));
                        }
                        run.counts.unanswered.answered();
                        run.counts.refund_looks = run.counts.refund_looks.saturating_add(1);
                        self.say_unconfirmed_refund(&refund, run.counts.refund_looks, pace);
                        let now = pace.now();
                        let pause = unconfirmed_refund_pause_secs(run.counts.refund_looks, now, lock);
                        let next_look_at = run.next_try_at(now, pause);
                        let end = NoClaim::RefundNotConfirmed { next_look_at };
                        if !self
                            .pause_between_tries(&mut run, next_look_at, end, &guard, pace)
                            .await
                        {
                            return stage.stopped();
                        }
                        continue;
                    },
                    ClaimLook::Undetermined(reason) => {
                        let reason = self.without_node_names(&reason);
                        let follows = if may_send {
                            "the claim is sent all the same"
                        } else {
                            "nothing is sent"
                        };
                        pace.report(
                            Level::Debug,
                            format!(
                                "Swap {}: the look at the {} maker payment before its claim gave no answer, {}: {}",
                                uuid, ticker, follows, reason
                            ),
                        );
                        if !may_send {
                            self.say_nothing_is_sent(&mut run.wait_log, &reason, pace);
                            let now = pace.now();
                            let pause = run.counts.unanswered.pause_after(now, lock, run.race_open);
                            let next_look_at = run.next_try_at(now, pause);
                            let end = NoClaim::NoAgreedAnswer { next_look_at };
                            if !self
                                .pause_between_tries(&mut run, next_look_at, end, &guard, pace)
                                .await
                            {
                                return stage.stopped();
                            }
                            continue;
                        }
                        unanswered = Some(reason);
                    },
                    ClaimLook::Nothing => {
                        run.counts.unanswered.answered();
                        run.counts.refund_looks = 0;
                    },
                }
            }

            match self.ask_about_kept_claim(&mut run.kept, pace).await {
                BeforeSend::Held(claim) => return self.claim_sent(&mut guard, *claim, false),
                BeforeSend::AskAgain => {
                    if let Some(reason) = unanswered.as_ref() {
                        self.say_nothing_is_sent(&mut run.wait_log, reason, pace);
                    }
                    self.say_claim_is_unread(&mut run.unread_claim_warned, &run.kept, pace);
                    run.counts.open_asks = run.counts.open_asks.saturating_add(1);
                    let now = pace.now();
                    let place = run.counts.tries.saturating_add(run.counts.open_asks);
                    let next_ask_at = run.next_try_at(now, claim_pause_secs(place, now, lock, run.race_open));
                    let end = NoClaim::EarlierClaimUnread {
                        new_claim_from: lead_moment(lock),
                    };
                    if !self.pause_between_tries(&mut run, next_ask_at, end, &guard, pace).await {
                        return stage.stopped();
                    }
                    continue;
                },
                BeforeSend::NoKeptClaim | BeforeSend::Sign => (),
            }
            // While the state of the kept claim cannot be read, only an agreed "unspent" lets a new claim be signed.
            let claim_unread = run.kept.as_ref().is_some_and(|kept| kept.unread);
            if let (true, Some(reason)) = (claim_unread, unanswered.as_ref()) {
                self.say_nothing_is_sent(&mut run.wait_log, reason, pace);
                let now = pace.now();
                let pause = run.counts.unanswered.pause_after(now, lock, run.race_open);
                let next_look_at = run.next_try_at(now, pause);
                let end = NoClaim::NoAgreedAnswer { next_look_at };
                if !self
                    .pause_between_tries(&mut run, next_look_at, end, &guard, pace)
                    .await
                {
                    return stage.stopped();
                }
                continue;
            }
            if run.looks_first && pace.now() > looked_at + LOOK_VALID_SECS {
                continue;
            }
            if self.ctx.is_stopping() {
                return stage.stopped();
            }

            run.looks_first = true;
            let tried_at = pace.now();
            let err = match self.send_claim(None).compat().await {
                Ok(claim) => return self.claim_sent(&mut guard, claim, true),
                Err(err) => err,
            };
            if is_send_stopped_before_signing(&err.get_plain_text_format()) {
                return stage.stopped();
            }
            run.first_send_after_restart = false;
            run.counts.open_asks = 0;
            run.counts.tries = run.counts.tries.saturating_add(1);
            run.attempts = run.attempts.saturating_add(1);
            let first_failed_at = *run.first_failed_at.get_or_insert(tried_at);
            let line = format!(
                "Swap {}: sending the claim of the {} maker payment failed, try {}; the node keeps trying until the claim is in or the maker's refund is confirmed",
                uuid, ticker, run.attempts
            );
            let last_error = match self.claim_send_failed(&err, line, &mut run.kept, pace).await {
                Ok(held) => return self.claim_sent(&mut guard, held, false),
                Err(last_error) => last_error,
            };
            let now = pace.now();
            let pause = claim_pause_secs(run.counts.tries, now, lock, run.race_open);
            let next_try_at = run.next_try_at(now, pause);
            let end = NoClaim::SendFailed {
                kind: last_error.clone(),
                next_try_at,
            };
            if run.attempts >= QUICK_TRIES {
                pace.report(
                    Level::Info,
                    format!(
                        "Swap {}: the next try to claim the {} maker payment is in {} s",
                        uuid,
                        ticker,
                        next_try_at - now
                    ),
                );
                run.shown = Some(ClaimRetry {
                    attempts: run.attempts,
                    first_failed_at,
                    last_tried_at: tried_at,
                    next_try_at,
                    last_error,
                });
                self.save_claim_retry(&run.shown, pace).await;
            }
            if !self.pause_between_tries(&mut run, next_try_at, end, &guard, pace).await {
                return stage.stopped();
            }
        }
    }

    /// The end of the claim stage with the claim `transaction`: `MakerPaymentSpent`, and the confirm stage next
    /// (CRD ch.51 §51.6L R128). `announce` sends the transaction-helper message; it is `false` for a kept
    /// transaction a node holds (§51.6M R143), whose message was sent at the send's error.
    fn claim_sent(&self, guard: &mut ClaimStageGuard<'_>, transaction: TransactionEnum, announce: bool) -> StageEnd {
        if announce {
            self.announce_claim(&transaction);
        }
        let claim = identifier(&transaction);
        log!({"Maker payment spend tx {:02x}", claim.tx_hash });
        guard.finish(ClaimStage::Confirming(claim.tx_hash.clone()), Ok(transaction));
        // CRD ch.51 §51.6L R128: the claim's confirmation is read next.
        (Some(TakerSwapCommand::ConfirmMakerPaymentSpend), vec![
            TakerSwapEvent::MakerPaymentSpent(claim),
        ])
    }

    fn announce_claim(&self, transaction: &TransactionEnum) {
        broadcast_p2p_tx_msg(
            &self.ctx,
            tx_helper_topic(self.maker_coin.ticker()),
            transaction,
            &self.p2p_privkey,
            &self.node_key_pair,
        );
    }

    /// What follows a send of a new claim that ended with the error `err` (CRD ch.51 §51.6L R137 item 2, §51.6M R145):
    /// the transaction-helper message for a kept transaction, the warning `line`, then, on a coin that has the read of
    /// a kept transaction, the wait of R142.
    ///
    /// `Ok` is the kept transaction when a node holds it: it counts as the claim (R143), and no entry of R118 is
    /// added. Otherwise the entry of R118 is added when the error kept the transaction, `kept` is the claim the stage
    /// still has afterwards, and the answer is the kind of the failure for the saved swap.
    async fn claim_send_failed(
        &self,
        err: &TransactionErr,
        line: String,
        kept: &mut Option<KeptClaim>,
        pace: Pace,
    ) -> Result<TransactionEnum, String> {
        let followed = followed_send(&self.maker_coin, err);
        let is_followed = followed.is_some();
        let kept_tx = err.get_tx();
        if let Some(tx) = kept_tx.as_ref() {
            self.announce_claim(tx);
        }
        pace.report(Level::Warn, line);
        // CRD ch.51 §51.6M, status note of 2026-12-29, item 3: a refusal of the claim's signatures is named.
        let ticker = self.maker_coin.ticker();
        let rejection = err.get_plain_text_format();
        say_refused_signature(&self.uuid, "taker", ticker, "claim", &rejection);
        let text = self.without_node_names(&ERRL!("{}", rejection));
        pace.report(
            Level::Debug,
            format!("Swap {}: the claim send failed: {}", id_for_log(&self.uuid), text),
        );
        let step = FollowedStep::Claim;
        let end = wait_if_followed(followed, &self.uuid, "taker", step, None, pace.follow).await;
        if let (true, Some(tx)) = (is_followed, kept_tx.clone()) {
            // The claim of this send takes the place of an earlier one.
            *kept = Some(KeptClaim::not_asked_yet(tx));
            self.note_answer(kept, &end, pace);
        }
        let wait_end = match end {
            KeptSendEnd::Held(held) => return Ok(*held),
            KeptSendEnd::NotHeld(wait_end) | KeptSendEnd::NonceUsed(wait_end) => wait_end,
        };
        // R137 item 2: a failed send that kept its transaction gets the entry of R118. Its text starts with the phrase
        // of a refusal of the signatures (CRD ch.51 §51.6M, status note of 2026-12-29, item 3).
        let text = with_signature_phrase(with_wait_end(text, wait_end), ticker);
        record_taker_claim_failure(&self.ctx, &self.uuid, ticker, kept_tx, &text).await;
        Err(claim_failure_kind(err, wait_end, ticker))
    }

    /// Keeps in `kept` what `end`, the coin's answer about that claim, says, and answers what follows. A claim whose
    /// nonce another transaction used can never be mined, so the stage forgets it; every other one can still be taken
    /// by a node and stays.
    fn note_answer(&self, kept: &mut Option<KeptClaim>, end: &KeptSendEnd, pace: Pace) -> AfterKeptClaim {
        let now = pace.now();
        let next = after_kept_claim(end, now, self.maker_payment_lock.load(Ordering::Relaxed));
        if matches!(end, KeptSendEnd::NonceUsed(_)) {
            *kept = None;
        } else if let Some(claim) = kept.as_mut() {
            claim.asked_at = Some(now);
            claim.last = Some(next);
            claim.unread = state_was_not_read(end);
            claim.cleared = next == AfterKeptClaim::Sign;
        }
        next
    }

    /// Asks about the claim the stage still has before a new one is signed. It is not asked about twice within
    /// [`ASK_VALID_SECS`], except when its state could not be read: then every new claim waits for an answer.
    async fn ask_about_kept_claim(&self, kept: &mut Option<KeptClaim>, pace: Pace) -> BeforeSend {
        let Some(claim) = kept.as_ref() else {
            return BeforeSend::NoKeptClaim;
        };
        let asked_recently = claim.asked_at.is_some_and(|at| pace.now() < at + ASK_VALID_SECS);
        if claim.cleared || (asked_recently && !claim.unread) {
            return match claim.last {
                Some(AfterKeptClaim::Sent) => BeforeSend::Held(Box::new(claim.tx.clone())),
                _ => BeforeSend::Sign,
            };
        }
        let tx = claim.tx.clone();
        let step = FollowedStep::Claim;
        let end = match self.read_claim_of_another_sender(&tx).await {
            Some(end) => end,
            None => match ask_again(&self.maker_coin, &tx, &self.uuid, "taker", step, pace.follow).await {
                Some(end) => end,
                None => {
                    *kept = None;
                    return BeforeSend::NoKeptClaim;
                },
            },
        };
        match self.note_answer(kept, &end, pace) {
            AfterKeptClaim::Sent => BeforeSend::Held(Box::new(tx)),
            AfterKeptClaim::AskAgain => BeforeSend::AskAgain,
            AfterKeptClaim::Sign => BeforeSend::Sign,
        }
    }

    /// The answer about `tx`, an EVM claim that another address signed, such as the claim of a watcher or a claim of
    /// the recovery record that the node made with another wallet; `None` for every other claim. The rules of the read
    /// of a kept transaction are about the nonces of the node's own address, so they are not used: a node that
    /// returns the claim holds it, and the stage waits for it; a claim that no node returns lets a new claim be
    /// signed, after a look that finds the payment unspent. A read without an answer counts as an unread state.
    async fn read_claim_of_another_sender(&self, tx: &TransactionEnum) -> Option<KeptSendEnd> {
        let TransactionEnum::SignedEthTx(signed) = tx else {
            return None;
        };
        let mine = self.maker_coin.my_address().ok().and_then(|a| addr_from_str(&a).ok())?;
        if signed.sender() == mine {
            return None;
        }
        let request = RawTransactionRequest {
            coin: self.maker_coin.ticker().to_owned(),
            tx_hash: format!("{:02x}", tx.tx_hash()),
        };
        Some(match self.maker_coin.get_raw_transaction(request).compat().await {
            Ok(_) => KeptSendEnd::Held(Box::new(tx.clone())),
            Err(e) => match e.into_inner() {
                RawTransactionError::HashNotExist(_) => KeptSendEnd::NotHeld(None),
                _ => KeptSendEnd::NotHeld(Some(STATE_NOT_READ)),
            },
        })
    }

    /// Waits until `until` on the clock of `pace`, and checks at least once a second whether the node is stopping and
    /// whether a try is `requested`.
    async fn pause_until(&self, until: u64, requested: impl Fn() -> bool, pace: Pace) -> PauseEnd {
        loop {
            if self.ctx.is_stopping() {
                return PauseEnd::Stopping;
            }
            if pace.now() >= until {
                return PauseEnd::Passed;
            }
            if requested() {
                return PauseEnd::Requested;
            }
            (pace.claim.pause_step)(1.).await;
        }
    }

    /// The pause before the next try or look of the send stage, after one that ended with `end`, which the waiting
    /// callers get. The saved swap shows the end of the pause as the next try, except for the short pauses between
    /// quick looks that nobody waits for. A caller that comes during the pause ends it. Answers `false` when the node
    /// is stopping.
    async fn pause_between_tries(
        &self,
        run: &mut SendRun,
        until: u64,
        end: NoClaim,
        guard: &ClaimStageGuard<'_>,
        pace: Pace,
    ) -> bool {
        if let Some(kept) = run.kept.as_mut() {
            kept.cleared = false;
        }
        let shown_already = run.shown.as_ref().is_none_or(|shown| shown.next_try_at == until);
        if !shown_already && (until >= pace.now() + SHOWN_PAUSE_SECS || guard.is_waited_for()) {
            if let Some(shown) = run.shown.as_mut() {
                shown.next_try_at = until;
            }
            self.save_claim_retry(&run.shown, pace).await;
        }
        guard.pause(end);
        match self.pause_until(until, || guard.is_waited_for(), pace).await {
            PauseEnd::Stopping => return false,
            PauseEnd::Passed => (),
            PauseEnd::Requested => {
                run.requested = Some(PausedAt {
                    planned: until,
                    counts: run.counts.clone(),
                });
                run.ask_about_the_kept_claim_first();
            },
        }
        guard.begin_try();
        true
    }

    /// Writes the state of the tries into the saved swap. The record is read, changed and written whole, so only the
    /// stage itself may do it, never a spawned task: the run saves nothing else while a stage runs.
    async fn save_claim_retry(&self, retry: &Option<ClaimRetry>, pace: Pace) {
        let saved = async {
            let mut record = match SavedSwap::load_my_swap_from_db(&self.ctx, self.uuid).await {
                Ok(Some(SavedSwap::Taker(record))) => record,
                Ok(_) => return ERR!("the swap has no taker record"),
                Err(e) => return ERR!("{}", e),
            };
            record.claim_retry = retry.clone();
            try_s!(SavedSwap::Taker(record).save_to_db(&self.ctx).await);
            Ok(())
        };
        if let Err(e) = saved.await {
            pace.report(
                Level::Error,
                format!(
                    "Swap {}: the state of the tries to send the claim could not be saved: {}",
                    id_for_log(&self.uuid),
                    e
                ),
            );
        }
    }

    /// `text` without the name of a node; the tickers of the swap are kept.
    pub(super) fn without_node_names(&self, text: &str) -> String {
        strip_node_names(text, &[self.maker_coin.ticker(), self.taker_coin.ticker()])
    }

    /// Whether `refund`, the maker's refund that a look found, is final. A look at a UTXO-based coin sees the pool of
    /// unconfirmed transactions too, so there the refund needs one confirmation. The look of every other coin reads
    /// the state of the chain, which is the answer already.
    async fn refund_is_confirmed(&self, refund: &TransactionEnum, pace: Pace) -> bool {
        self.spend_of_maker_payment_is_final(refund, pace.now()).await
    }

    /// Whether `spend`, a spend of the maker payment that a look found (a claim or the maker's refund), is final, by
    /// the rule of [`Self::refund_is_confirmed`]; `now` is the time of the look in seconds since the epoch.
    pub(super) async fn spend_of_maker_payment_is_final(&self, spend: &TransactionEnum, now: u64) -> bool {
        spend_is_final(&self.maker_coin, spend, now).await
    }

    /// Whether `claim`, a claim of the maker payment that a look found, is final for the swap: it needs the swap's own
    /// maker-coin confirmation count, at least one. At a count of one this is [`Self::spend_of_maker_payment_is_final`];
    /// above one the claim's confirmations are read on every coin, within the same bound. `now` is the time of the
    /// look in seconds since the epoch.
    pub(super) async fn claim_of_maker_payment_is_final(&self, claim: &TransactionEnum, now: u64) -> bool {
        let confirmations = std::cmp::max(1, self.r().data.maker_payment_confirmations);
        // The claim read from the HTLC record was never sent; the state of the HTLC is the answer already.
        if claim.is_claim_from_record() {
            return true;
        }
        if confirmations == 1 {
            return self.spend_of_maker_payment_is_final(claim, now).await;
        }
        let read = self.maker_coin.wait_for_confirmations(
            &claim.tx_hex(),
            confirmations,
            false,
            now + REFUND_READ_SECS,
            WAIT_CONFIRM_INTERVAL,
        );
        read.compat().await.is_ok()
    }

    fn say_unconfirmed_refund(&self, refund: &TransactionEnum, looks: u32, pace: Pace) {
        let level = if looks <= 1 { Level::Info } else { Level::Debug };
        pace.report(
            level,
            format!(
                "Swap {}: the maker's refund {} of its {} payment is not confirmed; nothing is sent, and the payment is looked at again",
                id_for_log(&self.uuid),
                refund_in_text(refund),
                self.maker_coin.ticker()
            ),
        );
    }

    /// The line for the operator after a look at the maker payment without an agreed answer, `reason`, when nothing is
    /// sent: a warning the first time in a stage (`wait_log`).
    fn say_nothing_is_sent(&self, wait_log: &mut WaitLog, reason: &str, pace: Pace) {
        let (level, text) = wait_log.next_line(self.maker_coin.ticker(), Read::MakerPaymentLook, reason);
        pace.report(level, format!("Swap {}: {}", id_for_log(&self.uuid), text));
    }

    /// The line for the operator when nothing is signed because the state of the kept claim could not be read: a
    /// warning the first time in a stage (`warned`).
    fn say_claim_is_unread(&self, warned: &mut bool, kept: &Option<KeptClaim>, pace: Pace) {
        let Some(kept) = kept.as_ref() else {
            return;
        };
        let level = match std::mem::replace(warned, true) {
            false => Level::Warn,
            true => Level::Debug,
        };
        let lock = self.maker_payment_lock.load(Ordering::Relaxed);
        let text = unread_claim_text(self.maker_coin.ticker(), &kept.tx.tx_hash(), lock);
        pace.report(level, format!("Swap {}: {}", id_for_log(&self.uuid), text));
    }

    /// The end of a claim stage on the maker's confirmed refund, with its failure event `event`. The taker payment is
    /// looked at first (`look`): the maker's spend of it is recorded, and when that spend never got into the chain the
    /// taker can refund its payment at once. A spend ends the swap as before, and so does a swap that holds no taker
    /// payment; an unspent payment, a look without an answer and a refund that is already in the chain go on into the
    /// refund stage, whose own look decides.
    ///
    /// The fact that the maker's refund is confirmed is kept in memory as well, so that the refund stage is not handed
    /// back to the claim stages (CRD ch.51 §51.6L R132).
    fn end_on_confirmed_refund(&self, look: TakerPaymentLook, event: TakerSwapEvent) -> StageEnd {
        self.maker_payment_refunded.store(true, Ordering::Relaxed);
        let next = match look {
            TakerPaymentLook::Spent | TakerPaymentLook::NoPayment => TakerSwapCommand::Finish,
            TakerPaymentLook::Unspent | TakerPaymentLook::Refunded | TakerPaymentLook::NoAnswer => {
                TakerSwapCommand::RefundTakerPayment
            },
        };
        (Some(next), vec![event])
    }

    /// One look at the taker payment, with the agreement of the taker coin and within `bound_secs`: the maker's spend
    /// of it is recorded, so an unspent payment is the case where that spend never got into the chain.
    pub(super) async fn look_at_taker_payment(&self, bound_secs: f64) -> TakerPaymentLook {
        let (taker_payment, my_pub, other_pub, secret_hash, time_lock, start_block, contract_address) = {
            let r = self.r();
            let Some(taker_payment) = r.taker_payment.as_ref().map(|tx| tx.tx_hex.0.clone()) else {
                return TakerPaymentLook::NoPayment;
            };
            (
                taker_payment,
                r.my_taker_coin_htlc_pub,
                r.other_taker_coin_htlc_pub,
                r.secret_hash.0.clone(),
                r.data.taker_payment_lock as u32,
                r.data.taker_coin_start_block,
                r.data.taker_coin_swap_contract_address.clone(),
            )
        };
        let searched = self
            .taker_coin
            .search_for_swap_tx_spend_my(
                time_lock,
                my_pub.as_slice(),
                other_pub.as_slice(),
                &secret_hash,
                &taker_payment,
                start_block,
                &contract_address,
            )
            .timeout_secs(bound_secs)
            .await;
        match searched {
            Ok(Ok(None)) => TakerPaymentLook::Unspent,
            Ok(Ok(Some(FoundSwapTxSpend::Spent(_)))) => TakerPaymentLook::Spent,
            // A refund that the chain shows without its transaction is a refund in the chain as well (CRD ch.51, the
            // status note of 2026-12-19 after R118, item 5).
            Ok(Ok(Some(FoundSwapTxSpend::Refunded(_) | FoundSwapTxSpend::RefundedWithoutTx))) => {
                TakerPaymentLook::Refunded
            },
            Ok(Err(_)) | Err(_) => TakerPaymentLook::NoAnswer,
        }
    }

    /// The clause of a failure text for the answer `look`: only an unspent taker payment is named.
    fn unspent_taker_payment_note(&self, look: TakerPaymentLook) -> String {
        match look {
            TakerPaymentLook::Unspent => format!("; the {} taker payment is unspent", self.taker_coin.ticker()),
            TakerPaymentLook::Spent
            | TakerPaymentLook::Refunded
            | TakerPaymentLook::NoAnswer
            | TakerPaymentLook::NoPayment => String::new(),
        }
    }

    /// `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` (CRD ch.51 §51.6L R128 to R131, R138): the recorded claim is read until it
    /// is confirmed or the maker's refund is. A claim that takes the place of the recorded one is not an event: after
    /// a restart the recorded claim is read again, and a look adopts the one that was mined.
    pub(super) async fn confirm_maker_payment_spend(
        &self,
        pacing: ClaimWaitPacing,
        follow: KeptSendPacing,
    ) -> Result<StageEnd, String> {
        let pace = Pace { claim: pacing, follow };
        let (claim, confirmations) = {
            let r = self.r();
            match r.maker_payment_spend.clone() {
                Some(claim) => (claim, r.data.maker_payment_confirmations),
                None => return ERR!("No claim of the maker payment is recorded"),
            }
        };
        let coin = &self.maker_coin;
        let lock = self.maker_payment_lock.load(Ordering::Relaxed);
        let interval = pace.claim.rebroadcast_interval_secs;
        let entered_at = pace.now();
        // Plan part 4: on a UTXO coin a raise that has stopped for the run leaves the looks to R138.
        let utxo = coin.claim_is_utxo_transaction();
        // Plan `legacy-claim-finality-and-fee-raise`, part 3: on a coin that raises the fee of a pending claim, the
        // stage starts from the newest variant of the recovery record, which takes the place of the claim of the
        // record that is asked about besides the recorded one.
        let (claim, extra, raise) = if coin.raises_pending_claim_fee() {
            // On the heap, as the frame of this stage is polled on the stack of its caller.
            let (current, raise) = Box::pin(start_raise(self, &claim, entered_at, &pace.claim)).await;
            (current, None, Some(raise))
        } else {
            let extra = self.newer_claim_of_the_record(&claim, pace).await;
            (claim, extra, None)
        };
        let mut run = ConfirmRun {
            stage: self.claim_requests.enter_confirm_stage(claim.tx_hash.clone()),
            kept: self.claim_to_ask_about(coin.tx_enum_from_bytes(&claim.tx_hex).ok()),
            extra,
            claim,
            new_claim_due: false,
            claim_expiry_from: None,
            resends: 0,
            next_resend_at: entered_at,
            next_look_at: not_past_the_lead(entered_at, entered_at + interval, lock),
            quiet_until: entered_at,
            unread_replacements: 0,
            next_unread_replacement_at: entered_at,
            unanswered: UnansweredLooks::default(),
            refund_looks: 0,
            wait_log: WaitLog::new(),
            unread_claim_warned: false,
            raise,
            race_open: false,
            broadcast_refusal_said: false,
        };
        // The recorded claim is the empty placeholder: the module shows the maker payment claimed, and no claim was
        // sent by this swap. The state of the HTLC is final; nothing is read, sent again or recorded as a claim.
        if run.claim.is_record_claim_placeholder() && coin.refunds_own_payment_by_chain() {
            run.stage.finish(ClaimStage::Ending, Err(NoClaim::Finishing));
            return Ok((Some(TakerSwapCommand::Finish), vec![
                TakerSwapEvent::MakerPaymentSpendConfirmed,
            ]));
        }
        let mut warned = false;
        loop {
            if self.ctx.is_stopping() {
                return Ok(confirm_stopped());
            }
            // A read is bounded on every coin, so that the stage can look at the maker payment and stop.
            let now = pace.now();
            let mut read_until = run.next_look_at.clamp(now, now + interval);
            if let Some(until) = run.raise.as_ref().and_then(|raise| raise.read_until_on(now, utxo)) {
                read_until = read_until.min(until);
            }
            let hex = &run.claim.tx_hex;
            let read = coin.wait_for_confirmations(hex, confirmations, false, read_until, WAIT_CONFIRM_INTERVAL);
            let error = match read.compat().await {
                Ok(()) => {
                    // The claim that really confirmed goes to the recovery record before the event that ends the
                    // stage, so that a stop between the two leaves the entry.
                    self.note_confirmed_claim_of_failed_swap(&run.claim, pace).await;
                    run.stage.finish(ClaimStage::Ending, Err(NoClaim::Finishing));
                    return Ok((Some(TakerSwapCommand::Finish), vec![
                        TakerSwapEvent::MakerPaymentSpendConfirmed,
                    ]));
                },
                Err(e) => e,
            };
            pace.report(
                Level::Debug,
                read_ended_line(&self.uuid, coin.ticker(), &run.claim, &self.without_node_names(&error)),
            );
            if !warned {
                warned = true;
                pace.report(
                    Level::Warn,
                    format!(
                        "Swap {}: the {} claim {:02x} is not confirmed yet; its confirmation is read again every {} s",
                        id_for_log(&self.uuid),
                        coin.ticker(),
                        run.claim.tx_hash,
                        WAIT_CONFIRM_INTERVAL
                    ),
                );
            }
            if self.ctx.is_stopping() {
                return Ok(confirm_stopped());
            }
            // The 30 days after the swap's last lock time end the care with the failed event of the stage: nothing
            // is claimed, refunded or sent after it, and `recover_funds_of_swap` stays available (plan
            // `claim-care-by-chain-time`, decision 9).
            if pace.now() >= self.claim_care_end(pace.claim.care_limit_secs) {
                let text = claim_care_limit_text(coin.ticker(), &run.claim);
                run.stage.finish(ClaimStage::Ending, Err(NoClaim::Finishing));
                return Ok((Some(TakerSwapCommand::Finish), vec![
                    TakerSwapEvent::MakerPaymentSpendConfirmFailed(text.into()),
                ]));
            }
            // The urgency: the gate ends nothing, and a gate that cannot be read counts as "not yet".
            let claim_now = run.claim.clone();
            self.note_race(&mut run.race_open, Some(&claim_now), pace).await;

            let failed = is_mined_and_failed(&error);
            let claim_read = run.claim.tx_hash.clone();
            let raise_due = !failed
                && run
                    .raise
                    .as_ref()
                    .is_some_and(|raise| raise.is_due_on(pace.now(), utxo));
            if raise_due || pace.now() >= run.look_due_at(failed) {
                let broadcast_at = run.next_look_at;
                if let Some(end) = self.look_from_confirm_stage(&mut run, failed, raise_due, pace).await {
                    return Ok(end);
                }
                // Plan part 4: on a UTXO coin a raise that is not the last one before the time of R138 and sends nothing
                // leaves that time as it is, so the raises cannot keep putting the broadcast off.
                let keeps_time = utxo
                    && raise_due
                    && run.claim.tx_hash == claim_read
                    && run.refund_looks == 0
                    && run
                        .raise
                        .as_ref()
                        .is_some_and(|raise| !raise.is_the_last_before(broadcast_at));
                if keeps_time {
                    run.next_look_at = run.next_look_at.min(broadcast_at);
                }
            }
            let now = pace.now();
            let mut next_read_at = not_past_the_lead(now, now + pace.claim.read_retry_secs as u64, lock);
            if failed && run.claim.tx_hash == claim_read {
                // The answer about this claim is final; it is read again when there is something to do.
                next_read_at = next_read_at.max(run.look_due_at(failed));
            }
            if let PauseEnd::Stopping = self.pause_until(next_read_at, || false, pace).await {
                return Ok(confirm_stopped());
            }
        }
    }

    /// The claim of the recovery record that the confirm stage asks about besides `recorded` ([`ConfirmRun::extra`]):
    /// the newest claim entry on the maker coin, of any origin, that is another transaction and ended after the last
    /// event of the saved swap that recorded a claim. A UTXO claim is never asked about ([`Self::claim_to_ask_about`]).
    /// A saved swap or a recovery record that cannot be read gives none, with one warning; so does a swap without a
    /// saved taker record, without a line.
    async fn newer_claim_of_the_record(&self, recorded: &TransactionIdentifier, pace: Pace) -> Option<KeptClaim> {
        if self.maker_coin.claim_is_utxo_transaction() {
            return None;
        }
        let found = async {
            let recorded_at = match SavedSwap::load_my_swap_from_db(&self.ctx, self.uuid).await {
                Ok(Some(SavedSwap::Taker(saved))) => saved
                    .events
                    .iter()
                    .rev()
                    .find(|saved| {
                        matches!(
                            saved.event,
                            TakerSwapEvent::MakerPaymentSpent(_) | TakerSwapEvent::MakerPaymentSpentByWatcher(_)
                        )
                    })
                    .map_or(0, |saved| saved.timestamp),
                // Without a saved taker record there is no claim of an earlier run to ask about.
                Ok(_) => return Ok(None),
                Err(e) => return ERR!("{}", e),
            };
            let ticker = self.maker_coin.ticker();
            newest_claim_after(&self.ctx, &self.uuid, ticker, &recorded.tx_hash, recorded_at).await
        };
        match found.await {
            Ok(bytes) => {
                let tx = bytes.and_then(|bytes| self.maker_coin.tx_enum_from_bytes(&bytes).ok());
                self.claim_to_ask_about(tx)
            },
            Err(e) => {
                pace.report(
                    Level::Warn,
                    format!(
                        "Swap {}: the recovery record could not be read, so no later claim is asked about: {}",
                        id_for_log(&self.uuid),
                        e
                    ),
                );
                None
            },
        }
    }

    /// Writes `claim`, the claim the confirm stage found confirmed, to the recovery record when the saved swap holds a
    /// failure event: the swap ends as failed, and a wallet is shown the money it got later. The saved events decide,
    /// not what this run did, so a run that resumed such a swap writes it too. A record that cannot be read writes
    /// nothing, with one warning.
    async fn note_confirmed_claim_of_failed_swap(&self, claim: &TransactionIdentifier, pace: Pace) {
        let failed = match SavedSwap::load_my_swap_from_db(&self.ctx, self.uuid).await {
            Ok(Some(SavedSwap::Taker(saved))) => saved.events.iter().any(|saved| saved.event.is_error()),
            Ok(_) => false,
            Err(e) => {
                pace.report(
                    Level::Warn,
                    format!(
                        "Swap {}: the saved swap could not be read, so the confirmed claim is not written to the recovery record: {}",
                        id_for_log(&self.uuid),
                        e
                    ),
                );
                false
            },
        };
        if failed {
            record_confirmed_claim(&self.ctx, &self.uuid, self.maker_coin.ticker(), claim, now_ms()).await;
        }
    }

    /// Asks about the claim of the recovery record ([`ConfirmRun::extra`]) before a new claim is signed, and answers
    /// whether nothing may be signed now. A node that holds it makes it the current claim, and the stage reads it from
    /// then on; a claim that is mined and failed counts as held, so the next read finds the failure and the resend
    /// follows. While its state cannot be read before the lead moment, nothing is signed and the stage keeps quiet
    /// for one rebroadcast interval.
    async fn later_claim_stops_signing(&self, run: &mut ConfirmRun<'_>, pace: Pace) -> bool {
        match self.ask_about_kept_claim(&mut run.extra, pace).await {
            BeforeSend::NoKeptClaim | BeforeSend::Sign => {
                run.extra = None;
                false
            },
            BeforeSend::Held(tx) => {
                run.set_claim(identifier(&tx));
                run.kept = run.extra.take();
                run.new_claim_due = false;
                let now = pace.now();
                let lock = self.maker_payment_lock.load(Ordering::Relaxed);
                run.next_look_at = not_past_the_lead(now, now + pace.claim.rebroadcast_interval_secs, lock);
                pace.report(
                    Level::Info,
                    claim_adopted_line(&self.uuid, self.maker_coin.ticker(), &run.claim),
                );
                true
            },
            BeforeSend::AskAgain => {
                self.say_claim_is_unread(&mut run.unread_claim_warned, &run.extra, pace);
                run.quiet_until = pace.now() + pace.claim.rebroadcast_interval_secs;
                true
            },
        }
    }

    /// The claim `tx` as the one the confirm stage asks about, on a coin whose claim is not a UTXO transaction: the
    /// bytes of a UTXO claim are broadcast again instead (R138).
    fn claim_to_ask_about(&self, tx: Option<TransactionEnum>) -> Option<KeptClaim> {
        tx.filter(|_| !self.maker_coin.claim_is_utxo_transaction())
            .map(KeptClaim::not_asked_yet)
    }

    /// One look of the confirm stage at the maker payment after a read that ended without a confirmation, and what it
    /// leads to. `failed` says that the read answered that the claim was mined and failed; `raise_due` that a raise of
    /// the claim's fee is due, which follows a look that finds the payment unspent (plan
    /// `legacy-claim-finality-and-fee-raise`, part 3). `Some` is the end of the stage.
    async fn look_from_confirm_stage(
        &self,
        run: &mut ConfirmRun<'_>,
        failed: bool,
        raise_due: bool,
        pace: Pace,
    ) -> Option<StageEnd> {
        let uuid = id_for_log(&self.uuid);
        let coin = &self.maker_coin;
        let ticker = coin.ticker();
        let lock = self.maker_payment_lock.load(Ordering::Relaxed);
        let interval = pace.claim.rebroadcast_interval_secs;
        let broadcast_at = run.next_look_at;
        loop {
            if let (true, Some(raise)) = (raise_due, run.raise.as_mut()) {
                raise.attempted(pace.now(), &pace.claim);
            }
            // Plan part 4: whether the time of R138 has come too when the look is made for a raise, or comes before the
            // next raise.
            let broadcast_due = !raise_due
                || run
                    .raise
                    .as_ref()
                    .is_some_and(|raise| raise.is_the_last_before(broadcast_at));
            let look = self.look_at_claimed_payment(pace.claim.look_bound_secs).await;
            let looked_at = pace.now();
            run.next_look_at = not_past_the_lead(looked_at, looked_at + interval, lock);
            let is_utxo = coin.claim_is_utxo_transaction();
            let may_send = look_may_be_followed_by_a_send(&look, is_utxo, false);
            let agreed_unspent = matches!(look, ClaimLook::Nothing);
            match look {
                // The claim read from the HTLC record was never sent: the state of the HTLC is final.
                ClaimLook::Spent(tx) if tx.is_claim_from_record() => {
                    run.stage.finish(ClaimStage::Ending, Err(NoClaim::Finishing));
                    return Some((Some(TakerSwapCommand::Finish), vec![
                        TakerSwapEvent::MakerPaymentSpendConfirmed,
                    ]));
                },
                ClaimLook::Spent(tx) => {
                    run.unanswered.answered();
                    run.refund_looks = 0;
                    if tx.tx_hash() != run.claim.tx_hash {
                        run.set_claim(identifier(&tx));
                        run.kept = self.claim_to_ask_about(Some(tx));
                        run.new_claim_due = false;
                        pace.report(Level::Info, claim_adopted_line(&self.uuid, ticker, &run.claim));
                    }
                    // Plan part 4: on a UTXO coin the look also sees a claim that waits in a memory pool; it is held
                    // as a variant, and a due raise goes on, as the coin answers whether a variant is mined.
                    if let (true, Some(raise)) = (is_utxo, run.raise.as_mut()) {
                        raise.hold(&run.claim);
                        if raise_due {
                            return Box::pin(self.raise_or_broadcast(run, broadcast_due, pace)).await;
                        }
                    }
                    return None;
                },
                ClaimLook::Refunded(refund) => {
                    if self.refund_is_confirmed(&refund, pace).await {
                        let look = self.look_at_taker_payment(pace.claim.look_bound_secs).await;
                        let unspent = self.unspent_taker_payment_note(look);
                        let text = refunded_after_claim_text(ticker, &run.claim, &refund_in_text(&refund), &unspent);
                        run.stage.finish(ClaimStage::Ending, Err(NoClaim::Refunded));
                        // R131 item 2: no refund chain follows while the taker payment is spent.
                        return Some(self.end_on_confirmed_refund(
                            look,
                            TakerSwapEvent::MakerPaymentSpendConfirmFailed(text.into()),
                        ));
                    }
                    run.unanswered.answered();
                    run.refund_looks = run.refund_looks.saturating_add(1);
                    self.say_unconfirmed_refund(&refund, run.refund_looks, pace);
                    let now = pace.now();
                    run.quiet_until = now + unconfirmed_refund_pause_secs(run.refund_looks, now, lock);
                    run.next_look_at = run.quiet_until;
                    return None;
                },
                ClaimLook::Undetermined(reason) => {
                    let reason = self.without_node_names(&reason);
                    let sends = may_send && !failed && broadcast_due;
                    let follows = if sends {
                        "the claim's bytes are broadcast all the same"
                    } else {
                        "nothing new is sent"
                    };
                    pace.report(
                        Level::Debug,
                        format!(
                            "Swap {}: the look at the {} payment gave no answer, {}: {}",
                            uuid, ticker, follows, reason
                        ),
                    );
                    if !sends {
                        self.say_nothing_is_sent(&mut run.wait_log, &reason, pace);
                    }
                    if failed {
                        let now = pace.now();
                        run.quiet_until = now + run.unanswered.pause_after(now, lock, run.race_open).min(interval);
                        run.next_look_at = run.quiet_until;
                        return None;
                    }
                },
                ClaimLook::Nothing => {
                    run.unanswered.answered();
                    run.refund_looks = 0;
                },
            }

            if self.ctx.is_stopping() {
                return Some(confirm_stopped());
            }
            if failed {
                return match looked_at >= run.next_resend_at {
                    true => self.resend_failed_claim(run, pace).await,
                    false => None,
                };
            }
            if is_utxo {
                // Plan part 4: a due raise runs in the place of the broadcast of R138 after a look that agreed the
                // payment is unspent; without an agreed answer nothing is replaced, and R138 goes on.
                if raise_due && agreed_unspent {
                    return Box::pin(self.raise_or_broadcast(run, broadcast_due, pace)).await;
                }
                return match may_send && broadcast_due {
                    true => self.broadcast_claim_again(run, false, pace).await,
                    false => None,
                };
            }
            if raise_due && agreed_unspent {
                return Box::pin(self.raise_claim_fee(run, RaiseAsk::Due, pace)).await;
            }
            let expiry_bound = coin.claim_expiry_bound_secs();
            let expired_claim_is_due = match expiry_bound {
                Some(bound) if agreed_unspent => {
                    let from = *run.claim_expiry_from.get_or_insert(looked_at);
                    looked_at >= from.saturating_add(bound)
                },
                _ => false,
            };
            let reason = match self.ask_about_kept_claim(&mut run.kept, pace).await {
                BeforeSend::Held(tx) => {
                    if tx.tx_hash() != run.claim.tx_hash {
                        run.set_claim(identifier(&tx));
                    }
                    return None;
                },
                BeforeSend::AskAgain => {
                    self.say_claim_is_unread(&mut run.unread_claim_warned, &run.kept, pace);
                    return None;
                },
                // A claim that expires (TRON) is replaced only in a round whose look agreed the payment is unspent,
                // and only after the claim can no longer land; no claim is kept for such a coin.
                BeforeSend::NoKeptClaim if !(expired_claim_is_due || expiry_bound.is_none() && run.new_claim_due) => {
                    return None
                },
                BeforeSend::NoKeptClaim | BeforeSend::Sign => match run.kept.as_ref() {
                    None if self.maker_coin.claim_expiry_bound_secs().is_some() => {
                        "the claim was not found on the chain and has expired"
                    },
                    None => "another transaction used its nonce",
                    Some(kept) if kept.unread => "its state cannot be read",
                    Some(_) => "no node holds it",
                },
            };
            run.new_claim_due = run.kept.is_none();
            let unread = run.kept.as_ref().is_some_and(|kept| kept.unread);
            let may_send = may_send && !(unread && looked_at < run.next_unread_replacement_at);
            let look_is_valid = pace.now() <= looked_at + LOOK_VALID_SECS;
            if may_send && !look_is_valid && !self.ctx.is_stopping() {
                continue;
            }
            if let Some(kept) = run.kept.as_mut() {
                kept.cleared = false;
            }
            if !may_send {
                return None;
            }
            let end = self.send_new_claim(run, reason, pace).await;
            if unread {
                run.unread_replacements = run.unread_replacements.saturating_add(1);
                run.next_unread_replacement_at =
                    next_resend_at(run.unread_replacements, pace.now(), lock, run.race_open);
            }
            return end;
        }
    }

    /// Sends the claim again that was mined and failed (R130): the first [`QUICK_TRIES`] resends of a run follow the
    /// reads, the later ones are an hour apart.
    async fn resend_failed_claim(&self, run: &mut ConfirmRun<'_>, pace: Pace) -> Option<StageEnd> {
        if self.later_claim_stops_signing(run, pace).await {
            return None;
        }
        run.resends = run.resends.saturating_add(1);
        let sent = send_failed_claim_again(self, &run.claim, run.resends, pace.claim.report).await;
        let now = pace.now();
        let lock = self.maker_payment_lock.load(Ordering::Relaxed);
        run.next_resend_at = next_resend_at(run.resends, now, lock, run.race_open);
        match sent {
            Ok(tx) => {
                run.set_claim(identifier(&tx));
                if let Some(raise) = run.raise.as_mut() {
                    // Plan part 3: the resend is a variant; a restart starts from it.
                    record_claim_variant(&self.ctx, &self.uuid, self.maker_coin.ticker(), &tx).await;
                    raise.restart_with(&run.claim, now, &pace.claim);
                }
                run.kept = self.claim_to_ask_about(Some(tx));
                run.claim_expiry_from = Some(now);
                run.next_look_at = not_past_the_lead(now, now + pace.claim.rebroadcast_interval_secs, lock);
                None
            },
            Err(err) if is_send_stopped_before_signing(&err.get_plain_text_format()) => Some(confirm_stopped()),
            Err(_) => None,
        }
    }

    /// Broadcasts the bytes of a UTXO claim again (R138), also after a look without an agreed answer: such a broadcast
    /// costs nothing when the payment is spent already. When the servers refuse them for their fee, a new claim is
    /// built, because these bytes can not get in any more. Every other outcome changes nothing.
    ///
    /// On a coin that raises the fee of a pending claim (plan part 4) the newest variant is broadcast, and a refusal
    /// for its fee gets a replacement whose fee is derived from the variants held, not a new claim at the current fee,
    /// which a server that holds the old variant refuses as a conflict. After a raise of the same step (`after_raise`)
    /// such a refusal only leaves the minimum it names to the next raise.
    async fn broadcast_claim_again(&self, run: &mut ConfirmRun<'_>, after_raise: bool, pace: Pace) -> Option<StageEnd> {
        let uuid = id_for_log(&self.uuid);
        let ticker = self.maker_coin.ticker();
        let sent = run
            .raise
            .as_ref()
            .and_then(ClaimRaise::newest)
            .cloned()
            .unwrap_or_else(|| run.claim.clone());
        pace.report(Level::Info, rebroadcast_line(&self.uuid, ticker, &sent));
        let refusal = match self.maker_coin.send_raw_tx_bytes(&sent.tx_hex).compat().await {
            Ok(_) => {
                pace.report(
                    Level::Debug,
                    format!("Swap {}: the {} servers took the claim's bytes", uuid, ticker),
                );
                return None;
            },
            Err(e) => e,
        };
        pace.report(
            Level::Debug,
            format!(
                "Swap {}: the {} servers did not take the claim's bytes: {}",
                uuid,
                ticker,
                self.without_node_names(&refusal)
            ),
        );
        // CRD ch.51 §51.6M, status note of 2026-12-30, item 1: a refusal for the signatures gets its line as well.
        say_refused_signature_once(
            &mut run.broadcast_refusal_said,
            &self.uuid,
            "taker",
            ticker,
            CLAIM_BROADCAST_STEP,
            &refusal,
        );
        parse_refusal(&refusal)?;
        if let Some(raise) = run.raise.as_mut() {
            raise.note_refused_broadcast(&refusal, &sent.tx_hex);
            if after_raise {
                return None;
            }
            return Box::pin(self.raise_claim_fee(run, RaiseAsk::BroadcastRefused, pace)).await;
        }
        self.send_new_claim(run, "the servers refuse its fee", pace).await
    }

    /// A due raise of the pending UTXO claim, which runs in the place of a broadcast of R138. When it broadcast nothing
    /// and that broadcast is due (`broadcast_due`), the broadcast follows in the same step (plan part 4): a raise is due
    /// at nearly every look, so the broadcasts would otherwise never come while no raise can send anything.
    async fn raise_or_broadcast(&self, run: &mut ConfirmRun<'_>, broadcast_due: bool, pace: Pace) -> Option<StageEnd> {
        let raise = run.raise.as_mut()?;
        match raise_pending_claim(self, raise, &run.claim, &pace.claim, RaiseAsk::Due).await {
            RaiseEnd::NothingBroadcast if broadcast_due && !self.ctx.is_stopping() => {
                self.broadcast_claim_again(run, true, pace).await
            },
            end => self.after_raise(run, end, pace).await,
        }
    }

    /// One raise of the fee of the current claim after a look that found the maker payment unspent (plan
    /// `legacy-claim-finality-and-fee-raise`, part 3). A coin that answers that another transaction may hold the
    /// claim's nonce gets a new claim, as a claim that dropped out does ([`Self::send_new_claim`]), and the new claim
    /// goes to the recovery record as a variant.
    async fn raise_claim_fee(&self, run: &mut ConfirmRun<'_>, ask: RaiseAsk, pace: Pace) -> Option<StageEnd> {
        let raise = run.raise.as_mut()?;
        let end = raise_pending_claim(self, raise, &run.claim, &pace.claim, ask).await;
        self.after_raise(run, end, pace).await
    }

    /// What the end of a raise changes for the stage.
    async fn after_raise(&self, run: &mut ConfirmRun<'_>, end: RaiseEnd, pace: Pace) -> Option<StageEnd> {
        match end {
            RaiseEnd::Unchanged | RaiseEnd::NothingBroadcast => None,
            RaiseEnd::Claim(claim) => {
                if claim.tx_hash != run.claim.tx_hash {
                    run.kept = self.claim_to_ask_about(self.maker_coin.tx_enum_from_bytes(&claim.tx_hex).ok());
                    run.set_claim(claim);
                    run.new_claim_due = false;
                }
                None
            },
            RaiseEnd::FreshClaimDue => {
                self.send_new_claim(run, "no node knows it and another transaction may hold its nonce", pace)
                    .await
            },
        }
    }

    /// Signs and sends a new claim in the place of the current one, which is kept as the current one when the send
    /// fails. `reason` is the fixed phrase of why. On a coin that raises the fee of a pending claim, a new claim is a
    /// new variant of the raise, written to the recovery record so that a restart starts from it.
    async fn send_new_claim(&self, run: &mut ConfirmRun<'_>, reason: &str, pace: Pace) -> Option<StageEnd> {
        let before = run.claim.tx_hash.clone();
        let end = Box::pin(self.send_new_claim_unraised(run, reason, pace)).await;
        if run.claim.tx_hash != before {
            if let Some(raise) = run.raise.as_mut() {
                if let Ok(tx) = self.maker_coin.tx_enum_from_bytes(&run.claim.tx_hex) {
                    record_claim_variant(&self.ctx, &self.uuid, self.maker_coin.ticker(), &tx).await;
                }
                raise.new_claim(&run.claim, pace.now(), &pace.claim);
            }
        }
        end
    }

    /// [`Self::send_new_claim`] without the note of the new variant.
    async fn send_new_claim_unraised(&self, run: &mut ConfirmRun<'_>, reason: &str, pace: Pace) -> Option<StageEnd> {
        let uuid = id_for_log(&self.uuid);
        let ticker = self.maker_coin.ticker();
        if self.ctx.is_stopping() {
            return Some(confirm_stopped());
        }
        if self.later_claim_stops_signing(run, pace).await {
            return None;
        }
        match self.send_claim(None).compat().await {
            Ok(tx) => {
                pace.report(
                    Level::Warn,
                    format!(
                        "Swap {}: the {} claim {:02x} is replaced, because {}; sent a new claim {:02x}",
                        uuid,
                        ticker,
                        run.claim.tx_hash,
                        reason,
                        tx.tx_hash()
                    ),
                );
                run.set_claim(identifier(&tx));
                run.kept = self.claim_to_ask_about(Some(tx));
                run.new_claim_due = false;
                run.claim_expiry_from = Some(pace.now());
            },
            Err(err) if is_send_stopped_before_signing(&err.get_plain_text_format()) => {
                return Some(confirm_stopped());
            },
            Err(err) => {
                let line = format!(
                    "Swap {}: the {} claim {:02x} has to be replaced, because {}; sending a new claim failed",
                    uuid, ticker, run.claim.tx_hash, reason
                );
                if let Ok(held) = self.claim_send_failed(&err, line, &mut run.kept, pace).await {
                    run.set_claim(identifier(&held));
                }
                run.new_claim_due = run.kept.is_none();
                run.claim_expiry_from = Some(pace.now());
            },
        }
        let now = pace.now();
        let lock = self.maker_payment_lock.load(Ordering::Relaxed);
        run.next_look_at = not_past_the_lead(now, now + pace.claim.rebroadcast_interval_secs, lock);
        None
    }
}

/// The end of the confirm stage when the node is stopping: no event, and the stage itself as the next step.
fn confirm_stopped() -> StageEnd { (Some(TakerSwapCommand::ConfirmMakerPaymentSpend), Vec::new()) }
