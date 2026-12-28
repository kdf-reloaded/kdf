//! What each node of an EVM platform can do for a swap (CRD ch.35, status note of 2026-12-19 after T35.56).
//!
//! # Purpose
//!
//! The node set of a platform keeps, beside the health record of ch.64, what each configured node has shown it can
//! serve for a swap: how far below the tip it answers ("lookback"), whether it answers an `eth_call` of the swap
//! contract and each fee method the coin uses, and when it was last probed. A short probe after the platform's
//! activation fills the record, an hourly probe keeps it fresh, and every answer the node gives to a request of the
//! coin keeps it current (items 1 to 4). From it and from the log state of ch.17 a node is *able* for swap reads or
//! not (item 5). The readiness check before a swap counts only able hosts (ch.51, status note of 2026-12-19 on hosts
//! that can read the swap history), and `node_status` reports the record (ch.64, status note of 2026-12-19 after
//! D64.3).
//!
//! # Public exports
//!
//! - [`NodeCapabilities`] — the record of one node set; [`NodeSet`](super::alloy_compat::node_set::NodeSet) holds it.
//! - [`Lookback`], [`CallState`], [`AnswerSeen`] — what the record says, and what the transport tells it.
//! - [`LogProbeFailed`], [`LogProbeFailure`] — the mark *log probe failed* (CRD ch.35, status note of 2026-12-23 after
//!   T35.62).
//! - [`swap_depth`] — the swap depth *D* from a block time and a lock time (item 2).
//! - [`ProbeClock`] — the clock, the random source and the timers of the probe; production uses the system's.
//! - [`spawn_platform_node_probe`] — the probe of a platform (item 3).
//! - `EthCoin::node_is_able`, `EthCoin::able_hosts`, `EthCoin::node_status` — item 5 and the answer of `node_status`.
//!
//! # Invariants
//!
//! - The logs state and the window of a node are read from the coin's window state (`eth_logs_window`), the hold
//!   from the health record; neither is copied here.
//! - Only the probe sets "failed" for the contract call and a fee method. An answer of any request sets "works" for
//!   an `eth_call` of a swap contract; only a log read moves the lookback, and its failure with a lookback phrase
//!   sets "short". A state read never moves the lookback.
//! - A node that is not yet known counts as able. A hold never changes whether a node is able. A refused node is able
//!   only while its filter route works (CRD ch.35, status note of 2026-12-21 after T35.61, item 4).
//! - Only the probe sets the mark *log probe failed*, and any log read of the node answered with a result ends it; while
//!   it is set the node is not able (CRD ch.35, status note of 2026-12-23 after T35.62, items 2 to 4).
//! - No lock here is held across an `.await`, and no line or answer names a node by more than the R35.1.14 host-only
//!   form; an answer never carries a node's own error text.
//! - The probe of one node takes at most [`PROBE_NODE_BOUND_S`], each of its requests at most [`NODE_CUTOFF_S`]. A
//!   token starts no probe; the probe of a platform ends with the platform's instance and when the node stops.

use super::alloy_compat::assert_send_future;
use super::alloy_compat::provider::{provider_noting_log_failures, provider_with_cutoff};
use super::alloy_compat::transport::{LogFailureNote, NODE_CUTOFF_S};
use super::eth_call_counts::{CallCounts, CallTotals};
#[cfg(test)] use super::eth_logs_window::BackgroundOwner;
use super::eth_logs_window::{lookback_failure, FilterLogs, REORG_MARGIN_BLOCKS};
use super::*;
use crate::coin_work::CoinWork;
use crate::node_health::{HoldReason, NodeState};
use crate::node_url::host_only;
use crate::swap_evidence::{node_host, node_name};
use alloy::providers::Provider as _;
use alloy::rpc::json_rpc::RpcError;
use common::log::{debug, info, warn};
use common::now_float;
use common::request_caller::{with_caller, RequestCaller};
use futures::future::{abortable, join, BoxFuture};
use parking_lot::Mutex as PlMutex;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future as StdFuture;
use std::sync::{PoisonError, Weak};

/// The fee methods every EVM coin uses: the legacy gas price reads both, and the EIP-1559 estimator the second.
pub(crate) const FEE_METHODS: [&str; 2] = ["eth_gasPrice", "eth_feeHistory"];

/// The longest default lock time of a swap of an EVM coin, in seconds (item 2): the base value of the default payment
/// lock time (CRD ch.51 R119, 7,800 s) times 4, the factor the settings form of the lock time (R122, the form used
/// between nodes) gives a pair with a slow coin. The factor of a lightning taker coin is not counted. A test in
/// `mm2_main`, where the lock time lives, holds the two equal. Item 2 doubles it, which covers the maker's payment.
pub const DEFAULT_SWAP_LOCK_S: u64 = 31_200;

/// How many blocks below the newest one the probe reads the second timestamp of the block time (item 2).
pub(crate) const BLOCK_TIME_SPAN: u64 = 1_000;

/// The longest the probe of one node takes, in seconds (item 3).
pub(crate) const PROBE_NODE_BOUND_S: f64 = 60.;

/// The time between two probes of a node, in seconds (item 3).
pub(crate) const PROBE_EVERY_S: f64 = 3_600.;

/// The longest random delay, in seconds, of the probe of a node whose hold has ended (item 3).
pub(crate) const AFTER_HOLD_DELAY_S: f64 = 60.;

/// The swap depth *D* (item 2): twice `lock_s`, as a block count at `block_time_s` seconds per block, rounded up, plus
/// the reorg margin of 12 blocks. `None` for a block time that is not a positive number.
pub fn swap_depth(block_time_s: f64, lock_s: u64) -> Option<u64> {
    if !block_time_s.is_finite() || block_time_s <= 0. {
        return None;
    }
    let blocks = (2. * lock_s as f64 / block_time_s).ceil();
    if !blocks.is_finite() || blocks >= u64::MAX as f64 {
        return None;
    }
    Some((blocks as u64).saturating_add(REORG_MARGIN_BLOCKS))
}

