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
//! answered does not start the descent again. Each request of such a read is bounded by the per-node cutoff, and a
//! request that the cutoff ends goes on in the background until the node's exchange bound, where a late refusal of
//! its size still sets the node's next size (CRD ch.17, status note of 2026-12-19 after R17.8.2, items 1 and 2). For
//! log reads a node is serving or refused (item 3): a refused node is not asked on its own until a try after
//! [`REFUSED_RETRY_S`], and the failover path asks it for logs after every other node. The wait
//! for one of the node's own V1 payments to be spent searches forward from a cursor and leaves at its deadline
//! whatever the nodes answer. The search for the spend or the refund of a V1 payment scans from the tip downwards
//! and remembers, per payment, the blocks it has scanned (R17.8.3a). The log search of a node that is asked on its
//! own keeps the blocks that node answered without the event, per node and payment, and scans the unscanned blocks
//! from both ends in turn (status note of 2026-12-13 after R17.8.3a). A refused node is read through a filter while
//! that route is usable (status note of 2026-12-21 after R17.8.2; `filter_logs`).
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
//! - [`range_refusal`]: classifies a JSON-RPC error as a refusal of the range's size (R17.8.2); `lookback_failure`,
//!   `rate_limit_failure` and `logs_refusal` classify the answers that say the blocks are too old, that the node
//!   limits the rate or the number of requests, and that the node does not serve `eth_getLogs` (CRD ch.17, status
//!   note of 2026-12-19 after R17.8.2, items 3 and 4).
//! - `EthCoinImpl::logs_window`, `EthCoinImpl::log_window_end`, `EthCoinImpl::logs_querier`: the current `W`,
//!   the end of the window that starts at a block, and the owned handle that runs the bounded query
//!   (`EthCoin::logs_querier_on` over the provider of one node).
//! - `EthCoinImpl::node_logs_window`: the window of one node that is asked on its own.
//! - [`SINGLE_BLOCK_REFUSED`], [`LOGS_NOT_SERVED`], [`REFUSED_RETRY_S`]: the failure text of a read whose node
//!   refuses a single block, the failure text of a read whose node does not serve logs, and how long a refused node
//!   is not asked on its own.
//! - `EthCoin::wait_for_payment_spend`: the V1 spend wait (R17.8.3).
//! - [`FilterRoute`], [`FilterLogs`] and the rest of `filter_logs`: the reads of a refused node through a filter
//!   (CRD ch.17, status note of 2026-12-21 after R17.8.2).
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
//!   logged at WARN, unless the node has had its WARN line already, and every later one at INFO, in the transport's
//!   form of ticker, host and list position.
//! - A node is refused for log reads after it refused the size of a request of one block, or answered that it does
//!   not serve `eth_getLogs` (code -32601, or the method named with a phrase of `LOGS_REFUSAL_PHRASES`); on a direct
//!   read and on the failover path alike. A refused node gets no log request of a direct read for
//!   [`REFUSED_RETRY_S`] after its refusal; the first direct read after that asks it for one block, and one read at
//!   a time does so. The failover path asks a refused node for logs after every other node; the order of every other
//!   method is not touched. Any answered log request of the node, on the failover path or the try, makes it serving
//!   again. A refusal of more than one block never makes a node refused, and neither does an answer that says the
//!   blocks are pruned or too old, or that the node limits the rate or the number of requests (`RATE_LIMIT_PHRASES`,
//!   whatever the code): each is an ordinary failure, checked before the size phrases, that lowers no size. A bare
//!   "limit exceeded" stays a refusal of the size.
//! - A node's first WARN line in the session about its log reads is its only one: the line of its first smaller
//!   window or the line of its first refusal, whichever comes first. A later refusal is logged at DEBUG, a return to
//!   serving at INFO.
//! - Each request of a direct read is bounded by the per-node cutoff (`NODE_CUTOFF_S`), the read as a whole only by
//!   its caller. A request that the cutoff ends goes on in the background until its exchange ends (the node's own
//!   bound, 30 s after its start); at most one runs per node, and it ends when the coin instance that started it is
//!   removed and when the node stops. Only its refusal of the size of more than one block is used: it sets the
//!   node's next size.
//! - The next size of a node is kept only for the reads that ask one node on its own. It is written when the node
//!   refuses a range of more than one block, before the next request is sent, and it never changes `W`. A direct
//!   read of the node asks at most that size while it is below the window of the node. It ends when a request that
//!   covered at least that many blocks is answered (the size then becomes the window of the node when it is below
//!   that window), when it is no longer below the window of the node, or when the node refuses a single block; it
//!   has no time limit. An answered request that covered fewer blocks, because the rest of the range was shorter,
//!   changes neither the next size nor the window of the node. The descent of the failover path lives in one query;
//!   when the error the transport returns is that of a node that does not serve logs while another node of the same
//!   request refused the size of more than one block, the descent goes on from that refusal.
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
//!   label of the node whose answer it renders (CRD ch.35 R35.1.14), and the lines about a refused node are built
//!   in the transport's form of ticker, host and list position (R35.1.16).
//! - The transport's line of a node that answered `eth_getLogs` with a JSON-RPC error (CRD ch.35 R35.1.15) is
//!   written at DEBUG for a refusal of the size and for a refusal of logs, on a direct read and on the failover path,
//!   and at WARN for every other error.
//! - A refused node is read through a filter in place of `eth_getLogs` (CRD ch.17, status note of 2026-12-21 after
//!   R17.8.2, items 1 and 4), unless its filter route is not usable: by a direct read, which fails without a request
//!   only then; on the failover path, which still asks it last; and by the read that follows a try of one block that
//!   did not make the node serving. While that route is unknown or works, such a try is made at most once in
//!   [`REFUSED_RETRY_S`], counted from the start of the last one, however it ended; while it is not usable, a try that
//!   ended without an answer and without a refusal is made again by the next read. The route reads in the node's
//!   window and its descent like `eth_getLogs`; an answer through it never makes the node serving, and none of its
//!   errors makes the node refused again.

use super::alloy_compat::provider::{direct_node_line, provider_for_log_reads};
use super::alloy_compat::transport::{LogReadNodes, NODE_CUTOFF_S};
use super::alloy_compat::KdfProvider;
use super::*;
use crate::coin_work::CoinWork;
use crate::CoinsContext;
use alloy::rpc::json_rpc::{ErrorPayload, RpcError};
use alloy::transports::TransportResult;
use common::log::{debug, info, warn};
use futures::future::{abortable, AbortHandle, BoxFuture};
use std::collections::HashMap;
use std::future::Future as StdFuture;
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use std::sync::{PoisonError, Weak};

#[path = "eth_filter_logs.rs"] mod filter_logs;
use filter_logs::FilterLogState;
pub use filter_logs::FilterLogs;
pub(crate) use filter_logs::{FilterAnswer, FilterEnd, FilterRoute, FilterSend};

/// The JSON-RPC code a node answers when a request is too large (EIP-1474 "limit exceeded").
const LIMIT_EXCEEDED_CODE: i64 = -32005;

/// The phrases of an error message that name a block range or a limit (R17.8.2), lower case.
const REFUSAL_PHRASES: [&str; 5] = ["range", "limit", "too large", "exceed", "more than"];

/// The JSON-RPC code of a method the node does not have ("method not found"): an answer to `eth_getLogs` with it
/// says that the node does not serve logs (CRD ch.17, status note of 2026-12-19 after R17.8.2, item 3).
const METHOD_NOT_FOUND_CODE: i64 = -32601;

/// The name of the method as a lower-cased message names it.
const LOGS_METHOD_LOWER: &str = "eth_getlogs";

/// The phrases of an error message that, together with the name of the method, say that the node does not serve
/// `eth_getLogs` (the same item), lower case.
const LOGS_REFUSAL_PHRASES: [&str; 6] = [
    "not found",
    "does not exist",
    "not supported",
    "unsupported",
    "disabled",
    "not available",
];

/// The phrases of an error message that say that the blocks asked are pruned or too old (the same status note,
/// item 4), lower case.
const LOOKBACK_PHRASES: [&str; 5] = ["pruned", "missing trie node", "header not found", "too old", "ancient"];

/// The phrases of an error message that say that the node limits the rate or the number of requests (the same status
/// note, item 4, second paragraph), lower case. "throttl" covers "throttle", "throttled" and "throttling".
const RATE_LIMIT_PHRASES: [&str; 9] = [
    "rate limit",
    "rate-limit",
    "ratelimit",
    "request rate",
    "too many requests",
    "request count",
    "credits",
    "quota",
    "throttl",
];

/// The word that, together with one of [`HISTORY_GONE_PHRASES`], says that the blocks asked are too old.
const HISTORY_WORD: &str = "history";

/// See [`HISTORY_WORD`].
const HISTORY_GONE_PHRASES: [&str; 2] = ["not available", "unavailable"];

/// How long, in seconds, a node stays refused for log reads after its refusal before a direct read tries it again
/// with one block (CRD ch.17, status note of 2026-12-19 after R17.8.2, item 3).
pub(crate) const REFUSED_RETRY_S: u64 = 3_600;

/// The failure text of a log read whose request of one block a node refused for its size; the node's answer follows.
pub(crate) const SINGLE_BLOCK_REFUSED: &str = "the node refuses eth_getLogs for a single block";

/// The failure text of a log read of a node that does not serve `eth_getLogs`: a direct read of a refused node fails
/// with this text alone, without a request; a read whose node answered that it does not serve logs adds that answer.
pub(crate) const LOGS_NOT_SERVED: &str = "the node does not serve eth_getLogs";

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
    /// What the log reads know of each node that has been refused or has had its WARN line, under the name the
    /// transport gives it (ticker of the node list, host, list position), on the failover path and when the node is
    /// asked on its own (CRD ch.17, status note of 2026-12-19 after R17.8.2, items 3 and 5). A node stays here for
    /// the rest of the session. The lock is never held across an await.
    node_states: Mutex<HashMap<String, NodeLogState>>,
    /// The next size of each node that is asked on its own, under the name `node_states` knows it by: what the
    /// node's next request asks at most after its refusals of a range of more than one block, the smallest size
    /// they gave. It is written when a refusal is seen, so it outlives a read that is dropped before a smaller
    /// request is answered. It has no time limit. The lock is never held across an await.
    next_sizes: Mutex<HashMap<String, SmallerTry>>,
    /// The window of each node that is asked on its own, under the name `node_states` knows it by (CRD ch.17,
    /// status note of 2026-12-14 after R17.8.2, items 1 and 2): the smallest block count the node answered after a
    /// refusal of a larger range. A node is here from the first reduction of its window on, for the rest of the
    /// session; a node that is not here asks at most `W`. A value never grows and is never below 1; it is read as
    /// at most `W`. The lock is never held across an await.
    node_windows: Mutex<HashMap<String, u64>>,
    /// The nodes whose cut request runs in the background, each with the id of that request (CRD ch.17, status
    /// note of 2026-12-19 after R17.8.2, item 2): at most one per node. The lock is never held across an await.
    background: Mutex<HashMap<String, u64>>,
    /// The id of the next background request.
    next_background_id: AtomicU64,
    /// Seconds added to the clock that the refusal of a node reads. Only a test sets it.
    skip_clock_ahead_s: AtomicU64,
    /// In a test, the UNIX seconds that clock starts from, taken when it is first read: the clock then moves only
    /// when the test moves it, never with real time.
    #[cfg(test)]
    skip_clock_base_s: std::sync::OnceLock<u64>,
    /// The state of the filter route of each node that has been read through a filter, under the name `node_states`
    /// knows it by (CRD ch.17, status note of 2026-12-21 after R17.8.2, item 6). The lock is never held across an
    /// await.
    filter_states: Mutex<HashMap<String, FilterLogState>>,
    /// The slot of the filter route of each such node (item 7): a route holds it from before its first request until
    /// it ends. Only the map's lock is a `std` lock, never held across an await.
    filter_slots: Mutex<HashMap<String, Arc<futures::lock::Mutex<()>>>>,
    /// The cutoff of each request of a direct read, in place of [`NODE_CUTOFF_S`]. Only a test sets it.
    #[cfg(test)]
    request_cutoff: Mutex<Option<TestCutoff>>,
    /// The bound a test gives every route through a filter, in place of the time the transport names.
    #[cfg(test)]
    route_bound: Mutex<Option<TestBound>>,
    /// Told the name of the node whenever a background request has ended. Only a test sets it.
    #[cfg(test)]
    background_ended: Mutex<Option<futures::channel::mpsc::UnboundedSender<String>>>,
}

/// The cutoff a test gives each request of a direct read: a future that ends when the test says so.
#[cfg(test)]
#[derive(Clone)]
struct TestCutoff(Arc<dyn Fn() -> BoxFuture<'static, ()> + Send + Sync>);

#[cfg(test)]
impl fmt::Debug for TestCutoff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("TestCutoff") }
}

/// The bound a test gives a route through a filter: a future, made from the seconds the transport names, that ends when
/// the test says so.
#[cfg(test)]
#[derive(Clone)]
struct TestBound(Arc<dyn Fn(f64) -> BoxFuture<'static, ()> + Send + Sync>);

#[cfg(test)]
impl fmt::Debug for TestBound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("TestBound") }
}

/// What the log reads know of one node (CRD ch.17, status note of 2026-12-19 after R17.8.2, items 3 and 5).
#[derive(Debug, Default)]
struct NodeLogState {
    /// When (UNIX seconds) the node was last refused for log reads; `None` while it serves logs.
    refused_at: Option<u64>,
    /// Whether the node has been refused in this session.
    ever_refused: bool,
    /// Whether a direct read is making the try of the refused node.
    trying: bool,
    /// When (UNIX seconds) the last such try started; `None` before the first one (CRD ch.17, status note of 2026-12-21
    /// after R17.8.2, item 4).
    last_try_at: Option<u64>,
    /// Whether the node's one WARN line about its log reads has been written: the line of its first smaller window
    /// or of its first refusal.
    warned: bool,
}

/// The logs state of one node: serving, or refused since `refused_at` (UNIX seconds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NodeLogsState {
    pub(crate) refused_at: Option<u64>,
}

impl NodeLogsState {
    pub(crate) fn is_refused(&self) -> bool { self.refused_at.is_some() }
}

/// What a log read of a node that is asked on its own does first.
#[derive(Debug, PartialEq)]
enum DirectRead {
    /// The node serves logs: the read asks it as usual.
    Ask,
    /// The node is refused and no try of it is due, or another read is trying it: the read sends no `eth_getLogs`. It
    /// goes over the node's filter route, and fails without a request when that route is not usable.
    Skip,
    /// The node has been refused for [`REFUSED_RETRY_S`] and a try is due: this read tries it with a request of one
    /// block.
    Try,
}

/// The try of a refused node, while its request is under way. When it is dropped without an answer and without
/// a refusal (the read was cancelled, or its request failed in another way), the node stays refused. When its filter
/// route is not usable, the next direct read tries it; otherwise the next try is due [`REFUSED_RETRY_S`] after the
/// start of this one (CRD ch.17, status note of 2026-12-21 after R17.8.2, item 4).
struct RefusedTry {
    window: LogsWindow,
    node: String,
}

impl Drop for RefusedTry {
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

