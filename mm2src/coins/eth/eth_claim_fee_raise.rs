//! The replacement of a pending legacy claim with a higher fee (plan `legacy-claim-finality-and-fee-raise`, part 3).
//!
//! # Purpose
//!
//! A legacy claim of an EVM coin that waits unmined on a low fee is signed again with the same nonce and a higher
//! fee. The swap's claim stages decide when; this module decides whether a replacement is sent, with which nonce and
//! at which fee, and sends it.
//!
//! # Public exports
//!
//! - [`claim_fee_raise_cap_from_conf`]: the `claim_fee_raise_cap` setting of a token's coin entry.
//! - [`raised_by_step`], [`replacement_fee`], [`worst_case_fee`], [`fee_at_cap`] and [`choose_nonce`]: the decisions,
//!   without a node.
//! - `EthCoin::replace_pending_claim`: the coin call behind [`crate::SwapOps::replace_pending_legacy_claim`].
//!
//! # Invariants
//!
//! - The replacement is the same claim as the pending variant: the same contract call and data, the same value, the
//!   same gas limit and the same transaction type. Only the fee changes.
//! - Every read of the variants, the pending-nonce read and the send happen under the nonce lock of the chain and the
//!   coin's address.
//! - A replacement never costs more than the cap: `gas limit × fee per gas` (the gas price, or the fee cap of a type-2
//!   transaction). The cap of a platform coin is a tenth of the claimed value. The cap of a token is its own
//!   `claim_fee_raise_cap`; without the setting it is [`TOKEN_DEFAULT_CAP_MULTIPLE`] times the worst-case fee of the
//!   claim's first variant, and with the setting at 0 the token's claim is never replaced.
//! - A replacement whose fee would be above the cap is sent at exactly the cap instead, rounded down per gas
//!   ([`fee_at_cap`]), but only when that fee is still raised by the step on every field over the fee it replaces
//!   (the pending variant's, or the refused one's). Otherwise nothing is sent and the answer is
//!   [`ClaimReplacement::AtCap`]; the next raise computes everything again.
//! - No text this module answers names a node, a host or a text of a node.

use super::eth_swap_evidence::{KeptSend, KeptTransactionRead};
use super::*;
use crate::{ClaimReplacement, PendingClaimReplacement};

/// The coin setting that caps the fee of a replacement of a token's claim, in units of the platform coin.
pub(crate) const CLAIM_FEE_RAISE_CAP_KEY: &str = "claim_fee_raise_cap";

/// The share of the claimed value that caps the fee of a replacement of a platform coin's claim: one tenth.
const PLATFORM_CAP_DIVISOR: u64 = 10;

/// The cap of the fee of a replacement of a token's claim when the token's entry has no `claim_fee_raise_cap`: this
/// many times the worst-case fee of the claim's first variant.
pub(crate) const TOKEN_DEFAULT_CAP_MULTIPLE: u64 = 4;

/// The phrases by which a node refuses a transaction for its fee, in lower case, matched by containment in the
/// lower-cased text of the failure.
const FEE_REFUSAL_PHRASES: [&str; 6] = [
    "underpriced",
    "fee too low",
    "gas price too low",
    "feecap too low",
    "tip too low",
    "insufficient fee",
];

/// The phrase by which a node refuses a transaction whose nonce is used already.
const NONCE_TOO_LOW_PHRASE: &str = "nonce too low";

