//! What each node of an EVM platform can do for a swap (CRD ch.35, status note of 2026-12-19 after T35.56; test rows
//! T35.57 to T35.61) and the answer of `node_status` (CRD ch.64, status note of 2026-12-19 after D64.3; test row
//! T64.9), with the filter route of a refused node (ch.35, status note of 2026-12-21 after T35.61, row T35.62; ch.64,
//! status note of 2026-12-21, row T64.10), and the mark of a node whose probe log reads fail at the HTTP level (ch.35,
//! status note of 2026-12-23 after T35.62, row T35.67; ch.64, status note of 2026-12-23), and the count of the requests
//! sent to the nodes (ch.35, status note of 2026-12-26 after T35.67, row T35.68 from its fifth bullet; ch.64, status note
//! of 2026-12-26).
//!
//! Every node is a stub of the transport tests, so nothing reaches a network. The probe runs on a clock the test
//! holds: no timer of the probe ends unless the test ends it, and its random delays are fixed. A test waits for the
//! probe by watching what it asks of the clock, never for a span of time.

use super::alloy_compat::node_set::NonceKind;
use super::alloy_compat::provider::provider_from_transport;
use super::alloy_compat::transport::test_support::{captured_log_lines, captured_log_lines_of_this_thread, error_body,
                                                   install_log_capture, result_body, stub_nodes_of_a_set, Call, Reply,
                                                   StubNodes};
use super::alloy_compat::transport::NODE_CUTOFF_S;
use super::alloy_compat::KdfProvider;
use super::eth_call_counts::CALL_COUNT_LINE_EVERY_S;
use super::eth_logs_window::{BackgroundOwner, REFUSED_RETRY_S};
use super::eth_node_capability::{AnswerSeen, EntryView, NodeCapabilities, ProbeClock, AFTER_HOLD_DELAY_S, FEE_METHODS,
                                 PROBE_EVERY_S, PROBE_NODE_BOUND_S};
use super::eth_tests::eth_coin_for_test_with_providers;
use super::*;
use crate::coin_work::CoinWork;
use crate::node_health::{FailureReason, NodeFailure};
use crate::rpc_command::node_status::{node_status_rpc, NodeStatusError, NodeStatusRequest};
use crate::CoinsContext;
use alloy::providers::Provider as _;
use common::request_caller::{with_caller, RequestCaller};
use common::HttpStatusCode;
use futures::channel::oneshot;
use futures::future::BoxFuture;
use http::StatusCode;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const A: &str = "http://a.example:8545";
const B: &str = "http://b.example:8545";
const C: &str = "http://c.example:8545";

/// The timestamp of block 0 of every scripted chain.
const GENESIS_TIME: u64 = 1_600_000_000;
/// The tip of every scripted chain, above *D*, so that the deep request is a real request below the tip.
const TIP: u64 = 10_000;
/// *D* for 12 s blocks and the longest default lock time of 31,200 s: 2 * 31,200 / 12 = 5,200 blocks, plus 12.
const D: u64 = 5_212;
/// The point of a node's first hour at which the clock puts its first hourly probe.
const FIRST_HOUR_S: f64 = 900.;
/// The random delay the clock gives after a hold.
const AFTER_HOLD_S: f64 = 7.5;

/// The script of one node.
#[derive(Clone)]
struct Script {
    block_time_s: u64,
    /// Whether the node serves the blocks below its tip (the probe reads the one 1,000 below it).
    serves_old_block: bool,
    /// The error message of an `eth_getLogs` that starts below the tip; `None`: it answers.
    deep_logs_error: Option<&'static str>,
    /// Whether an `eth_call` is answered with an error.
    call_reverts: bool,
    /// The error message of a state read at a block below the tip; `None`: it answers.
    past_state_error: Option<&'static str>,
    /// Whether the fee methods are answered with an error.
    fees_fail: bool,
    /// Whether the node never answers.
    hangs: bool,
    /// Whether the node never answers `eth_getLogs`; the other methods are answered.
    logs_hang: bool,
    /// Whether the node answers only when the test releases it ([`Platform::release`]).
    waits: bool,
    /// Whether the node serves the filter methods (CRD ch.17, status note of 2026-12-21 after R17.8.2); one that does
    /// not answers them with -32601 "Method not found".
    filters: bool,
    /// Whether the node answers `eth_uninstallFilter` only when the test lets it.
    holds_uninstall: bool,
    /// The HTTP status, with no body, every `eth_getLogs` is answered with; `None`: as the other fields say.
    logs_http: Option<u16>,
    /// The JSON-RPC error, with HTTP 200, every `eth_getLogs` is answered with; `None`: as the other fields say.
    logs_error: Option<(i64, &'static str)>,
    /// The HTTP status, with no body, every `eth_newFilter` is answered with; `None`: as the other fields say.
    new_filter_http: Option<u16>,
    /// Whether every request of the probe other than `eth_getLogs` fails without an answer; the check of the node is
    /// answered.
    others_fail: bool,
}

impl Default for Script {
    fn default() -> Self {
        Script {
            block_time_s: 12,
            serves_old_block: true,
            deep_logs_error: None,
            call_reverts: false,
            past_state_error: None,
            fees_fail: false,
            hangs: false,
            logs_hang: false,
            waits: false,
            filters: false,
            holds_uninstall: false,
            logs_http: None,
            logs_error: None,
            new_filter_http: None,
            others_fail: false,
        }
    }
}

#[derive(Default)]
struct World {
    scripts: Mutex<HashMap<String, Script>>,
    /// `(host, method, params)` of every request, in arrival order.
    seen: Mutex<Vec<(String, String, Json)>>,
    /// The requests that wait for the test to release their node, each with the channel of its answer.
    waiting: Mutex<Vec<(Call, oneshot::Sender<Reply>)>>,
}

fn host_of(url: &str) -> String { url.parse::<http::Uri>().unwrap().host().unwrap().to_owned() }

fn block_of(value: &Json) -> u64 { u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap() }

fn script_of(world: &World, host: &str) -> Script {
    match world.scripts.lock().unwrap().get(host) {
        Some(script) => script.clone(),
        None => panic!("no script for the node {host}"),
    }
}

fn answer(world: &World, call: &Call) -> Reply {
    world
        .seen
        .lock()
        .unwrap()
        .push((call.host.clone(), call.method.clone(), call.request["params"].clone()));
    // Taken before the script is read, so that a release cannot pass between the two.
    let mut waiting = world.waiting.lock().unwrap();
    let script = script_of(world, &call.host);
    if script.hangs || (script.logs_hang && call.method == "eth_getLogs") {
        return Reply::Hang;
    }
    if script.waits || (script.holds_uninstall && call.method == "eth_uninstallFilter") {
        let (sender, receiver) = oneshot::channel();
        let copy = Call {
            uri: call.uri.clone(),
            host: call.host.clone(),
            method: call.method.clone(),
            request: call.request.clone(),
        };
        waiting.push((copy, sender));
        return Reply::When(receiver);
    }
    drop(waiting);
    reply_to(&script, call)
}

/// What the node of `script` answers to `call`.
fn reply_to(script: &Script, call: &Call) -> Reply {
    let params = call.request["params"].clone();
    let error = |code: i64, message: &str| Reply::Body(error_body(&call.request, code, message));
    match call.method.as_str() {
        "eth_getLogs" => {
            if let Some(status) = script.logs_http {
                return Reply::Http(status, None, String::new());
            }
            if let Some((code, message)) = script.logs_error {
                return error(code, message);
            }
        },
        "eth_newFilter" => {
            if let Some(status) = script.new_filter_http {
                return Reply::Http(status, None, String::new());
            }
        },
        "eth_chainId" | "web3_clientVersion" => (),
        _ if script.others_fail => return Reply::Fail("connection refused".to_owned()),
        _ => (),
    }
    let result = match call.method.as_str() {
        "eth_getBlockByNumber" => {
            let number = if params[0] == json!("latest") {
                TIP
            } else {
                block_of(&params[0])
            };
            if number != TIP && !script.serves_old_block {
                Json::Null
            } else {
                super::eth_swap_evidence_tests::rpc_block(number, GENESIS_TIME + number * script.block_time_s)
            }
        },
        "eth_call" | "eth_getBalance" | "eth_getTransactionCount" | "eth_getCode"
            if script.past_state_error.is_some()
                && params[1].as_str().is_some_and(|block| block.starts_with("0x"))
                && block_of(&params[1]) < TIP =>
        {
            return error(-32000, script.past_state_error.unwrap_or_default());
        },
        "eth_call" if script.call_reverts => return error(3, "execution reverted"),
        "eth_call" => json!(format!("0x{}", "00".repeat(96))),
        "eth_getLogs" => match script.deep_logs_error {
            Some(message) if block_of(&params[0]["fromBlock"]) < TIP => return error(-32000, message),
            _ => json!([]),
        },
        "eth_newFilter" | "eth_getFilterLogs" | "eth_uninstallFilter" if !script.filters => {
            return error(-32601, "Method not found")
        },
        // The id carries the filter's blocks, so that the node keeps no state.
        "eth_newFilter" => json!(format!(
            "0x{:016x}{:016x}",
            block_of(&params[0]["fromBlock"]),
            block_of(&params[0]["toBlock"])
        )),
        "eth_getFilterLogs" => {
            let from = u64::from_str_radix(&params[0].as_str().unwrap()[2..18], 16).unwrap();
            match script.deep_logs_error {
                Some(message) if from < TIP => return error(-32000, message),
                _ => json!([]),
            }
        },
        "eth_uninstallFilter" => json!(true),
        "eth_gasPrice" | "eth_feeHistory" if script.fees_fail => return error(-32000, "fee data not available"),
        "eth_gasPrice" => json!("0x3b9aca00"),
        "eth_feeHistory" => json!({
            "oldestBlock": "0x1",
            "baseFeePerGas": ["0x1", "0x1"],
            "gasUsedRatio": [0.5],
            "reward": [],
        }),
        "eth_blockNumber" => json!(format!("{:#x}", TIP)),
        "eth_getBalance" | "eth_getTransactionCount" => json!("0x0"),
        "eth_getCode" => json!("0x"),
        "eth_chainId" => json!("0x1"),
        "web3_clientVersion" => json!("Geth/v1"),
        other => panic!("the scripted node does not serve `{other}`"),
    };
    Reply::Body(result_body(&call.request, &result.to_string()))
}

/// The clock of the probe in a test: now is fixed, the random delays are [`FIRST_HOUR_S`] and [`AFTER_HOLD_S`], and a
/// timer ends only when the test fires it.
struct TestClock {
    now: f64,
    /// The timers that have not been fired, with their length.
    pending: PaMutex<Vec<(f64, oneshot::Sender<()>)>>,
    /// The length of every timer the probe has asked for, in order.
    asked: PaMutex<Vec<f64>>,
}

type PaMutex<T> = parking_lot::Mutex<T>;

impl TestClock {
    fn new() -> Arc<TestClock> { TestClock::at(common::now_float()) }

