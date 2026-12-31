use crate::utxo::header_layout_fallback::{accepted_layout_names, ChainVariant, HeaderKeyValue, HeaderKeys,
                                          HeaderReadPolicy, LogFlags};
use crate::utxo::min_fee_retry::{min_fee_retry_enabled, MinFeeRetry, MIN_FEE_RETRY_KEY};
use crate::utxo::rpc_clients::EstimateFeeMode;
use crate::utxo::{parse_hex_encoded_u32, UtxoCoinConf, DEFAULT_DYNAMIC_FEE_VOLATILITY_PERCENT, KMD_MTP_BLOCK_COUNT,
                  MATURE_CONFIRMATIONS_DEFAULT};
use crate::UtxoActivationParams;
use chain::{header_layouts, HeaderLayout};
use common::log::warn;
use crypto::trezor::utxo::TrezorUtxoCoin;
use crypto::{Bip32Error, ChildNumber};
use derive_more::Display;
use kdf_crypto::ChecksumType;
pub use keys::{Address, AddressFormat as UtxoAddressFormat, AddressHashEnum, KeyPair, Private, Public, Secret,
               Type as ScriptType};
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use script::SignatureVersion;
use serde_json::{self as json, Value as Json};
use std::num::NonZeroU64;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// The `signature_version` values the `SignatureVersion` enum deserializes; keep in step with it.
const ACCEPTED_SIGNATURE_VERSIONS: &str = "\"base\", \"witness_v0\", \"fork_id\", \"fork_id_rxd\"";

/// The version group id of the version 5 (ZIP 225) transaction format, the default of an overwintered
/// coin with `txversion` 5 (ZIP 2003).
const ZIP225_VERSION_GROUP_ID: u32 = 0x26a7_270a;

/// Refuses an overwintered coin whose `txversion` has no transaction layout here (CRD ch.39 R39.11.4V.2):
/// the layouts are the Sapling one of version 4 and the ZIP 225 one of version 5. A coin that is not
/// overwintered builds the Bitcoin layout and takes any `txversion`.
fn check_overwintered_tx_version(tx_version: i32, overwintered: bool) -> UtxoConfResult<()> {
    if overwintered && !matches!(tx_version, 4 | 5) {
        return MmError::err(UtxoConfError::UnsupportedOverwinteredTxVersion { found: tx_version });
    }
    Ok(())
}

/// The coin-configuration key of the sighash suffix (CRD ch.61 R61.3.1).
const SIGHASH_SUFFIX_KEY: &str = "sighash_suffix";

/// The coin-configuration key of the optional sighash-suffix activation height (CRD ch.61 R61.3.2).
const SIGHASH_SUFFIX_HEIGHT_KEY: &str = "sighash_suffix_height";

/// The coin-configuration key that switches the counterparty requirement of CRD ch.61 R61.5A.4 off.
pub(crate) const REQUIRE_SUFFIX_COUNTERPARTY_KEY: &str = "require_suffix_counterparty";

/// The Bitcoin II tickers the missing-suffix warning looks for (CRD ch.61 R61.4.5).
const BC2_TICKERS: [&str; 2] = ["BC2", "BC2-segwit"];

/// The top-level `MM2.json` compatibility switch that selects what a coin-configuration key holding an
/// unrecognised enumeration member does: `false` (the default) fails the activation, the boolean `true` warns
/// once per activation and falls back to the key's default, as the reference does. Only the boolean `true`
/// turns it on. The name is deliberately not specific to one key: any enumeration read from a coin
/// configuration can adopt it. The first consumer is `signature_version`.
pub const COIN_CONF_UNRECOGNISED_ENUM_FALLS_BACK_KEY: &str = "coin_conf_unrecognised_enum_falls_back";

/// What to do with a coin-configuration enumeration key that is present but holds an unrecognised member.
/// An absent key (or JSON `null`) is not affected: it always takes the key's default.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnrecognisedEnumPolicy {
    /// Fail the build with an error naming the key and the value. The default.
    Fail,
    /// Take the key's default and warn, as the reference does silently.
    WarnAndFallBack,
    /// Take the key's default without a warning. For callers that read only address-related fields and never
    /// the signing algorithm, so a value they do not use cannot make them fail.
    NotUsed,
}

impl Default for UnrecognisedEnumPolicy {
    fn default() -> Self { UnrecognisedEnumPolicy::Fail }
}

/// The policy the node's `MM2.json` selects through [`COIN_CONF_UNRECOGNISED_ENUM_FALLS_BACK_KEY`].
pub fn unrecognised_enum_policy(ctx: &MmArc) -> UnrecognisedEnumPolicy {
    if ctx.conf[COIN_CONF_UNRECOGNISED_ENUM_FALLS_BACK_KEY].as_bool() == Some(true) {
        UnrecognisedEnumPolicy::WarnAndFallBack
    } else {
        UnrecognisedEnumPolicy::Fail
    }
}

pub type UtxoConfResult<T> = Result<T, MmError<UtxoConfError>>;

#[derive(Debug, Display)]
pub enum UtxoConfError {
    #[display(fmt = "'name' field is not found in config")]
    CurrencyNameIsNotSet,
    #[display(fmt = "'derivation_path' field is not found in config")]
    DerivationPathIsNotSet,
    #[display(fmt = "'trezor_coin' field is not found in config")]
    TrezorCoinIsNotSet,
    #[display(fmt = "Invalid 'derivation_path' purpose {}. BIP44 is supported only", found)]
    InvalidDerivationPathPurpose {
        found: ChildNumber,
    },
    #[display(
        fmt = "Invalid length '{}' of 'derivation_path'. Expected \"m/purpose'/coin_type'/\" path, i.e 2 children",
        found_children
    )]
    InvalidDerivationPathLen {
        found_children: usize,
    },
    #[display(fmt = "Error deserializing 'derivation_path': {}", _0)]
    ErrorDeserializingDerivationPath(String),
    InvalidConsensusBranchId(String),
    InvalidVersionGroupId(String),
    /// An overwintered (Zcash-family) entry whose `txversion` has no transaction layout in this software
    /// (CRD ch.39 §39.11.4V, R39.11.4V.2).
    #[display(
        fmt = "Invalid 'txversion' {} for an overwintered coin: only the transaction versions 4 and 5 have a layout \
               in this software",
        found
    )]
    UnsupportedOverwinteredTxVersion {
        found: i32,
    },
    /// An overwintered entry with `txversion` 5 that names no `consensus_branch_id`: version 5 has no default.
    #[display(
        fmt = "Missing 'consensus_branch_id' for an overwintered coin with 'txversion' {}: this version has no \
               default branch id; set a hexadecimal string such as \"0x77190ad9\"",
        txversion
    )]
    MissingConsensusBranchId {
        txversion: i32,
    },
    /// The coin's own `fee_estimate_cache_secs` is not an integer from 0 to 600 (CRD ch.38 R38.6.6k item 1).
    InvalidFeeEstimateCacheSecs(String),
    #[display(
        fmt = "Invalid 'fork_id' {}: expected a hexadecimal string such as \"0x40\" that fits 32 bits, or omit the key to use the coin's default",
        found
    )]
    InvalidForkId {
        found: String,
    },
    #[display(
        fmt = "Invalid 'signature_version' {}: expected one of {}, or omit the key to use the coin's default \
               (or set '{}' to true in MM2.json to warn and fall back instead of failing)",
        found,
        ACCEPTED_SIGNATURE_VERSIONS,
        COIN_CONF_UNRECOGNISED_ENUM_FALLS_BACK_KEY
    )]
    InvalidSignatureVersion {
        found: String,
    },
    #[display(
        fmt = "Invalid 'sighash_suffix' {}: expected a hexadecimal string with a 0x prefix such as \"0x01324342\" \
               that fits 32 bits, or omit the key for no suffix",
        found
    )]
    InvalidSighashSuffix {
        found: String,
    },
    #[display(
        fmt = "Invalid 'sighash_suffix_height' {}: expected a non-negative integer, or omit the key",
        found
    )]
    InvalidSighashSuffixHeight {
        found: String,
    },
    #[display(
        fmt = "Invalid 'require_suffix_counterparty' {}: expected the boolean true or false, or omit the key \
               for the default true",
        found
    )]
    InvalidRequireSuffixCounterparty {
        found: String,
    },
    #[display(
        fmt = "'sighash_suffix' {} cannot be combined with 'signature_version' \"fork_id_rxd\": the Radiant \
               signature dialect takes no sighash suffix",
        suffix
    )]
    SighashSuffixWithRadiantDialect {
        suffix: String,
    },
    #[display(
        fmt = "'sighash_suffix' {} cannot be set on a coin whose configuration selects the overwintered (Zcash-family) \
               signature hash: that digest takes no sighash suffix",
        suffix
    )]
    SighashSuffixWithOverwinteredDigest {
        suffix: String,
    },
    InvalidAddressFormat(String),
    InvalidSpvConf(String),
    InvalidDecimals(String),
    #[display(
        fmt = "{}: unrecognized 'protocol.header_layout' value {}; expected one of {}",
        ticker,
        value,
        "accepted_layout_names()"
    )]
    InvalidHeaderLayout {
        ticker: String,
        value: String,
    },
    #[display(
        fmt = "'{}' in MM2.json must be an array of distinct chain_variant names ({}), got {}",
        HEADER_LAYOUT_FALLBACK_FAMILIES_KEY,
        "ChainVariant::names()",
        _0
    )]
    InvalidHeaderLayoutFallbackFamilies(String),
    #[display(
        fmt = "{}: unrecognized 'protocol.chain_variant' value {}; expected one of {}",
        ticker,
        value,
        "accepted_layout_names()"
    )]
    InvalidChainVariant {
        ticker: String,
        value: String,
    },
    /// A coin whose selected layout can name the block identity "not known" for a header it reads asks for header
    /// verification (CRD ch.37 D37.5.11.2, R37.5.14b, R37.5.15f): Kerrigan, Bitcoin Atom.
    #[display(
        fmt = "{}: 'protocol.{}' \"{}\" selects a header layout that cannot name the block identity hash of every \
               header, so it cannot be combined with {}: header verification (SPV) needs that hash; remove {} from \
               the coin entry",
        ticker,
        key,
        value,
        keys,
        keys
    )]
    UnknownIdentityWithSpv {
        ticker: String,
        /// The header key that selected the layout: `header_layout` or `chain_variant`.
        key: &'static str,
        /// The key's value, as the entry writes it.
        value: String,
        /// The key or keys that asked for header verification, quoted and joined with " and ".
        keys: String,
    },
    /// The coin's `unconfirmed_chain_limit` is not a non-negative integer that fits 32 bits.
    #[display(
        fmt = "Invalid '{}' {}: expected a non-negative integer (0 for no limit), or omit the key for the default {}",
        "crate::utxo::chain_room::UNCONFIRMED_CHAIN_LIMIT_KEY",
        found,
        "crate::utxo::chain_room::DEFAULT_UNCONFIRMED_CHAIN_LIMIT"
    )]
    InvalidUnconfirmedChainLimit {
        found: String,
    },
    /// The coin's `claim_replaceable` is not a JSON boolean (plan `legacy-claim-finality-and-fee-raise`, part 4).
    #[display(
        fmt = "Invalid '{}' {}: expected true or false, or omit the key for false",
        "crate::utxo::claim_fee_raise::CLAIM_REPLACEABLE_KEY",
        found
    )]
    InvalidClaimReplaceable {
        found: String,
    },
    /// `claim_replaceable` is `true` on a coin whose legacy claim must not be replaceable (part 4).
    #[display(
        fmt = "'{}' must not be true for {}: {}; remove the key or set it to false",
        "crate::utxo::claim_fee_raise::CLAIM_REPLACEABLE_KEY",
        ticker,
        reason
    )]
    ClaimReplaceableNotAllowed {
        ticker: String,
        reason: &'static str,
    },
    /// The coin's `min_volume_claim_fee_multiple` is not a whole number of 0 or more (plan
    /// `swap-minimum-for-claim-fee`).
    #[display(
        fmt = "Invalid '{}' {}: expected a whole number of 0 or more (0 for no limit), or omit the key for the \
               node's value",
        "crate::claim_fee_limit::MIN_VOLUME_CLAIM_FEE_MULTIPLE_KEY",
        found
    )]
    InvalidMinVolumeClaimFeeMultiple {
        found: String,
    },
}

