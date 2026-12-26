//! CRD ch.51 R27a for the shielded coin in Native mode, against a scripted full node: the taker's DEX fee is built
//! and signed once, handed to the swap's save, and broadcast only once it is saved; a fee step that runs again
//! broadcasts the saved bytes through the full node and signs nothing.
//!
//! The coin is the one of the parent module with the full node's RPC client and the Native mode. The fee spends a
//! real note of a real transaction, so the tests make real Sapling proofs; they need the Sapling parameter files and
//! say so where those are absent.

use super::*;
use crate::answer_stub::{http_response, serve};
use crate::saved_fee::SaveSignedFee;
use crate::utxo::rpc_clients::{NativeClient, NativeClientImpl};
use crate::utxo::SIGNED_FEE_NOT_SAVED;
use crate::TransactionErr;

const SWAP_UUID: &[u8] = b"swap-uuid";
/// The block of the transaction that pays the wallet the note the fee spends, and the first tip of the full node.
const FUNDING_HEIGHT: u32 = 12;
const FUNDING_VALUE: u64 = 100_000_000;

const BLOCK_COUNT: &str = "getblockcount";
const LIST_NOTES: &str = "z_listunspent";
const GET_TX: &str = "getrawtransaction";
const BROADCAST: &str = "sendrawtransaction";
/// The call of the save among the requests of the full node.
const SAVE: &str = "save";

/// What the full node does with a broadcast.
#[derive(Clone, Copy)]
enum OnBroadcast {
    /// It takes the transaction.
    Accept,
    /// It answers with a JSON-RPC error.
    Refuse(i64, &'static str),
    /// It takes the transaction, and its answer is lost.
    KeepAndFail,
}

/// A transaction the full node shows: not in a block for the next `waiting_reads` reads, mined from then on.
struct NodeTx {
    hex: String,
    waiting_reads: usize,
}

/// The state of the scripted full node, and what it was asked for.
struct FullNode {
    tip: u32,
    notes: Json,
    /// The transactions the node shows, by their id.
    txs: HashMap<String, NodeTx>,
    on_broadcast: OnBroadcast,
    /// The methods of the requests and the saves, in order.
    steps: Vec<String>,
    /// The bytes of every broadcast, in order.
    broadcasts: Vec<Vec<u8>>,
}

fn node_result(result: Json) -> Vec<u8> {
    let body = json!({ "result": result, "error": null, "id": "0" }).to_string();
    http_response("200 OK", "application/json", body.as_bytes())
}

fn node_error(code: i64, message: &str) -> Vec<u8> {
    let body = json!({ "result": null, "error": { "code": code, "message": message }, "id": "0" }).to_string();
    http_response("500 Internal Server Error", "application/json", body.as_bytes())
}

fn txid_of(bytes: &[u8]) -> String { z_tx_read::read_tx(bytes).unwrap().txid().to_string() }

impl FullNode {
    fn show(&mut self, bytes: &[u8], waiting_reads: usize) {
        self.txs.insert(txid_of(bytes), NodeTx {
            hex: hex::encode(bytes),
            waiting_reads,
        });
    }

