use crate::hd_wallet::{HDAccountsMap, HDAccountsMutex};
use crate::hd_wallet_storage::{HDWalletCoinStorage, HDWalletStorageError, HDWalletStorageKeyPolicy};
use crate::node_health::NodeHoldSettings;
use crate::rpc_command::get_my_address::PathToAddress;
use crate::swap_evidence::{swap_evidence_policy_from, SwapEvidenceNodeNotInList, SwapEvidencePolicy};
use crate::utxo::chain_room::ChainPlaces;
use crate::utxo::header_layout_fallback::HeaderReadPolicy;
use crate::utxo::rpc_clients::electrum_client_registry::ClientKey;
use crate::utxo::rpc_clients::electrum_pool::{electrum_block_interval, electrum_listed_order_for_spends,
                                              electrum_server_order, electrum_spread_near_factor,
                                              electrum_spread_near_offset_ms, electrum_spread_reads,
                                              electrum_tip_checks};
use crate::utxo::rpc_clients::{ChainTimeVerdict, ElectrumClient, ElectrumClientImpl, ElectrumOwner,
                               ElectrumPoolOptions, ElectrumPoolTimings, ElectrumRpcRequest, EstimateFeeMethod,
                               UnreadableWindow, UtxoRpcClientEnum};
use crate::utxo::tx_cache::{UtxoVerboseCacheOps, UtxoVerboseCacheShared};
use crate::utxo::utxo_block_header_storage::{BlockHeaderStorage, InitBlockHeaderStorageOps};
use crate::utxo::utxo_builder::utxo_conf_builder::{header_layout_fallback_families, min_fee_retry_node_switch,
                                                   unrecognised_enum_policy, UtxoConfBuilder, UtxoConfError,
                                                   UtxoConfResult};
use crate::utxo::{output_script, utxo_common, ElectrumBuilderArgs, ElectrumProtoVerifier, RecentlySpentOutPoints,
                  SPVConf, TxFee, UtxoCoinConf, UtxoCoinFields, UtxoHDAccount, UtxoHDWallet, UtxoRpcMode,
                  DEFAULT_GAP_LIMIT, UTXO_DUST_AMOUNT};
use crate::{BlockchainNetwork, CoinTransportMetrics, CoinsContext, DerivationMethod, HistorySyncState,
            PrivKeyBuildPolicy, PrivKeyPolicy, RpcClientType, UtxoActivationParams};
use async_trait::async_trait;
use chain::TxHashAlgo;
use common::executor::{spawn, Timer};
use crypto::GlobalHDAccountArc;
use crypto::{Bip32DerPathError, Bip32DerPathOps, Bip44DerPathError, CryptoCtx, CryptoCtxError, CryptoInitError,
             HDPathToCoin, HardwareWalletArc, HwWalletType};
use derive_more::Display;
use futures::channel::mpsc;
use futures::compat::Future01CompatExt;
use futures::lock::Mutex as AsyncMutex;
use futures::StreamExt;
use keys::bytes::Bytes;
pub use keys::{Address, AddressFormat as UtxoAddressFormat, AddressHashEnum, KeyPair, Private, Public, Secret,
               Type as ScriptType};
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use primitives::hash::H256;
use serde_json::{self as json, Value as Json};
use std::sync::{Arc, Mutex, Weak};

cfg_native! {
    use crate::utxo::coin_daemon_data_dir;
    use crate::utxo::rpc_clients::{ConcurrentRequestMap, NativeClient, NativeClientImpl};
    use dirs::home_dir;
    use std::path::{Path, PathBuf};
}

pub type UtxoCoinBuildResult<T> = Result<T, MmError<UtxoCoinBuildError>>;

/// CRD ch.38 R38.6.6a: the fee policy a coins-configuration entry declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TxFeeConfClass {
    /// Plain fixed, `r` base units per kilobyte (proportional, truncated).
    Fixed(u64),
    /// Whole-kilobyte fixed, `r` base units per started kilobyte (`dingo_fee: true`).
    WholeKbFixed(u64),
    /// `txfee: 0`, the rate is estimated per transaction.
    Dynamic,
    /// An overwintered, version 5 entry with a known NU7-or-later `consensus_branch_id`: the ZIP 317
    /// conventional fee, whatever `txfee` says (Reloaded's own rule, see `crate::utxo::zip317`). The value is
    /// the plain per-kilobyte rate the entry's `txfee` names (1,000 when it names none or asks for estimation),
    /// kept for the size-based version-2 swap spend estimate only.
    Zip317(u64),
}

/// Classifies the `txfee` and `dingo_fee` keys of a coins-configuration entry (CRD ch.38 R38.6.6a), after the
/// ZIP 317 selection: an entry that selects that rule (`overwintered`, `txversion` 5 and a known
/// `consensus_branch_id`) is [`TxFeeConfClass::Zip317`] and its `txfee` is not used to build.
/// An absent `txfee`, or one that is not a non-negative JSON integer, is plain fixed at 1,000;
/// `dingo_fee` matters only for a positive `txfee` and only as the JSON boolean `true`.
pub(crate) fn classify_tx_fee_conf(conf: &Json) -> TxFeeConfClass {
    let size_based = classify_size_fee_conf(conf);
    if crate::utxo::zip317::conf_selects_zip317(conf) {
        let legacy_rate_per_kb = match size_based {
            TxFeeConfClass::Fixed(rate) | TxFeeConfClass::WholeKbFixed(rate) => rate,
            // `txfee: 0` asks for an estimate, which a ZIP 317 coin never reads: the default of an absent `txfee`.
            TxFeeConfClass::Dynamic | TxFeeConfClass::Zip317(_) => 1000,
        };
        return TxFeeConfClass::Zip317(legacy_rate_per_kb);
    }
    size_based
}

/// The `txfee` and `dingo_fee` part of [`classify_tx_fee_conf`] (CRD ch.38 R38.6.6a).
fn classify_size_fee_conf(conf: &Json) -> TxFeeConfClass {
    match conf["txfee"].as_u64() {
        None => TxFeeConfClass::Fixed(1000),
        Some(0) => TxFeeConfClass::Dynamic,
        Some(fee) if conf["dingo_fee"].as_bool() == Some(true) => TxFeeConfClass::WholeKbFixed(fee),
        Some(fee) => TxFeeConfClass::Fixed(fee),
    }
}

#[derive(Debug, Display)]
pub enum UtxoCoinBuildError {
    ConfError(UtxoConfError),
    #[display(fmt = "Native RPC client is only supported in native mode")]
    NativeRpcNotSupportedInWasm,
    ErrorReadingNativeModeConf(String),
    #[display(fmt = "Rpc port is not set neither in `coins` file nor in native daemon config")]
    RpcPortIsNotSet,
    ErrorDetectingFeeMethod(String),
    ErrorDetectingDecimals(String),
    /// A token entry without `decimals` of a coin activated with `require_local_daemon` false: the daemon is not
    /// asked at activation, and the decimals cannot be read later.
    #[display(
        fmt = "{}: the coin entry has no `decimals`, and with require_local_daemon false the decimals of the token \
               are not read from the daemon at activation: set `decimals` in the coin entry, or set \
               require_local_daemon to true",
        ticker
    )]
    DecimalsRequiredWithoutLocalDaemon {
        ticker: String,
    },
    /// The wallet of a coin read through its own daemon cannot be used: none could be chosen, the kind of the wallet
    /// cannot be read, or the node's own address is not in it. The text names the coin and what to do; it quotes no
    /// text of the daemon (CRD ch.38 R38.6.9b) and names no URL or host (CRD ch.51 R80, R81).
    #[display(fmt = "{}", _0)]
    NativeWalletUnusable(String),
    InvalidBlockchainNetwork(String),
    /// No Electrum server could be connected within the call budget; the text names the coin and each server
    /// with its failure (CRD ch.38 R38.6.4k-R item 5, R38.6.4i).
    #[display(fmt = "{}", _0)]
    FailedToConnectToElectrums(String),
    /// The Electrum servers disagree about the chain; the text names every server with a height (CRD ch.38
    /// R38.6.4o item 12).
    #[display(fmt = "{}", _0)]
    ElectrumServersDisagree(String),
    /// A `swap_evidence_node` outside the coin's node list (CRD ch.51 R100 item 2).
    #[display(fmt = "{}", _0)]
    SwapEvidenceNodeNotInList(SwapEvidenceNodeNotInList),
    /// No Electrum server gave the chain time at activation, and one served header bytes that give none: the coin
    /// entry does not describe the chain's headers. The text names the coin, the server, what it served, the layout
    /// and the key it came from (CRD ch.37 R37.5.15c).
    #[display(fmt = "{}", _0)]
    ChainTimeUnreadable(String),
    /// No listed Electrum server can be used: the list is empty, or every listed server was removed before any
    /// connection. The text names the coin and each refused server with its reason (CRD ch.38 status note of
    /// 2026-12-12 after R38.6.4k-R, item (b)).
    #[display(fmt = "{}", "no_usable_electrum_servers_text(ticker, refused)")]
    NoUsableElectrumServers {
        ticker: String,
        /// The refused servers in the listed order, each named as CRD ch.38 R38.6.9a says, with its reason. Empty when
        /// no server is listed.
        refused: Vec<(String, String)>,
    },
    /// A Light-mode shielded coin needs at least one lightwalletd endpoint (CRD ch.39 R39.11.5).
    #[display(
        fmt = "{}: `light_wallet_d_servers` must list at least one lightwalletd endpoint",
        ticker
    )]
    NoLightwalletdServers {
        ticker: String,
    },
    /// lightwalletd exposes no fee estimation, so `txfee: 0` (estimate) is refused (CRD ch.39 R39.11.1).
    #[display(
        fmt = "{}: `txfee: 0` requests fee estimation, which lightwalletd cannot do; declare a fixed `txfee` or omit it",
        ticker
    )]
    NoFixedFeeDeclared {
        ticker: String,
    },
    /// A shielded coin pays one fixed fee per transaction, so an entry that asks for fee estimation or selects
    /// the ZIP 317 rule is refused at activation (CRD ch.39 R39.6.5f, ch.08).
    #[display(
        fmt = "{}: a shielded coin pays one fixed fee per transaction, but this entry asks for fee estimation or the ZIP 317 rule; set a positive `txfee` or leave it out",
        ticker
    )]
    ShieldedCoinNeedsFixedFee {
        ticker: String,
    },
    #[display(fmt = "Can not detect the user home directory")]
    CantDetectUserHome,
    #[display(fmt = "Can not detect the default data directory: {}", _0)]
    CantDetectDataDir(String),
    #[display(fmt = "Unexpected derivation method: {}", _0)]
    UnexpectedDerivationMethod(String),
    #[display(fmt = "Hardware Wallet context is not initialized")]
    HwContextNotInitialized,
    HDWalletStorageError(HDWalletStorageError),
    #[display(
        fmt = "Coin doesn't support Trezor hardware wallet. Please consider adding the 'trezor_coin' field to the coins config"
    )]
    CoinDoesntSupportTrezor,
    #[display(fmt = "Internal error: {}", _0)]
    Internal(String),
}

