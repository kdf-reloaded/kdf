//! `lightwalletd` as the sole backend of a Light-mode ZHTLC coin (CRD ch.39 §39.11).
//!
//! A Light-mode shielded coin is served by exactly one backend: the configured
//! `light_wallet_d_servers`, speaking the lightwalletd gRPC compact-transaction-streamer
//! service (R39.11.1). No Electrum connection is opened on behalf of such a coin.
//!
//! The module has four parts:
//!
//! * [`decide_admission`] -- endpoint admission (R39.11.7a), a pure function over what
//!   `GetLightdInfo` reported, so the decision that keeps a wallet on its own chain can be tested
//!   without a network.
//! * [`LightwalletdBackend`] -- the ordered-failover client over the *admitted* endpoints, the
//!   single chain-height authority (R39.11.9) with its monotonic floor (R39.11.10), and every
//!   function of the R39.11.1 table.
//! * [`read_history`] -- the windowed, bisecting transparent-history reader (R39.11.4b).
//! * [`LightwalletdClient`] -- the first-class implementation of [`UtxoRpcClientOps`]
//!   (R39.11.4g) that the shared UTXO swap helpers reach through the trait.
//!
//! The generic address methods still refuse a P2SH query with a typed error, because the serving
//! node's address index returns an empty success for a script-hash address forever (R39.11.4d) and an
//! empty result there would read as "not spent". Swap-path HTLC spend and already-sent detection
//! live in the `htlc_index` child module, which probes both address forms and decides from what they
//! return.

mod htlc_index;

pub(crate) use htlc_index::{p2sh_hash_of, spend_proves_itself, DetectionLog, EvidenceUndetermined, FundingFound,
                            HtlcAddressing, HtlcIndexError, IndexEncoding, OutputRef, SentDecision, SentOutcome,
                            SpendDecision, SpendOutcome};

use super::z_coin_wallet_db::{dedupe_lightwalletd_endpoints, scrub_lightwalletd_text, ZCoinShieldedHistory};
use super::z_rpc::z_coin_grpc;
use super::ZcoinConsensusParams;
use crate::big_decimal_from_sat_unsigned;
use crate::node_health::{FailureOutcome, FailureReason, LeftOutCause, NodeFailure, NodeHealthBook, NodeHoldSettings,
                         NodeState};
use crate::node_url::lightwalletd_endpoint_label;
use crate::swap_evidence::{agree_toward_send, agree_with_tips, node_name, Agreement, SwapEvidencePolicy, Undetermined,
                           UndeterminedReason};
use crate::utxo::rpc_clients::{BlockHashOrHeight, EstimateFeeMethod, EstimateFeeMode, SpentOutputInfo,
                               UnspentConfirmation, UnspentInfo, UnspentMap, UtxoRpcClientOps, UtxoRpcError,
                               UtxoRpcFut, UtxoRpcResult};
use async_trait::async_trait;
use bigdecimal::BigDecimal;
use chain::{HeaderLayout, OutPoint, Transaction as UtxoTx};
use common::jsonrpc_client::{JsonRpcError, JsonRpcErrorType, JsonRpcRequest, JsonRpcRequestEnum, RpcRes};
use common::median;
use derive_more::Display;
use futures::compat::Future01CompatExt;
use futures::future::{join_all, BoxFuture};
use futures::lock::Mutex as AsyncMutex;
use futures::{FutureExt, StreamExt, TryFutureExt};
use keys::hash::H256;
use keys::Address;
use mm2_err_handle::prelude::*;
use parking_lot::Mutex;
use prost_14::Message as _;
use rpc::v1::types::{Bytes as BytesJson, Transaction as RpcTransaction, H256 as H256Json};
use serialization::serialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::error::Error as StdError;
use std::fmt;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tonic::Code;
use zcash_primitives::transaction::Transaction as ZTransaction;
use zcash_protocol::consensus::{BlockHeight, BranchId, NetworkType, NetworkUpgrade, Parameters};

/// How long an admission decision is trusted at most before the endpoints are probed again (R39.11.7a(g)). It ends
/// earlier when every admitted endpoint has failed ([`LightwalletdBackend::fresh_admission`]).
///
/// An endpoint can be upgraded, and a previously admitted one can fork away, so admission is never
/// cached for the coin's lifetime. Re-evaluation can only ever *narrow* a wallet's binding (see
/// [`decide_admission`]).
pub(crate) const ADMISSION_REEVALUATION_INTERVAL: Duration = Duration::from_secs(300);

/// Height window of one transparent-history request (R39.11.4b(a)). The probed server's failures
/// were confined to seven windows of this size over the whole test chain.
pub(crate) const TADDR_HISTORY_WINDOW_BLOCKS: u64 = 1_000;

/// Upper bound on a median-time-past window (R39.11.4f): each height is a separate request.
pub(crate) const MEDIAN_TIME_WINDOW_MAX: u64 = 64;

/// The transaction expiry delta the wallet sets explicitly on every transaction it builds (R39.11.8(e)). The
/// value is the one the transaction builder used up to the library upgrade (40 blocks); it is fixed here, not
/// taken from the library's per-branch default, so that a later upgrade of the library or of the consensus
/// branch cannot move the expiry or the staleness bound derived from it.
pub(crate) const BUILDER_EXPIRY_DELTA: u32 = 40;

/// The largest difference, in blocks, between the tips of the two endpoints of a pair for the spend and the
/// already-sent reads. ARRR and ZEC make a block about every 60 to 75 seconds, so two healthy endpoints that were
/// asked at the same moment are at most a block or two apart; 2 admits that. An endpoint three blocks (about three
/// minutes) or more behind is lagging and does not pair with a current one: its index may not hold a spend yet.
pub(crate) const SPEND_READ_MAX_TIP_GAP_BLOCKS: u64 = 2;

/// The largest difference, in blocks, between the tips of the two endpoints of a pair for the confirmation count.
/// The depth of a payment moves by one per block, so a pair a block or two apart still reaches the same decision
/// near the required depth; 2 keeps a lagging endpoint from pairing with a current one (ARRR and ZEC blocks come
/// about every 60 to 75 seconds).
pub(crate) const CONFIRMATION_MAX_TIP_GAP_BLOCKS: u64 = 2;

/// The largest difference, in blocks, between the tips of the two endpoints of a pair for the own-send expiry.
/// The expiry height is compared with each endpoint's tip; 2 blocks (about two to two and a half minutes on ARRR and
/// ZEC) is the lag two healthy endpoints can show.
pub(crate) const EXPIRY_MAX_TIP_GAP_BLOCKS: u64 = 2;

/// The largest difference, in blocks, between the tips of the two endpoints of a pair for the chain time of the
/// refund gate. The median time past of eleven blocks moves by one block interval (60 to 75 seconds) per block, so
/// 2 blocks bounds the difference of two healthy medians to about two and a half minutes.
pub(crate) const CHAIN_TIME_MAX_TIP_GAP_BLOCKS: u64 = 2;

/// How many undetermined steps are remembered to log each of them once (R100 item 9).
pub(crate) const UNDETERMINED_LOGGED_MAX: usize = 32;

const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// How often an activation evaluates the admission at most while no endpoint answers (status note of 2026-12-15 after
/// R39.11.31, item (e)).
const ACTIVATION_EVALUATIONS: usize = 3;

/// The time between the end of such an evaluation and the next one.
const ACTIVATION_EVALUATION_GAP: Duration = Duration::from_secs(2);

/// No evaluation of an activation begins later than this after the first one began.
const ACTIVATION_LAST_EVALUATION: Duration = Duration::from_secs(14);

const CALL_TIMEOUT: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------------------------

/// Why a lightwalletd operation failed. The variants that concern *which endpoints may be used*
/// are kept apart because activation reports them differently (R39.11.6).
#[derive(Clone, Debug, Display, PartialEq)]
pub enum LightwalletdError {
    #[display(fmt = "no lightwalletd endpoint is configured")]
    NoEndpoints,
    /// Every configured endpoint failed the server-information read.
    #[display(fmt = "every configured lightwalletd endpoint is unreachable: {}", _0)]
    AllUnreachable(String),
    /// At least one endpoint answered, and every one that did was excluded by admission.
    #[display(
        fmt = "every reachable lightwalletd endpoint was excluded by admission (they serve another chain or \
               branch, or are stale): {}",
        _0
    )]
    AllExcluded(String),
    /// A fresh wallet found no consensus-branch partition with a strict majority (R39.11.7a(e)).
    #[display(
        fmt = "fewer than two lightwalletd endpoints agree on a consensus branch, so none can be trusted as the \
               majority (observed branches: {})",
        _0
    )]
    NoBranchMajority(String),
    #[display(fmt = "{} failed on every admitted lightwalletd endpoint: {}", op, errors)]
    AllFailed { op: &'static str, errors: String },
    /// The service answered the broadcast with a failure; reproducing it elsewhere would hide the
    /// reason, so it is never retried on further endpoints (R39.11.4). `endpoint` is the host-only name of
    /// the endpoint that rejected it (R39.11.30).
    #[display(
        fmt = "lightwalletd endpoint {} rejected the transaction (code {}): {}",
        endpoint,
        code,
        message
    )]
    BroadcastRejected {
        endpoint: String,
        code: i32,
        message: String,
    },
    /// The tip read cannot be corroborated against what this activation already saw (R39.11.11).
    #[display(
        fmt = "the lightwalletd chain tip {} is more than {} blocks behind height {} already observed; refusing to \
               build against a height that cannot be corroborated",
        tip,
        BUILDER_EXPIRY_DELTA,
        observed
    )]
    StaleTip { tip: u64, observed: u64 },
    #[display(fmt = "{} is not supported over lightwalletd: {}", op, reason)]
    Unsupported { op: &'static str, reason: &'static str },
    #[display(fmt = "invalid lightwalletd request: {}", _0)]
    InvalidRequest(String),
    /// The service explicitly answered "no such transaction" (as opposed to failing).
    #[display(fmt = "lightwalletd has no such transaction: {}", _0)]
    NoSuchTransaction(String),
}

impl LightwalletdError {
    fn into_rpc_error(self, method: &str) -> MmError<UtxoRpcError> {
        match self {
            LightwalletdError::AllUnreachable(_) | LightwalletdError::AllFailed { .. } => MmError::new(
                UtxoRpcError::Transport(lightwalletd_json_rpc_error(method, self.to_string())),
            ),
            other => MmError::new(UtxoRpcError::Internal(other.to_string())),
        }
    }
}

fn lightwalletd_json_rpc_error(method: &str, message: String) -> JsonRpcError {
    JsonRpcError {
        client_info: "lightwalletd".to_owned(),
        request: JsonRpcRequestEnum::Single(JsonRpcRequest {
            jsonrpc: "2.0".to_owned(),
            id: "0".to_owned(),
            method: method.to_owned(),
            params: Vec::new(),
        }),
        error: JsonRpcErrorType::Transport(message),
    }
}

/// How one endpoint failed one call.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum EndpointError {
    /// The attempt failed at transport level (R39.11.31(a)), for this reason of CRD ch.64 R64.3: the endpoint could not
    /// be reached, it timed out, or the attempt ended with one of the statuses of [`transport_reason`].
    Transport(FailureReason, String),
    /// The endpoint answered with an error status.
    Service(String),
    /// The endpoint explicitly answered "not found".
    NotFound(String),
    /// A service-level broadcast failure (`SendResponse.errorCode != 0`).
    Rejected { code: i32, message: String },
    /// The server's node answered an address read with its no-address-index message (R39.11.4i(e)). It
    /// carries the status as received. Not a serve failure of one transaction (R39.11.4b(c)).
    NoAddressIndex(String),
}

impl EndpointError {
    /// Why the attempt failed at transport level; `None` for an answer of the endpoint (R39.11.31(h)).
    fn transport_reason(&self) -> Option<FailureReason> {
        match self {
            EndpointError::Transport(reason, _) => Some(*reason),
            _ => None,
        }
    }
}

impl fmt::Display for EndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EndpointError::Transport(_, m) | EndpointError::Service(m) | EndpointError::NotFound(m) => f.write_str(m),
            EndpointError::Rejected { code, message } => write!(f, "rejected ({}): {}", code, message),
            EndpointError::NoAddressIndex(m) => write!(f, "the server's node keeps no address index: {}", m),
        }
    }
}

/// The node's message for a transparent-address read when it keeps no address index (R39.11.4i).
/// Matched case-insensitively, whatever the status code it arrives under.
pub(crate) const NO_ADDRESS_INDEX_MESSAGE: &str = "No information available for address";

pub(crate) fn mentions_no_address_index(text: &str) -> bool {
    text.to_lowercase().contains(&NO_ADDRESS_INDEX_MESSAGE.to_lowercase())
}

// ---------------------------------------------------------------------------------------------
// Byte order (R39.11.4c)
// ---------------------------------------------------------------------------------------------

/// `GetTransaction` takes the txid in **internal** (compact-block) byte order; every caller-facing
/// surface of this wallet uses the big-endian **display** order (R39.8.7a). These two functions are
/// the only conversion point.
pub(crate) fn txid_display_to_internal(display: &H256Json) -> [u8; 32] { display.reversed().0 }

pub(crate) fn txid_internal_to_display(internal: [u8; 32]) -> H256Json { H256Json::from(internal).reversed() }

// ---------------------------------------------------------------------------------------------
// Endpoint admission (R39.11.7a)
// ---------------------------------------------------------------------------------------------

/// What `GetLightdInfo` reported.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ServerInfo {
    pub chain_name: String,
    pub sapling_activation_height: u64,
    /// Hex, as the service sends it.
    pub consensus_branch_id: String,
    pub block_height: u64,
}

/// What admission learns about one reachable endpoint: its `GetLightdInfo` answer, and how far its
/// compact-block cache (`GetLatestBlock`) has got. The two come from different RPCs and disagree on
/// a lightwalletd whose cache is behind its node (R39.11.7a(j)).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AdmissionProbe {
    pub info: ServerInfo,
    /// The height `GetLatestBlock` reported, or the error it returned (an empty cache answers
    /// "Cache is empty" while `GetLightdInfo` succeeds).
    pub cache_height: Result<u64, String>,
}

/// How many blocks an endpoint may trail and still be admitted (R39.11.7a(j)): the builder's own
/// expiry delta, because a tip further behind than that is refused by the monotonic-tip rule
/// (R39.11.11) anyway. A tolerance below it would exclude endpoints the wallet can use; above it,
/// admit endpoints the wallet would then refuse.
pub(crate) const STALENESS_TOLERANCE_BLOCKS: u64 = BUILDER_EXPIRY_DELTA as u64;

/// The lower median of the node heights the endpoints report: the height most of them have reached.
/// With three or more endpoints a minority cannot move it; with two it is the lower one, so a lone
/// stale endpoint is never the reference that condemns a healthy one.
fn consensus_height(mut heights: Vec<u64>) -> Option<u64> {
    heights.sort_unstable();
    heights.get(heights.len().checked_sub(1)? / 2).copied()
}

/// Parses the service's hex consensus branch identifier (`76b809bb`, optionally `0x`-prefixed).
pub(crate) fn parse_branch_id(raw: &str) -> Option<u32> {
    let trimmed = raw.trim().trim_start_matches("0x");
    if trimmed.is_empty() || trimmed.len() > 8 {
        return None;
    }
    u32::from_str_radix(trimmed, 16).ok()
}

/// The consensus branch identifier the coin's configuration determines, and where that stops.
///
/// The expectation derived from configured upgrade heights is the *pre-upgrade* value for any
/// upgrade the configuration does not declare, so a check that applies it at every height admits
/// the stale fork and excludes the healthy chain (R39.11.7a). [`BranchSchedule::expected_at`]
/// therefore answers `None` at and above the **horizon** -- the activation height of the last
/// declared upgrade, when any later upgrade this build knows of is undeclared -- and the caller must
/// not exclude on a local expectation it does not have.
#[derive(Clone, Debug)]
pub(crate) struct BranchSchedule {
    params: ZcoinConsensusParams,
    /// `None`: the configuration declares every upgrade this build knows of, so it determines the
    /// branch at every height.
    horizon: Option<u32>,
}

/// Every upgrade this build maps, in activation order.
const KNOWN_UPGRADES: [NetworkUpgrade; 10] = [
    NetworkUpgrade::Overwinter,
    NetworkUpgrade::Sapling,
    NetworkUpgrade::Blossom,
    NetworkUpgrade::Heartwood,
    NetworkUpgrade::Canopy,
    NetworkUpgrade::Nu5,
    NetworkUpgrade::Nu6,
    NetworkUpgrade::Nu6_1,
    NetworkUpgrade::Nu6_2,
    NetworkUpgrade::Nu6_3,
];

