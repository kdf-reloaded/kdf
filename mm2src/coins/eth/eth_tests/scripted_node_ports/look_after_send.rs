//! The look after an accepted send (CRD ch.35 R35.1.12, status note of 2026-12-12).
//!
//! Every node is played by the stub sender of the transport tests, so nothing reaches a network or a socket. Each
//! node has its own script: what it answers to each ask of a look in turn, and what it answers when it is sent a
//! transaction. The looks run at a shortened pace.
//!
//! No test rests on a margin of real time. A test that needs an order of events fixes it by the events: an ask
//! that must not be made inside a test is set an hour ahead ([`NOT_IN_THIS_TEST`]), a look whose end a test needs
//! is awaited, and a look that must wait is polled by the test itself. The lines of a look name the seconds it
//! measured, and a test accepts any number there. Two kinds of waits remain, and neither can fail on a slow host:
//! a wait for an event that must come ([`comes`]), and a wait after which requests must still be absent
//! ([`PAST_THE_LAST_ASK`]).
//!
//! The module is a child of `scripted_node_ports` because the `eth-scripted-node` cell of the test workflow
//! selects the tests of `coins` by that path.

use super::*;
use crate::eth::alloy_compat::provider::provider_from_transport;
use crate::eth::alloy_compat::transport::test_support::*;
use crate::eth::eth_look_after_send::*;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrd};
use std::time::Duration;

/// CRD ch.35, status note of 2026-12-14 after R35.1.12: the look for a kept transaction that a node holds. It uses
/// the scripted nodes of this module.
mod kept_send;

const A: &str = "http://a.example:8545";
/// A second node of the host of [`A`].
const A2: &str = "http://a.example:9545";
const B: &str = "http://b.example:8545";
const MAIN: &str = "http://main.example:8545";

/// The asks of a look that a test runs to its end, in seconds after the acceptance.
const PACE: [f64; 3] = [0.02, 0.04, 0.08];

/// The asks of a look that makes every ask as soon as it may.
const AT_ONCE: [f64; 3] = [0., 0., 0.];

/// The asks of a look that makes no ask while a test runs.
const NOT_IN_THIS_TEST: [f64; 3] = [3_600., 7_200., 14_400.];

/// The per-request bound of a stub transport. No stub node of this module leaves a request without an answer, so
/// the bound is never the way a request ends.
const NODE_BOUND_S: f64 = 3_600.;

/// How long a test waits for requests that must not come, of a look that would make its asks [`AT_ONCE`]. A slow
/// host cannot make such a test fail; the rule itself is tested without a wait by the test of
/// `has_look_after_send`.
const PAST_THE_LAST_ASK: Duration = Duration::from_millis(1_000);

/// How long [`comes`] waits for an event that must come. The event comes within milliseconds; the bound only turns
/// a build in which it never comes into a failed test instead of a test that does not end.
const MUST_COME_WITHIN: Duration = Duration::from_secs(600);

/// What a node answers to `eth_getTransactionByHash`.
#[derive(Clone, Copy)]
enum Shows {
    /// The node does not return the transaction.
    Nothing,
    /// The node returns the transaction without a block.
    Pending,
    /// The node returns the transaction with a block.
    Mined,
    /// The request fails.
    Fails,
}

/// What a node answers to `eth_sendRawTransaction`.
#[derive(Clone, Copy)]
enum Takes {
    /// The node accepts the transaction.
    Accepts,
    /// A JSON-RPC error that refuses the transaction.
    Refuses,
    /// A JSON-RPC error that says nothing about the transaction: the node limits the requests it serves. A
    /// broadcast to such nodes ends only when every node has answered, so each node gets one request per broadcast.
    Limits,
    /// A JSON-RPC error that says that the node already has the transaction.
    AlreadyHas,
}

