//! Tests of the watch side of a TRON V1 swap (CRD ch.21 D21.B8, R21.B5; ch.51 R88, R91, R98, R100): payment and
//! fee validation, the two-node agreement behind the refund gate, discovery of the consuming transaction, the
//! secret, and our own spend and refund.
//!
//! Each node is a loopback stub that serves a scripted chain state ([`World`]): the real coin code and the real
//! HTTP layer run, only the nodes' answers are canned. Two nodes are two different loopback hosts (`127.0.0.1`,
//! `127.0.0.2`), because the agreement counts distinct hosts.

use super::contract_abi::{encode_call, TronSwapCall};
use super::ids_tests::{addr, secret_hash, LOCK_TIME, SECRET};
use super::watch::discovery::{find_consumer, Caps, Kind};
use super::watch::{extract_secret, extract_secret_from_spend, refund_payment_with, refund_time_decision,
                   require_payment_sent, search_for_spend_with, spend_payment_with, tron_can_refund_htlc,
                   validate_fee_with, validate_payment_with, wait_for_spend_with, ClaimKind, FeeCheck, PaymentCheck,
                   Waits, PUBLIC_SECRET_CLAIM_FALLBACK_FEE_LIMIT_SUN};
use super::{tron_payment_hash, tron_swap_id, PaymentState, TronSwapError, TronSwapTx};
use crate::eth::tron::activation::tron_coin_from_conf_and_request_with_switch;
use crate::eth::tron::api::TronApiClient;
use crate::eth::tron::nodes::TronNode;
use crate::eth::tron::proto::TaposBlockData;
use crate::eth::tron::test_node::{Reply, StubNode};
use crate::eth::tron::tx_builder::{build_trigger_smart_contract, build_trx_transfer};
use crate::eth::tron::wallet_path_tests::NOW_BLOCK_BODY;
use crate::eth::tron::{Network, TronAddress};
use crate::eth::{addr_from_raw_pubkey, EthCoin};
use crate::{BytesJson, CanRefundHtlc, CoinProtocol, FoundSwapTxSpend, TransactionEnum, TransactionErr};
use bigdecimal::BigDecimal;
use common::block_on;
use ethereum_types::U256;
use kdf_crypto::keccak256;
use mm2_core::mm_ctx::{MmArc, MmCtxBuilder};
use prost::Message;
use secp256k1::{PublicKey, Secp256k1, SecretKey};
use serde_json::{json, Value as Json};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

const NOW_MS: i64 = 1_700_000_000_000;
const BLOCK_TIME_MS: i64 = 1_700_000_100_000;
const PAYMENT_BLOCK: u64 = 100;
/// 5 TRX in SUN.
const UNITS: u64 = 5_000_000;
const FAST: Waits = Waits {
    poll_s: 0.02,
    window_ms: 400,
};

fn contract() -> TronAddress { addr(0x10) }
fn other_contract() -> TronAddress { addr(0x11) }
fn selected(address: &TronAddress) -> Option<BytesJson> { Some(address.to_evm_address().as_bytes().to_vec().into()) }
fn amount() -> BigDecimal { BigDecimal::from_str("5").unwrap() }
fn pay_id() -> [u8; 32] { tron_swap_id(LOCK_TIME, &secret_hash()) }

fn secret_key(last: u8) -> SecretKey {
    let mut bytes = [0u8; 32];
    bytes[31] = last;
    SecretKey::from_slice(&bytes).unwrap()
}

/// The compressed public key of the key `last` and its TRON address.
fn key_and_address(last: u8) -> (Vec<u8>, TronAddress) {
    let public = PublicKey::from_secret_key(&Secp256k1::new(), &secret_key(last))
        .serialize()
        .to_vec();
    let address = TronAddress::from_evm_address(addr_from_raw_pubkey(&public).unwrap());
    (public, address)
}

fn counterparty() -> (Vec<u8>, TronAddress) { key_and_address(2) }

fn tapos() -> TaposBlockData {
    TaposBlockData {
        ref_block_bytes: vec![1, 2],
        ref_block_hash: vec![3; 8],
    }
}

fn sign(raw: crate::eth::tron::proto::TransactionRaw) -> TronSwapTx { TronSwapTx::new(raw, vec![0x5a; 65]) }

fn call_tx(owner: &TronAddress, to: &TronAddress, call: &TronSwapCall, call_value: i64) -> TronSwapTx {
    sign(build_trigger_smart_contract(
        owner,
        to,
        encode_call(call).unwrap(),
        call_value,
        &tapos(),
        NOW_MS,
        NOW_MS + 60_000,
        30_000_000,
    ))
}

fn txid(tx: &TronSwapTx) -> String { format!("{:x}", tx.txid()) }

fn payment_call(receiver: TronAddress, lock_time: u64) -> TronSwapCall {
    TronSwapCall::EthPayment {
        id: pay_id(),
        receiver,
        secret_hash: secret_hash(),
        lock_time,
    }
}

/// The counterparty's payment to us as it should be.
fn good_payment(me: &TronAddress) -> TronSwapTx {
    call_tx(
        &counterparty().1,
        &contract(),
        &payment_call(me.clone(), u64::from(LOCK_TIME)),
        UNITS as i64,
    )
}

fn spend_call() -> TronSwapCall {
    TronSwapCall::ReceiverSpend {
        id: pay_id(),
        amount: U256::from(UNITS),
        secret: SECRET,
        token: None,
        sender: counterparty().1,
    }
}

fn refund_call(receiver: TronAddress) -> TronSwapCall {
    TronSwapCall::SenderRefund {
        id: pay_id(),
        amount: U256::from(UNITS),
        secret_hash: secret_hash(),
        token: None,
        receiver,
    }
}

// ---- the scripted node -------------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Rec {
    hash: [u8; 32],
    lock: u64,
    state: u8,
}

struct World {
    head_number: u64,
    head_time_ms: i64,
    /// `None`: the solidity endpoints fail.
    solid_time_ms: Option<i64>,
    ordinary: Option<Rec>,
    solid: Option<Rec>,
    txs: HashMap<String, TronSwapTx>,
    infos: HashMap<String, Json>,
    blocks: HashMap<u64, Vec<Json>>,
    /// What a broadcast transaction's receipt says, and the block it is in.
    broadcast_result: String,
    broadcast_block: u64,
    broadcasts: Vec<TronSwapTx>,
    /// The node refuses every broadcast (`result: false`).
    broadcast_refused: bool,
    /// The `/v1/contracts/{address}/events` page, `None` for a node without an event service.
    events: Option<Json>,
    /// The dry run of a call that is going to be sent reverts.
    dry_run_reverts: bool,
    /// The TRX balance, in SUN, of the coin's account, and whether the read of it fails.
    balance: i64,
    balance_down: bool,
    /// The token's `basisPointsRate()` and `maximumFee()`; `None` is a token without that getter (the call reverts).
    rate: Option<u64>,
    maximum: Option<u64>,
    /// The host does not answer: every endpoint answers HTTP 500.
    down: bool,
    /// The number of the solidified head block, when it is not the head block's.
    solid_number: Option<u64>,
    /// The nodes a broadcast transaction reaches too, as the network carries it to them.
    relay: Vec<std::sync::Weak<Mutex<World>>>,
    /// How often the ordinary API was asked for the payment's record.
    ordinary_reads: usize,
}

impl World {
    fn new() -> Self {
        World {
            head_number: 102,
            // The sending side refuses a head more than a minute from the local clock.
            head_time_ms: common::now_ms() as i64,
            solid_time_ms: Some(BLOCK_TIME_MS),
            ordinary: None,
            solid: None,
            txs: HashMap::new(),
            infos: HashMap::new(),
            blocks: HashMap::new(),
            broadcast_result: "SUCCESS".to_owned(),
            broadcast_block: 102,
            broadcasts: Vec::new(),
            broadcast_refused: false,
            events: None,
            dry_run_reverts: false,
            balance: 1_000_000_000_000,
            balance_down: false,
            rate: None,
            maximum: None,
            down: false,
            solid_number: None,
            relay: Vec::new(),
            ordinary_reads: 0,
        }
    }

    fn with_state(mut self, hash: [u8; 32], lock: u64, state: u8) -> Self {
        let rec = Rec { hash, lock, state };
        self.ordinary = Some(rec);
        self.solid = Some(rec);
        self
    }

    fn with_tx(mut self, tx: &TronSwapTx, block: u64, result: &str, logs: Vec<Json>) -> Self {
        let info = info_json(&txid(tx), block, result, logs);
        self.txs.insert(txid(tx), tx.clone());
        self.blocks.entry(block).or_default().push(info.clone());
        self.infos.insert(txid(tx), info);
        self
    }
}

fn info_json(id: &str, block: u64, result: &str, logs: Vec<Json>) -> Json {
    json!({ "id": id, "blockNumber": block, "blockTimeStamp": BLOCK_TIME_MS,
            "receipt": { "result": result }, "log": logs })
}

fn log_json(from: &TronAddress, signature: &str, words: &[[u8; 32]]) -> Json {
    json!({
        "address": hex::encode(from.to_evm_address().as_bytes()),
        "topics": [hex::encode(keccak256(signature.as_bytes()).as_slice())],
        "data": hex::encode(words.concat()),
    })
}

fn spent_log(from: &TronAddress, id: [u8; 32], secret: [u8; 32]) -> Json {
    log_json(from, "ReceiverSpent(bytes32,bytes32)", &[id, secret])
}

fn now_block(number: u64, time_ms: i64) -> String {
    let mut block: Json = serde_json::from_str(NOW_BLOCK_BODY).unwrap();
    block["block_header"]["raw_data"]["number"] = json!(number);
    block["block_header"]["raw_data"]["timestamp"] = json!(time_ms);
    block.to_string()
}

fn payments_reply(rec: Option<Rec>) -> Reply {
    let Some(rec) = rec else {
        return Reply::status(500, "down");
    };
    let mut out = rec.hash.to_vec();
    out.extend([0u8; 24]);
    out.extend(rec.lock.to_be_bytes());
    out.extend([0u8; 31]);
    out.push(rec.state);
    Reply::ok(
        &json!({ "result": { "result": true }, "constant_result": [hex::encode(out)], "energy_used": 643 }).to_string(),
    )
}

fn setting_reply(value: Option<u64>) -> Reply {
    match value {
        Some(value) => {
            let mut word = [0u8; 32];
            word[24..].copy_from_slice(&value.to_be_bytes());
            Reply::ok(
                &json!({ "result": { "result": true }, "constant_result": [hex::encode(word)], "energy_used": 500 })
                    .to_string(),
            )
        },
        None => Reply::ok(
            &json!({ "result": { "result": true, "message": "REVERT opcode executed" }, "energy_used": 400,
                     "constant_result": [""] })
            .to_string(),
        ),
    }
}

fn answer(world: &Mutex<World>, path: &str, body: &str) -> Reply {
    let mut w = world.lock().unwrap_or_else(|e| e.into_inner());
    let request: Json = serde_json::from_str(body).unwrap_or(Json::Null);
    let payments_call = request["data"]
        .as_str()
        .is_some_and(|data| data.starts_with("0716326d"));
    let selector_of = |signature: &str| hex::encode(&keccak256(signature.as_bytes()).as_slice()[..4]);
    let data = request["data"].as_str().unwrap_or("");
    if w.down {
        return Reply::status(500, "down");
    }
    match path {
        "/wallet/triggerconstantcontract" if data.starts_with(&selector_of("basisPointsRate()")) => {
            setting_reply(w.rate)
        },
        "/wallet/triggerconstantcontract" if data.starts_with(&selector_of("maximumFee()")) => setting_reply(w.maximum),
        "/wallet/getnowblock" => Reply::ok(&now_block(w.head_number, w.head_time_ms)),
        "/walletsolidity/getnowblock" => match w.solid_time_ms {
            Some(time) => Reply::ok(&now_block(w.solid_number.unwrap_or(w.head_number), time)),
            None => Reply::status(500, "down"),
        },
        "/wallet/triggerconstantcontract" if payments_call => {
            w.ordinary_reads += 1;
            payments_reply(w.ordinary)
        },
        "/walletsolidity/triggerconstantcontract" => payments_reply(w.solid),
        // The dry run of a call that is going to be sent.
        "/wallet/triggerconstantcontract" if w.dry_run_reverts => Reply::ok(
            &json!({ "result": { "result": true, "message": "REVERT opcode executed" }, "energy_used": 8624,
                     "constant_result": [""] })
            .to_string(),
        ),
        "/wallet/triggerconstantcontract" => Reply::ok(
            &json!({ "result": { "result": true }, "constant_result": ["00"], "energy_used": 50_000 }).to_string(),
        ),
        "/wallet/getaccount" if w.balance_down => Reply::status(500, "down"),
        "/wallet/getaccount" => Reply::ok(&json!({ "balance": w.balance, "create_time": 1 }).to_string()),
        "/wallet/getchainparameters" => Reply::ok(
            &json!({ "chainParameter": [{ "key": "getTransactionFee", "value": 1000 },
                                        { "key": "getEnergyFee", "value": 420 }] })
            .to_string(),
        ),
        "/wallet/broadcasthex" => {
            let bytes = hex::decode(request["transaction"].as_str().unwrap_or("")).unwrap_or_default();
            let Ok(tx) = TronSwapTx::from_bytes(&bytes) else {
                return Reply::ok(&json!({ "result": false, "code": "BAD", "message": "bad" }).to_string());
            };
            if w.broadcast_refused {
                return Reply::ok(&json!({ "result": false, "code": "REFUSED", "message": "refused" }).to_string());
            }
            let (block, result) = (w.broadcast_block, w.broadcast_result.clone());
            let info = info_json(&txid(&tx), block, &result, vec![]);
            w.infos.insert(txid(&tx), info);
            w.txs.insert(txid(&tx), tx.clone());
            w.broadcasts.push(tx.clone());
            let relay = w.relay.clone();
            drop(w);
            // The other nodes hold the transaction too, each with the receipt its own chain gives it.
            for peer in relay.iter().filter_map(std::sync::Weak::upgrade) {
                let mut p = peer.lock().unwrap_or_else(|e| e.into_inner());
                let info = info_json(&txid(&tx), p.broadcast_block, &p.broadcast_result.clone(), vec![]);
                p.infos.insert(txid(&tx), info);
                p.txs.insert(txid(&tx), tx.clone());
            }
            Reply::ok(&json!({ "result": true, "txid": txid(&tx) }).to_string())
        },
        "/wallet/gettransactionbyid" => match w.txs.get(request["value"].as_str().unwrap_or("")) {
            Some(tx) => Reply::ok(
                &json!({ "txID": txid(tx), "raw_data_hex": hex::encode(tx.raw().encode_to_vec()),
                         "signature": [hex::encode(tx.signature())] })
                .to_string(),
            ),
            None => Reply::ok("{}"),
        },
        "/wallet/gettransactioninfobyid" => Reply::ok(
            &w.infos
                .get(request["value"].as_str().unwrap_or(""))
                .cloned()
                .unwrap_or(json!({}))
                .to_string(),
        ),
        "/wallet/gettransactioninfobyblocknum" => {
            let infos = w
                .blocks
                .get(&request["num"].as_u64().unwrap_or(0))
                .cloned()
                .unwrap_or_default();
            Reply::ok(&Json::Array(infos).to_string())
        },
        events if events.starts_with("/v1/contracts/") => match &w.events {
            Some(page) => Reply::ok(&page.to_string()),
            None => Reply::status(404, "no event service"),
        },
        other => Reply::status(404, &format!("unexpected endpoint {other}")),
    }
}

