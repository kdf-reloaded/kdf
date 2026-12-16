//! CRD ch.51 R27a for Sia, against a scripted walletd: the taker fee is signed, saved, and only then broadcast; a fee
//! step that runs again broadcasts the saved transaction with the proofs that are valid now (CRD ch.20 R-W11) and
//! signs nothing. No wait and no public network.

use super::swap_evidence_read_tests::coin_with;
use super::*;
use crate::answer_stub::http_response;
use crate::utxo::SIGNED_FEE_NOT_SAVED;
use common::block_on;
use sia_rust::types::SatisfiedPolicy;
use std::sync::Mutex as StdMutex;

/// The version 4 uuid of the swap.
const SWAP_UUID: &str = "5c2f0a3e-9d41-4b7a-8e66-1f0c3a7d2b94";
/// The height of the chain tip the walletd reports, below the chain index of every listing.
const TIP_HEIGHT: u64 = 10;
/// The length of a page of the listing when the request names none, and the longest page.
const SERVER_PAGE_LEN: usize = 100;
/// The leaf index of an output that is not in a block yet.
const NO_LEAF: u64 = u64::MAX;
const SC: u128 = 1_000_000_000_000_000_000_000_000;
/// The text of a saved fee whose input is missing from the listing.
const INPUT_NOT_UNSPENT: &str =
    "[saved-taker-fee] an input of the saved fee is no longer unspent and walletd does not show the fee; this run \
     broadcast nothing, and the fee may have been sent before";

/// What the walletd does with a broadcast.
#[derive(Clone, Copy)]
enum OnBroadcast {
    Accept,
    /// It refuses, with a text of several lines that quotes the request.
    RefuseQuoting,
    /// It takes the transaction into its mempool and the connection answers an error.
    KeepAndFail,
}

/// The state of the scripted walletd, and what it was asked for.
struct Walletd {
    /// The unspent outputs of the address, the mempool included.
    outputs: Vec<Json>,
    /// The chain index of each page in turn; the last one stays.
    bases: Vec<Json>,
    /// The longest page of the listing.
    page_len: usize,
    /// Whether the first output is spent after the next page is answered.
    spend_first_after_page: bool,
    /// The transactions of the mempool.
    pool: Vec<Json>,
    /// How many mempool requests are answered with an error before the others.
    pool_errors: usize,
    /// The transaction that is in a block.
    mined: Option<Json>,
    on_broadcast: OnBroadcast,
    /// The requests and the saves, in order.
    steps: Vec<&'static str>,
    /// The bodies of the broadcast requests.
    broadcasts: Vec<Json>,
}

fn ok(body: &Json) -> Vec<u8> { http_response("200 OK", "application/json", body.to_string().as_bytes()) }

/// The chain index at `height`.
fn index(height: u64) -> Json { json!({ "height": height, "id": format!("{height:064x}") }) }

/// The number the query of `request` gives for `name`.
fn query_number(request: &str, name: &str) -> Option<usize> {
    let target = request.split(' ').nth(1)?;
    let (_, query) = target.split_once('?')?;
    query
        .split('&')
        .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
        .map(|value| value.parse().unwrap())
}

