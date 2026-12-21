//! Offline tests of the QRC20 swap reads under the swap-evidence rule (CRD ch.51 §51.6G R100, tests T42 and T43).
//!
//! Every test builds a real token over scripted loopback Electrum servers ([`StubServer`]). Two servers are two hosts
//! only when their names differ, so the servers are listed under the names `a.test`, `b.test` and `c.test`, which a
//! test resolver maps to the loopback address. The resolver guard is process-wide, so these tests run one at a time.

use super::qrc20_swap_evidence::{undetermined_text, undetermined_texts};
use super::swap::ClaimCheck;
use super::*;
use crate::swap_evidence::{is_undetermined, Undetermined, UndeterminedReason};
use crate::utxo::rpc_clients::electrum_pool::{ProbeEnd, ProbeFailure};
use crate::utxo::rpc_clients::electrum_stub_server::{StubBehavior, StubServer};
use crate::{CanRefundHtlc, SwapEvidencePolicy};
use common::block_on;
use common::dns_resolver::{install_test_map, TestResolverGuard};
use mm2_core::mm_ctx::MmCtxBuilder;
use std::net::{IpAddr, Ipv4Addr};

const TOKEN_CONTRACT: &str = "d362e096e873eb7907e205fadc6175c6fec7bc44";
const SWAP_CONTRACT: &str = "ba8b71f3544b93e2f681f996da519a98ace0107a";
const CALL: &str = "blockchain.contract.call";
const GET_HISTORY: &str = "blockchain.contract.event.get_history";
const GET_RECEIPT: &str = "blochchain.transaction.get_receipt";
const GET_TX: &str = "blockchain.transaction.get";
const TIP: &str = "blockchain.headers.subscribe";
const HEADERS: &str = "blockchain.block.headers";
const PREFIX: &str = "swap evidence undetermined: ";

const TIME_LOCK: u32 = 1_700_000_000;
const SECRET: [u8; 32] = [1; 32];
const UNINITIALIZED: u8 = 0;
const SENT: u8 = 1;
const SPENT: u8 = 2;
const REFUNDED: u8 = 3;

// priv_key of qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG
const PRIV_KEY: [u8; 32] = [
    3, 98, 177, 3, 108, 39, 234, 144, 131, 178, 103, 103, 127, 80, 230, 166, 53, 68, 147, 215, 42, 216, 144, 72, 172,
    110, 180, 13, 123, 179, 10, 49,
];

fn swap_contract() -> H160 { H160::from_slice(&hex::decode(SWAP_CONTRACT).unwrap()) }

fn counterparty() -> H160 { H160::from([0x33; 20]) }

fn secret_hash() -> Vec<u8> { dhash160(&SECRET).to_vec() }

fn swap_id() -> Vec<u8> { qrc20_swap_id(TIME_LOCK, &secret_hash()) }

fn value() -> U256 { U256::from(1000u64) }

fn now() -> u64 { now_ms() / 1000 }

/// The scripted servers of a test and the names they are listed under.
struct Hosts {
    // The settings are removed before the resolver guard is released, so that the next test, which starts when the
    // guard is released, never has the settings it has just set removed by the end of this one.
    _series: SeriesGuard,
    _resolver: TestResolverGuard,
    servers: Vec<StubServer>,
}

/// The settings of the probe series of a test: three tries a short gap apart, as the node's defaults have it but
/// without the two seconds. Removed when the test ends.
struct SeriesGuard;

impl SeriesGuard {
    fn set(attempts: u32, probe_timeout_s: f64, retry_gap_s: f64) -> SeriesGuard {
        *super::qrc20_swap_evidence::SERIES_SETTINGS_FOR_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(crate::swap_evidence::ReadinessSettings {
            attempts,
            probe_timeout_s,
            retry_gap_s,
            ..crate::swap_evidence::ReadinessSettings::default()
        });
        SeriesGuard
    }
}