    /// A clock whose now is `now`.
    fn at(now: f64) -> Arc<TestClock> {
        Arc::new(TestClock {
            now,
            pending: PaMutex::new(Vec::new()),
            asked: PaMutex::new(Vec::new()),
        })
    }

    /// How many timers of length `secs` the probe has asked for.
    fn asked(&self, secs: f64) -> usize { self.asked.lock().iter().filter(|asked| **asked == secs).count() }

    /// The lengths of the timers that have not been fired.
    fn pending(&self) -> Vec<f64> { self.pending.lock().iter().map(|(secs, _)| *secs).collect() }

    /// Fires every timer `which` picks by its length; the answer is how many.
    fn fire(&self, which: impl Fn(f64) -> bool) -> usize {
        let mut pending = self.pending.lock();
        let (fire, keep): (Vec<_>, Vec<_>) = pending.drain(..).partition(|(secs, _)| which(*secs));
        *pending = keep;
        let count = fire.len();
        for (_, sender) in fire {
            sender.send(()).ok();
        }
        count
    }
}

impl ProbeClock for TestClock {
    fn now(&self) -> f64 { self.now }

    fn random_up_to(&self, bound_s: f64) -> f64 {
        if bound_s == PROBE_EVERY_S {
            FIRST_HOUR_S
        } else {
            assert_eq!(bound_s, AFTER_HOLD_DELAY_S, "an unknown random delay");
            AFTER_HOLD_S
        }
    }

    fn sleep(&self, secs: f64) -> BoxFuture<'static, ()> {
        let (sender, receiver) = oneshot::channel();
        self.pending.lock().push((secs, sender));
        self.asked.lock().push(secs);
        Box::pin(async move {
            receiver.await.ok();
        })
    }
}

/// Waits until `done` holds, while the probe runs on the executor. The real time is only a guard against a test that
/// would wait for ever; no outcome depends on it.
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "the probe never got to: {what}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A platform over scripted nodes, with its probe's owner.
struct Platform {
    ctx: MmArc,
    coin: EthCoin,
    world: Arc<World>,
    nodes: StubNodes,
    work: Arc<CoinWork>,
}

impl Drop for Platform {
    fn drop(&mut self) { self.work.abort_all(); }
}

impl Platform {
    /// The platform ETH over the nodes `urls`, each with its script.
    fn new(urls: &[&str], scripts: &[Script]) -> Platform { Platform::listed_as("ETH", urls, scripts) }

    /// [`Platform::new`] whose nodes were listed by the activation request of `ticker`, which the lines about them name.
    fn listed_as(ticker: &str, urls: &[&str], scripts: &[Script]) -> Platform {
        let world = Arc::new(World::default());
        for (url, script) in urls.iter().zip(scripts) {
            world.scripts.lock().unwrap().insert(host_of(url), script.clone());
        }
        let handler_world = world.clone();
        let nodes = stub_nodes_of_a_set(ticker, urls, 1_000., move |call| answer(&handler_world, call));
        let (ctx, coin) = eth_coin_for_test_with_providers(
            EthCoinType::Eth,
            provider_from_transport(nodes.failover.clone()),
            nodes.web3_instances(),
            None,
            mm2_net_config::SUPPORTED_NETIDS[0],
            18,
        );
        Platform {
            ctx,
            coin,
            world,
            nodes,
            work: CoinWork::new(),
        }
    }

    /// Starts the probe on `clock`, as work of this platform.
    fn start(&self, clock: &Arc<TestClock>) -> bool {
        let owner = BackgroundOwner::of_work(self.ctx.weak(), self.work.clone());
        self.coin.start_node_probe_with(clock.clone(), owner)
    }

    fn capabilities(&self) -> &NodeCapabilities { self.coin.node_capabilities().unwrap() }

    fn index_of(&self, url: &str) -> usize {
        let mut nodes = self.coin.web3_instances.iter();
        nodes.find(|node| node.url == url).unwrap().place.index()
    }

    fn instance(&self, url: &str) -> &Web3Instance {
        let mut nodes = self.coin.web3_instances.iter();
        nodes.find(|node| node.url == url).unwrap()
    }

    fn view(&self, url: &str) -> EntryView { self.capabilities().view(self.index_of(url)).unwrap() }

    fn able(&self, url: &str) -> bool { self.coin.node_is_able(self.instance(url)) }

    /// Lets every node answer: the requests that wait are answered now, and the later ones at once.
    fn release(&self) {
        let waiting = {
            let mut waiting = self.world.waiting.lock().unwrap();
            for script in self.world.scripts.lock().unwrap().values_mut() {
                script.waits = false;
            }
            std::mem::take(&mut *waiting)
        };
        for (call, sender) in waiting {
            let reply = reply_to(&script_of(&self.world, &call.host), &call);
            sender.send(reply).ok();
        }
    }

    /// The node `url` is on hold.
    fn hold(&self, url: &str) {
        let place = &self.instance(url).place;
        let now = common::now_float();
        place
            .set()
            .book()
            .failed(place.index(), now, now, NodeFailure::new(FailureReason::Unreachable));
        assert!(place.health().is_some_and(|health| health.reason.is_some()), "no hold");
    }

    /// The node `url` refused log reads.
    fn refuse_logs(&self, url: &str) {
        self.coin
            .logs_window
            .refuse_node_for_test(&self.instance(url).scan_name());
    }

    /// `(method, params)` of every request the node `url` got.
    fn asked(&self, url: &str) -> Vec<(String, Json)> {
        let host = host_of(url);
        let seen = self.world.seen.lock().unwrap();
        seen.iter()
            .filter(|(seen_host, _, _)| *seen_host == host)
            .map(|(_, method, params)| (method.clone(), params.clone()))
            .collect()
    }

    /// The methods of the probe that the node `url` got, without those of its check.
    fn probe_methods(&self, url: &str) -> Vec<String> {
        let mut methods: Vec<String> = self.asked(url).into_iter().map(|(method, _)| method).collect();
        methods.retain(|method| method != "eth_chainId" && method != "web3_clientVersion");
        methods
    }

    /// The blocks of every `eth_getLogs` the node `url` got, as `(from, to)`.
    fn log_ranges(&self, url: &str) -> Vec<(u64, u64)> {
        self.asked(url)
            .into_iter()
            .filter(|(method, _)| method == "eth_getLogs")
            .map(|(_, params)| (block_of(&params[0]["fromBlock"]), block_of(&params[0]["toBlock"])))
            .collect()
    }
}

/// The hourly timer of every node of the platform has been asked for: the probe of each node has ended.
fn wait_for_probes(clock: &TestClock, count: usize) {
    wait_until("the end of the probes", || clock.asked(FIRST_HOUR_S) >= count);
}

fn works_everywhere() -> BTreeMap<String, CallState> {
    FEE_METHODS
        .iter()
        .map(|method| ((*method).to_owned(), CallState::Works))
        .collect()
}

// ---- T35.57 The probe ----

/// T35.57: the start of the probe returns at once, before any node has answered; the probe then fills each entry.
#[test]
fn t35_57_the_probe_does_not_delay_the_activation_and_fills_each_entry() {
    let platform = Platform::new(&[A, B, C], &[Script::default(), Script::default(), Script::default()]);
    platform
        .world
        .scripts
        .lock()
        .unwrap()
        .values_mut()
        .for_each(|script| script.waits = true);
    let clock = TestClock::new();
    assert!(platform.start(&clock), "the platform starts a probe");
    // Nothing has answered yet, and the start has returned.
    for url in [A, B, C] {
        assert_eq!(platform.view(url).last_probe, None);
    }
    // Every node now answers, also the requests that waited; the timers of the first round end. A request that waited
    // is answered here, not cut by a bound of the transport: the check of a node runs on real time, and a check cut so
    // would hold up the node's next round.
    platform.release();
    wait_until("the first requests", || clock.asked(NODE_CUTOFF_S) >= 3);
    clock.fire(|secs| secs == NODE_CUTOFF_S || secs == PROBE_NODE_BOUND_S);
    wait_for_probes(&clock, 3);
    // The second round of probes, once the hourly timers fire, finds the nodes answering.
    clock.fire(|secs| secs == FIRST_HOUR_S);
    wait_until("the hourly timers", || clock.asked(PROBE_EVERY_S) >= 3);
    for url in [A, B, C] {
        let view = platform.view(url);
        assert_eq!(view.lookback, Lookback::Reaches { depth: D }, "{url}");
        assert_eq!(view.contract_call, CallState::Works, "{url}");
        assert_eq!(view.fee_calls, works_everywhere(), "{url}");
        assert_eq!(view.last_probe, Some(clock.now as u64), "{url}");
        assert_eq!(platform.log_ranges(url).last(), Some(&(TIP - D, TIP - D)), "{url}");
        assert!(platform.log_ranges(url).contains(&(TIP, TIP)), "{url}");
    }
    assert_eq!(platform.capabilities().depth(), Some(D));
}

