//! EVM coins and ERC20 tokens in the recovery record of a legacy swap (CRD ch.51 §51.6J, status note of 2026-12-14;
//! T69).
//!
//! Every node is played by the stub sender of the transport tests, so nothing reaches a network or a socket. Each
//! node of the coin's list has its own script: what it answers when it is sent a transaction. The failover provider
//! answers the fee reads of a send, the state of the swap contract, and the reads of the state of the recorded
//! transaction of a test.
//!
//! No test rests on a margin of real time: every stub node answers at once, and a test reads what was handed over,
//! what the nodes received and what the coin recorded after the call it made has ended. One wait remains, after
//! which a task must still be absent ([`PAST_THE_START_OF_A_LOOK`]); a slow host cannot make that test fail.
//!
//! The module is a child of `scripted_node_ports` because the `eth-scripted-node` cell of the test workflow
//! selects the tests of `coins` by that path.

use super::super::swap_send_path_wire_form::polygon_token;
use super::*;
use crate::broadcast_watch::{watch_broadcasts, BroadcastOutcome, RecordedRebroadcast, Recorder};
use crate::eth::alloy_compat::provider::provider_from_transport;
use crate::eth::alloy_compat::transport::test_support::*;
use crate::{FailedBroadcastKind, TransactionErr};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrd};
use std::time::Duration;

const A: &str = "http://a.example:8545";
const B: &str = "http://b.example:8545";
const MAIN: &str = "http://main.example:8545";

/// The per-request bound of a stub transport. No stub node of this module leaves a request without an answer, so
/// the bound is never the way a request ends.
const NODE_BOUND_S: f64 = 3_600.;

/// The pending nonce every node reports until a node has accepted a transaction.
const NONCE: u64 = 7;

/// The block the failover provider names for a transaction it returns.
const MINED_IN: u64 = 90;

/// How long a test waits for a task that must not be started. A slow host cannot make such a test fail.
const PAST_THE_START_OF_A_LOOK: Duration = Duration::from_millis(1_000);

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

