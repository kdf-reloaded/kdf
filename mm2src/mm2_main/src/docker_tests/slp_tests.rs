use crate::docker_tests::docker_tests_common::*;
use crate::docker_tests::regtest_bchd::pb::{GetSlpTrustedValidationRequest, GetSlpTrustedValidationResponse, Query};
use crate::docker_tests::regtest_bchd::RegtestBchd;
use common::mm_number::BigDecimal;
use mm2_net::grpc_web::post_grpc_web;
use mm2_test_helpers::for_tests::{enable_bch_with_tokens, enable_slp, UtxoRpcMode};
use primitives::hash::H256;
use serde_json::{self as json};
use std::time::Duration;

#[test]
fn trade_test_with_maker_slp() { trade_slp(("ADEXSLP", "FORSLP")); }

#[test]
fn trade_test_with_taker_slp() { trade_slp(("FORSLP", "ADEXSLP")); }

/// Runs a swap of the SLP token with both sides validating over one bchd node, and checks that they did.
fn trade_slp(pair: (&str, &str)) {
    let bchd = RegtestBchd::start();
    trade_base_rel_with_bchd(pair, &[bchd.url()]);
    log!({
        "bchd calls: readiness {}, validated outputs {}, of them swap payments {}, valid transactions {}",
        bchd.readiness_checks(),
        bchd.validated_outputs(),
        bchd.validated_payments(),
        bchd.valid_transactions()
    });
    assert!(bchd.validated_payments() >= 1, "the other side did not validate the SLP payment");
    assert!(
        bchd.valid_transactions() >= 2,
        "the SLP payment and its spend are checked before they are broadcast"
    );
}

/// The bchd node of the swap tests confirms an output of the token and refuses what is none.
#[test]
fn test_regtest_bchd_refuses_outputs_without_tokens() {
    let bchd = RegtestBchd::start();
    let validate = |hash: H256, vout: u32| {
        let request = GetSlpTrustedValidationRequest {
            queries: vec![Query {
                prev_out_hash: hash.as_slice().to_vec(),
                prev_out_vout: vout,
            }],
        };
        let url = format!("{}/pb.bchrpc/GetSlpTrustedValidation", bchd.url());
        block_on(post_grpc_web::<_, GetSlpTrustedValidationResponse>(&url, &request))
    };

    let token_id = *SLP_TOKEN_ID.lock().unwrap();
    let genesis = token_id.reversed();
    let minted = validate(genesis, 1).unwrap();
    assert_eq!(minted.results.len(), 1);
    assert_eq!(minted.results[0].token_id, token_id.as_slice());
    assert_eq!(minted.results[0].v1_token_amount, Some(1000000_00000000));

    // The SLP message itself, an output with coins only, an output the transaction does not have.
    for vout in [0, 2, 1000] {
        validate(genesis, vout).unwrap_err();
    }
    // A transaction the node does not know.
    validate(H256::from([1; 32]), 1).unwrap_err();
    assert_eq!(bchd.validated_outputs(), 1);
    assert_eq!(bchd.validated_payments(), 0);
}

#[test]
fn test_bch_and_slp_balance() {
    // MM2 should mark the SLP-related and other UTXOs as unspendable BCH balance
    let mm = slp_supplied_node();

    let enable_bch = block_on(enable_native_bch(&mm, "FORSLP", &[]));
    let enable_bch: EnableElectrumResponse = json::from_value(enable_bch).unwrap();

    let expected_spendable = BigDecimal::from(1000);
    assert_eq!(expected_spendable, enable_bch.balance);

    let expected_unspendable: BigDecimal = "0.00001".parse().unwrap();
    assert_eq!(expected_unspendable, enable_bch.unspendable_balance);

    let bch_balance = get_balance(&mm, "FORSLP");

    assert_eq!(expected_spendable, bch_balance.balance);
    assert_eq!(expected_unspendable, bch_balance.unspendable_balance);

    let enable_slp = block_on(enable_native(&mm, "ADEXSLP", &[]));
    let enable_slp: EnableElectrumResponse = json::from_value(enable_slp).unwrap();

    let expected_spendable = BigDecimal::from(1000);
    assert_eq!(expected_spendable, enable_slp.balance);

    let expected_unspendable: BigDecimal = 0.into();
    assert_eq!(expected_unspendable, enable_slp.unspendable_balance);

    let slp_balance = get_balance(&mm, "ADEXSLP");

    assert_eq!(expected_spendable, slp_balance.balance);
    assert_eq!(expected_unspendable, slp_balance.unspendable_balance);
}

