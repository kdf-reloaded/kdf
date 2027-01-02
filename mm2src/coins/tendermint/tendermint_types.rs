use super::htlc::HtlcType;
use super::rpc::*;
use crate::coin_protocol_capability::{append_capability_word, CAPABILITY_MAKER_LOCK_MULTIPLIED};
use crate::eth::SwapGasFeePolicy;
use crate::node_url::host_only;
use crate::{HistorySyncState, PrivKeyNotAllowed, PrivKeyPolicy, TransactionEnum, WithdrawFee};
use cosmrs::proto::cosmos::tx::v1beta1::TxRaw;
use cosmrs::proto::prost::{DecodeError, Message};
use cosmrs::tendermint::chain::Id as ChainId;
use cosmrs::{AccountId, Any, Denom, ErrorReport};
use crypto::{HDPathToCoin, Secp256k1Secret};
use derive_more::Display;
use futures::lock::Mutex as AsyncMutex;
use hex::FromHexError;
use kdf_crypto::sha256;
use kdf_walletconnect::Topic;
use keys::Public;
use mm2_core::mm_ctx::MmWeak;
use mm2_err_handle::prelude::*;
use parking_lot::Mutex as PaMutex;
use rpc::v1::types::Bytes as BytesJson;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::ops::Deref;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use bigdecimal::BigDecimal;

// ————————————————————————————————————————————————————————————————
// ABCI Constants
// ————————————————————————————————————————————————————————————————

pub(super) const ABCI_GET_LATEST_BLOCK_PATH: &str = "/cosmos.base.tendermint.v1beta1.Service/GetLatestBlock";
pub(super) const ABCI_GET_BLOCK_BY_HEIGHT_PATH: &str = "/cosmos.base.tendermint.v1beta1.Service/GetBlockByHeight";
pub(super) const ABCI_SIMULATE_TX_PATH: &str = "/cosmos.tx.v1beta1.Service/Simulate";
pub(super) const ABCI_QUERY_ACCOUNT_PATH: &str = "/cosmos.auth.v1beta1.Query/Account";
pub(super) const ABCI_QUERY_BALANCE_PATH: &str = "/cosmos.bank.v1beta1.Query/Balance";
pub(super) const ABCI_GET_TX_PATH: &str = "/cosmos.tx.v1beta1.Service/GetTx";

pub(crate) const MIN_TX_SATOSHIS: i64 = 1;

pub(super) const ABCI_REQUEST_HEIGHT: Option<cosmrs::tendermint::block::Height> = None;
pub(super) const ABCI_REQUEST_PROVE: bool = false;

/// 0.25 is a good average gas price on ATOM and IRIS.
pub(super) const DEFAULT_GAS_PRICE: f64 = 0.25;
pub(super) const TIMEOUT_HEIGHT_DELTA: u64 = 100;
pub const GAS_LIMIT_DEFAULT: u64 = 125_000;
/// Default gas limit of a delegation and of a reward claim: one and a half times [`GAS_LIMIT_DEFAULT`]
/// (CRD ch.18 R18.6B.3).
pub(super) const STAKING_GAS_LIMIT_DEFAULT: u64 = 187_500;
/// Default gas limit of an undelegation: twice [`GAS_LIMIT_DEFAULT`] (CRD ch.18 R18.6B.3).
pub(super) const UNDELEGATE_GAS_LIMIT_DEFAULT: u64 = 250_000;
pub const GAS_WANTED_BASE_VALUE: f64 = 50_000.;
/// The margin the fee computations apply to the simulated gas: the local-key path (`calculate_fee`) multiplies the
/// simulated gas by it for the fee amount, and the WalletConnect path (`wc_request_fee`) also for the gas limit.
pub(super) const FEE_GAS_MARGIN: f64 = 1.5;
pub(crate) const TX_DEFAULT_MEMO: &str = "";

// IRIS HTLC time-lock bounds (in blocks)
pub(super) const MAX_TIME_LOCK: i64 = 34560;
pub(super) const MIN_TIME_LOCK: i64 = 50;

pub(super) const ACCOUNT_SEQUENCE_ERR: &str = "account sequence mismatch";

// ————————————————————————————————————————————————————————————————
// Fee intent
// ————————————————————————————————————————————————————————————————

