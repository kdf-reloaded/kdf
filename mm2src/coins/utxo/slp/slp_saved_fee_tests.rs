//! CRD ch.51 R27a for an SLP token, against a scripted Electrum server and a scripted bchd node: the taker fee is
//! signed, checked by the bchd node, saved, and only then broadcast; a fee step that runs again broadcasts the saved
//! bytes and signs nothing. No wait and no public network.

use super::*;
use crate::answer_stub::{http_response, serve_bytes};
use crate::saved_fee::SaveSignedFee;
use crate::utxo::bch::{bch_coin_over_fields_and_bchd_for_test, bch_coin_without_network_for_test};
use crate::utxo::bchd_pb::{CheckSlpTransactionRequest, CheckSlpTransactionResponse};
use crate::utxo::rpc_clients::electrum_rpc_client::electrum_client_over_stub;
use crate::utxo::rpc_clients::electrum_script_hash;
use crate::utxo::rpc_clients::electrum_stub_server::StubServer;
use crate::utxo::utxo_swap_evidence_tests::{adopted_fields, start_servers, txid_hex};
use crate::utxo::utxo_tests::utxo_coin_fields_for_test;
use crate::utxo::{output_script, send_outputs_from_my_address_saving, RecentlySpentOutPoints, ScriptType,
                  SIGNED_FEE_NOT_SAVED};
use crate::Transaction;
use common::block_on;
use futures::lock::Mutex as AsyncMutex;
use prost::Message;
use script::SignatureVersion;
use std::sync::Mutex as StdMutex;

const BROADCAST: &str = "blockchain.transaction.broadcast";
const GET_TX: &str = "blockchain.transaction.get";
const LIST_UNSPENT: &str = "blockchain.scripthash.listunspent";
const DUST: u64 = 1000;
/// The token amount of the one token output of the address, in the token's base units.
const TOKEN_AMOUNT: u64 = 5000;
/// The fee of the tests, 0.1 of a token with 4 decimals.
const FEE_AMOUNT: u64 = 1000;
const REFUSAL_REASON: &str = "outputs greater than inputs";
const PLACEHOLDER: &str = "<signed transaction>";

/// One step of a fee send before its broadcast.
#[derive(Debug, PartialEq)]
struct Step {
    what: &'static str,
    /// Whether the platform coin's record of the recently spent outputs was locked at that moment.
    guard_held: bool,
    /// How many broadcasts the server had been asked for.
    broadcasts: usize,
}

/// What the scripted bchd node and the save of a test saw, in order.
struct Steps {
    log: StdMutex<Vec<Step>>,
    record: Arc<AsyncMutex<RecentlySpentOutPoints>>,
    server: Arc<StubServer>,
}

impl Steps {
    fn note(&self, what: &'static str) {
        let step = Step {
            what,
            guard_held: self.record.try_lock().is_none(),
            broadcasts: self.server.requests(BROADCAST),
        };
        self.log.lock().unwrap().push(step);
    }

    fn checks(&self) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|step| step.what == "check")
            .count()
    }
}

struct Fixture {
    token: SlpToken,
    server: Arc<StubServer>,
    steps: Arc<Steps>,
    saved: Arc<StdMutex<Vec<Vec<u8>>>>,
}

fn token_id() -> H256 { H256::from("bb309e48930671582bea508f9a1d9b491e49b69be3d6f372dc08da2ac6e90eb7") }

/// The script of the address of the tests' key.
fn my_script() -> Script {
    let coin = bch_coin_without_network_for_test();
    output_script(coin.as_ref().derivation_method.unwrap_iguana(), ScriptType::P2PKH)
}

/// The transaction whose output 1 holds the token outputs of the address.
fn token_funding() -> UtxoTx {
    let mut tx = UtxoTx::default();
    tx.version = 1;
    tx.inputs.push(chain::TransactionInput {
        previous_output: OutPoint {
            hash: H256::from([3; 32]),
            index: 0,
        },
        script_sig: vec![1, 2, 3].into(),
        sequence: 0,
        script_witness: vec![],
    });
    tx.outputs = vec![slp_send_output(&token_id(), &[TOKEN_AMOUNT]), TransactionOutput {
        value: DUST,
        script_pubkey: my_script().to_bytes(),
    }];
    tx
}

