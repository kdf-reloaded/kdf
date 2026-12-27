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
//  lp_native_dex.rs
//  marketmaker
//

use coins::register_balance_update_handler;
use common::executor::{spawn, spawn_boxed, Timer};
use common::log::{error, info, warn};
use common::msgpack_bounds::dropped_peer_values;
use common::now_ms;
use common::request_caller::{with_caller, RequestCaller};
use crypto::{CryptoCtx, CryptoInitError, EncryptedMnemonicData, HwError, HwProcessingError};
use derive_more::Display;
use kdf_crypto::sha256;
use mm2_core::mm_ctx::{MmArc, MmCtx};
use mm2_err_handle::prelude::*;
use mm2_net_config::{net_config_for, NetConfig, SUPPORTED_NETIDS};
use mm2_p2p::atomicdex_behaviour::AtomicDexBehaviour;
use mm2_p2p::{spawn_gossipsub, AdexBehaviourError, NodeType, RelayAddress, RelayAddressError, WssCerts};
use rpc_task::RpcTaskError;
use serde_json::{self as json};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::str;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[cfg(not(target_arch = "wasm32"))]
use crate::mm2::database::{init_and_migrate_db, DbInitError};
use crate::mm2::lp_message_service::{init_message_service, InitMessageServiceError};
use crate::mm2::lp_network::{lp_network_ports, p2p_event_process_loop, subscribe_to_own_peer_healthcheck_topic,
                             NetIdError, P2PContext, RelayQueueSignal};
use crate::mm2::lp_ordermatch::{broadcast_maker_orders_keep_alive_loop, clean_memory_loop, init_ordermatch_context,
                                lp_ordermatch_loop, maker_outbox_loop, maker_pause_check_loop, orders_kick_start,
                                BalanceUpdateOrdermatchHandler, OrdermatchInitError};
use crate::mm2::lp_swap::swap_watcher::register_watcher_subscription;
use crate::mm2::lp_swap::unfinished_swaps_view::register_for_node as register_unfinished_swaps_view_for_node;
use crate::mm2::lp_swap::{clear_running_swaps, swap_kick_starts};
use crate::mm2::rpc::spawn_rpc;
use crate::mm2::version_text;

cfg_native! {
    use mm2_io::fs::{ensure_dir_is_writable, ensure_file_is_writable};
    use mm2_net::ip_addr::myipaddr;
    use db_common::sqlite::rusqlite::Error as SqlError;
}

/// The send queue gauges walk all connections, so they are recorded at most this often (milliseconds).
const SEND_QUEUE_GAUGES_INTERVAL_MS: u64 = 1000;

#[path = "lp_init/init_context.rs"] mod init_context;
#[path = "lp_init/init_hw.rs"] pub mod init_hw;

pub type P2PResult<T> = Result<T, MmError<P2PInitError>>;
pub type MmInitResult<T> = Result<T, MmError<MmInitError>>;

#[derive(Clone, Debug, Display, Serialize)]
pub enum P2PInitError {
    #[display(
        fmt = "Invalid WSS key/cert at {:?}. The file must contain {}'",
        path,
        expected_format
    )]
    InvalidWssCert { path: PathBuf, expected_format: String },
    #[display(fmt = "Error deserializing '{}' config field: {}", field, error)]
    ErrorDeserializingConfig { field: String, error: String },
    #[display(fmt = "The '{}' field not found in the config", field)]
    FieldNotFoundInConfig { field: String },
    #[display(fmt = "Error reading WSS key/cert file {:?}: {}", path, error)]
    ErrorReadingCertFile { path: PathBuf, error: String },
    #[display(fmt = "Error getting my IP address: '{}'", _0)]
    ErrorGettingMyIpAddr(String),
    #[display(fmt = "Invalid netid: '{}'", _0)]
    InvalidNetId(NetIdError),
    #[display(fmt = "Invalid relay address: '{}'", _0)]
    InvalidRelayAddress(RelayAddressError),
    #[display(fmt = "Error listening on P2P address '{}': {}", address, error)]
    ErrorListeningOnAddress { address: String, error: String },
    #[display(fmt = "Invalid WSS key/cert configuration: {}", _0)]
    InvalidWssConfig(String),
    #[display(fmt = "Failed to set up the encrypted P2P transport: {}", _0)]
    NoiseConfig(String),
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    #[display(fmt = "WASM node can be a seed if only 'p2p_in_memory' is true")]
    WasmNodeCannotBeSeed,
    #[display(fmt = "Internal error: '{}'", _0)]
    Internal(String),
}

impl From<NetIdError> for P2PInitError {
    fn from(e: NetIdError) -> Self { P2PInitError::InvalidNetId(e) }
}

impl From<AdexBehaviourError> for P2PInitError {
    fn from(e: AdexBehaviourError) -> Self {
        match e {
            AdexBehaviourError::ParsingRelayAddress(e) => P2PInitError::InvalidRelayAddress(e),
            AdexBehaviourError::ListenOn { address, error } => P2PInitError::ErrorListeningOnAddress { address, error },
            AdexBehaviourError::WssConfig(error) => P2PInitError::InvalidWssConfig(error),
            AdexBehaviourError::NoiseConfig(error) => P2PInitError::NoiseConfig(error),
        }
    }
}

#[derive(Clone, Debug, Display, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum MmInitError {
    Canceled,
    #[display(fmt = "Initialization timeout {:?}", _0)]
    Timeout(Duration),
    #[display(fmt = "Error deserializing '{}' config field: {}", field, error)]
    ErrorDeserializingConfig {
        field: String,
        error: String,
    },
    #[display(fmt = "The '{}' field not found in the config", field)]
    FieldNotFoundInConfig {
        field: String,
    },
    #[display(fmt = "P2P initializing error: '{}'", _0)]
    P2PError(P2PInitError),
    #[display(fmt = "Error creating DB director '{:?}': {}", path, error)]
    ErrorCreatingDbDir {
        path: PathBuf,
        error: String,
    },
    #[display(fmt = "{} db dir is not writable", path)]
    DbDirectoryIsNotWritable {
        path: String,
    },
    #[display(fmt = "{} db file is not writable", path)]
    DbFileIsNotWritable {
        path: String,
    },
    #[display(fmt = "sqlite initializing error: {}", _0)]
    ErrorSqliteInitializing(String),
    #[display(fmt = "DB migrating error: {}", _0)]
    ErrorDbMigrating(String),
    /// The swap database ledger is above the highest state this build knows (CRD ch.44 R44.9A.5).
    #[display(
        fmt = "The swap database (MM2.db) was written by a newer version: its migration state is {}, this build \
               knows up to state {}. Use that newer version, or move MM2.db aside (keep it) to start with a new one.",
        found,
        known
    )]
    SwapDbNewerThanBuild {
        found: i64,
        known: i64,
    },
    /// The `.migration` file of the database directory holds a value above the highest one this build knows
    /// (CRD ch.44 R44.9B.7).
    #[display(
        fmt = "The file {:?} in the database directory was written by a newer version: it holds the value {}, this \
               build knows up to the value {}. Use that newer version.",
        path,
        found,
        known
    )]
    DbDirMigrationNewerThanBuild {
        path: PathBuf,
        found: u64,
        known: u64,
    },
    #[display(fmt = "Swap kick start error: {}", _0)]
    SwapsKickStartError(String),
    #[display(fmt = "Order kick start error: {}", _0)]
    OrdersKickStartError(String),
    NullStringPassphrase,
    #[display(fmt = "Invalid passphrase: {}", _0)]
    InvalidPassphrase(String),
    #[display(fmt = "No Trezor device available")]
    NoTrezorDeviceAvailable,
    #[display(fmt = "Hardware Wallet error: {}", _0)]
    HardwareWalletError(String),
    #[display(fmt = "Internal error: {}", _0)]
    Internal(String),
    #[display(
        fmt = "Unsupported netid {}: no compiled configuration. Supported: {:?}",
        netid,
        supported
    )]
    UnsupportedNetId {
        netid: u16,
        supported: &'static [u16],
    },
    #[display(fmt = "Wallet error: {}", _0)]
    WalletError(String),
    /// The clock check at start failed (CRD ch.45 R45.6C.6 item 2): the launch is refused.
    #[display(fmt = "Clock check failed: {}", _0)]
    ClockCheckFailed(String),
}

