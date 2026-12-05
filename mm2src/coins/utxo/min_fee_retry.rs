//! A send refused for a fee below the node's minimum is sent once more at a raised rate (CRD ch.38 R38.6.6o).
//!
//! The pure part of the rule lives here: recognizing the refusal and the minimum it names (items 1 and 2), the
//! retry rate (items 4 and 5), the kept rate (item 8), the switch (item 9) and the texts (item 10). The callers
//! (the wallet sends of `utxo.rs`, the QRC20 contract-call send and the four legacy HTLC spends) build, sign and
//! broadcast; they ask a [`MinFeePlan`] what to do after a refusal.

use super::{ActualTxFee, TxFee, UtxoCoinFields, UtxoTx, UtxoTxGenerationOps};
use crate::utxo::rpc_clients::{EstimateFeeMethod, UnspentInfo, UtxoRpcClientEnum};
use crate::utxo::utxo_common::UtxoTxBuilder;
use crate::{TransactionEnum, TransactionErr};
use common::log::warn;
use common::now_ms;
use futures::compat::Future01CompatExt;
use serialization::{serialize, serialize_with_flags, SERIALIZE_TRANSACTION_WITNESS};
use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex};

/// The configuration key of the switch, in a coin's entry and at the top level of the node's configuration.
pub const MIN_FEE_RETRY_KEY: &str = "min_fee_retry";

/// How long a raised rate is kept (item 8), in milliseconds.
pub const KEPT_RATE_LIFETIME_MS: u64 = 60 * 60 * 1000;

/// The retry rate is limited to this multiple of the coin's normal rate (item 4).
const RATE_LIMIT_FACTOR: u64 = 10;

const REFUSAL_PHRASES: [&str; 2] = ["min fee not met", "min relay fee not met"];

/// The raised rate a coin keeps after an accepted retry, and the switch (CRD ch.38 R38.6.6o items 8 and 9).
///
/// It is held in memory only, per coin instance: a coin that is activated again starts without one. The clock is
/// in milliseconds; a clock that steps back makes the kept rate expired, never younger.
#[derive(Clone)]
pub struct MinFeeRetry {
    enabled: bool,
    kept: Arc<Mutex<Option<KeptRate>>>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

#[derive(Clone, Copy)]
struct KeptRate {
    rate_per_kb: u64,
    kept_at_ms: u64,
}

impl fmt::Debug for MinFeeRetry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MinFeeRetry")
            .field("enabled", &self.enabled)
            .field("kept_rate_per_kb", &self.kept_rate())
            .finish()
    }
}

impl MinFeeRetry {
    /// The state of a coin on the wall clock.
    pub fn new(enabled: bool) -> MinFeeRetry { MinFeeRetry::with_clock(enabled, now_ms) }

    /// The state of a coin on the given clock, in milliseconds.
    pub fn with_clock(enabled: bool, clock: impl Fn() -> u64 + Send + Sync + 'static) -> MinFeeRetry {
        MinFeeRetry {
            enabled,
            kept: Arc::new(Mutex::new(None)),
            clock: Arc::new(clock),
        }
    }

    /// Item 9: whether the retry is switched on for the coin.
    pub fn enabled(&self) -> bool { self.enabled }

    fn kept_guard(&self) -> std::sync::MutexGuard<'_, Option<KeptRate>> {
        self.kept.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Item 8: the kept rate in base units per kilobyte, while it is younger than 60 minutes.
    pub fn kept_rate(&self) -> Option<u64> {
        let kept = (*self.kept_guard())?;
        let age = (self.clock)().checked_sub(kept.kept_at_ms)?;
        (age < KEPT_RATE_LIFETIME_MS).then_some(kept.rate_per_kb)
    }

    /// Item 8: keeps `rate_per_kb` for 60 minutes from now, replacing any kept rate.
    pub fn keep(&self, rate_per_kb: u64) {
        *self.kept_guard() = Some(KeptRate {
            rate_per_kb,
            kept_at_ms: (self.clock)(),
        });
    }
}

