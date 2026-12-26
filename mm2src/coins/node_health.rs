//! # Purpose
//!
//! One record of the health of a coin's nodes, with the same rules for every coin family (CRD ch.64): a node that
//! fails is put on hold for a growing time and comes back by itself, and a node that has not passed its family's check
//! is asked by no request.
//!
//! # Public exports
//!
//! - [`NodeHealthBook`] — the record of one coin: the order in which a request asks the nodes, the checks that are due,
//!   and what the family reports about every exchange.
//! - [`NodeFailure`] / [`FailureReason`] — a failure of a node and its reason (R64.3).
//! - [`FailureOutcome`], [`OrderedNode`], [`NodeHealth`], [`NodeState`], [`HoldReason`], [`LeftOutCause`] — what the book
//!   answers.
//! - [`classify_http`], [`classify_json_rpc`], [`undecodable_answer`], [`AnswerTo`], [`FAILURE_BODY_BOUND`] — the shared
//!   mapping of HTTP and JSON-RPC answers to failures (R64.3).
//! - [`json_rpc_error_of_http`] / [`JsonRpcError`] — the JSON-RPC error that is the answer of a node which sent it
//!   with a failure status, by the same conditions.
//! - [`NodeHoldSettings`] / [`NodeHoldConfError`] — the two `MM2.json` keys (R64.5).
//!
//! # Invariants
//!
//! - The book knows no coin family, opens no connection and logs nothing. Its state is a pure function of what it was
//!   told and of the times it was given (wall-clock seconds since the epoch), so it is tested with timestamps alone.
//! - No failure and no answer takes a node out of the book. Only a passed check clears the left-out mark (R64.2).
//! - The book has one lock of its own and calls nothing while it holds it, so a caller may hold a lock of its own when
//!   it calls the book.
//! - A node is named by its index, the order in which the nodes were given. A call that names an index the book does
//!   not have changes nothing, and such an index is in no answer.

mod answers;
mod settings;
#[cfg(test)] mod tests;

pub use answers::{classify_http, classify_json_rpc, json_rpc_error_of_http, undecodable_answer, AnswerTo,
                  JsonRpcError, FAILURE_BODY_BOUND};
pub use settings::{NodeHoldConfError, NodeHoldSettings, NODE_HOLD_CAP_KEY, NODE_HOLD_START_KEY};

use parking_lot::Mutex;
use std::time::Duration;

/// The fewest free nodes of the coin at the moment a hold starts for that hold to double (R64.4 item 3).
const DOUBLING_MIN_FREE_NODES: usize = 3;

/// Why a node failed (R64.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureReason {
    /// No connection, or the connection broke: name resolution, connecting, the TLS handshake, the certificate.
    Unreachable,
    /// The bound of the request passed without an answer.
    Timeout,
    /// The node failed on its side, or its answer cannot be decoded.
    ServerError,
    /// The node asks the client to slow down.
    SlowDown,
    /// The node refuses the client (HTTP 401 or 403).
    Refused,
    /// The node does not have the resource asked for (HTTP 404).
    NotFound,
    /// The family's check got an answer of the wrong kind. Leaves the node out.
    WrongKind,
    /// The node's chain is not the coin's. Leaves the node out.
    WrongChain,
    /// The node is behind the others, or reports itself not synced.
    Lagging,
}

impl FailureReason {
    /// The name of the reason in R64.3, for log lines and status answers.
    pub fn name(self) -> &'static str {
        match self {
            FailureReason::Unreachable => "unreachable",
            FailureReason::Timeout => "timeout",
            FailureReason::ServerError => "server_error",
            FailureReason::SlowDown => "slow_down",
            FailureReason::Refused => "refused",
            FailureReason::NotFound => "not_found",
            FailureReason::WrongKind => "wrong_kind",
            FailureReason::WrongChain => "wrong_chain",
            FailureReason::Lagging => "lagging",
        }
    }

    /// The mark a failure with this reason sets (R64.2 item 1).
    fn leaves_out(self) -> Option<LeftOutCause> {
        match self {
            FailureReason::WrongChain => Some(LeftOutCause::WrongChain),
            FailureReason::WrongKind => Some(LeftOutCause::WrongKind),
            _ => None,
        }
    }
}