impl From<P2PInitError> for MmInitError {
    fn from(e: P2PInitError) -> Self {
        match e {
            P2PInitError::ErrorDeserializingConfig { field, error } => {
                MmInitError::ErrorDeserializingConfig { field, error }
            },
            P2PInitError::FieldNotFoundInConfig { field } => MmInitError::FieldNotFoundInConfig { field },
            P2PInitError::Internal(e) => MmInitError::Internal(e),
            other => MmInitError::P2PError(other),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<SqlError> for MmInitError {
    fn from(e: SqlError) -> Self { MmInitError::ErrorSqliteInitializing(e.to_string()) }
}

#[cfg(not(target_arch = "wasm32"))]
impl From<DbInitError> for MmInitError {
    fn from(e: DbInitError) -> Self {
        match e {
            DbInitError::Sql(e) => MmInitError::from(e),
            DbInitError::NewerThanBuild { found, known } => MmInitError::SwapDbNewerThanBuild { found, known },
        }
    }
}

impl From<OrdermatchInitError> for MmInitError {
    fn from(e: OrdermatchInitError) -> Self {
        match e {
            OrdermatchInitError::ErrorDeserializingConfig { field, error } => {
                MmInitError::ErrorDeserializingConfig { field, error }
            },
            OrdermatchInitError::Internal(internal) => MmInitError::Internal(internal),
        }
    }
}

impl From<InitMessageServiceError> for MmInitError {
    fn from(e: InitMessageServiceError) -> Self {
        match e {
            InitMessageServiceError::ErrorDeserializingConfig { field, error } => {
                MmInitError::ErrorDeserializingConfig { field, error }
            },
        }
    }
}

impl From<CryptoInitError> for MmInitError {
    fn from(e: CryptoInitError) -> Self {
        match e {
            e @ CryptoInitError::InitializedAlready | e @ CryptoInitError::NotInitialized => {
                MmInitError::Internal(e.to_string())
            },
            CryptoInitError::EmptyPassphrase => MmInitError::NullStringPassphrase,
            CryptoInitError::InvalidPassphrase(pass) => MmInitError::InvalidPassphrase(pass.to_string()),
            CryptoInitError::Internal(internal) => MmInitError::Internal(internal),
        }
    }
}

impl From<HwError> for MmInitError {
    fn from(e: HwError) -> Self {
        match e {
            HwError::NoTrezorDeviceAvailable => MmInitError::NoTrezorDeviceAvailable,
            HwError::Internal(internal) => MmInitError::Internal(internal),
            hw => MmInitError::HardwareWalletError(hw.to_string()),
        }
    }
}

impl From<RpcTaskError> for MmInitError {
    fn from(e: RpcTaskError) -> Self {
        let error = e.to_string();
        match e {
            RpcTaskError::Canceled => MmInitError::Canceled,
            RpcTaskError::Timeout(timeout) => MmInitError::Timeout(timeout),
            RpcTaskError::NoSuchTask(_)
            | RpcTaskError::UnexpectedTaskStatus { .. }
            | RpcTaskError::UnexpectedUserAction { .. } => MmInitError::Internal(error),
            RpcTaskError::Internal(internal) => MmInitError::Internal(internal),
        }
    }
}

impl From<HwProcessingError<RpcTaskError>> for MmInitError {
    fn from(e: HwProcessingError<RpcTaskError>) -> Self {
        match e {
            HwProcessingError::HwError(hw) => MmInitError::from(hw),
            HwProcessingError::ProcessorError(rpc_task) => MmInitError::from(rpc_task),
        }
    }
}

impl MmInitError {
    pub fn db_directory_is_not_writable(path: &str) -> MmInitError {
        MmInitError::DbDirectoryIsNotWritable { path: path.to_owned() }
    }
}

fn validate_netid_range(conf: &json::Value) -> MmInitResult<()> {
    if let Some(netid) = conf["netid"].as_u64() {
        if netid > u16::MAX as u64 {
            return MmError::err(MmInitError::ErrorDeserializingConfig {
                field: "netid".to_owned(),
                error: format!("netid {} exceeds u16::MAX ({})", netid, u16::MAX),
            });
        }
    }
    Ok(())
}

/// Refuses the launch when `wc_session_persistence` holds a value the WalletConnect subsystem cannot use (CRD ch.22
/// §22.5.1): the reserved `encrypted`, an unrecognized string or a non-string value.
fn validate_wc_session_persistence(conf: &json::Value) -> MmInitResult<()> {
    kdf_walletconnect::validate_session_persistence(conf).map_to_mm(|e| MmInitError::ErrorDeserializingConfig {
        field: "wc_session_persistence".to_owned(),
        error: e.to_string(),
    })
}

/// Refuses the launch when `node_hold_start_s` or `node_hold_cap_s` holds a value the hold of a coin's node cannot use
/// (CRD ch.64 R64.5, ch.45 R45.7.1).
fn validate_node_hold_settings(conf: &json::Value) -> MmInitResult<()> {
    coins::node_health::NodeHoldSettings::from_conf(conf)
        .map(|_| ())
        .map_to_mm(|e| MmInitError::ErrorDeserializingConfig {
            field: e.key.to_owned(),
            error: e.to_string(),
        })
}

fn startup_net_config(netid: u16) -> MmInitResult<&'static dyn NetConfig> {
    match net_config_for(netid) {
        Some(cfg) => Ok(cfg),
        None => MmError::err(MmInitError::UnsupportedNetId {
            netid,
            supported: SUPPORTED_NETIDS,
        }),
    }
}

/// The three mutually-exclusive forms the configuration `passphrase` field may
/// take, recognised purely by structural shape (R26). Defined here (rather than
/// in the native-only `lp_wallet` module) because the startup handshake must
/// recognise the field on both native and WASM targets.
#[derive(Debug)]
pub(crate) enum PassphraseForm {
    /// The field is missing or JSON `null`.
    Absent,
    /// A JSON string carrying the mnemonic in clear.
    Plaintext(String),
    /// A JSON object matching the encrypted-mnemonic envelope.
    Encrypted(EncryptedMnemonicData),
}

/// Parses the configuration `passphrase` field into one of the three forms of
/// R26. The object (encrypted) form is recognised before the string (plaintext)
/// form; an object that is not a well-formed envelope is a configuration error.
pub(crate) fn parse_passphrase_form(conf: &json::Value) -> MmInitResult<PassphraseForm> {
    let value = &conf["passphrase"];
    if value.is_null() {
        return Ok(PassphraseForm::Absent);
    }
    if value.is_object() {
        let data: EncryptedMnemonicData =
            json::from_value(value.clone()).map_to_mm(|e| MmInitError::ErrorDeserializingConfig {
                field: "passphrase".to_owned(),
                error: format!("passphrase object is not a well-formed encrypted envelope: {e}"),
            })?;
        return Ok(PassphraseForm::Encrypted(data));
    }
    let plaintext: String = json::from_value(value.clone()).map_to_mm(|e| MmInitError::ErrorDeserializingConfig {
        field: "passphrase".to_owned(),
        error: e.to_string(),
    })?;
    Ok(PassphraseForm::Plaintext(plaintext))
}

fn default_seednode_from_str(netid: u16, seed: &str) -> Option<RelayAddress> {
    match seed.parse() {
        Ok(RelayAddress::IPv4(ipv4)) => Some(RelayAddress::IPv4(ipv4)),
        Ok(RelayAddress::Dns(dns)) => Some(RelayAddress::Dns(dns)),
        Ok(RelayAddress::Memory(_)) => {
            error!(
                "Invalid default P2P seednode '{}' for netid {}: registry seednodes must be IPv4 or DNS hosts",
                seed, netid
            );
            None
        },
        Err(e) => {
            error!("Invalid default P2P seednode '{}' for netid {}: {}", seed, netid, e);
            None
        },
    }
}

fn default_seednodes_from_strings(netid: u16, seed_nodes: &[&str]) -> Vec<RelayAddress> {
    seed_nodes
        .iter()
        .filter_map(|seed| default_seednode_from_str(netid, seed))
        .collect()
}

/// Returns compile-time seed nodes from NetConfig for the given netid,
/// preserving hostnames so libp2p can resolve them and report seed-level diagnostics.
fn default_seednodes(netid: u16) -> P2PResult<Vec<RelayAddress>> {
    match net_config_for(netid) {
        Some(cfg) => Ok(default_seednodes_from_strings(netid, cfg.seed_nodes())),
        None => MmError::err(P2PInitError::Internal(format!(
            "No compiled network configuration for netid {}",
            netid
        ))),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn fix_directories(ctx: &MmCtx) -> MmInitResult<()> {
    let dbdir = ctx.dbdir();
    std::fs::create_dir_all(&dbdir).map_to_mm(|e| MmInitError::ErrorCreatingDbDir {
        path: dbdir.clone(),
        error: e.to_string(),
    })?;

    if !ensure_dir_is_writable(&dbdir.join("SWAPS")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("SWAPS"));
    }
    if !ensure_dir_is_writable(&dbdir.join("SWAPS").join("MY")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("SWAPS/MY"));
    }
    if !ensure_dir_is_writable(&dbdir.join("SWAPS").join("STATS")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("SWAPS/STATS"));
    }
    if !ensure_dir_is_writable(&dbdir.join("SWAPS").join("STATS").join("MAKER")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("SWAPS/STATS/MAKER"));
    }
    if !ensure_dir_is_writable(&dbdir.join("SWAPS").join("STATS").join("TAKER")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("SWAPS/STATS/TAKER"));
    }
    if !ensure_dir_is_writable(&dbdir.join("TRANSACTIONS")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("TRANSACTIONS"));
    }
    if !ensure_dir_is_writable(&dbdir.join("GTC")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("GTC"));
    }
    if !ensure_dir_is_writable(&dbdir.join("PRICES")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("PRICES"));
    }
    if !ensure_dir_is_writable(&dbdir.join("UNSPENTS")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("UNSPENTS"));
    }
    if !ensure_dir_is_writable(&dbdir.join("ORDERS")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("ORDERS"));
    }
    if !ensure_dir_is_writable(&dbdir.join("ORDERS").join("MY")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("ORDERS/MY"));
    }
    if !ensure_dir_is_writable(&dbdir.join("ORDERS").join("MY").join("MAKER")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("ORDERS/MY/MAKER"));
    }
    if !ensure_dir_is_writable(&dbdir.join("ORDERS").join("MY").join("TAKER")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("ORDERS/MY/TAKER"));
    }
    if !ensure_dir_is_writable(&dbdir.join("ORDERS").join("MY").join("HISTORY")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("ORDERS/MY/HISTORY"));
    }
    if !ensure_dir_is_writable(&dbdir.join("TX_CACHE")) {
        return MmError::err(MmInitError::db_directory_is_not_writable("TX_CACHE"));
    }
    ensure_file_is_writable(&dbdir.join("GTC").join("orders")).map_to_mm(|_| MmInitError::DbFileIsNotWritable {
        path: "GTC/orders".to_owned(),
    })?;
    Ok(())
}

