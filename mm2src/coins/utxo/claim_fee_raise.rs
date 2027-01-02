//! The legacy claim of a UTXO coin that signals BIP 125 replaceability, and the replacement of a pending one with a
//! higher fee (plan `legacy-claim-finality-and-fee-raise`, part 4).
//!
//! # Purpose
//!
//! Every legacy claim that [`super::utxo_common::send_maker_spends_taker_payment`] and
//! [`super::utxo_common::send_taker_spends_maker_payment`] build signals replaceability (BIP 125,
//! [`SEQUENCE_REPLACEABLE`]) and carries the lock time [`REPLACEABLE_CLAIM_LOCK_TIME`], unless the coin is one of those
//! [`claim_replaceable_for`] names: the claim branch of the HTLC script has no time lock, and with a sequence that is
//! not final a lock time in the future would make the claim not final. This follows the coin itself; there is no
//! setting and no opt-out (the maintainer's decision of 2026-12-31). The swap's claim stages decide when a pending
//! claim gets a replacement; [`replace_pending_claim`] decides whether one is sent and at which fee, and sends it.
//!
//! # Public exports
//!
//! - [`claim_replaceable_for`]: whether the legacy claims of a coin are replaceable.
//! - [`CLAIM_REPLACEABLE_KEY`] and [`ignored_claim_replaceable_key`]: the former coins-file key, which is ignored.
//! - [`legacy_claim_sequence_and_lock_time`], [`REPLACEABLE_CLAIM_LOCK_TIME`] and [`SpendLockTime`]: the sequence and
//!   the lock time of a claim.
//! - [`raised_by_step`], [`replacement_fee`], [`fee_cap`], [`fee_within_cap`], [`answer_kind`] and [`check_outputs`]:
//!   the decisions, without a backend.
//! - [`named_minimum_rate`]: the minimum a refusal for the fee names.
//! - [`replace_pending_claim`]: the coin call behind [`crate::SwapOps::replace_pending_legacy_claim`].
//!
//! # Invariants
//!
//! - The rule takes effect only through the two claim builders above and the gate of the coins that use them
//!   (`UtxoStandardCoin`, `QtumCoin`). Refunds, payments and every other family keep the final sequence and their lock
//!   time.
//! - A replacement spends the same payment output with the same redeem script, script data, key, sequence and lock
//!   time [`REPLACEABLE_CLAIM_LOCK_TIME`], and has one output to the same address. Only that output's value is lower.
//! - A replacement's fee never exceeds a tenth of the claimed value, and its output never falls below the coin's dust.
//! - Nothing is sent while the output of a variant of the claim is spent, or while that cannot be read. The record of
//!   recently spent outputs is locked from that check until the broadcast has answered, so no send of the wallet can
//!   take the output in between.
//! - Only a claim of the shape this node builds is replaced; another spend of the payment output is left alone.
//! - No text this module answers names a server, a host or a text of a server.

use super::rpc_clients::{is_not_in_mempool_rpc_error, UtxoRpcError};
use super::utxo_common::{address_from_pubkey, htlc_spend_fee_for_shape_at, p2sh_spend_to_p2pkh_bytes,
                         p2sh_spending_tx_at_lock_time, payment_script, read_utxo_tx, signature_refusal,
                         SignatureRefusal, DEFAULT_SWAP_VOUT};
use super::{UtxoCoinConf, UtxoCommonOps, UtxoTx};
use crate::saved_fee::{answer_means_already_known, refused_as_input_spent};
use crate::utxo::min_fee_retry::{named_rate, parse_refusal, raise_to_kept_rate, refused_tx_size};
use crate::{ClaimReplacement, PendingClaimReplacement};
use chain::constants::SEQUENCE_FINAL;
use chain::{OutPoint, TransactionOutput};
use crypto::privkey::key_pair_from_secret;
use futures::compat::Future01CompatExt;
use kdf_crypto::dhash160;
use keys::{KeyPair, Public, Type as ScriptType};
use mm2_err_handle::prelude::MmError;
use primitives::hash::H256;
use rpc::v1::types::H256 as H256Json;
use script::{Builder, Opcode, Script};
use serde_json::Value as Json;
use serialization::serialize;
use std::collections::HashSet;

/// The former coins-file key that made the legacy claims of a UTXO coin replaceable. Since the maintainer's decision of
/// 2026-12-31 a coin entry that still carries it, with any value, activates as without it; the activation writes one
/// debug line ([`ignored_claim_replaceable_key`]).
pub const CLAIM_REPLACEABLE_KEY: &str = "claim_replaceable";