/// What a fee computation is for, which decides where the gas price and the gas limit come from (CRD ch.18
/// R18.6B.1 and R18.6B.3).
#[derive(Debug)]
pub(super) enum FeeIntent {
    /// A transaction the caller asked for (a withdraw, an IBC transfer, a delegation, an undelegation or a reward
    /// claim): the request's optional fee descriptor and the operation's default gas limit. The swap fee policy is
    /// never consulted.
    Request {
        fee: Option<WithdrawFee>,
        default_gas_limit: u64,
    },
    /// A swap transaction or a trade-fee simulation: no request descriptor, the price is selected by the coin's swap
    /// fee policy (CRD ch.18 R18.6B.4) and the gas limit is the swap default.
    Swap,
}

impl FeeIntent {
    pub(super) fn request(fee: Option<WithdrawFee>, default_gas_limit: u64) -> Self {
        FeeIntent::Request { fee, default_gas_limit }
    }
}

// ————————————————————————————————————————————————————————————————
// Key-pair wrapper
// ————————————————————————————————————————————————————————————————

pub struct TendermintKeyPair {
    pub(super) private_key_secret: Secp256k1Secret,
    pub(super) public_key: Public,
}

impl TendermintKeyPair {
    pub fn new(private_key_secret: Secp256k1Secret, public_key: Public) -> Self {
        Self {
            private_key_secret,
            public_key,
        }
    }
}

pub(super) type TendermintPrivKeyPolicy = PrivKeyPolicy<TendermintKeyPair>;

// ————————————————————————————————————————————————————————————————
// RPC node descriptor
// ————————————————————————————————————————————————————————————————

#[derive(Clone, Deserialize)]
pub struct RpcNode {
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) komodo_proxy: bool,
}

/// The debug form names the node by its host-only form (CRD ch.36 R36.5A.2).
impl fmt::Debug for RpcNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RpcNode")
            .field("url", &host_only(&self.url))
            .field("komodo_proxy", &self.komodo_proxy)
            .finish()
    }
}

impl RpcNode {
    /// The configured URL of the node. It may carry a credential: name it host-only in any text.
    pub fn url(&self) -> &str { &self.url }

    #[cfg(test)]
    pub fn for_test(url: &str) -> Self {
        Self {
            url: url.to_string(),
            komodo_proxy: false,
        }
    }
}

