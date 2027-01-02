//! The cached balance and allowance reads on the order-matching side (CRD ch.35, status note of 2026-12-27 after
//! T35.69): the parts of rows T35.70 and T35.73 to T35.75 that the swap checks, `buy`, `sell` and `my_balance` hold.
//! The parts the coin layer holds are tested in the coins crate.
//!
//! A loopback JSON-RPC node plays one chain for a platform coin `ETH` and two tokens `JST` and `JST2`. Every request
//! it gets is recorded under a label, so a test counts the requests of one entry. The fixture is shared with the test
//! of the order loop's re-check (CRD ch.57, status note of 2026-12-27 after R57.2.7, row T17).

use super::{check_balance_for_maker_swap, check_balance_for_taker_swap};
use crate::mm2::lp_ordermatch::{buy_core, sell_core, TakerOrderReq};
use crate::mm2::rpc::lp_commands_legacy::{my_balance, my_balance_core, MyBalanceRequest};
use coins::eth::{checksum_address, eth_coin_from_conf_and_request};
use coins::request_fee_scope::with_request_fee_scope;
use coins::{CoinProtocol, CoinsContext, FeeApproxStage, MmCoinEnum, ReadMode};
use common::block_on;
use common::mm_number::{BigDecimal, MmNumber};
use common::request_caller::{with_caller, RequestCaller};
use mm2_core::mm_ctx::{MmArc, MmCtxBuilder};
use serde_json::{self as json, json, Value as Json};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) const JST: &str = "0x2b294f029fde858b2c62184e8390591755521d8e";
pub(crate) const JST2: &str = "0x0000000000000000000000000000000000000a11";
/// A third token of the chain, whose coins-file entry the tests of the platform watch add (CRD ch.35, status note of
/// 2027-01-01 after T35.78).
pub(crate) const JST3: &str = "0x0000000000000000000000000000000000000a12";
/// The address Multicall3 is deployed at on most chains, in lower case.
pub(crate) const MULTICALL3: &str = "0xca11bde05977b3631167028862be2a173976ca11";
const SWAP_CONTRACT: &str = "0x24abe4c71fc658c91313b6552cd40cd808b3ea80";
const KEY: [u8; 32] = [1u8; 32];
/// One unit of an 18-decimal coin, in its smallest units.
pub(crate) const UNIT: u128 = 1_000_000_000_000_000_000;

/// The label of a read of the own platform coin balance.
pub(crate) const ETH_BALANCE: &str = "eth_getBalance";

/// The label of a grouped read through Multicall3 (CRD ch.35, status note of 2027-01-01 after T35.78).
pub(crate) const AGGREGATE3: &str = "aggregate3";

pub(crate) fn balance_of(token: &str) -> String { format!("balanceOf {}", token.to_lowercase()) }

pub(crate) fn allowance_of(token: &str) -> String { format!("allowance {} {}", token.to_lowercase(), SWAP_CONTRACT) }

/// What the loopback node answers, and every request it got.
#[derive(Default)]
pub(crate) struct NodeState {
    /// The platform coin balance of the own address, in wei.
    pub(crate) eth_wei: Mutex<u128>,
    /// The token balances of the own address, by lower-case contract.
    pub(crate) tokens: Mutex<HashMap<String, u128>>,
    /// The allowances for the swap contract, by lower-case contract.
    pub(crate) allowances: Mutex<HashMap<String, u128>>,
    /// The base fee that the fee history answers, in wei; 1 gwei when unset.
    pub(crate) base_fee_wei: Mutex<Option<u128>>,
    /// When not empty, the base fees that the fee history answers one after the other in turn, in wei, in place of
    /// `base_fee_wei`: a base fee that moves with every block.
    pub(crate) base_fees_wei: Mutex<Vec<u128>>,
    /// The `eth_gasPrice` answer in wei; 1 gwei when unset.
    pub(crate) gas_price_wei: Mutex<Option<u128>>,
    /// The fee history's reward answers in wei, one after the other in turn; 1 gwei when empty.
    pub(crate) rewards_wei: Mutex<Vec<u128>>,
    /// The `eth_gasPrice` answers wander around 1 gwei by 1 percent: 1.01, 0.99 and 1 gwei in turn.
    pub(crate) gas_price_wanders: AtomicBool,
    gas_price_answers: AtomicU64,
    fee_history_answers: AtomicU64,
    /// The lower-case address at which the node has Multicall3 code (CRD ch.35, status note of 2027-01-01 after
    /// T35.78); no code anywhere when unset.
    pub(crate) multicall_code_at: Mutex<Option<String>>,
    /// The inner call of this label fails inside an `aggregate3` call.
    pub(crate) inner_fails: Mutex<Option<String>>,
    seen: Mutex<Vec<String>>,
}

