use crate::coin_protocol_capability::{append_capability_word, classify_capability_word, missing_capabilities,
                                      CapabilityWordStatus, CAPABILITY_TX_V6};
use crate::lp_coins_context::PrivKeyActivationPolicy;
use crate::node_url::lightwalletd_endpoint_label;
use crate::rpc_command::get_my_address::PathToAddress;
#[cfg(not(target_arch = "wasm32"))]
use crate::rpc_command::init_withdraw::{InitWithdrawCoin, WithdrawInProgressStatus, WithdrawTaskHandle};
use crate::utxo::rpc_clients::{ElectrumRpcRequest, UnspentInfo, UtxoRpcClientEnum, UtxoRpcClientOps, UtxoRpcError,
                               UtxoRpcFut, UtxoRpcResult};
use crate::utxo::utxo_builder::derive_activated_hd_secret;
use crate::utxo::utxo_builder::{UtxoCoinBuildError, UtxoCoinBuildResult, UtxoCoinBuilderCommonOps,
                                UtxoCoinWithIguanaPrivKeyBuilder, UtxoFieldsWithIguanaPrivKeyBuilder};
use crate::utxo::utxo_common::{big_decimal_from_sat_unsigned, payment_script};
#[cfg(not(target_arch = "wasm32"))]
use crate::utxo::zcash_params_path;
use crate::utxo::{sat_from_big_decimal, utxo_common, ActualTxFee, AdditionalTxData, Address, BroadcastTxErr,
                  FeePolicy, GetUtxoListOps, HistoryUtxoTx, HistoryUtxoTxMap, MatureUnspentList,
                  RecentlySpentOutPointsGuard, UtxoActivationParams, UtxoAddressFormat, UtxoArc, UtxoCoinFields,
                  UtxoCommonOps, UtxoFeeDetails, UtxoTxBroadcastOps, UtxoTxGenerationOps, UtxoWeak,
                  VerboseTransactionFrom};
use crate::SpendSafeAmountError;
use crate::{BalanceFut, CoinBalance, DexFee, FeeApproxStage, FoundSwapTxSpend, HistorySyncState, MarketCoinOps,
            MmCoin, NegotiateSwapContractAddrErr, NumConversError, RawTransactionFut, RawTransactionRequest,
            SignRawTransactionRequest, SignatureError, SignatureResult, SwapOps, TradeFee, TradePreimageFut,
            TradePreimageResult, TradePreimageValue, TransactionDetails, TransactionEnum, TransactionFut,
            TxFeeDetails, UnexpectedDerivationMethod, ValidateAddressResult, ValidateFeeArgs, ValidatePaymentInput,
            VerificationError, VerificationResult, WatcherOps, WithdrawFut, WithdrawRequest};
use crate::{Transaction, WithdrawError};
use async_trait::async_trait;
use chain::constants::SEQUENCE_FINAL;
use chain::{Transaction as UtxoTx, TransactionOutput};
use common::executor::{spawn, Timer};
use common::mm_number::{BigDecimal, MmNumber};
use common::{log, now_ms};
use crypto::privkey::key_pair_from_secret;
use crypto::{CryptoCtx, HDPathToCoin, KeyPairPolicy};
use futures::compat::Future01CompatExt;
use futures::lock::Mutex as AsyncMutex;
use futures::{FutureExt, TryFutureExt};
use futures01::Future;
use kdf_crypto::dhash160;
use keys::hash::H256;
use keys::{KeyPair, Public};
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
#[cfg(test)] use mocktopus::macros::*;
use primitives::bytes::Bytes;
use rpc::v1::types::{Bytes as BytesJson, ToTxHash, Transaction as RpcTransaction, H256 as H256Json};
use sapling::keys::{FullViewingKey, OutgoingViewingKey};
use sapling::note_encryption::try_sapling_output_recovery;
use sapling::zip32::{ExtendedFullViewingKey, ExtendedSpendingKey};
use sapling::{CommitmentTree, IncrementalWitness, Node, Note, PaymentAddress};
use script::{Builder as ScriptBuilder, Opcode, Script, TransactionInputSigner};
use serde_json::{json, Value as Json};
use serialization::deserialize;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, Weak};
use zcash_address::constants::mainnet as z_mainnet_address_constants;
#[cfg(not(target_arch = "wasm32"))]
use zcash_client_backend::data_api::{wallet::{input_selection::LockFilter, ConfirmationsPolicy},
                                     InputSource, SentTransaction, TargetValue, WalletCommitmentTrees, WalletRead,
                                     WalletWrite};
use zcash_client_backend::decrypt_transaction;
use zcash_keys::constants::mainnet as z_mainnet_constants;
use zcash_keys::encoding::{decode_payment_address, encode_extended_spending_key, encode_payment_address};
#[cfg(not(target_arch = "wasm32"))]
use zcash_keys::keys::UnifiedFullViewingKey;
use zcash_primitives::merkle_tree::read_commitment_tree;
#[cfg(not(target_arch = "wasm32"))]
use zcash_primitives::transaction::fees::fixed::FeeRule as FixedFeeRule;
use zcash_primitives::transaction::Transaction as ZTransaction;
use zcash_protocol::consensus::{self, BlockHeight, BranchId, NetworkType, NetworkUpgrade, Parameters, H0};
use zcash_protocol::memo::MemoBytes;
use zcash_protocol::value::Zatoshis as Amount;
#[cfg(not(target_arch = "wasm32"))]
use zcash_protocol::ShieldedPool;
use zcash_transparent::bundle::TxOut;
use zip32::ChildIndex;
// Native-only imports
#[cfg(not(target_arch = "wasm32"))] use std::fs::File;
#[cfg(not(target_arch = "wasm32"))] use std::io::Read;
#[cfg(not(target_arch = "wasm32"))] use std::num::NonZeroU32;
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use zcash_client_sqlite::WalletDb;
#[cfg(not(target_arch = "wasm32"))]
use zcash_proofs::prover::LocalTxProver;

#[cfg(not(target_arch = "wasm32"))] mod z_htlc;
#[cfg(not(target_arch = "wasm32"))] mod z_tx_assembler;

/// The operating-system random number generator in the form the Zcash libraries take (an infallible `Rng` of
/// the 0.10 line of `rand_core`). A failure of the operating system to supply entropy panics, as `OsRng` of
/// `rand` 0.8 did.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn os_rng() -> rand_core::UnwrapErr<getrandom::SysRng> { rand_core::UnwrapErr(getrandom::SysRng) }
mod z_htlc_key;
pub use z_htlc_key::derive_swap_htlc_key_pair;
mod z_key_switch;
#[cfg(not(target_arch = "wasm32"))]
use z_key_switch::check_activation_against_unfinished_swaps;
#[cfg(not(target_arch = "wasm32"))]
pub use z_key_switch::unfinished_swaps_with_coin;
pub use z_key_switch::{UnfinishedSwapLeg, UnfinishedSwapsView};
#[cfg(all(test, not(target_arch = "wasm32")))]
mod z_htlc_live_probe;
#[cfg(not(target_arch = "wasm32"))]
use z_htlc::{z_broadcast_saved_dex_fee, z_p2sh_spend, z_send_dex_fee, z_send_dex_fee_saved_first, z_send_htlc};

#[cfg(not(target_arch = "wasm32"))] mod z_rpc;
#[cfg(not(target_arch = "wasm32"))]
use z_rpc::{ZRpcOps, ZUnspent};

mod z_coin_errors;
pub use z_coin_errors::*;

pub(crate) mod z_coin_sapling_cache;
#[cfg(target_arch = "wasm32")]
use z_coin_sapling_cache::ZCoinIdbSaplingCache;
#[cfg(not(target_arch = "wasm32"))]
use z_coin_sapling_cache::ZCoinSqliteSaplingCache;
use z_coin_sapling_cache::{SaplingBlockState, SaplingStateCacheOps, ZCoinSaplingCacheError};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod z_coin_wallet_db;
#[cfg(not(target_arch = "wasm32"))] mod z_disk_space;
#[cfg(not(target_arch = "wasm32"))]
use z_coin_wallet_db::{unmined_value, ShieldedDbUpgradePolicy, UnminedNote, ZCoinShieldedHistory};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod z_lightwalletd;
#[cfg(not(target_arch = "wasm32"))]
pub use z_lightwalletd::{LightwalletdClient, LightwalletdError};

/// `ZP2SHSpendError` compatible `TransactionErr` handling macro.
#[cfg(not(target_arch = "wasm32"))]
macro_rules! try_ztx_s {
    ($e: expr) => {
        match $e {
            Ok(ok) => ok,
            Err(err) => {
                if let Some(tx) = err.get_inner().get_tx() {
                    return Err(crate::TransactionErr::TxRecoverable(
                        tx,
                        format!("{}:{}] {:?}", file!(), line!(), err),
                    ));
                }

                return Err(crate::TransactionErr::Plain(ERRL!("{:?}", err)));
            },
        }
    };
}

mod z_coin_ops;
#[cfg(not(target_arch = "wasm32"))] mod z_electrum_fallback;
#[cfg(not(target_arch = "wasm32"))] mod z_ironwood;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod z_ironwood_read_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod z_note_lock_tests;
#[cfg(not(target_arch = "wasm32"))] mod z_pirate1;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod z_pirate1_tests;
#[cfg(not(target_arch = "wasm32"))] mod z_refund_gate;
#[cfg(not(target_arch = "wasm32"))] mod z_swap_ops;
#[cfg(target_arch = "wasm32")] mod z_swap_ops_wasm;
#[cfg(not(target_arch = "wasm32"))] mod z_tx_addresses;
#[cfg(not(target_arch = "wasm32"))] mod z_tx_read;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod z_tx_read_fixtures;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod z_v6_construction_tests;

#[cfg(all(test, feature = "zhtlc-native-tests"))]
mod z_coin_tests;

/// Whether this build can construct the transaction format the Ironwood network
/// upgrade requires.
///
/// `true`: the shielded transaction builder emits version-6 transactions from the Ironwood
/// activation height on (R39.6.4e) and the swap-path parsers read them (R39.11.16), so the swap
/// freeze (R39.6.4b) and the build refusal (R39.6.4c) are inert. The gates and their rules are
/// kept, and tested with this flag modelled as `false`, because they are the behaviour of a build
/// that cannot construct the format. Do not set this back without also leaving the builder able to
/// emit version 4 before activation.
const IRONWOOD_V6_SUPPORTED: bool = true;

/// Pirate Chain mainnet Ironwood activation: Sat 3 Oct 2026 19:00:00 UTC.
///
/// Read from Pirate's own `KOMODO_IRONWOOD_ACTIVATION` (`src/komodo_defs.h`) and
/// confirmed by the Pirate maintainer on 2026-09-28, who also confirmed that no
/// activation *height* will be published ahead of the upgrade and that there will
/// be no standardness grace period.
const ARRR_IRONWOOD_ACTIVATION_TIME: u32 = 1_791_054_000;

/// Sapling activation height of the real ARRR chain, which identifies it among chains that present
/// the same address prefixes (see [`builtin_ironwood_activation_time`]).
const ARRR_SAPLING_ACTIVATION_HEIGHT: u32 = 152_855;

/// The Ironwood activation time this build knows for a coin, used when the coin
/// configuration does not supply one.
///
/// Every published ARRR coin configuration omits `ironwood_activation_time` — the
/// field is an extension introduced by this project, and upstream KDF has no
/// equivalent — so without a built-in value the two gates below would never engage
/// on any deployment but our own. The upgrade is a fact about the network rather
/// than an operator preference, so the value is carried here and a configuration
/// entry overrides it (R39.6.4d).
///
/// Keyed on ticker **and on the chain's identity** (R39.6.4d). A ticker alone is not enough, and
/// neither are the address prefixes: Pirate's own Ironwood test chain presents exactly as mainnet
/// (mainnet prefixes `zs` and `pirate`, `chainName` `main`) while running a different history, so
/// "mainnet-shaped parameters" does not mean "the real ARRR chain". What does differ, and cannot be
/// shared by two chains that diverge from genesis, is the Sapling activation height, so that is part
/// of the key.
fn builtin_ironwood_activation_time(ticker: &str, params: &ZcoinConsensusParams) -> Option<u32> {
    match ticker {
        "ARRR" if params.sapling_activation_height == ARRR_SAPLING_ACTIVATION_HEIGHT => {
            Some(ARRR_IRONWOOD_ACTIVATION_TIME)
        },
        _ => None,
    }
}

/// The Ironwood activation time in force for a coin: the configured value, else the
/// built-in one, unless the configuration opts out.
///
/// Precedence is configuration over built-in so that a moved activation time stays a
/// data change — the Pirate maintainer restated 3 Oct 2026 19:00 UTC as fixed, but a
/// compiled-in date that could not be overridden would refuse every transaction of
/// the coin, and freeze its market, until a new binary shipped.
///
/// The built-in value is withheld unless the parameters describe the chain it was read from
/// ([`builtin_ironwood_activation_time`]). That covers the test and regtest networks, which
/// activate Ironwood at a *height* with no timestamp at all, and also Pirate's own test chain, which
/// carries mainnet address prefixes and so cannot be told from the real chain by them.
fn effective_ironwood_activation_time(params: &ZcoinConsensusParams, ticker: &str) -> Option<u32> {
    if params.ironwood_gate_disabled() {
        return None;
    }
    configured_or_builtin_ironwood_time(params, ticker)
}

/// The Ironwood activation time used to *discover* the activation height: the configured value,
/// else the built-in one for the real chain, regardless of `ironwood_gate_disabled`. That switch
/// opts a coin out of the swap freeze and the build refusal; with v6 construction supported neither
/// exists, and a coin that opts out must still be able to build the transaction format its network
/// requires.
fn configured_or_builtin_ironwood_time(params: &ZcoinConsensusParams, ticker: &str) -> Option<u32> {
    params.ironwood_activation_time().or_else(|| {
        if matches!(params.network_type_hint(), NetworkType::Main) {
            builtin_ironwood_activation_time(ticker, params)
        } else {
            None
        }
    })
}

/// How far ahead of Ironwood activation a coin that cannot build v6 transactions
/// stops entering new swaps, in seconds.
///
/// A swap's HTLC must stay spendable *and* refundable for its whole lifetime. A
/// payment funded before activation in the old transaction format needs a spend
/// or refund after it, which a build without v6 support cannot produce — so the
/// cut-off must cover everything that has to happen after the last tradeable
/// instant, not merely the lock itself:
///
/// | Component | Seconds | Why |
/// |---|---|---|
/// | Longest maker payment lock | 156 000 | `PAYMENT_LOCKTIME` (7 800) x 10 (legacy slow-coin rule, reachable whenever a peer negotiates without confirmation settings) x 2 (the maker leg) |
/// | Refund grace | 3 700 | the swap machines wait `payment_lock + 3700` before refunding (`wait_refund_until`) |
/// | Mining allowance | 600 | ~10 blocks at Pirate's 60 s target, so the refund is *mined*, not merely broadcast |
///
/// The value is duplicated here rather than derived because the locktime constant
/// lives in the swap layer, which depends on this crate and not the other way
/// round. `payment_locktime_covers_ironwood_freeze_margin` in `mm2_main`'s swap
/// module fails if the two ever drift apart — it is what caught the first draft of
/// this constant, which covered the lock but not the refund grace.
pub const IRONWOOD_SWAP_FREEZE_MARGIN_SECS: u64 = 156_000 + 3_700 + 600;

/// Whether a coin declaring Ironwood activation at `activation_time` must refuse
/// to enter new swaps as of `now_sec`.
///
/// Split out from the callers so the rule is testable without a clock: the trait
/// methods supply `now_ms() / 1000`.
fn ironwood_swap_freeze_active_at(
    activation_time: Option<u32>,
    v6_supported: bool,
    freeze_margin_secs: u64,
    now_sec: u64,
) -> bool {
    if v6_supported {
        return false;
    }
    // A coin with no declared Ironwood upgrade is never frozen.
    let Some(activation_time) = activation_time else {
        return false;
    };
    // Saturating: an activation time inside the margin of the epoch would
    // otherwise wrap and freeze the coin forever.
    now_sec >= u64::from(activation_time).saturating_sub(freeze_margin_secs)
}

/// Whether a coin declaring Ironwood activation at `activation_time` must refuse
/// to build any transaction as of `now_sec`.
///
/// From activation the network accepts only the new transaction format, so a
/// build without that support can produce nothing spendable. Refusing locally
/// says why; the alternative is a transaction the network drops, surfaced as an
/// opaque broadcast failure after the user has already been charged the wait.
///
/// Distinct from [`ironwood_swap_freeze_active_at`], which starts *earlier* and
/// only blocks entering new swaps: a swap begun before activation must still be
/// able to spend or refund, so the two gates cannot share a cut-off.
fn ironwood_build_refused_at(activation_time: Option<u32>, v6_supported: bool, now_sec: u64) -> bool {
    if v6_supported {
        return false;
    }
    let Some(activation_time) = activation_time else {
        return false;
    };
    now_sec >= u64::from(activation_time)
}

/// The protocol information a shielded coin publishes (CRD ch.59 R59.4A.1, CRD ch.39 R39.6.4f(a)): its
/// encoded address format unchanged, followed by one capability word holding every key the coin declares,
/// in ascending byte order:
///
/// - `utxo_keys`, the keys the coin declares as a UTXO-family coin (`sighash_suffix`, CRD ch.61 R61.5A.1);
/// - `tx_v6` when the coin has an Ironwood upgrade (a time or a height known for it) and the build
///   constructs version-6 transactions. It is sent at all times, not only inside the window of
///   [`v6_counterparty_required_at`].
///
/// A coin that declares no key sends the address format alone.
fn v6_protocol_info(
    address_format: Vec<u8>,
    utxo_keys: &[&'static str],
    activation_time: Option<u32>,
    activation_height: Option<u32>,
    v6_supported: bool,
) -> Vec<u8> {
    let mut keys = utxo_keys.to_vec();
    if v6_supported && (activation_time.is_some() || activation_height.is_some()) {
        keys.push(CAPABILITY_TX_V6);
    }
    append_capability_word(address_format, &keys)
}

/// Whether the acceptance check must require the `tx_v6` word of the counterparty as of `now_sec`
/// (CRD ch.39 R39.6.4f(b), (c)).
///
/// `require_switch` is `require_v6_counterparty`. The window is open when an activation height is
/// known, or when an activation time is known and `now_sec` is at or past that time less the freeze
/// margin. The clock is injected and nothing is read from the network, as for
/// [`ironwood_swap_freeze_active_at`]. `ironwood_gate_disabled` plays no part: the callers pass the
/// time the gate switch does not suppress.
fn v6_counterparty_required_at(
    require_switch: bool,
    activation_time: Option<u32>,
    activation_height: Option<u32>,
    freeze_margin_secs: u64,
    now_sec: u64,
) -> bool {
    if !require_switch {
        return false;
    }
    if activation_height.is_some() {
        return true;
    }
    // Saturating, as in `ironwood_swap_freeze_active_at`.
    activation_time.is_some_and(|time| now_sec >= u64::from(time).saturating_sub(freeze_margin_secs))
}

/// The capability keys a shielded coin requires of a counterparty as of `now_sec` (CRD ch.59 R59.4C.1):
/// `tx_v6` while [`v6_counterparty_required_at`] holds for these inputs, nothing otherwise. The acceptance
/// check and the order book's presentation both read this.
fn v6_required_capabilities(
    require_switch: bool,
    activation_time: Option<u32>,
    activation_height: Option<u32>,
    now_sec: u64,
) -> Vec<&'static str> {
    if v6_counterparty_required_at(
        require_switch,
        activation_time,
        activation_height,
        IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
        now_sec,
    ) {
        vec![CAPABILITY_TX_V6]
    } else {
        Vec::new()
    }
}

/// [`v6_required_capabilities`] from a coin's `consensus_params` and ticker, as R39.6.4f reads them: the
/// activation time configured or built-in, whether or not `ironwood_gate_disabled` is set, and the height
/// configured or discovered (CRD ch.59 R59.4C.1). The parameters of an activated coin carry a height
/// discovered at run time; parameters parsed from a configuration entry do not, so for a coin that is not
/// activated the height is the configured one.
pub(crate) fn v6_required_capabilities_from_params(
    params: &ZcoinConsensusParams,
    ticker: &str,
    now_sec: u64,
) -> Vec<&'static str> {
    v6_required_capabilities(
        params.require_v6_counterparty(),
        configured_or_builtin_ironwood_time(params, ticker),
        params.effective_ironwood_activation_height(),
        now_sec,
    )
}

/// Why a counterparty's protocol information does not declare `tx_v6` (CRD ch.39 R39.6.4f(d)).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum V6Decline {
    /// Absent or empty information, or nothing after the first value.
    NoWord,
    /// Something after the first value that is not a well-formed word.
    MalformedWord,
    /// A well-formed word in which `tx_v6` is not `true`.
    WithoutTxV6,
}

impl V6Decline {
    fn cause(self) -> &'static str {
        match self {
            V6Decline::NoWord => "no capability word",
            V6Decline::MalformedWord => "a malformed capability word",
            V6Decline::WithoutTxV6 => "a capability word without tx_v6",
        }
    }
}

/// `Some(cause)` when the counterparty's `info` does not declare `tx_v6`. Fails closed, exactly as
/// `declares_capability` does; the cause only distinguishes the log line.
fn v6_decline_cause(info: &Option<Vec<u8>>) -> Option<V6Decline> {
    match classify_capability_word(info.as_deref()) {
        CapabilityWordStatus::NoWord => Some(V6Decline::NoWord),
        CapabilityWordStatus::Malformed => Some(V6Decline::MalformedWord),
        CapabilityWordStatus::WellFormed(declared) if declared.declares(CAPABILITY_TX_V6) => None,
        CapabilityWordStatus::WellFormed(_) => Some(V6Decline::WithoutTxV6),
    }
}

/// The shortest gap between two warnings about declined counterparties (CRD ch.39 R39.6.4f(d)).
const V6_DECLINE_WARNING_INTERVAL_SECS: u64 = 3_600;

/// The log lines of one decline.
#[derive(Debug, Eq, PartialEq)]
struct V6DeclineLines {
    /// One per decline.
    debug: String,
    /// At most one per coin per [`V6_DECLINE_WARNING_INTERVAL_SECS`], with the number of declines
    /// since the previous warning (this one included).
    warning: Option<String>,
}

/// Per-coin state of the decline warning. The clock is injected so the rate limit is testable.
#[derive(Debug, Default)]
struct V6DeclineLog {
    declined_since_warning: u64,
    last_warning_sec: Option<u64>,
}

impl V6DeclineLog {
    fn record(&mut self, ticker: &str, cause: V6Decline, now_sec: u64) -> V6DeclineLines {
        self.declined_since_warning += 1;
        let debug = format!(
            "{ticker}: declining a swap match -- the counterparty does not declare version-6 support ({})",
            cause.cause()
        );
        let due = self.last_warning_sec.map_or(true, |last| {
            now_sec.saturating_sub(last) >= V6_DECLINE_WARNING_INTERVAL_SECS
        });
        let warning = due.then(|| {
            let declined = std::mem::take(&mut self.declined_since_warning);
            self.last_warning_sec = Some(now_sec);
            format!(
                "{ticker}: declined {declined} swap match(es) with a counterparty that does not declare version-6 \
                 support since the previous warning; a shielded swap needs it ahead of the Ironwood network upgrade \
                 (`require_v6_counterparty` in the coin's consensus_params switches the requirement off)"
            )
        });
        V6DeclineLines { debug, warning }
    }
}

/// The warning given wherever `requires_notarization` is asserted for a ZHTLC coin: at activation,
/// by `set_requires_notarization`, and by a confirmation wait that asks for it. The flag selects a
/// notarized confirmation count, and a ZHTLC coin has none, so it has no effect
/// (CRD ch.39 R39.11.4e, D39.11.f).
pub(crate) fn notarization_has_no_effect(ticker: &str) -> String {
    format!(
        "requires_notarization has no effect on {ticker}: no notarized confirmation count exists, \
         so plain confirmations are counted"
    )
}

/// Zcash consensus/network parameters for a shielded coin, sourced from the
/// coin config's `protocol.protocol_data.consensus_params` (R39.1.3, R39.6.4).
///
/// This is the single authority for the coin's network-parameter lookups
/// (activation heights, `coin_type`, the `hrp_sapling_*` prefixes and the two
/// `b58_*` transparent-address version prefixes) and replaces the previously
/// hardcoded Zcash-mainnet constant set. It implements the zcash
/// [`consensus::Parameters`] trait so it can be handed directly to the Sapling
/// transaction builder, note trial-decryption and output-recovery routines.
///
/// The serde field names are dictated config/wire interop and must not change.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ZcoinConsensusParams {
    /// Overwinter network-upgrade activation height.
    overwinter_activation_height: u32,
    /// Sapling activation height; also the lower floor for any sync start point.
    sapling_activation_height: u32,
    /// Blossom activation height, or `null` if not applicable.
    blossom_activation_height: Option<u32>,
    /// Heartwood activation height, or `null`.
    heartwood_activation_height: Option<u32>,
    /// Canopy activation height, or `null`.
    canopy_activation_height: Option<u32>,
    /// Wall-clock timestamp (Unix seconds) from which the coin's Ironwood
    /// network upgrade activates, or `null` when the coin has no such upgrade.
    ///
    /// Pirate does not fix an Ironwood activation *height* in advance: each node
    /// derives it at runtime from the first block whose time exceeds this value
    /// (plus a settling margin), so the height is not knowable until shortly
    /// before it takes effect. This field carries the only part of the rule that
    /// can be published ahead of time. Optional and additive; absent for every
    /// coin that has no Ironwood upgrade, and ignored by builds that predate it.
    ///
    /// When present this value is used; when absent, a built-in value for the
    /// coin's ticker applies on mainnet (R39.6.4d) — for ARRR, 3 Oct 2026
    /// 19:00 UTC. Configuration therefore *overrides* rather than *enables*, so a
    /// moved activation time remains a data change.
    ///
    /// **Compatibility:** GLEEC KDF has no equivalent and applies no upgrade gating, but
    /// it cannot build for a post-Ironwood chain at all, so there is no GLEEC-compatible
    /// value for this field, and omitting it is not an opt-out: a built-in value applies
    /// when it is absent. See `docs/GLEEC_COMPATIBILITY.md`.
    #[serde(default)]
    ironwood_activation_time: Option<u32>,
    /// Would suppress the Ironwood swap freeze and build refusal for this coin, including
    /// the built-in activation time (R39.6.4d), for a build that cannot construct
    /// version-6 transactions.
    ///
    /// This build supports version-6 construction (R39.6.4e), so neither the freeze nor
    /// the refusal ever engages and the switch is accepted but changes nothing. It does
    /// not disable version-6 construction, activation-height discovery, or the exclusion
    /// of stale endpoints (R39.11.7a(h)), which apply irrespective of it. It keeps its
    /// meaning only for a build that cannot construct version 6.
    ///
    /// **Compatibility:** no GLEEC-compatible value exists any more: GLEEC KDF cannot
    /// build for a post-Ironwood chain, so there is no GLEEC behaviour for the switch to
    /// reproduce. Defaults to `false`. See `docs/GLEEC_COMPATIBILITY.md`.
    #[serde(default)]
    ironwood_gate_disabled: bool,
    /// Whether a swap requires the counterparty to declare that it builds version-6
    /// transactions (the `tx_v6` capability word), while the Ironwood window is open
    /// (R39.6.4f). Defaults to `true`. With `false` the requirement does not apply, but the
    /// coin still sends its own word. Independent of `ironwood_gate_disabled`, and per coin:
    /// it applies on every chain that shares these parameters, test chains included.
    #[serde(default = "common::true_f")]
    require_v6_counterparty: bool,
    /// Ironwood activation height, once the network has derived and published it.
    ///
    /// Optional: the height is unknown until the upgrade is imminent, and a
    /// wallet shipping an older coin configuration will not carry it at all.
    #[serde(default)]
    ironwood_activation_height: Option<u32>,
    /// The Ironwood activation height learned at runtime (0 = not known), shared by every copy of
    /// these parameters so a height discovered after the coin was built reaches the transaction
    /// builder and the wallet database alike. Never serialized: it is a fact about the live chain,
    /// not configuration (R39.6.4e).
    #[serde(skip)]
    ironwood_discovered_height: Arc<AtomicU32>,
    /// SLIP-44 coin type used in shielded HD derivation.
    coin_type: u32,
    /// Bech32 human-readable prefix for extended spending keys.
    hrp_sapling_extended_spending_key: String,
    /// Bech32 HRP for extended full-viewing keys.
    hrp_sapling_extended_full_viewing_key: String,
    /// Bech32 HRP for shielded payment addresses.
    hrp_sapling_payment_address: String,
    /// Bech32 HRP of Pirate1 (Ironwood) payment addresses, overriding the built-in prefix of the
    /// network (R39.6.5a). Optional in both directions: a configuration omitting it takes the built-in
    /// prefix, and a build that predates it ignores it.
    #[serde(default)]
    hrp_ironwood_payment_address: Option<String>,
    /// Base58Check version prefix for transparent p2pkh addresses.
    b58_pubkey_address_prefix: [u8; 2],
    /// Base58Check version prefix for transparent p2sh addresses.
    b58_script_address_prefix: [u8; 2],
}