// ————————————————————————————————————————————————————————————————
// Protocol / configuration types
// ————————————————————————————————————————————————————————————————

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TendermintFeeDetails {
    pub coin: String,
    pub amount: BigDecimal,
    #[serde(skip)]
    pub uamount: u64,
    pub gas_limit: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TendermintProtocolInfo {
    pub decimals: u8,
    pub(crate) denom: Denom,
    pub account_prefix: String,
    pub chain_id: ChainId,
    pub(super) gas_price: Option<f64>,
    /// The chain's published gas prices in base denom per gas unit, in the fixed order low, average, high
    /// (CRD ch.36 R36.3.5). `null` and an absent member are the same: every named level then selects the default
    /// gas price. The figures are checked when the platform coin is built (CRD ch.36 T36.17) and held for the
    /// coin's lifetime. A token has no such member (R36.3.6); it is priced from its platform coin's.
    #[serde(default)]
    pub(super) priority_gas_prices: Option<[f64; 3]>,
    /// Configured destination bech32 account-prefix (HRP) -> integer ICS-20
    /// channel number map (R36.3.1). Seeds `ibc_channel_for_prefix`; defaults to
    /// empty when the coin config omits it.
    #[serde(default)]
    pub(super) ibc_channels: HashMap<String, u64>,
}

impl TendermintProtocolInfo {
    /// Resolve the configured outbound ICS-20 channel id (`channel-N`) toward a
    /// destination chain identified by its bech32 account-prefix (HRP), if one is
    /// configured in `ibc_channels` (R36.3.1 / ch.18 §18.4). Returns `None` when
    /// no channel is configured for the prefix.
    #[allow(dead_code)]
    pub(crate) fn ibc_channel_for_prefix(&self, dest_prefix: &str) -> Option<String> {
        self.ibc_channels
            .get(dest_prefix)
            .map(|channel| format!("channel-{channel}"))
    }
}

#[derive(Clone)]
pub struct ActivatedTokenInfo {
    pub(crate) decimals: u8,
    pub ticker: String,
    pub(crate) denom: Denom,
}

pub struct TendermintConf {
    pub(super) avg_blocktime: u8,
    pub(super) derivation_path: Option<HDPathToCoin>,
}

impl TendermintConf {
    pub fn try_from_json(ticker: &str, conf: &Json) -> MmResult<Self, TendermintInitError> {
        let avg_blocktime = conf.get("avg_blocktime").or_mm_err(|| TendermintInitError {
            ticker: ticker.to_string(),
            kind: TendermintInitErrorKind::AvgBlockTimeMissing,
        })?;

        let avg_blocktime = avg_blocktime.as_i64().or_mm_err(|| TendermintInitError {
            ticker: ticker.to_string(),
            kind: TendermintInitErrorKind::AvgBlockTimeInvalid,
        })?;

        let avg_blocktime = u8::try_from(avg_blocktime).map_to_mm(|_| TendermintInitError {
            ticker: ticker.to_string(),
            kind: TendermintInitErrorKind::AvgBlockTimeInvalid,
        })?;

        // CRD ch.18 R18.11.1: the block count of a lock is the lock duration divided by `avg_blocktime`.
        if avg_blocktime == 0 {
            return MmError::err(TendermintInitError {
                ticker: ticker.to_string(),
                kind: TendermintInitErrorKind::AvgBlockTimeZero,
            });
        }

        let derivation_path =
            serde_json::from_value(conf["derivation_path"].clone()).map_to_mm(|e| TendermintInitError {
                ticker: ticker.to_string(),
                kind: TendermintInitErrorKind::ErrorDeserializingDerivationPath(e.to_string()),
            })?;

        Ok(TendermintConf {
            avg_blocktime,
            derivation_path,
        })
    }
}

// ————————————————————————————————————————————————————————————————
// Activation policy (key dispatch)
// ————————————————————————————————————————————————————————————————

pub enum TendermintActivationPolicy {
    PrivateKey(PrivKeyPolicy<TendermintKeyPair>),
    /// A coin activated by a public key (CRD ch.36 R36.14.16 -- R36.14.18): watch-only, it holds no private key.
    /// `is_ledger_connection` is the Ledger flag of R36.14.18.
    PublicKey {
        public_key: cosmrs::tendermint::PublicKey,
        is_ledger_connection: bool,
    },
    /// A coin activated with a WalletConnect session (CRD ch.36 R36.14.13 -- R36.14.15): the node holds no private
    /// key and the paired wallet signs every transaction. `session_topic` names the session the activation read
    /// the key from, `public_key` is the wallet's account key and `is_ledger_connection` is the Ledger flag of
    /// R36.14.18, which selects the wallet method (R36.14.15).
    WalletConnect {
        session_topic: Topic,
        public_key: cosmrs::tendermint::PublicKey,
        is_ledger_connection: bool,
    },
}

impl TendermintActivationPolicy {
    pub fn with_private_key_policy(private_key_policy: PrivKeyPolicy<TendermintKeyPair>) -> Self {
        Self::PrivateKey(private_key_policy)
    }

    /// The policy of a watch-only coin (CRD ch.36 R36.14.16).
    pub fn with_public_key(public_key: cosmrs::tendermint::PublicKey, is_ledger_connection: bool) -> Self {
        Self::PublicKey {
            public_key,
            is_ledger_connection,
        }
    }

    /// The policy of a coin signed by a WalletConnect wallet (CRD ch.36 R36.14.14, R36.14.15).
    pub fn with_wallet_connect(
        session_topic: Topic,
        public_key: cosmrs::tendermint::PublicKey,
        is_ledger_connection: bool,
    ) -> Self {
        Self::WalletConnect {
            session_topic,
            public_key,
            is_ledger_connection,
        }
    }

    pub(super) fn generate_account_id(&self, account_prefix: &str) -> Result<AccountId, ErrorReport> {
        match self {
            Self::PrivateKey(priv_key_policy) => {
                let pk = priv_key_policy.key_pair().ok_or_else(|| {
                    ErrorReport::new(io::Error::new(io::ErrorKind::NotFound, "Activated key not found"))
                })?;
                account_id_from_privkey(pk.private_key_secret.as_slice(), account_prefix)
                    .map_err(|e| ErrorReport::new(io::Error::new(io::ErrorKind::InvalidData, e.to_string())))
            },
            Self::PublicKey { public_key, .. } | Self::WalletConnect { public_key, .. } => {
                account_id_from_public_key(public_key, account_prefix)
            },
        }
    }

    pub(super) fn public_key(&self) -> Result<cosmrs::tendermint::PublicKey, io::Error> {
        match self {
            Self::PrivateKey(private_key_policy) => match private_key_policy {
                PrivKeyPolicy::KeyPair(pair) => cosmrs::tendermint::PublicKey::from_raw_secp256k1(&*pair.public_key)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Couldn't generate public key")),
                PrivKeyPolicy::HDWallet { activated_key, .. } => {
                    cosmrs::tendermint::PublicKey::from_raw_secp256k1(&*activated_key.public_key)
                        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Couldn't generate public key"))
                },
                PrivKeyPolicy::Trezor => Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "Trezor is not supported yet!",
                )),
            },
            Self::PublicKey { public_key, .. } | Self::WalletConnect { public_key, .. } => Ok(*public_key),
        }
    }

    /// The key this node signs with. Refused for a hardware policy, with [`PrivKeyNotAllowed::WatchOnlyCoin`] for a
    /// coin activated by a public key and with [`PrivKeyNotAllowed::WalletConnectCoin`] for a coin signed by a
    /// WalletConnect wallet: every path that would sign with a node-held key goes through this and so fails for such
    /// a coin (CRD ch.36 R36.14.17, R36.14.15).
    pub(crate) fn activated_key_or_err(&self) -> Result<&Secp256k1Secret, MmError<PrivKeyNotAllowed>> {
        match self {
            Self::PrivateKey(private_key) => Ok(private_key.key_pair_or_err()?.private_key_secret.as_ref()),
            Self::PublicKey { .. } => MmError::err(PrivKeyNotAllowed::WatchOnlyCoin),
            Self::WalletConnect { .. } => MmError::err(PrivKeyNotAllowed::WalletConnectCoin),
        }
    }

    pub(crate) fn activated_key(&self) -> Option<Secp256k1Secret> {
        match self {
            Self::PrivateKey(private_key) => Some(*private_key.key_pair()?.private_key_secret.as_ref()),
            Self::PublicKey { .. } | Self::WalletConnect { .. } => None,
        }
    }

    /// `Some(is_ledger_connection)` for a coin activated by a public key, `None` for a coin with a private key
    /// policy.
    pub(crate) fn watch_only_ledger_flag(&self) -> Option<bool> {
        match self {
            Self::PrivateKey(_) | Self::WalletConnect { .. } => None,
            Self::PublicKey {
                is_ledger_connection, ..
            } => Some(*is_ledger_connection),
        }
    }

    /// `Some(is_ledger_connection)` for a coin without a private key that carries the Ledger flag of R36.14.18: a
    /// coin activated by a public key and a coin signed by a WalletConnect wallet. `None` for a coin with a private
    /// key policy.
    pub(crate) fn ledger_flag(&self) -> Option<bool> {
        match self {
            Self::PrivateKey(_) => None,
            Self::PublicKey {
                is_ledger_connection, ..
            }
            | Self::WalletConnect {
                is_ledger_connection, ..
            } => Some(*is_ledger_connection),
        }
    }

    /// The session topic and the Ledger flag of a coin signed by a WalletConnect wallet (CRD ch.36 R36.14.15),
    /// `None` for every other policy.
    pub(crate) fn wallet_connect_session(&self) -> Option<(&Topic, bool)> {
        match self {
            Self::WalletConnect {
                session_topic,
                is_ledger_connection,
                ..
            } => Some((session_topic, *is_ledger_connection)),
            Self::PrivateKey(_) | Self::PublicKey { .. } => None,
        }
    }

    /// Whether the policy holds a private key this node signs with. A policy without one (the hardware-wallet
    /// policy, the public-key policy) cannot sign the HTLC transactions of a swap, so the coin is wallet-only (see
    /// [`tendermint_wallet_only`]).
    pub(crate) fn has_local_key(&self) -> bool { self.activated_key_or_err().is_ok() }
}