/// The text of [`UtxoCoinBuildError::NoUsableElectrumServers`]: the empty list, or every listed server refused, as
/// `<server>: <reason>` joined by `; ` with the count in parentheses (CRD ch.38 status note of 2026-12-12 after
/// R38.6.4k-R, item (b)).
fn no_usable_electrum_servers_text(ticker: &str, refused: &[(String, String)]) -> String {
    if refused.is_empty() {
        return format!("No usable Electrum servers for {ticker}: none are listed.");
    }
    let servers: Vec<String> = refused
        .iter()
        .map(|(server, reason)| format!("{server}: {reason}"))
        .collect();
    format!(
        "No usable Electrum servers for {ticker}: every listed server was refused ({}): {}",
        refused.len(),
        servers.join("; ")
    )
}

impl From<UtxoConfError> for UtxoCoinBuildError {
    fn from(e: UtxoConfError) -> Self { UtxoCoinBuildError::ConfError(e) }
}

impl From<CryptoInitError> for UtxoCoinBuildError {
    /// `CryptoCtx` is expected to be initialized already.
    fn from(crypto_err: CryptoInitError) -> Self { UtxoCoinBuildError::Internal(crypto_err.to_string()) }
}

impl From<CryptoCtxError> for UtxoCoinBuildError {
    fn from(e: CryptoCtxError) -> Self { UtxoCoinBuildError::Internal(e.to_string()) }
}

impl From<Bip32DerPathError> for UtxoCoinBuildError {
    fn from(e: Bip32DerPathError) -> Self { UtxoCoinBuildError::Internal(Bip44DerPathError::from(e).to_string()) }
}

impl From<HDWalletStorageError> for UtxoCoinBuildError {
    fn from(e: HDWalletStorageError) -> Self { UtxoCoinBuildError::HDWalletStorageError(e) }
}

#[async_trait]
pub trait UtxoCoinBuilder:
    UtxoFieldsWithIguanaPrivKeyBuilder + UtxoFieldsWithGlobalHDBuilder + UtxoFieldsWithHardwareWalletBuilder
{
    type ResultCoin;
    type Error: NotMmError;

    fn priv_key_policy(&self) -> PrivKeyBuildPolicy;

    async fn build(self) -> MmResult<Self::ResultCoin, Self::Error>;

    /// The fields of a UTXO, BCH or QTUM coin, which every build of these coins passes through; a token (QRC20, SLP)
    /// and a shielded coin build theirs another way. Before the coin is registered, a coin over Electrum is refused
    /// when its chain time cannot be read from the headers its servers serve (CRD ch.37 R37.5.15).
    async fn build_utxo_fields(&self) -> UtxoCoinBuildResult<UtxoCoinFields> {
        let fields = match self.priv_key_policy() {
            PrivKeyBuildPolicy::IguanaPrivKey(priv_key) => {
                self.build_utxo_fields_with_iguana_priv_key(priv_key.as_slice()).await?
            },
            PrivKeyBuildPolicy::GlobalHDAccount(global_hd_ctx) => {
                self.build_utxo_fields_with_global_hd(global_hd_ctx).await?
            },
            PrivKeyBuildPolicy::Trezor => self.build_utxo_fields_with_trezor().await?,
        };
        check_activation_chain_time(&fields).await?;
        Ok(fields)
    }
}

/// The activation check of the chain time (CRD ch.37 R37.5.15): for a coin over Electrum, the median time past is read
/// from the connected servers as the swaps read it, with the coin's header read policy. The coin is refused with
/// [`UtxoCoinBuildError::ChainTimeUnreadable`] when no server read it and one served header bytes that give none. When
/// no server answered, the check gives no verdict and says so at `info`; the readiness check before a swap reads the
/// time again (CRD ch.51 R100). A coin read through its own daemon is not checked.
async fn check_activation_chain_time(fields: &UtxoCoinFields) -> UtxoCoinBuildResult<()> {
    let UtxoRpcClientEnum::Electrum(client) = &fields.rpc_client else {
        return Ok(());
    };
    let conf = &fields.conf;
    let policy = HeaderReadPolicy::for_conf(conf);
    match client.activation_chain_time(conf.mtp_block_count, &policy).await {
        ChainTimeVerdict::Read => Ok(()),
        ChainTimeVerdict::NoVerdict => {
            common::log::info!(
                "{}: the chain time was not checked at activation: no Electrum server answered the header requests; \
                 it is read again before a swap starts",
                conf.ticker
            );
            Ok(())
        },
        ChainTimeVerdict::Unreadable(window) => MmError::err(UtxoCoinBuildError::ChainTimeUnreadable(
            chain_time_unreadable_text(conf, &window),
        )),
    }
}

/// The text of [`UtxoCoinBuildError::ChainTimeUnreadable`] (CRD ch.37 R37.5.15c): the ticker, the server as
/// `host:port`, the headers and bytes it served, the layout the coin selects and the key it came from, the clock
/// clause when only the upper bound of the range check failed, and the advice to set `header_layout`.
fn chain_time_unreadable_text(conf: &UtxoCoinConf, window: &UnreadableWindow) -> String {
    let selected = match (conf.header_layout, conf.chain_variant) {
        (Some(layout), _) => format!("\"{}\" (selected by \"header_layout\")", preferred_name(layout)),
        (None, Some(value)) => format!("\"{}\" (selected by \"chain_variant\")", value.name),
        (None, None) => format!(
            "\"{}\" (the coin entry has neither \"header_layout\" nor \"chain_variant\")",
            preferred_name(conf.protocol_header_reader)
        ),
    };
    let clock = if window.only_upper_bound {
        " The block times lie later than this node's clock plus one day: the node's clock may be behind."
    } else {
        ""
    };
    format!(
        "{}: the chain time cannot be read: Electrum server {} served {} headers as {} bytes, and they give no valid \
         block times, neither by the header layout {} nor by their size.{} The coin entry needs the \"header_layout\" \
         of its chain in its protocol object; without the chain time, swaps of this coin could be neither claimed nor \
         refunded.",
        conf.ticker, window.server, window.headers, window.bytes, selected, clock
    )
}

/// The preferred name of `layout`: the first of its names, each layout of the table having at least one; its `Debug`
/// form otherwise.
fn preferred_name(layout: &dyn chain::HeaderLayout) -> String {
    match layout.names().first() {
        Some(name) => (*name).to_owned(),
        None => format!("{layout:?}"),
    }
}

#[async_trait]
pub trait UtxoCoinWithIguanaPrivKeyBuilder: UtxoFieldsWithIguanaPrivKeyBuilder {
    type ResultCoin;
    type Error: NotMmError;

    fn priv_key(&self) -> &[u8];

    async fn build(self) -> MmResult<Self::ResultCoin, Self::Error>;
}