    fn answer(&mut self, request: &str) -> Vec<u8> {
        let body = request.split_once("\r\n\r\n").expect("a request with a body").1;
        let request: Json = serde_json::from_str(body).unwrap();
        let method = request["method"].as_str().unwrap().to_owned();
        self.steps.push(method.clone());
        let first_param = request["params"][0].as_str().unwrap_or_default().to_owned();
        match method.as_str() {
            BLOCK_COUNT => node_result(json!(self.tip)),
            LIST_NOTES => node_result(self.notes.clone()),
            GET_TX => match self.txs.get_mut(&first_param) {
                Some(tx) => {
                    let mut answer = json!({
                        "hex": tx.hex,
                        "txid": first_param,
                        "version": 4,
                        "locktime": 0,
                        "vin": [],
                        "vout": [],
                    });
                    if tx.waiting_reads == 0 {
                        answer["height"] = json!(FUNDING_HEIGHT);
                        answer["confirmations"] = json!(1);
                    } else {
                        tx.waiting_reads -= 1;
                    }
                    node_result(answer)
                },
                None => node_error(-5, "No information available about transaction"),
            },
            BROADCAST => {
                let bytes = hex::decode(&first_param).unwrap();
                self.broadcasts.push(bytes.clone());
                match self.on_broadcast {
                    OnBroadcast::Accept => {
                        self.show(&bytes, 0);
                        node_result(json!(txid_of(&bytes)))
                    },
                    OnBroadcast::Refuse(code, message) => node_error(code, message),
                    OnBroadcast::KeepAndFail => {
                        self.show(&bytes, 0);
                        http_response("502 Bad Gateway", "text/plain", b"upstream reset")
                    },
                }
            },
            _ => node_error(-32601, "Method not found"),
        }
    }
}

struct NativeCoinFixture {
    coin: ZCoin,
    node: Arc<parking_lot::Mutex<FullNode>>,
    saved: Arc<parking_lot::Mutex<Vec<Vec<u8>>>>,
}

impl NativeCoinFixture {
    /// A wallet whose full node lists one note of 1 ARRR and shows the transaction that pays it, which is in the
    /// block at the tip. The node takes every broadcast and mines it at once.
    async fn new() -> Option<NativeCoinFixture> {
        let LightCoinFixture { coin, params, .. } = LightCoinFixture::new()?;
        // The transaction that pays the note: a send of the same wallet to its own address.
        let note = ZOutput {
            to_addr: coin.z_fields.my_z_addr.clone(),
            amount: Amount::from_u64(FUNDING_VALUE).unwrap(),
            viewing_key: None,
            memo: None,
        };
        let (funding, _) = coin.gen_tx(vec![], vec![note]).await.unwrap();
        let mut funding_bytes = Vec::new();
        funding.write(&mut funding_bytes).unwrap();

        // What the commitment-tree loop of a Native-mode coin keeps of the block.
        let outputs = funding.sapling_bundle().unwrap().shielded_outputs();
        coin.z_fields
            .sapling_cache
            .insert_block_state(SaplingBlockState {
                height: FUNDING_HEIGHT,
                prev_tree_state: CommitmentTree::empty(),
                cmus: outputs
                    .iter()
                    .map(|output| H256::from(output.cmu().to_bytes()))
                    .collect(),
            })
            .await
            .unwrap();

        let node = Arc::new(parking_lot::Mutex::new(FullNode {
            tip: FUNDING_HEIGHT,
            notes: json!([{
                "txid": funding.txid().to_string(),
                "outindex": own_output_index(&coin, &params, &funding),
                "confirmations": 1,
                "spendable": true,
                "address": coin.z_fields.my_z_addr_encoded,
                "amount": 1.0,
                "memo": "f6",
                "change": false,
            }]),
            txs: HashMap::new(),
            on_broadcast: OnBroadcast::Accept,
            steps: Vec::new(),
            broadcasts: Vec::new(),
        }));
        node.lock().show(&funding_bytes, 0);
        let answering = node.clone();
        let port = serve(move |request| answering.lock().answer(request));
        let client = NativeClient(Arc::new(NativeClientImpl {
            coin_ticker: "ARRR".to_owned(),
            uri: format!("http://127.0.0.1:{port}"),
            auth: "Basic dGVzdDp0ZXN0".to_owned(),
            ..NativeClientImpl::default()
        }));
        let mut utxo = utxo_coin_fields_for_test(UtxoRpcClientEnum::Native(client), None, false);
        utxo.conf.ticker = "ARRR".to_owned();
        utxo.decimals = 8;
        utxo.tx_fee = TxFee::FixedPerKb(FEE_SAT);

        let mut z_fields = coin.z_fields;
        Arc::get_mut(&mut z_fields)
            .expect("the fixture's coin is not shared")
            .mode = ZcoinMode::Native;
        Some(NativeCoinFixture {
            coin: ZCoin {
                utxo_arc: UtxoArc::new(utxo),
                z_fields,
            },
            node,
            saved: Arc::default(),
        })
    }

