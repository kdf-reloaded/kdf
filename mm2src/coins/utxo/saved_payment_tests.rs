//! The payments of a legacy swap that are saved before their broadcast, for the standard UTXO coins, QTUM and BCH,
//! against a scripted Electrum server. No wait and no public network.

use super::order_posting_latency::{my_address, script_hashes_of_test_coin};
use super::*;
use crate::answer_stub::{http_response, serve};
use crate::saved_fee::{SaveSignedFee, SIGNED_PAYMENT_NOT_SAVED};
use crate::saved_payment::{refused_for_unconfirmed_chain, SwapPaymentArgs};
use crate::utxo::bch::bch_coin_over_fields_for_test;
use crate::utxo::min_fee_retry::MinFeeRetry;
use crate::utxo::rpc_clients::electrum_rpc_client::electrum_client_over_stub;
use crate::utxo::rpc_clients::electrum_stub_server::StubServer;
use crate::utxo::utxo_common::read_utxo_tx;
use crate::utxo::utxo_swap_evidence_tests::txid_hex;
use crate::MmCoinEnum;
use std::sync::Mutex as StdMutex;

const BROADCAST: &str = "blockchain.transaction.broadcast";
const GET_TX: &str = "blockchain.transaction.get";
const GET_HISTORY: &str = "blockchain.scripthash.get_history";
const LIST_UNSPENT: &str = "blockchain.scripthash.listunspent";
const CHAIN_REFUSAL: &str = "the transaction was rejected by network rules.\n\n64: too-long-mempool-chain, too many \
                             unconfirmed ancestors [limit: 25]";
const MIN_FEE_REFUSAL: &str = "66: insufficient fee";
const VALUE: u64 = 900_000;

/// The coin families whose payment goes through the common UTXO send.
const FAMILIES: [&str; 3] = ["UTXO", "QTUM", "BCH"];

/// A coin of one family over a scripted server that lists one unspent output of the address, accepts every broadcast
/// and shows no transaction asked for by id, unless a test scripts otherwise.
struct Fixture {
    coin: MmCoinEnum,
    server: Arc<StubServer>,
    saved: Arc<StdMutex<Vec<Vec<u8>>>>,
    /// How many broadcasts the server had been asked for at each save.
    broadcasts_before: Arc<StdMutex<Vec<usize>>>,
}

fn txid(seed: u8) -> String { hex::encode([seed; 32]) }

fn outpoint(seed: u8) -> OutPoint {
    OutPoint {
        hash: [seed; 32].into(),
        index: 0,
    }
}

/// The payment of the swap whose secret hash is made of `seed`.
fn payment(seed: u8) -> SwapPaymentArgs {
    let key = |seed: u8| {
        let private = Private {
            prefix: 0,
            secret: [seed; 32].into(),
            compressed: true,
            checksum_type: ChecksumType::DSHA256,
        };
        KeyPair::from_private(private).unwrap().public().to_vec()
    };
    SwapPaymentArgs {
        time_lock: 1_700_000_000,
        my_pub: key(11),
        other_pub: key(12),
        secret_hash: vec![seed; 20],
        amount: "0.001".parse().unwrap(),
        swap_contract_address: None,
        search_from_block: 100,
    }
}

fn fixture(family: &str) -> Fixture {
    let (p2pkh_hash, p2pk_hash) = script_hashes_of_test_coin(false);
    let (client, server) = electrum_client_over_stub(|server| {
        server.set_scripthash_result(LIST_UNSPENT, &p2pk_hash, json!([]));
        list(server, &p2pkh_hash, &[(&txid(1), 0, VALUE)]);
        server.set_result(BROADCAST, json!("ab".repeat(32)));
        server.set_result(GET_HISTORY, json!([]));
        server.set_error(GET_TX, "No such mempool or blockchain transaction");
    });
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Electrum(client), None, false);
    fields.tx_fee = TxFee::FixedPerKb(1000);
    fields.conf.min_fee_retry = MinFeeRetry::new(true);
    let coin = match family {
        "UTXO" => utxo_coin_from_fields(fields).into(),
        "QTUM" => QtumCoin::from(UtxoArc::new(fields)).into(),
        "BCH" => bch_coin_over_fields_for_test(fields).into(),
        _ => unreachable!("{family} is not a family of these tests"),
    };
    Fixture {
        coin,
        server: Arc::new(server),
        saved: Arc::default(),
        broadcasts_before: Arc::default(),
    }
}

