/// Swap watcher node — monitors ongoing swaps and can complete or refund them
/// if one party disappears mid-swap.
///
/// A watcher subscribes to the `swpwtchr/<taker_coin>` gossipsub topic. When
/// the taker broadcasts `TakerSwapWatcherData` (after sending taker payment),
/// any watcher node receiving the message can:
///   1. Validate the taker fee on-chain
///   2. Validate the taker payment on-chain
///   3. Wait for the taker payment to be spent (normal completion)
///   4. If spent → extract secret → broadcast maker payment spend preimage
///   5. If timeout → broadcast taker payment refund preimage
///
/// The watcher carries **precomputed** spend/refund transactions so it never
/// needs the taker's private key.
use crate::mm2::lp_swap::evidence_wait::{clock_secs, doubling_pause_secs, watcher_secret_limit_text, Read, WaitLog};
use crate::mm2::lp_swap::taker_swap::{spend_secret, REOPEN_LOOKBACK_SECS};
use crate::mm2::lp_swap::SwapsContext;
use coins::swap_evidence::is_undetermined;
use coins::{lp_coinfind, MmCoinEnum};
use common::executor::Timer;
use common::log::{debug, error, id_for_log, info, warn};
use common::now_ms;
use common::state_machine::prelude::*;
use futures::compat::Future01CompatExt;
use futures::future::BoxFuture;
use futures::FutureExt;
use mm2_core::mm_ctx::MmArc;
use mm2_p2p::TopicPrefix;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use uuid::Uuid;

// ── Constants ────────────────────────────────────────────────────────

/// Gossipsub topic prefix for watcher messages.
pub const WATCHER_PREFIX: TopicPrefix = "swpwtchr";

/// Interval between watcher message re-broadcasts (seconds).
pub const WATCHER_MSG_INTERVAL: f64 = 10.0;

/// Maximum number of retries when validating the taker fee.
const TAKER_FEE_VALIDATION_ATTEMPTS: u32 = 6;

/// Delay between taker fee validation retries (seconds).
const TAKER_FEE_VALIDATION_RETRY_SECS: f64 = 10.0;

/// Default seconds to wait for taker payment to appear on-chain.
const WAIT_TAKER_PAYMENT_DEFAULT_SECS: f64 = 60.0;

/// Default poll interval when searching for taker payment spend (seconds).
const SEARCH_INTERVAL_DEFAULT_SECS: f64 = 300.0;

/// Factor applied to lock_duration to compute refund deadline.
/// refund_start = swap_started_at + (lock_duration * REFUND_START_FACTOR)
const REFUND_START_FACTOR: f64 = 1.5;

/// The longest pause between two reads of the secret of a found spend while the read stays undetermined (seconds).
const SECRET_REREAD_CAP_SECS: f64 = 3600.0;

/// Duration (seconds) that a taker swap watcher lock stays active.
const TAKER_SWAP_WATCHER_ENTRY_TIMEOUT_SECS: u64 = 21600; // 6 hours

// ── Wire Protocol ────────────────────────────────────────────────────

/// Message envelope for watcher-relevant data, transmitted via gossipsub.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum SwapWatcherMsg {
    TakerSwapWatcherMsg(TakerSwapWatcherData),
}

/// All information a watcher needs to monitor and intervene in a taker swap.
///
/// The taker broadcasts this after sending the taker payment. Precomputed
/// spend/refund transaction preimages allow the watcher to act without any
/// private keys.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TakerSwapWatcherData {
    pub uuid: Uuid,
    pub secret_hash: Vec<u8>,
    /// Precomputed transaction that spends the maker payment (taker-side success path).
    pub maker_payment_spend_preimage: Vec<u8>,
    /// Precomputed transaction that refunds the taker payment (safety net on timeout).
    pub taker_payment_refund_preimage: Vec<u8>,
    pub swap_started_at: u64,
    pub lock_duration: u64,
    pub taker_coin: String,
    /// Hash of taker fee tx — used to locate fee on-chain.
    pub taker_fee_hash: Vec<u8>,
    /// Hash of taker payment tx.
    pub taker_payment_hash: Vec<u8>,
    pub taker_coin_start_block: u64,
    pub taker_payment_confirmations: u64,
    pub taker_payment_requires_nota: Option<bool>,
    pub maker_coin: String,
    /// Maker's HTLC public key (33 bytes, compressed secp256k1).
    pub maker_pub: Vec<u8>,
    /// Hash of maker payment tx.
    pub maker_payment_hash: Vec<u8>,
    pub maker_coin_start_block: u64,
}

// ── Watcher Configuration ────────────────────────────────────────────

/// Per-coin watcher timing overrides (from coin config JSON).
#[derive(Clone, Debug, Deserialize)]
pub struct WatcherConf {
    #[serde(default = "default_wait_taker_payment")]
    pub wait_taker_payment: f64,
    #[serde(default = "default_search_interval")]
    pub search_interval: f64,
    #[serde(default = "default_refund_start_factor")]
    pub refund_start_factor: f64,
}

impl Default for WatcherConf {
    fn default() -> Self {
        WatcherConf {
            wait_taker_payment: WAIT_TAKER_PAYMENT_DEFAULT_SECS,
            search_interval: SEARCH_INTERVAL_DEFAULT_SECS,
            refund_start_factor: REFUND_START_FACTOR,
        }
    }
}

fn default_wait_taker_payment() -> f64 { WAIT_TAKER_PAYMENT_DEFAULT_SECS }
fn default_search_interval() -> f64 { SEARCH_INTERVAL_DEFAULT_SECS }
fn default_refund_start_factor() -> f64 { REFUND_START_FACTOR }

// ── Watcher State Machine Context ────────────────────────────────────

/// Shared context accessible by all watcher states.
pub struct WatcherStateMachineCtx {
    /// MmArc context — used when watcher needs to query node state.
    #[allow(dead_code)]
    pub ctx: MmArc,
    pub data: TakerSwapWatcherData,
    pub conf: WatcherConf,
    pub taker_coin: MmCoinEnum,
    pub maker_coin: MmCoinEnum,
    /// Public key of the watcher node's own P2P identity (from verified message signature).
    pub verified_pub: Vec<u8>,
    /// The entry that keeps a second watcher of the swap from starting; it is held for the whole run.
    lock: SwapWatcherLock,
}