struct Node {
    stub: StubNode,
    world: Arc<Mutex<World>>,
}

impl Node {
    fn start(index: u8, world: World) -> Node {
        let world = Arc::new(Mutex::new(world));
        let served = world.clone();
        let stub = StubNode::start_on(&format!("127.0.0.{}", index + 1), move |path, body| {
            answer(&served, path, body)
        });
        Node { stub, world }
    }

    fn url(&self) -> String { self.stub.url() }

    fn edit(&self, edit: impl FnOnce(&mut World)) { edit(&mut self.world.lock().unwrap_or_else(|e| e.into_inner())) }
}

/// Links the nodes into one network: a transaction broadcast to one of them reaches the others.
fn link(nodes: &[&Node]) {
    for node in nodes {
        let others: Vec<_> = nodes
            .iter()
            .filter(|other| !Arc::ptr_eq(&other.world, &node.world))
            .map(|other| Arc::downgrade(&other.world))
            .collect();
        node.edit(|w| w.relay = others);
    }
}

/// A TRX coin over the nodes, the node at `evidence` named as the evidence node when given.
///
/// The node's `swap_evidence_allow_single_host` switch is off, so that a one-node coin keeps the strict policy these
/// tests exercise.
fn coin_over(nodes: &[&Node], evidence: Option<usize>, confirmations: u64) -> (MmArc, EthCoin) {
    coin_over_in(&strict_ctx(), nodes, evidence, confirmations)
}

fn strict_ctx() -> MmArc {
    MmCtxBuilder::new()
        .with_conf(json!({ "swap_evidence_allow_single_host": false }))
        .into_mm_arc()
}

fn coin_over_in(ctx: &MmArc, nodes: &[&Node], evidence: Option<usize>, confirmations: u64) -> (MmArc, EthCoin) {
    let ctx = ctx.clone();
    let urls: Vec<String> = nodes.iter().map(|node| node.url()).collect();
    let mut request = json!({ "urls": urls, "required_confirmations": confirmations });
    if let Some(index) = evidence {
        request["swap_evidence_node"] = json!(urls[index]);
    }
    let mut key = [0u8; 32];
    key[31] = 1;
    let coin = block_on(tron_coin_from_conf_and_request_with_switch(
        &ctx,
        "TRX",
        &json!({}),
        &request,
        &key,
        CoinProtocol::TRX { network: Network::Nile },
        false,
    ))
    .expect("a TRX coin activates against stub nodes");
    (ctx, coin)
}

fn me(coin: &EthCoin) -> TronAddress { TronAddress::from_evm_address(coin.my_address) }

fn expected_hash(me: &TronAddress) -> [u8; 32] {
    tron_payment_hash(me, &counterparty().1, &secret_hash(), None, U256::from(UNITS))
}

/// A node that holds the payment, its receipt in `PAYMENT_BLOCK`, and the payment record in `state`.
fn payment_node(index: u8, payment: &TronSwapTx, me: &TronAddress, state: u8) -> Node {
    let mut world = World::new()
        .with_state(expected_hash(me), u64::from(LOCK_TIME), state)
        .with_tx(payment, PAYMENT_BLOCK, "SUCCESS", vec![]);
    // The solidified chain time is well before the lock time.
    world.solid_time_ms = Some((i64::from(LOCK_TIME) - 10_000) * 1000);
    Node::start(index, world)
}

/// Two linked nodes that agree the payment is `PaymentSent` and far from its lock time: what the revealing claim
/// needs.
fn claim_nodes(payment: &TronSwapTx, me: &TronAddress) -> (Node, Node) {
    let (a, b) = (payment_node(0, payment, me, 1), payment_node(1, payment, me, 1));
    link(&[&a, &b]);
    (a, b)
}

fn broadcast_count(nodes: &[&Node]) -> usize {
    nodes
        .iter()
        .map(|node| node.world.lock().unwrap().broadcasts.len())
        .sum()
}

fn reveal(coin: &EthCoin, payment: &TronSwapTx) -> Result<TronSwapTx, super::watch::OwnStepFailure> {
    block_on(spend_payment_with(
        coin,
        &payment.to_bytes(),
        &SECRET,
        &selected(&contract()),
        ClaimKind::RevealsSecret,
        FAST,
    ))
}

fn my_address_of_test_coin() -> TronAddress {
    let mut key = [0u8; 32];
    key[31] = 1;
    let public = PublicKey::from_secret_key(&Secp256k1::new(), &SecretKey::from_slice(&key).unwrap()).serialize();
    TronAddress::from_evm_address(addr_from_raw_pubkey(&public).unwrap())
}

fn validate(coin: &EthCoin, payment: &TronSwapTx, selected_contract: &TronAddress) -> Result<(), TronSwapError> {
    let (public, _) = counterparty();
    let (amount, selected_contract, hash) = (amount(), selected(selected_contract), secret_hash());
    let bytes = payment.to_bytes();
    let check = PaymentCheck {
        payment_tx: &bytes,
        time_lock: LOCK_TIME,
        sender_pub: &public,
        secret_hash: &hash,
        amount: &amount,
        swap_contract: &selected_contract,
        confirmations: 1,
    };
    block_on(validate_payment_with(coin, &check, FAST))
}

fn assert_mismatch(result: Result<(), TronSwapError>, expected: &str) {
    match result {
        Err(TronSwapError::Mismatch { field }) => assert_eq!(field, expected),
        other => panic!("expected a mismatch of {expected}, got {other:?}"),
    }
}

// ---- validation (A2, A3) -----------------------------------------------------------------------------------------

#[test]
fn a_matching_payment_validates_on_the_agreed_read() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    validate(&coin, &payment, &contract()).expect("the payment validates");
}

#[test]
fn every_field_mismatch_is_named() {
    let me = my_address_of_test_coin();
    let cp = counterparty().1;
    let cases: Vec<(&str, TronSwapTx)> = vec![
        (
            "amount",
            call_tx(
                &cp,
                &contract(),
                &payment_call(me.clone(), u64::from(LOCK_TIME)),
                UNITS as i64 + 1,
            ),
        ),
        (
            "receiver",
            call_tx(
                &cp,
                &contract(),
                &payment_call(addr(0x77), u64::from(LOCK_TIME)),
                UNITS as i64,
            ),
        ),
        (
            "sender",
            call_tx(
                &addr(0x66),
                &contract(),
                &payment_call(me.clone(), u64::from(LOCK_TIME)),
                UNITS as i64,
            ),
        ),
        (
            "lock time",
            call_tx(
                &cp,
                &contract(),
                &payment_call(me.clone(), u64::from(LOCK_TIME) + 1),
                UNITS as i64,
            ),
        ),
        (
            "token",
            call_tx(
                &cp,
                &contract(),
                &TronSwapCall::Erc20Payment {
                    id: pay_id(),
                    amount: U256::from(UNITS),
                    token: addr(0x44),
                    receiver: me.clone(),
                    secret_hash: secret_hash(),
                    lock_time: u64::from(LOCK_TIME),
                },
                0,
            ),
        ),
        ("method", call_tx(&cp, &contract(), &spend_call(), 0)),
        (
            "id",
            call_tx(
                &cp,
                &contract(),
                &TronSwapCall::EthPayment {
                    id: [0x99; 32],
                    receiver: me.clone(),
                    secret_hash: secret_hash(),
                    lock_time: u64::from(LOCK_TIME),
                },
                UNITS as i64,
            ),
        ),
    ];
    for (field, payment) in cases {
        let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 1));
        let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
        assert_mismatch(validate(&coin, &payment, &contract()), field);
    }
}

#[test]
fn the_payment_must_call_the_selected_contract_not_the_primary_one() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    // The swap negotiated the fallback contract; the payment went to the other one.
    assert_mismatch(validate(&coin, &payment, &other_contract()), "swap contract");
}