/// The input sequence of a claim that signals replaceability (BIP 125): below `0xfffffffe`.
pub const SEQUENCE_REPLACEABLE: u32 = SEQUENCE_FINAL - 2;

/// The lock time of a legacy claim that signals replaceability, of the first claim and of every replacement alike.
pub(crate) const REPLACEABLE_CLAIM_LOCK_TIME: u32 = 0;

/// The share of the claimed value that caps the fee of a replacement: one tenth.
const CAP_DIVISOR: u64 = 10;

/// The incremental relay rate in base units per kilobyte that a replacement pays on top of the pending fee for its
/// own size (BIP 125 rule 4) on a coin without a minimum relay rate of its own: one base unit per byte.
const DEFAULT_INCREMENTAL_RATE_PER_KB: u64 = 1_000;

/// The longest push of a signature with its sighash byte in a claim's input script: a DER signature of a low `s`
/// has at most 71 bytes, the sighash type one more, and the push opcode one more.
const LONGEST_SIGNATURE_PUSH: usize = 73;

/// The phrase by which a node refuses a transaction whose fee does not cover the replacement of a conflicting one; it
/// comes with [`REPLACEMENT_WORD`]. A refusal that names the node's minimum is told by
/// [`crate::utxo::min_fee_retry::parse_refusal`].
const REPLACEMENT_FEE_PHRASE: &str = "insufficient fee";
const REPLACEMENT_WORD: &str = "replacement";

/// The phrase by which a node refuses a replacement of a transaction that does not signal replaceability.
const NOT_REPLACEABLE_PHRASE: &str = "non-bip125-replaceable";

/// The reason by which a node refuses a transaction that spends an input a transaction in its memory pool spends,
/// when it does not replace that one. A node that takes no replacements at all answers so whatever the sequence of the
/// pending transaction.
const MEMPOOL_CONFLICT_PHRASE: &str = "txn-mempool-conflict";

/// The phrases of [`refused_as_input_spent`] that say an input is missing or spent, rather than in conflict.
const INPUT_MISSING_PHRASES: [&str; 3] = ["missingorspent", "missing inputs", "already spent"];

/// The phrase of an Electrum server whose node does not know a transaction asked for by its id (a native daemon
/// answers with the code [`is_not_in_mempool_rpc_error`] reads).
pub(crate) const UNKNOWN_TRANSACTION_PHRASE: &str = "no such mempool or blockchain transaction";

/// Whether the legacy claims of the coin `ticker` with the entry `conf` signal replaceability and get a higher fee
/// while pending (the maintainer's decision of 2026-12-31): every coin but these two, whose claims stay final as
/// before:
/// - a coin of the BCH protocol type, whose nodes relay no replacement;
/// - KMD, whose claim carries the lock time of the KMD interest (kept final until the maintainer decides its form).
///
/// The entry's [`CLAIM_REPLACEABLE_KEY`] plays no part.
pub(crate) fn claim_replaceable_for(ticker: &str, conf: &Json) -> bool {
    let is_bch = conf["protocol"]["type"].as_str() == Some("BCH");
    !(is_bch || ticker == "KMD")
}

/// The debug line for the coin `ticker` whose entry `conf` still carries [`CLAIM_REPLACEABLE_KEY`], with any value, or
/// `None` without the key. The key is ignored.
pub(crate) fn ignored_claim_replaceable_key(ticker: &str, conf: &Json) -> Option<String> {
    conf.get(CLAIM_REPLACEABLE_KEY)?;
    Some(format!(
        "{ticker}: the coin entry's '{CLAIM_REPLACEABLE_KEY}' is ignored; whether a claim of this coin signals \
         replaceability follows the coin itself"
    ))
}

/// The lock time of a legacy HTLC spend.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SpendLockTime {
    /// The HTLC's lock time, which [`UtxoCommonOps::p2sh_tx_locktime`] turns into the transaction's.
    FromHtlc(u32),
    /// The transaction's lock time as it is.
    Exact(u32),
}

/// The input sequence and the lock time of a legacy claim of a coin with the configuration `conf` whose HTLC has the
/// lock time `htlc_time_lock`: replaceable with the lock time [`REPLACEABLE_CLAIM_LOCK_TIME`] on a coin whose
/// [`UtxoCoinConf::claim_replaceable`] is set ([`claim_replaceable_for`]), otherwise final with the HTLC's lock time,
/// which [`UtxoCommonOps::p2sh_tx_locktime`] turns into the transaction's, as before.
pub(crate) fn legacy_claim_sequence_and_lock_time(conf: &UtxoCoinConf, htlc_time_lock: u32) -> (u32, SpendLockTime) {
    match conf.claim_replaceable {
        true => (SEQUENCE_REPLACEABLE, SpendLockTime::Exact(REPLACEABLE_CLAIM_LOCK_TIME)),
        false => (SEQUENCE_FINAL, SpendLockTime::FromHtlc(htlc_time_lock)),
    }
}

