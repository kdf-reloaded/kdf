//! The Electrum connection pool of a coin (CRD ch.38 R38.6.4b-R38.6.4l).
//!
//! The servers listed at activation form the pool for the coin's lifetime. The pool keeps a *maintained
//! set* of connections between a floor and a ceiling, prefers the servers ranked first (the order
//! drawn once at activation, or the listed order, see [`ServerOrder`]), puts a server that fails on hold for a
//! growing time by the rules every coin family shares ([`crate::node_health`], CRD ch.64), routes every request
//! through the maintained set in priority order, retries over every server of the pool when the maintained set
//! fails, and derives the time each attempt may take from the call's overall budget (R38.6.4j).
//!
//! With `electrum_server_order` set to `mixed` or `measured` the rank is not drawn once but follows what the
//! pool measures (R38.6.4l): the activation probe sends one header request per server, maintained
//! connections time their requests, and a connection that falls behind or turns slow is replaced in its rank
//! by a candidate measured in a re-measure round. The decisions are pure functions in `electrum_measure.rs`.
//!
//! Every duration is held in [`ElectrumPoolTimings`]; production uses [`ElectrumPoolTimings::default`],
//! tests build the pool with millisecond values.
//!
//! Lock order: a server's state ([`SlotState`]) first, then the health record, which has a lock of its own and calls
//! nothing while it holds it. The states of two servers are never locked at the same time.

use super::electrum_chain_view::{base_of, ChainView, TipPlan};
use super::electrum_measure::{agreed_tip, block_interval_from_conf, common_height, eligible_servers,
                              first_reports_above, header_differences, is_beyond_tolerance, is_far_ahead, is_slow,
                              lag, lead, near_sessions, next_round_at, note_first_reports, out_of_date_states,
                              pick_replacement, rank_after_round, rank_with_replacement, remeasure_gap,
                              round_agreed_tip, same_block, shuffle, signed_lag, stale_limit, stuck_period,
                              tolerance_blocks, Draw, Measurement, Measuring, OutOfDate, PoorReason, RoundServer,
                              ServerQuality, BASE_HEADER_LEN, NEAR_FACTOR_DEFAULT, NEAR_OFFSET_DEFAULT_MS};
use super::electrum_rpc_client::{open_session, server_spec, CertRefusal, HeaderNotified, HeaderSource, OpenFailure,
                                 QuietStart, ServerSpec, Session, SessionEnded, TlsNotice};
use super::*;
use crate::node_health::{FailureOutcome, FailureReason, HoldReason, NodeFailure, NodeHealth, NodeHealthBook,
                         NodeHoldSettings, NodeState};
use crate::swap_evidence::READY_WINDOW_SECS;
use common::log::{debug, warn};
use futures::channel::mpsc as futures_mpsc;
use futures::future::{join_all, select as select_future, BoxFuture, Either as EitherFuture};
use futures::stream::FuturesUnordered;
use mm2_core::mm_ctx::MmArc;
use rand::seq::SliceRandom;
use rand::Rng;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::{Mutex as StdMutex, RwLock, Weak};

/// Every duration the pool uses (CRD ch.38 R38.6.4c, R38.6.4d, R38.6.4e, R38.6.4j).
#[derive(Clone, Debug)]
pub struct ElectrumPoolTimings {
    /// Bound on establishing a connection (resolving, connecting, TLS, version negotiation) when the
    /// server sets no `timeout_sec` (R38.6.4e item 1).
    pub establishment: Duration,
    /// Bound on a request over an established connection (R38.6.4e item 2).
    pub request: Duration,
    /// A connection silent for this long is closed (R38.6.4e item 3).
    pub idle_cutoff: Duration,
    /// How often `server.ping` goes over the maintained connections (R38.6.4e item 4).
    pub ping_interval: Duration,
    /// The regular cadence of maintenance passes (R38.6.4c item 1).
    pub maintenance_interval: Duration,
    /// The pause before a pass that ended below the floor is repeated (R38.6.4c item 4).
    pub short_repass: Duration,
    /// The lengths of the holds of a server that failed (CRD ch.64 R64.4, R64.5; status note of 2026-12-15 before
    /// R38.6.4g, items (a) and (c)).
    pub holds: NodeHoldSettings,
    /// The default overall budget *B* of a call (R38.6.4j item 1).
    pub call_budget: Duration,
    /// The part of *B* no round may use up (R38.6.4j item 2).
    pub budget_reserve: Duration,
    /// The smallest budget of a round (R38.6.4j item 2).
    pub round_floor: Duration,
    /// The longest time a round of the activation probe lasts (CRD ch.64 R64.8 item 2). An attempt that is still running
    /// then goes on.
    pub probe_round: Duration,
    /// The time between the end of a round of the activation probe and the start of the next one.
    pub probe_pause: Duration,
    /// The shortest time between the starts of two re-measure rounds of a coin (R38.6.4l items 3 and 7).
    pub remeasure_limit: Duration,
    /// The longest the least time between two re-measure rounds grows to after rounds without a replacement
    /// (R38.6.4o item 8).
    pub remeasure_cap: Duration,
    /// How long the build waits, after its first connection, for the other servers' heights and the comparisons
    /// before it judges whether the servers agree about the chain (R38.6.4o item 12, D38.6.4o.10).
    pub activation_window: Duration,
    /// How long, counted from the first judgment of the activation, a server that is only far ahead may stay far
    /// ahead before the activation fails (R38.6.4o item 12, status note of 2026-12-02).
    pub activation_recheck: Duration,
    /// The least time between two comparisons of the same two servers (R38.6.4o item 12).
    pub compare_limit: Duration,
    /// The floor of the confirmation period: after activation a disagreement about the chain must last this long, or
    /// two block times when that is longer, before the coin enters the disagreement state (R38.6.4o item 12,
    /// D38.6.4o.15).
    pub confirm_floor: Duration,
    /// How long a poor connection stays poor-demoted after its last trigger (R38.6.4l item 7).
    pub poor_demotion: Duration,
    /// The least time without a header notification that makes a lone connection stale (R38.6.4l item 6).
    pub stale_floor: Duration,
    /// The least time another connection's higher height may stand unreached before a connection among several is
    /// stuck (R38.6.4o item 4).
    pub stuck_floor: Duration,
    /// The floor of the latency limit of an eligible server (R38.6.4l item 4).
    pub latency_floor: Duration,
    /// The latency below which a smoothed latency is never slow (R38.6.4l item 6, P2).
    pub slow_floor: Duration,
    /// How long a behind or ahead state must last before its WARN line is logged (R38.6.4o item 9). The state
    /// itself is instant; only the line waits.
    pub out_of_date_warn_delay: Duration,
    /// The retry gap after the first failure of a row: a maintenance pass does not connect the server before it has
    /// lapsed. Each further failure of the row doubles it (status note of 2026-12-12 before R38.6.4g, item (c)).
    pub retry_gap_base: Duration,
    /// The longest retry gap.
    pub retry_gap_cap: Duration,
    /// A connection that has been open this long starts the server's count of failures in a row over when it ends
    /// (status note of 2026-12-12, item (a)); the lines of a connection opened by a quiet attempt are written at DEBUG
    /// until it has been open this long (item (f)).
    pub settled_after: Duration,
    /// The least time between the first two WARN lines saying that a server keeps failing (item (f)); each further
    /// line of the row doubles it.
    pub keeps_failing_warn_gap: Duration,
    /// The longest time between two such lines.
    pub keeps_failing_warn_cap: Duration,
    /// How often a confirmation wait also asks the agreed check of CRD ch.51 R100 while it runs, the first time when
    /// the wait has run this long (R38.6.4o item 6, status note of 2026-12-14, case (iv)).
    pub wait_agreed_check: Duration,
}

/// The most rounds the activation probe makes (CRD ch.64 R64.8 item 2).
const PROBE_ROUNDS: usize = 3;

/// The least time between two WARN lines about the same server answering `server.version` with "server busy", in
/// seconds.
const BUSY_WARN_GAP_SECS: f64 = 300.;

/// The JSON-RPC error code of a server that refuses a request because the resource limit of the client's address
/// group is used up; the server closes the session after it.
const RESOURCE_REFUSAL_CODE: i64 = -101;

/// The JSON-RPC error code of a server that gives up one request that timed out on its side; the session stays open.
const SERVER_BUSY_CODE: i64 = -102;

/// The JSON-RPC error code "internal error": the handler of the request failed on the server's side (for example
/// while an index is not available or the connection to the daemon was lost); the session stays open.
const INTERNAL_ERROR_CODE: i64 = -32603;

/// The JSON-RPC error code of a server that rejects the protocol versions offered.
const VERSION_REJECTED_CODE: i64 = 1;

/// The failure reason of a server that refused a request for its resource limit.
const RESOURCE_LIMIT_REASON: &str = "refused for its resource limit";

/// The failure reason of a server that answered a request "server busy".
const SERVER_BUSY_REASON: &str = "answered server busy";

/// The failure reason of a server that answered a read-only request "internal error".
const INTERNAL_ERROR_REASON: &str = "answered internal error";

/// The default of [`ElectrumPoolTimings::out_of_date_warn_delay`], in seconds.
const OUT_OF_DATE_WARN_DELAY_SECS: f64 = 5.0;

/// The default of [`ElectrumPoolTimings::wait_agreed_check`]: the agreed check is asked every 5 minutes during a
/// confirmation wait (CRD ch.38 R38.6.4o item 6, status note of 2026-12-14, case (iv)).
pub(crate) const WAIT_AGREED_CHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);

impl Default for ElectrumPoolTimings {
    fn default() -> Self {
        ElectrumPoolTimings {
            establishment: Duration::from_secs(20),
            request: Duration::from_secs(20),
            idle_cutoff: Duration::from_secs(60),
            ping_interval: Duration::from_secs(30),
            maintenance_interval: Duration::from_secs(5 * 60),
            short_repass: Duration::from_secs(1),
            holds: NodeHoldSettings::default(),
            call_budget: Duration::from_secs(60),
            budget_reserve: Duration::from_secs(5),
            round_floor: Duration::from_secs(5),
            probe_round: Duration::from_secs(5),
            probe_pause: Duration::from_secs(2),
            remeasure_limit: Duration::from_secs(5 * 60),
            remeasure_cap: Duration::from_secs(60 * 60),
            activation_window: Duration::from_secs(5),
            activation_recheck: Duration::from_secs(30),
            compare_limit: Duration::from_secs(5 * 60),
            confirm_floor: Duration::from_secs(60),
            poor_demotion: Duration::from_secs(15 * 60),
            stale_floor: Duration::from_secs(10 * 60),
            stuck_floor: Duration::from_secs(180),
            latency_floor: Duration::from_millis(300),
            slow_floor: Duration::from_secs(1),
            out_of_date_warn_delay: Duration::from_secs_f64(OUT_OF_DATE_WARN_DELAY_SECS),
            retry_gap_base: Duration::from_secs(1),
            retry_gap_cap: Duration::from_secs(60),
            settled_after: Duration::from_secs(30),
            keeps_failing_warn_gap: Duration::from_secs(300),
            keeps_failing_warn_cap: Duration::from_secs(3600),
            wait_agreed_check: WAIT_AGREED_CHECK_INTERVAL,
        }
    }
}

/// The order in which the listed servers are ranked (CRD ch.38 R38.6.4b-R). The rank is the position in
/// that order and the only notion of priority the pool has.
#[derive(Clone, Debug, Default)]
pub enum ServerOrder {
    /// The listed order is the priority.
    #[default]
    Listed,
    /// A uniformly random order, drawn once when the servers are added.
    Random,
    /// Measured quality and chance, half and half (R38.6.4l). The servers are first put in a uniformly random
    /// order, which serves as the rank until the activation round has been measured.
    Mixed,
    /// Measured quality alone (R38.6.4l); the draw only breaks ties. The servers are first put in a uniformly
    /// random order, as under `Mixed`.
    Measured,
    /// Tests: the server at rank `i` is the listed server `order[i]`.
    #[cfg(test)]
    Fixed(Vec<usize>),
}

impl ServerOrder {
    /// A uniformly random order of `items`, drawn from `rng`.
    pub(super) fn shuffle_with<T, R: rand::Rng>(mut items: Vec<T>, rng: &mut R) -> Vec<T> {
        items.shuffle(rng);
        items
    }

    /// The value of `electrum_server_order` this order is (R38.6.4o item 10).
    pub(super) fn name(&self) -> &'static str {
        match self {
            ServerOrder::Listed => "listed",
            ServerOrder::Random => "random",
            ServerOrder::Mixed => "mixed",
            ServerOrder::Measured => "measured",
            #[cfg(test)]
            ServerOrder::Fixed(_) => "fixed",
        }
    }

    /// Which measured order this is, if it is one.
    pub(super) fn measuring(&self) -> Option<Measuring> {
        match self {
            ServerOrder::Mixed => Some(Measuring::Mixed),
            ServerOrder::Measured => Some(Measuring::Measured),
            _ => None,
        }
    }

    /// Puts `items`, given in the listed order, into the pool's order.
    pub(super) fn arrange<T>(&self, items: Vec<T>) -> Vec<T> {
        match self {
            ServerOrder::Listed => items,
            ServerOrder::Random | ServerOrder::Mixed | ServerOrder::Measured => {
                ServerOrder::shuffle_with(items, &mut common::small_rng())
            },
            #[cfg(test)]
            ServerOrder::Fixed(order) => {
                assert_eq!(order.len(), items.len(), "the injected order must cover every server");
                let mut listed: Vec<Option<T>> = items.into_iter().map(Some).collect();
                order
                    .iter()
                    .map(|index| listed[*index].take().expect("the injected order repeats a server"))
                    .collect()
            },
        }
    }
}

/// The order `conf` asks for, and the warning to log when its `electrum_server_order` is not recognized.
pub(super) fn parse_server_order(conf: &Json) -> (ServerOrder, Option<String>) {
    match &conf["electrum_server_order"] {
        Json::Null => (ServerOrder::Mixed, None),
        Json::String(value) if value == "random" => (ServerOrder::Random, None),
        Json::String(value) if value == "listed" => (ServerOrder::Listed, None),
        Json::String(value) if value == "mixed" => (ServerOrder::Mixed, None),
        Json::String(value) if value == "measured" => (ServerOrder::Measured, None),
        other => {
            let shown = match other {
                Json::String(value) => value.clone(),
                other => other.to_string(),
            };
            (
                ServerOrder::Mixed,
                Some(format!(
                    "electrum_server_order \"{shown}\" is not recognized; using \"mixed\""
                )),
            )
        },
    }
}

/// CRD ch.38 R38.6.4b-R and R38.6.4l: the `MM2.json` string `electrum_server_order`. `mixed` (the default since
/// 2026-11-14, also used when the key is absent; CRD ch.38 R38.6.4b-R, R38.6.4l) and `measured` rank by what the
/// pool measures; `random` (the previous default) draws the order once at activation; `listed` keeps the listed
/// order. Any other value is taken as `mixed` and one warning is logged.
///
/// **Compatibility:** for behaviour matching GLEEC KDF, set `electrum_server_order` to `listed`.
pub(crate) fn electrum_server_order(ctx: &MmArc) -> ServerOrder {
    let (order, warning) = parse_server_order(&ctx.conf);
    if let Some(warning) = warning {
        warn!("{warning}");
    }
    order
}

/// Whether `conf` asks for read spreading, and the warning to log when its `electrum_spread_reads` is not a
/// boolean. An absent key means `true`.
pub(super) fn parse_spread_reads(conf: &Json) -> (bool, Option<String>) {
    match &conf["electrum_spread_reads"] {
        Json::Null => (true, None),
        Json::Bool(spread) => (*spread, None),
        other => (
            true,
            Some(format!(
                "electrum_spread_reads {other} is not a boolean; using true (reads are spread)"
            )),
        ),
    }
}

/// CRD ch.38 R38.6.4a item 5: the `MM2.json` boolean `electrum_spread_reads`, default `true`. With `true`, each
/// read-only query of a coin starts on the next maintained connection in turn; with `false`, every query
/// follows the priority order of R38.6.4. A value that is not a boolean is taken as `true` and one warning is
/// logged.
///
/// **Compatibility:** for behaviour matching GLEEC KDF, set `electrum_spread_reads` to `false`.
pub(crate) fn electrum_spread_reads(ctx: &MmArc) -> bool {
    let (spread, warning) = parse_spread_reads(&ctx.conf);
    if let Some(warning) = warning {
        warn!("{warning}");
    }
    spread
}

/// Whether `conf` asks for the tip checks, and the warning to log when its `electrum_tip_checks` is not a boolean. An
/// absent key and a JSON `null` mean `true`, without a warning (CRD ch.38 R38.6.4o item 11, D38.6.4o.5).
pub(super) fn parse_tip_checks(conf: &Json) -> (bool, Option<String>) {
    match &conf["electrum_tip_checks"] {
        Json::Null => (true, None),
        Json::Bool(checks) => (*checks, None),
        other => (
            true,
            Some(format!(
                "electrum_tip_checks {other} is not a boolean; using true (the tip checks are on)"
            )),
        ),
    }
}

/// CRD ch.38 R38.6.4o item 11: the `MM2.json` boolean `electrum_tip_checks`, read at coin activation, default
/// `true`. With `false`, the header request on joining is sent only under `mixed` and `measured`, no connection is
/// ever out of date (so reads, broadcasts and confirmation waits ignore the chain tips) and the warnings about
/// out-of-date servers are not logged. A value that is not a boolean is taken as `true` and one warning is logged.
///
/// **Compatibility:** for behaviour matching GLEEC KDF, set `electrum_tip_checks` to `false`, together with
/// `electrum_server_order` `listed` and `electrum_spread_reads` `false`.
pub(crate) fn electrum_tip_checks(ctx: &MmArc) -> bool {
    let (checks, warning) = parse_tip_checks(&ctx.conf);
    if let Some(warning) = warning {
        warn!("{warning}");
    }
    checks
}

/// The non-negative number `conf` holds under `key`, and the warning to log when the key holds anything else. An
/// absent key means `default`, without a warning.
fn parse_non_negative_number(conf: &Json, key: &str, default: f64) -> (f64, Option<String>) {
    match conf.get(key) {
        None => (default, None),
        Some(value) => match value.as_f64().filter(|number| value.is_number() && *number >= 0.) {
            Some(number) => (number, None),
            None => (
                default,
                Some(format!("{key} {value} is not a non-negative number; using {default}")),
            ),
        },
    }
}

/// The near factor `conf` asks for, and the warning to log when its `electrum_spread_near_factor` is not a
/// non-negative number. An absent key means [`NEAR_FACTOR_DEFAULT`], without a warning.
pub(super) fn parse_spread_near_factor(conf: &Json) -> (f64, Option<String>) {
    parse_non_negative_number(conf, "electrum_spread_near_factor", NEAR_FACTOR_DEFAULT)
}

/// The near offset in milliseconds `conf` asks for, and the warning to log when its `electrum_spread_near_offset_ms`
/// is not a non-negative number. An absent key means [`NEAR_OFFSET_DEFAULT_MS`], without a warning.
pub(super) fn parse_spread_near_offset_ms(conf: &Json) -> (f64, Option<String>) {
    parse_non_negative_number(conf, "electrum_spread_near_offset_ms", NEAR_OFFSET_DEFAULT_MS)
}

/// CRD ch.38 R38.6.4a item 8: the `MM2.json` number `electrum_spread_near_factor`, read at coin activation. A
/// read-only query takes turns only over the maintained sessions whose smoothed latency is at most this many
/// times the lowest one (or within the offset of `electrum_spread_near_offset_ms` of it); `0` makes every
/// maintained session near. A value that is not a
/// non-negative number is taken as the default and one warning is logged. Without effect when
/// `electrum_spread_reads` is `false`.
pub(crate) fn electrum_spread_near_factor(ctx: &MmArc) -> f64 {
    let (factor, warning) = parse_spread_near_factor(&ctx.conf);
    if let Some(warning) = warning {
        warn!("{warning}");
    }
    factor
}

/// CRD ch.38 R38.6.4a item 8: the `MM2.json` number `electrum_spread_near_offset_ms`, the offset *A* of item 6 in
/// milliseconds, read at coin activation next to the factor. A value that is not a non-negative number is taken
/// as the default and one warning is logged. Without effect when `electrum_spread_reads` is `false`.
pub(crate) fn electrum_spread_near_offset_ms(ctx: &MmArc) -> f64 {
    let (offset_ms, warning) = parse_spread_near_offset_ms(&ctx.conf);
    if let Some(warning) = warning {
        warn!("{warning}");
    }
    offset_ms
}

/// The block interval of a coin from its configuration (`avg_blocktime`), for P1 of the measured order
/// (CRD ch.38 R38.6.4l item 6). `None` when the coin has none or it is not a positive number.
pub(crate) fn electrum_block_interval(coin_conf: &Json) -> Option<Duration> { block_interval_from_conf(coin_conf) }

/// Whether the unspent lists and the transaction broadcasts of the coin instance described by `coin_conf` take the
/// listed order of the servers: `true` for a coin whose coins-file `protocol.type` is `QTUM` or `QRC20`, `false` for
/// every other coin (CRD ch.38 R38.6.4a, amendment of 2026-11-15, items 1 and 2). The coins-file protocol type is
/// the binding criterion; a QRC20 token's instance and its platform coin are told apart by nothing else here.
pub(crate) fn electrum_listed_order_for_spends(coin_conf: &Json) -> bool {
    matches!(coin_conf["protocol"]["type"].as_str(), Some("QTUM") | Some("QRC20"))
}

thread_local! {
    /// The budget a caller has given the calls it makes on this thread, while it polls them (see [`with_call_budget`]).
    static CALL_BUDGET: Cell<Option<Duration>> = const { Cell::new(None) };
}

/// Puts a caller's budget in force while the future it polls runs, and restores the previous one afterwards.
struct CallBudgetScope(Option<Duration>);

impl CallBudgetScope {
    fn enter(budget: Duration) -> CallBudgetScope {
        // A scope inside another one never has more than the outer one.
        let previous =
            CALL_BUDGET.with(|cell| cell.replace(Some(cell.get().map_or(budget, |outer| outer.min(budget)))));
        CallBudgetScope(previous)
    }
}

impl Drop for CallBudgetScope {
    fn drop(&mut self) { CALL_BUDGET.with(|cell| cell.set(self.0)); }
}

/// Runs `future` with the overall budget *B* of every Electrum call it makes set to `budget`, when that is shorter
/// than the pool's own (CRD ch.38 R38.6.4j item 1: a caller with a tighter deadline may pass a smaller one). The
/// pool then derives the budget of each attempt from it, so that failing over to the next server happens inside the
/// caller's own bound. The budget applies to the calls the future starts while it is polled; a call made from a
/// task the future spawns does not see it. It has no effect on a client that is not an Electrum client.
pub async fn with_call_budget<F: std::future::Future>(budget: Duration, future: F) -> F::Output {
    let mut future = Box::pin(future);
    futures::future::poll_fn(move |cx| {
        let _scope = CallBudgetScope::enter(budget);
        std::future::Future::poll(future.as_mut(), cx)
    })
    .await
}

/// The budget of a call: the caller's, when it gave a shorter one, else `default` (R38.6.4j item 1).
pub(super) fn call_budget_of_caller(default: Duration) -> Duration {
    CALL_BUDGET
        .with(|cell| cell.get())
        .map_or(default, |budget| budget.min(default))
}

/// The Electrum methods whose request is a read-only query in the sense of CRD ch.38 R38.6.4a item 1: balance,
/// unspent-list, history, header, block-count, transaction-get, fee-estimate and relay-fee requests, and, for
/// Reloaded, the three Qtum contract reads of [`ERROR_FAILOVER_METHODS`] (D38.6.4Q.2 status note, item 3). The list
/// is closed: a method that is not on it keeps the priority routing.
///
/// The block-count read of this client is the one-shot `blockchain.headers.subscribe` request (its answer is
/// the chain tip and nothing relies on the subscription it places), so that method is the block-count entry.
/// The other subscriptions (`blockchain.scripthash.subscribe`, `blockchain.contract.event.subscribe`) are not
/// on the list.
const READ_ONLY_METHODS: &[&str] = &[
    "blockchain.contract.call",
    "blockchain.contract.event.get_history",
    "blochchain.transaction.get_receipt",
    "blockchain.scripthash.get_balance",
    "blockchain.scripthash.listunspent",
    "blockchain.scripthash.get_history",
    "blockchain.block.header",
    "blockchain.block.headers",
    "blockchain.headers.subscribe",
    "blockchain.transaction.get",
    "blockchain.estimatefee",
    "blockchain.relayfee",
];

/// The decision of [`PoolShared::listing_tip_of`] over its inputs: whether the coin is in the disagreement state,
/// whether the answering server is a maintained connection that is up to date (`None`: it is not a maintained
/// connection, so it was not judged), and its tip. Only an up-to-date maintained server on a coin whose servers agree
/// gives a tip.
pub(super) fn qualifying_listing_tip(disagreement: bool, up_to_date: Option<bool>, tip: Option<u64>) -> Option<u64> {
    if disagreement {
        return None;
    }
    match up_to_date {
        Some(true) => tip,
        _ => None,
    }
}

/// The server a confirmation wait continues on when it leaves a server that is not a maintained connection (CRD ch.38
/// R38.6.4o item 6, status note of 2026-12-14, case (iii)), over `maintained`, the maintained connections in priority
/// order, each with whether it is up to date (item 4): the first up-to-date one that is not in `failed`, else the
/// first up-to-date one. `None` when none is up to date: the wait then stays on its server.
pub(super) fn first_up_to_date_wait_server(maintained: &[(String, bool)], failed: &[String]) -> Option<String> {
    let mut up_to_date = maintained.iter().filter(|(_, up_to_date)| *up_to_date);
    up_to_date
        .clone()
        .find(|(addr, _)| !failed.contains(addr))
        .or_else(|| up_to_date.next())
        .map(|(addr, _)| addr.clone())
}

/// Whether `request` is a read-only query: a single request whose method is on [`READ_ONLY_METHODS`], or a
/// non-empty batch of which every element is (R38.6.4a item 1, R38.6.3a batches).
pub(super) fn is_read_only(request: &JsonRpcRequestEnum) -> bool {
    match request {
        JsonRpcRequestEnum::Single(single) => READ_ONLY_METHODS.contains(&single.method.as_str()),
        JsonRpcRequestEnum::Batch(batch) => {
            !batch.is_empty() && batch.methods().all(|method| READ_ONLY_METHODS.contains(&method))
        },
    }
}

/// The three Qtum contract reads whose JSON-RPC error answer moves the request on to the next server instead of ending
/// it (CRD ch.38 D38.6.4Q.2 status note, item 1). The third method is spelled as the server spells it.
const ERROR_FAILOVER_METHODS: &[&str] = &[
    "blockchain.contract.call",
    CONTRACT_EVENT_HISTORY_METHOD,
    "blochchain.transaction.get_receipt",
];

/// The Qtum contract-event history read. A QRC20 token admits swaps over two hosts only when two hosts have served
/// it in this session (CRD ch.51 R100 item 4, CRD ch.38 clean-side addition of 2026-11-23).
const CONTRACT_EVENT_HISTORY_METHOD: &str = "blockchain.contract.event.get_history";

/// Whether `response` is a result answer to a single [`CONTRACT_EVENT_HISTORY_METHOD`] request: a list, which may be
/// empty. An error answer, `history too large` among them, is not.
fn served_contract_event_history(request: &JsonRpcRequestEnum, response: &JsonRpcResponseEnum) -> bool {
    let (JsonRpcRequestEnum::Single(request), JsonRpcResponseEnum::Single(response)) = (request, response) else {
        return false;
    };
    request.method == CONTRACT_EVENT_HISTORY_METHOD && response.error.is_null() && response.result.is_array()
}

/// What the pool knows about one server and the contract-event history read.
#[derive(Default)]
struct ContractHistoryState {
    /// The server answered the read with a result at least once since the client was built.
    served: bool,
    /// A probe of the server is running.
    probing: bool,
    /// When the last probe of the server ended (seconds since the epoch).
    probed_at: Option<f64>,
    /// The last probe of the server that was not cancelled ended without serving the read, and how its last try
    /// failed. Cleared when the server serves the read.
    last_probe_failure: Option<ProbeFailure>,
    /// The last failed series of probes ended with an error answer to every try: the server answered, and does not
    /// have the method. Such a server is probed again only after the long gap. Cleared when the server serves the
    /// read and when a later series fails otherwise.
    last_probe_refused: bool,
}

