//! EVM coins and ERC20 tokens in the recovery record of a legacy swap (CRD ch.51 §51.6J, status note of 2026-12-14;
//! T69).
//!
//! Every node is played by the stub sender of the transport tests, so nothing reaches a network or a socket. Each
//! node of the coin's list has its own script: what it answers when it is sent a transaction. The failover provider
//! answers the fee reads of a send, the state of the swap contract, and the reads of the state of the recorded
//! transaction of a test.
//!
//! No test rests on a margin of real time: every stub node answers at once, and a test reads what was handed over,
//! what the nodes received and what the coin recorded after the call it made has ended. The look that a second
//! broadcast starts is a task of its own, so its tests fix the order of events by the events: a look that was
//! started shows at once in the hash the coin instance keeps, an ask that must not be made inside a test is set an
//! hour ahead ([`NOT_IN_THIS_TEST`]), and a look whose end a test needs is waited for. Two kinds of waits remain,
//! and neither can fail on a slow host: a wait for an event that must come ([`comes`]), and a wait after which the
//! requests of a look must still be absent ([`PAST_THE_START_OF_A_LOOK`]).
//!
//! The module is a child of `scripted_node_ports` because the `eth-scripted-node` cell of the test workflow
//! selects the tests of `coins` by that path.

use super::super::swap_send_path_wire_form::polygon_token;
use super::*;
use crate::broadcast_watch::{watch_broadcasts, BroadcastOutcome, RecordedRebroadcast, Recorder};
use crate::eth::alloy_compat::provider::provider_from_transport;
use crate::eth::alloy_compat::transport::test_support::*;
use crate::eth::eth_look_after_send::KeptSendLooks;
use crate::{FailedBroadcastKind, TransactionErr};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrd};
use std::time::Duration;

const A: &str = "http://a.example:8545";
/// A second node of the host of [`A`].
const A2: &str = "http://a.example:9545";
const B: &str = "http://b.example:8545";
const MAIN: &str = "http://main.example:8545";

/// The per-request bound of a stub transport. No stub node of this module leaves a request without an answer, so
/// the bound is never the way a request ends.
const NODE_BOUND_S: f64 = 3_600.;

/// The transaction count every node reports until a node has accepted a transaction: the nonce of the next
/// transaction of the coin's address. It is a function with a conversion, and not a constant, so that no fixed
/// value of this module is passed where a nonce is expected.
fn pending_count() -> u64 { 7u8.into() }

/// The block the failover provider names for a transaction it returns.
const MINED_IN: u64 = 90;

/// The asks of a look that a test runs to its end, in seconds after its start.
const PACE: [f64; 3] = [0.02, 0.04, 0.08];

/// The asks of a look that makes every ask as soon as it may.
const AT_ONCE: [f64; 3] = [0., 0., 0.];

/// The asks of a look that makes no ask while a test runs.
const NOT_IN_THIS_TEST: [f64; 3] = [3_600., 7_200., 14_400.];

/// How long a test waits for the requests of a look that must not be started; such a look would make its asks
/// [`AT_ONCE`]. A slow host cannot make such a test fail.
const PAST_THE_START_OF_A_LOOK: Duration = Duration::from_millis(1_000);

/// How long [`comes`] waits for an event that must come. The event comes within milliseconds; the bound only turns
/// a build in which it never comes into a failed test instead of a test that does not end.
const MUST_COME_WITHIN: Duration = Duration::from_secs(600);

/// What a node answers to `eth_sendRawTransaction`.
#[derive(Clone, Copy)]
enum Takes {
    /// The node accepts the transaction.
    Accepts,
    /// A JSON-RPC error that refuses the transaction.
    Refuses,
    /// A JSON-RPC error that says that the node already has the transaction.
    AlreadyHas,
    /// A JSON-RPC error that says nothing about the transaction: the node limits the requests it serves.
    Limits,
    /// A JSON-RPC error that refuses the transaction for a fee cap below the block base fee.
    FeeCapTooLow,
}

/// What a node of the coin's list answers when it is asked for the recorded transaction of a test. The asks of a
/// look are such requests.
#[derive(Clone, Copy)]
enum Returns {
    /// The node does not return the transaction, unless the state of the test says that the nodes of the list
    /// return it ([`State::ReturnedByTheListOnly`]).
    Nothing,
    /// The node returns the transaction without a block.
    NotMined,
    /// The node returns the transaction without a block from the third time it is asked on.
    NotMinedFromTheThirdAsk,
}

/// What the reads of the state of the recorded transaction of a test are answered.
#[derive(Clone, Copy)]
enum State {
    /// The failover provider returns the transaction and has no receipt of it.
    Returned,
    /// The failover provider returns the transaction and a receipt that succeeded.
    MinedSucceeded,
    /// The failover provider returns the transaction and a receipt that failed.
    MinedFailed,
    /// No node returns the transaction, and the transaction count of its signer is above its nonce.
    Gone,
    /// No node returns the transaction, and the transaction count of its signer is its nonce.
    NotTaken,
    /// The read of the transaction by the failover provider fails.
    ReadFails,
    /// The failover provider does not return the transaction and counts its nonce as used, while every node of the
    /// coin's list returns it.
    ReturnedByTheListOnly,
}

/// What the stub nodes of one coin share.
#[derive(Default)]
struct World {
    /// The transaction a node accepted last.
    accepted: Mutex<Option<SignedEthTx>>,
    /// The recorded transaction of the test, and what the reads of its state are answered.
    recorded: Mutex<Option<(SignedEthTx, State)>>,
}

/// The coin of a fixture: the platform coin, or an ERC20 token of it.
#[derive(Clone, Copy)]
enum Kind {
    Coin,
    Token,
}

/// The claim or the refund of a legacy swap.
#[derive(Clone, Copy)]
enum Spend {
    Claim,
    Refund,
}

/// Every coin kind with every spend.
const SPENDS: [(Kind, Spend); 4] = [
    (Kind::Coin, Spend::Claim),
    (Kind::Coin, Spend::Refund),
    (Kind::Token, Spend::Claim),
    (Kind::Token, Spend::Refund),
];

const KINDS: [Kind; 2] = [Kind::Coin, Kind::Token];

/// The `eth_getTransactionReceipt` result of the transaction `tx`, mined in [`MINED_IN`].
fn rpc_receipt(tx: &SignedEthTx, succeeded: bool) -> Json {
    json!({
        "type": "0x0",
        "status": if succeeded { "0x1" } else { "0x0" },
        "cumulativeGasUsed": "0x5208",
        "logs": [],
        "logsBloom": format!("0x{}", "00".repeat(256)),
        "transactionHash": format!("{:#x}", tx.tx_hash()),
        "transactionIndex": "0x0",
        "blockHash": format!("0x{}", "22".repeat(32)),
        "blockNumber": format!("{:#x}", MINED_IN),
        "gasUsed": "0x5208",
        "effectiveGasPrice": "0x3b9aca00",
        "from": format!("{:#x}", tx.sender()),
        "to": format!("{:#x}", tx.sender()),
        "contractAddress": Json::Null,
    })
}

/// The `eth_getTransactionByHash` result of the transaction `tx` without a block.
fn rpc_tx_not_mined(tx: &SignedEthTx) -> Json {
    let mut not_mined = rpc_tx(tx, 0);
    for member in ["blockHash", "blockNumber", "transactionIndex"] {
        not_mined[member] = Json::Null;
    }
    not_mined
}