impl Walletd {
    fn answer(&mut self, request: &str) -> Vec<u8> {
        if request.starts_with("POST /api/txpool/broadcast ") {
            self.steps.push("broadcast");
            let body = request.split_once("\r\n\r\n").unwrap().1;
            let sent: Json = serde_json::from_str(body).unwrap();
            let tx = sent["v2transactions"][0].clone();
            self.broadcasts.push(sent);
            return match self.on_broadcast {
                OnBroadcast::Accept => {
                    ok(&json!({ "basis": index(TIP_HEIGHT), "transactions": null, "v2transactions": null }))
                },
                OnBroadcast::RefuseQuoting => {
                    let text = format!("refused transaction:\n{body}\n{tx}\n");
                    http_response("400 Bad Request", "text/plain", text.as_bytes())
                },
                OnBroadcast::KeepAndFail => {
                    self.pool.push(tx);
                    http_response("502 Bad Gateway", "text/plain", b"upstream reset\n")
                },
            };
        }
        if request.contains("/outputs/siacoin") {
            self.steps.push("listing");
            assert!(request.contains("tpool=true"), "the listing leaves the mempool out");
            let basis = if self.bases.len() > 1 {
                self.bases.remove(0)
            } else {
                self.bases[0].clone()
            };
            let offset = query_number(request, "offset").unwrap_or(0);
            let limit = query_number(request, "limit").unwrap_or(SERVER_PAGE_LEN);
            let page: Vec<&Json> = self
                .outputs
                .iter()
                .skip(offset)
                .take(limit.min(self.page_len))
                .collect();
            let answer = ok(&json!({ "basis": basis, "outputs": page }));
            if std::mem::take(&mut self.spend_first_after_page) {
                self.outputs.remove(0);
            }
            return answer;
        }
        if request.starts_with("GET /api/events/") {
            self.steps.push("event");
            return match &self.mined {
                Some(tx) => ok(&json!({
                    "id": "0f088eddda5320f8453a55349063abe43ba5b282631d5d2b9e684548f083055a",
                    "index": index(42),
                    "confirmations": 1,
                    "timestamp": "2026-01-01T00:00:00Z",
                    "maturityHeight": 0,
                    "type": "v2Transaction",
                    "data": tx,
                })),
                None => http_response("404 Not Found", "text/plain", b"event not found\n"),
            };
        }
        if request.starts_with("GET /api/txpool/transactions ") {
            self.steps.push("mempool");
            if self.pool_errors > 0 {
                self.pool_errors -= 1;
                return http_response("500 Internal Server Error", "text/plain", b"database is locked\n");
            }
            return ok(&json!({ "transactions": [], "v2transactions": self.pool }));
        }
        self.steps.push("tip");
        ok(&index(TIP_HEIGHT))
    }
}

fn output_id(n: u32) -> String { format!("{n:064x}") }

/// The unspent output `n` of the coin's address, with the leaf index and the proof a listing gives for it.
fn output(n: u32, value: u128, leaf_index: u64, proof: &[&str]) -> Json {
    json!({
        "id": output_id(n),
        "stateElement": { "leafIndex": leaf_index, "merkleProof": proof },
        "siacoinOutput": { "value": value.to_string(), "address": my_keypair().public().address().to_string() },
        "maturityHeight": 0,
    })
}

/// The key of the coin that [`coin_with`] builds.
fn my_keypair() -> SiaKeypair { SiaKeypair::from_private_bytes(&[2u8; 32]).unwrap() }

fn proof(byte: u8) -> String { hex::encode([byte; 32]) }

/// The two outputs the fee spends, as they are listed at the time of the signature.
fn outputs_at_signature() -> Vec<Json> { vec![output(1, SC, 3, &[&proof(1)]), output(2, SC, 4, &[&proof(2)])] }

/// The same two outputs after new blocks: the leaves keep their indexes, the proofs are other ones.
fn outputs_after_new_blocks() -> Vec<Json> {
    vec![
        output(1, SC, 3, &[&proof(11), &proof(12)]),
        output(2, SC, 4, &[&proof(21), &proof(22)]),
    ]
}

struct Fixture {
    coin: SiaCoin,
    walletd: Arc<StdMutex<Walletd>>,
    saved: Arc<StdMutex<Vec<Vec<u8>>>>,
}

