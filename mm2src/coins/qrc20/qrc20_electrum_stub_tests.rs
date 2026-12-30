//! Offline characterization tests of QRC20 tokens over Electrum (CRD ch.38 §38.6.4Q, tests T38.6.4Q.2 to Q.6).
//!
//! Every test activates a real token (`lp_coininit`, the builder the legacy `electrum` method uses) over one or two
//! scripted loopback Electrum servers ([`StubServer`]) and pins what this tree does today. Where this tree differs
//! from the reference text of §38.6.4Q, the test says so in a comment.
//!
//! The module is a child of `history` so that the collector's private steps (`process_tx_ids`,
//! `request_tx_history`, `check_if_history_update_is_needed`) can be called directly.
//!
//! Level of the activation tests: the legacy `electrum` method itself lives in `mm2_main` and answers over HTTP; these
//! tests run what it does to the coin: `lp_coininit` (build and registration), then the bounded balance read and,
//! when that fails, the deregistration (`activate_like_electrum`). The HTTP status and the response body are not
//! covered here.

use super::*;
use crate::utxo::qtum::{QtumBasedCoin, QtumCoin, QtumDelegationOps, QtumDelegationRequest};
use crate::utxo::rpc_clients::electrum_stub_server::StubServer;
use crate::utxo::rpc_clients::{with_call_budget, ElectrumClient};
use crate::utxo::UtxoCoinFields;
use crate::{disable_coin, disable_platform_with_dependents, lp_coinfind, lp_coininit, CoinsContext, MmCoinEnum,
            StakingInfosDetails, WithdrawRequest};
use chain::{OutPoint, TransactionInput};
use common::block_on;
use crypto::CryptoCtx;
use mm2_core::mm_ctx::MmCtxBuilder;
use mocktopus::mocking::{MockResult, Mockable};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::Duration;

const TOKEN_CONTRACT: &str = "d362e096e873eb7907e205fadc6175c6fec7bc44";
const SWAP_CONTRACT: &str = "0xba8b71f3544b93e2f681f996da519a98ace0107a";
const CALL: &str = "blockchain.contract.call";
const GET_HISTORY: &str = "blockchain.contract.event.get_history";
/// The server's own spelling (R38.6.4Q.8 item 3).
const GET_RECEIPT: &str = "blochchain.transaction.get_receipt";
const GET_TX: &str = "blockchain.transaction.get";
const TICKER: &str = "QRC20";
/// ABI selector of `decimals()`.
const DECIMALS_CALL_DATA: &str = "313ce567";
const TIP_METHOD: &str = "blockchain.headers.subscribe";

// ---- Fixtures ----

static ENV_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A node context with the token's coins-file entry, the Electrum settings of the reference (listed server order,
/// no read spreading: the rank of a server is its place in the request) and a database directory of its own.
struct TokenEnv {
    ctx: MmArc,
    root: PathBuf,
}

impl Drop for TokenEnv {
    fn drop(&mut self) {
        // Ends the collector of a test at its next check.
        let _ = self.ctx.stop();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn token_conf(decimals: Option<u8>) -> Json {
    let mut conf = json!({
        "coin": TICKER,
        "required_confirmations": 0,
        "pubtype": 120,
        "p2shtype": 110,
        "wiftype": 128,
        "segwit": true,
        "mm2": 1,
        "mature_confirmations": 2000,
        "dust": 72800,
        "protocol": {
            "type": "QRC20",
            "protocol_data": {"platform": "QTUM", "contract_address": format!("0x{TOKEN_CONTRACT}")},
        },
    });
    if let Some(decimals) = decimals {
        conf["decimals"] = json!(decimals);
    }
    conf
}

fn token_env(decimals: Option<u8>) -> TokenEnv {
    let root = std::env::temp_dir().join(format!(
        "kdf-qrc20-stub-{}-{}",
        std::process::id(),
        ENV_COUNTER.fetch_add(1, AtomicOrdering::SeqCst)
    ));
    let ctx = MmCtxBuilder::new()
        .with_conf(json!({
            "coins": [token_conf(decimals)],
            "dbdir": root.to_str().unwrap(),
            "electrum_server_order": "listed",
            "electrum_spread_reads": false,
            // These tests pin the requests of activation and history over one server; with the single-host switch on,
            // that server would be trusted and probed for the contract-event history (see qrc20_swap_evidence_tests).
            "swap_evidence_allow_single_host": false,
        }))
        .into_mm_arc();
    CryptoCtx::init_with_iguana_passphrase(ctx.clone(), "qrc20 electrum stub tests").unwrap();
    std::fs::create_dir_all(ctx.dbdir().join("TRANSACTIONS")).unwrap();
    std::fs::create_dir_all(ctx.dbdir().join("TX_CACHE")).unwrap();
    TokenEnv { ctx, root }
}

fn electrum_request(servers: &[&StubServer], tx_history: bool) -> Json {
    let servers: Vec<_> = servers.iter().map(|server| json!({"url": server.addr()})).collect();
    json!({
        "method": "electrum",
        "coin": TICKER,
        "servers": servers,
        "swap_contract_address": SWAP_CONTRACT,
        "tx_history": tx_history,
    })
}

/// A started stub that answers the tip and, for every `blockchain.contract.call` of the token contract, the balance
/// `units` (a rule that matches the contract only, so that the call data can be asserted afterwards).
async fn token_stub(units: u64) -> StubServer {
    let server = StubServer::start(crate::utxo::rpc_clients::electrum_stub_server::StubBehavior::Answer).await;
    server.set_result(TIP_METHOD, json!({"height": 777, "hex": "00"}));
    serve_balance(&server, units);
    server
}

fn balance_answer(units: u64) -> Json {
    json!({"address": TOKEN_CONTRACT, "executionResult": {"output": format!("{units:064x}")}})
}

fn serve_balance(server: &StubServer, units: u64) {
    server.set_params_prefix_result(CALL, json!([TOKEN_CONTRACT]), balance_answer(units));
}

async fn init_token(env: &TokenEnv, servers: &[&StubServer], tx_history: bool) -> Result<Qrc20Coin, String> {
    match lp_coininit(&env.ctx, TICKER, &electrum_request(servers, tx_history)).await? {
        MmCoinEnum::Qrc20Coin(coin) => Ok(coin),
        _ => panic!("a QRC20 coins-file entry must build a QRC20 coin"),
    }
}

/// What the legacy `electrum` method does to the coin: `lp_coininit`, then one balance read bounded by 20 s (which is
/// also the call budget of its Electrum requests), and the deregistration of the coin when the read fails. Returns the
/// outcome and the coin, when it was built.
async fn activate_like_electrum(
    env: &TokenEnv,
    servers: &[&StubServer],
    tx_history: bool,
) -> (Result<CoinBalance, String>, Option<Qrc20Coin>) {
    let coin = match init_token(env, servers, tx_history).await {
        Ok(coin) => coin,
        Err(e) => return (Err(e), None),
    };
    let balance = with_call_budget(Duration::from_secs(20), async {
        coin.my_balance().compat().await.map_err(|e| e.to_string())
    })
    .await;
    if balance.is_err() {
        disable_coin(&env.ctx, TICKER).await.unwrap();
    }
    (balance, Some(coin))
}

fn balance_of_call_data(coin: &Qrc20Coin) -> String {
    let function = eth::ERC20_CONTRACT.function("balanceOf").unwrap();
    let data = function
        .encode_input(&[Token::Address(coin.my_addr_as_contract_addr().unwrap())])
        .unwrap();
    hex::encode(data)
}

async fn is_registered(env: &TokenEnv) -> bool { lp_coinfind(&env.ctx, TICKER).await.unwrap().is_some() }

async fn wait_until(what: &str, secs: f64, cond: impl Fn() -> bool) {
    let started = std::time::Instant::now();
    while !cond() {
        assert!(started.elapsed().as_secs_f64() < secs, "timed out waiting for {what}");
        Timer::sleep(0.02).await;
    }
}

/// The number of strong holders of a client once it has settled: the count stayed the same for 2 s. The maintenance
/// loop of the client holds a strong handle for the length of a pass (activation pass, resubscription), a transient
/// that comes and goes; a handle kept by a failed activation never goes. Both the baseline and the final count are
/// taken settled and compared for equality, so a transient is waited out in either direction and a kept clone shows
/// as one more holder at the end.
async fn settled_strong_count<T>(weak: &std::sync::Weak<T>) -> usize {
    let started = std::time::Instant::now();
    let (mut last, mut since) = (weak.strong_count(), std::time::Instant::now());
    while since.elapsed().as_secs_f64() < 2. {
        assert!(
            started.elapsed().as_secs_f64() < 60.,
            "the holders of the client did not settle"
        );
        Timer::sleep(0.2).await;
        let now = weak.strong_count();
        if now != last {
            (last, since) = (now, std::time::Instant::now());
        }
    }
    last
}

fn balance_of(units: u64) -> BigDecimal { big_decimal_from_sat(units as i64, 8) }

fn electrum_client_of(coin: &Qrc20Coin) -> ElectrumClient {
    let UtxoRpcClientEnum::Electrum(client) = coin.utxo.rpc_client.clone() else {
        panic!("an Electrum activation builds an Electrum client")
    };
    client
}

/// Waits until `count` sessions of the token's client are maintained, so that a test that counts the sessions or the
/// requests of a request that goes over them starts from the maintained set.
async fn wait_maintained(coin: &Qrc20Coin, count: usize) {
    let client = electrum_client_of(coin);
    let started = std::time::Instant::now();
    while client.count_connected().await != count {
        assert!(started.elapsed().as_secs() < 10, "{count} sessions must be maintained");
        Timer::sleep(0.02).await;
    }
}

// ---- T38.6.4Q.2: methods at activation ----

#[test]
fn t38_6_4q_2_activation_sends_one_balance_call_with_an_empty_sender() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(123_456_789).await;
        let (balance, coin) = activate_like_electrum(&env, &[&server], false).await;
        let coin = coin.unwrap();

        // The balance is decoded from `executionResult.output` (R38.6.4Q.8 item 1).
        assert_eq!(balance.unwrap().spendable, BigDecimal::from_str("1.23456789").unwrap());
        // Exactly one `blockchain.contract.call`: contract, `balanceOf(wallet address)` call data, empty sender.
        assert_eq!(server.requests(CALL), 1);
        assert_eq!(server.request_params(CALL), [json!([
            TOKEN_CONTRACT,
            balance_of_call_data(&coin),
            ""
        ])]);
        // Differs from R38.6.4Q.9 ("no block height"): this tree's build asks the tip once
        // (`blockchain.headers.subscribe`) before the balance call. Nothing else is asked.
        assert_eq!(server.request_methods_in_order(), [TIP_METHOD, CALL]);
        // Neither token information nor a contract-event subscription (R38.6.4Q.5 item 1, R38.6.4Q.8 item 4).
        assert_eq!(server.requests("blockchain.token.get_info"), 0);
        assert_eq!(server.requests("blockchain.contract.event.subscribe"), 0);
        // No history request without `tx_history`.
        assert_eq!(server.requests(GET_HISTORY), 0);
        assert_eq!(server.requests(GET_RECEIPT), 0);
    });
}

#[test]
fn t38_6_4q_2_activation_without_decimals_asks_for_decimals_before_the_balance() {
    block_on(async {
        let env = token_env(None);
        let server = token_stub(2_500_000_000).await;
        // The `decimals()` answer wins over the balance rule: the rule of the exact call data.
        server.set_params_result(CALL, json!([TOKEN_CONTRACT, DECIMALS_CALL_DATA, ""]), balance_answer(8));
        let (balance, coin) = activate_like_electrum(&env, &[&server], false).await;
        let coin = coin.unwrap();

        assert_eq!(coin.utxo.decimals, 8);
        assert_eq!(balance.unwrap().spendable, BigDecimal::from_str("25").unwrap());
        assert_eq!(server.request_params(CALL), [
            json!([TOKEN_CONTRACT, DECIMALS_CALL_DATA, ""]),
            json!([TOKEN_CONTRACT, balance_of_call_data(&coin), ""]),
        ]);
        assert_eq!(server.requests("blockchain.token.get_info"), 0);
        assert_eq!(server.requests("blockchain.contract.event.subscribe"), 0);
    });
}

// ---- T38.6.4Q.3: an error answer at activation ----

/// D38.6.4Q.2 status note, item 1: the error answer moves the request on, but a server that answered a request with an
/// error is not asked again within it, the retry included, so the one listed server is asked once per attempt, and the
/// failure is R38.6.4i's. (Before the decision the error answer ended the request, also asked once.)
#[test]
fn t38_6_4q_3_error_answer_to_the_activation_balance_read_fails_it_and_a_retry_fails_the_same_way() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        server.set_error(CALL, "stub contract error");

        let (first, coin) = activate_like_electrum(&env, &[&server], false).await;
        let first = first.unwrap_err();
        assert!(first.contains("stub contract error"), "{first}");
        // The failure names the server and its error (R38.6.4i).
        assert!(first.contains(&server.addr()), "{first}");
        // The token is not active (deregistered again), and the stub's session is still open: the error answer
        // did not close the session of the client that is still held here.
        assert!(!is_registered(&env).await);
        let coin = coin.unwrap();
        assert!(server.open_connections() >= 1);
        let after_first = server.requests(CALL);
        assert_eq!(after_first, 1);

        // A second attempt fails the same way: not as "already initialized".
        let (second, _coin) = activate_like_electrum(&env, &[&server], false).await;
        let second = second.unwrap_err();
        assert!(second.contains("stub contract error"), "{second}");
        assert!(!second.contains("already"), "{second}");
        assert!(!is_registered(&env).await);
        let asked_second = server.requests(CALL) - after_first;
        assert_eq!(asked_second, 1);
        drop(coin);
    });
}

/// As above for the `decimals()` read of the build: the build fails with the failure of R38.6.4i and registers nothing.
#[test]
fn t38_6_4q_3_error_answer_to_the_decimals_read_fails_the_build_and_registers_nothing() {
    block_on(async {
        let env = token_env(None);
        let server = token_stub(1).await;
        server.set_error(CALL, "stub contract error");

        let first = init_token(&env, &[&server], false)
            .await
            .err()
            .expect("the build fails");
        assert!(first.contains("stub contract error"), "{first}");
        assert!(!is_registered(&env).await);
        // Asked once (see above), and only the `decimals()` call.
        let after_first = server.requests(CALL);
        assert_eq!(after_first, 1);
        assert!(server
            .request_params(CALL)
            .iter()
            .all(|params| params == &json!([TOKEN_CONTRACT, DECIMALS_CALL_DATA, ""])));

        // A second attempt fails the same way, not as "already initialized".
        let second = init_token(&env, &[&server], false)
            .await
            .err()
            .expect("the build fails again");
        assert!(second.contains("stub contract error"), "{second}");
        assert!(!second.contains("already"), "{second}");
        assert_eq!(server.requests(CALL) - after_first, 1);
    });
}

/// D38.6.4Q.2 status note, item 1: the first server answers the contract call with an error, the second answers it
/// correctly, later. The activation succeeds from the second server, the token is registered, and the first server's
/// session is not closed. (Before the decision the error answer ended the activation.)
#[test]
fn t38_6_4q_2_error_answer_of_the_first_server_moves_the_activation_on_to_the_second() {
    block_on(async {
        let env = token_env(Some(8));
        // Listed first: answers the contract call with an error at once. Listed second: answers it correctly, later.
        let erring = token_stub(1).await;
        erring.set_error(CALL, "stub contract error");
        let correct = token_stub(5).await;
        correct.set_reply_delay(CALL, Duration::from_millis(400));

        let (outcome, coin) = activate_like_electrum(&env, &[&erring, &correct], false).await;
        assert_eq!(outcome.unwrap().spendable, balance_of(5));
        assert!(is_registered(&env).await);
        let _coin = coin.unwrap();
        assert_eq!(erring.requests(CALL), 1, "not asked again within the request");
        assert_eq!(correct.requests(CALL), 1);
        // That the error answer closes no session is tested where the sessions are maintained before the request
        // (`t38_6_4q_4_error_answer_to_a_balance_read_moves_on_and_only_every_server_failing_fails_the_read`): during an
        // activation the first request may be the one that connects the servers, and a connection that request opened
        // to a server that is not maintained is released afterwards (R38.6.4f item 2).
    });
}

/// Every listed server answers an error: the activation fails with the failure of R38.6.4i, naming each server.
#[test]
fn t38_6_4q_2_every_server_answering_an_error_fails_the_activation_naming_each_server() {
    block_on(async {
        let env = token_env(Some(8));
        let first = token_stub(1).await;
        first.set_error(CALL, "first stub error");
        let second = token_stub(2).await;
        second.set_error(CALL, "second stub error");

        let (outcome, _coin) = activate_like_electrum(&env, &[&first, &second], false).await;
        let error = outcome.unwrap_err();
        let (first_addr, second_addr) = (first.addr(), second.addr());
        for expected in [
            "first stub error",
            "second stub error",
            first_addr.as_str(),
            second_addr.as_str(),
        ] {
            assert!(error.contains(expected), "{error}");
        }
        assert!(!is_registered(&env).await);
    });
}

// ---- T38.6.4Q.4: an error answer to a balance read ----

/// D38.6.4Q.2 status note, item 1 (before it, one server's error answer failed the read although the other answered).
/// The read goes on to the second server and succeeds; only when every server answers an error does it fail, and the
/// next read asks again.
#[test]
fn t38_6_4q_4_error_answer_to_a_balance_read_moves_on_and_only_every_server_failing_fails_the_read() {
    block_on(async {
        let env = token_env(Some(8));
        let first = token_stub(100).await;
        let second = token_stub(200).await;
        let coin = init_token(&env, &[&first, &second], false).await.unwrap();
        wait_maintained(&coin, 2).await;

        // The higher-ranked (first listed) server takes the read.
        assert_eq!(coin.my_balance().compat().await.unwrap().spendable, balance_of(100));
        assert_eq!((first.requests(CALL), second.requests(CALL)), (1, 0));

        // It starts answering with an error: the read goes on to the second server and succeeds with its value.
        first.set_error(CALL, "stub contract error");
        let sessions = first.open_connections();
        assert_eq!(coin.my_balance().compat().await.unwrap().spendable, balance_of(200));
        assert_eq!((first.requests(CALL), second.requests(CALL)), (2, 1));
        // The session stays open, the server stays maintained and the token stays enabled.
        assert_eq!(first.open_connections(), sessions);
        assert_eq!(sessions, 1);
        assert_eq!(first.accepted(), 1);
        assert!(is_registered(&env).await);

        // Every server answers an error: the read fails with the failure of R38.6.4i, and no earlier value is served.
        second.set_error(CALL, "second stub error");
        let error = coin.my_balance().compat().await.unwrap_err().to_string();
        let (first_addr, second_addr) = (first.addr(), second.addr());
        for expected in [
            "stub contract error",
            "second stub error",
            first_addr.as_str(),
            second_addr.as_str(),
        ] {
            assert!(error.contains(expected), "{error}");
        }
        assert!(is_registered(&env).await);
        // Each server is asked once per read: an error answer is not asked again within the request.
        assert_eq!((first.requests(CALL), second.requests(CALL)), (3, 2));
        let error = coin.my_balance().compat().await.unwrap_err().to_string();
        assert!(error.contains("stub contract error"), "{error}");
        assert_eq!((first.requests(CALL), second.requests(CALL)), (4, 3));
        assert_eq!((first.open_connections(), second.open_connections()), (1, 1));

        // After the recovery the next read asks again and succeeds with the new value.
        first.clear_error(CALL);
        second.clear_error(CALL);
        serve_balance(&first, 300);
        assert_eq!(coin.my_balance().compat().await.unwrap().spendable, balance_of(300));
        assert_eq!((first.requests(CALL), second.requests(CALL)), (5, 3));
    });
}

// ---- Transactions of the collector tests ----

fn my_script(coin: &Qrc20Coin) -> ScriptBytes {
    let my_address = coin.utxo.derivation_method.iguana_or_err().unwrap();
    ScriptBuilder::build_p2pkh(&my_address.hash).to_bytes()
}

/// A funding transaction with one output per entry of `values`, paying the wallet; `seed` makes its hash unique.
fn funding_tx(coin: &Qrc20Coin, seed: u32, values: &[u64]) -> UtxoTx {
    let mut tx = UtxoTx::default();
    tx.lock_time = seed;
    for value in values {
        tx.outputs.push(TransactionOutput {
            value: *value,
            script_pubkey: my_script(coin),
        });
    }
    tx
}

/// A transaction that spends the listed outputs and has one contract-call output (a `transfer` of the token, so that
/// the output index of the receipt is 0) and one change output. Its miner fee, gas included, is 5_000_000 satoshi.
fn contract_tx(coin: &Qrc20Coin, seed: u32, spends: &[(&UtxoTx, u32)]) -> UtxoTx {
    let mut tx = UtxoTx::default();
    tx.lock_time = seed;
    let mut input_value = 0;
    for (prev, index) in spends {
        input_value += prev.outputs[*index as usize].value;
        tx.inputs.push(TransactionInput {
            previous_output: OutPoint {
                hash: prev.hash(),
                index: *index,
            },
            script_sig: Default::default(),
            sequence: u32::MAX,
            script_witness: vec![],
        });
    }
    let contract_call = coin
        .transfer_output(H160::default(), U256::from(1u64), 100_000, 40)
        .unwrap();
    tx.outputs.push(TransactionOutput::from(contract_call));
    tx.outputs.push(TransactionOutput {
        value: input_value - 5_000_000,
        script_pubkey: my_script(coin),
    });
    tx
}

fn txid_of(tx: &UtxoTx) -> String {
    json::to_value(H256Json::from(tx.hash().reversed()))
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned()
}

fn verbose_answer(tx: &UtxoTx, height: u64, time: u32) -> Json {
    json!({
        "hex": hex::encode(serialize(tx).take()),
        "txid": txid_of(tx),
        "version": 1,
        "locktime": tx.lock_time,
        "vin": [],
        "vout": [],
        "height": height,
        "time": time,
        "blocktime": time,
        "confirmations": 100,
    })
}

/// One `Transfer` event log of the token between the wallet and a stranger.
fn transfer_log(coin: &Qrc20Coin, received: bool, units: u64) -> Json {
    let me = coin.my_addr_as_contract_addr().unwrap();
    let stranger = H160::from([0x11; 20]);
    let (from, to) = if received { (stranger, me) } else { (me, stranger) };
    json!({
        "address": TOKEN_CONTRACT,
        "topics": [QRC20_TRANSFER_TOPIC, address_to_log_topic(&from), address_to_log_topic(&to)],
        "data": format!("{units:064x}"),
    })
}

fn receipt_answer(tx: &UtxoTx, block: u64, logs: Vec<Json>) -> Json {
    json!([{
        "blockHash": "11".repeat(32),
        "blockNumber": block,
        "transactionHash": txid_of(tx),
        "transactionIndex": 1,
        "outputIndex": 0,
        "from": "22".repeat(20),
        "to": TOKEN_CONTRACT,
        "cumulativeGasUsed": 50_000,
        "gasUsed": 50_000,
        "contractAddress": TOKEN_CONTRACT,
        "log": logs,
        "excepted": "None",
        "exceptedMessage": "",
    }])
}

/// What the stub serves about one transaction of the history: its receipt and its verbose transaction, and the verbose
/// transactions of the transactions it spends from.
struct ServedTx {
    tx: UtxoTx,
    prevs: Vec<UtxoTx>,
    block: u64,
    time: u32,
    logs: Vec<Json>,
}

fn serve_tx(server: &StubServer, served: &ServedTx) {
    let txid = txid_of(&served.tx);
    server.set_params_result(
        GET_RECEIPT,
        json!([txid]),
        receipt_answer(&served.tx, served.block, served.logs.clone()),
    );
    server.set_params_result(
        GET_TX,
        json!([txid, true]),
        verbose_answer(&served.tx, served.block, served.time),
    );
    for prev in &served.prevs {
        server.set_params_result(
            GET_TX,
            json!([txid_of(prev), true]),
            verbose_answer(prev, 500, 1_600_000_000),
        );
    }
}

fn history_item(served: &ServedTx, log_index: u64) -> Json {
    json!({"tx_hash": txid_of(&served.tx), "height": served.block, "log_index": log_index})
}

/// Transaction A: one received transfer, spends two outputs of one funding transaction. Transaction B: two transfers
/// (one received, one sent) in one receipt, spends one output of another funding transaction.
fn two_served_txs(coin: &Qrc20Coin) -> (ServedTx, ServedTx) {
    let prev_a = funding_tx(coin, 1, &[4_000_000, 3_000_000]);
    let tx_a = contract_tx(coin, 11, &[(&prev_a, 0), (&prev_a, 1)]);
    let prev_b = funding_tx(coin, 2, &[9_000_000]);
    let tx_b = contract_tx(coin, 12, &[(&prev_b, 0)]);
    let a = ServedTx {
        tx: tx_a,
        prevs: vec![prev_a],
        block: 700,
        time: 1_700_000_001,
        logs: vec![transfer_log(coin, true, 500)],
    };
    let b = ServedTx {
        tx: tx_b,
        prevs: vec![prev_b],
        block: 701,
        time: 1_700_000_002,
        logs: vec![transfer_log(coin, true, 700), transfer_log(coin, false, 200)],
    };
    (a, b)
}

/// `(tx hash hex, output index, log index)` of every stored row, sorted.
fn row_ids(rows: &[crate::TransactionDetails]) -> Vec<(String, u64, u64)> {
    let mut ids: Vec<_> = rows
        .iter()
        .map(|row| {
            let id = TxInternalId::from_bytes(&row.internal_id).unwrap();
            (row.tx_hash.clone(), id.output_index, id.log_index)
        })
        .collect();
    ids.sort();
    ids
}

/// The ordinary requests of the four QRC20 history methods, in the order the stub answered them, as `(method, params)`.
fn history_requests(server: &StubServer) -> Vec<(String, Json)> {
    server
        .request_log()
        .into_iter()
        .filter(|(method, _)| matches!(method.as_str(), CALL | GET_HISTORY | GET_RECEIPT | GET_TX))
        .collect()
}

// ---- T38.6.4Q.6: history failures ----

#[test]
fn t38_6_4q_6_history_retry_delay_doubles_from_ten_seconds_to_a_cap_of_five_minutes() {
    // This tree backs off (§38.6.5 item 8); the reference repeats after a fixed 10 s (R38.6.4Q.6 item 4).
    let mut delay = HISTORY_RETRY_INITIAL_DELAY_SECS;
    let mut seen = vec![delay];
    for _ in 0..7 {
        delay = next_history_retry_delay(delay);
        seen.push(delay);
    }
    assert_eq!(seen, [10, 20, 40, 80, 160, 300, 300, 300]);
}