#[test]
fn a_state_other_than_payment_sent_and_a_different_stored_hash_are_refused() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (payment_node(0, &payment, &me, 2), payment_node(1, &payment, &me, 2));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_mismatch(validate(&coin, &payment, &contract()), "payment state");

    let world = |index| {
        Node::start(
            index,
            World::new().with_state([0xee; 32], u64::from(LOCK_TIME), 1).with_tx(
                &payment,
                PAYMENT_BLOCK,
                "SUCCESS",
                vec![],
            ),
        )
    };
    let (a, b) = (world(0), world(1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_mismatch(validate(&coin, &payment, &contract()), "payment hash");
}

/// The payment hash does not cover the lock time: a payment whose call decodes with the agreed terms and whose
/// stored hash is the expected one is still refused when the stored lock time is not the agreed one.
#[test]
fn a_stored_lock_time_other_than_the_agreed_one_is_refused() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let node = |index| {
        Node::start(
            index,
            World::new()
                .with_state(expected_hash(&me), u64::from(LOCK_TIME) - 3_600, 1)
                .with_tx(&payment, PAYMENT_BLOCK, "SUCCESS", vec![]),
        )
    };
    let (a, b) = (node(0), node(1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_mismatch(validate(&coin, &payment, &contract()), "lock time");
}

#[test]
fn a_receipt_that_is_not_a_success_is_reverted() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let world = |index| {
        Node::start(
            index,
            World::new()
                .with_state(expected_hash(&me), u64::from(LOCK_TIME), 1)
                .with_tx(&payment, PAYMENT_BLOCK, "REVERT", vec![]),
        )
    };
    let (a, b) = (world(0), world(1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(matches!(
        validate(&coin, &payment, &contract()),
        Err(TronSwapError::Reverted { .. })
    ));
}

#[test]
fn the_deciding_evidence_is_the_nodes_not_the_peers_bytes() {
    // The peer's bytes name the id of a payment whose node-held call is another amount: the node's call is read.
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let lying = call_tx(
        &counterparty().1,
        &contract(),
        &payment_call(me.clone(), u64::from(LOCK_TIME)),
        1,
    );
    // Both transactions are different ids: the lying one is unknown to the nodes, so nothing validates.
    assert!(validate(&coin, &lying, &contract()).is_err());
}

#[test]
fn the_dex_fee_is_a_transfer_to_the_fee_address() {
    let me = my_address_of_test_coin();
    let (sender_pub, sender) = counterparty();
    let (fee_pub, fee_to) = key_and_address(3);
    let fee_tx = |to: &TronAddress, units: i64| {
        sign(build_trx_transfer(
            &sender,
            to,
            units,
            &tapos(),
            NOW_MS,
            NOW_MS + 60_000,
        ))
    };
    let fee = fee_tx(&fee_to, 1_000_000);
    let node = Node::start(0, World::new().with_tx(&fee, 101, "SUCCESS", vec![]));
    let _ = &me;
    // The node is the evidence node: its receipt alone decides (CRD ch.51 R100).
    let (_ctx, coin) = coin_over(&[&node], Some(0), 1);
    let amount = BigDecimal::from_str("1").unwrap();
    let run = |tx: &TronSwapTx, amount: &BigDecimal, min_block: u64| {
        block_on(validate_fee_with(
            &coin,
            &FeeCheck {
                fee_tx: tx,
                sender_pub: &sender_pub,
                fee_addr_pub: &fee_pub,
                amount,
                min_block_number: min_block,
            },
            FAST,
        ))
    };
    run(&fee, &amount, 100).expect("the fee validates");
    assert_mismatch(run(&fee, &BigDecimal::from_str("2").unwrap(), 100), "amount");
    assert_mismatch(run(&fee, &amount, 200), "block number");
    // Another recipient: the node holds that transaction too.
    let wrong = fee_tx(&addr(0x77), 1_000_000);
    node.edit(|w| *w = std::mem::replace(w, World::new()).with_tx(&wrong, 101, "SUCCESS", vec![]));
    assert_mismatch(run(&wrong, &amount, 100), "recipient");
}

// ---- R100 / T42 over two scripted nodes and the refund gate (A1, A5) -----------------------------------------

#[test]
fn the_refund_decisions_are_pure() {
    let lock = 1_000;
    assert!(refund_time_decision(lock, lock).is_ok());
    assert!(matches!(
        refund_time_decision(lock - 1, lock),
        Err(TronSwapError::TooEarly { .. })
    ));
    assert!(require_payment_sent(PaymentState::PaymentSent).is_ok());
    for state in [
        PaymentState::ReceiverSpent,
        PaymentState::SenderRefunded,
        PaymentState::Uninitialized,
    ] {
        assert!(matches!(
            require_payment_sent(state),
            Err(TronSwapError::Mismatch { .. })
        ));
    }
}

fn gate_node(index: u8, chain_time_s: i64, state: u8) -> Node {
    let lock = i64::from(LOCK_TIME);
    let _ = lock;
    Node::start(index, {
        let mut world = World::new().with_state([0; 32], u64::from(LOCK_TIME), state);
        world.solid_time_ms = Some(chain_time_s * 1000);
        world
    })
}

fn gate(coin: &EthCoin) -> Result<CanRefundHtlc, TronSwapError> {
    block_on(tron_can_refund_htlc(coin, u64::from(LOCK_TIME)))
}

#[test]
fn agreeing_chain_times_past_the_lock_allow_a_refund_even_when_they_differ() {
    let lock = i64::from(LOCK_TIME);
    let (a, b) = (gate_node(0, lock + 5, 1), gate_node(1, lock + 500, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(matches!(gate(&coin), Ok(CanRefundHtlc::CanRefundNow)));
}

#[test]
fn agreeing_chain_times_before_the_lock_wait() {
    let lock = i64::from(LOCK_TIME);
    let (a, b) = (gate_node(0, lock - 100, 1), gate_node(1, lock - 40, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    match gate(&coin) {
        Ok(CanRefundHtlc::HaveToWait(seconds)) => assert!((41..=101).contains(&seconds), "{seconds}"),
        other => panic!("expected a wait, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn differing_answers_leave_the_step_waiting() {
    let lock = i64::from(LOCK_TIME);
    // One node is past the lock, the other is not.
    let (a, b) = (gate_node(0, lock + 5, 1), gate_node(1, lock - 5, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(matches!(gate(&coin), Err(TronSwapError::Undetermined(_))));
}

#[test]
fn a_single_answering_node_leaves_the_step_waiting() {
    let lock = i64::from(LOCK_TIME);
    let (a, b) = (gate_node(0, lock + 5, 1), gate_node(1, lock + 5, 1));
    b.edit(|w| w.solid_time_ms = None);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(gate(&coin).is_err());
    // A coin with a single node has no second answer at all.
    let (_ctx, coin) = coin_over(&[&a], None, 1);
    assert!(gate(&coin).is_err());
}

/// T83 (CRD ch.51 §51.6G, status note of 2026-12-19): inside a relaxing scope the refund gate and the search of the
/// own payment take one answering node's answer toward the refund: past the lock, and still locked. Before the lock,
/// a spent payment, and the search of the counterparty's payment stay undetermined.
#[test]
fn t83_one_answering_node_opens_the_gate_and_reads_the_own_payment_only_in_a_relaxing_scope() {
    use crate::one_host_refund::{within, OneHostScope};
    fn relaxed<F: std::future::Future>(read: F) -> F::Output { block_on(within(OneHostScope::relaxing(), read)) }
    let lock = i64::from(LOCK_TIME);

    let (a, b) = (gate_node(0, lock + 5, 1), gate_node(1, lock + 5, 1));
    b.edit(|w| w.solid_time_ms = None);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(gate(&coin).is_err());
    let open = relaxed(tron_can_refund_htlc(&coin, u64::from(LOCK_TIME)));
    assert!(matches!(open, Ok(CanRefundHtlc::CanRefundNow)));
    // A coin with a single node asks it.
    let (_ctx, coin) = coin_over(&[&a], None, 1);
    let open = relaxed(tron_can_refund_htlc(&coin, u64::from(LOCK_TIME)));
    assert!(matches!(open, Ok(CanRefundHtlc::CanRefundNow)));
    // One node before the lock: not a wait taken from one node.
    let early = gate_node(0, lock - 5, 1);
    let (_ctx, coin) = coin_over(&[&early, &b], None, 1);
    let shut = relaxed(tron_can_refund_htlc(&coin, u64::from(LOCK_TIME)));
    assert!(matches!(shut, Err(TronSwapError::Undetermined(_))));

    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let search_of = |coin: &EthCoin, own_payment: bool| {
        relaxed(search_for_spend_with(
            coin,
            &payment.to_bytes(),
            &selected(&contract()),
            CAPS,
            own_payment,
        ))
    };
    let (locked, silent) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 1));
    silent.edit(|w| w.solid_time_ms = None);
    let (_ctx, coin) = coin_over(&[&locked, &silent], None, 1);
    assert!(matches!(search_of(&coin, true), Ok(None)));
    assert!(matches!(search_of(&coin, false), Err(TronSwapError::Undetermined(_))));
    let spent = payment_node(0, &payment, &me, 2);
    let (_ctx, coin) = coin_over(&[&spent, &silent], None, 1);
    assert!(matches!(search_of(&coin, true), Err(TronSwapError::Undetermined(_))));

    // The receipt that confirms a transaction concludes: one host alone confirms nothing in a relaxing scope too.
    let (answering, down) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 1));
    down.edit(|w| w.down = true);
    let (_ctx, coin) = coin_over(&[&answering, &down], None, 1);
    let wait_until = common::now_ms() / 1000 + 1;
    let confirmed = relaxed(super::watch::wait_for_confirmations(
        &coin,
        &payment.to_bytes(),
        1,
        wait_until,
        1,
    ));
    let text = confirmed.expect_err("one host alone confirms a receipt").to_string();
    assert!(crate::swap_evidence::is_undetermined(&text), "{text}");
}

/// A node that holds our own payment (to the counterparty) in `PAYMENT_BLOCK` and says `state` for it.
fn own_payment_node(index: u8, own: &TronSwapTx, state: u8) -> Node {
    Node::start(
        index,
        World::new()
            .with_state([0; 32], u64::from(LOCK_TIME), state)
            .with_tx(own, PAYMENT_BLOCK, "SUCCESS", vec![]),
    )
}

fn own_payment(me: &TronAddress) -> TronSwapTx {
    call_tx(
        me,
        &contract(),
        &payment_call(counterparty().1, u64::from(LOCK_TIME)),
        UNITS as i64,
    )
}

#[test]
fn a_refund_is_never_sent_unless_the_agreed_state_is_payment_sent() {
    let me = my_address_of_test_coin();
    let own = own_payment(&me);
    let refund = |nodes: &[&Node]| {
        let (_ctx, coin) = coin_over(nodes, None, 1);
        block_on(refund_payment_with(
            &coin,
            &own.to_bytes(),
            &secret_hash(),
            &selected(&contract()),
            FAST,
        ))
    };
    // Spent, refunded or uninitialized on both nodes.
    for state in [2, 3, 0] {
        let (a, b) = (own_payment_node(0, &own, state), own_payment_node(1, &own, state));
        let failure = refund(&[&a, &b]).expect_err("no refund");
        assert!(matches!(failure.error, TronSwapError::Mismatch { .. }), "state {state}");
        assert!(failure.tx.is_none());
        assert!(a.world.lock().unwrap().broadcasts.is_empty());
    }
    // The nodes disagree: undetermined, nothing is signed.
    let (a, b) = (own_payment_node(0, &own, 1), own_payment_node(1, &own, 2));
    let failure = refund(&[&a, &b]).expect_err("no refund");
    assert!(matches!(failure.error, TronSwapError::Undetermined(_)));
    assert!(a.world.lock().unwrap().broadcasts.is_empty() && b.world.lock().unwrap().broadcasts.is_empty());
    // A single node: no second answer.
    let a = own_payment_node(0, &own, 1);
    assert!(refund(&[&a]).is_err());
    assert!(a.world.lock().unwrap().broadcasts.is_empty());
}

#[test]
fn the_evidence_node_alone_is_taken_and_a_silent_one_is_not_replaced() {
    let lock = i64::from(LOCK_TIME);
    // The evidence node says past the lock; the other node disagrees and is not asked to outvote it.
    let (a, b) = (gate_node(0, lock + 5, 1), gate_node(1, lock - 5, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], Some(0), 1);
    assert!(matches!(gate(&coin), Ok(CanRefundHtlc::CanRefundNow)));
    // The evidence node is silent: the other node, which is fine, does not stand in for it.
    let (a, b) = (gate_node(0, lock + 5, 1), gate_node(1, lock + 5, 1));
    a.edit(|w| w.solid_time_ms = None);
    let (_ctx, coin) = coin_over(&[&a, &b], Some(0), 1);
    assert!(gate(&coin).is_err());
}

/// The single-host switch on (the default): a TRX coin over one node is relaxed to `Trusted` on that node, and the
/// warning of the relaxation names the ticker and no host.
#[test]
fn a_one_node_coin_is_relaxed_to_trusted_when_the_switch_is_on() {
    let node = Node::start(0, World::new());
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let (ctx, coin) = coin_over_in(&ctx, &[&node], None, 1);
    assert_eq!(
        crate::MmCoin::swap_evidence_policy(&coin),
        crate::SwapEvidencePolicy::Trusted { node: node.url() }
    );
    assert!(crate::swap_evidence::single_host_relaxed(&ctx, "TRX"));
    assert_eq!(crate::MmCoin::swap_evidence_refusal(&coin), None);
    let warning = crate::swap_evidence::single_host_warning("TRX");
    assert!(
        warning.contains("TRX") && !warning.contains(&node.url()) && !warning.contains("127.0.0"),
        "{warning}"
    );
    // the switch off: the strict policy
    let (ctx, strict) = coin_over(&[&node], None, 1);
    assert_eq!(
        crate::MmCoin::swap_evidence_policy(&strict),
        crate::SwapEvidencePolicy::Insufficient { hosts: 1 }
    );
    assert!(!crate::swap_evidence::single_host_relaxed(&ctx, "TRX"));
}

#[test]
fn an_evidence_node_outside_the_node_list_is_refused_at_activation() {
    let node = Node::start(0, World::new());
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let request = json!({ "urls": [node.url()], "swap_evidence_node": "http://127.0.0.9:1" });
    let mut key = [0u8; 32];
    key[31] = 1;
    let result = block_on(tron_coin_from_conf_and_request_with_switch(
        &ctx,
        "TRX",
        &json!({}),
        &request,
        &key,
        CoinProtocol::TRX { network: Network::Nile },
        false,
    ));
    assert!(result.is_err());
}

// ---- the secret (A6) ---------------------------------------------------------------------------------------------

#[test]
fn a_secret_is_used_only_when_its_hash_matches() {
    let me = my_address_of_test_coin();
    let spend = call_tx(&me, &contract(), &spend_call(), 0);
    assert_eq!(
        extract_secret(&secret_hash(), &spend.to_bytes()).unwrap(),
        SECRET.to_vec()
    );
    // The same call against another secret hash: refused.
    let other_hash = [0xab; 32];
    assert!(extract_secret(&other_hash, &spend.to_bytes()).is_err());
    // A call of another method has no secret.
    let refund = call_tx(&me, &contract(), &refund_call(addr(0x30)), 0);
    assert!(extract_secret(&secret_hash(), &refund.to_bytes()).is_err());
}

/// CRD ch.51 R86, R100: the secret of the event is read from the receipt the two hosts agree on, and checked against
/// the hash.
#[test]
fn the_secret_of_the_event_is_taken_from_the_agreed_receipt_and_checked_against_the_hash() {
    let me = my_address_of_test_coin();
    // A spend whose call carries another secret than the event: only the event's value can match.
    let call = TronSwapCall::ReceiverSpend {
        id: pay_id(),
        amount: U256::from(UNITS),
        secret: [0x01; 32],
        token: None,
        sender: counterparty().1,
    };
    let spend = call_tx(&me, &contract(), &call, 0);
    let with_logs = |index: u8, secret: [u8; 32]| {
        Node::start(
            index,
            World::new().with_tx(&spend, 101, "SUCCESS", vec![spent_log(&contract(), pay_id(), secret)]),
        )
    };
    let (a, b) = (with_logs(0, SECRET), with_logs(1, SECRET));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let secret = block_on(extract_secret_from_spend(&coin, &secret_hash(), &spend.to_bytes())).unwrap();
    assert_eq!(secret, SECRET.to_vec());
    // An agreed success whose event carries another value: no secret.
    let (a, b) = (with_logs(0, [0x02; 32]), with_logs(1, [0x02; 32]));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(matches!(
        block_on(extract_secret_from_spend(&coin, &secret_hash(), &spend.to_bytes())),
        Err(TronSwapError::Mismatch { field: "secret" })
    ));
}

/// T83 with T85 (CRD ch.51 §51.6G, status notes of 2026-12-19 and 2026-12-20): the read of the secret from a found
/// spend concludes, so inside a relaxing scope one answering host gives no secret either. The read is undetermined,
/// which keeps the wait for the secret, and the scope counts no single answer.
#[test]
fn t83_one_answering_host_gives_no_secret_from_a_found_spend_in_a_relaxing_scope() {
    use crate::one_host_refund::{within, OneHostScope};
    let me = my_address_of_test_coin();
    // The call carries another secret, so the secret can only come from the receipt's event.
    let call = TronSwapCall::ReceiverSpend {
        id: pay_id(),
        amount: U256::from(UNITS),
        secret: [0x01; 32],
        token: None,
        sender: counterparty().1,
    };
    let spend = call_tx(&me, &contract(), &call, 0);
    let with_logs = |index: u8| {
        Node::start(
            index,
            World::new().with_tx(&spend, 101, "SUCCESS", vec![spent_log(&contract(), pay_id(), SECRET)]),
        )
    };
    let (answering, down) = (with_logs(0), with_logs(1));
    down.edit(|w| w.down = true);
    let (_ctx, coin) = coin_over(&[&answering, &down], None, 1);
    let scope = OneHostScope::relaxing();
    let read = block_on(within(
        scope.clone(),
        extract_secret_from_spend(&coin, &secret_hash(), &spend.to_bytes()),
    ));
    match read {
        Err(TronSwapError::Undetermined(text)) => assert!(crate::swap_evidence::is_undetermined(&text), "{text}"),
        other => panic!("expected an undetermined read, got {other:?}"),
    }
    assert_eq!(scope.single_answers(), 0, "one host's answer was counted");
}

// ---- discovery (A6)----------------------------------------------------------------------------------------------

/// A node whose chain has the payment in block 100, the spend candidate `spend` in block 101 and a head of 102.
fn discovery_node(index: u8, me: &TronAddress, payment: &TronSwapTx, candidates: &[(&TronSwapTx, &str, Json)]) -> Node {
    let mut world = World::new()
        .with_state(expected_hash(me), u64::from(LOCK_TIME), 2)
        .with_tx(payment, PAYMENT_BLOCK, "SUCCESS", vec![]);
    for (tx, result, log) in candidates {
        world = world.with_tx(tx, 101, result, vec![log.clone()]);
    }
    Node::start(index, world)
}

const CAPS: Caps = Caps {
    event_pages: 3,
    walk_blocks: 50,
};

fn search(coin: &EthCoin, payment: &TronSwapTx, caps: Caps) -> Result<Option<FoundSwapTxSpend>, TronSwapError> {
    block_on(search_for_spend_with(
        coin,
        &payment.to_bytes(),
        &selected(&contract()),
        caps,
        false,
    ))
}

fn the_spend(me: &TronAddress) -> TronSwapTx { call_tx(me, &contract(), &spend_call(), 0) }

#[test]
fn a_spent_payment_is_found_by_the_block_walk_when_the_event_service_is_down() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let spend = the_spend(&me);
    let log = spent_log(&contract(), pay_id(), SECRET);
    let (a, b) = (
        discovery_node(0, &me, &payment, &[(&spend, "SUCCESS", log.clone())]),
        discovery_node(1, &me, &payment, &[(&spend, "SUCCESS", log)]),
    );
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    match search(&coin, &payment, CAPS) {
        Ok(Some(FoundSwapTxSpend::Spent(TransactionEnum::TronTransaction(found)))) => assert_eq!(found, spend),
        other => panic!("expected the spend, got {:?}", other.map(|_| ())),
    }
}

/// The two spend searches of the swap operations, which the claim stage and the look at a finished taker swap
/// (`reopen_finished`) call through the coin, answer what the TRON search answers, for the coin's own payment and for
/// the counterparty's: a spent payment is found, and a payment that is still locked is `None`.
#[test]
fn the_spend_searches_of_the_swap_operations_are_the_tron_search() {
    use crate::SwapOps;
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let spend = the_spend(&me);
    let log = spent_log(&contract(), pay_id(), SECRET);
    let (a, b) = (
        discovery_node(0, &me, &payment, &[(&spend, "SUCCESS", log.clone())]),
        discovery_node(1, &me, &payment, &[(&spend, "SUCCESS", log)]),
    );
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let (pubkey, other) = (vec![2u8; 33], vec![3u8; 33]);
    let hash = secret_hash();
    let (bytes, selected) = (payment.to_bytes(), selected(&contract()));
    for found in [
        block_on(coin.search_for_swap_tx_spend_my(LOCK_TIME, &pubkey, &other, &hash, &bytes, 0, &selected)),
        block_on(coin.search_for_swap_tx_spend_other(LOCK_TIME, &pubkey, &other, &hash, &bytes, 0, &selected)),
    ] {
        match found {
            Ok(Some(FoundSwapTxSpend::Spent(TransactionEnum::TronTransaction(found)))) => assert_eq!(found, spend),
            other => panic!("expected the spend, got {:?}", other.map(|_| ())),
        }
    }

    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    for locked in [
        block_on(coin.search_for_swap_tx_spend_my(LOCK_TIME, &pubkey, &other, &hash, &bytes, 0, &selected)),
        block_on(coin.search_for_swap_tx_spend_other(LOCK_TIME, &pubkey, &other, &hash, &bytes, 0, &selected)),
    ] {
        assert!(
            matches!(locked, Ok(None)),
            "a payment that is still locked is not spent"
        );
    }
}

#[test]
fn a_payment_that_is_still_locked_is_not_spent_only_on_the_agreed_state() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(matches!(search(&coin, &payment, CAPS), Ok(None)));
    // One node says spent: undetermined, never "not spent".
    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 2));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(matches!(
        search(&coin, &payment, CAPS),
        Err(TronSwapError::Undetermined(_))
    ));
}

#[test]
fn candidates_that_are_not_the_consuming_call_are_skipped() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let log = spent_log(&contract(), pay_id(), SECRET);
    // A failed transaction, another id, another contract, another method: each with a matching-looking log.
    let failed = call_tx(&me, &contract(), &spend_call(), 1);
    let other_id = call_tx(
        &me,
        &contract(),
        &TronSwapCall::ReceiverSpend {
            id: [0x42; 32],
            amount: U256::from(UNITS),
            secret: SECRET,
            token: None,
            sender: counterparty().1,
        },
        0,
    );
    let other_contract_tx = call_tx(&me, &other_contract(), &spend_call(), 0);
    let other_method = call_tx(&me, &contract(), &refund_call(addr(0x30)), 0);
    let candidates = [
        (&failed, "REVERT", log.clone()),
        (&other_id, "SUCCESS", log.clone()),
        (&other_contract_tx, "SUCCESS", log.clone()),
        (&other_method, "SUCCESS", log),
    ];
    let (a, b) = (
        discovery_node(0, &me, &payment, &candidates),
        discovery_node(1, &me, &payment, &candidates),
    );
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    // The state says spent and nothing consumed it: an error, not "not spent".
    assert!(matches!(search(&coin, &payment, CAPS), Err(TronSwapError::NotYetFinal)));
}

#[test]
fn both_sources_down_is_a_typed_error() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (
        discovery_node(0, &me, &payment, &[]),
        discovery_node(1, &me, &payment, &[]),
    );
    for node in [&a, &b] {
        node.edit(|w| w.head_number = 0);
    }
    // No head above the payment block and no events: the walk has nothing to read and finds nothing.
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(search(&coin, &payment, CAPS).is_err());
}

#[test]
fn a_cap_that_is_reached_warns_and_is_a_typed_error() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (
        discovery_node(0, &me, &payment, &[]),
        discovery_node(1, &me, &payment, &[]),
    );
    for node in [&a, &b] {
        node.edit(|w| w.head_number = PAYMENT_BLOCK + 1_000);
    }
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let caps = Caps {
        event_pages: 3,
        walk_blocks: 5,
    };
    assert!(matches!(
        search(&coin, &payment, caps),
        Err(TronSwapError::SearchCapped { source: "block walk" })
    ));
}

