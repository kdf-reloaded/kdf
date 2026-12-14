//! Bounded `eth_getLogs` windows of the EVM swap paths and the V1 wait for a payment's spend
//! (CRD ch.17 R17.8.1 -- R17.8.3a).
//!
//! # Purpose
//!
//! Every `eth_getLogs` that an EVM swap path issues covers at most `W` blocks, the inclusive range
//! `[from, from + W - 1]`. `W` starts at the coin's `logs_block_range` and shrinks, for the rest of the coin's
//! session, to a smaller size that was answered on the failover path after the nodes refused a range. A node that
//! is asked on its own has a window of its own (CRD ch.17, status note of 2026-12-14 after R17.8.2): a smaller size
//! that such a node answered after its refusal becomes the window of that node and leaves `W` as it is, so one node
//! with a low limit does not make the other nodes of the coin search in small windows. Such a node also keeps the
//! size of its next request after a refusal across its reads, so a read that is dropped before a smaller request is
//! answered does not start the descent again. A node that refuses a single block
//! when it is asked on its own is not asked for logs on its own for [`SINGLE_BLOCK_SKIP_S`] at a time. The wait
//! for one of the node's own V1 payments to be spent searches forward from a cursor and leaves at its deadline
//! whatever the nodes answer. The search for the spend or the refund of a V1 payment scans from the tip downwards
//! and remembers, per payment, the blocks it has scanned (R17.8.3a). The log search of a node that is asked on its
//! own keeps the blocks that node answered without the event, per node and payment, and scans the unscanned blocks
//! from both ends in turn (status note of 2026-12-13 after R17.8.3a).
//!
//! # Public exports
//!
//! - [`LogsWindow`]: the per-coin window state, with the window of each node that is asked on its own; a token
//!   shares its platform's.
//! - [`PaymentScans`]: the blocks already scanned for each payment, per coin session (R17.8.3a); it lives in the
//!   [`LogsWindow`] state, so a token shares it with its platform.
//! - [`NodeScans`]: the record of each node asked on its own, per payment: the blocks that node answered without
//!   the event, the event they were scanned for, the node's receipt block of the payment, the range of its last
//!   read and the kind of its last failure ([`NodeReadFailure`]). It lives in the [`LogsWindow`] state too.
//!   [`SpendEvent`] names the event, [`NodeScanState`] is what the progress text reads of one record.
//! - [`range_refusal`]: classifies a JSON-RPC error as a refusal of the range's size (R17.8.2).
//! - `EthCoinImpl::logs_window`, `EthCoinImpl::log_window_end`, `EthCoinImpl::logs_querier`: the current `W`,
//!   the end of the window that starts at a block, and the owned handle that runs the bounded query
//!   (`EthCoinImpl::logs_querier_on` over the provider of one node).
//! - `EthCoinImpl::node_logs_window`: the window of one node that is asked on its own.
//! - [`SINGLE_BLOCK_REFUSED`], [`SINGLE_BLOCK_SKIP_S`]: the failure text of a read whose node refuses a single
//!   block, and how long the direct log reads of such a node are skipped.
//! - `EthCoin::wait_for_payment_spend`: the V1 spend wait (R17.8.3).
//!
//! # Invariants
//!
//! - `W` is never above `logs_block_range` and never below 1.
//! - Windows of one range neither overlap nor skip a block.
//! - `W` shrinks only to a size that was answered: after a refusal of the range's size the query tries a smaller
//!   range, and on the failover path the size becomes `W` when that request is answered. A refusal alone never
//!   changes `W`. A refusal of a single block is returned as a failure, and so is every other failure (a bare
//!   -32602 without a range or limit phrase can come from a malformed request of our own).
//! - Only the failover path reduces `W`, and the INFO and WARN lines about `W` are written for a change of `W`
//!   only (CRD ch.17, status note of 2026-12-14 after R17.8.2, items 4 and 6). A read that asks one node on its
//!   own (`EthCoinImpl::logs_querier_on`) never changes `W`.
//! - The window of a node that is asked on its own (the same status note, items 1 to 3) is the smallest block count
//!   that node answered after a refusal of a larger range. It is kept per node for the coin session, under the name
//!   the transport gives the node, so a token shares it with its platform. It never grows, it is never below 1,
//!   and it is read as at most `W`: a `W` that the failover path reduced bounds every node's window from then on.
//!   A node without a window of its own asks at most `W`. The first reduction of a node's window in the session is
//!   logged at WARN and every later one at INFO, in the transport's form of ticker, host and list position.
//! - The nodes that refused a single block are remembered only for the reads that ask one node on its own
//!   (`EthCoinImpl::logs_querier_on`). Such a node gets no log request of a direct read for
//!   [`SINGLE_BLOCK_SKIP_S`] after its refusal. The first direct read after that asks it for one block, and one
//!   read at a time does so. The failover path keeps no such memory.
//! - The next size of a node is kept only for the reads that ask one node on its own. It is written when the node
//!   refuses a range of more than one block, before the next request is sent, and it never changes `W`. A direct
//!   read of the node asks at most that size while it is below the window of the node. It ends when a request that
//!   covered at least that many blocks is answered (the size then becomes the window of the node when it is below
//!   that window), when it is no longer below the window of the node, or when the node refuses a single block; it
//!   has no time limit. An answered request that covered fewer blocks, because the rest of the range was shorter,
//!   changes neither the next size nor the window of the node. The descent of the failover path lives in one query.
//! - The cursors of the spend wait and of the V2 search go back to their start at most once per minute, after a
//!   poll that reached the tip without a result.
//! - The spend wait checks its deadline on every iteration, after a failed query as after a successful one.
//! - A scanned interval never contains a block closer than `REORG_MARGIN_BLOCKS` below the tip that the scan saw.
//! - A search that scans its whole range without a result drops the payment's scanned blocks (a lagging node can have
//!   answered a window as empty), not its receipt block.
//! - The scanned blocks are bounded per payment (`SCANNED_INTERVALS_CAP` intervals) and in all
//!   (`SCANNED_PAYMENTS_CAP` payments, least recently used first out). Forgetting only costs a rescan.
//! - The record of a node asked on its own is kept under the same rules: `SCANNED_INTERVALS_CAP` intervals per
//!   node and payment, `SCANNED_PAYMENTS_CAP` payments with the least recently used first out, and never a block
//!   closer than `REORG_MARGIN_BLOCKS` below the tip that node showed. It belongs to one of the two events; a read
//!   for the other event clears its scanned blocks and keeps the receipt block. A read that scanned its whole range
//!   without the event clears the scanned blocks and the receipt block, so the next read reads the receipt again
//!   and scans the range again; the record stays, with the range of that read and that outcome as the kind of the
//!   node's last failure.
//! - The log lines name a node by host only: the all-failed error of the transport already carries the host-only
//!   label of the node whose answer it renders (CRD ch.35 R35.1.14), and the lines about a skipped node are built
//!   by the transport in its form of ticker, host and list position (R35.1.16).
//! - The transport's WARN line of a node that answered `eth_getLogs` with a JSON-RPC error (CRD ch.35 R35.1.15) is
//!   written once per descent of a node that is asked on its own: at WARN for a request that is sent while the node
//!   has no next size, and at DEBUG, with the same text, for a request that is sent while the node has a next size
//!   and for the request of one block that follows a skip. When a request whose line is written at DEBUG is
//!   answered with a JSON-RPC error that is no refusal of the range, the read writes the line at WARN itself, with
//!   the text of the transport, and returns the error. The failover path keeps the WARN line for every request.

use super::alloy_compat::provider::{direct_node_line, provider_with_failures_noted};
use super::alloy_compat::KdfProvider;
use super::*;
use alloy::rpc::json_rpc::RpcError;
use common::log::{debug, info, warn};
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;

/// The JSON-RPC code a node answers when a request is too large (EIP-1474 "limit exceeded").
const LIMIT_EXCEEDED_CODE: i64 = -32005;

/// The phrases of an error message that name a block range or a limit (R17.8.2), lower case.
const REFUSAL_PHRASES: [&str; 5] = ["range", "limit", "too large", "exceed", "more than"];

/// How long, in seconds, the direct log reads of a node are skipped after the node refused `eth_getLogs` for a
/// single block. The first direct read after that time asks the node for one block.
pub(crate) const SINGLE_BLOCK_SKIP_S: u64 = 600;

/// The failure text of a log read whose node refuses `eth_getLogs` for a single block. A read that is skipped fails
/// with this text alone; a read whose request of one block was refused adds the node's answer.
pub(crate) const SINGLE_BLOCK_REFUSED: &str = "the node refuses eth_getLogs for a single block";

/// How many of the newest blocks of a poll the spend wait's cursor stays behind (CRD ch.17 R17.8.3). A reorganization
/// can replace the tip block, or one of the newest few, with a block that carries the spend; the next poll scans
/// these blocks again, so such a spend is still found.
pub(crate) const REORG_MARGIN_BLOCKS: u64 = 12;

/// Seconds between two polls of the spend wait.
pub(crate) const SPEND_WAIT_POLL_S: f64 = 5.;

/// The least time between two returns of a wait's cursor to its start (CRD ch.17 R17.8.3), in milliseconds. A
/// window that a lagging node answered as empty is searched again within this time.
const CURSOR_RESET_EVERY_MS: u64 = 60_000;

/// How many payments' scanned blocks a coin session keeps (CRD ch.17 R17.8.3a). The least recently used payment is
/// forgotten first; forgetting a payment costs a rescan of its range, nothing else.
pub(crate) const SCANNED_PAYMENTS_CAP: usize = 1024;

/// How many disjoint scanned intervals one payment keeps. A scan cut short leaves its newest windows as a separate
/// interval above the older one; the next call closes the gap, so more than a few are not expected. Past the cap the
/// narrowest interval is forgotten.
pub(crate) const SCANNED_INTERVALS_CAP: usize = 16;

/// What identifies a V1 payment in [`PaymentScans`]: the swap contract and the payment's swap id.
pub(crate) type PaymentKey = (Address, Vec<u8>);

/// The state of the window `W` of one coin. Clones share it, so a token and its platform share one `W` and the
/// window of each node that is asked on its own (they ask the same nodes).
#[derive(Clone, Debug, Default)]
pub(crate) struct LogsWindow(Arc<LogsWindowState>);

#[derive(Debug, Default)]
struct LogsWindowState {
    /// The reduced `W`; 0 while `W` has not been reduced, in which case it is the coin's `logs_block_range`. Only
    /// the failover path reduces it.
    reduced_to: AtomicU64,
    /// Whether the first reduction has been logged at WARN.
    warned: AtomicBool,
    /// Whether the window has been logged at INFO on the coin's first bounded query.
    announced: AtomicBool,
    /// The blocks scanned for each V1 payment (R17.8.3a). The lock is never held across an await.
    payments: Mutex<PaymentScans>,
    /// The record of each node that is asked on its own, per V1 payment (status note of 2026-12-13 after R17.8.3a).
    /// The lock is never held across an await.
    node_payments: Mutex<NodeScans>,
    /// The time between two returns of a wait's cursor to its start, in milliseconds; 0 while it has the
    /// default `CURSOR_RESET_EVERY_MS`. Only a test sets it.
    cursor_reset_ms: AtomicU64,
    /// The nodes that refused a single block when they were asked on their own, each under the name the transport
    /// gives it (ticker of the node list, host, list position). A node stays here for the rest of the session, so
    /// its first skip is warned about once. The lock is never held across an await.
    refusing: Mutex<HashMap<String, RefusingNode>>,
    /// The next size of each node that is asked on its own, under the name `refusing` knows it by: what the node's
    /// next request asks at most after its refusals of a range of more than one block, the smallest size they
    /// gave. It is written when a refusal is seen, so it outlives a read that is dropped before a smaller request
    /// is answered. It has no time limit. The lock is never held across an await.
    next_sizes: Mutex<HashMap<String, SmallerTry>>,
    /// The window of each node that is asked on its own, under the name `refusing` knows it by (CRD ch.17, status
    /// note of 2026-12-14 after R17.8.2, items 1 and 2): the smallest block count the node answered after a refusal
    /// of a larger range. A node is here from the first reduction of its window on, for the rest of the session; a
    /// node that is not here asks at most `W`. A value never grows and is never below 1; it is read as at most `W`.
    /// The lock is never held across an await.
    node_windows: Mutex<HashMap<String, u64>>,
    /// Seconds added to the clock that the skip of a refusing node reads. Only a test sets it.
    skip_clock_ahead_s: AtomicU64,
}

/// A node that refused `eth_getLogs` for a single block when it was asked on its own.
#[derive(Debug)]
struct RefusingNode {
    /// When (UNIX seconds) the node last refused a single block; `None` since it answered the try that follows a
    /// skip.
    refused_at: Option<u64>,
    /// Whether a read is making the try that follows a skip.
    trying: bool,
}

/// What a log read of a node that is asked on its own does first.
#[derive(Debug, PartialEq)]
enum DirectRead {
    /// The node is not skipped: the read asks it as usual.
    Ask,
    /// The node is skipped, or another read is trying it: the read fails without a request.
    Skip,
    /// The skip has run out: this read tries the node with a request of one block.
    Try,
}

/// The try that follows a skip, while its request is under way. When it is dropped without an answer and without
/// a refusal (the read was cancelled, or its request failed in another way), the node stays skipped and the next
/// direct read tries it.
struct SkipTry {
    window: LogsWindow,
    node: String,
}

impl Drop for SkipTry {
    fn drop(&mut self) { self.window.end_try(&self.node); }
}

/// The blocks already scanned for the spend or the refund of each V1 payment, for the rest of the coin's session
/// (CRD ch.17 R17.8.3a).
#[derive(Debug, Default)]
struct PaymentScans {
    payments: HashMap<PaymentKey, PaymentScan>,
    /// Counts the uses, to find the least recently used payment.
    clock: u64,
}

#[derive(Debug, Default)]
struct PaymentScan {
    /// The block of the payment's receipt, once it has been read.
    receipt_block: Option<u64>,
    /// The scanned blocks as disjoint, non-adjacent inclusive intervals, ascending.
    scanned: Vec<(u64, u64)>,
    last_used: u64,
}

impl PaymentScans {
    fn touch(&mut self, key: &PaymentKey) -> &mut PaymentScan {
        self.clock += 1;
        let clock = self.clock;
        if !self.payments.contains_key(key) && self.payments.len() >= SCANNED_PAYMENTS_CAP {
            let least_recent = self
                .payments
                .iter()
                .min_by_key(|(_, scan)| scan.last_used)
                .map(|(key, _)| key.clone());
            if let Some(least_recent) = least_recent {
                self.payments.remove(&least_recent);
            }
        }
        let scan = self.payments.entry(key.clone()).or_default();
        scan.last_used = clock;
        scan
    }
}

impl PaymentScan {
    /// Adds the inclusive interval `[from, to]` to the scanned blocks.
    fn mark(&mut self, from: u64, to: u64) {
        self.scanned.push((from, to));
        self.scanned.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(self.scanned.len());
        for &(lo, hi) in &self.scanned {
            match merged.last_mut() {
                Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
                _ => merged.push((lo, hi)),
            }
        }
        while merged.len() > SCANNED_INTERVALS_CAP {
            if let Some(narrowest) = (0..merged.len()).min_by_key(|i| merged[*i].1 - merged[*i].0) {
                merged.remove(narrowest);
            }
        }
        self.scanned = merged;
    }

    /// The highest run of unscanned blocks in `[floor, end]`, as `(lowest, highest)`; `None` when every block of
    /// the range is scanned.
    fn highest_unscanned(&self, floor: u64, end: u64) -> Option<(u64, u64)> {
        if end < floor {
            return None;
        }
        let mut highest = end;
        for &(lo, hi) in self.scanned.iter().rev() {
            if hi < floor {
                break;
            }
            if lo > highest {
                continue;
            }
            if hi >= highest {
                // The interval covers the top of what is left; continue below it.
                if lo <= floor {
                    return None;
                }
                highest = lo - 1;
                continue;
            }
            return Some((hi.saturating_add(1).max(floor), highest));
        }
        Some((floor, highest))
    }

    /// The lowest run of unscanned blocks in `[floor, end]`, as `(lowest, highest)`; `None` when every block of
    /// the range is scanned.
    fn lowest_unscanned(&self, floor: u64, end: u64) -> Option<(u64, u64)> {
        if end < floor {
            return None;
        }
        let mut lowest = floor;
        for &(lo, hi) in &self.scanned {
            if lo > end {
                break;
            }
            if hi < lowest {
                continue;
            }
            if lo <= lowest {
                // The interval covers the bottom of what is left; continue above it.
                if hi >= end {
                    return None;
                }
                lowest = hi + 1;
                continue;
            }
            return Some((lowest, lo - 1));
        }
        Some((lowest, end))
    }
}

/// The event of the swap contract that a node's logs are searched for: the one the contract's state of the payment
/// names.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SpendEvent {
    /// The receiver claimed the payment (`ReceiverSpent`).
    Claim,
    /// The sender refunded the payment (`SenderRefunded`).
    Refund,
}

/// The kind of the last failure of the spend read of one node for one payment (CRD ch.17, status note of
/// 2026-12-13 after R17.8.3a, item 5). It holds no text of the node.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum NodeReadFailure {
    /// The node's latest block was not read.
    LatestBlock,
    /// The payment's state was not read from the swap contract.
    PaymentState,
    /// A log request failed.
    LogRequest,
    /// The transaction of the event was not read.
    EventTransaction,
    /// The node's logs of the whole range hold no event of the payment, while its state of the payment names one.
    NoEventInLogs,
}

impl NodeReadFailure {
    /// The fixed words that name the kind in the progress text of the spend search.
    pub(crate) fn phrase(self) -> &'static str {
        match self {
            NodeReadFailure::LatestBlock => "its latest block was not read",
            NodeReadFailure::PaymentState => "the payment's state was not read",
            NodeReadFailure::LogRequest => "a log request failed",
            NodeReadFailure::EventTransaction => "the transaction of the event was not read",
            NodeReadFailure::NoEventInLogs => "its logs hold no event of the payment",
        }
    }
}

/// The record of each node that is asked on its own, per V1 payment, for the rest of the coin's session (CRD ch.17,
/// status note of 2026-12-13 after R17.8.3a). At most `SCANNED_PAYMENTS_CAP` payments are kept, the least recently
/// used one is forgotten first.
#[derive(Debug, Default)]
struct NodeScans {
    payments: HashMap<PaymentKey, PaymentNodes>,
    /// Counts the uses, to find the least recently used payment.
    clock: u64,
}

/// The records of one payment, each under the name the window state gives its node.
#[derive(Debug, Default)]
struct PaymentNodes {
    nodes: HashMap<String, NodeScan>,
    last_used: u64,
}

