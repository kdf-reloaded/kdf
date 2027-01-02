//! Typed EVM coin activation parameters and the shared EVM coin builder
//! (CRD ch. 35 §35.1 / §35.2).
//!
//! The builder is identical for every signing policy except how the
//! [`EthSigner`] and the coin's [`DerivationMethod`] are constructed. The
//! failure classes of the builder are typed ([`EthCoinBuildError`]) so the
//! activation layer can map them to the wire discriminants of R35.1.5 /
//! R35.1.6 without parsing error text.

use super::alloy_compat::node_set::{CheckFailure, NodeSet};
use super::alloy_compat::provider::{build_provider_over_set, provider_from_transport};
use super::alloy_compat::AlloyTransport;
use super::eth_nodes::first_usable_node;
use super::*;
use crate::eth::eth_hd_wallet::{EthHDAccount, EthHDWallet};
use crate::hd_wallet::{HDAccountsMap, HDAccountsMutex};
use crate::hd_wallet_storage::{HDWalletCoinStorage, HDWalletStorageKeyPolicy};
use crate::is_wallet_only_conf;
use crate::node_headers::{node_request_headers, HostHeaders, RequestHeaders};
use crate::node_health::NodeHoldSettings;
use crate::node_url::{host_only, listed_nodes_with_headers, scrub_node_url, ListedNode};
use crate::rpc_command::get_my_address::PathToAddress;
use crate::swap_evidence::{swap_evidence_policy_from, SwapEvidenceNodeNotInList};
use alloy::providers::Provider as _;
use common::log::{info, warn};
use crypto::{Bip44PathToCoin, ChildNumber, DerivationPath, GlobalHDAccountArc};

/// The failure classes of the EVM coin builder.
#[derive(Debug, Display)]
pub enum EthCoinBuildError {
    /// The request names no node at all.
    #[display(fmt = "{}", _0)]
    AtLeastOneNodeRequired(String),
    /// The caller-supplied payload cannot be used: a node URL, a swap contract, the coin's derivation path.
    #[display(fmt = "{}", _0)]
    InvalidPayload(String),
    /// The coin's configuration entry holds a value the builder cannot use: a `gas_limit` /
    /// `gas_limit_v2` member that is not a non-negative integer (CRD R57.5.1, R57.6.1), or an
    /// `estimate_gas_mult` member that is not a number (R57.5.3b). Names the key.
    #[display(fmt = "{}", _0)]
    InvalidConfig(String),
    /// No supplied node passed its check while the coin was being enabled (R35.1.6).
    #[display(fmt = "{}", _0)]
    Transport(String),
    /// A `swap_evidence_node` that matches none of the configured nodes (CRD ch.51 R100 item 2).
    #[display(fmt = "{}", _0)]
    SwapEvidenceNodeNotInList(SwapEvidenceNodeNotInList),
    /// Any other failure, including HD wallet storage failures.
    #[display(fmt = "{}", _0)]
    Internal(String),
}

impl From<SwapEvidenceNodeNotInList> for EthCoinBuildError {
    fn from(error: SwapEvidenceNodeNotInList) -> Self { EthCoinBuildError::SwapEvidenceNodeNotInList(error) }
}

/// The failure classes of building an ERC-20 token coin on top of an activated platform.
#[derive(Debug, Display)]
pub enum Erc20BuildError {
    /// The token's decimals could not be read from the contract: the nodes gave no usable answer (R35.1.6).
    #[display(fmt = "{}", _0)]
    Transport(String),
    /// The token configuration declares decimals the framework cannot represent.
    #[display(fmt = "{}", _0)]
    UnsupportedDecimals(String),
    /// The token's configuration entry holds a `gas_limit` / `gas_limit_v2` member that is not a
    /// non-negative integer (CRD R57.5.1, R57.6.1). Names the key.
    #[display(fmt = "{}", _0)]
    InvalidConfig(String),
    /// The token's activation request holds a member the platform cannot serve: the `gasless` block of a TRC20
    /// token (CRD ch.63 §63.3.2).
    #[display(fmt = "{}", _0)]
    InvalidPayload(String),
    /// The platform coin's context is gone.
    #[display(fmt = "{}", _0)]
    Internal(String),
}

/// Typed activation parameters of an EVM platform coin (the request fields of CRD R35.1.1 that reach
/// the coin builder).
#[derive(Clone, Default)]
pub struct EthCoinActivationParams {
    /// The EVM JSON-RPC endpoints (HTTP or HTTPS).
    pub urls: Vec<String>,
    /// The headers of each node's own entry (CRD R35.1.18 item 1), validated, at the position of its URL in
    /// [`Self::urls`]; a URL without an entry here has none. Empty on the legacy `enable` route, whose `urls` are plain
    /// strings. Secrets: the debug form says only whether there are any.
    pub own_headers: Vec<http::HeaderMap>,
    /// The v1 swap contract. `None` is accepted only for a wallet-only coin.
    pub swap_contract_address: Option<Address>,
    /// The fallback v1 swap contract.
    pub fallback_swap_contract: Option<Address>,
    /// The v2 maker/taker swap contracts.
    pub swap_v2_contracts: Option<SwapV2Contracts>,
    /// The NFT maker v2 swap contract.
    pub nft_swap_v2_contract: Option<Address>,
    /// Swap confirmations of the platform coin; the coin configuration, then
    /// [`Self::default_required_confirmations`], when absent.
    pub required_confirmations: Option<u64>,
    /// The confirmations used when neither the request nor the coin configuration gives a value: `1` for the
    /// legacy `enable`/`electrum` methods ([`LEGACY_EVM_REQUIRED_CONFIRMATIONS`]), `3` for the mmrpc 2.0 EVM
    /// methods ([`V2_EVM_REQUIRED_CONFIRMATIONS`]).
    pub default_required_confirmations: u64,
    /// Whether the transaction history is preloaded in the background.
    pub tx_history: bool,
    /// The gas-station endpoint used for legacy gas-price estimation.
    pub gas_station_url: Option<String>,
    /// Decimals that denominate the gas-station response in gwei.
    pub gas_station_decimals: Option<u8>,
    /// How the gas price is derived from the gas-station response.
    pub gas_station_policy: GasStationPricePolicy,
    /// The initial swap gas-fee policy; the legacy policy when absent.
    pub swap_gas_fee_policy: Option<SwapGasFeePolicy>,
    /// Which route set [`Self::swap_gas_fee_policy`]; only used to log it at activation.
    pub swap_gas_fee_policy_source: SwapGasFeePolicySource,
    /// The node whose answer a swap-evidence read takes alone (CRD ch.51 R100 item 2). It must match one of
    /// [`Self::urls`].
    pub swap_evidence_node: Option<String>,
    /// The bounds of the wait for the first usable node. No request sets them; a test makes them shorter.
    pub enable_wait: EnableWait,
}

/// The debug form names each node and the gas-station endpoint by its host-only form (CRD ch.35 R35.1.17).
impl fmt::Debug for EthCoinActivationParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let nodes: Vec<String> = self.urls.iter().map(|url| host_only(url)).collect();
        let headers = if self.own_headers.iter().all(http::HeaderMap::is_empty) {
            "<none>"
        } else {
            crate::node_url::SECRET_SET
        };
        f.debug_struct("EthCoinActivationParams")
            .field("urls", &nodes)
            .field("headers", &format_args!("{headers}"))
            .field("swap_contract_address", &self.swap_contract_address)
            .field("fallback_swap_contract", &self.fallback_swap_contract)
            .field("swap_v2_contracts", &self.swap_v2_contracts)
            .field("nft_swap_v2_contract", &self.nft_swap_v2_contract)
            .field("required_confirmations", &self.required_confirmations)
            .field("default_required_confirmations", &self.default_required_confirmations)
            .field("tx_history", &self.tx_history)
            .field("gas_station_url", &self.gas_station_url.as_deref().map(host_only))
            .field("gas_station_decimals", &self.gas_station_decimals)
            .field("gas_station_policy", &self.gas_station_policy)
            .field("swap_gas_fee_policy", &self.swap_gas_fee_policy)
            .field("swap_gas_fee_policy_source", &self.swap_gas_fee_policy_source)
            .finish()
    }
}

/// Which route set the initial swap gas-fee policy of a platform coin (CRD R35.1.1: request
/// parameter, else coin configuration, else the built-in `Legacy` default).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SwapGasFeePolicySource {
    /// Neither the request nor the coin configuration named a policy.
    #[default]
    BuiltInDefault,
    /// The `swap_gas_fee_policy` activation parameter.
    RequestParameter,
    /// The `swap_gas_fee_policy` key of the platform coin's configuration entry.
    CoinConfig,
}

impl SwapGasFeePolicySource {
    fn describe(self) -> &'static str {
        match self {
            SwapGasFeePolicySource::BuiltInDefault => "built-in default",
            SwapGasFeePolicySource::RequestParameter => "request parameter",
            SwapGasFeePolicySource::CoinConfig => "coin config",
        }
    }
}

/// The initial swap gas-fee policy of a platform coin and the route that set it: the request parameter, else
/// the `swap_gas_fee_policy` key of the coin configuration, else none (the coin then starts as `Legacy`).
pub fn resolve_swap_gas_fee_policy(
    requested: Option<SwapGasFeePolicy>,
    platform_conf: &Json,
) -> (Option<SwapGasFeePolicy>, SwapGasFeePolicySource) {
    if let Some(policy) = requested {
        return (Some(policy), SwapGasFeePolicySource::RequestParameter);
    }
    match json::from_value(platform_conf["swap_gas_fee_policy"].clone()) {
        Ok(policy) => (Some(policy), SwapGasFeePolicySource::CoinConfig),
        Err(_) => (None, SwapGasFeePolicySource::BuiltInDefault),
    }
}