impl Drop for SeriesGuard {
    fn drop(&mut self) {
        *super::qrc20_swap_evidence::SERIES_SETTINGS_FOR_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

impl Hosts {
    async fn start(count: usize) -> Hosts {
        let loopback: &[IpAddr] = &[IpAddr::V4(Ipv4Addr::LOCALHOST)];
        let resolver = install_test_map(&[("a.test", loopback), ("b.test", loopback), ("c.test", loopback)]);
        let mut servers = Vec::new();
        for _ in 0..count {
            let server = StubServer::start(StubBehavior::Answer).await;
            server.set_result(TIP, json!({"height": 800, "hex": "00"}));
            server.set_result(GET_HISTORY, json!([]));
            servers.push(server);
        }
        Hosts {
            _series: SeriesGuard::set(3, 5., 0.05),
            _resolver: resolver,
            servers,
        }
    }

    fn port(&self, index: usize) -> String {
        let addr = self.servers[index].addr();
        addr.rsplit(':').next().unwrap().to_owned()
    }

    /// The name the server `index` is listed under: `a.test:port`, `b.test:port`, `c.test:port`.
    fn name(&self, index: usize) -> String { format!("{}.test:{}", ["a", "b", "c"][index], self.port(index)) }

    fn urls(&self) -> Vec<String> { (0..self.servers.len()).map(|index| self.name(index)).collect() }

    fn a(&self) -> &StubServer { &self.servers[0] }

    fn b(&self) -> &StubServer { &self.servers[1] }

    fn both(&self) -> [&StubServer; 2] { [self.a(), self.b()] }
}

fn new_ctx() -> MmArc {
    MmCtxBuilder::new()
        .with_conf(json!({
            "electrum_tip_checks": false,
            "electrum_server_order": "listed",
            "electrum_spread_reads": false,
        }))
        .into_mm_arc()
}

/// [`new_ctx`] with the single-host switch (`swap_evidence_allow_single_host`) off: a coin with one host stays
/// `Insufficient`.
fn strict_ctx() -> MmArc {
    MmCtxBuilder::new()
        .with_conf(json!({
            "electrum_tip_checks": false,
            "electrum_server_order": "listed",
            "electrum_spread_reads": false,
            "swap_evidence_allow_single_host": false,
        }))
        .into_mm_arc()
}

async fn token_on(ctx: &MmArc, ticker: &str, urls: &[String], swap_evidence_node: Option<&str>) -> Qrc20Coin {
    let conf = json!({
        "coin": ticker,
        "decimals": 8,
        "required_confirmations": 0,
        "pubtype": 120,
        "p2shtype": 110,
        "wiftype": 128,
        "segwit": true,
        "mm2": 1,
        "mature_confirmations": 2000,
        "dust": 72800,
    });
    let servers: Vec<Json> = urls.iter().map(|url| json!({ "url": url })).collect();
    let req = json!({
        "method": "electrum",
        "servers": servers,
        "swap_contract_address": format!("0x{SWAP_CONTRACT}"),
        "swap_evidence_node": swap_evidence_node,
    });
    let params = Qrc20ActivationParams::from_legacy_req(&req).unwrap();
    let contract_address = H160::from_slice(&hex::decode(TOKEN_CONTRACT).unwrap());
    qrc20_coin_from_conf_and_params(ctx, ticker, "QTUM", &conf, &params, &PRIV_KEY, contract_address)
        .await
        .unwrap()
}

async fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let started = std::time::Instant::now();
    while !cond() {
        assert!(started.elapsed().as_secs_f64() < 20., "timed out waiting for {what}");
        Timer::sleep(0.02).await;
    }
}

/// A token over two hosts that both serve the contract-event history, admitted for swaps.
async fn two_host_token() -> (Hosts, MmArc, Qrc20Coin) {
    let hosts = Hosts::start(2).await;
    let ctx = new_ctx();
    let coin = token_on(&ctx, "QRC20", &hosts.urls(), None).await;
    wait_for("two hosts that served the event history", || {
        coin.swap_evidence_refusal().is_none()
    })
    .await;
    (hosts, ctx, coin)
}

/// A token that trusts the first of its two hosts.
async fn trusting_token() -> (Hosts, MmArc, Qrc20Coin) {
    let hosts = Hosts::start(2).await;
    let ctx = new_ctx();
    let coin = token_on(&ctx, "QRC20", &hosts.urls(), Some(&hosts.name(0))).await;
    wait_for("the trusted host that served the event history", || {
        coin.swap_evidence_refusal().is_none()
    })
    .await;
    (hosts, ctx, coin)
}

fn client_of(coin: &Qrc20Coin) -> ElectrumClient {
    let UtxoRpcClientEnum::Electrum(client) = coin.utxo.rpc_client.clone() else {
        panic!("an Electrum activation builds an Electrum client")
    };
    client
}

fn txid_of(tx: &UtxoTx) -> String {
    json::to_value(H256Json::from(tx.hash().reversed()))
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned()
}

fn tx_of(calls: Vec<ContractCallOutput>, seed: u32) -> UtxoTx {
    let mut tx = UtxoTx::default();
    tx.lock_time = seed;
    tx.outputs = calls.into_iter().map(TransactionOutput::from).collect();
    tx
}

/// The payment of the swap, sent to `receiver`.
fn payment_tx(coin: &Qrc20Coin, receiver: H160) -> UtxoTx {
    let call = coin
        .erc20_payment_call_bytes(swap_id(), value(), TIME_LOCK, &secret_hash(), receiver)
        .unwrap();
    let script_pubkey = generate_contract_call_script_pubkey(
        &call,
        QRC20_PAYMENT_GAS_LIMIT,
        QRC20_GAS_PRICE_DEFAULT,
        swap_contract().as_bytes(),
    )
    .unwrap()
    .to_bytes();
    tx_of(
        vec![ContractCallOutput {
            value: OUTPUT_QTUM_AMOUNT,
            script_pubkey,
            gas_limit: QRC20_PAYMENT_GAS_LIMIT,
            gas_price: QRC20_GAS_PRICE_DEFAULT,
        }],
        1,
    )
}

fn claim_tx(coin: &Qrc20Coin, secret: &[u8], sender: H160) -> UtxoTx {
    let call = coin
        .receiver_spend_output(&swap_contract(), swap_id(), value(), secret.to_vec(), sender)
        .unwrap();
    tx_of(vec![call], 2)
}

fn refund_tx(coin: &Qrc20Coin, receiver: H160) -> UtxoTx {
    let call = coin
        .sender_refund_output(&swap_contract(), swap_id(), value(), secret_hash(), receiver)
        .unwrap();
    tx_of(vec![call], 3)
}

fn receipt(tx: &UtxoTx, logs: Vec<Json>, excepted: &str) -> Json {
    json!([{
        "blockHash": "11".repeat(32),
        "blockNumber": 790,
        "transactionHash": txid_of(tx),
        "transactionIndex": 1,
        "outputIndex": 0,
        "from": "22".repeat(20),
        "to": SWAP_CONTRACT,
        "cumulativeGasUsed": 50_000,
        "gasUsed": 50_000,
        "contractAddress": SWAP_CONTRACT,
        "log": logs,
        "excepted": excepted,
        "exceptedMessage": "",
    }])
}

/// The `Transfer` event of a payment from `sender` into the swap contract.
fn payment_transfer_log(sender: H160) -> Json {
    json!({
        "address": TOKEN_CONTRACT,
        "topics": [QRC20_TRANSFER_TOPIC, address_to_log_topic(&sender), address_to_log_topic(&swap_contract())],
        "data": format!("{:064x}", value()),
    })
}

fn swap_event_log(topic: &str, data: &[u8]) -> Json {
    json!({"address": SWAP_CONTRACT, "topics": [topic], "data": hex::encode(data)})
}

fn verbose(tx: &UtxoTx, confirmations: u32) -> Json {
    json!({
        "hex": hex::encode(serialize(tx).take()),
        "txid": txid_of(tx),
        "version": 1,
        "locktime": tx.lock_time,
        "vin": [],
        "vout": [],
        "height": 790,
        "time": 1_700_000_001,
        "blocktime": 1_700_000_001,
        "confirmations": confirmations,
    })
}

fn set_state(server: &StubServer, state: u8) {
    let output = format!("{}{:064x}", "00".repeat(64), state);
    server.set_params_prefix_result(
        CALL,
        json!([SWAP_CONTRACT]),
        json!({"address": SWAP_CONTRACT, "executionResult": {"output": output}}),
    );
}

/// Makes the headers of the last eleven blocks of `server` readable: the second judgement of the readiness check.
fn show_readable_chain(server: &StubServer) {
    let mut header = vec![0u8; 80];
    header[68..72].copy_from_slice(&TIME_LOCK.to_le_bytes());
    let window = hex::encode(header).repeat(11);
    server.set_result(HEADERS, json!({"count": 11, "hex": window, "max": 2016}));
}

fn set_tip(server: &StubServer, height: u64) { server.set_result(TIP, json!({"height": height, "hex": "00"})); }

/// Makes `server` answer no swap read: every read starts with the tip.
fn silence(server: &StubServer) { server.set_error(TIP, "the server is silent"); }

/// Serves `tx` with `logs` in its receipt, as a raw and as a verbose transaction, and lists it in the event history.
fn serve_tx(server: &StubServer, tx: &UtxoTx, logs: Vec<Json>) {
    let txid = txid_of(tx);
    server.set_params_result(GET_RECEIPT, json!([txid]), receipt(tx, logs, "None"));
    server.set_params_result(GET_TX, json!([txid, false]), json!(hex::encode(serialize(tx).take())));
    server.set_params_result(GET_TX, json!([txid, true]), verbose(tx, 5));
}

fn list_in_history(server: &StubServer, txs: &[&UtxoTx]) {
    let items: Vec<Json> = txs
        .iter()
        .map(|tx| json!({"tx_hash": txid_of(tx), "height": 795, "log_index": 0}))
        .collect();
    server.set_result(GET_HISTORY, json!(items));
}

/// Serves the counterparty's payment to this node in the state `state`.
fn serve_payment(server: &StubServer, payment: &UtxoTx, sender: H160, state: u8) {
    serve_tx(server, payment, vec![payment_transfer_log(sender)]);
    set_state(server, state);
}

/// Serves the payment as claimed by `claim` (whose call carries `secret`).
fn serve_claim(server: &StubServer, claim: &UtxoTx, secret: &[u8]) {
    let data = [swap_id().as_slice(), secret].concat();
    serve_tx(server, claim, vec![swap_event_log(QRC20_RECEIVER_SPENT_TOPIC, &data)]);
    list_in_history(server, &[claim]);
    set_state(server, SPENT);
}

fn serve_refund(server: &StubServer, refund: &UtxoTx) {
    serve_tx(server, refund, vec![swap_event_log(
        QRC20_SENDER_REFUNDED_TOPIC,
        &swap_id(),
    )]);
    list_in_history(server, &[refund]);
    set_state(server, REFUNDED);
}

/// A header list whose median time past is `mtp`: eleven Qtum headers of that time.
fn serve_mtp(server: &StubServer, mtp: u32) {
    let mut header = Vec::new();
    header.extend_from_slice(&1u32.to_le_bytes());
    header.extend_from_slice(&[0; 64]);
    header.extend_from_slice(&mtp.to_le_bytes());
    header.extend_from_slice(&0x1d00_ffffu32.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes());
    // the two state roots, the stake outpoint and an empty block signature
    header.extend_from_slice(&[0; 64]);
    header.extend_from_slice(&[0; 36]);
    header.push(0);
    server.set_result(
        HEADERS,
        json!({"count": 11, "hex": hex::encode(header.repeat(11)), "max": 2016}),
    );
}

async fn validate(coin: &Qrc20Coin, payment: &UtxoTx, wait_until: u64) -> Result<(), String> {
    coin.validate_payment(
        payment.clone(),
        TIME_LOCK,
        counterparty(),
        secret_hash(),
        big_decimal_from_sat(1000, 8),
        swap_contract(),
        wait_until,
    )
    .await
}

fn enum_txid(tx: &TransactionEnum) -> String {
    match tx {
        TransactionEnum::UtxoTx(tx) => txid_of(tx),
        _ => panic!("a QRC20 transaction is a UTXO transaction"),
    }
}

/// The spend search: `None` for "not spent", else whether the payment was claimed or refunded and the id of the
/// transaction that did it.
async fn search(coin: &Qrc20Coin, payment: &UtxoTx) -> Result<Option<(&'static str, String)>, String> {
    let found = coin
        .search_for_swap_tx_spend(TIME_LOCK, secret_hash(), payment.clone(), 0, true)
        .await?;
    Ok(found.map(|found| match found {
        FoundSwapTxSpend::Spent(tx) => ("claimed", enum_txid(&tx)),
        FoundSwapTxSpend::Refunded(tx) => ("refunded", enum_txid(&tx)),
        FoundSwapTxSpend::RefundedWithoutTx => ("refunded", String::new()),
    }))
}

async fn refund_gate(coin: &Qrc20Coin, locktime: u64) -> Result<CanRefundHtlc, String> {
    coin.can_refund_htlc(locktime).compat().await
}

async fn refund_gate_error(coin: &Qrc20Coin, locktime: u64) -> String {
    match refund_gate(coin, locktime).await {
        Err(error) => error,
        Ok(_) => panic!("the refund gate must not answer"),
    }
}

fn assert_undetermined(text: &str, reason: &str) {
    assert!(is_undetermined(text), "the text is an undetermined read");
    assert!(text.contains(reason), "the text names the expected reason");
    assert!(!text.contains("://"), "the text holds no URL");
}

fn me(coin: &Qrc20Coin) -> H160 { coin.my_addr_as_contract_addr().unwrap() }

// ---- P: the counterparty's payment ----

#[test]
fn payment_two_agreeing_hosts_validate() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), SENT);
        }
        validate(&coin, &payment, now()).await.unwrap();
    });
}

#[test]
fn payment_two_differing_hosts_are_undetermined_and_a_new_agreeing_pair_decides() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        serve_payment(hosts.a(), &payment, counterparty(), SENT);
        serve_payment(hosts.b(), &payment, counterparty(), UNINITIALIZED);
        let error = validate(&coin, &payment, now()).await.unwrap_err();
        assert_undetermined(&error, "the nodes disagree");

        // The retry inside the read decides once a new pair agrees.
        set_state(hosts.b(), SENT);
        validate(&coin, &payment, now() + 30).await.unwrap();
    });
}

#[test]
fn payment_one_answering_host_is_undetermined() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        serve_payment(hosts.a(), &payment, counterparty(), SENT);
        silence(hosts.b());
        let error = validate(&coin, &payment, now()).await.unwrap_err();
        assert_undetermined(&error, "fewer than two nodes answered");
    });
}

#[test]
fn payment_that_both_hosts_show_as_not_sent_is_refused() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), REFUNDED);
        }
        let error = validate(&coin, &payment, now()).await.unwrap_err();
        assert!(
            error.contains("Payment state is not PAYMENT_STATE_SENT"),
            "the error names the payment state"
        );
        assert!(!is_undetermined(&error), "the error is not an undetermined read");
    });
}

#[test]
fn confirmation_wait_ends_when_a_second_host_confirms() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), SENT);
        }
        let txid = txid_of(&payment);
        hosts
            .b()
            .set_params_result(GET_TX, json!([txid, true]), verbose(&payment, 0));
        let error = coin
            .wait_for_confirmations_and_check_result(payment.clone(), 1, false, now() + 2, 1)
            .await
            .unwrap_err();
        assert_undetermined(&error, "the nodes disagree");

        hosts
            .b()
            .set_params_result(GET_TX, json!([txid, true]), verbose(&payment, 1));
        coin.wait_for_confirmations_and_check_result(payment.clone(), 1, false, now() + 20, 1)
            .await
            .unwrap();
    });
}

#[test]
fn confirmation_wait_fails_when_both_hosts_show_the_call_as_failed() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), SENT);
            server.set_params_result(
                GET_RECEIPT,
                json!([txid_of(&payment)]),
                receipt(&payment, vec![], "Revert"),
            );
        }
        let error = coin
            .wait_for_confirmations_and_check_result(payment.clone(), 1, false, now() + 20, 1)
            .await
            .unwrap_err();
        assert!(
            error.contains("Contract call failed with an error: Revert"),
            "the error names the failed contract call"
        );
    });
}