/// Item 9: the switch of a coin. The coin's own key wins over the top-level key (`node_switch`, `None` when the
/// node's configuration has none); the default is on. A value that is not a boolean is ignored, like the other
/// boolean keys of a coin's entry.
pub fn min_fee_retry_enabled(coin_conf: &serde_json::Value, node_switch: Option<bool>) -> bool {
    coin_conf
        .get(MIN_FEE_RETRY_KEY)
        .and_then(serde_json::Value::as_bool)
        .or(node_switch)
        .unwrap_or(true)
}

/// What a refusal said (items 1 and 2).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MinFeeRefusal {
    /// The fee in base units the chain node asks for, `b` of `<a> < <b>`; `None` when the message names no
    /// minimum (no two numbers, or `b` not above `a`).
    pub named_fee: Option<u64>,
}

/// Item 1: recognizes a refusal for a fee below the node's minimum in the message of a failed broadcast, and
/// item 2: the minimum it names.
pub fn parse_refusal(message: &str) -> Option<MinFeeRefusal> {
    // ASCII lowercasing keeps every byte offset.
    let lowered = message.to_ascii_lowercase();
    let after = REFUSAL_PHRASES
        .iter()
        .filter_map(|phrase| lowered.find(phrase).map(|at| at + phrase.len()))
        .min()?;
    Some(MinFeeRefusal {
        named_fee: named_fee_after_phrase(&lowered[after..]),
    })
}

/// `<a> < <b>` right after the phrase, past separators only; `Some(b)` when `b` is above `a`.
fn named_fee_after_phrase(rest: &str) -> Option<u64> {
    let rest = rest.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
    let (a, rest) = take_number(rest)?;
    let rest = rest.trim_start().strip_prefix('<')?.trim_start();
    let (b, _) = take_number(rest)?;
    (b > a).then_some(b)
}

fn take_number(text: &str) -> Option<(u64, &str)> {
    let end = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
    let (digits, rest) = text.split_at(end);
    Some((digits.parse().ok()?, rest))
}

/// Item 2: the rate in base units per kilobyte of a refused transaction of `size` bytes whose chain node asks
/// for `named_fee`: `ceil(named_fee * 1000 / size)`. `None` for a size of zero or a rate that does not fit.
pub fn named_rate(named_fee: u64, size: u64) -> Option<u64> {
    if size == 0 {
        return None;
    }
    let rate = (u128::from(named_fee) * 1000).div_ceil(u128::from(size));
    u64::try_from(rate).ok()
}

/// Item 3: the estimate `e` (coin units per kilobyte) as base units per kilobyte, `floor(e * 10^decimals)`.
/// `None` for a value that is not positive, not finite, or does not fit.
pub fn estimate_to_base_units(estimate: f64, decimals: u8) -> Option<u64> {
    if !estimate.is_finite() || estimate <= 0. {
        return None;
    }
    let base_units = (estimate * 10f64.powi(i32::from(decimals))).floor();
    // 2^64 as a float is exact; anything at or above it does not fit.
    if base_units < 1. || base_units >= 18_446_744_073_709_551_616. {
        return None;
    }
    Some(base_units as u64)
}

/// The inputs of the retry decision, all in base units per kilobyte.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RateInputs {
    /// The rate the refused transaction was built with.
    pub used_rate: u64,
    /// The coin's normal rate (item 4).
    pub normal_rate: u64,
    /// The rate the refusal names (item 2).
    pub named_rate: Option<u64>,
    /// The fresh estimate (item 3).
    pub estimate: Option<u64>,
}

/// The outcome of the rate decision (items 4 and 5).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetryDecision {
    /// Send again at `rate`.
    Retry { rate: u64 },
    /// The named rate itself is above the limit.
    NamedAboveLimit { named_rate: u64, limit: u64 },
    /// There is neither an estimate nor a named minimum.
    NoMinimumNoEstimate,
    /// The retry rate is not above the rate the refused transaction was built with, and the refusal names a
    /// minimum (one that names none gives `NoMinimumNoEstimate`).
    NotAboveUsed,
}