/// A coin of a walletd that lists `outputs` at the height `basis`, takes every broadcast and shows no transaction.
fn fixture(outputs: Vec<Json>, basis: u64) -> Fixture {
    let walletd = Arc::new(StdMutex::new(Walletd {
        outputs,
        bases: vec![index(basis)],
        page_len: SERVER_PAGE_LEN,
        spend_first_after_page: false,
        pool: Vec::new(),
        pool_errors: 0,
        mined: None,
        on_broadcast: OnBroadcast::Accept,
        steps: Vec::new(),
        broadcasts: Vec::new(),
    }));
    let answering = walletd.clone();
    let (mut coin, _) = coin_with(crate::SwapEvidencePolicy::NotAdopted, move |request| {
        answering.lock().unwrap().answer(request)
    });
    coin.fee_address = SiaKeypair::from_private_bytes(&[9u8; 32]).unwrap().public().address();
    Fixture {
        coin,
        walletd,
        saved: Arc::default(),
    }
}

/// The fixture at the time of the signature.
fn at_signature() -> Fixture { fixture(outputs_at_signature(), 20) }

/// The fixture after new blocks.
fn after_new_blocks() -> Fixture { fixture(outputs_after_new_blocks(), 30) }

fn fee() -> DexFee { DexFee::Standard("1.5".parse::<BigDecimal>().unwrap().into()) }

fn swap_uuid() -> Uuid { Uuid::from_str(SWAP_UUID).unwrap() }

impl Fixture {
    fn set(&self, change: impl FnOnce(&mut Walletd)) { change(&mut self.walletd.lock().unwrap()) }

    fn steps(&self) -> Vec<&'static str> { self.walletd.lock().unwrap().steps.clone() }

    /// The chain index and the transaction of every broadcast request, in order.
    fn broadcasts(&self) -> Vec<(Json, SiaTransaction)> {
        let walletd = self.walletd.lock().unwrap();
        walletd
            .broadcasts
            .iter()
            .map(|body| {
                assert_eq!(body["v2transactions"].as_array().unwrap().len(), 1);
                let tx = serde_json::from_value(body["v2transactions"][0].clone()).unwrap();
                (body["basis"].clone(), tx)
            })
            .collect()
    }

    /// Sends the fee through the saved-first call, with a save that notes its call and fails when `fails` is set.
    fn send_fee(&self, fails: bool) -> Result<TransactionEnum, TransactionErr> {
        let (walletd, saved) = (self.walletd.clone(), self.saved.clone());
        let save: SaveSignedFee = Arc::new(move |bytes: Vec<u8>| {
            walletd.lock().unwrap().steps.push("save");
            saved.lock().unwrap().push(bytes);
            Box::pin(futures::future::ready(if fails {
                Err("the record could not be written".to_owned())
            } else {
                Ok(())
            }))
        });
        block_on(
            self.coin
                .send_taker_fee_saved_first(&fee(), &[], swap_uuid().as_bytes(), save),
        )
        .expect("the coin supports the saved fee")
    }

    /// Sends the fee through the plain call.
    fn send_plain_fee(&self) -> Result<TransactionEnum, TransactionErr> {
        block_on(self.coin.send_taker_fee(&fee(), &[], swap_uuid().as_bytes()).compat())
    }

    fn broadcast_saved(&self, bytes: &[u8]) -> Result<TransactionEnum, TransactionErr> {
        block_on(self.coin.broadcast_saved_taker_fee(bytes)).expect("the coin supports the saved fee")
    }

    fn saved(&self) -> Vec<Vec<u8>> { self.saved.lock().unwrap().clone() }
}

/// The bytes a swap saved before a restart, for a fee that spends what `f` lists.
fn fee_signed_by(f: Fixture) -> Vec<u8> {
    f.send_fee(false).unwrap();
    f.saved().remove(0)
}

fn saved_fee() -> Vec<u8> { fee_signed_by(at_signature()) }

fn tx_of(bytes: &[u8]) -> SiaTransaction { SiaTransaction::try_from(bytes).unwrap() }

fn json_of(bytes: &[u8]) -> Json { serde_json::from_slice(bytes).unwrap() }