/// T35.57: a held node is not probed; once its hold ends it is probed once, after the random delay.
#[test]
fn t35_57_a_held_node_is_probed_once_after_its_hold_ends() {
    let platform = Platform::new(&[A, B, C], &[Script::default(), Script::default(), Script::default()]);
    platform.hold(A);
    let clock = TestClock::new();
    assert!(platform.start(&clock));
    wait_for_probes(&clock, 2);
    let is_hold_timer = |secs: f64| ![NODE_CUTOFF_S, PROBE_NODE_BOUND_S, FIRST_HOUR_S, PROBE_EVERY_S].contains(&secs);
    wait_until("the timer of the hold", || {
        clock.pending().into_iter().any(is_hold_timer)
    });
    assert_eq!(platform.probe_methods(A), Vec::<String>::new(), "a held node is probed");
    assert_eq!(platform.view(A).last_probe, None);
    let hold_timer = clock.pending().into_iter().find(|secs| is_hold_timer(*secs)).unwrap();
    let until = platform.instance(A).place.health().unwrap().hold_until.unwrap();
    assert_eq!(
        hold_timer,
        (until - clock.now).max(0.) + AFTER_HOLD_S,
        "the wait is the hold and the delay"
    );

    // The hold ends.
    let place = &platform.instance(A).place;
    place.set().book().lapse_for_test(place.index());
    assert_eq!(clock.fire(is_hold_timer), 1);
    wait_for_probes(&clock, 3);
    let latest_reads = platform
        .asked(A)
        .into_iter()
        .filter(|(method, params)| method == "eth_getBlockByNumber" && params[0] == json!("latest"))
        .count();
    assert_eq!(latest_reads, 1, "the node is probed once");
    assert_eq!(platform.view(A).lookback, Lookback::Reaches { depth: D });
}

/// T35.57: a token of the platform starts no probe and sends nothing.
#[test]
fn t35_57_a_token_starts_no_probe() {
    let platform = Platform::new(&[A, B], &[Script::default(), Script::default()]);
    let (_ctx, token) = eth_coin_for_test_with_providers(
        EthCoinType::Erc20 {
            platform: "ETH".to_owned(),
            token_addr: Address::from_low_u64_be(7),
        },
        provider_from_transport(platform.nodes.failover.clone()),
        platform.coin.web3_instances.clone(),
        None,
        mm2_net_config::SUPPORTED_NETIDS[0],
        18,
    );
    let clock = TestClock::new();
    let owner = BackgroundOwner::of_work(platform.ctx.weak(), platform.work.clone());
    assert!(!token.start_node_probe_with(clock.clone(), owner));
    assert!(clock.asked.lock().is_empty(), "the token started a probe");
    assert!(platform.nodes.sender.calls().is_empty(), "the token sent a request");
}

/// T35.57: the probe of one node takes at most 60 s and each of its requests at most 10 s, also when the node never
/// answers.
#[test]
fn t35_57_the_probe_of_a_node_stays_within_its_bounds() {
    let hanging = Script {
        hangs: true,
        ..Script::default()
    };
    // Each request ends at its own bound.
    let platform = Platform::new(&[A], &[hanging.clone()]);
    let clock = TestClock::new();
    assert!(platform.start(&clock));
    wait_until("the bound of the node", || clock.asked(PROBE_NODE_BOUND_S) == 1);
    let mut cut = 0;
    while clock.asked(FIRST_HOUR_S) == 0 {
        wait_until("a request or the end", || {
            clock.pending().contains(&NODE_CUTOFF_S) || clock.asked(FIRST_HOUR_S) == 1
        });
        cut += clock.fire(|secs| secs == NODE_CUTOFF_S);
    }
    // The newest block, the contract call and the two fee methods; no log read without a tip.
    assert_eq!(cut, 4, "every request has the bound of 10 s");
    assert!(platform.log_ranges(A).is_empty());
    assert!(platform.view(A).last_probe.is_some());
    for bound in platform.nodes.sender.bounds() {
        assert!(bound <= NODE_CUTOFF_S, "a request was sent with the bound {bound}");
    }

    // The whole probe ends at its bound.
    let platform = Platform::new(&[A], &[hanging]);
    let clock = TestClock::new();
    assert!(platform.start(&clock));
    wait_until("the first request", || clock.asked(NODE_CUTOFF_S) == 1);
    assert_eq!(clock.fire(|secs| secs == PROBE_NODE_BOUND_S), 1);
    wait_for_probes(&clock, 1);
    let asked = platform.nodes.sender.calls().len();
    assert!(platform.view(A).last_probe.is_some());
    assert_eq!(clock.asked(NODE_CUTOFF_S), 1, "the probe went on after its bound");
    assert_eq!(platform.nodes.sender.calls().len(), asked);
}

// ---- T35.58 Depth ----

/// T35.58: with 12 s blocks, D is 1,312 blocks for the lock time of 7,800 s, and 5,212 blocks for the longest default
/// lock time of 31,200 s the probe uses.
#[test]
fn t35_58_the_swap_depth_of_12_s_blocks_is_1312_for_7800_s_and_5212_for_the_default_lock() {
    assert_eq!(swap_depth(12., 7_800), Some(1_312));
    assert_eq!(DEFAULT_SWAP_LOCK_S, 31_200);
    assert_eq!(swap_depth(12., DEFAULT_SWAP_LOCK_S), Some(5_212));
    assert_eq!(swap_depth(12., DEFAULT_SWAP_LOCK_S), Some(D));
    assert_eq!(swap_depth(0., 7_800), None);
    assert_eq!(swap_depth(f64::NAN, 7_800), None);
    // Rounded up: 15,600 / 13 = 1,200; 15,600 / 7 = 2,228.57...
    assert_eq!(swap_depth(13., 7_800), Some(1_212));
    assert_eq!(swap_depth(7., 7_800), Some(2_241));
}

/// T35.58: a node that answers the deep log request reaches D; one that fails it with "missing trie node" is short at
/// D and not able.
#[test]
fn t35_58_the_deep_log_request_finds_the_lookback() {
    let pruned = Script {
        deep_logs_error: Some("missing trie node 0x1234 (path )"),
        ..Script::default()
    };
    let platform = Platform::new(&[A, B], &[Script::default(), pruned]);
    let clock = TestClock::new();
    assert!(platform.start(&clock));
    wait_for_probes(&clock, 2);
    assert_eq!(platform.capabilities().depth(), Some(D));
    assert_eq!(platform.view(A).lookback, Lookback::Reaches { depth: D });
    assert!(platform.able(A));
    assert_eq!(platform.view(B).lookback, Lookback::Short { depth: D });
    assert!(!platform.able(B), "a node short at D is able");
}

/// T35.58: when the block time cannot be read there is no deep request, and the lookback stays unknown.
#[test]
fn t35_58_no_deep_request_without_a_block_time() {
    let no_old_block = Script {
        serves_old_block: false,
        ..Script::default()
    };
    let platform = Platform::new(&[A], &[no_old_block]);
    let clock = TestClock::new();
    assert!(platform.start(&clock));
    wait_for_probes(&clock, 1);
    assert_eq!(platform.capabilities().depth(), None);
    assert_eq!(
        platform.log_ranges(A),
        vec![(TIP, TIP)],
        "a deep request without a block time"
    );
    assert_eq!(platform.view(A).lookback, Lookback::Unknown);
    assert!(platform.able(A));
    // The rest of the probe ran.
    assert_eq!(platform.view(A).contract_call, CallState::Works);
    assert_eq!(platform.view(A).fee_calls, works_everywhere());
}

/// The record of the nodes a, b and c, outside any coin.
fn record_of_three() -> NodeCapabilities { NodeCapabilities::new(vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]) }

/// T35.58: *D* is the swap depth of the median of the block times the nodes have measured; with an even number of
/// them, of the smaller middle value. A node's next measurement replaces its own and moves *D* by the same rule.
#[test]
fn t35_58_the_swap_depth_is_that_of_the_median_block_time() {
    // 12 s, 12 s and then 1 s: the median is 12 s, whichever node measured last.
    let caps = record_of_three();
    assert!(caps.measured_block_time(0, 12.));
    assert!(caps.measured_block_time(1, 12.));
    assert!(caps.measured_block_time(2, 1.));
    assert_eq!(caps.depth(), Some(D));
    // The next probe of a measures 1 s: the median of 1 s, 12 s and 1 s is 1 s, 2 * 31,200 / 1 + 12.
    assert!(caps.measured_block_time(0, 1.));
    assert_eq!(caps.depth(), Some(62_412));
    // A probe that cannot read a block time keeps the node's last one, and D with it.
    assert!(!caps.measured_block_time(1, 0.));
    assert!(!caps.measured_block_time(1, f64::NAN));
    assert_eq!(caps.depth(), Some(62_412));

    // Two nodes of 12 s and 3 s: the smaller middle value, 3 s, decides, 2 * 31,200 / 3 + 12; in either order.
    for (first, second) in [(12., 3.), (3., 12.)] {
        let caps = record_of_three();
        assert!(caps.measured_block_time(0, first));
        assert!(caps.measured_block_time(1, second));
        assert_eq!(caps.depth(), Some(20_812), "{first} s, then {second} s");
    }
}

/// T35.58: the probe of each node measures that node's block time, and D follows their median.
#[test]
fn t35_58_the_probes_give_the_depth_of_the_median_block_time() {
    let block_time = |block_time_s| Script {
        block_time_s,
        ..Script::default()
    };
    let platform = Platform::new(&[A, B, C], &[block_time(12), block_time(12), block_time(1)]);
    let clock = TestClock::new();
    assert!(platform.start(&clock));
    wait_for_probes(&clock, 3);
    assert_eq!(platform.capabilities().depth(), Some(D));

    let platform = Platform::new(&[A, B], &[block_time(12), block_time(3)]);
    let clock = TestClock::new();
    assert!(platform.start(&clock));
    wait_for_probes(&clock, 2);
    assert_eq!(platform.capabilities().depth(), Some(20_812));
}

// ---- T35.59 Learning ----

/// The JSON body of a request `method` with `params`.
fn body_of(method: &str, params: Json) -> Vec<u8> {
    json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params })
        .to_string()
        .into_bytes()
}