/// How the last try of a failed series of probes failed, told by the typed outcome of the try.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProbeFailure {
    /// The server answered with a JSON-RPC error.
    ErrorAnswer,
    /// Every try of the series was answered with a JSON-RPC error.
    EveryErrorAnswer,
    /// The bound of the try ran out.
    NoAnswerInTime,
    /// The connection failed (a transport error).
    ConnectionFailed,
    /// The answer could not be read, or the request could not be made.
    Unreadable,
    /// The server refused the try for its resource limit, or is on hold after such a refusal.
    ResourceLimit,
}

impl ProbeFailure {
    /// The words that name the kind in the refusal texts and in the INFO line of the probes.
    pub(crate) const fn phrase(self) -> &'static str {
        match self {
            ProbeFailure::ErrorAnswer => "answered with an error",
            ProbeFailure::EveryErrorAnswer => "answered every request with an error",
            ProbeFailure::NoAnswerInTime => "no answer in time",
            ProbeFailure::ConnectionFailed => "connection failed",
            ProbeFailure::Unreadable => "answer could not be read",
            ProbeFailure::ResourceLimit => RESOURCE_LIMIT_REASON,
        }
    }
}

/// How the probe of one server ended, as [`ElectrumPool::end_contract_history_probe`] records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProbeEnd {
    /// The probe got the history (recorded where every answer of the read is) or was cancelled: the record of the
    /// last probe stays as it is.
    Unmarked,
    /// The series ended without serving the read, and not every try was answered with an error; the kind is that of
    /// its last try.
    Failed(ProbeFailure),
    /// The series ended without serving the read, and every try was answered with a JSON-RPC error.
    Refused,
}

/// The lists of [`ElectrumPool::contract_history_servers`] as one INFO line last showed them.
/// The failed servers come with the kind of the failure of their last try.
pub(crate) type ContractHistoryLists = (Vec<String>, Vec<(String, ProbeFailure)>, Vec<String>);

/// The code of a JSON-RPC error value: the integer `code` of an object, `None` for every other value.
fn error_code(error: &Json) -> Option<i64> { error.as_object()?.get("code")?.as_i64() }

/// Whether `error` is a resource refusal: an error object whose `code` is exactly -101.
pub(crate) fn is_resource_refusal(error: &Json) -> bool { error_code(error) == Some(RESOURCE_REFUSAL_CODE) }

/// Whether `error` is a busy answer: an error object whose `code` is exactly -102.
fn is_busy_answer(error: &Json) -> bool { error_code(error) == Some(SERVER_BUSY_CODE) }

/// Whether any answer in `response` (every element of a batch answer) has an error that `test` accepts.
fn any_error(response: &JsonRpcResponseEnum, test: fn(&Json) -> bool) -> bool {
    match response {
        JsonRpcResponseEnum::Single(single) => test(&single.error),
        JsonRpcResponseEnum::Batch(batch) => batch.iter().any(|single| test(&single.error)),
    }
}

/// Whether `error` is an "internal error" answer: an error object whose `code` is exactly -32603.
fn is_internal_error_answer(error: &Json) -> bool { error_code(error) == Some(INTERNAL_ERROR_CODE) }

/// How a server's answer moves a request on to the next server (CRD ch.38 R38.6.4f item 1).
struct MovesOn {
    /// The failure reason of the server in the error of the request.
    failure: String,
    /// Whether the server counts as having answered with an error answer (the contract reads), as opposed to a
    /// server that could not serve the request.
    error_answer: bool,
}

/// The failure of a server that answered `request` with a JSON-RPC error, when that answer moves the request on:
/// - a resource refusal (code -101) in any answer, for every request, single or batch (R38.6.4f item 1);
/// - a busy answer (code -102) in any answer, when `request` is read-only (a broadcast that timed out on the server may
///   have gone through, so for any other request the answer stays the answer);
/// - for a single request of [`ERROR_FAILOVER_METHODS`], any error answer but `history too large` (the message with
///   the code 1 or with the code 10001, see [`crate::utxo::utxo_common::is_history_too_large`]), which is final
///   (D38.6.4Q.2 status note, items 1 and 2). An "internal error" answer (code -32603) to such a request is one of
///   these error answers and is counted as one, not by the next rule;
/// - an "internal error" answer (code -32603) in any answer, when `request` is read-only and not such a single
///   request: the handler failed on the server's side and another server may serve the read. For any other request
///   (a broadcast) the answer stays the answer.
///
/// `None` for everything else: a result, an answer that cannot be read (the pool does not judge shapes), and every
/// other request, whose error answer ends the request as before (R38.6.4f item 1).
fn error_answer_failure(request: &JsonRpcRequestEnum, response: &JsonRpcResponseEnum) -> Option<MovesOn> {
    if any_error(response, is_resource_refusal) {
        return Some(MovesOn {
            failure: RESOURCE_LIMIT_REASON.to_owned(),
            error_answer: false,
        });
    }
    let read_only = is_read_only(request);
    if read_only && any_error(response, is_busy_answer) {
        return Some(MovesOn {
            failure: SERVER_BUSY_REASON.to_owned(),
            error_answer: false,
        });
    }
    if let JsonRpcRequestEnum::Single(single) = request {
        if ERROR_FAILOVER_METHODS.contains(&single.method.as_str()) {
            // The handling these reads had before the "internal error" rule, whatever the code of the error.
            let JsonRpcResponseEnum::Single(response) = response else {
                return None;
            };
            if response.error.is_null() || crate::utxo::utxo_common::is_history_too_large(&response.error) {
                return None;
            }
            return Some(MovesOn {
                failure: format!("the server answered with an error: {}", response.error),
                error_answer: true,
            });
        }
    }
    if read_only && any_error(response, is_internal_error_answer) {
        return Some(MovesOn {
            failure: INTERNAL_ERROR_REASON.to_owned(),
            error_answer: false,
        });
    }
    None
}

/// The Electrum method of an unspent-list request (R38.6.4a item 1 and its amendment of 2026-11-15).
const LIST_UNSPENT_METHOD: &str = "blockchain.scripthash.listunspent";

/// Whether `request` is an unspent-list request or an R38.6.3a batch that carries one.
fn carries_unspent_list(request: &JsonRpcRequestEnum) -> bool {
    match request {
        JsonRpcRequestEnum::Single(single) => single.method == LIST_UNSPENT_METHOD,
        JsonRpcRequestEnum::Batch(batch) => batch.methods().any(|method| method == LIST_UNSPENT_METHOD),
    }
}

/// The Electrum method of a transaction broadcast (R38.6.4a item 2, R38.6.4o item 5).
const BROADCAST_METHOD: &str = "blockchain.transaction.broadcast";

/// Whether `request` is a transaction broadcast.
fn is_broadcast(request: &JsonRpcRequestEnum) -> bool {
    matches!(request, JsonRpcRequestEnum::Single(single) if single.method == BROADCAST_METHOD)
}

/// How a coin's pool is set up (CRD ch.38 R38.6.4b).
#[derive(Clone, Debug)]
pub struct ElectrumPoolOptions {
    /// The floor of the maintained set; at least 1.
    pub min_connected: usize,
    /// The ceiling of the maintained set; the number of listed servers when unset.
    pub max_connected: Option<usize>,
    /// The client name offered in `server.version`. `None` skips the version negotiation.
    pub client_name: Option<String>,
    pub timings: ElectrumPoolTimings,
    /// How [`ElectrumClientImpl::add_servers`] ranks the listed servers.
    pub order: ServerOrder,
    /// Whether read-only queries start on the maintained connections in turn (R38.6.4a); `false` keeps the
    /// priority order for every query.
    pub spread_reads: bool,
    /// Whether an unspent-list request (`blockchain.scripthash.listunspent`, alone or in a batch) and a transaction
    /// broadcast (`blockchain.transaction.broadcast`) take the listed order of the servers. `true` for the QTUM
    /// family (a coin whose coins-file `protocol.type` is `QTUM` or `QRC20`), `false` by default: such a request
    /// then tries the up-to-date maintained sessions first and the out-of-date ones after them (R38.6.4o item 5),
    /// each group in the order of the activation request's server list (R38.6.4b item 1), whatever `order` says,
    /// and does not advance the turn counter of the spreading (CRD ch.38 R38.6.4a, amendment of 2026-11-15, items 1
    /// and 2). Every other request keeps its routing. The unspent list stays a read for R38.6.4o item 5.
    pub listed_order_for_spends: bool,
    /// The near factor of R38.6.4a item 8; `0` makes every maintained session near.
    pub near_factor: f64,
    /// The near offset *A* of R38.6.4a item 6, in milliseconds.
    pub near_offset_ms: f64,
    /// The coin's block interval, from its `avg_blocktime` (R38.6.4l item 6); `None` when it has none. The coin's
    /// tolerance (R38.6.4o item 1) is derived from it once, when the pool is built.
    pub block_interval: Option<Duration>,
    /// Whether the chain tips of the maintained connections are checked (R38.6.4o item 11): the header request on
    /// joining under every order, the out-of-date state of a connection and what follows from it.
    pub tip_checks: bool,
}

impl Default for ElectrumPoolOptions {
    fn default() -> Self {
        ElectrumPoolOptions {
            min_connected: 1,
            max_connected: None,
            client_name: None,
            timings: ElectrumPoolTimings::default(),
            order: ServerOrder::default(),
            spread_reads: true,
            listed_order_for_spends: false,
            near_factor: NEAR_FACTOR_DEFAULT,
            near_offset_ms: NEAR_OFFSET_DEFAULT_MS,
            block_interval: None,
            tip_checks: true,
        }
    }
}

/// The budget of one round of attempts (CRD ch.38 R38.6.4j item 2): the smaller of the per-attempt
/// bound `attempt_cap` (establishment plus request) and an equal share of what remains of the call's
/// budget after the reserve, for each of the `rounds_left` rounds still to make, never below the floor.
pub(crate) fn round_budget(
    remaining: Duration,
    rounds_left: usize,
    attempt_cap: Duration,
    timings: &ElectrumPoolTimings,
) -> Duration {
    let rounds = rounds_left.max(1) as u32;
    let share = remaining.saturating_sub(timings.budget_reserve) / rounds;
    share.min(attempt_cap).max(timings.round_floor)
}

/// How many rounds `servers` servers take with `width` attempts in flight at a time, rounded up: the count of rounds
/// R38.6.4j items 2 and 4 divide the remaining budget by.
fn rounds_of(servers: usize, width: usize) -> usize { (servers + width - 1) / width }

fn secs_left(deadline: f64) -> Duration {
    let left = deadline - now_float();
    if left > 0. {
        Duration::from_secs_f64(left)
    } else {
        Duration::ZERO
    }
}

/// What wakes the maintenance loop besides its timer.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Wake {
    /// Run a maintenance pass at once.
    Pass,
    /// Place the script-hash subscriptions again (R38.6.4h); no pass is needed for that.
    Resubscribe,
    /// Run the comparisons that are due (R38.6.4o item 12).
    Compare,
}

/// Who asks for a connection. It decides what a left-out server answers (status note of 2026-12-15 before R38.6.4g, item
/// (d)) and which failures are one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ConnectFor {
    /// A maintenance pass: the only one that connects a left-out server, when its hold has ended.
    Pass,
    /// A request, a readiness probe, a measurement or a history probe: never connects a left-out server.
    Call,
    /// The activation probe that began at this time (seconds since the epoch): it asks every server, and every failure of
    /// a server in the whole wait is one failure of its row (CRD ch.64 R64.8 items 2 and 4).
    Activation(f64),
}

/// Why an attempt to establish a connection failed (CRD ch.38 R38.6.4d item 1).
#[derive(Debug)]
enum EstablishError {
    /// A failure of the server, tried again later.
    Failed(FailureReason, String),
    /// The server rejects the protocol versions offered, or answers one outside the client's range: a failure
    /// `wrong_kind`, which leaves the server out until it accepts (status note of 2026-12-15 before R38.6.4g, item
    /// (d)).
    Rejected(String),
    /// The TLS library refused the server's certificate: a failure like a refused connection; the kind of the refusal is
    /// for the WARN line only.
    CertificateRefused(String, CertRefusal),
    /// Nothing was sent, and the attempt is no failure of the server: it is on hold after a resource-limit refusal, or
    /// its settings cannot be used.
    NotTried(String),
}

/// The kinds of certificate refusal a WARN line has named for a server since the coin was activated, or since the
/// server's last successful connection: each kind is warned about once, and a later failure of the same kind stays at
/// DEBUG.
#[derive(Debug, Default)]
pub(crate) struct CertRefusalsWarned(Vec<CertRefusal>);

impl CertRefusalsWarned {
    /// Records a refusal of the kind `refusal`. `true` when it is the first of its kind since the record was last
    /// cleared: the caller logs the WARN line then.
    pub(crate) fn note(&mut self, refusal: CertRefusal) -> bool {
        if self.0.contains(&refusal) {
            return false;
        }
        self.0.push(refusal);
        true
    }

    /// The server was connected: the next refusal of any kind is warned about again.
    pub(crate) fn clear(&mut self) { self.0.clear(); }
}

/// The last failure a WARN line saying that a server keeps failing names for a connection that ended: a fixed text and
/// the age of the connection.
fn ended_after(age: f64) -> String { format!("the connection ended after {:.0} s", age) }

/// `base` doubled `times` times, never more than `cap`, in seconds.
fn doubled_secs(base: Duration, times: u32, cap: Duration) -> f64 {
    (base.as_secs_f64() * 2f64.powi(times.min(60) as i32)).min(cap.as_secs_f64())
}

/// What the pool keeps of a server's failures in a row beside their count, which the health record holds (CRD ch.38,
/// status note of 2026-12-12 before R38.6.4g, items (a), (c) and (f)): when the last failure happened, from which the
/// retry gap runs, and the WARN lines of the row. Like the record it is a pure function of the times it was given.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct FailureRow {
    /// When the last failure of the row happened (seconds since the epoch).
    last_at: f64,
    /// The WARN lines of the row so far and when the last one was logged; `None` before the first.
    warned: Option<(u32, f64)>,
    /// A WARN line has said that the server rejected the protocol versions (status note of 2026-12-15 before R38.6.4g,
    /// item (d)).
    rejection_warned: bool,
}

impl FailureRow {
    /// A failure at `now`, the `count`-th of the row. `true` when a WARN line is due: at the third failure of the row,
    /// and then at a failure no sooner than `warn_gap` after the last line, the wait doubling with each line up to
    /// `warn_cap`.
    fn on_failure(&mut self, now: f64, count: u32, warn_gap: Duration, warn_cap: Duration) -> bool {
        self.last_at = now;
        if count < 3 {
            return false;
        }
        let due = match self.warned {
            None => true,
            Some((lines, at)) => now - at >= doubled_secs(warn_gap, lines.saturating_sub(1), warn_cap),
        };
        if due {
            let lines = self.warned.map_or(1, |(lines, _)| lines.saturating_add(1));
            self.warned = Some((lines, now));
        }
        due
    }

    /// The row ends: the next failure is the first of a new one, and the WARN lines start over with it.
    fn start_over(&mut self) { *self = FailureRow::default(); }

    /// When the retry gap after the `count`-th failure of the row lapses (seconds since the epoch): `base` after the
    /// first, doubled by each further one, never more than `cap`, counted from the last failure. `None` without a
    /// failure.
    fn gap_lapses_at(&self, count: u32, base: Duration, cap: Duration) -> Option<f64> {
        (count > 0).then(|| self.last_at + doubled_secs(base, count - 1, cap))
    }
}

/// How the client's use of a server ended, as the server's row counts it (CRD ch.38, status note of 2026-12-12 before
/// R38.6.4g, item (a), and status note of 2026-12-14 before R38.6.4g).
#[derive(Clone, Copy, Debug, PartialEq)]
enum SessionEnd {
    /// No connection was established, the server or the network ended it, the idle cutoff struck, or the client closed it
    /// because a request over it failed or was refused: a further failure of the row, with the hold of R64.4.
    Failed(FailureReason),
    /// The client released a connection that did not fail (R38.6.4f item 2, R38.6.4g, R38.6.4k-R item 3, an answered
    /// measurement of R38.6.4l). The count of failures starts over and the end is the first failure of a new row, so
    /// its retry gap runs; the server is not suspended (status note of 2026-12-14, item (a)).
    Released,
    /// The client demoted the server (R38.6.4c items 2 and 5) and closed its connection: as a release, but the server is
    /// set aside for the first suspension (status note of 2026-12-14, item (b); CRD ch.64 R64.1 item 4).
    Demoted,
}

/// What [`ServerSlot::count`] did, for the log lines.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Counted {
    /// How long the server is on hold from now, in seconds; `0` when it is not.
    secs: f64,
    /// A hold after a resource refusal began with it.
    resource_hold_began: bool,
    /// The count of failures in a row, when a WARN line saying that the server keeps failing is due.
    warn: Option<u32>,
}

struct SlotState {
    removed: Option<String>,
    maintained: bool,
    session: Option<Arc<Session>>,
    /// When the exchange began that the end of `session` would end (seconds since the epoch): when the connection was
    /// made, or the start of the activation probe until the probe has taken the connection as a success (CRD ch.64
    /// R64.8 item 4).
    session_since: f64,
    /// What the server's row keeps beside the health record.
    failure_row: FailureRow,
    /// What the server answered to `server.version` when it was left out last.
    rejection: String,
    /// When the last WARN line about a "server busy" answer to `server.version` was logged.
    busy_warned_at: Option<f64>,
    /// The kinds of certificate refusal a WARN line has named for the server (see [`CertRefusalsWarned`]).
    cert_refusals_warned: CertRefusalsWarned,
    /// What the measured order knows about the server (R38.6.4l); unused under `random` and `listed`.
    quality: ServerQuality,
    /// The activation probe has a header request in flight over the server's connection (R38.6.4l item 2). The
    /// connection may have joined the maintained set already (R38.6.4k-R item 3); it then sends no header request
    /// of its own, and when it is displaced it stays open until its measurement has ended.
    probing: bool,
    /// The server was demoted while the activation probe measured over its connection, which therefore stayed open:
    /// the probe's release of that connection ends it as a demotion, which suspends (CRD ch.38, status note of
    /// 2026-12-14 before R38.6.4g, item (b)).
    demoted_open: bool,
    /// The connection with this id was opened for a request to a server that is not maintained, and this many calls use
    /// it: the opener and the calls that found it open since. The last of them releases it (status note of 2026-12-14
    /// before R38.6.4g, item (c)). Cleared when the connection ends or joins the maintained set.
    call_owners: Option<(u64, usize)>,
    /// The header request over the server's connection has ended, answered or not (the activation waits for it, R38.6.4o
    /// item 12).
    header_resolved: bool,
    contract_history: ContractHistoryState,
    /// When the server last answered a request over any of its connections (seconds since the epoch); the readiness
    /// check before a swap starts reads it (maintainer decision of 2026-11-25/26 under CRD ch.51 R100).
    last_answer: Option<f64>,
}

/// A server's entry in the pool's health record. A server whose settings cannot be used has none: it is never
/// connected (CRD ch.64 R64.1).
struct HealthEntry {
    book: Arc<NodeHealthBook>,
    node: usize,
}

/// One server of the pool. `id` is its place in the list of the pool and never changes. `rank` is its place
/// in the pool's order, the priority (0 is the highest); it is drawn once when the servers are added and,
/// under the measured orders, changes only by [`PoolShared::apply_rank`].
pub(super) struct ServerSlot {
    id: usize,
    /// The server's place in the activation request's list (R38.6.4b item 1); never changes.
    listed_position: usize,
    rank: AtomicUsize,
    addr: String,
    /// The only form in which texts name the server: `host:port`, or a placeholder with the server's position
    /// in the request when the address cannot be reduced to a host (CRD ch.38 R38.6.9a).
    label: String,
    establish_timeout: Duration,
    spec: Result<ServerSpec, String>,
    /// Held while a connection of this server is being established, so two attempts never both connect.
    connect_lock: AsyncMutex<()>,
    health: Option<HealthEntry>,
    state: StdMutex<SlotState>,
}

impl ServerSlot {
    fn new(
        id: usize,
        listed_position: usize,
        req: &ElectrumRpcRequest,
        timings: &ElectrumPoolTimings,
        book: &Arc<NodeHealthBook>,
    ) -> ServerSlot {
        let spec = server_spec(req);
        let removed = spec.as_ref().err().cloned();
        let health = spec.is_ok().then(|| HealthEntry {
            book: book.clone(),
            node: book.add_node(),
        });
        // Only a host with a port is a name; anything else (a bare word may be a secret) is a placeholder.
        let label =
            electrum_server_name(&req.url).unwrap_or_else(|| format!("{UNNAMED_SERVER} #{}", listed_position + 1));
        ServerSlot {
            id,
            listed_position,
            rank: AtomicUsize::new(id),
            addr: req.url.clone(),
            label,
            establish_timeout: req.request_timeout().unwrap_or(timings.establishment),
            spec,
            connect_lock: AsyncMutex::new(()),
            health,
            state: StdMutex::new(SlotState {
                removed,
                maintained: false,
                session: None,
                session_since: 0.,
                failure_row: FailureRow::default(),
                rejection: String::new(),
                busy_warned_at: None,
                cert_refusals_warned: CertRefusalsWarned::default(),
                quality: ServerQuality::default(),
                probing: false,
                demoted_open: false,
                call_owners: None,
                header_resolved: false,
                contract_history: ContractHistoryState::default(),
                last_answer: None,
            }),
        }
    }

    fn rank(&self) -> usize { self.rank.load(AtomicOrdering::Relaxed) }

    fn state(&self) -> std::sync::MutexGuard<'_, SlotState> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The reason why the server was removed from the pool before any connection; `None` for every other server.
    fn removed_reason(&self) -> Option<String> { self.state().removed.clone() }

    /// What the health record knows of the server at `now`; `None` for a removed server.
    fn health(&self, now: f64) -> Option<NodeHealth> {
        let entry = self.health.as_ref()?;
        entry.book.health(entry.node, now)
    }

    /// Whether the server is left out: it rejected the protocol versions and has not accepted them since (CRD ch.64 R64.2,
    /// status note of 2026-12-15 before R38.6.4g, item (d)).
    fn is_left_out(&self) -> bool {
        // The mark does not depend on the time.
        self.health(0.).map_or(false, |health| health.left_out.is_some())
    }

    /// Whether a request may use the server: it is neither removed nor left out.
    fn is_usable(&self) -> bool { self.health(0.).map_or(false, |health| health.left_out.is_none()) }

    fn is_maintained(&self) -> bool { self.state().maintained }

    /// Whether the server is suspended at `now`: on hold with any reason but a resource refusal.
    fn is_suspended(&self, now: f64) -> bool { self.health(now).map_or(false, |health| is_suspended(&health)) }

    /// The seconds the hold after a resource refusal has left at `now`; `None` when none runs. It keeps every connection
    /// path from the server (status note of 2026-12-15 before R38.6.4g, item (c)).
    fn resource_hold_left(&self, now: f64) -> Option<f64> {
        self.health(now).and_then(|health| resource_hold_left(&health, now))
    }

    /// When the server's retry gap lapses (seconds since the epoch; status note of 2026-12-12 before R38.6.4g, item
    /// (c)); `None` when it has no failure in a row.
    fn retry_gap_lapses_at(&self, state: &SlotState, timings: &ElectrumPoolTimings) -> Option<f64> {
        let row = self.health(0.).map_or(0, |health| health.row);
        state
            .failure_row
            .gap_lapses_at(row, timings.retry_gap_base, timings.retry_gap_cap)
    }

    /// The earliest moment, not before `now`, at which a maintenance pass may connect the server: when its retry gap has
    /// lapsed and, for a server on hold after a resource refusal or left out, when its hold has ended (status note of
    /// 2026-12-12 before R38.6.4g, items (c) and (d); status note of 2026-12-15, item (d)).
    fn connectable_at(&self, now: f64, timings: &ElectrumPoolTimings) -> f64 {
        let gap = self.retry_gap_lapses_at(&self.state(), timings).unwrap_or(now);
        let hold = self
            .health(now)
            .filter(|health| resource_hold_left(health, now).is_some() || health.left_out.is_some())
            .and_then(|health| health.hold_until)
            .unwrap_or(now);
        gap.max(hold).max(now)
    }

    /// The server's connection was established at `now`, its version negotiation included: the suspension ends and a
    /// left-out server is an ordinary one again. The count of failures in a row stays (status note of 2026-12-15 before
    /// R38.6.4g, items (b) and (d)).
    fn note_connected(&self, state: &mut SlotState, now: f64) {
        if let Some(entry) = &self.health {
            entry.book.check_passed_keep_row(entry.node, now);
        }
        state.cert_refusals_warned.clear();
    }

    /// Counts the end of the client's use of the server at `now`, in the exchange that began at `since`, as `end` says
    /// (status note of 2026-12-12 before R38.6.4g, item (a), status note of 2026-12-15, items (b) and (c)). With
    /// `settled` (the connection had been open for `settled_after`) the count starts over first, so that a failure is the
    /// first of a new row. A failure of an exchange that began before the server's latest hold belongs to the failure
    /// that began the hold and takes no place of its own (CRD ch.64 R64.4 item 2): so a resource refusal and the end of
    /// its connection are one.
    fn count(
        &self,
        state: &mut SlotState,
        since: f64,
        now: f64,
        end: SessionEnd,
        settled: bool,
        timings: &ElectrumPoolTimings,
    ) -> Counted {
        let Some(HealthEntry { book, node }) = &self.health else {
            return Counted::default();
        };
        let held_before = self.resource_hold_left(now).is_some();
        let place = match end {
            SessionEnd::Failed(reason) => {
                let failure = NodeFailure::new(reason);
                let outcome = if settled {
                    book.failed_in_new_row(*node, since, now, failure)
                } else {
                    book.failed(*node, since, now, failure)
                };
                match outcome {
                    FailureOutcome::NewHold { row, .. } => Some(row),
                    FailureOutcome::SameFailure { .. } => None,
                }
            },
            SessionEnd::Released => {
                book.new_row_without_hold(*node, now);
                Some(1)
            },
            SessionEnd::Demoted => {
                book.set_aside(*node, now);
                Some(1)
            },
        };
        let warn = place.filter(|place| {
            if *place == 1 {
                state.failure_row.start_over();
            }
            state.failure_row.on_failure(
                now,
                *place,
                timings.keeps_failing_warn_gap,
                timings.keeps_failing_warn_cap,
            )
        });
        Counted {
            secs: self
                .health(now)
                .map_or(0., |health| hold_left(&health, now).unwrap_or(0.)),
            resource_hold_began: !held_before && self.resource_hold_left(now).is_some(),
            warn,
        }
    }

    /// Why the pool does not connect the server for `purpose` at `now`; `None` when it may be tried.
    fn refused_to(&self, purpose: ConnectFor, now: f64) -> Option<String> {
        if let Some(reason) = self.removed_reason() {
            return Some(format!("the server was removed from the pool: {}", reason));
        }
        let left_out = self.health(now).filter(|health| health.left_out.is_some())?;
        let connects = match purpose {
            ConnectFor::Pass => left_out.state != NodeState::OnHold,
            ConnectFor::Call => false,
            ConnectFor::Activation(_) => true,
        };
        (!connects).then(|| self.left_out_text())
    }

    /// Why a left-out server is not used.
    fn left_out_text(&self) -> String {
        format!(
            "the server is left out until it accepts the protocol version: {}",
            self.state().rejection
        )
    }

    /// The established connection, if the server has one that is still open.
    fn live_session(&self) -> Option<Arc<Session>> {
        self.state()
            .session
            .as_ref()
            .filter(|session| !session.is_closed())
            .cloned()
    }
}

/// The seconds the hold of a server has left at `now`; `None` when it is not on hold.
fn hold_left(health: &NodeHealth, now: f64) -> Option<f64> {
    health
        .hold_until
        .filter(|_| health.state == NodeState::OnHold)
        .map(|until| until - now)
}

/// [`hold_left`] for a hold after a resource refusal (CRD ch.64, reason `slow_down`).
fn resource_hold_left(health: &NodeHealth, now: f64) -> Option<f64> {
    hold_left(health, now).filter(|_| health.reason == Some(HoldReason::Failure(FailureReason::SlowDown)))
}

/// Whether a server is suspended: on hold with any reason but a resource refusal (status note of 2026-12-15 before
/// R38.6.4g).
fn is_suspended(health: &NodeHealth) -> bool {
    health.state == NodeState::OnHold && health.reason != Some(HoldReason::Failure(FailureReason::SlowDown))
}

/// The name of the reason of a server's running hold as `electrum_servers` shows it (status note of 2026-12-15 before
/// R38.6.4g, item (g)); `None` without one.
fn hold_reason_name(health: &NodeHealth) -> Option<&'static str> {
    match health.reason.filter(|_| health.state == NodeState::OnHold)? {
        HoldReason::Failure(reason) => Some(reason.name()),
        HoldReason::SetAside => Some("demoted"),
    }
}