/// The server lists `outputs`, each an id, an index and a value, as the unspent outputs of the address.
fn list(server: &StubServer, script_hash: &str, outputs: &[(&str, u32, u64)]) {
    let listed: Vec<Json> = outputs
        .iter()
        .map(|(id, index, value)| json!({"tx_hash": id, "tx_pos": index, "height": 10, "value": value}))
        .collect();
    server.set_scripthash_result(LIST_UNSPENT, script_hash, json!(listed));
}

impl Fixture {
    /// Sends a new payment; the save answers with an error from its call number `fails_from` on.
    fn pay(&self, payment: &SwapPaymentArgs, fails_from: usize) -> Result<TransactionEnum, TransactionErr> {
        let (server, saved, before) = (self.server.clone(), self.saved.clone(), self.broadcasts_before.clone());
        let save: SaveSignedFee = Arc::new(move |bytes: Vec<u8>| {
            before.lock().unwrap().push(server.requests(BROADCAST));
            let mut saved = saved.lock().unwrap();
            saved.push(bytes);
            let answer = if saved.len() >= fails_from {
                Err("the record could not be written".to_owned())
            } else {
                Ok(())
            };
            Box::pin(futures::future::ready(answer))
        });
        block_on(self.coin.send_payment_saved_first(payment, save)).expect("the coin saves its payment first")
    }

    fn saved(&self) -> Vec<Vec<u8>> { self.saved.lock().unwrap().clone() }

    fn broadcast(&self) -> Vec<Vec<u8>> {
        self.server
            .request_params(BROADCAST)
            .iter()
            .map(|params| hex::decode(params[0].as_str().expect("the broadcast carries the hex")).unwrap())
            .collect()
    }

    fn is_dead(&self, bytes: &[u8], payment: &SwapPaymentArgs) -> bool {
        block_on(self.coin.is_saved_payment_dead(bytes, payment)).unwrap()
    }

    /// The server shows `tx` in a block of the history of the address.
    fn mine(&self, tx: &UtxoTx) {
        let (p2pkh_hash, _) = script_hashes_of_test_coin(false);
        let history = json!([{"tx_hash": txid_hex(tx), "height": 101}]);
        self.server.set_scripthash_result(GET_HISTORY, &p2pkh_hash, history);
        let bytes = json!(hex::encode(tx.tx_hex()));
        // QTUM asks for the verbose transaction too, when it lists the outputs that are mature.
        let verbose = json!({
            "hex": bytes,
            "txid": txid_hex(tx),
            "version": 1,
            "locktime": 0,
            "vin": [],
            "vout": [],
            "confirmations": 1,
        });
        // The error wins over the answers scripted for one transaction.
        self.server.clear_error(GET_TX);
        self.server
            .set_params_result(GET_TX, json!([txid_hex(tx), false]), bytes);
        self.server
            .set_params_result(GET_TX, json!([txid_hex(tx), true]), verbose);
    }
}

fn tx_of(bytes: &[u8]) -> UtxoTx { read_utxo_tx(bytes).unwrap() }

fn inputs_of(bytes: &[u8]) -> Vec<OutPoint> { tx_of(bytes).inputs.iter().map(|input| input.previous_output).collect() }