#[test]
fn t38_6_4q_6_history_request_error_is_a_retry_and_only_the_exact_history_too_large_object_ends_it() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        let coin = init_token(&env, &[&server], false).await.unwrap();

        // An error answer, a transport failure of the request, or an answer that cannot be read: a retry.
        server.set_error(GET_HISTORY, "stub history error");
        let outcome = coin.request_tx_history(env.ctx.metrics.clone()).await;
        assert!(matches!(outcome, RequestTxHistoryResult::Retry { .. }));

        server.clear_error(GET_HISTORY);
        server.set_result(GET_HISTORY, json!("not a list"));
        let outcome = coin.request_tx_history(env.ctx.metrics.clone()).await;
        assert!(matches!(outcome, RequestTxHistoryResult::Retry { .. }));

        // The same message with another code is still a retry: the whole error object is compared.
        server.clear_error(GET_HISTORY);
        server.set_error_object(GET_HISTORY, json!({"code": -1, "message": "history too large"}));
        let outcome = coin.request_tx_history(env.ctx.metrics.clone()).await;
        assert!(matches!(outcome, RequestTxHistoryResult::Retry { .. }));

        // Exactly `{"code": 1, "message": "history too large"}` ends the collector (and so does the same message
        // with the code 10001, see `t38_6_4q_6_history_too_large_with_the_code_10001_ends_the_history_request`).
        server.set_error_object(GET_HISTORY, json!({"code": 1, "message": "history too large"}));
        let outcome = coin.request_tx_history(env.ctx.metrics.clone()).await;
        assert!(matches!(outcome, RequestTxHistoryResult::HistoryTooLarge));

        // The answer is a list: the distinct pairs of hash and height (a repeated pair once).
        server.clear_error(GET_HISTORY);
        server.set_result(
            GET_HISTORY,
            json!([
                {"tx_hash": "aa".repeat(32), "height": 5, "log_index": 0},
                {"tx_hash": "aa".repeat(32), "height": 5, "log_index": 1},
                {"tx_hash": "bb".repeat(32), "height": 6, "log_index": 0},
            ]),
        );
        let RequestTxHistoryResult::Ok(ids, _) = coin.request_tx_history(env.ctx.metrics.clone()).await else {
            panic!("a list is a history")
        };
        assert_eq!(ids.len(), 2);
        assert_eq!(ids.iter().map(|(_, height)| *height).collect::<Vec<_>>(), [5, 6]);
        // The history request is the contract-event one: the wallet's hash, the token contract, the `Transfer` topic.
        let wallet = coin.my_addr_as_contract_addr().unwrap();
        assert_eq!(
            server.request_params(GET_HISTORY).last().unwrap(),
            &json!([
                json::to_value(contract_addr_into_rpc_format(&wallet)).unwrap(),
                TOKEN_CONTRACT,
                QRC20_TRANSFER_TOPIC
            ])
        );
    });
}

/// A pass whose history request failed is repeated after the backoff, and the state is not an error while fewer than
/// three passes in a row failed. Each failed pass asks the one listed server once.
#[test]
fn t38_6_4q_6_history_request_error_is_asked_again_after_the_backoff_and_the_state_is_not_an_error() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        server.set_error(GET_HISTORY, "stub history error");
        let coin = init_token(&env, &[&server], false).await.unwrap();
        wait_maintained(&coin, 1).await;
        // The collector of the token runs (the real activation path starts it with `tx_history`; here by hand, on the
        // coin whose session is maintained, so that the asks are counted exactly).
        let collector = coin.clone();
        let ctx = env.ctx.clone();
        common::executor::spawn(async move { collector.history_loop(ctx).await });

        wait_until("the first history request", 10., || server.requests(GET_HISTORY) == 1).await;
        // The collector backs off 10 s (this tree's first retry delay); it does not ask again at once.
        Timer::sleep(4.).await;
        assert_eq!(server.requests(GET_HISTORY), 1);
        // The history state is not an error (the coin was built without `tx_history`, so its state is not `NotStarted`):
        // the failed request leaves it where it was.
        assert!(!matches!(coin.history_sync_status(), HistorySyncState::Error(_)));

        wait_until("the second history request", 12., || server.requests(GET_HISTORY) == 2).await;
        assert!(!matches!(coin.history_sync_status(), HistorySyncState::Error(_)));
        // Every pass began with its own balance read.
        assert_eq!(server.requests(CALL), 2);
    });
}

/// The classification the collector counts by (amendment after R38.6.4Q.6, "Counting"): a call on which every server
/// tried answered with an error answer is `EveryServerAnsweredAnError`; a call on which a server failed by transport is
/// `TransportFailure`; an answer, an unreadable answer and `history too large` are `Other`.
#[test]
fn t38_6_4q_6_the_history_request_is_classified_by_what_the_servers_did() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        let coin = init_token(&env, &[&server], false).await.unwrap();
        let metrics = || env.ctx.metrics.clone();

        server.set_error(GET_HISTORY, "stub history error");
        let (outcome, kind) = coin.request_tx_history_counted(metrics()).await;
        assert!(matches!(outcome, RequestTxHistoryResult::Retry { .. }));
        assert_eq!(kind, HistoryPassKind::EveryServerAnsweredAnError);

        server.clear_error(GET_HISTORY);
        server.set_result(GET_HISTORY, json!("not a list"));
        let (outcome, kind) = coin.request_tx_history_counted(metrics()).await;
        assert!(matches!(outcome, RequestTxHistoryResult::Retry { .. }));
        assert_eq!(kind, HistoryPassKind::Other, "an unreadable answer is an answer");

        server.set_error_object(GET_HISTORY, json!({"code": 1, "message": "history too large"}));
        let (outcome, kind) = coin.request_tx_history_counted(metrics()).await;
        assert!(matches!(outcome, RequestTxHistoryResult::HistoryTooLarge));
        assert_eq!(kind, HistoryPassKind::Other);

        server.clear_error(GET_HISTORY);
        server.set_result(GET_HISTORY, json!([]));
        let (outcome, kind) = coin.request_tx_history_counted(metrics()).await;
        assert!(matches!(outcome, RequestTxHistoryResult::Ok(..)));
        assert_eq!(kind, HistoryPassKind::Other);

        // The only server is down: a transport failure, which neither counts nor resets.
        server
            .set_behavior(crate::utxo::rpc_clients::electrum_stub_server::StubBehavior::Down)
            .await;
        let (outcome, kind) = coin.request_tx_history_counted(metrics()).await;
        assert!(matches!(outcome, RequestTxHistoryResult::Retry { .. }));
        assert_eq!(kind, HistoryPassKind::TransportFailure);
    });
}

/// A mix of one server that answers with an error and one that is down is a transport failure too: the pass neither
/// counts nor resets. The erroring server is asked once, not again in the retry.
#[test]
fn t38_6_4q_6_one_erroring_and_one_down_server_neither_count_nor_reset() {
    block_on(async {
        let env = token_env(Some(8));
        let erring = token_stub(1).await;
        let down = token_stub(1).await;
        let coin = init_token(&env, &[&erring, &down], false).await.unwrap();
        wait_maintained(&coin, 2).await;
        erring.set_error(GET_HISTORY, "stub history error");
        down.set_behavior(crate::utxo::rpc_clients::electrum_stub_server::StubBehavior::Down)
            .await;

        let (outcome, kind) = coin.request_tx_history_counted(env.ctx.metrics.clone()).await;
        assert!(matches!(outcome, RequestTxHistoryResult::Retry { .. }));
        assert_eq!(kind, HistoryPassKind::TransportFailure);
        assert_eq!(erring.requests(GET_HISTORY), 1);
    });
}

/// The counter: three passes in a row whose every server answered with an error end the collector; a pass that gets
/// any other outcome resets the count; a pass with a transport failure neither counts nor resets it.
#[test]
fn t38_6_4q_6_three_all_error_passes_in_a_row_end_the_collector_a_transport_pass_changes_nothing() {
    use HistoryPassKind::*;
    let mut passes = AllErrorPasses::default();
    assert!(!passes.pass(EveryServerAnsweredAnError));
    assert!(!passes.pass(EveryServerAnsweredAnError));
    assert!(!passes.pass(Other), "an answer resets the count");
    assert!(!passes.pass(EveryServerAnsweredAnError));
    assert!(!passes.pass(EveryServerAnsweredAnError));
    assert!(!passes.pass(TransportFailure), "a transport pass does not count");
    assert!(!passes.pass(TransportFailure), "and does not reset");
    assert!(
        passes.pass(EveryServerAnsweredAnError),
        "the third counted pass in a row ends the collector"
    );
    // An offline node: transport failures alone never end it.
    let mut offline = AllErrorPasses::default();
    for _ in 0..100 {
        assert!(!offline.pass(TransportFailure));
    }
    assert_eq!(ALL_ERROR_PASSES_LIMIT, 3);
}

/// With the server down (transport failures only) the collector goes on: it is still running after the time in which
/// three error-answer passes would have ended it, and the history state is not an error.
#[test]
fn t38_6_4q_6_passes_with_the_server_down_do_not_end_the_collector() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        let coin = init_token(&env, &[&server], false).await.unwrap();
        wait_maintained(&coin, 1).await;
        server
            .set_behavior(crate::utxo::rpc_clients::electrum_stub_server::StubBehavior::Down)
            .await;
        let ended = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let collector = coin.clone();
            let ctx = env.ctx.clone();
            let ended = ended.clone();
            common::executor::spawn(async move {
                collector.history_loop(ctx).await;
                ended.store(true, AtomicOrdering::SeqCst);
            });
        }
        // The balance read fails too while the server is down, so these are passes that fail before the history
        // request; what is observed is that nothing ends the collector or sets an error.
        Timer::sleep(25.).await;
        assert!(!ended.load(AtomicOrdering::SeqCst));
        assert!(!matches!(coin.history_sync_status(), HistorySyncState::Error(_)));
    });
}

/// CRD ch.38 amendment of 2026-11-17 after R38.6.4Q.6: three passes in a row whose history request failed on every
/// server tried end the collector. The token's history state is an error that names the cause, `history too large`
/// keeps its own code, no further history request follows, and activating the token again starts a fresh collector.
#[test]
fn t38_6_4q_6_three_all_error_passes_end_the_collector_with_the_named_sync_status_error_and_a_new_activation_starts_again(
) {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(42).await;
        server.set_error(GET_HISTORY, "stub history error");
        let coin = init_token(&env, &[&server], false).await.unwrap();
        wait_maintained(&coin, 1).await;
        let ended = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let collector = coin.clone();
            let ctx = env.ctx.clone();
            let ended = ended.clone();
            common::executor::spawn(async move {
                collector.history_loop(ctx).await;
                ended.store(true, AtomicOrdering::SeqCst);
            });
        }

        // Pass one, a 10 s backoff, pass two, a 20 s backoff, pass three.
        wait_until("the collector to end", 45., || ended.load(AtomicOrdering::SeqCst)).await;
        let HistorySyncState::Error(error) = coin.history_sync_status() else {
            panic!("the history state is an error")
        };
        // Its own message (the cause), not the one of `history too large` and not its code.
        assert_eq!(error["code"], json!(HISTORY_NO_SERVER_ANSWERS_ERR_CODE));
        assert_ne!(error["code"], json!(HISTORY_TOO_LARGE_ERR_CODE));
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("No listed Electrum server answers"), "{message}");
        assert!(!message.contains("history too large"), "{message}");
        // Three passes, one ask each; no further history request, and no further pass.
        assert_eq!(server.requests(GET_HISTORY), 3);
        assert_eq!(server.requests(CALL), 3);
        Timer::sleep(2.).await;
        assert_eq!((server.requests(GET_HISTORY), server.requests(CALL)), (3, 3));

        // The balance still answers, and activating the token again starts a fresh collector.
        assert_eq!(coin.my_balance().compat().await.unwrap().spendable, balance_of(42));
        server.clear_error(GET_HISTORY);
        server.set_result(GET_HISTORY, json!([]));
        disable_coin(&env.ctx, TICKER).await.unwrap();
        let again = init_token(&env, &[&server], true).await.unwrap();
        wait_until("the new collector's history", 10., || {
            matches!(again.history_sync_status(), HistorySyncState::Finished)
        })
        .await;
    });
}

/// A pass that gets a history answer resets the count: two failed passes, a pass that gets an answer, then a failed
/// pass do not end the collector (without the reset the failed pass after the answer would be the third in a row).
#[test]
fn t38_6_4q_6_a_pass_that_gets_a_history_answer_resets_the_count_of_all_error_passes() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1_200).await;
        let coin = init_token(&env, &[&server], false).await.unwrap();
        let (a, b) = two_served_txs(&coin);
        serve_tx(&server, &a);
        serve_tx(&server, &b);
        // Pass three lists A and B, and A's details fail, so that pass four follows pass three after the retry delay.
        server.set_params_error(
            GET_RECEIPT,
            json!([txid_of(&a.tx)]),
            json!({"code": 3, "message": "no receipt"}),
        );
        wait_maintained(&coin, 1).await;
        server.set_error(GET_HISTORY, "stub history error");
        let ended = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let collector = coin.clone();
            let ctx = env.ctx.clone();
            let ended = ended.clone();
            common::executor::spawn(async move {
                collector.history_loop(ctx).await;
                ended.store(true, AtomicOrdering::SeqCst);
            });
        }

        // Passes one and two fail (one ask each); the third pass, after the 20 s backoff, gets an answer.
        wait_until("two failed passes", 20., || server.requests(GET_HISTORY) == 2).await;
        // The stub has answered the last ask with its error by now; the next pass is 20 s away.
        Timer::sleep(0.5).await;
        server.clear_error(GET_HISTORY);
        server.set_result(
            GET_HISTORY,
            json!([history_item(&a, 0), history_item(&b, 0), history_item(&b, 1)]),
        );
        wait_until("the pass that gets the answer", 30., || {
            server.requests(GET_HISTORY) == 3
        })
        .await;
        // Back to an error; pass four follows after the retry delay of the incomplete pass.
        Timer::sleep(0.5).await;
        server.set_error(GET_HISTORY, "stub history error");
        wait_until("the failed pass after the answer", 20., || {
            server.requests(GET_HISTORY) == 4
        })
        .await;
        Timer::sleep(1.).await;
        // Not the third failed pass in a row: the collector goes on and the state is not an error.
        assert!(!ended.load(AtomicOrdering::SeqCst));
        assert!(!matches!(coin.history_sync_status(), HistorySyncState::Error(_)));
    });
}

#[test]
fn t38_6_4q_6_history_too_large_ends_the_collector_with_error_minus_one_and_the_balance_still_answers() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(42).await;
        server.set_error_object(GET_HISTORY, json!({"code": 1, "message": "history too large"}));
        let coin = init_token(&env, &[&server], true).await.unwrap();

        wait_until("the history error state", 10., || {
            matches!(coin.history_sync_status(), HistorySyncState::Error(_))
        })
        .await;
        let HistorySyncState::Error(error) = coin.history_sync_status() else {
            unreachable!()
        };
        assert_eq!(error["code"], json!(-1));

        // The first pass would repeat its request after 10 s (the retry delay); it never does: the collector has
        // ended for the instance's life.
        Timer::sleep(12.).await;
        assert_eq!(server.requests(GET_HISTORY), 1);
        assert_eq!(server.requests(CALL), 1);
        assert!(matches!(coin.history_sync_status(), HistorySyncState::Error(_)));

        // The balance still answers.
        assert_eq!(coin.my_balance().compat().await.unwrap().spendable, balance_of(42));
    });
}

/// The error object of ElectrumX 2.0.x, `{"code": 10001, "message": "history too large"}`, ends the history request
/// like the one with the code 1, and is not a pass that counts towards the end of the collector by error answers.
/// Another message with the code 10001 is a retry.
#[test]
fn t38_6_4q_6_history_too_large_with_the_code_10001_ends_the_history_request() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        let coin = init_token(&env, &[&server], false).await.unwrap();
        let metrics = || env.ctx.metrics.clone();

        server.set_error_object(GET_HISTORY, json!({"code": 10001, "message": "another message"}));
        let (outcome, kind) = coin.request_tx_history_counted(metrics()).await;
        assert!(matches!(outcome, RequestTxHistoryResult::Retry { .. }));
        assert_eq!(kind, HistoryPassKind::EveryServerAnsweredAnError);

        server.set_error_object(GET_HISTORY, json!({"code": 10001, "message": "history too large"}));
        let (outcome, kind) = coin.request_tx_history_counted(metrics()).await;
        assert!(matches!(outcome, RequestTxHistoryResult::HistoryTooLarge));
        assert_eq!(kind, HistoryPassKind::Other);
    });
}

/// The collector ends at `{"code": 10001, "message": "history too large"}` as it does at the code 1: the history
/// state is the error with this project's own code -1 and text, which only the end of the collector at
/// `history too large` sets, after one history request. (That no request follows for the instance's life is waited
/// for in the test of the code 1; the path after the outcome is the same.)
#[test]
fn t38_6_4q_6_history_too_large_with_the_code_10001_ends_the_collector_with_error_minus_one() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(42).await;
        server.set_error_object(GET_HISTORY, json!({"code": 10001, "message": "history too large"}));
        let coin = init_token(&env, &[&server], true).await.unwrap();

        wait_until("the history error state", 10., || {
            matches!(coin.history_sync_status(), HistorySyncState::Error(_))
        })
        .await;
        let HistorySyncState::Error(error) = coin.history_sync_status() else {
            unreachable!()
        };
        assert_eq!(error["code"], json!(HISTORY_TOO_LARGE_ERR_CODE));
        assert_eq!(
            error["message"],
            json!("Got `history too large` error from Electrum server. History is not available")
        );
        assert_eq!(server.requests(GET_HISTORY), 1);
    });
}

#[test]
fn t38_6_4q_6_failed_receipt_of_one_listed_transaction_leaves_it_out_and_stores_the_other() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        let coin = init_token(&env, &[&server], false).await.unwrap();
        wait_maintained(&coin, 1).await;
        let (a, b) = two_served_txs(&coin);
        serve_tx(&server, &a);
        serve_tx(&server, &b);
        // The receipt request of A answers an error object; B's receipt is fine.
        server.set_params_error(
            GET_RECEIPT,
            json!([txid_of(&a.tx)]),
            json!({"code": 3, "message": "no receipt"}),
        );

        let tx_ids = vec![
            (json::from_value::<H256Json>(json!(txid_of(&a.tx))).unwrap(), a.block),
            (json::from_value::<H256Json>(json!(txid_of(&b.tx))).unwrap(), b.block),
        ];
        let mut history_map = HistoryMapByHash::new();
        let updated = coin.process_tx_ids(&env.ctx, &mut history_map, tx_ids).await;

        // The pass goes on: B's two rows are stored, A is absent, and the state is finished (not an error).
        assert!(updated);
        let stored: Vec<_> = history_map.values().flat_map(|rows| rows.values().cloned()).collect();
        assert_eq!(row_ids(&stored), [(txid_of(&b.tx), 0, 0), (txid_of(&b.tx), 0, 1),]);
        assert!(matches!(coin.history_sync_status(), HistorySyncState::Finished));
        // A's receipt is asked once (the error answer moves the request on, and the one server is not asked again,
        // D38.6.4Q.2 status note), B's once.
        assert_eq!(server.requests(GET_RECEIPT), 2);
        // A's verbose transaction was never asked: the receipt comes first and its failure leaves the transaction out.
        assert!(!server.request_params(GET_TX).contains(&json!([txid_of(&a.tx), true])));

        // The balance and the stored rows alone do not ask for the history again (R38.6.4Q.6 item 1): the same balance
        // and no row without timestamp or height: no update. The collector asks again for another reason, the
        // incomplete pass (`must_ask`, the status note after the code-quality finding of R38.6.4Q.6), tested in
        // `t38_6_4q_6_a_pass_that_left_a_transaction_out_asks_for_the_history_again_after_the_retry_delay`.
        let balance = CoinBalance {
            spendable: balance_of(1),
            unspendable: BigDecimal::from(0),
        };
        assert!(!coin.check_if_history_update_is_needed(
            &history_map,
            &Some(balance.clone()),
            &balance,
            &AbsenceMarks::default(),
            false
        ));
        // A changed balance asks for the history again, and so does the first pass.
        let other = CoinBalance {
            spendable: balance_of(2),
            unspendable: BigDecimal::from(0),
        };
        assert!(coin.check_if_history_update_is_needed(
            &history_map,
            &Some(balance.clone()),
            &other,
            &AbsenceMarks::default(),
            false
        ));
        assert!(coin.check_if_history_update_is_needed(&history_map, &None, &balance, &AbsenceMarks::default(), false));
        // An incomplete pass asks for it whatever the balance.
        assert!(coin.check_if_history_update_is_needed(
            &history_map,
            &Some(balance.clone()),
            &balance,
            &AbsenceMarks::default(),
            true
        ));
    });
}

/// Status note after the code-quality finding of R38.6.4Q.6: a pass that left a listed transaction out, because a
/// detail request failed, is incomplete, and the next pass asks for the history again after the retry delay, whatever
/// the balance. Once the details succeed the collector goes back to balance-only passes. (Before the decision the
/// transaction stayed out until the balance changed.)
#[test]
fn t38_6_4q_6_a_pass_that_left_a_transaction_out_asks_for_the_history_again_after_the_retry_delay() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1_200).await;
        let coin = init_token(&env, &[&server], false).await.unwrap();
        wait_maintained(&coin, 1).await;
        let (a, b) = two_served_txs(&coin);
        serve_tx(&server, &a);
        serve_tx(&server, &b);
        server.set_result(
            GET_HISTORY,
            json!([history_item(&a, 0), history_item(&b, 0), history_item(&b, 1)]),
        );
        // A's receipt fails (an error object); B's is fine.
        server.set_params_error(
            GET_RECEIPT,
            json!([txid_of(&a.tx)]),
            json!({"code": 3, "message": "no receipt"}),
        );
        let collector = coin.clone();
        let ctx = env.ctx.clone();
        common::executor::spawn(async move { collector.history_loop(ctx).await });

        // Pass one: the balance, the history, A's receipt (an error answer) and B's.
        wait_until("pass one", 10., || server.requests(GET_RECEIPT) == 2).await;
        let pass_one_done = std::time::Instant::now();
        assert_eq!(server.requests(GET_HISTORY), 1);
        // The balance is unchanged all along. A's details succeed from now on.
        serve_tx(&server, &a);

        // The next pass comes after the retry delay (10 s) and asks for the history again: its balance read, its
        // history request, A's receipt (now succeeding), and not B's (stored).
        wait_until("pass two", 15., || server.requests(GET_HISTORY) == 2).await;
        assert!(
            pass_one_done.elapsed().as_secs_f64() >= 8.0,
            "{:?}",
            pass_one_done.elapsed()
        );
        wait_until("pass three's balance read", 10., || server.requests(CALL) == 3).await;
        assert_eq!(server.requests(GET_RECEIPT), 3);

        // Pass three is balance-only: nothing is left out and the balance is unchanged, so it waits.
        Timer::sleep(1.).await;
        assert_eq!((server.requests(GET_HISTORY), server.requests(CALL)), (2, 3));
        let rows = coin.load_history_from_file(&env.ctx).compat().await.unwrap();
        assert_eq!(row_ids(&rows), [
            (txid_of(&a.tx), 0, 0),
            (txid_of(&b.tx), 0, 0),
            (txid_of(&b.tx), 0, 1),
        ]);
    });
}

// ---- T38.6.4Q.5: a collector pass ----

#[test]
fn t38_6_4q_5_collector_pass_asks_receipt_then_transaction_per_transaction_and_the_next_pass_asks_the_balance_only() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1_200).await;
        let coin = init_token(&env, &[&server], false).await.unwrap();
        let (a, b) = two_served_txs(&coin);
        serve_tx(&server, &a);
        serve_tx(&server, &b);
        // B appears twice in the answer (two events of one transaction): the distinct pairs are taken.
        server.set_result(
            GET_HISTORY,
            json!([history_item(&a, 0), history_item(&b, 0), history_item(&b, 1),]),
        );
        // The collector is started by hand, on the coin that is already registered and answered nothing yet.
        let collector = coin.clone();
        let ctx = env.ctx.clone();
        common::executor::spawn(async move { collector.history_loop(ctx).await });

        // The first pass, then the next one: its balance read is the second `blockchain.contract.call`.
        wait_until("the second pass to start", 10., || server.requests(CALL) == 2).await;
        Timer::sleep(1.).await;

        let wallet = coin.my_addr_as_contract_addr().unwrap();
        let balance_call = json!([TOKEN_CONTRACT, balance_of_call_data(&coin), ""]);
        let history_call = json!([
            json::to_value(contract_addr_into_rpc_format(&wallet)).unwrap(),
            TOKEN_CONTRACT,
            QRC20_TRANSFER_TOPIC
        ]);
        let tx = |served: &ServedTx| json!([txid_of(&served.tx), true]);
        let prev = |served: &ServedTx| json!([txid_of(&served.prevs[0]), true]);
        // The pass: the balance, the history, then per transaction its receipt, its verbose transaction and each
        // spent-from transaction once (A spends two outputs of one transaction), then the next pass's balance read.
        assert_eq!(history_requests(&server), [
            (CALL.to_owned(), balance_call.clone()),
            (GET_HISTORY.to_owned(), history_call),
            (GET_RECEIPT.to_owned(), json!([txid_of(&a.tx)])),
            (GET_TX.to_owned(), tx(&a)),
            (GET_TX.to_owned(), prev(&a)),
            (GET_RECEIPT.to_owned(), json!([txid_of(&b.tx)])),
            (GET_TX.to_owned(), tx(&b)),
            (GET_TX.to_owned(), prev(&b)),
            (CALL.to_owned(), balance_call),
        ]);
        // The receipt request is the misspelled method name; the correctly spelled one is never sent.
        assert_eq!(server.requests(GET_RECEIPT), 2);
        assert_eq!(server.requests("blockchain.transaction.get_receipt"), 0);

        // The rows stored: A one row, B two rows.
        let rows = coin.load_history_from_file(&env.ctx).compat().await.unwrap();
        assert_eq!(row_ids(&rows), [
            (txid_of(&a.tx), 0, 0),
            (txid_of(&b.tx), 0, 0),
            (txid_of(&b.tx), 0, 1),
        ]);
        let row = |tx_hash: &str, log_index: u64| {
            rows.iter()
                .find(|row| {
                    row.tx_hash == tx_hash && TxInternalId::from_bytes(&row.internal_id).unwrap().log_index == log_index
                })
                .unwrap()
        };
        assert_eq!(row(&txid_of(&a.tx), 0).my_balance_change, balance_of(500));
        assert_eq!(row(&txid_of(&b.tx), 0).my_balance_change, balance_of(700));
        assert_eq!(row(&txid_of(&b.tx), 1).my_balance_change, -balance_of(200));
        // The block height is the receipt's, the timestamp the verbose transaction's.
        assert_eq!(
            (row(&txid_of(&a.tx), 0).block_height, row(&txid_of(&a.tx), 0).timestamp),
            (700, 1_700_000_001)
        );
        assert_eq!(
            (row(&txid_of(&b.tx), 1).block_height, row(&txid_of(&b.tx), 1).timestamp),
            (701, 1_700_000_002)
        );
        assert!(matches!(coin.history_sync_status(), HistorySyncState::Finished));
    });
}

// ---- Part 2 (rows T38.6.4Q.1 and T38.6.4Q.7 to T38.6.4Q.11): the family together ----
//
// QTUM, two tokens and a plain UTXO coin over stubs of their own. The wallet key is one, so every instance spends from
// the same address. `electrum_server_order` stays `listed` and `electrum_spread_reads` `false` (as for the rows above);
// no row of this part needs the defaults.

const QTUM_TICKER: &str = "QTUM";
const TOKEN_B_TICKER: &str = "QRC20B";
const TOKEN_C_TICKER: &str = "QRC20C";
const TOKEN_B_CONTRACT: &str = "fe59cbc1704e89a698571413a81f0de9d8f00c69";
const DOC_TICKER: &str = "DOC";
const LIST_UNSPENT: &str = "blockchain.scripthash.listunspent";
const BROADCAST: &str = "blockchain.transaction.broadcast";
const EVENT_SUBSCRIBE: &str = "blockchain.contract.event.subscribe";
const SERVER_VERSION: &str = "server.version";
const SERVER_PING: &str = "server.ping";
const SCRIPTHASH_SUBSCRIBE: &str = "blockchain.scripthash.subscribe";
/// The answer of every accepted broadcast: a transaction id (the client does not compare it with the transaction).
const ACCEPTED_TXID: &str = "0000000000000000000000000000000000000000000000000000000000000001";

/// The tests of this part take the process-wide build lock (`UTXO_LOCK`) or measure what it does; they run one after
/// another so that no other test of this part lengthens the wait of the one that measures.
static LOCK_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn family_env() -> TokenEnv { family_env_with_decimals(Some(8)) }