/// The `claim_fee_raise_cap` member of the coin entry `conf`, in wei of the platform coin: `None` when the member is
/// absent, so that the default cap applies ([`TOKEN_DEFAULT_CAP_MULTIPLE`]); 0 when it is 0, as such a token's claim
/// is never replaced.
///
/// # Errors
///
/// The member is not a non-negative decimal number, given as a JSON number or a string; the text names the setting.
pub(crate) fn claim_fee_raise_cap_from_conf(conf: &Json) -> Result<Option<U256>, String> {
    let value = &conf[CLAIM_FEE_RAISE_CAP_KEY];
    let text = match value {
        Json::Null => return Ok(None),
        Json::Number(number) => number.to_string(),
        Json::String(text) => text.trim().to_owned(),
        _ => {
            return ERR!(
                "{} must be a non-negative decimal number, got {}",
                CLAIM_FEE_RAISE_CAP_KEY,
                value
            )
        },
    };
    let amount = match BigDecimal::from_str(&text) {
        Ok(amount) if amount >= BigDecimal::from(0) => amount,
        _ => {
            return ERR!(
                "{} must be a non-negative decimal number, got {}",
                CLAIM_FEE_RAISE_CAP_KEY,
                value
            )
        },
    };
    let wei = wei_from_big_decimal(&amount, ETH_DECIMALS).map_err(|e| {
        ERRL!(
            "{} cannot be read as an amount of the platform coin: {}",
            CLAIM_FEE_RAISE_CAP_KEY,
            e
        )
    })?;
    Ok(Some(wei))
}

/// `value` raised by the replacement step most nodes require: 10 %, rounded up.
pub(crate) fn raised_by_step(value: U256) -> U256 {
    value.saturating_mul(U256::from(11u64)).saturating_add(U256::from(9u64)) / U256::from(10u64)
}

/// The fee of a replacement: each fee field of `base` raised by the step, and at least the field of `current`, the
/// coin's current fee in the same form. A type-2 fee cap is never below its tip.
///
/// # Errors
///
/// `base` and `current` are not of the same form.
pub(crate) fn replacement_fee(base: &SwapFee, current: &SwapFee) -> Result<SwapFee, String> {
    match (base, current) {
        (SwapFee::Legacy { gas_price }, SwapFee::Legacy { gas_price: now }) => Ok(SwapFee::Legacy {
            gas_price: raised_by_step(*gas_price).max(*now),
        }),
        (
            SwapFee::Eip1559 {
                chain_id,
                max_fee_per_gas,
                max_priority_fee_per_gas,
            },
            SwapFee::Eip1559 {
                max_fee_per_gas: max_now,
                max_priority_fee_per_gas: tip_now,
                ..
            },
        ) => {
            let tip = raised_by_step(*max_priority_fee_per_gas).max(*tip_now);
            let max = raised_by_step(*max_fee_per_gas).max(*max_now).max(tip);
            Ok(SwapFee::Eip1559 {
                chain_id: *chain_id,
                max_fee_per_gas: max,
                max_priority_fee_per_gas: tip,
            })
        },
        _ => ERR!("the current fee is not of the form of the pending claim"),
    }
}

/// The most a transaction of `gas` gas can cost at `fee`: the gas limit times the gas price, or the fee cap.
pub(crate) fn worst_case_fee(gas: U256, fee: &SwapFee) -> U256 {
    let per_gas = match fee {
        SwapFee::Legacy { gas_price } => *gas_price,
        SwapFee::Eip1559 { max_fee_per_gas, .. } => *max_fee_per_gas,
    };
    gas.saturating_mul(per_gas)
}

/// The fee of a replacement whose wanted fee `wanted` costs more than `cap` at `gas` gas: the fee per gas (the gas
/// price, or the fee cap of a type-2 transaction) at `cap / gas`, rounded down, so that the worst case is at most the
/// cap; a type-2 tip is the wanted one, but not above that fee cap. `None` when that fee is not raised by the step on
/// every field over `base`, the fee it replaces, so that the nodes would refuse it, and when `base` and `wanted` are
/// not of the same form or `gas` is 0.
pub(crate) fn fee_at_cap(base: &SwapFee, wanted: &SwapFee, gas: U256, cap: U256) -> Option<SwapFee> {
    if gas.is_zero() {
        return None;
    }
    let per_gas = cap / gas;
    match (base, wanted) {
        (SwapFee::Legacy { gas_price }, SwapFee::Legacy { .. }) => {
            (per_gas >= raised_by_step(*gas_price)).then_some(SwapFee::Legacy { gas_price: per_gas })
        },
        (
            SwapFee::Eip1559 {
                max_fee_per_gas,
                max_priority_fee_per_gas,
                ..
            },
            SwapFee::Eip1559 {
                chain_id,
                max_priority_fee_per_gas: wanted_tip,
                ..
            },
        ) => {
            let tip = (*wanted_tip).min(per_gas);
            let raised =
                per_gas >= raised_by_step(*max_fee_per_gas) && tip >= raised_by_step(*max_priority_fee_per_gas);
            raised.then_some(SwapFee::Eip1559 {
                chain_id: *chain_id,
                max_fee_per_gas: per_gas,
                max_priority_fee_per_gas: tip,
            })
        },
        _ => None,
    }
}