impl ZcoinConsensusParams {
    fn network_type_hint(&self) -> NetworkType {
        if self.hrp_sapling_payment_address == zcash_address::constants::testnet::HRP_SAPLING_PAYMENT_ADDRESS
            && self.hrp_sapling_extended_spending_key
                == zcash_keys::constants::testnet::HRP_SAPLING_EXTENDED_SPENDING_KEY
        {
            NetworkType::Test
        } else if self.hrp_sapling_payment_address == zcash_address::constants::regtest::HRP_SAPLING_PAYMENT_ADDRESS
            && self.hrp_sapling_extended_spending_key
                == zcash_keys::constants::regtest::HRP_SAPLING_EXTENDED_SPENDING_KEY
        {
            NetworkType::Regtest
        } else {
            // KDF-family production Z-coins use independently configured
            // Sapling encodings. Modern librustzcash requires one stock network
            // type for internal unified-key persistence; all externally visible
            // Sapling encodings continue to use the configured values below.
            NetworkType::Main
        }
    }

    fn coin_type(&self) -> u32 { self.coin_type }

    /// Wall-clock timestamp from which Ironwood activates, when the coin declares one.
    #[allow(dead_code)] // Consumed by the Ironwood build guard and swap freeze.
    pub(crate) fn ironwood_activation_time(&self) -> Option<u32> { self.ironwood_activation_time }

    /// Ironwood activation height, when the network has derived and published one.
    #[allow(dead_code)] // Consumed by the Ironwood build guard and swap freeze.
    pub(crate) fn ironwood_activation_height(&self) -> Option<u32> { self.ironwood_activation_height }

    /// The Ironwood activation height in force: the configured one, else the one discovered at
    /// runtime. `None` means the upgrade is not known to have a height yet, so the builder stays on
    /// the pre-Ironwood transaction version.
    pub(crate) fn effective_ironwood_activation_height(&self) -> Option<u32> {
        self.ironwood_activation_height
            .or_else(|| match self.ironwood_discovered_height.load(AtomicOrdering::SeqCst) {
                0 => None,
                discovered => Some(discovered),
            })
    }

    /// Records a height discovered at runtime. A configured height always wins, and zero is not a
    /// height the chain can activate at.
    pub(crate) fn record_discovered_ironwood_height(&self, height: u32) {
        if height != 0 {
            self.ironwood_discovered_height.store(height, AtomicOrdering::SeqCst);
        }
    }

    /// Whether this coin opts out of Ironwood gating altogether.
    pub(crate) fn ironwood_gate_disabled(&self) -> bool { self.ironwood_gate_disabled }

    /// Whether the counterparty of a swap must declare `tx_v6` while the window is open.
    pub(crate) fn require_v6_counterparty(&self) -> bool { self.require_v6_counterparty }

    fn hrp_sapling_extended_spending_key(&self) -> &str { &self.hrp_sapling_extended_spending_key }

    fn hrp_sapling_extended_full_viewing_key(&self) -> &str { &self.hrp_sapling_extended_full_viewing_key }

    fn hrp_sapling_payment_address(&self) -> &str { &self.hrp_sapling_payment_address }

    /// The configured Pirate1 prefix, when the configuration overrides the built-in one.
    #[cfg(not(target_arch = "wasm32"))]
    fn hrp_ironwood_payment_address(&self) -> Option<&str> { self.hrp_ironwood_payment_address.as_deref() }

    fn b58_pubkey_address_prefix(&self) -> [u8; 2] { self.b58_pubkey_address_prefix }

    fn b58_script_address_prefix(&self) -> [u8; 2] { self.b58_script_address_prefix }
}

impl consensus::Parameters for ZcoinConsensusParams {
    fn network_type(&self) -> NetworkType { self.network_type_hint() }

    fn activation_height(&self, nu: NetworkUpgrade) -> Option<BlockHeight> {
        match nu {
            NetworkUpgrade::Overwinter => Some(BlockHeight::from_u32(self.overwinter_activation_height)),
            NetworkUpgrade::Sapling => Some(BlockHeight::from_u32(self.sapling_activation_height)),
            NetworkUpgrade::Blossom => self.blossom_activation_height.map(BlockHeight::from_u32),
            NetworkUpgrade::Heartwood => self.heartwood_activation_height.map(BlockHeight::from_u32),
            NetworkUpgrade::Canopy => self.canopy_activation_height.map(BlockHeight::from_u32),
            NetworkUpgrade::Nu5
            | NetworkUpgrade::Nu6
            | NetworkUpgrade::Nu6_1
            | NetworkUpgrade::Nu6_2
            | NetworkUpgrade::Nu7 => None,
            // Ironwood (NU6.3) is the one post-Sapling upgrade a Pirate chain has. Until its height
            // is configured or discovered it reports `None`, which keeps the builder on the
            // Sapling-era versions; from the height on, the builder selects version 6 (R39.6.4e).
            NetworkUpgrade::Nu6_3 => self.effective_ironwood_activation_height().map(BlockHeight::from_u32),
        }
    }
}

/// Network parameters for **trial-decrypting notes only**.
///
/// Pirate accepts both the pre- and post-ZIP-212 note plaintext versions at every
/// height -- its own `plaintext_version_is_valid` says so in as many words, and it
/// has no Canopy upgrade at all. Upstream librustzcash derives ZIP-212 enforcement
/// solely from Canopy, so with Canopy absent it reports
/// [`Zip212Enforcement::Off`], which accepts **only** the `0x01` lead byte and
/// silently discards every note a modern Pirate wallet sends. The note does not
/// fail to decrypt loudly; it simply never appears, so the payment is invisible.
///
/// Reporting Canopy as active with a far-future activation height puts upstream
/// permanently inside its grace period, which accepts `0x01` and `0x02` alike --
/// exactly Pirate's rule.
///
/// # This type must never reach transaction construction
///
/// [`BranchId::for_height`] returns the branch of the *last active* upgrade, so a
/// Canopy that reports active would silently move our transactions off the Sapling
/// consensus branch and make every one of them invalid. Decryption never consults
/// the branch id, which is why the lie is safe here and nowhere else. Construct it
/// only at a decryption call site.
#[derive(Clone, Debug)]
pub(crate) struct ZcoinDecryptionParams(ZcoinConsensusParams);

/// Kept far enough above any real chain height that
/// `activation_height(Canopy) + ZIP212_GRACE_PERIOD` cannot be reached, so
/// enforcement stays in the grace period for the life of the chain, and low enough
/// that the addition cannot overflow.
const ZCOIN_DECRYPTION_CANOPY_HEIGHT: u32 = 0xF000_0000;

impl ZcoinDecryptionParams {
    pub(crate) fn new(params: ZcoinConsensusParams) -> Self { Self(params) }
}

impl consensus::Parameters for ZcoinDecryptionParams {
    fn network_type(&self) -> NetworkType { self.0.network_type() }

    fn activation_height(&self, nu: NetworkUpgrade) -> Option<BlockHeight> {
        match nu {
            // Reported as a height no chain reaches, so `is_nu_active` below is the
            // only thing that makes Canopy "active" and the grace-period window
            // never closes.
            NetworkUpgrade::Canopy => Some(BlockHeight::from_u32(ZCOIN_DECRYPTION_CANOPY_HEIGHT)),
            other => self.0.activation_height(other),
        }
    }

    fn is_nu_active(&self, nu: NetworkUpgrade, height: BlockHeight) -> bool {
        match nu {
            NetworkUpgrade::Canopy => true,
            other => self.0.activation_height(other).is_some_and(|h| h <= height),
        }
    }
}

/// Sync-anchor block descriptor from `protocol.protocol_data.check_point_block`
/// (R39.1.4). When present it is the sync-start anchor: in native mode the
/// wallet-DB commitment-tree cache is anchored at `height` (seeded from
/// `sapling_tree`) instead of replaying from Sapling activation.
///
/// The serde field names are dictated config/wire interop and must not change.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckPointBlockInfo {
    /// Block height of the checkpoint.
    pub height: u32,
    /// 32-byte block hash, hex-encoded.
    pub hash: H256Json,
    /// Block timestamp (Unix seconds).
    pub time: u32,
    /// Hex-encoded Sapling commitment-tree state as of this block.
    pub sapling_tree: BytesJson,
}

/// Shielded protocol-info payload carried by `CoinProtocol::ZHTLC`
/// (R39.1.2). Deserialized from `protocol.protocol_data`; `consensus_params`
/// is required, the checkpoint and derivation path are optional.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ZcoinProtocolInfo {
    /// The Zcash consensus parameters for the coin (R39.1.3).
    pub consensus_params: ZcoinConsensusParams,
    /// Optional sync-anchor block descriptor (R39.1.4).
    pub check_point_block: Option<CheckPointBlockInfo>,
    /// Sync throughput tuning: blocks to process per iteration (R39.6.2).
    /// Defaults to 1000 (the dictated activation default). Higher values batch
    /// multiple blocks per cycle.
    #[serde(default = "default_blocks_per_iteration")]
    pub blocks_per_iteration: u32,
    /// Sync pacing: milliseconds to sleep between iterations (R39.6.2).
    /// Defaults to 0 (no sleep). Positive values rate-limit the sync loop.
    #[serde(default)]
    pub inter_iteration_interval_ms: u64,
    /// Optional coin-level ZIP32/BIP32 HD path (e.g. `m/32'/133'`) used for
    /// shielded key derivation when the key policy is HD-derived (R39.1.4).
    pub z_derivation_path: Option<HDPathToCoin>,
}

fn default_blocks_per_iteration() -> u32 { 1000 }

/// Outgoing Viewing Key (OVK) used to encrypt the outgoing-cipher portion of
/// every Sapling output that pays a swap dex-fee on Pirate Chain (ARRR).
///
/// The byte value `[7; 32]` is **shared protocol convention**, not an
/// authorial choice:
///
/// 1. **Audit / interoperability convention.** Every atomic-swap participant
///    on the ARRR shielded fee path must use the same OVK so that anyone can
///    decrypt the outgoing memos of fee outputs and verify that fees were
///    actually paid to the expected address. Changing the value would
///    silently break the audit convention shared with all other
///    implementations of the same swap protocol (AtomicDEX, GLEEC, KDF-
///    Reloaded, and any third-party participant).
/// 2. **Baseline continuity.** The value, type, and source location are
///    preserved from the shared GPLv2 baseline `c1d46c0c1` to maintain
///    protocol-level continuity across legacy and current participants.
///
/// Do not refactor away or replace this constant without a protocol-level
/// compatibility analysis of the ARRR shielded-fee path.
const DEX_FEE_OVK: OutgoingViewingKey = OutgoingViewingKey([7; 32]);

const SAPLING_SPEND_NAME: &str = "sapling-spend.params";
const SAPLING_OUTPUT_NAME: &str = "sapling-output.params";
#[cfg(not(target_arch = "wasm32"))]
const SAPLING_SPEND_HASH: &str =
    "8270785a1a0d0bc77196f000ee6d221c9c9894f55307bd9357c3f0105d31ca63991ab91324160d8f53e2bbd3c2633a6eb8bdf5205d822e7f3f73edac51b2b70c";
#[cfg(not(target_arch = "wasm32"))]
const SAPLING_OUTPUT_HASH: &str =
    "657e3d38dbb5cb5e7dd2970e8b03d69b4787dd907285b5a7f0790dcc8072f60bf593b32cc2d1c030e00ff5ae64bf84c5c3beb84ddc841d48264b4a171744d028";

#[cfg(not(target_arch = "wasm32"))]
fn blake2b_file_hash(path: &Path) -> Result<String, std::io::Error> {
    let mut file = File::open(path)?;
    let mut state = blake2b_simd::State::new();
    let mut buffer = [0_u8; 1024 * 1024];

    loop {
        let read_bytes = file.read(&mut buffer)?;
        if read_bytes == 0 {
            break;
        }
        state.update(&buffer[..read_bytes]);
    }

    Ok(state.finalize().to_hex().to_string())
}

#[cfg(not(target_arch = "wasm32"))]
fn verify_zcash_params_integrity(params_dir: &Path) -> MmResult<(), ZCoinBuildError> {
    if !params_dir.exists() {
        return MmError::err(ZCoinBuildError::ZCashParamsDirNotFound {
            path: params_dir.display().to_string(),
        });
    }

    let verify = |file_name: &str, expected_hash: &str| {
        let path = params_dir.join(file_name);
        if !path.exists() {
            return MmError::err(ZCoinBuildError::ZCashParamsNotFound);
        }

        let actual_hash = blake2b_file_hash(&path).map_to_mm(|error| ZCoinBuildError::ZCashParamsReadError {
            file: file_name.to_string(),
            path: path.display().to_string(),
            error,
        })?;

        if actual_hash != expected_hash {
            return MmError::err(ZCoinBuildError::ZCashParamsHashMismatch {
                file: file_name.to_string(),
                path: path.display().to_string(),
                expected: expected_hash.to_string(),
                actual: actual_hash,
            });
        }

        Ok(())
    };

    verify(SAPLING_SPEND_NAME, SAPLING_SPEND_HASH)?;
    verify(SAPLING_OUTPUT_NAME, SAPLING_OUTPUT_HASH)?;
    Ok(())
}

/// Which backend serves a shielded coin (CRD ch.39 R39.11.4g).
///
/// The coin carries this explicitly. Every Light-only behaviour (the shielded balance source, the
/// background sync task, the pending-receipt surface, skipping the native commitment-tree
/// maintenance) is selected by it, never by which arm of the UTXO RPC client enumeration the coin
/// happens to hold: a discriminator that silently stops matching would select the Native path for a
/// Light coin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZcoinMode {
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    Native,
    Light,
}

impl ZcoinMode {
    pub fn is_light(self) -> bool { self == ZcoinMode::Light }
}

/// How a shielded coin is to reach the chain, as requested at activation.
#[derive(Clone)]
pub enum ZcoinBackend {
    /// A full node reached through its RPC. Native builds only.
    #[cfg(not(target_arch = "wasm32"))]
    Native,
    /// The configured `light_wallet_d_servers`, which serve the whole coin, and the activation's
    /// `electrum_servers`, which are kept for the one thing they are used for: the fallback of three
    /// swap-path questions (R39.11.25). No Electrum connection is opened, attempted or probed at
    /// activation (R39.11.5, R39.11.7); an empty list means there is no fallback.
    Light {
        light_wallet_d_servers: Vec<String>,
        electrum_servers: Vec<ElectrumRpcRequest>,
    },
}

/// The swap-evidence policy of a shielded coin (CRD ch.51 R100): over the lightwalletd servers of a Light-mode coin,
/// `swap_evidence_node` being one of them; a Native-mode coin is served by its own daemon.
pub(crate) fn zcoin_swap_evidence_policy(
    ticker: &str,
    field: Option<&str>,
    backend: &ZcoinBackend,
) -> Result<crate::SwapEvidencePolicy, crate::SwapEvidenceNodeNotInList> {
    match backend {
        #[cfg(not(target_arch = "wasm32"))]
        ZcoinBackend::Native => {
            crate::swap_evidence::swap_evidence_field_without_list(ticker, field)?;
            Ok(crate::SwapEvidencePolicy::OwnDaemon)
        },
        ZcoinBackend::Light {
            light_wallet_d_servers, ..
        } => crate::swap_evidence::swap_evidence_policy_from(ticker, field, light_wallet_d_servers),
    }
}

/// The debug form names each lightwalletd endpoint by its host-only form (CRD ch.35 R35.1.17, ch.39 R39.11.29).
impl fmt::Debug for ZcoinBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            ZcoinBackend::Native => f.write_str("Native"),
            ZcoinBackend::Light {
                light_wallet_d_servers,
                electrum_servers,
            } => {
                let endpoints: Vec<String> = light_wallet_d_servers
                    .iter()
                    .enumerate()
                    .map(|(position, server)| lightwalletd_endpoint_label(server, position))
                    .collect();
                f.debug_struct("Light")
                    .field("light_wallet_d_servers", &endpoints)
                    .field("electrum_servers", electrum_servers)
                    .finish()
            },
        }
    }
}

impl ZcoinBackend {
    /// The Electrum servers of the activation, for the fallback of R39.11.25; none for a Native coin.
    #[cfg(not(target_arch = "wasm32"))]
    fn electrum_servers(&self) -> Vec<ElectrumRpcRequest> {
        match self {
            ZcoinBackend::Native => Vec::new(),
            ZcoinBackend::Light { electrum_servers, .. } => electrum_servers.clone(),
        }
    }

    fn mode(&self) -> ZcoinMode {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            ZcoinBackend::Native => ZcoinMode::Native,
            ZcoinBackend::Light { .. } => ZcoinMode::Light,
        }
    }
}

/// What an in-flight shielded spend has committed: the value of the notes it
/// spends and the height after which it can no longer be mined.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InFlightSpend {
    pub(crate) value: u64,
    pub(crate) expiry_height: u32,
}

/// How `send_outputs` paces its waits. The field exists for test control: production installs
/// a 600 s in-flight wait retried every 15 s (aligned with the reference's budget) and a 4000 s
/// confirmation wait polled every 10 s, through
/// [`SendPacing::default`], and tests shorten them so the bounded in-flight wait (R39.8.0at) can be
/// exercised in milliseconds. The same holds for the waits of a build that finds the shielded wallet
/// database held by another connection (R39.8.0ay): production installs a 15 s wait for the file, a 2 s
/// pause before the build is repeated and a 120 s budget for the repeats.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SendPacing {
    /// Budget for a send that is short only because in-flight spends are unscanned, in seconds.
    pub(crate) in_flight_wait_secs: u64,
    /// Gap between re-selection attempts inside that budget, in seconds.
    pub(crate) in_flight_retry_secs: f64,
    /// How long a broadcast transaction is awaited for its first confirmation, in seconds.
    pub(crate) confirmation_wait_secs: u64,
    /// Gap between confirmation checks, in seconds.
    pub(crate) confirmation_check_secs: u64,
    /// How long a build's connection to the shielded wallet database waits for the file while another
    /// connection holds it (R39.8.0ay item 1).
    pub(crate) wallet_db_busy_wait: std::time::Duration,
    /// Pause before a build that was refused the wallet database is repeated (R39.8.0ay item 4).
    pub(crate) wallet_db_busy_retry: std::time::Duration,
    /// How long, from its first refusal, a build is repeated before it fails (R39.8.0ay item 4).
    pub(crate) wallet_db_busy_budget: std::time::Duration,
}

pub struct ZCoinFields {
    mode: ZcoinMode,
    dex_fee_addr: PaymentAddress,
    my_z_addr: PaymentAddress,
    my_z_addr_encoded: String,
    z_spending_key: ExtendedSpendingKey,
    /// Transaction prover: loads the sapling spend/output parameters.
    /// Native only — WASM cannot build shielded transactions (no param files).
    #[cfg(not(target_arch = "wasm32"))]
    z_tx_prover: LocalTxProver,
    /// Serializes note selection, construction, broadcast and in-flight recording
    /// into one critical section per shielded wallet (CRD ch.39 R39.8.0at).
    z_unspent_mutex: AsyncMutex<()>,
    /// The notes each transaction this process broadcast, or built for a caller to
    /// broadcast (including a withdrawal the caller submits, D39.8.0e), committed, keyed by txid, retained until
    /// the transaction is observed as scanned or its expiry height has passed. The
    /// authoritative exclusion is the wallet database record written by R39.8.0ap;
    /// this map exists only to tell a shortfall that an in-flight spend will clear
    /// from one that no amount of waiting can fix, so a request that is unfundable
    /// even with every note unexcluded fails at once instead of consuming the wait
    /// budget (R39.8.0at), and to name the in-flight spend when a withdrawal is
    /// refused for it. Being process-local costs nothing after a restart: the map
    /// is empty, so a shortfall simply fails fast.
    #[cfg(not(target_arch = "wasm32"))]
    in_flight_spends: Mutex<HashMap<[u8; 32], InFlightSpend>>,
    /// The waits `send_outputs` makes; see [`SendPacing`].
    #[cfg(not(target_arch = "wasm32"))]
    send_pacing: SendPacing,
    /// The Electrum fallback of the three swap-path questions of a Light-mode coin (CRD ch.39 R39.11.25).
    /// Holds the activation's `electrum_servers` and connects to none of them until a question needs it.
    #[cfg(not(target_arch = "wasm32"))]
    electrum_fallback: z_electrum_fallback::ElectrumFallback,
    /// Message from the most recent shielded sync failure, cleared by the next
    /// successful scan. Without it a failed scan is reported as a scan still in
    /// progress, because both leave `wallet_db_scan_complete` false (R39.8.0au).
    #[cfg(not(target_arch = "wasm32"))]
    shielded_sync_error: Mutex<Option<String>>,
    sapling_state_synced: AtomicBool,
    /// Message from the most recent failure of the commitment-tree sync loop (the chain tip or a
    /// block could not be read), cleared as soon as the loop reads from the backend again. It
    /// lets activation report the failure as a retriable `TemporaryError` instead of silently
    /// waiting (CRD ch.39 R39.10.14). Kept apart from `shielded_sync_error`, which describes the
    /// wallet-database scan and drives the reported history-sync state.
    sapling_loop_error: Mutex<Option<String>>,
    /// Set once the commitment-tree sync loop has ended, whether it finished, bailed out on bad
    /// data or panicked. A stopped loop that never reported completion is what activation reports
    /// as an `Internal` error (CRD ch.39 R39.10.14, "shielded sync process stops").
    sapling_loop_stopped: Arc<AtomicBool>,
    /// Platform-agnostic sapling state cache (SQLite on native, IndexedDB on WASM).
    sapling_cache: Arc<dyn SaplingStateCacheOps + Send + Sync>,
    /// Native zcash_client_sqlite-compatible compact-block cache and wallet database.
    #[cfg(not(target_arch = "wasm32"))]
    shielded_history: Arc<ZCoinShieldedHistory>,
    /// True only after the zcash_client_sqlite wallet DB has scanned through
    /// the activation tip. This is intentionally separate from the legacy
    /// Sapling commitment-cache flag (R39.8.0a/b).
    #[cfg(not(target_arch = "wasm32"))]
    wallet_db_scan_complete: AtomicBool,
    #[cfg(not(target_arch = "wasm32"))]
    wallet_db_scanned_through: AtomicU64,
    /// Whether the last readiness check of a Light-mode coin found its wallet scan not ready, so that the
    /// check logs one line when that changes and none at every check.
    #[cfg(not(target_arch = "wasm32"))]
    wallet_scan_not_ready: AtomicBool,
    /// Wallet-owned mempool outputs not yet scanned into the wallet database,
    /// keyed by (txid, output index) so repeated observation across polls
    /// contributes a value at most once (CRD ch.39 R39.8.0af/ah). Replaced
    /// wholesale by each poll, so a dropped or mined transaction disappears
    /// without bespoke invalidation.
    #[cfg(not(target_arch = "wasm32"))]
    pending_receipts: Mutex<HashMap<([u8; 32], u32), u64>>,
    /// Zcash consensus/network parameters sourced from `protocol_data`; the
    /// single authority for this coin's network-parameter lookups (R39.6.4).
    consensus_params: ZcoinConsensusParams,
    /// Rate-limit state of the log lines about counterparties declined for lacking `tx_v6`
    /// (R39.6.4f(d)).
    v6_decline_log: Mutex<V6DeclineLog>,
    /// Optional sync-anchor checkpoint sourced from `protocol_data` (R39.1.4).
    check_point_block: Option<CheckPointBlockInfo>,
    /// Sync throughput tuning: blocks to process per iteration (R39.6.2).
    /// Defaults to 1000. Higher values batch multiple blocks per cycle.
    pub blocks_per_iteration: u32,
    /// Sync pacing: milliseconds to sleep between iterations (R39.6.2).
    /// Defaults to 0 (no sleep). Positive values rate-limit the sync loop.
    pub inter_iteration_interval_ms: u64,
}

impl std::fmt::Debug for ZCoinFields {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "ZCoinFields {{ my_z_addr: {:?}, my_z_addr_encoded: {} }}",
            self.my_z_addr, self.my_z_addr_encoded
        )
    }
}

impl Transaction for ZTransaction {
    fn tx_hex(&self) -> Vec<u8> {
        let mut hex = Vec::with_capacity(1024);
        self.write(&mut hex).expect("Writing should not fail");
        hex
    }