/// What one node, asked on its own, has shown of the spend of one payment.
#[derive(Debug)]
struct NodeScan {
    /// The block of the payment's receipt as this node gave it, and the blocks this node answered without the
    /// event. Its `last_used` is not read: the payment carries the use count.
    scan: PaymentScan,
    /// The event the blocks were scanned for; `None` until a log search of the node began.
    event: Option<SpendEvent>,
    /// The low end of the node's search: the search's start block until a log search of the node began, then the
    /// low end of its last log search.
    low_end: u64,
    /// The latest block the node showed to its last log search.
    tip: Option<u64>,
    /// The kind of the node's last failure; `None` after a read that ended without one.
    last_failure: Option<NodeReadFailure>,
}

impl NodeScan {
    fn new(low_end: u64) -> NodeScan {
        NodeScan {
            scan: PaymentScan::default(),
            event: None,
            low_end,
            tip: None,
            last_failure: None,
        }
    }
}

/// What the progress text of the spend search reads of the record of one node.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct NodeScanState {
    /// The low end of the node's search.
    pub(crate) low_end: u64,
    /// The latest block the node showed to its last log search.
    pub(crate) tip: Option<u64>,
    /// How many blocks from the low end upwards the node answered without the event.
    pub(crate) scanned: u64,
    pub(crate) last_failure: Option<NodeReadFailure>,
}

impl NodeScans {
    /// The record of `node` for the payment, made with the low end `start_block` when there is none. A new payment
    /// past the cap replaces the least recently used one.
    fn record(&mut self, node: &str, key: &PaymentKey, start_block: u64) -> &mut NodeScan {
        self.clock += 1;
        let clock = self.clock;
        if !self.payments.contains_key(key) && self.payments.len() >= SCANNED_PAYMENTS_CAP {
            let least_recent = self
                .payments
                .iter()
                .min_by_key(|(_, nodes)| nodes.last_used)
                .map(|(key, _)| key.clone());
            if let Some(least_recent) = least_recent {
                self.payments.remove(&least_recent);
            }
        }
        let nodes = self.payments.entry(key.clone()).or_default();
        nodes.last_used = clock;
        nodes
            .nodes
            .entry(node.to_owned())
            .or_insert_with(|| NodeScan::new(start_block))
    }

    /// The record of `node` for the payment, when there is one. A record that was forgotten is not made again.
    fn existing(&mut self, node: &str, key: &PaymentKey) -> Option<&mut NodeScan> {
        self.clock += 1;
        let clock = self.clock;
        let nodes = self.payments.get_mut(key)?;
        nodes.last_used = clock;
        nodes.nodes.get_mut(node)
    }
}

impl LogsWindow {
    fn with_scans<R>(&self, f: impl FnOnce(&mut PaymentScans) -> R) -> R {
        let mut scans = self.0.payments.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut scans)
    }

    /// The block of the payment's receipt, when an earlier call has read it.
    pub(crate) fn receipt_block(&self, key: &PaymentKey) -> Option<u64> {
        self.with_scans(|scans| scans.payments.get(key).and_then(|scan| scan.receipt_block))
    }

    /// Forgets the blocks scanned for the payment, not its receipt block (R17.8.3a): a call that scanned the whole
    /// range without a result can have been misled by a node that lagged behind the tip.
    pub(crate) fn forget_scanned(&self, key: &PaymentKey) {
        self.with_scans(|scans| {
            if let Some(scan) = scans.payments.get_mut(key) {
                scan.scanned.clear();
            }
        });
    }

    /// The least time between two returns of a wait's cursor to its start, in milliseconds (R17.8.3).
    pub(crate) fn cursor_reset_every_ms(&self) -> u64 {
        match self.0.cursor_reset_ms.load(AtomicOrdering::SeqCst) {
            0 => CURSOR_RESET_EVERY_MS,
            set => set,
        }
    }

    /// Sets the time between two cursor resets (tests).
    #[cfg(test)]
    pub(crate) fn set_cursor_reset_every_ms(&self, ms: u64) {
        self.0.cursor_reset_ms.store(ms, AtomicOrdering::SeqCst);
    }

    /// Remembers the block of the payment's receipt.
    pub(crate) fn set_receipt_block(&self, key: &PaymentKey, block: u64) {
        self.with_scans(|scans| scans.touch(key).receipt_block = Some(block));
    }

    /// The highest run of blocks in `[floor, end]` that have not been scanned for the payment, as
    /// `(lowest, highest)`; `None` when the whole range has been scanned.
    pub(crate) fn highest_unscanned(&self, key: &PaymentKey, floor: u64, end: u64) -> Option<(u64, u64)> {
        self.with_scans(|scans| match scans.payments.get(key) {
            Some(scan) => scan.highest_unscanned(floor, end),
            None => (floor <= end).then_some((floor, end)),
        })
    }

    /// Records the inclusive range `[from, to]` as scanned for the payment, without error and without a spend or
    /// refund. Blocks closer than `REORG_MARGIN_BLOCKS` below `tip` are never recorded (R17.8.3a): a
    /// reorganization can replace them, so the next call scans them again.
    pub(crate) fn mark_scanned(&self, key: &PaymentKey, from: u64, to: u64, tip: u64) {
        let to = to.min(tip.saturating_sub(REORG_MARGIN_BLOCKS));
        // With a tip below the margin nothing is old enough to record (`tip - margin` would be block 0 itself).
        if tip < REORG_MARGIN_BLOCKS || from > to {
            return;
        }
        self.with_scans(|scans| scans.touch(key).mark(from, to));
    }

    /// The scanned intervals of a payment (tests).
    #[cfg(test)]
    pub(crate) fn scanned_intervals(&self, key: &PaymentKey) -> Vec<(u64, u64)> {
        self.with_scans(|scans| {
            scans
                .payments
                .get(key)
                .map(|scan| scan.scanned.clone())
                .unwrap_or_default()
        })
    }

    /// How many payments are remembered (tests).
    #[cfg(test)]
    pub(crate) fn remembered_payments(&self) -> usize { self.with_scans(|scans| scans.payments.len()) }

    fn with_node_scans<R>(&self, f: impl FnOnce(&mut NodeScans) -> R) -> R {
        let mut scans = self
            .0
            .node_payments
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut scans)
    }

    /// Keeps `failure` as the kind of the last failure of `node` for the payment. A node without a record gets one
    /// with the low end `start_block`, the start block of the search.
    pub(crate) fn note_node_failure(&self, node: &str, key: &PaymentKey, start_block: u64, failure: NodeReadFailure) {
        self.with_node_scans(|scans| scans.record(node, key, start_block).last_failure = Some(failure));
    }

    /// A read of `node` for the payment ended without a failure: the kind of its last failure is cleared.
    pub(crate) fn clear_node_failure(&self, node: &str, key: &PaymentKey) {
        self.with_node_scans(|scans| {
            if let Some(record) = scans.existing(node, key) {
                record.last_failure = None;
            }
        });
    }

    /// A log search of `node` for `event` of the payment begins. A record that was scanned for the other event
    /// starts anew: its scanned blocks are cleared. A node without a record gets one with the low end
    /// `start_block`. The answer is the block of the payment's receipt, when the node gave it to an earlier read.
    pub(crate) fn begin_node_scan(
        &self,
        node: &str,
        key: &PaymentKey,
        event: SpendEvent,
        start_block: u64,
    ) -> Option<u64> {
        self.with_node_scans(|scans| {
            let record = scans.record(node, key, start_block);
            if record.event != Some(event) {
                record.scan.scanned.clear();
                record.event = Some(event);
            }
            record.scan.receipt_block
        })
    }

    /// Keeps the range of the log search of `node` for the payment that is about to scan: its low end and the
    /// node's latest block, and with them the block of the payment's receipt when the node gave one to this read.
    pub(crate) fn set_node_range(
        &self,
        node: &str,
        key: &PaymentKey,
        receipt_block: Option<u64>,
        low_end: u64,
        tip: u64,
    ) {
        self.with_node_scans(|scans| {
            if let Some(record) = scans.existing(node, key) {
                if receipt_block.is_some() {
                    record.scan.receipt_block = receipt_block;
                }
                record.low_end = low_end;
                record.tip = Some(tip);
            }
        });
    }

    /// The next window of a log search of `node` for the payment in `[bottom, top]`, the blocks the read has not
    /// asked yet: with `from_top` the newest `window` blocks of the highest run the node's record does not hold,
    /// otherwise the oldest `window` blocks of the lowest such run. `None` when the record holds every block of
    /// the range.
    pub(crate) fn next_node_window(
        &self,
        node: &str,
        key: &PaymentKey,
        (bottom, top): (u64, u64),
        window: u64,
        from_top: bool,
    ) -> Option<(u64, u64)> {
        let window = window.max(1);
        let run = self.with_node_scans(|scans| match (scans.existing(node, key), from_top) {
            (Some(record), true) => record.scan.highest_unscanned(bottom, top),
            (Some(record), false) => record.scan.lowest_unscanned(bottom, top),
            (None, _) => (bottom <= top).then_some((bottom, top)),
        });
        run.map(|(lowest, highest)| {
            if from_top {
                (lowest.max(highest.saturating_add(1).saturating_sub(window)), highest)
            } else {
                (lowest, highest.min(lowest.saturating_add(window - 1)))
            }
        })
    }

    /// Records the inclusive range `[from, to]` as answered by `node` without the event of the payment. Blocks
    /// closer than `REORG_MARGIN_BLOCKS` below `tip`, the latest block the node showed, are never recorded: a
    /// reorganization can replace them, so the next read asks them again.
    pub(crate) fn mark_node_scanned(&self, node: &str, key: &PaymentKey, from: u64, to: u64, tip: u64) {
        let to = to.min(tip.saturating_sub(REORG_MARGIN_BLOCKS));
        // With a tip below the margin nothing is old enough to record.
        if tip < REORG_MARGIN_BLOCKS || from > to {
            return;
        }
        self.with_node_scans(|scans| {
            if let Some(record) = scans.existing(node, key) {
                record.scan.mark(from, to);
            }
        });
    }

    /// A log search of `node` scanned its whole range, `low_end` to `tip`, without the event of the payment. The
    /// scanned blocks of the record are cleared: a node that lagged behind its own tip can have answered a window
    /// as empty, so the next read scans the range again. The block of the payment's receipt is cleared with them:
    /// a receipt block the node gave can be wrong, and the payment can have moved further down than the margin
    /// below it, so the next read reads the receipt again and takes its low end from that. The record stays, with
    /// the range of this read, and [`NodeReadFailure::NoEventInLogs`] becomes the kind of the node's last failure.
    pub(crate) fn note_node_range_without_event(&self, node: &str, key: &PaymentKey, low_end: u64, tip: u64) {
        self.with_node_scans(|scans| {
            let record = scans.record(node, key, low_end);
            record.scan.scanned.clear();
            record.scan.receipt_block = None;
            record.low_end = low_end;
            record.tip = Some(tip);
            record.last_failure = Some(NodeReadFailure::NoEventInLogs);
        });
    }

    /// The records of the payment with the swap id `id`, each with the name of its node. When more than one swap
    /// contract holds a payment of that id, the records of the one used last are answered.
    pub(crate) fn node_scans_of(&self, id: &[u8]) -> Vec<(String, NodeScanState)> {
        self.with_node_scans(|scans| {
            let newest = scans
                .payments
                .iter()
                .filter(|(key, _)| key.1 == id)
                .max_by_key(|(_, nodes)| nodes.last_used);
            let Some((_, nodes)) = newest else {
                return Vec::new();
            };
            nodes
                .nodes
                .iter()
                .map(|(node, record)| {
                    let scanned = record
                        .scan
                        .scanned
                        .iter()
                        .filter(|(_, hi)| *hi >= record.low_end)
                        .map(|(lo, hi)| hi - (*lo).max(record.low_end) + 1)
                        .sum();
                    let state = NodeScanState {
                        low_end: record.low_end,
                        tip: record.tip,
                        scanned,
                        last_failure: record.last_failure,
                    };
                    (node.clone(), state)
                })
                .collect()
        })
    }

    /// The blocks the record of `node` holds for the payment (tests).
    #[cfg(test)]
    pub(crate) fn node_scanned_intervals(&self, node: &str, key: &PaymentKey) -> Vec<(u64, u64)> {
        self.with_node_scans(|scans| {
            scans
                .payments
                .get(key)
                .and_then(|nodes| nodes.nodes.get(node))
                .map(|record| record.scan.scanned.clone())
                .unwrap_or_default()
        })
    }

    /// How many payments have a record of a node (tests).
    #[cfg(test)]
    pub(crate) fn node_remembered_payments(&self) -> usize { self.with_node_scans(|scans| scans.payments.len()) }

    fn with_refusing<R>(&self, f: impl FnOnce(&mut HashMap<String, RefusingNode>) -> R) -> R {
        let mut refusing = self.0.refusing.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut refusing)
    }

    /// The clock the skip of a refusing node reads, in UNIX seconds.
    fn skip_clock_s(&self) -> u64 {
        (now_ms() / 1000).saturating_add(self.0.skip_clock_ahead_s.load(AtomicOrdering::SeqCst))
    }

    /// Moves the clock of the skip forward by `seconds` (tests).
    #[cfg(test)]
    pub(crate) fn advance_skip_clock(&self, seconds: u64) {
        self.0.skip_clock_ahead_s.fetch_add(seconds, AtomicOrdering::SeqCst);
    }

    /// What a direct log read of `node` does first. A read that gets [`DirectRead::Try`] holds the node's try until
    /// it reports the outcome or calls [`Self::end_try`].
    fn begin_direct_read(&self, node: &str) -> DirectRead {
        let now = self.skip_clock_s();
        self.with_refusing(|refusing| match refusing.get_mut(node) {
            Some(RefusingNode { trying: true, .. }) => DirectRead::Skip,
            Some(RefusingNode {
                refused_at: Some(refused_at),
                trying,
            }) => {
                if now.saturating_sub(*refused_at) < SINGLE_BLOCK_SKIP_S {
                    DirectRead::Skip
                } else {
                    *trying = true;
                    DirectRead::Try
                }
            },
            _ => DirectRead::Ask,
        })
    }

    /// Remembers that `node` refused a single block now: its direct log reads are skipped from this time on.
    /// `true` when it is the node's first such refusal of the session.
    fn note_single_block_refusal(&self, node: &str) -> bool {
        let now = self.skip_clock_s();
        self.with_refusing(|refusing| {
            let refused = RefusingNode {
                refused_at: Some(now),
                trying: false,
            };
            refusing.insert(node.to_owned(), refused).is_none()
        })
    }

    /// `node` answered the try that follows a skip: it is no longer skipped.
    fn note_try_answered(&self, node: &str) {
        self.with_refusing(|refusing| {
            if let Some(refused) = refusing.get_mut(node) {
                refused.refused_at = None;
                refused.trying = false;
            }
        });
    }

    /// Ends the try of `node`; whether the node is skipped does not change.
    fn end_try(&self, node: &str) {
        self.with_refusing(|refusing| {
            if let Some(refused) = refusing.get_mut(node) {
                refused.trying = false;
            }
        });
    }

    /// Whether the direct log reads of `node` are skipped or wait for a try (tests).
    #[cfg(test)]
    fn is_refusing(&self, node: &str) -> bool {
        self.with_refusing(|refusing| refusing.get(node).is_some_and(|refused| refused.refused_at.is_some()))
    }

    fn with_next_sizes<R>(&self, f: impl FnOnce(&mut HashMap<String, SmallerTry>) -> R) -> R {
        let mut sizes = self
            .0
            .next_sizes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut sizes)
    }

    fn with_node_windows<R>(&self, f: impl FnOnce(&mut HashMap<String, u64>) -> R) -> R {
        let mut windows = self
            .0
            .node_windows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut windows)
    }

    /// The window of `node`, a node that is asked on its own, while the window of the coin is `w` (CRD ch.17, status
    /// note of 2026-12-14 after R17.8.2, items 1, 2 and 4): the window the node has, read as at most `w`, or `w`
    /// when the node has none.
    pub(crate) fn node_window(&self, node: &str, w: u64) -> u64 {
        self.with_node_windows(|windows| windows.get(node).map_or(w, |own| (*own).min(w)))
    }

    /// `node` answered a request of `accepted` blocks after its refusal of a larger range, while the window of the
    /// coin is `w`. `accepted` becomes the window of the node when it is below the window the node has, or below `w`
    /// when the node has none (the same status note, items 1 to 3); so the window of a node only becomes smaller,
    /// and it is never below 1. The answer is `None` when the window stays as it is, else the window that was in
    /// force for the node and whether this is the first reduction of the node's window in the session.
    fn lower_node_window(&self, node: &str, accepted: u64, w: u64) -> Option<(u64, bool)> {
        let accepted = accepted.max(1);
        self.with_node_windows(|windows| {
            let own = windows.get(node).copied();
            let in_force = own.map_or(w, |own| own.min(w));
            if accepted >= in_force {
                return None;
            }
            windows.insert(node.to_owned(), accepted);
            Some((in_force, own.is_none()))
        })
    }

    /// The block count the next request of a direct read of `node` asks at most, when the node has a next size
    /// below `window`, the window of the node (CRD ch.17, status note of 2026-12-14 after R17.8.2, item 3). A next
    /// size at or above `window` is removed: the read asks the window of the node.
    fn next_size(&self, node: &str, window: u64) -> Option<u64> {
        self.with_next_sizes(|sizes| match sizes.get(node) {
            Some(next) if next.blocks < window => Some(next.blocks),
            Some(_) => {
                sizes.remove(node);
                None
            },
            None => None,
        })
    }

    /// `node` refused a range of more than one block, and `next` is the size that refusal gives. The next size of
    /// the node only becomes smaller: when the node has a next size already, the smaller block count of the two is
    /// kept, with the answer text that belongs to it. So the refusal of an older request that was still open does
    /// not raise the next size that a later refusal has set.
    fn set_next_size(&self, node: &str, next: SmallerTry) {
        self.with_next_sizes(|sizes| match sizes.get_mut(node) {
            Some(kept) if kept.blocks <= next.blocks => {},
            Some(kept) => *kept = next,
            None => {
                sizes.insert(node.to_owned(), next);
            },
        });
    }

    /// `node` answered a request of `covered` blocks. When the node has a next size and the request covered at
    /// least that many blocks, the next size is removed and the answer text of its refusal is returned: the size
    /// that was answered is to be accepted. A request that covered fewer blocks leaves the next size as it is.
    fn take_answered_next_size(&self, node: &str, covered: u64) -> Option<String> {
        self.with_next_sizes(|sizes| match sizes.get(node) {
            Some(next) if covered >= next.blocks => sizes.remove(node).map(|next| next.answer),
            _ => None,
        })
    }

    /// Removes the next size of `node`.
    fn forget_next_size(&self, node: &str) { self.with_next_sizes(|sizes| sizes.remove(node)); }

    /// The next size of `node`, when it has one (tests).
    #[cfg(test)]
    fn next_size_of(&self, node: &str) -> Option<u64> {
        self.with_next_sizes(|sizes| sizes.get(node).map(|next| next.blocks))
    }
}