#[async_trait]
pub trait UtxoFieldsWithIguanaPrivKeyBuilder: UtxoCoinBuilderCommonOps {
    async fn build_utxo_fields_with_iguana_priv_key(&self, priv_key: &[u8]) -> UtxoCoinBuildResult<UtxoCoinFields> {
        let conf = UtxoConfBuilder::new(self.conf(), self.activation_params(), self.ticker())
            .with_header_layout_fallback_families(header_layout_fallback_families(self.ctx()).mm_err(Into::into)?)
            .with_min_fee_retry_node_switch(min_fee_retry_node_switch(self.ctx()))
            .with_unrecognised_enum_policy(unrecognised_enum_policy(self.ctx()))
            .with_chain_limit_conf(self.chain_limit_conf())
            .build()
            .mm_err(Into::into)?;

        let private = Private {
            prefix: conf.wif_prefix,
            secret: H256::from(priv_key),
            compressed: true,
            checksum_type: conf.checksum_type,
        };
        let key_pair = KeyPair::from_private(private).map_to_mm(|e| UtxoCoinBuildError::Internal(e.to_string()))?;
        let addr_format = self.address_format()?;
        let my_address = Address {
            prefix: conf.pub_addr_prefix,
            t_addr_prefix: conf.pub_t_addr_prefix,
            hash: AddressHashEnum::AddressHash(key_pair.public().address_hash()),
            checksum_type: conf.checksum_type,
            hrp: conf.bech32_hrp.clone(),
            addr_format,
        };

        let my_script_pubkey = output_script(&my_address, ScriptType::P2PKH).to_bytes();
        let derivation_method = DerivationMethod::Iguana(my_address.clone());
        let priv_key_policy = PrivKeyPolicy::KeyPair(key_pair);

        let swap_evidence = self.swap_evidence_policy()?;
        let rpc_client = self.rpc_client().await?;
        self.activate_native_wallet(&rpc_client, &my_address).await?;
        let tx_fee = self.tx_fee(&rpc_client).await?;
        let decimals = self.decimals(&rpc_client).await?;
        let dust_amount = self.dust_amount();

        let initial_history_state = self.initial_history_state();
        let tx_hash_algo = self.tx_hash_algo();
        let check_utxo_maturity = self.check_utxo_maturity();
        let tx_cache = self.tx_cache();
        let block_headers_storage = self.block_headers_storage(HeaderReadPolicy::for_conf(&conf))?;
        let (recently_spent_outpoints, spent_record_is_shared, chain_places) =
            self.recently_spent_record(my_script_pubkey, &conf)?;

        let coin = UtxoCoinFields {
            conf,
            decimals,
            dust_amount,
            rpc_client,
            electrum_owner: ElectrumOwner::new_unique(),
            priv_key_policy,
            hw_ctx: None,
            derivation_method,
            history_sync_state: Mutex::new(initial_history_state),
            tx_cache,
            block_headers_storage,
            recently_spent_outpoints,
            spent_record_is_shared,
            chain_places,
            tx_fee,
            tx_hash_algo,
            check_utxo_maturity,
            swap_evidence,
        };
        Ok(coin)
    }
}

/// The secp256k1 secret of the address a UTXO coin activates under the global HD wallet:
/// `m/<derivation_path>/<account>'/<chain>/<address_id>` of `path_to_address` (by default account 0,
/// the external chain and address 0, e.g. `m/44'/141'/0'/0/0`).
///
/// A shielded coin takes its transparent key from this same derivation (CRD ch.39 R39.6.4,
/// "Transparent key under HD").
///
/// # Errors
///
/// Fails when a child number is out of range or the derivation fails.
pub fn derive_activated_hd_secret(
    global_hd_ctx: &GlobalHDAccountArc,
    derivation_path: &HDPathToCoin,
    path_to_address: &PathToAddress,
) -> UtxoCoinBuildResult<crypto::Secp256k1Secret> {
    let mut full_path = derivation_path.to_derivation_path();
    // account (hardened)
    full_path.push(
        crypto::ChildNumber::new(path_to_address.account_id, true)
            .map_err(|_| UtxoCoinBuildError::Internal("failed to create hardened child number".to_owned()))?,
    );
    // chain (non-hardened)
    full_path.push(
        crypto::ChildNumber::new(path_to_address.chain as u32, false)
            .map_err(|_| UtxoCoinBuildError::Internal("failed to create child number".to_owned()))?,
    );
    // address index (non-hardened)
    full_path.push(
        crypto::ChildNumber::new(path_to_address.address_id, false)
            .map_err(|_| UtxoCoinBuildError::Internal("failed to create child number".to_owned()))?,
    );

    global_hd_ctx
        .derive_secp256k1_secret(&full_path)
        .mm_err(|e| UtxoCoinBuildError::Internal(e.to_string()))
}

#[async_trait]
pub trait UtxoFieldsWithGlobalHDBuilder: UtxoCoinBuilderCommonOps + UtxoFieldsWithHardwareWalletBuilder {
    async fn build_utxo_fields_with_global_hd(
        &self,
        global_hd_ctx: GlobalHDAccountArc,
    ) -> UtxoCoinBuildResult<UtxoCoinFields> {
        let ticker = self.ticker().to_owned();
        let conf = UtxoConfBuilder::new(self.conf(), self.activation_params(), &ticker)
            .with_header_layout_fallback_families(header_layout_fallback_families(self.ctx()).mm_err(Into::into)?)
            .with_min_fee_retry_node_switch(min_fee_retry_node_switch(self.ctx()))
            .with_unrecognised_enum_policy(unrecognised_enum_policy(self.ctx()))
            .with_chain_limit_conf(self.chain_limit_conf())
            .build()
            .mm_err(Into::into)?;

        // Derive key pair at the activated address: `path_to_address` of the request,
        // defaulting to account 0, the external chain and address 0 (m/44'/coin_type'/0'/0/0).
        let derivation_path = self.derivation_path().mm_err(Into::into)?;
        let path_to_address = self.activation_params().path_to_address.clone().unwrap_or_default();

        let secret = derive_activated_hd_secret(&global_hd_ctx, &derivation_path, &path_to_address)?;

        let private = Private {
            prefix: conf.wif_prefix,
            secret,
            compressed: true,
            checksum_type: conf.checksum_type,
        };
        let key_pair = KeyPair::from_private(private).map_to_mm(|e| UtxoCoinBuildError::Internal(e.to_string()))?;

        let addr_format = self.address_format()?;
        let activated_address = Address {
            prefix: conf.pub_addr_prefix,
            t_addr_prefix: conf.pub_t_addr_prefix,
            hash: AddressHashEnum::AddressHash(key_pair.public().address_hash()),
            checksum_type: conf.checksum_type,
            hrp: conf.bech32_hrp.clone(),
            addr_format: addr_format.clone(),
        };
        let my_script_pubkey = output_script(&activated_address, ScriptType::P2PKH).to_bytes();

        // Store both the active key pair and the root extended key for future derivation.
        let priv_key_policy = PrivKeyPolicy::HDWallet {
            activated_key: key_pair,
            bip39_secp_priv_key: global_hd_ctx.root_priv_key().clone(),
            path_to_address,
        };

        // Build the HD wallet structure for multi-account support.
        // The software global-HD coin: its accounts belong to the software wallet identity (CRD ch.05 R29).
        let hd_wallet_storage = HDWalletCoinStorage::init(self.ctx(), ticker, HDWalletStorageKeyPolicy::Software)
            .await
            .mm_err(Into::into)?;
        let accounts = self
            .load_hd_wallet_accounts(
                &hd_wallet_storage,
                &derivation_path,
                Some(global_hd_ctx.root_priv_key()),
            )
            .await?;
        let gap_limit = self.gap_limit();
        let hd_wallet = UtxoHDWallet {
            hd_wallet_storage,
            address_format: addr_format,
            derivation_path,
            accounts: HDAccountsMutex::new(accounts),
            gap_limit,
        };

        let derivation_method = DerivationMethod::HDWallet(hd_wallet);

        let swap_evidence = self.swap_evidence_policy()?;
        let rpc_client = self.rpc_client().await?;
        self.activate_native_wallet(&rpc_client, &activated_address).await?;
        let tx_fee = self.tx_fee(&rpc_client).await?;
        let decimals = self.decimals(&rpc_client).await?;
        let dust_amount = self.dust_amount();

        let initial_history_state = self.initial_history_state();
        let tx_hash_algo = self.tx_hash_algo();
        let check_utxo_maturity = self.check_utxo_maturity();
        let tx_cache = self.tx_cache();
        let block_headers_storage = self.block_headers_storage(HeaderReadPolicy::for_conf(&conf))?;
        let (recently_spent_outpoints, spent_record_is_shared, chain_places) =
            self.recently_spent_record(my_script_pubkey, &conf)?;

        let coin = UtxoCoinFields {
            conf,
            decimals,
            dust_amount,
            rpc_client,
            electrum_owner: ElectrumOwner::new_unique(),
            priv_key_policy,
            hw_ctx: None,
            derivation_method,
            history_sync_state: Mutex::new(initial_history_state),
            tx_cache,
            block_headers_storage,
            recently_spent_outpoints,
            spent_record_is_shared,
            chain_places,
            tx_fee,
            tx_hash_algo,
            check_utxo_maturity,
            swap_evidence,
        };
        Ok(coin)
    }
}

