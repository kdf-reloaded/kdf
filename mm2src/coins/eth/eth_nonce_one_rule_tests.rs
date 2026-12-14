//! CRD ch.35, status note of 2026-12-14 after T35.41, one rule for every nonce read: T35.43 to T35.46. Nodes are
//! stubs and the waits run on a stepped clock; nothing here touches a network. The only real wait is the limit of
//! [`SHORT_LIMIT_S`] against nodes that never answer, where the other branch cannot complete.

use super::eth_stale_nonce::*;
use super::eth_tests::eth_coin_for_test_with_providers;
use super::*;
use crate::eth::alloy_compat::provider::provider_from_transport;
use crate::eth::alloy_compat::transport::test_support::*;
use crate::nft::errors::GetNftInfoError;
use crate::nft::withdraw::{build_signed_tx_within, EvmTxRequest};
use common::block_on;
use mocktopus::mocking::*;
use std::future::Future as Future03;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize};

const DIRECT_BOUND_S: f64 = 30.;
const TX_HASH: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";
const RECIPIENT: &str = "7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94";

/// The limit given to a making of step 1 whose nodes never answer.
const SHORT_LIMIT_S: f64 = 0.05;

/// How often a future is polled where a test looks at how far it got without waiting for it.
const POLLS: usize = 4;

const LEFT_OUT: &str = "; it is left out of this read";
const STALE: &str = "] the nodes report pending nonce ";
const STALE_BOUND: &str = "] the nodes still report ";
const WAIT_BOUND: &str = "] no node reports a pending nonce above ";

/// What every stub node received: the host and the nonce of each `eth_sendRawTransaction`.
type Sent = Arc<Mutex<Vec<(String, u64)>>>;

/// One answer of a stub node to the pending-nonce request.
#[derive(Clone, Copy)]
enum Ans {
    N(u64),
    Hang,
}

/// A stub node: the URL of its provider, whether its `Web3Instance` carries that URL (without it the node names no
/// host), and its answers to the pending-nonce request, one per request, the last one repeating.
struct Spec {
    url: &'static str,
    names_host: bool,
    script: Vec<Ans>,
}

fn node(url: &'static str, script: &[u64]) -> Spec {
    Spec {
        url,
        names_host: true,
        script: script.iter().map(|answer| Ans::N(*answer)).collect(),
    }
}

fn node_without_host(url: &'static str, script: &[u64]) -> Spec {
    Spec {
        names_host: false,
        ..node(url, script)
    }
}

/// A node that never answers the pending-nonce request.
fn hanging(url: &'static str) -> Spec {
    Spec {
        url,
        names_host: true,
        script: vec![Ans::Hang],
    }
}

/// Stub nodes of the coin `ETH`, each a node of the coin's list at its position. A broadcast is accepted while
/// `accepting` is set and refused otherwise; the raw submission through the coin's failover provider is accepted
/// while `raw_accepting` is set.
struct Nodes {
    instances: Vec<Web3Instance>,
    sent: Sent,
    accepting: Arc<AtomicBool>,
    raw_accepting: Arc<AtomicBool>,
    /// The raw transactions the failover provider received.
    submitted: Arc<Mutex<Vec<Vec<u8>>>>,
    nonce_requests: Vec<Arc<AtomicUsize>>,
    /// The address of every pending-nonce request, in the order the nodes received them.
    asked: Arc<Mutex<Vec<Address>>>,
    /// How many pending-nonce requests one node may receive.
    nonce_request_cap: Arc<AtomicUsize>,
}

