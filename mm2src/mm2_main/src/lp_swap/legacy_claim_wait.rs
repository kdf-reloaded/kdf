//! The legacy (V1) swap's wait for the confirmation of its own claim (CRD ch.51 §51.6L R128 to R134, R138).
//!
//! The taker's `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` and the maker's `STAGE-CONFIRM-SPEND` read the confirmation of
//! their current claim of the counterparty's payment. A claim that was mined and failed is sent again with a higher
//! gas limit after a look at the payment (R130); a claim on a UTXO-based coin that is not confirmed is broadcast again
//! with the same bytes (R138). The version-two machines keep their own wait (`swap_v2_common.rs`).
//!
//! The maker reads with [`wait_for_own_claim`]. Its care of the claim has no end by the wall clock (plan
//! `claim-care-by-chain-time`, Part A): it ends when the claim is confirmed (done), when the taker's refund of the taker
//! payment is confirmed (lost), or 30 days after the swap's last lock time. The taker's stage is in `taker_claim.rs` and
//! shares the look, the claim and the resend of a failed claim with the maker's.

use super::claim_fee_raise::{raise_pending_claim, send_fresh_claim, start_raise, ClaimRaise, RaiseAsk, RaiseEnd};
use super::evidence_wait::{clock_secs, refund_in_text};
use super::payment_retry::without_signed_bytes;
use super::recovery_record::{record_claim_variant, record_run_send_failure};
use super::signature_refusal::{say_refused_signature, say_refused_signature_once, CLAIM_BROADCAST_STEP};
use super::swap_v2_common::log_own_claim_line;
use super::taker_swap::spend_secret;
use super::taker_swap::REOPEN_LOOKBACK_SECS;
use super::{RecoveredSwapAction, TransactionIdentifier, WAIT_CONFIRM_INTERVAL};
use async_trait::async_trait;
use coins::broadcast_watch::{hand_over_built, hand_over_outcome, BroadcastOutcome};
use coins::saved_fee::{answer_means_already_known, refused_as_input_spent};
use coins::swap_evidence::is_mined_and_failed;
use coins::utxo::min_fee_retry::parse_refusal;
use coins::{ClaimGasStep, ClaimReplacement, FoundSwapTxSpend, LegacyClaimant, MmCoinEnum, TransactionEnum,
            TransactionErr, TransactionFut};
use common::executor::Timer;
use common::log::id_for_log;
use common::log::log_crate::Level;
use common::mm_number::BigDecimal;
use futures::compat::Future01CompatExt;
use futures::future::BoxFuture;
use futures::FutureExt;
use mm2_core::mm_ctx::MmArc;
use rpc::v1::types::Bytes as BytesJson;
use std::fmt::Display;
use std::future::Future;
use uuid::Uuid;

/// How many resend attempts one run of a claim stage makes (R130 item 4); the taker goes on after them at a slower
/// pace.
pub(super) const MAX_CLAIM_ATTEMPTS: u32 = 3;

/// The waits of a claim stage; tests shorten the sleeps and script the clock.
#[derive(Clone, Copy, Debug)]
pub(super) struct ClaimWaitPacing {
    /// The wait between two reads, and after a failed send (R129, R130 item 4, R137 item 2).
    pub(super) read_retry_secs: f64,
    /// The wait after a look of R137 that was not answered (R137 item 1).
    pub(super) look_retry_secs: f64,
    /// The bound of one look at the counterparty's payment (R130 item 2, R137 item 1, R138 item 2).
    pub(super) look_bound_secs: f64,
    /// The interval of the broadcasts of the same bytes (R138 item 1).
    pub(super) rebroadcast_interval_secs: u64,
    /// On a coin that raises the fee of a pending claim (plan `legacy-claim-finality-and-fee-raise`, part 3): the
    /// first look and raise after the send of a claim, while the stage is before the half point.
    pub(super) raise_first_secs: u64,
    /// The interval of the next looks and raises while the stage is before the half point.
    pub(super) raise_every_secs: u64,
    /// The interval of the looks and raises at and after the half point.
    pub(super) raise_late_secs: u64,
    /// How long after the swap's last lock time the care of an own claim ends for good, in seconds (plan
    /// `claim-care-by-chain-time`, decision 9); a test shortens it.
    pub(super) care_limit_secs: u64,
    /// The clock of the deadline and of the broadcast pacing, in seconds since the epoch.
    pub(super) now_secs: fn() -> u64,
    /// One step of a pause of the taker's claim stages, which check between two steps whether the node is stopping;
    /// the argument is its length in seconds. A test moves its clock on instead of waiting.
    pub(super) pause_step: fn(f64) -> BoxFuture<'static, ()>,
    /// Where the stage's log lines go; a test collects them.
    pub(super) report: fn(Level, String),
}

pub(super) const CLAIM_WAIT_PACING: ClaimWaitPacing = ClaimWaitPacing {
    read_retry_secs: WAIT_CONFIRM_INTERVAL as f64,
    look_retry_secs: 30.,
    look_bound_secs: 120.,
    rebroadcast_interval_secs: 600,
    raise_first_secs: 600,
    raise_every_secs: 600,
    raise_late_secs: 180,
    care_limit_secs: REOPEN_LOOKBACK_SECS,
    now_secs: clock_secs,
    pause_step: |secs| Timer::sleep(secs).boxed(),
    report: log_own_claim_line,
};

/// What a look at the counterparty's payment found (R130 item 2, R137 item 1, R138 item 2).
pub(super) enum ClaimLook {
    /// A spend whose secret matches the swap's hash: it proves itself (R134 item 1).
    Spent(TransactionEnum),
    /// A refund of the payment.
    Refunded(TransactionEnum),
    /// A determined "nothing found".
    Nothing,
    /// The search failed, did not finish within its bound, or was not determined; the text is its error.
    Undetermined(String),
}

/// Classifies a bounded search of the counterparty's payment. A spend counts only when the secret read from it
/// matches `secret_hash`; any other spend is not acted on.
pub(super) async fn classify_claim_look<E: Display>(
    coin: &MmCoinEnum,
    secret_hash: &[u8],
    searched: Result<Result<Option<FoundSwapTxSpend>, String>, E>,
) -> ClaimLook {
    match searched {
        Ok(Ok(Some(FoundSwapTxSpend::Spent(tx)))) => match spend_secret(coin, secret_hash, &tx.tx_hex()).await {
            Ok(_) => ClaimLook::Spent(tx),
            Err(e) => ClaimLook::Undetermined(format!("the spend found does not carry the swap's secret: {e}")),
        },
        Ok(Ok(Some(FoundSwapTxSpend::Refunded(tx)))) => ClaimLook::Refunded(tx),
        // Only the sender's own read answers it (CRD ch.51, status note of 2026-12-19 after R118); a refund whose
        // transaction is not known is not acted on here.
        Ok(Ok(Some(FoundSwapTxSpend::RefundedWithoutTx))) => {
            ClaimLook::Undetermined("the payment is shown refunded without its transaction".to_owned())
        },
        Ok(Ok(None)) => ClaimLook::Nothing,
        Ok(Err(e)) => ClaimLook::Undetermined(e),
        Err(timeout) => ClaimLook::Undetermined(format!("the look did not finish: {timeout}")),
    }
}