impl BranchSchedule {
    pub(crate) fn from_params(params: &ZcoinConsensusParams) -> Self {
        let declared: Vec<Option<u32>> = KNOWN_UPGRADES
            .iter()
            .map(|nu| params.activation_height(*nu).map(u32::from))
            .collect();
        let last_declared = declared.iter().rposition(Option::is_some);
        let horizon = last_declared.and_then(|idx| {
            let undeclared_after = declared[idx + 1..].iter().any(Option::is_none);
            undeclared_after.then(|| declared[idx].unwrap_or(0))
        });
        // A configuration declaring nothing at all cannot determine anything.
        let horizon = if last_declared.is_none() { Some(0) } else { horizon };
        BranchSchedule {
            params: params.clone(),
            horizon,
        }
    }

    /// The branch identifier the configuration determines at `height`, or `None` when it does not.
    pub(crate) fn expected_at(&self, height: u64) -> Option<u32> {
        let height = u32::try_from(height).ok()?;
        if self.horizon.is_some_and(|horizon| height >= horizon) {
            return None;
        }
        Some(u32::from(BranchId::for_height(
            &self.params,
            BlockHeight::from_u32(height),
        )))
    }
}

/// The branch identifier of the last declared upgrade before Ironwood, or `None` when the
/// configuration declares no upgrade at all.
fn pre_ironwood_branch(params: &ZcoinConsensusParams) -> Option<u32> {
    let height = KNOWN_UPGRADES
        .iter()
        .filter(|nu| **nu != NetworkUpgrade::Nu6_3)
        .filter_map(|nu| params.activation_height(*nu))
        .max()?;
    Some(u32::from(BranchId::for_height(params, height)))
}

/// What the coin expects of an endpoint, from its own configuration.
#[derive(Clone, Debug)]
pub(crate) struct AdmissionPolicy {
    pub network: &'static str,
    pub sapling_activation_height: u64,
    pub schedule: BranchSchedule,
    /// The wall-clock time from which the Ironwood upgrade is in force, when this build or the
    /// coin configuration knows one. The authority for "an endpoint still on the pre-upgrade branch
    /// is stale" (R39.11.7a(h)); `None` means no such judgement can be made.
    pub ironwood_activation_time: Option<u32>,
    /// The branch identifier in force just before Ironwood: the one the last declared pre-Ironwood
    /// upgrade determines.
    pub pre_ironwood_branch: Option<u32>,
}

impl AdmissionPolicy {
    pub(crate) fn from_params(params: &ZcoinConsensusParams) -> Self {
        let network = match params.network_type_hint() {
            NetworkType::Main => "main",
            NetworkType::Test => "test",
            NetworkType::Regtest => "regtest",
        };
        AdmissionPolicy {
            network,
            sapling_activation_height: u64::from(params.sapling_activation_height),
            schedule: BranchSchedule::from_params(params),
            ironwood_activation_time: None,
            pre_ironwood_branch: pre_ironwood_branch(params),
        }
    }

    pub(crate) fn with_ironwood_activation_time(mut self, time: Option<u32>) -> Self {
        self.ironwood_activation_time = time;
        self
    }

    /// Whether the Ironwood activation time is known and has passed at `now_sec`.
    fn ironwood_active_at(&self, now_sec: u64) -> bool {
        self.ironwood_activation_time
            .is_some_and(|time| now_sec >= u64::from(time))
    }

    fn network_matches(&self, reported: &str) -> bool {
        let reported = reported.trim().to_ascii_lowercase();
        match self.network {
            "main" => reported == "main" || reported == "mainnet",
            "test" => reported == "test" || reported == "testnet",
            other => reported == other,
        }
    }
}

/// What the wallet database says about the chain the wallet follows.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct WalletBranchState {
    /// The wallet database holds scanned blocks.
    pub has_scanned_state: bool,
    /// The consensus branch identifier recorded alongside that scanned state.
    pub recorded: Option<u32>,
}

#[derive(Clone, Debug, Display, PartialEq)]
pub(crate) enum ExclusionReason {
    #[display(fmt = "reports network '{}', expected '{}'", reported, expected)]
    NetworkMismatch { reported: String, expected: String },
    #[display(fmt = "reports Sapling activation height {}, expected {}", reported, expected)]
    SaplingActivationMismatch { reported: u64, expected: u64 },
    #[display(fmt = "reports an unparseable consensus branch identifier '{}'", _0)]
    UnparseableBranchId(String),
    #[display(
        fmt = "reports branch {:08x} at height {}, the coin configuration requires {:08x}",
        reported,
        at_height,
        expected
    )]
    ConfigBranchMismatch {
        reported: u32,
        expected: u32,
        at_height: u64,
    },
    #[display(
        fmt = "reports branch {:08x}, the wallet is bound to branch {:08x} (its scanned state follows that chain)",
        reported,
        bound
    )]
    OutsideWalletBranch { reported: u32, bound: u32 },
    #[display(
        fmt = "reports the pre-Ironwood branch {:08x} although Ironwood activated at {} (it has not followed the upgrade)",
        reported,
        activation_time
    )]
    StalePreActivationBranch { reported: u32, activation_time: u32 },
    #[display(
        fmt = "reports branch {:08x}, outvoted by branch {:08x} reported by a strict majority of the endpoints",
        reported,
        majority
    )]
    OutvotedBranch { reported: u32, majority: u32 },
    #[display(
        fmt = "answers GetLightdInfo but its compact-block cache does not answer GetLatestBlock: {}",
        _0
    )]
    CacheUnavailable(String),
    #[display(
        fmt = "its compact-block cache is at height {} while its own node reports {} (more than {} blocks behind)",
        cache,
        node,
        tolerance
    )]
    CacheBehindNode { cache: u64, node: u64, tolerance: u64 },
    #[display(
        fmt = "it can serve blocks only up to {} while the endpoints' consensus height is {} (more than {} blocks \
               behind)",
        served,
        consensus,
        tolerance
    )]
    BehindConsensus {
        served: u64,
        consensus: u64,
        tolerance: u64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AdmissionOutcome {
    /// In configured order.
    pub admitted: Vec<String>,
    pub excluded: Vec<(String, ExclusionReason)>,
    pub unreachable: Vec<(String, String)>,
    /// The branch identifier to persist alongside the wallet's sync state, when this decision
    /// established it (a majority decision on a wallet that carries none).
    pub branch_to_record: Option<u32>,
}

fn describe_excluded(excluded: &[(String, ExclusionReason)]) -> String {
    excluded
        .iter()
        .map(|(server, reason)| format!("{} {}", server, reason))
        .collect::<Vec<_>>()
        .join("; ")
}

fn describe_probes(probes: &[(String, Result<AdmissionProbe, String>)]) -> String {
    probes
        .iter()
        .map(|(server, probe)| match probe {
            Ok(AdmissionProbe { info, cache_height }) => format!(
                "{} [chain {}, branch {}, height {}, cache {}]",
                server,
                info.chain_name,
                info.consensus_branch_id,
                info.block_height,
                match cache_height {
                    Ok(height) => height.to_string(),
                    Err(e) => format!("unavailable: {}", e),
                }
            ),
            Err(e) => format!("{} [unreachable: {}]", server, e),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Decides which endpoints may be used (R39.11.7a). `probes` holds, per configured endpoint and in
/// configured order, what its server-information read returned.
///
/// 1. An endpoint on another network, or with another Sapling activation height, is excluded.
/// 2. Where the coin configuration *determines* the branch at the endpoint's reported height, a
///    mismatch excludes it ((d)).
/// 2a. Once the Ironwood activation time has passed, an endpoint reporting the pre-Ironwood branch
///    is excluded outright ((h)), before any vote, and a wallet binding to that branch is released.
/// 2b. An endpoint whose compact-block cache is unavailable or materially behind its own node, or
///    that trails the endpoints' consensus height, is excluded before any vote ((j)).
/// 3. Where it does not ((e)) the local expectation is **not** consulted. A wallet carrying scanned
///    state with a recorded identifier admits only that partition; any other wallet admits the
///    partition a strict majority of at least two endpoints reports, and fails with every observed
///    identifier when there is none -- including the single-endpoint case.
#[cfg(test)]
pub(crate) fn decide_admission(
    probes: Vec<(String, Result<AdmissionProbe, String>)>,
    policy: &AdmissionPolicy,
    wallet: &WalletBranchState,
) -> Result<AdmissionOutcome, LightwalletdError> {
    decide_admission_at(probes, policy, wallet, 0)
}

/// [`decide_admission`] at the wall-clock time `now_sec`, which only the stale-fork rule (h) reads.
pub(crate) fn decide_admission_at(
    probes: Vec<(String, Result<AdmissionProbe, String>)>,
    policy: &AdmissionPolicy,
    wallet: &WalletBranchState,
    now_sec: u64,
) -> Result<AdmissionOutcome, LightwalletdError> {
    if probes.is_empty() {
        return Err(LightwalletdError::NoEndpoints);
    }

    let mut excluded: Vec<(String, ExclusionReason)> = Vec::new();
    let mut unreachable: Vec<(String, String)> = Vec::new();
    let mut admitted_flags: HashMap<String, bool> = HashMap::new();
    // Endpoints the configuration cannot judge, with their reported branch.
    let mut undetermined: Vec<(String, u32)> = Vec::new();
    let mut reachable = 0usize;
    // The height most endpoints have reached, among those on this coin's network (R39.11.7a(j)).
    let consensus = consensus_height(
        probes
            .iter()
            .filter_map(|(_, probe)| probe.as_ref().ok())
            .filter(|p| {
                policy.network_matches(&p.info.chain_name)
                    && p.info.sapling_activation_height == policy.sapling_activation_height
            })
            .map(|p| p.info.block_height)
            .collect(),
    );

    for (server, probe) in &probes {
        let (info, cache_height) = match probe {
            Ok(AdmissionProbe { info, cache_height }) => (info, cache_height),
            Err(e) => {
                unreachable.push((server.clone(), e.clone()));
                continue;
            },
        };
        reachable += 1;

        if !policy.network_matches(&info.chain_name) {
            excluded.push((server.clone(), ExclusionReason::NetworkMismatch {
                reported: info.chain_name.clone(),
                expected: policy.network.to_owned(),
            }));
            continue;
        }
        if info.sapling_activation_height != policy.sapling_activation_height {
            excluded.push((server.clone(), ExclusionReason::SaplingActivationMismatch {
                reported: info.sapling_activation_height,
                expected: policy.sapling_activation_height,
            }));
            continue;
        }
        let Some(reported_branch) = parse_branch_id(&info.consensus_branch_id) else {
            excluded.push((
                server.clone(),
                ExclusionReason::UnparseableBranchId(info.consensus_branch_id.clone()),
            ));
            continue;
        };

        // (h) Positive information, not a vote: once the Ironwood activation time has passed, an
        // endpoint reporting the pre-Ironwood branch has not followed the chain, whatever the other
        // endpoints say and however many of them there are.
        if let (Some(time), Some(pre)) = (policy.ironwood_activation_time, policy.pre_ironwood_branch) {
            if policy.ironwood_active_at(now_sec) && reported_branch == pre {
                excluded.push((server.clone(), ExclusionReason::StalePreActivationBranch {
                    reported: reported_branch,
                    activation_time: time,
                }));
                continue;
            }
        }

        // (j) Staleness: judged on what the endpoint can actually serve, before the vote so that a
        // stale endpoint neither counts in a majority nor is mistaken for the healthy branch.
        let tolerance = STALENESS_TOLERANCE_BLOCKS;
        let cache = match cache_height {
            Ok(cache) => *cache,
            Err(e) => {
                excluded.push((server.clone(), ExclusionReason::CacheUnavailable(e.clone())));
                continue;
            },
        };
        if cache.saturating_add(tolerance) < info.block_height {
            excluded.push((server.clone(), ExclusionReason::CacheBehindNode {
                cache,
                node: info.block_height,
                tolerance,
            }));
            continue;
        }
        let served = cache.min(info.block_height);
        if let Some(consensus) = consensus.filter(|c| served.saturating_add(tolerance) < *c) {
            excluded.push((server.clone(), ExclusionReason::BehindConsensus {
                served,
                consensus,
                tolerance,
            }));
            continue;
        }

        match policy.schedule.expected_at(info.block_height) {
            Some(expected) if expected != reported_branch => {
                excluded.push((server.clone(), ExclusionReason::ConfigBranchMismatch {
                    reported: reported_branch,
                    expected,
                    at_height: info.block_height,
                }));
            },
            Some(_) => {
                admitted_flags.insert(server.clone(), true);
            },
            None => undetermined.push((server.clone(), reported_branch)),
        }
    }

    let mut branch_to_record = None;
    if !undetermined.is_empty() {
        let bound = match wallet {
            // A binding to the pre-Ironwood branch is superseded once Ironwood is in force: that
            // chain is a prefix of the current one, and keeping the binding would lock the wallet
            // out of every current endpoint (R39.11.7a(h)).
            WalletBranchState {
                has_scanned_state: true,
                recorded: Some(recorded),
            } if !(policy.ironwood_active_at(now_sec) && Some(*recorded) == policy.pre_ironwood_branch) => {
                Some(*recorded)
            },
            _ => None,
        };
        match bound {
            // The wallet's scanned state follows one chain: never leave it, whatever the endpoint's
            // tip height. This is what stops an off-branch endpoint above the wallet's anchor from
            // making the wallet rewind and follow that endpoint's chain.
            Some(bound) => {
                for (server, branch) in &undetermined {
                    if *branch == bound {
                        admitted_flags.insert(server.clone(), true);
                    } else {
                        excluded.push((server.clone(), ExclusionReason::OutsideWalletBranch {
                            reported: *branch,
                            bound,
                        }));
                    }
                }
            },
            None => {
                let mut counts: Vec<(u32, usize)> = Vec::new();
                for (_, branch) in &undetermined {
                    match counts.iter_mut().find(|(b, _)| b == branch) {
                        Some((_, n)) => *n += 1,
                        None => counts.push((*branch, 1)),
                    }
                }
                // A strict majority of the endpoints the configuration could not judge, and never a
                // single endpoint: one voice corroborates nothing.
                let majority = counts
                    .iter()
                    .find(|(_, n)| *n >= 2 && *n * 2 > undetermined.len())
                    .map(|(branch, _)| *branch);
                let Some(majority) = majority else {
                    let observed = counts
                        .iter()
                        .map(|(branch, n)| format!("{:08x} x{}", branch, n))
                        .collect::<Vec<_>>()
                        .join(", ");
                    // Name what else was dropped, so the failure says why so few endpoints voted.
                    let mut detail = observed;
                    if !excluded.is_empty() {
                        detail.push_str(&format!("; excluded: {}", describe_excluded(&excluded)));
                    }
                    if !unreachable.is_empty() {
                        detail.push_str(&format!(
                            "; unreachable: {}",
                            unreachable
                                .iter()
                                .map(|(server, e)| format!("{}: {}", server, e))
                                .collect::<Vec<_>>()
                                .join("; ")
                        ));
                    }
                    return Err(LightwalletdError::NoBranchMajority(detail));
                };
                for (server, branch) in &undetermined {
                    if *branch == majority {
                        admitted_flags.insert(server.clone(), true);
                    } else {
                        excluded.push((server.clone(), ExclusionReason::OutvotedBranch {
                            reported: *branch,
                            majority,
                        }));
                    }
                }
                if wallet.recorded != Some(majority) {
                    branch_to_record = Some(majority);
                }
            },
        }
    }

    let admitted: Vec<String> = probes
        .iter()
        .filter(|(server, _)| admitted_flags.contains_key(server))
        .map(|(server, _)| server.clone())
        .collect();
    if admitted.is_empty() {
        return Err(if reachable == 0 {
            LightwalletdError::AllUnreachable(
                unreachable
                    .iter()
                    .map(|(server, e)| format!("{}: {}", server, e))
                    .collect::<Vec<_>>()
                    .join("; "),
            )
        } else {
            LightwalletdError::AllExcluded(describe_excluded(&excluded))
        });
    }
    Ok(AdmissionOutcome {
        admitted,
        excluded,
        unreachable,
        branch_to_record,
    })
}

/// Where a wallet's recorded consensus branch lives and whether it holds scanned state.
pub(crate) trait WalletBranchStore: Send + Sync {
    fn state(&self) -> Result<WalletBranchState, String>;
    fn record(&self, branch: u32) -> Result<(), String>;
}

/// The recorded identifier is a sidecar of the wallet database. The wallet database itself cannot
/// carry it: its schema is fingerprinted and an unknown table makes the file unrecognizable.
pub(crate) struct FileBranchStore {
    path: PathBuf,
    history: ZCoinShieldedHistory,
}

impl FileBranchStore {
    pub(crate) fn new(history: ZCoinShieldedHistory) -> Self {
        let mut name = history.wallet_db_path().as_os_str().to_os_string();
        name.push(".lightwalletd-branch");
        FileBranchStore {
            path: PathBuf::from(name),
            history,
        }
    }
}

impl WalletBranchStore for FileBranchStore {
    fn state(&self) -> Result<WalletBranchState, String> {
        // A read of the wallet database waits for a held file, so it runs where a thread may sleep
        // (R39.8.0ay item 2). The admission that asks is async.
        let has_scanned_state = tokio::task::block_in_place(|| self.history.has_scanned_blocks())?;
        let recorded = match std::fs::read_to_string(&self.path) {
            Ok(text) => parse_branch_id(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("cannot read {}: {}", self.path.display(), e)),
        };
        Ok(WalletBranchState {
            has_scanned_state,
            recorded,
        })
    }

    fn record(&self, branch: u32) -> Result<(), String> {
        std::fs::write(&self.path, format!("{:08x}\n", branch))
            .map_err(|e| format!("cannot write {}: {}", self.path.display(), e))
    }
}

// ---------------------------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------------------------

/// A transaction as the service returns it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RawTx {
    pub data: Vec<u8>,
    /// `None` while the transaction is unmined.
    pub height: Option<u64>,
}

/// One transaction of a server's mempool as `GetMempoolTx` streams it, reduced to what the already-sent question
/// uses (CRD ch.39 R39.11.5B.8): the identifier in internal byte order and the nullifier of each Sapling spend.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MempoolTx {
    pub(crate) txid: [u8; 32],
    pub(crate) spends: Vec<[u8; 32]>,
}

/// How a read of one endpoint's mempool failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MempoolReadError {
    /// The read did not end within its limit.
    pub(crate) timed_out: bool,
    /// The failure, with the endpoint's URL scrubbed out (R39.11.29).
    pub(crate) text: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TransparentUtxo {
    /// Internal (wire) byte order.
    pub txid: [u8; 32],
    pub index: u32,
    pub value_zat: i64,
    pub height: u64,
    /// The output's script-pubkey as the index returned it. The pubkey-hash key type is keyed by
    /// twenty bytes alone, so a row is only the HTLC's once this matches (R39.11.4d(c)).
    pub script: Vec<u8>,
}

/// What one transparent-history window request delivered. A stream that fails part-way still
/// carries what it delivered before failing (R39.11.4b(e)).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct WindowRead {
    pub txs: Vec<RawTx>,
    pub error: Option<WindowError>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WindowError {
    /// The node could not serve a transaction in the window (R39.11.4b): bisectable.
    pub serve_failure: bool,
    /// Why the attempt failed at transport level (R39.11.31(a)), which suspends the endpoint; `None` when the endpoint
    /// answered.
    pub transport: Option<FailureReason>,
    pub message: String,
}

impl From<&EndpointError> for WindowError {
    /// Only a service answer or a "not found" is the node failing to serve a transaction of the
    /// window. A transport failure, and the node's no-address-index answer (R39.11.4i(e)), end the
    /// read instead of bisecting it.
    fn from(error: &EndpointError) -> Self {
        WindowError {
            serve_failure: matches!(error, EndpointError::Service(_) | EndpointError::NotFound(_)),
            transport: error.transport_reason(),
            message: error.to_string(),
        }
    }
}

impl From<&WindowError> for EndpointError {
    /// The failure of the window's request as the endpoint's record takes it: at transport level, or an answer.
    fn from(error: &WindowError) -> Self {
        match error.transport {
            Some(reason) => EndpointError::Transport(reason, error.message.clone()),
            None => EndpointError::Service(error.message.clone()),
        }
    }
}

/// The wire to one endpoint. A trait so the logic above it can be driven without a network.
#[async_trait]
pub(crate) trait LightwalletdTransport: Send + Sync + fmt::Debug + 'static {
    async fn light_info(&self, server: &str) -> Result<ServerInfo, EndpointError>;
    async fn latest_block(&self, server: &str) -> Result<u64, EndpointError>;
    /// How far the endpoint's compact-block cache has got (`GetLatestBlock`), read by admission
    /// (R39.11.7a(j)); a separate method so a fixture can make it disagree with `light_info`.
    async fn cache_height(&self, server: &str) -> Result<u64, EndpointError>;
    /// The compact block's block-time field (R39.11.4f).
    async fn block_time(&self, server: &str, height: u64) -> Result<u32, EndpointError>;
    /// The compact block's block-hash field (`GetBlock`), the 32 bytes in the order the service returns
    /// them, which is the order of the double SHA-256 of the full block header (R39.11.25(a)).
    async fn block_hash(&self, server: &str, height: u64) -> Result<[u8; 32], EndpointError>;
    /// `txid` is in internal byte order (R39.11.4c).
    async fn transaction(&self, server: &str, txid: [u8; 32]) -> Result<RawTx, EndpointError>;
    /// The identifier the server's node accepted the transaction under, when the answer carries one.
    async fn send_transaction(&self, server: &str, data: Vec<u8>) -> Result<Option<String>, EndpointError>;
    async fn taddr_balance(&self, server: &str, addresses: Vec<String>) -> Result<i64, EndpointError>;
    async fn taddr_txids(&self, server: &str, address: &str, start: u64, end: u64) -> WindowRead;
    async fn address_utxos(&self, server: &str, address: &str) -> Result<Vec<TransparentUtxo>, EndpointError>;
    /// The transactions of the endpoint's mempool (`GetMempoolTx` with an empty `Exclude` list), the whole read,
    /// connecting included, ending within `limit`. A transport that does not serve it fails, so a read that asks
    /// it never takes silence for an empty mempool.
    async fn mempool_txs(&self, _server: &str, _limit: Duration) -> Result<Vec<MempoolTx>, EndpointError> {
        Err(EndpointError::Service(
            "GetMempoolTx is not served by this transport".to_owned(),
        ))
    }
}

/// The balance request: the address list is the dictated **flat repeated** string field. A nested
/// submessage is accepted by the transport and rejected by the node for every address (R39.11.4a).
pub(crate) fn balance_request(addresses: &[String]) -> z_coin_grpc::AddressList {
    z_coin_grpc::AddressList {
        addresses: addresses.to_vec(),
    }
}

fn mined_height(raw: u64) -> Option<u64> {
    // 0 and the unsigned reading of -1 both mean "not mined".
    if raw == 0 || raw > i64::MAX as u64 {
        None
    } else {
        Some(raw)
    }
}

/// The reason of a gRPC status that counts as a transport-level failure of the attempt, after which the endpoint is
/// suspended (R39.11.31(a); the reasons: status note of 2026-12-15 after it, item (b)). `None` for every other status.
///
/// A status with a source was made by the client, not sent by the endpoint: it stands for a connection that broke, a
/// stream that was reset included, or for the client's own time bound. So it counts whatever its code is. A message that
/// cannot be decoded gives a status without a source: it is an answer.
fn transport_reason(status: &tonic::Status) -> Option<FailureReason> {
    let mut causes = std::iter::successors(StdError::source(status), |cause| (*cause).source());
    match status.code() {
        Code::Unavailable => Some(FailureReason::Unreachable),
        Code::DeadlineExceeded => Some(FailureReason::Timeout),
        Code::Cancelled => Some(
            causes
                .find_map(|cause| {
                    if cause.is::<tonic::TimeoutExpired>() {
                        return Some(FailureReason::Timeout);
                    }
                    let closed = cause.downcast_ref::<hyper::Error>()?.is_canceled();
                    closed.then_some(FailureReason::Unreachable)
                })
                .unwrap_or(FailureReason::ServerError),
        ),
        Code::Aborted => Some(FailureReason::ServerError),
        Code::ResourceExhausted => Some(FailureReason::SlowDown),
        _ if causes.next().is_some() => Some(FailureReason::Unreachable),
        _ => None,
    }
}

/// The failure of an attempt that ended with the error `status`, described by `text`.
pub(crate) fn status_failure(status: &tonic::Status, text: String) -> EndpointError {
    match transport_reason(status) {
        Some(reason) => EndpointError::Transport(reason, text),
        None => EndpointError::Service(text),
    }
}

fn status_error(status: tonic::Status) -> EndpointError {
    let message = format!("{}: {}", status.code(), status.message());
    if mentions_no_address_index(status.message()) {
        return EndpointError::NoAddressIndex(message);
    }
    match status.code() {
        Code::NotFound => EndpointError::NotFound(message),
        _ => status_failure(&status, message),
    }
}

/// What the callers that walk the endpoints themselves (the compact-block download, the mempool poll) tell the
/// backend about each exchange with an endpoint, so that the suspension of R39.11.31 sees every attempt.
pub(crate) trait EndpointHealth: Send + Sync {
    /// The name a text uses for `server` (R39.11.29).
    fn name(&self, server: &str) -> String;
    /// The time an exchange begins, for [`Self::exchange_ended`].
    fn now(&self) -> f64;
    /// An exchange with `server` that began at `began` gave a result, or ended as the error says.
    fn exchange_ended(&self, server: &str, began: f64, result: Result<(), &EndpointError>);
}

impl EndpointHealth for LightwalletdBackend {
    fn name(&self, server: &str) -> String { LightwalletdBackend::name(self, server) }

    fn now(&self) -> f64 { LightwalletdBackend::now(self) }

    fn exchange_ended(&self, server: &str, began: f64, result: Result<(), &EndpointError>) {
        LightwalletdBackend::exchange_ended(self, server, began, result)
    }
}

type GrpcClient = super::z_coin_wallet_db::LightwalletdClient;

/// The real gRPC transport. Channels are kept per endpoint and dropped after a failure.
#[derive(Default)]
pub(crate) struct GrpcTransport {
    clients: Mutex<HashMap<String, GrpcClient>>,
}

impl fmt::Debug for GrpcTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("GrpcTransport") }
}