// ————————————————————————————————————————————————————————————————
// RPC client wrapper
// ————————————————————————————————————————————————————————————————

pub(super) struct TendermintRpcClient(pub(super) AsyncMutex<TendermintRpcClientImpl>);

pub(super) struct TendermintRpcClientImpl {
    pub(super) rpc_clients: Vec<HttpClient>,
}

// ————————————————————————————————————————————————————————————————
// Core coin struct
// ————————————————————————————————————————————————————————————————

pub struct TendermintCoinImpl {
    pub(super) ticker: String,
    pub(super) avg_blocktime: u8,
    pub account_id: AccountId,
    pub activation_policy: TendermintActivationPolicy,
    pub tokens_info: PaMutex<HashMap<String, ActivatedTokenInfo>>,
    pub(crate) history_sync_state: Mutex<HistorySyncState>,
    pub(super) client: TendermintRpcClient,
    pub ctx: MmWeak,
    pub(crate) protocol_info: TendermintProtocolInfo,
    /// Whether activation should report balances in its result. Captured at
    /// activation time because the platform-with-tokens framework builds the
    /// activation result from `&self` without access to the original request.
    pub(super) get_balances: bool,
    /// The per-coin swap fee policy (CRD ch.35 R35.6.8); `Legacy` until set. It selects the gas price of swap
    /// transactions and trade-fee simulations only (CRD ch.18 R18.6B.4).
    pub(super) swap_gas_fee_policy: Mutex<SwapGasFeePolicy>,
    /// The swap-evidence policy fixed at activation (CRD ch.51 R100): over the RPC node URLs. Set by the activation
    /// after the build; `NotAdopted` until then.
    pub(super) swap_evidence: Mutex<crate::SwapEvidencePolicy>,
}

