//! The legacy EVM swap reads under the swap-evidence rule (CRD ch.51 §51.6G R100, T42, T43).
//!
//! Every node is played by the stub sender of the transport tests, so nothing reaches a network. Each node has its
//! own script (tip, chain time, the contract's state of the payment by block, the claim or refund log), which a test
//! may change between two attempts. The coin's failover provider is a stub too, and no agreed read may reach it.

use super::alloy_compat::transport::test_support::{captured_log_lines, error_body, install_log_capture, result_body,
                                                   stub_provider, Call, Reply, StubSender};
use super::eth_tests::eth_coin_for_test_with_providers;
use super::*;
use crate::swap_evidence::{is_undetermined, swap_evidence_policy_from};
use crate::{CanRefundHtlc, SwapEvidencePolicy};
use common::block_on;
use crypto::secret_hash_algo::SecretHashAlgo;

// The log search of a node asked on its own (CRD ch.17 T17.8.14 to T17.8.18), over the fixtures of this file.
#[path = "eth_agreed_spend_scan_tests.rs"] mod agreed_spend_scan;
// Which nodes of the coin count (CRD ch.51 R100, status note of 2026-12-16), over the fixtures of this file.
#[path = "eth_evidence_nodes_tests.rs"] mod evidence_nodes;
// Hosts that can read the swap history (CRD ch.51, status note of 2026-12-19; T82), over the fixtures of this file.
#[path = "eth_able_hosts_tests.rs"] mod able_hosts;
// An EVM refund that the contract shows without a log (CRD ch.51 T81), over the fixtures of this file.
#[path = "eth_refund_without_log_tests.rs"]
mod refund_without_log;

const A: &str = "http://a.example:8545";
/// A second port of the host of [`A`].
const A2: &str = "http://a.example:9545";
const B: &str = "http://b.example:8545";
const C: &str = "http://c.example:8545";
const FAILOVER: &str = "http://failover.example:8545";

const TIME_LOCK: u32 = 1_700_000_000;
const SECRET: [u8; 32] = [0x44; 32];
const OTHER_SECRET: [u8; 32] = [0x45; 32];
const COIN_KEY: &str = "809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f";

/// The timestamp of every node's latest block unless a test sets another.
const TIP_TIME: u64 = 1_700_000_000;

const SENT: u8 = 1;
const SPENT: u8 = 2;
const REFUNDED: u8 = 3;

fn secret_hash() -> Vec<u8> { SecretHashAlgo::DHASH160.hash_secret(&SECRET) }

fn paid_wei() -> U256 { U256::from(1_000_000_000_000_000_000u64) }

/// The log of a claim or a refund as a node serves it.
#[derive(Clone)]
struct Spend {
    event: &'static str,
    block: u64,
    tx: SignedEthTx,
    data: Vec<u8>,
}

/// What one node answers.
#[derive(Clone, Default)]
struct Node {
    /// The node refuses every connection.
    down: bool,
    tip: u64,
    /// The timestamp of the node's latest block.
    timestamp: u64,
    /// `(from block, state)`: the contract's state of the payment from that block on; uninitialized before.
    states: Vec<(u64, u8)>,
    spend: Option<Spend>,
    /// Whether the node returns the payment transaction.
    knows_payment: bool,
    /// The block and the success of the receipt the node returns for the transaction whose receipt is asked, when
    /// it has one.
    receipt: Option<(u64, bool)>,
    /// The block of the `PaymentSent` log of the payment, when the node serves one.
    payment_event: Option<u64>,
    /// The transaction count the node reports for the payment's sender: the account's next unused nonce.
    sender_count: U256,
    /// What the node answers when it is sent a transaction. A node without an answer must not be sent one.
    send: Option<SendAnswer>,
    /// The payment hash the contract stores for the payment, the first value of `payments(id)`.
    stored_hash: [u8; 20],
}

/// What a node answers to `eth_sendRawTransaction`.
#[derive(Clone, Copy)]
enum SendAnswer {
    /// The node accepts the transaction.
    Accepts,
    /// The node answers a JSON-RPC error with this message, under the code -32000.
    Error(&'static str),
    /// The node answers a JSON-RPC error with this code and this message.
    ErrorCode(i64, &'static str),
    /// The request to the node fails before an answer.
    NoAnswer,
}

#[derive(Default)]
struct World {
    nodes: Mutex<HashMap<String, Node>>,
    payment: Mutex<Option<SignedEthTx>>,
    /// `(host, method, params)` of every request, in arrival order.
    seen: Mutex<Vec<(String, String, Json)>>,
    /// The host whose script the coin's failover provider follows. While `None`, the failover provider fails every
    /// request: no agreed read may reach it.
    failover: Mutex<Option<String>>,
    /// The hosts that answer every `eth_getLogs` with the error -32005 "limit exceeded", whatever its range.
    refuses_logs: Mutex<Vec<String>>,
    /// Answers a request in place of the node's script when it returns a reply; the request is noted in `seen`
    /// first.
    hook: Mutex<Option<AnswerHook>>,
    /// The hosts that serve the filter methods (CRD ch.17, status note of 2026-12-21 after R17.8.2); the others
    /// answer them with -32601 "Method not found".
    serves_filters: Mutex<Vec<String>>,
    /// The filters the nodes have installed, by id, each with the filter object of its `eth_newFilter`.
    filters: Mutex<HashMap<String, Json>>,
    /// The number of the last filter id handed out.
    last_filter: AtomicU64,
}

type AnswerHook = Arc<dyn Fn(&Call) -> Option<Reply> + Send + Sync>;

fn event_topic(event: &str) -> String {
    let signature = match SWAP_CONTRACT.event(event) {
        Ok(event) => event.signature(),
        // An event of the version 2 taker contract.
        Err(_) => TAKER_SWAP_V2.event(event).unwrap().signature(),
    };
    format!("{:#x}", signature)
}

/// The `eth_getTransactionReceipt` result of the transaction `tx`, mined in `block`.
fn rpc_receipt(tx: &SignedEthTx, block: u64, succeeded: bool) -> Json {
    json!({
        "type": "0x0",
        "status": if succeeded { "0x1" } else { "0x0" },
        "cumulativeGasUsed": "0x5208",
        "logs": [],
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "transactionHash": format!("{:#x}", tx.tx_hash()),
        "transactionIndex": "0x0",
        "blockHash": format!("0x{}", "22".repeat(32)),
        "blockNumber": format!("{:#x}", block),
        "gasUsed": "0x5208",
        "effectiveGasPrice": "0x3b9aca00",
        "from": format!("{:#x}", tx.sender()),
        "to": format!("{:#x}", tx.sender()),
        "contractAddress": Json::Null,
    })
}

/// The `eth_getTransactionByHash` result a node reports for a legacy transaction.
fn rpc_tx(tx: &SignedEthTx) -> Json {
    let to = match &tx.action {
        Action::Call(addr) => json!(format!("{:#x}", addr)),
        Action::Create => Json::Null,
    };
    let gas_price = tx.gas_price().expect("a legacy transaction");
    json!({
        "type": "0x0",
        "hash": format!("{:#x}", tx.tx_hash()),
        "nonce": format!("{:#x}", tx.nonce),
        "blockHash": format!("0x{}", "22".repeat(32)),
        "blockNumber": "0x5a",
        "transactionIndex": "0x0",
        "from": format!("{:#x}", tx.sender()),
        "to": to,
        "value": format!("{:#x}", tx.value),
        "gas": format!("{:#x}", tx.gas),
        "gasPrice": format!("{:#x}", gas_price),
        "input": format!("0x{}", hex::encode(&tx.data)),
        "v": format!("{:#x}", tx.v),
        "r": format!("{:#x}", tx.r),
        "s": format!("{:#x}", tx.s),
    })
}

/// The `eth_getBlockByNumber` result of an empty block with the given height and timestamp.
pub(super) fn rpc_block(number: u64, timestamp: u64) -> Json {
    json!({
        "hash": format!("0x{}", "11".repeat(32)),
        "parentHash": format!("0x{}", "22".repeat(32)),
        "sha3Uncles": format!("0x{}", "33".repeat(32)),
        "miner": format!("0x{}", "00".repeat(20)),
        "stateRoot": format!("0x{}", "44".repeat(32)),
        "transactionsRoot": format!("0x{}", "55".repeat(32)),
        "receiptsRoot": format!("0x{}", "66".repeat(32)),
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "difficulty": "0x0",
        "number": format!("{:#x}", number),
        "gasLimit": "0x1c9c380",
        "gasUsed": "0x0",
        "timestamp": format!("{:#x}", timestamp),
        "extraData": "0x",
        "mixHash": format!("0x{}", "77".repeat(32)),
        "nonce": "0x0000000000000000",
        "transactions": [],
        "uncles": [],
    })
}

fn block_of(value: &Json) -> u64 { u64::from_str_radix(value.as_str().unwrap().trim_start_matches("0x"), 16).unwrap() }

fn answer(world: &World, call: &Call) -> Reply {
    // The failover provider follows the script of the node a test chose for it.
    let host = if call.host == host_of(FAILOVER) {
        match world.failover.lock().unwrap().clone() {
            Some(host) => host,
            None => return Reply::Fail("the failover provider must not be asked".to_owned()),
        }
    } else {
        call.host.clone()
    };
    let params = call.request["params"].clone();
    world
        .seen
        .lock()
        .unwrap()
        .push((call.host.clone(), call.method.clone(), params.clone()));
    let hook = world.hook.lock().unwrap().clone();
    if let Some(reply) = hook.and_then(|hook| hook(call)) {
        return reply;
    }
    scripted_answer(world, call, &host, false)
}

/// What the node `host` answers to `call` by its script; `via_filter`: the log request of a filter, which a node that
/// refuses `eth_getLogs` serves.
fn scripted_answer(world: &World, call: &Call, host: &str, via_filter: bool) -> Reply {
    let params = call.request["params"].clone();
    let node = match world.nodes.lock().unwrap().get(host) {
        Some(node) => node.clone(),
        None => panic!("no script for the node {}", host),
    };
    if node.down {
        return Reply::Fail("connection refused".to_owned());
    }
    if call.method.contains("Filter") {
        if !world
            .serves_filters
            .lock()
            .unwrap()
            .iter()
            .any(|serving| serving == host)
        {
            return Reply::Body(error_body(&call.request, -32601, "Method not found"));
        }
        let result = match call.method.as_str() {
            "eth_newFilter" => {
                let id = format!("{:#034x}", world.last_filter.fetch_add(1, AtomicOrdering::SeqCst) + 1);
                world.filters.lock().unwrap().insert(id.clone(), params[0].clone());
                json!(id)
            },
            "eth_getFilterLogs" => {
                let filter = world.filters.lock().unwrap().get(params[0].as_str().unwrap()).cloned();
                let Some(filter) = filter else {
                    return Reply::Body(error_body(&call.request, -32000, "filter not found"));
                };
                let mut request = call.request.clone();
                request["method"] = json!("eth_getLogs");
                request["params"] = json!([filter]);
                let logs_call = Call {
                    uri: call.uri.clone(),
                    host: call.host.clone(),
                    method: "eth_getLogs".to_owned(),
                    request,
                };
                return scripted_answer(world, &logs_call, host, true);
            },
            "eth_uninstallFilter" => json!(world
                .filters
                .lock()
                .unwrap()
                .remove(params[0].as_str().unwrap())
                .is_some()),
            other => panic!("the scripted node does not serve `{other}`"),
        };
        return Reply::Body(result_body(&call.request, &result.to_string()));
    }
    let payment = world.payment.lock().unwrap().clone().expect("the payment is set");
    if call.method == "eth_sendRawTransaction" {
        // Only the signed bytes of the payment are ever sent to a node.
        let kept_bytes = format!("0x{}", hex::encode(rlp::encode(&payment)));
        assert_eq!(
            params[0],
            json!(kept_bytes),
            "other bytes than those of the payment were sent"
        );
        return match node.send {
            Some(SendAnswer::Accepts) => {
                let hash = json!(format!("{:#x}", payment.tx_hash())).to_string();
                Reply::Body(result_body(&call.request, &hash))
            },
            Some(SendAnswer::Error(message)) => Reply::Body(error_body(&call.request, -32000, message)),
            Some(SendAnswer::ErrorCode(code, message)) => Reply::Body(error_body(&call.request, code, message)),
            Some(SendAnswer::NoAnswer) => Reply::Fail("connection refused".to_owned()),
            None => panic!("the scripted node was sent a transaction"),
        };
    }
    let result = match call.method.as_str() {
        "eth_call" => {
            // The failover provider reads the state at `latest`; a directed read names the block.
            let block = if params[1] == json!("latest") {
                node.tip
            } else {
                block_of(&params[1])
            };
            if block > node.tip {
                return Reply::Body(error_body(&call.request, -32000, "header not found"));
            }
            let state = node
                .states
                .iter()
                .rev()
                .find(|(from, _)| *from <= block)
                .map_or(0, |(_, state)| *state);
            // `payments(id)` returns (bytes20 paymentHash, uint64 lockTime, uint8 state): three words. The version 2
            // taker contract's `takerPayments(id)` returns four, the state last.
            let requested = params[0]["data"]
                .as_str()
                .or_else(|| params[0]["input"].as_str())
                .unwrap_or("");
            let taker_getter = hex::encode(TAKER_SWAP_V2.function("takerPayments").unwrap().short_signature());
            let words = if requested.trim_start_matches("0x").starts_with(&taker_getter) {
                4
            } else {
                3
            };
            // The stored payment hash of a payment the contract holds, a `bytes20` left-aligned in the first word of
            // `payments(id)`: all zeros unless a test gives the node one.
            if words == 3 && state != 0 {
                json!(format!(
                    "0x{}{}{}{:02x}",
                    hex::encode(node.stored_hash),
                    "00".repeat(12),
                    "00".repeat(32 * (words - 1) - 1),
                    state
                ))
            } else {
                json!(format!("0x{}{:02x}", "00".repeat(32 * words - 1), state))
            }
        },
        "eth_getTransactionByHash" => {
            let asked = params[0].as_str().unwrap();
            match &node.spend {
                _ if node.knows_payment && asked == format!("{:#x}", payment.tx_hash()) => rpc_tx(&payment),
                Some(spend) if asked == format!("{:#x}", spend.tx.tx_hash()) => rpc_tx(&spend.tx),
                _ => Json::Null,
            }
        },
        // The node has no receipt of the payment unless a test gives it one: the log search then starts at the
        // caller's start block.
        "eth_getTransactionReceipt" => match node.receipt {
            Some((block, succeeded)) => rpc_receipt(&payment, block, succeeded),
            None => Json::Null,
        },
        "eth_getLogs" => {
            if !via_filter
                && world
                    .refuses_logs
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|refusing| refusing == host)
            {
                return Reply::Body(error_body(&call.request, -32005, "limit exceeded"));
            }
            let filter = &params[0];
            let (from, to) = (block_of(&filter["fromBlock"]), block_of(&filter["toBlock"]));
            let asked_topic = filter["topics"][0].to_string();
            match &node.spend {
                // The `PaymentSent` log of the payment: its data starts with the payment id, the first argument of
                // the payment call.
                _ if asked_topic.contains(&event_topic("PaymentSent")) => match node.payment_event {
                    Some(block) if (from..=to).contains(&block) && block <= node.tip => json!([{
                        "address": filter["address"],
                        "topics": [event_topic("PaymentSent")],
                        "data": format!("0x{}", hex::encode(&payment.data[4..36])),
                        "blockHash": format!("0x{}", "22".repeat(32)),
                        "blockNumber": format!("{:#x}", block),
                        "transactionHash": format!("{:#x}", payment.tx_hash()),
                        "transactionIndex": "0x0",
                        "logIndex": "0x0",
                        "removed": false,
                    }]),
                    _ => json!([]),
                },
                Some(spend)
                    if asked_topic.contains(&event_topic(spend.event))
                        && (from..=to).contains(&spend.block)
                        && spend.block <= node.tip =>
                {
                    json!([{
                        "address": format!("{:#x}", Address::from_str("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap()),
                        "topics": [event_topic(spend.event)],
                        "data": format!("0x{}", hex::encode(&spend.data)),
                        "blockHash": format!("0x{}", "22".repeat(32)),
                        "blockNumber": format!("{:#x}", spend.block),
                        "transactionHash": format!("{:#x}", spend.tx.tx_hash()),
                        "transactionIndex": "0x0",
                        "logIndex": "0x0",
                        "removed": false,
                    }])
                },
                _ => json!([]),
            }
        },
        "eth_getBlockByNumber" => {
            assert_eq!(params[0], json!("latest"), "only the latest block is read");
            rpc_block(node.tip, node.timestamp)
        },
        // The transaction count of the payment's sender, at the block a directed read names, at `latest`, or, for the
        // look at the nonce before a second broadcast, at `pending`.
        "eth_getTransactionCount" => {
            let asked = params[0].as_str().unwrap().to_ascii_lowercase();
            assert_eq!(
                asked,
                format!("{:#x}", payment.sender()),
                "the count of another account was asked"
            );
            let names_a_block = params[1] != json!("latest") && params[1] != json!("pending");
            if names_a_block && block_of(&params[1]) > node.tip {
                return Reply::Body(error_body(&call.request, -32000, "header not found"));
            }
            json!(format!("{:#x}", node.sender_count))
        },
        // The readiness probe before a swap starts.
        "eth_blockNumber" => json!(format!("{:#x}", node.tip)),
        // The check of a node.
        "eth_chainId" => json!("0x1"),
        "web3_clientVersion" => json!("Geth/v1"),
        other => panic!("the scripted node does not serve `{other}`"),
    };
    Reply::Body(result_body(&call.request, &result.to_string()))
}

struct Fixture {
    _ctx: MmArc,
    coin: EthCoin,
    world: Arc<World>,
    failover: StubSender,
    payment: SignedEthTx,
    id: Vec<u8>,
    time_lock: u32,
}

fn host_of(url: &str) -> String { url.parse::<http::Uri>().unwrap().host().unwrap().to_owned() }

fn urls_of(urls: &[&str]) -> Vec<String> { urls.iter().map(|url| (*url).to_owned()).collect() }

/// The policy activation computes over `urls` with no `swap_evidence_node`.
fn listed(urls: &[&str]) -> SwapEvidencePolicy { swap_evidence_policy_from("ETH", None, &urls_of(urls)).unwrap() }

/// The policy activation computes over `urls` with `swap_evidence_node` set to `field`.
fn trusting(field: &str, urls: &[&str]) -> SwapEvidencePolicy {
    swap_evidence_policy_from("ETH", Some(field), &urls_of(urls)).unwrap()
}

/// The account nonce of the next test transaction. No test depends on a particular value: each transaction only
/// gets a nonce of its own.
static NEXT_NONCE: AtomicU64 = AtomicU64::new(1);

fn next_nonce() -> U256 { NEXT_NONCE.fetch_add(1, AtomicOrdering::Relaxed).into() }

fn sign(coin: &EthCoin, value: U256, data: Vec<u8>) -> SignedEthTx {
    coin.sign_tx_for_send(UnSignedEthTx {
        nonce: next_nonce(),
        value,
        action: Action::Call(coin.swap_contract_address),
        data,
        gas: 200_000.into(),
        gas_price: 1_000_000_000u64.into(),
    })
    .unwrap()
}

impl Fixture {
    /// An ETH coin over the nodes `urls` with `policy`. Every node starts at tip 100 with the payment sent in
    /// block 90 and known by its hash.
    fn eth(urls: &[&str], policy: SwapEvidencePolicy) -> Fixture {
        Fixture::new(EthCoinType::Eth, urls, policy, TIME_LOCK)
    }

    fn new(coin_type: EthCoinType, urls: &[&str], policy: SwapEvidencePolicy, time_lock: u32) -> Fixture {
        let world = Arc::new(World::default());
        let instances = urls
            .iter()
            .map(|url| {
                let world = world.clone();
                let (web3, _) = stub_provider(&[*url], 10., move |call| answer(&world, call));
                ((*url).to_owned(), web3)
            })
            .collect();
        let instances = Web3Instance::list_for_test(instances);
        for url in urls {
            world.nodes.lock().unwrap().insert(host_of(url), Node {
                down: false,
                tip: 100,
                timestamp: TIP_TIME,
                states: vec![(90, SENT)],
                spend: None,
                knows_payment: true,
                receipt: None,
                payment_event: None,
                sender_count: U256::zero(),
                send: None,
                stored_hash: [0; 20],
            });
        }
        let failover_world = world.clone();
        let (web3, failover) = stub_provider(&[FAILOVER], 10., move |call| answer(&failover_world, call));
        let token_addr = match &coin_type {
            EthCoinType::Erc20 { token_addr, .. } => Some(*token_addr),
            _ => None,
        };
        let (ctx, mut coin) = eth_coin_for_test_with_providers(
            coin_type,
            web3,
            instances,
            None,
            mm2_net_config::SUPPORTED_NETIDS[0],
            18,
        );
        Arc::get_mut(&mut coin.0)
            .expect("the coin is not shared yet")
            .swap_evidence = policy;

        let id = coin.etomic_swap_id(time_lock, &secret_hash());
        let payment = match token_addr {
            None => {
                let data = SWAP_CONTRACT
                    .function("ethPayment")
                    .unwrap()
                    .encode_input(&[
                        Token::FixedBytes(id.clone()),
                        Token::Address(coin.my_address),
                        Token::FixedBytes(secret_hash()),
                        Token::Uint(U256::from(time_lock)),
                    ])
                    .unwrap();
                sign(&coin, paid_wei(), data)
            },
            Some(token_addr) => {
                let data = SWAP_CONTRACT
                    .function("erc20Payment")
                    .unwrap()
                    .encode_input(&[
                        Token::FixedBytes(id.clone()),
                        Token::Uint(paid_wei()),
                        Token::Address(token_addr),
                        Token::Address(coin.my_address),
                        Token::FixedBytes(secret_hash()),
                        Token::Uint(U256::from(time_lock)),
                    ])
                    .unwrap();
                sign(&coin, 0.into(), data)
            },
        };
        *world.payment.lock().unwrap() = Some(payment.clone());
        Fixture {
            _ctx: ctx,
            coin,
            world,
            failover,
            payment,
            id,
            time_lock,
        }
    }

    /// Changes the script of the node `url`.
    fn set(&self, url: &str, change: impl FnOnce(&mut Node)) {
        let mut nodes = self.world.nodes.lock().unwrap();
        change(nodes.get_mut(&host_of(url)).expect("a node of the fixture"));
    }

    /// A claim of the payment with `secret`, as a log in `block`.
    fn claim(&self, secret: &[u8; 32], block: u64) -> Spend {
        let data = SWAP_CONTRACT
            .function("receiverSpend")
            .unwrap()
            .encode_input(&[
                Token::FixedBytes(self.id.clone()),
                Token::Uint(paid_wei()),
                Token::FixedBytes(secret.to_vec()),
                Token::Address(Address::zero()),
                Token::Address(self.coin.my_address),
            ])
            .unwrap();
        Spend {
            event: "ReceiverSpent",
            block,
            tx: sign(&self.coin, 0.into(), data),
            data: [self.id.as_slice(), &secret[..]].concat(),
        }
    }

    /// A refund of the payment, as a log in `block`.
    fn refund(&self, block: u64) -> Spend {
        let data = SWAP_CONTRACT
            .function("senderRefund")
            .unwrap()
            .encode_input(&[
                Token::FixedBytes(self.id.clone()),
                Token::Uint(paid_wei()),
                Token::FixedBytes(secret_hash()),
                Token::Address(Address::zero()),
                Token::Address(self.coin.my_address),
            ])
            .unwrap();
        Spend {
            event: "SenderRefunded",
            block,
            tx: sign(&self.coin, 0.into(), data),
            data: self.id.clone(),
        }
    }

    /// The node `url` shows `spend` from the spend's block on, with the contract's state `state`.
    fn spent_on(&self, url: &str, state: u8, spend: &Spend) {
        let spend = spend.clone();
        self.set(url, move |node| {
            node.states.push((spend.block, state));
            node.spend = Some(spend);
        });
    }

    /// The methods the node `url` was asked, in arrival order.
    fn asked(&self, url: &str) -> Vec<String> {
        let host = host_of(url);
        self.world
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(seen_host, _, _)| *seen_host == host)
            .map(|(_, method, _)| method.clone())
            .collect()
    }

    /// The block of every `eth_call` the node `url` was asked.
    fn call_blocks(&self, url: &str) -> Vec<u64> {
        let host = host_of(url);
        self.world
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(seen_host, method, _)| *seen_host == host && method == "eth_call")
            .map(|(_, _, params)| block_of(&params[1]))
            .collect()
    }

    fn forget_requests(&self) { self.world.seen.lock().unwrap().clear(); }

    /// Validates the payment as its receiver; `wait_until` 0 makes one attempt.
    fn validate(&self, wait_until: u64) -> Result<(), String> { self.validate_amount("1", wait_until) }

    /// [`Fixture::validate`] with the expected `amount` given; the payment carries 1.
    fn validate_amount(&self, amount: &str, wait_until: u64) -> Result<(), String> {
        let key_pair = KeyPair::from_secret_slice(&hex::decode(COIN_KEY).unwrap()).unwrap();
        let sender_pub = compressed_secp256k1_public(key_pair.public());
        block_on(
            self.coin
                .validate_payment(
                    &rlp::encode(&self.payment),
                    self.time_lock,
                    &sender_pub,
                    &secret_hash(),
                    amount.parse::<BigDecimal>().unwrap(),
                    self.coin.swap_contract_address,
                    wait_until,
                )
                .compat(),
        )
    }

    fn search(&self) -> Result<Option<FoundSwapTxSpend>, String> {
        block_on(
            self.coin
                .search_for_swap_tx_spend(&rlp::encode(&self.payment), self.coin.swap_contract_address, 80),
        )
    }

    /// One poll of the spend wait: the deadline has passed when the wait begins.
    fn wait_for_spend(&self) -> Result<TransactionEnum, TransactionErr> {
        block_on(self.coin.wait_for_payment_spend(
            &self.payment,
            &self.id,
            self.coin.swap_contract_address,
            now_ms() / 1000 - 1,
            80,
            0.01,
        ))
    }

    fn refund_gate(&self, locktime: u64) -> Result<CanRefundHtlc, String> {
        block_on(self.coin.can_refund_htlc(locktime).compat())
    }

    fn assert_failover_unused(&self) {
        assert!(
            self.failover.calls().is_empty(),
            "an agreed read went through the failover provider: {:?}",
            self.failover.calls()
        );
    }
}

fn spent(spend: &Spend) -> Option<FoundSwapTxSpend> { Some(FoundSwapTxSpend::Spent(spend.tx.clone().into())) }

fn refunded(spend: &Spend) -> Option<FoundSwapTxSpend> { Some(FoundSwapTxSpend::Refunded(spend.tx.clone().into())) }

fn assert_undetermined(text: &str, reason: &str) {
    assert!(text.contains("is undetermined and the step waits"), "{text}");
    assert!(text.contains(reason), "{text}");
    assert!(
        text.contains("add a node on another host") && text.contains("swap_evidence_node"),
        "the two fixes are not named: {text}"
    );
    assert!(!text.contains("http://"), "a node is named by a URL: {text}");
}

// ---- P: the counterparty's payment state ----

#[test]
fn payment_state_two_agreeing_nodes_validate_the_payment() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.validate(0).unwrap();
    // Each node of the pair: its latest block, then the state at that block and the transaction.
    for node in [A, B] {
        assert_eq!(fx.asked(node), [
            "eth_getBlockByNumber",
            "eth_call",
            "eth_getTransactionByHash"
        ]);
        assert_eq!(fx.call_blocks(node), [100]);
    }
    assert!(fx.asked(C).is_empty(), "a third node was asked: {:?}", fx.asked(C));
    fx.assert_failover_unused();
}