/// How far below the tip a node answers (item 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum Lookback {
    /// Nothing is known yet.
    Unknown,
    /// An answer came from `depth` blocks below the tip.
    Reaches { depth: u64 },
    /// A request at `depth` blocks below the tip failed with a lookback phrase.
    Short { depth: u64 },
}

/// What a node did with a contract call or a fee method (item 1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CallState {
    #[default]
    Unknown,
    Works,
    Failed,
}

/// Why the probe's log requests of a node failed (CRD ch.35, status note of 2026-12-23 after T35.62, items 1 and 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LogProbeFailure {
    /// HTTP 429 with no JSON-RPC error in its body, or a JSON-RPC error that ch.64 reads as `slow_down`.
    SlowDown,
    /// Any other HTTP status outside 2xx, with no JSON-RPC error in its body.
    HttpStatus,
}

impl LogProbeFailure {
    fn name(self) -> &'static str {
        match self {
            LogProbeFailure::SlowDown => "slow_down",
            LogProbeFailure::HttpStatus => "http_status",
        }
    }

    fn meaning(self) -> &'static str {
        match self {
            LogProbeFailure::SlowDown => "HTTP 429 or a rate limit",
            LogProbeFailure::HttpStatus => "an HTTP failure status",
        }
    }
}

/// The mark *log probe failed* of a node (CRD ch.35, status note of 2026-12-23 after T35.62, item 1), as `node_status`
/// shows it (item 6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct LogProbeFailed {
    /// The reason of the latest probe that failed so.
    pub reason: LogProbeFailure,
    /// Since when the mark is set, UNIX seconds.
    pub since: u64,
}

/// What the transport saw of one exchange with a node, for [`NodeCapabilities::learn`].
pub(crate) enum AnswerSeen<'a> {
    /// The node answered with this result, as JSON text.
    Result(&'a str),
    /// The node answered with a JSON-RPC error with this message.
    Error(&'a str),
}

/// The record of one node.
#[derive(Debug)]
struct Entry {
    /// The deepest depth below the tip an answer came from.
    reaches: Option<u64>,
    /// The lowest depth below the tip a request failed at with a lookback phrase, until an answer at or below it.
    short: Option<u64>,
    contract_call: CallState,
    fee_calls: BTreeMap<&'static str, CallState>,
    /// When the last probe of the node ended, UNIX seconds.
    last_probe: Option<u64>,
    /// Whether the node has had its WARN line of a short at or below *D* in this session (item 6).
    warned_short: bool,
    /// Whether the node is short at or below *D* as the lines last said.
    short_within: bool,
    /// Whether the INFO line of a failed contract call was written in this session.
    contract_failure_told: bool,
    /// The fee methods whose failure has had its INFO line in this session.
    fee_failures_told: BTreeSet<&'static str>,
    /// The block time, in seconds, the node's last probe that could read it measured (item 2).
    block_time: Option<f64>,
    /// The highest tip the node itself has reported (item 4).
    tip: Option<u64>,
    /// The mark *log probe failed* (CRD ch.35, status note of 2026-12-23 after T35.62, item 1).
    log_probe_failed: Option<LogProbeFailed>,
    /// Whether the node has had its WARN line of the mark in this session (the same note, item 7).
    warned_log_probe: bool,
}

impl Default for Entry {
    fn default() -> Self {
        Entry {
            reaches: None,
            short: None,
            contract_call: CallState::Unknown,
            fee_calls: FEE_METHODS.iter().map(|method| (*method, CallState::Unknown)).collect(),
            last_probe: None,
            warned_short: false,
            short_within: false,
            contract_failure_told: false,
            fee_failures_told: BTreeSet::new(),
            block_time: None,
            tip: None,
            log_probe_failed: None,
            warned_log_probe: false,
        }
    }
}

impl Entry {
    fn lookback(&self) -> Lookback {
        match (self.short, self.reaches) {
            (Some(depth), _) => Lookback::Short { depth },
            (None, Some(depth)) => Lookback::Reaches { depth },
            (None, None) => Lookback::Unknown,
        }
    }

    /// Whether the node is short at a depth at or below `depth` (item 5). Nothing is short while *D* is unknown.
    fn short_within(&self, depth: Option<u64>) -> bool {
        matches!((self.short, depth), (Some(short), Some(depth)) if short <= depth)
    }
}

/// What the whole set knows.
#[derive(Debug, Default)]
struct SetState {
    /// The swap depth *D*, from the block times the nodes have measured; `None` while none has.
    depth: Option<u64>,
    /// The swap contracts of the coins of the set, lower-case `0x` hex.
    swap_contracts: Vec<String>,
}

/// What one node of a node set can do for a swap, for every configured node (item 1). One per node set of a
/// platform; its tokens share it.
#[derive(Debug)]
pub(crate) struct NodeCapabilities {
    /// How a log line names each node: `[<ticker>] <host> (node <i> of <n>)`.
    names: Vec<String>,
    entries: PlMutex<Vec<Entry>>,
    state: PlMutex<SetState>,
}

/// The view of one entry (`node_status`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EntryView {
    pub(crate) lookback: Lookback,
    pub(crate) contract_call: CallState,
    pub(crate) fee_calls: BTreeMap<String, CallState>,
    pub(crate) last_probe: Option<u64>,
    pub(crate) log_probe_failed: Option<LogProbeFailed>,
}

impl NodeCapabilities {
    /// The record of the nodes `names`, each named as a log line names it; nothing is known of any.
    pub(crate) fn new(names: Vec<String>) -> NodeCapabilities {
        NodeCapabilities {
            entries: PlMutex::new(names.iter().map(|_| Entry::default()).collect()),
            names,
            state: PlMutex::new(SetState::default()),
        }
    }

    /// The swap depth *D*; `None` while no node has measured its block time.
    pub(crate) fn depth(&self) -> Option<u64> { self.state.lock().depth }

    /// Sets *D* without a measurement (tests). The next measured block time recomputes it from the entries.
    #[cfg(test)]
    pub(crate) fn set_depth(&self, depth: u64) {
        self.state.lock().depth = Some(depth);
        self.depth_changed();
    }