impl WatcherStateMachineCtx {
    fn taker_locktime(&self) -> u64 { self.data.swap_started_at + self.data.lock_duration }

    fn refund_start_time(&self) -> u64 {
        let factor = self.conf.refund_start_factor;
        self.data.swap_started_at + (factor * self.data.lock_duration as f64) as u64
    }

    /// Until when the watcher reads again the secret of a found spend whose read stays undetermined, in seconds
    /// since the epoch (CRD ch.51 §51.6G R100 items 3 and 9). The spend is found, so the taker payment is the
    /// maker's, and the watcher's claim of the maker payment can still help: also when the maker and the taker
    /// are both offline for days, the maker cannot refund then.
    fn secret_wait_limit(&self) -> u64 { secret_wait_limit(self.taker_locktime()) }
}

/// [`WatcherStateMachineCtx::secret_wait_limit`] from the taker payment's lock time.
fn secret_wait_limit(taker_locktime: u64) -> u64 { taker_locktime.saturating_add(REOPEN_LOOKBACK_SECS) }

/// The pause after the undetermined read number `round` (counted from 1) of the secret: `first_secs`, doubled
/// with each round, and at most [`SECRET_REREAD_CAP_SECS`].
fn secret_reread_pause_secs(first_secs: f64, round: u32) -> f64 {
    doubling_pause_secs(first_secs, round, SECRET_REREAD_CAP_SECS)
}

/// How the watcher's read of the secret of a found spend ended.
#[derive(Debug, PartialEq)]
enum SecretWait {
    /// The secret, checked against the swap's hash.
    Read(Vec<u8>),
    /// An error that is not an undetermined read.
    Failed(String),
    /// The read stayed undetermined until the limit; the last error.
    AtLimit(String),
    /// The node is stopping.
    Stopping,
}

/// The clock and the pauses of [`wait_for_secret`], which a test replaces.
struct SecretWaitPace {
    /// The pause after the first undetermined read, and the longest step in which a pause is slept.
    first_pause_secs: f64,
    now_secs: fn() -> u64,
    sleep: fn(f64) -> BoxFuture<'static, ()>,
}

/// Reads the secret of a found spend with `read` until it is read, the read fails otherwise, the node is stopping
/// (`is_stopping`), or `limit_secs` (seconds since the epoch) has passed with the read still undetermined (CRD
/// ch.51 §51.6G R100 items 3 and 9). The pause between two reads doubles with each round up to
/// [`SECRET_REREAD_CAP_SECS`], and never runs past the limit; it is slept in steps of at most the first pause, with
/// a check for a stop of the node before each step. Before each pause `renew` gets its length, so that the watcher's
/// entry of the swap outlives it. The first undetermined read is logged at WARN, the later ones at DEBUG.
async fn wait_for_secret<F, Fut>(
    uuid: &Uuid,
    ticker: &str,
    limit_secs: u64,
    pace: &SecretWaitPace,
    is_stopping: impl Fn() -> bool,
    renew: impl Fn(f64),
    mut read: F,
) -> SecretWait
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Vec<u8>, String>>,
{
    let mut log = WaitLog::new();
    let mut round = 0u32;
    loop {
        let reason = match read().await {
            Ok(secret) => return SecretWait::Read(secret),
            Err(e) if is_undetermined(&e) => e,
            Err(e) => return SecretWait::Failed(e),
        };
        if is_stopping() {
            return SecretWait::Stopping;
        }
        let now = (pace.now_secs)();
        if now >= limit_secs {
            return SecretWait::AtLimit(reason);
        }
        round = round.saturating_add(1);
        let (level, line) = log.next_line(ticker, Read::SpendSecret, &reason);
        common::log::log_crate::log!(level, "Watcher {}: {}", id_for_log(uuid), line);
        debug!(
            "Watcher {}: the secret read on {}: {}",
            id_for_log(uuid),
            ticker,
            reason
        );
        let mut left = secret_reread_pause_secs(pace.first_pause_secs, round).min((limit_secs - now) as f64);
        renew(left);
        while left > 0. {
            if is_stopping() {
                return SecretWait::Stopping;
            }
            let step = if pace.first_pause_secs > 0. {
                left.min(pace.first_pause_secs)
            } else {
                left
            };
            (pace.sleep)(step).await;
            left -= step;
        }
    }
}

/// Terminal result of the watcher state machine run.
#[derive(Clone, Debug)]
pub enum WatcherResult {
    /// Watcher successfully spent maker payment after observing taker payment spend.
    MakerPaymentSpent,
    /// Watcher successfully refunded taker payment after timeout.
    TakerPaymentRefunded,
    /// Watcher determined the swap completed normally (taker payment already spent).
    CompletedNormally,
    /// Watcher stopped due to validation failure or an error.
    StoppedOnError(String),
}

// ── States ───────────────────────────────────────────────────────────

/// State 1: Validate the taker fee transaction on-chain.
pub struct ValidateTakerFee;

/// State 2: Wait for and validate the taker payment on-chain.
pub struct ValidateTakerPayment;

/// Whether the watcher moves on to the refund: the refund start time has come and the latest search of the taker
/// payment was a determined "not spent" (CRD ch.51 §51.6G R100 item 3). A search that failed or was undetermined
/// keeps the watcher searching.
fn refund_may_start(now_secs: u64, refund_start_secs: u64, latest_search_found_not_spent: bool) -> bool {
    now_secs >= refund_start_secs && latest_search_found_not_spent
}

/// State 3: Wait for the taker payment to be spent or timeout.
pub struct WaitForTakerPaymentSpend;

/// State 4a: Taker payment was spent → extract secret → spend maker payment.
pub struct SpendMakerPayment {
    /// Extracted secret from taker payment spend — retained for logging/auditing.
    #[allow(dead_code)]
    pub secret: Vec<u8>,
}

/// State 4b: Timeout reached → refund taker payment using preimage.
pub struct RefundTakerPayment;

/// Terminal state: watcher is done.
pub struct Stopped {
    pub result: WatcherResult,
}

// ── Transitions ──────────────────────────────────────────────────────