#[async_trait]
pub trait UtxoFieldsWithHardwareWalletBuilder: UtxoCoinBuilderCommonOps {
    async fn build_utxo_fields_with_trezor(&self) -> UtxoCoinBuildResult<UtxoCoinFields> {
        let ticker = self.ticker().to_owned();
        let conf = UtxoConfBuilder::new(self.conf(), self.activation_params(), &ticker)
            .with_header_layout_fallback_families(header_layout_fallback_families(self.ctx()).mm_err(Into::into)?)
            .with_min_fee_retry_node_switch(min_fee_retry_node_switch(self.ctx()))
            .with_unrecognised_enum_policy(unrecognised_enum_policy(self.ctx()))
            .with_chain_limit_conf(self.chain_limit_conf())
            .build()
            .mm_err(Into::into)?;

        if !self.supports_trezor(&conf) {
            return MmError::err(UtxoCoinBuildError::CoinDoesntSupportTrezor);
        }
        let hw_ctx = self.trezor_hw_ctx()?;

        // For now, use a default script pubkey.
        // TODO change the type of `recently_spent_outpoints` to `AsyncMutex<HashMap<Bytes, RecentlySpentOutPoints>>`
        let my_script_pubkey = Bytes::new();

        let address_format = self.address_format()?;
        let derivation_path = self.derivation_path().mm_err(Into::into)?;

        // The Trezor-policy coin: its accounts belong to the device identity, also when a software global-HD
        // login runs beside the hardware context (CRD ch.05 R29). The storage is opened for the very context the
        // coin records below, so that both name one device (CRD ch.05 R58a).
        let hd_wallet_storage = HDWalletCoinStorage::init_for_device(self.ctx(), ticker, &hw_ctx)
            .await
            .mm_err(Into::into)?;

        let accounts = self
            .load_hd_wallet_accounts(&hd_wallet_storage, &derivation_path, None)
            .await?;
        let gap_limit = self.gap_limit();
        let hd_wallet = UtxoHDWallet {
            hd_wallet_storage,
            address_format,
            derivation_path,
            accounts: HDAccountsMutex::new(accounts),
            gap_limit,
        };

        let swap_evidence = self.swap_evidence_policy()?;
        let rpc_client = self.rpc_client().await?;
        let tx_fee = self.tx_fee(&rpc_client).await?;
        let decimals = self.decimals(&rpc_client).await?;
        let dust_amount = self.dust_amount();

        let initial_history_state = self.initial_history_state();
        let tx_hash_algo = self.tx_hash_algo();
        let check_utxo_maturity = self.check_utxo_maturity();
        let tx_cache = self.tx_cache();
        let block_headers_storage = self.block_headers_storage(HeaderReadPolicy::for_conf(&conf))?;
        let (recently_spent_outpoints, spent_record_is_shared, chain_places) =
            self.recently_spent_record(my_script_pubkey, &conf)?;

        let coin = UtxoCoinFields {
            conf,
            decimals,
            dust_amount,
            rpc_client,
            electrum_owner: ElectrumOwner::new_unique(),
            priv_key_policy: PrivKeyPolicy::Trezor,
            hw_ctx: Some(hw_ctx),
            derivation_method: DerivationMethod::HDWallet(hd_wallet),
            history_sync_state: Mutex::new(initial_history_state),
            block_headers_storage,
            tx_cache,
            recently_spent_outpoints,
            spent_record_is_shared,
            chain_places,
            tx_fee,
            tx_hash_algo,
            check_utxo_maturity,
            swap_evidence,
        };
        Ok(coin)
    }

    async fn load_hd_wallet_accounts(
        &self,
        hd_wallet_storage: &HDWalletCoinStorage,
        derivation_path: &HDPathToCoin,
        software_master: Option<&crypto::Secp256k1ExtendedPrivateKey>,
    ) -> UtxoCoinBuildResult<HDAccountsMap<UtxoHDAccount>> {
        utxo_common::load_hd_accounts_from_storage(hd_wallet_storage, derivation_path, software_master)
            .await
            .mm_err(UtxoCoinBuildError::from)
    }

    #[inline]
    fn derivation_path(&self) -> UtxoConfResult<HDPathToCoin> {
        if self.conf()["derivation_path"].is_null() {
            return MmError::err(UtxoConfError::DerivationPathIsNotSet);
        }
        json::from_value(self.conf()["derivation_path"].clone())
            .map_to_mm(|e| UtxoConfError::ErrorDeserializingDerivationPath(e.to_string()))
    }

    #[inline]
    fn gap_limit(&self) -> u32 { self.activation_params().gap_limit.unwrap_or(DEFAULT_GAP_LIMIT) }

    #[inline]
    fn supports_trezor(&self, conf: &UtxoCoinConf) -> bool { conf.trezor_coin.is_some() }

    #[inline]
    fn trezor_hw_ctx(&self) -> UtxoCoinBuildResult<HardwareWalletArc> {
        let crypto_ctx = CryptoCtx::from_ctx(self.ctx()).mm_err(Into::into)?;
        let hw_ctx = crypto_ctx
            .hw_ctx()
            .or_mm_err(|| UtxoCoinBuildError::HwContextNotInitialized)?;
        match hw_ctx.hw_wallet_type() {
            HwWalletType::Trezor => Ok(hw_ctx.clone()),
        }
    }
}

/// Builds the Electrum client of a coin: the shared pool of CRD ch.38 R38.6.4b--R38.6.4k, probed once so the build
/// waits for the first connection, then maintained in the background. Both the activation of an
/// Electrum-backed UTXO coin and the lazily built fallback client of a shielded coin (CRD ch.39 R39.11.25) come
/// through here.
pub(crate) async fn build_electrum_client(
    ctx: &MmArc,
    ticker: &str,
    coin_conf: &Json,
    args: ElectrumBuilderArgs,
    servers: Vec<ElectrumRpcRequest>,
    min_connected: Option<usize>,
    max_connected: Option<usize>,
) -> UtxoCoinBuildResult<ElectrumClient> {
    let mut event_handlers = vec![];
    if args.collect_metrics {
        event_handlers.push(
            CoinTransportMetrics::new(ctx.metrics.weak(), ticker.to_owned(), RpcClientType::Electrum).into_shared(),
        );
    }

    // Distinguish "nothing to try" from "everything we tried failed": an empty server
    // list means the coin's `electrum` entry is missing.
    if servers.is_empty() {
        return MmError::err(UtxoCoinBuildError::NoUsableElectrumServers {
            ticker: ticker.to_owned(),
            refused: Vec::new(),
        });
    }

    // The activation probe (CRD ch.38 R38.6.4k-R) connects every listed server at once and the build
    // waits for the first connection; the pool then maintains its set in the background.
    let client_name = args
        .negotiate_version
        .then(|| format!("{} GUI/MM2 {}", ctx.gui().unwrap_or("UNKNOWN"), ctx.mm_version()));
    let timings = ElectrumPoolTimings {
        // Checked when the node was launched (CRD ch.64 R64.5), so it does not fail here.
        holds: NodeHoldSettings::from_conf(&ctx.conf).map_to_mm(|e| UtxoCoinBuildError::Internal(e.to_string()))?,
        ..ElectrumPoolTimings::default()
    };
    let mut client = ElectrumClientImpl::new(ticker.to_owned(), event_handlers);
    client.configure_pool(ElectrumPoolOptions {
        min_connected: min_connected.unwrap_or(1),
        max_connected,
        client_name,
        timings,
        order: electrum_server_order(ctx),
        spread_reads: electrum_spread_reads(ctx),
        listed_order_for_spends: electrum_listed_order_for_spends(coin_conf),
        near_factor: electrum_spread_near_factor(ctx),
        near_offset_ms: electrum_spread_near_offset_ms(ctx),
        block_interval: electrum_block_interval(coin_conf),
        tip_checks: electrum_tip_checks(ctx),
    });
    // The refused servers come in the listed order (CRD ch.38 status note of 2026-12-12 after R38.6.4k-R, item (b)).
    let refused = client.add_servers(&servers);
    for (server, e) in &refused {
        // A server is named as `host:port` or by a placeholder, never by its configured string (CRD ch.38
        // R38.6.9a).
        log!("Error " (e) " using " (server) ". Address won't be used");
    }
    // A server this build cannot use at all (native builds skip 'ws'/'wss' servers, so a WSS-only
    // coin lands here) leaves the pool; with none left there is nothing to wait for.
    if client.count_connections().await == 0 {
        return MmError::err(UtxoCoinBuildError::NoUsableElectrumServers {
            ticker: ticker.to_owned(),
            refused,
        });
    }

    let client = Arc::new(client);
    client
        .activation_probe()
        .await
        .map_to_mm(UtxoCoinBuildError::FailedToConnectToElectrums)?;
    // The servers must agree about the chain before the coin is registered (R38.6.4o item 12).
    client
        .judge_activation()
        .await
        .map_to_mm(UtxoCoinBuildError::ElectrumServersDisagree)?;
    client.start_pool(args.spawn_ping);

    Ok(ElectrumClient(client))
}