#[test]
fn the_event_listing_finds_the_consumer_when_the_service_answers() {
    let me = my_address_of_test_coin();
    let spend = the_spend(&me);
    let log = spent_log(&contract(), pay_id(), SECRET);
    let page = json!({ "success": true, "data": [
        { "transaction_id": "00".repeat(32), "event_name": "ReceiverSpent", "result": { "id": hex::encode([0x42u8; 32]) } },
        { "transaction_id": txid(&spend), "event_name": "ReceiverSpent", "result": { "id": hex::encode(pay_id()) } },
    ], "meta": {} });
    let node = Node::start(0, {
        let mut world = World::new().with_tx(&spend, 101, "SUCCESS", vec![log]);
        world.events = Some(page);
        world
    });
    let api = TronApiClient::new_with_history_nodes("TRX", vec![TronNode::plain(node.url())], &[true], 5.0);
    let found = block_on(find_consumer(
        &api,
        &contract(),
        &pay_id(),
        Kind::Spend,
        PAYMENT_BLOCK,
        Some(BLOCK_TIME_MS),
        CAPS,
    ))
    .expect("the listing names the spend");
    assert_eq!(found, spend);
}

#[test]
fn the_event_listing_cap_is_a_typed_error() {
    let page = json!({ "success": true, "data": [], "meta": { "fingerprint": "next" } });
    let node = Node::start(0, {
        let mut world = World::new();
        world.events = Some(page);
        world
    });
    let api = TronApiClient::new_with_history_nodes("TRX", vec![TronNode::plain(node.url())], &[true], 5.0);
    let result = block_on(find_consumer(
        &api,
        &contract(),
        &pay_id(),
        Kind::Spend,
        PAYMENT_BLOCK,
        Some(BLOCK_TIME_MS),
        CAPS,
    ));
    assert!(matches!(
        result,
        Err(TronSwapError::SearchCapped {
            source: "contract event listing"
        })
    ));
}

#[test]
fn the_wait_keeps_polling_past_a_failed_candidate() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let log = spent_log(&contract(), pay_id(), SECRET);
    let failed = call_tx(&me, &contract(), &spend_call(), 1);
    let good = the_spend(&me);
    let node = discovery_node(0, &me, &payment, &[(&failed, "REVERT", log.clone())]);
    let (_ctx, coin) = coin_over(&[&node], None, 1);
    let world = node.world.clone();
    let late = good.clone();
    let helper = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut w = world.lock().unwrap_or_else(|e| e.into_inner());
        let info = info_json(&txid(&late), 101, "SUCCESS", vec![log]);
        w.txs.insert(txid(&late), late.clone());
        w.blocks.entry(101).or_default().push(info.clone());
        w.infos.insert(txid(&late), info);
    });
    let wait_until = common::now_ms() / 1000 + 10;
    let found = block_on(wait_for_spend_with(
        &coin,
        &payment.to_bytes(),
        wait_until,
        &selected(&contract()),
        0.05,
        CAPS,
    ))
    .expect("the later valid spend is found");
    helper.join().unwrap();
    assert_eq!(found, good);
}

// ---- our own spend and refund (A4) -------------------------------------------------------------------------------

#[test]
fn our_spend_counts_after_a_successful_receipt_and_goes_to_the_selected_contract() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = claim_nodes(&payment, &me);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let tx = reveal(&coin, &payment).expect("the spend is confirmed");
    let (to, _, call) = super::call_of(&tx).unwrap();
    assert_eq!(to, contract());
    assert!(matches!(call, TronSwapCall::ReceiverSpend { .. }));
    assert_eq!(broadcast_count(&[&a, &b]), 1);
}

/// Each precondition of the revealing claim, in order: the agreed state, the margin before the lock, the dry run,
/// the balance. A failure signs and sends nothing, and the error is plain.
fn assert_not_sent(result: Result<TronSwapTx, super::watch::OwnStepFailure>, nodes: &[&Node]) -> String {
    let failure = result.expect_err("a failed precondition sends nothing");
    assert!(failure.tx.is_none());
    let error = {
        let text = failure.error.to_string();
        let plain = TransactionErr::from(failure);
        assert!(matches!(plain, TransactionErr::Plain(ref shown) if *shown == text));
        text
    };
    assert_eq!(broadcast_count(nodes), 0, "{error}");
    error
}

#[test]
fn a_revealing_claim_is_not_sent_unless_the_agreed_state_is_payment_sent() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    for state in [2, 3] {
        let (a, b) = (
            payment_node(0, &payment, &me, state),
            payment_node(1, &payment, &me, state),
        );
        let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
        let failure = reveal(&coin, &payment).expect_err("no claim");
        assert!(
            matches!(failure.error, TronSwapError::Mismatch { field: "payment state" }),
            "state {state}"
        );
        assert_eq!(broadcast_count(&[&a, &b]), 0);
    }
    // The nodes disagree: undetermined.
    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 2));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(matches!(
        reveal(&coin, &payment).expect_err("no claim").error,
        TronSwapError::Undetermined(_)
    ));
}

#[test]
fn a_revealing_claim_needs_the_margin_before_the_lock_time() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let lock = i64::from(LOCK_TIME);
    // Exactly the margin before the lock: not below it, so no claim; one second more: the claim goes.
    for (before_lock_s, sent) in [(299, false), (300, false), (301, true)] {
        let (a, b) = claim_nodes(&payment, &me);
        for node in [&a, &b] {
            node.edit(|w| w.solid_time_ms = Some((lock - before_lock_s) * 1000));
        }
        let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
        let result = reveal(&coin, &payment);
        if sent {
            result.expect("sent with the margin");
        } else {
            let failure = result.expect_err("no claim inside the margin");
            assert!(matches!(failure.error, TronSwapError::Mismatch {
                field: "lock margin"
            }));
            assert!(failure.tx.is_none());
            assert_eq!(broadcast_count(&[&a, &b]), 0);
        }
    }
}

#[test]
fn a_revealing_claim_needs_the_balance_to_cover_the_fee_limit() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = claim_nodes(&payment, &me);
    for node in [&a, &b] {
        node.edit(|w| w.balance = 1_000_000);
    }
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let error = assert_not_sent(reveal(&coin, &payment), &[&a, &b]);
    assert!(error.contains("balance"), "{error}");
    // A failed balance read is an error, not a pass.
    let (a, b) = claim_nodes(&payment, &me);
    for node in [&a, &b] {
        node.edit(|w| w.balance_down = true);
    }
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_not_sent(reveal(&coin, &payment), &[&a, &b]);
}

/// The claim is sent only after its dry run succeeded: a reverting dry run sends nothing, keeps no transaction
/// (so the error is not recoverable), and the secret is in no request but the dry run's own.
#[test]
fn a_revealing_claim_whose_dry_run_reverts_is_not_signed_or_sent() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = claim_nodes(&payment, &me);
    for node in [&a, &b] {
        node.edit(|w| w.dry_run_reverts = true);
    }
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let failure = reveal(&coin, &payment).expect_err("a reverting dry run sends nothing");
    assert!(matches!(failure.error, TronSwapError::Reverted { .. }));
    assert!(failure.tx.is_none());
    assert!(matches!(TransactionErr::from(failure), TransactionErr::Plain(_)));
    assert_eq!(broadcast_count(&[&a, &b]), 0);
    let secret_hex = hex::encode(SECRET);
    for node in [&a, &b] {
        let requests = node.stub.requests();
        assert!(requests.iter().all(|(path, _)| path != "/wallet/broadcasthex"));
        for (path, body) in requests {
            if body.contains(&secret_hex) {
                assert_eq!(path, "/wallet/triggerconstantcontract", "the secret went to {path}");
            }
        }
    }
}

#[test]
fn a_secret_that_does_not_open_the_hash_is_never_sent() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let node = payment_node(0, &payment, &me, 1);
    let (_ctx, coin) = coin_over(&[&node], None, 1);
    let failure = block_on(spend_payment_with(
        &coin,
        &payment.to_bytes(),
        &[0x09; 32],
        &selected(&contract()),
        ClaimKind::RevealsSecret,
        FAST,
    ))
    .expect_err("refused");
    assert!(failure.tx.is_none());
    assert!(node.world.lock().unwrap().broadcasts.is_empty());
}

/// CRD ch.51 R100, ch.21 R21.B5: a receipt of our spend that both hosts agree is not a success is a mined and
/// failed transaction: the error carries the core's marker, and the transaction is kept.
#[test]
fn an_agreed_failed_receipt_of_our_spend_is_mined_and_failed_and_keeps_the_transaction() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = claim_nodes(&payment, &me);
    for node in [&a, &b] {
        node.edit(|w| w.broadcast_result = "REVERT".to_owned());
    }
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let failure = reveal(&coin, &payment).expect_err("a reverted spend");
    let sent = failure.tx.clone().expect("the transaction is kept");
    match &failure.error {
        TronSwapError::MinedAndFailed { txid: failed, .. } => assert_eq!(*failed, txid(&sent)),
        other => panic!("expected a mined and failed spend, got {other:?}"),
    }
    let text = TransactionErr::from(failure).get_plain_text_format();
    assert!(crate::swap_evidence::is_mined_and_failed(&text), "{text}");
    assert!(text.contains(&txid(&sent)), "{text}");
}

#[test]
fn a_spend_that_is_not_yet_at_depth_is_not_counted() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = claim_nodes(&payment, &me);
    // Five confirmations are required; the receipt's block is the head.
    let (_ctx, coin) = coin_over(&[&a, &b], None, 5);
    let failure = reveal(&coin, &payment).expect_err("not deep enough");
    assert!(matches!(failure.error, TronSwapError::NotYetFinal));
    assert!(failure.tx.is_some());
}

#[test]
fn our_refund_goes_to_the_selected_contract_with_our_own_payment() {
    let me = my_address_of_test_coin();
    let own = own_payment(&me);
    let (a, b) = (own_payment_node(0, &own, 1), own_payment_node(1, &own, 1));
    link(&[&a, &b]);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let tx = block_on(refund_payment_with(
        &coin,
        &own.to_bytes(),
        &secret_hash(),
        &selected(&contract()),
        FAST,
    ))
    .expect("the refund is confirmed");
    let (to, _, call) = super::call_of(&tx).unwrap();
    assert_eq!(to, contract());
    assert!(matches!(call, TronSwapCall::SenderRefund { .. }));
}