impl TransitionFrom<ValidateTakerFee> for ValidateTakerPayment {}
impl TransitionFrom<ValidateTakerFee> for Stopped {}
impl TransitionFrom<ValidateTakerPayment> for WaitForTakerPaymentSpend {}
impl TransitionFrom<ValidateTakerPayment> for Stopped {}
impl TransitionFrom<WaitForTakerPaymentSpend> for SpendMakerPayment {}
impl TransitionFrom<WaitForTakerPaymentSpend> for RefundTakerPayment {}
impl TransitionFrom<WaitForTakerPaymentSpend> for Stopped {}
impl TransitionFrom<SpendMakerPayment> for Stopped {}
impl TransitionFrom<RefundTakerPayment> for Stopped {}

// ── State Implementations ────────────────────────────────────────────

#[async_trait::async_trait]
impl State for ValidateTakerFee {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> StateResult<Self::Ctx, Self::Result> {
        let taker_fee_hash = match <[u8; 32]>::try_from(ctx.data.taker_fee_hash.as_slice()) {
            Ok(hash) => hash,
            Err(_) => {
                return Self::change_state(Stopped {
                    result: WatcherResult::StoppedOnError(format!(
                        "Watcher {}: the taker fee identifier is not 32 bytes",
                        ctx.data.uuid
                    )),
                })
            },
        };
        let input = coins::WatcherValidateTakerFeeInput {
            taker_fee_hash,
            sender_pubkey: ctx.verified_pub.clone(),
            min_block_number: ctx.data.taker_coin_start_block,
            // The DEX fee address of the active network (CRD ch.16 R14, ch.08 R16), which the coin does not know.
            fee_addr: mm2_net_config::net_config_or_panic(ctx.ctx.netid())
                .dex_fee_addr_raw_pubkey()
                .to_vec(),
            lock_duration: ctx.data.lock_duration,
        };

        for attempt in 1..=TAKER_FEE_VALIDATION_ATTEMPTS {
            let answer = match ctx.taker_coin.watcher_validate_taker_fee(input.clone()).compat().await {
                Ok(coins::WatcherAnswer::Passed(())) => Ok(()),
                Ok(
                    coins::WatcherAnswer::NotYet(e)
                    | coins::WatcherAnswer::Refused(e)
                    | coins::WatcherAnswer::Undetermined(e),
                ) => Err(e),
                Err(e) => Err(e),
            };
            match answer {
                Ok(()) => {
                    info!(
                        "Watcher {}: taker fee validated (attempt {})",
                        id_for_log(&ctx.data.uuid),
                        attempt
                    );
                    return Self::change_state(ValidateTakerPayment);
                },
                Err(e) => {
                    warn!(
                        "Watcher {}: taker fee validation attempt {}/{} failed: {}",
                        id_for_log(&ctx.data.uuid),
                        attempt,
                        TAKER_FEE_VALIDATION_ATTEMPTS,
                        e
                    );
                    if attempt < TAKER_FEE_VALIDATION_ATTEMPTS {
                        Timer::sleep(TAKER_FEE_VALIDATION_RETRY_SECS).await;
                    }
                },
            }
        }

        Self::change_state(Stopped {
            result: WatcherResult::StoppedOnError(format!(
                "Watcher {}: taker fee validation failed after {} attempts",
                ctx.data.uuid, TAKER_FEE_VALIDATION_ATTEMPTS
            )),
        })
    }
}

#[async_trait::async_trait]
impl State for ValidateTakerPayment {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> StateResult<Self::Ctx, Self::Result> {
        // Wait for taker payment to appear on-chain
        let deadline = now_ms() / 1000 + ctx.conf.wait_taker_payment as u64;
        // Every error is read again until the deadline; an undetermined read (CRD ch.51 §51.6G R100 items 3
        // and 9) is logged once at WARN.
        let mut validate_log = WaitLog::new();
        loop {
            let now = now_ms() / 1000;
            if now > deadline {
                return Self::change_state(Stopped {
                    result: WatcherResult::StoppedOnError(format!(
                        "Watcher {}: taker payment not found within {}s",
                        ctx.data.uuid, ctx.conf.wait_taker_payment
                    )),
                });
            }

            // Try to get the taker payment tx from chain
            let payment_tx_hash = match <[u8; 32]>::try_from(ctx.data.taker_payment_hash.as_slice()) {
                Ok(hash) => hash,
                Err(_) => {
                    return Self::change_state(Stopped {
                        result: WatcherResult::StoppedOnError(format!(
                            "Watcher {}: the taker payment identifier is not 32 bytes",
                            ctx.data.uuid
                        )),
                    })
                },
            };
            let input = coins::WatcherValidatePaymentInput {
                payment_tx_hash,
                taker_payment_refund_preimage: ctx.data.taker_payment_refund_preimage.clone(),
                time_lock: ctx.taker_locktime() as u32,
                taker_pub: ctx.verified_pub.clone(),
                maker_pub: ctx.data.maker_pub.clone(),
                secret_hash: ctx.data.secret_hash.clone(),
                confirmations: ctx.data.taker_payment_confirmations,
                requires_notarization: ctx.data.taker_payment_requires_nota == Some(true),
                min_block_number: ctx.data.taker_coin_start_block,
            };

            let answer = match ctx.taker_coin.watcher_validate_taker_payment(input).compat().await {
                Ok(coins::WatcherAnswer::Passed(_)) => Ok(()),
                Ok(
                    coins::WatcherAnswer::NotYet(e)
                    | coins::WatcherAnswer::Refused(e)
                    | coins::WatcherAnswer::Undetermined(e),
                ) => Err(e),
                Err(e) => Err(e),
            };
            match answer {
                Ok(()) => {
                    info!("Watcher {}: taker payment validated", id_for_log(&ctx.data.uuid));
                    return Self::change_state(WaitForTakerPaymentSpend);
                },
                Err(e) => {
                    if is_undetermined(&e) {
                        validate_log.note(&ctx.data.uuid, ctx.taker_coin.ticker(), Read::TakerPaymentCheck, &e);
                    } else {
                        debug!("Watcher {}: taker payment not yet valid: {}", ctx.data.uuid, e);
                    }
                    Timer::sleep(10.0).await;
                },
            }
        }
    }
}

#[async_trait::async_trait]
impl State for WaitForTakerPaymentSpend {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> StateResult<Self::Ctx, Self::Result> {
        let refund_deadline = ctx.refund_start_time();
        let search_interval = ctx.conf.search_interval;
        // CRD ch.51 §51.6G R100 items 3 and 9: one WARN for a search that could not be determined.
        let mut search_log = WaitLog::new();
        // The position a search on the coin's own daemon returns, passed back to the next search.
        let mut cursor = None;