/// The claim the claim step builds (R130 item 3): with `step`, at that gas step (R130 item 10); without, at the
/// normal limit, exactly as the claim step sends it.
#[allow(clippy::too_many_arguments)]
pub(super) fn send_legacy_claim(
    coin: &MmCoinEnum,
    claimant: LegacyClaimant,
    step: Option<ClaimGasStep>,
    payment_tx: &[u8],
    time_lock: u32,
    other_pub: &[u8],
    secret: &[u8],
    htlc_privkey: &[u8],
    swap_contract_address: &Option<BytesJson>,
) -> TransactionFut {
    match (step, claimant) {
        (None, LegacyClaimant::Maker) => coin.send_maker_spends_taker_payment(
            payment_tx,
            time_lock,
            other_pub,
            secret,
            htlc_privkey,
            swap_contract_address,
        ),
        (None, LegacyClaimant::Taker) => coin.send_taker_spends_maker_payment(
            payment_tx,
            time_lock,
            other_pub,
            secret,
            htlc_privkey,
            swap_contract_address,
        ),
        (Some(step), claimant) => coin.send_legacy_claim_at_gas_step(
            claimant,
            payment_tx,
            time_lock,
            other_pub,
            secret,
            htlc_privkey,
            swap_contract_address,
            step,
        ),
    }
}

/// The role of a legacy swap in its claim stage: the claim it sends and the payment it looks at.
#[async_trait]
pub(super) trait OwnClaim: Sync {
    fn claim_ctx(&self) -> &MmArc;
    fn claim_uuid(&self) -> &Uuid;
    /// The role the claim belongs to, as the lines name it: "maker" or "taker".
    fn claim_role(&self) -> &'static str;
    /// The coin of the counterparty's payment, which the claim spends.
    fn claim_coin(&self) -> &MmCoinEnum;
    /// Searches the counterparty's payment for a spend or a refund, within `bound_secs`.
    async fn look_at_claimed_payment(&self, bound_secs: f64) -> ClaimLook;
    /// Whether the claimed coin's refund gate answers "can refund now" about the counterparty's payment, with that
    /// payment's lock time (plan `claim-care-by-chain-time`, Part A, urgency). A gate that cannot be read, or does not
    /// answer within `bound_secs`, counts as "not yet".
    async fn claimed_payment_can_be_refunded(&self, bound_secs: f64) -> bool;
    /// Whether `refund`, the counterparty's refund of the claimed payment that a look found, has the swap's required
    /// confirmations of the claimed coin (at least one), read at `now` in seconds since the epoch. A read that gives no
    /// answer counts as "no".
    async fn claimed_refund_is_final(&self, refund: &TransactionEnum, now: u64) -> bool;
    /// Builds and sends the claim (see [`send_legacy_claim`]).
    fn send_claim(&self, step: Option<ClaimGasStep>) -> TransactionFut;
    /// The amount the claim takes, in units of the claim coin (plan `legacy-claim-finality-and-fee-raise`, part 3).
    fn claimed_amount(&self) -> BigDecimal;
    /// The counterparty's refund time: the lock time of the payment the claim spends.
    fn claimed_payment_lock(&self) -> u64;
    /// When the saved swap recorded the current claim, in milliseconds since the epoch; `None` without a saved swap of
    /// this role.
    async fn claim_recorded_at(&self) -> Result<Option<u64>, String>;
    /// Asks the coin to replace the pending claim, whose variants of this run are `variants` (oldest first), with the
    /// same claim at a higher fee ([`coins::SwapOps::replace_pending_legacy_claim`]); `first_variant` is the first
    /// variant of the claim, `fee_floor` is the replacement the nodes last refused for its fee, and `named_min_rate` the
    /// minimum they last named, in base units per kilobyte.
    async fn replace_claim(
        &self,
        variants: &[Vec<u8>],
        first_variant: &[u8],
        fee_floor: Option<&[u8]>,
        named_min_rate: Option<u64>,
    ) -> ClaimReplacement;
    /// Adds the entry of R118 of a claim that could not be sent and whose error kept the transaction `kept_tx`.
    async fn record_failed_claim(&self, kept_tx: Option<TransactionEnum>, text: &str) {
        record_run_send_failure(
            self.claim_ctx(),
            self.claim_uuid(),
            RecoveredSwapAction::SpentOtherPayment,
            self.claim_coin().ticker(),
            kept_tx,
            text,
        )
        .await
    }
}

/// One wait of a claim stage.
pub(super) struct ClaimWait {
    /// The current claim when the stage is entered: the latest claim of the record (R128, R133).
    pub(super) claim: TransactionIdentifier,
    /// The confirmations one read asks for (R128 item 1, R133).
    pub(super) confirmations: u64,
    /// The end of the care by the wall clock: 30 days after the swap's last lock time (plan `claim-care-by-chain-time`,
    /// decision 9).
    pub(super) deadline: u64,
    /// The moment the stage was entered in this run.
    pub(super) entered_at: u64,
}

/// How a wait of a claim stage ended.
pub(super) enum ClaimWaitEnd {
    Confirmed,
    /// The 30 days after the swap's last lock time passed and the current claim is not confirmed; `last_error` is the
    /// error of the last read.
    AtDeadline {
        claim: TransactionIdentifier,
        last_error: String,
    },
    /// The current claim is mined and failed and no attempt is left in this run (R131 item 2, R133 item 2).
    AttemptsUsedUp {
        claim: TransactionIdentifier,
        attempts: u32,
    },
    /// A look found the counterparty's refund of the payment, and it has the required confirmations (the care is lost).
    Refunded {
        claim: TransactionIdentifier,
        /// How the refund is named in a text: its transaction hash, or for a refund by the chain the closing height and
        /// the HTLC id (CRD ch.18, status note of 2026-12-29 after D18.11.3, item 4).
        refund: String,
    },
}

pub(super) fn identifier(tx: &TransactionEnum) -> TransactionIdentifier { TransactionIdentifier::of_transaction(tx) }

/// The DEBUG line of a read that ended without the confirmation of `claim`.
pub(super) fn read_ended_line(uuid: &Uuid, ticker: &str, claim: &TransactionIdentifier, error: &str) -> String {
    format!(
        "Swap {}: the read of the confirmation of the {} claim {:02x} ended without it: {}",
        id_for_log(uuid),
        ticker,
        claim.tx_hash,
        error
    )
}

/// The INFO line of a look that found a spend with the swap's secret by another transaction than the current claim.
pub(super) fn claim_adopted_line(uuid: &Uuid, ticker: &str, claim: &TransactionIdentifier) -> String {
    format!(
        "Swap {}: the {} payment is spent by {}, which carries the swap's secret; that claim is read from now on",
        id_for_log(uuid),
        ticker,
        match claim.is_record_claim_placeholder() {
            true => super::evidence_wait::CLAIM_FROM_RECORD_TEXT.to_owned(),
            false => format!("{:02x}", claim.tx_hash),
        }
    )
}

/// The INFO line of a broadcast of the same bytes (R138).
pub(super) fn rebroadcast_line(uuid: &Uuid, ticker: &str, claim: &TransactionIdentifier) -> String {
    format!(
        "Swap {}: the {} claim {:02x} is not confirmed yet; its bytes are broadcast again",
        id_for_log(uuid),
        ticker,
        claim.tx_hash
    )
}

