//! The grouped reads through Multicall3 at the level of the coin (CRD ch.35, status note of 2027-01-01 after T35.78:
//! rows T35.79 to T35.84, T35.90 and T35.91, the parts the coin layer holds). The watch of a platform, the hour
//! of a maker and the entry points of the swaps and of `buy` and `sell` are tested on the order-matching side.
//!
//! One scripted node plays the chain: a platform coin `ETH` and two tokens `JST` and `JST2` share its node set, as the
//! coins of one activation do. It answers `aggregate3` of a Multicall3 contract by answering each inner call as the
//! single read of the same entry. Every request is recorded under a label, so a test counts the requests of one entry.
//! The cache runs on a clock the test holds.

use super::eth_multicall::{multicall3, CodeCheck};
use super::eth_read_cache::ReadKey;
use super::eth_tests::eth_coin_on_ctx;
use super::*;
use crate::eth::abi::Token;
use crate::eth::alloy_compat::provider::provider_from_transport;
use crate::eth::alloy_compat::transport::test_support::{error_body, result_body, stub_nodes_of_a_set, Call, Reply,
                                                        StubNodes};
use crate::{CoinsContext, MmCoinEnum, ReadMode};
use common::block_on;
use common::request_caller::{with_caller, RequestCaller};
use futures::channel::oneshot;
use futures::future::join_all;
use mm2_core::mm_ctx::MmCtxBuilder;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const NODE: &str = "http://node.test";
const JST: &str = "0x2b294F029Fde858b2c62184e8390591755521d8E";
const JST2: &str = "0x0000000000000000000000000000000000000a11";
/// The address Multicall3 is deployed at on most chains.
const MULTICALL3: &str = "0xcA11bde05977b3631167028862bE2a173976CA11";
/// The code the node answers at the Multicall3 address when it has some: any non-empty code will do (item 2).
const SOME_CODE: &str = "0x6080604052";
/// One unit of an 18-decimal coin.
const UNIT: u128 = 1_000_000_000_000_000_000;

fn addr(text: &str) -> Address { Address::from_str(text).unwrap() }

fn word(value: u128) -> Vec<u8> {
    let mut word = [0u8; 32];
    U256::from(value).to_big_endian(&mut word);
    word.to_vec()
}

/// The labels of the requests.
const ETH_BALANCE: &str = "eth_getBalance";
const AGGREGATE3: &str = "aggregate3";
const GET_CODE: &str = "eth_getCode";

fn balance_of(token: &str) -> String { format!("balanceOf {:?}", addr(token)) }

fn allowance_of(token: &str) -> String { format!("allowance {:?}", addr(token)) }

/// How the scripted node answers `eth_getCode` at the Multicall3 address.
#[derive(Clone, Copy, PartialEq)]
enum Code {
    Some,
    None,
    /// An error answer: no result.
    Fails,
}

/// How the scripted node answers an `aggregate3` call.
#[derive(Clone, Copy, PartialEq)]
enum Group {
    /// Each inner call as the single read of its entry.
    Answers,
    /// An error answer, as a node gives for a revert.
    Reverts,
    /// An answer that is no `aggregate3` result.
    Garbage,
}

/// What the scripted node answers, and every request it got.
struct Node {
    eth_wei: Mutex<u128>,
    tokens: Mutex<HashMap<Address, u128>>,
    allowance: Mutex<u128>,
    code: Mutex<Code>,
    group: Mutex<Group>,
    /// The inner call of this label fails inside an answered `aggregate3`.
    inner_fails: Mutex<Option<String>>,
    /// Grouped reads wait until the test releases them.
    groups_wait: AtomicBool,
    waiting: Mutex<Vec<(Call, oneshot::Sender<Reply>)>>,
    seen: Mutex<Vec<String>>,
}

impl Default for Node {
    fn default() -> Self {
        Node {
            eth_wei: Mutex::new(5 * UNIT),
            tokens: Mutex::new([(addr(JST), 7 * UNIT), (addr(JST2), 9 * UNIT)].into_iter().collect()),
            allowance: Mutex::new(1000 * UNIT),
            code: Mutex::new(Code::Some),
            group: Mutex::new(Group::Answers),
            inner_fails: Mutex::new(None),
            groups_wait: AtomicBool::new(false),
            waiting: Mutex::new(Vec::new()),
            seen: Mutex::new(Vec::new()),
        }
    }
}

impl Node {
    /// The label of a read of `target` with `data`.
    fn read_label(target: Address, data: &[u8]) -> String {
        match data.get(..4) {
            Some([0x70, 0xa0, 0x82, 0x31]) => format!("balanceOf {target:?}"),
            Some([0xdd, 0x62, 0xed, 0x3e]) => format!("allowance {target:?}"),
            Some([0x4d, 0x23, 0x01, 0xcc]) if target == addr(MULTICALL3) => "getEthBalance".to_owned(),
            Some([0x82, 0xad, 0x56, 0xcb]) if target == addr(MULTICALL3) => AGGREGATE3.to_owned(),
            _ => "eth_call".to_owned(),
        }
    }

    fn label(call: &Call) -> String {
        if call.method != "eth_call" {
            return call.method.clone();
        }
        let params = &call.request["params"][0];
        let data = params["data"].as_str().or_else(|| params["input"].as_str()).unwrap();
        let data = hex::decode(data.trim_start_matches("0x")).unwrap();
        Node::read_label(addr(params["to"].as_str().unwrap()), &data)
    }

    /// The amount of the read `label`.
    fn amount(&self, label: &str) -> u128 {
        if label == ETH_BALANCE || label == "getEthBalance" {
            return *self.eth_wei.lock().unwrap();
        }
        if let Some(token) = label.strip_prefix("balanceOf ") {
            return *self.tokens.lock().unwrap().get(&addr(token)).unwrap_or(&0);
        }
        *self.allowance.lock().unwrap()
    }

