//! The check whether a saved swap payment can no longer be mined, over scripted Electrum servers on distinct loopback
//! addresses and over a scripted daemon. No public network.

use super::*;
use crate::answer_stub::{http_response, serve};
use crate::saved_payment::SwapPaymentArgs;
use crate::utxo::rpc_clients::electrum_stub_server::StubServer;
use crate::utxo::rpc_clients::{NativeClientImpl, UtxoRpcClientEnum};
use crate::utxo::utxo_standard::UtxoStandardCoin;
use crate::utxo::utxo_swap_evidence_tests::{adopted_fields, start_servers, txid_hex, Swap, TIME_LOCK};
use crate::utxo::utxo_tests::{utxo_coin_fields_for_test, utxo_coin_from_fields};
use crate::SwapOps;
use chain::TransactionOutput;
use common::block_on;
use serde_json::{json, Value as Json};
use serialization::serialize;
use std::sync::{Arc, Mutex as StdMutex};

const GET_HISTORY: &str = "blockchain.scripthash.get_history";
const GET_TX: &str = "blockchain.transaction.get";
/// The block the swap of the tests started at.
const START_BLOCK: u64 = 100;

fn outpoint(seed: u8) -> OutPoint {
    OutPoint {
        hash: [seed; 32].into(),
        index: 0,
    }
}

/// How the first input of a payment is signed.
#[derive(Clone, Copy)]
enum FirstInput {
    P2pkh,
    P2pk,
    P2wpkh,
}

fn my_pubkey(coin: &UtxoStandardCoin) -> Vec<u8> { coin.as_ref().priv_key_policy.key_pair().unwrap().public().to_vec() }

fn input(coin: &UtxoStandardCoin, previous_output: OutPoint, kind: FirstInput) -> TransactionInput {
    let signature = [0x30; 71];
    let (script_sig, script_witness) = match kind {
        FirstInput::P2pkh => (
            Builder::default()
                .push_bytes(&signature)
                .push_bytes(&my_pubkey(coin))
                .into_bytes(),
            vec![],
        ),
        FirstInput::P2pk => (Builder::default().push_bytes(&signature).into_bytes(), vec![]),
        FirstInput::P2wpkh => (Default::default(), vec![
            signature.to_vec().into(),
            my_pubkey(coin).into(),
        ]),
    };
    TransactionInput {
        previous_output,
        script_sig,
        sequence: 0,
        script_witness,
    }
}

fn payment_args(swap: &Swap) -> SwapPaymentArgs {
    SwapPaymentArgs {
        time_lock: TIME_LOCK,
        my_pub: swap.my_pub.clone(),
        other_pub: swap.other_pub.clone(),
        secret_hash: swap.secret_hash.clone(),
        amount: 1.into(),
        swap_contract_address: None,
        search_from_block: START_BLOCK,
    }
}

/// A payment of `swap` that spends `spent`, the first one as `first` says. `fee` makes versions of it differ.
fn payment(coin: &UtxoStandardCoin, swap: &Swap, spent: &[OutPoint], first: FirstInput, fee: u64) -> UtxoTx {
    let mut tx = UtxoTx::default();
    tx.version = 1;
    tx.inputs = spent
        .iter()
        .enumerate()
        .map(|(index, spent)| {
            let kind = if index == 0 { first } else { FirstInput::P2pkh };
            input(coin, *spent, kind)
        })
        .collect();
    tx.outputs = vec![swap.payment.outputs[0].clone(), TransactionOutput {
        value: 10_000 - fee,
        script_pubkey: Builder::build_p2pkh(&dhash160(&my_pubkey(coin)).into()).to_bytes(),
    }];
    tx
}

/// Another transaction of the wallet that spends `spent`.
fn foreign_spend(coin: &UtxoStandardCoin, spent: OutPoint) -> UtxoTx {
    let mut tx = UtxoTx::default();
    tx.version = 1;
    tx.inputs = vec![input(coin, spent, FirstInput::P2pkh)];
    tx.outputs = vec![TransactionOutput {
        value: 5_000,
        script_pubkey: Builder::build_p2pkh(&dhash160(b"somebody else").into()).to_bytes(),
    }];
    tx
}