impl NodeState {
    fn label(request: &Json) -> String {
        let method = request["method"].as_str().unwrap_or_default().to_owned();
        if method != "eth_call" {
            return method;
        }
        let params = &request["params"][0];
        let to = params["to"].as_str().unwrap_or_default().to_lowercase();
        let data = params["data"]
            .as_str()
            .or_else(|| params["input"].as_str())
            .unwrap_or_default()
            .trim_start_matches("0x")
            .to_lowercase();
        NodeState::read_label(&to, &data)
    }

    /// The label of an `eth_call` of `data` (hex, lower case, without `0x`) to `to`.
    fn read_label(to: &str, data: &str) -> String {
        match data.get(..8) {
            Some("70a08231") => format!("balanceOf {to}"),
            Some("dd62ed3e") => format!("allowance {to} 0x{}", &data[data.len() - 40..]),
            Some("4d2301cc") => ETH_BALANCE.to_owned(),
            Some("82ad56cb") => AGGREGATE3.to_owned(),
            _ => format!("eth_call {to}"),
        }
    }

    /// The amount a read of `label` answers, when it is a balance or an allowance read.
    fn amount_of(&self, label: &str) -> Option<u128> {
        if label == ETH_BALANCE {
            return Some(*self.eth_wei.lock().unwrap());
        }
        if let Some(token) = label.strip_prefix("balanceOf ") {
            return Some(*self.tokens.lock().unwrap().get(token).unwrap_or(&0));
        }
        let rest = label.strip_prefix("allowance ")?;
        let token = rest.split(' ').next()?;
        Some(*self.allowances.lock().unwrap().get(token).unwrap_or(&0))
    }