/// Sends the claim of `party` again after `claim` was mined and failed, as the resend number `attempt` of the run
/// (R130 items 3, 6 and 10): at the gas step of that number, with its lines, and with the entry of R118 when the send
/// fails and its error kept the transaction.
pub(super) async fn send_failed_claim_again<C: OwnClaim + ?Sized>(
    party: &C,
    claim: &TransactionIdentifier,
    attempt: u32,
    report: fn(Level, String),
) -> Result<TransactionEnum, TransactionErr> {
    let coin = party.claim_coin();
    let ticker = coin.ticker();
    let uuid = id_for_log(party.claim_uuid());
    let step = ClaimGasStep::for_resend(attempt);
    let gas = coin
        .legacy_claim_gas_limit(step)
        .map(|limit| format!(", gas limit {limit}"))
        .unwrap_or_default();
    // Only a taker makes more resends than the quick ones; their number has no limit.
    let attempt = match attempt <= MAX_CLAIM_ATTEMPTS {
        true => format!("attempt {attempt} of {MAX_CLAIM_ATTEMPTS}"),
        false => format!("attempt {attempt}"),
    };
    match party.send_claim(Some(step)).compat().await {
        Ok(tx) => {
            report(
                Level::Warn,
                format!(
                    "Swap {}: the {} claim {:02x} was mined and failed; sent it again as {:02x}, {}{}",
                    uuid,
                    ticker,
                    claim.tx_hash,
                    tx.tx_hash(),
                    attempt,
                    gas
                ),
            );
            Ok(tx)
        },
        Err(err) => {
            report(
                Level::Warn,
                format!(
                    "Swap {}: the {} claim {:02x} was mined and failed; sending it again failed, {}{}",
                    uuid, ticker, claim.tx_hash, attempt, gas
                ),
            );
            let text = ERRL!("{}", err.get_plain_text_format());
            report(
                Level::Debug,
                format!("Swap {}: the resend of the {} claim failed: {}", uuid, ticker, text),
            );
            // R130 item 6: a failed send that kept its transaction gets the entry of R118.
            party.record_failed_claim(err.get_tx(), &text).await;
            Err(err)
        },
    }
}

/// The INFO line of the race between the claim and the counterparty's refund: the claimed coin's refund gate answers
/// "can refund now" while the claim is not confirmed (plan `claim-care-by-chain-time`, Part A, urgency). `claim` is
/// `None` while no claim was sent yet.
pub(super) fn race_open_line(uuid: &Uuid, ticker: &str, claim: Option<&TransactionIdentifier>) -> String {
    let claim = match claim {
        Some(claim) => format!("the claim {:02x} is not confirmed yet", claim.tx_hash),
        None => "the claim is not confirmed yet".to_owned(),
    };
    format!(
        "Swap {}: the counterparty can now refund its {} payment, and {}",
        id_for_log(uuid),
        ticker,
        claim
    )
}

/// The text of the failed event that ends the care of a claim 30 days after the swap's last lock time (plan
/// `claim-care-by-chain-time`, decision 9): the fixed opening phrase, the coin, the claim, and that
/// `recover_funds_of_swap` applies. It names no node.
pub(super) fn claim_care_limit_text(ticker: &str, claim: &TransactionIdentifier) -> String {
    format!(
        "{}the {} claim {:02x} is not confirmed 30 days after the last lock time of the swap; nothing more is sent; \
         recover_funds_of_swap applies",
        super::swap_v2_common::OWN_CLAIM_NOT_CONFIRMED_PHRASE,
        ticker,
        claim.tx_hash
    )
}

/// The text of the failed event that ends the tries to send a claim 30 days after the swap's last lock time (plan
/// `claim-care-by-chain-time`, Part C). It names no node.
pub(super) fn claim_send_limit_text(ticker: &str) -> String {
    format!(
        "The claim of the {ticker} payment was not sent in the 30 days after the last lock time of the swap; nothing \
         more is sent; recover_funds_of_swap applies"
    )
}

/// The DEBUG line of a look that found the counterparty's refund of the payment without its required confirmations.
pub(super) fn refund_not_final_line(uuid: &Uuid, ticker: &str, refund: &str) -> String {
    format!(
        "Swap {}: the counterparty's refund {} of the {} payment is not confirmed yet; nothing is sent, and the care of \
         the claim goes on",
        id_for_log(uuid),
        refund,
        ticker
    )
}