/// The highest value of the `.migration` file in the database directory this build knows (CRD ch.44 R44.9B.5).
#[cfg(not(target_arch = "wasm32"))]
const HIGHEST_KNOWN_DBDIR_MIGRATION: u64 = 1;

/// Reads the `.migration` file of the database directory and refuses a value above the highest known one
/// (CRD ch.44 R44.9B.3, R44.9B.7). It never changes the file. A missing or unreadable file, or one that is not
/// exactly 8 bytes long, counts as `0`.
#[cfg(not(target_arch = "wasm32"))]
fn check_dbdir_migration_file(dbdir: &std::path::Path) -> MmInitResult<u64> {
    let path = dbdir.join(".migration");
    let found = match std::fs::read(&path) {
        Ok(bytes) => match <[u8; 8]>::try_from(bytes.as_slice()) {
            Ok(num_bytes) => u64::from_le_bytes(num_bytes),
            Err(_) => 0,
        },
        Err(_) => 0,
    };
    if found > HIGHEST_KNOWN_DBDIR_MIGRATION {
        return MmError::err(MmInitError::DbDirMigrationNewerThanBuild {
            path,
            found,
            known: HIGHEST_KNOWN_DBDIR_MIGRATION,
        });
    }
    Ok(found)
}

/// Writes the value back as 8 little-endian bytes, replacing the whole file (CRD ch.44 R44.9B.4).
#[cfg(not(target_arch = "wasm32"))]
fn write_dbdir_migration_file(dbdir: &std::path::Path, value: u64) -> MmInitResult<()> {
    std::fs::write(dbdir.join(".migration"), value.to_le_bytes())
        .map_to_mm(|e| MmInitError::ErrorDbMigrating(e.to_string()))
}

/// Runs after the `MM2.db` migrations (R44.9B.2); `found` comes from [`check_dbdir_migration_file`], which has
/// already refused a value above the known one before those migrations ran. Writes the value taken back.
#[cfg(not(target_arch = "wasm32"))]
fn migrate_db(dbdir: &std::path::Path, found: u64) -> MmInitResult<()> {
    let mut current_migration = found;
    if current_migration < 1 {
        migration_1();
        current_migration = 1;
    }
    write_dbdir_migration_file(dbdir, current_migration)
}

/// The value-1 step: it changes nothing (CRD ch.44 R44.9B.4); the named place where a step would go.
#[cfg(not(target_arch = "wasm32"))]
fn migration_1() {}

pub async fn lp_init_continue(ctx: MmArc) -> MmInitResult<()> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        info!(
            "Database root: {}; identity database directory: {}",
            crate::mm2::absolute_path_for_log(&ctx.db_root()),
            crate::mm2::absolute_path_for_log(&ctx.dbdir())
        );
        fix_directories(&ctx)?;
        ctx.init_sqlite_connection()
            .map_to_mm(MmInitError::ErrorSqliteInitializing)?;
        // The refusal of a newer `.migration` file is decided before any `MM2.db` migration runs; the file is
        // written after them (CRD ch.44 R44.9B.2, R44.9B.7).
        let dbdir_migration = check_dbdir_migration_file(&ctx.dbdir())?;
        init_and_migrate_db(&ctx).await.map_to_mm(MmInitError::from)?;
        migrate_db(&ctx.dbdir(), dbdir_migration)?;
    }

    init_ordermatch_context(&ctx).mm_err(Into::into)?;
    init_message_service(&ctx).await.mm_err(Into::into)?;
    init_p2p(ctx.clone()).await.mm_err(Into::into)?;
    // Every activation route subscribes a watcher to the watcher topic of a coin that opts in (CRD ch.09 §9.10B B5).
    register_watcher_subscription(&ctx)
        .await
        .map_to_mm(MmInitError::Internal)?;

    let balance_update_ordermatch_handler = BalanceUpdateOrdermatchHandler::new(ctx.clone());
    register_balance_update_handler(ctx.clone(), Box::new(balance_update_ordermatch_handler)).await;
    // The shielded coins' activation checks its key against the swaps that are not finished (CRD ch.39
    // R39.8.0bd); registered before the RPC is available and before the swaps are kick-started.
    register_unfinished_swaps_view_for_node(&ctx).map_to_mm(MmInitError::Internal)?;

    ctx.initialized.pin(true).map_to_mm(MmInitError::Internal)?;

    // launch kickstart threads before RPC is available, this will prevent the API user to place
    // an order and start new swap that might get started 2 times because of kick-start
    kick_start(ctx.clone()).await?;

    // The order loop repeats the order checks; a swap or watch it spawns names its own caller (CRD ch.35).
    spawn(with_caller(RequestCaller::OrderCheck, lp_ordermatch_loop(ctx.clone())));

    spawn(broadcast_maker_orders_keep_alive_loop(ctx.clone()));
    // The pause checks of the own maker orders run in their own loop, so a slow check never holds up a keep-alive.
    spawn(maker_pause_check_loop(ctx.clone()));
    spawn(maker_outbox_loop(ctx.clone()));

    spawn(clean_memory_loop(ctx.weak()));
    // The run-time clock check ends with the node (CRD ch.45 R45.6C.7, R45.6C.11). A browser build has no check.
    #[cfg(not(target_arch = "wasm32"))]
    spawn(crate::mm2::lp_clock_check::clock_check_loop(
        ctx.weak(),
        Arc::new(crate::mm2::lp_clock_check::UdpTimeSource),
    ));
    Ok(())
}