/// T35.59: a log read is counted from the answering node's own tip. A higher tip another node reports moves neither
/// "reaches" nor a short, and a read on a node that has reported no tip changes nothing.
#[test]
fn t35_59_a_log_read_counts_from_the_answering_nodes_own_tip() {
    let caps = record_of_three();
    let (a, b, c) = (0, 1, 2);
    // a reports the tip 10,000; b reports 20,000, from a read of the newest block.
    caps.learn(
        a,
        "eth_blockNumber",
        &body_of("eth_blockNumber", json!([])),
        AnswerSeen::Result("\"0x2710\""),
    );
    caps.learn(
        b,
        "eth_getBlockByNumber",
        &body_of("eth_getBlockByNumber", json!(["latest", false])),
        AnswerSeen::Result(&json!({ "number": "0x4e20" }).to_string()),
    );
    assert_eq!(
        (caps.tip_of(a), caps.tip_of(b), caps.tip_of(c)),
        (Some(10_000), Some(20_000), None)
    );

    let logs_from = |from: u64| body_of("eth_getLogs", json!([{ "fromBlock": at(from), "toBlock": "latest" }]));
    // An answered log read on a from block 9,000: 1,000 below a's tip, not 11,000 below b's.
    caps.learn(a, "eth_getLogs", &logs_from(9_000), AnswerSeen::Result("[]"));
    assert_eq!(caps.lookback(a), Lookback::Reaches { depth: 1_000 });
    // A lookback failure on a from block 9,000: short at 1,000.
    caps.learn(
        a,
        "eth_getLogs",
        &logs_from(9_000),
        AnswerSeen::Error("missing trie node 0x1234 (path )"),
    );
    assert_eq!(caps.lookback(a), Lookback::Short { depth: 1_000 });
    // c has reported no tip: neither an answer nor a lookback failure teaches anything.
    caps.learn(c, "eth_getLogs", &logs_from(9_000), AnswerSeen::Result("[]"));
    caps.learn(
        c,
        "eth_getLogs",
        &logs_from(9_000),
        AnswerSeen::Error("missing trie node 0x1234 (path )"),
    );
    assert_eq!(caps.lookback(c), Lookback::Unknown);
}

/// Sends `method` with `params` through `provider`, as a swap read would.
fn read(provider: &KdfProvider, method: &'static str, params: Json) -> Result<Json, String> {
    let provider = provider.clone();
    common::block_on(async move {
        provider
            .client()
            .request::<_, Json>(method, params)
            .await
            .map_err(|e| e.to_string())
    })
}

fn at(block: u64) -> Json { json!(format!("{:#x}", block)) }

/// T35.59: answers of the coin's own log reads move the lookback, and an answered `eth_call` of the swap contract
/// sets "works"; a state read at a past block, answered or failed with "missing trie node", and a failed swap
/// `eth_call` change nothing. A node asked on its own and the failover path both teach the record.
#[test]
fn t35_59_every_answer_teaches_the_record() {
    let platform = Platform::new(&[A, B], &[Script::default(), Script::default()]);
    let caps = platform.capabilities();
    caps.add_swap_contracts([platform.coin.swap_contract_address]);
    let contract = format!("{:#x}", platform.coin.swap_contract_address);
    let a = platform.instance(A).web3.clone();

    // The tip, from a read of the newest block.
    read(&a, "eth_blockNumber", json!([])).unwrap();
    assert_eq!(caps.tip_of(platform.index_of(A)), Some(TIP));
    assert_eq!(
        platform.view(A).lookback,
        Lookback::Unknown,
        "a read at the tip moves the lookback"
    );

    // An answered log read at d = 1,000 raises "reaches" to 1,000.
    let filter = |from: u64| json!([{ "fromBlock": at(from), "toBlock": at(TIP), "address": contract }]);
    read(&a, "eth_getLogs", filter(TIP - 1_000)).unwrap();
    assert_eq!(platform.view(A).lookback, Lookback::Reaches { depth: 1_000 });
    // A shallower answer does not lower it.
    read(&a, "eth_getLogs", filter(TIP - 10)).unwrap();
    assert_eq!(platform.view(A).lookback, Lookback::Reaches { depth: 1_000 });

    // A failure with a lookback phrase sets "short", the lowest one stays, and an answer at or below it ends it.
    platform
        .world
        .scripts
        .lock()
        .unwrap()
        .get_mut("a.example")
        .unwrap()
        .deep_logs_error = Some("missing trie node");
    read(&a, "eth_getLogs", filter(TIP - 3_000)).unwrap_err();
    assert_eq!(platform.view(A).lookback, Lookback::Short { depth: 3_000 });
    read(&a, "eth_getLogs", filter(TIP - 2_000)).unwrap_err();
    read(&a, "eth_getLogs", filter(TIP - 2_500)).unwrap_err();
    assert_eq!(platform.view(A).lookback, Lookback::Short { depth: 2_000 });
    platform
        .world
        .scripts
        .lock()
        .unwrap()
        .get_mut("a.example")
        .unwrap()
        .deep_logs_error = None;
    read(&a, "eth_getLogs", filter(TIP - 2_000)).unwrap();
    assert_eq!(platform.view(A).lookback, Lookback::Reaches { depth: 2_000 });

    // A state read at a past block teaches nothing about the lookback (a node may keep only recent state and still
    // serve the logs a swap reads). An answered one does not raise "reaches", on a node asked on its own nor on the
    // failover path.
    let other = format!("{:#x}", Address::from_low_u64_be(9));
    let before = [platform.view(A).lookback, platform.view(B).lookback];
    read(
        &platform.coin.web3,
        "eth_getBalance",
        json!([contract, at(TIP - 2_200)]),
    )
    .unwrap();
    read(&a, "eth_getBalance", json!([contract, at(TIP - 2_300)])).unwrap();
    read(&a, "eth_getTransactionCount", json!([contract, at(TIP - 2_400)])).unwrap();
    read(&a, "eth_getCode", json!([contract, at(TIP - 2_500)])).unwrap();
    read(&a, "eth_call", json!([{ "to": other, "data": "0x" }, at(TIP - 2_600)])).unwrap();
    assert_eq!(
        [platform.view(A).lookback, platform.view(B).lookback],
        before,
        "an answered state read moved the lookback"
    );
    // One that fails with "missing trie node" at or below D does not set "short": the node stays able.
    caps.set_depth(D);
    for url in [A, B] {
        platform
            .world
            .scripts
            .lock()
            .unwrap()
            .get_mut(&host_of(url))
            .unwrap()
            .past_state_error = Some("missing trie node 0x5ab1 (path )");
    }
    let node_b = platform.instance(B).web3.clone();
    for node in [&a, &node_b, &platform.coin.web3] {
        read(node, "eth_getBalance", json!([contract, at(TIP - 1_000)])).unwrap_err();
        read(node, "eth_getTransactionCount", json!([contract, at(TIP - 1_000)])).unwrap_err();
        read(node, "eth_getCode", json!([contract, at(TIP - 1_000)])).unwrap_err();
        read(
            node,
            "eth_call",
            json!([{ "to": other, "data": "0x" }, at(TIP - 1_000)]),
        )
        .unwrap_err();
    }
    assert_eq!(
        [platform.view(A).lookback, platform.view(B).lookback],
        before,
        "a failed state read moved the lookback"
    );
    assert!(
        platform.able(A) && platform.able(B),
        "a failed state read made a node not able"
    );
    for url in [A, B] {
        platform
            .world
            .scripts
            .lock()
            .unwrap()
            .get_mut(&host_of(url))
            .unwrap()
            .past_state_error = None;
    }

    // An answered `eth_call` of the swap contract sets "works"; a call of another contract does not.
    let b = platform.instance(B).web3.clone();
    read(
        &b,
        "eth_call",
        json!([{ "to": format!("{:#x}", Address::from_low_u64_be(9)), "data": "0x" }, "latest"]),
    )
    .unwrap();
    assert_eq!(platform.view(B).contract_call, CallState::Unknown);
    read(&b, "eth_call", json!([{ "to": contract, "data": "0x" }, "latest"])).unwrap();
    assert_eq!(platform.view(B).contract_call, CallState::Works);
    // A failed swap `eth_call` changes nothing: neither "failed" nor the lookback.
    platform
        .world
        .scripts
        .lock()
        .unwrap()
        .get_mut("a.example")
        .unwrap()
        .call_reverts = true;
    let before = platform.view(A);
    read(
        &a,
        "eth_call",
        json!([{ "to": contract, "data": "0x" }, at(TIP - 4_000)]),
    )
    .unwrap_err();
    assert_eq!(platform.view(A), before);
    assert_eq!(platform.view(A).contract_call, CallState::Unknown);
}

// ---- T35.60 Able ----

/// T35.60: serving and unknown, and serving and reaching D, are able; refused is not; short at D or below is not;
/// short above D is. A hold changes none of it.
#[test]
fn t35_60_which_nodes_are_able() {
    let platform = Platform::new(&[A, B, C], &[Script::default(), Script::default(), Script::default()]);
    let caps = platform.capabilities();
    caps.set_depth(D);
    let (a, b) = (platform.index_of(A), platform.index_of(B));

    assert_eq!(platform.view(A).lookback, Lookback::Unknown);
    assert!(platform.able(A), "serving and unknown is not able");
    caps.answered_at(b, D);
    assert!(platform.able(B), "serving and reaching D is not able");
    platform.refuse_logs(C);
    assert!(!platform.able(C), "a refused node is able");

    caps.short_at(a, D);
    assert!(!platform.able(A), "a node short at D is able");
    caps.short_at(b, D - 1);
    assert!(!platform.able(B), "a node short below D is able");
    assert_eq!(platform.coin.able_hosts(), 0);

    // Short above D: able.
    let other = Platform::new(&[A, B], &[Script::default(), Script::default()]);
    other.capabilities().set_depth(D);
    other.capabilities().short_at(other.index_of(A), D + 1);
    assert!(other.able(A), "a node short above D is not able");

    // A hold changes nothing.
    other.hold(A);
    assert!(other.able(A), "a held node is not able");
    other.hold(B);
    assert!(other.able(B), "a held unknown node is not able");
    assert_eq!(other.coin.able_hosts(), 2);
    platform.hold(A);
    assert!(!platform.able(A), "a hold made a short node able");
}

// ---- T35.61 Log lines ----

/// T35.61: a node short at D writes one WARN line, then one INFO line when it reaches D again; a probe that finds a
/// failed fee call writes one INFO line.
#[test]
fn t35_61_the_log_lines_of_a_short_node_and_a_failed_fee_call() {
    let captured = install_log_capture();
    let platform = Platform::new(&[A, B], &[Script::default(), Script::default()]);
    let caps = platform.capabilities();
    let a = platform.index_of(A);
    let name = platform.instance(A).scan_name();
    let lines_of = |level: &str, text: &str| {
        captured_log_lines_of_this_thread()
            .into_iter()
            .filter(|line| line.starts_with(level) && line.contains(&name) && line.contains(text))
            .count()
    };

    caps.set_depth(D);
    caps.short_at(a, 1_000);
    caps.short_at(a, 900);
    caps.short_at(a, 800);
    caps.answered_at(a, D);
    caps.short_at(a, 700);
    caps.probe_fee_call(a, "eth_feeHistory", false);
    caps.probe_fee_call(a, "eth_feeHistory", false);
    caps.probe_fee_call(a, "eth_gasPrice", true);
    if !captured {
        return;
    }
    let warn = lines_of("WARN", "blocks below the tip, within the swap depth of 5212 blocks");
    assert_eq!(warn, 1, "one WARN line per node and session");
    assert_eq!(
        lines_of("WARN", "cannot read 1000 blocks below the tip"),
        1,
        "the line names the depth"
    );
    assert_eq!(lines_of("INFO", "answers 5212 blocks below the tip again"), 1);
    assert_eq!(lines_of("INFO", "failed the probe's eth_feeHistory"), 1);
    assert_eq!(lines_of("INFO", "failed the probe's eth_gasPrice"), 0);
}

