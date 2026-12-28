//! # Purpose
//!
//! An [`alloy::transports::Transport`] implementation behind which the EVM coin family reaches its JSON-RPC
//! nodes. It realizes the multi-node access contract of CRD ch.35 §35.1.F (R35.1.8 -- R35.1.11, R35.1.14 --
//! R35.1.16):
//!
//! 1. A request is tried on one node at a time in the current order and ends with the first node that
//!    answers with a decodable, successful result. A connection failure, a non-2xx status, an undecodable body,
//!    a batch envelope answering a single request, a JSON-RPC error object and the per-node cutoff are all node
//!    failures that advance the request to the next node.
//! 2. The node that answers is rotated to the front of the coin's order (sticky last-good node), the nodes after it
//!    follow, then the nodes before it.
//! 3. Every node attempt is bounded by a wall-clock cutoff that covers the whole attempt: at the cutoff the
//!    request moves on to the next node. *Reloaded divergence (CRD ch.35 D35.11):* the exchange of a node that
//!    hit the cutoff is not abandoned. It keeps running until [`DIRECT_NODE_TIMEOUT_S`] after its own start and
//!    the first answer from any node already asked ends the request; nothing is sent twice.
//! 4. The nodes of a coin follow the node-health model (CRD ch.64; ch.35, status note of 2026-12-16 after T35.47): a
//!    request asks them in the order of their shared record and leaves the left-out ones out, a check that is due is
//!    started, and every exchange is reported to the record once, whether the request may go to several nodes or to one
//!    ([`super::node_set`]). Nodes that are in no set are asked in the coin's order and nothing is reported.
//! 5. Every outbound request and inbound response fires the `RpcTransportEventHandler` callbacks so the
//!    metrics layer keeps counting bytes per coin.
//! 6. Every answer of a node of a set is told to the set's record of what the node can do for a swap (CRD ch.35,
//!    status note of 2026-12-19 after T35.56, item 4), without a request of its own.
//! 7. Every request sent to a node of a set is counted on the set once per attempt, when it is sent, by node, method and
//!    caller, each request of a batch as its own method (CRD ch.35, status note of 2026-12-26 after T35.67, item 1). The
//!    caller is the one the code being polled runs under (`common::request_caller`).
//!
//! # Public exports
//!
//! - [`AlloyTransport`] — the cloneable, multi-URL, metrics-instrumented transport. Implements
//!   `tower::Service<RequestPacket>` and therefore blanket-implements [`alloy::transports::Transport`].
//! - [`NODE_CUTOFF_S`] / [`DIRECT_NODE_TIMEOUT_S`] — the point at which the failover path moves on to the next
//!   node, and the bound of one exchange.
//! - `LogReadNodes` — what the `eth_getLogs` request of a log read tells a transport made by `for_log_reads`.
//!
//! # Invariants
//!
//! - **JSON-RPC wire bytes are unchanged.** Outgoing requests are serialised by alloy's own
//!   [`RequestPacket::Serialize`] impl. A successful response is handed on as the node sent it. Only the questions of
//!   the node check are the client's own.
//! - **Nothing is sent twice.** A request sends to each node at most once. An exchange that hit the cutoff stays
//!   in the request's in-flight set (the future is kept, not re-created) until it ends or its own bound elapses.
//! - **Concurrent requests.** The node order lives behind a short `std` lock that is never held across an
//!   `.await`. A request works on a snapshot of the order and, when a node answers, writes the rotated order
//!   back; with concurrent requests the last writer wins (CRD ch.35 D35.8 (iii)).
//! - **Node naming.** Nothing this module logs or returns names a node by more than scheme, host and port
//!   (R35.1.14): lower-layer texts are scrubbed of the node's URL before they are used.
//! - **Node log lines.** Every log line that names a node starts with `[<ticker>]` and carries
//!   ` (node <i> of <n>)` right after the host (R35.1.16); `<i>` is the position the coin's activation request
//!   gave the node, which each [`Node`] carries, so a single-node (direct) transport reports the node's place in
//!   the coin's list and a copy made by `with_own_order` reports the same places.
//! - **Log reads.** A transport made by [`AlloyTransport::for_log_reads`] carries the `eth_getLogs` requests of a
//!   log read (CRD ch.17, status note of 2026-12-19 after R17.8.2, items 3 and 5). It shares the node order of the
//!   transport it was made from, asks the nodes that are refused for log reads after the others, tells the log read
//!   of every answer and every JSON-RPC error, and writes its line of a refusal at DEBUG. The order of every other
//!   request is not touched. Where it would send a node the `eth_getLogs` request, it reads that node through a
//!   filter instead when the log read hands it a filter route (CRD ch.17, status note of 2026-12-21 after R17.8.2,
//!   item 4): the three requests of the route go to that node alone, the route as a whole has the bound of one
//!   exchange, and its end takes the place of the node's answer. Such an end is not told to the log read as an answer to
//!   `eth_getLogs`, and the route has written the lines of its requests.
//! - **`Send + Sync + Clone + 'static`.** Required by the alloy [`Transport`] blanket impl. Internal state is
//!   `Arc`-shared so cloning the transport shares the node order.

mod check;
mod judge;

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use alloy::rpc::json_rpc::{ErrorPayload, RequestPacket, ResponsePacket};
use alloy::transports::{TransportError, TransportErrorKind, TransportFut};
use common::executor::Timer;
use common::log::{debug, warn};
use futures::future::{select, Either};
use futures::stream::{FuturesUnordered, StreamExt};
use tower::Service;

pub(crate) use self::check::Admission;
use self::check::Gate;
use self::judge::{judge, ExchangeReport, Judged};
use super::node_set::{outcome_of, CheckFailure, CheckWait, NodePlace, NodeSet};
use crate::eth::eth_logs_window::{FilterAnswer, FilterEnd, FilterRoute, FilterSend};
use crate::eth::eth_node_capability::LogProbeFailure;
use crate::node_headers::RequestHeaders;
use crate::node_health::{classify_json_rpc, AnswerTo, FailureReason, FAILURE_BODY_BOUND};
use crate::node_url::{host_only, scrub_node_url, ListedNode, NodeSlot};
use crate::{RpcTransportEventHandler, RpcTransportEventHandlerShared};

/// Per-node cutoff of the failover path (CRD ch.35 R35.1.10): after this many seconds without a decoded body the
/// request moves on to the next node. The exchange itself is not abandoned there: it is kept until
/// [`DIRECT_NODE_TIMEOUT_S`] after its start (D35.11).
pub const NODE_CUTOFF_S: f64 = 10.;

/// Per-request bound of a provider that talks to one node directly, outside the failover path (the signed
/// transaction broadcast and the nonce reads of CRD ch.35 R35.1.12 use it): no 10 s cutoff, the lower-layer
/// bound of the reference. It is also the bound of an exchange the failover path keeps past its cutoff.
pub const DIRECT_NODE_TIMEOUT_S: f64 = 30.;

/// Transport backing alloy's JSON-RPC pipeline for the EVM coin family.
///
/// Construct via [`AlloyTransport::with_event_handlers`]. Clones share the node order.
#[derive(Clone, Debug)]
pub struct AlloyTransport {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    /// The nodes of one set in the order of the set, or one node of it, or nodes that are in no set.
    nodes: Vec<Node>,
    /// Indices into `nodes`: the coin's own order (CRD ch.35 R35.1.9), from which the next request makes its own by the
    /// record of the nodes. Never held across an `.await`. A transport made by [`AlloyTransport::for_log_reads`] shares
    /// it with the transport it was made from; every other derived transport has a copy of its own.
    order: Arc<Mutex<Vec<usize>>>,
    wire: Wire,
    /// Seconds after which the request moves on to the next node.
    cutoff_s: f64,
    /// Seconds one exchange may run from its own start, kept past its cutoff or not (CRD ch.35 D35.11). Equal to
    /// `cutoff_s` for a transport with one node, which has no later node to move on to.
    exchange_bound_s: f64,
    /// `Some` for a transport made by [`AlloyTransport::with_failures_noted`]: every node failure is noted here for
    /// the caller, which writes the log line of the failure itself.
    noted_failures: Option<FailureNotes>,
    /// Whether a node whose hold has ended gets its check before the request (R64.6 item 2). `false` only for a
    /// transport made by [`AlloyTransport::without_check_first`].
    check_first: bool,
    /// `Some` for a transport made by [`AlloyTransport::for_log_reads`]: the log read whose `eth_getLogs` request it
    /// carries.
    log_reads: Option<Arc<dyn LogReadNodes>>,
    /// `Some` for a transport made by [`AlloyTransport::noting_log_failures`]: what its last `eth_getLogs` request ended
    /// with, for the probe of a node.
    log_failure_note: Option<LogFailureNote>,
}

