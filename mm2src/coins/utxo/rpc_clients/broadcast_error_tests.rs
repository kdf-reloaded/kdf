//! The error of a failed broadcast holds no bytes of the transaction, for both clients and both functions that
//! broadcast, against scripted servers. No wait and no public network.

use super::electrum_rpc_client::electrum_client_over_stub;
use super::electrum_stub_server::StubServer;
use super::*;
use crate::answer_stub::{http_response, serve};
use crate::broadcast_watch::is_electrum_refusal;
use crate::saved_fee::answer_means_already_known;
use crate::utxo::min_fee_retry::parse_refusal;
use crate::utxo::utxo_common::non_final_rejection;
use chain::TransactionInput;
use common::block_on;
use serde_json::json;
use std::sync::Mutex as StdMutex;

const ELECTRUM_METHOD: &str = "blockchain.transaction.broadcast";
const NATIVE_METHOD: &str = "sendrawtransaction";

/// The function of a client that broadcasts.
#[derive(Clone, Copy, Debug)]
enum Function {
    SendTransaction,
    SendRawTransaction,
}

const FUNCTIONS: [Function; 2] = [Function::SendTransaction, Function::SendRawTransaction];

/// A transaction whose hex is longer than the part of a message that the short text form shows.
fn tx() -> UtxoTx {
    UtxoTx {
        version: 1,
        inputs: vec![TransactionInput {
            previous_output: OutPoint {
                hash: H256::from([3; 32]),
                index: 0,
            },
            script_sig: (0..400).map(|i| (i % 251) as u8).collect::<Vec<_>>().into(),
            sequence: 0,
            script_witness: vec![],
        }],
        ..UtxoTx::default()
    }
}

fn tx_bytes() -> Vec<u8> { serialize(&tx()).take() }

fn tx_hex() -> String { hex::encode(tx_bytes()) }

fn broadcast(client: &dyn UtxoRpcClientOps, function: Function) -> Result<H256Json, MmError<UtxoRpcError>> {
    let sent = match function {
        Function::SendTransaction => client.send_transaction(&tx()),
        Function::SendRawTransaction => client.send_raw_transaction(tx_bytes().into()),
    };
    block_on(sent.compat())
}

/// Both text forms of the error of a broadcast that fails.
fn error_texts(client: &dyn UtxoRpcClientOps, function: Function) -> [String; 2] {
    let error = broadcast(client, function).unwrap_err().into_inner();
    [format!("{error:?}"), error.to_string()]
}

/// `text` holds neither the hex of the transaction, in any case of the letters, nor its first bytes.
fn assert_no_hex(text: &str, function: Function) {
    let lowered = text.to_ascii_lowercase();
    assert!(!lowered.contains(&tx_hex()), "{function:?}: the text holds the hex");
    assert!(
        !lowered.contains(&tx_hex()[..64]),
        "{function:?}: the text holds a part of the hex"
    );
}

/// A message of a node that quotes the transaction twice, the second time in upper case.
fn quoting_message() -> String {
    format!(
        "rejected by network rules: {} and {}, end of the message",
        tx_hex(),
        tx_hex().to_uppercase()
    )
}

fn quoting_error() -> Json { json!({"code": -26, "message": quoting_message(), "data": [{"tx": tx_hex()}]}) }

/// [`quoting_message`] as an error text shows it.
const MESSAGE_SHOWN: &str =
    "rejected by network rules: <signed transaction> and <signed transaction>, end of the message";

fn native_client(port: u16) -> NativeClient {
    NativeClient(Arc::new(NativeClientImpl {
        coin_ticker: "RIN".to_owned(),
        uri: format!("http://127.0.0.1:{port}/"),
        auth: "Basic dXNlcjpwYXNz".to_owned(),
        ..Default::default()
    }))
}

/// A native client whose node answers every request with `status` and `body`, and the requests the node got.
fn native_client_answered(status: &'static str, body: Json) -> (NativeClient, Arc<StdMutex<Vec<String>>>) {
    let requests = Arc::new(StdMutex::new(Vec::new()));
    let noted = requests.clone();
    let reply = http_response(status, "application/json", body.to_string().as_bytes());
    let port = serve(move |request| {
        noted.lock().unwrap().push(request.to_owned());
        reply.clone()
    });
    (native_client(port), requests)
}