#[test]
fn payment_state_two_differing_nodes_are_undetermined_and_a_new_agreeing_pair_decides() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    // Node B's contract state does not know the payment at the block node A shows it as sent.
    fx.set(B, |node| node.states.clear());
    let err = fx.validate(0).unwrap_err();
    assert_undetermined(&err, "the nodes disagree");
    assert!(
        err.contains("a.example:8545") && err.contains("b.example:8545"),
        "{err}"
    );
    // Node C agrees with node A, and is not asked: a disagreement is not outvoted.
    assert!(fx.asked(C).is_empty(), "a third node was asked: {:?}", fx.asked(C));

    // A later attempt whose pair agrees decides.
    fx.set(B, |node| node.states = vec![(90, SENT)]);
    fx.validate(0).unwrap();
    assert!(fx.asked(C).is_empty());
    fx.assert_failover_unused();
}

#[test]
fn payment_state_one_answering_node_is_undetermined() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.set(B, |node| node.down = true);
    fx.set(C, |node| node.down = true);
    let err = fx.validate(0).unwrap_err();
    assert_undetermined(&err, "fewer than two nodes answered");
    fx.assert_failover_unused();
}

#[test]
fn payment_state_walks_past_a_silent_node_to_the_next_host() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.set(A, |node| node.down = true);
    fx.validate(0).unwrap();
    assert_eq!(fx.call_blocks(B), [100]);
    assert_eq!(fx.call_blocks(C), [100]);
}

#[test]
fn two_entries_of_one_host_are_one_node_and_no_read_is_made() {
    let policy = listed(&[A, A2]);
    assert_eq!(policy, SwapEvidencePolicy::Insufficient { hosts: 1 });
    let fx = Fixture::eth(&[A, A2], policy);
    assert!(
        fx.coin.swap_evidence_refusal().is_some(),
        "admission does not refuse the coin"
    );

    let err = fx.validate(0).unwrap_err();
    assert_undetermined(&err, "fewer than two nodes answered");
    let gate = fx.refund_gate(now_ms() / 1000 - 7200);
    assert!(
        matches!(gate, Err(e) if is_undetermined(&e)),
        "an undetermined gate is not open and not a plain wait"
    );
    assert!(
        fx.world.seen.lock().unwrap().is_empty(),
        "a node was asked for a read nothing can decide"
    );
    fx.assert_failover_unused();
}

#[test]
fn payment_state_is_read_at_each_nodes_own_tip() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    // Node B is one block and twelve seconds behind; each shows the payment as sent at its own tip.
    fx.set(A, |node| node.tip = 101);
    fx.set(B, |node| node.timestamp = TIP_TIME - 12);
    fx.validate(0).unwrap();
    assert_eq!(fx.call_blocks(A), [101]);
    assert_eq!(fx.call_blocks(B), [100]);

    // The payment is only in node A's newest block: node B does not show it yet, so the two disagree and the
    // payment is not validated on node A alone. Once node B has the block, it is.
    fx.set(A, |node| node.states = vec![(101, SENT)]);
    fx.set(B, |node| node.states = vec![(101, SENT)]);
    assert_undetermined(&fx.validate(0).unwrap_err(), "the nodes disagree");
    fx.set(B, |node| node.tip = 101);
    fx.validate(0).unwrap();
}

#[test]
fn a_tip_gap_above_the_bound_is_undetermined() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    // Node B's latest block is 61 seconds older than node A's; both show the same states.
    fx.set(B, |node| node.timestamp = TIP_TIME - 61);
    assert_undetermined(&fx.validate(0).unwrap_err(), "the tips of the nodes differ too much");
    // Never "not spent", so nothing is ready for a refund.
    assert_undetermined(&fx.search().unwrap_err(), "the tips of the nodes differ too much");
    // A refund both nodes show is not taken across the gap either.
    let refund = fx.refund(95);
    fx.spent_on(A, REFUNDED, &refund);
    fx.spent_on(B, REFUNDED, &refund);
    assert_undetermined(&fx.search().unwrap_err(), "the tips of the nodes differ too much");

    // At the bound itself the two answers are compared.
    fx.set(B, |node| node.timestamp = TIP_TIME - 60);
    let err = fx.validate(0).unwrap_err();
    assert!(err.contains("Payment state is not PAYMENT_STATE_SENT, got 3"), "{err}");
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    fx.assert_failover_unused();
}

#[test]
fn payment_state_of_the_trusted_node_is_taken_alone() {
    let fx = Fixture::eth(&[A, B], trusting("b.example:8545", &[A, B]));
    // Node A does not know the payment; it is not asked.
    fx.set(A, |node| node.states.clear());
    fx.validate(0).unwrap();
    assert!(fx.asked(A).is_empty(), "{:?}", fx.asked(A));
    assert_eq!(fx.asked(B), [
        "eth_getBlockByNumber",
        "eth_call",
        "eth_getTransactionByHash"
    ]);
}

#[test]
fn payment_state_with_a_silent_trusted_node_is_undetermined() {
    let fx = Fixture::eth(&[A, B], trusting("b.example:8545", &[A, B]));
    fx.set(B, |node| node.down = true);
    let err = fx.validate(0).unwrap_err();
    assert_undetermined(&err, "the trusted node did not answer");
    // No other node is asked in its place.
    assert!(fx.asked(A).is_empty(), "{:?}", fx.asked(A));
}

#[test]
fn payment_state_of_a_token_is_agreed_over_the_same_nodes() {
    let coin_type = EthCoinType::Erc20 {
        platform: "ETH".to_string(),
        token_addr: Address::from_slice(&hex::decode("c0eb7aed740e1796992a08962c15661bdeb58003").unwrap()),
    };
    let fx = Fixture::new(coin_type, &[A, B], listed(&[A, B]), TIME_LOCK);
    fx.validate(0).unwrap();
    assert_eq!(fx.call_blocks(A), [100]);
    assert_eq!(fx.call_blocks(B), [100]);
    fx.assert_failover_unused();

    fx.set(B, |node| node.states.clear());
    assert_undetermined(&fx.validate(0).unwrap_err(), "the nodes disagree");
}

/// The nodes `urls` all show the payment as sent. While none of them returns its transaction, the validation is
/// undetermined; once they return it, it validates; a returned transaction whose amount is not the expected one is
/// refused at once (`amount_error`), and so is a contract state other than sent, transaction or not (CRD ch.51
/// status notes of 2026-11-23 under R17 and R28, §51.6G R100 item 3).
fn assert_a_missing_payment_transaction_is_read_again(fx: &Fixture, urls: &[&str], amount_error: &str) {
    for url in urls {
        fx.set(url, |node| node.knows_payment = false);
    }
    let err = fx.validate(0).unwrap_err();
    assert!(is_undetermined(&err), "not marked undetermined: {err}");
    assert!(err.contains(PAYMENT_TX_NOT_RETURNED), "{err}");
    assert!(!err.contains("http://"), "a node is named by a URL: {err}");

    // A second read that returns the transaction validates it.
    for url in urls {
        fx.set(url, |node| node.knows_payment = true);
    }
    fx.validate(0).unwrap();

    // A returned transaction that does not match is refused at once.
    let err = fx.validate_amount("2", 0).unwrap_err();
    assert!(err.contains(amount_error), "{err}");
    assert!(!is_undetermined(&err), "a mismatch is marked undetermined: {err}");

    // A contract state other than sent is refused at once, with or without the transaction.
    for url in urls {
        fx.set(url, |node| {
            node.states = vec![(90, REFUNDED)];
            node.knows_payment = false;
        });
    }
    let err = fx.validate(0).unwrap_err();
    assert!(err.contains("Payment state is not PAYMENT_STATE_SENT, got 3"), "{err}");
    assert!(!is_undetermined(&err), "{err}");
}

fn test_token() -> EthCoinType {
    EthCoinType::Erc20 {
        platform: "ETH".to_string(),
        token_addr: Address::from_slice(&hex::decode("c0eb7aed740e1796992a08962c15661bdeb58003").unwrap()),
    }
}