/// A node's refusal of a range's size (R17.8.2).
#[derive(Debug, PartialEq)]
pub(crate) struct RangeRefusal {
    /// The block count the message names, if it names one.
    pub(crate) named_blocks: Option<u64>,
}

/// Classifies a JSON-RPC error as a refusal of the range's size, or `None` when it is an ordinary failure. An
/// error refuses the size when its code is -32005, or when its message names a block range or a limit. A bare
/// -32602 without such a phrase is not a refusal.
pub(crate) fn range_refusal(code: i64, message: &str) -> Option<RangeRefusal> {
    let lower = without_node_suffix(message).to_lowercase();
    let refuses = code == LIMIT_EXCEEDED_CODE || REFUSAL_PHRASES.iter().any(|phrase| lower.contains(phrase));
    refuses.then(|| RangeRefusal {
        named_blocks: named_block_count(&lower),
    })
}

/// The transport renders the node an error came from as a trailing ` (node <host>)`; the host is the node's, not
/// part of its answer, and must not take part in the classification.
fn without_node_suffix(message: &str) -> &str {
    match message.rfind(" (node ") {
        Some(at) if message.ends_with(')') => &message[..at],
        _ => message,
    }
}

/// The count of blocks a lower-cased message names: a number directly followed by a word that starts with
/// "block" ("limited to 100 blocks", "up to a 2k block range", "10,000 blocks"). A number that counts something
/// else ("more than 10000 results") is not a block count.
fn named_block_count(lower: &str) -> Option<u64> {
    let words: Vec<&str> = lower.split_whitespace().collect();
    words
        .windows(2)
        .filter(|pair| pair[1].starts_with("block"))
        .find_map(|pair| parse_count(pair[0]))
        .filter(|count| *count >= 1)
}

fn parse_count(word: &str) -> Option<u64> {
    let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    let (digits, multiplier) = match word.strip_suffix('k') {
        Some(digits) => (digits, 1000),
        None => (word, 1),
    };
    let digits: String = digits.chars().filter(|c| *c != ',').collect();
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()?.checked_mul(multiplier)
}

impl EthCoinImpl {
    /// The current window `W`: the coin's `logs_block_range` until a smaller range is answered on the failover path
    /// after a refusal, then the reduced value; never above `logs_block_range`, never below 1.
    pub(crate) fn logs_window(&self) -> u64 { effective_window(&self.logs_window, self.logs_block_range) }

    /// The window of the node that the coin's window state knows as `node` when the node is asked on its own (CRD
    /// ch.17, status note of 2026-12-14 after R17.8.2, items 1, 2 and 5): the smallest block count the node answered
    /// after a refusal of a larger range, read as at most `W`; `W` for a node that has no window of its own.
    pub(crate) fn node_logs_window(&self, node: &str) -> u64 { self.logs_window.node_window(node, self.logs_window()) }

    /// The last block of the window that starts at `from` and is cut off at `tip`: `from + W - 1`, or `tip` when
    /// that is lower.
    pub(crate) fn log_window_end(&self, from: u64, tip: u64) -> u64 {
        tip.min(from.saturating_add(self.logs_window() - 1))
    }

    /// An owned handle that runs bounded `eth_getLogs` queries of this coin over its failover provider.
    pub(crate) fn logs_querier(&self) -> LogsQuerier {
        LogsQuerier::failover(
            self.alloy_provider(),
            self.logs_window.clone(),
            self.logs_block_range,
            self.ticker.clone(),
        )
    }

    /// Like [`Self::logs_querier`] over `provider`, the provider of one node addressed on its own: its queries
    /// ask at most the window of that node, which is at most the coin's window `W`, and never change `W` (CRD
    /// ch.17, status note of 2026-12-14 after R17.8.2, items 1 and 4); a node that refused a single block is skipped
    /// as the coin's window state remembers it, and the node's window and its next size after a refusal of a larger
    /// range are kept there.
    pub(crate) fn logs_querier_on(&self, provider: KdfProvider) -> LogsQuerier {
        LogsQuerier::direct(
            provider,
            self.logs_window.clone(),
            self.logs_block_range,
            self.ticker.clone(),
        )
    }
}

fn effective_window(window: &LogsWindow, cap: u64) -> u64 {
    let cap = cap.max(1);
    match window.0.reduced_to.load(AtomicOrdering::SeqCst) {
        0 => cap,
        reduced => reduced.min(cap).max(1),
    }
}

/// Everything a bounded `eth_getLogs` query needs, owned, so that the query future does not borrow the coin.
pub(crate) struct LogsQuerier {
    provider: KdfProvider,
    window: LogsWindow,
    cap: u64,
    ticker: String,
    /// The name of the node in the window state's memory of refusing nodes, for a querier over the provider of one
    /// node addressed on its own; `None` on the failover path, which keeps no such memory.
    node: Option<String>,
}

/// The size a query tries after a refusal, until a request is answered. On the failover path it lives in one
/// query; for a node that is asked on its own it is the node's next size in the window state, which outlives the
/// query.
#[derive(Debug)]
struct SmallerTry {
    /// The largest block count of the next request.
    blocks: u64,
    /// The refusal as the transport rendered it; it names the node by host only.
    answer: String,
}

/// The DEBUG line of a refusal of more than one block by the node of `provider`, which is asked on its own:
/// `[<ticker>] <host> (node <i> of <n>) refused eth_getLogs for <covered> blocks; its next request of a log read
/// asks for <next> blocks: <answer>`. `answer` is the refusal without the node's name. `None` when the provider
/// has no node to name.
fn next_size_line(provider: &KdfProvider, covered: u64, next: u64, answer: &str) -> Option<String> {
    let after = format!(
        " refused eth_getLogs for {} blocks; its next request of a log read asks for {} blocks: {}",
        covered, next, answer
    );
    direct_node_line(provider, "", &after)
}

/// The WARN line of the first time in a session that the window of the node of `provider`, which is asked on its
/// own, is reduced (CRD ch.17, status note of 2026-12-14 after R17.8.2, item 6):
/// `[<ticker>] <host> (node <i> of <n>) refused an eth_getLogs block range; its window is now <window> blocks:
/// <answer>`. `answer` is the refusal without the node's name. `None` when the provider has no node to name.
fn first_node_window_line(provider: &KdfProvider, window: u64, answer: &str) -> Option<String> {
    let after = format!(
        " refused an eth_getLogs block range; its window is now {} blocks: {}",
        window, answer
    );
    direct_node_line(provider, "", &after)
}

/// The INFO line of every later reduction of the window of the node of `provider` (the same item):
/// `[<ticker>] <host> (node <i> of <n>) refused an eth_getLogs block range again; its window is now <window> blocks
/// (was <was>): <answer>`.
fn later_node_window_line(provider: &KdfProvider, window: u64, was: u64, answer: &str) -> Option<String> {
    let after = format!(
        " refused an eth_getLogs block range again; its window is now {} blocks (was {}): {}",
        window, was, answer
    );
    direct_node_line(provider, "", &after)
}

/// The WARN line of a JSON-RPC error that is no refusal of the range, which the node of `provider`, asked on its
/// own, answered to a request that follows a refusal of that node:
/// `[<ticker>] EVM RPC <host> (node <i> of <n>) answered eth_getLogs with error <code>: <message>`, the text the
/// transport writes for the same answer (CRD ch.35 R35.1.15). `message` is the message of the answer without the
/// node's name. `None` when the provider has no node to name.
fn other_error_line(provider: &KdfProvider, code: i64, message: &str) -> Option<String> {
    let after = format!(" answered eth_getLogs with error {}: {}", code, message);
    direct_node_line(provider, "EVM RPC ", &after)
}

/// The WARN line of the first time in a session that the node of `provider` refuses a single block:
/// `[<ticker>] <host> (node <i> of <n>) refuses eth_getLogs ...: <answer>`. `None` when the provider has no node
/// to name.
fn first_skip_line(provider: &KdfProvider, answer: &str) -> Option<String> {
    let after = format!(
        " refuses eth_getLogs for a single block; its log reads are skipped for {} minutes at a time and tried again \
         after each: {}",
        SINGLE_BLOCK_SKIP_S / 60,
        answer
    );
    direct_node_line(provider, "", &after)
}

/// The DEBUG line of every later time the node of `provider` refuses a single block.
fn repeated_skip_line(provider: &KdfProvider, answer: &str) -> Option<String> {
    let after = format!(
        " refuses eth_getLogs for a single block again; its log reads are skipped for another {} minutes: {}",
        SINGLE_BLOCK_SKIP_S / 60,
        answer
    );
    direct_node_line(provider, "", &after)
}

/// A provider over the node of `provider`, which is asked on its own, for the requests of a log read that follow a
/// refusal of that node: the same node and the same bound, and its transport writes the line of a JSON-RPC error
/// of the node (CRD ch.35 R35.1.15) at DEBUG instead of WARN, with the same text. The failures that transport
/// notes are not read. When such an error is no refusal of the range, the read writes the line at WARN itself
/// ([`other_error_line`]). `provider` itself when it is not backed by the transport of the EVM nodes.
fn provider_of_later_requests(provider: &KdfProvider) -> KdfProvider {
    provider_with_failures_noted(provider).map_or_else(|| provider.clone(), |(later, _)| later)
}

/// The INFO line of a skipped node of `provider` that answered its try.
fn serves_again_line(provider: &KdfProvider) -> Option<String> {
    direct_node_line(
        provider,
        "",
        " answered eth_getLogs for a single block; its log reads are no longer skipped",
    )
}

impl LogsQuerier {
    /// A querier over the coin's failover provider.
    fn failover(provider: KdfProvider, window: LogsWindow, cap: u64, ticker: String) -> LogsQuerier {
        LogsQuerier {
            provider,
            window,
            cap,
            ticker,
            node: None,
        }
    }

    /// A querier over the provider of one node addressed on its own. The node is remembered under the name the
    /// transport gives it (the ticker of the node list, the host and the list position), which a token and its
    /// platform have in common.
    fn direct(provider: KdfProvider, window: LogsWindow, cap: u64, ticker: String) -> LogsQuerier {
        let node = direct_node_line(&provider, "", "");
        LogsQuerier {
            provider,
            window,
            cap,
            ticker,
            node,
        }
    }

    /// The logs of `address` whose first topic is `topic`, from block `from` to block `to`, both inclusive
    /// (R17.8.1). The range is searched as consecutive windows of at most `W` blocks; a querier over one node's
    /// provider asks at most the window of that node, which is at most `W` (CRD ch.17, status note of 2026-12-14
    /// after R17.8.2, item 1).
    ///
    /// A window that a node refuses for its size is tried again at once with a smaller range: at most the block
    /// count the refusal names when that is below the refused range, else at most half of the refused range. On
    /// the failover path the size that is answered becomes `W` when it is below `W` (R17.8.2). Any other failure
    /// is returned.
    ///
    /// A querier over one node's provider never changes `W` (the same status note, item 4). It keeps that smaller
    /// size in the coin's window state, as the node's next size, from the moment the refusal is seen, so the
    /// descent goes on in the next read when this one is dropped before a smaller request is answered (the caller
    /// bounds the read as a whole), and the size that is answered becomes the window of the node (items 1 to 3):
    ///
    /// - while the node has a next size below its window, a request asks at most that size; a next size at or above
    ///   the window of the node is removed, and the request asks that window;
    /// - a refusal of more than one block makes the smaller size the node's next size, unless the node has a next
    ///   size at or below it already: the next size only becomes smaller;
    /// - an answered request that covered at least the next size makes its block count the window of the node when
    ///   it is below the window the node has, or below `W` when the node has none, and removes the next size; an
    ///   answered request that covered fewer blocks, because the rest of the range was shorter, changes neither;
    /// - a refusal of one block removes the next size.
    ///
    /// The next size has no time limit, and the window of a node holds for the coin session. A querier over the
    /// failover provider keeps the smaller size for this call only.
    ///
    /// The transport's line of a node that answered with a JSON-RPC error (CRD ch.35 R35.1.15) is written at WARN
    /// for a request of a querier over one node's provider that is sent while the node has no next size: the first
    /// refused request of a descent. For a request that is sent while the node has a next size, and for the request
    /// of one block that follows a skip, the line is written at DEBUG with the same text. When such a request is
    /// answered with a JSON-RPC error that is no refusal of the range, the read writes one WARN line with that text
    /// before it returns the error; the node's next size and its skip stay as they are. Every request of a
    /// querier over the failover provider keeps the WARN line.
    ///
    /// # Errors
    ///
    /// A request failed, or a request of one block was refused; the text then carries
    /// [`SINGLE_BLOCK_REFUSED`] and `W` is unchanged. A querier over one node's provider remembers that refusal:
    /// for [`SINGLE_BLOCK_SKIP_S`] its reads fail with that text without a request, and the first read after that
    /// time asks the node for one block before it searches the rest of its range.
    pub(crate) async fn get_logs(self, topic: H256, address: Address, from: u64, to: u64) -> Result<Vec<Log>, String> {
        use crate::eth::alloy_compat::assert_send_future;
        use alloy::providers::Provider;

        let mut skip_try = match &self.node {
            Some(node) => match self.window.begin_direct_read(node) {
                DirectRead::Ask => None,
                DirectRead::Skip => return Err(ERRL!("{}", SINGLE_BLOCK_REFUSED)),
                DirectRead::Try => Some(SkipTry {
                    window: self.window.clone(),
                    node: node.clone(),
                }),
            },
            None => None,
        };
        if !self.window.0.announced.swap(true, AtomicOrdering::SeqCst) {
            info!(
                "[{}] eth_getLogs window is {} blocks",
                self.ticker,
                effective_window(&self.window, self.cap)
            );
        }
        let mut logs = Vec::new();
        let mut start = from;
        // The descent of the failover path, which lives in this query. A node that is asked on its own keeps its
        // descent in the window state instead.
        let mut smaller: Option<SmallerTry> = None;
        // The provider of the requests of a direct read that follow a refusal, made when the first of them is sent.
        let mut later_requests: Option<KdfProvider> = None;
        while start <= to {
            let window = effective_window(&self.window, self.cap);
            // `follows_refusal`: the request of a direct read is sent while its node has a next size, or it is the
            // try that follows a skip.
            let (size, follows_refusal) = match (&skip_try, &self.node, &smaller) {
                // The try that follows a skip asks for the first block of the range only.
                (Some(_), _, _) => (1, true),
                // A direct read asks at most the window of its node, and starts from the next size the node has when
                // that is below it.
                (None, Some(node), _) => {
                    let of_node = self.window.node_window(node, window);
                    match self.window.next_size(node, of_node) {
                        Some(next) => (next, true),
                        None => (of_node, false),
                    }
                },
                (None, None, Some(smaller)) => (smaller.blocks.min(window), false),
                (None, None, None) => (window, false),
            };
            let provider = if follows_refusal {
                &*later_requests.get_or_insert_with(|| provider_of_later_requests(&self.provider))
            } else {
                &self.provider
            };
            let end = to.min(start.saturating_add(size - 1));
            // How many blocks the request covers.
            let covered = end - start + 1;
            let filter = FilterBuilder::default()
                .topics(Some(vec![topic]), None, None, None)
                .from_block(BlockNumber::Number(start))
                .to_block(BlockNumber::Number(end))
                .address(vec![address])
                .build();
            match assert_send_future(provider.client().request::<_, Vec<Log>>("eth_getLogs", (filter,))).await {
                Ok(mut chunk) => {
                    logs.append(&mut chunk);
                    if let Some(answered) = skip_try.take() {
                        self.serves_again(&answered.node);
                    } else if let Some(node) = &self.node {
                        // A request that covered fewer blocks than the node's next size, because the rest of the
                        // range was shorter, accepts nothing and leaves the next size. The size that is accepted
                        // becomes the window of the node, not `W`.
                        if let Some(answer) = self.window.take_answered_next_size(node, covered) {
                            self.accept_for_node(node, covered, &answer);
                        }
                    } else if let Some(smaller) = smaller.take() {
                        self.accept(covered, &smaller.answer);
                    }
                    match end.checked_add(1) {
                        Some(next) => start = next,
                        None => break,
                    }
                },
                Err(e) => {
                    let refusal = match &e {
                        RpcError::ErrorResp(payload) => {
                            range_refusal(payload.code, &payload.message).map(|refusal| (refusal, payload))
                        },
                        _ => None,
                    };
                    let Some((refusal, payload)) = refusal else {
                        // The transport of the requests that follow a refusal wrote its line of this answer at
                        // DEBUG, and no line of a refusal follows: the read writes the line at WARN.
                        if let (true, RpcError::ErrorResp(payload)) = (follows_refusal, &e) {
                            let message = without_node_suffix(&payload.message);
                            if let Some(line) = other_error_line(&self.provider, payload.code, message) {
                                warn!("{}", line);
                            }
                        }
                        return Err(ERRL!("{}", e));
                    };
                    if covered <= 1 {
                        // A refusal of one block is not about the size: `W` stays, and the failure is returned.
                        if let Some(node) = &self.node {
                            self.window.forget_next_size(node);
                            let answer = format!("error {}: {}", payload.code, without_node_suffix(&payload.message));
                            self.skip_node(node, &answer);
                        }
                        return Err(ERRL!("{}: {}", SINGLE_BLOCK_REFUSED, e));
                    }
                    let blocks = match refusal.named_blocks {
                        Some(named) if named < covered => named,
                        _ => covered / 2,
                    };
                    let next = SmallerTry {
                        blocks,
                        answer: format!("error {}: {}", payload.code, payload.message),
                    };
                    match &self.node {
                        // Written before the next request is sent: a read that is dropped after this refusal
                        // leaves the next size to the read that follows.
                        Some(node) => {
                            self.window.set_next_size(node, next);
                            let answer = format!("error {}: {}", payload.code, without_node_suffix(&payload.message));
                            if let Some(line) = next_size_line(&self.provider, covered, blocks, &answer) {
                                debug!("{}", line);
                            }
                        },
                        None => smaller = Some(next),
                    }
                },
            }
        }
        Ok(logs)
    }

