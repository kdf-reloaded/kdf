//! # Purpose
//!
//! What a platform coin and its tokens know together of their configured nodes (CRD ch.35, status note of 2026-12-16
//! after T35.47, items (a), (c), (d) and (k)): the health record of ch.64, the nonce kind of every node, and the one
//! check of a node that may run at a time.
//!
//! # Public exports
//!
//! - [`NodeSet`] — the shared set, one entry for every configured node.
//! - [`NodePlace`] — one node of a set: what a `Web3Instance` and a node of the transport hold. Everything that is told
//!   to the record goes through it.
//! - [`NonceKind`] — which nonce request a node serves.
//! - [`CheckOutcome`] / [`CheckFailure`] — how a check ended.
//! - `NodeSet::capabilities` — what each node can do for a swap (CRD ch.35, status note of 2026-12-19 after T35.56).
//! - `NodeSet::calls` — the requests sent to each node (CRD ch.35, status note of 2026-12-26 after T35.67).
//!
//! # Invariants
//!
//! - The set opens no connection: the transport makes the exchanges and the checks, and reports them here.
//! - None of the locks here is held across an `.await`. The order of locking is the check slot, then the record.
//! - A node is named by its host-only form with the ticker and its list position in a log line (R35.1.14, R35.1.16),
//!   and by `host[:port]` in an error text.

use super::transport::NODE_CUTOFF_S;
use crate::eth::eth_call_counts::CallCounts;
use crate::eth::eth_node_capability::NodeCapabilities;
use crate::node_health::{FailureOutcome, FailureReason, NodeFailure, NodeHealth, NodeHealthBook, NodeHoldSettings,
                         NodeState};
use crate::node_url::{host_only, ListedNode, NodeSlot};
use crate::swap_evidence::node_name;
use common::log::{debug, info, warn};
use common::now_float;
use futures::channel::oneshot;
use futures::future::{FutureExt, Shared};
use parking_lot::Mutex;
use std::fmt;
use std::sync::Arc;

/// Which request tells the pending nonce of a node (item (c)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NonceKind {
    /// Never learned. The node is read as one of the kind [`NonceKind::TransactionCount`].
    Unknown,
    /// The node serves `parity_nextNonce`.
    ParityNextNonce,
    /// The node is asked `eth_getTransactionCount` for the pending state.
    TransactionCount,
}

impl NonceKind {
    /// The kind that the text of `web3_clientVersion` names.
    pub(super) fn of_client_version(version: &str) -> NonceKind {
        if version.contains("Parity") || version.contains("parity") {
            NonceKind::ParityNextNonce
        } else {
            NonceKind::TransactionCount
        }
    }
}

/// Why a node did not pass its check.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CheckFailure {
    pub(crate) reason: FailureReason,
    /// What the node did, for a log line; scrubbed of the node's URL.
    pub(crate) text: String,
}

/// The end of the question for the nonce kind of a node, for everyone who waits for it.
pub(super) type KindWait = Shared<oneshot::Receiver<()>>;

/// How the check of a node ended.
pub(crate) type CheckOutcome = Result<(), CheckFailure>;

/// The outcome of a check that runs, for everyone who waits for it.
pub(super) type CheckWait = Shared<oneshot::Receiver<CheckOutcome>>;

/// Waits for the outcome of a check. A check that ended without one, because the runtime is going down, was not passed.
pub(super) async fn outcome_of(check: CheckWait) -> CheckOutcome {
    check.await.unwrap_or_else(|_| {
        Err(CheckFailure {
            reason: FailureReason::Timeout,
            text: "the check was ended".to_owned(),
        })
    })
}

struct SetNode {
    /// The host-only form of the node, for log lines.
    label: String,
    /// `host[:port]`, for error texts.
    name: String,
    slot: NodeSlot,
    nonce_kind: Mutex<NonceKind>,
    kind_question: Mutex<KindQuestion>,
    /// The check that runs (item (d)).
    running_check: Mutex<Option<CheckWait>>,
}

/// The one question for a nonce kind that stayed unknown after a check (item (c)).
#[derive(Default)]
struct KindQuestion {
    /// How many checks of the node have ended.
    checks: u64,
    /// The value of `checks` when the question was last asked.
    asked_after: Option<u64>,
    running: Option<KindWait>,
}

/// The configured nodes of a platform coin, shared with its tokens. See the module documentation.
pub(crate) struct NodeSet {
    book: NodeHealthBook,
    nodes: Vec<SetNode>,
    /// Held around a report, so that of two answers at the same time only one ends the hold and writes the line.
    reports: Mutex<()>,
    /// After how many seconds without an answer an exchange and a check are a `timeout` (items (b) and (c)).
    silence_s: f64,
    /// What each node can do for a swap (CRD ch.35, status note of 2026-12-19 after T35.56, item 1).
    capabilities: NodeCapabilities,
    /// The requests sent to each node (CRD ch.35, status note of 2026-12-26 after T35.67).
    calls: CallCounts,
}