#[test]
fn payment_transaction_not_returned_by_two_agreeing_nodes_is_read_again() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    assert_a_missing_payment_transaction_is_read_again(&fx, &[A, B], "value is invalid");
    fx.assert_failover_unused();

    let fx = Fixture::new(test_token(), &[A, B], listed(&[A, B]), TIME_LOCK);
    assert_a_missing_payment_transaction_is_read_again(&fx, &[A, B], "Payment tx value arg");
    fx.assert_failover_unused();
}

#[test]
fn payment_transaction_not_returned_by_the_trusted_node_is_read_again() {
    let fx = Fixture::eth(&[A, B], trusting("b.example:8545", &[A, B]));
    assert_a_missing_payment_transaction_is_read_again(&fx, &[B], "value is invalid");
    assert!(fx.asked(A).is_empty(), "{:?}", fx.asked(A));
    fx.assert_failover_unused();
}

#[test]
fn payment_transaction_not_returned_by_the_single_node_without_a_policy_is_read_again() {
    for coin_type in [EthCoinType::Eth, test_token()] {
        let amount_error = match coin_type {
            EthCoinType::Eth => "value is invalid",
            _ => "Payment tx value arg",
        };
        let fx = Fixture::new(coin_type, &[A], SwapEvidencePolicy::NotAdopted, TIME_LOCK);
        *fx.world.failover.lock().unwrap() = Some(host_of(A));
        assert_a_missing_payment_transaction_is_read_again(&fx, &[A], amount_error);
        // Every read went through the coin's failover provider.
        assert!(fx.asked(A).is_empty(), "{:?}", fx.asked(A));
        assert!(!fx.failover.calls().is_empty());
    }
}

// ---- S: claimed, refunded or not spent ----

#[test]
fn spend_state_two_agreeing_nodes_decide_each_outcome() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    assert_eq!(fx.search(), Ok(None));
    assert!(fx.asked(C).is_empty(), "a third node was asked: {:?}", fx.asked(C));

    // A claim whose secret is not the swap's does not prove itself: it is taken on the agreement of the pair.
    let claim = fx.claim(&OTHER_SECRET, 95);
    fx.spent_on(A, SPENT, &claim);
    fx.spent_on(B, SPENT, &claim);
    assert_eq!(fx.search(), Ok(spent(&claim)));

    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    let refund = fx.refund(95);
    fx.spent_on(A, REFUNDED, &refund);
    fx.spent_on(B, REFUNDED, &refund);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    fx.assert_failover_unused();
}

#[test]
fn spend_state_two_differing_nodes_are_undetermined_and_a_new_agreeing_pair_decides() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    let refund = fx.refund(95);
    fx.spent_on(A, REFUNDED, &refund);
    fx.spent_on(C, REFUNDED, &refund);
    // Node B shows the payment as not spent at the same block.
    let err = fx.search().unwrap_err();
    assert_undetermined(&err, "the nodes disagree");
    assert!(
        err.contains("a.example:8545") && err.contains("b.example:8545"),
        "{err}"
    );
    assert!(fx.asked(C).is_empty(), "a third node was asked: {:?}", fx.asked(C));

    fx.spent_on(B, REFUNDED, &refund);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
}

impl Fixture {
    /// The node `url` refuses every `eth_getLogs` from now on, a request of one block included.
    fn refuse_logs(&self, url: &str) { self.world.refuses_logs.lock().unwrap().push(host_of(url)); }

    /// The block range of every `eth_getLogs` the node `url` was asked, in arrival order.
    fn log_ranges(&self, url: &str) -> Vec<(u64, u64)> {
        let host = host_of(url);
        self.world
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(seen_host, method, _)| *seen_host == host && method == "eth_getLogs")
            .map(|(_, _, params)| (block_of(&params[0]["fromBlock"]), block_of(&params[0]["toBlock"])))
            .collect()
    }
}

/// A node that refuses `eth_getLogs` for every range, one block included, is a node without an answer: the next
/// candidate is asked, and the two answering nodes decide. The coin's log window stays as it is, and the next read
/// does not ask the refusing node for logs.
#[test]
fn spend_state_is_decided_past_a_node_that_refuses_every_log_range() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    let refund = fx.refund(95);
    for url in [A, B, C] {
        fx.spent_on(url, REFUNDED, &refund);
    }
    fx.refuse_logs(A);
    let window = fx.coin.logs_window();

    assert_eq!(fx.search(), Ok(refunded(&refund)));
    // The 21 blocks of the search are tried down to one block, and no further.
    assert_eq!(fx.log_ranges(A), [(80, 100), (80, 89), (80, 84), (80, 81), (80, 80)]);
    assert_eq!(fx.log_ranges(B), [(80, 100)]);
    assert_eq!(fx.log_ranges(C), [(80, 100)]);
    assert_eq!(fx.coin.logs_window(), window);

    fx.forget_requests();
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(fx.log_ranges(A), []);
    assert_eq!(fx.log_ranges(B), [(80, 100)]);
    assert_eq!(fx.log_ranges(C), [(80, 100)]);
    assert_eq!(fx.coin.logs_window(), window);
    fx.assert_failover_unused();
}

/// CRD ch.17 T17.8.25: a node that becomes refused while an agreed read is running (it answers that it does not serve
/// `eth_getLogs`) is a node without an answer for that read, which goes on with the other nodes and is decided by
/// them. The reads that follow do not ask it for logs.
#[test]
fn t17_8_25_a_node_refused_during_an_agreed_read_is_skipped_by_the_reads_that_follow() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    let refund = fx.refund(95);
    for url in [A, B, C] {
        fx.spent_on(url, REFUNDED, &refund);
    }
    let refusing = host_of(A);
    *fx.world.hook.lock().unwrap() = Some(Arc::new(move |call: &Call| {
        (call.host == refusing && call.method == "eth_getLogs").then(|| {
            Reply::Body(error_body(
                &call.request,
                -32601,
                "the method eth_getLogs does not exist/is not available",
            ))
        })
    }));
    let window = fx.coin.logs_window();

    assert_eq!(fx.search(), Ok(refunded(&refund)));
    // One request of node A, without a smaller one: the answer is not about the size.
    assert_eq!(fx.log_ranges(A), [(80, 100)]);
    assert_eq!(fx.log_ranges(B), [(80, 100)]);
    assert_eq!(fx.log_ranges(C), [(80, 100)]);

    fx.forget_requests();
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(fx.log_ranges(A), []);
    assert_eq!(fx.log_ranges(B), [(80, 100)]);
    assert_eq!(fx.log_ranges(C), [(80, 100)]);
    assert_eq!(fx.coin.logs_window(), window);
    fx.assert_failover_unused();
}

impl Fixture {
    /// The node `url` refuses every `eth_getLogs`, is refused in the coin's log state, and serves filters.
    fn read_through_a_filter(&self, url: &str) {
        self.refuse_logs(url);
        self.world.serves_filters.lock().unwrap().push(host_of(url));
        let instance = self.coin.web3_instances.iter().find(|node| node.url == url).unwrap();
        self.coin.logs_window.refuse_node_for_test(&instance.scan_name());
    }

    /// The filter methods the node `url` was asked, in arrival order, without the uninstalls, which run in the
    /// background.
    fn filter_reads(&self, url: &str) -> Vec<String> {
        let asked = self.asked(url).into_iter();
        asked
            .filter(|method| method.contains("Filter") && method != "eth_uninstallFilter")
            .collect()
    }
}

/// CRD ch.17 T17.8.30, first row: one node read through a filter and one read by `eth_getLogs` that give the same
/// answer agree.
#[test]
fn t17_8_30_a_node_read_through_a_filter_and_one_read_by_get_logs_agree() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let refund = fx.refund(95);
    fx.spent_on(A, REFUNDED, &refund);
    fx.spent_on(B, REFUNDED, &refund);
    fx.read_through_a_filter(A);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
    assert_eq!(fx.log_ranges(A), []);
    assert_eq!(fx.filter_reads(A), ["eth_newFilter", "eth_getFilterLogs"]);
    assert_eq!(fx.log_ranges(B), [(80, 100)]);
    assert_eq!(fx.filter_reads(B), Vec::<String>::new());
    fx.assert_failover_unused();
}

/// CRD ch.17 T17.8.30, second row: the same pair with different answers does not agree.
#[test]
fn t17_8_30_a_node_read_through_a_filter_and_one_read_by_get_logs_that_differ_do_not_agree() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let refund = fx.refund(95);
    fx.spent_on(A, REFUNDED, &refund);
    fx.read_through_a_filter(A);
    // Node B shows the payment as not spent.
    assert_undetermined(&fx.search().unwrap_err(), "the nodes disagree");
    assert_eq!(fx.filter_reads(A), ["eth_newFilter", "eth_getFilterLogs"]);

    // And the other way round: the node read through a filter shows it as not spent.
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    fx.spent_on(B, REFUNDED, &refund);
    fx.read_through_a_filter(A);
    assert_undetermined(&fx.search().unwrap_err(), "the nodes disagree");
    fx.assert_failover_unused();
}

/// CRD ch.17 T17.8.30, last row: a coin with one host, allowed by `swap_evidence_allow_single_host`, gives the same
/// result through the filter route as through `eth_getLogs`.
#[test]
fn t17_8_30_a_coin_with_one_host_gives_the_same_result_through_a_filter() {
    let single = || crate::swap_evidence::relax_single_host(listed(&[A]), None, &urls_of(&[A]), true).0;
    assert!(matches!(single(), SwapEvidencePolicy::Trusted { .. }));
    let outcomes = |through_a_filter: bool| {
        let fx = Fixture::eth(&[A], single());
        if through_a_filter {
            fx.read_through_a_filter(A);
        }
        let not_spent = fx.search();
        let claim = fx.claim(&OTHER_SECRET, 95);
        fx.spent_on(A, SPENT, &claim);
        let claimed = fx.search();
        let reads = fx.filter_reads(A).len();
        let ranges = fx.log_ranges(A).len();
        (not_spent, claimed.map(|found| found.is_some()), reads > 0, ranges > 0)
    };
    let by_get_logs = outcomes(false);
    let through_a_filter = outcomes(true);
    assert_eq!(by_get_logs.0, Ok(None));
    assert_eq!(by_get_logs.1, Ok(true));
    assert_eq!((by_get_logs.2, by_get_logs.3), (false, true));
    assert_eq!((through_a_filter.0, through_a_filter.1), (by_get_logs.0, by_get_logs.1));
    assert_eq!((through_a_filter.2, through_a_filter.3), (true, false));
}

#[test]
fn spend_state_one_answering_node_never_reads_as_not_spent() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.set(B, |node| node.down = true);
    fx.set(C, |node| node.down = true);
    assert_undetermined(&fx.search().unwrap_err(), "fewer than two nodes answered");

    // The same with a claim that does not carry the swap's secret.
    let claim = fx.claim(&OTHER_SECRET, 95);
    fx.spent_on(A, SPENT, &claim);
    assert_undetermined(&fx.search().unwrap_err(), "fewer than two nodes answered");
}

#[test]
fn spend_state_of_two_nodes_within_the_gap_that_agree_is_decided() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    // Node B is one block and twelve seconds behind.
    fx.set(A, |node| node.tip = 101);
    fx.set(B, |node| node.timestamp = TIP_TIME - 12);
    assert_eq!(fx.search(), Ok(None));
    assert_eq!(fx.call_blocks(A), [101]);
    assert_eq!(fx.call_blocks(B), [100]);

    // Both show the same claim, which does not carry the swap's secret.
    let claim = fx.claim(&OTHER_SECRET, 95);
    fx.spent_on(A, SPENT, &claim);
    fx.spent_on(B, SPENT, &claim);
    assert_eq!(fx.search(), Ok(spent(&claim)));
}

#[test]
fn a_claim_with_the_matching_secret_at_the_newer_tip_is_taken() {
    // The claim is only in node A's newest block; node B, one block behind, still shows "not spent".
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let claim = fx.claim(&SECRET, 101);
    fx.set(A, |node| node.tip = 101);
    fx.spent_on(A, SPENT, &claim);
    fx.set(B, |node| node.timestamp = TIP_TIME - 12);
    assert_eq!(fx.search(), Ok(spent(&claim)));
    assert_eq!(fx.wait_for_spend().unwrap(), TransactionEnum::from(claim.tx.clone()));

    // The same with node B beyond the gap: a lagging node does not hide the secret.
    fx.set(B, |node| node.timestamp = TIP_TIME - 600);
    assert_eq!(fx.search(), Ok(spent(&claim)));
    assert_eq!(fx.wait_for_spend().unwrap(), TransactionEnum::from(claim.tx.clone()));
}

#[test]
fn a_claim_with_another_secret_at_the_newer_tip_is_not_taken() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let claim = fx.claim(&OTHER_SECRET, 101);
    fx.set(A, |node| node.tip = 101);
    fx.spent_on(A, SPENT, &claim);
    fx.set(B, |node| node.timestamp = TIP_TIME - 12);
    // Node B does not show the claim yet: no claim, and no "not spent" either.
    assert_undetermined(&fx.search().unwrap_err(), "the nodes disagree");
    assert!(fx.wait_for_spend().is_err());

    // Once node B shows it too, the pair decides.
    fx.set(B, |node| node.tip = 101);
    fx.spent_on(B, SPENT, &claim);
    assert_eq!(fx.search(), Ok(spent(&claim)));
}

#[test]
fn a_claim_with_the_matching_secret_is_taken_on_one_node() {
    // The other nodes are silent.
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    let claim = fx.claim(&SECRET, 95);
    fx.spent_on(A, SPENT, &claim);
    fx.set(B, |node| node.down = true);
    fx.set(C, |node| node.down = true);
    assert_eq!(fx.search(), Ok(spent(&claim)));

    // The other node of the pair shows the payment as not spent: the secret still proves the claim.
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let claim = fx.claim(&SECRET, 95);
    fx.spent_on(A, SPENT, &claim);
    assert_eq!(fx.search(), Ok(spent(&claim)));
    fx.assert_failover_unused();
}

#[test]
fn a_claim_with_another_secret_is_not_taken_on_one_node() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let claim = fx.claim(&OTHER_SECRET, 95);
    fx.spent_on(A, SPENT, &claim);
    // Node B shows the payment as not spent.
    assert_undetermined(&fx.search().unwrap_err(), "the nodes disagree");
}

#[test]
fn spend_state_of_the_trusted_node_is_taken_alone() {
    let fx = Fixture::eth(&[A, B], trusting("b.example:8545", &[A, B]));
    let refund = fx.refund(95);
    fx.spent_on(A, REFUNDED, &refund);
    // The trusted node B shows the payment as not spent; node A is not asked.
    assert_eq!(fx.search(), Ok(None));
    assert!(fx.asked(A).is_empty(), "{:?}", fx.asked(A));
}

#[test]
fn spend_state_with_a_silent_trusted_node_is_undetermined_unless_a_secret_proves_the_claim() {
    let fx = Fixture::eth(&[A, B], trusting("b.example:8545", &[A, B]));
    fx.set(B, |node| node.down = true);
    // Node A's "not spent" is not taken in the trusted node's place.
    assert_undetermined(&fx.search().unwrap_err(), "the trusted node did not answer");

    // A claim with the swap's secret proves itself on any node.
    let claim = fx.claim(&SECRET, 95);
    fx.spent_on(A, SPENT, &claim);
    assert_eq!(fx.search(), Ok(spent(&claim)));
}

#[test]
fn spend_state_of_a_coin_with_one_host_takes_only_a_claim_that_proves_itself() {
    let fx = Fixture::eth(&[A, A2], listed(&[A, A2]));
    assert_undetermined(&fx.search().unwrap_err(), "fewer than two nodes answered");

    let other = fx.claim(&OTHER_SECRET, 95);
    fx.spent_on(A, SPENT, &other);
    assert_undetermined(&fx.search().unwrap_err(), "fewer than two nodes answered");

    let fx = Fixture::eth(&[A, A2], listed(&[A, A2]));
    let claim = fx.claim(&SECRET, 95);
    fx.spent_on(A, SPENT, &claim);
    assert_eq!(fx.search(), Ok(spent(&claim)));
}

#[test]
fn the_spend_wait_returns_a_claim_and_runs_to_its_deadline_otherwise() {
    // Not spent on both nodes: the wait ends at its deadline.
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let err = fx.wait_for_spend().unwrap_err();
    assert!(err.get_plain_text_format().contains("Waited too long"), "{err:?}");

    // Undetermined (one node answers "not spent"): the wait ends at its deadline too, never with a spend.
    fx.set(B, |node| node.down = true);
    let err = fx.wait_for_spend().unwrap_err();
    assert!(err.get_plain_text_format().contains("Waited too long"), "{err:?}");

    // A claim with the swap's secret on the one answering node is returned.
    let claim = fx.claim(&SECRET, 95);
    fx.spent_on(A, SPENT, &claim);
    let found = fx.wait_for_spend().unwrap();
    assert_eq!(found, TransactionEnum::from(claim.tx.clone()));

    // A claim with another secret on the one answering node is not.
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let claim = fx.claim(&OTHER_SECRET, 95);
    fx.spent_on(A, SPENT, &claim);
    fx.set(B, |node| node.down = true);
    assert!(fx.wait_for_spend().is_err());
    // Both nodes showing it decide.
    fx.set(B, |node| node.down = false);
    fx.spent_on(B, SPENT, &claim);
    assert_eq!(fx.wait_for_spend().unwrap(), TransactionEnum::from(claim.tx.clone()));
    fx.assert_failover_unused();
}

// ---- T: the chain time of the refund gate ----

#[test]
fn refund_gate_opens_on_two_different_times_past_the_lock() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    let locktime = now_ms() / 1000 - 7200;
    fx.set(A, |node| node.timestamp = locktime + 1);
    fx.set(B, |node| node.timestamp = locktime + 900);
    let gate = fx.refund_gate(locktime);
    assert!(matches!(gate, Ok(CanRefundHtlc::CanRefundNow)));
    assert_eq!(fx.asked(A), ["eth_getBlockByNumber"]);
    assert_eq!(fx.asked(B), ["eth_getBlockByNumber"]);
    assert!(fx.asked(C).is_empty(), "a third node was asked: {:?}", fx.asked(C));
    fx.assert_failover_unused();
}