    fn with_node_states<R>(&self, f: impl FnOnce(&mut HashMap<String, NodeLogState>) -> R) -> R {
        let mut states = self.0.node_states.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut states)
    }

    /// The clock the refusal of a node reads, in UNIX seconds. In a test it stands still from its first reading on and
    /// moves only by [`Self::advance_skip_clock`].
    fn skip_clock_s(&self) -> u64 {
        #[cfg(not(test))]
        let base = now_ms() / 1000;
        #[cfg(test)]
        let base = *self.0.skip_clock_base_s.get_or_init(|| now_ms() / 1000);
        base.saturating_add(self.0.skip_clock_ahead_s.load(AtomicOrdering::SeqCst))
    }

    /// Moves the clock of the refusal forward by `seconds` (tests).
    #[cfg(test)]
    pub(crate) fn advance_skip_clock(&self, seconds: u64) {
        self.0.skip_clock_ahead_s.fetch_add(seconds, AtomicOrdering::SeqCst);
    }

    /// What a direct log read of `node` does first. A read that gets [`DirectRead::Try`] holds the node's try until
    /// it reports the outcome or calls [`Self::end_try`].
    ///
    /// A try is due [`REFUSED_RETRY_S`] after the refusal of the node; while the filter route of the node is unknown or
    /// works, also only that long after the start of the last try, however that try ended (CRD ch.17, status note of
    /// 2026-12-21 after R17.8.2, item 4).
    fn begin_direct_read(&self, node: &str) -> DirectRead {
        let now = self.skip_clock_s();
        // Read before the lock of the node states is taken: the two locks are never held together.
        let filter_not_usable = matches!(self.filter_logs(node), FilterLogs::NotUsable { .. });
        let within_hour_of = |at: u64| now.saturating_sub(at) < REFUSED_RETRY_S;
        self.with_node_states(|states| match states.get_mut(node) {
            Some(NodeLogState {
                refused_at: Some(refused_at),
                trying,
                last_try_at,
                ..
            }) => {
                let tried_within_hour = !filter_not_usable && last_try_at.is_some_and(within_hour_of);
                if *trying || within_hour_of(*refused_at) || tried_within_hour {
                    DirectRead::Skip
                } else {
                    *trying = true;
                    *last_try_at = Some(now);
                    DirectRead::Try
                }
            },
            _ => DirectRead::Ask,
        })
    }

    /// Whether `node` is refused for log reads (CRD ch.17, status note of 2026-12-19 after R17.8.2, item 3).
    fn is_refused(&self, node: &str) -> bool {
        self.with_node_states(|states| states.get(node).is_some_and(|state| state.refused_at.is_some()))
    }

    /// The logs state of `node`, serving or refused since a time (CRD ch.17, status note of 2026-12-19 after R17.8.2,
    /// item 3), as the record of what a node can do for a swap reads it (CRD ch.35, status note of 2026-12-19 after
    /// T35.56, item 1).
    pub(crate) fn logs_state(&self, node: &str) -> NodeLogsState {
        NodeLogsState {
            refused_at: self.with_node_states(|states| states.get(node).and_then(|state| state.refused_at)),
        }
    }

    /// The window of `node` while the window of the coin is `w`, when the node has one of its own (CRD ch.17, status
    /// note of 2026-12-14 after R17.8.2, items 1 and 2): read as at most `w`. `None` while it has none.
    pub(crate) fn own_node_window(&self, node: &str, w: u64) -> Option<u64> {
        self.with_node_windows(|windows| windows.get(node).map(|own| (*own).min(w)))
    }

    /// Makes `node` refused for log reads as an answer of it would (tests).
    #[cfg(test)]
    pub(crate) fn refuse_node_for_test(&self, node: &str) { self.refuse_node(node, "error -32601: method not found"); }

    /// Makes `node` refused for log reads from now on, for a direct read or on the failover path (the same status
    /// note, item 3), and writes the line of the refusal (item 5): at WARN the first time in the session, unless the
    /// node has had its one WARN line already, else at DEBUG. `answer` is the node's answer without the node's name.
    fn refuse_node(&self, node: &str, answer: &str) {
        let now = self.skip_clock_s();
        let warn = self.with_node_states(|states| {
            let state = states.entry(node.to_owned()).or_default();
            let warn = !state.ever_refused && !state.warned;
            state.refused_at = Some(now);
            state.ever_refused = true;
            state.trying = false;
            state.warned |= warn;
            warn
        });
        if warn {
            warn!("{}", refused_line(node, answer));
        } else {
            debug!("{}", refused_again_line(node, answer));
        }
    }

    /// `node` answered a log request: on the failover path, or the try of a direct read. A refused node serves logs
    /// again, which is logged at INFO (the same status note, items 3 and 5); a node that serves logs stays as it is.
    fn serves_again(&self, node: &str) {
        let was_refused = self.with_node_states(|states| match states.get_mut(node) {
            Some(state) if state.refused_at.is_some() => {
                state.refused_at = None;
                state.trying = false;
                true
            },
            _ => false,
        });
        if was_refused {
            info!("{}", serves_again_line(node));
        }
    }

    /// Ends the try of `node`; whether the node is refused does not change.
    fn end_try(&self, node: &str) {
        self.with_node_states(|states| {
            if let Some(state) = states.get_mut(node) {
                state.trying = false;
            }
        });
    }

    /// Whether the line of the first reduction of the window of `node` is its one WARN line (the same status note,
    /// item 5): `true`, and from now on `false`, unless the node has had its WARN line already.
    fn take_warning(&self, node: &str) -> bool {
        self.with_node_states(|states| {
            let state = states.entry(node.to_owned()).or_default();
            !std::mem::replace(&mut state.warned, true)
        })
    }

    /// Whether `node` is refused (tests).
    #[cfg(test)]
    fn is_refusing(&self, node: &str) -> bool { self.is_refused(node) }

    /// The cutoff of one request of a direct read: [`NODE_CUTOFF_S`] (CRD ch.17, status note of 2026-12-19 after
    /// R17.8.2, item 1), or the cutoff a test gives.
    fn request_cutoff(&self) -> BoxFuture<'static, ()> {
        #[cfg(test)]
        {
            let given = self
                .0
                .request_cutoff
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(TestCutoff(cutoff)) = given {
                return cutoff();
            }
        }
        Box::pin(Timer::sleep(NODE_CUTOFF_S))
    }

    /// Gives every request of a direct read the cutoff `cutoff` makes (tests).
    #[cfg(test)]
    pub(crate) fn set_request_cutoff(&self, cutoff: impl Fn() -> BoxFuture<'static, ()> + Send + Sync + 'static) {
        *self.0.request_cutoff.lock().unwrap_or_else(PoisonError::into_inner) = Some(TestCutoff(Arc::new(cutoff)));
    }

    /// The bound of a whole route through a filter (CRD ch.17, status note of 2026-12-21 after R17.8.2, item 2): `secs`
    /// seconds from now, or the bound a test gives.
    fn route_bound(&self, secs: f64) -> BoxFuture<'static, ()> {
        #[cfg(test)]
        {
            let given = self
                .0
                .route_bound
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(TestBound(bound)) = given {
                return bound(secs);
            }
        }
        Box::pin(Timer::sleep(secs))
    }

    /// Gives every route through a filter the bound `bound` makes from the seconds the transport names (tests).
    #[cfg(test)]
    fn set_route_bound(&self, bound: impl Fn(f64) -> BoxFuture<'static, ()> + Send + Sync + 'static) {
        *self.0.route_bound.lock().unwrap_or_else(PoisonError::into_inner) = Some(TestBound(Arc::new(bound)));
    }

    /// The ends of the background requests from now on, each as the name of its node (tests).
    #[cfg(test)]
    fn background_ends(&self) -> futures::channel::mpsc::UnboundedReceiver<String> {
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        *self.0.background_ended.lock().unwrap_or_else(PoisonError::into_inner) = Some(sender);
        receiver
    }

    /// Whether a background request of `node` runs (tests).
    #[cfg(test)]
    fn has_background(&self, node: &str) -> bool {
        self.0
            .background
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(node)
    }

    /// A background request of `node` is to start (CRD ch.17, status note of 2026-12-19 after R17.8.2, item 2): its
    /// id, or `None` when one of `node` runs already.
    fn begin_background(&self, node: &str) -> Option<u64> {
        let mut background = self.0.background.lock().unwrap_or_else(PoisonError::into_inner);
        if background.contains_key(node) {
            return None;
        }
        let id = self.0.next_background_id.fetch_add(1, AtomicOrdering::SeqCst);
        background.insert(node.to_owned(), id);
        Some(id)
    }

    /// The background request `id` of `node` has ended.
    fn end_background(&self, node: &str, id: u64) {
        {
            let mut background = self.0.background.lock().unwrap_or_else(PoisonError::into_inner);
            if background.get(node) == Some(&id) {
                background.remove(node);
            }
        }
        #[cfg(test)]
        if let Some(ended) = &*self.0.background_ended.lock().unwrap_or_else(PoisonError::into_inner) {
            ended.unbounded_send(node.to_owned()).ok();
        }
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

/// Whether a JSON-RPC error message says that the blocks asked are pruned or too old (CRD ch.17, status note of
/// 2026-12-19 after R17.8.2, item 4): it names "pruned", "missing trie node", "header not found", "too old" or
/// "ancient", or the word "history" together with "not available" or "unavailable". Such an answer is an ordinary
/// failure of its request. It is checked before [`range_refusal`], so a message that also names a range is no
/// refusal of the size, and before [`logs_refusal`].
pub(crate) fn lookback_failure(message: &str) -> bool {
    let lower = without_node_suffix(message).to_lowercase();
    LOOKBACK_PHRASES.iter().any(|phrase| lower.contains(phrase))
        || (lower.contains(HISTORY_WORD) && HISTORY_GONE_PHRASES.iter().any(|phrase| lower.contains(phrase)))
}

/// Whether a JSON-RPC error message says that the node limits the rate or the number of requests (CRD ch.17, status
/// note of 2026-12-19 after R17.8.2, item 4, second paragraph): it names one of [`RATE_LIMIT_PHRASES`], whatever the
/// code. Such an answer is an ordinary failure of its request: it neither lowers a size nor makes the node refused. It
/// is checked before [`range_refusal`], so "request rate exceeded" under -32005 is no refusal of the size, while a
/// bare "limit exceeded" still is, and before [`logs_refusal`].
pub(crate) fn rate_limit_failure(message: &str) -> bool {
    let lower = without_node_suffix(message).to_lowercase();
    RATE_LIMIT_PHRASES.iter().any(|phrase| lower.contains(phrase))
}

/// Whether a JSON-RPC error answered to `eth_getLogs` says that the node does not serve that method (CRD ch.17,
/// status note of 2026-12-19 after R17.8.2, item 3): its code is -32601, or its message names the method together
/// with "not found", "does not exist", "not supported", "unsupported", "disabled" or "not available".
pub(crate) fn logs_refusal(code: i64, message: &str) -> bool {
    let lower = without_node_suffix(message).to_lowercase();
    code == METHOD_NOT_FOUND_CODE
        || (lower.contains(LOGS_METHOD_LOWER) && LOGS_REFUSAL_PHRASES.iter().any(|phrase| lower.contains(phrase)))
}

/// What a JSON-RPC error answered to `eth_getLogs` says, in the order the classes are checked.
#[derive(Debug, PartialEq)]
enum LogsError {
    /// The blocks asked are pruned or too old ([`lookback_failure`]): an ordinary failure.
    Lookback,
    /// The node limits the rate or the number of requests ([`rate_limit_failure`]): an ordinary failure.
    RateLimited,
    /// A refusal of the request's size ([`range_refusal`]).
    Size(RangeRefusal),
    /// The node does not serve `eth_getLogs` ([`logs_refusal`]).
    NotServed,
    /// Any other error: an ordinary failure.
    Other,
}

fn classify_logs_error(code: i64, message: &str) -> LogsError {
    if lookback_failure(message) {
        return LogsError::Lookback;
    }
    if rate_limit_failure(message) {
        return LogsError::RateLimited;
    }
    if let Some(refusal) = range_refusal(code, message) {
        return LogsError::Size(refusal);
    }
    if logs_refusal(code, message) {
        return LogsError::NotServed;
    }
    LogsError::Other
}

impl LogsError {
    /// Whether the answer makes its node refused for log reads, when the request covered `covered` blocks (CRD ch.17,
    /// status note of 2026-12-19 after R17.8.2, items 3 and 4): a refusal of logs, or a refusal of the size of one
    /// block. A refusal of the size of more than one block only lowers the node's size.
    fn refuses_node(&self, covered: u64) -> bool {
        match self {
            LogsError::NotServed => true,
            LogsError::Size(_) => covered <= 1,
            LogsError::Lookback | LogsError::RateLimited | LogsError::Other => false,
        }
    }
}

/// The size a request tries after `refusal` of a request of `covered` blocks (the status note of 2026-12-11 after
/// R17.8.2, item 1): the block count the refusal names when that is below `covered`, otherwise half of `covered`.
fn size_after(refusal: &RangeRefusal, covered: u64) -> u64 {
    match refusal.named_blocks {
        Some(named) if named < covered => named,
        _ => covered / 2,
    }
}

/// What the `eth_getLogs` request of a log read tells the transport that carries it, and learns from it (CRD ch.17,
/// status note of 2026-12-19 after R17.8.2, items 3 and 5).
#[derive(Debug)]
struct LogRequest {
    window: LogsWindow,
    /// How many blocks the request covers.
    covered: u64,
    /// Whether the request goes over the failover path, where the answers of the nodes change their state. A read
    /// of one node on its own handles the answer of its node itself.
    failover: bool,
    /// On the failover path, the smallest size that a refusal of the size of more than one block gave in this
    /// request, whichever node's error the transport returns. The lock is never held across an await.
    size_refused: Mutex<Option<SmallerTry>>,
    /// Whether the request failed with the failure of a node that was read through a filter (CRD ch.17, status note of
    /// 2026-12-21 after R17.8.2, item 4).
    failed_through_filter: AtomicBool,
    /// Where the uninstall of a read through a filter is registered (CRD ch.17, status note of 2026-12-21 after
    /// R17.8.2, item 2).
    owner: Option<BackgroundOwner>,
    /// For a read of one node on its own: the filter route its next request goes over, when the read has taken one.
    /// The lock is never held across an await.
    route: Mutex<Option<FilterRoute>>,
}

impl LogRequest {
    fn new(window: &LogsWindow, covered: u64, failover: bool, owner: Option<BackgroundOwner>) -> LogRequest {
        LogRequest {
            window: window.clone(),
            covered,
            failover,
            size_refused: Mutex::new(None),
            failed_through_filter: AtomicBool::new(false),
            owner,
            route: Mutex::new(None),
        }
    }

    /// The next request of this read of one node goes over `route` (or as it is, for `None`).
    fn set_route(&self, route: Option<FilterRoute>) {
        *self.route.lock().unwrap_or_else(PoisonError::into_inner) = route;
    }

    /// The smallest size a node gave on the failover path in this request by refusing the size of more than one
    /// block, with that refusal.
    fn take_size_refused(&self) -> Option<SmallerTry> {
        self.size_refused.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    /// [`LogRequest::take_size_refused`] when the request failed with the failure of a node read through a filter,
    /// whatever that failure was: it says nothing about the range (CRD ch.17, status note of 2026-12-21 after R17.8.2,
    /// item 4).
    fn take_size_refused_behind_filter(&self) -> Option<SmallerTry> {
        self.failed_through_filter
            .load(AtomicOrdering::SeqCst)
            .then(|| self.take_size_refused())
            .flatten()
    }

    /// Keeps the size after the error answer `code` and `message` of a node on the failover path, when the answer is a
    /// refusal of the size of more than one block and no node of the request gave a smaller size.
    fn note_size_refused(&self, error: &LogsError, code: i64, message: &str) {
        if let (true, LogsError::Size(refusal)) = (self.failover && self.covered > 1, error) {
            let blocks = size_after(refusal, self.covered);
            let mut kept = self.size_refused.lock().unwrap_or_else(PoisonError::into_inner);
            if kept.as_ref().is_none_or(|kept| blocks < kept.blocks) {
                *kept = Some(SmallerTry {
                    blocks,
                    answer: format!("error {}: {}", code, without_node_suffix(message)),
                });
            }
        }
    }
}

impl LogReadNodes for LogRequest {
    fn is_refused(&self, node: &str) -> bool { self.failover && self.window.is_refused(node) }

    fn answered(&self, node: &str) {
        if self.failover {
            self.window.serves_again(node);
        }
    }

    fn error_answered(&self, node: &str, code: i64, message: &str) -> bool {
        let error = classify_logs_error(code, message);
        if self.failover && error.refuses_node(self.covered) {
            let answer = format!("error {}: {}", code, without_node_suffix(message));
            self.window.refuse_node(node, &answer);
        }
        self.note_size_refused(&error, code, message);
        matches!(error, LogsError::Size(_) | LogsError::NotServed)
    }

    /// On the failover path, a refused node is read through a filter when its turn comes, unless that route is not
    /// usable; a node that serves logs never is (CRD ch.17, status note of 2026-12-21 after R17.8.2, items 1 and 4).
    /// A read of one node on its own hands over the route it has taken for its request.
    fn filter_route(&self, node: &str) -> Option<FilterRoute> {
        if self.failover {
            if !self.window.is_refused(node) {
                return None;
            }
            self.window.begin_filter_route(node, self.owner.clone())
        } else {
            self.route.lock().unwrap_or_else(PoisonError::into_inner).take()
        }
    }

    fn filter_error_answered(&self, code: i64, message: &str) {
        self.note_size_refused(&classify_logs_error(code, message), code, message);
    }

    fn failed_through_filter(&self) { self.failed_through_filter.store(true, AtomicOrdering::SeqCst); }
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

    /// An owned handle that runs bounded `eth_getLogs` queries of this coin over its failover provider. The uninstall
    /// of a read through a filter is work of the coin registered under this coin's ticker (CRD ch.17, status note of
    /// 2026-12-21 after R17.8.2, item 2).
    pub(crate) fn logs_querier(&self) -> LogsQuerier {
        LogsQuerier::failover(
            self.alloy_provider(),
            self.logs_window.clone(),
            self.logs_block_range,
            self.ticker.clone(),
        )
        .with_owner(BackgroundOwner::of_ticker(self.ctx.clone(), self.ticker.clone()))
    }
}

impl EthCoin {
    /// Like [`EthCoinImpl::logs_querier`] over `provider`, the provider of one node addressed on its own: its queries
    /// ask at most the window of that node, which is at most the coin's window `W`, and never change `W` (CRD
    /// ch.17, status note of 2026-12-14 after R17.8.2, items 1 and 4); a refused node, as the coin's window state
    /// remembers it, is read through its filter route, or skipped while that route is not usable, and the node's
    /// window and its next size after a refusal of a larger range are kept there.
    /// A request that the per-node cutoff ends goes on in the background as work of this coin instance (the status
    /// note of 2026-12-19 after R17.8.2, item 2).
    pub(crate) fn logs_querier_on(&self, provider: KdfProvider) -> LogsQuerier {
        LogsQuerier::direct(
            provider,
            self.logs_window.clone(),
            self.logs_block_range,
            self.ticker.clone(),
        )
        .with_owner(BackgroundOwner::of(self))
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
    /// The name of the node in the window state, for a querier over the provider of one node addressed on its own;
    /// `None` on the failover path.
    node: Option<String>,
    /// Where a request of a querier over one node's provider that the cutoff ends is registered as background work;
    /// `None`: it runs unregistered, until its exchange ends.
    owner: Option<BackgroundOwner>,
}

/// Where the background request of a direct read is registered, so that it ends when the coin instance that started
/// it is removed and when the node stops (CRD ch.17, status note of 2026-12-19 after R17.8.2, item 2). The uninstall of
/// a read through a filter is registered the same way (the status note of 2026-12-21 after R17.8.2, item 2).
#[derive(Clone)]
pub(crate) struct BackgroundOwner {
    /// The node, whose stop ends the request.
    ctx: MmWeak,
    coin: OwnerCoin,
}

impl fmt::Debug for BackgroundOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("BackgroundOwner") }
}

/// The coin instance whose removal ends a background request.
#[derive(Clone)]
enum OwnerCoin {
    /// The instance that cut the request; the request is work of the instance while it is the registered instance
    /// of its ticker.
    Instance(Weak<EthCoinImpl>),
    /// The instance that is registered under this ticker when the work starts: the owner of a read over the coin's
    /// failover provider, which holds no handle of its instance.
    Ticker(String),
    /// The work of an instance that a test gives.
    #[cfg(test)]
    Work(Arc<CoinWork>),
}

/// Where a background request is registered while it runs: it is released from there when it has ended.
pub(crate) struct Registration {
    work: Arc<CoinWork>,
    ctx: MmWeak,
}

impl BackgroundOwner {
    /// The owner of work of `coin`: the work ends when the instance is removed and when the node stops. The probe of
    /// what each node can do for a swap is such work too (CRD ch.35, status note of 2026-12-19 after T35.56, item 3).
    pub(crate) fn of(coin: &EthCoin) -> BackgroundOwner {
        BackgroundOwner {
            ctx: coin.ctx.clone(),
            coin: OwnerCoin::Instance(Arc::downgrade(&coin.0)),
        }
    }

    /// The owner of work of the instance that is registered under `ticker` on the node `ctx` when the work starts.
    pub(crate) fn of_ticker(ctx: MmWeak, ticker: String) -> BackgroundOwner {
        BackgroundOwner {
            ctx,
            coin: OwnerCoin::Ticker(ticker),
        }
    }

    /// The owner of work registered with `work`, in place of a registered instance, on the node `ctx` (tests).
    #[cfg(test)]
    pub(crate) fn of_work(ctx: MmWeak, work: Arc<CoinWork>) -> BackgroundOwner {
        BackgroundOwner {
            ctx,
            coin: OwnerCoin::Work(work),
        }
    }

    /// Registers the background request `handle` with the work of its coin instance and with the node, so that the
    /// removal of the instance and the stop of the node abort it. `None` when the request is not to run: the node
    /// is gone or stopping, or the instance is not the registered instance of its ticker (it was removed).
    pub(crate) async fn register(&self, handle: &AbortHandle) -> Option<Registration> {
        let work = match &self.coin {
            OwnerCoin::Instance(coin) => {
                let coin = EthCoin(coin.upgrade()?);
                super::eth_look_after_send::registered_work(&self.ctx, &coin).await?
            },
            OwnerCoin::Ticker(ticker) => {
                let ctx = MmArc::from_weak(&self.ctx)?;
                let coins_ctx = CoinsContext::from_ctx(&ctx).ok()?;
                let coins = coins_ctx.coins.lock().await;
                coins.registered().work(ticker).cloned()?
            },
            #[cfg(test)]
            OwnerCoin::Work(work) => work.clone(),
        };
        let ctx = MmArc::from_weak(&self.ctx)?;
        if ctx.is_stopping() {
            return None;
        }
        work.add(handle.clone());
        ctx.abort_handlers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(handle.clone());
        // A stop that drained the handlers before this one was added does not abort it: it is aborted here.
        if ctx.is_stopping() {
            handle.abort();
        }
        Some(Registration {
            work,
            ctx: self.ctx.clone(),
        })
    }
}

impl Registration {
    /// Releases the handle of a background request that has ended, from the work of its instance and from the node.
    pub(crate) fn release(&self, handle: &AbortHandle) {
        self.work.release(handle);
        if let Some(ctx) = MmArc::from_weak(&self.ctx) {
            // `release` has aborted the handle; an aborted handle has nothing left to end.
            ctx.abort_handlers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|kept| !kept.is_aborted());
        }
    }
}

/// The request of a direct read, as it goes on in the background after the cutoff.
type LogsRequest = Pin<Box<dyn StdFuture<Output = TransportResult<Vec<Log>>> + Send>>;