/// One failure of a node, as its family reports it to [`NodeHealthBook::failed`].
#[derive(Clone, Debug, PartialEq)]
pub struct NodeFailure {
    pub reason: FailureReason,
    /// The seconds the node asked the client to wait; read for [`FailureReason::SlowDown`] only (R64.4 item 4).
    pub named_secs: Option<f64>,
    /// The kind of the request that failed, see [`NodeFailure::to_request`].
    pub request: Option<String>,
}

impl NodeFailure {
    pub fn new(reason: FailureReason) -> NodeFailure {
        NodeFailure {
            reason,
            named_secs: None,
            request: None,
        }
    }

    /// The node asks the client to slow down, for `named_secs` when it names a time.
    pub fn slow_down(named_secs: Option<f64>) -> NodeFailure {
        NodeFailure {
            named_secs,
            ..NodeFailure::new(FailureReason::SlowDown)
        }
    }

    /// Names the kind of the request that failed (for example the JSON-RPC method). It matters for
    /// [`FailureReason::Refused`] and [`FailureReason::NotFound`] only: such a hold is ended by a result of the same
    /// kind ([`NodeHealthBook::served_request`]), or by a passed check (R64.6 item 1).
    pub fn to_request(mut self, kind: &str) -> NodeFailure {
        self.request = Some(kind.to_owned());
        self
    }
}

/// Why a node is left out (R64.2 item 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeftOutCause {
    /// The node has not passed the family's check yet.
    NotChecked,
    WrongChain,
    WrongKind,
}

/// Why a node is on hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldReason {
    Failure(FailureReason),
    /// The client set the node aside for a reason of its own, which is no failure (R64.1 item 4).
    SetAside,
}

/// The place of a node in the order of R64.1 item 1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeState {
    Active,
    /// The hold has ended and no answer has brought the node back yet.
    HoldEnded,
    OnHold,
}

/// What the book knows of one node ([`NodeHealthBook::health`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NodeHealth {
    pub state: NodeState,
    /// The reason of the hold that runs, or of the one that has ended while the state is [`NodeState::HoldEnded`].
    pub reason: Option<HoldReason>,
    /// When that hold ends or ended, in seconds since the epoch.
    pub hold_until: Option<f64>,
    /// When that hold began, in seconds since the epoch.
    pub hold_began: Option<f64>,
    /// The failures of the node in a row.
    pub row: u32,
    /// Why the node is left out; `None` when it is not (R64.2).
    pub left_out: Option<LeftOutCause>,
    /// The reason of the last failure reported since a hold of the node was last ended, also of one that started no
    /// hold: the last reason an error that names the node gives (R64.8 item 3).
    pub last_failure: Option<FailureReason>,
}

/// A node in the order in which a request asks them ([`NodeHealthBook::order`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrderedNode {
    pub node: usize,
    /// The node's hold has ended and nothing has brought it back yet: a family without a maintenance loop makes the
    /// node's check first and sends the request when it passed (R64.6 item 2).
    pub check_first: bool,
}

/// What a failure did to the node ([`NodeHealthBook::failed`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FailureOutcome {
    /// The failure took the next place in the node's row and started a hold.
    NewHold {
        /// How long the node is on hold from now, in seconds.
        secs: f64,
        /// The place of the failure in the row, counted from 1.
        row: u32,
    },
    /// The failure belongs to one that was counted already (R64.4 item 2): the row is as it was.
    SameFailure {
        /// How long the node is on hold from now, in seconds, when `slow_down` made the running hold longer.
        lengthened: Option<f64>,
    },
}

/// The latest hold of a node, until an answer ends it; kept after its time has passed.
#[derive(Clone, Debug)]
struct Hold {
    until: f64,
    reason: HoldReason,
    /// The kind of the request whose failure started the hold.
    request: Option<String>,
    /// The hold is one for `slow_down` until then, whatever `reason` says (R64.4 item 5); never after `until`.
    slow_until: Option<f64>,
}

impl Hold {
    fn runs(&self, now: f64) -> bool { now < self.until }