/// Cares for the current claim until it is confirmed (done), the counterparty's refund of the claimed payment is
/// confirmed (lost), the resends of this run are used up, or the 30 days of `wait.deadline` have passed (R128 to R134,
/// R138; plan `claim-care-by-chain-time`, Part A).
///
/// Each round reads the claim for at most one rebroadcast interval, asks the claimed coin's refund gate once (the
/// urgency: it opens the race and ends nothing), and looks at the claimed payment when a resend, a raise or a broadcast
/// is due, or when no look was made for an interval. A refund that a look finds ends the care only when it has the
/// required confirmations; a read or a look that gives no answer ends nothing.
pub(super) async fn wait_for_own_claim<C: OwnClaim + ?Sized>(
    party: &C,
    wait: ClaimWait,
    pacing: ClaimWaitPacing,
) -> ClaimWaitEnd {
    let coin = party.claim_coin();
    let ticker = coin.ticker();
    let uuid = party.claim_uuid();
    // R138: the same bytes are broadcast again only on a coin whose claim is a UTXO-based transaction.
    let rebroadcasts = coin.claim_is_utxo_transaction();
    let interval = pacing.rebroadcast_interval_secs;
    let report = pacing.report;
    let mut claim = wait.claim;
    // Plan `legacy-claim-finality-and-fee-raise`, part 3: on a coin that raises the fee of a pending claim, the stage
    // starts from the newest variant of the recovery record, and looks and raises on its schedule until the care ends.
    let mut raise: Option<ClaimRaise> = None;
    if coin.raises_pending_claim_fee() {
        let (current, started) = Box::pin(start_raise(party, &claim, wait.entered_at, &pacing)).await;
        claim = current;
        raise = Some(started);
    }
    let mut attempts = 0u32;
    // R138 item 1: 600 s after the stage entry or the send of the current claim, whichever is later; the claim
    // the stage starts with was sent before the stage was entered.
    let mut next_broadcast = wait.entered_at + interval;
    // R138 item 1: a read that answered "mined and failed" stops the broadcasts of that claim.
    let mut broadcast_stopped = false;
    // The care looks at the claimed payment at least once an interval, on every coin: that is how it sees the
    // counterparty's refund (plan `claim-care-by-chain-time`, Part A).
    let mut next_look = wait.entered_at + interval;
    // Whether the race between the claim and the counterparty's refund is open; it stays open until the care ends.
    let mut race_open = false;
    // CRD ch.51 §51.6M, status note of 2026-12-30, item 3: the line of a refusal for the signatures of a broadcast of
    // R138 is written once in this run.
    let mut signature_refusal_said = false;
    loop {
        let now = (pacing.now_secs)();
        // A read may wait at most until the end of the care and the next look; on a coin of R138 at most until the next
        // broadcast, and on a coin that raises the fee of a pending claim at most until the next look and raise: the
        // earliest of them.
        let mut read_until = wait.deadline.min(next_look.max(now));
        if rebroadcasts && !broadcast_stopped {
            read_until = read_until.min(next_broadcast.max(now));
        }
        if let Some(until) = raise.as_ref().and_then(|raise| raise.read_until_on(now, rebroadcasts)) {
            read_until = read_until.min(until);
        }
        let read = coin
            .wait_for_confirmations(
                &claim.tx_hex,
                wait.confirmations,
                false,
                read_until,
                WAIT_CONFIRM_INTERVAL,
            )
            .compat()
            .await;
        let error = match read {
            Ok(()) => return ClaimWaitEnd::Confirmed,
            Err(e) => e,
        };
        report(Level::Debug, read_ended_line(uuid, ticker, &claim, &error));
        if (pacing.now_secs)() >= wait.deadline {
            return ClaimWaitEnd::AtDeadline {
                claim,
                last_error: error,
            };
        }
        // The urgency: the gate ends nothing, and a gate that cannot be read counts as "not yet".
        if !race_open && party.claimed_payment_can_be_refunded(pacing.look_bound_secs).await {
            race_open = true;
            report(Level::Info, race_open_line(uuid, ticker, Some(&claim)));
        }

        if is_mined_and_failed(&error) {
            broadcast_stopped = true;
            // R131 item 2, R133 item 2: the claim is mined and failed and no attempt is left in this run.
            if attempts >= MAX_CLAIM_ATTEMPTS {
                return ClaimWaitEnd::AttemptsUsedUp { claim, attempts };
            }
            // R130 item 2: a look at the counterparty's payment before each resend.
            let look = party.look_at_claimed_payment(pacing.look_bound_secs).await;
            next_look = (pacing.now_secs)() + interval;
            match look {
                // The claim read from the HTLC record was never sent; the state of the HTLC says it is final.
                ClaimLook::Spent(tx) if tx.is_claim_from_record() => return ClaimWaitEnd::Confirmed,
                ClaimLook::Spent(tx) => {
                    claim = identifier(&tx);
                    broadcast_stopped = false;
                    next_broadcast = (pacing.now_secs)() + interval;
                    report(Level::Info, claim_adopted_line(uuid, ticker, &claim));
                },
                ClaimLook::Refunded(tx) => {
                    if party.claimed_refund_is_final(&tx, (pacing.now_secs)()).await {
                        return ClaimWaitEnd::Refunded {
                            claim,
                            refund: refund_in_text(&tx),
                        };
                    }
                    report(Level::Debug, refund_not_final_line(uuid, ticker, &refund_in_text(&tx)));
                },
                ClaimLook::Undetermined(reason) => report(
                    Level::Debug,
                    format!(
                        "Swap {}: the look at the {} payment before a resend gave no answer, nothing is sent: {}",
                        uuid, ticker, reason
                    ),
                ),
                ClaimLook::Nothing => {
                    if (pacing.now_secs)() >= wait.deadline {
                        return ClaimWaitEnd::AtDeadline {
                            claim,
                            last_error: error,
                        };
                    }
                    attempts += 1;
                    if let Ok(again) = send_failed_claim_again(party, &claim, attempts, report).await {
                        claim = identifier(&again);
                        broadcast_stopped = false;
                        next_broadcast = (pacing.now_secs)() + interval;
                        if let Some(raise) = raise.as_mut() {
                            // Plan part 3: the resend is a variant; a restart starts from it.
                            record_claim_variant(party.claim_ctx(), party.claim_uuid(), ticker, &again).await;
                            raise.restart_with(&claim, (pacing.now_secs)(), &pacing);
                        }
                    }
                },
            }
        } else if let Some(raise) = raise
            .as_mut()
            .filter(|raise| raise.is_due_on((pacing.now_secs)(), rebroadcasts))
        {
            // Plan part 3: a look before each raise. Plan part 4: on a UTXO coin a due raise runs before a broadcast of
            // R138 due at the same time, and a replacement that was sent moves that broadcast an interval on.
            raise.attempted((pacing.now_secs)(), &pacing);
            let look = party.look_at_claimed_payment(pacing.look_bound_secs).await;
            next_look = (pacing.now_secs)() + interval;
            let raise_now = match look {
                // The claim read from the HTLC record was never sent; the state of the HTLC says it is final.
                ClaimLook::Spent(tx) if tx.is_claim_from_record() => return ClaimWaitEnd::Confirmed,
                ClaimLook::Spent(tx) => {
                    if tx.tx_hash() != claim.tx_hash {
                        claim = identifier(&tx);
                        report(Level::Info, claim_adopted_line(uuid, ticker, &claim));
                    }
                    // Plan part 4: on a UTXO coin the look also sees a claim that waits in a memory pool; it is held
                    // as a variant, and the coin answers whether a variant is mined.
                    if rebroadcasts {
                        raise.hold(&claim);
                    }
                    rebroadcasts
                },
                ClaimLook::Refunded(tx) => {
                    if party.claimed_refund_is_final(&tx, (pacing.now_secs)()).await {
                        return ClaimWaitEnd::Refunded {
                            claim,
                            refund: refund_in_text(&tx),
                        };
                    }
                    report(Level::Debug, refund_not_final_line(uuid, ticker, &refund_in_text(&tx)));
                    false
                },
                // The reason may name nodes: this line leaves it out.
                ClaimLook::Undetermined(_) => {
                    report(
                        Level::Debug,
                        format!(
                            "Swap {}: the look at the {} payment before a raise of the claim's fee gave no answer, \
                             nothing is sent",
                            id_for_log(uuid),
                            ticker
                        ),
                    );
                    false
                },
                ClaimLook::Nothing => true,
            };
            if raise_now {
                let before = claim.tx_hash.clone();
                match Box::pin(raise_pending_claim(party, raise, &claim, &pacing, RaiseAsk::Due)).await {
                    // The broadcast of R138 below keeps its time, so it follows a raise that broadcast nothing.
                    RaiseEnd::Unchanged | RaiseEnd::NothingBroadcast => (),
                    RaiseEnd::Claim(current) => claim = current,
                    RaiseEnd::FreshClaimDue => {
                        if let Some(fresh) = Box::pin(send_fresh_claim(party, raise, &claim, &pacing)).await {
                            claim = fresh;
                        }
                    },
                }
                // R138 item 1: the next broadcast comes an interval after the send of the current claim.
                if claim.tx_hash != before {
                    next_broadcast = (pacing.now_secs)() + interval;
                }
            }
        } else if rebroadcasts && !broadcast_stopped && (pacing.now_secs)() >= next_broadcast {
            next_broadcast = (pacing.now_secs)() + interval;
            // Plan part 4: on a coin that raises the fee of a pending claim the newest variant is broadcast.
            let newest = raise.as_ref().and_then(ClaimRaise::newest).cloned();
            // R138 item 2: a look before each broadcast.
            let look = party.look_at_claimed_payment(pacing.look_bound_secs).await;
            next_look = (pacing.now_secs)() + interval;
            match look {
                // The claim read from the HTLC record was never sent; the state of the HTLC says it is final.
                ClaimLook::Spent(tx) if tx.is_claim_from_record() => return ClaimWaitEnd::Confirmed,
                ClaimLook::Spent(tx) if tx.tx_hash() == claim.tx_hash => (),
                ClaimLook::Spent(tx) => {
                    claim = identifier(&tx);
                    if let Some(raise) = raise.as_mut() {
                        raise.hold(&claim);
                    }
                    report(Level::Info, claim_adopted_line(uuid, ticker, &claim));
                },
                ClaimLook::Refunded(tx) => {
                    if party.claimed_refund_is_final(&tx, (pacing.now_secs)()).await {
                        return ClaimWaitEnd::Refunded {
                            claim,
                            refund: refund_in_text(&tx),
                        };
                    }
                    report(Level::Debug, refund_not_final_line(uuid, ticker, &refund_in_text(&tx)));
                },
                ClaimLook::Undetermined(reason) => report(
                    Level::Debug,
                    format!(
                    "Swap {}: the look at the {} payment before a broadcast gave no answer, nothing is broadcast: {}",
                    uuid, ticker, reason
                ),
                ),
                ClaimLook::Nothing => {
                    let sent = newest.as_ref().unwrap_or(&claim);
                    report(Level::Info, rebroadcast_line(uuid, ticker, sent));
                    // R138 item 3: the outcome changes nothing and is logged at debug level only.
                    match coin.send_raw_tx_bytes(&sent.tx_hex).compat().await {
                        Ok(_) => report(
                            Level::Debug,
                            format!("Swap {}: the {} servers took the claim's bytes", uuid, ticker),
                        ),
                        Err(e) => {
                            report(
                                Level::Debug,
                                format!(
                                    "Swap {}: the {} servers did not take the claim's bytes: {}",
                                    uuid, ticker, e
                                ),
                            );
                            // Status note of 2026-12-30, item 1: a refusal for the signatures gets its line as well.
                            say_refused_signature_once(
                                &mut signature_refusal_said,
                                uuid,
                                party.claim_role(),
                                ticker,
                                CLAIM_BROADCAST_STEP,
                                &e,
                            );
                            // Plan part 4: a minimum that the servers name is a floor of the next replacement.
                            if let Some(raise) = raise.as_mut() {
                                raise.note_refused_broadcast(&e, &sent.tx_hex);
                            }
                        },
                    }
                },
            }
        } else if (pacing.now_secs)() >= next_look {
            // A coin that has no resend, raise or broadcast due is looked at all the same: the counterparty's refund
            // of the payment is a chain fact that ends the care (plan `claim-care-by-chain-time`, Part A).
            let look = party.look_at_claimed_payment(pacing.look_bound_secs).await;
            next_look = (pacing.now_secs)() + interval;
            match look {
                // The claim read from the HTLC record was never sent; the state of the HTLC says it is final.
                ClaimLook::Spent(tx) if tx.is_claim_from_record() => return ClaimWaitEnd::Confirmed,
                ClaimLook::Spent(tx) if tx.tx_hash() == claim.tx_hash => (),
                ClaimLook::Spent(tx) => {
                    claim = identifier(&tx);
                    if let Some(raise) = raise.as_mut() {
                        raise.hold(&claim);
                    }
                    broadcast_stopped = false;
                    next_broadcast = (pacing.now_secs)() + interval;
                    report(Level::Info, claim_adopted_line(uuid, ticker, &claim));
                },
                ClaimLook::Refunded(tx) => {
                    if party.claimed_refund_is_final(&tx, (pacing.now_secs)()).await {
                        return ClaimWaitEnd::Refunded {
                            claim,
                            refund: refund_in_text(&tx),
                        };
                    }
                    report(Level::Debug, refund_not_final_line(uuid, ticker, &refund_in_text(&tx)));
                },
                // The reason may name nodes: this line leaves it out.
                ClaimLook::Undetermined(_) => report(
                    Level::Debug,
                    format!(
                        "Swap {}: the look at the {} payment gave no answer, the care goes on",
                        id_for_log(uuid),
                        ticker
                    ),
                ),
                ClaimLook::Nothing => (),
            }
        }
        Timer::sleep(pacing.read_retry_secs).await;
    }
}