#[derive(Clone)]
pub struct TendermintCoin(pub(super) Arc<TendermintCoinImpl>);

impl TendermintCoinImpl {
    /// Assemble the inner coin implementation from already-resolved activation
    /// inputs. Sets history syncing to `NotEnabled` and starts with no
    /// activated tokens; tokens are registered later via
    /// [`TendermintCoin::add_activated_token_info`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        ticker: String,
        conf: TendermintConf,
        protocol_info: TendermintProtocolInfo,
        account_id: AccountId,
        activation_policy: TendermintActivationPolicy,
        rpc_clients: Vec<HttpClient>,
        ctx: MmWeak,
        get_balances: bool,
    ) -> Self {
        TendermintCoinImpl {
            ticker,
            avg_blocktime: conf.avg_blocktime,
            account_id,
            activation_policy,
            tokens_info: PaMutex::new(HashMap::new()),
            history_sync_state: Mutex::new(HistorySyncState::NotEnabled),
            client: TendermintRpcClient(AsyncMutex::new(TendermintRpcClientImpl { rpc_clients })),
            ctx,
            protocol_info,
            get_balances,
            swap_gas_fee_policy: Mutex::new(SwapGasFeePolicy::default()),
            swap_evidence: Mutex::new(crate::SwapEvidencePolicy::NotAdopted),
        }
    }
}

impl From<TendermintCoinImpl> for TendermintCoin {
    fn from(coin_impl: TendermintCoinImpl) -> Self { TendermintCoin(Arc::new(coin_impl)) }
}

impl std::fmt::Debug for TendermintCoin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "TendermintCoin({})", self.ticker) }
}

impl Deref for TendermintCoin {
    type Target = TendermintCoinImpl;
    fn deref(&self) -> &Self::Target { &self.0 }
}

// ————————————————————————————————————————————————————————————————
// CosmosTransaction (TransactionEnum variant)
// ————————————————————————————————————————————————————————————————

#[derive(Clone, Debug, PartialEq)]
pub struct CosmosTransaction {
    pub data: TxRaw,
    /// Set on the placeholder that stands for a refund the chain made by itself (CRD ch.18 D18.11.3 option (b)):
    /// the HTLC id and the closing height. `None` for every transaction that was signed and sent.
    pub chain_refund: Option<crate::ChainRefund>,
    /// Set on the stand-in for a claim of an HTLC that the node could not find: the transaction carries the secret that
    /// the module's record of the claimed HTLC holds (CRD ch.18, status note of 2026-12-29 after D18.11.3, item 2).
    /// The bytes are a claim message with that secret and were never sent; its identifier is the empty placeholder.
    pub claim_from_record: bool,
}

impl CosmosTransaction {
    /// The placeholder transaction that stands for a refund the chain made by itself (CRD ch.18 D18.11.3 option (b)):
    /// no transaction bytes, and the HTLC id and the closing height of the refund.
    pub fn refund_by_chain(refund: crate::ChainRefund) -> Self {
        CosmosTransaction {
            data: TxRaw::default(),
            chain_refund: Some(refund),
            claim_from_record: false,
        }
    }
}

impl CosmosTransaction {
    /// The stand-in for the claim of an HTLC that the node could not find (CRD ch.18, status note of 2026-12-29 after
    /// D18.11.3, item 2): an unsigned transaction with the given body and authorization bytes, which was never sent.
    pub fn claim_from_record(body_bytes: Vec<u8>, auth_info_bytes: Vec<u8>) -> Self {
        CosmosTransaction {
            data: TxRaw {
                body_bytes,
                auth_info_bytes,
                signatures: vec![],
            },
            chain_refund: None,
            claim_from_record: true,
        }
    }

    /// The hash of the empty placeholder: the SHA-256 of the empty byte string (CRD ch.18, correction note after
    /// R18.11.69).
    pub fn placeholder_hash(&self) -> BytesJson { sha256(&[]).to_vec().into() }
}

impl crate::Transaction for CosmosTransaction {
    fn tx_hex(&self) -> Vec<u8> { self.data.encode_to_vec() }

