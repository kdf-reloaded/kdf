//! The wallet a coin read through its own daemon uses (plan `native-daemon-descriptor-wallets`): the choice at
//! activation, the requests that go to it, the imports and reads on each kind of wallet, the BIP 380 checksum and the
//! texts, against a scripted daemon on a loopback port.

use super::*;
use crate::answer_stub::{http_response, serve};
use common::block_on;
use serde_json::json;
use std::sync::Mutex as StdMutex;

const NAME: &str = "kdf-1a2b3c4d";
const ADDRESS: &str = "RQq6fWoy8aGGMLjvRfMY5mBNVm2RQxJyLa";

/// What the scripted daemon answers.
enum Reply {
    Result(Json),
    /// The daemon's error answer with this code, sent as Bitcoin Core sends it: HTTP 404 for the code -32601, HTTP 500
    /// for any other.
    Error(i64),
    /// The daemon closes the connection without an answer, as a daemon that is down does.
    Hangup,
}

/// One request the daemon received: the path, the method and the parameters.
type Call = (String, String, Json);

struct Daemon {
    client: NativeClient,
    calls: Arc<StdMutex<Vec<Call>>>,
}

impl Daemon {
    fn new(answer: impl Fn(&str, &str, &Json) -> Reply + Send + 'static) -> Daemon {
        let calls = Arc::new(StdMutex::new(Vec::new()));
        let seen = calls.clone();
        let port = serve(move |request| {
            let path = request.split_whitespace().nth(1).unwrap().to_owned();
            let call: Json = json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
            let method = call["method"].as_str().unwrap().to_owned();
            let params = call["params"].clone();
            let reply = answer(&path, &method, &params);
            seen.lock().unwrap().push((path, method, params));
            match reply {
                Reply::Hangup => Vec::new(),
                Reply::Result(result) => {
                    let body = json!({"result": result, "error": null, "id": call["id"]});
                    http_response("200 OK", "application/json", body.to_string().as_bytes())
                },
                Reply::Error(code) => {
                    let body =
                        json!({"result": null, "error": {"code": code, "message": "daemon says no"}, "id": call["id"]});
                    let status = if code == -32601 {
                        "404 Not Found"
                    } else {
                        "500 Internal Server Error"
                    };
                    http_response(status, "application/json", body.to_string().as_bytes())
                },
            }
        });
        let client = NativeClient(Arc::new(NativeClientImpl {
            coin_ticker: "RIN".to_owned(),
            uri: format!("http://127.0.0.1:{port}"),
            auth: "Basic cnBjdXNlcjpycGNzZWNyZXQ=".to_owned(),
            ..Default::default()
        }));
        Daemon { client, calls }
    }

    fn calls(&self) -> Vec<Call> { self.calls.lock().unwrap().clone() }

    fn methods(&self) -> Vec<String> { self.calls().into_iter().map(|(_, method, _)| method).collect() }

    fn call(&self, method: &str) -> Call {
        self.calls()
            .into_iter()
            .find(|(_, m, _)| m == method)
            .unwrap_or_else(|| panic!("the expected request was not made to the stub"))
    }
}

fn descriptor_wallet() -> NativeWallet {
    NativeWallet {
        name: Some(NAME.to_owned()),
        descriptors: true,
    }
}

fn legacy_default() -> NativeWallet { NativeWallet::default() }

/// A daemon with a loaded wallet `NAME` of the given kind, whose address `ADDRESS` is in the wallet or not.
fn daemon_with_loaded_wallet(wallet_info: Json, own_address_in_wallet: bool) -> Daemon {
    Daemon::new(move |_, method, _| match method {
        "listwallets" => Reply::Result(json!([NAME])),
        "getwalletinfo" => Reply::Result(wallet_info.clone()),
        "getaddressinfo" => Reply::Result(json!({"address": ADDRESS, "ismine": own_address_in_wallet})),
        "validateaddress" => Reply::Result(
            json!({"isvalid": true, "address": ADDRESS, "scriptPubKey": "", "isscript": false, "ismine": own_address_in_wallet, "iswatchonly": false}),
        ),
        _ => panic!("the stub received a request or an answer it has no case for"),
    })
}

fn activate(daemon: &Daemon) -> Result<(), String> { block_on(daemon.client.activate_wallet("RIN", NAME, ADDRESS)) }

// ---------------------------------------------------------------------------------------------------------------------
// BIP 380 checksum
// ---------------------------------------------------------------------------------------------------------------------

/// BIP 380, the checksum test vectors that apply to a checksum alone.
#[test]
fn the_checksum_agrees_with_every_vector_of_bip_380() {
    // Valid: the checksum is created and checked.
    assert_eq!(
        descriptor_with_checksum("raw(deadbeef)").as_deref(),
        Some("raw(deadbeef)#89f8spxm")
    );
    assert!(descriptor_checksum_is_valid("raw(deadbeef)#89f8spxm"));
    // A descriptor without a checksum has none to check.
    assert!(!descriptor_checksum_is_valid("raw(deadbeef)"));
    // Invalid: missing checksum, too long, too short, error in the payload, error in the checksum, invalid characters
    // in the payload.
    for invalid in [
        "raw(deadbeef)#",
        "raw(deadbeef)#89f8spxmx",
        "raw(deadbeef)#89f8spx",
        "raw(deedbeef)#89f8spxm",
        "raw(deedbeef)##9f8spxm",
        "raw(\u{dc})#00000000",
    ] {
        assert!(
            !descriptor_checksum_is_valid(invalid),
            "expected: !descriptor_checksum_is_valid(invalid)"
        );
    }
    // A character outside the input charset has no checksum.
    assert_eq!(descriptor_with_checksum("raw(\u{dc})"), None);
}

/// Every single wrong character of the checksum is refused, and so is every swap of two of them.
#[test]
fn a_wrong_checksum_character_is_refused() {
    let good = address_descriptor(ADDRESS).unwrap();
    assert!(descriptor_checksum_is_valid(&good));
    let (payload, checksum) = good.split_at(good.len() - 8);
    for at in 0..8 {
        let mut wrong: Vec<u8> = checksum.bytes().collect();
        wrong[at] = if wrong[at] == b'q' { b'p' } else { b'q' };
        let wrong = format!("{payload}{}", String::from_utf8(wrong).unwrap());
        assert!(
            !descriptor_checksum_is_valid(&wrong),
            "expected: !descriptor_checksum_is_valid(&wrong)"
        );
    }
}