/// The `MM2.json` key of the compatibility switch that lifts the cap for a coin whose configuration has no
/// `max_eth_tx_type`.
pub const MAX_ETH_TX_TYPE_ABSENT_UNRESTRICTED_KEY: &str = "max_eth_tx_type_absent_unrestricted";

/// Whether an absent `max_eth_tx_type` coin-configuration key means *unrestricted*, CRD D35.7.
///
/// The default matches the reference lineage: an absent key reads as `0` (untyped transactions only). Setting
/// this switch to the boolean `true` opts into Reloaded's divergence, under which a coin whose configuration is
/// silent about the cap can still send an EIP-1559 swap transaction. Any other value, including the string
/// `"true"`, leaves the default.
pub fn max_eth_tx_type_absent_unrestricted(ctx: &MmArc) -> bool {
    ctx.conf[MAX_ETH_TX_TYPE_ABSENT_UNRESTRICTED_KEY].as_bool() == Some(true)
}

/// The `MM2.json` key of the switch that makes the fee to send an EVM taker fee quote the gas estimate instead
/// of the gas limit the transfer is sent with, CRD ch.57 R57.4.2.
pub const EVM_TAKER_FEE_QUOTE_AT_LIMIT_KEY: &str = "evm_taker_fee_quote_at_limit";

/// The value of the [`EVM_TAKER_FEE_QUOTE_AT_LIMIT_KEY`] switch in the node configuration `conf`, and the warning to
/// log when the value is unusable (CRD ch.57 R57.4.2 item 3).
///
/// An absent key is `true` and silent. A JSON boolean is its own value. Any other value, a JSON `null` included,
/// is `true` with a warning naming the key and the value.
pub fn evm_taker_fee_quote_at_limit_from_conf(conf: &Json) -> (bool, Option<String>) {
    match conf.get(EVM_TAKER_FEE_QUOTE_AT_LIMIT_KEY) {
        None => (true, None),
        Some(Json::Bool(value)) => (*value, None),
        Some(other) => (
            true,
            Some(format!(
                "MM2.json key {EVM_TAKER_FEE_QUOTE_AT_LIMIT_KEY} is {other}, which is not a boolean: using the default true"
            )),
        ),
    }
}

/// Where the effective cap on the emitted transaction type of a coin came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxTypeCapSource {
    /// The `max_eth_tx_type` key of the coin's own configuration entry, or of its platform coin's entry.
    CoinConfig,
    /// No key anywhere, and the compatibility switch makes the absent key mean no cap.
    Unrestricted,
    /// No key anywhere: the default reading, as in the reference, is `0`.
    AbsentKeyIsZero,
}

impl TxTypeCapSource {
    fn describe(self) -> &'static str {
        match self {
            TxTypeCapSource::CoinConfig => "coin config",
            TxTypeCapSource::Unrestricted => {
                "no max_eth_tx_type key, unrestricted by max_eth_tx_type_absent_unrestricted"
            },
            TxTypeCapSource::AbsentKeyIsZero => "no max_eth_tx_type key, treated as 0",
        }
    }
}

/// The highest EIP-2718 transaction type `confs` allow a coin to send (CRD D35.7), and where that came from.
///
/// `confs` lists the coin's own configuration entry first and, for a token, its platform coin's entry second;
/// the first entry holding a non-negative integer `max_eth_tx_type` decides. A value that is not a
/// non-negative integer counts as absent; an absent key is `0` unless `absent_unrestricted`. `None` means
/// unrestricted.
pub fn resolve_max_eth_tx_type(confs: &[&Json], absent_unrestricted: bool) -> (Option<u64>, TxTypeCapSource) {
    if let Some(max) = confs.iter().find_map(|conf| conf["max_eth_tx_type"].as_u64()) {
        return (Some(max), TxTypeCapSource::CoinConfig);
    }
    if absent_unrestricted {
        (None, TxTypeCapSource::Unrestricted)
    } else {
        (Some(0), TxTypeCapSource::AbsentKeyIsZero)
    }
}

impl EthCoinImpl {
    /// The effective cap on the transaction type this coin may send, and its source. A token falls back to
    /// its platform coin's configuration entry.
    pub(crate) fn max_eth_tx_type(&self, ctx: &MmArc) -> (Option<u64>, TxTypeCapSource) {
        let own = crate::coin_conf(ctx, &self.ticker);
        let platform = match &self.coin_type {
            EthCoinType::Erc20 { platform, .. } | EthCoinType::Trc20 { platform, .. } => {
                crate::coin_conf(ctx, platform)
            },
            _ => Json::Null,
        };
        resolve_max_eth_tx_type(&[&own, &platform], max_eth_tx_type_absent_unrestricted(ctx))
    }
}

/// The one-line INFO message logged when an EVM platform coin is built.
fn swap_gas_fee_policy_log_line(
    ticker: &str,
    policy: SwapGasFeePolicy,
    source: SwapGasFeePolicySource,
    max_tx_type: (Option<u64>, TxTypeCapSource),
) -> String {
    let cap = match max_tx_type.0 {
        Some(max) => max.to_string(),
        None => "none".to_owned(),
    };
    format!(
        "{}: swap gas-fee policy {:?} (source: {}); max tx type {} (source: {})",
        ticker,
        policy,
        source.describe(),
        cap,
        max_tx_type.1.describe()
    )
}

impl EthCoinActivationParams {
    /// Parses the stringly typed request of the legacy `enable` method.
    ///
    /// `conf` is the coin's own configuration entry. The initial swap gas-fee policy is resolved exactly as on
    /// the v2 and task routes (CRD R35.6.7, D35.6): the `swap_gas_fee_policy` request field, else the
    /// coin-configuration key, else the built-in `Legacy`. Unlike those routes, an unrecognised value in the
    /// request field is **ignored** in favour of the configured or default policy rather than rejected
    /// (CRD R55.4.4); the two parses are deliberately not shared.
    pub fn from_legacy_request(req: &Json, conf: &Json) -> Result<Self, String> {
        let urls: Vec<String> = try_s!(json::from_value(req["urls"].clone()));
        let swap_contract_address: Option<Address> = try_s!(json::from_value(req["swap_contract_address"].clone()));
        let fallback_swap_contract: Option<Address> = try_s!(json::from_value(req["fallback_swap_contract"].clone()));
        let gas_station_decimals: Option<u8> = try_s!(json::from_value(req["gas_station_decimals"].clone()));
        let gas_station_policy: GasStationPricePolicy =
            json::from_value(req["gas_station_policy"].clone()).unwrap_or_default();
        let gas_station_url: Option<String> = try_s!(json::from_value(req["gas_station_url"].clone()));
        if req["requires_notarization"].as_bool().is_some() {
            log!("Warning: requires_notarization doesn't take any effect on ETH/ERC20 coins");
        }
        let requested_policy: Option<SwapGasFeePolicy> = json::from_value(req["swap_gas_fee_policy"].clone()).ok();
        let (swap_gas_fee_policy, swap_gas_fee_policy_source) = resolve_swap_gas_fee_policy(requested_policy, conf);
        Ok(EthCoinActivationParams {
            urls,
            own_headers: Vec::new(),
            swap_contract_address,
            fallback_swap_contract,
            swap_v2_contracts: None,
            nft_swap_v2_contract: None,
            required_confirmations: req["required_confirmations"].as_u64(),
            default_required_confirmations: LEGACY_EVM_REQUIRED_CONFIRMATIONS,
            tx_history: req["tx_history"].as_bool().unwrap_or(false),
            gas_station_url,
            gas_station_decimals,
            gas_station_policy,
            swap_gas_fee_policy,
            swap_gas_fee_policy_source,
            swap_evidence_node: try_s!(json::from_value(req["swap_evidence_node"].clone())),
            enable_wait: EnableWait::default(),
        })
    }

