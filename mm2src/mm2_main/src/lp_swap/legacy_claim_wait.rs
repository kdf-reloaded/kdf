//! The legacy (V1) swap's wait for the confirmation of its own claim (CRD ch.51 §51.6L R128 to R134, R138).
//!
//! The taker's `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` and the maker's `STAGE-CONFIRM-SPEND` read the confirmation of
//! their current claim of the counterparty's payment. A claim that was mined and failed is sent again with a higher
//! gas limit after a look at the payment (R130); a claim on a UTXO-based coin that is not confirmed is broadcast again
//! with the same bytes (R138). The version-two machines keep their own wait (`swap_v2_common.rs`).

use super::evidence_wait::{clock_secs, FIX_HINT};
use super::recovery_record::record_run_send_failure;
use super::swap_v2_common::log_own_claim_line;
use super::taker_swap::spend_secret;
use super::{RecoveredSwapAction, TransactionIdentifier, WAIT_CONFIRM_INTERVAL};
use async_trait::async_trait;
use coins::swap_evidence::{is_mined_and_failed, is_undetermined};
use coins::{ClaimGasStep, FoundSwapTxSpend, LegacyClaimant, MmCoinEnum, TransactionEnum, TransactionFut};
use common::executor::Timer;
use common::log::log_crate::Level;
use futures::compat::Future01CompatExt;
use mm2_core::mm_ctx::MmArc;
use rpc::v1::types::Bytes as BytesJson;
use std::fmt::Display;
use uuid::Uuid;

/// How long a claim stage keeps trying past the later of the maker payment's lock time and its entry (R129).
pub(super) const CLAIM_STAGE_WAIT_SECS: u64 = 3700;

/// How many resend attempts one run of a claim stage makes (R130 item 4, R137 item 3).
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
    /// Where the stage's log lines go; a test collects them.
    pub(super) report: fn(Level, String),
}

pub(super) const CLAIM_WAIT_PACING: ClaimWaitPacing = ClaimWaitPacing {
    read_retry_secs: WAIT_CONFIRM_INTERVAL as f64,
    look_retry_secs: 30.,
    look_bound_secs: 120.,
    rebroadcast_interval_secs: 600,
    now_secs: clock_secs,
    report: log_own_claim_line,
};

/// The deadline of the taker's claim stages (R129, R137 item 3): the later of the maker payment's lock time and
/// the moment the stage was entered in its current run, plus [`CLAIM_STAGE_WAIT_SECS`].
pub(super) fn claim_stage_deadline(maker_payment_lock: u64, entered_at: u64) -> u64 {
    maker_payment_lock.max(entered_at) + CLAIM_STAGE_WAIT_SECS
}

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
}

