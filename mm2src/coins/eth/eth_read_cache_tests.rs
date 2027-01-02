//! The cached balance and allowance reads at the level of the coin (CRD ch.35, status note of 2026-12-27 after
//! T35.69: rows T35.70 to T35.75, the parts the coin layer holds) and the fee reuse of more callers (CRD ch.57, status
//! note of 2026-12-27 after R57.2.7: row T16). The checks of the swaps, of `buy` and `sell`, of `setprice` and of
//! `my_balance` that the order-matching side holds are tested there.
//!
//! One scripted node plays the chain: a platform coin `ETH` and two tokens `JST` and `JST2` share it, as the coins of a
//! platform share their nodes. Every request it gets is recorded under a label, so a test counts the requests of one
//! entry. The cache runs on a clock the test holds.

use super::eth_tests::eth_coin_on_ctx;
use super::*;
use crate::eth::alloy_compat::provider::provider_from_transport;
use crate::eth::alloy_compat::transport::test_support::{error_body, result_body, stub_nodes_of_a_set, Call, Reply,
                                                        StubNodes};
use crate::eth::fee_estimation::rpc::get_eth_estimated_fee_per_gas;
use crate::lp_coins_ops::{disable_coin, disable_platform_with_dependents, get_trade_fee};
use crate::request_fee_scope::{with_request_fee_scope, FeeReadKind};
use crate::rpc_command::token_allowance::{get_token_allowance, GetTokenAllowanceRequest};
use crate::{CoinsContext, MmCoinEnum, ReadMode, TradePreimageValue};
use common::block_on;
use futures::channel::oneshot;
use futures::future::join_all;
use mm2_core::mm_ctx::MmCtxBuilder;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

const NODE: &str = "http://node.test";
const JST: &str = "0x2b294F029Fde858b2c62184e8390591755521d8E";
const JST2: &str = "0x0000000000000000000000000000000000000a11";
/// A spender other than the swap contract.
const ROUTER: &str = "0x00000000000000000000000000000000000000f1";
const TX_HASH: &str = "0x1111111111111111111111111111111111111111111111111111111111111111";
/// One unit of an 18-decimal coin.
const UNIT: u128 = 1_000_000_000_000_000_000;
/// One gwei, in wei.
const GWEI: u128 = 1_000_000_000;

fn addr(text: &str) -> Address { Address::from_str(text).unwrap() }

/// What the scripted node answers, and every request it got.
#[derive(Default)]
struct Node {
    /// The platform coin balance of the own address, in wei.
    eth_wei: Mutex<u128>,
    /// The token balances of the own address, by contract.
    tokens: Mutex<HashMap<Address, u128>>,
    /// The allowances the own address gave, by contract and spender.
    allowances: Mutex<HashMap<(Address, Address), u128>>,
    /// Every balance and allowance read is answered with an error.
    reads_fail: AtomicBool,
    /// Every balance and allowance read waits until the test releases it.
    reads_wait: AtomicBool,
    /// The fee methods are answered with an error.
    fees_fail: AtomicBool,
    /// The gas estimate is answered with an error.
    estimate_fails: AtomicBool,
    /// The node's gas-price suggestion in wei; 1 gwei when unset.
    gas_price_wei: Mutex<Option<u128>>,
    /// The base fee that the fee history answers in wei; 1 gwei when unset.
    base_fee_wei: Mutex<Option<u128>>,
    /// A sent transaction is refused.
    sends_refused: AtomicBool,
    /// The transactions the node accepted; the pending nonce of the own address is 7 plus this.
    accepted: AtomicU64,
    /// The reads that wait, with the channel of their answer.
    waiting: Mutex<Vec<(Call, oneshot::Sender<Reply>)>>,
    /// The label of every request, in arrival order.
    seen: Mutex<Vec<String>>,
}

/// The label of a read of the own platform coin balance.
const ETH_BALANCE: &str = "eth_getBalance";

fn balance_of(token: &str) -> String { format!("balanceOf {:?}", addr(token)) }

fn allowance_of(token: &str, spender: Address) -> String { format!("allowance {:?} {spender:?}", addr(token)) }