#[test]
fn an_electrum_refusal_that_quotes_the_transaction_is_shown_without_it() {
    for function in FUNCTIONS {
        let (client, server) = electrum_client_over_stub(|server| {
            server.set_error_object(ELECTRUM_METHOD, quoting_error());
        });

        let texts = error_texts(&client, function);

        for text in &texts {
            assert_no_hex(text, function);
            assert!(text.contains(MESSAGE_SHOWN), "{function:?}: the message is gone");
            assert!(text.contains(ELECTRUM_METHOD), "{function:?}: the method is gone");
            assert!(text.contains(&server.addr()), "{function:?}: the server is gone");
            assert!(text.contains("-26"), "{function:?}: the code is gone");
        }
        assert!(texts[0].contains("params: [String(\"<signed transaction>\")]"));
        // The server got the transaction itself.
        assert_eq!(server.request_params(ELECTRUM_METHOD), vec![json!([tx_hex()])]);
    }
}

/// A node's refusal comes as an error object in a success answer, or in an answer with a failure status, which the
/// client reads as a transport error.
#[test]
fn a_native_refusal_that_quotes_the_transaction_is_shown_without_it() {
    for status in ["200 OK", "500 Internal Server Error"] {
        for function in FUNCTIONS {
            let (client, requests) =
                native_client_answered(status, json!({"result": null, "error": quoting_error(), "id": "0"}));

            let texts = error_texts(&client, function);

            for text in &texts {
                assert_no_hex(text, function);
                assert!(text.contains(MESSAGE_SHOWN), "{function:?}: the message is gone");
                assert!(text.contains(NATIVE_METHOD), "{function:?}: the method is gone");
                assert!(text.contains("-26"), "{function:?}: the code is gone");
            }
            // The node got the transaction itself.
            let requests = requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].contains(&format!("\"params\":[\"{}\"]", tx_hex())));
        }
    }
}

/// An answer that is not a transaction id, and a server that cannot be asked.
#[test]
fn a_parse_error_and_a_transport_error_of_a_broadcast_hold_no_transaction() {
    for function in FUNCTIONS {
        let (electrum, _server) = electrum_client_over_stub(|server| {
            server.set_result(ELECTRUM_METHOD, json!(tx_hex()));
        });
        let (native, _) = native_client_answered("200 OK", json!({"result": tx_hex(), "error": null, "id": "0"}));
        for client in [&electrum as &dyn UtxoRpcClientOps, &native] {
            let error = broadcast(client, function).unwrap_err().into_inner();
            assert!(matches!(&error, UtxoRpcError::ResponseParseError(e)
                if matches!(e.error, JsonRpcErrorType::Parse(_, _))));
            assert_no_hex(&format!("{error:?}"), function);
            assert_no_hex(&error.to_string(), function);
        }

        let no_servers = ElectrumClient(Arc::new(ElectrumClientImpl::new("MOCK".to_owned(), vec![])));
        let closed_port = native_client(1);
        for client in [&no_servers as &dyn UtxoRpcClientOps, &closed_port] {
            let error = broadcast(client, function).unwrap_err().into_inner();
            assert!(matches!(&error, UtxoRpcError::Transport(_)), "{function:?}");
            assert_no_hex(&format!("{error:?}"), function);
            assert_no_hex(&error.to_string(), function);
        }
    }
}

