//! Tests of the reading of the HTLC query's answer and of the result code of the fee transaction (CRD ch.18, status
//! notes of 2027-01-01 after D18.11.11 and after D18.11.12; T18.11.12 under option (b) and T18.11.15).
//!
//! The coin talks to the scripted node of the swap-flow tests. No chain is used.

use super::*;

/// The text of the answer's `log` that the scripted node sends; it names an address and must never be quoted.
const NODE_LOG: &str = "failed to decode the query at 10.20.30.40:26657";

/// An `abci_query` answer with the given result code and codespace and no value.
fn failure_answer(code: u32, codespace: &str) -> Json {
    json!({ "response": { "code": code, "codespace": codespace, "log": NODE_LOG } })
}

/// A node whose HTLC module answers every query with `answer`; the transaction search finds nothing.
fn script_module_answer(fx: &Fixture, chain: Chain, answer: Json) {
    fx.node.answer(move |method, params| match method {
        "abci_query" if params["path"] == chain.query_path() => Some(answer.clone()),
        "tx_search" => Some(search_reply(&[])),
        _ => None,
    });
}

/// The error text of a failure of the node's side, as the readers answer it for `chain`.
fn expected_failure_text(chain: Chain, code: u32, codespace: &str) -> String {
    format!(
        "The node of {} answered the HTLC query with the error code {} of the codespace '{}'",
        chain.ticker(),
        code,
        codespace
    )
}

/// Nothing in the error names the node or quotes its log.
fn assert_no_node_detail(fx: &Fixture, text: &str) {
    assert!(!text.contains("127.0.0.1"), "{text}");
    assert!(!text.contains(&fx.node.url()), "{text}");
    assert!(!text.contains("10.20.30.40"), "{text}");
    assert!(!text.contains("failed to decode"), "{text}");
}

// ---------------------------------------------------------------------------
// T18.11.12 (ii) and (iii), the own-payment check
// ---------------------------------------------------------------------------

#[test]
fn tm_result_code_22_of_the_sdk_without_a_value_is_not_sent() {
    // Status note after D18.11.11, item 1: the SDK's key-not-found answer is "no record".
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        script_module_answer(&fx, chain, failure_answer(22, "sdk"));
        assert_eq!(sent_check(&fx, &pubkey(&PEER_KEY), "1.5"), Ok(None));
        // The module was asked, and nothing was searched: there is no HTLC to look for.
        assert_eq!(fx.node.requests("abci_query").len(), 1);
        assert!(fx.node.requests("tx_search").is_empty());
    }
}

#[test]
fn tm_result_code_0_without_a_value_is_not_sent() {
    // Status note after D18.11.11, item 1: code 0 without value bytes reads as no record.
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        script_module_answer(&fx, chain, json!({ "response": { "code": 0 } }));
        assert_eq!(sent_check(&fx, &pubkey(&PEER_KEY), "1.5"), Ok(None));
    }
}

#[test]
fn tm_result_code_18_is_an_error_after_every_try_and_never_not_sent() {
    // Status note after D18.11.11, items 1 and 2: another non-zero code is a failure on the node's side.
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        script_module_answer(&fx, chain, failure_answer(18, "sdk"));
        for _ in 0..3 {
            let err = sent_check(&fx, &pubkey(&PEER_KEY), "1.5").expect_err("a failure is not 'not sent'");
            assert!(err.contains(&expected_failure_text(chain, 18, "sdk")), "{err}");
            assert_no_node_detail(&fx, &err);
        }
        assert_eq!(fx.node.requests("abci_query").len(), 3);
    }
}

#[test]
fn tm_result_code_22_of_another_codespace_is_a_failure_and_not_a_missing_record() {
    // Only the SDK's own code 22 means "not found".
    let chain = Chain::Iris;
    let fx = fixture(chain);
    script_module_answer(&fx, chain, failure_answer(22, "htlc"));
    let err = sent_check(&fx, &pubkey(&PEER_KEY), "1.5").expect_err("a failure");
    assert!(err.contains(&expected_failure_text(chain, 22, "htlc")), "{err}");
}

#[test]
fn tm_result_code_of_a_record_with_a_value_is_read_as_before() {
    // Code 0 with a value is the record (T18.11.12 row of the unchanged path).
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let (ours, id) = own_payment(&fx, chain);
        script_module(&fx, chain, vec![(id, STATE_OPEN, hex::encode(secret_hash()))], vec![(
            ours.clone(),
            0,
        )]);
        assert_eq!(sent_check(&fx, &pubkey(&PEER_KEY), "1.5"), Ok(Some(raw_tx_enum(&ours))));
    }
}

// ---------------------------------------------------------------------------
// The spend search
// ---------------------------------------------------------------------------

#[test]
fn tm_result_code_22_of_the_sdk_is_no_spend_yet() {
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let (payment, _) = own_payment(&fx, chain);
        script_module_answer(&fx, chain, failure_answer(22, "sdk"));
        assert_eq!(search_my(&fx, &payment), Ok(None));
        assert_eq!(search_other(&fx, &payment), Ok(None));
    }
}