impl GrpcTransport {
    async fn client(&self, server: &str) -> Result<GrpcClient, EndpointError> {
        if let Some(client) = self.clients.lock().get(server).cloned() {
            return Ok(client);
        }
        // `connect_lightwalletd` already scrubs the endpoint's URL out of its error text.
        let client = ZCoinShieldedHistory::connect_lightwalletd(server)
            .await
            .map_err(|e| EndpointError::Transport(FailureReason::Unreachable, e))?;
        self.clients.lock().insert(server.to_owned(), client.clone());
        Ok(client)
    }

    fn evict_on_transport_failure<T>(
        &self,
        server: &str,
        result: Result<T, EndpointError>,
    ) -> Result<T, EndpointError> {
        if matches!(result, Err(EndpointError::Transport(..))) {
            self.clients.lock().remove(server);
        }
        result
    }

    async fn timed<T>(
        fut: impl std::future::Future<Output = Result<tonic::Response<T>, tonic::Status>>,
        what: &'static str,
    ) -> Result<T, EndpointError> {
        tokio::time::timeout(CALL_TIMEOUT, fut)
            .await
            .map_err(|_| EndpointError::Transport(FailureReason::Timeout, format!("{} timed out", what)))?
            .map(tonic::Response::into_inner)
            .map_err(status_error)
    }
}

#[async_trait]
impl LightwalletdTransport for GrpcTransport {
    async fn light_info(&self, server: &str) -> Result<ServerInfo, EndpointError> {
        let mut client = self.client(server).await?;
        let result = Self::timed(client.get_lightd_info(z_coin_grpc::Empty {}), "GetLightdInfo")
            .await
            .map(|info| ServerInfo {
                chain_name: info.chain_name,
                sapling_activation_height: info.sapling_activation_height,
                consensus_branch_id: info.consensus_branch_id,
                block_height: info.block_height,
            });
        self.evict_on_transport_failure(server, result)
    }

    async fn latest_block(&self, server: &str) -> Result<u64, EndpointError> {
        let mut client = self.client(server).await?;
        let result = Self::timed(client.get_latest_block(z_coin_grpc::ChainSpec {}), "GetLatestBlock")
            .await
            .map(|block| block.height);
        self.evict_on_transport_failure(server, result)
    }

    async fn cache_height(&self, server: &str) -> Result<u64, EndpointError> { self.latest_block(server).await }

    async fn block_time(&self, server: &str, height: u64) -> Result<u32, EndpointError> {
        let mut client = self.client(server).await?;
        let request = z_coin_grpc::BlockId {
            height,
            hash: Vec::new(),
        };
        let result = Self::timed(client.get_block(request), "GetBlock")
            .await
            .map(|block| block.time);
        self.evict_on_transport_failure(server, result)
    }

    async fn block_hash(&self, server: &str, height: u64) -> Result<[u8; 32], EndpointError> {
        let mut client = self.client(server).await?;
        let request = z_coin_grpc::BlockId {
            height,
            hash: Vec::new(),
        };
        let result = Self::timed(client.get_block(request), "GetBlock")
            .await
            .and_then(|block| {
                <[u8; 32]>::try_from(block.hash.as_slice()).map_err(|_| {
                    EndpointError::Service(format!(
                        "GetBlock of height {} returned a {}-byte block hash, not 32 bytes",
                        height,
                        block.hash.len()
                    ))
                })
            });
        self.evict_on_transport_failure(server, result)
    }

    async fn transaction(&self, server: &str, txid: [u8; 32]) -> Result<RawTx, EndpointError> {
        let mut client = self.client(server).await?;
        // Only the hash selector is served; {block, index} is not (R39.11.4c).
        let filter = z_coin_grpc::TxFilter {
            block: None,
            index: 0,
            hash: txid.to_vec(),
        };
        let result = Self::timed(client.get_transaction(filter), "GetTransaction")
            .await
            .map(|raw| RawTx {
                data: raw.data,
                height: mined_height(raw.height),
            });
        self.evict_on_transport_failure(server, result)
    }

    async fn send_transaction(&self, server: &str, data: Vec<u8>) -> Result<Option<String>, EndpointError> {
        let mut client = self.client(server).await?;
        let result = Self::timed(
            client.send_transaction(z_coin_grpc::RawTransaction { data, height: 0 }),
            "SendTransaction",
        )
        .await
        .and_then(accepted_identifier);
        self.evict_on_transport_failure(server, result)
    }

    async fn taddr_balance(&self, server: &str, addresses: Vec<String>) -> Result<i64, EndpointError> {
        let mut client = self.client(server).await?;
        let result = Self::timed(
            client.get_taddress_balance(balance_request(&addresses)),
            "GetTaddressBalance",
        )
        .await
        .map(|balance| balance.value_zat);
        self.evict_on_transport_failure(server, result)
    }

    async fn taddr_txids(&self, server: &str, address: &str, start: u64, end: u64) -> WindowRead {
        // `start = 0` silently means the whole chain (R39.11.4b(b)): never send it.
        if start == 0 || end == 0 || start > end {
            return WindowRead {
                txs: Vec::new(),
                error: Some(WindowError {
                    serve_failure: false,
                    transport: None,
                    message: format!("refusing the history range {}..={}", start, end),
                }),
            };
        }
        let mut client = match self.client(server).await {
            Ok(client) => client,
            Err(e) => {
                return WindowRead {
                    txs: Vec::new(),
                    error: Some(WindowError::from(&e)),
                }
            },
        };
        let filter = z_coin_grpc::TransparentAddressBlockFilter {
            address: address.to_owned(),
            range: Some(z_coin_grpc::BlockRange {
                start: Some(z_coin_grpc::BlockId {
                    height: start,
                    hash: Vec::new(),
                }),
                end: Some(z_coin_grpc::BlockId {
                    height: end,
                    hash: Vec::new(),
                }),
            }),
        };
        let mut stream = match Self::timed(client.get_taddress_txids(filter), "GetTaddressTxids").await {
            Ok(stream) => stream,
            Err(e) => {
                let error = WindowError::from(&e);
                if !error.serve_failure {
                    self.clients.lock().remove(server);
                }
                return WindowRead {
                    txs: Vec::new(),
                    error: Some(error),
                };
            },
        };
        let mut txs = Vec::new();
        loop {
            match tokio::time::timeout(CALL_TIMEOUT, stream.next()).await {
                Err(_) => {
                    self.clients.lock().remove(server);
                    return WindowRead {
                        txs,
                        error: Some(WindowError {
                            serve_failure: false,
                            transport: Some(FailureReason::Timeout),
                            message: "GetTaddressTxids stream timed out".to_owned(),
                        }),
                    };
                },
                Ok(None) => return WindowRead { txs, error: None },
                Ok(Some(Ok(raw))) => txs.push(RawTx {
                    data: raw.data,
                    height: mined_height(raw.height),
                }),
                Ok(Some(Err(status))) => {
                    // The stream ends on the first transaction the node cannot serve; the
                    // transactions delivered before it are kept (R39.11.4b(e)).
                    return WindowRead {
                        txs,
                        error: Some(WindowError::from(&status_error(status))),
                    };
                },
            }
        }
    }