/// One wait of a claim stage.
pub(super) struct ClaimWait {
    /// The current claim when the stage is entered: the latest claim of the record (R128, R133).
    pub(super) claim: TransactionIdentifier,
    /// The confirmations one read asks for (R128 item 1, R133).
    pub(super) confirmations: u64,
    /// The stage deadline (R129) or cut-off (R133).
    pub(super) deadline: u64,
    /// The moment the stage was entered in this run.
    pub(super) entered_at: u64,
    /// Whether the first read that ends without a confirmation gives one warning (R129).
    pub(super) warn_once: bool,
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

fn identifier(tx: &TransactionEnum) -> TransactionIdentifier {
    TransactionIdentifier {
        tx_hex: tx.tx_hex().into(),
        tx_hash: tx.tx_hash(),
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
    let mut warned = false;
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
        report(
            Level::Debug,
            format!(
                "Swap {}: the read of the confirmation of the {} claim {:02x} ended without it: {}",
                uuid, ticker, claim.tx_hash, error
            ),
        );
        if wait.warn_once && !warned {
            warned = true;
            report(
                Level::Warn,
                format!(
                    "Swap {}: the {} claim {:02x} is not confirmed yet; its confirmation is read again every {} s",
                    uuid, ticker, claim.tx_hash, WAIT_CONFIRM_INTERVAL
                ),
            );
        }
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
                    report(Level::Info, format!(
                        "Swap {}: the {} payment is spent by {:02x}, which carries the swap's secret; that claim is read from now on",
                        uuid, ticker, claim.tx_hash
                    ));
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
                    let step = ClaimGasStep::for_resend(attempts);
                    let gas = coin
                        .legacy_claim_gas_limit(step)
                        .map(|limit| format!(", gas limit {limit}"))
                        .unwrap_or_default();
                    match party.send_claim(Some(step)).compat().await {
                        Ok(tx) => {
                            let again = identifier(&tx);
                            report(Level::Warn, format!(
                                "Swap {}: the {} claim {:02x} was mined and failed; sent it again as {:02x}, attempt {} of {}{}",
                                uuid, ticker, claim.tx_hash, again.tx_hash, attempts, MAX_CLAIM_ATTEMPTS, gas
                            ));
                            claim = again;
                            broadcast_stopped = false;
                            next_broadcast = (pacing.now_secs)() + interval;
                        },
                        Err(err) => {
                            report(Level::Warn, format!(
                                "Swap {}: the {} claim {:02x} was mined and failed; sending it again failed, attempt {} of {}{}",
                                uuid, ticker, claim.tx_hash, attempts, MAX_CLAIM_ATTEMPTS, gas
                            ));
                            let text = ERRL!("{}", err.get_plain_text_format());
                            report(
                                Level::Debug,
                                format!("Swap {}: the resend of the {} claim failed: {}", uuid, ticker, text),
                            );
                            // R130 item 6: a failed send that kept its transaction gets the entry of R118.
                            record_run_send_failure(
                                party.claim_ctx(),
                                uuid,
                                RecoveredSwapAction::SpentOtherPayment,
                                ticker,
                                err.get_tx(),
                                &text,
                            )
                            .await;
                        },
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
                    report(Level::Info, format!(
                        "Swap {}: the {} payment is spent by {:02x}, which carries the swap's secret; that claim is read from now on",
                        uuid, ticker, claim.tx_hash
                    ));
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
                    report(
                        Level::Info,
                        format!(
                            "Swap {}: the {} claim {:02x} is not confirmed yet; its bytes are broadcast again",
                            uuid, ticker, claim.tx_hash
                        ),
                    );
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

/// The text of `MakerPaymentSpendConfirmFailed` (R131 item 3): the fixed opening phrase, the coin, the claim, the
/// case and the recovery, and the fix when the last read was undetermined under R100.
pub(super) fn taker_claim_not_confirmed_text(ticker: &str, end: &ClaimWaitEnd) -> String {
    use super::swap_v2_common::OWN_CLAIM_NOT_CONFIRMED_PHRASE;
    let (case, undetermined) = match end {
        ClaimWaitEnd::Confirmed => return String::new(),
        ClaimWaitEnd::AtDeadline { claim, last_error } => (
            format!(
                "the {ticker} claim {:02x} was not confirmed by the stage deadline",
                claim.tx_hash
            ),
            is_undetermined(last_error),
        ),
        ClaimWaitEnd::AttemptsUsedUp { claim, attempts } => (
            format!(
                "the {ticker} claim {:02x} was mined and failed after the {attempts} resends of this run",
                claim.tx_hash
            ),
            false,
        ),
        ClaimWaitEnd::Refunded { claim, refund_hash } => (
            format!(
                "the {ticker} claim {:02x} is not confirmed and the maker refunded its payment in {:02x}",
                claim.tx_hash, refund_hash
            ),
            false,
        ),
    };
    let fix = if undetermined {
        format!("; to read the confirmation, {FIX_HINT}")
    } else {
        String::new()
    };
    format!("{OWN_CLAIM_NOT_CONFIRMED_PHRASE}{case}; recover_funds_of_swap can recover the funds{fix}")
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

    #[derive(Default)]
    pub(crate) struct Chain {
        /// The answers of the reads, in order; a plain "not confirmed yet" when the script is used up.
        pub(crate) reads: VecDeque<Result<(), String>>,
        /// How far each read moves the clock, in order; `read_secs` when used up.
        pub(crate) read_advances: VecDeque<u64>,
        pub(crate) read_secs: u64,
        /// How far each look moves the clock.
        pub(crate) look_secs: u64,
        /// The answers of the looks, in order; "nothing found" when used up.
        pub(crate) looks: VecDeque<Look>,
        /// The answers of the claim sends, in order; a new transaction when used up.
        pub(crate) sends: VecDeque<Result<TransactionEnum, TransactionErr>>,
        /// Whether the servers refuse a raw broadcast.
        pub(crate) broadcast_refused: bool,
        /// What happened, in order: "read", "look", "send <step>", "broadcast".
        pub(crate) ops: Vec<String>,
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

    fn collect(level: Level, line: String) { with_chain(|c| c.lines.push((level, line))) }

    /// The pacing of a test: no sleeps, the scripted clock, the lines collected.
    pub(crate) fn pacing() -> ClaimWaitPacing {
        ClaimWaitPacing {
            read_retry_secs: 0.,
            look_retry_secs: 0.,
            look_bound_secs: 5.,
            rebroadcast_interval_secs: CLAIM_WAIT_PACING.rebroadcast_interval_secs,
            now_secs: clock,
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
            c.ops.push(format!("send {step:?}"));
            c.sent_steps.push(step);
            let n = 1000 + c.sent_steps.len() as u32;
            c.sends.pop_front().unwrap_or_else(|| Ok(tx(n)))
        });
        Box::new(futures01::future::result(answer))
    }

    /// Installs the script and the stub coin's answers.
    pub(crate) fn script(chain: Chain) {
        CHAIN.with(|c| *c.borrow_mut() = chain);
        TestCoin::wait_for_confirmations.mock_safe(|_, tx, confirmations, nota, until, every| {
            let answer = with_chain(|c| {
                c.ops.push("read".to_owned());
                c.read_args.push((tx.to_vec(), confirmations, nota, until, every));
                let secs = c.read_advances.pop_front().unwrap_or(c.read_secs);
                advance(secs);
                c.reads.pop_front().unwrap_or_else(pending)
            });
            MockResult::Return(Box::new(futures01::future::result(answer)))
        });
        TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
            let answer = with_chain(|c| {
                c.ops.push("look".to_owned());
                advance(c.look_secs);
                match c.looks.pop_front().unwrap_or(Look::Nothing) {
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
                c.ops.push("broadcast".to_owned());
                c.broadcasts.push(bytes.to_vec());
                c.broadcast_refused
            });
            let answer = if refused {
                Err("rejected by node.example: txn-already-known".to_owned())
            } else {
                Ok("taken".to_owned())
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