#[test]
fn tm_result_code_18_in_the_spend_search_is_an_error_and_not_no_spend_yet() {
    // Status note after D18.11.11, item 3: before the note this read as "no spend yet".
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let (payment, _) = own_payment(&fx, chain);
        script_module_answer(&fx, chain, failure_answer(18, "sdk"));
        for result in [search_my(&fx, &payment), search_other(&fx, &payment)] {
            let err = result.expect_err("a failure of the node is an error");
            assert!(err.contains(&expected_failure_text(chain, 18, "sdk")), "{err}");
            assert_no_node_detail(&fx, &err);
        }
        // No claim was searched for.
        assert!(fx.node.requests("tx_search").is_empty());
    }
}

// ---------------------------------------------------------------------------
// The payment validation
// ---------------------------------------------------------------------------

/// A node that holds `tx` as its copy (the result code 0) and answers the HTLC query with `htlc_answer`.
fn script_payment_node_with_answer(fx: &Fixture, chain: Chain, tx: Vec<u8>, htlc_answer: Json) {
    let node_copy = GetTxResponse {
        tx: Some(Tx::decode(tx.as_slice()).expect("a transaction")),
        ..Default::default()
    }
    .encode_to_vec();
    fx.node.answer(move |method, params| match method {
        "abci_query" if params["path"] == "/cosmos.tx.v1beta1.Service/GetTx" => Some(abci_value(&node_copy)),
        "abci_query" if params["path"] == chain.query_path() => Some(htlc_answer.clone()),
        _ => None,
    });
}

fn validate_maker_against(fx: &Fixture, tx: Vec<u8>) -> Result<(), String> {
    let input = payment_input(tx, pubkey(&OWN_KEY), pubkey(&PEER_KEY), "1.5");
    common::block_on(
        fx.coin
            .validate_maker_payment_with_block_lock(input, base_lock())
            .compat(),
    )
}

#[test]
fn tm_result_code_22_of_the_sdk_fails_the_payment_validation_as_no_record() {
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let tx = good_payment(&fx, chain);
        script_payment_node_with_answer(&fx, chain, tx.clone(), failure_answer(22, "sdk"));
        let err = validate_maker_against(&fx, tx).expect_err("no record fails the validation");
        assert!(err.contains("The module holds no HTLC"), "{err}");
    }
}

#[test]
fn tm_result_code_18_fails_the_payment_validation_as_a_failure_of_the_node() {
    // Status note after D18.11.11, item 3: the try fails with an error; it is not the plain "no HTLC" failure.
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let tx = good_payment(&fx, chain);
        script_payment_node_with_answer(&fx, chain, tx.clone(), failure_answer(18, "sdk"));
        let err = validate_maker_against(&fx, tx).expect_err("a failure of the node fails the try");
        assert!(err.contains(&expected_failure_text(chain, 18, "sdk")), "{err}");
        assert!(!err.contains("The module holds no HTLC"), "{err}");
        assert_no_node_detail(&fx, &err);
    }
}

// ---------------------------------------------------------------------------
// T18.11.15: the result code of the fee transaction
// ---------------------------------------------------------------------------

/// The fee transaction of the burn or the standard form, built for `chain`.
fn fee_transaction(fx: &Fixture, chain: Chain, burn: bool) -> Vec<u8> {
    let any = if burn {
        multi_send_any(valid_burn_inputs(chain), valid_burn_outputs(chain))
    } else {
        standard_fee_any(chain)
    };
    signed_tx_with(&fx.coin, chain, vec![any], &uuid_memo())
}

#[test]
fn tm_result_code_of_the_fee_transaction_must_be_zero_in_both_forms() {
    for chain in Chain::BOTH {
        for burn in [false, true] {
            let dex_fee = if burn { burn_dex_fee() } else { standard_dex_fee() };
            let fx = fixture(chain);
            let tx = fee_transaction(&fx, chain, burn);

            // Result code 0: the fee is accepted.
            script_node_copy_with_result(&fx, Some(tx.clone()), Some(0));
            assert_eq!(
                validate_fee_tx(&fx.coin, &tx, &dex_fee),
                Ok(()),
                "{} burn {burn}",
                chain.ticker()
            );

            // Any other code: the same copy, refused with the hash and the code.
            for code in [5u32, 11, 19] {
                script_node_copy_with_result(&fx, Some(tx.clone()), Some(code));
                let err = validate_fee_tx(&fx.coin, &tx, &dex_fee).expect_err("a failed fee transaction is refused");
                assert!(err.contains(&sha256_upper(&[tx.as_slice()])), "{err}");
                assert!(err.contains(&format!("result code {code}")), "{err}");
            }
        }
    }
}

#[test]
fn tm_result_code_missing_in_the_nodes_answer_refuses_the_fee_transaction() {
    // An answer that carries no result cannot show that the fee transaction executed.
    let chain = Chain::Iris;
    let fx = fixture(chain);
    let tx = fee_transaction(&fx, chain, false);
    script_node_copy_with_result(&fx, Some(tx.clone()), None);
    let err = validate_fee_tx(&fx.coin, &tx, &standard_dex_fee()).expect_err("no result code");
    assert!(err.contains("carries no result code"), "{err}");
}