    /// The probe of the node `index` measured the block time `block_time_s` (item 2). The entry keeps it, and *D* is
    /// recomputed from the median of the block times the nodes have measured; with an even number of them, from the
    /// smaller of the two middle values, so that *D* errs toward the deeper side. The lines of item 6 follow the new
    /// depth. A block time that is not a positive number is no measurement: nothing changes, and the answer is `false`.
    pub(crate) fn measured_block_time(&self, index: usize, block_time_s: f64) -> bool {
        if swap_depth(block_time_s, DEFAULT_SWAP_LOCK_S).is_none() {
            return false;
        }
        {
            let mut entries = self.entries.lock();
            let Some(entry) = entries.get_mut(index) else {
                return false;
            };
            entry.block_time = Some(block_time_s);
            let mut times: Vec<f64> = entries.iter().filter_map(|entry| entry.block_time).collect();
            times.sort_by(f64::total_cmp);
            // The middle value of an odd count, the smaller middle value of an even one.
            if let Some(median) = times.get(times.len().saturating_sub(1) / 2) {
                // Written while the entries are locked, so that two measurements cannot leave their depths out of
                // order.
                self.state.lock().depth = swap_depth(*median, DEFAULT_SWAP_LOCK_S);
            }
        }
        self.depth_changed();
        true
    }

    /// The lines of item 6 follow a new *D*.
    fn depth_changed(&self) {
        for index in 0..self.names.len() {
            self.change(index, |_| ());
        }
    }

    /// The highest tip the node `index` itself has reported (tests).
    #[cfg(test)]
    pub(crate) fn tip_of(&self, index: usize) -> Option<u64> {
        self.entries.lock().get(index).and_then(|entry| entry.tip)
    }

    /// The node `index` reported the tip `tip`.
    fn note_tip(&self, index: usize, tip: u64) {
        if let Some(entry) = self.entries.lock().get_mut(index) {
            entry.tip = Some(entry.tip.map_or(tip, |known| known.max(tip)));
        }
    }

    /// The swap contracts of a coin of the set, whose answered `eth_call` sets "works" (item 4).
    pub(crate) fn add_swap_contracts(&self, contracts: impl IntoIterator<Item = Address>) {
        let mut state = self.state.lock();
        for contract in contracts {
            if contract.is_zero() {
                continue;
            }
            let hex = format!("{contract:#x}");
            if !state.swap_contracts.contains(&hex) {
                state.swap_contracts.push(hex);
            }
        }
    }

    fn is_swap_contract(&self, to: &str) -> bool {
        let to = to.to_ascii_lowercase();
        self.state.lock().swap_contracts.iter().any(|contract| *contract == to)
    }

    /// The node `index` answered a log read at `depth` blocks below the tip (item 4): "reaches" rises to
    /// `depth`, and a short at or below `depth` ends.
    pub(crate) fn answered_at(&self, index: usize, depth: u64) {
        self.change(index, |entry| {
            entry.reaches = Some(entry.reaches.map_or(depth, |reaches| reaches.max(depth)));
            if entry.short.is_some_and(|short| short <= depth) {
                entry.short = None;
            }
        });
    }

    /// A read of the node `index` at `depth` blocks below the tip failed with a lookback phrase (item 4): "short at
    /// `depth`" when that is lower than the short the entry has, or when it has none.
    pub(crate) fn short_at(&self, index: usize, depth: u64) {
        self.change(index, |entry| {
            if entry.short.is_none_or(|short| depth < short) {
                entry.short = Some(depth);
            }
        });
    }

    /// An `eth_call` of a swap contract was answered (item 4).
    fn contract_call_works(&self, index: usize) { self.change(index, |entry| entry.contract_call = CallState::Works); }

    /// What the probe found of the contract call of the node `index`: `answered` or failed (items 3 and 4). A failure
    /// writes one INFO line per node and session (item 6).
    pub(crate) fn probe_contract_call(&self, index: usize, answered: bool) {
        let mut tell = false;
        self.change(index, |entry| {
            entry.contract_call = if answered { CallState::Works } else { CallState::Failed };
            tell = !answered && !std::mem::replace(&mut entry.contract_failure_told, true);
        });
        if tell {
            info!("{} failed the probe's eth_call of the swap contract", self.names[index]);
        }
    }

    /// What the probe found of the fee method `method` of the node `index`: `answered` or failed (items 3, 4 and 6).
    pub(crate) fn probe_fee_call(&self, index: usize, method: &'static str, answered: bool) {
        let mut tell = false;
        self.change(index, |entry| {
            entry
                .fee_calls
                .insert(method, if answered { CallState::Works } else { CallState::Failed });
            tell = !answered && entry.fee_failures_told.insert(method);
        });
        if tell {
            info!("{} failed the probe's {}", self.names[index], method);
        }
    }

    /// The probe found that its log requests of the node `index` failed with `reason` at `at`, UNIX seconds (CRD ch.35,
    /// status note of 2026-12-23 after T35.62, items 1, 2 and 7): the mark is set, or a set mark takes the reason and
    /// keeps its time. The first mark of the node in the session writes one WARN line, a later one a DEBUG line.
    pub(crate) fn log_probe_failed(&self, index: usize, reason: LogProbeFailure, at: f64) {
        let first = {
            let mut entries = self.entries.lock();
            let Some(entry) = entries.get_mut(index) else {
                return;
            };
            match &mut entry.log_probe_failed {
                Some(mark) => {
                    mark.reason = reason;
                    return;
                },
                None => {
                    entry.log_probe_failed = Some(LogProbeFailed {
                        reason,
                        since: at.max(0.) as u64,
                    });
                    !std::mem::replace(&mut entry.warned_log_probe, true)
                },
            }
        };
        let name = &self.names[index];
        if first {
            warn!(
                "{name} failed its log probe with {}: the probe's log requests got {}; it does not count for the \
                 readiness of a swap until it answers a log read",
                reason.name(),
                reason.meaning()
            );
        } else {
            debug!("{name} failed its log probe with {} again", reason.name());
        }
    }