/// Why a request sent at `started` with the bound `timeout` got no answer: its time ran out, or the connection ended.
fn no_answer_reason(started: f64, timeout: Duration) -> FailureReason {
    // On WASM the clock counts whole milliseconds, so the time can read up to one short.
    if now_float() - started + 0.001 >= timeout.as_secs_f64() {
        FailureReason::Timeout
    } else {
        FailureReason::Unreachable
    }
}

/// One usable server as the readiness check before a swap starts sees it (maintainer decision of 2026-11-25/26 under
/// CRD ch.51 R100; see [`PoolShared::readiness_view`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ServerReadiness {
    /// The server's address as listed; name it by [`crate::swap_evidence::node_name`] only.
    pub(crate) addr: String,
    /// It answered within the readiness window, or holds a maintained connection that keeps answering its pings, and
    /// it is not on hold after a resource refusal.
    pub(crate) answering: bool,
    /// It has served the contract-event history read since the client was built.
    pub(crate) serves_contract_history: bool,
}

/// The connections a call opened, to be released when the call ends if their servers are not maintained then.
#[derive(Default)]
pub(super) struct OpenedConnections {
    sessions: Vec<(Arc<ServerSlot>, u64)>,
    /// Set when the call ended; a connection that is established later is released at once.
    finished: bool,
}

pub(super) type OpenedByCall = Arc<StdMutex<OpenedConnections>>;

/// The connections a call opened, released when the guard is dropped ([`PoolShared::release_opened`]): the release
/// runs however the call ends, also when a bound that wraps the call drops it before it returns, and a connection
/// that is established after that is released at once.
struct ReleaseOpenedOnDrop {
    pool: Arc<PoolShared>,
    opened: OpenedByCall,
}

impl ReleaseOpenedOnDrop {
    fn new(pool: &Arc<PoolShared>) -> ReleaseOpenedOnDrop {
        ReleaseOpenedOnDrop {
            pool: pool.clone(),
            opened: OpenedByCall::default(),
        }
    }
}

impl Drop for ReleaseOpenedOnDrop {
    fn drop(&mut self) { self.pool.release_opened(&self.opened); }
}

/// The failures of a call, one per server tried (CRD ch.38 R38.6.4i), and which of those servers answered with a
/// JSON-RPC error answer instead of failing by transport (D38.6.4Q.2 status note).
#[derive(Default)]
struct Failures(Vec<(String, String)>, HashSet<String>);

/// The headline of the failure of a call whose every server tried answered with an error answer. The history collector
/// of a QRC20 token counts only such failures towards the end of its collector (CRD ch.38, amendment after R38.6.4Q.6,
/// "Counting"); a failure with any transport failure among the servers carries the ordinary headline.
pub(super) const EVERY_SERVER_ANSWERED_AN_ERROR: &str =
    "every Electrum server tried answered the request with an error";

/// Whether `failure`, the text of a failed call of the coin `ticker`, says that every server tried answered with an
/// error answer (see [`EVERY_SERVER_ANSWERED_AN_ERROR`]). The text starts with the ticker, which no server controls.
pub(crate) fn every_server_answered_an_error(ticker: &str, failure: &str) -> bool {
    failure.starts_with(&format!("{ticker}: {EVERY_SERVER_ANSWERED_AN_ERROR} ("))
}

impl Failures {
    /// A server that failed by transport (or timed out).
    fn record(&mut self, addr: &str, error: String) {
        self.1.remove(addr);
        self.store(addr, error);
    }

    /// A server whose answer moved the request on (see [`error_answer_failure`]).
    fn record_moved_on(&mut self, addr: &str, moves_on: MovesOn) {
        if moves_on.error_answer {
            self.record_error_answer(addr, moves_on.failure);
        } else {
            self.record(addr, moves_on.failure);
        }
    }

    /// A server that answered with an error answer.
    fn record_error_answer(&mut self, addr: &str, error: String) {
        self.1.insert(addr.to_owned());
        self.store(addr, error);
    }

    fn store(&mut self, addr: &str, error: String) {
        match self.0.iter_mut().find(|(known, _)| known == addr) {
            Some(entry) => entry.1 = error,
            None => self.0.push((addr.to_owned(), error)),
        }
    }

    fn describe(&self, ticker: &str, note: &str) -> String {
        let every_answered = !self.0.is_empty() && self.0.iter().all(|(addr, _)| self.1.contains(addr));
        let headline = if every_answered {
            EVERY_SERVER_ANSWERED_AN_ERROR
        } else {
            "the request failed on every Electrum server tried"
        };
        self.describe_as(ticker, headline, note)
    }

    fn describe_as(&self, ticker: &str, headline: &str, note: &str) -> String {
        if self.0.is_empty() {
            return format!("{ticker}: no Electrum server could be tried{note}");
        }
        let servers: Vec<String> = self.0.iter().map(|(addr, error)| format!("{addr}: {error}")).collect();
        format!("{ticker}: {headline} ({}): {}{note}", self.0.len(), servers.join("; "))
    }
}

/// One server of a coin's pool as the `electrum_servers` request reports it (CRD ch.38 R38.6.4o item 10).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ElectrumServerView {
    /// The host-only label of the server (R38.6.9a).
    pub server: String,
    /// The position in the coin's current rank, from 0.
    pub rank: usize,
    pub maintained: bool,
    /// The near decision of R38.6.4a item 6 with R38.6.4o item 5, judged at the moment of the request; `false` for a
    /// server that is not maintained.
    pub near: bool,
    /// The height the server's open connection reports; `None` for a server without one.
    pub height: Option<u64>,
    /// The agreed tip minus the height; negative for a server above the agreed tip, its lead negated; `None` without a
    /// height or an agreed tip.
    pub lag: Option<i64>,
    /// `"behind"`, `"ahead"` or `"stuck"` for a maintained connection that is out of date, otherwise `None`.
    pub out_of_date: Option<&'static str>,
    /// The smoothed latency of a maintained connection (R38.6.4l item 2).
    pub latency_ms: Option<f64>,
    /// On hold after a failure or a demotion; `false` for a hold after a resource refusal.
    pub suspended: bool,
    /// The reason of the running hold by its name in CRD ch.64 R64.3, `"demoted"` for a server set aside by a demotion,
    /// `None` without a hold (status note of 2026-12-15 before R38.6.4g, item (g)).
    pub hold_reason: Option<&'static str>,
    pub poor_demoted: bool,
    /// The server was removed before any connection, because its address, its transport or one of its settings cannot be
    /// used.
    pub removed: bool,
}

/// A coin's pool as the `electrum_servers` request reports it (CRD ch.38 R38.6.4o item 10).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ElectrumServersView {
    pub coin: String,
    /// The value of `electrum_server_order` in force.
    pub server_order: &'static str,
    /// The coin's tolerance *T* in blocks (R38.6.4o item 1).
    pub tolerance_blocks: u64,
    /// The running agreed tip of the maintained connections (R38.6.4o item 4); `None` when there is none.
    pub agreed_tip: Option<u64>,
    /// The error text while the servers disagree about the chain (R38.6.4o item 12), otherwise `None`.
    pub chain_disagreement: Option<String>,
    /// Every server of the pool, in the coin's current rank.
    pub servers: Vec<ElectrumServerView>,
}

/// What a test sees of one server of the pool.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
pub struct ServerStateSnapshot {
    pub addr: String,
    pub rank: usize,
    pub maintained: bool,
    /// Not maintained and usable: a candidate of the maintenance passes.
    pub candidate: bool,
    /// The server has an open connection, maintained or not.
    pub connected: bool,
    pub removed: bool,
    pub suspended_until: Option<f64>,
    /// The failures in a row (status note of 2026-12-12 before R38.6.4g, item (a)).
    pub suspension_level: u32,
    /// When the retry gap lapses (seconds since the epoch); `None` when it does not run at this moment (item (c)).
    pub retry_gap_until: Option<f64>,
    /// When the last failure in a row happened (seconds since the epoch); `0` before the first.
    pub failed_at: f64,
    /// Seconds the hold after a resource refusal has left; `None` when none runs.
    pub hold_left: Option<f64>,
    /// The smoothed latency of the maintained connection and the samples behind it (R38.6.4l item 2).
    pub smoothed_ms: Option<f64>,
    pub samples: u32,
    /// The latency of the activation round (R38.6.4l item 2).
    pub activation_ms: Option<f64>,
    /// The height the open connection last reported.
    pub height: Option<u64>,
    /// The server is poor-demoted at this moment (R38.6.4l item 7).
    pub poor: bool,
    /// The poor-demotion mark lasts until this time (seconds since the epoch); `0` when never marked.
    pub poor_until: f64,
}

/// What the answer to a header request tells (R38.6.4l item 2, R38.6.4o item 7).
struct HeaderAnswer {
    latency_ms: f64,
    height: u64,
    /// The header bytes the answer carried, when it carried a readable header.
    header: Option<Vec<u8>>,
}

/// The most connections a re-measure round has in flight at a time (R38.6.4o item 8).
const REMEASURE_IN_FLIGHT: usize = 4;

/// A comparison of two servers' headers at a common height (R38.6.4o item 12).
struct Comparison {
    /// When it ended (seconds since the epoch).
    at: f64,
    /// The heights of the two servers, the one with the lower id first, when it ended.
    heights: (u64, u64),
    /// The height at which the two were compared.
    compared_at: u64,
    /// The two servers answered different base headers.
    diverged: bool,
    /// While the pair keeps being found diverged: when the first comparison of that run ended. The divergence is
    /// confirmed once a later comparison, at least the confirmation period after it, still finds it (D38.6.4o.15).
    diverged_since: Option<f64>,
}

/// The tip report that the per-tip check of the chain view takes next (CRD ch.38 §38.5C amendment, item 2): a height
/// above the highest of the view, reported by an up-to-date maintained connection, with its base header.
struct TipReport {
    session_id: u64,
    server: usize,
    addr: String,
    height: u64,
    base: Vec<u8>,
}

/// The newest tip report waiting for the per-tip check, and whether the task that checks runs. At most one check is
/// in flight per pool; a report that arrives meanwhile replaces the waiting one, since the check of the newer tip
/// covers the heights in between.
#[derive(Default)]
struct ChainFeed {
    pending: Option<TipReport>,
    running: bool,
}

/// What the pool knows about the servers' agreement about the chain (R38.6.4o item 12).
#[derive(Default)]
struct DisagreementState {
    comparisons: HashMap<(usize, usize), Comparison>,
    /// Pairs found at different headers at one height, to be compared once both servers report heights at least *T*
    /// above it: the two server ids and that height (item 7).
    /// At most one per pair, with the time it was noted.
    pending: Vec<(usize, usize, u64, f64)>,
    /// The pairs being compared now.
    in_flight: HashSet<(usize, usize)>,
    /// When a comparison of a pair last got no answer; the pair is tried again after the comparison limit.
    unanswered: HashMap<(usize, usize), f64>,
    /// The error text while the coin is in the disagreement state.
    current: Option<String>,
    /// Since when a server has been seen far ahead without a look in between that found none (D38.6.4o.15).
    far_since: Option<f64>,
    /// When a wake is already scheduled for the end of a confirmation period.
    confirm_wake_at: Option<f64>,
}

/// Counts a running comparison, and stops counting it when it ends or is dropped.
struct ComparingGuard(Arc<PoolShared>);

impl ComparingGuard {
    fn new(pool: &Arc<PoolShared>) -> ComparingGuard {
        pool.comparing.fetch_add(1, AtomicOrdering::SeqCst);
        ComparingGuard(pool.clone())
    }
}

impl Drop for ComparingGuard {
    fn drop(&mut self) { self.0.comparing.fetch_sub(1, AtomicOrdering::SeqCst); }
}

/// A pair that waits for its heights is dropped after this many comparison limits (R38.6.4o item 12).
const PENDING_MAX_AGE_LIMITS: f64 = 10.;

/// The pool's figures of the measured order that are not a server's (R38.6.4l items 2 and 7).
#[derive(Default)]
struct MeasureState {
    /// The lowest latency measured in the activation round.
    activation_best_ms: Option<f64>,
    /// When the last re-measure round started (seconds since the epoch).
    last_round_started: Option<f64>,
    /// How many re-measure rounds in a row ended without a replacement (R38.6.4o item 8); the least time before the
    /// round after the next one doubles with each.
    backoff_level: u32,
    /// The backoff level that applied when the last round started: the least time before the next round.
    gap_level: u32,
    /// Tests: the start of every re-measure round.
    #[cfg(test)]
    rounds: Vec<f64>,
}

/// The source of the pool's random choices.
type DrawSource = Box<dyn FnMut() -> f64 + Send>;

fn random_draw() -> DrawSource {
    let mut rng = common::small_rng();
    Box::new(move || rng.gen::<f64>())
}

pub(super) struct PoolShared {
    /// The pool itself, for the delayed re-check of a behind or ahead state (R38.6.4o item 9).
    me: Weak<PoolShared>,
    ticker: String,
    servers: RwLock<Vec<Arc<ServerSlot>>>,
    /// The holds of the servers, their failures in a row and the left-out marks (CRD ch.64); one entry for every server
    /// that was not removed before any connection.
    health: Arc<NodeHealthBook>,
    min_connected: usize,
    max_connected: Option<usize>,
    pub(super) timings: ElectrumPoolTimings,
    client_name: Option<String>,
    order: ServerOrder,
    /// R38.6.4a item 5.
    spread_reads: bool,
    /// R38.6.4a, amendment of 2026-11-15: `false` keeps the unspent lists out of the spreading.
    listed_order_for_spends: bool,
    /// R38.6.4a item 8.
    near_factor: f64,
    near_offset_ms: f64,
    /// The turn of the next spread read: the read starts on the maintained connection at this position,
    /// counted modulo the size of the set.
    read_cursor: AtomicUsize,
    /// The coin's block interval (R38.6.4l item 6).
    block_interval: Option<Duration>,
    /// The coin's tolerance *T* in blocks, computed once from the block interval (R38.6.4o item 1).
    tolerance: u64,
    /// R38.6.4o item 11.
    tip_checks: bool,
    /// The moment each height within the tolerance of the running agreed tip (and above the lowest height) of the
    /// maintained connections was first reported by one of them (R38.6.4o item 4, amendment of 2026-11-15); at most
    /// `2 * tolerance + 1` heights, see [`note_first_reports`].
    first_reports: StdMutex<BTreeMap<u64, f64>>,
    /// The chain view of the client (CRD ch.38 §38.5C, D38.5C.2 status note, amendment of 2026-11-18).
    chain_view: StdMutex<ChainView>,
    /// The tip report waiting for the per-tip check, and whether the check task runs.
    chain_feed: StdMutex<ChainFeed>,
    /// The history collectors that want to know when the chain changed.
    chain_subscribers: StdMutex<Vec<futures_mpsc::UnboundedSender<()>>>,
    /// The activation probe has ended, its measured rank applied.
    probe_ended: AtomicBool,
    disagreement: StdMutex<DisagreementState>,
    /// The comparisons running now.
    comparing: AtomicUsize,
    /// The wakes scheduled for the end of a confirmation period, counted for the tests (D38.6.4o.15).
    #[cfg(test)]
    confirm_wakes: AtomicUsize,
    /// When the build had its first connection (seconds since the epoch).
    first_connection_at: StdMutex<Option<f64>>,
    measure: StdMutex<MeasureState>,
    /// Where the random choices of the measured order come from; tests inject their own.
    draw: StdMutex<DrawSource>,
    measure_tx: futures_mpsc::UnboundedSender<()>,
    measure_rx: StdMutex<Option<futures_mpsc::UnboundedReceiver<()>>>,
    protocol_version: OrdRange<f32>,
    event_handlers: Vec<RpcTransportEventHandlerShared>,
    next_session_id: AtomicU64,
    next_request_id: AtomicU64,
    /// The lists of the contract-event history servers the last INFO line of the probes showed, `None` before the first.
    contract_history_logged: StdMutex<Option<ContractHistoryLists>>,
    /// Counts the connections that ended; a change tells a subscriber its subscription may be lost.
    session_epoch: AtomicU64,
    resubscribe_pending: AtomicBool,
    /// The contract-event subscriptions are to be placed again, once (D38.6.4Q.3 status note). Set when a maintained
    /// connection ends and when a connection joins an empty maintained set, taken separately from
    /// `resubscribe_pending`, and never set again by a failed attempt, so a refusal is not repeated.
    contract_resubscribe_pending: AtomicBool,
    trigger_tx: futures_mpsc::UnboundedSender<Wake>,
    trigger_rx: StdMutex<Option<futures_mpsc::UnboundedReceiver<Wake>>>,
}

impl PoolShared {
    pub(super) fn new(
        ticker: String,
        options: ElectrumPoolOptions,
        protocol_version: OrdRange<f32>,
        event_handlers: Vec<RpcTransportEventHandlerShared>,
    ) -> Arc<PoolShared> {
        let (trigger_tx, trigger_rx) = futures_mpsc::unbounded();
        let (measure_tx, measure_rx) = futures_mpsc::unbounded();
        Arc::new_cyclic(|me| PoolShared {
            me: me.clone(),
            ticker,
            servers: RwLock::new(Vec::new()),
            // Every connection begins with the version negotiation, the check of this family.
            health: Arc::new(NodeHealthBook::with_check_on_connect(0, options.timings.holds)),
            min_connected: options.min_connected.max(1),
            max_connected: options.max_connected,
            timings: options.timings,
            client_name: options.client_name,
            order: options.order,
            spread_reads: options.spread_reads,
            listed_order_for_spends: options.listed_order_for_spends,
            near_factor: options.near_factor,
            near_offset_ms: options.near_offset_ms,
            read_cursor: AtomicUsize::new(0),
            block_interval: options.block_interval,
            tolerance: tolerance_blocks(options.block_interval),
            tip_checks: options.tip_checks,
            first_reports: StdMutex::new(BTreeMap::new()),
            chain_view: StdMutex::new(ChainView::new(tolerance_blocks(options.block_interval))),
            chain_feed: StdMutex::new(ChainFeed::default()),
            chain_subscribers: StdMutex::new(Vec::new()),
            probe_ended: AtomicBool::new(false),
            disagreement: StdMutex::new(DisagreementState::default()),
            comparing: AtomicUsize::new(0),
            #[cfg(test)]
            confirm_wakes: AtomicUsize::new(0),
            first_connection_at: StdMutex::new(None),
            measure: StdMutex::new(MeasureState::default()),
            draw: StdMutex::new(random_draw()),
            measure_tx,
            measure_rx: StdMutex::new(Some(measure_rx)),
            protocol_version,
            event_handlers,
            next_session_id: AtomicU64::new(1),
            next_request_id: AtomicU64::new(0),
            contract_history_logged: StdMutex::new(None),
            session_epoch: AtomicU64::new(0),
            resubscribe_pending: AtomicBool::new(false),
            contract_resubscribe_pending: AtomicBool::new(false),
            trigger_tx,
            trigger_rx: StdMutex::new(Some(trigger_rx)),
        })
    }

    // ---- composition -------------------------------------------------------------------------

    /// Adds `req` to the pool. A server that cannot be used by this build stays in the list, at its
    /// rank, as removed (R38.6.4d item 3), and the reason is returned.
    pub(super) fn add_server(&self, req: &ElectrumRpcRequest) -> Result<(), String> {
        let position = self.slots().len();
        self.add_server_at(position, req).map_err(|(_, reason)| reason)
    }

    /// Like [`Self::add_server`] for the server at `listed_position` of the activation request. The error
    /// carries the name a text may use for the server.
    fn add_server_at(&self, listed_position: usize, req: &ElectrumRpcRequest) -> Result<(), (String, String)> {
        let mut servers = self.servers.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        let slot = Arc::new(ServerSlot::new(
            servers.len(),
            listed_position,
            req,
            &self.timings,
            &self.health,
        ));
        let removed = slot.removed_reason();
        let label = slot.label.clone();
        // Once per activation of the coin, a server that skips its certificate checks is flagged, and a pinned one is
        // named as such (CRD ch.38 R38.6.4m item 6, R38.6.4n item 4). A removed server is never connected, so it gets
        // neither line.
        match slot.spec.as_ref().ok().and_then(ServerSpec::tls_notice) {
            Some(TlsNotice::NotAuthenticated) => warn!(
                "{}: Electrum server {} has disable_cert_verification set: the connection is encrypted, but the server is not authenticated",
                self.ticker, label
            ),
            Some(TlsNotice::Pinned) => info!("{}: Electrum server {} is pinned by spki_sha256", self.ticker, label),
            None => (),
        }
        servers.push(slot);
        match removed {
            Some(reason) => Err((label, reason)),
            None => Ok(()),
        }
    }

    /// Adds the servers, given in the listed order, ranked by the pool's order (R38.6.4b-R): the order is
    /// drawn here, once. Returns the servers this build cannot use, in the listed order whatever order was drawn:
    /// the name a text may use for each (CRD ch.38 R38.6.9a) and the reason (status note of 2026-12-12 after
    /// R38.6.4k-R, item (b)).
    pub(super) fn add_servers(&self, reqs: &[ElectrumRpcRequest]) -> Vec<(String, String)> {
        let listed: Vec<(usize, ElectrumRpcRequest)> = reqs.iter().cloned().enumerate().collect();
        let ordered = if self.measuring().is_some() {
            // The uniform draw serves as the rank until the activation round has been measured (R38.6.4l item 5).
            self.with_draw(|draw| {
                let mut positions: Vec<usize> = (0..listed.len()).collect();
                shuffle(&mut positions, draw);
                positions.into_iter().map(|position| listed[position].clone()).collect()
            })
        } else {
            self.order.arrange(listed)
        };
        let mut refused: Vec<(usize, String, String)> = ordered
            .into_iter()
            .filter_map(|(position, req)| {
                self.add_server_at(position, &req)
                    .err()
                    .map(|(label, reason)| (position, label, reason))
            })
            .collect();
        refused.sort_by_key(|(position, _, _)| *position);
        refused.into_iter().map(|(_, label, reason)| (label, reason)).collect()
    }

    /// The servers removed before any connection because their address, their transport or one of their settings
    /// cannot be used (R38.6.4d item 3), in the listed order: the name a text may use for each (R38.6.9a) and the
    /// reason.
    fn refused_before_connection(&self) -> Vec<(String, String)> {
        let mut refused: Vec<(usize, String, String)> = self
            .servers
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter_map(|slot| {
                let reason = slot.spec.as_ref().err()?;
                Some((slot.listed_position, slot.label.clone(), reason.clone()))
            })
            .collect();
        refused.sort_by_key(|(position, _, _)| *position);
        refused.into_iter().map(|(_, label, reason)| (label, reason)).collect()
    }

    /// The servers in priority order.
    pub(super) fn slots(&self) -> Vec<Arc<ServerSlot>> {
        let mut slots = self
            .servers
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        slots.sort_by_key(|slot| slot.rank());
        slots
    }

    fn slot_by_id(&self, id: usize) -> Option<Arc<ServerSlot>> {
        self.servers
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(id)
            .cloned()
    }

    fn slot_by_addr(&self, addr: &str) -> Option<Arc<ServerSlot>> {
        self.slots()
            .into_iter()
            .find(|slot| slot.addr == addr || slot.label == addr)
    }

    /// The servers a request may use, neither removed nor left out, in priority order.
    fn usable_slots(&self) -> Vec<Arc<ServerSlot>> {
        self.slots().into_iter().filter(|slot| slot.is_usable()).collect()
    }

    pub(super) fn usable_count(&self) -> usize { self.usable_slots().len() }

    /// Whether the server `addr` (as listed, or its label) is on hold after a resource refusal at this moment.
    pub(super) fn is_on_hold(&self, addr: &str) -> bool {
        self.slot_by_addr(addr)
            .map_or(false, |slot| slot.resource_hold_left(now_float()).is_some())
    }

    /// Lets the hold of the server `addr`, whatever its reason, end now (tests).
    #[cfg(test)]
    pub(super) fn lapse_hold_for_test(&self, addr: &str) {
        if let Some(entry) = self.slot_by_addr(addr).as_ref().and_then(|slot| slot.health.as_ref()) {
            entry.book.lapse_for_test(entry.node);
        }
    }

    /// The addresses of the usable servers, in priority order.
    pub(super) fn usable_addrs(&self) -> Vec<String> {
        self.usable_slots().into_iter().map(|slot| slot.addr.clone()).collect()
    }

    /// The addresses of the usable servers with an open connection now, in priority order (the activation check of
    /// the chain time, CRD ch.37 R37.5.15).
    pub(super) fn connected_addrs(&self) -> Vec<String> {
        self.usable_slots()
            .into_iter()
            .filter(|slot| slot.live_session().is_some())
            .map(|slot| slot.addr.clone())
            .collect()
    }

    /// The labels of the usable servers by what they have shown of the contract-event history read, each list in
    /// priority order: those that have served it since the client was built, those whose last probe failed (its
    /// request ended without serving the read: an error answer, an answer that could not be read, a timeout or a
    /// transport failure; each comes with that kind), also while a new probe of them runs, and those not asked yet
    /// (no probe of them has ended, or their first one is running).
    pub(super) fn contract_history_servers(&self) -> ContractHistoryLists {
        let (mut served, mut failed, mut not_asked) = (Vec::new(), Vec::new(), Vec::new());
        for slot in self.usable_slots() {
            let state = slot.state();
            let history = &state.contract_history;
            if history.served {
                served.push(slot.label.clone());
            } else if let Some(kind) = history.last_probe_failure {
                failed.push((slot.label.clone(), kind));
            } else {
                not_asked.push(slot.label.clone());
            }
        }
        (served, failed, not_asked)
    }

    /// Takes the usable servers a probe of the contract-event history read may ask now: those that have not served
    /// it, have no probe running and whose last probe ended at least `min_gap_secs` before `now`, or
    /// `refused_gap_secs` when every try of its last failed series was answered with an error. With `only`, a
    /// server name (`host:port`, lowercased), no other server is taken. Each is marked as being probed until
    /// [`Self::end_contract_history_probe`].
    pub(super) fn claim_contract_history_probes(
        &self,
        now: f64,
        min_gap_secs: f64,
        refused_gap_secs: f64,
        only: Option<&str>,
    ) -> Vec<String> {
        let mut claimed = Vec::new();
        for slot in self.usable_slots() {
            if only.map_or(false, |label| crate::swap_evidence::node_name(&slot.label) != label) {
                continue;
            }
            let mut state = slot.state();
            let history = &mut state.contract_history;
            let gap = if history.last_probe_refused {
                refused_gap_secs
            } else {
                min_gap_secs
            };
            let due = history.probed_at.map_or(true, |at| now - at >= gap);
            if !history.served && !history.probing && due {
                history.probing = true;
                claimed.push(slot.addr.clone());
            }
        }
        claimed
    }

    /// Ends the probe of `addr` that [`Self::claim_contract_history_probes`] started. `end` records how the series
    /// of requests ended; with [`ProbeEnd::Unmarked`] the record of the last probe stays as it is (a probe that got
    /// the history is recorded where every answer of the read is, and one cancelled got no answer).
    pub(super) fn end_contract_history_probe(&self, addr: &str, now: f64, end: ProbeEnd) {
        if let Some(slot) = self.slot_by_addr(addr) {
            let mut state = slot.state();
            state.contract_history.probing = false;
            state.contract_history.probed_at = Some(now);
            match end {
                ProbeEnd::Unmarked => {},
                ProbeEnd::Failed(kind) => {
                    state.contract_history.last_probe_failure = Some(kind);
                    state.contract_history.last_probe_refused = false;
                },
                ProbeEnd::Refused => {
                    state.contract_history.last_probe_failure = Some(ProbeFailure::EveryErrorAnswer);
                    state.contract_history.last_probe_refused = true;
                },
            }
        }
    }

    /// Whether `lists` differ from the lists the last INFO line of the probes showed (or none was logged yet); when
    /// they do they are kept as the lists of the line now to be logged.
    pub(super) fn contract_history_lists_changed(&self, lists: &ContractHistoryLists) -> bool {
        let mut logged = self
            .contract_history_logged
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if logged.as_ref() == Some(lists) {
            return false;
        }
        *logged = Some(lists.clone());
        true
    }

    /// The ceiling of the maintained set; a ceiling above the list length behaves as the list length.
    pub(super) fn ceiling(&self) -> usize {
        let listed = self.slots().len().max(1);
        self.max_connected.unwrap_or(listed).clamp(1, listed)
    }

    pub(super) fn floor(&self) -> usize { self.min_connected }