    /// The answer of an `aggregate3` call: each inner call as the single read of the same entry answers it.
    fn aggregate3(&self, request: &Json) -> String {
        let params = &request["params"][0];
        let data = params["data"]
            .as_str()
            .or_else(|| params["input"].as_str())
            .unwrap_or_default();
        let data = hex::decode(data.trim_start_matches("0x")).unwrap_or_default();
        let failing = self.inner_fails.lock().unwrap().clone();
        let inner = |target: ethereum_types::Address, call: &[u8]| {
            let label = NodeState::read_label(&format!("{target:#x}"), &hex::encode(call));
            if failing.as_deref() == Some(label.as_str()) {
                return None;
            }
            let mut word = [0u8; 32];
            ethereum_types::U256::from(self.amount_of(&label)?).to_big_endian(&mut word);
            Some(word.to_vec())
        };
        match coins::eth::answer_aggregate3_for_test(&data, inner) {
            Some(answer) => format!(r#""0x{}""#, hex::encode(answer)),
            None => r#""0x""#.to_owned(),
        }
    }

    /// The `result` text of `request`.
    fn result(&self, request: &Json) -> String {
        let label = NodeState::label(request);
        self.seen.lock().unwrap().push(label.clone());
        let word = |value: u128| format!(r#""0x{value:064x}""#);
        if label == ETH_BALANCE {
            return format!(r#""{:#x}""#, *self.eth_wei.lock().unwrap());
        }
        if let Some(token) = label.strip_prefix("balanceOf ") {
            return word(*self.tokens.lock().unwrap().get(token).unwrap_or(&0));
        }
        if let Some(rest) = label.strip_prefix("allowance ") {
            let token = rest.split(' ').next().unwrap();
            return word(*self.allowances.lock().unwrap().get(token).unwrap_or(&0));
        }
        match label.as_str() {
            AGGREGATE3 => self.aggregate3(request),
            "eth_getCode" => {
                let at = request["params"][0].as_str().unwrap_or_default().to_lowercase();
                let present = self.multicall_code_at.lock().unwrap().as_deref() == Some(at.as_str());
                if present { r#""0x6080604052""# } else { r#""0x""# }.to_owned()
            },
            "eth_gasPrice" if self.gas_price_wanders.load(Ordering::SeqCst) => {
                let answers = self.gas_price_answers.fetch_add(1, Ordering::SeqCst);
                let wei: u128 = [1_010_000_000, 990_000_000, 1_000_000_000][(answers % 3) as usize];
                format!(r#""{wei:#x}""#)
            },
            "eth_gasPrice" => format!(
                r#""{:#x}""#,
                self.gas_price_wei.lock().unwrap().unwrap_or(1_000_000_000)
            ),
            "eth_maxPriorityFeePerGas" => r#""0x3b9aca00""#.to_owned(),
            "eth_feeHistory" => {
                let answers = self.fee_history_answers.fetch_add(1, Ordering::SeqCst) as usize;
                let base = {
                    let base_fees = self.base_fees_wei.lock().unwrap();
                    match base_fees.get(answers % base_fees.len().max(1)) {
                        Some(base) => *base,
                        None => self.base_fee_wei.lock().unwrap().unwrap_or(1_000_000_000),
                    }
                };
                let reward = {
                    let rewards = self.rewards_wei.lock().unwrap();
                    rewards
                        .get(answers % rewards.len().max(1))
                        .copied()
                        .unwrap_or(1_000_000_000)
                };
                format!(
                    r#"{{"oldestBlock":"0x1","baseFeePerGas":["{base:#x}","{base:#x}"],"gasUsedRatio":[0.5],"reward":[["{reward:#x}"]]}}"#
                )
            },
            "eth_estimateGas" => r#""0x5208""#.to_owned(),
            "eth_getTransactionCount" => r#""0x7""#.to_owned(),
            "eth_blockNumber" => r#""0x64""#.to_owned(),
            "eth_decimals" => word(18),
            other if other.starts_with("eth_call") => word(18),
            // What the build of a coin asks (the client version) and anything else: a string, as other stub nodes of
            // this crate answer.
            _ => r#""stub""#.to_owned(),
        }
    }

    fn answer(&self, body: &[u8]) -> String {
        let reply = |request: &Json| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{}}}"#,
                request["id"],
                self.result(request)
            )
        };
        match json::from_slice::<Json>(body).unwrap_or(Json::Null) {
            Json::Array(requests) => format!("[{}]", requests.iter().map(reply).collect::<Vec<_>>().join(",")),
            request => reply(&request),
        }
    }

    /// How many requests of `label` came since the last [`NodeState::clear`].
    pub(crate) fn count(&self, label: &str) -> usize {
        self.seen.lock().unwrap().iter().filter(|seen| *seen == label).count()
    }

    pub(crate) fn clear(&self) { self.seen.lock().unwrap().clear(); }

    pub(crate) fn set_eth(&self, units: u128) { *self.eth_wei.lock().unwrap() = units * UNIT; }

    pub(crate) fn set_token(&self, token: &str, units: u128) {
        self.tokens.lock().unwrap().insert(token.to_lowercase(), units * UNIT);
    }

    pub(crate) fn set_allowance(&self, token: &str, units: u128) {
        self.allowances
            .lock()
            .unwrap()
            .insert(token.to_lowercase(), units * UNIT);
    }
}

fn serve(state: &NodeState, mut stream: TcpStream) {
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let body_start = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
        }
        let Some(head_end) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&raw[..head_end]).to_lowercase();
        let content_length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if raw.len() >= head_end + 4 + content_length {
            break head_end + 4;
        }
    };
    let reply = state.answer(&raw[body_start..]);
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    );
    stream.write_all(response.as_bytes()).ok();
    stream.flush().ok();
}