fn script_hash(script: &Script) -> String { hex::encode(electrum_script_hash(script)) }

fn my_p2pkh_history(coin: &UtxoStandardCoin) -> String {
    script_hash(&Builder::build_p2pkh(&dhash160(&my_pubkey(coin)).into()))
}

fn my_p2pk_history(coin: &UtxoStandardCoin) -> String {
    script_hash(&Builder::build_p2pk(
        coin.as_ref().priv_key_policy.key_pair().unwrap().public(),
    ))
}

/// The server shows `listed`, transactions with their heights, in the history of `script_hash`, and nothing in any
/// other history.
fn show(server: &StubServer, script_hash: &str, listed: &[(&UtxoTx, i64)]) {
    server.set_result(GET_HISTORY, json!([]));
    let history: Vec<Json> = listed
        .iter()
        .map(|(tx, height)| json!({"tx_hash": txid_hex(tx), "height": height}))
        .collect();
    server.set_scripthash_result(GET_HISTORY, script_hash, json!(history));
    for (tx, _) in listed {
        server.set_params_result(GET_TX, json!([txid_hex(tx), false]), json!(tx_hex(tx)));
    }
}

fn tx_hex(tx: &UtxoTx) -> String { hex::encode(crate::Transaction::tx_hex(tx)) }

/// The verbose answer for `tx` with `confirmations`.
fn verbose(tx: &UtxoTx, confirmations: u32) -> Json {
    json!({
        "hex": tx_hex(tx),
        "txid": txid_hex(tx),
        "version": 1,
        "locktime": 0,
        "vin": [],
        "vout": [],
        "confirmations": confirmations,
    })
}

fn show_verbose(server: &StubServer, tx: &UtxoTx, confirmations: u32) {
    server.set_params_result(GET_TX, json!([txid_hex(tx), true]), verbose(tx, confirmations));
}

/// A coin over two servers that must agree, the servers, and the swap.
struct Fixture {
    coin: UtxoStandardCoin,
    servers: Vec<StubServer>,
    swap: Swap,
}

impl Fixture {
    async fn new() -> Fixture {
        let servers = start_servers(2).await;
        for server in servers.iter() {
            server.set_result(GET_HISTORY, json!([]));
        }
        let coin = utxo_coin_from_fields(adopted_fields(&[&servers[0], &servers[1]], None));
        Fixture {
            coin,
            servers,
            swap: Swap::new(),
        }
    }

    fn show_on_both(&self, script_hash: &str, listed: &[(&UtxoTx, i64)]) {
        for server in self.servers.iter() {
            show(server, script_hash, listed);
        }
    }

    async fn is_dead(&self, saved: &UtxoTx) -> Result<bool, String> {
        self.coin
            .is_saved_payment_dead(&crate::Transaction::tx_hex(saved), &payment_args(&self.swap))
            .await
    }

    fn saved(&self) -> UtxoTx {
        payment(
            &self.coin,
            &self.swap,
            &[outpoint(1), outpoint(2)],
            FirstInput::P2pkh,
            1_000,
        )
    }

    /// The own record of the coin holds `spender` as a transaction it sent, which spends `spent`.
    async fn record(&self, spent: OutPoint, spender: &UtxoTx) {
        let input = crate::utxo::rpc_clients::UnspentInfo {
            outpoint: spent,
            value: 10_000,
            height: None,
            confirmation: crate::utxo::rpc_clients::UnspentConfirmation::NotKnown,
        };
        let record = &self.coin.as_ref().recently_spent_outpoints;
        record
            .lock()
            .await
            .add_spent(vec![input], spender.hash(), spender.outputs.clone());
    }
}