/// Items 4 and 5 (the rate part): the retry rate, or the reason for none.
pub fn decide_retry_rate(inputs: RateInputs) -> RetryDecision {
    let limit = inputs.normal_rate.saturating_mul(RATE_LIMIT_FACTOR);
    if let Some(named) = inputs.named_rate {
        if named > limit {
            return RetryDecision::NamedAboveLimit {
                named_rate: named,
                limit,
            };
        }
    }
    let raised_named = inputs.named_rate.map(|named| {
        let raised = (u128::from(named) * 5).div_ceil(4);
        u64::try_from(raised).unwrap_or(u64::MAX)
    });
    let candidate = match (inputs.estimate, raised_named) {
        (Some(estimate), Some(raised)) => estimate.max(raised),
        (Some(value), None) | (None, Some(value)) => value,
        (None, None) => return RetryDecision::NoMinimumNoEstimate,
    };
    let rate = candidate.min(limit);
    if rate <= inputs.used_rate {
        // A refusal that names no minimum, with an estimate that does not help, is as good as no figure (item 10).
        return match inputs.named_rate {
            Some(_) => RetryDecision::NotAboveUsed,
            None => RetryDecision::NoMinimumNoEstimate,
        };
    }
    RetryDecision::Retry { rate }
}

/// The clause that item 10 appends to the error of a send that the rule applied to and that still failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MinFeeEnd {
    NamedAboveLimit {
        named_rate: u64,
        limit: u64,
    },
    NoMinimumNoEstimate,
    /// The raised fee of an HTLC spend would leave less than the dust amount (or not be below the HTLC value).
    Dust,
    RefusedAgain {
        retry_rate: u64,
    },
    CouldNotBuild {
        retry_rate: u64,
    },
}

impl MinFeeEnd {
    /// The clause, with its leading space.
    pub fn clause(&self) -> String {
        match self {
            MinFeeEnd::NamedAboveLimit { named_rate, limit } => format!(
                " (fee below the node's minimum: the node asks for {named_rate} base units per kilobyte, the limit is {limit})"
            ),
            MinFeeEnd::NoMinimumNoEstimate => {
                " (fee below the node's minimum: the node names no minimum and the server gave no usable fee estimate)"
                    .to_owned()
            },
            MinFeeEnd::Dust => {
                " (fee below the node's minimum: the raised fee would leave less than the dust amount)".to_owned()
            },
            MinFeeEnd::RefusedAgain { retry_rate } => format!(
                " (fee below the node's minimum: sent again at {retry_rate} base units per kilobyte and refused again)"
            ),
            MinFeeEnd::CouldNotBuild { retry_rate } => format!(
                " (fee below the node's minimum: could not be built again at {retry_rate} base units per kilobyte)"
            ),
        }
    }
}

/// Appends the clause of `end` to the text of a send error.
pub fn error_with_clause(err: TransactionErr, end: MinFeeEnd) -> TransactionErr {
    let clause = end.clause();
    match err {
        TransactionErr::TxRecoverable(tx, mut text) => {
            text.push_str(&clause);
            TransactionErr::TxRecoverable(tx, text)
        },
        TransactionErr::Plain(mut text) => {
            text.push_str(&clause);
            TransactionErr::Plain(text)
        },
        // An error of another kind (an EVM one) never comes out of a UTXO send.
        other => other,
    }
}

/// How a send is built (CRD ch.38 R38.6.6o items 6 and 8).
#[derive(Clone, Copy, Debug)]
pub enum SendRate {
    /// The first attempt: the coin's normal fee, raised to the kept rate when there is one.
    First { kept_rate: Option<u64> },
    /// The retry: exactly this fee.
    Retry(ActualTxFee),
}

impl SendRate {
    /// Applies the rate to a transaction builder.
    pub fn apply<'a, T>(self, builder: UtxoTxBuilder<'a, T>) -> UtxoTxBuilder<'a, T>
    where
        T: AsRef<UtxoCoinFields> + UtxoTxGenerationOps,
    {
        match self {
            SendRate::First { kept_rate } => builder.with_rate_floor(kept_rate),
            SendRate::Retry(fee) => builder.with_fee(fee),
        }
    }
}

/// A transaction built and signed for a send.
pub struct BuiltSend {
    pub tx: UtxoTx,
    /// The unspents it spends, for the record of spent outputs.
    pub spent: Vec<UnspentInfo>,
    /// The coin's normal fee of this send (item 4: the normal rate `N`), before any kept rate.
    pub normal_fee: ActualTxFee,
}