#[test]
fn already_sent_is_what_two_hosts_agree_on() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, counterparty());
        let sent_log = swap_event_log(QRC20_PAYMENT_SENT_TOPIC, &swap_id());
        for server in hosts.both() {
            set_state(server, UNINITIALIZED);
        }
        let sent = coin
            .check_if_my_payment_sent_impl(swap_contract(), swap_id(), 0)
            .await
            .unwrap();
        assert!(sent.is_none());

        // One host shows the payment, the other does not yet: never "not sent".
        serve_tx(hosts.a(), &payment, vec![
            payment_transfer_log(me(&coin)),
            sent_log.clone(),
        ]);
        list_in_history(hosts.a(), &[&payment]);
        set_state(hosts.a(), SENT);
        let error = coin
            .check_if_my_payment_sent_impl(swap_contract(), swap_id(), 0)
            .await
            .unwrap_err();
        assert_undetermined(&error, "the nodes disagree");

        serve_tx(hosts.b(), &payment, vec![payment_transfer_log(me(&coin)), sent_log]);
        list_in_history(hosts.b(), &[&payment]);
        set_state(hosts.b(), SENT);
        let sent = coin
            .check_if_my_payment_sent_impl(swap_contract(), swap_id(), 0)
            .await
            .unwrap();
        assert_eq!(sent.map(|tx| enum_txid(&tx)), Some(txid_of(&payment)));
    });
}

// ---- S: claimed, refunded or not spent ----

#[test]
fn spend_two_agreeing_hosts_decide_claimed_refunded_and_not_spent() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), SENT);
        }
        assert_eq!(search(&coin, &payment).await.unwrap(), None);
        // "Not spent" is decided by the contract's state: the event history is not read.
        let after_probe = hosts.a().requests(GET_HISTORY);
        assert_eq!(search(&coin, &payment).await.unwrap(), None);
        assert_eq!(hosts.a().requests(GET_HISTORY), after_probe);

        let refund = refund_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_refund(server, &refund);
        }
        assert_eq!(
            search(&coin, &payment).await.unwrap(),
            Some(("refunded", txid_of(&refund)))
        );

        let claim = claim_tx(&coin, &SECRET, counterparty());
        for server in hosts.both() {
            serve_claim(server, &claim, &SECRET);
        }
        assert_eq!(
            search(&coin, &payment).await.unwrap(),
            Some(("claimed", txid_of(&claim)))
        );
    });
}

#[test]
fn spend_two_differing_hosts_never_read_as_not_spent() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), SENT);
        }
        serve_refund(hosts.b(), &refund_tx(&coin, me(&coin)));
        let error = search(&coin, &payment).await.unwrap_err();
        assert_undetermined(&error, "the nodes disagree");
    });
}

#[test]
fn spend_one_answering_host_is_undetermined() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        serve_payment(hosts.a(), &payment, counterparty(), SENT);
        silence(hosts.b());
        let error = search(&coin, &payment).await.unwrap_err();
        assert_undetermined(&error, "fewer than two nodes answered");
    });
}

#[test]
fn hosts_one_block_apart_with_the_same_decision_agree() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), SENT);
        }
        set_tip(hosts.b(), 801);
        assert_eq!(search(&coin, &payment).await.unwrap(), None);
    });
}

#[test]
fn a_tip_gap_above_the_tolerance_is_undetermined() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), SENT);
        }
        let tolerance = client_of(&coin).tolerance_blocks();
        set_tip(hosts.b(), 800 + tolerance + 1);
        let error = search(&coin, &payment).await.unwrap_err();
        assert_undetermined(&error, "the tips of the nodes differ too much");
    });
}

#[test]
fn a_claim_with_the_matching_secret_on_one_host_is_taken() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), SENT);
        }
        let claim = claim_tx(&coin, &SECRET, counterparty());
        serve_claim(hosts.b(), &claim, &SECRET);
        assert_eq!(
            search(&coin, &payment).await.unwrap(),
            Some(("claimed", txid_of(&claim)))
        );
    });
}

#[test]
fn a_claim_with_another_secret_on_one_host_is_not_taken() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), SENT);
        }
        let other_secret = [2; 32];
        serve_claim(
            hosts.b(),
            &claim_tx(&coin, &other_secret, counterparty()),
            &other_secret,
        );
        let error = search(&coin, &payment).await.unwrap_err();
        assert_undetermined(&error, "fewer than two nodes answered");
    });
}

#[test]
fn spend_wait_returns_a_proven_claim_from_one_host() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        serve_payment(hosts.a(), &payment, counterparty(), SENT);
        let claim = claim_tx(&coin, &SECRET, counterparty());
        serve_claim(hosts.a(), &claim, &SECRET);
        silence(hosts.b());
        let found = coin
            .wait_for_tx_spend_impl(payment.clone(), now() + 20, 0)
            .await
            .unwrap();
        assert_eq!(enum_txid(&found), txid_of(&claim));
    });
}

#[test]
fn spend_wait_runs_to_its_deadline_on_not_spent_and_on_an_undetermined_read() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), SENT);
        }
        let error = coin
            .wait_for_tx_spend_impl(payment.clone(), now(), 0)
            .await
            .unwrap_err();
        assert!(
            error.contains("Waited too long"),
            "the error is the deadline of the wait"
        );
        silence(hosts.b());
        let error = coin
            .wait_for_tx_spend_impl(payment.clone(), now(), 0)
            .await
            .unwrap_err();
        assert!(
            error.contains("Waited too long"),
            "the error is the deadline of the wait"
        );
    });
}

#[test]
fn the_makers_claim_rests_on_an_agreed_payment_state_and_the_takers_claim_is_not_held_back() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        serve_payment(hosts.a(), &payment, counterparty(), SENT);
        silence(hosts.b());

        let error = coin
            .spend_hash_time_locked_payment(
                payment.clone(),
                swap_contract(),
                SECRET.to_vec(),
                ClaimCheck::AgreedPaymentState,
            )
            .await
            .unwrap_err();
        assert_undetermined(&format!("{:?}", error), "fewer than two nodes answered");

        // The secret is public already: the claim goes on to its send over the routed reads, where the stub has no
        // coins to spend. Whatever ends it there, it is not an undetermined read.
        let outcome = coin
            .spend_hash_time_locked_payment(
                payment.clone(),
                swap_contract(),
                SECRET.to_vec(),
                ClaimCheck::SecretAlreadyProven,
            )
            .await;
        if let Err(error) = outcome {
            assert!(
                !is_undetermined(&format!("{:?}", error)),
                "the claim does not end as an undetermined read"
            );
        }
    });
}

#[test]
fn a_refund_is_not_sent_on_an_undetermined_payment_state() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, counterparty());
        serve_payment(hosts.a(), &payment, me(&coin), SENT);
        serve_payment(hosts.b(), &payment, me(&coin), SPENT);
        let error = coin
            .refund_hash_time_locked_payment(swap_contract(), payment.clone())
            .await
            .unwrap_err();
        assert_undetermined(&format!("{:?}", error), "the nodes disagree");
    });
}

// ---- T: the chain time of the refund gate ----

#[test]
fn refund_gate_opens_on_two_different_mtps_past_the_lock() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let locktime = now() - 7200;
        serve_mtp(hosts.a(), (locktime + 10) as u32);
        serve_mtp(hosts.b(), (locktime + 13) as u32);
        assert!(matches!(
            refund_gate(&coin, locktime).await.unwrap(),
            CanRefundHtlc::CanRefundNow
        ));
    });
}

#[test]
fn refund_gate_stays_closed_when_one_mtp_is_not_past_the_lock() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let locktime = now() - 7200;
        serve_mtp(hosts.a(), (locktime + 10) as u32);
        serve_mtp(hosts.b(), (locktime - 10) as u32);
        let error = refund_gate_error(&coin, locktime).await;
        assert_undetermined(&error, "the nodes disagree");

        // Both not past the lock: a wait, as the single-server gate answers it.
        serve_mtp(hosts.a(), (locktime - 10) as u32);
        assert!(matches!(
            refund_gate(&coin, locktime).await.unwrap(),
            CanRefundHtlc::HaveToWait(11)
        ));
    });
}

/// The gate is the shared UTXO gate; what is the token's own is the policy it is given. While the capability of
/// the contract-event history is missing, that policy is `Insufficient` and the gate stays closed.
#[test]
fn refund_gate_stays_closed_while_the_capability_is_missing() {
    block_on(async {
        let hosts = Hosts::start(2).await;
        hosts.b().set_error(GET_HISTORY, "unknown method");
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRC20", &hosts.urls(), None).await;
        let locktime = now() - 7200;
        for server in hosts.both() {
            serve_mtp(server, (locktime + 10) as u32);
        }
        let error = refund_gate_error(&coin, locktime).await;
        assert_undetermined(&error, "fewer than two nodes answered");
    });
}

// ---- T83: a refund sent on one host's answer ----

/// `read` in a relaxing scope, with the number of reads that took a single answer.
async fn relaxed<T>(read: impl std::future::Future<Output = T>) -> (T, usize) {
    let scope = crate::one_host_refund::OneHostScope::relaxing();
    let outcome = crate::one_host_refund::within(scope.clone(), read).await;
    (outcome, scope.single_answers())
}

#[test]
fn t83_one_answering_host_opens_the_gate_and_reads_the_own_payment_in_a_relaxing_scope() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let locktime = now() - 7200;
        serve_mtp(hosts.a(), (locktime + 10) as u32);
        let payment = payment_tx(&coin, counterparty());
        serve_payment(hosts.a(), &payment, me(&coin), SENT);
        silence(hosts.b());

        assert_undetermined(
            &refund_gate_error(&coin, locktime).await,
            "fewer than two nodes answered",
        );
        let (gate, singles) = relaxed(refund_gate(&coin, locktime)).await;
        assert!(matches!(gate, Ok(CanRefundHtlc::CanRefundNow)));
        assert_eq!(singles, 1);

        assert_undetermined(
            &search(&coin, &payment).await.unwrap_err(),
            "fewer than two nodes answered",
        );
        let (found, singles) = relaxed(search(&coin, &payment)).await;
        assert_eq!(found, Ok(None));
        assert_eq!(singles, 1);

        // The counterparty's side of a payment is never relaxed.
        let other = coin.search_for_swap_tx_spend(TIME_LOCK, secret_hash(), payment.clone(), 0, false);
        let (found, singles) = relaxed(other).await;
        assert_undetermined(&found.unwrap_err(), "fewer than two nodes answered");
        assert_eq!(singles, 0);
    });
}