/// `fee` raised by the replacement step: 10 %, rounded up.
pub(crate) fn raised_by_step(fee: u64) -> u64 { fee.saturating_mul(11).saturating_add(9) / 10 }

/// The fee of `size` bytes at `rate_per_kb`, rounded up.
fn fee_at_rate(rate_per_kb: u64, size: u64) -> u64 {
    let fee = (u128::from(rate_per_kb) * u128::from(size)).div_ceil(1000);
    u64::try_from(fee).unwrap_or(u64::MAX)
}

/// The minimum that `refusal`, the text by which a node refused a transaction of `size` bytes for its fee, names, as a
/// rate in base units per kilobyte (CRD ch.38 R38.6.6o item 2); `None` when the text is no such refusal or names no
/// minimum. A minimum that does not fit is above every cap.
pub fn named_minimum_rate(refusal: &str, size: u64) -> Option<u64> {
    let named_fee = parse_refusal(refusal)?.named_fee?;
    Some(named_rate(named_fee, size).unwrap_or(u64::MAX))
}

/// The fee of a replacement of `size` bytes whose pending variant paid `base`: at least `base` raised by the step, at
/// least `base` plus the incremental relay fee of the replacement's size (BIP 125 rule 4), and at least `current`, the
/// coin's current fee for that size.
pub(crate) fn replacement_fee(base: u64, size: u64, incremental_rate_per_kb: u64, current: u64) -> u64 {
    let rule_four = base.saturating_add(fee_at_rate(incremental_rate_per_kb, size));
    raised_by_step(base).max(rule_four).max(current)
}

/// The highest fee a replacement of a claim of `claimed` may pay: a tenth of the claimed value, and no more than leaves
/// an output of `dust`.
pub(crate) fn fee_cap(claimed: u64, dust: u64) -> u64 { (claimed / CAP_DIVISOR).min(claimed.saturating_sub(dust)) }

/// What a replacement has to pay, for [`fee_within_cap`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct FeeNeeds {
    /// The highest fee of a variant, or of the replacement refused last for its fee.
    pub(crate) base: u64,
    /// The incremental relay fee of the replacement's size (BIP 125 rule 4).
    pub(crate) incremental: u64,
    /// The fee of the minimum a node named, 0 without one.
    pub(crate) named: u64,
    /// Whether the backend holds a variant, which the replacement has to displace.
    pub(crate) variant_is_held: bool,
}

/// The fee of a replacement that should pay `wanted`, or `None` when nothing is sent. Above `cap` one replacement at
/// exactly the cap goes out when that is enough for the nodes: it covers the minimum a node named, and also `base` plus
/// the incremental relay fee, or, while the backend holds no variant to displace, more than `base`.
pub(crate) fn fee_within_cap(wanted: u64, cap: u64, needs: FeeNeeds) -> Option<u64> {
    if wanted <= cap {
        return Some(wanted);
    }
    let displaces = cap >= needs.base.saturating_add(needs.incremental);
    let is_first = !needs.variant_is_held && cap > needs.base;
    (cap >= needs.named && (displaces || is_first)).then_some(cap)
}

/// What the answer of a broadcast of a replacement means.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum AnswerKind {
    /// The replacement was taken, or the node holds it already.
    Sent,
    /// The node refused the replacement for its signatures, with the group of the refusal (CRD ch.51 §51.6M, status
    /// note of 2026-12-30, item 2).
    RefusedForSignatures(SignatureRefusal),
    /// The node asks for a higher fee.
    RefusedForFee,
    /// The pending transaction does not signal replaceability.
    NotReplaceable,
    /// The node takes no replacement: it refuses the replacement for its conflict with a variant of the claim the
    /// backend holds, which signals replaceability.
    TakesNoReplacement,
    /// An input is missing or spent on the node.
    InputMissingOrSpent,
    /// Anything else.
    Other,
}