    /// Whether the time of R64.4 item 4 runs: nothing may end the hold then.
    fn is_slow_down(&self, now: f64) -> bool { self.slow_until.map_or(false, |until| now < until) }

    fn reason_at(&self, now: f64) -> HoldReason {
        if self.is_slow_down(now) {
            HoldReason::Failure(FailureReason::SlowDown)
        } else {
            self.reason
        }
    }
}

/// What a node answered to a request.
enum Answer<'a> {
    /// A result of a request of this kind.
    Result(Option<&'a str>),
    /// An error about the request itself.
    AboutRequest,
}

#[derive(Debug, Default)]
struct Entry {
    hold: Option<Hold>,
    /// When the latest hold began, also after it was ended: a failure counts only when its exchange began later (R64.4
    /// item 2).
    hold_began: Option<f64>,
    row: u32,
    left_out: Option<LeftOutCause>,
    last_failure: Option<FailureReason>,
    /// When the node last gave a result.
    last_result: Option<f64>,
}

impl Entry {
    fn on_hold(&self, now: f64) -> bool { self.hold.as_ref().map_or(false, |hold| hold.runs(now)) }

    /// Whether the node counts as free for the holds of the other nodes (R64.4 item 3).
    fn is_free(&self, now: f64) -> bool {
        !self.on_hold(now)
            && !matches!(
                self.left_out,
                Some(LeftOutCause::WrongChain) | Some(LeftOutCause::WrongKind)
            )
    }

    /// Sets the mark. Only "not checked yet" is replaced by another cause (R64.2 item 3).
    fn leave_out(&mut self, cause: LeftOutCause) {
        if matches!(self.left_out, None | Some(LeftOutCause::NotChecked)) {
            self.left_out = Some(cause);
        }
    }

    /// Starts a hold of `secs` at `now` and returns how long the node is on hold from now. The running time of a
    /// `slow_down` is never cut short (R64.4 item 5).
    fn begin_hold(&mut self, now: f64, secs: f64, reason: HoldReason, request: Option<String>) -> f64 {
        let mut until = now + secs;
        let slow_down = reason == HoldReason::Failure(FailureReason::SlowDown);
        let mut slow_until = slow_down.then_some(until);
        if let Some(running) = self.hold.as_ref().filter(|hold| hold.is_slow_down(now)) {
            until = until.max(running.until);
            slow_until = if slow_down { Some(until) } else { running.slow_until };
        }
        self.hold = Some(Hold {
            until,
            reason,
            request,
            slow_until,
        });
        self.hold_began = Some(now);
        until - now
    }

    /// Ends the hold; `hold_began` stays.
    fn end_hold(&mut self) {
        self.hold = None;
        self.last_failure = None;
    }

    /// An answer to a request ends the hold and starts the row over where R64.6 item 1 says so.
    fn answered(&mut self, now: f64, answer: Answer) {
        if self.left_out.is_some() {
            return;
        }
        let Some(hold) = self.hold.as_ref().filter(|hold| !hold.is_slow_down(now)) else {
            return;
        };
        let ends = match hold.reason {
            HoldReason::SetAside => true,
            HoldReason::Failure(reason) => match reason {
                FailureReason::Refused | FailureReason::NotFound => {
                    matches!(answer, Answer::Result(kind) if kind == hold.request.as_deref())
                },
                FailureReason::Lagging => false,
                // The time of a `slow_down` has passed here. A wrong chain or kind is left only beside such a time that
                // ran when the node passed its check, so it is settled.
                FailureReason::Unreachable
                | FailureReason::Timeout
                | FailureReason::ServerError
                | FailureReason::SlowDown
                | FailureReason::WrongKind
                | FailureReason::WrongChain => true,
            },
        };
        if ends {
            self.end_hold();
            self.row = 0;
        }
    }

    fn health(&self, now: f64) -> NodeHealth {
        NodeHealth {
            state: match &self.hold {
                None => NodeState::Active,
                Some(hold) if hold.runs(now) => NodeState::OnHold,
                Some(_) => NodeState::HoldEnded,
            },
            reason: self.hold.as_ref().map(|hold| hold.reason_at(now)),
            hold_until: self.hold.as_ref().map(|hold| hold.until),
            hold_began: self.hold_began.filter(|_| self.hold.is_some()),
            row: self.row,
            left_out: self.left_out,
            last_failure: self.last_failure,
        }
    }
}