#[cfg_attr(target_arch = "wasm32", allow(unused_variables))]
/// * `ctx_cb` - callback used to share the `MmCtx` ID with the call site.
pub async fn lp_init(ctx: MmArc) -> MmInitResult<()> {
    info!("Version: {}", version_text());

    // One resolver for every hostname the node looks up (CRD ch.45 R45.6B.8). The key is read and the resolver installed
    // before anything below opens a connection by name; an invalid value refuses the launch (R45.6B.2, R45.7.1).
    #[cfg(not(target_arch = "wasm32"))]
    install_dns_resolver(&ctx.conf)?;

    validate_netid_range(&ctx.conf)?;
    validate_wc_session_persistence(&ctx.conf)?;
    validate_node_hold_settings(&ctx.conf)?;
    // The opt-in full key export is a deliberate security trade-off: say so in the log when it is on (CRD ch.07 R-K1).
    coins::rpc_command::get_private_keys::warn_if_insecure_key_export(&ctx);
    coins::utxo::utxo_builder::header_layout_fallback_families(&ctx).mm_err(|e| {
        MmInitError::ErrorDeserializingConfig {
            field: "header_layout_fallback_families".to_owned(),
            error: e.to_string(),
        }
    })?;
    // The clock check keys (CRD ch.45 R45.6C.2, R45.6C.3): an invalid value refuses the launch.
    let clock_conf = crate::mm2::lp_clock_check::read_clock_conf(&ctx.conf)?;

    // Validate netid against compiled network configurations ("deny except config exists").
    let netid = ctx.netid();
    let net_cfg = match startup_net_config(netid) {
        Ok(net_cfg) => net_cfg,
        Err(err) => {
            let supported_desc: Vec<String> = SUPPORTED_NETIDS
                .iter()
                .filter_map(|&id| net_config_for(id).map(|cfg| format!("  netid {} — {}", id, cfg.network_name())))
                .collect();
            if netid == 0 {
                error!(
                    "No 'netid' specified in MM2.json. You must set a supported network ID.\nSupported networks:\n{}",
                    supported_desc.join("\n")
                );
            } else {
                error!(
                    "Unsupported netid {}: no compiled configuration.\nSupported networks:\n{}",
                    netid,
                    supported_desc.join("\n")
                );
            }
            return Err(err);
        },
    };
    info!("Network: {} (netid {})", net_cfg.network_name(), netid);

    // The clock check runs after the resolver is installed and before the wallet is opened, so before the peer-to-peer
    // layer and the resumption of running swaps (CRD ch.45 R45.6C.6 item 1).
    crate::mm2::lp_clock_check::startup_clock_check(&ctx, &clock_conf).await?;

    // Recognise the three forms of the configured `passphrase` field (R26):
    // absent/null, an encrypted envelope object, or a plaintext mnemonic string.
    let passphrase_form = parse_passphrase_form(&ctx.conf)?;

    // Resolve the signing-identity seed from the startup wallet handshake per the
    // R27 decision matrix. On native targets this consults the on-disk wallet
    // store (load-and-use on re-login, generate/first-save/import, or confirm); on
    // WASM there is no store, so only the anonymous and legacy-plaintext rows apply.
    #[cfg(not(target_arch = "wasm32"))]
    let resolved_seed = {
        let wallet_name = ctx.conf["wallet_name"].as_str();
        let wallet_password = ctx.conf["wallet_password"].as_str();
        crate::mm2::lp_wallet::initialize_wallet_passphrase(&ctx, passphrase_form, wallet_name, wallet_password)
            .await
            .map_err(|e| MmError::new(MmInitError::WalletError(e.to_string())))?
    };
    #[cfg(target_arch = "wasm32")]
    let resolved_seed = match passphrase_form {
        PassphraseForm::Absent => None,
        PassphraseForm::Plaintext(seed) => Some(seed),
        PassphraseForm::Encrypted(_) => {
            return MmError::err(MmInitError::WalletError(
                "An encrypted passphrase requires the native wallet store and is unsupported on this target"
                    .to_string(),
            ));
        },
    };

    // Identity invariant (R28): every resolved plaintext seed — including the pure
    // re-login load-and-use path — initialises the node's signing identity. Only
    // the anonymous row leaves the node without an identity. Per R45.4.8 this is
    // the single startup site that consumes the resolved seed, so `enable_hd`
    // selects the key-pair policy here for every resolved-seed path: a truthy
    // `enable_hd` binds the seed to a global-HD account, otherwise to the
    // baseline Iguana single-key context.
    if let Some(passphrase) = resolved_seed {
        if ctx.enable_hd() {
            CryptoCtx::init_with_global_hd_account(ctx.clone(), &passphrase).mm_err(Into::into)?;
        } else {
            CryptoCtx::init_with_iguana_passphrase(ctx.clone(), &passphrase).mm_err(Into::into)?;
        }
    }
    lp_init_continue(ctx.clone()).await?;

    let ctx_id = ctx.ffi_handle().map_to_mm(MmInitError::Internal)?;

    // Native `spawn_rpc` binds a real TCP listener and can fail (port in use,
    // permission denied, ...); CRD ch.45 R45.7.1 requires that surface as a clean
    // launch error, not a panic, so it now returns a `Result`. The WASM build
    // never binds a socket (in-process channel bridge only) and keeps its
    // existing infallible signature.
    #[cfg(not(target_arch = "wasm32"))]
    spawn_rpc(ctx_id).map_to_mm(MmInitError::Internal)?;
    #[cfg(target_arch = "wasm32")]
    spawn_rpc(ctx_id);
    #[cfg(all(unix, not(target_arch = "wasm32")))]
    if let Err(err) =
        crate::mm2::rpc::streaming_activations::shutdown_signal::install_shutdown_signal_listener(ctx.clone())
    {
        warn!("Could not install shutdown-signal listener: {}", err);
    }
    let ctx_c = ctx.clone();
    spawn(async move {
        if let Err(err) = ctx_c.init_metrics() {
            warn!("Couldn't initialize metrics system: {}", err);
        }
    });
    // In the mobile version we might depend on `lp_init` staying around until the context stops.
    loop {
        if ctx.is_stopping() {
            break;
        };
        Timer::sleep(0.2).await
    }

    // The stop signal was observed. Swaps stop by task-scope cancellation / the swap shutdown channel; here
    // the registry's strong handles are dropped in one step, without waiting for the swap count (CRD ch.51 R58A).
    clear_running_swaps(&ctx);
    Ok(())
}

/// Reads `dns_resolver` from the configuration and installs the resolver of its mode: the node's start-up marks the node as started first, so
/// that a lookup before the installation is caught (CRD ch.45 R45.6B.8 item 3). A later start in the same process
/// installs its own resolver. A browser build leaves every lookup to the browser and ignores the key (R45.6B.1).
#[cfg(not(target_arch = "wasm32"))]
fn install_dns_resolver(conf: &json::Value) -> MmInitResult<()> {
    use common::dns_resolver::{self, DNS_RESOLVER_KEY};

    let mode = dns_resolver::parse_dns_resolver(conf.get(DNS_RESOLVER_KEY)).map_to_mm(|e| {
        MmInitError::ErrorDeserializingConfig {
            field: DNS_RESOLVER_KEY.to_owned(),
            error: e.to_string(),
        }
    })?;
    dns_resolver::mark_node_started();
    dns_resolver::install(&mode).map_to_mm(MmInitError::Internal)
}

async fn kick_start(ctx: MmArc) -> MmInitResult<()> {
    let mut coins_needed_for_kick_start = swap_kick_starts(ctx.clone())
        .await
        .map_to_mm(MmInitError::SwapsKickStartError)?;
    coins_needed_for_kick_start.extend(
        orders_kick_start(&ctx)
            .await
            .map_to_mm(MmInitError::OrdersKickStartError)?,
    );
    let mut lock = ctx
        .coins_needed_for_kick_start
        .lock()
        .map_to_mm(|poison| MmInitError::Internal(poison.to_string()))?;
    *lock = coins_needed_for_kick_start;
    Ok(())
}

/// What the node records from the swarm on every poll: the P2P gauges, and the send queue pressure level that the
/// maker outbox reads (CRD ch.32 §32.9B R-MP2 item 2, R-MP5).
pub(crate) struct SwarmPollRecorder {
    ctx: MmArc,
    relay_queue_signal: Arc<RelayQueueSignal>,
    /// The send queue gauges walk all connections, so they are recorded at most once per interval.
    last_send_queue_gauges_ms: AtomicU64,
}

