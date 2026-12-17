use crate::utxo::rpc_clients::UtxoRpcError;
use crate::utxo::utxo_builder::UtxoCoinBuildError;
use crate::WithdrawError;
use crate::{NumConversError, PrivKeyNotAllowed};
use bigdecimal::BigDecimal;
#[cfg(not(target_arch = "wasm32"))]
use db_common::sqlite::rusqlite::Error as SqliteError;
use derive_more::Display;
use rpc::v1::types::Bytes as BytesJson;
#[cfg(not(target_arch = "wasm32"))]
type ZTxBuilderError = super::z_tx_assembler::AssemblerError;

#[derive(Debug, Display)]
pub enum GenTxError {
    DecryptedOutputNotFound,
    GetWitnessErr(GetUnspentWitnessErr),
    FailedToGetMerklePath,
    #[display(fmt = "ZCoin shielded wallet DB error: {}", _0)]
    ShieldedWalletDb(String),
    /// The shielded wallet database was held by another connection of this process, such as the scan
    /// of a sync pass, and the build could not get it (CRD ch.39 R39.8.0ay item 3). Recognized from
    /// SQLite's busy or locked result code. Nothing was broadcast or recorded.
    #[display(
        fmt = "ZCoin shielded wallet DB is held by another connection; the build was repeated for {} s \
               without getting it: {}",
        waited_secs,
        error
    )]
    ShieldedWalletDbBusy {
        /// The wallet database error of the last attempt.
        error: String,
        /// How long the build was repeated after its first refusal, in whole seconds; 0 for a build
        /// that was not repeated.
        waited_secs: u64,
    },
    /// The build found too little to spend while the wallet database's chain tip was above its highest
    /// scanned block: the scan of new blocks had not finished, and notes it holds back until then may cover
    /// the amount (CRD ch.39, the note after R39.8.0ay). Nothing was broadcast or recorded.
    #[display(
        fmt = "Only {} {} was found spendable and at least {} is required; the wallet was still scanning new \
               blocks, so the spendable balance may be higher once the scan is done (waited {} s)",
        available,
        coin,
        required,
        waited_secs
    )]
    ShieldedWalletStillScanning {
        coin: String,
        /// What the last build found spendable.
        available: BigDecimal,
        required: BigDecimal,
        /// How long the build was repeated after its first such failure, in whole seconds; 0 for a build
        /// that was not repeated.
        waited_secs: u64,
    },
    #[display(
        fmt = "Not enough {} to generate a tx: available {}, required at least {}",
        coin,
        available,
        required
    )]
    InsufficientBalance {
        coin: String,
        available: BigDecimal,
        required: BigDecimal,
    },
    /// The request is short only because notes it would have spent are committed to a transaction
    /// of this process's that is not yet scanned (CRD ch.39 D39.8.0e).
    #[display(
        fmt = "Not enough spendable {} right now: available {}, required at least {}. {} is committed to a \
               transaction of yours that is not confirmed yet; retry once it confirms",
        coin,
        available,
        required,
        locked
    )]
    BalanceLockedByUnconfirmedTransaction {
        coin: String,
        available: BigDecimal,
        required: BigDecimal,
        locked: BigDecimal,
    },
    NumConversion(NumConversError),
    Rpc(UtxoRpcError),
    PrevTxNotConfirmed,
    /// The builder's target height could not be established (R39.11.11).
    #[display(fmt = "{}", _0)]
    BuilderHeight(BuilderHeightError),
    #[cfg(not(target_arch = "wasm32"))]
    TxBuilderError(ZTxBuilderError),
    #[display(fmt = "Failed to read ZCash tx from bytes {:?} with error {}", hex, err)]
    TxReadError {
        hex: BytesJson,
        err: std::io::Error,
    },
    /// The coin's Ironwood network upgrade has activated and this build cannot
    /// construct the transaction format the network now requires.
    #[display(
        fmt = "{} network upgrade (Ironwood) activated at {}; this build cannot create {} transactions -- \
               please upgrade",
        coin,
        activation_time,
        coin
    )]
    IronwoodUpgradeUnsupported {
        coin: String,
        activation_time: u32,
    },
    /// A payment to a Pirate1 (Ironwood) address cannot be built now, refused before any note is
    /// selected (CRD ch.39 R39.6.5d).
    #[display(fmt = "{} cannot pay a Pirate1 (Ironwood) address: {}", coin, reason)]
    IronwoodPaymentRefused {
        coin: String,
        reason: String,
    },
}