    fn group_answer(&self, call: &Call) -> Reply {
        match *self.group.lock().unwrap() {
            Group::Reverts => return Reply::Body(error_body(&call.request, 3, "execution reverted")),
            Group::Garbage => return Reply::Body(result_body(&call.request, r#""0x1234""#)),
            Group::Answers => (),
        }
        let params = &call.request["params"][0];
        let data = params["data"].as_str().or_else(|| params["input"].as_str()).unwrap();
        let data = hex::decode(data.trim_start_matches("0x")).unwrap();
        let inputs = multicall3()
            .unwrap()
            .function("aggregate3")
            .unwrap()
            .decode_input(&data[4..])
            .unwrap();
        let Some(Token::Array(calls)) = inputs.into_iter().next() else {
            panic!("not the calls of aggregate3");
        };
        let failing = self.inner_fails.lock().unwrap().clone();
        let results = calls
            .into_iter()
            .map(|inner| {
                let Token::Tuple(fields) = inner else {
                    panic!("not an inner call");
                };
                let (Token::Address(target), Token::Bool(allow_failure), Token::Bytes(data)) =
                    (&fields[0], &fields[1], &fields[2])
                else {
                    panic!("not an inner call");
                };
                assert!(*allow_failure, "every inner call allows its failure");
                let label = Node::read_label(*target, data);
                let answer = if failing.as_deref() == Some(label.as_str()) {
                    (false, Vec::new())
                } else {
                    (true, word(self.amount(&label)))
                };
                Token::Tuple(vec![Token::Bool(answer.0), Token::Bytes(answer.1)])
            })
            .collect();
        let raw = crate::eth::abi::encode(&[Token::Array(results)]);
        Reply::Body(result_body(&call.request, &format!(r#""0x{}""#, hex::encode(raw))))
    }

    fn answer(&self, call: &Call) -> Reply {
        let label = Node::label(call);
        self.seen.lock().unwrap().push(label.clone());
        let ok = |text: &str| Reply::Body(result_body(&call.request, text));
        match label.as_str() {
            AGGREGATE3 if self.groups_wait.load(Ordering::SeqCst) => {
                let (sender, receiver) = oneshot::channel();
                let held = Call {
                    uri: call.uri.clone(),
                    host: call.host.clone(),
                    method: call.method.clone(),
                    request: call.request.clone(),
                };
                self.waiting.lock().unwrap().push((held, sender));
                Reply::When(receiver)
            },
            AGGREGATE3 => self.group_answer(call),
            ETH_BALANCE => ok(&format!(r#""{:#x}""#, self.amount(ETH_BALANCE))),
            other if other.starts_with("balanceOf ") || other.starts_with("allowance ") => {
                ok(&format!(r#""0x{}""#, hex::encode(word(self.amount(other)))))
            },
            GET_CODE => match *self.code.lock().unwrap() {
                Code::Some => ok(&format!(r#""{SOME_CODE}""#)),
                Code::None => ok(r#""0x""#),
                Code::Fails => Reply::Body(error_body(&call.request, -32000, "the node cannot read the state")),
            },
            "eth_chainId" => ok(r#""0x1""#),
            other => panic!("the scripted node does not serve `{other}`"),
        }
    }

    /// Answers the grouped reads that wait; later ones are answered at once.
    fn release(&self) {
        self.groups_wait.store(false, Ordering::SeqCst);
        let waiting = std::mem::take(&mut *self.waiting.lock().unwrap());
        for (call, sender) in waiting {
            sender.send(self.group_answer(&call)).ok();
        }
    }

    fn count(&self, label: &str) -> usize { self.seen.lock().unwrap().iter().filter(|seen| *seen == label).count() }

    fn total(&self) -> usize { self.seen.lock().unwrap().len() }

    fn clear(&self) { self.seen.lock().unwrap().clear(); }
}

/// The platform coin and its two tokens over one scripted node set, registered on one context.
struct Chain {
    eth: EthCoin,
    jst: EthCoin,
    jst2: EthCoin,
    node: Arc<Node>,
    now: Arc<AtomicU64>,
    nodes: StubNodes,
    ctx: MmArc,
}

/// The chain whose platform entry has the members of `eth_extra`.
fn chain_with(eth_extra: Json) -> Chain { chain_on_node(eth_extra, json!({})) }

/// The chain whose platform entry has the members of `eth_extra` and whose node configuration has those of
/// `node_extra`.
fn chain_on_node(eth_extra: Json, node_extra: Json) -> Chain {
    let mut eth_entry = json!({"coin": "ETH", "name": "ethereum", "protocol": {"type": "ETH"}, "mm2": 1});
    if let Some(members) = eth_extra.as_object() {
        eth_entry.as_object_mut().unwrap().extend(members.clone());
    }
    let token_entry = |ticker: &str, contract: &str| {
        json!({"coin": ticker, "name": ticker, "mm2": 1,
            "protocol": {"type": "ERC20", "protocol_data": {"platform": "ETH", "contract_address": contract}}})
    };
    let mut conf = json!({
        "netid": mm2_net_config::SUPPORTED_NETIDS[0],
        "coins": [eth_entry, token_entry("JST", JST), token_entry("JST2", JST2)],
    });
    if let Some(members) = node_extra.as_object() {
        conf.as_object_mut().unwrap().extend(members.clone());
    }
    let ctx = MmCtxBuilder::new().with_conf(conf).into_mm_arc();
    let node = Arc::new(Node::default());
    let handler_node = node.clone();
    let nodes = stub_nodes_of_a_set("ETH", &[NODE], 1_000., move |call| handler_node.answer(call));
    let web3 = provider_from_transport(nodes.failover.clone());
    let coin = |ticker: &str, coin_type: EthCoinType| {
        eth_coin_on_ctx(&ctx, ticker, coin_type, web3.clone(), nodes.web3_instances(), None, 18)
    };
    let token = |contract: &str| EthCoinType::Erc20 {
        platform: "ETH".to_owned(),
        token_addr: addr(contract),
    };
    let (eth, jst, jst2) = (
        coin("ETH", EthCoinType::Eth),
        coin("JST", token(JST)),
        coin("JST2", token(JST2)),
    );
    let coins_ctx = CoinsContext::from_ctx(&ctx).unwrap();
    block_on(coins_ctx.add_coin(MmCoinEnum::EthCoin(eth.clone()))).unwrap();
    block_on(coins_ctx.add_token("ETH", MmCoinEnum::EthCoin(jst.clone()))).unwrap();
    block_on(coins_ctx.add_token("ETH", MmCoinEnum::EthCoin(jst2.clone()))).unwrap();
    let now = Arc::new(AtomicU64::new(1_000_000_000));
    let clock = now.clone();
    coins_ctx
        .evm_read_cache
        .use_test_clock(move || clock.load(Ordering::SeqCst));
    // The activation has heard from the node, so the node is in the order of the record (CRD ch.64).
    block_on(with_caller(RequestCaller::Activation, eth.my_balance().compat())).unwrap();
    node.clear();
    Chain {
        eth,
        jst,
        jst2,
        node,
        now,
        nodes,
        ctx,
    }
}

/// The chain with the Multicall3 address in the platform's entry.
fn grouped_chain() -> Chain { chain_with(json!({ "multicall3_address": MULTICALL3 })) }

impl Chain {
    fn advance_secs(&self, secs: u64) { self.now.fetch_add(secs * 1000, Ordering::SeqCst); }

    fn cache(&self) -> Arc<super::eth_read_cache::EvmReadCache> {
        CoinsContext::from_ctx(&self.ctx).unwrap().evm_read_cache.clone()
    }

    /// The cached balance of `coin`, read under `caller`.
    fn balance(&self, coin: &EthCoin, caller: RequestCaller) -> BigDecimal {
        block_on(with_caller(caller, coin.my_balance_by_mode(ReadMode::Cached).compat()))
            .unwrap()
            .spendable
    }

    /// The cached allowance of `coin` for its swap contract.
    fn allowance(&self, coin: &EthCoin) -> U256 {
        block_on(coin.allowance_by_mode(coin.swap_contract_address, ReadMode::Cached)).unwrap()
    }

    /// The requests of the node set, by caller and method.
    fn by_caller(&self) -> BTreeMap<&'static str, BTreeMap<String, u64>> {
        self.nodes.places[0]
            .set()
            .calls()
            .view()
            .by_caller
            .into_iter()
            .map(|(caller, totals)| (caller, totals.by_method))
            .collect()
    }

    fn key_of(&self, token: Option<&str>) -> ReadKey {
        ReadKey::Balance {
            owner: self.eth.my_address,
            token: token.map(addr),
        }
    }
}

fn units(amount: u64) -> BigDecimal { BigDecimal::from(amount) }

// ---- T35.79: the key ------------------------------------------------------------------------------------------------

/// T35.79: without the key nothing is grouped and no code is asked for; each entry is its single read, as before.
#[test]
fn t35_79_without_the_key_each_entry_is_read_alone_and_no_code_is_asked_for() {
    let chain = chain_with(json!({}));
    assert_eq!(chain.balance(&chain.jst, RequestCaller::OrderCheck), units(7));
    assert_eq!(chain.balance(&chain.eth, RequestCaller::OrderCheck), units(5));
    assert_eq!(chain.node.count(&balance_of(JST)), 1);
    assert_eq!(chain.node.count(ETH_BALANCE), 1);
    assert_eq!(chain.node.count(GET_CODE), 0);
    assert_eq!(chain.node.count(AGGREGATE3), 0);
}

/// T35.79: an unusable value fails the activation of the platform with an error naming the key, and a token over that
/// platform entry fails the same way; the text does not repeat the value.
#[test]
fn t35_79_an_unusable_address_fails_the_activation_naming_the_key() {
    let token_entry = json!({"coin": "JST", "mm2": 1, "decimals": 18,
        "protocol": {"type": "ERC20", "protocol_data": {"platform": "ETH", "contract_address": JST}}});
    let params = EthCoinActivationParams {
        urls: vec!["http://dummy.dummy".to_owned()],
        swap_contract_address: Some(addr("0x7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94")),
        ..Default::default()
    };
    let activate = |ctx: &MmArc, ticker: &str, entry: &Json, protocol: CoinProtocol| {
        block_on(eth_coin_from_params_with_priv_key(
            ctx, ticker, entry, &params, &[1u8; 32], protocol,
        ))
        .map(|_| ())
        .map_err(|e| e.to_string())
    };
    for bad in [
        json!("0x1234"),
        json!(12),
        json!("cA11bde05977b3631167028862bE2a173976CA11"),
    ] {
        let entry = json!({"coin": "ETH", "protocol": {"type": "ETH"}, "mm2": 1, "multicall3_address": bad});
        let ctx = MmCtxBuilder::new()
            .with_conf(json!({
                "netid": mm2_net_config::SUPPORTED_NETIDS[0],
                "coins": [entry.clone(), token_entry.clone()],
            }))
            .into_mm_arc();
        let error = activate(&ctx, "ETH", &entry, CoinProtocol::ETH { chain_id: None }).unwrap_err();
        assert!(
            error.contains("multicall3_address"),
            "the platform's error names the key"
        );
        let erc20 = CoinProtocol::ERC20 {
            platform: "ETH".to_owned(),
            contract_address: JST.to_owned(),
        };
        let error = activate(&ctx, "JST", &token_entry, erc20).unwrap_err();
        assert!(error.contains("multicall3_address"), "the token's error names the key");
    }
}

// ---- T35.80: the code check and its session memory -------------------------------------------------------------------

/// T35.80: the code is asked for once per session and platform; with code there the group is read in one call.
#[test]
fn t35_80_the_code_is_asked_for_once_per_session() {
    let chain = grouped_chain();
    chain.balance(&chain.jst, RequestCaller::OrderCheck);
    assert_eq!(chain.node.count(GET_CODE), 1);
    assert_eq!(chain.cache().code_check("ETH"), CodeCheck::Present);
    chain.advance_secs(61);
    chain.balance(&chain.jst, RequestCaller::OrderCheck);
    assert_eq!(chain.node.count(GET_CODE), 1, "no second check in the session");
    assert_eq!(chain.node.count(AGGREGATE3), 2);
    // The registration of the platform again starts a new session.
    chain.cache().drop_platform("ETH");
    chain.balance(&chain.jst, RequestCaller::OrderCheck);
    assert_eq!(chain.node.count(GET_CODE), 2);
}

/// T35.80: with no code at the address the session reads every entry alone and asks for the code no more.
#[test]
fn t35_80_with_no_code_the_session_reads_alone() {
    let chain = grouped_chain();
    *chain.node.code.lock().unwrap() = Code::None;
    assert_eq!(chain.balance(&chain.jst, RequestCaller::OrderCheck), units(7));
    assert_eq!(chain.cache().code_check("ETH"), CodeCheck::Absent);
    assert_eq!(chain.node.count(AGGREGATE3), 0);
    assert_eq!(chain.node.count(&balance_of(JST)), 1, "the single read after the check");
    for _ in 0..3 {
        chain.advance_secs(61);
        chain.balance(&chain.eth, RequestCaller::OrderCheck);
        chain.balance(&chain.jst2, RequestCaller::OrderCheck);
    }
    assert_eq!(chain.node.count(GET_CODE), 1, "the result is kept for the session");
    assert_eq!(chain.node.count(AGGREGATE3), 0);
    assert_eq!(chain.node.count(ETH_BALANCE), 3);
    assert_eq!(chain.node.count(&balance_of(JST2)), 3);
}

/// T35.80: a check answered with an error is no result: the read falls back to its single read, and the check is made
/// again at the next grouped read, one lifetime later.
#[test]
fn t35_80_a_failed_check_is_no_result_and_is_made_again() {
    let chain = grouped_chain();
    *chain.node.code.lock().unwrap() = Code::Fails;
    assert_eq!(chain.balance(&chain.jst, RequestCaller::OrderCheck), units(7));
    assert_eq!(chain.cache().code_check("ETH"), CodeCheck::Unknown);
    assert_eq!(chain.node.count(&balance_of(JST)), 1);
    let checks = chain.node.count(GET_CODE);
    assert!(checks >= 1, "the check was sent");
    *chain.node.code.lock().unwrap() = Code::Some;
    chain.advance_secs(61);
    chain.balance(&chain.jst2, RequestCaller::OrderCheck);
    assert_eq!(chain.node.count(GET_CODE), checks + 1, "asked again");
    assert_eq!(chain.cache().code_check("ETH"), CodeCheck::Present);
    assert_eq!(chain.node.count(AGGREGATE3), 1);
}

// ---- T35.81: the group fill ------------------------------------------------------------------------------------------

/// T35.81: a miss of one entry fills the whole group in one `eth_call`: the platform's balance, each token's balance and
/// each token's allowance for its swap contract. The other entries are then read from the cache, and the grouped call
/// counts as one `eth_call` under the caller of the read that missed.
#[test]
fn t35_81_a_miss_fills_the_whole_group_in_one_call() {
    let chain = grouped_chain();
    assert_eq!(chain.balance(&chain.jst2, RequestCaller::BalanceWatch), units(9));
    assert_eq!(chain.node.count(AGGREGATE3), 1);
    assert_eq!(chain.balance(&chain.eth, RequestCaller::OrderCheck), units(5));
    assert_eq!(chain.balance(&chain.jst, RequestCaller::OrderCheck), units(7));
    assert_eq!(chain.allowance(&chain.jst), U256::from(1000 * UNIT));
    assert_eq!(chain.allowance(&chain.jst2), U256::from(1000 * UNIT));
    assert_eq!(chain.node.total(), 2, "the code check and the grouped call");
    let by_caller = chain.by_caller();
    assert_eq!(by_caller["balance_watch"]["eth_call"], 1);
    assert_eq!(by_caller["balance_watch"]["eth_getCode"], 1);
    assert!(!by_caller.contains_key("order_check"), "the others sent nothing");
    // After the lifetime one miss fills the group again.
    chain.advance_secs(61);
    chain.balance(&chain.eth, RequestCaller::OrderCheck);
    chain.balance(&chain.jst, RequestCaller::OrderCheck);
    assert_eq!(chain.node.count(AGGREGATE3), 2);
    assert_eq!(chain.node.count(ETH_BALANCE), 0);
}

/// T35.81: an allowance for another spender is not in the group and is read alone.
#[test]
fn t35_81_an_allowance_for_another_spender_is_read_alone() {
    let chain = grouped_chain();
    let router = addr("0x00000000000000000000000000000000000000f1");
    block_on(chain.jst.allowance_by_mode(router, ReadMode::Cached)).unwrap();
    assert_eq!(chain.node.count(AGGREGATE3), 0);
    assert_eq!(chain.node.count(&allowance_of(JST)), 1);
}

// ---- T35.82: the fallback --------------------------------------------------------------------------------------------

/// T35.82: an inner call that fails falls back to the single read of that entry alone; the others are stored.
#[test]
fn t35_82_a_failed_inner_call_falls_back_for_that_entry_alone() {
    let chain = grouped_chain();
    *chain.node.inner_fails.lock().unwrap() = Some(balance_of(JST2));
    assert_eq!(chain.balance(&chain.jst2, RequestCaller::OrderCheck), units(9));
    assert_eq!(chain.node.count(AGGREGATE3), 1);
    assert_eq!(
        chain.node.count(&balance_of(JST2)),
        1,
        "the single read of the failed item"
    );
    assert_eq!(chain.balance(&chain.jst, RequestCaller::OrderCheck), units(7));
    assert_eq!(chain.balance(&chain.eth, RequestCaller::OrderCheck), units(5));
    assert_eq!(chain.balance(&chain.jst2, RequestCaller::OrderCheck), units(9));
    assert_eq!(chain.node.count(&balance_of(JST)), 0);
    assert_eq!(chain.node.count(ETH_BALANCE), 0);
    assert_eq!(chain.node.count(&balance_of(JST2)), 1, "the single answer was stored");
    // After the lifetime a poll of both reads the group once and the failed entry alone, with no second group.
    chain.advance_secs(61);
    chain.balance(&chain.jst, RequestCaller::BalanceWatch);
    chain.balance(&chain.jst2, RequestCaller::BalanceWatch);
    assert_eq!(chain.node.count(AGGREGATE3), 2);
    assert_eq!(chain.node.count(&balance_of(JST2)), 2);
}

/// T35.82: a grouped call that reverts, or whose answer does not decode, falls back to the single read of the entry
/// asked for, and the entries are read alone for one lifetime before the group is tried again.
#[test]
fn t35_82_a_revert_or_an_undecodable_answer_falls_back_to_single_reads() {
    for group in [Group::Reverts, Group::Garbage] {
        let chain = grouped_chain();
        *chain.node.group.lock().unwrap() = group;
        assert_eq!(chain.balance(&chain.jst, RequestCaller::OrderCheck), units(7));
        assert_eq!(chain.balance(&chain.eth, RequestCaller::OrderCheck), units(5));
        assert_eq!(chain.node.count(AGGREGATE3), 1, "one try");
        assert_eq!(chain.node.count(&balance_of(JST)), 1);
        assert_eq!(chain.node.count(ETH_BALANCE), 1);
        *chain.node.group.lock().unwrap() = Group::Answers;
        chain.advance_secs(61);
        chain.balance(&chain.jst2, RequestCaller::OrderCheck);
        assert_eq!(chain.node.count(AGGREGATE3), 2, "tried again after one lifetime");
    }
}

// ---- T35.83: single flight, drops and the settle time --------------------------------------------------------------

/// T35.83: reads of different entries of the group that miss together share one grouped call.
#[test]
fn t35_83_reads_that_miss_together_share_one_grouped_call() {
    let chain = grouped_chain();
    // The code check first, so the reads meet at the grouped call.
    chain.balance(&chain.eth, RequestCaller::OrderCheck);
    chain.advance_secs(61);
    chain.node.clear();
    chain.node.groups_wait.store(true, Ordering::SeqCst);
    let reads = [&chain.eth, &chain.jst, &chain.jst2, &chain.jst]
        .into_iter()
        .map(|coin| coin.my_balance_by_mode(ReadMode::Cached).compat());
    let node = chain.node.clone();
    let release = async move {
        // The reads are polled first, then the grouped call is answered.
        futures::future::ready(()).await;
        node.release();
    };
    let (answers, ()) = block_on(futures::future::join(join_all(reads), release));
    let spendable: Vec<BigDecimal> = answers.into_iter().map(|answer| answer.unwrap().spendable).collect();
    assert_eq!(spendable, vec![units(5), units(7), units(9), units(7)]);
    assert_eq!(chain.node.count(AGGREGATE3), 1);
    assert_eq!(chain.node.total(), 1);
}

/// T35.83: a grouped call in flight across a broadcast drop stores nothing, and within the settle time a read sends its
/// single read and stores nothing.
#[test]
fn t35_83_a_grouped_call_across_a_drop_stores_nothing_and_the_settle_time_reads_alone() {
    let chain = grouped_chain();
    chain.balance(&chain.eth, RequestCaller::OrderCheck);
    chain.advance_secs(61);
    chain.node.clear();
    chain.node.groups_wait.store(true, Ordering::SeqCst);
    let cache = chain.cache();
    let node = chain.node.clone();
    let read = chain.jst.my_balance_by_mode(ReadMode::Cached).compat();
    let drop_then_release = async move {
        futures::future::ready(()).await;
        cache.drop_after_broadcast("ETH");
        node.release();
    };
    let (answer, ()) = block_on(futures::future::join(read, drop_then_release));
    assert_eq!(answer.unwrap().spendable, units(7), "the read gets its answer");
    assert_eq!(
        chain.cache().stored("ETH", &chain.key_of(Some(JST))),
        None,
        "nothing stored"
    );
    // Within the settle time: single reads, nothing grouped, nothing stored.
    chain.node.clear();
    chain.balance(&chain.jst, RequestCaller::OrderCheck);
    chain.balance(&chain.jst, RequestCaller::OrderCheck);
    assert_eq!(chain.node.count(AGGREGATE3), 0);
    assert_eq!(chain.node.count(&balance_of(JST)), 2);
    // After the settle time the group is filled again.
    chain.advance_secs(16);
    chain.balance(&chain.jst, RequestCaller::OrderCheck);
    assert_eq!(chain.node.count(AGGREGATE3), 1);
}

/// T35.83: with `balance_cache_secs` 0 nothing is grouped: each read is its single read.
#[test]
fn t35_83_with_the_cache_off_nothing_is_grouped() {
    let chain = chain_with(json!({ "multicall3_address": MULTICALL3, "balance_cache_secs": 0 }));
    chain.balance(&chain.jst, RequestCaller::OrderCheck);
    chain.balance(&chain.jst, RequestCaller::OrderCheck);
    assert_eq!(chain.node.count(AGGREGATE3), 0);
    assert_eq!(chain.node.count(GET_CODE), 0);
    assert_eq!(chain.node.count(&balance_of(JST)), 2);
}

// ---- T35.84: the hard rule at the coin layer ----------------------------------------------------------------------

/// T35.84: every fresh read and the plain reads send their single request: no grouped call and no code check. The
/// refreshed balance of `my_balance` with `fresh: true` reads the group (T35.91).
#[test]
fn t35_84_fresh_and_plain_reads_are_never_grouped() {
    let chain = grouped_chain();
    for _ in 0..2 {
        block_on(chain.jst.my_balance_by_mode(ReadMode::Fresh).compat()).unwrap();
        block_on(chain.eth.my_balance_by_mode(ReadMode::Fresh).compat()).unwrap();
        block_on(chain.jst.platform_balance_units_by_mode(ReadMode::Fresh)).unwrap();
        block_on(
            chain
                .jst
                .allowance_by_mode(chain.jst.swap_contract_address, ReadMode::Fresh),
        )
        .unwrap();
        block_on(chain.jst.allowance(chain.jst.swap_contract_address).compat()).unwrap();
        block_on(chain.jst.my_balance().compat()).unwrap();
    }
    for label in [AGGREGATE3, GET_CODE] {
        assert_eq!(chain.node.count(label), 0, "{label}");
    }
    assert_eq!(chain.node.count(&balance_of(JST)), 4);
    assert_eq!(chain.node.count(ETH_BALANCE), 4);
    assert_eq!(chain.node.count(&allowance_of(JST)), 4);
}

// ---- T35.90: the lifetime in seconds or blocks ----------------------------------------------------------------------

/// T35.90: `balance_cache_blocks` of the platform entry sets the lifetime of the balance and allowance entries, grouped
/// or single: 100 blocks of 3 seconds live 300 seconds in place of the default 60.
#[test]
fn t35_90_a_lifetime_in_blocks_holds_grouped_or_single() {
    for grouped in [true, false] {
        let mut entry = json!({ "avg_blocktime": 3, "balance_cache_blocks": 100 });
        if grouped {
            entry["multicall3_address"] = json!(MULTICALL3);
        }
        let chain = chain_with(entry);
        let reads = || chain.node.count(AGGREGATE3) + chain.node.count(&balance_of(JST));
        chain.balance(&chain.jst, RequestCaller::OrderCheck);
        assert_eq!(reads(), 1, "the first read");
        chain.advance_secs(61);
        chain.balance(&chain.jst, RequestCaller::OrderCheck);
        assert_eq!(reads(), 1, "young at 61 of 300 seconds");
        chain.advance_secs(238);
        chain.balance(&chain.jst, RequestCaller::OrderCheck);
        assert_eq!(reads(), 1, "young at 299 seconds");
        chain.advance_secs(2);
        chain.balance(&chain.jst, RequestCaller::OrderCheck);
        assert_eq!(reads(), 2, "read again after 300 seconds");
        assert_eq!(chain.node.count(AGGREGATE3), if grouped { 2 } else { 0 });
        chain.allowance(&chain.jst);
        if grouped {
            assert_eq!(
                chain.node.count(&allowance_of(JST)),
                0,
                "the allowance came with the group"
            );
        }
    }
}

/// T35.90: the node-wide `evm_balance_cache_secs` and `evm_balance_cache_blocks` apply to every coin of the platform
/// whose entries carry no such key; the platform entry's key wins over the node's; with nothing set the lifetime is 60
/// seconds as before.
#[test]
fn t35_90_the_node_keys_apply_and_the_entry_wins() {
    const CASES: [&str; 4] = ["node seconds", "node blocks", "entry over node", "nothing set"];
    let cases = [
        (
            json!({ "avg_blocktime": 3 }),
            json!({ "evm_balance_cache_secs": 120 }),
            120,
        ),
        (
            json!({ "avg_blocktime": 3 }),
            json!({ "evm_balance_cache_blocks": 100 }),
            300,
        ),
        (
            json!({ "avg_blocktime": 3, "balance_cache_blocks": 100 }),
            json!({ "evm_balance_cache_blocks": 20 }),
            300,
        ),
        (json!({ "avg_blocktime": 3 }), json!({}), 60),
    ];
    for (label, (entry, node, lifetime)) in CASES.iter().zip(cases) {
        let chain = chain_on_node(entry, node);
        assert_eq!(chain.jst.read_cache_times.lifetime_secs, lifetime, "{label}");
        assert_eq!(chain.eth.read_cache_times.lifetime_secs, lifetime, "{label}");
        chain.balance(&chain.eth, RequestCaller::OrderCheck);
        chain.advance_secs(lifetime - 1);
        chain.balance(&chain.eth, RequestCaller::OrderCheck);
        assert_eq!(chain.node.count(ETH_BALANCE), 1, "{label}");
        chain.advance_secs(2);
        chain.balance(&chain.eth, RequestCaller::OrderCheck);
        assert_eq!(chain.node.count(ETH_BALANCE), 2, "{label}");
    }
}

/// T35.90: with `balance_cache_secs` 0 the cache stays off whatever the blocks say.
#[test]
fn t35_90_zero_seconds_stay_uncached_whatever_the_blocks_say() {
    let chain = chain_on_node(
        json!({ "multicall3_address": MULTICALL3, "balance_cache_secs": 0, "balance_cache_blocks": 100 }),
        json!({ "evm_balance_cache_blocks": 100 }),
    );
    assert_eq!(chain.jst.read_cache_times.lifetime_secs, 0);
    chain.balance(&chain.jst, RequestCaller::OrderCheck);
    chain.balance(&chain.jst, RequestCaller::OrderCheck);
    assert_eq!(chain.node.count(&balance_of(JST)), 2);
    assert_eq!(chain.node.count(AGGREGATE3), 0);
}

/// T35.90: a `balance_cache_blocks` that is not a positive integer fails the activation of the platform coin and of a
/// token over it, with an error that names the key and not the value.
#[test]
fn t35_90_a_bad_number_of_blocks_fails_the_activation_naming_the_key() {
    let token_entry = json!({"coin": "JST", "mm2": 1, "decimals": 18,
        "protocol": {"type": "ERC20", "protocol_data": {"platform": "ETH", "contract_address": JST}}});
    let params = EthCoinActivationParams {
        urls: vec!["http://dummy.dummy".to_owned()],
        swap_contract_address: Some(addr("0x7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94")),
        ..Default::default()
    };
    let activate = |ctx: &MmArc, ticker: &str, entry: &Json, protocol: CoinProtocol| {
        block_on(eth_coin_from_params_with_priv_key(
            ctx, ticker, entry, &params, &[1u8; 32], protocol,
        ))
        .map(|_| ())
        .map_err(|e| e.to_string())
    };
    const LABELS: [&str; 5] = ["zero", "negative", "fraction", "string", "null"];
    let bad = [json!(0), json!(-3), json!(2.5), json!("40"), json!(null)];
    for (label, value) in LABELS.iter().zip(bad) {
        let entry = json!({"coin": "ETH", "protocol": {"type": "ETH"}, "mm2": 1, "balance_cache_blocks": value});
        let ctx = MmCtxBuilder::new()
            .with_conf(json!({
                "netid": mm2_net_config::SUPPORTED_NETIDS[0],
                "coins": [entry.clone(), token_entry.clone()],
            }))
            .into_mm_arc();
        let error = activate(&ctx, "ETH", &entry, CoinProtocol::ETH { chain_id: None }).unwrap_err();
        assert!(error.contains("balance_cache_blocks"), "{label}");
        assert!(!error.contains("got"), "{label}");
        let erc20 = CoinProtocol::ERC20 {
            platform: "ETH".to_owned(),
            contract_address: JST.to_owned(),
        };
        let error = activate(&ctx, "JST", &token_entry, erc20).unwrap_err();
        assert!(error.contains("balance_cache_blocks"), "{label}");
    }
}

// ---- T35.91: the fresh read of the group -----------------------------------------------------------------------------

/// T35.91: with the key and code, `my_balance` with `fresh: true` reads the whole group in one `aggregate3` and stores
/// every entry: the platform coin's balance, each token's balance and each allowance are then read from the cache.
#[test]
fn t35_91_a_fresh_read_fills_the_whole_group_in_one_call() {
    let chain = grouped_chain();
    let answer = block_on(with_caller(RequestCaller::MyBalance, chain.jst.refreshed_balance())).unwrap();
    assert_eq!(answer.spendable, units(7));
    assert_eq!(chain.node.count(AGGREGATE3), 1);
    assert_eq!(chain.node.count(&balance_of(JST)), 0, "no single read");
    assert_eq!(chain.by_caller()["my_balance"]["eth_call"], 1);
    assert_eq!(chain.balance(&chain.eth, RequestCaller::OrderCheck), units(5));
    assert_eq!(chain.balance(&chain.jst2, RequestCaller::OrderCheck), units(9));
    assert_eq!(chain.allowance(&chain.jst), U256::from(1000 * UNIT));
    assert_eq!(chain.allowance(&chain.jst2), U256::from(1000 * UNIT));
    assert_eq!(chain.node.total(), 2, "the code check and the grouped call");
    // A second fresh read within the lifetime reads the group again.
    block_on(chain.eth.refreshed_balance()).unwrap();
    assert_eq!(chain.node.count(AGGREGATE3), 2);
    assert_eq!(chain.node.count(ETH_BALANCE), 0);
}

/// T35.91: without the key, and with no code at the address, a fresh read is the single read of the coin, as before.
#[test]
fn t35_91_without_the_key_or_code_a_fresh_read_is_single() {
    for with_key in [false, true] {
        let chain = if with_key {
            grouped_chain()
        } else {
            chain_with(json!({}))
        };
        *chain.node.code.lock().unwrap() = Code::None;
        // Cached reads first, so the session knows about the code and the coin's entry is held.
        chain.balance(&chain.eth, RequestCaller::OrderCheck);
        chain.balance(&chain.jst, RequestCaller::OrderCheck);
        chain.node.clear();
        let mut wakes = chain.cache().balance_wakes("ETH");
        block_on(chain.jst.refreshed_balance()).unwrap();
        block_on(chain.jst.refreshed_balance()).unwrap();
        assert_eq!(chain.node.count(&balance_of(JST)), 2);
        assert_eq!(chain.node.count(AGGREGATE3), 0);
        assert_eq!(chain.node.count(GET_CODE), 0);
        assert!(wakes.try_recv().is_err(), "an unchanged single read wakes nothing");
        // A single fresh read that stores a changed amount wakes the watch too.
        *chain.node.tokens.lock().unwrap().get_mut(&addr(JST)).unwrap() = 2 * UNIT;
        assert_eq!(block_on(chain.jst.refreshed_balance()).unwrap().spendable, units(2));
        assert!(wakes.try_recv().is_ok(), "a changed single read wakes the watch");
    }
}

/// T35.91: a grouped fresh read that fails falls back to the single read of the coin; the group is not tried again
/// within the lifetime, and an inner call that fails is read alone.
#[test]
fn t35_91_a_failed_fresh_group_falls_back_to_the_single_read() {
    let chain = grouped_chain();
    *chain.node.group.lock().unwrap() = Group::Reverts;
    assert_eq!(block_on(chain.jst.refreshed_balance()).unwrap().spendable, units(7));
    block_on(chain.jst.refreshed_balance()).unwrap();
    assert_eq!(chain.node.count(AGGREGATE3), 1, "one try");
    assert_eq!(chain.node.count(&balance_of(JST)), 2);
    let chain = grouped_chain();
    *chain.node.inner_fails.lock().unwrap() = Some(balance_of(JST));
    assert_eq!(block_on(chain.jst.refreshed_balance()).unwrap().spendable, units(7));
    assert_eq!(chain.node.count(AGGREGATE3), 1);
    assert_eq!(chain.node.count(&balance_of(JST)), 1, "the failed entry alone");
    assert_eq!(chain.balance(&chain.jst2, RequestCaller::OrderCheck), units(9));
    assert_eq!(chain.node.count(&balance_of(JST2)), 0, "the other entries were stored");
}

/// T35.91: within the settle time after a broadcast a fresh read is the single read of the coin and stores nothing.
#[test]
fn t35_91_within_the_settle_time_a_fresh_read_stores_nothing() {
    let chain = grouped_chain();
    let mut wakes = chain.cache().balance_wakes("ETH");
    chain.balance(&chain.eth, RequestCaller::OrderCheck);
    chain.cache().drop_after_broadcast("ETH");
    chain.node.clear();
    *chain.node.tokens.lock().unwrap().get_mut(&addr(JST)).unwrap() = 3 * UNIT;
    assert_eq!(block_on(chain.jst.refreshed_balance()).unwrap().spendable, units(3));
    assert_eq!(chain.node.count(AGGREGATE3), 0);
    assert_eq!(chain.node.count(&balance_of(JST)), 1);
    for token in [None, Some(JST), Some(JST2)] {
        assert_eq!(
            chain.cache().stored("ETH", &chain.key_of(token)),
            None,
            "nothing stored"
        );
    }
    assert!(wakes.try_recv().is_err(), "nothing stored, nothing woken");
}

/// T35.91: a fresh read that stores an amount other than the one stored before, or where none was stored, wakes the
/// balance watch of the platform once; a second change within 5 seconds does not wake it again, one after them does,
/// and an unchanged amount does not.
#[test]
fn t35_91_a_changed_fresh_read_wakes_the_watch_at_most_once_per_five_seconds() {
    let chain = grouped_chain();
    let mut wakes = chain.cache().balance_wakes("ETH");
    let mut woken = || std::iter::from_fn(|| wakes.try_recv().ok()).count();
    let set_jst2 = |amount: u128| *chain.node.tokens.lock().unwrap().get_mut(&addr(JST2)).unwrap() = amount * UNIT;
    let fresh = || block_on(chain.jst.refreshed_balance()).unwrap();
    // The first read stores where nothing was stored before: a change.
    fresh();
    assert_eq!(woken(), 1, "nothing stored before");
    chain.advance_secs(5);
    fresh();
    assert_eq!(woken(), 0, "an unchanged amount");
    set_jst2(4);
    chain.advance_secs(1);
    fresh();
    assert_eq!(woken(), 1, "the balance of another token of the group changed");
    set_jst2(3);
    chain.advance_secs(4);
    fresh();
    assert_eq!(woken(), 0, "a change within 5 seconds of the wake");
    set_jst2(2);
    chain.advance_secs(1);
    fresh();
    assert_eq!(woken(), 1, "5 seconds after the wake");
    chain.advance_secs(6);
    fresh();
    assert_eq!(woken(), 0, "unchanged again");
}

/// T35.91: a fresh read after an own broadcast dropped the platform's entries, past the settle time, stores where
/// nothing was stored: it wakes the watch once, grouped or single, and the entries it stored are then read from the
/// cache. The 5 second gap holds here too.
#[test]
fn t35_91_a_fresh_read_after_an_own_broadcast_wakes_the_watch_once() {
    let chain = grouped_chain();
    let mut wakes = chain.cache().balance_wakes("ETH");
    chain.balance(&chain.eth, RequestCaller::OrderCheck);
    chain.cache().drop_after_broadcast("ETH");
    chain.advance_secs(61);
    chain.node.clear();
    assert_eq!(block_on(chain.jst.refreshed_balance()).unwrap().spendable, units(7));
    assert!(wakes.try_recv().is_ok(), "the fresh read after the drop woke the watch");
    assert!(wakes.try_recv().is_err(), "one wake");
    assert_eq!(chain.node.count(AGGREGATE3), 1);
    assert_eq!(chain.balance(&chain.eth, RequestCaller::BalanceWatch), units(5));
    assert_eq!(chain.balance(&chain.jst2, RequestCaller::BalanceWatch), units(9));
    assert_eq!(
        chain.node.total(),
        1,
        "the entries the fresh read stored are read from the cache"
    );

    // Single: each fresh read stores its own entry anew; the wakes keep 5 seconds apart.
    let chain = chain_with(json!({}));
    let mut wakes = chain.cache().balance_wakes("ETH");
    for coin in [&chain.eth, &chain.jst, &chain.jst2] {
        chain.balance(coin, RequestCaller::OrderCheck);
    }
    chain.cache().drop_after_broadcast("ETH");
    chain.advance_secs(61);
    let mut woken = || std::iter::from_fn(|| wakes.try_recv().ok()).count();
    block_on(chain.jst.refreshed_balance()).unwrap();
    assert_eq!(woken(), 1, "the fresh read after the drop woke the watch");
    chain.advance_secs(4);
    block_on(chain.jst2.refreshed_balance()).unwrap();
    assert_eq!(woken(), 0, "within 5 seconds of the wake");
    chain.advance_secs(1);
    block_on(chain.eth.refreshed_balance()).unwrap();
    assert_eq!(woken(), 1, "5 seconds after the wake");
}

/// T35.91: a cached read that stores a changed amount of the group, grouped or single, wakes nothing.
#[test]
fn t35_91_a_cached_read_wakes_nothing() {
    let chain = grouped_chain();
    let mut wakes = chain.cache().balance_wakes("ETH");
    chain.balance(&chain.jst2, RequestCaller::OrderCheck);
    *chain.node.tokens.lock().unwrap().get_mut(&addr(JST2)).unwrap() = UNIT;
    chain.advance_secs(61);
    assert_eq!(chain.balance(&chain.jst2, RequestCaller::OrderCheck), units(1));
    assert_eq!(chain.node.count(AGGREGATE3), 2, "the group was read again");
    assert!(wakes.try_recv().is_err(), "only a fresh read wakes the watch");
}