/// Why a send could not be built.
pub enum BuildFailure {
    /// The raised fee of an HTLC spend would leave less than the dust amount, or not be below the HTLC value
    /// (item 5). Only a retry can fail so.
    Dust,
    Failed(TransactionErr),
}

impl BuildFailure {
    fn into_error(self) -> TransactionErr {
        match self {
            BuildFailure::Dust => TransactionErr::Plain(
                "the raised fee of the transaction would leave less than the dust amount".to_owned(),
            ),
            BuildFailure::Failed(err) => err,
        }
    }
}

impl From<TransactionErr> for BuildFailure {
    fn from(err: TransactionErr) -> Self { BuildFailure::Failed(err) }
}

/// The send of CRD ch.38 R38.6.6o: builds and signs with `build`, broadcasts with `broadcast` (its error is the
/// text of the failure, ready to be the text of the send error), and on a refusal for a fee below the node's
/// minimum builds and broadcasts once more at the retry rate. Returns the transaction the backend accepted and
/// the unspents it spends; the caller enters them in the record of spent outputs.
///
/// With `retry` false, or the retry switched off for the coin, the first refusal is the error, as before the rule.
pub async fn send_with_min_fee_retry<Build, BuildFut, Broadcast, BroadcastFut>(
    coin: &UtxoCoinFields,
    retry: bool,
    build: Build,
    broadcast: Broadcast,
) -> Result<(UtxoTx, Vec<UnspentInfo>), TransactionErr>
where
    Build: Fn(SendRate) -> BuildFut,
    BuildFut: Future<Output = Result<BuiltSend, BuildFailure>>,
    Broadcast: Fn(UtxoTx) -> BroadcastFut,
    BroadcastFut: Future<Output = Result<(), String>>,
{
    let refused_error =
        |tx: &UtxoTx, message: String| TransactionErr::TxRecoverable(TransactionEnum::from(tx.clone()), message);
    let retry = retry && coin.conf.min_fee_retry.enabled();
    let kept_rate = if retry {
        coin.conf.min_fee_retry.kept_rate()
    } else {
        None
    };
    // Item 8: a first attempt that cannot be built at the kept rate is built at the normal rate instead.
    let (first, kept_rate) = match (kept_rate, build(SendRate::First { kept_rate }).await) {
        (_, Ok(first)) => (first, kept_rate),
        (Some(_), Err(_)) => (
            build(SendRate::First { kept_rate: None })
                .await
                .map_err(BuildFailure::into_error)?,
            None,
        ),
        (None, Err(failure)) => return Err(failure.into_error()),
    };
    let message = match broadcast(first.tx.clone()).await {
        Ok(()) => return Ok((first.tx, first.spent)),
        Err(message) => message,
    };
    if !retry {
        return Err(refused_error(&first.tx, message));
    }
    let plan = MinFeePlan::new(coin, first.normal_fee, kept_rate);
    let due = match plan.after_refusal(&message, &first.tx).await {
        Ok(due) => due,
        Err(None) => return Err(refused_error(&first.tx, message)),
        Err(Some(end)) => return Err(error_with_clause(refused_error(&first.tx, message), end)),
    };
    let second = match build(SendRate::Retry(due.fee)).await {
        Ok(second) => second,
        Err(BuildFailure::Dust) => return Err(error_with_clause(refused_error(&first.tx, message), MinFeeEnd::Dust)),
        Err(BuildFailure::Failed(err)) => {
            return Err(error_with_clause(err, MinFeeEnd::CouldNotBuild {
                retry_rate: due.retry_rate,
            }))
        },
    };
    plan.announce(&due);
    match broadcast(second.tx.clone()).await {
        Ok(()) => {
            plan.accepted(&due);
            Ok((second.tx, second.spent))
        },
        Err(message) => Err(error_with_clause(
            refused_error(&second.tx, message),
            MinFeeEnd::RefusedAgain {
                retry_rate: due.retry_rate,
            },
        )),
    }
}

/// The size of a transaction as CRD ch.38 R38.6.6b counts it: its serialized length, or its virtual size when it
/// carries witness data.
pub fn refused_tx_size(tx: &UtxoTx) -> u64 {
    let base = serialize(tx).len();
    let size = if tx.has_witness() {
        let total = serialize_with_flags(tx, SERIALIZE_TRANSACTION_WITNESS).len();
        (base * 3 + total).div_ceil(4)
    } else {
        base
    };
    size as u64
}