    /// The maintained connections in priority order.
    fn maintained_slots(&self) -> Vec<Arc<ServerSlot>> {
        self.slots()
            .into_iter()
            .filter(|slot| {
                let state = slot.state();
                state.removed.is_none() && state.maintained && state.session.is_some()
            })
            .collect()
    }

    pub(super) fn maintained_count(&self) -> usize { self.maintained_slots().len() }

    pub(super) fn has_open_connection(&self) -> bool { self.slots().iter().any(|slot| slot.live_session().is_some()) }

    /// The id of the next request of the client; the negotiation and the ping draw from the same counter as the callers.
    pub(super) fn fresh_request_id(&self) -> String {
        self.next_request_id.fetch_add(1, AtomicOrdering::Relaxed).to_string()
    }

    /// Asks for a maintenance pass at once (R38.6.4c item 1).
    pub(super) fn trigger(&self) { let _ = self.trigger_tx.unbounded_send(Wake::Pass); }

    pub(super) fn session_epoch(&self) -> u64 { self.session_epoch.load(AtomicOrdering::Relaxed) }

    /// Asks for the script-hash subscriptions to be placed again over a maintained connection (R38.6.4h).
    pub(super) fn request_resubscribe(&self) {
        self.resubscribe_pending.store(true, AtomicOrdering::Relaxed);
        let _ = self.trigger_tx.unbounded_send(Wake::Resubscribe);
    }

    /// Asks for the contract-event subscriptions to be placed again, once, over a maintained connection (CRD ch.38
    /// D38.6.4Q.3 status note). It is asked for when a maintained connection ends and when the maintained set was empty
    /// and a connection joined it, so at most once for each newly maintained connection, whatever the outcome.
    pub(super) fn request_contract_resubscribe(&self) {
        self.contract_resubscribe_pending.store(true, AtomicOrdering::Relaxed);
        let _ = self.trigger_tx.unbounded_send(Wake::Resubscribe);
    }

    fn take_resubscribe_pending(&self) -> bool { self.resubscribe_pending.swap(false, AtomicOrdering::Relaxed) }