#[test]
fn t83_a_single_answer_of_spent_or_refunded_is_not_taken() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, counterparty());
        serve_payment(hosts.a(), &payment, me(&coin), SENT);
        silence(hosts.b());
        serve_refund(hosts.a(), &refund_tx(&coin, me(&coin)));
        let (found, singles) = relaxed(search(&coin, &payment)).await;
        assert_undetermined(&found.unwrap_err(), "fewer than two nodes answered");
        assert_eq!(singles, 0);

        // A gate whose one answering host is not past the lock stays undetermined.
        let locktime = now() - 7200;
        serve_mtp(hosts.a(), (locktime - 10) as u32);
        let (gate, singles) = relaxed(refund_gate(&coin, locktime)).await;
        assert!(matches!(gate, Err(error) if is_undetermined(&error)));
        assert_eq!(singles, 0);
    });
}

/// A host whose contract state shows the own payment refunded or claimed, and whose event history then holds no
/// such transaction, answered against the refund: the "not spent" of the other host is not taken in a relaxing
/// scope. A host that is silent from the start leaves that "not spent" as the one answer.
#[test]
fn t83_a_host_that_shows_the_payment_spent_without_its_transaction_is_not_silent() {
    block_on(async {
        for state in [REFUNDED, SPENT] {
            let (hosts, _ctx, coin) = two_host_token().await;
            let payment = payment_tx(&coin, counterparty());
            serve_payment(hosts.a(), &payment, me(&coin), state);
            list_in_history(hosts.a(), &[]);
            serve_payment(hosts.b(), &payment, me(&coin), SENT);
            let (found, singles) = relaxed(search(&coin, &payment)).await;
            assert_undetermined(&found.unwrap_err(), "the nodes disagree");
            assert_eq!(singles, 0, "state {state}");
            // Outside the scope the read ends as before: too few answers.
            assert_undetermined(
                &search(&coin, &payment).await.unwrap_err(),
                "fewer than two nodes answered",
            );
        }

        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, counterparty());
        serve_payment(hosts.b(), &payment, me(&coin), SENT);
        silence(hosts.a());
        let (found, singles) = relaxed(search(&coin, &payment)).await;
        assert_eq!(found, Ok(None));
        assert_eq!(singles, 1);
    });
}

// ---- The trusted host and the operator's own daemon ----

#[test]
fn trusted_host_answer_is_taken_alone() {
    block_on(async {
        let (hosts, _ctx, coin) = trusting_token().await;
        assert_eq!(coin.swap_evidence_policy(), SwapEvidencePolicy::Trusted {
            node: hosts.name(0)
        });
        let payment = payment_tx(&coin, me(&coin));
        serve_payment(hosts.a(), &payment, counterparty(), SENT);
        // The other host says otherwise and is not asked.
        serve_refund(hosts.b(), &refund_tx(&coin, me(&coin)));
        let calls = hosts.b().requests(CALL);
        validate(&coin, &payment, now()).await.unwrap();
        assert_eq!(search(&coin, &payment).await.unwrap(), None);
        assert_eq!(hosts.b().requests(CALL), calls);

        let locktime = now() - 7200;
        serve_mtp(hosts.a(), (locktime - 10) as u32);
        serve_mtp(hosts.b(), (locktime + 10) as u32);
        assert!(matches!(
            refund_gate(&coin, locktime).await.unwrap(),
            CanRefundHtlc::HaveToWait(11)
        ));
        serve_mtp(hosts.a(), (locktime + 10) as u32);
        assert!(matches!(
            refund_gate(&coin, locktime).await.unwrap(),
            CanRefundHtlc::CanRefundNow
        ));
    });
}

#[test]
fn silent_trusted_host_is_undetermined_unless_a_secret_proves_the_claim() {
    block_on(async {
        let (hosts, _ctx, coin) = trusting_token().await;
        let payment = payment_tx(&coin, me(&coin));
        serve_payment(hosts.b(), &payment, counterparty(), SENT);
        silence(hosts.a());
        let error = validate(&coin, &payment, now()).await.unwrap_err();
        assert_undetermined(&error, "the trusted node did not answer");
        let error = search(&coin, &payment).await.unwrap_err();
        assert_undetermined(&error, "the trusted node did not answer");

        let claim = claim_tx(&coin, &SECRET, counterparty());
        serve_claim(hosts.b(), &claim, &SECRET);
        assert_eq!(
            search(&coin, &payment).await.unwrap(),
            Some(("claimed", txid_of(&claim)))
        );
    });
}

#[test]
fn own_daemon_policy_reads_as_before_and_is_not_refused() {
    block_on(async {
        let hosts = Hosts::start(1).await;
        let ctx = new_ctx();
        let mut coin = token_on(&ctx, "QRC20", &hosts.urls(), None).await;
        // The policy a native activation stores; the reads then take the routed path, whatever the client is.
        std::sync::Arc::get_mut(&mut coin.0).unwrap().utxo.swap_evidence = SwapEvidencePolicy::OwnDaemon;
        assert_eq!(coin.swap_evidence_policy(), SwapEvidencePolicy::OwnDaemon);
        assert_eq!(coin.swap_evidence_refusal(), None);
        assert!(coin.agreed_swap_reads().is_none());
        let payment = payment_tx(&coin, me(&coin));
        serve_payment(hosts.a(), &payment, counterparty(), SENT);
        validate(&coin, &payment, now()).await.unwrap();
        assert_eq!(search(&coin, &payment).await.unwrap(), None);
    });
}

// ---- The capability rule of the contract-event history ----

#[test]
fn two_hosts_that_served_the_event_history_admit_swaps() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        assert!(matches!(
            coin.swap_evidence_policy(),
            SwapEvidencePolicy::TwoNodes { .. }
        ));
        // The probe asked each host once.
        assert_eq!(hosts.a().requests(GET_HISTORY), 1);
        assert_eq!(hosts.b().requests(GET_HISTORY), 1);
    });
}

#[test]
fn one_capable_host_refuses_with_the_text_naming_the_hosts() {
    block_on(async {
        let hosts = Hosts::start(2).await;
        hosts.b().set_error(GET_HISTORY, "unknown method");
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRC20", &hosts.urls(), None).await;
        wait_for("the probe of both hosts", || {
            hosts.a().requests(GET_HISTORY) == 1 && hosts.b().requests(GET_HISTORY) == 3
        })
        .await;
        wait_for("the end of the probe of both hosts", || {
            let (served, failed, _) = client_of(&coin).contract_history_servers();
            served.len() == 1 && failed.len() == 1
        })
        .await;
        assert_eq!(coin.swap_evidence_policy(), SwapEvidencePolicy::Insufficient {
            hosts: 1
        });
        let refusal = coin.swap_evidence_refusal().unwrap();
        assert_eq!(
            refusal,
            format!(
                "QRC20: fewer than two Electrum hosts of QTUM have served blockchain.contract.event.get_history in \
                 this session (served: {}; failed: {} (answered every request with an error); not yet asked: none); a failed host \
                 is asked again in about a minute, one that answered every request with an error in about an hour; QRC20 \
                 swaps need two such hosts: add one to the server list or set swap_evidence_node",
                hosts.name(0),
                hosts.name(1)
            )
        );
        assert!(!refusal.contains("://"), "the refusal holds no URL");
        // The readiness check names the capability rule, not a short node list.
        assert_eq!(
            coin.swap_evidence_ready().await,
            Err(
                "QRC20: swap evidence not available (fewer than two hosts serve the contract-event history)".to_owned()
            )
        );

        // A running swap of such a coin waits: its reads are undetermined.
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), SENT);
        }
        let error = search(&coin, &payment).await.unwrap_err();
        assert_undetermined(&error, "fewer than two nodes answered");

        // The refusals asked for a new probe, which is bounded: the host was probed within the last minute.
        Timer::sleep(0.3).await;
        assert_eq!(hosts.b().requests(GET_HISTORY), 3);
        let client = client_of(&coin);
        assert!(client.claim_contract_history_probes(60., 3600., None).is_empty());

        // Once the host serves the read, to a probe or to any other request, the token is admitted.
        hosts.b().clear_error(GET_HISTORY);
        let address = contract_addr_into_rpc_format(&me(&coin));
        let token = contract_addr_into_rpc_format(&coin.contract_address);
        client
            .blockchain_contract_event_get_history_from(&hosts.name(1), &address, &token, QRC20_TRANSFER_TOPIC)
            .compat()
            .await
            .unwrap();
        assert_eq!(coin.swap_evidence_refusal(), None);
        assert_eq!(search(&coin, &payment).await.unwrap(), None);
    });
}

/// The refusal names each host by its state: served, failed (its probe got an error) and not yet asked (its probe
/// still runs).
#[test]
fn the_refusal_names_served_failed_and_not_yet_asked_hosts() {
    block_on(async {
        let hosts = Hosts::start(3).await;
        hosts.b().set_error(GET_HISTORY, "unknown method");
        hosts.servers[2].set_reply_delay(GET_HISTORY, std::time::Duration::from_millis(1500));
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRC20", &hosts.urls(), None).await;
        wait_for("the answers of the first two hosts", || {
            let (served, failed, _) = client_of(&coin).contract_history_servers();
            served.len() == 1 && failed.len() == 1
        })
        .await;
        let refusal = coin.swap_evidence_refusal().unwrap();
        assert_eq!(
            refusal,
            format!(
                "QRC20: fewer than two Electrum hosts of QTUM have served blockchain.contract.event.get_history in \
                 this session (served: {}; failed: {} (answered every request with an error); not yet asked: {}); a failed host \
                 is asked again in about a minute, one that answered every request with an error in about an hour; QRC20 \
                 swaps need two such hosts: add one to the server list or set swap_evidence_node",
                hosts.name(0),
                hosts.name(1),
                hosts.name(2)
            )
        );
        assert!(!refusal.contains("://"), "the refusal holds no URL");
    });
}