/// The words that end the fee text of a replacement built at the cap ([`fee_at_cap`]).
const AT_CAP_TEXT: &str = ", at the cap of the coin";

/// The fee `fee` in words, for the log line of a replacement.
pub(crate) fn fee_text(fee: &SwapFee) -> String {
    match fee {
        SwapFee::Legacy { gas_price } => format!("gas price {gas_price} wei"),
        SwapFee::Eip1559 {
            max_fee_per_gas,
            max_priority_fee_per_gas,
            ..
        } => format!("fee cap {max_fee_per_gas} wei, tip {max_priority_fee_per_gas} wei"),
    }
}

/// The fee of the signed transaction `tx`; `None` for a type the replacement does not make (EIP-2930).
fn fee_of(tx: &SignedEthTx) -> Option<SwapFee> {
    match &tx.kind {
        TxKind::Legacy { gas_price } => Some(SwapFee::Legacy { gas_price: *gas_price }),
        TxKind::Typed(typed) if typed.tx_type == 2 => Some(SwapFee::Eip1559 {
            chain_id: typed.chain_id,
            max_fee_per_gas: typed.max_fee_per_gas?,
            max_priority_fee_per_gas: typed.max_priority_fee_per_gas?,
        }),
        TxKind::Typed(_) => None,
    }
}

/// What the read of one variant of the claim shows, for [`choose_nonce`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum VariantRead {
    /// The variant is mined, successful or failed.
    Mined,
    /// A node returns the variant and it is not mined.
    HeldNotMined,
    /// No node returns the variant: its nonce is used by another transaction, or unused.
    NotKnown,
    /// The read could not decide.
    Undetermined,
}

/// The nonce decision of a replacement ([`choose_nonce`]); the numbers are places in the variants.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum NonceChoice {
    /// The variant at this place is mined: nothing is sent.
    Mined(usize),
    /// The variant at this place is held and not mined: the replacement uses its nonce.
    Replace(usize),
    /// No variant is known: the address's pending nonce count decides about the nonce of the newest variant.
    AskPendingCount,
    /// No variant is known to be held, and the state of one of them could not be read: nothing is sent.
    Undetermined,
}

/// Decides the nonce of a replacement from the reads of the variants, oldest first, in this order: a mined variant
/// (the first one) sends nothing; the newest variant that a node holds and that is not mined gives its nonce; with
/// none, a read that could not decide sends nothing, since such a variant may be mined; otherwise the pending nonce
/// count decides.
pub(crate) fn choose_nonce(reads: &[VariantRead]) -> NonceChoice {
    if let Some(place) = reads.iter().position(|read| *read == VariantRead::Mined) {
        return NonceChoice::Mined(place);
    }
    if let Some(place) = reads.iter().rposition(|read| *read == VariantRead::HeldNotMined) {
        return NonceChoice::Replace(place);
    }
    if reads.contains(&VariantRead::Undetermined) {
        return NonceChoice::Undetermined;
    }
    NonceChoice::AskPendingCount
}

/// What a broadcast that no node took means for the replacement, from the text of its last failure.
#[derive(Debug, PartialEq)]
pub(crate) enum RefusalKind {
    /// The nodes ask for a higher fee.
    Fee,
    /// The nonce is used already.
    NonceTooLow,
    /// Anything else.
    Other,
}