/// The `MM2.json` key of the node switch that names the coin families whose header reads may fall back
/// to a structural layout probe (CRD ch.37 R37.5.9e).
pub const HEADER_LAYOUT_FALLBACK_FAMILIES_KEY: &str = "header_layout_fallback_families";

/// The families the fallback applies to when `MM2.json` does not carry the key.
const HEADER_LAYOUT_FALLBACK_FAMILIES_DEFAULT: &[&str] = &["BTC"];

/// The `chain_variant` spellings (CRD ch.37 R37.5.1) a family in the switch may take.
/// Reads the node switch `header_layout_fallback_families` (CRD ch.37 R37.5.9e): an array whose every
/// element is one of the nine `chain_variant` spellings, without duplicates; default `["BTC"]` when
/// the key is absent. Anything else (a non-array, a non-string element, an unknown or lowercase
/// spelling, a duplicate) is a configuration error, so a typo cannot quietly change which coins are
/// probed. `[]` is valid and turns the fallback off.
pub fn header_layout_fallback_families(ctx: &MmArc) -> UtxoConfResult<Vec<String>> {
    let Some(value) = ctx.conf.get(HEADER_LAYOUT_FALLBACK_FAMILIES_KEY) else {
        return Ok(HEADER_LAYOUT_FALLBACK_FAMILIES_DEFAULT
            .iter()
            .map(|f| (*f).to_owned())
            .collect());
    };
    let invalid = || UtxoConfError::InvalidHeaderLayoutFallbackFamilies(value.to_string());
    let Json::Array(items) = value else {
        return MmError::err(invalid());
    };
    let mut families: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let family = item
            .as_str()
            .filter(|f| ChainVariant::from_name(f).is_some())
            .or_mm_err(invalid)?;
        if families.iter().any(|f| f == family) {
            return MmError::err(invalid());
        }
        families.push(family.to_owned());
    }
    Ok(families)
}

impl From<Bip32Error> for UtxoConfError {
    fn from(e: Bip32Error) -> Self { UtxoConfError::ErrorDeserializingDerivationPath(e.to_string()) }
}

/// Reads the sighash suffix of the coin entry `conf` (CRD ch.61 R61.3.1). An absent key (or JSON `null`) is
/// no suffix, zero. A present value must be a hexadecimal string with a `0x` prefix that fits 32 bits: a
/// malformed value fails under every [`UnrecognisedEnumPolicy`], because a wrong suffix signs transactions the
/// network rejects.
pub(crate) fn sighash_suffix_from_conf(conf: &Json) -> UtxoConfResult<u32> {
    let value = &conf[SIGHASH_SUFFIX_KEY];
    if value.is_null() {
        return Ok(0);
    }
    let invalid = || UtxoConfError::InvalidSighashSuffix {
        found: value.to_string(),
    };
    let text = value.as_str().or_mm_err(invalid)?;
    let digits = text.strip_prefix("0x").or_mm_err(invalid)?;
    // `from_str_radix` also accepts a leading sign; only plain hexadecimal digits are valid here.
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return MmError::err(invalid());
    }
    u32::from_str_radix(digits, 16).map_to_mm(|_| invalid())
}

/// Reads the counterparty-requirement switch of the coin entry `conf` (CRD ch.61 R61.5A.4): a boolean, `true`
/// when absent (or JSON `null`). Any other value fails under every [`UnrecognisedEnumPolicy`].
pub(crate) fn require_suffix_counterparty_from_conf(conf: &Json) -> UtxoConfResult<bool> {
    let value = &conf[REQUIRE_SUFFIX_COUNTERPARTY_KEY];
    if value.is_null() {
        return Ok(true);
    }
    value
        .as_bool()
        .or_mm_err(|| UtxoConfError::InvalidRequireSuffixCounterparty {
            found: value.to_string(),
        })
}

/// Reads the top-level `min_fee_retry` of the node's configuration (CRD ch.38 R38.6.6o item 9): `None` when the
/// key is absent or not a boolean. The coin's own key wins over it and the default is on.
pub fn min_fee_retry_node_switch(ctx: &MmArc) -> Option<bool> {
    ctx.conf.get(MIN_FEE_RETRY_KEY).and_then(Json::as_bool)
}

pub struct UtxoConfBuilder<'a> {
    conf: &'a Json,
    ticker: &'a str,
    params: &'a UtxoActivationParams,
    /// The node switch `header_layout_fallback_families`, resolved by the caller from `ctx.conf`.
    header_layout_fallback_families: Vec<String>,
    /// The top-level `min_fee_retry` of `ctx.conf`, resolved by the caller (CRD ch.38 R38.6.6o item 9): `None`
    /// when the key is absent.
    min_fee_retry_node_switch: Option<bool>,
    unrecognised_enum_policy: UnrecognisedEnumPolicy,
    /// The coin entry whose `unconfirmed_chain_limit` the coin takes, when it is not the coin's own: a QRC20 token's
    /// sends are transactions of its platform's chain, so it takes the platform's limit.
    chain_limit_conf: Option<Json>,
}

impl<'a> UtxoConfBuilder<'a> {
    pub fn new(conf: &'a Json, params: &'a UtxoActivationParams, ticker: &'a str) -> Self {
        UtxoConfBuilder {
            conf,
            ticker,
            params,
            header_layout_fallback_families: HEADER_LAYOUT_FALLBACK_FAMILIES_DEFAULT
                .iter()
                .map(|f| (*f).to_owned())
                .collect(),
            min_fee_retry_node_switch: None,
            unrecognised_enum_policy: UnrecognisedEnumPolicy::default(),
            chain_limit_conf: None,
        }
    }

    /// Takes `unconfirmed_chain_limit` from the coin entry `conf` (the platform's) instead of the coin's own entry;
    /// `None` keeps the coin's own. A platform without an entry (JSON `null`) gives the default.
    pub fn with_chain_limit_conf(mut self, conf: Option<Json>) -> Self {
        self.chain_limit_conf = conf;
        self
    }

    /// Sets the node-level `header_layout_fallback_families` policy (see [`header_layout_fallback_families`]).
    pub fn with_header_layout_fallback_families(mut self, families: Vec<String>) -> Self {
        self.header_layout_fallback_families = families;
        self
    }

    /// Sets the node-level `min_fee_retry` switch (CRD ch.38 R38.6.6o item 9); see [`min_fee_retry_node_switch`].
    pub fn with_min_fee_retry_node_switch(mut self, switch: Option<bool>) -> Self {
        self.min_fee_retry_node_switch = switch;
        self
    }

    /// Selects what an unrecognised enumeration member in the coin configuration does; see
    /// [`UnrecognisedEnumPolicy`]. Without this call the build fails.
    pub fn with_unrecognised_enum_policy(mut self, policy: UnrecognisedEnumPolicy) -> Self {
        self.unrecognised_enum_policy = policy;
        self
    }

    pub fn build(&self) -> UtxoConfResult<UtxoCoinConf> {
        let (conf, warnings) = self.build_with_warnings()?;
        for warning in warnings {
            warn!("{warning}");
        }
        Ok(conf)
    }