#[test]
fn a_host_is_not_probed_while_a_probe_of_it_runs() {
    block_on(async {
        let hosts = Hosts::start(2).await;
        hosts.b().set_error(GET_HISTORY, "unknown method");
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRC20", &hosts.urls(), None).await;
        wait_for("the probe of the second host", || hosts.b().requests(GET_HISTORY) >= 1).await;
        let client = client_of(&coin);
        wait_for("the end of the probe", || {
            client.contract_history_servers().0.len() == 1 && client.contract_history_servers().1.len() == 1
        })
        .await;
        // With no minimum gap the host that has not served the read is given once, and not again until its probe
        // ends; the host that served it is never given.
        assert_eq!(client.claim_contract_history_probes(0., 0., None), vec![hosts.name(1)]);
        assert!(client.claim_contract_history_probes(0., 0., None).is_empty());
        client.end_contract_history_probe(&hosts.name(1), ProbeEnd::Unmarked);
        assert_eq!(client.claim_contract_history_probes(0., 0., None), vec![hosts.name(1)]);
        client.end_contract_history_probe(&hosts.name(1), ProbeEnd::Unmarked);
    });
}

#[test]
fn a_disabled_token_starts_no_probe() {
    block_on(async {
        let hosts = Hosts::start(2).await;
        hosts.b().set_error(GET_HISTORY, "unknown method");
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRC20", &hosts.urls(), None).await;
        wait_for("the probe of the second host", || hosts.b().requests(GET_HISTORY) >= 1).await;
        let client = client_of(&coin);
        wait_for("the end of the probe", || {
            client.contract_history_servers().0.len() == 1 && client.contract_history_servers().1.len() == 1
        })
        .await;
        // The minute of the bound is taken out of the way: the host may be probed again at once.
        assert_eq!(client.claim_contract_history_probes(0., 0., None), vec![hosts.name(1)]);
        client.end_contract_history_probe(&hosts.name(1), ProbeEnd::Unmarked);

        coin.end_capability_probes();
        coin.start_capability_probe();
        Timer::sleep(0.3).await;
        assert_eq!(hosts.b().requests(GET_HISTORY), 3);
    });
}

/// A probe of the second host of a token over two hosts, `settings` as the series has them, the second host's answers
/// to the event history delayed by `delay`. Returns the hosts, the context and the token.
async fn probed_second_host(
    attempts: u32,
    timeout: f64,
    gap: f64,
    delay: std::time::Duration,
) -> (Hosts, MmArc, Qrc20Coin, SeriesGuard) {
    probed_second_host_answering(attempts, timeout, gap, delay, None).await
}

/// As [`probed_second_host`], with the error answer of the event history (if any) set on the second host before
/// the token is activated: the probe series starts with the activation, and an error set afterwards can come after
/// its first try, which the server then serves, so that the series ends served and the host is never failed.
async fn probed_second_host_answering(
    attempts: u32,
    timeout: f64,
    gap: f64,
    delay: std::time::Duration,
    error: Option<&str>,
) -> (Hosts, MmArc, Qrc20Coin, SeriesGuard) {
    let hosts = Hosts::start(2).await;
    let series = SeriesGuard::set(attempts, timeout, gap);
    hosts.b().set_reply_delay(GET_HISTORY, delay);
    if let Some(message) = error {
        hosts.b().set_error(GET_HISTORY, message);
    }
    let ctx = new_ctx();
    let coin = token_on(&ctx, "QRC20", &hosts.urls(), None).await;
    (hosts, ctx, coin, series)
}

#[test]
fn a_server_that_serves_a_later_try_is_never_failed_in_between() {
    block_on(async {
        let (hosts, _ctx, coin, _series) =
            probed_second_host(3, 0.4, 0.05, std::time::Duration::from_millis(1500)).await;
        let client = client_of(&coin);
        // Two tries get no answer; the delay is taken away before the third.
        wait_for("the second try", || hosts.b().requests(GET_HISTORY) >= 2).await;
        hosts.b().set_reply_delay(GET_HISTORY, std::time::Duration::ZERO);
        let started = std::time::Instant::now();
        loop {
            let (served, failed, _) = client.contract_history_servers();
            assert!(failed.is_empty(), "the server is not failed while its series runs");
            if served.contains(&hosts.name(1)) {
                break;
            }
            assert!(started.elapsed().as_secs_f64() < 20., "the third try serves the read");
            Timer::sleep(0.01).await;
        }
        assert_eq!(coin.swap_evidence_refusal(), None);
    });
}

#[test]
fn a_server_that_never_answers_is_failed_after_the_series_and_keeps_the_short_gap() {
    block_on(async {
        let (hosts, _ctx, coin, _series) =
            probed_second_host(3, 0.1, 0.05, std::time::Duration::from_millis(1500)).await;
        let client = client_of(&coin);
        wait_for("the failed list", || client.contract_history_servers().1.len() == 1).await;
        assert_eq!(hosts.b().requests(GET_HISTORY), 3);
        // Not due within the short gap, due when it has passed; the long gap does not apply.
        assert!(client
            .claim_contract_history_probes(60., 3600., Some(&hosts.name(1)))
            .is_empty());
        assert_eq!(
            client.claim_contract_history_probes(0., 3600., Some(&hosts.name(1))),
            vec![hosts.name(1)]
        );
        client.end_contract_history_probe(&hosts.name(1), ProbeEnd::Unmarked);
    });
}

#[test]
fn a_server_that_answers_every_try_with_an_error_keeps_the_long_gap() {
    block_on(async {
        let (hosts, _ctx, coin, _series) =
            probed_second_host_answering(3, 0.4, 0.05, std::time::Duration::ZERO, Some("unknown method")).await;
        let client = client_of(&coin);
        wait_for("the failed list", || client.contract_history_servers().1.len() == 1).await;
        assert_eq!(hosts.b().requests(GET_HISTORY), 3);
        assert!(client
            .claim_contract_history_probes(0., 3600., Some(&hosts.name(1)))
            .is_empty());
        assert_eq!(
            client.claim_contract_history_probes(0., 0., Some(&hosts.name(1))),
            vec![hosts.name(1)]
        );
        client.end_contract_history_probe(&hosts.name(1), ProbeEnd::Unmarked);

        // An answer of an ordinary request of the method clears the failure and the long gap.
        hosts.b().clear_error(GET_HISTORY);
        let address = contract_addr_into_rpc_format(&me(&coin));
        let token = contract_addr_into_rpc_format(&coin.contract_address);
        client
            .blockchain_contract_event_get_history_from(&hosts.name(1), &address, &token, QRC20_TRANSFER_TOPIC)
            .compat()
            .await
            .unwrap();
        let (served, failed, _) = client.contract_history_servers();
        assert!(served.contains(&hosts.name(1)) && failed.is_empty());
    });
}

#[test]
fn a_series_of_error_answers_and_timeouts_keeps_the_short_gap() {
    block_on(async {
        let (hosts, _ctx, coin, _series) =
            probed_second_host_answering(3, 0.2, 0.3, std::time::Duration::ZERO, Some("unknown method")).await;
        let client = client_of(&coin);
        // The first try is answered with an error; the next two get no answer.
        wait_for("the first try", || hosts.b().requests(GET_HISTORY) >= 1).await;
        hosts
            .b()
            .set_reply_delay(GET_HISTORY, std::time::Duration::from_millis(1500));
        wait_for("the failed list", || client.contract_history_servers().1.len() == 1).await;
        assert_eq!(
            client.claim_contract_history_probes(0., 3600., Some(&hosts.name(1))),
            vec![hosts.name(1)]
        );
        client.end_contract_history_probe(&hosts.name(1), ProbeEnd::Unmarked);
    });
}

#[test]
fn a_cancelled_series_releases_the_server_and_does_not_mark_it_failed() {
    block_on(async {
        let (hosts, _ctx, coin, _series) =
            probed_second_host(3, 5., 0.05, std::time::Duration::from_millis(1500)).await;
        let client = client_of(&coin);
        wait_for("the first try", || hosts.b().requests(GET_HISTORY) >= 1).await;
        coin.end_capability_probes();
        wait_for("the release of the server", || {
            !client
                .claim_contract_history_probes(0., 0., Some(&hosts.name(1)))
                .is_empty()
        })
        .await;
        let (_, failed, _) = client.contract_history_servers();
        assert!(failed.is_empty(), "a cancelled series marks nothing");
        client.end_contract_history_probe(&hosts.name(1), ProbeEnd::Unmarked);
    });
}

#[test]
fn an_error_answer_to_the_event_history_does_not_count() {
    block_on(async {
        let hosts = Hosts::start(2).await;
        for server in hosts.both() {
            server.set_error_object(GET_HISTORY, json!({"code": 1, "message": "history too large"}));
        }
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRC20", &hosts.urls(), None).await;
        wait_for("the probe of both hosts", || {
            hosts.a().requests(GET_HISTORY) == 3 && hosts.b().requests(GET_HISTORY) == 3
        })
        .await;
        Timer::sleep(0.2).await;
        assert_eq!(coin.swap_evidence_policy(), SwapEvidencePolicy::Insufficient {
            hosts: 0
        });
        let refusal = coin.swap_evidence_refusal().unwrap();
        assert!(refusal.contains("served: none"), "the refusal lists no host as served");
    });
}

#[test]
fn a_trusted_host_needs_the_capability_too() {
    block_on(async {
        let hosts = Hosts::start(2).await;
        hosts
            .a()
            .set_reply_delay(GET_HISTORY, std::time::Duration::from_millis(1500));
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRC20", &hosts.urls(), Some(&hosts.name(0))).await;

        // Refused before the trusted host has served the read, with a text that names it as not asked yet: its probe
        // runs.
        assert_eq!(coin.swap_evidence_policy(), SwapEvidencePolicy::Insufficient {
            hosts: 0
        });
        let refusal = coin.swap_evidence_refusal().unwrap();
        assert_eq!(
            refusal,
            format!(
                "QRC20: the trusted Electrum server {} of QTUM has not been asked yet; the check repeats within a \
                 minute; QRC20 swaps need the server named by swap_evidence_node to serve \
                 blockchain.contract.event.get_history: add a server that serves it to the server list, or name one \
                 of the list that does",
                hosts.name(0)
            )
        );
        assert!(!refusal.contains("://"), "the refusal holds no URL");
        // A running swap's reads wait meanwhile.
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), SENT);
        }
        let error = search(&coin, &payment).await.unwrap_err();
        assert_undetermined(&error, "fewer than two nodes answered");

        // Admitted once it has; only the trusted host was probed, once.
        wait_for("the trusted host that served the event history", || {
            coin.swap_evidence_refusal().is_none()
        })
        .await;
        assert_eq!(coin.swap_evidence_policy(), SwapEvidencePolicy::Trusted {
            node: hosts.name(0)
        });
        assert_eq!(search(&coin, &payment).await.unwrap(), None);
        assert_eq!(hosts.a().requests(GET_HISTORY), 1);
        assert_eq!(hosts.b().requests(GET_HISTORY), 0);
    });
}

