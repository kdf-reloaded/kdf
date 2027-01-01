//! The premium of a version-two taker funding at the level of the standard UTXO coin: the taker pays the fee of the
//! spend of its funding into the taker payment. The funding holds the volume, the dex fee's total spend and a premium
//! of at least the maker's minimum fee of that spend; the spend sends exactly the volume and the dex fee into the
//! taker payment and pays the rest as its fee. Over scripted daemons and Electrum servers on loopback addresses; no
//! public network.

use super::*;
use crate::answer_stub::{http_response, serve};
use crate::utxo::rpc_clients::electrum_rpc_client::electrum_client_over_stub;
use crate::utxo::rpc_clients::electrum_stub_server::StubServer;
use crate::utxo::rpc_clients::NativeClientImpl;
use crate::utxo::swap_proto_v2_scripts::{taker_funding_script, taker_payment_script};
use crate::utxo::utxo_common::{build_funding_spend_preimage_tx, gen_taker_funding_spend_preimage,
                               get_v2_funding_spend_fee, relay_fee_read_failure, sign_funding_spend_input,
                               v2_funding_spend_bytes, v2_funding_spend_min_fee, v2_funding_spend_min_fee_at,
                               validate_taker_funding, validate_taker_funding_spend_preimage, RelayFeeReadFailure,
                               V2_FUNDING_REDEEM_SCRIPT_LEN};
use crate::utxo::utxo_standard_swap_v2::UtxoTxPreimage;
use crate::utxo::utxo_swap_evidence_tests::{adopted_fields, start_servers};
use crate::{DexFee, FundingSpendMinFeeError, GenTakerFundingSpendArgs, TakerCoinSwapOpsV2, TxPreimageWithSig,
            ValidateTakerFundingArgs};
use common::jsonrpc_client::{JsonRpcError, JsonRpcErrorType, JsonRpcRemoteAddr, JsonRpcRequest, JsonRpcRequestEnum};
use keys::{KeyPair, Public};

const RELAY_FEE: &str = "blockchain.relayfee";
const FUNDING_TIME_LOCK: u64 = 1_700_003_000;
const PAYMENT_TIME_LOCK: u64 = 1_700_001_000;
const TAKER_SECRET_HASH: [u8; 32] = [0xcc; 32];
const MAKER_SECRET_HASH: [u8; 32] = [0xbb; 32];
/// The trading amount of the tests, 0.009 of the coin, in base units.
const VOLUME_SAT: u64 = 900_000;
/// The standard dex fee of the tests, 0.0001 of the coin, in base units.
const DEX_FEE_SAT: u64 = 10_000;
/// The taker payment of the tests: the volume and the dex fee.
const TAKER_PAYMENT_SAT: u64 = VOLUME_SAT + DEX_FEE_SAT;
/// The maker's minimum of the tests, the relay fee of 1000 base units per kilobyte over 496 bytes.
const MIN_FEE_SAT: u64 = 496;

fn sat(value: u64) -> BigDecimal { big_decimal_from_sat_unsigned(value, 8) }

fn dex_fee() -> DexFee { DexFee::Standard(MmNumber::from((DEX_FEE_SAT, 100_000_000u64))) }

fn volume() -> BigDecimal { sat(VOLUME_SAT) }

fn coin_with(rpc_client: UtxoRpcClientEnum, seed: &str) -> UtxoStandardCoin {
    utxo_coin_from_fields(utxo_coin_fields_for_test(rpc_client, Some(seed), false))
}

fn native_coin(seed: &str) -> UtxoStandardCoin { coin_with(UtxoRpcClientEnum::Native(native_client_for_test()), seed) }

fn key_pair_of(coin: &UtxoStandardCoin) -> &KeyPair { coin.as_ref().priv_key_policy.key_pair().unwrap() }

fn public_of(coin: &UtxoStandardCoin) -> Public { *key_pair_of(coin).public() }