    /// Builds the configuration and returns, instead of logging them, the warnings the build produced.
    fn build_with_warnings(&self) -> UtxoConfResult<(UtxoCoinConf, Vec<String>)> {
        let mut warnings = Vec::new();
        crate::request_fee_scope::per_coin_fee_estimate_cache_secs(&[self.conf])
            .map_to_mm(UtxoConfError::InvalidFeeEstimateCacheSecs)?;
        let checksum_type = self.checksum_type();
        let pub_addr_prefix = self.pub_addr_prefix();
        let p2sh_addr_prefix = self.p2sh_address_prefix();
        let pub_t_addr_prefix = self.pub_t_address_prefix();
        let p2sh_t_addr_prefix = self.p2sh_t_address_prefix();
        let sign_message_prefix = self.sign_message_prefix();

        let wif_prefix = self.wif_prefix();

        let bech32_hrp = self.bech32_hrp();

        let default_address_format = self.default_address_format();

        let asset_chain = self.asset_chain();
        let tx_version = self.tx_version();
        let overwintered = self.overwintered();
        check_overwintered_tx_version(tx_version, overwintered)?;

        let tx_fee_volatility_percent = self.tx_fee_volatility_percent();
        let version_group_id = self.version_group_id(tx_version, overwintered)?;
        let consensus_branch_id = self.consensus_branch_id(tx_version, overwintered)?;
        let fork_id = self.fork_id()?;
        let signature_version = self.signature_version(fork_id, &mut warnings)?;
        let sighash_suffix = self.sighash_suffix()?;
        let sighash_suffix_height = self.sighash_suffix_height()?;
        let require_suffix_counterparty = self.require_suffix_counterparty()?;
        if sighash_suffix != 0 && signature_version == SignatureVersion::ForkIdRxd {
            return MmError::err(UtxoConfError::SighashSuffixWithRadiantDialect {
                suffix: self.conf[SIGHASH_SUFFIX_KEY].to_string(),
            });
        }
        if sighash_suffix != 0 && overwintered {
            return MmError::err(UtxoConfError::SighashSuffixWithOverwinteredDigest {
                suffix: self.conf[SIGHASH_SUFFIX_KEY].to_string(),
            });
        }
        // The callers that read only address-related fields never sign, so the warning is not for them.
        if sighash_suffix == 0
            && BC2_TICKERS.contains(&self.ticker)
            && self.unrecognised_enum_policy != UnrecognisedEnumPolicy::NotUsed
        {
            warnings.push(format!(
                "{}: the coin configuration has no '{}', so the transactions of this coin will be rejected by the \
                 network from block 57,750 on; add \"{}\": \"0x01324342\" to the coin entry",
                self.ticker, SIGHASH_SUFFIX_KEY, SIGHASH_SUFFIX_KEY
            ));
        }

        // should be sufficient to detect zcash by overwintered flag
        let zcash = overwintered;

        let required_confirmations = self.required_confirmations();
        let requires_notarization = self.requires_notarization();

        let mature_confirmations = self.mature_confirmations();

        let is_pos = self.is_pos();
        let is_posv = self.is_posv();
        let segwit = self.segwit();
        let taproot_send = self.taproot_send();
        let force_min_relay_fee = self.conf["force_min_relay_fee"].as_bool().unwrap_or(false);
        let mtp_block_count = self.mtp_block_count();
        let estimate_fee_mode = self.estimate_fee_mode();
        let estimate_fee_blocks = self.estimate_fee_blocks();
        let trezor_coin = self.trezor_coin();
        let enable_spv_proof = self.enable_spv_proof();
        let header_layout = self.header_layout()?;
        let chain_variant = self.chain_variant()?;
        // The callers that read only address-related fields never verify headers, so the refusal is not for them.
        if self.unrecognised_enum_policy != UnrecognisedEnumPolicy::NotUsed {
            self.refuse_unknown_identity_spv(header_layout, chain_variant, enable_spv_proof)?;
        }
        let header_layout = header_layout.map(|value| value.layout);
        let protocol_header_reader = self.protocol_header_reader();
        let unconfirmed_chain_limit = crate::utxo::chain_room::unconfirmed_chain_limit_from_conf(
            self.chain_limit_conf.as_ref().unwrap_or(self.conf),
        )
        .map_to_mm(|found| UtxoConfError::InvalidUnconfirmedChainLimit { found })?;
        let claim_replaceable = crate::utxo::claim_fee_raise::claim_replaceable_from_conf(self.conf)
            .map_to_mm(|found| UtxoConfError::InvalidClaimReplaceable { found })?;
        // The callers that read only address-related fields never build a claim, so the refusal is not for them.
        if claim_replaceable && self.unrecognised_enum_policy != UnrecognisedEnumPolicy::NotUsed {
            if let Some(reason) = crate::utxo::claim_fee_raise::claim_never_replaceable(self.ticker, self.conf) {
                return MmError::err(UtxoConfError::ClaimReplaceableNotAllowed {
                    ticker: self.ticker.to_owned(),
                    reason,
                });
            }
        }

        let min_volume_claim_fee_multiple = crate::claim_fee_limit::coin_claim_fee_multiple(self.conf)
            .map_to_mm(|found| UtxoConfError::InvalidMinVolumeClaimFeeMultiple { found })?;
        // The callers that read only address-related fields have no orders, so the warning is not for them.
        if self.unrecognised_enum_policy != UnrecognisedEnumPolicy::NotUsed {
            let warning = min_volume_claim_fee_multiple.and_then(crate::claim_fee_limit::low_multiple_warning);
            warnings.extend(warning.map(|warning| format!("{}: {warning}", self.ticker)));
        }

        let conf = UtxoCoinConf {
            ticker: self.ticker.to_owned(),
            is_pos,
            is_posv,
            requires_notarization,
            overwintered,
            pub_addr_prefix,
            p2sh_addr_prefix,
            pub_t_addr_prefix,
            p2sh_t_addr_prefix,
            sign_message_prefix,
            bech32_hrp,
            segwit,
            taproot_send,
            wif_prefix,
            tx_version,
            default_address_format,
            asset_chain,
            tx_fee_volatility_percent,
            version_group_id,
            consensus_branch_id,
            zcash,
            checksum_type,
            signature_version,
            fork_id,
            sighash_suffix,
            sighash_suffix_height,
            require_suffix_counterparty,
            required_confirmations: required_confirmations.into(),
            force_min_relay_fee,
            mtp_block_count,
            estimate_fee_mode,
            mature_confirmations,
            estimate_fee_blocks,
            trezor_coin,
            enable_spv_proof,
            header_layout,
            chain_variant,
            protocol_header_reader,
            header_layout_fallback_families: self.header_layout_fallback_families.clone(),
            header_layout_fallback_logged: Arc::new(AtomicBool::new(false)),
            header_time_only_logged: Arc::new(AtomicBool::new(false)),
            header_layout_missing_key_logged: Arc::new(AtomicBool::new(false)),
            min_fee_retry: MinFeeRetry::new(min_fee_retry_enabled(self.conf, self.min_fee_retry_node_switch)),
            unconfirmed_chain_limit,
            claim_replaceable,
            min_volume_claim_fee_multiple,
        };
        Ok((conf, warnings))
    }

    fn checksum_type(&self) -> ChecksumType {
        match self.ticker {
            "GRS" => ChecksumType::DGROESTL512,
            "SMART" => ChecksumType::KECCAK256,
            _ => ChecksumType::DSHA256,
        }
    }

    fn pub_addr_prefix(&self) -> u8 {
        let pubtype = self.conf["pubtype"]
            .as_u64()
            .unwrap_or(if self.ticker == "BTC" { 0 } else { 60 });
        pubtype as u8
    }

    fn p2sh_address_prefix(&self) -> u8 {
        self.conf["p2shtype"]
            .as_u64()
            .unwrap_or(if self.ticker == "BTC" { 5 } else { 85 }) as u8
    }

    fn pub_t_address_prefix(&self) -> u8 { self.conf["taddr"].as_u64().unwrap_or(0) as u8 }

    fn p2sh_t_address_prefix(&self) -> u8 { self.conf["taddr"].as_u64().unwrap_or(0) as u8 }

    fn sign_message_prefix(&self) -> Option<String> {
        json::from_value(self.conf["sign_message_prefix"].clone()).unwrap_or(None)
    }

    fn wif_prefix(&self) -> u8 {
        let wiftype = self.conf["wiftype"]
            .as_u64()
            .unwrap_or(if self.ticker == "BTC" { 128 } else { 188 });
        wiftype as u8
    }

    fn bech32_hrp(&self) -> Option<String> { json::from_value(self.conf["bech32_hrp"].clone()).unwrap_or(None) }

    fn default_address_format(&self) -> UtxoAddressFormat {
        let mut address_format: UtxoAddressFormat =
            json::from_value(self.conf["address_format"].clone()).unwrap_or(UtxoAddressFormat::Standard);

        if let UtxoAddressFormat::CashAddress {
            network: _,
            ref mut pub_addr_prefix,
            ref mut p2sh_addr_prefix,
        } = address_format
        {
            *pub_addr_prefix = self.pub_addr_prefix();
            *p2sh_addr_prefix = self.p2sh_address_prefix();
        }

        address_format
    }

    fn asset_chain(&self) -> bool { self.conf["asset"].as_str().is_some() }

    fn tx_version(&self) -> i32 { self.conf["txversion"].as_i64().unwrap_or(1) as i32 }

    fn overwintered(&self) -> bool { self.conf["overwintered"].as_u64().unwrap_or(0) == 1 }

    fn tx_fee_volatility_percent(&self) -> f64 {
        match self.conf["txfee_volatility_percent"].as_f64() {
            Some(volatility) => volatility,
            None => DEFAULT_DYNAMIC_FEE_VOLATILITY_PERCENT,
        }
    }

    fn version_group_id(&self, tx_version: i32, overwintered: bool) -> UtxoConfResult<u32> {
        let version_group_id = match self.conf["version_group_id"].as_str() {
            Some(s) => parse_hex_encoded_u32(s).mm_err(UtxoConfError::InvalidVersionGroupId)?,
            None => {
                if tx_version == 3 && overwintered {
                    0x03c4_8270
                } else if tx_version == 4 && overwintered {
                    0x892f_2085
                } else if tx_version == 5 && overwintered {
                    // The version group id of the ZIP 225 transaction format (ZIP 2003).
                    ZIP225_VERSION_GROUP_ID
                } else {
                    0
                }
            },
        };
        Ok(version_group_id)
    }

    fn consensus_branch_id(&self, tx_version: i32, overwintered: bool) -> UtxoConfResult<u32> {
        let consensus_branch_id = match self.conf["consensus_branch_id"].as_str() {
            Some(s) => parse_hex_encoded_u32(s).mm_err(UtxoConfError::InvalidConsensusBranchId)?,
            None => match tx_version {
                3 => 0x5ba8_1b19,
                4 => 0x76b8_09bb,
                // The branch id changes with every network upgrade, so a version 5 entry has to name it.
                5 if overwintered => {
                    return MmError::err(UtxoConfError::MissingConsensusBranchId { txversion: tx_version })
                },
                _ => 0,
            },
        };
        Ok(consensus_branch_id)
    }