/// `start` doubled `times` times, never more than `cap`, in seconds.
fn doubled_secs(start: Duration, times: u32, cap: Duration) -> f64 {
    (start.as_secs_f64() * 2f64.powi(times.min(60) as i32)).min(cap.as_secs_f64())
}

/// The health of every configured node of one coin (R64.9). A platform coin and its tokens share one book.
#[derive(Debug)]
pub struct NodeHealthBook {
    settings: NodeHoldSettings,
    /// The mark a new node starts with.
    first_mark: Option<LeftOutCause>,
    nodes: Mutex<Vec<Entry>>,
}

impl NodeHealthBook {
    /// The book of `nodes` nodes, each left out until it passes the family's check (R64.2 item 1).
    pub fn new(nodes: usize, settings: NodeHoldSettings) -> NodeHealthBook {
        NodeHealthBook::with_first_mark(nodes, settings, Some(LeftOutCause::NotChecked))
    }

    /// The book of a family whose every connection to a node begins with the check (R64.6 item 2): a node that was
    /// never connected is in the order of a request, because the request that connects it checks it.
    pub fn with_check_on_connect(nodes: usize, settings: NodeHoldSettings) -> NodeHealthBook {
        NodeHealthBook::with_first_mark(nodes, settings, None)
    }

    fn with_first_mark(nodes: usize, settings: NodeHoldSettings, first_mark: Option<LeftOutCause>) -> NodeHealthBook {
        let book = NodeHealthBook {
            settings,
            first_mark,
            nodes: Mutex::new(Vec::with_capacity(nodes)),
        };
        for _ in 0..nodes {
            book.add_node();
        }
        book
    }

    /// Adds a node and returns its index, for a family that learns its nodes one by one while the coin is enabled.
    pub fn add_node(&self) -> usize {
        let mut nodes = self.nodes.lock();
        nodes.push(Entry {
            left_out: self.first_mark,
            ..Entry::default()
        });
        nodes.len() - 1
    }

    /// The nodes of `base`, a list in the caller's own order, in the order in which a request asks them (R64.1 item 1):
    /// the active ones, then those whose hold has ended, then those on hold by the end of their holds. A left-out node
    /// is not among them (R64.2), so the answer can be empty.
    pub fn order(&self, base: &[usize], now: f64) -> Vec<OrderedNode> {
        let nodes = self.nodes.lock();
        let (mut active, mut ended, mut held) = (Vec::with_capacity(base.len()), Vec::new(), Vec::new());
        for &node in base {
            let Some(entry) = nodes.get(node).filter(|entry| entry.left_out.is_none()) else {
                continue;
            };
            match &entry.hold {
                None => active.push(node),
                Some(hold) if hold.runs(now) => held.push((hold.until, node)),
                Some(_) => ended.push(node),
            }
        }
        // The sort is stable, so nodes whose holds end together keep the caller's order.
        held.sort_by(|(a, _), (b, _)| a.total_cmp(b));
        let item = |check_first| move |node| OrderedNode { node, check_first };
        active
            .into_iter()
            .map(item(false))
            .chain(ended.into_iter().map(item(true)))
            .chain(held.into_iter().map(|(_, node)| node).map(item(false)))
            .collect()
    }

    /// The nodes whose check is due, left-out ones included (R64.6 item 2): their hold has ended and nothing has
    /// brought them back, or they are left out and not on hold.
    pub fn due_checks(&self, now: f64) -> Vec<usize> {
        let due = |entry: &Entry| match &entry.hold {
            Some(hold) => !hold.runs(now),
            None => entry.left_out.is_some(),
        };
        let nodes = self.nodes.lock();
        nodes
            .iter()
            .enumerate()
            .filter(|(_, entry)| due(entry))
            .map(|(node, _)| node)
            .collect()
    }

    /// The node gave a result at `now`. It ends the node's hold as R64.6 item 1 says, never the left-out mark, and the
    /// node counts as heard from. A family that names the kinds of its requests calls [`Self::served_request`].
    pub fn served(&self, node: usize, now: f64) { self.answered(node, now, Answer::Result(None)) }

