//! Log reads through a filter, for a node that refuses `eth_getLogs` (CRD ch.17, status note of 2026-12-21 after
//! R17.8.2).
//!
//! # Purpose
//!
//! Some public nodes refuse every `eth_getLogs` request, a request of one block included, and serve the same logs
//! through a filter. For a node whose logs state is refused, the request of one log read goes over the *filter
//! route*: `eth_newFilter` with the same block numbers, address and topics, `eth_getFilterLogs` with the filter id,
//! and an `eth_uninstallFilter` that the read does not wait for (item 2). An id that is too short is neither read nor
//! uninstalled (item 3). The answer is checked against the request
//! before it is used (item 3), and each node keeps the state of its route: unknown, works, or not usable since a
//! time (item 6).
//!
//! # Public exports
//!
//! - [`FilterRoute`]: the route of one request of one node, as the window state hands it out. The transport of the
//!   EVM nodes runs it at the place where it would send the node the `eth_getLogs` request ([`FilterRoute::run`]),
//!   so every read of one node, and the failover path, use it without code of their own (item 4).
//! - [`FilterSend`], [`FilterAnswer`]: how the route sends one request to its node, and what came back.
//! - [`FilterEnd`]: how the route ended, as the transport hands it on in place of the answer to `eth_getLogs`.
//! - [`FilterLogs`]: the state of the route of a node, as the record of what a node can do for a swap and
//!   `node_status` read it (CRD ch.35 and ch.64, status notes of 2026-12-21).
//!
//! # Invariants
//!
//! - A node whose logs state is serving never gets a filter request: the window state hands out a route only for a
//!   refused node, and a read of one node asks for it only while its node is refused (item 1).
//! - The three requests of a route go to the one node that installed the filter, never over the failover path.
//! - At most one route runs per node (item 7): the slot is taken before `eth_newFilter` and freed when the route
//!   ends, also when its request goes on after its time bound, or when it is dropped. The uninstall does not hold it.
//! - A route that waited for its turn sends nothing when the route of the node has become not usable meanwhile: it ends
//!   as an ordinary failure that changes neither the state nor its hour (item 7).
//! - The whole route, the wait for the slot included, ends at the latest at the bound of one exchange of the transport
//!   (30 s) after its start (item 2), so no node holds the slot for longer.
//! - The uninstall is sent after every route that got a filter id of at least [`FILTER_ID_MIN_HEX_DIGITS`], also when
//!   the route is dropped after that, as background work of the coin that ends when the coin is deactivated or the
//!   node stops. A shorter id is not uninstalled, because on another backend it can name another client's filter.
//! - A time bound, a failure of the transport and a rate limit never make a route not usable (item 5).
//! - Only an answer of the kinds of items 3 and 5 makes a route not usable. Within the hour that follows, a later
//!   answer that works does not undo it; after the hour, one read at a time tries the route again (item 6).
//! - A refusal of the size of one block, which makes the route not usable, also removes the next size of the node
//!   (item 5), so the try after the hour asks the window of the node again.
//! - The lines of the route are INFO lines in the form of CRD ch.35 R35.1.16; it writes no WARN line (item 8).

use super::*;
use futures::lock::{Mutex as AsyncMutex, OwnedMutexGuard};

/// The fewest hex digits after `0x` a filter id needs to be used (CRD ch.17, status note of 2026-12-21 after R17.8.2,
/// item 3): a shorter id can be the id of another client's filter on a gateway that spreads requests over several
/// backends, so it is not uninstalled either.
pub(crate) const FILTER_ID_MIN_HEX_DIGITS: usize = 16;

/// The phrase of an `eth_getFilterLogs` answer that says that the node does not know the filter (item 5), lower case.
const FILTER_NOT_FOUND: &str = "filter not found";

/// The state of the filter route of one node (CRD ch.17, status note of 2026-12-21 after R17.8.2, item 6), as
/// `node_status` shows it (CRD ch.64, status note of 2026-12-21).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum FilterLogs {
    /// The route has not answered yet.
    Unknown,
    /// An answer of `eth_getFilterLogs` passed the checks.
    Works,
    /// The route is not usable since `since` (UNIX seconds).
    NotUsable { since: u64 },
}

/// What the window state keeps of the filter route of one node.
#[derive(Debug, Default)]
pub(super) struct FilterLogState {
    /// When (UNIX seconds) the route became not usable; `None` while it is unknown or works.
    not_usable_since: Option<u64>,
    /// Whether an answer of the route passed the checks since the route was last not usable.
    works: bool,
    /// Whether a read is trying the route again after its hour.
    trying: bool,
    /// Whether the INFO line of the first time the route works for the node has been written in this session.
    told_works: bool,
}