fn sia_tx(tx: TransactionEnum) -> SiaTransaction {
    match tx {
        TransactionEnum::SiaTransaction(tx) => tx,
        _ => panic!("expected a Sia transaction"),
    }
}

/// The state elements of the inputs of `tx`, as JSON.
fn proofs_of(tx: &SiaTransaction) -> Vec<Json> {
    tx.0.siacoin_inputs
        .iter()
        .map(|input| serde_json::to_value(&input.parent).unwrap())
        .collect()
}

fn signatures_of(tx: &SiaTransaction) -> Vec<SatisfiedPolicy> {
    tx.0.siacoin_inputs
        .iter()
        .map(|input| input.satisfied_policy.clone())
        .collect()
}

/// Whether every input of `tx` has one signature, of the coin's key, over the hash that `tx` gives now.
fn signatures_hold(tx: &SiaTransaction) -> bool {
    let hash = tx.0.input_sig_hash();
    let key = my_keypair().public();
    !tx.0.siacoin_inputs.is_empty()
        && tx.0.siacoin_inputs.iter().all(|input| {
            let signatures = &input.satisfied_policy.signatures;
            signatures.len() == 1 && key.verify(&hash.0, &signatures[0]).is_ok()
        })
}

fn plain_text(err: TransactionErr) -> String {
    match err {
        TransactionErr::Plain(text) => text,
        _ => panic!("expected a plain error"),
    }
}

/// `text` quotes `bytes` neither as they are nor as hex, and no signature or proof of the transaction.
fn assert_no_transaction(text: &str, bytes: &[u8]) {
    assert!(
        !text.contains(&String::from_utf8_lossy(bytes).into_owned()),
        "the text carries the bytes"
    );
    assert!(!text.contains(&hex::encode(bytes)), "the text carries the bytes as hex");
    for part in ["siacoinInputs", "satisfiedPolicy", "merkleProof", "signatures"] {
        assert!(!text.contains(part), "the text carries a part of the transaction");
    }
}

/// Every family 1: the fee is signed, saved and only then broadcast; the saved bytes are the broadcast transaction,
/// which goes out with the chain index of the listing it was funded from.
#[test]
fn the_signed_fee_is_saved_before_it_is_broadcast() {
    let f = at_signature();

    let sent = f.send_fee(false).unwrap().tx_hex();

    assert_eq!(f.steps(), ["listing", "save", "broadcast"]);
    assert_eq!(f.saved(), vec![sent.clone()]);
    assert_eq!(f.broadcasts(), vec![(index(20), tx_of(&sent))]);
}

/// Every family 2: a save that fails broadcasts nothing, and the error is a plain one with the fixed text.
#[test]
fn a_fee_that_is_not_saved_is_not_broadcast() {
    let f = at_signature();

    let text = plain_text(f.send_fee(true).unwrap_err());

    assert!(text.contains(SIGNED_FEE_NOT_SAVED));
    assert_eq!(f.steps(), ["listing", "save"], "nothing follows the failed save");
    assert_no_transaction(&text, &f.saved()[0]);
}

/// The plain send asks for the listing and the broadcast only, and after a refusal for nothing more.
#[test]
fn the_plain_send_makes_the_same_two_requests_as_before() {
    let f = at_signature();
    let sent = sia_tx(f.send_plain_fee().unwrap());
    assert_eq!(f.steps(), ["listing", "broadcast"]);
    assert_eq!(f.broadcasts(), vec![(index(20), tx_of(&sent.tx_hex()))]);

    let f = at_signature();
    f.set(|walletd| walletd.on_broadcast = OnBroadcast::KeepAndFail);
    let text = plain_text(f.send_plain_fee().unwrap_err());
    assert!(text.starts_with("[taker-fee] broadcast failed: "));
    assert_eq!(f.steps(), ["listing", "broadcast"]);
}