/// Every version of the payment is saved before its own broadcast, and the saved bytes are the broadcast bytes. The
/// versions share their first input, on which the check whether the payment is dead relies: a higher fee needs more
/// inputs here, and they come after the earlier ones.
#[test]
fn each_version_of_the_payment_is_saved_before_its_broadcast_and_spends_the_first_input() {
    for family in FAMILIES {
        let f = fixture(family);
        let (p2pkh_hash, _) = script_hashes_of_test_coin(false);
        // In spending order. The payment is 100,000; each raised rate needs one more output.
        f.server.set_scripthash_result(
            LIST_UNSPENT,
            &p2pkh_hash,
            json!([
                {"tx_hash": txid(1), "tx_pos": 0, "height": 10, "value": 100_300},
                {"tx_hash": txid(2), "tx_pos": 0, "height": 0, "value": 2_300},
                {"tx_hash": txid(3), "tx_pos": 0, "height": 0, "value": 50_000},
            ]),
        );
        f.server.set_error_times(BROADCAST, MIN_FEE_REFUSAL, 2);

        let sent = f.pay(&payment(1), usize::MAX).unwrap();

        assert_eq!(*f.broadcasts_before.lock().unwrap(), vec![0, 1, 2], "{family}");
        assert_eq!(f.saved(), f.broadcast(), "{family}");
        assert_eq!(f.saved().last(), Some(&sent.tx_hex()), "{family}");
        for (index, version) in f.saved().iter().enumerate() {
            let expected: Vec<_> = (1..=index as u8 + 1).map(outpoint).collect();
            assert_eq!(inputs_of(version), expected, "{family}");
        }
    }
}

/// A save that fails broadcasts nothing; the error is a plain one that speaks of a payment.
#[test]
fn a_payment_that_is_not_saved_is_not_broadcast() {
    for family in FAMILIES {
        let f = fixture(family);
        match f.pay(&payment(1), 1).unwrap_err() {
            TransactionErr::Plain(text) => assert!(text.contains(SIGNED_PAYMENT_NOT_SAVED), "{family}: {text}"),
            _ => panic!("{family}: a payment that was not saved answers a plain error"),
        }
        assert_eq!(f.saved().len(), 1, "{family}");
        assert_eq!(f.server.requests(BROADCAST), 0, "{family}: nothing was broadcast");
    }
}

/// The first version was saved, broadcast and refused for its fee; the second could not be saved. The error is plain,
/// although a node may have the first version: the swap takes that one from its record.
#[test]
fn a_second_version_that_is_not_saved_answers_a_plain_error() {
    for family in FAMILIES {
        let f = fixture(family);
        f.server.set_error_times(BROADCAST, MIN_FEE_REFUSAL, 1);
        match f.pay(&payment(1), 2).unwrap_err() {
            TransactionErr::Plain(text) => assert!(text.contains(SIGNED_PAYMENT_NOT_SAVED), "{family}: {text}"),
            _ => panic!("{family}: a version that was not saved answers a plain error"),
        }
        assert_eq!(f.saved().len(), 2, "{family}");
        assert_eq!(
            f.broadcast(),
            f.saved()[..1],
            "{family}: only the first version was broadcast"
        );
    }
}

/// A refusal for the unconfirmed chain keeps the transaction and is recognized, of the first version and of the last
/// one of a retry at a raised fee rate. The same bytes are accepted after the block, and nothing is signed for that.
#[test]
fn a_payment_refused_for_the_chain_is_sent_again_with_the_same_bytes() {
    for family in FAMILIES {
        for min_fee_refusals in [0, 1, 2] {
            let f = fixture(family);
            f.server.set_error(BROADCAST, CHAIN_REFUSAL);
            f.server.set_error_times(BROADCAST, MIN_FEE_REFUSAL, min_fee_refusals);

            let err = f.pay(&payment(1), usize::MAX).unwrap_err();

            let last = f.saved().last().unwrap().clone();
            assert_eq!(f.saved().len(), min_fee_refusals + 1, "{family}");
            assert_eq!(
                err.get_tx().expect("the error keeps the payment").tx_hex(),
                last,
                "{family}"
            );
            assert!(refused_for_unconfirmed_chain(&err), "{family}: {err:?}");

            f.server.clear_error(BROADCAST);
            let sent = block_on(f.coin.broadcast_saved_payment(&last)).unwrap().unwrap();
            assert_eq!(sent.tx_hex(), last, "{family}");
            assert_eq!(f.broadcast().last(), Some(&last), "{family}: the same bytes");
            assert_eq!(f.saved().len(), min_fee_refusals + 1, "{family}: nothing was signed");
        }
    }
}