fn token_outpoint() -> OutPoint {
    OutPoint {
        hash: token_funding().hash(),
        index: 1,
    }
}

/// The plain output of the platform coin that pays the transaction fee.
fn plain_outpoint() -> OutPoint {
    OutPoint {
        hash: H256::from([1; 32]),
        index: 0,
    }
}

/// Both outputs the server lists, the token output first.
fn funding() -> Vec<OutPoint> { vec![token_outpoint(), plain_outpoint()] }

/// The verbose answer for `tx`, which the listing of the token asks for.
fn show_verbose(server: &StubServer, tx: &UtxoTx) {
    let verbose = json!({
        "hex": hex::encode(tx.tx_hex()),
        "txid": txid_hex(tx),
        "version": 1,
        "locktime": 0,
        "vin": [],
        "vout": [],
        "confirmations": 1,
    });
    server.set_params_result(GET_TX, json!([txid_hex(tx), true]), verbose);
}

/// A token over a scripted Electrum server that lists one token output and one plain output of the address, accepts
/// every broadcast and shows no transaction asked for by id, and over a scripted bchd node whose check accepts every
/// transaction, or refuses every one when `check_refuses` is set.
fn fixture_with_check(check_refuses: bool) -> Fixture {
    fixture_with_refusal(check_refuses.then(|| REFUSAL_REASON.to_owned()))
}

/// [`fixture_with_check`] whose check refuses every transaction with the reason `refusal`, if there is one.
fn fixture_with_refusal(refusal: Option<String>) -> Fixture { fixture_with_refusal_of(move |_| refusal.clone()) }

/// The transaction of a `CheckSlpTransaction` request: the gRPC-web frame after the head is a flag byte, the length
/// of the message and the message.
fn checked_transaction(request: &[u8]) -> Vec<u8> {
    let end = request.windows(4).position(|window| window == b"\r\n\r\n").unwrap();
    let frame = &request[end + 4..];
    let length = u32::from_be_bytes(frame[1..5].try_into().unwrap()) as usize;
    CheckSlpTransactionRequest::decode(&frame[5..5 + length])
        .unwrap()
        .transaction
}

/// [`fixture_with_refusal`] whose check refuses a transaction with the reason that `refusal` gives for its bytes, if
/// it gives one.
fn fixture_with_refusal_of(refusal: impl Fn(&[u8]) -> Option<String> + Send + 'static) -> Fixture {
    let funding_tx = token_funding();
    let (client, server) = electrum_client_over_stub(|server| {
        server.set_result(LIST_UNSPENT, json!([]));
        server.set_scripthash_result(
            LIST_UNSPENT,
            &hex::encode(electrum_script_hash(&my_script())),
            json!([
                {"tx_hash": txid_hex(&funding_tx), "tx_pos": 1, "height": 10, "value": DUST},
                {"tx_hash": "01".repeat(32), "tx_pos": 0, "height": 10, "value": 900_000},
            ]),
        );
        server.set_result(BROADCAST, json!("ab".repeat(32)));
        show_verbose(server, &funding_tx);
    });
    let server = Arc::new(server);
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Electrum(client), None, false);
    fields.conf.ticker = "BCH".to_owned();
    fields.conf.asset_chain = false;
    fields.conf.zcash = false;
    fields.conf.overwintered = false;
    fields.conf.tx_version = 1;
    fields.conf.fork_id = 0x40;
    fields.conf.signature_version = SignatureVersion::ForkId;
    let steps = Arc::new(Steps {
        log: StdMutex::default(),
        record: fields.recently_spent_outpoints.clone(),
        server: server.clone(),
    });
    let noted = steps.clone();
    let port = serve_bytes(move |request| {
        // The check of the spent token outputs is answered without a result, which refuses nothing.
        let mut message = Vec::new();
        if String::from_utf8_lossy(request).contains("/pb.bchrpc/CheckSlpTransaction") {
            noted.note("check");
            let refusal = refusal(&checked_transaction(request));
            message = CheckSlpTransactionResponse {
                is_valid: refusal.is_none(),
                invalid_reason: refusal.unwrap_or_default(),
                best_height: 0,
            }
            .encode_to_vec();
        }
        let mut body = vec![0];
        body.extend_from_slice(&(message.len() as u32).to_be_bytes());
        body.extend_from_slice(&message);
        http_response("200 OK", "application/grpc-web", &body)
    });
    let bchd = format!("http://127.0.0.1:{port}");
    let platform = bch_coin_over_fields_and_bchd_for_test(fields, &[&bchd]);
    Fixture {
        token: SlpToken::new(4, "FUSD".into(), token_id(), platform, 0),
        server,
        steps,
        saved: Arc::default(),
    }
}

