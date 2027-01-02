//! The decisions of the UTXO claim fee raise without a backend (plan `legacy-claim-finality-and-fee-raise`, part 4).

use super::*;
use serde_json::json;

fn outpoint(n: u8) -> OutPoint {
    OutPoint {
        hash: H256::from([n; 32]),
        index: 0,
    }
}

/// The maintainer's decision of 2026-12-31: every coin's claims are replaceable but those of KMD and of a coin of the
/// BCH protocol type; QTUM and a UTXO coin named like a BCH one are replaceable, and the former key changes nothing.
#[test]
fn every_coin_but_kmd_and_bch_protocol_coins_takes_a_replaceable_claim() {
    let utxo = json!({ "protocol": { "type": "UTXO" } });
    let bch = json!({ "protocol": { "type": "BCH", "protocol_data": { "slp_prefix": "slptest" } } });
    assert!(!claim_replaceable_for("KMD", &utxo));
    assert!(!claim_replaceable_for("tBCH", &bch));
    assert!(!claim_replaceable_for("BCH", &bch));
    assert!(claim_replaceable_for("RIN", &utxo));
    assert!(claim_replaceable_for("RIN", &json!({})));
    assert!(claim_replaceable_for(
        "QTUM",
        &json!({ "protocol": { "type": "QTUM" } })
    ));
    assert!(claim_replaceable_for("BCH", &utxo));
    for value in [json!(false), json!(true), json!("x"), json!(null)] {
        let with_key = |entry: &Json| {
            let mut entry = entry.clone();
            entry[CLAIM_REPLACEABLE_KEY] = value.clone();
            entry
        };
        assert!(claim_replaceable_for("RIN", &with_key(&utxo)), "{value}");
        assert!(!claim_replaceable_for("KMD", &with_key(&utxo)), "{value}");
        assert!(!claim_replaceable_for("tBCH", &with_key(&bch)), "{value}");
    }
}

/// The former key, with any value, gives one debug line that names the key and the ticker; without it there is none.
#[test]
fn the_former_key_with_any_value_gives_a_line_that_names_it_and_the_ticker() {
    assert_eq!(ignored_claim_replaceable_key("RIN", &json!({})), None);
    assert_eq!(ignored_claim_replaceable_key("RIN", &json!("not an object")), None);
    for value in [json!(false), json!(true), json!("x"), json!(null), json!({})] {
        let line = ignored_claim_replaceable_key("RIN", &json!({ "claim_replaceable": value })).unwrap();
        assert!(line.starts_with("RIN: "), "{line}");
        assert!(line.contains("'claim_replaceable' is ignored"), "{line}");
    }
}

/// The step is 10 %, rounded up.
#[test]
fn the_step_is_ten_percent_rounded_up() {
    assert_eq!(raised_by_step(1_000), 1_100);
    assert_eq!(raised_by_step(1_001), 1_102);
    assert_eq!(raised_by_step(1), 2);
    assert_eq!(raised_by_step(0), 0);
}

/// Brief test 2: the fee is the largest of the step, the pending fee plus the incremental relay fee of the size (BIP
/// 125 rule 4), and the current fee.
#[test]
fn the_fee_is_the_largest_of_the_step_rule_four_and_the_current_fee() {
    // The step wins: 10 % of 10,000 is 1,000, more than 300 bytes at one per byte.
    assert_eq!(replacement_fee(10_000, 300, 1_000, 5_000), 11_000);
    // Rule 4 wins: 10 % of 1,000 is 100, less than 300 bytes at one per byte.
    assert_eq!(replacement_fee(1_000, 300, 1_000, 500), 1_300);
    // Rule 4 at a relay rate of 2.5 per byte, rounded up: 301 bytes cost 753.
    assert_eq!(replacement_fee(1_000, 301, 2_500, 0), 1_753);
    // The current fee wins.
    assert_eq!(replacement_fee(1_000, 300, 1_000, 9_000), 9_000);
}

/// Brief test 3: the fee is at most a tenth of the claimed value, and the output is at least the dust.
#[test]
fn the_cap_is_a_tenth_of_the_claimed_value_and_the_dust() {
    assert_eq!(fee_cap(100_000, 1_000), 10_000);
    assert_eq!(fee_cap(100_009, 1_000), 10_000);
    // The dust leaves less than the tenth, or nothing.
    assert_eq!(fee_cap(10_000, 9_001), 999);
    assert_eq!(fee_cap(10_000, 9_000), 1_000);
    assert_eq!(fee_cap(10_000, 10_001), 0);
}