/// The kind of the refusal whose text is `text`.
pub(crate) fn refusal_kind(text: &str) -> RefusalKind {
    let lowered = text.to_lowercase();
    if lowered.contains(NONCE_TOO_LOW_PHRASE) {
        return RefusalKind::NonceTooLow;
    }
    if FEE_REFUSAL_PHRASES.iter().any(|phrase| lowered.contains(phrase))
        || classify_fee_cap_below_base_fee(text).is_some()
    {
        return RefusalKind::Fee;
    }
    RefusalKind::Other
}

/// The answer of a call that sends nothing for `reason`.
fn not_sent(reason: &str) -> ClaimReplacement { ClaimReplacement::NotSent(reason.to_owned()) }

impl EthCoin {
    /// Whether this coin replaces a pending legacy claim: an EVM platform coin, and a token whose
    /// `claim_fee_raise_cap` is absent or not 0. TRX and TRC20 coins never do.
    pub(crate) fn replaces_pending_claim(&self) -> bool {
        match self.coin_type {
            EthCoinType::Eth => true,
            EthCoinType::Erc20 { .. } => self.claim_fee_raise_cap.is_none_or(|cap| !cap.is_zero()),
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => false,
        }
    }

    /// The cap of the fee of a replacement of a claim that takes `claimed_amount` and whose first variant is
    /// `first_variant`, in wei: a tenth of the claimed value for a platform coin; for a token its own setting, or
    /// without it [`TOKEN_DEFAULT_CAP_MULTIPLE`] times the worst-case fee of the first variant.
    fn claim_fee_cap(&self, claimed_amount: &BigDecimal, first_variant: &[u8]) -> Result<Option<U256>, String> {
        match self.coin_type {
            EthCoinType::Eth => {
                let claimed = try_s!(wei_from_big_decimal(claimed_amount, self.decimals));
                Ok(Some(claimed / U256::from(PLATFORM_CAP_DIVISOR)))
            },
            EthCoinType::Erc20 { .. } => match self.claim_fee_raise_cap {
                Some(cap) => Ok(Some(cap).filter(|cap| !cap.is_zero())),
                None => {
                    let first = try_s!(signed_eth_tx_from_bytes(first_variant));
                    if first.sender() != self.my_address {
                        return ERR!("the first variant was not signed by the coin's address");
                    }
                    let fee =
                        fee_of(&first).ok_or_else(|| ERRL!("the first variant is of a type that is not replaced"))?;
                    Ok(Some(
                        worst_case_fee(first.gas, &fee).saturating_mul(U256::from(TOKEN_DEFAULT_CAP_MULTIPLE)),
                    ))
                },
            },
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => Ok(None),
        }
    }

    /// The call data of the legacy claim of `payment` with `secret`, as the claim is built
    /// ([`EthCoin::spend_hash_time_locked_payment`]), without a node.
    fn legacy_claim_data(&self, payment: &SignedEthTx, secret: &[u8]) -> Result<Vec<u8>, String> {
        let spend = try_s!(SWAP_CONTRACT.function("receiverSpend"));
        let args = payment
            .data
            .get(4..)
            .ok_or_else(|| ERRL!("the payment carries no call"))?;
        match self.coin_type {
            EthCoinType::Eth => {
                let decoded = try_s!(try_s!(SWAP_CONTRACT.function("ethPayment")).decode_input(args));
                let id = decoded.first().cloned().ok_or_else(|| ERRL!("the payment has no id"))?;
                Ok(try_s!(spend.encode_input(&[
                    id,
                    Token::Uint(payment.value),
                    Token::FixedBytes(secret.to_vec()),
                    Token::Address(Address::default()),
                    Token::Address(payment.sender()),
                ])))
            },
            EthCoinType::Erc20 { token_addr, .. } => {
                let decoded = try_s!(try_s!(SWAP_CONTRACT.function("erc20Payment")).decode_input(args));
                let (Some(id), Some(amount)) = (decoded.first().cloned(), decoded.get(1).cloned()) else {
                    return ERR!("the payment has no id or amount");
                };
                Ok(try_s!(spend.encode_input(&[
                    id,
                    amount,
                    Token::FixedBytes(secret.to_vec()),
                    Token::Address(token_addr),
                    Token::Address(payment.sender()),
                ])))
            },
            EthCoinType::Tron | EthCoinType::Trc20 { .. } => ERR!("a TRON claim is not replaced"),
        }
    }