// ---- T35.62 A node that serves logs only through a filter ----

/// A node that serves the filter methods.
fn serves_filters() -> Script {
    Script {
        filters: true,
        ..Script::default()
    }
}

/// The blocks of every `eth_newFilter` the node `url` got, as `(from, to)`.
fn filter_ranges(platform: &Platform, url: &str) -> Vec<(u64, u64)> {
    platform
        .asked(url)
        .into_iter()
        .filter(|(method, _)| method == "eth_newFilter")
        .map(|(_, params)| (block_of(&params[0]["fromBlock"]), block_of(&params[0]["toBlock"])))
        .collect()
}

fn filter_state(platform: &Platform, url: &str) -> FilterLogs {
    platform
        .coin
        .logs_window
        .filter_logs(&platform.instance(url).scan_name())
}

/// T35.62, first sentence: a refused node that serves filters is probed through the filter route at the tip and at
/// D; it becomes works, reaches D and is able. A serving node is probed with `eth_getLogs`.
#[test]
fn t35_62_a_refused_node_is_probed_through_a_filter_and_is_able() {
    let platform = Platform::new(&[A, B], &[serves_filters(), serves_filters()]);
    platform.refuse_logs(A);
    let clock = TestClock::new();
    assert!(platform.start(&clock));
    wait_for_probes(&clock, 2);
    assert_eq!(platform.capabilities().depth(), Some(D));
    assert_eq!(platform.log_ranges(A), vec![], "the refused node was sent eth_getLogs");
    let ranges = filter_ranges(&platform, A);
    assert!(ranges.contains(&(TIP, TIP)), "{ranges:?}");
    assert_eq!(ranges.last(), Some(&(TIP - D, TIP - D)));
    assert_eq!(filter_state(&platform, A), FilterLogs::Works);
    assert_eq!(platform.view(A).lookback, Lookback::Reaches { depth: D });
    assert!(
        platform.able(A),
        "a refused node whose filter works and reaches D is not able"
    );

    assert_eq!(filter_ranges(&platform, B), vec![], "a serving node was sent a filter");
    assert_eq!(platform.log_ranges(B).last(), Some(&(TIP - D, TIP - D)));
    assert_eq!(platform.coin.able_hosts(), 2);
}

/// T35.62, second sentence: the same node with a short at D through the filter route is not able.
#[test]
fn t35_62_a_short_through_the_filter_route_is_not_able() {
    let pruned = Script {
        deep_logs_error: Some("missing trie node 0x1234 (path )"),
        ..serves_filters()
    };
    let platform = Platform::new(&[A], &[pruned]);
    platform.refuse_logs(A);
    let clock = TestClock::new();
    assert!(platform.start(&clock));
    wait_for_probes(&clock, 1);
    assert_eq!(platform.capabilities().depth(), Some(D));
    assert_eq!(platform.log_ranges(A), vec![]);
    assert_eq!(filter_ranges(&platform, A).last(), Some(&(TIP - D, TIP - D)));
    assert_eq!(
        filter_state(&platform, A),
        FilterLogs::Works,
        "a lookback failure changed the route"
    );
    assert_eq!(platform.view(A).lookback, Lookback::Short { depth: D });
    assert!(!platform.able(A), "a node short at D through the filter route is able");
}

/// T35.62, last sentence: a refused node whose filter state is unknown or not usable is not able; one whose filter
/// works is.
#[test]
fn t35_62_a_refused_node_is_able_only_while_its_filter_works() {
    let platform = Platform::new(&[A, B, C], &[Script::default(), Script::default(), Script::default()]);
    platform.capabilities().set_depth(D);
    let window = &platform.coin.logs_window;
    for (url, state) in [
        (A, FilterLogs::Works),
        (B, FilterLogs::Unknown),
        (C, FilterLogs::NotUsable { since: 1_700_000_000 }),
    ] {
        platform.refuse_logs(url);
        window.set_filter_logs_for_test(&platform.instance(url).scan_name(), state);
    }
    assert!(platform.able(A), "a refused node whose filter works is not able");
    assert!(!platform.able(B), "a refused node whose filter is unknown is able");
    assert!(!platform.able(C), "a refused node whose filter is not usable is able");
    assert_eq!(platform.coin.able_hosts(), 1);
}

/// T17.8.28, second row (ch.17, status note of 2026-12-21 after R17.8.2, item 5): a lookback answer of the filter
/// route is an ordinary failure and sets the node short at the depth of the read, counted from its own tip.
#[test]
fn t17_8_28_a_lookback_answer_on_the_filter_route_sets_the_node_short() {
    let pruned = Script {
        deep_logs_error: Some("missing trie node 0x1234 (path )"),
        ..serves_filters()
    };
    let platform = Platform::new(&[A], &[pruned]);
    platform.refuse_logs(A);
    let a = platform.instance(A).web3.clone();
    read(&a, "eth_blockNumber", json!([])).unwrap();
    let querier = platform.coin.logs_querier_on(a);
    let at = TIP - 1_000;
    let read = common::block_on(querier.get_logs(H256::zero(), platform.coin.swap_contract_address, at, at));
    read.expect_err("the node cannot read that deep");
    assert_eq!(platform.log_ranges(A), vec![]);
    assert_eq!(filter_ranges(&platform, A), vec![(at, at)]);
    assert_eq!(platform.view(A).lookback, Lookback::Short { depth: 1_000 });
    assert_eq!(
        filter_state(&platform, A),
        FilterLogs::Unknown,
        "a lookback answer changed the route"
    );
}

/// T17.8.31, last row (ch.17, status note of 2026-12-21 after R17.8.2, item 4): the first log request of the probe is
/// the hourly try of the refused node, which gets no answer within the bound of the probe's request; the probe then
/// reads the block at the swap depth through the filter route, without another try.
#[test]
fn t17_8_31_the_probe_reaches_the_swap_depth_after_a_try_without_an_answer() {
    let platform = Platform::new(&[A], &[Script {
        logs_hang: true,
        ..serves_filters()
    }]);
    platform.refuse_logs(A);
    let window = &platform.coin.logs_window;
    window.advance_skip_clock(REFUSED_RETRY_S);
    // Only the clock of the test ends a request.
    window.set_request_cutoff(|| Box::pin(futures::future::pending()));
    let clock = TestClock::new();
    assert!(platform.start(&clock));
    wait_until("the try", || !platform.log_ranges(A).is_empty());
    assert!(clock.fire(|secs| secs == NODE_CUTOFF_S) > 0);
    wait_for_probes(&clock, 1);
    assert_eq!(platform.capabilities().depth(), Some(D));
    assert_eq!(platform.log_ranges(A), vec![(TIP, TIP)], "not one try");
    assert_eq!(filter_ranges(&platform, A), vec![(TIP - D, TIP - D)]);
    assert_eq!(filter_state(&platform, A), FilterLogs::Works);
    assert_eq!(platform.view(A).lookback, Lookback::Reaches { depth: D });
    assert!(platform.able(A));
}

/// T17.8.26, last row, with the owners the coin itself gives its reads: the uninstall of a read of one node and that
/// of a read over the failover path are work of the registered coin, and end when the coin is removed.
#[test]
fn t17_8_26_the_uninstall_is_work_of_the_registered_coin_on_both_paths() {
    for failover in [false, true] {
        let platform = Platform::new(&[A], &[Script {
            holds_uninstall: true,
            ..serves_filters()
        }]);
        let coins_ctx = CoinsContext::from_ctx(&platform.ctx).unwrap();
        common::block_on(coins_ctx.add_coin(platform.coin.clone().into())).unwrap();
        platform.refuse_logs(A);
        let querier = if failover {
            platform.coin.logs_querier()
        } else {
            platform.coin.logs_querier_on(platform.instance(A).web3.clone())
        };
        let contract = platform.coin.swap_contract_address;
        common::block_on(querier.get_logs(H256::zero(), contract, TIP, TIP)).expect("the read through a filter");
        assert_eq!(platform.log_ranges(A), vec![], "failover: {failover}");
        wait_until("the uninstall", || platform.world.waiting.lock().unwrap().len() == 1);
        let ended = || platform.world.waiting.lock().unwrap()[0].1.is_canceled();
        assert!(!ended(), "the uninstall ended before its answer, failover: {failover}");

        let removed = common::block_on(coins_ctx.coins.lock()).remove("ETH");
        let (_, work) = removed.expect("the coin is registered");
        assert_eq!(
            work.len(),
            1,
            "the uninstall is not work of the coin, failover: {failover}"
        );
        work.abort_all();
        wait_until("the end of the uninstall", ended);
    }
}

// ---- T35.67 A node whose probe log reads fail at the HTTP level ----

/// A node that answers every `eth_getLogs` with the HTTP status `status` and no JSON-RPC body, and every other request
/// with a result.
fn logs_with_status(status: u16) -> Script {
    Script {
        logs_http: Some(status),
        ..Script::default()
    }
}

/// A node that answers every `eth_getLogs` with the JSON-RPC error `code` and `message` with HTTP 200, and every other
/// request with a result.
fn logs_with_error(code: i64, message: &'static str) -> Script {
    Script {
        logs_error: Some((code, message)),
        ..Script::default()
    }
}

/// `log_probe_failed` and `able` of the node at `position` (from 0) in the answer of `node_status`.
fn mark_and_able(platform: &Platform, position: usize) -> (Json, Json) {
    let status = serde_json::to_value(platform.coin.node_status()).unwrap();
    let node = &status["nodes"][position];
    (node["log_probe_failed"].clone(), node["able"].clone())
}