/// The opening of the text of `TakerPaymentSpendConfirmFailed` when the taker's refund of the taker payment ended the
/// maker's care of its claim (the claim is lost); [`maker_claim_ended_at_once_text`] writes it.
const MAKER_CLAIM_LOST_OPENING: &str = "The taker refunded the taker payment on ";

/// The fixed part of the text of `TakerPaymentSpendConfirmFailed` when the resends of the run are used up (R133 item 2);
/// [`maker_claim_ended_at_once_text`] writes it after the coin and the claim.
const MAKER_CLAIM_ATTEMPTS_USED_UP_PART: &str = " of the taker payment was mined and failed after the ";

/// The text of `TakerPaymentSpendConfirmFailed` for the two endings at once of R133 item 2; `None` for the other
/// endings.
pub(super) fn maker_claim_ended_at_once_text(ticker: &str, end: &ClaimWaitEnd) -> Option<String> {
    match end {
        ClaimWaitEnd::AttemptsUsedUp { claim, attempts } => Some(format!(
            "The {ticker} spend {:02x}{MAKER_CLAIM_ATTEMPTS_USED_UP_PART}{attempts} resends of this run",
            claim.tx_hash
        )),
        ClaimWaitEnd::Refunded { claim, refund } => Some(format!(
            "{MAKER_CLAIM_LOST_OPENING}{ticker} in {refund} before the spend {:02x} was confirmed",
            claim.tx_hash
        )),
        ClaimWaitEnd::Confirmed | ClaimWaitEnd::AtDeadline { .. } => None,
    }
}

/// Whether `text`, the text of a maker's `TakerPaymentSpendConfirmFailed`, is one of the two endings at once of R133
/// item 2 ([`maker_claim_ended_at_once_text`]), after which the refund chain follows also past the 30-day limit (plan
/// `claim-care-by-chain-time`, decision 9). Every other text, the 30-day end and the cut-off texts of earlier versions
/// included, is not.
pub(super) fn maker_claim_ended_at_once(text: &str) -> bool {
    text.contains(MAKER_CLAIM_LOST_OPENING) || text.contains(MAKER_CLAIM_ATTEMPTS_USED_UP_PART)
}

/// What the recovery of a finished swap whose record holds its own confirmed claim does after its look at the claimed
/// payment ([`recheck_confirmed_claim`]); every other answer of the look is a refusal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ClaimRecheck {
    /// Nothing spent the claimed payment, as an agreed answer: the claim is sent again.
    SendAgain,
    /// The counterparty's refund of the claimed payment is final: the node's own payment may be refunded.
    RefundOwnPayment,
}

/// The words of the refusals of [`recheck_confirmed_claim`] for one role.
pub(super) struct RecheckTexts {
    /// The refusal of a claim found at the swap's count: the text the recovery gave such a record before it looked.
    pub(super) confirmed: &'static str,
    /// The payment the claim spends.
    pub(super) payment: &'static str,
    /// The party that can refund that payment.
    pub(super) counterparty: &'static str,
}

/// The look of the recovery of a finished swap whose record holds its own confirmed claim: the spend search of the
/// claimed payment, bounded as the looks of the claim stage are, and agreed as they are (R134). A spend counts only
/// when it carries the swap's secret, and then only when `claim_is_final` reads it at the swap's count; a refund counts
/// only when `refund_is_final` reads it final. Both reads give the reason when they do not. Every answer other than
/// the two of [`ClaimRecheck`] is the refusal of the call; nothing is built before it.
pub(super) async fn recheck_confirmed_claim<C, ClaimRead, ClaimFut, RefundRead, RefundFut>(
    party: &C,
    texts: RecheckTexts,
    claim_is_final: ClaimRead,
    refund_is_final: RefundRead,
) -> Result<ClaimRecheck, String>
where
    C: OwnClaim + ?Sized,
    ClaimRead: FnOnce(TransactionEnum) -> ClaimFut,
    ClaimFut: Future<Output = Result<(), String>>,
    RefundRead: FnOnce(TransactionEnum) -> RefundFut,
    RefundFut: Future<Output = Result<(), String>>,
{
    let ticker = party.claim_coin().ticker();
    match party.look_at_claimed_payment(CLAIM_WAIT_PACING.look_bound_secs).await {
        ClaimLook::Spent(claim) => {
            let hash = claim.tx_hash();
            match claim_is_final(claim).await {
                Ok(()) => ERR!("{}", texts.confirmed),
                Err(reason) => ERR!(
                    "The {} claim {:02x} of the {} is found and not confirmed yet ({}); nothing was built",
                    ticker,
                    hash,
                    texts.payment,
                    reason
                ),
            }
        },
        ClaimLook::Refunded(refund) => {
            let hash = refund_in_text(&refund);
            match refund_is_final(refund).await {
                Ok(()) => Ok(ClaimRecheck::RefundOwnPayment),
                Err(reason) => ERR!(
                    "The {}'s refund {} of the {} on {} is found and not confirmed yet ({}); nothing was built",
                    texts.counterparty,
                    hash,
                    texts.payment,
                    ticker,
                    reason
                ),
            }
        },
        ClaimLook::Nothing => Ok(ClaimRecheck::SendAgain),
        ClaimLook::Undetermined(reason) => ERR!(
            "The state of the {} on {} could not be determined ({}); nothing was built",
            texts.payment,
            ticker,
            reason
        ),
    }
}