/// Why a shielded construction path could not obtain its builder target height (CRD ch.39
/// R39.11.11). A path that cannot corroborate the height refuses to build; it never falls back to
/// the wallet database's own target height, a last known tip or the scanned height.
#[derive(Debug, Display, PartialEq)]
pub enum BuilderHeightError {
    #[display(fmt = "the chain tip could not be read: {}", _0)]
    TipUnavailable(String),
    #[display(fmt = "{}", _0)]
    StaleTip(String),
    /// The Ironwood activation could not be established, so the transaction version is unknown
    /// (R39.6.4e). Refused rather than guessed: the wrong version is rejected by the network.
    #[display(fmt = "the transaction version could not be chosen: {}", _0)]
    IronwoodActivation(String),
}

#[cfg(not(target_arch = "wasm32"))]
impl From<super::LightwalletdError> for BuilderHeightError {
    fn from(err: super::LightwalletdError) -> BuilderHeightError {
        match err {
            super::LightwalletdError::StaleTip { .. } => BuilderHeightError::StaleTip(err.to_string()),
            other => BuilderHeightError::TipUnavailable(other.to_string()),
        }
    }
}

impl From<BuilderHeightError> for GenTxError {
    fn from(err: BuilderHeightError) -> GenTxError { GenTxError::BuilderHeight(err) }
}

impl From<GetUnspentWitnessErr> for GenTxError {
    fn from(err: GetUnspentWitnessErr) -> GenTxError { GenTxError::GetWitnessErr(err) }
}

impl From<NumConversError> for GenTxError {
    fn from(err: NumConversError) -> GenTxError { GenTxError::NumConversion(err) }
}

impl From<UtxoRpcError> for GenTxError {
    fn from(err: UtxoRpcError) -> GenTxError { GenTxError::Rpc(err) }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<ZTxBuilderError> for GenTxError {
    fn from(err: ZTxBuilderError) -> GenTxError { GenTxError::TxBuilderError(err) }
}

impl From<GenTxError> for WithdrawError {
    fn from(gen_tx: GenTxError) -> WithdrawError {
        match gen_tx {
            GenTxError::InsufficientBalance {
                coin,
                available,
                required,
            } => WithdrawError::NotSufficientBalance {
                coin,
                available,
                required,
            },
            GenTxError::BalanceLockedByUnconfirmedTransaction {
                coin,
                available,
                required,
                locked,
            } => WithdrawError::BalanceLockedByUnconfirmedTransaction {
                coin,
                available,
                required,
                locked,
            },
            GenTxError::Rpc(e) => WithdrawError::Transport(e.to_string()),
            // The destination form is not payable by this coin right now (R39.6.5d).
            GenTxError::IronwoodPaymentRefused { .. } => WithdrawError::InvalidAddress(gen_tx.to_string()),
            GenTxError::BuilderHeight(BuilderHeightError::TipUnavailable(e)) => WithdrawError::Transport(e),
            GenTxError::BuilderHeight(BuilderHeightError::IronwoodActivation(_)) => {
                WithdrawError::InternalError(gen_tx.to_string())
            },
            GenTxError::BuilderHeight(BuilderHeightError::StaleTip(_)) => {
                WithdrawError::InternalError(gen_tx.to_string())
            },
            GenTxError::DecryptedOutputNotFound
            | GenTxError::FailedToGetMerklePath
            | GenTxError::PrevTxNotConfirmed
            | GenTxError::GetWitnessErr(_)
            | GenTxError::NumConversion(_)
            | GenTxError::ShieldedWalletDb(_)
            | GenTxError::ShieldedWalletDbBusy { .. }
            | GenTxError::ShieldedWalletStillScanning { .. }
            | GenTxError::TxReadError { .. } => WithdrawError::InternalError(gen_tx.to_string()),
            // Actionable by the user (upgrade), so it keeps its own message rather
            // than being flattened into an internal error.
            GenTxError::IronwoodUpgradeUnsupported { .. } => {
                WithdrawError::UnsupportedAfterNetworkUpgrade(gen_tx.to_string())
            },
            #[cfg(not(target_arch = "wasm32"))]
            GenTxError::TxBuilderError(_) => WithdrawError::InternalError(gen_tx.to_string()),
        }
    }
}

#[derive(Debug, Display)]
#[allow(clippy::large_enum_variant)]
pub enum SendOutputsErr {
    GenTxError(GenTxError),
    NumConversion(NumConversError),
    Rpc(UtxoRpcError),
    TxNotMined(String),
    PrivKeyNotAllowed(PrivKeyNotAllowed),
    #[display(
        fmt = "Timed out after {}s waiting for an in-flight shielded spend to be scanned",
        _0
    )]
    InFlightSpendWaitTimeout(u64),
    /// The swap could not save the signed taker fee, so it was not broadcast (CRD ch.51 R27).
    #[display(fmt = "the signed fee transaction was not saved, so it was not broadcast: {}", _0)]
    SignedFeeNotSaved(String),
    /// The saved taker fee could not be broadcast and the backend does not show it (CRD ch.51 R27).
    #[display(
        fmt = "the saved fee transaction could not be broadcast and is not on the chain: {}",
        _0
    )]
    SavedFeeNotSent(String),
    /// The saved taker fee is not on the chain and is past its expiry height: no block can take it any more
    /// (CRD ch.51 R27).
    #[display(
        fmt = "the saved fee transaction is not on the chain and expired at height {}, before the next block {}",
        expiry_height,
        next_height
    )]
    SavedFeeExpired {
        expiry_height: u32,
        next_height: u32,
    },
}