/// What the `eth_getLogs` request of a log read tells the transport that carries it, and learns from it (CRD ch.17,
/// status note of 2026-12-19 after R17.8.2, items 3 and 5). A node is named as its log lines name it, without words
/// around: `[<ticker>] <host> (node <i> of <n>)` (CRD ch.35 R35.1.16).
pub(crate) trait LogReadNodes: fmt::Debug + Send + Sync {
    /// Whether `node` is refused for log reads: the request asks it after every other node.
    fn is_refused(&self, node: &str) -> bool;

    /// `node` answered the request.
    fn answered(&self, node: &str);

    /// `node` answered the request with the JSON-RPC error `code` and `message` (the message scrubbed of the node's
    /// URL). `true` when the answer is a refusal of the request's size or of logs: the transport then writes its line
    /// of the answer (CRD ch.35 R35.1.15) at DEBUG instead of WARN, with the same text.
    fn error_answered(&self, node: &str, code: i64, message: &str) -> bool;

    /// The filter route of `node` for this request, when the node is to be read through a filter instead of being
    /// sent the `eth_getLogs` request (CRD ch.17, status note of 2026-12-21 after R17.8.2, items 1 and 4). `None`: the
    /// request is sent as it is.
    fn filter_route(&self, node: &str) -> Option<FilterRoute>;

    /// The read of a node through a filter in place of this request ended with the JSON-RPC error `code` and `message`
    /// (the message scrubbed of the node's URL).
    fn filter_error_answered(&self, code: i64, message: &str);

    /// No node answered the request, and the error it returns is the failure of a node that was read through a filter
    /// (the same status note, item 4).
    fn failed_through_filter(&self);
}

/// What a request goes out with, whichever node it goes to.
#[derive(Clone, Debug)]
struct Wire {
    sender: Arc<dyn NodeSender>,
    event_handlers: Vec<RpcTransportEventHandlerShared>,
}

/// Why a node of a transport made by [`AlloyTransport::with_failures_noted`] did not produce an answer, as the
/// caller that writes the log line needs it. Every text is scrubbed of the node's URL.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum NotedFailure {
    /// The node answered with a JSON-RPC error object.
    JsonRpc {
        code: i64,
        message: String,
        /// The failure status the error came with, `None` for a 2xx status. A gateway can send an error of its own in
        /// this form.
        http_status: Option<http::StatusCode>,
    },
    /// No answer within the exchange bound, a failure of the connection, the status, the body or its framing, or
    /// an answer the caller could not use. The text says which.
    Other(String),
}

impl fmt::Display for NotedFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NotedFailure::JsonRpc { code, message, .. } => write!(f, "error {code}: {message}"),
            NotedFailure::Other(text) => write!(f, "{text}"),
        }
    }
}

/// The node failures of a transport made by [`AlloyTransport::with_failures_noted`], in the order they ended.
pub(crate) type FailureNotes = Arc<Mutex<Vec<NotedFailure>>>;

/// What the last `eth_getLogs` request of a transport made by [`AlloyTransport::noting_log_failures`] ended with, read
/// directly or through a filter (CRD ch.35, status note of 2026-12-23 after T35.62, item 2): the reason it sets the
/// mark *log probe failed* for, or `None`.
pub(crate) type LogFailureNote = Arc<Mutex<Option<LogProbeFailure>>>;

#[derive(Clone)]
struct Node {
    /// The configured URL; it is a credential, so it is only ever used to send and to scrub.
    configured: String,
    uri: http::Uri,
    /// The host-only form of the node (CRD ch.35 R35.1.14): the only way the node is named.
    label: String,
    /// The coin's ticker and the node's position in the coin's list as the request gave it (R35.1.16).
    slot: NodeSlot,
    /// The node in the set of its coin; `None` for a node whose health is not kept.
    place: Option<NodePlace>,
    /// The headers of the node's own entry and of its host (CRD ch.35 R35.1.18), as the node list gave them.
    headers: RequestHeaders,
    /// What every request to the node goes out with beside its body, made once from `headers`.
    frame: RequestFrame,
}

/// The debug form names the node by its host-only form only and says only whether it has headers (CRD ch.35
/// R35.1.17, R35.1.18 item 7).
impl fmt::Debug for Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Node")
            .field("node", &self.label)
            .field("headers", &self.headers)
            .finish()
    }
}

/// What every HTTP request to one node goes out with beside its body (CRD ch.35 R35.1.18 items 2 and 3).
#[derive(Clone)]
pub(crate) struct RequestFrame {
    /// The request headers: the node's own headers, with the `Content-Type` of a JSON-RPC request in place of one of
    /// theirs.
    pub(crate) headers: http::HeaderMap,
    /// Whether the request must not follow a redirect, so that the node's headers cannot reach another URL: set when the
    /// node has headers. The native HTTP client follows no redirect at all; the browser build asks for manual redirect
    /// handling, which makes a redirect answer a failed attempt.
    pub(crate) no_redirect: bool,
}

/// The debug form says only whether the frame carries headers of the node (CRD ch.35 R35.1.17).
impl fmt::Debug for RequestFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers = if self.no_redirect {
            crate::node_url::SECRET_SET
        } else {
            "<none>"
        };
        f.debug_struct("RequestFrame")
            .field("headers", &format_args!("{headers}"))
            .finish()
    }
}

/// The [`RequestFrame`] of a node whose headers are `headers`.
pub(crate) fn request_frame(headers: &RequestHeaders) -> RequestFrame {
    let mut frame_headers = headers.map().clone();
    frame_headers.insert(
        http::header::CONTENT_TYPE,
        http::header::HeaderValue::from_static("application/json"),
    );
    RequestFrame {
        headers: frame_headers,
        no_redirect: !headers.is_empty(),
    }
}

impl Node {
    fn scrub(&self, text: &str) -> String { scrub_node_url(text, &self.configured) }

    /// A log line that names this node in the R35.1.14 / R35.1.16 form.
    fn line(&self, before: &str, after: &str) -> String { self.slot.line(before, &self.label, after) }

    /// The name of this node for a log read ([`LogReadNodes`]): its line without words around.
    fn log_read_name(&self) -> String { self.line("", "") }
}

/// The HTTP answer of a node, whatever its status.
#[derive(Debug)]
pub(crate) struct NodeAnswer {
    pub(crate) status: http::StatusCode,
    /// The value of the `Retry-After` header of an answer that is not 2xx. The browser build does not see it.
    pub(crate) retry_after: Option<String>,
    /// The body; of an answer that is not 2xx at most the first [`FAILURE_BODY_BOUND`] bytes.
    pub(crate) body: Vec<u8>,
}

impl NodeAnswer {
    fn new(status: http::StatusCode, retry_after: Option<String>, mut body: Vec<u8>) -> NodeAnswer {
        if !status.is_success() {
            body.truncate(FAILURE_BODY_BOUND);
        }
        NodeAnswer {
            status,
            retry_after,
            body,
        }
    }
}

/// The result of one HTTP exchange with one node: its answer, or a description of why none came.
pub(crate) type NodeSendFuture<'a> = Pin<Box<dyn Future<Output = Result<NodeAnswer, String>> + Send + 'a>>;