    /// Makes `accepted`, the block count of a request that `node`, the node of this querier, answered after its
    /// refusal of a larger range, the window of that node when it is below the window the node has, or below `W`
    /// when the node has none (CRD ch.17, status note of 2026-12-14 after R17.8.2, items 1 to 3). `W` stays as it
    /// is, and no line about `W` is written. The reduction is logged at WARN the first time in the session and at
    /// INFO afterwards (item 6). `answer` is that refusal as the transport rendered it.
    fn accept_for_node(&self, node: &str, accepted: u64, answer: &str) {
        let w = effective_window(&self.window, self.cap);
        let Some((was, first)) = self.window.lower_node_window(node, accepted, w) else {
            return;
        };
        // The line names the node in front, so the refusal comes without the node's name.
        let answer = without_node_suffix(answer);
        if first {
            if let Some(line) = first_node_window_line(&self.provider, accepted, answer) {
                warn!("{}", line);
            }
        } else if let Some(line) = later_node_window_line(&self.provider, accepted, was, answer) {
            info!("{}", line);
        }
    }

    /// Makes `accepted`, the block count of a request that was answered on the failover path after a refusal of a
    /// larger range, the window `W` when it is below `W` (R17.8.2). Only a querier over the failover provider calls
    /// it (CRD ch.17, status note of 2026-12-14 after R17.8.2, item 4), so the INFO and WARN lines about `W` are
    /// written for a change of `W` only (item 6). `answer` is that refusal as the transport rendered it; it names
    /// the node by host only.
    fn accept(&self, accepted: u64, answer: &str) {
        let cap = self.cap.max(1);
        let in_force = |raw: u64| match raw {
            0 => cap,
            reduced => reduced.min(cap).max(1),
        };
        let lowered = self
            .window
            .0
            .reduced_to
            .fetch_update(AtomicOrdering::SeqCst, AtomicOrdering::SeqCst, |raw| {
                (accepted < in_force(raw)).then_some(accepted)
            });
        // `Err`: `W` is at this size or below it already, as another request has lowered it.
        let Ok(raw) = lowered else {
            return;
        };
        info!(
            "[{}] eth_getLogs window is {} blocks (was {}) after {}",
            self.ticker,
            accepted,
            in_force(raw),
            answer
        );
        if !self.window.0.warned.swap(true, AtomicOrdering::SeqCst) {
            warn!(
                "[{}] a node refused the eth_getLogs block range; the window is now {} blocks for this session: {}",
                self.ticker, accepted, answer
            );
        }
    }

    /// Remembers that `node`, the node of this querier, refused a single block, and writes the line of the skip:
    /// at WARN the first time in the session, at DEBUG afterwards. `answer` is the refusal without the node's name.
    fn skip_node(&self, node: &str, answer: &str) {
        if self.window.note_single_block_refusal(node) {
            if let Some(line) = first_skip_line(&self.provider, answer) {
                warn!("{}", line);
            }
        } else if let Some(line) = repeated_skip_line(&self.provider, answer) {
            debug!("{}", line);
        }
    }

    /// `node`, the node of this querier, answered the try that follows a skip: it is no longer skipped, and it
    /// has no next size.
    fn serves_again(&self, node: &str) {
        self.window.note_try_answered(node);
        self.window.forget_next_size(node);
        if let Some(line) = serves_again_line(&self.provider) {
            info!("{}", line);
        }
    }
}

/// Why one poll of the spend wait did not produce the spend.
enum PollError {
    /// The poll failed or found nothing usable; the wait goes on to its deadline check.
    Retry(String),
    /// The wait cannot go on.
    Fatal(crate::TransactionErr),
}

/// What the spend wait remembers between its polls.
struct SpendWait {
    /// The first block that has not been searched yet.
    cursor: u64,
    /// Where the cursor starts: the receipt's block once it is known, else the search's start block. The cursor
    /// goes back here at most once per `LogsWindow::cursor_reset_every_ms`.
    start: u64,
    /// When (UNIX milliseconds) the cursor last went back to its start, or the wait began.
    last_reset_ms: u64,
    /// Whether the payment's receipt has been read; the cursor then starts at the receipt's block.
    receipt_read: bool,
    /// The transaction a window returned as the spend, while it is being fetched.
    found: Option<H256>,
    /// Whether the contract-state WARN has been logged for this wait.
    spent_warned: bool,
}

impl EthCoin {
    /// Waits until the V1 payment `payment_tx` (swap id `id`) is spent, or `wait_until` (UNIX seconds) passes
    /// (CRD ch.17 R17.8.3). Every `poll_every` seconds it searches the logs forward from a cursor, in windows of
    /// at most `W` blocks; the cursor starts at the block of the payment's receipt when that is known, else at
    /// `from_block`, and moves past every window scanned without error, except for the newest `REORG_MARGIN_BLOCKS`
    /// blocks of the poll, which the next poll scans again. The deadline is checked after every
    /// poll, whether or not its queries failed.
    pub(crate) async fn wait_for_payment_spend(
        &self,
        payment_tx: &SignedEthTx,
        id: &[u8],
        swap_contract_address: Address,
        wait_until: u64,
        from_block: u64,
        poll_every: f64,
    ) -> Result<TransactionEnum, crate::TransactionErr> {
        // CRD ch.51 §51.6G R100: under an adopted swap-evidence policy the spend is read from single nodes.
        if let Some(policy) = self.agreed_swap_reads() {
            return self
                .wait_for_agreed_payment_spend(
                    &policy,
                    payment_tx,
                    id,
                    swap_contract_address,
                    wait_until,
                    from_block,
                    poll_every,
                )
                .await;
        }
        let mut wait = SpendWait {
            cursor: from_block,
            start: from_block,
            last_reset_ms: now_ms(),
            receipt_read: false,
            found: None,
            spent_warned: false,
        };
        loop {
            match self
                .poll_payment_spend(&mut wait, payment_tx, id, swap_contract_address, wait_until)
                .await
            {
                Ok(Some(spend)) => return Ok(spend),
                Ok(None) => (),
                Err(PollError::Fatal(e)) => return Err(e),
                Err(PollError::Retry(e)) => {
                    log!("Error " (e) " waiting for the spend of the " (self.ticker()) " payment " [payment_tx.tx_hash()])
                },
            }

            if now_ms() / 1000 > wait_until {
                // A spend that a window returned but whose transaction could not be fetched is named, so the log
                // shows that the secret was on the chain.
                let known_spend = match wait.found {
                    Some(spend_hash) => format!("(spend {:02x} found but not fetched)", spend_hash),
                    None => String::new(),
                };
                return TX_PLAIN_ERR!(
                    "Waited too long until {} for transaction {:?} to be spent {}",
                    wait_until,
                    payment_tx,
                    known_spend,
                );
            }
            Timer::sleep(poll_every).await;
        }
    }

    /// The block of the receipt of `payment_tx`, or `None` when the node does not know it yet or the read failed
    /// (the caller then falls back to its own start block).
    pub(crate) async fn payment_receipt_block(&self, payment_tx: &SignedEthTx) -> Option<u64> {
        use crate::eth::alloy_compat::assert_send_future;
        use alloy::providers::Provider;

        let provider = self.alloy_provider();
        let payment_hash = alloy::primitives::B256::from_slice(&payment_tx.tx_hash().0);
        match assert_send_future(provider.get_transaction_receipt(payment_hash)).await {
            Ok(receipt) => receipt.and_then(|receipt| receipt.block_number),
            Err(e) => {
                debug!("[{}] couldn't read the payment's receipt: {}", self.ticker(), e);
                None
            },
        }
    }

    async fn poll_payment_spend(
        &self,
        wait: &mut SpendWait,
        payment_tx: &SignedEthTx,
        id: &[u8],
        swap_contract_address: Address,
        wait_until: u64,
    ) -> Result<Option<TransactionEnum>, PollError> {
        if let Some(spend_hash) = wait.found {
            return self.fetch_spend_tx(spend_hash).await;
        }

        let scan = self
            .scan_for_spend(wait, payment_tx, id, swap_contract_address, wait_until)
            .await;
        if let Ok(Some(spend_hash)) = scan {
            wait.found = Some(spend_hash);
            return self.fetch_spend_tx(spend_hash).await;
        }

        // The contract's state is a signal only (it keeps no secret and no block), read on every poll.
        if !wait.spent_warned {
            let state = self
                .payment_status(swap_contract_address, Token::FixedBytes(id.to_vec()))
                .compat()
                .await;
            match state {
                Ok(state) if state == U256::from(PAYMENT_STATE_SPENT) => {
                    wait.spent_warned = true;
                    warn!(
                        "[{}] the swap contract reports the payment {:?} as spent, but no log window has returned the spend yet",
                        self.ticker(),
                        payment_tx.tx_hash()
                    );
                },
                Ok(_) => (),
                Err(e) => debug!("[{}] couldn't read the payment state: {}", self.ticker(), e),
            }
        }
        scan.map(|_| None).map_err(PollError::Retry)
    }

    /// Searches the windows from the cursor to the tip for the spend of payment `id`. The cursor moves past each
    /// window that was scanned without error, but never above `tip - REORG_MARGIN_BLOCKS + 1`, so the newest blocks
    /// are scanned again by the next poll. Returns the hash of the transaction that spent the payment. A poll
    /// that is far behind the tip scans many windows, so the deadline is checked before every window after the
    /// first; a spend found in a window still wins over the deadline, because it returns before the next check.
    async fn scan_for_spend(
        &self,
        wait: &mut SpendWait,
        payment_tx: &SignedEthTx,
        id: &[u8],
        swap_contract_address: Address,
        wait_until: u64,
    ) -> Result<Option<H256>, String> {
        use crate::eth::alloy_compat::assert_send_future;
        use alloy::providers::Provider;

        let tip = self.current_block().compat().await?;

        if !wait.receipt_read {
            // The spend cannot precede the payment: the search starts at the payment's block when it is known.
            let provider = self.alloy_provider();
            let payment_hash = alloy::primitives::B256::from_slice(&payment_tx.tx_hash().0);
            match assert_send_future(provider.get_transaction_receipt(payment_hash)).await {
                Ok(Some(receipt)) => {
                    if let Some(block) = receipt.block_number {
                        wait.cursor = wait.cursor.max(block);
                        wait.start = wait.start.max(block);
                        wait.receipt_read = true;
                    }
                },
                Ok(None) => (),
                Err(e) => debug!("[{}] couldn't read the payment's receipt: {}", self.ticker(), e),
            }
        }

        // The poll scans up to the tip, but the cursor it leaves behind stays `REORG_MARGIN_BLOCKS` short of it, and
        // never moves back.
        let cursor_cap = tip.saturating_sub(REORG_MARGIN_BLOCKS - 1);
        let mut next = wait.cursor;
        let mut scanned = 0usize;
        while next <= tip {
            if scanned > 0 && now_ms() / 1000 > wait_until {
                return ERR!("the deadline passed while scanning, the next block is {}", next);
            }
            scanned += 1;
            let to_block = self.log_window_end(next, tip);
            let events = assert_send_future(self.spend_events(swap_contract_address, next, to_block).compat()).await?;
            if let Some(event) = events.iter().find(|event| event.data.0.get(..32) == Some(id)) {
                return match event.transaction_hash {
                    Some(spend_hash) => Ok(Some(spend_hash)),
                    None => ERR!("The ReceiverSpent event of the payment has no tx_hash"),
                };
            }
            wait.cursor = wait.cursor.max(to_block.saturating_add(1).min(cursor_cap));
            if to_block >= tip {
                break;
            }
            next = to_block + 1;
        }
        // The poll reached the tip without the spend. A node that lagged behind the tip answers a window above its
        // head as empty, and the cursor has moved past that window; so at most once per
        // `cursor_reset_every_ms` the cursor goes back to its start and the next poll scans the range again.
        let now = now_ms();
        if now.saturating_sub(wait.last_reset_ms) >= self.logs_window.cursor_reset_every_ms() {
            wait.cursor = wait.start;
            wait.last_reset_ms = now;
        }
        Ok(None)
    }