/// Every family 3: a saved fee that walletd shows, mined or waiting, is sent without a listing and a broadcast.
#[test]
fn a_saved_fee_that_is_shown_is_not_broadcast_again() {
    let saved = saved_fee();

    let f = after_new_blocks();
    f.set(|walletd| walletd.mined = Some(json_of(&saved)));
    let sent = f.broadcast_saved(&saved).unwrap();
    assert_eq!(sent.tx_hex(), saved);
    assert_eq!(f.steps(), ["event"]);

    let f = after_new_blocks();
    f.set(|walletd| walletd.pool = vec![json_of(&saved)]);
    let sent = f.broadcast_saved(&saved).unwrap();
    assert_eq!(sent.tx_hex(), saved);
    assert_eq!(f.steps(), ["event", "mempool"]);
}

/// Every family 4: a saved fee that walletd does not show is broadcast once, with the same id and the same signatures.
/// Another transaction of the mempool is not taken for it.
#[test]
fn a_saved_fee_that_is_not_shown_is_broadcast_once() {
    let saved = saved_fee();
    let f = after_new_blocks();
    let mut other = json_of(&saved);
    other["minerFee"] = json!("1");
    f.set(|walletd| walletd.pool = vec![other]);

    let sent = f.broadcast_saved(&saved).unwrap();

    assert_eq!(f.steps(), ["event", "mempool", "listing", "broadcast"]);
    assert_eq!(sent.tx_hex(), saved, "the answer is the transaction the record holds");
    let (_, broadcast) = f.broadcasts().remove(0);
    assert_eq!(broadcast.txid(), tx_of(&saved).txid());
    assert_eq!(signatures_of(&broadcast), signatures_of(&tx_of(&saved)));
}

/// Every family 5: bytes that are not a signed Sia transaction are refused, walletd is asked nothing, and the error
/// does not quote them.
#[test]
fn bytes_that_are_not_a_transaction_are_refused_without_a_request() {
    let f = after_new_blocks();
    for bytes in [
        &[0x01, 0x00, 0xde, 0xad][..],
        b"\"a text QUOTEDBYTES\"",
        br#"{"minerFee":"QUOTEDBYTES"}"#,
        br#"{"minerFee":"1","arbitraryData":"UVVPVEVE"}"#,
        b"{}",
    ] {
        let text = plain_text(f.broadcast_saved(bytes).unwrap_err());
        assert_no_transaction(&text, bytes);
        assert!(!text.contains("QUOTEDBYTES"), "the text quotes a value of the bytes");
    }
    assert!(f.steps().is_empty(), "walletd was asked");
}

/// Every family 6: a failed broadcast whose transaction walletd then shows counts as sent, for a new fee and for a
/// saved one.
#[test]
fn a_failed_broadcast_that_is_then_shown_counts_as_sent() {
    let f = at_signature();
    f.set(|walletd| walletd.on_broadcast = OnBroadcast::KeepAndFail);
    let sent = f.send_fee(false).unwrap();
    assert_eq!(f.saved(), vec![sent.tx_hex()]);
    assert_eq!(f.steps(), ["listing", "save", "broadcast", "event", "mempool"]);

    let saved = saved_fee();
    let f = after_new_blocks();
    f.set(|walletd| walletd.on_broadcast = OnBroadcast::KeepAndFail);
    let sent = f.broadcast_saved(&saved).unwrap();
    assert_eq!(sent.tx_hex(), saved);
    assert_eq!(f.steps(), [
        "event",
        "mempool",
        "listing",
        "broadcast",
        "event",
        "mempool"
    ]);
}