        loop {
            // Search for taker payment spend
            let input = coins::WatcherSearchForSwapTxSpendInput {
                time_lock: ctx.taker_locktime() as u32,
                taker_pub: &ctx.verified_pub,
                maker_pub: &ctx.data.maker_pub,
                secret_hash: &ctx.data.secret_hash,
                tx: &ctx.data.taker_payment_hash,
                search_from_block: ctx.data.taker_coin_start_block,
                cursor,
            };
            let found = match ctx.taker_coin.watcher_search_for_swap_tx_spend(input).await {
                Ok(search) => {
                    cursor = search.cursor;
                    match search.spend {
                        coins::WatcherSpend::Claimed(tx) => Ok(Some(coins::FoundSwapTxSpend::Spent(tx))),
                        coins::WatcherSpend::Refunded(tx) => Ok(Some(coins::FoundSwapTxSpend::Refunded(tx))),
                        coins::WatcherSpend::NotSpent => Ok(None),
                        coins::WatcherSpend::NotYet(e)
                        | coins::WatcherSpend::Refused(e)
                        | coins::WatcherSpend::Undetermined(e) => Err(e),
                    }
                },
                Err(e) => Err(e),
            };
            match found {
                Ok(Some(coins::FoundSwapTxSpend::Spent(spend_tx))) => {
                    info!(
                        "Watcher {}: taker payment was spent, extracting secret",
                        id_for_log(&ctx.data.uuid)
                    );
                    let spend_hex = spend_tx.tx_hex();
                    let pace = SecretWaitPace {
                        first_pause_secs: search_interval,
                        now_secs: clock_secs,
                        sleep: |secs| Timer::sleep(secs).boxed(),
                    };
                    let ended = wait_for_secret(
                        &ctx.data.uuid,
                        ctx.taker_coin.ticker(),
                        ctx.secret_wait_limit(),
                        &pace,
                        || ctx.ctx.is_stopping(),
                        |pause| ctx.lock.renew(pause),
                        || spend_secret(&ctx.taker_coin, &ctx.data.secret_hash, &spend_hex),
                    )
                    .await;
                    let uuid = id_for_log(&ctx.data.uuid);
                    let stopped = |text: String| {
                        Self::change_state(Stopped {
                            result: WatcherResult::StoppedOnError(format!("Watcher {}: {}", uuid, text)),
                        })
                    };
                    return match ended {
                        SecretWait::Read(secret) => Self::change_state(SpendMakerPayment { secret }),
                        SecretWait::Failed(e) => stopped(format!("failed to extract secret: {e}")),
                        SecretWait::AtLimit(reason) => {
                            stopped(watcher_secret_limit_text(ctx.taker_coin.ticker(), &reason))
                        },
                        SecretWait::Stopping => {
                            stopped("the node is stopping; the wait for the secret of the spend ends".to_owned())
                        },
                    };
                },
                Ok(Some(coins::FoundSwapTxSpend::Refunded(_) | coins::FoundSwapTxSpend::RefundedWithoutTx)) => {
                    info!(
                        "Watcher {}: taker payment already refunded, stopping",
                        id_for_log(&ctx.data.uuid)
                    );
                    return Self::change_state(Stopped {
                        result: WatcherResult::CompletedNormally,
                    });
                },
                Ok(None) => {
                    // The refund starts only on a determined "not spent" (CRD ch.51 §51.6G R100 item 3).
                    if refund_may_start(now_ms() / 1000, refund_deadline, true) {
                        info!(
                            "Watcher {}: refund deadline reached, refunding taker payment",
                            ctx.data.uuid
                        );
                        return Self::change_state(RefundTakerPayment);
                    }
                    debug!(
                        "Watcher {}: taker payment not yet spent, checking again in {}s",
                        id_for_log(&ctx.data.uuid),
                        search_interval
                    );
                },
                Err(e) => {
                    if is_undetermined(&e) {
                        search_log.note(&ctx.data.uuid, ctx.taker_coin.ticker(), Read::Look, &e);
                    } else {
                        warn!(
                            "Watcher {}: error searching for taker payment spend: {}",
                            ctx.data.uuid, e
                        );
                    }
                },
            }

            Timer::sleep(search_interval).await;
        }
    }
}

#[async_trait::async_trait]
impl State for SpendMakerPayment {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> StateResult<Self::Ctx, Self::Result> {
        // The maker_payment_spend_preimage is a fully-signed tx that just needs
        // to be broadcast. The watcher broadcasts it on behalf of the taker.
        match ctx
            .maker_coin
            .send_raw_tx_bytes(&ctx.data.maker_payment_spend_preimage)
            .compat()
            .await
        {
            Ok(txid) => {
                info!(
                    "Watcher {}: maker payment spend broadcast successfully: {}",
                    id_for_log(&ctx.data.uuid),
                    txid
                );
                Self::change_state(Stopped {
                    result: WatcherResult::MakerPaymentSpent,
                })
            },
            Err(e) => {
                error!(
                    "Watcher {}: failed to broadcast maker payment spend: {}",
                    id_for_log(&ctx.data.uuid),
                    e
                );
                Self::change_state(Stopped {
                    result: WatcherResult::StoppedOnError(format!("Maker payment spend broadcast failed: {}", e)),
                })
            },
        }
    }
}

#[async_trait::async_trait]
impl State for RefundTakerPayment {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> StateResult<Self::Ctx, Self::Result> {
        // Wait until the timelock has actually expired (MTP for UTXO chains).
        let locktime = ctx.taker_locktime();
        // The watcher's refund has no deadline of its own: an undetermined chain time is read again until it is
        // determined, with one WARN (CRD ch.51 §51.6G R100 item 3).
        let mut gate_log = WaitLog::new();
        loop {
            match ctx.taker_coin.can_refund_htlc(locktime).compat().await {
                Ok(coins::CanRefundHtlc::CanRefundNow) => break,
                Ok(coins::CanRefundHtlc::HaveToWait(secs)) => {
                    debug!(
                        "Watcher {}: waiting {}s before refund is possible",
                        id_for_log(&ctx.data.uuid),
                        secs
                    );
                    Timer::sleep(secs as f64).await;
                },
                Err(e) => {
                    if is_undetermined(&e) {
                        gate_log.note(&ctx.data.uuid, ctx.taker_coin.ticker(), Read::Gate, &e);
                    } else {
                        error!("Watcher {}: can_refund_htlc error: {}", ctx.data.uuid, e);
                    }
                    Timer::sleep(30.0).await;
                },
            }
        }