/// A taker funding of `value` whose output 0 pays the funding script of `taker_pub` and `maker_pub`.
fn funding_tx(taker_pub: &Public, maker_pub: &Public, value: u64) -> UtxoTx {
    let redeem = taker_funding_script(FUNDING_TIME_LOCK as u32, &TAKER_SECRET_HASH, taker_pub, maker_pub).unwrap();
    let mut tx = UtxoTx::default();
    tx.version = 4;
    tx.outputs.push(TransactionOutput {
        value,
        script_pubkey: Builder::build_p2sh(&dhash160(&redeem).into()).to_bytes(),
    });
    tx
}

/// The maker's check of a taker funding of `value` with the minimum `min_fee_sat`.
fn maker_checks(value: u64, min_fee_sat: u64) -> bool {
    let maker = native_coin("premium maker");
    let taker_pub = public_of(&native_coin("premium taker"));
    let funding = funding_tx(&taker_pub, &public_of(&maker), value);
    let dex_fee = dex_fee();
    let args = ValidateTakerFundingArgs {
        funding_tx: &funding,
        funding_time_lock: FUNDING_TIME_LOCK,
        payment_time_lock: PAYMENT_TIME_LOCK,
        taker_secret_hash: &TAKER_SECRET_HASH,
        maker_secret_hash: &MAKER_SECRET_HASH,
        taker_pub: &taker_pub,
        dex_fee: &dex_fee,
        premium_amount: sat(0),
        trading_amount: volume(),
        funding_spend_min_fee: sat(min_fee_sat),
        swap_unique_data: b"premium",
    };
    block_on(validate_taker_funding(&maker, args)).is_ok()
}

/// Test 1: the maker refuses a funding whose premium is below its minimum, and one with no premium when its minimum
/// is zero.
#[test]
fn the_maker_refuses_a_funding_below_its_minimum() {
    assert!(
        !maker_checks(TAKER_PAYMENT_SAT + MIN_FEE_SAT - 1, MIN_FEE_SAT),
        "a premium one unit below the minimum is refused"
    );
    assert!(
        !maker_checks(TAKER_PAYMENT_SAT, 0),
        "no premium is refused when the minimum is zero"
    );
    assert!(
        !maker_checks(TAKER_PAYMENT_SAT - 1, 0),
        "a funding below the taker payment is refused"
    );
}

/// Test 2: the maker accepts a funding whose premium is exactly its minimum and one that overpays it, and a premium of
/// one unit when its minimum is zero.
#[test]
fn the_maker_accepts_the_exact_minimum_and_an_overpaid_funding() {
    assert!(
        maker_checks(TAKER_PAYMENT_SAT + MIN_FEE_SAT, MIN_FEE_SAT),
        "the exact minimum is accepted"
    );
    assert!(
        maker_checks(TAKER_PAYMENT_SAT + 10 * MIN_FEE_SAT, MIN_FEE_SAT),
        "an overpaid premium is accepted"
    );
    assert!(
        maker_checks(TAKER_PAYMENT_SAT + 1, 0),
        "a premium of one unit is accepted when the minimum is zero"
    );
}

/// The premium the maker reads from a funding for its status: the funding output less the exact taker payment, in
/// coin units, an overpaid premium in full; nothing for a funding without output 0 or one short of the taker payment.
#[test]
fn the_premium_a_funding_holds_is_its_output_less_the_taker_payment() {
    let maker = native_coin("premium maker");
    let taker_pub = public_of(&native_coin("premium taker"));
    let dex_fee = dex_fee();
    let premium_of = |funding: &UtxoTx| maker.taker_funding_premium_v2(funding, &dex_fee, &volume());
    let exact = funding_tx(&taker_pub, &public_of(&maker), TAKER_PAYMENT_SAT + MIN_FEE_SAT);
    assert!(
        premium_of(&exact) == Some(sat(MIN_FEE_SAT)),
        "the premium of a funding is its output less the taker payment"
    );
    let overpaid = funding_tx(&taker_pub, &public_of(&maker), TAKER_PAYMENT_SAT + 10 * MIN_FEE_SAT);
    assert!(
        premium_of(&overpaid) == Some(sat(10 * MIN_FEE_SAT)),
        "an overpaid premium is read in full"
    );
    let short = funding_tx(&taker_pub, &public_of(&maker), TAKER_PAYMENT_SAT - 1);
    assert!(
        premium_of(&short).is_none(),
        "a funding short of the taker payment shows no premium"
    );
    assert!(
        premium_of(&UtxoTx::default()).is_none(),
        "a funding without output 0 shows no premium"
    );
}