/// Fix F1c: a fee above the cap becomes exactly the cap when the cap is enough for the nodes, and nothing otherwise.
#[test]
fn a_fee_above_the_cap_becomes_the_cap_where_that_is_enough() {
    let held = |base, named| FeeNeeds {
        base,
        incremental: 300,
        named,
        variant_is_held: true,
    };
    let not_held = |base, named| FeeNeeds {
        variant_is_held: false,
        ..held(base, named)
    };
    // Within the cap the wanted fee is paid.
    assert_eq!(fee_within_cap(1_000, 1_000, held(900, 0)), Some(1_000));
    // Above it: the base plus the incremental relay fee fits, or does not.
    assert_eq!(fee_within_cap(1_001, 1_000, held(700, 0)), Some(1_000));
    assert_eq!(fee_within_cap(1_001, 1_000, held(701, 0)), None);
    // A minimum a node named fits, or does not.
    assert_eq!(fee_within_cap(2_000, 1_000, held(500, 1_000)), Some(1_000));
    assert_eq!(fee_within_cap(2_000, 1_000, held(500, 1_001)), None);
    // Without a variant to displace the cap has to be above the base only.
    assert_eq!(fee_within_cap(2_000, 1_000, not_held(999, 0)), Some(1_000));
    assert_eq!(fee_within_cap(2_000, 1_000, not_held(1_000, 0)), None);
    assert_eq!(fee_within_cap(2_000, 1_000, not_held(500, 1_001)), None);
}

/// Brief test 4: the answers of a broadcast, by their text.
#[test]
fn the_answers_of_a_broadcast_are_told_apart() {
    assert_eq!(answer_kind(None, false), AnswerKind::Sent);
    assert_eq!(answer_kind(Some("258: txn-already-known"), false), AnswerKind::Sent);
    assert_eq!(answer_kind(Some("txn-already-in-mempool"), false), AnswerKind::Sent);
    for fee in [
        "66: insufficient fee, rejecting replacement 0a0b; new feerate 0.0001 <= old feerate 0.0001",
        "66: min relay fee not met, 200 < 300",
        "66: mempool min fee not met, 226 < 704",
    ] {
        assert_eq!(answer_kind(Some(fee), false), AnswerKind::RefusedForFee, "{fee}");
    }
    assert_eq!(
        answer_kind(Some("64: non-BIP125-replaceable"), false),
        AnswerKind::NotReplaceable
    );
    for missing in [
        "bad-txns-inputs-missingorspent",
        "Missing inputs",
        "the output is already spent",
    ] {
        assert_eq!(
            answer_kind(Some(missing), false),
            AnswerKind::InputMissingOrSpent,
            "{missing}"
        );
    }
    assert_eq!(answer_kind(Some("the connection was closed"), false), AnswerKind::Other);
    assert_eq!(
        answer_kind(Some("66: insufficient fee"), false),
        AnswerKind::RefusedForFee
    );
}

/// CRD ch.51 T92 (§51.6M, status note of 2026-12-30, item 2; mutation s7): a refusal for the signatures alone is its
/// own answer, with its group. It takes the place of the other answer only: in a text that also holds a refusal for
/// the fee, a pending claim that cannot be replaced or an input that is missing or spent, that answer wins, and a node
/// that holds the replacement already still means it was sent. A script error that is not one of a signature check
/// stays an other answer.
#[test]
fn t92_a_refusal_for_the_signatures_is_told_apart_only_alone() {
    const SIG_TYPE: &str = "16: old-style-sig-fork-id";
    const SIGNATURE: &str = "16: mandatory-script-verify-flag-failed (Signature must use SIGHASH_FORKID)";
    assert_eq!(
        answer_kind(Some(SIG_TYPE), false),
        AnswerKind::RefusedForSignatures(SignatureRefusal::SignatureType)
    );
    assert_eq!(
        answer_kind(Some(SIGNATURE), false),
        AnswerKind::RefusedForSignatures(SignatureRefusal::Signature)
    );
    for (other, kind) in [
        ("66: min relay fee not met, 200 < 300", AnswerKind::RefusedForFee),
        (
            "66: insufficient fee, rejecting replacement 0a0b; new feerate 0.0001 <= old feerate 0.0001",
            AnswerKind::RefusedForFee,
        ),
        ("64: non-BIP125-replaceable", AnswerKind::NotReplaceable),
        ("bad-txns-inputs-missingorspent", AnswerKind::InputMissingOrSpent),
        ("258: txn-already-known", AnswerKind::Sent),
    ] {
        for refusal in [SIG_TYPE, SIGNATURE] {
            assert_eq!(
                answer_kind(Some(&format!("{other}; {refusal}")), false),
                kind,
                "the other answer does not win after the refusal for the signatures"
            );
            assert_eq!(
                answer_kind(Some(&format!("{refusal}; {other}")), false),
                kind,
                "the other answer does not win before the refusal for the signatures"
            );
        }
    }
    assert_eq!(
        answer_kind(
            Some("16: mandatory-script-verify-flag-failed (Script failed an OP_EQUALVERIFY operation)"),
            false
        ),
        AnswerKind::Other
    );
}