/// Failure to record a broadcast shielded transaction in the wallet database
/// (CRD ch.39 R39.8.0ap/as). Never fails the send: the transaction is already on
/// the network by the time recording runs.
#[derive(Debug, Display)]
pub enum RecordSentTxErr {
    #[display(fmt = "Shielded wallet DB is unavailable: {}", _0)]
    ShieldedWalletDb(String),
    #[display(fmt = "Shielded wallet DB has no account")]
    NoAccount,
    #[display(fmt = "Shielded wallet DB has not been scanned")]
    ScanRequired,
    #[display(fmt = "Invalid fee amount {}", _0)]
    InvalidFeeAmount(u64),
}

impl From<PrivKeyNotAllowed> for SendOutputsErr {
    fn from(err: PrivKeyNotAllowed) -> Self { SendOutputsErr::PrivKeyNotAllowed(err) }
}

impl From<GenTxError> for SendOutputsErr {
    fn from(err: GenTxError) -> SendOutputsErr { SendOutputsErr::GenTxError(err) }
}

impl From<NumConversError> for SendOutputsErr {
    fn from(err: NumConversError) -> SendOutputsErr { SendOutputsErr::NumConversion(err) }
}

impl From<UtxoRpcError> for SendOutputsErr {
    fn from(err: UtxoRpcError) -> SendOutputsErr { SendOutputsErr::Rpc(err) }
}

#[derive(Debug, Display)]
pub enum GetUnspentWitnessErr {
    EmptyDbResult,
    TreeOrWitnessAppendFailed,
    OutputCmuNotFoundInCache,
    StorageError(String),
}

#[cfg(not(target_arch = "wasm32"))]
impl From<SqliteError> for GetUnspentWitnessErr {
    fn from(err: SqliteError) -> GetUnspentWitnessErr { GetUnspentWitnessErr::StorageError(err.to_string()) }
}

/// Why a lightwalletd compact-block fetch failed, split by whether the shielded sync had started.
///
/// Activation maps the two differently (CRD ch.39 R39.10.14): a failure before the sync started
/// (no endpoint can be connected, the endpoint list is empty, the initial chain-state query or the
/// local wallet storage fails) ends the task, while a failure after it started is retried.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug, Display, PartialEq)]
pub enum ShieldedFetchError {
    /// Nothing was downloaded yet.
    #[display(fmt = "{}", _0)]
    BeforeSync(String),
    /// The download or the scan had started.
    #[display(fmt = "{}", _0)]
    DuringSync(String),
}