/// A maker coin, a taker coin and the arguments of the funding spend of a funding of `value`.
struct SpendCase {
    maker: UtxoStandardCoin,
    taker: UtxoStandardCoin,
    maker_pub: Public,
    taker_pub: Public,
    funding: UtxoTx,
    dex_fee: DexFee,
}

impl SpendCase {
    fn new(value: u64) -> SpendCase {
        let maker = native_coin("premium maker");
        let taker = native_coin("premium taker");
        let (maker_pub, taker_pub) = (public_of(&maker), public_of(&taker));
        let funding = funding_tx(&taker_pub, &maker_pub, value);
        SpendCase {
            maker,
            taker,
            maker_pub,
            taker_pub,
            funding,
            dex_fee: dex_fee(),
        }
    }

    fn args(&self) -> GenTakerFundingSpendArgs<'_, UtxoStandardCoin> {
        GenTakerFundingSpendArgs {
            funding_tx: &self.funding,
            maker_pub: &self.maker_pub,
            taker_pub: &self.taker_pub,
            funding_time_lock: FUNDING_TIME_LOCK,
            taker_secret_hash: &TAKER_SECRET_HASH,
            taker_payment_time_lock: PAYMENT_TIME_LOCK,
            maker_secret_hash: &MAKER_SECRET_HASH,
            dex_fee: &self.dex_fee,
            trading_amount: volume(),
        }
    }

    /// A preimage whose taker-payment output is `output_value`, signed by the maker.
    fn maker_signed_preimage(&self, output_value: u64) -> TxPreimageWithSig<UtxoStandardCoin> {
        let taker_payment_redeem = taker_payment_script(
            PAYMENT_TIME_LOCK as u32,
            &MAKER_SECRET_HASH,
            &self.taker_pub,
            &self.maker_pub,
        )
        .unwrap();
        let funding_redeem = taker_funding_script(
            FUNDING_TIME_LOCK as u32,
            &TAKER_SECRET_HASH,
            &self.taker_pub,
            &self.maker_pub,
        )
        .unwrap();
        let signer =
            build_funding_spend_preimage_tx(self.maker.as_ref(), &self.funding, &taker_payment_redeem, output_value)
                .unwrap();
        let signature =
            sign_funding_spend_input(&signer, &funding_redeem, key_pair_of(&self.maker), self.maker.as_ref()).unwrap();
        TxPreimageWithSig {
            preimage: UtxoTxPreimage(signer),
            signature,
        }
    }
}

/// Test 3: the maker's funding spend sends exactly the volume and the dex fee into the taker payment and pays the
/// premium as its fee, for a funding with the exact minimum and for an overpaid one; the taker accepts both.
#[test]
fn the_funding_spend_sends_the_taker_payment_exactly_and_pays_the_premium() {
    for premium in [MIN_FEE_SAT, 10 * MIN_FEE_SAT] {
        let case = SpendCase::new(TAKER_PAYMENT_SAT + premium);
        let authored = block_on(gen_taker_funding_spend_preimage(&case.maker, &case.args(), b"premium")).unwrap();
        let signer = &authored.preimage.0;
        assert!(signer.outputs.len() == 1, "the funding spend has one output");
        assert!(
            signer.outputs[0].value == TAKER_PAYMENT_SAT,
            "the taker payment is the volume and the dex fee"
        );
        let fee = case.funding.outputs[0].value - signer.outputs[0].value;
        assert!(fee == premium, "the fee of the funding spend is the premium");
        assert!(
            block_on(validate_taker_funding_spend_preimage(
                &case.taker,
                &case.args(),
                &authored
            ))
            .is_ok(),
            "the taker accepts the preimage of the exact taker payment"
        );
    }
}

