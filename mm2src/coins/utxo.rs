/******************************************************************************
 * Copyright © 2014-2019 The SuperNET Developers.                             *
 *                                                                            *
 * See the AUTHORS, DEVELOPER-AGREEMENT and LICENSE files at                  *
 * the top-level directory of this distribution for the individual copyright  *
 * holder information and the developer policies on copyright and licensing.  *
 *                                                                            *
 * Unless otherwise agreed in a custom licensing agreement, no part of the    *
 * SuperNET software, including this file may be copied, modified, propagated *
 * or distributed except according to the terms contained in the LICENSE file *
 *                                                                            *
 * Removal or modification of this copyright notice is prohibited.            *
 *                                                                            *
 ******************************************************************************/
//
//  utxo.rs
//  marketmaker
//
//  Copyright © 2017-2019 SuperNET. All rights reserved.
//

pub mod bch;
pub mod bch_and_slp_tx_history;
mod bchd_grpc;
#[path = "utxo/chain_room.rs"] pub mod chain_room;
#[path = "utxo/claim_fee_raise.rs"] pub mod claim_fee_raise;
#[allow(clippy::all, dead_code)]
#[rustfmt::skip]
#[path = "utxo/pb.rs"]
mod bchd_pb;
pub mod header_layout_fallback;
mod header_time_only;
pub mod min_fee_retry;
pub(crate) mod payment_dead;
pub mod qtum;
pub mod rpc_clients;
pub mod slp;
#[path = "utxo/spent_record_registry.rs"]
pub(crate) mod spent_record_registry;
pub mod swap_proto_v2_scripts;
pub mod utxo_block_header_storage;
pub mod utxo_builder;
pub mod utxo_common;
pub mod utxo_standard;
pub mod utxo_standard_swap_v2;
pub mod utxo_withdraw;
pub mod wc_integration;
pub(crate) mod withdraw_expiry;
pub mod zip317;

use async_trait::async_trait;
use bigdecimal::BigDecimal;
#[cfg(not(target_arch = "wasm32"))]
use bitcoin::network::constants::Network as BitcoinNetwork;
pub use chain::Transaction as UtxoTx;
use chain::{HeaderLayout, OutPoint, TransactionOutput, TxHashAlgo};
#[cfg(not(target_arch = "wasm32"))]
use common::first_char_to_upper;
use common::jsonrpc_client::JsonRpcError;
use common::now_ms;
use crypto::privkey::key_pair_from_secret;
use crypto::trezor::utxo::TrezorUtxoCoin;
use crypto::trezor::{OperationFailure, TrezorError, TrezorPinMatrix3x3Response, TrezorProcessingError,
                     TrezorRequestProcessor};
use crypto::{derive_secp256k1_secret, Bip32DerPathOps, Bip32Error, Bip44Chain, Bip44DerPathError, ChildNumber,
             DerivationPath, HDPathToAccount, HDPathToCoin, HardwareWalletArc, HwError, HwProcessingError,
             Secp256k1ExtendedPublicKey, TrezorConnectProcessor};
use derive_more::Display;
#[cfg(not(target_arch = "wasm32"))] use dirs::home_dir;
use futures::channel::mpsc;
use futures::compat::Future01CompatExt;
use futures::lock::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard};
use futures01::Future;
use header_layout_fallback::{HeaderKeyValue, HeaderReadPolicy};
pub use kdf_crypto::{dhash160, sha256, ChecksumType};
use keys::bytes::Bytes;
pub use keys::{Address, AddressFormat as UtxoAddressFormat, AddressHashEnum, KeyPair, Private, Public, Secret,
               Type as ScriptType};
#[cfg(not(target_arch = "wasm32"))]
use lightning_invoice::Currency as LightningCurrency;
use min_fee_retry::{send_with_min_fee_retry, BuildFailure, BuiltSend, InputCheck, SendRate};
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use mm2_metrics::MetricsArc;
#[cfg(test)] use mocktopus::macros::*;
use num_traits::ToPrimitive;
use primitives::hash::{H256, H264};
use rpc::v1::types::{Bytes as BytesJson, Transaction as RpcTransaction, H256 as H256Json};
use script::{Builder, Opcode, Script, SignatureVersion, TransactionInputSigner};
use serde_json::{self as json, Value as Json};
use serialization::{serialize, serialize_with_flags, SERIALIZE_TRANSACTION_WITNESS};
use spv_validation::helpers_validation::SPVError;
use std::array::TryFromSliceError;
use std::collections::{HashMap, HashSet};
use std::convert::TryInto;
use std::hash::Hash;
use std::num::NonZeroU64;
use std::ops::Deref;
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use utxo_builder::{UnrecognisedEnumPolicy, UtxoConfBuilder};
use utxo_common::{big_decimal_from_sat, UtxoTxBuilder};
use utxo_signer::sign_params::{SendingOutputInfo, SpendingInputInfo, UtxoSignTxParamsBuilder};
use utxo_signer::with_key_pair::sign_tx_with_p2pk;
use utxo_signer::with_trezor::TrezorTxSigner;
use utxo_signer::{refuse_sighash_suffix_for_hardware_wallet, refuse_transaction_version_for_hardware_wallet,
                  TxProvider, TxProviderError, UtxoSignTxError, UtxoSignTxResult};

use self::rpc_clients::{electrum_script_hash, ElectrumClient, ElectrumOwner, ElectrumRpcRequest, EstimateFeeMethod,
                        EstimateFeeMode, NativeClient, UnspentConfirmation, UnspentInfo, UnspentMap,
                        UtxoRpcClientEnum, UtxoRpcError, UtxoRpcFut, UtxoRpcResult};
use super::{big_decimal_from_sat_unsigned, BalanceError, BalanceFut, BalanceResult, CoinBalance, CoinsContext,
            DerivationMethod, FeeApproxStage, FoundSwapTxSpend, HistorySyncState, KmdRewardsDetails, MarketCoinOps,
            MmCoin, NumConversError, NumConversResult, PrivKeyActivationPolicy, PrivKeyNotAllowed, PrivKeyPolicy,
            RawTransactionFut, RawTransactionRequest, RawTransactionResult, RpcTransportEventHandler,
            RpcTransportEventHandlerShared, TradeFee, TradePreimageError, TradePreimageFut, TradePreimageResult,
            Transaction, TransactionDetails, TransactionEnum, UnexpectedDerivationMethod, WithdrawError,
            WithdrawRequest};
use crate::coin_balance::{EnableCoinScanPolicy, HDAddressBalanceScanner};
use crate::hd_wallet::{HDAccountOps, HDAccountsMutex, HDAddress, HDWalletCoinOps, HDWalletOps, InvalidBip44ChainError};
use crate::hd_wallet_storage::{HDAccountStorageItem, HDWalletCoinStorage, HDWalletStorageError, HDWalletStorageResult};
use crate::rpc_command::get_my_address::PathToAddress;
pub(crate) use crate::saved_fee::SIGNED_FEE_NOT_SAVED;
use crate::saved_fee::{broadcast_then_look, tells_not_saved, SaveFirst, SaveSignedFee, SavedTx};
use crate::utxo::tx_cache::UtxoVerboseCacheShared;
use crate::utxo::utxo_block_header_storage::BlockHeaderStorageError;
use crate::TransactionErr;
use utxo_block_header_storage::BlockHeaderStorage;

pub mod tx_cache;
#[cfg(target_arch = "wasm32")]
pub mod utxo_indexedb_block_header_storage;
#[cfg(not(target_arch = "wasm32"))]
pub mod utxo_sql_block_header_storage;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod activation_chain_time_tests;
#[cfg(test)] pub mod utxo_common_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) mod utxo_swap_evidence_tests;
#[cfg(test)] pub mod utxo_tests;
#[cfg(all(test, target_arch = "wasm32"))]
pub mod utxo_wasm_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod utxo_watcher_tests;

const KILO_BYTE: u64 = 1000;
/// https://bitcoin.stackexchange.com/a/77192
const MAX_DER_SIGNATURE_LEN: usize = 72;
const COMPRESSED_PUBKEY_LEN: usize = 33;
const P2PKH_OUTPUT_LEN: u64 = 34;
const MATURE_CONFIRMATIONS_DEFAULT: u32 = 100;
const UTXO_DUST_AMOUNT: u64 = 1000;
/// Block count for KMD median time past calculation
///
/// # Safety
/// 11 > 0
const KMD_MTP_BLOCK_COUNT: NonZeroU64 = unsafe { NonZeroU64::new_unchecked(11u64) };
const DEFAULT_DYNAMIC_FEE_VOLATILITY_PERCENT: f64 = 0.5;
const DEFAULT_GAP_LIMIT: u32 = 20;

pub type GenerateTxResult = Result<(TransactionInputSigner, AdditionalTxData), MmError<GenerateTxError>>;
pub type HistoryUtxoTxMap = HashMap<H256Json, HistoryUtxoTx>;
pub type MatureUnspentMap = HashMap<Address, MatureUnspentList>;
pub type RecentlySpentOutPointsGuard<'a> = AsyncMutexGuard<'a, RecentlySpentOutPoints>;

/// Resolves the roaming application-data directory from the value of the `APPDATA` variable and a
/// fallback lookup. The variable is taken as an `OsString`, so a profile path that is not valid UTF-8 is
/// kept as is.
#[cfg(not(target_arch = "wasm32"))]
fn resolve_roaming_app_data(
    appdata: Option<std::ffi::OsString>,
    fallback: impl FnOnce() -> Option<PathBuf>,
) -> Result<PathBuf, String> {
    match appdata {
        Some(value) if !value.is_empty() => Ok(PathBuf::from(value)),
        _ => fallback().ok_or_else(|| {
            "the APPDATA environment variable is not set and the roaming application-data folder could not be \
             determined"
                .to_owned()
        }),
    }
}

/// The roaming application-data directory of the current Windows user
/// (`c:\Users\$username\AppData\Roaming` on Vista and later).
#[cfg(not(target_arch = "wasm32"))]
fn roaming_app_data_dir() -> Result<PathBuf, String> {
    resolve_roaming_app_data(std::env::var_os("APPDATA"), dirs::data_dir)
}

#[cfg(not(target_arch = "wasm32"))]
const HOME_DIR_NOT_FOUND: &str = "the home directory could not be determined";

impl Transaction for UtxoTx {
    fn tx_hex(&self) -> Vec<u8> {
        if self.has_witness() {
            serialize_with_flags(self, SERIALIZE_TRANSACTION_WITNESS).into()
        } else {
            serialize(self).into()
        }
    }

    fn tx_hash(&self) -> BytesJson { self.hash().reversed().to_vec().into() }
}

// ─── ToBytes adapters for V2 swap associated types ──────────────────────────
// `keys::Public` and `keys::Signature` are covered by the blanket
// `impl<T: AsRef<[u8]>> ToBytes for T` thanks to their `AsRef<[u8]>` impls
// in `kdf_keys`. The `Preimage` associated type is a local newtype
// (`utxo_standard_swap_v2::UtxoTxPreimage`) with its own `ToBytes` impl,
// because coherence forbids implementing `ToBytes` directly for the
// foreign `script::TransactionInputSigner`.

impl From<JsonRpcError> for BalanceError {
    fn from(e: JsonRpcError) -> Self { BalanceError::Transport(e.to_string()) }
}

impl From<UtxoRpcError> for BalanceError {
    fn from(e: UtxoRpcError) -> Self {
        match e {
            UtxoRpcError::Internal(desc) => BalanceError::Internal(desc),
            _ => BalanceError::Transport(e.to_string()),
        }
    }
}

impl From<UtxoRpcError> for WithdrawError {
    fn from(e: UtxoRpcError) -> Self {
        match e {
            UtxoRpcError::Transport(transport) | UtxoRpcError::ResponseParseError(transport) => {
                WithdrawError::Transport(transport.to_string())
            },
            UtxoRpcError::InvalidResponse(resp) => WithdrawError::Transport(resp),
            UtxoRpcError::Internal(internal) => WithdrawError::InternalError(internal),
        }
    }
}

impl From<JsonRpcError> for TradePreimageError {
    fn from(e: JsonRpcError) -> Self { TradePreimageError::Transport(e.to_string()) }
}

impl From<UtxoRpcError> for TradePreimageError {
    fn from(e: UtxoRpcError) -> Self {
        match e {
            UtxoRpcError::Transport(transport) | UtxoRpcError::ResponseParseError(transport) => {
                TradePreimageError::Transport(transport.to_string())
            },
            UtxoRpcError::InvalidResponse(resp) => TradePreimageError::Transport(resp),
            UtxoRpcError::Internal(internal) => TradePreimageError::InternalError(internal),
        }
    }
}

impl From<UtxoRpcError> for TxProviderError {
    fn from(rpc: UtxoRpcError) -> Self {
        match rpc {
            resp @ UtxoRpcError::ResponseParseError(_) | resp @ UtxoRpcError::InvalidResponse(_) => {
                TxProviderError::InvalidResponse(resp.to_string())
            },
            UtxoRpcError::Transport(transport) => TxProviderError::Transport(transport.to_string()),
            UtxoRpcError::Internal(internal) => TxProviderError::Internal(internal),
        }
    }
}

impl From<Bip44DerPathError> for HDWalletStorageError {
    fn from(e: Bip44DerPathError) -> Self { HDWalletStorageError::ErrorDeserializing(e.to_string()) }
}

impl From<Bip32Error> for HDWalletStorageError {
    fn from(e: Bip32Error) -> Self { HDWalletStorageError::ErrorDeserializing(e.to_string()) }
}

#[async_trait]
impl TxProvider for UtxoRpcClientEnum {
    async fn get_rpc_transaction(&self, tx_hash: &H256Json) -> Result<RpcTransaction, MmError<TxProviderError>> {
        Ok(self
            .get_verbose_transaction(tx_hash)
            .compat()
            .await
            .mm_err(Into::into)?)
    }
}

/// The `UtxoTx` with the block height transaction mined in.
pub struct HistoryUtxoTx {
    pub height: Option<u64>,
    pub tx: UtxoTx,
}

/// Additional transaction data that can't be easily got from raw transaction without calling
/// additional RPC methods, e.g. to get input amount we need to request all previous transactions
/// and check output values
#[derive(Debug)]
pub struct AdditionalTxData {
    pub received_by_me: u64,
    pub spent_by_me: u64,
    pub fee_amount: u64,
    pub unused_change: Option<u64>,
    pub kmd_rewards: Option<KmdRewardsDetails>,
}

/// The fee set from coins config
#[derive(Debug)]
pub enum TxFee {
    /// Tell the coin that it should request the fee from daemon RPC and calculate it relying on tx size
    Dynamic(EstimateFeeMethod),
    /// Tell the coin that it has fixed tx fee per kb (CRD ch.38 R38.6.6a "plain fixed"):
    /// the fee is proportional to the transaction size and truncated.
    FixedPerKb(u64),
    /// CRD ch.38 R38.6.6a "whole-kilobyte fixed" (`dingo_fee: true` with a positive `txfee`):
    /// the fee is the rate for every started kilobyte of the transaction.
    FixedPerStartedKb(u64),
    /// The ZIP 317 conventional fee, computed from the inputs and outputs of the transaction (Reloaded's own
    /// rule, see [`zip317`]). Selected by the coins entry (`overwintered`, `txversion` 5, a known NU7-or-later
    /// `consensus_branch_id`); the entry's `txfee` is not used to build.
    Zip317 {
        /// The plain per-kilobyte rate that the entry's `txfee` names (1,000 when it names none or asks for
        /// estimation). It is never used to build a transaction: only an estimate that is still size-based
        /// (the version-2 swap spend estimate) reads it.
        legacy_rate_per_kb: u64,
    },
}

/// The actual "runtime" fee that is received from RPC in case of dynamic calculation
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum ActualTxFee {
    /// fee amount per Kbyte received from coin RPC
    Dynamic(u64),
    /// Use the specified amount per 1 kb of transaction, proportionally and truncated
    /// (CRD ch.38 R38.6.6b "plain fixed"). There is no per-output surcharge.
    FixedPerKb(u64),
    /// Use the specified amount per each started 1 kb of transaction (CRD ch.38 R38.6.6b
    /// "whole-kilobyte fixed"). There is no per-output surcharge.
    FixedPerStartedKb(u64),
    /// The ZIP 317 conventional fee of the transaction's inputs and outputs (see [`zip317`]). It has no rate
    /// per kilobyte and no fee for a size alone: [`ActualTxFee::rate_per_kb`] and [`ActualTxFee::fee_for_size`]
    /// return `None`, and a caller that can describe the transaction uses [`ActualTxFee::fee_for_shape`].
    /// `legacy_rate_per_kb` is the plain rate of the entry's `txfee`, read only by
    /// [`ActualTxFee::legacy_fee_for_size`].
    Zip317 { legacy_rate_per_kb: u64 },
}

/// `floor(rate * size / 1000)`, saturating at `u64::MAX`.
fn proportional_fee(rate: u64, size: u64) -> u64 {
    let fee = u128::from(rate) * u128::from(size) / u128::from(KILO_BYTE);
    u64::try_from(fee).unwrap_or(u64::MAX)
}

impl ActualTxFee {
    /// The fee rate in base units per kilobyte; `None` for the ZIP 317 rule, which has none.
    pub fn rate_per_kb(&self) -> Option<u64> {
        match self {
            ActualTxFee::Dynamic(rate) | ActualTxFee::FixedPerKb(rate) | ActualTxFee::FixedPerStartedKb(rate) => {
                Some(*rate)
            },
            ActualTxFee::Zip317 { .. } => None,
        }
    }

    /// CRD ch.38 R38.6.6b: the fee for a transaction of `size` bytes (virtual size where the coin has
    /// segregated witness), before any forced minimum relay fee.
    /// - dynamic and plain fixed: `floor(rate * size / 1000)`;
    /// - whole-kilobyte fixed: `rate * ceil(size / 1000)`;
    /// - ZIP 317: `None`, its fee does not depend on the size alone.
    /// Products saturate at `u64::MAX` instead of wrapping.
    pub fn fee_for_size(&self, size: u64) -> Option<u64> {
        match self {
            ActualTxFee::Dynamic(rate) | ActualTxFee::FixedPerKb(rate) => Some(proportional_fee(*rate, size)),
            ActualTxFee::FixedPerStartedKb(rate) => Some(rate.saturating_mul(size.div_ceil(KILO_BYTE))),
            ActualTxFee::Zip317 { .. } => None,
        }
    }