fn fixture() -> Fixture { fixture_with_check(false) }

fn fee() -> DexFee { DexFee::Standard("0.1".parse::<BigDecimal>().unwrap().into()) }

fn fee_addr() -> &'static [u8] { mm2_net_config::net_config_or_panic(8762).dex_fee_addr_raw_pubkey() }

impl Fixture {
    /// Sends the fee through the saved-first call, with a save that notes its call and fails when `fails` is set.
    fn send_fee(&self, fails: bool) -> Result<TransactionEnum, TransactionErr> {
        let (steps, saved) = (self.steps.clone(), self.saved.clone());
        let save: SaveSignedFee = Arc::new(move |bytes: Vec<u8>| {
            steps.note("save");
            saved.lock().unwrap().push(bytes);
            Box::pin(futures::future::ready(if fails {
                Err("the record could not be written".to_owned())
            } else {
                Ok(())
            }))
        });
        block_on(self.token.send_taker_fee_saved_first(&fee(), fee_addr(), &[], save))
            .expect("the token supports the saved fee")
    }

    fn broadcast_saved(&self, bytes: &[u8]) -> Result<TransactionEnum, TransactionErr> {
        block_on(self.token.broadcast_saved_taker_fee(bytes)).expect("the token supports the saved fee")
    }

    fn saved(&self) -> Vec<Vec<u8>> { self.saved.lock().unwrap().clone() }

    /// The bytes of every broadcast the server was asked for, in order.
    fn broadcast_bytes(&self) -> Vec<Vec<u8>> {
        self.server
            .request_params(BROADCAST)
            .iter()
            .map(|params| hex::decode(params[0].as_str().expect("the broadcast carries the hex")).unwrap())
            .collect()
    }

    /// The outputs the next send of the token is offered: its token outputs, then the plain ones.
    fn offered(&self) -> Vec<OutPoint> {
        let (slp, plain, _guard) = block_on(self.token.slp_unspents_for_spend()).unwrap();
        let slp = slp.into_iter().map(|unspent| unspent.bch_unspent.outpoint);
        slp.chain(plain.into_iter().map(|unspent| unspent.outpoint)).collect()
    }
}

fn tx_of(bytes: &[u8]) -> UtxoTx { deserialize(bytes).unwrap() }

fn inputs_of(tx: &UtxoTx) -> Vec<OutPoint> { tx.inputs.iter().map(|input| input.previous_output).collect() }

/// The change of `fee_tx`: its token change and its plain change.
fn change_of(fee_tx: &UtxoTx) -> Vec<OutPoint> {
    [2, 3]
        .into_iter()
        .map(|index| OutPoint {
            hash: fee_tx.hash(),
            index,
        })
        .collect()
}

/// A fee signed and accepted by the servers of another node over the same wallet: the bytes a swap saved before a
/// restart.
fn fee_signed_elsewhere() -> Vec<u8> { fixture().send_fee(false).unwrap().tx_hex() }