/// The family of [`family_env`], with the tokens' `decimals` as given (`None`: the build asks the contract for them).
/// Token C differs from the others by its coin entry's `avg_blocktime` alone: a different block interval.
fn family_env_with_decimals(decimals: Option<u8>) -> TokenEnv {
    let root = std::env::temp_dir().join(format!(
        "kdf-qrc20-stub-{}-{}",
        std::process::id(),
        ENV_COUNTER.fetch_add(1, AtomicOrdering::SeqCst)
    ));
    let mut token_a = token_conf(decimals);
    token_a["txfee"] = json!(1000);
    let mut token_b = token_a.clone();
    token_b["coin"] = json!(TOKEN_B_TICKER);
    token_b["protocol"]["protocol_data"]["contract_address"] = json!(format!("0x{TOKEN_B_CONTRACT}"));
    let mut token_c = token_b.clone();
    token_c["coin"] = json!(TOKEN_C_TICKER);
    token_c["avg_blocktime"] = json!(60);
    let qtum = json!({
        "coin": QTUM_TICKER,
        "required_confirmations": 0,
        "pubtype": 120,
        "p2shtype": 110,
        "wiftype": 128,
        "segwit": true,
        "mm2": 1,
        "mature_confirmations": 2000,
        "dust": 72800,
        "txfee": 1000,
        "protocol": {"type": "QTUM"},
    });
    let doc = json!({
        "coin": DOC_TICKER,
        "required_confirmations": 0,
        "pubtype": 120,
        "p2shtype": 110,
        "wiftype": 128,
        "mm2": 1,
        "dust": 1000,
        "txfee": 1000,
        "protocol": {"type": "UTXO"},
    });
    let ctx = MmCtxBuilder::new()
        .with_conf(json!({
            "coins": [qtum, token_a, token_b, token_c, doc],
            "dbdir": root.to_str().unwrap(),
            "electrum_server_order": "listed",
            "electrum_spread_reads": false,
            // These tests pin the requests of activation and history over one server; with the single-host switch on,
            // that server would be trusted and probed for the contract-event history (see qrc20_swap_evidence_tests).
            "swap_evidence_allow_single_host": false,
        }))
        .into_mm_arc();
    CryptoCtx::init_with_iguana_passphrase(ctx.clone(), "qrc20 electrum stub tests").unwrap();
    std::fs::create_dir_all(ctx.dbdir().join("TRANSACTIONS")).unwrap();
    std::fs::create_dir_all(ctx.dbdir().join("TX_CACHE")).unwrap();
    TokenEnv { ctx, root }
}

/// A stub that answers the tip and the balance of both tokens.
async fn family_stub() -> StubServer {
    let server = token_stub(1_000).await;
    // The tip is set, so that the stub counts the sessions that asked for headers.
    server.set_tip(777);
    server.set_params_prefix_result(CALL, json!([TOKEN_B_CONTRACT]), balance_answer(2_000));
    server.set_result(BROADCAST, json!(ACCEPTED_TXID));
    server
}

/// What the legacy `electrum` method asks `lp_coininit` for: the request of `ticker` over `servers`.
async fn init_coin(env: &TokenEnv, ticker: &str, servers: &[&StubServer], tx_history: bool) -> MmCoinEnum {
    let mut request = electrum_request(servers, tx_history);
    request["coin"] = json!(ticker);
    // The QTUM and the UTXO coin would check the maturity of what they spend (the tokens always do, whatever is asked).
    request["check_utxo_maturity"] = json!(false);
    lp_coininit(&env.ctx, ticker, &request)
        .await
        .unwrap_or_else(|e| panic!("activation of {ticker}: {e}"))
}

async fn init_qtum(env: &TokenEnv, servers: &[&StubServer]) -> QtumCoin {
    match init_coin(env, QTUM_TICKER, servers, false).await {
        MmCoinEnum::QtumCoin(coin) => coin,
        _ => panic!("a QTUM coins-file entry must build a QTUM coin"),
    }
}

async fn init_token_named(env: &TokenEnv, ticker: &str, servers: &[&StubServer], tx_history: bool) -> Qrc20Coin {
    match init_coin(env, ticker, servers, tx_history).await {
        MmCoinEnum::Qrc20Coin(coin) => coin,
        _ => panic!("a QRC20 coins-file entry must build a QRC20 coin"),
    }
}

async fn init_doc(env: &TokenEnv, servers: &[&StubServer]) -> crate::utxo::utxo_standard::UtxoStandardCoin {
    match init_coin(env, DOC_TICKER, servers, false).await {
        MmCoinEnum::UtxoCoin(coin) => coin,
        _ => panic!("a UTXO coins-file entry must build a UTXO coin"),
    }
}

fn script_of(utxo: &UtxoCoinFields) -> ScriptBytes {
    let my_address = utxo.derivation_method.iguana_or_err().unwrap();
    ScriptBuilder::build_p2pkh(&my_address.hash).to_bytes()
}

/// A funding transaction with one output per entry of `values` paying `script`; the stub lists the outputs as unspent of
/// whatever script hash is asked and serves the verbose transaction of the funding transaction.
fn fund(server: &StubServer, script: &ScriptBytes, seed: u32, values: &[u64]) -> UtxoTx {
    let mut tx = UtxoTx::default();
    tx.lock_time = seed;
    for value in values {
        tx.outputs.push(TransactionOutput {
            value: *value,
            script_pubkey: script.clone(),
        });
    }
    let listed: Vec<Json> = values
        .iter()
        .enumerate()
        .map(|(index, value)| json!({"tx_hash": txid_of(&tx), "tx_pos": index, "height": 500, "value": value}))
        .collect();
    server.set_result(LIST_UNSPENT, json!(listed));
    server.set_params_result(
        GET_TX,
        json!([txid_of(&tx), true]),
        verbose_answer(&tx, 500, 1_600_000_000),
    );
    tx
}

/// Every transaction the stub was asked to broadcast, in order.
fn broadcast_txs(server: &StubServer) -> Vec<UtxoTx> {
    server
        .request_params(BROADCAST)
        .iter()
        .map(|params| {
            let bytes = hex::decode(params[0].as_str().expect("the broadcast carries the hex")).unwrap();
            deserialize(bytes.as_slice()).unwrap()
        })
        .collect()
}

/// The inputs `(previous transaction id, output index)` of a transaction.
fn inputs_of(tx: &UtxoTx) -> Vec<(String, u32)> {
    tx.inputs
        .iter()
        .map(|input| {
            let hash = json::to_value(H256Json::from(input.previous_output.hash.reversed())).unwrap();
            (hash.as_str().unwrap().to_owned(), input.previous_output.index)
        })
        .collect()
}

fn outpoint(tx: &UtxoTx, index: u32) -> (String, u32) { (txid_of(tx), index) }

/// The Electrum client of the QTUM instance.
fn qtum_client_of(coin: &QtumCoin) -> ElectrumClient {
    let UtxoRpcClientEnum::Electrum(client) = AsRef::<UtxoCoinFields>::as_ref(coin).rpc_client.clone() else {
        panic!("an Electrum activation builds an Electrum client")
    };
    client
}

/// The tip height, asked over the client: a request an instance makes of its servers.
async fn height_over(client: &ElectrumClient) -> u64 {
    crate::utxo::rpc_clients::UtxoRpcClientOps::get_block_count(client)
        .compat()
        .await
        .unwrap()
}

fn same_client(first: &ElectrumClient, second: &ElectrumClient) -> bool { std::sync::Arc::ptr_eq(&first.0, &second.0) }

/// A reconnect of every session: the stub drops them, and the client opens a new one.
async fn reconnect_all(server: &StubServer) {
    let accepted = server.accepted();
    server.kill_connections();
    wait_until("the client to reconnect", 60., || {
        server.accepted() > accepted && server.open_connections() == 1
    })
    .await;
}

// ---- T38.6.4Q.1: sessions per family ----

/// D38.6.4Q.1 status note, items 1 and 2. Before the decision each instance had a client of its own: three sessions,
/// three `server.version` and three tips for QTUM and two tokens, and the disable of a token closed one of them. Now
/// instances whose client inputs are all equal share one client, one session, one ping loop.
#[test]
fn t38_6_4q_1_qtum_and_two_tokens_with_the_same_servers_share_one_client_one_session_and_one_ping_loop() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let token_a = init_token_named(&env, TICKER, &[&server], false).await;
        let token_b = init_token_named(&env, TOKEN_B_TICKER, &[&server], false).await;
        wait_until("the session", 10., || server.open_connections() == 1).await;
        // Let any further session show up.
        Timer::sleep(1.).await;

        // One session to the one server, with one `server.version` and one tip subscription. The activation check of
        // the chain time of QTUM asks the tip once more over it (CRD ch.37 R37.5.15); the tokens are not checked.
        assert_eq!(server.open_connections(), 1);
        assert_eq!(server.accepted(), 1);
        assert_eq!(server.requests(SERVER_VERSION), 1);
        assert_eq!(server.requests(TIP_METHOD), 2);
        assert_eq!(server.header_subscriptions(), 1);
        let client = qtum_client_of(&qtum);
        assert!(same_client(&client, &electrum_client_of(&token_a)));
        assert!(same_client(&client, &electrum_client_of(&token_b)));

        // A request from each instance is served, over that session.
        assert_eq!(height_over(&client).await, 777);
        assert_eq!(
            token_a.my_balance().compat().await.unwrap().spendable,
            balance_of(1_000)
        );
        assert_eq!(
            token_b.my_balance().compat().await.unwrap().spendable,
            balance_of(2_000)
        );
        assert_eq!(server.accepted(), 1);

        // One ping loop: a 30-s cadence over one session sends one ping by now; three loops would have sent three.
        Timer::sleep(31.).await;
        assert_eq!(server.requests(SERVER_PING), 1);

        // Disabling an instance closes no session while another instance is active; the last one closes it.
        drop((qtum, token_a, token_b, client));
        disable_coin(&env.ctx, TICKER).await.unwrap();
        disable_coin(&env.ctx, TOKEN_B_TICKER).await.unwrap();
        Timer::sleep(1.).await;
        assert_eq!((server.open_connections(), server.accepted()), (1, 1));
        let Some(MmCoinEnum::QtumCoin(qtum)) = lp_coinfind(&env.ctx, QTUM_TICKER).await.unwrap() else {
            panic!("QTUM is still enabled")
        };
        assert_eq!(height_over(&qtum_client_of(&qtum)).await, 777);
        drop(qtum);
        disable_coin(&env.ctx, QTUM_TICKER).await.unwrap();
        wait_until("every session to close", 10., || server.open_connections() == 0).await;
        assert_eq!(server.accepted(), 1);
    });
}

/// The lines about the shared client over the server at `addr`, in the order they were logged. The capture is
/// process-wide, so the server's own address (a port no other test has) picks the lines of the test.
fn shared_client_lines(addr: &str) -> Vec<String> {
    crate::eth::alloy_compat::transport::test_support::captured_log_lines()
        .into_iter()
        .filter(|line| line.contains("Shared Electrum client") && line.contains(addr))
        .collect()
}

/// D38.6.4Q.1 status note, item 5, and the maintainer's decision of 2026-11-21: one INFO line when a shared client is
/// created, one when an instance reuses it, one when the last holder lets it go. QTUM builds it, a token on the same
/// servers reuses it, and the release comes with the disable of the last of them.
#[test]
fn t38_6_4q_1_the_shared_client_logs_one_line_each_for_its_creation_its_reuse_and_its_release() {
    use crate::eth::alloy_compat::transport::test_support::install_log_capture;
    block_on(async {
        let capturing = install_log_capture();
        let env = family_env();
        let server = family_stub().await;
        let addr = server.addr().to_string();
        let qtum = init_qtum(&env, &[&server]).await;
        let created = format!("Shared Electrum client of QTUM created by QTUM, servers: {addr}");
        let reused = format!("Shared Electrum client of QTUM reused by {TICKER}, servers: {addr}");
        let released = format!("Shared Electrum client of QTUM released, servers: {addr}");
        let count = |text: &str| {
            shared_client_lines(&addr)
                .iter()
                .filter(|line| line.ends_with(text))
                .count()
        };
        if capturing {
            assert_eq!(shared_client_lines(&addr).len(), 1, "{:?}", shared_client_lines(&addr));
            assert_eq!(count(&created), 1);
        }

        let token = init_token_named(&env, TICKER, &[&server], false).await;
        assert!(same_client(&qtum_client_of(&qtum), &electrum_client_of(&token)));
        if capturing {
            assert_eq!(count(&created), 1, "the token does not create a second client");
            assert_eq!(count(&reused), 1);
            assert_eq!(shared_client_lines(&addr).len(), 2, "{:?}", shared_client_lines(&addr));
        }

        // The token's release is not the client's: the QTUM instance still holds it.
        drop(token);
        disable_coin(&env.ctx, TICKER).await.unwrap();
        Timer::sleep(1.).await;
        assert_eq!(count(&released), 0);

        drop(qtum);
        disable_coin(&env.ctx, QTUM_TICKER).await.unwrap();
        if capturing {
            wait_until("the release line", 10., || count(&released) == 1).await;
            Timer::sleep(1.).await;
            assert_eq!(count(&released), 1);
            assert_eq!(count(&created), 1);
            assert_eq!(shared_client_lines(&addr).len(), 3, "{:?}", shared_client_lines(&addr));
        }
    });
}

/// D38.6.4Q.1 status note, item 1: an instance whose inputs differ in any of the platform, the servers, `min_connected`
/// and `max_connected`, `block_interval` or the builder arguments builds a client of its own, so the servers it names
/// are always honored. (The key itself is covered by the registry's unit tests.) Here: another `max_connected`, a
/// different list, another `avg_blocktime`, each with its own sessions; the instance that asks the same shares.
#[test]
fn t38_6_4q_1_a_token_with_another_max_connected_servers_or_block_interval_has_a_client_and_sessions_of_its_own() {
    block_on(async {
        let env = family_env();
        let (a, b) = (family_stub().await, family_stub().await);
        let qtum = init_qtum(&env, &[&a]).await;

        // Another `max_connected`.
        let mut request = electrum_request(&[&a], false);
        request["coin"] = json!(TICKER);
        request["max_connected"] = json!(1);
        let MmCoinEnum::Qrc20Coin(token_a) = lp_coininit(&env.ctx, TICKER, &request).await.unwrap() else {
            panic!("a QRC20 coins-file entry must build a QRC20 coin")
        };
        wait_until("two sessions to the first server", 10., || a.open_connections() == 2).await;

        // Another list of servers.
        let token_b = init_token_named(&env, TOKEN_B_TICKER, &[&b], false).await;
        wait_until("a session to the second server", 10., || b.open_connections() == 1).await;

        // Another block interval (the coin entry of token C has an `avg_blocktime`).
        let token_c = init_token_named(&env, TOKEN_C_TICKER, &[&a], false).await;
        wait_until("three sessions to the first server", 10., || a.open_connections() == 3).await;
        Timer::sleep(1.).await;

        assert_eq!((a.open_connections(), a.accepted()), (3, 3));
        assert_eq!((b.open_connections(), b.accepted()), (1, 1));
        let clients = [
            qtum_client_of(&qtum),
            electrum_client_of(&token_a),
            electrum_client_of(&token_b),
            electrum_client_of(&token_c),
        ];
        for (index, first) in clients.iter().enumerate() {
            for second in &clients[index + 1..] {
                assert!(!same_client(first, second), "every instance has a client of its own");
            }
        }
        // Each serves its instance over its own servers.
        assert_eq!(
            token_a.my_balance().compat().await.unwrap().spendable,
            balance_of(1_000)
        );
        assert_eq!(
            token_b.my_balance().compat().await.unwrap().spendable,
            balance_of(2_000)
        );
        assert_eq!(
            token_c.my_balance().compat().await.unwrap().spendable,
            balance_of(2_000)
        );
        assert_eq!(b.requests(CALL), 1);
        assert_eq!(a.accepted(), 3);
    });
}

/// D38.6.4Q.1 status note, items 2 and 4 (R38.6.4Q.1 item 2, R38.6.4Q.10 item 2): a token activates without QTUM and
/// works; with QTUM and a token active, the disable of QTUM leaves the token's balance and history working over the
/// session, which stays open; disabling the last instance closes it.
#[test]
fn t38_6_4q_10_a_token_works_without_qtum_and_after_qtum_is_disabled_over_the_session_that_stays_open() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        server.set_result(GET_HISTORY, json!([]));

        // A token without QTUM.
        let alone = init_token_named(&env, TICKER, &[&server], false).await;
        assert_eq!(alone.my_balance().compat().await.unwrap().spendable, balance_of(1_000));
        drop(alone);
        disable_coin(&env.ctx, TICKER).await.unwrap();
        wait_until("the session to close", 10., || server.open_connections() == 0).await;

        // QTUM and the token.
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        wait_until("the session", 10., || server.open_connections() == 1).await;
        let accepted = server.accepted();
        drop((qtum, token));

        disable_coin(&env.ctx, QTUM_TICKER).await.unwrap();
        Timer::sleep(1.).await;
        // QTUM's disable closed nothing: the token's session stays and nothing reconnected.
        assert_eq!((server.open_connections(), server.accepted()), (1, accepted));
        let Some(MmCoinEnum::Qrc20Coin(token)) = lp_coinfind(&env.ctx, TICKER).await.unwrap() else {
            panic!("the token is still enabled")
        };
        assert_eq!(token.my_balance().compat().await.unwrap().spendable, balance_of(1_000));
        assert!(matches!(
            token.request_tx_history(env.ctx.metrics.clone()).await,
            RequestTxHistoryResult::Ok(..)
        ));
        assert_eq!((server.open_connections(), server.accepted()), (1, accepted));

        // The last instance's disable closes the session.
        drop(token);
        disable_coin(&env.ctx, TICKER).await.unwrap();
        wait_until("the session to close", 10., || server.open_connections() == 0).await;
    });
}

/// QTUM and a token activated concurrently, over the same servers: one client, one session.
#[test]
fn t38_6_4q_1_qtum_and_a_token_activated_concurrently_share_one_client() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let servers = [&server];
        let (qtum, token) = futures::join!(
            init_qtum(&env, &servers),
            init_token_named(&env, TICKER, &servers, false)
        );
        assert!(same_client(&qtum_client_of(&qtum), &electrum_client_of(&token)));
        wait_until("the session", 10., || server.open_connections() == 1).await;
        Timer::sleep(1.).await;
        assert_eq!((server.open_connections(), server.accepted()), (1, 1));
        assert_eq!(server.requests(SERVER_VERSION), 1);
    });
}

/// A token activation that fails closes no session that QTUM uses: here the build fails at the `decimals` read (an
/// error answer from the contract), after the token took the client of QTUM.
#[test]
fn t38_6_4q_1_a_token_activation_that_fails_in_its_build_leaves_the_client_to_qtum() {
    block_on(async {
        let env = family_env_with_decimals(None);
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        wait_until("the session", 10., || server.open_connections() == 1).await;
        let client = qtum_client_of(&qtum);
        let weak = std::sync::Arc::downgrade(&client.0);
        drop(client);
        let holders = settled_strong_count(&weak).await;

        server.set_error(CALL, "stub contract error");
        let mut request = electrum_request(&[&server], false);
        request["coin"] = json!(TICKER);
        assert!(lp_coininit(&env.ctx, TICKER, &request).await.is_err());
        assert!(!is_registered(&env).await);
        Timer::sleep(1.).await;

        // The failed activation holds no part of the client, and the session QTUM uses is open and answers.
        assert_eq!(settled_strong_count(&weak).await, holders);
        assert_eq!((server.open_connections(), server.accepted()), (1, 1));
        assert_eq!(height_over(&qtum_client_of(&qtum)).await, 777);
    });
}

/// The same when the activation fails after the build: the balance read of the legacy `electrum` method fails and the
/// token is deregistered.
#[test]
fn t38_6_4q_1_a_token_activation_that_fails_at_its_balance_read_leaves_the_client_to_qtum() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        wait_until("the session", 10., || server.open_connections() == 1).await;
        // QTUM sends no contract call, so the error answer reaches the token's balance read alone.
        server.set_error(CALL, "stub contract error");

        let (balance, coin) = activate_like_electrum(&env, &[&server], false).await;
        assert!(balance.is_err());
        drop(coin);
        assert!(!is_registered(&env).await);
        Timer::sleep(1.).await;
        assert_eq!((server.open_connections(), server.accepted()), (1, 1));
        assert_eq!(height_over(&qtum_client_of(&qtum)).await, 777);
    });
}

/// D38.6.4Q.1 status note, item 3: while the servers of a shared client disagree about the chain, a token that would
/// reuse it is refused as a fresh build would be (R38.6.4o item 12) and holds no part of the client afterwards.
#[test]
fn t38_6_4q_1_a_token_reusing_a_client_whose_servers_disagree_is_refused_and_leaves_it_to_qtum() {
    block_on(async {
        let env = family_env();
        let servers = [family_stub().await, family_stub().await, family_stub().await];
        let list = [&servers[0], &servers[1], &servers[2]];
        let qtum = init_qtum(&env, &list).await;
        let client = qtum_client_of(&qtum);
        wait_until("three maintained sessions", 10., || {
            servers.iter().all(|server| server.header_subscriptions() == 1)
        })
        .await;
        assert!(client.chain_disagreement().is_none());

        // One server far ahead of the others puts the coin into the disagreement state once it has been seen far ahead
        // for the confirmation period (60 s at least, D38.6.4o.15).
        servers[0].set_tip(777 + 1_000);
        wait_until("the disagreement state", 100., || client.chain_disagreement().is_some()).await;
        let weak = std::sync::Arc::downgrade(&client.0);
        drop(client);
        let holders = settled_strong_count(&weak).await;

        let mut request = electrum_request(&list, false);
        request["coin"] = json!(TICKER);
        let error = lp_coininit(&env.ctx, TICKER, &request).await.err().expect("refused");
        // The error of a fresh build, naming the shared client by the platform.
        assert!(
            error.contains(&format!(
                "{QTUM_TICKER}: the Electrum servers disagree about the chain ("
            )),
            "{error}"
        );
        assert!(!is_registered(&env).await);
        Timer::sleep(1.).await;

        // The refused activation holds no handle, and no session of QTUM's changed.
        assert_eq!(settled_strong_count(&weak).await, holders);
        for server in &servers {
            assert_eq!((server.open_connections(), server.accepted()), (1, 1));
        }
        assert!(qtum_client_of(&qtum).chain_disagreement().is_some());
    });
}

/// What the legacy `electrum` method does around `lp_coininit` (`mm2_main`, `electrum`): it takes the ticker's
/// activation lock (CRD ch.55 R55.1.12), then `lp_coininit` checks again whether the ticker is registered.
async fn legacy_electrum_like(
    env: &TokenEnv,
    ticker: &str,
    servers: &[&StubServer],
    tx_history: bool,
) -> Result<MmCoinEnum, String> {
    let _guard = crate::CoinsContext::from_ctx(&env.ctx)?
        .lock_activation(&[ticker])
        .await?;
    let mut request = electrum_request(servers, tx_history);
    request["coin"] = json!(ticker);
    request["check_utxo_maturity"] = json!(false);
    lp_coininit(&env.ctx, ticker, &request).await
}

/// R55.1.12 and R55.4: the answer of a repeated legacy activation of an active ticker is the legacy error
/// "already initialized".
fn assert_already_initialized(result: Result<MmCoinEnum, String>, ticker: &str) {
    match result {
        Ok(_) => panic!("a repeated activation of {ticker} succeeded"),
        Err(e) => assert!(e.ends_with(&format!("Coin {ticker} already initialized")), "{e}"),
    }
}

/// R55.1.12, R55.4 and the D38.6.4Q.1 status note: a second legacy `electrum` activation of an active QTUM, one
/// after the other, answers the legacy "already initialized" error and builds nothing: no session, no second tip
/// subscription, no further holder of the shared client, and QTUM still answers.
#[test]
fn t38_6_4q_1_a_repeated_activation_of_qtum_answers_already_initialized_and_starts_nothing() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        wait_until("the session", 10., || server.open_connections() == 1).await;
        let client = qtum_client_of(&qtum);
        let weak = std::sync::Arc::downgrade(&client.0);
        drop(client);
        let holders = settled_strong_count(&weak).await;
        let (versions, tips, calls) = (
            server.requests(SERVER_VERSION),
            server.requests(TIP_METHOD),
            server.requests(CALL),
        );

        assert_already_initialized(
            legacy_electrum_like(&env, QTUM_TICKER, &[&server], false).await,
            QTUM_TICKER,
        );
        Timer::sleep(1.).await;

        assert_eq!((server.open_connections(), server.accepted()), (1, 1));
        assert_eq!(server.header_subscriptions(), 1);
        assert_eq!(
            (
                server.requests(SERVER_VERSION),
                server.requests(TIP_METHOD),
                server.requests(CALL)
            ),
            (versions, tips, calls)
        );
        assert_eq!(settled_strong_count(&weak).await, holders);
        assert_eq!(height_over(&qtum_client_of(&qtum)).await, 777);
        assert!(matches!(
            lp_coinfind(&env.ctx, QTUM_TICKER).await.unwrap(),
            Some(MmCoinEnum::QtumCoin(_))
        ));
    });
}

/// The same for a token that is active on QTUM with its history collector running: no second session, no second
/// holder, no second collector (observed as the requests of the 30-s idle interval: one balance read for one
/// collector, as in the disable-then-enable test), and no contract-event subscription.
#[test]
fn t38_6_4q_1_a_repeated_activation_of_a_token_answers_already_initialized_and_starts_no_second_collector() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        server.set_result(GET_HISTORY, json!([]));
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], true).await;
        wait_until("the second balance read of the collector", 10., || {
            server.requests(CALL) == 2
        })
        .await;
        Timer::sleep(0.5).await;
        assert_eq!((server.requests(CALL), server.requests(GET_HISTORY)), (2, 1));
        let client = qtum_client_of(&qtum);
        let weak = std::sync::Arc::downgrade(&client.0);
        drop(client);
        let holders = settled_strong_count(&weak).await;
        let versions = server.requests(SERVER_VERSION);

        assert_already_initialized(legacy_electrum_like(&env, TICKER, &[&server], true).await, TICKER);
        Timer::sleep(1.).await;

        assert_eq!((server.open_connections(), server.accepted()), (1, 1));
        assert_eq!(server.header_subscriptions(), 1);
        assert_eq!(server.requests(SERVER_VERSION), versions);
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 0);
        assert_eq!((server.requests(CALL), server.requests(GET_HISTORY)), (2, 1));
        assert_eq!(settled_strong_count(&weak).await, holders);

        // One collector: over an idle interval the token reads its balance once, and asks no history.
        let calls_now = server.requests(CALL);
        Timer::sleep(33.).await;
        assert_eq!(server.requests(CALL), calls_now + 1);
        assert_eq!(server.requests(GET_HISTORY), 1);
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 0);
        assert_eq!((server.open_connections(), server.accepted()), (1, 1));
        assert_eq!(token.my_balance().compat().await.unwrap().spendable, balance_of(1_000));
        drop(qtum);
    });
}