        match ctx
            .taker_coin
            .send_raw_tx_bytes(&ctx.data.taker_payment_refund_preimage)
            .compat()
            .await
        {
            Ok(txid) => {
                info!(
                    "Watcher {}: taker payment refund broadcast successfully: {}",
                    id_for_log(&ctx.data.uuid),
                    txid
                );
                Self::change_state(Stopped {
                    result: WatcherResult::TakerPaymentRefunded,
                })
            },
            Err(e) => {
                error!(
                    "Watcher {}: failed to broadcast taker payment refund: {}",
                    id_for_log(&ctx.data.uuid),
                    e
                );
                Self::change_state(Stopped {
                    result: WatcherResult::StoppedOnError(format!("Taker payment refund broadcast failed: {}", e)),
                })
            },
        }
    }
}

#[async_trait::async_trait]
impl LastState for Stopped {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> Self::Result {
        match &self.result {
            WatcherResult::MakerPaymentSpent => {
                info!(
                    "Watcher {}: completed — maker payment spent",
                    id_for_log(&ctx.data.uuid)
                );
            },
            WatcherResult::TakerPaymentRefunded => {
                info!(
                    "Watcher {}: completed — taker payment refunded",
                    id_for_log(&ctx.data.uuid)
                );
            },
            WatcherResult::CompletedNormally => {
                info!("Watcher {}: swap completed normally", id_for_log(&ctx.data.uuid));
            },
            WatcherResult::StoppedOnError(e) => {
                warn!("Watcher {}: stopped with error: {}", id_for_log(&ctx.data.uuid), e);
            },
        }
        self.result
    }
}

// ── Watcher Lock ─────────────────────────────────────────────────────

/// Prevents duplicate watchers from running for the same swap.
/// Uses the taker fee hash as the deduplication key. The entry holds its expiry; a holder knows the expiry it wrote
/// last, so it renews and removes only its own entry, never the entry of a later holder that took over an expired
/// one.
pub(super) struct SwapWatcherLock {
    swap_ctx: Arc<SwapsContext>,
    fee_hash: Vec<u8>,
    /// The expiry this holder wrote last, in seconds since the epoch.
    expiry: AtomicU64,
}

impl SwapWatcherLock {
    /// Attempt to acquire a watcher lock for the given fee hash.
    /// Returns `None` if a watcher is already running (and not expired) for this swap.
    fn try_lock(swap_ctx: Arc<SwapsContext>, fee_hash: Vec<u8>) -> Option<Self> {
        Self::try_lock_at(swap_ctx, fee_hash, now_ms() / 1000)
    }

    /// [`Self::try_lock`] at `now_sec`.
    fn try_lock_at(swap_ctx: Arc<SwapsContext>, fee_hash: Vec<u8>, now_sec: u64) -> Option<Self> {
        let expiry = now_sec + TAKER_SWAP_WATCHER_ENTRY_TIMEOUT_SECS;
        {
            let mut watchers = swap_ctx.taker_swap_watchers.lock();
            // Prune expired entry if present
            if let Some(&held_until) = watchers.get(&fee_hash) {
                if held_until > now_sec {
                    return None; // still active
                }
                watchers.remove(&fee_hash);
            }
            watchers.insert(fee_hash.clone(), expiry);
        } // lock guard dropped before moving swap_ctx
        Some(SwapWatcherLock {
            swap_ctx,
            fee_hash,
            expiry: AtomicU64::new(expiry),
        })
    }

    /// Moves the expiry of this holder's entry to at least [`TAKER_SWAP_WATCHER_ENTRY_TIMEOUT_SECS`] and at least
    /// twice `pause_secs` from now, the pause the watcher is about to make (CRD ch.51 §51.6G R100 items 3 and 9: the
    /// wait for an undetermined secret may outlast the first expiry). An entry that is not this holder's any more
    /// is left as it is.
    fn renew(&self, pause_secs: f64) { self.renew_at(pause_secs, now_ms() / 1000) }

    /// [`Self::renew`] at `now_sec`.
    fn renew_at(&self, pause_secs: f64, now_sec: u64) {
        let span = TAKER_SWAP_WATCHER_ENTRY_TIMEOUT_SECS.max((2. * pause_secs).ceil() as u64);
        let mut watchers = self.swap_ctx.taker_swap_watchers.lock();
        if let Some(held_until) = watchers.get_mut(&self.fee_hash) {
            if *held_until == self.expiry.load(Ordering::SeqCst) {
                *held_until = now_sec + span;
                self.expiry.store(*held_until, Ordering::SeqCst);
            }
        }
    }
}

impl Drop for SwapWatcherLock {
    fn drop(&mut self) {
        let mut watchers = self.swap_ctx.taker_swap_watchers.lock();
        // Only this holder's own entry is removed.
        if watchers.get(&self.fee_hash) == Some(&self.expiry.load(Ordering::SeqCst)) {
            watchers.remove(&self.fee_hash);
        }
    }
}

// ── Entry Points ─────────────────────────────────────────────────────

/// Build the gossipsub topic for watcher messages of a given coin.
pub fn watcher_topic(coin_ticker: &str) -> String { mm2_p2p::pub_sub_topic(WATCHER_PREFIX, coin_ticker) }

/// Process an incoming watcher gossipsub message.
/// Verifies the message signature, extracts watcher data, and spawns the
/// watcher state machine if both coins are enabled and support watchers.
pub async fn process_watcher_msg(ctx: MmArc, msg: &[u8]) {
    let (watcher_msg, _raw, verified_pubkey) = match mm2_p2p::decode_signed::<SwapWatcherMsg>(msg) {
        Ok(m) => m,
        Err(e) => {
            warn!("Failed to decode watcher message: {:?}", e);
            return;
        },
    };

    match watcher_msg {
        SwapWatcherMsg::TakerSwapWatcherMsg(data) => {
            spawn_taker_swap_watcher(ctx, data, verified_pubkey.to_bytes().to_vec()).await;
        },
    }
}