/// The kind of the answer of a broadcast: `None` when it was taken, otherwise the text of its error.
/// `variant_is_held` says whether the backend holds a variant of the claim of this swap's shape.
///
/// A text that says a node holds the replacement already is [`AnswerKind::Sent`] whatever else it holds. A refusal for
/// the signatures is told apart only when the text holds none of the other answers: it takes the place of
/// [`AnswerKind::Other`] (CRD ch.51 §51.6M, status note of 2026-12-30, item 2). A text that also holds a refusal for
/// the fee, a pending claim that cannot be replaced or an input that is missing or spent keeps the kind it had before.
/// A memory-pool conflict while the backend holds a variant, with no input missing or spent in the text, is
/// [`AnswerKind::TakesNoReplacement`]; without a held variant it stays [`AnswerKind::InputMissingOrSpent`].
pub(crate) fn answer_kind(error: Option<&str>, variant_is_held: bool) -> AnswerKind {
    let Some(text) = error else {
        return AnswerKind::Sent;
    };
    let lowered = text.to_ascii_lowercase();
    if answer_means_already_known(text) {
        AnswerKind::Sent
    } else if parse_refusal(text).is_some()
        || (lowered.contains(REPLACEMENT_FEE_PHRASE) && lowered.contains(REPLACEMENT_WORD))
    {
        AnswerKind::RefusedForFee
    } else if lowered.contains(NOT_REPLACEABLE_PHRASE) {
        AnswerKind::NotReplaceable
    } else if variant_is_held
        && lowered.contains(MEMPOOL_CONFLICT_PHRASE)
        && !INPUT_MISSING_PHRASES.iter().any(|phrase| lowered.contains(phrase))
    {
        AnswerKind::TakesNoReplacement
    } else if refused_as_input_spent(text) {
        AnswerKind::InputMissingOrSpent
    } else if let Some(refusal) = signature_refusal(text) {
        AnswerKind::RefusedForSignatures(refusal)
    } else {
        AnswerKind::Other
    }
}

/// What the backend shows of one variant of the claim.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum VariantRead {
    /// In a block.
    Mined,
    /// Known, and not in a block: in the backend's memory pool.
    Held,
    /// Not known to the backend.
    NotHeld,
    /// The answer could not be read.
    Unreadable,
}

/// What is known of the outputs of the variants of the claim.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum OutputCheck {
    /// Nothing says that one of them is spent.
    Unspent,
    /// The backend holds a variant and does not list its output. That is no proof of a spend: the state of the variant
    /// and the list may come from different servers.
    NotListed,
    /// The backend holds a variant, and the list could not be read.
    Unreadable,
}

/// The outputs of the variants against `listed`, the backend's unspent outputs of the claim's address (`None` when the
/// list could not be read). The output of a variant the backend does not hold being absent from the list says nothing.
pub(crate) fn check_outputs(variants: &[(OutPoint, VariantRead)], listed: Option<&HashSet<OutPoint>>) -> OutputCheck {
    let mut held = variants
        .iter()
        .filter(|(_, read)| *read == VariantRead::Held)
        .map(|(output, _)| output)
        .peekable();
    match (held.peek(), listed) {
        (None, _) => OutputCheck::Unspent,
        (Some(_), None) => OutputCheck::Unreadable,
        (Some(_), Some(listed)) => match held.all(|output| listed.contains(output)) {
            true => OutputCheck::Unspent,
            false => OutputCheck::NotListed,
        },
    }
}

/// A variant the run holds that spends the payment output of the swap.
struct Variant {
    tx: UtxoTx,
    hash: H256,
    /// The fee of a claim of this swap's shape, the claimed value minus the output's value; `None` for a spend of
    /// another shape, such as one to another address, which is never replaced.
    fee: Option<u64>,
}

impl Variant {
    /// The output of the variant, which pays the claim's address.
    fn output(&self) -> OutPoint {
        OutPoint {
            hash: self.hash,
            index: 0,
        }
    }

    /// Whether the variant signals replaceability (BIP 125): its input's sequence is below `0xfffffffe`.
    fn signals_replaceability(&self) -> bool { self.tx.inputs.iter().any(|input| input.sequence < SEQUENCE_FINAL - 1) }
}

/// The claim of the swap as the claim builders make it, from the inputs of the claim.
struct ClaimShape {
    prev_tx: UtxoTx,
    payment_output: OutPoint,
    claimed: u64,
    redeem_script: Script,
    script_data: Script,
    key_pair: KeyPair,
    my_address: keys::Address,
    my_script: keys::bytes::Bytes,
    /// The end of the input script of every variant: the script data and the push of the redeem script.
    script_sig_tail: Vec<u8>,
}