    /// A log read of the node `index` was answered with a result (the same note, item 3): the mark ends, with one INFO
    /// line. The lookback stays as it is.
    fn log_read_answered(&self, index: usize) {
        let ended = self
            .entries
            .lock()
            .get_mut(index)
            .and_then(|entry| entry.log_probe_failed.take())
            .is_some();
        if ended {
            info!(
                "{} answered a log read; its failed log probe has ended",
                self.names[index]
            );
        }
    }

    /// The mark *log probe failed* of the node `index`.
    pub(crate) fn log_probe_mark(&self, index: usize) -> Option<LogProbeFailed> {
        self.entries.lock().get(index).and_then(|entry| entry.log_probe_failed)
    }

    /// The probe of the node `index` ended at `at`, UNIX seconds.
    pub(crate) fn probe_ended(&self, index: usize, at: u64) { self.change(index, |entry| entry.last_probe = Some(at)); }

    /// The lookback of the node `index`.
    pub(crate) fn lookback(&self, index: usize) -> Lookback {
        self.entries
            .lock()
            .get(index)
            .map_or(Lookback::Unknown, Entry::lookback)
    }

    /// Whether the lookback of the node `index` lets it be able (item 5): it is not short at a depth at or below *D*.
    pub(crate) fn lookback_is_able(&self, index: usize) -> bool {
        let depth = self.depth();
        self.entries
            .lock()
            .get(index)
            .is_none_or(|entry| !entry.short_within(depth))
    }

    /// The view of the node `index`.
    pub(crate) fn view(&self, index: usize) -> Option<EntryView> {
        self.entries.lock().get(index).map(|entry| EntryView {
            lookback: entry.lookback(),
            contract_call: entry.contract_call,
            fee_calls: entry
                .fee_calls
                .iter()
                .map(|(method, state)| ((*method).to_owned(), *state))
                .collect(),
            last_probe: entry.last_probe,
            log_probe_failed: entry.log_probe_failed,
        })
    }

    /// Changes the entry `index` and writes the lines of item 6 that the change calls for: one WARN line per node and
    /// session when it first becomes short at a depth at or below *D*, one INFO line when it no longer is.
    fn change(&self, index: usize, change: impl FnOnce(&mut Entry)) {
        let depth = self.depth();
        let line = {
            let mut entries = self.entries.lock();
            let Some(entry) = entries.get_mut(index) else {
                return;
            };
            change(entry);
            let within = entry.short_within(depth);
            match (within, entry.short_within) {
                (true, false) => {
                    entry.short_within = true;
                    let first = !std::mem::replace(&mut entry.warned_short, true);
                    Some((first, true, entry.short, entry.reaches))
                },
                (false, true) => {
                    entry.short_within = false;
                    Some((false, false, entry.short, entry.reaches))
                },
                _ => None,
            }
        };
        let (Some((first, short, at, reaches)), Some(depth)) = (line, depth) else {
            return;
        };
        let name = &self.names[index];
        match (short, first) {
            (true, true) => warn!(
                "{name} cannot read {} blocks below the tip, within the swap depth of {depth} blocks; it does not \
                 count for the readiness of a swap until it answers at that depth",
                at.unwrap_or(depth)
            ),
            (true, false) => debug!(
                "{name} cannot read {} blocks below the tip again, within the swap depth of {depth} blocks",
                at.unwrap_or(depth)
            ),
            (false, _) => info!(
                "{name} answers {} blocks below the tip again; the swap depth is {depth} blocks",
                reaches.unwrap_or(depth)
            ),
        }
    }

    /// Learns from one answer of the node `index` to the request `method` whose JSON body is `body` (item 4). Only
    /// reads that a swap makes teach something: the tip, a log read below it, an `eth_call` of a swap contract. A
    /// state read teaches nothing about the lookback, whatever its block: a node that keeps only recent state still
    /// serves the logs a swap reads. Every other answer is ignored, and so is a body that cannot be read. A log read
    /// answered with a result, at any depth, ends the mark *log probe failed* (CRD ch.35, status note of 2026-12-23 after
    /// T35.62, item 3).
    pub(crate) fn learn(&self, index: usize, method: &str, body: &[u8], answer: AnswerSeen<'_>) {
        if !matches!(
            method,
            "eth_blockNumber" | "eth_getBlockByNumber" | "eth_getLogs" | "eth_call"
        ) {
            return;
        }
        if method == "eth_getLogs" && matches!(answer, AnswerSeen::Result(_)) {
            self.log_read_answered(index);
        }
        let Ok(request) = serde_json::from_slice::<Json>(body) else {
            return;
        };
        let params = &request["params"];
        match method {
            "eth_blockNumber" => {
                if let AnswerSeen::Result(result) = answer {
                    if let Some(tip) = serde_json::from_str::<Json>(result).ok().as_ref().and_then(hex_number) {
                        self.note_tip(index, tip);
                    }
                }
            },
            "eth_getBlockByNumber" => {
                if let (AnswerSeen::Result(result), Some("latest")) = (answer, params[0].as_str()) {
                    let block = serde_json::from_str::<Json>(result).ok();
                    if let Some(tip) = block.as_ref().and_then(|block| hex_number(&block["number"])) {
                        self.note_tip(index, tip);
                    }
                }
            },
            "eth_getLogs" => {
                let depth = hex_number(&params[0]["fromBlock"]).and_then(|from| self.depth_of(index, from));
                self.learn_depth(index, depth, &answer);
            },
            // `eth_call`: only "works" for an answered call of a swap contract.
            _ => {
                if let (AnswerSeen::Result(_), Some(to)) = (&answer, params[0]["to"].as_str()) {
                    if self.is_swap_contract(to) {
                        self.contract_call_works(index);
                    }
                }
            },
        }
    }