/// Performs the HTTP exchange with a single node. Production uses [`HttpSender`]; unit tests inject a stub so
/// that the failover rules can be checked without a network.
pub(crate) trait NodeSender: fmt::Debug + Send + Sync + 'static {
    /// POSTs `body` to `uri` with the headers and the redirect rule of `frame`. A non-2xx status is an answer too.
    /// The returned text may carry the URL: the caller scrubs it. It never carries a header. `bound_s` is the
    /// exchange's own bound: everything the exchange starts must have ended by then (the caller's [`within_cutoff`]
    /// only stops waiting, it cannot stop spawned work).
    fn send<'a>(
        &'a self,
        uri: &'a http::Uri,
        frame: &'a RequestFrame,
        body: &'a [u8],
        bound_s: f64,
    ) -> NodeSendFuture<'a>;
}

#[derive(Debug)]
struct HttpSender;

impl NodeSender for HttpSender {
    fn send<'a>(
        &'a self,
        uri: &'a http::Uri,
        frame: &'a RequestFrame,
        body: &'a [u8],
        bound_s: f64,
    ) -> NodeSendFuture<'a> {
        Box::pin(send_http(uri, frame, body, bound_s))
    }
}

impl AlloyTransport {
    /// Build a transport that fails over between `nodes` with the [`NODE_CUTOFF_S`] per-node cutoff and a list of
    /// metrics handlers. Returns `Err` if any URL cannot be parsed as an [`http::Uri`]. The nodes are in no set: they
    /// are asked in their order and nothing is known of their health.
    pub fn with_event_handlers(
        nodes: Vec<ListedNode>,
        event_handlers: Vec<RpcTransportEventHandlerShared>,
    ) -> Result<Self, String> {
        Self::with_sender(nodes, event_handlers, Arc::new(HttpSender), NODE_CUTOFF_S)
    }

    /// Like [`Self::with_event_handlers`] for the nodes of `set`: `nodes` is the list the set was made of.
    pub(crate) fn over_set(
        set: &Arc<NodeSet>,
        nodes: Vec<ListedNode>,
        event_handlers: Vec<RpcTransportEventHandlerShared>,
    ) -> Result<Self, String> {
        Ok(Self::with_event_handlers(nodes, event_handlers)?.in_places(set.places()))
    }

    /// Like [`Self::with_event_handlers`] for a single node that is reached outside the failover path, with the
    /// [`DIRECT_NODE_TIMEOUT_S`] bound instead of the cutoff. `place` is the node in the set of its coin.
    pub(crate) fn direct(
        node: ListedNode,
        place: NodePlace,
        event_handlers: Vec<RpcTransportEventHandlerShared>,
    ) -> Result<Self, String> {
        let direct = Self::with_sender(vec![node], event_handlers, Arc::new(HttpSender), DIRECT_NODE_TIMEOUT_S)?;
        Ok(direct.in_places(vec![place]))
    }

    pub(crate) fn with_sender(
        nodes: Vec<ListedNode>,
        event_handlers: Vec<RpcTransportEventHandlerShared>,
        sender: Arc<dyn NodeSender>,
        cutoff_s: f64,
    ) -> Result<Self, String> {
        let nodes = nodes
            .into_iter()
            .map(
                |ListedNode {
                     url: configured,
                     slot,
                     headers,
                 }| {
                    // The parse error of `http::Uri` does not echo its input, so it is safe to return.
                    let uri = configured.parse::<http::Uri>().map_err(|e| e.to_string())?;
                    let label = host_only(&configured);
                    let frame = request_frame(&headers);
                    Ok(Node {
                        configured,
                        uri,
                        label,
                        slot,
                        place: None,
                        headers,
                        frame,
                    })
                },
            )
            .collect::<Result<Vec<_>, String>>()?;
        let order = Arc::new(Mutex::new((0..nodes.len()).collect()));
        let exchange_bound_s = exchange_bound(cutoff_s, nodes.len());
        Ok(Self {
            inner: Arc::new(Inner {
                nodes,
                order,
                wire: Wire { sender, event_handlers },
                cutoff_s,
                exchange_bound_s,
                noted_failures: None,
                check_first: true,
                log_reads: None,
                log_failure_note: None,
            }),
        })
    }

    /// A transport over the same nodes that starts from this transport's *current* order, with what `change` changes.
    fn derived(&self, change: impl FnOnce(&mut Inner)) -> Self {
        let mut inner = Inner {
            nodes: self.inner.nodes.clone(),
            order: Arc::new(Mutex::new(self.inner.current_order())),
            wire: self.inner.wire.clone(),
            cutoff_s: self.inner.cutoff_s,
            exchange_bound_s: self.inner.exchange_bound_s,
            noted_failures: self.inner.noted_failures.clone(),
            check_first: self.inner.check_first,
            log_reads: self.inner.log_reads.clone(),
            log_failure_note: self.inner.log_failure_note.clone(),
        };
        change(&mut inner);
        Self { inner: Arc::new(inner) }
    }

    /// This transport with its nodes in `places`, in their order.
    pub(crate) fn in_places(&self, places: Vec<NodePlace>) -> Self {
        self.derived(|inner| {
            for (node, place) in inner.nodes.iter_mut().zip(places) {
                node.place = Some(place);
            }
        })
    }

    /// A transport over the same nodes that starts from this transport's *current* order and evolves it on its
    /// own from then on (CRD ch.35 R35.1.7: a token that starts from a copy of its platform's order).
    pub(crate) fn with_own_order(&self) -> Self { self.derived(|_| ()) }

    /// A transport over the same nodes, from this transport's current order, whose node failures are noted for the
    /// caller, with the notes. The caller writes the log line of each failure itself, so this transport logs a
    /// node's JSON-RPC error at DEBUG instead of the WARN line of CRD ch.35 R35.1.15, with the same text; a failure
    /// is then not warned about twice. The signed-transaction broadcast of R35.1.12 uses it.
    pub(crate) fn with_failures_noted(&self) -> (Self, FailureNotes) {
        let notes = FailureNotes::default();
        (self.derived(|inner| inner.noted_failures = Some(notes.clone())), notes)
    }

    /// A transport over the same nodes, from this transport's current order, that notes what each of its `eth_getLogs`
    /// requests ended with, with the note (CRD ch.35, status note of 2026-12-23 after T35.62, item 2): an HTTP status
    /// outside 2xx whose body holds no JSON-RPC error that is handed on, or a JSON-RPC error that ch.64 reads as
    /// `slow_down`, on `eth_getLogs` itself or on the request of a filter route that ended the read. A transport made
    /// from it notes into the same note. Only the probe of a node uses it, so a swap read sets no mark.
    pub(crate) fn noting_log_failures(&self) -> (Self, LogFailureNote) {
        let note = LogFailureNote::default();
        (self.derived(|inner| inner.log_failure_note = Some(note.clone())), note)
    }

    /// A transport over the same nodes for the `eth_getLogs` request of the log read `reads` (CRD ch.17, status note
    /// of 2026-12-19 after R17.8.2, items 3 and 5). It shares this transport's node order, so the node that answers
    /// is the first node of the coin's next request as before. The nodes `reads` names as refused are asked after
    /// every other node; every answer and every JSON-RPC error of a node is told to `reads`, and the line of an error
    /// that `reads` calls a refusal is written at DEBUG instead of WARN.
    pub(crate) fn for_log_reads(&self, reads: Arc<dyn LogReadNodes>) -> Self {
        self.derived(|inner| {
            inner.order = self.inner.order.clone();
            inner.log_reads = Some(reads);
        })
    }

    /// A transport over the same nodes, from this transport's current order, that sends to a node whose hold has ended
    /// without making its check first; the answer of the node ends the hold (CRD ch.35, status note of 2026-12-16 after
    /// T35.47, item (g)). A left-out node still gets its check first.
    pub(crate) fn without_check_first(&self) -> Self { self.derived(|inner| inner.check_first = false) }