    fn take_contract_resubscribe_pending(&self) -> bool {
        self.contract_resubscribe_pending.swap(false, AtomicOrdering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn snapshot(&self) -> Vec<ServerStateSnapshot> {
        self.slots()
            .iter()
            .map(|slot| {
                let state = slot.state();
                let now = now_float();
                let health = slot.health(now);
                ServerStateSnapshot {
                    addr: slot.addr.clone(),
                    rank: slot.rank(),
                    maintained: state.maintained,
                    candidate: !state.maintained && slot.is_usable(),
                    connected: state.session.as_ref().map_or(false, |session| !session.is_closed()),
                    removed: state.removed.is_some(),
                    suspended_until: health.filter(is_suspended).and_then(|health| health.hold_until),
                    suspension_level: health.map_or(0, |health| health.row),
                    retry_gap_until: slot.retry_gap_lapses_at(&state, &self.timings).filter(|at| now < *at),
                    failed_at: state.failure_row.last_at,
                    hold_left: health.and_then(|health| resource_hold_left(&health, now)),
                    smoothed_ms: state.quality.smoothed.value_ms(),
                    samples: state.quality.smoothed.samples(),
                    activation_ms: state.quality.activation_ms,
                    height: state.session.as_ref().and_then(|session| session.headers().tip()),
                    poor: state.quality.is_poor_demoted(now),
                    poor_until: state.quality.poor_until,
                }
            })
            .collect()
    }

    // ---- establishing, ending and releasing connections --------------------------------------

    /// Establishes a connection to the server: resolves, connects, does the TLS handshake where
    /// configured and negotiates the protocol version, all within the server's establishment bound
    /// (R38.6.4e item 1). A connection whose negotiation did not succeed is never returned.
    ///
    /// The one place that opens a connection: a server on hold after a resource refusal is not reached by any path. The
    /// attempt sends nothing, does not lengthen the hold and is no failure of the server.
    async fn establish(self: &Arc<Self>, slot: &ServerSlot) -> Result<Arc<Session>, EstablishError> {
        if let Some(left) = slot.resource_hold_left(now_float()) {
            return Err(EstablishError::NotTried(format!(
                "the server is on hold after a resource-limit refusal, for another {:.0} s",
                left.ceil()
            )));
        }
        let spec = slot
            .spec
            .as_ref()
            .map_err(|reason| EstablishError::NotTried(reason.clone()))?;
        let session_id = self.next_session_id.fetch_add(1, AtomicOrdering::Relaxed);
        let weak = Arc::downgrade(self);
        let id = slot.id;
        let on_end: SessionEnded = Arc::new({
            let weak = weak.clone();
            move |ended_id| {
                if let Some(pool) = weak.upgrade() {
                    pool.session_ended(id, ended_id, SessionEnd::Failed(FailureReason::Unreachable));
                }
            }
        });
        // An attempt made while the server has failed twice or more in a row is quiet: its lines about connecting, the
        // protocol version, a read or write error and the end of the connection are written at DEBUG, and a connection
        // it opens tells once, at INFO, that the server is back when it has been open for `settled_after` (CRD ch.38,
        // status note of 2026-12-12 before R38.6.4g, item (f)).
        let failures = slot.health(now_float()).map_or(0, |health| health.row);
        let quiet = (failures >= 2).then(|| {
            let weak = weak.clone();
            let label = slot.label.clone();
            QuietStart {
                quiet_for: self.timings.settled_after,
                on_settled: Box::new(move || {
                    if let Some(pool) = weak.upgrade() {
                        info!(
                            "{}: Electrum server {} is connected again after {} failures",
                            pool.ticker, label, failures
                        );
                    }
                }),
            }
        });
        let quiet_lines = quiet.is_some();
        let on_header: HeaderNotified = Arc::new(move |height, source| {
            if let Some(pool) = weak.upgrade() {
                pool.header_notified(id, session_id, height, source)
            }
        });
        let attempt = async {
            let session = open_session(
                session_id,
                spec,
                self.event_handlers.clone(),
                self.timings.idle_cutoff,
                on_end,
                on_header,
                quiet,
            )
            .await
            .map_err(|failure| self.open_failed(slot, failure))?;
            let session = Arc::new(session);
            // The session is closed again unless the negotiation succeeds, also when this future is dropped.
            let guard = CloseOnDrop(Some(session.clone()));
            if let Some(client_name) = &self.client_name {
                self.negotiate_version(slot, &session, client_name, slot.establish_timeout, quiet_lines)
                    .await?;
            }
            guard.defuse();
            Ok(session)
        };
        match attempt.boxed().timeout(slot.establish_timeout).await {
            Ok(result) => result,
            Err(_) => Err(EstablishError::Failed(
                FailureReason::Timeout,
                format!(
                    "the connection was not established within {:.1} s",
                    slot.establish_timeout.as_secs_f64()
                ),
            )),
        }
    }

    /// The establishment error of a session of `slot` that could not be opened.
    ///
    /// A key that matches no pin is either a key change or an attack, so every occurrence is logged at WARN (CRD ch.38
    /// R38.6.4n item 5). The mismatch is told by the marker the failure carries, not by its text, so the line stays when
    /// a layer wraps or prefixes that text; the line itself carries the text of the rule. The server is suspended like
    /// after any handshake failure, not removed.
    fn open_failed(&self, slot: &ServerSlot, failure: OpenFailure) -> EstablishError {
        if failure.key_mismatch {
            warn!("{}: Electrum server {}: {}", self.ticker, slot.label, SPKI_MISMATCH);
        }
        match failure.cert_refusal {
            Some(refusal) => EstablishError::CertificateRefused(failure.text, refusal),
            None => EstablishError::Failed(FailureReason::Unreachable, failure.text),
        }
    }

    /// A session of the server `addr` could not be opened with `failure`: the failure is classified and recorded as
    /// `establish` does it (tests). The text it returns is the failure's, as the caller of `establish` gets it; `None`
    /// when no server has that address.
    #[cfg(test)]
    pub(super) fn open_failed_for_test(&self, addr: &str, failure: OpenFailure) -> Option<String> {
        let slot = self.slot_by_addr(addr)?;
        let error = self.open_failed(&slot, failure);
        Some(self.note_establish_failure(&slot, now_float(), error))
    }

    /// `server.version` with the client's supported range (R38.6.4e item 1), over a connection being established. With
    /// `quiet` the line naming the version is written at DEBUG (status note of 2026-12-12 before R38.6.4g, item (f)).
    async fn negotiate_version(
        &self,
        slot: &ServerSlot,
        session: &Session,
        client_name: &str,
        timeout: Duration,
        quiet: bool,
    ) -> Result<(), EstablishError> {
        let versions: Vec<String> = self
            .protocol_version
            .flatten()
            .into_iter()
            .map(|version| format!("{}", version))
            .collect();
        let request = JsonRpcRequestEnum::Single(JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: self.fresh_request_id(),
            method: "server.version".into(),
            params: vec![json::json!(client_name), json::json!(versions)],
        });
        // The bound of the request can end it just before the one of the whole establishment does.
        let started = now_float();
        let response = session
            .request(&request, timeout)
            .await
            .map_err(|error| EstablishError::Failed(no_answer_reason(started, timeout), error))?;
        // An answer that cannot be read is a failure the server comes back from by itself (R38.6.4e item 1); only a
        // rejection of the versions leaves it out.
        let unreadable = |what: String| EstablishError::Failed(FailureReason::ServerError, what);
        let single = match response {
            JsonRpcResponseEnum::Single(single) => single,
            JsonRpcResponseEnum::Batch(_) => {
                return Err(unreadable(
                    "the answer to server.version could not be read: a batch answer".to_owned(),
                ))
            },
        };
        if !single.error.is_null() {
            return Err(self.version_error(slot, &single.error));
        }
        let version: ElectrumProtocolVersion = json::from_value(single.result)
            .map_err(|e| unreadable(format!("the answer to server.version could not be read: {}", e)))?;
        let actual: f32 = version.protocol_version.parse().map_err(|e| {
            unreadable(format!(
                "the protocol version {:?} the server answered could not be read: {}",
                version.protocol_version, e
            ))
        })?;
        if !self.protocol_version.contains(&actual) {
            return Err(EstablishError::Rejected(format!(
                "the server answered the unsupported protocol version {}",
                actual
            )));
        }
        if quiet {
            debug!(
                "{}: using protocol version {} for Electrum {}",
                self.ticker,
                actual,
                session.addr()
            );
        } else {
            info!(
                "{}: using protocol version {} for Electrum {}",
                self.ticker,
                actual,
                session.addr()
            );
        }
        Ok(())
    }

    /// What an error answer to `server.version` does to the server (CRD ch.38 R38.6.4e item 1; status note of 2026-12-15
    /// before R38.6.4g, items (c) and (d)). Only the code of the error object decides, never its text:
    /// - code 1, the rejection of the protocol versions offered: the server is on hold and left out;
    /// - code -101, a resource refusal: the server is on hold, and no path connects it meanwhile;
    /// - code -102, a busy answer, and every other error value: a failure with the usual suspension.
    fn version_error(&self, slot: &ServerSlot, error: &Json) -> EstablishError {
        match error_code(error) {
            Some(VERSION_REJECTED_CODE) => EstablishError::Rejected(format!(
                "the server rejected the protocol versions offered ({}..{})",
                self.protocol_version.start(),
                self.protocol_version.end()
            )),
            Some(RESOURCE_REFUSAL_CODE) => {
                EstablishError::Failed(FailureReason::SlowDown, RESOURCE_LIMIT_REASON.to_owned())
            },
            Some(SERVER_BUSY_CODE) => {
                let now = now_float();
                let warn_now = {
                    let mut state = slot.state();
                    let due = state.busy_warned_at.map_or(true, |at| now - at >= BUSY_WARN_GAP_SECS);
                    if due {
                        state.busy_warned_at = Some(now);
                    }
                    due
                };
                if warn_now {
                    warn!(
                        "{}: Electrum server {} is busy (it answered server.version with \"server busy\"); it is tried again later",
                        self.ticker, slot.label
                    );
                }
                EstablishError::Failed(FailureReason::ServerError, SERVER_BUSY_REASON.to_owned())
            },
            _ => EstablishError::Failed(
                FailureReason::ServerError,
                format!("the server answered server.version with an error: {error}"),
            ),
        }
    }

    /// What `response`, an answer of `slot` over `session`, says about the server's resource limit: a resource
    /// refusal in it (in any element of a batch answer) puts the server on hold and closes the session, which the
    /// server closes too (status note of 2026-12-15 before R38.6.4g, item (c)). The refusal and the end of the session
    /// are one failure, whichever is seen first. The server stays in the pool. Returns whether there was one; every other
    /// answer changes nothing here. With `stored` the session is the slot's own and its end is recorded; else the caller
    /// owns the session and releases it.
    fn note_resource_refusal(
        &self,
        slot: &ServerSlot,
        session: &Session,
        response: &JsonRpcResponseEnum,
        stored: bool,
    ) -> bool {
        if !any_error(response, is_resource_refusal) {
            return false;
        }
        let refused = SessionEnd::Failed(FailureReason::SlowDown);
        if !(stored && self.session_ended(slot.id, session.id(), refused)) {
            // The session's own task has recorded its end already, or the session is not the slot's: the refusal is
            // reported with the start of the same exchange, so it lengthens that failure's hold.
            let now = now_float();
            let age = session.age(now);
            let settled = age >= self.timings.settled_after.as_secs_f64();
            let counted = slot.count(&mut slot.state(), now - age, now, refused, settled, &self.timings);
            self.log_counted(slot, counted, RESOURCE_LIMIT_REASON);
        }
        session.close();
        true
    }

    /// The connection of `slot`, established first if there is none (R38.6.4e item 1, R38.6.4g). The
    /// flag tells whether this call established it; such a connection is registered in `opened`.
    ///
    /// The establishment runs as a task of its own, so that it needs no particular executor of the caller
    /// and goes on, and keeps the server's connection lock, when the caller gives up waiting for it.
    pub(super) async fn ensure_connected(
        self: &Arc<Self>,
        slot: &Arc<ServerSlot>,
        opened: Option<&OpenedByCall>,
        purpose: ConnectFor,
    ) -> Result<(Arc<Session>, bool), String> {
        if let Some(session) = slot.live_session() {
            self.join_call_owners(slot, &session, opened);
            return Ok((session, false));
        }
        let (result_tx, result_rx) = futures::channel::oneshot::channel();
        let (pool, slot, opened) = (self.clone(), slot.clone(), opened.cloned());
        spawn(async move {
            let result = pool.connect_server(&slot, opened.as_ref(), purpose).await;
            // The caller may have stopped waiting.
            let _ = result_tx.send(result);
        });
        result_rx
            .await
            .map_err(|_| "the connection attempt was abandoned".to_owned())?
    }

    async fn connect_server(
        self: &Arc<Self>,
        slot: &Arc<ServerSlot>,
        opened: Option<&OpenedByCall>,
        purpose: ConnectFor,
    ) -> Result<(Arc<Session>, bool), String> {
        let _connecting = slot.connect_lock.lock().await;
        let began = now_float();
        if let Some(refused) = slot.refused_to(purpose, began) {
            return Err(refused);
        }
        if let Some(session) = slot.live_session() {
            self.join_call_owners(slot, &session, opened);
            return Ok((session, false));
        }
        match self.establish(slot).await {
            Ok(session) => {
                {
                    // An established connection does not start the count of failures in a row over; the connection
                    // does when it has been open for `settled_after` (status note of 2026-12-12, item (a)).
                    let now = now_float();
                    let mut state = slot.state();
                    slot.note_connected(&mut state, now);
                    state.session = Some(session.clone());
                    state.session_since = match purpose {
                        ConnectFor::Activation(probe_began) => probe_began,
                        ConnectFor::Pass | ConnectFor::Call => now,
                    };
                    state.header_resolved = false;
                    // A connection opened for a call is owned by it (status note of 2026-12-14 before R38.6.4g,
                    // item (c)).
                    state.call_owners = opened.map(|_| (session.id(), 1));
                }
                if session.is_closed() {
                    self.session_ended(slot.id, session.id(), SessionEnd::Failed(FailureReason::Unreachable));
                    return Err("the connection ended right after it was established".to_owned());
                }
                if let Some(opened) = opened {
                    self.register_opened(slot, session.id(), opened);
                }
                Ok((session, true))
            },
            Err(error) => {
                let began = match purpose {
                    ConnectFor::Activation(probe_began) => probe_began,
                    ConnectFor::Pass | ConnectFor::Call => began,
                };
                Err(self.note_establish_failure(slot, began, error))
            },
        }
    }

    /// Records the failure of an establishment that began at `began` and returns its text. The server is on hold after it
    /// as CRD ch.64 R64.4 says, and left out when it rejected the protocol versions (status note of 2026-12-15 before
    /// R38.6.4g, item (d)).
    fn note_establish_failure(&self, slot: &ServerSlot, began: f64, error: EstablishError) -> String {
        let (reason, error) = match error {
            EstablishError::NotTried(text) => return text,
            EstablishError::Failed(reason, error) => (reason, error),
            EstablishError::Rejected(error) => (FailureReason::WrongKind, error),
            EstablishError::CertificateRefused(error, refusal) => {
                // Once per server and kind (see [`CertRefusalsWarned`]), whichever path made the attempt. The line
                // carries the fixed text of the kind and nothing of the TLS library's error.
                let first_of_its_kind = slot.state().cert_refusals_warned.note(refusal);
                if first_of_its_kind {
                    warn!(
                        "{}: Electrum server {} cannot be connected: its certificate was refused ({})",
                        self.ticker,
                        slot.label,
                        refusal.phrase()
                    );
                }
                (FailureReason::Unreachable, error)
            },
        };
        let rejected = reason == FailureReason::WrongKind;
        let now = now_float();
        let (counted, first_rejection) = {
            let mut state = slot.state();
            let counted = slot.count(&mut state, began, now, SessionEnd::Failed(reason), false, &self.timings);
            if rejected {
                state.rejection = error.clone();
            }
            let warned = state.failure_row.rejection_warned;
            state.failure_row.rejection_warned |= rejected;
            (counted, rejected && !warned)
        };
        if first_rejection {
            warn!(
                "{}: Electrum server {} is left out: {}; it is asked again after {:.0} s at the earliest",
                self.ticker, slot.label, error, counted.secs
            );
        } else {
            debug!(
                "{}: Electrum server {} could not be connected ({}), on hold for {:.0} s",
                self.ticker, slot.label, error, counted.secs
            );
        }
        self.log_counted(slot, counted, &error);
        // With no server left to ask, the next pass runs when the first of the holds ends.
        if rejected && self.usable_count() == 0 {
            self.trigger();
        }
        error
    }

    /// The WARN lines that a counted failure calls for; `last` is the text of the failure. The caller must not hold a
    /// slot's state lock.
    fn log_counted(&self, slot: &ServerSlot, counted: Counted, last: &str) {
        if counted.resource_hold_began {
            warn!(
                "{}: Electrum server {} refused the request: its resource limit for this client address is used up (excessive resource usage); it is not asked for {:.0} s",
                self.ticker, slot.label, counted.secs
            );
        }
        if let Some(count) = counted.warn {
            self.warn_keeps_failing(slot, count, last);
        }
    }

    /// The WARN line saying that `slot` keeps failing, `count` times in a row so far, the last failure being `last`
    /// (CRD ch.38, status note of 2026-12-12 before R38.6.4g, item (f)). It says so when the coin has no maintained
    /// connection. The caller must not hold a slot's state lock.
    fn warn_keeps_failing(&self, slot: &ServerSlot, count: u32, last: &str) {
        let alone = if self.maintained_count() == 0 {
            "; the coin has no connected server"
        } else {
            ""
        };
        warn!(
            "{}: Electrum server {} keeps failing: {} failures in a row (last: {}){}",
            self.ticker, slot.label, count, last, alone
        );
    }

    /// A connection ended, whatever the reason (a dropped transport, the idle cutoff, a close by this
    /// client): the server leaves the maintained set and is suspended (R38.6.4d item 1), the
    /// subscriptions it carried are to be placed again (R38.6.4h), and a pass runs at once if the
    /// maintained set fell below the floor (R38.6.4c item 1). Returns whether the connection was the server's and its end
    /// was not recorded yet; ending the same connection twice is harmless.
    ///
    /// The end is a failure in a row (status note of 2026-12-12 before R38.6.4g, item (a)). The row starts over first,
    /// so that the end is the first failure of a new one, when the client closed a connection that did not fail
    /// ([`SessionEnd::Released`], [`SessionEnd::Demoted`]) or when the connection had been open for `settled_after`.
    /// A release does not suspend the server; a demotion and a failure do (status note of 2026-12-14 before R38.6.4g).
    fn session_ended(&self, id: usize, session_id: u64, end: SessionEnd) -> bool {
        let Some(slot) = self.slot_by_id(id) else {
            return false;
        };
        let now = now_float();
        let (was_maintained, age, counted) = {
            let mut state = slot.state();
            let Some(age) = state
                .session
                .as_ref()
                .filter(|session| session.id() == session_id)
                .map(|session| session.age(now))
            else {
                return false;
            };
            let was_maintained = state.maintained;
            state.session = None;
            state.maintained = false;
            state.demoted_open = false;
            state.call_owners = None;
            let settled = age >= self.timings.settled_after.as_secs_f64();
            let since = state.session_since;
            let counted = slot.count(&mut state, since, now, end, settled, &self.timings);
            (was_maintained, age, counted)
        };
        self.log_counted(&slot, counted, &ended_after(age));
        self.session_epoch.fetch_add(1, AtomicOrdering::Relaxed);
        self.request_resubscribe();
        if was_maintained {
            self.request_contract_resubscribe();
        }
        // Below the floor the woken pass runs at once for the other servers and then times the next one by the gaps as
        // they stand now; after an end that started the row over that is the first gap, not the long gap of the row
        // before (status note of 2026-12-12 before R38.6.4g, items (c) and (d)).
        if self.maintained_count() < self.floor() {
            self.trigger();
        }
        // The set of connections that can go stale changed (R38.6.4l item 6).
        self.signal_measure();
        true
    }

    /// Closes the connection of a server, which takes it out of the maintained set: after a failed request (R38.6.4f
    /// item 1) with `end` [`SessionEnd::Failed`], as a release with [`SessionEnd::Released`] or as a demotion with
    /// [`SessionEnd::Demoted`]. A connection that had ended already when the client came to release it did not end by
    /// the release: its end is a failure.
    ///
    /// The end is booked with the cause given here before the session is told to close. Once closed, the session's task
    /// reports the end itself, as a failure; booked first, the end takes the session out of the slot, so that report
    /// finds no session and counts nothing, however the two tasks are scheduled.
    fn close_slot_session(&self, slot: &ServerSlot, session: &Session, end: SessionEnd) {
        let end = match end {
            SessionEnd::Released | SessionEnd::Demoted if session.is_closed() => {
                SessionEnd::Failed(FailureReason::Unreachable)
            },
            end => end,
        };
        self.session_ended(slot.id, session.id(), end);
        session.close();
    }

    /// Releases the connections a call opened to servers that are not maintained (R38.6.4f item 2, R38.6.4g).
    fn release_opened(&self, opened: &OpenedByCall) {
        let sessions = {
            let mut opened = opened.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            opened.finished = true;
            std::mem::take(&mut opened.sessions)
        };
        for (slot, session_id) in sessions {
            self.release_one(&slot, session_id);
        }
    }

    #[cfg(test)]
    pub(super) fn release_opened_for_test(&self, opened: &OpenedByCall) { self.release_opened(opened); }

    /// Closes the connection with the id `session_id` of `slot` unless the server is maintained: a release, which starts
    /// the count of failures in a row over (status note of 2026-12-12 before R38.6.4g, item (a)) and does not suspend
    /// the server (status note of 2026-12-14 before R38.6.4g, item (a)). The connection of a server demoted while the
    /// activation probe measured over it ends as the demotion it is, which suspends (item (b)).
    ///
    /// A connection opened for a call and used by further calls since is released by the last of them: an earlier
    /// call's release only counts it off (status note of 2026-12-14 before R38.6.4g, item (c)). A release that names
    /// a connection that has ended changes nothing.
    fn release_one(&self, slot: &Arc<ServerSlot>, session_id: u64) {
        let (session, end) = {
            let mut state = slot.state();
            if state.maintained {
                return;
            }
            let Some(session) = state.session.clone().filter(|session| session.id() == session_id) else {
                return;
            };
            if let Some((owned, count)) = state.call_owners.as_mut() {
                if *owned == session_id && *count > 1 {
                    *count -= 1;
                    return;
                }
            }
            state.call_owners = None;
            let end = if std::mem::take(&mut state.demoted_open) {
                SessionEnd::Demoted
            } else {
                SessionEnd::Released
            };
            (session, end)
        };
        self.close_slot_session(slot, &session, end);
    }

    /// Registers the connection `session_id` of `slot` as one the call of `opened` uses and releases; a call that has
    /// ended already releases it at once. The slot's state is not locked here.
    fn register_opened(&self, slot: &Arc<ServerSlot>, session_id: u64, opened: &OpenedByCall) {
        let finished = {
            let mut opened = opened.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if !opened.finished {
                opened.sessions.push((slot.clone(), session_id));
            }
            opened.finished
        };
        if finished {
            self.release_one(slot, session_id);
        }
    }

    /// A call that finds the connection of `slot` open uses it. When that connection was opened for a call and calls
    /// still own it, this call becomes one of its owners and releases it in turn; any other open connection it only
    /// uses (status note of 2026-12-14 before R38.6.4g, item (c)).
    fn join_call_owners(&self, slot: &Arc<ServerSlot>, session: &Session, opened: Option<&OpenedByCall>) {
        let Some(opened) = opened else { return };
        let joined = {
            let mut state = slot.state();
            let maintained = state.maintained;
            match state.call_owners.as_mut() {
                Some((owned, count)) if *owned == session.id() && !maintained => {
                    *count += 1;
                    true
                },
                _ => false,
            }
        };
        if joined {
            self.register_opened(slot, session.id(), opened);
        }
    }

    // ---- maintenance (R38.6.4c) ---------------------------------------------------------------

    /// Adds the connection of `slot` to the maintained set, demoting the lowest-ranked member if the set
    /// then exceeds the ceiling (R38.6.4c item 2). A connection that joins with no header request sent over it
    /// sends one right after joining, under every order unless the tip checks are off (R38.6.4o item 3,
    /// D38.6.4o.4); under a measured order always (R38.6.4l item 6, D38.6.4l.4).
    fn join_maintained(self: &Arc<Self>, slot: &Arc<ServerSlot>, session: &Arc<Session>) {
        if session.is_closed() {
            return;
        }
        let was_empty = self.maintained_count() == 0;
        let mut joined = false;
        {
            let mut state = slot.state();
            if state.removed.is_some() || state.session.as_ref().map(|s| s.id()) != Some(session.id()) {
                return;
            }
            if !state.maintained {
                // The figures that run "since joining" start here (R38.6.4l items 2 and 6).
                state.quality.on_join(now_float());
                joined = true;
            }
            state.maintained = true;
            state.demoted_open = false;
            // A maintained connection is not released by the calls that used it (R38.6.4g).
            state.call_owners = None;
        }
        if joined {
            // The height it carries already is a report of a maintained connection from now on.
            self.record_first_reports(now_float());
        }
        self.signal_measure();
        if was_empty {
            self.resubscribe_pending.store(true, AtomicOrdering::Relaxed);
            self.contract_resubscribe_pending.store(true, AtomicOrdering::Relaxed);
        }
        let maintained = self.maintained_slots();
        if maintained.len() > self.ceiling() {
            if let Some(lowest) = maintained.last() {
                let (demoted, measuring) = {
                    let mut state = lowest.state();
                    state.maintained = false;
                    // The probe's release of the connection left open ends it as this demotion.
                    state.demoted_open = state.probing && state.session.is_some();
                    (state.session.clone(), state.probing)
                };
                // The demoted server is no longer pinged nor asked; its connection is closed at once, unless the
                // activation probe is still measuring over it: the probe releases it when the answer is in.
                if let (Some(session), false) = (demoted, measuring) {
                    self.close_slot_session(lowest, &session, SessionEnd::Demoted);
                }
            }
        }
        let probing = slot.state().probing;
        if joined && !probing && (self.tip_checks || self.measuring().is_some()) && !session.headers().is_notifying() {
            self.request_header_on_join(slot, session);
        }
    }

    /// The header request a connection sends right after it joins the maintained set without one (R38.6.4l
    /// item 6, D38.6.4l.4; R38.6.4o item 3). Its answer is the connection's height and the server then pushes a
    /// notification for each new tip. It is a one-off per join: it is neither a sample of the smoothed latency nor
    /// a measurement round, so the limit on re-measure rounds does not count it.
    fn request_header_on_join(self: &Arc<Self>, slot: &Arc<ServerSlot>, session: &Arc<Session>) {
        if session.is_closed() || !slot.is_maintained() {
            return;
        }
        let (pool, slot, session) = (self.clone(), slot.clone(), session.clone());
        spawn(async move {
            let timeout = pool.timings.request;
            // A request that failed has closed the connection with its reason.
            let _ = pool.header_measurement(&slot, &session, true, timeout).await;
        });
    }

    /// Offers the connection of `slot`, established by the activation probe, to the maintained set by the
    /// rule of R38.6.4c item 2: it joins while the set is below the ceiling or while it outranks the
    /// lowest-ranked member (which is then demoted); otherwise it is released at once (R38.6.4k-R item 3).
    fn offer_probed(self: &Arc<Self>, slot: &Arc<ServerSlot>, session: &Arc<Session>) {
        if self.would_join(slot) {
            self.join_maintained(slot, session);
        } else {
            self.release_one(slot, session.id());
        }
    }

    /// Whether the rule of R38.6.4c item 2 lets `slot` join the maintained set now: the set is below the ceiling, or
    /// the server outranks the lowest-ranked member.
    fn would_join(&self, slot: &ServerSlot) -> bool {
        let maintained = self.maintained_slots();
        let outranks_lowest = maintained.last().map_or(false, |lowest| slot.rank() < lowest.rank());
        maintained.len() < self.ceiling() || outranks_lowest
    }

    /// The activation probe (CRD ch.38 R38.6.4k-R, status note of 2026-12-15 before R38.6.4g, item (f)): connects every
    /// server of the pool in parallel, whatever the ceiling and the suspensions, in up to three rounds, and returns as
    /// soon as one establishment succeeds. It fails when the last round is over and no attempt runs any more, when no
    /// server is left to ask, or when the call budget *B* (R38.6.4j) is spent; the failure names the coin and, for each
    /// server, its address and last failure (R38.6.4i). After a success the probe goes on in the background until every
    /// running attempt ended, offering each success to the maintained set.
    pub(super) async fn activation_probe(self: &Arc<Self>) -> Result<(), String> {
        // R38.6.4o item 13: a short list is flagged whatever the tip checks say.
        let listed = self.usable_count();
        if listed < 3 {
            warn!(
                "{}: only {} Electrum servers are listed; with fewer than three the node cannot always tell a stale server from one on another chain",
                self.ticker, listed
            );
        }
        let deadline = now_float() + self.timings.call_budget.as_secs_f64();
        let (first_tx, first_rx) = futures::channel::oneshot::channel();
        let pool = self.clone();
        spawn(async move { pool.run_probe(deadline, first_tx).await });
        let first = first_rx
            .await
            .map_err(|_| format!("{}: the Electrum activation probe was abandoned", self.ticker))?;
        if first.is_ok() {
            *self.first_connection_at.lock().unwrap_or_else(|p| p.into_inner()) = Some(now_float());
        }
        first
    }

    /// Judges after the activation probe whether the servers agree about the chain (CRD ch.38 R38.6.4o item 12,
    /// D38.6.4o.10). It waits, up to the activation window after the first connection, until every connected server
    /// has answered its header request and every comparison has ended, and judges on what arrived: a server that has
    /// not answered by then is not judged. With the tip checks off it does nothing. On disagreement it returns the
    /// error of the activation, naming every server with a height. A judgment that finds a server far ahead and no
    /// divergence is followed by a re-check of at most the re-check bound (status note of 2026-12-02): the
    /// activation fails at once on a divergence, goes on when the servers do not disagree, and fails at the bound
    /// when a server is still far ahead then.
    pub(super) async fn judge_activation(self: &Arc<Self>) -> Result<(), String> {
        if !self.tip_checks {
            return Ok(());
        }
        let first = self
            .first_connection_at
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .unwrap_or_else(now_float);
        let deadline = first + self.timings.activation_window.as_secs_f64();
        loop {
            let pairs = self.due_comparisons(true);
            if !pairs.is_empty() {
                // The comparisons run as tasks of their own: one that is still running when the window ends is not
                // dropped, it finishes and records its result.
                let done = self.spawn_comparisons(pairs);
                let left = secs_left(deadline).max(self.timings.request.min(Duration::from_millis(200)));
                let _ = done.boxed().timeout(left).await;
            }
            if self.settled() && self.due_comparisons(true).is_empty() {
                break;
            }
            if secs_left(deadline).is_zero() {
                break;
            }
            Timer::sleep(0.01).await;
        }
        // The first judgment. Only a server far ahead starts the re-check.
        if !(self.is_diverged() || self.is_far_ahead_now()) {
            self.update_disagreement();
            return Ok(());
        }
        let bound = now_float() + self.timings.activation_recheck.as_secs_f64();
        loop {
            let (far, diverged) = (self.is_far_ahead_now(), self.is_diverged());
            if diverged || (far && secs_left(bound).is_zero()) {
                let servers = self.live_servers_with_heights();
                let stayed = (!diverged).then(|| self.timings.activation_recheck.as_secs());
                return Err(self.disagreement_text_with(&servers, true, stayed));
            }
            if !far && (secs_left(bound).is_zero() || (self.settled() && self.due_comparisons(true).is_empty())) {
                self.update_disagreement();
                return Ok(());
            }
            // The comparisons that are due run as tasks of their own; their end is polled, not awaited, so that
            // nothing waits past the bound.
            let pairs = self.due_comparisons(true);
            if !pairs.is_empty() {
                drop(self.spawn_comparisons(pairs));
            }
            Timer::sleep(0.01).await;
        }
    }

    /// Whether every connected server's header request has ended, the probe has ended and no comparison is running.
    fn settled(&self) -> bool {
        self.probe_ended.load(AtomicOrdering::SeqCst)
            && self.comparing.load(AtomicOrdering::SeqCst) == 0
            && self.slots().iter().all(|slot| {
                let state = slot.state();
                state
                    .session
                    .as_ref()
                    .filter(|session| !session.is_closed())
                    .map_or(true, |_| state.header_resolved)
            })
    }

    // ---- the disagreement about the chain (R38.6.4o item 12) ----------------------------------

    /// The servers with an open connection that has a height, in rank order, with their heights.
    fn live_heights(&self) -> Vec<(Arc<ServerSlot>, u64)> {
        self.slots()
            .into_iter()
            .filter_map(|slot| {
                let height = slot
                    .state()
                    .session
                    .as_ref()
                    .filter(|session| !session.is_closed())
                    .and_then(|session| session.headers().tip())?;
                Some((slot, height))
            })
            .collect()
    }

    /// The comparisons that are due now (item 12): two servers more than *T* apart when exactly two heights are known;
    /// at activation, the server at the agreed tip against each server within *T* of it, and, with three or more
    /// heights, against each server more than *T* above it; the pairs of item 7 whose heights have come at least *T*
    /// above the height of the difference. A pair compared within the limit is left out, unless one of its heights
    /// moved by more than *T* since.
    fn due_comparisons(&self, activation: bool) -> Vec<(Arc<ServerSlot>, Arc<ServerSlot>, u64)> {
        let heights = self.live_heights();
        let tolerance = self.tolerance;
        let height_of = |id: usize| {
            heights
                .iter()
                .find(|(slot, _)| slot.id == id)
                .map(|(_, height)| *height)
        };
        let mut wanted: Vec<(usize, usize, u64, bool)> = Vec::new();
        if let [(a, height_a), (b, height_b)] = heights.as_slice() {
            if height_a.abs_diff(*height_b) > tolerance {
                wanted.push((a.id, b.id, common_height(*height_a, *height_b, tolerance), false));
            }
        }
        let plain: Vec<u64> = heights.iter().map(|(_, height)| *height).collect();
        if let (true, Some(tip)) = (activation, agreed_tip(&plain)) {
            if let Some((top, top_height)) = heights.iter().find(|(_, height)| *height == tip) {
                for (slot, height) in &heights {
                    // A server far ahead of the tip is compared too, with three or more heights (status note of
                    // 2026-12-02): at the common height, the tip minus *T*.
                    let near = height.abs_diff(tip) <= tolerance;
                    let far_ahead = heights.len() >= 3 && lead(tip, *height) > tolerance;
                    if slot.id != top.id && (near || far_ahead) {
                        wanted.push((top.id, slot.id, common_height(*top_height, *height, tolerance), false));
                    }
                }
            }
        }
        let now = now_float();
        let limit = self.timings.compare_limit.as_secs_f64();
        let mut state = self.disagreement.lock().unwrap_or_else(|p| p.into_inner());
        // A pair that left the pool for good, or waited too long for its heights, is dropped.
        state.pending.retain(|(a, b, _, noted)| {
            now - noted < PENDING_MAX_AGE_LIMITS * limit
                && [a, b]
                    .iter()
                    .all(|id| self.slot_by_id(**id).map_or(false, |slot| slot.is_usable()))
        });
        for (a, b, at_height, _) in &state.pending {
            if let (Some(height_a), Some(height_b)) = (height_of(*a), height_of(*b)) {
                if height_a >= at_height + tolerance && height_b >= at_height + tolerance {
                    wanted.push((*a, *b, *at_height, true));
                }
            }
        }
        // A pair that was found to differ is compared again at the same height once the limit has passed, so that a
        // resolved fork ends the disagreement state (item 12).
        // A divergence that is not confirmed yet is compared again, at the same height, once the confirmation period
        // has passed since the first comparison that found it (D38.6.4o.15).
        let confirm = self.confirm_period();
        for ((a, b), known) in &state.comparisons {
            if known.diverged {
                match known.diverged_since.filter(|since| known.at - since < confirm) {
                    Some(since) if now >= since + confirm => wanted.push((*a, *b, known.compared_at, true)),
                    Some(_) => (),
                    None => wanted.push((*a, *b, known.compared_at, false)),
                }
            }
        }
        let mut due: Vec<(Arc<ServerSlot>, Arc<ServerSlot>, u64)> = Vec::new();
        for (a, b, at_height, forced) in wanted {
            let key = (a.min(b), a.max(b));
            let (Some(height_a), Some(height_b)) = (height_of(key.0), height_of(key.1)) else {
                continue;
            };
            let recent = state.comparisons.get(&key).map_or(false, |known| {
                now - known.at < limit
                    && known.heights.0.abs_diff(height_a) <= tolerance
                    && known.heights.1.abs_diff(height_b) <= tolerance
            });
            let unanswered = state.unanswered.get(&key).map_or(false, |at| now - at < limit);
            if (recent && !forced)
                || unanswered
                || state.in_flight.contains(&key)
                || due.iter().any(|(x, y, _)| (x.id.min(y.id), x.id.max(y.id)) == key)
            {
                continue;
            }
            if let (Some((slot_a, _)), Some((slot_b, _))) = (
                heights.iter().find(|(slot, _)| slot.id == a),
                heights.iter().find(|(slot, _)| slot.id == b),
            ) {
                due.push((slot_a.clone(), slot_b.clone(), at_height));
            }
        }
        due
    }

    /// Asks both servers, with one directed request each, for the header at `height` and compares the base headers
    /// ([`same_block`]): `Some(true)` when they name the same block, `None` when either server did not answer with a
    /// readable header within the request bound (it is not judged).
    async fn compare_pair(self: &Arc<Self>, a: &ServerSlot, b: &ServerSlot, height: u64) -> Option<bool> {
        let request = |slot: &ServerSlot| {
            let request = JsonRpcRequestEnum::Single(JsonRpcRequest {
                jsonrpc: "2.0".into(),
                id: self.fresh_request_id(),
                method: "blockchain.block.header".into(),
                params: vec![json::json!(height)],
            });
            let pool = self.clone();
            let addr = slot.addr.clone();
            async move { pool.route_directed(request, &addr).await }
        };
        let (answer_a, answer_b) = futures::future::join(request(a), request(b)).await;
        let header = |answer: Result<(JsonRpcRemoteAddr, JsonRpcResponseEnum), String>| match answer {
            Ok((_, JsonRpcResponseEnum::Single(single))) if single.error.is_null() => {
                single.result.as_str().and_then(|hex| hex::decode(hex).ok())
            },
            _ => None,
        };
        Some(same_block(&header(answer_a)?, &header(answer_b)?))
    }

    /// Starts the comparisons of `pairs` as a task and returns the signal that it has ended. The pairs count as in
    /// flight at once, so that nothing starts them a second time.
    fn spawn_comparisons(
        self: &Arc<Self>,
        pairs: Vec<(Arc<ServerSlot>, Arc<ServerSlot>, u64)>,
    ) -> futures::channel::oneshot::Receiver<()> {
        {
            let mut state = self.disagreement.lock().unwrap_or_else(|p| p.into_inner());
            for (a, b, _) in &pairs {
                state.in_flight.insert((a.id.min(b.id), a.id.max(b.id)));
            }
        }
        let (done_tx, done_rx) = futures::channel::oneshot::channel();
        let pool = self.clone();
        spawn(async move {
            pool.clone().run_comparisons(pairs).await;
            pool.update_disagreement();
            let _ = done_tx.send(());
        });
        done_rx
    }

    /// Runs the comparisons of `pairs` at once and records each result (item 12). A pair whose servers did not answer
    /// records nothing and stays pending, to be tried again after the comparison limit; so does one whose connection
    /// closed meanwhile.
    async fn run_comparisons(self: Arc<Self>, pairs: Vec<(Arc<ServerSlot>, Arc<ServerSlot>, u64)>) {
        let runs = pairs.into_iter().map(|(a, b, height)| {
            let pool = self.clone();
            async move {
                let _counting = ComparingGuard::new(&pool);
                let same = pool.compare_pair(&a, &b, height).await;
                (a, b, height, same)
            }
        });
        for (a, b, height, same) in join_all(runs).await {
            let key = (a.id.min(b.id), a.id.max(b.id));
            let heights = self.live_heights();
            let height_of = |id: usize| heights.iter().find(|(slot, _)| slot.id == id).map(|(_, h)| *h);
            let mut state = self.disagreement.lock().unwrap_or_else(|p| p.into_inner());
            state.in_flight.remove(&key);
            let Some(same) = same else {
                state.unanswered.insert(key, now_float());
                continue;
            };
            state.unanswered.remove(&key);
            let (Some(height_low), Some(height_high)) = (height_of(key.0), height_of(key.1)) else {
                continue;
            };
            let at = now_float();
            let diverged_since = match (same, state.comparisons.get(&key)) {
                (true, _) => None,
                (false, Some(known)) if known.diverged => known.diverged_since.or(Some(known.at)),
                (false, _) => Some(at),
            };
            state.comparisons.insert(key, Comparison {
                at,
                heights: (height_low, height_high),
                compared_at: height,
                diverged: !same,
                diverged_since,
            });
            state
                .pending
                .retain(|(x, y, at, _)| !((*x.min(y), *x.max(y)) == key && *at == height));
        }
    }

    /// Runs the comparisons that are due after the activation, then judges the state again.
    async fn run_due_comparisons(self: &Arc<Self>) {
        let pairs = self.due_comparisons(false);
        if !pairs.is_empty() {
            let _ = self.spawn_comparisons(pairs).await;
        }
        self.update_disagreement();
    }

    /// The servers with a height, in rank order with their heights, when the coin's servers disagree about the chain:
    /// a server is far ahead of the agreed tip, or a comparison found different headers (item 12).
    fn disagreement_servers(&self) -> Option<Vec<(String, u64)>> {
        (self.is_far_ahead_now() || self.is_diverged()).then(|| self.live_servers_with_heights())
    }

    /// The servers with an open connection that has a height, in rank order, with their labels and heights.
    fn live_servers_with_heights(&self) -> Vec<(String, u64)> {
        self.live_heights()
            .iter()
            .map(|(slot, height)| (slot.label.clone(), *height))
            .collect()
    }

    /// Whether, with three or more heights, a server is far ahead of the agreed tip (item 12).
    fn is_far_ahead_now(&self) -> bool {
        if !self.tip_checks {
            return false;
        }
        let plain: Vec<u64> = self.live_heights().iter().map(|(_, height)| *height).collect();
        is_far_ahead(&plain, self.tolerance)
    }

    /// Whether a comparison found different headers between two servers that are both connected (item 12).
    fn is_diverged(&self) -> bool {
        if !self.tip_checks {
            return false;
        }
        let heights = self.live_heights();
        let state = self.disagreement.lock().unwrap_or_else(|p| p.into_inner());
        state.comparisons.iter().any(|((a, b), known)| {
            known.diverged
                && heights.iter().any(|(slot, _)| slot.id == *a)
                && heights.iter().any(|(slot, _)| slot.id == *b)
        })
    }

    /// The number of confirmation wakes scheduled so far (tests only).
    #[cfg(test)]
    pub(super) fn confirm_wakes(&self) -> usize { self.confirm_wakes.load(AtomicOrdering::SeqCst) }

    /// The confirmation period of a disagreement after activation (D38.6.4o.15): two block times, and at least the
    /// floor.
    pub(super) fn confirm_period(&self) -> f64 {
        let blocks = self.block_interval.map_or(0., |interval| 2. * interval.as_secs_f64());
        blocks.max(self.timings.confirm_floor.as_secs_f64())
    }

    /// Like [`Self::disagreement_servers`], for the state after activation (D38.6.4o.15): a server far ahead counts
    /// once it has been seen far ahead for the confirmation period with no look in between that found none, and a
    /// divergence once a comparison at least the confirmation period after the first one that found it still finds
    /// it. While a condition waits for its confirmation, a wake is scheduled for the end of its period.
    fn confirmed_disagreement_servers(&self) -> Option<Vec<(String, u64)>> {
        if !self.tip_checks {
            return None;
        }
        let heights = self.live_heights();
        let plain: Vec<u64> = heights.iter().map(|(_, height)| *height).collect();
        let now = now_float();
        let confirm = self.confirm_period();
        let far = is_far_ahead(&plain, self.tolerance);
        let live = |id: usize| heights.iter().any(|(slot, _)| slot.id == id);
        let (confirmed, wake_at) = {
            let mut state = self.disagreement.lock().unwrap_or_else(|p| p.into_inner());
            if far {
                state.far_since.get_or_insert(now);
            } else {
                state.far_since = None;
            }
            let mut wake_at: Option<f64> = None;
            let mut note_wake = |at: f64| wake_at = Some(wake_at.map_or(at, |earlier: f64| earlier.min(at)));
            let far_confirmed = match state.far_since {
                Some(since) if now - since >= confirm => true,
                Some(since) => {
                    note_wake(since + confirm);
                    false
                },
                None => false,
            };
            let mut diverged_confirmed = false;
            for ((a, b), known) in &state.comparisons {
                if !known.diverged || !live(*a) || !live(*b) {
                    continue;
                }
                // Only a period end still to come is woken for. A pair past its period end is started by the
                // comparisons that `update_disagreement` asks for, or, when its re-comparison went unanswered, after the
                // comparison limit like any unanswered pair; a wake for a past time would only repeat itself.
                // A divergence counts as confirmed against the current period: should the period grow (a new block
                // time), a pair confirmed under the old one waits for the new one.
                match known.diverged_since {
                    Some(since) if known.at - since < confirm => {
                        if since + confirm > now {
                            note_wake(since + confirm);
                        }
                    },
                    _ => diverged_confirmed = true,
                }
            }
            // One wake per period end: a later call does not schedule a second one for the same or a later time.
            let scheduled = state.confirm_wake_at.filter(|at| *at > now);
            let wake_at = wake_at.filter(|at| scheduled.map_or(true, |scheduled| *at < scheduled));
            if let Some(at) = wake_at {
                state.confirm_wake_at = Some(at);
            }
            (far_confirmed || diverged_confirmed, wake_at)
        };
        if let Some(at) = wake_at {
            #[cfg(test)]
            self.confirm_wakes.fetch_add(1, AtomicOrdering::SeqCst);
            let trigger = self.trigger_tx.clone();
            spawn(async move {
                Timer::sleep((at - now_float()).max(0.) + 0.01).await;
                let _ = trigger.unbounded_send(Wake::Compare);
            });
        }
        confirmed.then(|| {
            heights
                .iter()
                .map(|(slot, height)| (slot.label.clone(), *height))
                .collect()
        })
    }

    /// The error text of item 12: `activation` gives the text of the failed activation, otherwise the text of the
    /// refusals and the ERROR line.
    fn disagreement_text(&self, servers: &[(String, u64)], activation: bool) -> String {
        self.disagreement_text_with(servers, activation, None)
    }

    /// Like [`Self::disagreement_text`]; `stayed` is the re-check bound in whole seconds when a server stayed far ahead
    /// for that long (status note of 2026-12-02).
    fn disagreement_text_with(&self, servers: &[(String, u64)], activation: bool, stayed: Option<u64>) -> String {
        let list = servers
            .iter()
            .map(|(label, height)| format!("{label} at {height}"))
            .join(", ");
        let tail = if activation {
            "The node cannot tell which one is right; check the servers or remove the wrong ones from the coin's list"
        } else {
            "New orders, swaps and withdrawals are refused until they agree again; remove the servers that follow the other chain from the coin's list, or activate the coin again with servers that agree"
        };
        let stayed = stayed.map_or(String::new(), |secs| {
            format!(
                "; a server stayed more than {} blocks ahead for {} s",
                self.tolerance, secs
            )
        });
        format!(
            "{}: the Electrum servers disagree about the chain ({}; tolerance {} blocks{}). {}",
            self.ticker, list, self.tolerance, stayed, tail
        )
    }

    /// Judges the disagreement state anew and logs each entry (ERROR) and exit (WARN) once (item 9, item 12); asks for
    /// the comparisons that are due.
    fn update_disagreement(&self) {
        if !self.tip_checks {
            return;
        }
        let now = self
            .confirmed_disagreement_servers()
            .map(|servers| self.disagreement_text(&servers, false));
        let (entered, left) = {
            let mut state = self.disagreement.lock().unwrap_or_else(|p| p.into_inner());
            let was = state.current.is_some();
            state.current = now.clone();
            (!was && now.is_some(), was && now.is_none())
        };
        if let (true, Some(text)) = (entered, &now) {
            error!("{}", text);
        }
        if left {
            warn!("{}: the Electrum servers agree about the chain again", self.ticker);
        }
        if self.comparing.load(AtomicOrdering::SeqCst) == 0 && !self.due_comparisons(false).is_empty() {
            let _ = self.trigger_tx.unbounded_send(Wake::Compare);
        }
    }

    /// The error text while the coin is in the disagreement state, `None` otherwise (item 12). Used to refuse new
    /// orders, new swaps and withdrawals.
    pub(super) fn chain_disagreement(&self) -> Option<String> {
        self.update_disagreement();
        self.disagreement
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .current
            .clone()
    }

    /// The tip of the server that answered a listing from `addr`, when that answer may serve the absence rule of the
    /// history collectors (CRD ch.38 §38.5C, D38.5C.1 status note): the server is a maintained connection, is up to
    /// date at this moment (R38.6.4o item 4), reports a tip, and the coin is not in the disagreement state (item 12).
    /// `None` otherwise. The state is judged anew, as a routed request judges it.
    pub(super) fn listing_tip_of(&self, addr: &str) -> Option<u64> {
        let states = self.refresh_out_of_date();
        let disagreement = self.chain_disagreement().is_some();
        let slot = self.slot_by_addr(addr)?;
        let up_to_date = states
            .iter()
            .find(|(other, _)| other.id == slot.id)
            .map(|(_, state)| state.is_none());
        qualifying_listing_tip(disagreement, up_to_date, Self::tip_height(&slot))
    }

    /// Notes the pairs of a measurement round that answered different base headers at one height (item 7).
    fn note_header_differences(&self, round: &[RoundServer]) { self.add_pending(header_differences(round)); }

    /// Notes the pairs of maintained connections whose last header, from the answer to the header request or from a
    /// notification, is at one height with a different base header ([`same_block`], item 7). The comparison follows once both are at least
    /// *T* above that height.
    fn note_same_height_differences(&self) {
        if !self.tip_checks {
            return;
        }
        let headers: Vec<(usize, u64, Vec<u8>)> = self
            .maintained_slots()
            .iter()
            .filter_map(|slot| {
                let (height, bytes) = slot.state().session.as_ref()?.headers().last_header()?;
                Some((slot.id, height, bytes))
            })
            .collect();
        let mut pairs = Vec::new();
        for (i, (id_a, height_a, bytes_a)) in headers.iter().enumerate() {
            for (id_b, height_b, bytes_b) in headers.iter().skip(i + 1) {
                if height_a == height_b && !same_block(bytes_a, bytes_b) {
                    pairs.push((*id_a, *id_b, *height_a));
                }
            }
        }
        self.add_pending(pairs);
    }

    /// Adds `pairs`, each two server ids and a height, to the comparisons that wait for their heights (item 7).
    fn add_pending(&self, pairs: Vec<(usize, usize, u64)>) {
        let now = now_float();
        let mut state = self.disagreement.lock().unwrap_or_else(|p| p.into_inner());
        for (a, b, height) in pairs {
            // At most one entry per pair: the first difference found waits for its heights, and a difference found
            // later at the tip, when the tip has moved on, does not replace it.
            let key = (a.min(b), a.max(b));
            if !state.pending.iter().any(|(x, y, _, _)| (*x, *y) == key) {
                state.pending.push((key.0, key.1, height, now));
            }
        }
    }

    async fn run_probe(
        self: Arc<Self>,
        deadline: f64,
        first_tx: futures::channel::oneshot::Sender<Result<(), String>>,
    ) {
        /// What one step of the probe produced: a connection attempt ended, or (under a measured order) the
        /// header request over an established connection did.
        enum ProbeStep {
            Connected(Arc<ServerSlot>, bool, Result<(Arc<Session>, bool), String>),
            Measured(Arc<ServerSlot>, Arc<Session>, Option<Measurement>),
        }

        /// Where the rounds of the probe stand (CRD ch.64 R64.8 item 2).
        enum Rounds {
            /// The next round, the one of this number, begins at this time (seconds since the epoch).
            Begins(usize, f64),
            /// The round of this number runs until this time, or until the attempts begun in it have ended.
            Runs(usize, f64, HashSet<usize>),
            /// No further round begins.
            Over,
        }

        let mut first_tx = Some(first_tx);
        // The release runs also when the probe is dropped before it ends: a connection a step found open counts the
        // probe as one of its owners (status note of 2026-12-14 before R38.6.4g, item (c)).
        let release_guard = ReleaseOpenedOnDrop::new(&self);
        let opened = release_guard.opened.clone();
        let mut failures = Failures::default();
        let budget = self.timings.call_budget;
        let measuring = self.measuring();
        let started = now_float();
        // Every server that can be connected at all, also one that is left out: the rounds ask each of them again.
        let servers: Vec<Arc<ServerSlot>> = self
            .slots()
            .into_iter()
            .filter(|slot| slot.removed_reason().is_none())
            .collect();
        let attempt = |slot: Arc<ServerSlot>| {
            let (pool, opened) = (self.clone(), opened.clone());
            async move {
                // The probe connects whatever the suspensions; a server that was suspended is not eligible
                // in the round (R38.6.4l item 4, D38.6.4l.8).
                let was_suspended = slot.is_suspended(started);
                // Each attempt is bounded by its establishment bound, which the establishment itself
                // enforces, and by what remains of the call budget.
                let result = match pool
                    .ensure_connected(&slot, Some(&opened), ConnectFor::Activation(started))
                    .boxed()
                    .timeout(secs_left(deadline))
                    .await
                {
                    Ok(result) => result,
                    Err(_) => Err(format!(
                        "no connection within the call's time budget of {:.0} s",
                        budget.as_secs_f64()
                    )),
                };
                ProbeStep::Connected(slot, was_suspended, result)
            }
            .boxed()
        };
        let mut steps: FuturesUnordered<BoxFuture<'static, ProbeStep>> = FuturesUnordered::new();
        // The servers with a connection attempt running, whichever round began it.
        let mut connecting: HashSet<usize> = HashSet::new();
        let mut rounds = Rounds::Begins(1, started);
        let mut measurements = Vec::new();
        loop {
            let now = now_float();
            let no_server_left = || servers.iter().all(|slot| slot.resource_hold_left(now).is_some());
            let wake_at = match &rounds {
                Rounds::Begins(round, _) if *round > 1 && connecting.is_empty() && no_server_left() => {
                    rounds = Rounds::Over;
                    continue;
                },
                Rounds::Begins(round, at) if now >= *at => {
                    // A server whose attempt still runs is not asked a second time beside it, and a later round asks
                    // none that is on hold after a resource refusal.
                    let round = *round;
                    let asked: Vec<Arc<ServerSlot>> = servers
                        .iter()
                        .filter(|slot| !connecting.contains(&slot.id))
                        .filter(|slot| round == 1 || slot.resource_hold_left(now).is_none())
                        .cloned()
                        .collect();
                    let ids: HashSet<usize> = asked.iter().map(|slot| slot.id).collect();
                    connecting.extend(&ids);
                    steps.extend(asked.into_iter().map(&attempt));
                    rounds = Rounds::Runs(round, now + self.timings.probe_round.as_secs_f64(), ids);
                    continue;
                },
                Rounds::Runs(round, until, attempts) if now >= *until || attempts.is_empty() => {
                    let next_at = now + self.timings.probe_pause.as_secs_f64();
                    rounds = if *round < PROBE_ROUNDS && next_at < deadline {
                        Rounds::Begins(round + 1, next_at)
                    } else {
                        Rounds::Over
                    };
                    continue;
                },
                Rounds::Begins(_, at) | Rounds::Runs(_, at, _) => Some(*at),
                Rounds::Over => None,
            };
            let step = match wake_at {
                None => match steps.next().await {
                    Some(step) => step,
                    None => break,
                },
                // A pause between two rounds in which no attempt runs.
                Some(at) if steps.is_empty() => {
                    Timer::sleep(at - now).await;
                    continue;
                },
                Some(at) => match select_future(steps.next(), Box::pin(Timer::sleep(at - now))).await {
                    EitherFuture::Left((Some(step), _)) => step,
                    _ => continue,
                },
            };
            if let ProbeStep::Connected(slot, _, result) = &step {
                connecting.remove(&slot.id);
                if let Rounds::Runs(_, _, attempts) = &mut rounds {
                    attempts.remove(&slot.id);
                }
                if let Ok((session, _)) = result {
                    // The first success ends the wait: no further round begins, and what happens to the connection from
                    // now on is an exchange of its own.
                    rounds = Rounds::Over;
                    let mut state = slot.state();
                    if state.session.as_ref().map(|held| held.id()) == Some(session.id()) {
                        state.session_since = now_float();
                    }
                }
            }
            match step {
                ProbeStep::Connected(slot, was_suspended, Ok((session, _))) => {
                    if measuring.is_some() {
                        // The server is offered to the set as it connects, as under `random` (R38.6.4k-R item 3,
                        // D38.6.4l.2), so the set is never empty when the build returns. The header request of
                        // the activation round follows on the same connection and is part of this server's
                        // attempt (R38.6.4l item 2). A server that does not join now is offered again when it has
                        // been answered, and released then, so that it is measured all the same.
                        slot.state().probing = true;
                        if self.would_join(&slot) {
                            self.join_maintained(&slot, &session);
                        }
                        if let Some(first_tx) = first_tx.take() {
                            let _ = first_tx.send(Ok(()));
                        }
                        let pool = self.clone();
                        steps.push(
                            async move {
                                let timeout = pool.timings.request.min(secs_left(deadline));
                                let measured = pool
                                    .header_measurement(&slot, &session, true, timeout)
                                    .boxed()
                                    .timeout(secs_left(deadline))
                                    .await
                                    .ok()
                                    .and_then(Result::ok)
                                    .map(|answer| Measurement {
                                        id: slot.id,
                                        latency_ms: answer.latency_ms,
                                        height: answer.height,
                                        header: answer.header,
                                        suspended: was_suspended,
                                    });
                                ProbeStep::Measured(slot, session, measured)
                            }
                            .boxed(),
                        );
                    } else {
                        self.offer_probed(&slot, &session);
                        if let Some(first_tx) = first_tx.take() {
                            let _ = first_tx.send(Ok(()));
                        }
                    }
                },
                ProbeStep::Connected(slot, _, Err(e)) => failures.record(&slot.label, e),
                ProbeStep::Measured(slot, session, measurement) => {
                    slot.state().probing = false;
                    let latency_ms = measurement.as_ref().map(|m| m.latency_ms);
                    measurements.extend(measurement);
                    self.offer_probed(&slot, &session);
                    // The answer to the header request is the first sample of a session that joined only now
                    // (R38.6.4a item 7); one that joined earlier has it already.
                    if let Some(latency_ms) = latency_ms {
                        self.record_first_sample(&slot, session.id(), latency_ms);
                    }
                },
            }
        }
        drop(steps);
        // A connection that is established after this point is released at once.
        drop(release_guard);
        if let Some(mode) = measuring {
            // The measured rank takes effect when the probe ends (R38.6.4l item 5, D38.6.4l.2).
            self.rank_activation_round(mode, measurements);
        }
        self.probe_ended.store(true, AtomicOrdering::SeqCst);
        if let Some(first_tx) = first_tx.take() {
            // The servers removed before any connection follow the servers tried, in the listed order (status note
            // of 2026-12-12 after R38.6.4k-R, item (c)); without such a server the text is as before.
            let refused = self.refused_before_connection();
            let not_used = if refused.is_empty() {
                String::new()
            } else {
                let servers: Vec<String> = refused
                    .iter()
                    .map(|(label, reason)| format!("{label}: {reason}"))
                    .collect();
                format!("; not used ({}): {}", refused.len(), servers.join("; "))
            };
            let _ = first_tx.send(Err(failures.describe_as(
                &self.ticker,
                "no Electrum server could be connected",
                &not_used,
            )));
        }
    }

    /// The rank after the activation round: the measured servers are ranked by the order of `mode` and the rest
    /// follow in random order (R38.6.4l items 4 and 5). Nothing changes when no server was measured.
    fn rank_activation_round(&self, mode: Measuring, measurements: Vec<Measurement>) {
        if measurements.is_empty() {
            return;
        }
        let best = measurements.iter().map(|m| m.latency_ms).fold(f64::INFINITY, f64::min);
        self.measure_state().activation_best_ms = Some(best);
        for m in &measurements {
            if let Some(slot) = self.slot_by_id(m.id) {
                slot.state().quality.activation_ms = Some(m.latency_ms);
            }
        }
        let round = self.round_servers(&measurements);
        let reported = self.reported_heights();
        self.warn_measured_behind(&round, &reported);
        self.note_header_differences(&round);
        let eligible = eligible_servers(&round, &reported, self.tolerance, self.latency_floor_ms());
        let all: Vec<usize> = self.slots().iter().map(|slot| slot.id).collect();
        let order = self.with_draw(|draw| rank_after_round(mode, &eligible, &all, draw));
        self.apply_rank(&order);
        debug!(
            "{}: Electrum servers ranked by the activation round ({} measured, {} eligible): {}",
            self.ticker,
            measurements.len(),
            eligible.len(),
            self.slots()
                .iter()
                .map(|slot| slot.label.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        // The set was formed under the uniform draw; a pass lets the measured rank reach it.
        self.trigger();
    }

    // ---- the measured order (R38.6.4l) --------------------------------------------------------

    fn measuring(&self) -> Option<Measuring> { self.order.measuring() }

    fn measure_state(&self) -> std::sync::MutexGuard<'_, MeasureState> {
        self.measure.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Runs `f` with the pool's source of random numbers.
    fn with_draw<T>(&self, f: impl FnOnce(Draw) -> T) -> T {
        let mut draw = self.draw.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&mut **draw)
    }

    #[cfg(test)]
    pub(super) fn set_draw_for_test(&self, draw: impl FnMut() -> f64 + Send + 'static) {
        *self.draw.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Box::new(draw);
    }

    /// Wakes the loop that watches for poor connections (R38.6.4l item 7). Nothing under `random` and `listed`.
    fn signal_measure(&self) {
        if self.measuring().is_some() {
            let _ = self.measure_tx.unbounded_send(());
        }
    }

    fn latency_floor_ms(&self) -> f64 { self.timings.latency_floor.as_secs_f64() * 1000. }

    /// The height each maintained connection currently reports, by server id (D38.6.4l.3, R38.6.4o item 2): one
    /// height per server, for the agreed tip of a measurement round.
    fn reported_heights(&self) -> Vec<(usize, u64)> {
        self.maintained_slots()
            .iter()
            .filter_map(|slot| {
                let height = slot.state().session.as_ref()?.headers().tip()?;
                Some((slot.id, height))
            })
            .collect()
    }

    /// For each measured server of a round whose lag or lead to the round's agreed tip is more than the tolerance,
    /// one WARN line, the *behind* or the *ahead* one (R38.6.4o item 9).
    fn warn_measured_behind(&self, round: &[RoundServer], reported: &[(usize, u64)]) {
        let Some(tip) = round_agreed_tip(round, reported) else {
            return;
        };
        for server in round {
            let Some(m) = &server.measurement else { continue };
            let behind = lag(tip, m.height);
            let ahead = lead(tip, m.height);
            let Some(slot) = self.slot_by_id(server.id) else {
                continue;
            };
            if behind > self.tolerance {
                warn!(
                    "{}: Electrum server {} is at {}, {} blocks behind the other servers (their tip is {})",
                    self.ticker, slot.label, m.height, behind, tip
                );
            } else if ahead > self.tolerance {
                warn!(
                    "{}: Electrum server {} is at {}, {} blocks ahead of the other servers (their tip is {})",
                    self.ticker, slot.label, m.height, ahead, tip
                );
            }
        }
    }

    /// Every server of the pool as a measurement round sees it.
    fn round_servers(&self, measurements: &[Measurement]) -> Vec<RoundServer> {
        let now = now_float();
        self.slots()
            .iter()
            .map(|slot| {
                let state = slot.state();
                RoundServer {
                    id: slot.id,
                    removed: state.removed.is_some(),
                    poor_demoted: state.quality.is_poor_demoted(now),
                    measurement: measurements.iter().find(|m| m.id == slot.id).cloned(),
                }
            })
            .collect()
    }

    /// Gives the servers the ranks of `order`, which lists every server id from the highest rank down.
    fn apply_rank(&self, order: &[usize]) {
        let servers = self.servers.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        debug_assert_eq!(order.len(), servers.len());
        for (rank, id) in order.iter().enumerate() {
            if let Some(slot) = servers.get(*id) {
                slot.rank.store(rank, AtomicOrdering::Relaxed);
            }
        }
    }

    /// The header request of a measurement or of a joining connection (R38.6.4l items 2 and 6, R38.6.4o item 3) over
    /// `session`, answered within `timeout`: the round trip in milliseconds, the height of the answered tip and the
    /// header bytes the answer carried. Without a usable answer it gives the reason (CRD ch.64 R64.3), with which the
    /// caller releases a connection of its own. A request that fails closes a connection the slot holds (`stored`), as
    /// any failed request does (R38.6.4f item 1).
    async fn header_measurement(
        &self,
        slot: &ServerSlot,
        session: &Session,
        stored: bool,
        timeout: Duration,
    ) -> Result<HeaderAnswer, FailureReason> {
        let request = JsonRpcRequestEnum::Single(JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: self.fresh_request_id(),
            method: "blockchain.headers.subscribe".into(),
            params: vec![],
        });
        let started = now_float();
        let response = match session.request(&request, timeout).await {
            Ok(response) => response,
            Err(e) => {
                debug!("{}: measuring {} failed: {}", self.ticker, slot.label, e);
                let reason = no_answer_reason(started, timeout);
                if stored {
                    self.close_slot_session(slot, session, SessionEnd::Failed(reason));
                }
                slot.state().header_resolved = true;
                return Err(reason);
            },
        };
        let latency_ms = (now_float() - started) * 1000.;
        if self.note_resource_refusal(slot, session, &response, stored) {
            slot.state().header_resolved = true;
            // The refusal is counted already, and the connection has ended with it.
            return Err(FailureReason::Unreachable);
        }
        let answer = match response {
            JsonRpcResponseEnum::Single(single) if single.error.is_null() => {
                single.result["height"].as_u64().map(|height| HeaderAnswer {
                    latency_ms,
                    height,
                    header: single.result["hex"]
                        .as_str()
                        .and_then(|hex| hex::decode(hex).ok())
                        .filter(|bytes| !bytes.is_empty()),
                })
            },
            _ => None,
        };
        // The answer is the connection's height; the connections are judged again (R38.6.4o item 4). Over a
        // maintained connection the round trip is a sample of the smoothed latency (R38.6.4a item 7).
        if stored && answer.is_some() {
            self.record_sample(slot, session.id(), latency_ms);
        }
        if answer.is_some() {
            // The connection now receives header notifications, which the watch for poor connections counts.
            self.signal_measure();
        }
        slot.state().header_resolved = true;
        self.note_same_height_differences();
        self.refresh_out_of_date();
        answer.ok_or(FailureReason::ServerError)
    }

    /// Records `sample_ms` as the first sample of the maintained connection `session_id` of `slot`, when it has none:
    /// the answer to the header request it joined with is a sample (R38.6.4a item 7).
    fn record_first_sample(&self, slot: &ServerSlot, session_id: u64, sample_ms: f64) {
        if slot.state().quality.smoothed.samples() == 0 {
            self.record_sample(slot, session_id, sample_ms);
        }
    }

    /// A request over the maintained connection `session_id` of `slot` took `sample_ms`: a sample of its
    /// smoothed latency (R38.6.4l item 2, R38.6.4a item 7). P2 is judged here (item 6) under a measured order.
    fn record_sample(&self, slot: &ServerSlot, session_id: u64, sample_ms: f64) {
        // The figure is kept under every order (R38.6.4a item 7); P2 is judged only under a measured one.
        let measuring = self.measuring().is_some();
        let best = if measuring {
            self.measure_state().activation_best_ms
        } else {
            None
        };
        let slow = {
            let mut state = slot.state();
            if !state.maintained || state.session.as_ref().map(|session| session.id()) != Some(session_id) {
                return;
            }
            state.quality.smoothed.record(sample_ms);
            measuring
                && is_slow(
                    &state.quality.smoothed,
                    state.quality.reference_ms(),
                    best,
                    self.timings.slow_floor.as_secs_f64() * 1000.,
                )
        };
        if slow {
            self.signal_measure();
        }
    }

    /// A header notification of the height `height` arrived over the connection `session_id` of server `id`
    /// (R38.6.4l items 2 and 6, R38.6.4o item 4): under a measured order the count of P1 with several maintained
    /// connections moves, and the maintained connections are judged again for being out of date.
    fn header_notified(self: &Arc<Self>, id: usize, session_id: u64, height: u64, source: HeaderSource) {
        let Some(slot) = self.slot_by_id(id) else { return };
        self.record_first_reports(now_float());
        if source == HeaderSource::Answer {
            // A header answer moves the connection's height and nothing else (R38.6.4o item 4): the connections are
            // judged again.
            let states = self.refresh_out_of_date();
            self.offer_chain_tip(&slot, session_id, height, &states);
            if self.tip_checks {
                self.signal_measure();
            }
            return;
        }
        self.note_same_height_differences();
        let mut wake = false;
        if self.measuring().is_some() {
            // The heights the maintained connections report, the notifier's own included (the connection took the
            // height before this call), and the agreed tip over them.
            let heights: Vec<u64> = self
                .maintained_slots()
                .iter()
                .filter_map(|slot| slot.state().session.as_ref()?.headers().tip())
                .collect();
            let lagging = is_beyond_tolerance(agreed_tip(&heights), height, self.tolerance);
            let stale = {
                let mut state = slot.state();
                if state.maintained && state.session.as_ref().map(|session| session.id()) == Some(session_id) {
                    state.quality.notified_at = now_float();
                    state.quality.lag_strikes = if lagging { state.quality.lag_strikes + 1 } else { 0 };
                    state.quality.lag_strikes >= 2
                } else {
                    false
                }
            };
            // A notification can end the silence of a connection or make another one stuck (R38.6.4o item 4).
            wake = stale || self.tip_checks;
        }
        let states = self.refresh_out_of_date();
        self.offer_chain_tip(&slot, session_id, height, &states);
        if wake {
            self.signal_measure();
        }
    }

    // ---- the chain view: how the client sees that its chain changed (CRD ch.38 §38.5C amendment) ----------------

    /// Tests: the base headers of the chain view, by height.
    #[cfg(test)]
    pub(super) fn chain_view_for_test(&self) -> BTreeMap<u64, Vec<u8>> {
        self.chain_view.lock().unwrap_or_else(|p| p.into_inner()).snapshot()
    }

    /// Tests: no per-tip check runs or waits.
    #[cfg(test)]
    pub(super) fn chain_check_idle_for_test(&self) -> bool {
        let feed = self.chain_feed.lock().unwrap_or_else(|p| p.into_inner());
        feed.pending.is_none() && !feed.running
    }

    /// A history collector's channel of chain-changed events: one `()` for each change the client sees (item 3).
    pub(super) fn subscribe_chain_changes(&self) -> futures_mpsc::UnboundedReceiver<()> {
        let (tx, rx) = futures_mpsc::unbounded();
        self.chain_subscribers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(tx);
        rx
    }

    /// Whether the connection `session_id` of server `id` may feed the chain view now: it is a maintained connection
    /// that is up to date in `states`, and the coin is not in the disagreement state (item 1).
    fn may_feed_chain_view(&self, id: usize, session_id: u64, states: &[(Arc<ServerSlot>, Option<OutOfDate>)]) -> bool {
        let up_to_date = states
            .iter()
            .any(|(slot, state)| slot.id == id && state.is_none() && Self::session_id_of(slot) == Some(session_id));
        up_to_date
            && self
                .disagreement
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .current
                .is_none()
    }

    fn session_id_of(slot: &ServerSlot) -> Option<u64> { slot.state().session.as_ref().map(|session| session.id()) }

    /// A connection reported the height `height` (a header notification or a header answer). When the connection may
    /// feed the view and the height is above the highest of the view, the per-tip check is started, or queued when one
    /// is running (item 2).
    fn offer_chain_tip(
        self: &Arc<Self>,
        slot: &Arc<ServerSlot>,
        session_id: u64,
        height: u64,
        states: &[(Arc<ServerSlot>, Option<OutOfDate>)],
    ) {
        if !self.tip_checks || !self.may_feed_chain_view(slot.id, session_id, states) {
            return;
        }
        // The header bytes that came with this height; a header shorter than a base header is no UTXO header.
        let Some(base) = slot
            .state()
            .session
            .as_ref()
            .filter(|session| session.id() == session_id)
            .and_then(|session| session.headers().last_header())
            .filter(|(held, bytes)| *held == height && bytes.len() >= BASE_HEADER_LEN)
            .map(|(_, bytes)| base_of(&bytes))
        else {
            return;
        };
        if self.chain_view.lock().unwrap_or_else(|p| p.into_inner()).plan(height) == TipPlan::Nothing {
            return;
        }
        {
            let mut feed = self.chain_feed.lock().unwrap_or_else(|p| p.into_inner());
            feed.pending = Some(TipReport {
                session_id,
                server: slot.id,
                addr: slot.addr.clone(),
                height,
                base,
            });
            if feed.running {
                return;
            }
            feed.running = true;
        }
        let pool = self.clone();
        spawn(async move { pool.run_chain_checks().await });
    }

    /// Runs the per-tip checks one after the other until no report waits.
    async fn run_chain_checks(self: Arc<Self>) {
        loop {
            let next = {
                let mut feed = self.chain_feed.lock().unwrap_or_else(|p| p.into_inner());
                match feed.pending.take() {
                    Some(report) => report,
                    None => {
                        feed.running = false;
                        return;
                    },
                }
            };
            self.check_chain(next).await;
        }
    }

    /// Whether the connection of `report` may still feed the view, judged anew (the state can change while a request
    /// is out).
    fn chain_report_still_feeds(&self, report: &TipReport) -> bool {
        let states = self.refresh_out_of_date();
        self.may_feed_chain_view(report.server, report.session_id, &states)
    }

    /// The base headers of the heights `from .. from + count`, asked of the server at `addr` one by one: one
    /// `blockchain.block.header` request for each height, all sent as one directed batch (R38.6.4g; a lone request
    /// when `count` is 1). Each answer is matched to its height by the request id. The base header of a height is
    /// the first 80 bytes of its answer. `None` when the batch failed or was not answered within the request bound,
    /// the number of answers is not `count`, or an answer is an error, not a hex string, or shorter than a base
    /// header: nothing is concluded from it.
    async fn directed_base_headers(self: &Arc<Self>, addr: &str, from: u64, count: u64) -> Option<Vec<Vec<u8>>> {
        if count == 0 {
            return None;
        }
        let requests: Vec<JsonRpcRequest> = (from..from.checked_add(count)?)
            .map(|height| JsonRpcRequest {
                jsonrpc: "2.0".into(),
                id: self.fresh_request_id(),
                method: "blockchain.block.header".into(),
                params: vec![json::json!(height)],
            })
            .collect();
        let ids: Vec<String> = requests.iter().map(|request| request.id.clone()).collect();
        let request = match requests.as_slice() {
            [single] => JsonRpcRequestEnum::Single(single.clone()),
            _ => JsonRpcRequestEnum::new_batch(requests),
        };
        let (_, response) = self.route_directed(request, addr).await.ok()?;
        let answers: Vec<JsonRpcResponse> = match response {
            JsonRpcResponseEnum::Single(single) => vec![single],
            JsonRpcResponseEnum::Batch(batch) => batch.into_iter().collect(),
        };
        if answers.len() as u64 != count {
            return None;
        }
        ids.iter()
            .map(|id| {
                let answer = answers.iter().find(|answer| answer.id == *id)?;
                if !answer.error.is_null() {
                    return None;
                }
                let header = hex::decode(answer.result.as_str()?).ok()?;
                (header.len() >= BASE_HEADER_LEN).then(|| base_of(&header))
            })
            .collect()
    }

    /// The per-tip check of the chain view (item 2) for the tip of `report`.
    async fn check_chain(self: &Arc<Self>, report: TipReport) {
        let plan = self
            .chain_view
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .plan(report.height);
        let (from, count) = match plan {
            TipPlan::Nothing => return,
            TipPlan::Restart => {
                if self.chain_report_still_feeds(&report) {
                    self.chain_view
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .restart(report.height, report.base);
                }
                return;
            },
            TipPlan::Request { from, count } => (from, count),
        };
        let Some(mut headers) = self.directed_base_headers(&report.addr, from, count).await else {
            return;
        };
        if !self.chain_report_still_feeds(&report) {
            return;
        }
        let (differs, lowest) = {
            let view = self.chain_view.lock().unwrap_or_else(|p| p.into_inner());
            (view.lowest_difference(from, &headers).is_some(), view.lowest())
        };
        headers.push(report.base.clone());
        if !differs {
            self.chain_view
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .extend(from, headers);
            return;
        }
        // The chain changed: one more request over the whole view finds the lowest height that differs.
        let Some(low) = lowest else { return };
        let Some(mut whole) = self.directed_base_headers(&report.addr, low, report.height - low).await else {
            return;
        };
        if !self.chain_report_still_feeds(&report) {
            return;
        }
        whole.push(report.base);
        let first = {
            let mut view = self.chain_view.lock().unwrap_or_else(|p| p.into_inner());
            // The server may have changed its answer meanwhile: then nothing is concluded.
            let Some(first) = view.lowest_difference(low, &whole) else {
                return;
            };
            view.replace(low, whole);
            first
        };
        if first == low {
            warn!(
                "{}: the Electrum servers report a reorganization of the chain at or below height {}",
                self.ticker, first
            );
        } else {
            warn!(
                "{}: the Electrum servers report a reorganization of the chain from height {}",
                self.ticker, first
            );
        }
        self.chain_subscribers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|subscriber| subscriber.unbounded_send(()).is_ok());
    }