/// The secret of a claim that the recovery sends again: the swap's own `own` when it is the secret of `secret_hash`,
/// otherwise the one that the recorded claim `recorded` carries. A record rebuilt from the counterparty's record holds
/// no secret of its own. Without either the claim is not built.
pub(super) async fn secret_of_claim_again(
    coin: &MmCoinEnum,
    secret_hash: &[u8],
    own: &[u8],
    recorded: &[u8],
) -> Result<Vec<u8>, String> {
    if let Ok(secret) = crypto::secret_hash_algo::ensure_secret_matches_hash(own.to_vec(), secret_hash) {
        return Ok(secret);
    }
    spend_secret(coin, secret_hash, recorded).await.map_err(|e| {
        ERRL!(
            "The swap's secret is not known: the record holds none, and the recorded claim does not give it ({}); \
             nothing was built",
            e
        )
    })
}

/// The answer of the read of the node's own payment, `payment` on `ticker`, that the recovery makes before it sends
/// the claim again after its look found the claimed payment unspent ([`ClaimRecheck::SendAgain`]; follow-up to plan
/// `legacy-claim-finality-and-fee-raise`, part 2). `read` is the spend search of the own payment within its bound.
/// The claim goes on when the own payment is unspent or spent by the counterparty. A refund of the own payment, with
/// its transaction or without, stops it: a node that has its own payment back does not also take the counterparty's.
/// A read without an answer stops it as well. Nothing is built before this answer.
pub(super) fn own_payment_allows_claim<E: Display>(
    ticker: &str,
    payment: &str,
    read: Result<Result<Option<FoundSwapTxSpend>, String>, E>,
) -> Result<(), String> {
    match read {
        Ok(Ok(None | Some(FoundSwapTxSpend::Spent(_)))) => Ok(()),
        Ok(Ok(Some(FoundSwapTxSpend::Refunded(refund)))) => ERR!(
            "The {} on {} is refunded in {}, so no claim is sent; nothing was built",
            payment,
            ticker,
            refund_in_text(&refund)
        ),
        Ok(Ok(Some(FoundSwapTxSpend::RefundedWithoutTx))) => ERR!(
            "The {} on {} is refunded (the swap contract shows it; no node returned the refund's transaction), so no \
             claim is sent; nothing was built",
            payment,
            ticker
        ),
        Ok(Err(e)) => ERR!(
            "The state of the {} on {} could not be determined ({}), so no claim is sent; nothing was built, call \
             again later or on another server",
            payment,
            ticker,
            e
        ),
        Err(timeout) => ERR!(
            "The state of the {} on {} could not be determined (the read did not finish: {}), so no claim is sent; \
             nothing was built, call again later or on another server",
            payment,
            ticker,
            timeout
        ),
    }
}

/// How the broadcast of the recorded claim's bytes by the recovery ended ([`broadcast_recorded_claim`]).
pub(super) enum RecordedClaimSent {
    /// A node took the bytes, or answered that it holds them already.
    Taken(Box<TransactionEnum>),
    /// A node refused the bytes with an error that says their input is spent, missing or in conflict on that node. The
    /// node gives the same errors when it does not know the payment, so the cause is not known. The text is the error
    /// of the broadcast.
    InputSpent(String),
    /// The bytes could not be read, or the broadcast failed for any other reason, such as the claim's fee or its bytes:
    /// a new claim is built. The text says why.
    BuildAnew(String),
}

/// Broadcasts the bytes of the recorded claim `claim` on `coin`, a coin whose claim is a UTXO-based transaction, for
/// the recovery of a finished swap whose look found the claimed payment unspent. The bytes are handed over to the
/// recovery record before the broadcast and the outcome after it, as a covered send path does (R114, R115). A refusal
/// for the signatures writes the line of the step "claim broadcast" for `role` in the swap `swap_uuid` at each call
/// (CRD ch.51 §51.6M, status note of 2026-12-30, items 1 and 3); the answer stays as it is.
pub(super) async fn broadcast_recorded_claim(
    coin: &MmCoinEnum,
    claim: &TransactionIdentifier,
    swap_uuid: &Uuid,
    role: &str,
) -> RecordedClaimSent {
    let tx = match coin.tx_enum_from_bytes(&claim.tx_hex) {
        Ok(tx) => tx,
        Err(e) => return RecordedClaimSent::BuildAnew(format!("the recorded claim cannot be read: {e}")),
    };
    hand_over_built(|| tx.clone()).await;
    let error = match coin.send_raw_tx_bytes(&claim.tx_hex).compat().await {
        Ok(_) => None,
        Err(text) if answer_means_already_known(&text) => None,
        Err(text) => {
            say_refused_signature(swap_uuid, role, coin.ticker(), CLAIM_BROADCAST_STEP, &text);
            Some(without_signed_bytes(text, &claim.tx_hex, "<recorded claim>"))
        },
    };
    match error {
        None => {
            hand_over_outcome(|| BroadcastOutcome::Accepted);
            RecordedClaimSent::Taken(Box::new(tx))
        },
        Some(text) if refused_as_input_spent(&text) => {
            hand_over_outcome(|| BroadcastOutcome::Refused(text.clone()));
            RecordedClaimSent::InputSpent(text)
        },
        // A refusal for the fee is told as one; any other failure leaves the outcome of the broadcast unknown.
        Some(text) => {
            hand_over_outcome(|| match parse_refusal(&text) {
                Some(_) => BroadcastOutcome::Refused(text.clone()),
                None => BroadcastOutcome::Unknown(text.clone()),
            });
            RecordedClaimSent::BuildAnew(text)
        },
    }
}