    /// A transport over the same nodes, from this transport's current order, whose every exchange is bounded by
    /// `cutoff_s` instead (a short probe of a node that must not wait for the lower-layer bound); the exchange of a
    /// transport with one node ends at that cutoff, spawned work included.
    pub(crate) fn with_cutoff(&self, cutoff_s: f64) -> Self {
        self.derived(|inner| {
            inner.cutoff_s = cutoff_s;
            inner.exchange_bound_s = exchange_bound(cutoff_s, inner.nodes.len());
        })
    }

    /// Starts the checks of the nodes of this transport that are due and does not wait for them.
    pub(crate) fn start_due_checks(&self) {
        let nodes: Vec<usize> = (0..self.inner.nodes.len()).collect();
        let _running = self.inner.start_due_checks(&nodes);
    }

    /// [`Self::start_due_checks`] of the left-out nodes alone.
    pub(crate) fn start_due_checks_of_left_out(&self) { self.without_check_first().start_due_checks() }

    /// `[<ticker>] <before><host> (node <i> of <n>)<after>` for the first node of this transport; the line of a
    /// provider that talks to one node on its own (CRD ch.35 R35.1.12, R35.1.16). `None` for a transport without
    /// nodes.
    pub(crate) fn first_node_line(&self, before: &str, after: &str) -> Option<String> {
        self.inner.nodes.first().map(|node| node.line(before, after))
    }

    /// The nodes of this transport, as they were given to it.
    #[cfg(test)]
    pub(crate) fn listed_nodes_for_test(&self) -> Vec<ListedNode> {
        let listed = |node: &Node| ListedNode {
            url: node.configured.clone(),
            slot: node.slot.clone(),
            headers: node.headers.clone(),
        };
        self.inner.nodes.iter().map(listed).collect()
    }

    /// The host-only names of the nodes in the order the next request starts with.
    #[cfg(test)]
    pub(crate) fn order_labels(&self) -> Vec<String> {
        let inner = &self.inner;
        inner
            .current_order()
            .into_iter()
            .map(|i| inner.nodes[i].label.clone())
            .collect()
    }
}

impl Inner {
    fn current_order(&self) -> Vec<usize> { self.order.lock().unwrap_or_else(PoisonError::into_inner).clone() }

    fn set_order(&self, order: Vec<usize>) { *self.order.lock().unwrap_or_else(PoisonError::into_inner) = order; }

    /// After how many seconds without an answer an exchange with `node` is reported as a `timeout`: 10 s, or the bound
    /// of the exchange when that is shorter (CRD ch.35, status note of 2026-12-16 after T35.47, item (b)).
    fn silent_after_s(&self, node: &Node) -> f64 {
        node.place.as_ref().map_or(self.exchange_bound_s, |place| {
            place.set().silence_s().min(self.exchange_bound_s)
        })
    }

    /// The nodes a request asks, in the order of their record over the coin's order `base` (R64.1 item 1), each with
    /// whether its check comes first because its hold has ended. A transport that sends without a check first does not
    /// wait for one that runs either. Empty when every node is left out. `base` itself for nodes that are in no set.
    fn nodes_to_ask(&self, base: &[usize]) -> VecDeque<(usize, bool)> {
        let Some(place) = self.nodes.first().and_then(|node| node.place.as_ref()) else {
            return base.iter().map(|index| (*index, false)).collect();
        };
        // The index of a node in the record, beside its index here.
        let places: Vec<(usize, usize)> = base
            .iter()
            .filter_map(|index| Some((self.nodes[*index].place.as_ref()?.index(), *index)))
            .collect();
        let in_record: Vec<usize> = places.iter().map(|(in_record, _)| *in_record).collect();
        let ordered = place.set().book().order(&in_record, common::now_float());
        ordered
            .into_iter()
            .filter_map(|ordered| {
                let (_, index) = places.iter().find(|(in_record, _)| *in_record == ordered.node)?;
                Some((*index, ordered.check_first && self.check_first))
            })
            .collect()
    }
}

impl Service<RequestPacket> for AlloyTransport {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> { Poll::Ready(Ok(())) }

    fn call(&mut self, req: RequestPacket) -> Self::Future {
        let inner = self.inner.clone();
        Box::pin(send_packet(inner, req))
    }
}

/// Why one node attempt did not produce an answer.
#[derive(Debug)]
enum NodeFailure {
    /// The node gave no answer within the exchange bound.
    Cutoff,
    /// The connection, the status, the body or its framing was unusable. The text is already scrubbed.
    Transport(String),
    /// The node answered with a JSON-RPC error object, with a 2xx status or with `http_status`.
    JsonRpc {
        payload: ErrorPayload,
        http_status: Option<http::StatusCode>,
    },
    /// The node was not asked: it did not pass the check that came before the request.
    Unusable(CheckFailure),
}

/// What a failure is called in the all-failed text.
fn describe(failure: &NodeFailure, cutoff_s: f64) -> String {
    match failure {
        NodeFailure::Cutoff => format!("no answer within {cutoff_s} s"),
        NodeFailure::Transport(text) => text.clone(),
        NodeFailure::JsonRpc { payload, .. } => format!("error code {}: {}", payload.code, payload.message),
        NodeFailure::Unusable(failure) => format!("not usable ({})", failure.reason.name()),
    }
}

/// What a failure is noted as for the caller of a transport made by [`AlloyTransport::with_failures_noted`].
fn noted_failure(node: &Node, failure: &NodeFailure, cutoff_s: f64) -> NotedFailure {
    match failure {
        NodeFailure::JsonRpc { payload, http_status } => NotedFailure::JsonRpc {
            code: payload.code,
            message: node.scrub(&payload.message),
            http_status: *http_status,
        },
        other => NotedFailure::Other(describe(other, cutoff_s)),
    }
}

/// The method label used in logs: the method of a single request, the methods of a batch joined by commas.
fn method_label(req: &RequestPacket) -> String { req.method_names().collect::<Vec<_>>().join(",") }

/// The JSON-RPC method or methods of a body that goes to a node: what an exchange is judged as, and what it is counted
/// under (CRD ch.35, status note of 2026-12-26 after T35.67, item 1).
#[derive(Clone, Copy, Debug)]
enum Methods<'a> {
    /// A single request of this method.
    Single(&'a str),
    /// A batch of requests of these methods.
    Batch(&'a [String]),
}

impl Methods<'_> {
    fn is_batch(&self) -> bool { matches!(self, Methods::Batch(_)) }

    /// Counts one attempt of the body at `node` on its set, each request of a batch as its own method, under the caller
    /// the code being polled runs under. A node in no set is not counted.
    fn count_at(&self, node: &Node) {
        let Some(place) = node.place.as_ref() else {
            return;
        };
        let (calls, caller) = (place.set().calls(), common::request_caller::current_caller());
        match self {
            Methods::Single(method) => calls.count(place.index(), method, caller),
            Methods::Batch(methods) => {
                for method in *methods {
                    calls.count(place.index(), method, caller);
                }
            },
        }
    }
}

/// The warn line of a node that answered with a JSON-RPC error object (CRD ch.35 R35.1.15, R35.1.16).
fn answered_with_error_line(node: &Node, method: &str, payload: &ErrorPayload) -> String {
    node.line(
        "EVM RPC ",
        &format!(
            " answered {method} with error {}: {}",
            payload.code,
            node.scrub(&payload.message)
        ),
    )
}

/// The debug line of a node attempt that failed in any other way (CRD ch.35 R35.1.8, R35.1.10, R35.1.16).
fn attempt_failed_line(node: &Node, method: &str, failure: &NodeFailure, cutoff_s: f64) -> String {
    node.line(
        "EVM RPC ",
        &format!(" failed {method}: {}", describe(failure, cutoff_s)),
    )
}