/// The loopback node; its thread stops when the value is dropped.
pub(crate) struct EvmNode {
    pub(crate) url: String,
    pub(crate) state: Arc<NodeState>,
    stop: Arc<AtomicBool>,
}

impl Drop for EvmNode {
    fn drop(&mut self) { self.stop.store(true, Ordering::SeqCst); }
}

impl EvmNode {
    pub(crate) fn start() -> EvmNode {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the stub node");
        let port = listener.local_addr().expect("local address").port();
        listener.set_nonblocking(true).expect("non-blocking listener");
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(NodeState::default());
        let (stop_thread, thread_state) = (stop.clone(), state.clone());
        std::thread::spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        let state = thread_state.clone();
                        std::thread::spawn(move || serve(&state, stream));
                    },
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    },
                    Err(_) => break,
                }
            }
        });
        EvmNode {
            url: format!("http://127.0.0.1:{port}"),
            state,
            stop,
        }
    }
}

/// The coins-file entries of the chain; `eth_extra` and `jst_extra` are added to the entries of `ETH` and `JST`.
pub(crate) fn evm_coins_conf(eth_extra: Json, jst_extra: Json) -> Json {
    let with = |mut entry: Json, extra: &Json| {
        if let Some(members) = extra.as_object() {
            entry.as_object_mut().unwrap().extend(members.clone());
        }
        entry
    };
    json!([
        with(
            json!({"coin": "ETH", "mm2": 1, "protocol": {"type": "ETH"}}),
            &eth_extra
        ),
        with(
            json!({"coin": "JST", "mm2": 1, "decimals": 18, "protocol": {"type": "ERC20",
                "protocol_data": {"platform": "ETH", "contract_address": checksum_address(JST)}}}),
            &jst_extra
        ),
        json!({"coin": "JST2", "mm2": 1, "decimals": 18, "protocol": {"type": "ERC20",
            "protocol_data": {"platform": "ETH", "contract_address": JST2}}}),
    ])
}

/// The three coins of the chain, built over `node` and registered on `ctx`, whose coins file must hold
/// [`evm_coins_conf`]. The node answers the balances 5 ETH, 7 JST and 9 JST2 and an allowance of 1000 for each token.
pub(crate) fn register_evm_coins(ctx: &MmArc, node: &EvmNode) -> [MmCoinEnum; 3] {
    let build = |ticker: &str| {
        let conf = coins::coin_conf(ctx, ticker);
        let protocol = CoinProtocol::from_conf_json(conf["protocol"].clone()).unwrap();
        let request = json!({
            "urls": [node.url],
            "swap_contract_address": checksum_address(SWAP_CONTRACT),
            // The one node is the trusted node of the swap evidence, so that orders of the coins can be placed.
            "swap_evidence_node": node.url,
        });
        let coin = block_on(eth_coin_from_conf_and_request(
            ctx, ticker, &conf, &request, &KEY, protocol,
        ))
        .unwrap_or_else(|e| panic!("cannot build {ticker}: {e}"));
        MmCoinEnum::EthCoin(coin)
    };
    let coins = [build("ETH"), build("JST"), build("JST2")];
    let coins_ctx = CoinsContext::from_ctx(ctx).unwrap();
    let [eth, jst, jst2] = coins.clone();
    block_on(coins_ctx.add_coin(eth)).unwrap();
    block_on(coins_ctx.add_token("ETH", jst)).unwrap();
    block_on(coins_ctx.add_token("ETH", jst2)).unwrap();
    node.state.set_eth(5);
    node.state.set_token(JST, 7);
    node.state.set_token(JST2, 9);
    node.state.set_allowance(JST, 1000);
    node.state.set_allowance(JST2, 1000);
    node.state.clear();
    coins
}