/// R55.1.12: two activations of the same ticker started together are serialized: one succeeds, the other waits and
/// answers "already initialized", and nothing is doubled. Run for QTUM and then for a token with history on.
#[test]
fn t38_6_4q_1_two_activations_of_one_ticker_started_together_build_it_once() {
    block_on(async {
        // QTUM.
        let env = family_env();
        let server = family_stub().await;
        let servers = [&server];
        let (first, second) = futures::join!(
            legacy_electrum_like(&env, QTUM_TICKER, &servers, false),
            legacy_electrum_like(&env, QTUM_TICKER, &servers, false)
        );
        let (qtum, loser) = match (first, second) {
            (Ok(coin), Err(e)) | (Err(e), Ok(coin)) => (coin, e),
            _ => panic!("exactly one of two activations of QTUM must succeed"),
        };
        assert!(
            loser.ends_with(&format!("Coin {QTUM_TICKER} already initialized")),
            "{loser}"
        );
        wait_until("the session", 10., || server.open_connections() == 1).await;
        Timer::sleep(1.).await;
        assert_eq!((server.open_connections(), server.accepted()), (1, 1));
        assert_eq!(server.requests(SERVER_VERSION), 1);
        assert_eq!(server.header_subscriptions(), 1);
        let MmCoinEnum::QtumCoin(qtum) = qtum else {
            panic!("a QTUM coin")
        };
        let client = qtum_client_of(&qtum);
        let weak = std::sync::Arc::downgrade(&client.0);
        drop(client);

        // The token, over the client QTUM holds.
        server.set_result(GET_HISTORY, json!([]));
        let holders = settled_strong_count(&weak).await;
        let (first, second) = futures::join!(
            legacy_electrum_like(&env, TICKER, &servers, true),
            legacy_electrum_like(&env, TICKER, &servers, true)
        );
        let (token, loser) = match (first, second) {
            (Ok(coin), Err(e)) | (Err(e), Ok(coin)) => (coin, e),
            _ => panic!("exactly one of two activations of the token must succeed"),
        };
        assert!(
            loser.ends_with(&format!("Coin {TICKER} already initialized")),
            "{loser}"
        );
        wait_until("the second balance read of the collector", 10., || {
            server.requests(CALL) == 2
        })
        .await;
        Timer::sleep(0.5).await;
        assert_eq!((server.requests(CALL), server.requests(GET_HISTORY)), (2, 1));
        assert_eq!((server.open_connections(), server.accepted()), (1, 1));
        assert_eq!(server.requests(SERVER_VERSION), 1);
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 0);
        // The token holds the client once more; the loser held nothing.
        assert_eq!(settled_strong_count(&weak).await, holders + 1);
        let calls_now = server.requests(CALL);
        Timer::sleep(33.).await;
        assert_eq!(server.requests(CALL), calls_now + 1);
        assert_eq!(server.requests(GET_HISTORY), 1);
        drop((token, qtum));
    });
}

/// D38.6.4Q.1 status note, item 5 and D38.6.4Q.5 status note, item 3: after a disable and an enable of a token on a
/// client QTUM holds, exactly one collector serves the token and no session is added.
#[test]
fn t38_6_4q_10_disable_then_enable_of_a_token_on_a_shared_client_leaves_one_collector_and_no_new_session() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        server.set_result(GET_HISTORY, json!([]));
        let qtum = init_qtum(&env, &[&server]).await;
        drop(init_token_named(&env, TICKER, &[&server], true).await);
        wait_until("the second balance read of the collector", 10., || {
            server.requests(CALL) == 2
        })
        .await;
        Timer::sleep(0.5).await;
        assert_eq!((server.requests(CALL), server.requests(GET_HISTORY)), (2, 1));
        assert_eq!((server.open_connections(), server.accepted()), (1, 1));

        disable_coin(&env.ctx, TICKER).await.unwrap();
        // Enable again at once: a new collector (`tx_history` true) with its two passes, over the same session.
        let again = init_token_named(&env, TICKER, &[&server], true).await;
        wait_until("the new collector's passes", 10., || server.requests(CALL) == 4).await;
        assert_eq!(server.requests(GET_HISTORY), 2);
        assert_eq!((server.open_connections(), server.accepted()), (1, 1));

        // Over an idle interval of the new collector, past the moment the old collector's wait would have ended, the
        // token reads its balance once: one collector.
        let calls_now = server.requests(CALL);
        Timer::sleep(33.).await;
        assert_eq!(server.requests(CALL), calls_now + 1);
        assert_eq!(server.requests(GET_HISTORY), 2);
        assert_eq!((server.open_connections(), server.accepted()), (1, 1));
        drop((again, qtum));
    });
}

// ---- T38.6.4Q.10: disable stops the token's requests ----

/// Activates the token with `tx_history` true over `server` (an empty history) and waits until its collector is in the
/// 30-s idle wait: pass one (balance, history), pass two (balance, unchanged). Returns when the wait began.
async fn token_with_collector_in_the_idle_wait(env: &TokenEnv, server: &StubServer) -> std::time::Instant {
    server.set_result(GET_HISTORY, json!([]));
    drop(init_token_named(env, TICKER, &[server], true).await);
    wait_until("the second balance read of the collector", 10., || {
        server.requests(CALL) == 2
    })
    .await;
    // Nothing follows: the wait has begun.
    Timer::sleep(0.5).await;
    assert_eq!((server.requests(CALL), server.requests(GET_HISTORY)), (2, 1));
    std::time::Instant::now() - Duration::from_millis(500)
}

/// D38.6.4Q.5 status note, items 1 and 3 (R38.6.4Q.10 item 1). Before the decision the disable stopped nothing: the
/// collector held the client and its session until its next registry check, 30 s after its last read.
/// Now the collector ends at the disable, wherever it is, and the client closes with it; the stub receives no further
/// request from the token.
#[test]
fn t38_6_4q_10_disable_ends_the_collector_and_closes_the_session_at_once_and_sends_nothing() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let _idle_since = token_with_collector_in_the_idle_wait(&env, &server).await;
        assert_eq!(server.open_connections(), 1);
        let requests_before = server.ordinary_requests();

        disable_coin(&env.ctx, TICKER).await.unwrap();
        // The session closes at the disable, not 30 s later.
        wait_until("the session to close", 5., || server.open_connections() == 0).await;
        // The stub receives nothing from the disabled token, now or after the old registry check would have come.
        Timer::sleep(2.).await;
        assert_eq!(server.ordinary_requests(), requests_before);
        assert_eq!(server.requests(CALL), 2);
        assert_eq!(server.accepted(), 1);
    });
}

/// The disable ends the collector in the middle of a pass too: here while its history request waits for an answer that
/// does not come (a reply delay of an hour). Nothing waits for the pass to finish.
#[test]
fn t38_6_4q_10_disable_ends_a_collector_that_waits_for_an_answer() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        server.set_result(GET_HISTORY, json!([]));
        server.set_reply_delay(GET_HISTORY, Duration::from_secs(3_600));
        drop(init_token_named(&env, TICKER, &[&server], true).await);
        wait_until("the history request of the collector", 10., || {
            server.requests(GET_HISTORY) == 1
        })
        .await;
        assert_eq!(server.open_connections(), 1);

        disable_coin(&env.ctx, TICKER).await.unwrap();
        wait_until("the session to close", 5., || server.open_connections() == 0).await;
        Timer::sleep(1.).await;
        assert_eq!((server.requests(CALL), server.requests(GET_HISTORY)), (1, 1));
    });
}

/// D38.6.4Q.5 status note, item 3 (R38.6.4Q.10 item 3): after a disable and an enable exactly one collector and one
/// client serve the token. (Before the decision two collectors and two sessions did, both writing the stored history.)
#[test]
fn t38_6_4q_10_disable_then_enable_leaves_one_collector_and_one_session() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let _idle_since = token_with_collector_in_the_idle_wait(&env, &server).await;

        disable_coin(&env.ctx, TICKER).await.unwrap();
        // Enable again at once: a new client, and a new collector (`tx_history` true) with its two passes.
        let again = init_token_named(&env, TICKER, &[&server], true).await;
        wait_until("the new collector's passes", 10., || server.requests(CALL) == 4).await;
        assert_eq!(server.requests(GET_HISTORY), 2);
        // One session serves the token. (The new instance takes either a client of its own or the old one, which the
        // collector that is being aborted may still hold at that moment; both leave one session.)
        wait_until("one session", 5., || server.open_connections() == 1).await;

        // Over an idle interval of the new collector, past the moment the old collector's wait would have ended, the
        // token reads its balance once: one collector.
        let calls_now = server.requests(CALL);
        Timer::sleep(33.).await;
        assert_eq!(server.requests(CALL), calls_now + 1);
        assert_eq!(server.requests(GET_HISTORY), 2);
        assert_eq!(server.open_connections(), 1);
        drop(again);
    });
}

/// D38.6.4Q.5 status note, item 2: the collector's registry check compares the coin instance, not only the ticker. The
/// old instance is taken out of the registry without `disable_coin` (so nothing aborts its collector) and the token
/// is activated again; at its next check the old collector finds the ticker registered as another instance and ends,
/// and its client closes. With the ticker alone it would find the ticker registered and go on beside the new one.
#[test]
fn t38_6_4q_10_a_collector_ends_at_its_registry_check_when_the_ticker_is_registered_as_another_instance() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        server.set_result(GET_HISTORY, json!([]));
        let old = init_token_named(&env, TICKER, &[&server], false).await;
        let ended = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let collector = old.clone();
            let ctx = env.ctx.clone();
            let ended = ended.clone();
            common::executor::spawn(async move {
                collector.history_loop(ctx).await;
                ended.store(true, AtomicOrdering::SeqCst);
            });
        }
        wait_until("the second balance read of the collector", 10., || {
            server.requests(CALL) == 2
        })
        .await;
        drop(old);

        // The old instance leaves the registry, not through `disable_coin`; a new instance takes the ticker.
        let coins_ctx = CoinsContext::from_ctx(&env.ctx).unwrap();
        assert!(coins_ctx.coins.lock().await.remove(TICKER).is_some());
        drop(init_token_named(&env, TICKER, &[&server], false).await);
        assert!(is_registered(&env).await);
        // The old collector still holds the client, so the new instance reuses it (D38.6.4Q.1 status note): one session.
        assert_eq!(server.open_connections(), 1);

        // The old collector's wait ends about 30 s after its second read; its check finds another instance under the
        // ticker, and it ends without another request. The session stays: the new instance holds the client.
        wait_until("the old collector to end", 40., || ended.load(AtomicOrdering::SeqCst)).await;
        Timer::sleep(1.).await;
        assert_eq!(server.open_connections(), 1);
        assert_eq!(
            server.requests(CALL),
            2,
            "the old collector asked nothing after its check"
        );
        assert_eq!(server.accepted(), 1);
    });
}

// ---- T38.6.4Q.7: no subscription to restore ----

#[test]
fn t38_6_4q_7_no_contract_event_subscription_at_activation_or_after_a_reconnect() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        // QTUM and the token share one client, so one session (D38.6.4Q.1 status note).
        wait_until("the session", 10., || server.open_connections() == 1).await;
        assert_eq!(token.my_balance().compat().await.unwrap().spendable, balance_of(1_000));
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 0);
        assert_eq!(server.accepted(), 1);

        // Every session is dropped; the client reconnects.
        reconnect_all(&server).await;
        // Give a subscription a moment to arrive, were any going to.
        Timer::sleep(2.).await;
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 0);
        // What a reconnect does place again: the tip subscription of the client (R38.6.4h).
        assert_eq!(server.header_subscriptions(), 1);
        // Activation, balance and the rest keep working over the new session.
        assert_eq!(token.my_balance().compat().await.unwrap().spendable, balance_of(1_000));
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 0);
        eprintln!("Q7 observed: methods {:?}", server.request_methods_in_order());
        drop(qtum);
    });
}

// ---- T38.6.4Q.8: spends of the shared outputs ----