impl SwarmPollRecorder {
    pub(crate) fn new(ctx: MmArc, relay_queue_signal: Arc<RelayQueueSignal>) -> Self {
        SwarmPollRecorder {
            ctx,
            relay_queue_signal,
            last_send_queue_gauges_ms: AtomicU64::new(0),
        }
    }

    pub(crate) fn record(&self, behaviour: &AtomicDexBehaviour) {
        mm_gauge!(
            self.ctx.metrics,
            "p2p.connected_relays.len",
            behaviour.connected_relays_len() as i64
        );
        mm_gauge!(
            self.ctx.metrics,
            "p2p.relay_mesh.len",
            behaviour.relay_mesh_len() as i64
        );
        let (period, received_msgs) = behaviour.received_messages_in_period();
        mm_gauge!(
            self.ctx.metrics,
            "p2p.received_messages.period_in_secs",
            period.as_secs() as i64
        );

        mm_gauge!(self.ctx.metrics, "p2p.received_messages.count", received_msgs as i64);

        let connected_peers_count = behaviour.connected_peers_len();

        mm_gauge!(
            self.ctx.metrics,
            "p2p.connected_peers.count",
            connected_peers_count as i64
        );

        self.relay_queue_signal
            .raised
            .store(behaviour.relay_queue_signal(), Ordering::Relaxed);
        self.relay_queue_signal
            .raised_count
            .store(behaviour.queue_signals_raised(), Ordering::Relaxed);

        let now = now_ms();
        let last = self.last_send_queue_gauges_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= SEND_QUEUE_GAUGES_INTERVAL_MS
            && self
                .last_send_queue_gauges_ms
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            let queues = behaviour.send_queue_snapshot();
            mm_gauge!(self.ctx.metrics, "p2p.send_queue.len", queues.queued as i64);
            mm_gauge!(
                self.ctx.metrics,
                "p2p.send_queue.max_per_peer",
                queues.max_per_connection as i64
            );
            mm_gauge!(self.ctx.metrics, "p2p.send_queue.dropped.count", queues.dropped as i64);
            // The dropped share of a recent window and the longest series of counting windows (CRD ch.32 §32.9B
            // R-MP5, ch.28 §28.9B RQ1 items 6 and 8).
            mm_gauge!(
                self.ctx.metrics,
                "p2p.send_queue.window_share.max",
                queues.max_window_share_percent as i64
            );
            mm_gauge!(
                self.ctx.metrics,
                "p2p.send_queue.drop_series.max",
                i64::from(queues.max_drop_series)
            );
            // Peer values dropped as malformed by the decoding bounds (CRD ch.28 R16a).
            mm_gauge!(
                self.ctx.metrics,
                "p2p.payload.malformed",
                dropped_peer_values().min(i64::MAX as u64) as i64
            );
            // The hostname lookups since the resolver was installed (CRD ch.45 R45.6B.10).
            #[cfg(not(target_arch = "wasm32"))]
            {
                if let Some(dns) = common::dns_resolver::gauges() {
                    mm_gauge!(self.ctx.metrics, "dns.lookups.count", dns.lookups as i64);
                    mm_gauge!(self.ctx.metrics, "dns.failures.count", dns.failures as i64);
                    mm_gauge!(self.ctx.metrics, "dns.stale_served.count", dns.stale_served as i64);
                    mm_gauge!(
                        self.ctx.metrics,
                        "dns.last_known.entries",
                        dns.last_known_entries as i64
                    );
                }
            }
        }
    }
}

/// The secret a relay's libp2p identity is made of: the SHA-256 of the node key's private key (CRD ch.28 R19,
/// ch.05 R45 item 6). Under a global-HD login the node key is the internal key; under an iguana login it is the
/// hash of the passphrase, and the value is the same as before.
pub(crate) fn relay_p2p_identity_secret(ctx: &MmArc) -> [u8; 32] {
    sha256(&*ctx.secp256k1_key_pair().private().secret).take()
}

async fn init_p2p(ctx: MmArc) -> P2PResult<()> {
    let i_am_seed = ctx.conf["i_am_seed"].as_bool().unwrap_or(false);
    if allow_private_addresses(&ctx) {
        warn!(
            "'p2p_allow_private_addresses' is set: peer addresses that are not globally routable are accepted. \
             This setting is for private test networks only, not for production"
        );
    }

    if i_am_seed && ctx.secp256k1_key_pair.as_option().is_none() {
        return MmError::err(P2PInitError::Internal(
            "i_am_seed requires an initialized signing identity".to_owned(),
        ));
    }

    let seednodes = seednodes(&ctx)?;

    // Written from the swarm poll, read by the maker outbox (CRD ch.32 §32.9B R-MP2 item 2).
    let relay_queue_signal = Arc::new(RelayQueueSignal::default());
    let force_p2p_key = if i_am_seed {
        Some(relay_p2p_identity_secret(&ctx))
    } else {
        None
    };

    let node_type = if i_am_seed {
        relay_node_type(&ctx).await?
    } else {
        light_node_type(&ctx)?
    };

    let recorder = SwarmPollRecorder::new(ctx.clone(), relay_queue_signal.clone());
    let spawn_result = spawn_gossipsub(force_p2p_key, spawn_boxed, seednodes, node_type, move |swarm| {
        recorder.record(swarm.behaviour())
    })
    .await;
    let (cmd_tx, event_rx, peer_id, p2p_abort) = spawn_result?;
    let mut p2p_abort = Some(p2p_abort);
    ctx.on_stop(Box::new(move || {
        if let Some(handle) = p2p_abort.take() {
            handle.abort();
        }
        Ok(())
    }));
    ctx.peer_id.pin(peer_id.to_string()).map_to_mm(P2PInitError::Internal)?;
    let p2p_context = P2PContext::new(cmd_tx).with_relay_queue_signal(relay_queue_signal);
    p2p_context.store_to_mm_arc(&ctx);
    subscribe_to_own_peer_healthcheck_topic(&ctx, &peer_id.to_string());
    spawn(p2p_event_process_loop(ctx.weak(), event_rx, i_am_seed));

    Ok(())
}

fn resolve_bootstrap_relays<F>(
    conf: &json::Value,
    netid: u16,
    p2p_in_memory: bool,
    registry_seednodes: F,
) -> P2PResult<Vec<RelayAddress>>
where
    F: FnOnce(u16) -> P2PResult<Vec<RelayAddress>>,
{
    if conf["seednodes"].is_null() {
        if p2p_in_memory {
            // If the network is in memory, there is no need to use default seednodes.
            info!("P2P in-memory network selected; no seednodes will be used");
            return Ok(Vec::new());
        }
        let seednodes = registry_seednodes(netid)?;
        if seednodes.is_empty() {
            warn!(
                "No default P2P seednodes configured for netid {}; relay discovery will rely on already known peers",
                netid
            );
        } else {
            info!(
                "Using {} default P2P seednodes for netid {}: {:?}",
                seednodes.len(),
                netid,
                seednodes
            );
        }
        return Ok(seednodes);
    }

    let seednodes: Vec<RelayAddress> =
        json::from_value(conf["seednodes"].clone()).map_to_mm(|e| P2PInitError::ErrorDeserializingConfig {
            field: "seednodes".to_owned(),
            error: e.to_string(),
        })?;
    if seednodes.is_empty() {
        warn!("The 'seednodes' config field is present but empty; relay discovery may not find peers");
    } else {
        info!("Using {} P2P seednodes from config: {:?}", seednodes.len(), seednodes);
    }
    Ok(seednodes)
}

fn seednodes(ctx: &MmArc) -> P2PResult<Vec<RelayAddress>> {
    resolve_bootstrap_relays(&ctx.conf, ctx.netid(), ctx.p2p_in_memory(), default_seednodes)
}

#[cfg(target_arch = "wasm32")]
async fn relay_node_type(ctx: &MmArc) -> P2PResult<NodeType> {
    if ctx.p2p_in_memory() {
        return relay_in_memory_node_type(ctx);
    }
    MmError::err(P2PInitError::WasmNodeCannotBeSeed)
}