/// The mark of `node_status` with `reason` since the time `since` of a probe's clock.
fn mark(reason: &str, since: f64) -> Json { json!({ "reason": reason, "since": since as u64 }) }

/// One probe of the node `url` on `clock`, on this thread. Every request of it must be answered at once: no timer of
/// the clock ends here.
fn probe_now(platform: &Platform, url: &str, clock: &Arc<TestClock>) {
    common::block_on(platform.coin.probe_node(platform.instance(url), &**clock));
}

/// Changes the script of the node `url`.
fn rescript(platform: &Platform, url: &str, change: impl FnOnce(&mut Script)) {
    change(platform.world.scripts.lock().unwrap().get_mut(&host_of(url)).unwrap());
}

/// A swap read of the logs of block `at` over the coin's failover path.
fn swap_log_read(platform: &Platform, at: u64) -> Result<(), String> {
    let querier = platform.coin.logs_querier();
    common::block_on(querier.get_logs(H256::zero(), platform.coin.swap_contract_address, at, at)).map(|_| ())
}

/// T35.67, first sentences (the lab timeline): a node that answers every `eth_getLogs` with HTTP 429 and no JSON-RPC
/// body, and every other request with a result, has the mark with reason `slow_down` after its probe and is not able;
/// `node_status` shows the mark and `able: false`, and `able_hosts` drops by one. A second probe keeps the first time.
#[test]
fn t35_67_a_node_whose_probe_log_requests_get_http_429_is_marked_and_not_able() {
    let platform = Platform::new(&[A, B], &[logs_with_status(429), Script::default()]);
    assert_eq!(platform.coin.able_hosts(), 2);
    let clock = TestClock::new();
    assert!(platform.start(&clock));
    wait_for_probes(&clock, 2);
    let ranges = platform.log_ranges(A);
    assert!(ranges.contains(&(TIP, TIP)), "no log request at the tip: {ranges:?}");
    assert!(ranges.contains(&(TIP - D, TIP - D)), "no log request at D: {ranges:?}");
    assert_eq!(
        mark_and_able(&platform, 0),
        (mark("slow_down", clock.now), json!(false)),
        "the node with HTTP 429 on its log requests"
    );
    assert!(!platform.able(A), "a node whose log probe failed is able");
    assert_eq!(mark_and_able(&platform, 1), (Json::Null, json!(true)), "the other node");
    assert_eq!(platform.coin.able_hosts(), 1, "able_hosts did not drop by one");
    let status = serde_json::to_value(platform.coin.node_status()).unwrap();
    assert_eq!(status["able_hosts"], json!(1), "node_status shows another able_hosts");

    // A second probe, an hour later, keeps the time of the first.
    probe_now(&platform, A, &TestClock::at(clock.now + 3_600.));
    assert_eq!(
        mark_and_able(&platform, 0),
        (mark("slow_down", clock.now), json!(false)),
        "a second probe changed the time of the mark"
    );
}

/// T35.67: one later log read of the node answered with a result ends the mark, also at the tip, and the node is able
/// again; a swap read over the failover path and the next probe both end it. The lookback is left as it is.
#[test]
fn t35_67_a_log_read_answered_with_a_result_ends_the_mark() {
    for by_probe in [false, true] {
        let platform = Platform::new(&[A], &[logs_with_status(429)]);
        let clock = TestClock::new();
        probe_now(&platform, A, &clock);
        assert_eq!(
            mark_and_able(&platform, 0),
            (mark("slow_down", clock.now), json!(false)),
            "no mark after the probe, by probe: {by_probe}"
        );
        let lookback = platform.view(A).lookback;
        rescript(&platform, A, |script| script.logs_http = None);
        if by_probe {
            probe_now(&platform, A, &TestClock::at(clock.now + 3_600.));
        } else {
            swap_log_read(&platform, TIP).expect("the swap read at the tip");
            assert_eq!(
                platform.view(A).lookback,
                lookback,
                "the end of the mark moved the lookback"
            );
        }
        assert_eq!(
            mark_and_able(&platform, 0),
            (Json::Null, json!(true)),
            "an answered log read did not end the mark, by probe: {by_probe}"
        );
        assert!(platform.able(A), "the node is not able again, by probe: {by_probe}");
    }
}

/// T35.67: the same node answering `eth_getLogs` with HTTP 503 and no body gets the reason `http_status`; a JSON-RPC
/// error with code 429 or a rate phrase, with HTTP 200, gets `slow_down`.
#[test]
fn t35_67_the_reason_follows_the_answer_of_the_log_requests() {
    for (script, reason) in [
        (logs_with_status(503), "http_status"),
        (logs_with_error(429, "busy"), "slow_down"),
        (logs_with_error(-32000, "too many requests, slow down"), "slow_down"),
    ] {
        let what = format!("{:?} {:?}", script.logs_http, script.logs_error);
        let platform = Platform::new(&[A], &[script]);
        let clock = TestClock::new();
        probe_now(&platform, A, &clock);
        assert_eq!(
            mark_and_able(&platform, 0),
            (mark(reason, clock.now), json!(false)),
            "the mark of {what}"
        );
    }
}

/// T35.67: the reason is the latest one, and the time stays.
#[test]
fn t35_67_a_set_mark_keeps_its_time_and_takes_the_latest_reason() {
    let platform = Platform::new(&[A], &[logs_with_status(503)]);
    let clock = TestClock::new();
    probe_now(&platform, A, &clock);
    assert_eq!(mark_and_able(&platform, 0).0, mark("http_status", clock.now));
    rescript(&platform, A, |script| script.logs_http = Some(429));
    probe_now(&platform, A, &TestClock::at(clock.now + 3_600.));
    assert_eq!(
        mark_and_able(&platform, 0).0,
        mark("slow_down", clock.now),
        "the reason is not the latest or the time moved"
    );
}

/// T35.67: no mark for a node that times out on every request, nor for one that answers every other request and times
/// out on `eth_getLogs`.
#[test]
fn t35_67_a_request_without_an_answer_sets_no_mark() {
    // Every request ends at its bound: no request of the node is ever answered, so every timer the probe waits on is
    // the one of the request it waits for.
    let platform = Platform::new(&[A], &[Script {
        hangs: true,
        ..Script::default()
    }]);
    let clock = TestClock::new();
    assert!(platform.start(&clock));
    while clock.asked(FIRST_HOUR_S) == 0 {
        wait_until("a request or the end", || {
            clock.pending().contains(&NODE_CUTOFF_S) || clock.asked(FIRST_HOUR_S) == 1
        });
        clock.fire(|secs| secs == NODE_CUTOFF_S);
    }
    assert_eq!(
        mark_and_able(&platform, 0),
        (Json::Null, json!(true)),
        "a node that times out on every request has the mark"
    );

    // Only the log requests get no answer. A bound is fired once the probe has sent the next log request, which it
    // then waits for: every request before it was answered.
    let platform = Platform::new(&[A], &[Script {
        logs_hang: true,
        ..Script::default()
    }]);
    let clock = TestClock::new();
    assert!(platform.start(&clock));
    let mut fired = 0;
    while clock.asked(FIRST_HOUR_S) == 0 {
        wait_until("a log request or the end", || {
            platform.log_ranges(A).len() > fired || clock.asked(FIRST_HOUR_S) == 1
        });
        if clock.asked(FIRST_HOUR_S) == 0 {
            fired = platform.log_ranges(A).len();
            clock.fire(|secs| secs == NODE_CUTOFF_S);
        }
    }
    assert!(fired > 0, "the probe asked no log request");
    assert_eq!(
        mark_and_able(&platform, 0),
        (Json::Null, json!(true)),
        "a node whose log requests time out has the mark"
    );
}

/// T35.67: no mark for a node that answers `eth_getLogs` with a JSON-RPC error that is no rate error.
#[test]
fn t35_67_a_json_rpc_error_that_is_no_rate_error_sets_no_mark() {
    let platform = Platform::new(&[A], &[logs_with_error(-32000, "internal error")]);
    let clock = TestClock::new();
    probe_now(&platform, A, &clock);
    assert!(!platform.log_ranges(A).is_empty(), "the probe asked no log request");
    assert_eq!(
        mark_and_able(&platform, 0),
        (Json::Null, json!(true)),
        "a JSON-RPC error that is no rate error set the mark"
    );
}

/// T35.67 (item 2, second condition): no mark for a node that answers nothing else in the probe and gets HTTP 429 on
/// `eth_getLogs`. The probe asks for logs only once the node has answered the newest block, so it asks none here.
#[test]
fn t35_67_a_probe_in_which_the_node_answered_nothing_else_sets_no_mark() {
    let platform = Platform::new(&[A], &[Script {
        others_fail: true,
        ..logs_with_status(429)
    }]);
    let clock = TestClock::new();
    probe_now(&platform, A, &clock);
    assert!(
        platform.log_ranges(A).is_empty(),
        "a log request without the newest block"
    );
    assert_eq!(
        mark_and_able(&platform, 0),
        (Json::Null, json!(true)),
        "a probe in which the node answered nothing else set the mark"
    );
}

/// T35.67: a swap log read that gets HTTP 429 sets no mark, over the failover path nor on the node's own provider.
#[test]
fn t35_67_a_swap_log_read_with_http_429_sets_no_mark() {
    let platform = Platform::new(&[A], &[logs_with_status(429)]);
    swap_log_read(&platform, TIP).expect_err("the swap read over the failover path");
    let querier = platform.coin.logs_querier_on(platform.instance(A).web3.clone());
    common::block_on(querier.get_logs(H256::zero(), platform.coin.swap_contract_address, TIP, TIP))
        .expect_err("the swap read of the node on its own");
    assert_eq!(platform.log_ranges(A).len(), 2, "the swap reads were not sent");
    assert_eq!(
        mark_and_able(&platform, 0),
        (Json::Null, json!(true)),
        "a swap log read set the mark"
    );
}

/// T35.67 (item 2, the filter route): a refused node read through the filter route whose `eth_newFilter` gets HTTP 429
/// in the probe has the mark.
#[test]
fn t35_67_a_probe_through_the_filter_route_with_http_429_sets_the_mark() {
    let platform = Platform::new(&[A], &[Script {
        new_filter_http: Some(429),
        ..serves_filters()
    }]);
    platform.refuse_logs(A);
    let clock = TestClock::new();
    probe_now(&platform, A, &clock);
    assert_eq!(platform.log_ranges(A), vec![], "the refused node was sent eth_getLogs");
    assert!(
        filter_ranges(&platform, A).contains(&(TIP, TIP)),
        "the probe did not go through the filter route"
    );
    assert_eq!(
        mark_and_able(&platform, 0),
        (mark("slow_down", clock.now), json!(false)),
        "the filter route with HTTP 429 set no mark"
    );
}