    /// [`Self::served`] for a request of the kind `kind` ([`NodeFailure::to_request`]).
    pub fn served_request(&self, node: usize, now: f64, kind: &str) {
        self.answered(node, now, Answer::Result(Some(kind)))
    }

    /// The node answered at `now` with an error about the request. It ends the node's hold as R64.6 item 1 says, never
    /// the left-out mark, and does not count as heard from.
    pub fn responded(&self, node: usize, now: f64) { self.answered(node, now, Answer::AboutRequest) }

    fn answered(&self, node: usize, now: f64, answer: Answer) {
        self.update(node, |entry| {
            if let Answer::Result(_) = answer {
                entry.last_result = Some(now);
            }
            entry.answered(now, answer)
        });
    }

    /// An exchange with the node that began at `started` failed at `now` (R64.4). `started` is when the exchange itself
    /// began, not when the caller began to wait for its turn; every exchange of an enable has the start of the whole
    /// wait (R64.8 item 4).
    pub fn failed(&self, node: usize, started: f64, now: f64, failure: NodeFailure) -> FailureOutcome {
        self.fail(node, started, now, failure, false)
    }

    /// [`Self::failed`] for a family that ends a row by a rule of its own: the failure is the first of a new row when it
    /// takes a place of its own.
    pub fn failed_in_new_row(&self, node: usize, started: f64, now: f64, failure: NodeFailure) -> FailureOutcome {
        self.fail(node, started, now, failure, true)
    }

    fn fail(&self, node: usize, started: f64, now: f64, failure: NodeFailure, new_row: bool) -> FailureOutcome {
        let mut nodes = self.nodes.lock();
        let others_free = nodes
            .iter()
            .enumerate()
            .filter(|(other, entry)| *other != node && entry.is_free(now))
            .count();
        let Some(entry) = nodes.get_mut(node) else {
            return FailureOutcome::SameFailure { lengthened: None };
        };
        if let Some(cause) = failure.reason.leaves_out() {
            entry.leave_out(cause);
        }
        entry.last_failure = Some(failure.reason);
        // The least time of a `slow_down`; the cap shortens it too (R64.4 item 4).
        let slow_secs = (failure.reason == FailureReason::SlowDown).then(|| {
            let named = failure.named_secs.unwrap_or(self.settings.slow_down.as_secs_f64());
            named.min(self.settings.cap.as_secs_f64())
        });

        if entry.hold_began.map_or(false, |began| started <= began) {
            // The failure belongs to the one that began the latest hold (R64.4 item 2).
            let running = entry.hold.as_mut().filter(|hold| hold.runs(now));
            let (Some(hold), Some(slow_secs)) = (running, slow_secs) else {
                return FailureOutcome::SameFailure { lengthened: None };
            };
            let slow_until = now + slow_secs;
            hold.slow_until = Some(hold.slow_until.map_or(slow_until, |until| until.max(slow_until)));
            let lengthened = (slow_until > hold.until).then_some(slow_secs);
            hold.until = hold.until.max(slow_until);
            return FailureOutcome::SameFailure { lengthened };
        }

        // The failing node itself is free when its last hold has ended, whatever its mark (R64.4 item 3).
        let free = others_free + usize::from(!entry.on_hold(now));
        entry.row = if new_row { 1 } else { entry.row.saturating_add(1) };
        let doublings = if free < DOUBLING_MIN_FREE_NODES {
            0
        } else {
            entry.row - 1
        };
        let secs = doubled_secs(self.settings.start, doublings, self.settings.cap).max(slow_secs.unwrap_or(0.));
        let secs = entry.begin_hold(now, secs, HoldReason::Failure(failure.reason), failure.request);
        FailureOutcome::NewHold { secs, row: entry.row }
    }

    /// The node passed the family's check at `now`: the only call that clears the left-out mark (R64.2 item 2). It ends
    /// the node's hold and starts its row over, but for a running `slow_down` hold, and for a running `lagging` hold of
    /// a node that was not left out. It does not count as heard from: a family whose check is also a result says so
    /// with [`Self::served`].
    pub fn check_passed(&self, node: usize, now: f64) { self.pass_check(node, now, false) }