/// How long one exchange may run from its own start. A failover transport keeps the exchange of a node that hit
/// the cutoff until [`DIRECT_NODE_TIMEOUT_S`] (the same ratio to the cutoff for a scaled cutoff); a transport with
/// one node has no later node to move on to and ends the exchange at the cutoff (CRD ch.35 D35.11).
fn exchange_bound(cutoff_s: f64, node_count: usize) -> f64 {
    if node_count > 1 {
        cutoff_s * (DIRECT_NODE_TIMEOUT_S / NODE_CUTOFF_S)
    } else {
        cutoff_s
    }
}

/// The debug line of a node that has not answered at the cutoff while its exchange is kept (CRD ch.35 R35.1.10,
/// D35.11).
fn still_listening_line(node: &Node, method: &str, cutoff_s: f64) -> String {
    node.line(
        "EVM RPC ",
        &format!(" has no answer to {method} within {cutoff_s} s, still listening"),
    )
}

/// The debug line of a node whose answer came after its cutoff and ended the request (CRD ch.35 D35.11).
fn late_answer_line(node: &Node, method: &str) -> String {
    node.line(
        "EVM RPC ",
        &format!(" answered {method} after its cutoff; the answer is used"),
    )
}

/// The exchange of one node, ending with the position the node has in the request's order.
type Exchange<'a> = Pin<Box<dyn Future<Output = (usize, Result<ResponsePacket, NodeFailure>)> + Send + 'a>>;

/// Sends the request `method` to the node that the request asks as number `position`. The returned future is the only
/// handle of the exchange: the request keeps it in its in-flight set for as long as it may still answer.
fn start_exchange<'a>(
    inner: &'a Inner,
    node: &'a Node,
    position: usize,
    method: &'a str,
    methods: Methods<'a>,
    body: &'a [u8],
) -> Exchange<'a> {
    Box::pin(async move {
        let is_batch = methods.is_batch();
        let report = ExchangeReport::begin(node.place.as_ref(), method, inner.silent_after_s(node));
        let bound_s = inner.exchange_bound_s;
        let judged = exchange(
            &inner.wire,
            node,
            methods,
            body,
            AnswerTo::Request,
            bound_s,
            Some(report),
        )
        .await;
        learn_from_answer(node, method, is_batch, body, &judged.outcome);
        if let (Some(note), false, "eth_getLogs") = (&inner.log_failure_note, is_batch, method) {
            note_log_failure(note, log_failure_of(&judged));
        }
        (position, judged.outcome)
    })
}

/// Reads the node `index` through the filter route `route` in place of the `eth_getLogs` request `body`, as the
/// exchange of the node at `position` (CRD ch.17, status note of 2026-12-21 after R17.8.2, items 2 and 4). The end of
/// the route is the node's outcome: the logs as the answer to `body`, the error answer of the request of the route that
/// failed, whose line is written here at DEBUG or WARN as the route says, or a failure without an answer. The record of
/// what the node can do for a swap learns from that outcome as from an answer to `eth_getLogs` (CRD ch.35, status note
/// of 2026-12-21 after T35.61, item 3).
fn start_filter_read<'a>(
    inner: &Arc<Inner>,
    index: usize,
    position: usize,
    route: FilterRoute,
    body: &'a [u8],
) -> Exchange<'a> {
    let inner = inner.clone();
    Box::pin(async move {
        let request = serde_json::from_slice::<serde_json::Value>(body).unwrap_or_default();
        let id = request["id"].clone();
        let status_failure = Arc::new(Mutex::new(None));
        let send = filter_sender(inner.clone(), index, id.clone(), status_failure.clone());
        let end = route.run(request["params"].clone(), send, inner.exchange_bound_s).await;
        if let Some(note) = &inner.log_failure_note {
            let failure = match &end {
                FilterEnd::Logs(_) => None,
                FilterEnd::Error { code, message, .. } => rate_failure(*code, message),
                FilterEnd::Failed(_) => status_failure.lock().unwrap_or_else(PoisonError::into_inner).take(),
            };
            note_log_failure(note, failure);
        }
        let node = &inner.nodes[index];
        let outcome = match end {
            FilterEnd::Logs(logs) => {
                let answer = format!(r#"{{"jsonrpc":"2.0","id":{},"result":{}}}"#, id, logs);
                serde_json::from_str::<ResponsePacket>(&answer)
                    .map_err(|_| NodeFailure::Transport("undecodable JSON-RPC response body".to_owned()))
            },
            FilterEnd::Error {
                method,
                code,
                message,
                quiet,
            } => {
                let payload = ErrorPayload {
                    code,
                    message: message.into(),
                    data: None,
                };
                if quiet {
                    debug!("{}", answered_with_error_line(node, method, &payload));
                } else {
                    warn!("{}", answered_with_error_line(node, method, &payload));
                }
                Err(NodeFailure::JsonRpc {
                    payload,
                    http_status: None,
                })
            },
            FilterEnd::Failed(text) => Err(NodeFailure::Transport(text)),
        };
        learn_from_answer(node, "eth_getLogs", false, body, &outcome);
        (position, outcome)
    })
}

/// How a filter route sends one request to the node `index` of `inner`, with the id `id`: an exchange with that node
/// alone, never the failover path, bounded as one exchange of the transport, and told to the node's health record. A
/// failure without an answer is logged at DEBUG here; the route decides the line of an error answer. An answer of
/// `eth_newFilter` or `eth_getFilterLogs` that failed by its status alone puts its reason into `status_failure`, for the
/// note of a transport made by [`AlloyTransport::noting_log_failures`].
fn filter_sender(
    inner: Arc<Inner>,
    index: usize,
    id: serde_json::Value,
    status_failure: Arc<Mutex<Option<LogProbeFailure>>>,
) -> FilterSend {
    Arc::new(move |method: &'static str, params: serde_json::Value| {
        let (inner, id, status_failure) = (inner.clone(), id.clone(), status_failure.clone());
        Box::pin(async move {
            let node = &inner.nodes[index];
            let body = serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
                .to_string()
                .into_bytes();
            let report = ExchangeReport::begin(node.place.as_ref(), method, inner.silent_after_s(node));
            let judged = exchange(
                &inner.wire,
                node,
                Methods::Single(method),
                &body,
                AnswerTo::Request,
                inner.exchange_bound_s,
                Some(report),
            )
            .await;
            if let ("eth_newFilter" | "eth_getFilterLogs", Some(failure)) = (method, status_failure_of(&judged)) {
                *status_failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(failure);
            }
            match judged.outcome {
                Ok(ResponsePacket::Single(response)) => match response.payload.as_success() {
                    Some(result) => FilterAnswer::Result(result.get().to_owned()),
                    None => FilterAnswer::NoAnswer("undecodable JSON-RPC response body".to_owned()),
                },
                Ok(ResponsePacket::Batch(_)) => {
                    FilterAnswer::NoAnswer("a batch response answered a single request".to_owned())
                },
                Err(NodeFailure::JsonRpc { payload, .. }) => FilterAnswer::Error {
                    code: payload.code,
                    message: node.scrub(&payload.message),
                },
                Err(failure) => {
                    debug!(
                        "{}",
                        attempt_failed_line(node, method, &failure, inner.exchange_bound_s)
                    );
                    FilterAnswer::NoAnswer(describe(&failure, inner.exchange_bound_s))
                },
            }
        })
    })
}

/// Tells the record of what `node` can do for a swap what its answer to the request `method` showed (CRD ch.35, status
/// note of 2026-12-19 after T35.56, item 4): a result, or a JSON-RPC error. An exchange that ended without an answer
/// teaches nothing, and neither does a batch or a node whose set is not kept.
fn learn_from_answer(
    node: &Node,
    method: &str,
    is_batch: bool,
    body: &[u8],
    outcome: &Result<ResponsePacket, NodeFailure>,
) {
    use crate::eth::eth_node_capability::AnswerSeen;

    let Some(place) = node.place.as_ref().filter(|_| !is_batch) else {
        return;
    };
    let answer = match outcome {
        Ok(ResponsePacket::Single(response)) => match response.payload.as_success() {
            Some(result) => AnswerSeen::Result(result.get()),
            None => return,
        },
        Err(NodeFailure::JsonRpc { payload, .. }) => AnswerSeen::Error(&payload.message),
        _ => return,
    };
    place.set().capabilities().learn(place.index(), method, body, answer);
}

