//! # Purpose
//!
//! The least amount of a coin that an own maker order offers (plan `swap-minimum-for-claim-fee`): the claim of a swap
//! pays its fee out of the claimed value, so an order whose volume is only a few times that fee is not worth a swap.
//! The limit is a multiple of the claim fee. This module holds the setting and the result of a reading of the limit;
//! what an order does with it is the ordermatch module's business.
//!
//! # Public exports
//!
//! - [`MIN_VOLUME_CLAIM_FEE_MULTIPLE_KEY`], [`node_claim_fee_multiple`]: the setting, of the node and of a coin.
//! - [`ClaimFeeLimit`], [`ClaimFeeLimitSource`]: a reading, as `MmCoin::claim_fee_limit` returns it.
//!
//! # Invariants
//!
//! - The multiple of a coin entry wins over the node's; the node's applies only to a coin whose fee is read from the
//!   network (`utxo_common::claim_fee_multiple`). A multiple of 0 means no limit.
//! - A warning of this module names the key and the value, nothing else.

use mm2_number::MmNumber;
use serde_json::Value as Json;

/// The key of the setting, at the top level of `MM2.json` and in the coins-file entry of a UTXO coin.
pub const MIN_VOLUME_CLAIM_FEE_MULTIPLE_KEY: &str = "min_volume_claim_fee_multiple";

/// The multiple of a node whose `MM2.json` does not carry [`MIN_VOLUME_CLAIM_FEE_MULTIPLE_KEY`].
pub const DEFAULT_MIN_VOLUME_CLAIM_FEE_MULTIPLE: u64 = 40;

/// A multiple from 1 to below this one is accepted with a warning.
const LOW_MULTIPLE_BELOW: u64 = 10;

/// Where the rate of a [`ClaimFeeLimit`] comes from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaimFeeLimitSource {
    /// The fee rate the server estimates, or the coin's own fixed fee.
    Estimate,
    /// The server answered that it has no estimate, so the limit is that of the default rate.
    NoEstimate,
    /// The rate is exactly the default one and was read through the fee scope of a request, which replaces a missing
    /// estimate by the default: the two cannot be told apart.
    DefaultOrEstimate,
}

/// A reading of a coin's limit: the multiple times the fee of a claim.
#[derive(Clone, Debug, PartialEq)]
pub struct ClaimFeeLimit {
    /// The least amount, in coins.
    pub limit: MmNumber,
    pub source: ClaimFeeLimitSource,
}

/// The warning for a multiple the setting takes but that leaves little of a small swap, `None` for any other.
pub(crate) fn low_multiple_warning(multiple: u64) -> Option<String> {
    (1..LOW_MULTIPLE_BELOW).contains(&multiple).then(|| {
        format!(
            "'{MIN_VOLUME_CLAIM_FEE_MULTIPLE_KEY}' is {multiple}: a swap at the limit loses a large part of its value \
             to the claim fee; {LOW_MULTIPLE_BELOW} or more is recommended, 0 turns the limit off"
        )
    })
}

/// The node's [`MIN_VOLUME_CLAIM_FEE_MULTIPLE_KEY`] of `MM2.json` and the warning to log once at the start, if any.
/// Absent (or JSON `null`): [`DEFAULT_MIN_VOLUME_CLAIM_FEE_MULTIPLE`]. Anything but a whole number of 0 or more: the default too, with a
/// warning.
pub fn node_claim_fee_multiple(conf: &Json) -> (u64, Option<String>) {
    let Some(value) = conf
        .get(MIN_VOLUME_CLAIM_FEE_MULTIPLE_KEY)
        .filter(|value| !value.is_null())
    else {
        return (DEFAULT_MIN_VOLUME_CLAIM_FEE_MULTIPLE, None);
    };
    match value.as_u64() {
        Some(multiple) => (multiple, low_multiple_warning(multiple)),
        None => (
            DEFAULT_MIN_VOLUME_CLAIM_FEE_MULTIPLE,
            Some(format!(
                "Invalid '{MIN_VOLUME_CLAIM_FEE_MULTIPLE_KEY}' {value}: expected a whole number of 0 or more; the \
                 default {DEFAULT_MIN_VOLUME_CLAIM_FEE_MULTIPLE} is used"
            )),
        ),
    }
}

/// Reads [`MIN_VOLUME_CLAIM_FEE_MULTIPLE_KEY`] of a coin entry: `None` when the key is absent (or JSON `null`).
///
/// # Errors
///
/// The JSON text of a value that is not a whole number of 0 or more.
pub(crate) fn coin_claim_fee_multiple(conf: &Json) -> Result<Option<u64>, String> {
    match &conf[MIN_VOLUME_CLAIM_FEE_MULTIPLE_KEY] {
        Json::Null => Ok(None),
        value => value.as_u64().map(Some).ok_or_else(|| value.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_node_setting_has_a_default_and_warns_once_for_a_doubtful_value() {
        assert_eq!(node_claim_fee_multiple(&json!({})), (40, None));
        let null = json!({ "min_volume_claim_fee_multiple": null });
        assert_eq!(node_claim_fee_multiple(&null), (40, None));
        for (value, multiple) in [(json!(0), 0), (json!(10), 10), (json!(40), 40), (json!(1000), 1000)] {
            let conf = json!({ "min_volume_claim_fee_multiple": value });
            assert_eq!(node_claim_fee_multiple(&conf), (multiple, None));
        }
        for low in 1..10 {
            let (multiple, warning) = node_claim_fee_multiple(&json!({ "min_volume_claim_fee_multiple": low }));
            assert_eq!(multiple, low);
            assert!(warning.unwrap().contains("'min_volume_claim_fee_multiple'"));
        }
        for bad in [json!(-1), json!(1.5), json!("40"), json!(true), json!([40])] {
            let (multiple, warning) = node_claim_fee_multiple(&json!({ "min_volume_claim_fee_multiple": bad.clone() }));
            assert_eq!(multiple, 40, "{bad}");
            let warning = warning.unwrap();
            assert!(
                warning.starts_with("Invalid 'min_volume_claim_fee_multiple'"),
                "{warning}"
            );
        }
    }

    #[test]
    fn a_coin_entry_has_no_multiple_a_whole_number_or_an_error() {
        let read = |value: Json| coin_claim_fee_multiple(&json!({ "min_volume_claim_fee_multiple": value }));
        assert_eq!(coin_claim_fee_multiple(&json!({})), Ok(None));
        assert_eq!(read(json!(null)), Ok(None));
        for multiple in [0, 1, 40] {
            assert_eq!(read(json!(multiple)), Ok(Some(multiple)));
        }
        for bad in [json!(-1), json!(1.5), json!("40"), json!(true), json!({})] {
            assert_eq!(read(bad.clone()), Err(bad.to_string()));
        }
    }
}