/// What one request of the route got from its node.
#[derive(Debug)]
pub(crate) enum FilterAnswer {
    /// The node answered with this result, as JSON text.
    Result(String),
    /// The node answered with a JSON-RPC error; the message is scrubbed of the node's URL.
    Error { code: i64, message: String },
    /// No answer: the time bound of the exchange ended it, or the transport failed. The text says which.
    NoAnswer(String),
}

/// Sends the request of the method and the params given to the node of the route, with the bound of one exchange of
/// the transport. A request is sent only when its future is polled.
pub(crate) type FilterSend = Arc<dyn Fn(&'static str, Json) -> BoxFuture<'static, FilterAnswer> + Send + Sync>;

/// How a route ended, as the transport hands it on in place of the answer to `eth_getLogs`.
#[derive(Debug)]
pub(crate) enum FilterEnd {
    /// The logs `eth_getFilterLogs` answered, as JSON text, after they passed the checks of item 3.
    Logs(String),
    /// A request of the route was answered with a JSON-RPC error. `quiet`: the transport writes its line of the
    /// answer at DEBUG (item 8), because the answer made the route not usable or refused the size.
    Error {
        method: &'static str,
        code: i64,
        message: String,
        quiet: bool,
    },
    /// The route failed without an error answer: no answer, or an answer that is not used. The text says which.
    Failed(String),
}

/// The route of one log request of one node (CRD ch.17, status note of 2026-12-21 after R17.8.2, item 2). The window
/// state hands it out ([`LogsWindow::begin_filter_route`]); it is run once.
pub(crate) struct FilterRoute {
    window: LogsWindow,
    /// The node, under the name the window state knows it by.
    node: String,
    /// When this route is the try of a route that has been not usable for an hour (item 6): the time (UNIX seconds)
    /// since which it was not usable when the try began. A route that became not usable again since then has another
    /// time, so this try is no longer the one the window state knows.
    retry: Option<u64>,
    /// Whether the outcome has been told to the window state.
    settled: bool,
    /// Where the uninstall is registered as background work; `None`: it runs unregistered, within its bound.
    owner: Option<BackgroundOwner>,
}

impl fmt::Debug for FilterRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FilterRoute")
            .field("node", &self.node)
            .field("retry", &self.retry)
            .finish()
    }
}

/// A try that is dropped before its outcome leaves the route not usable, and the next read tries again.
impl Drop for FilterRoute {
    fn drop(&mut self) {
        if !self.settled {
            self.window.end_filter_try(&self.node, self.retry);
        }
    }
}

/// What the request a route replaces asked for: its block range, its addresses and its topics.
struct AskedLogs {
    from: u64,
    to: u64,
    /// The addresses, lower-case hex; empty when the request names none.
    addresses: Vec<String>,
    /// For each topic position the request names, the values a log may have there, lower-case hex; `None` for a
    /// position the request leaves open.
    topics: Vec<Option<Vec<String>>>,
}