    async fn address_utxos(&self, server: &str, address: &str) -> Result<Vec<TransparentUtxo>, EndpointError> {
        let mut client = self.client(server).await?;
        let arg = z_coin_grpc::GetAddressUtxosArg {
            address: address.to_owned(),
            start_height: 0,
            max_entries: 0,
        };
        let result = Self::timed(client.get_address_utxos(arg), "GetAddressUtxos")
            .await
            .and_then(|reply| {
                reply
                    .address_utxos
                    .into_iter()
                    .map(|utxo| {
                        let txid: [u8; 32] = utxo.txid.as_slice().try_into().map_err(|_| {
                            EndpointError::Service(format!("GetAddressUtxos returned a {}-byte txid", utxo.txid.len()))
                        })?;
                        let index = u32::try_from(utxo.index).map_err(|_| {
                            EndpointError::Service(format!("GetAddressUtxos returned output index {}", utxo.index))
                        })?;
                        Ok(TransparentUtxo {
                            txid,
                            index,
                            value_zat: utxo.value_zat,
                            height: utxo.height,
                            script: utxo.script,
                        })
                    })
                    .collect::<Result<Vec<_>, EndpointError>>()
            });
        self.evict_on_transport_failure(server, result)
    }

    async fn mempool_txs(&self, server: &str, limit: Duration) -> Result<Vec<MempoolTx>, EndpointError> {
        let read = async {
            let mut client = self.client(server).await?;
            let response = client
                .get_mempool_tx(z_coin_grpc::Exclude { txid: Vec::new() })
                .await
                .map_err(status_error)?;
            let mut stream = response.into_inner();
            let mut txs = Vec::new();
            while let Some(item) = stream.next().await {
                txs.push(mempool_tx_of(item.map_err(status_error)?)?);
            }
            Ok(txs)
        };
        let result = tokio::time::timeout(limit, read).await.unwrap_or_else(|_| {
            Err(EndpointError::Transport(
                FailureReason::Timeout,
                format!("GetMempoolTx did not end within {:?}", limit),
            ))
        });
        self.evict_on_transport_failure(server, result)
    }
}

/// A mempool entry as [`MempoolTx`]. An identifier or nullifier that is not 32 bytes is a malformed answer.
fn mempool_tx_of(tx: z_coin_grpc::CompactTx) -> Result<MempoolTx, EndpointError> {
    let malformed = |what: &str, len: usize| {
        EndpointError::Service(format!("GetMempoolTx returned a {}-byte {}, not 32 bytes", len, what))
    };
    let txid =
        <[u8; 32]>::try_from(tx.hash.as_slice()).map_err(|_| malformed("transaction identifier", tx.hash.len()))?;
    let spends = tx
        .spends
        .iter()
        .map(|spend| <[u8; 32]>::try_from(spend.nf.as_slice()).map_err(|_| malformed("nullifier", spend.nf.len())))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(MempoolTx { txid, spends })
}

// ---------------------------------------------------------------------------------------------
// Transparent history (R39.11.4b)
// ---------------------------------------------------------------------------------------------

/// What a windowed history read established.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct HistoryRead {
    /// Deduplicated by transaction content, in delivery order.
    pub transactions: Vec<RawTx>,
    /// Heights the node could not serve and the read skipped. A skipped height is recorded, never
    /// forgotten.
    pub gaps: Vec<u64>,
    /// A failure that ended the read before `to`. The transactions delivered before it are kept.
    pub failure: Option<String>,
    pub highest_received_height: Option<u64>,
    /// The number of window requests the read made (R39.11.4h).
    pub requests: usize,
    /// The read ended under the unservable-heights limit of R39.11.4h(b): its gaps are artifacts of an
    /// endpoint that refuses requests, not transactions the node cannot serve.
    pub stopped_on_unservable_heights: bool,
}

impl HistoryRead {
    /// Only a read that completed with no gap and no failure may be reported as a negative answer
    /// ("no match in this window"). Anything else leaves a swap-path decision undetermined
    /// (R39.11.4b(f)); skipping a height is acceptable for keeping history and sync moving, never as
    /// the basis of "not spent" over a range containing it.
    pub(crate) fn is_clean(&self) -> bool { self.gaps.is_empty() && self.failure.is_none() }
}

/// How far a window may be widened when it delivers nothing beyond what the read already holds,
/// as a multiple of the base window. See [`read_history`].
const HISTORY_MAX_WIDEN_FACTOR: u64 = 16;

/// R39.11.4h(b): a window holding more than this many heights the endpoint could not serve ends the
/// read. Bisection assumes a serve failure belongs to one transaction; this many failing heights in
/// one window says it does not.
pub(crate) const HTLC_HISTORY_MAX_UNSERVABLE_HEIGHTS: usize = 4;

/// R39.11.4h(b): a read ends with a named failure after this many requests.
pub(crate) const HTLC_HISTORY_MAX_REQUESTS: usize = 1_024;

/// R39.11.4h(c): the time one endpoint may take per HTLC detection, both address forms together.
pub(crate) const HTLC_DETECTION_ENDPOINT_BUDGET: Duration = Duration::from_secs(120);

/// The limits that end a [`read_history`] with a named failure.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HistoryLimits {
    /// The read ends once one window holds more than this many unservable heights.
    pub max_unservable_heights_per_window: usize,
    /// The read ends after this many requests.
    pub max_requests: usize,
}

impl HistoryLimits {
    /// No limit: the reader's behaviour of R39.11.4b alone.
    pub(crate) const UNBOUNDED: HistoryLimits = HistoryLimits {
        max_unservable_heights_per_window: usize::MAX,
        max_requests: usize::MAX,
    };
    /// The limits of an HTLC detection (R39.11.4h(b)).
    pub(crate) const HTLC: HistoryLimits = HistoryLimits {
        max_unservable_heights_per_window: HTLC_HISTORY_MAX_UNSERVABLE_HEIGHTS,
        max_requests: HTLC_HISTORY_MAX_REQUESTS,
    };
}

/// Reads `from..=to` of an address's transparent history in bounded windows.
///
/// * Every request is bounded by `window` (or a bounded widening of it) and both its bounds are at
///   least 1 -- `start = 0` silently means the whole chain.
/// * When the node cannot serve a transaction the window is **bisected** and the offending height
///   skipped and recorded, rather than failing the pass.
/// * The service drops the last height group of every stream, so the next window resumes from the
///   last received height, **not one past it**; transactions are deduplicated across windows. A
///   window that delivers nothing beyond what the read already holds is widened (up to
///   [`HISTORY_MAX_WIDEN_FACTOR`] times) from the same cursor, because the group it dropped can only
///   be delivered by a window that also contains a later group.
/// * Whatever a failing stream delivered is retained.
///
/// * `limits` end the read with a named failure (R39.11.4h(b)): bisection assumes a serve failure
///   belongs to one transaction, so a window with more unservable heights than the limit, or a read
///   that has made the permitted number of requests, stops instead of walking the range one height
///   at a time. What was delivered so far is retained and the read is not clean.
///
/// Two residues cannot be repaired from here, because the service never delivers the data: the
/// newest height group of the whole range, and a group isolated from any later group by more than
/// the widest window. Neither is an answer; a caller that needs the newest group has to corroborate
/// it elsewhere (the funding-transaction proof of R39.11.4d). `highest_received_height` is the
/// ceiling of what was actually delivered.
pub(crate) async fn read_history<F, Fut>(
    from: u64,
    to: u64,
    window: u64,
    limits: HistoryLimits,
    mut fetch: F,
) -> Result<HistoryRead, LightwalletdError>
where
    F: FnMut(u64, u64) -> Fut,
    Fut: std::future::Future<Output = WindowRead>,
{
    if window == 0 {
        return Err(LightwalletdError::InvalidRequest(
            "history window must be non-zero".to_owned(),
        ));
    }
    let from = from.max(1);
    if to < from {
        return Err(LightwalletdError::InvalidRequest(format!(
            "history range {}..={} is empty or open-ended",
            from, to
        )));
    }

    let max_width = window.saturating_mul(HISTORY_MAX_WIDEN_FACTOR);
    let mut width = window;
    let mut out = HistoryRead::default();
    let mut seen: HashSet<[u8; 32]> = HashSet::new();
    let mut cursor = from;
    while cursor <= to {
        let window_end = cursor.saturating_add(width - 1).min(to);
        let mut window_highest: Option<u64> = None;
        let mut window_gap_max: Option<u64> = None;
        let mut window_unservable: usize = 0;
        let mut pending = vec![(cursor, window_end)];
        while let Some((start, end)) = pending.pop() {
            if out.requests >= limits.max_requests {
                out.failure = Some(format!(
                    "the read made {} requests without completing the range {}..={}; stopped at {}..={}",
                    out.requests, from, to, start, end
                ));
                return Ok(out);
            }
            out.requests += 1;
            let read = fetch(start, end).await;
            for tx in read.txs {
                if let Some(height) = tx.height {
                    window_highest = Some(window_highest.map_or(height, |h| h.max(height)));
                    out.highest_received_height = Some(out.highest_received_height.map_or(height, |h| h.max(height)));
                }
                let digest: [u8; 32] = Sha256::digest(&tx.data).into();
                if seen.insert(digest) {
                    out.transactions.push(tx);
                }
            }
            match read.error {
                None => {},
                Some(error) if error.serve_failure => {
                    if start == end {
                        out.gaps.push(start);
                        window_gap_max = Some(window_gap_max.map_or(start, |g| g.max(start)));
                        window_unservable += 1;
                        if window_unservable > limits.max_unservable_heights_per_window {
                            out.stopped_on_unservable_heights = true;
                            out.failure = Some(format!(
                                "could not serve {} heights of window {}..={} (last error: {}); the failure is not \
                                 confined to single transactions",
                                window_unservable, cursor, window_end, error.message
                            ));
                            return Ok(out);
                        }
                    } else {
                        let mid = start + (end - start) / 2;
                        // Lower half first.
                        pending.push((mid + 1, end));
                        pending.push((start, mid));
                    }
                },
                Some(error) => {
                    out.failure = Some(error.message);
                    return Ok(out);
                },
            }
        }

        // Resume from the last received height, never one past it; always move beyond a height
        // that was skipped as a gap, or the same failure would be found again.
        let received = window_highest.filter(|received| *received > cursor);
        let past_gap = window_gap_max.map(|gap| gap + 1).filter(|next| *next > cursor);
        match received.into_iter().chain(past_gap).max() {
            Some(next) => {
                cursor = next;
                width = window;
            },
            None if window_end >= to => break,
            None if width < max_width => width = width.saturating_mul(2).min(max_width),
            None => {
                cursor = window_end + 1;
                width = window;
            },
        }
    }
    out.gaps.sort_unstable();
    out.gaps.dedup();
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// The single chain-height authority (R39.11.9 - R39.11.11)
// ---------------------------------------------------------------------------------------------

/// A tip read together with the highest tip this activation had observed before it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FreshTip {
    pub read: u64,
    pub highest_before: u64,
}

impl FreshTip {
    /// The height the coin reports and scans towards: never lower than one already observed
    /// (R39.11.10).
    pub(crate) fn monotonic(&self) -> u64 { self.read.max(self.highest_before) }

    /// The height confirmations and expiry are judged against: the tip just read, not the highest
    /// ever observed (R39.11.10a). A lagging or reorganized endpoint then delays those decisions
    /// instead of overcounting a payment's confirmations.
    pub(crate) fn confirmation_height(&self) -> u64 { self.read }
}

/// The target height every shielded construction path hands its builder (R39.11.11): the
/// authority's tip plus one, refused when it cannot be corroborated.
///
/// A target more than the builder's expiry delta behind the chain yields a transaction that is
/// expired the instant it is broadcast, and the network reports that as an opaque broadcast
/// failure. `observed_floor` is the highest height this activation has seen from any source
/// (earlier tip reads, the wallet's scanned height). There is deliberately no fallback: not to the
/// wallet database's own target height, not to a last known tip, not to the scanned height.
pub(crate) fn builder_target_height(tip: FreshTip, scanned_through: u64) -> Result<u32, LightwalletdError> {
    let observed = tip.highest_before.max(scanned_through);
    if observed.saturating_sub(tip.read) > u64::from(BUILDER_EXPIRY_DELTA) {
        return Err(LightwalletdError::StaleTip {
            tip: tip.read,
            observed,
        });
    }
    tip.monotonic()
        .checked_add(1)
        .and_then(|target| u32::try_from(target).ok())
        .ok_or_else(|| LightwalletdError::InvalidRequest(format!("chain tip {} does not fit a block height", tip.read)))
}

/// Confirmations derived locally (R39.11.4e): `tip + 1 - mined height`, zero when unmined or when
/// the height exceeds the tip.
pub(crate) fn confirmation_depth(tip: u64, mined_height: Option<u64>) -> u64 {
    match mined_height {
        Some(height) if height >= 1 && height <= tip => tip + 1 - height,
        _ => 0,
    }
}

/// What two endpoints are compared on when a transaction's confirmations are read (CRD ch.51 R100 item 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConfirmationDecision {
    /// The transaction is known and has at least the required confirmations.
    Reached,
    /// The transaction is known and has fewer.
    NotYet,
    /// The service explicitly has no such transaction, and the tip is past its expiry height.
    MissingExpired,
    /// The service explicitly has no such transaction, and the tip is not past its expiry height.
    MissingNotExpired,
}

/// What two endpoints are compared on for the chain time of the refund gate: whether the lock time is past.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LockTimeState {
    Past,
    NotPast,
}

// ---------------------------------------------------------------------------------------------
// The backend
// ---------------------------------------------------------------------------------------------

struct CachedAdmission {
    at: Instant,
    outcome: AdmissionOutcome,
}

/// Reads the wall clock, in seconds since the epoch; a test injects its own (R39.11.31(b)).
type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

pub(crate) struct LightwalletdBackend {
    transport: Arc<dyn LightwalletdTransport>,
    /// The configured endpoints, in configured order, as the transport connects to them. They are credentials:
    /// a text names an endpoint through [`Self::name`].
    servers: Vec<String>,
    /// Per endpoint of [`Self::servers`], the host-only name every log line, error text and status message
    /// uses (R39.11.29). Unique within the list.
    labels: Vec<String>,
    policy: AdmissionPolicy,
    /// How the coin encodes the two address forms of an HTLC; script-hash queries from the generic
    /// address methods are refused, the HTLC probe is the only caller that issues them (R39.11.4d).
    addressing: HtlcAddressing,
    /// Which address form last returned the HTLC's rows, per endpoint (R39.11.4d(b)). Informative:
    /// both forms are probed on every query.
    index_encodings: Mutex<HashMap<String, htlc_index::IndexEncoding>>,
    wallet: Mutex<Option<Arc<dyn WalletBranchStore>>>,
    cached: Mutex<Option<CachedAdmission>>,
    evaluating: AsyncMutex<()>,
    highest_tip: AtomicU64,
    /// The time one endpoint may take per HTLC detection (R39.11.4h(c)).
    endpoint_budget: Duration,
    /// Endpoints whose node keeps no address index, with the node's message (R39.11.4i). Kept for
    /// the life of this backend; admission re-evaluation does not clear it.
    no_address_index: Mutex<HashMap<String, String>>,
    /// What the HTLC detection in flight for a redeem-script hash read last (R39.5.5).
    detection_progress: Mutex<HashMap<[u8; 20], String>>,
    /// The health of each endpoint of [`Self::servers`], by its position (R39.11.31, CRD ch.64): its suspension, whether
    /// admission leaves it out, and when it last gave a result. Held in memory for the life of this backend: a new
    /// activation starts with no endpoint suspended.
    health: Arc<NodeHealthBook>,
    /// Per endpoint of [`Self::servers`], whether its latest exchange failed at transport level. This is not its
    /// suspension: an endpoint can answer while a `slow_down` suspension runs, and then it has not failed.
    latest_failed: Arc<[AtomicBool]>,
    clock: Clock,
    /// [`ACTIVATION_EVALUATION_GAP`], which a test shortens.
    activation_gap: Duration,
    /// How the swap-evidence reads are judged (CRD ch.51 R100): the coin's stored policy once its family has
    /// adopted R100, else [`SwapEvidencePolicy::NotAdopted`], which keeps today's reads.
    swap_evidence: SwapEvidencePolicy,
    /// The coin's ticker, the only name a log line gives the coin's node source on an undetermined swap read.
    ticker: String,
    /// For each swap step whose read was last undetermined, the text that was logged, so a step that stays
    /// undetermined is logged once (R100 item 9).
    undetermined_logged: Mutex<Vec<(String, String)>>,
}