    /// Sends the fee through the saved-first call of the coin, with a save that notes its call and fails when `fails`
    /// is set.
    async fn send_fee(&self, fails: bool) -> Result<TransactionEnum, TransactionErr> {
        let (coin, node, saved) = (self.coin.clone(), self.node.clone(), self.saved.clone());
        let save: SaveSignedFee = Arc::new(move |bytes: Vec<u8>| {
            assert!(
                coin.z_fields.z_unspent_mutex.try_lock().is_none(),
                "the save runs outside the section of the sends"
            );
            node.lock().steps.push(SAVE.to_owned());
            saved.lock().push(bytes);
            Box::pin(futures::future::ready(if fails {
                Err("the record could not be written".to_owned())
            } else {
                Ok(())
            }))
        });
        let amount: BigDecimal = "0.01".parse().unwrap();
        self.coin
            .send_taker_fee_saved_first(&DexFee::Standard(amount.into()), &[], SWAP_UUID, save)
            .await
            .expect("a Native-mode coin supports the saved fee")
    }

    async fn broadcast_saved(&self, bytes: &[u8]) -> Result<TransactionEnum, TransactionErr> {
        self.coin
            .broadcast_saved_taker_fee(bytes)
            .await
            .expect("a Native-mode coin supports the saved fee")
    }

    /// The bytes of a fee that a run saved and did not bring to the node. After it the node takes broadcasts again,
    /// has noted nothing, and the wallet database is gone, so that a later step cannot open it unnoticed: a
    /// connection that records something in it creates the file again.
    async fn saved_by_a_failed_run(&self) -> Vec<u8> {
        self.node.lock().on_broadcast = OnBroadcast::Refuse(-25, "the node is warming up");
        self.send_fee(false).await.expect_err("the broadcast was refused");
        let mut node = self.node.lock();
        node.on_broadcast = OnBroadcast::Accept;
        node.steps.clear();
        node.broadcasts.clear();
        std::fs::remove_file(self.wallet_db()).expect("the wallet database of the fixture");
        self.saved.lock()[0].clone()
    }

    fn wallet_db(&self) -> &Path { self.coin.z_fields.shielded_history.wallet_db_path() }

    /// The methods asked of the node and the saves since the last call, in order.
    fn take_steps(&self) -> Vec<String> { std::mem::take(&mut self.node.lock().steps) }

    fn broadcasts(&self) -> Vec<Vec<u8>> { self.node.lock().broadcasts.clone() }

    /// The records that a Light-mode send leaves and a Native-mode one does not: the kept own send of `bytes` and
    /// the in-flight spend.
    fn assert_no_light_records(&self, bytes: &[u8]) {
        let kept = self
            .coin
            .z_fields
            .shielded_history
            .kept_own_sends_containing_in_any_store(bytes)
            .unwrap();
        assert!(kept.is_empty(), "the send was kept as in Light mode");
        assert!(
            self.coin.z_fields.in_flight_spends.lock().unwrap().is_empty(),
            "an in-flight spend was noted as in Light mode"
        );
    }

