//! CRD ch.51 R27a item 3 for the UTXO sends of a version-two swap that spend a swap output, against a scripted
//! Electrum server: an "already known" answer to the broadcast counts as sent; after any other error the server is
//! asked once more for the transaction by its id, and only a transaction it does not show is an error. No wait and
//! no network.

use super::*;
use crate::utxo::rpc_clients::electrum_rpc_client::electrum_client_over_stub;
use crate::utxo::rpc_clients::electrum_stub_server::StubServer;
use crate::utxo::utxo_common::broadcast_v2_swap_spend;

const BROADCAST: &str = "blockchain.transaction.broadcast";
const LOOK: &str = "blockchain.transaction.get";
const NOT_SHOWN: &str = "No such mempool or blockchain transaction";

/// A coin over a scripted server that accepts every broadcast and shows no transaction asked for by id, unless a test
/// scripts otherwise.
fn coin_over_stub() -> (UtxoStandardCoin, StubServer) {
    let (client, server) = electrum_client_over_stub(|server| {
        server.set_result(BROADCAST, json!("ab".repeat(32)));
        server.set_error(LOOK, NOT_SHOWN);
    });
    let fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Electrum(client), None, false);
    (utxo_coin_from_fields(fields), server)
}

/// A transaction that spends one fixed outpoint, as a spend of a swap output does.
fn swap_spend() -> UtxoTx {
    let mut tx = UtxoTx::default();
    tx.inputs.push(TransactionInput {
        previous_output: OutPoint {
            hash: [5u8; 32].into(),
            index: 0,
        },
        script_sig: vec![0x51].into(),
        sequence: 0xffff_ffff,
        script_witness: vec![],
    });
    tx.outputs.push(TransactionOutput {
        value: 99_000,
        script_pubkey: vec![0x76; 25].into(),
    });
    tx
}

/// An accepted broadcast returns the transaction, and the server is asked nothing more.
#[test]
fn an_accepted_spend_is_sent_without_a_look() {
    let (coin, server) = coin_over_stub();

    let sent = block_on(broadcast_v2_swap_spend(&coin, swap_spend())).unwrap();

    assert_eq!(sent, swap_spend());
    assert_eq!(server.requests(BROADCAST), 1);
    assert_eq!(server.requests(LOOK), 0);
}

/// An answer that the server already has the transaction counts as sent, without a look.
#[test]
fn an_already_known_answer_counts_as_sent() {
    for answer in [
        "the transaction was rejected by network rules.\n\ntxn-already-known",
        "error -27: Transaction already in block chain",
    ] {
        let (coin, server) = coin_over_stub();
        server.set_error(BROADCAST, answer);

        let sent = block_on(broadcast_v2_swap_spend(&coin, swap_spend())).unwrap();

        assert_eq!(sent, swap_spend(), "{answer}");
        assert_eq!(server.requests(BROADCAST), 1, "{answer}");
        assert_eq!(server.requests(LOOK), 0, "{answer}");
    }
}

/// After another error the server is asked once more for the transaction by its id; a transaction it shows counts as
/// sent.
#[test]
fn another_error_then_the_spend_shown_counts_as_sent() {
    let (coin, server) = coin_over_stub();
    server.set_error(BROADCAST, "connection reset");
    server.clear_error(LOOK);
    server.set_result(LOOK, json!(hex::encode(swap_spend().tx_hex())));

    let sent = block_on(broadcast_v2_swap_spend(&coin, swap_spend())).unwrap();

    assert_eq!(sent, swap_spend());
    assert_eq!(server.requests(BROADCAST), 1);
    assert_eq!(server.requests(LOOK), 1);
    assert_eq!(
        server.request_params(LOOK)[0][0],
        json!(hex::encode(swap_spend().hash().reversed().to_vec())),
        "asked for by its id"
    );
}

/// After another error, a transaction the server does not show is the error of the broadcast, and the error keeps
/// the transaction.
#[test]
fn another_error_and_the_spend_not_shown_is_the_error_with_the_spend_kept() {
    let (coin, server) = coin_over_stub();
    server.set_error(BROADCAST, "bad-txns-inputs-missingorspent");

    let err = block_on(broadcast_v2_swap_spend(&coin, swap_spend())).unwrap_err();

    assert_eq!(server.requests(BROADCAST), 1);
    assert_eq!(server.requests(LOOK), 1, "asked once more");
    match err {
        TransactionErr::TxRecoverable(TransactionEnum::UtxoTx(kept), text) => {
            assert_eq!(kept, swap_spend());
            assert!(text.contains("bad-txns-inputs-missingorspent"), "{text}");
        },
        other => panic!("expected an error that keeps the transaction, got {other:?}"),
    }
}
