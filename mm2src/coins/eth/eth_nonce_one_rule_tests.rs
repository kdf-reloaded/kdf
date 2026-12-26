//! CRD ch.35, status note of 2026-12-14 after T35.41, one rule for every nonce read: T35.43 to T35.47. Nodes are
//! stubs and the waits run on a stepped clock; nothing here touches a network. The real waits are the limit of
//! [`SHORT_LIMIT_S`] against nodes that never answer, where the other branch cannot complete, and the rounds of a
//! step 1 that no node of the read answers, in the two sends of a coin whose trusted node is silent. Nothing is
//! asserted on a time of either.

use super::eth_stale_nonce::*;
use super::eth_stale_nonce_tests::tx_count;
use super::eth_tests::{eth_coin_for_test_with_providers, eth_hd_coin_for_test_with_providers};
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

/// The nodes on hold and the left-out ones in the read, the broadcast and the look.
#[path = "eth_nonce_hold_tests.rs"]
mod holds;
/// The taker fee that is saved before its broadcast, over the stub nodes of this module.
mod saved_fee;
/// The nonce guard of a second broadcast, over the stub nodes of this module.
mod second_broadcast;

const DIRECT_BOUND_S: f64 = 30.;
const TX_HASH: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";
const RECIPIENT: &str = "7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94";

/// The limit given to a making of step 1 whose nodes never answer.
const SHORT_LIMIT_S: f64 = 0.05;

/// How often a future is polled where a test looks at how far it got without waiting for it.
const POLLS: usize = 4;

const LEFT_OUT: &str = "; it is left out of this read";
/// The end of the first line of a stale round with an answer at or below the record.
const STALE: &str = " of the last accepted transaction; asking again";
/// The end of the first line of a stale round in which no answer is at or below the record.
const STALE_AHEAD: &str = ", and no two hosts report one same value; asking again";
/// The start of both lines of the bound of a stale round: the one of a record that is deleted and the one of a
/// recorded transaction that a node returns.
const STALE_BOUND: &str = "] the nodes still report ";
const WAIT_BOUND: &str = "] no node reports a pending nonce above ";

/// What every stub node received: the host and the nonce of each `eth_sendRawTransaction`.
type Sent = Arc<Mutex<Vec<(String, u64)>>>;

/// One answer of a stub node to the pending-nonce request.
#[derive(Clone, Copy)]
enum Ans {
    N(u64),
    Hang,
    /// The request fails.
    Fail,
}

/// What a stub node answers when it is asked for a transaction (`eth_getTransactionByHash`).
#[derive(Clone, Copy)]
enum Shows {
    /// The node answers that it does not have the transaction.
    Nothing,
    /// The node returns the transaction without a block, when the nodes know it.
    Pending,
    /// The node returns the transaction with a block, when the nodes know it.
    Mined,
    /// The request fails.
    Fails,
}

/// What the failover provider of a coin shows when it is asked what became of a transaction the nodes know.
#[derive(Clone, Copy)]
enum Fate {
    /// It does not return the transaction, and the transaction count of the signer is this one.
    NotReturned(u64),
    /// It returns the transaction and has no receipt of it.
    Waits,
    /// It returns the transaction and a receipt of a success (`true`) or of a failure.
    Mined(bool),
    /// Every request fails.
    Fails,
}

/// The `eth_getTransactionByHash` result of the legacy transaction `tx`: in the block `block`, or without a block.
fn node_tx(tx: &SignedEthTx, block: Option<u64>) -> Json {
    let to = match &tx.action {
        Action::Call(addr) => Json::String(format!("{addr:#x}")),
        Action::Create => Json::Null,
    };
    let in_block = |text: String| block.map_or(Json::Null, |_| Json::String(text));
    serde_json::json!({
        "type": "0x0",
        "hash": format!("{:#x}", tx.tx_hash()),
        "nonce": format!("{:#x}", tx.nonce),
        "blockHash": in_block(format!("0x{}", "22".repeat(32))),
        "blockNumber": block.map_or(Json::Null, |block| Json::String(format!("{block:#x}"))),
        "transactionIndex": in_block("0x0".to_owned()),
        "from": format!("{:#x}", tx.sender()),
        "to": to,
        "value": format!("{:#x}", tx.value),
        "gas": format!("{:#x}", tx.gas),
        "gasPrice": format!("{:#x}", tx.gas_price().expect("a legacy transaction")),
        "input": format!("0x{}", hex::encode(&tx.data)),
        "v": format!("{:#x}", tx.v),
        "r": format!("{:#x}", tx.r),
        "s": format!("{:#x}", tx.s),
    })
}