    /// Whether the fee address is kept for the history row of `bytes`, as for every send of a swap.
    fn address_is_recorded(&self, bytes: &[u8]) -> bool {
        let txid = z_tx_read::read_tx(bytes).unwrap().txid();
        self.coin
            .z_fields
            .shielded_history
            .recorded_addresses_for_test()
            .contains_key(&txid.as_ref().to_vec())
    }
}

/// The index of the output of `tx` that pays the wallet the note of [`FUNDING_VALUE`].
fn own_output_index(coin: &ZCoin, params: &ZcoinConsensusParams, tx: &ZTransaction) -> usize {
    #[allow(deprecated)]
    let extfvk = coin.z_fields.z_spending_key.to_extended_full_viewing_key();
    let ufvk = UnifiedFullViewingKey::from_sapling_extended_full_viewing_key(extfvk).unwrap();
    let height = Some(BlockHeight::from_u32(FUNDING_HEIGHT));
    let params = ZcoinDecryptionParams::new(params.clone());
    decrypt_transaction(&params, height, height, tx, &HashMap::from([(0u32, ufvk)]))
        .sapling_outputs()
        .iter()
        .find(|output| output.note().value().inner() == FUNDING_VALUE)
        .expect("the note of the wallet")
        .index()
}

fn plain_text(err: TransactionErr) -> String {
    match err {
        TransactionErr::Plain(text) => text,
        _ => panic!("expected a plain error"),
    }
}

/// Every family 1: the signed fee is handed to the save before the broadcast, under the section that serializes the
/// sends, and the bytes broadcast are the bytes saved. The wait for the fee to be mined asks the full node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_signed_fee_is_saved_before_the_full_node_gets_it() {
    let Some(f) = NativeCoinFixture::new().await else {
        return;
    };

    let sent = f.send_fee(false).await.expect("the fee is sent").tx_hex();

    assert_eq!(f.take_steps(), [
        BLOCK_COUNT,
        LIST_NOTES,
        GET_TX,
        SAVE,
        BROADCAST,
        GET_TX
    ]);
    assert_eq!(*f.saved.lock(), vec![sent.clone()]);
    assert_eq!(f.broadcasts(), vec![sent.clone()]);
    assert!(f.address_is_recorded(&sent));
    f.assert_no_light_records(&sent);
}

/// Every family 2: a save that fails broadcasts nothing, and the error is a plain one with the fixed text.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fee_that_is_not_saved_is_not_broadcast_to_the_full_node() {
    let Some(f) = NativeCoinFixture::new().await else {
        return;
    };

    let text = plain_text(f.send_fee(true).await.expect_err("the save failed"));

    assert!(text.contains(SIGNED_FEE_NOT_SAVED));
    assert_eq!(f.take_steps(), [BLOCK_COUNT, LIST_NOTES, GET_TX, SAVE]);
    let saved = f.saved.lock()[0].clone();
    assert!(!text.contains(&hex::encode(&saved)), "the text carries the bytes");
    assert!(!f.address_is_recorded(&saved));
    f.assert_no_light_records(&saved);
}

/// Every family 3: a saved fee that the full node shows, mined or waiting, is not broadcast and nothing is signed. A
/// waiting one is waited for until the node shows it in a block.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_fee_the_full_node_shows_is_not_broadcast_again() {
    let Some(f) = NativeCoinFixture::new().await else {
        return;
    };
    let saved = f.saved_by_a_failed_run().await;

    f.node.lock().show(&saved, 0);
    let sent = f.broadcast_saved(&saved).await.expect("the fee is mined");
    assert_eq!(sent.tx_hex(), saved);
    assert_eq!(f.take_steps(), [GET_TX, GET_TX]);

    f.node.lock().show(&saved, 2);
    let sent = f.broadcast_saved(&saved).await.expect("the fee is waiting");
    assert_eq!(sent.tx_hex(), saved);
    assert_eq!(f.take_steps(), [GET_TX, GET_TX, GET_TX]);
    assert!(f.broadcasts().is_empty(), "the fee was broadcast");
}

/// Every family 4 and native mode 17: a saved fee that the full node does not show is broadcast to it once, as it is.
/// No note is listed, nothing is signed, and the wallet database is not opened.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_fee_is_broadcast_through_the_full_node_without_the_wallet_database() {
    let Some(f) = NativeCoinFixture::new().await else {
        return;
    };
    let saved = f.saved_by_a_failed_run().await;

    let sent = f.broadcast_saved(&saved).await.expect("the saved fee is sent");

    assert_eq!(sent.tx_hex(), saved);
    assert_eq!(f.take_steps(), [GET_TX, BLOCK_COUNT, BROADCAST, GET_TX]);
    assert_eq!(f.broadcasts(), vec![saved.clone()]);
    assert_eq!(f.saved.lock().len(), 1, "nothing more was signed");
    assert!(f.address_is_recorded(&saved));
    f.assert_no_light_records(&saved);
    assert!(!f.wallet_db().exists(), "the wallet database was opened");
}