/// Builds the Electrum client of an instance of the QTUM family, or reuses the one an instance with exactly the same
/// client inputs holds (CRD ch.38 D38.6.4Q.1 status note, items 1 to 5). `instance` is the ticker of the instance that
/// asks; `platform` is the platform's ticker: the shared client goes by it in its log lines, error texts and transport
/// metrics, whichever instance builds it first.
///
/// The callers hold the activation lock of their own ticker (R55.1.12). The build lock of the key follows, then the
/// registry's maps inside it; the coin registry is not touched here, so the callers take it only after this returns.
pub(crate) async fn build_or_reuse_electrum_client(
    ctx: &MmArc,
    instance: &str,
    platform: &str,
    coin_conf: &Json,
    args: ElectrumBuilderArgs,
    servers: Vec<ElectrumRpcRequest>,
    min_connected: Option<usize>,
    max_connected: Option<usize>,
    swap_evidence_node: Option<&str>,
) -> UtxoCoinBuildResult<ElectrumClient> {
    let coins_ctx = CoinsContext::from_ctx(ctx).map_to_mm(UtxoCoinBuildError::Internal)?;
    let key = ClientKey::new(
        platform,
        &servers,
        min_connected,
        max_connected,
        electrum_listed_order_for_spends(coin_conf),
        electrum_block_interval(coin_conf),
        &args,
    )
    .with_swap_evidence_node(swap_evidence_node);
    coins_ctx
        .electrum_clients
        .get_or_build(
            instance,
            key,
            |text| MmError::new(UtxoCoinBuildError::ElectrumServersDisagree(text)),
            || build_electrum_client(ctx, platform, coin_conf, args, servers, min_connected, max_connected),
        )
        .await
}

#[async_trait]
pub trait UtxoCoinBuilderCommonOps {
    fn ctx(&self) -> &MmArc;

    fn conf(&self) -> &Json;

    fn activation_params(&self) -> &UtxoActivationParams;

    fn ticker(&self) -> &str;

    #[inline]
    fn block_headers_storage(&self, policy: HeaderReadPolicy) -> UtxoCoinBuildResult<Option<BlockHeaderStorage>> {
        let conf: Option<SPVConf> = json::from_value(self.conf()["spv_conf"].clone())
            .map_to_mm(|e| UtxoConfError::InvalidSpvConf(e.to_string()))
            .mm_err(Into::into)?;
        match conf {
            None => Ok(None),
            Some(conf) => {
                conf.validate()
                    .map_to_mm(UtxoConfError::InvalidSpvConf)
                    .mm_err(Into::into)?;
                Ok(BlockHeaderStorage::new_from_ctx(self.ctx().clone(), conf, policy))
            },
        }
    }

    fn address_format(&self) -> UtxoCoinBuildResult<UtxoAddressFormat> {
        let format_from_req = self.activation_params().address_format.clone();
        let format_from_conf = json::from_value::<Option<UtxoAddressFormat>>(self.conf()["address_format"].clone())
            .map_to_mm(|e| UtxoConfError::InvalidAddressFormat(e.to_string()))
            .mm_err(Into::into)?
            .unwrap_or(UtxoAddressFormat::Standard);

        let mut address_format = match format_from_req {
            Some(from_req) => {
                if from_req.is_segwit() != format_from_conf.is_segwit() {
                    let error = format!(
                        "Both conf {:?} and request {:?} must be either Segwit or Standard/CashAddress",
                        format_from_conf, from_req
                    );
                    return MmError::err(UtxoCoinBuildError::from(UtxoConfError::InvalidAddressFormat(error)));
                } else {
                    from_req
                }
            },
            None => format_from_conf,
        };

        if let UtxoAddressFormat::CashAddress {
            network: _,
            ref mut pub_addr_prefix,
            ref mut p2sh_addr_prefix,
        } = address_format
        {
            *pub_addr_prefix = self.pub_addr_prefix();
            *p2sh_addr_prefix = self.p2sh_address_prefix();
        }

        let is_segwit_in_conf = self.conf()["segwit"].as_bool().unwrap_or(false);
        if address_format.is_segwit() && (!is_segwit_in_conf || self.conf()["bech32_hrp"].is_null()) {
            let error =
                "Cannot use Segwit address format for coin without segwit support or bech32_hrp in config".to_owned();
            return MmError::err(UtxoCoinBuildError::from(UtxoConfError::InvalidAddressFormat(error)));
        }
        Ok(address_format)
    }

    #[inline]
    fn pub_addr_prefix(&self) -> u8 {
        let pubtype = self.conf()["pubtype"]
            .as_u64()
            .unwrap_or(if self.ticker() == "BTC" { 0 } else { 60 });
        pubtype as u8
    }

    #[inline]
    fn p2sh_address_prefix(&self) -> u8 {
        self.conf()["p2shtype"]
            .as_u64()
            .unwrap_or(if self.ticker() == "BTC" { 5 } else { 85 }) as u8
    }

    #[inline]
    fn dust_amount(&self) -> u64 { json::from_value(self.conf()["dust"].clone()).unwrap_or(UTXO_DUST_AMOUNT) }

    #[inline]
    fn network(&self) -> UtxoCoinBuildResult<BlockchainNetwork> {
        let conf = self.conf();
        if !conf["network"].is_null() {
            return json::from_value(conf["network"].clone())
                .map_to_mm(|e| UtxoCoinBuildError::InvalidBlockchainNetwork(e.to_string()));
        }
        Ok(BlockchainNetwork::Mainnet)
    }

    #[inline]
    async fn decimals(&self, _rpc_client: &UtxoRpcClientEnum) -> UtxoCoinBuildResult<u8> {
        Ok(self.conf()["decimals"].as_u64().unwrap_or(8) as u8)
    }

    /// The fixed rate, in base units per kilobyte, of a coin whose entry sets no `txfee`.
    /// A family with its own default overrides it; the shared one is 1,000 (CRD ch.38 R38.6.6a).
    fn default_fixed_tx_fee_per_kb(&self) -> u64 { 1000 }

    /// Whether the coin can only pay a fixed per-kilobyte fee; an entry that resolves to estimation or the
    /// ZIP 317 rule is then refused. False for every family but the shielded one.
    fn requires_fixed_tx_fee(&self) -> bool { false }

    async fn tx_fee(&self, rpc_client: &UtxoRpcClientEnum) -> UtxoCoinBuildResult<TxFee> {
        // lightwalletd has no fee estimation: an explicit request for it (`txfee: 0`) is refused.
        // An undeclared fee keeps the shared fixed default below, as the published ARRR entry relies
        // on (CRD ch.39 R39.11.1).
        #[cfg(not(target_arch = "wasm32"))]
        if matches!(rpc_client, UtxoRpcClientEnum::LightWalletD(_))
            && self.conf()["txfee"].as_u64() == Some(0)
            && !matches!(classify_tx_fee_conf(self.conf()), TxFeeConfClass::Zip317(_))
        {
            return MmError::err(UtxoCoinBuildError::NoFixedFeeDeclared {
                ticker: self.ticker().to_owned(),
            });
        }
        let class = match classify_tx_fee_conf(self.conf()) {
            // An absent `txfee` takes the builder's own default rate (the shared one unless a family overrides it).
            TxFeeConfClass::Fixed(_) if self.conf()["txfee"].as_u64().is_none() => {
                TxFeeConfClass::Fixed(self.default_fixed_tx_fee_per_kb())
            },
            class => class,
        };
        if self.requires_fixed_tx_fee() && matches!(class, TxFeeConfClass::Dynamic | TxFeeConfClass::Zip317(_)) {
            return MmError::err(UtxoCoinBuildError::ShieldedCoinNeedsFixedFee {
                ticker: self.ticker().to_owned(),
            });
        }
        let tx_fee = match class {
            TxFeeConfClass::Fixed(fee) => TxFee::FixedPerKb(fee),
            TxFeeConfClass::WholeKbFixed(fee) => TxFee::FixedPerStartedKb(fee),
            TxFeeConfClass::Zip317(legacy_rate_per_kb) => TxFee::Zip317 { legacy_rate_per_kb },
            TxFeeConfClass::Dynamic => {
                let fee_method = match &rpc_client {
                    UtxoRpcClientEnum::Electrum(_) => EstimateFeeMethod::Standard,
                    #[cfg(not(target_arch = "wasm32"))]
                    UtxoRpcClientEnum::LightWalletD(_) => EstimateFeeMethod::Standard,
                    // The wallet choice is still to be made (`require_local_daemon` false): the daemon is not asked
                    // now, the first estimate detects the method.
                    UtxoRpcClientEnum::Native(client) if client.wallet_choice_pending() => EstimateFeeMethod::Detect,
                    UtxoRpcClientEnum::Native(client) => client
                        .detect_fee_method()
                        .compat()
                        .await
                        .map_to_mm(UtxoCoinBuildError::ErrorDetectingFeeMethod)?,
                };
                TxFee::Dynamic(fee_method)
            },
        };
        Ok(tx_fee)
    }