impl Nodes {
    fn new(specs: Vec<Spec>) -> Nodes {
        let sent: Sent = Arc::default();
        let accepting = Arc::new(AtomicBool::new(true));
        let asked: Arc<Mutex<Vec<Address>>> = Arc::default();
        let nonce_request_cap = Arc::new(AtomicUsize::new(usize::MAX));
        let urls = specs.iter().map(|spec| spec.url.to_owned()).collect();
        let listed = crate::node_url::listed_nodes("ETH", urls);
        let mut instances = Vec::new();
        let mut nonce_requests = Vec::new();
        for (spec, listed) in specs.into_iter().zip(listed) {
            let requests = Arc::new(AtomicUsize::new(0));
            let (sent, accepting, count) = (sent.clone(), accepting.clone(), requests.clone());
            let (asked, cap, script) = (asked.clone(), nonce_request_cap.clone(), spec.script);
            let handler = move |call: &Call| match call.method.as_str() {
                "eth_getTransactionCount" => {
                    let i = count.fetch_add(1, AtomicOrdering::SeqCst);
                    assert!(
                        i < cap.load(AtomicOrdering::SeqCst),
                        "a node was asked for the pending nonce more often than the test allows"
                    );
                    let addr = call.request["params"][0].as_str().unwrap().trim_start_matches("0x");
                    asked.lock().unwrap().push(Address::from_str(addr).unwrap());
                    match script[i.min(script.len() - 1)] {
                        Ans::N(nonce) => Reply::Body(result_body(&call.request, &format!(r#""{nonce:#x}""#))),
                        Ans::Hang => Reply::Hang,
                    }
                },
                "eth_sendRawTransaction" => {
                    let raw =
                        hex::decode(call.request["params"][0].as_str().unwrap().trim_start_matches("0x")).unwrap();
                    let tx = signed_eth_tx_from_bytes(&raw).unwrap();
                    sent.lock().unwrap().push((call.host.clone(), tx.nonce.as_u64()));
                    if accepting.load(AtomicOrdering::SeqCst) {
                        Reply::Body(result_body(&call.request, &format!(r#""{TX_HASH}""#)))
                    } else {
                        Reply::Body(error_body(&call.request, -32000, "nonce too low"))
                    }
                },
                _ => panic!("the stub node does not serve this method"),
            };
            let (transport, _sender) = stub_transport_of_nodes(vec![listed], DIRECT_BOUND_S, vec![], handler);
            let url = if spec.names_host {
                spec.url.to_owned()
            } else {
                String::new()
            };
            instances.push(Web3Instance {
                url,
                web3: provider_from_transport(transport),
                is_parity: false,
            });
            nonce_requests.push(requests);
        }
        Nodes {
            instances,
            sent,
            accepting,
            raw_accepting: Arc::new(AtomicBool::new(true)),
            submitted: Arc::default(),
            nonce_requests,
            asked,
            nonce_request_cap,
        }
    }

    /// The broadcasts so far, sorted by host, and forgets them.
    fn take_sent(&self) -> Vec<(String, u64)> {
        let mut sent = std::mem::take(&mut *self.sent.lock().unwrap());
        sent.sort();
        sent
    }

    /// How many pending-nonce requests the first node received.
    fn nonce_requests(&self) -> usize { self.nonce_requests[0].load(AtomicOrdering::SeqCst) }

    /// How many pending-nonce requests the nodes received.
    fn asked(&self) -> Vec<Address> { self.asked.lock().unwrap().clone() }
}

/// A coin of `coin_type` over `nodes`, whose failover provider answers the gas price and the fee history and takes
/// the raw submission.
fn coin_over(coin_type: EthCoinType, nodes: &Nodes) -> (MmArc, EthCoin) {
    let (submitted, raw_accepting) = (nodes.submitted.clone(), nodes.raw_accepting.clone());
    let (main, _main_sender) = stub_provider(&["http://main.test"], 10., move |call| match call.method.as_str() {
        "eth_gasPrice" => Reply::Body(result_body(&call.request, r#""0x3b9aca00""#)),
        "eth_feeHistory" => Reply::Body(result_body(
            &call.request,
            r#"{"oldestBlock":"0x1","baseFeePerGas":["0x3b9aca00","0x3b9aca00"],"gasUsedRatio":[0.5],"reward":[[]]}"#,
        )),
        "eth_sendRawTransaction" => {
            let raw = hex::decode(call.request["params"][0].as_str().unwrap().trim_start_matches("0x")).unwrap();
            submitted.lock().unwrap().push(raw);
            if raw_accepting.load(AtomicOrdering::SeqCst) {
                Reply::Body(result_body(&call.request, &format!(r#""{TX_HASH}""#)))
            } else {
                Reply::Body(error_body(&call.request, -32000, "nonce too low"))
            }
        },
        _ => panic!("the main provider does not serve this method"),
    });
    eth_coin_for_test_with_providers(
        coin_type,
        main,
        nodes.instances.clone(),
        None,
        mm2_net_config::SUPPORTED_NETIDS[0],
        18,
    )
}

fn eth_over(nodes: &Nodes) -> (MmArc, EthCoin) { coin_over(EthCoinType::Eth, nodes) }

/// The record of `ctx`, with its waits put on a new stepped clock.
fn stepped(ctx: &MmArc) -> (Arc<CoinsContext>, Arc<SteppedClock>) {
    let coins_ctx = CoinsContext::from_ctx(ctx).unwrap();
    let clock = Arc::new(SteppedClock::default());
    coins_ctx.evm_accepted_nonces.use_test_clock(clock.clone());
    (coins_ctx, clock)
}

fn recorded(coins_ctx: &CoinsContext, coin: &EthCoin) -> Option<U256> {
    coins_ctx
        .evm_accepted_nonces
        .recorded(&coin.nonce_chain(), coin.my_address)
}

/// The transaction count `n` of an account, as a node reports it and a transaction carries it. The values of the
/// tests are counts of a stub account.
fn tx_count(n: u64) -> U256 { U256::from(n) }

fn record(coins_ctx: &CoinsContext, coin: &EthCoin, count: u64) {
    coins_ctx
        .evm_accepted_nonces
        .record(&coin.nonce_chain(), coin.my_address, tx_count(count));
}

async fn send_of(ctx: MmArc, coin: EthCoin) -> Result<SignedEthTx, TransactionErr> {
    let to = coin.my_address;
    sign_and_send_transaction_impl(
        ctx,
        coin,
        1000000000000u64.into(),
        Action::Call(to),
        vec![],
        21000.into(),
    )
    .await
}

fn send(ctx: &MmArc, coin: &EthCoin) -> Result<SignedEthTx, TransactionErr> {
    block_on(send_of(ctx.clone(), coin.clone()))
}

/// The lines this thread logged that hold `marker`.
fn lines_with(marker: &str) -> Vec<String> {
    captured_log_lines_of_this_thread()
        .into_iter()
        .filter(|line| line.contains(marker))
        .collect()
}

/// The warn line of a node that is left out of a read. `node` is the node as its lines name it (CRD ch.35 R35.1.16):
/// its URL without a credential and a path, at `position` of the `nodes` nodes of the coin. `taken` is the count the
/// read takes.
fn left_out_line(
    node: &str,
    position: usize,
    nodes: usize,
    reported: u64,
    addr: Address,
    taken: u64,
    hosts: usize,
) -> String {
    format!(
        "WARN [ETH] {node} (node {position} of {nodes}) reports pending nonce {reported} for addr {addr:?}, above \
         nonce {taken} that nodes of {hosts} hosts report; it is left out of this read"
    )
}

fn stale_line(reported: u64, addr: Address, recorded: u64) -> String {
    format!(
        "WARN [ETH] the nodes report pending nonce {reported} for addr {addr:?}, not above nonce {recorded} of the \
         last accepted transaction; asking again"
    )
}

fn stale_bound_line(reported: u64, addr: Address) -> String {
    format!("WARN [ETH] the nodes still report pending nonce {reported} for addr {addr:?} after 30 s; going on with it")
}

// ─── T35.43: the agreed nonce ───────────────────────────────────────────────

/// The answers of one round: the host of each node (an empty one is a node without a host) and its answer.
fn round(answers: &[(&str, u64)]) -> Vec<(Option<String>, U256)> {
    answers
        .iter()
        .map(|(host, answer)| ((!host.is_empty()).then(|| (*host).to_owned()), tx_count(*answer)))
        .collect()
}

fn agreed(expected: u64, reported_by: &[usize], left_out: &[usize], hosts: usize) -> Option<NonceDecision> {
    Some(NonceDecision::Agreed(AgreedNonce {
        nonce: tx_count(expected),
        reported_by: reported_by.to_vec(),
        left_out: left_out.to_vec(),
        hosts,
    }))
}

#[test]
fn t35_43_the_rows_of_the_rule_on_the_decision() {
    let no_record = None;
    let record_5 = Some(tx_count(5));
    // Each row: its name, the answers, the record, and the decision.
    let rows = [
        (
            "5, 5, 7 of three hosts",
            round(&[("a", 5), ("b", 5), ("c", 7)]),
            no_record,
            agreed(5, &[0, 1], &[2], 2),
        ),
        (
            "5, 7, 7",
            round(&[("a", 5), ("b", 7), ("c", 7)]),
            no_record,
            agreed(7, &[1, 2], &[], 2),
        ),
        (
            "5 and 7 of two hosts",
            round(&[("a", 5), ("b", 7)]),
            no_record,
            agreed(7, &[1], &[], 1),
        ),
        (
            "5, 6, 7",
            round(&[("a", 5), ("b", 6), ("c", 7)]),
            no_record,
            agreed(7, &[2], &[], 1),
        ),
        (
            "two nodes of one host with 5, another host with 7",
            round(&[("a", 5), ("a", 5), ("b", 7)]),
            no_record,
            agreed(7, &[2], &[], 1),
        ),
        (
            "5, 5, 6, 6, 7",
            round(&[("a", 5), ("b", 5), ("c", 6), ("d", 6), ("e", 7)]),
            no_record,
            agreed(6, &[2, 3], &[4], 2),
        ),
        (
            "record 5: 5, 5, 6",
            round(&[("a", 5), ("b", 5), ("c", 6)]),
            record_5,
            agreed(6, &[2], &[], 1),
        ),
        (
            "record 5: 5, 6, 6, 9",
            round(&[("a", 5), ("b", 6), ("c", 6), ("d", 9)]),
            record_5,
            agreed(6, &[1, 2], &[3], 2),
        ),
        (
            "record 5: 5 and 5 are a stale round",
            round(&[("a", 5), ("b", 5)]),
            record_5,
            Some(NonceDecision::Stale {
                highest: 5.into(),
                recorded: 5.into(),
            }),
        ),
        (
            "5 and 5 after the bound, the record deleted",
            round(&[("a", 5), ("b", 5)]),
            no_record,
            agreed(5, &[0, 1], &[], 2),
        ),
        (
            "record 5: a lower answer that two hosts report does not count",
            round(&[("a", 4), ("b", 4), ("c", 6)]),
            record_5,
            agreed(6, &[2], &[], 1),
        ),
        (
            "record 5: a stale round names its highest answer",
            round(&[("a", 3), ("b", 5), ("c", 4)]),
            record_5,
            Some(NonceDecision::Stale {
                highest: 5.into(),
                recorded: 5.into(),
            }),
        ),
        (
            "record 5: 4, 4 and 5 are a stale round",
            round(&[("a", 4), ("b", 4), ("c", 5)]),
            record_5,
            Some(NonceDecision::Stale {
                highest: 5.into(),
                recorded: 5.into(),
            }),
        ),
        (
            "record 5: 4, 4 and 3 are a stale round",
            round(&[("a", 4), ("b", 4), ("c", 3)]),
            record_5,
            Some(NonceDecision::Stale {
                highest: 4.into(),
                recorded: 5.into(),
            }),
        ),
        (
            "a node without a host counts for no host",
            round(&[("", 5), ("a", 5), ("b", 7)]),
            no_record,
            agreed(7, &[2], &[], 1),
        ),
        (
            "two nodes without a host are not two hosts",
            round(&[("", 5), ("", 5), ("b", 7)]),
            no_record,
            agreed(7, &[2], &[], 1),
        ),
        (
            "a node without a host can be left out",
            round(&[("", 9), ("a", 5), ("b", 5)]),
            no_record,
            agreed(5, &[1, 2], &[0], 2),
        ),
        (
            "a node without a host belongs to the set when it reported the nonce",
            round(&[("", 5), ("a", 5), ("b", 5)]),
            no_record,
            agreed(5, &[0, 1, 2], &[], 2),
        ),
        (
            "a node without a host can be the highest one",
            round(&[("", 7), ("a", 5), ("b", 6)]),
            no_record,
            agreed(7, &[0], &[], 0),
        ),
        ("one node", round(&[("a", 5)]), no_record, agreed(5, &[0], &[], 1)),
        ("no answer", round(&[]), no_record, None),
        ("no answer and a record", round(&[]), record_5, None),
    ];
    for (name, answers, record, decision) in rows {
        assert_eq!((name, decide_nonce(&answers, record)), (name, decision));
    }
}

fn at_the_bound(expected: u64, reported_by: &[usize], left_out: &[usize], hosts: usize) -> Option<AgreedNonce> {
    Some(AgreedNonce {
        nonce: tx_count(expected),
        reported_by: reported_by.to_vec(),
        left_out: left_out.to_vec(),
        hosts,
    })
}

#[test]
fn t35_43_the_rows_of_the_rule_on_the_decision_at_the_bound() {
    // Each row: its name, the answers of a round that is stale to a record of 5, and the decision at the bound.
    let rows = [
        (
            "4, 4 and 5 of three hosts: the node of the recorded nonce, and none is left out",
            round(&[("a", 4), ("b", 4), ("c", 5)]),
            at_the_bound(5, &[2], &[], 1),
        ),
        (
            "4, 4 and 3: no answer equals the record, two hosts agree on 4",
            round(&[("a", 4), ("b", 4), ("c", 3)]),
            at_the_bound(4, &[0, 1], &[], 2),
        ),
        (
            "5 and 5",
            round(&[("a", 5), ("b", 5)]),
            at_the_bound(5, &[0, 1], &[], 2),
        ),
        (
            "5, 4 and 5: every node of the recorded nonce",
            round(&[("a", 5), ("b", 4), ("c", 5)]),
            at_the_bound(5, &[0, 2], &[], 2),
        ),
        (
            "2, 4 and 3: no answer equals the record and no two hosts agree, the highest answer",
            round(&[("a", 2), ("b", 4), ("c", 3)]),
            at_the_bound(4, &[1], &[], 1),
        ),
        (
            "3, 3 and 4: no answer equals the record, the decision over every answer leaves the node of 4 out",
            round(&[("a", 3), ("b", 3), ("c", 4)]),
            at_the_bound(3, &[0, 1], &[2], 2),
        ),
        (
            "a node without a host that reported the recorded nonce",
            round(&[("", 5), ("a", 4), ("b", 4)]),
            at_the_bound(5, &[0], &[], 0),
        ),
        ("one node", round(&[("a", 4)]), at_the_bound(4, &[0], &[], 1)),
        ("no answer", round(&[]), None),
    ];
    for (name, answers, decision) in rows {
        assert_eq!(
            (name, decide_nonce_at_the_bound(&answers, tx_count(5))),
            (name, decision)
        );
    }
}

/// One row of the rule through a send: the nodes, the record, and what the send does.
struct SendRow {
    name: &'static str,
    nodes: Vec<Spec>,
    record: Option<u64>,
    /// The nonce the transaction is signed with.
    expected: u64,
    /// The hosts of the nodes of the broadcast.
    set: Vec<&'static str>,
    /// The nodes that are left out: host, position, and answer.
    left_out: Vec<(&'static str, usize, u64)>,
    /// The number of hosts that report the nonce.
    hosts: usize,
    /// The pauses of the wait on a stale round.
    pauses: usize,
}

#[test]
fn t35_43_the_rows_of_the_rule_through_a_send() {
    let capturing = install_log_capture();
    let rows = vec![
        SendRow {
            name: "5, 5, 7 of three hosts",
            nodes: vec![
                node("http://n1.test", &[5]),
                node("http://n2.test", &[5]),
                node("http://n3.test", &[7]),
            ],
            record: None,
            expected: 5,
            set: vec!["n1.test", "n2.test"],
            left_out: vec![("http://n3.test", 3, 7)],
            hosts: 2,
            pauses: 0,
        },
        SendRow {
            name: "5, 7, 7",
            nodes: vec![
                node("http://n1.test", &[5]),
                node("http://n2.test", &[7]),
                node("http://n3.test", &[7]),
            ],
            record: None,
            expected: 7,
            set: vec!["n2.test", "n3.test"],
            left_out: vec![],
            hosts: 2,
            pauses: 0,
        },
        SendRow {
            name: "5 and 7 of two hosts",
            nodes: vec![node("http://n1.test", &[5]), node("http://n2.test", &[7])],
            record: None,
            expected: 7,
            set: vec!["n2.test"],
            left_out: vec![],
            hosts: 1,
            pauses: 0,
        },
        SendRow {
            name: "5, 6, 7",
            nodes: vec![
                node("http://n1.test", &[5]),
                node("http://n2.test", &[6]),
                node("http://n3.test", &[7]),
            ],
            record: None,
            expected: 7,
            set: vec!["n3.test"],
            left_out: vec![],
            hosts: 1,
            pauses: 0,
        },
        SendRow {
            // The two nodes of one host differ in the scheme and the port only.
            name: "two nodes of one host with 5, another host with 7",
            nodes: vec![
                node("http://n1.test:8545", &[5]),
                node("https://n1.test", &[5]),
                node("http://n2.test", &[7]),
            ],
            record: None,
            expected: 7,
            set: vec!["n2.test"],
            left_out: vec![],
            hosts: 1,
            pauses: 0,
        },
        SendRow {
            name: "5, 5, 6, 6, 7",
            nodes: vec![
                node("http://n1.test", &[5]),
                node("http://n2.test", &[5]),
                node("http://n3.test", &[6]),
                node("http://n4.test", &[6]),
                node("http://n5.test", &[7]),
            ],
            record: None,
            expected: 6,
            set: vec!["n3.test", "n4.test"],
            left_out: vec![("http://n5.test", 5, 7)],
            hosts: 2,
            pauses: 0,
        },
        SendRow {
            name: "record 5: 5, 5, 6",
            nodes: vec![
                node("http://n1.test", &[5]),
                node("http://n2.test", &[5]),
                node("http://n3.test", &[6]),
            ],
            record: Some(5),
            expected: 6,
            set: vec!["n3.test"],
            left_out: vec![],
            hosts: 1,
            pauses: 0,
        },
        SendRow {
            name: "record 5: 5, 6, 6, 9",
            nodes: vec![
                node("http://n1.test", &[5]),
                node("http://n2.test", &[6]),
                node("http://n3.test", &[6]),
                node("http://n4.test", &[9]),
            ],
            record: Some(5),
            expected: 6,
            set: vec!["n2.test", "n3.test"],
            left_out: vec![("http://n4.test", 4, 9)],
            hosts: 2,
            pauses: 0,
        },
        SendRow {
            name: "record 5: 5 and 5 are a stale round and give 5 after the bound",
            nodes: vec![node("http://n1.test", &[5]), node("http://n2.test", &[5])],
            record: Some(5),
            expected: 5,
            set: vec!["n1.test", "n2.test"],
            left_out: vec![],
            hosts: 2,
            pauses: 30,
        },
        SendRow {
            name: "a node without a host counts for no host",
            nodes: vec![
                node_without_host("http://n1.test", &[5]),
                node("http://n2.test", &[5]),
                node("http://n3.test", &[7]),
            ],
            record: None,
            expected: 7,
            set: vec!["n3.test"],
            left_out: vec![],
            hosts: 1,
            pauses: 0,
        },
        SendRow {
            name: "a node without a host is left out and is in the set like any other",
            nodes: vec![
                node_without_host("http://n1.test", &[9]),
                node_without_host("http://n2.test", &[5]),
                node("http://n3.test", &[5]),
                node("http://n4.test", &[5]),
            ],
            record: None,
            expected: 5,
            set: vec!["n2.test", "n3.test", "n4.test"],
            left_out: vec![("http://n1.test", 1, 9)],
            hosts: 2,
            pauses: 0,
        },
    ];
    for row in rows {
        let name = row.name;
        let node_count = row.nodes.len();
        let nodes = Nodes::new(row.nodes);
        // Every node of the set refuses the transaction, so each of them is seen to receive it.
        nodes.accepting.store(false, AtomicOrdering::SeqCst);
        let (ctx, coin) = eth_over(&nodes);
        let (coins_ctx, clock) = stepped(&ctx);
        if let Some(count) = row.record {
            record(&coins_ctx, &coin, count);
        }
        let before = lines_with(LEFT_OUT).len();

        let failed = send(&ctx, &coin).is_err();
        assert_eq!((name, failed), (name, true));
        let set: Vec<(String, u64)> = row.set.iter().map(|host| ((*host).to_owned(), row.expected)).collect();
        assert_eq!((name, nodes.take_sent()), (name, set));
        assert_eq!((name, clock.pauses()), (name, row.pauses));
        if capturing {
            let lines: Vec<String> = row
                .left_out
                .iter()
                .map(|(host, position, reported)| {
                    left_out_line(
                        host,
                        *position,
                        node_count,
                        *reported,
                        coin.my_address,
                        row.expected,
                        row.hosts,
                    )
                })
                .collect();
            assert_eq!((name, lines_with(LEFT_OUT).split_off(before)), (name, lines));
        }
    }
}

/// One row of the bound of a stale round through a send, with a record of 5: the nodes and what the send does.
struct BoundRow {
    name: &'static str,
    nodes: Vec<Spec>,
    /// The highest answer, which the line of the first stale round names.
    highest: u64,
    /// The nonce the send goes on with at the bound.
    expected: u64,
    /// The hosts of the nodes of the broadcast.
    set: Vec<&'static str>,
    /// The nodes that are left out: the node as its line names it, its position, its answer and the number of
    /// hosts that report the nonce.
    left_out: Vec<(&'static str, usize, u64, usize)>,
}

#[test]
fn t35_43_the_rows_of_the_bound_of_a_stale_round_through_a_send() {
    let capturing = install_log_capture();
    let rows = vec![
        BoundRow {
            name: "4, 4 and 5 of three hosts",
            nodes: vec![
                node("http://n1.test", &[4]),
                node("http://n2.test", &[4]),
                node("http://n3.test", &[5]),
            ],
            highest: 5,
            expected: 5,
            set: vec!["n3.test"],
            left_out: vec![],
        },
        BoundRow {
            name: "4, 4 and 3",
            nodes: vec![
                node("http://n1.test", &[4]),
                node("http://n2.test", &[4]),
                node("http://n3.test", &[3]),
            ],
            highest: 4,
            expected: 4,
            set: vec!["n1.test", "n2.test"],
            left_out: vec![],
        },
        BoundRow {
            name: "5 and 5",
            nodes: vec![node("http://n1.test", &[5]), node("http://n2.test", &[5])],
            highest: 5,
            expected: 5,
            set: vec!["n1.test", "n2.test"],
            left_out: vec![],
        },
        BoundRow {
            // No answer equals the record: the decision is the one over every answer, with its left-out node.
            name: "3, 3 and 4",
            nodes: vec![
                node("http://n1.test", &[3]),
                node("http://n2.test", &[3]),
                node("http://n3.test", &[4]),
            ],
            highest: 4,
            expected: 3,
            set: vec!["n1.test", "n2.test"],
            left_out: vec![("http://n3.test", 3, 4, 2)],
        },
    ];
    for row in rows {
        let name = row.name;
        let node_count = row.nodes.len();
        let nodes = Nodes::new(row.nodes);
        // Every node of the set refuses the transaction: each of them is seen to receive it, and the send writes no
        // record of its own.
        nodes.accepting.store(false, AtomicOrdering::SeqCst);
        let (ctx, coin) = eth_over(&nodes);
        let (coins_ctx, clock) = stepped(&ctx);
        record(&coins_ctx, &coin, 5);
        let before = (
            lines_with(STALE).len(),
            lines_with(STALE_BOUND).len(),
            lines_with(LEFT_OUT).len(),
        );

        let failed = send(&ctx, &coin).is_err();
        assert_eq!((name, failed), (name, true));
        let set: Vec<(String, u64)> = row.set.iter().map(|host| ((*host).to_owned(), row.expected)).collect();
        assert_eq!((name, nodes.take_sent()), (name, set));
        assert_eq!((name, clock.pauses()), (name, 30));
        assert_eq!((name, nodes.nonce_requests()), (name, 31));
        assert_eq!((name, recorded(&coins_ctx, &coin)), (name, None));
        if capturing {
            let stale = vec![stale_line(row.highest, coin.my_address, 5)];
            assert_eq!((name, lines_with(STALE).split_off(before.0)), (name, stale));
            let bound = vec![stale_bound_line(row.expected, coin.my_address)];
            assert_eq!((name, lines_with(STALE_BOUND).split_off(before.1)), (name, bound));
            let left_out: Vec<String> = row
                .left_out
                .iter()
                .map(|(node, position, reported, hosts)| {
                    left_out_line(
                        node,
                        *position,
                        node_count,
                        *reported,
                        coin.my_address,
                        row.expected,
                        *hosts,
                    )
                })
                .collect();
            assert_eq!((name, lines_with(LEFT_OUT).split_off(before.2)), (name, left_out));
        }
    }
}

#[test]
fn t35_43_an_accepted_send_takes_the_agreed_nonce_and_leaves_the_node_above_it_out() {
    let capturing = install_log_capture();
    let nodes = Nodes::new(vec![
        node("http://n1.test", &[5]),
        node("http://n2.test", &[5]),
        node("http://n3.test", &[7]),
    ]);
    let (ctx, coin) = eth_over(&nodes);
    let (coins_ctx, clock) = stepped(&ctx);
    let before = lines_with(LEFT_OUT).len();

    let signed = send(&ctx, &coin).unwrap();
    assert_eq!(signed.nonce, U256::from(5));
    let sent = nodes.take_sent();
    assert!(!sent.is_empty(), "nothing was broadcast");
    assert!(
        sent.iter().all(|(host, nonce)| host != "n3.test" && *nonce == 5),
        "the node that is left out got the transaction, or the nonce is not the agreed one"
    );
    assert_eq!(recorded(&coins_ctx, &coin), Some(5.into()));
    // The poll of step 3 takes the highest answer, 7, and ends the wait at once.
    assert_eq!(clock.pauses(), 0);
    assert_eq!(nodes.nonce_requests(), 2, "one round of step 1 and one poll of step 3");
    if capturing {
        assert_eq!(lines_with(LEFT_OUT).split_off(before), vec![left_out_line(
            "http://n3.test",
            3,
            3,
            7,
            coin.my_address,
            5,
            2
        )]);
    }
}

#[test]
fn t35_43_the_line_of_a_node_that_cannot_be_named() {
    let addr = Address::from_slice(&[0x11; 20]);
    let text = left_out_nonce_text("ETH", tx_count(7), addr, tx_count(5), 2, |_, _| None);
    assert_eq!(
        text,
        format!(
            "[ETH] a node reports pending nonce 7 for addr {addr:?}, above nonce 5 that nodes of 2 hosts report; it is \
             left out of this read"
        )
    );
}

// ─── T35.44: every site ─────────────────────────────────────────────────────

/// A site that builds a transaction and returns it without a broadcast.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Site {
    Withdraw,
    NftWithdraw,
    Signer,
}

const SITES: [Site; 3] = [Site::Withdraw, Site::NftWithdraw, Site::Signer];

fn mock_withdraw_balance() {
    evm_withdraw_balance.mock_safe(|_, _| {
        let balance = wei_from_big_decimal(&1000000000.into(), 18).unwrap();
        MockResult::Return(Box::new(futures01::future::ok(balance)))
    });
}

fn withdraw_request() -> WithdrawRequest {
    WithdrawRequest {
        memo: None,
        expiration_seconds: None,
        fee_method: None,
        gasless: None,
        amount: 1.into(),
        from: None,
        to: format!("0x{RECIPIENT}"),
        coin: "ETH".to_string(),
        max: false,
        fee: Some(WithdrawFee::EthGas {
            gas: 150000,
            gas_price: 1.into(),
        }),
    }
}

fn nft_request(coin: &EthCoin) -> EvmTxRequest {
    EvmTxRequest {
        coin: coin.clone(),
        contract_address: Address::from_slice(&[0xcd; 20]),
        to_address: Address::from_slice(&[0xef; 20]),
        data: vec![1, 2, 3],
        fee: Some(WithdrawFee::EthGas {
            gas: 150000,
            gas_price: 1.into(),
        }),
    }
}

fn sign_request() -> SignRawTransactionRequest {
    SignRawTransactionRequest {
        coin: "ETH".to_string(),
        tx: SignRawTransactionEnum::ETH(SignEthTransactionParams {
            value: Some(1.into()),
            to: Some(RECIPIENT.to_string()),
            data: None,
            gas_limit: 21000,
            gas_price: 1.into(),
        }),
    }
}

fn nonce_of(raw: &[u8]) -> u64 { signed_eth_tx_from_bytes(raw).unwrap().nonce.as_u64() }

/// The nonce of the transaction that `site` builds with `step_limit_s` as the limit of one making of step 1, or
/// the text of the transport error of the site.
fn built_nonce(site: Site, ctx: &MmArc, coin: &EthCoin, step_limit_s: f64) -> Result<u64, String> {
    match site {
        Site::Withdraw => {
            let request = withdraw_request();
            let plan = build_evm_withdraw_plan_within(ctx, coin, &request, coin.my_address, step_limit_s);
            match block_on(plan) {
                Ok((plan, _nonce_lock)) => Ok(plan.unsigned.nonce.as_u64()),
                Err(e) => match e.into_inner() {
                    WithdrawError::Transport(text) => Err(text),
                    _ => panic!("a failed nonce read of the withdraw is its transport error"),
                },
            }
        },
        Site::NftWithdraw => match block_on(build_signed_tx_within(ctx, nft_request(coin), step_limit_s)) {
            Ok(details) => Ok(nonce_of(&details.tx_hex.0)),
            Err(GetNftInfoError::Transport(text)) => Err(text),
            Err(_) => panic!("a failed nonce read of the NFT withdraw is its transport error"),
        },
        Site::Signer => match block_on(sign_raw_eth_tx_within(coin.clone(), sign_request(), step_limit_s)) {
            Ok(signed) => Ok(nonce_of(&signed.tx_hex.0)),
            Err(e) => match e.into_inner() {
                RawTransactionError::Transport(text) => Err(text),
                _ => panic!("a failed nonce read of the signer is its transport error"),
            },
        },
    }
}

#[test]
fn t35_44_each_site_takes_the_agreed_nonce_and_writes_no_record() {
    let capturing = install_log_capture();
    mock_withdraw_balance();
    for site in SITES {
        let nodes = Nodes::new(vec![
            node("http://n1.test", &[5]),
            node("http://n2.test", &[5]),
            node("http://n3.test", &[7]),
        ]);
        let (ctx, coin) = eth_over(&nodes);
        let (coins_ctx, clock) = stepped(&ctx);
        let before = lines_with(LEFT_OUT).len();

        let nonce = built_nonce(site, &ctx, &coin, BUILD_NONCE_STEP_LIMIT_S);
        assert_eq!((site, nonce), (site, Ok(5)));
        assert_eq!((site, recorded(&coins_ctx, &coin)), (site, None));
        assert_eq!((site, clock.pauses()), (site, 0));
        assert_eq!((site, nodes.nonce_requests()), (site, 1));
        assert_eq!((site, nodes.take_sent()), (site, vec![]));
        if capturing {
            let line = left_out_line("http://n3.test", 3, 3, 7, coin.my_address, 5, 2);
            assert_eq!((site, lines_with(LEFT_OUT).split_off(before)), (site, vec![line]));
        }
    }
}

#[test]
fn t35_44_the_entry_points_of_the_sites_take_the_agreed_nonce() {
    mock_withdraw_balance();
    let nodes = Nodes::new(vec![
        node("http://n1.test", &[5]),
        node("http://n2.test", &[5]),
        node("http://n3.test", &[7]),
    ]);
    let (ctx, coin) = eth_over(&nodes);
    let (coins_ctx, _clock) = stepped(&ctx);

    let details = block_on(withdraw_impl(ctx.clone(), coin.clone(), withdraw_request())).unwrap();
    let withdrawn = signed_eth_tx_from_bytes(&details.tx_hex.0).unwrap();
    assert_eq!(withdrawn.nonce, U256::from(5));
    assert_eq!(withdrawn.sender(), coin.my_address);

    let signed = block_on(sign_raw_eth_tx_impl(coin.clone(), sign_request())).unwrap();
    let signed = signed_eth_tx_from_bytes(&signed.tx_hex.0).unwrap();
    assert_eq!(signed.nonce, U256::from(5));
    assert_eq!(signed.sender(), coin.my_address);

    assert_eq!(recorded(&coins_ctx, &coin), None);
    assert_eq!(nodes.take_sent(), vec![]);
}

#[test]
fn t35_44_each_site_waits_on_a_stale_round() {
    let capturing = install_log_capture();
    mock_withdraw_balance();
    for site in SITES {
        let nodes = Nodes::new(vec![node("http://n1.test", &[7, 8]), node("http://n2.test", &[7, 8])]);
        let (ctx, coin) = eth_over(&nodes);
        let (coins_ctx, clock) = stepped(&ctx);
        record(&coins_ctx, &coin, 7);
        let before = lines_with(STALE).len();

        let nonce = built_nonce(site, &ctx, &coin, BUILD_NONCE_STEP_LIMIT_S);
        assert_eq!((site, nonce), (site, Ok(8)));
        assert_eq!((site, clock.pauses()), (site, 1));
        assert_eq!((site, nodes.nonce_requests()), (site, 2));
        // The record is neither written nor deleted by the site.
        assert_eq!((site, recorded(&coins_ctx, &coin)), (site, Some(7.into())));
        if capturing {
            let line = stale_line(7, coin.my_address, 7);
            assert_eq!((site, lines_with(STALE).split_off(before)), (site, vec![line]));
        }
    }
}

#[test]
fn t35_44_a_stale_round_of_a_site_ends_at_its_bound_with_the_record_deleted() {
    let capturing = install_log_capture();
    mock_withdraw_balance();
    for site in SITES {
        let nodes = Nodes::new(vec![node("http://n1.test", &[7]), node("http://n2.test", &[7])]);
        let (ctx, coin) = eth_over(&nodes);
        let (coins_ctx, clock) = stepped(&ctx);
        record(&coins_ctx, &coin, 7);
        let before = (lines_with(STALE).len(), lines_with(STALE_BOUND).len());

        // The stale round runs for 30 s of the stepped clock, past the limit of one making of step 1, and ends at
        // its own bound: the site does not fail.
        let nonce = built_nonce(site, &ctx, &coin, BUILD_NONCE_STEP_LIMIT_S);
        assert_eq!((site, nonce), (site, Ok(7)));
        assert_eq!((site, clock.pauses()), (site, 30));
        assert_eq!((site, nodes.nonce_requests()), (site, 31));
        assert_eq!((site, recorded(&coins_ctx, &coin)), (site, None));
        if capturing {
            let stale = vec![stale_line(7, coin.my_address, 7)];
            assert_eq!((site, lines_with(STALE).split_off(before.0)), (site, stale));
            let bound = vec![stale_bound_line(7, coin.my_address)];
            assert_eq!((site, lines_with(STALE_BOUND).split_off(before.1)), (site, bound));
        }
    }
}

#[test]
fn t35_44_a_step_one_without_an_answer_fails_at_the_limit_of_the_site() {
    mock_withdraw_balance();
    for site in SITES {
        // The nodes never answer, so only the limit can end the making of step 1: no margin of real time.
        let nodes = Nodes::new(vec![hanging("http://n1.test"), hanging("http://n2.test")]);
        let (ctx, coin) = eth_over(&nodes);
        let (coins_ctx, clock) = stepped(&ctx);

        let nonce = built_nonce(site, &ctx, &coin, SHORT_LIMIT_S);
        assert_eq!((site, nonce), (site, Err("Get address nonce timed out".to_owned())));
        assert_eq!((site, clock.pauses()), (site, 0));
        assert_eq!((site, nodes.nonce_requests()), (site, 1));
        assert_eq!((site, recorded(&coins_ctx, &coin)), (site, None));
    }
}

/// A transaction of nonce 11 that `key` signed, as bytes.
fn raw_tx_of(key: &KeyPair) -> Vec<u8> {
    let tx = UnSignedEthTx {
        nonce: tx_count(11),
        value: 1.into(),
        action: Action::Call(Address::from_slice(&[0xef; 20])),
        data: vec![],
        gas: 21000.into(),
        gas_price: 1000000000u64.into(),
    };
    rlp::encode(&tx.sign(key.secret(), None)).to_vec()
}

fn own_key(coin: &EthCoin) -> KeyPair {
    match &coin.signer {
        EthSigner::Local(key) => key.clone(),
        #[allow(unreachable_patterns)]
        _ => panic!("the coin of the tests signs with a local key"),
    }
}

fn another_key() -> KeyPair { KeyPair::from_secret_slice(&[0x11; 32]).unwrap() }

/// Submits `raw` through the raw submission of a new coin, by its hex form or by its bytes, with the nodes accepting
/// it or not. The answer of the submission and the record of the coin's own address after it.
fn submitted(
    raw_of: impl Fn(&EthCoin) -> Vec<u8>,
    by_hex: bool,
    accepted: bool,
) -> (Result<String, String>, Option<U256>) {
    let nodes = Nodes::new(vec![node("http://n1.test", &[5])]);
    nodes.raw_accepting.store(accepted, AtomicOrdering::SeqCst);
    let (ctx, coin) = eth_over(&nodes);
    let coins_ctx = CoinsContext::from_ctx(&ctx).unwrap();
    let raw = raw_of(&coin);
    let answer = if by_hex {
        coin.send_raw_tx(&format!("0x{}", hex::encode(&raw))).wait()
    } else {
        coin.send_raw_tx_bytes(&raw).wait()
    };
    assert_eq!(*nodes.submitted.lock().unwrap(), vec![raw], "the node got other bytes");
    assert_eq!(nodes.nonce_requests(), 0, "the submission asked for a nonce");
    (answer, recorded(&coins_ctx, &coin))
}

#[test]
fn t35_44_the_raw_submission_records_an_accepted_transaction_of_the_own_address_only() {
    let taken = Ok(TX_HASH.trim_start_matches("0x").to_owned());
    for by_hex in [true, false] {
        // An accepted transaction of the coin's own address writes the record with its nonce.
        let (answer, record) = submitted(|coin| raw_tx_of(&own_key(coin)), by_hex, true);
        assert_eq!((by_hex, answer, record), (by_hex, taken.clone(), Some(11.into())));

        // One of another address, and bytes that are not read as a transaction, write none; the answer is the same.
        let (answer, record) = submitted(|_| raw_tx_of(&another_key()), by_hex, true);
        assert_eq!((by_hex, answer, record), (by_hex, taken.clone(), None));
        let (answer, record) = submitted(|_| vec![1, 2, 3], by_hex, true);
        assert_eq!((by_hex, answer, record), (by_hex, taken.clone(), None));

        // One that the nodes refuse writes none, and the submission fails with the node's text as before.
        let (answer, record) = submitted(|coin| raw_tx_of(&own_key(coin)), by_hex, false);
        assert_eq!((by_hex, record), (by_hex, None));
        let refused = answer.is_err_and(|text| text.contains("nonce too low"));
        assert_eq!((by_hex, refused), (by_hex, true));
    }
}

// ─── T35.45: the lock per chain and address ─────────────────────────────────

type Side = Pin<Box<dyn Future03<Output = ()>>>;

/// Polls `side` a few times without waiting between the polls. `true` when it ended.
fn polled_to_its_end(side: &mut Side) -> bool {
    let waker = futures::task::noop_waker();
    let mut cx = std::task::Context::from_waker(&waker);
    (0..POLLS).any(|_| side.as_mut().poll(&mut cx).is_ready())
}

fn sending(ctx: &MmArc, coin: &EthCoin) -> Side { Box::pin(send_of(ctx.clone(), coin.clone()).map(|_| ())) }

fn withdrawing(ctx: &MmArc, coin: &EthCoin) -> Side {
    Box::pin(withdraw_impl(ctx.clone(), coin.clone(), withdraw_request()).map(|_| ()))
}

fn withdrawing_nft(ctx: &MmArc, coin: &EthCoin) -> Side {
    let (ctx, request) = (ctx.clone(), nft_request(coin));
    Box::pin(async move {
        let _ = build_signed_tx_within(&ctx, request, BUILD_NONCE_STEP_LIMIT_S).await;
    })
}

fn signing(coin: &EthCoin) -> Side { Box::pin(sign_raw_eth_tx_impl(coin.clone(), sign_request()).map(|_| ())) }

/// The order of the nonce requests while one side is held. `first` is polled until it waits: its nodes never
/// answer the nonce request, so it keeps its lock. Then `second` is polled, `first` is dropped, which releases its
/// lock, and `second` is polled again. The answer is the addresses the nodes were asked about after each of the
/// three steps. A side that waits for the lock of `first` asks no node before `first` is dropped. Nothing here
/// depends on a time: a side is polled a fixed number of times, and no node ever answers.
fn asked_while_the_first_is_held(nodes: &Nodes, mut first: Side, mut second: Side) -> [Vec<Address>; 3] {
    assert!(!polled_to_its_end(&mut first), "the first side ended");
    let after_the_first = nodes.asked();
    assert!(!polled_to_its_end(&mut second), "the second side ended");
    let while_held = nodes.asked();
    drop(first);
    assert!(!polled_to_its_end(&mut second), "the second side ended");
    [after_the_first, while_held, nodes.asked()]
}

/// The coin with `key` as the key of its address, before the coin is shared.
fn with_key(mut coin: EthCoin, key: KeyPair) -> EthCoin {
    let fields = Arc::get_mut(&mut coin.0).expect("the coin is not shared yet");
    fields.my_address = key.address();
    fields.derivation_method = DerivationMethod::Iguana(key.address());
    fields.signer = EthSigner::Local(key);
    coin
}

fn with_chain_id(mut coin: EthCoin, chain_id: u64) -> EthCoin {
    Arc::get_mut(&mut coin.0).expect("the coin is not shared yet").chain_id = Some(chain_id);
    coin
}

#[test]
fn t35_45_two_sends_of_different_chains_do_not_wait_for_each_other() {
    let nodes = Nodes::new(vec![hanging("http://n1.test")]);
    let (ctx, coin) = eth_over(&nodes);
    let other = with_chain_id(eth_over(&nodes).1, 137);
    assert_ne!(coin.nonce_chain(), other.nonce_chain());
    let addr = coin.my_address;
    assert_eq!(other.my_address, addr);

    let asked = asked_while_the_first_is_held(&nodes, sending(&ctx, &coin), sending(&ctx, &other));
    assert_eq!(asked, [vec![addr], vec![addr, addr], vec![addr, addr]]);
}

#[test]
fn t35_45_two_addresses_of_one_chain_do_not_wait_for_each_other() {
    let nodes = Nodes::new(vec![hanging("http://n1.test")]);
    let (ctx, coin) = eth_over(&nodes);
    let other = with_key(eth_over(&nodes).1, another_key());
    assert_eq!(coin.nonce_chain(), other.nonce_chain());
    let (addr, other_addr) = (coin.my_address, other.my_address);
    assert_ne!(addr, other_addr);

    let asked = asked_while_the_first_is_held(&nodes, sending(&ctx, &coin), sending(&ctx, &other));
    assert_eq!(asked, [vec![addr], vec![addr, other_addr], vec![addr, other_addr]]);
}

#[test]
fn t35_45_a_withdraw_from_another_address_does_not_wait_for_a_send() {
    mock_withdraw_balance();
    let nodes = Nodes::new(vec![hanging("http://n1.test")]);
    let (ctx, coin) = eth_over(&nodes);
    let (addr, other_addr) = (coin.my_address, another_key().address());
    let (plan_ctx, plan_coin) = (ctx.clone(), coin.clone());
    let withdraw_of_the_other: Side = Box::pin(async move {
        let request = withdraw_request();
        let _ = build_evm_withdraw_plan(&plan_ctx, &plan_coin, &request, other_addr).await;
    });

    let asked = asked_while_the_first_is_held(&nodes, sending(&ctx, &coin), withdraw_of_the_other);
    assert_eq!(asked, [vec![addr], vec![addr, other_addr], vec![addr, other_addr]]);
}

#[test]
fn t35_45_a_platform_coin_and_its_token_on_one_address_wait_for_each_other() {
    let nodes = Nodes::new(vec![hanging("http://n1.test")]);
    let (ctx, platform) = eth_over(&nodes);
    let token_type = EthCoinType::Erc20 {
        platform: "ETH".to_owned(),
        token_addr: Address::from_slice(&[0xab; 20]),
    };
    let (_token_ctx, token) = coin_over(token_type, &nodes);
    assert_eq!(platform.nonce_chain(), token.nonce_chain());
    let addr = platform.my_address;
    assert_eq!(token.my_address, addr);

    // The token's send runs in the platform's node: the same context.
    let asked = asked_while_the_first_is_held(&nodes, sending(&ctx, &platform), sending(&ctx, &token));
    assert_eq!(asked, [vec![addr], vec![addr], vec![addr, addr]]);
    let asked = asked_while_the_first_is_held(&nodes, sending(&ctx, &token), sending(&ctx, &platform));
    assert_eq!(asked[1].len(), asked[0].len());
    assert_eq!(asked[2].len(), asked[0].len() + 1);
}

#[test]
fn t35_45_a_send_and_a_site_that_builds_wait_for_each_other() {
    mock_withdraw_balance();
    let sites: [(Site, fn(&MmArc, &EthCoin) -> Side); 3] = [
        (Site::Withdraw, withdrawing),
        (Site::NftWithdraw, withdrawing_nft),
        (Site::Signer, |_, coin| signing(coin)),
    ];
    for (site, building) in sites {
        let nodes = Nodes::new(vec![hanging("http://n1.test")]);
        let (ctx, coin) = eth_over(&nodes);
        let addr = coin.my_address;

        // The send holds the lock: the site asks no node before the send is dropped.
        let asked = asked_while_the_first_is_held(&nodes, sending(&ctx, &coin), building(&ctx, &coin));
        assert_eq!((site, asked), (site, [vec![addr], vec![addr], vec![addr, addr]]));

        // The site holds the lock: the send asks no node before the site is dropped.
        let nodes = Nodes::new(vec![hanging("http://n1.test")]);
        let (ctx, coin) = eth_over(&nodes);
        let asked = asked_while_the_first_is_held(&nodes, building(&ctx, &coin), sending(&ctx, &coin));
        assert_eq!((site, asked), (site, [vec![addr], vec![addr], vec![addr, addr]]));
    }
}

#[test]
fn t35_45_the_locks_are_one_per_chain_and_address() {
    let locks = Arc::new(NonceLocks::default());
    let (chain, other_chain) = (NonceChain::Id(1), NonceChain::Id(137));
    let (addr, other_addr) = (Address::from_slice(&[1; 20]), Address::from_slice(&[2; 20]));
    // Whether the lock of a chain and an address is free: taken at once, and released again.
    let free = |chain: &NonceChain, addr: Address| {
        let (locks, chain) = (locks.clone(), chain.clone());
        let mut taking: Side = Box::pin(async move {
            let _ = locks.lock(&chain, addr, |_, _| Ok::<f64, ()>(0.5)).await;
        });
        polled_to_its_end(&mut taking)
    };
    assert!(free(&chain, addr), "a lock that nobody holds is not free");

    let held = block_on(locks.lock(&chain, addr, |_, _| Ok::<f64, ()>(0.5)));
    assert!(held.is_ok(), "the lock was not taken");
    assert!(!free(&chain, addr), "a held lock was taken a second time");
    assert!(free(&chain, other_addr), "another address of the chain waits");
    assert!(free(&other_chain, addr), "the address on another chain waits");
    drop(held);
    assert!(free(&chain, addr), "a released lock is not free");

    // The tick that ends the wait ends it with its error, and the lock stays with its holder.
    let held = block_on(locks.lock(&chain, addr, |_, _| Ok::<f64, ()>(0.5)));
    let stopped = block_on(locks.lock(&chain, addr, |_, _| Err::<f64, &str>("stopping")));
    assert!(matches!(stopped, Err("stopping")), "the tick did not end the wait");
    assert!(!free(&chain, addr), "the lock left its holder");
    drop(held);
}

// ─── T35.46: the bound of the wait after an accepted send ───────────────────

#[test]
fn t35_46_the_wait_ends_at_its_bound_and_the_next_send_waits_on_the_stale_round() {
    let capturing = install_log_capture();
    // The nodes report 7 to the first send and to its 31 polls, and to the first round of the second send; then 8,
    // and 9 to the poll of the second send.
    let script = [vec![7; 33], vec![8, 9]].concat();
    let nodes = Nodes::new(vec![node("http://n1.test", &script), node("http://n2.test", &script)]);
    let (ctx, coin) = eth_over(&nodes);
    let (coins_ctx, clock) = stepped(&ctx);
    let before = (lines_with(WAIT_BOUND).len(), lines_with(STALE).len());

    // A wait without its bound would ask on: the nodes allow step 1 and the polls at 0 to 30 s, and no more.
    nodes.nonce_request_cap.store(32, AtomicOrdering::SeqCst);
    let signed = send(&ctx, &coin).unwrap();
    assert_eq!(signed.nonce, U256::from(7));
    assert_eq!(
        clock.pauses(),
        30,
        "a poll every second up to 30 s after the acceptance"
    );
    assert_eq!(coins_ctx.evm_accepted_nonces.now(), 30.);
    assert_eq!(nodes.nonce_requests(), 32);
    assert_eq!(recorded(&coins_ctx, &coin), Some(7.into()));
    if capturing {
        assert_eq!(lines_with(WAIT_BOUND).split_off(before.0), vec![format!(
            "WARN [ETH] no node reports a pending nonce above 7 for addr {:?} 30 s after transaction {:#x} was \
             accepted; going on",
            coin.my_address,
            signed.tx_hash()
        )]);
        assert!(
            lines_with(STALE).split_off(before.1).is_empty(),
            "the first send waited on a stale round"
        );
    }

    // The next send: its first round is stale against the record of 7, the second one gives 8.
    nodes.nonce_request_cap.store(35, AtomicOrdering::SeqCst);
    nodes.take_sent();
    let signed = send(&ctx, &coin).unwrap();
    assert_eq!(signed.nonce, U256::from(8));
    assert_eq!(clock.pauses(), 31, "one pause on the stale round");
    assert_eq!(nodes.nonce_requests(), 35);
    assert_eq!(recorded(&coins_ctx, &coin), Some(8.into()));
    if capturing {
        assert_eq!(lines_with(STALE).split_off(before.1), vec![stale_line(
            7,
            coin.my_address,
            7
        )]);
        assert_eq!(
            lines_with(WAIT_BOUND).split_off(before.0).len(),
            1,
            "a second line of the bound"
        );
    }
}

#[test]
fn t35_46_a_poll_whose_read_failed_is_followed_by_a_pause_of_one_second() {
    let nodes = Nodes::new(vec![node("http://n1.test", &[7])]);
    let (ctx, coin) = eth_over(&nodes);
    let (coins_ctx, clock) = stepped(&ctx);
    // The polls of step 3 read through `get_addr_nonce`: the first read fails, the second one gives 8.
    let polls = Arc::new(AtomicUsize::new(0));
    let counted = polls.clone();
    get_addr_nonce.mock_safe(move |_, _| {
        let answer = match counted.fetch_add(1, AtomicOrdering::SeqCst) {
            0 => Err("no node answered".to_owned()),
            _ => Ok(U256::from(8)),
        };
        MockResult::Return(Box::new(futures01::future::result(answer)))
    });

    let signed = send(&ctx, &coin).unwrap();
    assert_eq!(signed.nonce, U256::from(7));
    assert_eq!(polls.load(AtomicOrdering::SeqCst), 2);
    assert_eq!(clock.pauses(), 1, "one pause between the failed read and the next poll");
    assert_eq!(coins_ctx.evm_accepted_nonces.now(), 1.);
    assert_eq!(
        nodes.nonce_requests(),
        1,
        "step 1 only: the polls are played by the mock"
    );
}

#[test]
fn t35_46_a_stopping_node_ends_the_wait() {
    let capturing = install_log_capture();
    let nodes = Nodes::new(vec![node("http://n1.test", &[7])]);
    let (ctx, coin) = eth_over(&nodes);
    let (coins_ctx, clock) = stepped(&ctx);
    let before = lines_with(WAIT_BOUND).len();
    // The node stops while the first poll is under way; the poll reports no higher nonce.
    let polls = Arc::new(AtomicUsize::new(0));
    let (counted, stopping) = (polls.clone(), ctx.clone());
    get_addr_nonce.mock_safe(move |_, _| {
        counted.fetch_add(1, AtomicOrdering::SeqCst);
        stopping.stop().unwrap();
        MockResult::Return(Box::new(futures01::future::ok(U256::from(7))))
    });

    let signed = send(&ctx, &coin).unwrap();
    assert_eq!(signed.nonce, U256::from(7));
    assert_eq!(
        polls.load(AtomicOrdering::SeqCst),
        1,
        "a poll after the node began to stop"
    );
    assert_eq!(clock.pauses(), 0);
    assert_eq!(recorded(&coins_ctx, &coin), Some(7.into()));
    if capturing {
        assert!(
            lines_with(WAIT_BOUND).split_off(before).is_empty(),
            "the line of the bound was written"
        );
    }
}