/// Every family 5: bytes that are not a transaction are refused, the full node is asked nothing, and the error does
/// not quote them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bytes_that_are_not_a_transaction_are_refused_without_a_request() {
    let Some(f) = NativeCoinFixture::new().await else {
        return;
    };
    let bytes = [0xde, 0xad, 0xbe, 0xef, 0x01, 0x02, 0x03];

    let text = plain_text(f.broadcast_saved(&bytes).await.expect_err("not a transaction"));

    assert!(!text.contains(&hex::encode(bytes)), "the text carries the bytes as hex");
    assert!(
        !text.contains(&format!("{bytes:?}")),
        "the text carries the bytes as numbers"
    );
    assert!(f.take_steps().is_empty(), "the node was asked");
}

/// Every family 6: a failed broadcast whose transaction the full node then shows counts as sent, for a new fee and
/// for a saved one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_broadcast_that_the_full_node_then_shows_counts_as_sent() {
    let Some(f) = NativeCoinFixture::new().await else {
        return;
    };
    f.node.lock().on_broadcast = OnBroadcast::KeepAndFail;

    let sent = f.send_fee(false).await.expect("shown after the error").tx_hex();

    assert_eq!(*f.saved.lock(), vec![sent.clone()]);
    assert_eq!(f.take_steps()[3..], [SAVE, BROADCAST, GET_TX, GET_TX]);

    // The node forgets the fee, and the answer to its next broadcast is lost as well.
    f.node.lock().txs.remove(&txid_of(&sent));
    let again = f.broadcast_saved(&sent).await.expect("shown after the error");
    assert_eq!(again.tx_hex(), sent);
    assert_eq!(f.take_steps(), [GET_TX, BLOCK_COUNT, BROADCAST, GET_TX, GET_TX]);
    assert_eq!(f.broadcasts(), vec![sent.clone(), sent]);
}

/// A saved fee that the full node refuses and does not show is an error, and no other fee is signed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_fee_the_full_node_refuses_and_does_not_show_fails() {
    let Some(f) = NativeCoinFixture::new().await else {
        return;
    };
    let saved = f.saved_by_a_failed_run().await;
    f.node.lock().on_broadcast = OnBroadcast::Refuse(-26, "16: bad-txns-joinsplit-requirements-not-met");

    let text = plain_text(f.broadcast_saved(&saved).await.expect_err("refused"));

    assert!(text.contains("could not be broadcast and is not on the chain"));
    assert!(!text.contains(&hex::encode(&saved)), "the text carries the bytes");
    assert_eq!(f.take_steps(), [GET_TX, BLOCK_COUNT, BROADCAST, GET_TX]);
    assert_eq!(f.saved.lock().len(), 1, "nothing more was signed");
    assert!(!f.address_is_recorded(&saved));
}

/// A saved fee that the full node does not show and that is past its expiry height fails without a broadcast; one
/// that the node shows counts as sent at any height.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_saved_fee_fails_unless_the_full_node_shows_it() {
    let Some(f) = NativeCoinFixture::new().await else {
        return;
    };
    let saved = f.saved_by_a_failed_run().await;
    let expiry = u32::from(z_tx_read::read_tx(&saved).unwrap().expiry_height());
    f.node.lock().tip = expiry + 1;

    let text = plain_text(f.broadcast_saved(&saved).await.expect_err("the saved fee expired"));
    assert!(text.contains(&format!("expired at height {expiry}")));
    assert_eq!(f.take_steps(), [GET_TX, BLOCK_COUNT]);

    f.node.lock().show(&saved, 0);
    let sent = f.broadcast_saved(&saved).await.expect("the fee is mined");
    assert_eq!(sent.tx_hex(), saved);
    assert!(f.broadcasts().is_empty(), "the fee was broadcast");
}