/// The coin `ticker` of the chain, built over `node` as the legacy `enable` builds it, with the coins file of `ctx`.
pub(crate) fn build_evm_coin(ctx: &MmArc, node: &EvmNode, ticker: &str) -> MmCoinEnum {
    let conf = coins::coin_conf(ctx, ticker);
    let protocol = CoinProtocol::from_conf_json(conf["protocol"].clone()).unwrap();
    let request = json!({
        "urls": [node.url],
        "swap_contract_address": checksum_address(SWAP_CONTRACT),
        // The one node is the trusted node of the swap evidence, so that orders of the coins can be placed.
        "swap_evidence_node": node.url,
    });
    let coin = block_on(eth_coin_from_conf_and_request(
        ctx, ticker, &conf, &request, &KEY, protocol,
    ))
    .expect("the coin of the chain builds");
    MmCoinEnum::EthCoin(coin)
}

struct Chain {
    ctx: MmArc,
    eth: MmCoinEnum,
    jst: MmCoinEnum,
    jst2: MmCoinEnum,
    node: EvmNode,
}

fn chain() -> Chain { chain_of(json!({}), json!({})) }

/// [`chain`] with the members `eth_extra` and `jst_extra` in the entries of `ETH` and `JST`.
fn chain_of(eth_extra: Json, jst_extra: Json) -> Chain {
    let node = EvmNode::start();
    let conf = json!({
        "netid": mm2_net_config::SUPPORTED_NETIDS[0],
        "coins": evm_coins_conf(eth_extra, jst_extra),
    });
    let ctx = MmCtxBuilder::new().with_conf(conf).into_mm_arc();
    let [eth, jst, jst2] = register_evm_coins(&ctx, &node);
    Chain {
        ctx,
        eth,
        jst,
        jst2,
        node,
    }
}

fn one() -> MmNumber { MmNumber::from(1) }

fn units(amount: u32) -> BigDecimal { BigDecimal::from(amount) }

impl Chain {
    fn state(&self) -> &NodeState { &self.node.state }

    /// The check of a maker order of 1 `my_coin` for `other_coin`.
    fn maker_check(
        &self,
        my_coin: &MmCoinEnum,
        other_coin: &MmCoinEnum,
        stage: FeeApproxStage,
        mode: ReadMode,
    ) -> bool {
        let check = check_balance_for_maker_swap(&self.ctx, my_coin, other_coin, one(), None, None, stage, mode);
        match block_on(check) {
            Ok(_) => true,
            Err(e) if e.get_inner().not_sufficient_balance() => false,
            Err(e) => panic!("the check failed otherwise: {e}"),
        }
    }

    /// The check of a taker order of 1 `my_coin` for `other_coin`.
    fn taker_check(
        &self,
        my_coin: &MmCoinEnum,
        other_coin: &MmCoinEnum,
        stage: FeeApproxStage,
        mode: ReadMode,
    ) -> bool {
        let check = check_balance_for_taker_swap(&self.ctx, my_coin, other_coin, one(), None, None, stage, mode);
        match block_on(check) {
            Ok(()) => true,
            Err(e) if e.get_inner().not_sufficient_balance() => false,
            Err(e) => panic!("the check failed otherwise: {e}"),
        }
    }

    /// Fills the entries of the platform with the node's amounts through the order-time checks, then sets every
    /// balance on the node to 0: every entry holds a wrong amount.
    fn wrong_entries(&self) {
        for (my_coin, other_coin) in [(&self.eth, &self.jst), (&self.jst, &self.eth)] {
            assert!(self.maker_check(my_coin, other_coin, FeeApproxStage::OrderIssue, ReadMode::Cached));
            assert!(self.taker_check(my_coin, other_coin, FeeApproxStage::OrderIssue, ReadMode::Cached));
        }
        self.state().set_eth(0);
        self.state().set_token(JST, 0);
        self.state().set_allowance(JST, 0);
        self.state().clear();
    }

