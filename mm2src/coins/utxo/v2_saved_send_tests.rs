//! CRD ch.52 T2 at the level of the standard UTXO coin: the taker funding and the maker payment of a version-two swap
//! are saved before their broadcast, and the saved bytes are broadcast again without a new signature, against a
//! scripted Electrum server. No wait and no public network.
//!
//! The two stop points of T2 are the end of a run after the save and before the broadcast (the save answered, the
//! broadcast was not made) and the end of a run after the broadcast and before the event (the server shows the
//! transaction).

use super::order_posting_latency::script_hashes_of_test_coin;
use super::*;
use crate::saved_fee::{SaveSignedFee, SIGNED_PAYMENT_NOT_SAVED};
use crate::utxo::min_fee_retry::MinFeeRetry;
use crate::utxo::rpc_clients::electrum_rpc_client::electrum_client_over_stub;
use crate::utxo::rpc_clients::electrum_stub_server::StubServer;
use crate::utxo::utxo_swap_evidence_tests::txid_hex;
use crate::{MakerCoinSwapOpsV2, SendMakerPaymentArgs, SendTakerFundingArgs, TakerCoinSwapOpsV2};
use std::sync::Mutex as StdMutex;

const BROADCAST: &str = "blockchain.transaction.broadcast";
const GET_TX: &str = "blockchain.transaction.get";
const LIST_UNSPENT: &str = "blockchain.scripthash.listunspent";
const NOT_SHOWN: &str = "No such mempool or blockchain transaction";
const MIN_FEE_REFUSAL: &str = "66: insufficient fee";

/// The two sends of a version-two swap that pay from the wallet.
#[derive(Clone, Copy, Debug)]
enum Send {
    TakerFunding,
    MakerPayment,
}

const SENDS: [Send; 2] = [Send::TakerFunding, Send::MakerPayment];

/// A standard UTXO coin over a scripted server that lists unspent outputs of the address, accepts every broadcast and
/// shows no transaction asked for by id, unless a test scripts otherwise.
struct Fixture {
    coin: UtxoStandardCoin,
    server: Arc<StubServer>,
    saved: Arc<StdMutex<Vec<Vec<u8>>>>,
    /// How many broadcasts the server had been asked for at each save.
    broadcasts_before: Arc<StdMutex<Vec<usize>>>,
}

fn txid(seed: u8) -> String { hex::encode([seed; 32]) }

fn fixture() -> Fixture {
    let (p2pkh_hash, p2pk_hash) = script_hashes_of_test_coin(false);
    let (client, server) = electrum_client_over_stub(|server| {
        server.set_scripthash_result(LIST_UNSPENT, &p2pk_hash, json!([]));
        let listed = json!([
            {"tx_hash": txid(1), "tx_pos": 0, "height": 10, "value": 300_000},
            {"tx_hash": txid(2), "tx_pos": 0, "height": 10, "value": 300_000},
        ]);
        server.set_scripthash_result(LIST_UNSPENT, &p2pkh_hash, listed);
        server.set_result(BROADCAST, json!("ab".repeat(32)));
        server.set_error(GET_TX, NOT_SHOWN);
    });
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Electrum(client), None, false);
    fields.tx_fee = TxFee::FixedPerKb(1000);
    fields.conf.min_fee_retry = MinFeeRetry::new(true);
    Fixture {
        coin: utxo_coin_from_fields(fields),
        server: Arc::new(server),
        saved: Arc::default(),
        broadcasts_before: Arc::default(),
    }
}

fn other_pub() -> Public {
    let private = Private {
        prefix: 0,
        secret: [12; 32].into(),
        compressed: true,
        checksum_type: ChecksumType::DSHA256,
    };
    KeyPair::from_private(private).unwrap().public().clone()
}

impl Fixture {
    /// A save that notes every call; it answers an error from its call number `fails_from` on.
    fn save(&self, fails_from: usize) -> SaveSignedFee {
        let (server, saved, before) = (self.server.clone(), self.saved.clone(), self.broadcasts_before.clone());
        Arc::new(move |bytes: Vec<u8>| {
            before.lock().unwrap().push(server.requests(BROADCAST));
            let mut saved = saved.lock().unwrap();
            saved.push(bytes);
            let answer = if saved.len() >= fails_from {
                Err("the file could not be written".to_owned())
            } else {
                Ok(())
            };
            Box::pin(futures::future::ready(answer))
        })
    }

