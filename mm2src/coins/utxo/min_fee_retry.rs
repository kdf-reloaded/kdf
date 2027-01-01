//! A send refused for a fee below the node's minimum is sent again at a raised rate (CRD ch.38 R38.6.6o): once when
//! the refusal names the minimum, in up to two steps when it names none.
//!
//! The pure part of the rule lives here: recognizing the refusal and the minimum it names (items 1 and 2), the
//! retry rates (items 4 and 5), the kept rate (item 8), the switch (item 9) and the texts (item 10). The callers
//! (the wallet sends of `utxo.rs`, the QRC20 contract-call send and the four legacy HTLC spends) build, sign and
//! broadcast; they ask a [`MinFeePlan`] what to do after a refusal.
//!
//! The text `insufficient fee` alone can also mean that a conflicting transaction waits in the node's mempool. A send
//! for which that matters gives an [`InputCheck`], and is sent again only while its inputs are unspent.

use super::{electrum_p2pk_lookup, output_script, ActualTxFee, RecentlySpentOutPoints, TxFee, UtxoAddressFormat,
            UtxoCoinFields, UtxoTx, UtxoTxGenerationOps};
use crate::saved_fee::starts_as_not_saved;
use crate::utxo::rpc_clients::{EstimateFeeMethod, UnspentInfo, UtxoRpcClientEnum, UtxoRpcClientOps};
use crate::utxo::utxo_common::UtxoTxBuilder;
use crate::{TransactionEnum, TransactionErr};
use chain::OutPoint;
use common::log::warn;
use common::now_ms;
use futures::compat::Future01CompatExt;
use kdf_crypto::dhash160;
use keys::{Address, Type as ScriptType};
use script::Script;
use serialization::{serialize, serialize_with_flags, SERIALIZE_TRANSACTION_WITNESS};
use std::collections::HashSet;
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

/// The refusal that does not say whether the fee is below the node's minimum or below that of a conflicting
/// transaction in its mempool.
const BARE_REFUSAL_PHRASE: &str = "insufficient fee";

/// After [`BARE_REFUSAL_PHRASE`], this word says that the node compared the fee with a conflicting transaction.
const REPLACEMENT_WORD: &str = "replacement";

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
    /// Whether the message has only the text `insufficient fee`, which a conflicting transaction in the node's
    /// mempool can give too.
    pub bare: bool,
}

