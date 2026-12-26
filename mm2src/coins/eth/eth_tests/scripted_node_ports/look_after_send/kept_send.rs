//! The look for a kept transaction that a node holds (CRD ch.35, status note of 2026-12-14 after R35.1.12; T35.42).
//!
//! A send that ended with an error kept its signed transaction and started no look. The tests call the three swap
//! ops a swap follows such a transaction with: the second broadcast of the payment call, the second broadcast of a
//! kept transaction, and the read of a kept transaction. The nodes of the coin are the scripted nodes of the parent
//! module; the failover provider of the coin answers the read.
//!
//! A look that was started shows in two ways that do not depend on the host: the hash is kept by the coin instance,
//! and a look whose first ask is an hour ahead stays bound to the registered instance. No test rests on a margin of
//! real time. A test that shows that no look was started checks at once that no hash was kept, and then waits
//! [`PAST_THE_LAST_ASK`], after which the nodes must have received no request of a look that would make its asks at
//! once; a slow host cannot make such a test fail.

use super::*;
use crate::eth::eth_look_after_send::{KeptSendLooks, KEPT_SEND_LOOKS_CAP};
use crate::{KeptTransactionKind, KeptTransactionState, PaymentRebroadcast};

/// The time lock of the swap whose payment call the tests keep.
const TIME_LOCK: u32 = 1_700_000_000;

/// The nonce of the kept transaction. The stub nodes report 7 as the signer's transaction count while no node
/// accepted a transaction.
const KEPT_NONCE: u64 = 7;

/// The block the failover provider reports a mined transaction in.
const MINED_IN: u64 = 90;

fn secret_hash() -> Vec<u8> { vec![0x5a; 20] }

/// What the failover provider of the coin shows of the kept transaction.
#[derive(Clone, Copy)]
enum Reads {
    /// It returns the transaction and has no receipt of it.
    NotMined,
    /// It returns the transaction and a receipt with the status of a success.
    MinedSucceeded,
    /// It returns the transaction and a receipt with the status of a failure.
    MinedFailed,
    /// It does not return the transaction, and the signer's transaction count is above the transaction's nonce.
    NonceUsed,
    /// It does not return the transaction, and the signer's transaction count is the transaction's nonce.
    NotTaken,
    /// The request for the transaction fails.
    Fails,
}

/// One of the two swap ops that broadcast a kept transaction again.
#[derive(Clone, Copy)]
enum Op {
    /// `rebroadcast_payment_after_failed_send`.
    Payment,
    /// `rebroadcast_kept_transaction`.
    Kept,
}