    /// The read of one variant of the claim, as the read of a kept transaction makes it.
    async fn variant_read(&self, variant: &SignedEthTx) -> VariantRead {
        use crate::eth::alloy_compat::assert_send_future;

        match assert_send_future(self.kept_transaction_read(KeptSend::of(variant))).await {
            Ok(KeptTransactionRead::MinedSucceeded | KeptTransactionRead::MinedFailed) => VariantRead::Mined,
            Ok(KeptTransactionRead::HeldNotMined) => VariantRead::HeldNotMined,
            Ok(KeptTransactionRead::Gone) => VariantRead::NotKnown,
            Err(e) if crate::swap_evidence::is_failed_send_nonce_unused(&e) => VariantRead::NotKnown,
            Err(_) => VariantRead::Undetermined,
        }
    }

    /// The coin's current fee in the form of `pending`, as the send path reads it under the coin's swap gas-fee
    /// policy. A type-2 claim under the legacy policy takes the legacy price as its fee cap.
    async fn current_fee_like(&self, pending: &SwapFee) -> Result<SwapFee, String> {
        match pending {
            SwapFee::Legacy { .. } => Ok(SwapFee::Legacy {
                gas_price: try_s!(self.get_gas_price().compat().await),
            }),
            SwapFee::Eip1559 { chain_id, .. } => {
                let policy = self.swap_gas_fee_policy();
                if policy == SwapGasFeePolicy::Legacy {
                    return Ok(SwapFee::Eip1559 {
                        chain_id: *chain_id,
                        max_fee_per_gas: try_s!(self.get_gas_price().compat().await),
                        max_priority_fee_per_gas: U256::zero(),
                    });
                }
                let estimate = try_s!(self.get_eip1559_gas_fee(false).await);
                eip1559_swap_fee(policy, *chain_id, &estimate)
            },
        }
    }