#[test]
fn a_trusted_host_that_answers_the_event_history_with_an_error_is_refused() {
    block_on(async {
        let hosts = Hosts::start(2).await;
        // The other host serves the read; that does not help.
        hosts.a().set_error(GET_HISTORY, "unknown method");
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRC20", &hosts.urls(), Some(&hosts.name(0))).await;
        wait_for("the probe of the trusted host", || hosts.a().requests(GET_HISTORY) >= 1).await;
        let client = client_of(&coin);
        wait_for("the end of the probe", || {
            client.claim_contract_history_probes(0., 0., Some(&hosts.name(0))).len() == 1
        })
        .await;
        client.end_contract_history_probe(&hosts.name(0), ProbeEnd::Unmarked);
        assert_eq!(coin.swap_evidence_policy(), SwapEvidencePolicy::Insufficient {
            hosts: 0
        });
        let refusal = coin.swap_evidence_refusal().unwrap();
        assert_eq!(
            refusal,
            format!(
                "QRC20: the trusted Electrum server {} of QTUM did not serve blockchain.contract.event.get_history at \
                 the last check (answered every request with an error); QRC20 swaps need the server named by swap_evidence_node to serve \
                 blockchain.contract.event.get_history: add a server that serves it to the server list, or name one \
                 of the list that does",
                hosts.name(0)
            )
        );
        assert!(!refusal.contains("://"), "the refusal holds no URL");
        // The refusals asked for a new probe, which is bounded to once a minute for the host, and the other host is
        // never probed.
        Timer::sleep(0.3).await;
        assert_eq!(hosts.a().requests(GET_HISTORY), 3);
        assert_eq!(hosts.b().requests(GET_HISTORY), 0);

        // Once the trusted host serves the read, the token is admitted.
        hosts.a().clear_error(GET_HISTORY);
        let address = contract_addr_into_rpc_format(&me(&coin));
        let token = contract_addr_into_rpc_format(&coin.contract_address);
        client
            .blockchain_contract_event_get_history_from(&hosts.name(0), &address, &token, QRC20_TRANSFER_TOPIC)
            .compat()
            .await
            .unwrap();
        assert_eq!(coin.swap_evidence_refusal(), None);
    });
}

/// The single-host switch (`swap_evidence_allow_single_host`, on by default): a token whose platform lists ONE
/// configured Electrum host is `Trusted` on it through the UTXO builder, and the capability rule of a trusted server
/// then applies to that host: refused until it has served the contract-event history, admitted after.
#[test]
fn one_configured_host_is_trusted_and_needs_the_capability() {
    block_on(async {
        let hosts = Hosts::start(1).await;
        hosts.a().set_error(GET_HISTORY, "unknown method");
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRC20", &hosts.urls(), None).await;
        assert_eq!(coin.utxo.swap_evidence, SwapEvidencePolicy::Trusted {
            node: hosts.name(0)
        });
        wait_for("the probe of the one host", || hosts.a().requests(GET_HISTORY) >= 1).await;
        let client = client_of(&coin);
        wait_for("the end of the probe", || {
            client.claim_contract_history_probes(0., 0., Some(&hosts.name(0))).len() == 1
        })
        .await;
        client.end_contract_history_probe(&hosts.name(0), ProbeEnd::Unmarked);

        // Refused while the host has not served the read, with the text of a trusted server.
        assert_eq!(coin.swap_evidence_policy(), SwapEvidencePolicy::Insufficient {
            hosts: 0
        });
        let refusal = coin.swap_evidence_refusal().unwrap();
        assert!(
            refusal.contains(&format!("trusted Electrum server {}", hosts.name(0))),
            "the refusal names the trusted host"
        );
        assert!(!refusal.contains("://"), "the refusal holds no URL");

        // Admitted once the host serves the read.
        hosts.a().clear_error(GET_HISTORY);
        let address = contract_addr_into_rpc_format(&me(&coin));
        let token = contract_addr_into_rpc_format(&coin.contract_address);
        client
            .blockchain_contract_event_get_history_from(&hosts.name(0), &address, &token, QRC20_TRANSFER_TOPIC)
            .compat()
            .await
            .unwrap();
        assert_eq!(coin.swap_evidence_refusal(), None);
        assert_eq!(coin.swap_evidence_policy(), SwapEvidencePolicy::Trusted {
            node: hosts.name(0)
        });
    });
}

#[test]
fn two_ports_of_one_host_count_once() {
    block_on(async {
        let hosts = Hosts::start(2).await;
        let urls = vec![format!("a.test:{}", hosts.port(0)), format!("A.test:{}", hosts.port(1))];
        let ctx = strict_ctx();
        let coin = token_on(&ctx, "QRC20", &urls, None).await;
        assert_eq!(coin.swap_evidence_policy(), SwapEvidencePolicy::Insufficient {
            hosts: 1
        });
        let refusal = coin.swap_evidence_refusal().unwrap();
        assert!(
            refusal.contains("fewer than two nodes"),
            "the refusal says that the coin has fewer than two nodes"
        );
        assert!(
            refusal.contains("swap_evidence_node"),
            "the text names swap_evidence_node"
        );
        Timer::sleep(0.3).await;
        assert_eq!(hosts.a().requests(GET_HISTORY), 0);
        assert_eq!(hosts.b().requests(GET_HISTORY), 0);
    });
}

#[test]
fn capability_recorded_by_one_token_serves_another_on_the_shared_client() {
    block_on(async {
        let (hosts, ctx, coin) = two_host_token().await;
        let other = token_on(&ctx, "QRC20B", &hosts.urls(), None).await;
        assert!(std::sync::Arc::ptr_eq(&client_of(&coin).0, &client_of(&other).0));
        // Admitted at once, and the hosts are not asked again.
        assert_eq!(other.swap_evidence_refusal(), None);
        Timer::sleep(0.3).await;
        assert_eq!(hosts.a().requests(GET_HISTORY), 1);
        assert_eq!(hosts.b().requests(GET_HISTORY), 1);
    });
}

// ---- The text of an undetermined read ----

#[test]
fn an_undetermined_qrc20_read_carries_the_prefix_and_names_hosts_only() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), SENT);
        }
        serve_refund(hosts.b(), &refund_tx(&coin, me(&coin)));
        let error = search(&coin, &payment).await.unwrap_err();
        assert!(
            error.starts_with(PREFIX),
            "the error starts with the marker of an undetermined read"
        );
        assert!(error.contains(&hosts.name(0)), "the error names the first host");
        assert!(error.contains(&hosts.name(1)), "the error names the second host");
        for forbidden in ["://", "tcp", "ssl", "wss", "@"] {
            assert!(
                !error.to_lowercase().contains(forbidden),
                "the error holds no URL, scheme or credential mark"
            );
        }
        assert!(
            error.contains("swap_evidence_node"),
            "the text names swap_evidence_node"
        );
    });
}

#[test]
fn the_undetermined_text_is_built_from_the_undetermined_value() {
    let undetermined = Undetermined {
        reason: UndeterminedReason::Disagree,
        per_node: vec![
            ("a.test:50001".to_owned(), "NotSpent at block 800".to_owned()),
            ("b.test:50001".to_owned(), "no answer: timeout".to_owned()),
        ],
    };
    let text = undetermined_text(&undetermined);
    assert!(is_undetermined(&text), "the text is an undetermined read");
    assert!(
        text.contains("a.test:50001") && text.contains("b.test:50001"),
        "the text names both hosts"
    );
}

/// CRD ch.51 R80, R81: the warning of an undetermined read names the kind and the fixes, and no server; the error
/// text keeps what each server said.
#[test]
fn the_warning_of_an_undetermined_read_holds_no_host_label() {
    let undetermined = Undetermined {
        reason: UndeterminedReason::Disagree,
        per_node: vec![
            ("a.test:50001".to_owned(), "NotSpent at block 800".to_owned()),
            ("b.test:50002".to_owned(), "no answer: timeout".to_owned()),
        ],
    };
    let (warning, text) = undetermined_texts("QRC20", "spend state", "payment transaction 11", &undetermined);
    assert!(
        is_undetermined(&warning),
        "the warning carries the marker of an undetermined read"
    );
    for expected in ["the nodes disagree", "QRC20", "spend state", "swap_evidence_node"] {
        assert!(
            warning.contains(expected),
            "the warning names the reason, the coin, the read and the fix"
        );
    }
    for node_text in [
        "a.test",
        "b.test",
        "50001",
        "50002",
        "NotSpent",
        "no answer",
        "block 800",
    ] {
        assert!(
            !warning.contains(node_text),
            "the warning names no server and no answer of a server"
        );
    }
    assert!(
        text.contains("a.test:50001: NotSpent at block 800") && text.contains("b.test:50002: no answer: timeout"),
        "the error text keeps what each server said"
    );
}

#[test]
fn the_qrc20_family_has_adopted_the_rule() {
    assert!(crate::swap_evidence::family_adopted(
        crate::swap_evidence::SwapFamily::Qrc20
    ));
}

/// The readiness check before a swap starts (maintainer decision of 2026-11-25/26 under R100): only the hosts that
/// have served the contract-event history count. With one capable host down, the token is not ready although a host
/// that never served the history answers; with both capable hosts answering it is ready.
#[test]
fn readiness_counts_only_the_hosts_that_serve_the_contract_history() {
    block_on(async {
        let hosts = Hosts::start(3).await;
        hosts.servers.iter().for_each(show_readable_chain);
        hosts.servers[2].set_error(GET_HISTORY, "unknown method");
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRC20R", &hosts.urls(), None).await;
        wait_for("two hosts that served the event history", || {
            coin.swap_evidence_refusal().is_none()
        })
        .await;
        assert_eq!(coin.swap_evidence_ready().await, Ok(()));

        hosts.b().set_behavior(StubBehavior::Down).await;
        client_of(&coin).forget_readiness_answers();
        let error = coin.swap_evidence_ready().await.expect_err("one capable host answers");
        assert_eq!(
            error,
            "QRC20R: swap evidence not available (fewer than two hosts answering)"
        );
        assert!(!error.contains(".test"), "the text names no host: {error}");
    });
}