    /// The time without a header notification that makes a lone connection stale (R38.6.4l item 6): the larger of 3
    /// block intervals and 10 minutes.
    fn stale_limit(&self) -> Duration { stale_limit(self.block_interval, self.timings.stale_floor) }

    /// The time another connection's higher height may stand unreached before a connection among several is stuck
    /// (R38.6.4o item 4, amendment of 2026-11-15): the larger of 2 block intervals and 180 s, 10 minutes without a
    /// block interval.
    fn stuck_period(&self) -> Duration {
        stuck_period(self.block_interval, self.timings.stuck_floor, self.timings.stale_floor)
    }

    /// The height the connection of `slot` reports, if it has one.
    fn tip_height(slot: &ServerSlot) -> Option<u64> { slot.state().session.as_ref()?.headers().tip() }

    /// The distinct heights the maintained connections report now, ascending.
    pub(super) fn reported_tips(&self) -> Vec<u64> {
        let heights: std::collections::BTreeSet<u64> = self
            .maintained_slots()
            .iter()
            .filter_map(|slot| Self::tip_height(slot))
            .collect();
        heights.into_iter().collect()
    }

    /// Takes the heights the maintained connections report at `now` into the record of first reports (R38.6.4o item
    /// 4, amendment of 2026-11-15). Called whenever a header answer or notification arrives and a connection joins.
    fn record_first_reports(&self, now: f64) {
        if !self.tip_checks {
            return;
        }
        let heights: Vec<u64> = self
            .maintained_slots()
            .iter()
            .filter_map(|slot| Self::tip_height(slot))
            .collect();
        let mut reports = self.first_reports.lock().unwrap_or_else(|p| p.into_inner());
        note_first_reports(&mut reports, &heights, self.tolerance, now);
    }