impl AskedLogs {
    /// The request of the `eth_getLogs` params `params`; `None` when it names no block numbers.
    fn of(params: &Json) -> Option<AskedLogs> {
        let filter = &params[0];
        let from = quantity(&filter["fromBlock"])?;
        let to = quantity(&filter["toBlock"])?;
        let addresses = match &filter["address"] {
            Json::String(address) => vec![address.to_ascii_lowercase()],
            Json::Array(addresses) => addresses.iter().filter_map(hex_text).collect(),
            _ => Vec::new(),
        };
        let topics = match &filter["topics"] {
            Json::Array(positions) => positions
                .iter()
                .map(|position| match position {
                    Json::String(topic) => Some(vec![topic.to_ascii_lowercase()]),
                    Json::Array(values) => Some(values.iter().filter_map(hex_text).collect()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        Some(AskedLogs {
            from,
            to,
            addresses,
            topics,
        })
    }

    /// How many blocks the request covers.
    fn covered(&self) -> u64 { self.to.saturating_sub(self.from).saturating_add(1) }

    /// Whether `log` matches the request (item 3): its address is a requested one; at each topic position the request
    /// names, its topic is one of the requested values; its `blockNumber` lies within the range; and `removed` is not
    /// true. A log without a `blockNumber` does not match. Addresses and topics are compared as hex, case aside.
    fn matches(&self, log: &Json) -> bool {
        let address_matches = self.addresses.is_empty()
            || hex_text(&log["address"]).is_some_and(|address| self.addresses.contains(&address));
        let topics_match = self.topics.iter().enumerate().all(|(position, values)| match values {
            None => true,
            Some(values) => hex_text(&log["topics"][position]).is_some_and(|topic| values.contains(&topic)),
        });
        let in_range = quantity(&log["blockNumber"]).is_some_and(|block| (self.from..=self.to).contains(&block));
        address_matches && topics_match && in_range && log["removed"] != Json::Bool(true)
    }
}

/// A JSON-RPC quantity (`"0x..."`) as a number.
fn quantity(value: &Json) -> Option<u64> { u64::from_str_radix(value.as_str()?.strip_prefix("0x")?, 16).ok() }

/// A hex text in lower case.
fn hex_text(value: &Json) -> Option<String> { value.as_str().map(str::to_ascii_lowercase) }

/// The filter id of the answer `result` of `eth_newFilter`: a `0x` text of hex digits. `None` for any other answer.
fn filter_id(result: &str) -> Option<String> {
    let id = serde_json::from_str::<Json>(result).ok()?.as_str()?.to_owned();
    let digits = id.strip_prefix("0x")?;
    (!digits.is_empty() && digits.chars().all(|c| c.is_ascii_hexdigit())).then_some(id)
}

/// Whether an error answer to the filter method `method` says that the node does not serve it (item 5): the code
/// -32601, or the method named together with one of the phrases of a refusal of logs.
fn method_not_served(method: &str, code: i64, message: &str) -> bool {
    let lower = message.to_lowercase();
    code == METHOD_NOT_FOUND_CODE
        || (lower.contains(&method.to_lowercase()) && LOGS_REFUSAL_PHRASES.iter().any(|phrase| lower.contains(phrase)))
}

/// What an error answer of a request of the route does (item 5).
enum ErrorKind {
    /// An ordinary failure of the read; the transport's line is written at WARN.
    Ordinary,
    /// A refusal of the size of more than one block: an ordinary failure whose descent the read goes on with; the
    /// transport's line is written at DEBUG.
    SizeRefused,
    /// A refusal of the size of one block: the route is not usable, and the node has no next size any more; the
    /// transport's line is written at DEBUG.
    OneBlockRefused,
    /// The route is not usable for another reason; the transport's line is written at DEBUG.
    NotUsable,
}

/// Sorts the error answer `code` and `message` of `method` for a request of `covered` blocks, in the order of the
/// status note of 2026-12-19 after R17.8.2: lookback, then rate limit, then size, then not served, then other.
fn error_kind(method: &'static str, code: i64, message: &str, covered: u64) -> ErrorKind {
    match classify_logs_error(code, message) {
        LogsError::Lookback | LogsError::RateLimited => ErrorKind::Ordinary,
        LogsError::Size(_) if covered > 1 => ErrorKind::SizeRefused,
        LogsError::Size(_) => ErrorKind::OneBlockRefused,
        LogsError::NotServed => ErrorKind::NotUsable,
        LogsError::Other if method_not_served(method, code, message) => ErrorKind::NotUsable,
        // Any other error answer of `eth_newFilter` makes the route not usable.
        LogsError::Other if method == "eth_newFilter" => ErrorKind::NotUsable,
        LogsError::Other if without_node_suffix(message).to_lowercase().contains(FILTER_NOT_FOUND) => {
            ErrorKind::NotUsable
        },
        LogsError::Other => ErrorKind::Ordinary,
    }
}

impl FilterRoute {
    /// Reads the logs the `eth_getLogs` params `params` ask for through a filter of the route's node, with `send`
    /// (CRD ch.17, status note of 2026-12-21 after R17.8.2, items 2, 3, 5 and 7). The outcome is told to the window
    /// state, which writes the lines of item 8.
    ///
    /// The whole route, the wait for the slot included, ends at the latest `bound_s` seconds after its start. That end
    /// is an ordinary failure: it frees the slot, ends a try, and sends the uninstall when an id was received.
    pub(crate) fn run(mut self, params: Json, send: FilterSend, bound_s: f64) -> BoxFuture<'static, FilterEnd> {
        Box::pin(async move {
            let bound = self.window.route_bound(bound_s);
            let ended = {
                let steps = Box::pin(self.steps(params, send));
                match select(steps, bound).await {
                    Either::Left((end, _)) => Some(end),
                    // The steps are dropped here, and with them the slot and, when an id was received, the guard that
                    // sends the uninstall.
                    Either::Right(_) => None,
                }
            };
            match ended {
                Some(end) => end,
                None => {
                    let text = format!("a log read through a filter did not end within {bound_s} s");
                    debug!("{}: {}", self.node, text);
                    self.ordinary(FilterEnd::Failed(text))
                },
            }
        })
    }

    /// The steps of [`FilterRoute::run`], without its bound.
    fn steps(&mut self, params: Json, send: FilterSend) -> BoxFuture<'_, FilterEnd> {
        Box::pin(async move {
            let Some(asked) = AskedLogs::of(&params) else {
                return self.ordinary(FilterEnd::Failed("the log request names no block numbers".to_owned()));
            };
            // Item 7: one route per node at a time; a read waits for its turn within its own time bound.
            let slot = self.window.filter_slot(&self.node);
            let _turn: OwnedMutexGuard<()> =
                match select(Box::pin(slot.lock_owned()), self.window.request_cutoff()).await {
                    Either::Left((turn, _)) => turn,
                    Either::Right(_) => {
                        let text = format!("no turn for a log read through a filter within {} s", NODE_CUTOFF_S);
                        return self.ordinary(FilterEnd::Failed(text));
                    },
                };
            // The route before this one can have made the route of the node not usable while this one waited.
            if !self.window.filter_route_may_run(&self.node, self.retry) {
                let text = "the filter route became not usable while the log read waited for its turn".to_owned();
                debug!("{}: {}", self.node, text);
                return self.ordinary(FilterEnd::Failed(text));
            }
            let id = match send("eth_newFilter", params.clone()).await {
                FilterAnswer::Result(result) => match filter_id(&result) {
                    Some(id) if id.len() - 2 >= FILTER_ID_MIN_HEX_DIGITS => id,
                    Some(id) => {
                        // Neither read nor uninstalled: on another backend the id can name another client's filter.
                        let text = format!(
                            "eth_newFilter answered the filter id {id}, shorter than {FILTER_ID_MIN_HEX_DIGITS} hex \
                             digits"
                        );
                        return self.not_usable(FilterEnd::Failed(text));
                    },
                    None => {
                        return self.not_usable(FilterEnd::Failed("eth_newFilter answered no filter id".to_owned()))
                    },
                },
                FilterAnswer::Error { code, message } => {
                    return self.error_answer("eth_newFilter", code, message, asked.covered());
                },
                FilterAnswer::NoAnswer(text) => {
                    return self.ordinary(FilterEnd::Failed(format!("eth_newFilter: {text}")))
                },
            };
            // Sent when the route ends, in whatever way, also when it is dropped before `eth_getFilterLogs` answers.
            let _uninstall = Uninstall {
                send: send.clone(),
                id: id.clone(),
                owner: self.owner.clone(),
            };
            match send("eth_getFilterLogs", json!([id])).await {
                FilterAnswer::Result(result) => {
                    let matches = match serde_json::from_str::<Json>(&result) {
                        Ok(Json::Array(logs)) => logs.iter().all(|log| asked.matches(log)),
                        _ => false,
                    };
                    if matches {
                        self.works(result)
                    } else {
                        let text = "eth_getFilterLogs answered logs that do not match the request".to_owned();
                        self.not_usable(FilterEnd::Failed(text))
                    }
                },
                FilterAnswer::Error { code, message } => {
                    self.error_answer("eth_getFilterLogs", code, message, asked.covered())
                },
                FilterAnswer::NoAnswer(text) => self.ordinary(FilterEnd::Failed(format!("eth_getFilterLogs: {text}"))),
            }
        })
    }

    /// The route ended with the error answer `code` and `message` of `method`, a request of `covered` blocks.
    fn error_answer(&mut self, method: &'static str, code: i64, message: String, covered: u64) -> FilterEnd {
        let kind = error_kind(method, code, &message, covered);
        let quiet = !matches!(kind, ErrorKind::Ordinary);
        let end = FilterEnd::Error {
            method,
            code,
            message,
            quiet,
        };
        match kind {
            ErrorKind::NotUsable => self.not_usable(end),
            ErrorKind::OneBlockRefused => {
                self.window.forget_next_size(&self.node);
                self.not_usable(end)
            },
            ErrorKind::Ordinary | ErrorKind::SizeRefused => self.ordinary(end),
        }
    }

    /// The route ended with `end`, an answer of the kinds of items 3 and 5: it is not usable from now on.
    fn not_usable(&mut self, end: FilterEnd) -> FilterEnd {
        let why = match &end {
            FilterEnd::Error {
                method, code, message, ..
            } => format!("{method} answered error {code}: {}", without_node_suffix(message)),
            FilterEnd::Failed(text) => text.clone(),
            FilterEnd::Logs(_) => String::new(),
        };
        self.window.filter_not_usable(&self.node, &why);
        self.settled = true;
        end
    }

    /// The route ended with the logs `result`, which passed the checks of item 3: it works.
    fn works(&mut self, result: String) -> FilterEnd {
        self.window.filter_works(&self.node, self.retry);
        self.settled = true;
        FilterEnd::Logs(result)
    }

    /// The route ended with `end`, an ordinary failure: the state of the route stays as it is.
    fn ordinary(&mut self, end: FilterEnd) -> FilterEnd {
        self.window.end_filter_try(&self.node, self.retry);
        self.settled = true;
        end
    }
}

/// The uninstall of the filter `id`, sent when this is dropped (item 2).
struct Uninstall {
    send: FilterSend,
    id: String,
    owner: Option<BackgroundOwner>,
}

impl Drop for Uninstall {
    fn drop(&mut self) { spawn_uninstall(&self.send, &self.id, self.owner.take()); }
}

/// Sends `eth_uninstallFilter` for the filter `id` in the background: the read does not wait for it, and its answer
/// and its failure are ignored. With an owner it is background work of the coin, which ends when the coin is
/// deactivated or the node stops; without one it runs within the bound of its exchange.
fn spawn_uninstall(send: &FilterSend, id: &str, owner: Option<BackgroundOwner>) {
    let (task, handle) = abortable(send("eth_uninstallFilter", json!([id])));
    common::executor::spawn(async move {
        let registration = match &owner {
            Some(owner) => match owner.register(&handle).await {
                Some(registration) => Some(registration),
                // The coin or the node is gone: nothing is sent.
                None => return,
            },
            None => None,
        };
        // `Err`: the coin was deactivated or the node stopped.
        task.await.ok();
        if let Some(registration) = registration {
            registration.release(&handle);
        }
    });
}

/// INFO: the route of `node` works for the first time in the session (item 8).
fn first_works_line(node: &str) -> String {
    format!("{node} refuses eth_getLogs and serves its log reads through a filter (eth_newFilter, eth_getFilterLogs)")
}

/// INFO: the route of `node` works again after it was not usable.
fn works_again_line(node: &str) -> String { format!("{node} serves log reads through a filter again") }

/// INFO: the route of `node` became not usable; DEBUG when it was not usable already.
fn not_usable_line(node: &str, why: &str) -> String {
    format!(
        "{node} cannot serve log reads through a filter; the filter is tried again after {} minutes: {why}",
        REFUSED_RETRY_S / 60
    )
}

impl LogsWindow {
    fn with_filter_states<R>(&self, f: impl FnOnce(&mut HashMap<String, FilterLogState>) -> R) -> R {
        let mut states = self.0.filter_states.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut states)
    }

    /// The route of the next log request of `node`, when the request is to go over it (CRD ch.17, status note of
    /// 2026-12-21 after R17.8.2, item 6): while the route is unknown or works; and when it has been not usable for
    /// [`REFUSED_RETRY_S`] and no other read is trying it, as the try of this read. `None` while the route is not
    /// usable. `owner` is where the route's uninstall is registered. The caller asks only for a refused node.
    pub(crate) fn begin_filter_route(&self, node: &str, owner: Option<BackgroundOwner>) -> Option<FilterRoute> {
        let now = self.skip_clock_s();
        let retry = self.with_filter_states(|states| {
            let state = states.entry(node.to_owned()).or_default();
            match state.not_usable_since {
                None => Some(None),
                Some(since) if !state.trying && now.saturating_sub(since) >= REFUSED_RETRY_S => {
                    state.trying = true;
                    Some(Some(since))
                },
                Some(_) => None,
            }
        })?;
        Some(FilterRoute {
            window: self.clone(),
            node: node.to_owned(),
            retry,
            settled: false,
            owner,
        })
    }

    /// The state of the filter route of `node` (item 6).
    pub(crate) fn filter_logs(&self, node: &str) -> FilterLogs {
        self.with_filter_states(|states| match states.get(node) {
            Some(FilterLogState {
                not_usable_since: Some(since),
                ..
            }) => FilterLogs::NotUsable { since: *since },
            Some(FilterLogState { works: true, .. }) => FilterLogs::Works,
            _ => FilterLogs::Unknown,
        })
    }

    /// Whether a route of `node` whose turn has come may send its requests (item 7): the route of the node is usable,
    /// or `retry` names the time since which it is not, so the route is still its try.
    fn filter_route_may_run(&self, node: &str, retry: Option<u64>) -> bool {
        self.with_filter_states(|states| {
            let not_usable_since = states.get(node).and_then(|state| state.not_usable_since);
            not_usable_since.is_none() || not_usable_since == retry
        })
    }

    /// The slot of the filter route of `node` (item 7).
    fn filter_slot(&self, node: &str) -> Arc<AsyncMutex<()>> {
        let mut slots = self.0.filter_slots.lock().unwrap_or_else(PoisonError::into_inner);
        slots.entry(node.to_owned()).or_default().clone()
    }

    /// An answer of the route of `node` passed the checks. While the route is not usable only its try, the one that
    /// `retry` names, makes it work again (item 6).
    fn filter_works(&self, node: &str, retry: Option<u64>) {
        let line = self.with_filter_states(|states| {
            let state = states.entry(node.to_owned()).or_default();
            if state.not_usable_since.is_some() && state.not_usable_since != retry {
                return None;
            }
            let again = state.not_usable_since.take().is_some();
            state.works = true;
            state.trying = false;
            let first = !std::mem::replace(&mut state.told_works, true);
            if again {
                Some(works_again_line(node))
            } else {
                first.then(|| first_works_line(node))
            }
        });
        if let Some(line) = line {
            info!("{}", line);
        }
    }

    /// The route of `node` got an answer of the kinds of items 3 and 5, `why`: it is not usable from now on, for
    /// another hour when it was not usable already.
    fn filter_not_usable(&self, node: &str, why: &str) {
        let now = self.skip_clock_s();
        let became = self.with_filter_states(|states| {
            let state = states.entry(node.to_owned()).or_default();
            let was = state.not_usable_since.replace(now).is_some();
            state.works = false;
            state.trying = false;
            !was
        });
        if became {
            info!("{}", not_usable_line(node, why));
        } else {
            debug!("{}", not_usable_line(node, why));
        }
    }

    /// Ends the try `retry` of the route of `node`; the route stays not usable, and the next read tries it again. A
    /// route that is no try, or a try from before the route became not usable again, ends no try.
    fn end_filter_try(&self, node: &str, retry: Option<u64>) {
        let Some(since) = retry else { return };
        self.with_filter_states(|states| {
            if let Some(state) = states.get_mut(node) {
                if state.not_usable_since == Some(since) {
                    state.trying = false;
                }
            }
        });
    }

    /// Sets the state of the route of `node` (tests).
    #[cfg(test)]
    pub(crate) fn set_filter_logs_for_test(&self, node: &str, filter_logs: FilterLogs) {
        self.with_filter_states(|states| {
            let state = states.entry(node.to_owned()).or_default();
            state.works = filter_logs == FilterLogs::Works;
            state.not_usable_since = match filter_logs {
                FilterLogs::NotUsable { since } => Some(since),
                _ => None,
            };
        });
    }

    /// Whether the slot of the route of `node` is taken (tests).
    #[cfg(test)]
    pub(crate) fn filter_slot_taken(&self, node: &str) -> bool { self.filter_slot(node).try_lock().is_none() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked() -> AskedLogs {
        AskedLogs::of(&json!([{
            "fromBlock": "0x64",
            "toBlock": "0xc8",
            "address": ["0xAbCd000000000000000000000000000000000001"],
            "topics": [["0xAA", "0xbb"], null, "0xCc"],
        }]))
        .unwrap()
    }

    fn log() -> Json {
        json!({
            "address": "0xabcd000000000000000000000000000000000001",
            "topics": ["0xaa", "0x01", "0xcc"],
            "blockNumber": "0x64",
            "removed": false,
        })
    }

    /// CRD ch.17 T17.8.27, the checks of item 3 one by one.
    #[test]
    fn t17_8_27_a_log_matches_its_request_only_when_every_check_passes() {
        let asked = asked();
        assert!(asked.matches(&log()));
        // Hex is compared case aside; a position the request leaves null matches anything; a position with a list
        // matches any of its values.
        let mut other_case = log();
        other_case["address"] = json!("0xABCD000000000000000000000000000000000001");
        other_case["topics"] = json!(["0xBB", "0xffff", "0xCC"]);
        assert!(asked.matches(&other_case));
        // The last block of the range.
        let mut last = log();
        last["blockNumber"] = json!("0xc8");
        assert!(asked.matches(&last));
        // `removed` false or absent.
        let mut absent = log();
        absent.as_object_mut().unwrap().remove("removed");
        assert!(asked.matches(&absent));

        let mut wrong: Vec<Json> = Vec::new();
        let mut change = |f: &dyn Fn(&mut Json)| {
            let mut log = log();
            f(&mut log);
            wrong.push(log);
        };
        change(&|log| log["address"] = json!("0xabcd000000000000000000000000000000000002"));
        change(&|log| log["topics"][0] = json!("0xdd"));
        change(&|log| log["topics"] = json!(["0xaa", "0x01"]));
        change(&|log| log["blockNumber"] = json!("0x63"));
        change(&|log| log["blockNumber"] = json!("0xc9"));
        change(&|log| log["removed"] = json!(true));
        change(&|log| {
            log.as_object_mut().unwrap().remove("blockNumber");
        });
        change(&|log| log["blockNumber"] = Json::Null);
        for log in wrong {
            assert!(!asked.matches(&log), "a log that does not match was taken: {log}");
        }
    }

    /// CRD ch.17 T17.8.27: the id of a filter is used only with at least 16 hex digits.
    #[test]
    fn t17_8_27_a_filter_id_is_a_hex_text() {
        assert_eq!(filter_id("\"0x1\""), Some("0x1".to_owned()));
        assert_eq!(
            filter_id("\"0x0123456789abcdef\""),
            Some("0x0123456789abcdef".to_owned())
        );
        assert_eq!(filter_id("\"0x\""), None);
        assert_eq!(filter_id("\"0xzz\""), None);
        assert_eq!(filter_id("1"), None);
        assert_eq!(filter_id("null"), None);
    }

    /// CRD ch.17 T17.8.27: a route that gets the id `0x1` sends neither `eth_getFilterLogs` nor
    /// `eth_uninstallFilter`; one that gets a long id sends both. The route calls `send` for the uninstall before it
    /// ends, so nothing is waited for.
    #[test]
    fn t17_8_27_a_short_filter_id_is_neither_read_nor_uninstalled() {
        for (id, expected) in [
            ("0x1", vec!["eth_newFilter"]),
            ("0x0123456789abcdef", vec![
                "eth_newFilter",
                "eth_getFilterLogs",
                "eth_uninstallFilter",
            ]),
        ] {
            let window = LogsWindow::default();
            let sent: Arc<Mutex<Vec<&'static str>>> = Arc::default();
            let into = sent.clone();
            let send: FilterSend = Arc::new(move |method, _| {
                into.lock().unwrap().push(method);
                let result = match method {
                    "eth_newFilter" => json!(id),
                    "eth_getFilterLogs" => json!([]),
                    _ => json!(true),
                };
                Box::pin(futures::future::ready(FilterAnswer::Result(result.to_string())))
            });
            let route = window.begin_filter_route("node", None).unwrap();
            let params = json!([{ "fromBlock": "0x1", "toBlock": "0x2" }]);
            common::block_on(route.run(params, send, 1_000.));
            assert_eq!(*sent.lock().unwrap(), expected, "{id}");
        }
    }

    /// CRD ch.17, status note of 2026-12-21 after R17.8.2, item 3: an answer of `eth_newFilter` that is no hex text, and
    /// an answer of `eth_getFilterLogs` that is no list, make the route not usable.
    #[test]
    fn t17_8_27_an_answer_of_another_form_makes_the_route_not_usable() {
        let id = json!("0x0123456789abcdef");
        for (new_filter, logs) in [
            (json!(7), json!([])),
            (json!("filter-0123456789abcdef"), json!([])),
            (id.clone(), Json::Null),
            (id, json!({ "logs": [] })),
        ] {
            let window = LogsWindow::default();
            let what = format!("{new_filter} {logs}");
            let send: FilterSend = Arc::new(move |method, _| {
                let result = match method {
                    "eth_newFilter" => new_filter.clone(),
                    "eth_getFilterLogs" => logs.clone(),
                    _ => json!(true),
                };
                Box::pin(futures::future::ready(FilterAnswer::Result(result.to_string())))
            });
            let route = window.begin_filter_route("node", None).unwrap();
            let params = json!([{ "fromBlock": "0x1", "toBlock": "0x2" }]);
            let end = common::block_on(route.run(params, send, 1_000.));
            assert!(matches!(end, FilterEnd::Failed(_)), "{what}");
            assert!(
                matches!(window.filter_logs("node"), FilterLogs::NotUsable { .. }),
                "{what}"
            );
        }
    }

    /// CRD ch.17 T17.8.29, last row, for the try of a route after its hour: a try that waited for the slot still goes
    /// ahead; when the hour of the route was started again meanwhile, it sends nothing, leaves the new hour as it is,
    /// and does not end the try of another read.
    #[test]
    fn t17_8_29_a_try_that_waited_goes_ahead_unless_the_hour_was_started_again() {
        for started_again in [false, true] {
            let window = LogsWindow::default();
            window.set_request_cutoff(|| Box::pin(futures::future::pending()));
            window.filter_not_usable("node", "the filter is lost");
            window.advance_skip_clock(REFUSED_RETRY_S);
            let sent: Arc<Mutex<Vec<&'static str>>> = Arc::default();
            let into = sent.clone();
            let send: FilterSend = Arc::new(move |method, _| {
                into.lock().unwrap().push(method);
                let result = match method {
                    "eth_newFilter" => json!("0x0123456789abcdef"),
                    "eth_getFilterLogs" => json!([]),
                    _ => json!(true),
                };
                Box::pin(futures::future::ready(FilterAnswer::Result(result.to_string())))
            });
            let turn = common::block_on(window.filter_slot("node").lock_owned());
            let route = window.begin_filter_route("node", None).expect("the try");
            let mut run = route.run(json!([{ "fromBlock": "0x1", "toBlock": "0x2" }]), send, 1_000.);
            common::block_on(futures::future::poll_fn(|cx| {
                assert!(run.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            }));
            if !started_again {
                drop(turn);
                assert!(matches!(common::block_on(run), FilterEnd::Logs(_)));
                assert_eq!(sent.lock().unwrap()[..2], ["eth_newFilter", "eth_getFilterLogs"]);
                assert_eq!(window.filter_logs("node"), FilterLogs::Works);
                continue;
            }
            window.filter_not_usable("node", "the filter is lost again");
            let not_usable = window.filter_logs("node");
            window.advance_skip_clock(REFUSED_RETRY_S);
            let other = window
                .begin_filter_route("node", None)
                .expect("the try of another read");
            drop(turn);
            assert!(matches!(common::block_on(run), FilterEnd::Failed(_)));
            assert!(
                sent.lock().unwrap().is_empty(),
                "a request of a route that is not usable"
            );
            assert_eq!(window.filter_logs("node"), not_usable, "the hour was started again");
            assert!(
                window.begin_filter_route("node", None).is_none(),
                "the try of the other read was ended"
            );
            drop(other);
            assert!(window.begin_filter_route("node", None).is_some());
        }
    }

    /// CRD ch.17 T17.8.28: the sorting of an error answer of the route (item 5).
    #[test]
    fn t17_8_28_an_error_answer_of_the_route_is_sorted_in_the_order_of_the_note() {
        let kind = |method, code, message: &str, covered| match error_kind(method, code, message, covered) {
            ErrorKind::Ordinary => "ordinary",
            ErrorKind::SizeRefused => "size",
            ErrorKind::OneBlockRefused => "one block",
            ErrorKind::NotUsable => "not usable",
        };
        for method in ["eth_newFilter", "eth_getFilterLogs"] {
            assert_eq!(
                kind(method, -32000, "missing trie node 0x12 for the block range", 1),
                "ordinary"
            );
            assert_eq!(kind(method, -32005, "request rate exceeded", 1), "ordinary");
            assert_eq!(kind(method, -32005, "limit exceeded", 100), "size");
            assert_eq!(kind(method, -32005, "limit exceeded", 1), "one block");
            assert_eq!(kind(method, -32601, "Method not found", 100), "not usable");
            assert_eq!(kind(method, -32000, "Filter not found", 100), "not usable");
        }
        assert_eq!(kind("eth_newFilter", -32000, "internal error", 100), "not usable");
        assert_eq!(kind("eth_getFilterLogs", -32000, "internal error", 100), "ordinary");
        assert_eq!(
            kind(
                "eth_getFilterLogs",
                -32000,
                "the method eth_getFilterLogs is not available",
                100
            ),
            "not usable"
        );
    }
}
