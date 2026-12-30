//! CRD ch.51 R27 for the UTXO common helper (the standard UTXO coins, BCH and QTUM), against a scripted Electrum
//! server: the taker fee is signed once, handed to the swap's save, and broadcast only once it is saved; a fee step
//! that runs again broadcasts the saved bytes and signs nothing. No wait and no network.

use super::order_posting_latency::{my_address, script_hashes_of_test_coin};
use super::*;
use crate::saved_fee::SaveSignedFee;
use crate::utxo::min_fee_retry::MinFeeRetry;
use crate::utxo::rpc_clients::electrum_rpc_client::electrum_client_over_stub;
use crate::utxo::rpc_clients::electrum_stub_server::StubServer;
use crate::utxo::utxo_common::read_utxo_tx;
use std::sync::Mutex as StdMutex;

const LISTED_VALUE: u64 = 900_000;
const BROADCAST: &str = "blockchain.transaction.broadcast";
const LOOK: &str = "blockchain.transaction.get";
const NOT_SHOWN: &str = "No such mempool or blockchain transaction";

/// The refusal of a DASH server for a 226-byte transaction at 1,000 per kilobyte.
const DASH_REFUSAL: &str = "the transaction was rejected by network rules.\n\nmempool min fee not met, 226 < 704\n";

/// A coin over a scripted server that lists one unspent output of the coin's address, accepts every broadcast and
/// shows no transaction asked for by id, unless a test scripts otherwise.
fn coin_over_stub() -> (UtxoStandardCoin, Arc<StubServer>) {
    let (p2pkh_hash, p2pk_hash) = script_hashes_of_test_coin(false);
    let (client, server) = electrum_client_over_stub(|server| {
        server.set_scripthash_result(
            "blockchain.scripthash.listunspent",
            &p2pkh_hash,
            json!([{"tx_hash": "01".repeat(32), "tx_pos": 0, "height": 10, "value": LISTED_VALUE}]),
        );
        server.set_scripthash_result("blockchain.scripthash.listunspent", &p2pk_hash, json!([]));
        server.set_result(BROADCAST, json!("ab".repeat(32)));
        server.set_error(LOOK, NOT_SHOWN);
    });
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Electrum(client), None, false);
    fields.tx_fee = TxFee::FixedPerKb(1000);
    fields.conf.min_fee_retry = MinFeeRetry::new(true);
    (utxo_coin_from_fields(fields), Arc::new(server))
}

fn fee_outputs() -> Vec<TransactionOutput> {
    vec![TransactionOutput {
        value: 100_000,
        script_pubkey: Builder::build_p2pkh(&Address::from("RQq6fWoy8aGGMLjvRfMY5mBNVm2RQxJyLa").hash).to_bytes(),
    }]
}

/// Every transaction the server was asked to broadcast, in order.
fn broadcast_txs(server: &StubServer) -> Vec<UtxoTx> {
    server
        .request_params(BROADCAST)
        .iter()
        .map(|params| {
            let bytes = hex::decode(params[0].as_str().expect("the broadcast carries the hex")).unwrap();
            read_utxo_tx(&bytes).unwrap()
        })
        .collect()
}

fn listing(coin: &UtxoStandardCoin) -> Vec<UnspentInfo> {
    let (unspents, _guard) = block_on(coin.get_unspent_ordered_list(&my_address(coin))).unwrap();
    unspents
}

/// The outpoints the listing offers to the next send.
fn listed_outpoints(coin: &UtxoStandardCoin) -> Vec<OutPoint> {
    listing(coin).into_iter().map(|unspent| unspent.outpoint).collect()
}

/// The one output the server lists.
fn listed_outpoint() -> OutPoint {
    OutPoint {
        hash: [1u8; 32].into(),
        index: 0,
    }
}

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