/// The chain time is read from every usable server, as the refund gate reads it: a server that never served the
/// contract-event history stands in for a capable one whose headers cannot be read. With two such servers the token is
/// not ready.
#[test]
fn readiness_takes_the_chain_time_from_a_server_without_the_contract_history() {
    block_on(async {
        for capable_readable in [true, false] {
            let hosts = Hosts::start(3).await;
            hosts.servers[2].set_error(GET_HISTORY, "unknown method");
            show_readable_chain(&hosts.servers[2]);
            if capable_readable {
                show_readable_chain(hosts.a());
            }
            let ctx = new_ctx();
            let coin = token_on(&ctx, "QRC20T", &hosts.urls(), None).await;
            wait_for("two hosts that served the event history", || {
                coin.swap_evidence_refusal().is_none()
            })
            .await;
            let expected = if capable_readable {
                Ok(())
            } else {
                Err("QRC20T: swap evidence not available (the chain time cannot be read)".to_owned())
            };
            assert_eq!(coin.swap_evidence_ready().await, expected);
            assert_eq!(hosts.servers[2].requests(HEADERS), 1);
        }
    });
}

/// A trusted server: the token is ready while it answers, and not while it does not.
#[test]
fn readiness_of_a_trusting_token() {
    block_on(async {
        let (hosts, _ctx, coin) = trusting_token().await;
        show_readable_chain(hosts.a());
        assert_eq!(coin.swap_evidence_ready().await, Ok(()));
        hosts.a().set_behavior(StubBehavior::Down).await;
        client_of(&coin).forget_readiness_answers();
        assert_eq!(
            coin.swap_evidence_ready().await,
            Err("QRC20: swap evidence not available (the trusted node is not answering)".to_owned())
        );
    });
}

// ---- The repeat of the capability probe and the kind of a failure ----

/// The tick of the repeat and the gaps of the claim of the token with `ticker`; removed when the test ends.
struct RepeatGuard(String);

impl RepeatGuard {
    fn set(ticker: &str, tick_secs: f64, gap_secs: f64, refused_gap_secs: f64) -> RepeatGuard {
        let mut settings = super::qrc20_swap_evidence::REPEAT_SETTINGS_FOR_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        settings.push((ticker.to_owned(), super::qrc20_swap_evidence::RepeatSettings {
            tick_secs,
            gap_secs,
            refused_gap_secs,
        }));
        RepeatGuard(ticker.to_owned())
    }
}

impl Drop for RepeatGuard {
    fn drop(&mut self) {
        super::qrc20_swap_evidence::REPEAT_SETTINGS_FOR_TESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|(ticker, _)| *ticker != self.0);
    }
}

/// The delay that makes a try of the series end without an answer.
const NO_ANSWER: std::time::Duration = std::time::Duration::from_millis(1500);

/// A host that fails its first series without an answer and serves later ends as served with nothing asking: no
/// policy, no refusal and no request in between, only the repeat.
#[test]
fn the_repeat_probes_a_failed_host_again_by_itself() {
    block_on(async {
        let hosts = Hosts::start(2).await;
        let _series = SeriesGuard::set(2, 0.1, 0.02);
        let _repeat = RepeatGuard::set("QRCREP1", 0.03, 0.1, 3600.);
        hosts.b().set_reply_delay(GET_HISTORY, NO_ANSWER);
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRCREP1", &hosts.urls(), None).await;
        coin.start_capability_repeat();
        let client = client_of(&coin);
        wait_for("the failed series of the second host", || {
            client.contract_history_servers().1.len() == 1
        })
        .await;
        hosts.b().set_reply_delay(GET_HISTORY, std::time::Duration::ZERO);
        wait_for("the second host served by the repeat", || {
            client.contract_history_servers().0.contains(&hosts.name(1))
        })
        .await;
        assert!(client.contract_history_servers().1.is_empty());
        assert_eq!(coin.swap_evidence_refusal(), None);
    });
}

/// While the rule is met the repeat asks nothing.
#[test]
fn the_repeat_starts_no_request_while_the_rule_is_met() {
    block_on(async {
        let hosts = Hosts::start(2).await;
        let _repeat = RepeatGuard::set("QRCREP2", 0.02, 0.0, 0.0);
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRCREP2", &hosts.urls(), None).await;
        coin.start_capability_repeat();
        let client = client_of(&coin);
        wait_for("both hosts served", || client.contract_history_servers().0.len() == 2).await;
        Timer::sleep(0.4).await;
        assert_eq!(hosts.a().requests(GET_HISTORY), 1);
        assert_eq!(hosts.b().requests(GET_HISTORY), 1);
    });
}

/// A token whose second host never answers in time, so that the repeat keeps probing it: one try per series, a short
/// gap, a fast tick.
async fn repeating_token(ticker: &str) -> (Hosts, MmArc, Qrc20Coin, SeriesGuard, RepeatGuard) {
    let hosts = Hosts::start(2).await;
    let series = SeriesGuard::set(1, 0.05, 0.02);
    let repeat = RepeatGuard::set(ticker, 0.02, 0.05, 3600.);
    hosts.b().set_reply_delay(GET_HISTORY, NO_ANSWER);
    let ctx = new_ctx();
    let coin = token_on(&ctx, ticker, &hosts.urls(), None).await;
    coin.start_capability_repeat();
    wait_for("the repeat has probed the second host three times", || {
        hosts.b().requests(GET_HISTORY) >= 3
    })
    .await;
    (hosts, ctx, coin, series, repeat)
}

#[test]
fn the_repeat_ends_when_the_token_is_disabled() {
    block_on(async {
        let (hosts, _ctx, coin, _series, _repeat) = repeating_token("QRCREP3").await;
        coin.end_capability_probes();
        Timer::sleep(0.2).await;
        let asked = hosts.b().requests(GET_HISTORY);
        Timer::sleep(0.5).await;
        assert_eq!(hosts.b().requests(GET_HISTORY), asked);
    });
}

#[test]
fn the_repeat_ends_when_the_token_is_dropped() {
    block_on(async {
        let (hosts, _ctx, coin, _series, _repeat) = repeating_token("QRCREP4").await;
        let weak = std::sync::Arc::downgrade(&coin.0);
        drop(coin);
        // The repeat holds the token for the moment of one look at the rule, and no longer.
        wait_for("the token to be released", || weak.strong_count() == 0).await;
        Timer::sleep(0.2).await;
        let asked = hosts.b().requests(GET_HISTORY);
        Timer::sleep(0.5).await;
        assert_eq!(hosts.b().requests(GET_HISTORY), asked);
    });
}

/// More rounds than the keeper holds do not end the repeat, and a disabled keeper takes no repeat.
#[test]
fn more_rounds_than_kept_do_not_end_the_repeat() {
    use futures::FutureExt;
    let probes = CapabilityProbes::new();
    let (repeat, handle) = futures::future::abortable(futures::future::pending::<()>());
    assert!(probes.set_repeat(handle));
    for _ in 0..20 {
        let (_round, round_handle) = futures::future::abortable(futures::future::pending::<()>());
        assert!(probes.add(round_handle));
    }
    assert!(repeat.now_or_never().is_none(), "the repeat is still running");
    let (repeat, handle) = futures::future::abortable(futures::future::pending::<()>());
    assert!(probes.set_repeat(handle));
    probes.end();
    assert!(
        matches!(repeat.now_or_never(), Some(Err(_))),
        "the end aborts the repeat"
    );
    let (_, handle) = futures::future::abortable(futures::future::pending::<()>());
    assert!(!probes.set_repeat(handle), "a disabled keeper takes no repeat");
}

/// The lists and the refusal of a token whose second host fails every try in one way: `kind` and its phrase.
async fn failed_second_host(ticker: &str, prepare: impl FnOnce(&Hosts), kind: ProbeFailure, phrase: &str) {
    let hosts = Hosts::start(2).await;
    let _series = SeriesGuard::set(2, 0.1, 0.02);
    prepare(&hosts);
    let ctx = new_ctx();
    let coin = token_on(&ctx, ticker, &hosts.urls(), None).await;
    let client = client_of(&coin);
    wait_for("the failed list", || client.contract_history_servers().1.len() == 1).await;
    assert_eq!(client.contract_history_servers().1, vec![(hosts.name(1), kind)]);
    let refusal = coin.swap_evidence_refusal().unwrap();
    assert!(
        refusal.contains(&format!("failed: {} ({phrase}); not yet asked: none)", hosts.name(1))),
        "the refusal names the kind: {refusal}"
    );
    assert!(!refusal.contains("://"), "the refusal holds no URL");
}

#[test]
fn a_failed_series_shows_the_kind_of_its_last_try() {
    block_on(async {
        failed_second_host(
            "QRCK1",
            |hosts| hosts.b().set_error(GET_HISTORY, "unknown method"),
            ProbeFailure::EveryErrorAnswer,
            "answered every request with an error",
        )
        .await;
        failed_second_host(
            "QRCK2",
            |hosts| hosts.b().set_reply_delay(GET_HISTORY, NO_ANSWER),
            ProbeFailure::NoAnswerInTime,
            "no answer in time",
        )
        .await;
        failed_second_host(
            "QRCK3",
            |hosts| hosts.b().set_result(GET_HISTORY, json!("not a list")),
            ProbeFailure::Unreadable,
            "answer could not be read",
        )
        .await;
    });
}

#[test]
fn a_host_that_is_down_shows_connection_failed() {
    block_on(async {
        let hosts = Hosts::start(2).await;
        let _series = SeriesGuard::set(2, 2., 0.02);
        hosts.b().set_behavior(StubBehavior::Down).await;
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRCK4", &hosts.urls(), None).await;
        let client = client_of(&coin);
        wait_for("the failed list", || client.contract_history_servers().1.len() == 1).await;
        assert_eq!(client.contract_history_servers().1, vec![(
            hosts.name(1),
            ProbeFailure::ConnectionFailed
        )]);
        let refusal = coin.swap_evidence_refusal().unwrap();
        assert!(refusal.contains("(connection failed)"), "{refusal}");
    });
}