/// Sia 11: the saved bytes read back have the id, the outputs, the uuid and the signatures of the sent fee, and the
/// signatures hold.
#[test]
fn the_saved_bytes_read_back_as_the_signed_fee() {
    let f = at_signature();
    let sent = sia_tx(f.send_fee(false).unwrap());
    let saved = tx_of(&f.saved()[0]);

    assert_eq!(saved.txid(), sent.txid());
    assert_eq!(saved.0.siacoin_outputs, sent.0.siacoin_outputs);
    assert_eq!(saved.0.siacoin_outputs[0].address, f.coin.fee_address);
    assert_eq!(saved.0.siacoin_outputs[0].value, Currency(SC * 3 / 2));
    assert_eq!(saved.0.arbitrary_data.0, swap_uuid().as_bytes().to_vec());
    assert_eq!(signatures_of(&saved), signatures_of(&sent));
    assert_eq!(saved.0.siacoin_inputs.len(), 2);
    assert!(signatures_hold(&saved), "a signature does not hold");
    // The JSON leaves the chain index of the proofs out (CRD ch.20 R-W11).
    assert_eq!(sent.0.basis.as_ref().map(|basis| basis.height), Some(20));
    assert_eq!(saved.0.basis, None);
}

/// Sia 12: a fee that is broadcast after new blocks goes out with the new proofs and their chain index, which is not
/// the tip; its id and the hash its signatures cover are the old ones, so the signatures still hold.
#[test]
fn a_fee_broadcast_after_new_blocks_uses_the_new_proofs_and_their_basis() {
    let saved = tx_of(&saved_fee());
    let f = after_new_blocks();

    f.broadcast_saved(&saved.tx_hex()).unwrap();

    let (basis, broadcast) = f.broadcasts().remove(0);
    assert_eq!(basis, index(30));
    assert!(proofs_of(&saved)
        .iter()
        .all(|element| outputs_at_signature().contains(element)));
    assert_eq!(proofs_of(&broadcast).len(), 2);
    assert!(proofs_of(&broadcast)
        .iter()
        .all(|element| outputs_after_new_blocks().contains(element)));
    assert_eq!(broadcast.txid(), saved.txid());
    assert_eq!(broadcast.0.input_sig_hash(), saved.0.input_sig_hash());
    assert!(signatures_hold(&broadcast), "a signature does not hold");
}

/// The fee spends an output that was still in the mempool when it was signed: the listing gives it without a leaf and
/// without a proof. Before that output is in a block the refresh finds it as it was; after it the refresh gives the
/// input its leaf and its proof. The id stays the same.
#[test]
fn a_fee_that_spends_a_mempool_output_gets_its_proof_once_the_output_is_mined() {
    let waiting = vec![output(1, 3 * SC, NO_LEAF, &[])];
    let mined = vec![output(1, 3 * SC, 7, &[&proof(31)])];
    let saved = tx_of(&fee_signed_by(fixture(waiting.clone(), 20)));
    assert_eq!(proofs_of(&saved), waiting);

    let before = fixture(waiting.clone(), 21);
    before.broadcast_saved(&saved.tx_hex()).unwrap();
    let (basis, broadcast) = before.broadcasts().remove(0);
    assert_eq!((basis, proofs_of(&broadcast)), (index(21), waiting));
    assert_eq!(broadcast.txid(), saved.txid());

    let after = fixture(mined.clone(), 22);
    after.broadcast_saved(&saved.tx_hex()).unwrap();
    let (basis, broadcast) = after.broadcasts().remove(0);
    assert_eq!((basis, proofs_of(&broadcast)), (index(22), mined));
    assert_eq!(broadcast.txid(), saved.txid());
    assert!(signatures_hold(&broadcast), "a signature does not hold");
}

/// Sia 13: an input that is missing from the full list ends the send with an error, and nothing is broadcast.
#[test]
fn an_input_that_is_no_longer_unspent_fails_without_a_broadcast() {
    let saved = saved_fee();
    let f = after_new_blocks();
    f.set(|walletd| {
        walletd.outputs.remove(0);
    });

    let text = plain_text(f.broadcast_saved(&saved).unwrap_err());

    assert_eq!(text, INPUT_NOT_UNSPENT);
    assert!(f.broadcasts().is_empty(), "the fee was broadcast");
    assert_eq!(f.steps(), [
        "event", "mempool", "listing", "listing", "event", "mempool"
    ]);
}