#[test]
fn test_bch_and_slp_balance_enable_slp_v2() {
    // MM2 should mark the SLP-related and other UTXOs as unspendable BCH balance
    let mm = slp_supplied_node();

    let enable_bch = block_on(enable_native_bch(&mm, "FORSLP", &[]));
    let enable_bch: EnableElectrumResponse = json::from_value(enable_bch).unwrap();

    let expected_spendable = BigDecimal::from(1000);
    assert_eq!(expected_spendable, enable_bch.balance);

    let expected_unspendable: BigDecimal = "0.00001".parse().unwrap();
    assert_eq!(expected_unspendable, enable_bch.unspendable_balance);

    let bch_balance = get_balance(&mm, "FORSLP");

    assert_eq!(expected_spendable, bch_balance.balance);
    assert_eq!(expected_unspendable, bch_balance.unspendable_balance);

    let enable_slp = block_on(enable_slp(&mm, "ADEXSLP"));
    let enable_slp: RpcV2Response<EnableSlpResponse> = json::from_value(enable_slp).unwrap();
    assert_eq!(1, enable_slp.result.balances.len());

    let (_, balance) = enable_slp.result.balances.into_iter().next().unwrap();

    let expected_spendable = BigDecimal::from(1000);
    assert_eq!(expected_spendable, balance.spendable);

    let expected_unspendable: BigDecimal = 0.into();
    assert_eq!(expected_unspendable, balance.unspendable);

    let slp_balance = get_balance(&mm, "ADEXSLP");

    assert_eq!(expected_spendable, slp_balance.balance);
    assert_eq!(expected_unspendable, slp_balance.unspendable_balance);
}

#[test]
fn test_bch_and_slp_balance_enable_bch_with_tokens_v2() {
    let mm = slp_supplied_node();

    let tx_history = false;
    let enable_bch_with_tokens = block_on(enable_bch_with_tokens(
        &mm,
        "FORSLP",
        &["ADEXSLP"],
        UtxoRpcMode::Native,
        tx_history,
    ));
    let enable_bch_with_tokens: RpcV2Response<EnableBchWithTokensResponse> =
        json::from_value(enable_bch_with_tokens).unwrap();

    let expected_bch_spendable = BigDecimal::from(1000);
    let expected_bch_unspendable: BigDecimal = "0.00001".parse().unwrap();

    let (_, bch_balance) = enable_bch_with_tokens
        .result
        .bch_addresses_infos
        .into_iter()
        .next()
        .unwrap();

    assert_eq!(expected_bch_spendable, bch_balance.balances.spendable);
    assert_eq!(expected_bch_unspendable, bch_balance.balances.unspendable);

    let (_, slp_balances) = enable_bch_with_tokens
        .result
        .slp_addresses_infos
        .into_iter()
        .next()
        .unwrap();

    let expected_slp_spendable = BigDecimal::from(1000);
    let expected_slp_unspendable: BigDecimal = 0.into();

    let actual_slp = slp_balances.balances.get("ADEXSLP").unwrap();
    assert_eq!(expected_slp_spendable, actual_slp.spendable);
    assert_eq!(expected_slp_unspendable, actual_slp.unspendable);
}

#[test]
fn test_withdraw_bch_max_must_not_spend_slp() {
    let mm = slp_supplied_node();

    block_on(enable_native_bch(&mm, "FORSLP", &[]));
    block_on(enable_native(&mm, "ADEXSLP", &[]));

    withdraw_max_and_send_v1(&mm, "FORSLP", &utxo_burn_address().to_string());
    thread::sleep(Duration::from_secs(1));

    let bch_balance = get_balance(&mm, "FORSLP");
    let expected_spendable = BigDecimal::from(0);
    let expected_unspendable: BigDecimal = "0.00001".parse().unwrap();

    assert_eq!(expected_spendable, bch_balance.balance);
    assert_eq!(expected_unspendable, bch_balance.unspendable_balance);

    let slp_balance = get_balance(&mm, "ADEXSLP");
    let expected_spendable = BigDecimal::from(1000);

    assert_eq!(expected_spendable, slp_balance.balance);
}