    /// The size-based fee of an estimate that is still size-based: [`ActualTxFee::fee_for_size`], and for a ZIP 317
    /// coin the plain proportional fee at the rate of the entry's `txfee`. It exists for the version-2 swap spend
    /// estimate only; a transaction is never built with it.
    pub fn legacy_fee_for_size(&self, size: u64) -> u64 {
        match self {
            ActualTxFee::Dynamic(rate) | ActualTxFee::FixedPerKb(rate) => proportional_fee(*rate, size),
            ActualTxFee::FixedPerStartedKb(rate) => rate.saturating_mul(size.div_ceil(KILO_BYTE)),
            ActualTxFee::Zip317 { legacy_rate_per_kb } => proportional_fee(*legacy_rate_per_kb, size),
        }
    }

    /// The fee of a transaction of `size` bytes whose transparent inputs and outputs are `bytes`: the size rule
    /// of [`ActualTxFee::fee_for_size`] for the per-kilobyte policies and the conventional fee of `bytes` for
    /// ZIP 317. A forced minimum relay fee is not applied.
    pub fn fee_for_shape(&self, size: u64, bytes: zip317::Zip317Bytes) -> u64 {
        match self {
            ActualTxFee::Dynamic(rate) | ActualTxFee::FixedPerKb(rate) => proportional_fee(*rate, size),
            ActualTxFee::FixedPerStartedKb(rate) => rate.saturating_mul(size.div_ceil(KILO_BYTE)),
            ActualTxFee::Zip317 { .. } => bytes.fee(),
        }
    }

    /// CRD ch.38 R38.6.6b: the increase of the fee that a change output of `P2PKH_OUTPUT_LEN` bytes
    /// causes on a transaction of `size` bytes (without the change output) under the fixed policies;
    /// `None` for ZIP 317.
    pub fn change_output_increase(&self, size: u64) -> Option<u64> {
        let with_change = self.fee_for_size(size.saturating_add(P2PKH_OUTPUT_LEN))?;
        Some(with_change.saturating_sub(self.fee_for_size(size)?))
    }

    /// The increase of the fee that a P2PKH change output causes on a transaction of `size` bytes with the
    /// transparent bytes `bytes` (both without the change output), under any rule. Under ZIP 317 it can be a
    /// whole action (5000) when the change output pushes the outputs into one more action, or nothing.
    pub fn change_output_increase_for_shape(&self, size: u64, bytes: zip317::Zip317Bytes) -> u64 {
        self.fee_for_shape(size.saturating_add(P2PKH_OUTPUT_LEN), bytes.with_p2pkh_change())
            .saturating_sub(self.fee_for_shape(size, bytes))
    }
}

/// Fee policy applied on transaction creation
#[derive(Clone)]
pub enum FeePolicy {
    /// Send the exact amount specified in output(s), fee is added to spent input amount
    SendExact,
    /// Contains the index of output from which fee should be deducted
    DeductFromOutput(usize),
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CachedUnspentInfo {
    pub outpoint: OutPoint,
    pub value: u64,
}

impl From<UnspentInfo> for CachedUnspentInfo {
    fn from(unspent: UnspentInfo) -> CachedUnspentInfo {
        CachedUnspentInfo {
            outpoint: unspent.outpoint,
            value: unspent.value,
        }
    }
}

impl From<CachedUnspentInfo> for UnspentInfo {
    fn from(cached: CachedUnspentInfo) -> UnspentInfo {
        UnspentInfo {
            outpoint: cached.outpoint,
            value: cached.value,
            height: None,
            // An output the record supplies belongs to a transaction this node broadcast and the backend has not
            // listed yet; a listed copy of the same outpoint that the backend calls confirmed is kept instead.
            confirmation: UnspentConfirmation::Unconfirmed,
        }
    }
}

/// How long a pending withdraw entry is kept before it is dropped (CRD ch.38 R38.5B.9 item 3).
const PENDING_WITHDRAW_TTL_MS: u64 = 10 * 60 * 1000;
/// The most pending withdraw entries kept at once; the oldest are dropped first (CRD ch.38 R38.5B.9 item 3).
const PENDING_WITHDRAW_CAP: usize = 64;

/// A withdraw this node built and signed but has not seen broadcast yet.
/// It is not part of the recently-spent record: it hides no input and offers no output until
/// [`RecentlySpentOutPoints::promote_pending_withdraw`] enters it into the record (CRD ch.38 R38.5B.9).
struct PendingWithdraw {
    /// The unspents the transaction consumes, with their values.
    inputs: Vec<UnspentInfo>,
    tx_hash: H256,
    /// The outputs of the signed transaction. `add_spent` keeps only those paying to the record's script,
    /// and needs the position of each to name its outpoint.
    outputs: Vec<TransactionOutput>,
    created_ms: u64,
    /// Insertion order, so that "the oldest" is well defined for entries made in the same millisecond.
    seq: u64,
}

/// Who entered a spend into the recently-spent record (CRD ch.38 R38.5B.10 item 1).
#[derive(Clone, Copy, Debug, PartialEq)]
enum SpendKind {
    /// A swap-side send of R38.5B.1: never expires.
    Swap,
    /// A withdraw promoted at its accepted broadcast (R38.5B.9 item 2), at `promoted_ms` on the monotonic clock.
    Withdraw { promoted_ms: u64 },
}

/// One spend the record holds, kept so that the maps can be rebuilt without an expired withdraw entry (CRD ch.38
/// R38.5B.10 items 8 and 9). The spends of a coin's swaps are kept as long as the coin, so the inputs and outputs are
/// held as plain slices, each element once, without the buckets of a hash set.
struct RecordedSpend {
    tx_hash: H256,
    kind: SpendKind,
    /// The inputs the transaction consumed, each once.
    inputs: Box<[CachedUnspentInfo]>,
    /// The outputs of the transaction that pay to the record's script.
    own_outputs: Box<[CachedUnspentInfo]>,
}

/// The cache of recently send transactions used to track the spent UTXOs and replace them with new outputs
/// The daemon needs some time to update the listunspent list for address which makes it return already spent UTXOs
/// This cache helps to prevent UTXO reuse in such cases
pub struct RecentlySpentOutPoints {
    /// Maps CachedUnspentInfo A to a set of CachedUnspentInfo which `spent` A
    input_to_output_map: HashMap<CachedUnspentInfo, HashSet<CachedUnspentInfo>>,
    /// Maps CachedUnspentInfo A to a set of CachedUnspentInfo that `were spent by` A
    output_to_input_map: HashMap<CachedUnspentInfo, HashSet<CachedUnspentInfo>>,
    /// Maps an input to the transaction this node sent that spends it. The two maps above follow a chain of sends to
    /// its last outputs and do not keep that id.
    spenders: HashMap<OutPoint, H256>,
    /// Cache includes only outputs having script_pubkey == for_script_pubkey
    for_script_pubkey: Bytes,
    /// Withdraws built and signed by this node, keyed by the SHA-256 digest of the exact serialized transaction
    /// bytes the withdraw returned. They are not consulted by [`Self::replace_spent_outputs_with_cache`].
    pending_withdraws: HashMap<H256, PendingWithdraw>,
    pending_withdraw_seq: u64,
    /// What the coin knows of the wallet's chain of unconfirmed transactions (`chain_room`).
    chain: chain_room::ChainKnowledge,
    /// The spends entered into the record, in the order they were recorded; the three maps above are built from
    /// them.
    spends: Vec<RecordedSpend>,
    /// The block window that sets the lifetime of a withdraw entry, and its refresh (CRD ch.38 R38.5B.10).
    withdraw_expiry: withdraw_expiry::WithdrawExpiry,
}

impl RecentlySpentOutPoints {
    fn new(for_script_pubkey: Bytes) -> Self {
        RecentlySpentOutPoints {
            input_to_output_map: HashMap::new(),
            output_to_input_map: HashMap::new(),
            spenders: HashMap::new(),
            for_script_pubkey,
            pending_withdraws: HashMap::new(),
            pending_withdraw_seq: 0,
            chain: Default::default(),
            spends: Vec::new(),
            withdraw_expiry: Default::default(),
        }
    }

    /// Drops the pending withdraw entries older than [`PENDING_WITHDRAW_TTL_MS`] at `now_ms`.
    fn purge_pending_withdraws(&mut self, now_ms: u64) {
        self.pending_withdraws
            .retain(|_, pending| now_ms.saturating_sub(pending.created_ms) < PENDING_WITHDRAW_TTL_MS);
    }

    /// Keeps a pending entry for a withdraw transaction this node has just built and signed.
    /// `tx_bytes` must be exactly the serialization the withdraw returns as the transaction hex.
    /// The recently-spent record itself is not written (CRD ch.38 R38.5B.9 item 1).
    pub fn note_pending_withdraw(
        &mut self,
        tx_bytes: &[u8],
        inputs: Vec<UnspentInfo>,
        tx_hash: H256,
        outputs: Vec<TransactionOutput>,
    ) {
        self.note_pending_withdraw_at(withdraw_expiry::monotonic_ms(), tx_bytes, inputs, tx_hash, outputs)
    }

    /// [`Self::note_pending_withdraw`] with the clock given, so that tests need not sleep.
    fn note_pending_withdraw_at(
        &mut self,
        now_ms: u64,
        tx_bytes: &[u8],
        inputs: Vec<UnspentInfo>,
        tx_hash: H256,
        outputs: Vec<TransactionOutput>,
    ) {
        self.purge_pending_withdraws(now_ms);
        self.pending_withdraw_seq += 1;
        let pending = PendingWithdraw {
            inputs,
            tx_hash,
            outputs,
            created_ms: now_ms,
            seq: self.pending_withdraw_seq,
        };
        self.pending_withdraws.insert(sha256(tx_bytes), pending);
        while self.pending_withdraws.len() > PENDING_WITHDRAW_CAP {
            let oldest = self
                .pending_withdraws
                .iter()
                .min_by_key(|(_, pending)| pending.seq)
                .map(|(digest, _)| *digest);
            match oldest {
                Some(digest) => self.pending_withdraws.remove(&digest),
                None => break,
            };
        }
    }

    /// Called after the backend accepted the broadcast of `tx_bytes`. If they are exactly the bytes of a pending
    /// withdraw entry that has not expired, the entry is removed and its spend is entered into the record as a
    /// withdraw entry, by the same map update as [`Self::add_spent`]; otherwise nothing changes. Returns whether an
    /// entry was promoted.
    pub fn promote_pending_withdraw(&mut self, tx_bytes: &[u8]) -> bool {
        self.promote_pending_withdraw_at(withdraw_expiry::monotonic_ms(), tx_bytes)
    }

    /// [`Self::promote_pending_withdraw`] with the monotonic clock given, so that tests need not sleep. `now_ms` is
    /// also the promotion time the entry's age is measured from (CRD ch.38 R38.5B.10 item 2).
    fn promote_pending_withdraw_at(&mut self, now_ms: u64, tx_bytes: &[u8]) -> bool {
        self.purge_pending_withdraws(now_ms);
        match self.pending_withdraws.remove(&sha256(tx_bytes)) {
            Some(pending) => {
                self.record_spend(
                    SpendKind::Withdraw { promoted_ms: now_ms },
                    pending.inputs,
                    pending.tx_hash,
                    pending.outputs,
                );
                true
            },
            None => false,
        }
    }

    /// Enters a swap-side send (CRD ch.38 R38.5B.1). Such an entry never expires (R38.5B.10 item 1).
    pub fn add_spent(&mut self, inputs: Vec<UnspentInfo>, spend_tx_hash: H256, outputs: Vec<TransactionOutput>) {
        self.record_spend(SpendKind::Swap, inputs, spend_tx_hash, outputs);
    }

    /// Enters a spend of the given kind: counts the own send, updates the maps and keeps the spend.
    fn record_spend(
        &mut self,
        kind: SpendKind,
        inputs: Vec<UnspentInfo>,
        spend_tx_hash: H256,
        outputs: Vec<TransactionOutput>,
    ) {
        self.note_own_send();
        let inputs: HashSet<CachedUnspentInfo> = inputs.into_iter().map(From::from).collect();
        let inputs: Box<[CachedUnspentInfo]> = inputs.into_iter().collect();
        // Each output index occurs once, so the own outputs need no deduplication.
        let own_outputs: Box<[CachedUnspentInfo]> = outputs
            .iter()
            .enumerate()
            .filter_map(|(index, output)| {
                if output.script_pubkey == self.for_script_pubkey {
                    Some(CachedUnspentInfo {
                        outpoint: OutPoint {
                            hash: spend_tx_hash,
                            index: index as u32,
                        },
                        value: output.value,
                    })
                } else {
                    None
                }
            })
            .collect();
        self.update_maps(&inputs, spend_tx_hash, &own_outputs);
        self.spends.push(RecordedSpend {
            tx_hash: spend_tx_hash,
            kind,
            inputs,
            own_outputs,
        });
    }

    /// The map update of recording a spend, without the count of own sends: the rebuild replays it (CRD ch.38
    /// R38.5B.10 item 9).
    fn update_maps(&mut self, inputs: &[CachedUnspentInfo], spend_tx_hash: H256, own_outputs: &[CachedUnspentInfo]) {
        let to_replace: HashSet<CachedUnspentInfo> = own_outputs.iter().cloned().collect();
        self.spenders
            .extend(inputs.iter().map(|input| (input.outpoint, spend_tx_hash)));
        let mut prev_inputs_spent = HashSet::new();

        // check if inputs are already in spending cached chain
        for input in inputs {
            if let Some(prev_inputs) = self.output_to_input_map.get(input) {
                for prev_input in prev_inputs {
                    if let Some(outputs) = self.input_to_output_map.get_mut(prev_input) {
                        prev_inputs_spent.insert(prev_input.clone());
                        outputs.remove(input);
                        for replace in &to_replace {
                            outputs.insert(replace.clone());
                        }
                    }
                }
            }
        }

        prev_inputs_spent.extend(inputs.iter().cloned());
        for output in &to_replace {
            self.output_to_input_map
                .insert(output.clone(), prev_inputs_spent.clone());
        }

        for input in inputs {
            self.input_to_output_map.insert(input.clone(), to_replace.clone());
        }
    }

    /// Whether the record holds a withdraw entry (CRD ch.38 R38.5B.10 item 6).
    fn holds_withdraw_entry(&self) -> bool {
        self.spends
            .iter()
            .any(|spend| matches!(spend.kind, SpendKind::Withdraw { .. }))
    }

    /// The expiry check of a listing (CRD ch.38 R38.5B.10 items 6 and 7), under the record's lock: removes the
    /// expired withdraw entries and, while a withdraw entry is held, starts a refresh of the block window when one is
    /// due. Makes no request itself and awaits nothing.
    pub(crate) fn check_withdraw_expiry(&mut self, coin: &UtxoCoinFields) {
        let mono_now_ms = withdraw_expiry::monotonic_ms();
        self.expire_withdraw_entries_at(mono_now_ms, withdraw_expiry::wall_secs());
        if self.holds_withdraw_entry() && self.withdraw_expiry.begin_refresh_at(mono_now_ms) {
            // A record that QTUM and its QRC20 tokens share holds the platform's policy, which a token's entry need
            // not match; it is the chain of the record that the window is read from.
            let policy = self.withdraw_expiry.read_policy(&coin.conf);
            self.withdraw_expiry.spawn_refresh(coin.rpc_client.clone(), policy);
        }
    }

    /// Removes the withdraw entries whose age at `mono_now_ms` is at least the period of the window held, leaf first
    /// (CRD ch.38 R38.5B.10 items 3, 4 and 8), and rebuilds the maps when one was removed (item 9). An expired entry
    /// stays while a kept entry, or a pending withdraw entry, spends one of its own-script outputs. Returns whether an
    /// entry was removed.
    fn expire_withdraw_entries_at(&mut self, mono_now_ms: u64, wall_now_secs: u64) -> bool {
        if !self.holds_withdraw_entry() {
            return false;
        }
        let period_secs = withdraw_expiry::expiry_period_secs(self.withdraw_expiry.window().as_ref(), wall_now_secs);
        let period_ms = period_secs.saturating_mul(1000);
        let expired = |spend: &RecordedSpend| match spend.kind {
            SpendKind::Withdraw { promoted_ms } => mono_now_ms.saturating_sub(promoted_ms) >= period_ms,
            SpendKind::Swap => false,
        };
        // A pending entry holds a parent back only within its own ten minutes.
        self.purge_pending_withdraws(mono_now_ms);
        let spent_by_pending: HashSet<OutPoint> = self
            .pending_withdraws
            .values()
            .flat_map(|pending| pending.inputs.iter().map(|input| input.outpoint))
            .collect();
        let count_before = self.spends.len();
        loop {
            let spent_by_kept: HashSet<OutPoint> = self
                .spends
                .iter()
                .flat_map(|spend| spend.inputs.iter().map(|input| input.outpoint))
                .collect();
            let count = self.spends.len();
            self.spends.retain(|spend| {
                !expired(spend)
                    || spend.own_outputs.iter().any(|output| {
                        spent_by_kept.contains(&output.outpoint) || spent_by_pending.contains(&output.outpoint)
                    })
            });
            if self.spends.len() == count {
                break;
            }
        }
        if self.spends.len() == count_before {
            return false;
        }
        self.rebuild_maps();
        true
    }

    /// Rebuilds the two maps and the spender map from the kept spends, in the order they were recorded. The count of
    /// own sends is left as it is (CRD ch.38 R38.5B.10 item 9).
    fn rebuild_maps(&mut self) {
        self.input_to_output_map.clear();
        self.output_to_input_map.clear();
        self.spenders.clear();
        let spends = std::mem::take(&mut self.spends);
        for spend in &spends {
            self.update_maps(&spend.inputs, spend.tx_hash, &spend.own_outputs);
        }
        self.spends = spends;
    }