    fn tx_hash(&self) -> BytesJson {
        let bytes = self.data.encode_to_vec();
        let hash = sha256(&bytes);
        hash.to_vec().into()
    }
}

impl From<cosmrs::tx::Raw> for CosmosTransaction {
    fn from(raw: cosmrs::tx::Raw) -> Self {
        CosmosTransaction {
            data: raw.into(),
            chain_refund: None,
            claim_from_record: false,
        }
    }
}

// ————————————————————————————————————————————————————————————————
// Error types
// ————————————————————————————————————————————————————————————————

#[derive(Debug, Clone)]
pub struct TendermintInitError {
    pub ticker: String,
    pub kind: TendermintInitErrorKind,
}

#[derive(Display, Debug, Clone)]
pub enum TendermintInitErrorKind {
    Internal(String),
    InvalidPrivKey(String),
    CouldNotGenerateAccountId(String),
    EmptyRpcUrls,
    #[display(fmt = "Tendermint `decimals` must be 18 or lower, got {}", _0)]
    DecimalsAboveMaximum(u8),
    RpcClientInitError(String),
    AvgBlockTimeMissing,
    AvgBlockTimeInvalid,
    #[display(fmt = "Tendermint `avg_blocktime` must be at least 1 second, got 0")]
    AvgBlockTimeZero,
    ErrorDeserializingDerivationPath(String),
    /// The WalletConnect activation could not read the session, or the key and account it holds, for the coin's chain
    /// (CRD ch.36 R36.14.14, D36.16 (b)); the text names the failed step.
    #[display(fmt = "WalletConnect activation failed: {}", _0)]
    WalletConnect(String),
    /// The activation under an HD login needs the coin's `derivation_path` (CRD ch.36 R36.1.4 step 3).
    #[display(fmt = "The coin configuration has no `derivation_path`, which an HD activation needs")]
    DerivationPathMissing,
    #[display(fmt = "Could not derive the key of the activated address: {}", _0)]
    HdDerivationFailed(String),
    /// A figure of `priority_gas_prices` is zero, negative or not finite (CRD ch.36 R36.3.5 divergence note,
    /// T36.17): it would make the fee of CRD ch.18 §18.6B zero or undefined.
    #[display(
        fmt = "Tendermint `priority_gas_prices` must hold positive finite numbers, got {:?}",
        _0
    )]
    PriorityGasPriceNotPositive([f64; 3]),
    /// The request asks for a hardware key policy, which no Tendermint signing path serves yet (CRD ch.36 §36.7,
    /// status note of 2026-11-15).
    #[display(
        fmt = "the hardware key policy {} is not supported for Tendermint coins in this version; activate with the local key",
        policy
    )]
    HardwarePolicyNotSupported {
        policy: String,
    },
}

impl std::fmt::Display for TendermintInitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TendermintInitError({}): {}", self.ticker, self.kind)
    }
}

#[derive(Display, Debug)]
pub enum TendermintCoinRpcError {
    #[display(fmt = "Prost decode error: {}", _0)]
    Prost(String),
    #[display(fmt = "RPC client error: {}", _0)]
    RpcClientError(String),
    #[display(fmt = "Invalid response: {}", _0)]
    InvalidResponse(String),
    #[display(fmt = "Internal error: {}", _0)]
    InternalError(String),
    #[display(fmt = "Account type '{}' is not supported for HTLCs", prefix)]
    UnexpectedAccountType { prefix: String },
    #[display(fmt = "Performance fee is too low")]
    PerformanceFeeIsTooLow,
    /// The node answered the HTLC query with a failure other than "not found" (CRD ch.18, status note of 2027-01-01
    /// after D18.11.11, item 2). The text names the coin, the code and the codespace; it carries neither a node address
    /// nor the answer's log.
    #[display(
        fmt = "The node of {} answered the HTLC query with the error code {} of the codespace '{}'",
        coin,
        code,
        codespace
    )]
    HtlcQueryFailed { coin: String, code: u32, codespace: String },
}

impl From<DecodeError> for TendermintCoinRpcError {
    fn from(e: DecodeError) -> Self { TendermintCoinRpcError::Prost(e.to_string()) }
}

impl From<tendermint_rpc::Error> for TendermintCoinRpcError {
    fn from(e: tendermint_rpc::Error) -> Self { TendermintCoinRpcError::RpcClientError(e.to_string()) }
}