    async fn fetch_spend_tx(&self, spend_hash: H256) -> Result<Option<TransactionEnum>, PollError> {
        // LP-17: alloy `Provider::get_transaction_by_hash` + `signed_tx_from_alloy_tx` round-trip replaces the
        // web3 `transaction(...)` + `signed_tx_from_web3_tx` pair. Same wire RPC method (`eth_getTransactionByHash`).
        use crate::eth::alloy_compat::assert_send_future;
        use alloy::providers::Provider;

        let provider = self.alloy_provider();
        let alloy_hash = alloy::primitives::B256::from_slice(&spend_hash.0);
        match assert_send_future(provider.get_transaction_by_hash(alloy_hash)).await {
            Ok(Some(transaction)) => match signed_tx_from_alloy_tx(transaction) {
                Ok(tx) => Ok(Some(TransactionEnum::from(tx))),
                Err(e) => Err(PollError::Fatal(crate::TransactionErr::Plain(format!(
                    "{}:{}] {:?}",
                    file!(),
                    line!(),
                    e
                )))),
            },
            Ok(None) => Err(PollError::Retry(format!("Tx {:?} not found yet", spend_hash))),
            Err(e) => Err(PollError::Retry(format!("Get tx {:?} error {}", spend_hash, e))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_32005_always_refuses_the_size() {
        assert_eq!(
            range_refusal(-32005, "anything at all"),
            Some(RangeRefusal { named_blocks: None })
        );
    }

    #[test]
    fn a_range_or_limit_phrase_refuses_the_size_under_any_code() {
        for message in [
            "block range too large",
            "Query exceeds the maximum",
            "query returned more than 10000 results",
            "request limit reached",
            "eth_getLogs is limited to a 10,000 block range",
        ] {
            assert!(range_refusal(-32602, message).is_some(), "{message}");
            assert!(range_refusal(-32000, message).is_some(), "{message}");
        }
    }

    #[test]
    fn a_bare_invalid_params_is_an_ordinary_failure() {
        assert_eq!(range_refusal(-32602, "invalid params"), None);
        assert_eq!(
            range_refusal(-32602, "invalid argument 0: hex string without 0x prefix"),
            None
        );
        assert_eq!(range_refusal(-32000, "header not found"), None);
    }

    #[test]
    fn the_block_count_a_message_names_is_read() {
        let named = |message: &str| range_refusal(-32602, message).unwrap().named_blocks;
        assert_eq!(named("eth_getLogs is limited to 100 blocks"), Some(100));
        assert_eq!(named("ranges over 10000 blocks are not supported"), Some(10_000));
        assert_eq!(named("you can make requests with up to a 2K block range"), Some(2000));
        assert_eq!(named("limited to 10,000 blocks."), Some(10_000));
        assert_eq!(named("block range too large"), None);
        // A number that counts something else is not a block count.
        assert_eq!(named("query returned more than 10000 results"), None);
    }

    fn test_key(id: u8) -> PaymentKey { (Address::zero(), vec![id; 32]) }

    #[test]
    fn scanned_intervals_merge_when_they_overlap_or_touch() {
        let mut scan = PaymentScan::default();
        scan.mark(100, 199);
        scan.mark(300, 399);
        assert_eq!(scan.scanned, [(100, 199), (300, 399)]);
        scan.mark(200, 299);
        assert_eq!(scan.scanned, [(100, 399)]);
        scan.mark(150, 160);
        scan.mark(0, 100);
        assert_eq!(scan.scanned, [(0, 399)]);
    }

    #[test]
    fn the_highest_unscanned_run_is_found_from_the_top() {
        let mut scan = PaymentScan::default();
        assert_eq!(scan.highest_unscanned(10, 50), Some((10, 50)));
        assert_eq!(scan.highest_unscanned(51, 50), None);
        scan.mark(20, 30);
        scan.mark(40, 45);
        assert_eq!(scan.highest_unscanned(10, 50), Some((46, 50)));
        assert_eq!(scan.highest_unscanned(10, 45), Some((31, 39)));
        assert_eq!(scan.highest_unscanned(10, 39), Some((31, 39)));
        assert_eq!(scan.highest_unscanned(10, 30), Some((10, 19)));
        assert_eq!(scan.highest_unscanned(10, 19), Some((10, 19)));
        assert_eq!(scan.highest_unscanned(25, 45), Some((31, 39)));
        assert_eq!(scan.highest_unscanned(25, 30), None);
        assert_eq!(scan.highest_unscanned(31, 39), Some((31, 39)));
        assert_eq!(scan.highest_unscanned(46, 50), Some((46, 50)));
        // A range below every scanned block is whole.
        assert_eq!(scan.highest_unscanned(0, 5), Some((0, 5)));
    }

    #[test]
    fn the_newest_blocks_are_never_recorded_as_scanned() {
        let window = LogsWindow::default();
        let key = test_key(1);
        // Everything up to the tip, but the newest `REORG_MARGIN_BLOCKS` blocks stay unrecorded.
        window.mark_scanned(&key, 0, 1_000, 1_000);
        assert_eq!(window.scanned_intervals(&key), [(0, 1_000 - REORG_MARGIN_BLOCKS)]);
        assert_eq!(
            window.highest_unscanned(&key, 0, 1_000),
            Some((1_000 - REORG_MARGIN_BLOCKS + 1, 1_000))
        );
        // A window inside the margin records nothing; neither does a tip below the margin.
        let other = test_key(2);
        window.mark_scanned(&other, 990, 1_000, 1_000);
        window.mark_scanned(&other, 0, 5, 5);
        assert_eq!(window.scanned_intervals(&other), []);
        assert_eq!(window.highest_unscanned(&other, 0, 5), Some((0, 5)));
    }

    #[test]
    fn forgetting_the_scanned_blocks_keeps_the_receipt_block() {
        let window = LogsWindow::default();
        let key = test_key(3);
        window.set_receipt_block(&key, 77);
        window.mark_scanned(&key, 0, 500, 1_000);
        assert_eq!(window.scanned_intervals(&key), [(0, 500)]);
        window.forget_scanned(&key);
        assert_eq!(window.scanned_intervals(&key), []);
        assert_eq!(window.receipt_block(&key), Some(77));
        assert_eq!(window.highest_unscanned(&key, 0, 1_000), Some((0, 1_000)));
        // An unknown payment is not an error.
        window.forget_scanned(&test_key(4));
    }

    #[test]
    fn the_memory_of_scanned_blocks_is_bounded() {
        let mut scan = PaymentScan::default();
        for i in 0..(SCANNED_INTERVALS_CAP as u64 + 10) {
            scan.mark(i * 1_000, i * 1_000 + 10 + i);
        }
        assert_eq!(scan.scanned.len(), SCANNED_INTERVALS_CAP);

        let window = LogsWindow::default();
        for id in 0..(SCANNED_PAYMENTS_CAP + 5) {
            let key = (Address::zero(), (id as u64).to_be_bytes().to_vec());
            window.set_receipt_block(&key, id as u64);
        }
        assert_eq!(window.remembered_payments(), SCANNED_PAYMENTS_CAP);
        // The least recently used payments went first.
        assert_eq!(
            window.receipt_block(&(Address::zero(), 0u64.to_be_bytes().to_vec())),
            None
        );
        let newest = SCANNED_PAYMENTS_CAP as u64 + 4;
        assert_eq!(
            window.receipt_block(&(Address::zero(), newest.to_be_bytes().to_vec())),
            Some(newest)
        );
    }

    #[test]
    fn the_node_name_the_transport_appends_takes_no_part_in_the_classification() {
        assert_eq!(
            range_refusal(-32602, "invalid params (node http://range-limit.example:8545)"),
            None
        );
        assert!(range_refusal(-32602, "block range too large (node http://a.example)").is_some());
    }

    /// The window after a refusal and the skip of a node that refuses a single block. Every node is played by the
    /// stub sender of the transport tests, so nothing reaches a network and the clock of the skip is moved by the
    /// test.
    mod refusing_nodes {
        use super::*;
        use crate::eth::alloy_compat::provider::provider_from_transport;
        use crate::eth::alloy_compat::transport::test_support::{captured_log_lines, error_body, install_log_capture,
                                                                result_body, stub_transport_of_nodes, Call, Reply};
        use crate::node_url::listed_nodes;
        use common::block_on;
        use futures::future::{join, poll_fn, select, Either};
        use serde_json::{json, Value as Json};
        use std::task::Poll;

        const A: &str = "http://a.example:8545";
        const B: &str = "http://b.example:8545";
        const C: &str = "http://c.example:8545";

        /// The coin's `logs_block_range`.
        const CAP: u64 = 1000;
        /// Every block whose number is a multiple of this carries one log.
        const LOG_EVERY: u64 = 97;
        /// A block count no request reaches: a node that accepts it answers every range.
        const ANY_RANGE: u64 = u64::MAX;
        /// Seconds a slow node takes for each of its answers.
        const SLOW_S: f64 = 0.005;

        /// What one stub node does with an `eth_getLogs` request.
        #[derive(Clone)]
        struct Script {
            /// The largest block count the node answers; 0 refuses every range, one block included.
            accepts: u64,
            /// The refusal of a larger range.
            code: i64,
            message: &'static str,
            /// Seconds the node takes to answer a range it accepts.
            answers_after: f64,
            /// Seconds the node takes to refuse a range.
            refuses_after: f64,
            /// The node never answers.
            hangs: bool,
            /// The exchange with the node fails.
            down: bool,
        }

        /// One `eth_getLogs` request a stub node saw.
        #[derive(Clone, Debug, PartialEq)]
        struct Asked {
            host: String,
            from: u64,
            to: u64,
            /// The coin's `W` when the request arrived.
            window: u64,
        }

        #[derive(Default)]
        struct World {
            scripts: Mutex<HashMap<String, Script>>,
            asked: Mutex<Vec<Asked>>,
            /// The place in `asked` from which on a request stays open: it gets no answer. `None`: every request is
            /// answered as its node's script says.
            stays_open_from: Mutex<Option<usize>>,
            /// The place in `asked` from which on a request is answered with this JSON-RPC error, as
            /// `(place, code, message)`, whatever its node's script says. `None`: no request is.
            other_error_from: Mutex<Option<(usize, i64, &'static str)>>,
        }

        /// The stub nodes of one coin: a provider of each node on its own, a failover provider over all of them,
        /// and the coin's window state.
        struct Nodes {
            ticker: String,
            /// The coin's `logs_block_range`.
            cap: u64,
            window: LogsWindow,
            direct: Vec<KdfProvider>,
            failover: KdfProvider,
            world: Arc<World>,
        }

        fn host_of(url: &str) -> String { url.parse::<http::Uri>().unwrap().host().unwrap().to_owned() }

        fn block_of(value: &Json) -> u64 {
            u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
        }

        fn log_in(block: u64) -> Json {
            json!({
                "address": format!("0x{}", "00".repeat(20)),
                "topics": [format!("0x{}", "11".repeat(32))],
                "data": "0x",
                "blockHash": format!("0x{}", "22".repeat(32)),
                "blockNumber": format!("{:#x}", block),
                "transactionHash": format!("0x{}", "33".repeat(32)),
                "transactionIndex": "0x0",
                "logIndex": "0x0",
                "removed": false,
            })
        }

        fn answer(world: &World, window: &LogsWindow, cap: u64, call: &Call) -> Reply {
            assert_eq!(call.method, "eth_getLogs", "only logs are asked");
            let filter = &call.request["params"][0];
            let (from, to) = (block_of(&filter["fromBlock"]), block_of(&filter["toBlock"]));
            let place = {
                let mut asked = world.asked.lock().unwrap();
                asked.push(Asked {
                    host: call.host.clone(),
                    from,
                    to,
                    window: effective_window(window, cap),
                });
                asked.len() - 1
            };
            let script = match world.scripts.lock().unwrap().get(&call.host) {
                Some(script) => script.clone(),
                None => panic!("a node without a script was asked"),
            };
            if world.stays_open_from.lock().unwrap().is_some_and(|open| place >= open) {
                return Reply::Hang;
            }
            if let Some((_, code, message)) = world.other_error_from.lock().unwrap().filter(|error| place >= error.0) {
                return Reply::Body(error_body(&call.request, code, message));
            }
            if script.down {
                return Reply::Fail("connection refused".to_owned());
            }
            if script.hangs {
                return Reply::Hang;
            }
            if to - from + 1 > script.accepts {
                let body = error_body(&call.request, script.code, script.message);
                return if script.refuses_after > 0. {
                    Reply::BodyAfter(script.refuses_after, body)
                } else {
                    Reply::Body(body)
                };
            }
            let logs: Vec<Json> = (from..=to).filter(|block| block % LOG_EVERY == 0).map(log_in).collect();
            let body = result_body(&call.request, &Json::Array(logs).to_string());
            if script.answers_after > 0. {
                Reply::BodyAfter(script.answers_after, body)
            } else {
                Reply::Body(body)
            }
        }

        /// A coin whose node list is `urls` under `ticker`, with the `logs_block_range` [`CAP`]. Every node answers
        /// every range at once.
        fn nodes(ticker: &str, urls: &[&str]) -> Nodes { nodes_with_range(ticker, urls, CAP) }

        /// [`nodes`] for a coin whose `logs_block_range` is `cap`.
        fn nodes_with_range(ticker: &str, urls: &[&str], cap: u64) -> Nodes {
            let world = Arc::new(World::default());
            let window = LogsWindow::default();
            for url in urls {
                world.scripts.lock().unwrap().insert(host_of(url), Script {
                    accepts: ANY_RANGE,
                    code: LIMIT_EXCEEDED_CODE,
                    message: "limit exceeded",
                    answers_after: 0.,
                    refuses_after: 0.,
                    hangs: false,
                    down: false,
                });
            }
            let provider_over = |listed: Vec<crate::node_url::ListedNode>| {
                let (world, window) = (world.clone(), window.clone());
                let (transport, _) =
                    stub_transport_of_nodes(listed, 10., vec![], move |call| answer(&world, &window, cap, call));
                provider_from_transport(transport)
            };
            let listed = listed_nodes(ticker, urls.iter().map(|url| (*url).to_owned()).collect());
            let direct = listed.iter().map(|node| provider_over(vec![node.clone()])).collect();
            let failover = provider_over(listed);
            Nodes {
                ticker: ticker.to_owned(),
                cap,
                window,
                direct,
                failover,
                world,
            }
        }

        impl Nodes {
            fn set(&self, url: &str, change: impl FnOnce(&mut Script)) {
                let mut scripts = self.world.scripts.lock().unwrap();
                change(scripts.get_mut(&host_of(url)).expect("a node of the test"));
            }

            /// From the request that is the `place`-th the nodes see (0-based) on, every request is answered with
            /// the JSON-RPC error `code` and `message`.
            fn answer_with_error_from(&self, place: usize, code: i64, message: &'static str) {
                *self.world.other_error_from.lock().unwrap() = Some((place, code, message));
            }

            /// A querier over node `index` (0-based) on its own, as `ticker` asks it.
            fn querier_of(&self, ticker: &str, index: usize) -> LogsQuerier {
                LogsQuerier::direct(
                    self.direct[index].clone(),
                    self.window.clone(),
                    self.cap,
                    ticker.to_owned(),
                )
            }

            fn querier_on(&self, index: usize) -> LogsQuerier { self.querier_of(&self.ticker, index) }

            /// A direct log read of node `index` over the blocks `from` to `to`.
            fn read_on(&self, index: usize, from: u64, to: u64) -> Result<Vec<Log>, String> {
                block_on(self.querier_on(index).get_logs(H256::zero(), Address::zero(), from, to))
            }

            /// A log read over the failover provider.
            fn read(&self, from: u64, to: u64) -> Result<Vec<Log>, String> {
                let querier = LogsQuerier::failover(
                    self.failover.clone(),
                    self.window.clone(),
                    self.cap,
                    self.ticker.clone(),
                );
                block_on(querier.get_logs(H256::zero(), Address::zero(), from, to))
            }

            /// Every answer of node `url` takes [`SLOW_S`], a refusal included.
            fn slow(&self, url: &str) {
                self.set(url, |node| {
                    node.answers_after = SLOW_S;
                    node.refuses_after = SLOW_S;
                });
            }

            /// A direct log read of node `index` over the blocks `from` to `to` that is cut as the bound of its
            /// caller cuts it: the future of the read is dropped while the request that is the `requests`-th of the
            /// read is open. That request gets no answer, so the cut does not depend on the time the test takes.
            /// `None` when the read was cut, its result when it ended before it sent that request.
            fn read_cut_at(
                &self,
                index: usize,
                from: u64,
                to: u64,
                requests: usize,
            ) -> Option<Result<Vec<Log>, String>> {
                let open_from = self.asked().len() + requests - 1;
                *self.world.stays_open_from.lock().unwrap() = Some(open_from);
                let read = Box::pin(self.querier_on(index).get_logs(H256::zero(), Address::zero(), from, to));
                // `select` polls the read first, so the cut is seen right after the read sent the open request.
                let cut = poll_fn(|_| {
                    if self.asked().len() > open_from {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                });
                let ended = match block_on(select(read, cut)) {
                    Either::Left((result, _)) => Some(result),
                    Either::Right(_) => None,
                };
                *self.world.stays_open_from.lock().unwrap() = None;
                ended
            }

            /// The next size of node `index`, when it has one.
            fn next_size_of(&self, index: usize) -> Option<u64> { self.window.next_size_of(&self.name_of(index)) }

            /// The name node `index` is remembered under.
            fn name_of(&self, index: usize) -> String { direct_node_line(&self.direct[index], "", "").unwrap() }

            /// The window of node `index`: at most `W`, and `W` when the node has none of its own.
            fn node_window_of(&self, index: usize) -> u64 {
                self.window.node_window(&self.name_of(index), self.window())
            }

            fn window(&self) -> u64 { effective_window(&self.window, self.cap) }

            fn asked(&self) -> Vec<Asked> { self.world.asked.lock().unwrap().clone() }

            /// The block range of every request, in arrival order.
            fn ranges(&self) -> Vec<(u64, u64)> { self.asked().iter().map(|asked| (asked.from, asked.to)).collect() }

            /// The block count of every request, in arrival order.
            fn sizes(&self) -> Vec<u64> { self.asked().iter().map(|asked| asked.to - asked.from + 1).collect() }

            fn forget_asked(&self) { self.world.asked.lock().unwrap().clear(); }
        }

        /// The blocks of `logs`, in the order they were returned.
        fn blocks_of(logs: &[Log]) -> Vec<u64> {
            logs.iter()
                .map(|log| log.block_number.expect("a block number").as_u64())
                .collect()
        }

        /// The blocks of `from` to `to` that carry a log, ascending: what a read of the range returns when it
        /// leaves no block out and asks none twice.
        fn logged_blocks(from: u64, to: u64) -> Vec<u64> {
            (from..=to).filter(|block| block % LOG_EVERY == 0).collect()
        }

        /// The block counts of the requests a range of `CAP` blocks is tried with, down to one block.
        const DESCENT: [u64; 10] = [1000, 500, 250, 125, 62, 31, 15, 7, 3, 1];

        fn assert_single_block_refusal(result: Result<Vec<Log>, String>) -> String {
            let text = result.expect_err("the read fails");
            assert!(text.contains(SINGLE_BLOCK_REFUSED), "the failure is not the fixed text");
            text
        }

        #[test]
        fn the_window_shrinks_when_the_smaller_range_is_answered_and_not_before() {
            let nodes = nodes("GLR1", &[A]);
            nodes.set(A, |node| node.accepts = 500);
            let logs = nodes.read(10_000, 12_499).unwrap();
            let asked = |from, to, window| Asked {
                host: host_of(A),
                from,
                to,
                window,
            };
            // The refused request and the request that is answered both arrive under the old `W`.
            assert_eq!(nodes.asked(), [
                asked(10_000, 10_999, 1000),
                asked(10_000, 10_499, 1000),
                asked(10_500, 10_999, 500),
                asked(11_000, 11_499, 500),
                asked(11_500, 11_999, 500),
                asked(12_000, 12_499, 500),
            ]);
            assert_eq!(nodes.window(), 500);
            assert_eq!(blocks_of(&logs), logged_blocks(10_000, 12_499));
        }

        #[test]
        fn a_named_block_count_bounds_the_next_try_and_becomes_the_window_once_answered() {
            let nodes = nodes("GLR2", &[A]);
            nodes.set(A, |node| {
                node.accepts = 300;
                node.code = -32602;
                node.message = "eth_getLogs is limited to 300 blocks";
            });
            let logs = nodes.read(0, 999).unwrap();
            assert_eq!(nodes.ranges(), [(0, 999), (0, 299), (300, 599), (600, 899), (900, 999)]);
            let windows: Vec<u64> = nodes.asked().iter().map(|asked| asked.window).collect();
            assert_eq!(windows, [1000, 1000, 300, 300, 300]);
            assert_eq!(nodes.window(), 300);
            assert_eq!(blocks_of(&logs), logged_blocks(0, 999));

            // A count that is not below the refused range does not bound the next try: half of the range does.
            let nodes = self::nodes("GLR2B", &[A]);
            nodes.set(A, |node| {
                node.accepts = 100;
                node.code = -32602;
                node.message = "eth_getLogs is limited to 2000 blocks";
            });
            let logs = nodes.read(0, 999).unwrap();
            assert_eq!(nodes.sizes()[..5], [1000, 500, 250, 125, 62]);
            assert_eq!(nodes.window(), 62);
            assert_eq!(blocks_of(&logs), logged_blocks(0, 999));

            // A named count that the node refuses as well is followed by half of it.
            let nodes = self::nodes("GLR2C", &[A]);
            nodes.set(A, |node| {
                node.accepts = 60;
                node.code = -32602;
                node.message = "eth_getLogs is limited to 100 blocks";
            });
            let logs = nodes.read(0, 999).unwrap();
            assert_eq!(nodes.sizes()[..4], [1000, 100, 50, 50]);
            assert_eq!(nodes.window(), 50);
            assert_eq!(blocks_of(&logs), logged_blocks(0, 999));
        }

        #[test]
        fn a_node_that_refuses_every_range_keeps_the_window_and_is_remembered() {
            let nodes = nodes("GLR3", &[A, B]);
            nodes.set(A, |node| node.accepts = 0);
            let text = assert_single_block_refusal(nodes.read_on(0, 5_000, 5_999));
            assert!(
                text.contains("limit exceeded"),
                "the node's answer is not in the failure"
            );
            // The range is tried down to one block, each time from its first block, and no further.
            assert_eq!(nodes.sizes(), DESCENT);
            assert!(nodes
                .asked()
                .iter()
                .all(|asked| asked.from == 5_000 && asked.window == CAP));
            assert_eq!(nodes.window(), CAP);
            assert!(nodes.window.is_refusing(&nodes.name_of(0)));
            assert!(!nodes.window.is_refusing(&nodes.name_of(1)));

            // The next direct read of the node makes no request, whichever coin of the platform asks.
            nodes.forget_asked();
            let text = assert_single_block_refusal(nodes.read_on(0, 5_000, 5_999));
            assert!(
                text.ends_with(SINGLE_BLOCK_REFUSED),
                "a skipped read has no answer to add"
            );
            let token = nodes.querier_of("GLR3-TOKEN", 0);
            assert_single_block_refusal(block_on(token.get_logs(H256::zero(), Address::zero(), 7_000, 7_099)));
            assert_eq!(nodes.asked(), []);

            // Another node of the coin searches with the unchanged window.
            let logs = nodes.read_on(1, 5_000, 6_999).unwrap();
            assert_eq!(nodes.ranges(), [(5_000, 5_999), (6_000, 6_999)]);
            assert_eq!(blocks_of(&logs), logged_blocks(5_000, 6_999));
            assert_eq!(nodes.window(), CAP);
        }

        #[test]
        fn a_refused_range_of_one_block_is_a_failure_too() {
            let nodes = nodes("GLR3B", &[A]);
            nodes.set(A, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_000));
            assert_eq!(nodes.ranges(), [(5_000, 5_000)]);
            assert_eq!(nodes.window(), CAP);
            assert!(nodes.window.is_refusing(&nodes.name_of(0)));
        }

        #[test]
        fn the_skip_ends_after_its_time_with_a_try_of_one_block() {
            let nodes = nodes("GLR4", &[A]);
            nodes.set(A, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 7_499));
            nodes.forget_asked();

            // Within the time no request is made, although the node would answer by now.
            nodes.set(A, |node| node.accepts = ANY_RANGE);
            nodes.window.advance_skip_clock(SINGLE_BLOCK_SKIP_S - 1);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 7_499));
            assert_eq!(nodes.asked(), []);

            // After the time the first request covers the first block of the range only. The node answers it, so
            // the rest of the range follows under the unchanged `W`: no block is left out and none is asked twice.
            nodes.window.advance_skip_clock(1);
            let logs = nodes.read_on(0, 5_000, 7_499).unwrap();
            assert_eq!(nodes.ranges(), [
                (5_000, 5_000),
                (5_001, 6_000),
                (6_001, 7_000),
                (7_001, 7_499)
            ]);
            assert_eq!(blocks_of(&logs), logged_blocks(5_000, 7_499));
            assert_eq!(nodes.window(), CAP);
            assert!(!nodes.window.is_refusing(&nodes.name_of(0)));

            // The node is asked as usual from then on.
            nodes.forget_asked();
            nodes.read_on(0, 5_000, 7_499).unwrap();
            assert_eq!(nodes.ranges(), [(5_000, 5_999), (6_000, 6_999), (7_000, 7_499)]);
        }

        #[test]
        fn a_refused_try_skips_the_node_for_its_time_again() {
            let nodes = nodes("GLR5", &[A]);
            nodes.set(A, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_999));
            nodes.forget_asked();

            nodes.window.advance_skip_clock(SINGLE_BLOCK_SKIP_S);
            let text = assert_single_block_refusal(nodes.read_on(0, 5_000, 5_999));
            assert!(
                text.contains("limit exceeded"),
                "the node's answer is not in the failure"
            );
            assert_eq!(nodes.ranges(), [(5_000, 5_000)]);
            assert_eq!(nodes.window(), CAP);

            // The time counts from the refused try, not from the first refusal.
            nodes.forget_asked();
            nodes.window.advance_skip_clock(SINGLE_BLOCK_SKIP_S - 1);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_999));
            assert_eq!(nodes.asked(), []);
            nodes.window.advance_skip_clock(1);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_999));
            assert_eq!(nodes.ranges(), [(5_000, 5_000)]);
        }

        #[test]
        fn a_read_during_the_try_makes_no_request() {
            let nodes = nodes("GLR6", &[A]);
            nodes.set(A, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_099));
            nodes.forget_asked();
            nodes.window.advance_skip_clock(SINGLE_BLOCK_SKIP_S);
            nodes.set(A, |node| {
                node.accepts = ANY_RANGE;
                node.answers_after = 0.3;
            });

            let trying = nodes
                .querier_on(0)
                .get_logs(H256::zero(), Address::zero(), 5_000, 5_099);
            let meanwhile = async {
                Timer::sleep(0.1).await;
                let result = nodes
                    .querier_on(0)
                    .get_logs(H256::zero(), Address::zero(), 5_000, 5_099)
                    .await;
                // Only the request of the try has been made by now.
                (result, nodes.ranges())
            };
            let (tried, (during, asked_by_then)) = block_on(join(trying, meanwhile));
            assert_single_block_refusal(during);
            assert_eq!(asked_by_then, [(5_000, 5_000)]);
            assert_eq!(blocks_of(&tried.unwrap()), logged_blocks(5_000, 5_099));
            assert_eq!(nodes.ranges(), [(5_000, 5_000), (5_001, 5_099)]);
        }

        #[test]
        fn a_try_without_an_answer_and_without_a_refusal_is_made_again_by_the_next_read() {
            let nodes = nodes("GLR6B", &[A]);
            nodes.set(A, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_099));
            nodes.window.advance_skip_clock(SINGLE_BLOCK_SKIP_S);

            // The read that makes the try is dropped while the node has not answered.
            nodes.forget_asked();
            nodes.set(A, |node| node.hangs = true);
            let read = Box::pin(
                nodes
                    .querier_on(0)
                    .get_logs(H256::zero(), Address::zero(), 5_000, 5_099),
            );
            let cut = block_on(async { matches!(select(read, Timer::sleep(0.1)).await, Either::Right(_)) });
            assert!(cut, "the read ended although its node never answers");
            assert_eq!(nodes.ranges(), [(5_000, 5_000)]);
            assert!(nodes.window.is_refusing(&nodes.name_of(0)));

            // The exchange of the next try fails: that is no refusal, and the failure is returned as it is.
            nodes.forget_asked();
            nodes.set(A, |node| {
                node.hangs = false;
                node.down = true;
            });
            let text = nodes.read_on(0, 5_000, 5_099).expect_err("the exchange fails");
            assert!(
                !text.contains(SINGLE_BLOCK_REFUSED),
                "a failed exchange is reported as a refusal"
            );
            assert_eq!(nodes.ranges(), [(5_000, 5_000)]);
            assert!(nodes.window.is_refusing(&nodes.name_of(0)));

            // The next read tries again, and the node that answers is no longer skipped.
            nodes.forget_asked();
            nodes.set(A, |node| {
                node.down = false;
                node.accepts = ANY_RANGE;
            });
            nodes.read_on(0, 5_000, 5_099).unwrap();
            assert_eq!(nodes.ranges(), [(5_000, 5_000), (5_001, 5_099)]);
            assert!(!nodes.window.is_refusing(&nodes.name_of(0)));
        }

        #[test]
        fn the_skip_is_warned_about_once_per_node_and_every_return_is_logged() {
            let capturing = install_log_capture();
            let nodes = nodes("GLR7", &[A, B, C]);
            let answer = "error -32005: limit exceeded";
            assert_eq!(
                first_skip_line(&nodes.direct[1], answer).unwrap(),
                "[GLR7] http://b.example:8545 (node 2 of 3) refuses eth_getLogs for a single block; its log reads are \
                 skipped for 10 minutes at a time and tried again after each: error -32005: limit exceeded"
            );
            assert_eq!(
                repeated_skip_line(&nodes.direct[1], answer).unwrap(),
                "[GLR7] http://b.example:8545 (node 2 of 3) refuses eth_getLogs for a single block again; its log \
                 reads are skipped for another 10 minutes: error -32005: limit exceeded"
            );
            assert_eq!(
                serves_again_line(&nodes.direct[1]).unwrap(),
                "[GLR7] http://b.example:8545 (node 2 of 3) answered eth_getLogs for a single block; its log reads are \
                 no longer skipped"
            );

            // Node B: a first refusal, a refused try, a return, a second refusal and a second return.
            nodes.set(B, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(1, 5_000, 5_099));
            nodes.window.advance_skip_clock(SINGLE_BLOCK_SKIP_S);
            assert_single_block_refusal(nodes.read_on(1, 5_000, 5_099));
            nodes.window.advance_skip_clock(SINGLE_BLOCK_SKIP_S);
            nodes.set(B, |node| node.accepts = ANY_RANGE);
            nodes.read_on(1, 5_000, 5_099).unwrap();
            nodes.set(B, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(1, 5_000, 5_099));
            nodes.window.advance_skip_clock(SINGLE_BLOCK_SKIP_S);
            nodes.set(B, |node| node.accepts = ANY_RANGE);
            nodes.read_on(1, 5_000, 5_099).unwrap();
            // Node C refuses once.
            nodes.set(C, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(2, 5_000, 5_099));

            if capturing {
                let count = |level: &str, text: &str| {
                    captured_log_lines()
                        .iter()
                        .filter(|line| line.starts_with(level) && line.contains("[GLR7] ") && line.contains(text))
                        .count()
                };
                let node_b = "http://b.example:8545 (node 2 of 3)";
                let node_c = "http://c.example:8545 (node 3 of 3)";
                let first = |node: &str| format!("{node} refuses eth_getLogs for a single block; ");
                let again = |node: &str| format!("{node} refuses eth_getLogs for a single block again; ");
                let returned = |node: &str| format!("{node} answered eth_getLogs for a single block; ");
                assert_eq!(count("WARN", &first(node_b)), 1);
                assert_eq!(count("DEBUG", &again(node_b)), 2);
                assert_eq!(count("WARN", &again(node_b)), 0);
                assert_eq!(count("INFO", &returned(node_b)), 2);
                assert_eq!(count("WARN", &first(node_c)), 1);
                assert_eq!(count("INFO", &returned(node_c)), 0);
                // The line of the skip names the node once: the node's answer comes without its name.
                let warned: Vec<String> = captured_log_lines()
                    .into_iter()
                    .filter(|line| line.contains(&first(node_b)))
                    .collect();
                assert!(
                    warned
                        .iter()
                        .all(|line| line.ends_with(": error -32005: limit exceeded")),
                    "the line of the skip does not end with the node's answer"
                );
            }
        }

        #[test]
        fn the_failover_path_with_every_node_refusing_keeps_the_window_and_fails() {
            let nodes = nodes("GLR8", &[A, B]);
            nodes.set(A, |node| node.accepts = 0);
            nodes.set(B, |node| node.accepts = 0);
            let text = assert_single_block_refusal(nodes.read(5_000, 5_999));
            assert!(
                text.contains("limit exceeded"),
                "the node's answer is not in the failure"
            );
            // Every range of the descent is asked of both nodes.
            let both: Vec<u64> = DESCENT.iter().flat_map(|size| [*size, *size]).collect();
            assert_eq!(nodes.sizes(), both);
            assert_eq!(nodes.window(), CAP);

            // The failover path remembers no node: the next read asks again, and so does a direct read.
            assert!(nodes.window.with_refusing(|refusing| refusing.is_empty()));
            nodes.forget_asked();
            assert_single_block_refusal(nodes.read(5_000, 5_999));
            assert_eq!(nodes.sizes(), both);
            assert_eq!(nodes.window(), CAP);
        }

        // ---- The next size of a node that is asked on its own: the descent outlives a read that is cut ----

        /// Asserts that `ranges` cover the blocks `from` to `to` in order, without a gap and without a block twice.
        fn assert_contiguous(ranges: &[(u64, u64)], from: u64, to: u64) {
            let mut next = from;
            for (start, end) in ranges {
                assert_eq!(*start, next, "a request leaves a gap or asks a block twice");
                assert!(end >= start, "a request covers no block");
                next = end + 1;
            }
            assert_eq!(next, to + 1, "the requests do not end with the last block of the range");
        }

        #[test]
        fn a_slow_node_with_a_range_limit_converges_over_reads_that_are_cut() {
            let nodes = nodes("GLR9", &[A]);
            nodes.set(A, |node| node.accepts = 100);
            nodes.slow(A);
            let (from, to) = (20_000, 21_199);

            // Each read is cut while its second request is open: it sees one refusal and no answer.
            for next_size in [500, 250, 125, 62] {
                assert!(nodes.read_cut_at(0, from, to, 2).is_none(), "a read was not cut");
                assert_eq!(nodes.next_size_of(0), Some(next_size));
                assert_eq!(nodes.window(), CAP);
            }
            // The sizes go down from read to read; no read starts again from the whole window. A request that was
            // open when its read was cut is the first request of the next read.
            assert_eq!(nodes.sizes(), [1000, 500, 500, 250, 250, 125, 125, 62]);
            assert!(nodes
                .asked()
                .iter()
                .all(|asked| asked.from == from && asked.window == CAP));

            // The next read is not cut: its first request, of 62 blocks, is answered and makes the size the window
            // of the node. `W` stays as it is.
            nodes.forget_asked();
            let logs = nodes.read_on(0, from, to).unwrap();
            let asked = nodes.asked();
            assert_eq!((asked[0].from, asked[0].to, asked[0].window), (from, from + 61, CAP));
            assert!(
                asked.iter().all(|asked| asked.window == CAP),
                "a request of a node that is asked on its own arrived under a changed window of the coin"
            );
            assert!(
                nodes.sizes().iter().all(|size| *size <= 62),
                "a request asks more than the answered size"
            );
            assert_contiguous(&nodes.ranges(), from, to);
            assert_eq!(blocks_of(&logs), logged_blocks(from, to));
            assert_eq!(nodes.window(), CAP);
            assert_eq!(nodes.node_window_of(0), 62);
            assert_eq!(nodes.next_size_of(0), None);
        }

        #[test]
        fn a_slow_node_that_refuses_every_range_reaches_one_block_over_reads_that_are_cut() {
            let nodes = nodes("GLR10", &[A]);
            nodes.set(A, |node| node.accepts = 0);
            nodes.slow(A);

            for next_size in &DESCENT[1..] {
                assert!(nodes.read_cut_at(0, 5_000, 5_999, 2).is_none(), "a read was not cut");
                assert_eq!(nodes.next_size_of(0), Some(*next_size));
                assert!(!nodes.window.is_refusing(&nodes.name_of(0)));
            }
            // The read that asks one block is refused before it sends a second request: the node is remembered.
            let ended = nodes.read_cut_at(0, 5_000, 5_999, 2).expect("the read ends by itself");
            let text = assert_single_block_refusal(ended);
            assert!(
                text.contains("limit exceeded"),
                "the node's answer is not in the failure"
            );
            // Every size below the first was asked twice: by the read that was cut while the request was open, and
            // by the read after it, which the node refused.
            let first_once_then_twice: Vec<u64> = DESCENT
                .iter()
                .enumerate()
                .flat_map(|(i, size)| if i == 0 { vec![*size] } else { vec![*size, *size] })
                .collect();
            assert_eq!(nodes.sizes(), first_once_then_twice);
            assert!(nodes
                .asked()
                .iter()
                .all(|asked| asked.from == 5_000 && asked.window == CAP));
            assert_eq!(nodes.window(), CAP);
            assert!(nodes.window.is_refusing(&nodes.name_of(0)));
            assert_eq!(nodes.next_size_of(0), None);

            // The node is skipped as after a descent within one read.
            nodes.forget_asked();
            let text = assert_single_block_refusal(nodes.read_on(0, 5_000, 5_999));
            assert!(
                text.ends_with(SINGLE_BLOCK_REFUSED),
                "a skipped read has no answer to add"
            );
            assert_eq!(nodes.asked(), []);

            // The try after the skip is answered: the node serves again and has no next size.
            nodes.set(A, |node| node.accepts = ANY_RANGE);
            nodes.window.advance_skip_clock(SINGLE_BLOCK_SKIP_S);
            nodes.read_on(0, 5_000, 5_999).unwrap();
            assert_eq!(nodes.ranges(), [(5_000, 5_000), (5_001, 5_999)]);
            assert_eq!(nodes.next_size_of(0), None);
            assert_eq!(nodes.window(), CAP);
        }

        #[test]
        fn an_answered_request_shorter_than_the_next_size_accepts_nothing_and_keeps_it() {
            let nodes = nodes("GLR11", &[A]);
            nodes.set(A, |node| node.accepts = 100);
            nodes.slow(A);
            assert!(nodes.read_cut_at(0, 0, 999, 2).is_none(), "the read was not cut");
            assert_eq!(nodes.next_size_of(0), Some(500));

            // The range of the next read is shorter than the next size: its request is answered, and nothing is
            // learned about the size the node accepts.
            nodes.forget_asked();
            let logs = nodes.read_on(0, 5_000, 5_049).unwrap();
            assert_eq!(nodes.ranges(), [(5_000, 5_049)]);
            assert_eq!(blocks_of(&logs), logged_blocks(5_000, 5_049));
            assert_eq!(nodes.window(), CAP);
            assert_eq!(nodes.node_window_of(0), CAP);
            assert_eq!(nodes.next_size_of(0), Some(500));

            // A read over a longer range goes on from the next size; the size that is answered is the window of
            // the node, not `W`.
            nodes.forget_asked();
            let logs = nodes.read_on(0, 5_000, 5_999).unwrap();
            assert_eq!(nodes.sizes()[..4], [500, 250, 125, 62]);
            assert_eq!(blocks_of(&logs), logged_blocks(5_000, 5_999));
            assert_eq!(nodes.window(), CAP);
            assert_eq!(nodes.node_window_of(0), 62);
            assert_eq!(nodes.next_size_of(0), None);
        }

        #[test]
        fn a_named_block_count_is_the_next_size() {
            let nodes = nodes("GLR12", &[A]);
            nodes.set(A, |node| {
                node.accepts = 300;
                node.code = -32602;
                node.message = "eth_getLogs is limited to 300 blocks";
            });
            nodes.slow(A);
            assert!(nodes.read_cut_at(0, 0, 999, 2).is_none(), "the read was not cut");
            assert_eq!(nodes.sizes(), [1000, 300]);
            assert_eq!(nodes.next_size_of(0), Some(300));
            assert_eq!(nodes.window(), CAP);

            nodes.forget_asked();
            let logs = nodes.read_on(0, 0, 999).unwrap();
            assert_eq!(nodes.ranges(), [(0, 299), (300, 599), (600, 899), (900, 999)]);
            assert_eq!(blocks_of(&logs), logged_blocks(0, 999));
            assert_eq!(nodes.window(), CAP);
            assert_eq!(nodes.node_window_of(0), 300);
            assert_eq!(nodes.next_size_of(0), None);
        }

        #[test]
        fn a_next_size_that_is_not_below_a_lowered_window_is_removed() {
            let nodes = nodes("GLR13", &[A, B]);
            nodes.set(A, |node| node.accepts = 400);
            nodes.slow(A);
            assert!(nodes.read_cut_at(0, 0, 999, 2).is_none(), "the read was not cut");
            assert_eq!(nodes.next_size_of(0), Some(500));

            // A direct read of another node makes the size that node answers the window of that node: `W` and the
            // next size of node A stay.
            let limited_to_300 = |node: &mut Script| {
                node.accepts = 300;
                node.code = -32602;
                node.message = "eth_getLogs is limited to 300 blocks";
            };
            nodes.set(B, limited_to_300);
            nodes.read_on(1, 0, 999).unwrap();
            assert_eq!(nodes.window(), CAP);
            assert_eq!(nodes.node_window_of(1), 300);
            assert_eq!(nodes.next_size_of(1), None);
            assert_eq!(nodes.next_size_of(0), Some(500));

            // The failover path lowers `W` below the next size of node A in the meantime, while both nodes refuse
            // more than 300 blocks.
            nodes.set(A, limited_to_300);
            nodes.read(0, 999).unwrap();
            assert_eq!(nodes.window(), 300);
            assert_eq!(nodes.next_size_of(0), Some(500));
            nodes.set(A, |node| {
                node.accepts = 400;
                node.code = LIMIT_EXCEEDED_CODE;
                node.message = "limit exceeded";
            });

            // The read of node A asks `W`, the bound of its window; its next size is gone, and `W` stays.
            nodes.forget_asked();
            let logs = nodes.read_on(0, 0, 999).unwrap();
            assert_eq!(nodes.ranges(), [(0, 299), (300, 599), (600, 899), (900, 999)]);
            assert_eq!(blocks_of(&logs), logged_blocks(0, 999));
            assert_eq!(nodes.window(), 300);
            assert_eq!(nodes.next_size_of(0), None);

            // A next size equal to the window of the node is removed as one above it; one below it is asked.
            let window = LogsWindow::default();
            let next = |blocks| SmallerTry {
                blocks,
                answer: String::new(),
            };
            window.set_next_size("node", next(500));
            assert_eq!(window.next_size("node", 501), Some(500));
            assert_eq!(window.next_size_of("node"), Some(500));
            assert_eq!(window.next_size("node", 500), None);
            assert_eq!(window.next_size_of("node"), None);
            window.set_next_size("node", next(500));
            assert_eq!(window.next_size("node", 300), None);
            assert_eq!(window.next_size_of("node"), None);
        }

        #[test]
        fn another_node_has_no_next_size_and_the_failover_path_keeps_none() {
            let nodes = nodes("GLR14", &[A, B]);
            nodes.set(A, |node| node.accepts = 100);
            nodes.slow(A);
            assert!(nodes.read_cut_at(0, 0, 999, 2).is_none(), "the read was not cut");
            assert_eq!(nodes.next_size_of(0), Some(500));

            // Node B of the same coin has no next size: its read asks `W`.
            nodes.forget_asked();
            nodes.read_on(1, 0, 1_999).unwrap();
            assert_eq!(nodes.ranges(), [(0, 999), (1_000, 1_999)]);
            assert_eq!(nodes.next_size_of(1), None);
            assert_eq!(nodes.next_size_of(0), Some(500));
            assert_eq!(nodes.window(), CAP);

            // The failover path keeps its descent in one read: it writes no next size, and it does not read the
            // next size of a node.
            let nodes = self::nodes("GLR14B", &[A, B]);
            nodes.set(A, |node| node.accepts = 100);
            nodes.set(B, |node| node.accepts = 100);
            let logs = nodes.read(0, 999).unwrap();
            assert_eq!(blocks_of(&logs), logged_blocks(0, 999));
            assert_eq!(nodes.window(), 62);
            assert!(nodes.window.with_next_sizes(|sizes| sizes.is_empty()));

            let nodes = self::nodes("GLR14C", &[A, B]);
            nodes.set(A, |node| node.accepts = 0);
            nodes.set(B, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read(0, 999));
            assert!(nodes.window.with_next_sizes(|sizes| sizes.is_empty()));
            // A failover read that is cut leaves nothing behind either: the next one starts from `W`.
            nodes.forget_asked();
            let read = Box::pin(
                LogsQuerier::failover(nodes.failover.clone(), nodes.window.clone(), CAP, nodes.ticker.clone())
                    .get_logs(H256::zero(), Address::zero(), 0, 999),
            );
            *nodes.world.stays_open_from.lock().unwrap() = Some(4);
            let cut = poll_fn(|_| {
                if nodes.asked().len() > 4 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            });
            assert!(
                matches!(block_on(select(read, cut)), Either::Right(_)),
                "the failover read was not cut"
            );
            *nodes.world.stays_open_from.lock().unwrap() = None;
            assert_eq!(nodes.sizes(), [1000, 1000, 500, 500, 250]);
            assert!(nodes.window.with_next_sizes(|sizes| sizes.is_empty()));
            nodes.forget_asked();
            assert_single_block_refusal(nodes.read(0, 999));
            assert_eq!(nodes.sizes()[..2], [1000, 1000]);
        }

        #[test]
        fn the_refusal_of_an_older_request_does_not_raise_the_next_size() {
            let capturing = install_log_capture();
            let nodes = nodes("GLR16", &[A]);
            nodes.set(A, |node| {
                node.accepts = 100;
                node.message = "the older request is refused";
            });
            nodes.slow(A);
            let (from, to) = (0, 999);
            let entry = |window: &LogsWindow, node: &str| {
                window.with_next_sizes(|sizes| sizes.get(node).map(|next| (next.blocks, next.answer.clone())))
            };

            // The older read sends its request of 1000 blocks and is not polled again for now: the refusal of that
            // request is seen after the refusals of the later read.
            let older = Box::pin(nodes.querier_on(0).get_logs(H256::zero(), Address::zero(), from, to));
            let sent = poll_fn(|_| {
                if nodes.asked().is_empty() {
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            });
            let older = match block_on(select(older, sent)) {
                Either::Right((_, older)) => older,
                Either::Left(_) => panic!("the older read ended while its first request was open"),
            };
            assert_eq!(nodes.sizes(), [1000]);
            assert_eq!(nodes.next_size_of(0), None);

            // A later read of the node is refused for 1000 blocks and for 500 blocks: the next size is 250.
            nodes.set(A, |node| node.message = "a later request is refused");
            assert!(
                nodes.read_cut_at(0, from, to, 3).is_none(),
                "the later read was not cut"
            );
            assert_eq!(nodes.sizes(), [1000, 1000, 500, 250]);
            assert_eq!(nodes.next_size_of(0), Some(250));

            // The older read sees the refusal of its request of 1000 blocks, whose own next size is 500. The next
            // size is still 250 with the answer of the refusal that gave it, and the older read asks 250 blocks.
            let open_from = nodes.asked().len();
            *nodes.world.stays_open_from.lock().unwrap() = Some(open_from);
            let cut = poll_fn(|_| {
                if nodes.asked().len() > open_from {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            });
            assert!(
                matches!(block_on(select(older, cut)), Either::Right(_)),
                "the older read was not cut"
            );
            *nodes.world.stays_open_from.lock().unwrap() = None;
            assert_eq!(nodes.sizes(), [1000, 1000, 500, 250, 250]);
            let (blocks, answer) = entry(&nodes.window, &nodes.name_of(0)).expect("the node has a next size");
            assert_eq!(blocks, 250);
            assert!(
                answer.contains("a later request is refused"),
                "the kept next size does not carry the answer of the refusal that gave it"
            );
            assert_eq!(nodes.window(), CAP);
            if capturing {
                // The line of the older refusal names the size that this refusal gives.
                let expected = "DEBUG [GLR16] http://a.example:8545 (node 1 of 1) refused eth_getLogs for 1000 \
                                blocks; its next request of a log read asks for 500 blocks: error -32005: the \
                                older request is refused";
                let written = captured_log_lines().into_iter().filter(|line| line == expected).count();
                assert_eq!(written, 1, "the line of the older refusal is not written exactly once");
            }

            // The same on the window state alone, in both orders: the smaller block count is kept with its own answer.
            let window = LogsWindow::default();
            let next = |blocks, answer: &str| SmallerTry {
                blocks,
                answer: answer.to_owned(),
            };
            window.set_next_size("node", next(250, "the refusal that gave 250"));
            window.set_next_size("node", next(500, "the refusal that gave 500"));
            assert_eq!(
                entry(&window, "node"),
                Some((250, "the refusal that gave 250".to_owned()))
            );
            window.forget_next_size("node");
            window.set_next_size("node", next(500, "the refusal that gave 500"));
            window.set_next_size("node", next(250, "the refusal that gave 250"));
            assert_eq!(
                entry(&window, "node"),
                Some((250, "the refusal that gave 250".to_owned()))
            );
        }

        // ---- The window of a node that is asked on its own (CRD ch.17 T17.8.19, status note of 2026-12-14 after
        // R17.8.2) ----

        /// The `logs_block_range` of the coin in the tests of the window of a node.
        const WIDE: u64 = 4_000;

        /// The node refuses a range above `blocks` and names that limit in `message`.
        fn limit(node: &mut Script, blocks: u64, message: &'static str) {
            node.accepts = blocks;
            node.code = -32602;
            node.message = message;
        }

        /// Two nodes of a coin whose `logs_block_range` is [`WIDE`]: node A answers every range, node B refuses a
        /// range above 1,000 blocks and names that limit.
        fn one_node_limited_to_1000(ticker: &str) -> Nodes {
            let nodes = nodes_with_range(ticker, &[A, B], WIDE);
            nodes.set(B, |node| limit(node, 1_000, "eth_getLogs is limited to 1000 blocks"));
            nodes
        }

        /// T17.8.19, first row: after a read of each node, node A still asks windows of `W` blocks and node B asks
        /// 1,000; `W` is unchanged.
        #[test]
        fn t17_8_19_each_node_asks_with_its_own_window_and_the_window_of_the_coin_stays() {
            let nodes = one_node_limited_to_1000("GLN1");
            let logs = nodes.read_on(0, 0, 9_999).unwrap();
            assert_eq!(nodes.ranges(), [(0, 3_999), (4_000, 7_999), (8_000, 9_999)]);
            assert_eq!(blocks_of(&logs), logged_blocks(0, 9_999));

            // Node B refuses the window of the coin once and asks the limit it named for the rest of the range.
            nodes.forget_asked();
            let logs = nodes.read_on(1, 0, 9_999).unwrap();
            let ranges = nodes.ranges();
            assert_eq!(ranges[0], (0, 3_999));
            assert_contiguous(&ranges[1..], 0, 9_999);
            assert!(
                nodes.sizes()[1..].iter().all(|size| *size == 1_000),
                "node B asks another size than the limit it named"
            );
            assert_eq!(blocks_of(&logs), logged_blocks(0, 9_999));
            assert!(
                nodes.asked().iter().all(|asked| asked.window == WIDE),
                "a request arrived under a changed window of the coin"
            );
            assert_eq!(nodes.window(), WIDE);
            assert_eq!(nodes.node_window_of(0), WIDE);
            assert_eq!(nodes.node_window_of(1), 1_000);
            assert_eq!(nodes.next_size_of(1), None);

            // The next read of each: node A asks windows of `W` blocks, node B asks 1,000 and is not refused.
            nodes.forget_asked();
            nodes.read_on(0, 20_000, 27_999).unwrap();
            assert_eq!(nodes.ranges(), [(20_000, 23_999), (24_000, 27_999)]);
            nodes.forget_asked();
            nodes.read_on(1, 20_000, 22_499).unwrap();
            assert_eq!(nodes.ranges(), [(20_000, 20_999), (21_000, 21_999), (22_000, 22_499)]);
            assert_eq!(nodes.window(), WIDE);
        }

        /// T17.8.19, second row: the window of a node only becomes smaller, and a later refusal that names a lower
        /// limit lowers it again.
        #[test]
        fn t17_8_19_the_window_of_a_node_only_becomes_smaller() {
            let nodes = one_node_limited_to_1000("GLN2");
            nodes.read_on(1, 0, 3_999).unwrap();
            assert_eq!(nodes.node_window_of(1), 1_000);

            // A later refusal names a lower limit: the window of the node is lowered again.
            nodes.set(B, |node| limit(node, 300, "eth_getLogs is limited to 300 blocks"));
            nodes.forget_asked();
            let logs = nodes.read_on(1, 0, 1_199).unwrap();
            assert_eq!(nodes.ranges(), [
                (0, 999),
                (0, 299),
                (300, 599),
                (600, 899),
                (900, 1_199)
            ]);
            assert_eq!(blocks_of(&logs), logged_blocks(0, 1_199));
            assert_eq!(nodes.node_window_of(1), 300);

            // The node answers every range from now on: its window does not grow.
            nodes.set(B, |node| node.accepts = ANY_RANGE);
            nodes.forget_asked();
            nodes.read_on(1, 0, 899).unwrap();
            assert_eq!(nodes.ranges(), [(0, 299), (300, 599), (600, 899)]);
            assert_eq!(nodes.node_window_of(1), 300);
            assert_eq!(nodes.node_window_of(0), WIDE);
            assert_eq!(nodes.window(), WIDE);

            // The same on the window state alone: a size at or above the window in force changes nothing, a smaller
            // one lowers the window, the first time as the first reduction of the node; the window is never below 1,
            // and it is read as at most the window of the coin.
            let window = LogsWindow::default();
            assert_eq!(window.node_window("node", WIDE), WIDE);
            assert_eq!(window.lower_node_window("node", 1_000, WIDE), Some((WIDE, true)));
            assert_eq!(window.lower_node_window("node", 1_000, WIDE), None);
            assert_eq!(window.lower_node_window("node", 2_000, WIDE), None);
            assert_eq!(window.node_window("node", WIDE), 1_000);
            assert_eq!(window.lower_node_window("node", 300, WIDE), Some((1_000, false)));
            assert_eq!(window.node_window("node", WIDE), 300);
            assert_eq!(window.node_window("node", 200), 200);
            assert_eq!(window.lower_node_window("node", 250, 200), None);
            assert_eq!(window.lower_node_window("node", 0, WIDE), Some((300, false)));
            assert_eq!(window.node_window("node", WIDE), 1);
            // Another node has no window of its own, and the window of the coin was not touched.
            assert_eq!(window.node_window("other", WIDE), WIDE);
            assert_eq!(effective_window(&window, WIDE), WIDE);
        }

        /// T17.8.19, third row: a `W` that the failover path reduced below the window of a node is the bound of
        /// that node's next read. The lines about `W` are written for those changes of `W`, and for nothing else.
        #[test]
        fn t17_8_19_a_window_of_the_coin_that_the_failover_path_reduced_bounds_the_next_read_of_a_node() {
            let capturing = install_log_capture();
            let nodes = one_node_limited_to_1000("GLN3");
            nodes.read_on(1, 0, 3_999).unwrap();
            assert_eq!(nodes.node_window_of(1), 1_000);
            assert_eq!(nodes.window(), WIDE);
            let all = |change: fn(&mut Script)| {
                for url in [A, B] {
                    nodes.set(url, change);
                }
            };

            // The failover path reduces `W` to 2,000 blocks, which is above the window of node B: node B asks its
            // own window, and node A, which has none, asks `W`.
            all(|node| limit(node, 2_000, "eth_getLogs is limited to 2000 blocks"));
            nodes.read(0, 3_999).unwrap();
            assert_eq!(nodes.window(), 2_000);
            all(|node| node.accepts = ANY_RANGE);
            nodes.forget_asked();
            nodes.read_on(1, 0, 1_999).unwrap();
            assert_eq!(nodes.ranges(), [(0, 999), (1_000, 1_999)]);
            nodes.forget_asked();
            nodes.read_on(0, 0, 3_999).unwrap();
            assert_eq!(nodes.ranges(), [(0, 1_999), (2_000, 3_999)]);
            assert_eq!((nodes.node_window_of(0), nodes.node_window_of(1)), (2_000, 1_000));

            // The failover path reduces `W` to 500 blocks, which is below the window of node B: the next read of
            // node B asks 500 blocks, and so does the read of node A.
            all(|node| limit(node, 500, "eth_getLogs is limited to 500 blocks"));
            nodes.read(0, 3_999).unwrap();
            assert_eq!(nodes.window(), 500);
            all(|node| node.accepts = ANY_RANGE);
            nodes.forget_asked();
            nodes.read_on(1, 0, 1_999).unwrap();
            assert_eq!(nodes.ranges(), [(0, 499), (500, 999), (1_000, 1_499), (1_500, 1_999)]);
            nodes.forget_asked();
            nodes.read_on(0, 0, 999).unwrap();
            assert_eq!(nodes.ranges(), [(0, 499), (500, 999)]);
            assert_eq!((nodes.node_window_of(0), nodes.node_window_of(1)), (500, 500));
            if !capturing {
                return;
            }

            let lines: Vec<String> = captured_log_lines()
                .into_iter()
                .filter(|line| line.contains("[GLN3] "))
                .collect();
            let starting_with = |start: &str| lines.iter().filter(|line| line.starts_with(start)).count();
            // The two changes of `W` have their INFO lines, and the first of them the WARN line of the coin.
            assert_eq!(
                starting_with("INFO [GLN3] eth_getLogs window is 2000 blocks (was 4000) after "),
                1
            );
            assert_eq!(
                starting_with("INFO [GLN3] eth_getLogs window is 500 blocks (was 2000) after "),
                1
            );
            let changes_of_w = lines
                .iter()
                .filter(|line| line.contains(" eth_getLogs window is ") && line.contains(" (was "))
                .count();
            assert_eq!(
                changes_of_w, 2,
                "a line about a change of the coin's window has no change of it"
            );
            assert_eq!(
                starting_with("WARN [GLN3] a node refused the eth_getLogs block range; the window is now 2000 blocks "),
                1
            );
            assert_eq!(
                starting_with("WARN [GLN3] a node refused the eth_getLogs block range; "),
                1
            );
            // The one reduction of a node's window is the first read of node B. A `W` that bounds the window of a
            // node writes no line of that node.
            let of_a_node = lines
                .iter()
                .filter(|line| line.contains(" refused an eth_getLogs block range"))
                .count();
            assert_eq!(
                of_a_node, 1,
                "a line of a node's window is written without a reduction of it"
            );
            assert_eq!(
                starting_with(
                    "WARN [GLN3] http://b.example:8545 (node 2 of 2) refused an eth_getLogs block range; its window \
                     is now 1000 blocks: "
                ),
                1
            );
        }

        /// T17.8.19, fourth row: a token asks with the window its platform's node has.
        #[test]
        fn t17_8_19_a_token_asks_with_the_window_of_its_platforms_node() {
            let nodes = one_node_limited_to_1000("GLN4");
            nodes.read_on(1, 0, 3_999).unwrap();
            let read_of_token = |index: usize, from: u64, to: u64| {
                let token = nodes.querier_of("GLN4-TOKEN", index);
                block_on(token.get_logs(H256::zero(), Address::zero(), from, to))
            };

            // The token asks node B with the window the read of its platform gave that node, and is not refused.
            nodes.forget_asked();
            let logs = read_of_token(1, 5_000, 6_999).unwrap();
            assert_eq!(nodes.ranges(), [(5_000, 5_999), (6_000, 6_999)]);
            assert_eq!(blocks_of(&logs), logged_blocks(5_000, 6_999));

            // A window that a read of the token gives a node is the window the platform asks that node with.
            nodes.set(A, |node| limit(node, 2_000, "eth_getLogs is limited to 2000 blocks"));
            nodes.forget_asked();
            read_of_token(0, 0, 3_999).unwrap();
            assert_eq!(nodes.ranges(), [(0, 3_999), (0, 1_999), (2_000, 3_999)]);
            nodes.forget_asked();
            nodes.read_on(0, 0, 3_999).unwrap();
            assert_eq!(nodes.ranges(), [(0, 1_999), (2_000, 3_999)]);
            assert_eq!(nodes.window(), WIDE);
        }

        /// T17.8.19, last row: the first reduction of a node's window writes one WARN line, and a later one an INFO
        /// line.
        #[test]
        fn t17_8_19_the_first_reduction_of_a_node_is_warned_about_and_a_later_one_is_logged_at_info() {
            let capturing = install_log_capture();
            let nodes = one_node_limited_to_1000("GLN5");
            assert_eq!(
                first_node_window_line(
                    &nodes.direct[1],
                    1_000,
                    "error -32602: eth_getLogs is limited to 1000 blocks"
                )
                .unwrap(),
                "[GLN5] http://b.example:8545 (node 2 of 2) refused an eth_getLogs block range; its window is now 1000 \
                 blocks: error -32602: eth_getLogs is limited to 1000 blocks"
            );
            assert_eq!(
                later_node_window_line(
                    &nodes.direct[1],
                    300,
                    1_000,
                    "error -32602: eth_getLogs is limited to 300 blocks"
                )
                .unwrap(),
                "[GLN5] http://b.example:8545 (node 2 of 2) refused an eth_getLogs block range again; its window is \
                 now 300 blocks (was 1000): error -32602: eth_getLogs is limited to 300 blocks"
            );

            // Node B: a first reduction, to 1,000 blocks, then two later ones, to 300 and to 100 blocks.
            nodes.read_on(1, 0, 3_999).unwrap();
            nodes.set(B, |node| limit(node, 300, "eth_getLogs is limited to 300 blocks"));
            nodes.read_on(1, 0, 999).unwrap();
            nodes.set(B, |node| limit(node, 100, "eth_getLogs is limited to 100 blocks"));
            nodes.read_on(1, 0, 299).unwrap();
            // Node A: one reduction, to 2,000 blocks.
            nodes.set(A, |node| limit(node, 2_000, "eth_getLogs is limited to 2000 blocks"));
            nodes.read_on(0, 0, 3_999).unwrap();
            assert_eq!((nodes.node_window_of(0), nodes.node_window_of(1)), (2_000, 100));
            assert_eq!(nodes.window(), WIDE);
            if !capturing {
                return;
            }

            let lines: Vec<String> = captured_log_lines()
                .into_iter()
                .filter(|line| line.contains("[GLN5] "))
                .collect();
            let written = |expected: String| lines.iter().filter(|line| **line == expected).count();
            let node_a = "[GLN5] http://a.example:8545 (node 1 of 2)";
            let node_b = "[GLN5] http://b.example:8545 (node 2 of 2)";
            let first = |node: &str, window: u64| {
                format!(
                    "WARN {node} refused an eth_getLogs block range; its window is now {window} blocks: error \
                     -32602: eth_getLogs is limited to {window} blocks"
                )
            };
            let later = |node: &str, window: u64, was: u64| {
                format!(
                    "INFO {node} refused an eth_getLogs block range again; its window is now {window} blocks (was \
                     {was}): error -32602: eth_getLogs is limited to {window} blocks"
                )
            };
            assert_eq!(written(first(node_b, 1_000)), 1);
            assert_eq!(written(later(node_b, 300, 1_000)), 1);
            assert_eq!(written(later(node_b, 100, 300)), 1);
            assert_eq!(written(first(node_a, 2_000)), 1);
            // No other line of a node's window: one WARN line per node, and one INFO line per later reduction.
            let at_level = |level: &str| {
                lines
                    .iter()
                    .filter(|line| line.starts_with(level) && line.contains(" refused an eth_getLogs block range"))
                    .count()
            };
            assert_eq!(at_level("WARN "), 2);
            assert_eq!(at_level("INFO "), 2);
            // `W` did not change, so no line about a change of `W` is written.
            let about_w = lines
                .iter()
                .filter(|line| {
                    (line.contains(" eth_getLogs window is ") && line.contains(" (was "))
                        || line.contains(" a node refused the eth_getLogs block range")
                })
                .count();
            assert_eq!(
                about_w, 0,
                "a line about a change of the coin's window is written without a change of it"
            );
        }

        // ---- The transport's line of a node that answered with an error: WARN once per descent of a node that is
        // asked on its own ----

        /// The captured lines in which the transport says that a node of `ticker` answered `eth_getLogs` with an
        /// error, each with its level in front, in the order they were written.
        fn error_lines_of(ticker: &str) -> Vec<String> {
            let mark = format!(" [{ticker}] EVM RPC ");
            captured_log_lines()
                .into_iter()
                .filter(|line| line.contains(&mark) && line.contains(" answered eth_getLogs with error "))
                .collect()
        }

        /// The captured WARN lines that name `ticker`, in the order they were written.
        fn warn_lines_of(ticker: &str) -> Vec<String> {
            let mark = format!("WARN [{ticker}] ");
            captured_log_lines()
                .into_iter()
                .filter(|line| line.starts_with(&mark))
                .collect()
        }

        #[test]
        fn the_transport_warns_once_about_a_node_that_refuses_every_range() {
            let capturing = install_log_capture();
            let nodes = nodes("GLR17", &[A]);
            nodes.set(A, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_999));
            assert_eq!(nodes.sizes(), DESCENT);
            // The try after the skip time is refused too.
            nodes.window.advance_skip_clock(SINGLE_BLOCK_SKIP_S);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_999));
            assert_eq!(nodes.sizes().len(), DESCENT.len() + 1);
            assert_eq!(nodes.sizes().last(), Some(&1));
            if !capturing {
                return;
            }

            let text =
                "[GLR17] EVM RPC http://a.example:8545 (node 1 of 1) answered eth_getLogs with error -32005: limit \
                        exceeded";
            let at_warn = format!("WARN {text}");
            let at_debug = format!("DEBUG {text}");
            let lines = error_lines_of("GLR17");
            // The request of 1000 blocks at WARN, the nine requests after it and the try at DEBUG with the same text.
            assert_eq!(lines.len(), DESCENT.len() + 1);
            assert_eq!(lines[0], at_warn);
            assert!(
                lines[1..].iter().all(|line| *line == at_debug),
                "a request that follows a refusal is not logged at DEBUG with the text of the WARN line"
            );
            // The WARN lines of the node: the first refused request, then the skip. The refused try adds none.
            let skip = first_skip_line(&nodes.direct[0], "error -32005: limit exceeded").unwrap();
            assert_eq!(warn_lines_of("GLR17"), [at_warn, format!("WARN {skip}")]);
        }

        #[test]
        fn the_transport_does_not_warn_about_a_later_read_of_a_node_that_has_a_next_size() {
            let capturing = install_log_capture();
            let nodes = nodes("GLR18", &[A]);
            nodes.set(A, |node| node.accepts = 100);
            nodes.slow(A);
            // The first read is cut while its request of 500 blocks is open: the node has a next size.
            assert!(nodes.read_cut_at(0, 0, 999, 2).is_none(), "the read was not cut");
            assert_eq!(nodes.next_size_of(0), Some(500));
            // The later read is refused for 500, 250 and 125 blocks, and answered for 62.
            nodes.read_on(0, 0, 999).unwrap();
            assert_eq!(nodes.sizes()[..6], [1000, 500, 500, 250, 125, 62]);
            assert_eq!(nodes.window(), CAP);
            assert_eq!(nodes.node_window_of(0), 62);
            if !capturing {
                return;
            }

            let text =
                "[GLR18] EVM RPC http://a.example:8545 (node 1 of 1) answered eth_getLogs with error -32005: limit \
                        exceeded";
            let at_debug = format!("DEBUG {text}");
            assert_eq!(error_lines_of("GLR18"), [
                format!("WARN {text}"),
                at_debug.clone(),
                at_debug.clone(),
                at_debug
            ]);
        }

        #[test]
        fn the_transport_warns_about_a_node_without_a_next_size_and_on_the_failover_path() {
            let capturing = install_log_capture();
            // A node that has no next size answers an error that is not a refusal of the range: every read asks the
            // whole window and is warned about.
            let nodes = nodes("GLR19", &[A]);
            nodes.set(A, |node| {
                node.accepts = 0;
                node.code = -32000;
                node.message = "header not found";
            });
            for _ in 0..2 {
                let text = nodes.read_on(0, 0, 999).expect_err("the read fails");
                assert!(
                    text.contains("header not found"),
                    "the node's answer is not in the failure"
                );
                assert_eq!(nodes.next_size_of(0), None);
            }
            assert_eq!(nodes.sizes(), [1000, 1000]);

            // The failover path with two nodes that refuse every range: every request of every node.
            let refusing = self::nodes("GLR19F", &[A, B]);
            refusing.set(A, |node| node.accepts = 0);
            refusing.set(B, |node| node.accepts = 0);
            assert_single_block_refusal(refusing.read(0, 999));
            let requests = refusing.asked().len();
            assert_eq!(requests, 2 * DESCENT.len());
            if !capturing {
                return;
            }

            let warned = "WARN [GLR19] EVM RPC http://a.example:8545 (node 1 of 1) answered eth_getLogs with error \
                          -32000: header not found";
            assert_eq!(error_lines_of("GLR19"), [warned, warned]);
            let lines = error_lines_of("GLR19F");
            assert_eq!(lines.len(), requests);
            assert!(
                lines.iter().all(|line| line.starts_with("WARN [GLR19F] EVM RPC ")),
                "a line of the failover path is not written at WARN"
            );
        }

        // ---- Another JSON-RPC error on a request that follows a refusal: the read writes the WARN line ----

        /// The text of the line that says that node `node` of `ticker` answered `eth_getLogs` with `error`.
        fn error_text(ticker: &str, node: &str, error: &str) -> String {
            format!("[{ticker}] EVM RPC {node} answered eth_getLogs with error {error}")
        }

        #[test]
        fn another_error_of_a_node_that_has_a_next_size_is_warned_about_by_the_read() {
            let capturing = install_log_capture();
            let nodes = nodes("GLR20", &[A, B]);
            assert_eq!(
                other_error_line(&nodes.direct[1], -32000, "header not found").unwrap(),
                "[GLR20] EVM RPC http://b.example:8545 (node 2 of 2) answered eth_getLogs with error -32000: header \
                 not found"
            );

            // Node A refuses 1000 blocks, which gives it a next size, and answers every request after that one with
            // an error that is no refusal of the range.
            nodes.set(A, |node| node.accepts = 0);
            nodes.answer_with_error_from(1, -32000, "header not found");
            for requests in [2, 3] {
                let text = nodes.read_on(0, 0, 999).expect_err("the read fails");
                assert!(
                    text.contains("header not found"),
                    "the node's answer is not in the failure"
                );
                assert!(
                    !text.contains(SINGLE_BLOCK_REFUSED),
                    "an error that is no refusal is reported as a refusal"
                );
                // The answer says nothing about the range: the next size stays, and so does `W`.
                assert_eq!(nodes.next_size_of(0), Some(500));
                assert_eq!(nodes.window(), CAP);
                assert!(!nodes.window.is_refusing(&nodes.name_of(0)));
                assert_eq!(nodes.asked().len(), requests);
            }
            // The first read asks 1000 and 500 blocks, the second starts from the next size.
            assert_eq!(nodes.sizes(), [1000, 500, 500]);
            if !capturing {
                return;
            }

            let node = "http://a.example:8545 (node 1 of 2)";
            let refused = error_text("GLR20", node, "-32005: limit exceeded");
            let other = error_text("GLR20", node, "-32000: header not found");
            let (other_at_debug, other_at_warn) = (format!("DEBUG {other}"), format!("WARN {other}"));
            // Each answer with the other error has the transport's line at DEBUG and one line of the read at WARN,
            // with the same text.
            assert_eq!(error_lines_of("GLR20"), [
                format!("WARN {refused}"),
                other_at_debug.clone(),
                other_at_warn.clone(),
                other_at_debug,
                other_at_warn.clone(),
            ]);
            assert_eq!(warn_lines_of("GLR20"), [
                format!("WARN {refused}"),
                other_at_warn.clone(),
                other_at_warn
            ]);
        }

        #[test]
        fn the_line_of_another_error_names_the_node_as_the_transport_does() {
            /// A node whose configured URL has a path.
            const K: &str = "http://k.example:8545/v3/NODEPATH";
            let capturing = install_log_capture();
            let nodes = nodes("GLR21", &[K]);
            nodes.set(K, |node| node.accepts = 0);
            // The message of the answer carries the configured URL, and its end has the form of the node's name
            // that the transport adds to the error it returns.
            nodes.answer_with_error_from(1, -32000, "no access to http://k.example:8545/v3/NODEPATH (node 7)");
            let text = nodes.read_on(0, 0, 999).expect_err("the read fails");
            assert!(
                text.contains("no access to "),
                "the node's answer is not in the failure"
            );
            assert_eq!(nodes.sizes(), [1000, 500]);
            assert_eq!(nodes.next_size_of(0), Some(500));
            if !capturing {
                return;
            }

            // Both lines carry the message as the node sent it, with the URL in its host-only form.
            let node = "http://k.example:8545 (node 1 of 1)";
            let other = error_text("GLR21", node, "-32000: no access to http://k.example:8545 (node 7)");
            let lines = error_lines_of("GLR21");
            assert_eq!(lines[1..], [format!("DEBUG {other}"), format!("WARN {other}")]);
            assert!(
                captured_log_lines()
                    .iter()
                    .filter(|line| line.contains("[GLR21] "))
                    .all(|line| !line.contains("NODEPATH")),
                "a line of the node carries the path of its URL"
            );
        }

        #[test]
        fn another_error_on_the_try_after_a_skip_is_warned_about_and_the_node_stays_skipped() {
            let capturing = install_log_capture();
            let nodes = nodes("GLR22", &[A]);
            nodes.set(A, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_099));
            assert_eq!(nodes.sizes(), [100, 50, 25, 12, 6, 3, 1]);
            assert_eq!(nodes.next_size_of(0), None);

            // The try after the skip time is answered with an error that is no refusal of the range.
            nodes.forget_asked();
            nodes.window.advance_skip_clock(SINGLE_BLOCK_SKIP_S);
            nodes.set(A, |node| {
                node.code = -32000;
                node.message = "header not found";
            });
            let text = nodes.read_on(0, 5_000, 5_099).expect_err("the read fails");
            assert!(
                text.contains("header not found"),
                "the node's answer is not in the failure"
            );
            assert!(
                !text.contains(SINGLE_BLOCK_REFUSED),
                "an error that is no refusal is reported as a refusal"
            );
            assert_eq!(nodes.ranges(), [(5_000, 5_000)]);
            assert!(nodes.window.is_refusing(&nodes.name_of(0)));
            assert_eq!(nodes.next_size_of(0), None);
            assert_eq!(nodes.window(), CAP);

            // The time of the skip did not start again: the next read makes the try at once, and the node that
            // answers it is no longer skipped.
            nodes.forget_asked();
            nodes.set(A, |node| node.accepts = ANY_RANGE);
            nodes.read_on(0, 5_000, 5_099).unwrap();
            assert_eq!(nodes.ranges(), [(5_000, 5_000), (5_001, 5_099)]);
            assert!(!nodes.window.is_refusing(&nodes.name_of(0)));
            if !capturing {
                return;
            }

            let node = "http://a.example:8545 (node 1 of 1)";
            let refused = error_text("GLR22", node, "-32005: limit exceeded");
            let other = error_text("GLR22", node, "-32000: header not found");
            let lines = error_lines_of("GLR22");
            // The seven requests of the descent, then the try: the transport's line at DEBUG and the line of the
            // read at WARN.
            assert_eq!(lines.len(), 9);
            assert_eq!(lines[7..], [format!("DEBUG {other}"), format!("WARN {other}")]);
            // The WARN lines of the node: the first refused request, the skip, and the other error of the try.
            let skip = first_skip_line(&nodes.direct[0], "error -32005: limit exceeded").unwrap();
            assert_eq!(warn_lines_of("GLR22"), [
                format!("WARN {refused}"),
                format!("WARN {skip}"),
                format!("WARN {other}")
            ]);
            let skipped_again = captured_log_lines()
                .iter()
                .filter(|line| {
                    line.contains("[GLR22] ") && line.contains(" refuses eth_getLogs for a single block again")
                })
                .count();
            assert_eq!(skipped_again, 0, "the other error of the try is logged as a refusal");
        }

        #[test]
        fn another_error_on_the_failover_path_has_the_lines_of_the_transport_only() {
            let capturing = install_log_capture();
            // Both nodes refuse 1000 blocks, then answer the requests of 500 blocks with an error that is no refusal
            // of the range.
            let nodes = nodes("GLR23", &[A, B]);
            nodes.set(A, |node| node.accepts = 0);
            nodes.set(B, |node| node.accepts = 0);
            nodes.answer_with_error_from(2, -32000, "header not found");
            let text = nodes.read(0, 999).expect_err("the read fails");
            assert!(
                text.contains("header not found"),
                "the node's answer is not in the failure"
            );
            assert_eq!(nodes.sizes(), [1000, 1000, 500, 500]);
            assert_eq!(nodes.window(), CAP);
            assert!(nodes.window.with_next_sizes(|sizes| sizes.is_empty()));
            if !capturing {
                return;
            }

            let (node_a, node_b) = (
                "http://a.example:8545 (node 1 of 2)",
                "http://b.example:8545 (node 2 of 2)",
            );
            let at_warn = |node: &str, error: &str| format!("WARN {}", error_text("GLR23", node, error));
            // One line per request, each written by the transport at WARN.
            let lines = [
                at_warn(node_a, "-32005: limit exceeded"),
                at_warn(node_b, "-32005: limit exceeded"),
                at_warn(node_a, "-32000: header not found"),
                at_warn(node_b, "-32000: header not found"),
            ];
            assert_eq!(error_lines_of("GLR23"), lines);
            assert_eq!(warn_lines_of("GLR23"), lines);
        }

        #[test]
        fn a_refusal_that_writes_a_next_size_is_logged_at_debug() {
            let capturing = install_log_capture();
            let nodes = nodes("GLR15", &[A, B, C]);
            assert_eq!(
                next_size_line(&nodes.direct[1], 1000, 500, "error -32005: limit exceeded").unwrap(),
                "[GLR15] http://b.example:8545 (node 2 of 3) refused eth_getLogs for 1000 blocks; its next request of \
                 a log read asks for 500 blocks: error -32005: limit exceeded"
            );

            nodes.set(B, |node| node.accepts = 300);
            nodes.read_on(1, 0, 999).unwrap();
            assert_eq!(nodes.sizes()[..3], [1000, 500, 250]);
            if capturing {
                let lines: Vec<String> = captured_log_lines()
                    .into_iter()
                    .filter(|line| line.contains("[GLR15] "))
                    .collect();
                let of_the_refusal = |covered: u64, next: u64| {
                    format!(
                        "DEBUG [GLR15] http://b.example:8545 (node 2 of 3) refused eth_getLogs for {covered} blocks; \
                         its next request of a log read asks for {next} blocks: error -32005: limit exceeded"
                    )
                };
                for expected in [of_the_refusal(1000, 500), of_the_refusal(500, 250)] {
                    assert_eq!(
                        lines.iter().filter(|line| **line == expected).count(),
                        1,
                        "the line of a refusal that writes a next size is not written exactly once at DEBUG"
                    );
                }
                let above_debug = lines
                    .iter()
                    .filter(|line| !line.starts_with("DEBUG ") && line.contains(" refused eth_getLogs for "))
                    .count();
                assert_eq!(above_debug, 0, "a line of a next size is written above DEBUG");
                // The answered size is the window of the node: its line is the one of a node's first reduction,
                // with the refusal the next size kept, and no line about a change of `W` is written.
                let accepted = "WARN [GLR15] http://b.example:8545 (node 2 of 3) refused an eth_getLogs block range; \
                                its window is now 250 blocks: error -32005: limit exceeded";
                assert_eq!(
                    lines.iter().filter(|line| **line == accepted).count(),
                    1,
                    "the line of the answered size is not written once with the refusal of the next size"
                );
                let about_w = lines
                    .iter()
                    .filter(|line| line.contains(" eth_getLogs window is ") && line.contains(" (was "))
                    .count();
                assert_eq!(about_w, 0, "a line about a change of the coin's window is written");
            }
        }
    }
}