    /// The send `send`, saved first; the save fails from its call number `fails_from` on.
    fn send(&self, send: Send, fails_from: usize) -> Result<UtxoTx, TransactionErr> {
        let other = other_pub();
        let save = self.save(fails_from);
        let sent = match send {
            Send::TakerFunding => {
                let dex_fee = DexFee::Standard(MmNumber::from("0.0001"));
                let args = SendTakerFundingArgs {
                    funding_time_lock: 1_700_000_000,
                    payment_time_lock: 1_700_003_600,
                    taker_secret_hash: &[7; 20],
                    maker_secret_hash: &[8; 20],
                    maker_pub: &other.to_vec(),
                    dex_fee: &dex_fee,
                    premium_amount: 0.into(),
                    trading_amount: "0.001".parse().unwrap(),
                    swap_unique_data: &[],
                };
                block_on(self.coin.send_taker_funding_saved_first(args, save))
            },
            Send::MakerPayment => {
                let args = SendMakerPaymentArgs {
                    time_lock: 1_700_007_200,
                    taker_secret_hash: &[7; 20],
                    maker_secret_hash: &[8; 20],
                    amount: "0.001".parse().unwrap(),
                    taker_pub: &other,
                    swap_unique_data: &[],
                };
                block_on(self.coin.send_maker_payment_v2_saved_first(args, save))
            },
        };
        sent.expect("the coin saves its version-two payments first")
    }

    /// The saved bytes broadcast again, as the state of `send` does.
    fn send_again(&self, send: Send, bytes: &[u8]) -> Result<UtxoTx, TransactionErr> {
        let sent = match send {
            Send::TakerFunding => block_on(self.coin.broadcast_saved_taker_funding(bytes)),
            Send::MakerPayment => block_on(self.coin.broadcast_saved_maker_payment_v2(bytes)),
        };
        sent.expect("the coin broadcasts its saved version-two payments")
    }

    fn saved(&self) -> Vec<Vec<u8>> { self.saved.lock().unwrap().clone() }

    fn broadcast(&self) -> Vec<Vec<u8>> {
        self.server
            .request_params(BROADCAST)
            .iter()
            .map(|params| hex::decode(params[0].as_str().expect("the broadcast carries the hex")).unwrap())
            .collect()
    }

    /// The server shows `bytes` when it is asked for them by id.
    fn shows(&self, bytes: &[u8]) {
        let tx = read_utxo_tx(bytes);
        self.server.clear_error(GET_TX);
        self.server
            .set_params_result(GET_TX, json!([txid_hex(&tx), false]), json!(hex::encode(bytes)));
        self.server.set_result(GET_TX, json!(hex::encode(bytes)));
    }
}

fn read_utxo_tx(bytes: &[u8]) -> UtxoTx { crate::utxo::utxo_common::read_utxo_tx(bytes).unwrap() }

/// The bytes of a run that ended after the save and before a node took the broadcast: the save answered, and the
/// broadcast reached no node, so the bytes are saved and on no node.
fn saved_before_the_broadcast(send: Send) -> Vec<u8> {
    let f = fixture();
    f.server.set_error(BROADCAST, "connection refused");
    let err = f.send(send, usize::MAX).unwrap_err();
    assert_eq!(f.saved().len(), 1, "{send:?}: one version was saved");
    assert!(
        err.get_tx().is_some(),
        "{send:?}: the failed broadcast keeps the saved bytes"
    );
    f.saved().remove(0)
}

/// Both sends: the signed transaction is saved before its broadcast, and the broadcast bytes are the saved bytes.
#[test]
fn t52_2_utxo_funding_and_maker_payment_are_saved_before_their_broadcast() {
    for send in SENDS {
        let f = fixture();

        let sent = f.send(send, usize::MAX).expect("the send fails");

        assert_eq!(
            *f.broadcasts_before.lock().unwrap(),
            vec![0],
            "{send:?}: the save came first"
        );
        assert_eq!(f.saved(), vec![sent.tx_hex()], "{send:?}");
        assert_eq!(f.broadcast(), f.saved(), "{send:?}: other bytes were broadcast");
    }
}