#[derive(Debug, Display)]
pub enum ZCoinBuildError {
    UtxoBuilderError(UtxoCoinBuildError),
    GetAddressError,
    #[cfg(not(target_arch = "wasm32"))]
    SqliteError(SqliteError),
    Rpc(UtxoRpcError),
    #[display(fmt = "Sapling cache storage error: {}", _0)]
    SaplingCacheError(String),
    #[display(fmt = "Shielded database schema error at {}: {}", path, reason)]
    ShieldedDbSchema {
        path: String,
        reason: String,
    },
    /// The backup taken before a wallet-database schema upgrade failed one of its checks, so the
    /// upgrade did not start (CRD ch.39 R39.8.0bc). The backup was deleted; the wallet database's content is unchanged.
    #[display(
        fmt = "Backup of the shielded wallet database {} failed verification ({}); the backup was deleted and the wallet database's content is unchanged",
        path,
        check
    )]
    ShieldedDbBackupVerification {
        path: String,
        check: String,
    },
    /// The disk holding the shielded wallet database has too little free space for the backup and the
    /// working copy of a schema upgrade (CRD ch.39 R39.8.0bc). No backup or working copy was written.
    #[display(
        fmt = "Not enough free disk space to upgrade the shielded wallet database {}: {} bytes are needed, {} bytes are available; free some space and activate again. No backup was written and the wallet database's content is unchanged",
        path,
        needed_bytes,
        available_bytes
    )]
    InsufficientDiskSpace {
        path: String,
        needed_bytes: u64,
        available_bytes: u64,
    },
    /// Swaps of this coin that are not finished were started with another key, so with the key being
    /// activated they could not be completed or refunded (CRD ch.39 R39.8.0bd item 5).
    #[display(
        fmt = "{0} cannot be activated with this key while these swaps are unfinished: {1}. They were \
               started with another key; with this key they could not be completed or refunded. Activate \
               {0} with the key they were started with, let them finish or refund, then switch",
        ticker,
        swaps
    )]
    KeyBlockedByUnfinishedSwaps {
        ticker: String,
        /// The swap UUIDs, separated by `, `.
        swaps: String,
    },
    /// A wallet database of this coin cannot be read while swaps have not yet sent their payment or fee, so it
    /// cannot be checked whether it was sent from another account (CRD ch.39 R39.8.0bd item 6).
    #[display(
        fmt = "{0} cannot be activated now: the wallet database {1} cannot be read, and these swaps have \
               not sent their {0} payment or fee yet: {2}. Whether a payment was already sent from \
               another account cannot be checked. Make the database readable (it may be in use or damaged), or \
               activate {0} with the key those swaps were started with until they have sent it",
        ticker,
        files,
        swaps
    )]
    WalletUnreadableWithUnsentSwaps {
        ticker: String,
        /// The unreadable files, separated by `, `.
        files: String,
        /// The swap UUIDs, separated by `, `.
        swaps: String,
    },
    /// The saved swaps could not be read, so the activation cannot be checked against them (CRD ch.39 R39.8.0bd).
    #[display(
        fmt = "{0} cannot be activated now: the saved swaps could not be read to check them against this key: {1}",
        ticker,
        reason
    )]
    UnfinishedSwapsUnreadable {
        ticker: String,
        reason: String,
    },
    #[display(fmt = "Sapling cache DB does not exist at {}. Please download it.", path)]
    SaplingCacheDbDoesNotExist {
        path: String,
    },
    Io(std::io::Error),
    #[display(fmt = "Failed to read Zcash parameter file {} at {}: {}", file, path, error)]
    ZCashParamsReadError {
        file: String,
        path: String,
        error: std::io::Error,
    },
    #[display(
        fmt = "Zcash parameter file {} failed integrity check at {} (expected {}, actual {})",
        file,
        path,
        expected,
        actual
    )]
    ZCashParamsHashMismatch {
        file: String,
        path: String,
        expected: String,
        actual: String,
    },
    #[display(fmt = "Zcash parameters directory does not exist at {}", path)]
    ZCashParamsDirNotFound {
        path: String,
    },
    #[display(
        fmt = "the default Zcash parameters directory could not be determined: {}; set zcash_params_path",
        reason
    )]
    ZCashParamsDirUnresolved {
        reason: String,
    },
    ZCashParamsNotFound,
    #[display(fmt = "HD shielded key derivation failed: {}", _0)]
    HdDerivationError(String),
}

#[cfg(not(target_arch = "wasm32"))]
impl From<SqliteError> for ZCoinBuildError {
    fn from(err: SqliteError) -> ZCoinBuildError { ZCoinBuildError::SqliteError(err) }
}

impl From<UtxoRpcError> for ZCoinBuildError {
    fn from(err: UtxoRpcError) -> ZCoinBuildError { ZCoinBuildError::Rpc(err) }
}

impl From<UtxoCoinBuildError> for ZCoinBuildError {
    fn from(err: UtxoCoinBuildError) -> Self { ZCoinBuildError::UtxoBuilderError(err) }
}

impl From<std::io::Error> for ZCoinBuildError {
    fn from(err: std::io::Error) -> ZCoinBuildError { ZCoinBuildError::Io(err) }
}