/// The reason the answer `judged` to a log request sets the mark *log probe failed* for, when the probe sent it (CRD
/// ch.35, status note of 2026-12-23 after T35.62, item 2): a JSON-RPC error that ch.64 reads as `slow_down`, or a failure
/// by the status alone. `None` for a result, for any other error and for no answer.
fn log_failure_of(judged: &Judged) -> Option<LogProbeFailure> {
    match &judged.outcome {
        Err(NodeFailure::JsonRpc { payload, .. }) => rate_failure(payload.code, &payload.message),
        _ => status_failure_of(judged),
    }
}

/// The reason of an answer that failed by its status alone: `slow_down` for 429, `http_status` for any other status.
fn status_failure_of(judged: &Judged) -> Option<LogProbeFailure> {
    judged.bare_failure_status.map(|status| {
        if status == http::StatusCode::TOO_MANY_REQUESTS {
            LogProbeFailure::SlowDown
        } else {
            LogProbeFailure::HttpStatus
        }
    })
}

/// `slow_down` for a JSON-RPC error that ch.64 reads as `slow_down` (the code 429 or a rate phrase, R64.3).
fn rate_failure(code: i64, message: &str) -> Option<LogProbeFailure> {
    classify_json_rpc(code, message, AnswerTo::Request)
        .filter(|failure| failure.reason == FailureReason::SlowDown)
        .map(|_| LogProbeFailure::SlowDown)
}

fn note_log_failure(note: &LogFailureNote, failure: Option<LogProbeFailure>) {
    *note.lock().unwrap_or_else(PoisonError::into_inner) = failure;
}

/// What one request knows about the nodes it has asked.
struct Walk<'a> {
    inner: &'a Inner,
    /// The coin's order when the request started.
    base: &'a [usize],
    /// The nodes the request has come to, in that order; a position below is an index into it.
    asked: Vec<usize>,
    /// The positions of the nodes that were read through a filter in place of the request (CRD ch.17, status note of
    /// 2026-12-21 after R17.8.2, item 4).
    through_filter: Vec<usize>,
    method: &'a str,
    /// `(position, failure)` of every exchange that ended without an answer and of every node that was passed over, in
    /// the order they ended.
    failures: Vec<(usize, NodeFailure)>,
}

impl<'a> Walk<'a> {
    fn node(&self, position: usize) -> &'a Node {
        let inner: &'a Inner = self.inner;
        &inner.nodes[self.asked[position]]
    }

    /// The request has come to the node `index`. Returns the node's position.
    fn come_to(&mut self, index: usize) -> usize {
        self.asked.push(index);
        self.asked.len() - 1
    }

    /// The request passes the node `index` over: it did not pass its check.
    fn pass_over(&mut self, index: usize, failure: CheckFailure) {
        let position = self.come_to(index);
        let text = format!(" gets no {}: {}", self.method, failure.text);
        debug!("{}", self.node(position).line("EVM RPC ", &text));
        self.failures.push((position, NodeFailure::Unusable(failure)));
    }

    /// Takes the end of the exchange at `position`. An answer ends the request: the order is rotated to the
    /// answering node (R35.1.9) and the answer is returned. A failure is logged and kept for the all-failed error.
    /// `asking` is the position of the node the request is waiting for at this moment; an answer from any other
    /// node came after that node's cutoff.
    fn settle(
        &mut self,
        position: usize,
        outcome: Result<ResponsePacket, NodeFailure>,
        asking: Option<usize>,
    ) -> Option<ResponsePacket> {
        let node = self.node(position);
        // The end of a read through a filter is no answer to `eth_getLogs`: the route has told the log read its outcome
        // and written the lines of its requests.
        let through_filter = self.through_filter.contains(&position);
        match outcome {
            Ok(packet) => {
                if asking != Some(position) {
                    debug!("{}", late_answer_line(node, self.method));
                }
                if let (Some(reads), false) = (&self.inner.log_reads, through_filter) {
                    reads.answered(&node.log_read_name());
                }
                // In the coin's own order: the answering node first, the nodes after it behind it, the nodes before
                // it last in their previous relative order.
                let mut rotated = self.base.to_vec();
                if let Some(at) = rotated.iter().position(|index| *index == self.asked[position]) {
                    rotated.rotate_left(at);
                }
                self.inner.set_order(rotated);
                Some(packet)
            },
            Err(failure) => {
                // A refusal that a log read is told of has its line at DEBUG (CRD ch.17, status note of 2026-12-19
                // after R17.8.2, item 5).
                let refusal_of_log_read = match (&self.inner.log_reads, &failure) {
                    (Some(reads), NodeFailure::JsonRpc { payload, .. }) if !through_filter => {
                        reads.error_answered(&node.log_read_name(), payload.code, &node.scrub(&payload.message))
                    },
                    _ => false,
                };
                if through_filter {
                    if let (Some(reads), NodeFailure::JsonRpc { payload, .. }) = (&self.inner.log_reads, &failure) {
                        reads.filter_error_answered(payload.code, &node.scrub(&payload.message));
                    }
                    if let Some(notes) = &self.inner.noted_failures {
                        notes.lock().unwrap_or_else(PoisonError::into_inner).push(noted_failure(
                            node,
                            &failure,
                            self.inner.cutoff_s,
                        ));
                    }
                } else if let Some(notes) = &self.inner.noted_failures {
                    // The caller writes the line of this failure, so it is noted and logged here at DEBUG only.
                    let line = match &failure {
                        NodeFailure::JsonRpc { payload, .. } => answered_with_error_line(node, self.method, payload),
                        other => attempt_failed_line(node, self.method, other, self.inner.cutoff_s),
                    };
                    debug!("{line}");
                    notes.lock().unwrap_or_else(PoisonError::into_inner).push(noted_failure(
                        node,
                        &failure,
                        self.inner.cutoff_s,
                    ));
                } else if let NodeFailure::JsonRpc { payload, .. } = &failure {
                    if refusal_of_log_read {
                        debug!("{}", answered_with_error_line(node, self.method, payload));
                    } else {
                        warn!("{}", answered_with_error_line(node, self.method, payload));
                    }
                } else {
                    debug!(
                        "{}",
                        attempt_failed_line(node, self.method, &failure, self.inner.cutoff_s)
                    );
                }
                self.failures.push((position, failure));
                None
            },
        }
    }

    /// The failures as `(node index, failure)` in the order the nodes were asked, whatever order they ended in.
    fn into_failures(mut self) -> Vec<(usize, NodeFailure)> {
        let asked = self.asked;
        self.failures.sort_by_key(|(position, _)| *position);
        self.failures
            .into_iter()
            .map(|(position, failure)| (asked[position], failure))
            .collect()
    }
}

/// Waits for `awaited`, which stands before the next node of the request, while the exchanges that were started may
/// still answer: the first answer ends the request and is the error here.
async fn while_listening<F: Future>(
    walk: &mut Walk<'_>,
    in_flight: &mut FuturesUnordered<Exchange<'_>>,
    awaited: F,
) -> Result<F::Output, ResponsePacket> {
    let mut awaited = Box::pin(awaited);
    loop {
        match select(in_flight.next(), &mut awaited).await {
            Either::Left((Some((ended, outcome)), _)) => {
                if let Some(packet) = walk.settle(ended, outcome, None) {
                    return Err(packet);
                }
            },
            Either::Left((None, _)) => return Ok(awaited.await),
            Either::Right((output, _)) => return Ok(output),
        }
    }
}