/// A fixture whose check refuses every transaction with the reason that `reason` makes of its hex, and the bytes of
/// the one transaction it checked. A transaction carries the second it was signed in as its lock time, so only the
/// fixture that signed it knows its bytes.
fn fixture_quoting_the_checked_bytes(
    reason: impl Fn(&str) -> String + Send + 'static,
) -> (Fixture, impl Fn() -> Vec<u8>) {
    let checked: Arc<StdMutex<Vec<Vec<u8>>>> = Arc::default();
    let seen = checked.clone();
    let f = fixture_with_refusal_of(move |tx| {
        seen.lock().unwrap().push(tx.to_vec());
        Some(reason(&hex::encode(tx)))
    });
    let checked = move || {
        let checked = checked.lock().unwrap();
        assert_eq!(checked.len(), 1, "not one transaction was checked");
        checked[0].clone()
    };
    (f, checked)
}

/// The text of a refusal by the SLP check of the scripted bchd node.
fn refusal_text() -> String { format!("The transaction is not valid with reason {REFUSAL_REASON}") }

fn plain_text(err: TransactionErr) -> String {
    match err {
        TransactionErr::Plain(text) => text,
        _ => panic!("expected a plain error"),
    }
}

/// `text` quotes `bytes` neither as hex nor as a list of numbers.
fn assert_no_bytes(text: &str, bytes: &[u8]) {
    assert!(!text.contains(&hex::encode(bytes)), "the text carries the bytes as hex");
    assert!(
        !text.contains(&format!("{bytes:?}")),
        "the text carries the bytes as numbers"
    );
}

/// Every family 1: the fee is signed, checked, saved and only then broadcast; the saved bytes are the broadcast
/// bytes. The platform coin's guard is held at the check and at the save, and the accepted fee leaves only its own
/// change to the next send.
#[test]
fn the_signed_fee_is_checked_and_saved_before_it_is_broadcast() {
    let f = fixture();

    let sent = f.send_fee(false).unwrap().tx_hex();

    let step = |what| Step {
        what,
        guard_held: true,
        broadcasts: 0,
    };
    assert_eq!(*f.steps.log.lock().unwrap(), vec![step("check"), step("save")]);
    assert_eq!(f.saved(), vec![sent.clone()]);
    assert_eq!(f.broadcast_bytes(), vec![sent.clone()]);
    let tx = tx_of(&sent);
    assert_eq!(
        inputs_of(&tx),
        funding(),
        "the fee spends a token output and a plain output"
    );
    let change = TOKEN_AMOUNT - FEE_AMOUNT;
    assert_eq!(tx.outputs[0], slp_send_output(&token_id(), &[FEE_AMOUNT, change]));
    show_verbose(&f.server, &tx);
    assert_eq!(f.offered(), change_of(&tx));
}

/// Every family 2: a save that fails broadcasts nothing and enters no spent output, and the error is a plain one.
#[test]
fn a_fee_that_is_not_saved_is_not_broadcast() {
    let f = fixture();

    let text = plain_text(f.send_fee(true).unwrap_err());

    assert!(text.contains(SIGNED_FEE_NOT_SAVED));
    assert_eq!(f.saved().len(), 1);
    assert_no_bytes(&text, &f.saved()[0]);
    assert_eq!(f.server.requests(BROADCAST), 0, "nothing was broadcast");
    assert_eq!(f.offered(), funding(), "no spent output was entered");
}

/// A new fee that the SLP check refuses is neither saved nor broadcast, and the error names the reason.
#[test]
fn a_new_fee_the_slp_check_refuses_is_not_saved() {
    let f = fixture_with_check(true);

    let text = plain_text(f.send_fee(false).unwrap_err());

    assert!(text.contains(SIGNED_FEE_NOT_SAVED));
    assert!(text.contains(&refusal_text()));
    assert_eq!(f.steps.checks(), 1);
    assert!(f.saved().is_empty(), "a refused fee was saved");
    assert_eq!(f.server.requests(BROADCAST), 0, "nothing was broadcast");
    assert_eq!(f.offered(), funding(), "no spent output was entered");
}