    /// Tests: the record of first reports.
    #[cfg(test)]
    pub(super) fn first_reports_for_test(&self) -> BTreeMap<u64, f64> {
        self.first_reports.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// Tests: the out-of-date state of each maintained connection, in priority order, at `now`.
    #[cfg(test)]
    pub(super) fn out_of_date_at_for_test(&self, now: f64) -> Vec<Option<OutOfDate>> {
        self.judge_out_of_date(&self.maintained_slots(), now)
    }

    /// The out-of-date state of each of `maintained` at `now` (R38.6.4o item 4), from the figures at that moment.
    /// With the tip checks off no connection is ever out of date (item 11). Nothing is logged or changed.
    fn judge_out_of_date(&self, maintained: &[Arc<ServerSlot>], now: f64) -> Vec<Option<OutOfDate>> {
        if !self.tip_checks {
            return vec![None; maintained.len()];
        }
        let heights: Vec<Option<u64>> = maintained.iter().map(|slot| Self::tip_height(slot)).collect();
        let reports = self.first_reports.lock().unwrap_or_else(|p| p.into_inner());
        out_of_date_states(&heights, &reports, self.tolerance, self.stuck_period(), now)
    }

    /// Judges the maintained connections anew and logs the states (R38.6.4o items 4 and 9): a stuck state at once,
    /// a behind or ahead state once it has lasted `out_of_date_warn_delay` (a delayed re-check logs it when no
    /// further event arrives), and "up to date again" only when a line for the episode was logged. Returns the
    /// maintained connections in priority order with their states.
    fn refresh_out_of_date(&self) -> Vec<(Arc<ServerSlot>, Option<OutOfDate>)> {
        let maintained = self.maintained_slots();
        let now = now_float();
        let states = self.judge_out_of_date(&maintained, now);
        let delay = self.timings.out_of_date_warn_delay.as_secs_f64();
        let mut recheck = false;
        for (slot, state) in maintained.iter().zip(&states) {
            let kind = state.as_ref().map(OutOfDate::kind);
            let emit = {
                let mut slot_state = slot.state();
                let quality = &mut slot_state.quality;
                let changed = quality.reported_state != kind;
                if changed {
                    quality.reported_state = kind;
                    quality.state_since = now;
                }
                match kind {
                    None => changed && quality.warned.take().is_some(),
                    Some(super::electrum_measure::OutOfDateKind::Stuck) => {
                        if changed {
                            quality.warned = kind;
                        }
                        changed
                    },
                    Some(_) => {
                        let due = quality.warned != kind && now - quality.state_since >= delay;
                        if due {
                            quality.warned = kind;
                        } else if changed && quality.warned != kind {
                            recheck = true;
                        }
                        due
                    },
                }
            };
            if !emit {
                continue;
            }
            match state {
                // The own height is the one the lag or lead was computed from: `lag = tip - height`,
                // `lead = height - tip`.
                Some(OutOfDate::Behind { lag, tip }) => warn!(
                    "{}: Electrum server {} is at {}, {} blocks behind the other servers (their tip is {})",
                    self.ticker,
                    slot.label,
                    tip - lag,
                    lag,
                    tip
                ),
                Some(OutOfDate::Ahead { lead, tip }) => warn!(
                    "{}: Electrum server {} is at {}, {} blocks ahead of the other servers (their tip is {})",
                    self.ticker,
                    slot.label,
                    tip + lead,
                    lead,
                    tip
                ),
                Some(OutOfDate::Stuck { height, reported_secs }) => warn!(
                    "{}: Electrum server {} has not reported block {}, which another server reported {} s ago",
                    self.ticker,
                    slot.label,
                    height,
                    reported_secs.round() as u64
                ),
                None => warn!("{}: Electrum server {} is up to date again", self.ticker, slot.label),
            }
        }
        if recheck {
            // No event may follow a lasting state: one bounded timer judges again after the delay. It holds the
            // pool weakly, so a dropped pool ends it.
            let me = self.me.clone();
            spawn(async move {
                Timer::sleep(delay + 0.05).await;
                if let Some(pool) = me.upgrade() {
                    pool.refresh_out_of_date();
                }
            });
        }
        self.update_disagreement();
        maintained.into_iter().zip(states).collect()
    }

    /// Judges the maintained connections (R38.6.4l item 6) and marks each poor one poor-demoted for the
    /// demotion time from `now`; a connection that is still poor restarts its mark (item 7 step 1). Returns
    /// whether any connection is poor. P1 covers a connection that is behind on two consecutive notifications, one
    /// that is stuck (R38.6.4o item 4) and a lone connection that has gone silent; P2 a slow one.
    pub(super) fn mark_poor_connections(&self, now: f64) -> bool {
        let best_activation = self.measure_state().activation_best_ms;
        let slow_floor_ms = self.timings.slow_floor.as_secs_f64() * 1000.;
        let limit = self.stale_limit().as_secs_f64();
        let maintained = self.maintained_slots();
        let states = self.judge_out_of_date(&maintained, now);
        let notifying = maintained
            .iter()
            .filter(|slot| {
                slot.state()
                    .session
                    .as_ref()
                    .map_or(false, |s| s.headers().is_notifying())
            })
            .count();
        let mut any = false;
        for (slot, out_of_date) in maintained.iter().zip(states) {
            let mut state = slot.state();
            let receives = state.session.as_ref().map_or(false, |s| s.headers().is_notifying());
            let slow = is_slow(
                &state.quality.smoothed,
                state.quality.reference_ms(),
                best_activation,
                slow_floor_ms,
            );
            let behind = receives && notifying >= 2 && state.quality.lag_strikes >= 2;
            let stuck = matches!(out_of_date, Some(OutOfDate::Stuck { .. }));
            let silent = receives && notifying == 1 && now - state.quality.notified_at > limit;
            if slow || behind || stuck || silent {
                state.quality.poor_until = now + self.timings.poor_demotion.as_secs_f64();
                any = true;
                let reason = if behind {
                    PoorReason::Behind
                } else if stuck || silent {
                    PoorReason::Stuck
                } else {
                    PoorReason::Slow
                };
                state.quality.poor_reason = Some(reason);
                debug!(
                    "{}: Electrum server {} is poor ({})",
                    self.ticker,
                    slot.label,
                    reason.as_str()
                );
            }
        }
        any
    }

    /// When the next connection may turn stale, if one will (R38.6.4l item 6, R38.6.4o item 4): the moment to look
    /// again. That is when a lone connection's silence passes the limit, and when the oldest height above its own that
    /// another connection reported passes the stuck period, for the connection that waits for it the longest.
    pub(super) fn next_stale_check(&self, now: f64) -> Option<f64> {
        let limit = self.stale_limit().as_secs_f64();
        let maintained = self.maintained_slots();
        let notifying: Vec<_> = maintained
            .iter()
            .filter(|slot| {
                slot.state()
                    .session
                    .as_ref()
                    .map_or(false, |s| s.headers().is_notifying())
            })
            .collect();
        let lone = match notifying.as_slice() {
            [only] => Some(only.state().quality.notified_at + limit).filter(|at| *at > now),
            _ => None,
        };
        let stuck = if self.tip_checks {
            let heights: Vec<Option<u64>> = maintained.iter().map(|slot| Self::tip_height(slot)).collect();
            let reports = self.first_reports.lock().unwrap_or_else(|p| p.into_inner());
            let period = self.stuck_period().as_secs_f64();
            first_reports_above(&heights, &reports, self.tolerance)
                .into_iter()
                .flatten()
                .map(|(_, at)| at + period)
                .filter(|at| *at > now)
                .reduce(f64::min)
        } else {
            None
        };
        match (lone, stuck) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Connects `slot` for a measurement: a connection that is not the slot's own, so that nothing but the
    /// version negotiation and the header request ever travels over it (R38.6.4l item 3). A server that has a
    /// connection already is measured over that one. The flag tells whether the connection is the caller's to
    /// release.
    async fn measure_connect(self: &Arc<Self>, slot: &Arc<ServerSlot>) -> Result<(Arc<Session>, bool), String> {
        let _connecting = slot.connect_lock.lock().await;
        let began = now_float();
        if let Some(refused) = slot.refused_to(ConnectFor::Call, began) {
            return Err(refused);
        }
        if let Some(session) = slot.live_session() {
            return Ok((session, false));
        }
        match self.establish(slot).await {
            Ok(session) => {
                slot.note_connected(&mut slot.state(), now_float());
                Ok((session, true))
            },
            Err(error) => Err(self.note_establish_failure(slot, began, error)),
        }
    }

    /// Releases a measuring connection. The release of a connection whose measurement was answered starts the count of
    /// failures in a row over and is the first failure of a new row; the server is not suspended (status note of
    /// 2026-12-14 before R38.6.4g, item (a)). A connection that had ended already, or over which the measuring request
    /// got no usable answer (`failure` says why), is a further failure instead, unless it had been open for
    /// `settled_after` (status note of 2026-12-12 before R38.6.4g, item (a)), and suspends the server (R38.6.4d item 1).
    /// When the row starts over below the floor, the maintenance loop is woken, so that the next pass is timed by the
    /// new row's first gap (item (d)).
    ///
    /// The measuring connection is not the slot's, so the end its task reports finds no session of the slot and counts
    /// nothing: this release is the only place its end is counted. It is booked before the connection is closed, as in
    /// [`Self::close_slot_session`].
    fn release_measuring(&self, slot: &ServerSlot, session: &Session, failure: Option<FailureReason>) {
        let ended_already = session.is_closed();
        let now = now_float();
        let age = session.age(now);
        let settled = age >= self.timings.settled_after.as_secs_f64();
        let end = match failure {
            Some(reason) => SessionEnd::Failed(reason),
            None if ended_already => SessionEnd::Failed(FailureReason::Unreachable),
            None => SessionEnd::Released,
        };
        let counted = {
            let mut state = slot.state();
            if state.session.is_some() {
                None
            } else {
                Some(slot.count(&mut state, now - age, now, end, settled, &self.timings))
            }
        };
        session.close();
        let Some(counted) = counted else { return };
        self.log_counted(slot, counted, &ended_after(age));
        if (settled || end == SessionEnd::Released) && self.maintained_count() < self.floor() {
            self.trigger();
        }
    }

    /// A re-measure round (R38.6.4l items 2 and 7): every usable server that is not maintained and not on hold is
    /// connected and sent one header request, at most [`REMEASURE_IN_FLIGHT`] connection attempts at a time (R38.6.4o
    /// item 8). The connections are released, but for the one that replaces the poor connection, which joins the
    /// maintained set over the connection it was measured on.
    pub(super) async fn run_remeasure_round(self: &Arc<Self>) {
        let Some(mode) = self.measuring() else { return };
        let started = now_float();
        {
            let mut state = self.measure_state();
            state.last_round_started = Some(started);
            // The least time before the next round is the one that applies now; a round without a replacement
            // doubles the one after it (R38.6.4o item 8).
            state.gap_level = state.backoff_level;
            #[cfg(test)]
            state.rounds.push(started);
        }
        let candidates: Vec<Arc<ServerSlot>> = self
            .usable_slots()
            .into_iter()
            .filter(|slot| {
                let held = slot
                    .health(started)
                    .map_or(true, |health| health.state == NodeState::OnHold);
                !slot.is_maintained() && !held
            })
            .collect();
        let mut attempts = futures::stream::iter(candidates)
            .map(|slot| {
                let pool = self.clone();
                async move {
                    let connected = match pool.measure_connect(&slot).await {
                        Ok(connected) => connected,
                        Err(e) => {
                            debug!(
                                "{}: Electrum server {} could not be measured: {}",
                                pool.ticker, slot.label, e
                            );
                            return (slot, None);
                        },
                    };
                    let (session, owned) = connected;
                    let measured = pool
                        .header_measurement(&slot, &session, !owned, pool.timings.request)
                        .await
                        .map(|answer| Measurement {
                            id: slot.id,
                            latency_ms: answer.latency_ms,
                            height: answer.height,
                            header: answer.header,
                            suspended: false,
                        });
                    (slot, Some(((session, owned), measured)))
                }
            })
            .buffer_unordered(REMEASURE_IN_FLIGHT);
        let mut measured = Vec::new();
        let mut connections = Vec::new();
        while let Some((slot, outcome)) = attempts.next().await {
            let Some((connection, measurement)) = outcome else {
                continue;
            };
            // What became of the measuring request over the connection decides how its release is counted.
            let failure = measurement.as_ref().err().copied();
            measured.extend(measurement);
            connections.push((slot, connection, failure));
        }
        drop(attempts);

        let now = now_float();
        let round = self.round_servers(&measured);
        let reported = self.reported_heights();
        self.warn_measured_behind(&round, &reported);
        self.note_header_differences(&round);
        let eligible = eligible_servers(&round, &reported, self.tolerance, self.latency_floor_ms());
        // The poor connection the round is for: the highest-ranked one that is marked (a further one waits for
        // the next round).
        let poor = self
            .maintained_slots()
            .into_iter()
            .find(|slot| slot.state().quality.is_poor_demoted(now));
        let replacement = poor
            .as_ref()
            .and_then(|_| self.with_draw(|draw| pick_replacement(mode, &eligible, draw)));
        if poor.is_some() {
            // A round without a replacement doubles the least time before the next one; a replacement returns it
            // to the base (R38.6.4o item 8).
            let mut state = self.measure_state();
            state.backoff_level = if replacement.is_some() {
                0
            } else {
                state.backoff_level.saturating_add(1)
            };
        }
        debug!(
            "{}: Electrum re-measure round: {} measured, {} eligible, replacement {}",
            self.ticker,
            measured.len(),
            eligible.len(),
            replacement
                .and_then(|id| self.slot_by_id(id))
                .map_or("none".to_owned(), |slot| slot.label.clone())
        );

        let mut chosen = None;
        for (slot, (session, owned), failure) in connections {
            if owned && Some(slot.id) == replacement {
                chosen = Some((slot, session));
            } else if owned {
                self.release_measuring(&slot, &session, failure);
            }
        }
        if let (Some(poor), Some(replacement)) = (poor, replacement) {
            let Some(slot) = self.slot_by_id(replacement) else {
                return;
            };
            let latency = measured.iter().find(|m| m.id == replacement).map(|m| m.latency_ms);
            let rank: Vec<usize> = self.slots().iter().map(|slot| slot.id).collect();
            self.apply_rank(&rank_with_replacement(&rank, poor.id, replacement));
            // The replacement joins over its measuring connection, or over the one the server has by now.
            let session = {
                let mut state = slot.state();
                state.quality.round_ms = latency.or(state.quality.round_ms);
                if let Some(session) = state.session.clone().filter(|session| !session.is_closed()) {
                    Some(session)
                } else if let Some((_, session)) = &chosen {
                    // The connection is kept, so nothing ended and nothing is counted (status note of 2026-12-12
                    // before R38.6.4g, item (a)); the connected server is not suspended (item (g)).
                    slot.note_connected(&mut state, now);
                    state.session = Some(session.clone());
                    state.session_since = now - session.age(now);
                    Some(session.clone())
                } else {
                    None
                }
            };
            if let Some((_, own)) = &chosen {
                if session.as_ref().map(|session| session.id()) != Some(own.id()) {
                    own.close();
                }
            }
            if let Some(session) = session {
                self.join_maintained(&slot, &session);
                // The answer to the measurement's header request is the first sample of the joined session
                // (R38.6.4a item 7).
                if let Some(latency_ms) = latency {
                    self.record_first_sample(&slot, session.id(), latency_ms);
                }
            }
            let reason = poor.state().quality.poor_reason;
            self.demote(&poor);
            match reason {
                Some(reason) => warn!(
                    "{}: Electrum server {} was replaced by {} ({})",
                    self.ticker,
                    poor.label,
                    slot.label,
                    reason.as_str()
                ),
                None => warn!(
                    "{}: Electrum server {} was replaced by {}",
                    self.ticker, poor.label, slot.label
                ),
            }
        }
    }

    /// Takes `slot` out of the maintained set and closes its connection (R38.6.4c item 5): a demotion, which suspends
    /// the server (status note of 2026-12-14 before R38.6.4g, item (b)).
    fn demote(&self, slot: &Arc<ServerSlot>) {
        let session = {
            let mut state = slot.state();
            if !state.maintained {
                return;
            }
            state.maintained = false;
            state.session.clone()
        };
        if let Some(session) = session {
            self.close_slot_session(slot, &session, SessionEnd::Demoted);
        }
    }

    pub(super) fn probe_ended(&self) -> bool { self.probe_ended.load(AtomicOrdering::SeqCst) }

    /// Tests: how many comparisons are running.
    #[cfg(test)]
    pub(super) fn comparisons_running(&self) -> usize { self.comparing.load(AtomicOrdering::SeqCst) }

    #[cfg(test)]
    pub(super) fn remeasure_rounds(&self) -> Vec<f64> { self.measure_state().rounds.clone() }

    /// One maintenance pass (R38.6.4c items 2 and 3).
    pub(super) async fn run_pass(self: &Arc<Self>) {
        let mut considered: HashSet<usize> = HashSet::new();
        loop {
            let now = now_float();
            let maintained: Vec<usize> = self.maintained_slots().iter().map(|slot| slot.rank()).collect();
            let need = self.floor().saturating_sub(maintained.len());
            // A server on hold after a resource refusal, or left out with its hold running, is not a candidate, also when
            // the pass would stay short of the floor without it; nor is a server inside its retry gap (status note of
            // 2026-12-12 before R38.6.4g, item (c)), so the count of the unsuspended candidates below is made on the
            // servers outside their gap. A left-out server whose hold has ended is a candidate here and nowhere else
            // (status note of 2026-12-15, item (d)).
            let candidates: Vec<Arc<ServerSlot>> = self
                .slots()
                .into_iter()
                .filter(|slot| {
                    slot.removed_reason().is_none()
                        && !slot.is_maintained()
                        && !considered.contains(&slot.id)
                        && slot.connectable_at(now, &self.timings) <= now
                })
                .collect();
            let unsuspended: Vec<Arc<ServerSlot>> = candidates
                .iter()
                .filter(|slot| !slot.is_suspended(now))
                .cloned()
                .collect();
            // Suspended servers are skipped unless the pass would otherwise stay short of the floor (item 2).
            let eligible = if unsuspended.len() < need {
                candidates
            } else {
                unsuspended
            };
            let Some(next) = eligible.into_iter().min_by_key(|slot| slot.rank()) else {
                break;
            };
            let outranks_lowest = maintained.iter().max().map_or(false, |lowest| next.rank() < *lowest);
            if maintained.len() >= self.ceiling() && !outranks_lowest {
                // Neither fits under the ceiling nor outranks the lowest-ranked member; no lower-ranked can.
                break;
            }
            considered.insert(next.id);
            match self.ensure_connected(&next, None, ConnectFor::Pass).await {
                Ok((session, _)) => self.join_maintained(&next, &session),
                Err(e) => debug!("{}: maintenance could not connect {}: {}", self.ticker, next.label, e),
            }
        }
    }

    /// How long to wait for the next pass (R38.6.4c items 1 and 4). Below the floor, with candidates left, the next pass
    /// comes at the earliest moment at which one of them can be connected: when its retry gap lapses or, for a server
    /// on hold after a resource refusal, when its hold ends; never sooner than `short_repass` and never later than
    /// `maintenance_interval` (status note of 2026-12-12 before R38.6.4g, item (d)). With every server left out it is the
    /// same for the left-out ones: the next pass runs when the first of their holds ends (status note of 2026-12-15,
    /// item (d)).
    pub(super) fn next_pass_delay(&self) -> Duration {
        let usable = self.usable_count();
        let maintained = self.maintained_count();
        let candidates_remain = usable > maintained;
        let floor_reachable = self.floor() <= usable;
        if (maintained < self.floor() && candidates_remain && floor_reachable) || usable == 0 {
            let now = now_float();
            let earliest = self
                .slots()
                .iter()
                .filter(|slot| slot.removed_reason().is_none() && !slot.is_maintained())
                .filter(|slot| usable == 0 || slot.is_usable())
                .map(|slot| slot.connectable_at(now, &self.timings))
                .fold(f64::INFINITY, f64::min);
            let wait =
                Duration::from_secs_f64((earliest - now).clamp(0., self.timings.maintenance_interval.as_secs_f64()));
            wait.max(self.timings.short_repass)
                .min(self.timings.maintenance_interval)
        } else {
            self.timings.maintenance_interval
        }
    }

    /// Spawns the pool's background tasks: the maintenance loop, which runs its first pass at once, and
    /// optionally the ping loop. Both stop when the client is dropped.
    pub(super) fn start(self: &Arc<Self>, client: Weak<ElectrumClientImpl>, spawn_ping: bool) {
        let trigger_rx = self
            .trigger_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(trigger_rx) = trigger_rx {
            spawn(maintenance_loop(client, trigger_rx));
        }
        if spawn_ping {
            spawn(ping_loop(Arc::downgrade(self)));
        }
        let measure_rx = self
            .measure_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let (Some(measure_rx), true) = (measure_rx, self.measuring().is_some()) {
            spawn(measure_loop(Arc::downgrade(self), measure_rx));
        }
    }

    // ---- confirmation waits and the `electrum_servers` view (R38.6.4o items 6 and 10) -----------

    /// The server a wait for a transaction's confirmations polls (CRD ch.38 R38.6.4o item 6): the first
    /// maintained connection in priority order that is up to date; if none is, the first maintained connection; if
    /// the set is empty, the first usable server of the rank. The servers in `failed` (those that
    /// failed during this wait) are left out while another choice exists. The server is named by its configured
    /// address, which a directed request (R38.6.4g) takes. `None` when the pool has no usable server.
    pub(super) fn choose_wait_server(&self, failed: &[String]) -> Option<String> {
        self.wait_choice(failed).or_else(|| self.wait_choice(&[]))
    }

    /// Whether the tip checks are on for this coin (R38.6.4o item 11).
    pub(super) fn tip_checks_on(&self) -> bool { self.tip_checks }

    /// The coin's tolerance in blocks (R38.6.4o item 1): the gap within which a server counts as up to date.
    pub(super) fn tolerance_blocks(&self) -> u64 { self.tolerance }

    /// R38.6.4o item 6, status note of 2026-11-21: the server a wait that polls `addr` continues on when `addr` is
    /// now out of date (item 4). The polled server is left out; the choice is the first up-to-date maintained
    /// connection in priority order that is not in `failed` (the servers that failed during this wait), else the
    /// first up-to-date one in `failed`. `None` when `addr` is up to date or not maintained, or when no other
    /// up-to-date server exists. `addr` is not marked as failed and a later choice may return to it; the caller
    /// takes the chosen server off `failed`.
    pub(super) fn wait_server_after_out_of_date(&self, addr: &str, failed: &[String]) -> Option<String> {
        let maintained = self.refresh_out_of_date();
        let polled_is_out_of_date = maintained
            .iter()
            .any(|(slot, state)| slot.addr == addr && state.is_some());
        if !polled_is_out_of_date {
            return None;
        }
        // An up-to-date server that has not failed first; when there is none, the first up-to-date one among
        // those that failed during the wait (the caller then takes it off `failed`).
        let up_to_date = |(slot, state): &&(Arc<ServerSlot>, Option<OutOfDate>)| state.is_none() && slot.addr != addr;
        maintained
            .iter()
            .filter(up_to_date)
            .find(|(slot, _)| !failed.contains(&slot.addr))
            .or_else(|| maintained.iter().find(up_to_date))
            .map(|(slot, _)| slot.addr.clone())
    }

    /// R38.6.4o item 6, status note of 2026-12-14, case (iii): the server a wait that polls `addr` continues on when
    /// `addr` is not a maintained connection (the pool released or demoted it, its connection was lost, or it never
    /// was one). The choice is the first up-to-date maintained connection (item 4) in priority order that is not in
    /// `failed` (the servers that failed during this wait), else the first up-to-date one in `failed`. `None` when
    /// `addr` is maintained or no maintained connection is up to date. With the tip checks off no connection is out of
    /// date (item 11), so the choice is the first maintained connection not in `failed`. `addr` is not marked as
    /// failed; the caller takes the chosen server off `failed`.
    pub(super) fn wait_server_after_not_maintained(&self, addr: &str, failed: &[String]) -> Option<String> {
        if self.slot_by_addr(addr).map_or(false, |slot| slot.is_maintained()) {
            return None;
        }
        let maintained: Vec<(String, bool)> = self
            .refresh_out_of_date()
            .into_iter()
            .map(|(slot, state)| (slot.addr.clone(), state.is_none()))
            .collect();
        first_up_to_date_wait_server(&maintained, failed)
    }

    /// Whether two or more maintained connections report a height and are up to date (R38.6.4o item 4) at this
    /// moment: the agreed check during a confirmation wait is then left out (item 6, status note of 2026-12-14, case
    /// (iv)). Always `false` with the tip checks off (item 11), so the check is asked each time. Nothing is logged or
    /// changed.
    pub(super) fn two_up_to_date_with_height(&self) -> bool {
        if !self.tip_checks {
            return false;
        }
        let maintained = self.maintained_slots();
        let states = self.judge_out_of_date(&maintained, now_float());
        maintained
            .iter()
            .zip(&states)
            .filter(|(slot, state)| state.is_none() && Self::tip_height(slot).is_some())
            .count()
            >= 2
    }

    /// The interval of the agreed check during a confirmation wait (R38.6.4o item 6, status note of 2026-12-14, case
    /// (iv)).
    pub(super) fn wait_agreed_check_interval(&self) -> Duration { self.timings.wait_agreed_check }

    /// Logs one change of server of a confirmation wait (R38.6.4o item 6, status note of 2026-11-21): both servers
    /// named `host:port` (R38.6.9a) and the reason.
    pub(super) fn log_wait_server_change(&self, tx_hash: &str, from: Option<&str>, to: &str, reason: &str) {
        info!(
            "{}: the wait for the confirmations of {} moves from Electrum server {} to {}: {}",
            self.ticker,
            tx_hash,
            from.map_or_else(|| "(none)".to_owned(), |from| self.server_label(from)),
            self.server_label(to),
            reason
        );
    }

    /// The only form in which texts name the server configured as `addr` (R38.6.9a): `host:port`, or a placeholder.
    pub(super) fn server_label(&self, addr: &str) -> String {
        self.slot_by_addr(addr)
            .map_or_else(|| UNNAMED_SERVER.to_owned(), |slot| slot.label.clone())
    }

    fn wait_choice(&self, excluded: &[String]) -> Option<String> {
        let allowed = |slot: &Arc<ServerSlot>| !excluded.contains(&slot.addr);
        let maintained: Vec<(Arc<ServerSlot>, Option<OutOfDate>)> = self
            .refresh_out_of_date()
            .into_iter()
            .filter(|(slot, _)| allowed(slot))
            .collect();
        let chosen = maintained
            .iter()
            .find(|(_, state)| state.is_none())
            .or_else(|| maintained.first())
            .map(|(slot, _)| slot.clone());
        chosen
            .or_else(|| self.usable_slots().into_iter().find(allowed))
            .map(|slot| slot.addr.clone())
    }

    /// A snapshot of the pool for the `electrum_servers` request (CRD ch.38 R38.6.4o item 10): every server in the
    /// coin's current rank with its figures at this moment. It sends nothing to any server and changes nothing
    /// (it logs no change of state either).
    pub(super) fn servers_view(&self) -> ElectrumServersView {
        let now = now_float();
        let maintained = self.maintained_slots();
        let states = self.judge_out_of_date(&maintained, now);
        let heights: Vec<u64> = maintained.iter().filter_map(|slot| Self::tip_height(slot)).collect();
        let agreed = agreed_tip(&heights);
        // The near decision runs over the up-to-date connections; when none is up to date, over all of them
        // (R38.6.4o item 5).
        let mut candidates: Vec<Arc<ServerSlot>> = maintained
            .iter()
            .zip(&states)
            .filter(|(_, state)| state.is_none())
            .map(|(slot, _)| slot.clone())
            .collect();
        if candidates.is_empty() {
            candidates = maintained.clone();
        }
        let near_ids: Vec<usize> = candidates
            .iter()
            .zip(self.near_flags(&candidates))
            .filter(|(_, near)| *near)
            .map(|(slot, _)| slot.id)
            .collect();
        let servers = self
            .slots()
            .iter()
            .enumerate()
            .map(|(rank, slot)| {
                let position = maintained.iter().position(|member| member.id == slot.id);
                let state = slot.state();
                let health = slot.health(now);
                let height = state
                    .session
                    .as_ref()
                    .filter(|session| !session.is_closed())
                    .and_then(|session| session.headers().tip());
                ElectrumServerView {
                    server: slot.label.clone(),
                    rank,
                    maintained: position.is_some(),
                    near: near_ids.contains(&slot.id),
                    height,
                    lag: agreed.zip(height).and_then(|(tip, height)| signed_lag(tip, height)),
                    out_of_date: position
                        .and_then(|position| states.get(position))
                        .and_then(|state| state.as_ref())
                        .map(|state| state.kind().as_str()),
                    latency_ms: position.and_then(|_| state.quality.smoothed.value_ms()),
                    suspended: health.map_or(false, |health| is_suspended(&health)),
                    hold_reason: health.and_then(|health| hold_reason_name(&health)),
                    poor_demoted: state.quality.is_poor_demoted(now),
                    removed: state.removed.is_some(),
                }
            })
            .collect();
        ElectrumServersView {
            coin: self.ticker.clone(),
            server_order: self.order.name(),
            tolerance_blocks: self.tolerance,
            agreed_tip: agreed,
            chain_disagreement: self.chain_disagreement(),
            servers,
        }
    }

    // ---- routing (R38.6.4f, R38.6.4g, R38.6.4j) -----------------------------------------------

    /// Sends `request` over `session`; a failure closes the connection (R38.6.4f item 1).
    async fn request_on(
        &self,
        slot: &ServerSlot,
        session: &Session,
        request: &JsonRpcRequestEnum,
        timeout: Duration,
    ) -> Result<JsonRpcResponseEnum, String> {
        let started = now_float();
        match session.request(request, timeout).await {
            Ok(response) => {
                // A resource refusal holds the server and closes the session; the answer still goes to the caller.
                if self.note_resource_refusal(slot, session, &response, true) {
                    return Ok(response);
                }
                self.record_sample(slot, session.id(), (now_float() - started) * 1000.);
                slot.state().last_answer = Some(now_float());
                if served_contract_event_history(request, &response) {
                    let mut state = slot.state();
                    state.contract_history.served = true;
                    state.contract_history.last_probe_failure = None;
                    state.contract_history.last_probe_refused = false;
                }
                Ok(response)
            },
            Err(e) => {
                let reason = no_answer_reason(started, timeout);
                self.close_slot_session(slot, session, SessionEnd::Failed(reason));
                Err(e)
            },
        }
    }

    /// One attempt of a retry round: connects the server if needed and asks it, all within `round`.
    async fn attempt_with_connect(
        self: &Arc<Self>,
        slot: &Arc<ServerSlot>,
        request: &JsonRpcRequestEnum,
        round: Duration,
        opened: &OpenedByCall,
    ) -> Result<JsonRpcResponseEnum, String> {
        let started = now_float();
        let connecting = self.ensure_connected(slot, Some(opened), ConnectFor::Call);
        let (session, _) = match connecting.boxed().timeout(round).await {
            Ok(connected) => connected?,
            Err(_) => {
                return Err(format!(
                    "no connection within the {:.1} s this round has",
                    round.as_secs_f64()
                ))
            },
        };
        let left = round.saturating_sub(Duration::from_secs_f64((now_float() - started).max(0.)));
        if left.is_zero() {
            return Err("no time left to ask after connecting".to_owned());
        }
        self.request_on(slot, &session, request, left.min(self.timings.request))
            .await
    }

    /// Routes an ordinary request (CRD ch.38 R38.6.4f items 1 and 2) within the call budget `budget` (R38.6.4j).
    pub(super) async fn route(
        self: &Arc<Self>,
        request: JsonRpcRequestEnum,
        budget: Duration,
    ) -> Result<(JsonRpcRemoteAddr, JsonRpcResponseEnum), String> {
        if matches!(&request, JsonRpcRequestEnum::Single(single) if single.method == "server.ping") {
            return self.route_ping(&request).await;
        }

        let deadline = now_float() + budget.as_secs_f64();
        // The release runs also when the call is dropped before it returns: a connection the call found open counts
        // it as one of its owners (status note of 2026-12-14 before R38.6.4g, item (c)).
        let opened = ReleaseOpenedOnDrop::new(self);
        let mut failures = Failures::default();
        let result = self
            .route_inner(&request, deadline, &opened.opened, &mut failures)
            .await;
        drop(opened);
        match result {
            Some(answer) => Ok(answer),
            None => {
                let note = if secs_left(deadline).is_zero() {
                    format!(" (the call's time budget of {:.0} s is used up)", budget.as_secs_f64())
                } else {
                    String::new()
                };
                if !failures.0.is_empty() {
                    return Err(failures.describe(&self.ticker, &note));
                }
                // No server was tried. The left-out ones are named with the reason (status note of 2026-12-15 before
                // R38.6.4g, item (d)).
                for slot in self.slots().iter().filter(|slot| slot.is_left_out()) {
                    failures.record(&slot.label, slot.left_out_text());
                }
                Err(failures.describe_as(&self.ticker, "no Electrum server can be asked", &note))
            },
        }
    }

    /// The maintained connections in the order `request` tries them. A read-only query or a transaction broadcast
    /// tries the up-to-date connections first and the out-of-date ones after them, in priority order among
    /// themselves (R38.6.4o item 5; when none is up to date, all count as up to date). Among the up-to-date
    /// connections, a read-only query with `electrum_spread_reads` on tries the near ones first (R38.6.4a item 6),
    /// starting at the one whose turn it is and going round them, and then the others in priority order (items 1,
    /// 3 and 5). Everything else, and a set of one, keeps the priority order. With `listed_order_for_spends` on, an
    /// unspent list (alone or in a batch) and a transaction broadcast keep the two groups but take the listed order
    /// within each, whatever the pool's priority order is, and leave the turn counter alone.
    fn in_turn_for(&self, request: &JsonRpcRequestEnum, maintained: Vec<Arc<ServerSlot>>) -> Vec<Arc<ServerSlot>> {
        let read = is_read_only(request);
        let broadcast = is_broadcast(request);
        if !(read || broadcast) {
            return maintained;
        }
        let (mut up_to_date, mut out_of_date) = self.split_by_state(maintained);
        // CRD ch.38 R38.6.4a, amendment of 2026-11-15: with `listed_order_for_spends` on (the QTUM family), an
        // unspent list, alone or in a batch, and a broadcast try each group in the listed order and leave the turn
        // counter alone.
        if self.listed_order_for_spends && (broadcast || carries_unspent_list(request)) {
            up_to_date.sort_by_key(|slot| slot.listed_position);
            out_of_date.sort_by_key(|slot| slot.listed_position);
            return up_to_date.into_iter().chain(out_of_date).collect();
        }
        if !(self.spread_reads && read) {
            return up_to_date.into_iter().chain(out_of_date).collect();
        }
        let turn = self.read_cursor.fetch_add(1, AtomicOrdering::Relaxed);
        let near = self.near_flags(&up_to_date);
        let (mut turns, others): (Vec<_>, Vec<_>) = up_to_date
            .into_iter()
            .zip(near)
            .partition::<Vec<_>, _>(|(_, near)| *near);
        let size = turns.len();
        if size > 1 {
            turns.rotate_left(turn % size);
        }
        turns
            .into_iter()
            .chain(others)
            .map(|(slot, _)| slot)
            .chain(out_of_date)
            .collect()
    }

    /// Splits `maintained`, given in priority order, into the up-to-date and the out-of-date connections, each in
    /// priority order (R38.6.4o item 5). The connections are judged anew first. When none is up to date, every one
    /// of them is taken as up to date.
    fn split_by_state(&self, maintained: Vec<Arc<ServerSlot>>) -> (Vec<Arc<ServerSlot>>, Vec<Arc<ServerSlot>>) {
        let states = self.refresh_out_of_date();
        let (out_of_date, up_to_date): (Vec<_>, Vec<_>) = maintained.into_iter().partition::<Vec<_>, _>(|slot| {
            states
                .iter()
                .any(|(other, state)| other.id == slot.id && state.is_some())
        });
        if up_to_date.is_empty() {
            (out_of_date, Vec::new())
        } else {
            (up_to_date, out_of_date)
        }
    }

    /// `slots`, given in priority order, as the retry over all servers asks them (status note of 2026-12-15 before
    /// R38.6.4g, item (e); CRD ch.64 R64.1 item 1): those without a hold, those whose hold has ended and that have not
    /// been connected since, then those on hold by the end of their holds. A left-out server is not among them.
    fn in_health_order(&self, slots: Vec<Arc<ServerSlot>>) -> Vec<Arc<ServerSlot>> {
        let node_of = |slot: &Arc<ServerSlot>| slot.health.as_ref().map(|entry| entry.node);
        let nodes: Vec<usize> = slots.iter().filter_map(&node_of).collect();
        self.health
            .order(&nodes, now_float())
            .into_iter()
            .filter_map(|next| slots.iter().find(|slot| node_of(slot) == Some(next.node)).cloned())
            .collect()
    }

    /// Which of `slots` are near (R38.6.4a item 6), from their smoothed latencies at this moment.
    fn near_flags(&self, slots: &[Arc<ServerSlot>]) -> Vec<bool> {
        let figures: Vec<Option<f64>> = slots
            .iter()
            .map(|slot| slot.state().quality.smoothed.value_ms())
            .collect();
        near_sessions(&figures, self.near_factor, self.near_offset_ms)
    }

    async fn route_inner(
        self: &Arc<Self>,
        request: &JsonRpcRequestEnum,
        deadline: f64,
        opened: &OpenedByCall,
        failures: &mut Failures,
    ) -> Option<(JsonRpcRemoteAddr, JsonRpcResponseEnum)> {
        let timings = &self.timings;
        let width = self.ceiling();
        let retry_rounds = |servers: usize| rounds_of(servers, width);
        let maintained = self.maintained_slots();
        let usable_at_start = self.usable_count();

        // Item 1: the maintained connections, one at a time in priority order. A read-only query with
        // spreading on (R38.6.4a) starts at the connection whose turn it is and goes on round the set, so
        // the connections still to try are counted as before.
        let maintained = self.in_turn_for(request, maintained);
        let mut tried: Vec<usize> = Vec::new();
        // The servers that answered this request with an error answer: not asked again within the request, the retry
        // included (D38.6.4Q.2 status note, item 1).
        let mut error_answered: HashSet<usize> = HashSet::new();
        for (i, slot) in maintained.iter().enumerate() {
            let remaining = secs_left(deadline);
            if remaining.is_zero() {
                return None;
            }
            let Some(session) = slot.live_session() else { continue };
            let rounds_left = (maintained.len() - i) + retry_rounds(usable_at_start);
            let round = round_budget(
                remaining,
                rounds_left,
                slot.establish_timeout + timings.request,
                timings,
            );
            tried.push(slot.id);
            let attempt_timeout = round.min(timings.request).min(remaining);
            match self.request_on(slot, &session, request, attempt_timeout).await {
                // An error answer to one of the three contract reads moves the request on and closes nothing
                // (D38.6.4Q.2 status note).
                Ok(response) => match error_answer_failure(request, &response) {
                    Some(moves_on) => {
                        failures.record_moved_on(&slot.label, moves_on);
                        error_answered.insert(slot.id);
                    },
                    None => return Some((JsonRpcRemoteAddr(slot.label.clone()), response)),
                },
                Err(e) => failures.record(&slot.label, e),
            }
        }

        // Item 2: every usable server of the pool in a sliding window of `width` attempts in flight; the servers not yet
        // tried come first, a suspended one after the others (status note of 2026-12-15 before R38.6.4g, item (e)). As
        // soon as an attempt ends without an answer, the next server starts (D38.6.4j.1), so one
        // attempt that is slow to fail never holds back a server that could answer. The budget of an attempt is
        // derived from the servers not yet started, this one included (R38.6.4j item 2).
        let usable: Vec<Arc<ServerSlot>> = self
            .usable_slots()
            .into_iter()
            .filter(|slot| !error_answered.contains(&slot.id))
            .collect();
        let (untried, retried): (Vec<_>, Vec<_>) = usable.into_iter().partition(|slot| !tried.contains(&slot.id));
        let order: Vec<Arc<ServerSlot>> = self.in_health_order(untried).into_iter().chain(retried).collect();
        let mut next = 0;
        let mut in_flight = FuturesUnordered::new();
        loop {
            while in_flight.len() < width && next < order.len() {
                let remaining = secs_left(deadline);
                if remaining.is_zero() {
                    break;
                }
                let slot = order[next].clone();
                let rounds_left = retry_rounds(order.len() - next);
                let round = round_budget(
                    remaining,
                    rounds_left,
                    slot.establish_timeout + timings.request,
                    timings,
                )
                .min(remaining);
                next += 1;
                in_flight.push(async move {
                    let result = self.attempt_with_connect(&slot, request, round, opened).await;
                    (slot, result)
                });
            }
            // The attempts in flight end within the budget they were started with, so the call ends within *B*.
            let Some((slot, result)) = in_flight.next().await else {
                return None;
            };
            match result {
                Ok(response) => match error_answer_failure(request, &response) {
                    Some(moves_on) => failures.record_moved_on(&slot.label, moves_on),
                    None => return Some((JsonRpcRemoteAddr(slot.label.clone()), response)),
                },
                Err(e) => failures.record(&slot.label, e),
            }
        }
    }

    /// `server.ping` goes over every maintained connection at once and waits for all of them; a
    /// connection whose ping fails is closed; a ping that fails everywhere is not retried (R38.6.4e
    /// item 4, R38.6.4f item 4).
    async fn route_ping(
        self: &Arc<Self>,
        request: &JsonRpcRequestEnum,
    ) -> Result<(JsonRpcRemoteAddr, JsonRpcResponseEnum), String> {
        let maintained = self.maintained_slots();
        let pings = maintained.iter().map(|slot| async move {
            let result = match slot.live_session() {
                Some(session) => self.request_on(slot, &session, request, self.timings.request).await,
                None => Err("not connected".to_owned()),
            };
            (slot.label.clone(), result)
        });
        let mut failures = Failures::default();
        let mut answer = None;
        for (addr, result) in join_all(pings).await {
            match result {
                Ok(response) if any_error(&response, is_resource_refusal) => {
                    failures.record(&addr, RESOURCE_LIMIT_REASON.to_owned())
                },
                Ok(response) if answer.is_none() => answer = Some((JsonRpcRemoteAddr(addr), response)),
                Ok(_) => (),
                Err(e) => failures.record(&addr, e),
            }
        }
        answer.ok_or_else(|| failures.describe(&self.ticker, ""))
    }

    /// Pings the maintained connections (R38.6.4e item 4).
    pub(super) async fn ping_maintained(self: &Arc<Self>) {
        let request = JsonRpcRequestEnum::Single(JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: self.fresh_request_id(),
            method: "server.ping".into(),
            params: vec![],
        });
        if self.maintained_count() == 0 {
            return;
        }
        if let Err(e) = self.route_ping(&request).await {
            debug!("{}", e);
        }
    }

    /// What the readiness check before a swap starts needs of each usable server, in priority order (maintainer
    /// decision of 2026-11-25/26 under CRD ch.51 R100): its address, whether it is answering at `now`, and whether it
    /// has served the contract-event history. A server is answering when it answered a request within
    /// [`READY_WINDOW_SECS`], or when it holds a maintained connection that has answered before: the ping goes over
    /// every maintained connection every 30 s and a connection whose ping fails is closed. A server whose hold after a
    /// resource refusal runs at `now` is not answering, whatever its last answer: nothing can be asked of it until
    /// the hold lapses. It stays in the view, since it is still a usable server.
    pub(super) fn readiness_view(&self, now: f64) -> Vec<ServerReadiness> {
        self.usable_slots()
            .into_iter()
            .map(|slot| {
                let maintained_answering = slot.is_maintained() && slot.live_session().is_some();
                let state = slot.state();
                let answering = slot.resource_hold_left(now).is_none()
                    && match state.last_answer {
                        Some(at) => now - at < READY_WINDOW_SECS || maintained_answering,
                        None => false,
                    };
                ServerReadiness {
                    addr: slot.addr.clone(),
                    answering,
                    serves_contract_history: state.contract_history.served,
                }
            })
            .collect()
    }

    /// Forgets every server's last answer, as if none had answered within the readiness window.
    #[cfg(test)]
    pub(super) fn forget_answers(&self) {
        for slot in self.slots() {
            slot.state().last_answer = None;
        }
    }

    /// One readiness probe of the server `addr`: a `server.ping` addressed to it (R38.6.4g), which opens its
    /// connection if it is closed and releases it afterwards when the server is not maintained, all within `bound`.
    /// `true` when the server answered; an answer is recorded as the server's last answer. The release runs also when
    /// the probe is dropped before it returns (a shorter bound around it), and then covers a connection established
    /// later.
    pub(super) async fn probe_server(self: &Arc<Self>, addr: &str, bound: Duration) -> bool {
        let Some(slot) = self.slot_by_addr(addr) else {
            return false;
        };
        if !slot.is_usable() {
            return false;
        }
        let request = JsonRpcRequestEnum::Single(JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: self.fresh_request_id(),
            method: "server.ping".into(),
            params: vec![],
        });
        let opened = ReleaseOpenedOnDrop::new(self);
        let result = self.attempt_with_connect(&slot, &request, bound, &opened.opened).await;
        drop(opened);
        result.is_ok()
    }