/// A node that takes no replacements answers the conflict with the variant it holds as `txn-mempool-conflict`: with a
/// held variant of the claim that is a node that takes no replacement; without one it stays an input missing or spent.
#[test]
fn a_mempool_conflict_with_a_held_variant_is_a_node_that_takes_no_replacement() {
    for text in [
        "txn-mempool-conflict",
        "26: txn-mempool-conflict",
        "Rpc request sendrawtransaction failed with HTTP status code 500 Internal Server Error, response body of 76 \
         bytes, daemon error code -26, daemon error message: txn-mempool-conflict",
    ] {
        assert_eq!(answer_kind(Some(text), true), AnswerKind::TakesNoReplacement, "{text}");
        assert_eq!(
            answer_kind(Some(text), false),
            AnswerKind::InputMissingOrSpent,
            "{text}"
        );
    }
}

/// A conflict in a text that also says an input is missing or spent stays an input missing or spent, even with a held
/// variant.
#[test]
fn a_mempool_conflict_beside_a_missing_input_stays_an_input_missing_or_spent() {
    for text in [
        "txn-mempool-conflict; bad-txns-inputs-missingorspent",
        "Missing inputs; txn-mempool-conflict",
        "txn-mempool-conflict: the output is already spent",
    ] {
        for held in [true, false] {
            assert_eq!(
                answer_kind(Some(text), held),
                AnswerKind::InputMissingOrSpent,
                "{text}, held {held}"
            );
        }
    }
}

/// The refusals of a replacement by a node that takes replacements keep their kinds, with a held variant or without:
/// one for the fee stays a refusal for the fee, and one for too many replacements, which names no fee, stays an input
/// missing or spent.
#[test]
fn the_refusals_of_a_replacement_keep_their_kinds() {
    const FOR_FEE: &str = "66: insufficient fee, rejecting replacement 0a0b; new feerate 0.0001 <= old feerate 0.0001";
    const TOO_MANY: &str = "rejecting replacement 0a0b; too many potential replacements (101 > 100)";
    for held in [true, false] {
        assert_eq!(
            answer_kind(Some(FOR_FEE), held),
            AnswerKind::RefusedForFee,
            "held {held}"
        );
        assert_eq!(
            answer_kind(Some(TOO_MANY), held),
            AnswerKind::InputMissingOrSpent,
            "held {held}"
        );
        assert_eq!(
            answer_kind(Some(&format!("txn-mempool-conflict; {FOR_FEE}")), held),
            AnswerKind::RefusedForFee,
            "held {held}"
        );
        assert_eq!(
            answer_kind(Some("txn-mempool-conflict (code 18): non-BIP125-replaceable"), held),
            AnswerKind::NotReplaceable,
            "held {held}"
        );
    }
}