// ---- the hand-over of a refund to a recovery attempt --------------------------------------------------------------

/// The transactions, in hex, that the nodes were asked to broadcast, whether they took them or not.
fn broadcast_requests(nodes: &[&Node]) -> Vec<String> {
    nodes
        .iter()
        .flat_map(|node| node.stub.requests())
        .filter(|(path, _)| path == "/wallet/broadcasthex")
        .map(|(_, body)| {
            let request: Json = serde_json::from_str(&body).expect("a JSON request");
            request["transaction"].as_str().expect("a transaction").to_owned()
        })
        .collect()
}

/// What a recovery attempt of the refund of `own` over `nodes` is handed, and how the refund ended. Each built
/// transaction is noted with the number of broadcasts the nodes had been asked for at that moment. The attempt runs in
/// a relaxing scope, as `recover_funds_of_swap` runs it.
fn refund_handed_over(
    nodes: &Arc<(Node, Node)>,
    own: &TronSwapTx,
) -> (Vec<String>, Result<TronSwapTx, super::watch::OwnStepFailure>) {
    use crate::broadcast_watch::{watch_broadcasts, Recorder};
    use crate::one_host_refund::{within, OneHostScope};

    let (_ctx, coin) = coin_over(&[&nodes.0, &nodes.1], None, 1);
    let asked = nodes.clone();
    let recorder = Arc::new(Recorder {
        at_built: Some(Box::new(move || {
            format!("{} broadcasts", broadcast_requests(&[&asked.0, &asked.1]).len())
        })),
        ..Recorder::default()
    });
    let own = own.to_bytes();
    let (hash, contract) = (secret_hash(), selected(&contract()));
    let refund = refund_payment_with(&coin, &own, &hash, &contract, FAST);
    let result = block_on(watch_broadcasts(
        recorder.clone(),
        within(OneHostScope::relaxing(), refund),
    ));
    let events = recorder.events.lock().clone();
    (events, result)
}

/// T83, CRD ch.51 R114: inside a recovery attempt the refund of the own payment hands over its signed transaction
/// before a node is asked to broadcast it, and then that a node took it. It does so also when the other host is silent,
/// so that one host's answer sends the refund and its receipt is never agreed: what is handed over is the transaction
/// of the broadcast.
#[test]
fn t83_a_refund_hands_over_its_transaction_before_the_broadcast_and_then_accepted() {
    let me = my_address_of_test_coin();
    let own = own_payment(&me);
    for other_is_silent in [false, true] {
        let nodes = Arc::new((own_payment_node(0, &own, 1), own_payment_node(1, &own, 1)));
        link(&[&nodes.0, &nodes.1]);
        nodes.1.edit(|w| w.down = other_is_silent);

        let (events, result) = refund_handed_over(&nodes, &own);

        let took = nodes.0.world.lock().unwrap().broadcasts.clone();
        let took: Vec<_> = took
            .into_iter()
            .chain(nodes.1.world.lock().unwrap().broadcasts.clone())
            .collect();
        assert_eq!(took.len(), 1, "one refund is broadcast");
        assert!(
            events
                == vec![
                    format!("built {} (0 broadcasts)", hex::encode(took[0].to_bytes())),
                    "Accepted".to_owned(),
                ],
            "the refund that was broadcast is not handed over before its broadcast"
        );
        let kept = match result {
            Ok(tx) if !other_is_silent => tx,
            Err(failure) if other_is_silent => failure.tx.expect("the refund is kept"),
            _ => panic!("the refund did not end as its receipt says"),
        };
        assert_eq!(txid(&kept), txid(&took[0]));
    }
}

/// T83, CRD ch.51 R114 item 2: a refund that no node took is handed over with an unknown outcome and the text of the
/// failure, also when every node refused it. Its error and the kept transaction are those of a refund that nobody
/// watches.
#[test]
fn t83_a_refund_that_no_node_took_is_handed_over_with_an_unknown_outcome() {
    let me = my_address_of_test_coin();
    let own = own_payment(&me);
    let nodes = Arc::new((own_payment_node(0, &own, 1), own_payment_node(1, &own, 1)));
    for node in [&nodes.0, &nodes.1] {
        node.edit(|w| w.broadcast_refused = true);
    }

    let (events, result) = refund_handed_over(&nodes, &own);

    let failure = result.expect_err("no node took the refund");
    let kept = failure.tx.clone().expect("the refund is kept");
    let kept_hex = hex::encode(kept.to_bytes());
    let asked = broadcast_requests(&[&nodes.0, &nodes.1]);
    assert!(
        !asked.is_empty() && asked.iter().all(|tx| *tx == kept_hex),
        "the kept refund is not the one of the broadcast"
    );
    assert_eq!(events.len(), 2, "not one transaction and one outcome");
    assert!(
        events[0] == format!("built {kept_hex} (0 broadcasts)"),
        "the refund is not handed over before its broadcast"
    );
    assert!(events[1].starts_with("Unknown("), "{}", events[1]);
    assert!(events[1].contains("refused"), "{}", events[1]);

    let (_ctx, coin) = coin_over(&[&nodes.0, &nodes.1], None, 1);
    let (unwatched, unwatched_kept) = refund_text(&coin, &own);
    assert_eq!(TransactionErr::from(failure).get_plain_text_format(), unwatched);
    assert!(unwatched_kept);
}

/// T83, CRD ch.51 R114: a refund that ends before it is signed, and a claim of either kind, hand over nothing.
#[test]
fn t83_a_claim_and_an_unsigned_refund_hand_over_nothing() {
    use crate::broadcast_watch::{watch_broadcasts, Recorder};
    let me = my_address_of_test_coin();
    let own = own_payment(&me);
    let nodes = Arc::new((own_payment_node(0, &own, 2), own_payment_node(1, &own, 2)));
    let (events, result) = refund_handed_over(&nodes, &own);
    assert!(result.is_err());
    assert!(events.is_empty(), "a refund that was not signed is handed over");

    let payment = good_payment(&me);
    for kind in [ClaimKind::RevealsSecret, ClaimKind::SecretPublic] {
        let (a, b) = claim_nodes(&payment, &me);
        let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
        let recorder = Arc::new(Recorder::default());
        let (bytes, contract) = (payment.to_bytes(), selected(&contract()));
        let claim = spend_payment_with(&coin, &bytes, &SECRET, &contract, kind, FAST);
        block_on(watch_broadcasts(recorder.clone(), claim)).expect("the claim is confirmed");
        assert_eq!(broadcast_count(&[&a, &b]), 1, "{kind:?}");
        assert!(recorder.events.lock().is_empty(), "a claim is handed over: {kind:?}");
    }
}

// ---- the claim whose secret is public (taker claims the maker payment) -----------------------------------------

// One node, named as the evidence node, so that its receipt alone confirms the claim (CRD ch.51 R100).

fn public_claim(coin: &EthCoin, payment: &TronSwapTx) -> Result<TronSwapTx, super::watch::OwnStepFailure> {
    block_on(spend_payment_with(
        coin,
        &payment.to_bytes(),
        &SECRET,
        &selected(&contract()),
        ClaimKind::SecretPublic,
        FAST,
    ))
}

#[test]
fn a_public_secret_claim_is_sent_despite_a_reverting_dry_run_with_the_fallback_fee_limit() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let node = payment_node(0, &payment, &me, 1);
    node.edit(|w| w.dry_run_reverts = true);
    let (_ctx, coin) = coin_over(&[&node], Some(0), 1);
    let tx = public_claim(&coin, &payment).expect("the claim is sent anyway");
    assert_eq!(tx.raw().fee_limit, PUBLIC_SECRET_CLAIM_FALLBACK_FEE_LIMIT_SUN as i64);
    let sent = node.world.lock().unwrap().broadcasts.clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].raw().fee_limit,
        PUBLIC_SECRET_CLAIM_FALLBACK_FEE_LIMIT_SUN as i64
    );
}

#[test]
fn a_public_secret_claim_has_no_time_gate() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let node = payment_node(0, &payment, &me, 1);
    // The chain time is long past the lock time.
    node.edit(|w| {
        w.solid_time_ms = Some((i64::from(LOCK_TIME) + 100_000) * 1000);
    });
    let (_ctx, coin) = coin_over(&[&node], Some(0), 1);
    public_claim(&coin, &payment).expect("sent past the lock time");
}

#[test]
fn a_public_secret_claim_is_not_sent_when_the_payment_is_refunded_or_spent() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    for state in [3, 2] {
        let node = payment_node(0, &payment, &me, state);
        let (_ctx, coin) = coin_over(&[&node], None, 1);
        let failure = public_claim(&coin, &payment).expect_err("no send");
        assert!(matches!(failure.error, TronSwapError::Mismatch { .. }), "state {state}");
        assert!(node.world.lock().unwrap().broadcasts.is_empty());
    }
}

#[test]
fn a_failed_state_read_does_not_block_a_public_secret_claim() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let node = payment_node(0, &payment, &me, 1);
    node.edit(|w| w.ordinary = None);
    let (_ctx, coin) = coin_over(&[&node], Some(0), 1);
    public_claim(&coin, &payment).expect("sent although the read failed");
}

// ---- the search window of the wait, and the transaction id of a validated payment ---------------------------------

/// The wait remembers the last read that showed the payment unspent and searches from there: the claim lies beyond
/// the walk cap counted from the payment and within it counted from that read.
#[test]
fn the_wait_searches_from_the_last_unspent_read_not_from_the_payment() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let spend = the_spend(&me);
    let log = spent_log(&contract(), pay_id(), SECRET);
    let node = Node::start(0, {
        let mut world = World::new()
            .with_state(expected_hash(&me), u64::from(LOCK_TIME), 1)
            .with_tx(&payment, PAYMENT_BLOCK, "SUCCESS", vec![])
            .with_tx(&spend, 505, "SUCCESS", vec![log]);
        world.head_number = 500;
        world
    });
    let (_ctx, coin) = coin_over(&[&node], None, 1);
    let world = node.world.clone();
    // The claim is reported once the wait has read the payment unspent, at the head block 500 it read just before.
    let helper = std::thread::spawn(move || {
        let started = std::time::Instant::now();
        while world.lock().unwrap_or_else(|e| e.into_inner()).ordinary_reads == 0 {
            assert!(started.elapsed().as_secs() < 60, "the wait never read the payment");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut w = world.lock().unwrap_or_else(|e| e.into_inner());
        w.head_number = 510;
        w.ordinary = Some(Rec {
            hash: expected_hash(&my_address_of_test_coin()),
            lock: u64::from(LOCK_TIME),
            state: 2,
        });
    });
    let caps = Caps {
        event_pages: 3,
        walk_blocks: 20,
    };
    // A safety bound only: the claim is found at the first read after it lands.
    let wait_until = common::now_ms() / 1000 + 60;
    let found = block_on(wait_for_spend_with(
        &coin,
        &payment.to_bytes(),
        wait_until,
        &selected(&contract()),
        0.05,
        caps,
    ))
    .expect("the claim is found from the last unspent read");
    helper.join().unwrap();
    assert_eq!(found, spend);
    // Counted from the payment (block 100) the claim at block 505 is far beyond the cap of 20 blocks.
    assert!(505 - PAYMENT_BLOCK > caps.walk_blocks);
}

#[test]
fn a_transaction_the_node_returns_under_another_id_is_refused() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let other = call_tx(
        &counterparty().1,
        &contract(),
        &payment_call(me.clone(), u64::from(LOCK_TIME)),
        UNITS as i64 + 7,
    );
    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 1));
    for node in [&a, &b] {
        node.edit(|w| {
            w.txs.insert(txid(&payment), other.clone());
        });
    }
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_mismatch(validate(&coin, &payment, &contract()), "transaction id");
}

/// The node that gave the state lagged the node that gave the head: the claim lies one block before the start
/// recorded from the last unspent read, and the search from the payment finds it.
#[test]
fn the_wait_falls_back_to_the_payment_when_the_claim_lies_before_the_recorded_start() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let spend = the_spend(&me);
    let log = spent_log(&contract(), pay_id(), SECRET);
    let node = Node::start(0, {
        let mut world = World::new()
            .with_state(expected_hash(&me), u64::from(LOCK_TIME), 1)
            .with_tx(&payment, 497, "SUCCESS", vec![])
            // The recorded start is block 499 (head 500, minus the one-block overlap); the claim is at 498.
            .with_tx(&spend, 498, "SUCCESS", vec![log]);
        world.head_number = 500;
        world
    });
    let (_ctx, coin) = coin_over(&[&node], None, 1);
    let world = node.world.clone();
    // The claim is reported once the wait has read the payment unspent, at the head block 500 it read just before.
    let helper = std::thread::spawn(move || {
        let started = std::time::Instant::now();
        while world.lock().unwrap_or_else(|e| e.into_inner()).ordinary_reads == 0 {
            assert!(started.elapsed().as_secs() < 60, "the wait never read the payment");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let mut w = world.lock().unwrap_or_else(|e| e.into_inner());
        w.head_number = 510;
        w.ordinary = Some(Rec {
            hash: expected_hash(&my_address_of_test_coin()),
            lock: u64::from(LOCK_TIME),
            state: 2,
        });
    });
    let caps = Caps {
        event_pages: 3,
        walk_blocks: 20,
    };
    // A safety bound only: the claim is found at the first read after it is reported.
    let wait_until = common::now_ms() / 1000 + 60;
    let found = block_on(wait_for_spend_with(
        &coin,
        &payment.to_bytes(),
        wait_until,
        &selected(&contract()),
        0.05,
        caps,
    ))
    .expect("the claim before the recorded start is found from the payment");
    helper.join().unwrap();
    assert_eq!(found, spend);
}

// ---- the refund gate through `can_refund_htlc` ---------------------------------------------------------------------

fn trait_gate(coin: &EthCoin, lock: u64) -> Result<CanRefundHtlc, String> {
    use crate::SwapOps;
    use futures::compat::Future01CompatExt;
    block_on(coin.can_refund_htlc(lock).compat())
}