impl ClaimShape {
    fn new<T: UtxoCommonOps>(coin: &T, claim: &PendingClaimReplacement<'_>) -> Result<ClaimShape, String> {
        let conf = &coin.as_ref().conf;
        let key_pair = key_pair_from_secret(claim.htlc_privkey).map_err(|e| e.to_string())?;
        let my_address = address_from_pubkey(
            key_pair.public(),
            conf.pub_addr_prefix,
            conf.pub_t_addr_prefix,
            conf.checksum_type,
            conf.bech32_hrp.clone(),
            coin.addr_format().clone(),
        );
        let mut prev_tx = read_utxo_tx(claim.payment_tx).map_err(|e| format!("{e:?}"))?;
        prev_tx.tx_hash_algo = coin.as_ref().tx_hash_algo;
        let claimed = prev_tx
            .outputs
            .get(DEFAULT_SWAP_VOUT)
            .ok_or("the payment has no HTLC output")?
            .value;
        let other = Public::from_slice(claim.other_pub).map_err(|e| e.to_string())?;
        let redeem_script = payment_script(claim.time_lock, &*dhash160(claim.secret), &other, key_pair.public());
        let script_data = Builder::default()
            .push_data(claim.secret)
            .push_opcode(Opcode::OP_0)
            .into_script();
        let mut script_sig_tail = script_data.to_vec();
        script_sig_tail.extend_from_slice(&Builder::default().push_data(&redeem_script).into_bytes());
        let my_script = super::output_script(&my_address, ScriptType::P2PKH).to_bytes();
        Ok(ClaimShape {
            payment_output: OutPoint {
                hash: prev_tx.hash(),
                index: DEFAULT_SWAP_VOUT as u32,
            },
            prev_tx,
            claimed,
            redeem_script,
            script_data,
            key_pair,
            my_address,
            my_script,
            script_sig_tail,
        })
    }

    /// The length of the signature push at the head of the input script of `tx`, a claim of this shape.
    fn signature_push_len(&self, tx: &UtxoTx) -> Option<usize> {
        let script_sig = &tx.inputs.first()?.script_sig;
        script_sig.len().checked_sub(self.script_sig_tail.len())
    }

    /// `bytes` as a variant: a transaction that spends the payment output of the swap; `None` otherwise.
    fn variant(&self, bytes: &[u8], coin_hash_algo: chain::TxHashAlgo) -> Option<Variant> {
        let mut tx = read_utxo_tx(bytes).ok()?;
        tx.tx_hash_algo = coin_hash_algo;
        let spends_payment = |input: &chain::TransactionInput| input.previous_output == self.payment_output;
        tx.inputs.iter().any(spends_payment).then(|| Variant {
            hash: tx.hash(),
            fee: self.fee_of(&tx),
            tx,
        })
    }

    /// The fee of `tx` when it is a claim of this shape: one input that spends the payment output with this swap's
    /// script data and redeem script, behind one signature push, and one output to the claim's address; `None`
    /// otherwise.
    fn fee_of(&self, tx: &UtxoTx) -> Option<u64> {
        let ([input], [output]) = (tx.inputs.as_slice(), tx.outputs.as_slice()) else {
            return None;
        };
        if input.previous_output != self.payment_output || output.script_pubkey != self.my_script {
            return None;
        }
        let script_sig: &[u8] = &input.script_sig;
        let head = script_sig.strip_suffix(self.script_sig_tail.as_slice())?;
        // The head is exactly one push of a signature.
        match head.split_first() {
            Some((len, signature)) if usize::from(*len) == signature.len() && !signature.is_empty() => {
                self.claimed.checked_sub(output.value)
            },
            _ => None,
        }
    }

    /// The claim of this shape with the output value `value`, signed: sequence [`SEQUENCE_REPLACEABLE`], lock time
    /// [`REPLACEABLE_CLAIM_LOCK_TIME`].
    fn build<T: UtxoCommonOps>(&self, coin: &T, value: u64) -> Result<UtxoTx, String> {
        let output = TransactionOutput {
            value,
            script_pubkey: self.my_script.clone(),
        };
        p2sh_spending_tx_at_lock_time(
            coin,
            self.prev_tx.clone(),
            self.redeem_script.clone().into(),
            vec![output],
            self.script_data.clone(),
            SEQUENCE_REPLACEABLE,
            REPLACEABLE_CLAIM_LOCK_TIME,
            &self.key_pair,
        )
    }
}

/// The answer of a call that sends nothing for `reason`.
fn not_sent(reason: &str) -> ClaimReplacement { ClaimReplacement::NotSent(reason.to_owned()) }

/// The answer of a call whose broadcast the servers answered without taking it, for `reason`.
fn not_taken(reason: &str) -> ClaimReplacement { ClaimReplacement::NotTaken(reason.to_owned()) }

