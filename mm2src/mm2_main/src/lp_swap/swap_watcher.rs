/// Swap watcher node — monitors ongoing swaps and can complete or refund them
/// if one party disappears mid-swap.
///
/// A watcher subscribes to the `swpwtchr/<taker_coin>` gossipsub topic. When
/// the taker broadcasts `TakerSwapWatcherData` (after sending taker payment),
/// any watcher node receiving the message can:
///   1. Validate the taker fee on-chain
///   2. Validate the taker payment on-chain
///   3. Wait for the taker payment to be spent (normal completion)
///   4. If spent → extract secret → put it into the claim template and broadcast it
///   5. If timeout → broadcast taker payment refund preimage
///
/// The watcher carries **precomputed** spend/refund transactions so it never
/// needs the taker's private key.
///
/// The node acts as a watcher only with `is_watcher` (CRD ch.09 R22, §9.10B B4). A payload passes the admission of
/// §9.10B B6 before its job runs; the job runs items 1, 2, 4 and 5 of §9.10A with the additions of B7–B9.
use crate::mm2::lp_network::{broadcast_p2p_msg, subscribe_to_topic};
use crate::mm2::lp_swap::evidence_wait::{clock_secs, doubling_pause_secs, watcher_secret_limit_text, Read, WaitLog,
                                         SECRET_REREAD_CAP_SECS};
use crate::mm2::lp_swap::taker_swap::{spend_secret, REOPEN_LOOKBACK_SECS};
use crate::mm2::lp_swap::{lock_ignoring_poison, tx_helper_topic, SavedSwap, SavedSwapIo, SwapsContext};
use coins::swap_evidence::is_undetermined;
use coins::{lp_coinfind, CanRefundHtlc, MmCoinEnum, WatcherAnswer, WatcherSearchCursor,
            WatcherSearchForSwapTxSpendInput, WatcherSearchMakerPaymentSpendInput, WatcherSpend, WatcherSpendSearch,
            WatcherTxIndex, WatcherTxIndexGap, WatcherValidatePaymentInput, WatcherValidateTakerFeeInput};
use common::executor::{spawn, Timer};
use common::log::{debug, error, id_for_log, info, warn};
use common::state_machine::prelude::*;
use futures::channel::oneshot;
use futures::compat::Future01CompatExt;
use futures::future::{select, BoxFuture, Either};
use futures::FutureExt;
use mm2_core::mm_ctx::MmArc;
use mm2_p2p::TopicPrefix;
use parking_lot::Mutex as PaMutex;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use uuid::Uuid;

// ── Constants ────────────────────────────────────────────────────────

/// Gossipsub topic prefix for watcher messages.
pub const WATCHER_PREFIX: TopicPrefix = "swpwtchr";

/// The interval at which a taker publishes its watcher payload again while it waits for the spend of its payment, in
/// seconds (CRD ch.09 §9.10B B10, plan D1 (b)): 600 seconds, since watcher jobs are kept over a restart (B12).
pub const TAKER_WATCHER_REPEAT_SECS: f64 = 600.0;

/// A stored watcher job is deleted this many seconds after it ended (CRD ch.09 §9.10B B12): 7 days.
const STORED_JOB_KEEP_SECS: u64 = 7 * 24 * 3600;

/// The sweep of the stored watcher jobs runs at the watcher's start and then once in this many seconds (24 hours).
const STORED_JOB_SWEEP_SECS: u64 = 24 * 3600;

/// A failed read of the stored watcher jobs is logged at WARN at most once in this many seconds; every failed read at
/// the admission also gets a DEBUG line.
const STORE_READ_WARN_INTERVAL_SECS: u64 = 3600;

/// Maximum number of retries when validating the taker fee.
const TAKER_FEE_VALIDATION_ATTEMPTS: u32 = 6;

/// Delay between taker fee validation retries (seconds).
const TAKER_FEE_VALIDATION_RETRY_SECS: f64 = 10.0;

/// Default seconds to wait for taker payment to appear on-chain.
const WAIT_TAKER_PAYMENT_DEFAULT_SECS: f64 = 60.0;

/// Default factor of the lock duration until which the watcher waits for the taker's own claim of the maker payment
/// (CRD ch.09 §9.10A items 2.4 and 8): 1.0, the taker lock time.
const WAIT_MAKER_PAYMENT_SPEND_FACTOR_DEFAULT: f64 = 1.0;

/// Default poll interval when searching for taker payment spend (seconds).
const SEARCH_INTERVAL_DEFAULT_SECS: f64 = 300.0;

/// Default factor of the lock duration at which the refund starts: the refund start is the taker lock time plus
/// (`refund_start_factor` − 1) times the lock duration, made longer by the job's delay share and never later than the
/// refund deadline (CRD ch.09 §9.10B, status note of 2026-12-27 on the two deadlines).
const REFUND_START_FACTOR: f64 = 1.5;

/// The largest delay share a job draws, in hundredths of a percent: 10 percent (CRD ch.09 §9.10B, status note of
/// 2026-12-27 on the two deadlines). A share is drawn uniformly from 0 to this, once per job.
pub(crate) const MAX_DELAY_SHARE: u16 = 1000;

/// The unit of a delay share: a share of `s` makes a wait of `w` seconds `w * s / DELAY_SHARE_UNIT` seconds longer.
const DELAY_SHARE_UNIT: u64 = 10_000;

/// The margin of a coin is this many average block times of its entry (status note of 2026-12-27 on the two
/// deadlines).
const MARGIN_BLOCK_TIMES: f64 = 3.0;

/// The smallest margin of a coin, in seconds.
const MIN_MARGIN_SECS: u64 = 60;

/// The margin of a coin whose entry gives no average block time (no `avg_blocktime`, or one that is not a positive
/// finite number), in seconds.
const MARGIN_WITHOUT_BLOCK_TIME_SECS: u64 = 600;

/// From the refund deadline on, a pause of the waits that follow the taker payment is at most the smaller of the two
/// coins' margins divided by this.
const DEADLINE_POLL_MARGIN_PARTS: f64 = 3.0;

/// The shortest pause of the waits that follow the taker payment from the refund deadline on, in seconds.
const MIN_DEADLINE_POLL_SECS: f64 = 1.0;

/// The poll interval of the taker-payment check (CRD ch.09 §9.10A item 1.2, §9.10B B7): a payment that is not found,
/// not confirmed or not readable is looked at again after this many seconds.
const PAYMENT_CHECK_POLL_SECS: f64 = 15.0;

/// The taker-payment check gives up at the swap start plus this fraction of the lock duration (CRD ch.09 §9.10A item
/// 1.2, §9.10B B3): four fifths.
const PAYMENT_CHECK_LIMIT_NUMERATOR: u64 = 4;
const PAYMENT_CHECK_LIMIT_DENOMINATOR: u64 = 5;

/// The pause after a refundability check that failed (CRD ch.09 §9.10A item 5), in seconds.
const REFUND_GATE_RETRY_SECS: f64 = 30.0;

/// The length of the fee field a payload must carry (CRD ch.09 R6a, §9.10B B6).
const FEE_FIELD_LEN: usize = 32;

/// The lock durations a release build admits (CRD ch.09 §9.10A item 16, §9.10B B6): the standard payment lock
/// duration and its fourfold and tenfold multiples, in seconds.
const RELEASE_LOCK_DURATIONS: [u64; 3] = [7_800, 31_200, 78_000];

/// Whether this build admits any lock duration: test builds and the `custom-swap-locktime` feature, which the docker
/// and lab runs use with short lock durations and which is never on in a release build.
const ANY_LOCK_DURATION: bool = cfg!(any(test, feature = "custom-swap-locktime"));

/// The admission refuses a payload whose swap start lies more than this many seconds ahead of the node's clock (CRD
/// ch.09 §9.10B B6, the step after the lock duration): a start far ahead would move every deadline of the job.
const MAX_START_SKEW_SECS: u64 = 600;

/// At most this many fee checks run at once (plan D6): only a passed fee check ties a publishing key to a real fee.
const MAX_RUNNING_FEE_CHECKS: usize = 64;

/// At most this many admitted payloads wait for a fee-check slot (plan D6); a payload beyond that is dropped.
const MAX_QUEUED_FEE_CHECKS: usize = 256;

/// At most this many jobs per publishing key, counted once their fee check passed (plan D6): the open swaps of one
/// busy taker on one coin.
const MAX_JOBS_PER_KEY: usize = 64;

/// At most this many jobs in total, counted once their fee check passed (plan D6).
const MAX_JOBS_TOTAL: usize = 512;

/// A drop over one limit is logged at most once in this many seconds (plan D6), with the count of the drops since the
/// last line.
const DROP_LOG_INTERVAL_SECS: u64 = 60;

/// A payload refused because a coin's daemon keeps no transaction index is logged at most once per coin in this many
/// seconds (CRD ch.09 §9.10B, status note of 2026-12-22).
const TX_INDEX_REFUSAL_LOG_INTERVAL_SECS: u64 = 3600;

/// At most this many payloads per coin wait for, or run, the transaction-index detection of that coin; a payload
/// beyond that is refused at that step. The detection can take hundreds of daemon calls; a taker repeats its payload,
/// so a refused copy is picked up from a later one once the answer is cached.
const MAX_TX_INDEX_WAITERS: usize = 16;

/// The shortest `search_interval` the watcher uses, in seconds: a smaller setting would search back to back.
const MIN_SEARCH_INTERVAL_SECS: f64 = 1.0;

/// The shortest wait the watcher uses, in seconds: a negative setting does not make a wait negative.
const MIN_WAIT_SECS: f64 = 0.0;

/// The longest step in which the job's end is waited for, in seconds; the clock is read after each step.
const JOB_END_STEP_SECS: f64 = 3600.0;

/// The longest pause of a wait that backs off from the maker payment's lock time on, in seconds, before the job's
/// delay share makes it longer (CRD ch.09 §9.10B, status note of 2026-12-30): one hour, as between two reads of the
/// secret.
const BACK_OFF_CAP_SECS: f64 = SECRET_REREAD_CAP_SECS;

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
    /// Position 17 (CRD ch.09 §9.10B, the second status note of 2026-12-23): the maker's HTLC public key on the taker
    /// coin, the claiming side of the taker payment. A Reloaded taker always writes it; a payload of 16 positions (a
    /// reference taker) and a nil at this position decode as absent, and then `maker_pub` serves both coins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maker_taker_coin_pub: Option<Vec<u8>>,
}

impl TakerSwapWatcherData {
    fn taker_locktime(&self) -> u64 { self.swap_started_at.saturating_add(self.lock_duration) }

    /// The maker's key wherever the taker-coin HTLC is built or checked: position 17 when the payload carries it, and
    /// otherwise position 14, which then serves both coins (CRD ch.09 §9.10B, the second status note of 2026-12-23).
    fn maker_taker_coin_key(&self) -> &[u8] { self.maker_taker_coin_pub.as_deref().unwrap_or(&self.maker_pub) }

    /// The bound of the job's run before it has read the maker payment's lock time (CRD ch.09 §9.10B B9): the taker
    /// lock time plus 30 days. Once the job has read that lock time, [`JobTiming::job_end`] replaces it.
    fn provisional_job_end(&self) -> u64 { secret_wait_limit(self.taker_locktime()) }

    /// The key of the job of this payload, signed by `publisher` (CRD ch.09 §9.10B B6).
    fn job_key(&self, publisher: &[u8]) -> JobKey {
        (
            self.taker_fee_hash.clone(),
            publisher.to_vec(),
            self.taker_payment_hash.clone(),
        )
    }
}

// ── Node switches (CRD ch.09 R22, §9.10B B4) ─────────────────────────

/// The top-level `MM2.json` boolean `is_watcher` (default `false`): the node decodes watcher messages, admits payloads
/// and runs jobs, and subscribes to the watcher topic of each coin that opts in.
pub fn is_watcher(ctx: &MmArc) -> bool { ctx.conf["is_watcher"].as_bool().unwrap_or(false) }

/// The top-level `MM2.json` boolean `use_watchers` (default `true`): the node, as a taker, publishes watcher payloads
/// for the swaps whose two coins opt in (CRD ch.09 R16, §9.10B B4). Off, the taker builds no template, publishes nothing
/// and records no `WatcherMessageSent`.
pub fn use_watchers(ctx: &MmArc) -> bool { ctx.conf["use_watchers"].as_bool().unwrap_or(true) }

// ── Watcher Configuration ────────────────────────────────────────────

/// The watcher's timing settings, the `MM2.json` object `watcher_conf` (CRD ch.09 §9.10A item 8, §9.10B B4). A
/// missing member takes its default and unknown members are ignored; a member of the wrong type replaces the whole
/// object with the defaults ([`WatcherConf::from_node_conf`]). It is read when a job starts and applies to that job.
/// `wait_taker_payment` is at least [`MIN_WAIT_SECS`] and `search_interval` at least [`MIN_SEARCH_INTERVAL_SECS`]; a
/// smaller setting takes that floor.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct WatcherConf {
    /// Seconds the job waits once before its first check of the taker payment.
    #[serde(default = "default_wait_taker_payment")]
    pub wait_taker_payment: f64,
    /// The factor of the lock duration until which the job waits for the taker's own claim of the maker payment.
    #[serde(default = "default_wait_maker_payment_spend_factor")]
    pub wait_maker_payment_spend_factor: f64,
    /// The factor of the lock duration at which the refund starts.
    #[serde(default = "default_refund_start_factor")]
    pub refund_start_factor: f64,
    /// Seconds between two searches for a spend.
    #[serde(default = "default_search_interval")]
    pub search_interval: f64,
}

impl Default for WatcherConf {
    fn default() -> Self {
        WatcherConf {
            wait_taker_payment: WAIT_TAKER_PAYMENT_DEFAULT_SECS,
            wait_maker_payment_spend_factor: WAIT_MAKER_PAYMENT_SPEND_FACTOR_DEFAULT,
            refund_start_factor: REFUND_START_FACTOR,
            search_interval: SEARCH_INTERVAL_DEFAULT_SECS,
        }
    }
}

impl WatcherConf {
    /// The `watcher_conf` member of the node's configuration `conf`: the defaults when it is absent, and when any of
    /// its members has the wrong type (or the member is no object); the waits take their floors.
    pub fn from_node_conf(conf: &Json) -> WatcherConf {
        let read: WatcherConf = match conf.get("watcher_conf") {
            None => WatcherConf::default(),
            Some(value) => serde_json::from_value(value.clone()).unwrap_or_default(),
        };
        WatcherConf {
            wait_taker_payment: read.wait_taker_payment.max(MIN_WAIT_SECS),
            search_interval: read.search_interval.max(MIN_SEARCH_INTERVAL_SECS),
            ..read
        }
    }
}

fn default_wait_taker_payment() -> f64 { WAIT_TAKER_PAYMENT_DEFAULT_SECS }
fn default_wait_maker_payment_spend_factor() -> f64 { WAIT_MAKER_PAYMENT_SPEND_FACTOR_DEFAULT }
fn default_search_interval() -> f64 { SEARCH_INTERVAL_DEFAULT_SECS }
fn default_refund_start_factor() -> f64 { REFUND_START_FACTOR }

/// `factor` times `lock_duration`, in whole seconds; 0 for a factor that is not positive.
fn factor_secs(factor: f64, lock_duration: u64) -> u64 { (factor * lock_duration as f64) as u64 }

/// `start` plus `factor` times `lock_duration`, in seconds.
#[cfg(test)]
fn start_plus_factor(start: u64, factor: f64, lock_duration: u64) -> u64 {
    start.saturating_add(factor_secs(factor, lock_duration))
}

/// The end of a wait of `length` seconds that begins at `begin`, made longer by the delay share `share` (hundredths of
/// a percent): `begin + length + length * share / 10000`, in whole seconds, saturating (CRD ch.09 §9.10B, status note of
/// 2026-12-27 on the two deadlines). A share of 0 gives the end without the delay.
fn delayed_end(begin: u64, length: u64, share: u16) -> u64 {
    begin
        .saturating_add(length)
        .saturating_add(length.saturating_mul(u64::from(share)) / DELAY_SHARE_UNIT)
}

/// The margin of a coin from its entry `entry` in the coins configuration, in seconds (status note of 2026-12-27 on the
/// two deadlines): 3 times its `avg_blocktime` (seconds, possibly fractional), rounded up and at least
/// [`MIN_MARGIN_SECS`]; [`MARGIN_WITHOUT_BLOCK_TIME_SECS`] when the entry has no `avg_blocktime` or one that is not a
/// positive finite number.
fn coin_margin_secs(entry: &Json) -> u64 {
    let block_time = entry
        .get("avg_blocktime")
        .and_then(Json::as_f64)
        .filter(|secs| secs.is_finite() && *secs > 0.);
    match block_time {
        Some(secs) => ((MARGIN_BLOCK_TIMES * secs).ceil() as u64).max(MIN_MARGIN_SECS),
        None => MARGIN_WITHOUT_BLOCK_TIME_SECS,
    }
}

// ── What a job uses of a coin and of the node ────────────────────────

/// How a search found the output of a payment (CRD ch.09 §9.10B B3), with the transactions as bytes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Spend {
    NotSpent,
    NotYet(String),
    Claimed(Vec<u8>),
    Refunded(Vec<u8>),
    Refused(String),
    Undetermined(String),
}

/// One answer of a spend search, with the position the next search of the same job passes back.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SpendSearch {
    pub(crate) spend: Spend,
    pub(crate) cursor: Option<WatcherSearchCursor>,
}

impl From<WatcherSpendSearch> for SpendSearch {
    fn from(search: WatcherSpendSearch) -> Self {
        let spend = match search.spend {
            WatcherSpend::NotSpent => Spend::NotSpent,
            WatcherSpend::NotYet(e) => Spend::NotYet(e),
            WatcherSpend::Claimed(tx) => Spend::Claimed(tx.tx_hex()),
            WatcherSpend::Refunded(tx) => Spend::Refunded(tx.tx_hex()),
            WatcherSpend::Refused(e) => Spend::Refused(e),
            WatcherSpend::Undetermined(e) => Spend::Undetermined(e),
        };
        SpendSearch {
            spend,
            cursor: search.cursor,
        }
    }
}

/// One coin as a watcher's admission and job use it. Each call is one attempt (the coin methods of CRD ch.09 §9.10B
/// B3); the job owns the retries, waits and deadlines.
#[async_trait::async_trait]
pub(crate) trait WatcherCoin: Send + Sync {
    fn coin_ticker(&self) -> &str;
    /// Whether the coin opts in to watchers (CRD ch.09 R16).
    fn opts_in(&self) -> bool;
    async fn tx_index(&self) -> WatcherTxIndex;
    async fn validate_taker_fee(&self, input: WatcherValidateTakerFeeInput) -> Result<WatcherAnswer<()>, String>;
    /// On a pass, the payment as the check returned it.
    async fn validate_taker_payment(
        &self,
        input: WatcherValidatePaymentInput,
    ) -> Result<WatcherAnswer<Vec<u8>>, String>;
    async fn search_taker_payment_spend(
        &self,
        input: WatcherSearchForSwapTxSpendInput<'_>,
    ) -> Result<SpendSearch, String>;
    async fn fetch_maker_payment(&self, maker_payment_hash: [u8; 32]) -> Result<WatcherAnswer<Vec<u8>>, String>;
    /// The taker payment by its identifier, for a job resumed after its payment check (CRD ch.09 §9.10B B12).
    async fn fetch_taker_payment(&self, taker_payment_hash: [u8; 32]) -> Result<WatcherAnswer<Vec<u8>>, String>;
    async fn search_maker_payment_spend(
        &self,
        input: WatcherSearchMakerPaymentSpendInput<'_>,
    ) -> Result<SpendSearch, String>;
    /// The secret of the claim `spend`, checked against `secret_hash`.
    async fn spend_secret(&self, secret_hash: &[u8], spend: &[u8]) -> Result<Vec<u8>, String>;
    fn insert_secret(&self, claim_template: &[u8], secret: &[u8; 32]) -> Result<Vec<u8>, String>;
    /// The redeem script of the maker payment's HTLC: the second push of the claim template's first scriptSig.
    fn claim_redeem_script(&self, claim_template: &[u8]) -> Result<Vec<u8>, String>;
    /// The lock time in the script of the maker payment that the claim template spends, in seconds since the epoch
    /// (CRD ch.09 §9.10B, status note of 2026-12-27 on the two deadlines).
    fn claim_lock_time(&self, claim_template: &[u8]) -> Result<u64, String>;
    async fn can_refund(&self, locktime: u64) -> Result<CanRefundHtlc, String>;
    async fn send_raw(&self, tx: &[u8]) -> Result<String, String>;
    /// Whether `tx` has `confirmations` (notarized when `requires_nota`) now.
    async fn is_final(&self, tx: &[u8], confirmations: u64, requires_nota: bool) -> bool;
    /// The coin's own confirmation settings, for a transaction of the maker coin, of which the payload carries none.
    fn own_confirmations(&self) -> (u64, bool);
    /// The identifier of the transaction `tx`, or `None` when the coin cannot read it.
    fn tx_id(&self, tx: &[u8]) -> Option<Vec<u8>>;
}

#[async_trait::async_trait]
impl WatcherCoin for MmCoinEnum {
    fn coin_ticker(&self) -> &str { (**self).ticker() }

    fn opts_in(&self) -> bool { (**self).is_supported_by_watchers() }

    async fn tx_index(&self) -> WatcherTxIndex { (**self).watcher_tx_index().await }

    async fn validate_taker_fee(&self, input: WatcherValidateTakerFeeInput) -> Result<WatcherAnswer<()>, String> {
        (**self).watcher_validate_taker_fee(input).compat().await
    }

    async fn validate_taker_payment(
        &self,
        input: WatcherValidatePaymentInput,
    ) -> Result<WatcherAnswer<Vec<u8>>, String> {
        let answer = (**self).watcher_validate_taker_payment(input).compat().await?;
        Ok(match answer {
            WatcherAnswer::Passed(tx) => WatcherAnswer::Passed(tx.tx_hex()),
            WatcherAnswer::NotYet(e) => WatcherAnswer::NotYet(e),
            WatcherAnswer::Refused(e) => WatcherAnswer::Refused(e),
            WatcherAnswer::Undetermined(e) => WatcherAnswer::Undetermined(e),
        })
    }

    async fn search_taker_payment_spend(
        &self,
        input: WatcherSearchForSwapTxSpendInput<'_>,
    ) -> Result<SpendSearch, String> {
        (**self)
            .watcher_search_for_swap_tx_spend(input)
            .await
            .map(SpendSearch::from)
    }

    async fn fetch_maker_payment(&self, maker_payment_hash: [u8; 32]) -> Result<WatcherAnswer<Vec<u8>>, String> {
        let answer = (**self).watcher_fetch_maker_payment(maker_payment_hash).await?;
        Ok(match answer {
            WatcherAnswer::Passed(tx) => WatcherAnswer::Passed(tx.tx_hex()),
            WatcherAnswer::NotYet(e) => WatcherAnswer::NotYet(e),
            WatcherAnswer::Refused(e) => WatcherAnswer::Refused(e),
            WatcherAnswer::Undetermined(e) => WatcherAnswer::Undetermined(e),
        })
    }

    async fn fetch_taker_payment(&self, taker_payment_hash: [u8; 32]) -> Result<WatcherAnswer<Vec<u8>>, String> {
        // The coin's fetch of a transaction by its identifier, which the maker payment's fetch uses too.
        WatcherCoin::fetch_maker_payment(self, taker_payment_hash).await
    }

    async fn search_maker_payment_spend(
        &self,
        input: WatcherSearchMakerPaymentSpendInput<'_>,
    ) -> Result<SpendSearch, String> {
        (**self)
            .watcher_search_for_maker_payment_spend(input)
            .await
            .map(SpendSearch::from)
    }

    async fn spend_secret(&self, secret_hash: &[u8], spend: &[u8]) -> Result<Vec<u8>, String> {
        spend_secret(self, secret_hash, spend).await
    }

    fn insert_secret(&self, claim_template: &[u8], secret: &[u8; 32]) -> Result<Vec<u8>, String> {
        (**self).watcher_insert_secret_into_claim(claim_template, secret)
    }

    fn claim_redeem_script(&self, claim_template: &[u8]) -> Result<Vec<u8>, String> {
        // The parser the coin's insertion of the secret uses (UTXO templates, CRD ch.09 §9.10A item 3.3).
        coins::utxo::utxo_common::watcher_claim_redeem_script(claim_template)
    }

    fn claim_lock_time(&self, claim_template: &[u8]) -> Result<u64, String> {
        // The lock-time push of the redeem script that the claim template carries (UTXO templates).
        let redeem_script = coins::utxo::utxo_common::watcher_claim_redeem_script(claim_template)?;
        coins::utxo::utxo_common::watcher_redeem_script_lock_time(&redeem_script).map(u64::from)
    }

    async fn can_refund(&self, locktime: u64) -> Result<CanRefundHtlc, String> {
        (**self).can_refund_htlc(locktime).compat().await
    }

    async fn send_raw(&self, tx: &[u8]) -> Result<String, String> { (**self).send_raw_tx_bytes(tx).compat().await }

    async fn is_final(&self, tx: &[u8], confirmations: u64, requires_nota: bool) -> bool {
        // One look: the wait ends at once and answers whether the count is reached now. The deadline is a second
        // ahead, so that a second ticking over before the coin reads the clock still leaves one look at the chain.
        (**self)
            .wait_for_confirmations(tx, confirmations, requires_nota, clock_secs() + 1, 1)
            .compat()
            .await
            .is_ok()
    }

    fn own_confirmations(&self) -> (u64, bool) { ((**self).required_confirmations(), (**self).requires_notarization()) }

    fn tx_id(&self, tx: &[u8]) -> Option<Vec<u8>> { (**self).tx_enum_from_bytes(tx).ok().map(|tx| tx.tx_hash().0) }
}

/// Whether `found` is the transaction `ours` on `coin`: the same identifier, or the same bytes when the coin cannot
/// read either.
fn same_tx(coin: &dyn WatcherCoin, ours: &[u8], found: &[u8]) -> bool {
    match (coin.tx_id(ours), coin.tx_id(found)) {
        (Some(ours), Some(found)) => ours == found,
        _ => ours == found,
    }
}

/// What a watcher's admission and job use of the node: its clock, its coins, its own swaps and its transport.
#[async_trait::async_trait]
pub(crate) trait WatcherEnv: Send + Sync {
    /// Seconds since the epoch.
    fn now(&self) -> u64;
    fn sleep(&self, secs: f64) -> BoxFuture<'static, ()>;
    /// Resolves once [`WatcherEnv::now`] has reached `until`.
    fn sleep_until(&self, until: u64) -> BoxFuture<'static, ()>;
    fn is_stopping(&self) -> bool;
    /// Whether the admission takes any lock duration ([`ANY_LOCK_DURATION`] on the node).
    fn any_lock_duration(&self) -> bool;
    /// The node's `watcher_conf`, read now.
    fn watcher_conf(&self) -> WatcherConf;
    /// A new job's delay share, drawn uniformly from 0 to [`MAX_DELAY_SHARE`] hundredths of a percent (CRD ch.09
    /// §9.10B, status note of 2026-12-27 on the two deadlines).
    fn draw_delay_share(&self) -> u16;
    /// The entry of the coin `ticker` in the node's coins configuration; `Json::Null` when it has none.
    fn coin_entry(&self, ticker: &str) -> Json;
    /// The raw public key of the active network's DEX fee address.
    fn fee_addr(&self) -> Result<Vec<u8>, String>;
    /// Whether the swap `uuid` is one of the node's own swaps.
    async fn is_own_swap(&self, uuid: &Uuid) -> Result<bool, String>;
    /// The enabled coin `ticker`.
    async fn find_coin(&self, ticker: &str) -> Result<Option<Arc<dyn WatcherCoin>>, String>;
    /// Publishes `tx` on the transaction-helper topic of `ticker`, signed with the node key (CRD ch.09 R24 item 5,
    /// §9.10A item 19).
    fn publish_tx_helper(&self, ticker: &str, tx: &[u8]);
    /// The store of the watcher jobs kept over a restart (CRD ch.09 §9.10B B12): a file of its own in the wallet's
    /// database directory on a native build; `None` in the browser build, which keeps jobs in memory only (plan D8
    /// (a)), on a node without a swap database, and when that file cannot be opened (the jobs then stay in memory).
    fn store(&self) -> Option<Arc<dyn WatcherStore>>;
}

// ── Jobs kept over a restart (CRD ch.09 §9.10B B12) ──────────────────

/// The furthest check a stored job passed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StoredCheck {
    /// The fee check: the job resumes at the payment check.
    Fee,
    /// The payment check: the job resumes in the wait for the spend of the taker payment.
    Payment,
}

impl StoredCheck {
    /// The value of the check in the store.
    // The browser build keeps no store (plan D8 (a)).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn code(self) -> i64 {
        match self {
            StoredCheck::Fee => 1,
            StoredCheck::Payment => 2,
        }
    }

    /// The check of a stored value; `None` for a value this build does not write.
    // The browser build keeps no store (plan D8 (a)).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn from_code(code: i64) -> Option<StoredCheck> {
        match code {
            1 => Some(StoredCheck::Fee),
            2 => Some(StoredCheck::Payment),
            _ => None,
        }
    }
}

/// How a stored job ended, as a kind only: the text of an error is not stored, since it can carry a coin's text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StoredOutcome {
    ClaimedByWatcher,
    RefundedByWatcher,
    ClaimedByTaker,
    RefundedByTaker,
    StoppedOnError,
}

impl StoredOutcome {
    /// The kind of the outcome `result`.
    fn of(result: &WatcherResult) -> StoredOutcome {
        match result {
            WatcherResult::ClaimedByWatcher => StoredOutcome::ClaimedByWatcher,
            WatcherResult::RefundedByWatcher => StoredOutcome::RefundedByWatcher,
            WatcherResult::ClaimedByTaker => StoredOutcome::ClaimedByTaker,
            WatcherResult::RefundedByTaker => StoredOutcome::RefundedByTaker,
            WatcherResult::StoppedOnError(_) => StoredOutcome::StoppedOnError,
        }
    }

    /// The value of the outcome in the store.
    // The browser build keeps no store (plan D8 (a)).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn code(self) -> i64 {
        match self {
            StoredOutcome::ClaimedByWatcher => 1,
            StoredOutcome::RefundedByWatcher => 2,
            StoredOutcome::ClaimedByTaker => 3,
            StoredOutcome::RefundedByTaker => 4,
            StoredOutcome::StoppedOnError => 5,
        }
    }

    /// The outcome of a stored value; `None` for a value this build does not write.
    // The browser build keeps no store (plan D8 (a)).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn from_code(code: i64) -> Option<StoredOutcome> {
        match code {
            1 => Some(StoredOutcome::ClaimedByWatcher),
            2 => Some(StoredOutcome::RefundedByWatcher),
            3 => Some(StoredOutcome::ClaimedByTaker),
            4 => Some(StoredOutcome::RefundedByTaker),
            5 => Some(StoredOutcome::StoppedOnError),
            _ => None,
        }
    }
}

/// One stored watcher job (CRD ch.09 §9.10B B12): what a restart needs to resume it, and what a later view of the jobs
/// lists. It holds the payload with its templates, never a secret. It has no `Debug`, so that no log line or assert
/// message prints its bytes.
#[derive(Clone, PartialEq)]
pub(crate) struct StoredJob {
    /// The job's key: the fee identifier, the publishing key and the taker-payment identifier.
    pub(crate) key: JobKey,
    pub(crate) swap_id: Uuid,
    pub(crate) taker_coin: String,
    pub(crate) maker_coin: String,
    /// The payload as it was received and decoded, encoded again: every position it carried, the 17th included.
    pub(crate) payload: Vec<u8>,
    /// The furthest check the job passed.
    pub(crate) check: StoredCheck,
    /// The job's end (B9), in seconds since the epoch.
    pub(crate) job_end: u64,
    /// When the job ended, with its outcome; `None` while it has not ended.
    pub(crate) ended: Option<(u64, StoredOutcome)>,
    /// The identifier of the watcher's own claim or refund once the coin accepted it.
    pub(crate) own_tx_id: Option<Vec<u8>>,
    /// The job's delay share, in hundredths of a percent (CRD ch.09 §9.10B, status note of 2026-12-27 on the two
    /// deadlines); `None` for a job stored before the share was kept, which runs with no delay.
    pub(crate) delay_share: Option<u16>,
}

/// A stored job that has not ended and cannot be read: a value this build does not write. It is ended by its key with
/// the error outcome, when its key reads.
pub(crate) struct UnreadableJob {
    pub(crate) key: Option<JobKey>,
    /// Why the row cannot be read; it names the column, never a value.
    pub(crate) reason: String,
}

/// The store of the watcher jobs kept over a restart (CRD ch.09 §9.10B B12). Each method is one attempt; the caller
/// decides what a failure means.
pub(crate) trait WatcherStore: Send + Sync {
    /// Stores a job whose fee check has passed.
    fn insert(&self, job: &StoredJob) -> Result<(), String>;
    /// Records that the job of `key` passed `check`.
    fn set_check(&self, key: &JobKey, check: StoredCheck) -> Result<(), String>;
    /// Records the identifier of the watcher's own claim or refund of the job of `key`.
    fn set_own_tx(&self, key: &JobKey, tx_id: &[u8]) -> Result<(), String>;
    /// Records the job's end (B9) of the job of `key`: a resumed row stored with an earlier end gets the end its job
    /// runs to.
    fn set_job_end(&self, key: &JobKey, job_end: u64) -> Result<(), String>;
    /// Records the end of the job of `key` at `ended_at` with `outcome`, unless the job has ended already: the first
    /// recorded end is kept.
    fn set_ended(&self, key: &JobKey, ended_at: u64, outcome: StoredOutcome) -> Result<(), String>;
    /// Whether a job of `key` is stored, ended or not.
    fn contains(&self, key: &JobKey) -> Result<bool, String>;
    /// The stored jobs that have not ended, each read on its own: a row that cannot be read does not keep the others
    /// from being read.
    fn not_ended(&self) -> Result<Vec<Result<StoredJob, UnreadableJob>>, String>;
    /// Deletes the jobs that ended before `before`; returns how many.
    fn delete_ended_before(&self, before: u64) -> Result<usize, String>;
}

/// The node as a watcher sees it.
struct NodeEnv {
    ctx: MmArc,
}

#[async_trait::async_trait]
impl WatcherEnv for NodeEnv {
    fn now(&self) -> u64 { clock_secs() }

    // A negative setting does not make a pause negative.
    fn sleep(&self, secs: f64) -> BoxFuture<'static, ()> { Timer::sleep(secs.max(0.)).boxed() }

    fn sleep_until(&self, until: u64) -> BoxFuture<'static, ()> {
        async move {
            loop {
                let now = clock_secs();
                if now >= until {
                    return;
                }
                Timer::sleep(((until - now) as f64).min(JOB_END_STEP_SECS)).await;
            }
        }
        .boxed()
    }

    fn is_stopping(&self) -> bool { self.ctx.is_stopping() }

    fn any_lock_duration(&self) -> bool { ANY_LOCK_DURATION }

    fn watcher_conf(&self) -> WatcherConf { WatcherConf::from_node_conf(&self.ctx.conf) }

    fn draw_delay_share(&self) -> u16 {
        use rand::Rng;
        rand::thread_rng().gen_range(0..=MAX_DELAY_SHARE)
    }

    fn coin_entry(&self, ticker: &str) -> Json { coins::coin_conf(&self.ctx, ticker) }

    fn fee_addr(&self) -> Result<Vec<u8>, String> {
        // The DEX fee address of the active network (CRD ch.16 R14, ch.08 R16), which the coin does not know.
        mm2_net_config::net_config_for(self.ctx.netid())
            .map(|config| config.dex_fee_addr_raw_pubkey().to_vec())
            .ok_or_else(|| format!("no network configuration for netid {}", self.ctx.netid()))
    }

    async fn is_own_swap(&self, uuid: &Uuid) -> Result<bool, String> {
        let swap_ctx = SwapsContext::from_ctx(&self.ctx)?;
        if lock_ignoring_poison(&swap_ctx.running_swaps).contains_key(uuid) {
            return Ok(true);
        }
        SavedSwap::load_my_swap_from_db(&self.ctx, *uuid)
            .await
            .map(|saved| saved.is_some())
            .map_err(|e| e.to_string())
    }

    async fn find_coin(&self, ticker: &str) -> Result<Option<Arc<dyn WatcherCoin>>, String> {
        Ok(lp_coinfind(&self.ctx, ticker)
            .await?
            .map(|coin| Arc::new(coin) as Arc<dyn WatcherCoin>))
    }

    fn publish_tx_helper(&self, ticker: &str, tx: &[u8]) {
        let node_key = self.ctx.secp256k1_key_pair().private().secret.take();
        match mm2_p2p::encode_and_sign(&tx.to_vec(), &node_key) {
            Ok(message) => broadcast_p2p_msg(&self.ctx, vec![tx_helper_topic(ticker)], message, None),
            Err(e) => error!(
                "Watcher: the transaction-helper message for {} cannot be signed: {}",
                ticker, e
            ),
        }
    }

    /// Opened once, when first needed (at the watcher's start, or at its first payload), in the directory of
    /// `MM2.db`. A file that cannot be opened logs one WARN and leaves the node without a store: the jobs stay in
    /// memory, and nothing else of the node depends on the file.
    #[cfg(not(target_arch = "wasm32"))]
    fn store(&self) -> Option<Arc<dyn WatcherStore>> {
        // Only a node with its swap database has the wallet's database directory open.
        self.ctx.sqlite_connection.ok_or(()).ok()?;
        SwapsContext::from_ctx(&self.ctx)
            .ok()?
            .watcher_store
            .get_or_init(|| open_node_store(&self.ctx))
            .clone()
    }

    #[cfg(target_arch = "wasm32")]
    fn store(&self) -> Option<Arc<dyn WatcherStore>> { None }
}

/// Opens the node's store of the watcher jobs; `None`, with one WARN, when its file cannot be opened.
#[cfg(not(target_arch = "wasm32"))]
fn open_node_store(ctx: &MmArc) -> Option<Arc<dyn WatcherStore>> {
    match crate::mm2::database::watcher_jobs::open_store(&ctx.dbdir()) {
        Ok(store) => Some(Arc::new(store)),
        Err(e) => {
            warn!(
                "Watcher: the file of the stored watcher jobs cannot be opened: {}; watcher jobs are kept in memory \
                 only and do not survive a restart",
                e
            );
            None
        },
    }
}

// ── Subscription (CRD ch.09 §9.10B B5) ───────────────────────────────

/// The watcher topic a node subscribes to for `coin`: with `is_watcher`, the topic of a coin that opts in; none
/// otherwise.
fn watcher_subscription(is_watcher: bool, coin: &dyn WatcherCoin) -> Option<String> {
    (is_watcher && coin.opts_in()).then(|| watcher_topic(coin.coin_ticker()))
}

/// Subscribes the node to the watcher topic of `coin` when it is a watcher and the coin opts in (CRD ch.09 §9.10B
/// B5). Every activation route reaches it through the hook of the coin registry ([`register_watcher_subscription`]).
pub(crate) fn subscribe_watcher_topic(ctx: &MmArc, coin: &dyn WatcherCoin) {
    if let Some(topic) = watcher_subscription(is_watcher(ctx), coin) {
        subscribe_to_topic(ctx, topic);
    }
}

/// Registers the hook the coin registry runs for each coin it registers: [`subscribe_watcher_topic`], so that every
/// activation route subscribes (CRD ch.09 §9.10B B5), and a resume pass of the stored watcher jobs (B12). Then it
/// starts the stored jobs of a watcher that keeps them: the sweep, one resume pass over the coins already enabled, and
/// the daily sweep. The node's start calls it once its P2P context exists.
///
/// # Errors
///
/// Returns the reason when the coins context cannot be created.
pub(crate) async fn register_watcher_subscription(ctx: &MmArc) -> Result<(), String> {
    let weak = ctx.weak();
    coins::register_coin_registered_hook(
        ctx,
        Arc::new(move |coin: &MmCoinEnum| {
            if let Some(ctx) = MmArc::from_weak(&weak) {
                subscribe_watcher_topic(&ctx, coin);
                resume_after_registration(&ctx);
            }
        }),
    )
    .await?;
    start_stored_jobs(ctx);
    Ok(())
}

// ── The node's watcher jobs: entries and limits (CRD ch.09 §9.10B B6, plan D6) ──

/// The key of a job's entry (CRD ch.09 §9.10B B6): the fee identifier, the publishing key and the taker-payment
/// identifier. A stored job has the same key (B12).
pub(crate) type JobKey = (Vec<u8>, Vec<u8>, Vec<u8>);

/// The limits of plan D6 and of the transaction-index detection, each with its own drop log.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Limit {
    /// The fee-check slots and their queue are full.
    FeeChecks,
    /// The publishing key has [`MAX_JOBS_PER_KEY`] jobs.
    JobsPerKey,
    /// The node has [`MAX_JOBS_TOTAL`] jobs.
    JobsTotal,
    /// [`MAX_TX_INDEX_WAITERS`] payloads already wait for the coin's transaction-index detection.
    TxIndexWaiters,
}

impl Limit {
    fn text(self) -> &'static str {
        match self {
            Limit::FeeChecks => "the fee checks running and queued are at their limit",
            Limit::JobsPerKey => "the publishing key has the most jobs one key may have",
            Limit::JobsTotal => "the node runs the most watcher jobs it takes",
            Limit::TxIndexWaiters => "too many payloads wait for a coin's transaction-index detection",
        }
    }
}

/// The drops over one limit since its last log line.
#[derive(Default)]
struct DropLog {
    last_line: Option<u64>,
    unlogged: u64,
    lines: u64,
}

#[derive(Default)]
struct JobsState {
    entries: HashSet<JobKey>,
    running_fee_checks: usize,
    /// The payloads that wait for a fee-check slot, in order, each with its ticket number.
    queue: VecDeque<(u64, oneshot::Sender<FeeCheckSlot>)>,
    next_ticket: u64,
    jobs_per_key: HashMap<Vec<u8>, usize>,
    jobs_total: usize,
    drops: HashMap<Limit, DropLog>,
    /// When the transaction-index refusal of each coin was logged last, and how many lines were logged.
    tx_index_refusals: HashMap<String, (u64, u64)>,
    /// The stored jobs that resumed in this node run (CRD ch.09 §9.10B B12): a row resumes once per run.
    resumed: HashSet<JobKey>,
    /// When a failed read of the stored jobs was logged at WARN last, and how many such lines were logged.
    store_read_warns: (u64, u64),
    /// How many WARN lines failed writes of the stored jobs gave (one per job at most).
    store_write_warns: u64,
}

/// The waiters of one coin's transaction-index detection: one detection at a time, the others wait for its answer and
/// then read it from the coin's cache.
#[derive(Default)]
struct TxIndexLane {
    lock: futures::lock::Mutex<()>,
    waiters: AtomicUsize,
}

/// The node's watcher jobs: their entries, the fee-check slots and queue, the job counts and the drop logs.
#[derive(Default)]
pub(crate) struct WatcherJobs {
    state: PaMutex<JobsState>,
    tx_index_lanes: PaMutex<HashMap<String, Arc<TxIndexLane>>>,
}

/// A running fee check's slot. Its drop hands the slot to the first payload still waiting, or frees it.
pub(crate) struct FeeCheckSlot {
    jobs: Arc<WatcherJobs>,
    armed: bool,
}

impl Drop for FeeCheckSlot {
    fn drop(&mut self) {
        if self.armed {
            self.jobs.release_fee_check();
        }
    }
}

/// A queued payload's place; its drop takes the payload out of the queue if it is still there.
pub(crate) struct QueueTicket {
    jobs: Arc<WatcherJobs>,
    ticket: u64,
}

impl Drop for QueueTicket {
    fn drop(&mut self) {
        self.jobs
            .state
            .lock()
            .queue
            .retain(|(ticket, _)| *ticket != self.ticket);
    }
}

/// What step 6 of the admission reserved: a fee-check slot, or a place in its queue.
pub(crate) enum FeeCheckReservation {
    Slot(FeeCheckSlot),
    Queued(QueueTicket, oneshot::Receiver<FeeCheckSlot>),
}

/// A job's entry; its drop removes it.
pub(crate) struct JobEntry {
    jobs: Arc<WatcherJobs>,
    key: JobKey,
}

impl Drop for JobEntry {
    fn drop(&mut self) { self.jobs.state.lock().entries.remove(&self.key); }
}

/// A job's place in the job counts, taken when its fee check passed; its drop gives it back.
pub(crate) struct JobCount {
    jobs: Arc<WatcherJobs>,
    key: Vec<u8>,
}

impl Drop for JobCount {
    fn drop(&mut self) {
        let mut state = self.jobs.state.lock();
        state.jobs_total = state.jobs_total.saturating_sub(1);
        if let Some(count) = state.jobs_per_key.get_mut(&self.key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.jobs_per_key.remove(&self.key);
            }
        }
    }
}

/// A payload's place among the waiters of a coin's detection; its drop gives it back.
struct TxIndexWaiter(Arc<TxIndexLane>);

impl Drop for TxIndexWaiter {
    fn drop(&mut self) { self.0.waiters.fetch_sub(1, Ordering::SeqCst); }
}

impl WatcherJobs {
    /// Step 6: a fee-check slot when fewer than [`MAX_RUNNING_FEE_CHECKS`] run, else a place in the queue when fewer
    /// than [`MAX_QUEUED_FEE_CHECKS`] wait; `None` when both are full.
    fn reserve_fee_check(self: &Arc<Self>) -> Option<FeeCheckReservation> {
        let mut state = self.state.lock();
        if state.running_fee_checks < MAX_RUNNING_FEE_CHECKS {
            state.running_fee_checks += 1;
            return Some(FeeCheckReservation::Slot(FeeCheckSlot {
                jobs: self.clone(),
                armed: true,
            }));
        }
        if state.queue.len() >= MAX_QUEUED_FEE_CHECKS {
            return None;
        }
        let ticket = state.next_ticket;
        state.next_ticket += 1;
        let (sender, receiver) = oneshot::channel();
        state.queue.push_back((ticket, sender));
        Some(FeeCheckReservation::Queued(
            QueueTicket {
                jobs: self.clone(),
                ticket,
            },
            receiver,
        ))
    }

    /// Hands a freed fee-check slot to the first payload that still waits, or frees it.
    fn release_fee_check(self: &Arc<Self>) {
        loop {
            let next = {
                let mut state = self.state.lock();
                match state.queue.pop_front() {
                    Some((_, sender)) => sender,
                    None => {
                        state.running_fee_checks = state.running_fee_checks.saturating_sub(1);
                        return;
                    },
                }
            };
            let slot = FeeCheckSlot {
                jobs: self.clone(),
                armed: true,
            };
            match next.send(slot) {
                Ok(()) => return,
                // The waiter is gone; the slot goes on to the next one.
                Err(mut slot) => slot.armed = false,
            }
        }
    }

    /// Step 7: the entry of `key`, unless a job holds it.
    fn take_entry(self: &Arc<Self>, key: JobKey) -> Option<JobEntry> {
        if !self.state.lock().entries.insert(key.clone()) {
            return None;
        }
        Some(JobEntry {
            jobs: self.clone(),
            key,
        })
    }

    /// Counts a job whose fee check passed, for the publishing key `key` (plan D6), at `now`: both counts at once,
    /// or the limit it is over, logged.
    fn take_job_count(self: &Arc<Self>, key: &[u8], now: u64) -> Result<JobCount, Limit> {
        let mut state = self.state.lock();
        let of_key = state.jobs_per_key.get(key).copied().unwrap_or(0);
        let over = if of_key >= MAX_JOBS_PER_KEY {
            Some(Limit::JobsPerKey)
        } else if state.jobs_total >= MAX_JOBS_TOTAL {
            Some(Limit::JobsTotal)
        } else {
            None
        };
        if let Some(limit) = over {
            note_drop(&mut state, limit, now);
            return Err(limit);
        }
        *state.jobs_per_key.entry(key.to_vec()).or_insert(0) += 1;
        state.jobs_total += 1;
        Ok(JobCount {
            jobs: self.clone(),
            key: key.to_vec(),
        })
    }

    /// Counts a resumed job for the publishing key `key` (CRD ch.09 §9.10B B12): it counts toward the limits of plan
    /// D6 but is never refused by them.
    fn count_resumed_job(self: &Arc<Self>, key: &[u8]) -> JobCount {
        let mut state = self.state.lock();
        *state.jobs_per_key.entry(key.to_vec()).or_insert(0) += 1;
        state.jobs_total += 1;
        JobCount {
            jobs: self.clone(),
            key: key.to_vec(),
        }
    }

    /// Whether a job holds the entry of `key`.
    fn holds_entry(&self, key: &JobKey) -> bool { self.state.lock().entries.contains(key) }

    /// Notes a failed read of the stored jobs (`reason`) at `now`: a WARN at most once per
    /// [`STORE_READ_WARN_INTERVAL_SECS`], so that a broken database is visible. Returns whether a line went out.
    fn note_store_read_failure(&self, reason: &str, now: u64) -> bool {
        let mut state = self.state.lock();
        let (last, lines) = state.store_read_warns;
        if lines > 0 && now < last.saturating_add(STORE_READ_WARN_INTERVAL_SECS) {
            return false;
        }
        state.store_read_warns = (now, lines + 1);
        warn!("Watcher: the stored watcher jobs cannot be read: {}", reason);
        true
    }

    /// Notes a payload dropped over `limit` at `now`; returns whether a log line went out.
    fn note_drop(&self, limit: Limit, now: u64) -> bool { note_drop(&mut self.state.lock(), limit, now) }

    /// Notes a payload refused because `ticker` keeps no transaction index (`gap`) at `now`; the refusal is logged at
    /// most once per coin per [`TX_INDEX_REFUSAL_LOG_INTERVAL_SECS`]. Returns whether a line went out.
    fn note_tx_index_refusal(&self, ticker: &str, gap: WatcherTxIndexGap, now: u64) -> bool {
        let mut state = self.state.lock();
        let (last, lines) = state.tx_index_refusals.get(ticker).copied().unwrap_or((0, 0));
        if lines > 0 && now < last.saturating_add(TX_INDEX_REFUSAL_LOG_INTERVAL_SECS) {
            return false;
        }
        state.tx_index_refusals.insert(ticker.to_owned(), (now, lines + 1));
        warn!(
            "Watcher: payloads with {} are refused: {}; a watcher on a coin's own daemon needs that daemon to keep a \
             transaction index",
            ticker,
            gap.reason()
        );
        true
    }

    /// Step 5 for one coin: its transaction-index answer, one detection at a time per coin. `None` when
    /// [`MAX_TX_INDEX_WAITERS`] payloads already wait for that coin.
    async fn tx_index_of(&self, coin: &dyn WatcherCoin) -> Option<WatcherTxIndex> {
        let lane = self
            .tx_index_lanes
            .lock()
            .entry(coin.coin_ticker().to_owned())
            .or_default()
            .clone();
        if lane.waiters.fetch_add(1, Ordering::SeqCst) >= MAX_TX_INDEX_WAITERS {
            lane.waiters.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        let waiter = TxIndexWaiter(lane);
        let _detection = waiter.0.lock.lock().await;
        Some(coin.tx_index().await)
    }
}

/// Notes a drop over `limit` at `now`: one line per [`DROP_LOG_INTERVAL_SECS`] per limit, with the count of the drops
/// since the last line. Returns whether a line went out.
fn note_drop(state: &mut JobsState, limit: Limit, now: u64) -> bool {
    let log = state.drops.entry(limit).or_default();
    log.unlogged += 1;
    if log
        .last_line
        .is_some_and(|last| now < last.saturating_add(DROP_LOG_INTERVAL_SECS))
    {
        return false;
    }
    warn!(
        "Watcher: {} watcher payload(s) dropped: {}",
        std::mem::take(&mut log.unlogged),
        limit.text()
    );
    log.last_line = Some(now);
    log.lines += 1;
    true
}

// ── Admission (CRD ch.09 §9.10B B6 and its status note of 2026-12-22) ──

/// Why the admission refused a payload, by the step that refused it.
#[derive(Debug, PartialEq)]
pub(crate) enum Refusal {
    /// Step 1: the fee field is not 32 bytes.
    FeeField,
    /// Step 2: the lock duration is not one a release build admits.
    LockDuration,
    /// The step after step 2: the swap start lies more than [`MAX_START_SKEW_SECS`] ahead of the node's clock.
    StartAhead,
    /// Step 3: the swap is one of the node's own, or that cannot be ruled out.
    OwnSwap,
    /// Step 4: a coin is not enabled or does not opt in.
    Coins,
    /// Step 5: a coin's daemon keeps no transaction index.
    TxIndex(String, WatcherTxIndexGap),
    /// Step 5: too many payloads wait for a coin's detection.
    TxIndexBusy(String),
    /// Step 6: the fee-check slots and queue are full.
    FeeChecks,
    /// Step 7: a job with the same key runs, or is stored (ended or not, until its deletion; CRD ch.09 §9.10B B12).
    Running,
    /// Step 7: the stored jobs cannot be read, so it is not known whether a job with the same key is stored.
    StoreRead,
}

/// An admitted payload: its coins, its entry and its fee-check reservation.
pub(crate) struct Admitted {
    taker_coin: Arc<dyn WatcherCoin>,
    maker_coin: Arc<dyn WatcherCoin>,
    entry: JobEntry,
    reservation: FeeCheckReservation,
}

/// Whether the admission takes the lock duration `secs` (step 2).
fn lock_duration_admitted(secs: u64, any_lock_duration: bool) -> bool {
    any_lock_duration || RELEASE_LOCK_DURATIONS.contains(&secs)
}

/// The admission of a payload signed by `publisher`, in the order of CRD ch.09 §9.10B B6: the fee field, the lock
/// duration, a swap start at most [`MAX_START_SKEW_SECS`] ahead, not an own swap, both coins enabled and opted in, the transaction index of a coin read through its own
/// daemon, the fee-check slots and queue, no running or stored job with the same key (B12). It never looks at the
/// taker payment (B7). The store is read only at the last step, after the cheaper ones; a failed read refuses.
pub(crate) async fn admit(
    env: &dyn WatcherEnv,
    jobs: &Arc<WatcherJobs>,
    data: &TakerSwapWatcherData,
    publisher: &[u8],
) -> Result<Admitted, Refusal> {
    if data.taker_fee_hash.len() != FEE_FIELD_LEN {
        return Err(Refusal::FeeField);
    }
    if !lock_duration_admitted(data.lock_duration, env.any_lock_duration()) {
        return Err(Refusal::LockDuration);
    }
    // It reads only the payload and the clock, before any lookup.
    if data.swap_started_at > env.now().saturating_add(MAX_START_SKEW_SECS) {
        return Err(Refusal::StartAhead);
    }
    match env.is_own_swap(&data.uuid).await {
        Ok(false) => (),
        Ok(true) => return Err(Refusal::OwnSwap),
        Err(e) => {
            debug!(
                "Watcher {}: whether the swap is the node's own cannot be read: {}",
                id_for_log(&data.uuid),
                e
            );
            return Err(Refusal::OwnSwap);
        },
    }
    let (taker_coin, maker_coin) = match (
        env.find_coin(&data.taker_coin).await,
        env.find_coin(&data.maker_coin).await,
    ) {
        (Ok(Some(taker)), Ok(Some(maker))) if taker.opts_in() && maker.opts_in() => (taker, maker),
        _ => return Err(Refusal::Coins),
    };
    for coin in [&taker_coin, &maker_coin] {
        match jobs.tx_index_of(coin.as_ref()).await {
            Some(WatcherTxIndex::Kept) => (),
            Some(WatcherTxIndex::NotKept(gap)) => {
                jobs.note_tx_index_refusal(coin.coin_ticker(), gap, env.now());
                return Err(Refusal::TxIndex(coin.coin_ticker().to_owned(), gap));
            },
            None => {
                jobs.note_drop(Limit::TxIndexWaiters, env.now());
                return Err(Refusal::TxIndexBusy(coin.coin_ticker().to_owned()));
            },
        }
    }
    let Some(reservation) = jobs.reserve_fee_check() else {
        jobs.note_drop(Limit::FeeChecks, env.now());
        return Err(Refusal::FeeChecks);
    };
    let key = data.job_key(publisher);
    let Some(entry) = jobs.take_entry(key.clone()) else {
        debug!(
            "Watcher {}: payload not admitted: a job with the same key runs",
            id_for_log(&data.uuid)
        );
        return Err(Refusal::Running);
    };
    // A stored job, running or ended and not yet deleted, keeps a second job of the same key from starting (B12).
    if let Some(store) = env.store() {
        match store.contains(&key) {
            Ok(false) => (),
            Ok(true) => {
                debug!(
                    "Watcher {}: payload not admitted: a job with the same key is stored",
                    id_for_log(&data.uuid)
                );
                return Err(Refusal::Running);
            },
            Err(e) => {
                debug!(
                    "Watcher {}: payload not admitted: the stored jobs cannot be read",
                    id_for_log(&data.uuid)
                );
                jobs.note_store_read_failure(&e, env.now());
                return Err(Refusal::StoreRead);
            },
        }
    }
    Ok(Admitted {
        taker_coin,
        maker_coin,
        entry,
        reservation,
    })
}

// ── Secret wait ──────────────────────────────────────────────────────

/// [`WatcherStateMachineCtx::job_end`] from a lock time: [`REOPEN_LOOKBACK_SECS`] (30 days) after it. The look-back of a
/// finished swap's claim on the taker side counts from the maker payment's lock time too, so the watcher's job ends
/// when that look-back ends (CRD ch.09 §9.10B B9, decision of 2026-12-28).
fn secret_wait_limit(lock_time: u64) -> u64 { lock_time.saturating_add(REOPEN_LOOKBACK_SECS) }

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

/// The clock and the sleep of [`wait_for_secret`].
struct SecretWaitPace<'a> {
    /// The longest step in which a pause is slept: the delayed search interval.
    step_secs: f64,
    now_secs: &'a (dyn Fn() -> u64 + Sync),
    sleep: &'a (dyn Fn(f64) -> BoxFuture<'static, ()> + Sync),
}

/// The pause after an undetermined read of the secret in [`wait_for_secret`].
trait SecretRereadPause {
    /// The pause after the undetermined read at `now`; it ends the round.
    fn pause_after(&mut self, now: u64) -> BoxFuture<'_, f64>;
}

/// Reads the secret of a found spend with `read` until it is read, the read fails otherwise, the node is stopping
/// (`is_stopping`), or `limit_secs` (seconds since the epoch) has passed with the read still undetermined (CRD
/// ch.51 §51.6G R100 items 3 and 9). The pause between two reads is `reread`'s (CRD ch.09 §9.10B, status note of
/// 2026-12-30), and never runs past the limit; it is slept in steps of at most the pace's step, with a check for a
/// stop of the node before each step. The first undetermined read is logged at WARN, the later ones at DEBUG.
async fn wait_for_secret<F, Fut, P>(
    swap_id: &Uuid,
    ticker: &str,
    limit_secs: u64,
    pace: &SecretWaitPace<'_>,
    reread: &mut P,
    is_stopping: impl Fn() -> bool,
    mut read: F,
) -> SecretWait
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Vec<u8>, String>>,
    P: SecretRereadPause,
{
    let mut log = WaitLog::new();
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
        let (level, line) = log.next_line(ticker, Read::SpendSecret, &reason);
        common::log::log_crate::log!(level, "Watcher {}: {}", id_for_log(swap_id), line);
        debug!(
            "Watcher {}: the secret read on {}: {}",
            id_for_log(swap_id),
            ticker,
            reason
        );
        let mut left = reread.pause_after(now).await.min((limit_secs - now) as f64);
        while left > 0. {
            if is_stopping() {
                return SecretWait::Stopping;
            }
            let step = if pace.step_secs > 0. {
                left.min(pace.step_secs)
            } else {
                left
            };
            (pace.sleep)(step).await;
            left -= step;
        }
    }
}

// ── Outcomes ─────────────────────────────────────────────────────────

/// How a watcher job ended (CRD ch.09 §9.10A item 2.5, §9.10B B8): four successful outcomes and the error outcome.
/// A watcher's own transaction counts only once it has the swap's confirmation count.
#[derive(Clone, Debug, PartialEq)]
pub enum WatcherResult {
    /// The watcher's claim of the maker payment for the taker is final.
    ClaimedByWatcher,
    /// The watcher's refund of the taker payment is final.
    RefundedByWatcher,
    /// The taker claimed the maker payment itself.
    ClaimedByTaker,
    /// The taker refunded its payment itself.
    RefundedByTaker,
    /// The job stopped with an error.
    StoppedOnError(String),
}

// ── Deadlines and delay (CRD ch.09 §9.10B, status note of 2026-12-27 on the two deadlines) ──

/// What a job's deadlines and delayed waits come from: its delay share, the maker payment's lock time and the two
/// coins' margins. The share is drawn when the job starts and stored with it; the lock time and the margins are read
/// when the job starts and again when it resumes, and are not stored.
#[derive(Clone, Copy, Debug, PartialEq)]
struct JobTiming {
    /// The delay share, in hundredths of a percent, from 0 to [`MAX_DELAY_SHARE`].
    share: u16,
    /// The lock time in the script of the maker payment that the claim template spends.
    maker_lock_time: u64,
    /// The margin of the maker coin, in seconds ([`coin_margin_secs`]).
    maker_margin: u64,
    /// The margin of the taker coin, in seconds.
    taker_margin: u64,
}

impl JobTiming {
    /// The claim deadline: the maker payment's lock time less the maker coin's margin. From that lock time on the maker
    /// can refund its payment, so the claim of the maker payment for the taker must be sent before then.
    fn claim_deadline(&self) -> u64 { self.maker_lock_time.saturating_sub(self.maker_margin) }

    /// The refund deadline: the claim deadline less the taker coin's margin. When the maker's claim of the taker payment
    /// wins over the refund, the claim of the maker payment must still be sent by the claim deadline.
    fn refund_deadline(&self) -> u64 { self.claim_deadline().saturating_sub(self.taker_margin) }

    /// The longest pause of the waits that follow the taker payment from the refund deadline on: a third of the smaller
    /// margin, at least [`MIN_DEADLINE_POLL_SECS`], and not delayed.
    fn deadline_poll_secs(&self) -> f64 {
        (self.maker_margin.min(self.taker_margin) as f64 / DEADLINE_POLL_MARGIN_PARTS).max(MIN_DEADLINE_POLL_SECS)
    }

    /// `secs` made longer by the share: `secs + secs * share / 10000`.
    fn delayed_secs(&self, secs: f64) -> f64 { secs + secs * f64::from(self.share) / DELAY_SHARE_UNIT as f64 }

    /// The job's end (CRD ch.09 §9.10B B9, decision of 2026-12-28): the maker payment's lock time plus 30 days, 30 days
    /// after the last lock time of the swap; also the limit of the secret read. Never delayed.
    fn job_end(&self) -> u64 { secret_wait_limit(self.maker_lock_time) }
}

/// The window of the maker payment's lock time that a job accepts (status note of 2026-12-27 on the two deadlines,
/// maintainer decision of 2026-12-28): from the taker lock time up to the swap start plus twice the lock duration plus
/// [`MAX_START_SKEW_SECS`], the admission's allowance for a swap start ahead of the clock. Both bounds are included.
fn maker_lock_time_window(data: &TakerSwapWatcherData) -> (u64, u64) {
    let upper = data
        .swap_started_at
        .saturating_add(data.lock_duration.saturating_mul(2))
        .saturating_add(MAX_START_SKEW_SECS);
    (data.taker_locktime(), upper)
}

/// Reads the timing of a job of `data` with the delay share `share`: the maker payment's lock time from the claim
/// template through `maker_coin`, and the two coins' margins from their entries through `env`.
///
/// # Errors
///
/// The reason the claim template's lock time cannot be read, or why it is not accepted: a lock time outside
/// [`maker_lock_time_window`]. It names no byte of the template.
fn read_job_timing(
    env: &dyn WatcherEnv,
    data: &TakerSwapWatcherData,
    maker_coin: &dyn WatcherCoin,
    share: u16,
) -> Result<JobTiming, String> {
    let maker_lock_time = maker_coin
        .claim_lock_time(&data.maker_payment_spend_preimage)
        .map_err(|e| format!("the lock time of the claim template cannot be read: {e}"))?;
    let (lower, upper) = maker_lock_time_window(data);
    if maker_lock_time < lower || maker_lock_time > upper {
        return Err(format!(
            "the lock time of the claim template, {maker_lock_time}, is outside the expected window from {lower} to \
             {upper}"
        ));
    }
    Ok(JobTiming {
        share,
        maker_lock_time,
        maker_margin: coin_margin_secs(&env.coin_entry(&data.maker_coin)),
        taker_margin: coin_margin_secs(&env.coin_entry(&data.taker_coin)),
    })
}

/// The waits the watcher chooses and that get the delay share, each from where it begins. Where a wait begins and how
/// long it is without the delay is set in [`WatcherStateMachineCtx::chosen_wait`] alone.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChosenWait {
    /// The end of the taker-payment check (B3, B7).
    PaymentCheck,
    /// The end of the wait for the taker's own claim of the maker payment (B8).
    MakerSpendWait,
    /// The refund start.
    RefundStart,
}

// ── Watcher State Machine Context ────────────────────────────────────

/// Shared context accessible by all watcher states.
pub(crate) struct WatcherStateMachineCtx {
    env: Arc<dyn WatcherEnv>,
    jobs: Arc<WatcherJobs>,
    data: TakerSwapWatcherData,
    conf: WatcherConf,
    taker_coin: Arc<dyn WatcherCoin>,
    maker_coin: Arc<dyn WatcherCoin>,
    /// The key that signed the payload: the taker's taker-coin HTLC key (CRD ch.09 §9.10A item 6.1).
    publisher: Vec<u8>,
    /// The fee-check slot, held until the fee check ends.
    fee_check_slot: Option<FeeCheckSlot>,
    /// The job's place in the job counts, from its passed fee check to its end.
    job_count: Option<JobCount>,
    /// The position the searches of the taker payment and of the maker payment carry from call to call.
    taker_cursor: Option<WatcherSearchCursor>,
    maker_cursor: Option<WatcherSearchCursor>,
    /// The entry that keeps a second job of the same key from starting; it is held for the whole run.
    _entry: JobEntry,
    /// Whether the job has a stored row and whether a failed write of it was logged (CRD ch.09 §9.10B B12), shared with
    /// [`run_until_end`], which records the end of a job that reached it.
    store_mark: Arc<StoreMark>,
    /// The identifier of the watcher's own claim or refund, as the coin accepted it in this run or as the stored row
    /// held it on a resume: a spend with this identifier is the watcher's own.
    own_tx_id: Option<Vec<u8>>,
    /// The job resumed from its stored row (CRD ch.09 §9.10B B12): its refund may have been sent before the restart.
    resumed: bool,
    /// The job's delay share, the maker payment's lock time and the coins' margins.
    timing: JobTiming,
}

impl WatcherStateMachineCtx {
    /// The swap's identifier for a log line, through [`id_for_log`].
    fn log_id(&self) -> String { id_for_log(&self.data.uuid) }

    /// The job's key (CRD ch.09 §9.10B B6), also the key of its stored row.
    fn key(&self) -> JobKey { self.data.job_key(&self.publisher) }

    /// Runs one write of the job's row, named `step` for the log, when the node keeps jobs and the job has a row. A
    /// failure logs one WARN per job (later ones at DEBUG); the job goes on in memory.
    fn store_write(&mut self, step: &str, write: impl FnOnce(&dyn WatcherStore, &JobKey) -> Result<(), String>) {
        if !self.store_mark.stored.load(Ordering::SeqCst) {
            return;
        }
        let Some(store) = self.env.store() else {
            return;
        };
        if let Err(e) = write(store.as_ref(), &self.key()) {
            self.note_store_write_failure(step, &e);
        }
    }

    fn note_store_write_failure(&mut self, step: &str, reason: &str) {
        if self.store_mark.warned.swap(true, Ordering::SeqCst) {
            debug!(
                "Watcher {}: the stored job was not updated ({}): {}",
                self.log_id(),
                step,
                reason
            );
            return;
        }
        self.jobs.state.lock().store_write_warns += 1;
        warn!(
            "Watcher {}: the stored job was not updated ({}): {}; the job goes on, but may not survive a restart",
            self.log_id(),
            step,
            reason
        );
    }

    /// Stores the job once its fee check has passed and its counts are taken (CRD ch.09 §9.10B B12).
    fn store_new_job(&mut self) {
        let Some(store) = self.env.store() else {
            return;
        };
        // The payload is stored as decoded and encoded again, which keeps the positions up to the 17th. Positions after
        // the 17th, which this build does not decode, are not kept: a future 18th position must change the stored form
        // to the raw received bytes.
        let written = mm2_p2p::encode_message(&self.data)
            .map_err(|e| format!("the payload cannot be encoded: {e}"))
            .and_then(|payload| {
                store.insert(&StoredJob {
                    key: self.key(),
                    swap_id: self.data.uuid,
                    taker_coin: self.data.taker_coin.clone(),
                    maker_coin: self.data.maker_coin.clone(),
                    payload,
                    check: StoredCheck::Fee,
                    job_end: self.job_end(),
                    ended: None,
                    own_tx_id: None,
                    delay_share: Some(self.timing.share),
                })
            });
        match written {
            Ok(()) => self.store_mark.stored.store(true, Ordering::SeqCst),
            Err(e) => self.note_store_write_failure("store after the fee check", &e),
        }
    }

    /// Notes that the coin accepted the watcher's own claim or refund `tx` (on the maker coin when `on_maker_coin`), and
    /// stores its identifier once.
    fn note_own_tx(&mut self, on_maker_coin: bool, tx: &[u8]) {
        let coin = if on_maker_coin {
            &self.maker_coin
        } else {
            &self.taker_coin
        };
        let Some(tx_id) = coin.tx_id(tx) else {
            debug!(
                "Watcher {}: the identifier of the watcher's transaction cannot be read",
                self.log_id()
            );
            return;
        };
        if self.own_tx_id.as_ref() == Some(&tx_id) {
            return;
        }
        self.store_write("the watcher's transaction", |store, key| store.set_own_tx(key, &tx_id));
        self.own_tx_id = Some(tx_id);
    }

    /// Whether `found` on `coin` is the watcher's own transaction: the same transaction as `ours`, or the transaction
    /// whose identifier the job noted (also from its stored row after a restart).
    fn is_own(&self, coin: &dyn WatcherCoin, ours: Option<&[u8]>, found: &[u8]) -> bool {
        if ours.is_some_and(|ours| same_tx(coin, ours, found)) {
            return true;
        }
        match (&self.own_tx_id, coin.tx_id(found)) {
            (Some(own), Some(found)) => *own == found,
            _ => false,
        }
    }

    /// Whether the refund `found` of the taker payment is the watcher's own: as [`Self::is_own`], or, for a resumed
    /// job, the refund template of the payload, as the coin identifies it. The watcher broadcasts the template
    /// unchanged, so a refund it sent before the restart is its own also when the write of its identifier failed.
    fn is_own_refund(&self, ours: Option<&[u8]>, found: &[u8]) -> bool {
        let coin = self.taker_coin.as_ref();
        if self.is_own(coin, ours, found) {
            return true;
        }
        self.resumed
            && matches!(
                (coin.tx_id(&self.data.taker_payment_refund_preimage), coin.tx_id(found)),
                (Some(template), Some(found)) if template == found
            )
    }

    fn taker_locktime(&self) -> u64 { self.data.taker_locktime() }

    /// Where the wait `wait` begins and how long it is without the delay, in seconds (status note of 2026-12-27 on the
    /// two deadlines): the taker-payment check from the swap start for four fifths of the lock duration; the wait for
    /// the taker's own claim from the swap start for `wait_maker_payment_spend_factor` times the lock duration; the
    /// refund start from the taker lock time for (`refund_start_factor` − 1) times the lock duration, none for a factor
    /// below 1.
    fn chosen_wait(&self, wait: ChosenWait) -> (u64, u64) {
        let (start, lock) = (self.data.swap_started_at, self.data.lock_duration);
        match wait {
            ChosenWait::PaymentCheck => (
                start,
                lock.saturating_mul(PAYMENT_CHECK_LIMIT_NUMERATOR) / PAYMENT_CHECK_LIMIT_DENOMINATOR,
            ),
            ChosenWait::MakerSpendWait => (start, factor_secs(self.conf.wait_maker_payment_spend_factor, lock)),
            ChosenWait::RefundStart => (
                self.taker_locktime(),
                factor_secs(self.conf.refund_start_factor, lock).saturating_sub(lock),
            ),
        }
    }

    /// The end of the wait `wait` without the delay.
    fn undelayed_end(&self, wait: ChosenWait) -> u64 {
        let (begin, length) = self.chosen_wait(wait);
        begin.saturating_add(length)
    }

    /// The end of the wait `wait` made longer by the job's delay share.
    fn delayed_end(&self, wait: ChosenWait) -> u64 {
        let (begin, length) = self.chosen_wait(wait);
        delayed_end(begin, length, self.timing.share)
    }

    /// The claim deadline (status note of 2026-12-27 on the two deadlines); never delayed.
    fn claim_deadline(&self) -> u64 { self.timing.claim_deadline() }

    /// The refund deadline; never delayed.
    fn refund_deadline(&self) -> u64 { self.timing.refund_deadline() }

    /// The refund start: the delayed refund start, never later than the refund deadline.
    fn refund_start_time(&self) -> u64 { self.delayed_end(ChosenWait::RefundStart).min(self.refund_deadline()) }

    /// The end of the wait for the taker's own claim of the maker payment (CRD ch.09 §9.10B B8): delayed, and never
    /// later than the claim deadline.
    fn maker_spend_wait_end(&self) -> u64 { self.delayed_end(ChosenWait::MakerSpendWait).min(self.claim_deadline()) }

    /// When the taker-payment check gives up (CRD ch.09 §9.10A item 1.2, §9.10B B3), delayed.
    fn payment_check_limit(&self) -> u64 { self.delayed_end(ChosenWait::PaymentCheck) }

    /// A pause or interval of `secs` that the job takes from its configuration or from a constant, made longer by the
    /// job's delay share.
    fn delayed_secs(&self, secs: f64) -> f64 { self.timing.delayed_secs(secs) }

    /// The search interval, made longer by the job's delay share.
    fn search_pause(&self) -> f64 { self.delayed_secs(self.conf.search_interval) }

    /// Whether the short pause [`JobTiming::deadline_poll_secs`] applies at `now`: from the refund deadline up to the
    /// maker payment's lock time (CRD ch.09 §9.10B, status note of 2026-12-30). From that lock time on no deadline of
    /// the job is left.
    fn short_pause_at(&self, now: u64) -> bool { now >= self.refund_deadline() && now < self.timing.maker_lock_time }

    /// The pause at the end of a round of the waits that follow the taker payment at `now`: the delayed search interval,
    /// from the refund deadline up to the maker payment's lock time at most [`JobTiming::deadline_poll_secs`], and
    /// ending at the next of the two deadlines still ahead, so that a round runs at each deadline.
    fn follow_pause(&self, now: u64) -> f64 {
        let mut pause = self.search_pause();
        if self.short_pause_at(now) {
            pause = pause.min(self.timing.deadline_poll_secs());
        }
        match [self.refund_deadline(), self.claim_deadline()]
            .into_iter()
            .find(|deadline| *deadline > now)
        {
            Some(deadline) => pause.min((deadline - now) as f64),
            None => pause,
        }
    }

    /// The WARN lines of the job's timing (status note of 2026-12-27 on the two deadlines): a configured factor whose
    /// bound, without the delay, lies at or after its deadline, and a refund deadline at or before the taker lock time.
    fn timing_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self.undelayed_end(ChosenWait::MakerSpendWait) >= self.claim_deadline() {
            warnings.push(format!(
                "the wait_maker_payment_spend_factor {} ends the wait for the taker's claim at or after the claim \
                 deadline {}; the deadline applies",
                self.conf.wait_maker_payment_spend_factor,
                self.claim_deadline()
            ));
        }
        if self.undelayed_end(ChosenWait::RefundStart) >= self.refund_deadline() {
            warnings.push(format!(
                "the refund_start_factor {} puts the refund start at or after the refund deadline {}; the deadline \
                 applies",
                self.conf.refund_start_factor,
                self.refund_deadline()
            ));
        }
        if self.refund_deadline() <= self.taker_locktime() {
            warnings.push(format!(
                "the refund deadline {} is at or before the taker lock time {}; the refund cannot start by it",
                self.refund_deadline(),
                self.taker_locktime()
            ));
        }
        warnings
    }

    /// Logs the job's timing when it starts and when it resumes: one DEBUG line with the share, the maker payment's lock
    /// time and the two deadlines, and the WARN lines of [`Self::timing_warnings`].
    fn log_timing(&self) {
        debug!(
            "Watcher {}: delay share {} hundredths of a percent, maker payment lock time {}, claim deadline {}, refund \
             deadline {}",
            self.log_id(),
            self.timing.share,
            self.timing.maker_lock_time,
            self.claim_deadline(),
            self.refund_deadline()
        );
        for warning in self.timing_warnings() {
            warn!("Watcher {}: {}", self.log_id(), warning);
        }
    }

    /// The job's end (CRD ch.09 §9.10B B9), also the limit of the secret read (CRD ch.51 §51.6G R100 items 3 and 9).
    fn job_end(&self) -> u64 { self.timing.job_end() }

    /// The swap's confirmation count for a transaction of the taker coin: the payload's count and notarization flag.
    fn taker_finality(&self) -> (u64, bool) {
        (
            self.data.taker_payment_confirmations,
            self.data.taker_payment_requires_nota == Some(true),
        )
    }

    async fn taker_tx_final(&self, tx: &[u8]) -> bool {
        let (confirmations, nota) = self.taker_finality();
        self.taker_coin.is_final(tx, confirmations, nota).await
    }

    async fn maker_tx_final(&self, tx: &[u8]) -> bool {
        let (confirmations, nota) = self.maker_coin.own_confirmations();
        self.maker_coin.is_final(tx, confirmations, nota).await
    }

    /// A pause of `secs`, slept in steps of at most the delayed search interval with a check for a stop of the node
    /// before each step (CRD ch.09 §9.10B, status note of 2026-12-30); a pause up to the interval is one step. `false`,
    /// without the rest of the pause, when the node is stopping.
    async fn pause(&self, secs: f64) -> bool {
        let most = self.search_pause();
        let mut left = secs;
        loop {
            if self.env.is_stopping() {
                return false;
            }
            let step = if most > 0. && left > most { most } else { left };
            self.env.sleep(step).await;
            left -= step;
            if left <= 0. {
                return true;
            }
        }
    }

    fn taker_search_input<'a>(
        &'a self,
        payment: &'a [u8],
        cursor: Option<WatcherSearchCursor>,
    ) -> WatcherSearchForSwapTxSpendInput<'a> {
        WatcherSearchForSwapTxSpendInput {
            time_lock: self.taker_locktime() as u32,
            taker_pub: &self.publisher,
            maker_pub: self.data.maker_taker_coin_key(),
            secret_hash: &self.data.secret_hash,
            tx: payment,
            search_from_block: self.data.taker_coin_start_block,
            cursor,
        }
    }

    /// One search for the spend of the taker payment from the position `cursor`, with the position the next search
    /// passes back; the caller keeps it. It reads the context only, for the read of the secret, which holds the context
    /// shared while it runs ([`SecretReadPause`]).
    async fn search_taker_payment_from(
        &self,
        payment: &[u8],
        cursor: Option<WatcherSearchCursor>,
    ) -> Result<SpendSearch, String> {
        self.taker_coin
            .search_taker_payment_spend(self.taker_search_input(payment, cursor))
            .await
    }

    /// One search for the spend of the taker payment, carrying the cursor.
    async fn search_taker_payment(&mut self, payment: &[u8]) -> Result<Spend, String> {
        let search = self.search_taker_payment_from(payment, self.taker_cursor).await?;
        self.taker_cursor = search.cursor;
        Ok(search.spend)
    }

    /// One search for a spend of the maker payment, carrying the cursor.
    async fn search_maker_payment(&mut self, maker_payment: &[u8], redeem_script: &[u8]) -> Result<Spend, String> {
        let input = WatcherSearchMakerPaymentSpendInput {
            maker_payment_tx: maker_payment,
            redeem_script,
            search_from_block: self.data.maker_coin_start_block,
            cursor: self.maker_cursor,
        };
        let search = self.maker_coin.search_maker_payment_spend(input).await?;
        self.maker_cursor = search.cursor;
        Ok(search.spend)
    }

    /// One fetch of the maker payment by the payload's identifier: the payment, or `None` to try again. `Err` is a
    /// refusal, which stops the job.
    async fn fetch_maker_payment(&self) -> Result<Option<Vec<u8>>, String> {
        let Ok(hash) = <[u8; 32]>::try_from(self.data.maker_payment_hash.as_slice()) else {
            debug!(
                "Watcher {}: the maker-payment identifier is not 32 bytes and cannot be fetched",
                self.log_id()
            );
            return Ok(None);
        };
        match self.maker_coin.fetch_maker_payment(hash).await {
            Ok(WatcherAnswer::Passed(tx)) => Ok(Some(tx)),
            Ok(WatcherAnswer::Refused(e)) => Err(e),
            Ok(WatcherAnswer::NotYet(e) | WatcherAnswer::Undetermined(e)) | Err(e) => {
                debug!("Watcher {}: the maker payment is not fetched yet: {}", self.log_id(), e);
                Ok(None)
            },
        }
    }

    fn claim_redeem_script(&self) -> Result<Vec<u8>, String> {
        self.maker_coin
            .claim_redeem_script(&self.data.maker_payment_spend_preimage)
    }

    /// Sends `tx` on `coin`, publishes it once on the coin's transaction-helper topic whatever the backend answered
    /// (CRD ch.09 R24, §9.10A item 19), and returns whether the backend refused it. The backend's text goes to DEBUG
    /// only, after the publication: it is the operator's clue to a refusal, and the transaction it may quote is
    /// public by then.
    async fn send_and_publish(&mut self, on_maker_coin: bool, tx: &[u8], what: &str) -> bool {
        let coin = if on_maker_coin {
            self.maker_coin.clone()
        } else {
            self.taker_coin.clone()
        };
        let refused = match coin.send_raw(tx).await {
            Ok(txid) => {
                info!("Watcher {}: {} broadcast: {}", self.log_id(), what, txid);
                None
            },
            Err(e) => Some(e),
        };
        self.env.publish_tx_helper(coin.coin_ticker(), tx);
        let Some(e) = refused else {
            self.note_own_tx(on_maker_coin, tx);
            return false;
        };
        warn!(
            "Watcher {}: the backend of {} refused the {}; it is sent again at each search interval",
            self.log_id(),
            coin.coin_ticker(),
            what
        );
        debug!("Watcher {}: the refusal of the {}: {}", self.log_id(), what, e);
        true
    }

    /// Sends `tx` again as the same bytes (plan D7).
    async fn resend(&mut self, on_maker_coin: bool, tx: &[u8], what: &str) {
        let coin = if on_maker_coin {
            self.maker_coin.clone()
        } else {
            self.taker_coin.clone()
        };
        match coin.send_raw(tx).await {
            Ok(txid) => {
                info!("Watcher {}: {} sent again: {}", self.log_id(), what, txid);
                self.note_own_tx(on_maker_coin, tx);
            },
            Err(e) => debug!("Watcher {}: the {} was refused again: {}", self.log_id(), what, e),
        }
    }

    /// Broadcasts the maker's claim of the taker payment, `taker_spend`, again on the taker coin (CRD ch.09 §9.10B,
    /// status note of 2026-12-26). It is the maker's transaction, not the watcher's own: its identifier is not noted,
    /// so neither the job's outcome nor its stored row changes, and it is not published on the transaction-helper
    /// topic. Both answers go to DEBUG: a refusal, for example because the transaction is already known, is the
    /// normal answer.
    async fn send_makers_claim(&self, taker_spend: &[u8]) {
        match self.taker_coin.send_raw(taker_spend).await {
            Ok(txid) => debug!(
                "Watcher {}: the maker's claim of the taker payment sent again: {}",
                self.log_id(),
                txid
            ),
            Err(e) => debug!(
                "Watcher {}: the maker's claim of the taker payment was not taken again: {}",
                self.log_id(),
                e
            ),
        }
    }

    /// The resend of the maker's claim of the taker payment at a round after the first (status note of 2026-12-26):
    /// one look at the claim's finality unless it answered final before, and a send while it is not final. The look
    /// searches the taker payment `payment` first, and the claim sent is the current one (status note of 2027-01-01).
    async fn resend_makers_claim(&mut self, finality: &mut ClaimFinality, payment: &[u8]) {
        if !finality.is_final(self, payment).await {
            self.send_makers_claim(finality.claim()).await;
        }
    }

    /// Whether the job has acted (CRD ch.09 §9.10B, status note of 2026-12-27): it noted a transaction of its own, its
    /// claim of the maker payment or its refund of the taker payment, as the coin accepted it in this run or as the
    /// stored row held it on a resume. The resend of the maker's claim is never noted and does not count.
    fn has_acted(&self) -> bool { self.own_tx_id.is_some() }

    /// One look at the maker payment in the wait that follows the taker payment after a claim, from the refund deadline
    /// on (status notes of 2026-12-27): the payment is fetched into `maker_payment` when it is not fetched yet, then its
    /// spend is searched with the claim's redeem script. `Err` is a refusal of the fetch or of the search, which stops
    /// the job. A refund of the maker payment found and not final answers [`MakerLook::Unknown`], which holds a refund
    /// as any unknown answer does, and is an open spend for `back_off` (status note of 2026-12-30).
    async fn look_at_maker_payment(
        &mut self,
        maker_payment: &mut Option<Vec<u8>>,
        redeem_script: &[u8],
        back_off: &mut BackOff,
    ) -> Result<MakerLook, String> {
        let payment = match maker_payment {
            Some(payment) => payment.clone(),
            None => {
                let Ok(hash) = <[u8; 32]>::try_from(self.data.maker_payment_hash.as_slice()) else {
                    debug!(
                        "Watcher {}: the maker-payment identifier is not 32 bytes and cannot be fetched",
                        self.log_id()
                    );
                    return Ok(MakerLook::Unknown);
                };
                match self.maker_coin.fetch_maker_payment(hash).await {
                    Ok(WatcherAnswer::Passed(tx)) => {
                        *maker_payment = Some(tx.clone());
                        tx
                    },
                    Ok(WatcherAnswer::Refused(e)) => {
                        return Err(format!("the fetch of the maker payment refused: {e}"))
                    },
                    // A determined answer that the maker payment is not found: it is not claimed.
                    Ok(WatcherAnswer::NotYet(e)) => {
                        debug!("Watcher {}: the maker payment is not found: {}", self.log_id(), e);
                        return Ok(MakerLook::NotSpent);
                    },
                    Ok(WatcherAnswer::Undetermined(e)) | Err(e) => {
                        debug!("Watcher {}: the maker payment is not fetched yet: {}", self.log_id(), e);
                        return Ok(MakerLook::Unknown);
                    },
                }
            },
        };
        match self.search_maker_payment(&payment, redeem_script).await {
            Ok(Spend::Claimed(_)) => Ok(MakerLook::Claimed),
            Ok(Spend::Refunded(spend)) => match self.maker_tx_final(&spend).await {
                true => Ok(MakerLook::Refunded),
                false => {
                    back_off.open();
                    Ok(MakerLook::Unknown)
                },
            },
            Ok(Spend::NotSpent) => Ok(MakerLook::NotSpent),
            Ok(Spend::Refused(e)) => Err(format!("the search of the maker payment refused: {e}")),
            Ok(Spend::NotYet(e) | Spend::Undetermined(e)) | Err(e) => {
                debug!(
                    "Watcher {}: the search of the maker payment gave no answer: {}",
                    self.log_id(),
                    e
                );
                Ok(MakerLook::Unknown)
            },
        }
    }
}

/// What one look at the maker payment answered in the wait that follows the taker payment after a claim, from the
/// refund deadline on (CRD ch.09 §9.10B, status notes of 2026-12-27).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MakerLook {
    /// The maker payment is claimed, in practice by the taker's own claim.
    Claimed,
    /// The maker payment is refunded, and the refund is final at the maker coin's confirmation count.
    Refunded,
    /// A determined answer that the maker payment is not spent, or that the fetch does not find it.
    NotSpent,
    /// No determined answer: a failed or undetermined fetch or search, a spend not readable yet, or a refund of the
    /// maker payment that is not final. It holds a refund for the round. The refund that is not final is also an open
    /// spend for the back-off, which the look notes itself.
    Unknown,
}

/// The finality of the maker's claim of the taker payment at the swap's confirmation count (CRD ch.09 §9.10B, status
/// note of 2026-12-26), the one source of it in the waits that follow the claim, together with the current claim. Once
/// it answered final it is kept, carried from state to state, and never asked again; until then it is asked at most
/// once per round. A resumed job starts with "not known final" and finds out again.
///
/// The status note of 2027-01-01 ("the finality of the maker's claim is read from the current spend of the taker
/// payment"): a claim can be replaced by a variant with another identifier, for example by a fee raise, and a replaced
/// claim never answers final. So a round that needs the finality while the claim is not known final searches the taker
/// payment once, as the wait that follows the taker payment does. A claim found is the current claim: its finality is
/// asked, and it takes the place of the kept claim in that wait and in the states that follow, so the watcher also
/// sends the current claim again and passes it on. Any other answer (the taker payment not spent, a refund of it, an
/// answer that is not clear, or a failed search) leaves the claim not known final for that round, and the kept claim
/// stays. A claim that is not replaced reads as before, because the search finds the same claim.
struct ClaimFinality {
    /// The current claim: the claim the state was given, or the claim a search found in its place.
    claim: Vec<u8>,
    known_final: bool,
    asked_this_round: bool,
}

impl ClaimFinality {
    /// The claim and its finality a state receives from the state before it.
    fn carried(claim: Vec<u8>, known_final: bool) -> ClaimFinality {
        ClaimFinality {
            claim,
            known_final,
            asked_this_round: false,
        }
    }

    /// The current claim.
    fn claim(&self) -> &[u8] { &self.claim }

    /// Starts a round: a claim not known final may be asked once more.
    fn next_round(&mut self) { self.asked_this_round = false; }

    /// Whether the current claim is final: `true` without a look once it answered final, otherwise the answer of this
    /// round's look, taken at the first call of the round. The look searches the taker payment `payment` and carries
    /// the context's search position.
    async fn is_final(&mut self, ctx: &mut WatcherStateMachineCtx, payment: &[u8]) -> bool {
        let mut cursor = ctx.taker_cursor;
        let known_final = self.ask(ctx, payment, &mut cursor).await;
        ctx.taker_cursor = cursor;
        known_final
    }

    /// [`Self::is_final`] on a context held shared, with the search position `cursor` the caller keeps.
    async fn ask(
        &mut self,
        ctx: &WatcherStateMachineCtx,
        payment: &[u8],
        cursor: &mut Option<WatcherSearchCursor>,
    ) -> bool {
        if self.known_final || self.asked_this_round {
            return self.known_final;
        }
        self.asked_this_round = true;
        let spend = match ctx.search_taker_payment_from(payment, *cursor).await {
            Ok(search) => {
                *cursor = search.cursor;
                search.spend
            },
            Err(e) => {
                debug!(
                    "Watcher {}: the search of the taker payment for the finality of the maker's claim failed: {}",
                    ctx.log_id(),
                    e
                );
                return false;
            },
        };
        let Spend::Claimed(current) = spend else {
            debug!(
                "Watcher {}: the search of the taker payment found no claim of it; the maker's claim is not known \
                 final in this round",
                ctx.log_id()
            );
            return false;
        };
        if current != self.claim {
            debug!(
                "Watcher {}: the maker's claim of the taker payment was replaced; the current claim is followed",
                ctx.log_id()
            );
            self.claim = current;
        }
        self.known_final = ctx.taker_tx_final(&self.claim).await;
        self.known_final
    }
}

// ── The back-off from the maker payment's lock time on (CRD ch.09 §9.10B, status note of 2026-12-30) ──

/// A look of a wait whose clear answers [`BackOff`] compares.
#[derive(Clone, Copy)]
enum Look {
    /// The search of the taker payment.
    TakerPayment,
    /// The search of the maker payment, or the look at it.
    MakerPayment,
}

/// A clear answer of a look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seen {
    NotSpent,
    Claimed,
    Refunded,
}

impl Seen {
    /// The clear answer of a search; `None` for an answer that is not clear (a spend not readable yet, an undetermined
    /// search or a refusal).
    fn of(spend: &Spend) -> Option<Seen> {
        match spend {
            Spend::NotSpent => Some(Seen::NotSpent),
            Spend::Claimed(_) => Some(Seen::Claimed),
            Spend::Refunded(_) => Some(Seen::Refunded),
            Spend::NotYet(_) | Spend::Refused(_) | Spend::Undetermined(_) => None,
        }
    }
}

impl MakerLook {
    /// The clear answer of the look; `None` for [`MakerLook::Unknown`].
    fn seen(self) -> Option<Seen> {
        match self {
            MakerLook::Claimed => Some(Seen::Claimed),
            MakerLook::Refunded => Some(Seen::Refunded),
            MakerLook::NotSpent => Some(Seen::NotSpent),
            MakerLook::Unknown => None,
        }
    }
}

/// The pauses of one run of a wait (status note of 2026-12-30); entering a state starts a new run. Before the maker
/// payment's lock time it gives the pause the wait computes, and does not count. From that lock time on, a round that
/// saw an open spend (a spend of either payment not known final) or a change pauses the delayed search interval and
/// sets the count back to one; any other round counts one more and pauses the interval doubled with each count after
/// the first, up to [`BACK_OFF_CAP_SECS`] made longer by the delay share, and never shorter than the interval. So the
/// first round of a run from that lock time on pauses the interval, and each further round that changes nothing
/// doubles the pause, also right after a round that set it back. A change is a clear answer of a look that differs
/// from the last clear answer of the same look in the run; the first clear answer of a run is none.
#[derive(Default)]
struct BackOff {
    /// The rounds counted from the maker payment's lock time on, one for a round that set the count back.
    count: u32,
    /// The last clear answer of each look in this run, by [`Look`].
    last: [Option<Seen>; 2],
    /// This round saw an open spend.
    open: bool,
    /// This round saw a change.
    changed: bool,
    /// The run has paused longer than the interval once.
    paused_long: bool,
}

impl BackOff {
    fn new() -> BackOff { BackOff::default() }

    /// Notes the clear answer `seen` of `look` in this round.
    fn seen(&mut self, look: Look, seen: Seen) {
        let last = &mut self.last[look as usize];
        if last.is_some_and(|last| last != seen) {
            self.changed = true;
        }
        *last = Some(seen);
    }

    /// Notes the answer of a search of `look`, when it is clear.
    fn searched(&mut self, look: Look, spend: &Spend) {
        if let Some(seen) = Seen::of(spend) {
            self.seen(look, seen);
        }
    }

    /// Notes that this round saw an open spend.
    fn open(&mut self) { self.open = true; }

    /// Ends the round at `now` whose pause the wait keeps at the interval. From the maker payment's lock time on it
    /// counts as a round that saw a change: the next round that changes nothing doubles the pause. Before that lock
    /// time it does not count, like any round there, so the first round from that lock time on pauses the interval.
    fn restart(&mut self, ctx: &WatcherStateMachineCtx, now: u64) {
        self.count = u32::from(now >= ctx.timing.maker_lock_time);
        self.open = false;
        self.changed = false;
    }

    /// The pause at the end of the round at `now`, which ends the round. `own` is the pause the wait computes before the
    /// maker payment's lock time; `coin_wait` is the coin's answer of how long the refund has to wait, which from that
    /// lock time on shortens the pause when it is shorter and never lengthens it.
    fn pause(&mut self, ctx: &WatcherStateMachineCtx, now: u64, own: f64, coin_wait: Option<f64>) -> f64 {
        let set_back = std::mem::take(&mut self.open) | std::mem::take(&mut self.changed);
        if now < ctx.timing.maker_lock_time {
            return own;
        }
        let interval = ctx.search_pause();
        let ladder = if set_back {
            self.count = 1;
            interval
        } else {
            self.count = self.count.saturating_add(1);
            doubling_pause_secs(interval, self.count, ctx.delayed_secs(BACK_OFF_CAP_SECS)).max(interval)
        };
        let pause = coin_wait.map_or(ladder, |secs| ladder.min(secs));
        if pause > interval && !std::mem::replace(&mut self.paused_long, true) {
            debug!(
                "Watcher {}: past the maker payment's lock time and nothing changes; the wait backs off to a pause of {} s",
                ctx.log_id(),
                pause
            );
        }
        pause
    }
}

/// The pause of the read of the secret (status note of 2026-12-30): before the maker payment's lock time the pause of
/// the waits that follow the taker payment ([`WatcherStateMachineCtx::follow_pause`]); from that lock time on the
/// back-off, in which the maker's claim is an open spend while it is not known final, its finality asked once per
/// round. That look searches the taker payment `payment` first, and a claim it finds becomes the current claim of
/// `finality`, which the state passes on (status note of 2027-01-01); the read itself keeps reading the claim it was
/// given, because the secret is the same in every variant of the claim. The read holds the context shared, so the
/// search position is kept in `cursor` and put back into the context when the read ends.
struct SecretReadPause<'a> {
    ctx: &'a WatcherStateMachineCtx,
    payment: &'a [u8],
    finality: ClaimFinality,
    cursor: Option<WatcherSearchCursor>,
    back_off: BackOff,
}

impl SecretRereadPause for SecretReadPause<'_> {
    fn pause_after(&mut self, now: u64) -> BoxFuture<'_, f64> {
        async move {
            if now >= self.ctx.timing.maker_lock_time {
                self.finality.next_round();
                if !self.finality.ask(self.ctx, self.payment, &mut self.cursor).await {
                    self.back_off.open();
                }
            }
            self.back_off.pause(self.ctx, now, self.ctx.follow_pause(now), None)
        }
        .boxed()
    }
}

/// The error outcome with the job's text.
fn stop<S>(text: String) -> StateResult<WatcherStateMachineCtx, WatcherResult>
where
    Stopped: TransitionFrom<S>,
    S: State<Ctx = WatcherStateMachineCtx, Result = WatcherResult>,
{
    S::change_state(Stopped {
        result: WatcherResult::StoppedOnError(text),
        quiet: false,
        node_stopping: false,
    })
}

/// Where a maker's claim of the taker payment found by a search leads, in the wait for a spend of the taker payment and
/// in the wait for the refund to become possible (status notes of 2026-12-27 and 2026-12-29): before the taker lock
/// time to the wait for the taker's own claim (item 2.4, B8); from the taker lock time on, a final claim to the claim
/// of the maker payment (one look) and a claim that is not final to the wait that follows the taker payment after a
/// claim, because a refund can still replace it.
async fn claim_found<S>(
    ctx: &WatcherStateMachineCtx,
    payment: Vec<u8>,
    taker_spend: Vec<u8>,
) -> StateResult<WatcherStateMachineCtx, WatcherResult>
where
    WaitForTakerClaim: TransitionFrom<S>,
    SpendMakerPayment: TransitionFrom<S>,
    FollowTakerPayment: TransitionFrom<S>,
    S: State<Ctx = WatcherStateMachineCtx, Result = WatcherResult>,
{
    if ctx.env.now() < ctx.taker_locktime() {
        info!(
            "Watcher {}: the taker payment was claimed before the taker lock time; waiting for the taker's own claim",
            ctx.log_id()
        );
        return S::change_state(WaitForTakerClaim { payment, taker_spend });
    }
    if ctx.taker_tx_final(&taker_spend).await {
        info!(
            "Watcher {}: the taker payment was claimed; claiming for the taker",
            ctx.log_id()
        );
        return S::change_state(SpendMakerPayment {
            payment,
            taker_spend,
            maker_payment: None,
            taker_spend_final: true,
        });
    }
    info!(
        "Watcher {}: the taker payment was claimed and the claim is not final yet; following the taker payment",
        ctx.log_id()
    );
    S::change_state(FollowTakerPayment {
        payment,
        entry: FollowEntry::AfterClaim {
            taker_spend,
            maker_refunded: false,
        },
        refused: false,
    })
}

/// The end of a job whose node is stopping. Its stored row stays not ended, so the job resumes at the next start (CRD
/// ch.09 §9.10B B12).
fn stopping<S>() -> StateResult<WatcherStateMachineCtx, WatcherResult>
where
    Stopped: TransitionFrom<S>,
    S: State<Ctx = WatcherStateMachineCtx, Result = WatcherResult>,
{
    stopping_with::<S>("the node is stopping".to_owned())
}

/// [`stopping`] with the job's text.
fn stopping_with<S>(text: String) -> StateResult<WatcherStateMachineCtx, WatcherResult>
where
    Stopped: TransitionFrom<S>,
    S: State<Ctx = WatcherStateMachineCtx, Result = WatcherResult>,
{
    S::change_state(Stopped {
        result: WatcherResult::StoppedOnError(text),
        quiet: false,
        node_stopping: true,
    })
}

// ── States ───────────────────────────────────────────────────────────

/// Checks the taker fee (CRD ch.09 R10b) with the retry budget, then counts the job (plan D6).
pub(crate) struct ValidateTakerFee;

/// Checks the taker payment (CRD ch.09 §9.10A item 1, §9.10B B7).
pub(crate) struct ValidateTakerPayment;

/// Searches for the spend of the taker payment until the refund start (CRD ch.09 §9.10A item 2).
pub(crate) struct WaitForTakerPaymentSpend {
    payment: Vec<u8>,
}

/// A stored job resumed after its payment check (CRD ch.09 §9.10B B12): fetches the taker payment by its identifier,
/// trying again at the search interval until the job's end, backing off from the maker payment's lock time on (status
/// note of 2026-12-30), then waits for its spend.
pub(crate) struct ResumeTakerPaymentSpend;

/// The claim of the taker payment was found before the taker lock time: waits for the taker's own claim of the maker
/// payment (CRD ch.09 §9.10B B8, plan D3), sending the maker's claim of the taker payment again while it is not final
/// (status note of 2026-12-26). At the end of the wait a final claim leads to the claim of the maker payment, and a
/// claim that is not final to the wait that follows the taker payment after a claim (status note of 2026-12-27). Each
/// look at the claim's finality searches the taker payment first, and the claim it finds is the current claim: the one
/// sent again, asked at the end and passed on (status note of 2027-01-01).
pub(crate) struct WaitForTakerClaim {
    /// The taker payment, for the wait that follows it after a claim.
    payment: Vec<u8>,
    taker_spend: Vec<u8>,
}

/// Reads the secret from the claim of the taker payment, puts it into the claim template and broadcasts it (CRD ch.09
/// §9.10A item 4). The read keeps reading the claim it was given; a claim that a look at its finality found in its
/// place is the one passed on (status note of 2027-01-01).
pub(crate) struct SpendMakerPayment {
    /// The taker payment, passed on for the wait that follows it after a claim (status note of 2026-12-27).
    payment: Vec<u8>,
    taker_spend: Vec<u8>,
    maker_payment: Option<Vec<u8>>,
    /// The claim of the taker payment answered final before (status note of 2026-12-26); passed on, also when the read
    /// of the secret found it final (status note of 2026-12-30).
    taker_spend_final: bool,
}

/// Follows the maker payment until a claim of it and the claim of the taker payment are final (CRD ch.09 §9.10B B8,
/// B9), sending a refused claim again (plan D7) and the maker's claim of the taker payment while it is not final
/// (status note of 2026-12-26). A final refund of the maker payment leads to the wait that follows the taker payment
/// after a claim, marked as entered with the maker payment refunded (status note of 2026-12-27). It pauses as the waits
/// that follow the taker payment, and backs off from the maker payment's lock time on (status note of 2026-12-30). Each
/// look at the finality of the maker's claim searches the taker payment first, and the claim it finds is the current
/// claim: the one the end checks ask, sent again and passed on (status note of 2027-01-01).
pub(crate) struct ConfirmMakerPaymentSpend {
    /// The taker payment, for the wait that follows it after a claim (status note of 2026-12-27).
    payment: Vec<u8>,
    taker_spend: Vec<u8>,
    maker_payment: Option<Vec<u8>>,
    our_claim: Option<Vec<u8>>,
    refused: bool,
    /// The claim of the taker payment answered final in an earlier state (status note of 2026-12-26).
    taker_spend_final: bool,
}

/// Waits for the refundability of the taker payment and broadcasts the refund template (CRD ch.09 §9.10A item 5).
/// Each round searches the taker payment first, and only a determined "not spent" goes on to the refundability check
/// (status note of 2026-12-29): a maker's claim found leads where the wait for the spend would lead, and a refund found
/// to the wait after a refund that the watcher did not send. The pauses are cut like those of the waits that follow
/// the taker payment, and back off from the maker payment's lock time on (status note of 2026-12-30).
pub(crate) struct RefundTakerPayment {
    payment: Vec<u8>,
    /// The job came here because the maker payment was refunded (status note of 2026-12-29): nothing is left to claim,
    /// so a maker's claim of the taker payment that is not final does not hold the refund and is not sent again, and a
    /// final one stops the job with the error outcome.
    maker_refunded: bool,
    /// The round that led here found the maker's claim of the taker payment, not final (only with the maker payment
    /// refunded); otherwise it found the taker payment not spent. The first round has that answer (status note of
    /// 2026-12-30).
    entered_on_claim: bool,
}

/// How the wait that follows the taker payment's output was entered.
enum FollowEntry {
    /// After the watcher's own refund of the taker payment, with the refund's bytes.
    OwnRefund(Vec<u8>),
    /// After a refund of the taker payment that the watcher did not send.
    SeenRefund,
    /// After a maker's claim of the taker payment that was not final where it led to the claim of the maker payment
    /// before (status note of 2026-12-27): `taker_spend` is that claim, and `maker_refunded` marks an entry with the
    /// maker payment already refunded (a final refund seen while the claim of the maker payment was followed), which
    /// looks at the maker payment and applies its refund rules from the first round, whatever the time.
    AfterClaim { taker_spend: Vec<u8>, maker_refunded: bool },
}

impl FollowEntry {
    /// The watcher's own refund, in the form entered after it.
    fn own_refund(&self) -> Option<&[u8]> {
        match self {
            FollowEntry::OwnRefund(refund) => Some(refund),
            FollowEntry::SeenRefund | FollowEntry::AfterClaim { .. } => None,
        }
    }
}

/// Follows the taker payment's output until one spend of it is final (CRD ch.09 §9.10B B8), sending a refused refund
/// again (plan D7). Each round works by the two deadlines (status note of 2026-12-27 on the two deadlines), which
/// replace the help end of the status notes of 2026-12-26 and 2026-12-27. Before the refund deadline it sends the
/// maker's claim of the taker payment again instead of the refund and does not start a refund once it has seen that
/// claim. From the refund deadline on the refund rules apply: the watcher's own refund is sent again, or a refund
/// starts; entered after a claim, the round looks at the maker payment first and starts a refund only when the maker
/// payment is known not to be claimed. A round that sends no refund sends a maker's claim that is not final again.
/// From the claim deadline on, a maker's claim that is not final leads to the claim of the maker payment in every
/// form, unless the maker payment is refunded. A round runs at each deadline, and from the refund deadline up to the
/// maker payment's lock time the rounds come more often; from that lock time on the pauses back off (status note of
/// 2026-12-30). Entered with the maker payment refunded, it looks at the maker payment and applies its refund rules
/// from its first round.
pub(crate) struct FollowTakerPayment {
    payment: Vec<u8>,
    entry: FollowEntry,
    refused: bool,
}

/// Terminal state: watcher is done.
pub(crate) struct Stopped {
    result: WatcherResult,
    /// A job dropped over a limit ends without a line of its own; the drop log has it.
    quiet: bool,
    /// The job ends because the node is stopping: its stored row stays not ended (CRD ch.09 §9.10B B12).
    node_stopping: bool,
}

// ── Transitions ──────────────────────────────────────────────────────

impl TransitionFrom<ValidateTakerFee> for ValidateTakerPayment {}
impl TransitionFrom<ValidateTakerFee> for Stopped {}
impl TransitionFrom<ValidateTakerPayment> for WaitForTakerPaymentSpend {}
impl TransitionFrom<ValidateTakerPayment> for Stopped {}
impl TransitionFrom<ResumeTakerPaymentSpend> for WaitForTakerPaymentSpend {}
impl TransitionFrom<ResumeTakerPaymentSpend> for Stopped {}
impl TransitionFrom<WaitForTakerPaymentSpend> for WaitForTakerClaim {}
impl TransitionFrom<WaitForTakerPaymentSpend> for SpendMakerPayment {}
impl TransitionFrom<WaitForTakerPaymentSpend> for RefundTakerPayment {}
impl TransitionFrom<WaitForTakerPaymentSpend> for FollowTakerPayment {}
impl TransitionFrom<WaitForTakerPaymentSpend> for Stopped {}
impl TransitionFrom<WaitForTakerClaim> for SpendMakerPayment {}
impl TransitionFrom<WaitForTakerClaim> for ConfirmMakerPaymentSpend {}
impl TransitionFrom<WaitForTakerClaim> for FollowTakerPayment {}
impl TransitionFrom<WaitForTakerClaim> for Stopped {}
impl TransitionFrom<SpendMakerPayment> for ConfirmMakerPaymentSpend {}
impl TransitionFrom<SpendMakerPayment> for Stopped {}
impl TransitionFrom<ConfirmMakerPaymentSpend> for FollowTakerPayment {}
impl TransitionFrom<ConfirmMakerPaymentSpend> for Stopped {}
impl TransitionFrom<RefundTakerPayment> for WaitForTakerClaim {}
impl TransitionFrom<RefundTakerPayment> for SpendMakerPayment {}
impl TransitionFrom<RefundTakerPayment> for FollowTakerPayment {}
impl TransitionFrom<RefundTakerPayment> for Stopped {}
impl TransitionFrom<FollowTakerPayment> for SpendMakerPayment {}
impl TransitionFrom<FollowTakerPayment> for ConfirmMakerPaymentSpend {}
impl TransitionFrom<FollowTakerPayment> for RefundTakerPayment {}
impl TransitionFrom<FollowTakerPayment> for Stopped {}

// ── State Implementations ────────────────────────────────────────────

#[async_trait::async_trait]
impl State for ValidateTakerFee {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> StateResult<Self::Ctx, Self::Result> {
        let Ok(taker_fee_hash) = <[u8; 32]>::try_from(ctx.data.taker_fee_hash.as_slice()) else {
            return stop::<Self>("the taker fee identifier is not 32 bytes".to_owned());
        };
        let fee_addr = match ctx.env.fee_addr() {
            Ok(fee_addr) => fee_addr,
            Err(e) => return stop::<Self>(format!("the DEX fee address is not known: {e}")),
        };
        let input = WatcherValidateTakerFeeInput {
            taker_fee_hash,
            sender_pubkey: ctx.publisher.clone(),
            min_block_number: ctx.data.taker_coin_start_block,
            fee_addr,
            lock_duration: ctx.data.lock_duration,
        };

        for attempt in 1..=TAKER_FEE_VALIDATION_ATTEMPTS {
            let reason = match ctx.taker_coin.validate_taker_fee(input.clone()).await {
                Ok(WatcherAnswer::Passed(())) => {
                    // The fee check is over: its slot goes to the next payload, and the job counts from now on.
                    ctx.fee_check_slot = None;
                    info!("Watcher {}: taker fee validated (attempt {})", ctx.log_id(), attempt);
                    return match ctx.jobs.take_job_count(&ctx.publisher, ctx.env.now()) {
                        Ok(count) => {
                            ctx.job_count = Some(count);
                            // The job is stored once it counts (CRD ch.09 §9.10B B12); a dropped job has no row.
                            ctx.store_new_job();
                            Self::change_state(ValidateTakerPayment)
                        },
                        Err(limit) => Self::change_state(Stopped {
                            result: WatcherResult::StoppedOnError(format!("dropped: {}", limit.text())),
                            quiet: true,
                            node_stopping: false,
                        }),
                    };
                },
                Ok(WatcherAnswer::Refused(e)) => return stop::<Self>(format!("the taker fee check refused: {e}")),
                Ok(WatcherAnswer::NotYet(e) | WatcherAnswer::Undetermined(e)) | Err(e) => e,
            };
            warn!(
                "Watcher {}: taker fee validation attempt {}/{} failed: {}",
                ctx.log_id(),
                attempt,
                TAKER_FEE_VALIDATION_ATTEMPTS,
                reason
            );
            if attempt < TAKER_FEE_VALIDATION_ATTEMPTS
                && !ctx.pause(ctx.delayed_secs(TAKER_FEE_VALIDATION_RETRY_SECS)).await
            {
                return stopping::<Self>();
            }
        }

        stop::<Self>(format!(
            "taker fee validation failed after {} attempts",
            TAKER_FEE_VALIDATION_ATTEMPTS
        ))
    }
}

#[async_trait::async_trait]
impl State for ValidateTakerPayment {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> StateResult<Self::Ctx, Self::Result> {
        // Item 1.1: one wait before the first check.
        if !ctx.pause(ctx.delayed_secs(ctx.conf.wait_taker_payment)).await {
            return stopping::<Self>();
        }
        let Ok(payment_tx_hash) = <[u8; 32]>::try_from(ctx.data.taker_payment_hash.as_slice()) else {
            return stop::<Self>("the taker payment identifier is not 32 bytes".to_owned());
        };
        // Position 17 that is not a usable key fails the payment check (CRD ch.09 §9.10B, the second status note of
        // 2026-12-23).
        if let Some(key) = &ctx.data.maker_taker_coin_pub {
            if secp256k1::PublicKey::from_slice(key).is_err() {
                return stop::<Self>(
                    "the taker payment check refused: the maker's taker-coin key of the payload is not a valid public key"
                        .to_owned(),
                );
            }
        }
        let limit = ctx.payment_check_limit();
        // A payment that is not found, not confirmed or not readable is looked at again until the limit (B3, B7); an
        // undetermined read (CRD ch.51 §51.6G R100 items 3 and 9) is logged once at WARN.
        let mut validate_log = WaitLog::new();
        loop {
            let input = WatcherValidatePaymentInput {
                payment_tx_hash,
                taker_payment_refund_preimage: ctx.data.taker_payment_refund_preimage.clone(),
                time_lock: ctx.taker_locktime() as u32,
                taker_pub: ctx.publisher.clone(),
                maker_pub: ctx.data.maker_taker_coin_key().to_vec(),
                secret_hash: ctx.data.secret_hash.clone(),
                confirmations: ctx.data.taker_payment_confirmations,
                requires_notarization: ctx.data.taker_payment_requires_nota == Some(true),
                min_block_number: ctx.data.taker_coin_start_block,
            };
            // The Tendermint family answers an error to this call (its payment checks need the block lock figure).
            // The family has no watchers; watcher support for it must switch this call to
            // `validate_taker_payment_with_block_lock`.
            match ctx.taker_coin.validate_taker_payment(input).await {
                Ok(WatcherAnswer::Passed(payment)) => {
                    info!("Watcher {}: taker payment validated", ctx.log_id());
                    ctx.store_write("the payment check passed", |store, key| {
                        store.set_check(key, StoredCheck::Payment)
                    });
                    return Self::change_state(WaitForTakerPaymentSpend { payment });
                },
                Ok(WatcherAnswer::Refused(e)) => return stop::<Self>(format!("the taker payment check refused: {e}")),
                Ok(WatcherAnswer::Undetermined(e)) => {
                    validate_log.note(
                        &ctx.data.uuid,
                        ctx.taker_coin.coin_ticker(),
                        Read::TakerPaymentCheck,
                        &e,
                    );
                },
                Ok(WatcherAnswer::NotYet(e)) | Err(e) => {
                    debug!("Watcher {}: taker payment not yet valid: {}", ctx.log_id(), e);
                },
            }
            if ctx.env.now() >= limit {
                return stop::<Self>(
                    "the taker payment check gave up at the swap start plus four fifths of the lock duration, made \
                     longer by the job's delay share"
                        .to_owned(),
                );
            }
            if !ctx.pause(ctx.delayed_secs(PAYMENT_CHECK_POLL_SECS)).await {
                return stopping::<Self>();
            }
        }
    }
}

#[async_trait::async_trait]
impl State for ResumeTakerPaymentSpend {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> StateResult<Self::Ctx, Self::Result> {
        let Ok(payment_tx_hash) = <[u8; 32]>::try_from(ctx.data.taker_payment_hash.as_slice()) else {
            return stop::<Self>("the taker payment identifier is not 32 bytes".to_owned());
        };
        // A fetch that failed is tried again at the search interval; the job's end bounds the retries (B9, B12). From the
        // maker payment's lock time on the pause backs off: a fetch gives no clear answer that keeps the state, and no
        // open spend (status note of 2026-12-30).
        let mut fetch_log = WaitLog::new();
        let mut back_off = BackOff::new();
        loop {
            match ctx.taker_coin.fetch_taker_payment(payment_tx_hash).await {
                Ok(WatcherAnswer::Passed(payment)) => {
                    return Self::change_state(WaitForTakerPaymentSpend { payment });
                },
                Ok(WatcherAnswer::Refused(e)) => {
                    return stop::<Self>(format!("the fetch of the taker payment refused: {e}"));
                },
                Ok(WatcherAnswer::Undetermined(e)) => {
                    fetch_log.note(
                        &ctx.data.uuid,
                        ctx.taker_coin.coin_ticker(),
                        Read::TakerPaymentCheck,
                        &e,
                    );
                },
                Ok(WatcherAnswer::NotYet(e)) | Err(e) => {
                    debug!("Watcher {}: the taker payment is not fetched yet: {}", ctx.log_id(), e);
                },
            }
            let pause = back_off.pause(ctx, ctx.env.now(), ctx.search_pause(), None);
            if !ctx.pause(pause).await {
                return stopping::<Self>();
            }
        }
    }
}

#[async_trait::async_trait]
impl State for WaitForTakerPaymentSpend {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> StateResult<Self::Ctx, Self::Result> {
        let refund_start = ctx.refund_start_time();
        // CRD ch.51 §51.6G R100 items 3 and 9: one WARN for a search that could not be determined.
        let mut search_log = WaitLog::new();
        let mut error_log = WaitLog::new();
        // From the maker payment's lock time on every clear answer leaves this wait, so the back-off counts the rounds
        // without one (status note of 2026-12-30).
        let mut back_off = BackOff::new();
        loop {
            match ctx.search_taker_payment(&self.payment).await {
                Ok(Spend::Claimed(taker_spend)) => return claim_found::<Self>(ctx, self.payment, taker_spend).await,
                Ok(Spend::Refunded(_)) => {
                    info!("Watcher {}: the taker payment is refunded; following it", ctx.log_id());
                    return Self::change_state(FollowTakerPayment {
                        payment: self.payment,
                        entry: FollowEntry::SeenRefund,
                        refused: false,
                    });
                },
                Ok(Spend::NotSpent) => {
                    // The refund starts only on a determined "not spent" (CRD ch.51 §51.6G R100 item 3).
                    if refund_may_start(ctx.env.now(), refund_start, true) {
                        info!(
                            "Watcher {}: refund start reached, refunding taker payment",
                            ctx.log_id()
                        );
                        return Self::change_state(RefundTakerPayment {
                            payment: self.payment,
                            maker_refunded: false,
                            entered_on_claim: false,
                        });
                    }
                },
                Ok(Spend::Refused(e)) => return stop::<Self>(format!("the search of the taker payment refused: {e}")),
                Ok(Spend::Undetermined(e)) => {
                    search_log.note(&ctx.data.uuid, ctx.taker_coin.coin_ticker(), Read::Look, &e);
                },
                Ok(Spend::NotYet(e)) => debug!("Watcher {}: the spend is not readable yet: {}", ctx.log_id(), e),
                Err(e) => {
                    error_log.note(&ctx.data.uuid, ctx.taker_coin.coin_ticker(), Read::Look, &e);
                },
            }
            // The status note of 2026-12-27 on the two deadlines: a round runs at the refund start, so the refund
            // starts at that second; from the refund deadline on the rounds come more often, so that an undetermined
            // round at the refund start is tried again before the claim deadline. The short pause ends at the maker
            // payment's lock time, where the back-off begins (status note of 2026-12-30).
            let now = ctx.env.now();
            let mut pause = ctx.search_pause();
            if ctx.short_pause_at(now) {
                pause = pause.min(ctx.timing.deadline_poll_secs());
            }
            if now < refund_start {
                pause = pause.min((refund_start - now) as f64);
            }
            let pause = back_off.pause(ctx, now, pause, None);
            if !ctx.pause(pause).await {
                return stopping::<Self>();
            }
        }
    }
}

#[async_trait::async_trait]
impl State for WaitForTakerClaim {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> StateResult<Self::Ctx, Self::Result> {
        let wait_end = ctx.maker_spend_wait_end();
        let redeem_script = match ctx.claim_redeem_script() {
            Ok(script) => script,
            Err(e) => return stop::<Self>(format!("the claim template cannot be used: {e}")),
        };
        let mut maker_payment = None;
        // The status note of 2026-12-26: the maker's claim of the taker payment is sent again from the second round on
        // while it is not final; its finality goes on to the next state. The claim sent, asked and passed on is the
        // current one that the look's search of the taker payment found (status note of 2027-01-01).
        let mut claim_finality = ClaimFinality::carried(self.taker_spend, false);
        let mut first_round = true;
        loop {
            claim_finality.next_round();
            let now = ctx.env.now();
            if now >= wait_end {
                // The status note of 2026-12-27: a final claim leads to the claim of the maker payment at once; the
                // kept answer, or this round's one look.
                if claim_finality.is_final(ctx, &self.payment).await {
                    info!(
                        "Watcher {}: the taker did not claim the maker payment in time; claiming for it",
                        ctx.log_id()
                    );
                    return Self::change_state(SpendMakerPayment {
                        payment: self.payment,
                        taker_spend: claim_finality.claim,
                        maker_payment,
                        taker_spend_final: true,
                    });
                }
                // The status note of 2026-12-27 on the two deadlines (decision of 2026-12-28): a wait whose end, with
                // its delay, comes before the taker lock time claims at once on a claim that is not final either: no
                // refund of the taker payment can replace that claim before the taker lock time. The test is the time,
                // not the factor.
                if wait_end < ctx.taker_locktime() {
                    info!(
                        "Watcher {}: the taker did not claim the maker payment in time, before the taker lock time; \
                         claiming for it",
                        ctx.log_id()
                    );
                    return Self::change_state(SpendMakerPayment {
                        payment: self.payment,
                        taker_spend: claim_finality.claim,
                        maker_payment,
                        taker_spend_final: false,
                    });
                }
                info!(
                    "Watcher {}: the taker did not claim the maker payment in time and the claim of the taker payment \
                     is not final yet; following the taker payment",
                    ctx.log_id()
                );
                return Self::change_state(FollowTakerPayment {
                    payment: self.payment,
                    entry: FollowEntry::AfterClaim {
                        taker_spend: claim_finality.claim,
                        maker_refunded: false,
                    },
                    refused: false,
                });
            }
            // B8: a failed fetch is tried again at the search interval until the wait ends.
            if maker_payment.is_none() {
                match ctx.fetch_maker_payment().await {
                    Ok(fetched) => maker_payment = fetched,
                    Err(e) => return stop::<Self>(format!("the fetch of the maker payment refused: {e}")),
                }
            }
            if let Some(payment) = maker_payment.clone() {
                match ctx.search_maker_payment(&payment, &redeem_script).await {
                    Ok(Spend::Claimed(_) | Spend::Refunded(_)) => {
                        info!(
                            "Watcher {}: the maker payment is spent; following its spend",
                            ctx.log_id()
                        );
                        return Self::change_state(ConfirmMakerPaymentSpend {
                            payment: self.payment,
                            taker_spend: claim_finality.claim,
                            maker_payment: Some(payment),
                            our_claim: None,
                            refused: false,
                            taker_spend_final: claim_finality.known_final,
                        });
                    },
                    Ok(Spend::Refused(e)) => {
                        return stop::<Self>(format!("the search of the maker payment refused: {e}"))
                    },
                    Ok(Spend::NotSpent | Spend::NotYet(_) | Spend::Undetermined(_)) => (),
                    Err(e) => debug!(
                        "Watcher {}: the search of the maker payment failed: {}",
                        ctx.log_id(),
                        e
                    ),
                }
            }
            if !first_round {
                ctx.resend_makers_claim(&mut claim_finality, &self.payment).await;
            }
            first_round = false;
            let step = ctx.search_pause().min((wait_end - now) as f64);
            if !ctx.pause(step).await {
                return stopping::<Self>();
            }
        }
    }
}

#[async_trait::async_trait]
impl State for SpendMakerPayment {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> StateResult<Self::Ctx, Self::Result> {
        let env = ctx.env.clone();
        let now = || env.now();
        let sleep = |secs: f64| env.sleep(secs);
        let pace = SecretWaitPace {
            step_secs: ctx.search_pause(),
            now_secs: &now,
            sleep: &sleep,
        };
        // The status note of 2026-12-30: the read paces as the waits that follow the taker payment, and backs off from
        // the maker payment's lock time on once the claim is known final. The look at the claim's finality searches the
        // taker payment first (status note of 2027-01-01).
        let mut reread = SecretReadPause {
            ctx,
            payment: &self.payment,
            finality: ClaimFinality::carried(self.taker_spend.clone(), self.taker_spend_final),
            cursor: ctx.taker_cursor,
            back_off: BackOff::new(),
        };
        let ended = wait_for_secret(
            &ctx.data.uuid,
            ctx.taker_coin.coin_ticker(),
            ctx.job_end(),
            &pace,
            &mut reread,
            || ctx.env.is_stopping(),
            || ctx.taker_coin.spend_secret(&ctx.data.secret_hash, &self.taker_spend),
        )
        .await;
        // A finality the read asked for and found goes on with the claim, the current one.
        let SecretReadPause { finality, cursor, .. } = reread;
        ctx.taker_cursor = cursor;
        let secret = match ended {
            SecretWait::Read(secret) => secret,
            SecretWait::Failed(e) => return stop::<Self>(format!("failed to extract secret: {e}")),
            SecretWait::AtLimit(reason) => {
                return stop::<Self>(watcher_secret_limit_text(ctx.taker_coin.coin_ticker(), &reason))
            },
            SecretWait::Stopping => {
                return stopping_with::<Self>(
                    "the node is stopping; the wait for the secret of the spend ends".to_owned(),
                )
            },
        };
        let Ok(secret) = <[u8; 32]>::try_from(secret.as_slice()) else {
            return stop::<Self>("the secret is not 32 bytes".to_owned());
        };
        let claim = match ctx
            .maker_coin
            .insert_secret(&ctx.data.maker_payment_spend_preimage, &secret)
        {
            Ok(claim) => claim,
            Err(e) => return stop::<Self>(format!("the claim template cannot take the secret: {e}")),
        };
        let refused = ctx.send_and_publish(true, &claim, "claim of the maker payment").await;
        Self::change_state(ConfirmMakerPaymentSpend {
            payment: self.payment,
            taker_spend: finality.claim,
            maker_payment: self.maker_payment,
            our_claim: Some(claim),
            refused,
            taker_spend_final: finality.known_final,
        })
    }
}

#[async_trait::async_trait]
impl State for ConfirmMakerPaymentSpend {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> StateResult<Self::Ctx, Self::Result> {
        let redeem_script = match ctx.claim_redeem_script() {
            Ok(script) => script,
            Err(e) => return stop::<Self>(format!("the claim template cannot be used: {e}")),
        };
        let mut maker_payment = self.maker_payment;
        // The first round follows the send at once; a refused claim is sent again from the next round on.
        let mut first_round = true;
        // The finality of the claim of the taker payment, for the end checks and for the resend of the maker's claim
        // (status note of 2026-12-26), with the current claim that the look's search of the taker payment found (status
        // note of 2027-01-01).
        let mut claim_finality = ClaimFinality::carried(self.taker_spend, self.taker_spend_final);
        // Before the claim of the taker payment answered final, a reorganization that replaces it with a refund leaves
        // this wait running to the job's end (rare, and bounded by B9); after that, the end checks use the kept answer
        // (status note of 2026-12-26, "When it stops").
        // The status note of 2026-12-30: before the maker payment's lock time the pause is that of the waits that follow
        // the taker payment, with a round at each deadline still ahead; from that lock time on it backs off. The clear
        // answers are those of the search of the maker payment; a spend of it found and not final, or the claim of the
        // taker payment not known final, is an open spend.
        let mut back_off = BackOff::new();
        loop {
            claim_finality.next_round();
            if maker_payment.is_none() {
                match ctx.fetch_maker_payment().await {
                    Ok(fetched) => maker_payment = fetched,
                    Err(e) => return stop::<Self>(format!("the fetch of the maker payment refused: {e}")),
                }
            }
            let found = match maker_payment.clone() {
                Some(payment) => Some(ctx.search_maker_payment(&payment, &redeem_script).await),
                None => None,
            };
            let mut resend = self.refused && found.is_none() && !first_round;
            if let Some(Ok(spend)) = &found {
                back_off.searched(Look::MakerPayment, spend);
                // A spend that is final and settles the job leaves below; any other is not final yet.
                if matches!(spend, Spend::Claimed(_) | Spend::Refunded(_)) {
                    back_off.open();
                }
            }
            match found {
                Some(Ok(Spend::Claimed(spend))) => {
                    if ctx.maker_tx_final(&spend).await && claim_finality.is_final(ctx, &self.payment).await {
                        let result = if ctx.is_own(ctx.maker_coin.as_ref(), self.our_claim.as_deref(), &spend) {
                            WatcherResult::ClaimedByWatcher
                        } else {
                            WatcherResult::ClaimedByTaker
                        };
                        return Self::change_state(Stopped {
                            result,
                            quiet: false,
                            node_stopping: false,
                        });
                    }
                },
                // The status note of 2026-12-27: the claim of the maker payment, the watcher's own or the taker's, lost
                // to the maker's refund. The wait that follows the taker payment after a claim refunds it (at once for
                // a job that has acted), or ends the job when the maker's claim of the taker payment is final.
                Some(Ok(Spend::Refunded(spend))) => {
                    if ctx.maker_tx_final(&spend).await {
                        info!(
                            "Watcher {}: the maker payment was refunded; following the taker payment",
                            ctx.log_id()
                        );
                        return Self::change_state(FollowTakerPayment {
                            payment: self.payment,
                            entry: FollowEntry::AfterClaim {
                                taker_spend: claim_finality.claim,
                                maker_refunded: true,
                            },
                            refused: false,
                        });
                    }
                },
                // A determined "not spent" in a later round: the claim is sent again, refused or accepted (an accepted
                // claim can be dropped from the backend's mempool).
                Some(Ok(Spend::NotSpent)) => resend = !first_round,
                Some(Ok(Spend::Refused(e))) => {
                    return stop::<Self>(format!("the search of the maker payment refused: {e}"))
                },
                Some(Ok(Spend::NotYet(_) | Spend::Undetermined(_))) => (),
                Some(Err(e)) => debug!(
                    "Watcher {}: the search of the maker payment failed: {}",
                    ctx.log_id(),
                    e
                ),
                None => (),
            }
            // The watcher's own claim settles the job once final, also when the maker payment was never fetched (the
            // claim after D3's wait) and its spend cannot be searched; a final claim also ends D7's resend.
            if let Some(claim) = self.our_claim.as_deref() {
                if ctx.maker_tx_final(claim).await && claim_finality.is_final(ctx, &self.payment).await {
                    return Self::change_state(Stopped {
                        result: WatcherResult::ClaimedByWatcher,
                        quiet: false,
                        node_stopping: false,
                    });
                }
            }
            // Plan D7 and the resend after acceptance: the claim is sent again until it is in the chain, someone else
            // spent the output or the job ends; it is not published again.
            if let (true, Some(claim)) = (resend, self.our_claim.as_deref()) {
                ctx.resend(true, claim, "claim of the maker payment").await;
            }
            // The status note of 2026-12-26: the maker's claim of the taker payment is sent again while it is not
            // final, whether the claim of the maker payment is the watcher's own or the taker's.
            if !first_round {
                ctx.resend_makers_claim(&mut claim_finality, &self.payment).await;
            }
            first_round = false;
            if !claim_finality.known_final {
                back_off.open();
            }
            let now = ctx.env.now();
            let pause = back_off.pause(ctx, now, ctx.follow_pause(now), None);
            if !ctx.pause(pause).await {
                return stopping::<Self>();
            }
        }
    }
}

#[async_trait::async_trait]
impl State for RefundTakerPayment {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> StateResult<Self::Ctx, Self::Result> {
        debug_assert!(
            !self.entered_on_claim || self.maker_refunded,
            "the refund wait is entered on a claim only with the maker payment refunded"
        );
        // Wait until the timelock has actually expired (MTP for UTXO chains).
        let locktime = ctx.taker_locktime();
        // The watcher's refund has no deadline of its own: an undetermined chain time is read again until it is
        // determined, with one WARN (CRD ch.51 §51.6G R100 item 3).
        let mut gate_log = WaitLog::new();
        // The status note of 2026-12-29: each round searches the taker payment first, with one WARN for a search that
        // could not be determined, as in the wait for the spend.
        let mut search_log = WaitLog::new();
        let mut error_log = WaitLog::new();
        // Every wait that leads here does so on a round whose search found a determined "not spent" (or, with the
        // maker payment refunded, a claim that is not final), so the first round goes on to the refundability check
        // with that answer. A claim that two backends see differently thus moves the job between this wait and the
        // wait after a claim at most once per round, never without a pause (status note of 2026-12-29).
        let mut first_round = true;
        // From the maker payment's lock time on a round that sends no refund backs off (status note of 2026-12-30): the
        // clear answers are those of the search of the taker payment, the first round's the answer that led here; the
        // maker's claim found not final with the maker payment refunded is an open spend.
        let mut back_off = BackOff::new();
        loop {
            // Only a determined "not spent", or with the maker payment refunded a maker's claim that is not final, goes
            // on to the refundability check in this round. Any other answer sends no refund in this round, also when
            // the coin would let it go (maintainer decision of 2026-12-29).
            // The first round goes on with the answer that led here, without a search of its own.
            let searched = match std::mem::take(&mut first_round) {
                true => None,
                false => Some(ctx.search_taker_payment(&self.payment).await),
            };
            match &searched {
                None if self.entered_on_claim => {
                    back_off.seen(Look::TakerPayment, Seen::Claimed);
                    back_off.open();
                },
                None => back_off.seen(Look::TakerPayment, Seen::NotSpent),
                Some(Ok(spend)) => back_off.searched(Look::TakerPayment, spend),
                Some(Err(_)) => (),
            }
            let to_gate = match searched {
                None => true,
                // Where the wait for the spend leads with the same answer at this time.
                Some(Ok(Spend::Claimed(taker_spend))) if !self.maker_refunded => {
                    return claim_found::<Self>(ctx, self.payment, taker_spend).await;
                },
                // The maker payment is gone: a final claim leaves nothing to do, and a claim that is not final does not
                // hold the refund and is not sent again.
                Some(Ok(Spend::Claimed(taker_spend))) => {
                    if ctx.taker_tx_final(&taker_spend).await {
                        return stop::<Self>(
                            "the maker payment was refunded and the maker's claim of the taker payment is final; \
                             nothing is left to claim"
                                .to_owned(),
                        );
                    }
                    back_off.open();
                    true
                },
                Some(Ok(Spend::Refunded(_))) => {
                    info!(
                        "Watcher {}: the taker payment is refunded while the refund waits; following it",
                        ctx.log_id()
                    );
                    return Self::change_state(FollowTakerPayment {
                        payment: self.payment,
                        entry: FollowEntry::SeenRefund,
                        refused: false,
                    });
                },
                Some(Ok(Spend::NotSpent)) => true,
                Some(Ok(Spend::Refused(e))) => {
                    return stop::<Self>(format!("the search of the taker payment refused: {e}"))
                },
                Some(Ok(Spend::Undetermined(e))) => {
                    search_log.note(&ctx.data.uuid, ctx.taker_coin.coin_ticker(), Read::Look, &e);
                    false
                },
                Some(Ok(Spend::NotYet(e))) => {
                    debug!("Watcher {}: the spend is not readable yet: {}", ctx.log_id(), e);
                    false
                },
                Some(Err(e)) => {
                    error_log.note(&ctx.data.uuid, ctx.taker_coin.coin_ticker(), Read::Look, &e);
                    false
                },
            };
            // The pause of the waits that follow the taker payment (status note of 2026-12-29): the search interval,
            // shorter from the refund deadline on, and a round at each deadline; further cut by the coin's answer. From
            // the maker payment's lock time on the back-off's pause, which the coin's answer only shortens; the retry
            // pause after a failed check applies only before that lock time (status note of 2026-12-30).
            let mut pause = None;
            let mut coin_wait = None;
            if to_gate {
                match ctx.taker_coin.can_refund(locktime).await {
                    Ok(CanRefundHtlc::CanRefundNow) => {
                        let refund = ctx.data.taker_payment_refund_preimage.clone();
                        let refused = ctx
                            .send_and_publish(false, &refund, "refund of the taker payment")
                            .await;
                        return Self::change_state(FollowTakerPayment {
                            payment: self.payment,
                            entry: FollowEntry::OwnRefund(refund),
                            refused,
                        });
                    },
                    // A length the coin's answer gives is not delayed (status note of 2026-12-27 on the two deadlines).
                    Ok(CanRefundHtlc::HaveToWait(secs)) => {
                        debug!("Watcher {}: waiting {}s before refund is possible", ctx.log_id(), secs);
                        pause = Some(secs as f64);
                        coin_wait = Some(secs as f64);
                    },
                    Err(e) => {
                        if is_undetermined(&e) {
                            gate_log.note(&ctx.data.uuid, ctx.taker_coin.coin_ticker(), Read::Gate, &e);
                        } else {
                            error!("Watcher {}: can_refund_htlc error: {}", ctx.log_id(), e);
                        }
                        pause = Some(ctx.delayed_secs(REFUND_GATE_RETRY_SECS));
                    },
                }
            }
            let now = ctx.env.now();
            let follow = ctx.follow_pause(now);
            let pause = back_off.pause(ctx, now, pause.map_or(follow, |pause| pause.min(follow)), coin_wait);
            if !ctx.pause(pause).await {
                return stopping::<Self>();
            }
        }
    }
}

#[async_trait::async_trait]
impl State for FollowTakerPayment {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> StateResult<Self::Ctx, Self::Result> {
        let mut search_log = WaitLog::new();
        // The first round follows the send at once; a refused refund is sent again from the next round on.
        let mut first_round = true;
        // The two deadlines (status note of 2026-12-27 on the two deadlines), which replace the help end of the status
        // notes of 2026-12-26 and 2026-12-27: before the refund deadline no refund is started or sent again once the
        // maker's claim was seen; from the claim deadline on a maker's claim that is not final leads to the claim of
        // the maker payment.
        let (refund_deadline, claim_deadline) = (ctx.refund_deadline(), ctx.claim_deadline());
        // The last maker's claim of the taker payment seen not final in this run of the state (status note of
        // 2026-12-26 "after a refund, the watcher helps the maker's claim until a time bound"). It starts empty at
        // each entry, also on a resume and after a claim (status note of 2026-12-27), so the first send of the claim
        // comes one search interval after it was first seen in this run, and after a resume one interval after it is
        // seen again.
        let mut last_claim: Option<Vec<u8>> = None;
        // The form entered after a claim (status note of 2026-12-27): the claim it was entered with, and whether it was
        // entered with the maker payment refunded.
        let (entry_claim, entered_refunded) = match &self.entry {
            FollowEntry::AfterClaim {
                taker_spend,
                maker_refunded,
            } => (Some(taker_spend.clone()), *maker_refunded),
            FollowEntry::OwnRefund(_) | FollowEntry::SeenRefund => (None, false),
        };
        // The maker payment once fetched, for the look at it from the refund deadline on in the form after a claim.
        let mut maker_payment: Option<Vec<u8>> = None;
        // In the form entered with the maker payment refunded: the previous round's look found the maker payment
        // claimed. Only a second such look in a row hands over to the wait for the claims to be final, one search
        // interval later, so two backends that disagree cannot make the two waits hand over to each other without a
        // pause (status note of 2026-12-27).
        let mut claimed_last_round = false;
        // From the maker payment's lock time on the pause backs off (status note of 2026-12-30): the clear answers are
        // those of the search of the taker payment and of the looks at the maker payment; a claim or a refund of the
        // taker payment found and not final, and a refund of the maker payment found and not final (which the look
        // answers as unknown), are open spends.
        let mut back_off = BackOff::new();
        loop {
            let now = ctx.env.now();
            let (refund_phase, claim_phase) = (now >= refund_deadline, now >= claim_deadline);
            // What the round sends again, never both: the watcher's refund (plan D7) or the last claim seen.
            let mut resend = false;
            let mut send_claim = false;
            // The form after a refund that the watcher did not send starts its refund in this round.
            let mut start_refund = false;
            // This round's search found the maker's claim of the taker payment, not final.
            let mut round_saw_claim = false;
            // The status note of 2026-12-27, in the form after a claim from the refund deadline on, and from its first
            // round in the form entered with the maker payment refunded: the round looks at the maker payment first.
            // `None` in every other round.
            let mut maker_look = None;
            if let (Some(entry_claim), true) = (entry_claim.as_ref(), entered_refunded || refund_phase) {
                let redeem_script = match ctx.claim_redeem_script() {
                    Ok(script) => script,
                    Err(e) => return stop::<Self>(format!("the claim template cannot be used: {e}")),
                };
                match ctx
                    .look_at_maker_payment(&mut maker_payment, &redeem_script, &mut back_off)
                    .await
                {
                    // The marked form waits one search interval before it hands over; the round sends nothing.
                    Ok(MakerLook::Claimed) if entered_refunded && !claimed_last_round => {
                        claimed_last_round = true;
                        debug!(
                            "Watcher {}: the refunded maker payment reads claimed; looking again in one search \
                             interval",
                            ctx.log_id()
                        );
                        first_round = false;
                        back_off.seen(Look::MakerPayment, Seen::Claimed);
                        back_off.restart(ctx, ctx.env.now());
                        if !ctx.pause(ctx.search_pause()).await {
                            return stopping::<Self>();
                        }
                        continue;
                    },
                    // In practice the taker's own claim: the watcher follows it and never starts a refund.
                    Ok(MakerLook::Claimed) => {
                        info!(
                            "Watcher {}: the maker payment is claimed; following its claim",
                            ctx.log_id()
                        );
                        return Self::change_state(ConfirmMakerPaymentSpend {
                            payment: self.payment,
                            taker_spend: last_claim.unwrap_or_else(|| entry_claim.clone()),
                            maker_payment,
                            our_claim: None,
                            refused: false,
                            taker_spend_final: false,
                        });
                    },
                    Ok(look) => {
                        claimed_last_round = false;
                        if let Some(seen) = look.seen() {
                            back_off.seen(Look::MakerPayment, seen);
                        }
                        maker_look = Some(look);
                    },
                    Err(e) => return stop::<Self>(e),
                }
            }
            // The maker payment is gone: nothing is left to claim, and the refund is the taker's only way back.
            let maker_refunded = entered_refunded || maker_look == Some(MakerLook::Refunded);
            let searched = ctx.search_taker_payment(&self.payment).await;
            if let Ok(spend) = &searched {
                back_off.searched(Look::TakerPayment, spend);
                // A claim or a refund that does not leave this wait below is not final.
                if matches!(spend, Spend::Claimed(_) | Spend::Refunded(_)) {
                    back_off.open();
                }
            }
            match searched {
                Ok(Spend::Refunded(spend)) => {
                    if ctx.taker_tx_final(&spend).await {
                        let result = if ctx.is_own_refund(self.entry.own_refund(), &spend) {
                            WatcherResult::RefundedByWatcher
                        } else {
                            WatcherResult::RefundedByTaker
                        };
                        return Self::change_state(Stopped {
                            result,
                            quiet: false,
                            node_stopping: false,
                        });
                    }
                },
                // B8: once the maker's claim is final it has won, and the watcher claims the maker payment for the
                // taker, at any time. Before that the claim can still lose to the refund, and a claim of the maker
                // payment then could give the taker both payments: before the claim deadline the watcher keeps
                // following. Before the refund deadline it sends the claim again from its second sighting in this run
                // on, not its refund; from the refund deadline on it resends its refund as B8 says (status note of
                // 2026-12-26) and sends the claim again in a round that sends no refund. From the claim deadline on it
                // claims the maker payment at once in every form, unless the maker payment is refunded (status notes
                // of 2026-12-27).
                Ok(Spend::Claimed(taker_spend)) => {
                    if ctx.taker_tx_final(&taker_spend).await {
                        if maker_refunded {
                            return stop::<Self>(
                                "the maker payment was refunded and the maker's claim of the taker payment is final; \
                                 nothing is left to claim"
                                    .to_owned(),
                            );
                        }
                        info!(
                            "Watcher {}: the taker payment was claimed after all; claiming for the taker",
                            ctx.log_id()
                        );
                        // The claim has just answered final: it is not looked at or sent again (status note of
                        // 2026-12-26). A maker payment fetched by the look is passed on.
                        return Self::change_state(SpendMakerPayment {
                            payment: self.payment,
                            taker_spend,
                            maker_payment,
                            taker_spend_final: true,
                        });
                    }
                    if maker_refunded {
                        // The maker's claim that is not final does not hold this refund: the maker payment is gone. The
                        // claim is not sent again: it could only take the taker payment as well.
                        if ctx.has_acted() || refund_may_start(now, ctx.refund_start_time(), true) {
                            info!(
                                "Watcher {}: the maker payment is refunded; refunding the taker payment",
                                ctx.log_id()
                            );
                            return Self::change_state(RefundTakerPayment {
                                payment: self.payment,
                                maker_refunded: true,
                                entered_on_claim: true,
                            });
                        }
                    } else if claim_phase {
                        // No gate on a look: if the taker already claimed, the send fails and the next state finds
                        // the taker's claim.
                        info!(
                            "Watcher {}: the claim deadline has passed and the claim of the taker payment is not final \
                             yet; claiming for the taker",
                            ctx.log_id()
                        );
                        return Self::change_state(SpendMakerPayment {
                            payment: self.payment,
                            taker_spend,
                            maker_payment,
                            taker_spend_final: false,
                        });
                    } else {
                        // From the refund deadline on, a refused refund of the watcher's own is sent again; a round
                        // that sends no refund sends the claim again, as before the refund deadline.
                        resend = refund_phase && self.refused && !first_round && self.entry.own_refund().is_some();
                        send_claim = !resend && last_claim.is_some();
                    }
                    // A claim may be replaced, for example by a fee bump: the latest one seen is the one sent.
                    last_claim = Some(taker_spend);
                    round_saw_claim = true;
                },
                // A claim seen in an earlier round has no time limit and stays valid: before the refund deadline it is
                // sent again, and the watcher neither resends its refund nor starts one. A round that looked at the
                // maker payment never sends it.
                Ok(Spend::NotSpent) if maker_look.is_none() && last_claim.is_some() && !refund_phase => {
                    send_claim = true
                },
                Ok(Spend::NotSpent) => match (&self.entry, maker_look) {
                    // A determined "not spent" in a later round: the refund is sent again, refused or accepted.
                    (FollowEntry::OwnRefund(_), _) => resend = !first_round,
                    // The taker's refund that was seen is gone: the watcher refunds once the refund may start.
                    (FollowEntry::SeenRefund, _) if refund_may_start(now, ctx.refund_start_time(), true) => {
                        start_refund = true;
                    },
                    (FollowEntry::SeenRefund, _) => (),
                    // After a claim, no refund starts before the refund deadline (unless entered with the maker payment
                    // refunded, which looks at it from the first round).
                    (FollowEntry::AfterClaim { .. }, None) => (),
                    // From the refund deadline on, or with the maker payment refunded: at once when the maker payment
                    // is refunded and the job has acted, once the refund may start when it is refunded or determined
                    // not spent; an unknown answer holds the refund for this round.
                    (FollowEntry::AfterClaim { .. }, Some(look)) => {
                        let may_start = refund_may_start(now, ctx.refund_start_time(), true);
                        let starts = match maker_refunded {
                            true => ctx.has_acted() || may_start,
                            false => look == MakerLook::NotSpent && may_start,
                        };
                        if starts {
                            info!(
                                "Watcher {}: the maker payment is not claimed; refunding the taker payment",
                                ctx.log_id()
                            );
                            // The refund wait knows whether the maker payment is refunded (status note of
                            // 2026-12-29); after the look "not spent" it looks for the maker's claim again.
                            return Self::change_state(RefundTakerPayment {
                                payment: self.payment,
                                maker_refunded,
                                entered_on_claim: false,
                            });
                        }
                    },
                },
                Ok(Spend::Refused(e)) => return stop::<Self>(format!("the search of the taker payment refused: {e}")),
                Ok(Spend::Undetermined(e)) => {
                    search_log.note(&ctx.data.uuid, ctx.taker_coin.coin_ticker(), Read::Look, &e);
                },
                Ok(Spend::NotYet(_)) => (),
                Err(e) => debug!(
                    "Watcher {}: the search of the taker payment failed: {}",
                    ctx.log_id(),
                    e
                ),
            }
            // The decision of 2026-12-28 ("a refund after a seen claim looks at the maker payment first"): in the forms
            // after a refund, from the refund deadline on and once the maker's claim was seen in this run of the wait,
            // a round sends the watcher's own refund again, or starts a refund, only after a look at the maker payment
            // found it not claimed. A claimed maker payment hands over to the wait for that claim to become final; an
            // answer that is not determined holds the refund for the round, which then sends the maker's claim again
            // if it sees it.
            let look_first = match &self.entry {
                FollowEntry::OwnRefund(_) => resend,
                FollowEntry::SeenRefund => start_refund,
                FollowEntry::AfterClaim { .. } => false,
            };
            if let (true, true, Some(claim)) = (look_first, refund_phase, last_claim.as_ref()) {
                let redeem_script = match ctx.claim_redeem_script() {
                    Ok(script) => script,
                    Err(e) => return stop::<Self>(format!("the claim template cannot be used: {e}")),
                };
                match ctx
                    .look_at_maker_payment(&mut maker_payment, &redeem_script, &mut back_off)
                    .await
                {
                    Ok(look @ (MakerLook::NotSpent | MakerLook::Refunded)) => {
                        if let Some(seen) = look.seen() {
                            back_off.seen(Look::MakerPayment, seen);
                        }
                    },
                    Ok(MakerLook::Claimed) => {
                        info!(
                            "Watcher {}: the maker payment is claimed; following its claim instead of refunding",
                            ctx.log_id()
                        );
                        return Self::change_state(ConfirmMakerPaymentSpend {
                            payment: self.payment,
                            taker_spend: claim.clone(),
                            maker_payment,
                            our_claim: None,
                            refused: false,
                            taker_spend_final: false,
                        });
                    },
                    Ok(MakerLook::Unknown) => {
                        resend = false;
                        start_refund = false;
                        send_claim = round_saw_claim;
                    },
                    Err(e) => return stop::<Self>(e),
                }
            }
            if start_refund {
                return Self::change_state(RefundTakerPayment {
                    payment: self.payment,
                    maker_refunded: false,
                    entered_on_claim: false,
                });
            }
            if let (true, Some(claim)) = (send_claim, last_claim.as_deref()) {
                ctx.send_makers_claim(claim).await;
            } else if let (true, Some(refund)) = (resend, self.entry.own_refund()) {
                // Plan D7 and the resend after acceptance: the refund is sent again until it is in the chain, someone
                // else spent the output or the job ends; it is not published again.
                ctx.resend(false, refund, "refund of the taker payment").await;
            }
            first_round = false;
            let now = ctx.env.now();
            let pause = back_off.pause(ctx, now, ctx.follow_pause(now), None);
            if !ctx.pause(pause).await {
                return stopping::<Self>();
            }
        }
    }
}

#[async_trait::async_trait]
impl LastState for Stopped {
    type Ctx = WatcherStateMachineCtx;
    type Result = WatcherResult;

    async fn on_changed(self: Box<Self>, ctx: &mut Self::Ctx) -> Self::Result {
        match &self.result {
            WatcherResult::ClaimedByWatcher => {
                info!(
                    "Watcher {}: completed — the watcher claimed the maker payment",
                    ctx.log_id()
                )
            },
            WatcherResult::RefundedByWatcher => {
                info!(
                    "Watcher {}: completed — the watcher refunded the taker payment",
                    ctx.log_id()
                )
            },
            WatcherResult::ClaimedByTaker => info!("Watcher {}: completed — the taker claimed", ctx.log_id()),
            WatcherResult::RefundedByTaker => info!("Watcher {}: completed — the taker refunded", ctx.log_id()),
            WatcherResult::StoppedOnError(e) if self.quiet => debug!("Watcher {}: {}", ctx.log_id(), e),
            WatcherResult::StoppedOnError(e) => warn!("Watcher {}: stopped with error: {}", ctx.log_id(), e),
        }
        // The end and the outcome kind are stored, unless the node is stopping: then the row stays not ended and the
        // job resumes at the next start (CRD ch.09 §9.10B B12). A stop can also reach the job as an error of a coin
        // whose client shuts down, so the node's stop flag is read here as well.
        if !self.node_stopping && !ctx.env.is_stopping() {
            let (ended_at, outcome) = (ctx.env.now(), StoredOutcome::of(&self.result));
            ctx.store_write("the job's end", |store, key| store.set_ended(key, ended_at, outcome));
        }
        self.result
    }
}

/// Whether the watcher moves on to the refund: the refund start time has come and the latest search of the taker
/// payment was a determined "not spent" (CRD ch.51 §51.6G R100 item 3). A search that failed or was undetermined
/// keeps the watcher searching.
fn refund_may_start(now_secs: u64, refund_start_secs: u64, latest_search_found_not_spent: bool) -> bool {
    now_secs >= refund_start_secs && latest_search_found_not_spent
}

// ── Entry Points ─────────────────────────────────────────────────────

/// Build the gossipsub topic for watcher messages of a given coin.
pub fn watcher_topic(coin_ticker: &str) -> String { mm2_p2p::pub_sub_topic(WATCHER_PREFIX, coin_ticker) }

/// Handles a received watcher message and answers whether a relay passes it on with its propagate call (CRD ch.09
/// R23, §9.10B B4). Without `is_watcher` the message is not decoded and is passed on. With it, a message that does
/// not decode starts no job and is not passed on, so a relay forwards it once, on receipt (§9.10A item 20.3); a
/// message that decodes is passed on, and its admission and job run in a task of their own, so the answer never waits
/// for them.
pub fn process_watcher_msg(ctx: &MmArc, msg: &[u8]) -> bool { handle_watcher_msg(ctx, msg, spawn) }

/// [`process_watcher_msg`] with the spawner of the admission and job task.
fn handle_watcher_msg(ctx: &MmArc, msg: &[u8], spawn_job: impl FnOnce(BoxFuture<'static, ()>)) -> bool {
    if !is_watcher(ctx) {
        return true;
    }
    let (data, publisher) = match mm2_p2p::decode_signed::<SwapWatcherMsg>(msg) {
        Ok((SwapWatcherMsg::TakerSwapWatcherMsg(data), _raw, publisher)) => (data, publisher.to_bytes().to_vec()),
        Err(e) => {
            // Later message variants pass through a watcher routinely.
            debug!("A watcher message does not decode: {:?}", e);
            return false;
        },
    };
    let jobs = match SwapsContext::from_ctx(ctx) {
        Ok(swaps) => swaps.watcher_jobs.clone(),
        Err(e) => {
            error!("Watcher {}: SwapsContext error: {}", id_for_log(&data.uuid), e);
            return true;
        },
    };
    let env: Arc<dyn WatcherEnv> = Arc::new(NodeEnv { ctx: ctx.clone() });
    spawn_job(
        async move {
            let _ = watch_payload(env, jobs, data, publisher).await;
        }
        .boxed(),
    );
    true
}

/// Admits the payload and runs its job, all under the job's end (CRD ch.09 §9.10B B9): a coin call that never answers
/// does not hold the entry or the counts past it. `None`: the admission refused the payload.
pub(crate) async fn watch_payload(
    env: Arc<dyn WatcherEnv>,
    jobs: Arc<WatcherJobs>,
    data: TakerSwapWatcherData,
    publisher: Vec<u8>,
) -> Option<WatcherResult> {
    let (swap_id, key) = (data.uuid, data.job_key(&publisher));
    let mark = Arc::new(StoreMark::default());
    mark.end.store(data.provisional_job_end(), Ordering::SeqCst);
    let job = admit_and_run(env.clone(), jobs, data, publisher, mark.clone()).boxed();
    run_until_end(env, swap_id, key, mark, job).await
}

/// What a job's stored row is, shared between its state machine and [`run_until_end`].
#[derive(Default)]
pub(crate) struct StoreMark {
    /// The job has a row: written after its fee check, or from the start for a resumed job.
    stored: AtomicBool,
    /// A failed write of the row was logged at WARN already (one WARN per job).
    warned: AtomicBool,
    /// The job's end: [`TakerSwapWatcherData::provisional_job_end`] until the job has read the maker payment's lock
    /// time, then [`JobTiming::job_end`].
    end: AtomicU64,
}

/// Runs `job` until it ends or until the job's end in `mark` (CRD ch.09 §9.10B B9): a later end that the job set once
/// it read the maker payment's lock time is waited for in turn. A job that reaches its end ends with the error outcome,
/// which its row then stores (B12) before the job's entry is released.
async fn run_until_end(
    env: Arc<dyn WatcherEnv>,
    swap_id: Uuid,
    key: JobKey,
    mark: Arc<StoreMark>,
    job: BoxFuture<'static, Option<WatcherResult>>,
) -> Option<WatcherResult> {
    let mut job = job;
    loop {
        let end = mark.end.load(Ordering::SeqCst);
        let job_at_end = match select(job, env.sleep_until(end)).await {
            Either::Left((result, _)) => return result,
            Either::Right(((), job)) => job,
        };
        if mark.end.load(Ordering::SeqCst) > end {
            job = job_at_end;
            continue;
        }
        let job = job_at_end;
        {
            let text = "the job reached its end (the maker payment's lock time plus 30 days) unsettled".to_owned();
            warn!("Watcher {}: stopped with error: {}", id_for_log(&swap_id), text);
            if mark.stored.load(Ordering::SeqCst) {
                if let Some(store) = env.store() {
                    if let Err(e) = store.set_ended(&key, env.now(), StoredOutcome::StoppedOnError) {
                        let level = match mark.warned.swap(true, Ordering::SeqCst) {
                            false => common::log::log_crate::Level::Warn,
                            true => common::log::log_crate::Level::Debug,
                        };
                        common::log::log_crate::log!(
                            level,
                            "Watcher {}: the stored job was not updated (the job's end): {}",
                            id_for_log(&swap_id),
                            e
                        );
                    }
                }
            }
            // Dropping the job releases its entry, its fee-check slot or queue place and its counts.
            drop(job);
            return Some(WatcherResult::StoppedOnError(text));
        }
    }
}

async fn admit_and_run(
    env: Arc<dyn WatcherEnv>,
    jobs: Arc<WatcherJobs>,
    data: TakerSwapWatcherData,
    publisher: Vec<u8>,
    mark: Arc<StoreMark>,
) -> Option<WatcherResult> {
    let admitted = match admit(env.as_ref(), &jobs, &data, &publisher).await {
        Ok(admitted) => admitted,
        // The admission logged these with the reason.
        Err(Refusal::Running | Refusal::StoreRead) => return None,
        Err(refusal) => {
            debug!(
                "Watcher {}: payload not admitted: {:?}",
                id_for_log(&data.uuid),
                refusal
            );
            return None;
        },
    };
    let Admitted {
        taker_coin,
        maker_coin,
        entry,
        reservation,
    } = admitted;
    // The entry is held while the payload waits for its fee-check slot.
    let slot = match reservation {
        FeeCheckReservation::Slot(slot) => slot,
        FeeCheckReservation::Queued(_ticket, receiver) => receiver.await.ok()?,
    };
    info!(
        "Watcher {}: starting watcher for {}/{} swap",
        id_for_log(&data.uuid),
        data.taker_coin,
        data.maker_coin
    );
    // The status note of 2026-12-27 on the two deadlines: the share is drawn and the lock time and the margins are read
    // when the job starts, before its first time limit. A template whose lock time cannot be read stops the job at
    // once, before any send; the job has no stored row yet.
    let timing = match read_job_timing(env.as_ref(), &data, maker_coin.as_ref(), env.draw_delay_share()) {
        Ok(timing) => timing,
        Err(e) => {
            let text = format!("the claim template cannot be used: {e}");
            warn!("Watcher {}: stopped with error: {}", id_for_log(&data.uuid), text);
            return Some(WatcherResult::StoppedOnError(text));
        },
    };
    let conf = env.watcher_conf();
    let machine_ctx = WatcherStateMachineCtx {
        env,
        jobs,
        data,
        conf,
        taker_coin,
        maker_coin,
        publisher,
        fee_check_slot: Some(slot),
        job_count: None,
        taker_cursor: None,
        maker_cursor: None,
        _entry: entry,
        store_mark: mark,
        own_tx_id: None,
        resumed: false,
        timing,
    };
    machine_ctx.log_timing();
    // B9 (decision of 2026-12-28): from here on the job runs until the maker payment's lock time plus 30 days.
    machine_ctx
        .store_mark
        .end
        .store(machine_ctx.job_end(), Ordering::SeqCst);
    Some(StateMachine::from_ctx(machine_ctx).run(ValidateTakerFee).await)
}

// ── Resume and sweep of the stored jobs (CRD ch.09 §9.10B B12) ───────

/// A stored job that a resume started: it runs under the job's end and gives its outcome.
pub(crate) type ResumedJob = BoxFuture<'static, Option<WatcherResult>>;

/// Ends the stored job `row`, which has not resumed and whose end has passed, with the error outcome (B9, B12).
fn end_unresumed(env: &dyn WatcherEnv, store: &dyn WatcherStore, row: &StoredJob, why: &str) {
    info!(
        "Watcher {}: the stored job is ended with the error outcome: {}",
        id_for_log(&row.swap_id),
        why
    );
    if let Err(e) = store.set_ended(&row.key, env.now(), StoredOutcome::StoppedOnError) {
        warn!(
            "Watcher {}: the stored job was not updated (the job's end): {}",
            id_for_log(&row.swap_id),
            e
        );
    }
}

/// Ends the stored job `bad`, which cannot be read and so can never resume, by its key with the error outcome (B12). The
/// failed read is logged with the WARN at most once an hour of [`WatcherJobs::note_store_read_failure`]. A row whose
/// key does not read, or whose end cannot be stored, is skipped and stays.
fn end_unreadable(env: &dyn WatcherEnv, jobs: &WatcherJobs, store: &dyn WatcherStore, bad: &UnreadableJob) {
    let now = env.now();
    jobs.note_store_read_failure(&format!("a stored job cannot be read: {}", bad.reason), now);
    let Some(key) = &bad.key else {
        debug!("Watcher: a stored job that cannot be read is skipped: its key cannot be read");
        return;
    };
    if jobs.holds_entry(key) {
        return;
    }
    match store.set_ended(key, now, StoredOutcome::StoppedOnError) {
        Ok(()) => info!("Watcher: a stored job that cannot be read is ended with the error outcome"),
        Err(e) => debug!(
            "Watcher: a stored job that cannot be read is skipped: its end cannot be stored: {}",
            e
        ),
    }
}

/// One resume pass (B12): starts each stored job that has not ended and has not resumed in this node run, whose end
/// has not passed, whose two coins are enabled and opt in, and whose coins pass the transaction-index condition (CRD
/// ch.09 §9.10B, status note of 2026-12-22). A row refused by a condition stays and is tried again at the next pass;
/// a row whose end has passed, and a row that cannot be read, is ended with the error outcome; the other rows still
/// resume. The node runs a pass at the watcher's start and at each coin registration. Returns the jobs it started,
/// which the caller runs.
pub(crate) async fn resume_stored_jobs(env: Arc<dyn WatcherEnv>, jobs: Arc<WatcherJobs>) -> Vec<ResumedJob> {
    let Some(store) = env.store() else {
        return Vec::new();
    };
    let rows = match store.not_ended() {
        Ok(rows) => rows,
        Err(e) => {
            jobs.note_store_read_failure(&e, env.now());
            return Vec::new();
        },
    };
    let mut started = Vec::new();
    for row in rows {
        let row = match row {
            Ok(row) => row,
            Err(bad) => {
                end_unreadable(env.as_ref(), &jobs, store.as_ref(), &bad);
                continue;
            },
        };
        // A job holding the entry runs (resumed, or ending): it writes its own end.
        if jobs.state.lock().resumed.contains(&row.key) || jobs.holds_entry(&row.key) {
            continue;
        }
        // The job's end is read from the claim template when the job resumes (decision of 2026-12-28), also for a
        // row stored with the earlier end: `resume_stored_job` ends a row whose end passed.
        if let Some(job) = resume_stored_job(&env, &jobs, store.as_ref(), row).await {
            started.push(job);
        }
    }
    started
}

/// Resumes the stored job `row` when its conditions hold; `None` when it does not start now.
async fn resume_stored_job(
    env: &Arc<dyn WatcherEnv>,
    jobs: &Arc<WatcherJobs>,
    store: &dyn WatcherStore,
    row: StoredJob,
) -> Option<ResumedJob> {
    let data = match mm2_p2p::decode_message::<TakerSwapWatcherData>(&row.payload) {
        Ok(data) if data.job_key(&row.key.1) == row.key => data,
        _ => {
            jobs.note_store_read_failure("a stored job's payload cannot be read", env.now());
            end_unresumed(env.as_ref(), store, &row, "its stored payload cannot be read");
            return None;
        },
    };
    let (taker_coin, maker_coin) = match (
        env.find_coin(&row.taker_coin).await,
        env.find_coin(&row.maker_coin).await,
    ) {
        (Ok(Some(taker)), Ok(Some(maker))) if taker.opts_in() && maker.opts_in() => (taker, maker),
        _ => return None,
    };
    // The payment check and the fetches of the payments look transactions up by identifier (status note of
    // 2026-12-22): checked at every resume.
    for coin in [&taker_coin, &maker_coin] {
        match jobs.tx_index_of(coin.as_ref()).await {
            Some(WatcherTxIndex::Kept) => (),
            Some(WatcherTxIndex::NotKept(gap)) => {
                jobs.note_tx_index_refusal(coin.coin_ticker(), gap, env.now());
                return None;
            },
            None => {
                debug!(
                    "Watcher {}: the stored job waits: too many payloads wait for the transaction-index detection of {}",
                    id_for_log(&data.uuid),
                    coin.coin_ticker()
                );
                return None;
            },
        }
    }
    // The status note of 2026-12-27 on the two deadlines: the stored share is used again, and a row stored before it was
    // kept runs with no delay; the lock time and the margins are read again. A template whose lock time cannot be read
    // ends the job with the error outcome, before any send.
    let share = row.delay_share.unwrap_or(0);
    let timing = match read_job_timing(env.as_ref(), &data, maker_coin.as_ref(), share) {
        Ok(timing) => timing,
        Err(e) => {
            end_unresumed(
                env.as_ref(),
                store,
                &row,
                &format!("its claim template cannot be used: {e}"),
            );
            return None;
        },
    };
    // B9 (decision of 2026-12-28): the job's end is the maker payment's lock time plus 30 days, also for a row stored
    // before it was; the stored end is not used.
    let end = timing.job_end();
    if end <= env.now() {
        end_unresumed(env.as_ref(), store, &row, "its end passed before it resumed");
        return None;
    }
    let entry = jobs.take_entry(row.key.clone())?;
    // A row resumes once per node run; a resume refused above does not count.
    if !jobs.state.lock().resumed.insert(row.key.clone()) {
        return None;
    }
    let count = jobs.count_resumed_job(&row.key.1);
    let after = match row.check {
        StoredCheck::Fee => "fee",
        StoredCheck::Payment => "payment",
    };
    info!(
        "Watcher {}: resuming the stored watcher job for {}/{} after its {} check",
        id_for_log(&data.uuid),
        data.taker_coin,
        data.maker_coin,
        after
    );
    // B9 (decision of 2026-12-28): a row stored with an earlier end gets the end its job now runs to, once, so that the
    // listing, the daily sweep and the run agree. A failed write is logged as the job's one WARN; the job goes on.
    let mut warned = false;
    if row.job_end != end {
        if let Err(e) = store.set_job_end(&row.key, end) {
            jobs.state.lock().store_write_warns += 1;
            warn!(
                "Watcher {}: the stored job was not updated (the job's end): {}; the job goes on",
                id_for_log(&data.uuid),
                e
            );
            warned = true;
        }
    }
    let swap_id = data.uuid;
    let mark = Arc::new(StoreMark {
        stored: AtomicBool::new(true),
        warned: AtomicBool::new(warned),
        end: AtomicU64::new(end),
    });
    let machine_ctx = WatcherStateMachineCtx {
        env: env.clone(),
        jobs: jobs.clone(),
        conf: env.watcher_conf(),
        data,
        taker_coin,
        maker_coin,
        publisher: row.key.1.clone(),
        fee_check_slot: None,
        job_count: Some(count),
        taker_cursor: None,
        maker_cursor: None,
        _entry: entry,
        store_mark: mark.clone(),
        own_tx_id: row.own_tx_id,
        resumed: true,
        timing,
    };
    machine_ctx.log_timing();
    let check = row.check;
    // The checks that passed are not run again, and the fee age check of R10b does not apply; the deadlines count
    // from the swap start.
    let job = async move {
        let machine = StateMachine::from_ctx(machine_ctx);
        Some(match check {
            StoredCheck::Fee => machine.run(ValidateTakerPayment).await,
            StoredCheck::Payment => machine.run(ResumeTakerPaymentSpend).await,
        })
    }
    .boxed();
    Some(run_until_end(env.clone(), swap_id, row.key, mark, job).boxed())
}

/// The sweep of the stored jobs (B12): a row that has not resumed (no job holds its entry) and whose end has passed, or
/// that cannot be read, is ended with the error outcome, and a row whose job ended 7 days ago or earlier is deleted.
pub(crate) fn sweep_stored_jobs(env: &dyn WatcherEnv, jobs: &WatcherJobs) {
    let Some(store) = env.store() else {
        return;
    };
    let now = env.now();
    match store.not_ended() {
        Ok(rows) => {
            for row in rows {
                match row {
                    Ok(row) if row.job_end <= now && !jobs.holds_entry(&row.key) => {
                        end_unresumed(env, store.as_ref(), &row, "its end passed before it resumed")
                    },
                    Ok(_) => (),
                    Err(bad) => end_unreadable(env, jobs, store.as_ref(), &bad),
                }
            }
        },
        Err(e) => {
            jobs.note_store_read_failure(&e, now);
        },
    }
    match store.delete_ended_before(now.saturating_sub(STORED_JOB_KEEP_SECS).saturating_add(1)) {
        Ok(0) => (),
        Ok(deleted) => debug!(
            "Watcher: {} stored watcher job(s) deleted 7 days after their end",
            deleted
        ),
        Err(e) => warn!(
            "Watcher: the stored watcher jobs that ended 7 days ago cannot be deleted: {}",
            e
        ),
    }
}

/// Runs the sweep every [`STORED_JOB_SWEEP_SECS`] on the environment's clock, the first one a full interval from now,
/// until the node stops.
pub(crate) async fn sweep_stored_jobs_every_day(env: Arc<dyn WatcherEnv>, jobs: Arc<WatcherJobs>) {
    loop {
        let next = env.now().saturating_add(STORED_JOB_SWEEP_SECS);
        loop {
            if env.is_stopping() {
                return;
            }
            let now = env.now();
            if now >= next {
                break;
            }
            env.sleep(((next - now) as f64).min(JOB_END_STEP_SECS)).await;
        }
        sweep_stored_jobs(env.as_ref(), &jobs);
    }
}

/// The node's watcher jobs and its environment, when it is a watcher that keeps jobs (a native build with a swap
/// database).
fn stored_jobs_of(ctx: &MmArc) -> Option<(Arc<dyn WatcherEnv>, Arc<WatcherJobs>)> {
    if !is_watcher(ctx) {
        return None;
    }
    let env: Arc<dyn WatcherEnv> = Arc::new(NodeEnv { ctx: ctx.clone() });
    env.store()?;
    let jobs = SwapsContext::from_ctx(ctx).ok()?.watcher_jobs.clone();
    Some((env, jobs))
}

/// Spawns each job of `resumed` as a task of its own.
fn spawn_resumed(resumed: Vec<ResumedJob>) {
    for job in resumed {
        spawn(job.map(|_| ()));
    }
}

/// A resume pass after a coin registration (B12), in a task of its own: the registry calls its hook before the coin
/// is listed, and the pass looks the coins up.
fn resume_after_registration(ctx: &MmArc) {
    if let Some((env, jobs)) = stored_jobs_of(ctx) {
        spawn(async move { spawn_resumed(resume_stored_jobs(env, jobs).await) });
    }
}

/// The watcher's start for its stored jobs (B12): the sweep, one resume pass over the coins already enabled, then the
/// sweep once a day.
fn start_stored_jobs(ctx: &MmArc) {
    if let Some((env, jobs)) = stored_jobs_of(ctx) {
        spawn(async move {
            sweep_stored_jobs(env.as_ref(), &jobs);
            spawn_resumed(resume_stored_jobs(env.clone(), jobs.clone()).await);
            sweep_stored_jobs_every_day(env, jobs).await;
        });
    }
}

// ── Unit Tests ───────────────────────────────────────────────────────

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::mm2::database::watcher_jobs::{open_store, TestWalletDir};
    use crate::mm2::lp_swap::watcher_jobs_rpc::list_watcher_jobs;
    use common::block_on;
    use futures::task::{Context, Poll, Waker};
    use std::cell::{Cell, RefCell};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64};
    use std::sync::Mutex;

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

    const TEST_PACE: SecretWaitPace<'static> = SecretWaitPace {
        step_secs: 300.,
        now_secs: &test_now,
        sleep: &test_sleep,
    };

    /// The pause of the reads of [`run_wait`]: 300 seconds doubled with each undetermined read up to an hour, as the
    /// back-off gives it from the maker payment's lock time on with nothing open and nothing changing.
    struct Doubling(u32);

    impl SecretRereadPause for Doubling {
        fn pause_after(&mut self, _now: u64) -> BoxFuture<'_, f64> {
            self.0 += 1;
            futures::future::ready(doubling_pause_secs(300., self.0, BACK_OFF_CAP_SECS)).boxed()
        }
    }

    fn undetermined_read() -> String {
        coins::swap_evidence::undetermined("the nodes differ", &["node-a.test", "node-b.test"])
    }

    /// What a run of [`wait_for_secret`] on the test clock did.
    struct WaitRun {
        end: SecretWait,
        /// The seconds from the start at each read.
        read_at: Vec<u64>,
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
        let end = block_on(wait_for_secret(
            &Uuid::nil(),
            "BTC",
            start + limit_secs,
            &TEST_PACE,
            &mut Doubling(0),
            || stopping(read_at.borrow().len(), test_now() - start),
            || {
                let n = read_at.borrow().len();
                read_at.borrow_mut().push(test_now() - start);
                futures::future::ready(answer(n))
            },
        ));
        WaitRun {
            end,
            read_at: read_at.into_inner(),
            slices: SLICES.with(|slices| slices.borrow().clone()),
            ended_at: test_now() - start,
        }
    }

    fn never(_: usize, _: u64) -> bool { false }

    /// CRD ch.51 §51.6G R100 items 3 and 9, and the status note of 2026-12-30: the doubling pause of a wait that backs
    /// off doubles with each round and holds at [`BACK_OFF_CAP_SECS`], one hour.
    #[test]
    fn r100_the_doubling_pause_doubles_and_holds_at_the_cap() {
        let cap = BACK_OFF_CAP_SECS;
        let pauses: Vec<f64> = (1..=7).map(|round| doubling_pause_secs(300., round, cap)).collect();
        assert_eq!(pauses, [300., 600., 1200., 2400., 3600., 3600., 3600.]);
        assert_eq!(BACK_OFF_CAP_SECS, 3600.);
        assert_eq!(doubling_pause_secs(300., u32::MAX, cap), BACK_OFF_CAP_SECS);
        assert_eq!(doubling_pause_secs(7200., 1, cap), BACK_OFF_CAP_SECS);
    }

    /// The watcher reads an undetermined secret again with doubling pauses, never past its limit, and stops at the
    /// limit with the last error; the stop text names the read, the kind and the fix, and no node.
    #[test]
    fn r100_an_undetermined_secret_is_read_again_until_the_limit_and_the_watcher_stops_there() {
        let run = run_wait(10_000, never, |_| Err(undetermined_read()));

        assert_eq!(run.end, SecretWait::AtLimit(undetermined_read()));
        assert_eq!(run.read_at, [0, 300, 900, 2100, 4500, 8100, 10_000]);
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
        assert_eq!(run.ended_at, 1200);
        assert_eq!(run.slices, [300., 300., 300., 300.]);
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
        let data = payload();
        let msg = SwapWatcherMsg::TakerSwapWatcherMsg(data.clone());
        let serialized = serde_json::to_string(&msg).unwrap();
        let deserialized: SwapWatcherMsg = serde_json::from_str(&serialized).unwrap();

        match deserialized {
            SwapWatcherMsg::TakerSwapWatcherMsg(d) => {
                assert_eq!(d.uuid, data.uuid);
                assert_eq!(d.taker_coin, "TAKER");
                assert_eq!(d.maker_coin, "MAKER");
                assert_eq!(d.lock_duration, LOCK);
            },
        }
    }

    #[test]
    fn test_watcher_conf_defaults() {
        let conf = WatcherConf::default();
        assert_eq!(conf.wait_taker_payment, 60.0);
        assert_eq!(conf.search_interval, 300.0);
        assert!((conf.refund_start_factor - 1.5).abs() < f64::EPSILON);
        assert!((conf.wait_maker_payment_spend_factor - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_refund_start_time_calculation() {
        // With lock_duration=7500 and refund_factor=1.5:
        // refund_start = 1700000000 + (1.5 * 7500) = 1700000000 + 11250 = 1700011250
        let conf = WatcherConf::default();
        assert_eq!(start_plus_factor(1_700_000_000, 1.0, 7500), 1_700_000_000 + 7500);
        assert_eq!(
            start_plus_factor(1_700_000_000, conf.refund_start_factor, 7500),
            1_700_000_000 + 11250
        );
    }

    /// CRD ch.28 R16a, T4a (a): the watcher message the node sends passes the bounds check.
    #[test]
    fn t4a_a_watcher_message_nests_within_half_the_bound() {
        use common::msgpack_bounds::{check_msgpack_bounds, max_nesting_depth, MAX_PEER_NESTING};

        let mut data = payload();
        data.taker_payment_requires_nota = Some(false);
        let msg = SwapWatcherMsg::TakerSwapWatcherMsg(data);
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

    // ── The scripted clock, node and coins ─────────────────────────

    const START: u64 = 1_700_000_000;
    const LOCK: u64 = 7_800;
    const TAKER_LOCK: u64 = START + LOCK;
    /// The lock time of the maker payment that the test coins' claim template spends: start + 2 × lock.
    const MAKER_LOCK: u64 = START + 2 * LOCK;
    /// The deadlines of [`payload`] with the test coins' entries (an average block time of 60 seconds, a margin of 180
    /// seconds on both coins): the claim deadline 180 seconds and the refund deadline 360 seconds before
    /// [`MAKER_LOCK`].
    const CLAIM_DEADLINE: u64 = MAKER_LOCK - 180;
    const REFUND_DEADLINE: u64 = MAKER_LOCK - 360;
    /// The job's end of [`payload`]: the maker payment's lock time plus 30 days (decision of 2026-12-28).
    const JOB_END: u64 = MAKER_LOCK + REOPEN_LOOKBACK_SECS;
    const PUBLISHER: [u8; 33] = [2; 33];
    const CLAIM_TEMPLATE: &[u8] = b"claim-template";
    const REFUND_TEMPLATE: &[u8] = b"refund-template";
    const PAYMENT: &[u8] = b"taker-payment-as-checked";
    const MAKER_PAYMENT: &[u8] = b"maker-payment";
    const SECRET: [u8; 32] = [0x5e; 32];
    const MAKERS_CLAIM: &[u8] = b"makers-claim-of-the-taker-payment";
    const TAKERS_CLAIM: &[u8] = b"takers-own-claim-of-the-maker-payment";
    const TAKERS_REFUND: &[u8] = b"takers-own-refund";

    /// The claim the scripted maker coin builds from the template and the secret.
    fn claim_with_secret() -> Vec<u8> { [CLAIM_TEMPLATE, &SECRET[..]].concat() }

    fn payload() -> TakerSwapWatcherData {
        TakerSwapWatcherData {
            uuid: Uuid::from_bytes([9; 16]),
            secret_hash: vec![0u8; 20],
            maker_payment_spend_preimage: CLAIM_TEMPLATE.to_vec(),
            taker_payment_refund_preimage: REFUND_TEMPLATE.to_vec(),
            swap_started_at: START,
            lock_duration: LOCK,
            taker_coin: "TAKER".to_string(),
            taker_fee_hash: vec![3u8; 32],
            taker_payment_hash: vec![4u8; 32],
            taker_coin_start_block: 800_000,
            taker_payment_confirmations: 1,
            taker_payment_requires_nota: None,
            maker_coin: "MAKER".to_string(),
            maker_pub: vec![5u8; 33],
            maker_payment_hash: vec![6u8; 32],
            maker_coin_start_block: 3_000_000,
            maker_taker_coin_pub: None,
        }
    }

    /// The test clock: a pause moves it on and wakes the waits for a moment.
    #[derive(Default)]
    struct Clock {
        now: AtomicU64,
        wakers: Mutex<Vec<Waker>>,
    }

    impl Clock {
        fn now(&self) -> u64 { self.now.load(Ordering::SeqCst) }

        fn set(&self, now: u64) {
            self.now.store(now, Ordering::SeqCst);
            for waker in std::mem::take(&mut *self.wakers.lock().unwrap()) {
                waker.wake();
            }
        }

        fn advance(&self, secs: f64) { self.set(self.now() + secs.max(0.).ceil() as u64) }
    }

    /// Pending once, so that the job yields to its end at each pause.
    struct YieldOnce(bool);

    impl Future for YieldOnce {
        type Output = ();
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            if self.0 {
                return Poll::Ready(());
            }
            self.0 = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }

    /// Resolves once the clock reaches the moment.
    struct Until {
        clock: Arc<Clock>,
        until: u64,
    }

    impl Future for Until {
        type Output = ();
        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            if self.clock.now() >= self.until {
                return Poll::Ready(());
            }
            self.clock.wakers.lock().unwrap().push(cx.waker().clone());
            Poll::Pending
        }
    }

    struct TestEnv {
        clock: Arc<Clock>,
        any_lock_duration: AtomicBool,
        conf: Mutex<Json>,
        own_swaps: Mutex<HashSet<Uuid>>,
        own_swap_read_fails: AtomicBool,
        coins: Mutex<HashMap<String, Arc<TestCoin>>>,
        published: Mutex<Vec<(String, Vec<u8>)>>,
        stopping: AtomicBool,
        /// The node is stopping from this moment of the test clock on.
        stopping_from: AtomicU64,
        /// The store of the jobs kept over a restart; none unless a test gives one.
        store: Mutex<Option<Arc<MemStore>>>,
        /// A store in a file, used instead of `store` when a test gives one.
        file_store: Mutex<Option<Arc<dyn WatcherStore>>>,
        /// The delay share a new job draws, and how many shares were drawn.
        share: AtomicU16,
        draws: AtomicUsize,
        /// The coins' entries by ticker; a coin without one has an average block time of 60 seconds.
        coin_entries: Mutex<HashMap<String, Json>>,
        /// Each pause the job asked for, in seconds, in order.
        pauses: Mutex<Vec<f64>>,
    }

    impl TestEnv {
        fn new(clock: Arc<Clock>) -> Arc<TestEnv> {
            Arc::new(TestEnv {
                clock,
                any_lock_duration: AtomicBool::new(false),
                conf: Mutex::new(serde_json::json!({})),
                own_swaps: Mutex::default(),
                own_swap_read_fails: AtomicBool::new(false),
                coins: Mutex::default(),
                published: Mutex::default(),
                stopping: AtomicBool::new(false),
                stopping_from: AtomicU64::new(u64::MAX),
                store: Mutex::new(None),
                file_store: Mutex::new(None),
                share: AtomicU16::new(0),
                draws: AtomicUsize::new(0),
                coin_entries: Mutex::default(),
                pauses: Mutex::default(),
            })
        }

        fn add(&self, coin: Arc<TestCoin>) { self.coins.lock().unwrap().insert(coin.ticker.clone(), coin); }

        fn published(&self) -> Vec<(String, Vec<u8>)> { self.published.lock().unwrap().clone() }
    }

    #[async_trait::async_trait]
    impl WatcherEnv for TestEnv {
        fn now(&self) -> u64 { self.clock.now() }

        fn sleep(&self, secs: f64) -> BoxFuture<'static, ()> {
            self.pauses.lock().unwrap().push(secs);
            self.clock.advance(secs);
            YieldOnce(false).boxed()
        }

        fn sleep_until(&self, until: u64) -> BoxFuture<'static, ()> {
            Until {
                clock: self.clock.clone(),
                until,
            }
            .boxed()
        }

        fn is_stopping(&self) -> bool {
            self.stopping.load(Ordering::SeqCst) || self.clock.now() >= self.stopping_from.load(Ordering::SeqCst)
        }

        fn any_lock_duration(&self) -> bool { self.any_lock_duration.load(Ordering::SeqCst) }

        fn watcher_conf(&self) -> WatcherConf { WatcherConf::from_node_conf(&self.conf.lock().unwrap()) }

        fn draw_delay_share(&self) -> u16 {
            self.draws.fetch_add(1, Ordering::SeqCst);
            self.share.load(Ordering::SeqCst)
        }

        fn coin_entry(&self, ticker: &str) -> Json {
            self.coin_entries
                .lock()
                .unwrap()
                .get(ticker)
                .cloned()
                .unwrap_or_else(|| serde_json::json!({"coin": ticker, "avg_blocktime": 60}))
        }

        fn fee_addr(&self) -> Result<Vec<u8>, String> { Ok(vec![0xfe; 33]) }

        async fn is_own_swap(&self, uuid: &Uuid) -> Result<bool, String> {
            if self.own_swap_read_fails.load(Ordering::SeqCst) {
                return Err("the saved swaps cannot be read".to_owned());
            }
            Ok(self.own_swaps.lock().unwrap().contains(uuid))
        }

        async fn find_coin(&self, ticker: &str) -> Result<Option<Arc<dyn WatcherCoin>>, String> {
            Ok(self
                .coins
                .lock()
                .unwrap()
                .get(ticker)
                .cloned()
                .map(|coin| coin as Arc<dyn WatcherCoin>))
        }

        fn publish_tx_helper(&self, ticker: &str, tx: &[u8]) {
            self.published.lock().unwrap().push((ticker.to_owned(), tx.to_vec()));
        }

        fn store(&self) -> Option<Arc<dyn WatcherStore>> {
            if let Some(file) = self.file_store.lock().unwrap().clone() {
                return Some(file);
            }
            self.store
                .lock()
                .unwrap()
                .clone()
                .map(|store| store as Arc<dyn WatcherStore>)
        }
    }

    /// An answer of a scripted method from the time of the call and the number of calls before it.
    type Script<T> = Mutex<Box<dyn FnMut(u64, usize) -> T + Send>>;

    fn script<T: 'static>(f: impl FnMut(u64, usize) -> T + Send + 'static) -> Script<T> { Mutex::new(Box::new(f)) }

    /// A coin whose answers are scripted; it notes its calls.
    struct TestCoin {
        ticker: String,
        opts_in: bool,
        clock: Arc<Clock>,
        tx_index: Script<WatcherTxIndex>,
        /// The detection is pending while this is set.
        tx_index_blocked: AtomicBool,
        tx_index_cached: AtomicBool,
        detections: AtomicUsize,
        fee: Script<Result<WatcherAnswer<()>, String>>,
        fee_calls: AtomicUsize,
        payment: Script<Result<WatcherAnswer<Vec<u8>>, String>>,
        payment_calls: Mutex<Vec<u64>>,
        /// The payment check never answers and the clock jumps to this moment.
        payment_hangs_until: Mutex<Option<u64>>,
        taker_search: Script<Result<SpendSearch, String>>,
        searched_payments: Mutex<Vec<Vec<u8>>>,
        /// When each search of the taker payment ran.
        search_at: Mutex<Vec<u64>>,
        fetch: Script<Result<WatcherAnswer<Vec<u8>>, String>>,
        fetch_calls: Mutex<Vec<u64>>,
        /// The fetch of the taker payment by a resumed job.
        taker_fetch: Script<Result<WatcherAnswer<Vec<u8>>, String>>,
        taker_fetch_calls: Mutex<Vec<u64>>,
        /// The identifier of a transaction is a digest of it, which holds none of its bytes.
        digest_ids: bool,
        maker_search: Script<Result<SpendSearch, String>>,
        secret: Script<Result<Vec<u8>, String>>,
        /// The claim each read of the secret was given.
        secret_reads: Mutex<Vec<Vec<u8>>>,
        can_refund: Script<Result<CanRefundHtlc, String>>,
        send: Script<Result<String, String>>,
        sent: Mutex<Vec<(u64, Vec<u8>)>>,
        finality: Script<bool>,
        /// Transactions that never become final.
        never_final: Mutex<Vec<Vec<u8>>>,
        /// When each finality look ran, and for which transaction.
        final_looks: Mutex<Vec<(u64, Vec<u8>)>>,
        /// The maker's key that the taker payment's HTLC names: when set, the payment check refuses another key, as
        /// the coin's check of the payment's script does.
        htlc_maker_key: Option<Vec<u8>>,
        /// The maker's key of each payment check and each search of the taker payment, in order.
        maker_keys_asked: Mutex<Vec<Vec<u8>>>,
        /// The lock time the claim template's script gives: [`MAKER_LOCK`] unless a test says otherwise.
        claim_lock_time: Script<Result<u64, String>>,
        /// The moment of the latest search of a payment and the number of searches at that moment, for
        /// [`TestCoin::guard_loop`].
        searches_at_one_moment: Mutex<(u64, usize)>,
    }

    fn spend(spend: Spend) -> Result<SpendSearch, String> { Ok(SpendSearch { spend, cursor: None }) }

    /// The most searches of one coin's payment at one moment that [`TestCoin::guard_loop`] lets pass.
    const MAX_SEARCHES_AT_ONE_MOMENT: usize = 20;

    impl TestCoin {
        /// A coin that opts in, keeps an index, passes every check and finds nothing spent.
        fn new(ticker: &str, clock: Arc<Clock>) -> TestCoin {
            TestCoin {
                ticker: ticker.to_owned(),
                opts_in: true,
                clock,
                tx_index: script(|_, _| WatcherTxIndex::Kept),
                tx_index_blocked: AtomicBool::new(false),
                tx_index_cached: AtomicBool::new(false),
                detections: AtomicUsize::new(0),
                fee: script(|_, _| Ok(WatcherAnswer::Passed(()))),
                fee_calls: AtomicUsize::new(0),
                payment: script(|_, _| Ok(WatcherAnswer::Passed(PAYMENT.to_vec()))),
                payment_calls: Mutex::default(),
                payment_hangs_until: Mutex::new(None),
                taker_search: script(|_, _| spend(Spend::NotSpent)),
                searched_payments: Mutex::default(),
                search_at: Mutex::default(),
                fetch: script(|_, _| Ok(WatcherAnswer::Passed(MAKER_PAYMENT.to_vec()))),
                fetch_calls: Mutex::default(),
                taker_fetch: script(|_, _| Ok(WatcherAnswer::Passed(PAYMENT.to_vec()))),
                taker_fetch_calls: Mutex::default(),
                digest_ids: false,
                maker_search: script(|_, _| spend(Spend::NotSpent)),
                secret: script(|_, _| Ok(SECRET.to_vec())),
                secret_reads: Mutex::default(),
                can_refund: script(|_, _| Ok(CanRefundHtlc::CanRefundNow)),
                send: script(|_, _| Ok("txid".to_owned())),
                sent: Mutex::default(),
                finality: script(|_, _| true),
                never_final: Mutex::default(),
                final_looks: Mutex::default(),
                htlc_maker_key: None,
                maker_keys_asked: Mutex::default(),
                claim_lock_time: script(|_, _| Ok(MAKER_LOCK)),
                searches_at_one_moment: Mutex::default(),
            }
        }

        /// A loop guard of the harness: a job that searches a payment again and again without a pause, for example
        /// two states that hand over to each other at once, fails here instead of running forever on a clock that
        /// does not move. A run searches a payment at one moment only a few times.
        fn guard_loop(&self) {
            let now = self.clock.now();
            let mut seen = self.searches_at_one_moment.lock().unwrap();
            *seen = match *seen {
                (at, count) if at == now => (at, count + 1),
                _ => (now, 1),
            };
            assert!(
                seen.1 <= MAX_SEARCHES_AT_ONE_MOMENT,
                "{} searches of a payment at one moment: the job loops without a pause",
                seen.1
            );
        }

        fn sent(&self) -> Vec<Vec<u8>> { self.sent.lock().unwrap().iter().map(|(_, tx)| tx.clone()).collect() }
    }

    fn call<T>(script: &Script<T>, now: u64, calls: usize) -> T { (script.lock().unwrap())(now, calls) }

    /// A future that is pending once and then ready, so that a second caller can run meanwhile.
    fn yield_now() -> YieldOnce { YieldOnce(false) }

    #[async_trait::async_trait]
    impl WatcherCoin for TestCoin {
        fn coin_ticker(&self) -> &str { &self.ticker }

        fn opts_in(&self) -> bool { self.opts_in }

        async fn tx_index(&self) -> WatcherTxIndex {
            // A detection on a cold cache asks the daemon; a warm cache answers at once.
            if !self.tx_index_cached.load(Ordering::SeqCst) {
                self.detections.fetch_add(1, Ordering::SeqCst);
                while self.tx_index_blocked.load(Ordering::SeqCst) {
                    futures::future::pending::<()>().await;
                }
                yield_now().await;
                self.tx_index_cached.store(true, Ordering::SeqCst);
            }
            call(&self.tx_index, self.clock.now(), 0)
        }

        async fn validate_taker_fee(&self, _input: WatcherValidateTakerFeeInput) -> Result<WatcherAnswer<()>, String> {
            let calls = self.fee_calls.fetch_add(1, Ordering::SeqCst);
            call(&self.fee, self.clock.now(), calls)
        }

        async fn validate_taker_payment(
            &self,
            input: WatcherValidatePaymentInput,
        ) -> Result<WatcherAnswer<Vec<u8>>, String> {
            self.maker_keys_asked.lock().unwrap().push(input.maker_pub.clone());
            if self.htlc_maker_key.as_ref().is_some_and(|key| *key != input.maker_pub) {
                return Ok(WatcherAnswer::Refused(
                    "the payment's script names another maker key".to_owned(),
                ));
            }
            let hang = *self.payment_hangs_until.lock().unwrap();
            if let Some(until) = hang {
                self.clock.set(until);
                futures::future::pending::<()>().await;
            }
            let calls = {
                let mut at = self.payment_calls.lock().unwrap();
                at.push(self.clock.now());
                at.len() - 1
            };
            call(&self.payment, self.clock.now(), calls)
        }

        async fn search_taker_payment_spend(
            &self,
            input: WatcherSearchForSwapTxSpendInput<'_>,
        ) -> Result<SpendSearch, String> {
            self.guard_loop();
            self.maker_keys_asked.lock().unwrap().push(input.maker_pub.to_vec());
            let calls = {
                let mut searched = self.searched_payments.lock().unwrap();
                searched.push(input.tx.to_vec());
                self.search_at.lock().unwrap().push(self.clock.now());
                searched.len() - 1
            };
            call(&self.taker_search, self.clock.now(), calls)
        }

        async fn fetch_maker_payment(&self, _hash: [u8; 32]) -> Result<WatcherAnswer<Vec<u8>>, String> {
            let calls = {
                let mut at = self.fetch_calls.lock().unwrap();
                at.push(self.clock.now());
                at.len() - 1
            };
            call(&self.fetch, self.clock.now(), calls)
        }

        async fn fetch_taker_payment(&self, _hash: [u8; 32]) -> Result<WatcherAnswer<Vec<u8>>, String> {
            let calls = {
                let mut at = self.taker_fetch_calls.lock().unwrap();
                at.push(self.clock.now());
                at.len() - 1
            };
            call(&self.taker_fetch, self.clock.now(), calls)
        }

        async fn search_maker_payment_spend(
            &self,
            input: WatcherSearchMakerPaymentSpendInput<'_>,
        ) -> Result<SpendSearch, String> {
            assert_eq!(
                input.redeem_script, b"redeem-script",
                "the redeem script of the claim template"
            );
            self.guard_loop();
            call(&self.maker_search, self.clock.now(), 0)
        }

        async fn spend_secret(&self, _secret_hash: &[u8], spend: &[u8]) -> Result<Vec<u8>, String> {
            assert!(
                spend == MAKERS_CLAIM || spend == MAKERS_RAISED_CLAIM,
                "the secret is read from the claim of the taker payment"
            );
            self.secret_reads.lock().unwrap().push(spend.to_vec());
            call(&self.secret, self.clock.now(), 0)
        }

        fn insert_secret(&self, claim_template: &[u8], secret: &[u8; 32]) -> Result<Vec<u8>, String> {
            Ok([claim_template, &secret[..]].concat())
        }

        fn claim_redeem_script(&self, claim_template: &[u8]) -> Result<Vec<u8>, String> {
            assert_eq!(claim_template, CLAIM_TEMPLATE);
            Ok(b"redeem-script".to_vec())
        }

        fn claim_lock_time(&self, claim_template: &[u8]) -> Result<u64, String> {
            assert_eq!(claim_template, CLAIM_TEMPLATE);
            call(&self.claim_lock_time, self.clock.now(), 0)
        }

        async fn can_refund(&self, _locktime: u64) -> Result<CanRefundHtlc, String> {
            call(&self.can_refund, self.clock.now(), 0)
        }

        async fn send_raw(&self, tx: &[u8]) -> Result<String, String> {
            let calls = {
                let mut sent = self.sent.lock().unwrap();
                sent.push((self.clock.now(), tx.to_vec()));
                sent.len() - 1
            };
            call(&self.send, self.clock.now(), calls)
        }

        async fn is_final(&self, tx: &[u8], _confirmations: u64, _requires_nota: bool) -> bool {
            self.final_looks.lock().unwrap().push((self.clock.now(), tx.to_vec()));
            if self.never_final.lock().unwrap().iter().any(|never| never == tx) {
                return false;
            }
            call(&self.finality, self.clock.now(), 0)
        }

        fn own_confirmations(&self) -> (u64, bool) { (2, false) }

        /// The identifier is the transaction up to a `|`; what follows stands for witness data, outside it. With
        /// `digest_ids`, it is a digest of that part.
        fn tx_id(&self, tx: &[u8]) -> Option<Vec<u8>> {
            let id = tx.split(|byte| *byte == b'|').next().map(<[u8]>::to_vec)?;
            if !self.digest_ids {
                return Some(id);
            }
            // FNV-1a, enough to stand for a hash here.
            let digest = id.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
            });
            Some(digest.to_be_bytes().to_vec())
        }
    }

    /// A node with an opted-in taker coin and maker coin, both scripted by the test.
    struct Node {
        clock: Arc<Clock>,
        env: Arc<TestEnv>,
        jobs: Arc<WatcherJobs>,
        taker: Arc<TestCoin>,
        maker: Arc<TestCoin>,
    }

    fn node_with(taker: impl FnOnce(&mut TestCoin), maker: impl FnOnce(&mut TestCoin)) -> Node {
        let clock = Arc::new(Clock::default());
        clock.set(START + 10);
        let env = TestEnv::new(clock.clone());
        let mut taker_coin = TestCoin::new("TAKER", clock.clone());
        taker(&mut taker_coin);
        let mut maker_coin = TestCoin::new("MAKER", clock.clone());
        maker(&mut maker_coin);
        let (taker, maker) = (Arc::new(taker_coin), Arc::new(maker_coin));
        env.add(taker.clone());
        env.add(maker.clone());
        Node {
            clock,
            env,
            jobs: Arc::new(WatcherJobs::default()),
            taker,
            maker,
        }
    }

    fn node() -> Node { node_with(|_| (), |_| ()) }

    impl Node {
        fn watch(&self, data: TakerSwapWatcherData, publisher: &[u8]) -> Option<WatcherResult> {
            block_on(watch_payload(
                self.env.clone(),
                self.jobs.clone(),
                data,
                publisher.to_vec(),
            ))
        }

        fn run(&self) -> Option<WatcherResult> { self.watch(payload(), &PUBLISHER) }

        fn admit(&self, data: &TakerSwapWatcherData, publisher: &[u8]) -> Result<Admitted, Refusal> {
            block_on(admit(self.env.as_ref(), &self.jobs, data, publisher))
        }

        fn state(&self) -> parking_lot::MutexGuard<'_, JobsState> { self.jobs.state.lock() }
    }

    fn claimed(tx: &[u8]) -> Result<SpendSearch, String> { spend(Spend::Claimed(tx.to_vec())) }
    fn refunded(tx: &[u8]) -> Result<SpendSearch, String> { spend(Spend::Refunded(tx.to_vec())) }

    // ── Switches, decoding and forwarding (CRD ch.09 R22, R23, §9.10B B4) ──

    fn ctx_with(conf: Json) -> MmArc {
        let ctx = mm2_core::mm_ctx::MmCtxBuilder::new().with_conf(conf).into_mm_arc();
        ctx.init_metrics().unwrap();
        ctx
    }

    fn envelope(msg: &impl Serialize) -> Vec<u8> { mm2_p2p::encode_and_sign(msg, &[3; 32]).unwrap() }

    /// A later message variant, at index 1 of the envelope's enum.
    #[derive(Serialize)]
    enum LaterWatcherMsg {
        #[allow(dead_code)]
        Taker(Box<TakerSwapWatcherData>),
        Later(u8),
    }

    #[test]
    fn the_switches_take_their_defaults_and_read_booleans_only() {
        let ctx = ctx_with(serde_json::json!({}));
        assert!(!is_watcher(&ctx));
        assert!(use_watchers(&ctx));
        let ctx = ctx_with(serde_json::json!({"is_watcher": true, "use_watchers": false}));
        assert!(is_watcher(&ctx));
        assert!(!use_watchers(&ctx));
        let ctx = ctx_with(serde_json::json!({"is_watcher": "true", "use_watchers": 0}));
        assert!(!is_watcher(&ctx), "not a boolean");
        assert!(use_watchers(&ctx), "not a boolean");
    }

    /// Without `is_watcher` the node decodes nothing, starts no job and passes the message on, whatever it holds.
    #[test]
    fn without_is_watcher_no_job_starts_and_the_message_is_passed_on() {
        let ctx = ctx_with(serde_json::json!({}));
        for msg in [
            envelope(&SwapWatcherMsg::TakerSwapWatcherMsg(payload())),
            envelope(&LaterWatcherMsg::Later(1)),
            vec![1, 2, 3],
        ] {
            let mut spawned = 0;
            assert!(handle_watcher_msg(&ctx, &msg, |_| spawned += 1));
            assert_eq!(spawned, 0);
        }
    }

    /// With `is_watcher`, a message with an unknown variant index, or one that does not decode, starts no job and is
    /// not passed on (item 20.3); a payload that decodes is passed on at once, before its job has run at all.
    #[test]
    fn with_is_watcher_an_unknown_variant_is_not_passed_on_and_a_payload_is_passed_on_at_once() {
        let ctx = ctx_with(serde_json::json!({"is_watcher": true}));
        for msg in [envelope(&LaterWatcherMsg::Later(1)), vec![1, 2, 3]] {
            let mut spawned = 0;
            assert!(!handle_watcher_msg(&ctx, &msg, |_| spawned += 1));
            assert_eq!(spawned, 0);
        }

        let mut job = None;
        let msg = envelope(&SwapWatcherMsg::TakerSwapWatcherMsg(payload()));
        assert!(handle_watcher_msg(&ctx, &msg, |spawned| job = Some(spawned)));
        // The job was handed to its own task and has not run; the answer did not wait for it.
        assert!(job.is_some());
    }

    /// A relay passes a watcher message on through the P2P transport as the handler answers: without `is_watcher`
    /// always, subscribed to the topic or not; with it, a payload at once and an unknown variant never (the relay's
    /// forward on receipt is the one copy).
    #[test]
    fn a_relay_forwards_as_the_handler_answers() {
        use crate::mm2::lp_network::{process_p2p_message, P2PContext};
        use mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd;

        let relay = |conf: Json| {
            let ctx = ctx_with(conf);
            let (tx, rx) = futures::channel::mpsc::channel(100);
            P2PContext::new(tx).store_to_mm_arc(&ctx);
            (ctx, rx)
        };
        let message = |data: Vec<u8>| mm2_p2p::GossipsubMessage {
            source: None,
            data,
            sequence_number: Some(1),
            topic: libp2p::gossipsub::TopicHash::from_raw(watcher_topic("TAKER")),
        };
        let deliver = |ctx: &MmArc, data: Vec<u8>| {
            block_on(process_p2p_message(
                ctx.clone(),
                mm2_p2p::PeerId::random(),
                mm2_p2p::MessageId::from(vec![1]),
                message(data),
                true,
            ))
        };
        let propagated = |rx: &mut futures::channel::mpsc::Receiver<AdexBehaviourCmd>| {
            let mut propagated = false;
            while let Ok(cmd) = rx.try_recv() {
                propagated |= matches!(cmd, AdexBehaviourCmd::PropagateMessage { .. });
            }
            propagated
        };
        let taker_payload = envelope(&SwapWatcherMsg::TakerSwapWatcherMsg(payload()));
        let later = envelope(&LaterWatcherMsg::Later(1));

        for subscribed in [false, true] {
            let (ctx, mut rx) = relay(serde_json::json!({}));
            if subscribed {
                subscribe_to_topic(&ctx, watcher_topic("TAKER"));
            }
            deliver(&ctx, taker_payload.clone());
            assert!(propagated(&mut rx), "subscribed {subscribed}");
            deliver(&ctx, later.clone());
            assert!(
                propagated(&mut rx),
                "an unknown variant without is_watcher, subscribed {subscribed}"
            );
        }

        let (ctx, mut rx) = relay(serde_json::json!({"is_watcher": true}));
        deliver(&ctx, taker_payload);
        assert!(propagated(&mut rx), "a payload is passed on right after its receipt");
        deliver(&ctx, later);
        assert!(!propagated(&mut rx), "an unknown variant is forwarded once, on receipt");
    }

    // ── Subscription (CRD ch.09 §9.10B B5) ───────────────────────────

    /// The shared helper subscribes a watcher to the topic of a coin that opts in, and nothing else; every activation
    /// route reaches it through the registry's hook (the routes are covered by the coins crate's test of the hook).
    #[test]
    fn the_subscription_helper_subscribes_a_watcher_to_an_opted_in_coin_only() {
        use crate::mm2::lp_network::P2PContext;
        use mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd;

        let clock = Arc::new(Clock::default());
        let opted_in = TestCoin::new("TAKER", clock.clone());
        let mut opted_out = TestCoin::new("OTHER", clock);
        opted_out.opts_in = false;
        for (is_watcher, coin, expected) in [
            (true, &opted_in, Some("swpwtchr/TAKER")),
            (true, &opted_out, None),
            (false, &opted_in, None),
            (false, &opted_out, None),
        ] {
            let ctx = ctx_with(serde_json::json!({ "is_watcher": is_watcher }));
            let (tx, mut rx) = futures::channel::mpsc::channel(10);
            P2PContext::new(tx).store_to_mm_arc(&ctx);
            subscribe_watcher_topic(&ctx, coin);
            let topic = match rx.try_recv() {
                Ok(AdexBehaviourCmd::Subscribe { topic }) => Some(topic),
                _ => None,
            };
            assert_eq!(topic.as_deref(), expected, "is_watcher {is_watcher}, {}", coin.ticker);
        }
    }

    /// The node's hook in the coin registry runs the helper for a coin registered on any route; a coin that opts out
    /// (every coin of this build) gets no subscription.
    #[test]
    fn the_node_registers_the_subscription_hook_in_the_coin_registry() {
        use crate::mm2::lp_network::P2PContext;

        let ctx = ctx_with(serde_json::json!({"is_watcher": true}));
        let (tx, mut rx) = futures::channel::mpsc::channel(10);
        P2PContext::new(tx).store_to_mm_arc(&ctx);
        block_on(register_watcher_subscription(&ctx)).unwrap();
        let coins_ctx = coins::CoinsContext::from_ctx(&ctx).unwrap();
        block_on(coins_ctx.add_coin(MmCoinEnum::Test(coins::TestCoin::new("TST")))).unwrap();
        assert!(rx.try_recv().is_err(), "an opted-out coin is not subscribed");
    }

    // ── watcher_conf (item 8, B4) ────────────────────────────────────

    #[test]
    fn watcher_conf_takes_defaults_ignores_unknown_members_and_resets_on_a_wrong_type() {
        let read = |conf: Json| WatcherConf::from_node_conf(&conf);
        assert_eq!(read(serde_json::json!({})), WatcherConf::default());
        assert_eq!(read(serde_json::json!({"watcher_conf": {}})), WatcherConf::default());

        let partial = read(serde_json::json!({"watcher_conf": {"search_interval": 30, "unknown": "x"}}));
        assert_eq!(partial.search_interval, 30.);
        assert_eq!(partial.wait_taker_payment, 60.);
        assert_eq!(partial.wait_maker_payment_spend_factor, 1.);
        assert_eq!(partial.refund_start_factor, 1.5);

        let full = read(serde_json::json!({"watcher_conf": {
            "wait_taker_payment": 5,
            "wait_maker_payment_spend_factor": 0.5,
            "refund_start_factor": 2.0,
            "search_interval": 7.5
        }}));
        assert_eq!(full, WatcherConf {
            wait_taker_payment: 5.,
            wait_maker_payment_spend_factor: 0.5,
            refund_start_factor: 2.,
            search_interval: 7.5,
        });

        for wrong in [
            serde_json::json!({"watcher_conf": {"search_interval": 30, "refund_start_factor": "2"}}),
            serde_json::json!({"watcher_conf": {"search_interval": null}}),
            serde_json::json!({"watcher_conf": 5}),
        ] {
            assert_eq!(read(wrong.clone()), WatcherConf::default(), "{wrong}");
        }
    }

    /// The taker coin's search finds the watcher's refund once it was sent, and nothing before.
    fn refund_sent_once_found(node: &Node) {
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |_, _| match taker.sent.lock().unwrap().is_empty() {
            true => spend(Spend::NotSpent),
            false => refunded(REFUND_TEMPLATE),
        });
    }

    /// The configuration is read when a job starts: a job uses the value of its start, a later job the new value.
    #[test]
    fn watcher_conf_is_read_when_a_job_starts() {
        let node = node();
        refund_sent_once_found(&node);
        *node.env.conf.lock().unwrap() = serde_json::json!({"watcher_conf": {"refund_start_factor": 1.7}});
        // The configuration changes while the job runs.
        let env = node.env.clone();
        *node.taker.payment.lock().unwrap() = Box::new(move |_, _| {
            *env.conf.lock().unwrap() = serde_json::json!({"watcher_conf": {"refund_start_factor": 1.9}});
            Ok(WatcherAnswer::Passed(PAYMENT.to_vec()))
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let refund_at = node.taker.sent.lock().unwrap()[0].0;
        assert_eq!(
            refund_at,
            start_plus_factor(START, 1.7, LOCK),
            "the change during the job does not apply to it"
        );

        // A new job reads the new value.
        node.taker.sent.lock().unwrap().clear();
        node.clock.set(START + 10);
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(
            node.taker.sent.lock().unwrap()[0].0,
            start_plus_factor(START, 1.9, LOCK)
        );
    }

    // ── Admission, step by step (CRD ch.09 §9.10B B6) ────────────────

    /// A payload that fails every step from `from` on is refused at the first of them.
    fn failing_from(node: &Node, from: u8) -> TakerSwapWatcherData {
        let mut data = payload();
        if from <= 1 {
            data.taker_fee_hash = vec![3; 31];
        }
        if from <= 2 {
            data.lock_duration = 7_801;
        }
        if from <= 3 {
            node.env.own_swaps.lock().unwrap().insert(data.uuid);
        }
        if from <= 4 {
            data.maker_coin = "NOT-ENABLED".to_owned();
        }
        data
    }

    #[test]
    fn admission_step_1_refuses_a_fee_field_that_is_not_32_bytes() {
        let node = node();
        let data = failing_from(&node, 1);
        assert_eq!(node.admit(&data, &PUBLISHER).err(), Some(Refusal::FeeField));
        let mut empty = payload();
        empty.taker_fee_hash = vec![];
        assert_eq!(
            node.admit(&empty, &PUBLISHER).err(),
            Some(Refusal::FeeField),
            "a no-fee swap (R10a)"
        );
    }

    #[test]
    fn admission_step_2_refuses_a_lock_duration_a_release_build_does_not_take() {
        let node = node();
        let data = failing_from(&node, 2);
        assert_eq!(node.admit(&data, &PUBLISHER).err(), Some(Refusal::LockDuration));
        for secs in RELEASE_LOCK_DURATIONS {
            assert!(lock_duration_admitted(secs, false));
        }
        assert!(!lock_duration_admitted(7_801, false));
        assert!(
            lock_duration_admitted(120, true),
            "a test or custom-swap-locktime build"
        );
        const { assert!(ANY_LOCK_DURATION, "this test build takes any lock duration") };
        node.env.own_swaps.lock().unwrap().clear();
        node.env.any_lock_duration.store(true, Ordering::SeqCst);
        let mut short = payload();
        short.lock_duration = 120;
        assert!(node.admit(&short, &PUBLISHER).is_ok());
    }

    #[test]
    fn admission_step_3_refuses_an_own_swap_and_a_swap_it_cannot_rule_out() {
        let node = node();
        let data = failing_from(&node, 3);
        assert_eq!(node.admit(&data, &PUBLISHER).err(), Some(Refusal::OwnSwap));
        node.env.own_swaps.lock().unwrap().clear();
        node.env.own_swap_read_fails.store(true, Ordering::SeqCst);
        assert_eq!(node.admit(&payload(), &PUBLISHER).err(), Some(Refusal::OwnSwap));
    }

    #[test]
    fn admission_step_4_refuses_a_coin_that_is_not_enabled_or_does_not_opt_in() {
        let node = node();
        let data = failing_from(&node, 4);
        assert_eq!(node.admit(&data, &PUBLISHER).err(), Some(Refusal::Coins));
        let node = node_with(|_| (), |maker| maker.opts_in = false);
        assert_eq!(node.admit(&payload(), &PUBLISHER).err(), Some(Refusal::Coins));
    }

    /// Step 5: a coin whose daemon keeps no transaction index refuses the payload; the refusal is logged once per coin
    /// per hour.
    #[test]
    fn admission_step_5_refuses_a_coin_without_a_transaction_index_and_logs_it_once_an_hour() {
        let node = node_with(
            |_| (),
            |maker| maker.tx_index = script(|_, _| WatcherTxIndex::NotKept(WatcherTxIndexGap::NoIndex)),
        );
        let refused = Some(Refusal::TxIndex("MAKER".to_owned(), WatcherTxIndexGap::NoIndex));
        assert_eq!(node.admit(&payload(), &PUBLISHER).err(), refused);
        assert_eq!(node.state().tx_index_refusals["MAKER"].1, 1);
        node.clock.advance(3599.);
        assert_eq!(node.admit(&payload(), &PUBLISHER).err(), refused);
        assert_eq!(node.state().tx_index_refusals["MAKER"].1, 1, "within the hour");
        node.clock.advance(1.);
        assert_eq!(node.admit(&payload(), &PUBLISHER).err(), refused);
        assert_eq!(node.state().tx_index_refusals["MAKER"].1, 2, "an hour later");
        assert!(node.state().entries.is_empty() && node.state().running_fee_checks == 0);
    }

    /// Step 5: two payloads for one coin on a cold cache cause one detection; the second waits for its answer.
    #[test]
    fn two_payloads_on_a_cold_transaction_index_cache_cause_one_detection() {
        let node = node();
        let mut second = payload();
        second.taker_payment_hash = vec![8; 32];
        let (a, b) = block_on(futures::future::join(
            admit(node.env.as_ref(), &node.jobs, &payload(), &PUBLISHER),
            admit(node.env.as_ref(), &node.jobs, &second, &PUBLISHER),
        ));
        assert!(a.is_ok() && b.is_ok());
        assert_eq!(node.taker.detections.load(Ordering::SeqCst), 1);
        assert_eq!(node.maker.detections.load(Ordering::SeqCst), 1);
    }

    /// Step 5: while a coin's detection runs, at most [`MAX_TX_INDEX_WAITERS`] payloads wait for it; the next one is
    /// refused at once and its drop is logged once a minute.
    #[test]
    fn the_waiters_of_a_running_detection_are_bounded() {
        let node = node();
        node.taker.tx_index_blocked.store(true, Ordering::SeqCst);
        block_on(async {
            let payloads: Vec<TakerSwapWatcherData> = (0..=MAX_TX_INDEX_WAITERS)
                .map(|i| {
                    let mut data = payload();
                    data.taker_payment_hash = vec![i as u8; 32];
                    data
                })
                .collect();
            let mut waiting: Vec<_> = payloads
                .iter()
                .map(|data| Box::pin(admit(node.env.as_ref(), &node.jobs, data, &PUBLISHER)))
                .collect();
            let last = waiting.pop().unwrap();
            for admission in waiting.iter_mut() {
                assert!(futures::poll!(admission).is_pending(), "it waits for the detection");
            }
            assert_eq!(last.await.err(), Some(Refusal::TxIndexBusy("TAKER".to_owned())));
            assert_eq!(node.state().drops[&Limit::TxIndexWaiters].lines, 1);
            drop(waiting);
        });
        // The waiters gave their places back.
        node.taker.tx_index_blocked.store(false, Ordering::SeqCst);
        assert!(node.admit(&payload(), &PUBLISHER).is_ok());
    }

    /// Step 6: at most 64 fee checks run and 256 payloads wait for a slot; the next one is dropped, with one log
    /// line per minute.
    #[test]
    fn admission_step_6_bounds_the_fee_checks_and_their_queue_and_logs_drops_once_a_minute() {
        let node = node();
        let mut held = Vec::new();
        for i in 0..(MAX_RUNNING_FEE_CHECKS + MAX_QUEUED_FEE_CHECKS) {
            let mut data = payload();
            data.taker_payment_hash = (i as u32).to_be_bytes().repeat(8);
            let admitted = node.admit(&data, &PUBLISHER).unwrap();
            let queued = matches!(admitted.reservation, FeeCheckReservation::Queued(..));
            assert_eq!(queued, i >= MAX_RUNNING_FEE_CHECKS, "payload {i}");
            held.push(admitted);
        }
        assert_eq!(node.state().running_fee_checks, 64);
        assert_eq!(node.state().queue.len(), 256);

        let mut over = payload();
        over.taker_payment_hash = vec![0xff; 32];
        assert_eq!(node.admit(&over, &PUBLISHER).err(), Some(Refusal::FeeChecks));
        assert_eq!(node.admit(&over, &PUBLISHER).err(), Some(Refusal::FeeChecks));
        assert_eq!(node.state().drops[&Limit::FeeChecks].lines, 1, "one line in the minute");
        node.clock.advance(60.);
        assert_eq!(node.admit(&over, &PUBLISHER).err(), Some(Refusal::FeeChecks));
        assert_eq!(node.state().drops[&Limit::FeeChecks].lines, 2);
        assert!(!node
            .state()
            .entries
            .contains(&(vec![3; 32], PUBLISHER.to_vec(), vec![0xff; 32])));

        // A freed slot goes to the first queued payload; the queue moves on.
        let first_queued = held.remove(MAX_RUNNING_FEE_CHECKS);
        drop(held.remove(0));
        let FeeCheckReservation::Queued(_ticket, mut receiver) = first_queued.reservation else {
            panic!("queued")
        };
        let handed_on = receiver.try_recv().unwrap();
        assert!(handed_on.is_some(), "the slot is handed on");
        assert_eq!(node.state().queue.len(), 255);
        assert_eq!(node.state().running_fee_checks, 64);
        drop(handed_on);
        drop(held);
        assert_eq!(node.state().queue.len(), 0);
        assert_eq!(node.state().running_fee_checks, 0);
    }

    /// Step 7: a payload is refused while a job with the same fee identifier, publishing key and taker-payment
    /// identifier runs; another publishing key or another payment identifier is a job of its own.
    #[test]
    fn admission_step_7_keys_the_entry_by_fee_publisher_and_payment() {
        let node = node();
        let first = node.admit(&payload(), &PUBLISHER).unwrap();
        assert_eq!(node.admit(&payload(), &PUBLISHER).err(), Some(Refusal::Running));
        assert_eq!(
            node.state().running_fee_checks,
            1,
            "the refused payload gave its slot back"
        );

        let other_key = node
            .admit(&payload(), &[7; 33])
            .expect("same fee, another publishing key");
        let mut replaced = payload();
        replaced.taker_payment_hash = vec![0xaa; 32];
        let other_payment = node.admit(&replaced, &PUBLISHER).expect("another payment identifier");
        assert_eq!(node.state().entries.len(), 3);
        drop((first, other_key, other_payment));
        assert!(node.state().entries.is_empty());
    }

    /// A queued payload holds its entry: a repeat of the same swap while the first waits in the queue is refused at
    /// step 7.
    #[test]
    fn a_queued_payload_holds_its_entry() {
        let node = node();
        let slots: Vec<_> = (0..MAX_RUNNING_FEE_CHECKS)
            .map(|_| node.jobs.reserve_fee_check().unwrap())
            .collect();
        let queued = node.admit(&payload(), &PUBLISHER).unwrap();
        assert!(matches!(queued.reservation, FeeCheckReservation::Queued(..)));
        assert_eq!(node.admit(&payload(), &PUBLISHER).err(), Some(Refusal::Running));
        drop(slots);
    }

    // ── Limits after the fee check (plan D6) ─────────────────────────

    #[test]
    fn the_job_counts_are_taken_after_the_fee_check_per_key_and_in_total() {
        let jobs = Arc::new(WatcherJobs::default());
        let per_key: Vec<_> = (0..MAX_JOBS_PER_KEY)
            .map(|_| jobs.take_job_count(&[1], 0).unwrap())
            .collect();
        assert_eq!(jobs.take_job_count(&[1], 0).err(), Some(Limit::JobsPerKey));
        let mut others = Vec::new();
        for key in 2..=8u8 {
            for _ in 0..MAX_JOBS_PER_KEY {
                others.push(jobs.take_job_count(&[key], 0).unwrap());
            }
        }
        assert_eq!(jobs.state.lock().jobs_total, MAX_JOBS_TOTAL);
        assert_eq!(jobs.take_job_count(&[9], 0).err(), Some(Limit::JobsTotal));
        assert_eq!(jobs.state.lock().drops[&Limit::JobsPerKey].lines, 1);
        assert_eq!(jobs.state.lock().drops[&Limit::JobsTotal].lines, 1);
        drop(per_key);
        assert!(jobs.take_job_count(&[1], 0).is_ok());
        drop(others);
    }

    /// A job whose fee check fails never counts.
    #[test]
    fn a_failing_fee_check_does_not_count() {
        let node = node_with(
            |taker| taker.fee = script(|_, _| Ok(WatcherAnswer::Refused("not the taker's fee".into()))),
            |_| (),
        );
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(_))));
        assert_eq!(node.state().jobs_total, 0);
        assert_eq!(
            node.taker.fee_calls.load(Ordering::SeqCst),
            1,
            "a refusal is not retried"
        );
        assert!(node.state().entries.is_empty() && node.state().running_fee_checks == 0);
    }

    /// 65 payloads of one key whose fee checks pass together leave 64 jobs; the 65th is dropped.
    #[test]
    fn sixty_five_payloads_of_one_key_leave_sixty_four_jobs() {
        let node = node();
        // The payment check never answers, so the jobs stay; the clock does not move.
        let (env, jobs) = (node.env.clone(), node.jobs.clone());
        *node.taker.payment_hangs_until.lock().unwrap() = Some(START + 10);
        block_on(async {
            let mut running = Vec::new();
            let mut ended = Vec::new();
            for i in 0..=MAX_JOBS_PER_KEY {
                let mut data = payload();
                data.taker_payment_hash = vec![i as u8; 32];
                let mut job = Box::pin(watch_payload(env.clone(), jobs.clone(), data, PUBLISHER.to_vec()));
                for _ in 0..10 {
                    if let Poll::Ready(result) = futures::poll!(&mut job) {
                        ended.push(result);
                        break;
                    }
                }
                running.push(job);
            }
            assert_eq!(ended.len(), 1);
            assert!(matches!(&ended[0], Some(WatcherResult::StoppedOnError(text)) if text.contains("dropped")));
            assert_eq!(jobs.state.lock().jobs_total, MAX_JOBS_PER_KEY);
            assert_eq!(jobs.state.lock().drops[&Limit::JobsPerKey].lines, 1);
            drop(running);
        });
        assert_eq!(node.state().jobs_total, 0);
        assert!(node.state().entries.is_empty());
    }

    // ── The job (items 1, 2, 4, 5; B7–B9) ────────────────────────────

    /// The watcher claims the maker payment for the taker: the secret goes into the claim template before the
    /// broadcast, the claim is published once on the maker coin's transaction-helper topic, and the outcome comes once
    /// the claim is final.
    #[test]
    fn claimed_by_the_watcher_with_the_secret_inserted_before_the_broadcast() {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|now, _| {
                    if now >= TAKER_LOCK {
                        claimed(MAKERS_CLAIM)
                    } else {
                        spend(Spend::NotSpent)
                    }
                })
            },
            |maker| {
                let claim = claim_with_secret();
                maker.maker_search = script(move |_, _| claimed(&claim));
            },
        );
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(node.maker.sent(), [claim_with_secret()]);
        assert_eq!(node.env.published(), [("MAKER".to_owned(), claim_with_secret())]);
        assert!(node.taker.sent().is_empty());
        assert!(node.state().entries.is_empty() && node.state().jobs_total == 0);
    }

    /// The watcher refunds once the refund may start and the refundability check passes; the refund is published
    /// once on the taker coin's topic and the outcome comes once it is final.
    #[test]
    fn refunded_by_the_watcher_at_the_refund_start() {
        let node = node();
        refund_sent_once_found(&node);
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let sent = node.taker.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].0 >= START + LOCK * 3 / 2, "at start + 1.5 × lock");
        assert_eq!(sent[0].1, REFUND_TEMPLATE);
        assert_eq!(node.env.published(), [("TAKER".to_owned(), REFUND_TEMPLATE.to_vec())]);
    }

    /// The refund waits for the coin's refundability check.
    #[test]
    fn the_refund_waits_for_the_refundability_check() {
        let node = node_with(
            |taker| {
                taker.can_refund = script(|now, _| match now < START + 2 * LOCK {
                    true => Ok(CanRefundHtlc::HaveToWait(600)),
                    false => Ok(CanRefundHtlc::CanRefundNow),
                })
            },
            |_| (),
        );
        refund_sent_once_found(&node);
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert!(node.taker.sent.lock().unwrap()[0].0 >= START + 2 * LOCK);
    }

    /// A claim of the taker payment found before the taker lock time, then the taker's own claim of the maker payment:
    /// "claimed by the taker", and the watcher broadcasts nothing.
    #[test]
    fn claimed_by_the_taker_before_the_taker_lock_time() {
        let node = node_with(
            |taker| taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM)),
            |maker| maker.maker_search = script(|_, _| claimed(TAKERS_CLAIM)),
        );
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByTaker));
        assert!(node.maker.sent().is_empty() && node.taker.sent().is_empty());
        assert!(node.env.published().is_empty());
    }

    /// The taker's own refund, final: "refunded by the taker", and the watcher broadcasts nothing.
    #[test]
    fn refunded_by_the_taker() {
        let node = node_with(
            |taker| taker.taker_search = script(|_, _| refunded(TAKERS_REFUND)),
            |_| (),
        );
        assert_eq!(node.run(), Some(WatcherResult::RefundedByTaker));
        assert!(node.taker.sent().is_empty() && node.env.published().is_empty());
    }

    /// A refund that is not final yet is followed until it is.
    #[test]
    fn a_watchers_refund_counts_only_once_final() {
        let node = node_with(
            |taker| taker.finality = script(|now, _| now >= START + 3 * LOCK),
            |_| (),
        );
        refund_sent_once_found(&node);
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert!(node.clock.now() >= START + 3 * LOCK);
    }

    /// D3: without a spend of the maker payment, the watcher claims at the end of the wait (start + 1.0 × lock).
    #[test]
    fn without_the_takers_claim_the_watcher_claims_at_the_end_of_the_wait() {
        let node = node_with(
            |taker| taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM)),
            |maker| {
                let claim = claim_with_secret();
                maker.maker_search = script(move |now, _| match now >= TAKER_LOCK {
                    true => claimed(&claim),
                    false => spend(Spend::NotSpent),
                });
            },
        );
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let sent = node.maker.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].0 >= TAKER_LOCK, "not before the end of the wait");
    }

    /// D3 (b): a failed fetch of the maker payment is tried again at the search interval until the wait ends; then
    /// the watcher claims.
    #[test]
    fn a_failed_fetch_of_the_maker_payment_is_retried_and_then_the_watcher_claims() {
        let node = node_with(
            |taker| taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM)),
            |maker| {
                maker.fetch = script(|now, _| match now < TAKER_LOCK + 1_000 {
                    true => Ok(WatcherAnswer::NotYet("not known".into())),
                    false => Ok(WatcherAnswer::Passed(MAKER_PAYMENT.to_vec())),
                });
                let claim = claim_with_secret();
                maker.maker_search = script(move |_, _| claimed(&claim));
            },
        );
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let fetches = node.maker.fetch_calls.lock().unwrap().clone();
        assert!(fetches.len() > 2);
        let before_end: Vec<_> = fetches.iter().filter(|at| **at < TAKER_LOCK).collect();
        for pair in before_end.windows(2) {
            assert_eq!(pair[1] - pair[0], 300, "at the search interval");
        }
        assert!(node.maker.sent.lock().unwrap()[0].0 >= TAKER_LOCK);
    }

    /// A claim of the taker payment found at or after the taker lock time is claimed for at once, without the wait for
    /// the taker's own claim.
    #[test]
    fn a_claim_found_at_the_taker_lock_time_is_claimed_for_at_once() {
        let node = node_with(
            |taker| taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM)),
            |maker| {
                let claim = claim_with_secret();
                maker.maker_search = script(move |_, _| claimed(&claim));
            },
        );
        // The job starts at the taker lock time and its payment check passes at once.
        node.clock.set(TAKER_LOCK);
        *node.env.conf.lock().unwrap() = serde_json::json!({"watcher_conf": {"wait_taker_payment": 0}});
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(node.maker.sent.lock().unwrap()[0].0, TAKER_LOCK);
    }

    /// The factor of the wait for the taker's own claim comes from `watcher_conf`.
    #[test]
    fn the_wait_factor_comes_from_watcher_conf() {
        let node = node_with(
            |taker| taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM)),
            |maker| {
                let claim = claim_with_secret();
                maker.maker_search = script(move |now, _| match now >= START + LOCK * 19 / 10 {
                    true => claimed(&claim),
                    false => spend(Spend::NotSpent),
                });
            },
        );
        *node.env.conf.lock().unwrap() = serde_json::json!({"watcher_conf": {"wait_maker_payment_spend_factor": 1.9}});
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(node.maker.sent.lock().unwrap()[0].0, START + LOCK * 19 / 10);
    }

    /// B8: after the watcher's refund, the maker's claim of the taker payment becomes final; the watcher reads the
    /// secret and claims the maker payment for the taker, after the refund start.
    #[test]
    fn a_refund_followed_by_a_final_claim_of_the_maker_leads_to_the_watchers_claim() {
        let node = node_with(
            |_| (),
            |maker| {
                let claim = claim_with_secret();
                maker.maker_search = script(move |_, _| claimed(&claim));
            },
        );
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |_, _| match taker.sent.lock().unwrap().is_empty() {
            true => spend(Spend::NotSpent),
            false => claimed(MAKERS_CLAIM),
        });
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(node.taker.sent(), [REFUND_TEMPLATE.to_vec()]);
        assert_eq!(node.maker.sent(), [claim_with_secret()]);
        assert!(node.maker.sent.lock().unwrap()[0].0 >= START + LOCK * 3 / 2);
        assert_eq!(node.env.published(), [
            ("TAKER".to_owned(), REFUND_TEMPLATE.to_vec()),
            ("MAKER".to_owned(), claim_with_secret()),
        ]);
    }

    /// D7: a claim the backend refuses is published once and sent again as the same bytes at each search interval
    /// until the search finds it; then the sends stop.
    #[test]
    fn a_refused_claim_is_sent_again_until_it_is_in_the_chain() {
        let node = node_with(
            |taker| taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM)),
            |maker| {
                maker.send = script(|_, calls| match calls {
                    0 => Err("min relay fee not met".into()),
                    _ => Ok("txid".into()),
                });
                maker.finality = script(|now, _| now >= TAKER_LOCK + 3 * 300);
                let claim = claim_with_secret();
                maker.maker_search = script(move |now, _| match now >= TAKER_LOCK + 3 * 300 {
                    true => claimed(&claim),
                    false => spend(Spend::NotSpent),
                });
            },
        );
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let sent = node.maker.sent.lock().unwrap().clone();
        assert!(sent.len() >= 3, "{}", sent.len());
        assert!(sent.iter().all(|(_, tx)| *tx == claim_with_secret()), "the same bytes");
        for pair in sent.windows(2) {
            assert_eq!(pair[1].0 - pair[0].0, 300);
        }
        assert!(
            sent.last().unwrap().0 < TAKER_LOCK + 3 * 300,
            "no send once it is found"
        );
        assert_eq!(node.env.published().len(), 1, "published once");
    }

    /// D7: the resend of a refused refund stops when someone else spent the output.
    #[test]
    fn a_refused_refund_is_sent_again_until_someone_else_spends_the_output() {
        let node = node_with(|taker| taker.send = script(|_, _| Err("refused".into())), |_| ());
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |_, _| {
            let sends = taker.sent.lock().unwrap().len();
            match sends {
                0..=2 => spend(Spend::NotSpent),
                _ => refunded(TAKERS_REFUND),
            }
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByTaker));
        let sent = node.taker.sent();
        assert_eq!(sent.len(), 3);
        assert!(sent.iter().all(|tx| tx == REFUND_TEMPLATE));
        assert_eq!(node.env.published(), [("TAKER".to_owned(), REFUND_TEMPLATE.to_vec())]);
    }

    /// D7, B9: a refused refund that never gets in is sent again until the job's end, which ends it with the error
    /// outcome.
    #[test]
    fn a_refused_refund_is_sent_again_until_the_job_ends_unsettled() {
        let node = node_with(|taker| taker.send = script(|_, _| Err("refused".into())), |_| ());
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(text)) if text.contains("unsettled")));
        assert!(node.taker.sent().len() > 100);
        assert!(node.clock.now() >= JOB_END);
        assert!(node.state().entries.is_empty() && node.state().jobs_total == 0);
    }

    /// B9: a job that is not settled at the maker payment's lock time plus 30 days ends with the error outcome.
    #[test]
    fn a_job_unsettled_at_its_end_ends_with_the_error_outcome() {
        let node = node_with(
            |taker| taker.taker_search = script(|_, _| spend(Spend::NotYet("spent, not readable yet".into()))),
            |_| (),
        );
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(text)) if text.contains("unsettled")));
        assert!(node.clock.now() >= JOB_END);
    }

    /// B9: a coin method that never returns ends at the job's end, which releases the entry and the counts.
    #[test]
    fn a_coin_method_that_never_returns_ends_at_the_jobs_end() {
        let node = node();
        *node.taker.payment_hangs_until.lock().unwrap() = Some(JOB_END);
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(text)) if text.contains("unsettled")));
        let state = node.state();
        assert!(state.entries.is_empty());
        assert_eq!((state.jobs_total, state.running_fee_checks), (0, 0));
    }

    /// B7: a job received before its taker payment exists looks again at the poll interval and runs to its outcome
    /// once the payment appears.
    #[test]
    fn a_job_received_before_its_payment_exists_runs_to_its_outcome() {
        let node = node_with(
            |taker| {
                taker.payment = script(|now, _| match now < START + 1_000 {
                    true => Ok(WatcherAnswer::NotYet("not found".into())),
                    false => Ok(WatcherAnswer::Passed(PAYMENT.to_vec())),
                });
                taker.taker_search = script(|_, _| refunded(TAKERS_REFUND));
            },
            |_| (),
        );
        assert_eq!(node.run(), Some(WatcherResult::RefundedByTaker));
        assert!(node.taker.payment_calls.lock().unwrap().len() > 10);
    }

    /// Item 1.2: the confirmation wait polls every 15 s.
    #[test]
    fn the_confirmation_wait_polls_every_fifteen_seconds() {
        let node = node_with(
            |taker| {
                taker.payment = script(|_, calls| match calls < 5 {
                    true => Ok(WatcherAnswer::NotYet("one confirmation missing".into())),
                    false => Ok(WatcherAnswer::Passed(PAYMENT.to_vec())),
                });
                taker.taker_search = script(|_, _| refunded(TAKERS_REFUND));
            },
            |_| (),
        );
        assert_eq!(node.run(), Some(WatcherResult::RefundedByTaker));
        let at = node.taker.payment_calls.lock().unwrap().clone();
        assert_eq!(at.len(), 6);
        assert_eq!(at[0], START + 10 + 60, "after the one wait of wait_taker_payment");
        for pair in at.windows(2) {
            assert_eq!(pair[1] - pair[0], 15);
        }
    }

    /// Item 1.2, B3: the payment check gives up at the swap start plus four fifths of the lock duration.
    #[test]
    fn the_payment_check_gives_up_at_four_fifths_of_the_lock_duration() {
        let node = node_with(
            |taker| taker.payment = script(|_, _| Err("the server does not answer".into())),
            |_| (),
        );
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(text)) if text.contains("four fifths")));
        let last = *node.taker.payment_calls.lock().unwrap().last().unwrap();
        assert!(
            (START + LOCK * 4 / 5..START + LOCK * 4 / 5 + 15).contains(&last),
            "{last}"
        );
        assert!(node.taker.searched_payments.lock().unwrap().is_empty());
    }

    /// `Undetermined` is looked at again within the bounds; at the refund start an undetermined search does not
    /// refund.
    #[test]
    fn an_undetermined_answer_is_looked_at_again() {
        let node = node_with(
            |taker| {
                taker.payment = script(|_, calls| match calls < 3 {
                    true => Ok(WatcherAnswer::Undetermined(undetermined_read())),
                    false => Ok(WatcherAnswer::Passed(PAYMENT.to_vec())),
                });
                taker.taker_search = script(|now, _| match now < START + 2 * LOCK {
                    true => spend(Spend::Undetermined(undetermined_read())),
                    false => refunded(TAKERS_REFUND),
                });
            },
            |_| (),
        );
        assert_eq!(node.run(), Some(WatcherResult::RefundedByTaker));
        assert!(node.taker.sent().is_empty(), "no refund on an undetermined search");
    }

    /// `Refused` from a coin method stops the job; the spend search receives the payment bytes the check returned.
    #[test]
    fn refused_stops_the_job_and_the_search_gets_the_checked_payment() {
        let node = node_with(
            |taker| taker.taker_search = script(|_, _| spend(Spend::Refused("not the expected HTLC".into()))),
            |_| (),
        );
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(text)) if text.contains("refused")));
        assert_eq!(*node.taker.searched_payments.lock().unwrap(), [PAYMENT.to_vec()]);

        let node = node_with(
            |taker| taker.payment = script(|_, _| Ok(WatcherAnswer::Refused("output 0 is not the HTLC".into()))),
            |_| (),
        );
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(_))));
        assert_eq!(node.taker.payment_calls.lock().unwrap().len(), 1);
    }

    /// A spend of the maker payment that is neither the watcher's claim nor another claim (the maker's refund, final)
    /// ends the job with the error outcome.
    #[test]
    fn a_spend_that_is_neither_the_expected_claim_nor_refund_is_the_error_outcome() {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|now, _| {
                    if now >= TAKER_LOCK {
                        claimed(MAKERS_CLAIM)
                    } else {
                        spend(Spend::NotSpent)
                    }
                })
            },
            |maker| maker.maker_search = script(|_, _| refunded(b"makers-refund")),
        );
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(text)) if text.contains("refunded")));
    }

    /// Two payloads with the same fee identifier and different publishing keys run as two jobs; a payload whose
    /// payment identifier differs from a running job's runs as its own job.
    #[test]
    fn same_fee_with_another_key_or_payment_runs_as_its_own_job() {
        let node = node_with(
            |taker| taker.taker_search = script(|_, _| refunded(TAKERS_REFUND)),
            |_| (),
        );
        let (env, jobs) = (node.env.clone(), node.jobs.clone());
        let mut replaced = payload();
        replaced.taker_payment_hash = vec![0xaa; 32];
        let results = block_on(futures::future::join3(
            watch_payload(env.clone(), jobs.clone(), payload(), PUBLISHER.to_vec()),
            watch_payload(env.clone(), jobs.clone(), payload(), vec![7; 33]),
            watch_payload(env, jobs, replaced, PUBLISHER.to_vec()),
        ));
        assert_eq!(results.0, Some(WatcherResult::RefundedByTaker));
        assert_eq!(results.1, Some(WatcherResult::RefundedByTaker));
        assert_eq!(results.2, Some(WatcherResult::RefundedByTaker));
        assert_eq!(node.taker.fee_calls.load(Ordering::SeqCst), 3);
    }

    /// The entry is held until the job ends, however long that takes; then a repeat of the swap starts a new job.
    #[test]
    fn the_entry_is_held_until_the_job_ends() {
        let node = node();
        *node.taker.payment_hangs_until.lock().unwrap() = Some(START + 10);
        let (env, jobs) = (node.env.clone(), node.jobs.clone());
        block_on(async {
            let mut job = Box::pin(watch_payload(env.clone(), jobs.clone(), payload(), PUBLISHER.to_vec()));
            for _ in 0..10 {
                assert!(futures::poll!(&mut job).is_pending());
            }
            assert_eq!(node.state().jobs_total, 1, "the job runs its payment check");
            // Days later the job still runs, and a repeat is refused.
            node.clock.set(START + 6 * 3600 + 1);
            let repeat = admit(env.as_ref(), &jobs, &payload(), &PUBLISHER).await;
            assert_eq!(repeat.err(), Some(Refusal::Running));
            node.clock.set(TAKER_LOCK + 10 * 24 * 3600);
            let repeat = admit(env.as_ref(), &jobs, &payload(), &PUBLISHER).await;
            assert_eq!(repeat.err(), Some(Refusal::Running));
            drop(job);
        });
        assert!(
            node.admit(&payload(), &PUBLISHER).is_ok(),
            "a new job for an ended swap"
        );
    }

    // ── Round 2: finality of the maker's claim after a refund, the own claim without a fetch, floors, identifiers ──

    /// B8: after the watcher's refund, a claim of the taker payment that is found but never becomes final does not lead
    /// to a claim of the maker payment before the claim deadline; the refused refund is still sent again. At the claim
    /// deadline the maker payment is claimed (status note of 2026-12-27 on the two deadlines), and the job ends at its
    /// end.
    #[test]
    fn after_the_refund_a_claim_that_never_becomes_final_leads_to_the_claim_of_the_maker_payment_at_the_deadline() {
        let node = node_with(|taker| taker.send = script(|_, _| Err("refused".into())), |_| ());
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |_, _| match taker.sent.lock().unwrap().is_empty() {
            true => spend(Spend::NotSpent),
            false => claimed(MAKERS_CLAIM),
        });
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(text)) if text.contains("unsettled")));
        assert_eq!(
            node.maker.sent.lock().unwrap()[0].0,
            CLAIM_DEADLINE,
            "the claim of the maker payment"
        );
        assert!(node.taker.sent().len() > 2, "the refund is sent again");
        let published = node.env.published();
        assert!(
            published
                .iter()
                .all(|(ticker, tx)| ticker == "TAKER" || (ticker == "MAKER" && *tx == claim_with_secret())),
            "the maker's claim of the taker payment is not published"
        );
    }

    /// B8: after the watcher's refund, a claim of the taker payment that does not become final and is then replaced by
    /// the refund ends with the refund once it is final.
    #[test]
    fn after_the_refund_a_claim_replaced_by_the_refund_ends_with_the_refund() {
        let node = node();
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
            let sent_at = taker.sent.lock().unwrap().first().map(|(at, _)| *at);
            match sent_at {
                None => spend(Spend::NotSpent),
                Some(at) if now < at + 3_000 => claimed(MAKERS_CLAIM),
                Some(_) => refunded(REFUND_TEMPLATE),
            }
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert!(node.maker.sent().is_empty());
    }

    /// B8: after the watcher's refund, the maker's claim of the taker payment leads to the watcher's claim of the maker
    /// payment only once it is final.
    #[test]
    fn after_the_refund_the_maker_payment_is_claimed_once_the_makers_claim_is_final() {
        let final_from = START + 14_000;
        let node = node_with(
            |taker| taker.finality = script(move |now, _| now >= final_from),
            |maker| {
                let claim = claim_with_secret();
                maker.maker_search = script(move |_, _| claimed(&claim));
            },
        );
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |_, _| match taker.sent.lock().unwrap().is_empty() {
            true => spend(Spend::NotSpent),
            false => claimed(MAKERS_CLAIM),
        });
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let claims = node.maker.sent.lock().unwrap().clone();
        assert_eq!(claims.len(), 1);
        assert!(claims[0].0 >= final_from, "not before the maker's claim is final");
        assert!(node.taker.sent.lock().unwrap()[0].0 < final_from);
    }

    /// D3: the maker payment cannot be fetched; the watcher's claim after the wait settles the job once it is final.
    #[test]
    fn the_watchers_final_claim_settles_without_a_fetched_maker_payment() {
        let final_from = TAKER_LOCK + 600;
        let node = node_with(
            |taker| taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM)),
            |maker| {
                maker.fetch = script(|_, _| Ok(WatcherAnswer::NotYet("not known".into())));
                maker.finality = script(move |now, _| now >= final_from);
            },
        );
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(node.maker.sent(), [claim_with_secret()]);
        assert!(node.clock.now() >= final_from && node.clock.now() < final_from + 300);
        assert!(node.maker.fetch_calls.lock().unwrap().len() > 2);
    }

    /// D3, D7: a refused claim of a maker payment that cannot be fetched is sent again until it is mined and final;
    /// no send follows.
    #[test]
    fn a_refused_claim_without_a_fetched_maker_payment_is_sent_again_until_it_is_final() {
        let final_from = TAKER_LOCK + 900;
        let node = node_with(
            |taker| taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM)),
            |maker| {
                maker.fetch = script(|_, _| Ok(WatcherAnswer::NotYet("not known".into())));
                maker.send = script(|_, calls| match calls {
                    0 => Err("min relay fee not met".into()),
                    _ => Ok("txid".into()),
                });
                maker.finality = script(move |now, _| now >= final_from);
            },
        );
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let sent: Vec<u64> = node.maker.sent.lock().unwrap().iter().map(|(at, _)| *at).collect();
        assert_eq!(sent, [TAKER_LOCK, TAKER_LOCK + 300, TAKER_LOCK + 600]);
    }

    /// A `search_interval` of 0 searches once per second, not back to back; a negative wait is no wait.
    #[test]
    fn the_watcher_conf_waits_take_their_floors() {
        let conf = WatcherConf::from_node_conf(&serde_json::json!({"watcher_conf": {
            "wait_taker_payment": -5,
            "search_interval": 0
        }}));
        assert_eq!((conf.wait_taker_payment, conf.search_interval), (0., 1.));
        assert_eq!((MIN_WAIT_SECS, MIN_SEARCH_INTERVAL_SECS), (0., 1.));

        let node = node_with(
            |taker| {
                taker.taker_search = script(|now, _| match now < START + 200 {
                    true => spend(Spend::NotSpent),
                    false => refunded(TAKERS_REFUND),
                })
            },
            |_| (),
        );
        *node.env.conf.lock().unwrap() =
            serde_json::json!({"watcher_conf": {"search_interval": 0, "wait_taker_payment": -5}});
        assert_eq!(node.run(), Some(WatcherResult::RefundedByTaker));
        // The searches while the payment is not spent; the refund found at the end is followed at once.
        let at: Vec<u64> = node
            .taker
            .search_at
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|at| *at < START + 200)
            .collect();
        assert_eq!(at[0], START + 10, "no wait before the payment check");
        assert!(at.len() > 100);
        for pair in at.windows(2) {
            assert_eq!(pair[1] - pair[0], 1);
        }
    }

    /// The watcher's own claim and refund are recognized by their identifier, not byte for byte (a found transaction
    /// may carry other witness data).
    #[test]
    fn the_outcome_compares_the_watchers_transactions_by_identifier() {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|now, _| match now >= TAKER_LOCK {
                    true => claimed(MAKERS_CLAIM),
                    false => spend(Spend::NotSpent),
                })
            },
            |maker| {
                let found = [claim_with_secret(), b"|other witness".to_vec()].concat();
                maker.maker_search = script(move |_, _| claimed(&found));
                // Only the search's answer can settle the job here.
                maker.never_final.lock().unwrap().push(claim_with_secret());
            },
        );
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));

        let node = node_with(|_| (), |_| ());
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |_, _| match taker.sent.lock().unwrap().is_empty() {
            true => spend(Spend::NotSpent),
            false => refunded(&[REFUND_TEMPLATE, b"|other witness"].concat()),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert!(same_tx(node.taker.as_ref(), b"tx|a", b"tx|b"));
        assert!(!same_tx(node.taker.as_ref(), b"tx-1", b"tx-2"));
    }

    // ── Round 2 additions: the swap start ahead of the clock, the resend after acceptance ──

    /// A swap start more than [`MAX_START_SKEW_SECS`] ahead of the node's clock is refused right after the lock
    /// duration, before the own-swap check and any coin call; a start 9 minutes ahead is admitted.
    #[test]
    fn a_swap_start_more_than_ten_minutes_ahead_is_refused_before_any_lookup() {
        assert_eq!(MAX_START_SKEW_SECS, 600);
        let node = node();
        let mut ahead = payload();
        ahead.swap_started_at = node.clock.now() + 11 * 60;
        // Also an own swap: the start is checked first.
        node.env.own_swaps.lock().unwrap().insert(ahead.uuid);
        assert_eq!(node.admit(&ahead, &PUBLISHER).err(), Some(Refusal::StartAhead));
        assert_eq!(node.taker.detections.load(Ordering::SeqCst), 0);
        assert_eq!(node.maker.detections.load(Ordering::SeqCst), 0);
        assert!(node.state().entries.is_empty() && node.state().running_fee_checks == 0);

        node.env.own_swaps.lock().unwrap().clear();
        let mut near = payload();
        near.swap_started_at = node.clock.now() + 9 * 60;
        assert!(node.admit(&near, &PUBLISHER).is_ok());
    }

    /// An accepted claim whose output a later round finds determined "not spent" is sent again with the same bytes and
    /// not published again; a round that finds it not readable or undetermined sends nothing.
    #[test]
    fn an_accepted_claim_found_not_spent_later_is_sent_again() {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|now, _| match now >= TAKER_LOCK {
                    true => claimed(MAKERS_CLAIM),
                    false => spend(Spend::NotSpent),
                })
            },
            |_| (),
        );
        // Rounds counted from the claim's send; the claim is final from the last of them.
        let maker = node.maker.clone();
        let since_send = move |now: u64| maker.sent.lock().unwrap().first().map(|(at, _)| now - at);
        let since = since_send.clone();
        *node.maker.finality.lock().unwrap() = Box::new(move |now, _| since(now).is_some_and(|secs| secs >= 1_200));
        let claim = claim_with_secret();
        *node.maker.maker_search.lock().unwrap() = Box::new(move |now, _| match since_send(now) {
            None | Some(0) => spend(Spend::NotSpent),
            Some(300) => spend(Spend::NotYet("not readable yet".into())),
            Some(600) => spend(Spend::Undetermined(undetermined_read())),
            Some(900) => spend(Spend::NotSpent),
            Some(_) => claimed(&claim),
        });
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let sent = node.maker.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].0 - sent[0].0, 900);
        assert!(sent.iter().all(|(_, tx)| *tx == claim_with_secret()), "the same bytes");
        assert_eq!(node.env.published().len(), 1, "published once");
    }

    /// An accepted refund whose output a later round finds determined "not spent" is sent again with the same bytes;
    /// a round that finds it not readable or undetermined sends nothing.
    #[test]
    fn an_accepted_refund_found_not_spent_later_is_sent_again() {
        let node = node();
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
            let sent_at = taker.sent.lock().unwrap().first().map(|(at, _)| *at);
            match sent_at.map(|at| now - at) {
                None | Some(0) => spend(Spend::NotSpent),
                Some(300) => spend(Spend::NotYet("not readable yet".into())),
                Some(600) => spend(Spend::Undetermined(undetermined_read())),
                Some(900) => spend(Spend::NotSpent),
                Some(_) => refunded(REFUND_TEMPLATE),
            }
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let sent = node.taker.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].0 - sent[0].0, 900);
        assert!(sent.iter().all(|(_, tx)| tx == REFUND_TEMPLATE));
        assert_eq!(node.env.published().len(), 1, "published once");
    }

    // ── Position 17: the maker's taker-coin key (CRD ch.09 §9.10B, the second status note of 2026-12-23) ──

    /// The payload's 16 positions of CRD ch.09 §9.10A item 20.1, as a reference taker writes them.
    #[derive(Serialize)]
    struct SixteenPositions {
        uuid: Uuid,
        secret_hash: Vec<u8>,
        maker_payment_spend_preimage: Vec<u8>,
        taker_payment_refund_preimage: Vec<u8>,
        swap_started_at: u64,
        lock_duration: u64,
        taker_coin: String,
        taker_fee_hash: Vec<u8>,
        taker_payment_hash: Vec<u8>,
        taker_coin_start_block: u64,
        taker_payment_confirmations: u64,
        taker_payment_requires_nota: Option<bool>,
        maker_coin: String,
        maker_pub: Vec<u8>,
        maker_payment_hash: Vec<u8>,
        maker_coin_start_block: u64,
    }

    /// The message envelope of a reference taker.
    #[derive(Serialize)]
    enum ReferenceMsg {
        TakerSwapWatcherMsg(SixteenPositions),
    }

    fn sixteen_positions(data: &TakerSwapWatcherData) -> SixteenPositions {
        SixteenPositions {
            uuid: data.uuid,
            secret_hash: data.secret_hash.clone(),
            maker_payment_spend_preimage: data.maker_payment_spend_preimage.clone(),
            taker_payment_refund_preimage: data.taker_payment_refund_preimage.clone(),
            swap_started_at: data.swap_started_at,
            lock_duration: data.lock_duration,
            taker_coin: data.taker_coin.clone(),
            taker_fee_hash: data.taker_fee_hash.clone(),
            taker_payment_hash: data.taker_payment_hash.clone(),
            taker_coin_start_block: data.taker_coin_start_block,
            taker_payment_confirmations: data.taker_payment_confirmations,
            taker_payment_requires_nota: data.taker_payment_requires_nota,
            maker_coin: data.maker_coin.clone(),
            maker_pub: data.maker_pub.clone(),
            maker_payment_hash: data.maker_payment_hash.clone(),
            maker_coin_start_block: data.maker_coin_start_block,
        }
    }

    /// The MessagePack bytes of the envelope of a payload whose positions are `positions`, written as an array: a map
    /// of one entry, the variant 0, then the array (of 16 to 18 positions, an array 16 header).
    fn positional(positions: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = vec![0x81, 0x00, 0xdc, 0x00, positions.len() as u8];
        for position in positions {
            bytes.extend_from_slice(position);
        }
        bytes
    }

    /// The MessagePack bytes of each of the 16 positions of `data`, in order.
    fn encoded_positions(data: &TakerSwapWatcherData) -> Vec<Vec<u8>> {
        fn one<T: Serialize>(value: &T) -> Vec<u8> { mm2_p2p::encode_message(value).unwrap() }
        vec![
            one(&data.uuid),
            one(&data.secret_hash),
            one(&data.maker_payment_spend_preimage),
            one(&data.taker_payment_refund_preimage),
            one(&data.swap_started_at),
            one(&data.lock_duration),
            one(&data.taker_coin),
            one(&data.taker_fee_hash),
            one(&data.taker_payment_hash),
            one(&data.taker_coin_start_block),
            one(&data.taker_payment_confirmations),
            one(&data.taker_payment_requires_nota),
            one(&data.maker_coin),
            one(&data.maker_pub),
            one(&data.maker_payment_hash),
            one(&data.maker_coin_start_block),
        ]
    }

    fn decoded(bytes: &[u8]) -> TakerSwapWatcherData {
        match mm2_p2p::decode_message::<SwapWatcherMsg>(bytes).expect("the payload decodes") {
            SwapWatcherMsg::TakerSwapWatcherMsg(data) => data,
        }
    }

    /// The maker's taker-coin key of the tests: a usable compressed public key (the curve's generator point).
    const MAKER_TAKER_COIN_KEY: [u8; 33] = [
        0x02, 0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce, 0x87, 0x0b, 0x07, 0x02,
        0x9b, 0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81, 0x5b, 0x16, 0xf8, 0x17, 0x98,
    ];

    /// A Reloaded payload has 17 positions: positions 1 to 16 as a reference taker writes them, position 17 the
    /// maker's taker-coin key.
    #[test]
    fn position_17_is_written_after_the_16_positions() {
        let mut data = payload();
        data.maker_taker_coin_pub = Some(MAKER_TAKER_COIN_KEY.to_vec());
        let bytes = mm2_p2p::encode_message(&SwapWatcherMsg::TakerSwapWatcherMsg(data.clone())).unwrap();
        let mut positions = encoded_positions(&data);
        positions.push(mm2_p2p::encode_message(&MAKER_TAKER_COIN_KEY.to_vec()).unwrap());
        assert!(bytes == positional(&positions), "17 positions");
        let reference = mm2_p2p::encode_message(&ReferenceMsg::TakerSwapWatcherMsg(sixteen_positions(&data))).unwrap();
        assert!(reference == positional(&encoded_positions(&data)), "16 positions");
        assert!(
            decoded(&bytes).maker_taker_coin_pub == Some(MAKER_TAKER_COIN_KEY.to_vec()),
            "position 17 decodes"
        );
    }

    /// A payload of 16 positions, a reference taker's, decodes with position 17 absent; without it the payload is
    /// written with 16 positions.
    #[test]
    fn a_payload_of_16_positions_decodes_with_position_17_absent() {
        let data = payload();
        let reference = mm2_p2p::encode_message(&ReferenceMsg::TakerSwapWatcherMsg(sixteen_positions(&data))).unwrap();
        let decoded = decoded(&reference);
        assert!(decoded.maker_taker_coin_pub.is_none(), "position 17 is absent");
        assert!(decoded.maker_pub == data.maker_pub, "position 14 decodes");
        assert_eq!(decoded.maker_coin_start_block, data.maker_coin_start_block);
        let written = mm2_p2p::encode_message(&SwapWatcherMsg::TakerSwapWatcherMsg(data)).unwrap();
        assert!(written == reference, "written with 16 positions");
    }

    /// A nil at position 17 decodes as absent.
    #[test]
    fn a_nil_at_position_17_decodes_as_absent() {
        let data = payload();
        let mut positions = encoded_positions(&data);
        positions.push(mm2_p2p::encode_message(&None::<Vec<u8>>).unwrap());
        assert_eq!(positions[16], [0xc0], "a nil");
        assert!(
            decoded(&positional(&positions)).maker_taker_coin_pub.is_none(),
            "a nil is absent"
        );
    }

    /// A payload of 18 positions decodes (CRD ch.09 §9.10A item 20.2): the trailing position is ignored.
    #[test]
    fn a_payload_of_18_positions_decodes() {
        let data = payload();
        let mut positions = encoded_positions(&data);
        positions.push(mm2_p2p::encode_message(&MAKER_TAKER_COIN_KEY.to_vec()).unwrap());
        positions.push(mm2_p2p::encode_message(&42u64).unwrap());
        let decoded = decoded(&positional(&positions));
        assert!(
            decoded.maker_taker_coin_pub == Some(MAKER_TAKER_COIN_KEY.to_vec()),
            "position 17 decodes"
        );
        assert!(decoded.maker_pub == data.maker_pub, "position 14 decodes");
    }

    /// A node whose taker payment's HTLC names the maker's taker-coin key, which differs from position 14.
    fn node_with_two_maker_keys() -> Node {
        node_with(
            |taker| taker.htlc_maker_key = Some(MAKER_TAKER_COIN_KEY.to_vec()),
            |_| (),
        )
    }

    fn with_position_17(key: &[u8]) -> TakerSwapWatcherData {
        let mut data = payload();
        data.maker_taker_coin_pub = Some(key.to_vec());
        data
    }

    /// A job whose payload carries position 17 uses it for the taker-coin HTLC and runs to the watcher's claim.
    #[test]
    fn a_job_with_two_maker_keys_and_position_17_is_claimed_by_the_watcher() {
        let node = node_with_two_maker_keys();
        *node.taker.taker_search.lock().unwrap() = Box::new(|now, _| {
            if now >= TAKER_LOCK {
                claimed(MAKERS_CLAIM)
            } else {
                spend(Spend::NotSpent)
            }
        });
        let claim = claim_with_secret();
        *node.maker.maker_search.lock().unwrap() = Box::new(move |_, _| claimed(&claim));
        let outcome = node.watch(with_position_17(&MAKER_TAKER_COIN_KEY), &PUBLISHER);
        assert_eq!(outcome, Some(WatcherResult::ClaimedByWatcher));
        assert!(node.maker.sent() == [claim_with_secret()], "the claim is sent");
        let asked = node.taker.maker_keys_asked.lock().unwrap().clone();
        assert!(
            !asked.is_empty() && asked.iter().all(|key| *key == MAKER_TAKER_COIN_KEY.to_vec()),
            "the taker coin is asked with position 17"
        );
    }

    /// The same job runs to the watcher's refund.
    #[test]
    fn a_job_with_two_maker_keys_and_position_17_is_refunded_by_the_watcher() {
        let node = node_with_two_maker_keys();
        refund_sent_once_found(&node);
        let outcome = node.watch(with_position_17(&MAKER_TAKER_COIN_KEY), &PUBLISHER);
        assert_eq!(outcome, Some(WatcherResult::RefundedByWatcher));
        assert!(node.taker.sent() == [REFUND_TEMPLATE.to_vec()], "the refund is sent");
        let asked = node.taker.maker_keys_asked.lock().unwrap().clone();
        assert!(
            !asked.is_empty() && asked.iter().all(|key| *key == MAKER_TAKER_COIN_KEY.to_vec()),
            "the taker coin is asked with position 17"
        );
    }

    /// Without position 17, position 14 serves the taker coin too, and the payment check refuses the swap of a maker
    /// with two keys.
    #[test]
    fn a_job_with_two_maker_keys_without_position_17_ends_in_the_payment_check_refusal() {
        let node = node_with_two_maker_keys();
        match node.run() {
            Some(WatcherResult::StoppedOnError(text)) => {
                assert!(
                    text.starts_with("the taker payment check refused"),
                    "the payment check refused"
                )
            },
            _ => panic!("not the payment check's refusal"),
        }
        assert!(
            *node.taker.maker_keys_asked.lock().unwrap() == [payload().maker_pub],
            "the taker coin is asked with position 14"
        );
        assert!(node.taker.sent().is_empty() && node.maker.sent().is_empty());
    }

    /// A position 17 that is not a usable key makes the payment check refuse, before the coin is asked.
    #[test]
    fn a_position_17_of_5_bytes_makes_the_payment_check_refuse() {
        let node = node();
        match node.watch(with_position_17(&[2; 5]), &PUBLISHER) {
            Some(WatcherResult::StoppedOnError(text)) => {
                assert!(
                    text.starts_with("the taker payment check refused"),
                    "the payment check refused"
                )
            },
            _ => panic!("not the payment check's refusal"),
        }
        assert!(
            node.taker.payment_calls.lock().unwrap().is_empty(),
            "the coin is not asked"
        );
        assert_eq!(
            node.taker.fee_calls.load(Ordering::SeqCst),
            1,
            "the fee check ran as before"
        );
    }

    /// A position 17 equal to position 14 (a maker with one key) runs as a payload without it.
    #[test]
    fn a_position_17_equal_to_position_14_runs_as_without_it() {
        let single_key = MAKER_TAKER_COIN_KEY.to_vec();
        let one_key = |position_17: bool| {
            let mut data = payload();
            data.maker_pub = single_key.clone();
            if position_17 {
                data.maker_taker_coin_pub = Some(single_key.clone());
            }
            data
        };
        let run = |data: TakerSwapWatcherData| {
            let node = node_with(|taker| taker.htlc_maker_key = Some(single_key.clone()), |_| ());
            refund_sent_once_found(&node);
            let outcome = node.watch(data, &PUBLISHER);
            let asked = node.taker.maker_keys_asked.lock().unwrap().clone();
            let sent = node.taker.sent.lock().unwrap().clone();
            (outcome, asked, sent)
        };
        let without = run(one_key(false));
        let with = run(one_key(true));
        assert_eq!(without.0, Some(WatcherResult::RefundedByWatcher));
        assert!(with == without, "the same run with and without position 17");
    }

    // ── Jobs kept over a restart (CRD ch.09 §9.10B B12) ──────────────

    /// The store of the jobs in memory, as the node's file of the stored watcher jobs keeps them; its reads and writes
    /// can be made to fail.
    #[derive(Default)]
    struct MemStore {
        rows: Mutex<HashMap<JobKey, StoredJob>>,
        fail_reads: AtomicBool,
        fail_writes: AtomicBool,
        /// The cut of each deletion, in order.
        deletions: Mutex<Vec<u64>>,
        /// Runs once, right after the next read of the jobs not ended.
        after_read: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// The rows that read as a value this build does not write.
        unreadable: Mutex<HashSet<JobKey>>,
        /// A further row not ended that cannot be read, not even its key.
        keyless_unreadable: AtomicBool,
    }

    impl MemStore {
        fn write<T>(&self, write: impl FnOnce(&mut HashMap<JobKey, StoredJob>) -> T) -> Result<T, String> {
            if self.fail_writes.load(Ordering::SeqCst) {
                return Err("the disk is full".to_owned());
            }
            Ok(write(&mut self.rows.lock().unwrap()))
        }

        fn update(&self, key: &JobKey, update: impl FnOnce(&mut StoredJob)) -> Result<(), String> {
            self.write(|rows| {
                if let Some(row) = rows.get_mut(key) {
                    update(row);
                }
            })
        }

        fn row(&self, key: &JobKey) -> Option<StoredJob> { self.rows.lock().unwrap().get(key).cloned() }
    }

    impl WatcherStore for MemStore {
        fn insert(&self, job: &StoredJob) -> Result<(), String> {
            self.write(|rows| match rows.contains_key(&job.key) {
                true => Err("a row with this key exists".to_owned()),
                false => {
                    rows.insert(job.key.clone(), job.clone());
                    Ok(())
                },
            })?
        }

        fn set_check(&self, key: &JobKey, check: StoredCheck) -> Result<(), String> {
            self.update(key, |row| row.check = check)
        }

        fn set_own_tx(&self, key: &JobKey, tx_id: &[u8]) -> Result<(), String> {
            self.update(key, |row| row.own_tx_id = Some(tx_id.to_vec()))
        }

        fn set_job_end(&self, key: &JobKey, job_end: u64) -> Result<(), String> {
            self.update(key, |row| row.job_end = job_end)
        }

        fn set_ended(&self, key: &JobKey, ended_at: u64, outcome: StoredOutcome) -> Result<(), String> {
            self.update(key, |row| {
                if row.ended.is_none() {
                    row.ended = Some((ended_at, outcome));
                }
            })
        }

        fn contains(&self, key: &JobKey) -> Result<bool, String> {
            if self.fail_reads.load(Ordering::SeqCst) {
                return Err("the database is locked".to_owned());
            }
            Ok(self.rows.lock().unwrap().contains_key(key))
        }

        fn not_ended(&self) -> Result<Vec<Result<StoredJob, UnreadableJob>>, String> {
            if self.fail_reads.load(Ordering::SeqCst) {
                return Err("the database is locked".to_owned());
            }
            let unreadable = self.unreadable.lock().unwrap();
            let mut rows: Vec<_> = self
                .rows
                .lock()
                .unwrap()
                .values()
                .filter(|row| row.ended.is_none())
                .map(|row| match unreadable.contains(&row.key) {
                    true => Err(UnreadableJob {
                        key: Some(row.key.clone()),
                        reason: "not a stored watcher job's check".to_owned(),
                    }),
                    false => Ok(row.clone()),
                })
                .collect();
            drop(unreadable);
            if self.keyless_unreadable.load(Ordering::SeqCst) {
                rows.push(Err(UnreadableJob {
                    key: None,
                    reason: "not a stored watcher job's key".to_owned(),
                }));
            }
            let hook = self.after_read.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
            Ok(rows)
        }

        fn delete_ended_before(&self, before: u64) -> Result<usize, String> {
            self.deletions.lock().unwrap().push(before);
            self.write(|rows| {
                let count = rows.len();
                rows.retain(|_, row| !row.ended.is_some_and(|(at, _)| at < before));
                count - rows.len()
            })
        }
    }

    /// The key of the job of [`payload`] signed by [`PUBLISHER`].
    fn job_key() -> JobKey { payload().job_key(&PUBLISHER) }

    /// Whether `haystack` holds the bytes of `needle`.
    fn holds(haystack: &[u8], needle: &[u8]) -> bool { haystack.windows(needle.len()).any(|window| window == needle) }

    impl Node {
        /// Gives the node a store of the jobs.
        fn with_store(self) -> Node {
            *self.env.store.lock().unwrap() = Some(Arc::new(MemStore::default()));
            self
        }

        fn store(&self) -> Arc<MemStore> { self.env.store.lock().unwrap().clone().unwrap() }

        /// The stored row of the job of [`payload`].
        fn row(&self) -> Option<StoredJob> { self.store().row(&job_key()) }

        /// The same node after a restart: the same clock, coins, configuration and store, and no job in memory.
        fn restarted(&self) -> Node {
            let env = TestEnv::new(self.clock.clone());
            env.add(self.taker.clone());
            env.add(self.maker.clone());
            *env.conf.lock().unwrap() = self.env.conf.lock().unwrap().clone();
            *env.store.lock().unwrap() = self.env.store.lock().unwrap().clone();
            *env.file_store.lock().unwrap() = self.env.file_store.lock().unwrap().clone();
            *env.coin_entries.lock().unwrap() = self.env.coin_entries.lock().unwrap().clone();
            Node {
                clock: self.clock.clone(),
                env,
                jobs: Arc::new(WatcherJobs::default()),
                taker: self.taker.clone(),
                maker: self.maker.clone(),
            }
        }

        /// Runs the job of [`payload`] until `crash_point` holds, then drops it, as a node that stops abruptly does.
        fn crash_when(&self, crash_point: impl Fn(&Node) -> bool) {
            block_on(async {
                let mut job = Box::pin(watch_payload(
                    self.env.clone(),
                    self.jobs.clone(),
                    payload(),
                    PUBLISHER.to_vec(),
                ));
                for _ in 0..100_000 {
                    assert!(
                        futures::poll!(&mut job).is_pending(),
                        "the job ended before the crash point"
                    );
                    if crash_point(self) {
                        return;
                    }
                }
                panic!("the crash point was never reached");
            });
        }

        /// One resume pass.
        fn resume(&self) -> Vec<ResumedJob> { block_on(resume_stored_jobs(self.env.clone(), self.jobs.clone())) }

        /// One resume pass that starts one job, run to its outcome.
        fn resume_one(&self) -> Option<WatcherResult> {
            let mut resumed = self.resume();
            assert_eq!(resumed.len(), 1, "one job resumes");
            block_on(resumed.remove(0))
        }

        fn sweep(&self) { sweep_stored_jobs(self.env.as_ref(), &self.jobs) }
    }

    fn passed_check(check: StoredCheck) -> impl Fn(&Node) -> bool {
        move |node: &Node| node.row().is_some_and(|row| row.check == check)
    }

    /// The watcher refunds at the refund start; the refund is found once it was sent.
    fn refund_scenario() -> Node {
        let node = node().with_store();
        refund_sent_once_found(&node);
        node
    }

    /// The watcher refunds, and its refund is final only at start + 3 × lock.
    fn slow_refund_scenario() -> Node {
        let node = node_with(
            |taker| taker.finality = script(|now, _| now >= START + 3 * LOCK),
            |_| (),
        )
        .with_store();
        refund_sent_once_found(&node);
        node
    }

    /// The maker claims the taker payment after the taker lock time and the watcher claims for the taker; its claim is
    /// final two hours later.
    fn watchers_claim_scenario() -> Node {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|now, _| match now >= TAKER_LOCK {
                    true => claimed(MAKERS_CLAIM),
                    false => spend(Spend::NotSpent),
                })
            },
            |maker| maker.finality = script(|now, _| now >= TAKER_LOCK + 2 * 3600),
        )
        .with_store();
        let maker = node.maker.clone();
        *node.maker.maker_search.lock().unwrap() = Box::new(move |_, _| match maker.sent.lock().unwrap().is_empty() {
            true => spend(Spend::NotSpent),
            false => claimed(&claim_with_secret()),
        });
        node
    }

    /// The maker claims the taker payment before the taker lock time, and the taker claims the maker payment itself.
    fn takers_claim_scenario() -> Node {
        node_with(
            |taker| {
                taker.taker_search = script(|now, _| match now >= START + 1_000 {
                    true => claimed(MAKERS_CLAIM),
                    false => spend(Spend::NotSpent),
                })
            },
            |maker| {
                maker.maker_search = script(|now, _| match now >= START + LOCK / 2 {
                    true => claimed(TAKERS_CLAIM),
                    false => spend(Spend::NotSpent),
                })
            },
        )
        .with_store()
    }

    /// B12: the job is stored once its fee check passed, with the payload, the job's end and the furthest check; the
    /// payment check, the watcher's refund and the job's end are recorded in its row.
    #[test]
    fn a_job_is_stored_after_its_fee_check_and_its_row_follows_the_job() {
        let node = refund_scenario();
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let row = node.row().expect("the job is stored");
        assert!(
            row.key == job_key(),
            "the key: fee identifier, publishing key, payment identifier"
        );
        assert!(row.swap_id == payload().uuid && row.taker_coin == "TAKER" && row.maker_coin == "MAKER");
        assert!(
            row.payload == mm2_p2p::encode_message(&payload()).unwrap(),
            "the payload as received"
        );
        assert_eq!(row.check, StoredCheck::Payment);
        assert_eq!(row.job_end, JOB_END);
        assert!(
            row.own_tx_id.as_deref() == Some(REFUND_TEMPLATE),
            "the refund's identifier"
        );
        assert!(matches!(row.ended, Some((_, StoredOutcome::RefundedByWatcher))));
        assert_eq!(node.state().store_write_warns, 0);
    }

    /// B12: a payload whose fee check fails leaves no row.
    #[test]
    fn a_payload_whose_fee_check_fails_leaves_no_row() {
        let node = node_with(
            |taker| taker.fee = script(|_, _| Ok(WatcherAnswer::Refused("not the taker's fee".into()))),
            |_| (),
        )
        .with_store();
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(_))));
        assert!(node.store().rows.lock().unwrap().is_empty());
    }

    /// A job dropped over the limits after its fee check has no row.
    #[test]
    fn a_job_dropped_over_the_limits_has_no_row() {
        let node = node().with_store();
        let _counts: Vec<_> = (0..MAX_JOBS_PER_KEY)
            .map(|_| node.jobs.take_job_count(&PUBLISHER, 0).unwrap())
            .collect();
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(text)) if text.contains("dropped")));
        assert!(node.row().is_none());
    }

    /// A restart after the fee check resumes at the payment check, without a second fee check, and ends as the job does
    /// without the restart.
    #[test]
    fn after_the_fee_check_a_restart_resumes_at_the_payment_check() {
        let without = refund_scenario().run();
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Fee));
        assert!(
            node.taker.payment_calls.lock().unwrap().is_empty(),
            "the crash came before the payment check"
        );
        let restarted = node.restarted();
        assert_eq!(restarted.resume_one(), without);
        assert_eq!(
            node.taker.fee_calls.load(Ordering::SeqCst),
            1,
            "the fee check is not run again"
        );
        assert!(
            !node.taker.payment_calls.lock().unwrap().is_empty(),
            "the payment check ran after the restart"
        );
        assert!(matches!(
            node.row().unwrap().ended,
            Some((_, StoredOutcome::RefundedByWatcher))
        ));
    }

    /// A restart after the payment check resumes in the spend wait: the taker payment is fetched by its identifier and
    /// the payment check is not run again.
    #[test]
    fn after_the_payment_check_a_restart_resumes_in_the_spend_wait() {
        let without = refund_scenario().run();
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        let checks = node.taker.payment_calls.lock().unwrap().len();
        let restarted = node.restarted();
        assert_eq!(restarted.resume_one(), without);
        assert_eq!(
            node.taker.payment_calls.lock().unwrap().len(),
            checks,
            "no second payment check"
        );
        assert_eq!(
            node.taker.taker_fetch_calls.lock().unwrap().len(),
            1,
            "the payment fetched once"
        );
        assert!(node
            .taker
            .searched_payments
            .lock()
            .unwrap()
            .iter()
            .all(|tx| tx == PAYMENT));
    }

    /// A failed fetch of the taker payment after a restart is tried again at the search interval.
    #[test]
    fn a_failed_fetch_of_the_taker_payment_after_a_restart_is_tried_again() {
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        *node.taker.taker_fetch.lock().unwrap() = Box::new(|_, calls| match calls < 3 {
            true => Err("the server timed out".to_owned()),
            false => Ok(WatcherAnswer::Passed(PAYMENT.to_vec())),
        });
        let restarted = node.restarted();
        assert_eq!(restarted.resume_one(), Some(WatcherResult::RefundedByWatcher));
        let at = node.taker.taker_fetch_calls.lock().unwrap().clone();
        assert_eq!(at.len(), 4);
        assert!(at.windows(2).all(|pair| pair[1] - pair[0] >= 300), "{at:?}");
    }

    /// A restart after the claim of the taker payment was found resumes in the spend wait, finds the claim again and
    /// ends as the job does without the restart.
    #[test]
    fn after_the_claim_was_found_a_restart_finds_it_again() {
        let without = takers_claim_scenario().run();
        assert_eq!(without, Some(WatcherResult::ClaimedByTaker));
        let node = takers_claim_scenario();
        node.crash_when(|node| !node.maker.fetch_calls.lock().unwrap().is_empty());
        let searches = node.taker.searched_payments.lock().unwrap().len();
        let restarted = node.restarted();
        assert_eq!(restarted.resume_one(), without);
        assert!(
            node.taker.searched_payments.lock().unwrap().len() > searches,
            "the claim found again"
        );
        assert!(node.maker.sent().is_empty());
        assert!(matches!(
            node.row().unwrap().ended,
            Some((_, StoredOutcome::ClaimedByTaker))
        ));
    }

    /// A restart after the watcher's claim was sent ends with the watcher's claim, as without the restart; the claim's
    /// identifier is in the row.
    #[test]
    fn after_the_watchers_claim_was_sent_a_restart_ends_claimed_by_the_watcher() {
        let without = watchers_claim_scenario().run();
        assert_eq!(without, Some(WatcherResult::ClaimedByWatcher));
        let node = watchers_claim_scenario();
        node.crash_when(|node| !node.maker.sent().is_empty());
        assert!(
            node.row().unwrap().own_tx_id == Some(claim_with_secret()),
            "the claim's identifier is stored once the coin accepted it"
        );
        let restarted = node.restarted();
        assert_eq!(restarted.resume_one(), without);
        assert!(
            node.maker.sent().iter().all(|tx| *tx == claim_with_secret()),
            "the same claim"
        );
        assert!(matches!(
            node.row().unwrap().ended,
            Some((_, StoredOutcome::ClaimedByWatcher))
        ));
    }

    /// A restart after the watcher's refund was sent ends with the watcher's refund, as without the restart: the
    /// stored identifier tells the refund found on the chain as the watcher's own.
    #[test]
    fn after_the_watchers_refund_was_sent_a_restart_ends_refunded_by_the_watcher() {
        let without = slow_refund_scenario().run();
        assert_eq!(without, Some(WatcherResult::RefundedByWatcher));
        let node = slow_refund_scenario();
        node.crash_when(|node| !node.taker.sent().is_empty());
        let restarted = node.restarted();
        assert_eq!(restarted.resume_one(), without);
        assert_eq!(
            node.taker.sent().len(),
            1,
            "the refund found on the chain is not sent again"
        );
        assert!(matches!(
            node.row().unwrap().ended,
            Some((_, StoredOutcome::RefundedByWatcher))
        ));
    }

    /// B12: a restart after start + 4/5 of the lock duration, while the job searches for the spend, still refunds at
    /// start + 1.5 × the lock duration: the payment check that passed is not run again.
    #[test]
    fn a_restart_after_four_fifths_of_the_lock_duration_still_refunds_at_one_and_a_half() {
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        let checks = node.taker.payment_calls.lock().unwrap().len();
        node.clock.set(START + LOCK * 4 / 5 + 600);
        let restarted = node.restarted();
        assert_eq!(restarted.resume_one(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(node.taker.payment_calls.lock().unwrap().len(), checks);
        let refund_at = node.taker.sent.lock().unwrap()[0].0;
        assert!(refund_at >= START + LOCK * 3 / 2, "{refund_at}");
        assert!(refund_at < START + LOCK * 3 / 2 + 600, "{refund_at}");
    }

    /// B6 step 7 with B12: a duplicate after a restart is refused while the row is stored, not resumed yet, running or
    /// ended; 7 days after the end the row is deleted and the same payload is admitted again.
    #[test]
    fn a_duplicate_payload_after_a_restart_is_refused_until_the_row_is_deleted() {
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        let restarted = node.restarted();
        assert_eq!(
            restarted.admit(&payload(), &PUBLISHER).err(),
            Some(Refusal::Running),
            "stored"
        );
        assert!(
            restarted.state().entries.is_empty(),
            "the refused payload holds no entry"
        );

        let mut resumed = restarted.resume();
        assert_eq!(resumed.len(), 1);
        assert_eq!(
            restarted.admit(&payload(), &PUBLISHER).err(),
            Some(Refusal::Running),
            "running"
        );
        assert_eq!(block_on(resumed.remove(0)), Some(WatcherResult::RefundedByWatcher));
        let (ended_at, _) = node.row().unwrap().ended.unwrap();
        assert_eq!(
            restarted.admit(&payload(), &PUBLISHER).err(),
            Some(Refusal::Running),
            "ended"
        );

        node.clock.set(ended_at + STORED_JOB_KEEP_SECS - 1);
        restarted.sweep();
        assert!(node.row().is_some(), "kept for 7 days");
        assert_eq!(restarted.admit(&payload(), &PUBLISHER).err(), Some(Refusal::Running));
        node.clock.set(ended_at + STORED_JOB_KEEP_SECS);
        restarted.sweep();
        assert!(node.row().is_none(), "deleted 7 days after the end");
        assert!(restarted.admit(&payload(), &PUBLISHER).is_ok(), "admitted again");
    }

    /// The sweep deletes a row 7 days after its end and runs once every 24 hours on the environment's clock; it ends
    /// when the node stops.
    #[test]
    fn the_sweep_deletes_seven_days_after_the_end_and_runs_once_a_day() {
        let node = node().with_store();
        let store = node.store();
        block_on(async {
            let mut sweeps = Box::pin(sweep_stored_jobs_every_day(node.env.clone(), node.jobs.clone()));
            let started = node.clock.now();
            while node.clock.now() < started + 3 * STORED_JOB_SWEEP_SECS + 10 {
                assert!(futures::poll!(&mut sweeps).is_pending());
            }
            let cuts = store.deletions.lock().unwrap().clone();
            let expected: Vec<u64> = (1..=3)
                .map(|day| started + day * STORED_JOB_SWEEP_SECS - STORED_JOB_KEEP_SECS + 1)
                .collect();
            assert_eq!(
                cuts, expected,
                "one sweep a day, each deleting what ended 7 days before"
            );
            node.env.stopping.store(true, Ordering::SeqCst);
            assert!(futures::poll!(&mut sweeps).is_ready(), "the sweep ends with the node");
        });
    }

    /// A sweep never ends a row whose job holds its entry (a resumed or running job writes its own end), and a sweep
    /// whose read came before the job's own end keeps the job's outcome.
    #[test]
    fn a_sweep_that_runs_while_a_resumed_job_ends_keeps_the_jobs_own_outcome() {
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        let restarted = node.restarted();
        let resumed = restarted.resume();
        assert_eq!(resumed.len(), 1);
        // The job holds its entry; the sweep past the job's end leaves its row to it.
        node.clock.set(JOB_END + 1);
        restarted.sweep();
        assert!(node.row().unwrap().ended.is_none());
        drop(resumed);

        // The job ends between the sweep's read and its look at the entries.
        let store = node.store();
        let (at_end, ended_at) = (store.clone(), node.clock.now());
        *store.after_read.lock().unwrap() = Some(Box::new(move || {
            at_end
                .set_ended(&job_key(), ended_at, StoredOutcome::RefundedByWatcher)
                .unwrap();
        }));
        restarted.sweep();
        assert!(
            node.row().unwrap().ended == Some((ended_at, StoredOutcome::RefundedByWatcher)),
            "the job's own outcome is kept"
        );
    }

    /// The transaction-index condition is checked at every resume: a refused resume keeps the row, does not count as
    /// the run's resume, and the job starts at a later pass once the condition holds.
    #[test]
    fn a_resume_refused_by_the_transaction_index_condition_keeps_the_row_and_starts_later() {
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        *node.taker.tx_index.lock().unwrap() =
            Box::new(|_, _| WatcherTxIndex::NotKept(WatcherTxIndexGap::IndexNotSynced));
        let restarted = node.restarted();
        assert!(restarted.resume().is_empty());
        assert!(node.row().is_some_and(|row| row.ended.is_none()), "the row stays");
        assert!(restarted.state().resumed.is_empty() && restarted.state().entries.is_empty());
        assert_eq!(
            restarted.state().tx_index_refusals["TAKER"].1,
            1,
            "the refusal is logged"
        );

        *node.taker.tx_index.lock().unwrap() = Box::new(|_, _| WatcherTxIndex::Kept);
        assert_eq!(restarted.resume_one(), Some(WatcherResult::RefundedByWatcher));
    }

    /// B6 step 7: a failed read of the stored jobs refuses the payload (one DEBUG line each) and is logged at WARN at
    /// most once an hour.
    #[test]
    fn failed_store_reads_at_admission_refuse_and_warn_at_most_once_an_hour() {
        let node = node().with_store();
        node.store().fail_reads.store(true, Ordering::SeqCst);
        for _ in 0..3 {
            assert_eq!(node.admit(&payload(), &PUBLISHER).err(), Some(Refusal::StoreRead));
        }
        assert_eq!(node.state().store_read_warns.1, 1);
        assert!(node.state().entries.is_empty() && node.state().running_fee_checks == 0);
        node.clock.advance(STORE_READ_WARN_INTERVAL_SECS as f64 - 1.);
        assert_eq!(node.admit(&payload(), &PUBLISHER).err(), Some(Refusal::StoreRead));
        assert_eq!(node.state().store_read_warns.1, 1);
        node.clock.advance(1.);
        assert_eq!(node.admit(&payload(), &PUBLISHER).err(), Some(Refusal::StoreRead));
        assert_eq!(node.state().store_read_warns.1, 2);
        // The cheaper steps refuse first, without a read.
        let mut early = payload();
        early.taker_fee_hash = vec![3; 31];
        assert_eq!(node.admit(&early, &PUBLISHER).err(), Some(Refusal::FeeField));
    }

    /// A row whose job's end passed before the restart is ended with the error outcome at the start and starts no job.
    #[test]
    fn a_row_whose_end_passed_before_the_restart_is_ended_with_the_error_outcome() {
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        node.clock.set(JOB_END);
        let restarted = node.restarted();
        restarted.sweep();
        assert!(matches!(
            node.row().unwrap().ended,
            Some((_, StoredOutcome::StoppedOnError))
        ));
        assert!(restarted.resume().is_empty());
        assert!(restarted.state().entries.is_empty() && restarted.state().jobs_total == 0);

        // A resume pass ends such a row too.
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        node.clock.set(JOB_END + 1);
        let restarted = node.restarted();
        assert!(restarted.resume().is_empty());
        assert!(matches!(
            node.row().unwrap().ended,
            Some((_, StoredOutcome::StoppedOnError))
        ));
    }

    /// The resume waits for both coins: it starts when the second coin is there, once, also when a coin registers
    /// again while the job runs or after its end could not be stored.
    #[test]
    fn the_resume_waits_for_both_coins_and_starts_once() {
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        let restarted = node.restarted();
        restarted.env.coins.lock().unwrap().remove("MAKER");
        assert!(restarted.resume().is_empty(), "one coin enabled");
        assert!(restarted.state().resumed.is_empty());

        restarted.env.add(restarted.maker.clone());
        let mut resumed = restarted.resume();
        assert_eq!(resumed.len(), 1, "the second coin registered");
        assert!(
            restarted.resume().is_empty(),
            "a coin registers again while the job runs"
        );
        // The job's end cannot be stored (the writes fail from the finality look on), so its row stays not ended.
        fail_writes_from_the_taker_finality_look(&node);
        assert_eq!(block_on(resumed.remove(0)), Some(WatcherResult::RefundedByWatcher));
        assert!(node.row().unwrap().ended.is_none());
        assert!(restarted.resume().is_empty(), "once per node run");
        // At the next start the row resumes and finds its outcome on the chain again.
        node.store().fail_writes.store(false, Ordering::SeqCst);
        *node.taker.finality.lock().unwrap() = Box::new(|_, _| true);
        assert_eq!(node.restarted().resume_one(), Some(WatcherResult::RefundedByWatcher));
        assert!(matches!(
            node.row().unwrap().ended,
            Some((_, StoredOutcome::RefundedByWatcher))
        ));
    }

    /// From the taker coin's finality look on (after the watcher's refund was sent and its identifier stored), the
    /// writes of the store fail.
    fn fail_writes_from_the_taker_finality_look(node: &Node) {
        let store = node.store();
        *node.taker.finality.lock().unwrap() = Box::new(move |_, _| {
            store.fail_writes.store(true, Ordering::SeqCst);
            true
        });
    }

    /// A failed write logs one WARN for the job, which still reaches its outcome: when the first write fails the job
    /// has no row; when later ones fail it logs one WARN, and a row whose end was not stored resumes at the next start.
    #[test]
    fn a_failed_write_logs_one_warn_and_the_job_still_reaches_its_outcome() {
        let node = refund_scenario();
        node.store().fail_writes.store(true, Ordering::SeqCst);
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(node.state().store_write_warns, 1);
        assert!(node.row().is_none());

        // The writes after the insert fail: the check, the refund's identifier and the end.
        let node = refund_scenario();
        let store = node.store();
        *node.taker.payment.lock().unwrap() = Box::new(move |_, _| {
            store.fail_writes.store(true, Ordering::SeqCst);
            Ok(WatcherAnswer::Passed(PAYMENT.to_vec()))
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(node.state().store_write_warns, 1, "one WARN for the job");
        let row = node.row().unwrap();
        assert!(row.ended.is_none() && row.check == StoredCheck::Fee && row.own_tx_id.is_none());

        // Only the end fails: the row resumes at the next start and finds its outcome on the chain again.
        let node = refund_scenario();
        fail_writes_from_the_taker_finality_look(&node);
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(node.state().store_write_warns, 1);
        let row = node.row().unwrap();
        assert!(row.ended.is_none() && row.check == StoredCheck::Payment && row.own_tx_id.is_some());
        node.store().fail_writes.store(false, Ordering::SeqCst);
        *node.taker.finality.lock().unwrap() = Box::new(|_, _| true);
        assert_eq!(node.restarted().resume_one(), Some(WatcherResult::RefundedByWatcher));
        assert!(matches!(
            node.row().unwrap().ended,
            Some((_, StoredOutcome::RefundedByWatcher))
        ));
    }

    /// A job that ends because the node is stopping keeps its row not ended, so it resumes at the next start.
    #[test]
    fn a_node_stop_leaves_the_row_not_ended() {
        let node = refund_scenario();
        let env = node.env.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |_, _| {
            env.stopping.store(true, Ordering::SeqCst);
            spend(Spend::NotSpent)
        });
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(text)) if text.contains("stopping")));
        assert!(node.row().is_some_and(|row| row.ended.is_none()));
        refund_sent_once_found(&node);
        assert_eq!(node.restarted().resume_one(), Some(WatcherResult::RefundedByWatcher));
    }

    /// A job that stops with an error while the node is stopping (a coin client that shuts down answers with an error
    /// rather than through the stop flag) keeps its row not ended, so it resumes at the next start.
    #[test]
    fn a_job_stopping_with_an_error_while_the_node_stops_leaves_its_row_not_ended() {
        let node = refund_scenario();
        let env = node.env.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |_, _| {
            env.stopping.store(true, Ordering::SeqCst);
            spend(Spend::Refused("the client is shut down".to_owned()))
        });
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(text)) if text.contains("refused")));
        assert!(node.row().is_some_and(|row| row.ended.is_none()));
        refund_sent_once_found(&node);
        assert_eq!(node.restarted().resume_one(), Some(WatcherResult::RefundedByWatcher));
    }

    /// The stored row of a second job, of another swap, that passed its payment check.
    fn other_stored_job() -> StoredJob {
        let mut other = payload();
        other.uuid = Uuid::from_bytes([19; 16]);
        other.taker_fee_hash = vec![13; 32];
        other.taker_payment_hash = vec![14; 32];
        StoredJob {
            key: other.job_key(&PUBLISHER),
            swap_id: other.uuid,
            taker_coin: other.taker_coin.clone(),
            maker_coin: other.maker_coin.clone(),
            payload: mm2_p2p::encode_message(&other).unwrap(),
            check: StoredCheck::Payment,
            job_end: JOB_END,
            ended: None,
            own_tx_id: None,
            delay_share: None,
        }
    }

    /// One row that cannot be read does not stop the resume of the others: it is ended by its key with the error
    /// outcome and one WARN, a row whose key does not read is skipped, and the good rows resume. When its end cannot be
    /// stored either, it is skipped and stays, and the good rows still resume.
    #[test]
    fn one_unreadable_row_among_good_rows_is_ended_and_the_good_rows_resume() {
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        let store = node.store();
        store.insert(&other_stored_job()).unwrap();
        let mut bad = other_stored_job();
        bad.key = (vec![21; 32], PUBLISHER.to_vec(), vec![22; 32]);
        store.insert(&bad).unwrap();
        store.unreadable.lock().unwrap().insert(bad.key.clone());
        store.keyless_unreadable.store(true, Ordering::SeqCst);

        let restarted = node.restarted();
        let resumed = restarted.resume();
        assert_eq!(resumed.len(), 2, "both good rows resume");
        assert!(matches!(
            store.row(&bad.key).unwrap().ended,
            Some((_, StoredOutcome::StoppedOnError))
        ));
        assert_eq!(restarted.state().store_read_warns.1, 1, "one WARN");
        for job in resumed {
            assert_eq!(block_on(job), Some(WatcherResult::RefundedByWatcher));
        }
        assert!(matches!(
            node.row().unwrap().ended,
            Some((_, StoredOutcome::RefundedByWatcher))
        ));

        // The end of the unreadable row cannot be stored: it is skipped and stays; the good row still resumes.
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        let store = node.store();
        store.insert(&bad).unwrap();
        store.unreadable.lock().unwrap().insert(bad.key.clone());
        store.fail_writes.store(true, Ordering::SeqCst);
        let restarted = node.restarted();
        assert_eq!(restarted.resume().len(), 1, "the good row resumes");
        assert!(store.row(&bad.key).unwrap().ended.is_none(), "skipped");
        assert_eq!(restarted.state().store_read_warns.1, 1, "one WARN");

        // The sweep ends such a row too.
        store.fail_writes.store(false, Ordering::SeqCst);
        restarted.sweep();
        assert!(matches!(
            store.row(&bad.key).unwrap().ended,
            Some((_, StoredOutcome::StoppedOnError))
        ));
    }

    /// The watcher broadcasts the refund template unchanged, so a resumed job tells a found refund with the template's
    /// identifier as its own, also when the write of its identifier failed before the restart. A refund with another
    /// identifier stays the taker's.
    #[test]
    fn a_resumed_job_tells_its_refund_by_the_templates_identifier_when_the_written_id_is_missing() {
        let node = slow_refund_scenario();
        let store = node.store();
        *node.taker.send.lock().unwrap() = Box::new(move |_, _| {
            store.fail_writes.store(true, Ordering::SeqCst);
            Ok("refund-txid".to_owned())
        });
        node.crash_when(|node| !node.taker.sent().is_empty());
        let row = node.row().unwrap();
        assert!(
            row.own_tx_id.is_none() && row.ended.is_none(),
            "the identifier was not written"
        );
        node.store().fail_writes.store(false, Ordering::SeqCst);
        let restarted = node.restarted();
        assert_eq!(restarted.resume_one(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(node.taker.sent().len(), 1, "the refund is not sent again");
        assert!(matches!(
            node.row().unwrap().ended,
            Some((_, StoredOutcome::RefundedByWatcher))
        ));

        // The taker's own refund, with another identifier, is the taker's.
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        *node.taker.taker_search.lock().unwrap() = Box::new(|_, _| refunded(TAKERS_REFUND));
        assert_eq!(node.restarted().resume_one(), Some(WatcherResult::RefundedByTaker));
    }

    /// A watcher node whose `MM2.db` is opened and migrated in its wallet directory under `dbdir`, as at its start.
    fn started_watcher(dbdir: &std::path::Path) -> MmArc {
        let ctx = mm2_core::mm_ctx::MmCtxBuilder::new()
            .with_conf(serde_json::json!({"dbdir": dbdir, "is_watcher": true}))
            .into_mm_arc();
        std::fs::create_dir_all(ctx.dbdir()).unwrap();
        ctx.init_sqlite_connection().unwrap();
        block_on(crate::mm2::database::init_and_migrate_db(&ctx)).unwrap();
        ctx
    }

    fn mm2_db_tables(ctx: &MmArc) -> Vec<String> {
        let conn = ctx.sqlite_connection();
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        let names = stmt.query_map([], |row| row.get(0)).unwrap();
        names.collect::<Result<Vec<String>, _>>().unwrap()
    }

    fn mm2_db_ledger(ctx: &MmArc) -> Vec<i64> {
        let conn = ctx.sqlite_connection();
        let mut stmt = conn
            .prepare("SELECT current_migration FROM migration ORDER BY current_migration")
            .unwrap();
        let rows = stmt.query_map([], |row| row.get(0)).unwrap();
        rows.collect::<Result<Vec<i64>, _>>().unwrap()
    }

    /// CRD ch.44 R44.9.5 with ch.09 §9.10B B12: the node keeps its watcher jobs in a file of their own in the wallet's
    /// database directory; `MM2.db` gets no table and its ledger stays at 15; a second start reuses the file and its
    /// rows.
    #[test]
    fn the_watcher_jobs_are_kept_in_their_own_file_next_to_mm2_db() {
        let dbdir = TestWalletDir::new("own-file");
        let ctx = started_watcher(dbdir.path());
        let tables = mm2_db_tables(&ctx);
        let env = NodeEnv { ctx: ctx.clone() };
        let store = env.store().expect("the store opens");
        let file = ctx.dbdir().join(crate::mm2::database::watcher_jobs::WATCHER_JOBS_FILE);
        assert!(file.is_file(), "the file is in the wallet's database directory");
        assert_eq!(mm2_db_tables(&ctx), tables, "MM2.db gets no table");
        assert!(!tables.iter().any(|table| table.contains("watcher")));
        assert_eq!(
            mm2_db_ledger(&ctx),
            (1..=15).collect::<Vec<i64>>(),
            "the ledger stays at 15"
        );
        let job = other_stored_job();
        store.insert(&job).unwrap();
        assert!(Arc::ptr_eq(&store, &env.store().unwrap()), "opened once");
        drop((store, env, ctx));

        // The next start.
        let ctx = started_watcher(dbdir.path());
        let rows = NodeEnv { ctx: ctx.clone() }.store().unwrap().not_ended().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].as_ref().ok() == Some(&job), "the row is kept");
        assert_eq!(mm2_db_ledger(&ctx), (1..=15).collect::<Vec<i64>>());
    }

    /// A file of the stored watcher jobs that cannot be opened (a directory in its place) never stops the node's start:
    /// the watcher's start goes on, and the node has no store, so its jobs stay in memory.
    #[test]
    fn an_unopenable_watcher_jobs_file_leaves_the_node_starting_without_a_store() {
        let dbdir = TestWalletDir::new("unopenable");
        let ctx = mm2_core::mm_ctx::MmCtxBuilder::new()
            .with_conf(serde_json::json!({"dbdir": dbdir.path(), "is_watcher": true}))
            .into_mm_arc();
        std::fs::create_dir_all(ctx.dbdir().join(crate::mm2::database::watcher_jobs::WATCHER_JOBS_FILE)).unwrap();
        ctx.init_sqlite_connection().unwrap();
        block_on(crate::mm2::database::init_and_migrate_db(&ctx)).unwrap();
        block_on(register_watcher_subscription(&ctx)).unwrap();
        assert!(NodeEnv { ctx: ctx.clone() }.store().is_none());
        assert!(NodeEnv { ctx: ctx.clone() }.store().is_none(), "not opened again");
    }

    /// The row holds no secret: after a claim with the secret read from the chain, it holds the payload exactly as
    /// received and the claim's identifier, and no column holds the secret.
    #[test]
    fn the_stored_row_holds_no_secret() {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|now, _| match now >= TAKER_LOCK {
                    true => claimed(MAKERS_CLAIM),
                    false => spend(Spend::NotSpent),
                })
            },
            |maker| {
                maker.digest_ids = true;
                let claim = claim_with_secret();
                maker.maker_search = script(move |_, _| claimed(&claim));
            },
        )
        .with_store();
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let row = node.row().unwrap();
        assert!(
            row.payload == mm2_p2p::encode_message(&payload()).unwrap(),
            "the payload exactly as received"
        );
        assert!(
            row.own_tx_id == node.maker.tx_id(&claim_with_secret()),
            "the claim's identifier"
        );
        let (fee_id, publisher, payment_id) = &row.key;
        let own_tx_id = row.own_tx_id.clone().unwrap_or_default();
        for column in [
            &row.payload[..],
            &fee_id[..],
            &publisher[..],
            &payment_id[..],
            &own_tx_id[..],
            row.taker_coin.as_bytes(),
            row.maker_coin.as_bytes(),
            &row.swap_id.as_bytes()[..],
        ] {
            assert!(!holds(column, &SECRET), "a column holds the secret");
        }
    }

    /// A resumed job counts toward the limits of plan D6 but is never refused by them.
    #[test]
    fn a_resumed_job_counts_toward_the_limits_but_is_not_refused_by_them() {
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        let restarted = node.restarted();
        let _counts: Vec<_> = (0..MAX_JOBS_PER_KEY)
            .map(|_| restarted.jobs.take_job_count(&PUBLISHER, 0).unwrap())
            .collect();
        let resumed = restarted.resume();
        assert_eq!(resumed.len(), 1, "not refused at the limit");
        assert_eq!(restarted.state().jobs_per_key[&PUBLISHER[..]], MAX_JOBS_PER_KEY + 1);
        assert_eq!(restarted.state().jobs_total, MAX_JOBS_PER_KEY + 1);
        assert_eq!(
            restarted.jobs.take_job_count(&PUBLISHER, 0).err(),
            Some(Limit::JobsPerKey),
            "it counts"
        );
        drop(resumed);
        assert_eq!(restarted.state().jobs_total, MAX_JOBS_PER_KEY);
    }

    /// A node without a store (the browser build) keeps jobs in memory only: a repeat after a job ended starts a new
    /// job, and a resume pass starts nothing.
    #[test]
    fn without_a_store_jobs_are_kept_in_memory_only() {
        let node = node();
        refund_sent_once_found(&node);
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert!(node.resume().is_empty());
        assert!(node.admit(&payload(), &PUBLISHER).is_ok());
    }

    // ── The maker's claim is sent again (CRD ch.09 §9.10B, status note of 2026-12-26) ──

    /// When the taker coin was asked to broadcast the maker's claim of the taker payment.
    fn makers_claim_sends(node: &Node) -> Vec<u64> {
        let sent = node.taker.sent.lock().unwrap();
        sent.iter()
            .filter(|(_, tx)| tx == MAKERS_CLAIM)
            .map(|(at, _)| *at)
            .collect()
    }

    /// When the finality of the maker's claim of the taker payment was looked at.
    fn makers_claim_looks(node: &Node) -> Vec<u64> {
        let looks = node.taker.final_looks.lock().unwrap();
        looks
            .iter()
            .filter(|(_, tx)| tx == MAKERS_CLAIM)
            .map(|(at, _)| *at)
            .collect()
    }

    /// The sends of the maker's claim at each search interval when the wait for the taker's claim starts at
    /// `found_at`, the taker's claim is found in the first round at or after `taker_claims_from` and is final at once,
    /// and the maker's claim is final from `claim_final_from`: from the second round of each wait on, until the claim
    /// answers final.
    fn expected_makers_claim_sends(found_at: u64, taker_claims_from: u64, claim_final_from: u64) -> Vec<u64> {
        let rounds_after = |start: u64| (1..).map(move |round| start + 300 * round);
        let in_wait: Vec<u64> = rounds_after(found_at)
            .take_while(|at| *at < taker_claims_from)
            .collect();
        let confirm_start = found_at + 300 * (in_wait.len() as u64 + 1);
        let in_confirm = rounds_after(confirm_start).take_while(|at| *at < claim_final_from);
        in_wait.iter().copied().chain(in_confirm).collect()
    }

    /// The maker claims the taker payment at once (the first search finds it) and the taker claims the maker payment at
    /// start + lock / 2, final at once; the maker's claim is final from `claim_final_from`.
    fn makers_claim_scenario(claim_final_from: u64) -> Node {
        node_with(
            |taker| {
                taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM));
                taker.finality = script(move |now, _| now >= claim_final_from);
            },
            |maker| {
                maker.maker_search = script(|now, _| match now >= START + LOCK / 2 {
                    true => claimed(TAKERS_CLAIM),
                    false => spend(Spend::NotSpent),
                })
            },
        )
    }

    /// An unconfirmed maker's claim is sent again at each search interval from the second round on, in the wait for
    /// the taker's claim and in the wait for the claim of the maker payment to become final, until it is final.
    #[test]
    fn an_unconfirmed_makers_claim_is_sent_again_at_each_search_interval_in_both_waits() {
        let claim_final_from = START + LOCK / 2 + 1_000;
        let node = makers_claim_scenario(claim_final_from);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByTaker));
        let found_at = node.taker.search_at.lock().unwrap()[0];
        assert_eq!(
            found_at,
            START + 70,
            "found in the first search, after the payment check"
        );
        let expected = expected_makers_claim_sends(found_at, START + LOCK / 2, claim_final_from);
        // 12 rounds after the first in the wait for the taker's claim, 3 in the wait for its finality.
        assert_eq!(expected.len(), 15);
        assert_eq!(expected[11], found_at + 12 * 300);
        assert_eq!(
            expected[12],
            found_at + 13 * 300 + 300,
            "one interval after the second wait starts"
        );
        assert_eq!(makers_claim_sends(&node), expected);
        assert!(
            node.taker.sent().iter().all(|tx| tx == MAKERS_CLAIM),
            "the taker coin sends only the maker's claim"
        );
        assert!(node.maker.sent().is_empty() && node.env.published().is_empty());
    }

    /// Once the maker's claim answered final it is not sent again and its finality is not looked at again, while the
    /// job still waits for the watcher's own claim to become final. The claim, found not final after the taker lock
    /// time, is followed until it answers final (status note of 2026-12-27).
    #[test]
    fn a_final_makers_claim_is_not_sent_again_and_not_looked_at_again() {
        let claim_final_from = TAKER_LOCK + 1_000;
        let node = node_with(
            |taker| {
                taker.taker_search = script(|now, _| match now >= TAKER_LOCK {
                    true => claimed(MAKERS_CLAIM),
                    false => spend(Spend::NotSpent),
                });
                taker.finality = script(move |now, _| now >= claim_final_from);
            },
            |maker| maker.finality = script(|now, _| now >= TAKER_LOCK + 2 * 3600),
        );
        let maker = node.maker.clone();
        *node.maker.maker_search.lock().unwrap() = Box::new(move |_, _| match maker.sent.lock().unwrap().is_empty() {
            true => spend(Spend::NotSpent),
            false => claimed(&claim_with_secret()),
        });
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        // The follow wait starts where the claim is found, the first search at or after the taker lock time.
        let sends: Vec<u64> = (1..)
            .map(|round| CLAIM_AT + 300 * round)
            .take_while(|at| *at < claim_final_from)
            .collect();
        assert_eq!(sends.len(), 3);
        assert_eq!(makers_claim_sends(&node), sends);
        // The look of the spend wait and the follow wait's first round at the same moment, then one look per round
        // until the look that answered final; none after it.
        let answered_final = CLAIM_AT + 300 * 4;
        let looks = [&[CLAIM_AT, CLAIM_AT][..], &sends[..], &[answered_final]].concat();
        assert_eq!(makers_claim_looks(&node), looks);
        assert_eq!(node.maker.sent.lock().unwrap()[0].0, answered_final);
        assert!(
            node.clock.now() >= TAKER_LOCK + 2 * 3600,
            "the job went on for many rounds after the claim answered final"
        );
    }

    /// A maker's claim that turns final during the wait for the taker's claim is neither looked at nor sent in the
    /// wait for the claim of the maker payment to become final.
    #[test]
    fn a_makers_claim_final_during_the_wait_for_the_takers_claim_is_not_looked_at_or_sent_later() {
        let claim_final_from = START + 1_000;
        let node = makers_claim_scenario(claim_final_from);
        *node.maker.finality.lock().unwrap() = Box::new(|now, _| now >= START + LOCK / 2 + 1_500);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByTaker));
        let found_at = node.taker.search_at.lock().unwrap()[0];
        let sends = vec![found_at + 300, found_at + 600, found_at + 900];
        assert_eq!(makers_claim_sends(&node), sends);
        assert_eq!(makers_claim_looks(&node), [&sends[..], &[found_at + 1_200]].concat());
        assert!(
            node.clock.now() >= START + LOCK / 2 + 1_500,
            "the second wait ran several rounds"
        );
    }

    /// A refusal of the resend changes nothing: the job goes on with the same sends, ends at the same moment and with the
    /// same outcome and stored row as when the backend takes it.
    #[test]
    fn a_refused_resend_of_the_makers_claim_changes_nothing() {
        let claim_final_from = START + LOCK / 2 + 1_000;
        let taken = makers_claim_scenario(claim_final_from).with_store();
        let refused = makers_claim_scenario(claim_final_from).with_store();
        *refused.taker.send.lock().unwrap() = Box::new(|_, _| Err("transaction already in block chain".into()));
        let outcome = taken.run();
        assert_eq!(outcome, Some(WatcherResult::ClaimedByTaker));
        assert_eq!(refused.run(), outcome);
        assert_eq!(refused.clock.now(), taken.clock.now(), "no delay");
        assert!(!makers_claim_sends(&refused).is_empty());
        assert_eq!(makers_claim_sends(&refused), makers_claim_sends(&taken));
        let (row_taken, row_refused) = (taken.row().unwrap(), refused.row().unwrap());
        assert!(row_taken.own_tx_id.is_none() && row_refused.own_tx_id.is_none());
        assert_eq!(
            row_refused.ended.map(|(_, outcome)| outcome),
            Some(StoredOutcome::ClaimedByTaker)
        );
        assert!(refused.env.published().is_empty());
    }

    /// The resend is never the watcher's own transaction and is never published: a taker's own claim still ends as
    /// "claimed by the taker" with no own transaction stored, and the watcher's own claim keeps its identifier.
    #[test]
    fn the_resend_of_the_makers_claim_is_never_the_watchers_own_and_never_published() {
        let node = makers_claim_scenario(START + LOCK / 2 + 1_000).with_store();
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByTaker));
        assert!(!makers_claim_sends(&node).is_empty());
        let row = node.row().unwrap();
        assert!(row.own_tx_id.is_none(), "no own transaction is stored");
        assert_eq!(
            row.ended.map(|(_, outcome)| outcome),
            Some(StoredOutcome::ClaimedByTaker)
        );
        assert!(node.env.published().is_empty(), "nothing is published");

        let node = node_with(
            |taker| {
                taker.taker_search = script(|now, _| match now >= TAKER_LOCK {
                    true => claimed(MAKERS_CLAIM),
                    false => spend(Spend::NotSpent),
                });
                taker.finality = script(|now, _| now >= TAKER_LOCK + 1_000);
            },
            |maker| maker.finality = script(|now, _| now >= TAKER_LOCK + 3_600),
        )
        .with_store();
        let maker = node.maker.clone();
        *node.maker.maker_search.lock().unwrap() = Box::new(move |_, _| match maker.sent.lock().unwrap().is_empty() {
            true => spend(Spend::NotSpent),
            false => claimed(&claim_with_secret()),
        });
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert!(!makers_claim_sends(&node).is_empty());
        assert!(
            node.row().unwrap().own_tx_id == Some(claim_with_secret()),
            "the stored own transaction is the watcher's claim"
        );
        assert!(
            node.env.published() == [("MAKER".to_owned(), claim_with_secret())],
            "only the watcher's claim is published"
        );
    }

    /// A job that found the maker's claim never sends its refund template, also when the refund start passes during
    /// the wait for the taker's claim; the maker's claim is sent meanwhile.
    #[test]
    fn a_job_that_found_the_makers_claim_never_sends_its_refund_past_the_refund_start() {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM));
                taker.finality = script(|now, _| now >= START + 2 * LOCK + 600);
            },
            |_| (),
        );
        let maker = node.maker.clone();
        *node.maker.maker_search.lock().unwrap() = Box::new(move |_, _| match maker.sent.lock().unwrap().is_empty() {
            true => spend(Spend::NotSpent),
            false => claimed(&claim_with_secret()),
        });
        // The wait for the taker's claim ends at start + 2 × lock, after the refund start at start + 1.5 × lock.
        *node.env.conf.lock().unwrap() = serde_json::json!({"watcher_conf": {"wait_maker_payment_spend_factor": 2.0}});
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let sends = makers_claim_sends(&node);
        assert!(sends
            .iter()
            .any(|at| *at >= START + LOCK * 3 / 2 && *at < START + 2 * LOCK));
        assert!(
            sends.iter().any(|at| *at > START + 2 * LOCK),
            "also after the watcher's claim"
        );
        assert!(
            node.taker.sent().iter().all(|tx| tx == MAKERS_CLAIM),
            "the refund template is never sent"
        );
        assert!(
            node.env.published() == [("MAKER".to_owned(), claim_with_secret())],
            "only the watcher's claim is published"
        );
    }

    /// B12: a resumed job whose spend search finds the maker's claim sends it again in the same way, from one search
    /// interval after its wait for the taker's claim starts.
    #[test]
    fn a_resumed_job_that_finds_the_makers_claim_sends_it_again_in_the_same_way() {
        let claim_final_from = START + LOCK / 2 + 1_000;
        let node = makers_claim_scenario(claim_final_from).with_store();
        node.crash_when(|node| !node.maker.fetch_calls.lock().unwrap().is_empty());
        assert!(node.taker.sent().is_empty(), "nothing sent before the restart");
        let resumed_at = node.clock.now();
        let searches = node.taker.search_at.lock().unwrap().len();
        let restarted = node.restarted();
        assert_eq!(restarted.resume_one(), Some(WatcherResult::ClaimedByTaker));
        assert_eq!(
            node.taker.search_at.lock().unwrap()[searches],
            resumed_at,
            "the claim is found again at the resume"
        );
        let expected = expected_makers_claim_sends(resumed_at, START + LOCK / 2, claim_final_from);
        assert!(expected.len() > 3);
        assert_eq!(makers_claim_sends(&node), expected);
        let row = node.row().unwrap();
        assert!(row.own_tx_id.is_none(), "no own transaction is stored");
        assert_eq!(
            row.ended.map(|(_, outcome)| outcome),
            Some(StoredOutcome::ClaimedByTaker)
        );
        assert!(restarted.env.published().is_empty() && node.env.published().is_empty());
    }

    // ── After a refund, the watcher helps the maker's claim until a time bound (CRD ch.09 §9.10B, status note of
    // 2026-12-26; the help end replaced by the two deadlines in the status note on the two deadlines) ──

    /// When the watcher sends its refund with the default refund start: exactly at start + 1.5 × lock, the wait for a
    /// spend of the taker payment running a round at the refund start.
    const REFUND_AT: u64 = START + 11_700;

    /// The maker's claim of the taker payment before it was replaced, for example by a fee bump.
    const MAKERS_EARLIER_CLAIM: &[u8] = b"makers-claim-before-a-fee-bump";

    /// The moment of round `k` of the wait that follows the watcher's refund sent at [`REFUND_AT`] (round 0 follows
    /// the send at once): 300 seconds apart up to round 11 (start + 15,000), round 12 at the refund deadline, rounds
    /// 13 and 14 60 seconds apart, round 15 at the claim deadline.
    fn round(k: u64) -> u64 { follow_rounds(REFUND_AT).nth(k as usize).unwrap() }

    /// The seconds since the watcher's first send on the taker coin (its refund), if it sent one.
    fn since_refund(taker: &TestCoin, now: u64) -> Option<u64> {
        taker.sent.lock().unwrap().first().map(|(at, _)| now - at)
    }

    /// The round of the wait that follows the watcher's first send on the taker coin (its refund) that runs at `now`,
    /// counted from 0 at the send, if the watcher sent one.
    fn round_after_refund(taker: &TestCoin, now: u64) -> Option<u64> {
        let first_send = taker.sent.lock().unwrap().first().map(|(at, _)| *at)?;
        Some(follow_rounds(first_send).take_while(|at| *at <= now).count() as u64 - 1)
    }

    /// Scripts the search of the taker payment: not spent until the watcher's refund is sent, then `after(k)` in round
    /// `k` after the send.
    fn follow_after_refund(node: &Node, after: impl Fn(u64) -> Result<SpendSearch, String> + Send + 'static) {
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| match round_after_refund(&taker, now) {
            None => spend(Spend::NotSpent),
            Some(k) => after(k),
        });
    }

    /// The maker's claim of the taker payment is final from round `k` after the watcher's refund.
    fn claim_final_from_round(node: &Node, k: u64) {
        let taker = node.taker.clone();
        *node.taker.finality.lock().unwrap() =
            Box::new(move |now, _| round_after_refund(&taker, now).is_some_and(|round| round >= k));
    }

    /// A node whose watcher claims the maker payment once the maker's claim of the taker payment is final; `refused`
    /// makes the taker coin's backend refuse every send, the refund included.
    fn help_node(refused: bool) -> Node {
        let node = node_with(
            |taker| {
                if refused {
                    taker.send = script(|_, _| Err("refused".into()));
                }
            },
            |_| (),
        );
        // The maker payment reads not spent until the watcher claims it, so that a look at it before a refund finds it
        // not claimed (decision of 2026-12-28).
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        node
    }

    /// Every send on the taker coin, with its moment. (t6) No round sends both the maker's claim and the refund: the
    /// sends are at distinct moments, one per round.
    fn taker_sends(node: &Node) -> Vec<(u64, Vec<u8>)> {
        let sent = node.taker.sent.lock().unwrap().clone();
        for pair in sent.windows(2) {
            assert!(pair[0].0 < pair[1].0, "one send per round on the taker coin");
        }
        sent
    }

    fn sends_of(tx: &[u8], rounds: impl IntoIterator<Item = u64>) -> Vec<(u64, Vec<u8>)> {
        rounds.into_iter().map(|at| (at, tx.to_vec())).collect()
    }

    /// The rounds after the watcher's refund sit where the scenarios need them: the refund exactly at the refund start,
    /// the rounds at the search interval up to the refund deadline, a round at each deadline, and from the refund
    /// deadline on a round every 60 seconds (a third of the 180-second margins). A refused refund is sent again in
    /// every round in which the taker payment reads not spent.
    #[test]
    fn the_rounds_after_the_watchers_refund_sit_at_the_deadlines() {
        assert_eq!(start_plus_factor(START, REFUND_START_FACTOR, LOCK), REFUND_AT);
        assert_eq!(round(11), START + 15_000);
        assert_eq!(round(12), REFUND_DEADLINE);
        assert_eq!([round(13), round(14)], [REFUND_DEADLINE + 60, REFUND_DEADLINE + 120]);
        assert_eq!(round(15), CLAIM_DEADLINE);
        assert_eq!(round(16), CLAIM_DEADLINE + 60);
        let node = help_node(true);
        follow_after_refund(&node, |k| match k {
            0..=16 => spend(Spend::NotSpent),
            _ => refunded(REFUND_TEMPLATE),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(taker_sends(&node), sends_of(REFUND_TEMPLATE, (0..=16).map(round)));
        assert_eq!(node.clock.now(), round(17));
    }

    /// (t1) A maker's claim seen not final before the refund deadline: the refused refund is not sent again; the claim
    /// is sent at each search interval from its second round on; once it is final, the maker payment is claimed for
    /// the taker.
    #[test]
    fn before_the_refund_deadline_a_seen_makers_claim_is_sent_instead_of_the_refund() {
        let node = help_node(true);
        follow_after_refund(&node, |k| match k {
            0 => spend(Spend::NotSpent),
            _ => claimed(MAKERS_CLAIM),
        });
        claim_final_from_round(&node, 5);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let expected = [
            sends_of(REFUND_TEMPLATE, [REFUND_AT]),
            sends_of(MAKERS_CLAIM, [round(2), round(3), round(4)]),
        ]
        .concat();
        assert_eq!(taker_sends(&node), expected);
        assert_eq!(*node.maker.sent.lock().unwrap(), [(round(5), claim_with_secret())]);
        assert_eq!(
            node.env.published(),
            [
                ("TAKER".to_owned(), REFUND_TEMPLATE.to_vec()),
                ("MAKER".to_owned(), claim_with_secret())
            ],
            "the maker's claim is not published"
        );
    }

    /// (t2) A maker's claim seen not final across the refund deadline: it is sent before the refund deadline; from the
    /// round exactly at the refund deadline the refused refund is sent again and the claim no more. With an accepted
    /// refund, the rounds from the refund deadline send no refund, so they still send the claim.
    #[test]
    fn a_makers_claim_not_final_across_the_refund_deadline_gives_way_to_a_refused_refund_from_it() {
        for refused in [true, false] {
            let node = help_node(refused);
            follow_after_refund(&node, |k| match k {
                0 => spend(Spend::NotSpent),
                _ => claimed(MAKERS_CLAIM),
            });
            claim_final_from_round(&node, 14);
            assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
            let from_the_refund_deadline = match refused {
                true => sends_of(REFUND_TEMPLATE, [round(12), round(13)]),
                false => sends_of(MAKERS_CLAIM, [round(12), round(13)]),
            };
            let expected = [
                sends_of(REFUND_TEMPLATE, [REFUND_AT]),
                sends_of(MAKERS_CLAIM, (2..=11).map(round)),
                from_the_refund_deadline,
            ]
            .concat();
            assert_eq!(taker_sends(&node), expected, "refused: {refused}");
            assert_eq!(*node.maker.sent.lock().unwrap(), [(round(14), claim_with_secret())]);
        }
    }

    /// (t3) A maker's claim seen first only from the refund deadline on is not sent while the refused refund is: the
    /// refund is sent again in every round.
    #[test]
    fn a_makers_claim_seen_first_from_the_refund_deadline_is_not_sent_while_the_refused_refund_is() {
        let node = help_node(true);
        follow_after_refund(&node, |k| match k {
            0..=11 => spend(Spend::NotSpent),
            _ => claimed(MAKERS_CLAIM),
        });
        claim_final_from_round(&node, 14);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let expected = sends_of(REFUND_TEMPLATE, (0..=13).map(round));
        assert_eq!(taker_sends(&node), expected);
        assert_eq!(*node.maker.sent.lock().unwrap(), [(round(14), claim_with_secret())]);
    }

    /// (t4) A maker's claim that disappears before the refund deadline: the last claim seen is sent at each search
    /// interval until the refund deadline, the accepted refund is not; from the round exactly at the refund deadline
    /// the refund is sent again and the claim is not.
    #[test]
    fn a_makers_claim_that_disappears_is_sent_again_until_the_refund_deadline() {
        let node = help_node(false);
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        follow_after_refund(&node, |k| match k {
            1 => claimed(MAKERS_CLAIM),
            0 | 2..=14 => spend(Spend::NotSpent),
            _ => refunded(REFUND_TEMPLATE),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let expected = [
            sends_of(REFUND_TEMPLATE, [REFUND_AT]),
            sends_of(MAKERS_CLAIM, (2..=11).map(round)),
            sends_of(REFUND_TEMPLATE, (12..=14).map(round)),
        ]
        .concat();
        assert_eq!(taker_sends(&node), expected);
        assert_eq!(node.clock.now(), round(15));
        assert!(node.maker.sent().is_empty());
        assert_eq!(node.env.published(), [("TAKER".to_owned(), REFUND_TEMPLATE.to_vec())]);
    }

    /// (t4) A maker's claim seen, then not spent, then seen again before the refund deadline: the second sighting
    /// sends at once, because the claim was seen in an earlier round.
    #[test]
    fn a_makers_claim_seen_again_after_a_not_spent_round_is_sent_at_once() {
        let node = help_node(false);
        follow_after_refund(&node, |k| match k {
            0 | 2 => spend(Spend::NotSpent),
            _ => claimed(MAKERS_CLAIM),
        });
        claim_final_from_round(&node, 4);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let expected = [
            sends_of(REFUND_TEMPLATE, [REFUND_AT]),
            sends_of(MAKERS_CLAIM, [round(2), round(3)]),
        ]
        .concat();
        assert_eq!(taker_sends(&node), expected);
        assert_eq!(*node.maker.sent.lock().unwrap(), [(round(4), claim_with_secret())]);
    }

    /// (t5) A maker's claim that is not final at the claim deadline, while the watcher's accepted refund competes with
    /// it: the round exactly at the claim deadline claims the maker payment for the taker and does not send the
    /// maker's claim; the job then follows that claim until it is final, after the maker payment's lock time (start +
    /// 2 × lock).
    #[test]
    fn a_makers_claim_not_final_at_the_claim_deadline_leads_to_the_claim_of_the_maker_payment_there() {
        let final_from = START + 2 * LOCK + 600;
        let node = help_node(false);
        *node.taker.finality.lock().unwrap() = Box::new(move |now, _| now >= final_from);
        follow_after_refund(&node, |k| match k {
            0 => spend(Spend::NotSpent),
            _ => claimed(MAKERS_CLAIM),
        });
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let until_the_claim_deadline: Vec<(u64, Vec<u8>)> = taker_sends(&node)
            .into_iter()
            .filter(|(at, _)| *at <= CLAIM_DEADLINE)
            .collect();
        let expected = [
            sends_of(REFUND_TEMPLATE, [REFUND_AT]),
            sends_of(MAKERS_CLAIM, (2..=14).map(round)),
        ]
        .concat();
        assert_eq!(until_the_claim_deadline, expected);
        assert_eq!(*node.maker.sent.lock().unwrap(), [(
            CLAIM_DEADLINE,
            claim_with_secret()
        )]);
        assert_eq!(refunds_sent(&node), [REFUND_AT], "the refund is not sent again");
    }

    /// (t7) A refund of the taker was seen, then replaced by the maker's claim: before the refund deadline the claim is
    /// sent and, once it is gone, the last claim seen; the wait does not start the watcher's refund although the
    /// refund may start. The round exactly at the refund deadline starts it.
    #[test]
    fn after_a_seen_refund_the_makers_claim_is_helped_and_the_refund_waits_for_the_refund_deadline() {
        let node = help_node(false);
        node.taker.never_final.lock().unwrap().push(TAKERS_REFUND.to_vec());
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
            if now < START + 8_000 {
                spend(Spend::NotSpent)
            } else if now < START + 9_000 {
                refunded(TAKERS_REFUND)
            } else if now < START + 10_000 {
                claimed(MAKERS_CLAIM)
            } else if taker.sent().contains(&REFUND_TEMPLATE.to_vec()) {
                refunded(REFUND_TEMPLATE)
            } else {
                spend(Spend::NotSpent)
            }
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        // The claim is first seen at start + 9070, in the wait that follows the taker's refund seen at start + 8170.
        let claim_rounds = (0..)
            .map(|k| START + 9_370 + 300 * k)
            .take_while(|at| *at < REFUND_DEADLINE);
        let expected = [
            sends_of(MAKERS_CLAIM, claim_rounds),
            sends_of(REFUND_TEMPLATE, [REFUND_DEADLINE]),
        ]
        .concat();
        assert_eq!(expected.len(), 21);
        assert!(
            expected.iter().any(|(at, _)| *at >= START + LOCK * 3 / 2),
            "past the refund start"
        );
        assert_eq!(taker_sends(&node), expected);
        assert_eq!(node.env.published(), [("TAKER".to_owned(), REFUND_TEMPLATE.to_vec())]);
        assert!(node.maker.sent().is_empty());
    }

    /// (t8) A claim replaced by another claim between rounds: the bytes sent are those of the latest claim seen, also
    /// after it disappears.
    #[test]
    fn a_replaced_makers_claim_is_sent_as_the_latest_claim_seen() {
        let node = help_node(false);
        node.taker
            .never_final
            .lock()
            .unwrap()
            .push(MAKERS_EARLIER_CLAIM.to_vec());
        follow_after_refund(&node, |k| match k {
            0 | 4 | 5 => spend(Spend::NotSpent),
            1 | 2 => claimed(MAKERS_EARLIER_CLAIM),
            _ => claimed(MAKERS_CLAIM),
        });
        claim_final_from_round(&node, 6);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let expected = [
            sends_of(REFUND_TEMPLATE, [REFUND_AT]),
            sends_of(MAKERS_EARLIER_CLAIM, [round(2)]),
            sends_of(MAKERS_CLAIM, [round(3), round(4), round(5)]),
        ]
        .concat();
        assert_eq!(taker_sends(&node), expected);
        assert_eq!(*node.maker.sent.lock().unwrap(), [(round(6), claim_with_secret())]);
    }

    /// With a refund start factor that puts the refund start past the refund deadline, the refund starts at the
    /// refund deadline and the help after the watcher's refund never applies: the refused refund is sent again in the
    /// rounds that see the maker's claim, and the claim is never sent.
    #[test]
    fn with_a_refund_start_at_the_refund_deadline_the_help_never_applies() {
        let node = help_node(true);
        *node.env.conf.lock().unwrap() = serde_json::json!({"watcher_conf": {"refund_start_factor": 1.96}});
        follow_after_refund(&node, |k| match k {
            0 => spend(Spend::NotSpent),
            _ => claimed(MAKERS_CLAIM),
        });
        claim_final_from_round(&node, 2);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        // The refund, then the refund again in round 1, which sees the claim; round 2 sees it final.
        let expected = sends_of(REFUND_TEMPLATE, [REFUND_DEADLINE, REFUND_DEADLINE + 60]);
        assert_eq!(taker_sends(&node), expected);
        assert_eq!(*node.maker.sent.lock().unwrap(), [(
            REFUND_DEADLINE + 120,
            claim_with_secret()
        )]);
    }

    /// (t9) A resumed job comes back to the wait through the search of the taker payment: the refund it sees there,
    /// although its own from before the restart, leads to the wait without a refund of its own. The claim seen before
    /// the restart is not carried: the first send comes one search interval after the claim is seen again. From the
    /// refund deadline on, a not-spent output starts the refund (published, as a refund the wait starts is), which an
    /// own refund carried into the wait would not be.
    #[test]
    fn a_resumed_job_helps_the_makers_claim_from_one_interval_after_it_sees_it_again() {
        let node = help_node(false).with_store();
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        let taker = node.taker.clone();
        let refunds_sent = move |taker: &TestCoin| taker.sent().iter().filter(|tx| *tx == REFUND_TEMPLATE).count();
        *node.taker.finality.lock().unwrap() = Box::new(move |_, _| refunds_sent(&taker) >= 2);
        follow_after_refund(&node, |k| match k {
            0 => refunded(REFUND_TEMPLATE),
            _ => claimed(MAKERS_CLAIM),
        });
        node.crash_when(|node| makers_claim_sends(node).len() == 1);
        let resumed_at = node.clock.now();
        assert_eq!(resumed_at, round(3));
        assert_eq!(
            taker_sends(&node),
            [
                sends_of(REFUND_TEMPLATE, [REFUND_AT]),
                sends_of(MAKERS_CLAIM, [round(2)])
            ]
            .concat()
        );

        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
            if now == resumed_at {
                refunded(REFUND_TEMPLATE)
            } else if now <= resumed_at + 600 {
                claimed(MAKERS_CLAIM)
            } else if taker.sent().iter().filter(|tx| *tx == REFUND_TEMPLATE).count() >= 2 {
                refunded(REFUND_TEMPLATE)
            } else {
                spend(Spend::NotSpent)
            }
        });
        let restarted = node.restarted();
        assert_eq!(restarted.resume_one(), Some(WatcherResult::RefundedByWatcher));
        let searches = node.taker.search_at.lock().unwrap().clone();
        assert_eq!(
            searches.iter().filter(|at| **at == resumed_at).count(),
            2,
            "the search of the resume and the first round of the wait"
        );
        // Seen again at resume + 300; sent from resume + 600; the last claim seen until the refund deadline (resume +
        // 2640), the last regular round before it at resume + 2400.
        assert_eq!(REFUND_DEADLINE - resumed_at, 2_640);
        let expected = [
            sends_of(REFUND_TEMPLATE, [REFUND_AT]),
            sends_of(MAKERS_CLAIM, [round(2)]),
            sends_of(MAKERS_CLAIM, (2..=8).map(|k| resumed_at + 300 * k)),
            sends_of(REFUND_TEMPLATE, [REFUND_DEADLINE]),
        ]
        .concat();
        assert_eq!(taker_sends(&node), expected);
        assert_eq!(
            restarted.env.published(),
            [("TAKER".to_owned(), REFUND_TEMPLATE.to_vec())],
            "the refund the wait started at the refund deadline"
        );
        assert!(node.maker.sent().is_empty());
        assert_eq!(
            node.row().unwrap().ended.map(|(_, outcome)| outcome),
            Some(StoredOutcome::RefundedByWatcher)
        );
    }

    /// A refund that is not final, seen between the maker's claim and a not-spent round before the refund deadline:
    /// the round that sees the refund sends nothing, and the not-spent rounds after it send the last claim seen, not
    /// the refund.
    #[test]
    fn a_refund_seen_between_the_claim_and_a_not_spent_round_keeps_the_last_claim() {
        let node = help_node(false);
        follow_after_refund(&node, |k| match k {
            0 | 3 | 4 => spend(Spend::NotSpent),
            1 => claimed(MAKERS_CLAIM),
            _ => refunded(REFUND_TEMPLATE),
        });
        // Neither the claim of round 1 nor the refund of round 2 is final; the refund is final from round 5.
        let taker = node.taker.clone();
        *node.taker.finality.lock().unwrap() =
            Box::new(move |now, _| since_refund(&taker, now).is_some_and(|secs| secs >= 300 * 5));
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let expected = [
            sends_of(REFUND_TEMPLATE, [REFUND_AT]),
            sends_of(MAKERS_CLAIM, [round(3), round(4)]),
        ]
        .concat();
        assert_eq!(taker_sends(&node), expected);
        assert_eq!(node.clock.now(), round(5));
        assert!(node.maker.sent().is_empty());
        assert_eq!(node.env.published(), [("TAKER".to_owned(), REFUND_TEMPLATE.to_vec())]);
    }

    // ── A claim that is not final does not lead to the claim of the maker payment at once (CRD ch.09 §9.10B, status
    // note of 2026-12-27) ──

    /// The first search at or after the taker lock time: the searches of the taker payment run at start + 70 + 300·k.
    const CLAIM_AT: u64 = START + 7_870;

    /// When a job that has not acted starts its refund in the wait entered with the maker payment refunded, which sees
    /// that refund at start + 9070: at the first round at or after the refund start (start + 11,700); the rounds of
    /// that wait run at the search interval and are cut only at the deadlines.
    const MARKED_REFUND_AT: u64 = START + 11_770;

    /// The maker's refund of the maker payment.
    const MAKERS_REFUND: &[u8] = b"makers-refund-of-the-maker-payment";

    /// When the watcher sent its refund of the taker payment.
    fn refunds_sent(node: &Node) -> Vec<u64> {
        let sent = node.taker.sent.lock().unwrap();
        sent.iter()
            .filter(|(_, tx)| tx == REFUND_TEMPLATE)
            .map(|(at, _)| *at)
            .collect()
    }

    /// Scripts the search of the taker payment: not spent before the taker lock time, `seen(now)` from it on, and the
    /// watcher's refund (final unless a test says otherwise) once the watcher has sent it.
    fn seen_from_taker_lock(node: &Node, seen: impl Fn(u64) -> Result<SpendSearch, String> + Send + 'static) {
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
            if taker.sent().iter().any(|tx| tx == REFUND_TEMPLATE) {
                refunded(REFUND_TEMPLATE)
            } else if now < TAKER_LOCK {
                spend(Spend::NotSpent)
            } else {
                seen(now)
            }
        });
    }

    /// Scripts the search of the maker payment: `before(now)` until the watcher sends its claim of it, then that claim.
    fn maker_spend_until_watchers_claim(
        node: &Node,
        before: impl Fn(u64) -> Result<SpendSearch, String> + Send + 'static,
    ) {
        let maker = node.maker.clone();
        *node.maker.maker_search.lock().unwrap() =
            Box::new(move |now, _| match maker.sent.lock().unwrap().is_empty() {
                true => before(now),
                false => claimed(&claim_with_secret()),
            });
    }

    /// The wait for the taker's own claim of the maker payment ends at start + `factor` × lock.
    fn wait_end_factor(node: &Node, factor: f64) -> u64 {
        *node.env.conf.lock().unwrap() =
            serde_json::json!({"watcher_conf": {"wait_maker_payment_spend_factor": factor}});
        start_plus_factor(START, factor, LOCK)
    }

    fn late_refund_start(node: &Node) {
        *node.env.conf.lock().unwrap() = serde_json::json!({"watcher_conf": {"refund_start_factor": 3.0}});
    }

    /// The test moments sit where the scenarios need them: the wait after a claim entered at [`CLAIM_AT`] runs a
    /// round exactly at each deadline, the last regular round before the refund deadline at start + 15,070.
    #[test]
    fn the_moments_of_the_scenarios_after_a_claim() {
        assert_eq!((CLAIM_AT - START - 70) % 300, 0);
        const { assert!(CLAIM_AT >= TAKER_LOCK && CLAIM_AT - 300 < TAKER_LOCK) };
        let rounds: Vec<u64> = follow_rounds(CLAIM_AT).take_while(|at| *at <= CLAIM_DEADLINE).collect();
        assert_eq!(rounds[rounds.len() - 5..], [
            START + 15_070,
            REFUND_DEADLINE,
            REFUND_DEADLINE + 60,
            REFUND_DEADLINE + 120,
            CLAIM_DEADLINE
        ]);
        let refund_start = start_plus_factor(START, REFUND_START_FACTOR, LOCK);
        assert!(MARKED_REFUND_AT >= refund_start && MARKED_REFUND_AT - 300 < refund_start);
        assert_eq!((MARKED_REFUND_AT - START - 9_070) % 300, 0);
        // The maker's refunds at start + 16,000 below come after the maker payment's lock time.
        const { assert!(MAKER_LOCK < START + 16_000) };
    }

    /// (c1) The wait for the taker's own claim ends with the maker's claim not final: no claim of the maker payment at
    /// the wait end; the job follows the taker payment, sends the claim from the second round on, and claims the maker
    /// payment once the claim is final, before the refund deadline.
    #[test]
    fn c1_a_claim_not_final_at_the_end_of_the_wait_is_followed_until_it_is_final() {
        let final_from = TAKER_LOCK + 1_000;
        let node = node_with(
            |taker| {
                taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM));
                taker.finality = script(move |now, _| now >= final_from);
            },
            |_| (),
        );
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        // The wait ends at the taker lock time; the follow wait's rounds run from there.
        let follow = |k: u64| TAKER_LOCK + 300 * k;
        assert_eq!(*node.maker.sent.lock().unwrap(), [(follow(4), claim_with_secret())]);
        let sends_in_follow: Vec<u64> = makers_claim_sends(&node)
            .into_iter()
            .filter(|at| *at >= TAKER_LOCK)
            .collect();
        assert_eq!(sends_in_follow, [follow(1), follow(2), follow(3)]);
        assert!(refunds_sent(&node).is_empty());
    }

    /// (c2) The maker's claim answers final in the end round of the wait for the taker's own claim: the maker payment
    /// is claimed at once, after one look in that round.
    #[test]
    fn c2_a_claim_final_in_the_end_round_of_the_wait_leads_to_the_claim_at_once() {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM));
                taker.finality = script(|now, _| now >= TAKER_LOCK);
            },
            |_| (),
        );
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(*node.maker.sent.lock().unwrap(), [(TAKER_LOCK, claim_with_secret())]);
        let looks_at_end = makers_claim_looks(&node).iter().filter(|at| **at == TAKER_LOCK).count();
        assert_eq!(looks_at_end, 1, "one look in the end round");
    }

    /// (c3) The search finds the maker's claim, not final, at or after the taker lock time: the maker payment is not
    /// claimed until the claim is final; the claim is sent from the second round in which it is seen. The first
    /// round of the follow wait repeats the search at the same moment.
    #[test]
    fn c3_a_claim_found_not_final_after_the_taker_lock_is_followed_until_it_is_final() {
        let final_from = CLAIM_AT + 900;
        let node = node_with(|taker| taker.finality = script(move |now, _| now >= final_from), |_| ());
        seen_from_taker_lock(&node, |_| claimed(MAKERS_CLAIM));
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(*node.maker.sent.lock().unwrap(), [(final_from, claim_with_secret())]);
        assert_eq!(makers_claim_sends(&node), [CLAIM_AT + 300, CLAIM_AT + 600]);
        let searches_at_entry = node
            .taker
            .search_at
            .lock()
            .unwrap()
            .iter()
            .filter(|at| **at == CLAIM_AT)
            .count();
        assert_eq!(
            searches_at_entry, 2,
            "the spend wait's search and the follow wait's first round"
        );
        assert!(refunds_sent(&node).is_empty());
    }

    /// (c4) As (c3), but the taker's refund replaces the maker's claim and becomes final: the job ends refunded by the
    /// taker, and the maker payment is never claimed.
    #[test]
    fn c4_a_claim_found_not_final_that_loses_to_the_takers_refund_ends_refunded_by_the_taker() {
        let node = node();
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        seen_from_taker_lock(&node, |now| match now < CLAIM_AT + 1_000 {
            true => claimed(MAKERS_CLAIM),
            false => refunded(TAKERS_REFUND),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByTaker));
        assert!(node.maker.sent().is_empty(), "the maker payment is never claimed");
        assert_eq!(makers_claim_sends(&node), [
            CLAIM_AT + 300,
            CLAIM_AT + 600,
            CLAIM_AT + 900
        ]);
        assert!(refunds_sent(&node).is_empty());
    }

    /// (c5) A job resumed after its own refund finds the maker's claim, not final, and its own refund wins before the
    /// refund deadline: the job ends refunded by the watcher, and the maker payment is never claimed.
    #[test]
    fn c5_a_resumed_job_whose_own_refund_wins_over_a_claim_not_final_ends_refunded_by_the_watcher() {
        let node = node().with_store();
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        node.crash_when(|node| node.row().is_some_and(|row| row.own_tx_id.is_some()));
        let resumed_at = node.clock.now();
        assert!(resumed_at >= REFUND_AT && resumed_at + 900 < REFUND_DEADLINE);
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| match now < resumed_at + 900 {
            true => claimed(MAKERS_CLAIM),
            false => refunded(REFUND_TEMPLATE),
        });
        let restarted = node.restarted();
        assert_eq!(restarted.resume_one(), Some(WatcherResult::RefundedByWatcher));
        assert!(node.maker.sent().is_empty(), "the maker payment is never claimed");
        assert_eq!(makers_claim_sends(&node), [resumed_at + 300, resumed_at + 600]);
        assert_eq!(refunds_sent(&node), [REFUND_AT], "the refund is not sent again");
        assert_eq!(
            node.row().unwrap().ended.map(|(_, outcome)| outcome),
            Some(StoredOutcome::RefundedByWatcher)
        );
    }

    /// (c6) The search finds a final maker's claim at or after the taker lock time: the maker payment is claimed at
    /// once, without the follow wait.
    #[test]
    fn c6_a_final_claim_found_after_the_taker_lock_leads_to_the_claim_at_once() {
        let node = node();
        seen_from_taker_lock(&node, |_| claimed(MAKERS_CLAIM));
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(*node.maker.sent.lock().unwrap(), [(CLAIM_AT, claim_with_secret())]);
        let searches_at_entry = node
            .taker
            .search_at
            .lock()
            .unwrap()
            .iter()
            .filter(|at| **at == CLAIM_AT)
            .count();
        assert_eq!(searches_at_entry, 1, "no follow wait");
    }

    /// (c7) With a wait-end factor above 1.0, the taker's refund replaces the maker's claim during the wait for the
    /// taker's own claim; at the wait end the search before the finality look finds the refund, so the claim is not
    /// known final and not looked at (status note of 2027-01-01), the follow wait sees the final refund, and the job
    /// ends refunded by the taker.
    #[test]
    fn c7_a_claim_replaced_by_the_takers_refund_during_the_wait_ends_refunded_by_the_taker() {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|now, _| match now < START + 8_000 {
                    true => claimed(MAKERS_CLAIM),
                    false => refunded(TAKERS_REFUND),
                })
            },
            |_| (),
        );
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        let wait_end = wait_end_factor(&node, 1.2);
        assert_eq!(node.run(), Some(WatcherResult::RefundedByTaker));
        assert!(node.maker.sent().is_empty(), "the maker payment is never claimed");
        assert!(
            !makers_claim_looks(&node).contains(&wait_end),
            "no finality look at the wait end"
        );
        assert_eq!(
            searches(&node).iter().filter(|at| **at == wait_end).count(),
            2,
            "the search of the wait end and the follow wait's first search"
        );
        assert_eq!(
            node.clock.now(),
            wait_end,
            "the follow wait's first round sees the final refund"
        );
    }

    /// (c9) Wait-end factor 1.955: the follow wait after a claim starts between the two deadlines, so it applies the
    /// refund phase from its first round: it looks at the maker payment, sends the maker's claim that is not final
    /// from its second round on and no refund, and the round exactly at the claim deadline claims the maker payment
    /// without sending that claim.
    #[test]
    fn c9_a_follow_wait_after_a_claim_starting_between_the_deadlines_sends_the_claim_until_the_claim_deadline() {
        let node = node_with(
            |taker| taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM)),
            |_| (),
        );
        let wait_end = wait_end_factor(&node, 1.955);
        assert!(wait_end > REFUND_DEADLINE && wait_end + 120 < CLAIM_DEADLINE);
        *node.taker.finality.lock().unwrap() = Box::new(|now, _| now >= CLAIM_DEADLINE + 600);
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(
            node.maker.sent.lock().unwrap()[0],
            (CLAIM_DEADLINE, claim_with_secret())
        );
        let sends_in_follow: Vec<u64> = makers_claim_sends(&node)
            .into_iter()
            .filter(|at| *at >= wait_end && *at <= CLAIM_DEADLINE)
            .collect();
        assert_eq!(sends_in_follow, [wait_end + 60, wait_end + 120]);
        assert!(
            makers_claim_looks(&node).contains(&wait_end),
            "the look in the first round"
        );
        assert!(refunds_sent(&node).is_empty());
    }

    /// (c10) The taker claims the maker payment itself during the follow wait, and the maker's claim drops out: at the
    /// refund deadline no refund is sent, and the job follows the taker's claim until it ends claimed by the taker.
    #[test]
    fn c10_the_takers_own_claim_seen_at_the_refund_deadline_is_followed_and_no_refund_starts() {
        let node = node_with(
            |taker| taker.finality = script(|now, _| now >= REFUND_DEADLINE + 500),
            |maker| {
                maker.maker_search = script(|now, _| match now >= START + 9_000 {
                    true => claimed(TAKERS_CLAIM),
                    false => spend(Spend::NotSpent),
                })
            },
        );
        // The maker's claim drops out and is seen again once it is final: a claim that reads not spent is not known
        // final (status note of 2027-01-01).
        seen_from_taker_lock(&node, |now| {
            match !(START + 10_000..REFUND_DEADLINE + 500).contains(&now) {
                true => claimed(MAKERS_CLAIM),
                false => spend(Spend::NotSpent),
            }
        });
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByTaker));
        assert!(refunds_sent(&node).is_empty(), "no refund");
        assert!(node.maker.sent().is_empty());
        assert!(node.env.published().is_empty());
        // The wait for the claims to be final, from the refund deadline: 60 seconds apart up to the maker payment's lock
        // time, then the search interval while the maker's claim is not final (status note of 2026-12-30).
        assert_eq!(
            node.clock.now(),
            MAKER_LOCK + 300,
            "the wait for the claims to be final"
        );
    }

    /// (c11) The maker's claim stays seen and not final at the claim deadline, the maker payment unspent: the watcher
    /// claims the maker payment in the round exactly at the claim deadline; the rounds between the deadlines send the
    /// maker's claim.
    #[test]
    fn c11_a_claim_not_final_at_the_claim_deadline_leads_to_the_claim_of_the_maker_payment_there() {
        let node = node_with(
            |taker| taker.finality = script(|now, _| now >= CLAIM_DEADLINE + 600),
            |_| (),
        );
        seen_from_taker_lock(&node, |_| claimed(MAKERS_CLAIM));
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(*node.maker.sent.lock().unwrap(), [(
            CLAIM_DEADLINE,
            claim_with_secret()
        )]);
        let sends = makers_claim_sends(&node);
        assert!(sends.contains(&REFUND_DEADLINE) && sends.contains(&(CLAIM_DEADLINE - 60)));
        assert!(!sends.contains(&CLAIM_DEADLINE));
        assert!(refunds_sent(&node).is_empty());
    }

    /// (c12) The maker's claim disappears before the refund deadline and the maker payment is unspent: the round
    /// exactly at the refund deadline starts the watcher's refund (the refund may start), and it never claims the
    /// maker payment. A second case: the wait after a claim starts after the refund start and its rounds see the
    /// output not spent from the first; no refund starts before the refund deadline.
    #[test]
    fn c12_a_claim_that_disappears_leads_to_the_refund_from_the_refund_deadline_on() {
        let node = node();
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        seen_from_taker_lock(&node, |now| match now < START + 9_000 {
            true => claimed(MAKERS_CLAIM),
            false => spend(Spend::NotSpent),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(refunds_sent(&node), [REFUND_DEADLINE]);
        assert!(node.maker.sent().is_empty());
        assert!(makers_claim_sends(&node).iter().all(|at| *at < REFUND_DEADLINE));

        let node = node_with(|_| (), |_| ());
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
            if taker.sent().iter().any(|tx| tx == REFUND_TEMPLATE) {
                refunded(REFUND_TEMPLATE)
            } else if now < START + 12_000 {
                claimed(MAKERS_CLAIM)
            } else {
                spend(Spend::NotSpent)
            }
        });
        let wait_end = wait_end_factor(&node, 1.6);
        assert!(wait_end > start_plus_factor(START, REFUND_START_FACTOR, LOCK) && wait_end < REFUND_DEADLINE);
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(refunds_sent(&node), [REFUND_DEADLINE]);
        assert!(node.maker.sent().is_empty());
    }

    /// (c13) Refund start factor 3.0 is cut to the refund deadline. The maker payment reads refunded (the test coins
    /// answer so) from start + 15,000, while the maker's claim of the taker payment is seen again and not final: the
    /// round exactly at the refund deadline looks at the maker payment first and starts the refund, does not send the
    /// maker's claim, and the maker payment is not claimed. A second case: the same with the taker payment's output
    /// not spent.
    #[test]
    fn c13_a_refunded_maker_payment_leads_to_the_refund_at_the_refund_deadline_while_the_claim_is_seen() {
        for claim_seen_again in [true, false] {
            let node = node_with(
                |_| (),
                |maker| {
                    maker.maker_search = script(|now, _| match now >= START + 15_000 {
                        true => refunded(MAKERS_REFUND),
                        false => spend(Spend::NotSpent),
                    })
                },
            );
            late_refund_start(&node);
            node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
            seen_from_taker_lock(&node, move |now| {
                if now < START + 9_000 || (claim_seen_again && now >= START + 15_000) {
                    claimed(MAKERS_CLAIM)
                } else {
                    spend(Spend::NotSpent)
                }
            });
            assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
            assert_eq!(refunds_sent(&node), [REFUND_DEADLINE], "seen again: {claim_seen_again}");
            assert!(node.maker.sent().is_empty(), "seen again: {claim_seen_again}");
            assert!(
                makers_claim_sends(&node).iter().all(|at| *at < REFUND_DEADLINE),
                "seen again: {claim_seen_again}"
            );
        }
    }

    /// (c15) A watcher that has acted: its own claim of the maker payment, sent at the claim deadline on a maker's
    /// claim not final, loses to the maker's refund after the maker payment's lock time; the watcher starts its refund
    /// of the taker payment in the round that sees the maker's refund. A second case: the maker's claim of the taker
    /// payment is final by then, and the job ends with the error outcome, without a loop.
    #[test]
    fn c15_an_acted_watchers_claim_that_loses_to_the_makers_refund_leads_to_the_refund_at_once() {
        // The first round at or after start + 16,000 of the wait that follows the claim of the maker payment: 60 seconds
        // apart from the claim deadline up to the maker payment's lock time, then the search interval while the maker's
        // claim is not final (status note of 2026-12-30).
        let refund_seen_at = MAKER_LOCK + 600;
        assert!(refund_seen_at >= START + 16_000 && refund_seen_at - 300 < START + 16_000);
        for maker_claim_final in [false, true] {
            let node = node_with(
                |_| (),
                |maker| {
                    maker.maker_search = script(|now, _| match now >= START + 16_000 {
                        true => refunded(MAKERS_REFUND),
                        false => spend(Spend::NotSpent),
                    })
                },
            )
            .with_store();
            match maker_claim_final {
                true => *node.taker.finality.lock().unwrap() = Box::new(|now, _| now >= START + 16_000),
                false => node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec()),
            }
            seen_from_taker_lock(&node, |_| claimed(MAKERS_CLAIM));
            let result = node.run();
            let claims = node.maker.sent.lock().unwrap().clone();
            assert_eq!(claims[0], (CLAIM_DEADLINE, claim_with_secret()));
            assert!(
                claims.iter().all(|(at, _)| *at < refund_seen_at),
                "no claim after the refund"
            );
            match maker_claim_final {
                false => {
                    assert_eq!(result, Some(WatcherResult::RefundedByWatcher));
                    assert_eq!(refunds_sent(&node), [refund_seen_at]);
                },
                true => {
                    let nothing_left = |text: &str| text.contains("nothing is left to claim");
                    assert!(
                        matches!(&result, Some(WatcherResult::StoppedOnError(text)) if nothing_left(text)),
                        "{result:?}"
                    );
                    assert!(refunds_sent(&node).is_empty());
                    assert_eq!(node.clock.now(), refund_seen_at, "no loop");
                },
            }
        }
    }

    /// (c16) A watcher that has not acted: the round exactly at the refund deadline finds the maker payment refunded
    /// while the maker's claim is seen and not final; the refund may start there (refund start factor 3.0, cut to
    /// the refund deadline), so the watcher refunds and neither claims the maker payment nor sends the maker's claim.
    #[test]
    fn c16_a_watcher_that_has_not_acted_refunds_a_refunded_maker_payment_at_the_refund_deadline() {
        let node = node_with(
            |_| (),
            |maker| {
                maker.maker_search = script(|now, _| match now >= REFUND_DEADLINE {
                    true => refunded(MAKERS_REFUND),
                    false => spend(Spend::NotSpent),
                })
            },
        )
        .with_store();
        late_refund_start(&node);
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        seen_from_taker_lock(&node, |_| claimed(MAKERS_CLAIM));
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(refunds_sent(&node), [REFUND_DEADLINE]);
        assert!(node.maker.sent().is_empty(), "the maker payment is not claimed");
        assert!(
            makers_claim_sends(&node).iter().all(|at| *at < REFUND_DEADLINE),
            "no send of the maker's claim from the refund deadline on"
        );
    }

    /// (c17) A job resumed after its own refund was noted enters the follow wait after a claim and sees a refunded
    /// maker payment in the round at the refund deadline: it counts as acted and refunds there.
    #[test]
    fn c17_a_resumed_job_with_its_refund_noted_counts_as_acted() {
        let node = node().with_store();
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        node.crash_when(|node| node.row().is_some_and(|row| row.own_tx_id.is_some()));
        assert_eq!(node.row().unwrap().own_tx_id, Some(REFUND_TEMPLATE.to_vec()));
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() =
            Box::new(
                move |_, _| match taker.sent().iter().filter(|tx| *tx == REFUND_TEMPLATE).count() >= 2 {
                    true => refunded(REFUND_TEMPLATE),
                    false => claimed(MAKERS_CLAIM),
                },
            );
        *node.maker.maker_search.lock().unwrap() = Box::new(|now, _| match now >= REFUND_DEADLINE {
            true => refunded(MAKERS_REFUND),
            false => spend(Spend::NotSpent),
        });
        let restarted = node.restarted();
        late_refund_start(&restarted);
        assert_eq!(restarted.resume_one(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(refunds_sent(&node), [REFUND_AT, REFUND_DEADLINE]);
        assert!(node.maker.sent().is_empty());
    }

    /// (c18) A watcher that has not acted: the taker's own claim of the maker payment, found by the look at the refund
    /// deadline, loses to the maker's refund after the maker payment's lock time; the wait for the claims to be final
    /// sees the final refund, and the refund of the taker payment starts there, the refund start being past.
    #[test]
    fn c18_the_takers_claim_that_loses_to_the_makers_refund_leads_to_the_refund() {
        let node = node_with(
            |_| (),
            |maker| {
                maker.maker_search = script(|now, _| {
                    if now >= START + 16_000 {
                        refunded(MAKERS_REFUND)
                    } else if now >= START + 12_000 {
                        claimed(TAKERS_CLAIM)
                    } else {
                        spend(Spend::NotSpent)
                    }
                })
            },
        );
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        seen_from_taker_lock(&node, |now| match now < START + 9_000 {
            true => claimed(MAKERS_CLAIM),
            false => spend(Spend::NotSpent),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        // The first round at or after start + 16,000 of the wait for the claims, which starts at the refund deadline: 60
        // seconds apart up to the maker payment's lock time, then the search interval while the maker's claim is not
        // final (status note of 2026-12-30).
        let refund_seen_at = MAKER_LOCK + 600;
        assert!(refund_seen_at >= START + 16_000 && refund_seen_at - 300 < START + 16_000);
        assert_eq!(refunds_sent(&node), [refund_seen_at]);
        assert!(node.maker.sent().is_empty());
        assert!(
            makers_claim_sends(&node).contains(&(REFUND_DEADLINE + 300)),
            "the wait for the claims to be final ran"
        );
    }

    /// (c19) A refund of the maker payment seen but not final in the round at the refund deadline, the taker payment's
    /// output not spent: no refund in that round; once the maker's refund is final, the refund starts, in a round 60
    /// seconds apart from the one before.
    #[test]
    fn c19_a_makers_refund_not_final_holds_the_refund_until_it_is_final() {
        let node = node_with(
            |_| (),
            |maker| {
                maker.maker_search = script(|now, _| match now >= START + 13_000 {
                    true => refunded(MAKERS_REFUND),
                    false => spend(Spend::NotSpent),
                });
                maker.finality = script(|now, _| now >= REFUND_DEADLINE + 100);
            },
        );
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        seen_from_taker_lock(&node, |now| match now < START + 9_000 {
            true => claimed(MAKERS_CLAIM),
            false => spend(Spend::NotSpent),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(refunds_sent(&node), [REFUND_DEADLINE + 120]);
        assert!(node.maker.sent().is_empty());
    }

    /// (c14) At the refund deadline the look at the maker payment is undetermined and the output reads not spent: no
    /// refund in that round; the next round, 60 seconds later, reads a determined "not spent" and the refund starts. A
    /// fetch that determines the maker payment is not found counts as not claimed.
    #[test]
    fn c14_an_undetermined_look_at_the_maker_payment_holds_the_refund_for_its_round() {
        let node = node_with(
            |_| (),
            |maker| {
                maker.maker_search = script(|now, _| match now < REFUND_DEADLINE + 60 {
                    true => spend(Spend::Undetermined(undetermined_read())),
                    false => spend(Spend::NotSpent),
                })
            },
        );
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        seen_from_taker_lock(&node, |now| match now < START + 9_000 {
            true => claimed(MAKERS_CLAIM),
            false => spend(Spend::NotSpent),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(refunds_sent(&node), [REFUND_DEADLINE + 60]);

        let node = node_with(
            |_| (),
            |maker| maker.fetch = script(|_, _| Ok(WatcherAnswer::NotYet("not found".into()))),
        );
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        seen_from_taker_lock(&node, |now| match now < START + 9_000 {
            true => claimed(MAKERS_CLAIM),
            false => spend(Spend::NotSpent),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(refunds_sent(&node), [REFUND_DEADLINE]);
    }
    /// (c20) The wait for the claims to be final sees a final refund of the maker payment before the refund deadline (the
    /// test coins answer so): the wait that follows the taker payment, marked as entered with the maker payment
    /// refunded, applies the rules from the refund deadline on from its first round. A job that has acted (its own claim of
    /// the maker payment) starts its refund at once, before the refund start, while the maker's claim of the taker
    /// payment reads not final after a reorganization. A job that has not acted (the taker's own claim lost) starts it
    /// at the refund start, not at the refund deadline.
    #[test]
    fn c20_a_maker_refund_final_before_the_refund_deadline_leads_to_the_refund_without_waiting_for_it() {
        // Acted: the claim found at the taker lock answers final there only, so the watcher claims at once; the
        // watcher's refund is final from the round after its send.
        let node = node_with(
            |_| (),
            |maker| {
                maker.maker_search = script(|now, _| match now >= START + 9_000 {
                    true => refunded(MAKERS_REFUND),
                    false => spend(Spend::NotSpent),
                })
            },
        );
        node.maker.never_final.lock().unwrap().push(claim_with_secret());
        let taker = node.taker.clone();
        *node.taker.finality.lock().unwrap() = Box::new(move |now, _| {
            let refunded_before = taker
                .sent
                .lock()
                .unwrap()
                .iter()
                .any(|(at, tx)| tx == REFUND_TEMPLATE && *at < now);
            now == CLAIM_AT || refunded_before
        });
        seen_from_taker_lock(&node, |_| claimed(MAKERS_CLAIM));
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        // The first round at or after start + 9,000 of the wait for the claims, which starts at the claim.
        let refund_seen_at = CLAIM_AT + 300 * 4;
        assert!(refund_seen_at >= START + 9_000 && refund_seen_at - 300 < START + 9_000);
        assert_eq!(node.maker.sent.lock().unwrap()[0], (CLAIM_AT, claim_with_secret()));
        assert_eq!(
            refunds_sent(&node),
            [refund_seen_at],
            "at once, before the refund start"
        );
        assert!(refund_seen_at < start_plus_factor(START, REFUND_START_FACTOR, LOCK));

        // Not acted: the maker's claim is found before the taker lock time, the taker claims the maker payment and
        // that claim loses to the maker's refund.
        let node = node_with(
            |_| (),
            |maker| {
                maker.maker_search = script(|now, _| {
                    if now >= START + 9_000 {
                        refunded(MAKERS_REFUND)
                    } else if now >= START + 3_000 {
                        claimed(TAKERS_CLAIM)
                    } else {
                        spend(Spend::NotSpent)
                    }
                })
            },
        );
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() =
            Box::new(move |_, _| match taker.sent().iter().any(|tx| tx == REFUND_TEMPLATE) {
                true => refunded(REFUND_TEMPLATE),
                false => claimed(MAKERS_CLAIM),
            });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        // The taker's claim is seen at start + 3,070 and the maker's refund at start + 9,070; the refund starts at the
        // first round at or after the refund start (start + 11,700), not at the refund deadline.
        assert_eq!(refunds_sent(&node), [MARKED_REFUND_AT]);
        const { assert!(MARKED_REFUND_AT < REFUND_DEADLINE) };
        assert!(node.maker.sent().is_empty());
    }

    /// (c21) In the wait entered with the maker payment refunded, a look that finds the maker payment claimed hands
    /// over to the wait for the claims to be final only one search interval later, at the next look that still finds
    /// it claimed. A second case: two backends that disagree (the maker payment reads refunded and claimed in turn)
    /// make the waits switch only with a pause, which the harness loop guard checks; the job refunds at the refund
    /// start.
    #[test]
    fn c21_the_marked_wait_hands_over_on_a_claimed_maker_payment_only_after_one_search_interval() {
        // The maker's claim is found before the taker lock time and the taker claims the maker payment (seen at start
        // + 3,070); one search at or after start + 9,000 reads the maker payment refunded, the later ones claimed.
        let refund_read = Arc::new(AtomicBool::new(false));
        let searched_at = Arc::new(Mutex::new(Vec::new()));
        let (read, at) = (refund_read.clone(), searched_at.clone());
        let node = node_with(
            |taker| {
                taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM));
                taker.finality = script(|now, _| now >= START + 9_500);
            },
            move |maker| {
                maker.maker_search = script(move |now, _| {
                    at.lock().unwrap().push(now);
                    if now >= START + 9_000 && !read.swap(true, Ordering::SeqCst) {
                        refunded(MAKERS_REFUND)
                    } else if now >= START + 3_000 {
                        claimed(TAKERS_CLAIM)
                    } else {
                        spend(Spend::NotSpent)
                    }
                })
            },
        );
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByTaker));
        assert!(refund_read.load(Ordering::SeqCst));
        let later: Vec<u64> = searched_at
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|at| *at >= START + 9_000)
            .collect();
        // The wait for the claims reads the refund at start + 9,070; the marked wait's first look finds the maker
        // payment claimed there and waits; its look at start + 9,370 hands over, and the wait for the claims ends once
        // the maker's claim is final.
        let refund_at = START + 9_070;
        assert_eq!(later, [
            refund_at,
            refund_at,
            refund_at + 300,
            refund_at + 300,
            refund_at + 600
        ]);
        assert!(refunds_sent(&node).is_empty());

        // Two backends that disagree: from start + 9,000 the maker payment reads refunded and claimed in turn.
        let reads = Arc::new(AtomicUsize::new(0));
        let node = node_with(
            |_| (),
            move |maker| {
                maker.maker_search = script(move |now, _| {
                    if now >= START + 9_000 {
                        match reads.fetch_add(1, Ordering::SeqCst) % 2 {
                            0 => refunded(MAKERS_REFUND),
                            _ => claimed(TAKERS_CLAIM),
                        }
                    } else if now >= START + 3_000 {
                        claimed(TAKERS_CLAIM)
                    } else {
                        spend(Spend::NotSpent)
                    }
                })
            },
        );
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() =
            Box::new(move |_, _| match taker.sent().iter().any(|tx| tx == REFUND_TEMPLATE) {
                true => refunded(REFUND_TEMPLATE),
                false => claimed(MAKERS_CLAIM),
            });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(refunds_sent(&node), [MARKED_REFUND_AT]);
        assert!(node.maker.sent().is_empty());
    }

    // ── Two deadlines from the maker payment's lock time, and a random delay of the job's own waits (CRD ch.09 §9.10B,
    // status note of 2026-12-27 on the two deadlines) ──

    /// A context of a job of [`payload`] with the lock duration `lock` and the configuration `conf` on `node`, with
    /// `timing`, for the checks of the moments it computes.
    fn ctx_of(node: &Node, lock: u64, conf: Json, timing: JobTiming) -> WatcherStateMachineCtx {
        let mut data = payload();
        data.lock_duration = lock;
        *node.env.conf.lock().unwrap() = conf;
        let entry = node.jobs.take_entry(data.job_key(&PUBLISHER)).unwrap();
        WatcherStateMachineCtx {
            env: node.env.clone(),
            jobs: node.jobs.clone(),
            data,
            conf: node.env.watcher_conf(),
            taker_coin: node.taker.clone(),
            maker_coin: node.maker.clone(),
            publisher: PUBLISHER.to_vec(),
            fee_check_slot: None,
            job_count: None,
            taker_cursor: None,
            maker_cursor: None,
            _entry: entry,
            store_mark: Arc::default(),
            own_tx_id: None,
            resumed: false,
            timing,
        }
    }

    fn timing(share: u16, maker_lock_time: u64, maker_margin: u64, taker_margin: u64) -> JobTiming {
        JobTiming {
            share,
            maker_lock_time,
            maker_margin,
            taker_margin,
        }
    }

    /// Gives both test coins the average block time `secs`; `None` gives them an entry without one.
    fn block_times(node: &Node, maker: Option<f64>, taker: Option<f64>) {
        let entry = |secs: Option<f64>| match secs {
            Some(secs) => serde_json::json!({ "avg_blocktime": secs }),
            None => serde_json::json!({}),
        };
        let mut entries = node.env.coin_entries.lock().unwrap();
        entries.insert("MAKER".to_owned(), entry(maker));
        entries.insert("TAKER".to_owned(), entry(taker));
    }

    fn pauses(node: &Node) -> Vec<f64> { node.env.pauses.lock().unwrap().clone() }

    fn searches(node: &Node) -> Vec<u64> { node.taker.search_at.lock().unwrap().clone() }

    /// The moments of the rounds of a wait that follows the taker payment from `from` on, with the deadlines of
    /// [`payload`] and share 0: 300 seconds apart before the refund deadline, a round at it, then 60 seconds apart (a
    /// third of the 180-second margins) with a round at the claim deadline.
    fn follow_rounds(from: u64) -> impl Iterator<Item = u64> {
        std::iter::successors(Some(from), |&at| {
            let pause = if at >= REFUND_DEADLINE { 60 } else { 300 };
            let next = [REFUND_DEADLINE, CLAIM_DEADLINE]
                .into_iter()
                .find(|deadline| *deadline > at);
            Some(next.map_or(at + pause, |deadline| (at + pause).min(deadline)))
        })
    }

    /// (e1) The share is drawn once per job, from the test environment, and stored at the insert; the node draws it in
    /// 0 to 1000.
    #[test]
    fn e1_the_share_is_drawn_once_per_job_and_stored_at_the_insert() {
        let node = refund_scenario();
        node.env.share.store(437, Ordering::SeqCst);
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(node.env.draws.load(Ordering::SeqCst), 1, "one draw");
        assert_eq!(node.row().unwrap().delay_share, Some(437));

        let env = NodeEnv {
            ctx: ctx_with(serde_json::json!({})),
        };
        let draws: Vec<u16> = (0..10_000).map(|_| env.draw_delay_share()).collect();
        assert_eq!(MAX_DELAY_SHARE, 1000);
        assert!(draws.iter().all(|share| *share <= MAX_DELAY_SHARE));
        assert!(draws.iter().any(|share| *share < 100) && draws.iter().any(|share| *share > 900));
    }

    /// (e1) A resumed job uses the stored share and does not draw: with share 1000 its refund starts at the taker lock
    /// time plus half the lock duration made longer by a tenth (start + 12,090), not at start + 11,700. A row stored
    /// before the share was kept (NULL) resumes with share 0.
    #[test]
    fn e1_a_resumed_job_uses_the_stored_share_and_a_row_without_one_runs_with_share_0() {
        for stored in [Some(1000), None] {
            let node = refund_scenario();
            node.env.share.store(1000, Ordering::SeqCst);
            node.crash_when(passed_check(StoredCheck::Fee));
            assert_eq!(node.row().unwrap().delay_share, Some(1000));
            node.store().update(&job_key(), |row| row.delay_share = stored).unwrap();
            let restarted = node.restarted();
            restarted.env.share.store(0, Ordering::SeqCst);
            assert_eq!(restarted.resume_one(), Some(WatcherResult::RefundedByWatcher));
            assert_eq!(restarted.env.draws.load(Ordering::SeqCst), 0, "no draw on a resume");
            let refund_at = match stored {
                Some(_) => START + 12_090,
                None => START + 11_700,
            };
            assert_eq!(refunds_sent(&node), [refund_at], "stored: {stored:?}");
        }
    }

    /// (e2) The deadlines come from the lock time of the claim template, not from the swap start and the lock duration:
    /// a maker's claim seen not final from the taker lock time on leads to the claim of the maker payment exactly at
    /// that lock time less the maker coin's margin.
    #[test]
    fn e2_the_deadlines_come_from_the_lock_time_of_the_claim_template() {
        for lock_time in [START + 2 * LOCK - 60, START + 2 * LOCK + 500] {
            let node = node();
            *node.maker.claim_lock_time.lock().unwrap() = Box::new(move |_, _| Ok(lock_time));
            node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
            seen_from_taker_lock(&node, |_| claimed(MAKERS_CLAIM));
            maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
            *node.maker.finality.lock().unwrap() = Box::new(|_, _| false);
            node.crash_when(|node| !node.maker.sent().is_empty());
            assert_eq!(
                node.maker.sent.lock().unwrap()[0].0,
                lock_time - 180,
                "lock time {lock_time}"
            );
            let sends = makers_claim_sends(&node);
            assert!(sends.contains(&(lock_time - 360)), "a round at the refund deadline");
        }
    }

    /// (e2) A claim template whose lock time cannot be read stops the job with the error outcome at once: before the
    /// fee check and any send. A resumed job whose template's lock time cannot be read is ended with the error outcome
    /// and does not run.
    #[test]
    fn e2_a_template_whose_lock_time_cannot_be_read_stops_the_job_before_any_send() {
        let unreadable = || -> Script<Result<u64, String>> {
            script(|_, _| Err("the redeem script does not begin with an HTLC lock-time branch".to_owned()))
        };
        let node = node_with(|_| (), |maker| maker.claim_lock_time = unreadable()).with_store();
        let result = node.run();
        assert!(
            matches!(&result, Some(WatcherResult::StoppedOnError(text))
                if text.contains("the claim template cannot be used") && text.contains("lock time")),
            "{result:?}"
        );
        assert_eq!(node.taker.fee_calls.load(Ordering::SeqCst), 0, "before the fee check");
        assert!(node.taker.sent().is_empty() && node.maker.sent().is_empty() && node.env.published().is_empty());
        assert!(node.row().is_none(), "no row");
        let state = node.state();
        assert!(state.entries.is_empty());
        assert_eq!((state.jobs_total, state.running_fee_checks), (0, 0));
        drop(state);

        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        *node.maker.claim_lock_time.lock().unwrap() = Box::new(|_, _| Err("the redeem script cannot be read".into()));
        let restarted = node.restarted();
        assert!(restarted.resume().is_empty(), "the job does not run");
        assert_eq!(
            node.row().unwrap().ended.map(|(_, outcome)| outcome),
            Some(StoredOutcome::StoppedOnError)
        );
        assert!(node.taker.sent().is_empty());
    }

    /// (e3) The margin of a coin: 3 times its average block time, rounded up and at least 60 seconds; 600 seconds
    /// without a positive finite block time.
    #[test]
    fn e3_the_margin_of_a_coin() {
        let margin = |entry: Json| coin_margin_secs(&entry);
        for (block_time, expected) in [
            (serde_json::json!(60), 180),
            (serde_json::json!(10), 60),
            (serde_json::json!(0.25), 60),
            (serde_json::json!(600), 1800),
            (serde_json::json!(20.4), 62),
            (serde_json::json!(0), 600),
            (serde_json::json!(-60), 600),
            (serde_json::json!("60"), 600),
            (Json::Null, 600),
        ] {
            assert_eq!(
                margin(serde_json::json!({ "avg_blocktime": block_time })),
                expected,
                "{block_time}"
            );
        }
        assert_eq!(margin(serde_json::json!({"coin": "MAKER"})), 600, "no member");
        assert_eq!(margin(Json::Null), 600, "no entry");
    }

    /// (e4) The claim deadline is the lock time less the maker coin's margin, the refund deadline the claim deadline less
    /// the taker coin's margin; the share does not move them.
    #[test]
    fn e4_the_deadlines() {
        for share in [0, 1, 500, 1000] {
            let timing = timing(share, START + 15_600, 180, 300);
            assert_eq!(timing.claim_deadline(), START + 15_420, "share {share}");
            assert_eq!(timing.refund_deadline(), START + 15_120, "share {share}");
        }
        assert_eq!(timing(0, 100, 180, 300).claim_deadline(), 0, "saturating");
        assert_eq!(timing(0, 200, 180, 300).refund_deadline(), 0, "saturating");
        let node = node();
        let ctx = ctx_of(&node, LOCK, serde_json::json!({}), timing(1000, MAKER_LOCK, 180, 180));
        assert_eq!(
            (ctx.claim_deadline(), ctx.refund_deadline()),
            (CLAIM_DEADLINE, REFUND_DEADLINE)
        );
    }

    /// (e5) Share 1000 at the release lock durations, with margins that do not cut: the check limit at 0.88 L, the end
    /// of the wait for the taker's claim at 1.1 L (factor 1.0), the refund start at 1.55 L (factor 1.5: the taker lock
    /// time plus 0.5 L made longer by the share). No delayed wait is earlier than without the delay, and share 0 gives
    /// exactly the moment without it.
    #[test]
    fn e5_the_delayed_waits() {
        for lock in RELEASE_LOCK_DURATIONS {
            let at = |tenths_of_percent: u64| START + lock * tenths_of_percent / 1000;
            let node = node();
            let ctx = ctx_of(
                &node,
                lock,
                serde_json::json!({}),
                timing(1000, START + 10 * lock, 180, 180),
            );
            assert_eq!(ctx.payment_check_limit(), at(880), "lock {lock}");
            assert_eq!(ctx.maker_spend_wait_end(), at(1100), "lock {lock}");
            assert_eq!(ctx.refund_start_time(), at(1550), "lock {lock}");
            for share in [0, 1, 500, 999, 1000] {
                let node = node_with(|_| (), |_| ());
                let ctx = ctx_of(
                    &node,
                    lock,
                    serde_json::json!({}),
                    timing(share, START + 10 * lock, 180, 180),
                );
                for (wait, undelayed) in [
                    (ChosenWait::PaymentCheck, at(800)),
                    (ChosenWait::MakerSpendWait, at(1000)),
                    (ChosenWait::RefundStart, at(1500)),
                ] {
                    assert_eq!(ctx.undelayed_end(wait), undelayed, "lock {lock}, {wait:?}");
                    assert!(
                        ctx.delayed_end(wait) >= undelayed,
                        "lock {lock}, share {share}, {wait:?}"
                    );
                    if share == 0 {
                        assert_eq!(ctx.delayed_end(wait), undelayed, "lock {lock}, {wait:?}");
                    }
                }
            }
        }
        assert_eq!(delayed_end(u64::MAX - 5, 100, 1000), u64::MAX, "saturating");
    }

    /// (e6) The deadlines win over the delay and the configuration: lock 7800, the lock time at start + 15,600, margins
    /// of 1800 seconds (claim deadline start + 13,800, refund deadline start + 12,000), share 1000.
    #[test]
    fn e6_the_cuts_at_the_deadlines_and_their_warnings() {
        let node = node();
        let late = timing(1000, START + 15_600, 1800, 1800);
        let with = |conf: Json| ctx_of(&node, LOCK, serde_json::json!({ "watcher_conf": conf }), late);
        let ctx = with(serde_json::json!({"refund_start_factor": 1.5}));
        assert_eq!(ctx.delayed_end(ChosenWait::RefundStart), START + 12_090);
        assert_eq!(ctx.refund_start_time(), START + 12_000);
        assert!(ctx.timing_warnings().is_empty(), "{:?}", ctx.timing_warnings());
        drop(ctx);
        let ctx = with(serde_json::json!({"refund_start_factor": 1.6}));
        assert_eq!(ctx.delayed_end(ChosenWait::RefundStart), START + 12_948);
        assert_eq!(ctx.refund_start_time(), START + 12_000);
        let warnings = ctx.timing_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("refund_start_factor 1.6"), "{warnings:?}");
        drop(ctx);
        for share in [0, 1000] {
            let node = node_with(|_| (), |_| ());
            let mut late = late;
            late.share = share;
            let ctx = ctx_of(
                &node,
                LOCK,
                serde_json::json!({"watcher_conf": {"refund_start_factor": 0.5}}),
                late,
            );
            assert_eq!(
                ctx.refund_start_time(),
                TAKER_LOCK,
                "no wait after the taker lock time, share {share}"
            );
        }
        let ctx = with(serde_json::json!({"wait_maker_payment_spend_factor": 1.9}));
        assert_eq!(ctx.maker_spend_wait_end(), START + 13_800);
        let warnings = ctx.timing_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("wait_maker_payment_spend_factor 1.9"),
            "{warnings:?}"
        );
        drop(ctx);
        let ctx = with(serde_json::json!({"wait_maker_payment_spend_factor": 1.0}));
        assert_eq!(ctx.maker_spend_wait_end(), START + 8_580, "not cut");
        assert!(ctx.timing_warnings().is_empty());
        drop(ctx);

        // A refund deadline before the taker lock time: lock 900, the lock time at start + 1800, no block time on either
        // coin (margins 600): the refund deadline start + 600 lies before the taker lock time start + 900.
        let node = node_with(|_| (), |_| ());
        let ctx = ctx_of(&node, 900, serde_json::json!({}), timing(0, START + 1_800, 600, 600));
        assert_eq!(
            (ctx.refund_deadline(), ctx.taker_locktime()),
            (START + 600, START + 900)
        );
        let at_or_before_lock = ctx
            .timing_warnings()
            .into_iter()
            .filter(|warning| warning.contains("at or before the taker lock time"))
            .count();
        assert_eq!(at_or_before_lock, 1);
    }

    /// (e6) With the deadlines above and refund start factor 1.5, the refund starts exactly at the refund deadline,
    /// between two regular rounds of the wait for a spend of the taker payment (330 seconds apart from start + 76).
    #[test]
    fn e6_the_refund_starts_exactly_at_the_refund_deadline_between_two_rounds() {
        let node = refund_scenario();
        node.env.share.store(1000, Ordering::SeqCst);
        block_times(&node, Some(600.), Some(600.));
        *node.maker.claim_lock_time.lock().unwrap() = Box::new(|_, _| Ok(START + 15_600));
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(refunds_sent(&node), [START + 12_000]);
        let before: Vec<u64> = searches(&node).into_iter().filter(|at| *at < START + 12_000).collect();
        assert_eq!(before[0], START + 76);
        assert_eq!(*before.last().unwrap(), START + 76 + 330 * 36);
        assert!(before.windows(2).all(|pair| pair[1] - pair[0] == 330));
    }

    /// (e7) With share 1000 every pause the job takes from its configuration or a constant is a tenth longer: the
    /// one wait before the payment check 66, the poll of the payment check 16.5, the pause between two checks of the
    /// taker fee 11, the search interval 330 (also every send again of a refused refund), the pause after a failed
    /// refundability check 33; a pause the coin's answer gives (300, shorter than the delayed search interval) is not.
    #[test]
    fn e7_the_pauses_are_delayed_by_the_share() {
        let node = node_with(
            |taker| {
                taker.fee = script(|_, calls| match calls {
                    0 => Ok(WatcherAnswer::NotYet("not yet".into())),
                    _ => Ok(WatcherAnswer::Passed(())),
                });
                taker.payment = script(|_, calls| match calls {
                    0 => Ok(WatcherAnswer::NotYet("one confirmation missing".into())),
                    _ => Ok(WatcherAnswer::Passed(PAYMENT.to_vec())),
                });
                taker.send = script(|_, _| Err("refused".into()));
            },
            |_| (),
        );
        node.env.share.store(1000, Ordering::SeqCst);
        let taker = node.taker.clone();
        *node.taker.can_refund.lock().unwrap() = Box::new(move |now, _| match now {
            _ if now < START + 12_150 => Err("the chain time cannot be read".into()),
            _ if now < START + 12_700 => Ok(CanRefundHtlc::HaveToWait(300)),
            _ => Ok(CanRefundHtlc::CanRefundNow),
        });
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
            match taker.sent().iter().filter(|tx| *tx == REFUND_TEMPLATE).count() >= 3 && now >= START + 14_000 {
                true => refunded(REFUND_TEMPLATE),
                false => spend(Spend::NotSpent),
            }
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let pauses = pauses(&node);
        assert_eq!(pauses[..3], [11., 66., 16.5], "fee retry, one wait, payment poll");
        // The search interval, cut once to reach the delayed refund start (start + 12,090).
        let start_of_spend_wait = START + 10 + 11 + 66 + 17;
        let searches = searches(&node);
        assert_eq!(searches[0], start_of_spend_wait);
        assert!(pauses[3..].iter().take(35).all(|pause| *pause == 330.), "{pauses:?}");
        assert!(pauses.contains(&33.), "the refundability retry");
        assert!(pauses.contains(&300.), "the coin's wait is not delayed: {pauses:?}");
        let refunds = refunds_sent(&node);
        assert!(refunds.len() >= 3);
        assert!(refunds.windows(2).all(|pair| pair[1] - pair[0] == 330), "{refunds:?}");
        assert!(*refunds.last().unwrap() < REFUND_DEADLINE);
    }

    /// (e7) With share 1000 the reads of the secret come one delayed search interval (330 seconds) apart before the
    /// refund deadline, without doubling (status note of 2026-12-30); the end of the wait for the taker's own claim, cut
    /// to reach it, is reached at its second.
    #[test]
    fn e7_the_secret_reads_and_the_wait_end_are_delayed_by_the_share() {
        let read_at = Arc::new(Mutex::new(Vec::new()));
        let reads = read_at.clone();
        let node = node_with(
            |taker| {
                taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM));
                taker.secret = script(move |now, _| {
                    let mut reads = reads.lock().unwrap();
                    reads.push(now);
                    match reads.len() < 8 {
                        true => Err(undetermined_read()),
                        false => Ok(SECRET.to_vec()),
                    }
                });
            },
            |_| (),
        );
        node.env.share.store(1000, Ordering::SeqCst);
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let reads = read_at.lock().unwrap().clone();
        // The wait for the taker's claim ends at start + 1.1 × lock = start + 8580, cut from a round at start + 8326.
        assert_eq!(reads[0], START + 8_580);
        assert!(
            pauses(&node).contains(&254.),
            "the last pause of the wait, from start + 8326"
        );
        let offsets: Vec<u64> = reads.iter().map(|at| at - reads[0]).collect();
        assert_eq!(offsets, [0, 330, 660, 990, 1_320, 1_650, 1_980, 2_310]);
    }

    /// (e8) With share 1000 the job's end, the limit of the secret read and the stored job end do not move: a secret that
    /// stays undetermined is read up to the maker payment's lock time plus 30 days exactly.
    #[test]
    fn e8_the_job_end_is_not_delayed() {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM));
                taker.secret = script(|_, _| Err(undetermined_read()));
            },
            |_| (),
        )
        .with_store();
        node.env.share.store(1000, Ordering::SeqCst);
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(_))));
        assert_eq!(node.clock.now(), JOB_END);
        assert_eq!(node.row().unwrap().job_end, JOB_END);
        let node = node_with(|_| (), |_| ());
        let ctx = ctx_of(&node, LOCK, serde_json::json!({}), timing(1000, MAKER_LOCK, 180, 180));
        assert_eq!(ctx.job_end(), JOB_END);
    }

    /// The wait after a claim with the deadlines of (e6) and share 0: the maker's claim is seen not final from the taker
    /// lock time on (the search at start + 7870) until `seen_until`, the maker payment determined not spent.
    fn after_claim_with_late_deadlines(seen_until: u64) -> Node {
        let node = node();
        block_times(&node, Some(600.), Some(600.));
        *node.maker.claim_lock_time.lock().unwrap() = Box::new(|_, _| Ok(START + 15_600));
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        seen_from_taker_lock(&node, move |now| match now < seen_until {
            true => claimed(MAKERS_CLAIM),
            false => spend(Spend::NotSpent),
        });
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        node
    }

    /// (e9) After a claim, by phase: before the refund deadline the maker's claim is sent again and no refund starts;
    /// once the claim is gone and the maker payment is determined not spent, the refund starts exactly at the refund
    /// deadline (start + 12,000), between two regular rounds (start + 11,770 and start + 12,070).
    #[test]
    fn e9_after_a_claim_the_refund_starts_exactly_at_the_refund_deadline() {
        let node = after_claim_with_late_deadlines(START + 11_000);
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(refunds_sent(&node), [START + 12_000]);
        assert!(searches(&node).contains(&(START + 11_770)));
        // The last claim seen is sent again in the rounds before the refund deadline, also once it is gone.
        let sends = makers_claim_sends(&node);
        assert_eq!(sends.last(), Some(&(START + 11_770)));
        assert!(node.maker.sent().is_empty());
    }

    /// (e9) After a claim, by phase: the maker's claim stays seen and not final between the two deadlines; it is sent
    /// again there and the maker payment is not claimed; the round exactly at the claim deadline (start + 13,800)
    /// claims the maker payment and does not send the maker's claim.
    #[test]
    fn e9_after_a_claim_between_the_deadlines_the_claim_is_sent_and_at_the_claim_deadline_the_maker_payment_claimed() {
        let node = after_claim_with_late_deadlines(u64::MAX);
        node.crash_when(|node| !node.maker.sent().is_empty());
        assert_eq!(node.maker.sent.lock().unwrap()[0].0, START + 13_800);
        let between: Vec<u64> = makers_claim_sends(&node)
            .into_iter()
            .filter(|at| *at >= START + 12_000)
            .collect();
        assert_eq!(between[0], START + 12_000, "a round at the refund deadline");
        assert!(between.iter().all(|at| *at < START + 13_800), "{between:?}");
        assert!(between.len() >= 6);
        assert!(refunds_sent(&node).is_empty());
    }

    /// (e10) After the watcher's own refund (refused, at start + 11,700): before the refund deadline it sends the
    /// maker's claim; from the round exactly at the refund deadline it sends its refund again; exactly at the claim
    /// deadline it claims the maker payment on the maker's claim that is not final, and then follows that claim without
    /// sending its refund again.
    #[test]
    fn e10_after_the_own_refund_the_deadlines_move_from_the_claim_to_the_refund_to_the_claim_of_the_maker_payment() {
        let node = help_node(true);
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| match since_refund(&taker, now) {
            None | Some(0) => spend(Spend::NotSpent),
            Some(_) => claimed(MAKERS_CLAIM),
        });
        *node.taker.finality.lock().unwrap() = Box::new(|now, _| now >= CLAIM_DEADLINE + 600);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let rounds: Vec<u64> = follow_rounds(REFUND_AT)
            .take_while(|at| *at <= CLAIM_DEADLINE)
            .collect();
        let before: Vec<u64> = rounds
            .iter()
            .copied()
            .filter(|at| *at < REFUND_DEADLINE)
            .skip(2)
            .collect();
        let between: Vec<u64> = rounds
            .iter()
            .copied()
            .filter(|at| *at >= REFUND_DEADLINE && *at < CLAIM_DEADLINE)
            .collect();
        assert_eq!(between, [REFUND_DEADLINE, REFUND_DEADLINE + 60, REFUND_DEADLINE + 120]);
        let expected = [
            sends_of(REFUND_TEMPLATE, [REFUND_AT]),
            sends_of(MAKERS_CLAIM, before),
            sends_of(REFUND_TEMPLATE, between),
            // The wait for the claims to be final sends the maker's claim again from its second round on: 60 seconds apart
            // up to the maker payment's lock time, then one search interval later (status note of 2026-12-30).
            sends_of(MAKERS_CLAIM, [
                CLAIM_DEADLINE + 60,
                CLAIM_DEADLINE + 120,
                MAKER_LOCK,
                MAKER_LOCK + 300,
            ]),
        ]
        .concat();
        assert_eq!(taker_sends(&node), expected);
        assert_eq!(*node.maker.sent.lock().unwrap(), [(
            CLAIM_DEADLINE,
            claim_with_secret()
        )]);
    }

    /// (e11) After a refund it did not send, with a maker's claim not final seen at the claim deadline: the round exactly
    /// at the claim deadline claims the maker payment.
    #[test]
    fn e11_after_a_seen_refund_a_claim_not_final_at_the_claim_deadline_leads_to_the_claim_of_the_maker_payment() {
        let node = help_node(false);
        node.taker.never_final.lock().unwrap().push(TAKERS_REFUND.to_vec());
        *node.taker.finality.lock().unwrap() = Box::new(|now, _| now >= CLAIM_DEADLINE + 600);
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
            if now < START + 8_000 {
                spend(Spend::NotSpent)
            } else if now < START + 9_000 {
                refunded(TAKERS_REFUND)
            } else {
                claimed(MAKERS_CLAIM)
            }
        });
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(*node.maker.sent.lock().unwrap(), [(
            CLAIM_DEADLINE,
            claim_with_secret()
        )]);
        let sends = makers_claim_sends(&node);
        assert!(sends.contains(&REFUND_DEADLINE) && sends.contains(&(CLAIM_DEADLINE - 60)));
        assert!(!sends.contains(&CLAIM_DEADLINE));
        assert!(refunds_sent(&node).is_empty());
    }

    /// (e12) Wait-end factor 2.0: the wait for the taker's own claim is cut to the claim deadline, and the wait after a
    /// claim that starts there claims the maker payment in its first round.
    #[test]
    fn e12_a_wait_end_past_the_claim_deadline_is_cut_to_it_and_the_claim_rule_applies_at_once() {
        let node = node_with(
            |taker| taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM)),
            |_| (),
        );
        assert_eq!(wait_end_factor(&node, 2.0), START + 2 * LOCK);
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        node.crash_when(|node| !node.maker.sent().is_empty());
        assert_eq!(node.maker.sent.lock().unwrap()[0].0, CLAIM_DEADLINE);
        assert!(!makers_claim_sends(&node).contains(&CLAIM_DEADLINE));
        assert!(refunds_sent(&node).is_empty());
    }

    /// (e14) With share 1000 and margins of 180 seconds, the rounds that follow the watcher's refund are 330 seconds
    /// apart before the refund deadline and 60 seconds apart from it up to the maker payment's lock time (at least 330
    /// from there on), with a round at each deadline; a round that is undetermined at the claim deadline is followed by
    /// the next one 60 seconds later. With margins of 1800 and 60 seconds, and of 60 seconds on both coins, the rounds
    /// from the refund deadline are 20 seconds apart.
    #[test]
    fn e14_from_the_refund_deadline_the_follow_rounds_come_more_often() {
        for (maker, taker, claim_deadline, refund_deadline, poll) in [
            (60., 60., CLAIM_DEADLINE, REFUND_DEADLINE, 60),
            (600., 20., START + 13_800, START + 13_740, 20),
            (10., 10., START + 15_540, START + 15_480, 20),
        ] {
            let node = node();
            node.env.share.store(1000, Ordering::SeqCst);
            block_times(&node, Some(maker), Some(taker));
            let taker_coin = node.taker.clone();
            *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
                if taker_coin.sent().is_empty() {
                    spend(Spend::NotSpent)
                } else if now < claim_deadline + 100 {
                    spend(Spend::Undetermined(undetermined_read()))
                } else {
                    refunded(REFUND_TEMPLATE)
                }
            });
            assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
            let refund_at = START + 12_090;
            assert_eq!(refunds_sent(&node), [refund_at], "margins {maker} {taker}");
            let follow: Vec<u64> = searches(&node).into_iter().filter(|at| *at >= refund_at).collect();
            let mut before: Vec<u64> = follow.iter().copied().filter(|at| *at < refund_deadline).collect();
            before.dedup();
            assert!(before.windows(2).all(|pair| pair[1] - pair[0] == 330), "{before:?}");
            // The short pause ends at the maker payment's lock time (status note of 2026-12-30).
            let from: Vec<u64> = follow
                .iter()
                .copied()
                .filter(|at| *at >= refund_deadline && *at <= MAKER_LOCK)
                .collect();
            let after_lock = from_lock(follow.clone());
            assert!(gaps(&after_lock).iter().all(|gap| *gap >= 330), "{after_lock:?}");
            assert_eq!(from[0], refund_deadline, "a round at the refund deadline");
            assert!(from.contains(&claim_deadline), "a round at the claim deadline");
            assert!(
                from.contains(&(claim_deadline + poll)),
                "the next round after an undetermined one"
            );
            assert!(from.windows(2).all(|pair| pair[1] - pair[0] <= poll), "{from:?}");
        }
        assert_eq!(timing(0, 0, 1, 2).deadline_poll_secs(), 1., "at least 1 second");
        assert_eq!(timing(1000, 0, 60, 60).deadline_poll_secs(), 20., "not delayed");
        assert_eq!(timing(0, 0, 1800, 60).deadline_poll_secs(), 20., "the smaller margin");
    }

    /// (e15) Refund start factor 1.96 is cut to the refund deadline (start + 15,240) with a warning: the round of the
    /// wait for a spend at the refund deadline reads undetermined, and the next round, 60 seconds later, starts the
    /// refund.
    #[test]
    fn e15_from_the_refund_deadline_the_spend_wait_rounds_come_more_often() {
        let node = node();
        *node.env.conf.lock().unwrap() = serde_json::json!({"watcher_conf": {"refund_start_factor": 1.96}});
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
            if !taker.sent().is_empty() {
                refunded(REFUND_TEMPLATE)
            } else if now == REFUND_DEADLINE {
                spend(Spend::Undetermined(undetermined_read()))
            } else {
                spend(Spend::NotSpent)
            }
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let searches = searches(&node);
        assert!(searches.contains(&(START + 70 + 300 * 50)));
        assert!(searches.contains(&REFUND_DEADLINE));
        assert_eq!(refunds_sent(&node), [REFUND_DEADLINE + 60]);
        let ctx_node = node_with(|_| (), |_| ());
        let ctx = ctx_of(
            &ctx_node,
            LOCK,
            serde_json::json!({"watcher_conf": {"refund_start_factor": 1.96}}),
            timing(0, MAKER_LOCK, 180, 180),
        );
        assert_eq!(ctx.refund_start_time(), REFUND_DEADLINE);
        assert_eq!(ctx.timing_warnings().len(), 1);
    }

    /// The form entered with the maker payment refunded keeps its rules before the refund deadline: a job that has acted
    /// starts its refund at once, and one that has not at the refund start, both before the refund deadline.
    #[test]
    fn the_marked_wait_applies_its_refund_rules_before_the_refund_deadline() {
        let node = node_with(
            |_| (),
            |maker| {
                maker.maker_search = script(|now, _| match now >= START + 9_000 {
                    true => refunded(MAKERS_REFUND),
                    false => spend(Spend::NotSpent),
                })
            },
        );
        node.maker.never_final.lock().unwrap().push(claim_with_secret());
        let taker = node.taker.clone();
        *node.taker.finality.lock().unwrap() = Box::new(move |now, _| {
            now == CLAIM_AT
                || taker
                    .sent
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(at, tx)| tx == REFUND_TEMPLATE && *at < now)
        });
        seen_from_taker_lock(&node, |_| claimed(MAKERS_CLAIM));
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let refunds = refunds_sent(&node);
        assert_eq!(refunds.len(), 1);
        assert!(
            refunds[0] < start_plus_factor(START, REFUND_START_FACTOR, LOCK),
            "at once: {refunds:?}"
        );
        assert!(refunds[0] < REFUND_DEADLINE);
    }

    /// (e16) The wait for the taker's own claim ends, with its delay, before the taker lock time (factor 0.5, share
    /// 1000: start + 0.55 × lock): a maker's claim that is not final there leads to the claim of the maker payment at
    /// that moment, without the wait after a claim. Factor 1.0 (the end at the taker lock time) and factor 0.95 at share
    /// 1000 (the delayed end start + 1.045 × lock, after the taker lock time although the factor is below 1) go to the
    /// wait after a claim: no claim of the maker payment at the wait end, the maker's claim sent from the second round
    /// of that wait, and the claim of the maker payment once the maker's claim is final.
    #[test]
    fn e16_a_wait_end_before_the_taker_lock_time_claims_at_once_on_a_claim_not_final() {
        let node_for = |factor: f64, share: u16, final_from: u64| {
            let node = node_with(
                |taker| taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM)),
                |_| (),
            );
            node.env.share.store(share, Ordering::SeqCst);
            wait_end_factor(&node, factor);
            *node.taker.finality.lock().unwrap() = Box::new(move |now, _| now >= final_from);
            maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
            node
        };

        let wait_end = delayed_end(START, factor_secs(0.5, LOCK), 1000);
        assert_eq!(wait_end, START + LOCK * 55 / 100);
        let node = node_for(0.5, 1000, wait_end + 900);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(
            node.maker.sent.lock().unwrap()[0],
            (wait_end, claim_with_secret()),
            "at the wait end, the maker's claim not final"
        );
        assert!(refunds_sent(&node).is_empty());

        for (factor, share, pause) in [(1.0, 0u16, 300), (0.95, 1000, 330)] {
            let wait_end = delayed_end(START, factor_secs(factor, LOCK), share);
            assert!(wait_end >= TAKER_LOCK, "factor {factor}");
            let final_from = wait_end + 1_000;
            let node = node_for(factor, share, final_from);
            assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher), "factor {factor}");
            let claims = node.maker.sent.lock().unwrap().clone();
            assert!(
                claims.iter().all(|(at, _)| *at >= final_from),
                "factor {factor}: {claims:?}"
            );
            let sends_in_follow: Vec<u64> = makers_claim_sends(&node)
                .into_iter()
                .filter(|at| *at >= wait_end && *at < final_from)
                .collect();
            assert_eq!(
                sends_in_follow,
                [wait_end + pause, wait_end + 2 * pause, wait_end + 3 * pause],
                "factor {factor}: the wait after a claim"
            );
        }
        assert!(
            factor_secs(0.95, LOCK) < LOCK,
            "the undelayed end of factor 0.95 is before the taker lock time"
        );
    }

    /// (Item 9) A maker payment whose lock time is later than the taker lock time plus the lock duration (start + 2 ×
    /// lock + 600, the upper bound of the window): a secret that stays undetermined keeps the job running past the taker lock time plus 30 days, up to the
    /// maker payment's lock time plus 30 days, the stored end.
    #[test]
    fn the_job_end_follows_the_maker_payments_lock_time() {
        // The latest lock time the window takes (item 11): start + 2 × lock + the start-skew allowance.
        let maker_lock = START + 2 * LOCK + MAX_START_SKEW_SECS;
        let read_at = Arc::new(Mutex::new(Vec::new()));
        let reads = read_at.clone();
        let node = node_with(
            |taker| {
                taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM));
                taker.secret = script(move |now, _| {
                    reads.lock().unwrap().push(now);
                    Err(undetermined_read())
                });
            },
            |maker| maker.claim_lock_time = script(move |_, _| Ok(maker_lock)),
        )
        .with_store();
        assert!(matches!(node.run(), Some(WatcherResult::StoppedOnError(_))));
        assert_eq!(node.clock.now(), maker_lock + REOPEN_LOOKBACK_SECS);
        assert_eq!(node.row().unwrap().job_end, maker_lock + REOPEN_LOOKBACK_SECS);
        let reads = read_at.lock().unwrap().clone();
        assert!(
            reads.iter().any(|at| *at > TAKER_LOCK + REOPEN_LOOKBACK_SECS),
            "still running past the taker lock time plus 30 days"
        );
        assert!(reads.iter().all(|at| *at <= maker_lock + REOPEN_LOOKBACK_SECS));
    }

    /// (Item 9) A row stored with the earlier end (the taker lock time plus 30 days) resumes after that end and ends at
    /// the maker payment's lock time plus 30 days.
    #[test]
    fn a_row_stored_with_the_earlier_end_resumes_and_ends_at_the_new_one() {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM));
                taker.secret = script(|_, _| Err(undetermined_read()));
            },
            |_| (),
        )
        .with_store();
        node.crash_when(passed_check(StoredCheck::Payment));
        node.store()
            .update(&job_key(), |row| {
                row.job_end = TAKER_LOCK + REOPEN_LOOKBACK_SECS;
                row.delay_share = None;
            })
            .unwrap();
        node.clock.set(TAKER_LOCK + REOPEN_LOOKBACK_SECS + 1);
        let restarted = node.restarted();
        let result = restarted.resume_one();
        assert!(matches!(result, Some(WatcherResult::StoppedOnError(_))), "{result:?}");
        assert_eq!(node.clock.now(), JOB_END);
        assert_eq!(node.row().unwrap().job_end, JOB_END, "the new end is stored (item 12)");
    }

    /// The maker payment reads `look(now)` from the refund deadline on until the watcher claims it, then that claim.
    fn maker_look_from_the_refund_deadline(
        node: &Node,
        look: fn(u64) -> Result<SpendSearch, String>,
    ) -> Arc<Mutex<Vec<u64>>> {
        let looks = Arc::new(Mutex::new(Vec::new()));
        let (maker, at) = (node.maker.clone(), looks.clone());
        *node.maker.maker_search.lock().unwrap() = Box::new(move |now, _| {
            at.lock().unwrap().push(now);
            match (maker.sent.lock().unwrap().is_empty(), now >= REFUND_DEADLINE) {
                (false, _) => claimed(&claim_with_secret()),
                (true, true) => look(now),
                (true, false) => spend(Spend::NotSpent),
            }
        });
        looks
    }

    /// (e17) After the watcher's own refund (refused), the maker's claim seen not final from round 1: before the refund
    /// deadline the claim is sent again and the maker payment is not looked at; from the refund deadline on, a round
    /// that would send the refund again looks at the maker payment first. Claimed: the refund is not sent again and the
    /// job follows that claim, which ends claimed by the taker. Not spent: the refund is sent again. Not determined: the
    /// claim is sent again, not the refund.
    #[test]
    fn e17_after_the_own_refund_a_resend_from_the_refund_deadline_looks_at_the_maker_payment_first() {
        let claim_seen = |node: &Node| {
            follow_after_refund(node, |k| match k {
                0 => spend(Spend::NotSpent),
                _ => claimed(MAKERS_CLAIM),
            })
        };

        let node = help_node(true);
        claim_seen(&node);
        *node.taker.finality.lock().unwrap() = Box::new(|now, _| now >= REFUND_DEADLINE + 300);
        let looks = maker_look_from_the_refund_deadline(&node, |_| claimed(TAKERS_CLAIM));
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByTaker));
        assert_eq!(
            refunds_sent(&node),
            [REFUND_AT],
            "no resend after the look found the maker payment claimed"
        );
        assert!(node.maker.sent().is_empty());
        let looks = looks.lock().unwrap().clone();
        assert!(
            looks.iter().all(|at| *at >= REFUND_DEADLINE),
            "no look before the refund deadline: {looks:?}"
        );
        assert_eq!(looks[0], REFUND_DEADLINE);

        let node = help_node(true);
        claim_seen(&node);
        claim_final_from_round(&node, 14);
        let looks = maker_look_from_the_refund_deadline(&node, |_| spend(Spend::NotSpent));
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let expected = [
            sends_of(REFUND_TEMPLATE, [REFUND_AT]),
            sends_of(MAKERS_CLAIM, (2..=11).map(round)),
            sends_of(REFUND_TEMPLATE, [round(12), round(13)]),
        ]
        .concat();
        assert_eq!(taker_sends(&node), expected);
        let looks = looks.lock().unwrap().clone();
        assert!(looks.contains(&round(12)) && looks.contains(&round(13)), "{looks:?}");

        let node = help_node(true);
        claim_seen(&node);
        claim_final_from_round(&node, 14);
        maker_look_from_the_refund_deadline(&node, |_| spend(Spend::Undetermined(undetermined_read())));
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let expected = [
            sends_of(REFUND_TEMPLATE, [REFUND_AT]),
            sends_of(MAKERS_CLAIM, (2..=13).map(round)),
        ]
        .concat();
        assert_eq!(taker_sends(&node), expected);
        assert_eq!(*node.maker.sent.lock().unwrap(), [(round(14), claim_with_secret())]);
    }

    /// (e18) After a refund it did not send, replaced by the maker's claim, which then disappears: the round at the
    /// refund deadline would start the refund; it looks at the maker payment first, finds it claimed, and follows that
    /// claim: no refund starts, the maker's claim is sent again while it is not final, and the job ends claimed by the
    /// taker. With the maker payment not spent the refund starts there, as (t7) shows.
    #[test]
    fn e18_after_a_seen_refund_a_refund_start_from_the_refund_deadline_looks_at_the_maker_payment_first() {
        let node = help_node(false);
        node.taker.never_final.lock().unwrap().push(TAKERS_REFUND.to_vec());
        *node.taker.finality.lock().unwrap() = Box::new(|now, _| now >= REFUND_DEADLINE + 500);
        *node.taker.taker_search.lock().unwrap() = Box::new(|now, _| {
            if now < START + 8_000 {
                spend(Spend::NotSpent)
            } else if now < START + 9_000 {
                refunded(TAKERS_REFUND)
            } else if !(START + 10_000..REFUND_DEADLINE + 500).contains(&now) {
                // The maker's claim drops out and is seen again once it is final: a claim that reads not spent is not
                // known final (status note of 2027-01-01).
                claimed(MAKERS_CLAIM)
            } else {
                spend(Spend::NotSpent)
            }
        });
        let looks = maker_look_from_the_refund_deadline(&node, |_| claimed(TAKERS_CLAIM));
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByTaker));
        assert!(refunds_sent(&node).is_empty(), "no refund starts");
        assert!(node.env.published().is_empty());
        // The round at the refund deadline hands over without a send; the wait for the claim's finality then sends
        // the maker's claim again while it is not final (status note of 2026-12-26).
        let sends = makers_claim_sends(&node);
        assert!(!sends.contains(&REFUND_DEADLINE), "{sends:?}");
        assert!(sends.iter().any(|at| *at > REFUND_DEADLINE), "{sends:?}");
        assert!(sends.iter().all(|at| *at < REFUND_DEADLINE + 500), "{sends:?}");
        assert_eq!(looks.lock().unwrap()[0], REFUND_DEADLINE);
    }

    /// (Item 11) The window of the maker payment's lock time: from the taker lock time up to start + 2 × lock + the
    /// start-skew allowance, both included. Just outside either bound, a new job stops with the error outcome before
    /// the fee check, with no row, and a resumed job is ended with the error outcome and does not run; the text names
    /// the values. Exactly on either bound, the job starts and resumes.
    #[test]
    fn the_maker_lock_time_is_accepted_only_within_its_window() {
        let upper = START + 2 * LOCK + MAX_START_SKEW_SECS;
        assert_eq!(maker_lock_time_window(&payload()), (TAKER_LOCK, upper));
        for lock_time in [TAKER_LOCK - 1, upper + 1] {
            let node = node().with_store();
            *node.maker.claim_lock_time.lock().unwrap() = Box::new(move |_, _| Ok(lock_time));
            let result = node.run();
            assert!(
                matches!(&result, Some(WatcherResult::StoppedOnError(text))
                    if text.contains("outside the expected window")
                        && text.contains(&lock_time.to_string())
                        && text.contains(&TAKER_LOCK.to_string())
                        && text.contains(&upper.to_string())),
                "{result:?}"
            );
            assert_eq!(node.taker.fee_calls.load(Ordering::SeqCst), 0, "before the fee check");
            assert!(node.row().is_none(), "no row");
            assert!(node.taker.sent().is_empty() && node.maker.sent().is_empty());

            let node = refund_scenario();
            node.crash_when(passed_check(StoredCheck::Payment));
            *node.maker.claim_lock_time.lock().unwrap() = Box::new(move |_, _| Ok(lock_time));
            assert!(
                node.restarted().resume().is_empty(),
                "lock time {lock_time}: the job does not run"
            );
            assert_eq!(
                node.row().unwrap().ended.map(|(_, outcome)| outcome),
                Some(StoredOutcome::StoppedOnError)
            );
            assert!(node.taker.sent().is_empty());
        }
        for lock_time in [TAKER_LOCK, upper] {
            let node = refund_scenario();
            *node.maker.claim_lock_time.lock().unwrap() = Box::new(move |_, _| Ok(lock_time));
            node.crash_when(passed_check(StoredCheck::Payment));
            assert_eq!(node.row().unwrap().job_end, lock_time + REOPEN_LOOKBACK_SECS);
            assert_eq!(
                node.restarted().resume().len(),
                1,
                "lock time {lock_time}: the job resumes"
            );
        }
    }

    /// (Item 12) A row stored with the earlier end (the taker lock time plus 30 days), in the node's file: when it
    /// resumes, its stored end becomes the maker payment's lock time plus 30 days before the job runs a round, and the
    /// `watcher::jobs` listing shows that end; the job then ends there.
    #[test]
    fn a_resumed_old_row_gets_the_new_end_stored_and_listed() {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|_, _| claimed(MAKERS_CLAIM));
                taker.secret = script(|_, _| Err(undetermined_read()));
            },
            |_| (),
        )
        .with_store();
        node.crash_when(passed_check(StoredCheck::Payment));
        let mut old = node.row().unwrap();
        old.job_end = TAKER_LOCK + REOPEN_LOOKBACK_SECS;
        old.delay_share = None;
        let dir = TestWalletDir::new("old-row-end");
        let file: Arc<dyn WatcherStore> = Arc::new(open_store(dir.path()).unwrap());
        file.insert(&old).unwrap();
        *node.env.file_store.lock().unwrap() = Some(file.clone());
        let listed_end = || {
            let request = serde_json::from_value(serde_json::json!({})).unwrap();
            let response = list_watcher_jobs(dir.path(), request, |_| ()).unwrap();
            let response = serde_json::to_value(response).unwrap();
            assert_eq!(response["jobs"].as_array().unwrap().len(), 1);
            response["jobs"][0]["job_end"].as_u64().unwrap()
        };
        let stored_end = || match file.not_ended().unwrap().as_slice() {
            [Ok(row)] => Some(row.job_end),
            _ => None,
        };
        assert_eq!(listed_end(), TAKER_LOCK + REOPEN_LOOKBACK_SECS);

        node.clock.set(TAKER_LOCK + REOPEN_LOOKBACK_SECS + 1);
        let restarted = node.restarted();
        let mut resumed = restarted.resume();
        assert_eq!(resumed.len(), 1, "the old row resumes");
        assert_eq!(stored_end(), Some(JOB_END), "stored at the resume, before the job runs");
        assert_eq!(listed_end(), JOB_END);
        let result = block_on(resumed.remove(0));
        assert!(matches!(result, Some(WatcherResult::StoppedOnError(_))), "{result:?}");
        assert_eq!(node.clock.now(), JOB_END);
        assert_eq!(listed_end(), JOB_END, "the ended job is listed with the same end");
    }

    /// The taker payment's search of (t7): the taker's refund seen, then replaced by the maker's claim, which then
    /// disappears; the watcher's own refund is found once it was sent. Neither the taker's refund nor the maker's claim
    /// becomes final.
    fn seen_refund_then_claim_gone(node: &Node) {
        node.taker.never_final.lock().unwrap().push(TAKERS_REFUND.to_vec());
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
            if now < START + 8_000 {
                spend(Spend::NotSpent)
            } else if now < START + 9_000 {
                refunded(TAKERS_REFUND)
            } else if now < START + 10_000 {
                claimed(MAKERS_CLAIM)
            } else if taker.sent().contains(&REFUND_TEMPLATE.to_vec()) {
                refunded(REFUND_TEMPLATE)
            } else {
                spend(Spend::NotSpent)
            }
        });
    }

    /// (Item 13) After a seen refund, the maker's claim seen and gone: the round at the refund deadline that would start
    /// the refund looks at the maker payment first. Not spent: the refund starts in that round. Not determined at the
    /// refund deadline and not spent from the next round on: that round starts no refund and sends nothing, and the
    /// refund starts one round (60 seconds) later.
    #[test]
    fn after_a_seen_refund_a_look_not_spent_starts_the_refund_and_one_not_determined_holds_it_for_the_round() {
        let node = help_node(false);
        seen_refund_then_claim_gone(&node);
        let looks = maker_look_from_the_refund_deadline(&node, |_| spend(Spend::NotSpent));
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(refunds_sent(&node), [REFUND_DEADLINE]);
        assert_eq!(looks.lock().unwrap()[0], REFUND_DEADLINE);
        let sends = makers_claim_sends(&node);
        assert!(
            !sends.is_empty() && sends.iter().all(|at| *at < REFUND_DEADLINE),
            "{sends:?}"
        );

        let node = help_node(false);
        seen_refund_then_claim_gone(&node);
        let looks = maker_look_from_the_refund_deadline(&node, |now| match now > REFUND_DEADLINE {
            true => spend(Spend::NotSpent),
            false => spend(Spend::Undetermined(undetermined_read())),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(refunds_sent(&node), [REFUND_DEADLINE + 60]);
        let looks = looks.lock().unwrap().clone();
        assert_eq!(looks[0], REFUND_DEADLINE);
        assert!(looks.contains(&(REFUND_DEADLINE + 60)), "{looks:?}");
        let sends = makers_claim_sends(&node);
        assert!(
            sends.iter().all(|at| *at < REFUND_DEADLINE),
            "no send in the held round: {sends:?}"
        );
    }

    /// (Item 15) After the watcher's own refund (refused), the maker's claim seen not final from round 1: the look at the
    /// maker payment at the refund deadline is refused by the maker coin. The job stops with the error outcome in that
    /// round, which sends neither the refund nor the claim.
    #[test]
    fn after_the_own_refund_a_refused_look_stops_the_job() {
        let node = help_node(true);
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        follow_after_refund(&node, |k| match k {
            0 => spend(Spend::NotSpent),
            _ => claimed(MAKERS_CLAIM),
        });
        let looks =
            maker_look_from_the_refund_deadline(&node, |_| spend(Spend::Refused("the client is shut down".to_owned())));
        let result = node.run();
        assert!(
            matches!(&result, Some(WatcherResult::StoppedOnError(text)) if text.contains("refused")),
            "{result:?}"
        );
        assert_eq!(node.clock.now(), REFUND_DEADLINE);
        assert_eq!(*looks.lock().unwrap(), [REFUND_DEADLINE]);
        assert_eq!(refunds_sent(&node), [REFUND_AT], "no resend of the refund");
        let sends = makers_claim_sends(&node);
        assert!(
            !sends.is_empty() && sends.iter().all(|at| *at < REFUND_DEADLINE),
            "{sends:?}"
        );
        assert!(node.maker.sent().is_empty());
    }

    /// (Item 15) After a seen refund, the maker's claim seen and gone: the look at the maker payment at the refund
    /// deadline is refused by the maker coin. The job stops with the error outcome in that round, which starts no refund
    /// and sends no claim.
    #[test]
    fn after_a_seen_refund_a_refused_look_stops_the_job() {
        let node = help_node(false);
        seen_refund_then_claim_gone(&node);
        let looks =
            maker_look_from_the_refund_deadline(&node, |_| spend(Spend::Refused("the client is shut down".to_owned())));
        let result = node.run();
        assert!(
            matches!(&result, Some(WatcherResult::StoppedOnError(text)) if text.contains("refused")),
            "{result:?}"
        );
        assert_eq!(node.clock.now(), REFUND_DEADLINE);
        assert_eq!(*looks.lock().unwrap(), [REFUND_DEADLINE]);
        assert!(refunds_sent(&node).is_empty(), "no refund starts");
        let sends = makers_claim_sends(&node);
        assert!(
            !sends.is_empty() && sends.iter().all(|at| *at < REFUND_DEADLINE),
            "{sends:?}"
        );
        assert!(node.env.published().is_empty() && node.maker.sent().is_empty());
    }

    // ── A refund gate that stalls while the maker's claim appears ──

    /// The taker coin's chain time stalls before the taker lock time: its refundability check answers "wait 600
    /// seconds" until an hour past the maker payment's lock time, then "can refund now".
    const STALLED_GATE_OPENS: u64 = MAKER_LOCK + 3_600;
    /// The maker's claim of the taker payment reads from this moment on, after the job entered the refund gate at the
    /// refund start (start + 1.5 × lock = start + 11,700).
    const STALLED_CLAIM_FROM: u64 = START + 12_000;
    /// The maker's claim of the taker payment answers final only after the claim deadline, so that the claim rule
    /// from the claim deadline on decides, and a job that claims the maker payment can still end with its outcome.
    const STALLED_CLAIM_FINAL_FROM: u64 = CLAIM_DEADLINE + 600;

    /// A node whose taker coin's refund gate stalls (it notes the moment of each call) and whose maker coin is healthy:
    /// the maker payment reads not spent until the watcher claims it, then claimed by that claim, final. The search of
    /// the taker payment answers `before(now)` before [`STALLED_CLAIM_FROM`] and the maker's claim from then on.
    fn stalled_gate_node(before: impl Fn(u64) -> Result<SpendSearch, String> + Send + 'static) -> (Node, Moments) {
        let gate_calls = Arc::new(Mutex::new(Vec::new()));
        let calls = gate_calls.clone();
        let node = node_with(
            move |taker| {
                taker.can_refund = script(move |now, _| {
                    calls.lock().unwrap().push(now);
                    match now < STALLED_GATE_OPENS {
                        true => Ok(CanRefundHtlc::HaveToWait(600)),
                        false => Ok(CanRefundHtlc::CanRefundNow),
                    }
                });
                taker.finality = script(|now, _| now >= STALLED_CLAIM_FINAL_FROM);
                taker.taker_search = script(move |now, _| match now < STALLED_CLAIM_FROM {
                    true => before(now),
                    false => claimed(MAKERS_CLAIM),
                });
            },
            |_| (),
        );
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        (node, gate_calls)
    }

    /// What a run of [`stalled_gate_node`] did, in seconds from [`START`], for the messages of the assertions.
    fn stalled_gate_record(node: &Node, gate_calls: &[u64], result: &Option<WatcherResult>) -> String {
        let rel = |at: u64| at - START;
        let sends = |coin: &TestCoin| -> Vec<(u64, String)> {
            coin.sent
                .lock()
                .unwrap()
                .iter()
                .map(|(at, tx)| (rel(*at), String::from_utf8_lossy(tx).into_owned()))
                .collect()
        };
        let searches = searches(node);
        let first_claim_read = searches.iter().copied().find(|at| *at >= STALLED_CLAIM_FROM).map(rel);
        let last_search_before = searches.iter().copied().rfind(|at| *at < STALLED_CLAIM_FROM).map(rel);
        format!(
            "outcome {result:?}; maker-coin sends {:?}; taker-coin sends {:?}; refund-gate calls {} from {:?} to {:?}; \
             last search before the claim reads at {:?}, first search that reads the claim at {:?}; deadlines: refund \
             {}, claim {}, maker lock {}",
            sends(&node.maker),
            sends(&node.taker),
            gate_calls.len(),
            gate_calls.first().copied().map(rel),
            gate_calls.last().copied().map(rel),
            last_search_before,
            first_claim_read,
            rel(REFUND_DEADLINE),
            rel(CLAIM_DEADLINE),
            rel(MAKER_LOCK),
        )
    }

    /// The outcome the rules want when the maker's claim appears while the job waits in a stalled refund gate: the
    /// watcher claims the maker payment by the claim deadline (from the claim deadline on, a maker's claim that is
    /// seen and not final leads to the claim of the maker payment), sends no refund of the taker payment before the
    /// maker payment's lock time, and the job ends claimed by the watcher.
    fn assert_stalled_gate_claims_by_the_claim_deadline(
        node: &Node,
        gate_calls: &[u64],
        result: &Option<WatcherResult>,
    ) {
        let record = stalled_gate_record(node, gate_calls, result);
        let claims = node.maker.sent.lock().unwrap().clone();
        assert!(
            claims
                .first()
                .is_some_and(|(at, tx)| *at <= CLAIM_DEADLINE && *tx == claim_with_secret()),
            "the watcher's claim of the maker payment is sent by the claim deadline: {record}"
        );
        assert!(
            refunds_sent(node).iter().all(|at| *at >= MAKER_LOCK),
            "no refund of the taker payment before the maker payment's lock time: {record}"
        );
        assert_eq!(*result, Some(WatcherResult::ClaimedByWatcher), "{record}");
        // Exactly: the refund wait finds the claim in its second round and hands over to the wait after a claim, which
        // claims the maker payment exactly at the claim deadline; no refund is sent at all.
        assert_eq!(claims, [(CLAIM_DEADLINE, claim_with_secret())], "{record}");
        assert!(refunds_sent(node).is_empty(), "{record}");
    }

    /// (1e, scenario A) Entered from the wait for a spend of the taker payment: the taker payment reads not spent until
    /// the refund start, the job enters the refund gate there, the gate answers "wait" past the maker payment's lock
    /// time, and the maker's claim of the taker payment reads from start + 12,000 on, not final until after the claim
    /// deadline.
    #[test]
    fn stalled_gate_a_makers_claim_seen_from_the_wait_for_a_spend_is_claimed_for_by_the_claim_deadline() {
        let (node, gate_calls) = stalled_gate_node(|_| spend(Spend::NotSpent));
        let result = node.run();
        let gate_calls = gate_calls.lock().unwrap().clone();
        // The scenario: the job is in the refund gate from the refund start, before the claim reads.
        assert_eq!(
            gate_calls.first().copied(),
            Some(REFUND_AT),
            "{}",
            stalled_gate_record(&node, &gate_calls, &result)
        );
        assert_stalled_gate_claims_by_the_claim_deadline(&node, &gate_calls, &result);
        // The gate is asked once, in the first round; the round one search interval later finds the claim.
        assert_eq!(gate_calls, [REFUND_AT]);
    }

    /// (1e, scenario B) Entered from the wait that follows the taker payment after a refund that the watcher did not
    /// send: the taker's refund reads from start + 8,000 to start + 9,000 (never final), then the output reads not
    /// spent, the refund may start, and the job enters the refund gate; the rest as in scenario A.
    #[test]
    fn stalled_gate_a_makers_claim_seen_after_a_seen_refund_is_claimed_for_by_the_claim_deadline() {
        let (node, gate_calls) = stalled_gate_node(|now| {
            if (START + 8_000..START + 9_000).contains(&now) {
                refunded(TAKERS_REFUND)
            } else {
                spend(Spend::NotSpent)
            }
        });
        node.taker.never_final.lock().unwrap().push(TAKERS_REFUND.to_vec());
        let result = node.run();
        let gate_calls = gate_calls.lock().unwrap().clone();
        let record = stalled_gate_record(&node, &gate_calls, &result);
        // The scenario: the taker's refund was seen, and the job is in the refund gate from the refund start on, before
        // the claim reads.
        let searches = searches(&node);
        assert!(
            searches.iter().any(|at| (START + 8_000..START + 9_000).contains(at)),
            "{record}"
        );
        assert!(
            gate_calls
                .first()
                .is_some_and(|at| (REFUND_AT..STALLED_CLAIM_FROM).contains(at)),
            "{record}"
        );
        assert_stalled_gate_claims_by_the_claim_deadline(&node, &gate_calls, &result);
        // The wait after the seen refund comes to the refund wait in its round at start + 11,770; the gate is asked
        // there once, and the round one search interval later finds the claim.
        assert_eq!(gate_calls, [START + 11_770]);
    }

    // ── The refund wait keeps searching the taker payment (status note of 2026-12-29) ──

    /// The moments of a scripted coin's calls, as a test notes them.
    type Moments = Arc<Mutex<Vec<u64>>>;

    /// Scripts the taker coin's refundability check with `answer(now)` and notes the moment of each call.
    fn record_gate(node: &Node, answer: impl Fn(u64) -> Result<CanRefundHtlc, String> + Send + 'static) -> Moments {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let noted = calls.clone();
        *node.taker.can_refund.lock().unwrap() = Box::new(move |now, _| {
            noted.lock().unwrap().push(now);
            answer(now)
        });
        calls
    }

    /// The gate of [`stalled_gate_node`]: "wait 600 seconds" until [`STALLED_GATE_OPENS`], then "can refund now".
    fn stalled_gate(now: u64) -> Result<CanRefundHtlc, String> {
        match now < STALLED_GATE_OPENS {
            true => Ok(CanRefundHtlc::HaveToWait(600)),
            false => Ok(CanRefundHtlc::CanRefundNow),
        }
    }

    /// (t1) A final maker's claim found while the gate answers "wait": the round that finds it claims the maker
    /// payment, and the job ends claimed by the watcher without a refund.
    #[test]
    fn t1_a_final_makers_claim_found_in_the_refund_wait_leads_to_the_claim_in_that_round() {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|now, _| match now < STALLED_CLAIM_FROM {
                    true => spend(Spend::NotSpent),
                    false => claimed(MAKERS_CLAIM),
                })
            },
            |_| (),
        );
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        let gate_calls = record_gate(&node, stalled_gate);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(*node.maker.sent.lock().unwrap(), [(
            STALLED_CLAIM_FROM,
            claim_with_secret()
        )]);
        assert_eq!(*gate_calls.lock().unwrap(), [REFUND_AT]);
        assert!(refunds_sent(&node).is_empty());
    }

    /// (t2) The gate lets the refund go from just after the refund start, while the search of the taker payment has no
    /// determined answer in three rounds (undetermined, failed, not readable yet): those rounds send no refund and do
    /// not ask the gate; the refund goes in the first round with a determined "not spent".
    #[test]
    fn t2_a_round_without_a_determined_search_sends_no_refund_and_does_not_ask_the_gate() {
        let node = node();
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
            if taker.sent().contains(&REFUND_TEMPLATE.to_vec()) {
                return refunded(REFUND_TEMPLATE);
            }
            match now.saturating_sub(REFUND_AT) {
                300 => spend(Spend::Undetermined(undetermined_read())),
                600 => Err("the node did not answer".to_owned()),
                900 => spend(Spend::NotYet("the spend is not indexed yet".to_owned())),
                _ => spend(Spend::NotSpent),
            }
        });
        let gate_calls = record_gate(&node, |now| match now <= REFUND_AT {
            true => Ok(CanRefundHtlc::HaveToWait(600)),
            false => Ok(CanRefundHtlc::CanRefundNow),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        assert_eq!(*gate_calls.lock().unwrap(), [REFUND_AT, REFUND_AT + 1_200]);
        assert_eq!(refunds_sent(&node), [REFUND_AT + 1_200]);
        let searches = searches(&node);
        for round in [300, 600, 900, 1_200] {
            assert!(searches.contains(&(REFUND_AT + round)), "{searches:?}");
        }
    }

    /// The wait after a claim entered at [`CLAIM_AT`] finds the maker payment refunded (the maker's refund, final) from
    /// the refund deadline on, with the refund start cut to the refund deadline, so it comes to the refund wait there
    /// with the maker payment refunded; the looks at the maker payment are noted.
    fn maker_refunded_entry_node(gate: fn(u64) -> Result<CanRefundHtlc, String>) -> (Node, Moments, Moments) {
        let looks = Arc::new(Mutex::new(Vec::new()));
        let at = looks.clone();
        let node = node_with(
            |_| (),
            move |maker| {
                maker.maker_search = script(move |now, _| {
                    at.lock().unwrap().push(now);
                    match now >= REFUND_DEADLINE {
                        true => refunded(MAKERS_REFUND),
                        false => spend(Spend::NotSpent),
                    }
                })
            },
        );
        late_refund_start(&node);
        seen_from_taker_lock(&node, |_| claimed(MAKERS_CLAIM));
        let gate_calls = record_gate(&node, gate);
        (node, gate_calls, looks)
    }

    /// (t3) The refund wait entered with the maker payment refunded, the maker's claim of the taker payment seen and
    /// not final: the claim does not hold the refund, is never sent again in the refund wait and does not lead back to
    /// the wait after a claim (no further look at the maker payment); the refund is sent once the gate opens. A second
    /// case: the claim becomes final while the job waits, and the job stops with the error outcome.
    #[test]
    fn t3_with_the_maker_payment_refunded_a_claim_not_final_does_not_hold_the_refund_and_a_final_one_stops() {
        let opens = REFUND_DEADLINE + 1_000;
        let gate = |now: u64| match now < REFUND_DEADLINE + 1_000 {
            true => Ok(CanRefundHtlc::HaveToWait(600)),
            false => Ok(CanRefundHtlc::CanRefundNow),
        };
        let (node, gate_calls, looks) = maker_refunded_entry_node(gate);
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        // The rounds from the refund deadline come 60 seconds apart up to the maker payment's lock time, then one search
        // interval apart while the maker's claim is open (status note of 2026-12-30); the first at or after the gate's
        // opening sends.
        let refund_at = MAKER_LOCK + 900;
        assert!(refund_at >= opens && refund_at - 300 < opens);
        assert_eq!(refunds_sent(&node), [refund_at]);
        let gate_calls = gate_calls.lock().unwrap().clone();
        assert_eq!(gate_calls.first(), Some(&REFUND_DEADLINE));
        assert_eq!(gate_calls.len(), 10, "{gate_calls:?}");
        assert!(node.maker.sent().is_empty(), "nothing is claimed");
        assert!(
            makers_claim_sends(&node).iter().all(|at| *at < REFUND_DEADLINE),
            "the maker's claim is not sent again in the refund wait"
        );
        let looks = looks.lock().unwrap().clone();
        assert_eq!(
            looks.iter().filter(|at| **at >= REFUND_DEADLINE).collect::<Vec<_>>(),
            [&REFUND_DEADLINE],
            "the refund wait does not go back to the wait after a claim"
        );

        let (node, gate_calls, _) = maker_refunded_entry_node(gate);
        *node.taker.finality.lock().unwrap() = Box::new(|now, _| now >= REFUND_DEADLINE + 300);
        let result = node.run();
        assert!(
            matches!(&result, Some(WatcherResult::StoppedOnError(text)) if text.contains("nothing is left to claim")),
            "{result:?}"
        );
        assert_eq!(node.clock.now(), REFUND_DEADLINE + 300);
        assert_eq!(
            gate_calls.lock().unwrap().len(),
            5,
            "the rounds at +0, +60, +120, +180, +240"
        );
        assert!(refunds_sent(&node).is_empty() && node.maker.sent().is_empty());
    }

    /// (t4) A taker's refund found while the gate answers "wait": the job follows it and, with that refund final, ends
    /// refunded by the taker; the watcher sends and publishes nothing.
    #[test]
    fn t4_a_takers_refund_found_in_the_refund_wait_is_followed_and_ends_refunded_by_the_taker() {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|now, _| match now < STALLED_CLAIM_FROM {
                    true => spend(Spend::NotSpent),
                    false => refunded(TAKERS_REFUND),
                })
            },
            |_| (),
        );
        let gate_calls = record_gate(&node, stalled_gate);
        assert_eq!(node.run(), Some(WatcherResult::RefundedByTaker));
        assert_eq!(*gate_calls.lock().unwrap(), [REFUND_AT]);
        assert_eq!(node.clock.now(), STALLED_CLAIM_FROM);
        assert!(node.taker.sent().is_empty() && node.maker.sent().is_empty());
        assert!(node.env.published().is_empty());
    }

    /// (t5) With share 1000 the gate answers "wait 3600 seconds" across both deadlines: the rounds of the refund wait
    /// come one delayed search interval (330) apart before the refund deadline, a round runs exactly at the refund
    /// deadline and exactly at the claim deadline, and from the refund deadline on they come 60 seconds apart. While
    /// the gate answers "wait 200 seconds", shorter than the delayed search interval, the pause is exactly 200, not
    /// delayed.
    #[test]
    fn t5_the_pauses_of_the_refund_wait() {
        let node = node();
        node.env.share.store(1000, Ordering::SeqCst);
        let opens = CLAIM_DEADLINE + 120;
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() =
            Box::new(move |_, _| match taker.sent().contains(&REFUND_TEMPLATE.to_vec()) {
                true => refunded(REFUND_TEMPLATE),
                false => spend(Spend::NotSpent),
            });
        let gate_calls = record_gate(&node, move |now| match now {
            _ if (START + 13_000..START + 13_400).contains(&now) => Ok(CanRefundHtlc::HaveToWait(200)),
            _ if now < opens => Ok(CanRefundHtlc::HaveToWait(3_600)),
            _ => Ok(CanRefundHtlc::CanRefundNow),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        // The delayed refund start is start + 12,090 (e7).
        let rounds: Vec<u64> = [
            12_090, 12_420, 12_750, 13_080, 13_280, 13_480, 13_810, 14_140, 14_470, 14_800, 15_130,
        ]
        .into_iter()
        .map(|secs| START + secs)
        .chain([
            REFUND_DEADLINE,
            REFUND_DEADLINE + 60,
            REFUND_DEADLINE + 120,
            CLAIM_DEADLINE,
        ])
        .chain([CLAIM_DEADLINE + 60, CLAIM_DEADLINE + 120])
        .collect();
        assert_eq!(*gate_calls.lock().unwrap(), rounds);
        assert_eq!(refunds_sent(&node), [opens]);
        let pauses = pauses(&node);
        assert!(pauses.contains(&200.) && !pauses.contains(&220.), "{pauses:?}");
        assert!(!pauses.contains(&3_600.), "{pauses:?}");
        let searches = searches(&node);
        assert!(rounds[1..].iter().all(|at| searches.contains(at)), "{searches:?}");
    }

    /// (t6) The wait after a claim comes to the refund wait at the refund deadline on a look "not spent" and a taker
    /// payment that reads not spent; the maker's claim reads again from the next round on while the gate answers
    /// "wait": the job goes back to the wait after a claim, which claims the maker payment at the claim deadline.
    #[test]
    fn t6_a_claim_seen_again_in_the_refund_wait_leads_back_to_the_wait_after_a_claim() {
        let node = node();
        *node.taker.finality.lock().unwrap() = Box::new(|now, _| now >= STALLED_CLAIM_FINAL_FROM);
        seen_from_taker_lock(&node, |now| match !(START + 9_000..=REFUND_DEADLINE).contains(&now) {
            true => claimed(MAKERS_CLAIM),
            false => spend(Spend::NotSpent),
        });
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        let gate_calls = record_gate(&node, stalled_gate);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(*gate_calls.lock().unwrap(), [REFUND_DEADLINE]);
        assert_eq!(*node.maker.sent.lock().unwrap(), [(
            CLAIM_DEADLINE,
            claim_with_secret()
        )]);
        assert!(refunds_sent(&node).is_empty());
        // Back in the wait after a claim: its second round (60 seconds after it found the claim again) sends it again.
        assert!(makers_claim_sends(&node).contains(&(REFUND_DEADLINE + 120)));
    }

    // ── The back-off from the maker payment's lock time on (CRD ch.09 §9.10B, status note of 2026-12-30) ──

    /// The gaps between consecutive moments.
    fn gaps(moments: &[u64]) -> Vec<u64> { moments.windows(2).map(|pair| pair[1] - pair[0]).collect() }

    /// The moments from the maker payment's lock time on.
    fn from_lock(moments: Vec<u64>) -> Vec<u64> { moments.into_iter().filter(|at| *at >= MAKER_LOCK).collect() }

    /// `n` pauses of the back-off from its first counted round on: `interval` doubled with each round, at most `cap`,
    /// never shorter than `interval`.
    fn doubling(interval: u64, cap: u64, n: usize) -> Vec<u64> {
        (0..n).map(|k| (interval << k.min(32)).min(cap).max(interval)).collect()
    }

    /// Scripts the search of the taker payment: not spent before the maker payment's lock time, then `after(k)` in the
    /// search number `k` (from 1) at or after that lock time.
    fn after_lock(node: &Node, after: impl Fn(usize) -> Result<SpendSearch, String> + Send + 'static) {
        let taker = node.taker.clone();
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
            if now < MAKER_LOCK {
                return spend(Spend::NotSpent);
            }
            let k = taker
                .search_at
                .lock()
                .unwrap()
                .iter()
                .filter(|at| **at >= MAKER_LOCK)
                .count();
            after(k)
        });
    }

    /// The watcher's refund, refused at each send, and the search of the taker payment `after(k)` from the maker
    /// payment's lock time on (as [`after_lock`]); the refund of the taker that a test shows is never final.
    fn refused_refund_after_lock(after: impl Fn(usize) -> Result<SpendSearch, String> + Send + 'static) -> Node {
        let node = help_node(true);
        node.taker.never_final.lock().unwrap().push(TAKERS_REFUND.to_vec());
        after_lock(&node, after);
        node
    }

    /// (t1) The pause of the waits that follow the taker payment: the search interval before the refund deadline, cut
    /// to reach each deadline; the short pause from the refund deadline up to the maker payment's lock time; the search
    /// interval from that lock time on, also with the share.
    #[test]
    fn t1_the_short_pause_ends_at_the_maker_payments_lock_time() {
        let node = node();
        let ctx = ctx_of(&node, LOCK, serde_json::json!({}), timing(0, MAKER_LOCK, 180, 180));
        for (now, pause) in [
            (REFUND_DEADLINE - 1_000, 300.),
            (REFUND_DEADLINE - 10, 10.),
            (REFUND_DEADLINE, 60.),
            (CLAIM_DEADLINE - 10, 10.),
            (CLAIM_DEADLINE, 60.),
            (MAKER_LOCK - 1, 60.),
            (MAKER_LOCK, 300.),
            (MAKER_LOCK + 100_000, 300.),
        ] {
            assert_eq!(ctx.follow_pause(now), pause, "at {now}");
        }
        assert!(!ctx.short_pause_at(REFUND_DEADLINE - 1) && ctx.short_pause_at(REFUND_DEADLINE));
        assert!(ctx.short_pause_at(MAKER_LOCK - 1) && !ctx.short_pause_at(MAKER_LOCK));
        drop(ctx);
        let node = node_with(|_| (), |_| ());
        let ctx = ctx_of(&node, LOCK, serde_json::json!({}), timing(1000, MAKER_LOCK, 180, 180));
        assert_eq!(ctx.follow_pause(MAKER_LOCK - 1), 60.);
        assert_eq!(ctx.follow_pause(MAKER_LOCK), 330.);
    }

    /// (t2) The wait after the watcher's own refund, refused, with the taker payment not spent in every round: from
    /// the maker payment's lock time on the pauses double from the search interval up to one hour and stay there, the
    /// interval and the hour made longer by the share; the refund is sent again in each round, and the job runs to its
    /// end.
    #[test]
    fn t2_after_the_lock_time_a_wait_where_nothing_changes_doubles_its_pause_up_to_the_cap() {
        for (share, interval, cap) in [(0u16, 300, 3_600), (1000, 330, 3_960)] {
            let node = help_node(true);
            node.env.share.store(share, Ordering::SeqCst);
            let result = node.run();
            assert!(
                matches!(&result, Some(WatcherResult::StoppedOnError(text)) if text.contains("unsettled")),
                "{result:?}"
            );
            let rounds = from_lock(searches(&node));
            assert_eq!(rounds[0], MAKER_LOCK, "share {share}: a round at the lock time");
            let gaps = gaps(&rounds);
            assert_eq!(gaps[..8], doubling(interval, cap, 8)[..], "share {share}");
            assert!(gaps[4..].iter().all(|gap| *gap == cap), "share {share}: {gaps:?}");
            assert!(gaps.len() > 600, "share {share}: {}", gaps.len());
            let refunds = refunds_sent(&node);
            assert!(rounds.iter().all(|at| refunds.contains(at)), "share {share}");
        }
    }

    /// (t3) A change sets the pause back: in that wait, the taker payment reads not spent, then once refunded by the
    /// taker (not final: an open spend), then not spent again (a change). The pause is the interval after the open round
    /// and after the change, and the doubling starts again from the interval: the next round that changes nothing
    /// doubles it.
    #[test]
    fn t3_a_change_sets_the_pause_back_to_the_interval() {
        let node = refused_refund_after_lock(|k| match k {
            5 => refunded(TAKERS_REFUND),
            14.. => refunded(REFUND_TEMPLATE),
            _ => spend(Spend::NotSpent),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let rounds = from_lock(searches(&node));
        assert_eq!(rounds.len(), 14);
        assert_eq!(gaps(&rounds), [
            300, 600, 1_200, 2_400, // nothing changes
            300,   // the taker's refund, not final
            300,   // not spent again: a change
            600, 1_200, 2_400, 3_600, 3_600, 3_600, 3_600,
        ]);
    }

    /// (t4) Unclear answers are no change and do not replace the last clear answer: not spent, then an undetermined
    /// search, a failed one and one not readable yet, then not spent again: the doubling goes on.
    #[test]
    fn t4_unclear_answers_do_not_set_the_pause_back() {
        let node = refused_refund_after_lock(|k| match k {
            3 => spend(Spend::Undetermined(undetermined_read())),
            4 => Err("the node did not answer".to_owned()),
            5 => spend(Spend::NotYet("the spend is not indexed yet".to_owned())),
            12.. => refunded(REFUND_TEMPLATE),
            _ => spend(Spend::NotSpent),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let rounds = from_lock(searches(&node));
        assert_eq!(gaps(&rounds), doubling(300, 3_600, 11));
    }

    /// (t5) An open spend: a refund of the taker payment seen and not final in ten rounds after the maker payment's
    /// lock time keeps the pause at the interval; once the search reads not spent (a change, the interval), the doubling
    /// starts from the interval.
    #[test]
    fn t5_an_open_spend_keeps_the_pause_at_the_interval() {
        let node = refused_refund_after_lock(|k| match k {
            1..=10 => refunded(TAKERS_REFUND),
            16.. => refunded(REFUND_TEMPLATE),
            _ => spend(Spend::NotSpent),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let rounds = from_lock(searches(&node));
        let expected = [vec![300; 10], vec![300], vec![600, 1_200, 2_400, 3_600]].concat();
        assert_eq!(gaps(&rounds), expected);
    }

    /// The refund wait from the refund start on, the taker payment not spent, the refundability check answering
    /// `gate(now)`; the watcher's refund is found, final, once it was sent.
    fn held_refund_node(gate: impl Fn(u64) -> Result<CanRefundHtlc, String> + Send + 'static) -> (Node, Moments) {
        let node = node();
        refund_sent_once_found(&node);
        let gate_calls = record_gate(&node, gate);
        (node, gate_calls)
    }

    /// (t6) The held refund after the maker payment's lock time: the coin's answer "wait 7200 seconds" in every round
    /// gives the doubling up to the cap and never more than the cap; "wait 60 seconds" gives pauses of 60 seconds; a
    /// failing refundability check gives the doubling, not the retry pause of 30 seconds, which applies before that
    /// lock time.
    #[test]
    fn t6_the_held_refund_backs_off_and_the_coins_answer_only_shortens_a_pause() {
        let opens = MAKER_LOCK + 30_000;
        let (node, gate_calls) = held_refund_node(move |now| match now < opens {
            true => Ok(CanRefundHtlc::HaveToWait(7_200)),
            false => Ok(CanRefundHtlc::CanRefundNow),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let calls = from_lock(gate_calls.lock().unwrap().clone());
        let gaps_7200 = gaps(&calls);
        assert_eq!(gaps_7200, doubling(300, 3_600, gaps_7200.len()));
        assert_eq!(refunds_sent(&node), [*calls.last().unwrap()]);
        assert!(*calls.last().unwrap() >= opens);

        let (node, gate_calls) = held_refund_node(|now| match now < MAKER_LOCK + 3_000 {
            true => Ok(CanRefundHtlc::HaveToWait(60)),
            false => Ok(CanRefundHtlc::CanRefundNow),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let calls = from_lock(gate_calls.lock().unwrap().clone());
        assert_eq!(calls.len(), 51);
        assert!(gaps(&calls).iter().all(|gap| *gap == 60));

        let (node, gate_calls) = held_refund_node(move |now| match now < opens {
            true => Err("the chain time cannot be read".to_owned()),
            false => Ok(CanRefundHtlc::CanRefundNow),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let calls = gate_calls.lock().unwrap().clone();
        let before: Vec<u64> = calls.iter().copied().filter(|at| *at <= MAKER_LOCK).collect();
        assert_eq!(before[0], REFUND_AT);
        assert_eq!(*before.last().unwrap(), MAKER_LOCK);
        assert!(gaps(&before).iter().all(|gap| *gap == 30), "{before:?}");
        let after = from_lock(calls);
        assert_eq!(gaps(&after), doubling(300, 3_600, after.len() - 1));
    }

    /// (t7) The held refund entered with the maker payment refunded, the maker's claim of the taker payment seen and not
    /// final in each search: an open spend, so the pause stays at the interval after the maker payment's lock time.
    #[test]
    fn t7_the_held_refund_with_the_makers_claim_not_final_keeps_the_interval() {
        let opens = MAKER_LOCK + 5_000;
        let (node, gate_calls, _) = maker_refunded_entry_node(|now| match now < MAKER_LOCK + 5_000 {
            true => Ok(CanRefundHtlc::HaveToWait(600)),
            false => Ok(CanRefundHtlc::CanRefundNow),
        });
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let calls = from_lock(gate_calls.lock().unwrap().clone());
        assert_eq!(calls[0], MAKER_LOCK);
        assert!(gaps(&calls).iter().all(|gap| *gap == 300), "{calls:?}");
        assert_eq!(refunds_sent(&node), [MAKER_LOCK + 5_100]);
        assert!(MAKER_LOCK + 5_100 >= opens);
    }

    /// The maker's claim of the taker payment reads from start + 14,000 on (the wait for a spend finds it at start +
    /// 14,170), with the refund start cut to the refund deadline so that no refund starts first; the secret reads
    /// undetermined until `readable_from`. The moments of the reads are noted.
    fn secret_read_node(readable_from: u64) -> (Node, Moments) {
        let reads = Arc::new(Mutex::new(Vec::new()));
        let noted = reads.clone();
        let node = node_with(
            move |taker| {
                taker.taker_search = script(|now, _| match now < START + 14_000 {
                    true => spend(Spend::NotSpent),
                    false => claimed(MAKERS_CLAIM),
                });
                taker.secret = script(move |now, _| {
                    noted.lock().unwrap().push(now);
                    match now < readable_from {
                        true => Err(undetermined_read()),
                        false => Ok(SECRET.to_vec()),
                    }
                });
            },
            |_| (),
        );
        late_refund_start(&node);
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        (node, reads)
    }

    /// (t8) The read of the secret before the maker payment's lock time, undetermined from before the refund deadline:
    /// a read runs at the refund deadline and at the claim deadline, the pauses are the search interval before the
    /// refund deadline and at most the short pause from it, and none runs past the claim deadline; nothing doubles.
    #[test]
    fn t8_before_the_lock_time_the_secret_read_paces_as_the_waits_that_follow_the_taker_payment() {
        let (node, reads) = secret_read_node(MAKER_LOCK + 1);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let reads = reads.lock().unwrap().clone();
        let expected: Vec<u64> = [14_170, 14_470, 14_770, 15_070]
            .into_iter()
            .map(|secs| START + secs)
            .chain([
                REFUND_DEADLINE,
                REFUND_DEADLINE + 60,
                REFUND_DEADLINE + 120,
                CLAIM_DEADLINE,
                CLAIM_DEADLINE + 60,
                CLAIM_DEADLINE + 120,
                MAKER_LOCK,
                MAKER_LOCK + 300,
            ])
            .collect();
        assert_eq!(reads, expected);
    }

    /// (t9) The read of the secret from the maker payment's lock time on. With the maker's claim final, the pauses
    /// double up to the cap, and its finality is not asked again. With the claim not final until the lock time plus
    /// 3000 seconds (the read starts at the claim deadline), the pause stays at the interval and the finality is asked
    /// once per read; once it answers final, the pause doubles from there and it is not asked again.
    #[test]
    fn t9_from_the_lock_time_the_secret_read_backs_off_once_the_claim_is_final() {
        let readable_from = MAKER_LOCK + 20_000;
        let (node, reads) = secret_read_node(readable_from);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let reads = from_lock(reads.lock().unwrap().clone());
        assert_eq!(gaps(&reads), doubling(300, 3_600, reads.len() - 1));
        assert!(*reads.last().unwrap() >= readable_from);
        let looks_from_lock = node
            .taker
            .final_looks
            .lock()
            .unwrap()
            .iter()
            .filter(|(at, tx)| *at >= MAKER_LOCK && tx == MAKERS_CLAIM)
            .count();
        assert_eq!(looks_from_lock, 0, "the claim answered final before");

        let final_from = MAKER_LOCK + 3_000;
        let (node, reads) = secret_read_node(readable_from);
        *node.taker.finality.lock().unwrap() = Box::new(move |now, _| now >= final_from);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let reads = reads.lock().unwrap().clone();
        assert_eq!(reads[..4], [
            CLAIM_DEADLINE,
            CLAIM_DEADLINE + 60,
            CLAIM_DEADLINE + 120,
            MAKER_LOCK
        ]);
        let reads = from_lock(reads);
        let open: Vec<u64> = reads.iter().copied().take_while(|at| *at <= final_from).collect();
        assert_eq!(*open.last().unwrap(), final_from);
        assert!(gaps(&open).iter().all(|gap| *gap == 300), "{open:?}");
        let looks: Vec<u64> = node
            .taker
            .final_looks
            .lock()
            .unwrap()
            .iter()
            .filter(|(at, tx)| *at >= MAKER_LOCK && tx == MAKERS_CLAIM)
            .map(|(at, _)| *at)
            .collect();
        assert_eq!(looks, open, "one look per read, none after the final answer");
        // The round that finds the claim final changes nothing after the open rounds: the pause doubles from there.
        let backed_off: Vec<u64> = reads.iter().copied().skip(open.len() - 1).collect();
        assert_eq!(gaps(&backed_off), doubling(300, 3_600, backed_off.len())[1..]);
    }

    /// (t10) The wait for a spend of the taker payment with undetermined searches from start + 11,000 on, across the
    /// maker payment's lock time: the short pause from the refund deadline up to that lock time, then the doubling.
    #[test]
    fn t10_the_wait_for_a_spend_backs_off_after_the_lock_time() {
        let node = node_with(
            |taker| {
                taker.taker_search = script(|now, _| {
                    if now < START + 11_000 {
                        spend(Spend::NotSpent)
                    } else if now < MAKER_LOCK + 20_000 {
                        spend(Spend::Undetermined(undetermined_read()))
                    } else {
                        refunded(TAKERS_REFUND)
                    }
                })
            },
            |_| (),
        );
        assert_eq!(node.run(), Some(WatcherResult::RefundedByTaker));
        assert!(refunds_sent(&node).is_empty());
        let searches = searches(&node);
        let short: Vec<u64> = searches
            .iter()
            .copied()
            .filter(|at| (REFUND_DEADLINE..=MAKER_LOCK).contains(at))
            .collect();
        assert_eq!(short[0], START + 15_300, "the first round from the refund deadline");
        assert_eq!(*short.last().unwrap(), MAKER_LOCK);
        assert!(gaps(&short).iter().all(|gap| *gap == 60), "{short:?}");
        let after: Vec<u64> = from_lock(searches)
            .into_iter()
            .filter(|at| *at < MAKER_LOCK + 20_000)
            .collect();
        assert_eq!(gaps(&after), doubling(300, 3_600, after.len() - 1));
        assert!(after.len() > 6);
    }

    /// (t11) The wait for the claim of the maker payment to become final, entered after the maker payment's lock time
    /// with the maker's claim of the taker payment final. With the search of the maker payment "not spent" (the
    /// watcher's claim not mined) the pauses double and the claim is sent again in each round; with the taker's claim
    /// of the maker payment found and not final the pause stays at the interval.
    #[test]
    fn t11_the_wait_for_the_claim_to_be_final_backs_off_only_without_an_open_spend() {
        let mined_from = MAKER_LOCK + 20_000;
        let (node, _) = secret_read_node(MAKER_LOCK + 100);
        let maker = node.maker.clone();
        *node.maker.maker_search.lock().unwrap() = Box::new(move |now, _| match now < mined_from {
            true => spend(Spend::NotSpent),
            false => claimed(&claim_with_secret()),
        });
        // The watcher's claim is final once it is mined.
        *node.maker.finality.lock().unwrap() = Box::new(move |now, _| now >= mined_from);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let claims: Vec<u64> = maker.sent.lock().unwrap().iter().map(|(at, _)| *at).collect();
        assert_eq!(
            claims[0],
            MAKER_LOCK + 300,
            "the claim after the read at the lock time plus 300 seconds"
        );
        assert_eq!(gaps(&claims), doubling(300, 3_600, claims.len() - 1));
        assert!(*claims.last().unwrap() + 3_600 >= mined_from);

        let final_from = MAKER_LOCK + 5_000;
        let (node, _) = secret_read_node(MAKER_LOCK + 100);
        let looks = Arc::new(Mutex::new(Vec::new()));
        let noted = looks.clone();
        *node.maker.maker_search.lock().unwrap() = Box::new(move |now, _| {
            noted.lock().unwrap().push(now);
            claimed(TAKERS_CLAIM)
        });
        *node.maker.finality.lock().unwrap() = Box::new(move |now, _| now >= final_from);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByTaker));
        let looks = looks.lock().unwrap().clone();
        assert_eq!(looks[0], MAKER_LOCK + 300);
        assert!(gaps(&looks).iter().all(|gap| *gap == 300), "{looks:?}");
        assert_eq!(*looks.last().unwrap(), final_from + 100);
    }

    /// (t12) The fetch of the taker payment by a job resumed before the maker payment's lock time, failing until long
    /// after it: one search interval apart before that lock time, then the doubling.
    #[test]
    fn t12_the_fetch_of_the_taker_payment_on_a_resume_backs_off_after_the_lock_time() {
        let fetched_from = MAKER_LOCK + 20_000;
        let node = refund_scenario();
        node.crash_when(passed_check(StoredCheck::Payment));
        *node.taker.taker_fetch.lock().unwrap() = Box::new(move |now, _| match now < fetched_from {
            true => Err("the server timed out".to_owned()),
            false => Ok(WatcherAnswer::Passed(PAYMENT.to_vec())),
        });
        node.clock.set(MAKER_LOCK - 1_000);
        let restarted = node.restarted();
        assert_eq!(restarted.resume_one(), Some(WatcherResult::RefundedByWatcher));
        let calls = node.taker.taker_fetch_calls.lock().unwrap().clone();
        assert_eq!(calls[..4], [
            MAKER_LOCK - 1_000,
            MAKER_LOCK - 700,
            MAKER_LOCK - 400,
            MAKER_LOCK - 100
        ]);
        let after = from_lock(calls);
        assert_eq!(after[0], MAKER_LOCK + 200);
        assert_eq!(gaps(&after), doubling(300, 3_600, after.len() - 1));
        assert!(*after.last().unwrap() >= fetched_from);
    }

    /// (t13) A stop of the node during a pause of one hour (the held refund after the maker payment's lock time, the
    /// pause from the lock time plus 4500 seconds) ends the wait within one search interval; the row stays not ended.
    #[test]
    fn t13_a_stop_during_a_pause_of_an_hour_ends_the_wait_within_one_interval() {
        let (node, gate_calls) = held_refund_node(|_| Ok(CanRefundHtlc::HaveToWait(7_200)));
        let node = node.with_store();
        let stop_at = MAKER_LOCK + 5_500;
        node.env.stopping_from.store(stop_at, Ordering::SeqCst);
        let result = node.run();
        assert!(
            matches!(&result, Some(WatcherResult::StoppedOnError(text)) if text.contains("stopping")),
            "{result:?}"
        );
        assert_eq!(*gate_calls.lock().unwrap().last().unwrap(), MAKER_LOCK + 4_500);
        let now = node.clock.now();
        assert!(now >= stop_at && now - stop_at < 300, "stopped at {now}");
        assert!(node.row().unwrap().ended.is_none());
    }

    /// (t14) A delayed search interval longer than the cap (`search_interval` 4000): every pause from the maker
    /// payment's lock time on is the interval.
    #[test]
    fn t14_an_interval_longer_than_the_cap_is_the_pause() {
        let node = refused_refund_after_lock(|k| match k {
            10.. => refunded(REFUND_TEMPLATE),
            _ => spend(Spend::NotSpent),
        });
        *node.env.conf.lock().unwrap() = serde_json::json!({"watcher_conf": {"search_interval": 4_000}});
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let rounds = from_lock(searches(&node));
        assert_eq!(gaps(&rounds), [4_000; 9]);
    }

    /// (t15) The job's end ends a job that is in a pause of one hour (the held refund with the coin answering "wait"
    /// to the end), within one search interval of the end.
    #[test]
    fn t15_the_jobs_end_ends_a_job_in_a_long_pause() {
        let (node, gate_calls) = held_refund_node(|_| Ok(CanRefundHtlc::HaveToWait(7_200)));
        let result = node.run();
        assert!(
            matches!(&result, Some(WatcherResult::StoppedOnError(text)) if text.contains("unsettled")),
            "{result:?}"
        );
        let now = node.clock.now();
        assert!(now >= JOB_END && now - JOB_END < 300, "ended at {now}");
        let calls = from_lock(gate_calls.lock().unwrap().clone());
        assert!(gaps(&calls)[4..].iter().all(|gap| *gap == 3_600));
        assert!(refunds_sent(&node).is_empty());
    }

    /// (t16) The wait for the claim of the maker payment to become final, entered before the refund deadline (the
    /// watcher's claim sent at start + 14,170 and not mined until the maker payment's lock time plus 1000 seconds): the
    /// search interval before the refund deadline, a round at the refund deadline and at the claim deadline, at most
    /// the short pause from the refund deadline up to that lock time, then the back-off.
    #[test]
    fn t16_the_wait_for_the_claim_to_be_final_runs_a_round_at_each_deadline() {
        let mined_from = MAKER_LOCK + 1_000;
        let (node, _) = secret_read_node(0);
        let looks = Arc::new(Mutex::new(Vec::new()));
        let noted = looks.clone();
        *node.maker.maker_search.lock().unwrap() = Box::new(move |now, _| {
            noted.lock().unwrap().push(now);
            match now < mined_from {
                true => spend(Spend::NotSpent),
                false => claimed(&claim_with_secret()),
            }
        });
        *node.maker.finality.lock().unwrap() = Box::new(move |now, _| now >= mined_from);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let expected: Vec<u64> = [14_170, 14_470, 14_770, 15_070]
            .into_iter()
            .map(|secs| START + secs)
            .chain([
                REFUND_DEADLINE,
                REFUND_DEADLINE + 60,
                REFUND_DEADLINE + 120,
                CLAIM_DEADLINE,
                CLAIM_DEADLINE + 60,
                CLAIM_DEADLINE + 120,
                MAKER_LOCK,
                MAKER_LOCK + 300,
                MAKER_LOCK + 900,
                MAKER_LOCK + 2_100,
            ])
            .collect();
        assert_eq!(*looks.lock().unwrap(), expected);
        assert_eq!(node.maker.sent.lock().unwrap()[0].0, START + 14_170);
    }

    /// (t17) The wait after a claim, from the refund deadline on, with the maker's refund of the maker payment seen and
    /// not final until the maker payment's lock time plus 10,000 seconds and the taker payment not spent: the refund
    /// that is not final is an open spend, so from that lock time on the rounds stay one search interval apart and hold
    /// the refund; the first round that reads the maker's refund final starts the refund.
    #[test]
    fn t17_a_makers_refund_not_final_keeps_the_wait_after_a_claim_at_the_interval() {
        let node = node_with(
            |_| (),
            |maker| {
                maker.maker_search = script(|now, _| match now >= START + 13_000 {
                    true => refunded(MAKERS_REFUND),
                    false => spend(Spend::NotSpent),
                });
                maker.finality = script(|now, _| now >= MAKER_LOCK + 10_000);
            },
        );
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        seen_from_taker_lock(&node, |now| match now < START + 9_000 {
            true => claimed(MAKERS_CLAIM),
            false => spend(Spend::NotSpent),
        });
        assert_eq!(node.run(), Some(WatcherResult::RefundedByWatcher));
        let refund_at = MAKER_LOCK + 10_200;
        assert_eq!(refunds_sent(&node), [refund_at]);
        // The wait after the refund searches at the moment of the refund too.
        let mut rounds: Vec<u64> = from_lock(searches(&node))
            .into_iter()
            .filter(|at| *at <= refund_at)
            .collect();
        rounds.dedup();
        assert_eq!(rounds[0], MAKER_LOCK, "{rounds:?}");
        assert_eq!(*rounds.last().unwrap(), refund_at, "{rounds:?}");
        assert!(gaps(&rounds).iter().all(|gap| *gap == 300), "{rounds:?}");
    }

    /// (t18) The wait after a claim entered with the maker payment refunded, whose first look, before the maker
    /// payment's lock time, finds the maker payment claimed: that round pauses one search interval and does not count,
    /// so the first round from the lock time on (whose looks give no answer) pauses the interval, and the doubling
    /// starts after it.
    #[test]
    fn t18_a_hand_over_round_before_the_lock_time_does_not_count_for_the_back_off() {
        // The taker claims the maker payment (seen from start + 3,000); the round of the wait for the claims at or after
        // the lock time minus 200 seconds reads the maker payment refunded, the next look claimed, the later ones give
        // no answer. The maker's claim of the taker payment is never final, and its search gives no answer from the
        // lock time minus 300 seconds on.
        let reads = Arc::new(AtomicUsize::new(0));
        let looks = Arc::new(Mutex::new(Vec::new()));
        let (read, noted) = (reads.clone(), looks.clone());
        let node = node_with(
            |taker| {
                taker.taker_search = script(|now, _| match now < MAKER_LOCK - 300 {
                    true => claimed(MAKERS_CLAIM),
                    false => spend(Spend::Undetermined(undetermined_read())),
                });
                taker.finality = script(|_, _| false);
            },
            move |maker| {
                maker.maker_search = script(move |now, _| {
                    noted.lock().unwrap().push(now);
                    if now < START + 3_000 {
                        return spend(Spend::NotSpent);
                    }
                    match read.load(Ordering::SeqCst) {
                        0 if now < MAKER_LOCK - 200 => claimed(TAKERS_CLAIM),
                        0 => {
                            read.store(1, Ordering::SeqCst);
                            refunded(MAKERS_REFUND)
                        },
                        1 => {
                            read.store(2, Ordering::SeqCst);
                            claimed(TAKERS_CLAIM)
                        },
                        _ => spend(Spend::Undetermined(undetermined_read())),
                    }
                })
            },
        );
        let _ = node.run();
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        assert!(refunds_sent(&node).is_empty());
        let looks: Vec<u64> = looks
            .lock()
            .unwrap()
            .iter()
            .copied()
            .filter(|at| *at >= MAKER_LOCK - 200)
            .take(6)
            .collect();
        // The refund is read at the claim deadline, where the marked wait's first look finds the maker payment claimed
        // and pauses one search interval; from there the pauses are 300, 600 and 1,200 seconds.
        assert_eq!(looks, [
            CLAIM_DEADLINE,
            CLAIM_DEADLINE,
            CLAIM_DEADLINE + 300,
            CLAIM_DEADLINE + 600,
            CLAIM_DEADLINE + 1_200,
            CLAIM_DEADLINE + 2_400,
        ]);
    }

    // ── The finality of the maker's claim after a fee raise (CRD ch.09 §9.10B, status note of 2027-01-01) ──

    /// The maker's claim of the taker payment after a fee raise: the same secret, another identifier.
    const MAKERS_RAISED_CLAIM: &[u8] = b"makers-claim-after-a-fee-raise";

    /// Scripts the search of the taker payment: not spent before `found_from`, the maker's first claim up to
    /// `raised_from`, and the raised claim from then on. The first claim never becomes final; the raised claim is final
    /// from `raised_final_from`.
    fn raised_claim(node: &Node, found_from: u64, raised_from: u64, raised_final_from: u64) {
        *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
            if now < found_from {
                spend(Spend::NotSpent)
            } else if now < raised_from {
                claimed(MAKERS_CLAIM)
            } else {
                claimed(MAKERS_RAISED_CLAIM)
            }
        });
        node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
        *node.taker.finality.lock().unwrap() = Box::new(move |now, _| now >= raised_final_from);
    }

    /// The maker coin's search finds the taker's own claim of the maker payment from `from` on.
    fn takers_claim_from(maker: &mut TestCoin, from: u64) {
        maker.maker_search = script(move |now, _| match now >= from {
            true => claimed(TAKERS_CLAIM),
            false => spend(Spend::NotSpent),
        });
    }

    /// The taker coin's sends of `tx` at or after `from`.
    fn taker_sends_of(node: &Node, tx: &[u8], from: u64) -> Vec<u64> {
        let sent = node.taker.sent.lock().unwrap();
        sent.iter()
            .filter(|(at, sent)| *at >= from && sent == tx)
            .map(|(at, _)| *at)
            .collect()
    }

    /// The finality looks of the taker coin at or after `from`, with the transaction looked at.
    fn taker_looks_from(node: &Node, from: u64) -> Vec<(u64, Vec<u8>)> {
        let looks = node.taker.final_looks.lock().unwrap();
        looks.iter().filter(|(at, _)| *at >= from).cloned().collect()
    }

    /// `START` plus each of `secs`.
    fn after_start<const N: usize>(secs: [u64; N]) -> Vec<u64> { secs.into_iter().map(|secs| START + secs).collect() }

    /// (a) The wait for the claim of the maker payment to become final keeps the first claim, while the chain shows the
    /// raised claim: once the raised claim and the claim of the maker payment are final, the job ends as claimed in the
    /// next round, by the taker or by the watcher as today, not at the job's end.
    #[test]
    fn f1_a_raised_claim_that_is_final_ends_the_wait_for_the_claim_of_the_maker_payment() {
        // The taker claims the maker payment: the wait starts at start + 3,970 with the first claim.
        let node = node_with(|_| (), |maker| takers_claim_from(maker, START + LOCK / 2));
        raised_claim(&node, 0, START + 4_000, 0);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByTaker));
        assert_eq!(
            node.clock.now(),
            START + 4_270,
            "the first round that sees the raised claim"
        );
        assert_eq!(taker_looks_from(&node, START + 3_970), [
            (START + 3_970, MAKERS_CLAIM.to_vec()),
            (START + 4_270, MAKERS_RAISED_CLAIM.to_vec()),
        ]);

        // The watcher claims the maker payment at the end of a wait that ends before the taker lock time.
        let node = node_with(|_| (), |_| ());
        let wait_end = wait_end_factor(&node, 0.5);
        raised_claim(&node, 0, START + 4_000, 0);
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(*node.maker.sent.lock().unwrap(), [(wait_end, claim_with_secret())]);
        assert_eq!(*node.taker.secret_reads.lock().unwrap(), [MAKERS_CLAIM.to_vec()]);
        assert_eq!(
            node.clock.now(),
            wait_end + 300,
            "the first round that sees the raised claim"
        );
        assert!(node.clock.now() < TAKER_LOCK);
    }

    /// (b) The same while the raised claim is not final: the wait goes on, the claim sent again is the raised one, not
    /// the first one, and each round searches the taker payment once, until the raised claim answers final.
    #[test]
    fn f2_while_the_raised_claim_is_not_final_the_raised_claim_is_sent_again() {
        let node = node_with(|_| (), |maker| takers_claim_from(maker, START + LOCK / 2));
        raised_claim(&node, 0, START + 4_000, START + 5_000);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByTaker));
        assert_eq!(node.clock.now(), START + 5_170);
        assert_eq!(
            taker_sends_of(&node, MAKERS_RAISED_CLAIM, START + 3_970),
            after_start([4_270, 4_570, 4_870])
        );
        assert!(
            taker_sends_of(&node, MAKERS_CLAIM, START + 3_970).is_empty(),
            "the first claim is not sent after the raise"
        );
        assert_eq!(
            taker_sends_of(&node, MAKERS_CLAIM, 0).len(),
            12,
            "the wait for the taker's claim"
        );
        let in_confirm: Vec<u64> = searches(&node).into_iter().filter(|at| *at >= START + 3_970).collect();
        assert_eq!(
            in_confirm,
            after_start([3_970, 4_270, 4_570, 4_870, 5_170]),
            "one search per round"
        );
    }

    /// (c) The end of the wait for the taker's own claim asks the raised claim. Final: the job claims the maker payment
    /// with the raised claim, which the secret is read from, known final, so the wait for the claim of the maker payment
    /// does not search the taker payment again. Not final: the job follows the taker payment as today, with the raised
    /// claim passed on.
    #[test]
    fn f3_the_end_of_the_wait_for_the_takers_claim_asks_the_raised_claim_and_passes_it_on() {
        let node = node_with(|_| (), |_| ());
        raised_claim(&node, 0, START + 1_000, TAKER_LOCK);
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert_eq!(*node.maker.sent.lock().unwrap(), [(TAKER_LOCK, claim_with_secret())]);
        assert_eq!(*node.taker.secret_reads.lock().unwrap(), [MAKERS_RAISED_CLAIM.to_vec()]);
        assert_eq!(taker_looks_from(&node, TAKER_LOCK), [(
            TAKER_LOCK,
            MAKERS_RAISED_CLAIM.to_vec()
        )]);
        let searches = searches(&node);
        assert_eq!(searches.last(), Some(&TAKER_LOCK));
        assert_eq!(
            searches.iter().filter(|at| **at == TAKER_LOCK).count(),
            1,
            "one search at the end"
        );
        assert_eq!(taker_sends_of(&node, MAKERS_CLAIM, 0), after_start([370, 670, 970]));
        assert_eq!(
            taker_sends_of(&node, MAKERS_RAISED_CLAIM, 0).first(),
            Some(&(START + 1_270))
        );

        let node = node_with(|_| (), |_| ());
        raised_claim(&node, 0, START + 1_000, TAKER_LOCK + 1_000);
        maker_spend_until_watchers_claim(&node, |_| spend(Spend::NotSpent));
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let follow = |k: u64| TAKER_LOCK + 300 * k;
        assert_eq!(*node.maker.sent.lock().unwrap(), [(follow(4), claim_with_secret())]);
        assert_eq!(*node.taker.secret_reads.lock().unwrap(), [MAKERS_RAISED_CLAIM.to_vec()]);
        // The end round of the wait and the first round of the follow wait look at the raised claim.
        let at_end: Vec<(u64, Vec<u8>)> = taker_looks_from(&node, TAKER_LOCK)
            .into_iter()
            .filter(|(at, _)| *at == TAKER_LOCK)
            .collect();
        assert_eq!(at_end, [
            (TAKER_LOCK, MAKERS_RAISED_CLAIM.to_vec()),
            (TAKER_LOCK, MAKERS_RAISED_CLAIM.to_vec()),
        ]);
        assert_eq!(taker_sends_of(&node, MAKERS_RAISED_CLAIM, TAKER_LOCK), [
            follow(1),
            follow(2),
            follow(3)
        ]);
        assert!(refunds_sent(&node).is_empty());
    }

    /// (d) The back-off of the wait for the claim of the maker payment to become final, past the maker payment's lock
    /// time, with the watcher's claim not mined: while the raised claim is not final, an open spend, the pause stays the
    /// search interval; from the round in which it answers final the pause doubles, and the job ends once the watcher's
    /// claim is final.
    #[test]
    fn f4_past_the_lock_time_the_wait_backs_off_once_the_raised_claim_is_final() {
        let (raised_from, raised_final_from, mined_from) =
            (MAKER_LOCK + 1_000, MAKER_LOCK + 5_000, MAKER_LOCK + 20_000);
        let node = node_with(|_| (), |_| ());
        raised_claim(&node, START + 14_000, raised_from, raised_final_from);
        late_refund_start(&node);
        *node.maker.maker_search.lock().unwrap() = Box::new(move |now, _| match now < mined_from {
            true => spend(Spend::NotSpent),
            false => claimed(&claim_with_secret()),
        });
        *node.maker.finality.lock().unwrap() = Box::new(move |now, _| now >= mined_from);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        // The claim at the claim deadline, then sent again in each round (the search finds it not spent).
        let claims: Vec<u64> = node.maker.sent.lock().unwrap().iter().map(|(at, _)| *at).collect();
        assert_eq!(claims[..4], [
            CLAIM_DEADLINE,
            CLAIM_DEADLINE + 60,
            CLAIM_DEADLINE + 120,
            MAKER_LOCK
        ]);
        let rounds = from_lock(claims);
        let open: Vec<u64> = rounds
            .iter()
            .copied()
            .take_while(|at| *at < raised_final_from)
            .collect();
        assert!(gaps(&open).iter().all(|gap| *gap == 300), "{open:?}");
        let answered_final = MAKER_LOCK + 5_100;
        assert_eq!(rounds[open.len()], answered_final);
        let backed_off: Vec<u64> = rounds[open.len()..].to_vec();
        assert_eq!(gaps(&backed_off), doubling(300, 3_600, backed_off.len())[1..]);
        assert!(*backed_off.last().unwrap() + 3_600 >= mined_from);
        // The first claim is sent again up to the raise, the raised claim until it answers final.
        assert_eq!(taker_sends_of(&node, MAKERS_CLAIM, MAKER_LOCK), [
            MAKER_LOCK,
            MAKER_LOCK + 300,
            MAKER_LOCK + 600,
            MAKER_LOCK + 900
        ]);
        let raised = taker_sends_of(&node, MAKERS_RAISED_CLAIM, MAKER_LOCK);
        assert_eq!(raised.first(), Some(&(MAKER_LOCK + 1_200)));
        assert_eq!(raised.last(), Some(&(answered_final - 300)));
        assert_eq!(
            searches(&node).last(),
            Some(&answered_final),
            "no search after the final answer"
        );
    }

    /// (e) A claim that is not replaced: the search before each finality look finds the same claim, and the sends,
    /// the looks and the outcome are those of the wait as before.
    #[test]
    fn f5_an_unreplaced_claim_is_found_by_the_search_and_reads_as_before() {
        let claim_final_from = START + LOCK / 2 + 1_000;
        let node = makers_claim_scenario(claim_final_from);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByTaker));
        let found_at = START + 70;
        assert_eq!(
            makers_claim_sends(&node),
            expected_makers_claim_sends(found_at, START + LOCK / 2, claim_final_from)
        );
        let looks = makers_claim_looks(&node);
        assert_eq!(
            looks.len(),
            node.taker.final_looks.lock().unwrap().len(),
            "only the claim is looked at"
        );
        assert_eq!(
            searches(&node),
            [&[found_at][..], &looks[..]].concat(),
            "one search before each look"
        );
        assert!(node
            .taker
            .searched_payments
            .lock()
            .unwrap()
            .iter()
            .all(|payment| payment == PAYMENT));
        assert!(node.taker.sent().iter().all(|tx| tx == MAKERS_CLAIM));
    }

    /// (f) A search of the taker payment that finds no claim (not spent, a refund, a spend not readable yet, an answer
    /// that is not clear, a refusal or a failure) leaves the claim not known final in that round: the kept claim, the
    /// raised one, is sent again, and no state changes, in the wait for the taker's claim and in the wait for the claim
    /// of the maker payment to become final; the job ends as claimed once the raised claim reads final.
    #[test]
    fn f6_a_search_without_a_claim_keeps_the_claim_and_changes_nothing() {
        let answers: [fn() -> Result<SpendSearch, String>; 6] = [
            || spend(Spend::NotSpent),
            || refunded(TAKERS_REFUND),
            || spend(Spend::NotYet("spent, not readable yet".into())),
            || spend(Spend::Undetermined(undetermined_read())),
            || spend(Spend::Refused("not the expected HTLC".into())),
            || Err("the server timed out".into()),
        ];
        for (n, answer) in answers.into_iter().enumerate() {
            let node = node_with(|_| (), |maker| takers_claim_from(maker, START + LOCK / 2));
            *node.taker.taker_search.lock().unwrap() = Box::new(move |now, _| {
                if now < START + 1_000 {
                    claimed(MAKERS_CLAIM)
                } else if !(START + 2_000..START + 5_000).contains(&now) {
                    claimed(MAKERS_RAISED_CLAIM)
                } else {
                    answer()
                }
            });
            node.taker.never_final.lock().unwrap().push(MAKERS_CLAIM.to_vec());
            *node.taker.finality.lock().unwrap() = Box::new(|now, _| now >= START + 5_000);
            assert_eq!(node.run(), Some(WatcherResult::ClaimedByTaker), "answer {n}");
            assert_eq!(node.clock.now(), START + 5_170, "answer {n}");
            assert_eq!(
                taker_sends_of(&node, MAKERS_CLAIM, 0),
                after_start([370, 670, 970]),
                "answer {n}"
            );
            let raised: Vec<u64> = (1_270..=4_870)
                .step_by(300)
                .filter(|secs| *secs != 3_970)
                .map(|secs| START + secs)
                .collect();
            assert_eq!(taker_sends_of(&node, MAKERS_RAISED_CLAIM, 0), raised, "answer {n}");
            assert!(
                taker_sends_of(&node, TAKERS_REFUND, 0).is_empty() && refunds_sent(&node).is_empty(),
                "answer {n}"
            );
        }
    }

    /// (g) Once the claim answered final, the taker payment is not searched again for its finality: not in the rest of
    /// the wait for the taker's claim, and not in the wait for the claim of the maker payment to become final.
    #[test]
    fn f7_a_claim_known_final_is_not_searched_again() {
        let node = node_with(
            |_| (),
            |maker| {
                takers_claim_from(maker, START + LOCK / 2);
                maker.finality = script(|now, _| now >= START + 5_000);
            },
        );
        raised_claim(&node, 0, START + 1_000, START + 1_500);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByTaker));
        assert_eq!(
            node.clock.now(),
            START + 5_170,
            "several rounds in the wait for the claim to be final"
        );
        assert_eq!(searches(&node), after_start([70, 370, 670, 970, 1_270, 1_570]));
        assert_eq!(node.taker.final_looks.lock().unwrap().len(), 5);
        assert_eq!(taker_sends_of(&node, MAKERS_CLAIM, 0), after_start([370, 670, 970]));
        assert_eq!(taker_sends_of(&node, MAKERS_RAISED_CLAIM, 0), after_start([1_270]));
    }

    /// (h) The read of the secret from the maker payment's lock time on asks the finality once per read, with a search
    /// of the taker payment: it finds the raised claim, and once that answers final the read backs off, and the raised
    /// claim is passed on as final, so the wait for the claim of the maker payment does not search again. The read
    /// itself keeps reading the claim it was given. A read that ends while the raised claim is not final passes the
    /// raised claim on: it is the one sent again while later searches find no claim.
    #[test]
    fn f8_the_secret_read_from_the_lock_time_finds_the_raised_claim_and_passes_it_on() {
        let (raised_from, raised_final_from) = (MAKER_LOCK + 1_000, MAKER_LOCK + 3_000);
        let (node, reads) = secret_read_node(MAKER_LOCK + 20_000);
        raised_claim(&node, START + 14_000, raised_from, raised_final_from);
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        assert!(node
            .taker
            .secret_reads
            .lock()
            .unwrap()
            .iter()
            .all(|claim| claim == MAKERS_CLAIM));
        let reads = reads.lock().unwrap().clone();
        assert_eq!(reads[0], CLAIM_DEADLINE, "the read starts with the first claim");
        let reads = from_lock(reads);
        let open: Vec<u64> = reads
            .iter()
            .copied()
            .take_while(|at| *at <= raised_final_from)
            .collect();
        assert_eq!(*open.last().unwrap(), raised_final_from);
        assert!(gaps(&open).iter().all(|gap| *gap == 300), "{open:?}");
        let backed_off: Vec<u64> = reads[open.len() - 1..].to_vec();
        assert_eq!(gaps(&backed_off), doubling(300, 3_600, backed_off.len())[1..]);
        let looks = taker_looks_from(&node, MAKER_LOCK);
        let looked: Vec<u64> = looks.iter().map(|(at, _)| *at).collect();
        assert_eq!(looked, open, "one look per read up to the final answer");
        assert!(looks.iter().all(|(at, tx)| tx
            == if *at < raised_from {
                MAKERS_CLAIM
            } else {
                MAKERS_RAISED_CLAIM
            }));
        assert_eq!(
            from_lock(searches(&node)),
            open,
            "one search per read, none after the final answer"
        );
        let claimed_at = *reads.last().unwrap();
        assert_eq!(*node.maker.sent.lock().unwrap(), [(claimed_at, claim_with_secret())]);
        assert_eq!(node.clock.now(), claimed_at);

        // The read ends while the raised claim is not final; the searches after it find no claim until it is final.
        let (node, _) = secret_read_node(MAKER_LOCK + 2_000);
        raised_claim(&node, START + 14_000, raised_from, MAKER_LOCK + 4_000);
        let mut scripted = std::mem::replace(
            &mut *node.taker.taker_search.lock().unwrap(),
            Box::new(|_, _| spend(Spend::NotSpent)),
        );
        *node.taker.taker_search.lock().unwrap() =
            Box::new(
                move |now, calls| match (MAKER_LOCK + 2_000..MAKER_LOCK + 4_000).contains(&now) {
                    true => spend(Spend::Undetermined(undetermined_read())),
                    false => scripted(now, calls),
                },
            );
        assert_eq!(node.run(), Some(WatcherResult::ClaimedByWatcher));
        let claimed_at = MAKER_LOCK + 2_100;
        assert_eq!(*node.maker.sent.lock().unwrap(), [(claimed_at, claim_with_secret())]);
        assert_eq!(
            taker_sends_of(&node, MAKERS_RAISED_CLAIM, claimed_at),
            (1..=6).map(|k| claimed_at + 300 * k).collect::<Vec<u64>>()
        );
        assert!(taker_sends_of(&node, MAKERS_CLAIM, claimed_at).is_empty());
        assert_eq!(node.clock.now(), MAKER_LOCK + 4_200);
    }
}