/// A fee signed and accepted by the server of another coin over the same wallet: the bytes a swap saved before a
/// restart.
fn fee_signed_elsewhere() -> UtxoTx {
    let (coin, server) = coin_over_stub();
    let (save, _) = noting_save(&server, false);
    block_on(send_outputs_from_my_address_saving(coin, fee_outputs(), Some(save))).unwrap()
}

/// The signed fee is handed to the save before the broadcast, and the bytes broadcast are the bytes saved.
#[test]
fn the_signed_fee_is_saved_before_it_is_broadcast() {
    let (coin, server) = coin_over_stub();
    let (save, log) = noting_save(&server, false);

    let sent = block_on(send_outputs_from_my_address_saving(coin, fee_outputs(), Some(save))).unwrap();

    let log = log.lock().unwrap();
    assert_eq!(log.broadcasts_before, vec![0], "the save came before any broadcast");
    assert_eq!(log.saved, vec![sent.tx_hex()]);
    assert_eq!(broadcast_txs(&server), vec![sent]);
}

/// A save that fails broadcasts nothing, and the inputs stay free for the next send.
#[test]
fn a_fee_that_is_not_saved_is_not_broadcast() {
    let (coin, server) = coin_over_stub();
    let (save, log) = noting_save(&server, true);

    let err = block_on(send_outputs_from_my_address_saving(
        coin.clone(),
        fee_outputs(),
        Some(save),
    ))
    .unwrap_err();

    let text = match err {
        TransactionErr::Plain(text) => text,
        _ => panic!("a fee that was not saved answers a plain error"),
    };
    assert!(text.contains(SIGNED_FEE_NOT_SAVED), "{text}");
    assert_eq!(log.lock().unwrap().saved.len(), 1);
    assert_eq!(server.requests(BROADCAST), 0, "nothing was broadcast");
    assert_eq!(listed_outpoints(&coin), vec![listed_outpoint()]);
}

/// The text of a save that fails is never read as a refusal for the fee: the send ends without another version.
#[test]
fn a_failed_save_that_speaks_of_an_insufficient_fee_is_not_a_refusal() {
    let (coin, server) = coin_over_stub();
    let calls = Arc::new(StdMutex::new(0usize));
    let counted = calls.clone();
    let save: SaveSignedFee = Arc::new(move |_bytes: Vec<u8>| {
        *counted.lock().unwrap() += 1;
        Box::pin(futures::future::ready(Err("66: insufficient fee".to_owned())))
    });

    let err = block_on(send_outputs_from_my_address_saving(
        coin.clone(),
        fee_outputs(),
        Some(save),
    ))
    .unwrap_err();

    let text = match err {
        TransactionErr::Plain(text) => text,
        _ => panic!("a fee that was not saved answers a plain error"),
    };
    assert!(text.contains(SIGNED_FEE_NOT_SAVED));
    assert_eq!(*calls.lock().unwrap(), 1, "no other version was signed");
    assert_eq!(server.requests(BROADCAST), 0, "nothing was broadcast");
    assert_eq!(listed_outpoints(&coin), vec![listed_outpoint()]);
}

/// The retry at a raised rate whose save fails: the first version was refused, the second is not broadcast, and the
/// error is a plain one that carries no transaction.
#[test]
fn a_retry_that_is_not_saved_is_not_broadcast() {
    let (coin, server) = coin_over_stub();
    server.set_error_times(BROADCAST, DASH_REFUSAL, 1);
    let calls = Arc::new(StdMutex::new(0usize));
    let counted = calls.clone();
    let save: SaveSignedFee = Arc::new(move |_bytes: Vec<u8>| {
        let mut calls = counted.lock().unwrap();
        *calls += 1;
        let answer = if *calls == 1 {
            Ok(())
        } else {
            Err("the record could not be written".to_owned())
        };
        Box::pin(futures::future::ready(answer))
    });

    let err = block_on(send_outputs_from_my_address_saving(
        coin.clone(),
        fee_outputs(),
        Some(save),
    ))
    .unwrap_err();

    let text = match err {
        TransactionErr::Plain(text) => text,
        _ => panic!("a retry that was not saved answers a plain error"),
    };
    assert!(text.contains(SIGNED_FEE_NOT_SAVED));
    assert!(!text.contains("refused again"), "the second version was not sent");
    assert_eq!(*calls.lock().unwrap(), 2);
    assert_eq!(server.requests(BROADCAST), 1, "only the first version was broadcast");
    assert_eq!(listed_outpoints(&coin), vec![listed_outpoint()]);
}