/// A save that fails broadcasts nothing; the error is a plain one that keeps no transaction and speaks of a payment.
#[test]
fn t52_2_utxo_a_send_whose_save_fails_broadcasts_nothing() {
    for send in SENDS {
        let f = fixture();
        match f.send(send, 1).unwrap_err() {
            TransactionErr::Plain(text) => assert!(text.contains(SIGNED_PAYMENT_NOT_SAVED), "{send:?}: {text}"),
            other => panic!("{send:?}: a payment that was not saved answers a plain error, not {other:?}"),
        }
        assert_eq!(f.saved().len(), 1, "{send:?}");
        assert_eq!(f.server.requests(BROADCAST), 0, "{send:?}: something was broadcast");
    }
}

/// The repeat at a raised fee rate after a refusal for a fee below the node's minimum is saved before its own
/// broadcast, and the last saved version is the one sent.
#[test]
fn t52_2_utxo_the_min_fee_repeat_is_saved_before_its_own_broadcast() {
    for send in SENDS {
        let f = fixture();
        f.server.set_error_times(BROADCAST, MIN_FEE_REFUSAL, 1);

        let sent = f.send(send, usize::MAX).expect("the repeat was not sent");

        assert_eq!(*f.broadcasts_before.lock().unwrap(), vec![0, 1], "{send:?}");
        assert_eq!(f.saved(), f.broadcast(), "{send:?}");
        assert_eq!(f.saved().last(), Some(&sent.tx_hex()), "{send:?}");
    }
}

/// T2, the stop after the broadcast and before the event, for both sends: the server shows the saved transaction,
/// so it counts as sent, and it is not broadcast again.
#[test]
fn t52_2_utxo_saved_bytes_the_server_shows_are_not_broadcast_again() {
    for send in SENDS {
        let saved = {
            let f = fixture();
            f.send(send, usize::MAX).expect("the send fails").tx_hex()
        };
        let f = fixture();
        f.shows(&saved);

        let sent = f.send_again(send, &saved).expect("a shown transaction is not sent");

        assert_eq!(sent.tx_hex(), saved, "{send:?}");
        assert_eq!(f.server.requests(BROADCAST), 0, "{send:?}: it was broadcast again");
        assert!(f.saved().is_empty(), "{send:?}: something was signed and saved");
    }
}

/// T2, the stop after the save and before the broadcast, for both sends: the saved bytes are on no node, and they are
/// broadcast once, as they are.
#[test]
fn t52_2_utxo_saved_bytes_not_shown_are_broadcast_once_as_they_are() {
    for send in SENDS {
        let saved = saved_before_the_broadcast(send);
        let f = fixture();

        let sent = f.send_again(send, &saved).expect("the saved bytes were not sent");

        assert_eq!(sent.tx_hex(), saved, "{send:?}");
        assert_eq!(
            f.broadcast(),
            vec![saved.clone()],
            "{send:?}: not the saved bytes, once"
        );
        assert!(f.saved().is_empty(), "{send:?}: something was signed and saved");
    }
}

/// A broadcast of the saved bytes that the server answers as already known counts as sent; one refused because an
/// input is spent elsewhere, and not shown, is an error that keeps the saved transaction and signs nothing.
#[test]
fn t52_2_utxo_an_already_known_answer_counts_as_sent() {
    for send in SENDS {
        let saved = saved_before_the_broadcast(send);
        let f = fixture();
        f.server.set_error(
            BROADCAST,
            "the transaction was rejected by network rules.\n\ntxn-already-known",
        );
        let sent = f
            .send_again(send, &saved)
            .expect("an already known answer is a failure");
        assert_eq!(sent.tx_hex(), saved, "{send:?}");

        let f = fixture();
        f.server.set_error(BROADCAST, "bad-txns-inputs-missingorspent");
        let err = f.send_again(send, &saved).unwrap_err();
        assert!(
            err.get_plain_text_format().contains("missingorspent"),
            "{send:?}: {err:?}"
        );
        assert_eq!(
            f.broadcast(),
            vec![saved.clone()],
            "{send:?}: not the saved bytes, once"
        );
        assert!(f.saved().is_empty(), "{send:?}: something was signed and saved");
    }
}