/// The plain send keeps its answer to a refusal of the SLP check: an error that holds the transaction. Its text does
/// not quote the transaction.
#[test]
fn the_plain_send_still_answers_the_transaction_the_slp_check_refuses() {
    let f = fixture_with_check(true);

    let err = block_on(f.token.send_taker_fee(&fee(), fee_addr(), &[]).compat()).unwrap_err();

    match err {
        TransactionErr::TxRecoverable(tx, text) => {
            assert!(text.contains(REFUSAL_REASON));
            assert_no_bytes(&text, &tx.tx_hex());
        },
        _ => panic!("expected an error that holds the transaction"),
    }
    assert_eq!(f.steps.checks(), 1);
    assert_eq!(f.server.requests(BROADCAST), 0, "nothing was broadcast");
}

/// The token's broadcast, refused by the SLP check or by the server with a reason that quotes the hex: neither text
/// form of the error holds it.
#[test]
fn a_refused_broadcast_of_the_token_does_not_quote_its_hex() {
    let bytes = fee_signed_elsewhere();
    let reason = |quoted: &str| format!("the transaction {quoted} is refused");
    for refused_by_the_check in [true, false] {
        let quoting = reason(&hex::encode(&bytes));
        let f = fixture_with_refusal(refused_by_the_check.then(|| quoting.clone()));
        f.server.set_error(BROADCAST, &quoting);

        let err = block_on(f.token.broadcast_tx(&tx_of(&bytes))).unwrap_err().into_inner();

        for text in [err.to_string(), format!("{err:?}")] {
            assert!(text.contains(&reason(PLACEHOLDER)), "the reason is gone");
            assert_no_bytes(&text, &bytes);
        }
        assert_eq!(f.steps.checks(), 1);
        assert_eq!(f.server.requests(BROADCAST), usize::from(!refused_by_the_check));
    }
}

/// A new fee that the SLP check refuses with a reason that quotes its hex: the error does not quote it.
#[test]
fn a_new_fee_the_slp_check_refuses_with_its_hex_is_not_quoted() {
    // The check quotes the bytes it is asked about, those of the fee this fixture signed.
    let reason = |quoted: &str| format!("the transaction {quoted} is refused");
    let (f, checked) = fixture_quoting_the_checked_bytes(reason);

    let text = plain_text(f.send_fee(false).unwrap_err());

    assert!(text.contains(&reason(PLACEHOLDER)), "the reason is gone");
    assert_no_bytes(&text, &checked());
    assert_eq!(f.steps.checks(), 1);
    assert_eq!(f.server.requests(BROADCAST), 0, "nothing was broadcast");
}

/// Every family 3: a saved fee that the server shows (waiting or mined: the server answers the bytes alike) is sent
/// without a broadcast.
#[test]
fn a_saved_fee_the_server_shows_is_not_broadcast_again() {
    let saved = fee_signed_elsewhere();
    let f = fixture();
    let txid = txid_hex(&tx_of(&saved));
    f.server
        .set_params_result(GET_TX, json!([txid, false]), json!(hex::encode(&saved)));

    let sent = f.broadcast_saved(&saved).unwrap();

    assert_eq!(sent.tx_hex(), saved);
    assert_eq!(f.steps.checks(), 0);
    assert_eq!(f.server.requests(BROADCAST), 0, "nothing was broadcast");
}