#[derive(Clone, Copy, Debug)]
enum Spend {
    QtumSwapSend,
    Token(&'static str),
}

/// Funds the one address with a single output of 10 QTUM, activates QTUM and both tokens over one stub that accepts
/// every broadcast and keeps listing that output, and runs `first` then `second`. Returns the funding transaction and
/// the transactions the stub was asked to broadcast, in order.
async fn run_spend_pair(first: Spend, second: Spend) -> (UtxoTx, Vec<UtxoTx>) {
    let env = family_env();
    let server = family_stub().await;
    let qtum = init_qtum(&env, &[&server]).await;
    let token_a = init_token_named(&env, TICKER, &[&server], false).await;
    let token_b = init_token_named(&env, TOKEN_B_TICKER, &[&server], false).await;
    let funding = fund(&server, &script_of(qtum.as_ref()), 99, &[1_000_000_000]);
    for spend in [first, second] {
        let outcome: Result<(), String> = match spend {
            Spend::QtumSwapSend => {
                let output = TransactionOutput {
                    value: 100_000_000,
                    script_pubkey: script_of(qtum.as_ref()),
                };
                utxo_common::send_outputs_from_my_address(qtum.clone(), vec![output])
                    .compat()
                    .await
                    .map(|_| ())
                    .map_err(|e| format!("{e:?}"))
            },
            Spend::Token(ticker) => {
                let token = if ticker == TICKER { &token_a } else { &token_b };
                let call = token
                    .transfer_output(H160::from([0x11; 20]), U256::from(1u64), 100_000, 40)
                    .unwrap();
                token
                    .send_contract_calls(vec![call])
                    .await
                    .map(|_| ())
                    .map_err(|e| format!("{e:?}"))
            },
        };
        outcome.unwrap_or_else(|e| panic!("{spend:?}: {e}"));
    }
    let txs = broadcast_txs(&server);
    drop((qtum, token_a, token_b));
    (funding, txs)
}

/// The outpoints the listing of `coin` offers for the one address, as the spend paths read it (the shared record
/// replaces what it knows was spent).
async fn listed_outpoints<T>(coin: &T) -> Vec<(String, u32)>
where
    T: crate::utxo::GetUtxoListOps + AsRef<UtxoCoinFields>,
{
    let address = coin.as_ref().derivation_method.iguana_or_err().unwrap().clone();
    let (unspents, _guard) = coin.get_unspent_ordered_list(&address).await.unwrap();
    unspents
        .iter()
        .map(|unspent| {
            let hash = json::to_value(H256Json::from(unspent.outpoint.hash.reversed())).unwrap();
            (hash.as_str().unwrap().to_owned(), unspent.outpoint.index)
        })
        .collect()
}

/// Runs `future`, and fails the test if it has not finished after `secs`.
async fn completes_within<T>(what: &str, secs: f64, future: impl std::future::Future<Output = T>) -> T {
    use futures::future::{select, Either};
    futures::pin_mut!(future);
    match select(future, Box::pin(Timer::sleep(secs))).await {
        Either::Left((value, _)) => value,
        Either::Right(_) => panic!("{what} did not finish in {secs} s"),
    }
}

/// Asserts what D38.6.4Q.4 (b) requires of the pair: two broadcasts; the first spends the one funding output; the
/// second does not select it, it spends the first's change.
async fn assert_second_avoids_the_input_of_the_first(first: Spend, second: Spend) {
    let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let (funding, txs) = run_spend_pair(first, second).await;
    assert_eq!(txs.len(), 2, "{first:?} then {second:?}");
    assert_eq!(inputs_of(&txs[0]), [outpoint(&funding, 0)]);
    // R38.6.4Q.7 item 6 (the reference) has the second select the same output; here it spends the first's change.
    assert!(
        inputs_of(&txs[1]).iter().all(|(hash, _)| *hash == txid_of(&txs[0])) && !inputs_of(&txs[1]).is_empty(),
        "{first:?} then {second:?}: the second spent {:?}",
        inputs_of(&txs[1])
    );
}

#[test]
fn t38_6_4q_8_token_broadcast_then_qtum_swap_send_avoids_the_input_and_spends_the_change() {
    block_on(assert_second_avoids_the_input_of_the_first(
        Spend::Token(TICKER),
        Spend::QtumSwapSend,
    ));
}

#[test]
fn t38_6_4q_8_qtum_swap_send_then_token_broadcast_avoids_the_input_and_spends_the_change() {
    block_on(assert_second_avoids_the_input_of_the_first(
        Spend::QtumSwapSend,
        Spend::Token(TICKER),
    ));
}

#[test]
fn t38_6_4q_8_token_a_broadcast_then_token_b_broadcast_avoids_the_input_and_spends_the_change() {
    block_on(assert_second_avoids_the_input_of_the_first(
        Spend::Token(TICKER),
        Spend::Token(TOKEN_B_TICKER),
    ));
}

#[test]
fn t38_6_4q_8_the_same_token_twice_avoids_the_input_and_spends_the_change() {
    block_on(assert_second_avoids_the_input_of_the_first(
        Spend::Token(TICKER),
        Spend::Token(TICKER),
    ));
}

#[test]
fn t38_6_4q_8_control_two_qtum_swap_sends_in_a_row_avoid_the_input_and_spend_the_change() {
    block_on(async {
        let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let (funding, txs) = run_spend_pair(Spend::QtumSwapSend, Spend::QtumSwapSend).await;
        assert_eq!(txs.len(), 2);
        assert_eq!(inputs_of(&txs[0]), [outpoint(&funding, 0)]);
        // The QTUM record of the first send replaced the spent output with the first send's outputs: the second send
        // spends one of them (T38.5B.1), not the funding output.
        assert!(inputs_of(&txs[1]).iter().all(|(hash, _)| *hash == txid_of(&txs[0])));
    });
}

#[test]
fn t38_6_4q_8_token_broadcast_and_qtum_swap_send_started_together_do_not_share_an_input() {
    block_on(async {
        let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        let funding = fund(&server, &script_of(qtum.as_ref()), 94, &[1_000_000_000]);
        let delay = Duration::from_millis(1_500);
        server.set_reply_delay(LIST_UNSPENT, delay);

        let token_send = async {
            let call = token
                .transfer_output(H160::from([0x11; 20]), U256::from(1u64), 100_000, 40)
                .unwrap();
            token
                .send_contract_calls(vec![call])
                .await
                .map(|_| ())
                .map_err(|e| format!("{e:?}"))
        };
        let qtum_send = async {
            let output = TransactionOutput {
                value: 100_000_000,
                script_pubkey: script_of(qtum.as_ref()),
            };
            utxo_common::send_outputs_from_my_address(qtum.clone(), vec![output])
                .compat()
                .await
                .map(|_| ())
                .map_err(|e| format!("{e:?}"))
        };
        let (token_result, qtum_result) = futures::join!(token_send, qtum_send);
        token_result.unwrap();
        qtum_result.unwrap();
        // Both answers were delayed, so both builds were under way at once. One record and one lock: the one that
        // took the guard second filtered its listing through the entry of the first (D38.6.4Q.4 status note, item 4).
        let txs = broadcast_txs(&server);
        assert_eq!(txs.len(), 2);
        assert_eq!(inputs_of(&txs[0]), [outpoint(&funding, 0)]);
        assert!(
            inputs_of(&txs[1]).iter().all(|(hash, _)| *hash == txid_of(&txs[0])) && !inputs_of(&txs[1]).is_empty(),
            "the second spent {:?}",
            inputs_of(&txs[1])
        );
    });
}

// ---- D38.6.4Q.4 status note: the shared record and the lock of the address ----

/// Item 1: under an iguana login QTUM and its tokens use one record; a coin that is not of the family keeps its own.
#[test]
fn t38_6_4q_4_qtum_and_its_tokens_share_one_record_under_an_iguana_login() {
    block_on(async {
        let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let env = family_env();
        let server = family_stub().await;
        let doc_server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let token_a = init_token_named(&env, TICKER, &[&server], false).await;
        let token_b = init_token_named(&env, TOKEN_B_TICKER, &[&server], false).await;
        let doc = init_doc(&env, &[&doc_server]).await;
        let record = |coin: &UtxoCoinFields| coin.recently_spent_outpoints.clone();
        assert!(std::sync::Arc::ptr_eq(
            &record(qtum.as_ref()),
            &record(token_a.as_ref())
        ));
        assert!(std::sync::Arc::ptr_eq(
            &record(qtum.as_ref()),
            &record(token_b.as_ref())
        ));
        assert!(!std::sync::Arc::ptr_eq(&record(qtum.as_ref()), &record(doc.as_ref())));
        let qtum_fields: &UtxoCoinFields = qtum.as_ref();
        let doc_fields: &UtxoCoinFields = doc.as_ref();
        assert!(qtum_fields.spent_record_is_shared && !doc_fields.spent_record_is_shared);
        // One record is kept by the registry; the standard coin's private one is not.
        assert_eq!(
            CoinsContext::from_ctx(&env.ctx).unwrap().spent_records.live_records(),
            1
        );
    });
}

/// Item 3 (D38.6.4Q.4 status note) and item 4: a QTUM-family build does not wait for the process-wide lock.
#[test]
fn t38_6_4q_4_builds_of_the_family_do_not_wait_for_the_process_wide_lock() {
    block_on(async {
        let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let env = family_env();
        let server = family_stub().await;
        server.set_result(GET_HISTORY, json!([]));
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        let _funding = fund(&server, &script_of(qtum.as_ref()), 93, &[1_000_000_000]);

        // The lock is held, as a withdraw of another UTXO coin would hold it.
        let _held = crate::utxo::UTXO_LOCK.lock().await;
        let call = token
            .transfer_output(H160::from([0x11; 20]), U256::from(1u64), 100_000, 40)
            .unwrap();
        completes_within("the token's send", 20., token.send_contract_calls(vec![call]))
            .await
            .unwrap();
        let output = TransactionOutput {
            value: 100_000_000,
            script_pubkey: script_of(qtum.as_ref()),
        };
        completes_within(
            "QTUM's swap send",
            20.,
            utxo_common::send_outputs_from_my_address(qtum.clone(), vec![output]).compat(),
        )
        .await
        .unwrap();
        let request = |coin: &str, to: String| WithdrawRequest {
            coin: coin.to_owned(),
            from: None,
            to,
            amount: BigDecimal::from_str("0.000001").unwrap(),
            max: false,
            fee: None,
            memo: None,
            expiration_seconds: None,
            fee_method: None,
            gasless: None,
        };
        let qtum_request = |to: String| WithdrawRequest {
            amount: BigDecimal::from_str("0.1").unwrap(),
            ..request(QTUM_TICKER, to)
        };
        completes_within(
            "QTUM's withdraw",
            20.,
            qtum.withdraw(qtum_request(qtum.my_address().unwrap())).compat(),
        )
        .await
        .unwrap();
        completes_within(
            "the token's withdraw",
            20.,
            token.withdraw(request(TICKER, token.my_address().unwrap())).compat(),
        )
        .await
        .unwrap();
        let delegation = QtumDelegationRequest {
            address: "qcyBHeSct7Wr4mAw18iuQ1zW5mMFYmtmBE".to_owned(),
            fee: Some(10),
        };
        completes_within("the delegation", 20., qtum.add_delegation(delegation).compat())
            .await
            .unwrap();
        completes_within("the removal of a delegation", 20., qtum.remove_delegation().compat())
            .await
            .unwrap();
    });
}

/// Item 4: the guard of the shared record is the lock of the address. While it is held, a token's send does not list
/// into a build or broadcast, and neither does QTUM's swap send; each goes on once it is released.
#[test]
fn t38_6_4q_4_the_guard_of_the_shared_record_serializes_qtum_and_a_token() {
    block_on(async {
        let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        let funding = fund(&server, &script_of(qtum.as_ref()), 92, &[1_000_000_000]);

        // A build of QTUM holds the guard (as its swap send does from the listing to the entry): the token waits.
        let guard = qtum.as_ref().recently_spent_outpoints.lock().await;
        let token_send = async {
            let call = token
                .transfer_output(H160::from([0x11; 20]), U256::from(1u64), 100_000, 40)
                .unwrap();
            token.send_contract_calls(vec![call]).await.map(|_| ())
        };
        let qtum_send = async {
            let output = TransactionOutput {
                value: 100_000_000,
                script_pubkey: script_of(qtum.as_ref()),
            };
            utxo_common::send_outputs_from_my_address(qtum.clone(), vec![output])
                .compat()
                .await
                .map(|_| ())
        };
        let both = futures::future::join(token_send, qtum_send);
        futures::pin_mut!(both);
        let held_for = async {
            Timer::sleep(1.5).await;
            server.requests(BROADCAST)
        };
        futures::pin_mut!(held_for);
        let broadcasts_while_held = match futures::future::select(both.as_mut(), held_for).await {
            futures::future::Either::Right((broadcasts, _)) => broadcasts,
            futures::future::Either::Left(_) => panic!("a build finished while the guard of the address was held"),
        };
        assert_eq!(broadcasts_while_held, 0);
        drop(guard);
        let (token_result, qtum_result) = completes_within("the two builds", 20., both).await;
        token_result.unwrap();
        qtum_result.unwrap();
        let txs = broadcast_txs(&server);
        assert_eq!(txs.len(), 2);
        // One after the other: the second spent the first's change, not the funding output.
        assert_eq!(inputs_of(&txs[0]), [outpoint(&funding, 0)]);
        assert!(inputs_of(&txs[1]).iter().all(|(hash, _)| *hash == txid_of(&txs[0])));
    });
}

/// Follow-up of the decision (2026-11-20): the maturity check, which a token always runs, does not fetch the parent of
/// an output the record supplied, the change of a transaction this node built and the backend accepted. The stub knows
/// no transaction it was sent: it answers `blockchain.transaction.get` only for the funding transaction, as a server
/// that has not indexed the broadcast. An output the server listed keeps the fetch.
#[test]
fn t38_6_4q_4_the_maturity_check_does_not_fetch_the_parent_of_an_output_the_record_supplied() {
    block_on(async {
        let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let token_a = init_token_named(&env, TICKER, &[&server], false).await;
        let token_b = init_token_named(&env, TOKEN_B_TICKER, &[&server], false).await;
        let funding = fund(&server, &script_of(qtum.as_ref()), 86, &[1_000_000_000]);
        let call = |token: &Qrc20Coin| {
            token
                .transfer_output(H160::from([0x11; 20]), U256::from(1u64), 100_000, 40)
                .unwrap()
        };
        token_a.send_contract_calls(vec![call(&token_a)]).await.unwrap();
        token_b.send_contract_calls(vec![call(&token_b)]).await.unwrap();
        token_a.send_contract_calls(vec![call(&token_a)]).await.unwrap();

        let txs = broadcast_txs(&server);
        assert_eq!(txs.len(), 3);
        // The second and third spent the change of the one before.
        assert!(inputs_of(&txs[1]).iter().all(|(hash, _)| *hash == txid_of(&txs[0])));
        assert!(inputs_of(&txs[2]).iter().all(|(hash, _)| *hash == txid_of(&txs[1])));
        let fetched: Vec<String> = server
            .request_params(GET_TX)
            .iter()
            .map(|params| params[0].as_str().unwrap().to_owned())
            .collect();
        // The listed funding output was fetched; nothing the node built was.
        assert!(fetched.contains(&txid_of(&funding)), "{fetched:?}");
        assert!(fetched.iter().all(|txid| *txid == txid_of(&funding)), "{fetched:?}");
    });
}

/// Item 3 and the decision's observable requirement, `send_contract_calls`: the spend is entered before the guard is
/// released; a broadcast the backend refused enters nothing.
#[test]
fn t38_6_4q_4_send_contract_calls_enters_its_spend_before_it_releases_the_guard_and_a_refusal_enters_nothing() {
    block_on(async {
        let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        let funding = fund(&server, &script_of(qtum.as_ref()), 91, &[1_000_000_000]);
        let call = || {
            token
                .transfer_output(H160::from([0x11; 20]), U256::from(1u64), 100_000, 40)
                .unwrap()
        };

        // A refused broadcast: the send fails and the next listing still offers the funding output.
        server.set_error(BROADCAST, "stub refuses the broadcast");
        assert!(token.send_contract_calls(vec![call()]).await.is_err());
        assert_eq!(listed_outpoints(&qtum).await, [outpoint(&funding, 0)]);

        // An accepted one: by the time the send has returned, whoever lists next (the next to take the guard) sees
        // the spend entered, through QTUM's own handle as well.
        server.clear_error(BROADCAST);
        token.send_contract_calls(vec![call()]).await.unwrap();
        let sent = broadcast_txs(&server).pop().unwrap();
        let listed = listed_outpoints(&qtum).await;
        assert!(!listed.is_empty());
        assert!(listed.iter().all(|(hash, _)| *hash == txid_of(&sent)), "{listed:?}");
        assert_eq!(listed_outpoints(&token).await, listed);
    });
}

/// CRD ch.38 T38.6.6o.6 (R38.6.6o item 7a): a contract call refused once for a fee below the node's minimum is sent
/// again with the per-kilobyte part of its fee at the retry rate and its gas part unchanged; the spent output
/// is entered once, for the transaction the backend accepted.
#[test]
fn t38_6_6o_6_a_contract_call_refused_once_is_sent_again_with_the_per_kilobyte_part_raised() {
    block_on(async {
        let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        let funding = fund(&server, &script_of(qtum.as_ref()), 92, &[1_000_000_000]);
        let gas = 100_000u64 * 40;
        let call = || {
            token
                .transfer_output(H160::from([0x11; 20]), U256::from(1u64), 100_000, 40)
                .unwrap()
        };
        let refusal = "the transaction was rejected by network rules.\n\nmempool min fee not met, 226 < 704\n[00]";
        server.set_error_times(BROADCAST, refusal, 1);

        token.send_contract_calls(vec![call()]).await.unwrap();

        let txs = broadcast_txs(&server);
        assert_eq!(txs.len(), 2, "exactly two broadcasts");
        let paid = |tx: &UtxoTx| 1_000_000_000 - tx.outputs.iter().map(|output| output.value).sum::<u64>();
        // The gas part is the same in both; the per-kilobyte part is at 1,000 and then at the retry rate.
        let size = serialize(&txs[0]).len() as u64;
        let named = (704 * 1000 + size - 1) / size;
        let rate = ((named * 5 + 3) / 4).min(10_000);
        assert!(rate > 1000, "{rate}");
        let format = token
            .as_ref()
            .derivation_method
            .iguana_or_err()
            .unwrap()
            .addr_format
            .clone();
        let estimated = |tx: &UtxoTx, rate: u64| {
            let mut unsigned = tx.clone();
            for input in unsigned.inputs.iter_mut() {
                input.script_sig = ScriptBytes::new();
            }
            let size = crate::utxo::utxo_common::tx_size_in_v_bytes(&format, &unsigned) as u64;
            ActualTxFee::FixedPerKb(rate).fee_for_size(size).unwrap()
        };
        assert_eq!(paid(&txs[0]), estimated(&txs[0], 1000) + gas);
        assert_eq!(paid(&txs[1]), estimated(&txs[1], rate) + gas);
        // Only the second transaction is entered: the listing offers its change alone.
        let listed = listed_outpoints(&qtum).await;
        assert!(!listed.is_empty());
        assert!(listed.iter().all(|(hash, _)| *hash == txid_of(&txs[1])), "{listed:?}");
        assert_eq!(funding.outputs.len(), 1);
    });
}

/// CRD ch.38 R38.6.6o item 7a: a contract call refused twice with the text `insufficient fee` alone is sent at both
/// steps, the gas part unchanged; one whose input the server no longer lists is not sent again.
#[test]
fn a_contract_call_refused_without_a_minimum_is_sent_again_in_two_steps_while_its_input_is_unspent() {
    block_on(async {
        let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        fund(&server, &script_of(qtum.as_ref()), 92, &[1_000_000_000]);
        let gas = 100_000u64 * 40;
        let call = || {
            token
                .transfer_output(H160::from([0x11; 20]), U256::from(1u64), 100_000, 40)
                .unwrap()
        };
        // The second listing, the check of the first send, is empty; the others are served by the stub.
        let listings = Arc::new(AtomicUsize::new(0));
        let seen = listings.clone();
        ElectrumClient::list_unspent_with_p2pk.mock_safe(move |client, address, p2pk_script| {
            match seen.fetch_add(1, AtomicOrdering::SeqCst) {
                1 => MockResult::Return(Box::new(futures01::future::ok(Vec::new()))),
                _ => MockResult::Continue((client, address, p2pk_script)),
            }
        });
        server.set_error_times(BROADCAST, "66: insufficient fee", 1);
        token.send_contract_calls(vec![call()]).await.unwrap_err();
        assert_eq!(broadcast_txs(&server).len(), 1, "the input is gone");
        assert_eq!(listings.load(AtomicOrdering::SeqCst), 2, "the check asked the server");

        server.set_error_times(BROADCAST, "66: insufficient fee", 2);
        token.send_contract_calls(vec![call()]).await.unwrap();

        let txs = broadcast_txs(&server).split_off(1);
        assert_eq!(txs.len(), 3, "exactly three broadcasts");
        let per_kilobyte_part =
            |tx: &UtxoTx| 1_000_000_000 - tx.outputs.iter().map(|output| output.value).sum::<u64>() - gas;
        let paid: Vec<u64> = txs.iter().map(per_kilobyte_part).collect();
        assert!(paid[0] < 1_000 && paid[1] >= 1_000 && paid[1] < paid[2], "{paid:?}");
        // Floors aside, the last one is at ten times the rate of the first.
        assert_eq!(paid[2] / 10, paid[0], "{paid:?}");
    });
}

/// Items 3 and 4: the withdraw of a token and a delegation of QTUM note a pending entry; the broadcast of exactly
/// their bytes through `send_raw_tx` of either coin is promoted into the one record. A refused broadcast promotes
/// nothing. Two withdraws built before either is broadcast select the same input; the second one's broadcast is
/// refused by the backend and enters nothing (pinned).
#[test]
fn t38_6_4q_4_withdraws_and_delegations_are_promoted_by_either_coins_send_raw_tx_and_a_refusal_enters_nothing() {
    block_on(async {
        let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let env = family_env();
        let server = family_stub().await;
        server.set_result(GET_HISTORY, json!([]));
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        let funding = fund(&server, &script_of(qtum.as_ref()), 90, &[1_000_000_000]);
        let token_withdraw = || async {
            let request = WithdrawRequest {
                coin: TICKER.to_owned(),
                from: None,
                to: token.my_address().unwrap(),
                amount: BigDecimal::from_str("0.000001").unwrap(),
                max: false,
                fee: None,
                memo: None,
                expiration_seconds: None,
                fee_method: None,
                gasless: None,
            };
            token.withdraw(request).compat().await.unwrap()
        };
        let spends_only_the_funding_output = |details: &crate::TransactionDetails| {
            let tx: UtxoTx = deserialize(details.tx_hex.0.as_slice()).unwrap();
            assert_eq!(inputs_of(&tx), [outpoint(&funding, 0)]);
            tx
        };
        let only_outputs_of = |listed: &[(String, u32)], tx: &UtxoTx| {
            assert!(!listed.is_empty());
            assert!(listed.iter().all(|(hash, _)| *hash == txid_of(tx)), "{listed:?}");
        };

        // A token withdraw: pending, hides nothing; promoted by the token's own `send_raw_tx`.
        let details = token_withdraw().await;
        let tx = spends_only_the_funding_output(&details);
        assert_eq!(listed_outpoints(&qtum).await, [outpoint(&funding, 0)]);
        token
            .send_raw_tx(&hex::encode(&details.tx_hex.0))
            .compat()
            .await
            .unwrap();
        only_outputs_of(&listed_outpoints(&qtum).await, &tx);
        drop((tx, details));

        // A delegation (a QTUM build): its bytes broadcast through the token's `send_raw_tx` are promoted too. Every
        // earlier entry is gone: a new environment of the same shape.
        let env = family_env();
        let server = family_stub().await;
        server.set_result(GET_HISTORY, json!([]));
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        let funding = fund(&server, &script_of(qtum.as_ref()), 89, &[1_000_000_000]);
        let details = {
            let request = QtumDelegationRequest {
                address: "qcyBHeSct7Wr4mAw18iuQ1zW5mMFYmtmBE".to_owned(),
                fee: Some(10),
            };
            qtum.add_delegation(request).compat().await.unwrap()
        };
        let tx: UtxoTx = deserialize(details.tx_hex.0.as_slice()).unwrap();
        assert_eq!(inputs_of(&tx), [outpoint(&funding, 0)]);
        assert_eq!(listed_outpoints(&token).await, [outpoint(&funding, 0)]);
        // A refused broadcast promotes nothing.
        server.set_error(BROADCAST, "stub refuses the broadcast");
        assert!(token
            .send_raw_tx(&hex::encode(&details.tx_hex.0))
            .compat()
            .await
            .is_err());
        assert_eq!(listed_outpoints(&token).await, [outpoint(&funding, 0)]);
        server.clear_error(BROADCAST);
        token
            .send_raw_tx(&hex::encode(&details.tx_hex.0))
            .compat()
            .await
            .unwrap();
        only_outputs_of(&listed_outpoints(&qtum).await, &tx);

        // Two withdraws built before either is broadcast select the same input.
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        let funding = fund(&server, &script_of(qtum.as_ref()), 88, &[1_000_000_000]);
        let first = {
            let request = WithdrawRequest {
                coin: TICKER.to_owned(),
                from: None,
                to: token.my_address().unwrap(),
                amount: BigDecimal::from_str("0.000001").unwrap(),
                max: false,
                fee: None,
                memo: None,
                expiration_seconds: None,
                fee_method: None,
                gasless: None,
            };
            token.withdraw(request).compat().await.unwrap()
        };
        let second = {
            let request = WithdrawRequest {
                coin: QTUM_TICKER.to_owned(),
                from: None,
                to: qtum.my_address().unwrap(),
                amount: BigDecimal::from_str("0.1").unwrap(),
                max: false,
                fee: None,
                memo: None,
                expiration_seconds: None,
                fee_method: None,
                gasless: None,
            };
            qtum.withdraw(request).compat().await.unwrap()
        };
        let first_tx: UtxoTx = deserialize(first.tx_hex.0.as_slice()).unwrap();
        let second_tx: UtxoTx = deserialize(second.tx_hex.0.as_slice()).unwrap();
        assert_eq!(inputs_of(&first_tx), [outpoint(&funding, 0)]);
        assert_eq!(inputs_of(&second_tx), [outpoint(&funding, 0)]);
        // The first is accepted; the backend refuses the second, which spends the same input, and nothing is entered
        // for it: the listing still offers the first's outputs only.
        qtum.send_raw_tx(&hex::encode(&first.tx_hex.0)).compat().await.unwrap();
        server.set_error(BROADCAST, "stub: input already spent");
        assert!(token
            .send_raw_tx(&hex::encode(&second.tx_hex.0))
            .compat()
            .await
            .is_err());
        only_outputs_of(&listed_outpoints(&qtum).await, &first_tx);
    });
}

/// Item 2 (D38.6.4Q.4 status note), lifetime: the record ends with its last holder and starts empty again; disabling
/// one instance leaves the record to the others.
#[test]
fn t38_6_4q_4_the_record_lives_until_the_last_instance_is_disabled_and_starts_empty_again() {
    block_on(async {
        let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let token_a = init_token_named(&env, TICKER, &[&server], false).await;
        let token_b = init_token_named(&env, TOKEN_B_TICKER, &[&server], false).await;
        let funding = fund(&server, &script_of(qtum.as_ref()), 87, &[1_000_000_000]);
        let live = || CoinsContext::from_ctx(&env.ctx).unwrap().spent_records.live_records();
        assert_eq!(live(), 1);

        // A spend of token A enters the one record.
        let call = token_a
            .transfer_output(H160::from([0x11; 20]), U256::from(1u64), 100_000, 40)
            .unwrap();
        token_a.send_contract_calls(vec![call]).await.unwrap();
        let sent = broadcast_txs(&server).pop().unwrap();
        drop((token_a, qtum));
        disable_coin(&env.ctx, TICKER).await.unwrap();
        disable_coin(&env.ctx, QTUM_TICKER).await.unwrap();
        // Token B is left holding it: still one record, with the entry.
        assert_eq!(live(), 1);
        let listed = listed_outpoints(&token_b).await;
        assert!(listed.iter().all(|(hash, _)| *hash == txid_of(&sent)) && !listed.is_empty());

        // The last instance's disable ends the record; enabling again starts one that knows nothing.
        drop(token_b);
        disable_coin(&env.ctx, TOKEN_B_TICKER).await.unwrap();
        wait_until("the record to end", 10., || live() == 0).await;
        let again = init_qtum(&env, &[&server]).await;
        assert_eq!(live(), 1);
        assert_eq!(listed_outpoints(&again).await, [outpoint(&funding, 0)]);
    });
}

// ---- T38.6.4Q.11: the process-wide lock ----

#[test]
fn t38_6_4q_11_a_withdraw_of_another_coin_does_not_wait_for_the_pending_broadcast_of_a_token() {
    block_on(async {
        let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let env = family_env();
        let token_server = family_stub().await;
        let doc_server = family_stub().await;
        let token = init_token_named(&env, TICKER, &[&token_server], false).await;
        let doc = init_doc(&env, &[&doc_server]).await;
        let _funding = fund(&token_server, &script_of(token.as_ref()), 98, &[1_000_000_000]);
        let _doc_funding = fund(&doc_server, &script_of(doc.as_ref()), 97, &[1_000_000_000]);
        let delay = Duration::from_millis(2_000);
        token_server.set_reply_delay(BROADCAST, delay);

        let token_send = async {
            let call = token
                .transfer_output(H160::from([0x11; 20]), U256::from(1u64), 100_000, 40)
                .unwrap();
            let outcome = token.send_contract_calls(vec![call]).await;
            (outcome.is_ok(), std::time::Instant::now())
        };
        let doc_withdraw = async {
            // The token's broadcast is on the wire (its answer is delayed).
            wait_until("the token's broadcast", 10., || token_server.requests(BROADCAST) == 1).await;
            let started = std::time::Instant::now();
            let request = WithdrawRequest {
                coin: DOC_TICKER.to_owned(),
                from: None,
                to: doc.my_address().unwrap(),
                amount: BigDecimal::from_str("0.1").unwrap(),
                max: false,
                fee: None,
                memo: None,
                expiration_seconds: None,
                fee_method: None,
                gasless: None,
            };
            let outcome = doc.withdraw(request).compat().await;
            (outcome.is_ok(), started, std::time::Instant::now())
        };
        let ((token_ok, token_done), (withdraw_ok, withdraw_started, withdraw_done)) =
            futures::join!(token_send, doc_withdraw);
        assert!(token_ok && withdraw_ok);
        // The token no longer takes the process-wide lock (D38.6.4Q.4 status note, item 4): the withdraw of another
        // coin, served by another stub, returns while the token's broadcast is still unanswered.
        assert!(withdraw_done < token_done);
        assert!(withdraw_done.duration_since(withdraw_started) < delay - Duration::from_millis(600));
        // The withdraw did not broadcast anything, and the second stub saw its listing.
        assert_eq!(doc_server.requests(BROADCAST), 0);
        assert!(doc_server.requests(LIST_UNSPENT) >= 1);
    });
}

// ---- T38.6.4Q.9: delegation ----

/// The delegation contract of the Qtum network and the topics of its two events (as the delegation code spells them).
const QTUM_DELEGATE_CONTRACT: &str = "0000000000000000000000000000000000000086";
const QTUM_ADD_DELEGATION_TOPIC: &str = "a23803f3b2b56e71f2921c22b23c32ef596a439dbe03f7250e6b58a30eb910b5";
const QTUM_REMOVE_DELEGATION_TOPIC: &str = "7fe28d2d0b16cf95b5ea93f4305f89133b3892543e616381a1336fc1e7a01fa0";
const STAKER_HEX: &str = "6d9d2b554d768232320587df75c4338ecc8bf37d";

/// The three requests of the delegation status check, keyed by their parameters, for a wallet that added one delegation
/// and removed none: `(add history params, remove history params, receipt params)`.
fn serve_one_delegation(server: &StubServer, qtum: &QtumCoin) -> (Json, Json, Json) {
    let wallet = qtum.my_addr_as_contract_addr().unwrap();
    let wallet = json::to_value(contract_addr_into_rpc_format(&wallet)).unwrap();
    let delegate_contract = json::to_value(contract_addr_into_rpc_format(
        &H160::from_str(QTUM_DELEGATE_CONTRACT).unwrap(),
    ))
    .unwrap();
    let add = json!([wallet, delegate_contract, QTUM_ADD_DELEGATION_TOPIC]);
    let remove = json!([wallet, delegate_contract, QTUM_REMOVE_DELEGATION_TOPIC]);
    let mut add_tx = UtxoTx::default();
    add_tx.lock_time = 77;
    let receipt_log = json!({
        "address": QTUM_DELEGATE_CONTRACT,
        "topics": [QTUM_ADD_DELEGATION_TOPIC, format!("{:0>64}", STAKER_HEX), format!("{:0>64}", "11")],
        "data": "00",
    });
    server.set_params_result(
        GET_HISTORY,
        add.clone(),
        json!([{"tx_hash": txid_of(&add_tx), "height": 10, "log_index": 0}]),
    );
    server.set_params_result(GET_HISTORY, remove.clone(), json!([]));
    let receipt = json!([txid_of(&add_tx)]);
    server.set_params_result(
        GET_RECEIPT,
        receipt.clone(),
        receipt_answer(&add_tx, 10, vec![receipt_log]),
    );
    (add, remove, receipt)
}

#[test]
fn t38_6_4q_9_delegation_status_check_asks_the_history_twice_and_the_receipt_once_and_an_error_answer_fails_it() {
    block_on(async {
        let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let _funding = fund(&server, &script_of(qtum.as_ref()), 96, &[15_000_000_000]);
        let (add, remove, receipt) = serve_one_delegation(&server, &qtum);

        // (a) The check succeeds: add history, remove history, then (more added than removed) the receipt.
        let infos = qtum.get_delegation_infos().compat().await.unwrap();
        let StakingInfosDetails::Qtum(details) = infos.staking_infos_details;
        assert!(details.am_i_staking);
        assert!(
            details.staker.is_some(),
            "the staker comes from the receipt's second topic"
        );
        // The listing of the unspents follows (the amount staked is read from it): 150 QTUM at or over the bound.
        assert_eq!(details.amount, BigDecimal::from_str("150").unwrap());
        assert_eq!(
            server
                .request_log()
                .into_iter()
                .filter(|(method, _)| matches!(method.as_str(), GET_HISTORY | GET_RECEIPT))
                .collect::<Vec<_>>(),
            [
                (GET_HISTORY.to_owned(), add.clone()),
                (GET_HISTORY.to_owned(), remove.clone()),
                (GET_RECEIPT.to_owned(), receipt.clone()),
            ]
        );

        // An error answer to any of the three fails the request (nothing is repeated and no other result is made up).
        let error = json!({"code": 3, "message": "stub delegation error"});
        for (method, params) in [(GET_HISTORY, &add), (GET_HISTORY, &remove), (GET_RECEIPT, &receipt)] {
            server.set_params_error(method, params.clone(), error.clone());
            let outcome = qtum.get_delegation_infos().compat().await;
            let message = outcome.err().map(|e| e.to_string()).unwrap_or_default();
            assert!(message.contains("stub delegation error"), "{method}: {message}");
            // Back to what it was.
            server.clear_params_rules(method);
            serve_one_delegation(&server, &qtum);
        }
        assert!(qtum.get_delegation_infos().compat().await.is_ok());
    });
}

#[test]
fn t38_6_4q_9_delegation_and_withdraw_from_one_address_list_one_after_the_other() {
    block_on(async {
        let _serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let env = family_env();
        let server = family_stub().await;
        server.set_result(GET_HISTORY, json!([]));
        let qtum = init_qtum(&env, &[&server]).await;
        let funding = fund(&server, &script_of(qtum.as_ref()), 95, &[1_000_000_000]);
        let listings = |server: &StubServer| server.request_messages().iter().filter(|m| is_listing(m)).count();
        let add_delegation = || async {
            let request = QtumDelegationRequest {
                address: "qcyBHeSct7Wr4mAw18iuQ1zW5mMFYmtmBE".to_owned(),
                fee: Some(10),
            };
            qtum.add_delegation(request).compat().await.map_err(|e| e.to_string())
        };
        let withdraw = || async {
            let request = WithdrawRequest {
                coin: QTUM_TICKER.to_owned(),
                from: None,
                to: qtum.my_address().unwrap(),
                amount: BigDecimal::from_str("0.1").unwrap(),
                max: false,
                fee: None,
                memo: None,
                expiration_seconds: None,
                fee_method: None,
                gasless: None,
            };
            qtum.withdraw(request).compat().await.map_err(|e| e.to_string())
        };

        // Alone, without a delay: how many listings (messages with a `listunspent`) each build makes.
        let before = listings(&server);
        withdraw().await.unwrap();
        let withdraw_listings = listings(&server) - before;
        let before = listings(&server);
        add_delegation().await.unwrap();
        let delegation_listings = listings(&server) - before;
        eprintln!(
            "Q9b observed: alone, a withdraw lists {withdraw_listings} time(s), a delegation {delegation_listings}"
        );
        assert!(withdraw_listings >= 1 && delegation_listings >= 1);

        // Together, with every listing delayed: the first listing is the only one for as long as it takes, and the
        // builds as a whole take as long as all their listings one after the other.
        let delay = Duration::from_millis(1_500);
        server.set_reply_delay(LIST_UNSPENT, delay);
        let before = listings(&server);
        let started = std::time::Instant::now();
        let watch = async {
            Timer::sleep(0.75).await;
            listings(&server) - before
        };
        let (((delegation, _), (withdraw, _)), listings_halfway) = futures::join!(
            futures::future::join(async { (add_delegation().await, std::time::Instant::now()) }, async {
                (withdraw().await, std::time::Instant::now())
            }),
            watch
        );
        let elapsed = started.elapsed().as_secs_f64();
        let listings_in_all = listings(&server) - before;
        eprintln!(
            "Q9b observed: together, {listings_halfway} listing(s) at 0.75 s, {listings_in_all} in all, {elapsed:.1} s"
        );
        let (delegation, withdraw) = (delegation.unwrap(), withdraw.unwrap());
        // Both builds send their listing request at once: the guard of the one shared record of the address
        // (D38.6.4Q.4 status note, item 4) is taken when the answer arrives, as it always was (the listing is read
        // first and then filtered through the record under the guard). From there the builds are one after the other:
        // the second filters, signs and notes its pending entry after the first has done so. A pending entry hides no
        // input, so both still spend the one funding output.
        assert_eq!(listings_halfway, 2);
        assert_eq!(listings_in_all, withdraw_listings + delegation_listings);
        let _ = elapsed;
        // Neither build broadcasts: both spend the one funding output.
        assert_eq!(server.requests(BROADCAST), 0);
        let delegation_tx: UtxoTx = deserialize(delegation.tx_hex.0.as_slice()).unwrap();
        let withdraw_tx: UtxoTx = deserialize(withdraw.tx_hex.0.as_slice()).unwrap();
        assert_eq!(inputs_of(&delegation_tx), [outpoint(&funding, 0)]);
        assert_eq!(inputs_of(&withdraw_tx), [outpoint(&funding, 0)]);
    });
}

/// Whether a message the stub received lists unspent outputs.
fn is_listing(message: &Json) -> bool {
    let lists = |request: &Json| request["method"] == json!(LIST_UNSPENT);
    match message {
        Json::Array(batch) => batch.iter().any(lists),
        single => lists(single),
    }
}

/// The call the balance stream of `mm2_main` makes for a token (`qrc20_subscription_target` and
/// `blockchain_contract_event_subscribe`), made here on the token's client: the wallet's contract-format address, the
/// token contract and the `Transfer` topic. The stream itself (the enabling of it) is not covered here.
///
/// D38.6.4Q.3 status note: an answered subscription is remembered and placed again, once, over the newly maintained
/// session after a disconnect (before the decision nothing was placed again). An error answer to it, or no answer,
/// leaves activation, balance and history working and is not repeated.
#[test]
fn t38_6_4q_7_contract_event_subscription_of_the_balance_stream_leaves_the_rest_working_and_is_placed_again_once() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        let client = electrum_client_of(&token);
        let address = contract_addr_into_rpc_format(&token.my_addr_as_contract_addr().unwrap());
        let contract = contract_addr_into_rpc_format(&token.contract_address);
        let wanted = json!([
            json::to_value(&address).unwrap(),
            json::to_value(&contract).unwrap(),
            QRC20_TRANSFER_TOPIC
        ]);
        let subscribe = || {
            client
                .blockchain_contract_event_subscribe(
                    token.utxo.electrum_owner,
                    &address,
                    &contract,
                    QRC20_TRANSFER_TOPIC,
                )
                .compat()
        };

        // An error answer: the request fails (an error answer to this method is final, as before), and balance and
        // history keep working. A failed subscription is not remembered.
        server.set_error(EVENT_SUBSCRIBE, "stub subscribe error");
        let error = subscribe().await.unwrap_err().to_string();
        assert!(error.contains("stub subscribe error"), "{error}");
        assert_eq!(server.request_params(EVENT_SUBSCRIBE), [wanted.clone()]);
        assert_eq!(token.my_balance().compat().await.unwrap().spendable, balance_of(1_000));
        server.set_result(GET_HISTORY, json!([]));
        assert!(matches!(
            token.request_tx_history(env.ctx.metrics.clone()).await,
            RequestTxHistoryResult::Ok(..)
        ));
        server.kill_connections();
        wait_until("the client to reconnect", 60., || {
            server.accepted() >= 2 && server.open_connections() == 1
        })
        .await;
        Timer::sleep(2.).await;
        assert_eq!(
            server.requests(EVENT_SUBSCRIBE),
            1,
            "nothing was remembered, nothing is placed again"
        );

        // No answer at all: the request stays pending, and balance and history keep working meanwhile.
        server.clear_error(EVENT_SUBSCRIBE);
        server.set_reply_delay(EVENT_SUBSCRIBE, Duration::from_secs(3_600));
        let pending = futures::future::select(Box::pin(subscribe()), Box::pin(Timer::sleep(1.5)));
        let rest = async {
            Timer::sleep(0.3).await;
            assert_eq!(token.my_balance().compat().await.unwrap().spendable, balance_of(1_000));
            assert!(matches!(
                token.request_tx_history(env.ctx.metrics.clone()).await,
                RequestTxHistoryResult::Ok(..)
            ));
        };
        let (outcome, ()) = futures::join!(pending, rest);
        assert!(matches!(outcome, futures::future::Either::Right(_)), "no answer came");
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 2);
        // A caller that gives up drops its request: the abandoned request ends there, and the next request of the same
        // owner for the same key is sent (while it is in flight it would block it, P8).
        drop(outcome);

        // An answer: the request succeeds and the subscription is remembered.
        server.set_reply_delay(EVENT_SUBSCRIBE, Duration::ZERO);
        subscribe().await.unwrap();
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 3);

        // After a disconnect the newly maintained session gets it again, exactly once, with the same parameters.
        let accepted = server.accepted();
        server.kill_connections();
        wait_until("the client to reconnect", 60., || {
            server.accepted() > accepted && server.open_connections() == 1
        })
        .await;
        wait_until("the subscription to arrive again", 10., || {
            server.requests(EVENT_SUBSCRIBE) == 4
        })
        .await;
        assert_eq!(server.request_params(EVENT_SUBSCRIBE).last().unwrap(), &wanted);
        assert_eq!(token.my_balance().compat().await.unwrap().spendable, balance_of(1_000));
        Timer::sleep(3.).await;
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 4, "placed again once, not in a loop");

        // The server now refuses it: after the next disconnect it is asked once more, the error changes nothing else
        // (activation, balance and history work) and it is not asked again in a loop.
        server.set_error(EVENT_SUBSCRIBE, "stub subscribe error");
        let accepted = server.accepted();
        server.kill_connections();
        wait_until("the client to reconnect again", 60., || {
            server.accepted() > accepted && server.open_connections() == 1
        })
        .await;
        wait_until("the refused subscription to be asked", 10., || {
            server.requests(EVENT_SUBSCRIBE) == 5
        })
        .await;
        assert_eq!(token.my_balance().compat().await.unwrap().spendable, balance_of(1_000));
        assert!(matches!(
            token.request_tx_history(env.ctx.metrics.clone()).await,
            RequestTxHistoryResult::Ok(..)
        ));
        Timer::sleep(3.).await;
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 5, "an error answer is not repeated");
        assert!(is_registered(&env).await);
    });
}

// ---- D38.6.4Q.1 status note: the shared client, the history collector's classification, the subscriptions ----