#[test]
fn the_descriptor_of_an_address_is_addr_with_its_checksum() {
    let descriptor = address_descriptor(ADDRESS).unwrap();
    assert!(
        descriptor.starts_with(&format!("addr({ADDRESS})#")),
        "expected: descriptor.starts_with(&format!(\"addr({{ADDRESS}})#\"))"
    );
    assert_eq!(descriptor.len(), format!("addr({ADDRESS})#").len() + 8);
    assert!(descriptor_checksum_is_valid(&descriptor));
}

// ---------------------------------------------------------------------------------------------------------------------
// The name and the address of the wallet
// ---------------------------------------------------------------------------------------------------------------------

#[test]
fn the_wallet_name_is_kdf_and_the_first_8_hex_digits_of_the_rmd160() {
    let rmd160 = hex::decode("1a2b3c4d5e6f708192a3b4c5d6e7f80910111213").unwrap();
    assert_eq!(wallet_name_from_rmd160(&rmd160), "kdf-1a2b3c4d");
    assert_eq!(wallet_name_from_rmd160(&[0u8; 20]), "kdf-00000000");
}

#[test]
fn a_request_goes_to_the_wallet_address_and_the_clients_own_address_stays() {
    let daemon = daemon_with_loaded_wallet(json!({"descriptors": true}), true);
    let own = daemon.client.uri.clone();
    assert_eq!(daemon.client.request_uri(), own);
    activate(&daemon).unwrap();
    assert_eq!(daemon.client.request_uri(), format!("{own}/wallet/{NAME}"));
    // The address the texts and `node_matches` read is the client's own.
    assert_eq!(daemon.client.uri, own);
    block_on(daemon.client.get_block_count().compat()).unwrap_err();
    let (path, ..) = daemon.calls().pop().unwrap();
    assert_eq!(path, format!("/wallet/{NAME}"));
}

// ---------------------------------------------------------------------------------------------------------------------
// The kind of the wallet
// ---------------------------------------------------------------------------------------------------------------------

#[test]
fn the_kind_of_the_wallet_is_read_from_getwalletinfo() {
    for (info, descriptors) in [
        (json!({"descriptors": true}), true),
        (json!({"descriptors": false}), false),
        (json!({"walletname": NAME}), false),
    ] {
        let daemon = daemon_with_loaded_wallet(info.clone(), true);
        activate(&daemon).unwrap();
        assert_eq!(
            daemon.client.wallet(),
            NativeWallet {
                name: Some(NAME.to_owned()),
                descriptors
            },
            "expected equal: daemon.client.wallet() == NativeWallet {{ name: Some(NAME.to_owned()), descriptors }}"
        );
        // The kind is read from the wallet, once.
        let (path, ..) = daemon.call("getwalletinfo");
        assert_eq!(path, format!("/wallet/{NAME}"));
        assert_eq!(daemon.methods().iter().filter(|m| *m == "getwalletinfo").count(), 1);
    }
}

#[test]
fn an_unreadable_getwalletinfo_answer_fails_the_activation_without_quoting_it() {
    let daemon = daemon_with_loaded_wallet(json!("DAEMONTEXTMARKER"), true);
    let error = activate(&daemon).unwrap_err();
    assert_eq!(error, unreadable_wallet_info_text("RIN"));
    assert_eq!(
        error,
        "RIN: the daemon's answer to getwalletinfo cannot be read, so the kind of its wallet is unknown and the coin \
         is not activated"
    );
    assert!(
        !error.contains("DAEMONTEXTMARKER"),
        "expected: !error.contains(\"DAEMONTEXTMARKER\")"
    );
}

// ---------------------------------------------------------------------------------------------------------------------
// The order of decision 4
// ---------------------------------------------------------------------------------------------------------------------

/// A daemon with no wallet of the node: `loadwallet` says the wallet does not exist, the default wallet answers
/// `default_info` or the error code `default_error`; the wallet of the node, created, answers as a descriptor wallet.
fn daemon_without_the_wallet(default_info: Result<Json, i64>) -> Daemon {
    Daemon::new(move |path, method, _| match (method, path) {
        ("listwallets", _) => Reply::Result(json!([])),
        ("loadwallet", _) => Reply::Error(-18),
        ("getwalletinfo", "/") => match &default_info {
            Ok(info) => Reply::Result(info.clone()),
            Err(code) => Reply::Error(*code),
        },
        ("createwallet", _) => Reply::Result(json!({"name": NAME})),
        ("getwalletinfo", _) => Reply::Result(json!({"descriptors": true})),
        ("getaddressinfo", _) => Reply::Result(json!({"address": ADDRESS, "ismine": true})),
        ("validateaddress", _) => Reply::Result(
            json!({"isvalid": true, "address": ADDRESS, "scriptPubKey": "", "isscript": false, "ismine": true, "iswatchonly": false}),
        ),
        (_, _) => panic!("the stub received a request or an answer it has no case for"),
    })
}

#[test]
fn step_1_the_loaded_wallet_of_the_node_wins_over_a_legacy_default() {
    let daemon = daemon_with_loaded_wallet(json!({"descriptors": true}), true);
    activate(&daemon).unwrap();
    // The default wallet is never asked, and nothing is loaded or created.
    assert_eq!(daemon.methods(), ["listwallets", "getwalletinfo", "getaddressinfo"]);
    assert_eq!(daemon.client.wallet(), descriptor_wallet());
}

#[test]
fn step_1_a_wallet_the_daemon_has_but_has_not_loaded_is_loaded() {
    let daemon = Daemon::new(|_, method, _| match method {
        "listwallets" => Reply::Result(json!([])),
        "loadwallet" => Reply::Result(json!({"name": NAME})),
        "getwalletinfo" => Reply::Result(json!({"descriptors": true})),
        "getaddressinfo" => Reply::Result(json!({"address": ADDRESS, "ismine": true})),
        _ => panic!("the stub received a request or an answer it has no case for"),
    });
    activate(&daemon).unwrap();
    assert_eq!(daemon.methods(), [
        "listwallets",
        "loadwallet",
        "getwalletinfo",
        "getaddressinfo"
    ]);
    assert_eq!(daemon.call("loadwallet").2, json!([NAME]));
    assert_eq!(daemon.client.wallet(), descriptor_wallet());
}