    /// Routes a request addressed to one named server (R38.6.4g). The version negotiation request never
    /// opens a connection; any other request opens the connection if it is closed and releases it
    /// afterwards when the server is not maintained. The release runs also when the caller drops the request before
    /// it returns (a confirmation wait drops the side of it that did not end the wait, CRD ch.38 R38.6.4o item 6,
    /// status note of 2026-12-14, case (iv)), and then covers a connection established later (T38.6.4.17 (f)).
    pub(super) async fn route_directed(
        self: &Arc<Self>,
        request: JsonRpcRequestEnum,
        to_addr: &str,
    ) -> Result<(JsonRpcRemoteAddr, JsonRpcResponseEnum), String> {
        let Some(slot) = self.slot_by_addr(to_addr) else {
            let named = electrum_server_name(to_addr).unwrap_or_else(|| UNNAMED_SERVER.to_owned());
            return Err(format!("{}: unknown Electrum server {}", self.ticker, named));
        };
        let failure = |error: String| format!("{}: Electrum server {}: {}", self.ticker, slot.label, error);
        if let Some(refused) = slot.refused_to(ConnectFor::Call, now_float()) {
            return Err(failure(refused));
        }
        let negotiation = matches!(&request, JsonRpcRequestEnum::Single(single) if single.method == "server.version");
        if negotiation {
            let session = slot
                .live_session()
                .ok_or_else(|| failure("the server is not connected".to_owned()))?;
            return self
                .request_on(&slot, &session, &request, self.timings.request)
                .await
                .map(|response| (JsonRpcRemoteAddr(slot.label.clone()), response))
                .map_err(failure);
        }
        let opened = ReleaseOpenedOnDrop::new(self);
        let result = async {
            let (session, _) = self
                .ensure_connected(&slot, Some(&opened.opened), ConnectFor::Call)
                .await?;
            self.request_on(&slot, &session, &request, self.timings.request).await
        }
        .await;
        drop(opened);
        result
            .map(|response| (JsonRpcRemoteAddr(slot.label.clone()), response))
            .map_err(failure)
    }
}

/// Closes the session unless defused; used while a connection is being established.
struct CloseOnDrop(Option<Arc<Session>>);

impl CloseOnDrop {
    fn defuse(mut self) { self.0 = None; }
}

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            session.close();
        }
    }
}

async fn maintenance_loop(client: Weak<ElectrumClientImpl>, mut trigger_rx: futures_mpsc::UnboundedReceiver<Wake>) {
    // The first pass runs at activation, at once.
    let mut next_pass_at = 0.;
    loop {
        let wait = (next_pass_at - now_float()).max(0.);
        let mut compare_due = false;
        let mut pass_due = match select_future(Box::pin(Timer::sleep(wait)), Box::pin(trigger_rx.next())).await {
            EitherFuture::Left(_) => true,
            EitherFuture::Right((None, _)) => return,
            EitherFuture::Right((Some(wake), _)) => {
                compare_due = wake == Wake::Compare;
                wake == Wake::Pass
            },
        };
        while let Ok(wake) = trigger_rx.try_recv() {
            pass_due |= wake == Wake::Pass;
            compare_due |= wake == Wake::Compare;
        }
        let Some(client) = client.upgrade() else { return };
        let pool = client.pool.clone();
        if compare_due {
            // Not awaited here: a slow comparison must not hold up the maintenance pass.
            let pool = pool.clone();
            spawn(async move { pool.run_due_comparisons().await });
        }
        if pass_due {
            pool.run_pass().await;
            next_pass_at = now_float() + pool.next_pass_delay().as_secs_f64();
        }
        // The subscriptions are placed over a maintained connection (R38.6.4h); while there is none,
        // the request stays pending until a pass has made one.
        let client = ElectrumClient(client);
        if pool.maintained_count() > 0 && pool.take_resubscribe_pending() {
            if !client.resubscribe_watched_scripthashes().await {
                pool.resubscribe_pending.store(true, AtomicOrdering::Relaxed);
                next_pass_at = next_pass_at.min(now_float() + pool.timings.short_repass.as_secs_f64());
            }
        }
        // The contract-event subscriptions get one attempt each per newly maintained session, whatever the outcome
        // (D38.6.4Q.3 status note, item 2): a failed attempt neither sets the flag again nor shortens the pass delay.
        if pool.maintained_count() > 0 && pool.take_contract_resubscribe_pending() {
            client.resubscribe_watched_contract_events().await;
        }
    }
}

/// Watches the maintained connections for a poor one and starts the re-measure rounds it calls for
/// (R38.6.4l items 6 and 7). A round waits until 5 minutes have passed since the last one started; while a
/// connection stays poor and no replacement is found, the next round follows under the same limit.
async fn measure_loop(pool: Weak<PoolShared>, mut wake_rx: futures_mpsc::UnboundedReceiver<()>) {
    loop {
        let Some(strong) = pool.upgrade() else { return };
        let now = now_float();
        // A round is called for while a maintained connection is poor.
        let round_due = strong.mark_poor_connections(now);
        if !round_due {
            // No maintained connection is poor any more: no round is called for, and the least time between rounds
            // returns to the base (R38.6.4o item 8).
            let mut state = strong.measure_state();
            state.backoff_level = 0;
            state.gap_level = 0;
        }
        let wait = if round_due {
            let (last_started, gap_level) = {
                let state = strong.measure_state();
                (state.last_round_started, state.gap_level)
            };
            let at = next_round_at(
                last_started,
                remeasure_gap(strong.timings.remeasure_limit, strong.timings.remeasure_cap, gap_level),
            );
            if now >= at {
                strong.run_remeasure_round().await;
                // Look at the connections again at once: a connection that is still poor waits for the limit.
                continue;
            }
            at - now
        } else {
            strong
                .next_stale_check(now)
                .map_or(strong.timings.maintenance_interval.as_secs_f64(), |at| at - now + 0.001)
        };
        drop(strong);
        match select_future(Box::pin(Timer::sleep(wait)), Box::pin(wake_rx.next())).await {
            EitherFuture::Right((None, _)) => return,
            _ => (),
        }
        while wake_rx.try_recv().is_ok() {}
    }
}

async fn ping_loop(pool: Weak<PoolShared>) {
    loop {
        let interval = match pool.upgrade() {
            Some(pool) => pool.timings.ping_interval,
            None => return,
        };
        Timer::sleep(interval.as_secs_f64()).await;
        match pool.upgrade() {
            Some(pool) => pool.ping_maintained().await,
            None => return,
        }
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    fn secs(s: u64) -> Duration { Duration::from_secs(s) }

    /// R38.6.4j item 2: the shares of *B* − 5 s never add up to more than that, and no round gets less than 5 s.
    #[test]
    fn round_budget_table_for_one_to_eight_rounds() {
        let timings = ElectrumPoolTimings::default();
        let cap = timings.establishment + timings.request;
        for rounds in 1..=8usize {
            let round = round_budget(timings.call_budget, rounds, cap, &timings);
            assert!(round >= timings.round_floor, "{rounds} rounds");
            assert!(round <= cap, "{rounds} rounds");
            let total = round * rounds as u32;
            assert!(
                total <= timings.call_budget - timings.budget_reserve,
                "{rounds} rounds use {total:?}"
            );
        }
        // With one round to make, the reference figures apply unchanged.
        assert_eq!(
            round_budget(timings.call_budget, 1, cap, &timings),
            secs(40).min(secs(55))
        );
        // Table values for B = 60 s: (60 - 5) / n, capped at 40 s.
        let expected_ms = [40_000, 27_500, 18_333, 13_750, 11_000, 9_166, 7_857, 6_875];
        for (rounds, expected) in (1..=8usize).zip(expected_ms) {
            let round = round_budget(timings.call_budget, rounds, cap, &timings);
            assert_eq!(round.as_millis(), expected, "{rounds} rounds");
        }
    }

    /// R38.6.4j items 2 and 4 (D38.6.4j.1): the rounds left of a retry are the servers not yet started, the one
    /// starting included, over the width, rounded up.
    #[test]
    fn the_rounds_of_a_sliding_retry_count_the_servers_not_yet_started() {
        // Three servers, a window of two: the first attempt counts 2 rounds, the second 1, the third 1.
        assert_eq!((0..3).map(|next| rounds_of(3 - next, 2)).collect::<Vec<_>>(), vec![
            2, 1, 1
        ]);
        // Four servers, a window of two: 2, 2, 1, 1. A window as wide as the pool is one round.
        assert_eq!((0..4).map(|next| rounds_of(4 - next, 2)).collect::<Vec<_>>(), vec![
            2, 2, 1, 1
        ]);
        assert_eq!(rounds_of(3, 3), 1);
    }

    #[test]
    fn round_budget_floor_and_tight_budgets() {
        let timings = ElectrumPoolTimings::default();
        let cap = secs(40);
        // Many rounds cannot push a round below the floor.
        assert_eq!(round_budget(secs(60), 40, cap, &timings), timings.round_floor);
        // A budget smaller than the reserve still gives the floor.
        assert_eq!(round_budget(secs(3), 2, cap, &timings), timings.round_floor);
        // A caller's tighter budget of 20 s over four rounds.
        assert_eq!(round_budget(secs(20), 4, cap, &timings), timings.round_floor);
        // No rounds left is treated as one.
        assert_eq!(round_budget(secs(60), 0, cap, &timings), secs(40));
    }

    /// The figures of the chapter are pinned (R38.6.4c, R38.6.4d, R38.6.4e, R38.6.4j).
    #[test]
    fn production_timings_are_the_chapter_figures() {
        let t = ElectrumPoolTimings::default();
        assert_eq!(t.establishment, secs(20));
        assert_eq!(t.request, secs(20));
        assert_eq!(t.idle_cutoff, secs(60));
        assert_eq!(t.ping_interval, secs(30));
        assert_eq!(t.maintenance_interval, secs(300));
        assert_eq!(t.short_repass, secs(1));
        // CRD ch.64 R64.4 and R64.5: 20 s doubling up to one hour, and 300 s after a resource refusal.
        assert_eq!(t.holds.start, secs(20));
        assert_eq!(t.holds.cap, secs(3600));
        assert_eq!(t.holds.slow_down, secs(300));
        assert_eq!(t.call_budget, secs(60));
        assert_eq!(t.budget_reserve, secs(5));
        assert_eq!(t.round_floor, secs(5));
        // CRD ch.64 R64.8: three rounds of at most 5 s, 2 s apart.
        assert_eq!((PROBE_ROUNDS, t.probe_round, t.probe_pause), (3, secs(5), secs(2)));
        // R38.6.4l: the 5-minute round limit, the 15-minute mark, the 10-minute stale floor, the 300 ms
        // eligibility floor and the 1 s floor of P2.
        assert_eq!(t.remeasure_limit, secs(300));
        // R38.6.4o item 8: the least time between rounds grows from 5 to at most 60 minutes.
        assert_eq!(t.remeasure_cap, secs(3600));
        // R38.6.4o item 12: the activation window and the comparison limit.
        assert_eq!(t.activation_window, secs(5));
        assert_eq!(t.compare_limit, secs(300));
        assert_eq!(t.confirm_floor, secs(60));
        assert_eq!(t.poor_demotion, secs(900));
        assert_eq!(t.stale_floor, secs(600));
        assert_eq!(t.stuck_floor, secs(180));
        assert_eq!(t.latency_floor, Duration::from_millis(300));
        assert_eq!(t.slow_floor, secs(1));
        // The status note of 2026-12-12 before R38.6.4g: the retry gap of 1 s doubling to 60 s, the 30 s after which a
        // connection starts the row over, and the WARN line's wait of 300 s doubling to 3600 s.
        assert_eq!(t.retry_gap_base, secs(1));
        assert_eq!(t.retry_gap_cap, secs(60));
        assert_eq!(t.settled_after, secs(30));
        assert_eq!(t.keeps_failing_warn_gap, secs(300));
        assert_eq!(t.keeps_failing_warn_cap, secs(3600));
        let options = ElectrumPoolOptions::default();
        assert_eq!(options.min_connected, 1);
        assert_eq!(options.max_connected, None);
    }

    /// T38.6.4.16 (a) and (c): the retry gap after the n-th failure of a row is 1, 2, 4, 8, 16, 32 and then 60 s,
    /// counted from that failure; without a failure there is none.
    #[test]
    fn t38_6_4_16_a_the_retry_gaps_double_from_one_second_to_sixty() {
        let t = ElectrumPoolTimings::default();
        let mut row = FailureRow::default();
        assert_eq!(row.gap_lapses_at(0, t.retry_gap_base, t.retry_gap_cap), None);
        let mut now = 1_000.;
        let mut gaps = Vec::new();
        for count in 1..=9u32 {
            row.on_failure(now, count, t.keeps_failing_warn_gap, t.keeps_failing_warn_cap);
            let lapses = row.gap_lapses_at(count, t.retry_gap_base, t.retry_gap_cap).unwrap();
            gaps.push(lapses - now);
            now = lapses;
        }
        assert_eq!(gaps, [1., 2., 4., 8., 16., 32., 60., 60., 60.]);
        // Seven connections in the first 63 s (the first at 0 s), then one per 60 s.
        assert_eq!(gaps[..6].iter().sum::<f64>(), 63.);
        row.start_over();
        assert_eq!(row.gap_lapses_at(0, t.retry_gap_base, t.retry_gap_cap), None);
    }

    /// T38.6.4.16 (h): the WARN line saying that a server keeps failing comes at the third failure of a row, then at a
    /// failure no sooner than 300 s after the last line, the wait doubling up to 3600 s; a new row starts over.
    #[test]
    fn t38_6_4_16_h_the_keeps_failing_line_waits_300_s_doubling_to_3600_s() {
        let t = ElectrumPoolTimings::default();
        let (gap, cap) = (t.keeps_failing_warn_gap, t.keeps_failing_warn_cap);
        let mut row = FailureRow::default();
        assert!(!row.on_failure(0., 1, gap, cap));
        assert!(!row.on_failure(1., 2, gap, cap));
        assert!(row.on_failure(3., 3, gap, cap));
        // A failure every second from then on.
        let mut lines = vec![3.];
        for (count, second) in (4..).zip(4..14_000u32) {
            if row.on_failure(second as f64, count, gap, cap) {
                lines.push(second as f64);
            }
        }
        let waits: Vec<f64> = lines.windows(2).map(|pair| pair[1] - pair[0]).collect();
        assert_eq!(&waits[..6], &[300., 600., 1200., 2400., 3600., 3600.]);
        // The row starts over: the next line comes at its third failure again.
        row.start_over();
        assert!(!row.on_failure(14_000., 1, gap, cap));
        assert!(!row.on_failure(14_001., 2, gap, cap));
        assert!(row.on_failure(14_002., 3, gap, cap));
    }

    /// T38.6.4o.31: in production the agreed check during a confirmation wait is asked every 5 minutes (CRD ch.38
    /// R38.6.4o item 6, status note of 2026-12-14, case (iv)).
    #[test]
    fn t38_6_4o_31_the_agreed_check_interval_is_five_minutes() {
        assert_eq!(WAIT_AGREED_CHECK_INTERVAL, Duration::from_secs(300));
        assert_eq!(
            ElectrumPoolTimings::default().wait_agreed_check,
            WAIT_AGREED_CHECK_INTERVAL
        );
    }
}