#[test]
fn refund_gate_stays_closed_when_one_time_is_not_past_the_lock() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    let locktime = now_ms() / 1000 - 7200;
    // Node C is past the lock too; it is not asked to outvote node B.
    fx.set(A, |node| node.timestamp = locktime + 100);
    fx.set(B, |node| node.timestamp = locktime - 100);
    fx.set(C, |node| node.timestamp = locktime + 100);
    let gate = fx.refund_gate(locktime);
    assert!(
        matches!(gate, Err(e) if is_undetermined(&e)),
        "an undetermined gate is not open and not a plain wait"
    );
    assert!(fx.asked(C).is_empty(), "a third node was asked: {:?}", fx.asked(C));

    // Both nodes at the lock time exactly: they agree, and the gate is closed.
    fx.set(A, |node| node.timestamp = locktime);
    fx.set(B, |node| node.timestamp = locktime);
    let gate = fx.refund_gate(locktime);
    assert!(matches!(gate, Ok(CanRefundHtlc::HaveToWait(_))));

    // A later attempt whose pair is past the lock opens it.
    fx.set(A, |node| node.timestamp = locktime + 5);
    fx.set(B, |node| node.timestamp = locktime + 7);
    let gate = fx.refund_gate(locktime);
    assert!(matches!(gate, Ok(CanRefundHtlc::CanRefundNow)));
}

#[test]
fn refund_gate_stays_closed_on_one_answering_node() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let locktime = now_ms() / 1000 - 7200;
    fx.set(A, |node| node.timestamp = locktime + 100);
    fx.set(B, |node| node.down = true);
    let gate = fx.refund_gate(locktime);
    assert!(
        matches!(gate, Err(e) if is_undetermined(&e)),
        "an undetermined gate is not open and not a plain wait"
    );
}

#[test]
fn refund_gate_follows_the_trusted_node_alone() {
    let fx = Fixture::eth(&[A, B], trusting("b.example:8545", &[A, B]));
    let locktime = now_ms() / 1000 - 7200;
    fx.set(A, |node| node.timestamp = locktime - 100);
    fx.set(B, |node| node.timestamp = locktime + 100);
    let gate = fx.refund_gate(locktime);
    assert!(matches!(gate, Ok(CanRefundHtlc::CanRefundNow)));
    assert!(fx.asked(A).is_empty(), "{:?}", fx.asked(A));

    // The trusted node is silent: the gate stays closed and no other node is asked.
    fx.forget_requests();
    fx.set(A, |node| node.timestamp = locktime + 100);
    fx.set(B, |node| node.down = true);
    let gate = fx.refund_gate(locktime);
    assert!(
        matches!(gate, Err(e) if is_undetermined(&e)),
        "an undetermined gate is not open and not a plain wait"
    );
    assert!(fx.asked(A).is_empty(), "{:?}", fx.asked(A));
}

#[test]
fn refund_gate_before_the_lock_time_asks_no_node() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let locktime = now_ms() / 1000 + 1000;
    let gate = block_on(fx.coin.can_refund_htlc(locktime).compat());
    assert!(matches!(gate, Ok(CanRefundHtlc::HaveToWait(wait)) if (1000..=1002).contains(&wait)));
    assert!(fx.world.seen.lock().unwrap().is_empty());
}

// ---- T83: a refund sent on one host's answer ----

/// `read` in a relaxing scope, with the number of reads that took a single answer.
fn relaxed<T>(read: impl std::future::Future<Output = T>) -> (T, usize) {
    let scope = crate::one_host_refund::OneHostScope::relaxing();
    let outcome = block_on(crate::one_host_refund::within(scope.clone(), read));
    (outcome, scope.single_answers())
}

impl Fixture {
    async fn own_search(&self) -> Result<Option<FoundSwapTxSpend>, String> {
        let payment = rlp::encode(&self.payment);
        self.coin
            .search_for_own_swap_tx_spend(&payment, self.coin.swap_contract_address, 80)
            .await
    }

    async fn other_search(&self) -> Result<Option<FoundSwapTxSpend>, String> {
        let payment = rlp::encode(&self.payment);
        self.coin
            .search_for_swap_tx_spend(&payment, self.coin.swap_contract_address, 80)
            .await
    }
}

#[test]
fn t83_one_answering_node_opens_the_gate_and_reads_the_own_payment_only_in_a_relaxing_scope() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let locktime = now_ms() / 1000 - 7200;
    fx.set(A, |node| node.timestamp = locktime + 100);
    fx.set(B, |node| node.down = true);
    assert!(matches!(fx.refund_gate(locktime), Err(e) if is_undetermined(&e)));
    let (gate, singles) = relaxed(fx.coin.can_refund_htlc(locktime).compat());
    assert!(matches!(gate, Ok(CanRefundHtlc::CanRefundNow)));
    assert_eq!(singles, 1);

    assert!(fx.search().is_err());
    let (found, singles) = relaxed(fx.own_search());
    assert_eq!(found, Ok(None));
    assert_eq!(singles, 1);
    let (state, singles) = relaxed(fx.coin.own_payment_state(fx.coin.swap_contract_address, &fx.id));
    assert_eq!(state, Ok(crate::eth::eth_swap_evidence::OwnPaymentState::Present));
    assert_eq!(singles, 1);
    fx.assert_failover_unused();
}

#[test]
fn t83_an_evm_coin_whose_list_is_too_short_asks_its_one_host() {
    let fx = Fixture::eth(&[A, A2], listed(&[A, A2]));
    let locktime = now_ms() / 1000 - 7200;
    fx.set(A, |node| node.timestamp = locktime + 100);
    assert!(matches!(fx.refund_gate(locktime), Err(e) if is_undetermined(&e)));
    fx.forget_requests();
    let (gate, singles) = relaxed(fx.coin.can_refund_htlc(locktime).compat());
    assert!(matches!(gate, Ok(CanRefundHtlc::CanRefundNow)));
    assert_eq!(singles, 1);
    assert!(!fx.asked(A).is_empty(), "the one host was not asked");

    let (found, singles) = relaxed(fx.own_search());
    assert_eq!(found, Ok(None));
    assert_eq!(singles, 1);
    fx.assert_failover_unused();
}

#[test]
fn t83_a_single_answer_away_from_the_refund_is_not_taken() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let locktime = now_ms() / 1000 - 7200;
    fx.set(B, |node| node.down = true);
    // The one answering node shows a chain time before the lock.
    fx.set(A, |node| node.timestamp = locktime - 100);
    let (gate, singles) = relaxed(fx.coin.can_refund_htlc(locktime).compat());
    assert!(matches!(gate, Err(e) if is_undetermined(&e)));
    assert_eq!(singles, 0);

    // The counterparty's side of the same payment: a "not spent" of one node is not taken.
    let (found, singles) = relaxed(fx.other_search());
    assert!(matches!(found, Err(e) if is_undetermined(&e)));
    assert_eq!(singles, 0);

    // A refund or a claim on the one answering node is not taken.
    let refund = fx.refund(95);
    fx.spent_on(A, REFUNDED, &refund);
    let (found, singles) = relaxed(fx.own_search());
    assert!(matches!(found, Err(e) if is_undetermined(&e)));
    assert_eq!(singles, 0);
    let claim = fx.claim(&OTHER_SECRET, 95);
    fx.spent_on(A, SPENT, &claim);
    let (found, singles) = relaxed(fx.own_search());
    assert!(matches!(found, Err(e) if is_undetermined(&e)));
    assert_eq!(singles, 0);
}

#[test]
fn t83_two_nodes_that_differ_are_not_relaxed() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let refund = fx.refund(95);
    fx.spent_on(B, REFUNDED, &refund);
    let (found, singles) = relaxed(fx.own_search());
    assert!(matches!(found, Err(e) if is_undetermined(&e) && e.contains("disagree")));
    assert_eq!(singles, 0);
    // A trusted node that is silent is not replaced by the other node.
    let fx = Fixture::eth(&[A, B], trusting("b.example:8545", &[A, B]));
    fx.set(B, |node| node.down = true);
    let (found, singles) = relaxed(fx.own_search());
    assert!(matches!(found, Err(e) if is_undetermined(&e)));
    assert_eq!(singles, 0);
}

/// A node whose contract state shows the own payment refunded or claimed, and whose log read then fails, answered
/// against the refund: the "not spent" of the other node is not taken in a relaxing scope. A node that is silent
/// from the start leaves that "not spent" as the one answer. Here the node's stored payment hash is not the one of the
/// own payment, so a refund is not answered without its log and the node's read stays an error; the answer of a refund
/// without a log is tested with the other reads of that answer
/// (`t83_a_refund_without_a_log_beside_a_single_not_spent_is_undetermined`).
#[test]
fn t83_a_node_that_shows_the_payment_spent_and_fails_its_log_read_is_not_silent() {
    for state in [REFUNDED, SPENT] {
        let fx = Fixture::eth(&[A, B], listed(&[A, B]));
        let spend = if state == REFUNDED {
            fx.refund(95)
        } else {
            fx.claim(&OTHER_SECRET, 95)
        };
        fx.spent_on(A, state, &spend);
        fx.refuse_logs(A);
        let (found, singles) = relaxed(fx.own_search());
        assert!(
            matches!(&found, Err(e) if is_undetermined(e) && e.contains("disagree")),
            "state {state}: {found:?}"
        );
        assert_eq!(singles, 0, "state {state}");
        // Outside the scope the read ends as before: too few answers.
        let found = block_on(fx.own_search());
        assert!(
            matches!(&found, Err(e) if is_undetermined(e) && e.contains("fewer than two")),
            "state {state}: {found:?}"
        );
    }

    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    fx.set(A, |node| node.down = true);
    let (found, singles) = relaxed(fx.own_search());
    assert_eq!(found, Ok(None));
    assert_eq!(singles, 1);
}

// ---- The error form the swap engine recognizes ----

#[test]
fn every_undetermined_read_is_recognized_by_the_core_and_a_decided_error_is_not() {
    // Two nodes that disagree: node A shows the payment as refunded, node B as sent.
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let refund = fx.refund(95);
    fx.spent_on(A, REFUNDED, &refund);
    let locktime = now_ms() / 1000 - 7200;
    fx.set(A, |node| node.timestamp = locktime + 30);
    fx.set(B, |node| node.timestamp = locktime - 30);
    assert!(is_undetermined(&fx.validate(0).unwrap_err()), "the payment check");
    assert!(is_undetermined(&fx.search().unwrap_err()), "the spend search");
    assert!(
        is_undetermined(&fx.wait_for_spend().unwrap_err().get_plain_text_format()),
        "the spend wait that ends on an undetermined read"
    );
    assert!(
        matches!(fx.refund_gate(locktime), Err(e) if is_undetermined(&e)),
        "the refund gate"
    );

    // A tip gap.
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    fx.set(B, |node| node.timestamp = TIP_TIME - 61);
    assert!(
        is_undetermined(&fx.validate(0).unwrap_err()),
        "the payment check across a tip gap"
    );
    assert!(
        is_undetermined(&fx.search().unwrap_err()),
        "the spend search across a tip gap"
    );

    // Too few nodes, and a silent trusted node.
    let fx = Fixture::eth(&[A, A2], listed(&[A, A2]));
    assert!(is_undetermined(&fx.validate(0).unwrap_err()), "one host");
    let fx = Fixture::eth(&[A, B], trusting("b.example:8545", &[A, B]));
    fx.set(B, |node| node.down = true);
    assert!(is_undetermined(&fx.search().unwrap_err()), "a silent trusted node");

    // Decided answers that are errors: a payment both nodes show as refunded, and a spend wait that ends with
    // both nodes agreeing on "not spent".
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let err = fx.wait_for_spend().unwrap_err().get_plain_text_format();
    assert!(err.contains("Waited too long") && !is_undetermined(&err), "{err}");
    let refund = fx.refund(95);
    fx.spent_on(A, REFUNDED, &refund);
    fx.spent_on(B, REFUNDED, &refund);
    let err = fx.validate(0).unwrap_err();
    assert!(err.contains("Payment state is not PAYMENT_STATE_SENT, got 3"), "{err}");
    assert!(!is_undetermined(&err), "{err}");
}

// ---- Admission and logs ----

#[test]
fn the_evm_family_answers_its_stored_policy() {
    let two = listed(&[A, B]);
    let fx = Fixture::eth(&[A, B], two.clone());
    assert_eq!(fx.coin.swap_evidence_policy(), two);
    assert_eq!(fx.coin.swap_evidence_refusal(), None);

    // One node and no `swap_evidence_node`: an order and a swap start are refused with this text.
    let fx = Fixture::eth(&[A], listed(&[A]));
    assert_eq!(
        fx.coin.swap_evidence_refusal().as_deref(),
        Some("ETH has fewer than two nodes for swap evidence; add a second node or set swap_evidence_node")
    );
    // With the field naming that node the coin may trade.
    let fx = Fixture::eth(&[A], trusting("a.example", &[A]));
    assert_eq!(fx.coin.swap_evidence_refusal(), None);
}

#[test]
fn a_trusted_node_without_a_port_in_its_address_is_matched() {
    // The address writes no port, so the node is named by its host and the default port of its scheme.
    const PLAIN: &str = "https://plain.example/v3/KEY";
    let fx = Fixture::eth(&[A, PLAIN], trusting("plain.example", &[A, PLAIN]));
    fx.set(A, |node| node.states.clear());
    fx.validate(0).unwrap();
    assert!(fx.asked(A).is_empty(), "{:?}", fx.asked(A));
    assert_eq!(fx.call_blocks(PLAIN), [100]);

    fx.set(PLAIN, |node| node.down = true);
    let err = fx.validate(0).unwrap_err();
    assert_undetermined(&err, "the trusted node did not answer");
    assert!(err.contains("plain.example:443"), "{err}");
    assert!(!err.contains("KEY") && !err.contains("https://"), "{err}");
}

#[test]
fn an_undetermined_read_is_warned_about_once_without_a_node_and_logged_in_full_at_debug() {
    let capturing = install_log_capture();
    // A lock time of its own gives this test a payment id no other test reports.
    let fx = Fixture::new(EthCoinType::Eth, &[A, B], listed(&[A, B]), TIME_LOCK + 77);
    fx.set(B, |node| node.states.clear());
    let first = fx.validate(0).unwrap_err();
    let second = fx.validate(0).unwrap_err();
    assert_eq!(first, second);
    assert_undetermined(&first, "the nodes disagree");
    assert!(
        first.contains("a.example:8545: payment state 1") && first.contains("b.example:8545: payment state 0"),
        "{first}"
    );
    assert!(
        capturing,
        "the log capture is not installed (another logger owns the process), so the WARN-once rule is not checked"
    );
    let id = hex::encode(&fx.id);
    let lines: Vec<String> = captured_log_lines()
        .into_iter()
        .filter(|line| line.contains(&id) && line.contains("is undetermined"))
        .collect();
    let warnings: Vec<&String> = lines.iter().filter(|line| line.starts_with("WARN")).collect();
    assert_eq!(warnings.len(), 1, "{lines:?}");
    // The warning names the kind and the fixes, and no node: no host, no label, no answer of a node.
    let warning = warnings[0];
    assert!(
        warning.contains("the nodes disagree") && warning.contains("swap_evidence_node"),
        "{warning}"
    );
    for node_text in ["a.example", "b.example", "8545", "payment state 1", "payment state 0"] {
        assert!(
            !warning.contains(node_text),
            "the warning carries `{node_text}`: {warning}"
        );
    }
    // What each node said is in the DEBUG lines, one per undetermined read.
    let debug_lines: Vec<&String> = lines.iter().filter(|line| line.starts_with("DEBUG")).collect();
    assert_eq!(debug_lines.len(), 2, "{lines:?}");
    for line in debug_lines {
        assert!(
            line.contains("a.example:8545: payment state 1") && line.contains("b.example:8545: payment state 0"),
            "{line}"
        );
    }
}

// ---- The readiness check before a swap starts (maintainer decision of 2026-11-25/26 under R100) ----

/// How many readiness probes (`eth_blockNumber`) each host got so far.
fn probes_of(fx: &Fixture, host: &str) -> usize {
    fx.world
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(seen, method, _)| seen == host && method == "eth_blockNumber")
        .count()
}