impl fmt::Debug for NodeSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let nodes: Vec<&str> = self.nodes.iter().map(|node| node.name.as_str()).collect();
        f.debug_struct("NodeSet")
            .field("nodes", &nodes)
            .field("book", &self.book)
            .finish()
    }
}

impl NodeSet {
    /// The set of `nodes`, the configured nodes of a coin in the order drawn at activation. Each is left out until it
    /// passes its check (R64.2 item 1), and its nonce kind is unknown.
    pub(crate) fn new(nodes: &[ListedNode], settings: NodeHoldSettings) -> Arc<NodeSet> {
        Self::with_silence(nodes, settings, NODE_CUTOFF_S)
    }

    /// [`Self::new`] with `silence_s` in place of the 10 s.
    pub(crate) fn with_silence(nodes: &[ListedNode], settings: NodeHoldSettings, silence_s: f64) -> Arc<NodeSet> {
        let set_node = |node: &ListedNode| SetNode {
            label: host_only(&node.url),
            name: node_name(&node.url),
            slot: node.slot.clone(),
            nonce_kind: Mutex::new(NonceKind::Unknown),
            kind_question: Mutex::default(),
            running_check: Mutex::new(None),
        };
        let names = nodes
            .iter()
            .map(|node| node.slot.line("", &host_only(&node.url), ""))
            .collect();
        let ticker = nodes.first().map_or("", |node| node.slot.ticker());
        Arc::new(NodeSet {
            book: NodeHealthBook::new(nodes.len(), settings),
            nodes: nodes.iter().map(set_node).collect(),
            reports: Mutex::new(()),
            silence_s,
            capabilities: NodeCapabilities::new(names),
            calls: CallCounts::new(ticker, nodes.len(), now_float()),
        })
    }

    /// The places of the nodes, in the order the nodes were given.
    pub(crate) fn places(self: &Arc<Self>) -> Vec<NodePlace> {
        let place = |index| NodePlace {
            set: self.clone(),
            index,
        };
        (0..self.nodes.len()).map(place).collect()
    }

    /// The record of the nodes (ch.64). It is read here; what an exchange or a check showed is told to a [`NodePlace`].
    pub(crate) fn book(&self) -> &NodeHealthBook { &self.book }

    pub(crate) fn silence_s(&self) -> f64 { self.silence_s }

    /// What each node can do for a swap; the tokens of the platform share it.
    pub(crate) fn capabilities(&self) -> &NodeCapabilities { &self.capabilities }

    /// The requests sent to the nodes since the set was made; the tokens of the platform count on it.
    pub(crate) fn calls(&self) -> &CallCounts { &self.calls }
}

/// One node of a [`NodeSet`].
#[derive(Clone, Debug)]
pub(crate) struct NodePlace {
    set: Arc<NodeSet>,
    index: usize,
}

impl NodePlace {
    pub(crate) fn set(&self) -> &Arc<NodeSet> { &self.set }

    /// The index of the node in its set, which is its index in the record.
    pub(crate) fn index(&self) -> usize { self.index }

    fn node(&self) -> &SetNode { &self.set.nodes[self.index] }

    /// `host[:port]`, the form in which an error text names the node.
    pub(super) fn name(&self) -> &str { &self.node().name }

    /// The position of the node in the list the activation request gave, from 1 (CRD ch.35 R35.1.16).
    pub(crate) fn position(&self) -> usize { self.node().slot.position() }

    /// What the record knows of the node now.
    pub(crate) fn health(&self) -> Option<NodeHealth> { self.set.book.health(self.index, now_float()) }

    /// Whether the check of the node is due (R64.6 item 2).
    pub(super) fn check_is_due(&self) -> bool { self.set.book.due_checks(now_float()).contains(&self.index) }

    pub(crate) fn nonce_kind(&self) -> NonceKind { *self.node().nonce_kind.lock() }

    /// The node has told its kind; a kind that is known stays until then.
    pub(super) fn set_nonce_kind(&self, kind: NonceKind) { *self.node().nonce_kind.lock() = kind; }

    /// The question for the kind of the node that runs; else the one that `start` starts, when none was asked since the
    /// latest check ended. `None` when it was: the node keeps its kind, known or not, until its next check.
    pub(super) fn ask_kind_once(&self, start: impl FnOnce(KindTicket)) -> Option<KindWait> {
        let mut question = self.node().kind_question.lock();
        if question.running.is_some() || question.asked_after == Some(question.checks) {
            return question.running.clone();
        }
        let (sender, receiver) = oneshot::channel();
        let wait = receiver.shared();
        question.asked_after = Some(question.checks);
        question.running = Some(wait.clone());
        drop(question);
        start(KindTicket {
            place: self.clone(),
            _sender: sender,
        });
        Some(wait)
    }