#[test]
fn tm_result_code_missing_refuses_the_fee_transaction_in_both_forms_on_both_chains() {
    for chain in Chain::BOTH {
        for burn in [false, true] {
            let dex_fee = if burn { burn_dex_fee() } else { standard_dex_fee() };
            let fx = fixture(chain);
            let tx = fee_transaction(&fx, chain, burn);
            script_node_copy_with_result(&fx, Some(tx.clone()), None);
            let err = validate_fee_tx(&fx.coin, &tx, &dex_fee).expect_err("no result code");
            assert!(err.contains("carries no result code"), "{err}");
            assert!(err.contains(&sha256_upper(&[tx.as_slice()])), "{err}");
        }
    }
}

#[test]
fn tm_result_code_missing_reads_differently_from_a_nonzero_code() {
    let chain = Chain::Iris;
    let fx = fixture(chain);
    let tx = fee_transaction(&fx, chain, false);
    script_node_copy_with_result(&fx, Some(tx.clone()), None);
    let missing = validate_fee_tx(&fx.coin, &tx, &standard_dex_fee()).expect_err("no result code");
    script_node_copy_with_result(&fx, Some(tx.clone()), Some(5));
    let failed = validate_fee_tx(&fx.coin, &tx, &standard_dex_fee()).expect_err("failed fee");
    assert_ne!(missing, failed);
    assert!(missing.contains("carries no result code"), "{missing}");
    assert!(!missing.contains("failed on the chain"), "{missing}");
    assert!(failed.contains("failed on the chain"), "{failed}");
    assert!(!failed.contains("carries no result code"), "{failed}");
}

#[test]
fn tm_result_code_missing_writes_one_warn_line_without_node_details() {
    use crate::eth::alloy_compat::transport::test_support::{captured_log_lines_of_this_thread, install_log_capture};
    let capturing = install_log_capture();
    const PHRASE: &str = "Tendermint fee tx refused, node answer has no result code";
    for chain in Chain::BOTH {
        let fx = fixture(chain);
        let tx = fee_transaction(&fx, chain, false);
        script_node_copy_with_result(&fx, Some(tx.clone()), None);
        let hash = sha256_upper(&[tx.as_slice()]);
        let before = captured_log_lines_of_this_thread()
            .into_iter()
            .filter(|l| l.contains(PHRASE))
            .count();
        validate_fee_tx(&fx.coin, &tx, &standard_dex_fee()).expect_err("no result code");
        let lines: Vec<String> = captured_log_lines_of_this_thread()
            .into_iter()
            .filter(|l| l.contains(PHRASE))
            .collect();
        if !capturing {
            continue;
        }
        assert_eq!(lines.len(), before + 1, "one line per failed validation");
        let line = &lines[lines.len() - 1];
        assert!(line.contains(chain.ticker()), "{line}");
        assert!(line.contains(&hash), "{line}");
        assert!(!line.contains("127.0.0.1"), "{line}");
        assert!(!line.contains("http"), "{line}");
        assert!(!line.contains(&fx.node.url()), "{line}");
    }
}

#[test]
fn tm_result_code_request_tx_returns_the_transaction_when_the_answer_has_no_result() {
    let chain = Chain::Iris;
    let fx = fixture(chain);
    let tx = fee_transaction(&fx, chain, false);
    script_node_copy_with_result(&fx, Some(tx.clone()), None);
    let hash = sha256_upper(&[tx.as_slice()]);
    let node_tx = common::block_on(fx.coin.request_tx(hash.clone())).expect("the transaction");
    assert_eq!(node_tx.encode_to_vec(), tx);
    let (_, code) = common::block_on(fx.coin.request_tx_with_code(hash)).expect("the transaction");
    assert_eq!(code, None);
}

// ---------------------------------------------------------------------------
// Status note of 2027-01-02 after D18.11.13, item 1: a hash given in another letter case
// ---------------------------------------------------------------------------

#[test]
fn tm_result_code_a_transaction_hash_in_lower_case_asks_the_node_for_the_upper_case_hash() {
    // The hash of a transaction is asked for as the chain prints it (upper-case hex), whatever the letter case of the
    // hash that was given.
    let chain = Chain::Iris;
    let fx = fixture(chain);
    let tx = fee_transaction(&fx, chain, false);
    script_node_copy(&fx, Some(tx.clone()));
    let upper = sha256_upper(&[tx.as_slice()]);
    for given in [upper.to_lowercase(), upper.clone()] {
        let req = crate::RawTransactionRequest {
            coin: chain.ticker().to_owned(),
            tx_hash: given,
        };
        let res = common::block_on(fx.coin.get_raw_transaction(req).compat()).expect("the raw transaction");
        assert_eq!(res.tx_hex.0, tx);
    }
    for query in fx.node.requests("abci_query") {
        let data = hex::decode(query["data"].as_str().expect("query data")).expect("hex data");
        let request = GetTxRequest::decode(data.as_slice()).expect("a GetTx request");
        assert_eq!(request.hash, upper);
    }
}