/// Item 1: recognizes a refusal for a fee below the node's minimum in the message of a failed broadcast, and
/// item 2: the minimum it names.
pub fn parse_refusal(message: &str) -> Option<MinFeeRefusal> {
    // ASCII lowercasing keeps every byte offset.
    let lowered = message.to_ascii_lowercase();
    let after_phrase = |phrase: &str| lowered.find(phrase).map(|at| &lowered[at + phrase.len()..]);
    // The earliest phrase leaves the longest rest.
    let explicit = REFUSAL_PHRASES
        .iter()
        .filter_map(|phrase| after_phrase(phrase))
        .max_by_key(|rest| rest.len());
    if let Some(rest) = explicit {
        return Some(MinFeeRefusal {
            named_fee: named_fee_after_phrase(rest),
            bare: false,
        });
    }
    let rest = after_phrase(BARE_REFUSAL_PHRASE).filter(|rest| !rest.contains(REPLACEMENT_WORD))?;
    Some(MinFeeRefusal {
        named_fee: named_fee_after_phrase(rest),
        bare: true,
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

/// Item 4: the limit of the retry rate, for the coin's normal rate.
fn rate_limit(normal_rate: u64) -> u64 { normal_rate.saturating_mul(RATE_LIMIT_FACTOR) }

/// The inputs of the retry decision after a refusal that names a minimum, all in base units per kilobyte.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RateInputs {
    /// The rate the refused transaction was built with.
    pub used_rate: u64,
    /// The coin's normal rate (item 4).
    pub normal_rate: u64,
    /// The rate the refusal names (item 2).
    pub named_rate: u64,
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
    /// The retry rate is not above the rate the refused transaction was built with.
    NotAboveUsed,
}

/// Items 4 and 5 (the rate part) after a refusal that names a minimum: the retry rate, or the reason for none.
pub fn decide_retry_rate(inputs: RateInputs) -> RetryDecision {
    let limit = rate_limit(inputs.normal_rate);
    if inputs.named_rate > limit {
        return RetryDecision::NamedAboveLimit {
            named_rate: inputs.named_rate,
            limit,
        };
    }
    let raised = (u128::from(inputs.named_rate) * 5).div_ceil(4);
    let raised = u64::try_from(raised).unwrap_or(u64::MAX);
    let rate = raised.max(inputs.estimate.unwrap_or(0)).min(limit);
    if rate <= inputs.used_rate {
        return RetryDecision::NotAboveUsed;
    }
    RetryDecision::Retry { rate }
}

/// The rate of the first retry after a refusal that names no minimum: the larger of the estimate and the rate at
/// which a transaction of `size` bytes pays the normal rate for every started kilobyte, up to the limit.
pub fn first_step_rate(normal_rate: u64, size: u64, estimate: Option<u64>) -> u64 {
    let limit = rate_limit(normal_rate);
    let started_kilobytes_fee = u128::from(normal_rate) * u128::from(size.div_ceil(1000));
    let rate = (started_kilobytes_fee * 1000).div_ceil(u128::from(size.max(1)));
    u64::try_from(rate)
        .unwrap_or(limit)
        .max(estimate.unwrap_or(0))
        .min(limit)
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

/// The clause of [`MinFeeEnd::clause`] that closes the error text `text`, without its leading space; `None` when the
/// text does not close with one. The answer holds no other part of the text, which can name a server or hold a
/// transaction: a clause is recognized by its whole wording, and only its numbers are free.
pub fn closing_clause(text: &str) -> Option<String> {
    // The text with each run of digits replaced by one digit.
    let wording = |text: &str| {
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            if !c.is_ascii_digit() {
                out.push(c);
            } else if !out.ends_with('0') {
                out.push('0');
            }
        }
        out
    };
    [
        MinFeeEnd::NamedAboveLimit {
            named_rate: 0,
            limit: 0,
        },
        MinFeeEnd::NoMinimumNoEstimate,
        MinFeeEnd::Dust,
        MinFeeEnd::RefusedAgain { retry_rate: 0 },
        MinFeeEnd::CouldNotBuild { retry_rate: 0 },
    ]
    .iter()
    .find_map(|end| {
        let known = end.clause();
        let opening = &known[..known.find(':')?];
        let clause = &text[text.rfind(opening)?..];
        (wording(clause) == known).then(|| clause.trim_start().to_owned())
    })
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

/// What has to be unspent before a transaction refused with the text `insufficient fee` alone is sent again: that
/// text can also mean that a conflicting transaction waits in the node's mempool.
pub enum InputCheck<'a> {
    /// Nothing: the claims of an HTLC are sent again in any case.
    NotNeeded,
    /// The inputs of a send the wallet funds from `address`. `recently_spent` is the record whose guard the send
    /// holds, so the check must not lock it.
    Wallet {
        address: &'a Address,
        recently_spent: &'a RecentlySpentOutPoints,
    },
    /// The payment a refund spends, at its P2SH address.
    HtlcPayment { address: Address },
}

impl InputCheck<'_> {
    /// The check of a refund of the HTLC payment locked by `redeem_script`.
    pub fn htlc_payment(coin: &UtxoCoinFields, redeem_script: &Script) -> InputCheck<'static> {
        InputCheck::HtlcPayment {
            address: Address {
                prefix: coin.conf.p2sh_addr_prefix,
                t_addr_prefix: coin.conf.p2sh_t_addr_prefix,
                hash: dhash160(redeem_script).into(),
                checksum_type: coin.conf.checksum_type,
                hrp: coin.conf.bech32_hrp.clone(),
                addr_format: UtxoAddressFormat::Standard,
            },
        }
    }

    /// Whether the backend shows every input of `refused` as unspent, its mempool included. An input that is an
    /// output of this wallet's own recent transaction counts as unspent when the backend does not list it yet.
    /// `false` also when the backend gives no answer.
    async fn inputs_unspent(&self, coin: &UtxoCoinFields, refused: &BuiltSend) -> bool {
        match self {
            InputCheck::NotNeeded => true,
            InputCheck::Wallet {
                address,
                recently_spent,
            } => match listed_at_wallet_address(coin, address).await {
                Some(listed) => refused
                    .spent
                    .iter()
                    .all(|input| listed.contains(&input.outpoint) || recently_spent.supplies(input)),
                None => false,
            },
            InputCheck::HtlcPayment { address } => match listed_at_htlc_address(coin, address).await {
                Some(listed) => refused
                    .tx
                    .inputs
                    .iter()
                    .all(|input| listed.contains(&input.previous_output)),
                None => false,
            },
        }
    }
}

