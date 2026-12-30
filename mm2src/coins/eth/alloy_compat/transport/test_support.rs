//! Deterministic stand-ins for EVM nodes: a [`StubSender`] replaces the HTTP exchange of the transport so the
//! failover rules of CRD ch.35 §35.1.F can be checked without a network.

use super::*;
use crate::eth::alloy_compat::provider::provider_from_transport;
use crate::eth::alloy_compat::KdfProvider;
use crate::node_url::listed_nodes;
use serde_json::{json, Value as Json};
use std::sync::OnceLock;
use std::thread::ThreadId;

/// What a stub node does with one request.
pub(crate) enum Reply {
    /// HTTP 200 with this body.
    Body(String),
    /// The exchange fails (connection refused, ...); the text is the lower layer's message.
    Fail(String),
    /// The node never answers; only the bound of the exchange ends the attempt.
    Hang,
    /// HTTP 200 with this body, `seconds` after the request was sent.
    BodyAfter(f64, String),
    /// The exchange fails with this text, `seconds` after the request was sent.
    FailAfter(f64, String),
    /// An answer with this HTTP status, this `Retry-After` and this body.
    Http(u16, Option<&'static str>, String),
    /// The reply the test sends on this channel, when it sends it; the node never answers when the sender is
    /// dropped. A test that plays a node this way decides when the answer comes, without a clock.
    When(futures::channel::oneshot::Receiver<Reply>),
}

/// One request as a stub node saw it.
pub(crate) struct Call {
    /// The full configured URI, as the HTTP layer would have been given it.
    pub uri: String,
    /// The host of the URI.
    pub host: String,
    pub method: String,
    pub request: Json,
}

type Handler = dyn Fn(&Call) -> Reply + Send + Sync;

#[derive(Clone)]
pub(crate) struct StubSender {
    handler: Arc<Handler>,
    calls: Arc<Mutex<Vec<(String, String)>>>,
    /// The `bound_s` each request was sent with.
    bounds: Arc<Mutex<Vec<f64>>>,
    /// The full URI, the method and the frame of each request, in arrival order.
    frames: Arc<Mutex<Vec<(String, String, RequestFrame)>>>,
}

impl fmt::Debug for StubSender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { write!(f, "StubSender") }
}

impl StubSender {
    pub(crate) fn new(handler: impl Fn(&Call) -> Reply + Send + Sync + 'static) -> Self {
        StubSender {
            handler: Arc::new(handler),
            calls: Arc::default(),
            bounds: Arc::default(),
            frames: Arc::default(),
        }
    }

    /// `(uri, method, frame)` of every request that reached a node, in arrival order: the headers and the redirect
    /// rule each request went out with (CRD ch.35 R35.1.18).
    pub(crate) fn frames(&self) -> Vec<(String, String, RequestFrame)> { self.frames.lock().unwrap().clone() }

    /// `(host, method)` of every request that reached a node, in arrival order.
    pub(crate) fn calls(&self) -> Vec<(String, String)> { self.calls.lock().unwrap().clone() }

    /// The hosts that received a request, in arrival order.
    pub(crate) fn hosts(&self) -> Vec<String> { self.calls().into_iter().map(|(host, _)| host).collect() }

    pub(crate) fn hosts_for(&self, method: &str) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|(_, m)| m == method)
            .map(|(host, _)| host)
            .collect()
    }

    /// The exchange bound every request was sent with, in arrival order.
    pub(crate) fn bounds(&self) -> Vec<f64> { self.bounds.lock().unwrap().clone() }

    pub(crate) fn clear(&self) {
        self.calls.lock().unwrap().clear();
        self.bounds.lock().unwrap().clear();
        self.frames.lock().unwrap().clear();
    }
}

impl NodeSender for StubSender {
    fn send<'a>(
        &'a self,
        uri: &'a http::Uri,
        frame: &'a RequestFrame,
        body: &'a [u8],
        bound_s: f64,
    ) -> NodeSendFuture<'a> {
        let request: Json = serde_json::from_slice(body).unwrap();
        let method = match &request {
            Json::Array(_) => "batch".to_owned(),
            single => single["method"].as_str().unwrap().to_owned(),
        };
        let call = Call {
            uri: uri.to_string(),
            host: uri.host().unwrap().to_owned(),
            method,
            request,
        };
        self.calls
            .lock()
            .unwrap()
            .push((call.host.clone(), call.method.clone()));
        self.bounds.lock().unwrap().push(bound_s);
        self.frames
            .lock()
            .unwrap()
            .push((call.uri.clone(), call.method.clone(), frame.clone()));
        Box::pin(play((self.handler)(&call)))
    }
}

