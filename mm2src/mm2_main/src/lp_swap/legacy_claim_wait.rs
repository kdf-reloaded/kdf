//! The legacy (V1) swap's wait for the confirmation of its own claim (CRD ch.51 §51.6L R128 to R134, R138).
//!
//! The taker's `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` and the maker's `STAGE-CONFIRM-SPEND` read the confirmation of
//! their current claim of the counterparty's payment. A claim that was mined and failed is sent again with a higher
//! gas limit after a look at the payment (R130); a claim on a UTXO-based coin that is not confirmed is broadcast again
//! with the same bytes (R138). The version-two machines keep their own wait (`swap_v2_common.rs`).
//!
//! The maker reads within its cut-off with [`wait_for_own_claim`]. The taker has no deadline: its stage is in
//! `taker_claim.rs` and shares the look, the claim and the resend of a failed claim with the maker's.

use super::evidence_wait::clock_secs;
use super::payment_retry::without_signed_bytes;
use super::recovery_record::record_run_send_failure;
use super::swap_v2_common::log_own_claim_line;
use super::taker_swap::spend_secret;
use super::{RecoveredSwapAction, TransactionIdentifier, WAIT_CONFIRM_INTERVAL};
use async_trait::async_trait;
use coins::broadcast_watch::{hand_over_built, hand_over_outcome, BroadcastOutcome};
use coins::saved_fee::answer_means_already_known;
use coins::swap_evidence::is_mined_and_failed;
use coins::utxo::min_fee_retry::parse_refusal;
use coins::{ClaimGasStep, FoundSwapTxSpend, LegacyClaimant, MmCoinEnum, TransactionEnum, TransactionErr,
            TransactionFut};
use common::executor::Timer;
use common::log::id_for_log;
use common::log::log_crate::Level;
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
    /// The coin of the counterparty's payment, which the claim spends.
    fn claim_coin(&self) -> &MmCoinEnum;
    /// Searches the counterparty's payment for a spend or a refund, within `bound_secs`.
    async fn look_at_claimed_payment(&self, bound_secs: f64) -> ClaimLook;
    /// Builds and sends the claim (see [`send_legacy_claim`]).
    fn send_claim(&self, step: Option<ClaimGasStep>) -> TransactionFut;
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
    /// The cut-off of the stage (R133).
    pub(super) deadline: u64,
    /// The moment the stage was entered in this run.
    pub(super) entered_at: u64,
}

/// How a wait of a claim stage ended.
pub(super) enum ClaimWaitEnd {
    Confirmed,
    /// The deadline passed and the current claim is not confirmed; `last_error` is the error of the last read.
    AtDeadline {
        claim: TransactionIdentifier,
        last_error: String,
    },
    /// The current claim is mined and failed and no attempt is left in this run (R131 item 2, R133 item 2).
    AttemptsUsedUp {
        claim: TransactionIdentifier,
        attempts: u32,
    },
    /// A look found the counterparty's payment refunded (R131 item 2, R133 item 2).
    Refunded {
        claim: TransactionIdentifier,
        refund_hash: BytesJson,
    },
}

pub(super) fn identifier(tx: &TransactionEnum) -> TransactionIdentifier {
    TransactionIdentifier {
        tx_hex: tx.tx_hex().into(),
        tx_hash: tx.tx_hash(),
    }
}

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
        "Swap {}: the {} payment is spent by {:02x}, which carries the swap's secret; that claim is read from now on",
        id_for_log(uuid),
        ticker,
        claim.tx_hash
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