    /// A log read at `depth` blocks below the node's own tip; a read at the tip itself (`0`) or at an unknown depth
    /// teaches nothing.
    fn learn_depth(&self, index: usize, depth: Option<u64>, answer: &AnswerSeen<'_>) {
        let Some(depth) = depth.filter(|depth| *depth > 0) else {
            return;
        };
        match answer {
            AnswerSeen::Result(_) => self.answered_at(index, depth),
            AnswerSeen::Error(message) if lookback_failure(message) => self.short_at(index, depth),
            AnswerSeen::Error(_) => (),
        }
    }

    /// How many blocks `block` lies below the highest tip the node `index` itself has reported; `None` while it has
    /// reported none. A tip another node reports does not count.
    fn depth_of(&self, index: usize, block: u64) -> Option<u64> {
        let tip = self.entries.lock().get(index)?.tip?;
        Some(tip.saturating_sub(block))
    }
}

/// A JSON-RPC quantity (`"0x..."`) as a number.
fn hex_number(value: &Json) -> Option<u64> {
    let text = value.as_str()?;
    u64::from_str_radix(text.strip_prefix("0x")?, 16).ok()
}

/// The clock, the random source and the timers of the probe (item 3). A test gives one it controls.
pub(crate) trait ProbeClock: Send + Sync + 'static {
    /// Now, in UNIX seconds.
    fn now(&self) -> f64;
    /// A random number of seconds from 0 up to `bound_s`.
    fn random_up_to(&self, bound_s: f64) -> f64;
    /// Ends after `secs` seconds.
    fn sleep(&self, secs: f64) -> BoxFuture<'static, ()>;
}

/// The clock of the system.
struct SystemClock;

impl ProbeClock for SystemClock {
    fn now(&self) -> f64 { now_float() }

    fn random_up_to(&self, bound_s: f64) -> f64 {
        use rand::Rng;
        if bound_s > 0. {
            rand::thread_rng().gen_range(0. ..=bound_s)
        } else {
            0.
        }
    }

    fn sleep(&self, secs: f64) -> BoxFuture<'static, ()> { Box::pin(Timer::sleep(secs.max(0.))) }
}

/// Runs `fut` for at most `secs` seconds of `clock`; `None` when that time ended first.
async fn within<F: StdFuture>(clock: &dyn ProbeClock, secs: f64, fut: F) -> Option<F::Output> {
    match select(Box::pin(fut), clock.sleep(secs)).await {
        Either::Left((output, _)) => Some(output),
        Either::Right(_) => None,
    }
}

/// Whether a failed request got an answer from the node: a JSON-RPC error or a result that cannot be read. A request
/// that got no answer at all tells nothing of the method.
fn answered_with_error<E>(error: &RpcError<E>) -> bool {
    matches!(error, RpcError::ErrorResp(_) | RpcError::DeserError { .. })
}

/// Whether a request got an answer from the node: a result, a JSON-RPC error or a result that cannot be read.
fn got_answer<T, E>(outcome: &Result<T, RpcError<E>>) -> bool {
    outcome.as_ref().map_or_else(answered_with_error, |_| true)
}

/// Starts the probe of the platform `ticker` that has just been registered (item 3), in the background: it does not
/// delay the caller. The probe is work of the instance whose scope is current, as the history collector is (CRD ch.43
/// R43.1E.5 item 4): it is registered with that instance's `CoinWork` before this returns, and ends when the instance
/// is removed. Outside any scope it goes to the node's list. Nothing runs for a token, a TRON coin or a coin without
/// nodes.
///
/// The hourly line of the requests sent to the platform's nodes runs in the same task and ends with it (CRD ch.35,
/// status note of 2026-12-26 after T35.67, item 5).
pub fn spawn_platform_node_probe(ctx: &MmArc, ticker: &str) {
    let (task_ctx, ticker) = (ctx.clone(), ticker.to_owned());
    let probe = async move {
        let found = crate::lp_coinfind_registered(&task_ctx, &ticker).await;
        drop(task_ctx);
        if let Ok(Some(crate::MmCoinEnum::EthCoin(coin))) = found {
            // The probe and the lines hold the instance weakly, so they end with it.
            let clock: Arc<dyn ProbeClock> = Arc::new(SystemClock);
            if let (Some(probe), Some(lines)) = (coin.node_probe(clock.clone()), coin.call_count_lines(clock)) {
                drop(coin);
                join(probe, lines).await;
            }
        }
    };
    let (task, handle) = abortable(probe);
    let work = CoinWork::current();
    if let Some(handle) = CoinWork::register_with_current(handle.clone()) {
        ctx.abort_handlers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(handle);
    }
    common::executor::spawn(async move {
        // `Err`: the instance was removed or the node stopped.
        task.await.ok();
        if let Some(work) = work {
            work.release(&handle);
        }
    });
}

/// Spawns `work` as work of `owner`, until it ends or the owner ends it (tests).
#[cfg(test)]
fn start_owned(work: impl StdFuture<Output = ()> + Send + 'static, owner: BackgroundOwner) {
    let (task, handle) = abortable(work);
    common::executor::spawn(async move {
        let Some(registration) = owner.register(&handle).await else {
            return;
        };
        task.await.ok();
        registration.release(&handle);
    });
}