/// Another transaction in a block spends the first input: the payment is dead. Each server is asked for the history
/// and for the one transaction of it that is in a block since the swap started.
#[test]
fn a_payment_whose_first_input_a_foreign_transaction_in_a_block_spends_is_dead() {
    block_on(async {
        let f = Fixture::new().await;
        let spender = foreign_spend(&f.coin, outpoint(1));
        let older = foreign_spend(&f.coin, outpoint(9));
        f.show_on_both(&my_p2pkh_history(&f.coin), &[(&older, 99), (&spender, 100)]);

        assert_eq!(f.is_dead(&f.saved()).await, Ok(true));
        for server in f.servers.iter() {
            assert_eq!(server.requests(GET_HISTORY), 1);
            assert_eq!(server.request_params(GET_TX), vec![json!([txid_hex(&spender), false])]);
        }
    });
}

/// What is not shown is not dead: nothing spends the first input, its spender only waits, it was mined before the swap
/// started, or only the second input is spent.
#[test]
fn a_payment_is_not_dead_while_no_block_spends_its_first_input() {
    block_on(async {
        let f = Fixture::new().await;
        let history = my_p2pkh_history(&f.coin);
        let spender = foreign_spend(&f.coin, outpoint(1));
        let of_second_input = foreign_spend(&f.coin, outpoint(2));
        let cases: [(&str, Vec<(&UtxoTx, i64)>); 5] = [
            ("nothing is listed", vec![]),
            ("the spender waits", vec![(&spender, 0)]),
            ("the spender waits behind another", vec![(&spender, -1)]),
            ("mined before the swap", vec![(&spender, 99)]),
            ("the second input is spent", vec![(&of_second_input, 101)]),
        ];
        for (case, listed) in cases {
            f.show_on_both(&history, &listed);
            assert_eq!(f.is_dead(&f.saved()).await, Ok(false), "{case}");
        }
    });
}

/// A spender that is itself a payment of this swap, an earlier version or the saved one, is no proof of death.
#[test]
fn a_version_of_the_payment_in_a_block_does_not_make_it_dead() {
    block_on(async {
        let f = Fixture::new().await;
        let saved = f.saved();
        let earlier = payment(&f.coin, &f.swap, &[outpoint(1)], FirstInput::P2pkh, 500);
        for version in [&earlier, &saved] {
            f.show_on_both(&my_p2pkh_history(&f.coin), &[(version, 101)]);
            assert_eq!(f.is_dead(&saved).await, Ok(false));
        }
    });
}

/// Two servers that do not agree, a server that gives an error, and bytes that are not those of the listed id decide
/// nothing.
#[test]
fn servers_that_do_not_agree_on_the_spender_decide_nothing() {
    block_on(async {
        let f = Fixture::new().await;
        let history = my_p2pkh_history(&f.coin);
        let spender = foreign_spend(&f.coin, outpoint(1));

        show(&f.servers[0], &history, &[(&spender, 101)]);
        show(&f.servers[1], &history, &[]);
        assert!(f.is_dead(&f.saved()).await.is_err(), "one server shows no spender");

        show(&f.servers[1], &history, &[(&spender, 0)]);
        assert!(f.is_dead(&f.saved()).await.is_err(), "on one server the spender waits");

        show(&f.servers[1], &history, &[(&spender, 101)]);
        f.servers[1].set_error(GET_HISTORY, "history too large");
        assert!(f.is_dead(&f.saved()).await.is_err(), "one server gives an error");

        f.servers[1].clear_error(GET_HISTORY);
        let other = foreign_spend(&f.coin, outpoint(3));
        let of_spender = json!([txid_hex(&spender), false]);
        for server in f.servers.iter() {
            server.set_params_result(GET_TX, of_spender.clone(), json!(tx_hex(&other)));
        }
        assert!(
            f.is_dead(&f.saved()).await.is_err(),
            "the bytes are of another transaction"
        );

        for server in f.servers.iter() {
            server.set_params_result(GET_TX, of_spender.clone(), json!("00ff"));
        }
        assert!(f.is_dead(&f.saved()).await.is_err(), "the spender cannot be read");
    });
}