/// The `eth_getTransactionReceipt` result of the legacy transaction `tx`, mined in [`MINED_IN`].
fn node_receipt(tx: &SignedEthTx, succeeded: bool) -> Json {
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

/// What the failover provider answers to `call` when it shows `reads` of the transaction `kept`.
fn failover_answer(call: &Call, reads: Reads, kept: &Mutex<Option<SignedEthTx>>) -> Reply {
    let kept = kept.lock().unwrap().clone();
    let kept = kept.expect("the failover provider was asked before the test kept a transaction");
    let result = |text: String| Reply::Body(result_body(&call.request, &text));
    match call.method.as_str() {
        "eth_getTransactionByHash" => match reads {
            Reads::NotMined => result(node_tx(&kept, None).to_string()),
            Reads::MinedSucceeded | Reads::MinedFailed => result(node_tx(&kept, Some(MINED_IN)).to_string()),
            Reads::NonceUsed | Reads::NotTaken => result("null".to_owned()),
            Reads::Fails => Reply::Fail("connection refused".to_owned()),
        },
        "eth_getTransactionReceipt" => match reads {
            Reads::NotMined => result("null".to_owned()),
            Reads::MinedSucceeded => result(node_receipt(&kept, true).to_string()),
            Reads::MinedFailed => result(node_receipt(&kept, false).to_string()),
            Reads::NonceUsed | Reads::NotTaken | Reads::Fails => {
                panic!("the receipt of a transaction the provider does not return was asked for")
            },
        },
        "eth_getTransactionCount" => {
            let count = if matches!(reads, Reads::NonceUsed) {
                KEPT_NONCE + 1
            } else {
                KEPT_NONCE
            };
            result(format!(r#""{count:#x}""#))
        },
        _ => panic!("the failover provider was asked a method it does not serve"),
    }
}

/// The payment call of the swap of the tests, signed by `coin` with the nonce `nonce`.
fn payment_call(coin: &EthCoin, nonce: u64) -> SignedEthTx {
    let data = SWAP_CONTRACT
        .function("ethPayment")
        .unwrap()
        .encode_input(&[
            Token::FixedBytes(coin.etomic_swap_id(TIME_LOCK, &secret_hash())),
            Token::Address(coin.my_address),
            Token::FixedBytes(secret_hash()),
            Token::Uint(U256::from(TIME_LOCK)),
        ])
        .unwrap();
    coin.sign_tx_for_send(UnSignedEthTx {
        nonce: nonce.into(),
        value: 1_000.into(),
        action: Action::Call(coin.swap_contract_address),
        data,
        gas: 200_000.into(),
        gas_price: 1_000_000_000u64.into(),
    })
    .unwrap()
}

/// A registered coin over scripted nodes, and the transaction a failed send of it kept.
struct Kept {
    ctx: MmArc,
    coin: EthCoin,
    coins_ctx: Arc<CoinsContext>,
    nodes: Nodes,
    /// The kept transaction: the payment call of the swap of the tests, which no node knows yet.
    tx: SignedEthTx,
}

impl Kept {
    /// A coin with the ticker `ticker` over nodes with the scripts `scripts`, registered as the instance of its
    /// ticker. Its failover provider shows `reads` of the kept transaction, and its looks for kept transactions make
    /// their asks at `asks_after_s`.
    fn new(ticker: &str, scripts: Vec<NodeScript>, reads: Reads, asks_after_s: [f64; 3]) -> Kept {
        let nodes = Nodes::new(ticker, scripts);
        let shown: Arc<Mutex<Option<SignedEthTx>>> = Arc::default();
        let of_failover = shown.clone();
        let (failover, _failover_sender) = stub_provider(&[MAIN], NODE_BOUND_S, move |call| {
            failover_answer(call, reads, &of_failover)
        });
        let (ctx, mut coin) = eth_coin_for_test_with_providers(
            EthCoinType::Eth,
            failover,
            nodes.instances.clone(),
            None,
            mm2_net_config::SUPPORTED_NETIDS[0],
            18,
        );
        {
            let coin = Arc::get_mut(&mut coin.0).expect("the coin is not shared yet");
            coin.ticker = ticker.to_owned();
            coin.kept_send_looks = KeptSendLooks::with_asks_after_s(asks_after_s);
        }
        let coins_ctx = register(&ctx, &coin);
        let tx = payment_call(&coin, KEPT_NONCE);
        *shown.lock().unwrap() = Some(tx.clone());
        Kept {
            ctx,
            coin,
            coins_ctx,
            nodes,
            tx,
        }
    }

    /// A coin whose two nodes, on two hosts, both show `shows` to every ask and answer `takes` to a sent
    /// transaction.
    fn of_two_hosts(ticker: &str, shows: Shows, takes: Takes, reads: Reads, asks_after_s: [f64; 3]) -> Kept {
        let scripts = vec![(A, vec![shows], takes), (B, vec![shows], takes)];
        Kept::new(ticker, scripts, reads, asks_after_s)
    }

    /// As [`Kept::of_two_hosts`], with both nodes on one host: a coin without a look.
    fn of_one_host(ticker: &str, shows: Shows, takes: Takes, reads: Reads, asks_after_s: [f64; 3]) -> Kept {
        let scripts = vec![(A, vec![shows], takes), (A2, vec![shows], takes)];
        Kept::new(ticker, scripts, reads, asks_after_s)
    }

    /// The nodes know the kept transaction: a node whose script returns a transaction returns this one.
    fn known_to_the_nodes(self) -> Kept {
        *self.nodes.known.lock().unwrap() = Some(self.tx.clone());
        self
    }

    /// The second broadcast of `tx` through the swap op `op`.
    fn broadcast_again(&self, op: Op, tx: &SignedEthTx) -> Option<PaymentRebroadcast> {
        let tx: TransactionEnum = tx.clone().into();
        match op {
            Op::Payment => {
                let contract = Some(self.coin.swap_contract_address.as_bytes().to_vec().into());
                block_on(
                    self.coin
                        .rebroadcast_payment_after_failed_send(&tx, TIME_LOCK, &secret_hash(), &contract),
                )
            },
            Op::Kept => {
                let kind = KeptTransactionKind::ClaimOrRefund;
                block_on(self.coin.rebroadcast_kept_transaction(&tx, kind))
            },
        }
    }

    /// The read of the kept transaction through the swap op.
    fn read(&self) -> Result<KeptTransactionState, String> {
        let read = self
            .coin
            .read_kept_transaction(&self.tx.clone().into())
            .expect("the coin has no read for a transaction it signed");
        block_on(read.compat())
    }

    /// How many looks are bound to the registered instance of the coin now.
    fn looks(&self) -> Option<usize> { bound_tasks(&self.coins_ctx, self.coin.ticker()) }

    /// How many hashes the coin instance keeps of the kept transactions it started a look for.
    fn hashes_kept(&self) -> usize { self.coin.kept_send_looks.kept() }

    /// The requests of a look that each node received so far: the asks and the sent transactions.
    fn seen(&self) -> (Vec<usize>, Vec<usize>) { (self.nodes.asks(), self.nodes.broadcasts()) }

    /// The nonce the record of accepted broadcasts holds for the coin's address.
    fn recorded_nonce(&self) -> Option<U256> {
        self.coins_ctx
            .evm_accepted_nonces
            .recorded(&self.coin.nonce_chain(), self.coin.my_address)
    }

    /// Removes the instance of the coin, which ends a look that waits.
    fn end(self) { block_on(crate::disable_coin(&self.ctx, self.coin.ticker())).unwrap(); }
}

/// Asserts that no look was started for the coins of `cases`, each with what its nodes had received when its
/// events were over ([`Kept::seen`]). The looks of these coins would make their asks at once.
fn assert_no_look_was_started(cases: &[(Kept, (Vec<usize>, Vec<usize>))]) {
    for (fx, _) in cases {
        assert_eq!(fx.hashes_kept(), 0, "a hash was kept although no look may start");
    }
    std::thread::sleep(PAST_THE_LAST_ASK);
    for (fx, seen) in cases {
        assert_eq!(&fx.seen(), seen, "a request of a look reached a node");
        assert_eq!(fx.looks(), Some(0), "a task was bound to the coin instance");
        assert_eq!(fx.hashes_kept(), 0, "a hash was kept although no look may start");
    }
}

/// A second broadcast through `op` that a node takes starts one look for the kept transaction. The first node
/// accepts a sent transaction and returns it from then on; the second one returns it from the third ask on. The
/// first ask is the one of the look at the nonce before the second broadcast. So the look after the broadcast sees one
/// host at its first ask, sends the same bytes again, and ends at its second ask.
fn a_broadcast_that_a_node_takes_starts_one_look(ticker: &str, op: Op) {
    let capturing = install_log_capture();
    let scripts = vec![
        (A, vec![Shows::Pending], Takes::Accepts),
        (B, vec![Shows::Nothing, Shows::Nothing, Shows::Pending], Takes::Limits),
    ];
    let fx = Kept::new(ticker, scripts, Reads::NotMined, PACE);
    let (hash, raw) = (fx.tx.tx_hash(), rlp::encode(&fx.tx).to_vec());

    assert_eq!(
        fx.broadcast_again(op, &fx.tx),
        Some(PaymentRebroadcast::Held),
        "the second broadcast that a node took has another answer"
    );
    assert_eq!(fx.hashes_kept(), 1, "the hash of the kept transaction was not kept");
    assert!(
        comes(|| fx.nodes.asks() == [3, 3] && fx.looks() == Some(0)),
        "the look did not end at its second ask"
    );
    // The broadcast of the swap op and the one of the look each end when the first node accepts, so the first node
    // got both and the second node at most both.
    let broadcasts = fx.nodes.broadcasts();
    assert_eq!(broadcasts[0], 2, "the look did not send the transaction once more");
    assert!(broadcasts[1] <= 2, "the second node was sent the transaction too often");
    let accepted_last = fx
        .nodes
        .known
        .lock()
        .unwrap()
        .as_ref()
        .map(|tx| rlp::encode(tx).to_vec());
    assert_eq!(accepted_last, Some(raw), "the look sent other bytes");
    assert_eq!(
        fx.recorded_nonce(),
        Some(KEPT_NONCE.into()),
        "the nonce was not recorded"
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
    assert!(
        lines_at("DEBUG", ticker).contains(&end_line(ticker, hash, "nodes of two or more hosts return it")),
        "the end of the look has no DEBUG line"
    );
}

#[test]
fn a_second_broadcast_of_the_payment_that_a_node_takes_starts_one_look() {
    a_broadcast_that_a_node_takes_starts_one_look("TKEPTTAKENPAY", Op::Payment);
}

#[test]
fn a_second_broadcast_of_a_kept_transaction_that_a_node_takes_starts_one_look() {
    a_broadcast_that_a_node_takes_starts_one_look("TKEPTTAKENKEPT", Op::Kept);
}

/// A second broadcast that a node answers with "already known" starts the look too. Both nodes return the
/// transaction, so the look ends at its first ask without a broadcast of its own. Each node is asked once more before
/// the broadcast, by the look at the nonce.
#[test]
fn a_second_broadcast_that_a_node_answers_with_already_known_starts_the_look() {
    let capturing = install_log_capture();
    for (ticker, op) in [("TKEPTKNOWNPAY", Op::Payment), ("TKEPTKNOWNKEPT", Op::Kept)] {
        let fx =
            Kept::of_two_hosts(ticker, Shows::Pending, Takes::AlreadyHas, Reads::NotMined, PACE).known_to_the_nodes();

        assert_eq!(
            fx.broadcast_again(op, &fx.tx),
            Some(PaymentRebroadcast::Held),
            "the second broadcast that a node already has has another answer"
        );
        assert_eq!(fx.hashes_kept(), 1, "the hash of the kept transaction was not kept");
        assert!(
            comes(|| fx.nodes.asks() == [2, 2] && fx.looks() == Some(0)),
            "the look did not end at its first ask"
        );
        // The broadcast of the swap op ends at the first answer, and the look made none.
        let broadcasts = fx.nodes.broadcasts();
        assert!(
            broadcasts.iter().sum::<usize>() >= 1 && broadcasts.iter().all(|sent| *sent <= 1),
            "the look broadcast the transaction again"
        );
        if !capturing {
            continue;
        }
        assert!(lines_at("INFO", ticker).is_empty(), "an INFO line without a broadcast");
        assert!(
            lines_at("DEBUG", ticker).contains(&end_line(
                ticker,
                fx.tx.tx_hash(),
                "nodes of two or more hosts return it"
            )),
            "the end of the look has no DEBUG line"
        );
    }
}

/// A read that finds the transaction returned by a node and not mined starts the look. The first node returns the
/// transaction and accepts a sent one; the second one returns it from the second ask on.
#[test]
fn a_read_that_finds_the_transaction_not_mined_starts_the_look() {
    let capturing = install_log_capture();
    let ticker = "TKEPTREADPENDING";
    let scripts = vec![
        (A, vec![Shows::Pending], Takes::Accepts),
        (B, vec![Shows::Nothing, Shows::Pending], Takes::Limits),
    ];
    let fx = Kept::new(ticker, scripts, Reads::NotMined, PACE).known_to_the_nodes();
    let (hash, raw) = (fx.tx.tx_hash(), rlp::encode(&fx.tx).to_vec());

    assert_eq!(
        fx.read(),
        Ok(KeptTransactionState::Held),
        "the read of a transaction that is not mined has another answer"
    );
    assert_eq!(fx.hashes_kept(), 1, "the hash of the kept transaction was not kept");
    assert!(
        comes(|| fx.nodes.asks() == [2, 2] && fx.looks() == Some(0)),
        "the look did not end at its second ask"
    );
    let broadcasts = fx.nodes.broadcasts();
    assert_eq!(broadcasts[0], 1, "the look did not send the transaction once");
    assert!(broadcasts[1] <= 1, "the second node was sent the transaction too often");
    let accepted_last = fx
        .nodes
        .known
        .lock()
        .unwrap()
        .as_ref()
        .map(|tx| rlp::encode(tx).to_vec());
    assert_eq!(accepted_last, Some(raw), "the look sent other bytes");
    assert_eq!(fx.recorded_nonce(), None, "a read recorded a nonce");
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

/// A read that finds the transaction mined and succeeded starts no look, although its answer is the one of a
/// transaction that is not mined.
#[test]
fn a_read_that_finds_the_transaction_mined_and_succeeded_starts_no_look() {
    let fx = Kept::of_two_hosts(
        "TKEPTREADMINED",
        Shows::Pending,
        Takes::Accepts,
        Reads::MinedSucceeded,
        AT_ONCE,
    )
    .known_to_the_nodes();

    assert_eq!(
        fx.read(),
        Ok(KeptTransactionState::Held),
        "the read of a transaction that is mined and succeeded has another answer"
    );
    let seen = fx.seen();
    assert_no_look_was_started(&[(fx, seen)]);
}

/// A read with any other answer starts no look: mined and failed, the nonce used, not taken, and a read that
/// failed. The last two are undetermined.
#[test]
fn a_read_with_another_answer_starts_no_look() {
    let mut cases = Vec::new();

    let fx = Kept::of_two_hosts(
        "TKEPTREADFAILED",
        Shows::Pending,
        Takes::Accepts,
        Reads::MinedFailed,
        AT_ONCE,
    )
    .known_to_the_nodes();
    assert_eq!(
        fx.read(),
        Ok(KeptTransactionState::MinedFailed),
        "the read of a transaction that is mined and failed has another answer"
    );
    let seen = fx.seen();
    cases.push((fx, seen));

    // No node knows the transaction. The read asks every node for it once before it answers that the nonce is
    // used; these asks are part of what the nodes had received when the read was over.
    let fx = Kept::of_two_hosts(
        "TKEPTREADGONE",
        Shows::Pending,
        Takes::Accepts,
        Reads::NonceUsed,
        AT_ONCE,
    );
    assert_eq!(
        fx.read(),
        Ok(KeptTransactionState::Gone),
        "the read of a transaction whose nonce is used has another answer"
    );
    let seen = fx.seen();
    cases.push((fx, seen));

    for (ticker, reads) in [("TKEPTREADNOTTAKEN", Reads::NotTaken), ("TKEPTREADFAILS", Reads::Fails)] {
        let fx = Kept::of_two_hosts(ticker, Shows::Pending, Takes::Accepts, reads, AT_ONCE);
        let answer = fx.read();
        assert!(
            answer.is_err_and(|text| crate::swap_evidence::is_undetermined(&text)),
            "the read is not undetermined"
        );
        let seen = fx.seen();
        cases.push((fx, seen));
    }

    assert_no_look_was_started(&cases);
}

/// A second broadcast that every node refuses starts no look, through either swap op.
#[test]
fn a_refused_second_broadcast_starts_no_look() {
    let mut cases = Vec::new();
    for (ticker, op) in [("TKEPTREFUSEDPAY", Op::Payment), ("TKEPTREFUSEDKEPT", Op::Kept)] {
        let fx =
            Kept::of_two_hosts(ticker, Shows::Pending, Takes::Refuses, Reads::NotMined, AT_ONCE).known_to_the_nodes();
        assert_eq!(
            fx.broadcast_again(op, &fx.tx),
            Some(PaymentRebroadcast::Refused),
            "the second broadcast that every node refused has another answer"
        );
        let seen = fx.seen();
        cases.push((fx, seen));
    }
    assert_no_look_was_started(&cases);
}

/// A second broadcast that stays open starts no look, through either swap op.
#[test]
fn an_open_second_broadcast_starts_no_look() {
    let mut cases = Vec::new();
    for (ticker, op) in [("TKEPTOPENPAY", Op::Payment), ("TKEPTOPENKEPT", Op::Kept)] {
        let fx =
            Kept::of_two_hosts(ticker, Shows::Pending, Takes::Limits, Reads::NotMined, AT_ONCE).known_to_the_nodes();
        assert_eq!(
            fx.broadcast_again(op, &fx.tx),
            Some(PaymentRebroadcast::Open),
            "the second broadcast that no node answered for has another answer"
        );
        let seen = fx.seen();
        cases.push((fx, seen));
    }
    assert_no_look_was_started(&cases);
}

/// The manual recovery of a recorded transaction whose nonce another transaction of the address has: nothing is
/// broadcast, the state of the recorded one is read once, and that read answers. A transaction that is held is
/// answered as found; one that is gone, mined and failed, or not taken is answered as refused, so the recovery signs
/// a new one; after a read that does not decide the answer says that nothing was broadcast.
#[test]
fn a_recorded_transaction_whose_nonce_is_taken_is_read_and_not_broadcast() {
    use crate::broadcast_watch::RecordedRebroadcast::{self, NotMade, Refused};

    let refused = |known_to_server| Refused {
        text: RECORDED_TX_NONCE_TAKEN.to_owned(),
        known_to_server,
    };
    let rows: [(Reads, RecordedRebroadcast); 6] = [
        (Reads::NotMined, refused(true)),
        (Reads::MinedSucceeded, refused(true)),
        (Reads::MinedFailed, refused(false)),
        (Reads::NonceUsed, refused(false)),
        (Reads::NotTaken, refused(false)),
        (Reads::Fails, NotMade(RECORDED_TX_NONCE_TAKEN_STATE_NOT_READ.to_owned())),
    ];
    for (reads, answer) in rows {
        let fx = Kept::of_two_hosts(
            "TKEPTTAKENNONCE",
            Shows::Pending,
            Takes::Accepts,
            reads,
            NOT_IN_THIS_TEST,
        );
        // The last accepted broadcast of the address is another transaction of the same nonce, and the nodes return
        // it.
        let other = UnSignedEthTx {
            nonce: KEPT_NONCE.into(),
            value: 1.into(),
            action: Action::Call(fx.coin.my_address),
            data: vec![],
            gas: 21_000.into(),
            gas_price: 1_000_000_000u64.into(),
        };
        let other = fx.coin.sign_tx_for_send(other).unwrap();
        let (chain, addr) = (fx.coin.nonce_chain(), fx.coin.my_address);
        let records = &fx.coins_ctx.evm_accepted_nonces;
        records.record(&chain, addr, KEPT_NONCE.into(), other.tx_hash());
        *fx.nodes.known.lock().unwrap() = Some(other);

        let recorded = rlp::encode(&fx.tx).to_vec();
        assert_eq!(block_on(fx.coin.rebroadcast_recorded(&recorded)), answer);
        assert_eq!(
            fx.nodes.broadcasts(),
            [0, 0],
            "a transaction whose nonce is taken was broadcast"
        );
        fx.end();
    }
}

/// An event of the tests of one look per transaction.
#[derive(Clone, Copy)]
enum Event {
    Broadcast(Op),
    Read,
}

/// Makes `event` for the kept transaction of `fx` and asserts the answer of a transaction that a node holds.
fn held_at(fx: &Kept, event: Event) {
    match event {
        Event::Broadcast(op) => assert_eq!(
            fx.broadcast_again(op, &fx.tx),
            Some(PaymentRebroadcast::Held),
            "the second broadcast of a transaction a node holds has another answer"
        ),
        Event::Read => assert_eq!(
            fx.read(),
            Ok(KeptTransactionState::Held),
            "the read of a transaction a node holds has another answer"
        ),
    }
}

/// A second event for the same transaction starts no second look, whichever of the events came first and whichever
/// comes again. The first ask of a look is an hour ahead, so a look that was started stays bound to the coin
/// instance while the test runs. Another kept transaction starts a look of its own.
#[test]
fn a_second_event_for_the_same_transaction_starts_no_second_look() {
    let (payment, kept) = (Event::Broadcast(Op::Payment), Event::Broadcast(Op::Kept));
    let orders = [
        ("TKEPTONCE1", kept, Event::Read),
        ("TKEPTONCE2", Event::Read, kept),
        ("TKEPTONCE3", payment, Event::Read),
        ("TKEPTONCE4", Event::Read, payment),
        ("TKEPTONCE5", kept, kept),
        ("TKEPTONCE6", payment, payment),
        ("TKEPTONCE7", Event::Read, Event::Read),
        ("TKEPTONCE8", payment, kept),
        ("TKEPTONCE9", kept, payment),
    ];
    let mut cases = Vec::new();
    for (ticker, first, second) in orders {
        let fx = Kept::of_two_hosts(
            ticker,
            Shows::Pending,
            Takes::AlreadyHas,
            Reads::NotMined,
            NOT_IN_THIS_TEST,
        )
        .known_to_the_nodes();
        held_at(&fx, first);
        assert_eq!(fx.hashes_kept(), 1, "the first event kept no hash");
        assert!(comes(|| fx.looks() == Some(1)), "the first event started no look");
        held_at(&fx, second);
        assert_eq!(fx.hashes_kept(), 1, "the second event kept a second hash");
        // Each second broadcast asks every node once, by its look at the nonce; a read asks none of them.
        let asks = |event| usize::from(matches!(event, Event::Broadcast(_)));
        cases.push((fx, asks(first) + asks(second)));
    }
    // A second look would be bound to the instance within milliseconds.
    std::thread::sleep(PAST_THE_LAST_ASK);
    for (fx, broadcasts) in &cases {
        assert_eq!(fx.looks(), Some(1), "the second event started a second look");
        assert_eq!(fx.nodes.asks(), [*broadcasts; 2], "an ask was made before its time");
    }

    // Another kept transaction of the same coin has a look of its own.
    let (fx, _) = &cases[0];
    let other = payment_call(&fx.coin, KEPT_NONCE + 1);
    assert_eq!(
        fx.broadcast_again(Op::Kept, &other),
        Some(PaymentRebroadcast::Held),
        "the second broadcast of another transaction a node holds has another answer"
    );
    assert_eq!(fx.hashes_kept(), 2, "the hash of another kept transaction was not kept");
    assert!(
        comes(|| fx.looks() == Some(2)),
        "another kept transaction started no look"
    );

    // Ends the looks that wait.
    for (fx, _) in cases {
        fx.end();
    }
}

/// The memory of one coin instance: at most 1,024 hashes, the oldest dropped first. A hash that is kept is not
/// kept again and does not become newer.
#[test]
fn the_memory_keeps_at_most_1024_hashes_and_drops_the_oldest_first() {
    assert_eq!(KEPT_SEND_LOOKS_CAP, 1_024);
    let looks = KeptSendLooks::default();
    let hash = |number: u64| H256::from_low_u64_be(number);

    assert_eq!(looks.kept(), 0);
    for number in 0..1_024 {
        assert!(looks.keep(hash(number)), "a new hash was not kept");
    }
    assert_eq!(looks.kept(), 1_024);
    assert!(!looks.keep(hash(0)), "a kept hash was kept again");
    assert!(!looks.keep(hash(1_023)), "a kept hash was kept again");
    assert_eq!(looks.kept(), 1_024);

    // One more hash drops the oldest one, and only that one.
    assert!(looks.keep(hash(1_024)), "a new hash was not kept");
    assert_eq!(looks.kept(), 1_024, "more hashes are kept than the memory holds");
    assert!(!looks.keep(hash(1)), "a hash that was not the oldest was dropped");
    assert!(!looks.keep(hash(1_024)), "the newest hash was dropped");
    // The oldest hash was asked for again while it was kept, and it was still the first one dropped.
    assert!(looks.keep(hash(0)), "the oldest hash was not dropped");
    assert_eq!(looks.kept(), 1_024, "more hashes are kept than the memory holds");
    // Keeping it again dropped the next oldest one.
    assert!(looks.keep(hash(1)), "the next oldest hash was not dropped");
    assert!(!looks.keep(hash(3)), "a hash that was not the oldest was dropped");
    assert_eq!(looks.kept(), 1_024, "more hashes are kept than the memory holds");
}

/// The looks for kept transactions have the pace of the look after an accepted send, also on a coin as a test
/// builds it without a pace of its own.
#[test]
fn the_look_for_a_kept_transaction_has_the_pace_of_the_look_after_a_send() {
    assert_eq!(KeptSendLooks::default().asks_after_s(), LOOK_ASKS_AFTER_S);
    let nodes = Nodes::of_two_hosts("TKEPTPACE");
    let (_ctx, coin) = coin_over("TKEPTPACE", &nodes);
    assert_eq!(coin.kept_send_looks.asks_after_s(), LOOK_ASKS_AFTER_S);
}

/// A coin whose nodes are of one host has no look: a second broadcast that a node takes, through either swap op,
/// and a read that finds the transaction not mined start none and keep no hash.
#[test]
fn a_coin_whose_nodes_are_of_one_host_starts_no_look() {
    let fx = Kept::of_one_host("TKEPTONEHOST", Shows::Pending, Takes::Accepts, Reads::NotMined, AT_ONCE);
    assert!(!fx.coin.has_look_after_send(), "the coin of the test has a look");

    held_at(&fx, Event::Broadcast(Op::Payment));
    held_at(&fx, Event::Broadcast(Op::Kept));
    held_at(&fx, Event::Read);
    let seen = fx.seen();
    assert_no_look_was_started(&[(fx, seen)]);
}

/// The payment op does not ask who signed the kept transaction. A payment call that another address signed is
/// broadcast again as before, and starts no look: the look is for a transaction of the coin's own address.
#[test]
fn a_kept_transaction_of_another_address_starts_no_look() {
    let fx = Kept::of_two_hosts("TKEPTFOREIGN", Shows::Pending, Takes::Accepts, Reads::NotMined, AT_ONCE);
    let other_key = EthKeyPair::from_secret_slice(&[7u8; 32]).unwrap();
    assert_ne!(other_key.address(), fx.coin.my_address);
    let foreign = UnSignedEthTx {
        nonce: fx.tx.nonce,
        value: fx.tx.value,
        action: fx.tx.action.clone(),
        data: fx.tx.data.clone(),
        gas: fx.tx.gas,
        gas_price: 1_000_000_000u64.into(),
    }
    .sign(other_key.secret(), fx.coin.chain_id);

    assert_eq!(
        fx.broadcast_again(Op::Payment, &foreign),
        Some(PaymentRebroadcast::Held),
        "the second broadcast of the payment call has another answer"
    );
    let seen = fx.seen();
    assert_no_look_was_started(&[(fx, seen)]);
}

/// What the nodes answer does not depend on the look: a coin with a look (nodes of two hosts) and a coin without
/// one (nodes of one host) give the same answer to every second broadcast and to every read, and record the same
/// nonce. The first ask of a look is an hour ahead, so no look makes a request while the test runs.
#[test]
fn the_answers_are_the_same_with_and_without_a_look() {
    use PaymentRebroadcast::{Held, Open, Refused};
    const TICKER: &str = "TKEPTSAME";
    let pair = |takes: Takes, reads: Reads| {
        let with = Kept::of_two_hosts(TICKER, Shows::Pending, takes, reads, NOT_IN_THIS_TEST);
        let without = Kept::of_one_host(TICKER, Shows::Pending, takes, reads, NOT_IN_THIS_TEST);
        assert!(
            with.coin.has_look_after_send(),
            "the coin with nodes of two hosts has no look"
        );
        assert!(
            !without.coin.has_look_after_send(),
            "the coin with nodes of one host has a look"
        );
        (with, without)
    };
    // Whether the coin with a look started one, and the coin without a look none.
    let look_started = |with: &Kept, without: &Kept, started: bool| {
        assert_eq!(without.hashes_kept(), 0, "the coin without a look kept a hash");
        if started {
            assert_eq!(with.hashes_kept(), 1, "the coin with a look kept no hash");
            assert!(comes(|| with.looks() == Some(1)), "the coin with a look started none");
        } else {
            assert_eq!(with.hashes_kept(), 0, "the coin with a look started one");
        }
    };

    let broadcasts = [
        (Takes::Accepts, Held),
        (Takes::AlreadyHas, Held),
        (Takes::Refuses, Refused),
        (Takes::Limits, Open),
    ];
    for (takes, answer) in broadcasts {
        for op in [Op::Payment, Op::Kept] {
            let (with, without) = pair(takes, Reads::NotMined);
            let answers = (
                with.broadcast_again(op, &with.tx),
                without.broadcast_again(op, &without.tx),
            );
            assert_eq!(
                answers.0, answers.1,
                "the look changed the answer of a second broadcast"
            );
            assert_eq!(answers.0, Some(answer), "the second broadcast has another answer");
            assert_eq!(
                with.recorded_nonce(),
                without.recorded_nonce(),
                "the look changed the record of the nonce"
            );
            let recorded = (answer == Held).then_some(U256::from(KEPT_NONCE));
            assert_eq!(
                with.recorded_nonce(),
                recorded,
                "the record of the nonce is another one"
            );
            look_started(&with, &without, answer == Held);
            with.end();
        }
    }

    let reads = [
        (Reads::NotMined, Some(KeptTransactionState::Held), true),
        (Reads::MinedSucceeded, Some(KeptTransactionState::Held), false),
        (Reads::MinedFailed, Some(KeptTransactionState::MinedFailed), false),
        (Reads::NonceUsed, Some(KeptTransactionState::Gone), false),
        (Reads::NotTaken, None, false),
        (Reads::Fails, None, false),
    ];
    for (reads, state, starts_a_look) in reads {
        let (with, without) = pair(Takes::Limits, reads);
        let answers = (with.read(), without.read());
        assert_eq!(answers.0, answers.1, "the look changed the answer of a read");
        assert_eq!(answers.0.ok(), state, "the read has another answer");
        assert_eq!(with.recorded_nonce(), None, "a read recorded a nonce");
        assert_eq!(without.recorded_nonce(), None, "a read recorded a nonce");
        look_started(&with, &without, starts_a_look);
        with.end();
    }
}