fn word(value: u128) -> String { format!(r#""0x{value:064x}""#) }

impl Node {
    fn label(call: &Call) -> String {
        if call.method != "eth_call" {
            return call.method.clone();
        }
        let params = &call.request["params"][0];
        let to = addr(params["to"].as_str().unwrap());
        let data = params["data"]
            .as_str()
            .or_else(|| params["input"].as_str())
            .unwrap()
            .trim_start_matches("0x")
            .to_owned();
        match &data[..8] {
            "70a08231" => format!("balanceOf {to:?}"),
            "dd62ed3e" => format!("allowance {to:?} 0x{}", &data[data.len() - 40..]),
            other => format!("eth_call {other}"),
        }
    }

    /// The answer of a balance or allowance read with the current amounts.
    fn read_answer(&self, call: &Call, label: &str) -> Reply {
        if self.reads_fail.load(Ordering::SeqCst) {
            return Reply::Body(error_body(&call.request, -32000, "the node cannot read the state"));
        }
        let result = if label == ETH_BALANCE {
            format!(r#""{:#x}""#, *self.eth_wei.lock().unwrap())
        } else if let Some(token) = label.strip_prefix("balanceOf ") {
            word(*self.tokens.lock().unwrap().get(&addr(token)).unwrap_or(&0))
        } else {
            let mut parts = label.split(' ').skip(1);
            let token = addr(parts.next().unwrap());
            let spender = addr(parts.next().unwrap());
            word(*self.allowances.lock().unwrap().get(&(token, spender)).unwrap_or(&0))
        };
        Reply::Body(result_body(&call.request, &result))
    }

    fn answer(&self, call: &Call) -> Reply {
        let label = Node::label(call);
        self.seen.lock().unwrap().push(label.clone());
        let ok = |text: &str| Reply::Body(result_body(&call.request, text));
        let is_read = label == ETH_BALANCE || label.starts_with("balanceOf ") || label.starts_with("allowance ");
        if is_read {
            if self.reads_wait.load(Ordering::SeqCst) {
                let (sender, receiver) = oneshot::channel();
                let call = Call {
                    uri: call.uri.clone(),
                    host: call.host.clone(),
                    method: call.method.clone(),
                    request: call.request.clone(),
                };
                self.waiting.lock().unwrap().push((call, sender));
                return Reply::When(receiver);
            }
            return self.read_answer(call, &label);
        }
        let fees_fail = self.fees_fail.load(Ordering::SeqCst);
        match call.method.as_str() {
            "eth_gasPrice" | "eth_feeHistory" | "eth_maxPriorityFeePerGas" if fees_fail => {
                Reply::Body(error_body(&call.request, -32000, "no fee"))
            },
            "eth_gasPrice" => ok(&format!(
                r#""{:#x}""#,
                self.gas_price_wei.lock().unwrap().unwrap_or(GWEI)
            )),
            "eth_maxPriorityFeePerGas" => ok(r#""0x3b9aca00""#),
            "eth_feeHistory" => {
                let base = self.base_fee_wei.lock().unwrap().unwrap_or(GWEI);
                ok(&format!(
                    r#"{{"oldestBlock":"0x1","baseFeePerGas":["{base:#x}","{base:#x}"],"gasUsedRatio":[0.5],"reward":[["0x3b9aca00"]]}}"#
                ))
            },
            "eth_estimateGas" if self.estimate_fails.load(Ordering::SeqCst) => {
                Reply::Body(error_body(&call.request, -32000, "gas required exceeds allowance (0)"))
            },
            "eth_estimateGas" => ok(r#""0x5208""#),
            "eth_getTransactionCount" => ok(&format!(r#""{:#x}""#, 7 + self.accepted.load(Ordering::SeqCst))),
            "eth_getTransactionByHash" => ok("null"),
            "eth_chainId" => ok(r#""0x1""#),
            "eth_blockNumber" => ok(r#""0x64""#),
            "eth_sendRawTransaction" if self.sends_refused.load(Ordering::SeqCst) => Reply::Body(error_body(
                &call.request,
                -32000,
                "insufficient funds for gas * price + value",
            )),
            "eth_sendRawTransaction" => {
                self.accepted.fetch_add(1, Ordering::SeqCst);
                ok(&format!(r#""{TX_HASH}""#))
            },
            other => panic!("the scripted node does not serve `{other}`"),
        }
    }

    /// Answers the reads that wait with the current amounts; later reads are answered at once.
    fn release(&self) {
        self.reads_wait.store(false, Ordering::SeqCst);
        let waiting = std::mem::take(&mut *self.waiting.lock().unwrap());
        for (call, sender) in waiting {
            let reply = self.read_answer(&call, &Node::label(&call));
            sender.send(reply).ok();
        }
    }

    /// How many requests of `label` came since the last [`Node::clear`].
    fn count(&self, label: &str) -> usize { self.seen.lock().unwrap().iter().filter(|seen| *seen == label).count() }

    fn clear(&self) { self.seen.lock().unwrap().clear(); }

    /// Sets the platform coin balance, in whole coins.
    fn set_eth(&self, coins: u128) { *self.eth_wei.lock().unwrap() = coins * UNIT; }

    /// Sets a token balance, in the token's smallest units.
    fn set_token(&self, token: &str, units: u128) { self.tokens.lock().unwrap().insert(addr(token), units); }

    /// Sets an allowance, in the token's smallest units.
    fn set_allowance(&self, token: &str, spender: Address, units: u128) {
        self.allowances.lock().unwrap().insert((addr(token), spender), units);
    }
}

/// The platform coin and its two tokens over one scripted node, registered on one context.
struct Chain {
    ctx: MmArc,
    eth: EthCoin,
    jst: EthCoin,
    jst2: EthCoin,
    node: Arc<Node>,
    /// The time of the cache's clock, in milliseconds.
    now: Arc<AtomicU64>,
    _nodes: StubNodes,
}

/// Adds the members of `extra` to the coins-file entry `entry`.
fn with_members(mut entry: Json, extra: &Json) -> Json {
    if let Some(members) = extra.as_object() {
        entry.as_object_mut().unwrap().extend(members.clone());
    }
    entry
}

/// The chain whose coins-file entries of `ETH` and `JST` have the members of `eth_extra` and `jst_extra`.
fn chain_with(eth_extra: Json, jst_extra: Json) -> Chain {
    let eth_entry = json!({"coin": "ETH", "name": "ethereum", "protocol": {"type": "ETH"}, "mm2": 1});
    let jst_entry = json!({"coin": "JST", "name": "jst", "mm2": 1,
        "protocol": {"type": "ERC20", "protocol_data": {"platform": "ETH", "contract_address": JST}}});
    let jst2_entry = json!({"coin": "JST2", "name": "jst2", "mm2": 1,
        "protocol": {"type": "ERC20", "protocol_data": {"platform": "ETH", "contract_address": JST2}}});
    let conf = json!({
        "netid": mm2_net_config::SUPPORTED_NETIDS[0],
        "coins": [with_members(eth_entry, &eth_extra), with_members(jst_entry, &jst_extra), jst2_entry],
    });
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
    node.set_eth(5);
    node.set_token(JST, 7 * UNIT);
    node.set_token(JST2, 9 * UNIT);
    Chain {
        ctx,
        eth,
        jst,
        jst2,
        node,
        now,
        _nodes: nodes,
    }
}

fn chain() -> Chain { chain_with(json!({}), json!({})) }

impl Chain {
    fn advance_secs(&self, secs: u64) { self.now.fetch_add(secs * 1000, Ordering::SeqCst); }

    fn swap_contract(&self) -> Address { self.jst.swap_contract_address }

    /// Fills every entry of the platform the tests read: the three balances and the two allowances of `JST`.
    fn fill_entries(&self) {
        for coin in [&self.eth, &self.jst, &self.jst2] {
            cached_balance(coin);
        }
        cached_allowance(&self.jst, self.swap_contract());
        cached_allowance(&self.jst, addr(ROUTER));
    }

    /// The requests that filling every entry sends.
    fn entry_labels(&self) -> Vec<String> {
        vec![
            ETH_BALANCE.to_owned(),
            balance_of(JST),
            balance_of(JST2),
            allowance_of(JST, self.swap_contract()),
            allowance_of(JST, addr(ROUTER)),
        ]
    }

    /// Asserts that each entry was read with one request since the last clear.
    fn assert_each_entry_read_once(&self, after: &str) {
        for label in self.entry_labels() {
            assert_eq!(self.node.count(&label), 1, "after {after}: {label}");
        }
    }
}

fn cached_balance(coin: &EthCoin) -> BigDecimal {
    block_on(coin.my_balance_by_mode(ReadMode::Cached).compat())
        .unwrap()
        .spendable
}

fn cached_allowance(coin: &EthCoin, spender: Address) -> U256 {
    block_on(coin.allowance_by_mode(spender, ReadMode::Cached)).unwrap()
}

fn units(amount: u64) -> BigDecimal { BigDecimal::from(amount) }

// ---- T35.70 -------------------------------------------------------------------------------------------------------

#[test]
fn t35_70_two_cached_reads_within_the_lifetime_send_one_request_and_one_after_it_sends_another() {
    let chain = chain();
    for (coin, label, amount) in [
        (&chain.eth, ETH_BALANCE.to_owned(), 5),
        (&chain.jst, balance_of(JST), 7),
    ] {
        assert_eq!(cached_balance(coin), units(amount));
        assert_eq!(cached_balance(coin), units(amount));
        assert_eq!(chain.node.count(&label), 1, "{label}");
    }
    // Just before the end of the default lifetime of 60 s the entries still answer.
    chain.advance_secs(59);
    cached_balance(&chain.eth);
    cached_balance(&chain.jst);
    assert_eq!(chain.node.count(ETH_BALANCE), 1);
    chain.advance_secs(1);
    chain.node.set_eth(6);
    assert_eq!(cached_balance(&chain.eth), units(6));
    cached_balance(&chain.jst);
    assert_eq!(chain.node.count(ETH_BALANCE), 2);
    assert_eq!(chain.node.count(&balance_of(JST)), 2);
}

#[test]
fn t35_70_a_fresh_read_sends_a_request_each_time_and_stores_its_answer() {
    let chain = chain();
    for coin in [&chain.eth, &chain.jst] {
        block_on(coin.refreshed_balance()).unwrap();
        block_on(coin.refreshed_balance()).unwrap();
    }
    assert_eq!(chain.node.count(ETH_BALANCE), 2);
    assert_eq!(chain.node.count(&balance_of(JST)), 2);
    // The fresh answer was stored: a cached read right after it sends nothing, and gives the fresh amount.
    chain.node.set_eth(8);
    let fresh = block_on(chain.eth.refreshed_balance()).unwrap().spendable;
    assert_eq!(fresh, units(8));
    chain.node.clear();
    assert_eq!(cached_balance(&chain.eth), units(8));
    assert_eq!(cached_balance(&chain.jst), units(7));
    assert_eq!(chain.node.count(ETH_BALANCE), 0);
    assert_eq!(chain.node.count(&balance_of(JST)), 0);
}

#[test]
fn t35_70_with_balance_cache_secs_0_each_read_sends_a_request() {
    let chain = chain_with(json!({ "balance_cache_secs": 0 }), json!({}));
    for _ in 0..3 {
        cached_balance(&chain.eth);
        cached_balance(&chain.jst);
        cached_allowance(&chain.jst, chain.swap_contract());
        block_on(chain.jst.base_coin_balance_by_mode(ReadMode::Cached).compat()).unwrap();
    }
    // The platform's 0 is the token's too, as the token gives none of its own.
    assert_eq!(chain.node.count(ETH_BALANCE), 6);
    assert_eq!(chain.node.count(&balance_of(JST)), 3);
    assert_eq!(chain.node.count(&allowance_of(JST, chain.swap_contract())), 3);
    // A fresh read stores nothing either.
    chain.node.clear();
    block_on(chain.eth.refreshed_balance()).unwrap();
    cached_balance(&chain.eth);
    assert_eq!(chain.node.count(ETH_BALANCE), 2);
}

#[test]
fn t35_70_a_read_that_fails_stores_nothing() {
    let chain = chain();
    chain.node.reads_fail.store(true, Ordering::SeqCst);
    assert!(block_on(chain.eth.my_balance_by_mode(ReadMode::Cached).compat()).is_err());
    assert!(block_on(chain.jst.allowance_by_mode(chain.swap_contract(), ReadMode::Cached)).is_err());
    assert!(block_on(chain.eth.refreshed_balance()).is_err());
    chain.node.reads_fail.store(false, Ordering::SeqCst);
    chain.node.clear();
    assert_eq!(cached_balance(&chain.eth), units(5));
    assert_eq!(cached_allowance(&chain.jst, chain.swap_contract()), U256::zero());
    assert_eq!(chain.node.count(ETH_BALANCE), 1);
    assert_eq!(chain.node.count(&allowance_of(JST, chain.swap_contract())), 1);
}

#[test]
fn t35_70_a_tokens_own_balance_cache_secs_wins_over_its_platforms() {
    // The platform keeps its entries for 3600 s; the token gives 0, so its reads go to the node each time, also its
    // read of the platform coin balance for the fee, which judges the shared entry by the token's lifetime.
    let chain = chain_with(
        json!({ "balance_cache_secs": 3600 }),
        json!({ "balance_cache_secs": 0 }),
    );
    for _ in 0..2 {
        cached_balance(&chain.eth);
        cached_balance(&chain.jst);
        cached_balance(&chain.jst2);
    }
    assert_eq!(chain.node.count(ETH_BALANCE), 1);
    assert_eq!(chain.node.count(&balance_of(JST)), 2);
    assert_eq!(chain.node.count(&balance_of(JST2)), 1, "JST2 has the platform's 3600");
    chain.node.clear();
    block_on(chain.jst.base_coin_balance_by_mode(ReadMode::Cached).compat()).unwrap();
    assert_eq!(chain.node.count(ETH_BALANCE), 1);
}

/// The activation of the EVM coin `ticker` with `entry` as its coins-file entry, over a node that is never reached.
fn activate(ctx: &MmArc, ticker: &str, entry: &Json, protocol: CoinProtocol) -> Result<EthCoin, String> {
    let params = EthCoinActivationParams {
        urls: vec!["http://dummy.dummy".to_owned()],
        swap_contract_address: Some(addr("0x7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94")),
        ..Default::default()
    };
    block_on(eth_coin_from_params_with_priv_key(
        ctx, ticker, entry, &params, &[1u8; 32], protocol,
    ))
    .map_err(|e| e.to_string())
}

#[test]
fn t35_70_an_unusable_balance_cache_secs_fails_the_activation_naming_the_key() {
    let token_entry = json!({"coin": "JST", "mm2": 1, "decimals": 18,
        "protocol": {"type": "ERC20", "protocol_data": {"platform": "ETH", "contract_address": JST}}});
    let erc20 = || CoinProtocol::ERC20 {
        platform: "ETH".to_owned(),
        contract_address: JST.to_owned(),
    };
    for bad in [json!(3601), json!(-1), json!("5")] {
        let entry = json!({"coin": "ETH", "protocol": {"type": "ETH"}, "mm2": 1, "balance_cache_secs": bad});
        let ctx = MmCtxBuilder::new()
            .with_conf(json!({
                "netid": mm2_net_config::SUPPORTED_NETIDS[0],
                "coins": [entry.clone(), token_entry.clone()],
            }))
            .into_mm_arc();
        let error = activate(&ctx, "ETH", &entry, CoinProtocol::ETH { chain_id: None }).unwrap_err();
        assert!(error.contains("balance_cache_secs"), "{bad}: {error}");
        // A token with no value of its own reads the platform's.
        let error = activate(&ctx, "JST", &token_entry, erc20()).unwrap_err();
        assert!(error.contains("balance_cache_secs"), "the token over {bad}: {error}");
    }
    // A usable value does not fail on the key (the activation then goes on to its node, which is unreachable).
    let entry = json!({"coin": "ETH", "protocol": {"type": "ETH"}, "mm2": 1, "balance_cache_secs": 3600});
    let ctx = MmCtxBuilder::new()
        .with_conf(json!({ "netid": mm2_net_config::SUPPORTED_NETIDS[0], "coins": [entry.clone()] }))
        .into_mm_arc();
    if let Err(error) = activate(&ctx, "ETH", &entry, CoinProtocol::ETH { chain_id: None }) {
        assert!(!error.contains("balance_cache_secs"), "{error}");
    }
}

// ---- T35.71 -------------------------------------------------------------------------------------------------------

/// The signed bytes of a withdraw of `amount` units of `coin` to the own address.
fn withdraw_bytes(chain: &Chain, coin: &EthCoin, amount: &str) -> Vec<u8> {
    let req: WithdrawRequest = json::from_value(json!({
        "coin": coin.ticker(),
        "to": checksum_address(&format!("{:?}", coin.my_address)),
        "amount": amount,
    }))
    .unwrap();
    let details = block_on(withdraw_impl(chain.ctx.clone(), coin.clone(), req)).unwrap();
    details.tx_hex.0.clone()
}

#[test]
fn t35_71_every_broadcast_drops_every_entry_of_the_platform() {
    let chain = chain();
    chain.node.set_allowance(JST, chain.swap_contract(), 0);
    let broadcasts: [(&str, &dyn Fn(&Chain)); 5] = [
        ("a withdraw of the platform coin", &|chain| {
            let bytes = withdraw_bytes(chain, &chain.eth, "1");
            block_on(chain.eth.send_raw_tx_bytes(&bytes).compat()).unwrap();
        }),
        ("a withdraw of the token", &|chain| {
            let bytes = withdraw_bytes(chain, &chain.jst, "1");
            block_on(chain.jst.send_raw_tx_bytes(&bytes).compat()).unwrap();
        }),
        ("an approval", &|chain| {
            block_on(chain.jst.approve(chain.swap_contract(), 1.into()).compat()).unwrap();
        }),
        ("a broadcast that fails", &|chain| {
            chain.node.sends_refused.store(true, Ordering::SeqCst);
            assert!(block_on(chain.jst2.approve(chain.swap_contract(), 1.into()).compat()).is_err());
            chain.node.sends_refused.store(false, Ordering::SeqCst);
        }),
        ("a raw transaction that fails", &|chain| {
            chain.node.sends_refused.store(true, Ordering::SeqCst);
            assert!(block_on(chain.eth.send_raw_tx_bytes(&[1, 2, 3]).compat()).is_err());
            chain.node.sends_refused.store(false, Ordering::SeqCst);
        }),
    ];
    for (name, broadcast) in broadcasts {
        chain.fill_entries();
        chain.node.clear();
        broadcast(&chain);
        // Past the settle time (15 s without an `avg_blocktime`) and within the lifetime of the entries filled before
        // the broadcast, so that a request shows the drop and not the settle time.
        chain.advance_secs(SETTLE_SECS);
        chain.node.clear();
        chain.fill_entries();
        chain.assert_each_entry_read_once(name);
    }
}

/// The settle time after a broadcast of the chain's coins, which give no `avg_blocktime`, in seconds.
const SETTLE_SECS: u64 = 15;

#[test]
fn t35_71_within_the_settle_time_after_a_broadcast_a_read_sends_a_request_and_stores_nothing() {
    let chain = chain();
    cached_balance(&chain.eth);
    block_on(chain.eth.send_raw_tx_bytes(&[1, 2, 3]).compat()).unwrap();
    chain.advance_secs(1);
    chain.node.clear();
    // One second after the broadcast each cached read sends its request, and none is stored.
    chain.node.set_eth(4);
    assert_eq!(cached_balance(&chain.eth), units(4));
    assert_eq!(cached_balance(&chain.eth), units(4));
    cached_allowance(&chain.jst, chain.swap_contract());
    cached_allowance(&chain.jst, chain.swap_contract());
    assert_eq!(chain.node.count(ETH_BALANCE), 2);
    assert_eq!(chain.node.count(&allowance_of(JST, chain.swap_contract())), 2);
    // So does `my_balance` with `fresh: true`.
    block_on(chain.eth.refreshed_balance()).unwrap();
    cached_balance(&chain.eth);
    assert_eq!(chain.node.count(ETH_BALANCE), 4, "the fresh answer was not stored");
    // Reads that start within the settle time and are answered after it share no request and store nothing.
    chain.node.reads_wait.store(true, Ordering::SeqCst);
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let jst = chain.jst.clone();
            std::thread::spawn(move || block_on(jst.my_balance_by_mode(ReadMode::Cached).compat()))
        })
        .collect();
    let started = std::time::Instant::now();
    while chain.node.waiting.lock().unwrap().len() < 2 && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        chain.node.waiting.lock().unwrap().len(),
        2,
        "each read sent its own request"
    );
    chain.advance_secs(SETTLE_SECS);
    chain.node.release();
    for reader in readers {
        reader.join().unwrap().unwrap();
    }
    chain.node.clear();
    // After the settle time a read stores its answer again.
    cached_balance(&chain.jst);
    cached_balance(&chain.jst);
    cached_balance(&chain.eth);
    cached_balance(&chain.eth);
    assert_eq!(
        chain.node.count(&balance_of(JST)),
        1,
        "the late answers were not stored; this read stored"
    );
    assert_eq!(chain.node.count(ETH_BALANCE), 1);
}

#[test]
fn t35_71_the_settle_time_follows_the_platforms_avg_blocktime() {
    let chain = chain_with(json!({ "avg_blocktime": 12 }), json!({}));
    block_on(chain.jst.send_raw_tx_bytes(&[1, 2, 3]).compat()).unwrap();
    chain.advance_secs(35);
    chain.node.clear();
    cached_balance(&chain.jst);
    cached_balance(&chain.jst);
    assert_eq!(
        chain.node.count(&balance_of(JST)),
        2,
        "within the 36 s of three blocks of 12 s"
    );
    chain.advance_secs(1);
    chain.node.clear();
    cached_balance(&chain.jst);
    cached_balance(&chain.jst);
    assert_eq!(chain.node.count(&balance_of(JST)), 1);
}

#[test]
fn t35_71_an_entry_a_token_stored_within_the_platforms_settle_time_is_not_used_by_the_platform() {
    // The platform's settle time is 36 s (three blocks of 12 s); the token's is its lifetime of 10 s.
    let chain = chain_with(json!({ "avg_blocktime": 12 }), json!({ "balance_cache_secs": 10 }));
    let platform_balance =
        |coin: &EthCoin| block_on(coin.base_coin_balance_by_mode(ReadMode::Cached).compat()).unwrap();
    block_on(chain.jst.send_raw_tx_bytes(&[1, 2, 3]).compat()).unwrap();
    // At 12 s the token's check stores the platform balance, which may be from before the transaction is mined.
    chain.advance_secs(12);
    chain.node.clear();
    assert_eq!(platform_balance(&chain.jst), units(5));
    assert_eq!(platform_balance(&chain.jst), units(5));
    assert_eq!(chain.node.count(ETH_BALANCE), 1, "the token stored the entry");
    // At 40 s the platform coin does not use that entry, though it is young for it: it sends a request and uses the
    // new answer, which it stores.
    chain.node.set_eth(4);
    chain.advance_secs(28);
    chain.node.clear();
    assert_eq!(platform_balance(&chain.eth), units(4));
    assert_eq!(platform_balance(&chain.eth), units(4));
    assert_eq!(chain.node.count(ETH_BALANCE), 1);
}

#[test]
fn t35_71_a_read_started_before_a_broadcast_and_answered_after_it_does_not_store_its_answer() {
    let chain = chain();
    chain.node.reads_wait.store(true, Ordering::SeqCst);
    let eth = chain.eth.clone();
    let read = std::thread::spawn(move || block_on(eth.my_balance_by_mode(ReadMode::Cached).compat()));
    // The read is at the node, which holds its answer.
    while chain.node.waiting.lock().unwrap().is_empty() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    block_on(chain.eth.send_raw_tx_bytes(&[1, 2, 3]).compat()).unwrap();
    chain.node.set_eth(4);
    chain.node.release();
    assert_eq!(read.join().unwrap().unwrap().spendable, units(4));
    // Past the settle time, so that a request shows the generation rule and not the settle time.
    chain.advance_secs(SETTLE_SECS);
    chain.node.clear();
    cached_balance(&chain.eth);
    assert_eq!(chain.node.count(ETH_BALANCE), 1, "the answer was not stored");
}

#[test]
fn t35_71_disabling_the_token_drops_its_entries_and_disabling_the_platform_drops_all() {
    let chain = chain();
    chain.fill_entries();
    block_on(disable_coin(&chain.ctx, "JST")).unwrap();
    chain.node.clear();
    chain.fill_entries();
    assert_eq!(chain.node.count(ETH_BALANCE), 0, "the platform's entry is kept");
    assert_eq!(
        chain.node.count(&balance_of(JST2)),
        0,
        "the other token's entry is kept"
    );
    assert_eq!(chain.node.count(&balance_of(JST)), 1);
    assert_eq!(chain.node.count(&allowance_of(JST, chain.swap_contract())), 1);
    assert_eq!(chain.node.count(&allowance_of(JST, addr(ROUTER))), 1);
    // A disable starts no settle time: the entries read again right after it are stored.
    chain.node.clear();
    chain.fill_entries();
    assert!(
        chain.node.seen.lock().unwrap().is_empty(),
        "stored after the token's disable"
    );

    block_on(disable_platform_with_dependents(&chain.ctx, "ETH")).unwrap();
    chain.node.clear();
    chain.fill_entries();
    chain.assert_each_entry_read_once("the platform's disable");
    chain.node.clear();
    chain.fill_entries();
    assert!(
        chain.node.seen.lock().unwrap().is_empty(),
        "stored after the platform's disable"
    );
}

// ---- T35.72 -------------------------------------------------------------------------------------------------------

#[test]
fn t35_72_ten_reads_of_one_entry_that_start_together_send_one_request() {
    for fails in [false, true] {
        let chain = chain();
        chain.node.reads_wait.store(true, Ordering::SeqCst);
        let mut reads: Vec<_> = (0..10)
            .map(|_| {
                let jst = chain.jst.clone();
                Box::pin(async move { jst.my_balance_by_mode(ReadMode::Cached).compat().await })
            })
            .collect();
        // All ten start before any answer comes: each is polled once, then they are driven together.
        block_on(async {
            for read in reads.iter_mut() {
                assert!(futures::poll!(read.as_mut()).is_pending());
            }
        });
        let driven = std::thread::spawn(move || block_on(join_all(reads)));
        while chain.node.waiting.lock().unwrap().is_empty() {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        chain.node.reads_fail.store(fails, Ordering::SeqCst);
        chain.node.release();
        let answers = driven.join().unwrap();
        assert_eq!(chain.node.count(&balance_of(JST)), 1);
        if fails {
            assert!(answers.iter().all(Result::is_err), "every read gets the error");
        } else {
            assert!(answers
                .iter()
                .all(|answer| answer.as_ref().unwrap().spendable == units(7)));
        }
        chain.node.reads_fail.store(false, Ordering::SeqCst);
        chain.node.clear();
        cached_balance(&chain.jst);
        let expected = if fails { 1 } else { 0 };
        assert_eq!(chain.node.count(&balance_of(JST)), expected, "stored only an answer");
    }
}

#[test]
fn t35_72_reads_of_two_entries_send_two_requests() {
    let chain = chain();
    let reads = [chain.jst.clone(), chain.jst2.clone()]
        .map(|coin| async move { coin.my_balance_by_mode(ReadMode::Cached).compat().await });
    for answer in block_on(join_all(reads)) {
        answer.unwrap();
    }
    assert_eq!(chain.node.count(&balance_of(JST)), 1);
    assert_eq!(chain.node.count(&balance_of(JST2)), 1);
}

// ---- T35.73 -------------------------------------------------------------------------------------------------------

#[test]
fn t35_73_the_platform_balance_for_the_fee_of_two_tokens_is_the_platforms_own_entry() {
    let chain = chain();
    // The read of the platform coin balance that the check of a token's order makes, for two tokens, and the platform
    // coin's own balance.
    for token in [&chain.jst, &chain.jst2] {
        let balance = block_on(token.base_coin_balance_by_mode(ReadMode::Cached).compat()).unwrap();
        assert_eq!(balance, units(5));
    }
    assert_eq!(cached_balance(&chain.eth), units(5));
    assert_eq!(chain.node.count(ETH_BALANCE), 1);
}

/// The sender trade fee of an order-time check of `JST`, for 1 unit.
fn order_fee(chain: &Chain) -> TradeFee {
    let value = TradePreimageValue::Exact(units(1));
    let fee = chain
        .jst
        .get_sender_trade_fee_by_mode(value, FeeApproxStage::OrderIssue, ReadMode::Cached);
    block_on(with_request_fee_scope(&chain.ctx, fee)).unwrap()
}

#[test]
fn t35_73_the_allowance_for_the_swap_contract_is_read_once_within_the_lifetime_and_again_after_an_approval() {
    let chain = chain();
    chain.node.set_allowance(JST, chain.swap_contract(), 100 * UNIT);
    let label = allowance_of(JST, chain.swap_contract());
    order_fee(&chain);
    order_fee(&chain);
    assert_eq!(chain.node.count(&label), 1);
    block_on(chain.jst.approve(chain.swap_contract(), U256::max_value()).compat()).unwrap();
    // Past the settle time after the approval's broadcast; the entry read before it would still be young.
    chain.advance_secs(SETTLE_SECS);
    chain.node.clear();
    order_fee(&chain);
    order_fee(&chain);
    assert_eq!(chain.node.count(&label), 1);
    // After the lifetime it is read again.
    chain.advance_secs(60);
    chain.node.clear();
    order_fee(&chain);
    assert_eq!(chain.node.count(&label), 1);
}

// ---- T35.74 -------------------------------------------------------------------------------------------------------

/// Fills every entry with the node's current amounts, then changes the amounts, so that every entry holds a wrong
/// amount: the balances become 0 and the allowances 0.
fn wrong_entries(chain: &Chain) {
    chain.node.set_allowance(JST, chain.swap_contract(), 1_000 * UNIT);
    chain.node.set_allowance(JST, addr(ROUTER), 1_000 * UNIT);
    chain.fill_entries();
    chain.node.set_eth(0);
    chain.node.set_token(JST, 0);
    chain.node.set_token(JST2, 0);
    chain.node.set_allowance(JST, chain.swap_contract(), 0);
    chain.node.set_allowance(JST, addr(ROUTER), 0);
    chain.node.clear();
}

#[test]
fn t35_74_the_plain_reads_send_their_request_and_use_its_answer() {
    let chain = chain();
    wrong_entries(&chain);
    // The plain balance read, which the balance event stream makes (`watched_balance` of the order-matching side's
    // balance streamer) and the v1 swap starts make through their checks.
    for (coin, label) in [(&chain.eth, ETH_BALANCE.to_owned()), (&chain.jst, balance_of(JST))] {
        let balance = block_on(MarketCoinOps::my_balance(coin).compat()).unwrap();
        assert_eq!(balance.spendable, units(0));
        // The v2 maker start (`maker_swap_v2.rs`, state `Initialize`) and the v2 taker start (`taker_swap_v2.rs`,
        // state `Initialize`) read the spendable balance this way.
        assert_eq!(block_on(coin.my_spendable_balance().compat()).unwrap(), units(0));
        assert_eq!(chain.node.count(&label), 2, "{label}");
    }
    // The platform coin balance for a token's fee.
    assert_eq!(block_on(chain.jst.base_coin_balance().compat()).unwrap(), units(0));
    assert_eq!(chain.node.count(ETH_BALANCE), 3);
    // The allowance read.
    assert_eq!(
        block_on(chain.jst.allowance(chain.swap_contract()).compat()).unwrap(),
        U256::zero()
    );
    assert_eq!(chain.node.count(&allowance_of(JST, chain.swap_contract())), 1);
    // Nothing of it was stored: the entries still hold the wrong amounts.
    assert_eq!(cached_balance(&chain.eth), units(5));
}

#[test]
fn t35_74_the_fee_reads_of_the_v2_starts_and_of_the_taker_fee_send_their_request() {
    let chain = chain();
    wrong_entries(&chain);
    // The sender fee of the v2 maker and taker starts (`get_sender_trade_fee` with the start stage) reads the token's
    // allowance fresh: the fresh 0 makes it add the gas of an approval, which the cached 1000 would not.
    let value = || TradePreimageValue::Exact(units(1));
    let start_fee = block_on(chain.jst.get_sender_trade_fee(value(), FeeApproxStage::StartSwap)).unwrap();
    assert_eq!(chain.node.count(&allowance_of(JST, chain.swap_contract())), 1);
    assert_eq!(
        chain.node.count("eth_estimateGas"),
        1,
        "the approval's gas was estimated"
    );
    // The same fee read through the cache takes the cached 1000 and needs no approval.
    let order_fee = block_on(chain.jst.get_sender_trade_fee_by_mode(
        value(),
        FeeApproxStage::StartSwap,
        ReadMode::Cached,
    ))
    .unwrap();
    assert!(order_fee.amount < start_fee.amount);
    // The fee of the taker fee (`get_fee_to_send_taker_fee`, called at the v1 taker start) reads the balances fresh
    // when its gas estimate fails: the fresh 0 is reported.
    chain.node.estimate_fails.store(true, Ordering::SeqCst);
    chain.node.clear();
    let error = block_on(chain.jst.get_fee_to_send_taker_fee(units(1), FeeApproxStage::StartSwap)).unwrap_err();
    assert!(error.to_string().contains("available 0"), "{error}");
    assert_eq!(chain.node.count(&balance_of(JST)), 1);
}

#[test]
fn t35_74_the_allowance_read_before_a_payment_sends_its_request() {
    let chain = chain();
    wrong_entries(&chain);
    // The cached allowance of 1000 would let the payment go without an approval; the fresh 0 makes it approve first.
    let payment = chain.jst.send_hash_time_locked_payment(
        vec![1; 32],
        units_to_wei(1),
        2_000_000_000,
        &[2; 20],
        chain.jst.my_address,
        chain.swap_contract(),
    );
    block_on(payment.compat()).unwrap();
    assert_eq!(chain.node.count(&allowance_of(JST, chain.swap_contract())), 1);
    assert_eq!(
        chain.node.count("eth_sendRawTransaction"),
        2,
        "the approval and the payment"
    );
}

fn units_to_wei(amount: u64) -> U256 { U256::from(amount) * U256::from(UNIT) }

#[test]
fn t35_74_get_token_allowance_without_cached_sends_its_request() {
    let chain = chain();
    wrong_entries(&chain);
    let allowance = block_on(get_token_allowance(chain.ctx.clone(), allowance_request(ROUTER, None))).unwrap();
    assert_eq!(allowance, units(0));
    assert_eq!(chain.node.count(&allowance_of(JST, addr(ROUTER))), 1);
}

// ---- T35.75 -------------------------------------------------------------------------------------------------------

fn allowance_request(spender: &str, cached: Option<Json>) -> GetTokenAllowanceRequest {
    let mut body = json!({ "coin": "JST", "spender": spender });
    if let Some(cached) = cached {
        body["cached"] = cached;
    }
    json::from_value(body).unwrap()
}

fn allowance_rpc(chain: &Chain, spender: &str, cached: Option<Json>) -> BigDecimal {
    block_on(get_token_allowance(
        chain.ctx.clone(),
        allowance_request(spender, cached),
    ))
    .unwrap()
}

#[test]
fn t35_75_get_token_allowance_with_cached_reads_one_entry_per_spender() {
    let chain = chain();
    chain.node.set_allowance(JST, addr(ROUTER), 3 * UNIT);
    chain.node.set_allowance(JST, chain.swap_contract(), 4 * UNIT);
    let swap_contract = checksum_address(&format!("{:?}", chain.swap_contract()));
    for _ in 0..2 {
        assert_eq!(allowance_rpc(&chain, ROUTER, Some(json!(true))), units(3));
        assert_eq!(allowance_rpc(&chain, &swap_contract, Some(json!(true))), units(4));
    }
    assert_eq!(chain.node.count(&allowance_of(JST, addr(ROUTER))), 1);
    assert_eq!(chain.node.count(&allowance_of(JST, chain.swap_contract())), 1);
    // The entry of the swap contract is the one the order-time checks read.
    chain.node.clear();
    cached_allowance(&chain.jst, chain.swap_contract());
    assert_eq!(chain.node.count(&allowance_of(JST, chain.swap_contract())), 0);
}

#[test]
fn t35_75_get_token_allowance_without_cached_reads_each_time_and_stores_nothing() {
    let chain = chain();
    for cached in [None, Some(json!(false))] {
        chain.node.clear();
        allowance_rpc(&chain, ROUTER, cached.clone());
        allowance_rpc(&chain, ROUTER, cached);
        assert_eq!(chain.node.count(&allowance_of(JST, addr(ROUTER))), 2);
    }
    chain.node.clear();
    allowance_rpc(&chain, ROUTER, Some(json!(true)));
    assert_eq!(
        chain.node.count(&allowance_of(JST, addr(ROUTER))),
        1,
        "nothing was stored"
    );
}

#[test]
fn t35_75_cached_given_as_a_string_is_an_error_naming_the_key() {
    let body = json!({ "coin": "JST", "spender": ROUTER, "cached": "true" });
    let error = json::from_value::<GetTokenAllowanceRequest>(body).unwrap_err();
    assert!(error.to_string().contains("cached"), "{error}");
}

// ---- ch.57 T16 ----------------------------------------------------------------------------------------------------

fn trade_fee_rpc(chain: &Chain, ticker: &str) {
    block_on(get_trade_fee(chain.ctx.clone(), json!({ "coin": ticker }))).unwrap();
}

fn estimate_rpc(chain: &Chain, ticker: &str, estimator: &str) -> Result<(), String> {
    let req = json::from_value(json!({ "coin": ticker, "estimator_type": estimator })).unwrap();
    block_on(get_eth_estimated_fee_per_gas(chain.ctx.clone(), req))
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn fee_chain(secs: u64) -> Chain {
    chain_with(
        json!({ "fee_estimate_cache_secs": secs }),
        json!({ "fee_estimate_cache_secs": secs }),
    )
}

/// How long a fee test may run. One takes well under a second; the bound is wide for a loaded host.
const FEE_TEST_LIMIT: Duration = Duration::from_secs(120);

/// Runs `body` on its own thread and fails the test when it has not ended within [`FEE_TEST_LIMIT`]. A fee read that
/// waits for itself inside a request scope then shows as a failed test, not as a run that never ends.
fn within_limit(body: impl FnOnce() + Send + 'static) {
    let (done, ended) = std::sync::mpsc::channel();
    let runner = std::thread::spawn(move || {
        body();
        let _ = done.send(());
    });
    match ended.recv_timeout(FEE_TEST_LIMIT) {
        Ok(()) => runner.join().unwrap(),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("the test did not end within {FEE_TEST_LIMIT:?}"),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => std::panic::resume_unwind(runner.join().unwrap_err()),
    }
}

#[test]
fn t57_16_two_trade_fee_requests_of_the_platform_and_the_token_resolve_the_gas_price_once() {
    within_limit(|| {
        let chain = fee_chain(600);
        trade_fee_rpc(&chain, "ETH");
        trade_fee_rpc(&chain, "JST");
        assert_eq!(chain.node.count("eth_gasPrice"), 1);
    });
}

#[test]
fn t57_16_two_estimate_requests_with_one_estimator_send_one_fee_history() {
    within_limit(|| {
        let chain = fee_chain(600);
        estimate_rpc(&chain, "ETH", "Simple").unwrap();
        estimate_rpc(&chain, "JST", "Simple").unwrap();
        assert_eq!(chain.node.count("eth_feeHistory"), 1);
        // The other estimator is read on its own (with no gas service configured it reads the fee history as well).
        estimate_rpc(&chain, "ETH", "Provider").unwrap();
        estimate_rpc(&chain, "JST", "Provider").unwrap();
        assert_eq!(chain.node.count("eth_feeHistory"), 2);
    });
}

#[test]
fn t57_16_with_fee_estimate_cache_secs_0_each_request_reads() {
    within_limit(|| {
        let chain = fee_chain(0);
        trade_fee_rpc(&chain, "ETH");
        trade_fee_rpc(&chain, "JST");
        assert_eq!(chain.node.count("eth_gasPrice"), 2);
        chain.node.clear();
        estimate_rpc(&chain, "ETH", "Simple").unwrap();
        estimate_rpc(&chain, "JST", "Simple").unwrap();
        assert_eq!(chain.node.count("eth_feeHistory"), 2);
    });
}

#[test]
fn t57_16_a_failed_estimate_stores_nothing() {
    within_limit(|| {
        let chain = fee_chain(600);
        chain.node.fees_fail.store(true, Ordering::SeqCst);
        assert!(estimate_rpc(&chain, "ETH", "Simple").is_err());
        chain.node.fees_fail.store(false, Ordering::SeqCst);
        estimate_rpc(&chain, "ETH", "Simple").unwrap();
        assert_eq!(chain.node.count("eth_feeHistory"), 2);
    });
}

#[test]
fn t57_16_the_reads_outside_the_requests_stay_fresh_after_a_cached_estimate() {
    within_limit(the_reads_outside_the_requests_stay_fresh);
}

fn the_reads_outside_the_requests_stay_fresh() {
    let chain = fee_chain(600);
    trade_fee_rpc(&chain, "ETH");
    estimate_rpc(&chain, "ETH", "Simple").unwrap();
    chain.node.clear();
    // A gas-limit estimation inside an order-posting request fetches its fee fields (CRD ch.56 R6).
    let estimation_fee = chain.eth.fresh_estimation_fee(EstimationFeeSource::Legacy).compat();
    block_on(with_request_fee_scope(&chain.ctx, estimation_fee)).unwrap();
    assert!(chain.node.count("eth_gasPrice") >= 1);
    chain.node.clear();
    // The fee stream (`stream::fee_estimator`) calls `get_eip1559_gas_fee`, which reads the fee history each time.
    block_on(chain.eth.get_eip1559_gas_fee(true)).unwrap();
    assert_eq!(chain.node.count("eth_feeHistory"), 1);
    // So does every other caller of it, also inside a request scope: the fee fields of a gas-limit estimation under an
    // EIP-1559 policy, the signing path and the claim fee raise.
    for use_simple in [true, false] {
        let estimate = chain.eth.get_eip1559_gas_fee(use_simple);
        block_on(with_request_fee_scope(&chain.ctx, estimate)).unwrap();
    }
    assert_eq!(chain.node.count("eth_feeHistory"), 3);
    // A withdraw reads the gas price outside any request scope.
    chain.node.clear();
    withdraw_bytes(&chain, &chain.eth, "1");
    assert!(chain.node.count("eth_gasPrice") >= 1);
    // CRD ch.57, status notes of 2026-12-31 after R57.2.1 and R57.5.3b. This chain sends only legacy transactions (its
    // entry gives no `max_eth_tx_type`): an order-time resolution leaves out the fee history, a swap transaction's asks
    // it. The approve estimate an order-time fee stored is not used by a swap start, which sends its own.
    // On the test clock, which is behind the readings taken so far, the next order-time resolution reads afresh.
    fee_clock(&chain);
    chain.node.clear();
    trade_fee_rpc(&chain, "JST");
    assert_eq!(chain.node.count("eth_gasPrice"), 1);
    assert_eq!(chain.node.count("eth_feeHistory"), 0);
    block_on(chain.eth.get_gas_price().compat()).unwrap();
    assert_eq!(chain.node.count("eth_feeHistory"), 1);
    order_fee(&chain);
    chain.node.clear();
    let start = chain
        .jst
        .get_sender_trade_fee(TradePreimageValue::Exact(units(1)), FeeApproxStage::StartSwap);
    block_on(start).unwrap();
    assert_eq!(chain.node.count("eth_estimateGas"), 1);
}

// ---- ch.57 T18 and T19 (status notes of 2026-12-31 after R57.2.1 and R57.5.3b, a maintainer decision) ----

/// Puts the node's fee-estimate cache on the chain's clock as well.
fn fee_clock(chain: &Chain) {
    let clock = chain.now.clone();
    CoinsContext::from_ctx(&chain.ctx)
        .unwrap()
        .fee_estimate_cache
        .use_test_clock(move || clock.load(Ordering::SeqCst));
}

/// The legacy gas price as a swap transaction resolves it: outside any request scope.
fn swap_gas_price(chain: &Chain) -> U256 { block_on(chain.eth.get_gas_price().compat()).unwrap() }

/// The legacy gas price as an order-posting request of `coin` resolves it.
fn order_gas_price(chain: &Chain, coin: &EthCoin) -> U256 {
    block_on(with_request_fee_scope(&chain.ctx, coin.get_gas_price().compat())).unwrap()
}

#[test]
fn t57_18_a_legacy_only_chain_sends_no_fee_history_at_order_time_and_every_source_elsewhere() {
    within_limit(|| {
        // The names of the cases and their fee-history reads at order time, by position, apart from the coin entries.
        const CASES: [&str; 4] = [
            "max_eth_tx_type 0",
            "max_eth_tx_type absent",
            "max_eth_tx_type 2",
            "max_eth_tx_type 0 with fee_estimate_cache_secs 0",
        ];
        const HISTORY_AT_ORDER_TIME: [usize; 4] = [0, 0, 1, 1];
        let platforms = [
            json!({ "max_eth_tx_type": 0 }),
            // An absent key reads as 0 (chapter 35 D35.7), as for the RBTC and SBCH entries of the coins file.
            json!({}),
            json!({ "max_eth_tx_type": 2 }),
            // A coin with `fee_estimate_cache_secs` 0 reads every source, as GLEEC KDF does.
            json!({ "max_eth_tx_type": 0, "fee_estimate_cache_secs": 0 }),
        ];
        for (position, case) in CASES.into_iter().enumerate() {
            let history_at_order_time = HISTORY_AT_ORDER_TIME[position];
            let chain = chain_with(platforms[position].clone(), json!({}));
            trade_fee_rpc(&chain, "JST");
            assert_eq!(chain.node.count("eth_gasPrice"), 1, "{case}");
            assert_eq!(chain.node.count("eth_feeHistory"), history_at_order_time, "{case}");
            // A swap transaction asks every source.
            chain.node.clear();
            swap_gas_price(&chain);
            assert_eq!(chain.node.count("eth_feeHistory"), 1, "{case}");
            // So do the fee fields of a gas-limit estimation inside an order-posting request (chapter 56 R6).
            chain.node.clear();
            let estimation_fee = chain.eth.fresh_estimation_fee(EstimationFeeSource::Legacy).compat();
            block_on(with_request_fee_scope(&chain.ctx, estimation_fee)).unwrap();
            assert_eq!(chain.node.count("eth_feeHistory"), 1, "{case}");
        }
    });
}

#[test]
fn t57_18_a_fee_history_without_a_base_fee_lets_the_order_time_readings_of_the_chain_skip_it_for_600_seconds() {
    within_limit(|| {
        let chain = chain_with(json!({ "max_eth_tx_type": 2 }), json!({}));
        fee_clock(&chain);
        // A base fee above zero is not recorded: each fresh order-time reading asks the fee history.
        order_gas_price(&chain, &chain.eth);
        chain.advance_secs(20);
        order_gas_price(&chain, &chain.eth);
        assert_eq!(chain.node.count("eth_feeHistory"), 2);
        // A base fee of zero is recorded for the chain.
        *chain.node.base_fee_wei.lock().unwrap() = Some(0);
        chain.advance_secs(60);
        chain.node.clear();
        let observed_at = chain.now.load(Ordering::SeqCst);
        order_gas_price(&chain, &chain.eth);
        assert_eq!(chain.node.count("eth_feeHistory"), 1);
        // From then on the order-time readings of the platform and of its tokens leave it out.
        // The names of the cases, by position, apart from the coins, which hold their keys.
        const CASES: [&str; 3] = ["JST", "ETH", "JST2"];
        let coins = [&chain.jst, &chain.eth, &chain.jst2];
        for (position, case) in CASES.into_iter().enumerate() {
            chain.advance_secs(61);
            chain.node.clear();
            order_gas_price(&chain, coins[position]);
            assert_eq!(chain.node.count("eth_gasPrice"), 1, "{case}");
            assert_eq!(chain.node.count("eth_feeHistory"), 0, "{case}");
        }
        // A swap transaction still asks it, and does not renew the record.
        chain.node.clear();
        swap_gas_price(&chain);
        assert_eq!(chain.node.count("eth_feeHistory"), 1);
        // The record holds for 600 seconds; the next reading asks the fee history again.
        let held = chain.now.load(Ordering::SeqCst) - observed_at;
        chain.advance_secs((600_000 - held) / 1000);
        *chain.node.base_fee_wei.lock().unwrap() = Some(GWEI);
        chain.node.clear();
        order_gas_price(&chain, &chain.eth);
        assert_eq!(chain.node.count("eth_feeHistory"), 1);
        chain.advance_secs(61);
        chain.node.clear();
        order_gas_price(&chain, &chain.eth);
        assert_eq!(chain.node.count("eth_feeHistory"), 1, "a base fee again: no record");
    });
}

#[test]
fn t57_18_an_order_time_reading_of_an_eip1559_chain_keeps_the_nodes_gas_price_suggestion() {
    within_limit(|| {
        // The node suggests 12 gwei over a base fee of 10 gwei; the fee history alone gives 10 gwei raised by 13
        // percent, 11.3 gwei, which is below the suggestion. Leaving out `eth_gasPrice` would lower the price.
        let chain = chain_with(json!({ "max_eth_tx_type": 2 }), json!({}));
        *chain.node.gas_price_wei.lock().unwrap() = Some(12 * GWEI);
        *chain.node.base_fee_wei.lock().unwrap() = Some(10 * GWEI);
        assert_eq!(order_gas_price(&chain, &chain.jst), U256::from(12 * GWEI));
        assert_eq!(chain.node.count("eth_gasPrice"), 1);
        assert_eq!(chain.node.count("eth_feeHistory"), 1);
        // Above the suggestion the fee history wins.
        let chain = chain_with(json!({ "max_eth_tx_type": 2 }), json!({}));
        *chain.node.gas_price_wei.lock().unwrap() = Some(10 * GWEI);
        *chain.node.base_fee_wei.lock().unwrap() = Some(10 * GWEI);
        assert_eq!(order_gas_price(&chain, &chain.jst), U256::from(11_300_000_000u64));
    });
}

/// The order-time sender fee of `JST` and the number of gas estimates it sent.
fn order_fee_estimates(chain: &Chain) -> (TradeFee, usize) {
    chain.node.clear();
    let fee = order_fee(chain);
    (fee, chain.node.count("eth_estimateGas"))
}

/// The swap-start sender fee of `JST` and the number of gas estimates it sent.
fn start_fee_estimates(chain: &Chain) -> (TradeFee, usize) {
    chain.node.clear();
    let value = TradePreimageValue::Exact(units(1));
    let fee = block_on(chain.jst.get_sender_trade_fee(value, FeeApproxStage::StartSwap)).unwrap();
    (fee, chain.node.count("eth_estimateGas"))
}

#[test]
fn t57_19_the_order_time_approve_estimate_is_sent_once_within_the_balance_lifetime_and_again_after_a_broadcast() {
    within_limit(|| {
        // The allowance is 0, so every sender fee of `JST` adds an approve.
        let chain = chain();
        let (first, estimates) = order_fee_estimates(&chain);
        assert_eq!(estimates, 1);
        let (second, estimates) = order_fee_estimates(&chain);
        assert_eq!((estimates, second.amount), (0, first.amount.clone()));
        // A swap start estimates afresh, every time.
        assert_eq!(start_fee_estimates(&chain).1, 1);
        assert_eq!(start_fee_estimates(&chain).1, 1);
        // Another token has an entry of its own.
        chain.node.clear();
        let fee = chain.jst2.get_sender_trade_fee_by_mode(
            TradePreimageValue::Exact(units(1)),
            FeeApproxStage::OrderIssue,
            ReadMode::Cached,
        );
        block_on(with_request_fee_scope(&chain.ctx, fee)).unwrap();
        assert_eq!(chain.node.count("eth_estimateGas"), 1);
        // A broadcast of the platform drops the entry; past the settle time it is estimated once again.
        let bytes = withdraw_bytes(&chain, &chain.eth, "1");
        block_on(chain.eth.send_raw_tx_bytes(&bytes).compat()).unwrap();
        chain.advance_secs(SETTLE_SECS);
        assert_eq!(order_fee_estimates(&chain).1, 1);
        assert_eq!(order_fee_estimates(&chain).1, 0);
        // It lives 600 seconds (CRD ch.57, status note of 2027-01-01 after R57.5.3b), no longer as long as a balance
        // entry.
        chain.advance_secs(599);
        assert_eq!(order_fee_estimates(&chain).1, 0);
        chain.advance_secs(1);
        assert_eq!(order_fee_estimates(&chain).1, 1);
    });
}

#[test]
fn t57_19_with_balance_cache_secs_0_each_order_time_fee_estimates_the_approve() {
    within_limit(|| {
        let chain = chain_with(json!({ "balance_cache_secs": 0 }), json!({}));
        assert_eq!(order_fee_estimates(&chain).1, 1);
        assert_eq!(order_fee_estimates(&chain).1, 1);
    });
}

#[test]
fn t57_19_a_configured_approve_payment_does_not_replace_the_order_time_approve_estimate() {
    within_limit(|| {
        // A maintainer decision: `gas_limit_v2.taker.approve_payment` prices the swap's approve path, not the
        // order-time quote. The order-time approve is estimated once and then taken from the cache.
        let configured = chain_with(
            json!({ "gas_limit_v2": { "taker": { "approve_payment": 51_000 } } }),
            json!({}),
        );
        assert_eq!(order_fee_estimates(&configured).1, 1);
        assert_eq!(order_fee_estimates(&configured).1, 0);
        assert_eq!(start_fee_estimates(&configured).1, 1, "a swap start estimates afresh");
    });
}

/// The requests that two order-time sender fees of `JST`, one right after the other, send on a chain of the BNB
/// shape: blocks of 0.45 s, legacy transactions only, a stable gas price of 0.05 gwei and no base fee; the token has
/// no allowance. Printed by method.
fn bnb_shape_quotes() -> [[usize; 4]; 2] {
    let chain = chain_with(json!({ "avg_blocktime": 0.45, "max_eth_tx_type": 0 }), json!({}));
    *chain.node.gas_price_wei.lock().unwrap() = Some(50_000_000);
    *chain.node.base_fee_wei.lock().unwrap() = Some(0);
    let allowance = allowance_of(JST, chain.swap_contract());
    let quote = || {
        chain.node.clear();
        order_fee(&chain);
        let counts = [
            chain.node.count("eth_gasPrice"),
            chain.node.count("eth_feeHistory"),
            chain.node.count("eth_estimateGas"),
            chain.node.count(&allowance),
        ];
        println!(
            "one order-time quote: eth_gasPrice, eth_feeHistory, eth_estimateGas, allowance eth_call = {counts:?}"
        );
        counts
    };
    [quote(), quote()]
}

/// T57.19 (the requests of one quote): the first order-time sender fee sends one gas-price resolution without a fee
/// history, which prices the fee and the approve estimate (CRD ch.57, status note of 2027-01-01 after R57.5.3b), one
/// estimate and one allowance read; the second one, within the lifetimes, sends nothing.
#[test]
fn t57_19_the_requests_of_an_order_time_quote_on_a_chain_of_the_bnb_shape() {
    within_limit(|| assert_eq!(bnb_shape_quotes(), [[1, 0, 1, 1], [0, 0, 0, 0]]));
}

/// The fee of the taker-fee send of `coin` for 1 unit at order time (`check_balance_for_taker_swap` of `buy` and
/// `sell`), and the `eth_gasPrice`, `eth_feeHistory` and `eth_estimateGas` requests it sent.
fn order_taker_fee(chain: &Chain, coin: &EthCoin) -> (Result<TradeFee, String>, [usize; 3]) {
    chain.node.clear();
    let fee = coin.get_fee_to_send_taker_fee_by_mode(units(1), FeeApproxStage::TradePreimage, ReadMode::Cached);
    let fee = block_on(with_request_fee_scope(&chain.ctx, fee)).map_err(|e| e.to_string());
    let counts = ["eth_gasPrice", "eth_feeHistory", "eth_estimateGas"].map(|method| chain.node.count(method));
    (fee, counts)
}

/// The fee of the taker-fee send of `coin` for 1 unit as the v1 taker start reads it, and its requests as above.
fn start_taker_fee(chain: &Chain, coin: &EthCoin) -> (Result<TradeFee, String>, [usize; 3]) {
    chain.node.clear();
    let fee = block_on(coin.get_fee_to_send_taker_fee(units(1), FeeApproxStage::StartSwap)).map_err(|e| e.to_string());
    let counts = ["eth_gasPrice", "eth_feeHistory", "eth_estimateGas"].map(|method| chain.node.count(method));
    (fee, counts)
}

/// A chain of the BNB shape (see [`bnb_shape_quotes`]) with `eth_extra` and `jst_extra` in the entries.
fn bnb_shape_chain(eth_extra: Json, jst_extra: Json) -> Chain {
    let mut platform = json!({ "avg_blocktime": 0.45, "max_eth_tx_type": 0 });
    for (key, value) in eth_extra.as_object().unwrap() {
        platform[key] = value.clone();
    }
    let chain = chain_with(platform, jst_extra);
    *chain.node.gas_price_wei.lock().unwrap() = Some(50_000_000);
    *chain.node.base_fee_wei.lock().unwrap() = Some(0);
    chain
}

/// T57.19 (the taker-fee send): a configured send limit is the order-time gas and sends no estimate; without one the
/// estimate is sent once within the balance lifetime, priced without a fee history; the v1 taker start estimates each
/// time with every fee source.
#[test]
fn t57_19_the_order_time_taker_fee_send_takes_the_configured_limit_or_one_estimate_and_a_swap_estimates_each_time() {
    within_limit(|| {
        // A token and a platform coin with their send limit set: only the gas price of the fee is read.
        let configured = bnb_shape_chain(
            json!({ "gas_limit": { "eth_send_coins": 30_000 } }),
            json!({ "gas_limit": { "eth_send_erc20": 70_000 } }),
        );
        // The quote itself is made at the coin's send limit (R57.4.2), which the activation parses from the same
        // entry; the coins of this fixture are built without it.
        let (fee, counts) = order_taker_fee(&configured, &configured.jst);
        assert_eq!(counts, [1, 0, 0]);
        fee.unwrap();
        // The gas price of the chain is shared within its lifetime.
        let (fee, counts) = order_taker_fee(&configured, &configured.eth);
        assert_eq!(counts, [0, 0, 0]);
        fee.unwrap();
        // A token without a limit of its own takes no platform's `eth_send_erc20`: the platform's block sets none. Its
        // estimate is priced by the young shared gas price (CRD ch.57, status note of 2027-01-01 after R57.5.3b).
        assert_eq!(order_taker_fee(&configured, &configured.jst2).1, [0, 0, 1]);
        // The v1 taker start estimates each time, with every fee source for the fee and for the estimate (chapter 56
        // R6).
        assert_eq!(start_taker_fee(&configured, &configured.jst).1, [2, 2, 1]);
        assert_eq!(start_taker_fee(&configured, &configured.jst).1, [2, 2, 1]);

        // Without a limit: one estimate, priced by the shared order-time resolution, then none within the lifetime.
        let chain = bnb_shape_chain(json!({}), json!({}));
        let (first, counts) = order_taker_fee(&chain, &chain.jst);
        assert_eq!(counts, [1, 0, 1]);
        let (second, counts) = order_taker_fee(&chain, &chain.jst);
        assert_eq!(counts, [0, 0, 0]);
        assert_eq!(second.unwrap().amount, first.unwrap().amount);
        // The platform coin's send has an entry of its own.
        assert_eq!(order_taker_fee(&chain, &chain.eth).1[2], 1);
        assert_eq!(order_taker_fee(&chain, &chain.eth).1[2], 0);
        // A broadcast of the platform drops the entries; past the settle time the estimate is sent once again.
        let bytes = withdraw_bytes(&chain, &chain.eth, "1");
        block_on(chain.eth.send_raw_tx_bytes(&bytes).compat()).unwrap();
        chain.advance_secs(SETTLE_SECS);
        assert_eq!(order_taker_fee(&chain, &chain.jst).1[2], 1);
        // It lives 600 seconds (CRD ch.57, status note of 2027-01-01 after R57.5.3b).
        chain.advance_secs(599);
        assert_eq!(order_taker_fee(&chain, &chain.jst).1[2], 0);
        chain.advance_secs(1);
        assert_eq!(order_taker_fee(&chain, &chain.jst).1[2], 1);
        // With the cache off each order-time fee sends the estimate, also with a limit set.
        let off = bnb_shape_chain(
            json!({ "balance_cache_secs": 0 }),
            json!({ "gas_limit": { "eth_send_erc20": 70_000 } }),
        );
        assert_eq!(order_taker_fee(&off, &off.jst).1[2], 1);
        assert_eq!(order_taker_fee(&off, &off.jst).1[2], 1);
    });
}

/// T57.19 (the taker-fee send, a failed estimate): an order-time estimate that fails is explained by the balances as
/// before and stores nothing; a fee that cannot be fetched is not explained by them.
#[test]
fn t57_19_a_failed_order_time_taker_fee_estimate_is_explained_by_the_balances_and_stores_nothing() {
    within_limit(|| {
        let chain = bnb_shape_chain(json!({}), json!({}));
        chain.node.set_token(JST, 0);
        chain.node.estimate_fails.store(true, Ordering::SeqCst);
        let (fee, counts) = order_taker_fee(&chain, &chain.jst);
        let error = fee.unwrap_err();
        assert!(
            error.contains("available 0"),
            "a failed estimate is explained by the balances"
        );
        assert_eq!(counts[2], 1);
        let (fee, counts) = order_taker_fee(&chain, &chain.jst);
        assert!(fee.is_err());
        assert_eq!(counts[2], 1, "a failed estimate is not stored");
        // The estimate takes the quote's shared gas price (CRD ch.57, status note of 2027-01-01 after R57.5.3b), so a
        // fee that cannot be fetched needs that reading gone: it is dropped, and no gas price can be fetched. That
        // fails the fee as it is, without the balances explaining it.
        chain.node.estimate_fails.store(false, Ordering::SeqCst);
        chain.node.fees_fail.store(true, Ordering::SeqCst);
        CoinsContext::from_ctx(&chain.ctx)
            .unwrap()
            .fee_estimate_cache
            .discard(FeeReadKind::EvmGasPrice, &chain.jst.gas_price_chain());
        let (fee, counts) = order_taker_fee(&chain, &chain.jst);
        let error = fee.unwrap_err();
        assert!(
            !error.contains("available"),
            "a fee that cannot be fetched is not explained by the balances"
        );
        assert_eq!(counts, [1, 0, 0]);
    });
}

/// The requests of two order-time fees of the taker-fee send of `JST` on a chain of the BNB shape, printed by method.
fn bnb_shape_taker_fees() -> [[usize; 3]; 2] {
    let chain = bnb_shape_chain(json!({}), json!({}));
    let quote = || {
        let (_, counts) = order_taker_fee(&chain, &chain.jst);
        println!("one order-time taker-fee send fee: eth_gasPrice, eth_feeHistory, eth_estimateGas = {counts:?}");
        counts
    };
    [quote(), quote()]
}

/// T57.19 (the requests of one taker-fee send fee): the first sends one gas-price resolution without a fee history,
/// which prices the fee and the estimate (CRD ch.57, status note of 2027-01-01 after R57.5.3b), and one estimate; the
/// second, within the lifetimes, sends nothing.
#[test]
fn t57_19_the_requests_of_an_order_time_taker_fee_on_a_chain_of_the_bnb_shape() {
    within_limit(|| assert_eq!(bnb_shape_taker_fees(), [[1, 0, 1], [0, 0, 0]]));
}

/// T57.20 (CRD ch.57, status note of 2027-01-01 after R57.5.3b; maintainer decision of 2027-01-01): the order-time
/// `approve` estimate and the order-time taker-fee send estimate live 600 seconds, not as long as a balance entry.
#[test]
fn t57_20_the_order_time_estimates_live_600_seconds() {
    within_limit(|| {
        // The allowance is 0, so every sender fee of `JST` adds an approve; `JST` sets no send limit.
        let chain = bnb_shape_chain(json!({}), json!({}));
        assert_eq!(order_fee_estimates(&chain).1, 1, "the approve is estimated");
        assert_eq!(order_taker_fee(&chain, &chain.jst).1[2], 1, "the send is estimated");
        // Past the balance lifetime of 60 seconds both are still young.
        chain.advance_secs(61);
        assert_eq!(order_fee_estimates(&chain).1, 0, "the approve is reused after 61 s");
        assert_eq!(
            order_taker_fee(&chain, &chain.jst).1[2],
            0,
            "the send is reused after 61 s"
        );
        chain.advance_secs(599 - 61);
        assert_eq!(order_fee_estimates(&chain).1, 0, "the approve is reused at 599 s");
        assert_eq!(
            order_taker_fee(&chain, &chain.jst).1[2],
            0,
            "the send is reused at 599 s"
        );
        chain.advance_secs(1);
        assert_eq!(
            order_fee_estimates(&chain).1,
            1,
            "the approve is estimated again at 600 s"
        );
        assert_eq!(
            order_taker_fee(&chain, &chain.jst).1[2],
            1,
            "the send is estimated again at 600 s"
        );
    });
}

/// T57.20 (the settle time): within the settle time after an own broadcast of the platform, each order-time fee
/// estimates and stores nothing.
#[test]
fn t57_20_within_the_settle_time_after_an_own_broadcast_the_estimates_are_not_stored() {
    within_limit(|| {
        let chain = bnb_shape_chain(json!({}), json!({}));
        assert_eq!(order_fee_estimates(&chain).1, 1, "the approve is estimated");
        assert_eq!(order_taker_fee(&chain, &chain.jst).1[2], 1, "the send is estimated");
        let bytes = withdraw_bytes(&chain, &chain.eth, "1");
        block_on(chain.eth.send_raw_tx_bytes(&bytes).compat()).unwrap();
        chain.advance_secs(1);
        for _ in 0..2 {
            assert_eq!(
                order_fee_estimates(&chain).1,
                1,
                "the approve is estimated within the settle time"
            );
            assert_eq!(
                order_taker_fee(&chain, &chain.jst).1[2],
                1,
                "the send is estimated within the settle time"
            );
        }
    });
}

/// T57.20 (the drop): an own broadcast of the platform drops both estimates; past the settle time each is estimated
/// once and then reused.
#[test]
fn t57_20_an_own_broadcast_drops_the_order_time_estimates() {
    within_limit(|| {
        let chain = bnb_shape_chain(json!({}), json!({}));
        assert_eq!(order_fee_estimates(&chain).1, 1, "the approve is estimated");
        assert_eq!(order_taker_fee(&chain, &chain.jst).1[2], 1, "the send is estimated");
        let bytes = withdraw_bytes(&chain, &chain.eth, "1");
        block_on(chain.eth.send_raw_tx_bytes(&bytes).compat()).unwrap();
        chain.advance_secs(SETTLE_SECS);
        assert_eq!(
            order_fee_estimates(&chain).1,
            1,
            "the approve is estimated after the drop"
        );
        assert_eq!(
            order_taker_fee(&chain, &chain.jst).1[2],
            1,
            "the send is estimated after the drop"
        );
        assert_eq!(order_fee_estimates(&chain).1, 0, "the approve is stored again");
        assert_eq!(order_taker_fee(&chain, &chain.jst).1[2], 0, "the send is stored again");
    });
}

/// T56.7 (CRD ch.56, status note of 2027-01-01 after R6; maintainer decision of 2027-01-01): an order-time estimate
/// is priced with the shared gas price of the chain and sends no `eth_gasPrice` of its own while that reading is
/// young.
#[test]
fn t56_7_an_order_time_estimate_takes_the_shared_gas_price() {
    within_limit(|| {
        let chain = bnb_shape_chain(json!({}), json!({}));
        // The first quote of the send resolves the shared reading once: it prices the quote and the estimate.
        assert_eq!(order_taker_fee(&chain, &chain.jst).1, [1, 0, 1]);
        // Another token's send, in a later request, estimates with the young shared reading and no price of its own.
        assert_eq!(order_taker_fee(&chain, &chain.jst2).1, [0, 0, 1]);
        // The approve of an order-time sender fee likewise sends no `eth_gasPrice` of its own.
        chain.node.clear();
        order_fee(&chain);
        assert_eq!(chain.node.count("eth_estimateGas"), 1, "the approve is estimated");
        assert_eq!(
            chain.node.count("eth_gasPrice"),
            0,
            "the approve takes the shared price"
        );
        assert_eq!(
            chain.node.count("eth_feeHistory"),
            0,
            "the approve reads no fee history"
        );
    });
}

/// T56.7 (the taker start): with a young order-time send estimate and a young shared reading, the v1 taker start
/// still estimates its taker-fee send, priced by a fee fetched for it from every source.
#[test]
fn t56_7_a_taker_start_still_estimates_its_send_with_a_gas_price_fetched_for_it() {
    within_limit(|| {
        let chain = bnb_shape_chain(json!({}), json!({}));
        assert_eq!(order_taker_fee(&chain, &chain.jst).1[2], 1);
        for _ in 0..2 {
            assert_eq!(
                start_taker_fee(&chain, &chain.jst).1,
                [2, 2, 1],
                "the taker start reads fresh"
            );
        }
    });
}

/// T56.7 (the sender fee of a swap start): with a young order-time approve estimate, the sender fee of a swap start
/// still estimates the approve, priced by a gas price fetched for it.
#[test]
fn t56_7_a_swap_start_still_estimates_its_approve_with_a_gas_price_fetched_for_it() {
    within_limit(|| {
        let chain = bnb_shape_chain(json!({}), json!({}));
        assert_eq!(order_fee_estimates(&chain).1, 1);
        for _ in 0..2 {
            let (_, estimates) = start_fee_estimates(&chain);
            assert_eq!(estimates, 1, "the sender fee of a swap start estimates the approve");
            assert!(
                chain.node.count("eth_gasPrice") >= 1,
                "the approve of a swap start fetches its gas price"
            );
        }
    });
}