    fn my_balance(&self, ticker: &str, fresh: bool) -> BigDecimal {
        let request = MyBalanceRequest {
            coin: ticker.to_owned(),
            fresh,
        };
        block_on(my_balance_core(self.ctx.clone(), request)).unwrap().balance
    }
}

// ---- T35.74 -------------------------------------------------------------------------------------------------------

/// The checks of the v1 swap starts read fresh. The v1 maker start (`maker_swap.rs`, `MakerSwap::start`, the call of
/// `check_balance_for_maker_swap`) and the v1 taker start (`taker_swap.rs`, `TakerSwap::start`, the call of
/// `check_balance_for_taker_swap`) pass the start stage and the fresh mode; the checks read fresh with the start stage
/// even when the cached mode is passed. The same checks of an order read the cached amounts.
#[test]
fn t35_74_the_balance_checks_of_the_v1_swap_starts_send_their_requests_and_use_the_answers() {
    let chain = chain();
    chain.wrong_entries();
    for mode in [ReadMode::Fresh, ReadMode::Cached] {
        // The maker of ETH: the ETH balance; the maker of JST: the JST balance, the ETH balance for the fee and the
        // allowance for the fee of the payment.
        assert!(!chain.maker_check(&chain.eth, &chain.jst, FeeApproxStage::StartSwap, mode));
        assert_eq!(chain.state().count(ETH_BALANCE), 1, "{mode:?}");
        chain.state().clear();
        assert!(!chain.maker_check(&chain.jst, &chain.eth, FeeApproxStage::StartSwap, mode));
        assert_eq!(chain.state().count(&balance_of(JST)), 1, "{mode:?}");
        assert_eq!(chain.state().count(&allowance_of(JST)), 1, "{mode:?}");
        chain.state().clear();
        assert!(!chain.taker_check(&chain.eth, &chain.jst, FeeApproxStage::StartSwap, mode));
        assert!(chain.state().count(ETH_BALANCE) >= 1, "{mode:?}");
        chain.state().clear();
        assert!(!chain.taker_check(&chain.jst, &chain.eth, FeeApproxStage::StartSwap, mode));
        assert!(chain.state().count(&balance_of(JST)) >= 1, "{mode:?}");
        chain.state().clear();
    }
    // An order's check still reads the wrong cached amounts, and sends nothing.
    assert!(chain.maker_check(&chain.eth, &chain.jst, FeeApproxStage::OrderIssue, ReadMode::Cached));
    assert!(chain.maker_check(&chain.jst, &chain.eth, FeeApproxStage::OrderIssue, ReadMode::Cached));
    assert_eq!(chain.state().count(ETH_BALANCE), 0);
    assert_eq!(chain.state().count(&balance_of(JST)), 0);
}

/// T35.88 (CRD ch.35, status note of 2027-01-01 after T35.78, the hard rule): with a Multicall3 address and code at
/// it, the checks of the v1 swap starts, `buy` and `sell` send their single reads as before and use their answers: no
/// grouped call and no code check. The order-time checks that filled the entries did group.
#[test]
fn t35_88_with_multicall3_the_swap_starts_and_buy_and_sell_send_single_reads() {
    let chain = chain_of(json!({ "multicall3_address": MULTICALL3 }), json!({}));
    *chain.state().multicall_code_at.lock().unwrap() = Some(MULTICALL3.to_owned());
    chain.state().clear();
    assert!(chain.maker_check(&chain.jst, &chain.eth, FeeApproxStage::OrderIssue, ReadMode::Cached));
    assert_eq!(chain.state().count(AGGREGATE3), 1, "the order-time check grouped");
    chain.wrong_entries();
    for mode in [ReadMode::Fresh, ReadMode::Cached] {
        assert!(!chain.maker_check(&chain.eth, &chain.jst, FeeApproxStage::StartSwap, mode));
        assert!(!chain.maker_check(&chain.jst, &chain.eth, FeeApproxStage::StartSwap, mode));
        assert!(!chain.taker_check(&chain.eth, &chain.jst, FeeApproxStage::StartSwap, mode));
        assert!(!chain.taker_check(&chain.jst, &chain.eth, FeeApproxStage::StartSwap, mode));
    }
    assert!(chain.state().count(ETH_BALANCE) >= 1);
    assert!(chain.state().count(&balance_of(JST)) >= 1);
    assert!(chain.state().count(&allowance_of(JST)) >= 1);
    assert!(block_on(buy_core(chain.ctx.clone(), taker_request("JST", "ETH"))).is_err());
    assert!(block_on(sell_core(chain.ctx.clone(), taker_request("JST", "ETH"))).is_err());
    for label in [AGGREGATE3, "eth_getCode"] {
        assert_eq!(chain.state().count(label), 0, "{label}");
    }
}