/// Without a backend: a variant the backend holds whose output is not listed is told apart, also an older one; the
/// output of a variant the backend does not hold says nothing; a list that could not be read is no answer, unless
/// nothing is held.
#[test]
fn the_output_of_every_held_variant_is_looked_at() {
    use VariantRead::*;
    let listed = |outputs: &[OutPoint]| outputs.iter().copied().collect::<HashSet<_>>();

    // The backend holds the older variant, whose output it does not list.
    let reads = [(outpoint(1), Held), (outpoint(2), Held)];
    assert_eq!(
        check_outputs(&reads, Some(&listed(&[outpoint(2)]))),
        OutputCheck::NotListed
    );
    // The newest one, the same.
    assert_eq!(
        check_outputs(&reads, Some(&listed(&[outpoint(1)]))),
        OutputCheck::NotListed
    );
    // Both listed: nothing spent.
    assert_eq!(
        check_outputs(&reads, Some(&listed(&[outpoint(1), outpoint(2)]))),
        OutputCheck::Unspent
    );
    // Only an older variant held and listed; the newest one is not held and not listed.
    let reads = [(outpoint(1), Held), (outpoint(2), NotHeld)];
    assert_eq!(
        check_outputs(&reads, Some(&listed(&[outpoint(1)]))),
        OutputCheck::Unspent
    );
    // None held: nothing to look at, the list is not needed.
    let reads = [(outpoint(1), NotHeld), (outpoint(2), NotHeld)];
    assert_eq!(check_outputs(&reads, None), OutputCheck::Unspent);
    // A held variant and no list: no answer.
    let reads = [(outpoint(1), Held)];
    assert_eq!(check_outputs(&reads, None), OutputCheck::Unreadable);
}

/// The minimum a refusal names is read as a rate of the refused size, rounded up; a refusal that names none, and a text
/// that is no refusal for the node's minimum, give none.
#[test]
fn the_minimum_a_refusal_names_is_a_rate() {
    assert_eq!(named_minimum_rate("min relay fee not met, 300 < 900", 300), Some(3_000));
    assert_eq!(
        named_minimum_rate("host: mempool min fee not met, 300 < 901", 300),
        Some(3_004)
    );
    assert_eq!(named_minimum_rate("mempool min fee not met", 300), None);
    assert_eq!(
        named_minimum_rate("insufficient fee, rejecting replacement; 300 < 900", 300),
        None
    );
    assert_eq!(named_minimum_rate("Missing inputs", 300), None);
    // A minimum that does not fit is above every cap.
    let largest = format!("min relay fee not met, 300 < {}", u64::MAX);
    assert_eq!(named_minimum_rate(&largest, 300), Some(u64::MAX));
}

/// The failed read of a variant by its id, with the error `error`.
fn read_error(error: common::jsonrpc_client::JsonRpcErrorType) -> MmError<UtxoRpcError> {
    use common::jsonrpc_client::{JsonRpcError, JsonRpcRequest, JsonRpcRequestEnum};
    MmError::new(UtxoRpcError::from(JsonRpcError {
        client_info: "coin: RIC".to_owned(),
        request: JsonRpcRequestEnum::Single(JsonRpcRequest {
            jsonrpc: "1.0".to_owned(),
            id: "0".to_owned(),
            method: "getrawtransaction".to_owned(),
            params: vec![],
        }),
        error,
    }))
}

/// A variant is not held when the daemon answers the code -5, as a JSON-RPC error answer or named in the text of an
/// HTTP error status (the transport form of a native daemon's answer), or when an Electrum server answers its phrase.
/// A transport error without a daemon code, or with another code, and a JSON-RPC error answer with another code, say
/// nothing of the variant.
#[test]
fn only_the_code_minus_5_or_the_electrum_phrase_says_a_variant_is_not_held() {
    use common::jsonrpc_client::{JsonRpcErrorType, JsonRpcRemoteAddr};
    let failed_status = |code: i64| {
        JsonRpcErrorType::Transport(format!(
            "Rpc request getrawtransaction failed with HTTP status code 500 Internal Server Error, response body of 120 \
             bytes, daemon error code {code}, daemon error message: No such mempool or blockchain transaction"
        ))
    };
    let answer = |answer: Json| JsonRpcErrorType::Response(JsonRpcRemoteAddr("127.0.0.1:1".to_owned()), answer);

    assert!(answer_says_unknown(&read_error(failed_status(-5))));
    assert!(!answer_says_unknown(&read_error(failed_status(-32601))));
    // The code -50 begins with -5 and is another code.
    assert!(!answer_says_unknown(&read_error(failed_status(-50))));
    assert!(!answer_says_unknown(&read_error(JsonRpcErrorType::Transport(
        "Connection refused (os error 111)".to_owned()
    ))));

    assert!(answer_says_unknown(&read_error(answer(
        json!({"code": -5, "message": "No such mempool transaction"})
    )),));
    assert!(answer_says_unknown(&read_error(answer(
        json!({"code": 2, "message": "No such mempool or blockchain transaction"})
    )),));
    assert!(!answer_says_unknown(&read_error(answer(
        json!({"code": -32601, "message": "Method not found"})
    )),));
}