#[cfg(target_arch = "wasm32")]
impl From<crate::tendermint::rpc::PerformError> for TendermintCoinRpcError {
    fn from(e: crate::tendermint::rpc::PerformError) -> Self { TendermintCoinRpcError::RpcClientError(e.to_string()) }
}

impl From<TendermintCoinRpcError> for crate::WithdrawError {
    fn from(e: TendermintCoinRpcError) -> Self { crate::WithdrawError::Transport(e.to_string()) }
}

impl From<TendermintCoinRpcError> for crate::BalanceError {
    fn from(e: TendermintCoinRpcError) -> Self { crate::BalanceError::Transport(e.to_string()) }
}

impl From<TendermintCoinRpcError> for crate::RawTransactionError {
    fn from(e: TendermintCoinRpcError) -> Self { crate::RawTransactionError::Transport(e.to_string()) }
}

#[derive(Display, Debug)]
pub(super) enum SearchForSwapTxSpendErr {
    #[display(fmt = "{}", _0)]
    Cosmrs(ErrorReport),
    #[display(fmt = "{}", _0)]
    Rpc(TendermintCoinRpcError),
    TxMessagesEmpty,
    ClaimHtlcTxNotFound,
    #[display(fmt = "Unexpected HTLC state: {}", _0)]
    UnexpectedHtlcState(i32),
    #[display(fmt = "Account type '{}' is not supported for HTLCs", prefix)]
    UnexpectedAccountType {
        prefix: String,
    },
    #[display(fmt = "{}", _0)]
    Proto(DecodeError),
}

impl From<ErrorReport> for SearchForSwapTxSpendErr {
    fn from(e: ErrorReport) -> Self { SearchForSwapTxSpendErr::Cosmrs(e) }
}

impl From<TendermintCoinRpcError> for SearchForSwapTxSpendErr {
    fn from(e: TendermintCoinRpcError) -> Self { SearchForSwapTxSpendErr::Rpc(e) }
}

impl From<DecodeError> for SearchForSwapTxSpendErr {
    fn from(e: DecodeError) -> Self { SearchForSwapTxSpendErr::Proto(e) }
}

#[derive(Display, Debug)]
pub enum AccountIdFromPubkeyHexErr {
    InvalidHexString(FromHexError),
    CouldNotCreateAccountId(ErrorReport),
}

impl From<FromHexError> for AccountIdFromPubkeyHexErr {
    fn from(err: FromHexError) -> Self { AccountIdFromPubkeyHexErr::InvalidHexString(err) }
}

impl From<ErrorReport> for AccountIdFromPubkeyHexErr {
    fn from(err: ErrorReport) -> Self { AccountIdFromPubkeyHexErr::CouldNotCreateAccountId(err) }
}

/// Error type for HTLC message construction.
#[derive(Display, Debug)]
pub(super) enum HtlcMsgError {
    #[display(fmt = "Not supported: {}", _0)]
    NotSupported(String),
    #[display(fmt = "Invalid input: {}", _0)]
    InvalidInput(String),
}

/// The `internal_id` of an unsigned result (CRD ch.36 R36.14.29): constant, because an unsigned transaction has no
/// hash. For the platform coin it is the SHA-256 digest of the empty byte string, for a token the SHA-256 digest of
/// the 32 bytes of its token id. It identifies no transaction.
pub(super) fn unsigned_internal_id(token_id: Option<&[u8]>) -> BytesJson {
    sha256(token_id.unwrap_or_default()).as_slice().to_vec().into()
}

/// Why the unsigned document of a watch-only coin could not be built (CRD ch.36 R36.14.17, R36.14.18).
#[derive(Display, Debug)]
pub(super) enum UnsignedTxError {
    #[display(fmt = "The coin holds a signing key; no unsigned document is built")]
    NotWatchOnly,
    #[display(fmt = "Account query failed: {}", _0)]
    Rpc(String),
    #[display(fmt = "Could not encode the unsigned document: {}", _0)]
    Encode(String),
    /// The Amino form (the Ledger flag) exists for the bank send only (R36.14.18 item 3).
    #[display(fmt = "The Amino form is not available for the message {}", _0)]
    AminoUnsupported(String),
}

// ————————————————————————————————————————————————————————————————
// Free functions
// ————————————————————————————————————————————————————————————————