fn taker_request(base: &str, rel: &str) -> TakerOrderReq {
    json::from_value(json!({"base": base, "rel": rel, "volume": "1", "price": "1"})).unwrap()
}

/// The check of `buy` and `sell` reads fresh (decision D9).
#[test]
fn t35_74_the_check_of_buy_and_sell_sends_its_requests_and_uses_the_answers() {
    let chain = chain();
    chain.wrong_entries();
    // `buy` of JST for ETH pays ETH; `sell` of JST for ETH pays JST.
    let error = match block_on(buy_core(chain.ctx.clone(), taker_request("JST", "ETH"))) {
        Ok(_) => panic!("buy_core must be refused"),
        Err(e) => e,
    };
    assert!(error.to_string().contains("balance"), "{error}");
    assert!(chain.state().count(ETH_BALANCE) >= 1);
    chain.state().clear();
    let error = match block_on(sell_core(chain.ctx.clone(), taker_request("JST", "ETH"))) {
        Ok(_) => panic!("sell_core must be refused"),
        Err(e) => e,
    };
    assert!(error.to_string().contains("balance"), "{error}");
    assert!(chain.state().count(&balance_of(JST)) >= 1);
}

// ---- CRD ch.57, status note of 2026-12-31 after R57.5.3b, item 6 (T57.19, the taker-fee send) ---------------------

/// The balance check of `sell` of 1 `base` for `rel` as `sell_core` makes it (`taker_order_impl`): in one order-posting
/// request, with the order stage and the fresh mode of decision D9. Whether the check passed.
pub(crate) fn sell_check(ctx: &MmArc, base: &str, rel: &str) -> bool {
    let check = async {
        let my_coin = coins::lp_coinfind(ctx, base).await.unwrap().unwrap();
        let other_coin = coins::lp_coinfind(ctx, rel).await.unwrap().unwrap();
        check_balance_for_taker_swap(
            ctx,
            &my_coin,
            &other_coin,
            one(),
            None,
            None,
            FeeApproxStage::OrderIssue,
            ReadMode::Fresh,
        )
        .await
    };
    block_on(with_caller(
        RequestCaller::OrderCheck,
        with_request_fee_scope(ctx, check),
    ))
    .is_ok()
}

/// T57.19: the check of `buy` and `sell` takes the configured send limit of the taker-fee send and sends no estimate
/// for it; without one it sends the estimate once within the balance lifetime. Its balances still read fresh (decision
/// D9), and the check of the v1 taker start estimates each time.
#[test]
fn t57_19_the_check_of_buy_and_sell_takes_the_configured_send_limit_or_one_estimate_of_the_taker_fee_send() {
    let estimates = |chain: &Chain| chain.state().count("eth_estimateGas");
    let configured = chain_of(json!({}), json!({ "gas_limit": { "eth_send_erc20": 70_000 } }));
    for _ in 0..2 {
        configured.state().clear();
        assert!(sell_check(&configured.ctx, "JST", "ETH"));
        assert_eq!(estimates(&configured), 0);
        assert_eq!(configured.state().count(&balance_of(JST)), 1, "the balance reads fresh");
    }
    let plain = chain();
    plain.state().clear();
    assert!(sell_check(&plain.ctx, "JST", "ETH"));
    assert_eq!(estimates(&plain), 1);
    plain.state().clear();
    assert!(sell_check(&plain.ctx, "JST", "ETH"));
    assert_eq!(estimates(&plain), 0);
    assert_eq!(plain.state().count(&balance_of(JST)), 1, "the balance reads fresh");
    // The check of the v1 taker start estimates each time.
    for _ in 0..2 {
        plain.state().clear();
        assert!(plain.taker_check(&plain.jst, &plain.eth, FeeApproxStage::StartSwap, ReadMode::Fresh));
        assert_eq!(estimates(&plain), 1);
    }
}