fn outpoints(unspents: Vec<UnspentInfo>) -> HashSet<OutPoint> {
    unspents.into_iter().map(|unspent| unspent.outpoint).collect()
}

/// The outputs the backend lists as unspent for an address of the wallet, the P2PK ones included, as the listing a
/// send selects from reads them. `None` when it gives no answer, or has no list that takes the mempool into account.
async fn listed_at_wallet_address(coin: &UtxoCoinFields, address: &Address) -> Option<HashSet<OutPoint>> {
    let unspents = match (electrum_p2pk_lookup(coin, address), &coin.rpc_client) {
        (Some((client, p2pk_script)), _) => client.list_unspent_with_p2pk(address, &p2pk_script),
        (None, UtxoRpcClientEnum::Electrum(client)) => client.list_unspent(address, coin.decimals),
        (None, UtxoRpcClientEnum::Native(client)) => client.list_unspent(address, coin.decimals),
        // The service defines no mempool state for the outputs it lists.
        #[cfg(not(target_arch = "wasm32"))]
        (None, UtxoRpcClientEnum::LightWalletD(_)) => return None,
    };
    unspents.compat().await.ok().map(outpoints)
}

/// The outputs the backend lists as unspent for the P2SH address of an HTLC payment. `None` as for
/// [`listed_at_wallet_address`]. A native node lists from confirmation zero, and only an address it was told to
/// watch: the node imports the address before it sends the payment.
async fn listed_at_htlc_address(coin: &UtxoCoinFields, address: &Address) -> Option<HashSet<OutPoint>> {
    let unspents = match &coin.rpc_client {
        UtxoRpcClientEnum::Electrum(client) => {
            client.list_unspent_for_script(&output_script(address, ScriptType::P2SH))
        },
        UtxoRpcClientEnum::Native(client) => client.list_unspent(address, coin.decimals),
        #[cfg(not(target_arch = "wasm32"))]
        UtxoRpcClientEnum::LightWalletD(_) => return None,
    };
    unspents.compat().await.ok().map(outpoints)
}