#[test]
fn step_2_a_legacy_default_wallet_is_used_as_it_is_today() {
    for info in [json!({"walletname": ""}), json!({"descriptors": false})] {
        let daemon = daemon_without_the_wallet(Ok(info));
        activate(&daemon).unwrap();
        assert_eq!(daemon.client.wallet(), legacy_default());
        assert_eq!(daemon.methods(), [
            "listwallets",
            "loadwallet",
            "getwalletinfo",
            "validateaddress"
        ]);
        // Every request stays at the root address.
        assert!(daemon.calls().iter().all(|(path, ..)| path == "/"));
        assert!(!daemon.methods().contains(&"createwallet".to_owned()));
    }
}

#[test]
fn a_daemon_without_named_wallets_goes_to_step_2() {
    for failing in ["listwallets", "loadwallet"] {
        let daemon = Daemon::new(move |_, method, _| match method {
            "listwallets" if failing == "listwallets" => Reply::Error(-32601),
            "listwallets" => Reply::Result(json!([])),
            "loadwallet" => Reply::Error(-32601),
            "getwalletinfo" => Reply::Result(json!({"walletname": ""})),
            "validateaddress" => Reply::Result(
                json!({"isvalid": true, "address": ADDRESS, "scriptPubKey": "", "isscript": false, "ismine": true, "iswatchonly": false}),
            ),
            _ => panic!("the stub received a request or an answer it has no case for"),
        });
        activate(&daemon).unwrap();
        assert_eq!(
            daemon.client.wallet(),
            legacy_default(),
            "expected equal: daemon.client.wallet() == legacy_default()"
        );
    }
}

#[test]
fn step_3_no_default_wallet_or_a_descriptor_default_creates_the_wallet_of_the_node() {
    for default_info in [
        Err(-18),
        Err(-19),
        Ok(json!({"descriptors": true, "walletname": "other"})),
    ] {
        let daemon = daemon_without_the_wallet(default_info.clone());
        activate(&daemon).unwrap();
        // A watch-only descriptor wallet with no keys: disable_private_keys, blank, no passphrase, no avoid_reuse,
        // descriptors, load_on_startup.
        assert_eq!(
            daemon.call("createwallet").2,
            json!([NAME, true, true, "", false, true, true]),
            "expected equal: daemon.call(\"createwallet\").2 == json!([NAME, true, true, \"\", false, true, true])"
        );
        assert_eq!(daemon.client.wallet(), descriptor_wallet());
        // The wallet's kind is read at its own address.
        let reads: Vec<_> = daemon
            .calls()
            .into_iter()
            .filter(|(_, method, _)| method == "getwalletinfo")
            .map(|(path, ..)| path)
            .collect();
        assert_eq!(*reads.last().unwrap(), format!("/wallet/{NAME}"));
    }
}

#[test]
fn a_failed_creation_fails_the_activation() {
    let daemon = Daemon::new(|_, method, _| match method {
        "listwallets" => Reply::Result(json!([])),
        "loadwallet" => Reply::Error(-18),
        "getwalletinfo" => Reply::Error(-18),
        "createwallet" => Reply::Error(-32601),
        _ => panic!("the stub received a request or an answer it has no case for"),
    });
    let error = activate(&daemon).unwrap_err();
    assert!(
        error.starts_with("RIN: the creation of the node's wallet failed"),
        "expected: error.starts_with(\"RIN: the creation of the node's wallet failed\")"
    );
}

// ---------------------------------------------------------------------------------------------------------------------
// Decision 3 on both paths
// ---------------------------------------------------------------------------------------------------------------------

#[test]
fn an_own_address_missing_from_a_descriptor_wallet_fails_with_the_import_command_of_that_wallet() {
    let daemon = daemon_with_loaded_wallet(json!({"descriptors": true}), false);
    let error = activate(&daemon).unwrap_err();
    let descriptor = address_descriptor(ADDRESS).unwrap();
    assert_eq!(
        error,
        format!(
            "RIN: the address {ADDRESS} of this node is not in the wallet \"{NAME}\" of the coin's daemon, and the \
             node imports nothing for its own address. Import it into that wallet with the daemon's command \
             importdescriptors and the request [{{\"desc\": \"{descriptor}\", \"timestamp\": <time>}}], where <time> \
             is the Unix time from which the address was used (0 scans the whole chain), then activate the coin again."
        )
    );
    assert_text_is_clean(&error);
    // The node imported nothing and started no scan.
    assert!(daemon
        .methods()
        .iter()
        .all(|m| !m.starts_with("import") && m != "rescanblockchain"));
}

#[test]
fn an_own_address_missing_from_a_legacy_wallet_fails_with_importaddress() {
    let daemon = daemon_without_the_wallet(Ok(json!({"walletname": ""})));
    // The legacy default wallet does not hold the address.
    let daemon_missing = Daemon::new(|path, method, _| match (method, path) {
        ("listwallets", _) => Reply::Result(json!([])),
        ("loadwallet", _) => Reply::Error(-18),
        ("getwalletinfo", _) => Reply::Result(json!({"walletname": ""})),
        ("validateaddress", _) => Reply::Result(
            json!({"isvalid": true, "address": ADDRESS, "scriptPubKey": "", "isscript": false, "ismine": false, "iswatchonly": false}),
        ),
        (_, _) => panic!("the stub received a request or an answer it has no case for"),
    });
    drop(daemon);
    let error = activate(&daemon_missing).unwrap_err();
    assert_eq!(
        error,
        format!(
            "RIN: the address {ADDRESS} of this node is not in the default wallet of the coin's daemon, and the node \
             imports nothing for its own address. Import it with the daemon's command importaddress \"{ADDRESS}\" \
             \"{ADDRESS}\" true, which scans the whole chain (false scans nothing, and rescanblockchain scans from a \
             block height), then activate the coin again."
        )
    );
    assert_text_is_clean(&error);
    assert!(daemon_missing.methods().iter().all(|m| m != "importaddress"));
}

