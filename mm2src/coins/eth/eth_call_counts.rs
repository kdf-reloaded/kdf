//! The count of the requests sent to the nodes of an EVM platform (CRD ch.35, status note of 2026-12-26 after T35.67).
//!
//! # Purpose
//!
//! Every JSON-RPC request the EVM coin layer sends to a node of a platform is counted once per attempt, when it is sent,
//! by node, method and caller (items 1 and 2). The counts live in memory from the platform's activation to the end of
//! its coin session (item 3). `node_status` shows them (item 4), and once an hour one INFO line sums up the hour that
//! ended, when a request was sent in it (item 5).
//!
//! # Public exports
//!
//! - [`CallCounts`] — the counts of one node set; [`NodeSet`](super::alloy_compat::node_set::NodeSet) holds it, so the
//!   tokens of a platform count on it.
//! - [`CallTotals`] — a total with its split by method, as `node_status` shows it.
//! - [`CALL_COUNT_LINE_EVERY_S`] — the time between two lines.
//! - `EthCoin::call_count_lines` — the timer of the lines of a platform.
//!
//! # Invariants
//!
//! - Counting never changes a request: the transport counts before it sends, and nothing here is read by a request.
//! - The lock is never held across an `.await`, and a count costs a few hash-map updates.
//! - The line names no node; the per-node counts are only in `node_status`.

use super::eth_node_capability::ProbeClock;
use super::{EthCoin, EthCoinImpl, EthCoinType};
use common::log::info;
use common::request_caller::RequestCaller;
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::{Arc, Weak};

/// The time between two lines of the counts, in seconds (item 5).
pub const CALL_COUNT_LINE_EVERY_S: f64 = 3_600.;

/// A total and its split by method (item 4).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CallTotals {
    pub total: u64,
    pub by_method: BTreeMap<String, u64>,
}

/// What `node_status` shows of the counts of a node set beside those of each node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CallsView {
    /// When the counts started, UNIX seconds.
    pub(crate) since: u64,
    /// The counts of each node, by its index in the set; taken under the same lock as [`Self::by_caller`], so the two
    /// add up to the same total.
    pub(crate) nodes: Vec<CallTotals>,
    /// The counts of each caller that sent a request, over all nodes, by the caller's name.
    pub(crate) by_caller: BTreeMap<&'static str, CallTotals>,
}

/// The counts by method of one key.
type ByMethod = HashMap<String, u64>;

#[derive(Debug, Default)]
struct Counts {
    /// By node index, then by method.
    nodes: Vec<ByMethod>,
    /// By caller, then by method, over all nodes.
    callers: HashMap<RequestCaller, ByMethod>,
    /// The requests since the last line, by method.
    window_methods: ByMethod,
    /// The requests since the last line, by caller.
    window_callers: HashMap<RequestCaller, u64>,
}

/// One more request of `method` in `by_method`.
fn add_one(by_method: &mut ByMethod, method: &str) {
    match by_method.get_mut(method) {
        Some(count) => *count += 1,
        None => {
            by_method.insert(method.to_owned(), 1);
        },
    }
}

fn totals(by_method: &ByMethod) -> CallTotals {
    CallTotals {
        total: by_method.values().sum(),
        by_method: by_method
            .iter()
            .map(|(method, count)| (method.clone(), *count))
            .collect(),
    }
}

/// `<name> <n>, ...`, highest count first, a tie in the order of the name.
fn ranked<'a>(counts: impl Iterator<Item = (&'a str, u64)>) -> String {
    let mut counts: Vec<(&str, u64)> = counts.collect();
    counts.sort_by(|(name_a, count_a), (name_b, count_b)| count_b.cmp(count_a).then(name_a.cmp(name_b)));
    counts
        .into_iter()
        .map(|(name, count)| format!("{name} {count}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The counts of the requests sent to the nodes of one node set. See the module documentation.
#[derive(Debug)]
pub struct CallCounts {
    /// The ticker the lines start with: that of the coin whose activation request gave the node list (CRD ch.35
    /// R35.1.16).
    ticker: String,
    since: u64,
    counts: Mutex<Counts>,
}

impl CallCounts {
    /// The counts of a set of `nodes` nodes of the coin `ticker`, all zero from `since`, UNIX seconds.
    pub(crate) fn new(ticker: &str, nodes: usize, since: f64) -> CallCounts {
        CallCounts {
            ticker: ticker.to_owned(),
            since: since.max(0.) as u64,
            counts: Mutex::new(Counts {
                nodes: vec![ByMethod::new(); nodes],
                ..Counts::default()
            }),
        }
    }

    /// One attempt of the request `method` at the node `index`, under `caller` (items 1 and 2).
    pub(crate) fn count(&self, index: usize, method: &str, caller: RequestCaller) {
        let mut counts = self.counts.lock();
        let Counts {
            nodes,
            callers,
            window_methods,
            window_callers,
        } = &mut *counts;
        if let Some(node) = nodes.get_mut(index) {
            add_one(node, method);
        }
        add_one(callers.entry(caller).or_default(), method);
        add_one(window_methods, method);
        *window_callers.entry(caller).or_default() += 1;
    }

    /// The start, the counts of each node and those by caller (item 4).
    pub(crate) fn view(&self) -> CallsView {
        let counts = self.counts.lock();
        CallsView {
            since: self.since,
            nodes: counts.nodes.iter().map(totals).collect(),
            by_caller: counts
                .callers
                .iter()
                .map(|(caller, by_method)| (caller.name(), totals(by_method)))
                .collect(),
        }
    }

    /// The line of the time since the last one, which starts the next time (item 5); `None` when no request was sent in
    /// it.
    pub(crate) fn take_window_line(&self) -> Option<String> {
        let (methods, callers) = {
            let mut counts = self.counts.lock();
            (
                std::mem::take(&mut counts.window_methods),
                std::mem::take(&mut counts.window_callers),
            )
        };
        let total: u64 = methods.values().sum();
        if total == 0 {
            return None;
        }
        Some(format!(
            "[{}] EVM node requests in the last {} s: {total}; by method: {}; by caller: {}",
            self.ticker,
            CALL_COUNT_LINE_EVERY_S,
            ranked(methods.iter().map(|(method, count)| (method.as_str(), *count))),
            ranked(callers.iter().map(|(caller, count)| (caller.name(), *count))),
        ))
    }
}

impl EthCoin {
    /// The counts of this coin's nodes; `None` for a coin without nodes.
    pub(crate) fn call_counts(&self) -> Option<&CallCounts> {
        self.web3_instances.first().map(|instance| instance.place.set().calls())
    }

    /// The timer of the lines of this platform (item 5): every [`CALL_COUNT_LINE_EVERY_S`] of `clock` the line of the
    /// time that ended, until the instance is gone. `None` for a token, a TRON coin and a coin without nodes.
    pub(crate) fn call_count_lines(
        &self,
        clock: Arc<dyn ProbeClock>,
    ) -> Option<impl Future<Output = ()> + Send + 'static> {
        if !matches!(self.coin_type, EthCoinType::Eth) || self.web3_instances.is_empty() {
            return None;
        }
        Some(run_call_count_lines(Arc::downgrade(&self.0), clock))
    }
}

async fn run_call_count_lines(coin: Weak<EthCoinImpl>, clock: Arc<dyn ProbeClock>) {
    loop {
        clock.sleep(CALL_COUNT_LINE_EVERY_S).await;
        let Some(fields) = coin.upgrade() else {
            return;
        };
        if let Some(line) = EthCoin(fields).call_counts().and_then(CallCounts::take_window_line) {
            info!("{line}");
        }
    }
}
