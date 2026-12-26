//! Plan `swap-minimum-for-claim-fee`, the UTXO coin side: which multiple a coin has and the limit computed from the
//! fee rate, against a scripted Electrum server and a mocked native client. No wait and no network.

use super::*;
use crate::claim_fee_limit::{ClaimFeeLimit, ClaimFeeLimitSource};
use crate::request_fee_scope::with_request_fee_scope;
use crate::utxo::rpc_clients::electrum_rpc_client::electrum_client_over_stub;
use crate::utxo::rpc_clients::electrum_stub_server::StubServer;
use crate::utxo::rpc_clients::{EstimateFeeMethod, EstimateSmartFeeRes, UtxoRpcError};
use crate::SpendSafeAmountError;

const ESTIMATE: &str = "blockchain.estimatefee";
const RELAY_FEE: &str = "blockchain.relayfee";

const DYNAMIC: TxFee = TxFee::Dynamic(EstimateFeeMethod::Standard);

/// A coin over a scripted server that answers `estimate` when it is asked for the fee rate.
fn coin_with(tx_fee: TxFee, own_multiple: Option<u64>, estimate: Json) -> (UtxoStandardCoin, StubServer) {
    let (client, server) = electrum_client_over_stub(|server| server.set_result(ESTIMATE, estimate));
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Electrum(client), None, false);
    fields.tx_fee = tx_fee;
    fields.conf.min_volume_claim_fee_multiple = own_multiple;
    (utxo_coin_from_fields(fields), server)
}

fn limit_of(coin: &UtxoStandardCoin, node_multiple: u64) -> Option<ClaimFeeLimit> {
    let limit = block_on(coin.claim_fee_limit(node_multiple)).unwrap();
    assert_eq!(
        limit.is_some(),
        coin.claim_fee_limit_applies(node_multiple),
        "the two calls say the same"
    );
    limit
}

fn limit(sat: u64, source: ClaimFeeLimitSource) -> Option<ClaimFeeLimit> {
    Some(ClaimFeeLimit {
        limit: big_decimal_from_sat_unsigned(sat, TEST_COIN_DECIMALS).into(),
        source,
    })
}

/// The coin's multiple wins over the node's, which applies only to a coin whose fee is read from the network; 0 from
/// either means no limit, and then no request is sent.
#[test]
fn the_multiple_of_the_coin_wins_and_the_nodes_is_for_a_dynamic_fee_only() {
    let fixed = || TxFee::FixedPerKb(100_000);
    let fee = 49_600;
    for (tx_fee, own, node, multiple) in [
        (DYNAMIC, None, 40, Some(40)),
        (DYNAMIC, None, 0, None),
        (DYNAMIC, Some(10), 40, Some(10)),
        (DYNAMIC, Some(10), 0, Some(10)),
        (DYNAMIC, Some(0), 40, None),
        (fixed(), None, 40, None),
        (fixed(), Some(20), 40, Some(20)),
        (fixed(), Some(0), 40, None),
        (TxFee::FixedPerStartedKb(100_000), None, 40, None),
        (
            TxFee::Zip317 {
                legacy_rate_per_kb: 1000,
            },
            None,
            40,
            None,
        ),
    ] {
        let case = format!("{tx_fee:?}, {own:?}, {node}");
        let dynamic = matches!(tx_fee, TxFee::Dynamic(_));
        let (coin, server) = coin_with(tx_fee, own, json!(0.001));
        let expected = multiple.and_then(|multiple| limit(multiple * fee, ClaimFeeLimitSource::Estimate));
        assert_eq!(limit_of(&coin, node), expected, "{case}");
        let requests = usize::from(dynamic && multiple.is_some());
        assert_eq!(server.requests(ESTIMATE), requests, "{case}");
    }
}

/// The limit is the multiple of the fee the claim pays: the rate is at least 1000 base units per kilobyte, and "no
/// estimate" gives the limit of that rate and says so. An error answer is an error.
#[test]
fn the_limit_follows_the_rate_and_no_estimate_is_told_from_an_error() {
    for (answer, sat, source) in [
        (json!(0.00053202), 26388 * 40, ClaimFeeLimitSource::Estimate),
        (json!(0.00001), 496 * 40, ClaimFeeLimitSource::Estimate),
        (json!(0.00000001), 496 * 40, ClaimFeeLimitSource::Estimate),
        (json!(-1), 496 * 40, ClaimFeeLimitSource::NoEstimate),
        (json!(0), 496 * 40, ClaimFeeLimitSource::NoEstimate),
    ] {
        let (coin, _server) = coin_with(DYNAMIC, None, answer.clone());
        assert_eq!(limit_of(&coin, 40), limit(sat, source), "{answer}");
    }

    let (coin, server) = coin_with(DYNAMIC, None, json!(0.001));
    server.set_error(ESTIMATE, "the daemon is busy");
    let err = block_on(coin.claim_fee_limit(40)).unwrap_err().into_inner();
    assert!(matches!(err, SpendSafeAmountError::EstimateUnavailable(_)));
    // A product that does not fit is an error, not a wrapped number.
    let (coin, _server) = coin_with(DYNAMIC, Some(u64::MAX), json!(0.001));
    assert!(block_on(coin.claim_fee_limit(40)).is_err());
}