    /// The id of the transaction this node sent that spends `outpoint`, as far as the record knows.
    pub(crate) fn spender_of(&self, outpoint: &OutPoint) -> Option<H256> { self.spenders.get(outpoint).copied() }

    /// Whether `unspent` is an output of a transaction this node built and signed, which the record entered after
    /// the backend accepted it: the outputs [`Self::replace_spent_outputs_with_cache`] supplies as replacements.
    pub(crate) fn supplies(&self, unspent: &UnspentInfo) -> bool {
        self.output_to_input_map.contains_key(&unspent.clone().into())
    }

    pub fn replace_spent_outputs_with_cache(&self, mut outputs: HashSet<UnspentInfo>) -> HashSet<UnspentInfo> {
        let mut replacement_unspents = HashSet::new();
        outputs = outputs
            .into_iter()
            .filter(|unspent| {
                let outs = self.input_to_output_map.get(&unspent.clone().into());
                match outs {
                    Some(outs) => {
                        for out in outs.iter() {
                            if !replacement_unspents.contains(out) {
                                replacement_unspents.insert(out.clone());
                            }
                        }
                        false
                    },
                    None => true,
                }
            })
            .collect();
        if replacement_unspents.is_empty() {
            return outputs;
        }
        outputs.extend(replacement_unspents.into_iter().map(From::from));
        self.replace_spent_outputs_with_cache(outputs)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum BlockchainNetwork {
    #[serde(rename = "mainnet")]
    Mainnet,
    #[serde(rename = "testnet")]
    Testnet,
    #[serde(rename = "regtest")]
    Regtest,
}

#[cfg(not(target_arch = "wasm32"))]
impl From<BlockchainNetwork> for BitcoinNetwork {
    fn from(network: BlockchainNetwork) -> Self {
        match network {
            BlockchainNetwork::Mainnet => BitcoinNetwork::Bitcoin,
            BlockchainNetwork::Testnet => BitcoinNetwork::Testnet,
            BlockchainNetwork::Regtest => BitcoinNetwork::Regtest,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<BlockchainNetwork> for LightningCurrency {
    fn from(network: BlockchainNetwork) -> Self {
        match network {
            BlockchainNetwork::Mainnet => LightningCurrency::Bitcoin,
            BlockchainNetwork::Testnet => LightningCurrency::BitcoinTestnet,
            BlockchainNetwork::Regtest => LightningCurrency::Regtest,
        }
    }
}

#[derive(Debug)]
pub struct UtxoCoinConf {
    pub ticker: String,
    /// https://en.bitcoin.it/wiki/List_of_address_prefixes
    /// https://github.com/jl777/coins/blob/master/coins
    pub pub_addr_prefix: u8,
    pub p2sh_addr_prefix: u8,
    pub wif_prefix: u8,
    pub pub_t_addr_prefix: u8,
    pub p2sh_t_addr_prefix: u8,
    pub sign_message_prefix: Option<String>,
    // https://github.com/bitcoin/bips/blob/master/bip-0173.mediawiki#Segwit_address_format
    pub bech32_hrp: Option<String>,
    /// True if coins uses Proof of Stake consensus algo
    /// Proof of Work is expected by default
    /// https://en.bitcoin.it/wiki/Proof_of_Stake
    /// https://en.bitcoin.it/wiki/Proof_of_work
    /// The actual meaning of this is nTime field is used in transaction
    pub is_pos: bool,
    /// True for a PoSV coin (coins-config key `isPoSV`, e.g. RDD and POT): a transaction of a version above 1
    /// carries the time after its lock time (CRD ch.38 R38.6.1, status note of 2026-12-09; see
    /// `Transaction::posv_time`). Independent of `is_pos`, whose time follows the version.
    pub is_posv: bool,
    /// Special field for Zcash and it's forks
    /// Defines if Overwinter network upgrade was activated
    /// https://z.cash/upgrade/overwinter/
    pub overwintered: bool,
    /// The tx version used to detect the transaction ser/de/signing algo
    /// For now it's mostly used for Zcash and forks because they changed the algo in
    /// Overwinter and then Sapling upgrades
    /// https://github.com/zcash/zips/blob/master/zip-0243.rst
    pub tx_version: i32,
    /// If true - allow coins withdraw to P2SH addresses (Segwit).
    /// the flag will also affect the address that MM2 generates by default in the future
    /// will be the Segwit (starting from 3 for BTC case) instead of legacy
    /// https://en.bitcoin.it/wiki/Segregated_Witness
    pub segwit: bool,
    /// The optional `taproot_send` key, `false` when it is absent: the coins file states that witness version 1
    /// (Taproot) is active on the coin's chain. With `segwit` and a `bech32_hrp` it lets a withdraw pay to a Taproot
    /// address (CRD ch.38 R38.6.2a item 1); see [`UtxoCoinConf::sends_to_taproot`].
    pub taproot_send: bool,
    /// Does coin require transactions to be notarized to be considered as confirmed?
    /// https://komodoplatform.com/security-delayed-proof-of-work-dpow/
    pub requires_notarization: AtomicBool,
    /// The address format indicates the default address format from coin config file
    pub default_address_format: UtxoAddressFormat,
    /// Is current coin KMD asset chain?
    /// https://komodoplatform.atlassian.net/wiki/spaces/KPSD/pages/71729160/What+is+a+Parallel+Chain+Asset+Chain
    pub asset_chain: bool,
    /// Dynamic transaction fee volatility in percent. The value is used to predict a possible increase in dynamic fee.
    pub tx_fee_volatility_percent: f64,
    /// Transaction version group id for Zcash transactions since Overwinter: https://github.com/zcash/zips/blob/master/zip-0202.rst
    pub version_group_id: u32,
    /// Consensus branch id for Zcash transactions since Overwinter: https://github.com/zcash/zcash/blob/master/src/consensus/upgrades.cpp#L11
    /// used in transaction sig hash calculation
    pub consensus_branch_id: u32,
    /// Defines if coin uses Zcash transaction format
    pub zcash: bool,
    /// Address and privkey checksum type
    pub checksum_type: ChecksumType,
    /// Fork id used in sighash
    pub fork_id: u32,
    /// Signature version
    pub signature_version: SignatureVersion,
    /// The sighash suffix (CRD ch.61): four little-endian bytes appended to every legacy and BIP-143
    /// signature-hash preimage of this coin. Zero (the key is absent) appends nothing.
    pub sighash_suffix: u32,
    /// The optional `sighash_suffix_height` key, validated at activation. No signing site gates on it yet
    /// (CRD ch.61 decision D1): the suffix applies at every height.
    pub sighash_suffix_height: Option<u64>,
    /// The `require_suffix_counterparty` key (CRD ch.61 R61.5A.4, default `true`): whether a coin with a
    /// non-zero `sighash_suffix` declines a counterparty that does not declare suffix signing.
    pub require_suffix_counterparty: bool,
    pub required_confirmations: AtomicU64,
    /// if set to true MM2 will check whether calculated fee is lower than relay fee and use
    /// relay fee amount instead of calculated
    /// https://github.com/KomodoPlatform/atomicDEX-API/issues/617
    pub force_min_relay_fee: bool,
    /// Block count for median time past calculation
    pub mtp_block_count: NonZeroU64,
    pub estimate_fee_mode: Option<EstimateFeeMode>,
    /// The minimum number of confirmations at which a transaction is considered mature
    pub mature_confirmations: u32,
    /// The number of blocks used for estimate_fee/estimate_smart_fee RPC calls
    pub estimate_fee_blocks: u32,
    /// The name of the coin with which Trezor wallet associates this asset.
    pub trezor_coin: Option<TrezorUtxoCoin>,
    /// Used in condition where the coin will validate spv proof or not
    pub enable_spv_proof: bool,
    /// Header layout selected by the Reloaded-only `protocol.header_layout` key (CRD ch.37
    /// R37.5.9, R37.5.14), an entry of the layout table. `None` when the key is absent.
    pub header_layout: Option<&'static dyn HeaderLayout>,
    /// The `protocol.chain_variant` key (CRD ch.37 R37.5.1, R37.5.14): a name of the layout table, read
    /// and validated at activation even when `header_layout` is present. `None` when the key is absent.
    pub chain_variant: Option<HeaderKeyValue>,
    /// The reader of a coin that carries neither key: Qtum for the QTUM and QRC20 protocol types (a
    /// documented divergence from R37.5.1 that the maintainer keeps), the default layout otherwise.
    pub protocol_header_reader: &'static dyn HeaderLayout,
    /// The node switch `header_layout_fallback_families` (`MM2.json`, default `["BTC"]`): the coin
    /// families whose header-list reads may retry the Riecoin and mixed layouts when the standard
    /// read fails. Consulted only when `header_layout` is `None` (CRD ch.37 R37.5.9e).
    pub header_layout_fallback_families: Vec<String>,
    /// Set once the fallback has picked a layout for this coin, so the suggestion to pin it with
    /// `header_layout` is logged once per activation.
    pub header_layout_fallback_logged: Arc<AtomicBool>,
    /// Set once a median-time-past list of this coin was read by size (CRD ch.37 R37.5.10e), so the
    /// info line is logged once per activation.
    pub header_time_only_logged: Arc<AtomicBool>,
    /// Set once the median-time-past window of a coin with neither header key was found in a form other
    /// than the standard 80-byte header (CRD ch.37 R37.5.14d), so the line that names the key to add is
    /// logged once per activation.
    pub header_layout_missing_key_logged: Arc<AtomicBool>,
    /// The switch `min_fee_retry` and the raised rate kept after an accepted retry (CRD ch.38 R38.6.6o
    /// items 8 and 9).
    pub min_fee_retry: min_fee_retry::MinFeeRetry,
    /// The optional `unconfirmed_chain_limit` key: the node's limit of unconfirmed transactions in one chain,
    /// [`chain_room::DEFAULT_UNCONFIRMED_CHAIN_LIMIT`] when the key is absent, `0` for no limit (no check of the
    /// room of the wallet's chain of unconfirmed transactions, no measurement).
    pub unconfirmed_chain_limit: u32,
    /// Whether the legacy claims this coin builds with [`utxo_common::send_maker_spends_taker_payment`] and
    /// [`utxo_common::send_taker_spends_maker_payment`] signal BIP 125 replaceability, and whether a pending claim gets
    /// a replacement with a higher fee ([`claim_fee_raise`]). Set at activation from the coin itself, not from a key
    /// (the maintainer's decision of 2026-12-31, [`claim_fee_raise::claim_replaceable_for`]): `false` for a coin of
    /// the BCH protocol type and for KMD, `true` otherwise.
    pub claim_replaceable: bool,
    /// The coin's own `min_volume_claim_fee_multiple` (plan `swap-minimum-for-claim-fee`), `None` when the entry has
    /// none: how many times the claim fee an own maker order must offer of this coin at least. It wins over the
    /// node's value ([`utxo_common::claim_fee_multiple`]); 0 means no limit.
    pub min_volume_claim_fee_multiple: Option<u64>,
}

impl UtxoCoinConf {
    /// Whether a withdraw of this coin may pay to a Taproot address: only with `segwit`, a `bech32_hrp` and
    /// `taproot_send` all set (CRD ch.38 R38.6.2a item 1).
    pub fn sends_to_taproot(&self) -> bool { self.segwit && self.bech32_hrp.is_some() && self.taproot_send }

    /// The PoSV time of a transaction this coin builds now: the current time for a PoSV coin whose
    /// transaction version is above 1 (the versions that carry the field), `None` for every other coin.
    pub fn posv_time_now(&self) -> Option<u32> {
        (self.is_posv && self.tx_version > 1).then(|| (now_ms() / 1000) as u32)
    }
}

#[derive(Debug)]
pub struct UtxoCoinFields {
    /// UTXO coin config
    pub conf: UtxoCoinConf,
    /// Default decimals amount is 8 (BTC and almost all other UTXO coins)
    /// But there are forks which have different decimals:
    /// Peercoin has 6
    /// Emercoin has 6
    /// Bitcoin Diamond has 7
    pub decimals: u8,
    pub tx_fee: TxFee,
    /// Minimum transaction value at which the value is not less than fee
    pub dust_amount: u64,
    /// RPC client
    pub rpc_client: UtxoRpcClientEnum,
    /// This instance's identity towards the Electrum client it may share with other instances of the QTUM family
    /// (CRD ch.38 D38.6.4Q.1 status note, item 6): the subscriptions the instance places are remembered under it, and
    /// `disable_coin` removes it from them.
    pub electrum_owner: ElectrumOwner,
    /// Either ECDSA key pair or a Hardware Wallet info.
    pub priv_key_policy: PrivKeyPolicy<KeyPair>,
    /// Initialized hardware-wallet context for hardware-backed coins.
    pub hw_ctx: Option<HardwareWalletArc>,
    /// Either an Iguana address or an info about last derived account/address.
    pub derivation_method: DerivationMethod<Address, UtxoHDWallet>,
    pub history_sync_state: Mutex<HistorySyncState>,
    /// The cache of verbose transactions.
    pub tx_cache: UtxoVerboseCacheShared,
    pub block_headers_storage: Option<BlockHeaderStorage>,
    /// The cache of recently send transactions used to track the spent UTXOs and replace them with new outputs
    /// The daemon needs some time to update the listunspent list for address which makes it return already spent UTXOs
    /// This cache helps to prevent UTXO reuse in such cases
    ///
    /// QTUM and its QRC20 tokens hold one record per platform and address script, shared through the registry of
    /// the node's context (CRD ch.38 D38.6.4Q.4 status note); every other coin holds a private one.
    pub recently_spent_outpoints: Arc<AsyncMutex<RecentlySpentOutPoints>>,
    /// `true` when [`Self::recently_spent_outpoints`] is the shared record of the QTUM family. Its lock then replaces
    /// [`UTXO_LOCK`] for the builds of this coin (D38.6.4Q.4 status note, item 4).
    pub spent_record_is_shared: bool,
    /// The places reserved by running swaps in the wallet's chain of unconfirmed transactions (`chain_room`). QTUM
    /// and its QRC20 tokens share it as they share [`Self::recently_spent_outpoints`].
    pub chain_places: Arc<chain_room::ChainPlaces>,
    pub tx_hash_algo: TxHashAlgo,
    /// The flag determines whether to use mature unspent outputs *only* to generate transactions.
    /// https://github.com/KomodoPlatform/atomicDEX-API/issues/1181
    pub check_utxo_maturity: bool,
    /// The swap-evidence policy fixed at activation (CRD ch.51 R100). The coin answers it through
    /// `MmCoin::swap_evidence_policy` once its family has adopted R100 (`swap_evidence::R100_ADOPTED` is `Adopted`).
    pub swap_evidence: crate::SwapEvidencePolicy,
}

#[derive(Debug, Display)]
pub enum UnsupportedAddr {
    #[display(
        fmt = "{} address format activated for {}, but {} format used instead",
        activated_format,
        ticker,
        used_format
    )]
    FormatMismatch {
        ticker: String,
        activated_format: String,
        used_format: String,
    },
    #[display(fmt = "Expected a valid P2PKH or P2SH prefix for {}", _0)]
    PrefixError(String),
    #[display(fmt = "Address hrp {} is not a valid hrp for {}", hrp, ticker)]
    HrpError { ticker: String, hrp: String },
    #[display(fmt = "Segwit not activated in the config for {}", _0)]
    SegwitNotActivated(String),
    /// CRD ch.38 R38.6.2a item 6: a Taproot address on a coin that does not opt in.
    #[display(fmt = "Taproot addresses are not enabled for {}", _0)]
    TaprootNotEnabled(String),
}

impl From<UnsupportedAddr> for WithdrawError {
    fn from(e: UnsupportedAddr) -> Self { WithdrawError::InvalidAddress(e.to_string()) }
}

#[derive(Debug)]
pub enum GetTxHeightError {
    HeightNotFound,
}

impl From<GetTxHeightError> for SPVError {
    fn from(e: GetTxHeightError) -> Self {
        match e {
            GetTxHeightError::HeightNotFound => SPVError::InvalidHeight,
        }
    }
}

#[derive(Debug)]
pub enum GetBlockHeaderError {
    StorageError(BlockHeaderStorageError),
    RpcError(JsonRpcError),
    SerializationError(serialization::Error),
    InvalidResponse(String),
    SPVError(SPVError),
    NativeNotSupported(String),
    Internal(String),
}

impl From<JsonRpcError> for GetBlockHeaderError {
    fn from(err: JsonRpcError) -> Self { GetBlockHeaderError::RpcError(err) }
}

impl From<UtxoRpcError> for GetBlockHeaderError {
    fn from(e: UtxoRpcError) -> Self {
        match e {
            UtxoRpcError::Transport(e) | UtxoRpcError::ResponseParseError(e) => GetBlockHeaderError::RpcError(e),
            UtxoRpcError::InvalidResponse(e) => GetBlockHeaderError::InvalidResponse(e),
            UtxoRpcError::Internal(e) => GetBlockHeaderError::Internal(e),
        }
    }
}

impl From<SPVError> for GetBlockHeaderError {
    fn from(e: SPVError) -> Self { GetBlockHeaderError::SPVError(e) }
}

impl From<serialization::Error> for GetBlockHeaderError {
    fn from(err: serialization::Error) -> Self { GetBlockHeaderError::SerializationError(err) }
}

impl From<BlockHeaderStorageError> for GetBlockHeaderError {
    fn from(err: BlockHeaderStorageError) -> Self { GetBlockHeaderError::StorageError(err) }
}

impl UtxoCoinFields {
    /// Removes this instance from the subscriptions its Electrum client remembers, so that the client stops placing
    /// again the ones no other instance remembers (CRD ch.38 D38.6.4Q.1 status note, item 6). `disable_coin` calls it.
    pub fn forget_electrum_subscriptions(&self) {
        if let UtxoRpcClientEnum::Electrum(client) = &self.rpc_client {
            client.forget_owner(self.electrum_owner);
        }
    }

    pub fn transaction_preimage(&self) -> TransactionInputSigner {
        let lock_time = if self.conf.ticker == "KMD" {
            (now_ms() / 1000) as u32 - 3600 + 777 * 2
        } else {
            (now_ms() / 1000) as u32
        };

        let str_d_zeel = if self.conf.ticker == "NAV" {
            Some("".into())
        } else {
            None
        };

        let n_time = if self.conf.is_pos {
            Some((now_ms() / 1000) as u32)
        } else {
            None
        };

        TransactionInputSigner {
            version: self.conf.tx_version,
            n_time,
            posv_time: self.conf.posv_time_now(),
            overwintered: self.conf.overwintered,
            version_group_id: self.conf.version_group_id,
            consensus_branch_id: self.conf.consensus_branch_id,
            expiry_height: 0,
            value_balance: 0,
            inputs: vec![],
            outputs: vec![],
            lock_time,
            join_splits: vec![],
            shielded_spends: vec![],
            shielded_outputs: vec![],
            sapling_v5: Default::default(),
            orchard: Default::default(),
            zcash: self.conf.zcash,
            str_d_zeel,
            hash_algo: self.tx_hash_algo.into(),
            sighash_suffix: self.conf.sighash_suffix,
            read_by_library: false,
        }
    }
}

#[derive(Debug, Display)]
#[allow(clippy::large_enum_variant)]
pub enum BroadcastTxErr {
    /// RPC client error
    Rpc(UtxoRpcError),
    /// Other specific error
    Other(String),
}

impl From<UtxoRpcError> for BroadcastTxErr {
    fn from(err: UtxoRpcError) -> Self { BroadcastTxErr::Rpc(err) }
}

#[async_trait]
#[cfg_attr(test, mockable)]
pub trait UtxoTxBroadcastOps {
    async fn broadcast_tx(&self, tx: &UtxoTx) -> Result<H256Json, MmError<BroadcastTxErr>>;
}

#[async_trait]
#[cfg_attr(test, mockable)]
pub trait UtxoTxGenerationOps {
    async fn get_tx_fee(&self) -> UtxoRpcResult<ActualTxFee>;

    /// Calculates interest if the coin is KMD
    /// Adds the value to existing output to my_script_pub or creates additional interest output
    /// returns transaction and data as is if the coin is not KMD
    async fn calc_interest_if_required(
        &self,
        mut unsigned: TransactionInputSigner,
        mut data: AdditionalTxData,
        my_script_pub: Bytes,
    ) -> UtxoRpcResult<(TransactionInputSigner, AdditionalTxData)>;
}

/// The UTXO address balance scanner.
/// If the coin is initialized with a native RPC client, it's better to request the list of used addresses
/// right on `UtxoAddressBalanceScanner` initialization.
/// See [`NativeClientImpl::list_transactions`].
pub enum UtxoAddressScanner {
    Native { non_empty_addresses: HashSet<String> },
    Electrum(ElectrumClient),
}

#[async_trait]
impl HDAddressBalanceScanner for UtxoAddressScanner {
    type Address = Address;

    async fn is_address_used(&self, address: &Self::Address) -> BalanceResult<bool> {
        let is_used = match self {
            UtxoAddressScanner::Native { non_empty_addresses } => non_empty_addresses.contains(&address.to_string()),
            UtxoAddressScanner::Electrum(electrum_client) => {
                let script = output_script(address, ScriptType::P2PKH);
                let script_hash = electrum_script_hash(&script);

                let electrum_history = electrum_client
                    .scripthash_get_history(&hex::encode(script_hash))
                    .compat()
                    .await?;

                !electrum_history.is_empty()
            },
        };
        Ok(is_used)
    }
}

impl UtxoAddressScanner {
    pub async fn init(rpc_client: UtxoRpcClientEnum) -> UtxoRpcResult<UtxoAddressScanner> {
        match rpc_client {
            UtxoRpcClientEnum::Native(native) => UtxoAddressScanner::init_with_native_client(&native).await,
            UtxoRpcClientEnum::Electrum(electrum) => Ok(UtxoAddressScanner::Electrum(electrum)),
            #[cfg(not(target_arch = "wasm32"))]
            UtxoRpcClientEnum::LightWalletD(_) => MmError::err(UtxoRpcError::Internal(
                "address scanning is not supported over lightwalletd".to_owned(),
            )),
        }
    }

    pub async fn init_with_native_client(native: &NativeClient) -> UtxoRpcResult<UtxoAddressScanner> {
        const STEP: u64 = 100;

        let non_empty_addresses = native
            .list_all_transactions(STEP)
            .compat()
            .await?
            .into_iter()
            .map(|tx_item| tx_item.address)
            .collect();
        Ok(UtxoAddressScanner::Native { non_empty_addresses })
    }
}

/// Contains lists of mature and immature UTXOs.
#[derive(Debug, Default)]
pub struct MatureUnspentList {
    mature: Vec<UnspentInfo>,
    immature: Vec<UnspentInfo>,
}

impl MatureUnspentList {
    #[inline]
    pub fn with_capacity(capacity: usize) -> MatureUnspentList {
        MatureUnspentList {
            mature: Vec::with_capacity(capacity),
            immature: Vec::with_capacity(capacity),
        }
    }

    #[inline]
    pub fn new_mature(mature: Vec<UnspentInfo>) -> MatureUnspentList {
        MatureUnspentList {
            mature,
            immature: Vec::new(),
        }
    }

    #[inline]
    pub fn only_mature(self) -> Vec<UnspentInfo> { self.mature }

    #[inline]
    pub fn to_coin_balance(&self, decimals: u8) -> CoinBalance {
        let fold = |acc: BigDecimal, x: &UnspentInfo| acc + big_decimal_from_sat_unsigned(x.value, decimals);
        CoinBalance {
            spendable: self.mature.iter().fold(BigDecimal::default(), fold),
            unspendable: self.immature.iter().fold(BigDecimal::default(), fold),
        }
    }
}

/// The error text while the Electrum servers of a UTXO coin disagree about the chain (CRD ch.38 R38.6.4o item 12),
/// `None` for a coin without an Electrum client.
pub(crate) fn electrum_chain_disagreement(fields: &UtxoCoinFields) -> Option<String> {
    match &fields.rpc_client {
        UtxoRpcClientEnum::Electrum(client) => client.chain_disagreement(),
        _ => None,
    }
}

#[async_trait]
#[cfg_attr(test, mockable)]
pub trait UtxoCommonOps:
    AsRef<UtxoCoinFields> + UtxoTxGenerationOps + UtxoTxBroadcastOps + Clone + Send + Sync + 'static
{
    /// The per-kilobyte HTLC spend fee of `tx_size` bytes. It fails for a ZIP 317 coin, whose spend fee depends
    /// on the shape of the spend: see `utxo_common::get_htlc_spend_fee_for_shape`.
    async fn get_htlc_spend_fee(&self, tx_size: u64) -> UtxoRpcResult<u64>;

    fn addresses_from_script(&self, script: &Script) -> Result<Vec<Address>, String>;

    fn denominate_satoshis(&self, satoshi: i64) -> f64;

    /// Get a public key that matches [`PrivKeyPolicy::KeyPair`].
    ///
    /// # Fail
    ///
    /// The method is expected to fail if [`UtxoCoinFields::priv_key_policy`] is [`PrivKeyPolicy::HardwareWallet`].
    /// It's worth adding a method like `my_public_key_der_path`
    /// that takes a derivation path from which we derive the corresponding public key.
    fn my_public_key(&self) -> Result<&Public, MmError<UnexpectedDerivationMethod>>;

    /// Try to parse address from string using specified on asset enable format,
    /// and if it failed inform user that he used a wrong format.
    fn address_from_str(&self, address: &str) -> Result<Address, String>;

    async fn get_current_mtp(&self) -> UtxoRpcResult<u32>;

    /// Check if the output is spendable (is not coinbase or it has enough confirmations).
    fn is_unspent_mature(&self, output: &RpcTransaction) -> bool;

    /// Calculates interest of the specified transaction.
    /// Please note, this method has to be used for KMD transactions only.
    async fn calc_interest_of_tx(&self, tx: &UtxoTx, input_transactions: &mut HistoryUtxoTxMap) -> UtxoRpcResult<u64>;

    /// Try to get a `HistoryUtxoTx` transaction from `utxo_tx_map` or try to request it from Rpc client.
    async fn get_mut_verbose_transaction_from_map_or_rpc<'a, 'b>(
        &'a self,
        tx_hash: H256Json,
        utxo_tx_map: &'b mut HistoryUtxoTxMap,
    ) -> UtxoRpcResult<&'b mut HistoryUtxoTx>;

    #[allow(clippy::too_many_arguments)]
    async fn p2sh_spending_tx(
        &self,
        prev_transaction: UtxoTx,
        redeem_script: Bytes,
        outputs: Vec<TransactionOutput>,
        script_data: Script,
        sequence: u32,
        lock_time: u32,
        keypair: &KeyPair,
    ) -> Result<UtxoTx, String>;

    /// Loads verbose transactions from cache or requests it using RPC client.
    fn get_verbose_transactions_from_cache_or_rpc(
        &self,
        tx_ids: HashSet<H256Json>,
    ) -> UtxoRpcFut<HashMap<H256Json, VerboseTransactionFrom>>;

    async fn preimage_trade_fee_required_to_send_outputs(
        &self,
        outputs: Vec<TransactionOutput>,
        fee_policy: FeePolicy,
        gas_fee: Option<u64>,
        stage: &FeeApproxStage,
    ) -> TradePreimageResult<BigDecimal>;

    /// Increase the given `dynamic_fee` according to the fee approximation `stage`.
    /// The method is used to predict a possible increase in dynamic fee.
    fn increase_dynamic_fee_by_stage(&self, dynamic_fee: u64, stage: &FeeApproxStage) -> u64;

    async fn p2sh_tx_locktime(&self, htlc_locktime: u32) -> Result<u32, MmError<UtxoRpcError>>;

    fn addr_format(&self) -> &UtxoAddressFormat;

    fn addr_format_for_standard_scripts(&self) -> UtxoAddressFormat;

    fn address_from_pubkey(&self, pubkey: &Public) -> Address;

    fn address_from_extended_pubkey(&self, extended_pubkey: &Secp256k1ExtendedPublicKey) -> Address {
        let pubkey = Public::Compressed(H264::from(extended_pubkey.public_key().serialize()));
        self.address_from_pubkey(&pubkey)
    }

    /// The coins whose places this coin's ledger of chain places holds (`chain_room::LedgerScope`): a coin of its
    /// own unless the coin says otherwise.
    fn chain_ledger_scope(&self) -> chain_room::LedgerScope {
        chain_room::LedgerScope::coin(&self.as_ref().conf.ticker)
    }
}

#[async_trait]
#[cfg_attr(test, mockable)]
pub trait GetUtxoListOps {
    /// Returns available unspents in spending order ([`UnspentConfirmation`] order, ascending by value inside each
    /// state)
    /// + `RecentlySpentOutPoints` MutexGuard for further interaction (e.g. to add new transaction to it).
    /// The function uses either [`GetUtxoListOps::get_all_unspent_ordered_list`] or [`GetUtxoListOps::get_mature_unspent_ordered_list`]
    /// depending on the coin configuration.
    async fn get_unspent_ordered_list(
        &self,
        address: &Address,
    ) -> UtxoRpcResult<(Vec<UnspentInfo>, RecentlySpentOutPointsGuard<'_>)>;

    /// Returns available unspents in spending order ([`UnspentConfirmation`] order, ascending by value inside each
    /// state)
    /// + `RecentlySpentOutPoints` MutexGuard for further interaction (e.g. to add new transaction to it).
    ///
    /// # Important
    ///
    /// The function doesn't check if the unspents are mature or immature.
    /// Consider using [`GetUtxoListOps::get_unspent_ordered_list`] instead.
    async fn get_all_unspent_ordered_list(
        &self,
        address: &Address,
    ) -> UtxoRpcResult<(Vec<UnspentInfo>, RecentlySpentOutPointsGuard<'_>)>;

    /// Returns available mature and immature unspents in spending order ([`UnspentConfirmation`] order, ascending by
    /// value inside each state)
    /// + `RecentlySpentOutPoints` MutexGuard for further interaction (e.g. to add new transaction to it).
    ///
    /// # Important
    ///
    /// The function may request extra data using RPC to check each unspent output whether it's mature or not.
    /// It may be overhead in some cases, so consider using [`GetUtxoListOps::get_unspent_ordered_list`] instead.
    async fn get_mature_unspent_ordered_list(
        &self,
        address: &Address,
    ) -> UtxoRpcResult<(MatureUnspentList, RecentlySpentOutPointsGuard<'_>)>;
}

#[async_trait]
#[cfg_attr(test, mockable)]
pub trait GetUtxoMapOps {
    /// Returns available unspents in spending order ([`UnspentConfirmation`] order, ascending by value inside each
    /// state) for every given `addresses`
    /// + `RecentlySpentOutPoints` MutexGuard for further interaction (e.g. to add new transaction to it).
    /// The function uses either [`GetUtxoMapOps::get_all_unspent_ordered_map`] or [`GetUtxoMapOps::get_mature_unspent_ordered_map`]
    /// depending on the coin configuration.
    async fn get_unspent_ordered_map(
        &self,
        addresses: Vec<Address>,
    ) -> UtxoRpcResult<(UnspentMap, RecentlySpentOutPointsGuard<'_>)>;

    /// Returns available unspents in spending order ([`UnspentConfirmation`] order, ascending by value inside each
    /// state) for every given `addresses`
    /// + `RecentlySpentOutPoints` MutexGuard for further interaction (e.g. to add new transaction to it).
    ///
    /// # Important
    ///
    /// The function doesn't check if the unspents are mature or immature.
    /// Consider using [`GetUtxoMapOps::get_unspent_ordered_map`] instead.
    async fn get_all_unspent_ordered_map(
        &self,
        addresses: Vec<Address>,
    ) -> UtxoRpcResult<(UnspentMap, RecentlySpentOutPointsGuard<'_>)>;

    /// Returns available mature and immature unspents in spending order ([`UnspentConfirmation`] order, ascending by
    /// value inside each state) for every given `addresses`
    /// + `RecentlySpentOutPoints` MutexGuard for further interaction (e.g. to add new transaction to it).
    ///
    /// # Important
    ///
    /// The function may request extra data using RPC to check each unspent output whether it's mature or not.
    /// It may be overhead in some cases, so consider using [`GetUtxoMapOps::get_unspent_ordered_map`] instead.
    async fn get_mature_unspent_ordered_map(
        &self,
        addresses: Vec<Address>,
    ) -> UtxoRpcResult<(MatureUnspentMap, RecentlySpentOutPointsGuard<'_>)>;
}

#[async_trait]
pub trait UtxoStandardOps {
    /// Gets tx details by hash requesting the coin RPC if required.
    /// * `input_transactions` - the cache of the already requested transactions.
    async fn tx_details_by_hash(
        &self,
        hash: &[u8],
        input_transactions: &mut HistoryUtxoTxMap,
    ) -> Result<TransactionDetails, utxo_common::TxDetailsByHashError>;

    async fn request_tx_history(&self, metrics: MetricsArc) -> RequestTxHistoryResult;

    /// Calculate the KMD rewards and re-calculate the transaction fee
    /// if the specified `tx_details` was generated without considering the KMD rewards.
    /// Please note, this method has to be used for KMD transactions only.
    async fn update_kmd_rewards(
        &self,
        tx_details: &mut TransactionDetails,
        input_transactions: &mut HistoryUtxoTxMap,
    ) -> UtxoRpcResult<()>;
}

#[derive(Clone, Debug)]
pub struct UtxoArc(Arc<UtxoCoinFields>);
impl Deref for UtxoArc {
    type Target = UtxoCoinFields;
    fn deref(&self) -> &UtxoCoinFields { &*self.0 }
}

impl From<UtxoCoinFields> for UtxoArc {
    fn from(coin: UtxoCoinFields) -> UtxoArc { UtxoArc::new(coin) }
}

impl From<Arc<UtxoCoinFields>> for UtxoArc {
    fn from(arc: Arc<UtxoCoinFields>) -> UtxoArc { UtxoArc(arc) }
}

impl UtxoArc {
    pub fn new(fields: UtxoCoinFields) -> UtxoArc { UtxoArc(Arc::new(fields)) }

    pub fn with_arc(inner: Arc<UtxoCoinFields>) -> UtxoArc { UtxoArc(inner) }

    /// Returns weak reference to the inner UtxoCoinFields
    pub fn downgrade(&self) -> UtxoWeak {
        let weak = Arc::downgrade(&self.0);
        UtxoWeak(weak)
    }
}

#[derive(Clone, Debug)]
pub struct UtxoWeak(Weak<UtxoCoinFields>);

impl From<Weak<UtxoCoinFields>> for UtxoWeak {
    fn from(weak: Weak<UtxoCoinFields>) -> Self { UtxoWeak(weak) }
}

impl UtxoWeak {
    pub fn upgrade(&self) -> Option<UtxoArc> { self.0.upgrade().map(UtxoArc::from) }
}

// We can use a shared UTXO lock for all UTXO coins at 1 time.
// It's highly likely that we won't experience any issues with it as we won't need to send "a lot" of transactions concurrently.
lazy_static! {
    pub static ref UTXO_LOCK: AsyncMutex<()> = AsyncMutex::new(());
}

#[derive(Debug, Display)]
pub enum GenerateTxError {
    #[display(
        fmt = "Couldn't generate tx from empty UTXOs set, required no less than {} satoshis",
        required
    )]
    EmptyUtxoSet { required: u64 },
    #[display(fmt = "Couldn't generate tx with empty output set")]
    EmptyOutputs,
    #[display(fmt = "Output value {} less than dust {}", value, dust)]
    OutputValueLessThanDust { value: u64, dust: u64 },
    #[display(
        fmt = "Output {} value {} is too small, required no less than {}",
        output_idx,
        output_value,
        required
    )]
    DeductFeeFromOutputFailed {
        output_idx: usize,
        output_value: u64,
        required: u64,
    },
    #[display(
        fmt = "Sum of input values {} is too small, required no less than {}",
        sum_utxos,
        required
    )]
    NotEnoughUtxos { sum_utxos: u64, required: u64 },
    #[display(fmt = "Transport error: {}", _0)]
    Transport(String),
    #[display(fmt = "Internal error: {}", _0)]
    Internal(String),
}

impl From<JsonRpcError> for GenerateTxError {
    fn from(rpc_err: JsonRpcError) -> Self { GenerateTxError::Transport(rpc_err.to_string()) }
}

impl From<UtxoRpcError> for GenerateTxError {
    fn from(e: UtxoRpcError) -> Self {
        match e {
            UtxoRpcError::Transport(rpc) | UtxoRpcError::ResponseParseError(rpc) => {
                GenerateTxError::Transport(rpc.to_string())
            },
            UtxoRpcError::InvalidResponse(error) => GenerateTxError::Transport(error),
            UtxoRpcError::Internal(error) => GenerateTxError::Internal(error),
        }
    }
}

impl From<NumConversError> for GenerateTxError {
    fn from(e: NumConversError) -> Self { GenerateTxError::Internal(e.to_string()) }
}

pub enum RequestTxHistoryResult {
    /// The listing, and the tip height by which it may be judged for the absence rule (CRD ch.38 §38.5C, D38.5C.1
    /// status note): `Some` only when the listing is complete and the server that answered it was up to date at that
    /// moment and the coin's servers did not disagree about the chain (a native daemon is the single server, so only
    /// the tip is needed). `None`: the rows are used as before, but the listing neither marks nor removes a row.
    Ok(Vec<(H256Json, u64)>, Option<u64>),
    Retry {
        error: String,
    },
    HistoryTooLarge,
    CriticalError(String),
}

#[derive(Clone)]
pub enum VerboseTransactionFrom {
    Cache(RpcTransaction),
    Rpc(RpcTransaction),
}

impl VerboseTransactionFrom {
    #[inline]
    fn to_inner(&self) -> &RpcTransaction {
        match self {
            VerboseTransactionFrom::Rpc(tx) | VerboseTransactionFrom::Cache(tx) => tx,
        }
    }
}

pub fn compressed_key_pair_from_bytes(raw: &[u8], prefix: u8, checksum_type: ChecksumType) -> Result<KeyPair, String> {
    if raw.len() != 32 {
        return ERR!("Invalid raw priv key len {}", raw.len());
    }

    let private = Private {
        prefix,
        compressed: true,
        secret: Secret::from(raw),
        checksum_type,
    };
    Ok(try_s!(KeyPair::from_private(private)))
}

pub fn compressed_pub_key_from_priv_raw(raw_priv: &[u8], sum_type: ChecksumType) -> Result<H264, String> {
    let key_pair: KeyPair = try_s!(compressed_key_pair_from_bytes(raw_priv, 0, sum_type));
    Ok(H264::from(&**key_pair.public()))
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct UtxoFeeDetails {
    pub coin: Option<String>,
    pub amount: BigDecimal,
}

#[cfg(not(target_arch = "wasm32"))]
// https://github.com/KomodoPlatform/komodo/blob/master/zcutil/fetch-params.sh#L5
// https://github.com/KomodoPlatform/komodo/blob/master/zcutil/fetch-params.bat#L4
pub fn zcash_params_path() -> Result<PathBuf, String> {
    if cfg!(windows) {
        // >= Vista: c:\Users\$username\AppData\Roaming
        Ok(roaming_app_data_dir()?.join("ZcashParams"))
    } else if cfg!(target_os = "macos") {
        let home = home_dir().ok_or_else(|| HOME_DIR_NOT_FOUND.to_owned())?;
        Ok(home.join("Library").join("Application Support").join("ZcashParams"))
    } else {
        let home = home_dir().ok_or_else(|| HOME_DIR_NOT_FOUND.to_owned())?;
        Ok(home.join(".zcash-params"))
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub fn coin_daemon_data_dir(name: &str, is_asset_chain: bool) -> Result<PathBuf, String> {
    // komodo/util.cpp/GetDefaultDataDir
    let mut data_dir = match dirs::home_dir() {
        Some(hd) => hd,
        None => Path::new("/").to_path_buf(),
    };

    if cfg!(windows) {
        // >= Vista: c:\Users\$username\AppData\Roaming
        data_dir = roaming_app_data_dir()?;
        if is_asset_chain {
            data_dir.push("Komodo");
        } else {
            data_dir.push(first_char_to_upper(name));
        }
    } else if cfg!(target_os = "macos") {
        data_dir.push("Library");
        data_dir.push("Application Support");
        if is_asset_chain {
            data_dir.push("Komodo");
        } else {
            data_dir.push(first_char_to_upper(name));
        }
    } else if is_asset_chain {
        data_dir.push(".komodo");
    } else {
        data_dir.push(format!(".{}", name));
    }

    if is_asset_chain {
        data_dir.push(name)
    };
    Ok(data_dir)
}

/// Electrum protocol version verifier.
/// The structure is used to handle the `on_connected` event and notify `electrum_version_loop`.
struct ElectrumProtoVerifier {
    on_connect_tx: mpsc::UnboundedSender<String>,
}

impl ElectrumProtoVerifier {
    fn into_shared(self) -> RpcTransportEventHandlerShared { Arc::new(self) }
}

impl RpcTransportEventHandler for ElectrumProtoVerifier {
    fn debug_info(&self) -> String { "ElectrumProtoVerifier".into() }

    fn on_outgoing_request(&self, _data: &[u8]) {}

    fn on_incoming_response(&self, _data: &[u8]) {}

    fn on_connected(&self, address: String) -> Result<(), String> {
        try_s!(self.on_connect_tx.unbounded_send(address));
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UtxoMergeParams {
    pub merge_at: usize,
    #[serde(default = "common::ten_f64")]
    pub check_every: f64,
    #[serde(default = "common::one_hundred")]
    pub max_merge_at_once: usize,
}

/// The Bitcoin difficulty-retarget interval, in blocks. It is also the maximum
/// number of headers fetched per sync request (a single fetch never spans more
/// than one retarget window) and the lower bound a configured
/// `max_stored_block_headers` must exceed on a retargeting chain.
pub const DIFFICULTY_RETARGET_INTERVAL: u64 = 2016;

/// Chain difficulty-algorithm / header chain-variant selector accepted in the
/// `spv_conf.validation_params.difficulty_algorithm` field. The string values
/// are dictated interop and must be accepted verbatim.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub enum DifficultyAlgorithm {
    #[serde(rename = "Bitcoin Mainnet")]
    BitcoinMainnet,
    #[serde(rename = "Bitcoin Testnet")]
    BitcoinTestnet,
}

/// The trusted anchor (`spv_conf.starting_block_header`): the height/header from
/// which header sync and validation begin. Field names are dictated interop.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SPVBlockHeader {
    pub height: u64,
    /// Block hash in the usual displayed (big-endian) hex form.
    pub hash: String,
    pub time: u32,
    pub bits: u32,
}

/// How fetched headers are validated (`spv_conf.validation_params`). When the
/// whole object is omitted, headers are stored without proof-of-work /
/// difficulty validation (trusted-RPC mode).
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SPVValidationParams {
    pub difficulty_check: bool,
    pub constant_difficulty: bool,
    #[serde(default)]
    pub difficulty_algorithm: Option<DifficultyAlgorithm>,
}

/// The optional SPV configuration object supplied at coin-activation time under
/// the coin's `conf` at the key `spv_conf`. Field names are dictated interop and
/// are accepted verbatim from third-party coin-config files.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SPVConf {
    pub starting_block_header: SPVBlockHeader,
    #[serde(default)]
    pub max_stored_block_headers: Option<NonZeroU64>,
    #[serde(default)]
    pub validation_params: Option<SPVValidationParams>,
}

impl SPVConf {
    /// Static activation-time validation of the SPV configuration (R37.1.3).
    /// The RPC-anchor match is performed separately at sync start.
    pub fn validate(&self) -> Result<(), String> {
        if let Some(SPVValidationParams {
            difficulty_algorithm: Some(algorithm),
            ..
        }) = &self.validation_params
        {
            match algorithm {
                DifficultyAlgorithm::BitcoinMainnet => {
                    if self.starting_block_header.height % DIFFICULTY_RETARGET_INTERVAL != 0 {
                        return Err(format!(
                            "starting_block_header height '{}' must be a multiple of the difficulty-retarget \
                             interval ({})",
                            self.starting_block_header.height, DIFFICULTY_RETARGET_INTERVAL
                        ));
                    }
                    if let Some(max_stored) = self.max_stored_block_headers {
                        if max_stored.get() <= DIFFICULTY_RETARGET_INTERVAL {
                            return Err(format!(
                                "max_stored_block_headers '{}' must be greater than the difficulty-retarget \
                                 interval ({})",
                                max_stored.get(),
                                DIFFICULTY_RETARGET_INTERVAL
                            ));
                        }
                    }
                },
                DifficultyAlgorithm::BitcoinTestnet => {
                    return Err("'Bitcoin Testnet' difficulty algorithm is not currently supported".to_string());
                },
            }
        }
        Ok(())
    }

    /// Whether each header's proof-of-work / difficulty is validated. False in
    /// trusted-RPC mode (no `validation_params`).
    pub fn difficulty_check(&self) -> bool {
        self.validation_params
            .as_ref()
            .map(|params| params.difficulty_check)
            .unwrap_or(false)
    }

    /// Whether the chain uses a fixed (non-retargeting) difficulty.
    pub fn constant_difficulty(&self) -> bool {
        self.validation_params
            .as_ref()
            .map(|params| params.constant_difficulty)
            .unwrap_or(false)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
// The public docs and the reference release disagree on which of these fields are required. Reloaded follows the
// reference: `utxo_merge_params`, `gap_limit`, `min_addresses_number` and `scan_policy` are optional (the QTUM
// page marks the last three required), `requires_notarization` defaults from the coin configuration (the docs
// say `true`), and the duplicate `tx_history` rows of the docs resolve to `false` (CRD ch.55 R55.5.10, R55.7.1,
// R55.8.3).
pub struct UtxoActivationParams {
    pub mode: UtxoRpcMode,
    pub utxo_merge_params: Option<UtxoMergeParams>,
    #[serde(default)]
    pub tx_history: bool,
    pub required_confirmations: Option<u64>,
    pub requires_notarization: Option<bool>,
    pub address_format: Option<UtxoAddressFormat>,
    pub gap_limit: Option<u32>,
    /// Minimum number of known external addresses to expose for every HD account.
    #[serde(default)]
    pub min_addresses_number: Option<u32>,
    #[serde(default)]
    pub scan_policy: EnableCoinScanPolicy,
    #[serde(default = "PrivKeyActivationPolicy::context_priv_key")]
    pub priv_key_policy: PrivKeyActivationPolicy,
    /// The flag determines whether to use mature unspent outputs *only* to generate transactions.
    /// https://github.com/KomodoPlatform/atomicDEX-API/issues/1181
    pub check_utxo_maturity: Option<bool>,
    /// The HD address the coin uses for swaps. Defaults to account 0, the external chain and address 0.
    #[serde(default)]
    pub path_to_address: Option<PathToAddress>,
    /// The one node whose answer a swap-evidence read takes alone (CRD ch.51 R100 item 2). It must be in the node
    /// list; in the native mode only the daemon's own address is accepted.
    #[serde(default)]
    pub swap_evidence_node: Option<String>,
    /// Native mode only: whether activation must reach the coin's daemon (default `true`). With `true` activation
    /// chooses the daemon's wallet and checks the node's own address in it, and fails when the daemon cannot be
    /// asked. With `false` activation sends the daemon no request; the choice and the check run at the first
    /// request that reaches the daemon, and are tried again by each request until they succeed.
    #[serde(
        default = "require_local_daemon_default",
        deserialize_with = "deserialize_require_local_daemon"
    )]
    pub require_local_daemon: bool,
}

fn require_local_daemon_default() -> bool { true }

/// The text of the refusal of a `require_local_daemon` that is not a boolean.
pub const REQUIRE_LOCAL_DAEMON_NOT_BOOLEAN: &str = "'require_local_daemon' must be true or false";

fn deserialize_require_local_daemon<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match <Json as serde::Deserialize>::deserialize(deserializer)? {
        Json::Bool(value) => Ok(value),
        _ => Err(serde::de::Error::custom(REQUIRE_LOCAL_DAEMON_NOT_BOOLEAN)),
    }
}

#[derive(Debug, Display)]
pub enum UtxoFromLegacyReqErr {
    #[display(fmt = "{}", REQUIRE_LOCAL_DAEMON_NOT_BOOLEAN)]
    InvalidRequireLocalDaemon,
    UnexpectedMethod,
    InvalidElectrumServers(json::Error),
    InvalidMergeParams(json::Error),
    InvalidBlockHeaderVerificationParams(json::Error),
    InvalidRequiredConfs(json::Error),
    InvalidRequiresNota(json::Error),
    InvalidAddressFormat(json::Error),
    InvalidCheckUtxoMaturity(json::Error),
    InvalidScanPolicy(json::Error),
    InvalidPrivKeyPolicy(json::Error),
    InvalidSwapEvidenceNode(json::Error),
    #[display(fmt = "Invalid 'min_connected': {}", _0)]
    InvalidMinConnected(json::Error),
    #[display(fmt = "Invalid 'max_connected': {}", _0)]
    InvalidMaxConnected(json::Error),
    /// Electrum connection settings that cannot be used (CRD ch. 55 R55.4.3, R55.5.14).
    #[display(fmt = "Unusable Electrum connection settings: {}", _0)]
    UnusableElectrumConnectionSettings(&'static str),
}

impl UtxoActivationParams {
    pub fn from_legacy_req(req: &Json) -> Result<Self, MmError<UtxoFromLegacyReqErr>> {
        let mode = match req["method"].as_str() {
            Some("enable") => UtxoRpcMode::Native,
            Some("electrum") => {
                let servers =
                    json::from_value(req["servers"].clone()).map_to_mm(UtxoFromLegacyReqErr::InvalidElectrumServers)?;
                // Absent or `null` leaves the defaults: at least one connection, at most one per server.
                let min_connected = json::from_value(req["min_connected"].clone())
                    .map_to_mm(UtxoFromLegacyReqErr::InvalidMinConnected)?;
                let max_connected = json::from_value(req["max_connected"].clone())
                    .map_to_mm(UtxoFromLegacyReqErr::InvalidMaxConnected)?;
                let mode = UtxoRpcMode::Electrum {
                    servers,
                    min_connected,
                    max_connected,
                };
                if let Some(reason) = mode.electrum_connection_settings_error() {
                    return MmError::err(UtxoFromLegacyReqErr::UnusableElectrumConnectionSettings(reason));
                }
                mode
            },
            _ => return MmError::err(UtxoFromLegacyReqErr::UnexpectedMethod),
        };
        let utxo_merge_params =
            json::from_value(req["utxo_merge_params"].clone()).map_to_mm(UtxoFromLegacyReqErr::InvalidMergeParams)?;

        let tx_history = req["tx_history"].as_bool().unwrap_or_default();
        let required_confirmations = json::from_value(req["required_confirmations"].clone())
            .map_to_mm(UtxoFromLegacyReqErr::InvalidRequiredConfs)?;
        let requires_notarization = json::from_value(req["requires_notarization"].clone())
            .map_to_mm(UtxoFromLegacyReqErr::InvalidRequiresNota)?;
        let address_format =
            json::from_value(req["address_format"].clone()).map_to_mm(UtxoFromLegacyReqErr::InvalidAddressFormat)?;
        let check_utxo_maturity = json::from_value(req["check_utxo_maturity"].clone())
            .map_to_mm(UtxoFromLegacyReqErr::InvalidCheckUtxoMaturity)?;
        let scan_policy = json::from_value::<Option<EnableCoinScanPolicy>>(req["scan_policy"].clone())
            .map_to_mm(UtxoFromLegacyReqErr::InvalidScanPolicy)?
            .unwrap_or_default();
        let priv_key_policy = json::from_value::<Option<PrivKeyActivationPolicy>>(req["priv_key_policy"].clone())
            .map_to_mm(UtxoFromLegacyReqErr::InvalidPrivKeyPolicy)?
            .unwrap_or(PrivKeyActivationPolicy::IguanaPrivKey);
        let swap_evidence_node = json::from_value(req["swap_evidence_node"].clone())
            .map_to_mm(UtxoFromLegacyReqErr::InvalidSwapEvidenceNode)?;
        // Absent means `true`; anything but a boolean is refused (a `null` is not a boolean).
        let require_local_daemon = match req.get("require_local_daemon") {
            None => true,
            Some(Json::Bool(value)) => *value,
            Some(_) => return MmError::err(UtxoFromLegacyReqErr::InvalidRequireLocalDaemon),
        };

        Ok(UtxoActivationParams {
            mode,
            utxo_merge_params,
            tx_history,
            required_confirmations,
            requires_notarization,
            address_format,
            gap_limit: None,
            min_addresses_number: None,
            scan_policy,
            priv_key_policy,
            check_utxo_maturity,
            path_to_address: None,
            swap_evidence_node,
            require_local_daemon,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "rpc", content = "rpc_data")]
pub enum UtxoRpcMode {
    Native,
    Electrum {
        servers: Vec<ElectrumRpcRequest>,
        #[serde(default)]
        min_connected: Option<usize>,
        #[serde(default)]
        max_connected: Option<usize>,
    },
}

impl UtxoRpcMode {
    /// Why the Electrum connection settings cannot be used, if they cannot (CRD ch. 55 R55.5.14): no server,
    /// `min_connected` or `max_connected` below 1, or `min_connected` above `max_connected`.
    /// Always `None` in the native mode. Shared by the legacy and the task-based activation.
    pub fn electrum_connection_settings_error(&self) -> Option<&'static str> {
        let UtxoRpcMode::Electrum {
            servers,
            min_connected,
            max_connected,
        } = self
        else {
            return None;
        };
        if servers.is_empty() {
            return Some("no server is configured");
        }
        if *min_connected == Some(0) {
            return Some("'min_connected' must be at least 1");
        }
        if *max_connected == Some(0) {
            return Some("'max_connected' must be at least 1");
        }
        match (min_connected, max_connected) {
            (Some(min_connected), Some(max_connected)) if min_connected > max_connected => {
                Some("'min_connected' must not exceed 'max_connected'")
            },
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct ElectrumBuilderArgs {
    pub spawn_ping: bool,
    pub negotiate_version: bool,
    pub collect_metrics: bool,
}

impl Default for ElectrumBuilderArgs {
    fn default() -> Self {
        ElectrumBuilderArgs {
            spawn_ping: true,
            negotiate_version: true,
            collect_metrics: true,
        }
    }
}

#[derive(Debug)]
pub struct UtxoHDWallet {
    pub hd_wallet_storage: HDWalletCoinStorage,
    pub address_format: UtxoAddressFormat,
    /// Derivation path of the coin.
    /// This derivation path consists of `purpose` and `coin_type` only
    /// where the full `BIP44` address has the following structure:
    /// `m/purpose'/coin_type'/account'/change/address_index`.
    pub derivation_path: HDPathToCoin,
    /// User accounts.
    pub accounts: HDAccountsMutex<UtxoHDAccount>,
    pub gap_limit: u32,
}

impl HDWalletOps for UtxoHDWallet {
    type HDAccount = UtxoHDAccount;

    fn coin_type(&self) -> u32 { self.derivation_path.coin_type() }

    fn gap_limit(&self) -> u32 { self.gap_limit }

    fn get_accounts_mutex(&self) -> &HDAccountsMutex<Self::HDAccount> { &self.accounts }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UtxoHDAccount {
    pub account_id: u32,
    /// [Extended public key](https://learnmeabitcoin.com/technical/extended-keys) that corresponds to the derivation path:
    /// `m/purpose'/coin_type'/account'`.
    pub extended_pubkey: Secp256k1ExtendedPublicKey,
    /// [`UtxoHDWallet::derivation_path`] derived by [`UtxoHDAccount::account_id`].
    pub account_derivation_path: HDPathToAccount,
    /// The number of addresses that we know have been used by the user.
    /// This is used in order not to check the transaction history for each address,
    /// but to request the balance of addresses whose index is less than `address_number`.
    pub external_addresses_number: u32,
    pub internal_addresses_number: u32,
}

impl HDAccountOps for UtxoHDAccount {
    fn known_addresses_number(&self, chain: Bip44Chain) -> MmResult<u32, InvalidBip44ChainError> {
        match chain {
            Bip44Chain::External => Ok(self.external_addresses_number),
            Bip44Chain::Internal => Ok(self.internal_addresses_number),
        }
    }

    fn account_derivation_path(&self) -> DerivationPath { self.account_derivation_path.to_derivation_path() }

    fn account_id(&self) -> u32 { self.account_id }
}

impl UtxoHDAccount {
    pub fn try_from_storage_item(
        wallet_der_path: &HDPathToCoin,
        account_info: &HDAccountStorageItem,
    ) -> HDWalletStorageResult<UtxoHDAccount> {
        const ACCOUNT_CHILD_HARDENED: bool = true;

        let account_child = ChildNumber::new(account_info.account_id, ACCOUNT_CHILD_HARDENED)?;
        let account_derivation_path = wallet_der_path
            .derive(account_child)
            .map_to_mm(Bip44DerPathError::from)
            .mm_err(Into::into)?;
        let extended_pubkey = Secp256k1ExtendedPublicKey::from_str(&account_info.account_xpub)?;
        Ok(UtxoHDAccount {
            account_id: account_info.account_id,
            extended_pubkey,
            account_derivation_path,
            external_addresses_number: account_info.external_addresses_number,
            internal_addresses_number: account_info.internal_addresses_number,
        })
    }

    pub fn to_storage_item(&self) -> HDAccountStorageItem {
        HDAccountStorageItem {
            account_id: self.account_id,
            account_xpub: self.extended_pubkey.to_string(bip32::Prefix::XPUB),
            external_addresses_number: self.external_addresses_number,
            internal_addresses_number: self.internal_addresses_number,
        }
    }
}

/// Function calculating KMD interest
/// https://komodoplatform.atlassian.net/wiki/spaces/KPSD/pages/71729215/What+is+the+5+Komodo+Stake+Reward
/// https://github.com/KomodoPlatform/komodo/blob/master/src/komodo_interest.h
fn kmd_interest(
    height: Option<u64>,
    value: u64,
    lock_time: u64,
    current_time: u64,
) -> Result<u64, KmdRewardsNotAccruedReason> {
    const KOMODO_ENDOFERA: u64 = 7_777_777;
    const LOCKTIME_THRESHOLD: u64 = 500_000_000;
    /// KIP-0001 ("Reduce the KMD Active User Reward") dPoW Season-7 hard-fork
    /// height. A UTXO confirmed at or after this height has its reward
    /// divided by 500 (CRD ch.38 R38.4.1 step 6). The reduction is keyed on
    /// the height of the UTXO being spent, not on the current chain height
    /// or the height of the spending transaction.
    const KIP_0001_HARDFORK_HEIGHT: u64 = 3_484_958;

    // value must be at least 10 KMD
    if value < 1_000_000_000 {
        return Err(KmdRewardsNotAccruedReason::UtxoAmountLessThanTen);
    }
    // locktime must be set
    if lock_time == 0 {
        return Err(KmdRewardsNotAccruedReason::LocktimeNotSet);
    }
    // interest doesn't accrue for lock_time < 500_000_000
    if lock_time < LOCKTIME_THRESHOLD {
        return Err(KmdRewardsNotAccruedReason::LocktimeLessThanThreshold);
    }
    let height = match height {
        Some(h) => h,
        None => return Err(KmdRewardsNotAccruedReason::TransactionInMempool), // consider that the transaction is not mined yet
    };
    // interest will stop accrue after block 7_777_777
    if height >= KOMODO_ENDOFERA {
        return Err(KmdRewardsNotAccruedReason::UtxoHeightGreaterThanEndOfEra);
    };
    // current time must be greater than tx lock_time
    if current_time < lock_time {
        return Err(KmdRewardsNotAccruedReason::OneHourNotPassedYet);
    }

    let mut minutes = (current_time - lock_time) / 60;

    // at least 1 hour should pass
    if minutes < 60 {
        return Err(KmdRewardsNotAccruedReason::OneHourNotPassedYet);
    }

    // interest stop accruing after 1 year before block 1000000
    if minutes > 365 * 24 * 60 {
        minutes = 365 * 24 * 60
    };
    // interest stop accruing after 1 month past 1000000 block
    if height >= 1_000_000 && minutes > 31 * 24 * 60 {
        minutes = 31 * 24 * 60;
    }
    // next 2 lines ported as is from Komodo codebase
    minutes -= 59;
    let mut accrued = (value / 10_512_000) * minutes;

    // KIP-0001: the reward rate was cut 500x at the dPoW Season-7 hard fork.
    // This depends on the height of the UTXO being spent (`height`), not on
    // the current chain height.
    if height >= KIP_0001_HARDFORK_HEIGHT {
        accrued /= 500;
    }

    Ok(accrued)
}

fn kmd_interest_accrue_stop_at(height: u64, lock_time: u64) -> u64 {
    let seconds = if height < 1_000_000 {
        // interest stop accruing after 1 year before block 1000000
        365 * 24 * 60 * 60
    } else {
        // interest stop accruing after 1 month past 1000000 block
        31 * 24 * 60 * 60
    };

    lock_time + seconds
}

fn kmd_interest_accrue_start_at(lock_time: u64) -> u64 {
    let one_hour = 60 * 60;
    lock_time + one_hour
}

#[derive(Debug, Serialize, Eq, PartialEq)]
enum KmdRewardsNotAccruedReason {
    LocktimeNotSet,
    LocktimeLessThanThreshold,
    UtxoHeightGreaterThanEndOfEra,
    UtxoAmountLessThanTen,
    OneHourNotPassedYet,
    TransactionInMempool,
}

#[derive(Serialize)]
enum KmdRewardsAccrueInfo {
    Accrued(BigDecimal),
    NotAccruedReason(KmdRewardsNotAccruedReason),
}

#[derive(Serialize)]
pub struct KmdRewardsInfoElement {
    tx_hash: H256Json,
    #[serde(skip_serializing_if = "Option::is_none")]
    height: Option<u64>,
    /// The zero-based index of the output in the transaction’s list of outputs.
    output_index: u32,
    amount: BigDecimal,
    locktime: u64,
    /// Amount of accrued rewards.
    accrued_rewards: KmdRewardsAccrueInfo,
    /// Rewards start to accrue at this time for the given transaction.
    /// None if the rewards will not be accrued.
    #[serde(skip_serializing_if = "Option::is_none")]
    accrue_start_at: Option<u64>,
    /// Rewards stop to accrue at this time for the given transaction.
    /// None if the rewards will not be accrued.
    #[serde(skip_serializing_if = "Option::is_none")]
    accrue_stop_at: Option<u64>,
}

/// Get rewards info of unspent outputs.
/// The list is ordered by the output value.
pub async fn kmd_rewards_info<T: UtxoCommonOps>(coin: &T) -> Result<Vec<KmdRewardsInfoElement>, String> {
    if coin.as_ref().conf.ticker != "KMD" {
        return ERR!("rewards info can be obtained for KMD only");
    }

    let utxo = coin.as_ref();
    let my_address = try_s!(utxo.derivation_method.iguana_or_err());
    let rpc_client = &utxo.rpc_client;
    let mut unspents = try_s!(rpc_client.list_unspent(my_address, utxo.decimals).compat().await);
    // Reorder from highest to lowest unspent outputs.
    unspents.sort_unstable_by(|x, y| y.value.cmp(&x.value));

    let mut result = Vec::with_capacity(unspents.len());
    for unspent in unspents {
        let tx_hash: H256Json = unspent.outpoint.hash.reversed().into();
        let tx_info = try_s!(rpc_client.get_verbose_transaction(&tx_hash).compat().await);

        let value = unspent.value;
        let locktime = tx_info.locktime as u64;
        let current_time = try_s!(coin.get_current_mtp().await) as u64;
        let accrued_rewards = match kmd_interest(tx_info.height, value, locktime, current_time) {
            Ok(interest) => {
                KmdRewardsAccrueInfo::Accrued(big_decimal_from_sat(interest as i64, coin.as_ref().decimals))
            },
            Err(reason) => KmdRewardsAccrueInfo::NotAccruedReason(reason),
        };

        // `accrue_start_at` and `accrue_stop_at` should be None if the rewards will never be obtained for the given transaction
        let (accrue_start_at, accrue_stop_at) = match &accrued_rewards {
            KmdRewardsAccrueInfo::Accrued(_)
            | KmdRewardsAccrueInfo::NotAccruedReason(KmdRewardsNotAccruedReason::TransactionInMempool)
            | KmdRewardsAccrueInfo::NotAccruedReason(KmdRewardsNotAccruedReason::OneHourNotPassedYet) => {
                let start_at = Some(kmd_interest_accrue_start_at(locktime));
                let stop_at = tx_info
                    .height
                    .map(|height| kmd_interest_accrue_stop_at(height, locktime));
                (start_at, stop_at)
            },
            _ => (None, None),
        };

        result.push(KmdRewardsInfoElement {
            tx_hash,
            height: tx_info.height,
            output_index: unspent.outpoint.index,
            amount: big_decimal_from_sat(value as i64, coin.as_ref().decimals),
            locktime,
            accrued_rewards,
            accrue_start_at,
            accrue_stop_at,
        });
    }

    Ok(result)
}

/// Denominate BigDecimal amount of coin units to satoshis
pub fn sat_from_big_decimal(amount: &BigDecimal, decimals: u8) -> NumConversResult<u64> {
    (amount * BigDecimal::from(10u64.pow(decimals as u32)))
        .to_u64()
        .or_mm_err(|| {
            let err = format!("Could not get sat from amount {} with decimals {}", amount, decimals);
            NumConversError::new(err)
        })
}

const SWAP_V2_TREZOR_CONNECT_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone)]
struct ActiveUtxoAddress {
    address: Address,
    pubkey: Option<Public>,
    derivation_path: Option<DerivationPath>,
}

struct SwapV2TrezorProcessor;

#[async_trait]
impl TrezorRequestProcessor for SwapV2TrezorProcessor {
    type Error = String;

    async fn on_button_request(&self) -> MmResult<(), TrezorProcessingError<Self::Error>> { Ok(()) }

    async fn on_pin_request(&self) -> MmResult<TrezorPinMatrix3x3Response, TrezorProcessingError<Self::Error>> {
        MmError::err(TrezorProcessingError::ProcessorError(
            "hardware_wallet:user_cancelled_or_unavailable: Trezor PIN entry is unavailable in the UTXO Swap V2 signing path".to_owned(),
        ))
    }

    async fn on_passphrase_request(&self) -> MmResult<String, TrezorProcessingError<Self::Error>> {
        MmError::err(TrezorProcessingError::ProcessorError(
            "hardware_wallet:user_cancelled_or_unavailable: Trezor passphrase entry is unavailable in the UTXO Swap V2 signing path".to_owned(),
        ))
    }

    async fn on_ready(&self) -> MmResult<(), TrezorProcessingError<Self::Error>> { Ok(()) }
}

#[async_trait]
impl TrezorConnectProcessor for SwapV2TrezorProcessor {
    async fn on_connect(&self) -> MmResult<Duration, HwProcessingError<Self::Error>> {
        Ok(SWAP_V2_TREZOR_CONNECT_TIMEOUT)
    }

    async fn on_connected(&self) -> MmResult<(), HwProcessingError<Self::Error>> { Ok(()) }

    async fn on_connection_failed(&self) -> MmResult<(), HwProcessingError<Self::Error>> { Ok(()) }
}

async fn active_utxo_sender_address(coin: &UtxoCoinFields, context: &str) -> Result<ActiveUtxoAddress, String> {
    match (&coin.derivation_method, &coin.priv_key_policy) {
        (DerivationMethod::Iguana(address), PrivKeyPolicy::KeyPair(key_pair)) => Ok(ActiveUtxoAddress {
            address: address.clone(),
            pubkey: Some(*key_pair.public()),
            derivation_path: None,
        }),
        (DerivationMethod::Iguana(address), PrivKeyPolicy::HDWallet { activated_key, .. }) => Ok(ActiveUtxoAddress {
            address: address.clone(),
            pubkey: Some(*activated_key.public()),
            derivation_path: None,
        }),
        (DerivationMethod::Iguana(_), PrivKeyPolicy::Trezor) => Err(
            utxo_standard_swap_v2::trezor_v2_missing_derivation_metadata_error(context),
        ),
        (DerivationMethod::HDWallet(hd_wallet), _) => {
            let info = utxo_standard_swap_v2::enabled_hd_address_info(coin, hd_wallet, context).await?;
            Ok(ActiveUtxoAddress {
                address: info.address,
                pubkey: Some(info.pubkey),
                derivation_path: Some(info.derivation_path),
            })
        },
    }
}

fn active_sender_key_pair(coin: &UtxoCoinFields, sender: &ActiveUtxoAddress) -> Result<KeyPair, String> {
    match &coin.priv_key_policy {
        PrivKeyPolicy::KeyPair(key_pair) => Ok(*key_pair),
        PrivKeyPolicy::HDWallet {
            bip39_secp_priv_key, ..
        } => {
            let derivation_path = sender.derivation_path.as_ref().ok_or_else(|| {
                utxo_standard_swap_v2::trezor_v2_missing_derivation_metadata_error("UTXO Swap V2 HD software signing")
            })?;
            let secret =
                derive_secp256k1_secret(bip39_secp_priv_key.clone(), derivation_path).map_err(|e| e.to_string())?;
            key_pair_from_secret(secret.as_slice()).map_err(|e| e.to_string())
        },
        PrivKeyPolicy::Trezor => Err(utxo_standard_swap_v2::trezor_v2_unsupported_script_signing_error()),
    }
}

fn map_trezor_error(trezor: TrezorError) -> String {
    match trezor {
        TrezorError::DeviceDisconnected => "hardware_wallet:transport_failure: Trezor device disconnected".to_owned(),
        TrezorError::Failure(OperationFailure::InvalidPin) => {
            "hardware_wallet:user_rejected_or_cancelled: Trezor PIN was rejected".to_owned()
        },
        TrezorError::Failure(OperationFailure::Device(kind)) => {
            format!(
                "hardware_wallet:user_rejected_or_cancelled: Trezor operation failed: {}",
                kind
            )
        },
        TrezorError::Failure(OperationFailure::Other(error)) => {
            format!(
                "hardware_wallet:user_rejected_or_cancelled: Trezor operation failed: {}",
                error
            )
        },
        TrezorError::UnexpectedInteractionRequest(req) => {
            format!(
                "hardware_wallet:invalid_response: unexpected Trezor interaction request: {:?}",
                req
            )
        },
        TrezorError::TransportNotSupported { transport } => {
            format!(
                "hardware_wallet:transport_failure: '{}' transport is not supported",
                transport
            )
        },
        TrezorError::ErrorRequestingAccessPermission(error) | TrezorError::UnderlyingError(error) => {
            format!("hardware_wallet:transport_failure: {}", error)
        },
        TrezorError::ProtocolError(error) | TrezorError::Internal(error) => {
            format!("hardware_wallet:invalid_response: {}", error)
        },
        TrezorError::UnexpectedMessageType(message) => {
            format!(
                "hardware_wallet:invalid_response: unexpected Trezor message type: {:?}",
                message
            )
        },
    }
}

fn map_hw_error(hw: HwError) -> String {
    match hw {
        HwError::NoTrezorDeviceAvailable | HwError::ConnectionTimedOut { .. } => {
            format!("hardware_wallet:transport_failure: {}", hw)
        },
        HwError::CannotChooseDevice { .. } | HwError::FoundUnexpectedDevice { .. } => {
            format!("hardware_wallet:unexpected_device: {}", hw)
        },
        HwError::DeviceDisconnected | HwError::TransportNotSupported { .. } | HwError::UnderlyingError(_) => {
            format!("hardware_wallet:transport_failure: {}", hw)
        },
        HwError::UnexpectedUserInteractionRequest(req) => {
            format!(
                "hardware_wallet:invalid_response: unexpected Trezor interaction request: {:?}",
                req
            )
        },
        HwError::Failure(error) => format!("hardware_wallet:user_rejected_or_cancelled: {}", error),
        HwError::DeviceFailure(kind) => format!("hardware_wallet:user_rejected_or_cancelled: {}", kind),
        HwError::ProtocolError(error) | HwError::Internal(error) => {
            format!("hardware_wallet:invalid_response: {}", error)
        },
        HwError::InvalidXpub(error) => format!("hardware_wallet:invalid_response: {}", error),
    }
}

fn map_hw_processing_error(error: HwProcessingError<String>) -> String {
    match error {
        HwProcessingError::HwError(hw) => map_hw_error(hw),
        HwProcessingError::ProcessorError(processor) => processor,
    }
}

fn map_utxo_sign_error(ticker: &str, error: UtxoSignTxError) -> String {
    match error {
        UtxoSignTxError::CoinNotSupportedWithTrezor { .. } => {
            utxo_standard_swap_v2::trezor_v2_unsupported_coin_mapping_error(ticker)
        },
        UtxoSignTxError::TrezorDoesntSupportP2WPKH => {
            "hardware_wallet:unsupported_script_signing_mode: Trezor UTXO signer does not support this address/script mode".to_owned()
        },
        sign_error @ UtxoSignTxError::SighashSuffixNotSupportedByHardwareWallet { .. } => {
            format!("hardware_wallet:unsupported_sighash_suffix: {}", sign_error)
        },
        sign_error @ UtxoSignTxError::TransactionVersionNotSupportedByHardwareWallet { .. } => {
            format!("hardware_wallet:unsupported_transaction_version: {}", sign_error)
        },
        UtxoSignTxError::TrezorError(trezor) => map_trezor_error(trezor),
        UtxoSignTxError::InvalidSignParam { param, description } => format!(
            "hardware_wallet:missing_derivation_metadata: invalid Trezor signing parameter '{}': {}",
            param, description
        ),
        UtxoSignTxError::InvalidSignaturesNumber { actual, expected } => format!(
            "hardware_wallet:invalid_response: Trezor returned {} signatures for {} inputs",
            actual, expected
        ),
        UtxoSignTxError::Transport(error) => format!("hardware_wallet:transport_failure: {}", error),
        UtxoSignTxError::Internal(error) => format!("hardware_wallet:invalid_response: {}", error),
        sign_error @ UtxoSignTxError::MismatchScript { .. } | sign_error @ UtxoSignTxError::ErrorSigning(_) => format!(
            "hardware_wallet:invalid_response: Trezor-signed transaction failed local signature assembly: {}",
            sign_error
        ),
    }
}

fn op_return_data_from_script(script: &Script) -> Result<Option<Vec<u8>>, String> {
    if script.opcodes().next() != Some(Ok(Opcode::OP_RETURN)) {
        return Ok(None);
    }

    let mut data = Vec::new();
    for instruction in script.iter().skip(1) {
        let instruction =
            instruction.map_err(|e| format!("Invalid OP_RETURN output script for Trezor signing: {:?}", e))?;
        match instruction.data {
            Some(bytes) => data.extend_from_slice(bytes),
            None => {
                return Err(
                    "Invalid OP_RETURN output script for Trezor signing: non-push opcode after OP_RETURN".to_owned(),
                )
            },
        }
    }
    Ok(Some(data))
}

fn trezor_output_info_for_output<T>(
    coin: &T,
    output: &TransactionOutput,
    sender: &ActiveUtxoAddress,
) -> Result<SendingOutputInfo, String>
where
    T: UtxoCommonOps,
{
    let script: Script = output.script_pubkey.clone().into();
    if let Some(data) = op_return_data_from_script(&script)? {
        return Ok(SendingOutputInfo::op_return(data));
    }

    let change_script = output_script(&sender.address, ScriptType::P2PKH).to_bytes();
    if output.script_pubkey == change_script {
        if let Some(derivation_path) = sender.derivation_path.clone() {
            let address = sender.address.display_address()?;
            return Ok(SendingOutputInfo::change_address(address, derivation_path));
        }
        let address = sender.address.display_address()?;
        return Ok(SendingOutputInfo::external_address(address));
    }

    let addresses = coin.addresses_from_script(&script)?;
    // CRD ch.38 R38.6.2a item 8: no output to a Taproot address is handed to a hardware wallet.
    if addresses.iter().any(|address| address.hash.is_witness_v1_program()) {
        return Err(
            "hardware_wallet:unsupported_script_signing_mode: Trezor signing of an output to a Taproot address is not supported"
                .to_owned(),
        );
    }
    if addresses.len() != 1 {
        return Err(format!(
            "hardware_wallet:invalid_response: expected one output address for Trezor signing, found {}",
            addresses.len()
        ));
    }
    Ok(SendingOutputInfo::external_address(addresses[0].display_address()?))
}

async fn sign_generated_tx_with_trezor<T>(
    coin: &T,
    sender: &ActiveUtxoAddress,
    unsigned: TransactionInputSigner,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps,
{
    let fields = coin.as_ref();
    let trezor_coin = fields.conf.trezor_coin.ok_or_else(|| {
        TransactionErr::Plain(utxo_standard_swap_v2::trezor_v2_unsupported_coin_mapping_error(
            &fields.conf.ticker,
        ))
    })?;
    let address_pubkey = sender.pubkey.ok_or_else(|| {
        TransactionErr::Plain(utxo_standard_swap_v2::trezor_v2_missing_derivation_metadata_error(
            "UTXO Swap V2 Trezor input signing",
        ))
    })?;
    let address_derivation_path = sender.derivation_path.clone().ok_or_else(|| {
        TransactionErr::Plain(utxo_standard_swap_v2::trezor_v2_missing_derivation_metadata_error(
            "UTXO Swap V2 Trezor input signing",
        ))
    })?;
    // CRD ch.61 R61.4.4: refuse before the device is contacted.
    refuse_sighash_suffix_for_hardware_wallet(unsigned.sighash_suffix)
        .map_err(|e| TransactionErr::Plain(map_utxo_sign_error(&fields.conf.ticker, e.into_inner())))?;
    refuse_transaction_version_for_hardware_wallet(unsigned.overwintered, unsigned.version)
        .map_err(|e| TransactionErr::Plain(map_utxo_sign_error(&fields.conf.ticker, e.into_inner())))?;
    let hw_ctx = fields.hw_ctx.as_ref().ok_or_else(|| {
        TransactionErr::Plain(
            "hardware_wallet:transport_failure: initialized hardware wallet context is unavailable".to_owned(),
        )
    })?;

    let signature_version = match &sender.address.addr_format {
        UtxoAddressFormat::Segwit => SignatureVersion::WitnessV0,
        _ => fields.conf.signature_version,
    };

    let mut sign_params = UtxoSignTxParamsBuilder::new();
    sign_params
        .add_inputs_infos(unsigned.inputs.iter().map(|_| SpendingInputInfo::P2PKH {
            address_derivation_path: address_derivation_path.clone(),
            address_pubkey,
        }))
        .add_outputs_infos(
            unsigned
                .outputs
                .iter()
                .map(|output| trezor_output_info_for_output(coin, output, sender))
                .collect::<Result<Vec<_>, _>>()
                .map_err(TransactionErr::Plain)?,
        )
        .with_signature_version(signature_version)
        .with_unsigned_tx(unsigned)
        .with_prev_script(Builder::build_p2pkh(&sender.address.hash));
    let sign_params = sign_params
        .build()
        .map_err(|e| TransactionErr::Plain(map_utxo_sign_error(&fields.conf.ticker, e.into_inner())))?;

    let processor = SwapV2TrezorProcessor;
    let trezor = hw_ctx
        .trezor(&processor)
        .await
        .map_err(|e| TransactionErr::Plain(map_hw_processing_error(e.into_inner())))?;
    let signer = TrezorTxSigner {
        trezor,
        tx_provider: fields.rpc_client.clone(),
        trezor_coin,
        params: sign_params,
        fork_id: fields.conf.fork_id,
        branch_id: fields.conf.consensus_branch_id,
    };
    signer
        .sign_tx()
        .await
        .map_err(|e| TransactionErr::Plain(map_utxo_sign_error(&fields.conf.ticker, e.into_inner())))
}

async fn send_outputs_from_my_address_impl<T>(
    coin: T,
    outputs: Vec<TransactionOutput>,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    send_outputs_from_my_address_saving(coin, outputs, None).await
}

/// [`send_outputs_from_my_address_impl`] whose signed transaction, when `save` is given, is handed to `save` and
/// broadcast only once it is saved (CRD ch.51 R27): the send of a taker fee.
pub(crate) async fn send_outputs_from_my_address_saving<T>(
    coin: T,
    outputs: Vec<TransactionOutput>,
    save: Option<SaveSignedFee>,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    send_outputs_from_my_address_saved_first(coin, outputs, save.map(SaveFirst::fee)).await
}

/// [`send_outputs_from_my_address_saving`] with a save that says what the transaction is: a taker fee or a swap
/// payment.
pub(crate) async fn send_outputs_from_my_address_saved_first<T>(
    coin: T,
    outputs: Vec<TransactionOutput>,
    save: Option<SaveFirst>,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    let sender = try_tx_s!(
        active_utxo_sender_address(coin.as_ref(), "UTXO Swap V2 wallet-funded transaction sender selection").await
    );
    let (unspents, recently_sent_txs) = try_tx_s!(coin.get_unspent_ordered_list(&sender.address).await);
    generate_and_send_tx_from_sender_saving(
        &coin,
        sender,
        unspents,
        None,
        FeePolicy::SendExact,
        recently_sent_txs,
        outputs,
        save,
    )
    .await
}

/// Generates and sends tx from an already-selected active address. This is used
/// by V2 swap wallet-funded HTLC creation so HD/Trezor activation does not fall
/// back to the Iguana address/keypair path.
///
/// A broadcast the backend refuses for a fee below the node's minimum is repeated at a raised rate
/// (CRD ch.38 R38.6.6o). The unspents and the guard of the first attempt are used again: the refused transaction
/// spent nothing.
async fn generate_and_send_tx_from_sender<T>(
    coin: &T,
    sender: ActiveUtxoAddress,
    unspents: Vec<UnspentInfo>,
    required_inputs: Option<Vec<UnspentInfo>>,
    fee_policy: FeePolicy,
    recently_spent: RecentlySpentOutPointsGuard<'_>,
    outputs: Vec<TransactionOutput>,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps,
{
    generate_and_send_tx_from_sender_saving(
        coin,
        sender,
        unspents,
        required_inputs,
        fee_policy,
        recently_spent,
        outputs,
        None,
    )
    .await
}

/// [`generate_and_send_tx_from_sender`] with an optional `save` (CRD ch.51 R27). When it is given, every signed
/// transaction is handed to `save` before its broadcast, and a save that fails broadcasts nothing; the broadcast
/// then counts an "already known" answer as sent and, after any other error, asks the backend once more whether it
/// shows the transaction. The retry at a raised rate after a refusal for a fee below the node's minimum hands its
/// own transaction to `save` before its broadcast, so the record holds the bytes about to be broadcast. The inputs
/// of every version are taken from the same list in the same order, so each spends the first input of all the earlier
/// ones, and no two of them can both be mined. The check whether a saved payment is dead ([`payment_dead`]) relies on
/// the shared first input: it looks at that input only, and a new payment is signed once it is spent.
///
/// The guard of the recently spent outputs is held from the listing to the entry of the accepted transaction, so no
/// other send of the coin selects the same inputs meanwhile.
#[allow(clippy::too_many_arguments)]
async fn generate_and_send_tx_from_sender_saving<T>(
    coin: &T,
    sender: ActiveUtxoAddress,
    unspents: Vec<UnspentInfo>,
    required_inputs: Option<Vec<UnspentInfo>>,
    fee_policy: FeePolicy,
    mut recently_spent: RecentlySpentOutPointsGuard<'_>,
    outputs: Vec<TransactionOutput>,
    save: Option<SaveFirst>,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps,
{
    let save_given = save.is_some();
    let (signed, spent_unspents) = send_with_min_fee_retry(
        coin.as_ref(),
        true,
        InputCheck::Wallet {
            address: &sender.address,
            recently_spent: &recently_spent,
        },
        |rate| {
            futures::FutureExt::map(
                build_and_sign_from_sender(
                    coin,
                    &sender,
                    unspents.clone(),
                    required_inputs.clone(),
                    &fee_policy,
                    outputs.clone(),
                    rate,
                ),
                |built| built.map_err(BuildFailure::Failed),
            )
        },
        |tx| {
            let save = save.clone();
            async move {
                match save {
                    Some(save) => save_then_broadcast(coin, &tx, save).await,
                    None => coin
                        .broadcast_tx(&tx)
                        .await
                        .map(|_| ())
                        .map_err(|e| format!("{}:{}] {:?}", file!(), line!(), e)),
                }
            }
        },
    )
    .await
    .map_err(|err| plain_if_not_saved(err, save_given))?;

    recently_spent.add_spent(spent_unspents, signed.hash(), signed.outputs.clone());

    Ok(signed)
}

/// The error of a send that was given a save (`save_given`), as the caller reports it (CRD ch.51 R27a). The retry
/// module keeps the transaction of a failed broadcast in its error; one that was not saved was not broadcast, so an
/// error whose text says so ([`SavedTx::not_saved`]) becomes a plain error with the same text and carries no
/// transaction. Every other error, and every error of a send without a save, stays as it is.
pub(crate) fn plain_if_not_saved(err: TransactionErr, save_given: bool) -> TransactionErr {
    match err {
        TransactionErr::TxRecoverable(_, text) if save_given && tells_not_saved(&text) => TransactionErr::Plain(text),
        other => other,
    }
}

/// Hands `tx` to the save of `first` and broadcasts it only once it is saved (CRD ch.51 R27), through
/// [`broadcast_then_look`].
pub(crate) async fn save_then_broadcast<T>(coin: &T, tx: &UtxoTx, first: SaveFirst) -> Result<(), String>
where
    T: AsRef<UtxoCoinFields> + UtxoTxBroadcastOps,
{
    if let Err(e) = (first.save)(tx.tx_hex()).await {
        return Err(format!("{}: {e}", first.what.not_saved()));
    }
    broadcast_then_look(
        || async {
            coin.broadcast_tx(tx)
                .await
                .map(|_| ())
                .map_err(|e| format!("{}:{}] {:?}", file!(), line!(), e))
        },
        || utxo_tx_shown(coin.as_ref(), tx),
    )
    .await
}

/// Whether the coin's backend shows `tx`, waiting or mined, when asked for it by id (CRD ch.51 R27). A backend that
/// cannot answer does not show it. A full node without a transaction index finds a waiting transaction only; a
/// broadcast of a mined one is answered as already in the chain.
async fn utxo_tx_shown(coin: &UtxoCoinFields, tx: &UtxoTx) -> bool {
    coin.rpc_client
        .get_transaction_bytes(&tx.hash().reversed().into())
        .compat()
        .await
        .is_ok()
}

/// [`broadcast_saved_utxo_tx`] of the taker fee a swap saved.
pub(crate) async fn broadcast_saved_utxo_fee<T>(coin: &T, tx_bytes: &[u8]) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    broadcast_saved_utxo_tx(coin, tx_bytes, SavedTx::TakerFee).await
}

/// Broadcasts `tx_bytes`, the taker fee or the payment a swap saved, again (CRD ch.51 R27): nothing is signed. A
/// transaction the backend shows counts as sent without a broadcast; otherwise the bytes are broadcast as they are,
/// an "already known" answer counts as sent, and after any other error the backend is asked once more.
///
/// The guard of the recently spent outputs is held over the broadcast, and an accepted broadcast enters the inputs
/// the listing shows as spent, so no other send of the coin selects them. A listing that fails leaves the entry out:
/// the backend's own memory pool then keeps the inputs from being spent twice.
pub(crate) async fn broadcast_saved_utxo_tx<T>(
    coin: &T,
    tx_bytes: &[u8],
    what: SavedTx,
) -> Result<UtxoTx, TransactionErr>
where
    T: UtxoCommonOps + GetUtxoListOps,
{
    let tx = saved_tx_from_bytes(coin.as_ref(), tx_bytes, what)?;
    if utxo_tx_shown(coin.as_ref(), &tx).await {
        return Ok(tx);
    }
    let context = match what {
        SavedTx::TakerFee => "UTXO saved taker fee broadcast sender selection",
        SavedTx::Payment => "UTXO saved payment broadcast sender selection",
    };
    let sender = try_tx_s!(active_utxo_sender_address(coin.as_ref(), context).await);
    let listing = coin.get_unspent_ordered_list(&sender.address).await;
    broadcast_listed_saved_tx(coin.as_ref(), &tx, what, listing, || async {
        coin.as_ref()
            .rpc_client
            .send_raw_transaction(tx_bytes.to_vec().into())
            .compat()
            .await
            .map(|_| ())
            .map_err(|e| format!("{:?}", e))
    })
    .await?;
    Ok(tx)
}

/// The transaction of `tx_bytes`, the taker fee or the payment a swap saved. The error does not quote the bytes.
fn saved_tx_from_bytes(coin: &UtxoCoinFields, tx_bytes: &[u8], what: SavedTx) -> Result<UtxoTx, TransactionErr> {
    match try_tx_s!(utxo_common::tx_enum_from_bytes(coin, tx_bytes)) {
        TransactionEnum::UtxoTx(tx) => Ok(tx),
        _ => Err(TransactionErr::Plain(ERRL!(
            "the saved {} is not a UTXO transaction",
            what.name()
        ))),
    }
}

/// The part of a saved transaction's broadcast after the first look (CRD ch.51 R27a), shared by the UTXO coins and
/// the SLP tokens: `send` broadcasts `tx` through [`broadcast_then_look`], and an accepted broadcast enters the
/// inputs that `listing` shows as spent. The guard of `listing` is held until that entry; a listing that failed
/// leaves the entry out, and the guard is then taken here.
async fn broadcast_listed_saved_tx<'a, Broadcast, BroadcastFut>(
    coin: &'a UtxoCoinFields,
    tx: &UtxoTx,
    what: SavedTx,
    listing: UtxoRpcResult<(Vec<UnspentInfo>, RecentlySpentOutPointsGuard<'a>)>,
    send: Broadcast,
) -> Result<(), TransactionErr>
where
    Broadcast: FnOnce() -> BroadcastFut,
    BroadcastFut: std::future::Future<Output = Result<(), String>>,
{
    let (listed, mut recently_spent) = match listing {
        Ok((listed, guard)) => (listed, guard),
        Err(e) => {
            common::log::warn!(
                "{}: the unspent outputs could not be listed before the saved {} broadcast: {}",
                coin.conf.ticker,
                what.name(),
                e
            );
            (Vec::new(), coin.recently_spent_outpoints.lock().await)
        },
    };
    try_tx_s!(broadcast_then_look(send, || utxo_tx_shown(coin, tx)).await);
    let spent: Vec<UnspentInfo> = listed
        .into_iter()
        .filter(|unspent| tx.inputs.iter().any(|input| input.previous_output == unspent.outpoint))
        .collect();
    if !spent.is_empty() {
        recently_spent.add_spent(spent, tx.hash(), tx.outputs.clone());
    }
    Ok(())
}

async fn build_and_sign_from_sender<T>(
    coin: &T,
    sender: &ActiveUtxoAddress,
    unspents: Vec<UnspentInfo>,
    required_inputs: Option<Vec<UnspentInfo>>,
    fee_policy: &FeePolicy,
    outputs: Vec<TransactionOutput>,
    rate: SendRate,
) -> Result<BuiltSend, TransactionErr>
where
    T: UtxoCommonOps,
{
    let mut builder = UtxoTxBuilder::new(coin)
        .with_from_address(sender.address.clone())
        .add_available_inputs(unspents)
        .add_outputs(outputs)
        .with_fee_policy(fee_policy.clone());
    if let Some(required) = required_inputs {
        builder = builder.add_required_inputs(required);
    }
    let ((unsigned, _), normal_fee) = try_tx_s!(rate.apply(builder).build_with_normal_fee().await);

    let spent_unspents = unsigned
        .inputs
        .iter()
        .map(|input| UnspentInfo {
            outpoint: input.previous_output,
            value: input.amount,
            height: None,
            // Only the outpoint and the value of a spent input are kept by the record.
            confirmation: UnspentConfirmation::NotKnown,
        })
        .collect();

    let signed = match coin.as_ref().priv_key_policy {
        PrivKeyPolicy::Trezor => sign_generated_tx_with_trezor(coin, sender, unsigned).await?,
        _ => {
            let key_pair = try_tx_s!(active_sender_key_pair(coin.as_ref(), sender));
            let p2pk_outpoints = try_tx_s!(electrum_p2pk_outpoints_for_address(coin.as_ref(), &sender.address).await);
            let signature_version = match &sender.address.addr_format {
                UtxoAddressFormat::Segwit => SignatureVersion::WitnessV0,
                _ => coin.as_ref().conf.signature_version,
            };
            let prev_script = Builder::build_p2pkh(&sender.address.hash);
            try_tx_s!(sign_tx_with_p2pk(
                unsigned,
                &key_pair,
                prev_script,
                signature_version,
                coin.as_ref().conf.fork_id,
                &p2pk_outpoints,
            ))
        },
    };

    Ok(BuiltSend {
        tx: signed,
        spent: spent_unspents,
        normal_fee,
    })
}

#[allow(clippy::too_many_arguments)]
async fn build_and_sign_iguana<T>(
    coin: &T,
    my_address: &Address,
    key_pair: &KeyPair,
    p2pk_outpoints: &HashSet<OutPoint>,
    unspents: Vec<UnspentInfo>,
    required_inputs: Option<Vec<UnspentInfo>>,
    fee_policy: &FeePolicy,
    outputs: Vec<TransactionOutput>,
    rate: SendRate,
) -> Result<BuiltSend, TransactionErr>
where
    T: AsRef<UtxoCoinFields> + UtxoTxGenerationOps,
{
    let mut builder = UtxoTxBuilder::new(coin)
        .add_available_inputs(unspents)
        .add_outputs(outputs)
        .with_fee_policy(fee_policy.clone());
    if let Some(required) = required_inputs {
        builder = builder.add_required_inputs(required);
    }
    let ((unsigned, _), normal_fee) = try_tx_s!(rate.apply(builder).build_with_normal_fee().await);

    let spent_unspents = unsigned
        .inputs
        .iter()
        .map(|input| UnspentInfo {
            outpoint: input.previous_output,
            value: input.amount,
            height: None,
            // Only the outpoint and the value of a spent input are kept by the record.
            confirmation: UnspentConfirmation::NotKnown,
        })
        .collect();

    let signature_version = match &my_address.addr_format {
        UtxoAddressFormat::Segwit => SignatureVersion::WitnessV0,
        _ => coin.as_ref().conf.signature_version,
    };

    let prev_script = Builder::build_p2pkh(&my_address.hash);
    let signed = try_tx_s!(sign_tx_with_p2pk(
        unsigned,
        key_pair,
        prev_script,
        signature_version,
        coin.as_ref().conf.fork_id,
        p2pk_outpoints,
    ));
    Ok(BuiltSend {
        tx: signed,
        spent: spent_unspents,
        normal_fee,
    })
}

/// Generates and sends tx using unspents and outputs adding new record to the recently_spent in case of success
async fn generate_and_send_tx<T>(
    coin: &T,
    unspents: Vec<UnspentInfo>,
    required_inputs: Option<Vec<UnspentInfo>>,
    fee_policy: FeePolicy,
    recently_spent: RecentlySpentOutPointsGuard<'_>,
    outputs: Vec<TransactionOutput>,
) -> Result<UtxoTx, TransactionErr>
where
    T: AsRef<UtxoCoinFields> + UtxoTxGenerationOps + UtxoTxBroadcastOps,
{
    generate_and_send_tx_inner(
        coin,
        unspents,
        required_inputs,
        fee_policy,
        recently_spent,
        outputs,
        false,
        None,
    )
    .await
}

/// As [`generate_and_send_tx`], and a broadcast the backend refuses for a fee below the node's minimum is repeated
/// at a raised rate (CRD ch.38 R38.6.6o). The SLP token sends use [`generate_and_send_tx`], which the rule
/// does not cover.
async fn generate_and_send_tx_with_min_fee_retry<T>(
    coin: &T,
    unspents: Vec<UnspentInfo>,
    required_inputs: Option<Vec<UnspentInfo>>,
    fee_policy: FeePolicy,
    recently_spent: RecentlySpentOutPointsGuard<'_>,
    outputs: Vec<TransactionOutput>,
) -> Result<UtxoTx, TransactionErr>
where
    T: AsRef<UtxoCoinFields> + UtxoTxGenerationOps + UtxoTxBroadcastOps,
{
    generate_and_send_tx_inner(
        coin,
        unspents,
        required_inputs,
        fee_policy,
        recently_spent,
        outputs,
        true,
        None,
    )
    .await
}

/// The send of [`generate_and_send_tx`] and [`generate_and_send_tx_with_min_fee_retry`], with an optional `save`
/// (CRD ch.51 R27a). When it is given, the signed transaction is handed to `save` before its broadcast, and a save
/// that fails broadcasts nothing, enters nothing and answers a plain error. `recently_spent` is the guard of the
/// listing the unspents come from; it is held until the accepted transaction is entered.
#[allow(clippy::too_many_arguments)]
async fn generate_and_send_tx_inner<T>(
    coin: &T,
    unspents: Vec<UnspentInfo>,
    required_inputs: Option<Vec<UnspentInfo>>,
    fee_policy: FeePolicy,
    mut recently_spent: RecentlySpentOutPointsGuard<'_>,
    outputs: Vec<TransactionOutput>,
    min_fee_retry: bool,
    save: Option<SaveFirst>,
) -> Result<UtxoTx, TransactionErr>
where
    T: AsRef<UtxoCoinFields> + UtxoTxGenerationOps + UtxoTxBroadcastOps,
{
    let save_given = save.is_some();
    let my_address = try_tx_s!(coin.as_ref().derivation_method.iguana_or_err());
    let key_pair = try_tx_s!(coin.as_ref().priv_key_policy.key_pair_or_err());

    let p2pk_outpoints = try_tx_s!(electrum_p2pk_outpoints_for_address(coin.as_ref(), my_address).await);

    let (signed, spent_unspents) = send_with_min_fee_retry(
        coin.as_ref(),
        min_fee_retry,
        InputCheck::Wallet {
            address: my_address,
            recently_spent: &recently_spent,
        },
        |rate| {
            futures::FutureExt::map(
                build_and_sign_iguana(
                    coin,
                    my_address,
                    key_pair,
                    &p2pk_outpoints,
                    unspents.clone(),
                    required_inputs.clone(),
                    &fee_policy,
                    outputs.clone(),
                    rate,
                ),
                |built| built.map_err(BuildFailure::Failed),
            )
        },
        |tx| {
            let save = save.clone();
            async move {
                match save {
                    Some(save) => save_then_broadcast(coin, &tx, save).await,
                    None => coin
                        .broadcast_tx(&tx)
                        .await
                        .map(|_| ())
                        .map_err(|e| format!("{}:{}] {:?}", file!(), line!(), e)),
                }
            }
        },
    )
    .await
    .map_err(|err| plain_if_not_saved(err, save_given))?;

    recently_spent.add_spent(spent_unspents, signed.hash(), signed.outputs.clone());

    Ok(signed)
}

pub fn output_script(address: &Address, script_type: ScriptType) -> Script {
    // CRD ch.38 R38.6.2a item 3: a version 1 program is written only as `OP_1 <program>`, whatever the address format
    // and the script type, so it never reaches a P2PKH or a P2SH script over its 32 bytes.
    if address.hash.is_witness_v1_program() {
        return Builder::build_witness_script(&address.hash);
    }
    match address.addr_format {
        UtxoAddressFormat::Segwit => Builder::build_witness_script(&address.hash),
        _ => match script_type {
            ScriptType::P2PKH => Builder::build_p2pkh(&address.hash),
            ScriptType::P2SH => Builder::build_p2sh(&address.hash),
            ScriptType::P2WPKH => Builder::build_witness_script(&address.hash),
            ScriptType::P2WSH => Builder::build_witness_script(&address.hash),
            ScriptType::P2TR => Builder::build_witness_script(&address.hash),
        },
    }
}

/// Returns the Electrum client and the P2PK script (`<pubkey> OP_CHECKSIG`) to look up for the given legacy
/// address, if the address belongs to the currently activated keypair and the coin is Electrum-backed.
///
/// Such outputs are not returned by the address-based P2PKH script-hash queries, so a P2PKH read of this address
/// is accompanied by a P2PK read (CRD ch.38 R38.6.3). `None` means no P2PK lookup applies: a segwit or other
/// non-legacy address, a foreign address, no keypair, or a Native or lightwalletd client.
pub(crate) fn electrum_p2pk_lookup<'a>(
    utxo: &'a UtxoCoinFields,
    address: &Address,
) -> Option<(&'a ElectrumClient, Script)> {
    if !address.addr_format.is_legacy() {
        return None;
    }

    let key_pair = utxo.priv_key_policy.key_pair()?;

    let my_p2pkh_hash = AddressHashEnum::AddressHash(key_pair.public().address_hash());
    if my_p2pkh_hash != address.hash {
        return None;
    }

    let electrum = match &utxo.rpc_client {
        UtxoRpcClientEnum::Electrum(electrum) => electrum,
        UtxoRpcClientEnum::Native(_) => return None,
        #[cfg(not(target_arch = "wasm32"))]
        UtxoRpcClientEnum::LightWalletD(_) => return None,
    };

    Some((electrum, Builder::build_p2pk(key_pair.public())))
}

/// Returns Electrum P2PK unspents for the given legacy address if the address
/// belongs to the currently activated keypair.
///
/// This is used to discover legacy pay-to-pubkey outputs (`<pubkey> OP_CHECKSIG`)
/// that are not returned by address-based P2PKH script-hash queries.
///
/// This is a request of its own. A balance read or an unspent-list read goes through
/// [`electrum_p2pk_lookup`] instead, so that both lookups share one request message (R38.6.3a).
pub(crate) async fn electrum_p2pk_unspents_for_address(
    utxo: &UtxoCoinFields,
    address: &Address,
) -> UtxoRpcResult<Vec<UnspentInfo>> {
    match electrum_p2pk_lookup(utxo, address) {
        Some((electrum, p2pk_script)) => electrum.list_unspent_for_script(&p2pk_script).compat().await,
        None => Ok(vec![]),
    }
}

/// Returns outpoints of Electrum P2PK unspents for the given legacy address.
pub(crate) async fn electrum_p2pk_outpoints_for_address(
    utxo: &UtxoCoinFields,
    address: &Address,
) -> UtxoRpcResult<HashSet<OutPoint>> {
    let unspents = electrum_p2pk_unspents_for_address(utxo, address).await?;
    Ok(unspents.into_iter().map(|unspent| unspent.outpoint).collect())
}

pub fn address_by_conf_and_pubkey_str(
    coin: &str,
    conf: &Json,
    pubkey: &str,
    addr_format: UtxoAddressFormat,
) -> Result<String, String> {
    // using a reasonable default here
    let params = UtxoActivationParams {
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
        require_local_daemon: true,
    };
    let conf_builder = UtxoConfBuilder::new(conf, &params, coin)
        // Only the address fields are read here, never the signing algorithm.
        .with_unrecognised_enum_policy(UnrecognisedEnumPolicy::NotUsed);
    let utxo_conf = try_s!(conf_builder.build());
    let pubkey_bytes = try_s!(hex::decode(pubkey));
    let hash = dhash160(&pubkey_bytes);

    let address = Address {
        prefix: utxo_conf.pub_addr_prefix,
        t_addr_prefix: utxo_conf.pub_t_addr_prefix,
        hash: hash.into(),
        checksum_type: utxo_conf.checksum_type,
        hrp: utxo_conf.bech32_hrp,
        addr_format,
    };
    address.display_address()
}

fn parse_hex_encoded_u32(hex_encoded: &str) -> Result<u32, MmError<String>> {
    let hex_encoded = hex_encoded.strip_prefix("0x").unwrap_or(hex_encoded);
    let bytes = hex::decode(hex_encoded).map_to_mm(|e| e.to_string())?;
    let be_bytes: [u8; 4] = bytes
        .as_slice()
        .try_into()
        .map_to_mm(|e: TryFromSliceError| e.to_string())?;
    Ok(u32::from_be_bytes(be_bytes))
}

#[test]
fn test_parse_hex_encoded_u32() {
    assert_eq!(parse_hex_encoded_u32("0x892f2085"), Ok(2301567109));
    assert_eq!(parse_hex_encoded_u32("892f2085"), Ok(2301567109));
    assert_eq!(parse_hex_encoded_u32("0x7361707a"), Ok(1935765626));
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod data_dir_tests {
    use super::*;
    use std::ffi::OsString;

    #[cfg(unix)]
    #[test]
    fn roaming_app_data_keeps_a_non_utf8_value() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        // "C:\\Users\\Tom" followed by two bytes that are not valid UTF-8 (CP1250 letters).
        let mut bytes = b"C:\\Users\\Tom".to_vec();
        bytes.extend_from_slice(&[0xE1, 0xF8]);
        let value = OsString::from_vec(bytes.clone());
        let path = resolve_roaming_app_data(Some(value), || panic!("fallback must not be asked")).unwrap();
        assert_eq!(path.as_os_str().as_bytes(), bytes.as_slice());
        assert!(path.to_str().is_none());
    }

    #[cfg(windows)]
    #[test]
    fn roaming_app_data_keeps_a_non_utf8_value() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide: Vec<u16> = "C:\\Users\\Tom".encode_utf16().chain([0xD800u16]).collect();
        let value = OsString::from_wide(&wide);
        let path = resolve_roaming_app_data(Some(value), || panic!("fallback must not be asked")).unwrap();
        assert_eq!(path.as_os_str().encode_wide().collect::<Vec<_>>(), wide);
        assert!(path.to_str().is_none());
    }

    #[test]
    fn roaming_app_data_falls_back_when_the_variable_is_missing_or_empty() {
        let fallback = || Some(PathBuf::from("/fallback/Roaming"));
        assert_eq!(
            resolve_roaming_app_data(None, fallback).unwrap(),
            PathBuf::from("/fallback/Roaming")
        );
        assert_eq!(
            resolve_roaming_app_data(Some(OsString::new()), fallback).unwrap(),
            PathBuf::from("/fallback/Roaming")
        );
    }

    #[test]
    fn roaming_app_data_error_names_the_variable() {
        let error = resolve_roaming_app_data(None, || None).unwrap_err();
        assert!(error.contains("APPDATA"), "{error}");
        assert!(error.contains("could not be determined"), "{error}");
    }

    #[test]
    fn default_directories_resolve_on_this_host() {
        assert!(zcash_params_path().unwrap().ends_with(if cfg!(windows) {
            "ZcashParams"
        } else if cfg!(target_os = "macos") {
            "Application Support/ZcashParams"
        } else {
            ".zcash-params"
        }));
        assert!(coin_daemon_data_dir("rin", false).is_ok());
        assert!(coin_daemon_data_dir("RICK", true).unwrap().ends_with("RICK"));
    }
}