/// `fee` with its rate replaced by `rate`, the variant kept; `None` for the ZIP 317 rule, which has no rate.
pub fn fee_with_rate(fee: &ActualTxFee, rate: u64) -> Option<ActualTxFee> {
    match fee {
        ActualTxFee::Dynamic(_) => Some(ActualTxFee::Dynamic(rate)),
        ActualTxFee::FixedPerKb(_) => Some(ActualTxFee::FixedPerKb(rate)),
        ActualTxFee::FixedPerStartedKb(_) => Some(ActualTxFee::FixedPerStartedKb(rate)),
        ActualTxFee::Zip317 { .. } => None,
    }
}

/// Item 8: `fee` at the larger of its rate and the kept rate; unchanged for the ZIP 317 rule and without a kept rate.
pub fn raise_to_kept_rate(fee: ActualTxFee, kept_rate: Option<u64>) -> ActualTxFee {
    match (kept_rate, fee.rate_per_kb()) {
        (Some(kept), Some(rate)) if kept > rate => fee_with_rate(&fee, kept).unwrap_or(fee),
        _ => fee,
    }
}

/// A retry that is due: the fee to build it with and the two rates of the WARN line.
#[derive(Clone, Copy, Debug)]
pub struct DueRetry {
    pub fee: ActualTxFee,
    pub used_rate: u64,
    pub retry_rate: u64,
}

/// The rate handling of one send (CRD ch.38 R38.6.6o): made from the coin and the normal fee of the send, it
/// gives the fee of the first attempt (item 8), decides after a refusal (items 1 to 5) and keeps the rate of an
/// accepted retry.
pub struct MinFeePlan<'a> {
    coin: &'a UtxoCoinFields,
    normal_fee: ActualTxFee,
    used_fee: ActualTxFee,
}