/// Whether `error`, the answer of the backend to a transaction asked for by its id, says that it does not know it: the
/// daemon's error code -5, as a JSON-RPC error answer or named in the text of an HTTP error status, or the phrase of
/// an Electrum server. Any other error, a transport error without that code among them, does not.
fn answer_says_unknown(error: &MmError<UtxoRpcError>) -> bool {
    let error = error.get_inner();
    if is_not_in_mempool_rpc_error(error) {
        return true;
    }
    match error {
        UtxoRpcError::ResponseParseError(e) => e.to_string().to_ascii_lowercase().contains(UNKNOWN_TRANSACTION_PHRASE),
        UtxoRpcError::Transport(_) | UtxoRpcError::InvalidResponse(_) | UtxoRpcError::Internal(_) => false,
    }
}

/// What the backend of `coin` shows of the variant `hash`.
async fn read_variant<T: UtxoCommonOps>(coin: &T, hash: &H256) -> VariantRead {
    let txid: H256Json = hash.reversed().into();
    match coin.as_ref().rpc_client.get_verbose_transaction(&txid).compat().await {
        Ok(tx) if tx.rawconfirmations.unwrap_or(tx.confirmations) > 0 => VariantRead::Mined,
        Ok(_) => VariantRead::Held,
        Err(e) if answer_says_unknown(&e) => VariantRead::NotHeld,
        Err(_) => VariantRead::Unreadable,
    }
}

/// The unspent outputs the backend of `coin` lists for the claim's address, its memory pool included; `None` when the
/// list could not be read.
async fn list_unspent_outputs<T: UtxoCommonOps>(coin: &T, shape: &ClaimShape) -> Option<HashSet<OutPoint>> {
    let fields = coin.as_ref();
    let unspents = fields
        .rpc_client
        .list_unspent(&shape.my_address, fields.decimals)
        .compat()
        .await
        .ok()?;
    Some(unspents.into_iter().map(|unspent| unspent.outpoint).collect())
}

/// The incremental relay rate of a replacement, in base units per kilobyte: the coin's minimum relay rate where the
/// coin reads one ([`UtxoCoinConf::force_min_relay_fee`]), otherwise [`DEFAULT_INCREMENTAL_RATE_PER_KB`].
async fn incremental_rate_per_kb<T: UtxoCommonOps>(coin: &T) -> Result<u64, String> {
    let fields = coin.as_ref();
    if !fields.conf.force_min_relay_fee {
        return Ok(DEFAULT_INCREMENTAL_RATE_PER_KB);
    }
    let relay = super::utxo_common::get_min_relay_fee(fields)
        .await
        .map_err(|e| e.to_string())?;
    super::sat_from_big_decimal(&relay, fields.decimals).map_err(|e| e.to_string())
}

/// The coin's current fee for a claim of `size` bytes of the shape `shape`, as the claim build reads it: the coin's
/// fee, raised to the kept rate of a retry for the node's minimum (CRD ch.38 R38.6.6o item 8).
async fn current_fee<T: UtxoCommonOps>(coin: &T, shape: &ClaimShape, size: u64) -> Result<u64, String> {
    let fields = coin.as_ref();
    let normal = coin.get_tx_fee().await.map_err(|e| e.to_string())?;
    let fee = raise_to_kept_rate(normal, fields.conf.min_fee_retry.kept_rate());
    let bytes = p2sh_spend_to_p2pkh_bytes(shape.script_data.len(), &shape.redeem_script);
    htlc_spend_fee_for_shape_at(coin, &fee, size, bytes)
        .await
        .map_err(|e| e.to_string())
}

/// What the fee of a replacement is computed from, read before the record of spent outputs is locked.
struct FeeReads {
    /// The size of the replacement at the longest signature it can carry.
    size: u64,
    /// The incremental relay rate, in base units per kilobyte.
    incremental: u64,
    /// The coin's current fee for that size.
    current: u64,
}

/// Reads [`FeeReads`] for a replacement of the shape `shape` whose fee is raised from `base`.
///
/// # Errors
///
/// Why nothing can be sent, in words that name no server.
async fn read_fees<T: UtxoCommonOps>(coin: &T, shape: &ClaimShape, base: u64) -> Result<FeeReads, &'static str> {
    const NOT_SIGNED: &str = "the replacement could not be signed";
    let provisional = shape
        .build(coin, shape.claimed.saturating_sub(base))
        .map_err(|_| NOT_SIGNED)?;
    let signature_push = shape.signature_push_len(&provisional).ok_or(NOT_SIGNED)?;
    let size = (serialize(&provisional).len() - signature_push + LONGEST_SIGNATURE_PUSH) as u64;
    let incremental = incremental_rate_per_kb(coin)
        .await
        .map_err(|_| "the minimum relay rate could not be read")?;
    let current = current_fee(coin, shape, size)
        .await
        .map_err(|_| "the current fee could not be read")?;
    Ok(FeeReads {
        size,
        incremental,
        current,
    })
}