/// The send of CRD ch.38 R38.6.6o: builds and signs with `build`, broadcasts with `broadcast` (its error is the
/// text of the failure, ready to be the text of the send error), and on a refusal for a fee below the node's
/// minimum builds and broadcasts again at a raised rate: once when the refusal names the minimum, up to twice when
/// it names none. Returns the transaction the backend accepted and the unspents it spends; the caller enters them
/// in the record of spent outputs.
///
/// `check` is what must hold before a transaction refused with the text `insufficient fee` alone is sent again.
///
/// A text of `broadcast` that says the signed transaction was not saved ([`starts_as_not_saved`]) is no refusal: it
/// ends the send as it is.
///
/// With `retry` false, or the retry switched off for the coin, the first refusal is the error, as before the rule.
pub async fn send_with_min_fee_retry<Build, BuildFut, Broadcast, BroadcastFut>(
    coin: &UtxoCoinFields,
    retry: bool,
    check: InputCheck<'_>,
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
    let mut message = match broadcast(first.tx.clone()).await {
        Ok(()) => return Ok((first.tx, first.spent)),
        Err(message) => message,
    };
    if !retry {
        return Err(refused_error(&first.tx, message));
    }
    let plan = MinFeePlan::new(coin, first.normal_fee, kept_rate);
    let mut refused = first;
    let mut last_retry = None;
    // A named minimum gives one retry and an unnamed one at most two, see `DueRetry::limit_next`.
    loop {
        // A transaction that could not be saved was not broadcast, so nothing refused it, whatever the text says.
        if starts_as_not_saved(&message) {
            return Err(refused_error(&refused.tx, message));
        }
        let due = match plan
            .after_refusal(&message, &refused, last_retry.as_ref(), &check)
            .await
        {
            Ok(due) => due,
            Err(None) => return Err(refused_error(&refused.tx, message)),
            Err(Some(end)) => return Err(error_with_clause(refused_error(&refused.tx, message), end)),
        };
        let next = match build(SendRate::Retry(due.fee)).await {
            Ok(next) => next,
            Err(BuildFailure::Dust) => {
                return Err(error_with_clause(refused_error(&refused.tx, message), MinFeeEnd::Dust))
            },
            Err(BuildFailure::Failed(err)) => {
                return Err(error_with_clause(err, MinFeeEnd::CouldNotBuild {
                    retry_rate: due.retry_rate,
                }))
            },
        };
        plan.announce(&due);
        match broadcast(next.tx.clone()).await {
            Ok(()) => {
                plan.accepted(&due);
                return Ok((next.tx, next.spent));
            },
            Err(next_message) => message = next_message,
        }
        refused = next;
        last_retry = Some(due);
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
    /// Whether the limit may be tried after this retry: it is the first step after a refusal that names no minimum.
    pub limit_next: bool,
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
    /// when the error stays as it is, `Err(Some(end))` when it gets the clause. `last` is the retry that built
    /// `refused`, `None` for the first attempt; after a retry every end is [`MinFeeEnd::RefusedAgain`].
    ///
    /// A refusal that names a minimum gets one retry. One that names none gets two steps, the first at
    /// [`first_step_rate`] and the second at the limit; a step that is not above the rate used is skipped.
    pub async fn after_refusal(
        &self,
        message: &str,
        refused: &BuiltSend,
        last: Option<&DueRetry>,
        check: &InputCheck<'_>,
    ) -> Result<DueRetry, Option<MinFeeEnd>> {
        if !self.coin.conf.min_fee_retry.enabled() {
            return Err(None);
        }
        let (Some(first_rate), Some(normal_rate)) = (self.used_fee.rate_per_kb(), self.normal_fee.rate_per_kb()) else {
            // The ZIP 317 rule has no rate to raise.
            return Err(None);
        };
        let used_rate = last.map_or(first_rate, |last| last.retry_rate);
        let refused_again = last.map(|last| MinFeeEnd::RefusedAgain {
            retry_rate: last.retry_rate,
        });
        let refusal = parse_refusal(message).ok_or(refused_again)?;
        let limit = rate_limit(normal_rate);
        let (retry_rate, limit_next) = match (refusal.named_fee, last) {
            (Some(named_fee), None) => {
                let decision = decide_retry_rate(RateInputs {
                    used_rate,
                    normal_rate,
                    // A rate that does not fit is above every limit.
                    named_rate: named_rate(named_fee, refused_tx_size(&refused.tx)).unwrap_or(u64::MAX),
                    estimate: read_estimate(self.coin).await,
                });
                match decision {
                    RetryDecision::Retry { rate } => (rate, false),
                    RetryDecision::NamedAboveLimit { named_rate, limit } => {
                        return Err(Some(MinFeeEnd::NamedAboveLimit { named_rate, limit }))
                    },
                    RetryDecision::NotAboveUsed => return Err(None),
                }
            },
            (None, None) => match self.first_step(normal_rate, &refused.tx).await {
                Some(rate) if rate > used_rate => (rate, true),
                _ if limit > used_rate => (limit, false),
                _ => return Err(Some(MinFeeEnd::NoMinimumNoEstimate)),
            },
            (None, Some(last)) if last.limit_next && limit > used_rate => (limit, false),
            _ => return Err(refused_again),
        };
        if refusal.bare && !check.inputs_unspent(self.coin, refused).await {
            return Err(refused_again);
        }
        Ok(DueRetry {
            fee: fee_with_rate(&self.used_fee, retry_rate).ok_or(None)?,
            used_rate,
            retry_rate,
            limit_next,
        })
    }

    /// The rate of the first step after `refused`; `None` for a coin that pays its rate per started kilobyte, since
    /// `refused` paid full kilobytes already.
    async fn first_step(&self, normal_rate: u64, refused: &UtxoTx) -> Option<u64> {
        if let ActualTxFee::FixedPerStartedKb(_) = self.normal_fee {
            return None;
        }
        let estimate = read_estimate(self.coin).await;
        Some(first_step_rate(normal_rate, refused_tx_size(refused), estimate))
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
    estimate_to_base_units(read_raw_estimate(coin).await.ok()??, coin.decimals)
}

/// What the backend answers when it is asked for the fee rate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum FeeEstimate {
    /// The rate in base units per kilobyte; 0 for one below a base unit.
    Rate(u64),
    /// The backend has no estimate: an Electrum server and `estimatefee` of a native daemon answer -1,
    /// `estimatesmartfee` leaves the rate out, and lightwalletd has no such request.
    Unknown,
}

/// The backend's fee estimate, read once and afresh like [`read_estimate`], with "no estimate" told from an error.
///
/// # Errors
///
/// No answer, an error answer, or an estimate that is no usable number. The text can name the server.
pub(crate) async fn read_fee_estimate(coin: &UtxoCoinFields) -> Result<FeeEstimate, String> {
    classify_estimate(read_raw_estimate(coin).await?, coin.decimals)
}

fn classify_estimate(raw: Option<f64>, decimals: u8) -> Result<FeeEstimate, String> {
    let Some(estimate) = raw.filter(|estimate| estimate.is_nan() || *estimate > 0.) else {
        return Ok(FeeEstimate::Unknown);
    };
    match estimate_to_base_units(estimate, decimals) {
        Some(rate) => Ok(FeeEstimate::Rate(rate)),
        None if estimate < 1. => Ok(FeeEstimate::Rate(0)),
        None => Err(format!("the fee estimate {estimate} is out of range")),
    }
}

/// The estimate as the backend answers it, in coins per kilobyte; `None` for a backend without such a request.
async fn read_raw_estimate(coin: &UtxoCoinFields) -> Result<Option<f64>, String> {
    let blocks = coin.conf.estimate_fee_blocks;
    let mode = &coin.conf.estimate_fee_mode;
    let estimate = match &coin.rpc_client {
        UtxoRpcClientEnum::Electrum(client) => client
            .estimate_fee(mode, blocks)
            .compat()
            .await
            .map_err(|e| e.to_string())?,
        UtxoRpcClientEnum::Native(client) => {
            let detected;
            let method = match &coin.tx_fee {
                TxFee::Dynamic(method) if !matches!(method, EstimateFeeMethod::Detect) => method,
                _ => {
                    detected = client.detect_fee_method().compat().await?;
                    &detected
                },
            };
            match method {
                EstimateFeeMethod::Standard | EstimateFeeMethod::Detect => {
                    client.estimate_fee(blocks).compat().await.map_err(|e| e.to_string())?
                },
                EstimateFeeMethod::SmartFee => {
                    client
                        .estimate_smart_fee(mode, blocks)
                        .compat()
                        .await
                        .map_err(|e| e.to_string())?
                        .fee_rate
                },
            }
        },
        #[cfg(not(target_arch = "wasm32"))]
        UtxoRpcClientEnum::LightWalletD(_) => return Ok(None),
    };
    Ok(Some(estimate))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const DASH_TEXT: &str = "the transaction was rejected by network rules.\n\nmempool min fee not met, 226 < 704\n[0100000001e9a54be30d6481d6e4b9e943cfb8d7e7b908c6909d762c59f94b6b23533bbe32020000006b48304502210090aee99e16f23fc319aeb9da598593c627cc1511175ba516096718a9d8bf2c0f02206ad8e1edc668d9c318fef16cc2f778d11f628034e9f70940d9cf4ee0ad1c8ea3012103bfea49a6f8e2a662db6bed70f9b93005190af8f261af005568788d30953d1e09ffffffff0246b20000000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88acc8970100000000001976a9149abd5c14afcfa823c3f883bc7b2af8ee100b912e88acad42126b]";

    /// A refusal with one of the two texts that say the fee is below the node's minimum.
    fn explicit(named_fee: Option<u64>) -> Option<MinFeeRefusal> { Some(MinFeeRefusal { named_fee, bare: false }) }

    /// A refusal with the text `insufficient fee` alone.
    fn bare(named_fee: Option<u64>) -> Option<MinFeeRefusal> { Some(MinFeeRefusal { named_fee, bare: true }) }

    #[test]
    fn t38_6_6o_1_the_refusal_texts() {
        assert_eq!(parse_refusal(DASH_TEXT), explicit(Some(704)));
        // The same text as the Debug form of an error, where the line breaks are escaped.
        let debug_text = format!("{DASH_TEXT:?}");
        assert_eq!(parse_refusal(&debug_text), explicit(Some(704)));
        assert_eq!(parse_refusal("min relay fee not met, 100 < 226"), explicit(Some(226)));
        assert_eq!(parse_refusal("Mempool MIN FEE NOT MET, 226 < 704"), explicit(Some(704)));
        assert_eq!(parse_refusal("66: mempool min fee not met"), explicit(None));
        assert_eq!(parse_refusal("mempool min fee not met (code 66)"), explicit(None));
        // `b` not above `a` names no minimum.
        assert_eq!(parse_refusal("min fee not met, 704 < 704"), explicit(None));
        assert_eq!(parse_refusal("min fee not met, 800 < 704"), explicit(None));
        // A number that does not fit names no minimum.
        assert_eq!(
            parse_refusal("min fee not met, 1 < 99999999999999999999999"),
            explicit(None)
        );
        for other in [
            "bad-txns-inputs-missingorspent",
            "txn-mempool-conflict",
            "insufficient priority",
            "66: insufficient priority",
            "",
        ] {
            assert_eq!(parse_refusal(other), None, "{other}");
        }
    }

    #[test]
    fn t38_6_6o_1_the_text_insufficient_fee_is_recognized() {
        for text in [
            "66: insufficient fee",
            "66: Insufficient Fee",
            "insufficient fee (code 66)",
            "insufficient fee to enter mempool",
            "the transaction was rejected by network rules.\n\n66: insufficient fee\n[0400008085202f8901e9a54be30d6481d6]",
        ] {
            assert_eq!(parse_refusal(text), bare(None), "{text}");
            assert_eq!(parse_refusal(&format!("{text:?}")), bare(None), "{text}");
        }
        assert_eq!(parse_refusal("insufficient fee, 100 < 226"), bare(Some(226)));
        // The texts that say what the fee is compared with win, wherever they stand.
        assert_eq!(
            parse_refusal("insufficient fee: mempool min fee not met, 226 < 704"),
            explicit(Some(704))
        );
        assert_eq!(
            parse_refusal("min relay fee not met (insufficient fee)"),
            explicit(None)
        );
    }

    /// The node compared the fee with that of a conflicting transaction in its mempool.
    #[test]
    fn t38_6_6o_1_the_refusal_of_a_replacement_is_not_recognized() {
        let txid = "ab".repeat(32);
        for text in [
            format!("insufficient fee, rejecting replacement {txid}; new feerate 1 <= old feerate 2"),
            format!("insufficient fee, rejecting replacement {txid}, less fees than conflicting txs; 1 < 2"),
            format!("insufficient fee, rejecting replacement {txid}, not enough additional fees to relay; 1 < 2"),
            format!("66: Insufficient Fee, rejecting REPLACEMENT {txid}"),
        ] {
            assert_eq!(parse_refusal(&text), None, "{text}");
        }
    }

    #[test]
    fn t38_6_6o_1_the_dash_transaction_hex_is_not_read_as_numbers() {
        // The two numbers follow the phrase; the hex digits that follow them are not a third number.
        let text = "mempool min fee not met, 226 < 704\n[0100000001e9a5]";
        assert_eq!(parse_refusal(text), explicit(Some(704)));
        // Digits of the hex before the phrase do not count either.
        let text = "[0100000001 < 99] mempool min fee not met";
        assert_eq!(parse_refusal(text), explicit(None));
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

    #[test]
    fn no_estimate_is_told_from_a_rate_and_from_an_error() {
        assert_eq!(classify_estimate(Some(0.00053202), 8), Ok(FeeEstimate::Rate(53202)));
        assert_eq!(classify_estimate(Some(0.000000001), 8), Ok(FeeEstimate::Rate(0)));
        for none in [None, Some(-1.), Some(0.)] {
            assert_eq!(classify_estimate(none, 8), Ok(FeeEstimate::Unknown));
        }
        for bad in [f64::NAN, f64::INFINITY, 1e30] {
            assert!(classify_estimate(Some(bad), 8).is_err(), "{bad}");
        }
    }

    fn fixed(named_rate: u64, estimate: Option<u64>) -> RetryDecision {
        decide_retry_rate(RateInputs {
            used_rate: 1000,
            normal_rate: 1000,
            named_rate,
            estimate,
        })
    }

    #[test]
    fn t38_6_6o_2_the_rate_after_a_named_minimum() {
        let named = named_rate(704, 226).unwrap();
        assert_eq!(fixed(named, Some(53_202)), RetryDecision::Retry { rate: 10_000 });
        assert_eq!(fixed(named, None), RetryDecision::Retry { rate: 3_895 });
        assert_eq!(fixed(9_000, None), RetryDecision::Retry { rate: 10_000 });
        assert_eq!(fixed(12_000, None), RetryDecision::NamedAboveLimit {
            named_rate: 12_000,
            limit: 10_000
        });
        // A dynamic coin whose refused transaction was built at 2,000.
        assert_eq!(
            decide_retry_rate(RateInputs {
                used_rate: 2_000,
                normal_rate: 2_000,
                named_rate: 3_000,
                estimate: Some(2_500),
            }),
            RetryDecision::Retry { rate: 3_750 }
        );
        assert_eq!(
            decide_retry_rate(RateInputs {
                used_rate: 2_000,
                normal_rate: 2_000,
                named_rate: 20_001,
                estimate: Some(2_500),
            }),
            RetryDecision::NamedAboveLimit {
                named_rate: 20_001,
                limit: 20_000
            }
        );
    }

    #[test]
    fn t38_6_6o_2_the_first_step_after_a_refusal_that_names_no_minimum() {
        let pays = |rate: u64, size: u64| ActualTxFee::FixedPerKb(rate).fee_for_size(size).unwrap();
        // 245 bytes pay the rate of one kilobyte, and ten times their normal fee at the limit.
        let rate = first_step_rate(10_000, 245, None);
        assert_eq!(rate, 40_817);
        assert_eq!(pays(rate, 245), 10_000);
        assert_eq!(pays(rate_limit(10_000), 245), 24_500);
        // 1,500 bytes are two started kilobytes.
        let rate = first_step_rate(10_000, 1_500, None);
        assert_eq!(rate, 13_334);
        assert!(pays(rate, 1_500) >= 20_000);
        // Full kilobytes are paid at the normal rate already.
        assert_eq!(first_step_rate(10_000, 2_000, None), 10_000);
        // An estimate counts when it is the larger of the two.
        assert_eq!(first_step_rate(10_000, 245, Some(100)), 40_817);
        assert_eq!(first_step_rate(1_000, 226, Some(4_689)), 4_689);
        // Neither of the two goes above the limit.
        assert_eq!(first_step_rate(1_000, 226, Some(53_202)), 10_000);
        assert_eq!(first_step_rate(1_000, 85, None), 10_000);
        assert_eq!(first_step_rate(u64::MAX, 85, None), u64::MAX);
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
        assert_eq!(decide(4_000, 3_800, None), RetryDecision::Retry { rate: 4_750 });
        // The limit is still 10,000, so nothing above the kept rate is left to ask for.
        assert_eq!(decide(10_000, 9_000, None), RetryDecision::NotAboveUsed);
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
    fn the_closing_clause_is_read_back_without_the_rest_of_the_text() {
        let ends = [
            MinFeeEnd::NamedAboveLimit {
                named_rate: 12_000,
                limit: 10_000,
            },
            MinFeeEnd::NoMinimumNoEstimate,
            MinFeeEnd::Dust,
            MinFeeEnd::RefusedAgain { retry_rate: 3_895 },
            MinFeeEnd::CouldNotBuild { retry_rate: 0 },
        ];
        for end in ends {
            let refused = TransactionErr::Plain("node.example:50002: min relay fee not met, 200 < 1000".to_owned());
            let text = error_with_clause(refused, end).get_plain_text_format();
            assert_eq!(closing_clause(&text).as_deref(), Some(end.clause().trim_start()));
        }
        for text in [
            "",
            "min relay fee not met, 200 < 1000",
            "x (fee below the node's minimum: ask node.example)",
            "x (fee below the node's minimum: the raised fee would leave less than the dust amount) at node.example",
        ] {
            assert_eq!(closing_clause(text), None);
        }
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