impl EthCoin {
    /// The probe of this platform's nodes (item 3): each node now, then once an hour, the first time at a random point
    /// of its first hour; it ends when the instance is gone. `None` for a token, a TRON coin and a coin without nodes.
    fn node_probe(&self, clock: Arc<dyn ProbeClock>) -> Option<impl StdFuture<Output = ()> + Send + 'static> {
        if !matches!(self.coin_type, EthCoinType::Eth) || self.web3_instances.is_empty() {
            return None;
        }
        Some(run_node_probes(Arc::downgrade(&self.0), clock))
    }

    /// Starts the probe of this platform on `clock`, as work of `owner` (tests). The answer is whether a probe started.
    #[cfg(test)]
    pub(crate) fn start_node_probe_with(&self, clock: Arc<dyn ProbeClock>, owner: BackgroundOwner) -> bool {
        let Some(probe) = self.node_probe(clock) else {
            return false;
        };
        start_owned(probe, owner);
        true
    }

    /// Starts the lines of the requests sent to this platform's nodes on `clock`, as work of `owner` (tests). The answer is
    /// whether they started.
    #[cfg(test)]
    pub(crate) fn start_call_count_lines_with(&self, clock: Arc<dyn ProbeClock>, owner: BackgroundOwner) -> bool {
        let Some(lines) = self.call_count_lines(clock) else {
            return false;
        };
        start_owned(lines, owner);
        true
    }

    /// The record of what this coin's nodes can do for a swap; `None` for a coin without nodes.
    pub(crate) fn node_capabilities(&self) -> Option<&NodeCapabilities> {
        self.web3_instances
            .first()
            .map(|instance| instance.place.set().capabilities())
    }

    /// Whether `instance`, a node of this coin, is able for swap reads (item 5): its logs state is serving, or it is
    /// refused and its filter route works (CRD ch.35, status note of 2026-12-21 after T35.61, item 4); and its
    /// lookback is not short at a depth at or below *D*; and its log probe has not failed (CRD ch.35, status note of
    /// 2026-12-23 after T35.62, item 4). Nothing that is unknown and no hold makes a serving node not able; a refused
    /// node whose filter route is unknown or not usable is not able.
    pub(crate) fn node_is_able(&self, instance: &Web3Instance) -> bool {
        let scan_name = instance.scan_name();
        let reads_logs = !self.logs_window.logs_state(&scan_name).is_refused()
            || self.logs_window.filter_logs(&scan_name) == FilterLogs::Works;
        let capabilities = instance.place.set().capabilities();
        let index = instance.place.index();
        reads_logs && capabilities.lookback_is_able(index) && capabilities.log_probe_mark(index).is_none()
    }

    /// The number of distinct hosts of this coin's configured nodes that have an able node (ch.51, status note of
    /// 2026-12-19 on hosts that can read the swap history, item 1).
    pub(crate) fn able_hosts(&self) -> usize {
        hosts_with_able_node(&self.web3_instances, |instance| self.node_is_able(instance)).len()
    }

    /// The answer of `node_status` for this coin (ch.64, status note of 2026-12-19 after D64.3): the record of its
    /// platform's nodes in the order of the configured list. It sends nothing to a node.
    pub(crate) fn node_status(&self) -> NodeStatus {
        let now = now_float();
        let w = self.logs_window();
        // The counts of the platform's nodes, in one snapshot (CRD ch.35, status note of 2026-12-26 after T35.67,
        // item 4).
        let calls = self.call_counts().map(CallCounts::view);
        let mut nodes: Vec<(usize, NodeStatusEntry)> = self
            .web3_instances
            .iter()
            .map(|instance| {
                let place = &instance.place;
                let health = place.health();
                let hold = health
                    .filter(|health| health.state == NodeState::OnHold)
                    .and_then(|health| {
                        let reason = match health.reason? {
                            HoldReason::Failure(reason) => reason.name(),
                            HoldReason::SetAside => "set_aside",
                        };
                        Some(NodeHold {
                            reason,
                            until: health.hold_until?.max(now).ceil() as u64,
                        })
                    });
                let scan_name = instance.scan_name();
                let logs = self.logs_window.logs_state(&scan_name);
                let filter_logs = self.logs_window.filter_logs(&scan_name);
                // How the node's log reads go now (CRD ch.64, status note of 2026-12-21).
                let logs_via = match (logs.is_refused(), filter_logs) {
                    (false, _) => "get_logs",
                    (true, FilterLogs::Works) => "filter",
                    (true, FilterLogs::Unknown) => "unknown",
                    (true, FilterLogs::NotUsable { .. }) => "none",
                };
                let view = place.set().capabilities().view(place.index());
                let view = view.unwrap_or(EntryView {
                    lookback: Lookback::Unknown,
                    contract_call: CallState::Unknown,
                    fee_calls: BTreeMap::new(),
                    last_probe: None,
                    log_probe_failed: None,
                });
                let entry = NodeStatusEntry {
                    name: host_only(&instance.url),
                    position: place.position(),
                    calls: calls
                        .as_ref()
                        .and_then(|calls| calls.nodes.get(place.index()).cloned())
                        .unwrap_or_default(),
                    hold,
                    logs: if logs.is_refused() { "refused" } else { "serving" },
                    logs_refused_at: logs.refused_at,
                    window: self.logs_window.own_node_window(&scan_name, w),
                    filter_logs,
                    logs_via,
                    lookback: view.lookback,
                    contract_call: view.contract_call,
                    fee_calls: view.fee_calls,
                    last_probe: view.last_probe,
                    log_probe_failed: view.log_probe_failed,
                    able: self.node_is_able(instance),
                };
                (place.position(), entry)
            })
            .collect();
        nodes.sort_by_key(|(position, _)| *position);
        NodeStatus {
            family: "evm",
            coin: self.ticker().to_owned(),
            platform: self.platform_ticker().to_owned(),
            swap_depth_blocks: self.node_capabilities().and_then(NodeCapabilities::depth),
            able_hosts: self.able_hosts(),
            calls_since: calls.as_ref().map(|calls| calls.since),
            nodes: nodes.into_iter().map(|(_, entry)| entry).collect(),
            calls_by_caller: calls.map(|calls| calls.by_caller).unwrap_or_default(),
        }
    }
}

/// The answer of `node_status` for an EVM coin (ch.64, status note of 2026-12-19 after D64.3, item 2). `calls_since` and
/// `calls_by_caller` are the counts of the requests sent to the platform's nodes (ch.64, status note of 2026-12-26):
/// when they started, `null` for a coin without nodes, and those of each caller that sent a request.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NodeStatus {
    pub family: &'static str,
    pub coin: String,
    pub platform: String,
    pub swap_depth_blocks: Option<u64>,
    pub able_hosts: usize,
    pub calls_since: Option<u64>,
    pub nodes: Vec<NodeStatusEntry>,
    pub calls_by_caller: BTreeMap<&'static str, CallTotals>,
}