/// Reads the confirmation of the current claim until it is confirmed, the deadline passes, the resends of this run
/// are used up, or a look finds the payment refunded (R128 to R134, R138).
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
    let mut attempts = 0u32;
    // R138 item 1: 600 s after the stage entry or the send of the current claim, whichever is later; the claim
    // the stage starts with was sent before the stage was entered.
    let mut next_broadcast = wait.entered_at + interval;
    // R138 item 1: a read that answered "mined and failed" stops the broadcasts of that claim.
    let mut broadcast_stopped = false;
    loop {
        let now = (pacing.now_secs)();
        // A read may wait at most until the stage deadline; on a coin of R138 at most until the next broadcast.
        let read_until = if rebroadcasts && !broadcast_stopped {
            wait.deadline.min(next_broadcast.max(now))
        } else {
            wait.deadline
        };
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

        if is_mined_and_failed(&error) {
            broadcast_stopped = true;
            // R131 item 2, R133 item 2: the claim is mined and failed and no attempt is left in this run.
            if attempts >= MAX_CLAIM_ATTEMPTS {
                return ClaimWaitEnd::AttemptsUsedUp { claim, attempts };
            }
            // R130 item 2: a look at the counterparty's payment before each resend.
            match party.look_at_claimed_payment(pacing.look_bound_secs).await {
                ClaimLook::Spent(tx) => {
                    claim = identifier(&tx);
                    broadcast_stopped = false;
                    next_broadcast = (pacing.now_secs)() + interval;
                    report(Level::Info, claim_adopted_line(uuid, ticker, &claim));
                },
                ClaimLook::Refunded(tx) => {
                    return ClaimWaitEnd::Refunded {
                        claim,
                        refund_hash: tx.tx_hash(),
                    }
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
                    }
                },
            }
        } else if rebroadcasts && !broadcast_stopped && (pacing.now_secs)() >= next_broadcast {
            next_broadcast = (pacing.now_secs)() + interval;
            // R138 item 2: a look before each broadcast.
            match party.look_at_claimed_payment(pacing.look_bound_secs).await {
                ClaimLook::Spent(tx) if tx.tx_hash() == claim.tx_hash => (),
                ClaimLook::Spent(tx) => {
                    claim = identifier(&tx);
                    report(Level::Info, claim_adopted_line(uuid, ticker, &claim));
                },
                ClaimLook::Refunded(tx) => {
                    return ClaimWaitEnd::Refunded {
                        claim,
                        refund_hash: tx.tx_hash(),
                    }
                },
                ClaimLook::Undetermined(reason) => report(
                    Level::Debug,
                    format!(
                    "Swap {}: the look at the {} payment before a broadcast gave no answer, nothing is broadcast: {}",
                    uuid, ticker, reason
                ),
                ),
                ClaimLook::Nothing => {
                    report(Level::Info, rebroadcast_line(uuid, ticker, &claim));
                    // R138 item 3: the outcome changes nothing and is logged at debug level only.
                    match coin.send_raw_tx_bytes(&claim.tx_hex).compat().await {
                        Ok(_) => report(
                            Level::Debug,
                            format!("Swap {}: the {} servers took the claim's bytes", uuid, ticker),
                        ),
                        Err(e) => report(
                            Level::Debug,
                            format!(
                                "Swap {}: the {} servers did not take the claim's bytes: {}",
                                uuid, ticker, e
                            ),
                        ),
                    }
                },
            }
        }
        Timer::sleep(pacing.read_retry_secs).await;
    }
}

/// The text of `TakerPaymentSpendConfirmFailed` for the two endings at once of R133 item 2; `None` for the other
/// endings.
pub(super) fn maker_claim_ended_at_once_text(ticker: &str, end: &ClaimWaitEnd) -> Option<String> {
    match end {
        ClaimWaitEnd::AttemptsUsedUp { claim, attempts } => Some(format!(
            "The {ticker} spend {:02x} of the taker payment was mined and failed after the {attempts} resends of this run",
            claim.tx_hash
        )),
        ClaimWaitEnd::Refunded { claim, refund_hash } => Some(format!(
            "The taker refunded the taker payment on {ticker} in {:02x} before the spend {:02x} was confirmed",
            refund_hash, claim.tx_hash
        )),
        ClaimWaitEnd::Confirmed | ClaimWaitEnd::AtDeadline { .. } => None,
    }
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
            let hash = refund.tx_hash();
            match refund_is_final(refund).await {
                Ok(()) => Ok(ClaimRecheck::RefundOwnPayment),
                Err(reason) => ERR!(
                    "The {}'s refund {:02x} of the {} on {} is found and not confirmed yet ({}); nothing was built",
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

/// The node answers that refuse a transaction because an input it spends is spent or missing, or because a
/// conflicting transaction in the node's memory pool spends it.
const INPUT_SPENT_OR_IN_CONFLICT: [&str; 5] = [
    "missingorspent",
    "missing inputs",
    "already spent",
    "conflict",
    "rejecting replacement",
];

/// Whether `text`, the error of a broadcast, says that an input of the transaction is spent, missing or in conflict on
/// the node that answered.
pub(super) fn refused_as_input_spent(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    INPUT_SPENT_OR_IN_CONFLICT.iter().any(|phrase| lowered.contains(phrase))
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
            "The {} on {} is refunded in {:02x}, so no claim is sent; nothing was built",
            payment,
            ticker,
            refund.tx_hash()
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
/// recovery record before the broadcast and the outcome after it, as a covered send path does (R114, R115).
pub(super) async fn broadcast_recorded_claim(coin: &MmCoinEnum, claim: &TransactionIdentifier) -> RecordedClaimSent {
    let tx = match coin.tx_enum_from_bytes(&claim.tx_hex) {
        Ok(tx) => tx,
        Err(e) => return RecordedClaimSent::BuildAnew(format!("the recorded claim cannot be read: {e}")),
    };
    hand_over_built(|| tx.clone()).await;
    let error = match coin.send_raw_tx_bytes(&claim.tx_hex).compat().await {
        Ok(_) => None,
        Err(text) if answer_means_already_known(&text) => None,
        Err(text) => Some(without_signed_bytes(text, &claim.tx_hex, "<recorded claim>")),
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
    use coins::{MarketCoinOps, SwapOps, TestCoin, TransactionErr};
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