/// Waits until `host` has been probed at least once. A check that finds two hosts answering returns without waiting
/// for the others, whose first attempt then runs in the background.
fn wait_for_first_probe(fx: &Fixture, host: &str) {
    for _ in 0..1000 {
        if probes_of(fx, host) >= 1 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(probes_of(fx, host) >= 1, "{host} was never probed");
}

fn set_down(fx: &Fixture, url: &str, down: bool) {
    fx.world.nodes.lock().unwrap().get_mut(&host_of(url)).unwrap().down = down;
}

/// Two of three hosts answering: ready; one of three: not ready, with a text that names no host. Unknown hosts are
/// probed once each, and not again within the window.
#[test]
fn readiness_needs_two_answering_hosts_and_probes_once_per_window() {
    const RA: &str = "http://rdy-a.example:8545";
    const RB: &str = "http://rdy-b.example:8545";
    const RC: &str = "http://rdy-c.example:8545";
    let fx = Fixture::eth(&[RA, RB, RC], listed(&[RA, RB, RC]));
    set_down(&fx, RC, true);
    assert_eq!(block_on(fx.coin.swap_evidence_ready()), Ok(()));
    assert_eq!(probes_of(&fx, "rdy-a.example"), 1);
    // The check did not wait for the failed host, whose first attempt runs in the background.
    wait_for_first_probe(&fx, "rdy-c.example");
    // The answers of the probes count for the window: nothing extra is sent.
    assert_eq!(block_on(fx.coin.swap_evidence_ready()), Ok(()));
    assert_eq!(
        probes_of(&fx, "rdy-a.example"),
        1,
        "the healthy case sends nothing extra"
    );
    assert_eq!(
        probes_of(&fx, "rdy-c.example"),
        1,
        "a failed host is not probed again within the window"
    );

    const SA: &str = "http://rdy-sa.example:8545";
    const SB: &str = "http://rdy-sb.example:8545";
    const SC: &str = "http://rdy-sc.example:8545";
    let fx = Fixture::eth(&[SA, SB, SC], listed(&[SA, SB, SC]));
    set_down(&fx, SB, true);
    set_down(&fx, SC, true);
    let error = block_on(fx.coin.swap_evidence_ready()).unwrap_err();
    assert_eq!(
        error,
        "ETH: swap evidence not available (fewer than two hosts answering)"
    );
    assert!(!error.contains("example"), "{error}");
    set_down(&fx, SB, false);
    assert!(
        block_on(fx.coin.swap_evidence_ready()).is_err(),
        "no new probe within the window"
    );
    assert_eq!(probes_of(&fx, "rdy-sb.example"), 1);
}

/// A trusted node: ready while it answers, not while it does not, whatever the other node does.
#[test]
fn readiness_of_a_trusted_node() {
    const TA: &str = "http://rdy-ta.example:8545";
    const TB: &str = "http://rdy-tb.example:8545";
    let fx = Fixture::eth(&[TA, TB], trusting(TB, &[TA, TB]));
    set_down(&fx, TB, true);
    assert_eq!(
        block_on(fx.coin.swap_evidence_ready()),
        Err("ETH: swap evidence not available (the trusted node is not answering)".to_owned())
    );
    assert_eq!(
        probes_of(&fx, "rdy-ta.example"),
        0,
        "another node never stands in for the trusted one"
    );

    const UA: &str = "http://rdy-ua.example:8545";
    const UB: &str = "http://rdy-ub.example:8545";
    let fx = Fixture::eth(&[UA, UB], trusting(UB, &[UA, UB]));
    set_down(&fx, UA, true);
    assert_eq!(block_on(fx.coin.swap_evidence_ready()), Ok(()));
}

/// The readiness probe bounds its own exchange by the probe bound of 3 s, not by the 30 s of the node's direct
/// provider, so a node that accepts and never answers keeps nothing running past the probe.
#[test]
fn the_readiness_probe_bounds_its_own_exchange() {
    const PA: &str = "http://rdy-pa.example:8545";
    let (web3, sender) = stub_provider(&[PA], 30., |call| {
        Reply::Body(result_body(&call.request, &json!("0x64").to_string()))
    });
    let instance = Web3Instance::for_test(PA, web3);
    assert!(block_on(
        instance.readiness_probe(crate::swap_evidence::READY_PROBE_TIMEOUT_SECS)
    ));
    assert_eq!(sender.bounds(), vec![crate::swap_evidence::READY_PROBE_TIMEOUT_SECS]);
}

// ---- O: the wallet's own payment (CRD ch.51, status note of 2026-11-28 after R29) ----

impl Fixture {
    fn contract_arg(&self) -> Option<BytesJson> { Some(self.coin.swap_contract_address.as_bytes().to_vec().into()) }

    /// The already-sent question of the fixture's payment, searched from block 80.
    fn own_payment_sent(&self) -> Result<Option<TransactionEnum>, String> {
        block_on(
            self.coin
                .check_if_my_payment_sent(self.time_lock, &[], &[], &secret_hash(), 80, &self.contract_arg())
                .compat(),
        )
    }

    /// The read for `kept`, the transaction a failed send kept; `None` when the coin has no such read for it.
    fn sent_after_failed_send(&self, kept: &TransactionEnum) -> Option<Result<Option<TransactionEnum>, String>> {
        self.coin
            .check_if_my_payment_sent_after_failed_send(kept, self.time_lock, &secret_hash(), 80, &self.contract_arg())
            .map(|read| block_on(read.compat()))
    }

    /// [`Fixture::sent_after_failed_send`] for the fixture's payment, a payment call the coin has the read for.
    fn payment_after_failed_send(&self) -> Result<Option<TransactionEnum>, String> {
        self.sent_after_failed_send(&self.payment.clone().into())
            .expect("the coin has the read for its payment call")
    }

    /// The coin's failover provider answers as the node `url` does, and that node serves the `PaymentSent` log of
    /// the payment in block 90.
    fn failover_follows(&self, url: &str) {
        *self.world.failover.lock().unwrap() = Some(host_of(url));
        self.set(url, |node| node.payment_event = Some(90));
    }

    /// The contract of the nodes `urls` holds no payment.
    fn not_in_contract(&self, urls: &[&str]) {
        for url in urls {
            self.set(url, |node| node.states.clear());
        }
    }

    /// The nodes `urls` do not return the payment transaction.
    fn unknown_to(&self, urls: &[&str]) {
        for url in urls {
            self.set(url, |node| node.knows_payment = false);
        }
    }

    /// The nodes `urls` return a receipt of the payment transaction, mined in block 95.
    /// The nodes `urls` report a transaction count of the payment's sender above the payment's nonce (`used`: another
    /// transaction took the nonce) or equal to it (the nonce is the account's next unused one).
    fn nonce_used_on(&self, urls: &[&str], used: bool) {
        let count = if used {
            self.payment.nonce + 1
        } else {
            self.payment.nonce
        };
        for url in urls {
            self.set(url, |node| node.sender_count = count);
        }
    }

    fn mined_on(&self, urls: &[&str], succeeded: bool) {
        for url in urls {
            self.set(url, |node| node.receipt = Some((95, succeeded)));
        }
    }

    fn found(&self) -> Result<Option<TransactionEnum>, String> { Ok(Some(self.payment.clone().into())) }

    /// The re-broadcast of `kept`, the transaction a failed send kept; `None` when the coin has no such op for it.
    fn rebroadcast(&self, kept: &TransactionEnum) -> Option<crate::PaymentRebroadcast> {
        block_on(self.coin.rebroadcast_payment_after_failed_send(
            kept,
            self.time_lock,
            &secret_hash(),
            &self.contract_arg(),
        ))
    }

    /// [`Fixture::rebroadcast`] for the fixture's payment, a payment call the coin has the op for.
    fn rebroadcast_payment(&self) -> crate::PaymentRebroadcast {
        self.rebroadcast(&self.payment.clone().into())
            .expect("the coin has the op for its payment call")
    }

    /// What each node of `answers` answers when it is sent a transaction.
    fn sends_answer(&self, answers: &[(&str, SendAnswer)]) {
        for (url, answer) in answers {
            self.set(url, |node| node.send = Some(*answer));
        }
    }

    /// The nonce the coin's record of accepted broadcasts holds for the coin's address.
    fn recorded_nonce(&self) -> Option<U256> {
        CoinsContext::from_ctx(&self._ctx)
            .unwrap()
            .evm_accepted_nonces
            .recorded(&self.coin.nonce_chain(), self.coin.my_address)
    }

    /// The number of `eth_sendRawTransaction` requests the node `url` got.
    fn sent_to(&self, url: &str) -> usize {
        self.asked(url)
            .iter()
            .filter(|method| *method == "eth_sendRawTransaction")
            .count()
    }
}

/// Asserts that `answer` is an error with the undetermined mark and `reason` in its text: an answer that cannot
/// decide is never "not sent".
fn assert_cannot_decide(answer: Result<Option<TransactionEnum>, String>, reason: &str) {
    let Err(text) = answer else {
        panic!("an answer that cannot decide was given as a decided one");
    };
    assert!(is_undetermined(&text), "the error does not carry the undetermined mark");
    assert!(text.contains(reason), "the error does not name its reason");
    assert!(!text.contains("http://"), "the error names a node by a URL");
}

#[test]
fn own_payment_absent_on_two_nodes_is_not_sent() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.not_in_contract(&[A, B]);
    assert_eq!(fx.own_payment_sent(), Ok(None));
    // Each node of the pair: its latest block, then the state at that block.
    for node in [A, B] {
        assert_eq!(fx.asked(node), ["eth_getBlockByNumber", "eth_call"]);
        assert_eq!(fx.call_blocks(node), [100]);
    }
    assert!(fx.asked(C).is_empty(), "a third node was asked");
    fx.assert_failover_unused();
}

#[test]
fn own_payment_differing_states_cannot_decide() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    // Node B's contract does not hold the payment node A shows.
    fx.not_in_contract(&[B]);
    assert_cannot_decide(fx.own_payment_sent(), "the nodes disagree");
    // The other way round.
    fx.not_in_contract(&[A]);
    fx.set(B, |node| node.states = vec![(90, SENT)]);
    assert_cannot_decide(fx.own_payment_sent(), "the nodes disagree");
    assert!(fx.asked(C).is_empty(), "a third node was asked to outvote the pair");
    fx.assert_failover_unused();
}

#[test]
fn own_payment_one_answering_node_cannot_decide() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.not_in_contract(&[A, B, C]);
    fx.set(B, |node| node.down = true);
    fx.set(C, |node| node.down = true);
    assert_cannot_decide(fx.own_payment_sent(), "fewer than two nodes answered");
    fx.assert_failover_unused();
}

#[test]
fn own_payment_of_the_trusted_node_decides_alone() {
    let fx = Fixture::eth(&[A, B], trusting("b.example:8545", &[A, B]));
    // Node A shows the payment; it is not asked.
    fx.not_in_contract(&[B]);
    assert_eq!(fx.own_payment_sent(), Ok(None));
    assert!(fx.asked(A).is_empty(), "a node beside the trusted one was asked");

    fx.set(B, |node| node.down = true);
    assert_cannot_decide(fx.own_payment_sent(), "the trusted node did not answer");
    assert!(
        fx.asked(A).is_empty(),
        "another node was asked in place of the trusted one"
    );
    fx.assert_failover_unused();
}

#[test]
fn own_payment_with_too_few_nodes_asks_no_node() {
    let fx = Fixture::eth(&[A, A2], listed(&[A, A2]));
    fx.not_in_contract(&[A]);
    fx.unknown_to(&[A]);
    assert_cannot_decide(fx.own_payment_sent(), "fewer than two nodes answered");
    assert_cannot_decide(fx.payment_after_failed_send(), "fewer than two nodes answered");
    assert!(
        fx.world.seen.lock().unwrap().is_empty(),
        "a node was asked for a read nothing can decide"
    );
    fx.assert_failover_unused();
}

#[test]
fn own_payment_present_on_two_nodes_is_found_by_its_event() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.failover_follows(C);
    assert_eq!(fx.own_payment_sent(), fx.found());
    // The state is agreed by the pair; the search goes through the failover provider as before.
    assert_eq!(fx.asked(FAILOVER), [
        "eth_blockNumber",
        "eth_getLogs",
        "eth_getTransactionByHash"
    ]);
}

#[test]
fn own_payment_present_without_its_event_or_transaction_cannot_decide() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.failover_follows(C);
    fx.set(C, |node| node.payment_event = None);
    assert_cannot_decide(fx.own_payment_sent(), "no payment event was found in blocks 80 to 100");

    fx.set(C, |node| {
        node.payment_event = Some(90);
        node.knows_payment = false;
    });
    assert_cannot_decide(fx.own_payment_sent(), "the node does not return its transaction");

    // The node behind the failover provider refuses every connection: the search's first read fails, and the
    // error does not carry what the lower layer said.
    fx.set(C, |node| node.down = true);
    let err = fx.own_payment_sent().unwrap_err();
    assert!(
        !err.contains("connection refused"),
        "the error carries the text of the failed request"
    );
    assert_cannot_decide(Err(err), "the read of the block number failed");
}

#[test]
fn failed_send_whose_payment_is_in_the_contract_is_found() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.failover_follows(C);
    assert_eq!(fx.payment_after_failed_send(), fx.found());
}

#[test]
fn failed_send_unknown_to_every_node_is_not_sent() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.not_in_contract(&[A, B, C]);
    fx.unknown_to(&[A, B, C]);
    // Another transaction of the sender took the nonce: the kept transaction can never be mined.
    fx.nonce_used_on(&[A, B], true);
    assert_eq!(fx.payment_after_failed_send(), Ok(None));
    // Each node of the pair: the state at its tip, then the transaction, then the sender's count at its tip, then
    // (as every node of the coin) the transaction once more.
    for node in [A, B] {
        assert_eq!(fx.asked(node), [
            "eth_getBlockByNumber",
            "eth_call",
            "eth_getBlockByNumber",
            "eth_getTransactionByHash",
            "eth_getTransactionCount",
            "eth_getTransactionByHash"
        ]);
    }
    assert_eq!(fx.asked(C), ["eth_getTransactionByHash"]);
    fx.assert_failover_unused();
}

#[test]
fn failed_send_unknown_to_every_node_with_its_nonce_unused_cannot_decide() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.not_in_contract(&[A, B, C]);
    fx.unknown_to(&[A, B, C]);
    // No node returns the transaction, and the sender's count is not above its nonce: at zero, and at the nonce
    // itself, the transaction can still be mined, so the answer is never "not sent".
    assert_cannot_decide(
        fx.payment_after_failed_send(),
        "no node returns the transaction of the failed send, but its nonce is unused, so it can still be mined",
    );
    fx.nonce_used_on(&[A, B, C], false);
    assert_cannot_decide(
        fx.payment_after_failed_send(),
        "no node returns the transaction of the failed send, but its nonce is unused, so it can still be mined",
    );
    fx.assert_failover_unused();
}

#[test]
fn failed_send_with_nodes_that_differ_on_the_nonce_cannot_decide() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.not_in_contract(&[A, B, C]);
    fx.unknown_to(&[A, B, C]);
    // Node A shows the nonce as used, node B as unused.
    fx.nonce_used_on(&[A], true);
    fx.nonce_used_on(&[B], false);
    assert_cannot_decide(fx.payment_after_failed_send(), "the nodes disagree");
    assert!(fx.asked(C).is_empty(), "a third node was asked to outvote the pair");
    // Once node B shows it as used too, the pair agrees.
    fx.nonce_used_on(&[B], true);
    assert_eq!(fx.payment_after_failed_send(), Ok(None));
    fx.assert_failover_unused();
}

#[test]
fn failed_send_mined_and_failed_is_not_sent() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.not_in_contract(&[A, B, C]);
    fx.mined_on(&[A, B], false);
    assert_eq!(fx.payment_after_failed_send(), Ok(None));
    assert!(fx.asked(C).is_empty(), "a third node was asked");
    fx.assert_failover_unused();
}

#[test]
fn failed_send_pending_cannot_decide() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    // Both nodes of the pair return the transaction and have no receipt of it.
    fx.not_in_contract(&[A, B, C]);
    assert_cannot_decide(fx.payment_after_failed_send(), "it is not mined");
    // One node of the pair alone returns it: a returned transaction is taken from one node.
    fx.unknown_to(&[A, C]);
    assert_cannot_decide(fx.payment_after_failed_send(), "it is not mined");
    fx.assert_failover_unused();
}

#[test]
fn failed_send_known_to_a_node_beside_the_pair_cannot_decide() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.not_in_contract(&[A, B, C]);
    // The pair does not return the transaction and shows its nonce as used; node C returns it.
    fx.unknown_to(&[A, B]);
    fx.nonce_used_on(&[A, B], true);
    assert_cannot_decide(
        fx.payment_after_failed_send(),
        "another node of the coin returns the transaction of the failed send",
    );
    // Once node C does not return it either, the answer is "not sent".
    fx.unknown_to(&[C]);
    assert_eq!(fx.payment_after_failed_send(), Ok(None));
    fx.assert_failover_unused();
}

#[test]
fn failed_send_mined_while_the_contract_holds_no_payment_cannot_decide() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.not_in_contract(&[A, B, C]);
    fx.mined_on(&[A, B], true);
    assert_cannot_decide(
        fx.payment_after_failed_send(),
        "is mined, but the swap contract does not report the payment",
    );
}

#[test]
fn failed_send_differing_or_missing_answers_cannot_decide() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.not_in_contract(&[A, B, C]);
    // Node A does not return the transaction; node B shows it mined and failed.
    fx.unknown_to(&[A, C]);
    fx.mined_on(&[B], false);
    assert_cannot_decide(fx.payment_after_failed_send(), "the nodes disagree");

    fx.set(B, |node| node.down = true);
    fx.set(C, |node| node.down = true);
    assert_cannot_decide(fx.payment_after_failed_send(), "fewer than two nodes answered");
    fx.assert_failover_unused();
}

#[test]
fn failed_send_under_a_trusted_node() {
    let fx = Fixture::eth(&[A, B], trusting("b.example:8545", &[A, B]));
    fx.not_in_contract(&[B]);
    fx.unknown_to(&[B]);
    // The trusted node shows the nonce as unused: the transaction can still be mined. Node A is not asked.
    assert_cannot_decide(
        fx.payment_after_failed_send(),
        "no node returns the transaction of the failed send, but its nonce is unused, so it can still be mined",
    );
    assert!(fx.asked(A).is_empty(), "a node beside the trusted one was asked");

    // The trusted node shows the nonce as used. Node A, which is not the trusted one, returns the transaction:
    // that counts.
    fx.nonce_used_on(&[B], true);
    assert_cannot_decide(
        fx.payment_after_failed_send(),
        "another node of the coin returns the transaction of the failed send",
    );
    fx.unknown_to(&[A]);
    assert_eq!(fx.payment_after_failed_send(), Ok(None));

    fx.set(B, |node| node.down = true);
    assert_cannot_decide(fx.payment_after_failed_send(), "the trusted node did not answer");
    fx.assert_failover_unused();
}