    /// Validates the swap contracts against the coin configuration (CRD R35.1.1): a trading-capable coin
    /// needs a non-zero v1 swap contract; a zero fallback or v2 contract is rejected.
    ///
    /// A wallet-only coin needs no swap contract at all.
    ///
    /// The reference `v2.6.0-beta` requires `swap_contract_address` for every coin at request-parse level;
    /// `v3.0.0-beta` accepts its absence for a wallet-only coin and answers `InvalidPayload` for a trading-capable
    /// one. Reloaded binds `v3.0.0-beta` (CRD ch.35 R35.1.1).
    pub fn validate_swap_contracts(&self, conf: &Json) -> Result<(), MmError<EthCoinBuildError>> {
        if is_wallet_only_conf(conf) {
            return Ok(());
        }
        match self.swap_contract_address {
            None => {
                return MmError::err(EthCoinBuildError::InvalidPayload(
                    "swap_contract_address is required for a coin that can trade".to_owned(),
                ))
            },
            Some(addr) if addr == Address::default() => {
                return MmError::err(EthCoinBuildError::InvalidPayload(
                    "swap_contract_address can't be zero address".to_owned(),
                ))
            },
            Some(_) => {},
        }
        if self.fallback_swap_contract == Some(Address::default()) {
            return MmError::err(EthCoinBuildError::InvalidPayload(
                "fallback_swap_contract can't be zero address".to_owned(),
            ));
        }
        if let Some(contracts) = &self.swap_v2_contracts {
            let nft_contract = self.nft_swap_v2_contract;
            if contracts.maker_swap_v2_contract == Address::default()
                || contracts.taker_swap_v2_contract == Address::default()
                || nft_contract == Some(Address::default())
            {
                return MmError::err(EthCoinBuildError::InvalidPayload(
                    "swap_v2_contracts can't contain the zero address".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

/// The scheme check of a node URL (CRD R35.1.1): `http` and `https` are served by the JSON-RPC transport.
///
/// A WebSocket endpoint (`ws`, `wss`) is accepted by the chapter but the transport of this build speaks HTTP
/// only, so it is reported as an unusable payload rather than failing a later probe.
pub fn validate_eth_node_url(url: &str) -> Result<(), MmError<EthCoinBuildError>> {
    let uri = url
        .parse::<http::Uri>()
        .map_to_mm(|e| EthCoinBuildError::InvalidPayload(format!("Invalid node URL: {}", e)))?;
    match uri.scheme_str() {
        Some("http") | Some("https") if uri.host().is_some() => Ok(()),
        Some(scheme) => MmError::err(EthCoinBuildError::InvalidPayload(format!(
            "Unsupported node URL scheme '{}': only http and https are supported",
            scheme
        ))),
        None => MmError::err(EthCoinBuildError::InvalidPayload(
            "Invalid node URL: the scheme is missing".to_owned(),
        )),
    }
}

/// Derives the key pair of the enabled address of a software HD wallet: the coin's configured
/// `derivation_path` extended by `path_to_address` (CRD R35.1.4 `ContextPrivKey` in HD mode).
pub fn derive_eth_hd_activation_key(
    global_hd: &GlobalHDAccountArc,
    conf: &Json,
    path_to_address: &PathToAddress,
) -> Result<KeyPair, MmError<EthCoinBuildError>> {
    let full_path = eth_full_derivation_path(conf, path_to_address)?;
    let secret = global_hd
        .derive_secp256k1_secret(&full_path)
        .mm_err(|e| EthCoinBuildError::InvalidPayload(format!("Cannot derive the enabled address: {}", e)))?;
    KeyPair::from_secret_slice(secret.as_slice()).map_to_mm(|e| EthCoinBuildError::Internal(e.to_string()))
}

/// The configured `derivation_path` of the coin (down to the coin type level).
pub fn eth_path_to_coin(conf: &Json) -> Result<Bip44PathToCoin, MmError<EthCoinBuildError>> {
    if conf["derivation_path"].is_null() {
        return MmError::err(EthCoinBuildError::InvalidPayload(
            "The coin configuration has no derivation_path".to_owned(),
        ));
    }
    json::from_value(conf["derivation_path"].clone())
        .map_to_mm(|e| EthCoinBuildError::InvalidPayload(format!("Unusable derivation_path: {}", e)))
}

/// The full derivation path of the address selected by `path_to_address`.
pub fn eth_full_derivation_path(
    conf: &Json,
    path_to_address: &PathToAddress,
) -> Result<DerivationPath, MmError<EthCoinBuildError>> {
    use crypto::Bip32DerPathOps;

    let mut path = eth_path_to_coin(conf)?.to_derivation_path();
    let child = |value: u32, hardened: bool| {
        ChildNumber::new(value, hardened).map_to_mm(|e| EthCoinBuildError::InvalidPayload(e.to_string()))
    };
    path.push(child(path_to_address.account_id, true)?);
    path.push(path_to_address.chain.to_child_number());
    path.push(child(path_to_address.address_id, false)?);
    Ok(path)
}

/// Builds the HD wallet of an EVM coin: the stored accounts of the wallet namespace of the coin's key policy
/// (CRD ch.05 R29): the software identity for a software coin, the device identity for a Trezor-policy coin.
pub async fn build_eth_hd_wallet(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    gap_limit: u32,
    key_policy: HDWalletStorageKeyPolicy,
) -> Result<EthHDWallet, MmError<EthCoinBuildError>> {
    let derivation_path = eth_path_to_coin(conf)?;
    let hd_wallet_storage = HDWalletCoinStorage::init(ctx, ticker.to_owned(), key_policy)
        .await
        .mm_err(|e| EthCoinBuildError::Internal(e.to_string()))?;
    load_eth_hd_wallet(ctx, derivation_path, gap_limit, key_policy, hd_wallet_storage).await
}

/// [`build_eth_hd_wallet`] for a Trezor-policy coin, over the storage of the device that `hw_ctx` identifies. The
/// activation took `hw_ctx` once and uses it for the storage, the device read and the coin's record (CRD ch.05
/// R58a).
pub async fn build_eth_hd_wallet_for_device(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    gap_limit: u32,
    hw_ctx: &crypto::HardwareWalletArc,
) -> Result<EthHDWallet, MmError<EthCoinBuildError>> {
    let derivation_path = eth_path_to_coin(conf)?;
    let hd_wallet_storage = HDWalletCoinStorage::init_for_device(ctx, ticker.to_owned(), hw_ctx)
        .await
        .mm_err(|e| EthCoinBuildError::Internal(e.to_string()))?;
    load_eth_hd_wallet(
        ctx,
        derivation_path,
        gap_limit,
        HDWalletStorageKeyPolicy::Hardware,
        hd_wallet_storage,
    )
    .await
}

/// Loads the stored accounts of an opened storage into the HD wallet of an EVM coin.
async fn load_eth_hd_wallet(
    ctx: &MmArc,
    derivation_path: Bip44PathToCoin,
    gap_limit: u32,
    key_policy: HDWalletStorageKeyPolicy,
    hd_wallet_storage: HDWalletCoinStorage,
) -> Result<EthHDWallet, MmError<EthCoinBuildError>> {
    // A coin of the software policy loads only the accounts its seed derived; the rows it did not derive are
    // removed (CRD ch.05 R55 (1)). A coin of the Trezor policy loads its rows as stored: its keys need the device.
    let stored = match key_policy {
        HDWalletStorageKeyPolicy::Software => {
            use crypto::Bip32DerPathOps;

            let crypto_ctx = crypto::CryptoCtx::from_ctx(ctx).mm_err(|e| EthCoinBuildError::Internal(e.to_string()))?;
            let global_hd = match crypto_ctx.key_pair_policy() {
                crypto::KeyPairPolicy::GlobalHDAccount(global_hd) => global_hd,
                crypto::KeyPairPolicy::Iguana => {
                    return MmError::err(EthCoinBuildError::Internal(
                        "An HD wallet needs a global-HD login".to_owned(),
                    ))
                },
            };
            hd_wallet_storage
                .load_accounts_derived_from_seed(global_hd.root_priv_key(), &derivation_path.to_derivation_path())
                .await
                .mm_err(|e| EthCoinBuildError::Internal(e.to_string()))?
        },
        HDWalletStorageKeyPolicy::Hardware => hd_wallet_storage
            .load_all_accounts()
            .await
            .mm_err(|e| EthCoinBuildError::Internal(e.to_string()))?,
    };
    let loaded: Result<HDAccountsMap<EthHDAccount>, _> = stored
        .iter()
        .map(|item| {
            EthHDAccount::try_from_storage_item(&derivation_path, item).map(|account| (account.account_id, account))
        })
        .collect();
    let accounts = match loaded {
        Ok(accounts) => accounts,
        Err(e) if e.get_inner().is_deserializing_err() => {
            warn!("Error loading HD accounts from the storage: '{}'. Clear accounts", e);
            hd_wallet_storage
                .clear_accounts()
                .await
                .mm_err(|e| EthCoinBuildError::Internal(e.to_string()))?;
            HDAccountsMap::new()
        },
        Err(e) => return MmError::err(EthCoinBuildError::Internal(e.to_string())),
    };
    Ok(EthHDWallet {
        hd_wallet_storage,
        derivation_path,
        accounts: HDAccountsMutex::new(accounts),
        gap_limit,
    })
}

/// The default `gap_limit` of an EVM HD wallet.
pub const ETH_DEFAULT_GAP_LIMIT: u32 = 20;

/// Builds an [`EthCoin`] bound to the single key of the daemon (Iguana mode, or the legacy `enable` path).
pub async fn eth_coin_from_params_with_priv_key(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    params: &EthCoinActivationParams,
    priv_key: &[u8],
    protocol: CoinProtocol,
) -> Result<EthCoin, MmError<EthCoinBuildError>> {
    let key_pair = KeyPair::from_secret_slice(priv_key).map_to_mm(|e| EthCoinBuildError::Internal(e.to_string()))?;
    let derivation_method = DerivationMethod::Iguana(key_pair.address());
    build_eth_coin(
        ctx,
        ticker,
        conf,
        params,
        EthSigner::Local(key_pair),
        derivation_method,
        protocol,
    )
    .await
}

/// Builds an [`EthCoin`] of a software HD wallet whose enabled address is the one selected by
/// `path_to_address` below the coin's configured `derivation_path` (CRD R35.1.4, R35.1.3(b)).
pub async fn eth_coin_from_params_with_global_hd(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    params: &EthCoinActivationParams,
    global_hd: &GlobalHDAccountArc,
    path_to_address: &PathToAddress,
    gap_limit: u32,
    protocol: CoinProtocol,
) -> Result<EthCoin, MmError<EthCoinBuildError>> {
    let key_pair = derive_eth_hd_activation_key(global_hd, conf, path_to_address)?;
    let hd_wallet = build_eth_hd_wallet(ctx, ticker, conf, gap_limit, HDWalletStorageKeyPolicy::Software).await?;
    build_eth_coin(
        ctx,
        ticker,
        conf,
        params,
        EthSigner::Local(key_pair),
        DerivationMethod::HDWallet(hd_wallet),
        protocol,
    )
    .await
}

/// MetaMask-policy EVM activation (CRD §47.5.A). Builds an [`EthCoin`] whose signer delegates signing and
/// broadcast to the connected browser MetaMask session; the framework holds no local key.
#[cfg(target_arch = "wasm32")]
pub async fn eth_coin_from_params_with_metamask(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    params: &EthCoinActivationParams,
    metamask_arc: crypto::MetamaskArc,
    protocol: CoinProtocol,
) -> Result<EthCoin, MmError<EthCoinBuildError>> {
    let signer = EthSigner::Metamask(metamask_arc);
    let derivation_method = DerivationMethod::Iguana(signer.address());
    build_eth_coin(ctx, ticker, conf, params, signer, derivation_method, protocol).await
}

/// Builds an [`EthCoin`] bound to a device-sourced address (CRD §50.1): the signer carries the address, public
/// key and derivation path read from the device, and the coin holds no local secret.
#[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
pub(crate) async fn eth_coin_from_params_with_trezor(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    params: &EthCoinActivationParams,
    signer: EthTrezorSigner,
    derivation_method: DerivationMethod<Address, EthHDWallet>,
    protocol: CoinProtocol,
) -> Result<EthCoin, MmError<EthCoinBuildError>> {
    build_eth_coin(
        ctx,
        ticker,
        conf,
        params,
        EthSigner::Trezor(signer),
        derivation_method,
        protocol,
    )
    .await
}

/// The swap-evidence policy of an EVM coin (CRD ch.51 R100, status note of 2026-12-16): it is judged by the configured
/// nodes, whichever of them answer. A field must match one of them, which is then the trusted node.
pub(crate) fn evm_swap_evidence_policy(
    ticker: &str,
    field: Option<&str>,
    configured: &[String],
) -> Result<crate::SwapEvidencePolicy, SwapEvidenceNodeNotInList> {
    swap_evidence_policy_from(ticker, field, configured)
}

/// The configured nodes of a coin, `nodes`, each with the provider that asks it on its own, as soon as one of them has
/// passed its check ([`first_usable_node`]; CRD ch.64 R64.8; ch.35, status note of 2026-12-16 after T35.47, item (i)).
/// `nodes` is the list that `set` was made of. A node that has not passed yet is left out until it does.
///
/// When none passes the failure is [`EthCoinBuildError::Transport`] (CRD R35.1.6): every node unresponsive is a
/// transport failure whichever way each node failed. Its text names every node by host and port with the reason of its
/// last check, because a node URL can embed an API key (CRD R35.1.14).
///
/// The provider kept for a node is a direct one: nonce gathering and the signed-transaction broadcast (R35.1.12)
/// address each node on its own.
///
/// Every log line names the coin and the node's position in the list the request gave (R35.1.16): `nodes` carries
/// that position with each URL, so the order in which they are checked does not matter.
pub(super) async fn probe_eth_nodes(
    set: &Arc<NodeSet>,
    nodes: &[ListedNode],
    event_handlers: Vec<RpcTransportEventHandlerShared>,
    wait: EnableWait,
) -> Result<Vec<Web3Instance>, MmError<EthCoinBuildError>> {
    let mut web3_instances = Vec::with_capacity(nodes.len());
    for (listed, place) in nodes.iter().zip(set.places()) {
        let transport =
            AlloyTransport::direct(listed.clone(), place.clone(), event_handlers.clone()).map_to_mm(|e| {
                let (host, text) = (host_only(&listed.url), scrub_node_url(&e, &listed.url));
                EthCoinBuildError::InvalidPayload(format!("The node URL of {host} cannot be used: {text}"))
            })?;
        web3_instances.push(Web3Instance {
            url: listed.url.clone(),
            web3: provider_from_transport(transport),
            place,
        })
    }
    let first_failure = |index: usize, failure: &CheckFailure| {
        let ListedNode { url, slot, .. } = &nodes[index];
        let after = format!(", {}", failure.text);
        log!((slot.line("Couldn't get client version for node ", &host_only(url), &after)));
    };
    let usable = first_usable_node(&web3_instances, wait, first_failure).await;

    // The docs document `Transport` for every node unresponsive (their example reads "Failed to get client version
    // for all nodes"). The reference release no longer probes and answers `Internal` for the first failing read.
    // Reloaded follows the docs, which are explicit (CRD ch.35 R35.1.6).
    if let Err(failures) = usable {
        // The user compares the text with the list of the request, so the nodes are in its order (R35.1.16).
        let mut failed: Vec<_> = nodes.iter().zip(&web3_instances).zip(&failures).collect();
        failed.sort_by_key(|((listed, _), _)| listed.slot.position());
        let named: Vec<String> = failed
            .into_iter()
            .map(|((_, node), failure)| format!("{} ({})", node.node_name(), failure.reason.name()))
            .collect();
        return MmError::err(EthCoinBuildError::Transport(format!(
            "Failed to get client version for all nodes: {}",
            named.join(", ")
        )));
    }
    Ok(web3_instances)
}

/// The nodes of the request in the random order activation uses (CRD ch.35 R35.1.7). Each node keeps the position
/// the request gave it (R35.1.16) and its headers (R35.1.18), whatever order is drawn.
fn shuffled_listed_nodes<R: rand::Rng + ?Sized>(mut nodes: Vec<ListedNode>, rng: &mut R) -> Vec<ListedNode> {
    nodes.as_mut_slice().shuffle(rng);
    nodes
}

/// The nodes `urls` of the coin `ticker` in the order of the request, each with its headers (CRD R35.1.18 item 4): the
/// headers of its own entry, `own_headers` at its position, then those `host_headers` gives its host.
fn nodes_with_headers(
    ticker: &str,
    urls: Vec<String>,
    own_headers: &[http::HeaderMap],
    host_headers: Option<&HostHeaders>,
) -> Vec<ListedNode> {
    let nodes = urls
        .into_iter()
        .enumerate()
        .map(|(i, url)| {
            let own = own_headers.get(i).cloned().unwrap_or_default();
            let headers = RequestHeaders::from(node_request_headers(&url, own, host_headers));
            (url, headers)
        })
        .collect();
    listed_nodes_with_headers(ticker, nodes)
}

/// Default confirmations of the legacy `enable`/`electrum` EVM methods when neither the request nor the coin
/// configuration gives a value (unchanged from before the mmrpc 2.0 default was introduced).
pub const LEGACY_EVM_REQUIRED_CONFIRMATIONS: u64 = 1;
/// Default confirmations of the mmrpc 2.0 EVM methods (`enable_eth_with_tokens`, `task::enable_eth`).
pub const V2_EVM_REQUIRED_CONFIRMATIONS: u64 = 3;

/// The swap confirmations of an EVM platform coin: the request, else the coin configuration, else `default`.
///
/// Docs vs reference (CRD ch.35 R35.1.1, erratum (g)): the public docs state a default of 3. The reference
/// version uses the coin configuration, else 1. Reloaded implements the docs' default of 3 by maintainer
/// decision (2026-10-11) for the mmrpc 2.0 methods only; the legacy methods keep 1. The 3 is also the rule
/// the docs' own BCH page states: a coin without a configured value waits for the safer of the two documented numbers. A token falls back to "its configuration, else
/// the platform's effective value" instead (R35.1.1), so this default reaches a token only through its
/// platform.
pub(crate) fn platform_required_confirmations(requested: Option<u64>, conf: &Json, default: u64) -> u64 {
    requested.unwrap_or_else(|| conf["required_confirmations"].as_u64().unwrap_or(default))
}

/// The gas-limit blocks of the coin whose configuration entry is `conf` (CRD R57.5, R57.6): its own entry's
/// block, else for an ERC-20 token its platform coin's entry (R57.5.3), else the defaults.
///
/// # Errors
///
/// [`EthCoinBuildError::InvalidConfig`] naming the key of a member that is not a non-negative integer.
pub(crate) fn coin_gas_limits(
    ctx: &MmArc,
    conf: &Json,
    protocol: &CoinProtocol,
) -> Result<(EthGasLimit, EthGasLimitV2), MmError<EthCoinBuildError>> {
    let result = match protocol {
        CoinProtocol::ERC20 { platform, .. } => gas_limits_from_confs(&[conf, &crate::coin_conf(ctx, platform)]),
        _ => gas_limits_from_confs(&[conf]),
    };
    result.map_to_mm(|e| EthCoinBuildError::InvalidConfig(e.to_string()))
}

/// The `estimate_gas_mult` of the coin whose configuration entry is `conf` (CRD R57.5.3b item 1): its own
/// entry's member, else for an ERC-20 token its platform coin's entry (R57.5.3), else none (no scaling).
///
/// # Errors
///
/// [`EthCoinBuildError::InvalidConfig`] naming the key when the member is not a JSON number.
pub(crate) fn coin_estimate_gas_mult(
    ctx: &MmArc,
    conf: &Json,
    protocol: &CoinProtocol,
) -> Result<Option<f64>, MmError<EthCoinBuildError>> {
    let result = match protocol {
        CoinProtocol::ERC20 { platform, .. } => estimate_gas_mult_from_confs(&[conf, &crate::coin_conf(ctx, platform)]),
        _ => estimate_gas_mult_from_confs(&[conf]),
    };
    result.map_to_mm(|e| EthCoinBuildError::InvalidConfig(e.to_string()))
}

/// Shared EVM-coin builder body: identical for every signing policy except how the [`EthSigner`] and the
/// [`DerivationMethod`] are constructed.
pub(crate) async fn build_eth_coin(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    params: &EthCoinActivationParams,
    signer: EthSigner,
    derivation_method: DerivationMethod<Address, EthHDWallet>,
    protocol: CoinProtocol,
) -> Result<EthCoin, MmError<EthCoinBuildError>> {
    // Defensive: TRON activates through a dedicated builder
    // (`tron::tron_coin_from_conf_and_request`); reject any attempt to route
    // TRX/TRC20 through the EVM legacy activator.
    if matches!(protocol, CoinProtocol::TRX { .. } | CoinProtocol::TRC20 { .. }) {
        return MmError::err(EthCoinBuildError::Internal(
            "TRON protocol must activate through tron_coin_from_conf_and_request, not the EVM activator".to_owned(),
        ));
    }

    params.validate_swap_contracts(conf)?;
    // The per-coin gas-limit blocks (CRD R57.5, R57.6) are read before any node is contacted: an unusable
    // member fails the activation, naming the key. A token falls back to its platform coin's entry (R57.5.3).
    let (gas_limit, gas_limit_v2) = coin_gas_limits(ctx, conf, &protocol)?;
    // CRD ch.38 R38.6.6k item 1: the coin's own `fee_estimate_cache_secs`, else (for a token) its platform's.
    let platform_conf = match &protocol {
        CoinProtocol::ERC20 { platform, .. } => crate::coin_conf(ctx, platform),
        _ => Json::Null,
    };
    crate::request_fee_scope::per_coin_fee_estimate_cache_secs(&[conf, &platform_conf])
        .map_to_mm(EthCoinBuildError::InvalidConfig)?;
    // CRD ch.35, status note of 2026-12-27 after T35.69, item 3: the coin's own `balance_cache_secs`, else (for a
    // token) its platform's, at the same point and under the same inheritance.
    // The settle time after a broadcast follows the platform coin's `avg_blocktime`; both are kept on the coin.
    let platform_entry = matches!(protocol, CoinProtocol::ERC20 { .. }).then_some(&platform_conf);
    // CRD ch.35, status note of 2027-01-01 after T35.78, item 8: the lifetime in seconds or in blocks, from the coin's
    // entries, else from the node's configuration.
    let read_cache_times = super::ReadCacheTimes::from_confs_on_node(conf, platform_entry, &ctx.conf)
        .map_to_mm(EthCoinBuildError::InvalidConfig)?;
    // CRD ch.35, status note of 2027-01-01 after T35.78, item 1: the platform coin's `multicall3_address`, which a
    // token uses too, is checked here; an unusable value fails the activation with an error naming the key.
    super::eth_multicall::multicall3_address_from(platform_entry.unwrap_or(conf))
        .map_to_mm(EthCoinBuildError::InvalidConfig)?;
    // The gas-estimate multiplier (CRD R57.5.3b) is read at the same point and under the same inheritance.
    let estimate_gas_mult = coin_estimate_gas_mult(ctx, conf, &protocol)?;
    // Plan `legacy-claim-finality-and-fee-raise`, part 3: a token's own `claim_fee_raise_cap`, read from the token's
    // entry only and before any node is contacted; the setting has no meaning for a platform coin, whose cap follows
    // the claimed value.
    let claim_fee_raise_cap = match &protocol {
        CoinProtocol::ERC20 { .. } => super::eth_claim_fee_raise::claim_fee_raise_cap_from_conf(conf)
            .map_to_mm(EthCoinBuildError::InvalidConfig)?,
        _ => None,
    };
    // The quote switch of R57.4.2 is a node-wide `MM2.json` key, read once for each coin built here.
    let (taker_fee_quote_at_limit, switch_warning) = evm_taker_fee_quote_at_limit_from_conf(&ctx.conf);
    if let Some(warning) = switch_warning {
        warn!("{warning}");
    }
    // A wallet-only coin has no swap, so its swap contracts are not required: none given means the zero address,
    // which `validate_swap_contracts` never lets through for a trading-capable coin.
    let swap_contract_address = params.swap_contract_address.unwrap_or_default();
    let fallback_swap_contract = params.fallback_swap_contract;
    let swap_v2_contracts = params.swap_v2_contracts;
    let nft_swap_v2_contract = params.nft_swap_v2_contract;

    let urls = params.urls.clone();
    if urls.is_empty() {
        return MmError::err(EthCoinBuildError::AtLeastOneNodeRequired(
            "Enable request for ETH coin must have at least 1 node URL".to_owned(),
        ));
    }
    for url in urls.iter() {
        validate_eth_node_url(url)?;
    }
    // A `swap_evidence_node` outside the configured nodes is refused before any node is contacted (CRD ch.51 R100).
    if let Some(field) = params.swap_evidence_node.as_deref() {
        swap_evidence_policy_from(ticker, Some(field), &urls)
            .map_err(|e| MmError::new(EthCoinBuildError::SwapEvidenceNodeNotInList(e)))?;
    }
    // The `node_headers` of `MM2.json` (CRD R35.1.18 items 4 and 6): an invalid setting refuses the activation before
    // any node is contacted, and the error names the key only.
    let host_headers = HostHeaders::from_conf(&ctx.conf).map_to_mm(|e| EthCoinBuildError::Internal(e.to_string()))?;
    let configured_urls = urls.clone();
    let nodes = shuffled_listed_nodes(
        nodes_with_headers(ticker, urls, &params.own_headers, host_headers.as_ref()),
        &mut small_rng(),
    );

    let my_address = signer.address();

    // Both keys were judged when the node started (CRD ch.64 R64.5).
    let settings = NodeHoldSettings::from_conf(&ctx.conf).map_to_mm(|e| EthCoinBuildError::Internal(e.to_string()))?;
    let set = NodeSet::new(&nodes, settings);
    // An answered `eth_call` of one of these contracts shows that a node can serve the swap's state reads (CRD ch.35,
    // status note of 2026-12-19 after T35.56, item 4).
    let v2_contracts = swap_v2_contracts
        .iter()
        .flat_map(|v2| [v2.maker_swap_v2_contract, v2.taker_swap_v2_contract]);
    set.capabilities().add_swap_contracts(
        std::iter::once(swap_contract_address)
            .chain(fallback_swap_contract)
            .chain(v2_contracts)
            .chain(nft_swap_v2_contract),
    );
    let event_handlers = rpc_event_handlers_for_eth_transport(ctx, ticker.to_string());
    let web3_instances = probe_eth_nodes(&set, &nodes, event_handlers.clone(), params.enable_wait).await?;
    // Every configured node counts, whichever of them answer now (CRD ch.51 R100, status note of 2026-12-16).
    let policy = evm_swap_evidence_policy(ticker, params.swap_evidence_node.as_deref(), &configured_urls)
        .map_err(|e| MmError::new(EthCoinBuildError::SwapEvidenceNodeNotInList(e)))?;
    let swap_evidence = crate::swap_evidence::apply_single_host(
        ctx,
        ticker,
        policy,
        params.swap_evidence_node.as_deref(),
        &configured_urls,
    );
    let web3 = build_provider_over_set(&set, nodes, event_handlers).map_to_mm(EthCoinBuildError::Internal)?;

    let (coin_type, decimals) = match protocol {
        CoinProtocol::ETH { .. } => (EthCoinType::Eth, 18),
        CoinProtocol::ERC20 {
            platform,
            contract_address,
        } => {
            let token_addr = valid_addr_from_str(&contract_address).map_to_mm(EthCoinBuildError::InvalidPayload)?;
            // An on-chain decimals read that gets no usable answer is `Transport`: the reference `v3.0.0-beta`
            // does the same, while `v2.6.0-beta` answers `Internal` (CRD ch.35 R35.1.6).
            let decimals = match conf["decimals"].as_u64() {
                None | Some(0) => get_token_decimals(&web3, token_addr)
                    .await
                    .map_to_mm(EthCoinBuildError::Transport)?,
                Some(d) => d as u8,
            };
            (EthCoinType::Erc20 { platform, token_addr }, decimals)
        },
        _ => return MmError::err(EthCoinBuildError::Internal("Expect ETH or ERC20 protocol".to_owned())),
    };

    let required_confirmations = platform_required_confirmations(
        params.required_confirmations,
        conf,
        params.default_required_confirmations,
    )
    .into();

    let sign_message_prefix: Option<String> = json::from_value(conf["sign_message_prefix"].clone()).unwrap_or(None);

    let initial_history_state = if params.tx_history {
        HistorySyncState::NotStarted
    } else {
        HistorySyncState::NotEnabled
    };

    let coin = EthCoinImpl {
        signer,
        my_address,
        coin_type,
        sign_message_prefix,
        swap_contract_address,
        fallback_swap_contract,
        decimals,
        ticker: ticker.into(),
        gas_station_url: params.gas_station_url.clone(),
        gas_station_decimals: params.gas_station_decimals.unwrap_or(ETH_GAS_STATION_DECIMALS),
        gas_station_policy: params.gas_station_policy,
        web3,
        web3_instances,
        swap_evidence,
        history_sync_state: Mutex::new(initial_history_state),
        ctx: ctx.weak(),
        required_confirmations,
        chain_id: conf["chain_id"].as_u64(),
        logs_block_range: conf["logs_block_range"].as_u64().unwrap_or(DEFAULT_LOGS_BLOCK_RANGE),
        logs_window: Default::default(),
        derivation_method,
        swap_v2_contracts,
        gas_limit,
        gas_limit_v2,
        estimate_gas_mult,
        taker_fee_quote_at_limit,
        // ETH/ERC20 coins never use the TRON HTTP API; populated only by the
        // dedicated TRON activation path.
        tron_api: None,
        tron_gasfree: None,
        nft_swap_v2_contract,
        swap_gas_fee_policy: Mutex::new(params.swap_gas_fee_policy.unwrap_or_default()),
        erc20_tokens_infos: Default::default(),
        custom_token: false,
        kept_send_looks: Default::default(),
        claim_fee_raise_cap,
        read_cache_times,
    };
    // Every EVM platform activation route (legacy `enable`, v2, task, hardware wallet) ends here.
    if matches!(coin.coin_type, EthCoinType::Eth) {
        info!(
            "{}",
            swap_gas_fee_policy_log_line(
                ticker,
                params.swap_gas_fee_policy.unwrap_or_default(),
                params.swap_gas_fee_policy_source,
                coin.max_eth_tx_type(ctx)
            )
        );
    }
    // CRD R57.5.5: the gas limits in effect, once the blocks have been accepted and the coin is built. For a
    // platform coin `platform_conf` is `null`, which carries no block, so it can never be named as a source.
    log_gas_limits(
        ticker,
        &[conf, &platform_conf],
        &coin.gas_limit,
        &coin.gas_limit_v2,
        coin.estimate_gas_mult,
    );
    Ok(EthCoin(Arc::new(coin)))
}

/// The ticker of an active ERC-20 token coin with the given platform and contract address (CRD R35.2.7:
/// a custom token is rejected while another token with the same contract is active).
pub async fn find_active_erc20_by_contract(ctx: &MmArc, platform: &str, token_addr: Address) -> Option<String> {
    let coins_ctx = CoinsContext::from_ctx(ctx).ok()?;
    let coins = coins_ctx.coins.lock().await;
    // Any registered ticker counts, a passive platform's token included (CRD ch.43 R43.1F.4 case (d)).
    let found = coins.registered().values().find_map(|coin| match coin {
        crate::MmCoinEnum::EthCoin(eth) => match &eth.coin_type {
            EthCoinType::Erc20 {
                platform: token_platform,
                token_addr: active_addr,
            } if token_platform == platform && *active_addr == token_addr => Some(eth.ticker().to_owned()),
            _ => None,
        },
        _ => None,
    });
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_url::listed_nodes;
    use serde_json::json;

    const SWAP_CONTRACT: &str = "0x24ABE4c71FC658C91313b6552cd40cD808b3Ea80";

    fn params(swap: Option<&str>) -> EthCoinActivationParams {
        EthCoinActivationParams {
            urls: vec!["http://127.0.0.1:1".to_owned()],
            swap_contract_address: swap.map(|addr| addr.parse().unwrap()),
            ..Default::default()
        }
    }

    fn invalid_payload(result: Result<(), MmError<EthCoinBuildError>>) -> bool {
        matches!(result, Err(e) if matches!(e.get_inner(), EthCoinBuildError::InvalidPayload(_)))
    }

    #[test]
    fn a_trading_capable_coin_needs_a_non_zero_swap_contract() {
        let conf = json!({ "coin": "ETH" });
        assert!(params(Some(SWAP_CONTRACT)).validate_swap_contracts(&conf).is_ok());
        assert!(invalid_payload(params(None).validate_swap_contracts(&conf)));
        let zero = "0x0000000000000000000000000000000000000000";
        assert!(invalid_payload(params(Some(zero)).validate_swap_contracts(&conf)));

        let mut zero_fallback = params(Some(SWAP_CONTRACT));
        zero_fallback.fallback_swap_contract = Some(Address::default());
        assert!(invalid_payload(zero_fallback.validate_swap_contracts(&conf)));

        let mut zero_v2 = params(Some(SWAP_CONTRACT));
        zero_v2.swap_v2_contracts = Some(SwapV2Contracts {
            maker_swap_v2_contract: SWAP_CONTRACT.parse().unwrap(),
            taker_swap_v2_contract: Address::default(),
        });
        assert!(invalid_payload(zero_v2.validate_swap_contracts(&conf)));
    }

    /// CRD ch.51 R100, status note of 2026-12-16: the policy counts the configured nodes, whichever of them answer,
    /// and a field names one of them.
    #[test]
    fn the_evm_policy_counts_the_configured_nodes() {
        use crate::SwapEvidencePolicy;
        let configured = vec![
            "https://a.example/v1/KEY".to_owned(),
            "https://b.example".to_owned(),
            "https://c.example".to_owned(),
        ];
        assert!(matches!(
            evm_swap_evidence_policy("ETH", None, &configured).unwrap(),
            SwapEvidencePolicy::TwoNodes { hosts } if hosts.len() == 3
        ));
        assert_eq!(
            evm_swap_evidence_policy("ETH", None, &configured[..1]).unwrap(),
            SwapEvidencePolicy::Insufficient { hosts: 1 }
        );
        assert_eq!(
            evm_swap_evidence_policy("ETH", Some("c.example"), &configured).unwrap(),
            SwapEvidencePolicy::Trusted {
                node: "https://c.example".to_owned()
            }
        );
        // the single-host switch judges the same list
        let relax = |configured: &[String], allow: bool| {
            let policy = evm_swap_evidence_policy("ETH", None, configured).unwrap();
            crate::swap_evidence::relax_single_host(policy, None, configured, allow)
        };
        let one_host = vec!["https://a.example:8545".to_owned(), "https://a.example:8546".to_owned()];
        assert_eq!(
            relax(&one_host, true),
            (
                SwapEvidencePolicy::Trusted {
                    node: "https://a.example:8545".to_owned()
                },
                true
            )
        );
        assert_eq!(
            relax(&one_host, false),
            (SwapEvidencePolicy::Insufficient { hosts: 1 }, false)
        );
        let two_hosts = vec!["https://a.example".to_owned(), "https://b.example".to_owned()];
        assert!(matches!(
            relax(&two_hosts, true),
            (SwapEvidencePolicy::TwoNodes { .. }, false)
        ));
        // a field outside the configured nodes is refused, with the wire form
        let err = evm_swap_evidence_policy("ETH", Some("z.example"), &configured).unwrap_err();
        assert_eq!(
            EthCoinBuildError::SwapEvidenceNodeNotInList(err.clone()).to_string(),
            "swap_evidence_node z.example is not in the node list of ETH"
        );
        assert_eq!(
            serde_json::to_value(&err).unwrap(),
            json!({"ticker": "ETH", "node": "z.example"})
        );
    }

    #[test]
    fn swap_gas_fee_policy_source_is_request_then_coin_config_then_default() {
        let conf = json!({ "swap_gas_fee_policy": "Medium" });
        assert_eq!(
            resolve_swap_gas_fee_policy(Some(SwapGasFeePolicy::High), &conf),
            (Some(SwapGasFeePolicy::High), SwapGasFeePolicySource::RequestParameter)
        );
        assert_eq!(
            resolve_swap_gas_fee_policy(None, &conf),
            (Some(SwapGasFeePolicy::Medium), SwapGasFeePolicySource::CoinConfig)
        );
        assert_eq!(
            resolve_swap_gas_fee_policy(None, &json!({})),
            (None, SwapGasFeePolicySource::BuiltInDefault)
        );
    }

    #[test]
    fn swap_gas_fee_policy_log_line_names_value_and_source() {
        assert_eq!(
            swap_gas_fee_policy_log_line(
                "MATIC",
                SwapGasFeePolicy::Medium,
                SwapGasFeePolicySource::CoinConfig,
                (Some(2), TxTypeCapSource::CoinConfig)
            ),
            "MATIC: swap gas-fee policy Medium (source: coin config); max tx type 2 (source: coin config)"
        );
        assert_eq!(
            swap_gas_fee_policy_log_line(
                "BNB",
                SwapGasFeePolicy::Legacy,
                SwapGasFeePolicySource::BuiltInDefault,
                (Some(0), TxTypeCapSource::AbsentKeyIsZero)
            ),
            "BNB: swap gas-fee policy Legacy (source: built-in default); max tx type 0 \
             (source: no max_eth_tx_type key, treated as 0)"
        );
        let line = swap_gas_fee_policy_log_line(
            "ETH",
            SwapGasFeePolicy::Legacy,
            SwapGasFeePolicySource::BuiltInDefault,
            (None, TxTypeCapSource::Unrestricted),
        );
        assert!(line.contains("max tx type none"), "{line}");
        assert!(line.contains("max_eth_tx_type_absent_unrestricted"), "{line}");
    }

    #[test]
    fn max_eth_tx_type_is_own_entry_then_platform_entry_then_zero_unless_the_switch_is_on() {
        let own = json!({ "max_eth_tx_type": 1 });
        let platform = json!({ "max_eth_tx_type": 2 });
        let silent = json!({ "coin": "X" });
        assert_eq!(
            resolve_max_eth_tx_type(&[&own, &platform], false),
            (Some(1), TxTypeCapSource::CoinConfig)
        );
        // A token whose own entry is silent inherits the platform's cap.
        assert_eq!(
            resolve_max_eth_tx_type(&[&silent, &platform], false),
            (Some(2), TxTypeCapSource::CoinConfig)
        );
        // An explicit 0 is a cap, not an absence, with or without the switch.
        let zero = json!({ "max_eth_tx_type": 0 });
        assert_eq!(
            resolve_max_eth_tx_type(&[&zero, &platform], false),
            (Some(0), TxTypeCapSource::CoinConfig)
        );
        // Absent everywhere: the default reads 0, as in the reference.
        assert_eq!(
            resolve_max_eth_tx_type(&[&silent, &silent], false),
            (Some(0), TxTypeCapSource::AbsentKeyIsZero)
        );
        // The switch opts into the unrestricted reading.
        assert_eq!(
            resolve_max_eth_tx_type(&[&silent, &silent], true),
            (None, TxTypeCapSource::Unrestricted)
        );
        // The switch never overrides a key that is present.
        assert_eq!(
            resolve_max_eth_tx_type(&[&platform], true),
            (Some(2), TxTypeCapSource::CoinConfig)
        );
        // A value that is not a non-negative integer counts as absent.
        for bad in [json!("2"), json!(-1), json!(1.5), json!(null), json!(true)] {
            let conf = json!({ "max_eth_tx_type": bad });
            assert_eq!(
                resolve_max_eth_tx_type(&[&conf], false),
                (Some(0), TxTypeCapSource::AbsentKeyIsZero),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_cap_switch_is_on_only_for_the_boolean_true() {
        use mm2_core::mm_ctx::MmCtxBuilder;
        let switch = |value: Json| {
            let ctx = MmCtxBuilder::new()
                .with_conf(json!({ MAX_ETH_TX_TYPE_ABSENT_UNRESTRICTED_KEY: value }))
                .into_mm_arc();
            max_eth_tx_type_absent_unrestricted(&ctx)
        };
        assert!(switch(json!(true)));
        for off in [json!(false), json!("true"), json!(1), json!("yes"), json!(null)] {
            assert!(!switch(off.clone()), "{off}");
        }
        assert!(!max_eth_tx_type_absent_unrestricted(&MmCtxBuilder::new().into_mm_arc()));
    }

    fn legacy_params(req_extra: Json, conf: Json) -> EthCoinActivationParams {
        let mut req = json!({ "urls": ["http://localhost:8545"] });
        for (k, v) in req_extra.as_object().unwrap() {
            req[k] = v.clone();
        }
        EthCoinActivationParams::from_legacy_request(&req, &conf).unwrap()
    }

    #[test]
    fn the_legacy_route_resolves_the_initial_policy_from_the_coin_configuration() {
        let params = legacy_params(json!({}), json!({ "swap_gas_fee_policy": "Medium" }));
        assert_eq!(params.swap_gas_fee_policy, Some(SwapGasFeePolicy::Medium));
        assert_eq!(params.swap_gas_fee_policy_source, SwapGasFeePolicySource::CoinConfig);
        let params = legacy_params(json!({}), json!({}));
        assert_eq!(params.swap_gas_fee_policy, None);
        assert_eq!(
            params.swap_gas_fee_policy_source,
            SwapGasFeePolicySource::BuiltInDefault
        );
    }

    #[test]
    fn the_legacy_route_honours_the_request_field_over_the_configuration() {
        let params = legacy_params(
            json!({ "swap_gas_fee_policy": "High" }),
            json!({ "swap_gas_fee_policy": "Medium" }),
        );
        assert_eq!(params.swap_gas_fee_policy, Some(SwapGasFeePolicy::High));
        assert_eq!(
            params.swap_gas_fee_policy_source,
            SwapGasFeePolicySource::RequestParameter
        );
        let params = legacy_params(
            json!({ "swap_gas_fee_policy": "Legacy" }),
            json!({ "swap_gas_fee_policy": "Medium" }),
        );
        assert_eq!(params.swap_gas_fee_policy, Some(SwapGasFeePolicy::Legacy));
    }

    /// CRD R55.4.4: on the legacy route an unrecognised value is ignored, not rejected -- the v2 and
    /// task routes reject it (their request types fail to parse; see the `coins_activation` tests).
    #[test]
    fn the_legacy_route_ignores_an_unrecognised_policy_value() {
        for bad in [json!("Ludicrous"), json!("medium"), json!(5), json!(null), json!({})] {
            let configured = legacy_params(
                json!({ "swap_gas_fee_policy": bad.clone() }),
                json!({ "swap_gas_fee_policy": "Medium" }),
            );
            assert_eq!(configured.swap_gas_fee_policy, Some(SwapGasFeePolicy::Medium), "{bad}");
            assert_eq!(
                configured.swap_gas_fee_policy_source,
                SwapGasFeePolicySource::CoinConfig
            );
            let defaulted = legacy_params(json!({ "swap_gas_fee_policy": bad.clone() }), json!({}));
            assert_eq!(defaulted.swap_gas_fee_policy, None, "{bad}");
            assert_eq!(
                defaulted.swap_gas_fee_policy_source,
                SwapGasFeePolicySource::BuiltInDefault
            );
        }
    }

    #[test]
    fn platform_confirmations_default_to_the_config_value_then_the_method_default() {
        // CRD ch.35 R35.1.1: request, else coin config, else the method family's default (v2: 3).
        let v2 = V2_EVM_REQUIRED_CONFIRMATIONS;
        assert_eq!(
            platform_required_confirmations(Some(5), &json!({ "required_confirmations": 2 }), v2),
            5
        );
        assert_eq!(
            platform_required_confirmations(None, &json!({ "required_confirmations": 2 }), v2),
            2
        );
        assert_eq!(platform_required_confirmations(None, &json!({}), v2), 3);
        assert_eq!(
            platform_required_confirmations(None, &json!({ "required_confirmations": "x" }), v2),
            3
        );
        assert_eq!(platform_required_confirmations(Some(1), &json!({}), v2), 1);
    }

    #[test]
    fn legacy_request_keeps_the_default_of_one_confirmation() {
        let req = json!({ "urls": ["http://localhost:8545"] });
        let params = EthCoinActivationParams::from_legacy_request(&req, &json!({})).unwrap();
        assert_eq!(params.default_required_confirmations, 1);
        assert_eq!(
            platform_required_confirmations(
                params.required_confirmations,
                &json!({}),
                params.default_required_confirmations
            ),
            1
        );
    }

    #[test]
    fn a_wallet_only_coin_needs_no_swap_contract() {
        let conf = json!({ "coin": "ETH", "wallet_only": true });
        assert!(params(None).validate_swap_contracts(&conf).is_ok());
    }

    #[test]
    fn node_urls_are_http_or_https() {
        for url in [
            "http://node.example",
            "https://node.example/v3/key",
            "http://127.0.0.1:8545",
        ] {
            assert!(validate_eth_node_url(url).is_ok(), "{url}");
        }
        for url in [
            "ws://node.example",
            "wss://node.example",
            "ftp://node.example",
            "node.example",
            "not a url",
            "",
        ] {
            assert!(invalid_payload(validate_eth_node_url(url)), "{url}");
        }
    }

    #[test]
    fn the_legacy_request_keeps_its_parsing() {
        let req = json!({
            "urls": ["http://node.example"],
            "swap_contract_address": SWAP_CONTRACT,
            "required_confirmations": 3,
            "tx_history": true,
            "gas_station_decimals": 9,
        });
        let params = EthCoinActivationParams::from_legacy_request(&req, &json!({})).unwrap();
        assert_eq!(params.urls, vec!["http://node.example".to_owned()]);
        assert_eq!(params.swap_contract_address, Some(SWAP_CONTRACT.parse().unwrap()));
        assert_eq!(params.required_confirmations, Some(3));
        assert!(params.tx_history);
        assert_eq!(params.gas_station_decimals, Some(9));
        // A swap contract that is not an address is still refused.
        assert!(EthCoinActivationParams::from_legacy_request(
            &json!({ "urls": [], "swap_contract_address": "nope" }),
            &json!({})
        )
        .is_err());
    }

    #[test]
    fn the_enabled_address_path_extends_the_coin_derivation_path() {
        let conf = json!({ "derivation_path": "m/44'/60'" });
        let path = PathToAddress {
            account_id: 2,
            chain: crypto::Bip44Chain::External,
            address_id: 5,
        };
        assert_eq!(
            eth_full_derivation_path(&conf, &path).unwrap().to_string(),
            "m/44'/60'/2'/0/5"
        );
        // A configuration without a usable path is an invalid payload.
        for conf in [json!({}), json!({ "derivation_path": "garbage" })] {
            assert!(matches!(
                eth_full_derivation_path(&conf, &path).map_err(|e| e.into_inner()),
                Err(EthCoinBuildError::InvalidPayload(_))
            ));
        }
    }

    async fn probe(nodes: &[ListedNode]) -> Result<Vec<Web3Instance>, MmError<EthCoinBuildError>> {
        let wait = EnableWait {
            pause_s: 0.05,
            ..Default::default()
        };
        probe_eth_nodes(&NodeSet::new(nodes, Default::default()), nodes, vec![], wait).await
    }

    /// T35.28: the activation probe names a failing node by scheme, host and port only, in its log lines and
    /// in the error it returns.
    #[test]
    fn the_activation_probe_names_no_credential() {
        use crate::eth::alloy_compat::transport::test_support::{captured_log_lines, install_log_capture};

        let capturing = install_log_capture();
        let url = "http://user:secret@127.0.0.1:1/v3/APIKEY?token=X".to_owned();
        let err = common::block_on(probe(&listed_nodes("T3528PROBE", vec![url]))).unwrap_err();
        assert!(
            matches!(err.get_inner(), EthCoinBuildError::Transport(_)),
            "the probe failure is not a transport error"
        );
        let lines: Vec<String> = captured_log_lines()
            .into_iter()
            .filter(|line| line.contains("[T3528PROBE] Couldn't get client version for node"))
            .collect();
        if capturing {
            assert_eq!(lines.len(), 1, "the probe logs one line per node");
            assert!(
                lines[0].contains("http://127.0.0.1:1"),
                "the host-only form is missing from the log line"
            );
        }
        for text in lines.iter().map(String::as_str).chain([err.to_string().as_str()]) {
            for secret in ["user", "secret", "/v3/APIKEY", "APIKEY", "token=X"] {
                assert!(!text.contains(secret), "a credential part is rendered");
            }
        }
    }

    /// A listed URL that no transport can be built for fails the enable and is not left out of the list in silence; the
    /// error names none of its credentials.
    #[test]
    fn a_node_without_a_transport_fails_the_enable() {
        let urls = vec![
            "http://127.0.0.1:1".to_owned(),
            "https://user:secret@rpc example.org/v3/APIKEY?token=X".to_owned(),
        ];
        let err = common::block_on(probe(&listed_nodes("ETH", urls))).unwrap_err();
        assert!(
            matches!(err.get_inner(), EthCoinBuildError::InvalidPayload(_)),
            "another class"
        );
        for secret in ["user", "secret", "/v3/APIKEY", "APIKEY", "token=X"] {
            assert!(!err.to_string().contains(secret), "a credential part is rendered");
        }
    }

    /// CRD ch.64 R64.8 item 2: at most three rounds of at most 5 s, 2 s apart.
    #[test]
    fn the_bounds_of_the_enable_wait() {
        let bounds = EnableWait {
            rounds: 3,
            round_s: 5.,
            pause_s: 2.,
        };
        assert_eq!(EnableWait::default(), bounds);
        assert_eq!(EthCoinActivationParams::default().enable_wait, bounds);
        let legacy = EthCoinActivationParams::from_legacy_request(&json!({"urls": []}), &json!({})).unwrap();
        assert_eq!(legacy.enable_wait, bounds);
    }

    /// T35.34: a node keeps the position the request gave it, whatever order the activation shuffle draws.
    #[test]
    fn t35_34_positions_survive_the_activation_shuffle() {
        use rand::rngs::SmallRng;
        use rand::SeedableRng;

        let urls: Vec<String> = (1..=4).map(|i| format!("http://node{i}.example/key{i}")).collect();
        let mut orders = std::collections::HashSet::new();
        for seed in 0..64 {
            let nodes = shuffled_listed_nodes(listed_nodes("ETC", urls.clone()), &mut SmallRng::seed_from_u64(seed));
            assert_eq!(nodes.len(), 4);
            orders.insert(nodes.iter().map(|n| n.url.clone()).collect::<Vec<_>>());
            for node in &nodes {
                // `node<i>` was configured i-th, so it is "node i of 4" wherever it landed.
                let configured = node.url.split("node").nth(1).unwrap().chars().next().unwrap();
                let line = node.slot.line("", "h", "");
                assert_eq!(line, format!("[ETC] h (node {configured} of 4)"), "seed {seed}");
            }
        }
        assert!(orders.len() > 1, "the seeds must have drawn more than one order");
    }

    /// T35.34: the probe's lines for a failing node carry the coin's ticker and the node's position in the list
    /// as the request gave it. Four nodes on one host, different paths: the lines differ in the position only.
    #[test]
    fn t35_34_the_probe_names_the_coin_and_the_list_position() {
        use crate::eth::alloy_compat::transport::test_support::{captured_log_lines, install_log_capture};
        use rand::rngs::SmallRng;
        use rand::SeedableRng;

        let capturing = install_log_capture();
        let urls: Vec<String> = (1..=4)
            .map(|i| format!("http://127.0.0.1:1/path{i}/SECRET{i}"))
            .collect();
        let nodes = shuffled_listed_nodes(listed_nodes("T3534PROBE", urls), &mut SmallRng::seed_from_u64(7));
        let err = common::block_on(probe(&nodes)).unwrap_err();
        assert!(matches!(err.get_inner(), EthCoinBuildError::Transport(_)), "{err}");
        if !capturing {
            return;
        }
        let lines: Vec<String> = captured_log_lines()
            .into_iter()
            .filter(|line| line.contains("[T3534PROBE] Couldn't get client version for node"))
            .collect();
        for i in 1..=4 {
            let wanted =
                format!("[T3534PROBE] Couldn't get client version for node http://127.0.0.1:1 (node {i} of 4), ");
            assert_eq!(
                lines.iter().filter(|l| l.contains(&wanted)).count(),
                1,
                "node {i}: {lines:?}"
            );
        }
        assert!(lines.iter().all(|l| !l.contains("SECRET")), "{lines:?}");
    }

    /// T35.28 (`wss://` variant): until a WebSocket transport exists the URL is rejected at activation, and the
    /// rejection names none of its userinfo, path or query.
    #[test]
    fn a_rejected_node_url_is_not_echoed() {
        for url in [
            "wss://user:secret@rpc.example.org:8546/v3/APIKEY?token=X",
            "ftp://user:secret@rpc.example.org/v3/APIKEY?token=X",
            "user:secret@rpc.example.org/v3/APIKEY?token=X",
            "https://user:secret@rpc example.org/v3/APIKEY?token=X",
        ] {
            let err = validate_eth_node_url(url).unwrap_err().to_string();
            for secret in ["user", "secret", "/v3/APIKEY", "APIKEY", "token=X"] {
                assert!(!err.contains(secret), "a credential part is rendered");
            }
        }
    }

    /// T35.36: the debug form of the activation parameters names the nodes and the gas station host-only.
    #[test]
    fn t35_36_the_debug_form_of_the_parameters_is_host_only() {
        let params = EthCoinActivationParams {
            urls: vec!["https://user:secret@rpc.example.org:8545/v3/APIKEY?token=X".to_owned()],
            gas_station_url: Some("https://gas.example.org/v3/GASKEY?key=Y".to_owned()),
            ..Default::default()
        };
        let rendered = format!("{params:?}");
        assert!(rendered.contains("https://rpc.example.org:8545"), "{rendered}");
        assert!(rendered.contains("https://gas.example.org"), "{rendered}");
        for secret in ["user", "secret", "/v3/", "APIKEY", "GASKEY", "token=", "key=Y"] {
            assert!(!rendered.contains(secret), "a credential part is rendered");
        }
    }

    /// The headers of a node of the activation's node list: its own, then the `node_headers` of its host.
    fn header_of(node: &ListedNode, name: &str) -> Option<String> {
        node.headers
            .map()
            .get(name)
            .map(|value| value.to_str().expect("visible ASCII").to_owned())
    }

    /// T35.64: the node list the activation builds gives the headers of a host to its `https` nodes in any letter case
    /// and on any port, and to no `http` node and no other host; a node's own header wins per name and the other
    /// names of the host are added. Every node keeps its headers through the shuffle.
    #[test]
    fn t35_64_the_node_list_of_the_activation_takes_the_headers_of_a_host() {
        use rand::rngs::SmallRng;
        use rand::SeedableRng;

        let conf = json!({ "node_headers": { "rpc.example.org": { "X-T3564-Probe": "T3564-HOST", "X-Other": "o" } } });
        let host_headers = HostHeaders::from_conf(&conf).expect("a valid setting");
        let urls: Vec<String> = [
            "https://RPC.example.org:8545/v3/key",
            "http://rpc.example.org",
            "https://rpc.example.org.evil.example",
            "https://rpc.example.org",
        ]
        .iter()
        .map(|url| (*url).to_owned())
        .collect();
        let mut own = vec![http::HeaderMap::new(); 3];
        own.push(
            crate::node_headers::parse_header_object(&json!({ "x-t3564-probe": "T3564-OWN" })).expect("valid headers"),
        );
        let nodes = shuffled_listed_nodes(
            nodes_with_headers("T3564", urls, &own, host_headers.as_ref()),
            &mut SmallRng::seed_from_u64(3),
        );
        let at = |position: usize| {
            nodes
                .iter()
                .find(|node| node.slot.position() == position)
                .expect("every position is kept")
        };
        assert_eq!(
            header_of(at(1), "x-t3564-probe").as_deref(),
            Some("T3564-HOST"),
            "an https node of the host lacks the header"
        );
        assert_eq!(at(1).headers.map().len(), 2, "an https node of the host lacks a header");
        assert!(at(2).headers.is_empty(), "an http node got a header of its host");
        assert!(at(3).headers.is_empty(), "another host got a header");
        assert_eq!(
            header_of(at(4), "x-t3564-probe").as_deref(),
            Some("T3564-OWN"),
            "the own header did not win"
        );
        assert_eq!(
            header_of(at(4), "x-other").as_deref(),
            Some("o"),
            "the other header of the host was not added"
        );
    }

    /// T35.66: the debug form of the activation parameters says that the nodes have headers and shows none of them.
    #[test]
    fn t35_66_the_debug_form_of_the_parameters_shows_no_header() {
        let own = crate::node_headers::parse_header_object(&json!({ "X-T3566-Probe": "T3566-OWN-SECRET" }))
            .expect("valid headers");
        let params = EthCoinActivationParams {
            urls: vec!["https://rpc.example.org".to_owned()],
            own_headers: vec![own],
            ..Default::default()
        };
        let rendered = format!("{params:?}");
        assert!(rendered.contains("headers: <set>"), "the parameters do not say <set>");
        assert!(
            !rendered.to_lowercase().contains("x-t3566") && !rendered.contains("T3566-OWN-SECRET"),
            "the parameters render a header"
        );
        let rendered = format!("{:?}", EthCoinActivationParams::default());
        assert!(
            rendered.contains("headers: <none>"),
            "the parameters without headers do not say <none>"
        );
    }
}