/// Every family 4: a saved fee that the server does not show is checked and broadcast once as it is, under the
/// platform coin's guard. SLP 10: after it neither the token nor the platform coin selects the fee's inputs, the
/// token output and the plain one.
#[test]
fn a_saved_fee_that_is_not_shown_is_broadcast_as_it_is_and_its_inputs_are_spent() {
    let saved = fee_signed_elsewhere();
    let f = fixture();

    let sent = f.broadcast_saved(&saved).unwrap();

    assert_eq!(sent.tx_hex(), saved);
    assert_eq!(f.broadcast_bytes(), vec![saved.clone()], "the saved bytes, as they are");
    assert_eq!(*f.steps.log.lock().unwrap(), vec![Step {
        what: "check",
        guard_held: true,
        broadcasts: 0,
    }]);

    let fee_tx = tx_of(&saved);
    show_verbose(&f.server, &fee_tx);
    assert_eq!(f.offered(), change_of(&fee_tx));
    let outputs = vec![TransactionOutput {
        value: 100_000,
        script_pubkey: my_script().to_bytes(),
    }];
    let next = block_on(send_outputs_from_my_address_saving(
        f.token.platform_coin().clone(),
        outputs,
        None,
    ))
    .unwrap();
    assert_eq!(
        inputs_of(&next),
        change_of(&fee_tx)[1..],
        "the platform coin spends the plain change of the fee only"
    );
}

/// Every family 5: bytes that are not a transaction are an error, nothing is checked or broadcast, and the bytes are
/// not in the text.
#[test]
fn bytes_that_are_not_a_transaction_are_refused_without_a_broadcast() {
    let f = fixture();
    let bytes = [0xde, 0xad, 0xbe, 0xef, 0x01, 0x02, 0x03];

    let text = plain_text(f.broadcast_saved(&bytes).unwrap_err());

    assert_no_bytes(&text, &bytes);
    assert_eq!(f.steps.checks(), 0);
    assert_eq!(f.server.requests(BROADCAST), 0, "nothing was broadcast");
    assert_eq!(f.offered(), funding());
}

/// Every family 6, new fee: a failed broadcast whose transaction the server then shows counts as sent.
#[test]
fn a_failed_broadcast_of_a_new_fee_that_is_then_shown_counts_as_sent() {
    let f = fixture();
    f.server.set_error(BROADCAST, "connection reset");
    f.server.set_result(GET_TX, json!("00"));

    let sent = f.send_fee(false).unwrap();

    assert_eq!(f.broadcast_bytes(), vec![sent.tx_hex()]);
}

/// Every family 6, saved fee: a failed broadcast whose transaction the server then shows counts as sent.
#[test]
fn a_failed_broadcast_of_a_saved_fee_that_is_then_shown_counts_as_sent() {
    let saved = fee_signed_elsewhere();
    let f = fixture();
    f.server.set_error(BROADCAST, "connection reset");
    // The first look finds nothing; the look after the failed broadcast finds the transaction.
    f.server
        .set_error_times(GET_TX, "No such mempool or blockchain transaction", 1);
    f.server.set_result(GET_TX, json!("00"));

    let sent = f.broadcast_saved(&saved).unwrap();

    assert_eq!(sent.tx_hex(), saved);
    assert_eq!(f.broadcast_bytes(), vec![saved]);
}

/// SLP 9: saved bytes that the SLP check refuses are not sent to the server; the error does not quote them, and the
/// inputs stay offered.
#[test]
fn a_saved_fee_the_slp_check_refuses_is_not_broadcast() {
    let saved = fee_signed_elsewhere();
    let f = fixture_with_check(true);

    let text = plain_text(f.broadcast_saved(&saved).unwrap_err());

    assert!(text.contains(&refusal_text()));
    assert_no_bytes(&text, &saved);
    assert_eq!(f.steps.checks(), 1);
    assert_eq!(f.server.requests(BROADCAST), 0, "nothing was broadcast");
    assert_eq!(f.offered(), funding());
}

/// A saved fee that the server refuses with an answer that quotes the hex: the error carries the placeholder in its
/// place, and the inputs stay offered.
#[test]
fn a_refused_broadcast_of_a_saved_fee_does_not_quote_its_hex() {
    let saved = fee_signed_elsewhere();
    let f = fixture();
    let refusal = |quoted: &str| format!("the transaction {quoted} was rejected by network rules");
    f.server.set_error(BROADCAST, &refusal(&hex::encode(&saved)));

    let text = plain_text(f.broadcast_saved(&saved).unwrap_err());

    assert!(text.contains(&refusal(PLACEHOLDER)));
    assert_no_bytes(&text, &saved);
    assert_eq!(f.broadcast_bytes(), vec![saved]);
    assert_eq!(f.offered(), funding());
}