#[test]
fn failed_send_without_a_policy_is_read_through_the_failover_provider() {
    let fx = Fixture::eth(&[A], SwapEvidencePolicy::NotAdopted);
    fx.failover_follows(A);
    assert_eq!(fx.payment_after_failed_send(), fx.found());

    // No payment in the contract; the node returns the transaction without a receipt.
    fx.not_in_contract(&[A]);
    assert_cannot_decide(fx.payment_after_failed_send(), "it is not mined");

    fx.mined_on(&[A], true);
    assert_cannot_decide(
        fx.payment_after_failed_send(),
        "is mined, but the swap contract does not report the payment",
    );

    fx.mined_on(&[A], false);
    assert_eq!(fx.payment_after_failed_send(), Ok(None));

    // Until here every read went through the failover provider.
    assert!(fx.asked(A).is_empty(), "a node was asked beside the failover provider");

    // The failover provider does not return the transaction, and the sender's count at the latest block shows the
    // nonce as unused: the transaction can still be mined.
    fx.set(A, |node| node.receipt = None);
    fx.unknown_to(&[A]);
    assert_cannot_decide(
        fx.payment_after_failed_send(),
        "no node returns the transaction of the failed send, but its nonce is unused, so it can still be mined",
    );
    assert!(fx.asked(A).is_empty(), "a node was asked beside the failover provider");
    assert_eq!(
        fx.asked(FAILOVER).last().map(String::as_str),
        Some("eth_getTransactionCount")
    );

    // The count shows the nonce as used: every node of the coin is asked for the transaction once more.
    fx.nonce_used_on(&[A], true);
    assert_eq!(fx.payment_after_failed_send(), Ok(None));
    assert_eq!(fx.asked(A), ["eth_getTransactionByHash"]);

    fx.set(A, |node| node.down = true);
    let err = fx.payment_after_failed_send().unwrap_err();
    assert!(
        !err.contains("connection refused"),
        "the error carries the text of the failed request"
    );
    assert_cannot_decide(Err(err), "the read of the payment state failed");
}

#[test]
fn failed_send_without_a_policy_known_to_another_node_cannot_decide() {
    let fx = Fixture::eth(&[A, B], SwapEvidencePolicy::NotAdopted);
    fx.failover_follows(A);
    fx.not_in_contract(&[A, B]);
    // The node behind the failover provider does not return the transaction and shows its nonce as used; node B
    // returns it.
    fx.unknown_to(&[A]);
    fx.nonce_used_on(&[A], true);
    assert_cannot_decide(
        fx.payment_after_failed_send(),
        "another node of the coin returns the transaction of the failed send",
    );
    assert_eq!(fx.asked(B), ["eth_getTransactionByHash"]);

    // A node that does not answer says nothing; once node B does not return it either, the answer is "not sent".
    fx.set(B, |node| node.down = true);
    assert_eq!(fx.payment_after_failed_send(), Ok(None));
    fx.set(B, |node| {
        node.down = false;
        node.knows_payment = false;
    });
    assert_eq!(fx.payment_after_failed_send(), Ok(None));
}

#[test]
fn a_kept_transaction_that_is_not_the_payment_call_of_the_swap_has_no_read() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    // A call of another function of the swap contract.
    let claim = fx.claim(&SECRET, 95).tx;
    assert!(
        fx.sent_after_failed_send(&claim.into()).is_none(),
        "a claim call was taken for the payment call"
    );
    // The payment call of another swap.
    let other_id = fx.coin.etomic_swap_id(TIME_LOCK + 1, &secret_hash());
    let data = SWAP_CONTRACT
        .function("ethPayment")
        .unwrap()
        .encode_input(&[
            Token::FixedBytes(other_id),
            Token::Address(fx.coin.my_address),
            Token::FixedBytes(secret_hash()),
            Token::Uint(U256::from(TIME_LOCK + 1)),
        ])
        .unwrap();
    let other_payment = sign(&fx.coin, paid_wei(), data);
    assert!(
        fx.sent_after_failed_send(&other_payment.into()).is_none(),
        "the payment call of another swap was taken for this swap's"
    );
    // A transaction of another coin family.
    let utxo = TransactionEnum::UtxoTx(crate::UtxoTx::default());
    assert!(
        fx.sent_after_failed_send(&utxo).is_none(),
        "a transaction of another family was taken for the payment call"
    );
    assert!(
        fx.world.seen.lock().unwrap().is_empty(),
        "a node was asked although the coin has no read for the kept transaction"
    );
}

/// The swap machine acts on one answer of the read: no node returns the kept transaction and its nonce is unused.
/// It is recognized on every path of the read, and no other answer that cannot decide is taken for it.
#[test]
fn only_the_answer_of_an_unused_nonce_is_recognized_as_such() {
    use crate::swap_evidence::is_failed_send_nonce_unused;

    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.not_in_contract(&[A, B, C]);
    // The nodes return the transaction, and it is not mined.
    let pending = fx.payment_after_failed_send().unwrap_err();
    assert!(is_undetermined(&pending), "a pending transaction was decided");
    assert!(
        !is_failed_send_nonce_unused(&pending),
        "a pending transaction was taken for one that no node returns"
    );
    fx.unknown_to(&[A, B, C]);
    let unused = fx.payment_after_failed_send().unwrap_err();
    assert!(
        is_failed_send_nonce_unused(&unused),
        "the answer of an unused nonce was not recognized"
    );
    // The nodes of the pair differ on the nonce.
    fx.nonce_used_on(&[A], true);
    let differing = fx.payment_after_failed_send().unwrap_err();
    assert!(
        !is_failed_send_nonce_unused(&differing),
        "differing nodes were taken for an unused nonce"
    );
    // The pair shows the nonce as used, and another node returns the transaction.
    fx.nonce_used_on(&[B], true);
    fx.set(C, |node| node.knows_payment = true);
    let held_elsewhere = fx.payment_after_failed_send().unwrap_err();
    assert!(
        !is_failed_send_nonce_unused(&held_elsewhere),
        "a transaction that a node returns was taken for one that no node returns"
    );

    // The trusted node alone.
    let fx = Fixture::eth(&[A, B], trusting("b.example:8545", &[A, B]));
    fx.not_in_contract(&[B]);
    fx.unknown_to(&[B]);
    assert!(
        is_failed_send_nonce_unused(&fx.payment_after_failed_send().unwrap_err()),
        "the answer of an unused nonce of the trusted node was not recognized"
    );
    fx.set(B, |node| node.down = true);
    assert!(
        !is_failed_send_nonce_unused(&fx.payment_after_failed_send().unwrap_err()),
        "a trusted node without an answer was taken for an unused nonce"
    );

    // Without a policy, through the failover provider.
    let fx = Fixture::eth(&[A], SwapEvidencePolicy::NotAdopted);
    fx.failover_follows(A);
    fx.not_in_contract(&[A]);
    fx.unknown_to(&[A]);
    assert!(
        is_failed_send_nonce_unused(&fx.payment_after_failed_send().unwrap_err()),
        "the answer of an unused nonce of the failover provider was not recognized"
    );
}

// ---- the re-broadcast of the transaction a failed send kept ----

const NO_FUNDS: SendAnswer = SendAnswer::Error("insufficient funds for gas * price + value");

#[test]
fn a_rebroadcast_that_a_node_accepts_is_held_and_its_nonce_is_recorded() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.sends_answer(&[(A, NO_FUNDS), (B, SendAnswer::NoAnswer), (C, SendAnswer::Accepts)]);
    assert_eq!(fx.recorded_nonce(), None);
    assert_eq!(fx.rebroadcast_payment(), crate::PaymentRebroadcast::Held);
    assert_eq!(fx.sent_to(C), 1);
    assert_eq!(
        fx.recorded_nonce(),
        Some(fx.payment.nonce),
        "the nonce of the transaction a node accepted is not recorded"
    );
    fx.assert_failover_unused();
}

#[test]
fn a_rebroadcast_to_a_node_that_already_has_the_transaction_is_held() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.sends_answer(&[
        (A, SendAnswer::NoAnswer),
        (B, SendAnswer::Error("nonce too low")),
        (C, SendAnswer::Error("already known")),
    ]);
    assert_eq!(fx.rebroadcast_payment(), crate::PaymentRebroadcast::Held);
    assert_eq!(fx.recorded_nonce(), Some(fx.payment.nonce));
    fx.assert_failover_unused();
}

#[test]
fn a_rebroadcast_that_every_node_refuses_is_refused_and_records_no_nonce() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.sends_answer(&[
        (A, NO_FUNDS),
        (B, SendAnswer::Error("replacement transaction underpriced")),
        (C, SendAnswer::Error("nonce too low")),
    ]);
    assert_eq!(fx.rebroadcast_payment(), crate::PaymentRebroadcast::Refused);
    // Every node of the coin was sent the transaction, once, whatever the policy of the reads is.
    for node in [A, B, C] {
        assert_eq!(fx.sent_to(node), 1);
    }
    assert_eq!(
        fx.recorded_nonce(),
        None,
        "a nonce is recorded although no node took the transaction"
    );
    fx.assert_failover_unused();
}

#[test]
fn a_rebroadcast_that_not_every_node_answers_stays_open() {
    let fx = Fixture::eth(&[A, B, C], trusting("b.example:8545", &[A, B, C]));
    fx.sends_answer(&[(A, NO_FUNDS), (B, SendAnswer::NoAnswer), (C, NO_FUNDS)]);
    assert_eq!(fx.rebroadcast_payment(), crate::PaymentRebroadcast::Open);
    // A trusted node of the reads does not narrow the nodes of a broadcast.
    for node in [A, B, C] {
        assert_eq!(fx.sent_to(node), 1);
    }
    fx.sends_answer(&[
        (A, SendAnswer::NoAnswer),
        (B, SendAnswer::NoAnswer),
        (C, SendAnswer::NoAnswer),
    ]);
    assert_eq!(fx.rebroadcast_payment(), crate::PaymentRebroadcast::Open);
    assert_eq!(fx.recorded_nonce(), None);
    fx.assert_failover_unused();
}

/// A re-broadcast of the kept payment to nodes that all answer a JSON-RPC error which says nothing about the
/// transaction stays open: no node refused the transaction.
#[test]
fn a_rebroadcast_that_gets_no_answer_about_the_transaction_stays_open() {
    const LIMIT: SendAnswer = SendAnswer::ErrorCode(-32005, "limit exceeded");
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.sends_answer(&[(A, LIMIT), (B, LIMIT), (C, LIMIT)]);
    assert_eq!(fx.rebroadcast_payment(), crate::PaymentRebroadcast::Open);
    for node in [A, B, C] {
        assert_eq!(fx.sent_to(node), 1);
    }
    // One such node beside nodes that refuse the transaction leaves it open too.
    fx.sends_answer(&[
        (A, NO_FUNDS),
        (B, SendAnswer::ErrorCode(-32603, "Internal error")),
        (C, SendAnswer::Error("nonce too low")),
    ]);
    assert_eq!(fx.rebroadcast_payment(), crate::PaymentRebroadcast::Open);
    fx.sends_answer(&[
        (A, SendAnswer::Error("Too Many Requests")),
        (B, SendAnswer::ErrorCode(429, "slow down")),
        (C, NO_FUNDS),
    ]);
    assert_eq!(fx.rebroadcast_payment(), crate::PaymentRebroadcast::Open);
    assert_eq!(
        fx.recorded_nonce(),
        None,
        "a nonce is recorded although no node took the transaction"
    );
    fx.assert_failover_unused();
}

#[test]
fn a_kept_transaction_that_is_not_the_payment_call_of_the_swap_is_not_broadcast_again() {
    // No node has an answer to a sent transaction: a node that is sent one fails the test.
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let claim = fx.claim(&SECRET, 95).tx;
    assert!(
        fx.rebroadcast(&claim.into()).is_none(),
        "a claim call was taken for the payment call"
    );
    let other_id = fx.coin.etomic_swap_id(TIME_LOCK + 1, &secret_hash());
    let data = SWAP_CONTRACT
        .function("ethPayment")
        .unwrap()
        .encode_input(&[
            Token::FixedBytes(other_id),
            Token::Address(fx.coin.my_address),
            Token::FixedBytes(secret_hash()),
            Token::Uint(U256::from(TIME_LOCK + 1)),
        ])
        .unwrap();
    let other_payment = sign(&fx.coin, paid_wei(), data);
    assert!(
        fx.rebroadcast(&other_payment.into()).is_none(),
        "the payment call of another swap was taken for this swap's"
    );
    let utxo = TransactionEnum::UtxoTx(crate::UtxoTx::default());
    assert!(
        fx.rebroadcast(&utxo).is_none(),
        "a transaction of another family was taken for the payment call"
    );
    assert!(
        fx.world.seen.lock().unwrap().is_empty(),
        "a node was asked although the coin has no re-broadcast for the kept transaction"
    );
    assert_eq!(fx.recorded_nonce(), None);
}

#[test]
fn a_rebroadcast_of_a_token_sends_its_payment_call_and_no_approval() {
    let token_addr = Address::from_slice(&hex::decode("c0eb7aed740e1796992a08962c15661bdeb58003").unwrap());
    let coin_type = EthCoinType::Erc20 {
        platform: "ETH".to_string(),
        token_addr,
    };
    let fx = Fixture::new(coin_type, &[A, B], listed(&[A, B]), TIME_LOCK);
    let data = ERC20_CONTRACT
        .function("approve")
        .unwrap()
        .encode_input(&[
            Token::Address(fx.coin.swap_contract_address),
            Token::Uint(U256::max_value()),
        ])
        .unwrap();
    let approval = fx
        .coin
        .sign_tx_for_send(UnSignedEthTx {
            nonce: next_nonce(),
            value: 0.into(),
            action: Action::Call(token_addr),
            data,
            gas: 100_000.into(),
            gas_price: 1_000_000_000u64.into(),
        })
        .unwrap();
    assert!(
        fx.rebroadcast(&approval.into()).is_none(),
        "the approval of a token was taken for the payment call"
    );
    assert!(fx.world.seen.lock().unwrap().is_empty(), "a node was sent the approval");

    fx.sends_answer(&[(A, SendAnswer::Accepts), (B, SendAnswer::Accepts)]);
    assert_eq!(fx.rebroadcast_payment(), crate::PaymentRebroadcast::Held);
    assert_eq!(fx.recorded_nonce(), Some(fx.payment.nonce));
}

#[test]
fn failed_send_of_a_token_reads_its_payment_call_and_no_approval() {
    let token_addr = Address::from_slice(&hex::decode("c0eb7aed740e1796992a08962c15661bdeb58003").unwrap());
    let coin_type = EthCoinType::Erc20 {
        platform: "ETH".to_string(),
        token_addr,
    };
    let fx = Fixture::new(coin_type, &[A, B], listed(&[A, B]), TIME_LOCK);
    fx.not_in_contract(&[A, B]);
    fx.unknown_to(&[A, B]);
    fx.nonce_used_on(&[A, B], true);
    assert_eq!(fx.payment_after_failed_send(), Ok(None));

    // The approval a token payment may send first is a call of the token contract: when the send ended there,
    // no payment was signed, and the coin has no read for the approval.
    let data = ERC20_CONTRACT
        .function("approve")
        .unwrap()
        .encode_input(&[
            Token::Address(fx.coin.swap_contract_address),
            Token::Uint(U256::max_value()),
        ])
        .unwrap();
    let approval = fx
        .coin
        .sign_tx_for_send(UnSignedEthTx {
            nonce: next_nonce(),
            value: 0.into(),
            action: Action::Call(token_addr),
            data,
            gas: 200_000.into(),
            gas_price: 1_000_000_000u64.into(),
        })
        .unwrap();
    assert!(
        fx.sent_after_failed_send(&approval.into()).is_none(),
        "the approval of a token was taken for the payment call"
    );
}

// ---- the read and the re-broadcast of a kept transaction that is no payment call (CRD ch.51 §51.6M R141, R142
// item 3; CRD ch.35, status note of 2026-12-13 after R35.1.12) ----

use crate::KeptTransactionState;

impl Fixture {
    /// A claim call the coin's own address signed. From now on the nodes answer about it where they answered about
    /// the payment: they return it by its hash, give its receipt, count its sender's transactions, and are sent its
    /// bytes.
    fn kept_claim(&self) -> SignedEthTx {
        let claim = self.claim(&SECRET, 95).tx;
        *self.world.payment.lock().unwrap() = Some(claim.clone());
        claim
    }

    /// The read of the kept transaction `kept`, for which the coin has the read.
    fn kept_state(&self, kept: &SignedEthTx) -> Result<KeptTransactionState, String> {
        let read = self
            .coin
            .read_kept_transaction(&kept.clone().into())
            .expect("the coin has the read for a transaction its own address signed");
        block_on(read.compat())
    }

    /// The nodes `urls` report a transaction count of the signer above the nonce of `kept` (`used`) or equal to it.
    fn nonce_of_kept_used_on(&self, urls: &[&str], kept: &SignedEthTx, used: bool) {
        let count = if used { kept.nonce + 1 } else { kept.nonce };
        for url in urls {
            self.set(url, |node| node.sender_count = count);
        }
    }

    /// The broadcast of the kept transaction `kept` once more; `None` when the coin has no such op for it.
    fn rebroadcast_kept(&self, kept: &TransactionEnum) -> Option<crate::PaymentRebroadcast> {
        let kind = crate::KeptTransactionKind::ClaimOrRefund;
        block_on(self.coin.rebroadcast_kept_transaction(kept, kind))
    }

    /// Whether any node, or the failover provider, was asked for a state of the swap contract.
    fn contract_was_asked(&self) -> bool {
        let seen = self.world.seen.lock().unwrap();
        seen.iter().any(|(_, method, _)| method == "eth_call")
    }
}

/// Asserts that `answer` of the read of a kept transaction cannot decide: an error with the undetermined mark and
/// `reason` in its text, which is not taken for the answer of an unused nonce.
fn assert_kept_undetermined(answer: Result<KeptTransactionState, String>, reason: &str) {
    let Err(text) = answer else {
        panic!("an answer that cannot decide was given as a decided one");
    };
    assert!(is_undetermined(&text), "the error does not carry the undetermined mark");
    assert!(text.contains(reason), "the error does not name its reason");
    assert!(
        !crate::swap_evidence::is_failed_send_nonce_unused(&text),
        "another answer was taken for the one of an unused nonce"
    );
    assert!(!text.contains("http://"), "the error names a node by a URL");
}