/// T35.67, last sentence: the WARN line is written once per node and session, two failing probes in a row and a mark
/// set again after it ended notwithstanding, and names the reason; one INFO line each time the mark ends. Neither holds
/// a path, a key or the node's answer text.
#[test]
fn t35_67_the_warn_line_once_per_node_and_session_and_the_info_line_at_the_end() {
    let captured = install_log_capture();
    const KEYED: &str = "https://warn.example/v3/SECRETPATHKEY?apikey=SECRETQUERYKEY";
    let platform = Platform::new(&[KEYED], &[logs_with_error(-32000, "rate limit SECRETANSWER")]);
    let clock = TestClock::new();
    probe_now(&platform, KEYED, &clock);
    probe_now(&platform, KEYED, &TestClock::at(clock.now + 3_600.));
    assert_eq!(mark_and_able(&platform, 0).0, mark("slow_down", clock.now));
    rescript(&platform, KEYED, |script| script.logs_error = None);
    swap_log_read(&platform, TIP).expect("the swap read");
    swap_log_read(&platform, TIP).expect("a second swap read");
    assert_eq!(mark_and_able(&platform, 0).0, Json::Null);
    // The mark is set again in the same session, with a new time, and ends again.
    rescript(&platform, KEYED, |script| {
        script.logs_error = Some((-32000, "rate limit SECRETANSWER"))
    });
    let again = TestClock::at(clock.now + 7_200.);
    probe_now(&platform, KEYED, &again);
    assert_eq!(
        mark_and_able(&platform, 0).0,
        mark("slow_down", again.now),
        "the mark was not set again with its new time"
    );
    rescript(&platform, KEYED, |script| script.logs_error = None);
    swap_log_read(&platform, TIP).expect("the swap read after the second mark");
    assert_eq!(mark_and_able(&platform, 0).0, Json::Null, "the second mark did not end");
    if !captured {
        return;
    }
    let name = platform.instance(KEYED).scan_name();
    assert!(name.contains("https://warn.example"), "{name}");
    let lines: Vec<String> = captured_log_lines_of_this_thread()
        .into_iter()
        .filter(|line| line.contains(&name) && line.contains("log probe"))
        .collect();
    let count = |level: &str, text: &str| {
        lines
            .iter()
            .filter(|line| line.starts_with(level) && line.contains(text))
            .count()
    };
    assert_eq!(count("WARN", ""), 1, "one WARN line per node and session: {lines:?}");
    assert_eq!(
        count("WARN", "slow_down"),
        1,
        "the WARN line does not name the reason: {lines:?}"
    );
    assert_eq!(count("INFO", ""), 2, "one INFO line per end of the mark: {lines:?}");
    for line in &lines {
        for leak in ["SECRET", "/v3", "apikey"] {
            assert!(!line.contains(leak), "a line of the mark holds `{leak}`: {line}");
        }
    }
}

// ---- T64.9 node_status ----

/// A node URL that carries a key in its path and its query.
const KEYED_A: &str = "https://a.example/v3/SECRETPATHKEY?apikey=SECRETQUERYKEY";
const KEYED_B: &str = "https://b.example:8545/rpc/SECRETPATHKEY";
const KEYED_C: &str = "http://c.example:8545/?key=SECRETQUERYKEY";

/// T64.9: three nodes in different states are listed in the configured order with every field; a token answers its
/// platform's record; no answer holds a key, a path, a query or a node's own error text.
#[test]
fn t64_9_node_status_lists_the_nodes_of_an_evm_platform() {
    let mut platform = Platform::new(&[KEYED_A, KEYED_B, KEYED_C], &[
        Script::default(),
        Script::default(),
        Script::default(),
    ]);
    // The coin keeps its nodes in another order than the configured one.
    Arc::get_mut(&mut platform.coin.0)
        .expect("the coin is not shared yet")
        .web3_instances
        .reverse();
    let caps = platform.capabilities();
    caps.set_depth(D);
    // a: on hold, unknown. b: refused logs, short. c: reaching D, probed.
    platform.hold(KEYED_A);
    platform.refuse_logs(KEYED_B);
    caps.short_at(platform.index_of(KEYED_B), 400);
    let c = platform.index_of(KEYED_C);
    caps.answered_at(c, D);
    caps.probe_contract_call(c, true);
    caps.probe_fee_call(c, "eth_gasPrice", true);
    caps.probe_fee_call(c, "eth_feeHistory", false);
    caps.probe_ended(c, 1_700_000_123);

    let status = serde_json::to_value(platform.coin.node_status()).unwrap();
    let text = status.to_string();
    for leak in ["SECRET", "apikey", "/v3", "/rpc", "key=", "method not found"] {
        assert!(!text.contains(leak), "the answer holds `{leak}`: {text}");
    }
    let hold = platform.instance(KEYED_A).place.health().unwrap();
    let until = hold.hold_until.unwrap().ceil() as u64;
    let refused_at = platform
        .coin
        .logs_window
        .logs_state(&platform.instance(KEYED_B).scan_name())
        .refused_at
        .unwrap();
    let unknown_fees = json!({ "eth_feeHistory": "unknown", "eth_gasPrice": "unknown" });
    // Nothing was sent: the counts are zero since the set was made (CRD ch.64, status note of 2026-12-26).
    let since = status["calls_since"].as_u64().expect("no calls_since");
    let now = common::now_float() as u64;
    assert!(
        since <= now && since + 600 >= now,
        "calls_since {since} is not the start of the counts"
    );
    let no_calls = json!({ "total": 0, "by_method": {} });
    assert_eq!(
        status,
        json!({
            "family": "evm",
            "coin": "ETH",
            "platform": "ETH",
            "swap_depth_blocks": D,
            "able_hosts": 2,
            "calls_since": since,
            "calls_by_caller": {},
            "nodes": [
                {
                    "name": "https://a.example",
                    "position": 1,
                    "calls": no_calls,
                    "hold": { "reason": FailureReason::Unreachable.name(), "until": until },
                    "logs": "serving",
                    "logs_refused_at": null,
                    "window": null,
                    "filter_logs": { "state": "unknown" },
                    "logs_via": "get_logs",
                    "lookback": { "state": "unknown" },
                    "contract_call": "unknown",
                    "fee_calls": unknown_fees,
                    "last_probe": null,
                    "log_probe_failed": null,
                    "able": true,
                },
                {
                    "name": "https://b.example:8545",
                    "position": 2,
                    "calls": no_calls,
                    "hold": null,
                    "logs": "refused",
                    "logs_refused_at": refused_at,
                    "window": null,
                    "filter_logs": { "state": "unknown" },
                    "logs_via": "unknown",
                    "lookback": { "state": "short", "depth": 400 },
                    "contract_call": "unknown",
                    "fee_calls": unknown_fees,
                    "last_probe": null,
                    "log_probe_failed": null,
                    "able": false,
                },
                {
                    "name": "http://c.example:8545",
                    "position": 3,
                    "calls": no_calls,
                    "hold": null,
                    "logs": "serving",
                    "logs_refused_at": null,
                    "window": null,
                    "filter_logs": { "state": "unknown" },
                    "logs_via": "get_logs",
                    "lookback": { "state": "reaches", "depth": D },
                    "contract_call": "works",
                    "fee_calls": { "eth_feeHistory": "failed", "eth_gasPrice": "works" },
                    "last_probe": 1_700_000_123u64,
                    "log_probe_failed": null,
                    "able": true,
                },
            ],
        })
    );

    // A token answers its platform's record, under its own ticker.
    let (_ctx, mut token) = eth_coin_for_test_with_providers(
        EthCoinType::Erc20 {
            platform: "ETH".to_owned(),
            token_addr: Address::from_low_u64_be(7),
        },
        provider_from_transport(platform.nodes.failover.clone()),
        platform.coin.web3_instances.clone(),
        None,
        mm2_net_config::SUPPORTED_NETIDS[0],
        18,
    );
    Arc::get_mut(&mut token.0).unwrap().logs_window = platform.coin.logs_window.clone();
    let token_status = serde_json::to_value(token.node_status()).unwrap();
    assert_eq!(token_status["coin"], json!("JST"));
    assert_eq!(token_status["platform"], json!("ETH"));
    assert_eq!(token_status["nodes"], status["nodes"]);
    assert_eq!(token_status["able_hosts"], status["able_hosts"]);
    assert_eq!(token_status["swap_depth_blocks"], status["swap_depth_blocks"]);
    assert_eq!(token_status["calls_since"], status["calls_since"]);
    assert_eq!(token_status["calls_by_caller"], status["calls_by_caller"]);
}

fn status_call(ctx: &MmArc, coin: &str) -> Result<Json, NodeStatusError> {
    let request: NodeStatusRequest = serde_json::from_value(json!({ "coin": coin })).unwrap();
    common::block_on(node_status_rpc(ctx.clone(), request))
        .map(|status| serde_json::to_value(status).unwrap())
        .map_err(|e| e.into_inner())
}

/// T64.9: the request answers an active EVM coin, `FamilyNotSupported` with the ticker for a UTXO coin, and
/// `NoSuchCoin` for a ticker that is not active.
#[test]
fn t64_9_node_status_answers_and_its_errors() {
    let ctx = mm2_core::mm_ctx::MmCtxBuilder::default().into_mm_arc();
    let coins_ctx = CoinsContext::from_ctx(&ctx).unwrap();
    let platform = Platform::new(&[A], &[Script::default()]);
    common::block_on(coins_ctx.add_coin(platform.coin.clone().into())).unwrap();
    common::block_on(coins_ctx.add_coin(crate::utxo::utxo_tests::software_coin_for_test("NATIVE").into())).unwrap();

    let answer = status_call(&ctx, "ETH").unwrap();
    assert_eq!(answer["family"], json!("evm"));
    assert_eq!(answer["nodes"][0]["name"], json!("http://a.example:8545"));
    assert!(platform.nodes.sender.calls().is_empty(), "node_status sent a request");

    let error = status_call(&ctx, "NATIVE").unwrap_err();
    assert!(
        matches!(&error, NodeStatusError::FamilyNotSupported(ticker) if ticker == "NATIVE"),
        "{error}"
    );
    assert_eq!(error.status_code(), StatusCode::BAD_REQUEST);
    let body = serde_json::to_value(&error).unwrap();
    assert_eq!(
        body,
        json!({ "error_type": "FamilyNotSupported", "error_data": "NATIVE" })
    );

    let error = status_call(&ctx, "NOTACTIVE").unwrap_err();
    assert!(matches!(error, NodeStatusError::NoSuchCoin(_)), "{error}");
    assert_eq!(error.status_code(), StatusCode::NOT_FOUND);
}