/// An output that pays the public key itself has its history under another script hash than the address.
#[test]
fn a_first_input_that_spends_a_public_key_output_is_looked_up_under_its_own_script() {
    block_on(async {
        let f = Fixture::new().await;
        let saved = payment(&f.coin, &f.swap, &[outpoint(1)], FirstInput::P2pk, 1_000);
        let spender = foreign_spend(&f.coin, outpoint(1));
        f.show_on_both(&my_p2pk_history(&f.coin), &[(&spender, 0)]);
        assert_eq!(f.is_dead(&saved).await, Ok(false), "the spender waits");
        f.show_on_both(&my_p2pk_history(&f.coin), &[(&spender, 101)]);
        assert_eq!(f.is_dead(&saved).await, Ok(true));
    });
}

/// A witness input is looked up under the script of its address; an input whose script is not known decides nothing.
#[test]
fn a_witness_input_is_looked_up_and_an_unknown_one_decides_nothing() {
    block_on(async {
        let f = Fixture::new().await;
        let mut saved = payment(&f.coin, &f.swap, &[outpoint(1)], FirstInput::P2wpkh, 1_000);
        let spender = foreign_spend(&f.coin, outpoint(1));
        let script = Builder::build_witness_script(&AddressHashEnum::AddressHash(dhash160(&my_pubkey(&f.coin))));
        f.show_on_both(&script_hash(&script), &[(&spender, 101)]);
        assert_eq!(f.is_dead(&saved).await, Ok(true));

        saved.inputs[0].script_witness.push(vec![1].into());
        assert!(f.is_dead(&saved).await.is_err());
        saved.inputs.clear();
        assert!(f.is_dead(&saved).await.is_err(), "a payment without an input");
    });
}

/// The coin's own record of its sends knows the spender: the servers are asked for that transaction only.
#[test]
fn the_own_record_names_the_spender() {
    block_on(async {
        let f = Fixture::new().await;
        let spender = foreign_spend(&f.coin, outpoint(1));
        f.record(outpoint(1), &spender).await;
        // A send that spends an output of the first one: the record still knows the spender of the first input.
        let next = foreign_spend(&f.coin, OutPoint {
            hash: spender.hash(),
            index: 0,
        });
        f.record(
            OutPoint {
                hash: spender.hash(),
                index: 0,
            },
            &next,
        )
        .await;

        for (confirmations, dead) in [(0, false), (1, true)] {
            for server in f.servers.iter() {
                show_verbose(server, &spender, confirmations);
            }
            assert_eq!(f.is_dead(&f.saved()).await, Ok(dead), "{confirmations} confirmations");
        }
        for server in f.servers.iter() {
            assert_eq!(server.requests(GET_HISTORY), 0, "the history is not needed");
        }

        // The recorded spender is no longer on the chain, and another one is: the history shows it.
        for server in f.servers.iter() {
            server.clear_params_rules(GET_TX);
            server.set_error(GET_TX, "No such mempool or blockchain transaction");
        }
        assert_eq!(f.is_dead(&f.saved()).await, Ok(false));
        let mut replacement = spender.clone();
        replacement.outputs[0].value = 4_000;
        for server in f.servers.iter() {
            server.clear_error(GET_TX);
        }
        f.show_on_both(&my_p2pkh_history(&f.coin), &[(&replacement, 101)]);
        assert_eq!(f.is_dead(&f.saved()).await, Ok(true));
    });
}

/// The own record names a version of the payment: an accepted payment is not dead.
#[test]
fn a_recorded_version_of_the_payment_is_no_proof_of_death() {
    block_on(async {
        let f = Fixture::new().await;
        let earlier = payment(&f.coin, &f.swap, &[outpoint(1)], FirstInput::P2pkh, 500);
        f.record(outpoint(1), &earlier).await;
        for server in f.servers.iter() {
            show_verbose(server, &earlier, 3);
        }
        assert_eq!(f.is_dead(&f.saved()).await, Ok(false));
    });
}