/// A scripted chain for the tests of the claim stages of both roles (CRD ch.51 §51.12 T52 to T62): the stub coin's
/// confirmation read, spend search, claim sends and raw broadcast answer from a script, and the clock is a test
/// clock that each read moves on.
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(super) mod scripted {
    use super::*;
    use coins::swap_evidence::{mined_and_failed, undetermined};
    use coins::utxo::UtxoTx;
    use coins::{CanRefundHtlc, MarketCoinOps, SwapOps, TestCoin, TransactionErr};
    use mocktopus::mocking::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    /// The secret of the scripted swaps; a spend found by a look carries it.
    pub(crate) const SECRET: [u8; 32] = [7; 32];

    /// What one look at the counterparty's payment finds.
    pub(crate) enum Look {
        Spent(TransactionEnum),
        Refunded(TransactionEnum),
        Nothing,
        Unanswered,
    }

    /// The answer of a read from the clock after it and the bytes it was asked about.
    pub(crate) type ThenRead = Box<dyn FnMut(u64, &[u8]) -> Result<(), String>>;
    /// The answer of a claim send from the clock and the number of the send.
    pub(crate) type ThenSend = Box<dyn FnMut(u64, u32) -> Result<TransactionEnum, TransactionErr>>;

    #[derive(Default)]
    pub(crate) struct Chain {
        /// The answers of the reads, in order; a plain "not confirmed yet" when the script is used up.
        pub(crate) reads: VecDeque<Result<(), String>>,
        /// How far each read moves the clock, in order; `read_secs` when used up.
        pub(crate) read_advances: VecDeque<u64>,
        pub(crate) read_secs: u64,
        /// Whether a read without a scripted advance moves the clock to its limit, as a read of a claim that does not
        /// confirm does.
        pub(crate) reads_last: bool,
        /// The answer of a read when `reads` is used up, from the clock after the read and the bytes it was asked
        /// about.
        pub(crate) then_read: Option<ThenRead>,
        /// How far each look moves the clock.
        pub(crate) look_secs: u64,
        /// The answers of the looks, in order; "nothing found" when used up.
        pub(crate) looks: VecDeque<Look>,
        /// What a look finds when `looks` is used up, from the clock after the look.
        pub(crate) then_look: Option<Box<dyn FnMut(u64) -> Look>>,
        /// The answers of the claim sends, in order; a new transaction when used up.
        pub(crate) sends: VecDeque<Result<TransactionEnum, TransactionErr>>,
        /// The answer of a claim send when `sends` is used up, from the clock and the number of the send.
        pub(crate) then_send: Option<ThenSend>,
        /// The text of the servers' refusal of a raw broadcast; a fixed text without it.
        pub(crate) broadcast_refusal: Option<String>,
        /// Whether the servers refuse a raw broadcast.
        pub(crate) broadcast_refused: bool,
        /// What happened, in order: "read", "look", "send <step>", "broadcast".
        pub(crate) ops: Vec<String>,
        /// The clock at the start of each of `ops`.
        pub(crate) op_times: Vec<u64>,
        /// The arguments of each read: the bytes, the confirmations, the notarization, the limit and the interval.
        pub(crate) read_args: Vec<(Vec<u8>, u64, bool, u64, u64)>,
        /// The gas step of each claim send; `None` for a send at the normal limit.
        pub(crate) sent_steps: Vec<Option<ClaimGasStep>>,
        /// The bytes of each raw broadcast.
        pub(crate) broadcasts: Vec<Vec<u8>>,
        /// The log lines of the stage.
        pub(crate) lines: Vec<(Level, String)>,
        /// Whether the coin raises the fee of a pending claim (plan `legacy-claim-finality-and-fee-raise`, part 3).
        pub(crate) raises_fee: bool,
        /// The answers of the asks to replace the pending claim, in order; a replacement that was sent when used up.
        pub(crate) raises: VecDeque<ClaimReplacement>,
        /// The answer of an ask to replace when `raises` is used up, from the clock and the variants it was given.
        pub(crate) then_raise: Option<ThenRaise>,
        /// The variants and the refused fee of each ask to replace.
        pub(crate) raise_args: Vec<RaiseArgs>,
        /// The first variant given to each ask to replace.
        pub(crate) raise_firsts: Vec<Vec<u8>>,
        /// The named minimum given to each ask to replace.
        pub(crate) raise_rates: Vec<Option<u64>>,
        /// The answer of the claimed coin's height from the clock; the clock itself when unset, so that every ask
        /// finds a new block.
        pub(crate) then_height: Option<ThenHeight>,
        /// The answers of the claimed coin's refund gate about the counterparty's payment, in order; "not yet" when
        /// used up, and `then_gate` decides after that when it is set.
        pub(crate) gates: VecDeque<Result<CanRefundHtlc, String>>,
        /// The answer of the refund gate when `gates` is used up, from the clock.
        pub(crate) then_gate: Option<ThenGate>,
        /// The lock times each ask of the refund gate was given.
        pub(crate) gate_locks: Vec<u64>,
    }

    /// The variants given to one ask to replace the claim, oldest first, and the refused replacement it was given.
    pub(crate) type RaiseArgs = (Vec<Vec<u8>>, Option<Vec<u8>>);

    /// The answer of the claimed coin's height from the clock.
    pub(crate) type ThenHeight = Box<dyn FnMut(u64) -> Result<u64, String>>;

    /// The answer of the refund gate from the clock.
    pub(crate) type ThenGate = Box<dyn FnMut(u64) -> Result<CanRefundHtlc, String>>;

    /// The answer of an ask to replace the pending claim from the clock and the variants it was given.
    pub(crate) type ThenRaise = Box<dyn FnMut(u64, &[Vec<u8>]) -> ClaimReplacement>;

    /// The answer of an ask to replace that sent `tx` at the nonce 7.
    pub(crate) fn replaced_by(tx: TransactionEnum) -> ClaimReplacement {
        ClaimReplacement::Sent {
            tx,
            nonce: Some(7),
            fee: "gas price 22 Gwei".to_owned(),
        }
    }

    /// The answer of an ask to replace that the nodes refused for the fee of `tx`, without naming their minimum.
    pub(crate) fn refused_for_fee(tx: TransactionEnum) -> ClaimReplacement {
        ClaimReplacement::RefusedForFee {
            tx,
            named_min_rate: None,
        }
    }

    /// The minimum that `refusal` of the bytes of `tx` names, in base units per kilobyte.
    pub(crate) fn named_rate_of(refusal: &str, tx: &TransactionEnum) -> u64 {
        let (_, named) = refusal.rsplit_once(" < ").expect("the refusal names a minimum");
        let named: u64 = named.parse().expect("the minimum is a number");
        (named * 1000).div_ceil(tx.tx_hex().len() as u64)
    }

    /// The ask to replace: the number of the ask gives the replacement `tx(2000 + number)` when nothing is scripted.
    fn next_raise(variants: &[Vec<u8>], fee_floor: Option<&[u8]>) -> ClaimReplacement {
        with_chain(|c| {
            note_op(c, "raise".to_owned());
            c.raise_args.push((variants.to_vec(), fee_floor.map(<[u8]>::to_vec)));
            let number = c.raise_args.len() as u32;
            match (c.raises.pop_front(), c.then_raise.as_mut()) {
                (Some(answer), _) => answer,
                (None, Some(then)) => then(clock(), variants),
                (None, None) => replaced_by(tx(2000 + number)),
            }
        })
    }

    thread_local! {
        static CHAIN: RefCell<Chain> = RefCell::new(Chain::default());
        static NOW: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    pub(crate) fn with_chain<R>(f: impl FnOnce(&mut Chain) -> R) -> R { CHAIN.with(|c| f(&mut c.borrow_mut())) }

    pub(crate) fn clock() -> u64 { NOW.with(std::cell::Cell::get) }

    pub(crate) fn advance(secs: u64) { NOW.with(|c| c.set(c.get() + secs)) }

    /// Starts the clock at the real time and returns it.
    pub(crate) fn start_clock() -> u64 {
        let now = clock_secs();
        NOW.with(|c| c.set(now));
        now
    }

    /// Notes one operation of the script. A stage that never ends fails its test here.
    fn note_op(c: &mut Chain, op: String) {
        assert!(c.ops.len() < 20_000, "the stage does not end with this script");
        c.ops.push(op);
        c.op_times.push(clock());
    }

    /// The clock at the start of each operation `op` so far.
    pub(crate) fn times_of(op: &str) -> Vec<u64> {
        with_chain(|c| {
            let named = c.ops.iter().zip(&c.op_times).filter(|(name, _)| *name == op);
            named.map(|(_, at)| *at).collect()
        })
    }

    fn collect(level: Level, line: String) { with_chain(|c| c.lines.push((level, line))) }

    /// The pacing of a test: no sleeps, the scripted clock, the lines collected.
    pub(crate) fn pacing() -> ClaimWaitPacing {
        ClaimWaitPacing {
            read_retry_secs: 0.,
            look_retry_secs: 0.,
            look_bound_secs: 5.,
            rebroadcast_interval_secs: CLAIM_WAIT_PACING.rebroadcast_interval_secs,
            raise_first_secs: CLAIM_WAIT_PACING.raise_first_secs,
            raise_every_secs: CLAIM_WAIT_PACING.raise_every_secs,
            raise_late_secs: CLAIM_WAIT_PACING.raise_late_secs,
            care_limit_secs: CLAIM_WAIT_PACING.care_limit_secs,
            now_secs: clock,
            pause_step: |secs| {
                advance(secs as u64);
                futures::future::ready(()).boxed()
            },
            report: collect,
        }
    }

    /// A transaction of its own hash.
    pub(crate) fn tx(n: u32) -> TransactionEnum {
        UtxoTx {
            lock_time: n,
            ..Default::default()
        }
        .into()
    }

    pub(crate) fn ident(tx: &TransactionEnum) -> TransactionIdentifier { identifier(tx) }

    pub(crate) fn hash_of(tx: &TransactionEnum) -> String { format!("{:02x}", tx.tx_hash()) }

    /// The answer of a read of a claim that was mined and failed, as an EVM coin gives it.
    pub(crate) fn failed(tx: &TransactionEnum) -> Result<(), String> {
        Err(format!("{} (receipt status failed)", mined_and_failed(&hash_of(tx))))
    }

    /// The answer of a read that timed out.
    pub(crate) fn pending() -> Result<(), String> {
        Err("Waited too long until 1 for transaction to be confirmed".to_owned())
    }

    /// The answer of a read that two nodes did not agree on.
    pub(crate) fn unsure() -> Result<(), String> { Err(undetermined("the nodes differ", &["node.example:443"])) }

    /// A send error that kept the transaction.
    pub(crate) fn kept(tx: TransactionEnum) -> Result<TransactionEnum, TransactionErr> {
        Err(TransactionErr::TxRecoverable(tx, "the node did not answer".to_owned()))
    }

    fn next_send(step: Option<ClaimGasStep>) -> TransactionFut {
        let answer = with_chain(|c| {
            note_op(c, format!("send {step:?}"));
            c.sent_steps.push(step);
            let number = c.sent_steps.len() as u32;
            match (c.sends.pop_front(), c.then_send.as_mut()) {
                (Some(answer), _) => answer,
                (None, Some(then)) => then(clock(), number),
                (None, None) => Ok(tx(1000 + number)),
            }
        });
        Box::new(futures01::future::result(answer))
    }

    /// Installs the script and the stub coin's answers.
    pub(crate) fn script(chain: Chain) {
        CHAIN.with(|c| *c.borrow_mut() = chain);
        TestCoin::wait_for_confirmations.mock_safe(|_, tx, confirmations, nota, until, every| {
            let answer = with_chain(|c| {
                note_op(c, "read".to_owned());
                c.read_args.push((tx.to_vec(), confirmations, nota, until, every));
                let secs = match c.read_advances.pop_front() {
                    Some(secs) => secs,
                    None if c.reads_last => until.saturating_sub(clock()),
                    None => c.read_secs,
                };
                advance(secs);
                match (c.reads.pop_front(), c.then_read.as_mut()) {
                    (Some(answer), _) => answer,
                    (None, Some(then)) => then(clock(), tx),
                    (None, None) => pending(),
                }
            });
            MockResult::Return(Box::new(futures01::future::result(answer)))
        });
        TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
            let answer = with_chain(|c| {
                note_op(c, "look".to_owned());
                advance(c.look_secs);
                let look = match (c.looks.pop_front(), c.then_look.as_mut()) {
                    (Some(look), _) => look,
                    (None, Some(then)) => then(clock()),
                    (None, None) => Look::Nothing,
                };
                match look {
                    Look::Spent(tx) => Ok(Some(FoundSwapTxSpend::Spent(tx))),
                    Look::Refunded(tx) => Ok(Some(FoundSwapTxSpend::Refunded(tx))),
                    Look::Nothing => Ok(None),
                    Look::Unanswered => Err(undetermined("the nodes differ", &["node.example:443"])),
                }
            });
            MockResult::Return(Box::pin(futures::future::ready(answer)))
        });
        TestCoin::extract_secret_from_spend
            .mock_safe(|_, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(SECRET.to_vec())))));
        TestCoin::send_legacy_claim_at_gas_step
            .mock_safe(|_, _, _, _, _, _, _, _, step| MockResult::Return(next_send(Some(step))));
        TestCoin::send_taker_spends_maker_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(next_send(None)));
        TestCoin::send_maker_spends_taker_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(next_send(None)));
        TestCoin::legacy_claim_gas_limit.mock_safe(|_, step| MockResult::Return(Some(step.limit(65_000))));
        TestCoin::raises_pending_claim_fee.mock_safe(|_| MockResult::Return(with_chain(|c| c.raises_fee)));
        TestCoin::replace_pending_legacy_claim.mock_safe(|_, claim| {
            with_chain(|c| {
                c.raise_firsts.push(claim.first_variant.to_vec());
                c.raise_rates.push(claim.named_min_rate);
            });
            let answer = next_raise(claim.variants, claim.fee_floor);
            MockResult::Return(Box::pin(futures::future::ready(answer)))
        });
        TestCoin::current_block.mock_safe(|_| {
            let answer = with_chain(|c| match c.then_height.as_mut() {
                Some(then) => then(clock()),
                None => Ok(clock()),
            });
            MockResult::Return(Box::new(futures01::future::result(answer)))
        });
        TestCoin::can_refund_htlc_of_payment.mock_safe(|_, _, _, lock| {
            let answer = with_chain(|c| {
                c.gate_locks.push(lock);
                match (c.gates.pop_front(), c.then_gate.as_mut()) {
                    (Some(answer), _) => answer,
                    (None, Some(then)) => then(clock()),
                    (None, None) => Ok(CanRefundHtlc::HaveToWait(60)),
                }
            });
            MockResult::Return(Box::pin(futures::future::ready(answer)))
        });
        TestCoin::send_raw_tx_bytes.mock_safe(|_, bytes| {
            let refused = with_chain(|c| {
                note_op(c, "broadcast".to_owned());
                c.broadcasts.push(bytes.to_vec());
                match &c.broadcast_refusal {
                    Some(text) => Some(text.clone()),
                    None if c.broadcast_refused => Some("rejected by node.example: txn-already-known".to_owned()),
                    None => None,
                }
            });
            let answer = match refused {
                Some(text) => Err(text),
                None => Ok("taken".to_owned()),
            };
            MockResult::Return(Box::new(futures01::future::result(answer)))
        });
    }

    /// The operations of the script so far.
    pub(crate) fn ops() -> Vec<String> { with_chain(|c| c.ops.clone()) }

    /// The log lines at `level` so far.
    pub(crate) fn lines_at(level: Level) -> Vec<String> {
        with_chain(|c| {
            c.lines
                .iter()
                .filter(|(l, _)| *l == level)
                .map(|(_, line)| line.clone())
                .collect()
        })
    }
}