/// One node: its URL, what it answers to each ask in turn (the last entry repeats), and what it answers to a sent
/// transaction.
type NodeScript = (&'static str, Vec<Shows>, Takes);

struct Nodes {
    instances: Vec<Web3Instance>,
    senders: Vec<StubSender>,
    /// The transaction the nodes know: the one a test gave them, or the one a node accepted last.
    known: Arc<Mutex<Option<SignedEthTx>>>,
}

impl Nodes {
    /// The nodes of a coin with the ticker `ticker`, each behind its own single-node provider.
    fn new(ticker: &str, scripts: Vec<NodeScript>) -> Nodes {
        let known: Arc<Mutex<Option<SignedEthTx>>> = Arc::default();
        let urls: Vec<String> = scripts.iter().map(|(url, _, _)| (*url).to_owned()).collect();
        let mut instances = Vec::new();
        let mut senders = Vec::new();
        for (node, (url, shows, takes)) in crate::node_url::listed_nodes(ticker, urls).into_iter().zip(scripts) {
            let asks = AtomicUsize::new(0);
            let known = known.clone();
            let (transport, sender) = stub_transport_of_nodes(vec![node], NODE_BOUND_S, vec![], move |call| {
                answer(call, &shows, takes, &asks, &known)
            });
            instances.push((url.to_owned(), provider_from_transport(transport)));
            senders.push(sender);
        }
        Nodes {
            instances: Web3Instance::list_for_test(instances),
            senders,
            known,
        }
    }

    /// Two nodes on two hosts: both return the transaction without a block and accept a sent transaction.
    fn of_two_hosts(ticker: &str) -> Nodes {
        Nodes::new(ticker, vec![
            (A, vec![Shows::Pending], Takes::Accepts),
            (B, vec![Shows::Pending], Takes::Accepts),
        ])
    }

    /// How many requests of `method` each node received, in list order.
    fn requests(&self, method: &str) -> Vec<usize> {
        self.senders
            .iter()
            .map(|sender| sender.hosts_for(method).len())
            .collect()
    }

    /// How many asks of a look each node received.
    fn asks(&self) -> Vec<usize> { self.requests("eth_getTransactionByHash") }

    /// How many times each node was sent a transaction.
    fn broadcasts(&self) -> Vec<usize> { self.requests("eth_sendRawTransaction") }
}

/// The `eth_getTransactionByHash` result of the legacy transaction `tx`: mined in `block`, or without a block.
fn node_tx(tx: &SignedEthTx, block: Option<u64>) -> Json {
    match block {
        Some(block) => rpc_tx(tx, block),
        None => {
            let mut pending = rpc_tx(tx, 0);
            for member in ["blockHash", "blockNumber", "transactionIndex"] {
                pending[member] = Json::Null;
            }
            pending
        },
    }
}

/// What a node with the script `shows` and `takes` answers to `call`. A node returns only the transaction the
/// nodes know, so an ask for another hash is answered as an unknown transaction.
fn answer(call: &Call, shows: &[Shows], takes: Takes, asks: &AtomicUsize, known: &Mutex<Option<SignedEthTx>>) -> Reply {
    match call.method.as_str() {
        // The pending nonce moves once a node accepted a transaction.
        "eth_getTransactionCount" => {
            let nonce = if known.lock().unwrap().is_some() { 8 } else { 7 };
            Reply::Body(result_body(&call.request, &format!(r#""{nonce:#x}""#)))
        },
        "eth_sendRawTransaction" => {
            let raw = hex::decode(call.request["params"][0].as_str().unwrap().trim_start_matches("0x")).unwrap();
            let sent = signed_eth_tx_from_bytes(&raw).unwrap();
            match takes {
                Takes::Accepts => {
                    let hash = format!(r#""{:#x}""#, sent.tx_hash());
                    *known.lock().unwrap() = Some(sent);
                    Reply::Body(result_body(&call.request, &hash))
                },
                Takes::Refuses => Reply::Body(error_body(&call.request, -32000, "nonce too low")),
                Takes::Limits => Reply::Body(error_body(&call.request, -32005, "limit exceeded")),
                Takes::AlreadyHas => Reply::Body(error_body(&call.request, -32000, "already known")),
            }
        },
        "eth_getTransactionByHash" => {
            let ask = asks.fetch_add(1, AtomicOrd::SeqCst).min(shows.len() - 1);
            let known = known.lock().unwrap().clone();
            let asked_for = known.filter(|tx| call.request["params"][0] == json!(format!("{:#x}", tx.tx_hash())));
            match (shows[ask], asked_for) {
                (Shows::Fails, _) => Reply::Fail("connection refused".to_owned()),
                (Shows::Pending, Some(tx)) => Reply::Body(result_body(&call.request, &node_tx(&tx, None).to_string())),
                (Shows::Mined, Some(tx)) => {
                    Reply::Body(result_body(&call.request, &node_tx(&tx, Some(90)).to_string()))
                },
                (Shows::Nothing, _) | (_, None) => Reply::Body(result_body(&call.request, "null")),
            }
        },
        _ => panic!("a stub node was asked a method it does not serve"),
    }
}

/// A coin with the ticker `ticker` over `nodes`, not registered. Its failover provider answers the fee reads of a
/// send and nothing else.
fn coin_over(ticker: &str, nodes: &Nodes) -> (MmArc, EthCoin) {
    let (main, _main_sender) = stub_provider(&[MAIN], NODE_BOUND_S, |call| match call.method.as_str() {
        "eth_gasPrice" => Reply::Body(result_body(&call.request, r#""0x3b9aca00""#)),
        "eth_feeHistory" => Reply::Body(result_body(
            &call.request,
            concat!(
                r#"{"oldestBlock":"0x1","baseFeePerGas":["0x3b9aca00","0x3b9aca00"],"#,
                r#""gasUsedRatio":[0.5],"reward":[[]]}"#
            ),
        )),
        _ => panic!("the failover provider was asked a method it does not serve"),
    });
    let (ctx, mut coin) = eth_coin_for_test_with_providers(
        EthCoinType::Eth,
        main,
        nodes.instances.clone(),
        None,
        mm2_net_config::SUPPORTED_NETIDS[0],
        18,
    );
    Arc::get_mut(&mut coin.0).expect("the coin is not shared yet").ticker = ticker.to_owned();
    (ctx, coin)
}

/// Registers `coin` as the instance of its ticker, as an activation does.
fn register(ctx: &MmArc, coin: &EthCoin) -> Arc<CoinsContext> {
    let coins_ctx = CoinsContext::from_ctx(ctx).unwrap();
    block_on(coins_ctx.add_coin(coin.clone().into())).unwrap();
    coins_ctx
}

/// How many tasks are bound to the registered instance of `ticker`.
async fn bound_tasks_now(coins_ctx: &CoinsContext, ticker: &str) -> Option<usize> {
    coins_ctx.coin_work(ticker).await.map(|work| work.len())
}

/// [`bound_tasks_now`] for a test that is not inside a future.
fn bound_tasks(coins_ctx: &CoinsContext, ticker: &str) -> Option<usize> { block_on(bound_tasks_now(coins_ctx, ticker)) }

/// The look after the send of `raw` as work of the registered instance of `coin`, accepted now.
fn bound_look(
    ctx: &MmArc,
    coin: &EthCoin,
    raw: &[u8],
    asks_after_s: [f64; 3],
) -> impl std::future::Future<Output = Option<LookEnd>> {
    look_as_instance_work(
        coin.clone(),
        ctx.weak(),
        raw.to_vec(),
        common::now_float(),
        asks_after_s,
    )
}

/// Polls `look` once and answers whether it is still to end. A look whose first ask is not due waits after one
/// poll: the registry is free, so the look is bound to its instance and then waits for the ask.
async fn waits_after_one_poll<F>(look: &mut std::pin::Pin<Box<F>>) -> bool
where
    F: std::future::Future<Output = Option<LookEnd>>,
{
    futures::future::poll_fn(|cx| {
        let waits = std::future::Future::poll(look.as_mut(), cx).is_pending();
        std::task::Poll::Ready(waits)
    })
    .await
}

/// A transaction signed by `coin` and given to `nodes` as the one they know: its hash and its signed bytes.
fn accepted_tx(coin: &EthCoin, nodes: &Nodes) -> (H256, Vec<u8>) {
    let tx = coin
        .sign_tx_for_send(UnSignedEthTx {
            nonce: 7.into(),
            value: 1_000.into(),
            action: Action::Call(coin.my_address),
            data: vec![],
            gas: 21_000.into(),
            gas_price: 1_000_000_000u64.into(),
        })
        .unwrap();
    let (hash, raw) = (tx.tx_hash(), rlp::encode(&tx).to_vec());
    *nodes.known.lock().unwrap() = Some(tx);
    (hash, raw)
}

/// Runs the look after the send of `raw` to its end, at [`PACE`].
fn run_look(ctx: &MmArc, coin: &EthCoin, raw: &[u8]) -> LookEnd {
    block_on(look_after_send(
        coin.clone(),
        ctx.weak(),
        raw.to_vec(),
        common::now_float(),
        PACE,
    ))
}

/// The whole send path of `coin`, with the asks of its look made `look_asks_after_s` seconds after the acceptance.
fn send(ctx: &MmArc, coin: &EthCoin, look_asks_after_s: [f64; 3]) -> SignedEthTx {
    block_on(sign_and_send_transaction_paced_impl(
        ctx.clone(),
        coin.clone(),
        1_000_000_000_000u64.into(),
        Action::Call(coin.my_address),
        vec![],
        21_000.into(),
        None,
        look_asks_after_s,
        None,
    ))
    .unwrap()
}

/// Waits for an event that must come: until `met` answers `true`. The answer is whether it did within
/// [`MUST_COME_WITHIN`].
fn comes(met: impl Fn() -> bool) -> bool {
    let started = std::time::Instant::now();
    while started.elapsed() < MUST_COME_WITHIN {
        if met() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    met()
}

/// The lines captured so far at `level` that name the coin `ticker`, without those of the holds of its
/// nodes.
fn lines_at(level: &str, ticker: &str) -> Vec<String> {
    let mark = format!("{level} [{ticker}] ");
    captured_log_lines()
        .into_iter()
        .filter(|line| line.starts_with(&mark) && !is_hold_line(line))
        .collect()
}

/// Whether `line` is `text(secs)` for some number of seconds. A look names the seconds it measured, which depend on
/// the host, so a test accepts any number there and compares the rest of the line exactly.
fn is_line(line: &str, text: impl Fn(&str) -> String) -> bool {
    let with_mark = text("\0");
    let Some((before, after)) = with_mark.split_once('\0') else {
        return false;
    };
    line.strip_prefix(before)
        .and_then(|rest| rest.strip_suffix(after))
        .is_some_and(|secs| !secs.is_empty() && secs.bytes().all(|digit| digit.is_ascii_digit()))
}

/// The INFO line of the first broadcast of a look, as the specification words it.
fn broadcast_line(ticker: &str, hash: H256, seen: usize, hosts: usize, secs: &str) -> String {
    format!(
        "INFO [{ticker}] transaction {hash:#x}: nodes of {seen} of {hosts} hosts return it {secs} s after a node \
         accepted it; it is broadcast again to every node"
    )
}

/// The DEBUG line of an ask of a look.
fn ask_line(ticker: &str, hash: H256, number: usize, secs: &str, shown: &str) -> String {
    format!("DEBUG [{ticker}] transaction {hash:#x}: ask {number} of 3, {secs} s after a node accepted it: {shown}")
}

/// The DEBUG line of the end of a look.
fn end_line(ticker: &str, hash: H256, reason: &str) -> String {
    format!("DEBUG [{ticker}] transaction {hash:#x}: the look after its send ends: {reason}")
}

#[test]
fn two_hosts_at_the_first_ask_end_the_look_without_a_broadcast() {
    let capturing = install_log_capture();
    let ticker = "TLOOKTWOHOSTS";
    let nodes = Nodes::new(ticker, vec![
        (A, vec![Shows::Pending], Takes::Limits),
        (B, vec![Shows::Pending], Takes::Limits),
    ]);
    let (ctx, coin) = coin_over(ticker, &nodes);
    let (hash, raw) = accepted_tx(&coin, &nodes);

    assert_eq!(run_look(&ctx, &coin, &raw), LookEnd::EnoughHosts);
    assert_eq!(nodes.asks(), [1, 1], "the look did not end at its first ask");
    assert_eq!(nodes.broadcasts(), [0, 0], "the transaction was broadcast again");
    if !capturing {
        return;
    }
    assert!(lines_at("INFO", ticker).is_empty(), "an INFO line without a broadcast");
    assert!(lines_at("WARN", ticker).is_empty(), "a WARN line of a look that ended");
    let debug = lines_at("DEBUG", ticker);
    let shown = "nodes of 2 of 2 hosts return it, none with a block; 0 of 2 reads failed";
    assert!(
        debug
            .iter()
            .any(|line| is_line(line, |secs| ask_line(ticker, hash, 1, secs, shown))),
        "the ask has no DEBUG line"
    );
    assert!(
        debug.contains(&end_line(ticker, hash, "nodes of two or more hosts return it")),
        "the end of the look has no DEBUG line"
    );
}

#[test]
fn one_host_at_the_first_ask_and_two_at_the_second_is_one_broadcast() {
    let capturing = install_log_capture();
    let ticker = "TLOOKSECONDASK";
    let nodes = Nodes::new(ticker, vec![
        (A, vec![Shows::Pending], Takes::Limits),
        (B, vec![Shows::Nothing, Shows::Pending], Takes::Limits),
    ]);
    let (ctx, coin) = coin_over(ticker, &nodes);
    let (hash, raw) = accepted_tx(&coin, &nodes);

    assert_eq!(run_look(&ctx, &coin, &raw), LookEnd::EnoughHosts);
    assert_eq!(nodes.asks(), [2, 2], "the look did not end at its second ask");
    assert_eq!(
        nodes.broadcasts(),
        [1, 1],
        "the transaction was not broadcast exactly once to every node"
    );
    if !capturing {
        return;
    }
    let info = lines_at("INFO", ticker);
    assert_eq!(info.len(), 1, "not exactly one INFO line");
    assert!(
        is_line(&info[0], |secs| broadcast_line(ticker, hash, 1, 2, secs)),
        "the INFO line of the first broadcast has another text"
    );
    assert!(lines_at("WARN", ticker).is_empty(), "a WARN line of a look that ended");
}

#[test]
fn never_more_than_one_host_is_three_asks_three_broadcasts_and_one_warning() {
    let capturing = install_log_capture();
    let ticker = "TLOOKONEHOSTONLY";
    let nodes = Nodes::new(ticker, vec![
        (A, vec![Shows::Pending], Takes::Limits),
        (B, vec![Shows::Nothing], Takes::Limits),
    ]);
    let (ctx, coin) = coin_over(ticker, &nodes);
    let (hash, raw) = accepted_tx(&coin, &nodes);

    assert_eq!(run_look(&ctx, &coin, &raw), LookEnd::NotFollowedFurther);
    assert_eq!(nodes.asks(), [3, 3], "not three asks");
    assert_eq!(nodes.broadcasts(), [3, 3], "not three broadcasts to every node");
    if !capturing {
        return;
    }
    let info = lines_at("INFO", ticker);
    assert_eq!(info.len(), 1, "not exactly one INFO line");
    assert!(
        is_line(&info[0], |secs| broadcast_line(ticker, hash, 1, 2, secs)),
        "the INFO line of the first broadcast has another text"
    );
    let warned = lines_at("WARN", ticker);
    assert_eq!(warned.len(), 1, "not exactly one WARN line");
    assert!(
        is_line(&warned[0], |secs| format!(
            "WARN [{ticker}] transaction {hash:#x}: nodes of 1 of 2 hosts return it {secs} s after a node accepted \
             it; it was broadcast again 3 times and is not followed further here"
        )),
        "the WARN line of the look has another text"
    );
    assert!(lines_at("ERROR", ticker).is_empty(), "an ERROR line of a look");
    let debug = lines_at("DEBUG", ticker);
    let asks = debug
        .iter()
        .filter(|line| line.starts_with(&format!("DEBUG [{ticker}] transaction {hash:#x}: ask ")))
        .count();
    assert_eq!(asks, 3, "not one DEBUG line per ask");
    // The lines of the look itself name no node and no host.
    let of_the_look = format!(" [{ticker}] transaction {hash:#x}: ");
    let names_a_host = captured_log_lines()
        .iter()
        .any(|line| line.contains(&of_the_look) && line.contains(".example"));
    assert!(!names_a_host, "a line of the look names a host");
}

#[test]
fn a_node_that_returns_the_transaction_with_a_block_ends_the_look() {
    let capturing = install_log_capture();
    let ticker = "TLOOKMINED";
    let nodes = Nodes::new(ticker, vec![
        (A, vec![Shows::Mined], Takes::Limits),
        (B, vec![Shows::Nothing], Takes::Limits),
    ]);
    let (ctx, coin) = coin_over(ticker, &nodes);
    let (hash, raw) = accepted_tx(&coin, &nodes);

    assert_eq!(run_look(&ctx, &coin, &raw), LookEnd::Mined);
    assert_eq!(nodes.asks(), [1, 1], "the look did not end at its first ask");
    assert_eq!(nodes.broadcasts(), [0, 0], "the transaction was broadcast again");
    if !capturing {
        return;
    }
    assert!(lines_at("INFO", ticker).is_empty(), "an INFO line without a broadcast");
    assert!(lines_at("WARN", ticker).is_empty(), "a WARN line of a look that ended");
    let debug = lines_at("DEBUG", ticker);
    let shown = "nodes of 1 of 2 hosts return it, one with a block; 0 of 2 reads failed";
    assert!(
        debug
            .iter()
            .any(|line| is_line(line, |secs| ask_line(ticker, hash, 1, secs, shown))),
        "the ask has no DEBUG line"
    );
    assert!(
        debug.contains(&end_line(ticker, hash, "a node returns it with a block")),
        "the end of the look has no DEBUG line"
    );
}

/// When every node refuses the signed bytes, the look ends without a warning. The per-node lines of the broadcast
/// inside the look are written at DEBUG.
#[test]
fn every_node_refusing_the_bytes_ends_the_look_and_its_node_lines_are_at_debug() {
    let capturing = install_log_capture();
    let ticker = "TLOOKREFUSED";
    let nodes = Nodes::new(ticker, vec![
        (A, vec![Shows::Pending], Takes::Refuses),
        (B, vec![Shows::Nothing], Takes::Refuses),
    ]);
    let (ctx, coin) = coin_over(ticker, &nodes);
    let (hash, raw) = accepted_tx(&coin, &nodes);

    assert_eq!(run_look(&ctx, &coin, &raw), LookEnd::EveryNodeRefused);
    assert_eq!(
        nodes.asks(),
        [1, 1],
        "the look went on after every node refused the bytes"
    );
    assert_eq!(
        nodes.broadcasts(),
        [1, 1],
        "the transaction was not broadcast exactly once to every node"
    );
    if !capturing {
        return;
    }
    let info = lines_at("INFO", ticker);
    assert_eq!(info.len(), 1, "not exactly one INFO line");
    assert!(
        is_line(&info[0], |secs| broadcast_line(ticker, hash, 1, 2, secs)),
        "the INFO line of the first broadcast has another text"
    );
    assert!(lines_at("WARN", ticker).is_empty(), "a WARN line of a look that ended");
    assert!(lines_at("ERROR", ticker).is_empty(), "an ERROR line of a look");
    let debug = lines_at("DEBUG", ticker);
    assert!(
        debug.contains(&end_line(
            ticker,
            hash,
            "every node refused it when it was broadcast again"
        )),
        "the end of the look has no DEBUG line"
    );
    let of_a_node = format!("DEBUG [{ticker}] Broadcast of transaction {hash:#x} failed (error -32000: nonce too low)");
    let node_lines = debug.iter().filter(|line| line.starts_with(&of_a_node)).count();
    assert_eq!(node_lines, 2, "not one DEBUG line per node that refused the bytes");
    let above_debug = captured_log_lines()
        .iter()
        .filter(|line| line.contains(&format!("[{ticker}] Broadcast of transaction ")) && !line.starts_with("DEBUG "))
        .count();
    assert_eq!(above_debug, 0, "a per-node line of the broadcast above DEBUG");
}

/// A read that fails counts as a node that does not return the transaction: the bytes are broadcast again. A
/// broadcast that a node accepts lets the look go on to its next ask.
#[test]
fn every_read_failing_at_the_first_ask_is_a_broadcast() {
    let capturing = install_log_capture();
    let ticker = "TLOOKREADSFAIL";
    let nodes = Nodes::new(ticker, vec![
        (A, vec![Shows::Fails, Shows::Pending], Takes::Accepts),
        (B, vec![Shows::Fails, Shows::Pending], Takes::Accepts),
    ]);
    let (ctx, coin) = coin_over(ticker, &nodes);
    let (hash, raw) = accepted_tx(&coin, &nodes);

    assert_eq!(run_look(&ctx, &coin, &raw), LookEnd::EnoughHosts);
    assert_eq!(nodes.asks(), [2, 2], "the look did not end at its second ask");
    // The broadcast ends at the first acceptance, so the number of nodes it reached is not fixed.
    let broadcasts = nodes.broadcasts();
    assert!(
        broadcasts.iter().sum::<usize>() >= 1,
        "the transaction was not broadcast again"
    );
    assert!(
        broadcasts.iter().all(|sent| *sent <= 1),
        "the transaction was broadcast more than once"
    );
    if !capturing {
        return;
    }
    let info = lines_at("INFO", ticker);
    assert_eq!(info.len(), 1, "not exactly one INFO line");
    assert!(
        is_line(&info[0], |secs| broadcast_line(ticker, hash, 0, 2, secs)),
        "the INFO line of the first broadcast has another text"
    );
    assert!(lines_at("WARN", ticker).is_empty(), "a WARN line of a look that ended");
    let shown = "nodes of 0 of 2 hosts return it, none with a block; 2 of 2 reads failed";
    assert!(
        lines_at("DEBUG", ticker)
            .iter()
            .any(|line| is_line(line, |secs| ask_line(ticker, hash, 1, secs, shown))),
        "the ask whose reads failed has no DEBUG line"
    );
}

/// The hosts are counted, not the nodes: two nodes of one host that return the transaction are one host.
#[test]
fn two_nodes_of_one_host_that_return_the_transaction_are_one_host() {
    let capturing = install_log_capture();
    let ticker = "TLOOKSAMEHOST";
    let nodes = Nodes::new(ticker, vec![
        (A, vec![Shows::Pending], Takes::Refuses),
        (A2, vec![Shows::Pending], Takes::Refuses),
        (B, vec![Shows::Nothing], Takes::Refuses),
    ]);
    let (ctx, coin) = coin_over(ticker, &nodes);
    let (hash, raw) = accepted_tx(&coin, &nodes);

    assert_eq!(run_look(&ctx, &coin, &raw), LookEnd::EveryNodeRefused);
    assert_eq!(nodes.asks(), [1, 1, 1], "not every node was asked once");
    assert_eq!(
        nodes.broadcasts(),
        [1, 1, 1],
        "the transaction was not broadcast exactly once to every node"
    );
    if !capturing {
        return;
    }
    let info = lines_at("INFO", ticker);
    assert_eq!(info.len(), 1, "not exactly one INFO line");
    assert!(
        is_line(&info[0], |secs| broadcast_line(ticker, hash, 1, 2, secs)),
        "the INFO line of the first broadcast has another text"
    );
}

#[test]
fn a_look_makes_no_request_once_the_node_is_stopping() {
    let ticker = "TLOOKSTOPPING";
    let nodes = Nodes::of_two_hosts(ticker);
    let (ctx, coin) = coin_over(ticker, &nodes);
    let (_hash, raw) = accepted_tx(&coin, &nodes);
    ctx.stop().unwrap();

    assert_eq!(run_look(&ctx, &coin, &raw), LookEnd::NodeStopping);
    assert_eq!(nodes.asks(), [0, 0], "a node was asked while the node is stopping");
    assert_eq!(
        nodes.broadcasts(),
        [0, 0],
        "a transaction was broadcast while the node is stopping"
    );
}

/// A send that waits for the nonce lock of its chain and address, which another holder has, ends with the error of
/// the stop of the node when the node stops during the wait. It reads no nonce, signs nothing, broadcasts nothing
/// and records nothing, and its error carries the marker that says so.
#[test]
fn a_send_waiting_for_its_nonce_lock_ends_with_the_stop_of_the_node() {
    let ticker = "TSENDSTOPPING";
    let nodes = Nodes::of_two_hosts(ticker);
    let (ctx, coin) = coin_over(ticker, &nodes);
    let coins_ctx = CoinsContext::from_ctx(&ctx).unwrap();
    let chain = coin.nonce_chain();
    let holder = block_on(
        coins_ctx
            .evm_nonce_locks
            .lock(&chain, coin.my_address, |_, _| Ok::<f64, String>(0.5)),
    )
    .unwrap();

    let mut sending = Box::pin(sign_and_send_transaction_paced_impl(
        ctx.clone(),
        coin.clone(),
        1_000_000_000_000u64.into(),
        Action::Call(coin.my_address),
        vec![],
        21_000.into(),
        None,
        NOT_IN_THIS_TEST,
        None,
    ));
    let waits = block_on(futures::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(sending.as_mut(), cx).is_pending())
    }));
    assert!(
        waits,
        "the send did not wait for the nonce lock that another holder has"
    );

    ctx.stop().unwrap();
    let err = block_on(sending).expect_err("the send went on while the node is stopping");
    let text = err.get_plain_text_format();
    assert!(
        crate::swap_evidence::is_send_stopped_before_signing(&text),
        "the error of the send does not carry the marker of the stop"
    );
    assert!(
        text.contains(ticker) && text.contains("MM is stopping"),
        "the error of the send does not name the ticker and the stop"
    );
    assert!(err.get_tx().is_none(), "the error of the send keeps a transaction");
    drop(holder);

    assert_eq!(
        nodes.requests("eth_getTransactionCount"),
        [0, 0],
        "a node was asked for a nonce"
    );
    assert_eq!(nodes.broadcasts(), [0, 0], "a transaction was broadcast");
    assert!(
        coins_ctx
            .evm_accepted_nonces
            .recorded(&chain, coin.my_address)
            .is_none(),
        "a record was written"
    );
}

/// A coin has a look only when its node list holds nodes of two distinct hosts and it is not of the TRON family.
#[test]
fn a_coin_has_a_look_only_with_nodes_of_two_hosts_and_outside_the_tron_family() {
    let ticker = "TLOOKGATE";
    let nodes_at = |urls: &[&'static str]| {
        Nodes::new(
            ticker,
            urls.iter()
                .map(|url| (*url, vec![Shows::Pending], Takes::Accepts))
                .collect(),
        )
    };
    let has_look = |nodes: &Nodes| coin_over(ticker, nodes).1.has_look_after_send();

    assert!(
        has_look(&nodes_at(&[A, B])),
        "a coin with nodes of two hosts has no look"
    );
    assert!(
        has_look(&nodes_at(&[A, A2, B])),
        "a coin with nodes of two hosts has no look"
    );
    assert!(!has_look(&nodes_at(&[A])), "a coin with one node has a look");
    assert!(
        !has_look(&nodes_at(&[A, A2])),
        "a coin with nodes of one host has a look"
    );
    // A node whose URL names no host counts for no host.
    let mut unnamed = nodes_at(&[A, B]);
    unnamed.instances[1].url = String::new();
    assert!(!has_look(&unnamed), "a node without a host name counts as a host");

    let tron_family = [EthCoinType::Tron, EthCoinType::Trc20 {
        platform: "TRX".to_owned(),
        token_addr: Address::from_slice(&[0xab; 20]),
    }];
    for coin_type in tron_family {
        let (_ctx, mut coin) = coin_over(ticker, &nodes_at(&[A, B]));
        Arc::get_mut(&mut coin.0).expect("the coin is not shared yet").coin_type = coin_type;
        assert!(!coin.has_look_after_send(), "a coin of the TRON family has a look");
    }
}

/// A coin with one node, and a coin with two nodes of one host: the whole send path starts no look, and no request
/// of a look reaches a node.
#[test]
fn the_send_of_a_coin_with_nodes_of_one_host_starts_no_look() {
    let cases: [(&str, &[&'static str]); 2] = [("TLOOKONENODE", &[A]), ("TLOOKONEHOST", &[A, A2])];
    for (ticker, urls) in cases {
        let nodes = Nodes::new(
            ticker,
            urls.iter()
                .map(|url| (*url, vec![Shows::Pending], Takes::Accepts))
                .collect(),
        );
        let (ctx, coin) = coin_over(ticker, &nodes);
        let coins_ctx = register(&ctx, &coin);

        send(&ctx, &coin, AT_ONCE);
        let sent = nodes.broadcasts();
        std::thread::sleep(PAST_THE_LAST_ASK);
        assert_eq!(
            nodes.asks().iter().sum::<usize>(),
            0,
            "a request of a look reached a node"
        );
        assert_eq!(nodes.broadcasts(), sent, "a look broadcast the transaction again");
        assert_eq!(
            bound_tasks(&coins_ctx, ticker),
            Some(0),
            "a task was bound to the coin instance"
        );
    }
}

/// A coin of the TRON family starts no look, whatever its nodes are.
#[test]
fn a_coin_of_the_tron_family_starts_no_look() {
    let ticker = "TLOOKTRON";
    let nodes = Nodes::of_two_hosts(ticker);
    let (ctx, mut coin) = coin_over(ticker, &nodes);
    Arc::get_mut(&mut coin.0).expect("the coin is not shared yet").coin_type = EthCoinType::Tron;
    let coins_ctx = register(&ctx, &coin);
    let (_hash, raw) = accepted_tx(&coin, &nodes);

    start_look_after_send(&ctx, &coin, raw, AT_ONCE);
    std::thread::sleep(PAST_THE_LAST_ASK);
    assert_eq!(
        nodes.asks().iter().sum::<usize>(),
        0,
        "a request of a look reached a node"
    );
    assert_eq!(
        nodes.broadcasts().iter().sum::<usize>(),
        0,
        "a look broadcast the transaction"
    );
    assert_eq!(
        bound_tasks(&coins_ctx, ticker),
        Some(0),
        "a task was bound to the coin instance"
    );
}

/// An instance that is not the registered instance of its ticker starts no look.
#[test]
fn a_coin_instance_that_is_not_registered_starts_no_look() {
    let ticker = "TLOOKNOTREGISTERED";
    let nodes = Nodes::of_two_hosts(ticker);
    let (ctx, coin) = coin_over(ticker, &nodes);
    assert!(coin.has_look_after_send(), "the coin of the test has no look");

    // The whole send path.
    send(&ctx, &coin, AT_ONCE);
    let sent = nodes.broadcasts();
    std::thread::sleep(PAST_THE_LAST_ASK);
    assert_eq!(
        nodes.asks().iter().sum::<usize>(),
        0,
        "a request of a look reached a node"
    );
    assert_eq!(nodes.broadcasts(), sent, "a look broadcast the transaction again");

    // The look bound to the instance, awaited: it makes no request and has no end to tell.
    let (_hash, raw) = accepted_tx(&coin, &nodes);
    assert_eq!(
        block_on(bound_look(&ctx, &coin, &raw, AT_ONCE)),
        None,
        "a look was made for an instance that is not registered"
    );
    assert_eq!(nodes.asks(), [0, 0], "a request of a look reached a node");
    assert_eq!(nodes.broadcasts(), sent, "a look broadcast the transaction");
}

/// The send does not wait for its look: when it returns, its look is work of the coin instance (or about to be)
/// and no ask of the look has been made. The first ask is an hour ahead, so the order does not depend on the host.
#[test]
fn the_send_returns_before_the_first_ask_of_its_look() {
    let ticker = "TLOOKBESIDE";
    let nodes = Nodes::of_two_hosts(ticker);
    let (ctx, coin) = coin_over(ticker, &nodes);
    let coins_ctx = register(&ctx, &coin);

    send(&ctx, &coin, NOT_IN_THIS_TEST);
    assert_eq!(nodes.asks(), [0, 0], "an ask was made before the send returned");
    assert!(
        comes(|| bound_tasks(&coins_ctx, ticker) == Some(1)),
        "the send started no look"
    );
    assert_eq!(nodes.asks(), [0, 0], "an ask was made before its time");

    // Ends the look that waits.
    block_on(crate::disable_coin(&ctx, ticker)).unwrap();
}

/// The look a send starts asks for the transaction the send returned: both nodes return only that transaction,
/// and the look ends at its first ask, which it makes as soon as it runs. A look that has ended is no longer work
/// of the coin instance.
#[test]
fn the_look_of_a_send_asks_for_the_transaction_the_send_returned() {
    let capturing = install_log_capture();
    let ticker = "TLOOKOFASEND";
    let nodes = Nodes::of_two_hosts(ticker);
    let (ctx, coin) = coin_over(ticker, &nodes);
    let coins_ctx = register(&ctx, &coin);

    let signed = send(&ctx, &coin, [0., NOT_IN_THIS_TEST[0], NOT_IN_THIS_TEST[1]]);
    // A look that did not end at its first ask would wait an hour for its second, bound to the instance.
    assert!(
        comes(|| nodes.asks() == [1, 1] && bound_tasks(&coins_ctx, ticker) == Some(0)),
        "the look of the send did not end at its first ask"
    );
    let known = nodes.known.lock().unwrap().as_ref().map(|tx| tx.tx_hash());
    assert_eq!(known, Some(signed.tx_hash()), "the nodes know another transaction");
    assert!(
        nodes.broadcasts().iter().all(|sent| *sent <= 1),
        "the look broadcast the transaction again"
    );
    if !capturing {
        return;
    }
    assert!(
        lines_at("DEBUG", ticker).contains(&end_line(
            ticker,
            signed.tx_hash(),
            "nodes of two or more hosts return it"
        )),
        "the end of the look has no DEBUG line"
    );
    assert!(lines_at("INFO", ticker).is_empty(), "an INFO line without a broadcast");
}

/// The look is work of the coin instance: removing the instance ends a look that waits for its first ask, and no
/// request of the look reaches a node. The test polls the look itself, so the order of the steps is fixed: the
/// look waits, the instance is removed, the look has ended.
#[test]
fn removing_the_coin_instance_ends_a_look_that_waits() {
    let ticker = "TLOOKREMOVED";
    let nodes = Nodes::of_two_hosts(ticker);
    let (ctx, coin) = coin_over(ticker, &nodes);
    let coins_ctx = register(&ctx, &coin);
    let (_hash, raw) = accepted_tx(&coin, &nodes);

    let ended = block_on(async {
        let mut look = Box::pin(bound_look(&ctx, &coin, &raw, NOT_IN_THIS_TEST));
        assert!(
            waits_after_one_poll(&mut look).await,
            "the look did not wait for its first ask"
        );
        assert_eq!(
            bound_tasks_now(&coins_ctx, ticker).await,
            Some(1),
            "the look is not bound to the coin instance"
        );
        crate::disable_coin(&ctx, ticker).await.unwrap();
        look.await
    });
    assert_eq!(ended, None, "the look went on after the instance was removed");
    assert_eq!(nodes.asks(), [0, 0], "a request of the look reached a node");
    assert_eq!(nodes.broadcasts(), [0, 0], "the look broadcast the transaction");
}

/// The looks that have ended leave no handle with the coin instance, however many they were and whether they ran
/// one after another or at the same time; a look that still waits keeps its handle, and removing the instance ends
/// it.
#[test]
fn the_looks_that_have_ended_leave_no_handle_with_the_coin_instance() {
    let ticker = "TLOOKNOHANDLE";
    let nodes = Nodes::of_two_hosts(ticker);
    let (ctx, coin) = coin_over(ticker, &nodes);
    let coins_ctx = register(&ctx, &coin);
    let (_hash, raw) = accepted_tx(&coin, &nodes);

    block_on(async {
        let mut waiting = Box::pin(bound_look(&ctx, &coin, &raw, NOT_IN_THIS_TEST));
        assert!(
            waits_after_one_poll(&mut waiting).await,
            "the look did not wait for its first ask"
        );
        assert_eq!(
            bound_tasks_now(&coins_ctx, ticker).await,
            Some(1),
            "the look that waits is not bound to the coin instance"
        );

        for _ in 0..50 {
            let end = bound_look(&ctx, &coin, &raw, AT_ONCE).await;
            assert_eq!(end, Some(LookEnd::EnoughHosts), "a look did not end at its first ask");
        }
        assert_eq!(
            bound_tasks_now(&coins_ctx, ticker).await,
            Some(1),
            "looks that ended one after another left handles with the coin instance"
        );

        let at_the_same_time = (0..20).map(|_| bound_look(&ctx, &coin, &raw, AT_ONCE));
        let ends = join_all(at_the_same_time).await;
        assert!(
            ends.iter().all(|end| *end == Some(LookEnd::EnoughHosts)),
            "a look did not end at its first ask"
        );
        assert_eq!(
            bound_tasks_now(&coins_ctx, ticker).await,
            Some(1),
            "looks that ended at the same time left handles with the coin instance"
        );

        crate::disable_coin(&ctx, ticker).await.unwrap();
        assert_eq!(
            waiting.await,
            None,
            "the look that waited went on after the instance was removed"
        );
    });
    assert_eq!(nodes.asks(), [70, 70], "not one ask per look that ran");
    assert_eq!(nodes.broadcasts(), [0, 0], "a look broadcast the transaction");
}

#[test]
fn the_asks_of_a_look_are_made_15_45_and_105_seconds_after_the_acceptance() {
    assert_eq!(LOOK_ASKS_AFTER_S, [15., 45., 105.]);
}

#[test]
fn the_lines_of_a_look_have_these_texts() {
    let hash = H256::from_slice(&[0xab; 32]);
    let hash_text = format!("0x{}", "ab".repeat(32));

    assert_eq!(
        look_broadcast_text("TLINE", hash, 1, 3, 15),
        format!(
            "[TLINE] transaction {hash_text}: nodes of 1 of 3 hosts return it 15 s after a node accepted it; it is \
             broadcast again to every node"
        )
    );
    assert_eq!(
        look_not_followed_text("TLINE", hash, 0, 2, 105, 3),
        format!(
            "[TLINE] transaction {hash_text}: nodes of 0 of 2 hosts return it 105 s after a node accepted it; it was \
             broadcast again 3 times and is not followed further here"
        )
    );
    let ask = LookAsk {
        hosts: 1,
        mined: false,
        failed: 2,
        asked: 4,
    };
    assert_eq!(
        look_ask_text("TLINE", hash, 2, 3, &ask, 3, 45),
        format!(
            "[TLINE] transaction {hash_text}: ask 2 of 3, 45 s after a node accepted it: nodes of 1 of 3 hosts return \
             it, none with a block; 2 of 4 reads failed"
        )
    );
    let ends = [
        (LookEnd::Mined, "a node returns it with a block"),
        (LookEnd::EnoughHosts, "nodes of two or more hosts return it"),
        (
            LookEnd::EveryNodeRefused,
            "every node refused it when it was broadcast again",
        ),
        (LookEnd::NodeStopping, "the node is stopping"),
    ];
    for (end, reason) in ends {
        assert_eq!(
            look_end_text("TLINE", hash, end),
            format!("[TLINE] transaction {hash_text}: the look after its send ends: {reason}")
        );
    }
}