/// How one request of a direct read ended.
enum DirectEnd {
    /// The node answered, or the exchange failed.
    Ended(TransportResult<Vec<Log>>),
    /// The per-node cutoff ended the request for this read; it goes on in the background.
    Cut,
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

/// The line of the first refusal of `node` in a session, written at WARN unless the node has had its one WARN line
/// already (CRD ch.17, status note of 2026-12-19 after R17.8.2, items 3 and 5): `[<ticker>] <host> (node <i> of
/// <n>) does not serve eth_getLogs; ...: <answer>`. `node` is the node's name in the window state, `answer` the
/// node's answer without the node's name.
fn refused_line(node: &str, answer: &str) -> String {
    format!(
        "{node} does not serve eth_getLogs; it is asked for logs after the other nodes, and on its own again after {} \
         minutes: {answer}",
        REFUSED_RETRY_S / 60
    )
}

/// The DEBUG line of every later refusal of `node` (the same items).
fn refused_again_line(node: &str, answer: &str) -> String {
    format!(
        "{node} does not serve eth_getLogs again; it stays refused for another {} minutes: {answer}",
        REFUSED_RETRY_S / 60
    )
}

/// The INFO line of a refused `node` that answered a log request and serves logs again (the same items).
fn serves_again_line(node: &str) -> String { format!("{node} answered eth_getLogs; it serves log reads again") }

/// Keeps the size the refusal `payload` (whose class is `refusal`) of a request of `covered` blocks gives as the
/// next size of `node`, the node of `provider`, which is asked on its own (CRD ch.17, status note of 2026-12-11
/// after R17.8.2, items 1 and 6), with its DEBUG line. The answer is that size.
fn keep_next_size(
    window: &LogsWindow,
    node: &str,
    provider: &KdfProvider,
    covered: u64,
    payload: &ErrorPayload,
    refusal: &RangeRefusal,
) -> u64 {
    let blocks = size_after(refusal, covered);
    window.set_next_size(node, SmallerTry {
        blocks,
        answer: format!("error {}: {}", payload.code, payload.message),
    });
    let answer = format!("error {}: {}", payload.code, without_node_suffix(&payload.message));
    if let Some(line) = next_size_line(provider, covered, blocks, &answer) {
        debug!("{}", line);
    }
    blocks
}

/// What the end of a background request of `node` may change (CRD ch.17, status note of 2026-12-19 after R17.8.2,
/// item 2): a refusal of the size of more than one block sets the node's next size. Any other end changes nothing.
fn note_late_end(
    window: &LogsWindow,
    node: &str,
    provider: &KdfProvider,
    covered: u64,
    end: TransportResult<Vec<Log>>,
) {
    let Err(RpcError::ErrorResp(payload)) = end else {
        return;
    };
    if let LogsError::Size(refusal) = classify_logs_error(payload.code, &payload.message) {
        if covered > 1 {
            keep_next_size(window, node, provider, covered, &payload, &refusal);
        }
    }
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
            owner: None,
        }
    }

    /// A querier over the provider of one node addressed on its own. The node is remembered under the name the
    /// transport gives it (the ticker of the node list, the host and the list position), which a token and its
    /// platform have in common. A request that the per-node cutoff ends goes on in the background unregistered,
    /// until its exchange ends, unless [`Self::with_owner`] gives it an owner.
    fn direct(provider: KdfProvider, window: LogsWindow, cap: u64, ticker: String) -> LogsQuerier {
        let node = direct_node_line(&provider, "", "");
        LogsQuerier {
            provider,
            window,
            cap,
            ticker,
            node,
            owner: None,
        }
    }

    /// This querier, whose background requests are registered with `owner`.
    fn with_owner(mut self, owner: BackgroundOwner) -> LogsQuerier {
        self.owner = Some(owner);
        self
    }

    /// The logs of `address` whose first topic is `topic`, from block `from` to block `to`, both inclusive
    /// (R17.8.1). The range is searched as consecutive windows of at most `W` blocks; a querier over one node's
    /// provider asks at most the window of that node, which is at most `W` (CRD ch.17, status note of 2026-12-14
    /// after R17.8.2, item 1).
    ///
    /// A window that a node refuses for its size is tried again at once with a smaller range: at most the block
    /// count the refusal names when that is below the refused range, else at most half of the refused range. On
    /// the failover path the size that is answered becomes `W` when it is below `W` (R17.8.2). Any other failure
    /// is returned; an answer that says the blocks asked are pruned or too old ([`lookback_failure`]) is such a
    /// failure, whatever else it names (the status note of 2026-12-19 after R17.8.2, item 4).
    ///
    /// A querier over one node's provider never changes `W` (the status note of 2026-12-14, item 4). It keeps that
    /// smaller size in the coin's window state, as the node's next size, from the moment the refusal is seen, so the
    /// descent goes on in the next read when this one ends before a smaller request is answered, and the size that
    /// is answered becomes the window of the node (items 1 to 3):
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
    /// Each request of a querier over one node's provider is bounded by the per-node cutoff [`NODE_CUTOFF_S`]; the
    /// read as a whole is bounded only by its caller (the status note of 2026-12-19 after R17.8.2, item 1). A
    /// request that the cutoff ends fails the read, and goes on in the background until its exchange ends, at most
    /// [`DIRECT_NODE_TIMEOUT_S`](super::alloy_compat::transport::DIRECT_NODE_TIMEOUT_S) after its start: at most one
    /// per node, ended when the coin instance is removed or the node stops. When the node then refuses the size of
    /// more than one block, the size that refusal gives becomes the node's next size; any other end changes nothing
    /// (item 2).
    ///
    /// A node is refused for log reads after it refused the size of a request of one block, or answered that it does
    /// not serve `eth_getLogs` ([`logs_refusal`]), on either path (item 3). A read of one node on its own fails
    /// without a request while its node is refused, and after [`REFUSED_RETRY_S`] it asks the node for one block
    /// first, one read at a time; an answer makes the node serve logs again, a refusal keeps it refused for another
    /// [`REFUSED_RETRY_S`]. The failover path asks refused nodes after the others, and a node that answers there
    /// serves logs again.
    ///
    /// The transport's line of a node that answered with a refusal of the size or of `eth_getLogs` (CRD ch.35
    /// R35.1.15) is written at DEBUG, on both paths; the line of any other JSON-RPC error stays at WARN. A node has
    /// one WARN line about its log reads in the session: the line of its first smaller window or of its first
    /// refusal, whichever comes first; the later lines of the kind are written at INFO (window) or DEBUG (refusal),
    /// and the line of a refused node that serves logs again at INFO (item 5).
    ///
    /// A refused node is read through a filter in place of `eth_getLogs` while its filter route is usable (the status
    /// note of 2026-12-21 after R17.8.2, items 1 and 4): a read of the node on its own does so instead of failing
    /// without a request, and the failover path does so when it comes to the node last. The read that tries a refused
    /// node with one block after [`REFUSED_RETRY_S`] goes on through the filter route when the try does not make the
    /// node serving; while that route is unknown or works, one read in [`REFUSED_RETRY_S`] makes such a try, and the
    /// others go straight to the filter. The route asks the node's window and goes on with its descent after a refusal
    /// of more than one block, as `eth_getLogs` does; any other failure of it ends the read, and none makes the node
    /// refused again.
    ///
    /// # Errors
    ///
    /// A request failed, the cutoff ended a request of one node's provider, a request of one block was refused (the
    /// text then carries [`SINGLE_BLOCK_REFUSED`]), the node does not serve `eth_getLogs`, or the node of a querier
    /// over one node's provider is refused and its filter route is not usable or failed (all three
    /// [`LOGS_NOT_SERVED`]). `W` is unchanged by any of them.
    pub(crate) async fn get_logs(self, topic: H256, address: Address, from: u64, to: u64) -> Result<Vec<Log>, String> {
        use crate::eth::alloy_compat::assert_send_future;
        use alloy::providers::Provider;

        // Whether the requests of a read of one node on its own go over the filter route: its node is refused (CRD
        // ch.17, status note of 2026-12-21 after R17.8.2, items 1 and 4).
        let mut through_filter = false;
        // The failure of the try of a refused node, when the try did not make it serving.
        let mut try_failure: Option<String> = None;
        let mut refused_try = match &self.node {
            Some(node) => match self.window.begin_direct_read(node) {
                DirectRead::Ask => None,
                DirectRead::Skip => {
                    through_filter = true;
                    None
                },
                DirectRead::Try => Some(RefusedTry {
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
        // The provider of the requests of a direct read: its transport writes the line of a refusal at DEBUG and
        // changes no node state; the read handles the answer of its node itself, and hands it the filter route of a
        // request that goes over one.
        let direct_reads = Arc::new(LogRequest::new(&self.window, 0, false, self.owner.clone()));
        let direct_provider = self.node.as_ref().map(|_| {
            provider_for_log_reads(&self.provider, direct_reads.clone()).unwrap_or_else(|| self.provider.clone())
        });
        let mut logs = Vec::new();
        let mut start = from;
        // The descent of the failover path, which lives in this query. A node that is asked on its own keeps its
        // descent in the window state instead.
        let mut smaller: Option<SmallerTry> = None;
        while start <= to {
            let window = effective_window(&self.window, self.cap);
            let size = match (&refused_try, &self.node, &smaller) {
                // The try of a refused node asks for the first block of the range only.
                (Some(_), _, _) => 1,
                // A direct read asks at most the window of its node, and starts from the next size the node has when
                // that is below it.
                (None, Some(node), _) => {
                    let of_node = self.window.node_window(node, window);
                    self.window.next_size(node, of_node).unwrap_or(of_node)
                },
                (None, None, Some(smaller)) => smaller.blocks.min(window),
                (None, None, None) => window,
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
            // The request of the failover path, which learns the refusals of the size of every node it asks.
            let mut on_failover: Option<Arc<LogRequest>> = None;
            let outcome = match (&self.node, &direct_provider) {
                (Some(node), Some(provider)) => {
                    if through_filter {
                        match self.window.begin_filter_route(node, self.owner.clone()) {
                            Some(route) => direct_reads.set_route(Some(route)),
                            // The filter route is not usable: only now does the read fail without a request.
                            None => return Err(try_failure.unwrap_or_else(|| ERRL!("{}", LOGS_NOT_SERVED))),
                        }
                    }
                    let request: LogsRequest = Box::pin(assert_send_future(
                        provider.client().request::<_, Vec<Log>>("eth_getLogs", (filter,)),
                    ));
                    let end = self.direct_request(node, provider, request, covered).await;
                    // A route the transport did not take is not left for the next request.
                    direct_reads.set_route(None);
                    match end {
                        DirectEnd::Ended(outcome) => outcome,
                        DirectEnd::Cut if through_filter => {
                            let refused = try_failure.unwrap_or_else(|| ERRL!("{}", LOGS_NOT_SERVED));
                            return Err(format!(
                                "{}; no answer to a log read through a filter within {} s",
                                refused, NODE_CUTOFF_S
                            ));
                        },
                        DirectEnd::Cut => {
                            let failure = format!("no answer to eth_getLogs within {} s", NODE_CUTOFF_S);
                            // The try of a refused node that did not make it serving: the read goes on through the
                            // filter route (CRD ch.17, status note of 2026-12-21 after R17.8.2, item 4).
                            if refused_try.take().is_some() {
                                try_failure = Some(failure);
                                through_filter = true;
                                continue;
                            }
                            return Err(failure);
                        },
                    }
                },
                _ => {
                    let reads = on_failover.insert(Arc::new(LogRequest::new(
                        &self.window,
                        covered,
                        true,
                        self.owner.clone(),
                    )));
                    let provider =
                        provider_for_log_reads(&self.provider, reads.clone()).unwrap_or_else(|| self.provider.clone());
                    assert_send_future(provider.client().request::<_, Vec<Log>>("eth_getLogs", (filter,))).await
                },
            };
            match outcome {
                Ok(mut chunk) => {
                    logs.append(&mut chunk);
                    if let Some(answered) = refused_try.take() {
                        self.window.serves_again(&answered.node);
                        self.window.forget_next_size(&answered.node);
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
                    if through_filter {
                        // A refusal of more than one block on the filter route goes on with the node's descent, as
                        // on `eth_getLogs`; the route has made itself not usable where its answer says so, and no
                        // answer of it makes the node refused again.
                        if let (RpcError::ErrorResp(payload), Some(node)) = (&e, &self.node) {
                            if let LogsError::Size(refusal) = classify_logs_error(payload.code, &payload.message) {
                                if covered > 1 {
                                    keep_next_size(&self.window, node, &self.provider, covered, payload, &refusal);
                                    continue;
                                }
                            }
                        }
                        let refused = try_failure.unwrap_or_else(|| ERRL!("{}", LOGS_NOT_SERVED));
                        return Err(format!("{}; its log read through a filter failed: {}", refused, e));
                    }
                    // The failover path ended with the failure of a node read through a filter, which says nothing
                    // about the range; when a node of the same request refused the size, the descent goes on from the
                    // smallest size refused (CRD ch.17, status note of 2026-12-21 after R17.8.2, item 4).
                    if let Some(next) = on_failover
                        .as_ref()
                        .and_then(|reads| reads.take_size_refused_behind_filter())
                    {
                        smaller = Some(next);
                        continue;
                    }
                    let failure = match &e {
                        RpcError::ErrorResp(payload) => match classify_logs_error(payload.code, &payload.message) {
                            LogsError::Lookback | LogsError::RateLimited | LogsError::Other => ERRL!("{}", e),
                            LogsError::NotServed => {
                                // On the failover path the error of a node that does not serve logs says nothing
                                // about the range. The refused nodes are asked last, so it is often the error the
                                // transport returns; when another node of the same request refused the size, the
                                // descent goes on from that refusal.
                                if let Some(next) = on_failover.as_ref().and_then(|reads| reads.take_size_refused()) {
                                    smaller = Some(next);
                                    continue;
                                }
                                self.refuse_own_node(payload);
                                ERRL!("{}: {}", LOGS_NOT_SERVED, e)
                            },
                            // A refusal of one block is not about the size: `W` stays, and the failure is returned.
                            LogsError::Size(_) if covered <= 1 => {
                                self.refuse_own_node(payload);
                                ERRL!("{}: {}", SINGLE_BLOCK_REFUSED, e)
                            },
                            LogsError::Size(refusal) => {
                                match &self.node {
                                    // Written before the next request is sent: a read that ends after this refusal
                                    // leaves the next size to the read that follows.
                                    Some(node) => {
                                        keep_next_size(&self.window, node, &self.provider, covered, payload, &refusal);
                                    },
                                    None => {
                                        smaller = Some(SmallerTry {
                                            blocks: size_after(&refusal, covered),
                                            answer: format!("error {}: {}", payload.code, payload.message),
                                        })
                                    },
                                }
                                continue;
                            },
                        },
                        _ => ERRL!("{}", e),
                    };
                    // The try of a refused node that did not make it serving: the read goes on through the filter
                    // route from the same block (CRD ch.17, status note of 2026-12-21 after R17.8.2, item 4).
                    if refused_try.take().is_some() {
                        try_failure = Some(failure);
                        through_filter = true;
                        continue;
                    }
                    return Err(failure);
                },
            }
        }
        Ok(logs)
    }

    /// Runs `request`, a request of `covered` blocks of a direct read of `node` over `provider`, until it ends or
    /// the per-node cutoff ends it for this read (CRD ch.17, status note of 2026-12-19 after R17.8.2, item 1). A cut
    /// request goes on in the background (item 2).
    async fn direct_request(
        &self,
        node: &str,
        provider: &KdfProvider,
        request: LogsRequest,
        covered: u64,
    ) -> DirectEnd {
        match select(request, self.window.request_cutoff()).await {
            Either::Left((outcome, _)) => DirectEnd::Ended(outcome),
            Either::Right(((), request)) => {
                self.keep_in_background(node, provider.clone(), request, covered);
                DirectEnd::Cut
            },
        }
    }

    /// Lets `request`, the cut request of `covered` blocks of `node` over `provider`, go on in the background (CRD
    /// ch.17, status note of 2026-12-19 after R17.8.2, item 2): when no other background request of `node` runs,
    /// as work of the coin instance and of the node when this querier has an owner, else unregistered. It ends with
    /// its exchange, at most [`DIRECT_NODE_TIMEOUT_S`](super::alloy_compat::transport::DIRECT_NODE_TIMEOUT_S) after
    /// its start, and earlier when the instance is removed or the node stops. A request that is not kept is dropped;
    /// the exchange under it ends by itself.
    fn keep_in_background(&self, node: &str, provider: KdfProvider, request: LogsRequest, covered: u64) {
        let Some(id) = self.window.begin_background(node) else {
            return;
        };
        let (task, handle) = {
            let window = self.window.clone();
            let node = node.to_owned();
            abortable(async move {
                let end = request.await;
                note_late_end(&window, &node, &provider, covered, end);
            })
        };
        let owner = self.owner.clone();
        let window = self.window.clone();
        let node = node.to_owned();
        common::executor::spawn(async move {
            let registration = match &owner {
                Some(owner) => match owner.register(&handle).await {
                    Some(registration) => Some(registration),
                    None => {
                        // The request ends before its end is noted.
                        drop(task);
                        window.end_background(&node, id);
                        return;
                    },
                },
                None => None,
            };
            // `Err`: the instance was removed or the node stopped.
            task.await.ok();
            if let Some(registration) = registration {
                registration.release(&handle);
            }
            window.end_background(&node, id);
        });
    }

    /// The node of this querier, which is asked on its own, refused its log reads with `payload` (CRD ch.17, status
    /// note of 2026-12-19 after R17.8.2, item 3): it is refused from now on and has no next size. On the failover
    /// path the transport has made the node refused already.
    fn refuse_own_node(&self, payload: &ErrorPayload) {
        if let Some(node) = &self.node {
            self.window.forget_next_size(node);
            let answer = format!("error {}: {}", payload.code, without_node_suffix(&payload.message));
            self.window.refuse_node(node, &answer);
        }
    }

    /// Makes `accepted`, the block count of a request that `node`, the node of this querier, answered after its
    /// refusal of a larger range, the window of that node when it is below the window the node has, or below `W`
    /// when the node has none (CRD ch.17, status note of 2026-12-14 after R17.8.2, items 1 to 3). `W` stays as it
    /// is, and no line about `W` is written. The first reduction is logged at WARN unless the node has had its one
    /// WARN line already (the status note of 2026-12-19 after R17.8.2, item 5), every other at INFO. `answer` is
    /// that refusal as the transport rendered it.
    fn accept_for_node(&self, node: &str, accepted: u64, answer: &str) {
        let w = effective_window(&self.window, self.cap);
        let Some((was, first)) = self.window.lower_node_window(node, accepted, w) else {
            return;
        };
        // The line names the node in front, so the refusal comes without the node's name.
        let answer = without_node_suffix(answer);
        if first && self.window.take_warning(node) {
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

    /// The window after a refusal, the refused nodes, and the cutoff of each request of a direct read. Every node
    /// is played by the stub sender of the transport tests, so nothing reaches a network; the clock of the refused
    /// time is moved by the test, and the cutoff of a request ends when the test says so.
    mod refusing_nodes {
        use super::*;
        use crate::eth::alloy_compat::provider::provider_from_transport;
        use crate::eth::alloy_compat::transport::test_support::{captured_log_lines, error_body, install_log_capture,
                                                                result_body, stub_transport_of_nodes, Call, Reply};
        use crate::node_url::listed_nodes;
        use common::block_on;
        use futures::channel::oneshot;
        use futures::future::{join, poll_fn, select, Either};
        use futures::{FutureExt, StreamExt};
        use mm2_core::mm_ctx::MmCtxBuilder;
        use serde_json::{json, Value as Json};
        use std::collections::VecDeque;
        use std::task::{Poll, Waker};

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
            /// The exchange of an `eth_getLogs` request with the node fails; the other methods are answered.
            logs_down: bool,
            /// Whether the node serves the filter methods (CRD ch.17, status note of 2026-12-21 after R17.8.2); a node
            /// that does not answers them with -32601 "Method not found".
            filters: bool,
            /// The largest block count `eth_newFilter` accepts; a larger range is refused with -32005 "limit
            /// exceeded".
            filter_accepts: u64,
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
            /// While `true`, the reply to every request is held until the test releases it ([`Nodes::release_held`]).
            hold: Mutex<bool>,
            /// The held replies, each with the channel it goes out on, in arrival order.
            held: Mutex<Vec<(oneshot::Sender<Reply>, Reply)>>,
            /// While set, every reply goes out when the clock of [`Pace`] has moved on by one answer.
            pace: Mutex<Option<Arc<Pace>>>,
            /// `(host, method, params)` of every request of a filter method, in arrival order.
            filter_calls: Mutex<Vec<(String, String, Json)>>,
            /// The filters the nodes have installed, by id, each with the filter object of its `eth_newFilter`.
            filters: Mutex<HashMap<String, Json>>,
            /// The number of the last filter id handed out.
            last_filter: AtomicU64,
            /// Answers a request of a filter method in place of the node's script when it returns a reply; the request
            /// is noted in `filter_calls` first.
            filter_hook: Mutex<Option<FilterHook>>,
            /// The params of every `eth_getLogs` request, in arrival order.
            get_logs_params: Mutex<Vec<Json>>,
        }

        type FilterHook = Arc<dyn Fn(&Call) -> Option<Reply> + Send + Sync>;

        /// A clock of the test that moves only when a node answers: each answer takes [`Pace::step_ms`]. Nothing waits
        /// for real time.
        struct Pace {
            now_ms: AtomicU64,
            step_ms: u64,
            /// The replies that have not gone out yet, each with the channel it goes out on.
            queue: Mutex<VecDeque<(oneshot::Sender<Reply>, Reply)>>,
            /// The reply whose time has come on the clock: it goes out at the next turn of [`Pace::drive`], so the
            /// read sees the clock move before it sees the answer.
            due: Mutex<Option<(oneshot::Sender<Reply>, Reply)>>,
            /// The task of [`Pace::drive`], woken when a reply is queued.
            waker: Mutex<Option<Waker>>,
        }

        impl Pace {
            fn now_ms(&self) -> u64 { self.now_ms.load(AtomicOrdering::SeqCst) }

            fn queue(&self, sender: oneshot::Sender<Reply>, reply: Reply) {
                self.queue.lock().unwrap().push_back((sender, reply));
                if let Some(waker) = self.waker.lock().unwrap().take() {
                    waker.wake();
                }
            }

            /// Sends the queued replies one at a time, each after the clock has moved on by [`Pace::step_ms`]: one
            /// turn moves the clock, the next sends the reply. It never ends.
            async fn drive(&self) {
                poll_fn(|cx| {
                    *self.waker.lock().unwrap() = Some(cx.waker().clone());
                    let due = self.due.lock().unwrap().take();
                    if let Some((sender, reply)) = due {
                        sender.send(reply).ok();
                        cx.waker().wake_by_ref();
                    } else if let Some(next) = self.queue.lock().unwrap().pop_front() {
                        self.now_ms.fetch_add(self.step_ms, AtomicOrdering::SeqCst);
                        *self.due.lock().unwrap() = Some(next);
                        cx.waker().wake_by_ref();
                    }
                    Poll::<()>::Pending
                })
                .await
            }

            /// A cutoff of [`NODE_CUTOFF_S`] on this clock, from now on.
            fn cutoff(self: &Arc<Self>) -> BoxFuture<'static, ()> {
                let (pace, start) = (self.clone(), self.now_ms());
                let after_ms = (NODE_CUTOFF_S * 1000.) as u64;
                Box::pin(poll_fn(move |_| {
                    if pace.now_ms().saturating_sub(start) >= after_ms {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }))
            }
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

        /// The reply of a node to `call`: as its script says, held while the test holds the replies, and paced while
        /// a [`Pace`] is set.
        fn answer(world: &World, window: &LogsWindow, cap: u64, call: &Call) -> Reply {
            let reply = scripted_answer(world, window, cap, call);
            if *world.hold.lock().unwrap() {
                let (sender, sent) = oneshot::channel();
                world.held.lock().unwrap().push((sender, reply));
                return Reply::When(sent);
            }
            let pace = world.pace.lock().unwrap().clone();
            if let Some(pace) = pace {
                let (sender, sent) = oneshot::channel();
                pace.queue(sender, reply);
                return Reply::When(sent);
            }
            reply
        }

        /// The first of the values a filter object holds at `value`: itself, or the first of its list.
        fn first_of(value: &Json) -> Json {
            match value {
                Json::Array(values) => values[0].clone(),
                other => other.clone(),
            }
        }

        /// The log in `block` that the filter `filter` matches: its address and first topic are the filter's.
        fn filter_log_in(filter: &Json, block: u64) -> Json {
            let mut log = log_in(block);
            log["address"] = first_of(&filter["address"]);
            log["topics"] = json!([first_of(&filter["topics"][0])]);
            log
        }

        /// The reply of a node to a request of a filter method.
        fn filter_answer(world: &World, call: &Call) -> Reply {
            let params = call.request["params"].clone();
            world
                .filter_calls
                .lock()
                .unwrap()
                .push((call.host.clone(), call.method.clone(), params.clone()));
            let hook = world.filter_hook.lock().unwrap().clone();
            if let Some(reply) = hook.and_then(|hook| hook(call)) {
                return reply;
            }
            let script = match world.scripts.lock().unwrap().get(&call.host) {
                Some(script) => script.clone(),
                None => panic!("a node without a script was asked"),
            };
            if script.down {
                return Reply::Fail("connection refused".to_owned());
            }
            if script.hangs {
                return Reply::Hang;
            }
            if !script.filters {
                return Reply::Body(error_body(&call.request, METHOD_NOT_FOUND_CODE, "Method not found"));
            }
            let result = match call.method.as_str() {
                "eth_newFilter" => {
                    let filter = &params[0];
                    let (from, to) = (block_of(&filter["fromBlock"]), block_of(&filter["toBlock"]));
                    if to - from + 1 > script.filter_accepts {
                        return Reply::Body(error_body(&call.request, LIMIT_EXCEEDED_CODE, "limit exceeded"));
                    }
                    let id = format!("{:#034x}", world.last_filter.fetch_add(1, AtomicOrdering::SeqCst) + 1);
                    world.filters.lock().unwrap().insert(id.clone(), filter.clone());
                    json!(id)
                },
                "eth_getFilterLogs" => {
                    let filter = world.filters.lock().unwrap().get(params[0].as_str().unwrap()).cloned();
                    let Some(filter) = filter else {
                        return Reply::Body(error_body(&call.request, -32000, "filter not found"));
                    };
                    let (from, to) = (block_of(&filter["fromBlock"]), block_of(&filter["toBlock"]));
                    let logs = (from..=to).filter(|block| block % LOG_EVERY == 0);
                    Json::Array(logs.map(|block| filter_log_in(&filter, block)).collect())
                },
                "eth_uninstallFilter" => json!(world
                    .filters
                    .lock()
                    .unwrap()
                    .remove(params[0].as_str().unwrap())
                    .is_some()),
                other => panic!("the stub node does not serve `{other}`"),
            };
            Reply::Body(result_body(&call.request, &result.to_string()))
        }

        fn scripted_answer(world: &World, window: &LogsWindow, cap: u64, call: &Call) -> Reply {
            if call.method != "eth_getLogs" {
                return filter_answer(world, call);
            }
            let filter = &call.request["params"][0];
            let (from, to) = (block_of(&filter["fromBlock"]), block_of(&filter["toBlock"]));
            world
                .get_logs_params
                .lock()
                .unwrap()
                .push(call.request["params"].clone());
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
            if script.down || script.logs_down {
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
        fn nodes_with_range(ticker: &str, urls: &[&str], cap: u64) -> Nodes { nodes_with_bound(ticker, urls, cap, 10.) }

        /// [`nodes_with_range`] whose exchanges end after `bound_s` seconds without an answer.
        fn nodes_with_bound(ticker: &str, urls: &[&str], cap: u64, bound_s: f64) -> Nodes {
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
                    logs_down: false,
                    filters: false,
                    filter_accepts: ANY_RANGE,
                });
            }
            let provider_over = |listed: Vec<crate::node_url::ListedNode>| {
                let (world, window) = (world.clone(), window.clone());
                let (transport, _) =
                    stub_transport_of_nodes(listed, bound_s, vec![], move |call| answer(&world, &window, cap, call));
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

            /// The hosts of the requests, in arrival order.
            fn hosts(&self) -> Vec<String> { self.asked().into_iter().map(|asked| asked.host).collect() }

            /// From now on every answer takes `step_ms` on a clock of the test, and every request of a direct read
            /// has the cutoff [`NODE_CUTOFF_S`] on that clock.
            fn paced(&self, step_ms: u64) -> Arc<Pace> {
                let pace = Arc::new(Pace {
                    now_ms: AtomicU64::new(0),
                    step_ms,
                    queue: Mutex::new(VecDeque::new()),
                    due: Mutex::new(None),
                    waker: Mutex::new(None),
                });
                *self.world.pace.lock().unwrap() = Some(pace.clone());
                let cutoff = pace.clone();
                self.window.set_request_cutoff(move || cutoff.cutoff());
                pace
            }

            /// A direct log read of node `index` over the blocks `from` to `to` while the answers are paced by
            /// `pace`.
            fn paced_read_on(&self, pace: &Pace, index: usize, from: u64, to: u64) -> Result<Vec<Log>, String> {
                let read = Box::pin(self.querier_on(index).get_logs(H256::zero(), Address::zero(), from, to));
                match block_on(select(read, Box::pin(pace.drive()))) {
                    Either::Left((result, _)) => result,
                    Either::Right(_) => panic!("the pace of the answers ended"),
                }
            }

            /// From now on the cutoff ends every request of a direct read that is not answered at once.
            fn cut_every_open_request(&self) {
                self.window.set_request_cutoff(|| Box::pin(futures::future::ready(())));
            }

            /// From now on the cutoff ends no request.
            fn cut_no_request(&self) { self.window.set_request_cutoff(|| Box::pin(futures::future::pending())); }

            /// Holds the reply to every request from now on (`true`), or answers at once (`false`).
            fn hold_replies(&self, hold: bool) { *self.world.hold.lock().unwrap() = hold; }

            /// Sends the held replies, oldest first. The answer says, for each, whether its request was still
            /// waiting for it.
            fn release_held(&self) -> Vec<bool> {
                let held: Vec<_> = self.world.held.lock().unwrap().drain(..).collect();
                held.into_iter()
                    .map(|(sender, reply)| sender.send(reply).is_ok())
                    .collect()
            }

            /// Node `index` is refused for log reads, as its refusal of logs makes it.
            fn refuse(&self, index: usize) { self.window.refuse_node_for_test(&self.name_of(index)); }

            /// The node `url` serves the filter methods.
            fn serve_filters(&self, url: &str) { self.set(url, |node| node.filters = true); }

            /// `hook` answers a request of a filter method in place of the node's script when it returns a reply.
            fn filter_hook(&self, hook: impl Fn(&Call) -> Option<Reply> + Send + Sync + 'static) {
                *self.world.filter_hook.lock().unwrap() = Some(Arc::new(hook));
            }

            /// `(host, method)` of every request of a filter method, in arrival order.
            fn filter_calls(&self) -> Vec<(String, String)> {
                let calls = self.world.filter_calls.lock().unwrap();
                calls
                    .iter()
                    .map(|(host, method, _)| (host.clone(), method.clone()))
                    .collect()
            }

            /// The filter methods the nodes were asked, in arrival order, without the uninstalls, which the reads do
            /// not wait for.
            fn filter_reads(&self) -> Vec<String> {
                let calls = self.filter_calls().into_iter().map(|(_, method)| method);
                calls.filter(|method| method != "eth_uninstallFilter").collect()
            }

            /// The params of every `eth_newFilter`, in arrival order.
            fn new_filters(&self) -> Vec<Json> {
                let calls = self.world.filter_calls.lock().unwrap();
                let new_filters = calls.iter().filter(|(_, method, _)| method == "eth_newFilter");
                new_filters.map(|(_, _, params)| params.clone()).collect()
            }

            /// The block count of every `eth_newFilter`, in arrival order.
            fn filter_sizes(&self) -> Vec<u64> {
                let new_filters = self.new_filters().into_iter();
                new_filters
                    .map(|params| block_of(&params[0]["toBlock"]) - block_of(&params[0]["fromBlock"]) + 1)
                    .collect()
            }

            fn uninstalls(&self) -> usize {
                let calls = self.filter_calls().into_iter();
                calls.filter(|(_, method)| method == "eth_uninstallFilter").count()
            }

            /// Waits until `count` uninstalls have arrived; they run in the background.
            fn wait_for_uninstalls(&self, count: usize) { wait_until("the uninstalls", || self.uninstalls() >= count); }

            fn forget_filter_calls(&self) { self.world.filter_calls.lock().unwrap().clear(); }

            /// The filter route of node `index` is not usable from now on.
            fn filter_not_usable(&self, index: usize) {
                let since = self.window.skip_clock_s();
                self.window
                    .set_filter_logs_for_test(&self.name_of(index), FilterLogs::NotUsable { since });
            }

            /// The state of the filter route of node `index`.
            fn filter_state(&self, index: usize) -> FilterLogs { self.window.filter_logs(&self.name_of(index)) }
        }

        /// Waits until `done` holds, while background work runs on the executor. The real time is only a guard
        /// against a test that would wait for ever; no outcome depends on it.
        fn wait_until(what: &str, done: impl Fn() -> bool) {
            let start = std::time::Instant::now();
            while !done() {
                assert!(
                    start.elapsed() < std::time::Duration::from_secs(60),
                    "never came to: {what}"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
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

        /// Asserts that a direct read failed without an `eth_getLogs` request because its node is refused, or is being
        /// tried: skipped, or read through a filter that failed (CRD ch.17, status note of 2026-12-21 after R17.8.2).
        fn assert_skipped(result: Result<Vec<Log>, String>) {
            let text = result.expect_err("the read fails");
            assert!(
                text.contains(LOGS_NOT_SERVED),
                "a read that is skipped does not fail with the fixed text alone"
            );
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
            assert_skipped(nodes.read_on(0, 5_000, 5_999));
            let token = nodes.querier_of("GLR3-TOKEN", 0);
            assert_skipped(block_on(token.get_logs(H256::zero(), Address::zero(), 7_000, 7_099)));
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
            nodes.window.advance_skip_clock(REFUSED_RETRY_S - 1);
            assert_skipped(nodes.read_on(0, 5_000, 7_499));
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

        /// The clock of the refusal stands still in a test: real time that passes after a refusal does not make a try
        /// due, so the margin of one second in the tests of this module holds however slowly they run.
        #[test]
        fn real_time_does_not_make_a_try_due_in_a_test() {
            let nodes = nodes("GLR4C", &[A]);
            nodes.set(A, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_999));
            let refused_in_s = now_ms() / 1000;
            nodes.forget_asked();
            nodes.set(A, |node| node.accepts = ANY_RANGE);
            nodes.window.advance_skip_clock(REFUSED_RETRY_S - 1);
            wait_until("the next second of real time", || now_ms() / 1000 > refused_in_s);
            assert_skipped(nodes.read_on(0, 5_000, 5_999));
            assert_eq!(nodes.asked(), []);

            // One more second of the test's clock makes the try due.
            nodes.window.advance_skip_clock(1);
            nodes.read_on(0, 5_000, 5_999).expect("the try is answered");
            assert_eq!(nodes.ranges(), [(5_000, 5_000), (5_001, 5_999)]);
        }

        #[test]
        fn a_refused_try_skips_the_node_for_its_time_again() {
            let nodes = nodes("GLR5", &[A]);
            nodes.set(A, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_999));
            nodes.forget_asked();

            nodes.window.advance_skip_clock(REFUSED_RETRY_S);
            let text = assert_single_block_refusal(nodes.read_on(0, 5_000, 5_999));
            assert!(
                text.contains("limit exceeded"),
                "the node's answer is not in the failure"
            );
            assert_eq!(nodes.ranges(), [(5_000, 5_000)]);
            assert_eq!(nodes.window(), CAP);

            // The time counts from the refused try, not from the first refusal.
            nodes.forget_asked();
            nodes.window.advance_skip_clock(REFUSED_RETRY_S - 1);
            assert_skipped(nodes.read_on(0, 5_000, 5_999));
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
            nodes.window.advance_skip_clock(REFUSED_RETRY_S);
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
            assert_skipped(during);
            assert_eq!(asked_by_then, [(5_000, 5_000)]);
            assert_eq!(blocks_of(&tried.unwrap()), logged_blocks(5_000, 5_099));
            assert_eq!(nodes.ranges(), [(5_000, 5_000), (5_001, 5_099)]);
        }

        #[test]
        fn a_try_without_an_answer_and_without_a_refusal_is_made_again_by_the_next_read() {
            let nodes = nodes("GLR6B", &[A]);
            nodes.set(A, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_099));
            nodes.window.advance_skip_clock(REFUSED_RETRY_S);
            // While the filter route is usable, the next try is due an hour later (T17.8.31).
            nodes.filter_not_usable(0);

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
        fn a_refusal_is_warned_about_once_per_node_and_every_return_is_logged() {
            let capturing = install_log_capture();
            let nodes = nodes("GLR7", &[A, B, C]);
            let answer = "error -32005: limit exceeded";
            let node = nodes.name_of(1);
            assert_eq!(
                refused_line(&node, answer),
                "[GLR7] http://b.example:8545 (node 2 of 3) does not serve eth_getLogs; it is asked for logs after the \
                 other nodes, and on its own again after 60 minutes: error -32005: limit exceeded"
            );
            assert_eq!(
                refused_again_line(&node, answer),
                "[GLR7] http://b.example:8545 (node 2 of 3) does not serve eth_getLogs again; it stays refused for \
                 another 60 minutes: error -32005: limit exceeded"
            );
            assert_eq!(
                serves_again_line(&node),
                "[GLR7] http://b.example:8545 (node 2 of 3) answered eth_getLogs; it serves log reads again"
            );

            // Node B: a first refusal, a refused try, a return, a second refusal and a second return.
            nodes.set(B, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(1, 5_000, 5_099));
            nodes.window.advance_skip_clock(REFUSED_RETRY_S);
            assert_single_block_refusal(nodes.read_on(1, 5_000, 5_099));
            nodes.window.advance_skip_clock(REFUSED_RETRY_S);
            nodes.set(B, |node| node.accepts = ANY_RANGE);
            nodes.read_on(1, 5_000, 5_099).unwrap();
            nodes.set(B, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(1, 5_000, 5_099));
            nodes.window.advance_skip_clock(REFUSED_RETRY_S);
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
                let first = |node: &str| format!("{node} does not serve eth_getLogs; ");
                let again = |node: &str| format!("{node} does not serve eth_getLogs again; ");
                let returned = |node: &str| format!("{node} answered eth_getLogs; it serves log reads again");
                assert_eq!(count("WARN", &first(node_b)), 1);
                assert_eq!(count("DEBUG", &again(node_b)), 2);
                assert_eq!(count("WARN", &again(node_b)), 0);
                assert_eq!(count("INFO", &returned(node_b)), 2);
                assert_eq!(count("WARN", &first(node_c)), 1);
                assert_eq!(count("INFO", &returned(node_c)), 0);
                // The line of the refusal names the node once: the node's answer comes without its name.
                let warned: Vec<String> = captured_log_lines()
                    .into_iter()
                    .filter(|line| line.contains("[GLR7] ") && line.contains(&first(node_b)))
                    .collect();
                assert!(
                    warned
                        .iter()
                        .all(|line| line.ends_with(": error -32005: limit exceeded")),
                    "the line of the refusal does not end with the node's answer"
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

            // The failover path makes both nodes refused, by their refusals of one block (CRD ch.17, status note of
            // 2026-12-19 after R17.8.2, item 3). Its next read still asks both, each last among the refused ones,
            // and a direct read of either is skipped.
            assert!(nodes.window.is_refusing(&nodes.name_of(0)));
            assert!(nodes.window.is_refusing(&nodes.name_of(1)));
            // Their filter route is not usable, so the failover path asks them with `eth_getLogs` (CRD ch.17, status
            // note of 2026-12-21 after R17.8.2, item 4).
            nodes.filter_not_usable(0);
            nodes.filter_not_usable(1);
            nodes.forget_asked();
            assert_single_block_refusal(nodes.read(5_000, 5_999));
            assert_eq!(nodes.sizes(), both);
            assert_eq!(nodes.window(), CAP);
            nodes.forget_asked();
            assert_skipped(nodes.read_on(0, 5_000, 5_999));
            assert_eq!(nodes.asked(), []);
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
            assert_skipped(nodes.read_on(0, 5_000, 5_999));
            assert_eq!(nodes.asked(), []);

            // The try after the skip is answered: the node serves again and has no next size.
            nodes.set(A, |node| node.accepts = ANY_RANGE);
            nodes.window.advance_skip_clock(REFUSED_RETRY_S);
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
            // A failover read that is cut leaves nothing behind either: the next one starts from `W`. The filter route
            // of the refused nodes is not usable, so they are asked with `eth_getLogs`.
            nodes.filter_not_usable(0);
            nodes.filter_not_usable(1);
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
        fn the_transport_writes_the_refusals_of_a_node_that_refuses_every_range_at_debug() {
            let capturing = install_log_capture();
            let nodes = nodes("GLR17", &[A]);
            nodes.set(A, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_999));
            assert_eq!(nodes.sizes(), DESCENT);
            // The try after the skip time is refused too.
            nodes.window.advance_skip_clock(REFUSED_RETRY_S);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_999));
            assert_eq!(nodes.sizes().len(), DESCENT.len() + 1);
            assert_eq!(nodes.sizes().last(), Some(&1));
            if !capturing {
                return;
            }

            let text =
                "[GLR17] EVM RPC http://a.example:8545 (node 1 of 1) answered eth_getLogs with error -32005: limit \
                        exceeded";
            let at_debug = format!("DEBUG {text}");
            let lines = error_lines_of("GLR17");
            // Every refused request, the try included, at DEBUG (CRD ch.17, status note of 2026-12-19 after R17.8.2,
            // item 5).
            assert_eq!(lines.len(), DESCENT.len() + 1);
            assert!(
                lines.iter().all(|line| *line == at_debug),
                "a refusal of the size is not logged at DEBUG by the transport"
            );
            // The one WARN line of the node is the line of its refusal. The refused try adds none.
            let refused = refused_line(&nodes.name_of(0), "error -32005: limit exceeded");
            assert_eq!(warn_lines_of("GLR17"), [format!("WARN {refused}")]);
        }

        #[test]
        fn the_transport_does_not_warn_about_a_refusal_of_the_size_of_a_node_asked_on_its_own() {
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
                at_debug.clone(),
                at_debug.clone(),
                at_debug.clone(),
                at_debug
            ]);
        }

        #[test]
        fn the_transport_warns_about_another_error_and_not_about_a_refusal_on_the_failover_path() {
            let capturing = install_log_capture();
            // A node answers an error that is not a refusal of the range: every read asks the whole window and is
            // warned about.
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
                lines.iter().all(|line| line.starts_with("DEBUG [GLR19F] EVM RPC ")),
                "a refusal on the failover path is not written at DEBUG"
            );
            // The WARN lines of the failover path: the refusal of each node, which made it refused.
            let answer = "error -32005: limit exceeded";
            assert_eq!(warn_lines_of("GLR19F"), [
                format!("WARN {}", refused_line(&refusing.name_of(0), answer)),
                format!("WARN {}", refused_line(&refusing.name_of(1), answer)),
            ]);
        }

        // ---- Another JSON-RPC error on a request that follows a refusal: the transport's WARN line ----

        /// The text of the line that says that node `node` of `ticker` answered `eth_getLogs` with `error`.
        fn error_text(ticker: &str, node: &str, error: &str) -> String {
            format!("[{ticker}] EVM RPC {node} answered eth_getLogs with error {error}")
        }

        #[test]
        fn another_error_of_a_node_that_has_a_next_size_is_warned_about_by_the_transport() {
            let capturing = install_log_capture();
            let nodes = nodes("GLR20", &[A, B]);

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
            let other_at_warn = format!("WARN {other}");
            // The refusal has the transport's line at DEBUG, each answer with the other error the transport's line at
            // WARN, and the read adds no line.
            assert_eq!(error_lines_of("GLR20"), [
                format!("DEBUG {refused}"),
                other_at_warn.clone(),
                other_at_warn.clone(),
            ]);
            assert_eq!(warn_lines_of("GLR20"), [other_at_warn.clone(), other_at_warn]);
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

            // The line carries the message as the node sent it, with the URL in its host-only form.
            let node = "http://k.example:8545 (node 1 of 1)";
            let other = error_text("GLR21", node, "-32000: no access to http://k.example:8545 (node 7)");
            let lines = error_lines_of("GLR21");
            assert_eq!(lines[1..], [format!("WARN {other}")]);
            assert!(
                captured_log_lines()
                    .iter()
                    .filter(|line| line.contains("[GLR21] "))
                    .all(|line| !line.contains("NODEPATH")),
                "a line of the node carries the path of its URL"
            );
        }

        #[test]
        fn another_error_on_the_try_of_a_refused_node_is_warned_about_and_the_node_stays_refused() {
            let capturing = install_log_capture();
            let nodes = nodes("GLR22", &[A]);
            nodes.set(A, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(0, 5_000, 5_099));
            assert_eq!(nodes.sizes(), [100, 50, 25, 12, 6, 3, 1]);
            assert_eq!(nodes.next_size_of(0), None);

            // The try after the refused time is answered with an error that is no refusal.
            nodes.forget_asked();
            nodes.window.advance_skip_clock(REFUSED_RETRY_S);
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

            // The refused time did not start again: the next read makes the try at once, and the node that answers
            // it is no longer refused.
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
            // The seven refused requests of the descent at DEBUG, then the try with the transport's line at WARN.
            assert_eq!(lines.len(), 8);
            assert!(lines[..7].iter().all(|line| *line == format!("DEBUG {refused}")));
            assert_eq!(lines[7], format!("WARN {other}"));
            // The WARN lines of the node: its refusal, and the other error of the try.
            let refusal = refused_line(&nodes.name_of(0), "error -32005: limit exceeded");
            assert_eq!(warn_lines_of("GLR22"), [
                format!("WARN {refusal}"),
                format!("WARN {other}")
            ]);
            let refused_again = captured_log_lines()
                .iter()
                .filter(|line| line.contains("[GLR22] ") && line.contains(" does not serve eth_getLogs again"))
                .count();
            assert_eq!(refused_again, 0, "the other error of the try is logged as a refusal");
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
            let at_debug = |node: &str, error: &str| format!("DEBUG {}", error_text("GLR23", node, error));
            // One line per request, each written by the transport: the refusals at DEBUG, the other errors at WARN.
            assert_eq!(error_lines_of("GLR23"), [
                at_debug(node_a, "-32005: limit exceeded"),
                at_debug(node_b, "-32005: limit exceeded"),
                at_warn(node_a, "-32000: header not found"),
                at_warn(node_b, "-32000: header not found"),
            ]);
            assert_eq!(warn_lines_of("GLR23"), [
                at_warn(node_a, "-32000: header not found"),
                at_warn(node_b, "-32000: header not found"),
            ]);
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

        // ---- CRD ch.17, status note of 2026-12-19 after R17.8.2: the cutoff of each request, the late refusal,
        // the refused nodes and the lines (T17.8.20 to T17.8.24) ----

        /// The node of `ticker` at `url`, as the window state and the lines name it.
        fn node_line(ticker: &str, url: &str, place: usize, of: usize) -> String {
            format!("[{ticker}] {url} (node {place} of {of})")
        }

        /// T17.8.20: each request of a direct read has its own cutoff. Every answer of the node takes 3 s on the
        /// clock of the test, inside the cutoff of 10 s; the read takes 33 s in all and is not cut.
        #[test]
        fn t17_8_20_each_request_of_a_direct_read_has_its_own_cutoff() {
            let nodes = nodes("GLT20", &[A]);
            nodes.set(A, |node| limit(node, 100, "eth_getLogs is limited to 100 blocks"));
            let pace = nodes.paced(3_000);
            let logs = nodes
                .paced_read_on(&pace, 0, 0, 999)
                .expect("a read whose every request is answered within the cutoff is not cut");
            let mut sizes = vec![1000];
            sizes.extend([100; 10]);
            assert_eq!(nodes.sizes(), sizes);
            assert_eq!(pace.now_ms(), 11 * 3_000);
            assert!(
                pace.now_ms() > (NODE_CUTOFF_S * 1000.) as u64,
                "the read as a whole is not longer than the cutoff"
            );
            assert_eq!(blocks_of(&logs), logged_blocks(0, 999));
            assert_eq!(nodes.node_window_of(0), 100);
            assert_eq!(nodes.window(), CAP);
            assert_eq!(nodes.next_size_of(0), None);
        }

        /// T17.8.20, the other side: an answer that takes longer than the cutoff ends the read with the cut, and
        /// writes no next size.
        #[test]
        fn t17_8_20_a_request_that_takes_longer_than_the_cutoff_is_cut() {
            let nodes = nodes("GLT20B", &[A]);
            let pace = nodes.paced(11_000);
            let text = nodes
                .paced_read_on(&pace, 0, 0, 999)
                .expect_err("the cutoff ends the read");
            assert!(
                text.contains(&format!("no answer to eth_getLogs within {} s", NODE_CUTOFF_S)),
                "the failure is not the cut: {text}"
            );
            assert_eq!(nodes.sizes(), [1000]);
            assert_eq!(nodes.next_size_of(0), None);
            assert!(!nodes.window.is_refusing(&nodes.name_of(0)));
        }

        /// T17.8.21, first row: a refusal that arrives after the cutoff ended its request sets the next size, and
        /// the next read asks at most that size.
        #[test]
        fn t17_8_21_a_refusal_that_arrives_after_the_cutoff_sets_the_next_size() {
            let nodes = nodes("GLT21", &[A]);
            nodes.set(A, |node| node.accepts = 100);
            let mut ends = nodes.window.background_ends();
            nodes.cut_every_open_request();
            nodes.hold_replies(true);
            let text = nodes.read_on(0, 0, 999).expect_err("the cutoff ends the read");
            assert!(
                text.contains("no answer to eth_getLogs within "),
                "the failure is not the cut: {text}"
            );
            assert_eq!(nodes.sizes(), [1000]);
            assert!(nodes.window.has_background(&nodes.name_of(0)));
            assert_eq!(nodes.next_size_of(0), None);

            // The refusal of 1000 blocks arrives.
            assert_eq!(nodes.release_held(), [true]);
            assert_eq!(block_on(ends.next()), Some(nodes.name_of(0)));
            assert!(!nodes.window.has_background(&nodes.name_of(0)));
            assert_eq!(nodes.next_size_of(0), Some(500));
            assert!(!nodes.window.is_refusing(&nodes.name_of(0)));
            assert_eq!(nodes.window(), CAP);

            // The next read starts from that size.
            nodes.hold_replies(false);
            nodes.cut_no_request();
            nodes.forget_asked();
            let logs = nodes.read_on(0, 0, 999).unwrap();
            assert_eq!(nodes.sizes()[..4], [500, 250, 125, 62]);
            assert_eq!(blocks_of(&logs), logged_blocks(0, 999));
            assert_eq!(nodes.node_window_of(0), 62);
            assert_eq!(nodes.next_size_of(0), None);
        }

        /// T17.8.21, second row: a late answer that is no refusal of the size of more than one block changes
        /// nothing: neither an answer, nor a refusal of logs, nor a refusal of one block.
        #[test]
        fn t17_8_21_a_late_answer_that_is_no_refusal_of_the_size_changes_nothing() {
            let nodes = nodes("GLT21B", &[A]);
            let mut ends = nodes.window.background_ends();
            nodes.cut_every_open_request();
            nodes.hold_replies(true);
            let mut late = |range: (u64, u64)| {
                nodes.forget_asked();
                nodes
                    .read_on(0, range.0, range.1)
                    .expect_err("the cutoff ends the read");
                assert_eq!(nodes.ranges(), [range]);
                assert_eq!(nodes.release_held(), [true]);
                assert_eq!(block_on(ends.next()), Some(nodes.name_of(0)));
                assert_eq!(nodes.next_size_of(0), None);
                assert_eq!(nodes.node_window_of(0), CAP);
                assert!(!nodes.window.is_refusing(&nodes.name_of(0)));
                assert_eq!(nodes.window(), CAP);
            };
            // The node answers the range.
            late((0, 999));
            // The node answers that it does not serve eth_getLogs.
            nodes.set(A, |node| {
                node.accepts = 0;
                node.code = METHOD_NOT_FOUND_CODE;
                node.message = "Method not found";
            });
            late((0, 999));
            // The node refuses one block.
            nodes.set(A, |node| {
                node.code = LIMIT_EXCEEDED_CODE;
                node.message = "limit exceeded";
            });
            late((5_000, 5_000));
        }

        /// T17.8.21, third row: a second cut request of a node starts no second background request while the first
        /// one runs; the second request is dropped.
        #[test]
        fn t17_8_21_a_node_has_at_most_one_background_request() {
            let nodes = nodes("GLT21C", &[A]);
            nodes.set(A, |node| node.accepts = 100);
            let mut ends = nodes.window.background_ends();
            nodes.cut_every_open_request();
            nodes.hold_replies(true);
            nodes.read_on(0, 0, 999).expect_err("the cutoff ends the first read");
            nodes.read_on(0, 0, 999).expect_err("the cutoff ends the second read");
            assert_eq!(nodes.sizes(), [1000, 1000]);
            // Only the first request still waits for its answer; the refusal of the second is not heard.
            assert_eq!(nodes.release_held(), [true, false]);
            assert_eq!(block_on(ends.next()), Some(nodes.name_of(0)));
            assert!(!nodes.window.has_background(&nodes.name_of(0)));
            assert_eq!(nodes.next_size_of(0), Some(500));
            assert!(ends.try_recv().is_err(), "a second background request has ended");

            // With the first one ended, the next cut request runs in the background again.
            nodes.read_on(0, 0, 999).expect_err("the cutoff ends the third read");
            assert!(nodes.window.has_background(&nodes.name_of(0)));
            assert_eq!(nodes.release_held(), [true]);
            assert_eq!(block_on(ends.next()), Some(nodes.name_of(0)));
        }

        /// T17.8.21, last row: removing the coin instance ends the background request, and so does the stop of the
        /// node.
        #[test]
        fn t17_8_21_the_removal_of_the_instance_and_the_stop_of_the_node_end_a_background_request() {
            let nodes = nodes("GLT21D", &[A]);
            nodes.set(A, |node| node.accepts = 100);
            let mut ends = nodes.window.background_ends();
            nodes.cut_every_open_request();
            nodes.hold_replies(true);
            let ctx = MmCtxBuilder::new().into_mm_arc();
            let owned_read = |work: &Arc<CoinWork>| {
                let owner = BackgroundOwner {
                    ctx: ctx.weak(),
                    coin: OwnerCoin::Work(work.clone()),
                };
                let querier = nodes.querier_on(0).with_owner(owner);
                block_on(querier.get_logs(H256::zero(), Address::zero(), 0, 999)).expect_err("the cutoff ends the read")
            };

            // The instance is removed: its work is aborted.
            let work = CoinWork::new();
            owned_read(&work);
            assert!(
                nodes.window.has_background(&nodes.name_of(0)),
                "the cut request was not kept"
            );
            work.abort_all();
            assert_eq!(block_on(ends.next()), Some(nodes.name_of(0)));
            assert!(!nodes.window.has_background(&nodes.name_of(0)));
            assert_eq!(nodes.release_held(), [false], "the request goes on after the removal");
            assert_eq!(nodes.next_size_of(0), None);

            // The node stops.
            let work = CoinWork::new();
            owned_read(&work);
            assert!(
                nodes.window.has_background(&nodes.name_of(0)),
                "the cut request was not kept"
            );
            ctx.stop().unwrap();
            assert_eq!(block_on(ends.next()), Some(nodes.name_of(0)));
            assert_eq!(nodes.release_held(), [false], "the request goes on after the stop");
            assert_eq!(nodes.next_size_of(0), None);
            assert!(work.is_empty(), "the ended request left its handle with the instance");
            assert!(
                ctx.abort_handlers.lock().unwrap().is_empty(),
                "the ended request left its handle with the node"
            );
        }

        /// The node that answers -32601 "Method not found".
        fn method_not_found(node: &mut Script) {
            node.accepts = 0;
            node.code = METHOD_NOT_FOUND_CODE;
            node.message = "Method not found";
        }

        /// T17.8.22, first row: what makes a node refused.
        #[test]
        fn t17_8_22_what_makes_a_node_refused() {
            let nodes = nodes("GLT22", &[A, B, C]);
            nodes.set(A, method_not_found);
            nodes.set(B, |node| {
                node.accepts = 0;
                node.code = -32000;
                node.message = "the method eth_getLogs does not exist/is not available";
            });
            nodes.set(C, |node| node.accepts = 0);
            for index in [0, 1] {
                nodes.forget_asked();
                let text = nodes.read_on(index, 0, 999).expect_err("the read fails");
                assert!(
                    text.contains(LOGS_NOT_SERVED),
                    "the failure is not the fixed text: {text}"
                );
                // No descent: the answer is not about the size.
                assert_eq!(nodes.sizes(), [1000]);
                assert!(nodes.window.is_refusing(&nodes.name_of(index)));
            }
            nodes.forget_asked();
            assert_single_block_refusal(nodes.read_on(2, 0, 999));
            assert_eq!(nodes.sizes(), DESCENT);
            assert!(nodes.window.is_refusing(&nodes.name_of(2)));
            assert_eq!(nodes.window(), CAP);

            // The same answers make a node refused on the failover path.
            let nodes = self::nodes("GLT22F", &[A, B, C]);
            nodes.set(A, method_not_found);
            nodes.set(B, |node| {
                node.accepts = 0;
                node.code = -32000;
                node.message = "eth_getLogs is disabled on this node";
            });
            nodes.set(C, |node| node.accepts = 0);
            // Node C refuses every size; the refused nodes A and B, asked after it from the second request on, do
            // not end its descent.
            let text = nodes.read(0, 999).expect_err("the read fails");
            assert!(text.contains(LOGS_NOT_SERVED), "{text}");
            let sizes: Vec<u64> = nodes
                .asked()
                .iter()
                .filter(|asked| asked.host == host_of(C))
                .map(|asked| asked.to - asked.from + 1)
                .collect();
            assert_eq!(sizes, DESCENT);
            for index in 0..3 {
                assert!(nodes.window.is_refusing(&nodes.name_of(index)));
            }
            assert_eq!(nodes.window(), CAP);
            // Without a phrase or a size refusal of one block, an error is no refusal of logs.
            let nodes = self::nodes("GLT22N", &[A]);
            nodes.set(A, |node| {
                node.accepts = 0;
                node.code = -32000;
                node.message = "eth_getLogs failed: internal error";
            });
            nodes.read_on(0, 0, 999).expect_err("the read fails");
            assert!(!nodes.window.is_refusing(&nodes.name_of(0)));
        }

        /// T17.8.22, second row: a read of a refused node on its own fails without a request, and the failover path
        /// asks the refused node after the others.
        #[test]
        fn t17_8_22_a_refused_node_is_skipped_on_its_own_and_asked_last_on_the_failover_path() {
            let nodes = nodes("GLT22R", &[A, B, C]);
            nodes.set(A, method_not_found);
            nodes.read_on(0, 0, 999).expect_err("the read fails");
            assert!(nodes.window.is_refusing(&nodes.name_of(0)));
            nodes.set(A, |node| node.accepts = ANY_RANGE);

            // On its own: no request.
            nodes.forget_asked();
            assert_skipped(nodes.read_on(0, 0, 999));
            assert_eq!(nodes.asked(), []);

            // The failover path asks node B first, which answers.
            nodes.read(0, 999).unwrap();
            assert_eq!(nodes.hosts(), [host_of(B)]);
            assert!(nodes.window.is_refusing(&nodes.name_of(0)));

            // While the other nodes fail, the refused node is asked last, and its answer makes it serve again.
            nodes.forget_asked();
            nodes.set(B, |node| node.down = true);
            nodes.set(C, |node| node.down = true);
            let logs = nodes.read(0, 999).expect("the refused node is asked last");
            assert_eq!(nodes.hosts(), [host_of(B), host_of(C), host_of(A)]);
            assert_eq!(blocks_of(&logs), logged_blocks(0, 999));
            assert!(!nodes.window.is_refusing(&nodes.name_of(0)));
            nodes.forget_asked();
            nodes.read_on(0, 0, 999).unwrap();
            assert_eq!(nodes.ranges(), [(0, 999)]);
        }

        /// T17.8.22, third row: after one hour a read asks the refused node for one block; an answer makes it serve
        /// again and the read goes on, a refusal keeps it refused for another hour.
        #[test]
        fn t17_8_22_a_refused_node_is_tried_with_one_block_after_one_hour() {
            let nodes = nodes("GLT22H", &[A]);
            nodes.set(A, method_not_found);
            nodes.read_on(0, 5_000, 5_999).expect_err("the read fails");
            nodes.forget_asked();
            nodes.window.advance_skip_clock(REFUSED_RETRY_S - 1);
            assert_skipped(nodes.read_on(0, 5_000, 5_999));
            assert_eq!(nodes.asked(), []);

            // The try is refused: another hour.
            nodes.window.advance_skip_clock(1);
            let text = nodes.read_on(0, 5_000, 5_999).expect_err("the try is refused");
            assert!(
                text.contains(LOGS_NOT_SERVED),
                "the failure is not the fixed text: {text}"
            );
            assert!(
                text.contains("Method not found"),
                "the node's answer is not in the failure: {text}"
            );
            assert_eq!(nodes.ranges(), [(5_000, 5_000)]);
            nodes.forget_asked();
            nodes.window.advance_skip_clock(REFUSED_RETRY_S - 1);
            assert_skipped(nodes.read_on(0, 5_000, 5_999));
            assert_eq!(nodes.asked(), []);

            // The try is answered: the node serves again, and the read goes on with the rest of its range.
            nodes.set(A, |node| node.accepts = ANY_RANGE);
            nodes.window.advance_skip_clock(1);
            let logs = nodes.read_on(0, 5_000, 5_999).unwrap();
            assert_eq!(nodes.ranges(), [(5_000, 5_000), (5_001, 5_999)]);
            assert_eq!(blocks_of(&logs), logged_blocks(5_000, 5_999));
            assert!(!nodes.window.is_refusing(&nodes.name_of(0)));
        }

        /// T17.8.22, last row: a token sees the state of its platform's node, and the other way round.
        #[test]
        fn t17_8_22_a_token_shares_the_state_of_its_platforms_node() {
            let nodes = nodes("GLT22T", &[A, B]);
            let read_of_token = |index: usize| {
                let token = nodes.querier_of("GLT22T-TOKEN", index);
                block_on(token.get_logs(H256::zero(), Address::zero(), 0, 999))
            };
            nodes.set(A, method_not_found);
            nodes.read_on(0, 0, 999).expect_err("the read fails");
            nodes.forget_asked();
            assert_skipped(read_of_token(0));
            assert_eq!(nodes.asked(), []);

            nodes.set(B, method_not_found);
            read_of_token(1).expect_err("the read fails");
            nodes.forget_asked();
            assert_skipped(nodes.read_on(1, 0, 999));
            assert_eq!(nodes.asked(), []);
        }

        /// T17.8.23: a refusal of the size of more than one block never makes a node refused, and an answer that
        /// says the blocks are pruned or too old is an ordinary failure.
        #[test]
        fn t17_8_23_what_never_makes_a_node_refused() {
            let nodes = nodes("GLT23", &[A]);
            nodes.set(A, |node| node.accepts = 500);
            nodes.read_on(0, 0, 999).unwrap();
            assert_eq!(nodes.sizes(), [1000, 500, 500]);
            assert_eq!(nodes.node_window_of(0), 500);
            assert!(!nodes.window.is_refusing(&nodes.name_of(0)));

            // Each of these answers names the blocks as pruned or too old; some of them name a range or have the
            // code of a size refusal as well.
            let lookback: [(i64, &'static str); 5] = [
                (-32000, "block 5000 is pruned"),
                (-32000, "missing trie node 0ab1 (path ) for the block range"),
                (LIMIT_EXCEEDED_CODE, "header not found"),
                (-32000, "history for this block range is not available"),
                (-32602, "requested blocks are too old for this limit"),
            ];
            for (place, (code, message)) in lookback.into_iter().enumerate() {
                let nodes = self::nodes(&format!("GLT23L{place}"), &[A]);
                nodes.set(A, |node| {
                    node.accepts = 0;
                    node.code = code;
                    node.message = message;
                });
                // A request of one block.
                let text = nodes.read_on(0, 5_000, 5_000).expect_err("the read fails");
                assert!(
                    text.contains(message),
                    "the node's answer is not in the failure: {text}"
                );
                assert!(
                    !text.contains(SINGLE_BLOCK_REFUSED) && !text.contains(LOGS_NOT_SERVED),
                    "{text}"
                );
                assert!(!nodes.window.is_refusing(&nodes.name_of(0)), "{message}");
                // A request of the whole window: no smaller request follows.
                nodes.forget_asked();
                nodes.read_on(0, 0, 999).expect_err("the read fails");
                assert_eq!(nodes.sizes(), [1000], "{message}");
                assert_eq!(nodes.next_size_of(0), None, "{message}");
                assert_eq!(nodes.node_window_of(0), CAP, "{message}");
                // The failover path.
                nodes.read(5_000, 5_000).expect_err("the read fails");
                nodes.read(0, 999).expect_err("the read fails");
                assert!(!nodes.window.is_refusing(&nodes.name_of(0)), "{message}");
                assert_eq!(nodes.window(), CAP, "{message}");
            }
        }

        /// T17.8.23, second paragraph of item 4: an answer that says the node limits the rate or the number of
        /// requests is an ordinary failure under the code of a size refusal too. The node stays serving, and its
        /// next size, its window and `W` stay as they are; a bare "limit exceeded" still lowers the size.
        #[test]
        fn t17_8_23_a_rate_limit_answer_is_an_ordinary_failure() {
            for (place, message) in ["request rate exceeded", "daily request count exceeded"]
                .into_iter()
                .enumerate()
            {
                let nodes = self::nodes(&format!("GLT23R{place}"), &[A, B]);
                // Node A has a window of its own and a next size before it limits its requests.
                nodes.set(A, |node| node.accepts = 500);
                nodes.read_on(0, 0, 999).unwrap();
                assert_eq!(nodes.node_window_of(0), 500);
                let node = nodes.name_of(0);
                nodes.window.set_next_size(&node, SmallerTry {
                    blocks: 250,
                    answer: "error -32005: limit exceeded".to_owned(),
                });
                let rate_limited = |node: &mut Script| {
                    node.accepts = 0;
                    node.code = LIMIT_EXCEEDED_CODE;
                    node.message = message;
                };
                nodes.set(A, rate_limited);
                let unchanged = |what: &str| {
                    assert!(!nodes.window.is_refusing(&node), "{message}: {what}");
                    assert_eq!(nodes.next_size_of(0), Some(250), "{message}: {what}");
                    assert_eq!(nodes.node_window_of(0), 500, "{message}: {what}");
                    assert_eq!(nodes.window(), CAP, "{message}: {what}");
                };

                // A request of one block.
                nodes.forget_asked();
                let text = nodes.read_on(0, 5_000, 5_000).expect_err("the read fails");
                assert!(
                    text.contains(message),
                    "the node's answer is not in the failure: {text}"
                );
                assert!(
                    !text.contains(SINGLE_BLOCK_REFUSED) && !text.contains(LOGS_NOT_SERVED),
                    "{text}"
                );
                assert_eq!(nodes.ranges(), [(5_000, 5_000)]);
                unchanged("one block");

                // A larger request, of the next size: no smaller request follows.
                nodes.forget_asked();
                nodes.read_on(0, 0, 999).expect_err("the read fails");
                assert_eq!(nodes.sizes(), [250], "{message}");
                unchanged("the next size");

                // The node is asked again by the next read: it was not made refused.
                nodes.forget_asked();
                nodes.read_on(0, 0, 999).expect_err("the read fails");
                assert_eq!(nodes.sizes(), [250], "{message}");

                // The failover path, with both nodes limiting their requests: no descent, no refused node, `W` stays.
                nodes.set(B, rate_limited);
                for (from, to) in [(5_000, 5_000), (0, 999)] {
                    nodes.forget_asked();
                    let text = nodes.read(from, to).expect_err("the read fails");
                    assert!(
                        text.contains(message),
                        "the node's answer is not in the failure: {text}"
                    );
                    assert_eq!(nodes.sizes().len(), 2, "{message}: a smaller request followed");
                    assert!(nodes.sizes().iter().all(|size| *size == to - from + 1), "{message}");
                    assert!(!nodes.window.is_refusing(&nodes.name_of(1)), "{message}");
                    unchanged("the failover path");
                }
            }

            // A bare "limit exceeded" under -32005 is still a refusal of the size.
            let nodes = self::nodes("GLT23RB", &[A]);
            nodes.set(A, |node| node.accepts = 100);
            nodes.read_on(0, 0, 999).unwrap();
            assert_eq!(nodes.sizes()[..5], [1000, 500, 250, 125, 62]);
            assert_eq!(nodes.node_window_of(0), 62);
        }

        /// T17.8.24, first row: a node with a range limit, asked on its own, writes one WARN line, the line of its
        /// window; the transport writes its refusals at DEBUG.
        #[test]
        fn t17_8_24_a_node_with_a_range_limit_writes_one_warn_line() {
            let capturing = install_log_capture();
            let nodes = nodes("GLT24A", &[A]);
            nodes.set(A, |node| limit(node, 100, "eth_getLogs is limited to 100 blocks"));
            nodes.read_on(0, 0, 999).unwrap();
            nodes.read_on(0, 1_000, 1_999).unwrap();
            assert_eq!(nodes.node_window_of(0), 100);
            if !capturing {
                return;
            }
            let window = first_node_window_line(
                &nodes.direct[0],
                100,
                "error -32602: eth_getLogs is limited to 100 blocks",
            )
            .unwrap();
            assert_eq!(warn_lines_of("GLT24A"), [format!("WARN {window}")]);
            let lines = error_lines_of("GLT24A");
            assert_eq!(lines.len(), 1);
            assert!(lines.iter().all(|line| line.starts_with("DEBUG ")), "{lines:?}");
        }

        /// T17.8.24, second row: a node that refuses every range writes one WARN line, the line of its refusal.
        #[test]
        fn t17_8_24_a_node_that_refuses_every_range_writes_one_warn_line() {
            let capturing = install_log_capture();
            let nodes = nodes("GLT24B", &[A]);
            nodes.set(A, |node| node.accepts = 0);
            assert_single_block_refusal(nodes.read_on(0, 0, 999));
            nodes.window.advance_skip_clock(REFUSED_RETRY_S);
            assert_single_block_refusal(nodes.read_on(0, 0, 999));
            if !capturing {
                return;
            }
            let refused = refused_line(&node_line("GLT24B", A, 1, 1), "error -32005: limit exceeded");
            assert_eq!(warn_lines_of("GLT24B"), [format!("WARN {refused}")]);
            let again = refused_again_line(&node_line("GLT24B", A, 1, 1), "error -32005: limit exceeded");
            let written = captured_log_lines()
                .into_iter()
                .filter(|line| *line == format!("DEBUG {again}"))
                .count();
            assert_eq!(written, 1);
        }

        /// T17.8.24, third row: a descent on the failover path writes only the WARN line of the first reduction of
        /// `W`.
        #[test]
        fn t17_8_24_a_descent_on_the_failover_path_writes_only_the_warn_line_of_w() {
            let capturing = install_log_capture();
            let nodes = nodes("GLT24C", &[A, B]);
            nodes.set(A, |node| node.accepts = 100);
            nodes.set(B, |node| node.accepts = 100);
            nodes.read(0, 999).unwrap();
            assert_eq!(nodes.window(), 62);
            if !capturing {
                return;
            }
            let warned = warn_lines_of("GLT24C");
            assert_eq!(warned.len(), 1, "{warned:?}");
            assert!(
                warned[0]
                    .starts_with("WARN [GLT24C] a node refused the eth_getLogs block range; the window is now 62 "),
                "{warned:?}"
            );
            assert!(error_lines_of("GLT24C").iter().all(|line| line.starts_with("DEBUG ")));
        }

        /// T17.8.24, last row: an error that is no refusal still writes the transport's WARN line.
        #[test]
        fn t17_8_24_another_error_writes_the_warn_line_of_the_transport() {
            let capturing = install_log_capture();
            let nodes = nodes("GLT24D", &[A]);
            nodes.set(A, |node| {
                node.accepts = 0;
                node.code = -32000;
                node.message = "internal error";
            });
            nodes.read_on(0, 0, 999).expect_err("the read fails");
            if !capturing {
                return;
            }
            let line = format!(
                "WARN {}",
                error_text(
                    "GLT24D",
                    "http://a.example:8545 (node 1 of 1)",
                    "-32000: internal error"
                )
            );
            assert_eq!(warn_lines_of("GLT24D"), [line]);
        }

        // ---- CRD ch.17, status note of 2026-12-21 after R17.8.2: logs through a filter (T17.8.26 to T17.8.31) ----

        /// A coin over the nodes `urls` whose node A refuses every `eth_getLogs` and serves filters, and is refused.
        fn filter_node(ticker: &str, urls: &[&str]) -> Nodes {
            let nodes = nodes(ticker, urls);
            nodes.set(A, |node| node.accepts = 0);
            nodes.serve_filters(A);
            nodes.refuse(0);
            nodes.cut_no_request();
            nodes
        }

        /// T17.8.26, first row: the read of a refused node finds the logs with three requests to that node, and
        /// the filter is the `eth_getLogs` request it replaces: the same block numbers, address and topics.
        #[test]
        fn t17_8_26_a_refused_node_is_read_through_a_filter() {
            let nodes = filter_node("GLF26", &[A, B]);
            let (topic, address) = (H256::repeat_byte(0x5a), Address::repeat_byte(0xa5));
            let read = |index: usize| block_on(nodes.querier_on(index).get_logs(topic, address, 5_000, 5_999));
            let logs = read(0).expect("the read through a filter");
            assert_eq!(blocks_of(&logs), logged_blocks(5_000, 5_999));
            assert_eq!(nodes.asked(), [], "the refused node was sent eth_getLogs");
            nodes.wait_for_uninstalls(1);
            let a = host_of(A);
            assert_eq!(nodes.filter_calls(), [
                (a.clone(), "eth_newFilter".to_owned()),
                (a.clone(), "eth_getFilterLogs".to_owned()),
                (a, "eth_uninstallFilter".to_owned()),
            ]);
            let params: Vec<Json> = {
                let calls = nodes.world.filter_calls.lock().unwrap();
                calls.iter().map(|(_, _, params)| params.clone()).collect()
            };
            let id = params[1][0].clone();
            assert_eq!(params[2][0], id, "another filter was uninstalled");
            assert_eq!(nodes.filter_state(0), FilterLogs::Works);
            assert!(
                nodes.window.is_refusing(&nodes.name_of(0)),
                "an answer through a filter made the node serving"
            );

            // The same read of a node that serves eth_getLogs.
            read(1).unwrap();
            assert_eq!(nodes.ranges(), [(5_000, 5_999)]);
            let get_logs = nodes.world.get_logs_params.lock().unwrap()[0].clone();
            assert_eq!(params[0], get_logs, "the filter is not the eth_getLogs request");
            assert_eq!(params[0][0]["fromBlock"], json!("0x1388"));
            assert_eq!(params[0][0]["toBlock"], json!("0x176f"));
        }

        /// T17.8.26, second row: when `eth_getFilterLogs` fails, the uninstall is still sent.
        #[test]
        fn t17_8_26_the_uninstall_follows_a_failed_read_of_the_filter() {
            let nodes = filter_node("GLF26U", &[A]);
            nodes.filter_hook(|call| {
                (call.method == "eth_getFilterLogs")
                    .then(|| Reply::Body(error_body(&call.request, -32000, "internal error")))
            });
            nodes.read_on(0, 0, 999).expect_err("the filter read fails");
            nodes.wait_for_uninstalls(1);
            let calls: Vec<String> = nodes.filter_calls().into_iter().map(|(_, method)| method).collect();
            assert_eq!(calls, ["eth_newFilter", "eth_getFilterLogs", "eth_uninstallFilter"]);
            assert_eq!(
                nodes.filter_state(0),
                FilterLogs::Unknown,
                "an ordinary failure changed the route"
            );
        }

        /// T17.8.26, third row: a node that serves `eth_getLogs` is sent no filter request, on its own or on the
        /// failover path, also when it serves filters.
        #[test]
        fn t17_8_26_a_serving_node_sends_no_filter_request() {
            let nodes = nodes("GLF26S", &[A, B]);
            nodes.serve_filters(A);
            nodes.serve_filters(B);
            nodes.read_on(0, 0, 999).unwrap();
            nodes.read(0, 999).unwrap();
            nodes.set(A, |node| node.down = true);
            nodes.read(0, 999).unwrap();
            assert_eq!(nodes.filter_calls(), []);
            assert_eq!(nodes.filter_state(0), FilterLogs::Unknown);
        }

        /// T17.8.26, fourth row: on the failover path a refused node is asked last, and reached, it answers through
        /// the filter route; the answer does not make it serving.
        #[test]
        fn t17_8_26_the_failover_path_reads_a_refused_node_through_a_filter() {
            let nodes = filter_node("GLF26F", &[A, B, C]);
            nodes.set(B, |node| node.down = true);
            nodes.set(C, |node| node.down = true);
            let logs = nodes.read(0, 999).expect("the refused node answers through a filter");
            assert_eq!(blocks_of(&logs), logged_blocks(0, 999));
            assert_eq!(
                nodes.hosts(),
                [host_of(B), host_of(C)],
                "eth_getLogs went to the refused node"
            );
            let a = host_of(A);
            assert_eq!(nodes.filter_calls()[..2], [
                (a.clone(), "eth_newFilter".to_owned()),
                (a, "eth_getFilterLogs".to_owned())
            ]);
            assert!(nodes.window.is_refusing(&nodes.name_of(0)));
            assert_eq!(nodes.filter_state(0), FilterLogs::Works);
            // While a serving node answers, the refused node is not reached.
            nodes.set(B, |node| node.down = false);
            nodes.forget_filter_calls();
            nodes.read(0, 999).unwrap();
            assert_eq!(nodes.filter_reads(), Vec::<String>::new());
        }

        /// T17.8.26, fifth row: on the failover path, serving nodes refuse the size, and the filter read of the refused
        /// node after them fails, by a rate-limit answer and without an answer, on either request of the read: the read
        /// goes on with the smallest size refused.
        #[test]
        fn t17_8_26_a_failed_filter_read_does_not_end_the_descent_of_the_failover_path() {
            type Failure = fn(&Call) -> Reply;
            let failures: [(&str, Failure); 2] = [
                ("a rate limit", |call| {
                    Reply::Body(error_body(&call.request, -32005, "request rate exceeded"))
                }),
                ("no answer", |_| Reply::Fail("connection reset".to_owned())),
            ];
            let methods = ["eth_newFilter", "eth_getFilterLogs"];
            for (place, (method, (what, failure))) in methods
                .into_iter()
                .flat_map(|method| failures.into_iter().map(move |failure| (method, failure)))
                .enumerate()
            {
                let nodes = filter_node(&format!("GLF26E{place}"), &[A, B, C]);
                nodes.filter_hook(move |call| (call.method == method).then(|| failure(call)));
                nodes.set(B, |node| {
                    node.accepts = 100;
                    node.message = "query is limited to 100 blocks";
                });
                nodes.set(C, |node| node.accepts = 200);
                let logs = nodes.read(0, 999).unwrap_or_else(|e| panic!("{what} on {method}: {e}"));
                assert_eq!(blocks_of(&logs), logged_blocks(0, 999), "{what} on {method}");
                // The refused node is asked last, and once: B then answers every range of the smallest size.
                assert_eq!(nodes.filter_sizes(), [1000], "{what} on {method}");
                assert_eq!(nodes.sizes()[..3], [1000, 1000, 100], "{what} on {method}");
                assert_eq!(nodes.filter_state(0), FilterLogs::Unknown, "{what} on {method}");
            }
        }

        /// Item 4, beside the row above: without a refusal of the size, the failure of the filter read is the failure
        /// of the request; and an end that did not come from the filter route ends the read as before, also after a
        /// refusal of the size.
        #[test]
        fn t17_8_26_only_a_failed_filter_read_behind_a_size_refusal_goes_on() {
            let rate_limited = |call: &Call| {
                (call.method == "eth_newFilter")
                    .then(|| Reply::Body(error_body(&call.request, -32005, "request rate exceeded")))
            };
            let nodes = filter_node("GLF26N", &[A, B]);
            nodes.filter_hook(rate_limited);
            nodes.set(B, |node| node.down = true);
            let text = nodes.read(0, 999).expect_err("no node refused the size");
            assert!(text.contains("request rate exceeded"), "{text}");
            assert_eq!(nodes.sizes(), [1000]);

            // B refuses the size, and C, asked last and without a filter, answers another error.
            let nodes = self::nodes("GLF26O", &[B, C]);
            nodes.set(B, |node| node.accepts = 100);
            nodes.answer_with_error_from(1, -32000, "internal error");
            let text = nodes.read(0, 999).expect_err("the last node's own error");
            assert!(text.contains("internal error"), "{text}");
            assert_eq!(nodes.sizes(), [1000, 1000]);
        }

        /// T17.8.26, last row: the uninstall that is still running ends when the coin is deactivated, and when the
        /// node stops.
        #[test]
        fn t17_8_26_the_uninstall_ends_with_the_coin_and_the_node() {
            let nodes = filter_node("GLF26D", &[A]);
            let held: Arc<Mutex<Vec<oneshot::Sender<Reply>>>> = Arc::default();
            let into = held.clone();
            nodes.filter_hook(move |call| {
                (call.method == "eth_uninstallFilter").then(|| {
                    let (sender, receiver) = oneshot::channel();
                    into.lock().unwrap().push(sender);
                    Reply::When(receiver)
                })
            });
            let ctx = MmCtxBuilder::new().into_mm_arc();
            let owned_read = |work: &Arc<CoinWork>| {
                let owner = BackgroundOwner {
                    ctx: ctx.weak(),
                    coin: OwnerCoin::Work(work.clone()),
                };
                let querier = nodes.querier_on(0).with_owner(owner);
                block_on(querier.get_logs(H256::zero(), Address::zero(), 0, 999)).expect("the read through a filter")
            };
            let uninstall_ended = |count: usize| {
                wait_until("the uninstall", || held.lock().unwrap().len() >= count);
                let sender = held.lock().unwrap()[count - 1].is_canceled();
                sender
            };

            // The coin is deactivated: its work is aborted.
            let work = CoinWork::new();
            owned_read(&work);
            assert!(!uninstall_ended(1), "the uninstall did not wait for its answer");
            assert_eq!(work.len(), 1, "the uninstall is not work of the coin");
            work.abort_all();
            wait_until("the end of the uninstall", || held.lock().unwrap()[0].is_canceled());

            // The node stops.
            let work = CoinWork::new();
            owned_read(&work);
            assert!(!uninstall_ended(2));
            ctx.stop().unwrap();
            wait_until("the end of the uninstall", || held.lock().unwrap()[1].is_canceled());
            wait_until("the release of the handle", || work.is_empty());
        }

        /// T17.8.27, first row: a gateway that answers "filter not found" once makes the route not usable; no filter
        /// request goes to the node for an hour; then one read tries it again, and an answer makes it work.
        #[test]
        fn t17_8_27_filter_not_found_makes_the_route_not_usable_for_an_hour() {
            let nodes = filter_node("GLF27", &[A]);
            let lost = Arc::new(AtomicBool::new(true));
            let once = lost.clone();
            nodes.filter_hook(move |call| {
                (call.method == "eth_getFilterLogs" && once.swap(false, AtomicOrdering::SeqCst))
                    .then(|| Reply::Body(error_body(&call.request, -32000, "Filter not found")))
            });
            let text = nodes.read_on(0, 0, 999).expect_err("the filter is lost");
            assert!(text.contains("Filter not found"), "{text}");
            let FilterLogs::NotUsable { since } = nodes.filter_state(0) else {
                panic!("the route is usable: {:?}", nodes.filter_state(0));
            };
            nodes.wait_for_uninstalls(1);

            nodes.forget_filter_calls();
            nodes.window.advance_skip_clock(REFUSED_RETRY_S - 1);
            assert_skipped(nodes.read_on(0, 0, 999));
            assert_eq!(nodes.filter_calls(), [], "a filter request within the hour");
            assert_eq!(nodes.asked(), []);

            // After the hour one read tries the route; another read meanwhile is skipped.
            nodes.window.advance_skip_clock(1);
            let name = nodes.name_of(0);
            let first = nodes.window.begin_filter_route(&name, None).expect("the try");
            assert!(
                nodes.window.begin_filter_route(&name, None).is_none(),
                "a second try at once"
            );
            drop(first);
            assert_eq!(nodes.filter_state(0), FilterLogs::NotUsable { since });
            let logs = nodes.read_on(0, 0, 999).expect("the try works");
            assert_eq!(blocks_of(&logs), logged_blocks(0, 999));
            assert_eq!(nodes.filter_state(0), FilterLogs::Works);
        }

        /// T17.8.27, first row: a try that is refused again keeps the route not usable for another hour.
        #[test]
        fn t17_8_27_a_try_that_fails_again_keeps_the_route_not_usable_for_another_hour() {
            let nodes = filter_node("GLF27A", &[A]);
            nodes.filter_hook(|call| {
                (call.method == "eth_getFilterLogs")
                    .then(|| Reply::Body(error_body(&call.request, -32000, "filter not found")))
            });
            nodes.read_on(0, 0, 999).expect_err("the filter is lost");
            nodes.window.advance_skip_clock(REFUSED_RETRY_S);
            nodes
                .read_on(0, 0, 999)
                .expect_err("the try finds the filter lost again");
            let FilterLogs::NotUsable { since } = nodes.filter_state(0) else {
                panic!("the route is usable");
            };
            nodes.wait_for_uninstalls(2);
            nodes.forget_filter_calls();
            nodes.window.advance_skip_clock(REFUSED_RETRY_S - 1);
            assert_skipped(nodes.read_on(0, 0, 999));
            assert_eq!(nodes.filter_calls(), []);
            assert_eq!(nodes.filter_state(0), FilterLogs::NotUsable { since });
        }

        /// T17.8.27, second row: a node that hands out the id `0x1` is not usable, without `eth_getFilterLogs`.
        #[test]
        fn t17_8_27_a_short_filter_id_is_not_used() {
            for (place, id) in ["0x1", "0x123456789abcdef"].into_iter().enumerate() {
                let nodes = filter_node(&format!("GLF27I{place}"), &[A]);
                nodes.filter_hook(move |call| {
                    (call.method == "eth_newFilter")
                        .then(|| Reply::Body(result_body(&call.request, &json!(id).to_string())))
                });
                let text = nodes.read_on(0, 0, 999).expect_err("the id is not used");
                assert!(text.contains("shorter than 16 hex digits"), "{text}");
                assert!(matches!(nodes.filter_state(0), FilterLogs::NotUsable { .. }), "{id}");
                assert_eq!(nodes.filter_reads(), ["eth_newFilter"], "{id}");
                assert_eq!(nodes.uninstalls(), 0, "{id}");
            }
            // Sixteen digits are enough.
            let nodes = filter_node("GLF27J", &[A]);
            nodes.filter_hook(|call| {
                (call.method == "eth_newFilter")
                    .then(|| Reply::Body(result_body(&call.request, &json!("0x0123456789abcdef").to_string())))
            });
            nodes.read_on(0, 0, 999).expect_err("the stub knows no such filter");
            assert_eq!(nodes.filter_reads(), ["eth_newFilter", "eth_getFilterLogs"]);
        }

        /// T17.8.27, third row: an answer with a log of another address, another topic, a block outside the range,
        /// `removed` true, or no block number is a failure and makes the route not usable.
        #[test]
        fn t17_8_27_an_answer_with_a_log_that_does_not_match_is_not_used() {
            let changes: [(&str, fn(&mut Json)); 6] = [
                ("another address", |log| {
                    log["address"] = json!(format!("0x{}", "01".repeat(20)))
                }),
                ("another topic", |log| {
                    log["topics"] = json!([format!("0x{}", "02".repeat(32))])
                }),
                ("a block before the range", |log| {
                    log["blockNumber"] = json!(format!("{:#x}", 4_999))
                }),
                ("a block after the range", |log| {
                    log["blockNumber"] = json!(format!("{:#x}", 6_000))
                }),
                ("removed", |log| log["removed"] = json!(true)),
                ("no block number", |log| {
                    log.as_object_mut().unwrap().remove("blockNumber");
                }),
            ];
            for (place, (what, change)) in changes.into_iter().enumerate() {
                let nodes = filter_node(&format!("GLF27M{place}"), &[A]);
                let world = nodes.world.clone();
                nodes.filter_hook(move |call| {
                    (call.method == "eth_getFilterLogs").then(|| {
                        let filter = world
                            .filters
                            .lock()
                            .unwrap()
                            .get(call.request["params"][0].as_str().unwrap())
                            .cloned();
                        let filter = filter.expect("an installed filter");
                        let mut wrong = filter_log_in(&filter, 5_044);
                        change(&mut wrong);
                        let logs = json!([filter_log_in(&filter, 5_041), wrong]);
                        Reply::Body(result_body(&call.request, &logs.to_string()))
                    })
                });
                let text = nodes.read_on(0, 5_000, 5_999).expect_err(what);
                assert!(text.contains("do not match the request"), "{what}: {text}");
                assert!(matches!(nodes.filter_state(0), FilterLogs::NotUsable { .. }), "{what}");
            }
        }

        /// T17.8.27, last row: an answer that works within the hour does not make a route that is not usable work. The
        /// route became not usable while the read was under way; the read gets its logs.
        #[test]
        fn t17_8_27_a_later_answer_that_works_does_not_undo_not_usable() {
            let nodes = filter_node("GLF27L", &[A]);
            nodes.hold_replies(true);
            let mut read = Box::pin(nodes.querier_on(0).get_logs(H256::zero(), Address::zero(), 0, 999));
            block_on(poll_fn(|cx| {
                assert!(read.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            }));
            assert_eq!(nodes.filter_reads(), ["eth_newFilter"]);
            nodes.filter_not_usable(0);
            let not_usable = nodes.filter_state(0);
            nodes.hold_replies(false);
            assert_eq!(nodes.release_held(), [true]);
            let logs = block_on(read).expect("the read that was under way gets its logs");
            assert_eq!(blocks_of(&logs), logged_blocks(0, 999));
            assert_eq!(
                nodes.filter_state(0),
                not_usable,
                "an answer within the hour made the route work"
            );
        }

        /// T17.8.28, first row: a refusal of the size of more than one block on the filter route lowers the node's
        /// size, and the next filter read asks the smaller range; a refusal of one block makes the route not usable.
        #[test]
        fn t17_8_28_a_refusal_of_the_size_on_the_filter_route_lowers_the_size() {
            let nodes = filter_node("GLF28", &[A]);
            nodes.set(A, |node| node.filter_accepts = 100);
            let logs = nodes.read_on(0, 0, 999).expect("the descent on the filter route");
            assert_eq!(blocks_of(&logs), logged_blocks(0, 999));
            let sizes = nodes.filter_sizes();
            assert_eq!(sizes[..5], [1000, 500, 250, 125, 62]);
            assert!(sizes[5..].iter().all(|size| *size <= 62), "{sizes:?}");
            assert_eq!(nodes.node_window_of(0), 62);
            assert_eq!(nodes.filter_state(0), FilterLogs::Works);
            assert_eq!(nodes.window(), CAP);
            nodes.forget_filter_calls();
            nodes.read_on(0, 0, 999).unwrap();
            assert_eq!(
                nodes.filter_sizes()[0],
                62,
                "the next filter read does not start from the smaller size"
            );

            let nodes = filter_node("GLF28A", &[A]);
            nodes.set(A, |node| node.filter_accepts = 0);
            nodes.read_on(0, 0, 999).expect_err("no range is accepted");
            assert_eq!(nodes.filter_sizes(), DESCENT);
            assert!(matches!(nodes.filter_state(0), FilterLogs::NotUsable { .. }));
            assert!(nodes.window.is_refusing(&nodes.name_of(0)));
        }

        /// T17.8.28, last row: a rate-limit answer, a time bound that ends a request, or a failure of the transport,
        /// on any of the three requests, leaves the route as it was.
        #[test]
        fn t17_8_28_a_rate_limit_a_timeout_or_a_transport_failure_leaves_the_route_as_it_was() {
            type Failure = fn(&Call) -> Reply;
            let failures: [(&str, Failure); 3] = [
                ("a rate limit", |call| {
                    Reply::Body(error_body(&call.request, -32005, "request rate exceeded"))
                }),
                ("a time bound", |_| Reply::Hang),
                ("a transport failure", |_| Reply::Fail("connection reset".to_owned())),
            ];
            let methods = ["eth_newFilter", "eth_getFilterLogs", "eth_uninstallFilter"];
            for (place, (method, (what, failure))) in methods
                .into_iter()
                .flat_map(|method| failures.into_iter().map(move |failure| (method, failure)))
                .enumerate()
            {
                // The exchanges of these nodes end after 5 ms without an answer.
                let nodes = nodes_with_bound(&format!("GLF28R{place}"), &[A], CAP, 0.005);
                nodes.set(A, |node| node.accepts = 0);
                nodes.serve_filters(A);
                nodes.refuse(0);
                nodes.cut_no_request();
                for before in [FilterLogs::Unknown, FilterLogs::Works] {
                    if before == FilterLogs::Works {
                        nodes.filter_hook(|_| None);
                        nodes.read_on(0, 0, 999).unwrap();
                        nodes.wait_for_uninstalls(nodes.uninstalls().max(1));
                    }
                    assert_eq!(nodes.filter_state(0), before);
                    nodes.filter_hook(move |call| (call.method == method).then(|| failure(call)));
                    let uninstalls = nodes.uninstalls();
                    let read = nodes.read_on(0, 0, 999);
                    if method == "eth_uninstallFilter" {
                        read.expect("the read does not wait for the uninstall");
                        nodes.wait_for_uninstalls(uninstalls + 1);
                    } else {
                        read.expect_err(what);
                    }
                    // A read whose uninstall fails has got its logs: the route works.
                    let after = if method == "eth_uninstallFilter" {
                        FilterLogs::Works
                    } else {
                        before
                    };
                    assert_eq!(nodes.filter_state(0), after, "{what} on {method}");
                }
            }
        }

        /// T17.8.29, first row: two reads on one node at once; the second waits, and no two filters are in flight.
        #[test]
        fn t17_8_29_one_filter_read_per_node() {
            let nodes = filter_node("GLF29", &[A]);
            nodes.hold_replies(true);
            let mut first = Box::pin(nodes.querier_on(0).get_logs(H256::zero(), Address::zero(), 0, 999));
            let mut second = Box::pin(
                nodes
                    .querier_on(0)
                    .get_logs(H256::zero(), Address::zero(), 1_000, 1_999),
            );
            block_on(poll_fn(|cx| {
                assert!(first.as_mut().poll(cx).is_pending());
                assert!(second.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            }));
            assert_eq!(nodes.filter_reads(), ["eth_newFilter"], "a second filter in flight");
            assert!(nodes.window.filter_slot_taken(&nodes.name_of(0)));
            nodes.hold_replies(false);
            assert_eq!(nodes.release_held(), [true]);
            let (first, second) = block_on(join(first, second));
            assert_eq!(blocks_of(&first.unwrap()), logged_blocks(0, 999));
            assert_eq!(blocks_of(&second.unwrap()), logged_blocks(1_000, 1_999));
            assert_eq!(nodes.filter_reads(), [
                "eth_newFilter",
                "eth_getFilterLogs",
                "eth_newFilter",
                "eth_getFilterLogs"
            ]);
            assert!(!nodes.window.filter_slot_taken(&nodes.name_of(0)));
        }

        /// T17.8.29, last row: after a read whose request went on past its time bound, the slot is free again when
        /// that request ends; a read that does not get the slot within its own bound fails without a request.
        #[test]
        fn t17_8_29_the_slot_is_free_when_a_late_request_ends() {
            let nodes = filter_node("GLF29L", &[A]);
            let mut ends = nodes.window.background_ends();
            nodes.cut_every_open_request();
            nodes.hold_replies(true);
            let text = nodes.read_on(0, 0, 999).expect_err("the cutoff ends the read");
            assert!(text.contains("through a filter within"), "{text}");
            assert!(nodes.window.has_background(&nodes.name_of(0)));
            assert!(
                nodes.window.filter_slot_taken(&nodes.name_of(0)),
                "the late request does not hold the slot"
            );

            // Another read does not get the slot within its bound.
            let text = nodes.read_on(0, 0, 999).expect_err("no turn");
            assert!(text.contains("no turn for a log read through a filter"), "{text}");
            assert_eq!(nodes.filter_reads(), ["eth_newFilter"]);

            // The late request ends.
            nodes.hold_replies(false);
            assert_eq!(nodes.release_held(), [true]);
            assert_eq!(block_on(ends.next()), Some(nodes.name_of(0)));
            assert!(
                !nodes.window.filter_slot_taken(&nodes.name_of(0)),
                "the slot is still taken"
            );
            assert_eq!(nodes.filter_state(0), FilterLogs::Works);
            nodes.cut_no_request();
            nodes.read_on(0, 0, 999).expect("the slot is free");
        }

        /// A bound of the filter route that ends when the test sends on the channel; every bound the transport names is
        /// kept.
        fn scripted_route_bound(nodes: &Nodes) -> (oneshot::Sender<()>, Arc<Mutex<Vec<f64>>>) {
            let (fire, fired) = oneshot::channel::<()>();
            let fired = fired.shared();
            let named: Arc<Mutex<Vec<f64>>> = Arc::default();
            let into = named.clone();
            nodes.window.set_route_bound(move |secs| {
                into.lock().unwrap().push(secs);
                let fired = fired.clone();
                Box::pin(async move {
                    fired.await.ok();
                })
            });
            (fire, named)
        }

        /// The nodes of a row below: node A is refused, serves filters and never answers `silent`. No bound of the
        /// transport ends an exchange while the test runs.
        fn silent_filter_node(ticker: &str, silent: &'static str) -> Nodes {
            let nodes = nodes_with_bound(ticker, &[A, B], CAP, 1_000.);
            nodes.set(A, |node| node.accepts = 0);
            nodes.serve_filters(A);
            nodes.refuse(0);
            nodes.filter_hook(move |call| (call.method == silent).then_some(Reply::Hang));
            nodes
        }

        /// T17.8.29, last row: the slot of a late read is free at the latest at the bound of the whole route, when the
        /// node answers neither request, and when it answers `eth_newFilter` alone, whose filter is then uninstalled.
        /// That end changes no state, and it ends a try: the next read tries again.
        #[test]
        fn t17_8_29_the_slot_is_free_at_the_latest_at_the_bound_of_the_route() {
            for (place, (silent, requests, uninstalls)) in [("eth_newFilter", 1, 0), ("eth_getFilterLogs", 2, 1)]
                .into_iter()
                .enumerate()
            {
                for try_again in [false, true] {
                    let nodes = silent_filter_node(&format!("GLF29B{place}{try_again}"), silent);
                    let name = nodes.name_of(0);
                    if try_again {
                        nodes.filter_not_usable(0);
                        nodes.window.advance_skip_clock(REFUSED_RETRY_S);
                    }
                    let before = nodes.filter_state(0);
                    let (fire, named) = scripted_route_bound(&nodes);
                    nodes.cut_every_open_request();
                    nodes.read_on(0, 0, 999).expect_err("the cutoff ends the read");
                    wait_until("the silent request", || nodes.filter_reads().len() == requests);
                    assert!(nodes.window.filter_slot_taken(&name), "{silent}");
                    assert!(nodes.window.has_background(&name), "{silent}");
                    assert_eq!(nodes.uninstalls(), 0, "{silent}");
                    if try_again {
                        assert!(nodes.window.begin_filter_route(&name, None).is_none(), "{silent}");
                    }

                    fire.send(()).unwrap();
                    wait_until("the end of the late read", || !nodes.window.has_background(&name));
                    assert!(!nodes.window.filter_slot_taken(&name), "{silent}: the slot is taken");
                    nodes.wait_for_uninstalls(uninstalls);
                    assert_eq!(nodes.uninstalls(), uninstalls, "{silent}");
                    assert_eq!(nodes.filter_state(0), before, "{silent}: the bound changed the route");
                    assert!(
                        nodes.window.begin_filter_route(&name, None).is_some(),
                        "{silent}: the next read does not try the route"
                    );
                    assert_eq!(*named.lock().unwrap(), [1_000.], "not the bound of one exchange");
                }
            }
        }

        /// T17.8.29, last row, on the failover path: the read waits for the refused node, its last one, and ends at the
        /// bound of the whole route, which frees the slot.
        #[test]
        fn t17_8_29_the_slot_is_free_at_the_latest_at_the_bound_on_the_failover_path() {
            for (place, (silent, requests, uninstalls)) in [("eth_newFilter", 1, 0), ("eth_getFilterLogs", 2, 1)]
                .into_iter()
                .enumerate()
            {
                let nodes = silent_filter_node(&format!("GLF29F{place}"), silent);
                nodes.set(B, |node| node.down = true);
                let (fire, named) = scripted_route_bound(&nodes);
                let mut read = Box::pin(
                    LogsQuerier::failover(nodes.failover.clone(), nodes.window.clone(), CAP, nodes.ticker.clone())
                        .get_logs(H256::zero(), Address::zero(), 0, 999),
                );
                block_on(poll_fn(|cx| {
                    assert!(read.as_mut().poll(cx).is_pending(), "{silent}");
                    if nodes.filter_reads().len() == requests {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                }));
                assert!(nodes.window.filter_slot_taken(&nodes.name_of(0)), "{silent}");
                fire.send(()).unwrap();
                let text = match block_on(select(read, Timer::sleep(60.))) {
                    Either::Left((end, _)) => end.expect_err("no node answered"),
                    Either::Right(_) => panic!("{silent}: the route went on after its bound"),
                };
                assert!(text.contains("did not end within"), "{text}");
                assert!(!nodes.window.filter_slot_taken(&nodes.name_of(0)), "{silent}");
                nodes.wait_for_uninstalls(uninstalls);
                assert_eq!(nodes.uninstalls(), uninstalls, "{silent}");
                assert_eq!(nodes.filter_state(0), FilterLogs::Unknown, "{silent}");
                // The transport over two nodes keeps an exchange for three times its cutoff.
                assert_eq!(*named.lock().unwrap(), [3_000.], "not the bound of one exchange");
            }
        }

        /// T17.8.28, first row: a refusal of the size on the filter route that comes after the time bound of its read
        /// lowers the node's size too, whichever request it answers, and the next filter read asks the smaller range.
        #[test]
        fn t17_8_28_a_late_refusal_of_the_size_on_the_filter_route_lowers_the_size() {
            for (place, method) in ["eth_newFilter", "eth_getFilterLogs"].into_iter().enumerate() {
                let nodes = filter_node(&format!("GLF28L{place}"), &[A]);
                let (answer, late) = oneshot::channel::<Reply>();
                let late = Mutex::new(Some(late));
                let request: Arc<Mutex<Option<Json>>> = Arc::default();
                let into = request.clone();
                nodes.filter_hook(move |call| {
                    let late = (call.method == method).then(|| late.lock().unwrap().take()).flatten()?;
                    *into.lock().unwrap() = Some(call.request.clone());
                    Some(Reply::When(late))
                });
                let mut ends = nodes.window.background_ends();
                nodes.cut_every_open_request();
                nodes.read_on(0, 0, 999).expect_err("the cutoff ends the read");
                wait_until("the late request", || request.lock().unwrap().is_some());
                assert_eq!(nodes.next_size_of(0), None, "{method}");

                let request = request.lock().unwrap().take().unwrap();
                let refusal = Reply::Body(error_body(&request, LIMIT_EXCEEDED_CODE, "limit exceeded"));
                assert!(answer.send(refusal).is_ok(), "{method}: the late request has ended");
                assert_eq!(block_on(ends.next()), Some(nodes.name_of(0)));
                assert_eq!(nodes.next_size_of(0), Some(500), "{method}");
                assert_eq!(nodes.filter_state(0), FilterLogs::Unknown, "{method}");

                nodes.cut_no_request();
                nodes.forget_filter_calls();
                nodes.read_on(0, 0, 999).expect("the smaller range");
                assert_eq!(nodes.filter_sizes(), [500, 500], "{method}");
            }
        }

        /// T17.8.28, last row: a refusal of the size of one block on the filter route removes the node's next size,
        /// whether it ends a descent, comes after the time bound of its read, or is seen on the failover path. One hour
        /// later the `eth_getLogs` try ends with a rate limit, and that read asks the whole window of the node through
        /// the filter; the node gets no window of its own.
        #[test]
        fn t17_8_28_a_refusal_of_one_block_on_the_filter_route_removes_the_next_size() {
            for (place, case) in ["a descent", "a late answer", "the failover path"]
                .into_iter()
                .enumerate()
            {
                let nodes = filter_node(&format!("GLF28O{place}"), &[A]);
                nodes.set(A, |node| node.filter_accepts = 0);
                if case == "a descent" {
                    nodes.read_on(0, 0, 999).expect_err("no range is accepted");
                    assert_eq!(nodes.filter_sizes(), DESCENT);
                } else {
                    // The node has a next size from a read that ended before a smaller range was answered.
                    let rate_limited = Arc::new(AtomicBool::new(false));
                    let hook = rate_limited.clone();
                    nodes.filter_hook(move |call| {
                        hook.swap(true, AtomicOrdering::SeqCst)
                            .then(|| Reply::Body(error_body(&call.request, -32005, "request rate exceeded")))
                    });
                    nodes
                        .read_on(0, 0, 999)
                        .expect_err("the smaller range meets a rate limit");
                    assert_eq!(nodes.next_size_of(0), Some(500), "{case}");
                    nodes.filter_hook(|_| None);
                    if case == "a late answer" {
                        let mut ends = nodes.window.background_ends();
                        nodes.cut_every_open_request();
                        nodes.hold_replies(true);
                        nodes.read_on(0, 0, 0).expect_err("the cutoff ends the read");
                        assert_eq!(nodes.next_size_of(0), Some(500), "{case}");
                        nodes.hold_replies(false);
                        assert_eq!(nodes.release_held(), [true]);
                        assert_eq!(block_on(ends.next()), Some(nodes.name_of(0)));
                        nodes.cut_no_request();
                    } else {
                        nodes.read(0, 0).expect_err("the range of one block is refused");
                    }
                }
                assert!(matches!(nodes.filter_state(0), FilterLogs::NotUsable { .. }), "{case}");
                assert_eq!(nodes.next_size_of(0), None, "{case}: the next size is kept");

                nodes.window.advance_skip_clock(REFUSED_RETRY_S);
                nodes.set(A, |node| node.filter_accepts = ANY_RANGE);
                nodes.answer_with_error_from(0, -32005, "request rate exceeded");
                nodes.forget_asked();
                nodes.forget_filter_calls();
                let logs = nodes.read_on(0, 0, 999).expect("the filter works again");
                assert_eq!(blocks_of(&logs), logged_blocks(0, 999), "{case}");
                assert_eq!(nodes.ranges(), [(0, 0)], "{case}");
                assert_eq!(nodes.filter_sizes(), [CAP], "{case}");
                assert_eq!(nodes.window.own_node_window(&nodes.name_of(0), CAP), None, "{case}");
            }
        }

        /// T17.8.29, last row: a read waits for the slot, and the read before it makes the route not usable. The
        /// waiting read, of the node on its own or over the failover path, fails without a request and without a WARN
        /// line, and the hour of the route is not started again.
        #[test]
        fn t17_8_29_a_waiting_read_sends_nothing_when_the_route_became_not_usable() {
            let captured = install_log_capture();
            for (place, failover) in [false, true].into_iter().enumerate() {
                let ticker = format!("GLF29W{place}");
                let nodes = filter_node(&ticker, &[A]);
                nodes.filter_hook(|call| {
                    (call.method == "eth_getFilterLogs")
                        .then(|| Reply::Body(error_body(&call.request, -32000, "filter not found")))
                });
                nodes.hold_replies(true);
                let mut losing = Box::pin(nodes.querier_on(0).get_logs(H256::zero(), Address::zero(), 0, 999));
                let querier = if failover {
                    LogsQuerier::failover(nodes.failover.clone(), nodes.window.clone(), CAP, ticker.clone())
                } else {
                    nodes.querier_on(0)
                };
                let mut waiting = Box::pin(querier.get_logs(H256::zero(), Address::zero(), 0, 999));
                block_on(poll_fn(|cx| {
                    assert!(losing.as_mut().poll(cx).is_pending());
                    assert!(waiting.as_mut().poll(cx).is_pending());
                    Poll::Ready(())
                }));
                nodes.hold_replies(false);
                assert_eq!(nodes.release_held(), [true]);
                block_on(losing).expect_err("the filter is lost");
                let not_usable = nodes.filter_state(0);
                assert!(matches!(not_usable, FilterLogs::NotUsable { .. }));

                nodes.window.advance_skip_clock(600);
                let text = block_on(waiting).expect_err("the route is not usable");
                assert!(text.contains("became not usable"), "{text}");
                assert_eq!(nodes.filter_reads(), ["eth_newFilter", "eth_getFilterLogs"]);
                assert_eq!(nodes.asked(), [], "failover: {failover}");
                assert_eq!(nodes.filter_state(0), not_usable, "the hour was started again");
                assert!(!nodes.window.filter_slot_taken(&nodes.name_of(0)));
                if captured {
                    let warned = warn_lines_of(&ticker);
                    assert_eq!(warned.len(), 1, "failover: {failover}: {warned:#?}");
                    assert!(warned[0].contains("does not serve eth_getLogs"), "{warned:#?}");
                }
            }
        }

        /// How the `eth_getLogs` try of a refused node ends in the rows of T17.8.31.
        const TRY_ENDINGS: [&str; 5] = [
            "a refusal",
            "a rate limit",
            "a time bound",
            "a transport failure",
            "a dropped read",
        ];

        /// A read of the blocks 0 to 999 of the refused node A whose try of `eth_getLogs`, the first request of the
        /// read, ends as `ending` says. `None` when the read is dropped during the try.
        fn read_whose_try_ends_with(nodes: &Nodes, ending: &str) -> Option<Result<Vec<Log>, String>> {
            nodes.forget_asked();
            nodes.set(A, |node| node.logs_down = ending == "a transport failure");
            match ending {
                "a rate limit" => nodes.answer_with_error_from(0, -32005, "request rate exceeded"),
                "a time bound" => {
                    *nodes.world.stays_open_from.lock().unwrap() = Some(0);
                    // The cutoff ends the first request of the read, the try, and no other.
                    let first = AtomicBool::new(true);
                    nodes.window.set_request_cutoff(move || {
                        if first.swap(false, AtomicOrdering::SeqCst) {
                            Box::pin(futures::future::ready(()))
                        } else {
                            Box::pin(futures::future::pending())
                        }
                    });
                },
                "a dropped read" => return nodes.read_cut_at(0, 0, 999, 1),
                _ => (),
            }
            let read = nodes.read_on(0, 0, 999);
            nodes.cut_no_request();
            Some(read)
        }

        /// T17.8.31, first three rows: while the filter route works, one read in an hour tries `eth_getLogs`, however
        /// the try ends, and goes on through the filter route; the next reads of the hour go straight to the filter.
        #[test]
        fn t17_8_31_one_read_in_an_hour_tries_a_node_that_is_read_through_a_filter() {
            for (place, ending) in TRY_ENDINGS.into_iter().enumerate() {
                let nodes = filter_node(&format!("GLF31A{place}"), &[A]);
                nodes.read_on(0, 0, 999).expect("the read through a filter");
                assert_eq!(nodes.filter_state(0), FilterLogs::Works);
                assert_eq!(nodes.asked(), []);
                nodes.window.advance_skip_clock(REFUSED_RETRY_S);
                for hour in [1, 2] {
                    nodes.forget_filter_calls();
                    match read_whose_try_ends_with(&nodes, ending) {
                        Some(read) => {
                            let logs = read.unwrap_or_else(|e| panic!("{ending}, hour {hour}: {e}"));
                            assert_eq!(blocks_of(&logs), logged_blocks(0, 999), "{ending}, hour {hour}");
                            assert_eq!(nodes.filter_sizes(), [1000], "{ending}, hour {hour}");
                        },
                        None => assert_eq!(nodes.filter_sizes(), Vec::<u64>::new(), "{ending}, hour {hour}"),
                    }
                    assert_eq!(nodes.ranges(), [(0, 0)], "{ending}, hour {hour}: not one try");

                    nodes.forget_asked();
                    for ahead_s in [0, REFUSED_RETRY_S - 600] {
                        nodes.window.advance_skip_clock(ahead_s);
                        let logs = nodes.read_on(0, 0, 999).expect("the read through a filter");
                        assert_eq!(blocks_of(&logs), logged_blocks(0, 999), "{ending}, hour {hour}");
                        assert_eq!(nodes.asked(), [], "{ending}, hour {hour}: a second try");
                    }
                    nodes.window.advance_skip_clock(600);
                }
                assert!(nodes.window.is_refusing(&nodes.name_of(0)), "{ending}");
            }
        }

        /// T17.8.31, fourth row: when the filter route is not usable, the read after a try that ended without an answer
        /// and without a refusal makes the try again.
        #[test]
        fn t17_8_31_the_next_read_tries_again_while_the_filter_route_is_not_usable() {
            for (place, ending) in TRY_ENDINGS.into_iter().enumerate().skip(1) {
                let nodes = filter_node(&format!("GLF31N{place}"), &[A]);
                nodes.window.advance_skip_clock(REFUSED_RETRY_S);
                nodes.filter_not_usable(0);
                for read in [1, 2] {
                    if let Some(end) = read_whose_try_ends_with(&nodes, ending) {
                        end.expect_err("neither route answers");
                    }
                    assert_eq!(nodes.ranges(), [(0, 0)], "{ending}, read {read}");
                }
                assert_eq!(nodes.filter_calls(), [], "{ending}");
            }
        }

        /// The INFO lines of the filter route (item 8): once when it first works, once when it becomes not usable,
        /// once when it works again; no WARN line of the route, and the transport's line of an answer that makes the
        /// route not usable at DEBUG.
        #[test]
        fn t17_8_27_the_lines_of_the_filter_route() {
            let captured = install_log_capture();
            let nodes = filter_node("GLF27G", &[A]);
            let lost = Arc::new(AtomicBool::new(false));
            let hook = lost.clone();
            nodes.filter_hook(move |call| {
                (call.method == "eth_getFilterLogs" && hook.swap(false, AtomicOrdering::SeqCst))
                    .then(|| Reply::Body(error_body(&call.request, -32000, "filter not found")))
            });
            nodes.read_on(0, 0, 999).unwrap();
            nodes.read_on(0, 0, 999).unwrap();
            lost.store(true, AtomicOrdering::SeqCst);
            nodes.read_on(0, 0, 999).expect_err("the filter is lost");
            nodes.window.advance_skip_clock(REFUSED_RETRY_S);
            nodes.read_on(0, 0, 999).unwrap();
            nodes.read_on(0, 0, 999).unwrap();
            if !captured {
                return;
            }
            let lines: Vec<String> = captured_log_lines()
                .into_iter()
                .filter(|line| line.contains("[GLF27G]"))
                .collect();
            let count = |level: &str, text: &str| {
                lines
                    .iter()
                    .filter(|line| line.starts_with(level) && line.contains(text))
                    .count()
            };
            assert_eq!(count("INFO", "serves its log reads through a filter"), 1, "{lines:#?}");
            assert_eq!(
                count("INFO", "cannot serve log reads through a filter"),
                1,
                "{lines:#?}"
            );
            assert_eq!(
                count("INFO", "serves log reads through a filter again"),
                1,
                "{lines:#?}"
            );
            // The WARN line of the refusal stays; the route writes none.
            assert_eq!(count("WARN", "does not serve eth_getLogs"), 1, "{lines:#?}");
            assert_eq!(count("WARN", "filter"), 0, "{lines:#?}");
            assert_eq!(
                count(
                    "DEBUG",
                    "answered eth_getFilterLogs with error -32000: filter not found"
                ),
                1
            );
        }
    }

    #[test]
    fn a_lookback_answer_is_checked_before_a_size_refusal_and_a_refusal_of_logs() {
        for message in [
            "pruned",
            "missing trie node",
            "header not found",
            "block is too old",
            "ancient block",
            "History is not available",
            "history unavailable for this range",
        ] {
            assert!(lookback_failure(message), "{message}");
            assert_eq!(classify_logs_error(LIMIT_EXCEEDED_CODE, message), LogsError::Lookback);
            assert_eq!(classify_logs_error(METHOD_NOT_FOUND_CODE, message), LogsError::Lookback);
        }
        // "history" alone, or "not available" alone, is no lookback answer.
        assert!(!lookback_failure("history"));
        assert!(!lookback_failure("eth_getLogs is not available"));
        assert!(!lookback_failure("pruning is off (node http://pruned.example)"));
    }

    /// T17.8.23, second paragraph of item 4: the rate-limit phrases, checked before the size phrases and before a
    /// refusal of logs, whatever the code.
    #[test]
    fn t17_8_23_a_rate_limit_answer_is_checked_before_a_size_refusal_and_a_refusal_of_logs() {
        for message in [
            "request rate exceeded",
            "daily request count exceeded",
            "Rate limit exceeded for this block range",
            "rate-limited",
            "RateLimit reached",
            "Too Many Requests",
            "out of credits",
            "monthly quota exceeded",
            "throttled: more than 10 requests per second",
            "eth_getLogs throttling is not available",
        ] {
            assert!(rate_limit_failure(message), "{message}");
            for code in [LIMIT_EXCEEDED_CODE, -32602, -32000, METHOD_NOT_FOUND_CODE] {
                assert_eq!(classify_logs_error(code, message), LogsError::RateLimited, "{message}");
            }
            assert!(!LogsError::RateLimited.refuses_node(1));
        }
        // A bare "limit exceeded" is a refusal of the size, as is a range phrase without a rate-limit phrase.
        assert!(!rate_limit_failure("limit exceeded"));
        assert!(matches!(
            classify_logs_error(LIMIT_EXCEEDED_CODE, "limit exceeded"),
            LogsError::Size(_)
        ));
        assert!(matches!(
            classify_logs_error(-32000, "query exceeds max block range 1000"),
            LogsError::Size(_)
        ));
        // The node's name the transport appends takes no part.
        assert!(!rate_limit_failure("limit exceeded (node http://quota.example)"));
        // A lookback answer stays one.
        assert_eq!(
            classify_logs_error(LIMIT_EXCEEDED_CODE, "header not found, request rate exceeded"),
            LogsError::Lookback
        );
    }

    #[test]
    fn a_refusal_of_logs_needs_the_code_or_the_method_with_a_phrase() {
        assert!(logs_refusal(METHOD_NOT_FOUND_CODE, "Method not found"));
        for phrase in [
            "not found",
            "does not exist",
            "not supported",
            "unsupported",
            "disabled",
            "not available",
        ] {
            assert!(
                logs_refusal(-32000, &format!("the method eth_getLogs {phrase}")),
                "{phrase}"
            );
            assert!(logs_refusal(-32000, &format!("ETH_GETLOGS {phrase}")), "{phrase}");
            assert!(!logs_refusal(-32000, &format!("the method {phrase}")), "{phrase}");
        }
        assert!(!logs_refusal(-32000, "eth_getLogs failed"));
        // The node's name the transport appends takes no part.
        assert!(!logs_refusal(
            -32000,
            "internal error (node http://eth_getlogs-disabled.example)"
        ));
        // A size refusal comes before a refusal of logs.
        assert!(matches!(
            classify_logs_error(-32000, "eth_getLogs is not supported for more than 100 blocks"),
            LogsError::Size(_)
        ));
        assert_eq!(
            classify_logs_error(-32000, "eth_getLogs is not supported"),
            LogsError::NotServed
        );
        assert_eq!(classify_logs_error(-32000, "internal error"), LogsError::Other);
    }
}