/// Whether a Tendermint coin or token is wallet-only (CRD ch.18 R18.11.23 and R18.11.23a, ch.36 R36.1.2).
///
/// It is while swaps are switched off in this build, while the coins-file entry says so, and always when:
/// - the chain's account prefix selects no HTLC dialect (only `iaa` and `nuc` have one): such a coin is refused at
///   order time and not at payment time. A token passes its platform coin's prefix;
/// - the activation policy holds no local private key (`has_local_key` is `false`: a public-key coin, a
///   WalletConnect coin, a hardware policy). Such a coin cannot sign an HTLC transaction, and the legacy swap path
///   would otherwise announce this node's own key as the coin's HTLC public key. A token passes its platform
///   coin's policy;
/// - the token is a custom one, activated from an inline `protocol` and absent from the coins file, as a custom
///   EVM token is (`custom_token`; a platform coin passes `false`).
pub(super) fn tendermint_wallet_only(
    swaps_available: bool,
    account_prefix: &str,
    config_wallet_only: bool,
    has_local_key: bool,
    custom_token: bool,
) -> bool {
    !swaps_available
        || HtlcType::from_str(account_prefix).is_err()
        || config_wallet_only
        || !has_local_key
        || custom_token
}

/// Whether a Tendermint coin accepts the protocol information of a counterparty's order (CRD ch.18 R18.11.80).
///
/// While swaps are switched on in this build, every value is accepted, absent, empty or of any content, as the
/// reference does (R18.11.30); the capability word is read only for the choice of the maker lock (R18.11.81). While
/// swaps are switched off, every match is declined, whatever the value is.
pub(super) fn tendermint_protocol_info_supported(swaps_available: bool) -> bool { swaps_available }

/// The protocol information of a Tendermint coin and of a token through its platform coin (CRD ch.18 R18.11.79): one
/// MessagePack nil as the empty first value (D18.11.4 option (a)), then the capability word that declares
/// `maker_lock_multiplied`. The same bytes go into every message and both roles.
pub(super) fn tendermint_protocol_info() -> Vec<u8> {
    const MSGPACK_NIL: u8 = 0xc0;
    append_capability_word(vec![MSGPACK_NIL], &[CAPABILITY_MAKER_LOCK_MULTIPLIED])
}

pub(crate) fn account_id_from_privkey(priv_key: &[u8], prefix: &str) -> MmResult<AccountId, TendermintInitErrorKind> {
    let signing_key = cosmrs::crypto::secp256k1::SigningKey::from_slice(priv_key)
        .map_to_mm(|e| TendermintInitErrorKind::InvalidPrivKey(e.to_string()))?;

    signing_key
        .public_key()
        .account_id(prefix)
        .map_to_mm(|e| TendermintInitErrorKind::CouldNotGenerateAccountId(e.to_string()))
}

/// The bech32 account of a public key under `prefix`, by the public Cosmos SDK address rule of the key's type:
/// `RIPEMD160(SHA256(key))` for a secp256k1 key and the first 20 bytes of `SHA256(key)` for an ed25519 key
/// (CRD ch.36 R36.14.16, D36.17 (c)).
pub(crate) fn account_id_from_public_key(
    public_key: &cosmrs::tendermint::PublicKey,
    prefix: &str,
) -> Result<AccountId, ErrorReport> {
    let id = cosmrs::tendermint::account::Id::from(*public_key);
    AccountId::new(prefix, id.as_bytes())
}

fn account_id_from_raw_pubkey(prefix: &str, pubkey: &[u8]) -> Result<AccountId, ErrorReport> {
    let tendermint_pk = cosmrs::tendermint::PublicKey::from_raw_secp256k1(pubkey).ok_or_else(|| {
        ErrorReport::new(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid secp256k1 pubkey bytes",
        ))
    })?;
    let cosmrs_pk = cosmrs::crypto::PublicKey::from(tendermint_pk);
    cosmrs_pk.account_id(prefix)
}

pub fn account_id_from_pubkey_hex(prefix: &str, pubkey: &str) -> Result<AccountId, AccountIdFromPubkeyHexErr> {
    let pubkey_bytes = hex::decode(pubkey)?;
    Ok(account_id_from_raw_pubkey(prefix, &pubkey_bytes)?)
}

pub(super) fn parse_expected_sequence_number(e: &str) -> MmResult<u64, TendermintCoinRpcError> {
    // Parse "expected N" from the error message without regex.
    if let Some(idx) = e.find("expected ") {
        let rest = &e[idx + "expected ".len()..];
        let num_str: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !num_str.is_empty() {
            let account_sequence = u64::from_str_radix(&num_str, 10)
                .map_to_mm(|e| TendermintCoinRpcError::InternalError(e.to_string()))?;
            return Ok(account_sequence);
        }
    }

    MmError::err(TendermintCoinRpcError::InternalError(format!(
        "Could not parse the expected sequence number from: '{e}'"
    )))
}