/// Test 4: the taker refuses a preimage whose taker-payment output is one unit above or below the volume and the dex
/// fee, though the maker's signature over it is good.
#[test]
fn the_taker_refuses_a_preimage_one_unit_off() {
    let case = SpendCase::new(TAKER_PAYMENT_SAT + MIN_FEE_SAT);
    let exact = case.maker_signed_preimage(TAKER_PAYMENT_SAT);
    assert!(
        block_on(validate_taker_funding_spend_preimage(&case.taker, &case.args(), &exact)).is_ok(),
        "the exact preimage is accepted"
    );
    for output_value in [TAKER_PAYMENT_SAT - 1, TAKER_PAYMENT_SAT + 1] {
        let preimage = case.maker_signed_preimage(output_value);
        assert!(
            block_on(validate_taker_funding_spend_preimage(
                &case.taker,
                &case.args(),
                &preimage
            ))
            .is_err(),
            "a preimage one unit off is refused"
        );
    }
}

/// A coin whose fee is `rate` per kilobyte and that does not force the minimum relay fee, over one Electrum server
/// scripted by `script`.
fn taker_coin_at(rate: u64, script: impl FnOnce(&StubServer)) -> (UtxoStandardCoin, StubServer) {
    let (client, server) = electrum_client_over_stub(script);
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Electrum(client), None, false);
    fields.tx_fee = TxFee::FixedPerKb(rate);
    assert!(
        !fields.conf.force_min_relay_fee,
        "the coin does not force the relay fee"
    );
    (utxo_coin_from_fields(fields), server)
}

/// Test 5 (coin part): the taker's premium `S` is its own fee of the funding spend under its own fee policy, the fee
/// over 496 bytes for a coin whose fee is per size, when its node's relay fee is lower.
#[test]
fn the_taker_premium_is_its_own_fee_of_the_funding_spend() {
    let relay_fee = |server: &StubServer| server.set_result(RELAY_FEE, json!(0.00001));
    let (coin, _server) = taker_coin_at(1000, relay_fee);
    assert!(
        block_on(get_v2_funding_spend_fee(&coin)).unwrap() == 496,
        "1000 per kilobyte over 496 bytes"
    );
    let (coin, _server) = taker_coin_at(3000, relay_fee);
    assert!(
        block_on(get_v2_funding_spend_fee(&coin)).unwrap() == 1488,
        "3000 per kilobyte over 496 bytes"
    );
    assert!(
        block_on(coin.taker_funding_spend_fee_v2()).unwrap() == sat(1488),
        "the coin gives the premium in coin units"
    );
}

/// N2 (a): with a relay fee above the coin's own rate the taker's premium is its node's relay floor, the maker's
/// minimum at that relay fee, though the coin does not force the relay fee; the relay fee is read once.
#[test]
fn a_relay_fee_above_the_own_rate_gives_the_relay_floor() {
    let (coin, server) = taker_coin_at(1000, |server| server.set_result(RELAY_FEE, json!(0.00003)));
    let premium = block_on(get_v2_funding_spend_fee(&coin)).unwrap();
    assert!(premium == 1488, "3000 per kilobyte of relay fee over 496 bytes");
    assert!(
        premium == v2_funding_spend_min_fee_at(3000),
        "the premium is the maker's minimum at the relay fee"
    );
    assert!(server.requests(RELAY_FEE) == 1, "the relay fee is read once");

    let (coin, _server) = taker_coin_at(1000, |server| server.set_result(RELAY_FEE, json!(0.00002017)));
    assert!(
        block_on(get_v2_funding_spend_fee(&coin)).unwrap() == v2_funding_spend_min_fee_at(2017),
        "the floor is rounded down as the maker's minimum"
    );
}

/// N2 (b): with a relay fee below the coin's own rate the taker's premium is the coin's own fee; the relay fee is
/// still read, once.
#[test]
fn a_relay_fee_below_the_own_rate_gives_the_own_fee() {
    let (coin, server) = taker_coin_at(3000, |server| server.set_result(RELAY_FEE, json!(0.00002)));
    assert!(
        block_on(get_v2_funding_spend_fee(&coin)).unwrap() == 1488,
        "the coin's own 3000 per kilobyte over 496 bytes"
    );
    assert!(server.requests(RELAY_FEE) == 1, "the relay fee is read once");
}