    /// [`Self::check_passed`] for a family in which a passed check does not start the row over: it ends the hold and
    /// keeps the count, so that the next failure takes the next place.
    pub fn check_passed_keep_row(&self, node: usize, now: f64) { self.pass_check(node, now, true) }

    fn pass_check(&self, node: usize, now: f64, keep_row: bool) {
        self.update(node, |entry| {
            let was_left_out = entry.left_out.take().is_some();
            let stays = entry.hold.as_ref().map_or(false, |hold| {
                let lagging = hold.reason == HoldReason::Failure(FailureReason::Lagging) && hold.runs(now);
                hold.is_slow_down(now) || (lagging && !was_left_out)
            });
            if stays {
                return;
            }
            entry.end_hold();
            if !keep_row {
                entry.row = 0;
            }
        });
    }

    /// The node's newest block is within the family's tolerance again, or the node reports itself synced: what ends a
    /// `lagging` hold of a node that is not left out (R64.6 item 1).
    pub fn caught_up(&self, node: usize, now: f64) {
        self.update(node, |entry| {
            let lagging = entry.hold.as_ref().map_or(false, |hold| {
                hold.reason == HoldReason::Failure(FailureReason::Lagging) && !hold.is_slow_down(now)
            });
            if lagging && entry.left_out.is_none() {
                entry.end_hold();
                entry.row = 0;
            }
        });
    }

    /// Leaves the node out for `cause` without a hold, for a family whose check can take back its verdict on a node that
    /// did not fail. Only "not checked yet" is replaced by another cause (R64.2 item 3).
    pub fn leave_out(&self, node: usize, cause: LeftOutCause) { self.update(node, |entry| entry.leave_out(cause)) }

    /// The client ended its use of the node at `now` without a failure, and its family counts that as the first place
    /// of a new row, without a hold. A running hold ends, but for `slow_down`.
    pub fn new_row_without_hold(&self, node: usize, now: f64) {
        self.update(node, |entry| {
            entry.row = 1;
            if !entry.hold.as_ref().map_or(false, |hold| hold.is_slow_down(now)) {
                entry.end_hold();
            }
        });
    }

    /// The client sets the node aside at `now` for a reason of its own: a hold of the length *start* that is the first
    /// place of a new row (R64.1 item 4). Returns how long the node is on hold from now, in seconds: more than *start*
    /// while a `slow_down` hold runs. `None` for an index the book does not have.
    pub fn set_aside(&self, node: usize, now: f64) -> Option<f64> {
        let start = self.settings.start.as_secs_f64();
        let mut nodes = self.nodes.lock();
        let entry = nodes.get_mut(node)?;
        entry.row = 1;
        Some(entry.begin_hold(now, start, HoldReason::SetAside, None))
    }

    /// Whether the node gave a result less than `window` seconds before `now` (R64.6 item 4). Never true for a left-out
    /// node.
    pub fn heard_within(&self, node: usize, now: f64, window: f64) -> bool {
        let nodes = self.nodes.lock();
        nodes
            .get(node)
            .filter(|entry| entry.left_out.is_none())
            .and_then(|entry| entry.last_result)
            .map_or(false, |at| now - at < window)
    }

    /// What the book knows of the node at `now`. `None` for an index the book does not have.
    pub fn health(&self, node: usize, now: f64) -> Option<NodeHealth> {
        self.nodes.lock().get(node).map(|entry| entry.health(now))
    }

    /// [`Self::health`] of every node, in the order of the indexes.
    pub fn snapshot(&self, now: f64) -> Vec<NodeHealth> {
        self.nodes.lock().iter().map(|entry| entry.health(now)).collect()
    }

    /// Lets the node's hold end now, whatever its reason, as if its time had passed (tests).
    #[cfg(test)]
    pub(crate) fn lapse_for_test(&self, node: usize) {
        self.update(node, |entry| {
            if let Some(hold) = &mut entry.hold {
                hold.until = 0.;
                hold.slow_until = None;
            }
        });
    }

    fn update(&self, node: usize, change: impl FnOnce(&mut Entry)) {
        if let Some(entry) = self.nodes.lock().get_mut(node) {
            change(entry);
        }
    }
}