/// The payments of a legacy swap, saved before their broadcast through the same send.
mod payment {
    use super::*;
    use crate::saved_fee::SIGNED_PAYMENT_NOT_SAVED;
    use crate::saved_payment::{refused_for_unconfirmed_chain, SwapPaymentArgs};

    const GET_HISTORY: &str = "blockchain.scripthash.get_history";
    const CHAIN_REFUSAL: &str = "the transaction was rejected by network rules.\n\n64: too-long-mempool-chain";

    /// The payment of the swap whose secret hash is made of `seed`. The two roles pay alike.
    fn payment(seed: u8) -> SwapPaymentArgs {
        SwapPaymentArgs {
            time_lock: 1_700_000_000,
            my_pub: fee_addr().to_vec(),
            other_pub: fee_addr().to_vec(),
            secret_hash: vec![seed; 20],
            amount: "0.1".parse().unwrap(),
            swap_contract_address: None,
            search_from_block: 100,
        }
    }

    impl Fixture {
        fn pay(&self, payment: &SwapPaymentArgs, fails: bool) -> Result<TransactionEnum, TransactionErr> {
            let (steps, saved) = (self.steps.clone(), self.saved.clone());
            let save: SaveSignedFee = Arc::new(move |bytes: Vec<u8>| {
                steps.note("save");
                saved.lock().unwrap().push(bytes);
                Box::pin(futures::future::ready(if fails {
                    Err("the record could not be written".to_owned())
                } else {
                    Ok(())
                }))
            });
            block_on(self.token.send_payment_saved_first(payment, save)).expect("the token saves its payment first")
        }
    }

    /// The payment is signed, checked, saved and only then broadcast; a save that fails broadcasts nothing.
    #[test]
    fn the_signed_payment_is_checked_and_saved_before_it_is_broadcast() {
        let f = fixture();
        let sent = f.pay(&payment(1), false).unwrap().tx_hex();
        let step = |what| Step {
            what,
            guard_held: true,
            broadcasts: 0,
        };
        assert_eq!(*f.steps.log.lock().unwrap(), vec![step("check"), step("save")]);
        assert_eq!(f.saved(), vec![sent.clone()]);
        assert_eq!(f.broadcast_bytes(), vec![sent]);

        let f = fixture();
        let text = plain_text(f.pay(&payment(1), true).unwrap_err());
        assert!(text.contains(SIGNED_PAYMENT_NOT_SAVED), "{text}");
        assert_eq!(f.server.requests(BROADCAST), 0, "nothing was broadcast");
    }

    /// The payment refused for the unconfirmed chain is in the error of the send, which the swap reads to start its
    /// wait; the plain payment send turns the error into text. After the block the same bytes are accepted.
    #[test]
    fn a_payment_refused_for_the_chain_keeps_its_transaction() {
        let f = fixture();
        f.server.set_error(BROADCAST, CHAIN_REFUSAL);

        let err = f.pay(&payment(1), false).unwrap_err();

        let saved = f.saved();
        assert_eq!(saved.len(), 1);
        assert_eq!(err.get_tx().expect("the error keeps the payment").tx_hex(), saved[0]);
        assert!(refused_for_unconfirmed_chain(&err), "{err:?}");

        f.server.clear_error(BROADCAST);
        let sent = block_on(f.token.broadcast_saved_payment(&saved[0])).unwrap().unwrap();
        assert_eq!(sent.tx_hex(), saved[0]);
        assert_eq!(f.broadcast_bytes(), vec![saved[0].clone(), saved[0].clone()]);
        assert_eq!(f.saved().len(), 1, "nothing was signed for it");
    }