    fn signature_version(&self, fork_id: u32, warnings: &mut Vec<String>) -> UtxoConfResult<SignatureVersion> {
        let default = || {
            if self.ticker == "BCH" || fork_id != 0 {
                SignatureVersion::ForkId
            } else {
                SignatureVersion::Base
            }
        };
        let value = &self.conf["signature_version"];
        // An absent key (or an explicit `null`) takes the default. A present value that is not recognised
        // takes it only if the node's policy says so, and then not silently: a coin that signs under a
        // sighash algorithm nobody asked for is rejected by the network.
        if value.is_null() {
            return Ok(default());
        }
        match json::from_value(value.clone()) {
            Ok(signature_version) => Ok(signature_version),
            Err(_) => match self.unrecognised_enum_policy {
                UnrecognisedEnumPolicy::Fail => MmError::err(UtxoConfError::InvalidSignatureVersion {
                    found: value.to_string(),
                }),
                UnrecognisedEnumPolicy::WarnAndFallBack => {
                    let fallback = default();
                    warnings.push(format!(
                        "{}: unrecognised 'signature_version' {} in the coin configuration (expected one of {}), \
                         falling back to {:?} because '{}' is true",
                        self.ticker,
                        value,
                        ACCEPTED_SIGNATURE_VERSIONS,
                        fallback,
                        COIN_CONF_UNRECOGNISED_ENUM_FALLS_BACK_KEY
                    ));
                    Ok(fallback)
                },
                UnrecognisedEnumPolicy::NotUsed => Ok(default()),
            },
        }
    }

    /// An absent key (or JSON `null`) takes the coin's default. A present value must be a hexadecimal string
    /// that fits 32 bits: this is a malformed value, not an unrecognised enumeration member, so it fails under
    /// every [`UnrecognisedEnumPolicy`].
    fn fork_id(&self) -> UtxoConfResult<u32> {
        let default_fork_id = match self.ticker {
            "BCH" => 0x40,
            _ => 0,
        };
        let value = &self.conf["fork_id"];
        if value.is_null() {
            return Ok(default_fork_id);
        }
        let invalid = || UtxoConfError::InvalidForkId {
            found: value.to_string(),
        };
        let hex_string = value.as_str().or_mm_err(invalid)?;
        u32::from_str_radix(hex_string.trim_start_matches("0x"), 16).map_to_mm(|_| invalid())
    }

    /// Reads the sighash suffix (CRD ch.61 R61.3.1). An absent key (or JSON `null`) is no suffix, zero. A
    /// present value must be a hexadecimal string with a `0x` prefix that fits 32 bits: a malformed value fails
    /// under every [`UnrecognisedEnumPolicy`], because a wrong suffix signs transactions the network rejects.
    fn sighash_suffix(&self) -> UtxoConfResult<u32> { sighash_suffix_from_conf(self.conf) }

    /// Reads the optional sighash-suffix activation height (CRD ch.61 R61.3.2): a non-negative integer. The
    /// first implementation validates it and carries it on the configuration, but no signing site gates on it
    /// (decision D1).
    fn sighash_suffix_height(&self) -> UtxoConfResult<Option<u64>> {
        let value = &self.conf[SIGHASH_SUFFIX_HEIGHT_KEY];
        if value.is_null() {
            return Ok(None);
        }
        value
            .as_u64()
            .map(Some)
            .or_mm_err(|| UtxoConfError::InvalidSighashSuffixHeight {
                found: value.to_string(),
            })
    }

    /// Reads the counterparty-requirement switch (CRD ch.61 R61.5A.4): a boolean, `true` when absent (or JSON
    /// `null`). Any other value fails under every [`UnrecognisedEnumPolicy`].
    fn require_suffix_counterparty(&self) -> UtxoConfResult<bool> { require_suffix_counterparty_from_conf(self.conf) }

    fn required_confirmations(&self) -> u64 {
        // param from request should override the config
        self.params
            .required_confirmations
            .unwrap_or_else(|| self.conf["required_confirmations"].as_u64().unwrap_or(1))
    }

    fn requires_notarization(&self) -> AtomicBool {
        self.params
            .requires_notarization
            .unwrap_or_else(|| self.conf["requires_notarization"].as_bool().unwrap_or(false))
            .into()
    }

    fn mature_confirmations(&self) -> u32 {
        self.conf["mature_confirmations"]
            .as_u64()
            .map(|x| x as u32)
            .unwrap_or(MATURE_CONFIRMATIONS_DEFAULT)
    }

    fn is_pos(&self) -> bool { self.conf["isPoS"].as_u64() == Some(1) }

    /// The `isPoSV` key, read like `isPoS` (CRD ch.38 R38.6.1, status note of 2026-12-09).
    fn is_posv(&self) -> bool { self.conf["isPoSV"].as_u64() == Some(1) }

    fn segwit(&self) -> bool { self.conf["segwit"].as_bool().unwrap_or(false) }

    /// The `taproot_send` key (CRD ch.38 R38.6.2a item 1): `false` unless the entry has it as `true`.
    fn taproot_send(&self) -> bool { self.conf["taproot_send"].as_bool().unwrap_or(false) }

    fn mtp_block_count(&self) -> NonZeroU64 {
        json::from_value(self.conf["mtp_block_count"].clone()).unwrap_or(KMD_MTP_BLOCK_COUNT)
    }

    fn estimate_fee_mode(&self) -> Option<EstimateFeeMode> {
        json::from_value(self.conf["estimate_fee_mode"].clone()).unwrap_or(None)
    }

    fn estimate_fee_blocks(&self) -> u32 { json::from_value(self.conf["estimate_fee_blocks"].clone()).unwrap_or(1) }

    fn trezor_coin(&self) -> Option<TrezorUtxoCoin> {
        json::from_value(self.conf["trezor_coin"].clone()).unwrap_or_default()
    }

    fn enable_spv_proof(&self) -> bool { self.conf["enable_spv_proof"].as_bool().unwrap_or(false) }

    /// Refuses header verification for a coin whose selected layout can name the block identity "not known" for a
    /// header it reads, by either key (CRD ch.37 D37.5.11.2, R37.5.14b, R37.5.15f): `enable_spv_proof` set to true or a
    /// non-null `spv_conf`. Header storage, proofs and linkage need the chain's block identity hash, which
    /// `BlockHeader::hash` does not compute for such a header (Kerrigan: every header; Bitcoin Atom: a proof-of-stake
    /// header). The layout says so itself ([`chain::HeaderLayout::may_name_unknown_identity`]). The selected layout is
    /// the one of `header_layout` when that key is present (R37.5.9a), else the one of `chain_variant`.
    fn refuse_unknown_identity_spv(
        &self,
        header_layout: Option<HeaderKeyValue>,
        chain_variant: Option<HeaderKeyValue>,
        enable_spv_proof: bool,
    ) -> UtxoConfResult<()> {
        let (key, selected) = match (header_layout, chain_variant) {
            (Some(value), _) => ("header_layout", value),
            (None, Some(value)) => ("chain_variant", value),
            (None, None) => return Ok(()),
        };
        if !selected.layout.may_name_unknown_identity() {
            return Ok(());
        }
        let mut keys = Vec::new();
        if enable_spv_proof {
            keys.push("'enable_spv_proof'");
        }
        if !self.conf["spv_conf"].is_null() {
            keys.push("'spv_conf'");
        }
        if keys.is_empty() {
            return Ok(());
        }
        MmError::err(UtxoConfError::UnknownIdentityWithSpv {
            ticker: self.ticker.to_owned(),
            key,
            value: selected.name.to_owned(),
            keys: keys.join(" and "),
        })
    }

    /// Reads the Reloaded-only `protocol.header_layout` key (CRD ch.37 R37.5.9, R37.5.14): from the
    /// raw `protocol` object beside `type`, as a plain case-sensitive string, outside the typed
    /// protocol descriptor. Absent means no effect; any present value that is not a name of the layout
    /// table (including a non-string) fails the coin build and falls back to nothing.
    ///
    /// Precedence (R37.5.9a): the layout read here governs the coin's header reads over the family
    /// `chain_variant` pins; `chain_variant` is still read and validated beside it.
    fn header_layout(&self) -> UtxoConfResult<Option<HeaderKeyValue>> {
        let Some(value) = self.conf["protocol"].get("header_layout") else {
            return Ok(None);
        };
        value
            .as_str()
            .and_then(HeaderKeyValue::from_value)
            .map(Some)
            .or_mm_err(|| UtxoConfError::InvalidHeaderLayout {
                ticker: self.ticker.to_owned(),
                value: value.to_string(),
            })
    }

    /// Reads `protocol.chain_variant` (CRD ch.37 R37.5.1, R37.5.14): from the raw `protocol` object
    /// beside `type`, as a plain string compared exactly and case-sensitively against the names of the
    /// layout table, the same names `header_layout` accepts, outside the typed protocol descriptor.
    /// Absent means no key; any present value that is not a name of the table (including a non-string)
    /// fails the coin build.
    fn chain_variant(&self) -> UtxoConfResult<Option<HeaderKeyValue>> {
        let Some(value) = self.conf["protocol"].get("chain_variant") else {
            return Ok(None);
        };
        value
            .as_str()
            .and_then(HeaderKeyValue::from_value)
            .map(Some)
            .or_mm_err(|| UtxoConfError::InvalidChainVariant {
                ticker: self.ticker.to_owned(),
                value: value.to_string(),
            })
    }

    /// The header read policy that this entry's header keys and the node switch select, with log flags of its own.
    /// Reads no other key of the entry. For a coin that reads the chain of another entry: a QRC20 token reads its
    /// platform's when it refreshes the block window of the record it shares (CRD ch.38 R38.5B.10 item 5).
    ///
    /// # Errors
    ///
    /// The entry's `protocol.header_layout` or `protocol.chain_variant` holds a value outside its closed set.
    pub(crate) fn header_read_policy(&self) -> UtxoConfResult<HeaderReadPolicy> {
        let keys = HeaderKeys {
            ticker: self.ticker,
            header_layout: self.header_layout()?.map(|value| value.layout),
            chain_variant: self.chain_variant()?,
            protocol_header_reader: self.protocol_header_reader(),
            fallback_families: &self.header_layout_fallback_families,
        };
        Ok(HeaderReadPolicy::for_keys(&keys, LogFlags::default()))
    }