/// Two payments are built on one output, and both are refused for the chain. The first is mined: the second is dead,
/// and its new version spends another output, the change of the first one. Wherever the new version is valid the old one
/// is not, since the first payment and the old version spend the same output.
#[test]
fn a_payment_whose_output_another_payment_spent_in_a_block_is_signed_anew_once() {
    for family in FAMILIES {
        let f = fixture(family);
        f.server.set_error(BROADCAST, CHAIN_REFUSAL);
        let (first, second) = (payment(1), payment(2));
        f.pay(&first, usize::MAX).unwrap_err();
        f.pay(&second, usize::MAX).unwrap_err();
        let saved = f.saved();
        assert_eq!(inputs_of(&saved[0]), vec![outpoint(1)], "{family}");
        assert_eq!(inputs_of(&saved[1]), vec![outpoint(1)], "{family}");
        assert!(
            !f.is_dead(&saved[1], &second),
            "{family}: no block spends the output yet"
        );

        let mined = tx_of(&saved[0]);
        f.mine(&mined);
        assert!(
            !f.is_dead(&saved[0], &first),
            "{family}: the mined payment is a version of itself"
        );
        assert!(f.is_dead(&saved[1], &second), "{family}");

        let (p2pkh_hash, _) = script_hashes_of_test_coin(false);
        let change = mined.outputs.len() - 1;
        let change_value = mined.outputs[change].value;
        list(&f.server, &p2pkh_hash, &[(
            &txid_hex(&mined),
            change as u32,
            change_value,
        )]);
        f.server.clear_error(BROADCAST);
        let anew = f.pay(&second, usize::MAX).unwrap().tx_hex();
        assert_eq!(f.saved().len(), 3, "{family}: one new version");
        assert_eq!(
            inputs_of(&anew),
            vec![OutPoint {
                hash: mined.hash(),
                index: change as u32
            }],
            "{family}"
        );
    }
}

/// Several versions, the last one refused for the chain: its second input spent in a block proves nothing, since an
/// earlier version does not need it. The first input spent in a block does.
#[test]
fn only_the_first_input_of_several_versions_decides() {
    for family in FAMILIES {
        let f = fixture(family);
        let (p2pkh_hash, _) = script_hashes_of_test_coin(false);
        list(&f.server, &p2pkh_hash, &[(&txid(1), 0, 100_300), (&txid(2), 0, 50_000)]);
        f.server.set_error(BROADCAST, CHAIN_REFUSAL);
        f.server.set_error_times(BROADCAST, MIN_FEE_REFUSAL, 1);
        let payment = payment(1);
        f.pay(&payment, usize::MAX).unwrap_err();
        let saved = f.saved();
        assert_eq!(saved.len(), 2, "{family}");
        assert_eq!(
            inputs_of(&saved[0])[0],
            inputs_of(&saved[1])[0],
            "{family}: the shared input"
        );
        assert_eq!(
            inputs_of(&saved[1]).len(),
            2,
            "{family}: the last version needs a second input"
        );
        let other = |input: OutPoint| {
            let mut tx = tx_of(&saved[1]);
            tx.inputs.retain(|spent| spent.previous_output == input);
            tx.outputs
                .retain(|output| output.script_pubkey[0] != Opcode::OP_HASH160 as u8);
            tx
        };
        f.mine(&other(inputs_of(&saved[1])[1]));
        assert!(!f.is_dead(&saved[1], &payment), "{family}: the second input");
        f.mine(&other(inputs_of(&saved[1])[0]));
        assert!(f.is_dead(&saved[1], &payment), "{family}: the first input");
    }
}