/// [`crate::SwapOps::replace_pending_legacy_claim`] for a UTXO coin whose claims are replaceable
/// ([`claim_replaceable_for`], the maintainer's decision of 2026-12-31); any other coin sends nothing.
///
/// In this order: the variants that do not spend the swap's payment output are left out; a variant in a block sends
/// nothing ([`ClaimReplacement::Mined`]); a variant whose state cannot be read sends nothing; a variant whose output
/// the wallet's record shows spent sends nothing ([`ClaimReplacement::OutputSpent`]); a variant the backend holds that
/// is of another shape or does not signal replaceability sends nothing ([`ClaimReplacement::NotReplaceable`]); a
/// variant the backend holds whose output is not in its list of unspent outputs, or a list that cannot be read, sends
/// nothing this time; a relay rate or a current fee that cannot be read sends nothing this time; a fee above the cap
/// becomes the cap, and when the cap is not enough for a replacement nothing is sent ([`fee_within_cap`],
/// [`ClaimReplacement::AtCap`]); otherwise the replacement is built, signed and broadcast. When it is refused for its
/// fee and the refusal names a minimum above that fee, one more replacement at that minimum follows at once (the model
/// is CRD ch.38 R38.6.6o, whose switch applies). A replacement refused for its signatures, the first or that second
/// one, ends the attempt with [`ClaimReplacement::RefusedForSignatures`], which carries the group of the refusal and
/// no text of a node. It is told apart only when the text holds no other answer ([`answer_kind`]).
///
/// The fees are read before the record of spent outputs is locked, as every send of the wallet waits for that lock; an
/// error of these reads is answered only at its place in the order above.
pub async fn replace_pending_claim<T: UtxoCommonOps>(coin: &T, claim: PendingClaimReplacement<'_>) -> ClaimReplacement {
    let fields = coin.as_ref();
    if !fields.conf.claim_replaceable {
        return not_sent("the coin does not replace a pending claim");
    }
    let shape = match ClaimShape::new(coin, &claim) {
        Ok(shape) => shape,
        Err(_) => return not_sent("the claim of the swap cannot be built from the swap's data"),
    };
    let algo = fields.tx_hash_algo;
    let variants: Vec<Variant> = claim
        .variants
        .iter()
        .filter_map(|bytes| shape.variant(bytes, algo))
        .collect();

    let mut reads = Vec::with_capacity(variants.len());
    for variant in &variants {
        match read_variant(coin, &variant.hash).await {
            VariantRead::Mined => return ClaimReplacement::Mined(variant.tx.clone().into()),
            VariantRead::Unreadable => return not_sent("the state of a variant of the claim could not be read"),
            read => reads.push(read),
        }
    }
    // The fees of the claims of this shape, and what the backend shows of them.
    let own: Vec<(&Variant, u64, VariantRead)> = variants
        .iter()
        .zip(&reads)
        .filter_map(|(variant, read)| variant.fee.map(|fee| (variant, fee, *read)))
        .collect();

    // The base of the fee: the highest fee of a variant, or of the replacement refused last for its fee. Without a
    // claim of this shape there is none.
    let floor = claim
        .fee_floor
        .and_then(|bytes| shape.variant(bytes, algo))
        .and_then(|refused| refused.fee);
    let highest = own.iter().map(|(_, fee, _)| *fee).max();
    let base = highest.map(|fee| fee.max(floor.unwrap_or(0)));
    let fees = match base {
        Some(base) => Some((base, read_fees(coin, &shape, base).await)),
        None => None,
    };

    // The record is held until the broadcast below has answered, its second attempt included: every send of the wallet
    // selects its inputs and enters them under this lock, so none can take the output of the claim in between.
    // Nothing below takes the lock again.
    let record = fields.recently_spent_outpoints.lock().await;
    if own
        .iter()
        .any(|(variant, _, _)| record.spender_of(&variant.output()).is_some())
    {
        return ClaimReplacement::OutputSpent;
    }

    let held_and_not_replaceable = variants.iter().zip(&reads).any(|(variant, read)| {
        *read == VariantRead::Held && (variant.fee.is_none() || !variant.signals_replaceability())
    });
    if held_and_not_replaceable {
        return ClaimReplacement::NotReplaceable { node_answered: false };
    }
    let Some((base, fees)) = fees else {
        return not_sent("no variant of the claim is the claim of this swap");
    };

    // The record lives in memory only, so a spend made before a restart is known to the backend only.
    let outputs: Vec<(OutPoint, VariantRead)> =
        own.iter().map(|(variant, _, read)| (variant.output(), *read)).collect();
    let variant_is_held = outputs.iter().any(|(_, read)| *read == VariantRead::Held);
    let listed = match variant_is_held {
        true => list_unspent_outputs(coin, &shape).await,
        false => None,
    };
    match check_outputs(&outputs, listed.as_ref()) {
        OutputCheck::Unspent => (),
        OutputCheck::NotListed => return not_sent("the output of the pending claim is not listed as unspent"),
        OutputCheck::Unreadable => return not_sent("whether the output of the claim is spent could not be read"),
    }

    let FeeReads {
        size,
        incremental,
        current,
    } = match fees {
        Ok(fees) => fees,
        Err(reason) => return not_sent(reason),
    };
    let cap = fee_cap(shape.claimed, fields.dust_amount);
    let mut needs = FeeNeeds {
        base,
        incremental: fee_at_rate(incremental, size),
        named: claim.named_min_rate.map_or(0, |rate| fee_at_rate(rate, size)),
        variant_is_held,
    };
    let mut wanted = replacement_fee(base, size, incremental, current).max(needs.named);
    // The first replacement and the minimum its refusal named, once a second one is due.
    let mut first_refused: Option<(UtxoTx, u64)> = None;
    loop {
        let Some(fee) = fee_within_cap(wanted, cap, needs) else {
            return ClaimReplacement::AtCap {
                node_answered: first_refused.is_some(),
            };
        };
        let tx = match shape.build(coin, shape.claimed - fee) {
            Ok(tx) => tx,
            Err(_) => {
                let not_signed = not_sent("the replacement could not be signed");
                return refused_or(first_refused, not_signed);
            },
        };
        let answer = fields.rpc_client.send_transaction(&tx).compat().await;
        let error = answer.err().map(|e| format!("{e:?}"));
        return match answer_kind(error.as_deref(), variant_is_held) {
            AnswerKind::Sent => ClaimReplacement::Sent {
                tx: tx.into(),
                nonce: None,
                fee: format!("fee {fee} base units"),
            },
            AnswerKind::RefusedForFee => {
                let named = error.and_then(|text| named_minimum_rate(&text, refused_tx_size(&tx)));
                match named {
                    Some(rate)
                        if first_refused.is_none()
                            && fields.conf.min_fee_retry.enabled()
                            && fee_at_rate(rate, size) > fee =>
                    {
                        // The refused one is no variant the nodes hold, so what they need stays what it was, but for
                        // the minimum they named; the fee is raised from the refused one.
                        needs.named = fee_at_rate(rate, size);
                        wanted = replacement_fee(fee, size, incremental, current).max(needs.named);
                        first_refused = Some((tx, rate));
                        continue;
                    },
                    named => ClaimReplacement::RefusedForFee {
                        tx: tx.into(),
                        named_min_rate: named.or(first_refused.map(|(_, rate)| rate)),
                    },
                }
            },
            AnswerKind::RefusedForSignatures(refusal) => refused_for_signatures(first_refused, refusal),
            AnswerKind::NotReplaceable | AnswerKind::TakesNoReplacement => {
                ClaimReplacement::NotReplaceable { node_answered: true }
            },
            AnswerKind::InputMissingOrSpent => refused_or(
                first_refused,
                not_taken("the servers answer that the claimed output is missing or spent"),
            ),
            AnswerKind::Other => refused_or(first_refused, not_taken("no server took the replacement")),
        };
    }
}

/// The answer of an attempt that ends as `end` says: the refusal of the first replacement when there was one, as it is
/// the floor of the next attempt, otherwise `end`.
fn refused_or(first_refused: Option<(UtxoTx, u64)>, end: ClaimReplacement) -> ClaimReplacement {
    match first_refused {
        Some((tx, rate)) => ClaimReplacement::RefusedForFee {
            tx: tx.into(),
            named_min_rate: Some(rate),
        },
        None => end,
    }
}

/// The answer of an attempt whose replacement the nodes refused for its signatures with `refusal` (CRD ch.51 §51.6M,
/// status note of 2026-12-30, item 2). When the first replacement of the attempt was refused for its fee, the answer
/// carries it and the minimum it named, as they are the floor of the next attempt ([`refused_or`]).
fn refused_for_signatures(first_refused: Option<(UtxoTx, u64)>, refusal: SignatureRefusal) -> ClaimReplacement {
    let (fee_floor, named_min_rate) = match first_refused {
        Some((tx, rate)) => (Some(tx.into()), Some(rate)),
        None => (None, None),
    };
    ClaimReplacement::RefusedForSignatures {
        refusal,
        fee_floor,
        named_min_rate,
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "claim_fee_raise_pure_tests.rs"]
mod pure_tests;