    fn tx_hash(&self) -> BytesJson {
        let mut bytes = self.txid().as_ref().to_vec();
        bytes.reverse();
        bytes.into()
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn z_coin_history_sync_status(
    wallet_db_scan_complete: bool,
    wallet_db_scanned_through: u64,
    sapling_state_synced: bool,
    last_sync_error: Option<&str>,
) -> HistorySyncState {
    // Reported ahead of the scan-completion check, because a failed scan also
    // leaves the scan incomplete: without this the two are indistinguishable and
    // a wallet that can no longer sync looks like one that is still catching up
    // (R39.8.0au).
    if let Some(message) = last_sync_error {
        return HistorySyncState::Error(json!({
            "code": 0,
            "message": message,
            "scanned_through": wallet_db_scanned_through
        }));
    }

    if !wallet_db_scan_complete {
        return HistorySyncState::InProgress(json!({
            "type": "shielded_wallet_db_scan",
            "scanned_through": wallet_db_scanned_through
        }));
    }

    if sapling_state_synced {
        HistorySyncState::Finished
    } else {
        HistorySyncState::InProgress(json!({ "type": "sapling_state_cache_scan" }))
    }
}

#[derive(Clone, Debug)]
pub struct ZCoin {
    utxo_arc: UtxoArc,
    z_fields: Arc<ZCoinFields>,
}

#[derive(Clone)]
pub struct ZOutput {
    pub to_addr: PaymentAddress,
    pub amount: Amount,
    pub viewing_key: Option<OutgoingViewingKey>,
    pub memo: Option<MemoBytes>,
}

#[cfg(not(target_arch = "wasm32"))]
fn native_sapling_cache_path(ticker: &str, mut db_dir_path: PathBuf) -> PathBuf {
    db_dir_path.push(format!("{}_CACHE.db", ticker));
    db_dir_path
}

#[cfg(not(target_arch = "wasm32"))]
fn open_or_create_native_sapling_cache(path: PathBuf) -> MmResult<ZCoinSqliteSaplingCache, ZCoinBuildError> {
    use db_common::sqlite::rusqlite::Connection;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path).map_err(|e| MmError::new(ZCoinBuildError::from(e)))?;
    ZCoinSqliteSaplingCache::open(conn).map_err(|e| MmError::new(ZCoinBuildError::SaplingCacheError(e.to_string())))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod native_sapling_cache_tests {
    use super::*;

    #[test]
    fn missing_native_sapling_cache_is_created_in_dbdir() {
        let db_dir = std::env::temp_dir().join(format!("kdf-zcoin-cache-test-{}-{}", std::process::id(), now_ms()));
        let cache_path = native_sapling_cache_path("ARRR", db_dir.clone());

        assert!(!cache_path.exists());
        let _cache = open_or_create_native_sapling_cache(cache_path.clone()).unwrap();
        assert!(cache_path.exists());

        let _ = std::fs::remove_dir_all(db_dir);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod zip212_decryption_tests {
    use super::*;
    use sapling::keys::PreparedIncomingViewingKey;
    use sapling::note_encryption::COMPACT_NOTE_SIZE;
    use sapling::note_encryption::{sapling_note_encryption, try_sapling_compact_note_decryption,
                                   CompactOutputDescription, Zip212Enforcement};
    use sapling::util::generate_random_rseed;
    use sapling::value::NoteValue;
    use sapling::{Note, Rseed};
    use zcash_note_encryption::Domain;
    use zcash_primitives::transaction::components::sapling::zip212_enforcement;

    /// ARRR's real mainnet parameters: Pirate has no Blossom, Heartwood or Canopy
    /// upgrade at all, so all three are `null` in the coin configuration.
    fn arrr_params() -> ZcoinConsensusParams {
        serde_json::from_value(json!({
            "overwinter_activation_height": 152855,
            "sapling_activation_height": 152855,
            "blossom_activation_height": null,
            "heartwood_activation_height": null,
            "canopy_activation_height": null,
            "coin_type": 133,
            "hrp_sapling_extended_spending_key": "secret-extended-key-main",
            "hrp_sapling_extended_full_viewing_key": "zxviews",
            "hrp_sapling_payment_address": "zs",
            "b58_pubkey_address_prefix": [0x1c, 0xb8],
            "b58_script_address_prefix": [0x1c, 0xbd]
        }))
        .unwrap()
    }

    /// Builds a compact output for `rseed`, as a sending wallet would, and reports
    /// whether it trial-decrypts under `enforcement`.
    /// The rseed a sending wallet produces under `sender_enforcement`:
    /// pre-ZIP-212 when it is `Off`, post-ZIP-212 otherwise.
    fn rseed_from_sender(sender_enforcement: Zip212Enforcement) -> Rseed {
        generate_random_rseed(sender_enforcement, &mut os_rng())
    }

    fn note_decrypts(rseed: Rseed, enforcement: Zip212Enforcement) -> bool {
        let extsk = sapling::zip32::ExtendedSpendingKey::master(&[7u8; 32]).expect("a valid master key");
        #[allow(deprecated)]
        let extfvk = extsk.to_extended_full_viewing_key();
        let (_, address) = extfvk.default_address();
        let note = Note::from_parts(address, NoteValue::from_raw(100_000), rseed);
        let encryptor = sapling_note_encryption(None, note.clone(), [0u8; 512], &mut os_rng());
        let enc = encryptor.encrypt_note_plaintext();
        let compact = CompactOutputDescription {
            ephemeral_key: sapling::note_encryption::SaplingDomain::epk_bytes(encryptor.epk()),
            cmu: note.cmu(),
            enc_ciphertext: enc.as_ref()[..COMPACT_NOTE_SIZE].try_into().unwrap(),
        };
        let ivk = PreparedIncomingViewingKey::new(&extfvk.fvk().vk.ivk());
        try_sapling_compact_note_decryption(&ivk, &compact, enforcement).is_some()
    }

    /// The defect: ARRR has no Canopy, upstream derives ZIP-212 enforcement solely
    /// from Canopy, and so the coin's own parameters yield `Off` -- which accepts
    /// only the pre-ZIP-212 lead byte. Every note a modern Pirate wallet sends
    /// carries the post-ZIP-212 byte and is discarded without an error, so the
    /// payment never appears. This pins the cause, so the fix below cannot be
    /// mistaken for a no-op.
    #[test]
    fn the_coins_own_parameters_reject_post_zip212_notes() {
        let height = BlockHeight::from_u32(4_138_653);
        assert_eq!(zip212_enforcement(&arrr_params(), height), Zip212Enforcement::Off);
        assert!(
            note_decrypts(rseed_from_sender(Zip212Enforcement::Off), Zip212Enforcement::Off),
            "a pre-ZIP-212 note must still decrypt"
        );
        assert!(
            !note_decrypts(rseed_from_sender(Zip212Enforcement::On), Zip212Enforcement::Off),
            "this is the bug being fixed: a post-ZIP-212 note is silently dropped"
        );
    }

    /// Pirate accepts both plaintext versions at every height. The decryption
    /// parameters must reproduce that, which upstream expresses as the grace
    /// period (R39.8.0am).
    #[test]
    fn decryption_parameters_accept_both_note_plaintext_versions() {
        let params = ZcoinDecryptionParams::new(arrr_params());
        for height in [152_855u32, 4_138_653, 0xEFFF_FFFF] {
            assert_eq!(
                zip212_enforcement(&params, BlockHeight::from_u32(height)),
                Zip212Enforcement::GracePeriod,
                "enforcement must stay in the grace period at height {}",
                height
            );
        }
        assert!(note_decrypts(
            rseed_from_sender(Zip212Enforcement::Off),
            Zip212Enforcement::GracePeriod
        ));
        assert!(note_decrypts(
            rseed_from_sender(Zip212Enforcement::On),
            Zip212Enforcement::GracePeriod
        ));
    }

    /// The hazard that rules out simply lying to the shared parameters:
    /// `BranchId::for_height` returns the branch of the last *active* upgrade, so a
    /// Canopy reporting active would move every transaction we sign off the Sapling
    /// branch and make it invalid. The decryption parameters are allowed to report
    /// Canopy active precisely because nothing that builds a transaction ever sees
    /// them -- and the coin's real parameters must keep resolving to Sapling.
    #[test]
    fn the_real_parameters_still_resolve_to_the_sapling_branch() {
        let height = BlockHeight::from_u32(4_138_653);
        assert_eq!(BranchId::for_height(&arrr_params(), height), BranchId::Sapling);
        // And the decryption wrapper would not be safe to build with, which is why
        // it is confined to decryption call sites.
        assert_ne!(
            BranchId::for_height(&ZcoinDecryptionParams::new(arrr_params()), height),
            BranchId::Sapling,
            "if this ever becomes Sapling the confinement rule can be relaxed -- until then it must not be"
        );
    }
}

#[cfg(test)]
mod ironwood_swap_freeze_tests {
    use super::*;

    /// What the gate functions are given to model a build that cannot construct version 6. The
    /// production build can, so the gates never engage in it (`IRONWOOD_V6_SUPPORTED`); these tests
    /// pin the rules for the build the gates exist for.
    const BUILD_WITHOUT_V6: bool = false;

    /// Pirate mainnet Ironwood activation: Sat 3 Oct 2026 19:00:00 UTC.
    ///
    /// Aliases the production constant so the two cannot drift.
    const ARRR_IRONWOOD_ACTIVATION: u32 = ARRR_IRONWOOD_ACTIVATION_TIME;
    /// The moment the freeze engages for that activation: 1 Oct 2026 23:40:00 UTC.
    const ARRR_FREEZE_START: u64 = ARRR_IRONWOOD_ACTIVATION as u64 - IRONWOOD_SWAP_FREEZE_MARGIN_SECS;

    fn frozen_at(now_sec: u64) -> bool {
        ironwood_swap_freeze_active_at(
            Some(ARRR_IRONWOOD_ACTIVATION),
            BUILD_WITHOUT_V6,
            IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
            now_sec,
        )
    }

    /// A coin that declares no Ironwood upgrade is never frozen, whatever the clock
    /// says. Every non-Pirate shielded coin depends on this.
    #[test]
    fn a_coin_without_an_ironwood_upgrade_is_never_frozen() {
        for now in [0, ARRR_FREEZE_START, u64::MAX] {
            assert!(!ironwood_swap_freeze_active_at(
                None,
                BUILD_WITHOUT_V6,
                IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
                now
            ));
        }
    }

    /// Once the builder can emit v6 the freeze must lift entirely, including after
    /// activation -- otherwise flipping the capability flag would leave the coin
    /// permanently untradeable.
    #[test]
    fn a_v6_capable_build_is_never_frozen() {
        for now in [ARRR_FREEZE_START, ARRR_IRONWOOD_ACTIVATION as u64 + 86_400] {
            assert!(!ironwood_swap_freeze_active_at(
                Some(ARRR_IRONWOOD_ACTIVATION),
                true,
                IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
                now
            ));
        }
    }

    /// The boundary is exact and one-way: trading right up to the cut-off, frozen
    /// from it onwards, and it never lifts by itself after activation.
    #[test]
    fn the_freeze_engages_at_the_cutoff_and_does_not_lift() {
        assert!(
            !frozen_at(ARRR_FREEZE_START - 1),
            "a second before the cut-off must still trade"
        );
        assert!(frozen_at(ARRR_FREEZE_START), "the cut-off itself must freeze");
        assert!(frozen_at(ARRR_FREEZE_START + 1));
        assert!(
            frozen_at(ARRR_IRONWOOD_ACTIVATION as u64),
            "activation itself stays frozen"
        );
        assert!(
            frozen_at(ARRR_IRONWOOD_ACTIVATION as u64 + 365 * 86_400),
            "the freeze must not lift on its own long after activation"
        );
    }

    /// The margin must cover the longest HTLC this framework can produce, so a
    /// payment made in the last tradeable second is still refundable before
    /// activation. 156 000 s = PAYMENT_LOCKTIME(7 800) * 10 (legacy slow-coin rule)
    /// * 2 (the maker leg). `mm2_main` holds the matching guard against the live
    /// constant.
    #[test]
    fn the_margin_covers_the_longest_maker_payment_lock() {
        const PAYMENT_LOCKTIME: u64 = 3600 * 2 + 300 * 2;
        assert_eq!(PAYMENT_LOCKTIME, 7_800);
        let longest_lock = PAYMENT_LOCKTIME * 10 * 2;
        assert!(
            IRONWOOD_SWAP_FREEZE_MARGIN_SECS >= longest_lock,
            "freeze margin {} must cover the longest maker payment lock {}",
            IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
            longest_lock
        );
        // The lock alone is not enough: the swap machines wait `lock + 3700` before
        // refunding, and the refund still has to be mined.
        assert!(
            IRONWOOD_SWAP_FREEZE_MARGIN_SECS >= longest_lock + 3_700,
            "freeze margin {} must also cover the refund grace",
            IRONWOOD_SWAP_FREEZE_MARGIN_SECS
        );
        // The whole point: a payment made at the last tradeable instant must still
        // be refundable, and mined, before activation.
        assert!((ARRR_FREEZE_START - 1) + longest_lock + 3_700 < ARRR_IRONWOOD_ACTIVATION as u64);
    }

    /// From activation the network accepts only the new transaction format, so a
    /// build without it must refuse rather than emit something unspendable.
    #[test]
    fn building_is_refused_from_activation_onwards() {
        let refused = |now| ironwood_build_refused_at(Some(ARRR_IRONWOOD_ACTIVATION), BUILD_WITHOUT_V6, now);
        assert!(
            !refused(ARRR_IRONWOOD_ACTIVATION as u64 - 1),
            "a second before activation must still build"
        );
        assert!(
            refused(ARRR_IRONWOOD_ACTIVATION as u64),
            "activation itself must refuse"
        );
        assert!(refused(ARRR_IRONWOOD_ACTIVATION as u64 + 365 * 86_400));
    }

    /// A coin with no Ironwood upgrade, and a build that can produce the new
    /// format, must both be unaffected -- otherwise flipping the capability flag
    /// would leave the coin permanently unable to transact.
    #[test]
    fn building_is_never_refused_without_an_upgrade_or_with_v6_support() {
        for now in [0, ARRR_IRONWOOD_ACTIVATION as u64, u64::MAX] {
            assert!(!ironwood_build_refused_at(None, BUILD_WITHOUT_V6, now));
            assert!(!ironwood_build_refused_at(Some(ARRR_IRONWOOD_ACTIVATION), true, now));
        }
    }

    /// The two gates are deliberately staggered, and the order matters: trading
    /// stops first so that no swap is still in flight when building stops. If the
    /// build gate ever moved earlier than the freeze, a swap begun just before the
    /// freeze could be unable to spend or refund itself.
    #[test]
    fn the_swap_freeze_starts_before_building_is_refused() {
        let freeze_start = ARRR_IRONWOOD_ACTIVATION as u64 - IRONWOOD_SWAP_FREEZE_MARGIN_SECS;
        let build_stop = ARRR_IRONWOOD_ACTIVATION as u64;
        assert!(freeze_start < build_stop, "trading must stop before building does");

        // In the window between them: no new swaps, but spends and refunds of
        // existing ones still build -- which is the entire purpose of the window.
        let midpoint = freeze_start + (build_stop - freeze_start) / 2;
        assert!(ironwood_swap_freeze_active_at(
            Some(ARRR_IRONWOOD_ACTIVATION),
            BUILD_WITHOUT_V6,
            IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
            midpoint
        ));
        assert!(
            !ironwood_build_refused_at(Some(ARRR_IRONWOOD_ACTIVATION), BUILD_WITHOUT_V6, midpoint),
            "an in-flight swap must still be able to spend or refund during the freeze window"
        );
        // And the window is wide enough for the longest payment lock to expire.
        assert!(build_stop - freeze_start >= IRONWOOD_SWAP_FREEZE_MARGIN_SECS);
    }

    /// An activation time closer to the epoch than the margin must clamp rather
    /// than wrap. Such a time is already in the past, so the coin being frozen
    /// throughout is the correct answer -- the point is that the subtraction must
    /// not underflow into a cut-off near `u64::MAX`, which would leave the coin
    /// permanently *tradeable* right through its own upgrade.
    #[test]
    fn an_activation_time_inside_the_margin_clamps_instead_of_wrapping() {
        for now in [0, 1, ARRR_FREEZE_START] {
            assert!(
                ironwood_swap_freeze_active_at(Some(10), BUILD_WITHOUT_V6, IRONWOOD_SWAP_FREEZE_MARGIN_SECS, now),
                "an activation already in the past must freeze, not wrap (now={})",
                now
            );
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod ironwood_consensus_param_tests {
    use super::*;

    /// See `ironwood_swap_freeze_tests::BUILD_WITHOUT_V6`.
    const BUILD_WITHOUT_V6: bool = false;

    /// The ARRR mainnet `consensus_params` as published in `GLEECBTC/coins`, which
    /// carries no Ironwood keys. It must keep parsing, with both fields absent.
    fn arrr_params_without_ironwood() -> Json {
        json!({
            "overwinter_activation_height": 152855,
            "sapling_activation_height": 152855,
            "blossom_activation_height": null,
            "heartwood_activation_height": null,
            "canopy_activation_height": null,
            "coin_type": 133,
            "hrp_sapling_extended_spending_key": "secret-extended-key-main",
            "hrp_sapling_extended_full_viewing_key": "zxviews",
            "hrp_sapling_payment_address": "zs",
            "b58_pubkey_address_prefix": [0x1c, 0xb8],
            "b58_script_address_prefix": [0x1c, 0xbd]
        })
    }

    /// An older binary must not choke on a newer coin file, and a newer binary must
    /// not require one: both fields are optional and defaulted.
    #[test]
    fn ironwood_params_are_optional_in_both_directions() {
        let without: ZcoinConsensusParams = serde_json::from_value(arrr_params_without_ironwood()).unwrap();
        assert_eq!(without.ironwood_activation_time(), None);
        assert_eq!(without.ironwood_activation_height(), None);

        let mut with_time = arrr_params_without_ironwood();
        with_time["ironwood_activation_time"] = json!(1_791_054_000u32);
        let parsed: ZcoinConsensusParams = serde_json::from_value(with_time).unwrap();
        assert_eq!(parsed.ironwood_activation_time(), Some(1_791_054_000));
        assert_eq!(parsed.ironwood_activation_height(), None);

        let mut with_both = arrr_params_without_ironwood();
        with_both["ironwood_activation_time"] = json!(1_791_054_000u32);
        with_both["ironwood_activation_height"] = json!(4_141_710u32);
        let parsed: ZcoinConsensusParams = serde_json::from_value(with_both).unwrap();
        assert_eq!(parsed.ironwood_activation_time(), Some(1_791_054_000));
        assert_eq!(parsed.ironwood_activation_height(), Some(4_141_710));

        // Explicit nulls are equivalent to absence.
        let mut nulls = arrr_params_without_ironwood();
        nulls["ironwood_activation_time"] = Json::Null;
        nulls["ironwood_activation_height"] = Json::Null;
        let parsed: ZcoinConsensusParams = serde_json::from_value(nulls).unwrap();
        assert_eq!(parsed.ironwood_activation_time(), None);
        assert_eq!(parsed.ironwood_activation_height(), None);
    }

    /// Every published ARRR coin configuration omits `ironwood_activation_time`, so
    /// without a built-in value neither gate would ever engage in production. The
    /// built-in one must arm them from the coin file as it actually ships.
    #[test]
    fn builtin_activation_time_arms_the_gates_when_the_coin_file_omits_it() {
        let params: ZcoinConsensusParams = serde_json::from_value(arrr_params_without_ironwood()).unwrap();
        // The field really is absent — the point of the test.
        assert_eq!(params.ironwood_activation_time(), None);

        let effective = effective_ironwood_activation_time(&params, "ARRR");
        assert_eq!(effective, Some(ARRR_IRONWOOD_ACTIVATION_TIME));

        // And the gates fire off it, on the same schedule as a configured value.
        let freeze_start = ARRR_IRONWOOD_ACTIVATION_TIME as u64 - IRONWOOD_SWAP_FREEZE_MARGIN_SECS;
        assert!(!ironwood_swap_freeze_active_at(
            effective,
            BUILD_WITHOUT_V6,
            IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
            freeze_start - 1,
        ));
        assert!(ironwood_swap_freeze_active_at(
            effective,
            BUILD_WITHOUT_V6,
            IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
            freeze_start,
        ));
        assert!(!ironwood_build_refused_at(
            effective,
            BUILD_WITHOUT_V6,
            ARRR_IRONWOOD_ACTIVATION_TIME as u64 - 1
        ));
        assert!(ironwood_build_refused_at(
            effective,
            BUILD_WITHOUT_V6,
            ARRR_IRONWOOD_ACTIVATION_TIME as u64
        ));
    }

    /// Configuration overrides the built-in, so a moved activation time stays a data
    /// change rather than a release.
    #[test]
    fn configured_activation_time_overrides_the_builtin() {
        let moved = ARRR_IRONWOOD_ACTIVATION_TIME + 86_400;
        let mut cfg = arrr_params_without_ironwood();
        cfg["ironwood_activation_time"] = json!(moved);
        let params: ZcoinConsensusParams = serde_json::from_value(cfg).unwrap();

        assert_eq!(effective_ironwood_activation_time(&params, "ARRR"), Some(moved));
        // The built-in must not win, or a delayed upgrade could not be followed.
        assert_ne!(
            effective_ironwood_activation_time(&params, "ARRR"),
            Some(ARRR_IRONWOOD_ACTIVATION_TIME)
        );
    }

    /// The opt-out still beats both the built-in value and an explicitly configured one as
    /// the freeze and refusal inputs, although neither engages while version 6 is
    /// supported.
    #[test]
    fn ironwood_gate_disabled_suppresses_both_the_builtin_and_a_configured_time() {
        let mut off = arrr_params_without_ironwood();
        off["ironwood_gate_disabled"] = json!(true);
        let params: ZcoinConsensusParams = serde_json::from_value(off).unwrap();
        assert!(params.ironwood_gate_disabled());
        assert_eq!(effective_ironwood_activation_time(&params, "ARRR"), None);

        let mut off_with_time = arrr_params_without_ironwood();
        off_with_time["ironwood_gate_disabled"] = json!(true);
        off_with_time["ironwood_activation_time"] = json!(ARRR_IRONWOOD_ACTIVATION_TIME);
        let params: ZcoinConsensusParams = serde_json::from_value(off_with_time).unwrap();
        assert_eq!(effective_ironwood_activation_time(&params, "ARRR"), None);

        // Defaulting matters as much as the switch: an existing coin file that says
        // nothing must not be read as opting out.
        let silent: ZcoinConsensusParams = serde_json::from_value(arrr_params_without_ironwood()).unwrap();
        assert!(!silent.ironwood_gate_disabled());
    }

    /// The built-in value is keyed on ticker, so a shielded coin with no Ironwood
    /// upgrade must not inherit Pirate's activation time from ARRR-shaped parameters.
    #[test]
    fn builtin_applies_only_to_known_tickers() {
        let params: ZcoinConsensusParams = serde_json::from_value(arrr_params_without_ironwood()).unwrap();
        for ticker in ["ZOMBIE", "ARRR-segwit", "arrr", "", "KMD"] {
            assert_eq!(
                effective_ironwood_activation_time(&params, ticker),
                None,
                "{ticker} must not inherit Pirate's activation time"
            );
        }
    }

    /// Pirate's test and regtest networks activate Ironwood at a *height* with no
    /// timestamp (testnet at 297), so the mainnet timestamp describes neither. A
    /// build-time default must not gate them off a value that does not apply.
    #[test]
    fn builtin_is_withheld_from_test_and_regtest_parameters() {
        for (hrp_addr, hrp_key) in [
            (
                zcash_address::constants::testnet::HRP_SAPLING_PAYMENT_ADDRESS,
                zcash_keys::constants::testnet::HRP_SAPLING_EXTENDED_SPENDING_KEY,
            ),
            (
                zcash_address::constants::regtest::HRP_SAPLING_PAYMENT_ADDRESS,
                zcash_keys::constants::regtest::HRP_SAPLING_EXTENDED_SPENDING_KEY,
            ),
        ] {
            let mut cfg = arrr_params_without_ironwood();
            cfg["hrp_sapling_payment_address"] = json!(hrp_addr);
            cfg["hrp_sapling_extended_spending_key"] = json!(hrp_key);
            let params: ZcoinConsensusParams = serde_json::from_value(cfg).unwrap();
            assert!(!matches!(params.network_type_hint(), NetworkType::Main));
            assert_eq!(
                effective_ironwood_activation_time(&params, "ARRR"),
                None,
                "{hrp_addr} parameters must not take the mainnet built-in"
            );
        }

        // An explicit configured value still applies on those networks — the
        // withholding is of the *default*, not of the feature.
        let mut cfg = arrr_params_without_ironwood();
        cfg["hrp_sapling_payment_address"] = json!(zcash_address::constants::testnet::HRP_SAPLING_PAYMENT_ADDRESS);
        cfg["hrp_sapling_extended_spending_key"] =
            json!(zcash_keys::constants::testnet::HRP_SAPLING_EXTENDED_SPENDING_KEY);
        cfg["ironwood_activation_time"] = json!(1_700_000_000u32);
        let params: ZcoinConsensusParams = serde_json::from_value(cfg).unwrap();
        assert_eq!(effective_ironwood_activation_time(&params, "ARRR"), Some(1_700_000_000));
    }

    /// The refusal is a condition the user resolves by upgrading, not a server
    /// fault, so it must not reach a caller as an internal error / HTTP 500 --
    /// which is how it first shipped. After 3 Oct every ARRR withdrawal takes this
    /// path, and a GUI showing "Internal error" would read as a broken wallet
    /// rather than an actionable prompt.
    #[test]
    fn the_ironwood_refusal_is_reported_as_unsupported_not_as_an_internal_error() {
        use crate::lp_coins_errors::WithdrawError;
        use common::HttpStatusCode;

        let refusal = GenTxError::IronwoodUpgradeUnsupported {
            coin: "ARRR".to_owned(),
            activation_time: ARRR_IRONWOOD_ACTIVATION_TIME,
        };
        let message = refusal.to_string();
        let withdraw: WithdrawError = refusal.into();

        assert!(
            matches!(withdraw, WithdrawError::UnsupportedAfterNetworkUpgrade(_)),
            "expected UnsupportedAfterNetworkUpgrade, got {withdraw:?}"
        );
        assert_eq!(withdraw.status_code(), common::StatusCode::BAD_REQUEST);
        // The reason must survive the conversion: it names the coin and the time.
        let reported = withdraw.to_string();
        assert!(reported.contains("ARRR"), "{reported}");
        assert!(
            reported.contains(&ARRR_IRONWOOD_ACTIVATION_TIME.to_string()),
            "{reported}"
        );
        assert!(reported.contains(&message), "{reported}");
    }

    /// Step E binds `Nu6_3` to the Ironwood height, and only that upgrade: the unused Zcash
    /// upgrades (Nu5 .. Nu6_2) stay unmapped, because the builder derives the consensus branch ID
    /// from exactly these lookups and Pirate has none of them. Below the height the branch is
    /// Sapling's, from it Ironwood's.
    #[test]
    fn the_ironwood_height_moves_the_branch_id_and_nothing_else_does() {
        let mut with_height = arrr_params_without_ironwood();
        with_height["ironwood_activation_time"] = json!(1_791_054_000u32);
        with_height["ironwood_activation_height"] = json!(4_141_710u32);
        let params: ZcoinConsensusParams = serde_json::from_value(with_height).unwrap();

        for nu in [
            NetworkUpgrade::Nu5,
            NetworkUpgrade::Nu6,
            NetworkUpgrade::Nu6_1,
            NetworkUpgrade::Nu6_2,
        ] {
            assert_eq!(params.activation_height(nu), None, "{:?} must stay unmapped", nu);
        }
        assert_eq!(
            params.activation_height(NetworkUpgrade::Sapling),
            Some(BlockHeight::from_u32(152_855))
        );
        assert_eq!(
            params.activation_height(NetworkUpgrade::Nu6_3),
            Some(BlockHeight::from_u32(4_141_710))
        );
        assert_eq!(
            BranchId::for_height(&params, BlockHeight::from_u32(4_141_709)),
            BranchId::Sapling
        );
        assert_eq!(
            BranchId::for_height(&params, BlockHeight::from_u32(4_141_710)),
            BranchId::Nu6_3
        );

        // The activation *time* alone moves nothing: it is data for discovery, not a height.
        let mut time_only = arrr_params_without_ironwood();
        time_only["ironwood_activation_time"] = json!(1_791_054_000u32);
        let time_only: ZcoinConsensusParams = serde_json::from_value(time_only).unwrap();
        assert_eq!(time_only.activation_height(NetworkUpgrade::Nu6_3), None);
        assert_eq!(
            BranchId::for_height(&time_only, BlockHeight::from_u32(4_200_000)),
            BranchId::Sapling
        );
    }
}

/// CRD ch.39 T39.6.4f: the counterparty version-6 capability (R39.6.4f).
#[cfg(all(test, not(target_arch = "wasm32")))]
mod ironwood_v6_counterparty_tests {
    use super::*;
    use crate::coin_protocol_capability::declares_capability;

    /// See `ironwood_swap_freeze_tests::BUILD_WITHOUT_V6`.
    const BUILD_WITHOUT_V6: bool = false;
    const ACTIVATION: u32 = ARRR_IRONWOOD_ACTIVATION_TIME;
    const WINDOW_START: u64 = ACTIVATION as u64 - IRONWOOD_SWAP_FREEZE_MARGIN_SECS;
    /// The word {"tx_v6": true}: map(1), str(5) "tx_v6", true.
    const WORD: [u8; 8] = [0x81, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc3];
    /// The word {"tx_v6": false}.
    const FALSE_WORD: [u8; 8] = [0x81, 0xa5, b't', b'x', b'_', b'v', b'6', 0xc2];

    fn arrr_params(extra: Json) -> ZcoinConsensusParams {
        let mut cfg = json!({
            "overwinter_activation_height": 152855,
            "sapling_activation_height": 152855,
            "blossom_activation_height": null,
            "heartwood_activation_height": null,
            "canopy_activation_height": null,
            "coin_type": 133,
            "hrp_sapling_extended_spending_key": "secret-extended-key-main",
            "hrp_sapling_extended_full_viewing_key": "zxviews",
            "hrp_sapling_payment_address": "zs",
            "b58_pubkey_address_prefix": [0x1c, 0xb8],
            "b58_script_address_prefix": [0x1c, 0xbd]
        });
        for (key, value) in extra.as_object().unwrap() {
            cfg[key] = value.clone();
        }
        serde_json::from_value(cfg).unwrap()
    }

    /// The first value of a shielded coin: its encoded address format.
    fn first_value() -> Vec<u8> { rmp_serde::to_vec(&crate::utxo::UtxoAddressFormat::Standard).unwrap() }

    /// The bytes ARRR would send, as the coin methods compute them from `params`.
    fn sent_by(params: &ZcoinConsensusParams, ticker: &str, v6_supported: bool) -> Vec<u8> {
        v6_protocol_info(
            first_value(),
            &[],
            configured_or_builtin_ironwood_time(params, ticker),
            params.effective_ironwood_activation_height(),
            v6_supported,
        )
    }

    /// Whether the acceptance check declines `info` for `params` at `now_sec` (the coin's own method
    /// composes exactly these two functions around the log).
    fn declined(params: &ZcoinConsensusParams, ticker: &str, info: &Option<Vec<u8>>, now_sec: u64) -> bool {
        v6_counterparty_required_at(
            params.require_v6_counterparty(),
            configured_or_builtin_ironwood_time(params, ticker),
            params.effective_ironwood_activation_height(),
            IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
            now_sec,
        ) && v6_decline_cause(info).is_some()
    }

    fn with_word(first: &[u8], word: &[u8]) -> Option<Vec<u8>> { Some([first, word].concat()) }

    #[test]
    fn t39_6_4f_a_protocol_info_is_the_address_format_then_the_word() {
        let first = first_value();
        let arrr = arrr_params(json!({}));
        let sent = sent_by(&arrr, "ARRR", true);
        assert_eq!(sent, [first.as_slice(), &WORD].concat());
        // The first value is untouched, and a reader that stops after it sees the same format.
        assert_eq!(&sent[..first.len()], first.as_slice());
        assert!(declares_capability(&Some(sent), CAPABILITY_TX_V6));

        // A configured time or height, or a discovered height, is an upgrade too.
        for extra in [
            json!({"ironwood_activation_time": ACTIVATION}),
            json!({"ironwood_activation_height": 4_161_185u32}),
        ] {
            let params = arrr_params(extra);
            assert_eq!(sent_by(&params, "OTHER", true), [first.as_slice(), &WORD].concat());
        }
        let discovered = arrr_params(json!({}));
        assert_eq!(sent_by(&discovered, "OTHER", true), first);
        discovered.record_discovered_ironwood_height(4_161_185);
        assert_eq!(sent_by(&discovered, "OTHER", true), [first.as_slice(), &WORD].concat());

        // A coin without an Ironwood upgrade sends its bytes unchanged.
        assert_eq!(sent_by(&arrr, "OTHER", true), first);
        // So does a build that does not construct version 6: it has nothing to declare.
        assert_eq!(sent_by(&arrr, "ARRR", BUILD_WITHOUT_V6), first);
    }

    #[test]
    fn t39_6_4f_b_inside_the_window_a_counterparty_without_the_word_is_declined() {
        let params = arrr_params(json!({}));
        let first = first_value();
        let not_declared: Vec<(Option<Vec<u8>>, V6Decline)> = vec![
            (None, V6Decline::NoWord),
            (Some(Vec::new()), V6Decline::NoWord),
            (Some(first.clone()), V6Decline::NoWord),
            (with_word(&first, &[0x01]), V6Decline::MalformedWord),
            (with_word(&first, &WORD[..WORD.len() - 1]), V6Decline::MalformedWord),
            (with_word(&first, &FALSE_WORD), V6Decline::WithoutTxV6),
            (with_word(&first, &[0x80]), V6Decline::WithoutTxV6),
        ];
        for now in [WINDOW_START, ACTIVATION as u64, ACTIVATION as u64 + 365 * 86_400] {
            for (info, cause) in &not_declared {
                assert!(declined(&params, "ARRR", info, now), "{info:?} at {now}");
                assert_eq!(v6_decline_cause(info), Some(*cause), "{info:?}");
            }
            assert!(!declined(&params, "ARRR", &with_word(&first, &WORD), now));
            // Bytes after the word and other keys are ignored.
            let extended = [first.as_slice(), &[0x82, 0xa1, b'a', 0xc3], &WORD[1..], &[0xff]].concat();
            assert!(!declined(&params, "ARRR", &Some(extended), now));
        }
    }

    #[test]
    fn t39_6_4f_c_before_the_window_nothing_is_required_and_a_configured_height_opens_it() {
        let params = arrr_params(json!({}));
        let first = Some(first_value());
        assert!(!declined(&params, "ARRR", &first, WINDOW_START - 1));
        assert!(declined(&params, "ARRR", &first, WINDOW_START));

        // An activation time far ahead and no height: no window.
        let far = arrr_params(json!({"ironwood_activation_time": u32::MAX}));
        assert!(!declined(&far, "ARRR", &first, 1_800_000_000));
        // A configured height alone opens it, with no time anywhere.
        let height = arrr_params(json!({"ironwood_activation_height": 100u32}));
        assert!(declined(&height, "OTHER", &first, 0));
        // So does a discovered height.
        let discovered = arrr_params(json!({}));
        assert!(!declined(&discovered, "OTHER", &first, u64::MAX));
        discovered.record_discovered_ironwood_height(100);
        assert!(declined(&discovered, "OTHER", &first, 0));
        // A coin without an Ironwood upgrade requires nothing.
        assert!(!declined(&params, "OTHER", &first, u64::MAX));
        // A time within the margin of the epoch does not wrap.
        let early = arrr_params(json!({"ironwood_activation_time": 10}));
        assert!(declined(&early, "OTHER", &first, 0));
    }

    #[test]
    fn t39_6_4f_d_the_switch_and_the_gate_switch() {
        let first = Some(first_value());
        let now = ACTIVATION as u64;
        let default = arrr_params(json!({}));
        assert!(default.require_v6_counterparty());
        assert!(declined(&default, "ARRR", &first, now));

        // `false`: accepted, but the word is still sent.
        let off = arrr_params(json!({"require_v6_counterparty": false}));
        assert!(!off.require_v6_counterparty());
        assert!(!declined(&off, "ARRR", &first, now));
        assert!(!declined(&off, "ARRR", &None, now));
        assert_eq!(sent_by(&off, "ARRR", true), [first_value().as_slice(), &WORD].concat());

        // Optional in both directions: an explicit `true` parses, and so does a payload without the key.
        assert!(arrr_params(json!({"require_v6_counterparty": true})).require_v6_counterparty());
        let serialized = serde_json::to_value(&default).unwrap();
        assert!(serde_json::from_value::<ZcoinConsensusParams>(serialized).is_ok());

        // `ironwood_gate_disabled` changes none of the outcomes, for the word or the requirement.
        for extra in [
            json!({"ironwood_gate_disabled": true}),
            json!({"ironwood_gate_disabled": true, "require_v6_counterparty": false}),
        ] {
            let gate = arrr_params(extra.clone());
            let expected = extra.get("require_v6_counterparty").is_none();
            assert_eq!(declined(&gate, "ARRR", &first, now), expected);
            assert!(!declined(&gate, "ARRR", &with_word(&first_value(), &WORD), now));
            assert_eq!(sent_by(&gate, "ARRR", true), [first_value().as_slice(), &WORD].concat());
        }
    }

    #[test]
    fn t39_6_4f_e_logs_one_debug_per_decline_and_one_warning_per_hour() {
        let mut log = V6DeclineLog::default();
        let t0 = 1_800_000_000u64;

        // The first decline warns at once, with a count of one.
        let first = log.record("ARRR", V6Decline::NoWord, t0);
        assert!(first.debug.contains("ARRR") && first.debug.contains("no capability word"));
        let warning = first.warning.expect("first decline warns");
        assert!(warning.contains("ARRR") && warning.contains("declined 1 "), "{warning}");

        // Within the hour: a debug line each, no warning, and the cause is named.
        let causes = [
            (V6Decline::NoWord, "no capability word"),
            (V6Decline::MalformedWord, "malformed capability word"),
            (V6Decline::WithoutTxV6, "without tx_v6"),
        ];
        for (i, (cause, text)) in causes.iter().enumerate() {
            let lines = log.record("ARRR", *cause, t0 + 1 + i as u64 * 600);
            assert!(lines.debug.contains(text), "{}", lines.debug);
            assert!(lines.warning.is_none());
        }
        assert!(log
            .record("ARRR", V6Decline::NoWord, t0 + V6_DECLINE_WARNING_INTERVAL_SECS - 1)
            .warning
            .is_none());

        // At the hour: one warning carrying the 4 declines since the previous warning plus this one.
        let at_hour = log.record("ARRR", V6Decline::NoWord, t0 + V6_DECLINE_WARNING_INTERVAL_SECS);
        let warning = at_hour.warning.expect("warns again after an hour");
        assert!(warning.contains("declined 5 "), "{warning}");

        // The count starts again, and the hour is counted from the last warning.
        assert!(log
            .record("ARRR", V6Decline::NoWord, t0 + V6_DECLINE_WARNING_INTERVAL_SECS + 1)
            .warning
            .is_none());
        let next = log.record("ARRR", V6Decline::NoWord, t0 + 2 * V6_DECLINE_WARNING_INTERVAL_SECS);
        assert!(next.warning.expect("warns").contains("declined 2 "));

        // The state is per coin instance, and a clock that steps back does not warn.
        let mut other = V6DeclineLog::default();
        assert!(other.record("ARRR", V6Decline::NoWord, 5).warning.is_some());
        assert!(other.record("ARRR", V6Decline::NoWord, 0).warning.is_none());
    }

    #[test]
    fn t39_6_4f_e_the_log_lines_do_not_carry_the_protocol_information() {
        let mut log = V6DeclineLog::default();
        let lines = log.record("ARRR", V6Decline::MalformedWord, 1);
        let text = format!("{} {}", lines.debug, lines.warning.unwrap());
        assert!(!text.contains("0x") && !text.contains('['), "{text}");
    }

    /// `is_coin_protocol_supported` consults the freeze first and returns on it, before it reads the
    /// counterparty's bytes; the freeze predicate takes no protocol information at all. So for a build
    /// without version 6 every counterparty is declined inside the window, whatever its word says.
    #[test]
    fn t39_6_4f_f_the_freeze_still_declines_everything_for_a_build_without_v6() {
        let frozen = |now| {
            ironwood_swap_freeze_active_at(
                Some(ACTIVATION),
                BUILD_WITHOUT_V6,
                IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
                now,
            )
        };
        // Such a build declares nothing itself.
        assert_eq!(
            sent_by(&arrr_params(json!({})), "ARRR", BUILD_WITHOUT_V6),
            first_value()
        );
        for now in [WINDOW_START, ACTIVATION as u64, ACTIVATION as u64 + 365 * 86_400] {
            assert!(frozen(now));
        }
        assert!(!frozen(WINDOW_START - 1));
        // A build with version 6 is not frozen, and then only the word decides.
        assert!(!ironwood_swap_freeze_active_at(
            Some(ACTIVATION),
            true,
            IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
            ACTIVATION as u64
        ));
    }

    // --- CRD ch.59 §59.4C, T16 (a) and (c): the required set, and its parity with the acceptance check ---

    /// The required set of an activated coin with `params`, as `ZCoin::v6_required_capabilities_at` reads it:
    /// the shared cell of `params` holds a height discovered at run time.
    fn required_when_activated(params: &ZcoinConsensusParams, ticker: &str, now_sec: u64) -> Vec<&'static str> {
        v6_required_capabilities_from_params(params, ticker, now_sec)
    }

    /// The required set read from the configuration entry `params` were parsed from: a fresh parse knows no
    /// discovered height.
    fn required_from_configuration(params: &ZcoinConsensusParams, ticker: &str, now_sec: u64) -> Vec<&'static str> {
        let entry: ZcoinConsensusParams = serde_json::from_value(serde_json::to_value(params).unwrap()).unwrap();
        v6_required_capabilities_from_params(&entry, ticker, now_sec)
    }

    #[test]
    fn ch59_t16_a_a_shielded_coin_requires_tx_v6_inside_the_window_only() {
        let arrr = arrr_params(json!({}));
        let inside = [WINDOW_START, ACTIVATION as u64, ACTIVATION as u64 + 365 * 86_400];
        for now in inside {
            assert_eq!(required_when_activated(&arrr, "ARRR", now), vec![CAPABILITY_TX_V6]);
        }
        assert!(required_when_activated(&arrr, "ARRR", WINDOW_START - 1).is_empty());

        // Its switch off, and a coin without an Ironwood upgrade: nothing, at any time.
        let off = arrr_params(json!({"require_v6_counterparty": false}));
        let off_with_height =
            arrr_params(json!({"require_v6_counterparty": false, "ironwood_activation_height": 100u32}));
        for now in inside {
            assert!(required_when_activated(&off, "ARRR", now).is_empty());
            assert!(required_when_activated(&off_with_height, "OTHER", now).is_empty());
            assert!(required_when_activated(&arrr, "OTHER", now).is_empty());
        }

        // A configured height opens the window at any time; `ironwood_gate_disabled` changes nothing.
        let height = arrr_params(json!({"ironwood_activation_height": 100u32}));
        assert_eq!(required_when_activated(&height, "OTHER", 0), vec![CAPABILITY_TX_V6]);
        let gate = arrr_params(json!({"ironwood_gate_disabled": true}));
        assert_eq!(required_when_activated(&gate, "ARRR", ACTIVATION as u64), vec![
            CAPABILITY_TX_V6
        ]);

        // The set is the predicate of the acceptance check, at every instant.
        for params in [&arrr, &off, &height, &gate] {
            for ticker in ["ARRR", "OTHER"] {
                for now in [0, WINDOW_START - 1, WINDOW_START, ACTIVATION as u64, u64::MAX] {
                    let required = v6_counterparty_required_at(
                        params.require_v6_counterparty(),
                        configured_or_builtin_ironwood_time(params, ticker),
                        params.effective_ironwood_activation_height(),
                        IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
                        now,
                    );
                    assert_eq!(
                        !required_when_activated(params, ticker, now).is_empty(),
                        required,
                        "{ticker} at {now}"
                    );
                }
            }
        }
    }

    #[test]
    fn ch59_t16_a_the_activated_coin_and_its_configuration_entry_give_the_same_set() {
        // An Ironwood time or height that is configured or built in: both sources agree, at every instant.
        let cases = [
            ("ARRR", json!({})),
            ("ARRR", json!({"require_v6_counterparty": false})),
            ("ARRR", json!({"ironwood_gate_disabled": true})),
            ("OTHER", json!({})),
            ("OTHER", json!({"ironwood_activation_time": ACTIVATION})),
            ("OTHER", json!({"ironwood_activation_height": 4_161_185u32})),
            (
                "OTHER",
                json!({"ironwood_activation_height": 4_161_185u32, "require_v6_counterparty": false}),
            ),
        ];
        for (ticker, extra) in cases {
            let params = arrr_params(extra.clone());
            for now in [0, WINDOW_START - 1, WINDOW_START, ACTIVATION as u64, u64::MAX] {
                assert_eq!(
                    required_when_activated(&params, ticker, now),
                    required_from_configuration(&params, ticker, now),
                    "{ticker} {extra} at {now}"
                );
            }
        }

        // A height discovered at run time is known to the activated coin only (R59.4C.1).
        let discovered = arrr_params(json!({}));
        assert!(required_when_activated(&discovered, "OTHER", 0).is_empty());
        discovered.record_discovered_ironwood_height(100);
        assert_eq!(required_when_activated(&discovered, "OTHER", 0), vec![CAPABILITY_TX_V6]);
        assert!(required_from_configuration(&discovered, "OTHER", 0).is_empty());
    }

    /// One coin of the parity table: its required set and the capability decision of its acceptance check.
    struct ParityCoin {
        name: String,
        required: Vec<&'static str>,
        /// Whether the capability rule of the coin's acceptance check declines the value.
        declines_for_capability: Box<dyn Fn(&Option<Vec<u8>>) -> bool>,
    }

    /// A UTXO coin with the given resolved suffix and switch, and the same coin with the switch off: the twin
    /// shows the outcome of the first-value test alone.
    fn utxo_parity_coin(is_segwit: bool, suffix: u32, require_switch: bool) -> ParityCoin {
        use crate::utxo::rpc_clients::{NativeClient, NativeClientImpl, UtxoRpcClientEnum};
        use crate::utxo::utxo_common::suffix_counterparty_decline;
        use crate::utxo::utxo_standard::UtxoStandardCoin;
        use crate::utxo::utxo_tests::{utxo_coin_fields_for_test, utxo_coin_from_fields};

        let build = |require_switch: bool| -> UtxoStandardCoin {
            let client = NativeClient(Arc::new(NativeClientImpl::default()));
            let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Native(client), None, is_segwit);
            fields.conf.sighash_suffix = suffix;
            fields.conf.require_suffix_counterparty = require_switch;
            utxo_coin_from_fields(fields)
        };
        let coin = build(require_switch);
        let first_value_only = build(false);
        ParityCoin {
            name: format!("UTXO segwit={is_segwit} suffix={suffix:#x} switch={require_switch}"),
            required: coin.required_counterparty_capabilities(),
            declines_for_capability: Box::new(move |info| {
                let declines = suffix_counterparty_decline(suffix, require_switch, info).is_some();
                // The acceptance check itself: the first-value test, then the capability rule.
                assert_eq!(
                    coin.is_coin_protocol_supported(info),
                    first_value_only.is_coin_protocol_supported(info) && !declines,
                    "{info:?}"
                );
                declines
            }),
        }
    }

    fn shielded_parity_coin(ticker: &'static str, extra: Json, discovered: Option<u32>, now_sec: u64) -> ParityCoin {
        let params = arrr_params(extra.clone());
        if let Some(height) = discovered {
            params.record_discovered_ironwood_height(height);
        }
        ParityCoin {
            name: format!("shielded {ticker} {extra} discovered={discovered:?} at {now_sec}"),
            required: required_when_activated(&params, ticker, now_sec),
            declines_for_capability: Box::new(move |info| declined(&params, ticker, info, now_sec)),
        }
    }

    #[test]
    fn ch59_t16_c_an_order_is_not_presentable_exactly_when_the_acceptance_check_declines_for_a_capability() {
        use crate::coin_protocol_capability::{append_capability_word, missing_capabilities, CAPABILITY_SIGHASH_SUFFIX};

        const BC2_SUFFIX: u32 = 0x0132_4342;
        let now = ACTIVATION as u64;
        let coins = vec![
            utxo_parity_coin(false, 0, true),
            utxo_parity_coin(false, BC2_SUFFIX, true),
            utxo_parity_coin(false, BC2_SUFFIX, false),
            utxo_parity_coin(true, BC2_SUFFIX, true),
            utxo_parity_coin(true, 0, false),
            shielded_parity_coin("ARRR", json!({}), None, now),
            shielded_parity_coin("ARRR", json!({}), None, WINDOW_START - 1),
            shielded_parity_coin("ARRR", json!({"require_v6_counterparty": false}), None, now),
            shielded_parity_coin("OTHER", json!({}), None, now),
            shielded_parity_coin("OTHER", json!({"ironwood_activation_height": 100u32}), None, 0),
            shielded_parity_coin("OTHER", json!({}), Some(100), 0),
        ];

        let first = first_value();
        let suffix_word = append_capability_word(Vec::new(), &[CAPABILITY_SIGHASH_SUFFIX]);
        let both_words = append_capability_word(Vec::new(), &[CAPABILITY_SIGHASH_SUFFIX, CAPABILITY_TX_V6]);
        let values: Vec<Option<Vec<u8>>> = vec![
            None,
            Some(Vec::new()),
            Some(first.clone()),
            with_word(&first, &WORD),
            with_word(&first, &suffix_word),
            with_word(&first, &both_words),
            with_word(&first, &FALSE_WORD),
            with_word(&first, &WORD[..WORD.len() - 1]),
            with_word(&first, &suffix_word[..suffix_word.len() - 1]),
            with_word(&first, &[0x01]),
            with_word(&first, &[0x80]),
            Some(vec![0xc1]),
            with_word(&[0xc1], &both_words),
            Some([first.as_slice(), &both_words, &[0xff]].concat()),
        ];

        let (mut presentable_seen, mut unpresentable_seen) = (0, 0);
        for coin in &coins {
            for value in &values {
                let presentable = missing_capabilities(&coin.required, value.as_deref()).is_empty();
                assert_eq!(
                    !presentable,
                    (coin.declines_for_capability)(value),
                    "{} with {value:?}",
                    coin.name
                );
                if presentable {
                    presentable_seen += 1;
                } else {
                    unpresentable_seen += 1;
                }
            }
            // A coin that requires nothing never makes an order unpresentable.
            if coin.required.is_empty() {
                assert!(values.iter().all(|value| !(coin.declines_for_capability)(value)));
            }
        }
        // Both outcomes occur, so the equality above is not vacuous.
        assert!(presentable_seen > 0 && unpresentable_seen > 0);
        let requiring = coins.iter().filter(|coin| !coin.required.is_empty()).count();
        assert_eq!(requiring, 5);
    }

    // --- CRD ch.59 R59.4A.1: a shielded coin with a sighash suffix sends one word, not two ---

    /// The word {"sighash_suffix": true}: map(1), str(14) "sighash_suffix", true.
    const SUFFIX_WORD: [u8; 17] = [
        0x81, 0xae, b's', b'i', b'g', b'h', b'a', b's', b'h', b'_', b's', b'u', b'f', b'f', b'i', b'x', 0xc3,
    ];
    /// The word {"sighash_suffix": true, "tx_v6": true}: map(2), the two keys in ascending byte order.
    const SUFFIX_AND_V6_WORD: [u8; 24] = [
        0x82, 0xae, b's', b'i', b'g', b'h', b'a', b's', b'h', b'_', b's', b'u', b'f', b'f', b'i', b'x', 0xc3, 0xa5,
        b't', b'x', b'_', b'v', b'6', 0xc3,
    ];

    /// The bytes a shielded coin sends for `params`, with the `utxo_keys` it declares as a UTXO-family coin.
    fn sent_with_keys(params: &ZcoinConsensusParams, ticker: &str, utxo_keys: &[&'static str]) -> Vec<u8> {
        v6_protocol_info(
            first_value(),
            utxo_keys,
            configured_or_builtin_ironwood_time(params, ticker),
            params.effective_ironwood_activation_height(),
            true,
        )
    }

    /// Asserts that `sent` is the first value followed by exactly one complete MessagePack value.
    fn assert_one_value_after_the_first(sent: &[u8]) {
        use crate::coin_protocol_capability::skip_value;
        let first_end = skip_value(sent, 0).expect("the first value is complete");
        assert_eq!(&sent[..first_end], first_value().as_slice());
        assert_eq!(skip_value(sent, first_end), Some(sent.len()), "{sent:?}");
    }

    #[test]
    fn a_shielded_coin_with_a_suffix_and_tx_v6_sends_one_word_with_both_keys() {
        use crate::coin_protocol_capability::{declared_capabilities, CAPABILITY_SIGHASH_SUFFIX};

        let arrr = arrr_params(json!({}));
        let first = first_value();
        let expected = [first.as_slice(), &SUFFIX_AND_V6_WORD].concat();
        // The order the keys are handed in plays no part.
        for keys in [&[CAPABILITY_SIGHASH_SUFFIX][..], &[
            CAPABILITY_SIGHASH_SUFFIX,
            CAPABILITY_TX_V6,
        ]] {
            let sent = sent_with_keys(&arrr, "ARRR", keys);
            assert_eq!(sent, expected);
            assert_one_value_after_the_first(&sent);
            let declared = declared_capabilities(Some(&sent));
            assert!(declared.declares(CAPABILITY_SIGHASH_SUFFIX));
            assert!(declared.declares(CAPABILITY_TX_V6));
        }
        // A configured height is an upgrade too.
        let height = arrr_params(json!({"ironwood_activation_height": 4_161_185u32}));
        assert_eq!(sent_with_keys(&height, "OTHER", &[CAPABILITY_SIGHASH_SUFFIX]), expected);
    }

    #[test]
    fn a_shielded_coin_declaring_one_key_sends_the_same_bytes_as_before() {
        use crate::coin_protocol_capability::CAPABILITY_SIGHASH_SUFFIX;

        let arrr = arrr_params(json!({}));
        let first = first_value();

        // `tx_v6` alone: the bytes of R39.6.4f(a).
        let v6_only = sent_with_keys(&arrr, "ARRR", &[]);
        assert_eq!(v6_only, [first.as_slice(), &WORD].concat());
        assert_one_value_after_the_first(&v6_only);

        // `sighash_suffix` alone (no Ironwood upgrade, or a build without version 6): the bytes the UTXO
        // family sends for a non-zero suffix (CRD ch.61 R61.5A.1).
        let suffix_only = [first.as_slice(), &SUFFIX_WORD].concat();
        assert_eq!(
            suffix_only,
            append_capability_word(first.clone(), &[CAPABILITY_SIGHASH_SUFFIX])
        );
        assert_eq!(
            sent_with_keys(&arrr, "OTHER", &[CAPABILITY_SIGHASH_SUFFIX]),
            suffix_only
        );
        let without_v6 = v6_protocol_info(
            first.clone(),
            &[CAPABILITY_SIGHASH_SUFFIX],
            configured_or_builtin_ironwood_time(&arrr, "ARRR"),
            arrr.effective_ironwood_activation_height(),
            BUILD_WITHOUT_V6,
        );
        assert_eq!(without_v6, suffix_only);
        assert_one_value_after_the_first(&suffix_only);

        // Neither key: the address format alone.
        assert_eq!(sent_with_keys(&arrr, "OTHER", &[]), first);
        // A single key never gives the address format alone.
        assert_ne!(v6_only, first);
        assert_ne!(suffix_only, first);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod shielded_history_status_tests {
    use super::*;

    #[test]
    fn unscanned_wallet_db_does_not_report_finished_even_if_sapling_cache_synced() {
        let status = z_coin_history_sync_status(false, 10, true, None);
        match status {
            HistorySyncState::InProgress(info) => {
                assert_eq!(info["type"], "shielded_wallet_db_scan");
                assert_eq!(info["scanned_through"], 10);
            },
            HistorySyncState::Finished => panic!("wallet DB scan completion must gate Finished status"),
            other => panic!("unexpected status {:?}", other),
        }
    }

    #[test]
    fn finished_requires_wallet_db_and_sapling_cache_completion() {
        assert!(matches!(
            z_coin_history_sync_status(true, 10, true, None),
            HistorySyncState::Finished
        ));

        let status = z_coin_history_sync_status(true, 10, false, None);
        match status {
            HistorySyncState::InProgress(info) => assert_eq!(info["type"], "sapling_state_cache_scan"),
            HistorySyncState::Finished => panic!("sapling cache completion is still required"),
            other => panic!("unexpected status {:?}", other),
        }
    }

    /// A failed scan and a scan still running both leave the wallet database
    /// incomplete, so without the recorded failure the two report identically and
    /// a wallet that can no longer sync is indistinguishable from one catching up
    /// (R39.8.0au).
    #[test]
    fn a_failed_sync_is_reported_as_error_not_as_progress() {
        let status = z_coin_history_sync_status(false, 10, true, Some("all lightwalletd servers failed"));
        match status {
            HistorySyncState::Error(info) => {
                assert_eq!(info["message"], "all lightwalletd servers failed");
                assert_eq!(info["scanned_through"], 10);
            },
            other => panic!("a failed sync must not be reported as {:?}", other),
        }
    }

    /// The failure is reported even once the scan flag has been set, because a
    /// periodic sync can fail after the initial scan already completed.
    #[test]
    fn a_failure_after_a_completed_scan_still_reports_error() {
        assert!(matches!(
            z_coin_history_sync_status(true, 10, true, Some("could not reach the chain tip")),
            HistorySyncState::Error(_)
        ));
    }

    /// A later successful scan clears the record, so the state returns to normal
    /// rather than latching on the first failure.
    #[test]
    fn clearing_the_failure_restores_the_normal_state() {
        assert!(matches!(
            z_coin_history_sync_status(true, 10, true, None),
            HistorySyncState::Finished
        ));
    }
}

/// CRD ch.39 §39.11: a Light-mode coin is built with lightwalletd as its only backend (T39.11.a,
/// T39.11.b, R39.11.4g).
#[cfg(all(test, not(target_arch = "wasm32")))]
mod light_backend_tests {
    use super::*;
    use common::block_on;
    use mm2_core::mm_ctx::MmCtxBuilder;

    fn arrr_protocol_info() -> ZcoinProtocolInfo {
        serde_json::from_value(json!({
            "consensus_params": {
                "overwinter_activation_height": 152855,
                "sapling_activation_height": 152855,
                "blossom_activation_height": null,
                "heartwood_activation_height": null,
                "canopy_activation_height": null,
                "coin_type": 133,
                "hrp_sapling_extended_spending_key": "secret-extended-key-main",
                "hrp_sapling_extended_full_viewing_key": "zxviews",
                "hrp_sapling_payment_address": "zs",
                "b58_pubkey_address_prefix": [0x1c, 0xb8],
                "b58_script_address_prefix": [0x1c, 0xbd]
            },
            "z_derivation_path": "m/32'/133'"
        }))
        .unwrap()
    }

    fn builder_for<'a>(
        ctx: &'a MmArc,
        conf: &'a Json,
        params: &'a UtxoActivationParams,
        backend: ZcoinBackend,
    ) -> ZCoinBuilder<'a> {
        ZCoinBuilder::new(
            ctx,
            "ARRR",
            conf,
            params,
            &[1; 32],
            PathBuf::from("./for_tests"),
            None,
            ExtendedSpendingKey::master(&[7; 32]).expect("a valid master key"),
            true,
            arrr_protocol_info(),
            backend,
        )
    }

    /// The request still carries Electrum servers (deployed wallets send them unconditionally), but
    /// the client built for the coin is the lightwalletd one: nothing in the build path can open an
    /// Electrum connection for a ZHTLC coin.
    #[test]
    fn a_light_coin_is_built_on_lightwalletd_whatever_the_request_says_about_electrum() {
        let ctx = MmCtxBuilder::default().into_mm_arc();
        let conf = json!({ "coin": "ARRR", "txfee": 10000 });
        let params = UtxoActivationParams::from_legacy_req(&json!({
            "method": "electrum",
            "servers": [{ "url": "unreachable.invalid:10008" }]
        }))
        .unwrap();
        assert!(matches!(params.mode, crate::utxo::UtxoRpcMode::Electrum { .. }));

        let backend = ZcoinBackend::Light {
            light_wallet_d_servers: vec!["https://lightd1.example:443".to_owned()],
            electrum_servers: Vec::new(),
        };
        assert!(backend.mode().is_light());
        let builder = builder_for(&ctx, &conf, &params, backend);
        let client = block_on(builder.rpc_client()).unwrap();
        assert!(matches!(client, UtxoRpcClientEnum::LightWalletD(_)), "{client:?}");

        // A fixed fee is declared, so it is kept.
        let fee = block_on(builder.tx_fee(&client)).unwrap();
        assert!(matches!(fee, crate::utxo::TxFee::FixedPerKb(10000)));
    }

    /// T39.11.p / R39.11.5, R39.11.25(e): the activation keeps the Electrum servers for the fallback and
    /// opens no connection to them. A listening server sees no connection while the coin's client is
    /// built and while the fallback is made from the activation's list.
    #[test]
    fn a_light_coin_with_electrum_servers_opens_no_electrum_connection_at_activation() {
        use crate::utxo::rpc_clients::electrum_stub_server::{StubBehavior, StubServer};
        let ctx = MmCtxBuilder::default().into_mm_arc();
        let conf = json!({ "coin": "ARRR", "txfee": 10000 });
        let params = UtxoActivationParams::from_legacy_req(&json!({ "method": "enable" })).unwrap();
        block_on(async {
            let listening = StubServer::start(StubBehavior::Answer).await;
            let unreachable = ElectrumRpcRequest {
                url: "127.0.0.1:1".to_owned(),
                protocol: Default::default(),
                disable_cert_verification: false,
                spki_sha256: None,
                timeout_sec: None,
            };
            let backend = ZcoinBackend::Light {
                light_wallet_d_servers: vec!["https://lightd1.example:443".to_owned()],
                electrum_servers: vec![listening.request(), unreachable],
            };
            assert_eq!(backend.electrum_servers().len(), 2, "the list is kept as listed");
            let fallback =
                z_electrum_fallback::ElectrumFallback::for_activation(ctx.weak(), "ARRR", backend.electrum_servers());
            let builder = builder_for(&ctx, &conf, &params, backend);
            let client = builder
                .rpc_client()
                .await
                .expect("activation does not depend on Electrum");
            assert!(matches!(client, UtxoRpcClientEnum::LightWalletD(_)), "{client:?}");

            assert_eq!(listening.accepted(), 0, "no connection was opened");
            drop(fallback);
            assert_eq!(listening.accepted(), 0);
        });
    }

    /// The published mainnet ARRR entry has no `txfee`: it must build with the ZCoin fixed default of
    /// 10,000 (no estimation is involved), and a configured `txfee` still wins.
    #[test]
    fn a_light_coin_with_no_txfee_key_takes_the_zcoin_fixed_default() {
        let ctx = MmCtxBuilder::default().into_mm_arc();
        let params = UtxoActivationParams::from_legacy_req(&json!({ "method": "enable" })).unwrap();
        let conf = json!({ "coin": "ARRR" });
        let backend = ZcoinBackend::Light {
            light_wallet_d_servers: vec!["https://lightd1.example:443".to_owned()],
            electrum_servers: Vec::new(),
        };
        let builder = builder_for(&ctx, &conf, &params, backend);
        let client = block_on(builder.rpc_client()).unwrap();
        let fee = block_on(builder.tx_fee(&client)).unwrap();
        assert!(matches!(fee, crate::utxo::TxFee::FixedPerKb(10000)));
        assert_eq!(z_coin_ops::ZCOIN_DEFAULT_TX_FEE_SAT, 10_000);

        let configured = json!({ "coin": "ARRR", "txfee": 25000 });
        let builder = builder_for(&ctx, &configured, &params, ZcoinBackend::Light {
            light_wallet_d_servers: vec!["https://lightd1.example:443".to_owned()],
            electrum_servers: Vec::new(),
        });
        let client = block_on(builder.rpc_client()).unwrap();
        let fee = block_on(builder.tx_fee(&client)).unwrap();
        assert!(matches!(fee, crate::utxo::TxFee::FixedPerKb(25000)));
    }

    /// lightwalletd has no fee estimation: an explicit request for it (`txfee: 0`) is refused.
    #[test]
    fn a_light_coin_requesting_fee_estimation_is_refused() {
        let ctx = MmCtxBuilder::default().into_mm_arc();
        let params = UtxoActivationParams::from_legacy_req(&json!({ "method": "enable" })).unwrap();
        for conf in [json!({ "coin": "ARRR", "txfee": 0 })] {
            let backend = ZcoinBackend::Light {
                light_wallet_d_servers: vec!["https://lightd1.example:443".to_owned()],
                electrum_servers: Vec::new(),
            };
            let builder = builder_for(&ctx, &conf, &params, backend);
            let client = block_on(builder.rpc_client()).unwrap();
            let err = block_on(builder.tx_fee(&client)).unwrap_err();
            assert!(
                matches!(err.get_inner(), UtxoCoinBuildError::NoFixedFeeDeclared { .. }),
                "{err:?}"
            );
        }
    }

    /// A ZCoin entry that resolves to fee estimation or to the ZIP 317 rule is refused at activation with the
    /// text that names the fix (a swap spend or refund could not pay it); no `txfee` or a positive one builds.
    #[test]
    fn an_entry_without_a_fixed_fee_class_is_refused_at_activation() {
        let ctx = MmCtxBuilder::default().into_mm_arc();
        let params = UtxoActivationParams::from_legacy_req(&json!({ "method": "enable" })).unwrap();
        let light = || ZcoinBackend::Light {
            light_wallet_d_servers: vec!["https://lightd1.example:443".to_owned()],
            electrum_servers: Vec::new(),
        };
        let zip317 = json!({
            "coin": "ARRR", "overwintered": 1, "txversion": 5, "consensus_branch_id": "0x77190ad9", "txfee": 10000
        });
        let zip317_estimate = json!({
            "coin": "ARRR", "overwintered": 1, "txversion": 5, "consensus_branch_id": "0x77190ad9", "txfee": 0
        });
        for conf in [zip317, zip317_estimate] {
            let builder = builder_for(&ctx, &conf, &params, light());
            let client = block_on(builder.rpc_client()).unwrap();
            let err = block_on(builder.tx_fee(&client)).unwrap_err();
            assert!(
                matches!(err.get_inner(), UtxoCoinBuildError::ShieldedCoinNeedsFixedFee { .. }),
                "{err:?}"
            );
            assert!(
                err.to_string().contains("set a positive `txfee` or leave it out"),
                "{err}"
            );
        }
        // `txfee: 0` on the native backend (no lightwalletd check ahead of it).
        #[cfg(not(target_arch = "wasm32"))]
        {
            let conf = json!({ "coin": "ARRR", "txfee": 0 });
            let builder = builder_for(&ctx, &conf, &params, ZcoinBackend::Native);
            if let Ok(client) = block_on(builder.rpc_client()) {
                let err = block_on(builder.tx_fee(&client)).unwrap_err();
                assert!(
                    matches!(err.get_inner(), UtxoCoinBuildError::ShieldedCoinNeedsFixedFee { .. }),
                    "{err:?}"
                );
            }
        }
        for conf in [json!({ "coin": "ARRR" }), json!({ "coin": "ARRR", "txfee": 20000 })] {
            let builder = builder_for(&ctx, &conf, &params, light());
            let client = block_on(builder.rpc_client()).unwrap();
            assert!(block_on(builder.tx_fee(&client)).is_ok(), "{conf}");
        }
    }

    /// The minimum trading volume is ten times the fixed fee: 0.001 ARRR by default, scaled by a configured
    /// `txfee`, never below ten times the dust; a payment at the floor less the spend fee is positive.
    #[test]
    fn the_minimum_trading_volume_is_ten_times_the_fixed_fee() {
        use crate::utxo::TxFee;
        let multiple = z_coin_ops::ZCOIN_MIN_VOL_FEE_MULTIPLE;
        let default_fee = z_coin_ops::ZCOIN_DEFAULT_TX_FEE_SAT;
        assert_eq!(multiple, 10);
        assert_eq!(
            z_coin_ops::zcoin_min_trading_vol_sat(1000, &TxFee::FixedPerKb(default_fee)),
            100_000,
            "0.001 ARRR"
        );
        for fee in [default_fee, 25_000, 1_000] {
            let floor = z_coin_ops::zcoin_min_trading_vol_sat(0, &TxFee::FixedPerKb(fee));
            assert_eq!(floor, fee * multiple);
            assert!(floor - fee > 0);
        }
        // Dust still bounds it from below.
        assert_eq!(
            z_coin_ops::zcoin_min_trading_vol_sat(5_000, &TxFee::FixedPerKb(100)),
            50_000
        );
    }

    #[test]
    fn a_light_coin_without_a_lightwalletd_endpoint_is_not_built() {
        let ctx = MmCtxBuilder::default().into_mm_arc();
        let conf = json!({ "coin": "ARRR", "txfee": 10000 });
        let params = UtxoActivationParams::from_legacy_req(&json!({ "method": "enable" })).unwrap();
        let builder = builder_for(&ctx, &conf, &params, ZcoinBackend::Light {
            light_wallet_d_servers: Vec::new(),
            electrum_servers: Vec::new(),
        });
        let err = block_on(builder.rpc_client()).unwrap_err();
        assert!(
            matches!(err.get_inner(), UtxoCoinBuildError::NoLightwalletdServers { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn the_mode_is_carried_by_the_backend_and_not_inferred_from_the_client() {
        assert_eq!(ZcoinBackend::Native.mode(), ZcoinMode::Native);
        assert!(!ZcoinBackend::Native.mode().is_light());
        assert!(ZcoinBackend::Light {
            light_wallet_d_servers: vec!["https://lightd1.example:443".to_owned()],
            electrum_servers: Vec::new(),
        }
        .mode()
        .is_light());
    }

    /// CRD ch.59 R59.4A.1: a shielded entry with a non-zero `sighash_suffix` and without `overwintered: 1`
    /// passes the transparent build of activation (the configuration check refuses the suffix only together
    /// with `overwintered`), so the coin declares `sighash_suffix`, and with an Ironwood upgrade it sends one
    /// word holding both keys.
    #[test]
    fn a_shielded_entry_with_a_suffix_is_built_and_sends_one_word() {
        use crate::coin_protocol_capability::{declared_capabilities, CAPABILITY_SIGHASH_SUFFIX};

        let ctx = MmCtxBuilder::default().into_mm_arc();
        let params = UtxoActivationParams::from_legacy_req(&json!({ "method": "enable" })).unwrap();
        let light = || ZcoinBackend::Light {
            light_wallet_d_servers: vec!["https://lightd1.example:443".to_owned()],
            electrum_servers: Vec::new(),
        };

        let conf = json!({ "coin": "ARRR", "txfee": 10000, "sighash_suffix": "0x01324342" });
        let builder = builder_for(&ctx, &conf, &params, light());
        let fields = block_on(builder.build_utxo_fields_with_iguana_priv_key(&[1; 32])).unwrap();
        assert_eq!(fields.conf.sighash_suffix, 0x0132_4342);
        let keys = utxo_common::declared_capability_keys(&fields.conf);
        assert_eq!(keys, vec![CAPABILITY_SIGHASH_SUFFIX]);

        let address_format = rmp_serde::to_vec(&crate::utxo::UtxoAddressFormat::Standard).unwrap();
        let consensus_params = arrr_protocol_info().consensus_params;
        let sent = v6_protocol_info(
            address_format.clone(),
            &keys,
            configured_or_builtin_ironwood_time(&consensus_params, "ARRR"),
            consensus_params.effective_ironwood_activation_height(),
            true,
        );
        assert_eq!(
            sent,
            append_capability_word(address_format, &[CAPABILITY_SIGHASH_SUFFIX, CAPABILITY_TX_V6])
        );
        let declared = declared_capabilities(Some(&sent));
        assert!(declared.declares(CAPABILITY_SIGHASH_SUFFIX) && declared.declares(CAPABILITY_TX_V6));

        // With `overwintered: 1` the same suffix is refused by the configuration check.
        let overwintered = json!({
            "coin": "ARRR", "overwintered": 1, "txversion": 4, "txfee": 10000, "sighash_suffix": "0x01324342"
        });
        let builder = builder_for(&ctx, &overwintered, &params, light());
        let err = block_on(builder.build_utxo_fields_with_iguana_priv_key(&[1; 32])).unwrap_err();
        assert!(err.to_string().contains("'sighash_suffix'"), "{err}");
    }
}

impl AsRef<UtxoCoinFields> for ZCoin {
    fn as_ref(&self) -> &UtxoCoinFields { &self.utxo_arc }
}

pub async fn z_coin_from_conf_and_params(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    params: &UtxoActivationParams,
    secp_priv_key: &[u8],
    account: u32,
    priv_key_policy: PrivKeyActivationPolicy,
    #[cfg(not(target_arch = "wasm32"))] zcash_params_path: Option<PathBuf>,
    protocol_info: ZcoinProtocolInfo,
    backend: ZcoinBackend,
) -> Result<ZCoin, MmError<ZCoinBuildError>> {
    let z_key = shielded_spending_key_for_policy(ctx, secp_priv_key, account, priv_key_policy, &protocol_info)?;
    let transparent_secret = transparent_secret_for_policy(ctx, conf, secp_priv_key, priv_key_policy)?;
    let is_default_key = is_default_shielded_key(ctx, account, priv_key_policy)?;
    // Before any wallet file is opened: a refusal leaves every file as it was (R39.8.0bd items 5 and 6).
    #[cfg(not(target_arch = "wasm32"))]
    check_activation_against_unfinished_swaps(ctx, ticker, &transparent_secret, &ctx.dbdir()).await?;
    z_coin_from_conf_and_params_with_z_key(
        ctx,
        ticker,
        conf,
        params,
        &transparent_secret,
        #[cfg(not(target_arch = "wasm32"))]
        ctx.dbdir(),
        #[cfg(not(target_arch = "wasm32"))]
        zcash_params_path,
        z_key,
        is_default_key,
        protocol_info,
        backend,
    )
    .await
}

/// Whether the shielded key an activation selects is the login's default key (CRD ch.39 R39.8.0bd): the
/// iguana key under a single-key login, and under a global-HD login the HD derivation of account 0.
/// `IguanaPrivKey` under a global-HD login and any other HD account are not the default key. The default
/// key's wallet database keeps the name it has always had; any other key's wallet database is named by
/// the fingerprint of its viewing key.
///
/// # Errors
/// Returns [`ZCoinBuildError::HdDerivationError`] when the crypto context is unavailable, or for a
/// hardware wallet policy, which a shielded coin does not support.
pub(crate) fn is_default_shielded_key(
    ctx: &MmArc,
    account: u32,
    priv_key_policy: PrivKeyActivationPolicy,
) -> Result<bool, MmError<ZCoinBuildError>> {
    if matches!(priv_key_policy, PrivKeyActivationPolicy::Trezor) {
        return MmError::err(hardware_policy_error());
    }
    let crypto_ctx = CryptoCtx::from_ctx(ctx).mm_err(|e| ZCoinBuildError::HdDerivationError(e.to_string()))?;
    Ok(match crypto_ctx.key_pair_policy() {
        KeyPairPolicy::Iguana => true,
        KeyPairPolicy::GlobalHDAccount(_) => {
            matches!(priv_key_policy, PrivKeyActivationPolicy::ContextPrivKey) && account == 0
        },
    })
}

fn hardware_policy_error() -> ZCoinBuildError {
    ZCoinBuildError::HdDerivationError("a shielded coin cannot be activated with a hardware wallet".to_owned())
}

/// Selects the coin's transparent secp256k1 secret according to the active key policy
/// (R39.6.4, "Transparent key under HD"; CRD ch.39 D39.5.a):
///
/// - **Iguana / legacy passphrase:** the coin's iguana secret, as before.
/// - **HD (BIP39) wallet:** the key the UTXO builder activates for a UTXO coin's default
///   address, `m/<derivation_path>/0'/0/0` of the coins-file `derivation_path`; the
///   activation request's `account` selects only the Sapling account.
/// - **HD wallet with `priv_key_policy` `IguanaPrivKey`:** the node's internal key
///   (`mm2_internal_privkey_secret`), as under a single-key login (R39.6.4, status note of 2026-11-17).
///
/// This secret is the coin's transparent key for every transparent use, and so the base key of
/// the per-swap HTLC key (R39.5.9).
///
/// # Errors
/// Returns [`ZCoinBuildError::HdDerivationError`] when the crypto context is unavailable, when the
/// policy is a hardware wallet, or when the HD derivation is selected and the coin entry has no usable
/// `derivation_path`.
pub(crate) fn transparent_secret_for_policy(
    ctx: &MmArc,
    conf: &Json,
    secp_priv_key: &[u8],
    priv_key_policy: PrivKeyActivationPolicy,
) -> Result<Vec<u8>, MmError<ZCoinBuildError>> {
    if matches!(priv_key_policy, PrivKeyActivationPolicy::Trezor) {
        return MmError::err(hardware_policy_error());
    }
    let crypto_ctx = CryptoCtx::from_ctx(ctx).mm_err(|e| ZCoinBuildError::HdDerivationError(e.to_string()))?;
    match crypto_ctx.key_pair_policy() {
        KeyPairPolicy::Iguana => Ok(secp_priv_key.to_vec()),
        KeyPairPolicy::GlobalHDAccount(_) if matches!(priv_key_policy, PrivKeyActivationPolicy::IguanaPrivKey) => {
            Ok(crypto_ctx.mm2_internal_privkey_secret().as_slice().to_vec())
        },
        KeyPairPolicy::GlobalHDAccount(hd_ctx) => {
            if conf["derivation_path"].is_null() {
                return MmError::err(ZCoinBuildError::HdDerivationError(
                    "derivation_path is required for the HD-derived transparent key of a shielded coin".to_owned(),
                ));
            }
            let derivation_path: HDPathToCoin = serde_json::from_value(conf["derivation_path"].clone())
                .map_to_mm(|e| ZCoinBuildError::HdDerivationError(format!("invalid derivation_path: {e}")))?;
            let secret = derive_activated_hd_secret(hd_ctx, &derivation_path, &PathToAddress::default())
                .mm_err(|e| ZCoinBuildError::HdDerivationError(e.to_string()))?;
            Ok(secret.as_slice().to_vec())
        },
    }
}

/// Selects the shielded (Sapling ZIP32) spending key according to the active key
/// policy (R39.6.4 §2):
///
/// - **Iguana / legacy passphrase:** the spending key is the ZIP32 master derived
///   directly from the coin's iguana secret (the deployed behavior).
/// - **HD (BIP39) wallet:** the spending key is derived from the wallet's BIP39
///   seed along the coin's `z_derivation_path` with the activation `account`
///   appended as a hardened child (`m/<z_derivation_path>/account'`). In this
///   policy `z_derivation_path` is required; its absence is an error.
/// - **HD wallet with `priv_key_policy` `IguanaPrivKey`:** the ZIP32 master of the node's internal key
///   (`mm2_internal_privkey_secret`), as under a single-key login; `account` has no effect.
///
/// # Errors
/// Returns [`ZCoinBuildError::HdDerivationError`] when the crypto context is
/// unavailable, the policy is a hardware wallet, or the HD derivation is selected but
/// `z_derivation_path` is absent.
pub(crate) fn shielded_spending_key_for_policy(
    ctx: &MmArc,
    secp_priv_key: &[u8],
    account: u32,
    priv_key_policy: PrivKeyActivationPolicy,
    protocol_info: &ZcoinProtocolInfo,
) -> Result<ExtendedSpendingKey, MmError<ZCoinBuildError>> {
    if matches!(priv_key_policy, PrivKeyActivationPolicy::Trezor) {
        return MmError::err(hardware_policy_error());
    }
    let crypto_ctx = CryptoCtx::from_ctx(ctx).mm_err(|e| ZCoinBuildError::HdDerivationError(e.to_string()))?;
    match crypto_ctx.key_pair_policy() {
        KeyPairPolicy::Iguana => ExtendedSpendingKey::master(secp_priv_key).or_mm_err(|| {
            ZCoinBuildError::HdDerivationError("the shielded master spending key is not valid for this seed".to_owned())
        }),
        KeyPairPolicy::GlobalHDAccount(_) if matches!(priv_key_policy, PrivKeyActivationPolicy::IguanaPrivKey) => {
            ExtendedSpendingKey::master(crypto_ctx.mm2_internal_privkey_secret().as_slice()).or_mm_err(|| {
                ZCoinBuildError::HdDerivationError(
                    "the shielded master spending key is not valid for the node's internal key".to_owned(),
                )
            })
        },
        KeyPairPolicy::GlobalHDAccount(hd_ctx) => {
            let z_derivation_path = protocol_info.z_derivation_path.as_ref().or_mm_err(|| {
                ZCoinBuildError::HdDerivationError(
                    "z_derivation_path is required for HD-derived shielded key policy".to_owned(),
                )
            })?;
            derive_hd_shielded_spending_key(hd_ctx.root_seed_bytes(), z_derivation_path, account)
        },
    }
}

/// Derives the shielded (Sapling ZIP32) extended spending key for an HD wallet
/// along the coin's `z_derivation_path` with the activation `account` appended
/// as a hardened child: `m/<z_derivation_path>/account'` (R39.6.4 §2).
///
/// `z_derivation_path` is the coin-level path (purpose' / coin_type'); both of
/// its levels are hardened per ZIP32/BIP44, as is the appended account.
pub fn derive_hd_shielded_spending_key(
    root_seed: &[u8],
    z_derivation_path: &HDPathToCoin,
    account: u32,
) -> Result<ExtendedSpendingKey, MmError<ZCoinBuildError>> {
    let invalid =
        || ZCoinBuildError::HdDerivationError("the shielded spending key is not valid for this seed".to_owned());
    let master = ExtendedSpendingKey::master(root_seed).or_mm_err(invalid)?;
    ExtendedSpendingKey::from_path(&master, &[
        ChildIndex::hardened(z_derivation_path.purpose() as u32),
        ChildIndex::hardened(z_derivation_path.coin_type()),
        ChildIndex::hardened(account),
    ])
    .or_mm_err(invalid)
}

#[cfg(test)]
mod hd_shielded_key_tests {
    use super::*;
    use std::str::FromStr;
    use zcash_client_backend::encoding::encode_extended_spending_key;

    #[test]
    fn hd_shielded_spending_key_uses_zip32_path_with_hardened_account() {
        let seed = [7u8; 64];
        let path = HDPathToCoin::from_str("m/32'/133'").unwrap();
        let hrp = "secret-extended-key-main";

        // The account is appended to `z_derivation_path` as a hardened child, i.e.
        // `m/32'/133'/account'` (R39.6.4 §2).
        let derived0 = encode_extended_spending_key(
            hrp,
            &derive_hd_shielded_spending_key(&seed, &path, 0).expect("a valid spending key"),
        );
        let expected0 = encode_extended_spending_key(
            hrp,
            &ExtendedSpendingKey::from_path(&ExtendedSpendingKey::master(&seed).expect("a valid master key"), &[
                ChildIndex::hardened(32),
                ChildIndex::hardened(133),
                ChildIndex::hardened(0),
            ])
            .expect("a valid spending key"),
        );
        assert!(derived0 == expected0, "the derived spending key is the ZIP32 path key");

        // Distinct accounts derive distinct spending keys.
        let derived1 = encode_extended_spending_key(
            hrp,
            &derive_hd_shielded_spending_key(&seed, &path, 1).expect("a valid spending key"),
        );
        assert!(derived0 != derived1, "distinct accounts derive distinct spending keys");
    }
}

/// Marks the commitment-tree sync loop as ended when dropped (normal return, early exit or panic).
struct SaplingLoopStoppedGuard(Arc<AtomicBool>);

impl Drop for SaplingLoopStoppedGuard {
    fn drop(&mut self) { self.0.store(true, AtomicOrdering::SeqCst); }
}

async fn sapling_state_cache_loop(coin: ZCoin) {
    // A Light coin has no commitment-tree cache to maintain: its tree comes from lightwalletd and
    // its notes from the shielded wallet database. Decided by the coin's explicit mode, not by the
    // identity of its RPC client (R39.11.4g).
    if coin.is_light() {
        log::debug!(
            "Light-mode ZCoin legacy commitment-tree cache loop skipped for {}; \
             wallet-history scanning is handled by the modern lightwalletd wallet scanner",
            coin.ticker()
        );
        coin.z_fields.sapling_state_synced.store(true, AtomicOrdering::Relaxed);
        return;
    }
    // Determine the starting height and tree state from the cache (R39.6.1).
    let query = coin.z_fields.sapling_cache.query_latest_block().await;
    let (mut processed_height, mut current_tree) = match query {
        Ok(Some(state)) => {
            let mut tree = state.prev_tree_state;
            for cmu in state.cmus {
                let node = match Option::from(Node::from_bytes(cmu.take())) {
                    Some(node) => node,
                    None => {
                        log::error!("Invalid Sapling note commitment in the local state cache");
                        return;
                    },
                };
                if tree.append(node).is_err() {
                    log::error!("Sapling commitment tree is full while restoring the local state cache");
                    return;
                }
            }
            (state.height, tree)
        },
        // Cache is empty (Ok(None)) or an error occurred: anchor from checkpoint or genesis.
        //
        // When a `check_point_block` is declared, seed the commitment tree from
        // its `sapling_tree` and resume at the block after the checkpoint;
        // otherwise start at the Sapling activation height (the floor below
        // which no shielded outputs exist) with an empty tree.
        //
        // Light mode seeds the modern shielded wallet scanner directly from
        // `check_point_block`; this legacy commitment-tree cache loop exits for
        // Light-mode activations and is not the lightwalletd scan path.
        Ok(None) | Err(_) => match coin.z_fields.check_point_block.as_ref() {
            Some(check_point) => match read_commitment_tree(check_point.sapling_tree.0.as_slice()) {
                Ok(tree) => (check_point.height + 1, tree),
                Err(e) => {
                    log::error!(
                        "Failed to seed commitment tree from check_point_block.sapling_tree: {}; \
                         falling back to sapling_activation_height",
                        e
                    );
                    (
                        coin.z_fields.consensus_params.sapling_activation_height,
                        CommitmentTree::empty(),
                    )
                },
            },
            None => (
                coin.z_fields.consensus_params.sapling_activation_height,
                CommitmentTree::empty(),
            ),
        },
    };

    let (utxo_weak, z_fields_weak) = coin.into_weak_parts();

    let zero_root = Some(H256Json::default());
    while let Some(coin) = ZCoin::from_weak_parts(&utxo_weak, &z_fields_weak) {
        coin.z_fields.sapling_state_synced.store(false, AtomicOrdering::Relaxed);
        let current_block = match coin.rpc_client().get_block_count().compat().await {
            Ok(b) => b,
            Err(e) => {
                log::error!("Error {} on getting block count", e);
                coin.set_sapling_loop_error(format!("could not get the block count: {e}"));
                Timer::sleep(10.).await;
                continue;
            },
        };
        coin.clear_sapling_loop_error();

        let native_client = match coin.rpc_client() {
            UtxoRpcClientEnum::Native(n) => n,
            other => {
                log::error!(
                    "ZCoin {} is in Native mode but holds a {:?} RPC client; the commitment-tree loop cannot run",
                    coin.ticker(),
                    other
                );
                return;
            },
        };

        // Extract sync parameters for this iteration (R39.6.2)
        let blocks_per_iteration = coin.z_fields.blocks_per_iteration.max(1) as u64;
        let inter_iteration_interval_ms = coin.z_fields.inter_iteration_interval_ms;

        while processed_height as u64 <= current_block {
            // Process up to blocks_per_iteration blocks in this iteration (R39.6.2)
            let batch_end = std::cmp::min(current_block, processed_height as u64 + blocks_per_iteration - 1);

            while processed_height as u64 <= batch_end {
                let block = match native_client.get_block_by_height(processed_height as u64).await {
                    Ok(b) => b,
                    Err(e) => {
                        log::error!("Error {} on getting block", e);
                        coin.set_sapling_loop_error(format!("could not get block {processed_height}: {e}"));
                        Timer::sleep(1.).await;
                        continue;
                    },
                };
                coin.clear_sapling_loop_error();
                let root_bytes = current_tree.root().to_bytes();

                let current_sapling_root = Some(H256::from(root_bytes).reversed().into());
                if current_sapling_root != block.final_sapling_root && block.final_sapling_root != zero_root {
                    let prev_tree_state = current_tree.clone();
                    let mut cmus = Vec::new();
                    for hash in block.tx {
                        let tx = native_client
                            .get_transaction_bytes(&hash)
                            .compat()
                            .await
                            .expect("Panic here to avoid storing invalid tree state to the DB");
                        // The Zcash reader, not the shared UTXO parser: the latter misreads version 5 and 6,
                        // and a misread here would corrupt the commitment tree (R39.11.16a).
                        let tx = ZTransaction::read(tx.as_slice(), BranchId::Sapling)
                            .expect("Panic here to avoid invalid tree state");
                        let cmus_of_tx = tx
                            .sapling_bundle()
                            .map(|bundle| {
                                bundle
                                    .shielded_outputs()
                                    .iter()
                                    .map(|output| output.cmu().to_bytes())
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        for cmu in cmus_of_tx {
                            let node = match Option::from(Node::from_bytes(cmu)) {
                                Some(node) => node,
                                None => {
                                    log::error!(
                                        "Invalid Sapling note commitment in transaction {:?} at height {}",
                                        hash,
                                        processed_height
                                    );
                                    return;
                                },
                            };
                            if current_tree.append(node).is_err() {
                                log::error!(
                                    "Sapling commitment tree is full while processing transaction {:?} at height {}",
                                    hash,
                                    processed_height
                                );
                                return;
                            }
                            cmus.push(H256::from(cmu));
                        }
                    }

                    let state_to_insert = SaplingBlockState {
                        height: processed_height + 1,
                        prev_tree_state,
                        cmus,
                    };
                    coin.z_fields
                        .sapling_cache
                        .insert_block_state(state_to_insert)
                        .await
                        .expect("Insertion should not fail");
                }
                processed_height += 1;
            }

            // Apply inter-iteration sleep for pacing control (R39.6.2)
            if inter_iteration_interval_ms > 0 {
                Timer::sleep((inter_iteration_interval_ms as f64) / 1000.0).await;
            }
        }
        coin.z_fields.sapling_state_synced.store(true, AtomicOrdering::Relaxed);
        drop(coin);
        Timer::sleep(10.).await;
    }
}

/// Poll period for [`post_activation_shielded_sync`].
///
/// R39.8.0ab fixes no particular number; it requires a named constant that is
/// strictly positive, finite, and no larger than the coin's nominal block
/// interval, giving a latency budget of one block plus one period. Pirate's
/// nominal interval is 60 s, so half of that keeps a pass per block without
/// polling the backend harder than the chain produces work.
#[cfg(not(target_arch = "wasm32"))]
const SHIELDED_SYNC_POLL_PERIOD_SECS: f64 = 30.;

/// Keeps a Light-mode shielded wallet database current after activation
/// (CRD ch.39 §39.8.0.5).
///
/// Activation scans the wallet database once, up to whatever the chain tip was
/// at that moment. Nothing else advances it in Light mode, so without this task
/// the database stays anchored at that height for the rest of the session and
/// incoming shielded transactions stay invisible until the coin is activated
/// again. Native mode is served by its own commitment-tree task, which returns
/// early for Light-mode activations.
///
/// Each pass resumes from the wallet's own local sync state
/// (`requested_start_height: None` plus `skip_sync_params: true`), so it tops up
/// from the last scanned height and never re-anchors the wallet — anchor changes
/// remain activation-only per R39.8.0g/h.
#[cfg(not(target_arch = "wasm32"))]
async fn post_activation_shielded_sync(coin: ZCoin) {
    let ticker = coin.ticker().to_owned();
    let (utxo_weak, z_fields_weak) = coin.into_weak_parts();

    // Terminates by itself once the coin is disabled and the last strong
    // reference is dropped.
    loop {
        Timer::sleep(SHIELDED_SYNC_POLL_PERIOD_SECS).await;
        let coin = match ZCoin::from_weak_parts(&utxo_weak, &z_fields_weak) {
            Some(coin) => coin,
            None => return,
        };

        run_shielded_sync_pass(&ZCoinShieldedSyncSteps(&coin), &ticker).await;
    }
}

/// The steps of one pass of [`post_activation_shielded_sync`], behind a trait so that the order of
/// the steps can be tested without a network (T39.8.0g1).
#[cfg(not(target_arch = "wasm32"))]
#[async_trait]
trait ShieldedSyncPassSteps: Send + Sync {
    /// The chain tip, or why it could not be read.
    async fn chain_tip(&self) -> Result<u64, String>;

    /// The height the wallet database has been scanned through.
    fn scanned_through(&self) -> u64;

    /// Downloads the compact blocks up to `tip` into the wallet database's block cache.
    async fn download_blocks(&self, tip: u64) -> Result<(), String>;

    /// Scans the downloaded blocks up to `tip`; returns the height scanned through.
    fn scan(&self, tip: u64) -> Result<u64, String>;

    /// Rebuilds the pending-receipt view, reading the mempool at `height`.
    async fn refresh_pending(&self, height: u64);

    /// Records why the pass failed, for the reported history-sync state.
    fn record_error(&self, message: &str);
}

/// One pass of the background sync. Every pass ends with a refresh of the pending view, whatever
/// the pass found (R39.8.0aj1): no new block, a failed download, a failed scan, a scan that
/// succeeded, or a tip that could not be read.
#[cfg(not(target_arch = "wasm32"))]
async fn run_shielded_sync_pass<S: ShieldedSyncPassSteps>(steps: &S, ticker: &str) {
    let refresh_height = match steps.chain_tip().await {
        Ok(tip) => {
            if tip > steps.scanned_through() {
                sync_wallet_db_to_tip(steps, ticker, tip).await;
            }
            tip
        },
        Err(e) => {
            log::warn!("ZCoin periodic sync for {ticker}: could not get block count: {e}");
            steps.record_error(&format!("could not reach the chain tip: {e}"));
            // Without a tip, the wallet's last scanned height stands in for it.
            steps.scanned_through()
        },
    };

    // Deliberately last, and so after the scan on a pass that scanned: a transaction mined between
    // the two reads is then already excluded by the scanned-state check of the refresh, so its
    // value can never be counted from both the wallet database and the pending set (R39.8.0ah).
    steps.refresh_pending(refresh_height).await;
}

/// The download and scan part of a pass that found a new block at `tip`.
#[cfg(not(target_arch = "wasm32"))]
async fn sync_wallet_db_to_tip<S: ShieldedSyncPassSteps>(steps: &S, ticker: &str, tip: u64) {
    if let Err(e) = steps.download_blocks(tip).await {
        log::warn!("ZCoin periodic sync for {ticker}: compact block fetch to height {tip} failed: {e}");
        steps.record_error(&format!("compact block fetch to height {tip} failed: {e}"));
        return;
    }

    match steps.scan(tip) {
        Ok(scanned_height) => {
            log::debug!("ZCoin periodic sync for {ticker}: wallet DB scanned through {scanned_height}");
        },
        // `scan_shielded_wallet_db_to_height` clears the scan-complete flag on
        // failure, which blocks spending until a later pass succeeds. That is
        // the intended conservative behaviour: the wallet's view of its own
        // notes is incomplete, so it must not build transactions from it.
        Err(e) => log::warn!("ZCoin periodic sync for {ticker}: wallet DB scan to height {tip} failed: {e}"),
    }
}

/// The real steps of a pass: the coin's own chain reads, wallet database and pending view.
#[cfg(not(target_arch = "wasm32"))]
struct ZCoinShieldedSyncSteps<'a>(&'a ZCoin);

#[cfg(not(target_arch = "wasm32"))]
#[async_trait]
impl ShieldedSyncPassSteps for ZCoinShieldedSyncSteps<'_> {
    async fn chain_tip(&self) -> Result<u64, String> {
        self.0
            .rpc_client()
            .get_block_count()
            .compat()
            .await
            .map_err(|e| e.to_string())
    }

    fn scanned_through(&self) -> u64 { self.0.z_fields.wallet_db_scanned_through.load(AtomicOrdering::Relaxed) }

    async fn download_blocks(&self, tip: u64) -> Result<(), String> {
        let no_progress = |_: u64, _: u64| {};
        self.0
            .fetch_lightwalletd_compact_blocks_to_height(tip, None, true, 0, &no_progress)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn scan(&self, tip: u64) -> Result<u64, String> {
        self.0.scan_shielded_wallet_db_to_height(tip, |_: u64, _: u64| {})
    }

    async fn refresh_pending(&self, height: u64) { self.0.refresh_pending_receipts(height).await }

    fn record_error(&self, message: &str) { self.0.set_shielded_sync_error(message) }
}

/// How many blocks the highest block a Light-mode wallet has scanned may lie below the chain tip its scan last
/// committed while the coin still starts swaps and announces its orders (maintainer decision of 2026-12-17 under
/// CRD ch.51 R100). The wallet is behind its tip at every new block until the scan pass has committed the block, so
/// without a margin the orders would pause at every block. A constant of the coin family, not a setting.
pub const WALLET_SCAN_READY_MARGIN: u64 = 3;

/// The kind of a Light-mode coin whose last wallet sync failed, as [`wallet_scan_readiness`] names it.
pub const WALLET_SYNC_FAILED_KIND: &str = "the last wallet sync failed";

/// The kind of a Light-mode coin whose first scan pass has not finished, as [`wallet_scan_readiness`] names it.
pub const WALLET_FIRST_PASS_KIND: &str = "the wallet scan has not finished its first pass";

/// The fixed part before the number of blocks in the kind of a wallet scan behind its chain tip:
/// `"{WALLET_SCAN_BEHIND_KIND_START}{blocks}{WALLET_SCAN_BEHIND_KIND_END}"`.
pub const WALLET_SCAN_BEHIND_KIND_START: &str = "the wallet scan is ";

/// The fixed part after the number of blocks in the kind of a wallet scan behind its chain tip.
pub const WALLET_SCAN_BEHIND_KIND_END: &str = " blocks behind the chain tip";

/// What the readiness check knows of a Light-mode wallet's scan, all of it read from memory.
#[derive(Clone, Copy, Debug)]
pub struct WalletScanState {
    /// A sync error is recorded; the next pass that succeeds clears it.
    pub sync_failed: bool,
    /// The first scan pass of the activation has finished and no later pass has failed since.
    pub first_pass_done: bool,
    /// The chain tip the last scan committed to the wallet database.
    pub known_tip: u64,
    /// The highest block the wallet has scanned.
    pub scanned_through: u64,
}

/// The wallet-scan part of the readiness check of a Light-mode shielded coin: not ready while a sync error is
/// recorded, while the first scan pass has not finished, or while the scanned height is more than
/// [`WALLET_SCAN_READY_MARGIN`] blocks below the known tip.
///
/// # Errors
///
/// The text of a coin that is not ready, `"{ticker}: swap evidence not available ({kind})"`, whose kind names the
/// recorded sync error, the unfinished first pass, or the number of blocks the scan is behind.
pub fn wallet_scan_readiness(ticker: &str, scan: WalletScanState) -> Result<(), String> {
    let behind = scan.known_tip.saturating_sub(scan.scanned_through);
    let kind = if scan.sync_failed {
        WALLET_SYNC_FAILED_KIND.to_owned()
    } else if !scan.first_pass_done {
        WALLET_FIRST_PASS_KIND.to_owned()
    } else if behind > WALLET_SCAN_READY_MARGIN {
        format!("{WALLET_SCAN_BEHIND_KIND_START}{behind}{WALLET_SCAN_BEHIND_KIND_END}")
    } else {
        return Ok(());
    };
    Err(format!("{ticker}: {} ({kind})", crate::swap_evidence::NOT_READY_MARKER))
}

/// The one log line of a change of the wallet-scan readiness of `ticker`, from not ready (`was_not_ready`) to
/// `readiness` or the other way; `None` when nothing changed.
#[cfg(not(target_arch = "wasm32"))]
fn wallet_scan_change_line(ticker: &str, was_not_ready: bool, readiness: &Result<(), String>) -> Option<String> {
    match (was_not_ready, readiness) {
        (false, Err(text)) => Some(format!(
            "{text}; no new swap of the coin starts until the wallet scan is ready"
        )),
        (true, Ok(())) => Some(format!(
            "{ticker}: the wallet scan is ready again; new swaps of the coin can start"
        )),
        _ => None,
    }
}

impl ZCoin {
    /// The readiness check of [`MmCoin::swap_evidence_ready`] for `mode`: Light mode judges the lightwalletd
    /// endpoints, native mode the operator's own daemon (maintainer decision of 2026-11-25/26 under CRD ch.51 R100).
    /// Light mode then also judges the wallet's scan ([`Self::wallet_scan_ready`], maintainer decision of
    /// 2026-12-17); native mode builds from the full node's notes and has no such condition.
    async fn swap_evidence_ready_in(&self, mode: crate::swap_evidence::ReadyMode) -> Result<(), String> {
        let policy = self.swap_evidence_policy();
        if policy == crate::SwapEvidencePolicy::NotAdopted {
            return Ok(());
        }
        match &self.utxo_arc.rpc_client {
            #[cfg(not(target_arch = "wasm32"))]
            UtxoRpcClientEnum::LightWalletD(client) => {
                client.0.swap_evidence_ready(self.ticker(), &policy, mode).await?;
                self.wallet_scan_ready()
            },
            _ => crate::utxo::utxo_common::swap_evidence_ready(&self.utxo_arc, &policy, mode).await,
        }
    }

    /// The wallet-scan part of the readiness check of a Light-mode coin (maintainer decision of 2026-12-17 under
    /// CRD ch.51 R100), judged by [`wallet_scan_readiness`] from memory alone: the scan state is kept in atomics
    /// and the sync error in its slot, so the check never waits for the wallet database. Logs one line when the
    /// judgement changes between ready and not ready.
    #[cfg(not(target_arch = "wasm32"))]
    fn wallet_scan_ready(&self) -> Result<(), String> {
        let readiness = wallet_scan_readiness(self.ticker(), WalletScanState {
            sync_failed: self.shielded_sync_error().is_some(),
            first_pass_done: self.shielded_wallet_db_scan_complete(),
            known_tip: self.z_fields.shielded_history.committed_chain_tip(),
            scanned_through: self.z_fields.wallet_db_scanned_through.load(AtomicOrdering::Relaxed),
        });
        let was_not_ready = self
            .z_fields
            .wallet_scan_not_ready
            .swap(readiness.is_err(), AtomicOrdering::Relaxed);
        if let Some(line) = wallet_scan_change_line(self.ticker(), was_not_ready, &readiness) {
            log::info!("{line}");
        }
        readiness
    }

    /// Whether this coin must refuse to enter new swaps right now, because its
    /// Ironwood activation is near enough that a payment made today could still be
    /// awaiting a spend or refund when the upgrade lands.
    ///
    /// Not wasm-gated: the two trait methods that consult it are compiled on every
    /// target.
    /// Whether this coin must refuse to build a transaction right now, because its
    /// Ironwood upgrade has activated and this build cannot produce the format the
    /// network now requires.
    pub(crate) fn ironwood_build_refused(&self) -> bool {
        ironwood_build_refused_at(
            self.effective_ironwood_activation_time(),
            IRONWOOD_V6_SUPPORTED,
            now_ms() / 1000,
        )
    }

    fn ironwood_swap_freeze_active(&self) -> bool {
        ironwood_swap_freeze_active_at(
            self.effective_ironwood_activation_time(),
            IRONWOOD_V6_SUPPORTED,
            IRONWOOD_SWAP_FREEZE_MARGIN_SECS,
            now_ms() / 1000,
        )
    }

    /// The Ironwood activation time and height known for this coin, as R39.6.4f reads them: the time
    /// configured or built-in, whether or not `ironwood_gate_disabled` is set, and the height
    /// configured or discovered.
    fn v6_capability_inputs(&self) -> (Option<u32>, Option<u32>) {
        let params = &self.z_fields.consensus_params;
        (
            configured_or_builtin_ironwood_time(params, &self.utxo_arc.conf.ticker),
            params.effective_ironwood_activation_height(),
        )
    }

    /// The capability keys R39.6.4f(b) requires of a counterparty as of `now_sec` (CRD ch.59 R59.4C.1).
    /// No side effect and no log line.
    fn v6_required_capabilities_at(&self, now_sec: u64) -> Vec<&'static str> {
        v6_required_capabilities_from_params(&self.z_fields.consensus_params, &self.utxo_arc.conf.ticker, now_sec)
    }

    /// R39.6.4f(b): whether `info` is declined for lacking `tx_v6`, as of `now_sec`. Logs a decline
    /// (R39.6.4f(d)).
    fn v6_counterparty_declined_at(&self, info: &Option<Vec<u8>>, now_sec: u64) -> bool {
        // CRD ch.59 R59.4C.1: the decision is the one the order book's presentation reads.
        let required = self.v6_required_capabilities_at(now_sec);
        if missing_capabilities(&required, info.as_deref()).is_empty() {
            return false;
        }
        // The cause only distinguishes the log line.
        let Some(cause) = v6_decline_cause(info) else {
            return false;
        };
        let lines = self
            .z_fields
            .v6_decline_log
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record(&self.utxo_arc.conf.ticker, cause, now_sec);
        log::debug!("{}", lines.debug);
        if let Some(warning) = lines.warning {
            log::warn!("{warning}");
        }
        true
    }

    /// The Ironwood activation time in force for this coin — configured value,
    /// else the built-in one for its ticker, unless gating is switched off.
    pub(crate) fn effective_ironwood_activation_time(&self) -> Option<u32> {
        effective_ironwood_activation_time(&self.z_fields.consensus_params, &self.utxo_arc.conf.ticker)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl ZCoin {
    /// Starts the periodic light-mode shielded wallet sync described on
    /// [`post_activation_shielded_sync`]. Call once, after the activation scan has
    /// completed, for Light-mode activations only.
    pub fn spawn_post_activation_shielded_sync(&self) { spawn(post_activation_shielded_sync(self.clone())); }

    /// Re-derive the pending-receipt set from the backend's current mempool.
    ///
    /// The set is rebuilt from scratch on every poll rather than mutated, which
    /// is what makes invalidation free: a transaction that was mined, dropped,
    /// or expired simply does not reappear (R39.8.0ah). Receipts whose
    /// transaction the wallet database has already scanned are excluded here so
    /// their value is never counted from both sources.
    async fn refresh_pending_receipts(&self, tip: u64) {
        // The pending view is advisory and degrades to zero (R39.8.0ai): with no admitted endpoint
        // there is nothing to poll.
        let servers = match self.admitted_lightwalletd_servers().await {
            Ok(servers) => servers,
            Err(e) => {
                log::debug!("ZCoin pending receipts for {}: {e}", self.ticker());
                Vec::new()
            },
        };
        let observed = match self.lightwalletd() {
            Some(client) => {
                self.z_fields
                    .shielded_history
                    .fetch_pending_receipts(&servers, client.backend().as_ref(), tip)
                    .await
            },
            None => Vec::new(),
        };

        let mut rebuilt = HashMap::with_capacity(observed.len());
        // The scanned-state reads wait for a held wallet database, so they run where a thread may sleep
        // (R39.8.0ay item 2).
        tokio::task::block_in_place(|| {
            for receipt in observed {
                match self.z_fields.shielded_history.transaction_is_scanned(&receipt.txid) {
                    Ok(true) => continue,
                    Ok(false) => {},
                    // If we cannot tell whether it is already scanned, leave it out:
                    // under-reporting a pending amount is a display gap, whereas
                    // over-reporting risks showing the same value twice.
                    Err(e) => {
                        log::debug!(
                            "ZCoin pending receipts for {}: scan-state check failed: {e}",
                            self.ticker()
                        );
                        continue;
                    },
                }
                rebuilt.insert((receipt.txid, receipt.output_index), receipt.value);
            }
        });

        // One assignment under the lock, so a concurrent balance query sees
        // either the whole previous set or the whole new one.
        *self.z_fields.pending_receipts.lock().unwrap() = rebuilt;
    }

    /// The spendable value and the value of the node's own unconfirmed change, in zatoshi. Light mode reads the wallet
    /// database (the wallet's own unmined notes, not the pending receipts); native mode reads the daemon's listing.
    #[cfg(not(target_arch = "wasm32"))]
    async fn spendable_and_own_change(&self) -> Result<(u64, u64), String> {
        if self.is_light() {
            let scanned = self
                .shielded_history()
                .scanned_balance(self.z_fields.consensus_params.clone())?;
            return Ok((scanned.spendable, unmined_value(&scanned.unmined_notes)?));
        }
        let unspents = self.my_z_unspents_ordered().await.map_err(|e| e.to_string())?;
        native_spendable_and_own_change(&unspents, self.decimals())
    }

    /// What the judgement of the room needs: the figures of [`Self::spendable_and_own_change`] and the coin's fee.
    async fn change_room_inputs(&self) -> Result<((u64, u64), BigDecimal), String> {
        let figures = self.spendable_and_own_change().await?;
        let fee = self.get_one_kbyte_tx_fee().await.map_err(|e| e.to_string())?;
        Ok((figures, fee))
    }

    /// The non-spendable balance, in zatoshi: the pending wallet-owned mempool outputs
    /// (R39.8.0ag) plus the value of `unmined_notes`, the wallet's own unmined outputs the wallet
    /// database holds (R39.8.0ag1). A pending receipt for an output that is also one of
    /// `unmined_notes` is not added again, so one output is counted once.
    ///
    /// The pending view is advisory and degrades to zero rather than failing the balance
    /// (R39.8.0ai): if its lock is poisoned the pending part is 0, while the unmined notes, which
    /// come from the wallet database, are still counted. An arithmetic overflow is an error.
    pub(crate) fn unspendable_total(&self, unmined_notes: &[UnminedNote]) -> Result<u64, String> {
        let pending_only = match self.z_fields.pending_receipts.lock() {
            Ok(pending) => pending
                .iter()
                .filter(|((txid, output_index), _)| {
                    !unmined_notes
                        .iter()
                        .any(|note| note.txid == *txid && note.output_index == *output_index)
                })
                .try_fold(0u64, |total, (_, value)| total.checked_add(*value))
                .ok_or_else(|| "Pending shielded receipts overflow".to_owned())?,
            Err(e) => {
                log::warn!(
                    "ZCoin pending receipts for {}: lock poisoned ({e}), reporting the pending amount as zero",
                    self.ticker()
                );
                0
            },
        };
        unmined_value(unmined_notes)?
            .checked_add(pending_only)
            .ok_or_else(|| "Shielded non-spendable balance overflow".to_owned())
    }
}

/// The browser build keeps no shielded balance (0.6.1 reports zero there), so there are no figures: the own change is
/// 0 and the room judgement answers room, quietly.
#[cfg(target_arch = "wasm32")]
impl ZCoin {
    async fn change_room_inputs(&self) -> Result<((u64, u64), BigDecimal), String> { Ok(((0, 0), BigDecimal::from(0))) }

    async fn spendable_and_own_change(&self) -> Result<(u64, u64), String> { Ok((0, 0)) }
}

/// The spendable value and the value of the node's own unconfirmed change, in zatoshi, from the unspent notes a
/// native daemon lists with zero confirmations. A note with confirmations is spendable; one without is own change
/// only when the daemon marks it as change of a transaction of this wallet, so pending receipts from other senders
/// are not counted.
///
/// Limit: whether a zero-confirmation note is change rests on the meaning of the daemon's `change` field of
/// `z_listunspent` (the note went back to an address of this wallet that sent the transaction); nothing else tells it
/// apart. A native daemon reports no new block by itself, so the judgement of the pause is made again only when the
/// block height moves (see `unconfirmed_chain_changed`), not at an own send between two blocks.
#[cfg(not(target_arch = "wasm32"))]
fn native_spendable_and_own_change(unspents: &[ZUnspent], decimals: u8) -> Result<(u64, u64), String> {
    let mut spendable = 0u64;
    let mut change = 0u64;
    for unspent in unspents {
        let sat = sat_from_big_decimal(&unspent.amount.to_decimal(), decimals).map_err(|e| e.to_string())?;
        let total = if unspent.confirmations > 0 {
            &mut spendable
        } else if unspent.change {
            &mut change
        } else {
            continue;
        };
        *total = total
            .checked_add(sat)
            .ok_or_else(|| "Shielded note value overflow".to_owned())?;
    }
    Ok((spendable, change))
}

/// Whether a send of `amount` plus `fee` has to wait for the node's own change (`change_sat`) to be confirmed
/// (maintainer decision of 2026-12-30, Reloaded-original). It has to wait only when all three hold: there is such
/// change; the spendable notes, less what the running swaps still pay (`locked`), cannot fund the send; and the
/// spendable notes plus the change, less `locked`, can. In every other case the answer is room, and the send then
/// passes or fails on its own balance check, as before: with no change there is nothing to wait for, and when not even
/// the change would cover the send, waiting would not help. The same rule serves the check of a single request (swap
/// start, order placement, taker order) and the judgement of a maker's pause.
///
/// # Errors
///
/// The refusal naming the unconfirmed change.
pub(crate) fn change_room_verdict(
    ticker: &str,
    decimals: u8,
    figures: (u64, u64),
    locked: &BigDecimal,
    amount: &BigDecimal,
    fee: &BigDecimal,
) -> Result<(), crate::ChainRoomRefusal> {
    let (spendable_sat, change_sat) = figures;
    if change_sat == 0 {
        return Ok(());
    }
    let available = big_decimal_from_sat_unsigned(spendable_sat, decimals) - locked;
    let needed = amount + fee;
    if available >= needed || available + big_decimal_from_sat_unsigned(change_sat, decimals) < needed {
        Ok(())
    } else {
        Err(crate::ChainRoomRefusal::change_unconfirmed(ticker))
    }
}

pub struct ZCoinBuilder<'a> {
    ctx: &'a MmArc,
    ticker: &'a str,
    conf: &'a Json,
    params: &'a UtxoActivationParams,
    secp_priv_key: &'a [u8],
    #[cfg(not(target_arch = "wasm32"))]
    db_dir_path: PathBuf,
    /// Optional caller-supplied Sapling parameter directory (R39.6.2
    /// `zcash_params_path`). When `None` the fixed platform default is used.
    #[cfg(not(target_arch = "wasm32"))]
    zcash_params_path: Option<PathBuf>,
    z_spending_key: ExtendedSpendingKey,
    /// Whether `z_spending_key` is the login's default key (R39.8.0bd); decides which wallet database
    /// files the coin uses.
    is_default_key: bool,
    protocol_info: ZcoinProtocolInfo,
    backend: ZcoinBackend,
}

#[async_trait]
impl<'a> UtxoCoinBuilderCommonOps for ZCoinBuilder<'a> {
    fn ctx(&self) -> &MmArc { self.ctx }

    fn conf(&self) -> &Json { self.conf }

    fn activation_params(&self) -> &UtxoActivationParams { self.params }

    fn ticker(&self) -> &str { self.ticker }

    /// A ZCoin whose entry sets no `txfee` pays one fixed fee per transaction (CRD ch.39 R39.6.5f, ch.08).
    fn default_fixed_tx_fee_per_kb(&self) -> u64 { z_coin_ops::ZCOIN_DEFAULT_TX_FEE_SAT }

    /// A swap spend or refund must always be able to pay the one fixed fee (CRD ch.39 R39.6.5f).
    fn requires_fixed_tx_fee(&self) -> bool { true }

    /// The daemon of a shielded coin keeps a legacy wallet and the legacy form of every call.
    fn chooses_native_wallet(&self) -> bool { false }

    /// The policy is over the lightwalletd servers of a Light-mode coin; `swap_evidence_node` must be one of them.
    /// A Native-mode coin is served by its own daemon (CRD ch.51 R100).
    fn swap_evidence_policy(&self) -> UtxoCoinBuildResult<crate::SwapEvidencePolicy> {
        let policy = zcoin_swap_evidence_policy(self.ticker, self.params.swap_evidence_node.as_deref(), &self.backend)
            .map_err(|e| MmError::new(UtxoCoinBuildError::SwapEvidenceNodeNotInList(e)))?;
        let configured: &[String] = match &self.backend {
            #[cfg(not(target_arch = "wasm32"))]
            ZcoinBackend::Native => &[],
            ZcoinBackend::Light {
                light_wallet_d_servers, ..
            } => light_wallet_d_servers,
        };
        Ok(crate::swap_evidence::apply_single_host(
            self.ctx,
            self.ticker,
            policy,
            self.params.swap_evidence_node.as_deref(),
            configured,
        ))
    }

    /// The RPC client is selected by the requested backend, never by `activation_params().mode`: a
    /// Light-mode coin is served by lightwalletd alone and no Electrum connection is built for it
    /// (R39.11.1, R39.11.5).
    async fn rpc_client(&self) -> UtxoCoinBuildResult<UtxoRpcClientEnum> {
        match &self.backend {
            #[cfg(not(target_arch = "wasm32"))]
            ZcoinBackend::Native => Ok(UtxoRpcClientEnum::Native(self.native_client()?)),
            ZcoinBackend::Light {
                light_wallet_d_servers, ..
            } => {
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = light_wallet_d_servers;
                    MmError::err(UtxoCoinBuildError::NativeRpcNotSupportedInWasm)
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    if light_wallet_d_servers.is_empty() {
                        return MmError::err(UtxoCoinBuildError::NoLightwalletdServers {
                            ticker: self.ticker.to_owned(),
                        });
                    }
                    Ok(UtxoRpcClientEnum::LightWalletD(LightwalletdClient::connect(
                        light_wallet_d_servers.clone(),
                        &self.protocol_info.consensus_params,
                        configured_or_builtin_ironwood_time(&self.protocol_info.consensus_params, self.ticker),
                        z_lightwalletd::HtlcAddressing {
                            p2sh_prefix: self.p2sh_address_prefix(),
                            p2sh_t_prefix: self.conf()["taddr"].as_u64().unwrap_or(0) as u8,
                            pubkey_prefix: self.pub_addr_prefix(),
                            pubkey_t_prefix: self.conf()["taddr"].as_u64().unwrap_or(0) as u8,
                            // Every shielded-coin family is double-SHA256.
                            checksum_type: kdf_crypto::ChecksumType::DSHA256,
                        },
                        // The reads of a swap step judge their evidence by this policy once the family has
                        // adopted R100 (CRD ch.51 R100); until then they are today's reads.
                        crate::swap_evidence::effective_policy(
                            crate::swap_evidence::SwapFamily::Zcoin,
                            &self.swap_evidence_policy()?,
                        ),
                        self.ticker,
                        // Checked when the node was launched (CRD ch.64 R64.5), so it does not fail here.
                        crate::node_health::NodeHoldSettings::from_conf(&self.ctx.conf)
                            .map_to_mm(|e| UtxoCoinBuildError::Internal(e.to_string()))?,
                    )))
                }
            },
        }
    }
}

#[async_trait]
impl<'a> UtxoFieldsWithIguanaPrivKeyBuilder for ZCoinBuilder<'a> {}

#[async_trait]
impl<'a> UtxoCoinWithIguanaPrivKeyBuilder for ZCoinBuilder<'a> {
    type ResultCoin = ZCoin;
    type Error = ZCoinBuildError;

    fn priv_key(&self) -> &[u8] { self.secp_priv_key }

    async fn build(self) -> MmResult<Self::ResultCoin, Self::Error> {
        let utxo = self
            .build_utxo_fields_with_iguana_priv_key(self.priv_key())
            .await
            .mm_err(Into::into)?;
        let utxo_arc = UtxoArc::new(utxo);
        // The coins entry or the activation request asked for notarization, which has no effect on
        // this coin; `requires_notarization` reports false regardless (R39.11.4e).
        if utxo_common::requires_notarization(&utxo_arc) {
            log::warn!("{}", notarization_has_no_effect(self.ticker));
        }

        // ── Sapling state cache backend (R39.6.1) ─────────────────────────
        // Native: open the SQLite file; WASM: open IndexedDB.
        let sapling_cache: Arc<dyn SaplingStateCacheOps + Send + Sync> = {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let cache_path = native_sapling_cache_path(self.ticker, self.db_dir_path.clone());
                Arc::new(tokio::task::block_in_place(move || {
                    open_or_create_native_sapling_cache(cache_path)
                })?)
            }
            #[cfg(target_arch = "wasm32")]
            {
                Arc::new(ZCoinIdbSaplingCache::new(self.ticker.to_owned(), self.ctx))
            }
        };

        let (_, my_z_addr) = self.z_spending_key.default_address();
        #[cfg(not(target_arch = "wasm32"))]
        #[allow(deprecated)]
        let extfvk = self.z_spending_key.to_extended_full_viewing_key();

        // All network parameters are sourced from the coin config's
        // `protocol_data.consensus_params` (R39.6.4) rather than hardcoded
        // Zcash-mainnet constants.
        let consensus_params = self.protocol_info.consensus_params;

        #[cfg(not(target_arch = "wasm32"))]
        let (shielded_history, wallet_db_scanned_through) = {
            let shielded_history = ZCoinShieldedHistory::open_or_create_with_policy(
                self.ticker,
                self.db_dir_path.clone(),
                consensus_params.clone(),
                &extfvk,
                self.protocol_info.check_point_block.as_ref(),
                self.is_default_key,
                &ShieldedDbUpgradePolicy::from_node_conf(&self.ctx.conf),
            )?;
            let scanned_through = shielded_history
                .scanned_height()
                .map_err(|e| MmError::new(ZCoinBuildError::SaplingCacheError(e)))?
                .unwrap_or(0);
            (Arc::new(shielded_history), scanned_through)
        };

        let dex_fee_z_addr = mm2_net_config::net_config_or_panic(self.ctx.netid()).dex_fee_z_addr();
        let dex_fee_addr = decode_payment_address(consensus_params.hrp_sapling_payment_address(), dex_fee_z_addr)
            .expect("NetConfig dex_fee_z_addr must be a valid z-address");

        // Verify and load the sapling prover parameters (native only — WASM
        // cannot build shielded transactions without the param files).
        #[cfg(not(target_arch = "wasm32"))]
        let z_tx_prover = {
            let params_dir = match self.zcash_params_path.clone() {
                Some(path) => path,
                None => zcash_params_path().map_err(|reason| ZCoinBuildError::ZCashParamsDirUnresolved { reason })?,
            };
            verify_zcash_params_integrity(&params_dir)?;
            tokio::task::block_in_place(|| {
                LocalTxProver::new(
                    &params_dir.join(SAPLING_SPEND_NAME),
                    &params_dir.join(SAPLING_OUTPUT_NAME),
                )
            })
        };

        let my_z_addr_encoded = encode_payment_address(consensus_params.hrp_sapling_payment_address(), &my_z_addr);
        #[cfg(not(target_arch = "wasm32"))]
        let my_z_key_encoded = encode_extended_spending_key(
            consensus_params.hrp_sapling_extended_spending_key(),
            &self.z_spending_key,
        );

        let z_fields = ZCoinFields {
            mode: self.backend.mode(),
            dex_fee_addr,
            my_z_addr,
            my_z_addr_encoded,
            z_spending_key: self.z_spending_key,
            #[cfg(not(target_arch = "wasm32"))]
            z_tx_prover,
            z_unspent_mutex: AsyncMutex::new(()),
            #[cfg(not(target_arch = "wasm32"))]
            in_flight_spends: Mutex::new(HashMap::new()),
            #[cfg(not(target_arch = "wasm32"))]
            send_pacing: SendPacing::default(),
            #[cfg(not(target_arch = "wasm32"))]
            electrum_fallback: z_electrum_fallback::ElectrumFallback::for_activation(
                self.ctx.weak(),
                self.ticker,
                self.backend.electrum_servers(),
            ),
            #[cfg(not(target_arch = "wasm32"))]
            shielded_sync_error: Mutex::new(None),
            sapling_state_synced: AtomicBool::new(false),
            sapling_loop_error: Mutex::new(None),
            sapling_loop_stopped: Arc::new(AtomicBool::new(false)),
            sapling_cache,
            #[cfg(not(target_arch = "wasm32"))]
            shielded_history,
            #[cfg(not(target_arch = "wasm32"))]
            wallet_db_scan_complete: AtomicBool::new(false),
            #[cfg(not(target_arch = "wasm32"))]
            wallet_db_scanned_through: AtomicU64::new(wallet_db_scanned_through),
            #[cfg(not(target_arch = "wasm32"))]
            wallet_scan_not_ready: AtomicBool::new(false),
            #[cfg(not(target_arch = "wasm32"))]
            pending_receipts: Mutex::new(HashMap::new()),
            consensus_params,
            v6_decline_log: Mutex::new(V6DeclineLog::default()),
            check_point_block: self.protocol_info.check_point_block,
            blocks_per_iteration: self.protocol_info.blocks_per_iteration,
            inter_iteration_interval_ms: self.protocol_info.inter_iteration_interval_ms,
        };
        // The shielded spending key is selected by key policy before the builder
        // runs: under the HD (BIP39) policy it is derived from the wallet seed
        // along `protocol_info.z_derivation_path` with the activation account
        // (R39.6.4 §2, see `shielded_spending_key_for_policy`); under the legacy
        // Iguana policy it is the ZIP32 master of the iguana secret.

        let z_coin = ZCoin {
            utxo_arc,
            z_fields: Arc::new(z_fields),
        };

        #[cfg(not(target_arch = "wasm32"))]
        {
            if let UtxoRpcClientEnum::Native(_) = z_coin.rpc_client() {
                z_coin
                    .z_rpc()
                    .z_import_key(&my_z_key_encoded)
                    .compat()
                    .await
                    .mm_err(Into::into)?;
            }
        }
        // The Light backend decides which endpoints may be used from the chain the wallet already
        // follows, so it needs the wallet database (R39.11.7a).
        #[cfg(not(target_arch = "wasm32"))]
        if let UtxoRpcClientEnum::LightWalletD(client) = z_coin.rpc_client() {
            client
                .backend()
                .bind_wallet(Arc::new(z_lightwalletd::FileBranchStore::new(
                    (*z_coin.z_fields.shielded_history).clone(),
                )));
        }
        let loop_stopped = z_coin.z_fields.sapling_loop_stopped.clone();
        let loop_coin = z_coin.clone();
        spawn(async move {
            // Drop guard: the flag is also set when the loop panics.
            let _stopped = SaplingLoopStoppedGuard(loop_stopped);
            sapling_state_cache_loop(loop_coin).await;
        });
        Ok(z_coin)
    }
}

impl<'a> ZCoinBuilder<'a> {
    pub fn new(
        ctx: &'a MmArc,
        ticker: &'a str,
        conf: &'a Json,
        params: &'a UtxoActivationParams,
        secp_priv_key: &'a [u8],
        #[cfg(not(target_arch = "wasm32"))] db_dir_path: PathBuf,
        #[cfg(not(target_arch = "wasm32"))] zcash_params_path: Option<PathBuf>,
        z_spending_key: ExtendedSpendingKey,
        is_default_key: bool,
        protocol_info: ZcoinProtocolInfo,
        backend: ZcoinBackend,
    ) -> ZCoinBuilder<'a> {
        ZCoinBuilder {
            ctx,
            ticker,
            conf,
            params,
            secp_priv_key,
            #[cfg(not(target_arch = "wasm32"))]
            db_dir_path,
            #[cfg(not(target_arch = "wasm32"))]
            zcash_params_path,
            z_spending_key,
            is_default_key,
            protocol_info,
            backend,
        }
    }
}

async fn z_coin_from_conf_and_params_with_z_key(
    ctx: &MmArc,
    ticker: &str,
    conf: &Json,
    params: &UtxoActivationParams,
    secp_priv_key: &[u8],
    #[cfg(not(target_arch = "wasm32"))] db_dir_path: PathBuf,
    #[cfg(not(target_arch = "wasm32"))] zcash_params_path: Option<PathBuf>,
    z_spending_key: ExtendedSpendingKey,
    is_default_key: bool,
    protocol_info: ZcoinProtocolInfo,
    backend: ZcoinBackend,
) -> Result<ZCoin, MmError<ZCoinBuildError>> {
    let builder = ZCoinBuilder::new(
        ctx,
        ticker,
        conf,
        params,
        secp_priv_key,
        #[cfg(not(target_arch = "wasm32"))]
        db_dir_path,
        #[cfg(not(target_arch = "wasm32"))]
        zcash_params_path,
        z_spending_key,
        is_default_key,
        protocol_info,
        backend,
    );
    builder.build().await
}

impl MarketCoinOps for ZCoin {
    fn ticker(&self) -> &str { &self.utxo_arc.conf.ticker }

    fn my_address(&self) -> Result<String, String> { Ok(self.z_fields.my_z_addr_encoded.clone()) }

    fn get_public_key(&self) -> Result<String, MmError<UnexpectedDerivationMethod>> {
        let pubkey = self.my_public_key()?;
        Ok(pubkey.to_string())
    }

    fn sign_message_hash(&self, _message: &str) -> Option<[u8; 32]> { None }

    fn sign_message(&self, _message: &str) -> SignatureResult<String> {
        MmError::err(SignatureError::InvalidRequest(
            "Message signing is not supported by the given coin type".to_string(),
        ))
    }

    fn verify_message(&self, _signature_base64: &str, _message: &str, _address: &str) -> VerificationResult<bool> {
        MmError::err(VerificationError::InvalidRequest(
            "Message verification is not supported by the given coin type".to_string(),
        ))
    }

    fn my_balance(&self) -> BalanceFut<CoinBalance> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let coin = self.clone();
            let fut = async move {
                if coin.is_light() {
                    if !coin.shielded_wallet_db_scan_complete() {
                        log::warn!(
                            "ZCoin light-mode balance requested before shielded wallet DB scan completed for {}",
                            coin.ticker()
                        );
                    }
                    let scanned = coin
                        .shielded_history()
                        .scanned_balance(coin.z_fields.consensus_params.clone())
                        .map_err(|e| MmError::new(crate::BalanceError::Internal(e)))?;
                    // Pending mempool receipts (R39.8.0ag) and the unmined notes of
                    // this wallet's own sends, the change included (R39.8.0ag1), are
                    // reported here and only here: `my_spendable_balance` reads the
                    // spendable field, so an unmined note can never size a trade or
                    // fund a swap. Native mode reaches the same result by counting
                    // its own zero-confirmation notes as unspendable.
                    let unspendable_sat = coin
                        .unspendable_total(&scanned.unmined_notes)
                        .map_err(|e| MmError::new(crate::BalanceError::Internal(e)))?;
                    return Ok(CoinBalance {
                        spendable: big_decimal_from_sat_unsigned(scanned.spendable, coin.decimals()),
                        unspendable: big_decimal_from_sat_unsigned(unspendable_sat, coin.decimals()),
                    });
                }
                let unspents = coin.my_z_unspents_ordered().await.mm_err(Into::into)?;
                let (spendable, unspendable) = unspents.iter().fold(
                    (BigDecimal::from(0), BigDecimal::from(0)),
                    |(cur_spendable, cur_unspendable), unspent| {
                        if unspent.confirmations > 0 {
                            (cur_spendable + unspent.amount.to_decimal(), cur_unspendable)
                        } else {
                            (cur_spendable, cur_unspendable + unspent.amount.to_decimal())
                        }
                    },
                );
                Ok(CoinBalance { spendable, unspendable })
            };
            Box::new(fut.boxed().compat())
        }

        #[cfg(target_arch = "wasm32")]
        {
            // WASM: ZCoin balance tracking from RPC is not supported; return zero balance.
            // Balance information would be maintained client-side from wallet state/sapling cache in the UI.
            Box::new(
                futures::future::ok(CoinBalance {
                    spendable: BigDecimal::from(0),
                    unspendable: BigDecimal::from(0),
                })
                .boxed()
                .compat(),
            )
        }
    }

    fn base_coin_balance(&self) -> BalanceFut<BigDecimal> { utxo_common::base_coin_balance(self) }

    fn platform_ticker(&self) -> &str { self.ticker() }

    fn send_raw_tx(&self, tx: &str) -> Box<dyn Future<Item = String, Error = String> + Send> {
        let bytes = try_fus!(hex::decode(tx));
        self.send_raw_tx_bytes(&bytes)
    }

    /// Broadcasts through the shared UTXO path, then records what the backend accepted.
    ///
    /// This is where a withdrawal's second step lands (`send_raw_transaction`), so it is the one
    /// place this daemon observes that broadcast. The hook lives on `ZCoin` rather than in
    /// `utxo_common`, which is shared by every UTXO coin and knows nothing of shielded notes
    /// (R39.8.0ap, D39.8.0e). Recording happens only after the backend accepted the transaction,
    /// and a failure to record never fails the broadcast.
    fn send_raw_tx_bytes(&self, tx: &[u8]) -> Box<dyn Future<Item = String, Error = String> + Send> {
        // A transaction the wallet database already holds is not handed to any endpoint again: the
        // node would only answer with a duplicate-nullifier error that reads like a note-reuse defect.
        #[cfg(not(target_arch = "wasm32"))]
        if self.is_light() {
            if let Some(refusal) = z_coin_ops::rebroadcast_refusal(self.ticker(), &self.z_fields.shielded_history, tx) {
                let text = refusal.to_string();
                log::info!("{text}");
                return Box::new(futures::future::err(text).boxed().compat());
            }
        }
        let fut = utxo_common::send_raw_tx_bytes(self.as_ref(), tx);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let coin = self.clone();
            let bytes = tx.to_vec();
            Box::new(
                async move {
                    let hash = fut.compat().await?;
                    coin.record_broadcast_shielded_tx(&bytes);
                    Ok(hash)
                }
                .boxed()
                .compat(),
            )
        }
        #[cfg(target_arch = "wasm32")]
        fut
    }

    fn wait_for_confirmations(
        &self,
        tx: &[u8],
        confirmations: u64,
        requires_nota: bool,
        wait_until: u64,
        check_every: u64,
    ) -> Box<dyn Future<Item = (), Error = String> + Send> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            // Read through the Zcash reader: the shared UTXO parser misreads version 5 and 6
            // (R39.11.16a).
            z_tx_read::wait_for_confirmations(self, tx, confirmations, requires_nota, wait_until, check_every)
        }
        // Never reached with a live coin: a WASM build refuses every shielded activation (CRD ch.39
        // R39.10.1), so `requires_nota` needs no handling here.
        #[cfg(target_arch = "wasm32")]
        {
            utxo_common::wait_for_confirmations(
                self.as_ref(),
                tx,
                confirmations,
                requires_nota,
                wait_until,
                check_every,
                &MmCoin::swap_evidence_policy(self),
            )
        }
    }

    fn wait_for_tx_spend(
        &self,
        transaction: &[u8],
        wait_until: u64,
        from_block: u64,
        _swap_contract_address: &Option<BytesJson>,
    ) -> TransactionFut {
        #[cfg(not(target_arch = "wasm32"))]
        {
            z_tx_read::wait_for_tx_spend(self, transaction, from_block, wait_until)
        }
        #[cfg(target_arch = "wasm32")]
        {
            utxo_common::wait_for_output_spend(
                self.as_ref(),
                transaction,
                utxo_common::DEFAULT_SWAP_VOUT,
                from_block,
                wait_until,
                &MmCoin::swap_evidence_policy(self),
            )
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn tx_enum_from_bytes(&self, bytes: &[u8]) -> Result<TransactionEnum, String> {
        ZTransaction::read(bytes, BranchId::Sapling)
            .map(|tx| tx.into())
            .map_err(|e| e.to_string())
    }

    #[cfg(target_arch = "wasm32")]
    fn tx_enum_from_bytes(&self, _bytes: &[u8]) -> Result<TransactionEnum, String> {
        // WASM: Transaction parsing is not supported; ZCoin operations are read-only
        Err("Transaction parsing is not supported on WASM for ZCoin".to_owned())
    }

    fn current_block(&self) -> Box<dyn Future<Item = u64, Error = String> + Send> {
        utxo_common::current_block(&self.utxo_arc)
    }

    fn display_priv_key(&self) -> Result<String, String> {
        Ok(encode_extended_spending_key(
            self.z_fields.consensus_params.hrp_sapling_extended_spending_key(),
            &self.z_fields.z_spending_key,
        ))
    }

    fn min_tx_amount(&self) -> BigDecimal { utxo_common::min_tx_amount(self.as_ref()) }

    /// Ten times the coin's fixed fee, so a payment at the floor still leaves ten times the spend fee
    /// (CRD ch.39 R39.5.2, ch.08). The default minimum volume of an order derives from this figure.
    fn min_trading_vol(&self) -> MmNumber { z_coin_ops::zcoin_min_trading_vol(self.as_ref()) }

    fn sign_raw_tx(&self, args: &SignRawTransactionRequest) -> RawTransactionFut {
        Box::new(utxo_common::sign_raw_tx(self.clone(), args.clone()).boxed().compat())
    }

    fn is_privacy(&self) -> bool { true }
}

#[cfg(not(target_arch = "wasm32"))]
#[async_trait]
impl InitWithdrawCoin for ZCoin {
    async fn init_withdraw(
        &self,
        _ctx: MmArc,
        req: WithdrawRequest,
        task_handle: &WithdrawTaskHandle,
    ) -> Result<TransactionDetails, MmError<WithdrawError>> {
        task_handle
            .update_in_progress_status(WithdrawInProgressStatus::GeneratingTransaction)
            .mm_err(WithdrawError::from)?;
        self.withdraw(req).compat().await
    }
}

#[async_trait]
impl MmCoin for ZCoin {
    /// The transparent key the shielded swap keys are derived from; the activation refuses the Trezor policy, so a
    /// shielded coin always has one today.
    fn no_local_swap_key(&self) -> bool { utxo_common::no_local_swap_key(self) }

    fn swap_evidence_policy(&self) -> crate::SwapEvidencePolicy {
        crate::swap_evidence::effective_policy(crate::swap_evidence::SwapFamily::Zcoin, &self.utxo_arc.swap_evidence)
    }

    /// Light mode judges the lightwalletd endpoints, native mode the operator's own daemon (maintainer decision of
    /// 2026-11-25/26 under CRD ch.51 R100).
    async fn swap_evidence_ready(&self) -> Result<(), String> {
        self.swap_evidence_ready_in(crate::swap_evidence::ReadyMode::Strict)
            .await
    }

    async fn swap_evidence_ready_for_pause(&self) -> Result<(), String> {
        self.swap_evidence_ready_in(crate::swap_evidence::ReadyMode::Pause)
            .await
    }

    /// The value of the wallet's own unmined notes (light mode) or zero-confirmation change notes (native mode). A
    /// failed read counts nothing, which is the sizing as it was before this value existed.
    async fn own_unconfirmed_change(&self) -> BigDecimal {
        match self.spendable_and_own_change().await {
            Ok((_, change)) => big_decimal_from_sat_unsigned(change, self.decimals()),
            Err(e) => {
                log::warn!(
                    "ZCoin own unconfirmed change of {} could not be read: {}",
                    self.ticker(),
                    e
                );
                BigDecimal::from(0)
            },
        }
    }

    /// A send that the spendable notes cannot fund while the node's own change is not confirmed yet has no room
    /// (maintainer decision of 2026-12-30, Reloaded-original). No place is reserved: a shielded coin keeps no ledger.
    /// When the figures cannot be read there is no refusal; the send fails on its own balance check.
    async fn unconfirmed_chain_room(&self, request: crate::ChainRoomRequest) -> Result<(), crate::ChainRoomRefusal> {
        match self.change_room_inputs().await {
            Ok((figures, fee)) => change_room_verdict(
                self.ticker(),
                self.decimals(),
                figures,
                &request.locked,
                &request.amount,
                &fee,
            ),
            Err(e) => {
                log::warn!("ZCoin {} change room could not be judged: {}", self.ticker(), e);
                Ok(())
            },
        }
    }

    async fn unconfirmed_chain_rooms(
        &self,
        asks: Vec<crate::ChainRoomAsk>,
        locked: BigDecimal,
    ) -> crate::ChainRoomJudgement {
        let ((spendable, change), fee) = match self.change_room_inputs().await {
            Ok(inputs) => inputs,
            Err(e) => {
                log::warn!("ZCoin {} change room could not be judged: {}", self.ticker(), e);
                // Room for all, to be judged again at the next pass.
                return crate::ChainRoomJudgement {
                    state: None,
                    ..crate::ChainRoomJudgement::room_for_all(asks.len())
                };
            },
        };
        let answers = asks
            .iter()
            .map(|ask| {
                change_room_verdict(
                    self.ticker(),
                    self.decimals(),
                    (spendable, change),
                    &locked,
                    &ask.amount,
                    &fee,
                )
            })
            .collect();
        // The browser build has nothing that changes: one fixed state, so the coin is judged once.
        let state = if cfg!(target_arch = "wasm32") {
            Some(crate::ChainRoomState::default())
        } else if self.is_light() {
            Some(crate::ChainRoomState {
                shielded: Some((spendable, change)),
                ..Default::default()
            })
        } else {
            // A native daemon reports no change by itself: the block height tells that a block came.
            self.current_block()
                .compat()
                .await
                .ok()
                .map(|height| crate::ChainRoomState {
                    height: Some(height),
                    ..Default::default()
                })
        };
        crate::ChainRoomJudgement { answers, state }
    }

    /// Light mode compares the figures of the wallet database, which a scanned block or an own send moves and which
    /// cost no request to the backend; a native daemon is asked for its height.
    async fn unconfirmed_chain_changed(&self, last: crate::ChainRoomState) -> bool {
        if cfg!(target_arch = "wasm32") {
            return false;
        }
        if self.is_light() {
            return match self.spendable_and_own_change().await {
                Ok(figures) => last.shielded != Some(figures),
                Err(_) => false,
            };
        }
        match (last.height, self.current_block().compat().await) {
            (Some(last), Ok(now)) => now != last,
            _ => false,
        }
    }

    /// Reports the coin as non-tradeable while the Ironwood swap freeze is in
    /// force, which rejects it at order placement (`buy`, `sell`, `setprice` all
    /// gate on this) with a clean error instead of letting a swap start that this
    /// build could not later spend or refund.
    ///
    /// Deliberately narrow: balance, address, `withdraw`, history and every swap
    /// already in flight are untouched, because nothing re-checks this once a swap
    /// has begun.
    fn wallet_only(&self, ctx: &MmArc) -> bool {
        // The WASM build can hold, sync and report the shielded coin but cannot build the
        // shielded transactions a swap needs (CRD ch. 39 R39.6.1), so it is never tradeable there.
        if cfg!(target_arch = "wasm32") {
            return true;
        }
        if self.ironwood_swap_freeze_active() || self.no_local_swap_key() {
            return true;
        }
        let coin_conf = crate::coin_conf(ctx, self.ticker());
        coin_conf["wallet_only"].as_bool().unwrap_or(false)
    }

    fn is_asset_chain(&self) -> bool { self.utxo_arc.conf.asset_chain }

    #[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
    fn withdraw(&self, req: WithdrawRequest) -> WithdrawFut {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let coin = self.clone();
            let fut = async move {
                // CRD ch.49 R49.27a (b) and (c): the shared unsupported-operation arm, `fee` checked first.
                // Both run before the destination is decoded or any note is selected.
                if req.fee.is_some() {
                    return MmError::err(WithdrawError::UnsupportedError(
                        "Setting a custom withdraw fee is not supported for ZCoin".to_owned(),
                    ));
                }
                if req.from.is_some() {
                    return MmError::err(WithdrawError::UnsupportedError(
                        "Selecting a sender with `from` is not supported for ZCoin".to_owned(),
                    ));
                }

                let destination =
                    z_pirate1::decode_destination(&coin.z_fields.consensus_params, coin.ticker(), &req.to)
                        .map_err(|refusal| MmError::new(WithdrawError::InvalidAddress(refusal.withdraw_reason())))?;
                let pays_ironwood = matches!(destination, z_pirate1::WithdrawDestination::Ironwood(_));
                let amount = if req.max {
                    // A transaction with an Ironwood output pays the fixed fee, whatever `txfee` says
                    // (R39.6.5f).
                    let fee = if pays_ironwood {
                        big_decimal_from_sat_unsigned(z_pirate1::IRONWOOD_PAYMENT_FEE_SAT, coin.decimals())
                    } else {
                        coin.get_one_kbyte_tx_fee().await.mm_err(Into::into)?
                    };
                    let balance = coin.my_balance().compat().await.mm_err(Into::into)?;
                    // Nothing to send when the spendable balance does not cover the fee; subtracting
                    // anyway yields a negative amount that only fails later, as an internal error.
                    if balance.spendable <= BigDecimal::from(0u8) {
                        return MmError::err(WithdrawError::ZeroBalanceToWithdrawMax);
                    }
                    if balance.spendable <= fee {
                        return MmError::err(WithdrawError::NotSufficientBalance {
                            coin: coin.ticker().to_owned(),
                            available: balance.spendable,
                            required: fee,
                        });
                    }
                    balance.spendable - fee
                } else {
                    req.amount
                };
                let satoshi = sat_from_big_decimal(&amount, coin.decimals()).mm_err(Into::into)?;
                let zcash_amount = Amount::from_u64(satoshi)
                    .map_to_mm(|_| NumConversError(format!("Failed to get ZCash amount from {}", amount)))
                    .mm_err(Into::into)?;

                let build_started = std::time::Instant::now();
                let (tx, data) = match destination {
                    z_pirate1::WithdrawDestination::Sapling(to_addr) => {
                        let z_output = ZOutput {
                            to_addr,
                            amount: zcash_amount,
                            // TODO add optional viewing_key and memo fields to the WithdrawRequest
                            viewing_key: None,
                            memo: None,
                        };
                        coin.gen_tx(vec![], vec![z_output]).await
                    },
                    z_pirate1::WithdrawDestination::Ironwood(recipient) => {
                        coin.gen_ironwood_withdraw_tx(z_pirate1::IronwoodPayment {
                            recipient,
                            amount: zcash_amount,
                        })
                        .await
                    },
                }
                .mm_err(Into::into)?;
                let mut tx_bytes = Vec::with_capacity(1024);
                tx.write(&mut tx_bytes)
                    .map_to_mm(|e| WithdrawError::InternalError(e.to_string()))?;
                let mut tx_hash = tx.txid().as_ref().to_vec();
                tx_hash.reverse();
                log::info!(
                    "ZCoin {}: withdrawal {} built in {:.1} s: {} Sapling spends, Ironwood output: {}",
                    coin.ticker(),
                    hex::encode(&tx_hash),
                    build_started.elapsed().as_secs_f64(),
                    tx.sapling_bundle().map_or(0, |bundle| bundle.shielded_spends().len()),
                    if tx.ironwood_bundle().is_some() { "yes" } else { "no" }
                );

                // Keep the destination as the request gave it, for the history row of this transaction
                // (CRD ch.39 R39.8.9d2 (a)). A failure only costs the row its recipient, so the
                // withdrawal is not failed for it.
                if let Err(e) = coin.z_fields.shielded_history.record_withdraw_recipient(
                    tx.txid().as_ref(),
                    u32::from(tx.expiry_height()),
                    &req.to,
                ) {
                    log::warn!(
                        "ZCoin {}: could not record the destination of the withdrawal {}: {}. \
                         Its history row will not list the recipient.",
                        coin.ticker(),
                        hex::encode(&tx_hash),
                        e
                    );
                }

                // Received minus spent, negative for a withdrawal: the orientation of the history row
                // (CRD ch.39 R39.5A.3). The two amounts are unsigned, so the difference is taken on the
                // decimals.
                let spent_by_me = big_decimal_from_sat_unsigned(data.spent_by_me, coin.decimals());
                let received_by_me = big_decimal_from_sat_unsigned(data.received_by_me, coin.decimals());
                let my_balance_change = received_by_me.clone() - spent_by_me.clone();

                Ok(TransactionDetails {
                    unsigned: None,
                    tx_json: None,
                    tx_hex: tx_bytes.into(),
                    tx_hash: tx_hash.to_tx_hash(),
                    from: vec![coin.z_fields.my_z_addr_encoded.clone()],
                    to: vec![req.to],
                    total_amount: spent_by_me.clone(),
                    spent_by_me,
                    received_by_me,
                    my_balance_change,
                    block_height: 0,
                    timestamp: 0,
                    fee_details: Some(TxFeeDetails::Utxo(UtxoFeeDetails {
                        coin: Some(coin.utxo_arc.conf.ticker.clone()),
                        amount: big_decimal_from_sat_unsigned(data.fee_amount, coin.decimals()),
                    })),
                    coin: coin.ticker().to_owned(),
                    internal_id: tx_hash.into(),
                    kmd_rewards: None,
                    transaction_type: Default::default(),
                    memo: None,
                })
            };
            Box::new(fut.boxed().compat())
        }

        #[cfg(target_arch = "wasm32")]
        {
            Box::new(
                futures::future::err(MmError::new(WithdrawError::InternalError(
                    "ZCoin shielded transaction generation (gen_tx) is not available on WASM; withdraw not supported"
                        .to_owned(),
                )))
                .boxed()
                .compat(),
            )
        }
    }

    fn get_raw_transaction(&self, req: RawTransactionRequest) -> RawTransactionFut {
        Box::new(utxo_common::get_raw_transaction(&self.utxo_arc, req).boxed().compat())
    }

    fn decimals(&self) -> u8 { self.utxo_arc.decimals }

    fn convert_to_address(&self, _from: &str, _to_address_format: Json) -> Result<String, String> {
        Err(MmError::new("Address conversion is not available for ZCoin".to_string()).to_string())
    }

    fn validate_address(&self, address: &str) -> ValidateAddressResult {
        #[cfg(not(target_arch = "wasm32"))]
        {
            // A Sapling address of the coin, or a Pirate1 (Ironwood) address of its network (R39.6.5b).
            match z_pirate1::decode_destination(&self.z_fields.consensus_params, self.ticker(), address) {
                Ok(_) => ValidateAddressResult {
                    is_valid: true,
                    reason: None,
                },
                Err(refusal) => ValidateAddressResult {
                    is_valid: false,
                    reason: Some(refusal.validate_reason()),
                },
            }
        }

        #[cfg(target_arch = "wasm32")]
        match decode_payment_address(self.z_fields.consensus_params.hrp_sapling_payment_address(), address) {
            Ok(_) => ValidateAddressResult {
                is_valid: true,
                reason: None,
            },
            Err(e) => ValidateAddressResult {
                is_valid: false,
                reason: Some(format!("Error {} on decode_payment_address", e)),
            },
        }
    }

    fn process_history_loop(&self, _ctx: MmArc) -> Box<dyn Future<Item = (), Error = ()> + Send> {
        log::warn!("process_history_loop is not implemented for ZCoin yet!");
        Box::new(futures01::future::err(()))
    }

    fn history_sync_status(&self) -> HistorySyncState {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let last_sync_error = self.shielded_sync_error();
            z_coin_history_sync_status(
                self.z_fields.wallet_db_scan_complete.load(AtomicOrdering::Relaxed),
                self.z_fields.wallet_db_scanned_through.load(AtomicOrdering::Relaxed),
                self.is_sapling_state_synced(),
                last_sync_error.as_deref(),
            )
        }

        #[cfg(target_arch = "wasm32")]
        {
            if self.is_sapling_state_synced() {
                HistorySyncState::Finished
            } else {
                HistorySyncState::InProgress(json!({ "type": "sapling_state_cache_scan" }))
            }
        }
    }

    fn get_trade_fee(&self) -> Box<dyn Future<Item = TradeFee, Error = String> + Send> {
        utxo_common::get_trade_fee(self.clone())
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn get_sender_trade_fee(
        &self,
        _value: TradePreimageValue,
        _stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee> {
        Ok(TradeFee {
            coin: self.ticker().to_owned(),
            amount: self.get_one_kbyte_tx_fee().await.mm_err(Into::into)?.into(),
            paid_from_trading_vol: false,
        })
    }

    #[cfg(target_arch = "wasm32")]
    async fn get_sender_trade_fee(
        &self,
        _value: TradePreimageValue,
        _stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee> {
        // WASM: Trade fee estimation not supported for ZCoin
        Ok(TradeFee {
            coin: self.ticker().to_owned(),
            amount: MmNumber::from(0),
            paid_from_trading_vol: false,
        })
    }

    /// The fixed fee of the HTLC spend plus the coin's dust: a shielded spend pays the coin's one fixed fee,
    /// not a size-based one (CRD ch.08).
    async fn spend_safe_amount(&self) -> MmResult<Option<MmNumber>, SpendSafeAmountError> {
        let fee = self
            .get_fixed_tx_fee_sat()
            .await
            .mm_err(|e| SpendSafeAmountError::EstimateUnavailable(e.to_string()))?;
        let safe_amount = fee
            .checked_add(self.as_ref().dust_amount)
            .or_mm_err(|| SpendSafeAmountError::EstimateUnavailable(format!("spend fee {fee} plus dust overflows")))?;
        Ok(Some(
            big_decimal_from_sat_unsigned(safe_amount, self.as_ref().decimals).into(),
        ))
    }

    /// The fee of the HTLC spend, deducted from the received amount: the coin's one fixed fee (CRD ch.08).
    fn get_receiver_trade_fee(&self, _stage: FeeApproxStage) -> TradePreimageFut<TradeFee> {
        let coin = self.clone();
        let fut = async move {
            let fee = coin.get_one_kbyte_tx_fee().await.mm_err(Into::into)?;
            Ok(TradeFee {
                coin: coin.ticker().to_owned(),
                amount: fee.into(),
                paid_from_trading_vol: true,
            })
        };
        Box::new(fut.boxed().compat())
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn get_fee_to_send_taker_fee(
        &self,
        _dex_fee_amount: BigDecimal,
        _stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee> {
        Ok(TradeFee {
            coin: self.ticker().to_owned(),
            amount: self.get_one_kbyte_tx_fee().await.mm_err(Into::into)?.into(),
            paid_from_trading_vol: false,
        })
    }

    #[cfg(target_arch = "wasm32")]
    async fn get_fee_to_send_taker_fee(
        &self,
        _dex_fee_amount: BigDecimal,
        _stage: FeeApproxStage,
    ) -> TradePreimageResult<TradeFee> {
        // WASM: Trade fee estimation not supported for ZCoin
        Ok(TradeFee {
            coin: self.ticker().to_owned(),
            amount: MmNumber::from(0),
            paid_from_trading_vol: false,
        })
    }

    fn required_confirmations(&self) -> u64 { utxo_common::required_confirmations(&self.utxo_arc) }

    /// Always false: a ZHTLC coin has no notarized confirmation count, so the flag has nothing to
    /// select, and orders and swaps never ask for it (CRD ch.39 R39.11.4e).
    fn requires_notarization(&self) -> bool { false }

    fn set_required_confirmations(&self, confirmations: u64) {
        utxo_common::set_required_confirmations(&self.utxo_arc, confirmations)
    }

    /// Stores nothing: the flag has no effect on a ZHTLC coin. Asking for it is answered with a
    /// warning (R39.11.4e).
    fn set_requires_notarization(&self, requires_nota: bool) {
        if requires_nota {
            log::warn!("{}", notarization_has_no_effect(self.ticker()));
        }
    }

    fn swap_contract_address(&self) -> Option<BytesJson> { utxo_common::swap_contract_address() }

    fn mature_confirmations(&self) -> Option<u32> { Some(self.utxo_arc.conf.mature_confirmations) }

    fn coin_protocol_info(&self) -> Vec<u8> {
        let (time, height) = self.v6_capability_inputs();
        v6_protocol_info(
            utxo_common::encoded_address_format(self),
            &utxo_common::declared_capability_keys(&self.utxo_arc.conf),
            time,
            height,
            IRONWOOD_V6_SUPPORTED,
        )
    }

    fn is_coin_protocol_supported(&self, info: &Option<Vec<u8>>) -> bool {
        // `wallet_only` gates the locally initiated paths (`buy`, `sell`,
        // `setprice`) but is not consulted when a remote peer matches an order we
        // already have posted. This predicate is, on both of those paths, so the
        // freeze has to be repeated here or a counterparty could still pull this
        // coin into a new swap. Declining is silent on the wire by design, hence
        // the log line.
        if self.ironwood_swap_freeze_active() {
            log::warn!(
                "{}: declining a swap match -- trading is paused ahead of the Ironwood network upgrade",
                self.ticker()
            );
            return false;
        }
        if !utxo_common::is_coin_protocol_supported(self, info) {
            return false;
        }
        // R39.6.4f: the counterparty must declare that it builds version-6 transactions.
        !self.v6_counterparty_declined_at(info, now_ms() / 1000)
    }

    fn required_counterparty_capabilities(&self) -> Vec<&'static str> {
        let mut required = utxo_common::required_counterparty_capabilities(self);
        required.extend(self.v6_required_capabilities_at(now_ms() / 1000));
        required
    }
}

#[async_trait]
impl UtxoTxGenerationOps for ZCoin {
    async fn get_tx_fee(&self) -> UtxoRpcResult<ActualTxFee> { utxo_common::get_tx_fee(&self.utxo_arc).await }

    async fn calc_interest_if_required(
        &self,
        unsigned: TransactionInputSigner,
        data: AdditionalTxData,
        my_script_pub: Bytes,
    ) -> UtxoRpcResult<(TransactionInputSigner, AdditionalTxData)> {
        utxo_common::calc_interest_if_required(self, unsigned, data, my_script_pub).await
    }
}

#[async_trait]
impl UtxoTxBroadcastOps for ZCoin {
    async fn broadcast_tx(&self, tx: &UtxoTx) -> Result<H256Json, MmError<BroadcastTxErr>> {
        utxo_common::broadcast_tx(self, tx).await
    }
}

/// Please note `ZCoin` is not assumed to work with transparent UTXOs.
/// Remove implementation of the `GetUtxoListOps` trait for `ZCoin`
/// when [`ZCoin::preimage_trade_fee_required_to_send_outputs`] is refactored.
#[async_trait]
#[cfg_attr(test, mockable)]
impl GetUtxoListOps for ZCoin {
    async fn get_unspent_ordered_list(
        &self,
        address: &Address,
    ) -> UtxoRpcResult<(Vec<UnspentInfo>, RecentlySpentOutPointsGuard<'_>)> {
        utxo_common::get_unspent_ordered_list(self, address).await
    }

    async fn get_all_unspent_ordered_list(
        &self,
        address: &Address,
    ) -> UtxoRpcResult<(Vec<UnspentInfo>, RecentlySpentOutPointsGuard<'_>)> {
        utxo_common::get_all_unspent_ordered_list(self, address).await
    }

    async fn get_mature_unspent_ordered_list(
        &self,
        address: &Address,
    ) -> UtxoRpcResult<(MatureUnspentList, RecentlySpentOutPointsGuard<'_>)> {
        utxo_common::get_mature_unspent_ordered_list(self, address).await
    }
}

#[async_trait]
impl UtxoCommonOps for ZCoin {
    async fn get_htlc_spend_fee(&self, tx_size: u64) -> UtxoRpcResult<u64> {
        utxo_common::get_htlc_spend_fee(self, tx_size).await
    }

    fn addresses_from_script(&self, script: &Script) -> Result<Vec<Address>, String> {
        utxo_common::addresses_from_script(self, script)
    }

    fn denominate_satoshis(&self, satoshi: i64) -> f64 { utxo_common::denominate_satoshis(&self.utxo_arc, satoshi) }

    fn my_public_key(&self) -> Result<&Public, MmError<UnexpectedDerivationMethod>> {
        utxo_common::my_public_key(self.as_ref())
    }

    fn address_from_str(&self, address: &str) -> Result<Address, String> {
        utxo_common::checked_address_from_str(self, address)
    }

    async fn get_current_mtp(&self) -> UtxoRpcResult<u32> { utxo_common::get_current_mtp(&self.utxo_arc).await }

    fn is_unspent_mature(&self, output: &RpcTransaction) -> bool {
        utxo_common::is_unspent_mature(self.utxo_arc.conf.mature_confirmations, output)
    }

    async fn calc_interest_of_tx(
        &self,
        _tx: &UtxoTx,
        _input_transactions: &mut HistoryUtxoTxMap,
    ) -> UtxoRpcResult<u64> {
        MmError::err(UtxoRpcError::Internal(
            "ZCoin doesn't support transaction rewards".to_owned(),
        ))
    }

    async fn get_mut_verbose_transaction_from_map_or_rpc<'a, 'b>(
        &'a self,
        tx_hash: H256Json,
        utxo_tx_map: &'b mut HistoryUtxoTxMap,
    ) -> UtxoRpcResult<&'b mut HistoryUtxoTx> {
        utxo_common::get_mut_verbose_transaction_from_map_or_rpc(self, tx_hash, utxo_tx_map).await
    }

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
    ) -> Result<UtxoTx, String> {
        utxo_common::p2sh_spending_tx(
            self,
            prev_transaction,
            redeem_script,
            outputs,
            script_data,
            sequence,
            lock_time,
            keypair,
        )
        .await
    }

    fn get_verbose_transactions_from_cache_or_rpc(
        &self,
        tx_ids: HashSet<H256Json>,
    ) -> UtxoRpcFut<HashMap<H256Json, VerboseTransactionFrom>> {
        let selfi = self.clone();
        let fut = async move { utxo_common::get_verbose_transactions_from_cache_or_rpc(&selfi.utxo_arc, tx_ids).await };
        Box::new(fut.boxed().compat())
    }

    async fn preimage_trade_fee_required_to_send_outputs(
        &self,
        outputs: Vec<TransactionOutput>,
        fee_policy: FeePolicy,
        gas_fee: Option<u64>,
        stage: &FeeApproxStage,
    ) -> TradePreimageResult<BigDecimal> {
        utxo_common::preimage_trade_fee_required_to_send_outputs(self, outputs, fee_policy, gas_fee, stage).await
    }

    fn increase_dynamic_fee_by_stage(&self, dynamic_fee: u64, stage: &FeeApproxStage) -> u64 {
        utxo_common::increase_dynamic_fee_by_stage(self, dynamic_fee, stage)
    }

    async fn p2sh_tx_locktime(&self, htlc_locktime: u32) -> Result<u32, MmError<UtxoRpcError>> {
        utxo_common::p2sh_tx_locktime(self, self.ticker(), htlc_locktime).await
    }

    fn addr_format(&self) -> &UtxoAddressFormat { utxo_common::addr_format(self) }

    fn addr_format_for_standard_scripts(&self) -> UtxoAddressFormat {
        utxo_common::addr_format_for_standard_scripts(self)
    }

    fn address_from_pubkey(&self, pubkey: &Public) -> Address {
        let conf = &self.utxo_arc.conf;
        utxo_common::address_from_pubkey(
            pubkey,
            conf.pub_addr_prefix,
            conf.pub_t_addr_prefix,
            conf.checksum_type,
            conf.bech32_hrp.clone(),
            self.addr_format().clone(),
        )
    }
}

#[test]
fn derive_z_key_from_mm_seed() {
    use crypto::privkey::key_pair_from_seed;
    use zcash_client_backend::encoding::encode_extended_spending_key;

    let seed = "spice describe gravity federal blast come thank unfair canal monkey style afraid";
    let secp_keypair = key_pair_from_seed(seed).unwrap();
    let z_spending_key = ExtendedSpendingKey::master(&*secp_keypair.private().secret).expect("a valid master key");
    let encoded = encode_extended_spending_key(z_mainnet_constants::HRP_SAPLING_EXTENDED_SPENDING_KEY, &z_spending_key);
    assert_eq!(encoded, "secret-extended-key-main1qqqqqqqqqqqqqqytwz2zjt587n63kyz6jawmflttqu5rxavvqx3lzfs0tdr0w7g5tgntxzf5erd3jtvva5s52qx0ms598r89vrmv30r69zehxy2r3vesghtqd6dfwdtnauzuj8u8eeqfx7qpglzu6z54uzque6nzzgnejkgq569ax4lmk0v95rfhxzxlq3zrrj2z2kqylx2jp8g68lqu6alczdxd59lzp4hlfuj3jp54fp06xsaaay0uyass992g507tdd7psua5w6q76dyq3");

    let (_, address) = z_spending_key.default_address();
    let encoded_addr = encode_payment_address(z_mainnet_address_constants::HRP_SAPLING_PAYMENT_ADDRESS, &address);
    assert_eq!(
        encoded_addr,
        "zs182ht30wnnnr8jjhj2j9v5dkx3qsknnr5r00jfwk2nczdtqy7w0v836kyy840kv2r8xle5gcl549"
    );

    let seed = "also shoot benefit prefer juice shell elder veteran woman mimic image kidney";
    let secp_keypair = key_pair_from_seed(seed).unwrap();
    let z_spending_key = ExtendedSpendingKey::master(&*secp_keypair.private().secret).expect("a valid master key");
    let encoded = encode_extended_spending_key(z_mainnet_constants::HRP_SAPLING_EXTENDED_SPENDING_KEY, &z_spending_key);
    assert_eq!(encoded, "secret-extended-key-main1qqqqqqqqqqqqqq8jnhc9stsqwts6pu5ayzgy4szplvy03u227e50n3u8e6dwn5l0q5s3s8xfc03r5wmyh5s5dq536ufwn2k89ngdhnxy64sd989elwas6kr7ygztsdkw6k6xqyvhtu6e0dhm4mav8rus0fy8g0hgy9vt97cfjmus0m2m87p4qz5a00um7gwjwk494gul0uvt3gqyjujcclsqry72z57kr265jsajactgfn9m3vclqvx8fsdnwp4jwj57ffw560vvwks9g9hpu");

    let (_, address) = z_spending_key.default_address();
    let encoded_addr = encode_payment_address(z_mainnet_address_constants::HRP_SAPLING_PAYMENT_ADDRESS, &address);
    assert_eq!(
        encoded_addr,
        "zs1funuwrjr2stlr6fnhkdh7fyz3p7n0p8rxase9jnezdhc286v5mhs6q3myw0phzvad5mvqgfxpam"
    );
}

/// One pass of the background sync, with its steps scripted (CRD ch.39 T39.8.0g1, R39.8.0aj1).
#[cfg(all(test, not(target_arch = "wasm32")))]
mod shielded_sync_pass_tests {
    use super::*;

    /// What a pass did, in the order it did it.
    #[derive(Debug, PartialEq)]
    enum Call {
        ChainTip,
        Download(u64),
        Scan(u64),
        RecordError(String),
        Refresh(u64),
    }

    /// Steps whose outcomes the test scripts and whose calls it reads back.
    struct ScriptedSteps {
        scanned_through: u64,
        tip: Result<u64, String>,
        download: Result<(), String>,
        scan: Result<u64, String>,
        calls: Mutex<Vec<Call>>,
    }

    impl ScriptedSteps {
        /// A wallet scanned through `scanned_through`, a chain at `tip`, and a download and scan that
        /// succeed.
        fn new(scanned_through: u64, tip: u64) -> ScriptedSteps {
            ScriptedSteps {
                scanned_through,
                tip: Ok(tip),
                download: Ok(()),
                scan: Ok(tip),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn record(&self, call: Call) { self.calls.lock().unwrap().push(call); }

        async fn run(&self) -> Vec<Call> {
            run_shielded_sync_pass(self, "ARRR").await;
            std::mem::take(&mut *self.calls.lock().unwrap())
        }
    }

    #[async_trait]
    impl ShieldedSyncPassSteps for ScriptedSteps {
        async fn chain_tip(&self) -> Result<u64, String> {
            self.record(Call::ChainTip);
            self.tip.clone()
        }

        fn scanned_through(&self) -> u64 { self.scanned_through }

        async fn download_blocks(&self, tip: u64) -> Result<(), String> {
            self.record(Call::Download(tip));
            self.download.clone()
        }

        fn scan(&self, tip: u64) -> Result<u64, String> {
            self.record(Call::Scan(tip));
            self.scan.clone()
        }

        async fn refresh_pending(&self, height: u64) { self.record(Call::Refresh(height)); }

        fn record_error(&self, message: &str) { self.record(Call::RecordError(message.to_owned())); }
    }

    /// R39.8.0aj1: with no new block the pass downloads and scans nothing, yet refreshes once, with the
    /// tip as the height.
    #[tokio::test]
    async fn t39_8_0g1_a_pass_with_no_new_block_refreshes_once_with_the_tip() {
        let steps = ScriptedSteps::new(100, 100);
        assert_eq!(steps.run().await, vec![Call::ChainTip, Call::Refresh(100)]);
    }

    /// R39.8.0aj1: a failed block download skips the scan and still refreshes, after recording the
    /// failure.
    #[tokio::test]
    async fn t39_8_0g1_a_pass_whose_download_fails_still_refreshes() {
        let mut steps = ScriptedSteps::new(100, 105);
        steps.download = Err("no endpoint answered".to_owned());
        assert_eq!(steps.run().await, vec![
            Call::ChainTip,
            Call::Download(105),
            Call::RecordError("compact block fetch to height 105 failed: no endpoint answered".to_owned()),
            Call::Refresh(105),
        ]);
    }

    /// R39.8.0aj1: a failed scan still refreshes, after the scan attempt.
    #[tokio::test]
    async fn t39_8_0g1_a_pass_whose_scan_fails_still_refreshes_after_the_attempt() {
        let mut steps = ScriptedSteps::new(100, 105);
        steps.scan = Err("database is locked".to_owned());
        assert_eq!(steps.run().await, vec![
            Call::ChainTip,
            Call::Download(105),
            Call::Scan(105),
            Call::Refresh(105),
        ]);
    }

    /// R39.8.0aj1, R39.8.0ah: a pass that scans refreshes after its scan, never before, and once.
    #[tokio::test]
    async fn t39_8_0g1_a_pass_that_scans_refreshes_after_the_scan() {
        let steps = ScriptedSteps::new(100, 105);
        let calls = steps.run().await;
        assert_eq!(calls, vec![
            Call::ChainTip,
            Call::Download(105),
            Call::Scan(105),
            Call::Refresh(105),
        ]);
        let position = |wanted: &Call| calls.iter().position(|call| call == wanted).unwrap();
        assert!(position(&Call::Scan(105)) < position(&Call::Refresh(105)));
    }

    /// R39.8.0aj1: with the tip unreadable the pass records the failure and refreshes once, with the
    /// wallet's scanned height in place of the tip.
    #[tokio::test]
    async fn t39_8_0g1_a_pass_that_cannot_read_the_tip_refreshes_with_the_scanned_height() {
        let mut steps = ScriptedSteps::new(100, 105);
        steps.tip = Err("no route to host".to_owned());
        assert_eq!(steps.run().await, vec![
            Call::ChainTip,
            Call::RecordError("could not reach the chain tip: no route to host".to_owned()),
            Call::Refresh(100),
        ]);
    }
}

#[cfg(test)]
mod swap_evidence_tests {
    use super::*;
    use crate::SwapEvidencePolicy;

    fn light(servers: &[&str]) -> ZcoinBackend {
        ZcoinBackend::Light {
            light_wallet_d_servers: servers.iter().map(|s| (*s).to_owned()).collect(),
            electrum_servers: Vec::new(),
        }
    }

    /// CRD ch.51 R100: a Light-mode coin counts the distinct hosts of `light_wallet_d_servers`; the field must be one
    /// of them; a Native-mode coin is its own daemon and takes no field.
    #[test]
    fn the_zcoin_policy_is_over_the_lightwalletd_servers() {
        let one = light(&["https://lightd.example:443", "https://lightd.example:9067"]);
        assert_eq!(
            zcoin_swap_evidence_policy("ARRR", None, &one).unwrap(),
            SwapEvidencePolicy::Insufficient { hosts: 1 }
        );
        let two = light(&["https://a.example:443", "https://b.example:443"]);
        assert!(matches!(
            zcoin_swap_evidence_policy("ARRR", None, &two).unwrap(),
            SwapEvidencePolicy::TwoNodes { .. }
        ));
        assert_eq!(
            zcoin_swap_evidence_policy("ARRR", Some("https://a.example:443"), &one).unwrap_err(),
            crate::SwapEvidenceNodeNotInList {
                ticker: "ARRR".to_owned(),
                node: "a.example:443".to_owned()
            }
        );
        assert!(matches!(
            zcoin_swap_evidence_policy("ARRR", Some("a.example"), &two).unwrap(),
            SwapEvidencePolicy::Trusted { .. }
        ));
        #[cfg(not(target_arch = "wasm32"))]
        {
            assert_eq!(
                zcoin_swap_evidence_policy("ARRR", None, &ZcoinBackend::Native).unwrap(),
                SwapEvidencePolicy::OwnDaemon
            );
            assert!(zcoin_swap_evidence_policy("ARRR", Some("a.example"), &ZcoinBackend::Native).is_err());
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod shielded_change_room_tests {
    use super::*;

    const DECIMALS: u8 = 8;

    fn unspent(txid: u8, confirmations: u32, amount: &str, change: bool) -> ZUnspent {
        ZUnspent {
            txid: H256Json::from([txid; 32]),
            out_index: 0,
            confirmations,
            raw_confirmations: None,
            spendable: confirmations > 0,
            address: "zs1test".to_owned(),
            amount: MmNumber::from(amount.parse::<BigDecimal>().unwrap()),
            memo: BytesJson::default(),
            change,
        }
    }

    fn sat(amount: &str) -> u64 { sat_from_big_decimal(&amount.parse().unwrap(), DECIMALS).unwrap() }

    /// Only the zero-confirmation notes the daemon marks as change count as the node's own; a pending receipt from
    /// another sender and a confirmed note do not.
    #[test]
    fn native_mode_counts_only_zero_confirmation_change() {
        let unspents = [
            unspent(1, 3, "2", false),
            unspent(2, 1, "1", true),
            unspent(3, 0, "4", true),
            unspent(4, 0, "8", false),
        ];
        assert_eq!(
            native_spendable_and_own_change(&unspents, DECIMALS),
            Ok((sat("3"), sat("4")))
        );
        assert_eq!(native_spendable_and_own_change(&[], DECIMALS), Ok((0, 0)));
    }

    fn verdict(figures: (u64, u64), locked: &str, amount: &str) -> Result<(), crate::ChainRoomRefusal> {
        change_room_verdict(
            "ARRR",
            DECIMALS,
            figures,
            &locked.parse().unwrap(),
            &amount.parse().unwrap(),
            &"0.0001".parse().unwrap(),
        )
    }

    /// The wait needs all three: unconfirmed own change, spendable notes that cannot fund the send, and spendable
    /// notes plus the change that can.
    #[test]
    fn the_wait_needs_change_that_would_cover_the_send() {
        // No own change: nothing to wait for, whatever the spendable value.
        assert_eq!(verdict((0, 0), "0", "1"), Ok(()));
        // Nothing spendable, and change that covers the amount and the fee.
        let refusal = verdict((0, sat("5")), "0", "1").unwrap_err();
        assert_eq!(refusal, crate::ChainRoomRefusal::change_unconfirmed("ARRR"));
        // Change just enough, and one zatoshi short.
        assert!(verdict((0, sat("1.0001")), "0", "1").is_err());
        assert_eq!(verdict((0, sat("1.0001") - 1), "0", "1"), Ok(()));
        // Another note funds the amount and the fee: no wait.
        assert_eq!(verdict((sat("1.0001"), sat("5")), "0", "1"), Ok(()));
        // The fee is not covered by the spendable notes, the change covers it.
        assert!(verdict((sat("1"), sat("5")), "0", "1").is_err());
        // What the running swaps still pay is not available.
        assert!(verdict((sat("2"), sat("5")), "1.5", "1").is_err());
        assert_eq!(verdict((sat("2.6"), sat("5")), "1.5", "1"), Ok(()));
        // Spendable and change together fall short of what is locked and asked: waiting would not help.
        assert_eq!(verdict((sat("2"), sat("0.5")), "1.5", "1"), Ok(()));
    }
}