/// What a node of the coin's list with the script `takes` and `returns` answers to `call`. `asks` counts how many
/// times the node was asked for a transaction before.
fn node_answer(call: &Call, takes: Takes, returns: Returns, asks: &AtomicUsize, world: &World) -> Reply {
    match call.method.as_str() {
        // The pending count moves once a node accepted a transaction.
        "eth_getTransactionCount" => {
            let count = if world.accepted.lock().unwrap().is_some() {
                pending_count() + 1
            } else {
                pending_count()
            };
            Reply::Body(result_body(&call.request, &format!(r#""{count:#x}""#)))
        },
        "eth_sendRawTransaction" => {
            let raw = hex::decode(call.request["params"][0].as_str().unwrap().trim_start_matches("0x")).unwrap();
            let sent = signed_eth_tx_from_bytes(&raw).unwrap();
            match takes {
                Takes::Accepts => {
                    let hash = format!(r#""{:#x}""#, sent.tx_hash());
                    *world.accepted.lock().unwrap() = Some(sent);
                    Reply::Body(result_body(&call.request, &hash))
                },
                Takes::Refuses => Reply::Body(error_body(&call.request, -32000, "nonce too low")),
                Takes::AlreadyHas => Reply::Body(error_body(&call.request, -32000, "already known")),
                Takes::Limits => Reply::Body(error_body(&call.request, -32005, "limit exceeded")),
                Takes::FeeCapTooLow => Reply::Body(error_body(
                    &call.request,
                    -32000,
                    "max fee per gas less than block base fee: address 0x0000000000000000000000000000000000000001, \
                     maxFeePerGas: 1000000000, baseFee: 2000000000",
                )),
            }
        },
        // A node of the list returns only the recorded transaction of a test, and only when the state of the test
        // or the script of the node says so.
        "eth_getTransactionByHash" => {
            let asked_before = asks.fetch_add(1, AtomicOrd::SeqCst);
            let recorded = world.recorded.lock().unwrap().clone();
            let asked_for =
                recorded.filter(|(tx, _)| call.request["params"][0] == json!(format!("{:#x}", tx.tx_hash())));
            let returned = match (asked_for, returns) {
                (Some((tx, State::ReturnedByTheListOnly)), _) => rpc_tx(&tx, MINED_IN).to_string(),
                (Some((tx, _)), Returns::NotMined) => rpc_tx_not_mined(&tx).to_string(),
                (Some((tx, _)), Returns::NotMinedFromTheThirdAsk) if asked_before >= 2 => {
                    rpc_tx_not_mined(&tx).to_string()
                },
                _ => "null".to_owned(),
            };
            Reply::Body(result_body(&call.request, &returned))
        },
        _ => panic!("a stub node was asked a method it does not serve"),
    }
}

/// What the failover provider answers to `call`: the fee reads of a send, the state of the swap contract (every
/// payment is sent and not spent), and the reads of the state of the recorded transaction.
fn main_answer(call: &Call, world: &World) -> Reply {
    let recorded = || {
        let recorded = world.recorded.lock().unwrap().clone();
        recorded.expect("the state of a transaction was read in a test that recorded none")
    };
    let result = match call.method.as_str() {
        "eth_gasPrice" => r#""0x3b9aca00""#.to_owned(),
        "eth_feeHistory" => concat!(
            r#"{"oldestBlock":"0x1","baseFeePerGas":["0x3b9aca00","0x3b9aca00"],"#,
            r#""gasUsedRatio":[0.5],"reward":[[]]}"#
        )
        .to_owned(),
        // `payments(id)` returns three words, the state last.
        "eth_call" => format!(r#""0x{}{:02x}""#, "00".repeat(95), PAYMENT_STATE_SENT),
        "eth_getTransactionByHash" => match recorded() {
            (_, State::ReadFails) => return Reply::Fail("connection refused".to_owned()),
            (tx, State::Returned | State::MinedSucceeded | State::MinedFailed) => rpc_tx(&tx, MINED_IN).to_string(),
            (_, State::Gone | State::NotTaken | State::ReturnedByTheListOnly) => "null".to_owned(),
        },
        "eth_getTransactionReceipt" => match recorded() {
            (tx, State::MinedSucceeded) => rpc_receipt(&tx, true).to_string(),
            (tx, State::MinedFailed) => rpc_receipt(&tx, false).to_string(),
            _ => "null".to_owned(),
        },
        // The transaction count of the signer of the recorded transaction.
        "eth_getTransactionCount" => {
            let (tx, state) = recorded();
            let count = match state {
                State::NotTaken => tx.nonce,
                _ => tx.nonce + 1,
            };
            format!(r#""{count:#x}""#)
        },
        _ => panic!("the failover provider was asked a method it does not serve"),
    };
    Reply::Body(result_body(&call.request, &result))
}

/// How many requests of `method` each of `senders` received, in list order.
fn requests_of(senders: &[StubSender], method: &str) -> Vec<usize> {
    senders.iter().map(|sender| sender.hosts_for(method).len()).collect()
}

struct Fixture {
    ctx: MmArc,
    coin: EthCoin,
    /// The stub senders of the nodes of the coin's list, in list order.
    nodes: Vec<StubSender>,
    /// The stub sender of the failover provider.
    main: StubSender,
    world: Arc<World>,
}

impl Fixture {
    /// A coin of `kind` over the nodes `scripts`, each behind its own single-node provider. The coin is not
    /// registered, so neither a send nor a second broadcast of it makes a look, and the script of no node returns
    /// the recorded transaction of the test ([`Returns::Nothing`]).
    fn new(kind: Kind, scripts: &[(&'static str, Takes)]) -> Fixture {
        let scripts: Vec<_> = scripts
            .iter()
            .map(|(url, takes)| (*url, *takes, Returns::Nothing))
            .collect();
        Fixture::build(kind, &scripts, None)
    }

    /// A coin of `kind` over the nodes `scripts`, registered as the instance of its ticker, as an activation does,
    /// so that a look of it is made. Its looks for kept transactions make their asks at `asks_after_s`.
    fn registered(kind: Kind, scripts: &[(&'static str, Takes, Returns)], asks_after_s: [f64; 3]) -> Fixture {
        Fixture::build(kind, scripts, Some(asks_after_s))
    }

    /// A registered coin of `kind` over two nodes that both answer `takes` and whose scripts do not return the
    /// recorded transaction of the test ([`Returns::Nothing`]): nodes of two hosts, or of one host, which is a coin
    /// without a look.
    fn registered_on(kind: Kind, hosts: usize, takes: Takes, asks_after_s: [f64; 3]) -> Fixture {
        let second = if hosts == 2 { B } else { A2 };
        let scripts = [(A, takes, Returns::Nothing), (second, takes, Returns::Nothing)];
        Fixture::registered(kind, &scripts, asks_after_s)
    }

    /// The coin of [`Fixture::new`] and of [`Fixture::registered`]: with `look_asks_after_s` the coin is registered
    /// and its looks for kept transactions have that pace.
    fn build(kind: Kind, scripts: &[(&'static str, Takes, Returns)], look_asks_after_s: Option<[f64; 3]>) -> Fixture {
        let world = Arc::new(World::default());
        let (coin_type, ticker) = match kind {
            Kind::Coin => (EthCoinType::Eth, "ETH"),
            Kind::Token => (
                EthCoinType::Erc20 {
                    platform: "ETH".to_owned(),
                    token_addr: Address::from_str(TOKEN_ADDR).unwrap(),
                },
                "JST",
            ),
        };
        let urls: Vec<String> = scripts.iter().map(|(url, _, _)| (*url).to_owned()).collect();
        let mut instances = Vec::new();
        let mut nodes = Vec::new();
        for (node, (url, takes, returns)) in crate::node_url::listed_nodes(ticker, urls)
            .into_iter()
            .zip(scripts.iter().copied())
        {
            let node_world = world.clone();
            let asks = AtomicUsize::new(0);
            let (transport, sender) = stub_transport_of_nodes(vec![node], NODE_BOUND_S, vec![], move |call| {
                node_answer(call, takes, returns, &asks, &node_world)
            });
            instances.push((url.to_owned(), provider_from_transport(transport)));
            nodes.push(sender);
        }
        let main_world = world.clone();
        let (main_provider, main) = stub_provider(&[MAIN], NODE_BOUND_S, move |call| main_answer(call, &main_world));
        let (ctx, mut coin) = eth_coin_for_test_with_providers(
            coin_type,
            main_provider,
            Web3Instance::list_for_test(instances),
            None,
            mm2_net_config::SUPPORTED_NETIDS[0],
            18,
        );
        if let Some(asks_after_s) = look_asks_after_s {
            Arc::get_mut(&mut coin.0)
                .expect("the coin is not shared yet")
                .kept_send_looks = KeptSendLooks::with_asks_after_s(asks_after_s);
            let coins_ctx = CoinsContext::from_ctx(&ctx).unwrap();
            block_on(coins_ctx.add_coin(coin.clone().into())).unwrap();
        }
        Fixture {
            ctx,
            coin,
            nodes,
            main,
            world,
        }
    }

    /// A coin of `kind` over two nodes of two hosts that both answer `takes`.
    fn of_two(kind: Kind, takes: Takes) -> Fixture { Fixture::new(kind, &[(A, takes), (B, takes)]) }

    /// How many times each node of the coin's list was sent a transaction.
    fn broadcasts(&self) -> Vec<usize> { requests_of(&self.nodes, "eth_sendRawTransaction") }

    /// How many times each node of the coin's list was asked for a transaction.
    fn asks(&self) -> Vec<usize> { requests_of(&self.nodes, "eth_getTransactionByHash") }

    /// The requests of a look that each node of the coin's list received so far: the asks and the sent
    /// transactions.
    fn seen(&self) -> (Vec<usize>, Vec<usize>) { (self.asks(), self.broadcasts()) }

    /// How many looks are bound to the registered instance of the coin now.
    fn looks(&self) -> Option<usize> {
        let coins_ctx = CoinsContext::from_ctx(&self.ctx).unwrap();
        block_on(coins_ctx.coin_work(self.coin.ticker())).map(|work| work.len())
    }

    /// How many hashes the coin instance keeps of the transactions it started a look for.
    fn hashes_kept(&self) -> usize { self.coin.kept_send_looks.kept() }

    /// Removes the instance of the coin, which ends a look that waits.
    fn end(self) { block_on(crate::disable_coin(&self.ctx, self.coin.ticker())).unwrap(); }

    /// The nonce the coin recorded as that of an accepted broadcast.
    fn recorded_nonce(&self) -> Option<U256> {
        let coins_ctx = CoinsContext::from_ctx(&self.ctx).unwrap();
        coins_ctx
            .evm_accepted_nonces
            .recorded(&self.coin.nonce_chain(), self.coin.my_address)
    }

    /// A call of the swap contract that the coin's own address signed.
    fn sign(&self, nonce: u64, value: U256, data: Vec<u8>) -> SignedEthTx {
        self.coin
            .sign_tx_for_send(UnSignedEthTx {
                nonce: nonce.into(),
                value,
                action: Action::Call(self.coin.swap_contract_address),
                data,
                gas: 200_000.into(),
                gas_price: 1_000_000_000u64.into(),
            })
            .unwrap()
    }

    /// The bytes of the payment call that a claim or a refund of the coin refers to.
    fn payment(&self) -> Vec<u8> {
        let id = Token::FixedBytes(vec![7; 32]);
        let secret_hash = Token::FixedBytes(vec![9; 20]);
        let time_lock = Token::Uint(1_800_000_000u64.into());
        let receiver = Token::Address(self.coin.my_address);
        let paid = U256::from(1_000_000u64);
        let (value, data) = match self.coin.coin_type {
            EthCoinType::Erc20 { token_addr, .. } => {
                let function = SWAP_CONTRACT.function("erc20Payment").unwrap();
                let args = [
                    id,
                    Token::Uint(paid),
                    Token::Address(token_addr),
                    receiver,
                    secret_hash,
                    time_lock,
                ];
                (U256::zero(), function.encode_input(&args).unwrap())
            },
            _ => {
                let function = SWAP_CONTRACT.function("ethPayment").unwrap();
                (
                    paid,
                    function.encode_input(&[id, receiver, secret_hash, time_lock]).unwrap(),
                )
            },
        };
        rlp::encode(&self.sign(pending_count() - 1, value, data)).to_vec()
    }

    /// The claim or the refund of `payment`, as the swap asks the coin for it.
    fn spend(&self, spend: Spend, payment: &[u8]) -> TransactionFut {
        let contract = Some(BytesJson::from(self.coin.swap_contract_address.as_bytes().to_vec()));
        match spend {
            Spend::Claim => self
                .coin
                .send_maker_spends_taker_payment(payment, 0, &[], &[5; 32], &[], &contract),
            Spend::Refund => self
                .coin
                .send_maker_refunds_payment(payment, 0, &[], &[], &[], &contract),
        }
    }

    /// Runs `spend` inside the scope of the test watcher of the hand-over. The answer is the result of the send and
    /// what was handed over; the built transaction is noted with the number of broadcasts the nodes had received
    /// when it was handed over.
    fn watched(&self, spend: Spend) -> (Result<TransactionEnum, TransactionErr>, Vec<String>) {
        let payment = self.payment();
        self.watched_spend_of(spend, &payment)
    }

    /// [`Fixture::watched`] for a payment the test made before.
    fn watched_spend_of(&self, spend: Spend, payment: &[u8]) -> (Result<TransactionEnum, TransactionErr>, Vec<String>) {
        let nodes = self.nodes.clone();
        let seen = move || {
            let received: usize = requests_of(&nodes, "eth_sendRawTransaction").iter().sum();
            format!("{received} broadcasts")
        };
        let recorder = Arc::new(Recorder {
            at_built: Some(Box::new(seen)),
            ..Default::default()
        });
        let result = block_on(watch_broadcasts(recorder.clone(), self.spend(spend, payment).compat()));
        let events = recorder.events.lock().clone();
        (result, events)
    }

    /// Runs `spend` with no watcher scoped.
    fn unwatched(&self, spend: Spend) -> Result<TransactionEnum, TransactionErr> {
        let payment = self.payment();
        block_on(self.spend(spend, &payment).compat())
    }

    /// A transaction with the nonce [`pending_count`] that the coin's own address signed, as the recorded
    /// transaction of the test: the reads of its state are answered `state`.
    fn recorded(&self, state: State) -> SignedEthTx {
        let tx = self.sign(pending_count(), 0.into(), vec![1, 2, 3]);
        *self.world.recorded.lock().unwrap() = Some((tx.clone(), state));
        tx
    }

    /// A transaction as the recorded one of the test that another address signed.
    fn signed_by_another_address(&self) -> SignedEthTx {
        let other_key = Secret::from_str("4646464646464646464646464646464646464646464646464646464646464646").unwrap();
        let foreign = UnSignedEthTx {
            nonce: pending_count().into(),
            value: 0.into(),
            action: Action::Call(self.coin.swap_contract_address),
            data: vec![1, 2, 3],
            gas: 200_000.into(),
            gas_price: 1_000_000_000u64.into(),
        }
        .sign(&other_key, None);
        assert_ne!(
            foreign.sender(),
            self.coin.my_address,
            "the other key is the coin's key"
        );
        foreign
    }

    /// The second broadcast of the recorded bytes `tx_hex`.
    fn rebroadcast(&self, tx_hex: &[u8]) -> RecordedRebroadcast {
        block_on(self.coin.rebroadcast_recorded_spend(tx_hex))
    }

    /// How many reads of the state of a transaction the failover provider received.
    fn state_reads(&self) -> usize { self.main.hosts_for("eth_getTransactionByHash").len() }
}

/// What a send hands over: the built transaction `tx` while the nodes have received no broadcast, then `outcome`.
fn handed_over(tx: &TransactionEnum, outcome: &BroadcastOutcome) -> Vec<String> {
    vec![
        format!("built {} (0 broadcasts)", hex::encode(tx.tx_hex())),
        format!("{:?}", outcome),
    ]
}

/// Counts from now on every transaction a coin of this thread signs for a send, in either form.
fn count_signatures() -> Arc<AtomicUsize> {
    let signed = Arc::new(AtomicUsize::new(0));
    let (legacy, typed) = (signed.clone(), signed.clone());
    EthCoinImpl::sign_tx_for_send.mock_safe(move |coin, tx| {
        legacy.fetch_add(1, AtomicOrd::SeqCst);
        MockResult::Continue((coin, tx))
    });
    EthCoinImpl::sign_eip1559_tx_for_send.mock_safe(move |coin, tx| {
        typed.fetch_add(1, AtomicOrd::SeqCst);
        MockResult::Continue((coin, tx))
    });
    signed
}

/// The failed send `result` of a test: its error, the transaction the error keeps, and the kind of the nodes'
/// answers.
fn failed(result: Result<TransactionEnum, TransactionErr>) -> (TransactionErr, TransactionEnum, FailedBroadcastKind) {
    let Err(err) = result else {
        panic!("a send that no node took succeeded");
    };
    let kept = err
        .get_tx()
        .expect("the error of a failed broadcast keeps no transaction");
    let kind = err
        .failed_broadcast_kind()
        .expect("the error of a failed broadcast does not say how the nodes answered");
    (err, kept, kind)
}

/// T69 item 1: the signed transaction is handed over while no node has received a broadcast, and a broadcast that a
/// node takes is handed over as accepted.
#[test]
fn a_claim_and_a_refund_hand_over_the_signed_transaction_before_a_node_sees_it_and_then_accepted() {
    for (kind, spend) in SPENDS {
        let fx = Fixture::of_two(kind, Takes::Accepts);
        let (result, events) = fx.watched(spend);
        let Ok(tx) = result else {
            panic!("a send that a node took failed");
        };
        assert_eq!(
            events,
            handed_over(&tx, &BroadcastOutcome::Accepted),
            "not the signed transaction before the broadcast and then the accepted outcome"
        );
        assert!(
            fx.broadcasts().iter().sum::<usize>() >= 1,
            "no node received the transaction"
        );
        let accepted = fx.world.accepted.lock().unwrap().clone();
        assert_eq!(
            accepted.map(|accepted| accepted.tx_hex()),
            Some(tx.tx_hex()),
            "the nodes took another transaction than the one handed over"
        );
    }
}

/// T69 item 1: a broadcast that every asked node refuses is handed over as refused, with the text of the send's
/// error.
#[test]
fn a_claim_and_a_refund_that_every_node_refuses_hand_over_a_refusal_with_the_text_of_the_send() {
    for (kind, spend) in SPENDS {
        let fx = Fixture::of_two(kind, Takes::Refuses);
        let (result, events) = fx.watched(spend);
        let (err, kept, answered) = failed(result);
        assert_eq!(
            answered,
            FailedBroadcastKind::EveryNodeRefused,
            "the script is not a refusal by every node"
        );
        assert_eq!(
            events,
            handed_over(&kept, &BroadcastOutcome::Refused(err.get_plain_text_format())),
            "not the signed transaction before the broadcast and then the refusal with the text of the send"
        );
        assert_eq!(fx.broadcasts(), [1, 1], "not one broadcast to every node");
    }
}

/// T69 item 1: a broadcast in which a node gives no answer about the transaction is handed over as unknown, also
/// when every other node refuses the transaction.
#[test]
fn a_claim_and_a_refund_without_an_answer_of_a_node_hand_over_an_unknown_outcome() {
    for scripts in [[Takes::Limits, Takes::Limits], [Takes::Refuses, Takes::Limits]] {
        for (kind, spend) in SPENDS {
            let fx = Fixture::new(kind, &[(A, scripts[0]), (B, scripts[1])]);
            let (result, events) = fx.watched(spend);
            let (err, kept, answered) = failed(result);
            assert_eq!(
                answered,
                FailedBroadcastKind::NotEveryNodeAnswered,
                "the script is not a broadcast without an answer of a node"
            );
            assert_eq!(
                events,
                handed_over(&kept, &BroadcastOutcome::Unknown(err.get_plain_text_format())),
                "not the signed transaction before the broadcast and then the unknown outcome"
            );
            assert_eq!(fx.broadcasts(), [1, 1], "not one broadcast to every node");
        }
    }
}

/// T69 item 1: a broadcast in which a node answers that it already has the transaction, while no node took it, is
/// handed over as unknown.
#[test]
fn a_claim_and_a_refund_that_a_node_already_has_while_none_took_it_hand_over_an_unknown_outcome() {
    for scripts in [[Takes::AlreadyHas, Takes::AlreadyHas], [
        Takes::AlreadyHas,
        Takes::Refuses,
    ]] {
        for (kind, spend) in SPENDS {
            let fx = Fixture::new(kind, &[(A, scripts[0]), (B, scripts[1])]);
            let (result, events) = fx.watched(spend);
            let (err, kept, answered) = failed(result);
            assert_eq!(
                answered,
                FailedBroadcastKind::NodeAlreadyHasIt,
                "the script is not a node that already has the transaction"
            );
            assert_eq!(
                events,
                handed_over(&kept, &BroadcastOutcome::Unknown(err.get_plain_text_format())),
                "not the signed transaction before the broadcast and then the unknown outcome"
            );
            assert_eq!(fx.broadcasts(), [1, 1], "not one broadcast to every node");
        }
    }
}

/// T69 item 1: the typed rejection for a fee cap below the block base fee is an end of the broadcast like every
/// other: it is handed over by the kind of the nodes' answers, with the text of the send's error.
#[test]
fn a_fee_cap_rejection_is_handed_over_by_the_kind_of_the_nodes_answers() {
    for (kind, spend) in SPENDS {
        // Every node names the fee cap: the send's error is the typed rejection, and every node refused.
        let fx = Fixture::of_two(kind, Takes::FeeCapTooLow);
        let (result, events) = fx.watched(spend);
        let (err, kept, answered) = failed(result);
        if !matches!(err, TransactionErr::FeeCapBelowBaseFee { .. }) {
            panic!("the send's error is not the typed fee-cap rejection");
        }
        assert_eq!(
            answered,
            FailedBroadcastKind::EveryNodeRefused,
            "the script is not a refusal by every node"
        );
        assert_eq!(
            events,
            handed_over(&kept, &BroadcastOutcome::Refused(err.get_plain_text_format())),
            "not the signed transaction before the broadcast and then the refusal with the text of the send"
        );

        // One node names the fee cap and one gives no answer about the transaction. The failure that ends last
        // gives the send's error its form; the outcome is unknown in either form.
        let fx = Fixture::new(kind, &[(A, Takes::FeeCapTooLow), (B, Takes::Limits)]);
        let (result, events) = fx.watched(spend);
        let (err, kept, answered) = failed(result);
        assert_eq!(
            answered,
            FailedBroadcastKind::NotEveryNodeAnswered,
            "the script is not a broadcast without an answer of a node"
        );
        assert_eq!(
            events,
            handed_over(&kept, &BroadcastOutcome::Unknown(err.get_plain_text_format())),
            "not the signed transaction before the broadcast and then the unknown outcome"
        );
    }
}

/// T69 item 2: a send that ends before a transaction is signed hands over nothing. The coin has a tier policy and
/// no chain id, so the send ends where it prices the transaction, after it has read the nonce.
#[test]
fn a_send_that_ends_before_signing_hands_over_nothing() {
    for (kind, spend) in SPENDS {
        let fx = Fixture::of_two(kind, Takes::Accepts);
        fx.coin.set_swap_gas_fee_policy(SwapGasFeePolicy::Medium);
        let payment = fx.payment();
        let signatures = count_signatures();

        let (result, events) = fx.watched_spend_of(spend, &payment);
        let Err(err) = result else {
            panic!("a send that cannot price its transaction succeeded");
        };
        assert!(err.get_tx().is_none(), "the error keeps a transaction");
        assert_eq!(signatures.load(AtomicOrd::SeqCst), 0, "a transaction was signed");
        assert!(events.is_empty(), "a send that signed nothing handed something over");
        assert_eq!(fx.broadcasts(), [0, 0], "a transaction was broadcast");
        assert!(
            !fx.nodes[0].hosts_for("eth_getTransactionCount").is_empty(),
            "the send ended before it read the nonce"
        );
    }
}

/// What a send gave, in a form by which two sends are compared: the bytes of the transaction it returned or kept,
/// and of a failed send the error text and the kind of the nodes' answers.
fn outline(
    result: &Result<TransactionEnum, TransactionErr>,
) -> (bool, Option<Vec<u8>>, String, Option<FailedBroadcastKind>) {
    match result {
        Ok(tx) => (true, Some(tx.tx_hex()), String::new(), None),
        Err(err) => (
            false,
            err.get_tx().map(|tx| tx.tx_hex()),
            err.get_plain_text_format(),
            err.failed_broadcast_kind(),
        ),
    }
}

/// T69 item 2: with no watcher scoped the send gives what it gives inside one: the same result, the same error
/// text, the same kept transaction, the same recorded nonce and the same broadcasts. Each coin has one node, so the
/// text of the failure that ended last is the text of that node in both sends.
#[test]
fn outside_a_watcher_a_send_gives_the_result_the_error_text_and_the_kept_transaction_of_a_watched_send() {
    let scripts = [
        Takes::Accepts,
        Takes::Refuses,
        Takes::Limits,
        Takes::AlreadyHas,
        Takes::FeeCapTooLow,
    ];
    for takes in scripts {
        for (kind, spend) in SPENDS {
            let inside = Fixture::new(kind, &[(A, takes)]);
            let outside = Fixture::new(kind, &[(A, takes)]);
            let (watched, events) = inside.watched(spend);
            let unwatched = outside.unwatched(spend);

            assert_eq!(events.len(), 2, "the watched send did not hand over twice");
            assert_eq!(
                outline(&unwatched),
                outline(&watched),
                "a send outside a watcher gave something else than the same send inside one"
            );
            assert_eq!(
                outside.recorded_nonce(),
                inside.recorded_nonce(),
                "a send outside a watcher recorded another nonce"
            );
            assert_eq!(outside.broadcasts(), [1], "not one broadcast outside a watcher");
            assert_eq!(inside.broadcasts(), [1], "not one broadcast inside a watcher");

            // What the send gave before the hand-over was added.
            match (takes, &unwatched) {
                (Takes::Accepts, Ok(_)) => {
                    assert_eq!(
                        outside.recorded_nonce(),
                        Some(pending_count().into()),
                        "the nonce of the accepted send is not recorded"
                    );
                },
                (Takes::Refuses, Err(TransactionErr::BroadcastFailed { tx, text, kind })) => {
                    assert_eq!(
                        *kind,
                        FailedBroadcastKind::EveryNodeRefused,
                        "not the kind of a refusal"
                    );
                    assert!(
                        text.contains("nonce too low"),
                        "the error text lost the text of the node"
                    );
                    assert!(tx.tx_hex().len() > 1, "the error keeps no signed transaction");
                    assert_eq!(outside.recorded_nonce(), None, "a nonce is recorded for a refused send");
                },
                (Takes::Limits, Err(TransactionErr::BroadcastFailed { kind, .. })) => {
                    assert_eq!(
                        *kind,
                        FailedBroadcastKind::NotEveryNodeAnswered,
                        "not the kind of a missing answer"
                    );
                },
                (Takes::AlreadyHas, Err(TransactionErr::BroadcastFailed { kind, .. })) => {
                    assert_eq!(
                        *kind,
                        FailedBroadcastKind::NodeAlreadyHasIt,
                        "not the kind of a node that already has the transaction"
                    );
                },
                (Takes::FeeCapTooLow, Err(TransactionErr::FeeCapBelowBaseFee { tx, broadcast, .. })) => {
                    assert!(tx.is_some(), "the typed rejection keeps no signed transaction");
                    assert_eq!(
                        *broadcast,
                        Some(FailedBroadcastKind::EveryNodeRefused),
                        "not the kind of a refusal"
                    );
                },
                _ => panic!("the send did not end as its script says"),
            }
        }
    }
}

/// T69 item 3: recorded bytes that a node takes answer accepted. Nothing is signed, and the nonce of the
/// transaction is recorded as that of an accepted broadcast.
#[test]
fn a_second_broadcast_that_a_node_takes_answers_accepted_and_records_the_nonce() {
    for kind in KINDS {
        let fx = Fixture::of_two(kind, Takes::Accepts);
        let recorded = fx.recorded(State::Gone);
        let signatures = count_signatures();
        assert_eq!(fx.recorded_nonce(), None, "a nonce is recorded before the broadcast");

        assert_eq!(fx.rebroadcast(&recorded.tx_hex()), RecordedRebroadcast::Accepted);
        assert_eq!(signatures.load(AtomicOrd::SeqCst), 0, "a transaction was signed");
        assert_eq!(
            fx.recorded_nonce(),
            Some(recorded.nonce),
            "the nonce of the transaction a node took is not recorded"
        );
        // The broadcast ends at the first acceptance, so the number of nodes it reached is not fixed.
        let broadcasts = fx.broadcasts();
        assert!(broadcasts.iter().sum::<usize>() >= 1, "no node received the bytes");
        assert!(
            broadcasts.iter().all(|sent| *sent <= 1),
            "a node received the bytes twice"
        );
        let accepted = fx.world.accepted.lock().unwrap().clone();
        assert_eq!(
            accepted.map(|accepted| accepted.tx_hex()),
            Some(recorded.tx_hex()),
            "other bytes than the recorded ones were sent"
        );
        assert_eq!(fx.state_reads(), 0, "the state of an accepted transaction was read");
    }
}

/// T69 item 3: recorded bytes that a node answers it already has answer accepted and record the nonce, also when
/// every other node refuses them.
#[test]
fn a_second_broadcast_that_a_node_already_has_answers_accepted_and_records_the_nonce() {
    for scripts in [[Takes::AlreadyHas, Takes::AlreadyHas], [
        Takes::AlreadyHas,
        Takes::Refuses,
    ]] {
        for kind in KINDS {
            let fx = Fixture::new(kind, &[(A, scripts[0]), (B, scripts[1])]);
            let recorded = fx.recorded(State::Gone);
            let signatures = count_signatures();

            assert_eq!(fx.rebroadcast(&recorded.tx_hex()), RecordedRebroadcast::Accepted);
            assert_eq!(signatures.load(AtomicOrd::SeqCst), 0, "a transaction was signed");
            assert_eq!(
                fx.recorded_nonce(),
                Some(recorded.nonce),
                "the nonce of the transaction a node already has is not recorded"
            );
            assert!(
                fx.broadcasts().iter().all(|sent| *sent <= 1),
                "a node received the bytes twice"
            );
            assert_eq!(fx.state_reads(), 0, "the state of a transaction a node has was read");
        }
    }
}

/// T69 item 3: recorded bytes that every node refuses, with the transaction held (a node returns it, or it is mined
/// and succeeded), answer a refusal of a transaction the nodes have. Nothing is signed and no nonce is recorded.
#[test]
fn a_second_broadcast_that_every_node_refuses_with_the_transaction_held_answers_refused_and_known() {
    for state in [State::Returned, State::MinedSucceeded] {
        for kind in KINDS {
            let fx = Fixture::of_two(kind, Takes::Refuses);
            let recorded = fx.recorded(state);
            let signatures = count_signatures();

            assert_eq!(fx.rebroadcast(&recorded.tx_hex()), RecordedRebroadcast::Refused {
                text: "every asked node refused the transaction".to_owned(),
                known_to_server: true,
            });
            assert_eq!(signatures.load(AtomicOrd::SeqCst), 0, "a transaction was signed");
            assert_eq!(fx.broadcasts(), [1, 1], "not one broadcast to every node");
            assert_eq!(
                fx.recorded_nonce(),
                None,
                "a nonce is recorded for a refused transaction"
            );
        }
    }
}

/// T69 item 3: recorded bytes that every node refuses, with the transaction mined and failed, gone or not taken,
/// answer a refusal of a transaction the nodes do not have, after which the recovery goes on.
#[test]
fn a_second_broadcast_that_every_node_refuses_with_the_transaction_failed_gone_or_not_taken_is_not_known() {
    for state in [State::MinedFailed, State::Gone, State::NotTaken] {
        for kind in KINDS {
            let fx = Fixture::of_two(kind, Takes::Refuses);
            let recorded = fx.recorded(state);
            let signatures = count_signatures();

            assert_eq!(fx.rebroadcast(&recorded.tx_hex()), RecordedRebroadcast::Refused {
                text: "every asked node refused the transaction".to_owned(),
                known_to_server: false,
            });
            assert_eq!(signatures.load(AtomicOrd::SeqCst), 0, "a transaction was signed");
            assert_eq!(fx.broadcasts(), [1, 1], "not one broadcast to every node");
            assert_eq!(
                fx.recorded_nonce(),
                None,
                "a nonce is recorded for a refused transaction"
            );
        }
    }
}

/// T69 item 3: recorded bytes that every node refuses, with a read of the state that cannot decide, give the
/// unknown outcome with a fixed text.
#[test]
fn a_second_broadcast_that_every_node_refuses_with_an_undecided_read_answers_unknown() {
    for state in [State::ReadFails, State::ReturnedByTheListOnly] {
        for kind in KINDS {
            let fx = Fixture::of_two(kind, Takes::Refuses);
            let recorded = fx.recorded(state);
            let signatures = count_signatures();

            assert_eq!(
                fx.rebroadcast(&recorded.tx_hex()),
                RecordedRebroadcast::Unknown(
                    "every asked node refused the transaction, and the state of the transaction could not be read"
                        .to_owned()
                )
            );
            assert_eq!(signatures.load(AtomicOrd::SeqCst), 0, "a transaction was signed");
            assert_eq!(fx.broadcasts(), [1, 1], "not one broadcast to every node");
            assert_eq!(
                fx.recorded_nonce(),
                None,
                "a nonce is recorded for a refused transaction"
            );
        }
    }
}

/// T69 item 3: a second broadcast in which a node gives no answer about the transaction gives the unknown outcome
/// with a fixed text, and the state of the transaction is not read.
#[test]
fn a_second_broadcast_without_an_answer_of_a_node_answers_unknown() {
    for scripts in [[Takes::Limits, Takes::Limits], [Takes::Refuses, Takes::Limits]] {
        for kind in KINDS {
            let fx = Fixture::new(kind, &[(A, scripts[0]), (B, scripts[1])]);
            let recorded = fx.recorded(State::Returned);
            let signatures = count_signatures();

            assert_eq!(
                fx.rebroadcast(&recorded.tx_hex()),
                RecordedRebroadcast::Unknown("not every asked node answered".to_owned())
            );
            assert_eq!(signatures.load(AtomicOrd::SeqCst), 0, "a transaction was signed");
            assert_eq!(fx.broadcasts(), [1, 1], "not one broadcast to every node");
            assert_eq!(fx.recorded_nonce(), None, "a nonce is recorded without an acceptance");
            assert_eq!(fx.state_reads(), 0, "the state of the transaction was read");
        }
    }
}

/// T69 item 3: bytes the coin cannot read as a transaction, and a transaction another address signed, give the
/// unknown outcome with a fixed text; nothing is sent and nothing is read.
#[test]
fn recorded_bytes_that_are_not_a_transaction_of_the_coins_address_answer_unknown_and_send_nothing() {
    for kind in KINDS {
        let fx = Fixture::of_two(kind, Takes::Accepts);
        let own = fx.recorded(State::Returned);
        let foreign = fx.signed_by_another_address();
        let cut_short = own.tx_hex()[..20].to_vec();
        let signatures = count_signatures();

        for bytes in [foreign.tx_hex(), cut_short, Vec::new()] {
            assert_eq!(
                fx.rebroadcast(&bytes),
                RecordedRebroadcast::Unknown(
                    "the recorded bytes are not a transaction that the address of the coin signed".to_owned()
                )
            );
        }
        assert_eq!(signatures.load(AtomicOrd::SeqCst), 0, "a transaction was signed");
        assert_eq!(fx.broadcasts(), [0, 0], "bytes were sent to a node");
        assert_eq!(fx.state_reads(), 0, "the state of a transaction was read");
        assert_eq!(fx.recorded_nonce(), None, "a nonce is recorded");
    }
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

/// The answer of a second broadcast that every node refused, for a transaction the nodes have (`known`) or do not
/// have.
fn refused(known: bool) -> RecordedRebroadcast {
    RecordedRebroadcast::Refused {
        text: "every asked node refused the transaction".to_owned(),
        known_to_server: known,
    }
}

/// The answer of a second broadcast that every node refused when the read of the state could not decide.
fn state_not_read() -> RecordedRebroadcast {
    RecordedRebroadcast::Unknown(
        "every asked node refused the transaction, and the state of the transaction could not be read".to_owned(),
    )
}

/// The answer of a second broadcast in which a node gave no answer about the transaction.
fn not_every_node_answered() -> RecordedRebroadcast {
    RecordedRebroadcast::Unknown("not every asked node answered".to_owned())
}

/// Asserts that no look was started for the coins of `cases`, each with what its nodes had received when its second
/// broadcast was over ([`Fixture::seen`]). The looks of these coins would make their asks at once.
fn assert_no_look_was_started(cases: &[(Fixture, (Vec<usize>, Vec<usize>))]) {
    for (fx, _) in cases {
        assert_eq!(fx.hashes_kept(), 0, "a hash was kept although no look may start");
    }
    std::thread::sleep(PAST_THE_START_OF_A_LOOK);
    for (fx, seen) in cases {
        assert_eq!(&fx.seen(), seen, "a request of a look reached a node");
        assert_eq!(fx.looks(), Some(0), "a task was bound to the coin instance");
        assert_eq!(fx.hashes_kept(), 0, "a hash was kept although no look may start");
    }
}

/// T69 item 7: a second broadcast that a node takes starts one look. The first node accepts the bytes and returns
/// the transaction; the second one returns it from the third ask on. The first ask is the one of the look at the
/// nonce before the second broadcast. So the look after the broadcast sees one host at its first ask, sends the same
/// bytes again, and ends at its second ask. The answer and the record of the nonce are those of item 3.
#[test]
fn a_second_broadcast_that_a_node_takes_starts_one_look() {
    for kind in KINDS {
        let scripts = [
            (A, Takes::Accepts, Returns::NotMined),
            (B, Takes::Limits, Returns::NotMinedFromTheThirdAsk),
        ];
        let fx = Fixture::registered(kind, &scripts, PACE);
        assert!(fx.coin.has_look_after_send(), "the coin of the test has no look");
        let recorded = fx.recorded(State::Gone);
        let signatures = count_signatures();

        assert_eq!(fx.rebroadcast(&recorded.tx_hex()), RecordedRebroadcast::Accepted);
        assert_eq!(fx.hashes_kept(), 1, "the hash of the recorded transaction was not kept");
        assert!(
            comes(|| fx.asks() == [3, 3] && fx.looks() == Some(0)),
            "the look did not end at its second ask"
        );
        // The second broadcast and the one of the look each end when the first node accepts, so the first node got
        // both and the second node at most both.
        let broadcasts = fx.broadcasts();
        assert_eq!(broadcasts[0], 2, "the look did not send the transaction once more");
        assert!(broadcasts[1] <= 2, "the second node was sent the transaction too often");
        let accepted = fx.world.accepted.lock().unwrap().clone();
        assert_eq!(
            accepted.map(|accepted| accepted.tx_hex()),
            Some(recorded.tx_hex()),
            "the look sent other bytes than the recorded ones"
        );
        assert_eq!(signatures.load(AtomicOrd::SeqCst), 0, "a transaction was signed");
        assert_eq!(
            fx.recorded_nonce(),
            Some(recorded.nonce),
            "the nonce of the transaction a node took is not recorded"
        );
        assert_eq!(fx.state_reads(), 0, "the state of an accepted transaction was read");
    }
}

/// T69 item 7: a second broadcast that a node answers with "already known" starts the look too. Both nodes return
/// the transaction, so the look ends at its first ask without a broadcast of its own. Each node is asked once more
/// before the broadcast, by the look at the nonce.
#[test]
fn a_second_broadcast_that_a_node_already_has_starts_the_look() {
    for kind in KINDS {
        let scripts = [
            (A, Takes::AlreadyHas, Returns::NotMined),
            (B, Takes::AlreadyHas, Returns::NotMined),
        ];
        let fx = Fixture::registered(kind, &scripts, PACE);
        let recorded = fx.recorded(State::Gone);

        assert_eq!(fx.rebroadcast(&recorded.tx_hex()), RecordedRebroadcast::Accepted);
        assert_eq!(fx.hashes_kept(), 1, "the hash of the recorded transaction was not kept");
        assert!(
            comes(|| fx.asks() == [2, 2] && fx.looks() == Some(0)),
            "the look did not end at its first ask"
        );
        // The second broadcast ends at the first answer, and the look made none.
        let broadcasts = fx.broadcasts();
        assert!(
            broadcasts.iter().sum::<usize>() >= 1 && broadcasts.iter().all(|sent| *sent <= 1),
            "the look broadcast the transaction again"
        );
        assert_eq!(
            fx.recorded_nonce(),
            Some(recorded.nonce),
            "the nonce of the transaction a node already has is not recorded"
        );
        assert_eq!(fx.state_reads(), 0, "the state of a transaction a node has was read");
    }
}

/// T69 item 7: when every node refuses the bytes and a node returns the transaction not mined, the look starts and
/// the answer is the one of item 3. The look sees one host at its first ask and sends the same bytes again; every
/// node refuses them, which ends the look. Each node is asked once more before the second broadcast, by the look at
/// the nonce.
#[test]
fn a_refused_second_broadcast_of_a_transaction_that_is_not_mined_starts_the_look() {
    for kind in KINDS {
        let scripts = [
            (A, Takes::Refuses, Returns::NotMined),
            (B, Takes::Refuses, Returns::NotMinedFromTheThirdAsk),
        ];
        let fx = Fixture::registered(kind, &scripts, PACE);
        let recorded = fx.recorded(State::Returned);
        let signatures = count_signatures();

        assert_eq!(fx.rebroadcast(&recorded.tx_hex()), refused(true));
        assert_eq!(fx.hashes_kept(), 1, "the hash of the recorded transaction was not kept");
        assert!(
            comes(|| fx.asks() == [2, 2] && fx.broadcasts() == [2, 2] && fx.looks() == Some(0)),
            "the look did not ask every node once and send the transaction once more"
        );
        assert_eq!(signatures.load(AtomicOrd::SeqCst), 0, "a transaction was signed");
        assert_eq!(
            fx.recorded_nonce(),
            None,
            "a nonce is recorded for a refused transaction"
        );
    }
}

/// T69 item 7: when every node refuses the bytes and the transaction is mined and succeeded, no look starts,
/// although the answer is the one of a transaction that is not mined.
#[test]
fn a_refused_second_broadcast_of_a_transaction_that_is_mined_and_succeeded_starts_no_look() {
    let mut cases = Vec::new();
    for kind in KINDS {
        let scripts = [
            (A, Takes::Refuses, Returns::NotMined),
            (B, Takes::Refuses, Returns::NotMined),
        ];
        let fx = Fixture::registered(kind, &scripts, AT_ONCE);
        let recorded = fx.recorded(State::MinedSucceeded);

        assert_eq!(fx.rebroadcast(&recorded.tx_hex()), refused(true));
        let seen = fx.seen();
        cases.push((fx, seen));
    }
    assert_no_look_was_started(&cases);
}

/// T69 item 7: every other end of a second broadcast starts no look: every node refuses the bytes and the
/// transaction is mined and failed, gone or not taken, or the read cannot decide; a node gives no answer about the
/// transaction; the bytes are not a transaction of the coin's own address. The answers are those of item 3.
#[test]
fn every_other_end_of_a_second_broadcast_starts_no_look() {
    let mut cases = Vec::new();
    let refusals = [
        (State::MinedFailed, refused(false)),
        (State::Gone, refused(false)),
        (State::NotTaken, refused(false)),
        (State::ReadFails, state_not_read()),
        (State::ReturnedByTheListOnly, state_not_read()),
    ];
    for (state, answer) in refusals {
        for kind in KINDS {
            // What the read asked the nodes of the list is part of what they had received when the call was over.
            let fx = Fixture::registered_on(kind, 2, Takes::Refuses, AT_ONCE);
            let recorded = fx.recorded(state);
            assert_eq!(fx.rebroadcast(&recorded.tx_hex()), answer);
            let seen = fx.seen();
            cases.push((fx, seen));
        }
    }
    for kind in KINDS {
        let scripts = [
            (A, Takes::Refuses, Returns::NotMined),
            (B, Takes::Limits, Returns::NotMined),
        ];
        let fx = Fixture::registered(kind, &scripts, AT_ONCE);
        let recorded = fx.recorded(State::Returned);
        assert_eq!(fx.rebroadcast(&recorded.tx_hex()), not_every_node_answered());
        let seen = fx.seen();
        cases.push((fx, seen));

        let fx = Fixture::registered_on(kind, 2, Takes::Accepts, AT_ONCE);
        let foreign = fx.signed_by_another_address();
        assert_eq!(
            fx.rebroadcast(&foreign.tx_hex()),
            RecordedRebroadcast::Unknown(
                "the recorded bytes are not a transaction that the address of the coin signed".to_owned()
            )
        );
        let seen = fx.seen();
        cases.push((fx, seen));
    }
    assert_no_look_was_started(&cases);
}

/// T69 item 7: a second broadcast of the same recorded transaction starts no second look, whether the first one
/// started the look because a node has the transaction or because the read found it not mined. The first ask of a
/// look is an hour ahead, so a look that was started stays bound to the coin instance while the test runs. Another
/// recorded transaction starts a look of its own.
#[test]
fn a_second_broadcast_of_the_same_recorded_transaction_starts_no_second_look() {
    let ends = [
        (Takes::AlreadyHas, State::Gone, RecordedRebroadcast::Accepted),
        (Takes::Refuses, State::Returned, refused(true)),
    ];
    let mut cases = Vec::new();
    for (takes, state, answer) in ends {
        for kind in KINDS {
            let fx = Fixture::registered_on(kind, 2, takes, NOT_IN_THIS_TEST);
            let recorded = fx.recorded(state);

            assert_eq!(fx.rebroadcast(&recorded.tx_hex()), answer);
            assert_eq!(fx.hashes_kept(), 1, "the first broadcast kept no hash");
            assert!(comes(|| fx.looks() == Some(1)), "the first broadcast started no look");
            assert_eq!(fx.rebroadcast(&recorded.tx_hex()), answer);
            assert_eq!(fx.hashes_kept(), 1, "the second broadcast kept a second hash");
            cases.push(fx);
        }
    }
    // A second look would be bound to the instance within milliseconds.
    std::thread::sleep(PAST_THE_START_OF_A_LOOK);
    for fx in &cases {
        assert_eq!(fx.looks(), Some(1), "the second broadcast started a second look");
        // Each of the two broadcasts asked every node once, by its look at the nonce.
        assert_eq!(fx.asks(), [2, 2], "an ask was made before its time");
    }

    // Another recorded transaction of the same coin has a look of its own. The nodes of the first case answer
    // that they have whatever they are sent.
    let fx = &cases[0];
    let other = fx.sign(pending_count() + 1, 0.into(), vec![1, 2, 3]);
    assert_eq!(fx.rebroadcast(&other.tx_hex()), RecordedRebroadcast::Accepted);
    assert_eq!(
        fx.hashes_kept(),
        2,
        "the hash of another recorded transaction was not kept"
    );
    assert!(
        comes(|| fx.looks() == Some(2)),
        "another recorded transaction started no look"
    );

    // Ends the looks that wait.
    for fx in cases {
        fx.end();
    }
}

/// T69 item 7: the answers of a second broadcast and the record of the nonce are those of item 3 in every row, on a
/// coin with a look (nodes of two hosts) and on a coin without one (nodes of one host), and only the coin with a
/// look starts one. The first ask of a look is an hour ahead, so no look makes a request while the test runs.
#[test]
fn the_answers_of_a_second_broadcast_are_the_same_with_and_without_a_look() {
    // What the nodes answer to the bytes, the state of the transaction, the answer, whether the nonce is recorded,
    // and whether a coin with a look starts one.
    let rows = [
        (Takes::Accepts, State::Gone, RecordedRebroadcast::Accepted, true, true),
        (
            Takes::AlreadyHas,
            State::Gone,
            RecordedRebroadcast::Accepted,
            true,
            true,
        ),
        (Takes::Refuses, State::Returned, refused(true), false, true),
        (Takes::Refuses, State::MinedSucceeded, refused(true), false, false),
        (Takes::Refuses, State::MinedFailed, refused(false), false, false),
        (Takes::Refuses, State::Gone, refused(false), false, false),
        (Takes::Refuses, State::NotTaken, refused(false), false, false),
        (Takes::Refuses, State::ReadFails, state_not_read(), false, false),
        (
            Takes::Refuses,
            State::ReturnedByTheListOnly,
            state_not_read(),
            false,
            false,
        ),
        (Takes::Limits, State::Returned, not_every_node_answered(), false, false),
    ];
    for (takes, state, answer, records_the_nonce, starts_a_look) in rows {
        for kind in KINDS {
            let with = Fixture::registered_on(kind, 2, takes, NOT_IN_THIS_TEST);
            let without = Fixture::registered_on(kind, 1, takes, NOT_IN_THIS_TEST);
            assert!(
                with.coin.has_look_after_send(),
                "the coin with nodes of two hosts has no look"
            );
            assert!(
                !without.coin.has_look_after_send(),
                "the coin with nodes of one host has a look"
            );
            let recorded = (with.recorded(state), without.recorded(state));

            let answers = (
                with.rebroadcast(&recorded.0.tx_hex()),
                without.rebroadcast(&recorded.1.tx_hex()),
            );
            assert_eq!(
                answers.0, answers.1,
                "the look changed the answer of a second broadcast"
            );
            assert_eq!(answers.0, answer, "the second broadcast has another answer");
            assert_eq!(
                with.recorded_nonce(),
                without.recorded_nonce(),
                "the look changed the record of the nonce"
            );
            assert_eq!(
                with.recorded_nonce(),
                records_the_nonce.then_some(recorded.0.nonce),
                "the record of the nonce is another one"
            );
            assert_eq!(without.hashes_kept(), 0, "the coin without a look kept a hash");
            if starts_a_look {
                assert_eq!(with.hashes_kept(), 1, "the coin with a look kept no hash");
                assert!(comes(|| with.looks() == Some(1)), "the coin with a look started none");
            } else {
                assert_eq!(with.hashes_kept(), 0, "the coin with a look started one");
            }
            // Ends a look that waits.
            with.end();
        }
    }
}

/// The coin types of the TRON family.
fn tron_family() -> [EthCoinType; 2] {
    [EthCoinType::Tron, EthCoinType::Trc20 {
        platform: "TRX".to_owned(),
        token_addr: Address::from_slice(&[0xab; 20]),
    }]
}

/// T69 item 4: an EVM coin and an ERC20 token answer that their legacy claim and refund are covered; a coin of the
/// TRON family answers that they are not.
#[test]
fn an_evm_coin_and_an_erc20_token_are_covered_and_a_coin_of_the_tron_family_is_not() {
    for kind in KINDS {
        let fx = Fixture::of_two(kind, Takes::Accepts);
        assert!(
            fx.coin.legacy_htlc_spend_is_covered(),
            "an EVM coin or an ERC20 token answers that it is not covered"
        );
    }
    for coin_type in tron_family() {
        let mut fx = Fixture::of_two(Kind::Coin, Takes::Accepts);
        Arc::get_mut(&mut fx.coin.0)
            .expect("the coin is not shared yet")
            .coin_type = coin_type;
        assert!(
            !fx.coin.legacy_htlc_spend_is_covered(),
            "a coin of the TRON family answers that it is covered"
        );
    }
}

/// A coin of the TRON family has no second broadcast: bytes that are not a TRON transaction get the unknown outcome
/// with a fixed text, and nothing is sent.
#[test]
fn a_coin_of_the_tron_family_broadcasts_no_recorded_bytes() {
    for coin_type in tron_family() {
        let mut fx = Fixture::of_two(Kind::Coin, Takes::Accepts);
        let signed_by_the_key = fx.recorded(State::Returned);
        Arc::get_mut(&mut fx.coin.0)
            .expect("the coin is not shared yet")
            .coin_type = coin_type;

        let tron_bytes = recorded_tron_bytes(common::now_ms() as i64);
        for bytes in [signed_by_the_key.tx_hex(), vec![0x0a, 0x02, 0x01, 0x02], tron_bytes] {
            assert_eq!(
                fx.rebroadcast(&bytes),
                RecordedRebroadcast::Unknown(
                    "a coin of the TRON family does not broadcast a recorded transaction; nothing was sent".to_owned()
                )
            );
        }
        assert_eq!(fx.broadcasts(), [0, 0], "bytes were sent to a node");
        assert_eq!(fx.recorded_nonce(), None, "a nonce is recorded");
    }
}

/// The bytes of a signed TRON transaction that expires at `expiration_ms`.
fn recorded_tron_bytes(expiration_ms: i64) -> Vec<u8> {
    use crate::eth::tron::proto::TransactionRaw;
    use crate::eth::tron::swap::TronSwapTx;

    let raw = TransactionRaw {
        expiration: expiration_ms,
        timestamp: expiration_ms - 60_000,
        ..Default::default()
    };
    TronSwapTx::new(raw, vec![7; 65]).to_bytes()
}

/// The recorded refund of a TRON coin blocks until its expiration plus the grace of 30 s plus the lag of 60 s, only
/// while that time is ahead and at most 180 s away; nothing is sent either way. Both edges of the end of the wait and
/// of the limit are pinned.
#[test]
fn a_recorded_tron_refund_blocks_until_its_expiration_plus_the_grace_and_the_lag() {
    let now: u64 = 1_700_000_000_000;
    for coin_type in tron_family() {
        let mut fx = Fixture::of_two(Kind::Coin, Takes::Accepts);
        Arc::get_mut(&mut fx.coin.0)
            .expect("the coin is not shared yet")
            .coin_type = coin_type;
        let blocks = |expiration_ms: u64| {
            fx.coin
                .recorded_refund_blocks_until_ms(&recorded_tron_bytes(expiration_ms as i64), now)
        };
        let lag_ms = 90_000;

        // The wait ends at expiration + 90 s: one millisecond before it blocks, at it nothing does.
        assert_eq!(blocks(now + 1 - lag_ms), Some(now + 1));
        assert_eq!(blocks(now - lag_ms), None);
        assert_eq!(blocks(now - lag_ms - 1_000), None);
        // The second that the refusal shows (rounded up) is never refused again.
        let until = now + 1_001;
        let shown_ms = until.div_ceil(1000) * 1000;
        assert_eq!(
            fx.coin
                .recorded_refund_blocks_until_ms(&recorded_tron_bytes(until as i64 - lag_ms as i64), shown_ms),
            None
        );
        // The limit: exactly 180 s left still waits, one millisecond more is a clock set back.
        assert_eq!(blocks(now + 180_000 - lag_ms), Some(now + 180_000));
        assert_eq!(blocks(now + 180_001 - lag_ms), None);
        // Bytes that are not a TRON transaction.
        assert_eq!(
            fx.coin.recorded_refund_blocks_until_ms(&[0x0a, 0x02, 0x01, 0x02], now),
            None
        );
        assert_eq!(fx.coin.recorded_refund_blocks_until_ms(&[], now), None);
        assert_eq!(fx.broadcasts(), [0, 0], "bytes were sent to a node");
    }
}

/// An EVM coin and an ERC20 token never hold a refund back, whatever the bytes.
#[test]
fn an_evm_coin_and_an_erc20_token_have_no_recorded_refund_wait() {
    let now: u64 = 1_700_000_000_000;
    for kind in KINDS {
        let fx = Fixture::of_two(kind, Takes::Accepts);
        let tron_bytes = recorded_tron_bytes(now as i64 + 60_000);
        assert_eq!(fx.coin.recorded_refund_blocks_until_ms(&tron_bytes, now), None);
        assert_eq!(fx.coin.recorded_refund_blocks_until_ms(&[1, 2, 3], now), None);
    }
}

/// T69 item 6: the bytes of a signed legacy transaction and of a signed type-2 transaction are read back as the
/// transaction with the same id and the same bytes.
#[test]
fn the_bytes_of_a_signed_legacy_and_of_a_signed_type_2_transaction_are_read_back_with_the_same_id() {
    let fx = Fixture::of_two(Kind::Coin, Takes::Accepts);
    let legacy = fx.sign(pending_count(), 1_000.into(), vec![1, 2, 3]);
    assert!(
        matches!(legacy.kind, TxKind::Legacy { .. }),
        "the legacy transaction of the test is not one"
    );

    // A coin whose chain allows type-2 transactions; no request of it reaches a node.
    let token_addr = Address::from_str(TOKEN_ADDR).unwrap();
    let (_ctx, typed_coin) = polygon_token(MAIN, SwapGasFeePolicy::Medium, token_addr);
    let typed = typed_coin
        .sign_eip1559_tx_for_send(Eip1559Transaction {
            chain_id: typed_coin.chain_id.expect("the coin of the test has no chain id"),
            nonce: pending_count().into(),
            max_priority_fee_per_gas: 1_000_000_000u64.into(),
            max_fee_per_gas: 3_000_000_000u64.into(),
            gas: 200_000.into(),
            action: Action::Call(typed_coin.swap_contract_address),
            value: 0.into(),
            data: vec![1, 2, 3],
        })
        .unwrap();
    assert!(
        matches!(&typed.kind, TxKind::Typed(of_type) if of_type.tx_type == 2),
        "the type-2 transaction of the test is not one"
    );

    for (coin, signed) in [(&fx.coin, legacy), (&typed_coin, typed)] {
        let bytes = signed.tx_hex();
        let Ok(read) = coin.tx_enum_from_bytes(&bytes) else {
            panic!("the bytes of a signed transaction were not read back");
        };
        let TransactionEnum::SignedEthTx(read) = read else {
            panic!("the bytes were read back as a transaction of another family");
        };
        assert_eq!(
            read.tx_hash(),
            signed.tx_hash(),
            "the transaction read back has another id"
        );
        assert_eq!(read.tx_hex(), bytes, "the transaction read back has other bytes");
        assert_eq!(
            read.sender(),
            signed.sender(),
            "the transaction read back has another signer"
        );
        assert_eq!(read.nonce, signed.nonce, "the transaction read back has another nonce");
    }
}

/// CRD ch.51 R27a item 3: the EVM sends of a version-two swap that spend or refund a swap payment, over the same stub
/// nodes.
mod v2_swap_send;