/// One node of a [`NodeStatus`]. It names the node by its host-only form and holds no node error text. `filter_logs`
/// and `logs_via` are the fields of the filter route (CRD ch.64, status note of 2026-12-21), `log_probe_failed` the mark
/// of a failed log probe (CRD ch.64, status note of 2026-12-23), `calls` the requests sent to the node (CRD ch.64,
/// status note of 2026-12-26).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NodeStatusEntry {
    pub name: String,
    pub position: usize,
    pub calls: CallTotals,
    pub hold: Option<NodeHold>,
    pub logs: &'static str,
    pub logs_refused_at: Option<u64>,
    pub window: Option<u64>,
    pub filter_logs: FilterLogs,
    pub logs_via: &'static str,
    pub lookback: Lookback,
    pub contract_call: CallState,
    pub fee_calls: BTreeMap<String, CallState>,
    pub last_probe: Option<u64>,
    pub log_probe_failed: Option<LogProbeFailed>,
    pub able: bool,
}

/// The hold of a node: its reason (ch.64 R64.3) and its end, UNIX seconds.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NodeHold {
    pub reason: &'static str,
    pub until: u64,
}

/// The probes of the nodes of the platform `coin` (item 3), one schedule per node, until the instance is gone.
async fn run_node_probes(coin: Weak<EthCoinImpl>, clock: Arc<dyn ProbeClock>) {
    let Some(count) = coin.upgrade().map(|coin| coin.web3_instances.len()) else {
        return;
    };
    let schedules = (0..count).map(|index| node_schedule(coin.clone(), index, clock.clone()));
    join_all(schedules).await;
}

/// The schedule of the node `index` of `coin`: a probe now, then once an hour, the first of them at a random point of
/// the first hour, so the probes of a node set are spread (item 3).
async fn node_schedule(coin: Weak<EthCoinImpl>, index: usize, clock: Arc<dyn ProbeClock>) {
    let first_hour = clock.random_up_to(PROBE_EVERY_S);
    if !probe_when_free(&coin, index, &*clock).await {
        return;
    }
    clock.sleep(first_hour).await;
    loop {
        if !probe_when_free(&coin, index, &*clock).await {
            return;
        }
        clock.sleep(PROBE_EVERY_S).await;
    }
}

/// Probes the node `index` of `coin`; while the node is on hold, waits until its hold ends and a random delay of up to
/// [`AFTER_HOLD_DELAY_S`] more, then probes it once (item 3). `false` when the instance is gone.
async fn probe_when_free(coin: &Weak<EthCoinImpl>, index: usize, clock: &dyn ProbeClock) -> bool {
    loop {
        let Some(fields) = coin.upgrade() else {
            return false;
        };
        let coin = EthCoin(fields);
        let Some(instance) = coin.web3_instances.get(index).cloned() else {
            return false;
        };
        let held_until = instance
            .place
            .health()
            .filter(|health| health.state == NodeState::OnHold)
            .and_then(|health| health.hold_until);
        match held_until {
            Some(until) => {
                drop(coin);
                let wait = (until - clock.now()).max(0.) + clock.random_up_to(AFTER_HOLD_DELAY_S);
                clock.sleep(wait).await;
            },
            None => {
                coin.probe_node(&instance, clock).await;
                return true;
            },
        }
    }
}

impl EthCoin {
    /// One probe of `instance`, a node of this platform (items 2 and 3), at most [`PROBE_NODE_BOUND_S`] long, each of
    /// its requests at most [`NODE_CUTOFF_S`]. Its answers count for node health as any other answer does. The time it
    /// ended is kept. Its requests count under `probe` (CRD ch.35, status note of 2026-12-26 after T35.67, item 2).
    pub(crate) async fn probe_node(&self, instance: &Web3Instance, clock: &dyn ProbeClock) {
        let requests = within(clock, PROBE_NODE_BOUND_S, self.probe_requests(instance, clock));
        with_caller(RequestCaller::Probe, requests).await;
        let capabilities = instance.place.set().capabilities();
        capabilities.probe_ended(instance.place.index(), clock.now().max(0.) as u64);
    }