    /// The node gave a result to the request `method`.
    pub(super) fn served(&self, method: &str) {
        self.answered(|book, now| book.served_request(self.index, now, method))
    }

    /// The node answered with an error about the request.
    pub(super) fn responded(&self) { self.answered(|book, now| book.responded(self.index, now)) }

    /// The node passed its check, which is a result as well.
    pub(super) fn passed_check(&self) {
        self.answered(|book, now| {
            book.check_passed(self.index, now);
            book.served(self.index, now);
        })
    }

    fn answered(&self, report: impl FnOnce(&NodeHealthBook, f64)) {
        let state = |now| self.set.book.health(self.index, now).map(|health| health.state);
        let comes_back = {
            let _report = self.set.reports.lock();
            let now = now_float();
            let before = state(now);
            report(&self.set.book, now);
            before != Some(NodeState::Active) && state(now) == Some(NodeState::Active)
        };
        if comes_back {
            info!("{}", self.line(" answers again"));
        }
    }

    /// An exchange with the node that began at `began`, or a check as a whole, failed. Writes the line of a hold (item
    /// (k)).
    pub(super) fn failed(&self, began: f64, failure: NodeFailure) {
        let reason = failure.reason.name();
        let outcome = {
            let _report = self.set.reports.lock();
            self.set.book.failed(self.index, began, now_float(), failure)
        };
        let on_hold = |secs: f64| self.line(&format!(" is on hold for {secs:.0} s ({reason})"));
        match outcome {
            FailureOutcome::NewHold { secs, row: 1 } => warn!("{}", on_hold(secs)),
            FailureOutcome::NewHold { secs, .. } | FailureOutcome::SameFailure { lengthened: Some(secs) } => {
                debug!("{}", on_hold(secs))
            },
            FailureOutcome::SameFailure { lengthened: None } => (),
        }
    }

    fn line(&self, after: &str) -> String { self.node().slot.line("EVM RPC ", &self.node().label, after) }

    /// The check of the node that runs; else, when `wanted` holds for what the record knows of the node now, the one
    /// that `start` starts. `None` when none runs and none is wanted. `wanted` is asked while no check can begin or
    /// end, so a node never has two at a time and no check follows one that has just answered the question.
    pub(super) fn check_or_start(
        &self,
        wanted: impl FnOnce(&NodeHealth) -> bool,
        start: impl FnOnce(CheckTicket),
    ) -> Option<CheckWait> {
        let mut running = self.node().running_check.lock();
        if let Some(check) = &*running {
            return Some(check.clone());
        }
        if !wanted(&self.health()?) {
            return None;
        }
        let (sender, receiver) = oneshot::channel();
        let check = receiver.shared();
        *running = Some(check.clone());
        drop(running);
        start(CheckTicket {
            place: self.clone(),
            sender: Some(sender),
        });
        Some(check)
    }

    /// The node has passed its check and is of the kind `kind`, and nothing has been heard from it since.
    #[cfg(test)]
    pub(crate) fn pass_for_test(&self, kind: NonceKind) {
        self.set.book.check_passed(self.index, now_float());
        self.set_nonce_kind(kind);
    }

    /// Ends the hold of the node as if its time had passed.
    #[cfg(test)]
    pub(crate) fn lapse_hold_for_test(&self) { self.set.book.lapse_for_test(self.index) }
}

/// The right to make the one check of a node. While it is held, whoever needs the outcome waits for it; dropping it
/// without an outcome lets the next one make the check.
pub(super) struct CheckTicket {
    place: NodePlace,
    sender: Option<oneshot::Sender<CheckOutcome>>,
}

impl CheckTicket {
    pub(super) fn place(&self) -> &NodePlace { &self.place }

    /// Gives the outcome to everyone who waits for it. The record has been told before.
    pub(super) fn end(mut self, outcome: CheckOutcome) {
        self.place.node().kind_question.lock().checks += 1;
        self.free();
        if let Some(sender) = self.sender.take() {
            // Nobody may be waiting.
            let _ = sender.send(outcome);
        }
    }

    fn free(&self) { *self.place.node().running_check.lock() = None; }
}

impl Drop for CheckTicket {
    fn drop(&mut self) {
        if self.sender.is_some() {
            self.free();
        }
    }
}

/// The right to ask a node for its nonce kind. Dropping it ends the question for everyone who waits for it.
pub(super) struct KindTicket {
    place: NodePlace,
    _sender: oneshot::Sender<()>,
}

impl Drop for KindTicket {
    fn drop(&mut self) { self.place.node().kind_question.lock().running = None; }
}