    /// The texts about the signed bytes of a payment hold the placeholder in place of its hex, in the check before the
    /// save and in the answer to a resend.
    #[test]
    fn the_texts_about_a_payment_hold_the_placeholder() {
        let saved = fixture().pay(&payment(1), false).unwrap().tx_hex();
        let refused = |quoted: &str| format!("refused {quoted}");

        let f = fixture();
        f.server.set_error(BROADCAST, &refused(&hex::encode(&saved)));
        let text = plain_text(block_on(f.token.broadcast_saved_payment(&saved)).unwrap().unwrap_err());
        assert!(
            text.contains(&refused(PLACEHOLDER)),
            "the refusal with the placeholder is gone"
        );
        assert_no_bytes(&text, &saved);

        // The check quotes the bytes it is asked about, those this fixture signed: their lock time is the second of
        // the signing, so they are not the bytes above.
        let (f, checked) = fixture_quoting_the_checked_bytes(refused);
        let text = plain_text(f.pay(&payment(1), false).unwrap_err());
        assert!(
            text.contains(SIGNED_PAYMENT_NOT_SAVED),
            "the text does not tell the payment is not saved"
        );
        assert!(
            text.contains(&refused(PLACEHOLDER)),
            "the refusal with the placeholder is gone"
        );
        assert_no_bytes(&text, &checked());
        assert_eq!(f.server.requests(BROADCAST), 0, "nothing was broadcast");

        let f = fixture_with_check(true);
        let text = plain_text(f.pay(&payment(1), false).unwrap_err());
        assert!(
            text.contains(SIGNED_PAYMENT_NOT_SAVED),
            "the text does not tell the payment is not saved"
        );
        assert!(text.contains(&refusal_text()), "the refusal of the check is gone");
    }

    /// The first input of a token payment is the token output. Another transaction in a block that spends it makes the
    /// payment dead; a version of the payment, told by the payment script it pays, does not.
    #[test]
    fn the_token_output_decides_whether_the_payment_is_dead() {
        let f = fixture();
        f.server.set_error(BROADCAST, CHAIN_REFUSAL);
        f.pay(&payment(1), false).unwrap_err();
        f.pay(&payment(2), false).unwrap_err();
        let saved = f.saved();
        assert_eq!(inputs_of(&tx_of(&saved[0])), funding());

        // The question is put to two servers that must agree.
        let servers = block_on(start_servers(2));
        let platform = bch_coin_over_fields_and_bchd_for_test(adopted_fields(&[&servers[0], &servers[1]], None), &[
            "https://bchd1.example",
            "https://bchd2.example",
        ]);
        let token = SlpToken::new(4, "FUSD".into(), token_id(), platform, 0);
        let is_dead = || block_on(token.is_saved_payment_dead(&saved[0], &payment(1)));
        // The servers show `tx` at `height` in the history of the address.
        let show = |tx: &UtxoTx, height: i64| {
            for server in &servers {
                server.set_result(GET_HISTORY, json!([{"tx_hash": txid_hex(tx), "height": height}]));
                server.set_params_result(GET_TX, json!([txid_hex(tx), false]), json!(hex::encode(tx.tx_hex())));
            }
        };

        for server in &servers {
            server.set_result(GET_HISTORY, json!([]));
        }
        assert_eq!(is_dead(), Ok(false), "nothing spends the input");
        let mut version = tx_of(&saved[0]);
        version.lock_time += 1;
        show(&version, 101);
        assert_eq!(is_dead(), Ok(false), "a version is in a block");
        let of_another_swap = tx_of(&saved[1]);
        show(&of_another_swap, 0);
        assert_eq!(is_dead(), Ok(false), "the spender waits");
        show(&of_another_swap, 101);
        assert_eq!(is_dead(), Ok(true));
        servers[1].set_result(GET_HISTORY, json!([]));
        assert!(is_dead().is_err(), "the two servers do not agree");
    }
}