/// The second step after a refusal that names no minimum, whose save fails: the first two versions were refused, the
/// third is not broadcast, and the error is a plain one that carries no transaction.
#[test]
fn a_second_retry_that_is_not_saved_is_not_broadcast() {
    let (coin, server) = coin_over_stub();
    server.set_error_times(BROADCAST, "66: insufficient fee", 2);
    let calls = Arc::new(StdMutex::new(0usize));
    let counted = calls.clone();
    let save: SaveSignedFee = Arc::new(move |_bytes: Vec<u8>| {
        let mut calls = counted.lock().unwrap();
        *calls += 1;
        let answer = if *calls < 3 {
            Ok(())
        } else {
            Err("the record could not be written".to_owned())
        };
        Box::pin(futures::future::ready(answer))
    });

    let err = block_on(send_outputs_from_my_address_saving(
        coin.clone(),
        fee_outputs(),
        Some(save),
    ))
    .unwrap_err();

    let text = match err {
        TransactionErr::Plain(text) => text,
        _ => panic!("a retry that was not saved answers a plain error"),
    };
    assert!(text.contains(SIGNED_FEE_NOT_SAVED));
    assert!(!text.contains("refused again"), "the third version was not sent");
    assert_eq!(*calls.lock().unwrap(), 3);
    assert_eq!(
        server.requests(BROADCAST),
        2,
        "only the first two versions were broadcast"
    );
    assert_eq!(listed_outpoints(&coin), vec![listed_outpoint()]);
}

/// The retry at a raised rate hands its own transaction to the save before its broadcast: the record holds the
/// bytes about to be broadcast, and the two transactions spend the same input.
#[test]
fn the_retry_after_a_minimum_fee_refusal_is_saved_before_its_broadcast() {
    let (coin, server) = coin_over_stub();
    server.set_error_times(BROADCAST, DASH_REFUSAL, 1);
    let (save, log) = noting_save(&server, false);

    let sent = block_on(send_outputs_from_my_address_saving(coin, fee_outputs(), Some(save))).unwrap();

    let txs = broadcast_txs(&server);
    let log = log.lock().unwrap();
    assert_eq!(log.broadcasts_before, vec![0, 1]);
    assert_eq!(log.saved, vec![txs[0].tx_hex(), txs[1].tx_hex()]);
    assert_eq!(sent, txs[1]);
    assert_eq!(txs[0].inputs[0].previous_output, txs[1].inputs[0].previous_output);
}