/// Held: a node returns the kept transaction and it is not mined, also when one node alone returns it; or it is
/// mined and succeeded. The read asks no state of the swap contract.
#[test]
fn a_kept_claim_that_a_node_returns_or_that_is_mined_and_succeeded_is_held() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    let claim = fx.kept_claim();
    assert_eq!(fx.kept_state(&claim), Ok(KeptTransactionState::Held));
    // A node that is asked: its latest block, the transaction, then its receipt. A returned transaction is taken
    // from one node, so the read may end before every node was asked all three.
    let requests = [
        "eth_getBlockByNumber",
        "eth_getTransactionByHash",
        "eth_getTransactionReceipt",
    ];
    let mut asked_in_full = 0;
    for node in [A, B, C] {
        let asked = fx.asked(node);
        assert!(
            asked.len() <= requests.len() && asked == requests[..asked.len()],
            "a node was asked other requests than those of the read"
        );
        asked_in_full += usize::from(asked.len() == requests.len());
    }
    assert!(asked_in_full >= 1, "no node was asked the three requests of the read");

    // One node of the pair alone returns it: a returned transaction is taken from one node.
    fx.unknown_to(&[A, C]);
    assert_eq!(fx.kept_state(&claim), Ok(KeptTransactionState::Held));

    fx.set(A, |node| node.knows_payment = true);
    fx.mined_on(&[A, B], true);
    assert_eq!(fx.kept_state(&claim), Ok(KeptTransactionState::Held));
    assert!(!fx.contract_was_asked(), "the read asked a state of the swap contract");
    fx.assert_failover_unused();
}

/// Mined and failed is an answer of its own: the swap machine reads it by its step.
#[test]
fn a_kept_claim_that_is_mined_and_failed_is_answered_as_such() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    let claim = fx.kept_claim();
    fx.mined_on(&[A, B], false);
    assert_eq!(fx.kept_state(&claim), Ok(KeptTransactionState::MinedFailed));
    assert!(fx.asked(C).is_empty(), "a third node was asked");
    assert!(!fx.contract_was_asked(), "the read asked a state of the swap contract");
    fx.assert_failover_unused();
}

/// Gone: no node returns the kept transaction and the signer's count is above its nonce. Every node of the coin is
/// asked for it once more; one that returns it leaves the answer undetermined.
#[test]
fn a_kept_claim_that_no_node_returns_with_its_nonce_used_is_gone() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    let claim = fx.kept_claim();
    fx.unknown_to(&[A, B]);
    fx.nonce_of_kept_used_on(&[A, B], &claim, true);
    // Node C, beside the pair, returns it.
    assert_kept_undetermined(
        fx.kept_state(&claim),
        "another node of the coin returns the transaction of the failed send",
    );
    fx.unknown_to(&[C]);
    assert_eq!(fx.kept_state(&claim), Ok(KeptTransactionState::Gone));
    assert_eq!(
        fx.asked(C),
        ["eth_getTransactionByHash", "eth_getTransactionByHash"],
        "the node beside the pair was not asked for the transaction once per read"
    );
    assert!(!fx.contract_was_asked(), "the read asked a state of the swap contract");
    fx.assert_failover_unused();
}

/// Not taken: no node returns the kept transaction and its nonce is unused. The error is the one the swap machine
/// recognizes.
#[test]
fn a_kept_claim_that_no_node_returns_with_its_nonce_unused_is_not_taken() {
    use crate::swap_evidence::is_failed_send_nonce_unused;

    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    let claim = fx.kept_claim();
    fx.unknown_to(&[A, B, C]);
    // The signer's count is zero, and then the nonce itself: in both the transaction can still be mined.
    for at_the_nonce in [false, true] {
        if at_the_nonce {
            fx.nonce_of_kept_used_on(&[A, B, C], &claim, false);
        }
        let text = fx.kept_state(&claim).unwrap_err();
        assert!(is_undetermined(&text), "the error does not carry the undetermined mark");
        assert!(
            is_failed_send_nonce_unused(&text),
            "the answer of an unused nonce was not recognized"
        );
        assert!(!text.contains("http://"), "the error names a node by a URL");
    }
    assert!(!fx.contract_was_asked(), "the read asked a state of the swap contract");
    fx.assert_failover_unused();
}

/// Undetermined under agreed reads: the nodes of the pair disagree, or fewer than two answer.
#[test]
fn a_kept_claim_on_which_the_nodes_disagree_is_undetermined() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    let claim = fx.kept_claim();
    fx.unknown_to(&[A, B, C]);
    // Node A shows the nonce as used, node B as unused.
    fx.nonce_of_kept_used_on(&[A], &claim, true);
    fx.nonce_of_kept_used_on(&[B], &claim, false);
    assert_kept_undetermined(fx.kept_state(&claim), "the nodes disagree");
    assert!(fx.asked(C).is_empty(), "a third node was asked to outvote the pair");

    // Node A does not return the transaction; node B shows it mined and failed.
    fx.set(B, |node| node.knows_payment = true);
    fx.mined_on(&[B], false);
    assert_kept_undetermined(fx.kept_state(&claim), "the nodes disagree");

    fx.set(B, |node| node.down = true);
    fx.set(C, |node| node.down = true);
    assert_kept_undetermined(fx.kept_state(&claim), "fewer than two nodes answered");
    fx.assert_failover_unused();
}

/// Without agreed reads the requests go once through the node failover, with the same answers; a read that fails
/// is undetermined, and its error carries no text of the failed request.
#[test]
fn a_kept_claim_without_a_policy_is_read_through_the_failover_provider() {
    let fx = Fixture::eth(&[A, B], SwapEvidencePolicy::NotAdopted);
    let claim = fx.kept_claim();
    fx.failover_follows(A);
    assert_eq!(fx.kept_state(&claim), Ok(KeptTransactionState::Held));
    fx.mined_on(&[A], true);
    assert_eq!(fx.kept_state(&claim), Ok(KeptTransactionState::Held));
    fx.mined_on(&[A], false);
    assert_eq!(fx.kept_state(&claim), Ok(KeptTransactionState::MinedFailed));
    assert!(
        fx.asked(A).is_empty() && fx.asked(B).is_empty(),
        "a node was asked beside the failover provider"
    );

    // The failover provider does not return the transaction: the signer's count at the latest block decides.
    fx.set(A, |node| node.receipt = None);
    fx.unknown_to(&[A]);
    let unused = fx.kept_state(&claim).unwrap_err();
    assert!(
        crate::swap_evidence::is_failed_send_nonce_unused(&unused),
        "the answer of an unused nonce was not recognized"
    );
    // The count shows the nonce as used: every node of the coin is asked once more, and node B returns it.
    fx.nonce_of_kept_used_on(&[A], &claim, true);
    assert_kept_undetermined(
        fx.kept_state(&claim),
        "another node of the coin returns the transaction of the failed send",
    );
    fx.unknown_to(&[B]);
    assert_eq!(fx.kept_state(&claim), Ok(KeptTransactionState::Gone));
    assert!(!fx.contract_was_asked(), "the read asked a state of the swap contract");

    fx.set(A, |node| node.down = true);
    let err = fx.kept_state(&claim).unwrap_err();
    assert!(
        !err.contains("connection refused"),
        "the error carries the text of the failed request"
    );
    assert!(
        err.starts_with("Undetermined what became of the kept transaction: "),
        "the error does not start as an error of this read"
    );
    assert_kept_undetermined(Err(err), "the read of the transaction of the failed send failed");
}

/// A coin of the TRON family, a transaction of another coin family and a transaction another address signed: the
/// coin has neither the read nor the broadcast, and no node is asked.
#[test]
fn a_tron_coin_another_family_and_another_signer_have_no_read_and_no_broadcast_of_a_kept_transaction() {
    let mut fx = Fixture::eth(&[A, B], listed(&[A, B]));
    let claim = fx.kept_claim();

    let utxo = TransactionEnum::UtxoTx(crate::UtxoTx::default());
    assert!(
        fx.coin.read_kept_transaction(&utxo).is_none(),
        "the coin has a read for a transaction of another family"
    );
    assert!(
        fx.rebroadcast_kept(&utxo).is_none(),
        "the coin broadcasts a transaction of another family"
    );

    let other_key = KeyPair::from_secret_slice(&[7u8; 32]).unwrap();
    assert_ne!(other_key.address(), fx.coin.my_address);
    let foreign: TransactionEnum = UnSignedEthTx {
        nonce: next_nonce(),
        value: 0.into(),
        action: Action::Call(fx.coin.swap_contract_address),
        data: claim.data.clone(),
        gas: 200_000.into(),
        gas_price: 1_000_000_000u64.into(),
    }
    .sign(other_key.secret(), fx.coin.chain_id)
    .into();
    assert!(
        fx.coin.read_kept_transaction(&foreign).is_none(),
        "the coin has a read for a transaction another address signed"
    );
    assert!(
        fx.rebroadcast_kept(&foreign).is_none(),
        "the coin broadcasts a transaction another address signed"
    );

    // The same coin as a coin of the TRON family, with the transaction its own address signed.
    let own: TransactionEnum = claim.into();
    assert!(
        fx.coin.read_kept_transaction(&own).is_some(),
        "the EVM coin has no read for a transaction its own address signed"
    );
    let token_addr = Address::from_slice(&hex::decode("c0eb7aed740e1796992a08962c15661bdeb58003").unwrap());
    let tron_family = [EthCoinType::Tron, EthCoinType::Trc20 {
        platform: "TRX".to_string(),
        token_addr,
    }];
    for tron_type in tron_family {
        Arc::get_mut(&mut fx.coin.0).expect("the coin is not shared").coin_type = tron_type;
        assert!(
            fx.coin.read_kept_transaction(&own).is_none(),
            "a coin of the TRON family has the read"
        );
        assert!(
            fx.rebroadcast_kept(&own).is_none(),
            "a coin of the TRON family broadcasts a kept transaction"
        );
    }
    assert!(
        fx.world.seen.lock().unwrap().is_empty(),
        "a node was asked although the coin has neither op for the kept transaction"
    );
    assert_eq!(fx.recorded_nonce(), None);
}

/// The broadcast of a kept transaction that is no payment call: held when a node takes it, and its nonce is
/// recorded as that of an accepted broadcast.
#[test]
fn the_rebroadcast_of_a_kept_claim_that_a_node_takes_is_held_and_its_nonce_is_recorded() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    let claim = fx.kept_claim();
    fx.sends_answer(&[(A, NO_FUNDS), (B, SendAnswer::NoAnswer), (C, SendAnswer::Accepts)]);
    assert_eq!(fx.recorded_nonce(), None);
    assert_eq!(
        fx.rebroadcast_kept(&claim.clone().into()),
        Some(crate::PaymentRebroadcast::Held)
    );
    for node in [A, B, C] {
        assert_eq!(fx.sent_to(node), 1);
    }
    assert_eq!(
        fx.recorded_nonce(),
        Some(claim.nonce),
        "the nonce of the transaction a node accepted is not recorded"
    );
    fx.assert_failover_unused();
}

/// The same broadcast that every node refuses is refused, and one that not every node answers stays open; neither
/// records a nonce.
#[test]
fn the_rebroadcast_of_a_kept_claim_that_no_node_takes_is_refused_or_open() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    let claim: TransactionEnum = fx.kept_claim().into();
    fx.sends_answer(&[
        (A, NO_FUNDS),
        (B, SendAnswer::Error("replacement transaction underpriced")),
        (C, SendAnswer::Error("nonce too low")),
    ]);
    assert_eq!(fx.rebroadcast_kept(&claim), Some(crate::PaymentRebroadcast::Refused));
    for node in [A, B, C] {
        assert_eq!(fx.sent_to(node), 1);
    }

    fx.sends_answer(&[(A, NO_FUNDS), (B, SendAnswer::NoAnswer), (C, NO_FUNDS)]);
    assert_eq!(fx.rebroadcast_kept(&claim), Some(crate::PaymentRebroadcast::Open));
    for node in [A, B, C] {
        assert_eq!(fx.sent_to(node), 2);
    }
    assert_eq!(
        fx.recorded_nonce(),
        None,
        "a nonce is recorded although no node took the transaction"
    );
    fx.assert_failover_unused();
}

// ---- The reads of the version 2 coin methods (CRD ch.51 R100, ch.52 R18) ----

mod swap_v2_reads {
    use super::*;
    use crate::{FindPaymentSpendError, FundingTxSpend, SearchForFundingSpendErr, TakerCoinSwapOpsV2};

    /// The id of the version 2 payment of every test.
    const V2_ID: [u8; 32] = [0x71; 32];
    /// The states of the version 2 taker contract.
    const V2_TAKER_APPROVED: u8 = 2;
    const V2_MAKER_SPENT: u8 = 3;

    fn v2_fixture(urls: &[&str], policy: SwapEvidencePolicy) -> Fixture {
        let mut fx = Fixture::eth(urls, policy);
        Arc::get_mut(&mut fx.coin.0)
            .expect("the coin is not shared yet")
            .swap_v2_contracts = Some(SwapV2Contracts {
            maker_swap_v2_contract: Address::from_low_u64_be(0x21),
            taker_swap_v2_contract: Address::from_low_u64_be(0x22),
        });
        fx
    }

    /// The `ethTakerPayment` transaction that funds the swap (its first argument is the payment id).
    fn funding_tx(fx: &Fixture) -> SignedEthTx {
        let data = TAKER_SWAP_V2
            .function("ethTakerPayment")
            .unwrap()
            .encode_input(&[
                Token::FixedBytes(V2_ID.to_vec()),
                Token::Uint(U256::from(1)),
                Token::Address(Address::from_low_u64_be(0x33)),
                Token::FixedBytes(vec![0x44; 20]),
                Token::FixedBytes(vec![0x55; 20]),
                Token::Uint(U256::from(TIME_LOCK)),
                Token::Uint(U256::from(TIME_LOCK + 100)),
            ])
            .unwrap();
        sign(&fx.coin, paid_wei(), data)
    }

    /// The `takerPaymentApprove` transaction of the taker payment (its first argument is the payment id).
    fn taker_payment_tx(fx: &Fixture) -> SignedEthTx {
        let data = TAKER_SWAP_V2
            .function("takerPaymentApprove")
            .unwrap()
            .encode_input(&[
                Token::FixedBytes(V2_ID.to_vec()),
                Token::Uint(paid_wei()),
                Token::Uint(U256::from(1)),
                Token::Address(Address::from_low_u64_be(0x33)),
                Token::FixedBytes(vec![0x44; 20]),
                Token::FixedBytes(vec![0x55; 20]),
                Token::Address(Address::zero()),
            ])
            .unwrap();
        sign(&fx.coin, 0.into(), data)
    }

    /// The `TakerPaymentSpent` log of the payment in `block`, with the transaction that spends it.
    fn spend_of_taker_payment(fx: &Fixture, block: u64) -> Spend {
        Spend {
            event: "TakerPaymentSpent",
            block,
            tx: sign(&fx.coin, 0.into(), vec![1, 2, 3, 4]),
            data: [V2_ID.as_slice(), &[0x66; 32][..]].concat(),
        }
    }

    fn search_funding(fx: &Fixture) -> Result<Option<FundingTxSpend<EthCoin>>, SearchForFundingSpendErr> {
        block_on(fx.coin.search_for_taker_funding_spend(&funding_tx(fx), 80, &[0x55; 20]))
    }

    fn rpc_text(error: &SearchForFundingSpendErr) -> &str {
        match error {
            SearchForFundingSpendErr::Rpc(text) => text,
            other => panic!("not a transient read error: {other:?}"),
        }
    }

    fn find_spend(fx: &Fixture, wait_secs: i64) -> Result<SignedEthTx, FindPaymentSpendError> {
        let wait_until = ((now_ms() / 1000) as i64 + wait_secs) as u64;
        block_on(
            fx.coin
                .find_taker_payment_spend_tx(&taker_payment_tx(fx), 80, wait_until),
        )
        .map_err(|e| e.into_inner())
    }

    fn transport_text(error: &FindPaymentSpendError) -> &str {
        match error {
            FindPaymentSpendError::Transport(text) => text,
            other => panic!("not an undetermined read: {other:?}"),
        }
    }

    /// The search for the funding spend: two nodes that show the payment as approved decide "spent into the taker
    /// payment", two that show it as not approved decide "not spent". Each node is read at its own tip.
    #[test]
    fn funding_spend_two_agreeing_nodes_decide() {
        let fx = v2_fixture(&[A, B, C], listed(&[A, B, C]));
        assert!(matches!(search_funding(&fx), Ok(None)));
        fx.set(A, |node| node.states.push((95, V2_TAKER_APPROVED)));
        fx.set(B, |node| node.states.push((95, V2_TAKER_APPROVED)));
        assert!(matches!(
            search_funding(&fx),
            Ok(Some(FundingTxSpend::TransferredToTakerPayment(_)))
        ));
        assert_eq!(fx.call_blocks(A).last(), Some(&100));
        assert!(fx.asked(C).is_empty(), "a third node was asked: {:?}", fx.asked(C));
        fx.assert_failover_unused();
    }

    /// Nodes that differ, a failing node, and tips too far apart leave the search undetermined: a transient read
    /// error with the marker, never "not spent".
    #[test]
    fn funding_spend_differing_or_failing_nodes_are_undetermined() {
        let fx = v2_fixture(&[A, B, C], listed(&[A, B, C]));
        fx.set(A, |node| node.states.push((95, V2_TAKER_APPROVED)));
        let error = search_funding(&fx).expect_err("the nodes differ");
        assert!(is_undetermined(rpc_text(&error)), "{error}");
        assert_undetermined(rpc_text(&error), "the nodes disagree");
        assert!(fx.asked(C).is_empty(), "a third node was asked");

        fx.set(B, |node| node.down = true);
        fx.set(C, |node| node.down = true);
        assert_undetermined(
            rpc_text(&search_funding(&fx).expect_err("one answer")),
            "fewer than two nodes answered",
        );

        let fx = v2_fixture(&[A, B], listed(&[A, B]));
        fx.set(B, |node| node.timestamp = TIP_TIME - 61);
        assert_undetermined(
            rpc_text(&search_funding(&fx).expect_err("the tips differ")),
            "the tips of the nodes differ too much",
        );
        fx.assert_failover_unused();
    }