/// Spawn a watcher state machine for a taker swap.
async fn spawn_taker_swap_watcher(ctx: MmArc, data: TakerSwapWatcherData, verified_pub: Vec<u8>) {
    let uuid = data.uuid;

    // Look up both coins; skip if not enabled
    let taker_coin = match lp_coinfind(&ctx, &data.taker_coin).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            debug!(
                "Watcher {}: taker coin {} not enabled, skipping",
                id_for_log(&uuid),
                data.taker_coin
            );
            return;
        },
        Err(e) => {
            error!("Watcher {}: error finding taker coin: {}", id_for_log(&uuid), e);
            return;
        },
    };

    let maker_coin = match lp_coinfind(&ctx, &data.maker_coin).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            debug!(
                "Watcher {}: maker coin {} not enabled, skipping",
                id_for_log(&uuid),
                data.maker_coin
            );
            return;
        },
        Err(e) => {
            error!("Watcher {}: error finding maker coin: {}", id_for_log(&uuid), e);
            return;
        },
    };

    // Both coins must support watchers
    if !taker_coin.is_supported_by_watchers() || !maker_coin.is_supported_by_watchers() {
        debug!(
            "Watcher {}: coin pair {}/{} not supported by watchers",
            id_for_log(&uuid),
            data.taker_coin,
            data.maker_coin
        );
        return;
    }

    // Acquire lock — only one watcher per swap
    let swap_ctx = match SwapsContext::from_ctx(&ctx) {
        Ok(sc) => sc,
        Err(e) => {
            error!("Watcher {}: SwapsContext error: {}", id_for_log(&uuid), e);
            return;
        },
    };

    let lock = match SwapWatcherLock::try_lock(swap_ctx, data.taker_fee_hash.clone()) {
        Some(l) => l,
        None => {
            debug!("Watcher {}: already being watched, skipping", id_for_log(&uuid));
            return;
        },
    };

    info!(
        "Watcher {}: starting watcher for {}/{} swap",
        id_for_log(&uuid),
        data.taker_coin,
        data.maker_coin
    );

    let machine_ctx = WatcherStateMachineCtx {
        ctx,
        data,
        conf: WatcherConf::default(),
        taker_coin,
        maker_coin,
        verified_pub,
        lock,
    };

    let machine = StateMachine::from_ctx(machine_ctx);
    let result = machine.run(ValidateTakerFee).await;

    info!(
        "Watcher {}: state machine finished with result: {:?}",
        id_for_log(&uuid),
        result
    );
}