/// What a node of the coin's list with the script `takes` answers to `call`.
fn node_answer(call: &Call, takes: Takes, world: &World) -> Reply {
    match call.method.as_str() {
        // The pending nonce moves once a node accepted a transaction.
        "eth_getTransactionCount" => {
            let nonce = if world.accepted.lock().unwrap().is_some() {
                NONCE + 1
            } else {
                NONCE
            };
            Reply::Body(result_body(&call.request, &format!(r#""{nonce:#x}""#)))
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
        // A node of the list returns only the recorded transaction of a test whose state says so.
        "eth_getTransactionByHash" => {
            let returned = match &*world.recorded.lock().unwrap() {
                Some((tx, State::ReturnedByTheListOnly))
                    if call.request["params"][0] == json!(format!("{:#x}", tx.tx_hash())) =>
                {
                    rpc_tx(tx, MINED_IN).to_string()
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
    /// registered, so a send of it starts no look.
    fn new(kind: Kind, scripts: &[(&'static str, Takes)]) -> Fixture {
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
        let urls: Vec<String> = scripts.iter().map(|(url, _)| (*url).to_owned()).collect();
        let mut instances = Vec::new();
        let mut nodes = Vec::new();
        for (node, (url, takes)) in crate::node_url::listed_nodes(ticker, urls)
            .into_iter()
            .zip(scripts.iter().copied())
        {
            let node_world = world.clone();
            let (transport, sender) = stub_transport_of_nodes(vec![node], NODE_BOUND_S, vec![], move |call| {
                node_answer(call, takes, &node_world)
            });
            instances.push(Web3Instance {
                url: url.to_owned(),
                web3: provider_from_transport(transport),
                is_parity: false,
            });
            nodes.push(sender);
        }
        let main_world = world.clone();
        let (main_provider, main) = stub_provider(&[MAIN], NODE_BOUND_S, move |call| main_answer(call, &main_world));
        let (ctx, coin) = eth_coin_for_test_with_providers(
            coin_type,
            main_provider,
            instances,
            None,
            mm2_net_config::SUPPORTED_NETIDS[0],
            18,
        );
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
        rlp::encode(&self.sign(NONCE - 1, value, data)).to_vec()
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

    /// A transaction with the nonce [`NONCE`] that the coin's own address signed, as the recorded transaction of
    /// the test: the reads of its state are answered `state`.
    fn recorded(&self, state: State) -> SignedEthTx {
        let tx = self.sign(NONCE, 0.into(), vec![1, 2, 3]);
        *self.world.recorded.lock().unwrap() = Some((tx.clone(), state));
        tx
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
                        Some(NONCE.into()),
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
        let other_key = Secret::from_str("4646464646464646464646464646464646464646464646464646464646464646").unwrap();
        let foreign = UnSignedEthTx {
            nonce: NONCE.into(),
            value: 0.into(),
            action: Action::Call(fx.coin.swap_contract_address),
            data: vec![1, 2, 3],
            gas: 200_000.into(),
            gas_price: 1_000_000_000u64.into(),
        }
        .sign(&other_key, None);
        assert_ne!(foreign.sender(), fx.coin.my_address, "the other key is the coin's key");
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

/// T69 item 3: a second broadcast that a node takes starts no look after the send. The coin is the registered
/// instance of its ticker and has nodes of two hosts, so a send of it would start one.
#[test]
fn a_second_broadcast_that_a_node_takes_starts_no_look() {
    let fx = Fixture::of_two(Kind::Coin, Takes::Accepts);
    assert!(fx.coin.has_look_after_send(), "the coin of the test has no look");
    let coins_ctx = CoinsContext::from_ctx(&fx.ctx).unwrap();
    block_on(coins_ctx.add_coin(fx.coin.clone().into())).unwrap();
    let recorded = fx.recorded(State::Gone);
    let bound_tasks = || block_on(coins_ctx.coin_work(fx.coin.ticker())).map(|work| work.len());

    assert_eq!(fx.rebroadcast(&recorded.tx_hex()), RecordedRebroadcast::Accepted);
    std::thread::sleep(PAST_THE_START_OF_A_LOOK);
    assert_eq!(bound_tasks(), Some(0), "a task was bound to the coin instance");
    assert_eq!(
        requests_of(&fx.nodes, "eth_getTransactionByHash"),
        [0, 0],
        "a request of a look reached a node"
    );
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

/// A coin of the TRON family has no second broadcast: the op answers the unknown outcome with a fixed text and
/// sends nothing, whatever the bytes are.
#[test]
fn a_coin_of_the_tron_family_broadcasts_no_recorded_bytes() {
    for coin_type in tron_family() {
        let mut fx = Fixture::of_two(Kind::Coin, Takes::Accepts);
        let signed_by_the_key = fx.recorded(State::Returned);
        Arc::get_mut(&mut fx.coin.0)
            .expect("the coin is not shared yet")
            .coin_type = coin_type;

        for bytes in [signed_by_the_key.tx_hex(), vec![0x0a, 0x02, 0x01, 0x02]] {
            assert_eq!(
                fx.rebroadcast(&bytes),
                RecordedRebroadcast::Unknown(
                    "a coin of the TRON family does not broadcast a recorded transaction".to_owned()
                )
            );
        }
        assert_eq!(fx.broadcasts(), [0, 0], "bytes were sent to a node");
        assert_eq!(fx.recorded_nonce(), None, "a nonce is recorded");
    }
}

/// T69 item 6: the bytes of a signed legacy transaction and of a signed type-2 transaction are read back as the
/// transaction with the same id and the same bytes.
#[test]
fn the_bytes_of_a_signed_legacy_and_of_a_signed_type_2_transaction_are_read_back_with_the_same_id() {
    let fx = Fixture::of_two(Kind::Coin, Takes::Accepts);
    let legacy = fx.sign(NONCE, 1_000.into(), vec![1, 2, 3]);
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
            nonce: NONCE.into(),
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