/// No server text, no URL, host or server address.
fn assert_text_is_clean(text: &str) {
    for forbidden in ["daemon says no", "http", "127.0.0.1", "localhost"] {
        assert!(!text.contains(forbidden), "expected: !text.contains(forbidden)");
    }
}

#[test]
fn the_wallet_is_named_in_one_info_line() {
    assert_eq!(
        wallet_info_line("RIN", &descriptor_wallet()),
        "RIN: native mode reads the daemon's wallet \"kdf-1a2b3c4d\" (descriptor wallet)"
    );
    assert_eq!(
        wallet_info_line("RIN", &legacy_default()),
        "RIN: native mode reads the daemon's default wallet (legacy wallet)"
    );
}

// ---------------------------------------------------------------------------------------------------------------------
// The imports and the reads on each kind of wallet
// ---------------------------------------------------------------------------------------------------------------------

fn client_on(daemon: &Daemon, wallet: NativeWallet) { *daemon.client.wallet.lock().unwrap() = wallet; }

fn accepting_daemon() -> Daemon {
    Daemon::new(|_, method, _| match method {
        "importdescriptors" => Reply::Result(json!([{"success": true}])),
        "importaddress" => Reply::Result(Json::Null),
        "listtransactions" | "listreceivedbyaddress" => Reply::Result(json!([])),
        "listsinceblock" => Reply::Result(json!({"transactions": [], "lastblock": "00".repeat(32)})),
        "getaddressinfo" => Reply::Result(json!({"address": ADDRESS, "ismine": true})),
        _ => panic!("the stub received a request or an answer it has no case for"),
    })
}

#[test]
fn an_import_on_a_legacy_wallet_is_importaddress_without_a_scan() {
    let daemon = accepting_daemon();
    block_on(daemon.client.import_address(ADDRESS, ADDRESS, false).compat()).unwrap();
    assert_eq!(daemon.calls(), vec![(
        "/".to_owned(),
        "importaddress".to_owned(),
        json!([ADDRESS, ADDRESS, false])
    )]);
}

#[test]
fn an_import_on_a_descriptor_wallet_is_one_importdescriptors_request() {
    let daemon = accepting_daemon();
    client_on(&daemon, descriptor_wallet());
    block_on(daemon.client.import_address(ADDRESS, ADDRESS, false).compat()).unwrap();
    let descriptor = address_descriptor(ADDRESS).unwrap();
    assert_eq!(daemon.calls(), vec![(
        format!("/wallet/{NAME}"),
        "importdescriptors".to_owned(),
        json!([[{"desc": descriptor, "timestamp": "now", "label": ADDRESS}]])
    )]);
}

#[test]
fn an_importdescriptors_answer_with_success_false_is_an_error() {
    for answer in [
        json!([{"success": false, "error": {"code": -4, "message": "no way"}}]),
        json!([{"success": false}]),
        json!([]),
    ] {
        let seen = answer.clone();
        let daemon = Daemon::new(move |_, _, _| Reply::Result(seen.clone()));
        client_on(&daemon, descriptor_wallet());
        let error = block_on(daemon.client.import_address(ADDRESS, ADDRESS, false).compat()).unwrap_err();
        assert!(
            matches!(error.error, JsonRpcErrorType::Response(..)),
            "expected: matches!(error.error, JsonRpcErrorType::Response(..))"
        );
    }
    let daemon =
        Daemon::new(|_, _, _| Reply::Result(json!([{"success": false, "error": {"code": -4, "message": "no way"}}])));
    client_on(&daemon, descriptor_wallet());
    let error = block_on(daemon.client.import_address(ADDRESS, ADDRESS, false).compat()).unwrap_err();
    assert!(
        error.to_string().contains("no way"),
        "expected: error.to_string().contains(\"no way\")"
    );
}

#[test]
fn the_history_reads_send_include_watchonly_only_on_a_legacy_wallet() {
    let legacy = accepting_daemon();
    block_on(legacy.client.list_transactions(10, 5).compat()).unwrap();
    block_on(legacy.client.list_received_by_address(0, true, true).compat()).unwrap();
    block_on(legacy.client.list_since_block(H256Json::default()).compat()).unwrap();
    assert_eq!(legacy.call("listtransactions").2, json!(["*", 10, 5, true]));
    assert_eq!(legacy.call("listreceivedbyaddress").2, json!([0, true, true]));
    assert_eq!(legacy.call("listsinceblock").2[2], json!(true));

    let descriptor = accepting_daemon();
    client_on(&descriptor, descriptor_wallet());
    block_on(descriptor.client.list_transactions(10, 5).compat()).unwrap();
    block_on(descriptor.client.list_received_by_address(0, true, true).compat()).unwrap();
    block_on(descriptor.client.list_since_block(H256Json::default()).compat()).unwrap();
    assert_eq!(descriptor.call("listtransactions").2, json!(["*", 10, 5]));
    assert_eq!(descriptor.call("listreceivedbyaddress").2, json!([0, true]));
    assert_eq!(descriptor.call("listsinceblock").2.as_array().unwrap().len(), 2);
    for (path, ..) in descriptor.calls() {
        assert_eq!(path, format!("/wallet/{NAME}"));
    }
}

#[test]
fn a_client_whose_coin_chose_no_wallet_keeps_the_legacy_form() {
    // The form of a shielded coin's daemon: no wallet is chosen, so every call keeps its legacy form.
    let daemon = accepting_daemon();
    assert_eq!(daemon.client.wallet(), NativeWallet::default());
    block_on(daemon.client.import_address(ADDRESS, ADDRESS, false).compat()).unwrap();
    block_on(daemon.client.list_received_by_address(0, true, true).compat()).unwrap();
    assert_eq!(daemon.methods(), ["importaddress", "listreceivedbyaddress"]);
    assert!(daemon.calls().iter().all(|(path, ..)| path == "/"));
}