/// A daemon that answers the calls of the check: the wallet's transactions since a block with their confirmations.
fn daemon(listed: Vec<(UtxoTx, i64)>) -> (UtxoStandardCoin, Arc<StdMutex<Vec<String>>>) {
    let calls = Arc::new(StdMutex::new(Vec::new()));
    let noted = calls.clone();
    let port = serve(move |request| {
        let body = request.split("\r\n\r\n").nth(1).unwrap();
        let call: Json = serde_json::from_str(body).unwrap();
        let (method, params) = (call["method"].as_str().unwrap(), &call["params"]);
        noted.lock().unwrap().push(format!("{method} {params}"));
        let result = match method {
            "getblockhash" => json!("aa".repeat(32)),
            "listsinceblock" => {
                let items: Vec<Json> = listed
                    .iter()
                    // One item for each output of the wallet.
                    .flat_map(|(tx, confirmations)| vec![(tx, *confirmations); 2])
                    .map(|(tx, confirmations)| {
                        json!({
                            "category": "send", "amount": -1.0, "vout": 0, "timereceived": 1,
                            "confirmations": confirmations, "txid": txid_hex(tx),
                            "blockhash": "bb".repeat(32), "walletconflicts": ["cc".repeat(32)],
                        })
                    })
                    .collect();
                json!({"transactions": items, "lastblock": "aa".repeat(32)})
            },
            "getrawtransaction" => {
                let tx = listed.iter().find(|(tx, _)| params[0] == json!(txid_hex(tx)));
                json!(tx.map(|(tx, _)| tx_hex(tx)).unwrap())
            },
            _ => Json::Null,
        };
        let answer = json!({"result": result, "error": null, "id": call["id"]});
        http_response("200 OK", "application/json", answer.to_string().as_bytes())
    });
    let client = NativeClient(Arc::new(NativeClientImpl {
        coin_ticker: "RIN".to_owned(),
        uri: format!("http://127.0.0.1:{port}"),
        auth: "Basic cnBjdXNlcjpycGNzZWNyZXQ=".to_owned(),
        ..Default::default()
    }));
    let fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Native(client), None, false);
    (utxo_coin_from_fields(fields), calls)
}

/// An own daemon answers for itself: the wallet's transactions in a block since the one the swap started at.
#[test]
fn an_own_daemon_answers_for_itself() {
    let swap = Swap::new();
    let (signer, _) = daemon(vec![]);
    let saved = payment(&signer, &swap, &[outpoint(1)], FirstInput::P2pkh, 1_000);
    let spender = foreign_spend(&signer, outpoint(1));
    let version = payment(&signer, &swap, &[outpoint(1)], FirstInput::P2pkh, 500);
    for (case, listed, dead) in [
        ("nothing is listed", vec![], false),
        ("the spender is in a block", vec![(spender.clone(), 1)], true),
        ("the spender waits", vec![(spender.clone(), 0)], false),
        ("the spender lost against another", vec![(spender, -2)], false),
        ("a version of the payment", vec![(version, 5)], false),
    ] {
        let mined = listed.iter().filter(|(_, confirmations)| *confirmations >= 1).count();
        let (coin, calls) = daemon(listed);
        let answer = block_on(coin.is_saved_payment_dead(&crate::Transaction::tx_hex(&saved), &payment_args(&swap)));
        assert_eq!(answer, Ok(dead), "{case}");
        let calls = calls.lock().unwrap();
        assert_eq!(calls[0], "getblockhash [99]", "from the block the swap started at");
        assert!(calls[1].starts_with("listsinceblock "));
        assert_eq!(calls.len(), 2 + mined, "{case}: {calls:?}");
    }
}

/// A daemon that cannot be asked decides nothing.
#[test]
fn a_daemon_that_gives_an_error_decides_nothing() {
    let port = serve(|_| http_response("500 Internal Server Error", "application/json", b"{}"));
    let client = NativeClient(Arc::new(NativeClientImpl {
        uri: format!("http://127.0.0.1:{port}"),
        ..Default::default()
    }));
    let coin = utxo_coin_from_fields(utxo_coin_fields_for_test(
        UtxoRpcClientEnum::Native(client),
        None,
        false,
    ));
    let swap = Swap::new();
    let saved = payment(&coin, &swap, &[outpoint(1)], FirstInput::P2pkh, 1_000);
    let answer = block_on(coin.is_saved_payment_dead(&serialize(&saved).take(), &payment_args(&swap)));
    assert!(answer.is_err());
}