    #[inline]
    fn initial_history_state(&self) -> HistorySyncState {
        if self.activation_params().tx_history {
            HistorySyncState::NotStarted
        } else {
            HistorySyncState::NotEnabled
        }
    }

    /// Whether a coin read through its own daemon in the native mode chooses a wallet of the daemon at activation
    /// (plan `native-daemon-descriptor-wallets`). The shielded coins' daemons keep the legacy form: they do not.
    fn chooses_native_wallet(&self) -> bool { true }

    /// Chooses the wallet of a coin read through its own daemon and checks that `own_address`, the address the coin
    /// is activated for, is in it (decisions 2 to 5 of the plan). The client's requests go to that wallet from then
    /// on. Nothing for the other backends, and nothing for a coin that keeps the legacy form.
    async fn activate_native_wallet(
        &self,
        rpc_client: &UtxoRpcClientEnum,
        own_address: &Address,
    ) -> UtxoCoinBuildResult<()> {
        let UtxoRpcClientEnum::Native(client) = rpc_client else {
            return Ok(());
        };
        if !self.chooses_native_wallet() {
            return Ok(());
        }
        let address = own_address
            .display_address()
            .map_to_mm(UtxoCoinBuildError::NativeWalletUnusable)?;
        // The name of the node's databases (`MmCtx::dbdir`) names its wallet, too: the hash of the node key, pinned
        // once at login.
        let name = crate::utxo::rpc_clients::wallet_name_from_rmd160(self.ctx().rmd160().as_slice());
        if !self.activation_params().require_local_daemon {
            // The daemon is not asked now: the first request that reaches it chooses the wallet and checks the
            // address, and each request tries again until that succeeds.
            client.defer_activation(self.ticker(), &name, &address);
            return Ok(());
        }
        client
            .activate_wallet(self.ticker(), &name, &address)
            .await
            .map_to_mm(UtxoCoinBuildError::NativeWalletUnusable)
    }

    async fn rpc_client(&self) -> UtxoCoinBuildResult<UtxoRpcClientEnum> {
        match self.activation_params().mode.clone() {
            UtxoRpcMode::Native => {
                #[cfg(target_arch = "wasm32")]
                {
                    MmError::err(UtxoCoinBuildError::NativeRpcNotSupportedInWasm)
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let native = self.native_client()?;
                    Ok(UtxoRpcClientEnum::Native(native))
                }
            },
            UtxoRpcMode::Electrum {
                servers,
                min_connected,
                max_connected,
            } => {
                let electrum = self
                    .electrum_client(ElectrumBuilderArgs::default(), servers, min_connected, max_connected)
                    .await?;
                Ok(UtxoRpcClientEnum::Electrum(electrum))
            },
        }
    }

    /// The platform ticker of an instance of the QTUM family (a coin whose `protocol.type` is `QTUM` or `QRC20`):
    /// QTUM's own ticker, a token's `protocol.protocol_data.platform`. Such an instance takes its Electrum client from
    /// the registry of shared clients (CRD ch.38 D38.6.4Q.1 status note); every other coin has `None` and builds its
    /// own.
    fn shared_electrum_platform(&self) -> Option<&str> { None }

    /// The coin entry whose `unconfirmed_chain_limit` the coin takes when it is not the coin's own (see
    /// `UtxoConfBuilder::with_chain_limit_conf`): `None` for a coin with a chain of its own.
    fn chain_limit_conf(&self) -> Option<Json> { None }

    /// The header read policy of the chain whose recently-spent record an instance of the QTUM family shares, built
    /// from `own`, the instance's own configuration: QTUM's own policy. A token reads its platform's instead (CRD ch.38
    /// R38.5B.10 item 5).
    fn spent_record_read_policy(&self, own: &UtxoCoinConf) -> UtxoCoinBuildResult<HeaderReadPolicy> {
        Ok(HeaderReadPolicy::for_conf(own))
    }

    /// The swap-evidence policy of the coin being built (CRD ch.51 R100): over the Electrum server list, or
    /// [`SwapEvidencePolicy::OwnDaemon`] for the native mode. A `swap_evidence_node` outside the list is refused;
    /// in the native mode only the daemon's own address is accepted, and it is redundant.
    fn swap_evidence_policy(&self) -> UtxoCoinBuildResult<SwapEvidencePolicy> {
        let params = self.activation_params();
        let field = params.swap_evidence_node.as_deref();
        match &params.mode {
            UtxoRpcMode::Native => {
                let Some(field) = field else {
                    return Ok(SwapEvidencePolicy::OwnDaemon);
                };
                #[cfg(not(target_arch = "wasm32"))]
                if let Ok(native) = self.native_client() {
                    if crate::swap_evidence::node_matches(field, &native.uri) {
                        common::log::info!(
                            "{}: swap_evidence_node is the native daemon, which is trusted anyway; the field is redundant",
                            self.ticker()
                        );
                        return Ok(SwapEvidencePolicy::OwnDaemon);
                    }
                }
                MmError::err(UtxoCoinBuildError::SwapEvidenceNodeNotInList(
                    SwapEvidenceNodeNotInList {
                        ticker: self.ticker().to_owned(),
                        node: crate::swap_evidence::node_name(field),
                    },
                ))
            },
            UtxoRpcMode::Electrum { servers, .. } => {
                let urls: Vec<String> = servers.iter().map(|server| server.url.clone()).collect();
                let policy = swap_evidence_policy_from(self.ticker(), field, &urls)
                    .map_err(|e| MmError::new(UtxoCoinBuildError::SwapEvidenceNodeNotInList(e)))?;
                Ok(crate::swap_evidence::apply_single_host(
                    self.ctx(),
                    self.ticker(),
                    policy,
                    field,
                    &urls,
                ))
            },
        }
    }

    /// The recently-spent record of the instance being built, whether it is the shared record of the QTUM family, and
    /// the ledger of the places reserved in the chain of unconfirmed transactions, shared the same way.
    ///
    /// An instance of the QTUM family takes the live record of its platform and `my_script_pubkey` from the registry
    /// of the node's context, or starts it with the platform's header read policy (CRD ch.38 D38.6.4Q.4 status note,
    /// items 1 and 2; R38.5B.10 item 5); every other coin gets a private record bound to `my_script_pubkey`, as
    /// before. `conf` is the instance's own configuration. This touches the registry's map only, and no lock.
    fn recently_spent_record(
        &self,
        my_script_pubkey: Bytes,
        conf: &UtxoCoinConf,
    ) -> UtxoCoinBuildResult<(Arc<AsyncMutex<RecentlySpentOutPoints>>, bool, Arc<ChainPlaces>)> {
        let coins_ctx = CoinsContext::from_ctx(self.ctx()).map_to_mm(UtxoCoinBuildError::Internal)?;
        let Some(platform) = self.shared_electrum_platform() else {
            return Ok((
                Arc::new(AsyncMutex::new(RecentlySpentOutPoints::new(my_script_pubkey))),
                false,
                Arc::new(ChainPlaces::with_pending(coins_ctx.pending_chain_places.clone())),
            ));
        };
        let chain_places =
            coins_ctx
                .spent_records
                .chain_places(platform, my_script_pubkey.clone(), &coins_ctx.pending_chain_places);
        let policy = self.spent_record_read_policy(conf)?;
        Ok((
            coins_ctx
                .spent_records
                .get_or_insert(platform, my_script_pubkey, policy),
            true,
            chain_places,
        ))
    }