/// What a stub node does with `reply`.
fn play(reply: Reply) -> futures::future::BoxFuture<'static, Result<NodeAnswer, String>> {
    let ok = |body: String| Ok(NodeAnswer::new(http::StatusCode::OK, None, body.into_bytes()));
    Box::pin(async move {
        match reply {
            Reply::Body(body) => ok(body),
            Reply::Fail(text) => Err(text),
            Reply::Hang => futures::future::pending().await,
            Reply::BodyAfter(seconds, body) => {
                Timer::sleep(seconds).await;
                ok(body)
            },
            Reply::FailAfter(seconds, text) => {
                Timer::sleep(seconds).await;
                Err(text)
            },
            Reply::Http(status, retry_after, body) => Ok(NodeAnswer::new(
                http::StatusCode::from_u16(status).unwrap(),
                retry_after.map(str::to_owned),
                body.into_bytes(),
            )),
            Reply::When(sent) => match sent.await {
                Ok(reply) => play(reply).await,
                Err(_) => futures::future::pending().await,
            },
        }
    })
}

/// One request that a stub node holds without an answer until the test releases it, so that the test decides when
/// the answer comes, without a clock.
#[derive(Default)]
pub(crate) struct HeldReply(Mutex<Option<(Json, futures::channel::oneshot::Sender<Reply>)>>);

impl HeldReply {
    /// Holds the request of `call`: the node answers it when [`HeldReply::release`] is called.
    pub(crate) fn hold(&self, call: &Call) -> Reply {
        let (sender, receiver) = futures::channel::oneshot::channel();
        *self.0.lock().unwrap() = Some((call.request.clone(), sender));
        Reply::When(receiver)
    }

    /// Whether a request is held.
    pub(crate) fn holds(&self) -> bool { self.0.lock().unwrap().is_some() }

    /// Answers the held request with what `reply` makes of it; nothing happens when no request is held.
    pub(crate) fn release(&self, reply: impl FnOnce(&Json) -> Reply) {
        if let Some((request, sender)) = self.0.lock().unwrap().take() {
            // The request may have ended at its bound meanwhile.
            let _ = sender.send(reply(&request));
        }
    }
}

/// A JSON-RPC success body for `request` whose `result` text is exactly `result_text`.
pub(crate) fn result_body(request: &Json, result_text: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":{},"result":{}}}"#, request["id"], result_text)
}

/// A JSON-RPC error body for `request`.
pub(crate) fn error_body(request: &Json, code: i64, message: &str) -> String {
    json!({"jsonrpc": "2.0", "id": request["id"], "error": {"code": code, "message": message}}).to_string()
}

/// A transport over `urls` whose nodes are played by `handler`. `cutoff_s` is the per-node cutoff.
pub(crate) fn stub_transport(
    urls: &[&str],
    cutoff_s: f64,
    handler: impl Fn(&Call) -> Reply + Send + Sync + 'static,
) -> (AlloyTransport, StubSender) {
    stub_transport_with_handlers(urls, cutoff_s, vec![], handler)
}

pub(crate) fn stub_transport_with_handlers(
    urls: &[&str],
    cutoff_s: f64,
    event_handlers: Vec<RpcTransportEventHandlerShared>,
    handler: impl Fn(&Call) -> Reply + Send + Sync + 'static,
) -> (AlloyTransport, StubSender) {
    let nodes = listed_nodes("TEST", urls.iter().map(|u| (*u).to_owned()).collect());
    stub_transport_of_nodes(nodes, cutoff_s, event_handlers, handler)
}

/// Like [`stub_transport_with_handlers`] for nodes that already carry the ticker and the list position their log
/// lines name (CRD ch.35 R35.1.16).
pub(crate) fn stub_transport_of_nodes(
    nodes: Vec<ListedNode>,
    cutoff_s: f64,
    event_handlers: Vec<RpcTransportEventHandlerShared>,
    handler: impl Fn(&Call) -> Reply + Send + Sync + 'static,
) -> (AlloyTransport, StubSender) {
    let sender = StubSender::new(handler);
    let transport = AlloyTransport::with_sender(nodes, event_handlers, Arc::new(sender.clone()), cutoff_s).unwrap();
    (transport, sender)
}

/// Like [`stub_transport`], wrapped into the provider the coin code uses.
pub(crate) fn stub_provider(
    urls: &[&str],
    cutoff_s: f64,
    handler: impl Fn(&Call) -> Reply + Send + Sync + 'static,
) -> (KdfProvider, StubSender) {
    let (transport, sender) = stub_transport(urls, cutoff_s, handler);
    (provider_from_transport(transport), sender)
}

/// Stub nodes that share a node set, as the nodes of a coin do.
pub(crate) struct StubNodes {
    pub(crate) failover: AlloyTransport,
    /// The transport of each node on its own, in the order of the set.
    pub(crate) direct: Vec<AlloyTransport>,
    pub(crate) places: Vec<NodePlace>,
    pub(crate) sender: StubSender,
}