    /// The trusted node's answer alone decides; a silent trusted node is undetermined; a coin with one host asks no
    /// node.
    #[test]
    fn funding_spend_of_the_trusted_node_is_taken_alone() {
        let fx = v2_fixture(&[A, B], trusting("b.example:8545", &[A, B]));
        fx.set(B, |node| node.states.push((95, V2_TAKER_APPROVED)));
        assert!(matches!(
            search_funding(&fx),
            Ok(Some(FundingTxSpend::TransferredToTakerPayment(_)))
        ));
        assert!(fx.asked(A).is_empty(), "{:?}", fx.asked(A));
        fx.set(B, |node| node.down = true);
        assert_undetermined(
            rpc_text(&search_funding(&fx).expect_err("the trusted node is silent")),
            "the trusted node did not answer",
        );

        let fx = v2_fixture(&[A, A2], listed(&[A, A2]));
        assert_undetermined(
            rpc_text(&search_funding(&fx).expect_err("too few nodes")),
            "fewer than two nodes answered",
        );
        assert!(fx.world.seen.lock().unwrap().is_empty(), "a node was asked");
    }

    /// A coin with no agreed-reads policy asks its one provider, and a failed read is an error, never "not spent".
    #[test]
    fn funding_spend_without_a_policy_reports_a_failed_read_as_an_error() {
        let fx = v2_fixture(&[A, B], SwapEvidencePolicy::NotAdopted);
        assert!(matches!(search_funding(&fx), Err(SearchForFundingSpendErr::Rpc(_))));
    }

    /// The search for the spend of the taker payment: two nodes that show it spent by the same transaction decide it.
    #[test]
    fn payment_spend_two_agreeing_nodes_decide() {
        let fx = v2_fixture(&[A, B, C], listed(&[A, B, C]));
        let spend = spend_of_taker_payment(&fx, 95);
        fx.spent_on(A, V2_MAKER_SPENT, &spend);
        fx.spent_on(B, V2_MAKER_SPENT, &spend);
        let found = find_spend(&fx, 60).expect("the spend is found");
        assert_eq!(found.tx_hash(), spend.tx.tx_hash());
        assert!(fx.asked(C).is_empty(), "a third node was asked: {:?}", fx.asked(C));
        assert_eq!(fx.call_blocks(A), [100]);
        fx.assert_failover_unused();
    }

    /// A node that refuses `eth_getLogs` for every range is a node without an answer in this read too: the two
    /// answering nodes decide, and the coin's log window stays as it is.
    #[test]
    fn payment_spend_is_decided_past_a_node_that_refuses_every_log_range() {
        let fx = v2_fixture(&[A, B, C], listed(&[A, B, C]));
        let spend = spend_of_taker_payment(&fx, 95);
        for url in [A, B, C] {
            fx.spent_on(url, V2_MAKER_SPENT, &spend);
        }
        fx.refuse_logs(A);
        let window = fx.coin.logs_window();

        let found = find_spend(&fx, 60).expect("the spend is found");
        assert_eq!(found.tx_hash(), spend.tx.tx_hash());
        assert_eq!(fx.log_ranges(A), [(80, 100), (80, 89), (80, 84), (80, 81), (80, 80)]);
        assert_eq!(fx.log_ranges(B), [(80, 100)]);
        assert_eq!(fx.log_ranges(C), [(80, 100)]);
        assert_eq!(fx.coin.logs_window(), window);
        fx.assert_failover_unused();
    }

    /// Nodes that differ, one answering, and a silent trusted node end the call at once with the marker; the
    /// trusted node alone decides.
    #[test]
    fn payment_spend_differing_or_failing_nodes_are_undetermined() {
        let fx = v2_fixture(&[A, B], listed(&[A, B]));
        let spend = spend_of_taker_payment(&fx, 95);
        fx.spent_on(A, V2_MAKER_SPENT, &spend);
        let error = find_spend(&fx, 60).expect_err("the nodes differ");
        assert!(is_undetermined(transport_text(&error)), "{error}");
        assert_undetermined(transport_text(&error), "the nodes disagree");

        // Two different spends are no agreement either.
        let other = spend_of_taker_payment(&fx, 96);
        fx.spent_on(B, V2_MAKER_SPENT, &other);
        assert_undetermined(
            transport_text(&find_spend(&fx, 60).expect_err("two spends")),
            "the nodes disagree",
        );

        fx.set(B, |node| node.down = true);
        assert_undetermined(
            transport_text(&find_spend(&fx, 60).expect_err("one answer")),
            "fewer than two nodes answered",
        );

        let fx = v2_fixture(&[A, B], trusting("b.example:8545", &[A, B]));
        let spend = spend_of_taker_payment(&fx, 95);
        fx.spent_on(B, V2_MAKER_SPENT, &spend);
        assert_eq!(
            find_spend(&fx, 60).expect("the trusted node").tx_hash(),
            spend.tx.tx_hash()
        );
        assert!(fx.asked(A).is_empty(), "{:?}", fx.asked(A));
        fx.set(B, |node| node.down = true);
        assert_undetermined(
            transport_text(&find_spend(&fx, 60).expect_err("the trusted node is silent")),
            "the trusted node did not answer",
        );
    }

    /// The time limit: a call whose limit has not passed asks its nodes before it answers "timed out", and answers
    /// it after a determined read that showed no spend; a limit that has passed answers it at once. A failed read of
    /// a coin with no policy is the marker, never "timed out".
    #[test]
    fn payment_spend_asks_before_it_times_out() {
        let fx = v2_fixture(&[A, B], listed(&[A, B]));
        let error = find_spend(&fx, 1).expect_err("no spend in time");
        assert!(matches!(error, FindPaymentSpendError::Timeout { .. }), "{error}");
        assert!(fx.asked(A).contains(&"eth_call".to_owned()), "{:?}", fx.asked(A));
        fx.forget_requests();
        let error = find_spend(&fx, -5).expect_err("the limit has passed");
        assert!(matches!(error, FindPaymentSpendError::Timeout { .. }), "{error}");

        let fx = v2_fixture(&[A, B], SwapEvidencePolicy::NotAdopted);
        let error = find_spend(&fx, 60).expect_err("the read failed");
        assert!(is_undetermined(transport_text(&error)), "{error}");
    }

    /// The confirmations of a transaction the steps wait for, from `required` of them, until `wait_secs` from now.
    fn wait_confirmations(fx: &Fixture, required: u64, wait_secs: u64) -> Result<(), String> {
        let wait_until = now_ms() / 1000 + wait_secs;
        block_on(
            fx.coin
                .wait_for_confirmations(&rlp::encode(&fx.payment), required, false, wait_until, 1)
                .compat(),
        )
    }

    /// Two nodes that both show enough confirmations take the wait; each is read at its own tip.
    #[test]
    fn confirmations_two_agreeing_nodes_decide() {
        let fx = v2_fixture(&[A, B, C], listed(&[A, B, C]));
        fx.set(A, |node| node.receipt = Some((98, true)));
        fx.set(B, |node| node.receipt = Some((97, true)));
        wait_confirmations(&fx, 3, 5).expect("confirmed");
        assert_eq!(fx.asked(A), ["eth_getBlockByNumber", "eth_getTransactionReceipt"]);
        assert!(fx.asked(C).is_empty(), "a third node was asked: {:?}", fx.asked(C));
        fx.assert_failover_unused();
    }

    /// Two nodes that agree on too few confirmations leave a determined timeout, without the marker; a transaction
    /// that is mined and failed on both is answered with its own marker.
    #[test]
    fn confirmations_agreeing_on_too_few_or_a_failure_are_determined() {
        let fx = v2_fixture(&[A, B], listed(&[A, B]));
        fx.set(A, |node| node.receipt = Some((99, true)));
        fx.set(B, |node| node.receipt = Some((99, true)));
        let error = wait_confirmations(&fx, 5, 2).expect_err("not confirmed in time");
        assert!(error.contains("Waited too long"), "{error}");
        assert!(!is_undetermined(&error), "{error}");

        fx.set(A, |node| node.receipt = Some((99, false)));
        fx.set(B, |node| node.receipt = Some((99, false)));
        let error = wait_confirmations(&fx, 1, 5).expect_err("mined and failed");
        assert!(crate::swap_evidence::is_mined_and_failed(&error), "{error}");
    }

    /// Nodes that differ, one that fails, a silent trusted node and a coin with too few nodes leave the
    /// confirmation undetermined: the wait ends with the marker, never as "not confirmed". The trusted node alone
    /// decides.
    #[test]
    fn confirmations_differing_or_failing_nodes_are_undetermined() {
        let fx = v2_fixture(&[A, B], listed(&[A, B]));
        fx.set(A, |node| node.receipt = Some((98, true)));
        let error = wait_confirmations(&fx, 3, 2).expect_err("the nodes differ");
        assert!(is_undetermined(&error), "{error}");
        assert!(error.contains("Waited too long"), "{error}");

        fx.set(B, |node| node.down = true);
        let error = wait_confirmations(&fx, 3, 2).expect_err("one answer");
        assert!(
            is_undetermined(&error) && error.contains("fewer than two nodes answered"),
            "{error}"
        );

        let fx = v2_fixture(&[A, B], trusting("b.example:8545", &[A, B]));
        fx.set(B, |node| node.receipt = Some((98, true)));
        wait_confirmations(&fx, 3, 5).expect("the trusted node alone decides");
        assert!(fx.asked(A).is_empty(), "{:?}", fx.asked(A));
        fx.set(B, |node| node.down = true);
        let error = wait_confirmations(&fx, 3, 2).expect_err("the trusted node is silent");
        assert!(is_undetermined(&error), "{error}");

        let fx = v2_fixture(&[A, A2], listed(&[A, A2]));
        let error = wait_confirmations(&fx, 3, 2).expect_err("too few nodes");
        assert!(is_undetermined(&error), "{error}");
        assert!(fx.world.seen.lock().unwrap().is_empty(), "a node was asked");
    }

    /// A coin with no agreed-reads policy keeps its single provider; a wait whose last read failed ends with the
    /// marker, not as "not confirmed".
    #[test]
    fn confirmations_without_a_policy_say_undetermined_when_the_last_read_failed() {
        let fx = v2_fixture(&[A, B], SwapEvidencePolicy::NotAdopted);
        let error = wait_confirmations(&fx, 3, 2).expect_err("the provider fails");
        assert!(error.contains("Waited too long"), "{error}");
        assert!(is_undetermined(&error), "{error}");
    }

    /// What the search for the funding spend answers.
    type FundingSearch = Result<Option<FundingTxSpend<EthCoin>>, SearchForFundingSpendErr>;

    /// The search for the funding spend in a relaxing scope, with the number of reads that took a single answer.
    fn relaxed_search_funding(fx: &Fixture) -> (FundingSearch, usize) {
        let funding = funding_tx(fx);
        relaxed(fx.coin.search_for_taker_funding_spend(&funding, 80, &[0x55; 20]))
    }

    /// The look at the taker payment in a relaxing scope, until `wait_secs` from now.
    fn relaxed_find_spend(fx: &Fixture, wait_secs: i64) -> (Result<SignedEthTx, FindPaymentSpendError>, usize) {
        let wait_until = ((now_ms() / 1000) as i64 + wait_secs) as u64;
        let payment = taker_payment_tx(fx);
        let (found, singles) = relaxed(fx.coin.find_taker_payment_spend_tx(&payment, 80, wait_until));
        (found.map_err(|e| e.into_inner()), singles)
    }

    /// CRD ch.52 T30 (CRD ch.52, the status note of 2026-12-22 after R34, item 3): with one node answering, the
    /// search for the funding spend takes its "not approved" in a relaxing scope only, under two hosts and under a
    /// coin with one host; a single "approved" is not taken.
    #[test]
    fn t52_30_a_single_not_spent_of_the_funding_is_taken_only_in_a_relaxing_scope() {
        let fx = v2_fixture(&[A, B], listed(&[A, B]));
        fx.set(B, |node| node.down = true);
        assert_undetermined(
            rpc_text(&search_funding(&fx).expect_err("one answer")),
            "fewer than two nodes answered",
        );
        let (found, singles) = relaxed_search_funding(&fx);
        assert!(matches!(found, Ok(None)));
        assert_eq!(singles, 1);

        fx.set(A, |node| node.states.push((95, V2_TAKER_APPROVED)));
        let (found, singles) = relaxed_search_funding(&fx);
        let error = found.err().expect("one node's approval");
        assert!(is_undetermined(rpc_text(&error)), "{error}");
        assert_eq!(singles, 0);

        let fx = v2_fixture(&[A, A2], listed(&[A, A2]));
        assert!(search_funding(&fx).is_err());
        assert!(fx.world.seen.lock().unwrap().is_empty(), "a node was asked");
        let (found, singles) = relaxed_search_funding(&fx);
        assert!(matches!(found, Ok(None)));
        assert_eq!(singles, 1);
        fx.set(A, |node| node.states.push((95, V2_TAKER_APPROVED)));
        fx.set(A2, |node| node.states.push((95, V2_TAKER_APPROVED)));
        let (found, singles) = relaxed_search_funding(&fx);
        assert!(found.is_err(), "one host's approval was taken");
        assert_eq!(singles, 0);
    }

    /// CRD ch.52 T30: the look at the taker payment takes one node's "not spent" in a relaxing scope and then waits
    /// for its limit; one node's spend is not taken, and a node that showed the payment spent and failed to name the
    /// spend answers against the refund.
    #[test]
    fn t52_30_a_single_not_spent_of_the_taker_payment_is_taken_in_a_relaxing_scope() {
        let fx = v2_fixture(&[A, B], listed(&[A, B]));
        fx.set(B, |node| node.down = true);
        assert_undetermined(
            transport_text(&find_spend(&fx, 60).expect_err("one answer")),
            "fewer than two nodes answered",
        );
        let (found, singles) = relaxed_find_spend(&fx, 1);
        let error = found.expect_err("no spend in time");
        assert!(matches!(error, FindPaymentSpendError::Timeout { .. }), "{error}");
        assert!(singles >= 1, "the single answer was not taken");

        let spend = spend_of_taker_payment(&fx, 95);
        fx.spent_on(A, V2_MAKER_SPENT, &spend);
        let (found, singles) = relaxed_find_spend(&fx, 60);
        let error = found.expect_err("one node's spend");
        assert!(is_undetermined(transport_text(&error)), "{error}");
        assert_eq!(singles, 0);

        let fx = v2_fixture(&[A, B], listed(&[A, B]));
        fx.spent_on(A, V2_MAKER_SPENT, &spend_of_taker_payment(&fx, 95));
        fx.refuse_logs(A);
        let (found, singles) = relaxed_find_spend(&fx, 60);
        let error = found.expect_err("a node that showed a spend");
        assert_undetermined(transport_text(&error), "the nodes disagree");
        assert_eq!(singles, 0);
    }

    /// CRD ch.52 T30: one node that shows the payment uninitialized, spent or refunded gives no send in a relaxing
    /// scope, in the search for the funding spend and in the look at the taker payment; one node that shows it in a
    /// locked state (sent, or approved for the look) does. Two nodes decide as before.
    #[test]
    fn t52_30_one_node_gives_a_send_only_on_a_locked_payment() {
        const V2_UNINITIALIZED: u8 = 0;
        const V2_PAYMENT_SENT: u8 = 1;
        const V2_TAKER_REFUNDED: u8 = 4;
        let fx = v2_fixture(&[A, B], listed(&[A, B]));
        fx.set(B, |node| node.down = true);
        for state in [V2_UNINITIALIZED, V2_MAKER_SPENT, V2_TAKER_REFUNDED] {
            fx.set(A, move |node| node.states = vec![(90, state)]);
            let (found, singles) = relaxed_search_funding(&fx);
            let error = found.err().expect("the funding search took one node's answer");
            assert!(is_undetermined(rpc_text(&error)), "{error}");
            assert_eq!(singles, 0);
        }
        for state in [V2_UNINITIALIZED, V2_TAKER_REFUNDED] {
            fx.set(A, move |node| node.states = vec![(90, state)]);
            let (found, singles) = relaxed_find_spend(&fx, 60);
            let error = found.expect_err("the look took one node's answer");
            assert!(is_undetermined(transport_text(&error)), "{error}");
            assert_eq!(singles, 0);
        }
        fx.set(A, |node| node.states = vec![(90, V2_TAKER_APPROVED)]);
        let (found, singles) = relaxed_find_spend(&fx, 1);
        let error = found.expect_err("no spend in time");
        assert!(matches!(error, FindPaymentSpendError::Timeout { .. }), "{error}");
        assert!(singles >= 1, "the single answer was not taken");
        fx.set(A, |node| node.states = vec![(90, V2_PAYMENT_SENT)]);
        let (found, singles) = relaxed_search_funding(&fx);
        assert!(matches!(found, Ok(None)));
        assert_eq!(singles, 1);

        // Two nodes that show the payment refunded agree on "not approved" and "not spent" as before.
        let fx = v2_fixture(&[A, B], listed(&[A, B]));
        for url in [A, B] {
            fx.set(url, |node| node.states = vec![(90, V2_TAKER_REFUNDED)]);
        }
        assert!(matches!(search_funding(&fx), Ok(None)));
        let error = find_spend(&fx, 1).expect_err("no spend in time");
        assert!(matches!(error, FindPaymentSpendError::Timeout { .. }), "{error}");
    }
}