/// The `eth_getTransactionReceipt` result of the legacy transaction `tx`, mined in the block 90.
fn node_receipt(tx: &SignedEthTx, succeeded: bool) -> Json {
    serde_json::json!({
        "type": "0x0",
        "status": if succeeded { "0x1" } else { "0x0" },
        "cumulativeGasUsed": "0x5208",
        "logs": [],
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "transactionHash": format!("{:#x}", tx.tx_hash()),
        "transactionIndex": "0x0",
        "blockHash": format!("0x{}", "22".repeat(32)),
        "blockNumber": "0x5a",
        "gasUsed": "0x5208",
        "effectiveGasPrice": "0x3b9aca00",
        "from": format!("{:#x}", tx.sender()),
        "to": format!("{:#x}", tx.sender()),
        "contractAddress": Json::Null,
    })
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

/// A node whose pending-nonce request fails every time: a node that is silent in every round.
fn silent(url: &'static str) -> Spec {
    Spec {
        url,
        names_host: true,
        script: vec![Ans::Fail],
    }
}

/// Stub nodes of the coin `ETH`, each a node of the coin's list at its position. A broadcast is accepted while
/// `accepting` is set and refused otherwise; the raw submission through the coin's failover provider is accepted
/// while `raw_accepting` is set.
struct Nodes {
    instances: Vec<Web3Instance>,
    sent: Sent,
    accepting: Arc<AtomicBool>,
    /// Set: a node that does not accept a broadcast answers an internal error instead of a refusal.
    internal_errors: Arc<AtomicBool>,
    raw_accepting: Arc<AtomicBool>,
    /// What the failover provider shows of a transaction; a test that does not set it has no such read.
    fate: Arc<Mutex<Option<Fate>>>,
    /// The raw transactions the failover provider received.
    submitted: Arc<Mutex<Vec<Vec<u8>>>>,
    nonce_requests: Vec<Arc<AtomicUsize>>,
    /// The address of every pending-nonce request, in the order the nodes received them.
    asked: Arc<Mutex<Vec<Address>>>,
    /// How many pending-nonce requests one node may receive.
    nonce_request_cap: Arc<AtomicUsize>,
    /// What each node answers when it is asked for a transaction, in the order of the nodes; every node starts
    /// with [`Shows::Nothing`].
    shows: Arc<Mutex<Vec<Shows>>>,
    /// The transactions the nodes know: those a node or the failover provider accepted, and those a test gave
    /// them.
    known: Arc<Mutex<HashMap<H256, SignedEthTx>>>,
    /// The host and the hash of every request for a transaction.
    tx_asked: Arc<Mutex<Vec<(String, H256)>>>,
}

impl Nodes {
    fn new(specs: Vec<Spec>) -> Nodes {
        let sent: Sent = Arc::default();
        let accepting = Arc::new(AtomicBool::new(true));
        let internal_errors = Arc::new(AtomicBool::new(false));
        let asked: Arc<Mutex<Vec<Address>>> = Arc::default();
        let nonce_request_cap = Arc::new(AtomicUsize::new(usize::MAX));
        let shows = Arc::new(Mutex::new(vec![Shows::Nothing; specs.len()]));
        let known: Arc<Mutex<HashMap<H256, SignedEthTx>>> = Arc::default();
        let tx_asked: Arc<Mutex<Vec<(String, H256)>>> = Arc::default();
        let urls = specs.iter().map(|spec| spec.url.to_owned()).collect();
        let listed = crate::node_url::listed_nodes("ETH", urls);
        let mut instances = Vec::new();
        let mut nonce_requests = Vec::new();
        for (place, (spec, listed)) in specs.into_iter().zip(listed).enumerate() {
            let requests = Arc::new(AtomicUsize::new(0));
            let (sent, accepting, count) = (sent.clone(), accepting.clone(), requests.clone());
            let (asked, cap, script) = (asked.clone(), nonce_request_cap.clone(), spec.script);
            let (shows, known, tx_asked) = (shows.clone(), known.clone(), tx_asked.clone());
            let internal_errors = internal_errors.clone();
            let handler = move |call: &Call| match call.method.as_str() {
                "eth_getTransactionByHash" => {
                    let hash = call.request["params"][0].as_str().unwrap().trim_start_matches("0x");
                    let hash = H256::from_str(hash).unwrap();
                    tx_asked.lock().unwrap().push((call.host.clone(), hash));
                    let known = known.lock().unwrap().get(&hash).cloned();
                    let shows = shows.lock().unwrap()[place];
                    match (shows, known) {
                        (Shows::Fails, _) => Reply::Fail("HTTP 502 Bad Gateway".to_owned()),
                        (Shows::Pending, Some(tx)) => {
                            Reply::Body(result_body(&call.request, &node_tx(&tx, None).to_string()))
                        },
                        (Shows::Mined, Some(tx)) => {
                            Reply::Body(result_body(&call.request, &node_tx(&tx, Some(90)).to_string()))
                        },
                        (Shows::Nothing, _) | (_, None) => Reply::Body(result_body(&call.request, "null")),
                    }
                },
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
                        Ans::Fail => Reply::Fail("HTTP 502 Bad Gateway".to_owned()),
                    }
                },
                "eth_sendRawTransaction" => {
                    let raw =
                        hex::decode(call.request["params"][0].as_str().unwrap().trim_start_matches("0x")).unwrap();
                    let tx = signed_eth_tx_from_bytes(&raw).unwrap();
                    sent.lock().unwrap().push((call.host.clone(), tx.nonce.as_u64()));
                    if accepting.load(AtomicOrdering::SeqCst) {
                        known.lock().unwrap().insert(tx.tx_hash(), tx);
                        Reply::Body(result_body(&call.request, &format!(r#""{TX_HASH}""#)))
                    } else if internal_errors.load(AtomicOrdering::SeqCst) {
                        Reply::Body(error_body(&call.request, -32603, "internal error"))
                    } else {
                        Reply::Body(error_body(&call.request, -32000, "nonce too low"))
                    }
                },
                // The tip a read of a kept transaction is made at; a node that is silent has none.
                "eth_getBlockByNumber" => match script[0] {
                    Ans::N(_) => {
                        let tip = super::eth_swap_evidence_tests::rpc_block(100, now_ms() / 1000);
                        Reply::Body(result_body(&call.request, &tip.to_string()))
                    },
                    Ans::Hang => Reply::Hang,
                    Ans::Fail => Reply::Fail("HTTP 502 Bad Gateway".to_owned()),
                },
                _ => panic!("the stub node does not serve this method"),
            };
            let (transport, _sender) = stub_transport_of_nodes(vec![listed], DIRECT_BOUND_S, vec![], handler);
            let url = if spec.names_host {
                spec.url.to_owned()
            } else {
                String::new()
            };
            instances.push((url, provider_from_transport(transport)));
            nonce_requests.push(requests);
        }
        Nodes {
            instances: Web3Instance::list_for_test(instances),
            sent,
            accepting,
            internal_errors,
            raw_accepting: Arc::new(AtomicBool::new(true)),
            fate: Arc::default(),
            submitted: Arc::default(),
            nonce_requests,
            asked,
            nonce_request_cap,
            shows,
            known,
            tx_asked,
        }
    }

    /// The broadcasts so far, sorted by host, and forgets them.
    fn take_sent(&self) -> Vec<(String, u64)> {
        let mut sent = std::mem::take(&mut *self.sent.lock().unwrap());
        sent.sort();
        sent
    }

    /// Sets what each node answers when it is asked for a transaction, in the order of the nodes.
    fn show(&self, shows: &[Shows]) {
        assert_eq!(shows.len(), self.instances.len(), "one answer per node");
        *self.shows.lock().unwrap() = shows.to_vec();
    }

    /// The requests for a transaction so far, sorted by host, and forgets them.
    fn take_tx_asked(&self) -> Vec<(String, H256)> {
        let mut asked = std::mem::take(&mut *self.tx_asked.lock().unwrap());
        asked.sort();
        asked
    }

    /// How many pending-nonce requests the first node received.
    fn nonce_requests(&self) -> usize { self.nonce_requests[0].load(AtomicOrdering::SeqCst) }

    /// How many pending-nonce requests the nodes received.
    fn asked(&self) -> Vec<Address> { self.asked.lock().unwrap().clone() }
}

/// The failover provider of a coin over `nodes`: it answers the gas price and the fee history, takes the raw
/// submission, and answers what became of a transaction when a test sets a [`Fate`].
fn main_provider(nodes: &Nodes) -> crate::eth::alloy_compat::KdfProvider {
    let (submitted, raw_accepting) = (nodes.submitted.clone(), nodes.raw_accepting.clone());
    let (known, fate) = (nodes.known.clone(), nodes.fate.clone());
    let (main, _main_sender) = stub_provider(&["http://main.test"], 10., move |call| match call.method.as_str() {
        method @ ("eth_getTransactionByHash" | "eth_getTransactionReceipt" | "eth_getTransactionCount") => {
            let fate = fate.lock().unwrap().expect("the test set no fate of a transaction");
            let asked_for = || {
                let hash = call.request["params"][0].as_str().unwrap().trim_start_matches("0x");
                let tx = known.lock().unwrap().get(&H256::from_str(hash).unwrap()).cloned();
                tx.expect("the failover provider was asked for a transaction the test did not give")
            };
            let result = match (method, fate) {
                (_, Fate::Fails) => return Reply::Fail("HTTP 502 Bad Gateway".to_owned()),
                ("eth_getTransactionByHash", Fate::NotReturned(_)) => "null".to_owned(),
                ("eth_getTransactionByHash", Fate::Waits) => node_tx(&asked_for(), None).to_string(),
                ("eth_getTransactionByHash", Fate::Mined(_)) => node_tx(&asked_for(), Some(90)).to_string(),
                ("eth_getTransactionReceipt", Fate::Waits) => "null".to_owned(),
                ("eth_getTransactionReceipt", Fate::Mined(succeeded)) => {
                    node_receipt(&asked_for(), succeeded).to_string()
                },
                ("eth_getTransactionCount", Fate::NotReturned(count)) => format!(r#""{count:#x}""#),
                _ => panic!("the fate of the transaction has no such request"),
            };
            Reply::Body(result_body(&call.request, &result))
        },
        "eth_gasPrice" => Reply::Body(result_body(&call.request, r#""0x3b9aca00""#)),
        "eth_feeHistory" => Reply::Body(result_body(
            &call.request,
            r#"{"oldestBlock":"0x1","baseFeePerGas":["0x3b9aca00","0x3b9aca00"],"gasUsedRatio":[0.5],"reward":[[]]}"#,
        )),
        "eth_sendRawTransaction" => {
            let raw = hex::decode(call.request["params"][0].as_str().unwrap().trim_start_matches("0x")).unwrap();
            let tx = signed_eth_tx_from_bytes(&raw);
            submitted.lock().unwrap().push(raw);
            if raw_accepting.load(AtomicOrdering::SeqCst) {
                // The nodes know a transaction that the submission accepted.
                if let Ok(tx) = tx {
                    known.lock().unwrap().insert(tx.tx_hash(), tx);
                }
                Reply::Body(result_body(&call.request, &format!(r#""{TX_HASH}""#)))
            } else {
                Reply::Body(error_body(&call.request, -32000, "nonce too low"))
            }
        },
        _ => panic!("the main provider does not serve this method"),
    });
    main
}

/// A coin of `coin_type` over `nodes`, with the failover provider of [`main_provider`].
fn coin_over(coin_type: EthCoinType, nodes: &Nodes) -> (MmArc, EthCoin) {
    eth_coin_for_test_with_providers(
        coin_type,
        main_provider(nodes),
        nodes.instances.clone(),
        None,
        mm2_net_config::SUPPORTED_NETIDS[0],
        18,
    )
}

fn eth_over(nodes: &Nodes) -> (MmArc, EthCoin) { coin_over(EthCoinType::Eth, nodes) }

/// The coin with `policy` as its policy for swap evidence, as an activation fixes it, before the coin is shared.
fn with_policy(mut coin: EthCoin, policy: crate::SwapEvidencePolicy) -> EthCoin {
    Arc::get_mut(&mut coin.0)
        .expect("the coin is not shared yet")
        .swap_evidence = policy;
    coin
}

/// The policy of a coin whose request names `node` as its trusted node (`swap_evidence_node`).
fn trusting(node: &str) -> crate::SwapEvidencePolicy { crate::SwapEvidencePolicy::Trusted { node: node.to_owned() } }

/// The policy of a coin whose list names the nodes `urls` of one host, as an activation fixes it with the
/// single-host switch `allow`: a trusted node with the switch on, and "too few nodes" with it off.
fn single_host_policy(urls: &[&str], allow: bool) -> crate::SwapEvidencePolicy {
    let configured: Vec<String> = urls.iter().map(|url| (*url).to_owned()).collect();
    let strict = crate::swap_evidence::swap_evidence_policy_from("ETH", None, &configured).unwrap();
    crate::swap_evidence::relax_single_host(strict, None, &configured, allow).0
}

/// The coin `ETH` of an HD wallet over `nodes`, with the failover provider of [`main_provider`], and another address
/// of the wallet than the coin's own: address 1 of account 0, which [`withdraw_request_from_another_address`] names.
fn hd_eth_over(nodes: &Nodes) -> (MmArc, EthCoin, Address) {
    eth_hd_coin_for_test_with_providers(EthCoinType::Eth, main_provider(nodes), nodes.instances.clone())
}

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

/// The record of `addr` on the chain of `coin`.
fn recorded_of(coins_ctx: &CoinsContext, coin: &EthCoin, addr: Address) -> Option<U256> {
    coins_ctx.evm_accepted_nonces.recorded(&coin.nonce_chain(), addr)
}

/// Records `count` for the coin's own address as the nonce of a transaction that no node knows.
fn record(coins_ctx: &CoinsContext, coin: &EthCoin, count: U256) {
    let (chain, addr) = (coin.nonce_chain(), coin.my_address);
    let records = &coins_ctx.evm_accepted_nonces;
    records.record(&chain, addr, count, H256::from_low_u64_be(count.as_u64()));
}

/// Records a transaction of nonce `count` that the coin's own address signed and that the nodes know. Its hash.
fn record_known_tx(nodes: &Nodes, coins_ctx: &CoinsContext, coin: &EthCoin, count: U256) -> H256 {
    let tx = signed_tx_of(&own_key(coin), count);
    let hash = tx.tx_hash();
    nodes.known.lock().unwrap().insert(hash, tx);
    let (chain, addr) = (coin.nonce_chain(), coin.my_address);
    coins_ctx.evm_accepted_nonces.record(&chain, addr, count, hash);
    hash
}

/// The recorded transaction of the coin's own address: its nonce and its hash.
fn recorded_tx(coins_ctx: &CoinsContext, coin: &EthCoin) -> Option<(U256, H256)> {
    let recorded = coins_ctx
        .evm_accepted_nonces
        .recorded_tx(&coin.nonce_chain(), coin.my_address);
    recorded.map(|accepted| (accepted.nonce, accepted.hash))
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

/// The first line of a stale round in which no answer is at or below the count `recorded`; `reported` is its highest
/// answer.
fn stale_ahead_line(reported: u64, addr: Address, recorded: u64) -> String {
    format!(
        "WARN [ETH] the nodes report pending nonce {reported} for addr {addr:?}, more than one above nonce \
         {recorded} of the last accepted transaction, and no two hosts report one same value; asking again"
    )
}

/// The error text of a read that ends at the bound of such a round while a node returns the recorded transaction.
fn ahead_bound_text(reported: u64, addr: Address, recorded: u64) -> String {
    format!(
        "[ETH] the nodes still report pending nonce {reported} for addr {addr:?} after 30 s, more than one above \
         nonce {recorded} of the last accepted transaction, and no two hosts report one same value; no nonce is taken"
    )
}

/// The warn line of a node that is left out of a read which goes on with the count `next`, the one after the
/// recorded transaction that a node returned. The node is named as in [`left_out_line`].
fn left_out_after_recorded_line(
    node: &str,
    position: usize,
    nodes: usize,
    reported: u64,
    addr: Address,
    next: u64,
) -> String {
    format!(
        "WARN [ETH] {node} (node {position} of {nodes}) reports pending nonce {reported} for addr {addr:?}, above \
         nonce {next}, the nonce after the last accepted transaction; it is left out of this read"
    )
}

fn stale_bound_line(reported: u64, addr: Address) -> String {
    format!("WARN [ETH] the nodes still report pending nonce {reported} for addr {addr:?} after 30 s; going on with it")
}

/// The warn line of a read that goes on with the count `next` at the bound of a stale round: the nodes still report
/// `reported`, and a node returns the recorded transaction `hash` of the count `recorded`.
fn returned_line(reported: u64, addr: Address, hash: H256, recorded: u64, next: u64) -> String {
    format!(
        "WARN [ETH] the nodes still report pending nonce {reported} for addr {addr:?} after 30 s, and a node returns \
         transaction {hash:#x} of nonce {recorded}; going on with nonce {next}"
    )
}

/// The error text of a read in which too few nodes answered the request for the recorded transaction `hash`.
fn too_few_answers_text(hash: H256, addr: Address) -> String {
    format!(
        "[ETH] too few nodes answered the request for transaction {hash:#x}, the last accepted transaction of addr \
         {addr:?}; no nonce is taken"
    )
}

/// The error text of a read over trusted entries of which none answered step 1.
fn no_trusted_answer_text(addr: Address) -> String {
    format!("[ETH] no trusted node answered the nonce request for addr {addr:?}; no nonce is taken")
}

/// Whether `result` is an error whose text holds `text`.
fn ends_with_error<T>(result: &Result<T, TransactionErr>, text: &str) -> bool {
    matches!(result, Err(TransactionErr::Plain(error)) if error.contains(text))
}

/// How many pending-nonce requests each node of `nodes` received, in the order of the nodes.
fn nonce_requests_of(nodes: &Nodes) -> Vec<usize> {
    let requests = nodes.nonce_requests.iter();
    requests.map(|count| count.load(AtomicOrdering::SeqCst)).collect()
}

// ─── T35.43: the agreed nonce ───────────────────────────────────────────────

/// The host a row gives a node: an empty one is a node without a host.
fn host_of(host: &str) -> Option<String> { (!host.is_empty()).then(|| host.to_owned()) }

/// The answers of one round: the host of each node and its answer.
fn round(answers: &[(&str, u64)]) -> Vec<RoundAnswer> {
    let answer = |(host, nonce): &(&str, u64)| RoundAnswer {
        host: host_of(host),
        nonce: tx_count(*nonce),
    };
    answers.iter().map(answer).collect()
}

/// What each node of a list answered about the recorded transaction: the host of the node and its answer.
fn tx_round(answers: &[(&str, RecordedTxAnswer)]) -> Vec<NodeTxAnswer> {
    let answer = |(host, answer): &(&str, RecordedTxAnswer)| NodeTxAnswer {
        host: host_of(host),
        answer: *answer,
    };
    answers.iter().map(answer).collect()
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
            "record 5: 6, 5 and 5 give 6 at once",
            round(&[("a", 6), ("b", 5), ("c", 5)]),
            record_5,
            agreed(6, &[0], &[], 1),
        ),
        (
            "record 5: 5, 5 and 9 are a stale round",
            round(&[("a", 5), ("b", 5), ("c", 9)]),
            record_5,
            Some(NonceDecision::Stale {
                highest: 5.into(),
                recorded: 5.into(),
            }),
        ),
        (
            "record 5: 6, 6 and 9",
            round(&[("a", 6), ("b", 6), ("c", 9)]),
            record_5,
            agreed(6, &[0, 1], &[2], 2),
        ),
        (
            // Two hosts are above the record, and neither answer counts: no two hosts report one same value.
            "record 5: 5, 7 and 9 of three hosts are a stale round",
            round(&[("a", 5), ("b", 7), ("c", 9)]),
            record_5,
            Some(NonceDecision::Stale {
                highest: tx_count(5),
                recorded: tx_count(5),
            }),
        ),
        (
            // The usual shape right after a send: one host shows the next nonce, one is far ahead, one lags.
            "record 5: 6, 9 and 5 of three hosts give 6, and the node of 9 is left out",
            round(&[("a", 6), ("b", 9), ("c", 5)]),
            record_5,
            agreed(6, &[0], &[1], 1),
        ),
        (
            "record 5: 6 and 7 of two hosts give 6, and the node of 7 is left out",
            round(&[("a", 6), ("b", 7)]),
            record_5,
            agreed(6, &[0], &[1], 1),
        ),
        (
            "record 5: 9 and 9 of two hosts",
            round(&[("a", 9), ("b", 9), ("c", 5)]),
            record_5,
            agreed(9, &[0, 1], &[], 2),
        ),
        (
            "record 5: 9 and 9 of two hosts alone",
            round(&[("a", 9), ("b", 9)]),
            record_5,
            agreed(9, &[0, 1], &[], 2),
        ),
        (
            "record 5: 9 and 9 from two nodes of one host are a stale round",
            round(&[("a", 9), ("a", 9)]),
            record_5,
            Some(NonceDecision::StaleAhead {
                highest: tx_count(9),
                recorded: tx_count(5),
            }),
        ),
        (
            "record 5: 7 and 9 of two hosts are a stale round with no answer at or below the record",
            round(&[("a", 7), ("b", 9)]),
            record_5,
            Some(NonceDecision::StaleAhead {
                highest: tx_count(9),
                recorded: tx_count(5),
            }),
        ),
        (
            "record 5: 9 from the one host that answers is a stale round with no answer at or below the record",
            round(&[("a", 9)]),
            record_5,
            Some(NonceDecision::StaleAhead {
                highest: tx_count(9),
                recorded: tx_count(5),
            }),
        ),
        (
            "record 5: two nodes of one host with 7 and 9 are such a round, named by its highest answer",
            round(&[("a", 7), ("a", 9)]),
            record_5,
            Some(NonceDecision::StaleAhead {
                highest: 9.into(),
                recorded: 5.into(),
            }),
        ),
        (
            "record 5: a node without a host and one host with 8 and 9 are such a round",
            round(&[("", 8), ("a", 9)]),
            record_5,
            Some(NonceDecision::StaleAhead {
                highest: 9.into(),
                recorded: 5.into(),
            }),
        ),
        (
            "record 5: two nodes of one host with 6 and 9, another host with 5",
            round(&[("a", 6), ("a", 9), ("b", 5)]),
            record_5,
            agreed(6, &[0], &[1], 1),
        ),
        (
            "record 5: two nodes of one host with 7 and 9, another host with 5",
            round(&[("a", 7), ("a", 9), ("b", 5)]),
            record_5,
            Some(NonceDecision::Stale {
                highest: 5.into(),
                recorded: 5.into(),
            }),
        ),
        (
            "record 5: nodes without a host above the record are of no host",
            round(&[("", 6), ("", 9), ("a", 5)]),
            record_5,
            agreed(6, &[0], &[1], 0),
        ),
        (
            "record 5: a node without a host does not make a second host above the record",
            round(&[("", 9), ("a", 9), ("b", 5)]),
            record_5,
            Some(NonceDecision::Stale {
                highest: 5.into(),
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
        assert_eq!(
            (name, decide_nonce(&answers, Counting::Hosts, record)),
            (name, decision)
        );
    }
}

#[test]
fn t35_43_the_rows_of_the_rule_among_trusted_entries() {
    let no_record = None;
    let record_5 = Some(tx_count(5));
    let stale = |highest: u64| {
        Some(NonceDecision::Stale {
            highest: tx_count(highest),
            recorded: tx_count(5),
        })
    };
    let stale_ahead = |highest: u64| {
        Some(NonceDecision::StaleAhead {
            highest: tx_count(highest),
            recorded: tx_count(5),
        })
    };
    // Each row: its name, the answers of a round of trusted entries, the record, and the decision. Two entries of
    // one host are two voices; the number of hosts is counted for the line of a node that is left out only.
    let rows = [
        (
            "record 5: the 9 of the one entry counts alone",
            round(&[("a", 9)]),
            record_5,
            agreed(9, &[0], &[], 1),
        ),
        (
            "record 5: the 5 of the one entry does not count, as no answer at or below the record does",
            round(&[("a", 5)]),
            record_5,
            stale(5),
        ),
        (
            "record 5: the 4 of the one entry is a stale round",
            round(&[("a", 4)]),
            record_5,
            stale(4),
        ),
        (
            "record 5: 9 and 9 of two entries of one host",
            round(&[("a", 9), ("a", 9)]),
            record_5,
            agreed(9, &[0, 1], &[], 1),
        ),
        (
            "record 5: 6 and 9 give 6, and the entry of 9 is left out",
            round(&[("a", 6), ("a", 9)]),
            record_5,
            agreed(6, &[0], &[1], 1),
        ),
        (
            "record 5: 7 and 9 count for nothing, with no answer at or below the record",
            round(&[("a", 7), ("a", 9)]),
            record_5,
            stale_ahead(9),
        ),
        (
            "record 5: 5 and 9 are a stale round, since the 9 is not the only answer",
            round(&[("a", 5), ("a", 9)]),
            record_5,
            stale(5),
        ),
        (
            "record 5: 5 and 6 give 6",
            round(&[("a", 5), ("a", 6)]),
            record_5,
            agreed(6, &[1], &[], 1),
        ),
        (
            "record 5: 6, 6 and 9 of three entries give 6, and the entry of 9 is left out",
            round(&[("a", 6), ("a", 6), ("a", 9)]),
            record_5,
            agreed(6, &[0, 1], &[2], 1),
        ),
        (
            "record 5: 9, 9 and 6 of three entries give 9",
            round(&[("a", 9), ("a", 9), ("a", 6)]),
            record_5,
            agreed(9, &[0, 1], &[], 1),
        ),
        (
            "record 5: 9 and 9 of two entries of two hosts, as under the own daemon",
            round(&[("a", 9), ("b", 9)]),
            record_5,
            agreed(9, &[0, 1], &[], 2),
        ),
        (
            "record 5: 7 and 9 of two entries of two hosts count for nothing",
            round(&[("a", 7), ("b", 9)]),
            record_5,
            stale_ahead(9),
        ),
        (
            "record 5: 9 and 9 of two entries without a host are two voices",
            round(&[("", 9), ("", 9)]),
            record_5,
            agreed(9, &[0, 1], &[], 0),
        ),
        (
            "without a record 5 and 7 give 7",
            round(&[("a", 5), ("a", 7)]),
            no_record,
            agreed(7, &[1], &[], 1),
        ),
        (
            "without a record 5, 5 and 7 of three entries of one host give 5, and the entry of 7 is left out",
            round(&[("a", 5), ("a", 5), ("a", 7)]),
            no_record,
            agreed(5, &[0, 1], &[2], 1),
        ),
        (
            "without a record the one entry gives its answer",
            round(&[("a", 5)]),
            no_record,
            agreed(5, &[0], &[], 1),
        ),
        ("no answer", round(&[]), no_record, None),
        ("no answer and a record", round(&[]), record_5, None),
    ];
    for (name, answers, record, decision) in rows {
        assert_eq!(
            (name, decide_nonce(&answers, Counting::TrustedEntries, record)),
            (name, decision)
        );
    }

    // The same answers counted by host, as a coin without trusted entries counts them: one host alone is not
    // believed about a nonce more than one above the record, and two nodes of one host are one voice.
    let by_host = [
        (
            "record 5: 9 of the one host",
            round(&[("a", 9)]),
            record_5,
            stale_ahead(9),
        ),
        (
            "record 5: 9 and 9 of two nodes of one host",
            round(&[("a", 9), ("a", 9)]),
            record_5,
            stale_ahead(9),
        ),
        (
            "without a record 5, 5 and 7 of three nodes of one host",
            round(&[("a", 5), ("a", 5), ("a", 7)]),
            no_record,
            agreed(7, &[2], &[], 1),
        ),
    ];
    for (name, answers, record, decision) in by_host {
        assert_eq!(
            (name, decide_nonce(&answers, Counting::Hosts, record)),
            (name, decision)
        );
    }

    // At the bound of a stale round whose transaction is taken as dropped, to a record of 5.
    let at_the_bound_rows = [
        (
            "7 and 9: no answer equals the record, the highest answer",
            round(&[("a", 7), ("a", 9)]),
            at_the_bound(9, &[1], &[], 1),
        ),
        ("5 of the one entry", round(&[("a", 5)]), at_the_bound(5, &[0], &[], 1)),
        (
            "5 and 9: the entry of the recorded nonce, and the entry of 9 is left out",
            round(&[("a", 5), ("a", 9)]),
            at_the_bound(5, &[0], &[1], 1),
        ),
        (
            "3, 3 and 4 of three entries of one host: two entries agree on 3, and the entry of 4 is left out",
            round(&[("a", 3), ("a", 3), ("a", 4)]),
            at_the_bound(3, &[0, 1], &[2], 1),
        ),
    ];
    for (name, answers, decision) in at_the_bound_rows {
        assert_eq!(
            (
                name,
                decide_nonce_at_the_bound(&answers, Counting::TrustedEntries, tx_count(5))
            ),
            (name, decision)
        );
    }
    // Counted by host, three nodes of one host with 3, 3 and 4 give the highest answer.
    assert_eq!(
        decide_nonce_at_the_bound(&round(&[("a", 3), ("a", 3), ("a", 4)]), Counting::Hosts, tx_count(5)),
        at_the_bound(4, &[2], &[], 1)
    );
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
        (
            "5, 5 and 9: the node that reports more than the nonce taken is left out",
            round(&[("a", 5), ("b", 5), ("c", 9)]),
            at_the_bound(5, &[0, 1], &[2], 2),
        ),
        (
            "5 of one host, 9 and 7 of another: every node that reports more is left out",
            round(&[("a", 5), ("b", 9), ("b", 7)]),
            at_the_bound(5, &[0], &[1, 2], 1),
        ),
        (
            "4, 4 and 9: no answer equals the record, the decision over every answer leaves the node of 9 out",
            round(&[("a", 4), ("b", 4), ("c", 9)]),
            at_the_bound(4, &[0, 1], &[2], 2),
        ),
        (
            "a coin of one host that answers 9",
            round(&[("a", 9)]),
            at_the_bound(9, &[0], &[], 1),
        ),
        ("one node", round(&[("a", 4)]), at_the_bound(4, &[0], &[], 1)),
        ("no answer", round(&[]), None),
    ];
    for (name, answers, decision) in rows {
        assert_eq!(
            (name, decide_nonce_at_the_bound(&answers, Counting::Hosts, tx_count(5))),
            (name, decision)
        );
    }
}

fn next(nodes: &[usize], left_out: &[usize]) -> Option<BoundDecision> {
    Some(BoundDecision::Next(NextNonce {
        nonce: tx_count(6),
        nodes: nodes.to_vec(),
        left_out: left_out.to_vec(),
    }))
}

fn dropped(expected: u64, reported_by: &[usize], left_out: &[usize], hosts: usize) -> Option<BoundDecision> {
    at_the_bound(expected, reported_by, left_out, hosts).map(BoundDecision::Dropped)
}

/// The decision of a round with no answer at or below the record whose recorded transaction a node returned: the
/// error that names the highest answer.
fn ahead_of_the_record(highest: u64) -> Option<BoundDecision> {
    Some(BoundDecision::AheadOfTheRecord {
        highest: tx_count(highest),
    })
}

#[test]
fn t35_47_the_rows_of_the_rule_on_the_recorded_transaction_at_the_bound() {
    use RecordedTxAnswer::{NoAnswer, NotHeld, Returned};

    let all_5 = || round(&[("a", 5), ("b", 5), ("c", 5)]);
    let with_9 = || round(&[("a", 5), ("b", 5), ("c", 9)]);
    let too_few = || Some(BoundDecision::TooFewAnswers);
    // Each row: its name, the answers of a round that is stale to a record of 5, the place of the node of each
    // answer in the node list, what each node of the list answered about the recorded transaction, and the decision.
    let rows = [
        (
            "every node returns the transaction",
            all_5(),
            vec![0, 1, 2],
            tx_round(&[("a", Returned), ("b", Returned), ("c", Returned)]),
            next(&[0, 1, 2], &[]),
        ),
        (
            "one node of three returns it",
            all_5(),
            vec![0, 1, 2],
            tx_round(&[("a", NotHeld), ("b", Returned), ("c", NoAnswer)]),
            next(&[1], &[]),
        ),
        (
            "every node answers that it does not have it",
            all_5(),
            vec![0, 1, 2],
            tx_round(&[("a", NotHeld), ("b", NotHeld), ("c", NotHeld)]),
            dropped(5, &[0, 1, 2], &[], 3),
        ),
        (
            "one node of three answers that it does not have it and the others do not answer: too few",
            all_5(),
            vec![0, 1, 2],
            tx_round(&[("a", NoAnswer), ("b", NotHeld), ("c", NoAnswer)]),
            too_few(),
        ),
        (
            "5 and 5 of two hosts, one answers that it does not have it and the other does not answer: too few",
            round(&[("a", 5), ("b", 5)]),
            vec![0, 1],
            tx_round(&[("a", NotHeld), ("b", NoAnswer)]),
            too_few(),
        ),
        (
            "5, 5 and 5 of three hosts, two answer that they do not have it: nodes of two hosts",
            all_5(),
            vec![0, 1, 2],
            tx_round(&[("a", NotHeld), ("b", NotHeld), ("c", NoAnswer)]),
            dropped(5, &[0, 1, 2], &[], 3),
        ),
        (
            "two nodes of one host answer that they do not have it and another host does not answer: too few",
            round(&[("a", 5), ("a", 5), ("b", 5)]),
            vec![0, 1, 2],
            tx_round(&[("a", NotHeld), ("a", NotHeld), ("b", NoAnswer)]),
            too_few(),
        ),
        (
            "two nodes without a host answer that they do not have it and a host does not answer: too few",
            round(&[("", 5), ("", 5), ("b", 5)]),
            vec![0, 1, 2],
            tx_round(&[("", NotHeld), ("", NotHeld), ("b", NoAnswer)]),
            too_few(),
        ),
        (
            "one host of two answers the round and does not have it, the other is silent: every node of the round",
            round(&[("a", 5)]),
            vec![0],
            tx_round(&[("a", NotHeld), ("b", NoAnswer)]),
            dropped(5, &[0], &[], 1),
        ),
        (
            "the node that answered the round does not answer, a node outside the round does not have it: too few",
            round(&[("a", 5)]),
            vec![0],
            tx_round(&[("a", NoAnswer), ("b", NotHeld)]),
            too_few(),
        ),
        (
            "no node answers",
            all_5(),
            vec![0, 1, 2],
            tx_round(&[("a", NoAnswer), ("b", NoAnswer), ("c", NoAnswer)]),
            too_few(),
        ),
        (
            "5, 5 and 9, a node of 5 returns it: the node of 9 is left out",
            with_9(),
            vec![0, 1, 2],
            tx_round(&[("a", Returned), ("b", NotHeld), ("c", NotHeld)]),
            next(&[0], &[2]),
        ),
        (
            "5, 5 and 9, none has it: the node of 9 is left out",
            with_9(),
            vec![0, 1, 2],
            tx_round(&[("a", NotHeld), ("b", NotHeld), ("c", NotHeld)]),
            dropped(5, &[0, 1], &[2], 2),
        ),
        (
            "5, 5 and 9, the node of 9 returns it: it is a node of step 2",
            with_9(),
            vec![0, 1, 2],
            tx_round(&[("a", NotHeld), ("b", NotHeld), ("c", Returned)]),
            next(&[2], &[]),
        ),
        (
            "a node that did not answer the round returns it",
            round(&[("a", 5), ("c", 9)]),
            vec![0, 2],
            tx_round(&[("a", NotHeld), ("b", Returned), ("c", NotHeld)]),
            next(&[1], &[1]),
        ),
        (
            "the node of 9 returns it in a round that one node did not answer",
            round(&[("a", 5), ("c", 9)]),
            vec![0, 2],
            tx_round(&[("a", NotHeld), ("b", NoAnswer), ("c", Returned)]),
            next(&[2], &[]),
        ),
        (
            "9 from the one host that answers, which returns it: no nonce is taken",
            round(&[("a", 9)]),
            vec![0],
            tx_round(&[("a", Returned)]),
            ahead_of_the_record(9),
        ),
        (
            "9 from the one host that answers, which does not have it: every node of the round",
            round(&[("a", 9)]),
            vec![0],
            tx_round(&[("a", NotHeld)]),
            dropped(9, &[0], &[], 1),
        ),
        (
            "9 from the one host that answers, which does not answer: too few",
            round(&[("a", 9)]),
            vec![0],
            tx_round(&[("a", NoAnswer)]),
            too_few(),
        ),
        (
            "7 and 9 of two hosts, a node returns it: no nonce is taken, and the error names the highest answer",
            round(&[("a", 7), ("b", 9)]),
            vec![0, 1],
            tx_round(&[("a", Returned), ("b", NotHeld)]),
            ahead_of_the_record(9),
        ),
        (
            "7 and 9 of two hosts, none has it: the highest answer",
            round(&[("a", 7), ("b", 9)]),
            vec![0, 1],
            tx_round(&[("a", NotHeld), ("b", NotHeld)]),
            dropped(9, &[1], &[], 1),
        ),
        (
            "one host with 7 and 9, the node of 7 returns it: no nonce is taken",
            round(&[("a", 7), ("a", 9)]),
            vec![0, 1],
            tx_round(&[("a", Returned), ("a", NotHeld)]),
            ahead_of_the_record(9),
        ),
        (
            "no answer at or below the record, and a node that did not answer the round returns it",
            round(&[("b", 9)]),
            vec![1],
            tx_round(&[("a", Returned), ("b", NotHeld)]),
            ahead_of_the_record(9),
        ),
        (
            "a round that holds no answer, and a node returns it: the nonce after the record",
            round(&[]),
            vec![],
            tx_round(&[("a", Returned)]),
            next(&[0], &[]),
        ),
        (
            "one node does not have it and the round holds no answer: too few",
            round(&[]),
            vec![],
            tx_round(&[("a", NotHeld)]),
            too_few(),
        ),
        (
            "nodes of two hosts do not have it and the round holds no answer",
            round(&[]),
            vec![],
            tx_round(&[("a", NotHeld), ("b", NotHeld)]),
            None,
        ),
    ];
    for (name, answers, places, tx_answers, decision) in rows {
        let decided = decide_at_the_bound(&answers, &places, Counting::Hosts, tx_count(5), &tx_answers);
        assert_eq!((name, decided), (name, decision));
    }
}

#[test]
fn t35_47_the_rows_of_the_rule_on_the_recorded_transaction_among_trusted_entries() {
    use RecordedTxAnswer::{NoAnswer, NotHeld, Returned};

    let too_few = || Some(BoundDecision::TooFewAnswers);
    // Each row: its name, the answers of a round of trusted entries that is stale to a record of 5, the place of the
    // entry of each answer among the trusted entries, what each trusted entry answered about the recorded
    // transaction, and the decision. No other node of the coin is part of a row.
    let rows = [
        (
            "the one entry answers 5 and returns the transaction",
            round(&[("a", 5)]),
            vec![0],
            tx_round(&[("a", Returned)]),
            next(&[0], &[]),
        ),
        (
            "the one entry answers 5 and does not have it",
            round(&[("a", 5)]),
            vec![0],
            tx_round(&[("a", NotHeld)]),
            dropped(5, &[0], &[], 1),
        ),
        (
            "the one entry answers 5 and does not answer the question: too few",
            round(&[("a", 5)]),
            vec![0],
            tx_round(&[("a", NoAnswer)]),
            too_few(),
        ),
        (
            "two entries with 5, one does not have it and the other does not answer: one entry is enough",
            round(&[("a", 5), ("a", 5)]),
            vec![0, 1],
            tx_round(&[("a", NotHeld), ("a", NoAnswer)]),
            dropped(5, &[0, 1], &[], 1),
        ),
        (
            "an entry that is silent in the round does not have it, the entry of the round does not answer",
            round(&[("a", 5)]),
            vec![0],
            tx_round(&[("a", NoAnswer), ("a", NotHeld)]),
            dropped(5, &[0], &[], 1),
        ),
        (
            "two entries with 5, neither answers the question: too few",
            round(&[("a", 5), ("a", 5)]),
            vec![0, 1],
            tx_round(&[("a", NoAnswer), ("a", NoAnswer)]),
            too_few(),
        ),
        (
            "two entries with 5, one returns it and the other does not have it",
            round(&[("a", 5), ("a", 5)]),
            vec![0, 1],
            tx_round(&[("a", NotHeld), ("a", Returned)]),
            next(&[1], &[]),
        ),
        (
            "5 and 9, the entry of 5 returns it: the entry of 9 is left out",
            round(&[("a", 5), ("a", 9)]),
            vec![0, 1],
            tx_round(&[("a", Returned), ("a", NotHeld)]),
            next(&[0], &[1]),
        ),
        (
            "7 and 9, an entry returns it: no nonce is taken, and the error names the highest answer",
            round(&[("a", 7), ("a", 9)]),
            vec![0, 1],
            tx_round(&[("a", Returned), ("a", NotHeld)]),
            ahead_of_the_record(9),
        ),
        (
            "7 and 9, one entry does not have it and the other does not answer: the highest answer",
            round(&[("a", 7), ("a", 9)]),
            vec![0, 1],
            tx_round(&[("a", NotHeld), ("a", NoAnswer)]),
            dropped(9, &[1], &[], 1),
        ),
        (
            "7 and 9, neither answers the question: too few",
            round(&[("a", 7), ("a", 9)]),
            vec![0, 1],
            tx_round(&[("a", NoAnswer), ("a", NoAnswer)]),
            too_few(),
        ),
    ];
    for (name, answers, places, tx_answers, decision) in rows {
        let counting = Counting::TrustedEntries;
        let decided = decide_at_the_bound(&answers, &places, counting, tx_count(5), &tx_answers);
        assert_eq!((name, decided), (name, decision));
    }

    // Counted by host, as a coin without trusted entries counts: "not found" from one node of two of one host is
    // not enough while the other node of the round does not answer.
    let answers = round(&[("a", 5), ("a", 5)]);
    let tx_answers = tx_round(&[("a", NotHeld), ("a", NoAnswer)]);
    assert_eq!(
        decide_at_the_bound(&answers, &[0, 1], Counting::Hosts, tx_count(5), &tx_answers),
        too_few()
    );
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
            name: "record 5: 6, 5 and 5 give 6 at once",
            nodes: vec![
                node("http://n1.test", &[6]),
                node("http://n2.test", &[5]),
                node("http://n3.test", &[5]),
            ],
            record: Some(5),
            expected: 6,
            set: vec!["n1.test"],
            left_out: vec![],
            hosts: 1,
            pauses: 0,
        },
        SendRow {
            // Two hosts are above the record and no two hosts report one same value: a stale round. At its bound
            // no node has the recorded transaction, and the node of the recorded nonce is the node of the read.
            name: "record 5: 5, 7 and 9 of three hosts are a stale round and give 5 after the bound",
            nodes: vec![
                node("http://n1.test", &[5]),
                node("http://n2.test", &[7]),
                node("http://n3.test", &[9]),
            ],
            record: Some(5),
            expected: 5,
            set: vec!["n1.test"],
            left_out: vec![("http://n2.test", 2, 7), ("http://n3.test", 3, 9)],
            hosts: 1,
            pauses: 30,
        },
        SendRow {
            name: "record 5: 6, 9 and 5 of three hosts give 6 at once",
            nodes: vec![
                node("http://n1.test", &[6]),
                node("http://n2.test", &[9]),
                node("http://n3.test", &[5]),
            ],
            record: Some(5),
            expected: 6,
            set: vec!["n1.test"],
            left_out: vec![("http://n2.test", 2, 9)],
            hosts: 1,
            pauses: 0,
        },
        SendRow {
            name: "record 5: 6 and 7 of two hosts give 6",
            nodes: vec![node("http://n1.test", &[6]), node("http://n2.test", &[7])],
            record: Some(5),
            expected: 6,
            set: vec!["n1.test"],
            left_out: vec![("http://n2.test", 2, 7)],
            hosts: 1,
            pauses: 0,
        },
        SendRow {
            name: "record 5: 9 and 9 of two hosts give 9 at once",
            nodes: vec![node("http://n1.test", &[9]), node("http://n2.test", &[9])],
            record: Some(5),
            expected: 9,
            set: vec!["n1.test", "n2.test"],
            left_out: vec![],
            hosts: 2,
            pauses: 0,
        },
        SendRow {
            // The two nodes of one host differ in the scheme and the port only: the 9 does not count, the 6 does.
            name: "record 5: two nodes of one host with 6 and 9, another host with 5",
            nodes: vec![
                node("http://n1.test:8545", &[6]),
                node("https://n1.test", &[9]),
                node("http://n2.test", &[5]),
            ],
            record: Some(5),
            expected: 6,
            set: vec!["n1.test"],
            left_out: vec![("https://n1.test", 2, 9)],
            hosts: 1,
            pauses: 0,
        },
        SendRow {
            name: "record 5: 5, 5 and 9 that become 6, 6 and 9 inside the wait",
            nodes: vec![
                node("http://n1.test", &[5, 6]),
                node("http://n2.test", &[5, 6]),
                node("http://n3.test", &[9]),
            ],
            record: Some(5),
            expected: 6,
            set: vec!["n1.test", "n2.test"],
            left_out: vec![("http://n3.test", 3, 9)],
            hosts: 2,
            pauses: 1,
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
            record(&coins_ctx, &coin, tx_count(count));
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
    /// The answer that the line of the first stale round names.
    highest: u64,
    /// Whether no answer is at or below the record: the first line is then the one of such a round.
    ahead: bool,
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
            ahead: false,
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
            ahead: false,
            expected: 4,
            set: vec!["n1.test", "n2.test"],
            left_out: vec![],
        },
        BoundRow {
            name: "5 and 5",
            nodes: vec![node("http://n1.test", &[5]), node("http://n2.test", &[5])],
            highest: 5,
            ahead: false,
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
            ahead: false,
            expected: 3,
            set: vec!["n1.test", "n2.test"],
            left_out: vec![("http://n3.test", 3, 4, 2)],
        },
        BoundRow {
            // One host alone is above the record, past the next nonce: its answer does not count, and at the bound
            // its node is left out.
            name: "5, 5 and 9",
            nodes: vec![
                node("http://n1.test", &[5]),
                node("http://n2.test", &[5]),
                node("http://n3.test", &[9]),
            ],
            highest: 5,
            ahead: false,
            expected: 5,
            set: vec!["n1.test", "n2.test"],
            left_out: vec![("http://n3.test", 3, 9, 2)],
        },
        BoundRow {
            // No answer is at or below the record: the first line of the round says so.
            name: "a coin of one host that answers 9",
            nodes: vec![node("http://n1.test", &[9])],
            highest: 9,
            ahead: true,
            expected: 9,
            set: vec!["n1.test"],
            left_out: vec![],
        },
        BoundRow {
            name: "9 from the one host of a list of three hosts that answers",
            nodes: vec![
                node("http://n1.test", &[9]),
                silent("http://n2.test"),
                silent("http://n3.test"),
            ],
            highest: 9,
            ahead: true,
            expected: 9,
            set: vec!["n1.test"],
            left_out: vec![],
        },
        BoundRow {
            // Two hosts are above the record, and they do not report one same value.
            name: "7 and 9 of two hosts",
            nodes: vec![node("http://n1.test", &[7]), node("http://n2.test", &[9])],
            highest: 9,
            ahead: true,
            expected: 9,
            set: vec!["n2.test"],
            left_out: vec![],
        },
        BoundRow {
            // The two nodes of one host differ in the scheme and the port only: their value is that of one host.
            name: "9 and 9 from two nodes of one host",
            nodes: vec![node("http://n1.test:8545", &[9]), node("https://n1.test", &[9])],
            highest: 9,
            ahead: true,
            expected: 9,
            set: vec!["n1.test", "n1.test"],
            left_out: vec![],
        },
        BoundRow {
            name: "5, 7 and 9 of three hosts",
            nodes: vec![
                node("http://n1.test", &[5]),
                node("http://n2.test", &[7]),
                node("http://n3.test", &[9]),
            ],
            highest: 5,
            ahead: false,
            expected: 5,
            set: vec!["n1.test"],
            left_out: vec![("http://n2.test", 2, 7, 1), ("http://n3.test", 3, 9, 1)],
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
        record(&coins_ctx, &coin, tx_count(5));
        let before = (
            lines_with(STALE).len(),
            lines_with(STALE_BOUND).len(),
            lines_with(LEFT_OUT).len(),
            lines_with(STALE_AHEAD).len(),
        );

        let failed = send(&ctx, &coin).is_err();
        assert_eq!((name, failed), (name, true));
        let set: Vec<(String, u64)> = row.set.iter().map(|host| ((*host).to_owned(), row.expected)).collect();
        assert_eq!((name, nodes.take_sent()), (name, set));
        assert_eq!((name, clock.pauses()), (name, 30));
        assert_eq!((name, nodes.nonce_requests()), (name, 31));
        assert_eq!((name, recorded(&coins_ctx, &coin)), (name, None));
        // Every node was asked for the recorded transaction, which none of them has.
        let asked_for: Vec<H256> = nodes.take_tx_asked().into_iter().map(|(_, hash)| hash).collect();
        assert_eq!((name, asked_for), (name, vec![H256::from_low_u64_be(5); node_count]));
        if capturing {
            // One first line, of the kind of the round; the line of the other kind is not written.
            let (mut stale, mut stale_ahead) = (vec![], vec![]);
            if row.ahead {
                stale_ahead.push(stale_ahead_line(row.highest, coin.my_address, 5));
            } else {
                stale.push(stale_line(row.highest, coin.my_address, 5));
            }
            assert_eq!((name, lines_with(STALE).split_off(before.0)), (name, stale));
            assert_eq!((name, lines_with(STALE_AHEAD).split_off(before.3)), (name, stale_ahead));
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

/// One row of the policy through a send, with a record of 5: the nodes, the policy of the coin for swap evidence,
/// the nodes the read is made over, and what the send does.
struct PolicyRow {
    name: &'static str,
    nodes: Vec<Spec>,
    policy: crate::SwapEvidencePolicy,
    /// The nonce the transaction is signed with.
    expected: u64,
    /// The hosts of the nodes of the broadcast.
    set: Vec<&'static str>,
    /// The first line of the stale round, when the round is stale: its answer, and whether no answer is at or
    /// below the record. A round that is not stale gives the nonce at once.
    stale: Option<(u64, bool)>,
    /// The places of the nodes the read is made over. No other node is asked for a nonce or for the recorded
    /// transaction, and none gets the transaction.
    read: Vec<usize>,
}

#[test]
fn t35_43_the_nodes_of_the_read_follow_the_policy_of_the_coin() {
    let capturing = install_log_capture();
    let two_ports = ["http://n1.test:8545", "http://n1.test:8546"];
    let rows = vec![
        PolicyRow {
            // Counted with the others, two voices with 6 would give 6: the other nodes are no part of the read.
            name: "a trusted node among three hosts: its 9 beside 6 and 6 of the others gives 9 at once, sent to it",
            nodes: vec![
                node("http://n1.test", &[9]),
                node("http://n2.test", &[6]),
                node("http://n3.test", &[6]),
            ],
            policy: trusting("http://n1.test"),
            expected: 9,
            set: vec!["n1.test"],
            stale: None,
            read: vec![0],
        },
        PolicyRow {
            // The trusted node is named as a request names it: the host and the port, without the scheme.
            name: "the trusted node is found by its host and port",
            nodes: vec![node("http://n1.test", &[5]), node("https://n2.test:8545", &[9])],
            policy: trusting("n2.test:8545"),
            expected: 9,
            set: vec!["n2.test"],
            stale: None,
            read: vec![1],
        },
        PolicyRow {
            // The next nonce of two other hosts does not count: the round of the trusted node alone is stale, and
            // at its bound the trusted node does not have the recorded transaction.
            name: "a trusted node among three hosts: its 5 beside 6 and 6 of the others is a stale round",
            nodes: vec![
                node("http://n1.test", &[5]),
                node("http://n2.test", &[6]),
                node("http://n3.test", &[6]),
            ],
            policy: trusting("http://n1.test"),
            expected: 5,
            set: vec!["n1.test"],
            stale: Some((5, false)),
            read: vec![0],
        },
        PolicyRow {
            name: "a coin listed with one host under the single-host switch takes the 9 of its node at once",
            nodes: vec![node("http://n1.test", &[9])],
            policy: single_host_policy(&["http://n1.test"], true),
            expected: 9,
            set: vec!["n1.test"],
            stale: None,
            read: vec![0],
        },
        PolicyRow {
            // The trusted node of such a list is its first entry: the entry of the other port is not trusted.
            name: "one host with two ports under the switch: the 9 of the first entry at once, sent to it alone",
            nodes: vec![node(two_ports[0], &[9]), node(two_ports[1], &[6])],
            policy: single_host_policy(&two_ports, true),
            expected: 9,
            set: vec!["n1.test"],
            stale: None,
            read: vec![0],
        },
        PolicyRow {
            name: "one host with two ports under the switch: the 9 of the second entry does not count",
            nodes: vec![node(two_ports[0], &[5]), node(two_ports[1], &[9])],
            policy: single_host_policy(&two_ports, true),
            expected: 5,
            set: vec!["n1.test"],
            stale: Some((5, false)),
            read: vec![0],
        },
        PolicyRow {
            name: "the list of one host with the switch off has a stale round",
            nodes: vec![node("http://n1.test", &[9])],
            policy: single_host_policy(&["http://n1.test"], false),
            expected: 9,
            set: vec!["n1.test"],
            stale: Some((9, true)),
            read: vec![0],
        },
        PolicyRow {
            // Nothing is judged by the hosts that answer: one host that answers of a list of two is not trusted.
            name: "the policy of two nodes needs two hosts, whichever of them answer",
            nodes: vec![node("http://n1.test", &[9]), silent("http://n2.test")],
            policy: crate::SwapEvidencePolicy::TwoNodes {
                hosts: vec!["n1.test".to_owned(), "n2.test".to_owned()],
            },
            expected: 9,
            set: vec!["n1.test"],
            stale: Some((9, true)),
            read: vec![0, 1],
        },
        PolicyRow {
            // The same nodes as in the row above: every entry is trusted, and the only answer counts alone.
            name: "under the own daemon every entry of the list is a trusted entry",
            nodes: vec![node("http://n1.test", &[9]), silent("http://n2.test")],
            policy: crate::SwapEvidencePolicy::OwnDaemon,
            expected: 9,
            set: vec!["n1.test"],
            stale: None,
            read: vec![0, 1],
        },
    ];
    // The policies of the rows of one listed host, as an activation fixes them.
    assert_eq!(single_host_policy(&["http://n1.test"], true).kind(), "trusted node");
    assert_eq!(single_host_policy(&["http://n1.test"], false).kind(), "too few nodes");
    assert_eq!(single_host_policy(&two_ports, true), trusting(two_ports[0]));
    for row in rows {
        let name = row.name;
        let nodes = Nodes::new(row.nodes);
        // Every node of the set refuses the transaction, so each of them is seen to receive it.
        nodes.accepting.store(false, AtomicOrdering::SeqCst);
        let (ctx, coin) = eth_over(&nodes);
        let coin = with_policy(coin, row.policy);
        let (coins_ctx, clock) = stepped(&ctx);
        record(&coins_ctx, &coin, tx_count(5));
        let before = (lines_with(STALE).len(), lines_with(STALE_AHEAD).len());

        let failed = send(&ctx, &coin).is_err();
        assert_eq!((name, failed), (name, true));
        let set: Vec<(String, u64)> = row.set.iter().map(|host| ((*host).to_owned(), row.expected)).collect();
        assert_eq!((name, nodes.take_sent()), (name, set));
        // A stale round waits to its bound, where every node of the read is asked for the recorded transaction,
        // which none of them has; a round that is not stale does not wait and asks no node for that transaction.
        let (pauses, rounds, tx_asked) = match row.stale {
            Some(_) => (30, 31, row.read.len()),
            None => (0, 1, 0),
        };
        assert_eq!((name, clock.pauses()), (name, pauses));
        assert_eq!((name, nodes.take_tx_asked().len()), (name, tx_asked));
        // Each node of the read is asked for the nonce in every round, and no other node is asked at all.
        let asked_of_each = |place: usize| if row.read.contains(&place) { rounds } else { 0 };
        let asked: Vec<usize> = (0..nodes.instances.len()).map(asked_of_each).collect();
        assert_eq!((name, nonce_requests_of(&nodes)), (name, asked));
        if capturing {
            let (mut stale, mut stale_ahead) = (vec![], vec![]);
            match row.stale {
                Some((reported, true)) => stale_ahead.push(stale_ahead_line(reported, coin.my_address, 5)),
                Some((reported, false)) => stale.push(stale_line(reported, coin.my_address, 5)),
                None => (),
            }
            assert_eq!((name, lines_with(STALE).split_off(before.0)), (name, stale));
            assert_eq!((name, lines_with(STALE_AHEAD).split_off(before.1)), (name, stale_ahead));
        }
    }
}

/// A send of a coin whose trusted node answers no round of step 1, while the two other hosts answer the next nonce:
/// with the record `count`, or without a record. The send waits the rounds of step 1 in real time, about five
/// seconds; nothing is asserted on that time.
fn send_fails_while_the_trusted_node_is_silent(count: Option<u64>) {
    let nodes = Nodes::new(vec![
        silent("http://n1.test"),
        node("http://n2.test", &[6]),
        node("http://n3.test", &[6]),
    ]);
    let (ctx, coin) = eth_over(&nodes);
    let coin = with_policy(coin, trusting("http://n1.test"));
    let (coins_ctx, clock) = stepped(&ctx);
    if let Some(count) = count {
        record(&coins_ctx, &coin, tx_count(count));
    }

    let sent = send(&ctx, &coin);
    assert!(
        ends_with_error(&sent, &no_trusted_answer_text(coin.my_address)),
        "the send did not end with the error of a read that no trusted node answered"
    );
    // Nothing is signed: no node gets a transaction, and none is submitted.
    assert_eq!(nodes.take_sent(), vec![], "a node got a transaction");
    assert!(
        nodes.submitted.lock().unwrap().is_empty(),
        "a transaction was submitted"
    );
    // The trusted node was asked in each of the six rounds of step 1; the other nodes were not asked at all.
    assert_eq!(nonce_requests_of(&nodes), vec![6, 0, 0]);
    assert_eq!(nodes.take_tx_asked(), vec![]);
    assert_eq!(clock.pauses(), 0);
    // The record is kept as it was.
    assert_eq!(recorded(&coins_ctx, &coin), count.map(tx_count));
}

#[test]
fn t35_43_a_send_fails_while_the_trusted_node_is_silent_and_the_record_is_kept() {
    send_fails_while_the_trusted_node_is_silent(Some(5));
}

#[test]
fn t35_43_a_send_fails_while_the_trusted_node_is_silent_without_a_record() {
    send_fails_while_the_trusted_node_is_silent(None);
}

#[test]
fn t35_43_a_trusted_node_that_is_not_among_the_nodes_fails_the_read_and_no_node_is_asked() {
    mock_withdraw_balance();
    for count in [Some(5), None] {
        // The node list of the coin does not hold the trusted node: the coin has no trusted entry, and no other node
        // stands in for it. Both nodes of the coin would answer one same value.
        let nodes = Nodes::new(vec![node("http://n2.test", &[9]), node("http://n3.test", &[9])]);
        let (ctx, coin) = eth_over(&nodes);
        let coin = with_policy(coin, trusting("http://n1.test"));
        let (coins_ctx, clock) = stepped(&ctx);
        if let Some(count) = count {
            record(&coins_ctx, &coin, tx_count(count));
        }
        let text = no_trusted_answer_text(coin.my_address);

        let sent = send(&ctx, &coin);
        assert_eq!((count, ends_with_error(&sent, &text)), (count, true));
        for site in SITES {
            let failed_with_the_text = match built_nonce(site, &ctx, &coin, BUILD_NONCE_STEP_LIMIT_S) {
                Err(error) => error.ends_with(&text),
                Ok(_) => false,
            };
            assert_eq!((count, site, failed_with_the_text), (count, site, true));
        }
        // No node is asked for a nonce or for a transaction, and none gets a transaction.
        assert_eq!((count, nodes.asked()), (count, vec![]));
        assert_eq!((count, nodes.take_tx_asked()), (count, vec![]));
        assert_eq!((count, nodes.take_sent()), (count, vec![]));
        assert_eq!((count, clock.pauses()), (count, 0));
        assert_eq!((count, recorded(&coins_ctx, &coin)), (count, count.map(tx_count)));
    }
}

/// What a send of a coin with two trusted entries does.
#[derive(Clone, Copy)]
enum EntriesEnd {
    /// The read takes this nonce, after this many pauses of the wait on a stale round.
    Takes(u64, usize),
    /// The round stays above the record to the bound, where an entry returns the recorded transaction: the error
    /// of that round, nothing is signed, and the record is kept.
    AheadError,
}

/// One row of a coin with two trusted entries through a send: the answers of the two entries and of a node of
/// another host, which is no part of the read, the record, what each node answers about the recorded transaction,
/// and what the send does.
struct EntriesRow {
    name: &'static str,
    /// The two trusted entries, then the node of another host.
    nodes: [Spec; 3],
    record: Option<u64>,
    shows: [Shows; 3],
    ends: EntriesEnd,
    /// How many trusted entries get the transaction.
    sent_to: usize,
    /// The first line of a stale round with no answer at or below the record, with its highest answer.
    stale_ahead: Option<u64>,
    /// The entry that is left out: the node as its line names it, its position and its answer.
    left_out: Option<(&'static str, usize, u64)>,
}

#[test]
fn t35_43_two_trusted_entries_are_two_voices_and_no_other_node_is_read() {
    let capturing = install_log_capture();
    // Two entries of one host and port that differ in the scheme: both are trusted entries of the trusted node
    // `n1.test:443`. The node of the other host answers a value that would change each decision if it counted.
    let entries = |first: Spec, second: Spec, other: u64| [first, second, node("http://n2.test", &[other])];
    let first = |answer: u64| node("http://n1.test:443", &[answer]);
    let second = |answer: u64| node("https://n1.test", &[answer]);
    let rows = vec![
        EntriesRow {
            name: "record 5: 9 and 9 give 9 at once",
            nodes: entries(first(9), second(9), 6),
            record: Some(5),
            shows: [Shows::Nothing; 3],
            ends: EntriesEnd::Takes(9, 0),
            sent_to: 2,
            stale_ahead: None,
            left_out: None,
        },
        EntriesRow {
            // The only answer of the round counts alone; a 6 of the other node would be taken before it.
            name: "record 5: 9 and silence give 9 at once",
            nodes: entries(first(9), silent("https://n1.test"), 6),
            record: Some(5),
            shows: [Shows::Nothing; 3],
            ends: EntriesEnd::Takes(9, 0),
            sent_to: 1,
            stale_ahead: None,
            left_out: None,
        },
        EntriesRow {
            // A 9 of the other node would make 9 the value of two voices.
            name: "record 5: 6 and 9 give 6, and the entry of 9 is left out",
            nodes: entries(first(6), second(9), 9),
            record: Some(5),
            shows: [Shows::Nothing; 3],
            ends: EntriesEnd::Takes(6, 0),
            sent_to: 1,
            stale_ahead: None,
            left_out: Some(("https://n1.test", 2, 9)),
        },
        EntriesRow {
            // A 7 of the other node would make 7 the value of two voices.
            name: "record 5: 7 and 9 stay so to the bound, and an entry returns the transaction",
            nodes: entries(first(7), second(9), 7),
            record: Some(5),
            shows: [Shows::Pending, Shows::Nothing, Shows::Nothing],
            ends: EntriesEnd::AheadError,
            sent_to: 0,
            stale_ahead: Some(9),
            left_out: None,
        },
        EntriesRow {
            // The other node returns the transaction; it is not asked, and one "not found" of an entry is enough.
            name: "record 5: 7 and 9 stay so to the bound, and no entry has the transaction",
            nodes: entries(first(7), second(9), 7),
            record: Some(5),
            shows: [Shows::Nothing, Shows::Fails, Shows::Pending],
            ends: EntriesEnd::Takes(9, 30),
            sent_to: 1,
            stale_ahead: Some(9),
            left_out: None,
        },
        EntriesRow {
            // A 5 of the other node would make 5 the value of two voices.
            name: "without a record 5 and 7 give 7",
            nodes: entries(first(5), second(7), 5),
            record: None,
            shows: [Shows::Nothing; 3],
            ends: EntriesEnd::Takes(7, 0),
            sent_to: 1,
            stale_ahead: None,
            left_out: None,
        },
    ];
    for row in rows {
        let name = row.name;
        let nodes = Nodes::new(row.nodes.into());
        nodes.show(&row.shows);
        // Every node of the set refuses the transaction: each of them is seen to receive it, and the send writes no
        // record of its own.
        nodes.accepting.store(false, AtomicOrdering::SeqCst);
        let (ctx, coin) = eth_over(&nodes);
        let coin = with_policy(coin, trusting("n1.test:443"));
        let (coins_ctx, clock) = stepped(&ctx);
        let addr = coin.my_address;
        let kept = row.record.map(|count| {
            let hash = record_known_tx(&nodes, &coins_ctx, &coin, tx_count(count));
            (tx_count(count), hash)
        });
        let before = (
            lines_with(STALE).len(),
            lines_with(STALE_AHEAD).len(),
            lines_with(LEFT_OUT).len(),
        );

        let sent = send(&ctx, &coin);
        let (expected, pauses) = match row.ends {
            EntriesEnd::Takes(nonce, pauses) => (Some(nonce), pauses),
            EntriesEnd::AheadError => (None, 30),
        };
        // A read that takes a nonce ends with the refusal of the nodes; the other one names its error.
        let ended_as_the_row_says = match expected {
            Some(_) => sent.is_err(),
            None => ends_with_error(&sent, &ahead_bound_text(9, addr, 5)),
        };
        assert_eq!((name, ended_as_the_row_says), (name, true));
        // The transaction goes to trusted entries only: both are of the host `n1.test`.
        let set = vec![("n1.test".to_owned(), expected.unwrap_or_default()); row.sent_to];
        assert_eq!((name, nodes.take_sent()), (name, set));
        assert_eq!((name, clock.pauses()), (name, pauses));
        // The node of the other host is asked for no nonce and for no transaction.
        assert_eq!((name, nonce_requests_of(&nodes)[2]), (name, 0));
        let tx_asked: Vec<String> = nodes.take_tx_asked().into_iter().map(|(host, _)| host).collect();
        let entries_asked = if pauses == 30 { 2 } else { 0 };
        assert_eq!((name, tx_asked), (name, vec!["n1.test".to_owned(); entries_asked]));
        // The record is deleted only by the read that takes the transaction as dropped.
        let record = match row.ends {
            EntriesEnd::Takes(_, 30) => None,
            EntriesEnd::Takes(..) | EntriesEnd::AheadError => kept,
        };
        assert_eq!((name, recorded_tx(&coins_ctx, &coin)), (name, record));
        if capturing {
            let stale_ahead: Vec<String> = row
                .stale_ahead
                .iter()
                .map(|reported| stale_ahead_line(*reported, addr, 5))
                .collect();
            assert_eq!((name, lines_with(STALE_AHEAD).split_off(before.1)), (name, stale_ahead));
            assert_eq!((name, lines_with(STALE).split_off(before.0)), (name, vec![]));
            // The entry that is left out is named with its place in the list of the coin, which holds three nodes;
            // the nonce that is taken was reported by one entry, of one host.
            let left_out: Vec<String> = row
                .left_out
                .iter()
                .map(|(node, position, reported)| {
                    left_out_line(node, *position, 3, *reported, addr, expected.unwrap_or_default(), 1)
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
fn t35_43_a_payment_right_after_its_fee_takes_the_next_nonce_at_once() {
    let capturing = install_log_capture();
    // Every host reports 5 to the fee. The first node then reports 6, to the poll of the fee and to the read of the
    // payment, and 7 to the poll of the payment; the two other hosts go on reporting 5.
    let nodes = Nodes::new(vec![
        node("http://n1.test", &[5, 6, 6, 7]),
        node("http://n2.test", &[5]),
        node("http://n3.test", &[5]),
    ]);
    let (ctx, coin) = eth_over(&nodes);
    let (coins_ctx, clock) = stepped(&ctx);
    let before = (lines_with(STALE).len(), lines_with(LEFT_OUT).len());

    let fee = send(&ctx, &coin).unwrap();
    assert_eq!(fee.nonce, U256::from(5));
    assert_eq!(recorded(&coins_ctx, &coin), Some(5.into()));
    nodes.take_sent();

    // Answers 6, 5 and 5 against the record of 5: one host alone moves the nonce to the next one, without a wait.
    let payment = send(&ctx, &coin).unwrap();
    assert_eq!(payment.nonce, U256::from(6));
    assert_eq!(nodes.take_sent(), vec![("n1.test".to_owned(), 6)]);
    assert_eq!(clock.pauses(), 0, "the payment waited");
    assert_eq!(nodes.nonce_requests(), 4, "a read and a poll of each send");
    assert_eq!(recorded(&coins_ctx, &coin), Some(6.into()));
    assert!(nodes.take_tx_asked().is_empty(), "a node was asked for a transaction");
    if capturing {
        assert!(lines_with(STALE).split_off(before.0).is_empty(), "a round was stale");
        assert!(
            lines_with(LEFT_OUT).split_off(before.1).is_empty(),
            "a node was left out"
        );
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

/// The request of a `withdraw` from address 1 of account 0 of an HD wallet: another address than the coin's own.
fn withdraw_request_from_another_address() -> WithdrawRequest {
    WithdrawRequest {
        from: Some(crate::WithdrawFrom::AddressId(crate::HDAddressId {
            account_id: 0,
            chain: crypto::Bip44Chain::External,
            address_id: 1,
        })),
        ..withdraw_request()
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
        record(&coins_ctx, &coin, tx_count(7));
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
fn t35_44_each_site_reads_the_trusted_entries_of_the_coin_alone() {
    mock_withdraw_balance();
    for site in SITES {
        // The third node answers 9 to a record of 5. As the trusted node of the coin it is the one node of the
        // read: its answer counts alone, and the two hosts with 6 are not asked.
        let three_hosts = || {
            vec![
                node("http://n1.test", &[6]),
                node("http://n2.test", &[6]),
                node("http://n3.test", &[9]),
            ]
        };
        let nodes = Nodes::new(three_hosts());
        let (ctx, coin) = eth_over(&nodes);
        let coin = with_policy(coin, trusting("http://n3.test"));
        let (coins_ctx, clock) = stepped(&ctx);
        record(&coins_ctx, &coin, tx_count(5));

        let nonce = built_nonce(site, &ctx, &coin, BUILD_NONCE_STEP_LIMIT_S);
        assert_eq!((site, nonce), (site, Ok(9)));
        assert_eq!((site, clock.pauses()), (site, 0));
        assert_eq!((site, nonce_requests_of(&nodes)), (site, vec![0, 0, 1]));

        // Under the policy of the test build the coin has no trusted entry: every node is read, and the same
        // answers give the 6 of two hosts.
        let nodes = Nodes::new(three_hosts());
        let (ctx, coin) = eth_over(&nodes);
        let (coins_ctx, clock) = stepped(&ctx);
        record(&coins_ctx, &coin, tx_count(5));

        let nonce = built_nonce(site, &ctx, &coin, BUILD_NONCE_STEP_LIMIT_S);
        assert_eq!((site, nonce), (site, Ok(6)));
        assert_eq!((site, clock.pauses()), (site, 0));
        assert_eq!((site, nonce_requests_of(&nodes)), (site, vec![1, 1, 1]));
    }
}

#[test]
fn t35_44_a_site_whose_trusted_node_does_not_answer_fails_at_its_limit() {
    mock_withdraw_balance();
    for site in SITES {
        for count in [Some(5), None] {
            // The trusted node never answers, so only the limit of the site can end the making of step 1: no
            // margin of real time. The other nodes would answer the next nonce; they are not asked.
            let nodes = Nodes::new(vec![
                hanging("http://n1.test"),
                node("http://n2.test", &[6]),
                node("http://n3.test", &[6]),
            ]);
            let (ctx, coin) = eth_over(&nodes);
            let coin = with_policy(coin, trusting("http://n1.test"));
            let (coins_ctx, clock) = stepped(&ctx);
            if let Some(count) = count {
                record(&coins_ctx, &coin, tx_count(count));
            }

            let text = no_trusted_answer_text(coin.my_address);
            let failed_with_the_text = match built_nonce(site, &ctx, &coin, SHORT_LIMIT_S) {
                Err(error) => error.ends_with(&text),
                Ok(_) => false,
            };
            assert_eq!((site, count, failed_with_the_text), (site, count, true));
            assert_eq!((site, count, clock.pauses()), (site, count, 0));
            assert_eq!((site, count, nonce_requests_of(&nodes)), (site, count, vec![1, 0, 0]));
            assert_eq!((site, count, nodes.take_tx_asked()), (site, count, vec![]));
            // The record is kept as it was.
            assert_eq!(
                (site, count, recorded(&coins_ctx, &coin)),
                (site, count, count.map(tx_count))
            );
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
        record(&coins_ctx, &coin, tx_count(7));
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

/// A transaction of nonce `nonce` that `key` signed.
fn signed_tx_of(key: &KeyPair, nonce: U256) -> SignedEthTx {
    let tx = UnSignedEthTx {
        nonce,
        value: 1.into(),
        action: Action::Call(Address::from_slice(&[0xef; 20])),
        data: vec![],
        gas: 21000.into(),
        gas_price: 1000000000u64.into(),
    };
    tx.sign(key.secret(), None)
}

/// A transaction of nonce 11 that `key` signed, as bytes.
fn raw_tx_of(key: &KeyPair) -> Vec<u8> { rlp::encode(&signed_tx_of(key, tx_count(11))).to_vec() }

fn own_key(coin: &EthCoin) -> KeyPair {
    match &coin.signer {
        EthSigner::Local(key) => key.clone(),
        #[allow(unreachable_patterns)]
        _ => panic!("the coin of the tests signs with a local key"),
    }
}

fn another_key() -> KeyPair { KeyPair::from_secret_slice(&[0x11; 32]).unwrap() }

/// Submits `raw` through the raw submission of `coin`, by its hex form or by its bytes. The answer of the submission.
fn submit(coin: &EthCoin, raw: &[u8], by_hex: bool) -> Result<String, String> {
    if by_hex {
        coin.send_raw_tx(&format!("0x{}", hex::encode(raw))).wait()
    } else {
        coin.send_raw_tx_bytes(raw).wait()
    }
}

/// The answer of an accepted raw submission.
fn taken() -> Result<String, String> { Ok(TX_HASH.trim_start_matches("0x").to_owned()) }

/// Submits `raw` through the raw submission of a new coin whose node read no nonce, by its hex form or by its bytes,
/// with the nodes accepting it or not. The answer of the submission, and the records of the coin's own address and
/// of the address of [`another_key`] after it.
fn submitted(
    raw_of: impl Fn(&EthCoin) -> Vec<u8>,
    by_hex: bool,
    accepted: bool,
) -> (Result<String, String>, Option<U256>, Option<U256>) {
    let nodes = Nodes::new(vec![node("http://n1.test", &[5])]);
    nodes.raw_accepting.store(accepted, AtomicOrdering::SeqCst);
    let (ctx, coin) = eth_over(&nodes);
    let coins_ctx = CoinsContext::from_ctx(&ctx).unwrap();
    let (chain, other_addr) = (coin.nonce_chain(), another_key().address());
    let raw = raw_of(&coin);
    let answer = submit(&coin, &raw, by_hex);
    assert_eq!(*nodes.submitted.lock().unwrap(), vec![raw], "the node got other bytes");
    assert_eq!(nodes.nonce_requests(), 0, "the submission asked for a nonce");
    let locks = &coins_ctx.evm_nonce_locks;
    assert!(!locks.has(&chain, coin.my_address), "the own address has a lock");
    assert!(!locks.has(&chain, other_addr), "the other address has a lock");
    let other = recorded_of(&coins_ctx, &coin, other_addr);
    (answer, recorded(&coins_ctx, &coin), other)
}

#[test]
fn t35_44_the_raw_submission_records_the_own_address_and_no_address_whose_nonce_the_node_did_not_read() {
    for by_hex in [true, false] {
        // An accepted transaction of the coin's own address writes the record with its nonce, without any earlier
        // read of a nonce.
        let (answer, own, other) = submitted(|coin| raw_tx_of(&own_key(coin)), by_hex, true);
        assert_eq!((by_hex, answer, own, other), (by_hex, taken(), Some(11.into()), None));

        // One of an address whose nonce the node did not read, and bytes that are not read as a transaction, write
        // none; the answer is the same.
        let (answer, own, other) = submitted(|_| raw_tx_of(&another_key()), by_hex, true);
        assert_eq!((by_hex, answer, own, other), (by_hex, taken(), None, None));
        let (answer, own, other) = submitted(|_| vec![1, 2, 3], by_hex, true);
        assert_eq!((by_hex, answer, own, other), (by_hex, taken(), None, None));

        // One that the nodes refuse writes none, and the submission fails with the node's text as before.
        let (answer, own, other) = submitted(|coin| raw_tx_of(&own_key(coin)), by_hex, false);
        assert_eq!((by_hex, own, other), (by_hex, None, None));
        let refused = answer.is_err_and(|text| text.contains("nonce too low"));
        assert_eq!((by_hex, refused), (by_hex, true));
    }
}

/// A `withdraw` from another address of the wallet, by the entry point of the site. The bytes of the transaction it
/// returns, and their sender and nonce.
fn withdrawn_from_another_address(ctx: &MmArc, coin: &EthCoin) -> (Vec<u8>, Address, U256) {
    let request = withdraw_request_from_another_address();
    let details = block_on(withdraw_impl(ctx.clone(), coin.clone(), request)).unwrap();
    let tx = signed_eth_tx_from_bytes(&details.tx_hex.0).unwrap();
    (details.tx_hex.0, tx.sender(), tx.nonce)
}

#[test]
fn t35_44_a_second_withdraw_from_another_address_of_the_wallet_is_guarded_as_a_second_send_is() {
    mock_withdraw_balance();
    for by_hex in [true, false] {
        // Every host reports 5 to the first read. To the second one node one reports 6, and the two other hosts
        // still report 5.
        let nodes = Nodes::new(vec![
            node("http://n1.test", &[5, 6]),
            node("http://n2.test", &[5]),
            node("http://n3.test", &[5]),
        ]);
        let (ctx, coin, other_addr) = hd_eth_over(&nodes);
        let (coins_ctx, clock) = stepped(&ctx);
        assert_ne!(other_addr, coin.my_address);

        // The first withdraw from the other address takes 5 and writes no record.
        let (raw, sender, nonce) = withdrawn_from_another_address(&ctx, &coin);
        assert_eq!((by_hex, sender, nonce), (by_hex, other_addr, 5.into()));
        assert_eq!((by_hex, recorded_of(&coins_ctx, &coin, other_addr)), (by_hex, None));

        // A submission that the nodes refuse writes none, and fails with the node's text.
        nodes.raw_accepting.store(false, AtomicOrdering::SeqCst);
        let refused = submit(&coin, &raw, by_hex).is_err_and(|text| text.contains("nonce too low"));
        assert_eq!((by_hex, refused), (by_hex, true));
        assert_eq!((by_hex, recorded_of(&coins_ctx, &coin, other_addr)), (by_hex, None));

        // The accepted submission has the answer of every accepted submission.
        nodes.raw_accepting.store(true, AtomicOrdering::SeqCst);
        assert_eq!((by_hex, submit(&coin, &raw, by_hex)), (by_hex, taken()));
        assert_eq!(
            *nodes.submitted.lock().unwrap(),
            vec![raw.clone(), raw],
            "the node got other bytes"
        );
        let record = recorded_of(&coins_ctx, &coin, other_addr);

        // It wrote the record of the sender with its nonce. Answers 6, 5 and 5 of three hosts: the answers of 5 do
        // not count against the record, and the next withdraw from that address takes 6 at once.
        let (_raw, sender, nonce) = withdrawn_from_another_address(&ctx, &coin);
        assert_eq!(
            (by_hex, record, sender, nonce),
            (by_hex, Some(5.into()), other_addr, 6.into())
        );
        // The coin's own address has no record.
        assert_eq!((by_hex, recorded(&coins_ctx, &coin)), (by_hex, None));
        assert_eq!((by_hex, clock.pauses()), (by_hex, 0));
        assert_eq!((by_hex, nodes.asked()), (by_hex, vec![other_addr; 6]));
        // The withdraw writes no record.
        assert_eq!(
            (by_hex, recorded_of(&coins_ctx, &coin, other_addr)),
            (by_hex, Some(5.into()))
        );
        assert_eq!((by_hex, nodes.take_sent()), (by_hex, vec![]));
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

#[test]
fn t35_45_a_lock_exists_from_its_first_use_and_the_look_for_it_makes_none() {
    let locks = NonceLocks::default();
    let (chain, other_chain) = (NonceChain::Id(1), NonceChain::Id(137));
    let (addr, other_addr) = (Address::from_slice(&[1; 20]), Address::from_slice(&[2; 20]));
    assert!(!locks.has(&chain, addr), "a lock exists before its first use");
    assert!(!locks.has(&chain, addr), "the look for a lock made it");

    let held = block_on(locks.lock(&chain, addr, |_, _| Ok::<f64, ()>(0.5)));
    assert!(held.is_ok(), "the lock was not taken");
    assert!(locks.has(&chain, addr), "a held lock does not exist");
    drop(held);
    assert!(locks.has(&chain, addr), "a released lock does not exist");
    assert!(
        !locks.has(&chain, other_addr),
        "another address of the chain has the lock"
    );
    assert!(
        !locks.has(&other_chain, addr),
        "the address has the lock on another chain"
    );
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
    get_addr_nonce.mock_safe(move |_, _, _| {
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
    get_addr_nonce.mock_safe(move |_, _, _| {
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

// ─── T35.47: the recorded transaction at the bound of a stale round ─────────

/// What a read does at the bound of a stale round to a record of 5.
#[derive(Clone, Copy)]
enum Ends {
    /// A node returns the recorded transaction: the read goes on with 6, and the record is kept.
    Next,
    /// Enough nodes answer that they do not have it: the record is deleted, and the read goes on with this nonce.
    Dropped(u64),
    /// A node returns the recorded transaction and no answer is at or below the record: the error of that round,
    /// nothing is signed, and the record is kept.
    AheadError,
    /// Too few nodes answer the request for the recorded transaction: the error of that, nothing is signed, and
    /// the record is kept.
    TooFewError,
}

/// One row of the recorded transaction at the bound through a send, with a record of 5 whose transaction the nodes
/// know: the nodes, what each of them answers about that transaction, and what the send does.
struct TxRow {
    name: &'static str,
    nodes: Vec<Spec>,
    shows: Vec<Shows>,
    /// The answer that the lines of the stale round name: the highest answer not above the record, or the highest
    /// answer of a round with no answer at or below the record.
    reported: u64,
    /// Whether no answer is at or below the record: the first line is then the one of such a round.
    ahead: bool,
    /// The trusted node of the coin, as a request names it: the first of three nodes of three hosts, and the only
    /// trusted entry. Without one the coin has the policy of its test build, and every node is read.
    trusted: Option<&'static str>,
    ends: Ends,
    /// The hosts of the nodes of the broadcast; none when the read ends with an error.
    set: Vec<&'static str>,
    /// The nodes that are left out: the node as its line names it, its position, its answer and the number of
    /// hosts that report the nonce. The line of a read that goes on with the nonce after the recorded one names no
    /// number of hosts.
    left_out: Vec<(&'static str, usize, u64, Option<usize>)>,
}

#[test]
fn t35_47_the_rows_of_the_recorded_transaction_at_the_bound_through_a_send() {
    let capturing = install_log_capture();
    let three_hosts = |answers: [u64; 3]| {
        vec![
            node("http://n1.test", &answers[..1]),
            node("http://n2.test", &answers[1..2]),
            node("http://n3.test", &answers[2..]),
        ]
    };
    let rows = vec![
        TxRow {
            name: "every node returns the transaction as pending",
            nodes: three_hosts([5, 5, 5]),
            shows: vec![Shows::Pending; 3],
            reported: 5,
            ahead: false,
            trusted: None,
            ends: Ends::Next,
            set: vec!["n1.test", "n2.test", "n3.test"],
            left_out: vec![],
        },
        TxRow {
            name: "every node returns the transaction in a block",
            nodes: three_hosts([5, 5, 5]),
            shows: vec![Shows::Mined; 3],
            reported: 5,
            ahead: false,
            trusted: None,
            ends: Ends::Next,
            set: vec!["n1.test", "n2.test", "n3.test"],
            left_out: vec![],
        },
        TxRow {
            name: "one node of three returns it",
            nodes: three_hosts([5, 5, 5]),
            shows: vec![Shows::Nothing, Shows::Pending, Shows::Fails],
            reported: 5,
            ahead: false,
            trusted: None,
            ends: Ends::Next,
            set: vec!["n2.test"],
            left_out: vec![],
        },
        TxRow {
            name: "every node answers that it does not have it",
            nodes: three_hosts([5, 5, 5]),
            shows: vec![Shows::Nothing; 3],
            reported: 5,
            ahead: false,
            trusted: None,
            ends: Ends::Dropped(5),
            set: vec!["n1.test", "n2.test", "n3.test"],
            left_out: vec![],
        },
        TxRow {
            // A node whose request failed may hold the transaction: one "not found" of three does not drop it.
            name: "one node of three answers that it does not have it and the others do not answer",
            nodes: three_hosts([5, 5, 5]),
            shows: vec![Shows::Fails, Shows::Nothing, Shows::Fails],
            reported: 5,
            ahead: false,
            trusted: None,
            ends: Ends::TooFewError,
            set: vec![],
            left_out: vec![],
        },
        TxRow {
            name: "5 and 5 of two hosts: one answers that it does not have it, the request of the other fails",
            nodes: vec![node("http://n1.test", &[5]), node("http://n2.test", &[5])],
            shows: vec![Shows::Nothing, Shows::Fails],
            reported: 5,
            ahead: false,
            trusted: None,
            ends: Ends::TooFewError,
            set: vec![],
            left_out: vec![],
        },
        TxRow {
            name: "5, 5 and 5 of three hosts: two answer that they do not have it, the request of the third fails",
            nodes: three_hosts([5, 5, 5]),
            shows: vec![Shows::Nothing, Shows::Nothing, Shows::Fails],
            reported: 5,
            ahead: false,
            trusted: None,
            ends: Ends::Dropped(5),
            set: vec!["n1.test", "n2.test", "n3.test"],
            left_out: vec![],
        },
        TxRow {
            // Every node that answered the round answers that it does not have the transaction.
            name: "one host of two answers the round with 5 and does not have it, both requests of the other fail",
            nodes: vec![node("http://n1.test", &[5]), silent("http://n2.test")],
            shows: vec![Shows::Nothing, Shows::Fails],
            reported: 5,
            ahead: false,
            trusted: None,
            ends: Ends::Dropped(5),
            set: vec!["n1.test"],
            left_out: vec![],
        },
        TxRow {
            // The other hosts answer the next nonce and are no part of the read: the round of the trusted node
            // alone is stale, and its returned transaction gives the nonce after the record, sent to it alone.
            name: "a trusted node with 5 beside 6 and 6 of the others returns the transaction",
            nodes: three_hosts([5, 6, 6]),
            shows: vec![Shows::Pending, Shows::Nothing, Shows::Nothing],
            reported: 5,
            ahead: false,
            trusted: Some("http://n1.test"),
            ends: Ends::Next,
            set: vec!["n1.test"],
            left_out: vec![],
        },
        TxRow {
            // The other nodes return the transaction; they are not asked for it.
            name: "a trusted node with 5 beside 6 and 6 of the others answers that it does not have the transaction",
            nodes: three_hosts([5, 6, 6]),
            shows: vec![Shows::Nothing, Shows::Pending, Shows::Pending],
            reported: 5,
            ahead: false,
            trusted: Some("http://n1.test"),
            ends: Ends::Dropped(5),
            set: vec!["n1.test"],
            left_out: vec![],
        },
        TxRow {
            name: "the request of a trusted node with 5 fails, and the other nodes return the transaction",
            nodes: three_hosts([5, 6, 6]),
            shows: vec![Shows::Fails, Shows::Pending, Shows::Mined],
            reported: 5,
            ahead: false,
            trusted: Some("http://n1.test"),
            ends: Ends::TooFewError,
            set: vec![],
            left_out: vec![],
        },
        TxRow {
            name: "the request of a trusted node with 5 fails, and the other nodes answer that they do not have it",
            nodes: three_hosts([5, 6, 6]),
            shows: vec![Shows::Fails, Shows::Nothing, Shows::Nothing],
            reported: 5,
            ahead: false,
            trusted: Some("http://n1.test"),
            ends: Ends::TooFewError,
            set: vec![],
            left_out: vec![],
        },
        TxRow {
            // No node reports the nonce the read goes on with, so the line of the node of 9 names no host for it.
            name: "5, 5 and 9: the nodes of 5 return it, and the node of 9 is named",
            nodes: three_hosts([5, 5, 9]),
            shows: vec![Shows::Pending, Shows::Pending, Shows::Nothing],
            reported: 5,
            ahead: false,
            trusted: None,
            ends: Ends::Next,
            set: vec!["n1.test", "n2.test"],
            left_out: vec![("http://n3.test", 3, 9, None)],
        },
        TxRow {
            // A node that returns the transaction is a node of step 2, whatever it reports: it is not named.
            name: "5, 5 and 9: every node returns it, and no node is named",
            nodes: three_hosts([5, 5, 9]),
            shows: vec![Shows::Pending, Shows::Pending, Shows::Mined],
            reported: 5,
            ahead: false,
            trusted: None,
            ends: Ends::Next,
            set: vec!["n1.test", "n2.test", "n3.test"],
            left_out: vec![],
        },
        TxRow {
            name: "5, 5 and 9: none has it, and the node of 9 is named",
            nodes: three_hosts([5, 5, 9]),
            shows: vec![Shows::Nothing; 3],
            reported: 5,
            ahead: false,
            trusted: None,
            ends: Ends::Dropped(5),
            set: vec!["n1.test", "n2.test"],
            left_out: vec![("http://n3.test", 3, 9, Some(2))],
        },
        TxRow {
            name: "5, 5 and 9: the node of 9 alone returns it",
            nodes: three_hosts([5, 5, 9]),
            shows: vec![Shows::Nothing, Shows::Nothing, Shows::Mined],
            reported: 5,
            ahead: false,
            trusted: None,
            ends: Ends::Next,
            set: vec!["n3.test"],
            left_out: vec![],
        },
        TxRow {
            // No answer is at or below the record: the nonce after the recorded one would be below what the node
            // reports, and the answer of one host is not taken while the recorded transaction is alive.
            name: "a coin of one host that answers 9 and returns it",
            nodes: vec![node("http://n1.test", &[9])],
            shows: vec![Shows::Mined],
            reported: 9,
            ahead: true,
            trusted: None,
            ends: Ends::AheadError,
            set: vec![],
            left_out: vec![],
        },
        TxRow {
            name: "a coin of one host that answers 9 and does not have it",
            nodes: vec![node("http://n1.test", &[9])],
            shows: vec![Shows::Nothing],
            reported: 9,
            ahead: true,
            trusted: None,
            ends: Ends::Dropped(9),
            set: vec!["n1.test"],
            left_out: vec![],
        },
        TxRow {
            name: "9 from the one host of three that answers, which returns it",
            nodes: vec![
                node("http://n1.test", &[9]),
                silent("http://n2.test"),
                silent("http://n3.test"),
            ],
            shows: vec![Shows::Pending, Shows::Nothing, Shows::Fails],
            reported: 9,
            ahead: true,
            trusted: None,
            ends: Ends::AheadError,
            set: vec![],
            left_out: vec![],
        },
        TxRow {
            // Every node that answered the round answers that it does not have the transaction.
            name: "9 from the one host of three that answers, which does not have it",
            nodes: vec![
                node("http://n1.test", &[9]),
                silent("http://n2.test"),
                silent("http://n3.test"),
            ],
            shows: vec![Shows::Nothing, Shows::Fails, Shows::Fails],
            reported: 9,
            ahead: true,
            trusted: None,
            ends: Ends::Dropped(9),
            set: vec!["n1.test"],
            left_out: vec![],
        },
        TxRow {
            name: "7 and 9 of two hosts, and a node returns it",
            nodes: vec![node("http://n1.test", &[7]), node("http://n2.test", &[9])],
            shows: vec![Shows::Pending, Shows::Nothing],
            reported: 9,
            ahead: true,
            trusted: None,
            ends: Ends::AheadError,
            set: vec![],
            left_out: vec![],
        },
        TxRow {
            name: "7 and 9 of two hosts, and none has it",
            nodes: vec![node("http://n1.test", &[7]), node("http://n2.test", &[9])],
            shows: vec![Shows::Nothing, Shows::Nothing],
            reported: 9,
            ahead: true,
            trusted: None,
            ends: Ends::Dropped(9),
            set: vec!["n2.test"],
            left_out: vec![],
        },
    ];
    for row in rows {
        let name = row.name;
        let node_count = row.nodes.len();
        let nodes = Nodes::new(row.nodes);
        nodes.show(&row.shows);
        // Every node of the set refuses the transaction: each of them is seen to receive it, and the send writes no
        // record of its own.
        nodes.accepting.store(false, AtomicOrdering::SeqCst);
        let (ctx, coin) = eth_over(&nodes);
        let coin = match row.trusted {
            Some(node) => with_policy(coin, trusting(node)),
            None => coin,
        };
        let (coins_ctx, clock) = stepped(&ctx);
        let addr = coin.my_address;
        let hash = record_known_tx(&nodes, &coins_ctx, &coin, tx_count(5));
        let before = (
            lines_with(STALE).len(),
            lines_with(STALE_BOUND).len(),
            lines_with(LEFT_OUT).len(),
            lines_with(STALE_AHEAD).len(),
        );

        // The nonce the read goes on with, or the whole text of the error it ends with.
        let (expected, error) = match row.ends {
            Ends::Next => (Some(6), None),
            Ends::Dropped(nonce) => (Some(nonce), None),
            Ends::AheadError => (None, Some(ahead_bound_text(row.reported, addr, 5))),
            Ends::TooFewError => (None, Some(too_few_answers_text(hash, addr))),
        };
        let sent = send(&ctx, &coin);
        // A read that goes on ends with the refusal of the nodes; a read that ends with an error names it.
        let ended_as_the_row_says = match &error {
            Some(text) => ends_with_error(&sent, text),
            None => sent.is_err(),
        };
        assert_eq!((name, ended_as_the_row_says), (name, true));
        let set: Vec<(String, u64)> = match expected {
            Some(nonce) => row.set.iter().map(|host| ((*host).to_owned(), nonce)).collect(),
            None => vec![],
        };
        assert_eq!((name, row.set.is_empty()), (name, expected.is_none()));
        assert_eq!((name, nodes.take_sent()), (name, set));
        assert_eq!((name, clock.pauses()), (name, 30));
        assert_eq!((name, nodes.nonce_requests()), (name, 31));
        // Every node of the read was asked for the recorded transaction, once. Under a trusted node, which a row
        // names as its first node, the read is that node alone: no other node was asked for a nonce or for the
        // transaction.
        let tx_asked = nodes.take_tx_asked();
        if row.trusted.is_some() {
            assert_eq!((name, tx_asked), (name, vec![("n1.test".to_owned(), hash)]));
            assert_eq!((name, &nonce_requests_of(&nodes)[1..]), (name, &[0, 0][..]));
        } else {
            let asked_for: Vec<H256> = tx_asked.into_iter().map(|(_, hash)| hash).collect();
            assert_eq!((name, asked_for), (name, vec![hash; node_count]));
        }
        // The record is deleted only when the transaction is taken as dropped; it is kept with its nonce and hash.
        let record = (!matches!(row.ends, Ends::Dropped(_))).then_some((tx_count(5), hash));
        assert_eq!((name, recorded_tx(&coins_ctx, &coin)), (name, record));
        if capturing {
            // One first line, of the kind of the round; the line of the other kind is not written.
            let (mut stale, mut stale_ahead) = (vec![], vec![]);
            if row.ahead {
                stale_ahead.push(stale_ahead_line(row.reported, addr, 5));
            } else {
                stale.push(stale_line(row.reported, addr, 5));
            }
            assert_eq!((name, lines_with(STALE).split_off(before.0)), (name, stale));
            assert_eq!((name, lines_with(STALE_AHEAD).split_off(before.3)), (name, stale_ahead));
            // The line of the returned transaction belongs to the read that goes on with the nonce after the
            // recorded one, the line of the bound to the read that takes the transaction as dropped; a read that
            // ends with an error writes neither.
            let bound = match row.ends {
                Ends::Next => vec![returned_line(row.reported, addr, hash, 5, 6)],
                Ends::Dropped(nonce) => vec![stale_bound_line(nonce, addr)],
                Ends::AheadError | Ends::TooFewError => vec![],
            };
            assert_eq!((name, lines_with(STALE_BOUND).split_off(before.1)), (name, bound));
            let taken = expected.unwrap_or_default();
            let left_out: Vec<String> = row
                .left_out
                .iter()
                .map(|(node, position, reported, hosts)| match hosts {
                    Some(hosts) => left_out_line(node, *position, node_count, *reported, addr, taken, *hosts),
                    None => left_out_after_recorded_line(node, *position, node_count, *reported, addr, taken),
                })
                .collect();
            assert_eq!((name, lines_with(LEFT_OUT).split_off(before.2)), (name, left_out));
        }
    }
}

#[test]
fn t35_47_a_round_above_the_record_whose_transaction_a_node_returns_takes_no_nonce_read_after_read() {
    let capturing = install_log_capture();
    // The rounds that stay above a record of 5 to the bound: 7 and 9 of two hosts, and 9 from the one host of a
    // list of two that answers. The nodes refuse every transaction, so no send writes a record. Each round: its
    // name, its nodes, and the node of 9, which is the node of a read that takes the highest answer.
    let rounds = [
        (
            "7 and 9 of two hosts",
            vec![node("http://n1.test", &[7]), node("http://n2.test", &[9])],
            "n2.test",
        ),
        (
            "9 from the one host that answers",
            vec![node("http://n1.test", &[9]), silent("http://n2.test")],
            "n1.test",
        ),
    ];
    for (name, specs, node_of_9) in rounds {
        let nodes = Nodes::new(specs);
        nodes.accepting.store(false, AtomicOrdering::SeqCst);
        let (ctx, coin) = eth_over(&nodes);
        let (coins_ctx, clock) = stepped(&ctx);
        let addr = coin.my_address;
        let hash = record_known_tx(&nodes, &coins_ctx, &coin, tx_count(5));
        let kept = Some((tx_count(5), hash));
        let before = (
            lines_with(STALE).len(),
            lines_with(STALE_BOUND).len(),
            lines_with(LEFT_OUT).len(),
            lines_with(STALE_AHEAD).len(),
        );

        // The first node returns the recorded transaction: the error of the round, nothing is signed, and the
        // record is kept with the same nonce and the same hash.
        nodes.show(&[Shows::Mined, Shows::Nothing]);
        let text = ahead_bound_text(9, addr, 5);
        let first = send(&ctx, &coin);
        assert_eq!((name, ends_with_error(&first, &text)), (name, true));
        assert_eq!((name, nodes.take_sent()), (name, vec![]));
        assert_eq!((name, nodes.submitted.lock().unwrap().is_empty()), (name, true));
        assert_eq!((name, clock.pauses()), (name, 30));
        assert_eq!((name, nodes.take_tx_asked().len()), (name, 2));
        assert_eq!((name, recorded_tx(&coins_ctx, &coin)), (name, kept));

        // The record is kept, so the next read is stale again, and does the same after a wait of its own.
        let second = send(&ctx, &coin);
        assert_eq!((name, ends_with_error(&second, &text)), (name, true));
        assert_eq!((name, nodes.take_sent()), (name, vec![]));
        assert_eq!((name, clock.pauses()), (name, 60));
        assert_eq!((name, nodes.take_tx_asked().len()), (name, 2));
        assert_eq!((name, recorded_tx(&coins_ctx, &coin)), (name, kept));

        // No node answers the request for the transaction: the error of too few answers, and the record is kept.
        nodes.show(&[Shows::Fails, Shows::Fails]);
        let third = send(&ctx, &coin);
        let too_few = too_few_answers_text(hash, addr);
        assert_eq!((name, ends_with_error(&third, &too_few)), (name, true));
        assert_eq!((name, nodes.take_sent()), (name, vec![]));
        assert_eq!((name, clock.pauses()), (name, 90));
        assert_eq!((name, recorded_tx(&coins_ctx, &coin)), (name, kept));

        // Every node that answered the round answers that it does not have it: the record is deleted, and the
        // highest answer is taken.
        nodes.show(&[Shows::Nothing, Shows::Nothing]);
        nodes.take_tx_asked();
        assert_eq!((name, send(&ctx, &coin).is_err()), (name, true));
        assert_eq!((name, nodes.take_sent()), (name, vec![(node_of_9.to_owned(), 9)]));
        assert_eq!((name, clock.pauses()), (name, 120));
        assert_eq!((name, nodes.take_tx_asked().len()), (name, 2));
        assert_eq!((name, recorded_tx(&coins_ctx, &coin)), (name, None));

        // Without a record the highest answer is the nonce at once.
        assert_eq!((name, send(&ctx, &coin).is_err()), (name, true));
        assert_eq!((name, nodes.take_sent()), (name, vec![(node_of_9.to_owned(), 9)]));
        assert_eq!((name, clock.pauses()), (name, 120));
        assert_eq!((name, nodes.take_tx_asked().len()), (name, 0));
        if capturing {
            // Each of the four stale reads wrote its first line once; only the read that took a nonce wrote the
            // line of the bound. No line of a round with an answer at or below the record, and no node left out.
            let first_lines = vec![stale_ahead_line(9, addr, 5); 4];
            assert_eq!((name, lines_with(STALE_AHEAD).split_off(before.3)), (name, first_lines));
            assert_eq!((name, lines_with(STALE).split_off(before.0)), (name, vec![]));
            let bound = vec![stale_bound_line(9, addr)];
            assert_eq!((name, lines_with(STALE_BOUND).split_off(before.1)), (name, bound));
            assert_eq!((name, lines_with(LEFT_OUT).split_off(before.2)), (name, vec![]));
        }
    }
}

#[test]
fn t35_47_nodes_that_do_not_answer_end_the_read_with_an_error_and_the_record_is_kept() {
    let capturing = install_log_capture();
    let nodes = Nodes::new(vec![
        node("http://n1.test", &[5]),
        node("http://n2.test", &[5]),
        node("http://n3.test", &[5]),
    ]);
    nodes.show(&[Shows::Fails; 3]);
    nodes.accepting.store(false, AtomicOrdering::SeqCst);
    let (ctx, coin) = eth_over(&nodes);
    let (coins_ctx, clock) = stepped(&ctx);
    let hash = record_known_tx(&nodes, &coins_ctx, &coin, tx_count(5));
    let before = lines_with(STALE_BOUND).len();

    // No node answers the request for the recorded transaction: the send ends with the error of too few answers.
    let unanswered = send(&ctx, &coin);
    let text = too_few_answers_text(hash, coin.my_address);
    assert!(
        ends_with_error(&unanswered, &text),
        "the send did not end with the error of the read"
    );
    assert_eq!(nodes.take_sent(), vec![], "a node got a transaction");
    assert!(
        nodes.submitted.lock().unwrap().is_empty(),
        "a transaction was submitted"
    );
    assert_eq!(clock.pauses(), 30);
    assert_eq!(nodes.take_tx_asked().len(), 3);
    assert_eq!(recorded_tx(&coins_ctx, &coin), Some((5.into(), hash)));
    if capturing {
        assert!(
            lines_with(STALE_BOUND).split_off(before).is_empty(),
            "a line of the bound was written"
        );
    }

    // The record is kept: the next send waits on the stale round again, and takes the next nonce at its bound when
    // a node returns the transaction.
    nodes.show(&[Shows::Nothing, Shows::Fails, Shows::Pending]);
    assert!(send(&ctx, &coin).is_err(), "the nodes refuse every transaction");
    assert_eq!(nodes.take_sent(), vec![("n3.test".to_owned(), 6)]);
    assert_eq!(clock.pauses(), 60);
    assert_eq!(recorded_tx(&coins_ctx, &coin), Some((5.into(), hash)));
}

#[test]
fn t35_47_two_sends_in_a_row_to_nodes_that_stay_stale_take_the_nonce_after_the_one_before() {
    let capturing = install_log_capture();
    // The nodes go on reporting 5, and each of them returns every transaction that was accepted.
    let nodes = Nodes::new(vec![
        node("http://n1.test", &[5]),
        node("http://n2.test", &[5]),
        node("http://n3.test", &[5]),
    ]);
    nodes.show(&[Shows::Pending; 3]);
    let (ctx, coin) = eth_over(&nodes);
    let (coins_ctx, clock) = stepped(&ctx);
    let addr = coin.my_address;
    let hash = record_known_tx(&nodes, &coins_ctx, &coin, tx_count(5));
    let before = lines_with(STALE_BOUND).len();
    // Whether a node got a transaction, and every transaction a node got has the count `nonce`. A broadcast ends
    // with the first node that accepts it, so not every node of the set is seen to receive it.
    let only_sent = |nonce: u64| {
        let sent = nodes.take_sent();
        !sent.is_empty() && sent.iter().all(|(_, sent_nonce)| *sent_nonce == nonce)
    };

    // The first send: 30 pauses on the stale round, the nonce after the recorded one, and 30 pauses of its polls.
    let first = send(&ctx, &coin).unwrap();
    assert_eq!(first.nonce, U256::from(6));
    assert!(only_sent(6), "no node got the transaction, or one of another nonce");
    assert_eq!(nodes.take_tx_asked().len(), 3);
    assert_eq!(clock.pauses(), 60);
    // The send records its own transaction: its nonce and its hash.
    assert_eq!(recorded_tx(&coins_ctx, &coin), Some((6.into(), first.tx_hash())));

    // The second send is asked about the transaction of the first one, and takes the nonce after it.
    let second = send(&ctx, &coin).unwrap();
    assert_eq!(second.nonce, U256::from(7));
    assert!(only_sent(7), "no node got the transaction, or one of another nonce");
    let asked_for: Vec<H256> = nodes.take_tx_asked().into_iter().map(|(_, hash)| hash).collect();
    assert_eq!(asked_for, vec![first.tx_hash(); 3]);
    assert_eq!(clock.pauses(), 120);
    assert_eq!(recorded_tx(&coins_ctx, &coin), Some((7.into(), second.tx_hash())));
    if capturing {
        assert_eq!(lines_with(STALE_BOUND).split_off(before), vec![
            returned_line(5, addr, hash, 5, 6),
            returned_line(5, addr, first.tx_hash(), 6, 7),
        ]);
    }
}

#[test]
fn t35_47_a_record_of_the_raw_submission_holds_its_hash_and_each_site_asks_for_it_at_the_bound() {
    let capturing = install_log_capture();
    mock_withdraw_balance();
    for site in SITES {
        let nodes = Nodes::new(vec![
            node("http://n1.test", &[5]),
            node("http://n2.test", &[5]),
            node("http://n3.test", &[5]),
        ]);
        let (ctx, coin) = eth_over(&nodes);
        let (coins_ctx, clock) = stepped(&ctx);
        let addr = coin.my_address;
        let before = lines_with(STALE_BOUND).len();

        // The raw submission records the hash of the raw transaction, which is not the text the node answered.
        let tx = signed_tx_of(&own_key(&coin), tx_count(5));
        let hash = tx.tx_hash();
        assert_ne!(format!("{hash:#x}"), TX_HASH);
        assert_eq!((site, submit(&coin, &rlp::encode(&tx), true)), (site, taken()));
        let record = Some((tx_count(5), hash));
        assert_eq!((site, recorded_tx(&coins_ctx, &coin)), (site, record));

        // No node answers the request for it: the site fails with the error of the read, and the record is kept.
        nodes.show(&[Shows::Fails; 3]);
        let unanswered = built_nonce(site, &ctx, &coin, BUILD_NONCE_STEP_LIMIT_S);
        let names_the_transaction = unanswered.is_err_and(|text| text.contains(&too_few_answers_text(hash, addr)));
        assert_eq!((site, names_the_transaction), (site, true));
        assert_eq!((site, clock.pauses()), (site, 30));
        assert_eq!((site, recorded_tx(&coins_ctx, &coin)), (site, record));

        // One node returns it: the site takes the nonce after it, and the record is kept.
        nodes.show(&[Shows::Nothing, Shows::Mined, Shows::Fails]);
        nodes.take_tx_asked();
        let nonce = built_nonce(site, &ctx, &coin, BUILD_NONCE_STEP_LIMIT_S);
        assert_eq!((site, nonce), (site, Ok(6)));
        assert_eq!((site, clock.pauses()), (site, 60));
        let asked_for: Vec<H256> = nodes.take_tx_asked().into_iter().map(|(_, hash)| hash).collect();
        assert_eq!((site, asked_for), (site, vec![hash; 3]));
        assert_eq!((site, recorded_tx(&coins_ctx, &coin)), (site, record));

        // No node has it: the site takes the recorded nonce again, and the record is deleted.
        nodes.show(&[Shows::Nothing; 3]);
        let nonce = built_nonce(site, &ctx, &coin, BUILD_NONCE_STEP_LIMIT_S);
        assert_eq!((site, nonce), (site, Ok(5)));
        assert_eq!((site, clock.pauses()), (site, 90));
        assert_eq!((site, recorded_tx(&coins_ctx, &coin)), (site, None));
        assert_eq!((site, nodes.take_sent()), (site, vec![]));
        if capturing {
            let lines = vec![returned_line(5, addr, hash, 5, 6), stale_bound_line(5, addr)];
            assert_eq!((site, lines_with(STALE_BOUND).split_off(before)), (site, lines));
        }
    }
}

#[test]
fn t35_47_the_second_broadcast_of_a_kept_payment_records_its_hash() {
    let nodes = Nodes::new(vec![node("http://n1.test", &[5])]);
    let (ctx, coin) = eth_over(&nodes);
    let coins_ctx = CoinsContext::from_ctx(&ctx).unwrap();
    let kept = signed_tx_of(&own_key(&coin), tx_count(5));

    let answer = block_on(coin.rebroadcast_kept_payment(&kept, crate::KeptTransactionKind::Payment));
    assert!(
        answer == crate::PaymentRebroadcast::Held,
        "no node took the transaction"
    );
    assert_eq!(recorded_tx(&coins_ctx, &coin), Some((5.into(), kept.tx_hash())));
}

#[test]
fn t35_47_the_record_keeps_the_hash_of_its_highest_nonce() {
    let records = AcceptedNonces::default();
    let (chain, addr) = (NonceChain::Id(1), Address::from_slice(&[1; 20]));
    let hash_of = H256::from_low_u64_be;
    let kept = |nonce: u64, hash: H256| {
        Some(AcceptedTx {
            nonce: tx_count(nonce),
            hash,
        })
    };
    assert_eq!(records.recorded_tx(&chain, addr), None);

    records.record(&chain, addr, tx_count(5), hash_of(1));
    assert_eq!(records.recorded_tx(&chain, addr), kept(5, hash_of(1)));
    // A lower nonce and the same nonce do not replace the record.
    records.record(&chain, addr, tx_count(4), hash_of(2));
    records.record(&chain, addr, tx_count(5), hash_of(3));
    assert_eq!(records.recorded_tx(&chain, addr), kept(5, hash_of(1)));
    // A higher nonce replaces it with its hash.
    records.record(&chain, addr, tx_count(6), hash_of(4));
    assert_eq!(records.recorded_tx(&chain, addr), kept(6, hash_of(4)));
    assert_eq!(records.recorded(&chain, addr), Some(tx_count(6)));
}