/// Serialise the [`RequestPacket`], try the nodes in the order of their record over the coin's order (CRD ch.35
/// R35.1.8; status note of 2026-12-16 after T35.47, items (d) and (e)), rotate the answering node to the front
/// (R35.1.9) and return its answer, or the all-failed error (R35.1.11).
///
/// The checks that are due are started first and not waited for. The check of a node whose hold has ended is waited for
/// when the request comes to that node, and the node is passed over when it fails. When every node is left out, the
/// request waits for their checks and asks each node as its check passes. A request that none of its nodes answered
/// does so before it fails with the left-out nodes whose check runs.
///
/// A node that is still silent at the cutoff does not end its exchange (D35.11): the request moves on and keeps
/// the exchange in `in_flight`, and the first answer of any node already asked ends the request. After the last
/// node the request waits for the exchanges that are left; each ends by itself at its own bound. No node is
/// asked twice.
async fn send_packet(inner: Arc<Inner>, req: RequestPacket) -> Result<ResponsePacket, TransportError> {
    let method = method_label(&req);
    let is_batch = matches!(req, RequestPacket::Batch(_));
    let batch_methods: Vec<String> = match &req {
        RequestPacket::Batch(_) => req.method_names().map(str::to_owned).collect(),
        RequestPacket::Single(_) => Vec::new(),
    };
    let methods = if is_batch {
        Methods::Batch(&batch_methods)
    } else {
        Methods::Single(&method)
    };
    let body = req.serialize().map_err(TransportError::ser_err)?;
    let body_bytes = body.get().as_bytes().to_vec();

    let base = inner.current_order();
    let mut walk = Walk {
        inner: &inner,
        base: &base,
        asked: Vec::with_capacity(base.len()),
        through_filter: Vec::new(),
        method: &method,
        failures: Vec::new(),
    };
    let keeps_exchanges = inner.exchange_bound_s > inner.cutoff_s;
    let mut in_flight = FuturesUnordered::new();

    // The nodes are sorted before a check can end, and a check that this request has started is the one it goes by,
    // also when it fails before the request comes to the node.
    let mut to_ask = inner.nodes_to_ask(&base);
    let started = inner.start_due_checks(&base);
    // The checks of left-out nodes that the request waits for because it has no other node to ask.
    let mut checks = FuturesUnordered::new();
    let check_of = |index: usize, check: CheckWait| async move { (index, outcome_of(check).await) };
    let mut came_to_left_out = to_ask.is_empty();
    if came_to_left_out {
        for &index in &base {
            match inner.gate_of_request(&started, index, true) {
                Gate::Open => to_ask.push_back((index, false)),
                Gate::Check(check) => checks.push(check_of(index, check)),
                Gate::Shut(failure) => walk.pass_over(index, failure),
            }
        }
    }
    // The `eth_getLogs` request of a log read asks the nodes that are refused for log reads after every other node,
    // each group in its order (CRD ch.17, status note of 2026-12-19 after R17.8.2, item 3).
    if let Some(reads) = &inner.log_reads {
        let (serving, refused): (VecDeque<_>, VecDeque<_>) = to_ask
            .into_iter()
            .partition(|(index, _)| !reads.is_refused(&inner.nodes[*index].log_read_name()));
        to_ask = serving;
        to_ask.extend(refused);
    }
    loop {
        // The next node of the request, and the outcome of its check where that came first.
        let (index, checked) = match to_ask.pop_front() {
            Some((index, false)) => (index, Ok(())),
            Some((index, true)) => match inner.gate_of_request(&started, index, false) {
                Gate::Open => (index, Ok(())),
                Gate::Shut(failure) => (index, Err(failure)),
                Gate::Check(check) => match while_listening(&mut walk, &mut in_flight, outcome_of(check)).await {
                    Ok(outcome) => (index, outcome),
                    Err(packet) => return Ok(packet),
                },
            },
            // No node has answered so far: the left-out nodes come last.
            None if !came_to_left_out => {
                came_to_left_out = true;
                let left: Vec<usize> = base
                    .iter()
                    .filter(|index| !walk.asked.contains(*index))
                    .copied()
                    .collect();
                for index in left {
                    match inner.gate_of_left_out(&started, index) {
                        Some(Gate::Open) => to_ask.push_back((index, false)),
                        Some(Gate::Check(check)) => checks.push(check_of(index, check)),
                        Some(Gate::Shut(_)) | None => (),
                    }
                }
                continue;
            },
            None => match while_listening(&mut walk, &mut in_flight, checks.next()).await {
                Ok(Some(checked)) => checked,
                Ok(None) => break,
                Err(packet) => return Ok(packet),
            },
        };
        if let Err(failure) = checked {
            walk.pass_over(index, failure);
            continue;
        }
        let position = walk.come_to(index);
        // The one place where a node of a log read is sent `eth_getLogs`: a node the log read hands a filter route
        // for is read through a filter instead (CRD ch.17, status note of 2026-12-21 after R17.8.2, item 4).
        let route = match &inner.log_reads {
            Some(reads) if !is_batch && method == "eth_getLogs" => {
                reads.filter_route(&inner.nodes[index].log_read_name())
            },
            _ => None,
        };
        match route {
            Some(route) => {
                walk.through_filter.push(position);
                in_flight.push(start_filter_read(&inner, index, position, route, &body_bytes));
            },
            None => in_flight.push(start_exchange(
                &inner,
                &inner.nodes[index],
                position,
                &method,
                methods,
                &body_bytes,
            )),
        }

        let mut cutoff = Timer::sleep(inner.cutoff_s);
        loop {
            match select(in_flight.next(), &mut cutoff).await {
                Either::Left((Some((ended, outcome)), _)) => {
                    if let Some(packet) = walk.settle(ended, outcome, Some(position)) {
                        return Ok(packet);
                    }
                    // Only the node being asked ends its turn; an earlier node that failed late is one more
                    // outcome, the wait for this node goes on.
                    if ended == position {
                        break;
                    }
                },
                // The node being asked is in the set until it ends, and its end leaves this loop.
                Either::Left((None, _)) => break,
                Either::Right(_) => {
                    if keeps_exchanges {
                        debug!("{}", still_listening_line(walk.node(position), &method, inner.cutoff_s));
                    }
                    break;
                },
            }
        }
    }

    while let Some((ended, outcome)) = in_flight.next().await {
        if let Some(packet) = walk.settle(ended, outcome, None) {
            return Ok(packet);
        }
    }

    // No node is asked twice, so the node names the read as well as its position does.
    let read_through_filter: Vec<usize> = walk
        .through_filter
        .iter()
        .map(|position| walk.asked[*position])
        .collect();
    let failures = walk.into_failures();
    if let (Some(reads), Some((index, _))) = (&inner.log_reads, deciding_failure(&failures)) {
        if read_through_filter.contains(index) {
            reads.failed_through_filter();
        }
    }
    Err(all_failed(&inner, failures))
}

/// One exchange with one node, at most `bound_s` seconds long, judged per CRD ch.35 R35.1.8. `to` says what the node
/// is answering. A request moves on at the cutoff without waiting for this to end (D35.11). `report` tells the record
/// of the node; `None` for a question of the check, which is reported as a whole.
///
/// The one place where a body is sent to a node, so the one place where it is counted, as `methods` (CRD ch.35, status
/// note of 2026-12-26 after T35.67, item 1).
async fn exchange(
    wire: &Wire,
    node: &Node,
    methods: Methods<'_>,
    body: &[u8],
    to: AnswerTo,
    bound_s: f64,
    mut report: Option<ExchangeReport<'_>>,
) -> Judged {
    let is_batch = methods.is_batch();
    methods.count_at(node);
    wire.event_handlers.on_outgoing_request(body);
    let mut sent = wire.sender.send(&node.uri, &node.frame, body, bound_s);
    let silent_after_s = report
        .as_ref()
        .map_or(bound_s, |report| report.silent_after_s.min(bound_s));
    let mut answer = within_cutoff(silent_after_s, &mut sent).await;
    if answer.is_none() {
        if let Some(report) = &mut report {
            report.silent();
        }
        if bound_s > silent_after_s {
            answer = within_cutoff(bound_s - silent_after_s, sent).await;
        }
    }
    let judged = match &answer {
        None => return Judged::silent(),
        Some(Err(text)) => {
            if let Some(report) = &mut report {
                report.broken();
            }
            return Judged::unreachable(node.scrub(text));
        },
        Some(Ok(answer)) => {
            let judged = judge(answer, is_batch, to);
            // The body of an answer that fails by its status alone is not handed on.
            if answer.status.is_success() || matches!(judged.outcome, Err(NodeFailure::JsonRpc { .. })) {
                wire.event_handlers.on_incoming_response(&answer.body);
            }
            judged
        },
    };
    if let Some(report) = &mut report {
        report.answered(&judged.verdict);
    }
    judged
}