#[test]
fn can_refund_htlc_of_a_tron_coin_waits_before_the_lock_and_refunds_after_it_on_two_nodes() {
    let lock = i64::from(LOCK_TIME);
    let (a, b) = (gate_node(0, lock - 100, 1), gate_node(1, lock - 100, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(matches!(
        trait_gate(&coin, u64::from(LOCK_TIME)),
        Ok(CanRefundHtlc::HaveToWait(101))
    ));
    let (a, b) = (gate_node(0, lock + 5, 1), gate_node(1, lock + 9, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(matches!(
        trait_gate(&coin, u64::from(LOCK_TIME)),
        Ok(CanRefundHtlc::CanRefundNow)
    ));
}

#[test]
fn can_refund_htlc_of_a_tron_coin_is_an_error_when_the_evidence_is_undetermined() {
    let lock = i64::from(LOCK_TIME);
    // The nodes disagree.
    let (a, b) = (gate_node(0, lock + 5, 1), gate_node(1, lock - 5, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(trait_gate(&coin, u64::from(LOCK_TIME)).is_err());
    // One node does not answer.
    let (a, b) = (gate_node(0, lock + 5, 1), gate_node(1, lock + 5, 1));
    b.edit(|w| w.solid_time_ms = None);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(trait_gate(&coin, u64::from(LOCK_TIME)).is_err());
}

// ---- a TRC20 leg and the token's transfer-fee setting ----------------------------------------------------------

fn trc20_payment_validation(rate: Option<u64>, maximum: Option<u64>) -> Result<(), TronSwapError> {
    let token = TronAddress::parse(crate::eth::tron::wallet_path_tests::TRC20_CONTRACT).unwrap();
    let (_, cp) = counterparty();
    let me = my_address_of_test_coin();
    let payment = call_tx(
        &cp,
        &contract(),
        &TronSwapCall::Erc20Payment {
            id: pay_id(),
            amount: U256::from(UNITS),
            token: token.clone(),
            receiver: me.clone(),
            secret_hash: secret_hash(),
            lock_time: u64::from(LOCK_TIME),
        },
        0,
    );
    let hash = tron_payment_hash(&me, &cp, &secret_hash(), Some(&token), U256::from(UNITS));
    let node = |index| {
        let mut world =
            World::new()
                .with_state(hash, u64::from(LOCK_TIME), 1)
                .with_tx(&payment, PAYMENT_BLOCK, "SUCCESS", vec![]);
        world.rate = rate;
        world.maximum = maximum;
        Node::start(index, world)
    };
    let (a, b) = (node(0), node(1));
    let urls = [a.url(), b.url()];
    let (_ctx, coin) = block_on(crate::eth::tron::wallet_path_tests::trc20_coin_over(
        &[urls[0].as_str(), urls[1].as_str()],
        6,
    ));
    validate(&coin, &payment, &contract())
}

#[test]
fn a_trc20_payment_is_refused_when_the_token_takes_a_transfer_fee() {
    assert_mismatch(
        trc20_payment_validation(Some(10), Some(1_000_000)),
        "token transfer fee",
    );
    // A rate and no readable maximum is a fee too.
    assert_mismatch(trc20_payment_validation(Some(10), None), "token transfer fee");
}

#[test]
fn a_trc20_payment_is_accepted_when_the_transfer_fee_is_zero_or_the_token_has_no_getters() {
    trc20_payment_validation(Some(0), Some(1_000_000)).expect("a zero rate");
    trc20_payment_validation(Some(10), Some(0)).expect("a zero maximum");
    trc20_payment_validation(None, None).expect("no getters");
}

// ---- the undetermined marker of the core (ch.51 R100 item 9, ch.21 R21.11D.1) -----------------------------------

/// What every undetermined error of the watch side must be: it passes the engine's marker test, names no node URL and
/// still names the fix.
fn assert_marked(text: &str, nodes: &[&Node]) {
    assert!(
        crate::swap_evidence::is_undetermined(text),
        "the error is not marked undetermined"
    );
    assert!(
        text.starts_with(crate::swap_evidence::UNDETERMINED_PREFIX),
        "the error does not start with the marker"
    );
    assert!(!text.contains("://"), "the error holds a URL scheme");
    for node in nodes {
        assert!(!text.contains(&node.url()), "the error holds a node URL");
    }
    assert!(
        text.contains("swap_evidence_node"),
        "the error does not name swap_evidence_node"
    );
    assert!(text.contains("another host"), "the error does not name another host");
}

/// The undetermined error of a trusted node that did not answer: marked, no URL, and the advice about that node.
fn assert_trusted_silent(text: &str, nodes: &[&Node]) {
    assert!(
        crate::swap_evidence::is_undetermined(text),
        "the error is not marked undetermined"
    );
    assert!(
        text.starts_with(crate::swap_evidence::UNDETERMINED_PREFIX),
        "the error does not start with the marker"
    );
    assert!(!text.contains("://"), "the error holds a URL scheme");
    for node in nodes {
        assert!(!text.contains(&node.url()), "the error holds a node URL");
    }
    assert!(
        text.contains("the node named by swap_evidence_node did not answer"),
        "the error does not name the silent trusted node"
    );
    assert!(
        text.contains("remove swap_evidence_node"),
        "the error does not advise removing swap_evidence_node"
    );
    assert!(
        !text.contains("add a node on another host"),
        "the error gives the two-node advice"
    );
}

/// What a determined error is: no marker.
fn assert_not_marked(text: &str) {
    assert!(
        !crate::swap_evidence::is_undetermined(text),
        "the error is not marked undetermined"
    );
}

#[test]
fn the_refund_gate_error_of_an_undetermined_read_carries_the_marker() {
    let lock = i64::from(LOCK_TIME);
    // Two nodes that disagree.
    let (a, b) = (gate_node(0, lock + 5, 1), gate_node(1, lock - 5, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_marked(&gate(&coin).err().expect("undetermined").to_string(), &[&a, &b]);
    // The same through the coin's `can_refund_htlc`, whose error is a string.
    assert_marked(
        &trait_gate(&coin, u64::from(LOCK_TIME)).err().expect("undetermined"),
        &[&a, &b],
    );
    // One of two nodes does not answer.
    let (a, b) = (gate_node(0, lock + 5, 1), gate_node(1, lock + 5, 1));
    b.edit(|w| w.solid_time_ms = None);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_marked(&gate(&coin).err().expect("undetermined").to_string(), &[&a, &b]);
    // The trusted node does not answer: its own advice, not the two-node one.
    let (a, b) = (gate_node(0, lock + 5, 1), gate_node(1, lock + 5, 1));
    a.edit(|w| w.solid_time_ms = None);
    let (_ctx, coin) = coin_over(&[&a, &b], Some(0), 1);
    assert_trusted_silent(&gate(&coin).err().expect("undetermined").to_string(), &[&a, &b]);
    assert_trusted_silent(
        &trait_gate(&coin, u64::from(LOCK_TIME)).err().expect("undetermined"),
        &[&a, &b],
    );
    // A single node.
    let (a, b) = (gate_node(0, lock + 5, 1), gate_node(1, lock + 5, 1));
    b.edit(|w| w.solid_time_ms = None);
    let (_ctx, coin) = coin_over(&[&a], None, 1);
    assert_marked(&gate(&coin).err().expect("undetermined").to_string(), &[&a]);
    assert_marked(
        &trait_gate(&coin, u64::from(LOCK_TIME)).err().expect("undetermined"),
        &[&a],
    );
    // A determined outcome is no error at all: two agreeing nodes before the lock wait.
    let (a, b) = (gate_node(0, lock - 100, 1), gate_node(1, lock - 40, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(matches!(gate(&coin), Ok(CanRefundHtlc::HaveToWait(_))));
}

#[test]
fn the_search_error_of_an_undetermined_read_carries_the_marker() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 2));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_marked(
        &search(&coin, &payment, CAPS).expect_err("undetermined").to_string(),
        &[&a, &b],
    );
    // A single node.
    let a = payment_node(0, &payment, &me, 1);
    let (_ctx, coin) = coin_over(&[&a], None, 1);
    assert_marked(
        &search(&coin, &payment, CAPS).expect_err("undetermined").to_string(),
        &[&a],
    );
    // A determined error: the payment is uninitialized on both nodes.
    let (a, b) = (payment_node(0, &payment, &me, 0), payment_node(1, &payment, &me, 0));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_not_marked(&search(&coin, &payment, CAPS).expect_err("a mismatch").to_string());
}

#[test]
fn the_validation_error_of_an_undetermined_read_carries_the_marker() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 2));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_marked(
        &validate(&coin, &payment, &contract())
            .expect_err("undetermined")
            .to_string(),
        &[&a, &b],
    );
    // A single node.
    let a = payment_node(0, &payment, &me, 1);
    let (_ctx, coin) = coin_over(&[&a], None, 1);
    assert_marked(
        &validate(&coin, &payment, &contract())
            .expect_err("undetermined")
            .to_string(),
        &[&a],
    );
    // Determined errors: a mismatch, and a reverted receipt.
    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_not_marked(
        &validate(&coin, &payment, &other_contract())
            .expect_err("a mismatch")
            .to_string(),
    );
    let reverted = |index| {
        Node::start(
            index,
            World::new()
                .with_state(expected_hash(&me), u64::from(LOCK_TIME), 1)
                .with_tx(&payment, PAYMENT_BLOCK, "REVERT", vec![]),
        )
    };
    let (a, b) = (reverted(0), reverted(1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_not_marked(
        &validate(&coin, &payment, &contract())
            .expect_err("reverted")
            .to_string(),
    );
}

#[test]
fn the_revealing_claim_error_of_an_undetermined_read_carries_the_marker() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 2));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let text = assert_not_sent(reveal(&coin, &payment), &[&a, &b]);
    assert_marked(&text, &[&a, &b]);
    // A single node.
    let a = payment_node(0, &payment, &me, 1);
    let (_ctx, coin) = coin_over(&[&a], None, 1);
    assert_marked(&assert_not_sent(reveal(&coin, &payment), &[&a]), &[&a]);
    // A determined refusal: the agreed state is spent.
    let (a, b) = (payment_node(0, &payment, &me, 2), payment_node(1, &payment, &me, 2));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_not_marked(&assert_not_sent(reveal(&coin, &payment), &[&a, &b]));
}

#[test]
fn the_refund_error_of_an_undetermined_read_carries_the_marker() {
    let me = my_address_of_test_coin();
    let own = own_payment(&me);
    let refund = |nodes: &[&Node]| {
        let (_ctx, coin) = coin_over(nodes, None, 1);
        let failure = block_on(refund_payment_with(
            &coin,
            &own.to_bytes(),
            &secret_hash(),
            &selected(&contract()),
            FAST,
        ))
        .expect_err("no refund");
        assert!(failure.tx.is_none());
        // The text the engine sees is the one of the `TransactionErr` the failure becomes.
        match TransactionErr::from(failure) {
            TransactionErr::Plain(text) => text,
            other => panic!("expected a plain error, got {other:?}"),
        }
    };
    let (a, b) = (own_payment_node(0, &own, 1), own_payment_node(1, &own, 2));
    assert_marked(&refund(&[&a, &b]), &[&a, &b]);
    let a = own_payment_node(0, &own, 1);
    assert_marked(&refund(&[&a]), &[&a]);
    // A determined refusal: both nodes say the payment is spent.
    let (a, b) = (own_payment_node(0, &own, 2), own_payment_node(1, &own, 2));
    assert_not_marked(&refund(&[&a, &b]));
}

// ---- the already-sent read of our own payment (CRD ch.51 R100, ch.21 §21.11D) ------------------------------------

/// The already-sent read of the test swap's own payment to the selected contract.
fn already_sent(coin: &EthCoin) -> Result<Option<TransactionEnum>, String> {
    use futures::compat::Future01CompatExt;
    block_on(
        crate::SwapOps::check_if_my_payment_sent(coin, LOCK_TIME, &[], &[], &secret_hash(), 0, &selected(&contract()))
            .compat(),
    )
}

/// Panics unless `answer` is an undetermined read: an error that carries the core's marker.
fn assert_undetermined(answer: Result<Option<TransactionEnum>, String>) -> String {
    match answer {
        Err(text) => {
            assert!(crate::swap_evidence::is_undetermined(&text), "{text}");
            text
        },
        Ok(found) => panic!(
            "expected an undetermined read, got a determined answer (payment found: {})",
            found.is_some()
        ),
    }
}

/// One host that answers "uninitialized" while the other host of the policy does not answer is no agreement: the
/// already-sent read is undetermined, with the core's marker, and never "not sent".
#[test]
fn one_uninitialized_answer_with_the_other_host_silent_is_undetermined() {
    let a = Node::start(0, World::new().with_state([0; 32], u64::from(LOCK_TIME), 0));
    // No payment record: the node fails the read of `payments(id)`.
    let b = Node::start(1, World::new());
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_undetermined(already_sent(&coin));
}

/// Sets the head block time of every node in `nodes` to `time_ms`.
fn set_heads(nodes: &[&Node], time_ms: i64) {
    for node in nodes {
        node.edit(|w| w.head_time_ms = time_ms);
    }
}

/// A node whose payment record of the test swap is in `state` (0: uninitialized), with no stored hash.
fn record_node(index: u8, state: u8) -> Node {
    Node::start(index, World::new().with_state([0; 32], u64::from(LOCK_TIME), state))
}

/// The head time every node of a fresh [`World`] reports.
fn head_of(node: &Node) -> i64 { node.world.lock().unwrap().head_time_ms }

/// Two hosts that agree the payment is uninitialized answer "not sent" only once their head time is past the bound
/// plus the grace of 30 s. After a restart (no payment transaction built in this process) the bound is the agreed
/// head time of the first agreed read plus 60 s: that read itself is undetermined.
#[test]
fn not_sent_needs_two_agreeing_hosts_past_the_first_read_bound_plus_the_grace() {
    let (a, b) = (record_node(0, 0), record_node(1, 0));
    let first = head_of(&a);
    set_heads(&[&a, &b], first);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);

    let text = assert_undetermined(already_sent(&coin));
    assert!(text.contains("first agreed read"), "{text}");
    // At the bound plus the grace, not past it: still undetermined.
    set_heads(&[&a, &b], first + 60_000 + 30_000);
    assert_undetermined(already_sent(&coin));
    set_heads(&[&a, &b], first + 60_000 + 30_001);
    assert_eq!(already_sent(&coin).map(|found| found.is_none()), Ok(true));
}

/// Two hosts that disagree on the record, or on whether their head is past the bound, leave the read undetermined;
/// so does a host that fails, whatever the time.
#[test]
fn a_disputed_or_failed_read_is_undetermined_at_any_head_time() {
    // The record differs.
    let (a, b) = (record_node(0, 0), record_node(1, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let first = head_of(&a);
    assert_undetermined(already_sent(&coin));
    set_heads(&[&a, &b], first + 1_000_000);
    assert_undetermined(already_sent(&coin));

    // Both uninitialized, one head past the bound plus the grace and the other not.
    let (a, b) = (record_node(0, 0), record_node(1, 0));
    let first = head_of(&a);
    set_heads(&[&a, &b], first);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_undetermined(already_sent(&coin));
    a.edit(|w| w.head_time_ms = first + 1_000_000);
    b.edit(|w| w.head_time_ms = first + 60_000);
    assert_undetermined(already_sent(&coin));

    // One host fails the read of `payments(id)`.
    let (a, b) = (record_node(0, 0), Node::start(1, World::new()));
    let first = head_of(&a);
    set_heads(&[&a, &b], first);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_undetermined(already_sent(&coin));
    set_heads(&[&a, &b], first + 1_000_000);
    assert_undetermined(already_sent(&coin));
}

/// A payment signed before a restart can enter a block after the first agreed "uninitialized" read, inside its
/// expiration: no read before the bound plus the grace answers "not sent", and the read after it finds the payment
/// in the record.
#[test]
fn a_payment_that_lands_after_the_first_uninitialized_read_is_never_not_sent() {
    let (a, b) = (record_node(0, 0), record_node(1, 0));
    let first = head_of(&a);
    set_heads(&[&a, &b], first);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    for later in [0, 3_000, 30_000, 59_000] {
        set_heads(&[&a, &b], first + later);
        assert_undetermined(already_sent(&coin));
    }
    // The payment enters the block after the last read, inside its expiration.
    let me = me(&coin);
    for node in [&a, &b] {
        node.edit(|w| {
            w.ordinary = Some(Rec {
                hash: expected_hash(&me),
                lock: u64::from(LOCK_TIME),
                state: 1,
            })
        });
    }
    set_heads(&[&a, &b], first + 95_000);
    // The node list serves no account listing, so the payment's transaction is not found: undetermined, not "not
    // sent".
    assert_undetermined(already_sent(&coin));
}

/// After a restart the bound counts from the agreed head time of the first agreed read of the swap id in the new
/// process; a later read does not move it.
#[test]
fn after_a_restart_the_bound_counts_from_the_first_agreed_head_time() {
    let (a, b) = (record_node(0, 0), record_node(1, 0));
    let first = head_of(&a);
    set_heads(&[&a, &b], first);
    let (_ctx, earlier) = coin_over(&[&a, &b], None, 1);
    assert_undetermined(already_sent(&earlier));

    // The process starts again: the coin's record is empty.
    let restart = first + 100_000;
    set_heads(&[&a, &b], restart);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_undetermined(already_sent(&coin));
    // Past the bound of the earlier process, not past the new one.
    set_heads(&[&a, &b], restart + 50_000);
    assert_undetermined(already_sent(&coin));
    set_heads(&[&a, &b], restart + 90_000);
    assert_undetermined(already_sent(&coin));
    set_heads(&[&a, &b], restart + 90_001);
    assert_eq!(already_sent(&coin).map(|found| found.is_none()), Ok(true));
}

/// Within a run the bound is the expiration of the latest payment transaction this process built, recorded before
/// its broadcast; no first-read bound applies then.
#[test]
fn within_a_run_the_bound_is_the_expiration_of_the_latest_built_payment() {
    let (a, b) = (record_node(0, 0), record_node(1, 0));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let built = send_own_payment(&coin).expect("the payment is sent");
    let expiration = built.raw().expiration;

    set_heads(&[&a, &b], expiration + 30_000);
    assert_undetermined(already_sent(&coin));
    set_heads(&[&a, &b], expiration + 30_001);
    assert_eq!(already_sent(&coin).map(|found| found.is_none()), Ok(true));
}

/// The test swap's own payment of 5 TRX to the counterparty through the coin, to the selected contract.
fn send_own_payment(coin: &EthCoin) -> Result<TronSwapTx, TransactionErr> {
    use futures::compat::Future01CompatExt;
    let tx = block_on(
        crate::SwapOps::send_maker_payment(
            coin,
            LOCK_TIME,
            &[],
            &counterparty().0,
            &secret_hash(),
            amount(),
            &selected(&contract()),
        )
        .compat(),
    )?;
    match tx {
        TransactionEnum::TronTransaction(tx) => Ok(tx),
        _ => panic!("a TRON coin sends a TRON transaction"),
    }
}

/// After a failed send the read answers from the same agreed, gated read: undetermined until the agreed head is past
/// the kept transaction's expiration plus the grace, then "not sent". Nothing is broadcast again, and a kept
/// transaction that is not the swap's payment call has no read.
#[test]
fn after_a_failed_send_the_read_is_the_gated_agreed_read_and_nothing_is_rebroadcast() {
    use futures::compat::Future01CompatExt;
    let (a, b) = (record_node(0, 0), record_node(1, 0));
    for node in [&a, &b] {
        node.edit(|w| w.broadcast_refused = true);
    }
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let error = send_own_payment(&coin).expect_err("the broadcast is refused");
    let kept = error.get_tx().expect("the signed payment is kept");
    let TransactionEnum::TronTransaction(kept_tron) = &kept else {
        panic!("a TRON coin keeps a TRON transaction");
    };
    let expiration = kept_tron.raw().expiration;
    let read = || {
        crate::SwapOps::check_if_my_payment_sent_after_failed_send(
            &coin,
            &kept,
            LOCK_TIME,
            &secret_hash(),
            0,
            &selected(&contract()),
        )
        .map(|read| block_on(read.compat()))
    };

    assert_undetermined(read().expect("a TRON payment has the read"));
    set_heads(&[&a, &b], expiration + 30_000);
    assert_undetermined(read().expect("a TRON payment has the read"));
    set_heads(&[&a, &b], expiration + 30_001);
    assert_eq!(
        read()
            .expect("a TRON payment has the read")
            .map(|found| found.is_none()),
        Ok(true)
    );

    let before = broadcast_count(&[&a, &b]);
    let rebroadcast = block_on(crate::SwapOps::rebroadcast_payment_after_failed_send(
        &coin,
        &kept,
        LOCK_TIME,
        &secret_hash(),
        &selected(&contract()),
    ));
    assert!(rebroadcast.is_none());
    assert_eq!(broadcast_count(&[&a, &b]), before, "nothing is broadcast again");

    // A kept transaction of another swap id is not this swap's payment call.
    let other: TransactionEnum = call_tx(
        &me(&coin),
        &contract(),
        &TronSwapCall::EthPayment {
            id: [0x44; 32],
            receiver: counterparty().1,
            secret_hash: secret_hash(),
            lock_time: u64::from(LOCK_TIME),
        },
        UNITS as i64,
    )
    .into();
    assert!(crate::SwapOps::check_if_my_payment_sent_after_failed_send(
        &coin,
        &other,
        LOCK_TIME,
        &secret_hash(),
        0,
        &selected(&contract()),
    )
    .is_none());
}

// ---- the readiness check before a swap starts (CRD ch.51 R100) ---------------------------------------------------

/// A TRX coin named `ticker` over the nodes, the node at `evidence` named as the evidence node when given. Each
/// readiness test has its own ticker, so its probes are recorded under a scope of its own.
fn platform_named(ticker: &str, nodes: &[&Node], evidence: Option<usize>) -> EthCoin {
    let urls: Vec<String> = nodes.iter().map(|node| node.url()).collect();
    let mut request = json!({ "urls": urls });
    if let Some(index) = evidence {
        request["swap_evidence_node"] = json!(urls[index]);
    }
    let mut key = [0u8; 32];
    key[31] = 1;
    block_on(tron_coin_from_conf_and_request_with_switch(
        &strict_ctx(),
        ticker,
        &json!({}),
        &request,
        &key,
        CoinProtocol::TRX { network: Network::Nile },
        false,
    ))
    .expect("a TRX coin activates against stub nodes")
}

/// A TRC20 coin of the platform `platform` over the nodes.
fn token_named(ticker: &str, platform: &str, nodes: &[&Node]) -> EthCoin {
    let urls: Vec<String> = nodes.iter().map(|node| node.url()).collect();
    let mut key = [0u8; 32];
    key[31] = 1;
    block_on(tron_coin_from_conf_and_request_with_switch(
        &strict_ctx(),
        ticker,
        &json!({ "decimals": 6 }),
        &json!({ "urls": urls }),
        &key,
        CoinProtocol::TRC20 {
            platform: platform.to_owned(),
            contract_address: crate::eth::tron::wallet_path_tests::TRC20_CONTRACT.to_owned(),
        },
        false,
    ))
    .expect("a TRC20 coin activates against stub nodes")
}

/// How many readiness probes (`/walletsolidity/getnowblock`) the node got so far.
fn probes(node: &Node) -> usize {
    node.stub
        .requests()
        .iter()
        .filter(|(path, _)| path == "/walletsolidity/getnowblock")
        .count()
}

fn ready(coin: &EthCoin) -> Result<(), String> { block_on(crate::MmCoin::swap_evidence_ready(coin)) }

/// Two answering hosts: ready. Each host is probed once, and not again within the window.
#[test]
fn a_tron_coin_with_two_answering_hosts_is_ready_and_probes_once_per_window() {
    let (a, b) = (Node::start(0, World::new()), Node::start(1, World::new()));
    let coin = platform_named("TRXRDYA", &[&a, &b], None);
    assert_eq!(ready(&coin), Ok(()));
    assert_eq!((probes(&a), probes(&b)), (1, 1));
    assert_eq!(ready(&coin), Ok(()));
    assert_eq!((probes(&a), probes(&b)), (1, 1), "no probe again within the window");
}

/// One host down: not ready, with the core's kind and text, which name the coin and no host.
#[test]
fn a_tron_coin_with_one_host_down_is_not_ready() {
    let (a, b) = (Node::start(0, World::new()), Node::start(1, World::new()));
    b.edit(|w| w.solid_time_ms = None);
    let coin = platform_named("TRXRDYB", &[&a, &b], None);
    assert_eq!(
        ready(&coin),
        Err(crate::swap_evidence::not_ready_text(
            "TRXRDYB",
            crate::swap_evidence::NotReadyKind::TooFewHostsAnswering
        ))
    );
}

/// A trusted node: not ready while it does not answer, and the other node never stands in for it; ready while it
/// answers, whatever the other node does.
#[test]
fn a_tron_coin_with_a_trusted_node_is_ready_only_while_that_node_answers() {
    let (a, b) = (Node::start(0, World::new()), Node::start(1, World::new()));
    b.edit(|w| w.solid_time_ms = None);
    let coin = platform_named("TRXRDYC", &[&a, &b], Some(1));
    assert_eq!(
        ready(&coin),
        Err(crate::swap_evidence::not_ready_text(
            "TRXRDYC",
            crate::swap_evidence::NotReadyKind::TrustedNodeSilent
        ))
    );
    assert_eq!(probes(&a), 0, "another node never stands in for the trusted one");

    let (a, b) = (Node::start(0, World::new()), Node::start(1, World::new()));
    a.edit(|w| w.solid_time_ms = None);
    let coin = platform_named("TRXRDYD", &[&a, &b], Some(1));
    assert_eq!(ready(&coin), Ok(()));
}

/// A platform and its token share one probe per host per window: the token's check sends no probe of its own.
#[test]
fn a_tron_platform_and_its_token_share_one_probe_per_host() {
    let (a, b) = (Node::start(0, World::new()), Node::start(1, World::new()));
    let platform = platform_named("TRXRDYE", &[&a, &b], None);
    let token = token_named("USDT-TRXRDYE", "TRXRDYE", &[&a, &b]);
    assert_eq!(ready(&platform), Ok(()));
    assert_eq!(ready(&token), Ok(()));
    assert_eq!((probes(&a), probes(&b)), (1, 1));
}

/// The probe asks the node's solidified head block and is bounded by the probe bound it is given, not by the
/// client's cutoff of 10 s.
#[test]
fn the_tron_readiness_probe_is_bounded_by_the_probe_bound() {
    use crate::eth::tron::swap::watch::solidified_head_answers;
    let answering = Node::start(0, World::new());
    let api = TronApiClient::new("TRX", vec![TronNode::plain(answering.url())]);
    assert!(block_on(solidified_head_answers(&api, 0, 2.)));
    assert_eq!(probes(&answering), 1);

    // A node that takes 3 s to answer.
    let slow = StubNode::start(|_, _| {
        std::thread::sleep(std::time::Duration::from_secs(3));
        Reply::ok(&now_block(1, BLOCK_TIME_MS))
    });
    let api = TronApiClient::new("TRX", vec![TronNode::plain(slow.url())]);
    let started = std::time::Instant::now();
    assert!(!block_on(solidified_head_answers(&api, 0, 0.3)));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

// ---- the agreed depth of a receipt (CRD ch.51 R100, ch.21 R21.B5) -------------------------------------------------

/// The engine's confirmation wait of `tx` at depth `confirmations`, with a window of about one second and one read
/// a second.
fn confirm(coin: &EthCoin, tx: &TronSwapTx, confirmations: u64) -> Result<(), TronSwapError> {
    let wait_until = common::now_ms() / 1000 + 1;
    block_on(super::watch::wait_for_confirmations(
        coin,
        &tx.to_bytes(),
        confirmations,
        wait_until,
        1,
    ))
}

/// CRD ch.51 R100, ch.21 R21.B5: a transaction is confirmed only on the receipt and the solidified head of both
/// hosts of the policy. One host's receipt and head, while the other host does not answer, confirm nothing: the
/// answer is undetermined, with the core's marker.
#[test]
fn one_host_alone_confirms_nothing_while_the_other_host_does_not_answer() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 1));
    b.edit(|w| w.down = true);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let text = confirm(&coin, &payment, 1)
        .expect_err("one host alone confirms nothing")
        .to_string();
    assert!(crate::swap_evidence::is_undetermined(&text), "{text}");
}

/// A node that holds `tx` in `block` with the receipt result `result`, and whose solidified head is `solid`.
fn depth_node(index: u8, tx: &TronSwapTx, block: u64, result: &str, solid: u64) -> Node {
    let mut world = World::new().with_tx(tx, block, result, vec![]);
    world.solid_number = Some(solid);
    Node::start(index, world)
}

/// Panics unless `result` is "not yet": the window ended on an agreed read that is not deep enough, unmarked.
fn assert_not_yet(result: Result<(), TronSwapError>) {
    match result {
        Err(TronSwapError::NotYetFinal) => {},
        other => panic!("expected not yet, got {other:?}"),
    }
}

/// CRD ch.51 R100, ch.21 R21.B5: two hosts agree on the receipt in block b, and the transaction is at depth N once the
/// lower of their solidified heads h gives h − b + 1 ≥ N.
#[test]
fn the_depth_counts_on_the_lower_of_the_two_solidified_heads() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (
        depth_node(0, &payment, 100, "SUCCESS", 103),
        depth_node(1, &payment, 100, "SUCCESS", 101),
    );
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    confirm(&coin, &payment, 2).expect("the lower head 101 puts block 100 at depth 2");
    assert_not_yet(confirm(&coin, &payment, 3));
}

/// CRD ch.51 R100, ch.21 R21.B5: depth 1 means solidified on both hosts; one host's solidified head past the block
/// and the other's below it is "not yet", not undetermined.
#[test]
fn one_solidified_head_past_the_block_and_the_other_below_it_is_not_yet() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (
        depth_node(0, &payment, 100, "SUCCESS", 102),
        depth_node(1, &payment, 100, "SUCCESS", 99),
    );
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_not_yet(confirm(&coin, &payment, 1));
}