    async fn electrum_client(
        &self,
        args: ElectrumBuilderArgs,
        servers: Vec<ElectrumRpcRequest>,
        min_connected: Option<usize>,
        max_connected: Option<usize>,
    ) -> UtxoCoinBuildResult<ElectrumClient> {
        if let Some(platform) = self.shared_electrum_platform() {
            return build_or_reuse_electrum_client(
                self.ctx(),
                self.ticker(),
                platform,
                self.conf(),
                args,
                servers,
                min_connected,
                max_connected,
                self.activation_params().swap_evidence_node.as_deref(),
            )
            .await;
        }
        build_electrum_client(
            self.ctx(),
            self.ticker(),
            self.conf(),
            args,
            servers,
            min_connected,
            max_connected,
        )
        .await
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn native_client(&self) -> UtxoCoinBuildResult<NativeClient> {
        use base64::{encode_config as base64_encode, URL_SAFE};

        let native_conf_path = self.confpath()?;
        let network = self.network()?;
        let (rpc_port, rpc_user, rpc_password) = read_native_mode_conf(&native_conf_path, &network)
            .map_to_mm(UtxoCoinBuildError::ErrorReadingNativeModeConf)?;
        let auth_str = fomat!((rpc_user)":"(rpc_password));
        let rpc_port = match rpc_port {
            Some(p) => p,
            None => self.conf()["rpcport"]
                .as_u64()
                .or_mm_err(|| UtxoCoinBuildError::RpcPortIsNotSet)? as u16,
        };

        let ctx = self.ctx();
        let coin_ticker = self.ticker().to_owned();
        let event_handlers =
            vec![
                CoinTransportMetrics::new(ctx.metrics.weak(), coin_ticker.clone(), RpcClientType::Native).into_shared(),
            ];
        let client = Arc::new(NativeClientImpl {
            coin_ticker,
            uri: fomat!("http://127.0.0.1:"(rpc_port)),
            auth: format!("Basic {}", base64_encode(&auth_str, URL_SAFE)),
            event_handlers,
            request_id: 0u64.into(),
            list_unspent_concurrent_map: ConcurrentRequestMap::new(),
            watcher_tx_index: Default::default(),
            wallet: Default::default(),
            deferred: Default::default(),
            fee_method: Default::default(),
        });

        Ok(NativeClient(client))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn confpath(&self) -> UtxoCoinBuildResult<PathBuf> {
        let conf = self.conf();
        // Documented at https://github.com/jl777/coins#bitcoin-protocol-specific-json
        // "USERHOME/" prefix should be replaced with the user's home folder.
        let declared_confpath = match self.conf()["confpath"].as_str() {
            Some(path) if !path.is_empty() => path.trim(),
            _ => {
                let (name, is_asset_chain) = {
                    match conf["asset"].as_str() {
                        Some(a) => (a, true),
                        None => {
                            let name = conf["name"]
                                .as_str()
                                .or_mm_err(|| UtxoConfError::CurrencyNameIsNotSet)
                                .mm_err(Into::into)?;
                            (name, false)
                        },
                    }
                };
                let data_dir =
                    coin_daemon_data_dir(name, is_asset_chain).map_to_mm(UtxoCoinBuildError::CantDetectDataDir)?;
                let confname = format!("{}.conf", name);

                return Ok(data_dir.join(&confname[..]));
            },
        };

        let (confpath, rel_to_home) = match declared_confpath.strip_prefix("~/") {
            Some(stripped) => (stripped, true),
            None => match declared_confpath.strip_prefix("USERHOME/") {
                Some(stripped) => (stripped, true),
                None => (declared_confpath, false),
            },
        };

        if rel_to_home {
            let home = home_dir().or_mm_err(|| UtxoCoinBuildError::CantDetectUserHome)?;
            Ok(home.join(confpath))
        } else {
            Ok(confpath.into())
        }
    }

    #[inline]
    fn tx_hash_algo(&self) -> TxHashAlgo {
        if self.ticker() == "GRS" {
            TxHashAlgo::SHA256
        } else {
            TxHashAlgo::DSHA256
        }
    }

    #[inline]
    fn check_utxo_maturity(&self) -> bool { self.activation_params().check_utxo_maturity.unwrap_or_default() }

    #[inline]
    #[cfg(target_arch = "wasm32")]
    fn tx_cache(&self) -> UtxoVerboseCacheShared {
        crate::utxo::tx_cache::wasm_tx_cache::WasmVerboseCache::default().into_shared()
    }

    #[inline]
    #[cfg(not(target_arch = "wasm32"))]
    fn tx_cache(&self) -> UtxoVerboseCacheShared {
        crate::utxo::tx_cache::fs_tx_cache::FsVerboseCache::new(self.ticker().to_owned(), self.tx_cache_path())
            .into_shared()
    }

    #[inline]
    #[cfg(not(target_arch = "wasm32"))]
    fn tx_cache_path(&self) -> PathBuf { self.ctx().dbdir().join("TX_CACHE") }
}

/// Attempts to parse native daemon conf file and return rpcport, rpcuser and rpcpassword
#[cfg(not(target_arch = "wasm32"))]
fn read_native_mode_conf(
    filename: &dyn AsRef<Path>,
    network: &BlockchainNetwork,
) -> Result<(Option<u16>, String, String), String> {
    use ini::Ini;

    fn read_property<'a>(conf: &'a ini::Ini, network: &BlockchainNetwork, property: &str) -> Option<&'a String> {
        let subsection = match network {
            BlockchainNetwork::Mainnet => None,
            BlockchainNetwork::Testnet => conf.section(Some("test")),
            BlockchainNetwork::Regtest => conf.section(Some("regtest")),
        };
        subsection
            .and_then(|props| props.get(property))
            .or_else(|| conf.general_section().get(property))
    }