#[cfg(not(target_arch = "wasm32"))]
async fn relay_node_type(ctx: &MmArc) -> P2PResult<NodeType> {
    if ctx.p2p_in_memory() {
        return relay_in_memory_node_type(ctx);
    }

    let netid = ctx.netid();
    let ip = myipaddr(ctx.clone())
        .await
        .map_to_mm(P2PInitError::ErrorGettingMyIpAddr)?;
    let network_ports = lp_network_ports(netid).mm_err(Into::into)?;
    let wss_certs = wss_certs(ctx)?;
    if wss_certs.is_none() {
        const WARN_MSG: &str = r#"Please note TLS private key and certificate are not specified.
To accept P2P WSS connections, please pass 'wss_certs' to the config.
Example:    "wss_certs": { "server_priv_key": "/path/to/key.pem", "certificate": "/path/to/cert.pem" }"#;
        warn!("{}", WARN_MSG);
    }

    Ok(NodeType::Relay {
        ip,
        network_ports,
        wss_certs,
        resolve_peer_hostnames: resolve_peer_hostnames(ctx),
        allow_private_addresses: allow_private_addresses(ctx),
    })
}

/// The configuration flag `p2p_resolve_peer_hostnames` (default `true`): whether the node looks up the hostnames that
/// peers hand out and keeps the answers it gives to the accepted form (CRD ch.28 R8c items 7, 9 and 10, decision BH).
fn resolve_peer_hostnames(ctx: &MmArc) -> bool { ctx.conf["p2p_resolve_peer_hostnames"].as_bool().unwrap_or(true) }

/// The configuration flag `p2p_allow_private_addresses` (default `false`): whether the node accepts peer addresses
/// that are not globally routable, for private test networks (CRD ch.28 R8c item 8, decision BH).
fn allow_private_addresses(ctx: &MmArc) -> bool { ctx.conf["p2p_allow_private_addresses"].as_bool().unwrap_or(false) }

fn relay_in_memory_node_type(ctx: &MmArc) -> P2PResult<NodeType> {
    let port = ctx
        .p2p_in_memory_port()
        .or_mm_err(|| P2PInitError::FieldNotFoundInConfig {
            field: "p2p_in_memory_port".to_owned(),
        })?;
    Ok(NodeType::RelayInMemory { port })
}

fn light_node_type(ctx: &MmArc) -> P2PResult<NodeType> {
    if ctx.p2p_in_memory() {
        return Ok(NodeType::LightInMemory);
    }

    let netid = ctx.netid();
    let network_ports = lp_network_ports(netid).mm_err(Into::into)?;
    Ok(NodeType::Light {
        network_ports,
        resolve_peer_hostnames: resolve_peer_hostnames(ctx),
        allow_private_addresses: allow_private_addresses(ctx),
    })
}