/// With two steps after a refusal that names no minimum, every version is saved before its own broadcast. A higher
/// fee needs more inputs here; each version still spends the inputs of all the earlier ones, so no two of them can
/// both be mined.
#[test]
fn each_of_three_versions_of_the_fee_is_saved_before_its_broadcast_and_spends_the_earlier_inputs() {
    let (coin, server) = coin_over_stub();
    let (p2pkh_hash, _) = script_hashes_of_test_coin(false);
    // In spending order. The fee output is 100,000; the first covers it at the normal rate only, the first two at
    // the first step, all three at the limit.
    server.set_scripthash_result(
        "blockchain.scripthash.listunspent",
        &p2pkh_hash,
        json!([
            {"tx_hash": "01".repeat(32), "tx_pos": 0, "height": 10, "value": 100_300},
            {"tx_hash": "02".repeat(32), "tx_pos": 0, "height": 0, "value": 2_300},
            {"tx_hash": "03".repeat(32), "tx_pos": 0, "height": 0, "value": 50_000},
        ]),
    );
    server.set_error_times(BROADCAST, "66: insufficient fee", 2);
    let (save, log) = noting_save(&server, false);

    let sent = block_on(send_outputs_from_my_address_saving(coin, fee_outputs(), Some(save))).unwrap();

    let txs = broadcast_txs(&server);
    let log = log.lock().unwrap();
    assert_eq!(
        log.broadcasts_before,
        vec![0, 1, 2],
        "each save came before its broadcast"
    );
    let broadcast: Vec<_> = txs.iter().map(|tx| tx.tx_hex()).collect();
    assert_eq!(log.saved, broadcast);
    assert_eq!(sent, txs[2]);
    let inputs = |tx: &UtxoTx| -> Vec<OutPoint> { tx.inputs.iter().map(|input| input.previous_output).collect() };
    for (index, tx) in txs.iter().enumerate() {
        assert_eq!(tx.inputs.len(), index + 1);
        assert_eq!(inputs(tx), inputs(&txs[2])[..=index]);
    }
}

/// The first broadcast: an answer that the node already has the transaction counts as sent.
#[test]
fn an_already_known_answer_to_the_first_broadcast_counts_as_sent() {
    let (coin, server) = coin_over_stub();
    server.set_error(
        BROADCAST,
        "the transaction was rejected by network rules.\n\ntxn-already-known",
    );
    let (save, _) = noting_save(&server, false);

    let sent = block_on(send_outputs_from_my_address_saving(coin, fee_outputs(), Some(save))).unwrap();

    assert_eq!(broadcast_txs(&server), vec![sent]);
}

/// The first broadcast: after another error the server is asked once more, and a transaction it shows counts as
/// sent.
#[test]
fn an_error_followed_by_the_fee_being_shown_counts_as_sent() {
    let (coin, server) = coin_over_stub();
    server.set_error(BROADCAST, "connection reset");
    server.clear_error(LOOK);
    server.set_result(LOOK, json!("00"));
    let (save, _) = noting_save(&server, false);

    let sent = block_on(send_outputs_from_my_address_saving(coin, fee_outputs(), Some(save))).unwrap();

    assert_eq!(broadcast_txs(&server), vec![sent]);
    assert_eq!(server.requests(LOOK), 1);
}

/// A fee step that runs again finds the saved fee on the chain: nothing is broadcast and nothing is signed.
#[test]
fn a_saved_fee_the_chain_shows_is_not_broadcast_again() {
    let saved = fee_signed_elsewhere();
    let (coin, server) = coin_over_stub();
    server.clear_error(LOOK);
    server.set_result(LOOK, json!(hex::encode(saved.tx_hex())));

    let sent = block_on(broadcast_saved_utxo_fee(&coin, &saved.tx_hex())).unwrap();

    assert_eq!(sent, saved);
    assert_eq!(server.requests(BROADCAST), 0, "nothing was broadcast");
    assert_eq!(
        server.request_params(LOOK)[0][0],
        json!(hex::encode(saved.hash().reversed().to_vec()))
    );
}

/// A fee step that runs again broadcasts the saved bytes as they are; an "already known" answer counts as sent,
/// and the fee's input is no longer offered to the next send.
#[test]
fn a_saved_fee_answered_as_already_known_counts_as_sent() {
    let saved = fee_signed_elsewhere();
    let (coin, server) = coin_over_stub();
    server.set_error(BROADCAST, "error -27: Transaction already in block chain");

    let sent = block_on(broadcast_saved_utxo_fee(&coin, &saved.tx_hex())).unwrap();

    assert_eq!(sent, saved);
    assert_eq!(
        broadcast_txs(&server),
        vec![saved.clone()],
        "the saved bytes, as they are"
    );
    assert!(
        !listed_outpoints(&coin).contains(&listed_outpoint()),
        "the fee's input is spent"
    );
}