    let conf: Ini = match Ini::load_from_file(&filename) {
        Ok(ini) => ini,
        Err(err) => {
            return ERR!(
                "Error parsing the native wallet configuration '{}': {}",
                filename.as_ref().display(),
                err
            )
        },
    };
    let rpc_port = match read_property(&conf, network, "rpcport") {
        Some(port) => port.parse::<u16>().ok(),
        None => None,
    };
    let rpc_user = try_s!(read_property(&conf, network, "rpcuser").ok_or(ERRL!(
        "Conf file {} doesn't have the rpcuser key",
        filename.as_ref().display()
    )));
    let rpc_password = try_s!(read_property(&conf, network, "rpcpassword").ok_or(ERRL!(
        "Conf file {} doesn't have the rpcpassword key",
        filename.as_ref().display()
    )));
    Ok((rpc_port, rpc_user.clone(), rpc_password.clone()))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod swap_evidence_tests {
    use super::*;
    use crate::swap_evidence::SwapEvidencePolicy;
    use crate::utxo::utxo_builder::UtxoArcBuilder;
    use crate::UtxoActivationParams;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use serde_json::json;

    fn params(mode: Json, field: Option<&str>) -> UtxoActivationParams {
        let mut params = json!({ "mode": mode });
        if let Some(field) = field {
            params["swap_evidence_node"] = json!(field);
        }
        serde_json::from_value(params).unwrap()
    }

    fn electrum(servers: &[&str]) -> Json {
        let servers: Vec<Json> = servers.iter().map(|url| json!({ "url": url })).collect();
        json!({ "rpc": "Electrum", "rpc_data": { "servers": servers } })
    }

    fn policy_of(params: &UtxoActivationParams) -> Result<SwapEvidencePolicy, UtxoCoinBuildError> {
        policy_in(&MmCtxBuilder::new().into_mm_arc(), params)
    }

    fn strict_ctx() -> mm2_core::mm_ctx::MmArc {
        MmCtxBuilder::new()
            .with_conf(json!({ "swap_evidence_allow_single_host": false }))
            .into_mm_arc()
    }

    /// The admission rule of R100 item 4, as `MmCoin::swap_evidence_refusal` applies it to a stored policy.
    fn refused(policy: &SwapEvidencePolicy) -> bool { matches!(policy, SwapEvidencePolicy::Insufficient { .. }) }

    fn policy_in(
        ctx: &mm2_core::mm_ctx::MmArc,
        params: &UtxoActivationParams,
    ) -> Result<SwapEvidencePolicy, UtxoCoinBuildError> {
        let conf = json!({ "coin": "TST" });
        let builder = UtxoArcBuilder::new(
            &ctx,
            "TST",
            &conf,
            params,
            crate::PrivKeyBuildPolicy::IguanaPrivKey(keys::Secret::from([1u8; 32].as_slice())),
            |arc| arc,
        );
        builder.swap_evidence_policy().map_err(|e| e.into_inner())
    }

    /// The single-host switch end to end through the builder: one server (or two ports of one host) is relaxed to
    /// `Trusted` on the first entry and admitted; two hosts stay strict; the switch off refuses at admission; the
    /// outcome is recorded for the activation response.
    #[test]
    fn one_configured_host_is_relaxed_and_admitted_by_default() {
        let ctx = MmCtxBuilder::new().into_mm_arc();
        let one = params(electrum(&["a.example:50002"]), None);
        let policy = policy_in(&ctx, &one).unwrap();
        assert_eq!(policy, SwapEvidencePolicy::Trusted {
            node: "a.example:50002".to_owned()
        });
        assert!(!refused(&policy));
        assert!(crate::swap_evidence::single_host_relaxed(&ctx, "TST"));
        let ports = params(electrum(&["a.example:50001", "A.example:50002"]), None);
        assert_eq!(policy_in(&ctx, &ports).unwrap(), SwapEvidencePolicy::Trusted {
            node: "a.example:50001".to_owned()
        });
        let two = params(electrum(&["a.example:50002", "b.example:50002"]), None);
        let policy = policy_in(&ctx, &two).unwrap();
        assert!(matches!(policy, SwapEvidencePolicy::TwoNodes { .. }));
        assert!(!crate::swap_evidence::single_host_relaxed(&ctx, "TST"));
        let strict = strict_ctx();
        let one_strict = policy_in(&strict, &one).unwrap();
        assert!(refused(&one_strict));
        assert!(!crate::swap_evidence::single_host_relaxed(&strict, "TST"));
        // a field naming the entry is the same policy and is not counted as relaxed
        let field = params(electrum(&["a.example:50002"]), Some("a.example:50002"));
        assert_eq!(policy_in(&ctx, &field).unwrap(), policy_in(&ctx, &one).unwrap());
    }

    /// CRD ch.51 R100 and the decisions of 2026-11-22: Electrum one host, two hosts, two ports of one host, the
    /// field set, a field outside the list, and the native mode.
    #[test]
    fn the_utxo_policy_per_mode_and_field() {
        // the switch off: one host stays Insufficient (the behavior before the switch)
        let strict = strict_ctx();
        let one = params(electrum(&["a.example:50002"]), None);
        assert_eq!(policy_in(&strict, &one).unwrap(), SwapEvidencePolicy::Insufficient {
            hosts: 1
        });
        assert!(refused(&policy_in(&strict, &one).unwrap()));
        let two = params(electrum(&["a.example:50002", "b.example:50002"]), None);
        assert!(matches!(policy_of(&two).unwrap(), SwapEvidencePolicy::TwoNodes { hosts } if hosts.len() == 2));
        let ports = params(electrum(&["a.example:50001", "A.example:50002"]), None);
        assert_eq!(policy_in(&strict, &ports).unwrap(), SwapEvidencePolicy::Insufficient {
            hosts: 1
        });
        let field = params(electrum(&["a.example:50002"]), Some("a.example:50002"));
        assert_eq!(policy_of(&field).unwrap(), SwapEvidencePolicy::Trusted {
            node: "a.example:50002".to_owned()
        });
        let outside = params(electrum(&["a.example:50002"]), Some("z.example"));
        match policy_of(&outside).unwrap_err() {
            UtxoCoinBuildError::SwapEvidenceNodeNotInList(e) => {
                assert_eq!((e.ticker.as_str(), e.node.as_str()), ("TST", "z.example"))
            },
            other => panic!("{other:?}"),
        }
        // the native mode is the operator's own daemon; a field naming something else is refused
        let native = params(json!({ "rpc": "Native" }), None);
        assert_eq!(policy_of(&native).unwrap(), SwapEvidencePolicy::OwnDaemon);
        let native_field = params(json!({ "rpc": "Native" }), Some("z.example:1"));
        assert!(matches!(
            policy_of(&native_field).unwrap_err(),
            UtxoCoinBuildError::SwapEvidenceNodeNotInList(_)
        ));
        // a field with a credential is named host[:port] only, also in the native mode
        let credential = params(
            json!({ "rpc": "Native" }),
            Some("http://user:secret@evil.example:1/v3/KEY?y=1"),
        );
        match policy_of(&credential).unwrap_err() {
            UtxoCoinBuildError::SwapEvidenceNodeNotInList(e) => {
                assert_eq!(e.node, "evil.example:1", "the node is not host[:port]");
                let text = e.to_string();
                assert!(!text.contains("secret"), "the text carries the userinfo");
                assert!(!text.contains("KEY"), "the text carries the path");
                assert!(!text.contains("y=1"), "the text carries the query");
            },
            _ => panic!("the error is not SwapEvidenceNodeNotInList"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ZIP 317 selection reaches the classification: the NU7 version 5 entry is selected whatever its
    /// `txfee` says, every other entry keeps its `txfee` class.
    #[test]
    fn test_classify_tx_fee_conf_zip317_selection() {
        use serde_json::json;
        let v5 = |branch: &str, txfee: serde_json::Value| json!({"overwintered": 1, "txversion": 5, "consensus_branch_id": branch, "txfee": txfee});
        assert_eq!(
            classify_tx_fee_conf(&v5("0x77190ad9", json!(70000))),
            TxFeeConfClass::Zip317(70000)
        );
        assert_eq!(
            classify_tx_fee_conf(&v5("77190ad9", json!(70000))),
            TxFeeConfClass::Zip317(70000)
        );
        assert_eq!(
            classify_tx_fee_conf(&v5("0x77190ad9", json!(0))),
            TxFeeConfClass::Zip317(1000)
        );
        // The NU8 id selects the rule as the NU7 id does, and a version 4 entry with it does not.
        assert_eq!(
            classify_tx_fee_conf(&v5("0x42e13092", json!(70000))),
            TxFeeConfClass::Zip317(70000)
        );
        assert_eq!(
            classify_tx_fee_conf(&json!({"overwintered": 1, "txversion": 5, "consensus_branch_id": "0x42e13092"})),
            TxFeeConfClass::Zip317(1000)
        );
        assert_eq!(
            classify_tx_fee_conf(&json!({"overwintered": 1, "txversion": 5, "consensus_branch_id": "0x77190ad9"})),
            TxFeeConfClass::Zip317(1000)
        );
        // A whole-kilobyte `txfee` keeps its value as the legacy rate.
        assert_eq!(
            classify_tx_fee_conf(
                &json!({"overwintered": 1, "txversion": 5, "consensus_branch_id": "0x77190ad9",
                                         "txfee": 300, "dingo_fee": true})
            ),
            TxFeeConfClass::Zip317(300)
        );
        // An unknown version 5 branch id falls back to per kilobyte.
        assert_eq!(
            classify_tx_fee_conf(&v5("0x12345678", json!(70000))),
            TxFeeConfClass::Fixed(70000)
        );
        // ZEC version 4, FLUX (Sapling id, version 4), ZER/BTCZ/KMD style entries.
        let v4 = |branch: &str, txfee: u64| json!({"overwintered": 1, "txversion": 4, "consensus_branch_id": branch, "txfee": txfee});
        assert_eq!(
            classify_tx_fee_conf(&v4("0x37a5165b", 70000)),
            TxFeeConfClass::Fixed(70000)
        );
        assert_eq!(
            classify_tx_fee_conf(&v4("0x76b809bb", 10000)),
            TxFeeConfClass::Fixed(10000)
        );
        assert_eq!(
            classify_tx_fee_conf(&v4("0x77190ad9", 10000)),
            TxFeeConfClass::Fixed(10000)
        );
        assert_eq!(
            classify_tx_fee_conf(&v4("0x42e13092", 10000)),
            TxFeeConfClass::Fixed(10000)
        );
        assert_eq!(
            classify_tx_fee_conf(&json!({"overwintered": 1, "txversion": 4, "txfee": 10000, "dingo_fee": true})),
            TxFeeConfClass::WholeKbFixed(10000)
        );
        assert_eq!(
            classify_tx_fee_conf(&json!({"txfee": 1000})),
            TxFeeConfClass::Fixed(1000)
        );
        // A non-overwintered entry with version 5 is unchanged.
        assert_eq!(
            classify_tx_fee_conf(&json!({"txversion": 5, "consensus_branch_id": "0x77190ad9", "txfee": 1000})),
            TxFeeConfClass::Fixed(1000)
        );
    }

    /// CRD ch.38 R38.6.6a: the classification table.
    #[test]
    fn test_classify_tx_fee_conf_r38_6_6a() {
        use serde_json::json;
        let cases = [
            (json!({}), TxFeeConfClass::Fixed(1000)),
            (json!({"txfee": "1000"}), TxFeeConfClass::Fixed(1000)),
            (json!({"txfee": -5}), TxFeeConfClass::Fixed(1000)),
            (json!({"txfee": 1000.5}), TxFeeConfClass::Fixed(1000)),
            (json!({"txfee": null, "dingo_fee": true}), TxFeeConfClass::Fixed(1000)),
            (json!({"dingo_fee": true}), TxFeeConfClass::Fixed(1000)),
            (json!({"txfee": 0}), TxFeeConfClass::Dynamic),
            (json!({"txfee": 0, "dingo_fee": true}), TxFeeConfClass::Dynamic),
            (
                json!({"txfee": 100_000_000, "dingo_fee": true}),
                TxFeeConfClass::WholeKbFixed(100_000_000),
            ),
            (
                json!({"txfee": 300_000, "dingo_fee": false}),
                TxFeeConfClass::Fixed(300_000),
            ),
            (json!({"txfee": 300_000}), TxFeeConfClass::Fixed(300_000)),
            (
                json!({"txfee": 300_000, "dingo_fee": "true"}),
                TxFeeConfClass::Fixed(300_000),
            ),
            (
                json!({"txfee": 300_000, "dingo_fee": 1}),
                TxFeeConfClass::Fixed(300_000),
            ),
        ];
        for (conf, expected) in cases {
            assert_eq!(classify_tx_fee_conf(&conf), expected, "{conf}");
        }
    }
}