    async fn probe_requests(&self, instance: &Web3Instance, clock: &dyn ProbeClock) {
        let capabilities = instance.place.set().capabilities();
        let index = instance.place.index();
        let provider = provider_with_cutoff(&instance.web3, NODE_CUTOFF_S).unwrap_or_else(|| instance.web3.clone());
        let block = |number: BlockNumber| {
            let provider = provider.clone();
            assert_send_future(async move {
                provider
                    .client()
                    .request::<_, Option<Json>>("eth_getBlockByNumber", (number, false))
                    .await
            })
        };

        // Whether the node answered a request of this probe that is not a log request (CRD ch.35, status note of
        // 2026-12-23 after T35.62, item 2).
        let mut answered_other = false;

        // The two blocks of the block time (item 2).
        let latest = within(clock, NODE_CUTOFF_S, block(BlockNumber::Latest)).await;
        answered_other |= latest.as_ref().is_some_and(got_answer);
        let tip = match latest {
            Some(Ok(Some(head))) => match (hex_number(&head["number"]), hex_number(&head["timestamp"])) {
                (Some(number), Some(time)) => Some((number, time)),
                _ => None,
            },
            _ => None,
        };
        let mut measured = false;
        if let Some((number, time)) = tip.filter(|(number, _)| *number >= BLOCK_TIME_SPAN) {
            let older = within(
                clock,
                NODE_CUTOFF_S,
                block(BlockNumber::Number(number - BLOCK_TIME_SPAN)),
            )
            .await;
            answered_other |= older.as_ref().is_some_and(got_answer);
            if let Some(Ok(Some(old))) = older {
                if let Some(old_time) = hex_number(&old["timestamp"]) {
                    let block_time = time.saturating_sub(old_time) as f64 / BLOCK_TIME_SPAN as f64;
                    measured = capabilities.measured_block_time(index, block_time);
                }
            }
        }
        // *D* of the set; no deep request when this probe could not read the block time.
        let depth = if measured { capabilities.depth() } else { None };

        // The swap contract's payment state for the zero id.
        let contract = self.swap_contract_address;
        if !contract.is_zero() {
            if let Some(outcome) = within(clock, NODE_CUTOFF_S, self.zero_payment_call(&provider, contract)).await {
                answered_other |= got_answer(&outcome);
                match outcome {
                    Ok(_) => capabilities.probe_contract_call(index, true),
                    Err(e) if answered_with_error(&e) => capabilities.probe_contract_call(index, false),
                    Err(_) => (),
                }
            }
        }

        // The logs of the newest block, and of the one block at D below the tip.
        if let Some((number, _)) = tip {
            let topic = match SWAP_CONTRACT.event("PaymentSent") {
                Ok(event) => event.signature(),
                Err(_) => H256::zero(),
            };
            // The latest reason a log request of this probe sets the mark for, until a later one is answered (CRD ch.35,
            // status note of 2026-12-23 after T35.62, item 2).
            let (outcome, failure) = self.probe_log_read(instance, clock, topic, contract, number).await;
            let mut log_failure = if matches!(outcome, Some(Ok(_))) { None } else { failure };
            if let Some(depth) = depth.filter(|depth| *depth <= number) {
                let at = number - depth;
                let (outcome, failure) = self.probe_log_read(instance, clock, topic, contract, at).await;
                log_failure = if matches!(outcome, Some(Ok(_))) {
                    None
                } else {
                    failure.or(log_failure)
                };
                match outcome {
                    Some(Ok(_)) => capabilities.answered_at(index, depth),
                    Some(Err(e)) if lookback_failure(&e) => capabilities.short_at(index, depth),
                    _ => (),
                }
            }
            // The log requests go out only after the newest block was answered, so whether the node answered another
            // request of the probe is known here.
            if let (Some(reason), true) = (log_failure, answered_other) {
                capabilities.log_probe_failed(index, reason, clock.now());
            }
        }

        // Each fee method the coin uses.
        let gas_price = {
            let provider = provider.clone();
            assert_send_future(async move { provider.client().request_noparams::<U256>("eth_gasPrice").await })
        };
        match within(clock, NODE_CUTOFF_S, gas_price).await {
            Some(Ok(_)) => capabilities.probe_fee_call(index, FEE_METHODS[0], true),
            Some(Err(e)) if answered_with_error(&e) => capabilities.probe_fee_call(index, FEE_METHODS[0], false),
            _ => (),
        }
        let fee_history = {
            let provider = provider.clone();
            assert_send_future(async move {
                provider
                    .client()
                    .request::<_, FeeHistoryResult>(
                        "eth_feeHistory",
                        (U256::from(1u64), BlockNumber::Latest, &[] as &[f64]),
                    )
                    .await
            })
        };
        match within(clock, NODE_CUTOFF_S, fee_history).await {
            Some(Ok(_)) => capabilities.probe_fee_call(index, FEE_METHODS[1], true),
            Some(Err(e)) if answered_with_error(&e) => capabilities.probe_fee_call(index, FEE_METHODS[1], false),
            _ => (),
        }
    }

    /// One log request of the probe of `instance`, over the logs of `contract` with the first topic `topic` in the block
    /// `at` (item 3), on the node's own provider; `None` as its outcome when it got no answer within the cutoff. The
    /// second value is the reason the request sets the mark *log probe failed* for, when it failed so (CRD ch.35, status
    /// note of 2026-12-23 after T35.62, item 2). A provider that is not the transport of the coin notes nothing.
    async fn probe_log_read(
        &self,
        instance: &Web3Instance,
        clock: &dyn ProbeClock,
        topic: H256,
        contract: Address,
        at: u64,
    ) -> (Option<Result<(), String>>, Option<LogProbeFailure>) {
        let (provider, note) = provider_noting_log_failures(&instance.web3)
            .unwrap_or_else(|| (instance.web3.clone(), LogFailureNote::default()));
        let querier = self.logs_querier_on(provider);
        let outcome = within(clock, NODE_CUTOFF_S, querier.get_logs(topic, contract, at, at))
            .await
            .map(|read| read.map(|_| ()));
        let failure = match outcome {
            Some(Err(_)) => note.lock().unwrap_or_else(PoisonError::into_inner).take(),
            _ => None,
        };
        (outcome, failure)
    }

    /// An `eth_call` of the swap contract `contract`'s payment state for the zero id, at the latest block (item 3).
    fn zero_payment_call(
        &self,
        provider: &super::alloy_compat::KdfProvider,
        contract: Address,
    ) -> impl StdFuture<Output = Result<Bytes, RpcError<alloy::transports::TransportErrorKind>>> + Send + 'static {
        let provider = provider.clone();
        let data = SWAP_CONTRACT
            .function("payments")
            .ok()
            .and_then(|function| function.encode_input(&[Token::FixedBytes(vec![0u8; 32])]).ok());
        let request = CallRequest {
            from: None,
            to: contract,
            gas: None,
            gas_price: None,
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            value: None,
            data: data.map(Into::into),
        };
        assert_send_future(async move {
            provider
                .client()
                .request::<_, Bytes>("eth_call", (request, BlockNumber::Latest))
                .await
        })
    }
}

/// The hosts of `instances` that have a node `able` says is able, without repeats (ch.51, status note of 2026-12-19
/// on hosts that can read the swap history, item 1).
pub(crate) fn hosts_with_able_node(instances: &[Web3Instance], able: impl Fn(&Web3Instance) -> bool) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for instance in instances.iter().filter(|instance| able(instance)) {
        if let Some(host) = node_host(&instance.url) {
            if !hosts.contains(&host) {
                hosts.push(host);
            }
        }
    }
    hosts
}

/// Whether one of `instances` is the trusted node `trusted` (a `swap_evidence_node` value or the one listed host) and
/// `able` says it is able.
pub(crate) fn trusted_node_is_able(
    instances: &[Web3Instance],
    trusted: &str,
    able: impl Fn(&Web3Instance) -> bool,
) -> bool {
    let trusted = node_name(trusted);
    instances
        .iter()
        .any(|instance| node_name(&instance.url) == trusted && able(instance))
}