/// A saved payment that no server takes keeps its error, and the output is still offered; an accepted one is entered as
/// spent, with the spender that the dead check asks for.
#[test]
fn the_resend_enters_an_accepted_payment_as_spent_and_a_refused_one_not() {
    let saved = {
        let f = fixture("UTXO");
        f.pay(&payment(1), usize::MAX).unwrap().tx_hex()
    };
    let f = fixture("UTXO");
    let MmCoinEnum::UtxoCoin(coin) = &f.coin else {
        unreachable!("the standard coin")
    };
    let offered = || -> Vec<OutPoint> {
        let (unspents, _guard) = block_on(coin.get_unspent_ordered_list(&my_address(coin))).unwrap();
        unspents.into_iter().map(|unspent| unspent.outpoint).collect()
    };
    let spender = || block_on(coin.as_ref().recently_spent_outpoints.lock()).spender_of(&outpoint(1));

    f.server.set_error(BROADCAST, CHAIN_REFUSAL);
    let err = block_on(f.coin.broadcast_saved_payment(&saved)).unwrap().unwrap_err();
    assert!(err.get_plain_text_format().contains("too-long-mempool-chain"));
    assert_eq!(offered(), vec![outpoint(1)]);
    assert_eq!(spender(), None);

    f.server.clear_error(BROADCAST);
    block_on(f.coin.broadcast_saved_payment(&saved)).unwrap().unwrap();
    assert!(!offered().contains(&outpoint(1)), "the payment's input is spent");
    assert_eq!(spender(), Some(tx_of(&saved).hash()));
}

/// In native mode the daemon is told the address of the payment script before the payment is saved and sent.
#[test]
fn a_daemon_is_told_the_payment_address_before_the_send() {
    let calls = Arc::new(StdMutex::new(Vec::new()));
    let noted = calls.clone();
    let port = serve(move |request| {
        let call: Json = json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let method = call["method"].as_str().unwrap().to_owned();
        let result = match method.as_str() {
            "listunspent" => json!([{
                "txid": txid(1), "vout": 0, "address": "RQq6fWoy8aGGMLjvRfMY5mBNVm2RQxJyLa", "account": "",
                "scriptPubKey": "", "amount": 0.009, "confirmations": 10, "spendable": true,
            }]),
            "sendrawtransaction" => json!("ab".repeat(32)),
            _ => Json::Null,
        };
        noted.lock().unwrap().push(method);
        let answer = json!({"result": result, "error": null, "id": call["id"]});
        http_response("200 OK", "application/json", answer.to_string().as_bytes())
    });
    let client = NativeClient(Arc::new(NativeClientImpl {
        coin_ticker: "RIN".to_owned(),
        uri: format!("http://127.0.0.1:{port}"),
        auth: "Basic cnBjdXNlcjpycGNzZWNyZXQ=".to_owned(),
        ..Default::default()
    }));
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Native(client), None, false);
    fields.tx_fee = TxFee::FixedPerKb(1000);
    let coin = utxo_coin_from_fields(fields);
    let at_save = calls.clone();
    let save: SaveSignedFee = Arc::new(move |_| {
        at_save.lock().unwrap().push("saved".to_owned());
        Box::pin(futures::future::ready(Ok(())))
    });

    block_on(coin.send_payment_saved_first(&payment(1), save))
        .unwrap()
        .unwrap();

    let calls = calls.lock().unwrap();
    let position = |what: &str| calls.iter().position(|call| call == what);
    assert!(position("importaddress").is_some(), "{calls:?}");
    assert!(position("importaddress") < position("saved"), "{calls:?}");
    assert!(position("saved") < position("sendrawtransaction"), "{calls:?}");
}