/// CRD ch.51 R100: a host whose solidified head cannot be read leaves the depth undetermined, with the marker.
#[test]
fn a_host_whose_solidified_head_fails_leaves_the_depth_undetermined() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (
        depth_node(0, &payment, 100, "SUCCESS", 102),
        depth_node(1, &payment, 100, "SUCCESS", 102),
    );
    b.edit(|w| w.solid_time_ms = None);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_marked(&confirm(&coin, &payment, 1).expect_err("undetermined").to_string(), &[
        &a, &b,
    ]);
    // One host that does not answer at all.
    b.edit(|w| {
        w.solid_time_ms = Some(BLOCK_TIME_MS);
        w.down = true;
    });
    assert_marked(&confirm(&coin, &payment, 1).expect_err("undetermined").to_string(), &[
        &a, &b,
    ]);
}

/// CRD ch.51 R100, ch.21 R21.B5: hosts that disagree on the receipt (its block, its result, or one has it and the
/// other not) leave the depth undetermined, with the marker, whatever their heads.
#[test]
fn hosts_that_disagree_on_the_receipt_leave_the_depth_undetermined() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let cases = [
        ("another block", depth_node(1, &payment, 101, "SUCCESS", 110)),
        ("another result", depth_node(1, &payment, 100, "REVERT", 110)),
        ("no receipt", {
            let mut world = World::new();
            world.solid_number = Some(110);
            Node::start(1, world)
        }),
    ];
    for (case, b) in cases {
        let a = depth_node(0, &payment, 100, "SUCCESS", 110);
        let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
        let text = confirm(&coin, &payment, 1).expect_err(case).to_string();
        assert_marked(&text, &[&a, &b]);
    }
}