/// The failure that decides the error of a request that every node failed: that of the last node that did not just hit
/// the cutoff, otherwise that of a node that was passed over. `None` when every node hit the cutoff.
fn deciding_failure(failures: &[(usize, NodeFailure)]) -> Option<&(usize, NodeFailure)> {
    failures
        .iter()
        .rev()
        .find(|(_, failure)| !matches!(failure, NodeFailure::Cutoff | NodeFailure::Unusable(_)))
        .or_else(|| {
            let unusable = |(_, failure): &&(usize, NodeFailure)| matches!(failure, NodeFailure::Unusable(_));
            failures.iter().find(unusable)
        })
}

/// The error of a request that every node failed (CRD ch.35 R35.1.11). A transport with exactly one node names
/// that node's transport-class failure as `<host>: <failure>`, without the "all EVM nodes failed:" prefix
/// (R35.1.14).
///
/// A node that was passed over gave no answer to the request, so its failure decides nothing while another node was
/// asked. When no node was, the error names every one with the reason of its check (status note of 2026-12-16 after
/// T35.47, item (d)).
fn all_failed(inner: &Inner, failures: Vec<(usize, NodeFailure)>) -> TransportError {
    if let Some(text) = no_node_usable_text(inner, &failures) {
        return TransportErrorKind::custom_str(&text);
    }
    match deciding_failure(&failures) {
        // The responding node's own error, naming that node (R35.1.15).
        Some((index, NodeFailure::JsonRpc { payload, .. })) => {
            let node = &inner.nodes[*index];
            TransportError::ErrorResp(ErrorPayload {
                code: payload.code,
                message: format!("{} (node {})", node.scrub(&payload.message), node.label).into(),
                data: payload.data.clone(),
            })
        },
        // A transport-class failure: every host tried, once, with its failure (R35.1.14).
        Some(_) => {
            let mut tried: Vec<(&str, String)> = Vec::new();
            for (index, failure) in &failures {
                let label = inner.nodes[*index].label.as_str();
                // The host leads its entry; a lower layer that repeats it inside its own text would name it twice.
                let text = describe(failure, inner.cutoff_s).replace(label, "the node");
                match tried.iter_mut().find(|(seen, _)| *seen == label) {
                    Some(entry) => entry.1 = text,
                    None => tried.push((label, text)),
                }
            }
            let listing = tried
                .into_iter()
                .map(|(label, text)| format!("{label}: {text}"))
                .collect::<Vec<_>>()
                .join("; ");
            if inner.nodes.len() == 1 {
                // One node has nothing to be "all" of: the error names that node's failure alone.
                TransportErrorKind::custom_str(&listing)
            } else {
                TransportErrorKind::custom_str(&format!("all EVM nodes failed: {listing}"))
            }
        },
        // Every node hit the cutoff, or there is no node: a generic error that names no node.
        None => TransportErrorKind::custom_str(&format!(
            "EVM nodes unreachable: no node answered within {} s",
            inner.cutoff_s
        )),
    }
}

/// `no node of <ticker> is usable: <host[:port]> (<reason>), ...` when the request asked no node because none passed
/// its check.
///
/// The nodes are named in the order of their list, whatever order their checks ended in.
fn no_node_usable_text(inner: &Inner, failures: &[(usize, NodeFailure)]) -> Option<String> {
    let mut failures: Vec<&(usize, NodeFailure)> = failures.iter().collect();
    failures.sort_by_key(|(index, _)| *index);
    let named = failures.iter().map(|(index, failure)| match failure {
        NodeFailure::Unusable(failure) => {
            let place = inner.nodes[*index].place.as_ref()?;
            Some(format!("{} ({})", place.name(), failure.reason.name()))
        },
        _ => None,
    });
    let named = named.collect::<Option<Vec<String>>>()?;
    let ticker = inner.nodes[failures.first()?.0].slot.ticker();
    Some(format!("no node of {ticker} is usable: {}", named.join(", ")))
}

/// Runs `fut` for at most `seconds`; `None` means the bound elapsed first. The same select-with-timer on the
/// native and the WASM target.
async fn within_cutoff<F: Future>(seconds: f64, fut: F) -> Option<F::Output> {
    let fut = Box::pin(fut);
    match select(fut, Timer::sleep(seconds)).await {
        Either::Left((output, _)) => Some(output),
        Either::Right(_) => None,
    }
}

/// How long past the exchange's bound the spawned HTTP exchange may live. The caller's [`within_cutoff`] must win
/// the race so that a timed-out node is reported as a cutoff; the exchange's own bound only has to end the spawned
/// task soon after, so it is slightly later. On wasm32 there is no spawned task: the fetch cannot be aborted here,
/// and the caller's [`within_cutoff`] timer alone ends the wait at the exchange bound.
#[cfg(not(target_arch = "wasm32"))]
const SPAWNED_EXCHANGE_GRACE_S: f64 = 1.;

/// The shared HTTP client of the native build follows no redirect, so `frame.no_redirect` needs nothing more here.
#[cfg(not(target_arch = "wasm32"))]
async fn send_http(uri: &http::Uri, frame: &RequestFrame, body: &[u8], bound_s: f64) -> Result<NodeAnswer, String> {
    use mm2_net::transport::slurp_req_bounded;

    let mut req = http::Request::new(body.to_vec());
    *req.method_mut() = http::Method::POST;
    *req.uri_mut() = uri.clone();
    *req.headers_mut() = frame.headers.clone();

    let (status, headers, response_bytes) = slurp_req_bounded(req, bound_s + SPAWNED_EXCHANGE_GRACE_S)
        .await
        .map_err(|e| e.to_string())?;
    let retry_after = headers
        .get(http::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok());
    Ok(NodeAnswer::new(status, retry_after.map(str::to_owned), response_bytes))
}

/// A request of a node with headers is made with manual redirect handling (`frame.no_redirect`): the browser then
/// reports a redirect as an opaque answer, which is a failed attempt (CRD ch.35 R35.1.18 item 3).
#[cfg(target_arch = "wasm32")]
async fn send_http(uri: &http::Uri, frame: &RequestFrame, body: &[u8], _bound_s: f64) -> Result<NodeAnswer, String> {
    use mm2_net::wasm_http::FetchRequest;

    let body_string = String::from_utf8(body.to_vec()).map_err(|e| e.to_string())?;
    let mut request = FetchRequest::post(&uri.to_string()).cors().body_utf8(body_string);
    if frame.no_redirect {
        request = request.redirect_manual();
    }
    // Every name is in the lower-case form of `http::HeaderName`, so a header of the node cannot sit beside a second
    // spelling of the same name.
    for (name, value) in &frame.headers {
        // A value that is not visible ASCII cannot be sent through the browser API: a fixed text, never the value.
        let value = value
            .to_str()
            .map_err(|_| "a request header value is not visible ASCII".to_owned())?;
        request = request.header(name.as_str(), value);
    }
    if !frame.headers.contains_key(http::header::ACCEPT) {
        request = request.header(http::header::ACCEPT.as_str(), "application/json");
    }
    let (status, response_str) = request.request_str().await.map_err(|e| format!("{e:?}"))?;

    Ok(NodeAnswer::new(status, None, response_str.into_bytes()))
}

#[cfg(test)] mod call_counts_tests;
#[cfg(test)] mod node_headers_tests;
#[cfg(test)] mod node_health_tests;
#[cfg(test)] pub(crate) mod test_support;
#[cfg(test)] mod tests;