// ── Unit Tests ───────────────────────────────────────────────────────

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use common::block_on;
    use std::cell::{Cell, RefCell};

    thread_local! {
        static NOW: Cell<u64> = const { Cell::new(1_000_000) };
        static SLICES: RefCell<Vec<f64>> = const { RefCell::new(Vec::new()) };
    }

    fn test_now() -> u64 { NOW.with(Cell::get) }

    /// A step of a pause that moves the test clock on and is noted.
    fn test_sleep(secs: f64) -> BoxFuture<'static, ()> {
        NOW.with(|now| now.set(now.get() + secs as u64));
        SLICES.with(|slices| slices.borrow_mut().push(secs));
        futures::future::ready(()).boxed()
    }

    const TEST_PACE: SecretWaitPace = SecretWaitPace {
        first_pause_secs: 300.,
        now_secs: test_now,
        sleep: test_sleep,
    };

    fn undetermined_read() -> String {
        coins::swap_evidence::undetermined("the nodes differ", &["node-a.test", "node-b.test"])
    }

    /// What a run of [`wait_for_secret`] on the test clock did.
    struct WaitRun {
        end: SecretWait,
        /// The seconds from the start at each read.
        read_at: Vec<u64>,
        /// The pauses handed to the renewal of the watcher's entry, one per round.
        renewals: Vec<f64>,
        /// The steps in which the pauses were slept.
        slices: Vec<f64>,
        /// The seconds from the start when the wait ended.
        ended_at: u64,
    }

    /// Runs [`wait_for_secret`] on the test clock with `limit_secs` from now. The read answers `answer(n)` on its
    /// call number `n` (from 0); the node is stopping once `stopping(reads so far, seconds from the start)` is true.
    fn run_wait(
        limit_secs: u64,
        stopping: impl Fn(usize, u64) -> bool,
        answer: impl Fn(usize) -> Result<Vec<u8>, String>,
    ) -> WaitRun {
        SLICES.with(|slices| slices.borrow_mut().clear());
        let start = test_now();
        let read_at = RefCell::new(Vec::new());
        let renewals = RefCell::new(Vec::new());
        let end = block_on(wait_for_secret(
            &Uuid::nil(),
            "BTC",
            start + limit_secs,
            &TEST_PACE,
            || stopping(read_at.borrow().len(), test_now() - start),
            |pause| renewals.borrow_mut().push(pause),
            || {
                let n = read_at.borrow().len();
                read_at.borrow_mut().push(test_now() - start);
                futures::future::ready(answer(n))
            },
        ));
        WaitRun {
            end,
            read_at: read_at.into_inner(),
            renewals: renewals.into_inner(),
            slices: SLICES.with(|slices| slices.borrow().clone()),
            ended_at: test_now() - start,
        }
    }

    fn never(_: usize, _: u64) -> bool { false }

    /// CRD ch.51 §51.6G R100 items 3 and 9: the pause between two reads of the secret doubles with each round and
    /// holds at [`SECRET_REREAD_CAP_SECS`].
    #[test]
    fn r100_the_secret_reread_pause_doubles_and_holds_at_the_cap() {
        let pauses: Vec<f64> = (1..=7).map(|round| secret_reread_pause_secs(300., round)).collect();
        assert_eq!(pauses, [300., 600., 1200., 2400., 3600., 3600., 3600.]);
        assert_eq!(SECRET_REREAD_CAP_SECS, 3600.);
        assert_eq!(secret_reread_pause_secs(300., u32::MAX), SECRET_REREAD_CAP_SECS);
        assert_eq!(secret_reread_pause_secs(7200., 1), SECRET_REREAD_CAP_SECS);
    }

    /// The watcher reads an undetermined secret again with doubling pauses, never past its limit, renews its entry
    /// before each pause, and stops at the limit with the last error; the stop text names the read, the kind and the
    /// fix, and no node.
    #[test]
    fn r100_an_undetermined_secret_is_read_again_until_the_limit_and_the_watcher_stops_there() {
        let run = run_wait(10_000, never, |_| Err(undetermined_read()));

        assert_eq!(run.end, SecretWait::AtLimit(undetermined_read()));
        assert_eq!(run.read_at, [0, 300, 900, 2100, 4500, 8100, 10_000]);
        assert_eq!(run.renewals, [300., 600., 1200., 2400., 3600., 1900.]);
        assert!(run.slices.iter().all(|slice| *slice <= 300.), "{:?}", run.slices);

        let text = watcher_secret_limit_text("BTC", &undetermined_read());
        assert!(
            text.contains("the read of the secret from the spend of the taker payment on BTC"),
            "{text}"
        );
        assert!(text.contains("no two nodes agreed"), "{text}");
        assert!(text.contains("`swap_evidence_node`"), "{text}");
        assert!(!text.contains("node-a.test") && !text.contains("node-b.test"), "{text}");
    }

    /// The limit is the taker payment's lock time plus the look-back of a finished swap's claim (30 days).
    #[test]
    fn r100_the_limit_of_the_secret_wait_is_thirty_days_after_the_taker_lock_time() {
        assert_eq!(REOPEN_LOOKBACK_SECS, 30 * 24 * 60 * 60);
        assert_eq!(secret_wait_limit(1_700_007_500), 1_700_007_500 + 30 * 24 * 60 * 60);
        assert_eq!(secret_wait_limit(u64::MAX), u64::MAX);
    }

    /// A secret that becomes readable after some undetermined rounds is used: the watcher goes on to its claim.
    #[test]
    fn r100_a_readable_secret_after_undetermined_rounds_leads_to_the_claim() {
        let run = run_wait(REOPEN_LOOKBACK_SECS, never, |n| match n {
            0..=2 => Err(undetermined_read()),
            _ => Ok(vec![7; 32]),
        });

        assert_eq!(run.end, SecretWait::Read(vec![7; 32]));
        assert_eq!(run.read_at, [0, 300, 900, 2100]);
        assert_eq!(run.renewals, [300., 600., 1200.]);
    }

    /// An error that is not an undetermined read ends the wait at once, as before; a stop of the node seen after a
    /// read ends it without a pause.
    #[test]
    fn r100_another_error_ends_the_secret_wait_at_once_and_a_stop_ends_it() {
        let run = run_wait(
            REOPEN_LOOKBACK_SECS,
            never,
            |_| Err("no secret in the spend".to_owned()),
        );
        assert_eq!(run.end, SecretWait::Failed("no secret in the spend".to_owned()));
        assert_eq!((run.read_at.len(), run.slices.len()), (1, 0));

        let run = run_wait(REOPEN_LOOKBACK_SECS, |reads, _| reads > 1, |_| Err(undetermined_read()));
        assert_eq!(run.end, SecretWait::Stopping);
        assert_eq!(run.read_at, [0, 300]);
        assert_eq!(run.slices, [300.]);
    }

    /// A stop of the node during a long pause ends the wait at the next step of the pause; the rest of the pause is
    /// not slept.
    #[test]
    fn r100_a_stop_during_a_long_pause_ends_the_secret_wait_without_sleeping_it_out() {
        let run = run_wait(
            REOPEN_LOOKBACK_SECS,
            |_, secs| secs >= 1200,
            |_| Err(undetermined_read()),
        );

        assert_eq!(run.end, SecretWait::Stopping);
        assert_eq!(run.read_at, [0, 300, 900]);
        // The third pause is 1200 s; the stop comes after its first step.
        assert_eq!(run.renewals, [300., 600., 1200.]);
        assert_eq!(run.ended_at, 1200);
        assert_eq!(run.slices, [300., 300., 300., 300.]);
    }

    fn test_swaps_ctx() -> Arc<SwapsContext> {
        let ctx = mm2_core::mm_ctx::MmCtxBuilder::default().into_mm_arc();
        SwapsContext::from_ctx(&ctx).unwrap()
    }

    const HOUR: u64 = 3600;

    /// CRD ch.51 §51.6G R100 items 3 and 9: a watcher that is still waiting for the secret after the first expiry
    /// of its entry has renewed it, so a second watcher of the same swap does not start.
    #[test]
    fn r100_a_watcher_still_waiting_after_six_hours_blocks_a_second_watcher() {
        let swaps = test_swaps_ctx();
        let t0 = 1_700_000_000;
        let first = SwapWatcherLock::try_lock_at(swaps.clone(), vec![1], t0).expect("the first watcher starts");
        assert_eq!(TAKER_SWAP_WATCHER_ENTRY_TIMEOUT_SECS, 6 * HOUR);

        // A round of the wait at 5 h with a pause of 1 h.
        first.renew_at(3600., t0 + 5 * HOUR);
        assert!(SwapWatcherLock::try_lock_at(swaps.clone(), vec![1], t0 + 6 * HOUR + 1).is_none());
        assert!(SwapWatcherLock::try_lock_at(swaps.clone(), vec![1], t0 + 11 * HOUR - 1).is_none());

        // A long pause keeps the entry for twice its length.
        first.renew_at(4. * 3600., t0 + 10 * HOUR);
        assert!(SwapWatcherLock::try_lock_at(swaps.clone(), vec![1], t0 + 17 * HOUR).is_none());
        drop(first);
        assert!(SwapWatcherLock::try_lock_at(swaps, vec![1], t0 + 10 * HOUR).is_some());
    }

    /// The drop of an old holder whose entry expired and was taken over removes neither the newer holder's entry
    /// nor renews it.
    #[test]
    fn r100_the_drop_of_an_old_watcher_does_not_remove_a_newer_watchers_entry() {
        let swaps = test_swaps_ctx();
        let t0 = 1_700_000_000;
        let old = SwapWatcherLock::try_lock_at(swaps.clone(), vec![2], t0).expect("the first watcher starts");
        let newer = SwapWatcherLock::try_lock_at(swaps.clone(), vec![2], t0 + 6 * HOUR).expect("the entry expired");
        let newer_expiry = t0 + 12 * HOUR;
        assert_eq!(
            swaps.taker_swap_watchers.lock().get([2u8].as_slice()),
            Some(&newer_expiry)
        );

        old.renew_at(300., t0 + 7 * HOUR);
        assert_eq!(
            swaps.taker_swap_watchers.lock().get([2u8].as_slice()),
            Some(&newer_expiry)
        );
        drop(old);
        assert_eq!(
            swaps.taker_swap_watchers.lock().get([2u8].as_slice()),
            Some(&newer_expiry)
        );
        assert!(SwapWatcherLock::try_lock_at(swaps.clone(), vec![2], t0 + 7 * HOUR).is_none());

        drop(newer);
        assert!(swaps.taker_swap_watchers.lock().get([2u8].as_slice()).is_none());
    }

    #[test]
    fn the_refund_starts_only_on_a_determined_not_spent_at_the_start_time() {
        assert!(refund_may_start(100, 100, true));
        assert!(refund_may_start(101, 100, true));
        assert!(!refund_may_start(99, 100, true), "before the start time");
        assert!(
            !refund_may_start(100, 100, false),
            "the latest search failed or was undetermined"
        );
    }

    #[test]
    fn test_watcher_topic_format() {
        assert_eq!(watcher_topic("BTC"), "swpwtchr/BTC");
        assert_eq!(watcher_topic("KMD"), "swpwtchr/KMD");
        assert_eq!(watcher_topic("ETH"), "swpwtchr/ETH");
    }

    #[test]
    fn test_watcher_data_serialization() {
        let data = TakerSwapWatcherData {
            uuid: Uuid::new_v4(),
            secret_hash: vec![0u8; 20],
            maker_payment_spend_preimage: vec![1u8; 100],
            taker_payment_refund_preimage: vec![2u8; 100],
            swap_started_at: 1700000000,
            lock_duration: 7500,
            taker_coin: "BTC".to_string(),
            taker_fee_hash: vec![3u8; 32],
            taker_payment_hash: vec![4u8; 32],
            taker_coin_start_block: 800000,
            taker_payment_confirmations: 1,
            taker_payment_requires_nota: None,
            maker_coin: "KMD".to_string(),
            maker_pub: vec![5u8; 33],
            maker_payment_hash: vec![6u8; 32],
            maker_coin_start_block: 3000000,
        };

        let msg = SwapWatcherMsg::TakerSwapWatcherMsg(data.clone());
        let serialized = serde_json::to_string(&msg).unwrap();
        let deserialized: SwapWatcherMsg = serde_json::from_str(&serialized).unwrap();

        match deserialized {
            SwapWatcherMsg::TakerSwapWatcherMsg(d) => {
                assert_eq!(d.uuid, data.uuid);
                assert_eq!(d.taker_coin, "BTC");
                assert_eq!(d.maker_coin, "KMD");
                assert_eq!(d.lock_duration, 7500);
            },
        }
    }

    #[test]
    fn test_watcher_conf_defaults() {
        let conf = WatcherConf::default();
        assert_eq!(conf.wait_taker_payment, 60.0);
        assert_eq!(conf.search_interval, 300.0);
        assert!((conf.refund_start_factor - 1.5).abs() < f64::EPSILON);
    }

    #[test]
    fn test_refund_start_time_calculation() {
        // With lock_duration=7500 and refund_factor=1.5:
        // refund_start = 1700000000 + (1.5 * 7500) = 1700000000 + 11250 = 1700011250
        let data = TakerSwapWatcherData {
            uuid: Uuid::nil(),
            secret_hash: vec![],
            maker_payment_spend_preimage: vec![],
            taker_payment_refund_preimage: vec![],
            swap_started_at: 1_700_000_000,
            lock_duration: 7500,
            taker_coin: String::new(),
            taker_fee_hash: vec![],
            taker_payment_hash: vec![],
            taker_coin_start_block: 0,
            taker_payment_confirmations: 1,
            taker_payment_requires_nota: None,
            maker_coin: String::new(),
            maker_pub: vec![],
            maker_payment_hash: vec![],
            maker_coin_start_block: 0,
        };
        let conf = WatcherConf::default();

        // taker_locktime = swap_started_at + lock_duration
        let taker_locktime = data.swap_started_at + data.lock_duration;
        assert_eq!(taker_locktime, 1_700_000_000 + 7500);

        // refund_start_time = swap_started_at + (refund_start_factor * lock_duration)
        let refund_start = data.swap_started_at + (conf.refund_start_factor * data.lock_duration as f64) as u64;
        assert_eq!(refund_start, 1_700_000_000 + 11250);
    }

    /// CRD ch.28 R16a, T4a (a): the watcher message the node sends passes the bounds check.
    #[test]
    fn t4a_a_watcher_message_nests_within_half_the_bound() {
        use common::msgpack_bounds::{check_msgpack_bounds, max_nesting_depth, MAX_PEER_NESTING};

        let msg = SwapWatcherMsg::TakerSwapWatcherMsg(TakerSwapWatcherData {
            uuid: Uuid::new_v4(),
            secret_hash: vec![0u8; 20],
            maker_payment_spend_preimage: vec![1u8; 100],
            taker_payment_refund_preimage: vec![2u8; 100],
            swap_started_at: 1_700_000_000,
            lock_duration: 7500,
            taker_coin: "BTC".to_string(),
            taker_fee_hash: vec![3u8; 32],
            taker_payment_hash: vec![4u8; 32],
            taker_coin_start_block: 800_000,
            taker_payment_confirmations: 1,
            taker_payment_requires_nota: Some(false),
            maker_coin: "KMD".to_string(),
            maker_pub: vec![5u8; 33],
            maker_payment_hash: vec![6u8; 32],
            maker_coin_start_block: 3_000_000,
        });
        let payload = mm2_p2p::encode_message(&msg).unwrap();
        let envelope = mm2_p2p::encode_and_sign(&msg, &[3; 32]).unwrap();
        for (what, encoded) in [("payload", &payload), ("envelope", &envelope)] {
            assert_eq!(check_msgpack_bounds(encoded), Ok(encoded.len()), "{what}");
            let depth = max_nesting_depth(encoded);
            println!("t4a depth SwapWatcherMsg {what}: {depth}");
            assert!(depth <= MAX_PEER_NESTING / 2, "{what}: depth {depth}");
        }
        mm2_p2p::decode_signed::<SwapWatcherMsg>(&envelope).unwrap();
    }
}