/// One endpoint of a backend, for the reports about its exchanges. It holds what it needs, so a readiness probe, which
/// can outlive the check that started it, reports through it as well.
#[derive(Clone)]
struct EndpointRecord {
    health: Arc<NodeHealthBook>,
    /// [`LightwalletdBackend::latest_failed`].
    latest_failed: Arc<[AtomicBool]>,
    clock: Clock,
    node: usize,
    server: String,
    /// The host-only name (R39.11.29).
    name: String,
}

impl EndpointRecord {
    /// An exchange with the endpoint that began at `began` has ended. A transport-level failure suspends the endpoint
    /// (R39.11.31(a), (b)), any answer ends a suspension that is not `slow_down` (CRD ch.64 R64.6 item 1), and a result
    /// counts as heard from for the readiness check before a swap. Whether the latest exchange failed is kept for the
    /// admission ([`LightwalletdBackend::fresh_admission`]).
    fn exchange_ended(&self, began: f64, result: Result<(), &EndpointError>) {
        let failed = result.err().and_then(EndpointError::transport_reason).is_some();
        self.latest_failed[self.node].store(failed, AtomicOrdering::SeqCst);
        let now = (self.clock)();
        let error = match result {
            Ok(()) => return self.health.served(self.node, now),
            Err(error) => error,
        };
        let Some(reason) = error.transport_reason() else {
            return self.health.responded(self.node, now);
        };
        let secs = match self.health.failed(self.node, began, now, NodeFailure::new(reason)) {
            FailureOutcome::NewHold { secs, .. } => secs,
            FailureOutcome::SameFailure { lengthened: Some(secs) } => secs,
            FailureOutcome::SameFailure { lengthened: None } => return,
        };
        common::log::debug!(
            "lightwalletd endpoint {} suspended for {:.0} s after a transport-level failure ({}): {}",
            self.name,
            secs,
            reason.name(),
            scrub_lightwalletd_text(&error.to_string(), &self.server)
        );
    }
}

/// The exchange of one readiness probe. The readiness check ends an attempt at its bound by dropping it, so an exchange
/// that is dropped before it ended is reported as one that timed out.
struct ProbeExchange {
    endpoint: Option<EndpointRecord>,
    began: f64,
}

impl ProbeExchange {
    fn ended(&mut self, result: Result<(), &EndpointError>) {
        if let Some(endpoint) = self.endpoint.take() {
            endpoint.exchange_ended(self.began, result);
        }
    }
}

impl Drop for ProbeExchange {
    fn drop(&mut self) {
        let timed_out = EndpointError::Transport(FailureReason::Timeout, "GetLatestBlock timed out".to_owned());
        self.ended(Err(&timed_out));
    }
}

/// An admission evaluation that admitted no endpoint.
struct AdmissionFailure {
    error: LightwalletdError,
    /// No endpoint answered at all: every read failed at transport level.
    no_answer: bool,
}

impl From<LightwalletdError> for AdmissionFailure {
    fn from(error: LightwalletdError) -> Self {
        AdmissionFailure {
            error,
            no_answer: false,
        }
    }
}

impl fmt::Debug for LightwalletdBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LightwalletdBackend")
            .field("servers", &self.labels)
            .finish()
    }
}

impl LightwalletdBackend {
    pub(crate) fn new(
        transport: Arc<dyn LightwalletdTransport>,
        servers: Vec<String>,
        policy: AdmissionPolicy,
        addressing: HtlcAddressing,
    ) -> Self {
        // Every construction path ends here, so each endpoint votes once everywhere (R39.11.7b).
        let configured = servers;
        let (servers, duplicates) = dedupe_lightwalletd_endpoints(configured.clone());
        let position = |spelling: &str| configured.iter().position(|s| s == spelling).unwrap_or_default();
        for (dropped, kept) in &duplicates {
            common::log::warn!(
                "lightwalletd endpoint {} names the same endpoint as {} and is ignored",
                lightwalletd_endpoint_label(dropped, position(dropped)),
                lightwalletd_endpoint_label(kept, position(kept))
            );
        }
        let mut labels: Vec<String> = Vec::with_capacity(servers.len());
        for server in &servers {
            let mut label = lightwalletd_endpoint_label(server, position(server));
            // Two endpoints on one host differ only by a path; the label stays unique within the list.
            if labels.contains(&label) {
                label = format!("{} (entry {})", label, position(server) + 1);
            }
            labels.push(label);
        }
        LightwalletdBackend {
            health: Arc::new(NodeHealthBook::new(servers.len(), NodeHoldSettings::default())),
            latest_failed: servers.iter().map(|_| AtomicBool::new(false)).collect(),
            transport,
            servers,
            labels,
            policy,
            addressing,
            index_encodings: Mutex::new(HashMap::new()),
            wallet: Mutex::new(None),
            cached: Mutex::new(None),
            evaluating: AsyncMutex::new(()),
            highest_tip: AtomicU64::new(0),
            endpoint_budget: HTLC_DETECTION_ENDPOINT_BUDGET,
            no_address_index: Mutex::new(HashMap::new()),
            detection_progress: Mutex::new(HashMap::new()),
            clock: Arc::new(common::now_float),
            activation_gap: ACTIVATION_EVALUATION_GAP,
            swap_evidence: SwapEvidencePolicy::NotAdopted,
            ticker: String::new(),
            undetermined_logged: Mutex::new(Vec::new()),
        }
    }

    /// Sets the lengths of the suspensions (CRD ch.64 R64.5). The record of the endpoints starts anew, so it is called
    /// while the backend is built.
    pub(crate) fn with_node_holds(mut self, settings: NodeHoldSettings) -> Self {
        self.health = Arc::new(NodeHealthBook::new(self.servers.len(), settings));
        self
    }

    /// Sets how the swap-evidence reads are judged (CRD ch.51 R100). The coin passes its policy as
    /// `swap_evidence::effective_policy` answers it.
    pub(crate) fn with_swap_evidence(mut self, policy: SwapEvidencePolicy) -> Self {
        self.swap_evidence = policy;
        self
    }

    /// Names the coin in the log lines of an undetermined swap read.
    pub(crate) fn with_ticker(mut self, ticker: &str) -> Self {
        self.ticker = ticker.to_owned();
        self
    }

    pub(crate) fn swap_evidence(&self) -> &SwapEvidencePolicy { &self.swap_evidence }

    /// Whether the swap-evidence reads agree between endpoints (or ask the named trusted one, or none at all):
    /// every policy but the ones that keep today's reads.
    pub(crate) fn reads_agree(&self) -> bool {
        !matches!(
            self.swap_evidence,
            SwapEvidencePolicy::NotAdopted | SwapEvidencePolicy::OwnDaemon
        )
    }

    /// Asks `servers` the same read under the coin's policy and compares the decisions (CRD ch.51 R100). Each
    /// call asks one pair; no further endpoint is asked to outvote two that differ. It also refuses a pair whose
    /// tips differ by more than `max_gap` blocks: `tip_of` is the tip height the endpoint answered at, so `ask` must
    /// read each endpoint at its own tip.
    pub(crate) async fn agree_on_with_tips<A, K, F, Fut>(
        &self,
        servers: &[String],
        ask: F,
        classify: impl Fn(&A) -> K,
        proves_itself: impl Fn(&A) -> bool,
        tip_of: impl Fn(&A) -> Option<u64>,
        max_gap: u64,
    ) -> Agreement<A, K>
    where
        K: PartialEq + fmt::Debug,
        F: Fn(&str) -> Fut,
        Fut: std::future::Future<Output = Result<A, String>>,
    {
        agree_with_tips(
            &self.swap_evidence,
            servers,
            |server| node_name(server),
            |server| ask(server),
            classify,
            proves_itself,
            tip_of,
            max_gap,
        )
        .await
    }