    /// [`crate::SwapOps::replace_pending_legacy_claim`] for an EVM coin.
    pub(crate) async fn replace_pending_claim(&self, claim: PendingClaimReplacement<'_>) -> ClaimReplacement {
        use crate::eth::alloy_compat::assert_send_future;

        if !self.replaces_pending_claim() {
            return not_sent("the coin does not replace a pending claim");
        }
        let variants: Vec<SignedEthTx> = claim
            .variants
            .iter()
            .filter_map(|bytes| signed_eth_tx_from_bytes(bytes).ok())
            .filter(|tx| tx.sender() == self.my_address)
            .collect();
        let Some(newest) = variants.last() else {
            return not_sent("no variant of the claim was signed by the coin's address");
        };
        let same_claim = (|| -> Result<bool, String> {
            let payment = try_s!(SignedEthTx::new(try_s!(rlp::decode(claim.payment_tx))));
            let contract = try_s!(claim.swap_contract_address.try_to_address());
            let data = try_s!(self.legacy_claim_data(&payment, claim.secret));
            Ok(newest.action == Action::Call(contract) && newest.data == data && newest.value.is_zero())
        })();
        if !matches!(same_claim, Ok(true)) {
            return not_sent("the newest variant is not the claim of this swap");
        }
        let cap = match self.claim_fee_cap(claim.claimed_amount, claim.first_variant) {
            Ok(Some(cap)) => cap,
            Ok(None) => return ClaimReplacement::AtCap { node_answered: false },
            Err(_) => return not_sent("the cap of the fee could not be computed"),
        };
        let Some(ctx) = MmArc::from_weak(&self.ctx) else {
            return not_sent("the context is gone");
        };
        let Ok(coins_ctx) = CoinsContext::from_ctx(&ctx) else {
            return not_sent("the coins context is gone");
        };
        let (chain, addr) = (self.nonce_chain(), self.my_address);
        let lock = coins_ctx
            .evm_nonce_locks
            .lock(&chain, addr, |_, _| match ctx.is_stopping() {
                true => Err(()),
                false => Ok(0.5),
            });
        let Ok(_nonce_lock) = lock.await else {
            return not_sent("the node is stopping");
        };

        let mut reads = Vec::with_capacity(variants.len());
        for variant in &variants {
            reads.push(self.variant_read(variant).await);
        }
        let records = &coins_ctx.evm_accepted_nonces;
        let (nonce, nodes) = match choose_nonce(&reads) {
            NonceChoice::Mined(place) => return ClaimReplacement::Mined(variants[place].clone().into()),
            NonceChoice::Undetermined => return not_sent("the state of a variant of the claim could not be read"),
            NonceChoice::Replace(place) => (variants[place].nonce, self.nonce_readers().nodes),
            NonceChoice::AskPendingCount => {
                let readers = self.nonce_readers();
                let step_one = |round| pending_nonce_answers(addr, &readers.nodes, round, NONCE_ROUND_INTERVAL_S);
                let read = super::eth_stale_nonce::agreed_pending_nonce(
                    records,
                    self.guards_stale_nonce(),
                    self.ticker(),
                    &chain,
                    addr,
                    &readers,
                    step_one,
                );
                let pending = match assert_send_future(read).await {
                    Ok(pending) => pending,
                    Err(_) => return not_sent("the pending nonce count could not be read"),
                };
                if pending.nonce > newest.nonce {
                    return ClaimReplacement::NonceTaken;
                }
                (newest.nonce, pending.nodes)
            },
        };
        if nodes.is_empty() {
            return not_sent("no node to send the replacement to");
        }
        // The pending variant of the nonce: the newest one signed with it.
        let Some(pending) = variants.iter().rev().find(|variant| variant.nonce == nonce) else {
            return not_sent("no variant of the claim carries the nonce");
        };
        let Some(pending_fee) = fee_of(pending) else {
            return not_sent("the pending variant is of a type that is not replaced");
        };
        // After a refusal for the fee the next replacement starts from the refused one.
        let floor = claim
            .fee_floor
            .and_then(|bytes| signed_eth_tx_from_bytes(bytes).ok())
            .filter(|refused| refused.sender() == addr && refused.nonce == nonce)
            .and_then(|refused| fee_of(&refused))
            .filter(|fee| std::mem::discriminant(fee) == std::mem::discriminant(&pending_fee));
        let base = floor.unwrap_or_else(|| pending_fee.clone());
        let current = match assert_send_future(self.current_fee_like(&pending_fee)).await {
            Ok(current) => current,
            Err(_) => return not_sent("the current fee could not be read"),
        };
        let wanted = match replacement_fee(&base, &current) {
            Ok(wanted) => wanted,
            Err(_) => return not_sent("the current fee is not of the form of the pending claim"),
        };
        // Above the cap one replacement at exactly the cap goes out, when that is still a step above the base.
        let (fee, at_cap) = match worst_case_fee(pending.gas, &wanted) > cap {
            false => (wanted, false),
            true => match fee_at_cap(&base, &wanted, pending.gas, cap) {
                Some(fee) => (fee, true),
                None => return ClaimReplacement::AtCap { node_answered: false },
            },
        };
        let tx = SwapTx::new(
            fee.clone(),
            nonce,
            pending.gas,
            pending.action.clone(),
            pending.value,
            pending.data.clone(),
        );
        match assert_send_future(sign_and_send_at_nonce(self, records, &nodes, tx)).await {
            Ok(signed) => ClaimReplacement::Sent {
                tx: signed.into(),
                nonce: Some(nonce.low_u64()),
                fee: match at_cap {
                    true => format!("{}{AT_CAP_TEXT}", fee_text(&fee)),
                    false => fee_text(&fee),
                },
            },
            Err(AtNonceSendError::NotSigned(_)) => not_sent("the replacement could not be signed"),
            Err(AtNonceSendError::NotTaken { tx, text, .. }) => match refusal_kind(&text) {
                RefusalKind::Fee => ClaimReplacement::RefusedForFee {
                    tx: tx.into(),
                    named_min_rate: None,
                },
                RefusalKind::NonceTooLow => not_sent("the nodes answer that the nonce is too low"),
                RefusalKind::Other => not_sent("no node took the replacement"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn wei(n: u64) -> U256 { U256::from(n) }

    #[test]
    fn the_token_setting_is_read_from_the_entry_and_refused_when_malformed() {
        assert_eq!(claim_fee_raise_cap_from_conf(&json!({})).unwrap(), None);
        assert_eq!(
            claim_fee_raise_cap_from_conf(&json!({ "claim_fee_raise_cap": 0 })).unwrap(),
            Some(U256::zero())
        );
        assert_eq!(
            claim_fee_raise_cap_from_conf(&json!({ "claim_fee_raise_cap": "0" })).unwrap(),
            Some(U256::zero())
        );
        assert_eq!(
            claim_fee_raise_cap_from_conf(&json!({ "claim_fee_raise_cap": 0.01 })).unwrap(),
            Some(wei(10_000_000_000_000_000))
        );
        assert_eq!(
            claim_fee_raise_cap_from_conf(&json!({ "claim_fee_raise_cap": "0.002" })).unwrap(),
            Some(wei(2_000_000_000_000_000))
        );
        for bad in [json!(-1), json!("-0.1"), json!("a lot"), json!(true), json!([1])] {
            let err = claim_fee_raise_cap_from_conf(&json!({ "claim_fee_raise_cap": bad })).unwrap_err();
            assert!(err.contains("claim_fee_raise_cap"), "{err}");
        }
    }

    #[test]
    fn the_step_is_ten_percent_rounded_up() {
        assert_eq!(raised_by_step(wei(100)), wei(110));
        assert_eq!(raised_by_step(wei(101)), wei(112));
        assert_eq!(raised_by_step(wei(1)), wei(2));
        assert_eq!(raised_by_step(wei(20_000_000_000)), wei(22_000_000_000));
    }

    /// Each fee field is raised by at least the step and to at least the current fee; a fee cap stays at or above
    /// its tip.
    #[test]
    fn a_replacement_fee_is_raised_on_every_field_and_follows_the_current_fee() {
        let legacy = |gas_price| SwapFee::Legacy {
            gas_price: wei(gas_price),
        };
        assert_eq!(replacement_fee(&legacy(100), &legacy(50)).unwrap(), legacy(110));
        assert_eq!(replacement_fee(&legacy(100), &legacy(300)).unwrap(), legacy(300));
        let typed = |max, tip| SwapFee::Eip1559 {
            chain_id: 1,
            max_fee_per_gas: wei(max),
            max_priority_fee_per_gas: wei(tip),
        };
        assert_eq!(replacement_fee(&typed(100, 10), &typed(50, 5)).unwrap(), typed(110, 11));
        assert_eq!(
            replacement_fee(&typed(100, 10), &typed(90, 30)).unwrap(),
            typed(110, 30)
        );
        assert_eq!(
            replacement_fee(&typed(100, 10), &typed(500, 1)).unwrap(),
            typed(500, 11)
        );
        assert_eq!(replacement_fee(&typed(10, 10), &typed(1, 50)).unwrap(), typed(50, 50));
        assert!(replacement_fee(&legacy(100), &typed(1, 1)).is_err());
    }

    #[test]
    fn the_worst_case_fee_uses_the_gas_price_or_the_fee_cap() {
        assert_eq!(
            worst_case_fee(wei(65_000), &SwapFee::Legacy { gas_price: wei(10) }),
            wei(650_000)
        );
        let typed = SwapFee::Eip1559 {
            chain_id: 1,
            max_fee_per_gas: wei(30),
            max_priority_fee_per_gas: wei(2),
        };
        assert_eq!(worst_case_fee(wei(65_000), &typed), wei(1_950_000));
    }

    /// The fee at the cap: the fee per gas is the cap divided by the gas limit, rounded down; a type-2 tip is the wanted
    /// one, but not above that fee cap; and there is none when that fee is not a step above the base on every field.
    #[test]
    fn the_fee_at_the_cap_is_rounded_down_and_a_step_above_the_base() {
        let legacy = |gas_price| SwapFee::Legacy {
            gas_price: wei(gas_price),
        };
        // 1 000 / 30 is 33.3: the gas price is 33, whose worst case of 990 is at most the cap.
        assert_eq!(
            fee_at_cap(&legacy(10), &legacy(50), wei(30), wei(1_000)),
            Some(legacy(33))
        );
        assert_eq!(
            fee_at_cap(&legacy(30), &legacy(50), wei(30), wei(1_000)),
            Some(legacy(33))
        );
        assert_eq!(fee_at_cap(&legacy(31), &legacy(50), wei(30), wei(1_000)), None);
        assert_eq!(fee_at_cap(&legacy(33), &legacy(50), wei(30), wei(1_000)), None);
        assert_eq!(fee_at_cap(&legacy(10), &legacy(50), U256::zero(), wei(1_000)), None);

        let typed = |max, tip| SwapFee::Eip1559 {
            chain_id: 1,
            max_fee_per_gas: wei(max),
            max_priority_fee_per_gas: wei(tip),
        };
        assert_eq!(
            fee_at_cap(&typed(20, 2), &typed(50, 5), wei(30), wei(1_000)),
            Some(typed(33, 5))
        );
        // A wanted tip above the fee cap at the cap is lowered to it.
        assert_eq!(
            fee_at_cap(&typed(20, 2), &typed(60, 40), wei(30), wei(1_000)),
            Some(typed(33, 33))
        );
        // Either field below the step over the base: none.
        assert_eq!(fee_at_cap(&typed(31, 2), &typed(50, 5), wei(30), wei(1_000)), None);
        assert_eq!(fee_at_cap(&typed(20, 31), &typed(60, 40), wei(30), wei(1_000)), None);
        assert_eq!(fee_at_cap(&legacy(10), &typed(50, 5), wei(30), wei(1_000)), None);
        assert_eq!(fee_at_cap(&typed(10, 1), &legacy(50), wei(30), wei(1_000)), None);
    }

    /// The nonce rule of the plan: a mined variant sends nothing, a held one gives its nonce, an unread one with none
    /// held sends nothing, and otherwise the pending count decides.
    #[test]
    fn the_nonce_is_chosen_from_the_reads_of_the_variants() {
        use VariantRead::*;
        assert_eq!(choose_nonce(&[HeldNotMined, Mined]), NonceChoice::Mined(1));
        assert_eq!(choose_nonce(&[Mined, HeldNotMined]), NonceChoice::Mined(0));
        assert_eq!(choose_nonce(&[NotKnown, HeldNotMined]), NonceChoice::Replace(1));
        assert_eq!(choose_nonce(&[HeldNotMined, NotKnown]), NonceChoice::Replace(0));
        assert_eq!(choose_nonce(&[Undetermined, HeldNotMined]), NonceChoice::Replace(1));
        assert_eq!(choose_nonce(&[NotKnown, Undetermined]), NonceChoice::Undetermined);
        assert_eq!(choose_nonce(&[NotKnown, NotKnown]), NonceChoice::AskPendingCount);
    }

    #[test]
    fn refusals_are_told_apart_by_their_text() {
        assert_eq!(refusal_kind("replacement transaction underpriced"), RefusalKind::Fee);
        assert_eq!(refusal_kind("Transaction Underpriced"), RefusalKind::Fee);
        assert_eq!(
            refusal_kind("max fee per gas less than block base fee"),
            RefusalKind::Fee
        );
        assert_eq!(refusal_kind("nonce too low"), RefusalKind::NonceTooLow);
        assert_eq!(
            refusal_kind("insufficient funds for gas * price + value"),
            RefusalKind::Other
        );
    }
}