/// The fee waits in the mempool, so the listing lacks its inputs, and both looks for it get an error: the text does
/// not say that the fee was never sent.
#[test]
fn a_sent_fee_that_both_looks_miss_is_not_reported_as_never_sent() {
    let saved = saved_fee();
    let f = after_new_blocks();
    f.set(|walletd| {
        walletd.outputs.clear();
        walletd.pool = vec![json_of(&saved)];
        walletd.pool_errors = 2;
    });

    let text = plain_text(f.broadcast_saved(&saved).unwrap_err());

    assert_eq!(text, INPUT_NOT_UNSPENT);
    assert!(f.broadcasts().is_empty(), "the fee was broadcast");
    assert_eq!(f.steps(), ["event", "mempool", "listing", "event", "mempool"]);
}

/// An output that is spent between two pages moves the later ones forward, so the listing passes over an input: the
/// outputs are listed again, and the second listing finds it.
#[test]
fn an_input_hidden_by_an_output_spent_between_two_pages_is_found_by_a_second_listing() {
    let saved = saved_fee();
    let f = after_new_blocks();
    f.set(|walletd| {
        walletd.outputs.insert(0, output(1000, 1, 100, &[&proof(5)]));
        walletd.outputs.push(output(1001, 1, 100, &[&proof(6)]));
        walletd.page_len = 2;
        walletd.spend_first_after_page = true;
    });

    f.broadcast_saved(&saved).unwrap();

    assert_eq!(f.steps(), [
        "event",
        "mempool",
        "listing",
        "listing",
        "listing",
        "listing",
        "broadcast"
    ]);
    assert_eq!(f.broadcasts()[0].1.txid(), tx_of(&saved).txid());
}

/// An input that is missing from every listing of several pages ends the send after the last listing.
#[test]
fn an_input_missing_from_several_pages_fails_after_three_listings() {
    let saved = saved_fee();
    let f = after_new_blocks();
    f.set(|walletd| {
        walletd.outputs[0] = output(1000, 1, 100, &[&proof(5)]);
        walletd.outputs.push(output(1001, 1, 100, &[&proof(6)]));
        walletd.page_len = 2;
    });

    let text = plain_text(f.broadcast_saved(&saved).unwrap_err());

    assert_eq!(text, INPUT_NOT_UNSPENT);
    assert!(f.broadcasts().is_empty(), "the fee was broadcast");
    let listed = f.steps().iter().filter(|step| **step == "listing").count();
    assert_eq!(listed, 9, "three listings of two pages and an empty one");
}

/// The first look gets no answer, and the listing lacks the inputs because the fee itself spends them: the look after
/// the failed refresh finds the fee, which counts as sent.
#[test]
fn a_fee_that_the_first_look_missed_counts_as_sent() {
    let saved = saved_fee();
    let f = after_new_blocks();
    f.set(|walletd| {
        walletd.outputs.clear();
        walletd.pool = vec![json_of(&saved)];
        walletd.pool_errors = 1;
    });

    let sent = f.broadcast_saved(&saved).unwrap();

    assert_eq!(sent.tx_hex(), saved);
    assert!(f.broadcasts().is_empty(), "the fee was broadcast");
}

/// Sia 14: an input on a later page is found, and nothing is read past the page that completes the inputs. This holds
/// also when the server's pages are shorter than the requested ones.
#[test]
fn an_input_on_a_later_page_is_found() {
    let saved = saved_fee();
    for (others, page_len, listings) in [(250, SERVER_PAGE_LEN, 3), (7, 4, 3)] {
        let f = after_new_blocks();
        f.set(|walletd| {
            let mut outputs: Vec<Json> = (0..others).map(|n| output(1000 + n, 1, 100, &[&proof(5)])).collect();
            let mut inputs = outputs_after_new_blocks();
            outputs.insert(0, inputs.remove(0));
            outputs.extend(inputs);
            outputs.extend((0..300).map(|n| output(5000 + n, 1, 100, &[&proof(6)])));
            walletd.outputs = outputs;
            walletd.page_len = page_len;
        });

        f.broadcast_saved(&saved).unwrap();

        let listed = f.steps().iter().filter(|step| **step == "listing").count();
        assert_eq!(listed, listings);
        let (basis, broadcast) = f.broadcasts().remove(0);
        assert_eq!(basis, index(30));
        assert!(proofs_of(&broadcast)
            .iter()
            .all(|element| outputs_after_new_blocks().contains(element)));
        assert_eq!(broadcast.txid(), tx_of(&saved).txid());
    }
}