/// A series of error answers and then a timeout shows "no answer in time" and keeps the short gap; three error
/// answers keep the long gap and show "answered every request with an error".
#[test]
fn the_kind_comes_from_the_last_try_and_the_gap_from_all_of_them() {
    block_on(async {
        let (hosts, _ctx, coin, _series) =
            probed_second_host_answering(3, 0.2, 0.3, std::time::Duration::ZERO, Some("unknown method")).await;
        let client = client_of(&coin);
        wait_for("the first try", || hosts.b().requests(GET_HISTORY) >= 1).await;
        hosts.b().set_reply_delay(GET_HISTORY, NO_ANSWER);
        wait_for("the failed list", || client.contract_history_servers().1.len() == 1).await;
        assert_eq!(client.contract_history_servers().1, vec![(
            hosts.name(1),
            ProbeFailure::NoAnswerInTime
        )]);
        assert_eq!(
            client.claim_contract_history_probes(0., 3600., Some(&hosts.name(1))),
            vec![hosts.name(1)]
        );
        client.end_contract_history_probe(&hosts.name(1), ProbeEnd::Unmarked);
    });
}

/// A timeout and then an error answer on the last try shows "answered with an error" and keeps the short gap.
#[test]
fn a_timeout_and_then_an_error_answer_shows_the_error_kind_and_keeps_the_short_gap() {
    block_on(async {
        let (hosts, _ctx, coin, _series) = probed_second_host(2, 0.2, 0.3, NO_ANSWER).await;
        let client = client_of(&coin);
        wait_for("the first try", || hosts.b().requests(GET_HISTORY) >= 1).await;
        // The first try ends without an answer at 0.2 s; the second starts at 0.5 s and gets an error answer.
        Timer::sleep(0.3).await;
        hosts.b().set_reply_delay(GET_HISTORY, std::time::Duration::ZERO);
        hosts.b().set_error(GET_HISTORY, "unknown method");
        wait_for("the failed list", || client.contract_history_servers().1.len() == 1).await;
        assert_eq!(client.contract_history_servers().1, vec![(
            hosts.name(1),
            ProbeFailure::ErrorAnswer
        )]);
        assert_eq!(
            client.claim_contract_history_probes(0., 3600., Some(&hosts.name(1))),
            vec![hosts.name(1)]
        );
        client.end_contract_history_probe(&hosts.name(1), ProbeEnd::Unmarked);
    });
}

#[test]
fn three_error_answers_show_the_error_kind_and_keep_the_long_gap() {
    block_on(async {
        let (hosts, _ctx, coin, _series) =
            probed_second_host_answering(3, 0.4, 0.05, std::time::Duration::ZERO, Some("unknown method")).await;
        let client = client_of(&coin);
        wait_for("the failed list", || client.contract_history_servers().1.len() == 1).await;
        assert_eq!(client.contract_history_servers().1, vec![(
            hosts.name(1),
            ProbeFailure::EveryErrorAnswer
        )]);
        assert!(client
            .claim_contract_history_probes(0., 3600., Some(&hosts.name(1)))
            .is_empty());
    });
}

/// A served answer clears the kind.
#[test]
fn a_served_answer_clears_the_kind() {
    block_on(async {
        let (hosts, _ctx, coin, _series) =
            probed_second_host_answering(2, 0.4, 0.05, std::time::Duration::ZERO, Some("unknown method")).await;
        let client = client_of(&coin);
        wait_for("the failed list", || client.contract_history_servers().1.len() == 1).await;
        hosts.b().clear_error(GET_HISTORY);
        let address = contract_addr_into_rpc_format(&me(&coin));
        let token = contract_addr_into_rpc_format(&coin.contract_address);
        client
            .blockchain_contract_event_get_history_from(&hosts.name(1), &address, &token, QRC20_TRANSFER_TOPIC)
            .compat()
            .await
            .unwrap();
        let (served, failed, _) = client.contract_history_servers();
        assert!(served.contains(&hosts.name(1)) && failed.is_empty());
    });
}

/// The refusal of a trusted server that failed shows the kind.
#[test]
fn the_trusted_refusal_shows_the_kind() {
    block_on(async {
        let hosts = Hosts::start(2).await;
        let _series = SeriesGuard::set(2, 0.1, 0.02);
        hosts.a().set_reply_delay(GET_HISTORY, NO_ANSWER);
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRCK5", &hosts.urls(), Some(&hosts.name(0))).await;
        let client = client_of(&coin);
        wait_for("the failed list", || client.contract_history_servers().1.len() == 1).await;
        let refusal = coin.swap_evidence_refusal().unwrap();
        assert!(
            refusal.contains("did not serve blockchain.contract.event.get_history at the last check (no answer in time); QRC20 swaps need"),
            "{refusal}"
        );
    });
}

/// A resource refusal of a try, and a host that is on hold, show "refused for its resource limit" in the lists and in the
/// refusal; the kind is not the one of the long gap.
#[test]
fn a_resource_refusal_and_a_hold_show_the_resource_limit_kind() {
    block_on(async {
        let refusal = json!({"code": -101, "message": "excessive resource usage"});
        failed_second_host(
            "QRCK6",
            |hosts| hosts.b().set_error_object(GET_HISTORY, refusal.clone()),
            ProbeFailure::ResourceLimit,
            "refused for its resource limit",
        )
        .await;
        failed_second_host(
            "QRCK7",
            |hosts| hosts.b().set_version_error(Some(refusal.clone())),
            ProbeFailure::ResourceLimit,
            "refused for its resource limit",
        )
        .await;
    });
}

/// A series that ends with a resource refusal keeps the short gap, even when every try ended so.
#[test]
fn a_resource_refusal_series_keeps_the_short_gap() {
    block_on(async {
        let hosts = Hosts::start(2).await;
        let _series = SeriesGuard::set(2, 0.4, 0.05);
        hosts.b().set_error_object(
            GET_HISTORY,
            json!({"code": -101, "message": "excessive resource usage"}),
        );
        let ctx = new_ctx();
        let coin = token_on(&ctx, "QRCK8", &hosts.urls(), None).await;
        let client = client_of(&coin);
        wait_for("the failed list", || client.contract_history_servers().1.len() == 1).await;
        assert_eq!(client.contract_history_servers().1, vec![(
            hosts.name(1),
            ProbeFailure::ResourceLimit
        )]);
        assert_eq!(
            client.claim_contract_history_probes(0., 3600., Some(&hosts.name(1))),
            vec![hosts.name(1)]
        );
        client.end_contract_history_probe(&hosts.name(1), ProbeEnd::Unmarked);
    });
}

/// CRD ch.51 §51.12 T58 item 2: the confirmation read answers a mined swap contract call whose receipt is excepted
/// with the marker of a claim that was mined and failed, keeping the coin's text, when two hosts agree on it and
/// from the trusted host alone; a receipt with `excepted` none confirms without it.
#[test]
fn t58_2_an_excepted_call_is_answered_with_the_mined_and_failed_marker() {
    block_on(async {
        let (hosts, _ctx, coin) = two_host_token().await;
        let payment = payment_tx(&coin, me(&coin));
        for server in hosts.both() {
            serve_payment(server, &payment, counterparty(), SENT);
        }
        coin.wait_for_confirmations_and_check_result(payment.clone(), 1, false, now() + 20, 1)
            .await
            .expect("a receipt with excepted none confirms");
        for server in hosts.both() {
            server.set_params_result(
                GET_RECEIPT,
                json!([txid_of(&payment)]),
                receipt(&payment, vec![], "Revert"),
            );
        }
        let error = coin
            .wait_for_confirmations_and_check_result(payment.clone(), 1, false, now() + 20, 1)
            .await
            .unwrap_err();
        assert!(crate::swap_evidence::is_mined_and_failed(&error), "{error}");
        assert!(error.contains("Contract call failed with an error: Revert"), "{error}");
        assert!(error.contains(&txid_of(&payment)), "{error}");
    });
    block_on(async {
        let (hosts, _ctx, coin) = trusting_token().await;
        let payment = payment_tx(&coin, me(&coin));
        serve_payment(hosts.a(), &payment, counterparty(), SENT);
        hosts.a().set_params_result(
            GET_RECEIPT,
            json!([txid_of(&payment)]),
            receipt(&payment, vec![], "OutOfGas"),
        );
        let error = coin
            .wait_for_confirmations_and_check_result(payment.clone(), 1, false, now() + 20, 1)
            .await
            .unwrap_err();
        assert!(crate::swap_evidence::is_mined_and_failed(&error), "{error}");
    });
}

/// CRD ch.51 §51.12 T59 items 2 and 4 and T61 item 6, QRC20: a resend uses 1.5, 2 and 3 times the fixed claim limit
/// of 100,000, rounded up, in the gas of its contract call; the claim is a UTXO-based transaction.
#[test]
fn t59_and_t61_6_the_qrc20_claim_limit_by_step_and_its_rebroadcast() {
    use crate::{ClaimGasStep, SwapOps};
    block_on(async {
        let (_hosts, _ctx, coin) = two_host_token().await;
        let steps = [ClaimGasStep::OneAndAHalf, ClaimGasStep::Double, ClaimGasStep::Triple];
        let limits: Vec<Option<u64>> = steps.iter().map(|step| coin.legacy_claim_gas_limit(*step)).collect();
        assert_eq!(limits, [Some(150_000), Some(200_000), Some(300_000)]);
        assert_eq!(QRC20_GAS_LIMIT_DEFAULT, 100_000);
        let first = coin
            .receiver_spend_output(&swap_contract(), swap_id(), value(), SECRET.to_vec(), counterparty())
            .unwrap();
        let resent = coin
            .receiver_spend_output_with_gas_limit(
                &swap_contract(),
                swap_id(),
                value(),
                SECRET.to_vec(),
                counterparty(),
                ClaimGasStep::Double.limit(QRC20_GAS_LIMIT_DEFAULT),
            )
            .unwrap();
        assert_eq!(first.gas_limit, QRC20_GAS_LIMIT_DEFAULT);
        assert_eq!(resent.gas_limit, 200_000);
        assert_eq!(first.gas_price, resent.gas_price, "the price is not touched");
        assert!(coin.claim_is_utxo_transaction());
    });
}