    /// [`Self::agree_on_with_tips`] for a read of a refund of the node's own payment: `toward_send` is `true` for a
    /// decision that leads toward the send of the refund (see [`crate::swap_evidence::agree_toward_send`]).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn agree_on_toward_send<A, K, F, Fut>(
        &self,
        servers: &[String],
        ask: F,
        classify: impl Fn(&A) -> K,
        proves_itself: impl Fn(&A) -> bool,
        tip_of: impl Fn(&A) -> Option<u64>,
        max_gap: u64,
        toward_send: impl Fn(&K) -> bool + Sync,
    ) -> Agreement<A, K>
    where
        K: PartialEq + fmt::Debug,
        F: Fn(&str) -> Fut,
        Fut: std::future::Future<Output = Result<A, String>>,
    {
        agree_toward_send(
            &self.swap_evidence,
            servers,
            |server| node_name(server),
            |server| ask(server),
            classify,
            proves_itself,
            tip_of,
            max_gap,
            toward_send,
        )
        .await
    }

    /// The text of an undetermined read: what each endpoint said, by host, and the two ways to fix it
    /// (R100 item 9).
    fn undetermined_text(undetermined: &Undetermined) -> String {
        format!(
            "{}; add a lightwalletd server on another host to light_wallet_d_servers, or set swap_evidence_node to \
             one of the listed servers",
            undetermined.to_err_string()
        )
    }

    /// Records the text logged for the undetermined `step`; `true` when it is to be logged (first time, or the text
    /// changed). The record is bounded by [`UNDETERMINED_LOGGED_MAX`]: a step that never settles (a swap that ends
    /// undetermined) is forgotten, oldest first, and is then merely logged once more if it comes back.
    fn note_undetermined(&self, step: &str, text: &str) -> bool {
        let mut logged = self.undetermined_logged.lock();
        match logged.iter().position(|(known, _)| known == step) {
            Some(index) => {
                let changed = logged[index].1 != text;
                logged[index].1 = text.to_owned();
                changed
            },
            None => {
                if logged.len() >= UNDETERMINED_LOGGED_MAX {
                    logged.remove(0);
                }
                logged.push((step.to_owned(), text.to_owned()));
                true
            },
        }
    }

    /// The WARN line of an undetermined read: the coin's ticker, the step (a fixed description of the read), the
    /// reason class, the policy kind and the two fixes. It names no host, label, URL or answer of a node (CRD ch.51
    /// R80/R81); what each node said is a separate DEBUG line.
    fn undetermined_warning(ticker: &str, step: &str, class: &str, kind: &str) -> String {
        format!(
            "{}: the read of {} is undetermined ({}; policy: {}) and the step waits; add a lightwalletd server on \
             another host to light_wallet_d_servers, or set swap_evidence_node to one of the listed servers",
            ticker, step, class, kind
        )
    }

    /// The WARN line of `undetermined` at `step` for this coin: built from the reason class and the policy kind
    /// only, never from the nodes the read names.
    pub(crate) fn warning_of(&self, step: &str, undetermined: &Undetermined) -> String {
        Self::undetermined_warning(
            &self.ticker,
            step,
            Self::reason_class(undetermined.reason),
            self.swap_evidence.kind(),
        )
    }

    /// The reason class of an undetermined read, as a fixed text.
    fn reason_class(reason: UndeterminedReason) -> &'static str {
        match reason {
            UndeterminedReason::Disagree => "the nodes disagree",
            UndeterminedReason::TooFewAnswers => "too few answers",
            UndeterminedReason::TipGap => "tip gap",
            UndeterminedReason::TrustedNodeSilent => "trusted node silent",
        }
    }

    /// Turns an agreement into the decided answer, or into the undetermined read. The read is warned once per
    /// `step` for as long as its class does not change (the WARN names no node); what each node said goes to a
    /// DEBUG line. The error text returned to the caller carries the node labels.
    pub(crate) fn settle<A, K>(&self, step: &str, agreement: Agreement<A, K>) -> Result<(A, K), EvidenceUndetermined> {
        match agreement {
            Agreement::Agreed { answer, decision } => {
                self.undetermined_logged.lock().retain(|(logged, _)| logged != step);
                Ok((answer, decision))
            },
            Agreement::Undetermined(undetermined) => {
                let class = Self::reason_class(undetermined.reason);
                let warning = self.warning_of(step, &undetermined);
                if self.note_undetermined(step, &warning) {
                    common::log::warn!("{}", warning);
                }
                common::log::debug!(
                    "{}: the read of {} is undetermined, what each node said: {}",
                    self.ticker,
                    step,
                    undetermined.to_err_string()
                );
                Err(EvidenceUndetermined {
                    disagree: undetermined.reason == UndeterminedReason::Disagree,
                    class,
                    text: Self::undetermined_text(&undetermined),
                })
            },
        }
    }

    /// `server`'s own chain tip, for a read that must come from that endpoint alone.
    pub(crate) async fn server_tip(&self, server: &str) -> Result<u64, String> {
        let began = self.now();
        let result = self.transport.latest_block(server).await;
        self.exchange_ended(server, began, result.as_ref().map(|_| ()));
        result.map_err(|e| format!("its tip could not be read: {}", self.scrub(&e.to_string(), server)))
    }

    /// The endpoints this backend was built with, in configured order, as the transport connects to them: every
    /// one, admitted or not, suspended or not. They are credentials; a text names one through [`Self::name`].
    pub(crate) fn configured_servers(&self) -> &[String] { &self.servers }

    /// `server`'s own mempool, for a read that must come from that endpoint alone, within `limit` (CRD ch.39
    /// R39.11.5B.8). The exchange is reported like any other (R39.11.31).
    pub(crate) async fn server_mempool(
        &self,
        server: &str,
        limit: Duration,
    ) -> Result<Vec<MempoolTx>, MempoolReadError> {
        let began = self.now();
        let result = self.transport.mempool_txs(server, limit).await;
        self.exchange_ended(server, began, result.as_ref().map(|_| ()));
        result.map_err(|e| MempoolReadError {
            timed_out: e.transport_reason() == Some(FailureReason::Timeout),
            text: self.scrub(&e.to_string(), server),
        })
    }

    /// `server`'s own `GetTransaction` of `txid`, for a read that must come from that endpoint alone.
    async fn server_transaction(&self, server: &str, txid: [u8; 32]) -> Result<RawTx, EndpointError> {
        let began = self.now();
        let result = self.transport.transaction(server, txid).await;
        self.exchange_ended(server, began, result.as_ref().map(|_| ()));
        result
    }

    /// The payment transaction `txid` (internal byte order) as two endpoints on distinct hosts agree on its
    /// bytes, or as the trusted endpoint answers it (R100 item 1). `Err` is the text of a read that could not be
    /// decided.
    pub(crate) async fn payment_agreed(&self, txid: [u8; 32]) -> Result<RawTx, String> {
        self.payment_agreed_of(txid, false).await
    }

    /// [`Self::payment_agreed`] for the node's own payment, found sent: its bytes lead toward the send of its
    /// refund (see [`crate::swap_evidence::agree_toward_send`]).
    pub(crate) async fn own_payment_agreed(&self, txid: [u8; 32]) -> Result<RawTx, String> {
        self.payment_agreed_of(txid, true).await
    }

    async fn payment_agreed_of(&self, txid: [u8; 32], own_payment: bool) -> Result<RawTx, String> {
        let step = format!("the payment transaction {:?}", txid_internal_to_display(txid));
        let servers = self.agreement_servers(own_payment).await.map_err(|e| e.to_string())?;
        let agreement = self
            .agree_on_toward_send(
                &servers,
                |server| {
                    let server = server.to_owned();
                    async move {
                        let raw = self.server_transaction(&server, txid).await.map_err(|e| {
                            let text = self.scrub(&e.to_string(), &server);
                            format!("GetTransaction failed: {}", text)
                        })?;
                        Ok(raw)
                    }
                },
                |raw| <[u8; 32]>::from(Sha256::digest(&raw.data)),
                |_| false,
                |_| None,
                0,
                |_| own_payment,
            )
            .await;
        self.settle(&step, agreement)
            .map(|(raw, _)| raw)
            .map_err(|undetermined| undetermined.text)
    }

    /// The admitted endpoints an agreeing read asks: none under `Insufficient`, which asks nothing, unless the read
    /// leads `toward_send` of a refund inside a relaxing scope of [`crate::one_host_refund`].
    async fn agreement_servers(&self, toward_send: bool) -> Result<Vec<String>, LightwalletdError> {
        if matches!(self.swap_evidence, SwapEvidencePolicy::Insufficient { .. })
            && !(toward_send && crate::one_host_refund::relaxes())
        {
            return Ok(Vec::new());
        }
        self.admitted_ordered().await
    }

    /// Whether `tx_hash` (display order) has `confirmations` confirmations, as two endpoints on distinct hosts
    /// agree on it, or as the trusted endpoint answers it (R100 item 1). Each endpoint reads the transaction and
    /// the tip itself.
    pub(crate) async fn confirmations_agreed(
        &self,
        tx_hash: &H256Json,
        expiry_height: u32,
        confirmations: u32,
    ) -> Result<ConfirmationDecision, String> {
        let txid = txid_display_to_internal(tx_hash);
        let step = format!("the confirmations of the transaction {:?}", tx_hash);
        let servers = self.agreement_servers(false).await.map_err(|e| e.to_string())?;
        let agreement = self
            .agree_on_with_tips(
                &servers,
                |server| {
                    let server = server.to_owned();
                    async move {
                        let tip = self.server_tip(&server).await?;
                        let decision = match self.server_transaction(&server, txid).await {
                            Ok(raw) => {
                                if confirmation_depth(tip, raw.height) >= u64::from(confirmations) {
                                    ConfirmationDecision::Reached
                                } else {
                                    ConfirmationDecision::NotYet
                                }
                            },
                            Err(EndpointError::NotFound(_)) => {
                                if expiry_height > 0 && tip > u64::from(expiry_height) {
                                    ConfirmationDecision::MissingExpired
                                } else {
                                    ConfirmationDecision::MissingNotExpired
                                }
                            },
                            Err(e) => {
                                return Err(format!(
                                    "GetTransaction failed: {}",
                                    self.scrub(&e.to_string(), &server)
                                ))
                            },
                        };
                        Ok((decision, tip))
                    }
                },
                |(decision, _)| *decision,
                |_| false,
                |(_, tip)| Some(*tip),
                CONFIRMATION_MAX_TIP_GAP_BLOCKS,
            )
            .await;
        self.settle(&step, agreement)
            .map(|((decision, _), _)| decision)
            .map_err(|undetermined| undetermined.text)
    }

    /// Whether the chain tip is past `height`, as two endpoints on distinct hosts agree on it, or as the trusted
    /// endpoint answers it (R100 item 1); each reads its own tip. `Err` is an undetermined read (one answer, a
    /// disagreement, an `Insufficient` coin, a silent trusted node): the caller must then treat the tip as not
    /// past, never as past.
    pub(crate) async fn tip_past_agreed(&self, height: u64) -> Result<bool, String> {
        let step = format!("whether the chain tip is past height {}", height);
        let servers = self.agreement_servers(false).await.map_err(|e| e.to_string())?;
        let agreement = self
            .agree_on_with_tips(
                &servers,
                |server| {
                    let server = server.to_owned();
                    async move { self.server_tip(&server).await }
                },
                |tip| *tip > height,
                |_| false,
                |tip| Some(*tip),
                EXPIRY_MAX_TIP_GAP_BLOCKS,
            )
            .await;
        self.settle(&step, agreement)
            .map(|(_, past)| past)
            .map_err(|undetermined| undetermined.text)
    }

    /// Whether the chain time of the refund gate has passed `locktime`, as two endpoints on distinct hosts agree
    /// on it, or as the trusted endpoint answers it (R100 item 1). Each endpoint computes the median time past
    /// of the last `count` blocks ending at its own tip from its own blocks. Two endpoints that both say "past"
    /// agree even when their medians differ. The answer is the median of the first agreeing endpoint. A time past
    /// the lock leads toward the send of the refund (see [`crate::swap_evidence::agree_toward_send`]).
    pub(crate) async fn median_time_past_agreed(&self, count: u64, locktime: u64) -> Result<u32, String> {
        let step = format!("the chain time for the lock time {}", locktime);
        let servers = self.agreement_servers(true).await.map_err(|e| e.to_string())?;
        let agreement = self
            .agree_on_toward_send(
                &servers,
                |server| {
                    let server = server.to_owned();
                    async move { self.server_median_time_past(&server, count).await }
                },
                |(mtp, _)| {
                    if u64::from(*mtp) > locktime {
                        LockTimeState::Past
                    } else {
                        LockTimeState::NotPast
                    }
                },
                |_| false,
                |(_, tip)| Some(*tip),
                CHAIN_TIME_MAX_TIP_GAP_BLOCKS,
                |state| *state == LockTimeState::Past,
            )
            .await;
        self.settle(&step, agreement)
            .map(|((mtp, _), _)| mtp)
            .map_err(|undetermined| undetermined.text)
    }

    /// The median time past of the last `count` blocks ending at `server`'s tip, from `server`'s blocks only, with
    /// that tip height.
    async fn server_median_time_past(&self, server: &str, count: u64) -> Result<(u32, u64), String> {
        if count == 0 || count > MEDIAN_TIME_WINDOW_MAX {
            return Err(format!(
                "median-time window of {} blocks is outside 1..={}",
                count, MEDIAN_TIME_WINDOW_MAX
            ));
        }
        let tip = self.server_tip(server).await?;
        let first = tip.saturating_sub(count - 1).max(1);
        let mut times = Vec::with_capacity(count as usize);
        for height in first..=tip {
            let began = self.now();
            let result = self.transport.block_time(server, height).await;
            self.exchange_ended(server, began, result.as_ref().map(|_| ()));
            times.push(result.map_err(|e| {
                let text = self.scrub(&e.to_string(), server);
                format!("GetBlock of height {} failed: {}", height, text)
            })?);
        }
        median(times.as_mut_slice())
            .map(|mtp| (mtp, tip))
            .ok_or_else(|| "empty median-time window".to_owned())
    }

    /// The name a text uses for `server`, one of the endpoints this backend was built with (R39.11.29): its
    /// host-only form, or a placeholder with its position in the configured list.
    pub(crate) fn name(&self, server: &str) -> String {
        match self.servers.iter().position(|s| s == server) {
            Some(index) => self.labels[index].clone(),
            None => lightwalletd_endpoint_label(server, 0),
        }
    }

    /// Replaces the clock the suspensions are measured by.
    #[cfg(test)]
    pub(crate) fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// Removes the endpoint's URL from a lower layer's `text` before it is logged or returned (R39.11.29).
    pub(crate) fn scrub(&self, text: &str, server: &str) -> String { scrub_lightwalletd_text(text, server) }

    // ---- suspension (R39.11.31) ----------------------------------------------------------------

    fn now(&self) -> f64 { (self.clock)() }

    /// The position of `server` in [`Self::servers`], which is its number in the record of the endpoints' health.
    fn node(&self, server: &str) -> Option<usize> { self.servers.iter().position(|s| s == server) }

    /// `server` as its exchanges are reported; `None` for a server this backend was not built with.
    fn endpoint(&self, server: &str) -> Option<EndpointRecord> {
        let node = self.node(server)?;
        Some(EndpointRecord {
            health: self.health.clone(),
            latest_failed: self.latest_failed.clone(),
            clock: self.clock.clone(),
            node,
            server: server.to_owned(),
            name: self.labels[node].clone(),
        })
    }

    /// An exchange with `server` that began at `began` gave a result, or ended as the error says: what suspends the
    /// endpoint and what ends its suspension ([`EndpointRecord::exchange_ended`]).
    pub(crate) fn exchange_ended(&self, server: &str, began: f64, result: Result<(), &EndpointError>) {
        if let Some(endpoint) = self.endpoint(server) {
            endpoint.exchange_ended(began, result);
        }
    }

    /// Whether `server` is suspended right now.
    pub(crate) fn is_suspended(&self, server: &str) -> bool {
        let health = self.node(server).and_then(|node| self.health.health(node, self.now()));
        health.map_or(false, |health| health.state == NodeState::OnHold)
    }

    /// The readiness check before a swap starts (maintainer decision of 2026-11-25/26 under CRD ch.51 R100) of the
    /// coin `ticker` under its effective `policy`, over the admitted endpoints only, the ones the swap reads ask
    /// ([`LightwalletdBackend::last_admitted`], read without evaluating it, so a stale admission is used as it is and
    /// no admission round ever runs here): an excluded endpoint never counts, a trusted one included, and when no
    /// endpoint is admitted, or no admission has run yet, none answers. An endpoint counts as answering when it answered within
    /// [`crate::swap_evidence::READY_WINDOW_SECS`]; otherwise, and only while the answering hosts are not enough, it
    /// is asked for its latest block, bounded by the probe timeout, in a series of attempts, at most once per
    /// window per host (`mode`: who asks, [`crate::swap_evidence::ReadyMode`]). What a probe found is reported like any
    /// other exchange (status note of 2026-12-15 after R39.11.31, item (c)).
    ///
    /// # Errors
    ///
    /// The text of [`crate::swap_evidence::not_ready_text`], which names the coin and the kind only.
    pub(crate) async fn swap_evidence_ready(
        &self,
        ticker: &str,
        policy: &SwapEvidencePolicy,
        mode: crate::swap_evidence::ReadyMode,
    ) -> Result<(), String> {
        use crate::swap_evidence::{evidence_ready, shared_readiness_probes, HostReadiness, ReadyScope,
                                   READY_WINDOW_SECS};

        let admitted = match policy {
            // Decided without any endpoint.
            SwapEvidencePolicy::NotAdopted | SwapEvidencePolicy::Insufficient { .. } => Vec::new(),
            // The last admission, stale or not, and never a new round: the check must not wait on the probes of an
            // admission. No admission yet admits no endpoint, so no endpoint answers for the check.
            _ => self.last_admitted(),
        };
        let now = self.now();
        let scope = format!("zhtlc:{ticker}");
        evidence_ready(
            ticker,
            policy,
            &admitted,
            |server| node_name(server),
            |server| match self.node(server) {
                Some(node) if self.health.heard_within(node, now, READY_WINDOW_SECS) => HostReadiness::Answering,
                _ => HostReadiness::Unknown,
            },
            shared_readiness_probes(),
            ReadyScope {
                key: &scope,
                platform: ticker,
            },
            mode,
            |server| {
                let transport = self.transport.clone();
                let server = server.clone();
                let endpoint = self.endpoint(&server);
                move |_bound| {
                    let transport = transport.clone();
                    let server = server.clone();
                    let endpoint = endpoint.clone();
                    async move {
                        let began = endpoint.as_ref().map_or(0., |endpoint| (endpoint.clock)());
                        let mut exchange = ProbeExchange { endpoint, began };
                        let result = transport.latest_block(&server).await;
                        exchange.ended(result.as_ref().map(|_| ()));
                        result.is_ok()
                    }
                }
            },
        )
        .await
    }

    /// Makes the cached admission `age` older, as if it had run that long ago.
    #[cfg(test)]
    pub(crate) fn age_admission(&self, age: Duration) {
        if let Some(cached) = self.cached.lock().as_mut() {
            cached.at -= age;
        }
    }

    /// Forgets every endpoint's last answer, as if none had answered within the readiness window.
    #[cfg(test)]
    pub(crate) fn forget_readiness_answers(&self) {
        let before_the_window = self.now() - crate::swap_evidence::READY_WINDOW_SECS;
        for node in 0..self.servers.len() {
            self.health.served(node, before_the_window);
        }
    }

    /// `endpoints` with the suspended ones moved behind the others: the unsuspended ones first, in configured
    /// order, then the suspended ones, in configured order (R39.11.31(c), (d)).
    pub(crate) fn unsuspended_first(&self, endpoints: Vec<String>) -> Vec<String> {
        let (suspended, ready): (Vec<String>, Vec<String>) = endpoints.into_iter().partition(|s| self.is_suspended(s));
        ready.into_iter().chain(suspended).collect()
    }

    /// Replaces the time between the evaluations of an activation.
    #[cfg(test)]
    pub(crate) fn with_activation_gap(mut self, gap: Duration) -> Self {
        self.activation_gap = gap;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_endpoint_budget(mut self, budget: Duration) -> Self {
        self.endpoint_budget = budget;
        self
    }

    pub(crate) fn bind_wallet(&self, store: Arc<dyn WalletBranchStore>) {
        *self.wallet.lock() = Some(store);
        *self.cached.lock() = None;
    }

    /// The cached admitted endpoints (configured spelling), in configured order. `None` when the admission is due: none is
    /// cached, the cached one is [`ADMISSION_REEVALUATION_INTERVAL`] old, or it is due early (status note of 2026-12-15
    /// after R39.11.31, item (g)).
    fn fresh_admission(&self) -> Option<Vec<String>> {
        self.cached
            .lock()
            .as_ref()
            .filter(|cached| cached.at.elapsed() < ADMISSION_REEVALUATION_INTERVAL && !self.due_early(&cached.outcome))
            .map(|cached| self.to_servers(&cached.outcome.admitted))
    }

    /// Whether the admission is evaluated again before its time: the latest exchange with every admitted endpoint failed
    /// at transport level, and an endpoint that was unreachable during the admission may be back.
    fn due_early(&self, outcome: &AdmissionOutcome) -> bool {
        !outcome.admitted.is_empty()
            && !outcome.unreachable.is_empty()
            && self
                .labels
                .iter()
                .zip(self.latest_failed.iter())
                .filter(|(label, _)| outcome.admitted.contains(label))
                .all(|(_, failed)| failed.load(AtomicOrdering::SeqCst))
    }

    /// The endpoints of the last admission (configured spelling, configured order), also when a new one is due; empty when
    /// none has run yet. Never starts an admission round.
    fn last_admitted(&self) -> Vec<String> {
        self.cached
            .lock()
            .as_ref()
            .map(|cached| self.to_servers(&cached.outcome.admitted))
            .unwrap_or_default()
    }

    /// The configured spelling of each endpoint named by one of `labels`.
    fn to_servers(&self, labels: &[String]) -> Vec<String> {
        labels
            .iter()
            .filter_map(|label| self.labels.iter().position(|l| l == label))
            .map(|index| self.servers[index].clone())
            .collect()
    }

    /// The endpoints that may be used, in configured order. Re-evaluated every [`ADMISSION_REEVALUATION_INTERVAL`], and
    /// earlier when every one of them has failed and another one was unreachable ([`Self::fresh_admission`]); never cached
    /// for the coin's lifetime.
    ///
    /// The probe asks every configured endpoint, suspended or not (R39.11.31(e)), so that a suspension never
    /// changes the branch vote, the consensus height or the failure reported.
    pub(crate) async fn admitted(&self) -> Result<Vec<String>, LightwalletdError> {
        self.evaluated_admission(None).await.map_err(|failure| failure.error)
    }

    /// [`Self::admitted_ordered`] for the activation of the coin (status note of 2026-12-15 after R39.11.31, item (e)).
    /// While no endpoint answers at all, the admission is evaluated again [`ACTIVATION_EVALUATION_GAP`] after it ended:
    /// at most [`ACTIVATION_EVALUATIONS`] times, and never later than [`ACTIVATION_LAST_EVALUATION`] after the first one
    /// began. The failures of one endpoint in all of them are one failure (CRD ch.64 R64.8 item 4).
    pub(crate) async fn admitted_at_activation(&self) -> Result<Vec<String>, LightwalletdError> {
        let began = self.now();
        let mut evaluations = 1;
        loop {
            let failure = match self.evaluated_admission(Some(began)).await {
                Ok(admitted) => return Ok(self.unsuspended_first(admitted)),
                Err(failure) => failure,
            };
            let next_after = self.now() + self.activation_gap.as_secs_f64() - began;
            if !failure.no_answer
                || evaluations >= ACTIVATION_EVALUATIONS
                || next_after > ACTIVATION_LAST_EVALUATION.as_secs_f64()
            {
                return Err(failure.error);
            }
            common::log::info!("lightwalletd admission: no endpoint answered, the endpoints are asked again");
            tokio::time::sleep(self.activation_gap).await;
            evaluations += 1;
        }
    }

    /// One read of `server` for the admission, within [`PROBE_TIMEOUT`], reported like any other exchange
    /// (R39.11.31(e)). `wait_began` is when the wait began that counts as one exchange (CRD ch.64 R64.8 item 4).
    async fn probe_read<T>(
        &self,
        server: &str,
        wait_began: Option<f64>,
        op: &'static str,
        read: impl std::future::Future<Output = Result<T, EndpointError>>,
    ) -> Result<T, EndpointError> {
        let began = wait_began.unwrap_or_else(|| self.now());
        let result = tokio::time::timeout(PROBE_TIMEOUT, read).await.unwrap_or_else(|_| {
            let text = format!("{} timed out", op);
            Err(EndpointError::Transport(FailureReason::Timeout, text))
        });
        self.exchange_ended(server, began, result.as_ref().map(|_| ()));
        result
    }

    /// Admission is this family's check of its endpoints (status note of 2026-12-15 after R39.11.31, item (d)): an
    /// admitted endpoint passed it, every other one is left out as not checked yet, whatever the verdict was. Being
    /// excluded suspends no endpoint.
    ///
    /// An admitted endpoint that was not left out has nothing to pass: its answered reads have ended its suspension
    /// already, and a failure that another call reported since then, while the evaluation waited for a slower endpoint,
    /// stands.
    fn note_admission(&self, admitted: &[String]) {
        let now = self.now();
        for (node, label) in self.labels.iter().enumerate() {
            if !admitted.contains(label) {
                self.health.leave_out(node, LeftOutCause::NotChecked);
            } else if self
                .health
                .health(node, now)
                .map_or(false, |health| health.left_out.is_some())
            {
                self.health.check_passed(node, now);
            }
        }
    }

    /// The admission [`Self::admitted`] describes: the cached one while it is fresh, a new evaluation otherwise.
    async fn evaluated_admission(&self, wait_began: Option<f64>) -> Result<Vec<String>, AdmissionFailure> {
        if let Some(admitted) = self.fresh_admission() {
            return Ok(admitted);
        }
        let _evaluating = self.evaluating.lock().await;
        if let Some(admitted) = self.fresh_admission() {
            return Ok(admitted);
        }
        let early =
            matches!(&*self.cached.lock(), Some(cached) if cached.at.elapsed() < ADMISSION_REEVALUATION_INTERVAL);
        if early {
            common::log::info!(
                "lightwalletd admission: every admitted endpoint failed, the endpoints are checked again early"
            );
        }

        // Admission works on the endpoints' names, which are unique within the list (R39.11.29).
        let reads = join_all(
            self.servers
                .iter()
                .zip(self.labels.iter().cloned())
                .map(|(server, label)| async move {
                    let info = self
                        .probe_read(server, wait_began, "GetLightdInfo", self.transport.light_info(server))
                        .await;
                    let probe = match info {
                        Ok(info) => {
                            let cache_height = self
                                .probe_read(
                                    server,
                                    wait_began,
                                    "GetLatestBlock",
                                    self.transport.cache_height(server),
                                )
                                .await
                                .map_err(|e| self.scrub(&e.to_string(), server));
                            Ok(AdmissionProbe { info, cache_height })
                        },
                        Err(e) => Err(e),
                    };
                    let no_answer = matches!(probe, Err(EndpointError::Transport(..)));
                    let probe = probe.map_err(|e| self.scrub(&e.to_string(), server));
                    ((label, probe), no_answer)
                }),
        )
        .await;
        let (probes, unanswered): (Vec<_>, Vec<bool>) = reads.into_iter().unzip();

        let store = self.wallet.lock().clone();
        let wallet_state = match &store {
            Some(store) => store.state().map_err(|e| {
                LightwalletdError::InvalidRequest(format!("cannot read the wallet's consensus branch binding: {}", e))
            })?,
            None => WalletBranchState::default(),
        };

        common::log::info!(
            "lightwalletd admission: probed {} endpoint(s): {}",
            probes.len(),
            describe_probes(&probes)
        );
        let outcome = decide_admission_at(probes, &self.policy, &wallet_state, common::now_ms() / 1000);
        match outcome {
            Ok(outcome) => {
                for (server, reason) in &outcome.excluded {
                    common::log::warn!("lightwalletd endpoint {} excluded: {}", server, reason);
                }
                for (server, error) in &outcome.unreachable {
                    common::log::warn!("lightwalletd endpoint {} unreachable: {}", server, error);
                }
                common::log::info!(
                    "lightwalletd admission: admitted {} of {} endpoint(s): {}",
                    outcome.admitted.len(),
                    self.servers.len(),
                    outcome.admitted.join(", ")
                );
                if let (Some(branch), Some(store)) = (outcome.branch_to_record, &store) {
                    if let Err(e) = store.record(branch) {
                        common::log::warn!("could not record consensus branch {:08x}: {}", branch, e);
                    }
                }
                self.note_admission(&outcome.admitted);
                let admitted = self.to_servers(&outcome.admitted);
                *self.cached.lock() = Some(CachedAdmission {
                    at: Instant::now(),
                    outcome,
                });
                Ok(admitted)
            },
            Err(e) => {
                common::log::error!("lightwalletd admission failed, no endpoint is usable: {}", e);
                self.note_admission(&[]);
                *self.cached.lock() = None;
                Err(AdmissionFailure {
                    no_answer: !unanswered.is_empty() && unanswered.into_iter().all(|no_answer| no_answer),
                    error: e,
                })
            },
        }
    }

    /// The admitted endpoints in the order an operation tries them: those that are not suspended in configured
    /// order, then the suspended ones in configured order (R39.11.31(c), (d)). Admission itself is unchanged by
    /// suspension.
    pub(crate) async fn admitted_ordered(&self) -> Result<Vec<String>, LightwalletdError> {
        self.admitted().await.map(|admitted| self.unsuspended_first(admitted))
    }

    /// The endpoints excluded by the latest admission decision, each with its reason
    /// (R39.11.7a(f)). The endpoint is named host-only (R39.11.29).
    pub(crate) fn excluded_endpoints(&self) -> Vec<(String, String)> {
        self.cached
            .lock()
            .as_ref()
            .map(|cached| {
                cached
                    .outcome
                    .excluded
                    .iter()
                    .map(|(server, reason)| (server.clone(), reason.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Runs `call` on the admitted endpoints: those that are not suspended first, in configured order, then
    /// the suspended ones (R39.11.31). The operation fails only after every admitted endpoint has failed
    /// (R39.11.3); a service-level broadcast rejection stops at once, because every honest endpoint would
    /// reproduce it (R39.11.4), and suspends nothing (R39.11.31(h)).
    ///
    /// Passing admission does not make an endpoint usable for every method -- one endpoint answers
    /// `GetLightdInfo` and then fails the method actually needed -- so a failure here moves on to the
    /// next endpoint, and a total failure forces the next call to re-evaluate admission.
    async fn call<T>(
        &self,
        op: &'static str,
        call: impl Fn(Arc<dyn LightwalletdTransport>, String) -> BoxFuture<'static, Result<T, EndpointError>>,
    ) -> Result<T, LightwalletdError> {
        self.call_for(op, None, call).await
    }

    /// [`Self::call`] for a broadcast: `txid` is the identifier of the transaction, computed locally, that a
    /// rejection names in its log line (R39.11.30).
    async fn call_for<T>(
        &self,
        op: &'static str,
        txid: Option<&str>,
        call: impl Fn(Arc<dyn LightwalletdTransport>, String) -> BoxFuture<'static, Result<T, EndpointError>>,
    ) -> Result<T, LightwalletdError> {
        let admitted = self.admitted_ordered().await?;
        let mut errors = Vec::new();
        let mut explicitly_missing = false;
        for server in admitted {
            let began = self.now();
            let result = call(self.transport.clone(), server.clone()).await;
            self.exchange_ended(&server, began, result.as_ref().map(|_| ()));
            match result {
                Ok(value) => return Ok(value),
                Err(EndpointError::Rejected { code, message }) => {
                    return Err(self.rejected(&server, txid, code, message));
                },
                Err(e) => {
                    explicitly_missing |= matches!(e, EndpointError::NotFound(_));
                    let text = self.scrub(&e.to_string(), &server);
                    common::log::debug!("lightwalletd {} on {} failed: {}", op, self.name(&server), text);
                    errors.push(format!("{}: {}", self.name(&server), text));
                },
            }
        }
        *self.cached.lock() = None;
        let errors = errors.join("; ");
        if explicitly_missing {
            return Err(LightwalletdError::NoSuchTransaction(errors));
        }
        Err(LightwalletdError::AllFailed { op, errors })
    }

    /// The error of a broadcast that `server` rejected, and the one `warn` line that says so (R39.11.30). The
    /// rejection does not suspend the endpoint.
    fn rejected(&self, server: &str, txid: Option<&str>, code: i32, message: String) -> LightwalletdError {
        let endpoint = self.name(server);
        let message = self.scrub(&message, server);
        common::log::warn!(
            "lightwalletd endpoint {} rejected transaction {}: code {}, message {}",
            endpoint,
            txid.unwrap_or("(identifier not computed)"),
            code,
            message
        );
        LightwalletdError::BroadcastRejected {
            endpoint,
            code,
            message,
        }
    }

    /// A tip read plus the highest tip seen before it. This is the only height source of the coin.
    pub(crate) async fn fresh_tip(&self) -> Result<FreshTip, LightwalletdError> {
        let read = self
            .call("GetLatestBlock", |t, s| async move { t.latest_block(&s).await }.boxed())
            .await?;
        let highest_before = self.highest_tip.fetch_max(read, AtomicOrdering::SeqCst);
        Ok(FreshTip { read, highest_before })
    }

    /// The coin's current block: monotonic non-decreasing within an activation (R39.11.10).
    pub(crate) async fn chain_tip(&self) -> Result<u64, LightwalletdError> {
        self.fresh_tip().await.map(|tip| tip.monotonic())
    }

    /// The tip confirmations and expiry are judged against: the fresh read, never the monotonic
    /// height (R39.11.10a).
    pub(crate) async fn confirmation_tip(&self) -> Result<u64, LightwalletdError> {
        self.fresh_tip().await.map(|tip| tip.confirmation_height())
    }

    /// What `GetLightdInfo` reports, from the first admitted endpoint that answers.
    pub(crate) async fn server_info(&self) -> Result<ServerInfo, LightwalletdError> {
        self.call("GetLightdInfo", |t, s| async move { t.light_info(&s).await }.boxed())
            .await
    }

    /// The Sapling activation height admission holds every endpoint to: the floor of any block read.
    pub(crate) fn sapling_activation_height(&self) -> u64 { self.policy.sapling_activation_height }

    pub(crate) async fn block_time(&self, height: u64) -> Result<u32, LightwalletdError> {
        self.call("GetBlock", move |t, s| {
            async move { t.block_time(&s, height).await }.boxed()
        })
        .await
    }

    /// The block hash `GetBlock` reports for `height`, from the first admitted endpoint that answers: the
    /// reference the chain-identity check of the Electrum fallback compares a server's header with
    /// (R39.11.25(a)).
    pub(crate) async fn block_hash(&self, height: u64) -> Result<[u8; 32], LightwalletdError> {
        self.call("GetBlock", move |t, s| {
            async move { t.block_hash(&s, height).await }.boxed()
        })
        .await
    }

    pub(crate) async fn median_time_past(&self, starting_block: u64, count: u64) -> Result<u32, LightwalletdError> {
        if count == 0 || count > MEDIAN_TIME_WINDOW_MAX {
            return Err(LightwalletdError::InvalidRequest(format!(
                "median-time window of {} blocks is outside 1..={}",
                count, MEDIAN_TIME_WINDOW_MAX
            )));
        }
        let first = starting_block.saturating_sub(count - 1).max(1);
        let mut times = Vec::with_capacity(count as usize);
        for height in first..=starting_block {
            times.push(self.block_time(height).await?);
        }
        median(times.as_mut_slice())
            .ok_or_else(|| LightwalletdError::InvalidRequest("empty median-time window".to_owned()))
    }

    pub(crate) async fn transaction(&self, txid_internal: [u8; 32]) -> Result<RawTx, LightwalletdError> {
        self.call("GetTransaction", move |t, s| {
            async move { t.transaction(&s, txid_internal).await }.boxed()
        })
        .await
    }

    /// Broadcasts the transaction. The answer is the identifier the server's node accepted it under, when the
    /// service returned one.
    pub(crate) async fn send_transaction(&self, data: Vec<u8>) -> Result<Option<String>, LightwalletdError> {
        // The identifier is computed from the bytes, as the broadcast path does (the answer may carry the
        // accepted identifier, which the caller logs); a rejection names it (R39.11.30).
        let txid = ZTransaction::read(data.as_slice(), BranchId::Sapling)
            .map(|parsed| format!("{:?}", txid_internal_to_display(*parsed.txid().as_ref())))
            .unwrap_or_else(|_| "(unreadable transaction)".to_owned());
        self.call_for("SendTransaction", Some(&txid), move |t, s| {
            let data = data.clone();
            async move { t.send_transaction(&s, data).await }.boxed()
        })
        .await
    }

    fn refuse_script_hash(&self, address: &Address, op: &'static str) -> Result<(), LightwalletdError> {
        if address.prefix == self.addressing.p2sh_prefix {
            return Err(LightwalletdError::Unsupported {
                op,
                reason: "the serving node's address index files every output under the pubkey-hash key type, so a \
                         script-hash address returns an empty success forever (R39.11.4d); an empty result would \
                         read as 'not spent' or 'zero balance'",
            });
        }
        Ok(())
    }

    pub(crate) async fn taddr_balance(&self, addresses: Vec<Address>) -> Result<i64, LightwalletdError> {
        for address in &addresses {
            self.refuse_script_hash(address, "GetTaddressBalance")?;
        }
        let addresses: Vec<String> = addresses.iter().map(|a| a.to_string()).collect();
        self.call("GetTaddressBalance", move |t, s| {
            let addresses = addresses.clone();
            async move { t.taddr_balance(&s, addresses).await }.boxed()
        })
        .await
    }

    pub(crate) async fn address_utxos(&self, address: &Address) -> Result<Vec<TransparentUtxo>, LightwalletdError> {
        self.refuse_script_hash(address, "GetAddressUtxos")?;
        let address = address.to_string();
        self.call("GetAddressUtxos", move |t, s| {
            let address = address.clone();
            async move { t.address_utxos(&s, &address).await }.boxed()
        })
        .await
    }
}

/// The identifier of a successful `SendTransaction` answer: the service puts the identifier the node accepted
/// into the message when the code is 0. An empty message means none was returned.
fn accepted_identifier(response: z_coin_grpc::SendResponse) -> Result<Option<String>, EndpointError> {
    if response.error_code != 0 {
        return Err(EndpointError::Rejected {
            code: response.error_code,
            message: response.error_message,
        });
    }
    // The message may be the raw JSON result of the node's call: the identifier in double quotes.
    let message = response.error_message.trim();
    let message = message
        .strip_prefix('"')
        .and_then(|m| m.strip_suffix('"'))
        .unwrap_or(message)
        .trim();
    Ok((!message.is_empty()).then(|| message.to_owned()))
}

/// Whether the identifier the server returned is the one computed locally; `None` when none was returned. Both
/// are in display order; the comparison ignores case and surrounding whitespace.
fn returned_identifier_matches(local: &str, returned: Option<&str>) -> Option<bool> {
    returned.map(|returned| returned.trim().eq_ignore_ascii_case(local.trim()))
}

/// Logs the identifier the server returned beside the locally computed one, and warns when they differ.
fn log_accepted_identifier(local: &str, returned: Option<&str>) {
    match (returned_identifier_matches(local, returned), returned) {
        (Some(true), Some(returned)) => {
            common::log::info!("broadcast of {}: the server returned {}", local, returned.trim())
        },
        (Some(false), Some(returned)) => common::log::warn!(
            "broadcast of {}: the server returned a different identifier {}",
            local,
            returned.trim()
        ),
        _ => (),
    }
}

// ---------------------------------------------------------------------------------------------
// The UTXO RPC client
// ---------------------------------------------------------------------------------------------

/// The Light-mode ZHTLC coin's UTXO RPC client (R39.11.4g). Cheap to clone.
#[derive(Clone, Debug)]
pub struct LightwalletdClient(pub(crate) Arc<LightwalletdBackend>);

impl LightwalletdClient {
    pub(crate) fn new(
        transport: Arc<dyn LightwalletdTransport>,
        servers: Vec<String>,
        params: &ZcoinConsensusParams,
        addressing: HtlcAddressing,
    ) -> Self {
        LightwalletdClient(Arc::new(LightwalletdBackend::new(
            transport,
            servers,
            AdmissionPolicy::from_params(params),
            addressing,
        )))
    }

    pub(crate) fn connect(
        servers: Vec<String>,
        params: &ZcoinConsensusParams,
        ironwood_activation_time: Option<u32>,
        addressing: HtlcAddressing,
        swap_evidence: SwapEvidencePolicy,
        ticker: &str,
        node_holds: NodeHoldSettings,
    ) -> Self {
        LightwalletdClient(Arc::new(
            LightwalletdBackend::new(
                Arc::new(GrpcTransport::default()),
                servers,
                AdmissionPolicy::from_params(params).with_ironwood_activation_time(ironwood_activation_time),
                addressing,
            )
            .with_node_holds(node_holds)
            .with_swap_evidence(swap_evidence)
            .with_ticker(ticker),
        ))
    }

    pub(crate) fn backend(&self) -> &Arc<LightwalletdBackend> { &self.0 }

    /// Raw transaction bytes and mined height by txid in display order.
    pub(crate) async fn raw_transaction(&self, txid_display: &H256Json) -> Result<RawTx, LightwalletdError> {
        self.0.transaction(txid_display_to_internal(txid_display)).await
    }

    /// The broadcast of `send_raw_transaction`, whose result it answers, with whether that result is the service's
    /// refusal of the transaction (CRD ch.51 R114 item 2). Any other failure, a "not found" answer included, is no
    /// refusal.
    pub(crate) async fn send_raw_transaction_typed(&self, tx: BytesJson) -> (UtxoRpcResult<H256Json>, bool) {
        // The answer may carry the accepted identifier, which is logged below; the identifier returned
        // comes from the bytes. The Zcash reader is used because the shared UTXO parser misreads version 5 and 6.
        let parsed = match ZTransaction::read(tx.0.as_slice(), BranchId::Sapling) {
            Ok(parsed) => parsed,
            Err(e) => {
                let error = MmError::new(UtxoRpcError::InvalidResponse(format!(
                    "cannot read the transaction: {}",
                    e
                )));
                return (Err(error), false);
            },
        };
        let txid = txid_internal_to_display(*parsed.txid().as_ref());
        match self.0.send_transaction(tx.0).await {
            Ok(accepted) => {
                log_accepted_identifier(&format!("{:?}", txid), accepted.as_deref());
                (Ok(txid), false)
            },
            Err(e) => {
                let refused = matches!(e, LightwalletdError::BroadcastRejected { .. });
                (Err(e.into_rpc_error("SendTransaction")), refused)
            },
        }
    }

    /// Broadcasts the recorded bytes `tx` again; when the service refuses them, asks it for the transaction by its id
    /// (CRD ch.51 R117 item 4). Only an answer with the transaction counts as known.
    pub(crate) async fn rebroadcast_recorded(&self, tx: Vec<u8>) -> crate::broadcast_watch::RecordedRebroadcast {
        use crate::broadcast_watch::RecordedRebroadcast;
        let txid_internal = ZTransaction::read(tx.as_slice(), BranchId::Sapling).map(|parsed| *parsed.txid().as_ref());
        match self.send_raw_transaction_typed(BytesJson::from(tx)).await {
            (Ok(_), _) => RecordedRebroadcast::Accepted,
            (Err(e), true) => {
                let known_to_server = match txid_internal {
                    Ok(id) => self.0.transaction(id).await.is_ok(),
                    Err(_) => false,
                };
                RecordedRebroadcast::Refused {
                    text: e.to_string(),
                    known_to_server,
                }
            },
            (Err(e), false) => RecordedRebroadcast::Unknown(e.to_string()),
        }
    }

    /// Waits until `tx_hash` (display order) has `confirmations` confirmations, derived locally from
    /// the transaction's mined height and the tip (R39.11.4e). There is no notarized depth to wait
    /// for: a ZHTLC coin has no notarized confirmation count, so `requires_notarization` has no
    /// effect on it and is not taken here (R39.11.4e, D39.11.f).
    ///
    /// A transaction that cannot be fetched while the tip has passed its expiry height is **not**
    /// declared expired unless the service explicitly answered "no such transaction": a backend that
    /// has not indexed it looks identical, and the two are reported differently (R39.11.12).
    pub(crate) async fn wait_for_confirmations(
        &self,
        tx_hash: H256Json,
        expiry_height: u32,
        confirmations: u32,
        wait_until: u64,
        check_every: u64,
    ) -> Result<(), String> {
        loop {
            if common::now_ms() / 1000 > wait_until {
                return Err(format!(
                    "Waited too long until {} for transaction {:?} to be confirmed {} times",
                    wait_until, tx_hash, confirmations
                ));
            }

            if self.0.reads_agree() {
                // R100: the final decision is the agreement of two endpoints on distinct hosts (or the trusted
                // endpoint's answer), each reading the transaction and its own tip.
                match self
                    .0
                    .confirmations_agreed(&tx_hash, expiry_height, confirmations)
                    .await
                {
                    Ok(ConfirmationDecision::Reached) => return Ok(()),
                    Ok(ConfirmationDecision::MissingExpired) => {
                        return Err(format!(
                            "The transaction {:?} has expired: the endpoints answered that they have no such \
                             transaction and the tip is past its expiry height {}",
                            tx_hash, expiry_height
                        ))
                    },
                    Ok(decision) => common::log::info!(
                        "Waiting for tx {:?} confirmations, required {}: {:?}",
                        tx_hash,
                        confirmations,
                        decision
                    ),
                    Err(e) => {
                        // `e` names the endpoints; the WARN of the read (`settle`) says why, without a host.
                        common::log::debug!("could not decide the confirmations of {:?}: {}", tx_hash, e);
                        common::log::info!("the confirmations of {:?} are undetermined; waiting", tx_hash);
                    },
                }
                common::executor::Timer::sleep(check_every as f64).await;
                continue;
            }
            match self.raw_transaction(&tx_hash).await {
                Ok(raw) => match self.0.confirmation_tip().await {
                    Ok(tip) => {
                        let depth = confirmation_depth(tip, raw.height);
                        if depth >= u64::from(confirmations) {
                            return Ok(());
                        }
                        common::log::info!(
                            "Waiting for tx {:?} confirmations, now {}, required {}",
                            tx_hash,
                            depth,
                            confirmations
                        );
                    },
                    Err(e) => common::log::error!("could not read the tip while waiting for {:?}: {}", tx_hash, e),
                },
                Err(fetch_error) => {
                    if expiry_height > 0 {
                        match self.0.confirmation_tip().await {
                            Ok(tip) if tip > u64::from(expiry_height) => {
                                return Err(match fetch_error {
                                    LightwalletdError::NoSuchTransaction(_) => {
                                        format!("The transaction {:?} has expired, current block {}", tx_hash, tip)
                                    },
                                    other => format!(
                                        "The transaction {:?} could not be fetched ({}) and the chain tip {} has \
                                         passed its expiry height {}; this does not prove it expired, the backend \
                                         may simply not have indexed it",
                                        tx_hash, other, tip, expiry_height
                                    ),
                                });
                            },
                            Ok(_) => {},
                            Err(e) => {
                                common::log::error!("could not read the tip while waiting for {:?}: {}", tx_hash, e)
                            },
                        }
                    }
                    common::log::error!("could not fetch transaction {:?}: {}, retrying", tx_hash, fetch_error);
                },
            }
            common::executor::Timer::sleep(check_every as f64).await;
        }
    }
}

fn unsupported_fut<T: Send + 'static>(op: &'static str, reason: &'static str) -> UtxoRpcFut<T> {
    let err = LightwalletdError::Unsupported { op, reason };
    Box::new(futures::future::ready(Err(err.into_rpc_error(op))).compat())
}

fn sat_from_zat(value_zat: i64, what: &str) -> Result<u64, MmError<UtxoRpcError>> {
    u64::try_from(value_zat).map_err(|_| {
        MmError::new(UtxoRpcError::InvalidResponse(format!(
            "negative {} {}",
            what, value_zat
        )))
    })
}

#[async_trait]
impl UtxoRpcClientOps for LightwalletdClient {
    fn list_unspent(&self, address: &Address, _decimals: u8) -> UtxoRpcFut<Vec<UnspentInfo>> {
        let this = self.clone();
        let address = address.clone();
        let fut = async move {
            let utxos = this
                .0
                .address_utxos(&address)
                .await
                .map_err(|e| e.into_rpc_error("GetAddressUtxos"))?;
            utxos
                .into_iter()
                .map(|utxo| {
                    Ok(UnspentInfo {
                        outpoint: OutPoint {
                            hash: H256::from(utxo.txid),
                            index: utxo.index,
                        },
                        value: sat_from_zat(utxo.value_zat, "output value")?,
                        height: (utxo.height > 0).then_some(utxo.height),
                        // The address index lists outputs with the height of their block; a height of 0 is not
                        // defined as the mempool by the service, so it says nothing.
                        confirmation: if utxo.height > 0 {
                            UnspentConfirmation::Confirmed
                        } else {
                            UnspentConfirmation::NotKnown
                        },
                    })
                })
                .collect::<UtxoRpcResult<Vec<_>>>()
        };
        Box::new(fut.boxed().compat())
    }

    fn list_unspent_group(&self, addresses: Vec<Address>, decimals: u8) -> UtxoRpcFut<UnspentMap> {
        // The service definition carries no multi-address form: one call per address (R39.11.1).
        let this = self.clone();
        let fut = async move {
            let mut map = UnspentMap::new();
            for address in addresses {
                let unspents = this.list_unspent(&address, decimals).compat().await?;
                map.insert(address, unspents);
            }
            Ok(map)
        };
        Box::new(fut.boxed().compat())
    }

    fn send_transaction(&self, tx: &UtxoTx) -> UtxoRpcFut<H256Json> {
        self.send_raw_transaction(BytesJson::from(serialize(tx).take()))
    }

    fn send_raw_transaction(&self, tx: BytesJson) -> UtxoRpcFut<H256Json> {
        let this = self.clone();
        let fut = async move { this.send_raw_transaction_typed(tx).await.0 };
        Box::new(fut.boxed().compat())
    }

    fn get_transaction_bytes(&self, txid: &H256Json) -> UtxoRpcFut<BytesJson> {
        let this = self.clone();
        let txid = *txid;
        let fut = async move {
            this.raw_transaction(&txid)
                .await
                .map(|raw| BytesJson::from(raw.data))
                .map_err(|e| e.into_rpc_error("GetTransaction"))
        };
        Box::new(fut.boxed().compat())
    }

    fn get_verbose_transaction(&self, _txid: &H256Json) -> UtxoRpcFut<RpcTransaction> {
        // A verbose transaction carries decoded inputs and outputs, and nothing on this coin's path
        // asks the backend to decode (R39.11.4e). Decoding here would go through the shared UTXO
        // parser, which misreads version 5 and 6.
        unsupported_fut(
            "get_verbose_transaction",
            "lightwalletd relays transaction bytes and a mined height; it decodes nothing",
        )
    }

    fn get_verbose_transactions(&self, _tx_ids: &[H256Json]) -> UtxoRpcFut<Vec<RpcTransaction>> {
        unsupported_fut(
            "get_verbose_transactions",
            "lightwalletd relays transaction bytes and a mined height; it decodes nothing",
        )
    }

    fn get_block_count(&self) -> UtxoRpcFut<u64> {
        let this = self.clone();
        let fut = async move { this.0.chain_tip().await.map_err(|e| e.into_rpc_error("GetLatestBlock")) };
        Box::new(fut.boxed().compat())
    }

    fn display_balance(&self, address: Address, decimals: u8) -> RpcRes<BigDecimal> {
        let this = self.clone();
        let fut = async move {
            let zat = this
                .0
                .taddr_balance(vec![address])
                .await
                .map_err(|e| lightwalletd_json_rpc_error("GetTaddressBalance", e.to_string()))?;
            let sat = u64::try_from(zat)
                .map_err(|_| lightwalletd_json_rpc_error("GetTaddressBalance", format!("negative balance {}", zat)))?;
            Ok(big_decimal_from_sat_unsigned(sat, decimals))
        };
        Box::new(fut.boxed().compat())
    }

    fn display_balances(&self, addresses: Vec<Address>, decimals: u8) -> UtxoRpcFut<Vec<(Address, BigDecimal)>> {
        // The reply is a single summed value with no per-address breakdown (R39.11.4a), so a
        // per-address result takes one call per address.
        let this = self.clone();
        let fut = async move {
            let mut balances = Vec::with_capacity(addresses.len());
            for address in addresses {
                let zat = this
                    .0
                    .taddr_balance(vec![address.clone()])
                    .await
                    .map_err(|e| e.into_rpc_error("GetTaddressBalance"))?;
                let sat = sat_from_zat(zat, "balance")?;
                balances.push((address, big_decimal_from_sat_unsigned(sat, decimals)));
            }
            Ok(balances)
        };
        Box::new(fut.boxed().compat())
    }

    fn estimate_fee_sat(
        &self,
        _decimals: u8,
        _fee_method: &EstimateFeeMethod,
        _mode: &Option<EstimateFeeMode>,
        _n_blocks: u32,
    ) -> UtxoRpcFut<u64> {
        unsupported_fut(
            "estimate_fee_sat",
            "this service exposes no fee estimation; a Light-mode shielded coin must declare a fixed fee",
        )
    }

    fn get_relay_fee(&self) -> RpcRes<BigDecimal> {
        Box::new(
            futures::future::ready(Err(lightwalletd_json_rpc_error(
                "get_relay_fee",
                "this service exposes no relay fee".to_owned(),
            )))
            .compat(),
        )
    }

    fn find_output_spend(
        &self,
        tx_hash: H256,
        script_pubkey: &[u8],
        vout: usize,
        from_block: BlockHashOrHeight,
    ) -> Box<dyn futures01::Future<Item = Option<SpentOutputInfo>, Error = String> + Send> {
        let this = self.clone();
        let output = OutputRef {
            txid: tx_hash.take(),
            vout: vout as u32,
            script_pubkey: script_pubkey.to_vec(),
        };
        let fut = async move {
            let from = match from_block {
                BlockHashOrHeight::Height(height) => u64::try_from(height).unwrap_or(0),
                BlockHashOrHeight::Hash(_) => {
                    return ERR!("HTLC spend detection over lightwalletd searches from a height, not a block hash")
                },
            };
            let log = DetectionLog {
                coin: "an unnamed coin",
                polling: false,
            };
            match this.0.detect_output_spend(&output, from, &log).await {
                Ok(SpendOutcome::NotSpent(_)) => Ok(None),
                Ok(SpendOutcome::Spent(spend)) => {
                    // This trait form is for the shared callers, which read the spend's inputs only: it reads
                    // through the UTXO coins' entry point (version 6 included) and fails loudly rather than
                    // guessing at a transaction it cannot read. A ZHTLC coin's own swap path does not come
                    // through here (z_tx_read).
                    let spending_tx: UtxoTx =
                        crate::utxo::utxo_common::read_utxo_tx(spend.tx.as_slice()).map_err(|e| {
                            format!(
                                "the spend of the HTLC output was found, but it cannot be read ({:?})",
                                e
                            )
                        })?;
                    let height = spend
                        .height
                        .ok_or_else(|| "the spending transaction has no mined height".to_owned())?;
                    Ok(Some(SpentOutputInfo {
                        spending_tx,
                        input_index: spend.input_index,
                        spent_in_block: BlockHashOrHeight::Height(height as i64),
                    }))
                },
                Err(e) => Err(e.to_string()),
            }
        };
        Box::new(fut.boxed().compat())
    }

    fn get_median_time_past(
        &self,
        starting_block: u64,
        count: NonZeroU64,
        _layout: &'static dyn HeaderLayout,
    ) -> UtxoRpcFut<u32> {
        let this = self.clone();
        let fut = async move {
            this.0
                .median_time_past(starting_block, count.get())
                .await
                .map_err(|e| e.into_rpc_error("GetBlock"))
        };
        Box::new(fut.boxed().compat())
    }

    async fn get_block_timestamp(&self, height: u64) -> Result<u64, MmError<UtxoRpcError>> {
        self.0
            .block_time(height)
            .await
            .map(u64::from)
            .map_err(|e| e.into_rpc_error("GetBlock"))
    }
}

#[cfg(test)] pub(crate) mod tests;