/// Sia 15: a chain index that changes between two pages starts the listing again, and the fee goes out with the one
/// of the complete listing. After three listings that were cut this way the send fails and nothing is broadcast.
#[test]
fn a_basis_that_changes_between_two_pages_lists_again() {
    let saved = saved_fee();

    let f = after_new_blocks();
    f.set(|walletd| {
        walletd.page_len = 1;
        walletd.bases = vec![index(30), index(31), index(32)];
    });
    f.broadcast_saved(&saved).unwrap();
    assert_eq!(f.steps(), [
        "event",
        "mempool",
        "listing",
        "listing",
        "listing",
        "listing",
        "broadcast"
    ]);
    assert_eq!(f.broadcasts()[0].0, index(32));

    let f = after_new_blocks();
    f.set(|walletd| {
        walletd.page_len = 1;
        walletd.bases = (30..40).map(index).collect();
    });
    let text = plain_text(f.broadcast_saved(&saved).unwrap_err());
    assert_eq!(
        text,
        "[saved-taker-fee] the chain moved on during the last of 3 listings of the unspent outputs"
    );
    assert!(f.broadcasts().is_empty(), "the fee was broadcast");
    let listed = f.steps().iter().filter(|step| **step == "listing").count();
    assert_eq!(listed, 6, "three listings of two pages each");
}

/// Sia 16: the text of a refused broadcast carries no JSON of the transaction, also when walletd quotes the request,
/// for a new fee and for a saved one.
#[test]
fn the_text_of_a_refused_broadcast_does_not_quote_the_transaction() {
    let f = at_signature();
    f.set(|walletd| walletd.on_broadcast = OnBroadcast::RefuseQuoting);
    let text = plain_text(f.send_fee(false).unwrap_err());
    assert!(text.starts_with("[taker-fee] broadcast failed: "));
    assert!(text.contains("400"));
    assert_no_transaction(&text, &f.saved()[0]);

    let saved = f.saved().remove(0);
    let f = after_new_blocks();
    f.set(|walletd| walletd.on_broadcast = OnBroadcast::RefuseQuoting);
    let text = plain_text(f.broadcast_saved(&saved).unwrap_err());
    assert!(text.starts_with("[saved-taker-fee] broadcast failed: "));
    assert!(text.contains("400"));
    assert_no_transaction(&text, &saved);
    assert_eq!(f.broadcasts().len(), 1, "a refused fee is broadcast once");
}

/// A listed element with another id in place of an input is refused: the id of the transaction would change.
#[test]
fn proofs_that_would_change_the_id_are_refused() {
    let saved = tx_of(&saved_fee()).0;
    let element = |n| serde_json::from_value::<SiacoinElement>(output(n, SC, 3, &[])).unwrap();
    let basis = serde_json::from_value::<ChainIndex>(index(30)).unwrap();
    let same: Vec<SiacoinElement> = saved.siacoin_inputs.iter().map(|input| input.parent.clone()).collect();

    assert_eq!(with_proofs(&saved, same, basis.clone()).unwrap().txid(), saved.txid());
    assert!(matches!(
        with_proofs(&saved, vec![element(1), element(8)], basis),
        Err(SavedTakerFeeError::IdChanged)
    ));
}