/// D38.6.4Q.1 status note, item 5: the shared client goes by the platform ticker, and the all-error classification of the
/// history collector (the amendment after R38.6.4Q.6, "Counting") follows the client's name, so that a token on a
/// shared client ends its collector after three all-error passes with the named sync-status error, as before.
#[test]
fn t38_6_4q_6_three_all_error_passes_end_the_collector_on_a_shared_client_named_after_the_platform() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        server.set_error(GET_HISTORY, "stub history error");
        let qtum = init_qtum(&env, &[&server]).await;
        let coin = init_token_named(&env, TICKER, &[&server], false).await;
        let client = electrum_client_of(&coin);
        assert!(same_client(&client, &qtum_client_of(&qtum)));
        assert_eq!(
            crate::utxo::rpc_clients::UtxoJsonRpcClientInfo::coin_name(&client),
            QTUM_TICKER
        );
        wait_maintained(&coin, 1).await;

        // The pool's failure names the platform, and the classification follows it.
        let (outcome, kind) = coin.request_tx_history_counted(env.ctx.metrics.clone()).await;
        let RequestTxHistoryResult::Retry { error } = outcome else {
            panic!("an error answer is a retry")
        };
        assert!(
            error.contains(&format!("{QTUM_TICKER}: every Electrum server tried")),
            "{error}"
        );
        assert_eq!(kind, HistoryPassKind::EveryServerAnsweredAnError);
        let asked = server.requests(GET_HISTORY);

        let ended = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let collector = coin.clone();
            let ctx = env.ctx.clone();
            let ended = ended.clone();
            common::executor::spawn(async move {
                collector.history_loop(ctx).await;
                ended.store(true, AtomicOrdering::SeqCst);
            });
        }
        // Pass one, a 10 s backoff, pass two, a 20 s backoff, pass three.
        wait_until("the collector to end", 45., || ended.load(AtomicOrdering::SeqCst)).await;
        let HistorySyncState::Error(error) = coin.history_sync_status() else {
            panic!("the history state is an error")
        };
        assert_eq!(error["code"], json!(HISTORY_NO_SERVER_ANSWERS_ERR_CODE));
        assert_eq!(server.requests(GET_HISTORY), asked + 3);
        // The balance still answers over the shared session.
        assert_eq!(coin.my_balance().compat().await.unwrap().spendable, balance_of(1_000));
        assert_eq!((server.open_connections(), server.accepted()), (1, 1));
    });
}

/// D38.6.4Q.1 status note, item 6: on the disable of QTUM its script-hash subscriptions leave the shared client, unless
/// another instance remembers the same one; the others are placed again after a reconnect, QTUM's own are not. A
/// subscription that an instance placed already is not placed twice.
#[test]
fn t38_6_4q_1_after_qtum_is_disabled_its_script_hash_subscription_is_not_placed_again_while_a_token_keeps_the_client() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        wait_until("the session", 10., || server.open_connections() == 1).await;
        let client = electrum_client_of(&token);
        let (qtum_owner, token_owner) = (
            AsRef::<UtxoCoinFields>::as_ref(&qtum).electrum_owner,
            token.utxo.electrum_owner,
        );
        assert_ne!(qtum_owner, token_owner);

        // QTUM alone remembers the first hash; QTUM and the token remember the second.
        client
            .subscribe_scripthash(qtum_owner, "aa11".to_owned())
            .await
            .unwrap();
        client
            .subscribe_scripthash(qtum_owner, "bb22".to_owned())
            .await
            .unwrap();
        client
            .subscribe_scripthash(token_owner, "bb22".to_owned())
            .await
            .unwrap();
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 3);
        // Placed by the same instance again: nothing is sent.
        client
            .subscribe_scripthash(qtum_owner, "aa11".to_owned())
            .await
            .unwrap();
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 3);

        // With both instances active a reconnect places both hashes again.
        let placed_before = server.request_params(SCRIPTHASH_SUBSCRIBE).len();
        reconnect_all(&server).await;
        wait_until("both hashes placed again", 10., || {
            server.request_params(SCRIPTHASH_SUBSCRIBE).len() >= placed_before + 2
        })
        .await;
        let placed_again = server.request_params(SCRIPTHASH_SUBSCRIBE)[placed_before..].to_vec();
        assert!(placed_again.contains(&json!(["aa11"])), "{placed_again:?}");
        assert!(placed_again.contains(&json!(["bb22"])), "{placed_again:?}");

        // QTUM is disabled; the token keeps the client. The next reconnect places the shared hash alone.
        drop(qtum);
        disable_coin(&env.ctx, QTUM_TICKER).await.unwrap();
        assert_eq!(client.script_hash_owners("aa11"), None);
        assert_eq!(
            client.script_hash_owners("bb22"),
            Some(std::collections::HashSet::from([token_owner]))
        );
        Timer::sleep(1.).await;
        let placed_before = server.request_params(SCRIPTHASH_SUBSCRIBE).len();
        reconnect_all(&server).await;
        wait_until("the shared hash placed again", 10., || {
            server.request_params(SCRIPTHASH_SUBSCRIBE).len() > placed_before
        })
        .await;
        Timer::sleep(2.).await;
        let placed_again = server.request_params(SCRIPTHASH_SUBSCRIBE)[placed_before..].to_vec();
        assert!(!placed_again.is_empty());
        assert!(
            placed_again.iter().all(|params| params == &json!(["bb22"])),
            "{placed_again:?}"
        );
        assert_eq!(token.my_balance().compat().await.unwrap().spendable, balance_of(1_000));
    });
}

/// D38.6.4Q.1 status note, item 6, on the forced removal of CRD ch.43 R43.1E.5 item 4: QTUM and its QRC20 dependent,
/// removed in one step, both forget their Electrum subscriptions, as each does through a single `disable_coin`.
#[test]
fn t38_6_4q_1_the_forced_removal_of_qtum_with_a_token_makes_both_forget_their_subscriptions() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        wait_until("the session", 10., || server.open_connections() == 1).await;
        let client = electrum_client_of(&token);
        let (qtum_owner, token_owner) = (
            AsRef::<UtxoCoinFields>::as_ref(&qtum).electrum_owner,
            token.utxo.electrum_owner,
        );
        let address = contract_addr_into_rpc_format(&token.my_addr_as_contract_addr().unwrap());
        let contract = contract_addr_into_rpc_format(&token.contract_address);

        // QTUM alone remembers the first hash, the token alone the third; both remember the second, and the token a
        // contract event.
        client
            .subscribe_scripthash(qtum_owner, "aa11".to_owned())
            .await
            .unwrap();
        client
            .subscribe_scripthash(qtum_owner, "bb22".to_owned())
            .await
            .unwrap();
        client
            .subscribe_scripthash(token_owner, "bb22".to_owned())
            .await
            .unwrap();
        client
            .subscribe_scripthash(token_owner, "cc33".to_owned())
            .await
            .unwrap();
        client
            .blockchain_contract_event_subscribe(token_owner, &address, &contract, QRC20_TRANSFER_TOPIC)
            .compat()
            .await
            .unwrap();
        assert_eq!(client.contract_event_subscriptions(), 1);

        // The token is a dependent of QTUM, as a token of the platform-with-tokens activation is.
        let coins_ctx = CoinsContext::from_ctx(&env.ctx).unwrap();
        {
            let mut coins = coins_ctx.coins.lock().await;
            let (registered, _) = coins.remove(TICKER).expect("the token is registered");
            coins.insert_dependent(QTUM_TICKER, TICKER.to_owned(), registered);
        }
        drop((qtum, token));

        let removed = disable_platform_with_dependents(&env.ctx, QTUM_TICKER).await.unwrap();
        assert_eq!(removed, vec![TICKER.to_owned(), QTUM_TICKER.to_owned()]);
        for hash in ["aa11", "bb22", "cc33"] {
            assert_eq!(client.script_hash_owners(hash), None, "{hash}");
        }
        assert_eq!(client.contract_event_subscriptions(), 0);
    });
}

/// D38.6.4Q.1 status note, item 6, for the contract-event subscriptions: one that two token instances remember
/// survives the disable of one of them, and is forgotten with the last one's. A subscription that an instance placed
/// already is not placed twice.
#[test]
fn t38_6_4q_1_a_contract_event_subscription_remembered_by_two_tokens_survives_the_disable_of_one() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        // QTUM keeps the client while the tokens come and go.
        let _qtum = init_qtum(&env, &[&server]).await;
        let token_a = init_token_named(&env, TICKER, &[&server], false).await;
        let token_b = init_token_named(&env, TOKEN_B_TICKER, &[&server], false).await;
        wait_until("the session", 10., || server.open_connections() == 1).await;
        let client = electrum_client_of(&token_a);
        let address = contract_addr_into_rpc_format(&token_a.my_addr_as_contract_addr().unwrap());
        let contract = contract_addr_into_rpc_format(&token_a.contract_address);
        let (owner_a, owner_b) = (token_a.utxo.electrum_owner, token_b.utxo.electrum_owner);
        drop((token_a, token_b));
        let subscribe = |owner| {
            client
                .blockchain_contract_event_subscribe(owner, &address, &contract, QRC20_TRANSFER_TOPIC)
                .compat()
        };

        subscribe(owner_a).await.unwrap();
        subscribe(owner_b).await.unwrap();
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 2);
        // Placed by the same instance again: nothing is sent.
        subscribe(owner_a).await.unwrap();
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 2);
        assert_eq!(client.contract_event_subscriptions(), 1);

        // Token A is disabled: token B still remembers the subscription, so a reconnect places it again.
        disable_coin(&env.ctx, TICKER).await.unwrap();
        reconnect_all(&server).await;
        wait_until("the subscription placed again", 10., || {
            server.requests(EVENT_SUBSCRIBE) == 3
        })
        .await;
        Timer::sleep(2.).await;
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 3);
        assert_eq!(client.contract_event_subscriptions(), 1);

        // Token B is disabled too: nothing remembers it, and a reconnect does not place it again.
        disable_coin(&env.ctx, TOKEN_B_TICKER).await.unwrap();
        assert_eq!(client.contract_event_subscriptions(), 0);
        reconnect_all(&server).await;
        Timer::sleep(3.).await;
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 3);
    });
}

// ---- P8: what a removed instance's streamer and a failed placement leave on the shared client ----
//
// The balance streamer lives in `mm2_main` and cannot be started from here. These tests make the calls its set-up makes
// on the shared client (`subscribe_scripthash` for QTUM, `blockchain_contract_event_subscribe` for a token, and the
// `watch_scripthash` wake registration), keep the removed coin's handle alive as the streamer does until it has seen
// its shutdown, and read its balance as the streamer's next pass does.
//
// The observables: `script_hash_owners` and `contract_event_subscriptions` (test-only accessors of the client's
// remembered subscriptions) and the stub's request counters.

/// The `address`, `contract` and `topic` a token's balance stream subscribes to.
fn event_arguments(token: &Qrc20Coin) -> (rpc::v1::types::H160, rpc::v1::types::H160) {
    (
        contract_addr_into_rpc_format(&token.my_addr_as_contract_addr().unwrap()),
        contract_addr_into_rpc_format(&token.contract_address),
    )
}

/// Waits for a wake signal that a notification delivered to a watcher of `watch_scripthash`.
async fn woken(wake_rx: &mut futures::channel::mpsc::UnboundedReceiver<String>) {
    use futures::StreamExt;
    let wake = Box::pin(wake_rx.next());
    match futures::future::select(wake, Box::pin(Timer::sleep(10.))).await {
        futures::future::Either::Left((Some(_), _)) => (),
        _ => panic!("no notification woke the watcher"),
    }
}

/// QTUM and a token are active on one client, both with a streamer that has made its set-up subscriptions; then one of
/// them is removed. Afterwards the removed coin's streamer makes its next pass (a balance read) and a notification for
/// every watched script arrives. The client holds nothing of the removed owner, the other owner's subscriptions are
/// unchanged, and the stub receives no subscription request.
async fn streamers_after_the_removal_of(remove_qtum: bool) {
    let env = family_env();
    let server = family_stub().await;
    let qtum = init_qtum(&env, &[&server]).await;
    let token = init_token_named(&env, TICKER, &[&server], false).await;
    wait_until("the session", 10., || server.open_connections() == 1).await;
    let client = electrum_client_of(&token);
    let (qtum_owner, token_owner) = (
        AsRef::<UtxoCoinFields>::as_ref(&qtum).electrum_owner,
        token.utxo.electrum_owner,
    );
    let (address, contract) = event_arguments(&token);

    // The set-up of QTUM's streamer: its script hashes. The set-up of the token's streamer: the contract event. The
    // token's history collector would watch a script hash of the token as well.
    for hash in ["a8a1", "b8b2"] {
        client.subscribe_scripthash(qtum_owner, hash.to_owned()).await.unwrap();
    }
    client
        .subscribe_scripthash(token_owner, "b8b2".to_owned())
        .await
        .unwrap();
    client
        .subscribe_scripthash(token_owner, "c8c3".to_owned())
        .await
        .unwrap();
    client
        .blockchain_contract_event_subscribe(token_owner, &address, &contract, QRC20_TRANSFER_TOPIC)
        .compat()
        .await
        .unwrap();
    let (wake_tx, mut wake_rx) = futures::channel::mpsc::unbounded::<String>();
    for hash in ["a8a1", "b8b2", "c8c3"] {
        crate::utxo::rpc_clients::watch_scripthash(hash.to_owned(), wake_tx.clone());
    }
    let owners = |hash: &str| client.script_hash_owners(hash);
    let set = |owners: &[crate::utxo::rpc_clients::ElectrumOwner]| {
        Some(owners.iter().copied().collect::<std::collections::HashSet<_>>())
    };

    // The removal; the streamer of the removed coin still holds the coin.
    let (kept_owner, removed_owner) = if remove_qtum {
        (token_owner, qtum_owner)
    } else {
        (qtum_owner, token_owner)
    };
    let removed = if remove_qtum { QTUM_TICKER } else { TICKER };
    disable_coin(&env.ctx, removed).await.unwrap();
    let (subscribes, events) = (server.requests(SCRIPTHASH_SUBSCRIBE), server.requests(EVENT_SUBSCRIBE));
    let expected = |hash: &str| {
        let remembered_by_kept = match hash {
            "a8a1" => qtum_owner == kept_owner,
            "c8c3" => token_owner == kept_owner,
            _ => true,
        };
        remembered_by_kept.then_some(kept_owner)
    };
    let check = || {
        for hash in ["a8a1", "b8b2", "c8c3"] {
            assert_eq!(owners(hash), expected(hash).and_then(|o| set(&[o])), "{hash}");
        }
        // The token's contract event stays with the token.
        assert_eq!(client.contract_event_subscriptions(), usize::from(remove_qtum));
    };
    check();

    // The next pass of the removed coin's streamer, and a notification for every script and the event, as the server
    // sends them to whoever watches.
    let _ = completes_within("the removed coin's balance read", 15., async {
        if remove_qtum {
            qtum.my_balance().compat().await.map(|_| ())
        } else {
            token.my_balance().compat().await.map(|_| ())
        }
    })
    .await;
    for hash in ["a8a1", "b8b2", "c8c3"] {
        server.notify(SCRIPTHASH_SUBSCRIBE, json!([hash, "status"]));
    }
    server.notify(
        EVENT_SUBSCRIBE,
        json!([format!("{address:#x}"), format!("{contract:#x}"), QRC20_TRANSFER_TOPIC]),
    );
    woken(&mut wake_rx).await;
    Timer::sleep(2.).await;
    assert_eq!(
        server.requests(SCRIPTHASH_SUBSCRIBE),
        subscribes,
        "no new script-hash request"
    );
    assert_eq!(
        server.requests(EVENT_SUBSCRIBE),
        events,
        "no new contract-event request"
    );
    check();
    assert_ne!(removed_owner, kept_owner);

    // A reconnect places what the client still remembers, for the kept owner alone.
    let placed_before = server.request_params(SCRIPTHASH_SUBSCRIBE).len();
    reconnect_all(&server).await;
    Timer::sleep(3.).await;
    let placed_again = server.request_params(SCRIPTHASH_SUBSCRIBE)[placed_before..].to_vec();
    let mut wanted: Vec<Json> = ["a8a1", "b8b2", "c8c3"]
        .iter()
        .filter(|hash| expected(hash).is_some())
        .map(|hash| json!([hash]))
        .collect();
    let mut placed_sorted = placed_again.clone();
    wanted.sort_by_key(|v| v.to_string());
    placed_sorted.sort_by_key(|v| v.to_string());
    assert_eq!(placed_sorted, wanted, "{placed_again:?}");
    assert_eq!(
        server.requests(EVENT_SUBSCRIBE),
        events + usize::from(remove_qtum),
        "the contract event is placed again only while its token is active"
    );
    drop((qtum, token));
}

/// D38.6.4Q.1 status note, item 6 (P8 A): a token is disabled while its streamer still holds it. Its next pass and the
/// notifications that arrive afterwards add none of its subscriptions back; QTUM's are unchanged.
#[test]
fn t38_6_4q_1_the_streamer_of_a_disabled_token_adds_nothing_to_the_shared_client() {
    block_on(streamers_after_the_removal_of(false));
}

/// As above for QTUM removed while a token keeps the shared client.
#[test]
fn t38_6_4q_1_the_streamer_of_a_disabled_qtum_adds_nothing_to_the_shared_client() {
    block_on(streamers_after_the_removal_of(true));
}

/// D38.6.4Q.1 status note, item 6 (P8 A): a notification for a script the removed instance watched, arriving right
/// after its removal, wakes whoever still watches it and subscribes nothing: the removed owner does not come back.
#[test]
fn t38_6_4q_1_a_notification_right_after_the_removal_adds_nothing_back() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let _qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        wait_until("the session", 10., || server.open_connections() == 1).await;
        let client = electrum_client_of(&token);
        let token_owner = token.utxo.electrum_owner;
        let (address, contract) = event_arguments(&token);
        client
            .subscribe_scripthash(token_owner, "d8d4".to_owned())
            .await
            .unwrap();
        client
            .blockchain_contract_event_subscribe(token_owner, &address, &contract, QRC20_TRANSFER_TOPIC)
            .compat()
            .await
            .unwrap();
        let (wake_tx, mut wake_rx) = futures::channel::mpsc::unbounded::<String>();
        crate::utxo::rpc_clients::watch_scripthash("d8d4".to_owned(), wake_tx);

        disable_coin(&env.ctx, TICKER).await.unwrap();
        let (subscribes, events) = (server.requests(SCRIPTHASH_SUBSCRIBE), server.requests(EVENT_SUBSCRIBE));
        server.notify(SCRIPTHASH_SUBSCRIBE, json!(["d8d4", "status"]));
        woken(&mut wake_rx).await;
        Timer::sleep(2.).await;
        assert_eq!(client.script_hash_owners("d8d4"), None);
        assert_eq!(client.contract_event_subscriptions(), 0);
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), subscribes);
        assert_eq!(server.requests(EVENT_SUBSCRIBE), events);
        drop(token);
    });
}

/// D38.6.4Q.1 status note, item 6 (P8 A): a subscription that a streamer's set-up has sent and not yet seen answered
/// when its instance is removed. The set-up is not interrupted by the removal (the streamer sees its shutdown only
/// in its loop), so its answer arrives after the client forgot the owner. After the answer the client holds nothing of
/// the removed owner.
#[test]
fn t38_6_4q_1_a_subscription_in_flight_when_its_instance_is_removed_is_not_remembered() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let _qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        wait_until("the session", 10., || server.open_connections() == 1).await;
        let client = electrum_client_of(&token);
        let token_owner = token.utxo.electrum_owner;
        let (address, contract) = event_arguments(&token);

        server.set_reply_delay(SCRIPTHASH_SUBSCRIBE, Duration::from_secs(2));
        server.set_reply_delay(EVENT_SUBSCRIBE, Duration::from_secs(2));
        // Both requests are in flight when the removal runs.
        let hash_setup = async {
            client
                .subscribe_scripthash(token_owner, "e8e5".to_owned())
                .await
                .unwrap();
        };
        let event_setup = async {
            client
                .blockchain_contract_event_subscribe(token_owner, &address, &contract, QRC20_TRANSFER_TOPIC)
                .compat()
                .await
                .unwrap();
        };
        let removal = async {
            wait_until("both requests to be sent", 10., || {
                server.requests(SCRIPTHASH_SUBSCRIBE) == 1 && server.requests(EVENT_SUBSCRIBE) == 1
            })
            .await;
            disable_coin(&env.ctx, TICKER).await.unwrap();
        };
        futures::join!(hash_setup, event_setup, removal);
        Timer::sleep(1.).await;
        assert_eq!(
            client.script_hash_owners("e8e5"),
            None,
            "the removed owner came back with the answer"
        );
        assert_eq!(client.contract_event_subscriptions(), 0);
        drop(token);
    });
}

/// D38.6.4Q.3 status note and P8 B: a contract-event subscription whose first placement failed is not remembered, so a
/// later request of the same owner for the same key is sent to the server again and is placed.
#[test]
fn t38_6_4q_1_a_contract_event_subscription_that_failed_at_its_first_placement_is_sent_again() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        let client = electrum_client_of(&token);
        let owner = token.utxo.electrum_owner;
        let (address, contract) = event_arguments(&token);
        let subscribe = || {
            client
                .blockchain_contract_event_subscribe(owner, &address, &contract, QRC20_TRANSFER_TOPIC)
                .compat()
        };

        server.set_error(EVENT_SUBSCRIBE, "stub subscribe error");
        assert!(subscribe().await.is_err());
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 1);
        assert_eq!(client.contract_event_subscriptions(), 0);

        server.clear_error(EVENT_SUBSCRIBE);
        subscribe().await.unwrap();
        assert_eq!(
            server.requests(EVENT_SUBSCRIBE),
            2,
            "sent again, not answered as already subscribed"
        );
        assert_eq!(client.contract_event_subscriptions(), 1);
        // Now it is placed: a further request of the same owner sends nothing.
        subscribe().await.unwrap();
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 2);
        drop(token);
    });
}

/// The same for the script-hash subscription of a failed first placement (P8 B, as far as the stub lets it be seen).
#[test]
fn t38_6_4q_1_a_script_hash_subscription_that_failed_at_its_first_placement_is_sent_again() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let client = qtum_client_of(&qtum);
        let owner = AsRef::<UtxoCoinFields>::as_ref(&qtum).electrum_owner;

        server.set_error(SCRIPTHASH_SUBSCRIBE, "stub subscribe error");
        assert!(client.subscribe_scripthash(owner, "f8f6".to_owned()).await.is_err());
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 1);
        assert_eq!(client.script_hash_owners("f8f6"), None);

        server.clear_error(SCRIPTHASH_SUBSCRIBE);
        client.subscribe_scripthash(owner, "f8f6".to_owned()).await.unwrap();
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 2);
        client.subscribe_scripthash(owner, "f8f6".to_owned()).await.unwrap();
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 2);
    });
}

/// D38.6.4Q.3 status note item 2 and P8 B: the subscription was placed, a reconnect follows, and its placement over the
/// new session fails (an error answer). It is not asked again in a loop, but a later request of the same owner for the
/// same key is sent to the server again, because the server holds no such subscription for the new session.
#[test]
fn t38_6_4q_1_a_contract_event_subscription_whose_placement_failed_after_a_reconnect_is_sent_again() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        let client = electrum_client_of(&token);
        let owner = token.utxo.electrum_owner;
        let (address, contract) = event_arguments(&token);
        let subscribe = || {
            client
                .blockchain_contract_event_subscribe(owner, &address, &contract, QRC20_TRANSFER_TOPIC)
                .compat()
        };

        subscribe().await.unwrap();
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 1);

        // The reconnect: the placement over the new session is answered with an error.
        server.set_error(EVENT_SUBSCRIBE, "stub subscribe error");
        reconnect_all(&server).await;
        wait_until("the placement over the new session", 10., || {
            server.requests(EVENT_SUBSCRIBE) == 2
        })
        .await;
        Timer::sleep(2.).await;
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 2, "not asked again in a loop");

        // A later request of the same owner for the same key reaches the server.
        server.clear_error(EVENT_SUBSCRIBE);
        subscribe().await.unwrap();
        assert_eq!(
            server.requests(EVENT_SUBSCRIBE),
            3,
            "answered as already subscribed although the server holds no subscription"
        );
        drop(token);
    });
}

/// P8 B for a script hash: the placement over the new session after a reconnect fails, and the next request of the
/// same owner is sent and placed.
#[test]
fn t38_6_4q_1_a_script_hash_subscription_whose_placement_failed_after_a_reconnect_is_sent_again() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let client = qtum_client_of(&qtum);
        let owner = AsRef::<UtxoCoinFields>::as_ref(&qtum).electrum_owner;

        client.subscribe_scripthash(owner, "a9a1".to_owned()).await.unwrap();
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 1);

        // The error stays: the placement over the new session fails (the pool repeats a failed script-hash pass).
        server.set_error(SCRIPTHASH_SUBSCRIBE, "stub subscribe error");
        reconnect_all(&server).await;
        wait_until("the placement over the new session", 10., || {
            server.requests(SCRIPTHASH_SUBSCRIBE) >= 2
        })
        .await;

        // The request of the same owner is sent, not answered as already subscribed: it reaches the failing server
        // and fails with its answer. The owner stays remembered, so later reconnects place the hash again.
        let error = client.subscribe_scripthash(owner, "a9a1".to_owned()).await.unwrap_err();
        assert!(error.contains("stub subscribe error"), "{error}");
        assert!(client.script_hash_owners("a9a1").is_some());

        // Once the server answers, the next request places it, and the one after sends nothing.
        server.clear_error(SCRIPTHASH_SUBSCRIBE);
        Timer::sleep(3.).await;
        client.subscribe_scripthash(owner, "a9a1".to_owned()).await.unwrap();
        let placed = server.requests(SCRIPTHASH_SUBSCRIBE);
        client.subscribe_scripthash(owner, "a9a1".to_owned()).await.unwrap();
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), placed);
    });
}

/// The guard of D38.6.4Q.1 item 6 holds while a subscription is placed in the current session, also after a reconnect
/// whose placement succeeded: a request of the same owner sends nothing.
#[test]
fn t38_6_4q_1_a_subscription_placed_again_after_a_reconnect_is_not_sent_by_the_next_request() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        let client = electrum_client_of(&token);
        let owner = token.utxo.electrum_owner;
        let (address, contract) = event_arguments(&token);
        let subscribe = || {
            client
                .blockchain_contract_event_subscribe(owner, &address, &contract, QRC20_TRANSFER_TOPIC)
                .compat()
        };

        subscribe().await.unwrap();
        client.subscribe_scripthash(owner, "b9b2".to_owned()).await.unwrap();
        // The totals are exact: a pass of the pool sends nothing for a subscription that is placed over the current
        // session (status note of 2026-11-23, item 1), however late the pass over the first session comes.
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 1);
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 1);
        reconnect_all(&server).await;
        // The placement over the new session is waited for as the client records it: the client can record the
        // answer well after the stub received the request, and until then a request of the owner would be sent.
        wait_until("both placed over the new session", 60., || {
            client.script_hash_placed_in_this_session("b9b2") && client.contract_events_placed_in_this_session() == 1
        })
        .await;
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 2, "placed once over the new session");
        assert_eq!(
            server.requests(SCRIPTHASH_SUBSCRIBE),
            2,
            "placed once over the new session"
        );
        subscribe().await.unwrap();
        client.subscribe_scripthash(owner, "b9b2".to_owned()).await.unwrap();
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 2);
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 2);
        drop(token);
    });
}