/// Every kind of error whose own text holds the hex.
#[test]
fn every_kind_of_broadcast_error_loses_the_transaction_and_keeps_the_rest() {
    let addr = || JsonRpcRemoteAddr("127.0.0.1:1".to_owned());
    let kinds = [
        JsonRpcErrorType::InvalidRequest(quoting_message()),
        JsonRpcErrorType::Transport(quoting_message()),
        JsonRpcErrorType::Parse(addr(), quoting_message()),
        JsonRpcErrorType::Response(addr(), json!(quoting_message())),
        JsonRpcErrorType::Response(addr(), quoting_error()),
    ];
    for error in kinds {
        let kind = std::mem::discriminant(&error);
        let error = broadcast_error_without_tx(
            JsonRpcError {
                client_info: "coin: MOCK".to_owned(),
                request: JsonRpcRequestEnum::Single(JsonRpcRequest {
                    jsonrpc: "2.0".to_owned(),
                    id: "7".to_owned(),
                    method: ELECTRUM_METHOD.to_owned(),
                    params: vec![json!(tx_hex()), json!(true)],
                }),
                error,
            },
            &tx_bytes(),
        );

        assert!(
            std::mem::discriminant(&error.error) == kind,
            "the kind of the error changed"
        );
        match &error.request {
            JsonRpcRequestEnum::Single(request) => {
                assert_eq!(request.params, vec![json!(SIGNED_TX_PLACEHOLDER), json!(true)]);
                assert_eq!(request.id, "7");
            },
            JsonRpcRequestEnum::Batch(_) => panic!("the request became a batch"),
        }
        let error = UtxoRpcError::from(error);
        for text in [format!("{error:?}"), error.to_string()] {
            assert_no_hex(&text, Function::SendRawTransaction);
            for kept in [MESSAGE_SHOWN, "coin: MOCK", ELECTRUM_METHOD] {
                assert!(text.contains(kept), "a part of the error is gone");
            }
        }
    }
}

/// What the callers read from a failed broadcast: a refusal for a lock time, an answer that means sent, a refusal for
/// the fee, and a refusal by the server as such.
fn classified(client: &UtxoRpcClientEnum, error: UtxoRpcError) -> (Vec<(bool, bool, Option<Option<u64>>)>, bool) {
    let texts = [error.to_string(), format!("{error:?}")];
    let from_texts = texts
        .iter()
        .map(|text| {
            (
                non_final_rejection(text).is_some(),
                answer_means_already_known(text),
                parse_refusal(text).map(|refusal| refusal.named_fee),
            )
        })
        .collect();
    let refused = is_electrum_refusal::<H256Json>(client, &MmError::err(error));
    (from_texts, refused)
}

/// The same refusal is read alike from the error of the client's broadcast and from the error of the bare request,
/// which still holds the transaction.
#[test]
fn a_refusal_is_read_alike_with_and_without_the_transaction() {
    for (message, expected) in [
        ("64: non-final", (true, false, None)),
        ("257: txn-already-known", (false, true, None)),
        (
            "the transaction was rejected by network rules.\n\nmempool min fee not met, 226 < 704\n",
            (false, false, Some(Some(704))),
        ),
        ("16: bad-txns-inputs-missingorspent", (false, false, None)),
    ] {
        let check = |client: UtxoRpcClientEnum, bare: JsonRpcError, refused: bool| {
            assert!(
                format!("{bare:?}").contains(&tx_hex()),
                "the bare request holds the transaction"
            );
            let before = classified(&client, bare.into());
            assert_eq!(before, (vec![expected, expected], refused), "{message}");
            for function in FUNCTIONS {
                let error = broadcast(&*client, function).unwrap_err().into_inner();
                assert_eq!(classified(&client, error), before, "{function:?}: {message}");
            }
        };

        let (electrum, _server): (ElectrumClient, StubServer) = electrum_client_over_stub(|server| {
            server.set_error_object(ELECTRUM_METHOD, json!({"code": 1, "message": message}));
        });
        let request: RpcRes<H256Json> = rpc_func!(electrum, ELECTRUM_METHOD, tx_hex());
        let bare = block_on(request.compat()).unwrap_err();
        check(UtxoRpcClientEnum::Electrum(electrum), bare, true);

        for status in ["200 OK", "500 Internal Server Error"] {
            let answer = json!({"result": null, "error": {"code": -26, "message": message}, "id": "0"});
            let (native, _) = native_client_answered(status, answer);
            let request: RpcRes<H256Json> = rpc_func!(native, NATIVE_METHOD, tx_hex());
            let bare = block_on(request.compat()).unwrap_err();
            check(UtxoRpcClientEnum::Native(native), bare, false);
        }
    }
}