// ---- T64.10 The filter route in node_status ----

/// T64.10: a serving node shows `logs_via` "get_logs", whatever its filter state; a refused node shows "filter",
/// "unknown" or "none" with its filter state works, unknown or not usable, and `filter_logs` the same state with its
/// time.
#[test]
fn t64_10_node_status_shows_the_filter_route() {
    const D4: &str = "http://d.example:8545";
    let urls = [A, B, C, D4];
    let platform = Platform::new(&urls, &[
        Script::default(),
        Script::default(),
        Script::default(),
        Script::default(),
    ]);
    let window = &platform.coin.logs_window;
    let set = |url: &str, state| window.set_filter_logs_for_test(&platform.instance(url).scan_name(), state);
    // a: serving, its filter works. b: refused, works. c: refused, unknown. d: refused, not usable.
    set(A, FilterLogs::Works);
    for url in [B, C, D4] {
        platform.refuse_logs(url);
    }
    set(B, FilterLogs::Works);
    set(D4, FilterLogs::NotUsable { since: 1_700_000_456 });

    let status = serde_json::to_value(platform.coin.node_status()).unwrap();
    let fields: Vec<(Json, Json, Json)> = status["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| {
            (
                node["logs"].clone(),
                node["filter_logs"].clone(),
                node["logs_via"].clone(),
            )
        })
        .collect();
    assert_eq!(fields, vec![
        (json!("serving"), json!({ "state": "works" }), json!("get_logs")),
        (json!("refused"), json!({ "state": "works" }), json!("filter")),
        (json!("refused"), json!({ "state": "unknown" }), json!("unknown")),
        (
            json!("refused"),
            json!({ "state": "not_usable", "since": 1_700_000_456u64 }),
            json!("none")
        ),
    ]);
    // The serving node with its filter state unknown.
    set(A, FilterLogs::Unknown);
    let status = serde_json::to_value(platform.coin.node_status()).unwrap();
    assert_eq!(status["nodes"][0]["filter_logs"], json!({ "state": "unknown" }));
    assert_eq!(status["nodes"][0]["logs_via"], json!("get_logs"));
}

// ---- T35.68 The count of the requests sent to the nodes ----

impl Platform {
    /// Every node has passed its check: a request goes to the nodes in their order and makes no check first.
    fn pass_checks(&self) {
        for place in &self.nodes.places {
            place.pass_for_test(NonceKind::TransactionCount);
        }
    }

    /// The answer of `node_status` for the platform.
    fn status(&self) -> Json { serde_json::to_value(self.coin.node_status()).unwrap() }

    /// One `eth_blockNumber` over the platform's failover path, under the caller of the code that calls this.
    fn block_number(&self) {
        let provider = provider_from_transport(self.nodes.failover.clone());
        common::block_on(provider.client().request_noparams::<String>("eth_blockNumber")).expect("eth_blockNumber");
    }
}

/// The balance of `coin` read under `caller`.
fn balance_under(coin: &EthCoin, caller: RequestCaller) {
    common::block_on(with_caller(caller, coin.my_balance().compat())).expect("the balance");
}

/// The sum of `total` over the values of `object`.
fn total_of(values: impl IntoIterator<Item = Json>) -> u64 {
    values
        .into_iter()
        .map(|totals| totals["total"].as_u64().expect("no total"))
        .sum()
}

/// T35.68: a read started under `my_balance` counts under `my_balance`, and a read whose start sets no caller under
/// `other`.
#[test]
fn t35_68_a_read_counts_under_the_caller_that_started_it() {
    let platform = Platform::new(&[A], &[Script::default()]);
    platform.pass_checks();
    balance_under(&platform.coin, RequestCaller::MyBalance);
    common::block_on(platform.coin.my_balance().compat()).expect("the balance without a caller");
    assert_eq!(
        platform.status()["calls_by_caller"],
        json!({
            "my_balance": { "total": 1, "by_method": { "eth_getBalance": 1 } },
            "other": { "total": 1, "by_method": { "eth_getBalance": 1 } },
        }),
        "the counts by caller"
    );
}

/// T35.68: a read started under `my_balance` that starts a read under `probe` counts that read under `probe`.
#[test]
fn t35_68_a_probe_read_started_under_my_balance_counts_under_probe() {
    let platform = Platform::new(&[A], &[Script::default()]);
    platform.pass_checks();
    let clock = TestClock::new();
    let probe = platform.coin.probe_node(platform.instance(A), &*clock);
    common::block_on(with_caller(RequestCaller::MyBalance, probe));
    let sent = platform.asked(A).len() as u64;
    assert!(sent > 0, "the probe sent nothing");
    let by_caller = platform.status()["calls_by_caller"].clone();
    let callers: Vec<&String> = by_caller.as_object().unwrap().keys().collect();
    assert_eq!(callers, ["probe"], "the probe's reads counted under another caller");
    assert_eq!(
        by_caller["probe"]["total"],
        json!(sent),
        "the probe's count is not what it sent"
    );
}

/// T35.68: a token's read counts on its platform's count, and `node_status` of the token shows the platform's counts.
#[test]
fn t35_68_a_tokens_read_counts_on_its_platform() {
    let platform = Platform::new(&[A, B], &[Script::default(), Script::default()]);
    platform.pass_checks();
    let token = common::block_on(platform.coin.erc20_token_from_conf_or_contract(
        "JST".to_owned(),
        Address::from_low_u64_be(7),
        1,
        false,
    ))
    .expect("the token");
    balance_under(&token, RequestCaller::MyBalance);
    let status = platform.status();
    assert_eq!(
        status["calls_by_caller"]["my_balance"],
        json!({ "total": 1, "by_method": { "eth_call": 1 } }),
        "the token's read is not on its platform's count"
    );
    let token_status = serde_json::to_value(token.node_status()).unwrap();
    for field in ["calls_since", "calls_by_caller"] {
        assert_eq!(token_status[field], status[field], "the token shows another {field}");
    }
    for position in [0, 1] {
        assert_eq!(
            token_status["nodes"][position]["calls"], status["nodes"][position]["calls"],
            "the token shows other counts of node {position}"
        );
    }
}

/// T35.68: `node_status` shows `calls_since`, `calls` of each node and `calls_by_caller`, and the totals of the nodes
/// and of the callers are the same number.
#[test]
fn t35_68_node_status_shows_the_counts_and_their_totals_agree() {
    let failing = Script {
        others_fail: true,
        ..Script::default()
    };
    let platform = Platform::new(&[A, B], &[failing, Script::default()]);
    platform.pass_checks();
    // a fails the balance read, which moves on to b; b answers the next read first.
    balance_under(&platform.coin, RequestCaller::MyBalance);
    platform.block_number();
    let status = platform.status();
    let since = platform.coin.call_counts().unwrap().view().since;
    assert_eq!(
        status["calls_since"],
        json!(since),
        "calls_since is not the start of the counts"
    );
    let calls: Vec<Json> = status["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| node["calls"].clone())
        .collect();
    assert_eq!(
        calls,
        vec![
            json!({ "total": 1, "by_method": { "eth_getBalance": 1 } }),
            json!({ "total": 2, "by_method": { "eth_blockNumber": 1, "eth_getBalance": 1 } }),
        ],
        "the counts of the nodes"
    );
    assert_eq!(
        status["calls_by_caller"],
        json!({
            "my_balance": { "total": 2, "by_method": { "eth_getBalance": 2 } },
            "other": { "total": 1, "by_method": { "eth_blockNumber": 1 } },
        }),
        "the counts by caller"
    );
    let by_caller = status["calls_by_caller"].as_object().unwrap().values().cloned();
    assert_eq!(total_of(calls), total_of(by_caller), "the totals do not agree");
}

/// T35.68: the line appears after a window of 3600 s with requests, with both lists sorted by count, and does not
/// appear after a window without requests.
#[test]
fn t35_68_the_line_follows_a_window_with_requests_and_none_an_empty_one() {
    let captured = install_log_capture();
    // A ticker of its own, so that no other test writes a line this one reads.
    let platform = Platform::listed_as("CNTLINE", &[A], &[Script::default()]);
    platform.pass_checks();
    let clock = TestClock::new();
    let owner = BackgroundOwner::of_work(platform.ctx.weak(), platform.work.clone());
    assert!(
        platform.coin.start_call_count_lines_with(clock.clone(), owner),
        "the platform starts no lines"
    );
    let windows = |count: usize| {
        wait_until("the timer of the next window", || {
            clock.asked(CALL_COUNT_LINE_EVERY_S) == count
        })
    };
    windows(1);
    balance_under(&platform.coin, RequestCaller::MyBalance);
    balance_under(&platform.coin, RequestCaller::MyBalance);
    platform.block_number();
    // The window with requests ends; then one without any.
    assert_eq!(clock.fire(|secs| secs == CALL_COUNT_LINE_EVERY_S), 1);
    windows(2);
    assert_eq!(clock.fire(|secs| secs == CALL_COUNT_LINE_EVERY_S), 1);
    windows(3);
    assert_eq!(
        platform.coin.call_counts().unwrap().take_window_line(),
        None,
        "a line for a window without requests"
    );
    if !captured {
        return;
    }
    let lines: Vec<String> = captured_log_lines()
        .into_iter()
        .filter(|line| line.contains("[CNTLINE] EVM node requests"))
        .collect();
    assert_eq!(
        lines.len(),
        1,
        "not one line for two windows, one of them empty: {lines:?}"
    );
    let expected =
        "[CNTLINE] EVM node requests in the last 3600 s: 3; by method: eth_getBalance 2, eth_blockNumber 1; \
                    by caller: my_balance 2, other 1";
    assert!(lines[0].ends_with(expected), "the line: {}", lines[0]);
}