/// P8 A, the stale handle: the removal has completed, and only then does a handle of the removed instance subscribe
/// (a streamer set-up that found the coin before the removal). Nothing is sent and nothing is remembered; after a
/// reconnect only the remaining owner's subscriptions are placed.
#[test]
fn t38_6_4q_1_a_stale_handle_of_a_removed_instance_subscribes_nothing_after_the_removal() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        wait_until("the session", 10., || server.open_connections() == 1).await;
        let client = electrum_client_of(&token);
        let (qtum_owner, token_owner) = (
            AsRef::<UtxoCoinFields>::as_ref(&qtum).electrum_owner,
            token.utxo.electrum_owner,
        );
        let (address, contract) = event_arguments(&token);
        client
            .subscribe_scripthash(qtum_owner, "a7a1".to_owned())
            .await
            .unwrap();

        disable_coin(&env.ctx, TICKER).await.unwrap();
        let (subscribes, events) = (server.requests(SCRIPTHASH_SUBSCRIBE), server.requests(EVENT_SUBSCRIBE));
        // The stale handle (it still holds the token) makes its set-up calls.
        client
            .subscribe_scripthash(token_owner, "a7a1".to_owned())
            .await
            .unwrap();
        client
            .subscribe_scripthash(token_owner, "c7c3".to_owned())
            .await
            .unwrap();
        client
            .blockchain_contract_event_subscribe(token_owner, &address, &contract, QRC20_TRANSFER_TOPIC)
            .compat()
            .await
            .unwrap();
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), subscribes);
        assert_eq!(server.requests(EVENT_SUBSCRIBE), events);
        assert_eq!(client.script_hash_owners("c7c3"), None);
        assert_eq!(
            client.script_hash_owners("a7a1"),
            Some(std::collections::HashSet::from([qtum_owner]))
        );
        assert_eq!(client.contract_event_subscriptions(), 0);

        let placed_before = server.request_params(SCRIPTHASH_SUBSCRIBE).len();
        reconnect_all(&server).await;
        Timer::sleep(3.).await;
        assert_eq!(server.request_params(SCRIPTHASH_SUBSCRIBE)[placed_before..].to_vec(), [
            json!(["a7a1"])
        ]);
        assert_eq!(server.requests(EVENT_SUBSCRIBE), events);
        drop((token, qtum));
    });
}

/// P8 at most one request for each owner, key and session: two concurrent requests of one owner for one key send one
/// request. When it succeeds the subscription is placed and remembered; when it fails the owner is not remembered, and
/// a later request sends.
#[test]
fn t38_6_4q_1_two_concurrent_requests_of_one_owner_for_one_key_send_one_request() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        let client = electrum_client_of(&token);
        let owner = token.utxo.electrum_owner;
        let (address, contract) = event_arguments(&token);
        let event = || {
            client
                .blockchain_contract_event_subscribe(owner, &address, &contract, QRC20_TRANSFER_TOPIC)
                .compat()
        };

        // Success: one request, placed and remembered.
        server.set_reply_delay(SCRIPTHASH_SUBSCRIBE, Duration::from_secs(1));
        server.set_reply_delay(EVENT_SUBSCRIBE, Duration::from_secs(1));
        let (first, second) = futures::join!(
            client.subscribe_scripthash(owner, "d7d4".to_owned()),
            client.subscribe_scripthash(owner, "d7d4".to_owned())
        );
        first.unwrap();
        second.unwrap();
        let (a, b) = futures::join!(event(), event());
        a.unwrap();
        b.unwrap();
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 1);
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 1);
        assert!(client.script_hash_owners("d7d4").is_some());
        assert_eq!(client.contract_event_subscriptions(), 1);
        // Placed: a later request sends nothing.
        client.subscribe_scripthash(owner, "d7d4".to_owned()).await.unwrap();
        event().await.unwrap();
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 1);
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 1);

        // Failure, on keys that were not placed: one request, the owner is not remembered, a later request sends.
        server.set_error(SCRIPTHASH_SUBSCRIBE, "stub subscribe error");
        let (first, second) = futures::join!(
            client.subscribe_scripthash(owner, "e7e5".to_owned()),
            client.subscribe_scripthash(owner, "e7e5".to_owned())
        );
        // The first request failed; the second sent nothing and says so with Ok.
        assert!(first.is_err());
        second.unwrap();
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 2);
        assert_eq!(client.script_hash_owners("e7e5"), None);
        server.clear_error(SCRIPTHASH_SUBSCRIBE);
        client.subscribe_scripthash(owner, "e7e5".to_owned()).await.unwrap();
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 3);
        assert!(client.script_hash_owners("e7e5").is_some());
        drop(token);
    });
}

/// P8: a request that gets no answer blocks a second request of the same owner for the same key (nothing is sent), and
/// only until the first one ends at the end of its call's time budget; then it has settled as a failed placement, the
/// owner is not remembered, and the next request is sent. The first request is given a short call budget so that the
/// test does not wait for the pool's 20 s request timeout (the pool's timings are not configurable from here).
///
/// A request that ends at its budget closes its session (R38.6.4f item 1), and the pool opens a new one at once.
/// Until the ended request has settled, its owner is still remembered (D38.6.4Q.1 status note of 2026-11-22, item 1),
/// and a pass over the new session places what is remembered and not yet placed over it. On a loaded machine the new
/// session can be there before the request has settled, and the pass then sends the subscription once; when it is
/// answered, the owner stays remembered (status note of 2026-11-23, item 2, which has a test of its own below). This
/// test is about the other outcome, a request that fails and leaves nothing placed, and it counts every request. So
/// the stub serves no new connection while a request of the test runs out its budget, and the test lets the client
/// have its new session only when that request has ended.
#[test]
fn t38_6_4q_1_a_request_without_an_answer_blocks_the_same_owner_only_until_its_budget_ends() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        wait_maintained(&token, 1).await;
        let client = electrum_client_of(&token);
        let owner = token.utxo.electrum_owner;
        let (address, contract) = event_arguments(&token);
        let budget = Duration::from_secs(2);
        server.set_reply_delay(SCRIPTHASH_SUBSCRIBE, Duration::from_secs(3_600));
        server.set_reply_delay(EVENT_SUBSCRIBE, Duration::from_secs(3_600));
        server.hold_new_connections(true);
        // The request that ran out its budget has ended and settled: the client gets its new session, and the next
        // step starts over it.
        let new_session = || async {
            server.hold_new_connections(false);
            wait_maintained(&token, 1).await;
            server.hold_new_connections(true);
        };

        // The script hash.
        let first = with_call_budget(budget, client.subscribe_scripthash(owner, "f7f6".to_owned()));
        let second = async {
            wait_until("the first request to be sent", 10., || {
                server.requests(SCRIPTHASH_SUBSCRIBE) == 1
            })
            .await;
            // While the first waits, the second sends nothing.
            client.subscribe_scripthash(owner, "f7f6".to_owned()).await.unwrap();
            assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 1);
        };
        let (first, ()) = futures::join!(first, second);
        assert!(
            first.is_err(),
            "the first request ends without an answer when its budget is used up"
        );
        assert_eq!(client.script_hash_owners("f7f6"), None);
        new_session().await;
        // The first request has ended: the next one is sent.
        let third = with_call_budget(budget, client.subscribe_scripthash(owner, "f7f6".to_owned())).await;
        assert!(third.is_err());
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 2);
        new_session().await;

        // The contract event.
        let event = || {
            client
                .blockchain_contract_event_subscribe(owner, &address, &contract, QRC20_TRANSFER_TOPIC)
                .compat()
        };
        let first = with_call_budget(budget, event());
        let second = async {
            wait_until("the first request to be sent", 10., || {
                server.requests(EVENT_SUBSCRIBE) == 1
            })
            .await;
            event().await.unwrap();
            assert_eq!(server.requests(EVENT_SUBSCRIBE), 1);
        };
        let (first, ()) = futures::join!(first, second);
        assert!(first.is_err());
        assert_eq!(client.contract_event_subscriptions(), 0);
        new_session().await;
        let third = with_call_budget(budget, event()).await;
        assert!(third.is_err());
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 2);
        server.hold_new_connections(false);
        drop(token);
    });
}

/// Status note of 2026-11-23, item 1: a pass sends nothing for a subscription that is placed over the current
/// session, script-hash and contract-event alike. After a reconnect it places each once, and a further pass over that
/// session sends nothing again.
#[test]
fn t38_6_4q_1_a_pass_sends_nothing_for_a_subscription_placed_over_the_current_session() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        wait_maintained(&token, 1).await;
        let client = electrum_client_of(&token);
        let owner = token.utxo.electrum_owner;
        let (address, contract) = event_arguments(&token);
        client
            .blockchain_contract_event_subscribe(owner, &address, &contract, QRC20_TRANSFER_TOPIC)
            .compat()
            .await
            .unwrap();
        client.subscribe_scripthash(owner, "c8c1".to_owned()).await.unwrap();
        let totals = || (server.requests(SCRIPTHASH_SUBSCRIBE), server.requests(EVENT_SUBSCRIBE));
        assert_eq!(totals(), (1, 1));

        // A pass over the session in which both were placed.
        assert!(client.resubscribe_watched_scripthashes().await);
        client.resubscribe_watched_contract_events().await;
        assert_eq!(totals(), (1, 1), "a second subscription over the same session");

        // The session changes: the pool's pass places each once.
        reconnect_all(&server).await;
        wait_until("both placed over the new session", 60., || {
            client.script_hash_placed_in_this_session("c8c1") && client.contract_events_placed_in_this_session() == 1
        })
        .await;
        assert_eq!(totals(), (2, 2));
        assert!(client.resubscribe_watched_scripthashes().await);
        client.resubscribe_watched_contract_events().await;
        assert_eq!(totals(), (2, 2), "a second subscription over the same session");
        drop(token);
    });
}

/// Status note of 2026-11-23, item 2: the first request of an owner for a key is waiting for its answer when the
/// session changes (the second server's connection drops), and a pass places the key over the new session. The request
/// then fails. The owner stays remembered, because the server holds the subscription: a later request of the owner
/// sends nothing, and the key goes on being placed again after reconnects.
///
/// The stub answers the first request, and only that one, with an error, and holds the answer back until the pass has
/// placed the key. The pool gives up a request without an answer after 18 s here (20 s at most, and no more than a
/// third of what the call budget of 60 s leaves after its reserve); the wait for the pass ends before that, so that a
/// pass that does not come is named as such.
#[test]
fn t38_6_4q_1_a_failed_first_request_keeps_its_owner_when_a_pass_placed_the_key_over_the_current_session() {
    block_on(async {
        let env = family_env();
        let (a, b) = (family_stub().await, family_stub().await);
        let token = init_token_named(&env, TICKER, &[&a, &b], false).await;
        wait_maintained(&token, 2).await;
        let client = electrum_client_of(&token);
        let owner = token.utxo.electrum_owner;

        a.set_error_times(SCRIPTHASH_SUBSCRIBE, "stub subscribe error", 1);
        let held = a.hold_next_reply(SCRIPTHASH_SUBSCRIBE);
        let request = client.subscribe_scripthash(owner, "d8d2".to_owned());
        let session_change = async {
            wait_until("the request to be sent", 10., || a.requests(SCRIPTHASH_SUBSCRIBE) == 1).await;
            // The second server's connection drops: a new session epoch, and a pass, while the request waits.
            b.kill_connections();
            wait_until("the pass to place the key", 15., || {
                client.script_hash_placed_in_this_session("d8d2")
            })
            .await;
            assert_eq!(a.requests(SCRIPTHASH_SUBSCRIBE), 2);
            held.release();
        };
        let (outcome, ()) = futures::join!(request, session_change);
        let error = outcome.unwrap_err();
        assert!(error.contains("stub subscribe error"), "{error}");

        assert_eq!(
            client.script_hash_owners("d8d2"),
            Some(std::collections::HashSet::from([owner])),
            "the owner of a subscription the server holds was forgotten"
        );
        assert!(client.script_hash_placed_in_this_session("d8d2"));
        // Placed over the current session: a request of the owner sends nothing.
        client.subscribe_scripthash(owner, "d8d2".to_owned()).await.unwrap();
        assert_eq!(a.requests(SCRIPTHASH_SUBSCRIBE), 2);
        assert_eq!(b.requests(SCRIPTHASH_SUBSCRIBE), 0);
        drop(token);
    });
}

/// P8 F1, script hashes. A subscription of owner A is remembered but its placement over the current session failed (the
/// pool's pass). A request R of `requester` (A itself, or a new owner B with A remaining) is in flight when the pass
/// comes round again and leaves the key to it; R then fails. R's failure asks for a pass, which places the key over the
/// current session without a new request of any owner.
async fn failed_request_after_a_skipping_pass_script_hash(new_owner: bool) {
    let env = family_env();
    let server = family_stub().await;
    let qtum = init_qtum(&env, &[&server]).await;
    let token = init_token_named(&env, TICKER, &[&server], false).await;
    wait_until("the session", 10., || server.open_connections() == 1).await;
    let client = electrum_client_of(&token);
    let owner_a = token.utxo.electrum_owner;
    let owner_b = AsRef::<UtxoCoinFields>::as_ref(&qtum).electrum_owner;
    let requester = if new_owner { owner_b } else { owner_a };

    client.subscribe_scripthash(owner_a, "a6a1".to_owned()).await.unwrap();
    assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 1);
    // The reconnect: the placement over the new session fails.
    server.set_error(SCRIPTHASH_SUBSCRIBE, "stub subscribe error");
    reconnect_all(&server).await;
    wait_until("the failing placement", 10., || {
        server.requests(SCRIPTHASH_SUBSCRIBE) == 2
    })
    .await;

    // R is in flight while the pool's repeat comes round. It alone will fail; its answer is held back until then.
    server.clear_error(SCRIPTHASH_SUBSCRIBE);
    server.set_error_times(SCRIPTHASH_SUBSCRIBE, "stub subscribe error", 1);
    let held = server.hold_next_reply(SCRIPTHASH_SUBSCRIBE);
    let request = client.subscribe_scripthash(requester, "a6a1".to_owned());
    let watcher = async {
        wait_until("R to be sent", 10., || server.requests(SCRIPTHASH_SUBSCRIBE) == 3).await;
        // A pass comes round while R is in flight: it skips the key (and marks the skip) and sends nothing.
        assert!(client.resubscribe_watched_scripthashes().await);
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 3);
        // The pool's own repeat runs while R is in flight and sends nothing either.
        Timer::sleep(1.6).await;
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 3);
        held.release();
    };
    let (outcome, ()) = futures::join!(request, watcher);
    assert!(outcome.is_err());
    // R's failure asks for a pass; it places the key (the owners that remain remember it).
    wait_until("the placement asked for by the failure", 15., || {
        server.requests(SCRIPTHASH_SUBSCRIBE) == 4
    })
    .await;
    Timer::sleep(3.).await;
    assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 4, "placed once, nothing repeats");
    assert_eq!(
        client.script_hash_owners("a6a1"),
        Some(std::collections::HashSet::from([owner_a]))
    );
    // It is placed over the current session: a request of its owner sends nothing.
    client.subscribe_scripthash(owner_a, "a6a1".to_owned()).await.unwrap();
    assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 4);
    drop((qtum, token));
}

#[test]
fn t38_6_4q_1_a_failed_request_of_the_remembered_owner_after_a_skipping_pass_asks_for_the_script_hash_placement() {
    block_on(failed_request_after_a_skipping_pass_script_hash(false));
}

#[test]
fn t38_6_4q_1_a_failed_request_of_a_new_owner_after_a_skipping_pass_asks_for_the_script_hash_placement() {
    block_on(failed_request_after_a_skipping_pass_script_hash(true));
}

/// P8 F1, contract events: the same two shapes. The pool's pass has gone by (once for the session) before R is sent, so
/// the test asks for a pass itself while R is in flight, and that pass skips the subscription. After R's failure one
/// more pass is asked for. When `pass_succeeds` it places the subscription; when the server still refuses it, it is not repeated.
async fn failed_request_after_a_skipping_pass_contract_event(new_owner: bool, pass_succeeds: bool) {
    let env = family_env();
    let server = family_stub().await;
    let qtum = init_qtum(&env, &[&server]).await;
    let token = init_token_named(&env, TICKER, &[&server], false).await;
    wait_until("the session", 10., || server.open_connections() == 1).await;
    let client = electrum_client_of(&token);
    let owner_a = token.utxo.electrum_owner;
    let owner_b = AsRef::<UtxoCoinFields>::as_ref(&qtum).electrum_owner;
    let requester = if new_owner { owner_b } else { owner_a };
    let (address, contract) = event_arguments(&token);
    let subscribe = |owner| {
        client
            .blockchain_contract_event_subscribe(owner, &address, &contract, QRC20_TRANSFER_TOPIC)
            .compat()
    };

    subscribe(owner_a).await.unwrap();
    assert_eq!(server.requests(EVENT_SUBSCRIBE), 1);
    // The reconnect: the one placement over the new session fails.
    server.set_error(EVENT_SUBSCRIBE, "stub subscribe error");
    reconnect_all(&server).await;
    wait_until("the failing placement", 10., || server.requests(EVENT_SUBSCRIBE) == 2).await;
    Timer::sleep(1.).await;

    // R is in flight and will fail, alone when `pass_succeeds`; its answer is held back until the pass has gone by.
    if pass_succeeds {
        server.clear_error(EVENT_SUBSCRIBE);
        server.set_error_times(EVENT_SUBSCRIBE, "stub subscribe error", 1);
    }
    let held = server.hold_next_reply(EVENT_SUBSCRIBE);
    let request = subscribe(requester);
    let watcher = async {
        wait_until("R to be sent", 10., || server.requests(EVENT_SUBSCRIBE) == 3).await;
        // A pass is asked for while R is in flight: it skips the subscription (and marks the skip), sending nothing.
        client.resubscribe_watched_contract_events().await;
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 3);
        held.release();
    };
    let (outcome, ()) = futures::join!(request, watcher);
    assert!(outcome.is_err());
    // R's failure asks for the pass: one placement, over the current session, by no owner's request.
    wait_until("the placement asked for by the failure", 15., || {
        server.requests(EVENT_SUBSCRIBE) == 4
    })
    .await;
    Timer::sleep(3.).await;
    assert_eq!(server.requests(EVENT_SUBSCRIBE), 4, "asked once, not repeated");
    assert_eq!(client.contract_event_subscriptions(), 1);
    if pass_succeeds {
        subscribe(owner_a).await.unwrap();
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 4, "placed over this session");
    }
    drop((qtum, token));
}

#[test]
fn t38_6_4q_1_a_failed_request_of_the_remembered_owner_after_a_skipping_pass_asks_for_the_contract_event_placement() {
    block_on(failed_request_after_a_skipping_pass_contract_event(false, true));
}

#[test]
fn t38_6_4q_1_a_failed_request_of_a_new_owner_after_a_skipping_pass_asks_for_the_contract_event_placement() {
    block_on(failed_request_after_a_skipping_pass_contract_event(true, true));
}

#[test]
fn t38_6_4q_1_the_pass_a_failed_request_asked_for_is_not_repeated_when_the_contract_event_is_refused_again() {
    block_on(failed_request_after_a_skipping_pass_contract_event(false, false));
}

/// P8 F1, narrowed: a refused request of the remembered owner asks for no pass when no pass skipped the key. The
/// subscription is remembered and not placed, and the owner's request is refused: the stub sees no placement beyond
/// the requests counted here. For the script hash the state is set through the client's test hook, because the pool
/// repeats a failed script-hash pass every second, and a pass over the session in which the key is placed sends
/// nothing (status note of 2026-11-23, item 1). For the contract event it comes from a reconnect whose one placement
/// is refused.
#[test]
fn t38_6_4q_1_a_refused_script_hash_request_asks_for_no_pass_when_no_pass_skipped_it() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let qtum = init_qtum(&env, &[&server]).await;
        let client = qtum_client_of(&qtum);
        let owner = AsRef::<UtxoCoinFields>::as_ref(&qtum).electrum_owner;
        // The session has settled: no pass of the pool is pending that could place the key by itself.
        wait_until("the session", 10., || server.open_connections() == 1).await;
        Timer::sleep(2.).await;
        client.subscribe_scripthash(owner, "b5b2".to_owned()).await.unwrap();
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 1);
        client.mark_script_hash_unplaced("b5b2");
        server.set_error(SCRIPTHASH_SUBSCRIBE, "stub subscribe error");
        // The owner is refused.
        assert!(client.subscribe_scripthash(owner, "b5b2".to_owned()).await.is_err());
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 2);
        Timer::sleep(3.).await;
        assert_eq!(server.requests(SCRIPTHASH_SUBSCRIBE), 2, "no pass was asked for");
        assert!(client.script_hash_owners("b5b2").is_some());
    });
}

#[test]
fn t38_6_4q_1_a_refused_contract_event_request_asks_for_no_pass_when_no_pass_skipped_it() {
    block_on(async {
        let env = family_env();
        let server = family_stub().await;
        let token = init_token_named(&env, TICKER, &[&server], false).await;
        let client = electrum_client_of(&token);
        let owner = token.utxo.electrum_owner;
        let (address, contract) = event_arguments(&token);
        let subscribe = || {
            client
                .blockchain_contract_event_subscribe(owner, &address, &contract, QRC20_TRANSFER_TOPIC)
                .compat()
        };
        // The session has settled: no pass of the pool is pending.
        wait_until("the session", 10., || server.open_connections() == 1).await;
        Timer::sleep(2.).await;
        subscribe().await.unwrap();
        server.set_error(EVENT_SUBSCRIBE, "stub subscribe error");
        // The reconnect: the one placement over the new session is refused, and the pool does not repeat it.
        reconnect_all(&server).await;
        wait_until("the refused placement", 60., || server.requests(EVENT_SUBSCRIBE) == 2).await;
        Timer::sleep(2.).await;
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 2);
        assert!(subscribe().await.is_err());
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 3);
        Timer::sleep(3.).await;
        assert_eq!(server.requests(EVENT_SUBSCRIBE), 3, "no pass was asked for");
        assert_eq!(client.contract_event_subscriptions(), 1);
        drop(token);
    });
}

// ---- CRD ch.38 §38.5C (D38.5C.1 and D38.5C.2 status notes): rows the listing no longer holds, changed heights ----

/// One stored transfer row of the transaction `hash_byte`.
fn stored_row(hash_byte: u8, log_index: u64, block_height: u64) -> (H256Json, TxInternalId, crate::TransactionDetails) {
    let tx_hash = H256Json::from([hash_byte; 32]);
    let id = TxInternalId::new(tx_hash, 0, log_index);
    let row = utxo_common::history_row_for_test(block_height, BytesJson::from(id.clone()).0);
    (tx_hash, id, row)
}

fn history_map_of(rows: Vec<(H256Json, TxInternalId, crate::TransactionDetails)>) -> HistoryMapByHash {
    let mut map = HistoryMapByHash::new();
    for (hash, id, row) in rows {
        map.entry(hash).or_default().insert(id, row);
    }
    map
}

fn listing(entries: &[(u8, u64)]) -> TxIds {
    entries
        .iter()
        .map(|(byte, height)| (H256Json::from([*byte; 32]), *height))
        .collect()
}

fn rows_in(map: &HistoryMapByHash) -> usize { map.values().map(|rows| rows.len()).sum() }

#[test]
fn t38_5c_a_confirmed_transaction_absent_from_two_listings_one_block_apart_is_removed_with_all_its_rows() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        let coin = init_token(&env, &[&server], false).await.unwrap();
        // A has one row; B is a transaction with two transfer rows.
        let mut map = history_map_of(vec![
            stored_row(0xa1, 0, 100),
            stored_row(0xb2, 0, 90),
            stored_row(0xb2, 1, 90),
        ]);
        let mut absence = AbsenceMarks::default();
        let only_a = listing(&[(0xa1, 100)]);
        assert!(!coin.remove_unlisted_rows(&mut absence, &mut map, 800, &only_a));
        assert_eq!(rows_in(&map), 3);
        assert!(coin.remove_unlisted_rows(&mut absence, &mut map, 801, &only_a));
        assert_eq!(rows_in(&map), 1, "both rows of B went together");
        assert!(map.contains_key(&H256Json::from([0xa1; 32])));
        assert!(!absence.any());
    });
}

#[test]
fn t38_5c_an_unconfirmed_transaction_follows_the_same_rule() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        let coin = init_token(&env, &[&server], false).await.unwrap();
        let mut map = history_map_of(vec![stored_row(0xe5, 0, 0)]);
        let mut absence = AbsenceMarks::default();
        assert!(!coin.remove_unlisted_rows(&mut absence, &mut map, 800, &listing(&[])));
        assert!(coin.remove_unlisted_rows(&mut absence, &mut map, 801, &listing(&[])));
        assert_eq!(rows_in(&map), 0);
    });
}

#[test]
fn t38_5c_one_absence_or_two_at_the_same_tip_keep_the_row_and_the_mark_keeps_the_need_to_run_test_true() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        let coin = init_token(&env, &[&server], false).await.unwrap();
        let mut map = history_map_of(vec![stored_row(0xb2, 0, 90)]);
        let mut absence = AbsenceMarks::default();
        let balance = CoinBalance {
            spendable: balance_of(1),
            unspendable: BigDecimal::from(0),
        };
        // No mark, an unchanged balance and a settled row: no pass.
        assert!(!coin.check_if_history_update_is_needed(&map, &Some(balance.clone()), &balance, &absence, false));
        // A chain-changed event (CRD ch.38 §38.5C amendment of 2026-11-18, item 3) forces the pass whatever the rest says.
        assert!(coin.check_if_history_update_is_needed(&map, &Some(balance.clone()), &balance, &absence, true));

        assert!(!coin.remove_unlisted_rows(&mut absence, &mut map, 800, &listing(&[])));
        assert!(!coin.remove_unlisted_rows(&mut absence, &mut map, 800, &listing(&[])));
        assert_eq!(rows_in(&map), 1);
        // The mark: the pass runs although the balance is unchanged.
        assert!(coin.check_if_history_update_is_needed(&map, &Some(balance.clone()), &balance, &absence, false));
    });
}

#[test]
fn t38_5c_a_listing_that_contains_the_transaction_again_clears_the_mark() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        let coin = init_token(&env, &[&server], false).await.unwrap();
        let mut map = history_map_of(vec![stored_row(0xb2, 0, 90)]);
        let mut absence = AbsenceMarks::default();
        assert!(!coin.remove_unlisted_rows(&mut absence, &mut map, 800, &listing(&[])));
        assert!(!coin.remove_unlisted_rows(&mut absence, &mut map, 801, &listing(&[(0xb2, 90)])));
        assert!(!absence.any());
        assert_eq!(rows_in(&map), 1);
    });
}

/// A failed, cut-off or `history too large` listing gives no tip, so it never reaches the rule.
#[test]
fn t38_5c_a_listing_that_failed_or_was_too_large_carries_no_tip_and_a_good_one_carries_the_tip_of_its_server() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        let coin = init_token(&env, &[&server], false).await.unwrap();

        server.set_error(GET_HISTORY, "stub history error");
        assert!(matches!(
            coin.request_tx_history(env.ctx.metrics.clone()).await,
            RequestTxHistoryResult::Retry { .. }
        ));
        server.clear_error(GET_HISTORY);
        server.set_error_object(GET_HISTORY, json!({"code": 1, "message": "history too large"}));
        assert!(matches!(
            coin.request_tx_history(env.ctx.metrics.clone()).await,
            RequestTxHistoryResult::HistoryTooLarge
        ));

        // One connected server: its tip with each listing, and a new block moves it.
        server.clear_error(GET_HISTORY);
        server.set_result(GET_HISTORY, json!([]));
        let RequestTxHistoryResult::Ok(_, first) = coin.request_tx_history(env.ctx.metrics.clone()).await else {
            panic!("a list is a history")
        };
        assert_eq!(first, Some(777));
        // That a new block moves the tip of the single server is tested on the pool
        // (`t38_5c_one_connected_server_gives_its_tip_for_each_listing`); here the next tip is taken as given.
        let second = first.map(|tip| tip + 1);
        // Two listings from the single server, one block apart, remove the row.
        let mut map = history_map_of(vec![stored_row(0xb2, 0, 90)]);
        let mut absence = AbsenceMarks::default();
        assert!(!coin.remove_unlisted_rows(&mut absence, &mut map, first.unwrap(), &listing(&[])));
        assert!(coin.remove_unlisted_rows(&mut absence, &mut map, second.unwrap(), &listing(&[])));
        assert_eq!(rows_in(&map), 0);
    });
}