/// N2 (c): a relay fee that cannot be read is an error of the premium, for the fee method and for the coin's trait
/// method alike.
#[test]
fn a_failed_relay_fee_read_is_an_error_of_the_premium() {
    let (coin, server) = taker_coin_at(3000, |server| server.set_error(RELAY_FEE, "unknown method"));
    assert!(
        block_on(get_v2_funding_spend_fee(&coin)).is_err(),
        "a failed relay-fee read is an error"
    );
    assert!(
        block_on(coin.taker_funding_spend_fee_v2()).is_err(),
        "the coin's premium is an error too"
    );
    assert!(server.requests(RELAY_FEE) == 2, "each premium reads the relay fee");
}

/// The maker's minimum is the relay fee over 496 bytes, rounded down; a relay fee of zero gives zero.
#[test]
fn the_maker_minimum_is_the_relay_fee_over_the_spend_size_rounded_down() {
    assert!(v2_funding_spend_min_fee_at(1000) == 496, "1000 per kilobyte");
    assert!(v2_funding_spend_min_fee_at(1001) == 496, "rounded down");
    assert!(
        v2_funding_spend_min_fee_at(2017) == 1000,
        "rounded down at a larger rate"
    );
    assert!(v2_funding_spend_min_fee_at(0) == 0, "a relay fee of zero");
}

/// Test 8: for a coin that follows the ZIP 317 rule the taker's premium and the maker's minimum are the same
/// conventional fee of the funding-spend shape, with no read; the shape's redeem script is the real funding script's
/// length.
#[test]
fn zip317_premium_equals_the_minimum_from_the_shape() {
    let taker = native_coin("premium taker");
    let maker = native_coin("premium maker");
    let script = taker_funding_script(
        FUNDING_TIME_LOCK as u32,
        &TAKER_SECRET_HASH,
        &public_of(&taker),
        &public_of(&maker),
    )
    .unwrap();
    assert!(
        script.len() == V2_FUNDING_REDEEM_SCRIPT_LEN,
        "the shape's redeem script is as long as the funding script"
    );

    // The native client of the coin has no daemon: a read would fail, so the figures come from the shape alone.
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Native(native_client_for_test()), None, false);
    fields.tx_fee = TxFee::Zip317 {
        legacy_rate_per_kb: 1000,
    };
    let coin = utxo_coin_from_fields(fields);
    let premium = block_on(get_v2_funding_spend_fee(&coin)).unwrap();
    let minimum = block_on(v2_funding_spend_min_fee(&coin, &[])).unwrap();
    assert!(
        premium == v2_funding_spend_bytes().fee(),
        "the premium is the shape's fee"
    );
    assert!(premium == minimum, "the premium equals the minimum");
    assert!(premium == 15_000, "three logical actions of 5000");
}

fn rpc_error(error: JsonRpcErrorType) -> JsonRpcError {
    JsonRpcError {
        client_info: "test".into(),
        request: JsonRpcRequestEnum::Single(JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: "1".into(),
            method: "getnetworkinfo".into(),
            params: vec![],
        }),
        error,
    }
}