// ---- T35.73 -------------------------------------------------------------------------------------------------------

/// The `setprice` checks of two tokens (`check_balance_for_maker_swap` with the order stage and the cached mode, as
/// `setprice` calls it) and the platform coin's `my_balance` send one `eth_getBalance` within one lifetime.
#[test]
fn t35_73_the_setprice_checks_of_two_tokens_and_my_balance_send_one_get_balance() {
    let chain = chain();
    assert!(chain.maker_check(&chain.jst, &chain.eth, FeeApproxStage::OrderIssue, ReadMode::Cached));
    assert!(chain.maker_check(&chain.jst2, &chain.eth, FeeApproxStage::OrderIssue, ReadMode::Cached));
    assert_eq!(chain.my_balance("ETH", false), units(5));
    assert_eq!(chain.state().count(ETH_BALANCE), 1);
}

// ---- T35.70 and T35.75: `my_balance` ------------------------------------------------------------------------------

#[test]
fn t35_70_my_balance_reads_through_the_cache_unless_fresh_is_true() {
    let chain = chain();
    assert_eq!(chain.my_balance("JST", false), units(7));
    chain.state().set_token(JST, 8);
    assert_eq!(chain.my_balance("JST", false), units(7), "the cached answer");
    assert_eq!(chain.state().count(&balance_of(JST)), 1);
    assert_eq!(chain.my_balance("JST", true), units(8), "the fresh answer");
    assert_eq!(chain.my_balance("JST", true), units(8));
    assert_eq!(chain.state().count(&balance_of(JST)), 3);
    // The fresh answer was stored.
    chain.state().set_token(JST, 9);
    assert_eq!(chain.my_balance("JST", false), units(8));
    assert_eq!(chain.state().count(&balance_of(JST)), 3);
}

/// The legacy form of `my_balance` takes `fresh` too.
#[test]
fn t35_70_the_legacy_my_balance_takes_fresh() {
    let chain = chain();
    let legacy = |body: Json| {
        let response = block_on(my_balance(chain.ctx.clone(), body)).unwrap();
        let body: Json = json::from_slice(response.body()).unwrap();
        BigDecimal::from_str(body["balance"].as_str().unwrap()).unwrap()
    };
    assert_eq!(legacy(json!({"coin": "ETH"})), units(5));
    chain.state().set_eth(6);
    assert_eq!(legacy(json!({"coin": "ETH"})), units(5));
    assert_eq!(legacy(json!({"coin": "ETH", "fresh": false})), units(5));
    assert_eq!(legacy(json!({"coin": "ETH", "fresh": true})), units(6));
    assert_eq!(chain.state().count(ETH_BALANCE), 2);
}

#[test]
fn t35_75_fresh_given_as_a_string_is_an_error_naming_the_key() {
    let chain = chain();
    let error = block_on(my_balance(chain.ctx.clone(), json!({"coin": "ETH", "fresh": "true"}))).unwrap_err();
    assert!(error.contains("fresh"), "{error}");
    let error = json::from_value::<MyBalanceRequest>(json!({"coin": "ETH", "fresh": "true"}))
        .err()
        .unwrap();
    assert!(error.to_string().contains("fresh"), "{error}");
    assert_eq!(chain.state().count(ETH_BALANCE), 0);
}