#[test]
fn t38_5c_a_changed_height_is_taken_over_with_the_new_time_and_an_unconfirmed_listing_resets_all_rows() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        let coin = init_token(&env, &[&server], false).await.unwrap();
        let (mut a, b) = two_served_txs(&coin);
        serve_tx(&server, &a);
        serve_tx(&server, &b);
        let id = |served: &ServedTx| json::from_value::<H256Json>(json!(txid_of(&served.tx))).unwrap();
        let mut history_map = HistoryMapByHash::new();
        let tx_ids = vec![(id(&a), a.block), (id(&b), b.block)];
        assert!(coin.process_tx_ids(&env.ctx, &mut history_map, tx_ids).await);
        assert_eq!(rows_in(&history_map), 3);

        // The block of A changed, and its block has another time; B (two rows) is listed as unconfirmed.
        a.block = 710;
        a.time = 1_700_000_999;
        serve_tx(&server, &a);
        let tx_ids = vec![(id(&a), 710), (id(&b), 0)];
        assert!(coin.process_tx_ids(&env.ctx, &mut history_map, tx_ids).await);

        let rows_of = |served: &ServedTx| -> Vec<crate::TransactionDetails> {
            history_map[&id(served)].values().cloned().collect()
        };
        let a_rows = rows_of(&a);
        assert_eq!(a_rows.len(), 1);
        assert_eq!((a_rows[0].block_height, a_rows[0].timestamp), (710, 1_700_000_999));
        let b_rows = rows_of(&b);
        assert_eq!(b_rows.len(), 2);
        assert!(b_rows.iter().all(|row| row.block_height == 0), "{b_rows:?}");
    });
}

// ---- The already-sent query (CRD ch.39 §39.11.5A) ----

/// Makes the stub answer `payments(id)` of the swap contract with `state` (payment hash, lock time, state).
fn serve_payment_state(server: &StubServer, state: u8) {
    let swap_contract = SWAP_CONTRACT.trim_start_matches("0x");
    let output = format!("{}{}{:064x}", "00".repeat(32), "00".repeat(32), state);
    server.set_params_prefix_result(
        CALL,
        json!([swap_contract]),
        json!({"address": swap_contract, "executionResult": {"output": output}}),
    );
}

/// The answer of the query for a swap whose payment the wallet never built, from block 600.
async fn already_sent(coin: &Qrc20Coin) -> Result<Option<TransactionEnum>, String> {
    let swap_id = qrc20_swap_id(1_000, &[7u8; 20]);
    coin.check_if_my_payment_sent_impl(coin.swap_contract_address, swap_id, 600)
        .await
}

/// The token over one server that it trusts for its swap reads (CRD ch.51 R100 item 2): without the field the
/// already-sent check of a token over one host is undetermined. The trusted server must have served the
/// contract-event history before the token's swap reads are taken, so the stub serves an empty one and the probe that
/// follows the activation is waited for: one history request, made before the test's own.
async fn init_token_trusting(env: &TokenEnv, server: &StubServer) -> Qrc20Coin {
    server.set_result(GET_HISTORY, json!([]));
    let mut request = electrum_request(&[server], false);
    request["swap_evidence_node"] = json!(server.addr());
    let coin = match lp_coininit(&env.ctx, TICKER, &request).await.unwrap() {
        MmCoinEnum::Qrc20Coin(coin) => coin,
        _ => panic!("a QRC20 coins-file entry must build a QRC20 coin"),
    };
    wait_until("the trusted server that served the event history", 20., || {
        coin.swap_evidence_refusal().is_none()
    })
    .await;
    assert_eq!(server.requests(GET_HISTORY), 1);
    coin
}

/// R39.11.5A.7: a state of `Uninitialized` answers "not sent" at once, without a history request.
#[test]
fn r39_11_5a_7_qrc20_uninitialized_state_is_not_sent_without_a_history_request() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        let coin = init_token_trusting(&env, &server).await;
        serve_payment_state(&server, 0);
        server.set_result(GET_HISTORY, json!([]));

        assert_eq!(already_sent(&coin).await.unwrap(), None);
        // Only the probe after the activation asked for the history.
        assert_eq!(server.requests(GET_HISTORY), 1);
    });
}

/// T39.11.5A.5 (R39.11.5A.7, D39.11.5A.1 (a)): the state says the payment exists and the token history holds no
/// payment of this swap, so the answer is undetermined and the error names the condition. Both an empty history and
/// a history whose only swap-contract payment belongs to another swap give it.
#[test]
fn t39_11_5a_5_qrc20_state_without_matching_transaction_is_undetermined() {
    block_on(async {
        let env = token_env(Some(8));
        let server = token_stub(1).await;
        let coin = init_token_trusting(&env, &server).await;
        serve_payment_state(&server, 1);
        server.set_result(GET_HISTORY, json!([]));

        let assert_undetermined = |answer: Result<Option<TransactionEnum>, String>| {
            let err = answer.unwrap_err();
            assert!(err.contains("Undetermined whether the payment was sent"), "{err}");
            assert!(
                err.contains(
                    "the swap contract reports a payment for this swap, but no payment transaction was found in the \
                     token history from block 600"
                ),
                "{err}"
            );
        };
        assert_undetermined(already_sent(&coin).await);
        // The probe after the activation, and this read.
        assert_eq!(server.requests(GET_HISTORY), 2);

        // A transaction whose receipt carries the swap contract's payment-sent event, but which holds no payment
        // call with this swap's identifier: it is read, and it does not answer the question.
        let (mut other, _) = two_served_txs(&coin);
        other.logs.push(json!({
            "address": SWAP_CONTRACT.trim_start_matches("0x"),
            "topics": [QRC20_PAYMENT_SENT_TOPIC],
            "data": "00".repeat(32),
        }));
        serve_tx(&server, &other);
        server.set_result(GET_HISTORY, json!([history_item(&other, 0)]));
        assert_undetermined(already_sent(&coin).await);
        assert!(server
            .request_params(GET_TX)
            .contains(&json!([txid_of(&other.tx), true])));
    });
}

// ---- CRD ch.51 R27a: the taker fee of a token is saved before it is broadcast ----

mod saved_fee {
    use super::*;
    use crate::saved_fee::SaveSignedFee;
    use crate::utxo::SIGNED_FEE_NOT_SAVED;
    use crate::{DexFee, SwapOps};
    use std::sync::Mutex as StdMutex;

    /// A refusal of a server for a fee below its minimum, as the retry of a contract call is tested above.
    const MIN_FEE_REFUSAL: &str =
        "the transaction was rejected by network rules.\n\nmempool min fee not met, 226 < 704\n[00]";
    const FUNDING_SEED: u32 = 120;
    /// The text of an answer that says an input is spent already.
    const INPUT_SPENT: &str = "bad-txns-inputs-missingorspent";

    /// A token and its platform coin over a scripted server that lists one funding output of the address, accepts
    /// every broadcast and shows no transaction asked for by id, unless a test scripts otherwise. The coins come
    /// before the environment: they are dropped first.
    struct Fixture {
        qtum: QtumCoin,
        token: Qrc20Coin,
        server: Arc<StubServer>,
        funding: UtxoTx,
        _serial: std::sync::MutexGuard<'static, ()>,
        _env: TokenEnv,
    }

    async fn fixture() -> Fixture {
        let serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let env = family_env();
        let server = Arc::new(family_stub().await);
        let qtum = init_qtum(&env, &[&*server]).await;
        let token = init_token_named(&env, TICKER, &[&*server], false).await;
        let funding = fund(&server, &script_of(qtum.as_ref()), FUNDING_SEED, &[1_000_000_000]);
        Fixture {
            qtum,
            token,
            server,
            funding,
            _serial: serial,
            _env: env,
        }
    }

    fn fee() -> DexFee { DexFee::Standard("0.001".parse::<BigDecimal>().unwrap().into()) }

    fn fee_addr() -> &'static [u8] { mm2_net_config::net_config_or_panic(8762).dex_fee_addr_raw_pubkey() }

    /// What the save of a test saw: the bytes of each call, and how many broadcasts the server had been asked for
    /// when it was called.
    #[derive(Default)]
    struct SaveLog {
        saved: Vec<Vec<u8>>,
        broadcasts_before: Vec<usize>,
    }

    /// A save that notes every call; it fails when `fails` is set.
    fn noting_save(server: &Arc<StubServer>, fails: bool) -> (SaveSignedFee, Arc<StdMutex<SaveLog>>) {
        let log = Arc::new(StdMutex::new(SaveLog::default()));
        let (server, noted) = (server.clone(), log.clone());
        let save: SaveSignedFee = Arc::new(move |bytes: Vec<u8>| {
            let mut log = noted.lock().unwrap();
            log.saved.push(bytes);
            log.broadcasts_before.push(server.requests(BROADCAST));
            Box::pin(futures::future::ready(if fails {
                Err("the record could not be written".to_owned())
            } else {
                Ok(())
            }))
        });
        (save, log)
    }

    /// The fee sent through the saved-first call of `fixture`'s token.
    async fn send_fee(fixture: &Fixture, save: SaveSignedFee) -> Result<TransactionEnum, TransactionErr> {
        fixture
            .token
            .send_taker_fee_saved_first(&fee(), fee_addr(), &[], save)
            .await
            .expect("the token supports the saved fee")
    }

    /// The bytes of a fee signed and accepted by the server of another node over the same wallet: the bytes a swap
    /// saved before a restart. The fixture of this call ends before it returns, so that the serial lock is free for
    /// the fixture of the test.
    async fn fee_signed_elsewhere() -> Vec<u8> {
        let other = fixture().await;
        let (save, _) = noting_save(&other.server, false);
        send_fee(&other, save).await.unwrap().tx_hex()
    }

    fn shown_by_server(fixture: &Fixture) { fixture.server.set_result(GET_TX, json!("00")); }

    fn plain_text(err: TransactionErr) -> String {
        match err {
            TransactionErr::Plain(text) => text,
            _ => panic!("expected a plain error"),
        }
    }

    /// Whether the next send of the token is offered the funding output.
    async fn funding_is_offered(fixture: &Fixture) -> bool {
        listed_outpoints(&fixture.qtum)
            .await
            .contains(&outpoint(&fixture.funding, 0))
    }

    /// Every family 1: the fee is signed, saved, and only then broadcast; the saved bytes are the broadcast bytes.
    #[test]
    fn the_signed_fee_is_saved_before_it_is_broadcast() {
        block_on(async {
            let f = fixture().await;
            let (save, log) = noting_save(&f.server, false);

            let sent = send_fee(&f, save).await.unwrap();

            let log = log.lock().unwrap();
            assert_eq!(log.broadcasts_before, vec![0], "the save came before any broadcast");
            assert_eq!(log.saved, vec![sent.tx_hex()]);
            assert_eq!(
                broadcast_txs(&f.server).iter().map(serialize_bytes).collect::<Vec<_>>(),
                vec![sent.tx_hex()]
            );
            assert!(
                !funding_is_offered(&f).await,
                "the accepted fee spends the funding output"
            );
        });
    }

    /// Every family 2: a save that fails broadcasts nothing, enters no spent output, and the error is a plain one
    /// with the text of a fee that was not saved.
    #[test]
    fn a_fee_that_is_not_saved_is_not_broadcast() {
        block_on(async {
            let f = fixture().await;
            let (save, log) = noting_save(&f.server, true);

            let err = send_fee(&f, save).await.unwrap_err();

            // `plain_text` accepts the variant `Plain` only.
            assert!(plain_text(err).contains(SIGNED_FEE_NOT_SAVED));
            assert_eq!(log.lock().unwrap().saved.len(), 1);
            assert_eq!(f.server.requests(BROADCAST), 0, "nothing was broadcast");
            assert!(funding_is_offered(&f).await, "no spent output was entered");
        });
    }

    /// Every family 3: a saved fee that the server shows (waiting or mined: the server answers the bytes alike) is
    /// sent without a broadcast and without a signature.
    #[test]
    fn a_saved_fee_the_server_shows_is_not_broadcast_again() {
        block_on(async {
            let saved = fee_signed_elsewhere().await;
            let f = fixture().await;
            shown_by_server(&f);

            let sent = f.token.broadcast_saved_taker_fee(&saved).await.unwrap().unwrap();

            assert_eq!(sent.tx_hex(), saved);
            assert_eq!(f.server.requests(BROADCAST), 0, "nothing was broadcast");
            assert!(
                f.server.requests(GET_TX) >= 1,
                "the server was asked for the transaction"
            );
        });
    }

    /// Every family 4: a saved fee the server does not show is broadcast once with the same bytes, and its input is
    /// then no longer offered.
    #[test]
    fn a_saved_fee_that_is_not_shown_is_broadcast_as_it_is() {
        block_on(async {
            let saved = fee_signed_elsewhere().await;
            let f = fixture().await;

            let sent = f.token.broadcast_saved_taker_fee(&saved).await.unwrap().unwrap();

            assert_eq!(sent.tx_hex(), saved);
            let txs = broadcast_txs(&f.server);
            assert_eq!(txs.len(), 1);
            assert_eq!(serialize_bytes(&txs[0]), saved, "the saved bytes, as they are");
            assert!(!funding_is_offered(&f).await, "the fee's input is spent");
        });
    }

    /// Every family 5: bytes that are not a transaction are an error, nothing is broadcast, and the bytes are not in
    /// the text.
    #[test]
    fn bytes_that_are_not_a_transaction_are_refused_without_a_broadcast() {
        block_on(async {
            let f = fixture().await;
            let bytes = [0xde, 0xad, 0xbe, 0xef, 0x01, 0x02, 0x03];

            let err = f.token.broadcast_saved_taker_fee(&bytes).await.unwrap().unwrap_err();

            let text = plain_text(err);
            assert!(!text.contains(&hex::encode(bytes)), "the text carries the bytes as hex");
            assert!(
                !text.contains(&format!("{bytes:?}")),
                "the text carries the bytes as numbers"
            );
            assert_eq!(f.server.requests(BROADCAST), 0, "nothing was broadcast");
            assert!(funding_is_offered(&f).await);
        });
    }

    /// Every family 6, new fee: a failed broadcast whose transaction the server then shows counts as sent.
    #[test]
    fn a_failed_broadcast_of_a_new_fee_that_is_then_shown_counts_as_sent() {
        block_on(async {
            let f = fixture().await;
            f.server.set_error(BROADCAST, "connection reset");
            shown_by_server(&f);
            let (save, _) = noting_save(&f.server, false);

            let sent = send_fee(&f, save).await.unwrap();

            let txs = broadcast_txs(&f.server);
            assert_eq!(txs.len(), 1);
            assert_eq!(serialize_bytes(&txs[0]), sent.tx_hex());
        });
    }

    /// Every family 6, saved fee: a failed broadcast whose transaction the server then shows counts as sent.
    #[test]
    fn a_failed_broadcast_of_a_saved_fee_that_is_then_shown_counts_as_sent() {
        block_on(async {
            let saved = fee_signed_elsewhere().await;
            let f = fixture().await;
            f.server.set_error(BROADCAST, "connection reset");
            // The first look finds nothing; the look after the failed broadcast finds the transaction.
            f.server
                .set_error_times(GET_TX, "No such mempool or blockchain transaction", 1);
            shown_by_server(&f);

            let sent = f.token.broadcast_saved_taker_fee(&saved).await.unwrap().unwrap();

            assert_eq!(sent.tx_hex(), saved);
            assert_eq!(f.server.requests(BROADCAST), 1);
        });
    }

    /// QRC20 7: the repeat at a raised rate hands its own bytes to the save before its broadcast, and the record
    /// holds the bytes of the transaction that was accepted.
    #[test]
    fn the_repeat_at_a_raised_rate_is_saved_before_its_broadcast() {
        block_on(async {
            let f = fixture().await;
            f.server.set_error_times(BROADCAST, MIN_FEE_REFUSAL, 1);
            let (save, log) = noting_save(&f.server, false);

            let sent = send_fee(&f, save).await.unwrap();

            let txs = broadcast_txs(&f.server);
            let log = log.lock().unwrap();
            assert_eq!(txs.len(), 2, "exactly two broadcasts");
            assert_eq!(log.broadcasts_before, vec![0, 1]);
            assert_eq!(log.saved, vec![serialize_bytes(&txs[0]), serialize_bytes(&txs[1])]);
            assert_eq!(
                log.saved.last(),
                Some(&sent.tx_hex()),
                "the record ends with the sent bytes"
            );
            assert_eq!(
                inputs_of(&txs[0]),
                inputs_of(&txs[1]),
                "the repeat spends the refused one's inputs"
            );
        });
    }

    /// With two steps after a refusal that names no minimum, each of the three versions is saved before its own
    /// broadcast, and the record ends with the bytes of the accepted one. A higher fee needs more inputs here; each
    /// version still spends the inputs of all the earlier ones, so no two of them can both be mined.
    #[test]
    fn each_of_three_versions_is_saved_before_its_broadcast_and_spends_the_earlier_inputs() {
        block_on(async {
            let f = fixture().await;
            // In spending order. Above the gas part of 100,000 * 40, the first output covers the fee at the normal rate
            // only, the first two at the first step, all three at the limit.
            let values = [4_000_500, 2_000, 50_000];
            let funding = fund(&f.server, &script_of(f.qtum.as_ref()), FUNDING_SEED + 1, &values);
            let listed = json!([
                {"tx_hash": txid_of(&funding), "tx_pos": 0, "height": 500, "value": values[0]},
                {"tx_hash": txid_of(&funding), "tx_pos": 1, "height": 0, "value": values[1]},
                {"tx_hash": txid_of(&funding), "tx_pos": 2, "height": 0, "value": values[2]},
            ]);
            f.server.set_result(LIST_UNSPENT, listed);
            let in_spending_order: Vec<_> = (0..3).map(|index| outpoint(&funding, index)).collect();
            f.server.set_error_times(BROADCAST, "66: insufficient fee", 2);
            let (save, log) = noting_save(&f.server, false);

            let sent = send_fee(&f, save).await.unwrap();

            let txs = broadcast_txs(&f.server);
            let log = log.lock().unwrap();
            assert_eq!(txs.len(), 3, "exactly three broadcasts");
            assert_eq!(
                log.broadcasts_before,
                vec![0, 1, 2],
                "each save came before its broadcast"
            );
            assert_eq!(log.saved, txs.iter().map(serialize_bytes).collect::<Vec<_>>());
            assert_eq!(
                log.saved.last(),
                Some(&sent.tx_hex()),
                "the record ends with the sent bytes"
            );
            for (index, tx) in txs.iter().enumerate() {
                assert_eq!(inputs_of(tx), in_spending_order[..=index]);
            }
        });
    }

    /// QRC20 8: a saved fee whose input is spent is refused by the server and not shown: the step fails, and the
    /// funding output stays as the listing had it.
    #[test]
    fn a_saved_fee_with_a_spent_input_fails() {
        block_on(async {
            let saved = fee_signed_elsewhere().await;
            let f = fixture().await;
            f.server.set_error(BROADCAST, INPUT_SPENT);

            let err = f.token.broadcast_saved_taker_fee(&saved).await.unwrap().unwrap_err();

            assert!(plain_text(err).contains(INPUT_SPENT));
            assert_eq!(f.server.requests(BROADCAST), 1);
            assert!(funding_is_offered(&f).await);
        });
    }

    fn serialize_bytes(tx: &UtxoTx) -> Vec<u8> { serialize(tx).take() }

    /// The payments of a legacy swap, saved before their broadcast through the same send.
    mod payment {
        use super::*;
        use crate::qrc20::script_pubkey::is_contract_call;
        use crate::saved_fee::SIGNED_PAYMENT_NOT_SAVED;
        use crate::saved_payment::{refused_for_unconfirmed_chain, SwapPaymentArgs};

        const SCRIPT_HISTORY: &str = "blockchain.scripthash.get_history";
        const CHAIN_REFUSAL: &str = "the transaction was rejected by network rules.\n\n64: too-long-mempool-chain";
        const START_BLOCK: u64 = 600;

        /// The payment of the swap whose secret hash is made of `seed`.
        fn payment(seed: u8) -> SwapPaymentArgs {
            let pubkey = fee_addr().to_vec();
            SwapPaymentArgs {
                time_lock: 1_700_000_000,
                my_pub: pubkey.clone(),
                other_pub: pubkey,
                secret_hash: vec![seed; 20],
                amount: "0.000005".parse().unwrap(),
                swap_contract_address: Some(hex::decode(SWAP_CONTRACT.trim_start_matches("0x")).unwrap().into()),
                search_from_block: START_BLOCK,
            }
        }

        /// The fixture with a token that trusts its one server for the reads that can allow a second payment.
        async fn trusting_fixture() -> Fixture {
            let serial = LOCK_TESTS.lock().unwrap_or_else(|e| e.into_inner());
            let env = family_env();
            let server = Arc::new(family_stub().await);
            let qtum = init_qtum(&env, &[&*server]).await;
            let token = init_token_trusting(&env, &server).await;
            let funding = fund(&server, &script_of(qtum.as_ref()), FUNDING_SEED, &[1_000_000_000]);
            server.set_result(SCRIPT_HISTORY, json!([]));
            Fixture {
                qtum,
                token,
                server,
                funding,
                _serial: serial,
                _env: env,
            }
        }

        async fn pay(
            f: &Fixture,
            payment: &SwapPaymentArgs,
            save: SaveSignedFee,
        ) -> Result<TransactionEnum, TransactionErr> {
            f.token
                .send_payment_saved_first(payment, save)
                .await
                .expect("the token saves its payment first")
        }

        /// The server shows `tx` at `height` in the history of the address.
        fn show(f: &Fixture, tx: &UtxoTx, height: i64) {
            f.server
                .set_result(SCRIPT_HISTORY, json!([{"tx_hash": txid_of(tx), "height": height}]));
            f.server.set_params_result(
                GET_TX,
                json!([txid_of(tx), false]),
                json!(hex::encode(serialize_bytes(tx))),
            );
        }

        async fn is_dead(f: &Fixture, bytes: &[u8], payment: &SwapPaymentArgs) -> Result<bool, String> {
            f.token.is_saved_payment_dead(bytes, payment).await
        }

        /// Every version of the payment is saved before its broadcast, and a save that fails broadcasts nothing.
        #[test]
        fn each_version_is_saved_before_its_broadcast() {
            block_on(async {
                let f = fixture().await;
                f.server.set_error_times(BROADCAST, MIN_FEE_REFUSAL, 1);
                let (save, log) = noting_save(&f.server, false);
                let sent = pay(&f, &payment(1), save).await.unwrap();
                let txs = broadcast_txs(&f.server);
                {
                    let log = log.lock().unwrap();
                    assert_eq!(log.broadcasts_before, vec![0, 1]);
                    assert_eq!(log.saved, txs.iter().map(serialize_bytes).collect::<Vec<_>>());
                    assert_eq!(log.saved.last(), Some(&sent.tx_hex()));
                }
                assert_eq!(inputs_of(&txs[0])[0], inputs_of(&txs[1])[0], "the shared first input");
                let swap_id = qrc20_swap_id(payment(1).time_lock, &payment(1).secret_hash);
                assert!(crate::qrc20::swap::holds_payment_of_swap(&txs[1], &swap_id).unwrap());

                let before = f.server.requests(BROADCAST);
                let (failing, _) = noting_save(&f.server, true);
                let err = pay(&f, &payment(2), failing).await.unwrap_err();
                assert!(plain_text(err).contains(SIGNED_PAYMENT_NOT_SAVED));
                assert_eq!(f.server.requests(BROADCAST), before, "nothing was broadcast");
            });
        }

        /// A payment refused for the unconfirmed chain is kept by the error, recognized, and accepted later with the
        /// same bytes.
        #[test]
        fn a_payment_refused_for_the_chain_is_sent_again_with_the_same_bytes() {
            block_on(async {
                let f = fixture().await;
                f.server.set_error(BROADCAST, CHAIN_REFUSAL);
                let (save, log) = noting_save(&f.server, false);
                let err = pay(&f, &payment(1), save).await.unwrap_err();
                let saved = log.lock().unwrap().saved.clone();
                assert_eq!(saved.len(), 1);
                assert_eq!(err.get_tx().expect("the error keeps the payment").tx_hex(), saved[0]);
                assert!(refused_for_unconfirmed_chain(&err), "{err:?}");

                f.server.clear_error(BROADCAST);
                let sent = f.token.broadcast_saved_payment(&saved[0]).await.unwrap().unwrap();
                assert_eq!(sent.tx_hex(), saved[0]);
                assert_eq!(
                    broadcast_txs(&f.server).iter().map(serialize_bytes).last(),
                    Some(saved[0].clone())
                );
                assert_eq!(log.lock().unwrap().saved.len(), 1, "nothing was signed for it");
            });
        }

        /// The first input is spent by another version of this payment, told by its swap id: waiting in a memory pool,
        /// in a block, and in a block where the contract reverted it. The saved payment is not dead. The payment of
        /// another swap in a block makes it dead.
        #[test]
        fn a_version_is_told_by_its_swap_id_whatever_the_contract_made_of_it() {
            block_on(async {
                let f = trusting_fixture().await;
                f.server.set_error(BROADCAST, CHAIN_REFUSAL);
                let (save, log) = noting_save(&f.server, false);
                for payment in [payment(1), payment(1), payment(2)] {
                    pay(&f, &payment, save.clone()).await.unwrap_err();
                }
                let saved = log.lock().unwrap().saved.clone();
                let mut version: UtxoTx = deserialize(saved[1].as_slice()).unwrap();
                version.lock_time += 1;
                let of_another_swap: UtxoTx = deserialize(saved[2].as_slice()).unwrap();
                assert_eq!(inputs_of(&version)[0], outpoint(&f.funding, 0));
                assert_eq!(inputs_of(&of_another_swap)[0], outpoint(&f.funding, 0));

                assert_eq!(
                    is_dead(&f, &saved[0], &payment(1)).await,
                    Ok(false),
                    "nothing spends the input"
                );
                show(&f, &version, 0);
                assert_eq!(
                    is_dead(&f, &saved[0], &payment(1)).await,
                    Ok(false),
                    "the version waits"
                );
                show(&f, &version, 700);
                assert_eq!(
                    is_dead(&f, &saved[0], &payment(1)).await,
                    Ok(false),
                    "the version is mined"
                );
                // A reverted call leaves the state of the contract as if no payment was made.
                serve_payment_state(&f.server, 0);
                assert_eq!(
                    is_dead(&f, &saved[0], &payment(1)).await,
                    Ok(false),
                    "the version is reverted"
                );

                show(&f, &of_another_swap, 0);
                assert_eq!(
                    is_dead(&f, &saved[0], &payment(1)).await,
                    Ok(false),
                    "the other payment waits"
                );
                show(&f, &of_another_swap, 700);
                assert_eq!(is_dead(&f, &saved[0], &payment(1)).await, Ok(true));
                assert_eq!(
                    is_dead(&f, &saved[2], &payment(2)).await,
                    Ok(false),
                    "it is its own version"
                );
            });
        }

        /// A spender with a contract call that cannot be read decides nothing.
        #[test]
        fn a_spender_with_an_unreadable_contract_call_decides_nothing() {
            block_on(async {
                let f = trusting_fixture().await;
                f.server.set_error(BROADCAST, CHAIN_REFUSAL);
                let (save, log) = noting_save(&f.server, false);
                pay(&f, &payment(1), save.clone()).await.unwrap_err();
                pay(&f, &payment(2), save).await.unwrap_err();
                let saved = log.lock().unwrap().saved.clone();
                let mut spender: UtxoTx = deserialize(saved[1].as_slice()).unwrap();
                let call = spender
                    .outputs
                    .iter_mut()
                    .rev()
                    .find(|output| is_contract_call(&output.script_pubkey.clone().into()))
                    .unwrap();
                let contract: H160 = SWAP_CONTRACT.trim_start_matches("0x").parse().unwrap();
                let mut data = eth::SWAP_CONTRACT
                    .function("erc20Payment")
                    .unwrap()
                    .short_signature()
                    .to_vec();
                data.push(1);
                call.script_pubkey = generate_contract_call_script_pubkey(&data, 100_000, 40, contract.as_bytes())
                    .unwrap()
                    .to_bytes();
                show(&f, &spender, 700);
                assert!(is_dead(&f, &saved[0], &payment(1)).await.is_err());
            });
        }
    }
}