/// The one classification of a failed relay-fee read: an answer of the node or the server (an error answer, a result
/// that does not parse, an invalid request, a daemon's HTTP error status or unreadable body) is a bad answer; every
/// other transport error is a read that was not made.
#[test]
fn a_failed_relay_fee_read_is_classified_once() {
    let addr = || JsonRpcRemoteAddr("127.0.0.1:1".to_owned());
    let bad_answers = [
        JsonRpcErrorType::Response(addr(), json!({"code": -32601, "message": "unknown method"})),
        JsonRpcErrorType::Parse(addr(), "not a number".to_owned()),
        JsonRpcErrorType::InvalidRequest("bad request".to_owned()),
        JsonRpcErrorType::Transport(
            "Rpc request getnetworkinfo failed with HTTP status code 500 Internal Server Error, response body of 2 bytes"
                .to_owned(),
        ),
        JsonRpcErrorType::Transport(
            "Rpc request getnetworkinfo got an answer of 3 bytes (HTTP status code 200 OK) that is not UTF-8 text"
                .to_owned(),
        ),
        JsonRpcErrorType::Transport(
            "Rpc request getnetworkinfo got an answer of 3 bytes that is not a JSON-RPC response: Syntax error"
                .to_owned(),
        ),
    ];
    for error in bad_answers {
        assert!(
            relay_fee_read_failure(&rpc_error(error)) == RelayFeeReadFailure::BadAnswer,
            "an answer is a bad answer"
        );
    }
    let not_ready = [
        "All electrums are currently disconnected",
        "error trying to connect: tcp connect error: Connection refused",
        "operation timed out",
    ];
    for text in not_ready {
        assert!(
            relay_fee_read_failure(&rpc_error(JsonRpcErrorType::Transport(text.to_owned())))
                == RelayFeeReadFailure::NotReady,
            "a read that was not made is not ready"
        );
    }
}

/// A coin over a native daemon at `port` whose fee is per size.
fn native_coin_at(port: u16) -> UtxoStandardCoin {
    let client = NativeClient(Arc::new(NativeClientImpl {
        coin_ticker: "RIC".to_owned(),
        uri: format!("http://127.0.0.1:{port}"),
        ..Default::default()
    }));
    coin_with(UtxoRpcClientEnum::Native(client), "premium maker")
}

fn network_info(relay_fee: &str) -> Vec<u8> {
    let body = format!(
        r#"{{"result":{{"connections":8,"localaddresses":[],"localservices":"0000000000000409","networks":[],"protocolversion":70016,"relayfee":{relay_fee},"subversion":"/Satoshi:25.0.0/","timeoffset":0,"version":250000,"warnings":""}},"error":null,"id":"0"}}"#
    );
    http_response("200 OK", "application/json", body.as_bytes())
}

/// A native daemon that answers its relay fee gives the minimum.
#[test]
fn a_daemon_that_answers_gives_the_minimum() {
    let port = serve(|_| network_info("0.00001"));
    let minimum = block_on(v2_funding_spend_min_fee(&native_coin_at(port), &[]));
    assert!(minimum == Ok(MIN_FEE_SAT), "1000 per kilobyte over 496 bytes");
}

/// Test 9 and addendum 2: a native daemon's error answer or unreadable answer refuses at once; a daemon that cannot be
/// reached is not ready.
#[test]
fn a_daemon_error_refuses_at_once_and_a_daemon_out_of_reach_is_not_ready() {
    let error_body = br#"{"result":null,"error":{"code":-32601,"message":"Method not found"},"id":"0"}"#;
    let answers: [Vec<u8>; 3] = [
        http_response("500 Internal Server Error", "application/json", error_body),
        http_response("200 OK", "application/json", error_body),
        http_response("200 OK", "application/json", b"not json"),
    ];
    for answer in answers {
        let port = serve(move |_| answer.clone());
        let read = block_on(v2_funding_spend_min_fee(&native_coin_at(port), &[]));
        assert!(
            matches!(read, Err(FundingSpendMinFeeError::Refused(_))),
            "a daemon's answer that gives no minimum refuses at once"
        );
    }

    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let read = block_on(v2_funding_spend_min_fee(&native_coin_at(port), &[]));
    assert!(
        matches!(read, Err(FundingSpendMinFeeError::NotReady(_))),
        "a daemon that cannot be reached is not ready"
    );
}

/// The Electrum coin over the stubs `servers`, whose fee is per size.
fn electrum_coin(servers: &[&StubServer]) -> UtxoStandardCoin {
    let mut fields = adopted_fields(servers, None);
    fields.tx_fee = TxFee::FixedPerKb(1000);
    utxo_coin_from_fields(fields)
}