    /// The reader of a coin with neither header key: Qtum for the QTUM and QRC20 protocol types,
    /// the default layout otherwise. A documented divergence from R37.5.1, which maps an absent key to
    /// the default family for every protocol type; the maintainer keeps it.
    fn protocol_header_reader(&self) -> &'static dyn HeaderLayout {
        match self.conf["protocol"]["type"].as_str() {
            Some("QTUM") | Some("QRC20") => header_layouts::QTUM,
            _ => header_layouts::default_layout(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utxo::EnableCoinScanPolicy;
    use crate::utxo::UtxoRpcMode;
    use crate::PrivKeyActivationPolicy;
    use serde_json::json;

    fn params() -> UtxoActivationParams {
        UtxoActivationParams {
            mode: UtxoRpcMode::Native,
            utxo_merge_params: None,
            tx_history: false,
            required_confirmations: None,
            requires_notarization: None,
            address_format: None,
            gap_limit: None,
            min_addresses_number: None,
            scan_policy: EnableCoinScanPolicy::default(),
            priv_key_policy: PrivKeyActivationPolicy::IguanaPrivKey,
            check_utxo_maturity: None,
            path_to_address: None,
            swap_evidence_node: None,
        }
    }

    fn build(ticker: &str, conf: Json) -> UtxoConfResult<UtxoCoinConf> {
        UtxoConfBuilder::new(&conf, &params(), ticker).build()
    }

    fn build_with(ticker: &str, conf: Json, policy: UnrecognisedEnumPolicy) -> UtxoConfResult<UtxoCoinConf> {
        UtxoConfBuilder::new(&conf, &params(), ticker)
            .with_unrecognised_enum_policy(policy)
            .build()
    }

    fn warnings_of(ticker: &str, conf: Json, policy: UnrecognisedEnumPolicy) -> (UtxoCoinConf, Vec<String>) {
        UtxoConfBuilder::new(&conf, &params(), ticker)
            .with_unrecognised_enum_policy(policy)
            .build_with_warnings()
            .unwrap()
    }

    /// CRD ch.38 R38.6.6k item 1: a coin's own `fee_estimate_cache_secs` is an integer from 0 to 600, or the
    /// build fails naming the key.
    #[test]
    fn fee_estimate_cache_secs_of_a_coin_is_zero_to_six_hundred() {
        for secs in [json!(0), json!(15), json!(600)] {
            build("RIN", json!({"coin": "RIN", "fee_estimate_cache_secs": secs})).unwrap();
        }
        build("RIN", json!({"coin": "RIN"})).unwrap();
        for bad in [json!(601), json!(-1), json!("5"), json!(1.5), json!(null)] {
            let err = build("RIN", json!({"coin": "RIN", "fee_estimate_cache_secs": bad.clone()})).unwrap_err();
            assert!(err.to_string().contains("fee_estimate_cache_secs"), "{bad}: {err}");
        }
    }

    /// Plan `swap-minimum-for-claim-fee`: the coin's own `min_volume_claim_fee_multiple` is a whole number of 0 or
    /// more, absent (or `null`) without one, and anything else refuses the activation with an error that names the key.
    /// 1 to 9 is taken with one warning, which a caller that reads only address fields does not get.
    #[test]
    fn min_volume_claim_fee_multiple_of_a_coin_is_a_whole_number_or_absent() {
        const KEY: &str = "min_volume_claim_fee_multiple";
        let policy = UnrecognisedEnumPolicy::Fail;
        let entry = |value: Json| json!({"coin": "RIN", "pubtype": 60, "min_volume_claim_fee_multiple": value});
        let (absent, warnings) = warnings_of("RIN", json!({"coin": "RIN", "pubtype": 60}), policy);
        assert_eq!((absent.min_volume_claim_fee_multiple, warnings), (None, Vec::new()));
        for (value, multiple) in [
            (json!(null), None),
            (json!(0), Some(0)),
            (json!(10), Some(10)),
            (json!(40), Some(40)),
        ] {
            let (conf, warnings) = warnings_of("RIN", entry(value.clone()), policy);
            assert_eq!(conf.min_volume_claim_fee_multiple, multiple, "{value}");
            assert_eq!(warnings, Vec::<String>::new(), "{value}");
        }
        for low in 1..10 {
            let (conf, warnings) = warnings_of("RIN", entry(json!(low)), policy);
            assert_eq!(conf.min_volume_claim_fee_multiple, Some(low));
            assert_eq!(warnings.len(), 1, "{low}");
            assert!(warnings[0].starts_with("RIN: ") && warnings[0].contains(KEY));
            assert!(warnings_of("RIN", entry(json!(low)), UnrecognisedEnumPolicy::NotUsed)
                .1
                .is_empty());
        }
        for bad in [json!(-1), json!(1.5), json!("40"), json!(true), json!([])] {
            let err = build_with("RIN", entry(bad.clone()), policy).unwrap_err().into_inner();
            assert!(
                matches!(err, UtxoConfError::InvalidMinVolumeClaimFeeMultiple { .. }),
                "{bad}: {err:?}"
            );
            assert!(err.to_string().contains(KEY), "{bad}: {err}");
        }
    }

    /// The node's multiple applies to a coin whose fee is read from the network. An entry without `txfee` has a
    /// fixed fee, so it is not one of them; `txfee: 0` asks for the network's.
    #[test]
    fn an_entry_without_txfee_has_a_fixed_fee() {
        use crate::utxo::utxo_builder::utxo_coin_builder::{classify_tx_fee_conf, TxFeeConfClass};
        assert!(matches!(classify_tx_fee_conf(&json!({})), TxFeeConfClass::Fixed(_)));
        assert!(matches!(
            classify_tx_fee_conf(&json!({"txfee": 0})),
            TxFeeConfClass::Dynamic
        ));
    }

    /// CRD ch.38 R38.6.1, status note of 2026-12-09: `isPoSV: 1` gives the PoSV setting; without it, or with
    /// another value, the setting is off. `isPoS` stays its own key.
    #[test]
    fn is_posv_follows_the_is_posv_key() {
        let conf = build("RDD", json!({"coin": "RDD", "isPoSV": 1, "txversion": 2})).unwrap();
        assert!(conf.is_posv);
        assert!(!conf.is_pos);
        for entry in [
            json!({"coin": "RDD"}),
            json!({"coin": "RDD", "isPoSV": 0}),
            json!({"coin": "RDD", "isPoSV": true}),
            json!({"coin": "RDD", "isPoS": 1}),
        ] {
            assert!(!build("RDD", entry.clone()).unwrap().is_posv, "{entry}");
        }
        assert!(build("PPC", json!({"coin": "PPC", "isPoS": 1})).unwrap().is_pos);
    }

    /// The limit of unconfirmed transactions in one chain is 25 for every UTXO coin entry that does not set
    /// `unconfirmed_chain_limit` (a standard coin, an overwintered one, a BCH-style one, QTUM), the value of the key
    /// when it sets one, and `0` turns the check off. Any other value fails the build naming the key.
    #[test]
    fn unconfirmed_chain_limit_is_25_unless_the_coin_sets_it() {
        use crate::utxo::chain_room::DEFAULT_UNCONFIRMED_CHAIN_LIMIT;
        assert_eq!(DEFAULT_UNCONFIRMED_CHAIN_LIMIT, 25);
        let entries = [
            ("RIN", json!({"coin": "RIN", "protocol": {"type": "UTXO"}})),
            (
                "ZEC",
                json!({"coin": "ZEC", "overwintered": 1, "txversion": 4, "protocol": {"type": "UTXO"}}),
            ),
            (
                "BCH",
                json!({"coin": "BCH", "fork_id": "0x40", "protocol": {"type": "BCH", "protocol_data": {"slp_prefix": "slptest"}}}),
            ),
            ("QTUM", json!({"coin": "QTUM", "protocol": {"type": "QTUM"}})),
            ("NULL", json!({"coin": "NULL", "unconfirmed_chain_limit": null})),
        ];
        for (ticker, conf) in entries {
            assert_eq!(build(ticker, conf).unwrap().unconfirmed_chain_limit, 25, "{ticker}");
        }
        for limit in [0u32, 1, 50, 101] {
            let conf = json!({"coin": "RIN", "unconfirmed_chain_limit": limit});
            assert_eq!(build("RIN", conf).unwrap().unconfirmed_chain_limit, limit);
        }
        for bad in [
            json!(-1),
            json!("25"),
            json!(2.5),
            json!(4_294_967_296u64),
            json!(true),
            json!([25]),
        ] {
            let err = build("RIN", json!({"coin": "RIN", "unconfirmed_chain_limit": bad.clone()})).unwrap_err();
            assert!(err.to_string().contains("unconfirmed_chain_limit"), "{bad}: {err}");
        }
    }

    /// A coin built with its platform's entry for the limit (a QRC20 token) takes the platform's limit, whatever its
    /// own entry says, and the default when the platform has no entry or no key.
    #[test]
    fn a_coin_with_a_platform_entry_for_the_limit_takes_the_platforms_limit() {
        let token = json!({"coin": "QRC", "unconfirmed_chain_limit": 40, "protocol": {"type": "QRC20"}});
        let with_platform = |platform: Option<Json>| {
            UtxoConfBuilder::new(&token, &params(), "QRC")
                .with_chain_limit_conf(platform)
                .build()
        };
        assert_eq!(with_platform(None).unwrap().unconfirmed_chain_limit, 40);
        let qtum = json!({"coin": "QTUM", "unconfirmed_chain_limit": 10});
        assert_eq!(with_platform(Some(qtum)).unwrap().unconfirmed_chain_limit, 10);
        assert_eq!(
            with_platform(Some(json!({"coin": "QTUM"})))
                .unwrap()
                .unconfirmed_chain_limit,
            25
        );
        assert_eq!(with_platform(Some(Json::Null)).unwrap().unconfirmed_chain_limit, 25);
        let bad = json!({"coin": "QTUM", "unconfirmed_chain_limit": "x"});
        assert!(with_platform(Some(bad)).is_err());
    }

    fn rxd_conf() -> Json { json!({"coin": "RXD", "fork_id": "0x40", "signature_version": "fork_id_rxd"}) }

    /// A coin entry whose `signature_version` is genuinely unrecognised (the Radiant value used to play this
    /// role before the fourth accepted value existed).
    fn unknown_value_conf() -> Json { json!({"coin": "RXD", "fork_id": "0x40", "signature_version": "fork_id_xyz"}) }

    #[test]
    fn policy_follows_the_mm2_json_switch_and_only_the_boolean_true_turns_it_on() {
        use mm2_core::mm_ctx::MmCtxBuilder;
        let policy = |conf: Json| unrecognised_enum_policy(&MmCtxBuilder::new().with_conf(conf).into_mm_arc());
        assert_eq!(policy(json!({})), UnrecognisedEnumPolicy::Fail);
        assert_eq!(
            policy(json!({ COIN_CONF_UNRECOGNISED_ENUM_FALLS_BACK_KEY: true })),
            UnrecognisedEnumPolicy::WarnAndFallBack
        );
        for off in [json!(false), json!("true"), json!(1), json!(null)] {
            let conf = json!({ COIN_CONF_UNRECOGNISED_ENUM_FALLS_BACK_KEY: off });
            assert_eq!(policy(conf), UnrecognisedEnumPolicy::Fail, "{off}");
        }
    }

    #[test]
    fn the_default_policy_is_fail() {
        // `build` without `with_unrecognised_enum_policy` is what a caller that forgets the call gets.
        assert!(build("RXD", unknown_value_conf()).is_err());
        assert_eq!(UnrecognisedEnumPolicy::default(), UnrecognisedEnumPolicy::Fail);
    }

    #[test]
    fn unrecognised_signature_version_warns_once_and_falls_back_when_the_switch_selects_it() {
        let (conf, warnings) = warnings_of("RXD", unknown_value_conf(), UnrecognisedEnumPolicy::WarnAndFallBack);
        // The entry's `fork_id` is non-zero, so the absent-key default is `ForkId`.
        assert_eq!(conf.signature_version, SignatureVersion::ForkId);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let w = &warnings[0];
        assert!(w.contains("signature_version"), "the key must be named: {w}");
        assert!(w.contains("fork_id_xyz"), "the value must be named: {w}");
        assert!(w.contains(COIN_CONF_UNRECOGNISED_ENUM_FALLS_BACK_KEY), "{w}");

        // The fallback is the absent-key default, not a fixed value.
        let conf = build_with(
            "XYZ",
            json!({"coin": "XYZ", "signature_version": "nope"}),
            UnrecognisedEnumPolicy::WarnAndFallBack,
        )
        .unwrap();
        assert_eq!(conf.signature_version, SignatureVersion::Base);
    }

    #[test]
    fn not_used_policy_falls_back_without_a_warning() {
        let (conf, warnings) = warnings_of("RXD", unknown_value_conf(), UnrecognisedEnumPolicy::NotUsed);
        assert_eq!(conf.signature_version, SignatureVersion::ForkId);
        assert!(warnings.is_empty());
    }

    #[test]
    fn no_warning_for_recognised_absent_or_null_values_under_either_switch_setting() {
        for policy in [UnrecognisedEnumPolicy::Fail, UnrecognisedEnumPolicy::WarnAndFallBack] {
            for conf in [
                json!({"coin": "XYZ"}),
                json!({"coin": "XYZ", "signature_version": null}),
                json!({"coin": "XYZ", "signature_version": "witness_v0"}),
            ] {
                let (_, warnings) = warnings_of("XYZ", conf.clone(), policy);
                assert!(warnings.is_empty(), "{policy:?} {conf}: {warnings:?}");
            }
            let conf = build_with("XYZ", json!({"coin": "XYZ"}), policy).unwrap();
            assert_eq!(conf.signature_version, SignatureVersion::Base);
        }
    }

    #[test]
    fn a_malformed_fork_id_fails_instead_of_panicking_under_every_policy() {
        for policy in [
            UnrecognisedEnumPolicy::Fail,
            UnrecognisedEnumPolicy::WarnAndFallBack,
            UnrecognisedEnumPolicy::NotUsed,
        ] {
            for bad in ["0xZZ", "", "0x", "zz", "0x1ffffffff"] {
                let err = build_with("XYZ", json!({"coin": "XYZ", "fork_id": bad}), policy)
                    .err()
                    .unwrap_or_else(|| panic!("fork_id {bad:?} must fail under {policy:?}"));
                let msg = err.to_string();
                assert!(msg.contains("fork_id") && msg.contains(bad), "{msg}");
            }
        }
    }

    #[test]
    fn a_non_string_fork_id_fails_instead_of_taking_the_default() {
        for bad in [json!(64), json!(true), json!(["0x40"]), json!({"a": 1})] {
            let err = build("XYZ", json!({"coin": "XYZ", "fork_id": bad}))
                .err()
                .unwrap_or_else(|| panic!("fork_id {bad} must fail"));
            assert!(err.to_string().contains(&bad.to_string()), "{err}");
        }
    }

    #[test]
    fn fork_id_is_parsed_and_an_absent_one_keeps_the_default() {
        assert_eq!(build("XYZ", json!({"coin": "XYZ"})).unwrap().fork_id, 0);
        assert_eq!(
            build("XYZ", json!({"coin": "XYZ", "fork_id": null})).unwrap().fork_id,
            0
        );
        assert_eq!(build("BCH", json!({"coin": "BCH"})).unwrap().fork_id, 0x40);
        assert_eq!(
            build("XYZ", json!({"coin": "XYZ", "fork_id": "0x40"})).unwrap().fork_id,
            0x40
        );
        assert_eq!(
            build("XYZ", json!({"coin": "XYZ", "fork_id": "40"})).unwrap().fork_id,
            0x40
        );
        assert_eq!(
            build("XYZ", json!({"coin": "XYZ", "fork_id": "0x0"})).unwrap().fork_id,
            0
        );
    }

    #[test]
    fn unrecognised_signature_version_fails_the_build() {
        let err = build("RXD", unknown_value_conf())
            .err()
            .expect("an unrecognised signature_version must not fall back to a default");
        let msg = err.to_string();
        assert!(msg.contains("fork_id_xyz"), "the offending value must be named: {msg}");
        assert!(msg.contains("witness_v0"), "the accepted set must be listed: {msg}");

        // A present value of the wrong JSON type is equally unrecognised.
        assert!(build("XYZ", json!({"coin": "XYZ", "signature_version": 1})).is_err());
        assert!(build("XYZ", json!({"coin": "XYZ", "signature_version": ""})).is_err());
    }

    #[test]
    fn recognised_signature_version_is_honoured() {
        for (name, expected) in [
            ("base", SignatureVersion::Base),
            ("witness_v0", SignatureVersion::WitnessV0),
            ("fork_id", SignatureVersion::ForkId),
            ("fork_id_rxd", SignatureVersion::ForkIdRxd),
        ] {
            let conf = build("XYZ", json!({"coin": "XYZ", "signature_version": name})).unwrap();
            assert_eq!(conf.signature_version, expected);
        }
    }

    /// CRD ch.58 T1: the fourth value resolves to the Radiant dialect under every switch setting, with
    /// no warning; the other three strings resolve to their own versions; unknown values follow R58.2.2.
    /// The unknown-value cases use the fall-back setting because the default setting (#54) fails
    /// activation for them instead of resolving.
    #[test]
    fn t1_signature_version_resolution_for_all_four_strings_and_unknown_values() {
        for policy in [
            UnrecognisedEnumPolicy::Fail,
            UnrecognisedEnumPolicy::WarnAndFallBack,
            UnrecognisedEnumPolicy::NotUsed,
        ] {
            let (conf, warnings) = warnings_of("RXD", rxd_conf(), policy);
            assert_eq!(conf.signature_version, SignatureVersion::ForkIdRxd, "{policy:?}");
            assert!(warnings.is_empty(), "{policy:?}: {warnings:?}");
        }
        for (name, expected) in [
            ("base", SignatureVersion::Base),
            ("witness_v0", SignatureVersion::WitnessV0),
            ("fork_id", SignatureVersion::ForkId),
            ("fork_id_rxd", SignatureVersion::ForkIdRxd),
        ] {
            let conf = build_with(
                "XYZ",
                json!({"coin": "XYZ", "signature_version": name}),
                UnrecognisedEnumPolicy::WarnAndFallBack,
            )
            .unwrap();
            assert_eq!(conf.signature_version, expected, "{name}");
        }
        let fb = UnrecognisedEnumPolicy::WarnAndFallBack;
        let conf = build_with(
            "XYZ",
            json!({"coin": "XYZ", "fork_id": "0x40", "signature_version": "nope"}),
            fb,
        )
        .unwrap();
        assert_eq!(conf.signature_version, SignatureVersion::ForkId);
        let conf = build_with("XYZ", json!({"coin": "XYZ", "signature_version": "nope"}), fb).unwrap();
        assert_eq!(conf.signature_version, SignatureVersion::Base);
        let conf = build_with(
            "XYZ",
            json!({"coin": "XYZ", "fork_id": "0x0", "signature_version": "nope"}),
            fb,
        )
        .unwrap();
        assert_eq!(conf.signature_version, SignatureVersion::Base);
        let conf = build_with("BCH", json!({"coin": "BCH", "signature_version": "nope"}), fb).unwrap();
        assert_eq!(conf.signature_version, SignatureVersion::ForkId);
    }

    #[test]
    fn absent_signature_version_keeps_the_default() {
        // No `fork_id` (or a zero one) and not BCH: `Base`.
        let conf = build("XYZ", json!({"coin": "XYZ"})).unwrap();
        assert_eq!(conf.signature_version, SignatureVersion::Base);
        let conf = build("XYZ", json!({"coin": "XYZ", "fork_id": "0x00"})).unwrap();
        assert_eq!(conf.signature_version, SignatureVersion::Base);

        // Non-zero `fork_id`: `ForkId`.
        let conf = build("XYZ", json!({"coin": "XYZ", "fork_id": "0x40"})).unwrap();
        assert_eq!(conf.signature_version, SignatureVersion::ForkId);

        // BCH has both defaults built in.
        let conf = build("BCH", json!({"coin": "BCH"})).unwrap();
        assert_eq!(conf.signature_version, SignatureVersion::ForkId);

        // An explicit JSON `null` is treated as absent.
        let conf = build("XYZ", json!({"coin": "XYZ", "signature_version": null})).unwrap();
        assert_eq!(conf.signature_version, SignatureVersion::Base);
        let conf = build(
            "XYZ",
            json!({"coin": "XYZ", "fork_id": "0x40", "signature_version": null}),
        )
        .unwrap();
        assert_eq!(conf.signature_version, SignatureVersion::ForkId);
    }

    const BC2_SUFFIX_ERROR_TAIL: &str =
        "expected a hexadecimal string with a 0x prefix such as \"0x01324342\" that fits 32 bits, or omit the key for no suffix";

    /// CRD ch.61 T5: the suffix resolves to the exact value, an absent or `null` key to zero, and the height key
    /// is carried unchanged.
    #[test]
    fn t5_sighash_suffix_resolves_to_the_exact_value() {
        let conf = build("XYZ", json!({"coin": "XYZ"})).unwrap();
        assert_eq!(conf.sighash_suffix, 0);
        assert_eq!(conf.sighash_suffix_height, None);
        let conf = build(
            "XYZ",
            json!({"coin": "XYZ", "sighash_suffix": null, "sighash_suffix_height": null}),
        )
        .unwrap();
        assert_eq!(conf.sighash_suffix, 0);
        assert_eq!(conf.sighash_suffix_height, None);

        for (text, want) in [
            ("0x01324342", 0x0132_4342u32),
            ("0x1324342", 0x0132_4342),
            ("0x0", 0),
            ("0x00000000", 0),
            ("0x1", 1),
            ("0xffffffff", u32::MAX),
            ("0xFFFFFFFF", u32::MAX),
        ] {
            let conf = build("XYZ", json!({"coin": "XYZ", "sighash_suffix": text})).unwrap();
            assert_eq!(conf.sighash_suffix, want, "{text}");
            // The suffix key does not move the other signing keys.
            assert_eq!(conf.fork_id, 0, "{text}");
            assert_eq!(conf.signature_version, SignatureVersion::Base, "{text}");
        }

        for (height, want) in [(json!(57750), 57750u64), (json!(0), 0)] {
            let conf = build(
                "XYZ",
                json!({"coin": "XYZ", "sighash_suffix": "0x01324342", "sighash_suffix_height": height}),
            )
            .unwrap();
            assert_eq!(conf.sighash_suffix, 0x0132_4342);
            assert_eq!(conf.sighash_suffix_height, Some(want));
        }
    }

    /// CRD ch.61 T5: a malformed value, a value above 32 bits and a non-string fail with the exact error naming
    /// the key and the value, under every policy.
    #[test]
    fn t5_a_malformed_sighash_suffix_fails_naming_the_key_under_every_policy() {
        let bad_values = [
            json!("0xZZ"),
            json!(""),
            json!("0x"),
            json!("01324342"),
            json!("0X01324342"),
            json!("0x1ffffffff"),
            json!("0x+1"),
            json!("0x-1"),
            json!(" 0x1"),
            json!(19088194),
            json!(true),
            json!(["0x01324342"]),
            json!({"a": 1}),
        ];
        for policy in [
            UnrecognisedEnumPolicy::Fail,
            UnrecognisedEnumPolicy::WarnAndFallBack,
            UnrecognisedEnumPolicy::NotUsed,
        ] {
            for bad in &bad_values {
                let err = build_with("XYZ", json!({"coin": "XYZ", "sighash_suffix": bad}), policy)
                    .err()
                    .unwrap_or_else(|| panic!("sighash_suffix {bad} must fail under {policy:?}"))
                    .into_inner();
                assert!(
                    matches!(&err, UtxoConfError::InvalidSighashSuffix { found } if *found == bad.to_string()),
                    "{bad}: {err:?}"
                );
                assert_eq!(
                    err.to_string(),
                    format!("Invalid 'sighash_suffix' {bad}: {BC2_SUFFIX_ERROR_TAIL}")
                );
            }
        }
    }

    /// CRD ch.61 T5: a height that is not a non-negative integer fails the activation, naming the key.
    #[test]
    fn t5_a_malformed_sighash_suffix_height_fails_naming_the_key() {
        for bad in [json!(-1), json!(1.5), json!("57750"), json!(true), json!([57750])] {
            let err = build(
                "XYZ",
                json!({"coin": "XYZ", "sighash_suffix": "0x01324342", "sighash_suffix_height": bad}),
            )
            .err()
            .unwrap_or_else(|| panic!("sighash_suffix_height {bad} must fail"))
            .into_inner();
            assert!(
                matches!(&err, UtxoConfError::InvalidSighashSuffixHeight { found } if *found == bad.to_string()),
                "{bad}: {err:?}"
            );
            assert_eq!(
                err.to_string(),
                format!("Invalid 'sighash_suffix_height' {bad}: expected a non-negative integer, or omit the key")
            );
        }
    }

    /// CRD ch.61 R61.3.3 / T5: a non-zero suffix with the Radiant dialect fails naming both keys; a zero suffix
    /// does not, and a non-zero one with another version resolves.
    #[test]
    fn t5_a_suffix_with_the_radiant_dialect_fails_naming_both_keys() {
        for policy in [
            UnrecognisedEnumPolicy::Fail,
            UnrecognisedEnumPolicy::WarnAndFallBack,
            UnrecognisedEnumPolicy::NotUsed,
        ] {
            let conf = json!({"coin": "RXD", "fork_id": "0x40", "signature_version": "fork_id_rxd",
                              "sighash_suffix": "0x01324342"});
            let err = build_with("RXD", conf, policy)
                .err()
                .unwrap_or_else(|| panic!("the combination must fail under {policy:?}"))
                .into_inner();
            assert!(
                matches!(&err, UtxoConfError::SighashSuffixWithRadiantDialect { suffix } if suffix == "\"0x01324342\""),
                "{err:?}"
            );
            assert_eq!(
                err.to_string(),
                "'sighash_suffix' \"0x01324342\" cannot be combined with 'signature_version' \"fork_id_rxd\": the \
                 Radiant signature dialect takes no sighash suffix"
            );
        }

        let conf = build(
            "RXD",
            json!({"coin": "RXD", "fork_id": "0x40", "signature_version": "fork_id_rxd", "sighash_suffix": "0x0"}),
        )
        .unwrap();
        assert_eq!(conf.sighash_suffix, 0);
        assert_eq!(conf.signature_version, SignatureVersion::ForkIdRxd);

        for name in ["base", "witness_v0", "fork_id"] {
            let conf = build(
                "XYZ",
                json!({"coin": "XYZ", "signature_version": name, "sighash_suffix": "0x01324342"}),
            )
            .unwrap();
            assert_eq!(conf.sighash_suffix, 0x0132_4342, "{name}");
        }
    }

    /// CRD ch.61 R61.3.3 / T5: a non-zero suffix on a coin that selects the overwintered (Zcash-family) digest
    /// fails naming the key, under every policy; a zero suffix, or no suffix, does not.
    #[test]
    fn t5_a_suffix_on_an_overwintered_coin_fails_naming_the_key() {
        for policy in [
            UnrecognisedEnumPolicy::Fail,
            UnrecognisedEnumPolicy::WarnAndFallBack,
            UnrecognisedEnumPolicy::NotUsed,
        ] {
            let conf = json!({"coin": "ZXY", "overwintered": 1, "txversion": 4, "sighash_suffix": "0x01324342"});
            let err = build_with("ZXY", conf, policy)
                .err()
                .unwrap_or_else(|| panic!("the combination must fail under {policy:?}"))
                .into_inner();
            assert!(
                matches!(&err, UtxoConfError::SighashSuffixWithOverwinteredDigest { suffix } if suffix == "\"0x01324342\""),
                "{err:?}"
            );
            assert_eq!(
                err.to_string(),
                "'sighash_suffix' \"0x01324342\" cannot be set on a coin whose configuration selects the overwintered \
                 (Zcash-family) signature hash: that digest takes no sighash suffix"
            );
        }

        for conf in [
            json!({"coin": "ZXY", "overwintered": 1, "txversion": 4}),
            json!({"coin": "ZXY", "overwintered": 1, "txversion": 4, "sighash_suffix": "0x0"}),
            json!({"coin": "ZXY", "overwintered": 1, "txversion": 4, "sighash_suffix": null}),
        ] {
            let conf = build("ZXY", conf).unwrap();
            assert_eq!(conf.sighash_suffix, 0);
        }
    }

    /// CRD ch.61 R61.4.5: a Bitcoin II coin without the suffix warns once; with the suffix, or for any other
    /// coin, there is no warning.
    #[test]
    fn a_bc2_coin_without_the_suffix_warns_once() {
        for policy in [UnrecognisedEnumPolicy::Fail, UnrecognisedEnumPolicy::WarnAndFallBack] {
            for ticker in ["BC2", "BC2-segwit"] {
                let (conf, warnings) = warnings_of(ticker, json!({"coin": ticker}), policy);
                assert_eq!(conf.sighash_suffix, 0);
                assert_eq!(warnings.len(), 1, "{ticker}: {warnings:?}");
                assert!(warnings[0].contains(ticker), "{}", warnings[0]);
                assert!(warnings[0].contains("sighash_suffix"), "{}", warnings[0]);
                assert!(warnings[0].contains("57,750"), "{}", warnings[0]);

                let (conf, warnings) = warnings_of(ticker, json!({"coin": ticker, "sighash_suffix": "0x0"}), policy);
                assert_eq!(conf.sighash_suffix, 0);
                assert_eq!(warnings.len(), 1, "an explicit zero is still no suffix: {warnings:?}");

                let (conf, warnings) =
                    warnings_of(ticker, json!({"coin": ticker, "sighash_suffix": "0x01324342"}), policy);
                assert_eq!(conf.sighash_suffix, 0x0132_4342);
                assert!(warnings.is_empty(), "{ticker}: {warnings:?}");
            }
            let (_, warnings) = warnings_of("XYZ", json!({"coin": "XYZ"}), policy);
            assert!(warnings.is_empty(), "{warnings:?}");
        }
        // A reader of the address fields only never signs and is not warned.
        let (_, warnings) = warnings_of("BC2", json!({"coin": "BC2"}), UnrecognisedEnumPolicy::NotUsed);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    // --- CRD ch.39 §39.11.4V: the transaction version fields of an overwintered coin ---

    fn overwintered_conf(txversion: i64, extra: Json) -> Json {
        let mut conf = json!({"coin": "ZXY", "overwintered": 1, "txversion": txversion});
        for (key, value) in extra.as_object().expect("an object").iter() {
            conf[key] = value.clone();
        }
        conf
    }

    /// T39.11.4V.1: entries that differ only in how the two hexadecimal fields are written (with and without
    /// `0x`, lower and upper case) activate with the same values.
    #[test]
    fn t39_11_4v_1_hexadecimal_forms_activate_with_the_same_values() {
        for (group, branch) in [
            ("0x26a7270a", "0x77190ad9"),
            ("26a7270a", "77190ad9"),
            ("0x26A7270A", "0x77190AD9"),
            ("26A7270A", "77190AD9"),
            ("0x26a7270A", "77190aD9"),
        ] {
            let conf = build(
                "ZXY",
                overwintered_conf(5, json!({"version_group_id": group, "consensus_branch_id": branch})),
            )
            .unwrap();
            assert_eq!(conf.version_group_id, 0x26a7_270a, "{group}");
            assert_eq!(conf.consensus_branch_id, 0x77190ad9, "{branch}");
        }
    }

    /// T39.11.4V.1: seven or nine hexadecimal digits (and other malformed strings) in either field fail the
    /// activation, each under its own error.
    #[test]
    fn t39_11_4v_1_a_field_that_is_not_eight_hexadecimal_digits_fails() {
        for bad in [
            "0x26a7270",
            "26a7270",
            "0x26a7270a0",
            "26a7270a0",
            "",
            "0x",
            "zzzzzzzz",
            "0x26a7270g",
        ] {
            let err = build(
                "ZXY",
                overwintered_conf(5, json!({"version_group_id": bad, "consensus_branch_id": "0x77190ad9"})),
            )
            .err()
            .unwrap_or_else(|| panic!("version_group_id {bad:?} must fail"))
            .into_inner();
            assert!(
                matches!(err, UtxoConfError::InvalidVersionGroupId(_)),
                "{bad:?}: {err:?}"
            );

            let err = build(
                "ZXY",
                overwintered_conf(5, json!({"version_group_id": "0x26a7270a", "consensus_branch_id": bad})),
            )
            .err()
            .unwrap_or_else(|| panic!("consensus_branch_id {bad:?} must fail"))
            .into_inner();
            assert!(
                matches!(err, UtxoConfError::InvalidConsensusBranchId(_)),
                "{bad:?}: {err:?}"
            );
        }
    }

    /// T39.11.4V.1: a JSON number for either field is not refused for its form: it is read as absent. For the
    /// version group id the default of the version applies; for the branch id of version 4 too, and for version 5,
    /// which has no default, the entry is refused as one that names none.
    #[test]
    fn t39_11_4v_1_a_json_number_is_read_as_absent() {
        let conf = build(
            "ZXY",
            overwintered_conf(
                4,
                json!({"version_group_id": 2301567109u64, "consensus_branch_id": 1992820155u64}),
            ),
        )
        .unwrap();
        assert_eq!(conf.version_group_id, 0x892f_2085);
        assert_eq!(conf.consensus_branch_id, 0x76b8_09bb);

        let conf = build(
            "ZXY",
            overwintered_conf(5, json!({"version_group_id": 7, "consensus_branch_id": "0x77190ad9"})),
        )
        .unwrap();
        assert_eq!(conf.version_group_id, 0x26a7_270a);

        let err = build(
            "ZXY",
            overwintered_conf(
                5,
                json!({"version_group_id": "0x26a7270a", "consensus_branch_id": 1999999961u64}),
            ),
        )
        .err()
        .expect("a number names no branch id")
        .into_inner();
        assert!(
            matches!(err, UtxoConfError::MissingConsensusBranchId { txversion: 5 }),
            "{err:?}"
        );
    }

    /// T39.11.4V.2: the defaults of versions 4 and 5. Version 4 takes both ids as before; version 5 takes the
    /// version group id `0x26A7270A` and has no branch id default, so an entry without one is refused with an
    /// error that names the field, with or without a given version group id.
    #[test]
    fn t39_11_4v_2_defaults_of_versions_4_and_5() {
        let conf = build("ZXY", overwintered_conf(4, json!({}))).unwrap();
        assert_eq!(conf.tx_version, 4);
        assert_eq!(conf.version_group_id, 0x892f_2085);
        assert_eq!(conf.consensus_branch_id, 0x76b8_09bb);

        let conf = build(
            "ZXY",
            overwintered_conf(5, json!({"consensus_branch_id": "0x77190ad9"})),
        )
        .unwrap();
        assert_eq!(conf.tx_version, 5);
        assert!(conf.overwintered);
        assert_eq!(conf.version_group_id, 0x26a7_270a);
        assert_eq!(conf.consensus_branch_id, 0x7719_0ad9);

        // The expected shared entry of the coins file: both ids given.
        let conf = build(
            "ZXY",
            overwintered_conf(
                5,
                json!({"version_group_id": "0x26a7270a", "consensus_branch_id": "0x77190ad9"}),
            ),
        )
        .unwrap();
        assert_eq!(
            (conf.version_group_id, conf.consensus_branch_id),
            (0x26a7_270a, 0x7719_0ad9)
        );

        for conf in [
            overwintered_conf(5, json!({})),
            overwintered_conf(5, json!({"version_group_id": "0x26a7270a"})),
            overwintered_conf(5, json!({"consensus_branch_id": null})),
        ] {
            let err = build("ZXY", conf)
                .err()
                .expect("version 5 needs a branch id")
                .into_inner();
            assert!(
                matches!(err, UtxoConfError::MissingConsensusBranchId { txversion: 5 }),
                "{err:?}"
            );
            let message = err.to_string();
            assert!(
                message.contains("'consensus_branch_id'") && message.contains("'txversion' 5"),
                "{message}"
            );
        }
    }

    /// T39.11.4V.2 (decision): an overwintered entry whose `txversion` has no layout in this software is refused
    /// at activation, under every policy, with an error that names the field and the value. 3 is refused too.
    #[test]
    fn t39_11_4v_2_an_overwintered_version_without_a_layout_is_refused() {
        for policy in [
            UnrecognisedEnumPolicy::Fail,
            UnrecognisedEnumPolicy::WarnAndFallBack,
            UnrecognisedEnumPolicy::NotUsed,
        ] {
            for version in [3i64, 6, 7, 2, 0, -1, 2147483647] {
                let err = build_with("ZXY", overwintered_conf(version, json!({})), policy)
                    .err()
                    .unwrap_or_else(|| panic!("overwintered txversion {version} must fail under {policy:?}"))
                    .into_inner();
                assert!(
                    matches!(err, UtxoConfError::UnsupportedOverwinteredTxVersion { found } if i64::from(found) == version),
                    "{version}: {err:?}"
                );
                let message = err.to_string();
                assert!(message.contains("'txversion'"), "{message}");
                assert!(message.contains(&version.to_string()), "{message}");
            }
        }

        // An overwintered entry without `txversion` takes the default 1, which has no layout either.
        let err = build("ZXY", json!({"coin": "ZXY", "overwintered": 1}))
            .err()
            .expect("an overwintered entry without 'txversion' must fail")
            .into_inner();
        assert!(
            matches!(err, UtxoConfError::UnsupportedOverwinteredTxVersion { found: 1 }),
            "{err:?}"
        );
    }

    /// T39.11.4V.2: a coin that is not overwintered is untouched: any `txversion` activates, the Bitcoin layout is
    /// used, and the ids keep their defaults (no refusal for a missing branch id of version 5).
    #[test]
    fn t39_11_4v_2_a_coin_that_is_not_overwintered_is_untouched() {
        for conf in [
            json!({"coin": "XYZ", "txversion": 5}),
            json!({"coin": "XYZ", "txversion": 5, "overwintered": 0}),
            json!({"coin": "XYZ", "txversion": 6}),
            json!({"coin": "XYZ", "txversion": 3}),
            json!({"coin": "XYZ", "txversion": 2}),
            json!({"coin": "XYZ"}),
        ] {
            let built = build("XYZ", conf.clone()).unwrap_or_else(|e| panic!("{conf} must activate: {e}"));
            assert!(!built.overwintered, "{conf}");
            assert_eq!(built.version_group_id, 0, "{conf}");
        }
        let conf = build("XYZ", json!({"coin": "XYZ", "txversion": 5})).unwrap();
        assert_eq!((conf.tx_version, conf.consensus_branch_id), (5, 0));
        let conf = build("XYZ", json!({"coin": "XYZ", "txversion": 4})).unwrap();
        assert_eq!(conf.consensus_branch_id, 0x76b8_09bb);
        let conf = build("XYZ", json!({"coin": "XYZ", "txversion": 3})).unwrap();
        assert_eq!(conf.consensus_branch_id, 0x5ba8_1b19);
    }

    /// T39.11.4V.3: the `overwintered` selector is unchanged: only the JSON integer 1 selects the Zcash-family
    /// format, so the boolean `true` is not overwintered and is not refused.
    #[test]
    fn t39_11_4v_3_the_overwintered_selector_is_unchanged() {
        for flag in [json!(true), json!("1"), json!(0), json!(2)] {
            let conf = build("XYZ", json!({"coin": "XYZ", "txversion": 5, "overwintered": flag})).unwrap();
            assert!(!conf.overwintered, "{flag}");
        }
    }
}