/// The relay fee of a coin that forces it is a floor of the claim fee, so of the limit too; when it cannot be read, the
/// limit cannot either.
#[test]
fn a_forced_relay_fee_is_a_floor_of_the_limit() {
    let (client, server) = electrum_client_over_stub(|server| {
        server.set_result(ESTIMATE, json!(-1));
        server.set_result(RELAY_FEE, json!(0.0001));
    });
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Electrum(client), None, false);
    fields.tx_fee = DYNAMIC;
    fields.conf.force_min_relay_fee = true;
    let coin = utxo_coin_from_fields(fields);
    assert_eq!(limit_of(&coin, 40), limit(4960 * 40, ClaimFeeLimitSource::NoEstimate));
    server.set_error(RELAY_FEE, "the daemon is busy");
    assert!(block_on(coin.claim_fee_limit(40)).is_err());
}

/// Inside the fee scope of a request the limit uses the request's own rate, without a request of its own. There a rate
/// of exactly 1000 may be the default for a missing estimate.
#[test]
fn inside_a_fee_scope_the_limit_costs_no_further_request() {
    for (answer, sat, source) in [
        (json!(0.0001), 4960 * 40, ClaimFeeLimitSource::Estimate),
        (json!(-1), 496 * 40, ClaimFeeLimitSource::DefaultOrEstimate),
        (json!(0.00001), 496 * 40, ClaimFeeLimitSource::DefaultOrEstimate),
    ] {
        // A node of its own each time: a node keeps the estimates of its requests for some seconds.
        let ctx = mm2_core::mm_ctx::MmCtxBuilder::default().into_mm_arc();
        let (coin, server) = coin_with(DYNAMIC, None, answer.clone());
        let read = block_on(with_request_fee_scope(&ctx, async {
            coin.spend_safe_amount().await.unwrap();
            coin.claim_fee_limit(40).await.unwrap()
        }));
        assert_eq!(read, limit(sat, source), "{answer}");
        assert_eq!(server.requests(ESTIMATE), 1, "{answer}");
    }
}

/// A native daemon says that it has no estimate in its own form: `estimatefee` answers -1, `estimatesmartfee` gives an
/// answer without a rate.
#[test]
fn a_native_daemon_without_an_estimate_is_told_from_an_error() {
    let native_coin = |method: EstimateFeeMethod| {
        let client = native_client_for_test();
        let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Native(client), None, false);
        fields.tx_fee = TxFee::Dynamic(method);
        utxo_coin_from_fields(fields)
    };
    let standard = native_coin(EstimateFeeMethod::Standard);
    let smart = native_coin(EstimateFeeMethod::SmartFee);

    NativeClientImpl::estimate_fee.mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(-1.))));
    let no_rate: EstimateSmartFeeRes =
        serde_json::from_value(json!({"errors": ["Insufficient data or no feerate found"], "blocks": 2})).unwrap();
    NativeClientImpl::estimate_smart_fee
        .mock_safe(move |_, _, _| MockResult::Return(Box::new(futures01::future::ok(no_rate.clone()))));
    for coin in [&standard, &smart] {
        assert_eq!(limit_of(coin, 40), limit(496 * 40, ClaimFeeLimitSource::NoEstimate));
    }

    NativeClientImpl::estimate_fee.mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(0.0001))));
    let rate = EstimateSmartFeeRes {
        fee_rate: 0.0002,
        errors: Vec::new(),
        blocks: 2,
    };
    NativeClientImpl::estimate_smart_fee
        .mock_safe(move |_, _, _| MockResult::Return(Box::new(futures01::future::ok(rate.clone()))));
    assert_eq!(limit_of(&standard, 40), limit(4960 * 40, ClaimFeeLimitSource::Estimate));
    assert_eq!(limit_of(&smart, 40), limit(9920 * 40, ClaimFeeLimitSource::Estimate));

    NativeClientImpl::estimate_fee.mock_safe(|_, _| {
        MockResult::Return(Box::new(futures01::future::err(MmError::new(UtxoRpcError::Internal(
            "busy".to_owned(),
        )))))
    });
    assert!(block_on(standard.claim_fee_limit(40)).is_err());
}

/// QTUM and BCH answer through the same function as the standard coin.
#[test]
fn qtum_and_bch_have_the_limit_too() {
    let fields = |estimate: Json| {
        let (client, server) = electrum_client_over_stub(|server| server.set_result(ESTIMATE, estimate));
        let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Electrum(client), None, false);
        fields.tx_fee = DYNAMIC;
        (fields, server)
    };
    let (qtum_fields, _server) = fields(json!(0.0001));
    let qtum = crate::utxo::qtum::QtumCoin::from(UtxoArc::new(qtum_fields));
    assert!(qtum.claim_fee_limit_applies(40));
    assert!(!qtum.claim_fee_limit_applies(0));
    assert_eq!(
        block_on(qtum.claim_fee_limit(40)).unwrap(),
        limit(4960 * 40, ClaimFeeLimitSource::Estimate)
    );
    let (bch_fields, _server) = fields(json!(0.0001));
    let bch = crate::utxo::bch::bch_coin_over_fields_for_test(bch_fields);
    assert!(bch.claim_fee_limit_applies(40));
    assert!(!bch.claim_fee_limit_applies(0));
    assert_eq!(
        block_on(bch.claim_fee_limit(40)).unwrap(),
        limit(4960 * 40, ClaimFeeLimitSource::Estimate)
    );
}