/// The server the coin asks first for its relay fee: each server answers, and the one that was asked is found.
fn first_asked<'a>(coin: &UtxoStandardCoin, servers: &[&'a StubServer]) -> (&'a StubServer, &'a StubServer) {
    for server in servers {
        server.set_result(RELAY_FEE, json!(0.00001));
    }
    let read = block_on(v2_funding_spend_min_fee(coin, &[]));
    assert!(read == Ok(MIN_FEE_SAT), "a server that answers gives the minimum");
    let asked: Vec<usize> = servers.iter().map(|server| server.requests(RELAY_FEE)).collect();
    assert!(asked.iter().sum::<usize>() == 1, "one server is asked");
    if asked[0] == 1 {
        (servers[0], servers[1])
    } else {
        (servers[1], servers[0])
    }
}

/// Addendum 2: an Electrum server's error answer or unreadable answer names that server, and the next read asks
/// another server, which gives the minimum.
#[test]
fn a_bad_first_electrum_server_gives_way_to_a_second_that_answers() {
    for bad in [None, Some(json!("not a fee"))] {
        let servers = block_on(start_servers(2));
        let refs: Vec<&StubServer> = servers.iter().collect();
        let coin = electrum_coin(&refs);
        let (first, second) = first_asked(&coin, &refs);
        match &bad {
            None => first.set_error(RELAY_FEE, "unknown method"),
            Some(result) => first.set_result(RELAY_FEE, result.clone()),
        }
        let read = block_on(v2_funding_spend_min_fee(&coin, &[]));
        let Err(FundingSpendMinFeeError::BadAnswer { server, .. }) = read else {
            panic!("the first server's bad answer names it");
        };
        assert!(server == first.addr(), "the bad answer names the first server");
        let read = block_on(v2_funding_spend_min_fee(&coin, &[server]));
        assert!(read == Ok(MIN_FEE_SAT), "the second server gives the minimum");
        assert!(second.requests(RELAY_FEE) == 1, "the second server is asked");
    }
}

/// Addendum 2: when every Electrum server gives a bad answer the read refuses.
#[test]
fn every_electrum_server_bad_refuses() {
    let servers = block_on(start_servers(2));
    let refs: Vec<&StubServer> = servers.iter().collect();
    let coin = electrum_coin(&refs);
    for server in &refs {
        server.set_error(RELAY_FEE, "unknown method");
    }
    let Err(FundingSpendMinFeeError::BadAnswer { server, .. }) = block_on(v2_funding_spend_min_fee(&coin, &[])) else {
        panic!("the first bad answer names its server while another can be asked");
    };
    let read = block_on(v2_funding_spend_min_fee(&coin, &[server]));
    assert!(
        matches!(read, Err(FundingSpendMinFeeError::Refused(_))),
        "the last server's bad answer refuses"
    );
}

/// Addendum 2: a coin with a single Electrum server whose answer is bad refuses at once.
#[test]
fn a_single_bad_electrum_server_refuses_at_once() {
    let (client, server) = electrum_client_over_stub(|server| server.set_error(RELAY_FEE, "unknown method"));
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Electrum(client), None, false);
    fields.tx_fee = TxFee::FixedPerKb(1000);
    let coin = utxo_coin_from_fields(fields);
    let read = block_on(v2_funding_spend_min_fee(&coin, &[]));
    assert!(
        matches!(read, Err(FundingSpendMinFeeError::Refused(_))),
        "the only server's bad answer refuses at once"
    );
    assert!(server.requests(RELAY_FEE) == 1, "the server is asked once");
}

/// A single Electrum server that answers gives the minimum, in coin units through the coin's trait method.
#[test]
fn an_electrum_server_that_answers_gives_the_minimum() {
    let (client, _server) = electrum_client_over_stub(|server| server.set_result(RELAY_FEE, json!(0.00001)));
    let mut fields = utxo_coin_fields_for_test(UtxoRpcClientEnum::Electrum(client), None, false);
    fields.tx_fee = TxFee::FixedPerKb(1000);
    let coin = utxo_coin_from_fields(fields);
    let read = block_on(coin.funding_spend_min_fee_v2(&[]));
    assert!(read == Ok(sat(MIN_FEE_SAT)), "the minimum in coin units");
}