impl StubNodes {
    /// The nodes as the list of a coin holds them.
    pub(crate) fn web3_instances(&self) -> Vec<crate::eth::Web3Instance> {
        let instance = |(direct, place): (&AlloyTransport, &NodePlace)| crate::eth::Web3Instance {
            url: direct.inner.nodes[0].configured.clone(),
            web3: provider_from_transport(direct.clone()),
            place: place.clone(),
        };
        self.direct.iter().zip(&self.places).map(instance).collect()
    }
}

/// The nodes `urls` of the coin `ticker`, none of them checked. An exchange is silent after `silence_s` in place of the
/// 10 s, and the other bounds have the same ratio to it as in production.
pub(crate) fn stub_nodes_of_a_set(
    ticker: &str,
    urls: &[&str],
    silence_s: f64,
    handler: impl Fn(&Call) -> Reply + Send + Sync + 'static,
) -> StubNodes {
    let nodes = listed_nodes(ticker, urls.iter().map(|url| (*url).to_owned()).collect());
    stub_set_of_nodes(nodes, silence_s, handler)
}

/// Like [`stub_nodes_of_a_set`] for nodes that already carry their list positions and headers.
pub(crate) fn stub_set_of_nodes(
    nodes: Vec<ListedNode>,
    silence_s: f64,
    handler: impl Fn(&Call) -> Reply + Send + Sync + 'static,
) -> StubNodes {
    let places = NodeSet::with_silence(&nodes, Default::default(), silence_s).places();
    let (failover, sender) = stub_transport_of_nodes(nodes.clone(), silence_s, vec![], handler);
    let direct_bound_s = silence_s * (DIRECT_NODE_TIMEOUT_S / NODE_CUTOFF_S);
    let direct = nodes.into_iter().zip(&places).map(|(node, place)| {
        AlloyTransport::with_sender(vec![node], vec![], Arc::new(sender.clone()), direct_bound_s)
            .unwrap()
            .in_places(vec![place.clone()])
    });
    StubNodes {
        direct: direct.collect(),
        failover: failover.in_places(places.clone()),
        places,
        sender,
    }
}

/// Collects every log line emitted while it is installed, so a test can look for a leaked credential.
struct CapturingLogger;

/// Each captured line with the id of the thread that wrote it.
static CAPTURED: Mutex<Vec<(ThreadId, String)>> = Mutex::new(Vec::new());
static INSTALL: OnceLock<bool> = OnceLock::new();
static LOGGER: CapturingLogger = CapturingLogger;

impl common::log::log_crate::Log for CapturingLogger {
    fn enabled(&self, _: &common::log::log_crate::Metadata) -> bool { true }

    fn log(&self, record: &common::log::log_crate::Record) {
        capture_line(format!("{} {}", record.level(), record.args()));
    }

    fn flush(&self) {}
}

/// Stores a line under the id of the calling thread. Both capture paths call it on the thread that logs.
fn capture_line(line: String) {
    CAPTURED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((std::thread::current().id(), line));
}

/// Collects the lines of the `log!` macro, which does not go through the `log` crate.
struct CapturingCallback;

impl common::log::LogCallback for CapturingCallback {
    fn callback(&mut self, _level: common::log::LogLevel, line: String) { capture_line(line); }
}

/// Installs the capturing logger and the `log!` capture. The answer is decided once per process, by the first caller,
/// and every caller gets the same one: `false` means another logger was installed first and owns the process, in which
/// case the captured lines are empty and a test must not assert that a line is present.
pub(crate) fn install_log_capture() -> bool {
    use common::log::log_crate::{set_logger, set_max_level, LevelFilter};
    let installed = *INSTALL.get_or_init(|| set_logger(&LOGGER).is_ok());
    set_max_level(LevelFilter::Trace);
    common::log::register_callback(CapturingCallback);
    installed
}

/// Every line captured so far, from every thread of the process.
pub(crate) fn captured_log_lines() -> Vec<String> {
    CAPTURED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .map(|(_, line)| line.clone())
        .collect()
}

/// Whether `line` says that a node goes on hold or comes back from one (CRD ch.35, status note of 2026-12-16 after
/// T35.47, item (k)). Such a line is about the node; a test that counts the lines of a request leaves it out.
pub(crate) fn is_hold_line(line: &str) -> bool {
    line.contains("] EVM RPC ") && (line.contains(" is on hold for ") || line.ends_with(" answers again"))
}

/// The lines captured so far that the calling thread wrote itself, in the order it wrote them. A test that counts
/// lines uses this, so that a test running at the same time on another thread cannot change its counts. A line
/// that the code under test writes from another thread (a spawned task, a worker thread) is not in this list.
pub(crate) fn captured_log_lines_of_this_thread() -> Vec<String> {
    let this_thread = std::thread::current().id();
    CAPTURED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .filter(|(thread, _)| *thread == this_thread)
        .map(|(_, line)| line.clone())
        .collect()
}