/// A fee step that runs again: after another error the server is asked once more, and a fee it shows counts as
/// sent.
#[test]
fn a_saved_fee_whose_broadcast_fails_but_is_then_shown_counts_as_sent() {
    let saved = fee_signed_elsewhere();
    let (coin, server) = coin_over_stub();
    server.set_error(BROADCAST, "connection reset");
    server.clear_error(LOOK);
    server.set_error_times(LOOK, NOT_SHOWN, 1);
    server.set_result(LOOK, json!(hex::encode(saved.tx_hex())));

    let sent = block_on(broadcast_saved_utxo_fee(&coin, &saved.tx_hex())).unwrap();

    assert_eq!(sent, saved);
    assert_eq!(server.requests(BROADCAST), 1);
    assert_eq!(server.requests(LOOK), 2, "asked first, and once more after the error");
}

/// A saved fee that cannot be broadcast and that the server does not show is an error; the input stays offered.
#[test]
fn a_saved_fee_that_cannot_be_broadcast_and_is_not_shown_is_an_error() {
    let saved = fee_signed_elsewhere();
    let (coin, server) = coin_over_stub();
    server.set_error(BROADCAST, "bad-txns-inputs-missingorspent");

    let err = block_on(broadcast_saved_utxo_fee(&coin, &saved.tx_hex())).unwrap_err();

    assert!(err.get_plain_text_format().contains("bad-txns-inputs-missingorspent"));
    assert_eq!(server.requests(BROADCAST), 1);
    assert_eq!(listed_outpoints(&coin), vec![listed_outpoint()]);
}

/// A refused send without a save keeps its transaction, and neither the text of the error nor its debug form, which
/// names the transaction by its id, holds the content of the transaction.
#[test]
fn a_refused_send_without_a_save_holds_no_bytes_of_its_transaction_in_the_text() {
    let (coin, server) = coin_over_stub();
    server.set_error(BROADCAST, "64: non-final");

    let err = block_on(send_outputs_from_my_address_saving(coin, fee_outputs(), None)).unwrap_err();

    let sent = broadcast_txs(&server);
    assert_eq!(sent.len(), 1);
    let debug_form = format!("{err:?}");
    let (kept, text) = match err {
        TransactionErr::TxRecoverable(TransactionEnum::UtxoTx(kept), text) => (kept, text),
        _ => panic!("expected an error that holds the transaction"),
    };
    assert_eq!(kept, sent[0]);
    assert!(debug_form.contains(&format!("{:02x}", kept.tx_hash())));
    for text in [text, debug_form] {
        assert!(text.contains("64: non-final"), "the reason is gone");
        assert!(text.contains(BROADCAST), "the method is gone");
        assert!(!text.contains(&hex::encode(kept.tx_hex())), "the text holds the hex");
        assert!(
            !text.contains(&hex::encode(&*kept.inputs[0].script_sig)),
            "the text holds the signature"
        );
    }
}

/// The standard UTXO coin sends its fee through the common helper and keeps the saved-fee broadcast.
#[test]
fn the_standard_utxo_coin_supports_the_saved_fee() {
    let (coin, server) = coin_over_stub();
    let (save, log) = noting_save(&server, false);
    let amount: BigDecimal = "0.001".parse().unwrap();
    let dex_fee = DexFee::Standard(amount.into());

    let sent = block_on(coin.send_taker_fee_saved_first(&dex_fee, test_dex_fee_addr_raw_pubkey(), &[], save))
        .expect("the coin supports the saved fee")
        .unwrap();

    assert_eq!(log.lock().unwrap().saved, vec![sent.tx_hex()]);
    assert!(block_on(coin.broadcast_saved_taker_fee(&sent.tx_hex())).is_some());
}