/// Returns non-empty vector of keys/certs or an error.
#[cfg(not(target_arch = "wasm32"))]
fn extract_cert_from_file<T, P>(path: PathBuf, parser: P, expected_format: String) -> P2PResult<Vec<T>>
where
    P: Fn(&mut dyn io::BufRead) -> Result<Vec<T>, ()>,
{
    let certfile = fs::File::open(path.as_path()).map_to_mm(|e| P2PInitError::ErrorReadingCertFile {
        path: path.clone(),
        error: e.to_string(),
    })?;
    let mut reader = io::BufReader::new(certfile);
    match parser(&mut reader) {
        Ok(certs) if certs.is_empty() => MmError::err(P2PInitError::InvalidWssCert { path, expected_format }),
        Ok(certs) => Ok(certs),
        Err(_) => MmError::err(P2PInitError::InvalidWssCert { path, expected_format }),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn wss_certs(ctx: &MmArc) -> P2PResult<Option<WssCerts>> {
    use rustls_pemfile as pemfile;

    // Parsers return raw DER bytes: libp2p's websocket TLS types take plain `Vec<u8>`.
    fn pkcs8_keys(r: &mut dyn io::BufRead) -> Result<Vec<Vec<u8>>, ()> {
        pemfile::pkcs8_private_keys(r)
            .map(|k| k.map(|k| k.secret_pkcs8_der().to_vec()).map_err(|_| ()))
            .collect()
    }
    fn rsa_keys(r: &mut dyn io::BufRead) -> Result<Vec<Vec<u8>>, ()> {
        pemfile::rsa_private_keys(r)
            .map(|k| k.map(|k| k.secret_pkcs1_der().to_vec()).map_err(|_| ()))
            .collect()
    }
    fn cert_chain(r: &mut dyn io::BufRead) -> Result<Vec<Vec<u8>>, ()> {
        pemfile::certs(r)
            .map(|c| c.map(|c| c.as_ref().to_vec()).map_err(|_| ()))
            .collect()
    }

    #[derive(Deserialize)]
    struct WssCertsInfo {
        server_priv_key: PathBuf,
        certificate: PathBuf,
    }

    if ctx.conf["wss_certs"].is_null() {
        return Ok(None);
    }
    let certs: WssCertsInfo =
        json::from_value(ctx.conf["wss_certs"].clone()).map_to_mm(|e| P2PInitError::ErrorDeserializingConfig {
            field: "wss_certs".to_owned(),
            error: e.to_string(),
        })?;

    // First, try to extract the all PKCS8 private keys
    let mut server_priv_keys = extract_cert_from_file(
        certs.server_priv_key.clone(),
        pkcs8_keys,
        "Private key, DER-encoded ASN.1 in either PKCS#8 or PKCS#1 format".to_owned(),
    )
    // or try to extract all PKCS1 private keys
    .or_else(|_| {
        extract_cert_from_file(
            certs.server_priv_key.clone(),
            rsa_keys,
            "Private key, DER-encoded ASN.1 in either PKCS#8 or PKCS#1 format".to_owned(),
        )
    })?;
    // `extract_cert_from_file` returns either non-empty vector or an error.
    let server_priv_key = server_priv_keys.remove(0);

    let certs = extract_cert_from_file(
        certs.certificate,
        cert_chain,
        "Certificate, DER-encoded X.509 format".to_owned(),
    )?;
    Ok(Some(WssCerts { server_priv_key, certs }))
}

#[cfg(test)]
mod tests {
    use super::{default_seednodes, default_seednodes_from_strings, parse_passphrase_form, resolve_bootstrap_relays,
                startup_net_config, validate_netid_range, validate_node_hold_settings,
                validate_wc_session_persistence, MmInitError, P2PInitError, PassphraseForm};
    #[cfg(not(target_arch = "wasm32"))]
    use crate::mm2::lp_network::lp_network_ports;
    #[cfg(not(target_arch = "wasm32"))] use mm2_p2p::NetworkInfo;
    use mm2_p2p::RelayAddress;
    use serde_json::json;

    #[cfg(not(target_arch = "wasm32"))]
    fn dbdir_for_test(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "kdf-dbdir-migration-{}-{}-{}",
            tag,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The two production steps in the node's order: check before the `MM2.db` migrations, `migrate_db` after them.
    #[cfg(not(target_arch = "wasm32"))]
    fn run_dbdir_file_steps(dbdir: &std::path::Path) -> super::MmInitResult<()> {
        let found = super::check_dbdir_migration_file(dbdir)?;
        super::migrate_db(dbdir, found)
    }

    /// CRD ch.44 T44.9B.1: an empty directory ends with the 8 bytes of the value 1.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn dbdir_migration_file_is_created_with_value_one() {
        let dir = dbdir_for_test("fresh");
        run_dbdir_file_steps(&dir).unwrap();
        assert_eq!(std::fs::read(dir.join(".migration")).unwrap(), 1u64.to_le_bytes());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// CRD ch.44 T44.9B.2: files of the wrong length end as the 8-byte value 1.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn dbdir_migration_file_of_wrong_length_is_replaced_with_value_one() {
        let cases: [&[u8]; 5] = [b"", &[1], &[1, 0, 0, 0, 0, 0, 0], &[1, 0, 0, 0, 0, 0, 0, 0, 0], b"1\n"];
        for (i, content) in cases.iter().enumerate() {
            let dir = dbdir_for_test(&format!("len{i}"));
            std::fs::write(dir.join(".migration"), content).unwrap();
            run_dbdir_file_steps(&dir).unwrap();
            assert_eq!(
                std::fs::read(dir.join(".migration")).unwrap(),
                1u64.to_le_bytes(),
                "case {i}"
            );
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// An all-zero 8-byte file counts as 0 and ends as the value 1 (CRD ch.44 R44.9B.4 item 1).
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn dbdir_migration_file_of_zero_is_replaced_with_value_one() {
        let dir = dbdir_for_test("zero");
        std::fs::write(dir.join(".migration"), 0u64.to_le_bytes()).unwrap();
        run_dbdir_file_steps(&dir).unwrap();
        assert_eq!(std::fs::read(dir.join(".migration")).unwrap(), 1u64.to_le_bytes());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// CRD ch.44 T44.9B.3: the 8-byte value 1 stays byte for byte.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn dbdir_migration_file_of_value_one_stays() {
        let dir = dbdir_for_test("one");
        std::fs::write(dir.join(".migration"), 1u64.to_le_bytes()).unwrap();
        run_dbdir_file_steps(&dir).unwrap();
        assert_eq!(std::fs::read(dir.join(".migration")).unwrap(), 1u64.to_le_bytes());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// CRD ch.44 T44.9B.4: a value above 1 refuses the start with an error naming both values and leaves the file
    /// unchanged. The refusal comes from the read step alone, which runs before the `MM2.db` migrations; the
    /// file is only written by the separate write step after them.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn dbdir_migration_file_above_known_value_is_refused_and_left_unchanged() {
        for value in [2u64, u64::MAX] {
            let dir = dbdir_for_test("newer");
            std::fs::write(dir.join(".migration"), value.to_le_bytes()).unwrap();
            let err = super::check_dbdir_migration_file(&dir).unwrap_err();
            assert!(matches!(
                err.get_inner(),
                MmInitError::DbDirMigrationNewerThanBuild { path, found, known: 1 }
                    if *found == value && path == &dir.join(".migration")
            ));
            let text = err.get_inner().to_string();
            assert_eq!(
                text,
                format!(
                    "The file {:?} in the database directory was written by a newer version: it holds the value {}, \
                     this build knows up to the value 1. Use that newer version.",
                    dir.join(".migration"),
                    value
                )
            );
            assert!(run_dbdir_file_steps(&dir).is_err());
            assert_eq!(std::fs::read(dir.join(".migration")).unwrap(), value.to_le_bytes());
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// CRD ch.44 T44.9B.5: a write that cannot succeed (a directory at the file name) gives the database-migration
    /// error and no panic.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn dbdir_migration_file_write_failure_is_an_error_not_a_panic() {
        let dir = dbdir_for_test("dirname");
        std::fs::create_dir(dir.join(".migration")).unwrap();
        let err = run_dbdir_file_steps(&dir).unwrap_err();
        assert!(matches!(err.get_inner(), MmInitError::ErrorDbMigrating(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// CRD ch.44 T44.9B.5: a read-only file holding the value 1 fails the start cleanly. Skipped when the tests run
    /// as a user that can write read-only files anyway.
    #[cfg(unix)]
    #[test]
    fn dbdir_migration_file_read_only_is_an_error_not_a_panic() {
        use std::os::unix::fs::PermissionsExt;
        let dir = dbdir_for_test("readonly");
        let path = dir.join(".migration");
        std::fs::write(&path, 1u64.to_le_bytes()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        let err = run_dbdir_file_steps(&dir).unwrap_err();
        assert!(matches!(err.get_inner(), MmInitError::ErrorDbMigrating(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A failed set-up of the encrypted P2P transport reaches the launch as a start-up error that names the cause.
    #[test]
    fn noise_set_up_failure_is_a_p2p_start_up_error() {
        let err = P2PInitError::from(mm2_p2p::AdexBehaviourError::NoiseConfig("key failure".to_owned()));
        assert!(matches!(&err, P2PInitError::NoiseConfig(text) if text == "key failure"));
        let init: MmInitError = err.into();
        assert!(matches!(init, MmInitError::P2PError(P2PInitError::NoiseConfig(_))));
    }

    /// CRD ch.45 T45.16 at the node's start-up: every invalid `dns_resolver` value refuses the launch with a clean
    /// configuration error that names the key, and installs nothing.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn invalid_dns_resolver_values_refuse_the_launch_cleanly() {
        use super::install_dns_resolver;
        let nine: Vec<String> = (1..=9).map(|n| format!("192.0.2.{}", n)).collect();
        let invalid = [
            json!("Google"),
            json!(""),
            json!("192.0.2.53"),
            json!([]),
            json!([""]),
            json!(["dns.example.com"]),
            json!(["192.0.2.53:0"]),
            json!(["192.0.2.53:65536"]),
            json!([53]),
            json!(nine),
            json!(true),
            json!(5),
            json!({}),
        ];
        let _guard = common::dns_resolver::lock_resolver_for_test();
        for value in invalid {
            let err = install_dns_resolver(&json!({ "dns_resolver": value })).unwrap_err();
            assert!(
                matches!(
                    err.get_inner(),
                    MmInitError::ErrorDeserializingConfig { field, error } if field == "dns_resolver" && error.contains("dns_resolver")
                ),
                "{}: {:?}",
                value,
                err
            );
            assert!(common::dns_resolver::installed_mode().is_none(), "{}", value);
        }
    }

    /// A valid value installs the matching mode, and the start-up line is logged once per installation (R45.6B.7,
    /// R45.6B.8): a second start in the process replaces the resolver.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_valid_dns_resolver_value_installs_its_mode_and_logs_one_line() {
        use super::install_dns_resolver;
        use common::dns_resolver::{installed_mode, startup_lines_logged, DnsMode};
        let _guard = common::dns_resolver::lock_resolver_for_test();
        let cases = [
            (json!({}), DnsMode::System),
            (json!({ "dns_resolver": null }), DnsMode::System),
            (json!({ "dns_resolver": "google" }), DnsMode::Google),
            (json!({ "dns_resolver": "system" }), DnsMode::System),
            (
                json!({ "dns_resolver": ["192.0.2.53:5353", "[2001:db8::53]"] }),
                DnsMode::Fixed(vec![
                    "192.0.2.53:5353".parse().unwrap(),
                    "[2001:db8::53]:53".parse().unwrap(),
                ]),
            ),
        ];
        for (conf, mode) in cases {
            let lines_before = startup_lines_logged();
            install_dns_resolver(&conf).unwrap();
            assert_eq!(installed_mode(), Some(mode), "{}", conf);
            assert_eq!(startup_lines_logged(), lines_before + 1, "{}", conf);
        }
    }

    #[test]
    fn passphrase_absent_is_absent_form() {
        let conf = json!({});
        let form = parse_passphrase_form(&conf).expect("passphrase resolution should succeed");
        assert!(matches!(form, PassphraseForm::Absent));

        let null_conf = json!({ "passphrase": null });
        let form = parse_passphrase_form(&null_conf).expect("passphrase resolution should succeed");
        assert!(matches!(form, PassphraseForm::Absent));
    }

    #[test]
    fn passphrase_unexpected_types_refuse_cleanly() {
        let num_conf = json!({ "passphrase": 1 });
        let err = parse_passphrase_form(&num_conf).unwrap_err();
        assert!(matches!(
            err.get_inner(),
            MmInitError::ErrorDeserializingConfig { field, .. } if field == "passphrase"
        ));

        let bool_conf = json!({ "passphrase": true });
        let err = parse_passphrase_form(&bool_conf).unwrap_err();
        assert!(matches!(
            err.get_inner(),
            MmInitError::ErrorDeserializingConfig { field, .. } if field == "passphrase"
        ));
    }

    #[test]
    fn malformed_passphrase_envelope_refuses_cleanly() {
        let conf = json!({ "passphrase": { "foo": "bar" } });
        let err = parse_passphrase_form(&conf).unwrap_err();
        assert!(matches!(
            err.get_inner(),
            MmInitError::ErrorDeserializingConfig { field, .. } if field == "passphrase"
        ));
    }

    #[test]
    fn empty_string_passphrase_is_plaintext() {
        let conf = json!({ "passphrase": "" });
        let form = parse_passphrase_form(&conf).expect("passphrase resolution should succeed");
        assert!(matches!(form, PassphraseForm::Plaintext(s) if s.is_empty()));
    }

    #[test]
    fn well_formed_envelope_is_encrypted_form() {
        let envelope = crypto::encrypt_mnemonic(
            "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about",
            "pw",
        )
        .unwrap();
        let conf = json!({ "passphrase": serde_json::to_value(&envelope).unwrap() });
        let form = parse_passphrase_form(&conf).expect("passphrase resolution should succeed");
        assert!(matches!(form, PassphraseForm::Encrypted(_)));
    }

    #[test]
    fn out_of_range_netid_refuses_cleanly() {
        let conf = json!({ "netid": u16::MAX as u64 + 1 });
        let err = validate_netid_range(&conf).unwrap_err();
        assert!(matches!(
            err.get_inner(),
            MmInitError::ErrorDeserializingConfig { field, .. } if field == "netid"
        ));
    }

    /// CRD ch.22 §22.5.1: an invalid `wc_session_persistence` refuses the launch with a configuration error that
    /// names the setting; absent, `null`, `open` and `none` pass.
    #[test]
    fn invalid_wc_session_persistence_refuses_the_launch() {
        for conf in [
            json!({ "wc_session_persistence": "encrypted" }),
            json!({ "wc_session_persistence": "bogus" }),
            json!({ "wc_session_persistence": 7 }),
        ] {
            let err = validate_wc_session_persistence(&conf).unwrap_err();
            assert!(
                matches!(
                    err.get_inner(),
                    MmInitError::ErrorDeserializingConfig { field, error }
                        if field == "wc_session_persistence" && error.contains("wc_session_persistence")
                ),
                "{conf}"
            );
        }
    }

    #[test]
    fn valid_wc_session_persistence_passes() {
        for conf in [
            json!({}),
            json!({ "wc_session_persistence": null }),
            json!({ "wc_session_persistence": "open" }),
            json!({ "wc_session_persistence": "none" }),
        ] {
            assert!(validate_wc_session_persistence(&conf).is_ok(), "{conf}");
        }
    }

    /// CRD ch.64 T64.7 at the node's start-up: an invalid `node_hold_start_s` or `node_hold_cap_s` refuses the launch
    /// with a configuration error that names the key; absent, `null` and valid values pass.
    #[test]
    fn t64_7_invalid_node_hold_settings_refuse_the_launch() {
        for (conf, key) in [
            (json!({ "node_hold_start_s": 0 }), "node_hold_start_s"),
            (json!({ "node_hold_cap_s": -1 }), "node_hold_cap_s"),
            (json!({ "node_hold_start_s": 1.5 }), "node_hold_start_s"),
            (json!({ "node_hold_cap_s": "60" }), "node_hold_cap_s"),
            (
                json!({ "node_hold_start_s": 61, "node_hold_cap_s": 60 }),
                "node_hold_start_s",
            ),
        ] {
            let err = validate_node_hold_settings(&conf).unwrap_err();
            assert!(
                matches!(
                    err.get_inner(),
                    MmInitError::ErrorDeserializingConfig { field, error } if field == key && error.contains(key)
                ),
                "{conf}: {err:?}"
            );
        }
        for conf in [
            json!({}),
            json!({ "node_hold_start_s": null, "node_hold_cap_s": null }),
            json!({ "node_hold_start_s": 5, "node_hold_cap_s": 60 }),
        ] {
            assert!(validate_node_hold_settings(&conf).is_ok(), "{conf}");
        }
    }

    #[test]
    fn bootstrap_resolution_operator_seednodes_win_over_registry_fixture() {
        let conf = json!({ "seednodes": ["operator.seed.example", "198.51.100.20"] });
        let registry_seednodes = ["registry.seed.example", "203.0.113.7"];
        let actual = resolve_bootstrap_relays(&conf, 6133, false, |netid| {
            panic!(
                "registry fallback must not be consulted for netid {} when operator seednodes exist: {:?}",
                netid, registry_seednodes
            )
        })
        .expect("operator seednodes should parse");

        assert_eq!(actual, vec![
            RelayAddress::Dns("operator.seed.example".to_owned()),
            RelayAddress::IPv4("198.51.100.20".to_owned()),
        ]);
    }

    #[test]
    fn bootstrap_resolution_explicit_empty_seednodes_suppress_registry_fallback() {
        let conf = json!({ "seednodes": [] });
        let actual = resolve_bootstrap_relays(&conf, 6133, false, |_| {
            panic!("registry fallback must not be consulted when seednodes is explicitly empty")
        })
        .expect("explicit empty seednodes should be accepted");

        assert!(actual.is_empty());
    }

    #[test]
    fn bootstrap_resolution_absent_or_null_seednodes_use_registry_fallback() {
        let registry_seednodes = ["203.0.113.8", "registry.seed.example"];
        let omitted_conf = json!({});
        let null_conf = json!({ "seednodes": null });
        let expected = vec![
            RelayAddress::IPv4("203.0.113.8".to_owned()),
            RelayAddress::Dns("registry.seed.example".to_owned()),
        ];

        let omitted_actual = resolve_bootstrap_relays(&omitted_conf, 6133, false, |netid| {
            Ok(default_seednodes_from_strings(netid, &registry_seednodes))
        })
        .expect("omitted seednodes should use registry fallback");
        let null_actual = resolve_bootstrap_relays(&null_conf, 6133, false, |netid| {
            Ok(default_seednodes_from_strings(netid, &registry_seednodes))
        })
        .expect("null seednodes should use registry fallback");

        assert_eq!(omitted_actual, expected);
        assert_eq!(null_actual, expected);
    }

    #[test]
    fn bootstrap_resolution_empty_registry_fallback_is_allowed() {
        let conf = json!({});
        let actual = resolve_bootstrap_relays(&conf, 6133, false, |_| Ok(Vec::new()))
            .expect("empty registry fallback should not refuse startup");

        assert!(actual.is_empty());
    }

    #[test]
    fn bootstrap_resolution_in_memory_omits_registry_fallback() {
        let conf = json!({});
        let actual = resolve_bootstrap_relays(&conf, 6133, true, |_| {
            panic!("registry fallback must not be consulted for in-memory P2P")
        })
        .expect("in-memory P2P should resolve to no bootstrap relays");

        assert!(actual.is_empty());
    }

    #[test]
    fn registry_seednode_strings_accept_only_ipv4_or_dns_hosts() {
        let actual = default_seednodes_from_strings(6133, &[
            "203.0.113.9",
            "registry.seed.example",
            "/memory/123",
            "/ip4/203.0.113.9/tcp/9999",
        ]);

        assert_eq!(actual, vec![
            RelayAddress::IPv4("203.0.113.9".to_owned()),
            RelayAddress::Dns("registry.seed.example".to_owned()),
        ]);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn native_registry_hosts_use_netid_tcp_port_not_wss() {
        let netid = 6133;
        let registry_seednodes = ["203.0.113.10", "registry.seed.example"];
        let relays = resolve_bootstrap_relays(&json!({}), netid, false, |netid| {
            Ok(default_seednodes_from_strings(netid, &registry_seednodes))
        })
        .expect("registry fallback hosts should parse");
        let network_ports = lp_network_ports(netid).expect("netid should map to P2P ports");
        assert_ne!(network_ports.tcp, network_ports.wss);

        let network_info = NetworkInfo::Distributed { network_ports };
        let multiaddrs: Vec<String> = relays
            .iter()
            .map(|relay| {
                relay
                    .try_to_multiaddr(network_info)
                    .expect("registry host should normalize")
                    .to_string()
            })
            .collect();

        assert_eq!(multiaddrs, vec![
            format!("/ip4/203.0.113.10/tcp/{}", network_ports.tcp),
            format!("/dns/registry.seed.example/tcp/{}", network_ports.tcp),
        ]);
        assert!(!multiaddrs
            .iter()
            .any(|addr| addr.ends_with(&format!("/tcp/{}", network_ports.wss))));
    }

    #[test]
    fn startup_net_config_rejects_unknown_netid_before_seed_resolution() {
        let unsupported_netid = 9999;
        let err = startup_net_config(unsupported_netid)
            .err()
            .expect("unsupported netid should be rejected");
        assert!(matches!(
            err.get_inner(),
            MmInitError::UnsupportedNetId { netid, .. } if *netid == unsupported_netid
        ));

        let err = resolve_bootstrap_relays(&json!({}), unsupported_netid, false, default_seednodes)
            .expect_err("unknown netid must not resolve to an empty bootstrap list");
        assert!(matches!(
            err.get_inner(),
            P2PInitError::Internal(msg) if msg.contains("No compiled network configuration for netid 9999")
        ));
    }
}