impl<'a> MinFeePlan<'a> {
    /// `normal_fee` is the coin's normal fee for this send: the fixed one, or the estimate read for it.
    /// `kept_rate` is [`MinFeeRetry::kept_rate`] as read once for this send. The first attempt is built at the
    /// larger of the normal rate and the kept one (item 8).
    pub fn new(coin: &'a UtxoCoinFields, normal_fee: ActualTxFee, kept_rate: Option<u64>) -> MinFeePlan<'a> {
        let used_fee = raise_to_kept_rate(normal_fee, kept_rate);
        MinFeePlan {
            coin,
            normal_fee,
            used_fee,
        }
    }

    /// The fee of the first attempt.
    pub fn first_fee(&self) -> ActualTxFee { self.used_fee }

    /// After a failed broadcast of `refused` with the error text `message`: `Ok` when a retry is due, `Err(None)`
    /// when the rule does not apply (the error stays as it is), `Err(Some(end))` when it applied and no retry is
    /// made (the error gets the clause).
    pub async fn after_refusal(&self, message: &str, refused: &UtxoTx) -> Result<DueRetry, Option<MinFeeEnd>> {
        if !self.coin.conf.min_fee_retry.enabled() {
            return Err(None);
        }
        let (Some(used_rate), Some(normal_rate)) = (self.used_fee.rate_per_kb(), self.normal_fee.rate_per_kb()) else {
            // The ZIP 317 rule has no rate to raise.
            return Err(None);
        };
        let refusal = parse_refusal(message).ok_or(None)?;
        let named = refusal
            .named_fee
            .and_then(|fee| named_rate(fee, refused_tx_size(refused)));
        let estimate = read_estimate(self.coin).await;
        let decision = decide_retry_rate(RateInputs {
            used_rate,
            normal_rate,
            named_rate: named,
            estimate,
        });
        match decision {
            RetryDecision::Retry { rate } => {
                let fee = fee_with_rate(&self.used_fee, rate).ok_or(None)?;
                Ok(DueRetry {
                    fee,
                    used_rate,
                    retry_rate: rate,
                })
            },
            RetryDecision::NamedAboveLimit { named_rate, limit } => {
                Err(Some(MinFeeEnd::NamedAboveLimit { named_rate, limit }))
            },
            RetryDecision::NoMinimumNoEstimate => Err(Some(MinFeeEnd::NoMinimumNoEstimate)),
            RetryDecision::NotAboveUsed => Err(None),
        }
    }

    /// Item 10: the WARN line of a retry that is made. It carries rates only.
    pub fn announce(&self, due: &DueRetry) {
        warn!(
            "{}: a transaction was refused for a fee below the node's minimum; sending it again at {} instead of {} base units per kilobyte",
            self.coin.conf.ticker, due.retry_rate, due.used_rate
        );
    }

    /// Item 8: the backend accepted the retry, so its rate is kept for 60 minutes.
    pub fn accepted(&self, due: &DueRetry) { self.coin.conf.min_fee_retry.keep(due.retry_rate); }
}

/// Item 3: the backend's fee estimate, read once, afresh (not through the request-scoped cache), with the coin's
/// own `estimate_fee_blocks` and `estimate_fee_mode`. `None` for an error answer, a value that is not positive,
/// or a backend that has no estimate (lightwalletd).
async fn read_estimate(coin: &UtxoCoinFields) -> Option<u64> {
    let blocks = coin.conf.estimate_fee_blocks;
    let mode = &coin.conf.estimate_fee_mode;
    let estimate = match &coin.rpc_client {
        UtxoRpcClientEnum::Electrum(client) => client.estimate_fee(mode, blocks).compat().await.ok()?,
        UtxoRpcClientEnum::Native(client) => {
            let detected;
            let method = match &coin.tx_fee {
                TxFee::Dynamic(method) => method,
                _ => {
                    detected = client.detect_fee_method().compat().await.ok()?;
                    &detected
                },
            };
            match method {
                EstimateFeeMethod::Standard => client.estimate_fee(blocks).compat().await.ok()?,
                EstimateFeeMethod::SmartFee => client.estimate_smart_fee(mode, blocks).compat().await.ok()?.fee_rate,
            }
        },
        #[cfg(not(target_arch = "wasm32"))]
        UtxoRpcClientEnum::LightWalletD(_) => return None,
    };
    estimate_to_base_units(estimate, coin.decimals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const DASH_TEXT: &str = "the transaction was rejected by network rules.\n\nmempool min fee not met, 226 < 704\n[0100000001e9a54be30d6481d6e4b9e943cfb8d7e7b908c6909d762c59f94b6b23533bbe32020000006b48304502210090aee99e16f23fc319aeb9da598593c627cc1511175ba516096718a9d8bf2c0f02206ad8e1edc668d9c318fef16cc2f778d11f628034e9f70940d9cf4ee0ad1c8ea3012103bfea49a6f8e2a662db6bed70f9b93005190af8f261af005568788d30953d1e09ffffffff0246b20000000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88acc8970100000000001976a9149abd5c14afcfa823c3f883bc7b2af8ee100b912e88acad42126b]";

    #[test]
    fn t38_6_6o_1_the_refusal_texts() {
        assert_eq!(parse_refusal(DASH_TEXT), Some(MinFeeRefusal { named_fee: Some(704) }));
        // The same text as the Debug form of an error, where the line breaks are escaped.
        let debug_text = format!("{DASH_TEXT:?}");
        assert_eq!(parse_refusal(&debug_text), Some(MinFeeRefusal { named_fee: Some(704) }));
        assert_eq!(
            parse_refusal("min relay fee not met, 100 < 226"),
            Some(MinFeeRefusal { named_fee: Some(226) })
        );
        assert_eq!(
            parse_refusal("Mempool MIN FEE NOT MET, 226 < 704"),
            Some(MinFeeRefusal { named_fee: Some(704) })
        );
        assert_eq!(
            parse_refusal("66: mempool min fee not met"),
            Some(MinFeeRefusal { named_fee: None })
        );
        assert_eq!(
            parse_refusal("mempool min fee not met (code 66)"),
            Some(MinFeeRefusal { named_fee: None })
        );
        // `b` not above `a` names no minimum.
        assert_eq!(
            parse_refusal("min fee not met, 704 < 704"),
            Some(MinFeeRefusal { named_fee: None })
        );
        assert_eq!(
            parse_refusal("min fee not met, 800 < 704"),
            Some(MinFeeRefusal { named_fee: None })
        );
        // A number that does not fit names no minimum.
        assert_eq!(
            parse_refusal("min fee not met, 1 < 99999999999999999999999"),
            Some(MinFeeRefusal { named_fee: None })
        );
        for other in [
            "bad-txns-inputs-missingorspent",
            "txn-mempool-conflict",
            "insufficient fee",
            "",
        ] {
            assert_eq!(parse_refusal(other), None, "{other}");
        }
    }

    #[test]
    fn t38_6_6o_1_the_dash_transaction_hex_is_not_read_as_numbers() {
        // The two numbers follow the phrase; the hex digits that follow them are not a third number.
        let text = "mempool min fee not met, 226 < 704\n[0100000001e9a5]";
        assert_eq!(parse_refusal(text), Some(MinFeeRefusal { named_fee: Some(704) }));
        // Digits of the hex before the phrase do not count either.
        let text = "[0100000001 < 99] mempool min fee not met";
        assert_eq!(parse_refusal(text), Some(MinFeeRefusal { named_fee: None }));
    }

    #[test]
    fn the_named_rate_is_the_fee_per_kilobyte_rounded_up() {
        assert_eq!(named_rate(704, 226), Some(3116));
        assert_eq!(named_rate(226, 226), Some(1000));
        assert_eq!(named_rate(1, 3), Some(334));
        assert_eq!(named_rate(704, 0), None);
        assert_eq!(named_rate(u64::MAX, 1), None);
    }

    #[test]
    fn the_estimate_is_floored_to_base_units_and_must_be_positive() {
        assert_eq!(estimate_to_base_units(0.00053202, 8), Some(53202));
        assert_eq!(estimate_to_base_units(0.0, 8), None);
        assert_eq!(estimate_to_base_units(-1.0, 8), None);
        assert_eq!(estimate_to_base_units(f64::NAN, 8), None);
        assert_eq!(estimate_to_base_units(f64::INFINITY, 8), None);
        assert_eq!(estimate_to_base_units(0.000000001, 8), None);
        assert_eq!(estimate_to_base_units(1e30, 8), None);
    }

    fn fixed(named: Option<u64>, estimate: Option<u64>) -> RetryDecision {
        decide_retry_rate(RateInputs {
            used_rate: 1000,
            normal_rate: 1000,
            named_rate: named,
            estimate,
        })
    }

    #[test]
    fn t38_6_6o_2_the_rate() {
        let named = named_rate(704, 226);
        assert_eq!(fixed(named, Some(53_202)), RetryDecision::Retry { rate: 10_000 });
        assert_eq!(fixed(named, None), RetryDecision::Retry { rate: 3_895 });
        assert_eq!(fixed(None, Some(4_689)), RetryDecision::Retry { rate: 4_689 });
        assert_eq!(fixed(Some(9_000), None), RetryDecision::Retry { rate: 10_000 });
        assert_eq!(fixed(Some(12_000), None), RetryDecision::NamedAboveLimit {
            named_rate: 12_000,
            limit: 10_000
        });
        assert_eq!(fixed(None, None), RetryDecision::NoMinimumNoEstimate);
        assert_eq!(fixed(None, Some(500)), RetryDecision::NoMinimumNoEstimate);
        // A dynamic coin whose refused transaction was built at 2,000.
        assert_eq!(
            decide_retry_rate(RateInputs {
                used_rate: 2_000,
                normal_rate: 2_000,
                named_rate: Some(3_000),
                estimate: Some(2_500),
            }),
            RetryDecision::Retry { rate: 3_750 }
        );
        assert_eq!(
            decide_retry_rate(RateInputs {
                used_rate: 2_000,
                normal_rate: 2_000,
                named_rate: Some(20_001),
                estimate: Some(2_500),
            }),
            RetryDecision::NamedAboveLimit {
                named_rate: 20_001,
                limit: 20_000
            }
        );
    }

    #[test]
    fn a_kept_rate_is_the_used_rate_while_the_limit_stays_on_the_normal_rate() {
        let decide = |used_rate, named_rate, estimate| {
            decide_retry_rate(RateInputs {
                used_rate,
                normal_rate: 1_000,
                named_rate,
                estimate,
            })
        };
        // Kept 4,000; the refusal names 3,800 -> raised 4,750.
        assert_eq!(decide(4_000, Some(3_800), None), RetryDecision::Retry { rate: 4_750 });
        // The limit is still 10,000, so nothing above the kept rate is left to ask for.
        assert_eq!(decide(10_000, Some(9_000), None), RetryDecision::NotAboveUsed);
    }

    #[test]
    fn the_clauses_read_as_the_rule_has_them() {
        assert_eq!(
            MinFeeEnd::NamedAboveLimit {
                named_rate: 12_000,
                limit: 10_000
            }
            .clause(),
            " (fee below the node's minimum: the node asks for 12000 base units per kilobyte, the limit is 10000)"
        );
        assert_eq!(
            MinFeeEnd::NoMinimumNoEstimate.clause(),
            " (fee below the node's minimum: the node names no minimum and the server gave no usable fee estimate)"
        );
        assert_eq!(
            MinFeeEnd::Dust.clause(),
            " (fee below the node's minimum: the raised fee would leave less than the dust amount)"
        );
        assert_eq!(
            MinFeeEnd::RefusedAgain { retry_rate: 3_895 }.clause(),
            " (fee below the node's minimum: sent again at 3895 base units per kilobyte and refused again)"
        );
        assert_eq!(
            MinFeeEnd::CouldNotBuild { retry_rate: 3_895 }.clause(),
            " (fee below the node's minimum: could not be built again at 3895 base units per kilobyte)"
        );
    }

    #[test]
    fn the_clause_is_appended_to_the_text_of_either_error_kind() {
        let err = error_with_clause(TransactionErr::Plain("boom".to_owned()), MinFeeEnd::Dust);
        assert_eq!(
            err.get_plain_text_format(),
            "boom (fee below the node's minimum: the raised fee would leave less than the dust amount)"
        );
    }

    #[test]
    fn t38_6_6o_6_the_switch_is_on_by_default_and_the_coins_key_wins() {
        use serde_json::json;
        assert!(min_fee_retry_enabled(&json!({}), None));
        assert!(!min_fee_retry_enabled(&json!({ "min_fee_retry": false }), None));
        assert!(!min_fee_retry_enabled(&json!({}), Some(false)));
        assert!(min_fee_retry_enabled(&json!({ "min_fee_retry": true }), Some(false)));
        assert!(!min_fee_retry_enabled(&json!({ "min_fee_retry": false }), Some(true)));
    }

    #[test]
    fn t38_6_6o_5_the_kept_rate_lives_for_sixty_minutes_of_the_clock() {
        let now = Arc::new(AtomicU64::new(1_000_000));
        let clock = now.clone();
        let state = MinFeeRetry::with_clock(true, move || clock.load(Ordering::SeqCst));
        assert_eq!(state.kept_rate(), None);
        state.keep(10_000);
        assert_eq!(state.kept_rate(), Some(10_000));
        now.fetch_add(KEPT_RATE_LIFETIME_MS - 1, Ordering::SeqCst);
        assert_eq!(state.kept_rate(), Some(10_000));
        // A rate kept again replaces the old one and starts the 60 minutes again.
        state.keep(5_000);
        now.fetch_add(KEPT_RATE_LIFETIME_MS - 1, Ordering::SeqCst);
        assert_eq!(state.kept_rate(), Some(5_000));
        now.fetch_add(1, Ordering::SeqCst);
        assert_eq!(state.kept_rate(), None);
        // A clock that steps back makes it expired, never younger.
        state.keep(7_000);
        now.store(1, Ordering::SeqCst);
        assert_eq!(state.kept_rate(), None);
    }

    #[test]
    fn a_fee_keeps_its_variant_when_the_rate_is_replaced() {
        assert_eq!(
            fee_with_rate(&ActualTxFee::Dynamic(1), 9),
            Some(ActualTxFee::Dynamic(9))
        );
        assert_eq!(
            fee_with_rate(&ActualTxFee::FixedPerKb(1), 9),
            Some(ActualTxFee::FixedPerKb(9))
        );
        assert_eq!(
            fee_with_rate(&ActualTxFee::FixedPerStartedKb(1), 9),
            Some(ActualTxFee::FixedPerStartedKb(9))
        );
        assert_eq!(fee_with_rate(&ActualTxFee::Zip317 { legacy_rate_per_kb: 1 }, 9), None);
    }
}