/// CRD ch.51 R100: under the trusted-node policy that node alone decides the depth, and another node never stands in
/// for it.
#[test]
fn the_evidence_node_alone_decides_the_depth() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let a = depth_node(0, &payment, 100, "SUCCESS", 102);
    let b = Node::start(1, World::new());
    b.edit(|w| w.down = true);
    let (_ctx, coin) = coin_over(&[&a, &b], Some(0), 1);
    confirm(&coin, &payment, 1).expect("the evidence node's receipt and head confirm");
    // The other node disagrees: it is not asked to outvote the evidence node.
    b.edit(|w| w.down = false);
    confirm(&coin, &payment, 1).expect("the evidence node alone decides");
    // The evidence node does not answer: the other node, which holds the receipt, does not stand in for it.
    let b = depth_node(1, &payment, 100, "SUCCESS", 102);
    a.edit(|w| w.down = true);
    let (_ctx, coin) = coin_over(&[&a, &b], Some(0), 1);
    assert_trusted_silent(&confirm(&coin, &payment, 1).expect_err("undetermined").to_string(), &[
        &a, &b,
    ]);
}

/// CRD ch.51 R100, ch.21 R21.B5: a receipt both hosts agree is not a success ends the engine's confirmation wait as a
/// mined and failed transaction, with the core's marker, which the engine's `is_mined_and_failed` recognizes.
#[test]
fn an_agreed_failed_receipt_is_mined_and_failed_in_the_confirmation_wait() {
    let me = my_address_of_test_coin();
    let claim = call_tx(&me, &contract(), &spend_call(), 0);
    let (a, b) = (
        depth_node(0, &claim, 100, "REVERT", 102),
        depth_node(1, &claim, 100, "REVERT", 102),
    );
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let error = confirm(&coin, &claim, 1).expect_err("mined and failed");
    assert!(matches!(error, TronSwapError::MinedAndFailed { .. }), "{error:?}");
    let text = error.to_string();
    assert!(crate::swap_evidence::is_mined_and_failed(&text), "{text}");
    assert!(!crate::swap_evidence::is_undetermined(&text), "{text}");
}

/// CRD ch.51 R100, ch.21 R21.B5: one depth rule for both outcomes. An agreed failure in a block above one host's
/// solidified head can still be replaced: it is "not yet", neither mined and failed (our claim) nor `Reverted` (the
/// counterparty's payment). Once both solidified heads reach the block, it is final.
#[test]
fn an_agreed_failure_above_one_solidified_head_is_not_yet_and_is_final_once_both_heads_pass_it() {
    let me = my_address_of_test_coin();
    // Our own claim, in the engine's confirmation wait.
    let claim = call_tx(&me, &contract(), &spend_call(), 0);
    let (a, b) = (
        depth_node(0, &claim, 100, "REVERT", 102),
        depth_node(1, &claim, 100, "REVERT", 99),
    );
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_not_yet(confirm(&coin, &claim, 1));
    b.edit(|w| w.solid_number = Some(100));
    let error = confirm(&coin, &claim, 1).expect_err("mined and failed");
    assert!(matches!(error, TronSwapError::MinedAndFailed { .. }), "{error:?}");
    // The counterparty's payment, in validation.
    let payment = good_payment(&me);
    let node = |index, solid| {
        let mut world = World::new()
            .with_state(expected_hash(&me), u64::from(LOCK_TIME), 1)
            .with_tx(&payment, PAYMENT_BLOCK, "REVERT", vec![]);
        world.solid_number = Some(solid);
        Node::start(index, world)
    };
    let (a, b) = (node(0, PAYMENT_BLOCK + 2), node(1, PAYMENT_BLOCK - 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_not_yet(validate(&coin, &payment, &contract()));
    b.edit(|w| w.solid_number = Some(PAYMENT_BLOCK));
    assert!(matches!(
        validate(&coin, &payment, &contract()),
        Err(TronSwapError::Reverted { .. })
    ));
}

// ---- validation of the counterparty's payment on the agreed reads (CRD ch.51 R100) -------------------------------

/// CRD ch.51 R100: a read of the payment transaction that fails on every node ends the validation window as an
/// undetermined read, with the core's marker, never as a plain node error.
#[test]
fn a_failed_read_of_the_payment_transaction_ends_the_validation_undetermined() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 1));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    for node in [&a, &b] {
        node.edit(|w| w.down = true);
    }
    let error = validate(&coin, &payment, &contract()).expect_err("undetermined");
    assert!(matches!(error, TronSwapError::Undetermined(_)), "{error:?}");
    let text = error.to_string();
    assert!(text.starts_with(crate::swap_evidence::UNDETERMINED_PREFIX), "{text}");
    for node in [&a, &b] {
        assert!(!text.contains(&node.url()), "{text}");
    }
}

/// CRD ch.51 R100: a host that fails in the receipt wait of the validation ends its window undetermined, with the
/// core's marker.
#[test]
fn a_host_that_fails_in_the_receipt_wait_ends_the_validation_undetermined() {
    let me = my_address_of_test_coin();
    let payment = good_payment(&me);
    let (a, b) = (payment_node(0, &payment, &me, 1), payment_node(1, &payment, &me, 1));
    b.edit(|w| w.down = true);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_marked(
        &validate(&coin, &payment, &contract())
            .expect_err("undetermined")
            .to_string(),
        &[&a, &b],
    );
}

// ---- the secret read on the agreed receipt (CRD ch.51 R86, R100) --------------------------------------------------

/// A spend whose call carries another value than the secret, so that the secret is read from the receipt's event.
fn spend_without_the_secret_in_its_call(me: &TronAddress) -> TronSwapTx {
    call_tx(
        me,
        &contract(),
        &TronSwapCall::ReceiverSpend {
            id: pay_id(),
            amount: U256::from(UNITS),
            secret: [0x01; 32],
            token: None,
            sender: counterparty().1,
        },
        0,
    )
}

fn spend_node(index: u8, spend: &TronSwapTx, block: u64, result: &str, secret: [u8; 32]) -> Node {
    Node::start(
        index,
        World::new().with_tx(spend, block, result, vec![spent_log(&contract(), pay_id(), secret)]),
    )
}

fn secret_of(coin: &EthCoin, spend: &TronSwapTx) -> Result<Vec<u8>, TronSwapError> {
    block_on(extract_secret_from_spend(coin, &secret_hash(), &spend.to_bytes()))
}

/// CRD ch.51 R100: a host that fails on the receipt of the spend leaves the secret read undetermined, with the marker.
#[test]
fn a_host_that_fails_on_the_spend_receipt_leaves_the_secret_undetermined() {
    let me = my_address_of_test_coin();
    let spend = spend_without_the_secret_in_its_call(&me);
    let (a, b) = (
        spend_node(0, &spend, 101, "SUCCESS", SECRET),
        spend_node(1, &spend, 101, "SUCCESS", SECRET),
    );
    b.edit(|w| w.down = true);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert_marked(&secret_of(&coin, &spend).expect_err("undetermined").to_string(), &[
        &a, &b,
    ]);
}

/// CRD ch.51 R100: hosts that dispute the receipt of the spend (its block, or its events) leave the secret read
/// undetermined, and the error carries no secret.
#[test]
fn a_disputed_spend_receipt_leaves_the_secret_undetermined_and_shows_no_secret() {
    let me = my_address_of_test_coin();
    let spend = spend_without_the_secret_in_its_call(&me);
    for b in [
        spend_node(1, &spend, 102, "SUCCESS", SECRET),
        spend_node(1, &spend, 101, "SUCCESS", [0x02; 32]),
    ] {
        let a = spend_node(0, &spend, 101, "SUCCESS", SECRET);
        let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
        let text = secret_of(&coin, &spend).expect_err("undetermined").to_string();
        assert_marked(&text, &[&a, &b]);
        assert!(!text.contains(&hex::encode(SECRET)), "the error shows the secret");
        assert!(
            !text.contains(&hex::encode([0x02u8; 32])),
            "the error shows an event's value"
        );
    }
}

/// CRD ch.51 R86, R100: an agreed receipt that is not a success stays `Reverted`.
#[test]
fn an_agreed_failed_spend_receipt_gives_no_secret() {
    let me = my_address_of_test_coin();
    let spend = spend_without_the_secret_in_its_call(&me);
    let (a, b) = (
        spend_node(0, &spend, 101, "REVERT", SECRET),
        spend_node(1, &spend, 101, "REVERT", SECRET),
    );
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    assert!(matches!(secret_of(&coin, &spend), Err(TronSwapError::Reverted { .. })));
}

/// CRD ch.51 R86: a secret in the call data of the spend is read without a node.
#[test]
fn the_secret_in_the_call_data_is_read_without_a_node_request() {
    let me = my_address_of_test_coin();
    let spend = the_spend(&me);
    let (a, b) = (
        spend_node(0, &spend, 101, "SUCCESS", SECRET),
        spend_node(1, &spend, 101, "SUCCESS", SECRET),
    );
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let before = (a.stub.requests().len(), b.stub.requests().len());
    assert_eq!(secret_of(&coin, &spend).unwrap(), SECRET.to_vec());
    assert_eq!((a.stub.requests().len(), b.stub.requests().len()), before);
}

// ---- the refund: an undetermined state read is tried again; a mined and failed refund is not --------------------

fn refund_text(coin: &EthCoin, own: &TronSwapTx) -> (String, bool) {
    let failure = block_on(refund_payment_with(
        coin,
        &own.to_bytes(),
        &secret_hash(),
        &selected(&contract()),
        FAST,
    ))
    .expect_err("no refund");
    let kept = failure.tx.is_some();
    (TransactionErr::from(failure).get_plain_text_format(), kept)
}

/// CRD ch.51 R100, ch.39 R39.5.13: a refund whose agreed payment state before it is undetermined signs nothing, and
/// its error is a rejection the coin retries: the refund step goes back through the refund gate. A determined
/// refusal and an undetermined confirmation of a refund that was broadcast are not retried.
#[test]
fn an_undetermined_state_read_before_the_refund_is_retried_through_the_refund_gate() {
    use crate::SwapOps;
    let me = my_address_of_test_coin();
    let own = own_payment(&me);
    // The hosts disagree on the state: nothing is signed, and the refund step tries again.
    let (a, b) = (own_payment_node(0, &own, 1), own_payment_node(1, &own, 2));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let (text, kept) = refund_text(&coin, &own);
    assert!(!kept);
    assert_eq!(broadcast_count(&[&a, &b]), 0);
    assert_eq!(coin.retriable_refund_rejection(&text), Some(text.clone()));
    // The hosts agree the payment is spent: terminal.
    let (a, b) = (own_payment_node(0, &own, 2), own_payment_node(1, &own, 2));
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let (text, _) = refund_text(&coin, &own);
    assert_eq!(coin.retriable_refund_rejection(&text), None);
    // The refund was broadcast and the hosts disagree on its receipt: undetermined, the refund is kept, and the step
    // does not send another one.
    let (a, b) = (own_payment_node(0, &own, 1), own_payment_node(1, &own, 1));
    link(&[&a, &b]);
    b.edit(|w| w.broadcast_block = 101);
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let (text, kept) = refund_text(&coin, &own);
    assert!(kept);
    assert!(crate::swap_evidence::is_undetermined(&text), "{text}");
    assert_eq!(coin.retriable_refund_rejection(&text), None);
}

/// CRD ch.51 R100, ch.21 R21.B5: a refund whose receipt both hosts agree is not a success is mined and failed, with
/// the core's marker, and the refund is kept.
#[test]
fn an_agreed_failed_receipt_of_our_refund_is_mined_and_failed() {
    let me = my_address_of_test_coin();
    let own = own_payment(&me);
    let (a, b) = (own_payment_node(0, &own, 1), own_payment_node(1, &own, 1));
    link(&[&a, &b]);
    for node in [&a, &b] {
        node.edit(|w| w.broadcast_result = "REVERT".to_owned());
    }
    let (_ctx, coin) = coin_over(&[&a, &b], None, 1);
    let (text, kept) = refund_text(&coin, &own);
    assert!(kept);
    assert!(crate::swap_evidence::is_mined_and_failed(&text), "{text}");
    assert_eq!(crate::SwapOps::retriable_refund_rejection(&coin, &text), None);
}