#[test]
fn is_address_imported_on_a_descriptor_wallet_reads_ismine_alone() {
    // The answer of Bitcoin Core 30 has no `iswatchonly`.
    for in_wallet in [true, false] {
        let daemon = Daemon::new(move |_, method, _| match method {
            "getaddressinfo" => Reply::Result(json!({"address": ADDRESS, "ismine": in_wallet, "solvable": true})),
            _ => panic!("the stub received a request or an answer it has no case for"),
        });
        client_on(&daemon, descriptor_wallet());
        assert_eq!(block_on(daemon.client.is_address_imported(ADDRESS)).unwrap(), in_wallet);
        assert_eq!(daemon.methods(), ["getaddressinfo"]);
    }
}

#[test]
fn is_address_imported_on_a_legacy_wallet_reads_ismine_or_iswatchonly() {
    // A legacy answer with `iswatchonly`, and one of a daemon that leaves the field out.
    for (info, expected) in [
        (json!({"address": ADDRESS, "ismine": false, "iswatchonly": true}), true),
        (json!({"address": ADDRESS, "ismine": true}), true),
        (json!({"address": ADDRESS, "ismine": false}), false),
    ] {
        let daemon = Daemon::new(move |_, method, _| match method {
            "validateaddress" => {
                Reply::Result(json!({"isvalid": true, "address": ADDRESS, "scriptPubKey": "", "isscript": false}))
            },
            "getaddressinfo" => Reply::Result(info.clone()),
            _ => panic!("the stub received a request or an answer it has no case for"),
        });
        assert_eq!(block_on(daemon.client.is_address_imported(ADDRESS)).unwrap(), expected);
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Site 6: the daemon's answer for an unknown transaction
// ---------------------------------------------------------------------------------------------------------------------

fn wait_error(code: i64, id_byte: u8) -> (String, Vec<String>) {
    use crate::eth::alloy_compat::transport::test_support::{captured_log_lines, install_log_capture};
    install_log_capture();
    let daemon = Daemon::new(move |_, _, _| Reply::Error(code));
    let tx_hash = H256Json::from([id_byte; 32]);
    let marker = format!("{tx_hash:?}");
    let wait_until = now_ms() / 1000 + 1;
    let client = UtxoRpcClientEnum::Native(daemon.client.clone());
    let error = block_on(
        client
            .wait_for_confirmations(tx_hash, 0, 1, false, wait_until, 1)
            .compat(),
    )
    .unwrap_err();
    let lines = captured_log_lines()
        .into_iter()
        .filter(|line| line.contains(&marker))
        .collect();
    (error, lines)
}

/// The daemon's answer for a transaction it does not know, sent with an HTTP error status, is an answer: the timeout
/// text does not say the read failed, and no round writes an error line.
#[test]
fn an_unknown_transaction_answer_with_an_http_error_status_is_not_a_failed_read() {
    let (error, lines) = wait_error(-5, 0x5a);
    assert!(
        error.contains("Waited too long"),
        "expected: error.contains(\"Waited too long\")"
    );
    assert!(
        !error.contains(&crate::swap_evidence::read_failed_suffix(true)),
        "expected: !error.contains(&crate::swap_evidence::read_failed_suffix(true))"
    );
    assert!(
        lines.iter().all(|line| !line.contains("Error ")),
        "expected: lines.iter().all(|line| !line.contains(\"Error \"))"
    );
}

/// Any other error of the read stays a failed read.
#[test]
fn another_error_status_is_still_a_failed_read() {
    let (error, lines) = wait_error(-26, 0x5b);
    assert!(
        error.contains(&crate::swap_evidence::read_failed_suffix(true)),
        "expected: error.contains(&crate::swap_evidence::read_failed_suffix(true))"
    );
    assert!(
        lines.iter().any(|line| line.contains("Error ")),
        "expected: lines.iter().any(|line| line.contains(\"Error \"))"
    );
}

// ---------------------------------------------------------------------------------------------------------------------
// `require_local_daemon`
// ---------------------------------------------------------------------------------------------------------------------

use crate::utxo::utxo_standard::{utxo_standard_coin_with_priv_key, UtxoStandardCoin};
use crate::utxo::UtxoActivationParams;
use mm2_core::mm_ctx::MmCtxBuilder;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn port_of(daemon: &Daemon) -> u16 { daemon.client.uri.rsplit(':').next().unwrap().parse().unwrap() }

/// A daemon with the default legacy wallet that holds every address while `up` is set; it answers no request while
/// `down` is set.
fn legacy_daemon(down: Arc<AtomicBool>, address_in_wallet: Arc<AtomicBool>) -> Daemon {
    Daemon::new(move |_, method, _| {
        if down.load(Ordering::SeqCst) {
            return Reply::Hangup;
        }
        match method {
            "listwallets" => Reply::Error(-32601),
            "getwalletinfo" => Reply::Result(json!({"walletname": ""})),
            "validateaddress" => Reply::Result(
                json!({"isvalid": true, "address": ADDRESS, "scriptPubKey": "", "isscript": false, "ismine": address_in_wallet.load(Ordering::SeqCst), "iswatchonly": false}),
            ),
            "getblockcount" => Reply::Result(json!(7)),
            _ => panic!("the stub received a request or an answer it has no case for"),
        }
    })
}

fn flag(value: bool) -> Arc<AtomicBool> { Arc::new(AtomicBool::new(value)) }

/// Builds a native coin over the daemon at `port` with the request parameters `extra` added to `enable`.
fn build_native_coin(port: u16, extra: Json) -> Result<UtxoStandardCoin, String> {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let confpath = std::env::temp_dir().join(format!(
        "kdf-require-local-daemon-{}-{}.conf",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::write(
        &confpath,
        format!("rpcuser=user\nrpcpassword=password\nrpcport={port}\n"),
    )
    .unwrap();
    let conf =
        json!({"coin": "RIN", "asset": "RIN", "txfee": 1000, "decimals": 8, "confpath": confpath.to_str().unwrap()});
    let mut request = json!({"method": "enable"});
    for (key, value) in extra.as_object().into_iter().flatten() {
        request[key] = value.clone();
    }
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let result = UtxoActivationParams::from_legacy_req(&request)
        .map_err(|e| e.to_string())
        .and_then(|params| {
            block_on(utxo_standard_coin_with_priv_key(&ctx, "RIN", &conf, &params, &[1; 32])).map_err(|e| e.to_string())
        });
    std::fs::remove_file(confpath).unwrap();
    result
}

fn block_count(coin: &UtxoStandardCoin) -> Result<u64, String> {
    match &coin.as_ref().rpc_client {
        UtxoRpcClientEnum::Native(native) => block_on(native.get_block_count().compat()).map_err(|e| e.to_string()),
        _ => panic!("a native client is expected"),
    }
}

/// An absent `require_local_daemon` is `true`, in both forms of the request.
#[test]
fn an_absent_require_local_daemon_is_true() {
    let legacy = UtxoActivationParams::from_legacy_req(&json!({"method": "enable"})).unwrap();
    assert!(legacy.require_local_daemon);
    let task: UtxoActivationParams = json::from_value(json!({"mode": {"rpc": "Native"}})).unwrap();
    assert!(task.require_local_daemon);
    let off: UtxoActivationParams =
        json::from_value(json!({"mode": {"rpc": "Native"}, "require_local_daemon": false})).unwrap();
    assert!(!off.require_local_daemon);
    let off =
        UtxoActivationParams::from_legacy_req(&json!({"method": "enable", "require_local_daemon": false})).unwrap();
    assert!(!off.require_local_daemon);
}

/// A value that is not a boolean is refused with a text that names the key, in both forms of the request.
#[test]
fn a_non_boolean_require_local_daemon_is_refused_naming_the_key() {
    for value in [json!("false"), json!(0), json!(null), json!([true])] {
        let error = UtxoActivationParams::from_legacy_req(&json!({"method": "enable", "require_local_daemon": value}))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("require_local_daemon"),
            "expected: error.contains(\"require_local_daemon\")"
        );
        let error =
            json::from_value::<UtxoActivationParams>(json!({"mode": {"rpc": "Native"}, "require_local_daemon": value}))
                .unwrap_err()
                .to_string();
        assert!(
            error.contains("require_local_daemon"),
            "expected: error.contains(\"require_local_daemon\")"
        );
    }
    // Refused at activation, before any daemon is asked.
    let daemon = legacy_daemon(flag(false), flag(true));
    let error = build_native_coin(port_of(&daemon), json!({"require_local_daemon": "no"})).unwrap_err();
    assert!(
        error.contains("require_local_daemon"),
        "expected: error.contains(\"require_local_daemon\")"
    );
    assert!(daemon.calls().is_empty());
}

/// `true` (the default): activation asks the daemon, and a daemon that cannot be asked fails the activation with a
/// text that names the coin, says the daemon could not be reached, and names no address and quotes no transport text.
#[test]
fn with_the_default_activation_reaches_the_daemon_and_fails_when_it_cannot() {
    let daemon = legacy_daemon(flag(false), flag(true));
    let coin = build_native_coin(port_of(&daemon), json!({})).unwrap();
    assert_eq!(daemon.methods(), ["listwallets", "getwalletinfo", "validateaddress"]);
    assert_eq!(block_count(&coin).unwrap(), 7);

    let down = legacy_daemon(flag(true), flag(true));
    let error = build_native_coin(port_of(&down), json!({"require_local_daemon": true})).unwrap_err();
    assert!(
        error.ends_with(&daemon_not_reached_text("RIN")),
        "expected: error.ends_with(&daemon_not_reached_text(\"RIN\"))"
    );
    assert!(
        error.contains("RIN") && error.contains("could not be reached"),
        "expected: error.contains(\"RIN\") && error.contains(\"could not be reached\")"
    );
    assert!(
        !error.contains("127.0.0.1") && !error.contains("http"),
        "expected: !error.contains(\"127.0.0.1\") && !error.contains(\"http\")"
    );
}

/// `false`: activation sends the daemon no request, even when the daemon is down; the first request chooses the
/// wallet and checks the address, and the choice is not made again.
#[test]
fn with_false_activation_sends_nothing_and_the_first_request_chooses_the_wallet() {
    let daemon = legacy_daemon(flag(false), flag(true));
    let coin = build_native_coin(port_of(&daemon), json!({"require_local_daemon": false})).unwrap();
    assert!(daemon.calls().is_empty(), "expected: daemon.calls().is_empty()");
    assert_eq!(block_count(&coin).unwrap(), 7);
    assert_eq!(daemon.methods(), [
        "listwallets",
        "getwalletinfo",
        "validateaddress",
        "getblockcount"
    ]);
    assert_eq!(block_count(&coin).unwrap(), 7);
    assert_eq!(block_count(&coin).unwrap(), 7);
    assert_eq!(daemon.methods().len(), 6, "expected equal: daemon.methods().len() == 6");
}

/// `false` with the daemon down at activation and up later: the activation succeeds, the requests fail with the
/// text that names the coin while the daemon is down, and the coin works as soon as the daemon answers.
#[test]
fn with_false_a_daemon_down_at_activation_and_up_later_works_then() {
    let down = flag(true);
    let daemon = legacy_daemon(down.clone(), flag(true));
    let coin = build_native_coin(port_of(&daemon), json!({"require_local_daemon": false})).unwrap();
    for _ in 0..2 {
        let error = block_count(&coin).unwrap_err();
        assert!(
            error.contains(&daemon_not_reached_text("RIN")),
            "expected: error.contains(&daemon_not_reached_text(\"RIN\"))"
        );
        assert!(!error.contains("127.0.0.1"), "expected: !error.contains(\"127.0.0.1\")");
    }
    down.store(false, Ordering::SeqCst);
    assert_eq!(block_count(&coin).unwrap(), 7);
}

/// `false` with the own address missing at the first request, then imported: the request fails with the hint of the
/// check of the own address, and the next request after the import works.
#[test]
fn with_false_a_missing_own_address_is_retried_by_the_next_request() {
    let present = flag(false);
    let daemon = legacy_daemon(flag(false), present.clone());
    let coin = build_native_coin(port_of(&daemon), json!({"require_local_daemon": false})).unwrap();
    let error = block_count(&coin).unwrap_err();
    assert!(
        error.contains("of this node is not in the default wallet"),
        "expected: error.contains(\"of this node is not in the default wallet\")"
    );
    assert!(
        error.contains("importaddress"),
        "expected: error.contains(\"importaddress\")"
    );
    assert!(
        !daemon.methods().contains(&"getblockcount".to_owned()),
        "expected: !daemon.methods().contains(&\"getblockcount\".to_owned())"
    );
    present.store(true, Ordering::SeqCst);
    assert_eq!(block_count(&coin).unwrap(), 7);
}

/// Two first requests at once create the wallet of the node once.
#[test]
fn two_concurrent_first_requests_create_one_wallet() {
    let created = Arc::new(AtomicBool::new(false));
    let creations = Arc::new(AtomicUsize::new(0));
    let (made, count) = (created.clone(), creations.clone());
    let daemon = Daemon::new(move |path, method, _| match method {
        "listwallets" if made.load(Ordering::SeqCst) => Reply::Result(json!([NAME])),
        "listwallets" => Reply::Result(json!([])),
        "loadwallet" => Reply::Error(-18),
        "getwalletinfo" if path.starts_with("/wallet/") => Reply::Result(json!({"descriptors": true})),
        "getwalletinfo" => Reply::Error(-18),
        "createwallet" => {
            count.fetch_add(1, Ordering::SeqCst);
            made.store(true, Ordering::SeqCst);
            Reply::Result(json!({"name": NAME}))
        },
        "getaddressinfo" => Reply::Result(json!({"address": ADDRESS, "ismine": true})),
        "getblockcount" => Reply::Result(json!(7)),
        _ => panic!("the stub received a request or an answer it has no case for"),
    });
    daemon.client.defer_activation("RIN", NAME, ADDRESS);
    let (first, second) = block_on(futures::future::join(
        daemon.client.get_block_count().compat(),
        daemon.client.get_block_count().compat(),
    ));
    assert_eq!((first.unwrap(), second.unwrap()), (7, 7));
    assert_eq!(
        creations.load(Ordering::SeqCst),
        1,
        "expected equal: creations.load(Ordering::SeqCst) == 1"
    );
    assert_eq!(daemon.client.wallet(), descriptor_wallet());
    // The requests after the choice go to the wallet of the node.
    assert!(daemon
        .calls()
        .iter()
        .filter(|(_, method, _)| method == "getblockcount")
        .all(|(path, _, _)| path == &format!("/wallet/{NAME}")));
}

// ---------------------------------------------------------------------------------------------------------------------
// The kind of the wallet is read after the deferred choice
// ---------------------------------------------------------------------------------------------------------------------

/// A daemon without a default wallet that creates the wallet `NAME` (a descriptor wallet) when asked.
fn descriptor_daemon_without_wallets() -> Daemon {
    let made = Arc::new(AtomicBool::new(false));
    Daemon::new(move |path, method, _| match method {
        "listwallets" if made.load(Ordering::SeqCst) => Reply::Result(json!([NAME])),
        "listwallets" => Reply::Result(json!([])),
        "loadwallet" => Reply::Error(-18),
        "getwalletinfo" if path.starts_with("/wallet/") => Reply::Result(json!({"descriptors": true})),
        "getwalletinfo" => Reply::Error(-18),
        "createwallet" => {
            made.store(true, Ordering::SeqCst);
            Reply::Result(json!({"name": NAME}))
        },
        "getaddressinfo" => Reply::Result(json!({"address": ADDRESS, "ismine": true})),
        "listsinceblock" => Reply::Result(json!({"transactions": [], "lastblock": "00".repeat(32)})),
        "listtransactions" => Reply::Result(json!([])),
        "importdescriptors" => Reply::Result(json!([{"success": true}])),
        _ => panic!("the stub received a request or an answer it has no case for"),
    })
}

/// The first request after a deferred activation of a descriptor wallet is built in the form of that wallet: no
/// `include_watchonly` argument of `listsinceblock`.
#[test]
fn the_first_list_since_block_of_a_deferred_descriptor_wallet_has_no_include_watchonly() {
    let daemon = descriptor_daemon_without_wallets();
    daemon.client.defer_activation("RIN", NAME, ADDRESS);
    block_on(daemon.client.list_since_block(H256Json::default()).compat()).unwrap();
    let (path, _, params) = daemon.call("listsinceblock");
    assert_eq!(path, format!("/wallet/{NAME}"));
    assert_eq!(
        params.as_array().unwrap().len(),
        2,
        "expected equal: params.as_array().unwrap().len() == 2"
    );
}

/// The first import after a deferred activation of a descriptor wallet is `importdescriptors`, never `importaddress`.
#[test]
fn the_first_import_of_a_deferred_descriptor_wallet_is_importdescriptors() {
    let daemon = descriptor_daemon_without_wallets();
    daemon.client.defer_activation("RIN", NAME, ADDRESS);
    block_on(daemon.client.import_address(ADDRESS, ADDRESS, false).compat()).unwrap();
    let methods = daemon.methods();
    assert!(
        methods.contains(&"importdescriptors".to_owned()),
        "expected: methods.contains(&\"importdescriptors\".to_owned())"
    );
    assert!(
        !methods.contains(&"importaddress".to_owned()),
        "expected: !methods.contains(&\"importaddress\".to_owned())"
    );
}

/// Two requests built before the choice is made, both of the descriptor wallet's form.
#[test]
fn requests_built_while_the_choice_is_running_take_the_chosen_form() {
    let daemon = descriptor_daemon_without_wallets();
    daemon.client.defer_activation("RIN", NAME, ADDRESS);
    let (first, second) = block_on(futures::future::join(
        daemon.client.list_since_block(H256Json::default()).compat(),
        daemon.client.list_transactions(10, 0).compat(),
    ));
    first.unwrap();
    second.unwrap();
    let calls = daemon.calls();
    let params_of = |wanted: &str| -> Vec<Json> {
        calls
            .iter()
            .filter(|(_, method, _)| method == wanted)
            .map(|(_, _, params)| params.clone())
            .collect()
    };
    let since_block = params_of("listsinceblock");
    let transactions = params_of("listtransactions");
    assert_eq!(since_block.len(), 1, "expected equal: since_block.len() == 1");
    assert_eq!(transactions.len(), 1, "expected equal: transactions.len() == 1");
    // The descriptor wallet's form: no `include_watchonly` argument.
    assert_eq!(
        since_block[0].as_array().unwrap().len(),
        2,
        "expected equal: since_block[0].as_array().unwrap().len() == 2"
    );
    assert_eq!(
        transactions[0].as_array().unwrap().len(),
        3,
        "expected equal: transactions[0].as_array().unwrap().len() == 3"
    );
}

// ---------------------------------------------------------------------------------------------------------------------
// The fee method of a coin with a dynamic fee, detected by the first estimate
// ---------------------------------------------------------------------------------------------------------------------

/// A descriptor-wallet daemon with no wallet yet, for the estimates of a deferred coin. It has no `estimatesmartfee`,
/// so the detection picks `estimatefee`, which answers as `estimatefee_answer` says for its 1-based call number.
fn fee_daemon(estimatefee_answer: impl Fn(usize) -> Reply + Send + 'static) -> Daemon {
    let made = Arc::new(AtomicBool::new(false));
    let estimatefee_calls = Arc::new(AtomicUsize::new(0));
    Daemon::new(move |path, method, _| match method {
        "listwallets" if made.load(Ordering::SeqCst) => Reply::Result(json!([NAME])),
        "listwallets" => Reply::Result(json!([])),
        "loadwallet" => Reply::Error(-18),
        "getwalletinfo" if path.starts_with("/wallet/") => Reply::Result(json!({"descriptors": true})),
        "getwalletinfo" => Reply::Error(-18),
        "createwallet" => {
            made.store(true, Ordering::SeqCst);
            Reply::Result(json!({"name": NAME}))
        },
        "getaddressinfo" => Reply::Result(json!({"address": ADDRESS, "ismine": true})),
        "estimatesmartfee" => Reply::Error(-32601),
        "estimatefee" => estimatefee_answer(estimatefee_calls.fetch_add(1, Ordering::SeqCst) + 1),
        _ => panic!("the stub received a request it has no case for"),
    })
}

fn detection_attempts(daemon: &Daemon) -> usize {
    daemon
        .methods()
        .iter()
        .filter(|method| *method == "estimatesmartfee")
        .count()
}

/// Two estimates of a deferred coin with a dynamic fee detect the method once: the second uses the kept one.
#[test]
fn a_dynamic_fee_method_is_detected_once_per_client() {
    let daemon = fee_daemon(|_| Reply::Result(json!(0.0001)));
    daemon.client.defer_activation("RIN", NAME, ADDRESS);
    for _ in 0..2 {
        let fee = block_on(
            daemon
                .client
                .estimate_fee_sat(8, &EstimateFeeMethod::Detect, &None, 1)
                .compat(),
        );
        assert!(fee.is_ok(), "the estimate of the deferred coin must succeed");
    }
    assert_eq!(detection_attempts(&daemon), 1, "the method must be detected once");
}

/// A detection that fails is not kept: the next estimate detects again, and once that succeeds it is kept.
#[test]
fn a_failed_detection_of_the_fee_method_is_tried_again() {
    let daemon = fee_daemon(|call| {
        if call == 1 {
            Reply::Error(-8)
        } else {
            Reply::Result(json!(0.0001))
        }
    });
    daemon.client.defer_activation("RIN", NAME, ADDRESS);
    let estimate = || {
        block_on(
            daemon
                .client
                .estimate_fee_sat(8, &EstimateFeeMethod::Detect, &None, 1)
                .compat(),
        )
    };
    assert!(estimate().is_err(), "the first detection must fail");
    assert_eq!(detection_attempts(&daemon), 1, "the first attempt must be made");
    assert!(estimate().is_ok(), "the second estimate must detect again and succeed");
    assert_eq!(detection_attempts(&daemon), 2, "the failed detection must not be kept");
    assert!(estimate().is_ok(), "the third estimate must use the kept method");
    assert_eq!(detection_attempts(&daemon), 2, "the successful detection must be kept");
}

// ---------------------------------------------------------------------------------------------------------------------
// The check of the own address with a `validateaddress` answer that lacks fields
// ---------------------------------------------------------------------------------------------------------------------

fn legacy_daemon_validating_with(answer: Json) -> Daemon {
    Daemon::new(move |_, method, _| match method {
        "listwallets" => Reply::Error(-32601),
        "getwalletinfo" => Reply::Result(json!({"walletname": ""})),
        "validateaddress" => Reply::Result(answer.clone()),
        "getaddressinfo" => Reply::Result(json!({"address": ADDRESS, "ismine": true})),
        _ => panic!("the stub received a request or an answer it has no case for"),
    })
}

/// A daemon that finds the address invalid answers `{"isvalid": false}` alone: the activation fails with the text of
/// an address that is not valid for the daemon, not with a parse error, and the text names no daemon address.
#[test]
fn an_address_the_daemon_finds_invalid_fails_with_its_own_text() {
    let daemon = legacy_daemon_validating_with(json!({"isvalid": false}));
    let error = activate(&daemon).unwrap_err();
    assert!(
        error.contains(&address_not_valid_text()),
        "expected: error.contains(&address_not_valid_text())"
    );
    assert!(error.contains(ADDRESS), "expected: error.contains(ADDRESS)");
    assert!(
        !error.contains("127.0.0.1") && !error.contains("could not be read"),
        "expected: !error.contains(\"127.0.0.1\") && !error.contains(\"could not be read\")"
    );
    assert!(
        !error.contains(" of this node"),
        "expected: !error.contains(\" of this node\")"
    );
}

/// An answer of a valid address without `ismine` and `iswatchonly` is completed by `getaddressinfo`.
#[test]
fn a_valid_answer_without_ismine_is_completed_by_getaddressinfo() {
    let daemon = legacy_daemon_validating_with(json!({"isvalid": true}));
    activate(&daemon).unwrap();
    assert!(daemon.methods().contains(&"getaddressinfo".to_owned()));
}

/// An answer that is not an object cannot be read: the text says so and names no daemon address.
#[test]
fn an_unreadable_validateaddress_answer_fails_without_the_daemons_address() {
    let daemon = legacy_daemon_validating_with(json!("garbage"));
    let error = activate(&daemon).unwrap_err();
    assert!(
        error.contains("cannot be read"),
        "expected: error.contains(\"cannot be read\")"
    );
    assert!(
        !error.contains("127.0.0.1") && !error.contains("garbage"),
        "expected: !error.contains(\"127.0.0.1\") && !error.contains(\"garbage\")"
    );
}
