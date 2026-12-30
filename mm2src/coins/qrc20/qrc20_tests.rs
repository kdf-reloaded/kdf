use super::*;
use crate::utxo::rpc_clients::electrum_stub_server::{StubBehavior, StubServer};
use crate::utxo::rpc_clients::{UnspentConfirmation, UnspentInfo};
use crate::utxo::utxo_tests::tqtum_test_servers;
use crate::CanRefundHtlc;
use crate::TxFeeDetails;
use bigdecimal::Zero;
use chain::OutPoint;
use common::block_on;
use itertools::Itertools;
use mm2_core::mm_ctx::MmCtxBuilder;
use mocktopus::mocking::{MockResult, Mockable};
use rpc::v1::types::ToTxHash;
use std::convert::TryFrom;
use std::mem::discriminant;

/// Test-only DEX-fee destination pubkey, resolved through `mm2_net_config`
/// for the community netid. Replaces direct use of
/// `common::DEX_FEE_ADDR_RAW_PUBKEY` so test fixtures go through the same
/// per-netid registry as production code (LP-3F.A1).
fn test_dex_fee_addr_raw_pubkey() -> &'static [u8] {
    mm2_net_config::net_config_or_panic(8762).dex_fee_addr_raw_pubkey()
}

/// The coin's fixed fee rate: 1000 satoshi per kilobyte. The fee of a built transaction is this rate in proportion
/// to the transaction's size, truncated (CRD ch.38 R38.6.6b), so the amounts below are exact byte counts.
const EXPECTED_TX_FEE: i64 = 1000;
const CONTRACT_CALL_GAS_FEE: i64 = (QRC20_GAS_LIMIT_DEFAULT * QRC20_GAS_PRICE_DEFAULT) as i64;
const SWAP_PAYMENT_GAS_FEE: i64 = (QRC20_PAYMENT_GAS_LIMIT * QRC20_GAS_PRICE_DEFAULT) as i64;

pub fn qrc20_coin_for_test(priv_key: &[u8], fallback_swap: Option<&str>) -> (MmArc, Qrc20Coin) {
    qrc20_coin_for_test_with_decimals(priv_key, fallback_swap, 8)
}

fn qrc20_coin_for_test_with_decimals(priv_key: &[u8], fallback_swap: Option<&str>, decimals: u8) -> (MmArc, Qrc20Coin) {
    qrc20_coin_for_test_on_servers(priv_key, fallback_swap, decimals, tqtum_test_servers())
}

/// Waits until the token is admitted for swaps: its trusted server must have served the contract-event history, which
/// the probe after the activation asks for (CRD ch.51 R100 item 4).
fn wait_for_swap_admission(coin: &Qrc20Coin) {
    let started = std::time::Instant::now();
    while coin.swap_evidence_refusal().is_some() {
        assert!(
            started.elapsed().as_secs() < 30,
            "the token was not admitted for swaps within 30 seconds"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The token of the tests over the given Electrum `servers` (an entry list of an activation request).
fn qrc20_coin_for_test_on_servers(
    priv_key: &[u8],
    fallback_swap: Option<&str>,
    decimals: u8,
    servers: serde_json::Value,
) -> (MmArc, Qrc20Coin) {
    let conf = json!({
        "coin":"QRC20",
        "decimals": decimals,
        "required_confirmations":0,
        "pubtype":120,
        "p2shtype":110,
        "wiftype":128,
        "segwit":true,
        "mm2":1,
        "mature_confirmations":2000,
        "dust":72800,
    });
    // A token over a single server trusts that server for its swap reads (CRD ch.51 R100 item 2); without the
    // field its reads would be undetermined.
    let swap_evidence_node = match servers.as_array().map(Vec::as_slice) {
        Some([server]) => server["url"].clone(),
        _ => Json::Null,
    };
    let req = json!({
        "method": "electrum",
        "servers": servers,
        "swap_contract_address": "0xba8b71f3544b93e2f681f996da519a98ace0107a",
        "fallback_swap_contract": fallback_swap,
        "swap_evidence_node": swap_evidence_node,
    });
    let contract_address = H160::from_slice(&hex::decode("d362e096e873eb7907e205fadc6175c6fec7bc44").unwrap());
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let params = Qrc20ActivationParams::from_legacy_req(&req).unwrap();

    let coin = block_on(qrc20_coin_from_conf_and_params(
        &ctx,
        "QRC20",
        "QTUM",
        &conf,
        &params,
        priv_key,
        contract_address,
    ))
    .unwrap();
    (ctx, coin)
}

fn check_tx_fee(coin: &Qrc20Coin, expected_tx_fee: ActualTxFee) {
    let actual_tx_fee = block_on(coin.get_tx_fee()).unwrap();
    assert_eq!(actual_tx_fee, expected_tx_fee);
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_withdraw_impl_fee_details() {
    Qrc20Coin::get_unspent_ordered_list.mock_safe(|coin, _| {
        let cache = block_on(coin.as_ref().recently_spent_outpoints.lock());
        let unspents = vec![UnspentInfo {
            outpoint: OutPoint {
                hash: 1.into(),
                index: 0,
            },
            value: 1000000000,
            height: Default::default(),
            confirmation: UnspentConfirmation::NotKnown,
        }];
        MockResult::Return(Box::pin(futures::future::ok((unspents, cache))))
    });

    // priv_key of qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG
    let priv_key = [
        3, 98, 177, 3, 108, 39, 234, 144, 131, 178, 103, 103, 127, 80, 230, 166, 53, 68, 147, 215, 42, 216, 144, 72,
        172, 110, 180, 13, 123, 179, 10, 49,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);

    let withdraw_req = WithdrawRequest {
        memo: None,
        expiration_seconds: None,
        fee_method: None,
        gasless: None,
        amount: 10.into(),
        from: None,
        to: "qHmJ3KA6ZAjR9wGjpFASn4gtUSeFAqdZgs".into(),
        coin: "QRC20".into(),
        max: false,
        fee: Some(WithdrawFee::Qrc20Gas {
            gas_limit: 2_500_000,
            gas_price: 40,
        }),
    };
    let tx_details = coin.withdraw(withdraw_req).wait().unwrap();

    let expected: Qrc20FeeDetails = json::from_value(json!({
        "coin": "QTUM",
        // 299 satoshi, where decimals = 8:
        // 1000 satoshi per kilobyte in proportion to the size of the built transaction,
        // which is 299 bytes (CRD ch.38 R38.6.6b)
        "miner_fee": "0.00000299",
        "gas_limit": 2_500_000,
        "gas_price": 40,
        // (gas_limit * gas_price) from satoshi in Qtum
        "total_gas_fee": "1",
    }))
    .unwrap();
    assert_eq!(tx_details.fee_details, Some(TxFeeDetails::Qrc20(expected)));
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_validate_maker_payment() {
    // this priv_key corresponds to "taker_passphrase" passphrase
    let priv_key = [
        24, 181, 194, 193, 18, 152, 142, 168, 71, 73, 70, 244, 9, 101, 92, 168, 243, 61, 132, 48, 25, 39, 103, 92, 29,
        17, 11, 29, 113, 235, 48, 70,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);
    wait_for_swap_admission(&coin);

    assert_eq!(
        *coin.utxo.derivation_method.unwrap_iguana(),
        "qUX9FGHubczidVjWPCUWuwCUJWpkAtGCgf".into()
    );

    // tx_hash: 016a59dd2b181b3906b0f0333d5c7561dacb332dc99ac39679a591e523f2c49a
    let payment_tx = hex::decode("010000000194448324c14fc6b78c7a52c59debe3240fc392019dbd6f1457422e3308ce1e75010000006b483045022100800a4956a30a36708536d98e8ea55a3d0983b963af6c924f60241616e2ff056d0220239e622f8ec8f1a0f5ef0fc93ff094a8e6b5aab964a62bed680b17bf6a848aac012103693bff1b39e8b5a306810023c29b95397eb395530b106b1820ea235fd81d9ce9ffffffff020000000000000000e35403a0860101284cc49b415b2a0c692f2ec8ebab181a79e31b7baab30fef0902e57f901c47a342643eeafa6b510000000000000000000000000000000000000000000000000000000001312d00000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc44000000000000000000000000783cf0be521101942da509846ea476e683aad8320101010101010101010101010101010101010101000000000000000000000000000000000000000000000000000000000000000000000000000000005f72ec7514ba8b71f3544b93e2f681f996da519a98ace0107ac201319302000000001976a9149e032d4b0090a11dc40fe6c47601499a35d55fbb88ac40ed725f").unwrap();
    let taker_pub = coin.my_public_key().unwrap().to_vec();
    // pubkey of "cMhHM3PMpMrChygR4bLF7QsTdenhWpFrrmf2UezBG3eeFsz41rtL" passphrase
    let correct_maker_pub = hex::decode("03693bff1b39e8b5a306810023c29b95397eb395530b106b1820ea235fd81d9ce9").unwrap();
    let correct_amount = BigDecimal::from_str("0.2").unwrap();

    let mut input = ValidatePaymentInput {
        payment_tx,
        time_lock: 1601367157,
        taker_pub,
        maker_pub: correct_maker_pub.clone(),
        secret_hash: vec![1; 20],
        amount: correct_amount.clone(),
        swap_contract_address: coin.swap_contract_address(),
        try_spv_proof_until: now_ms() / 1000 + 30,
        confirmations: 1,
    };

    coin.validate_maker_payment(input.clone()).wait().unwrap();

    input.maker_pub = hex::decode("022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1a").unwrap();
    let error = coin.validate_maker_payment(input.clone()).wait().unwrap_err();
    log!("error: "[error]);
    assert!(
        error.contains("Payment tx was sent from wrong address, expected 0x783cf0be521101942da509846ea476e683aad832")
    );
    input.maker_pub = correct_maker_pub;

    input.amount = BigDecimal::from_str("0.3").unwrap();
    let error = coin.validate_maker_payment(input.clone()).wait().unwrap_err();
    log!("error: "[error]);
    assert!(error.contains("Unexpected 'erc20Payment' contract call bytes"));
    input.amount = correct_amount;

    input.secret_hash = vec![2; 20];
    let error = coin.validate_maker_payment(input.clone()).wait().unwrap_err();
    log!("error: "[error]);
    assert!(error.contains("Payment state is not PAYMENT_STATE_SENT, got 0"));
    input.secret_hash = vec![1; 20];

    input.time_lock = 123;
    let error = coin.validate_maker_payment(input).wait().unwrap_err();
    log!("error: "[error]);
    assert!(error.contains("Payment state is not PAYMENT_STATE_SENT, got 0"));
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_wait_for_confirmations_excepted() {
    // this priv_key corresponds to "taker_passphrase" passphrase
    let priv_key = [
        24, 181, 194, 193, 18, 152, 142, 168, 71, 73, 70, 244, 9, 101, 92, 168, 243, 61, 132, 48, 25, 39, 103, 92, 29,
        17, 11, 29, 113, 235, 48, 70,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);
    wait_for_swap_admission(&coin);

    assert_eq!(
        *coin.utxo.derivation_method.unwrap_iguana(),
        "qUX9FGHubczidVjWPCUWuwCUJWpkAtGCgf".into()
    );

    // tx_hash: 35e03bc529528a853ee75dde28f27eec8ed7b152b6af7ab6dfa5d55ea46f25ac
    // `approve` contract call excepted only, and `erc20Payment` completed
    let payment_tx = hex::decode("0100000003b1fcca3d7c15bb7f694b4e58b939b8835bce4d535e8441d41855d9910a33372f020000006b48304502210091342b2251d13ae0796f6ebf563bb861883d652cbee9f5606dd5bb875af84039022077a21545ff6ec69c9c4eca35e1f127a450abc4f4e60dd032724d70910d6b2835012102cd7745ea1c03c9a1ebbcdb7ab9ee19d4e4d306f44665295d996db7c38527da6bffffffff874c96188a610850d4cd2c29a7fd20e5b9eb7f6748970792a74ad189405b7d9b020000006a473044022055dc1bf716880764e9bcbe8dd3aea05f634541648ec4f5d224eba93fedc54f8002205e38b6136adc46ef8ca65c0b0e9390837e539cbb19df451e33a90e534c12da4c012102cd7745ea1c03c9a1ebbcdb7ab9ee19d4e4d306f44665295d996db7c38527da6bffffffffd52e234ead3b8a2a4718cb6fee039fa96862063fccf95149fb11f27a52bcc352010000006a4730440220527ce41324e53c99b827d3f34e7078d991abf339f24108b7e677fff1b6cf0ffa0220690fe96d4fb8f1673458bc08615b5119f354f6cd589754855fe1dba5f82653aa012102cd7745ea1c03c9a1ebbcdb7ab9ee19d4e4d306f44665295d996db7c38527da6bffffffff030000000000000000625403a08601012844095ea7b3000000000000000000000000ba8b71f3544b93e2f681f996da519a98ace0107a0000000000000000000000000000000000000000000000000000000001312d0014d362e096e873eb7907e205fadc6175c6fec7bc44c20000000000000000e35403a0860101284cc49b415b2a756dd4fe3852ea4a0378c5e984ebb5e4bfa01eca31785457d1729d5928198ef00000000000000000000000000000000000000000000000000000000001312d00000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc440000000000000000000000000240b898276ad2cc0d2fe6f527e8e31104e7fde30101010101010101010101010101010101010101000000000000000000000000000000000000000000000000000000000000000000000000000000005f686cef14ba8b71f3544b93e2f681f996da519a98ace0107ac21082fb03000000001976a914f36e14131c70e5f15a3f92b1d7e8622a62e570d888acb86d685f").unwrap();

    let confirmations = 1;
    let requires_nota = false;
    // the transactions are mined already, so the call returns as soon as the server answers;
    // the bound only has to cover the latency of a public testnet server
    let wait_until = (now_ms() / 1000) + 60;
    let check_every = 1;
    coin.wait_for_confirmations(&payment_tx, confirmations, requires_nota, wait_until, check_every)
        .wait()
        .unwrap();

    // tx_hash: ed53b97deb2ad76974c972cb084f6ba63bd9f16c91c4a39106a20c6d14599b2a
    // `erc20Payment` contract call excepted
    let payment_tx = hex::decode("01000000014c1411bac38ca25a2816342b019df81f503e1db75b25c6da618b08484dc2ff49010000006b483045022100da3e90fbcc45a94573c28213b36dc616630e3adfa42a7f16bdf917e8a76b954502206ad0830bb16e5c25466903ae7f749e291586726f1497ae9fc2e709c1b6cd1857012103693bff1b39e8b5a306810023c29b95397eb395530b106b1820ea235fd81d9ce9ffffffff040000000000000000625403a08601012844095ea7b3000000000000000000000000ba8b71f3544b93e2f681f996da519a98ace0107a000000000000000000000000000000000000000000000000000000000000000014d362e096e873eb7907e205fadc6175c6fec7bc44c20000000000000000625403a08601012844095ea7b3000000000000000000000000ba8b71f3544b93e2f681f996da519a98ace0107a000000000000000000000000000000000000000000000000000000000000000a14d362e096e873eb7907e205fadc6175c6fec7bc44c20000000000000000e35403a0860101284cc49b415b2a0a1a8b4af2762154115ced87e2424b3cb940c0181cc3c850523702f1ec298fef0000000000000000000000000000000000000000000000000000000000000064000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc44000000000000000000000000783cf0be521101942da509846ea476e683aad8324b6b2e5444c2639cc0fb7bcea5afba3f3cdce239000000000000000000000000000000000000000000000000000000000000000000000000000000005fa0fffb14ba8b71f3544b93e2f681f996da519a98ace0107ac2493d4a03000000001976a9149e032d4b0090a11dc40fe6c47601499a35d55fbb88acae2ea15f").unwrap();
    let error = coin
        .wait_for_confirmations(&payment_tx, confirmations, requires_nota, wait_until, check_every)
        .wait()
        .unwrap_err();
    log!("error: "[error]);
    assert!(error.contains("Contract call failed with an error: Revert"));

    // tx_hash: aa992c028c07e239dbd2ff32bf67251f026929c644b4d02a469e351cb44abab7
    // `receiverSpend` contract call excepted
    let payment_tx = hex::decode("0100000007077ccb377a68fd6079503f856df4e553e337015f8419cd0f2a949c31db175df7050000006a473044022058097f54be31ae5af197f72e4410b33b22f29fad5b1a1cefb30ee45b3b3477dc02205c1098850fa2f2c1929c27af6261f83abce7682eb769f909dd09e9be5e0bd469012102aa32922f4b05cbc7384dd85b86021c98e4102f5da3df48bc516aa76f8119559affffffffc191895a431db3dccbf4f9d4b8cd8301124343e66275194ad734a77ffe56b95e030000006a4730440220491fed7954c6f43acc7226c337bb16ac71b38df50f55a819441d9b2b9e4a04b502201f95be6941b6619c0ca246e15adb090b82cd908f7c85108a1dcc02eafb7cc725012102aa32922f4b05cbc7384dd85b86021c98e4102f5da3df48bc516aa76f8119559afffffffff678de174fb81d3820df43a2c29945b08df4fb080deb8088ef11b3711c0fe8df020000006a473044022071d9c0ec57ab23360a4f73d0edfc2f67614b56f6d2e54387b39c3de1fa894c7d022030ea65d157784ff68cae9c9acb0dd626205073f478003b1cb1d0d581dcb27b1c012102aa32922f4b05cbc7384dd85b86021c98e4102f5da3df48bc516aa76f8119559affffffffe1ef8740ce51ed3172efea91a5e559b5fe63dc6fede8a9037ad47fbc38560b51040000006a47304402203f056dff0be1f24ed96c72904c9aac3ac964913d0c3228bfab3fa4bef7f22c060220658a121bf8f29d86c18ec1aee4460f363c0704d2f05cc9d7923e978e917f48ca012102aa32922f4b05cbc7384dd85b86021c98e4102f5da3df48bc516aa76f8119559affffffffe825dea61113bbd67dd35cbc9d88890ac222f55bf0201a7f9fb96592e0614d4d080000006b483045022100bb10f195c57c1eed9de3d9d9726484f839e25d83deb54cf2142df37099df6a8d02202a025182caaa5348350b410ee783180e9ce3ccac5e361eb50b162311e9d803f1012102aa32922f4b05cbc7384dd85b86021c98e4102f5da3df48bc516aa76f8119559affffffffe1ef8740ce51ed3172efea91a5e559b5fe63dc6fede8a9037ad47fbc38560b51060000006a47304402205550e0b4e1425f2f7a8645c6fd408ba0603cca5ca408202729041f5eab0b0cd202205c98fc8e91a37960d38f0104e81d3d48f737c4000ef45e2372c84d857455da34012102aa32922f4b05cbc7384dd85b86021c98e4102f5da3df48bc516aa76f8119559affffffffe825dea61113bbd67dd35cbc9d88890ac222f55bf0201a7f9fb96592e0614d4d060000006b483045022100b0d21cbb5d94b4995d9cb81e7440849dbe645416bca6d51bb5450e10753523220220299f105d573cdb785233699b5a9be8f907d9821a74cfd91fb72911a4a6e1bdb8012102aa32922f4b05cbc7384dd85b86021c98e4102f5da3df48bc516aa76f8119559affffffff020000000000000000c35403a0860101284ca402ed292be8b1d4904e8f1924bd7a2eb4d8085214c17af3d8d7574b2740a86b6296d343c00000000000000000000000000000000000000000000000000000000005f5e10028fcc0c5f6d9619d3c1f90af51e891d62333eb748c568f7da2a7734240d37d38000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc44000000000000000000000000d020b63f5a989776516bdc04d426ba118130c00214ba8b71f3544b93e2f681f996da519a98ace0107ac270630800000000001976a914fb7dad7ce97deecf50a4573a2bd7639c79bdc08588aca64aaa5f").unwrap();
    let error = coin
        .wait_for_confirmations(&payment_tx, confirmations, requires_nota, wait_until, check_every)
        .wait()
        .unwrap_err();
    log!("error: "[error]);
    assert!(error.contains("Contract call failed with an error: Revert"));
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_send_taker_fee() {
    // priv_key of qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG
    let priv_key = [
        3, 98, 177, 3, 108, 39, 234, 144, 131, 178, 103, 103, 127, 80, 230, 166, 53, 68, 147, 215, 42, 216, 144, 72,
        172, 110, 180, 13, 123, 179, 10, 49,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);

    let amount = BigDecimal::from_str("0.01").unwrap();
    let tx = coin
        .send_taker_fee(
            &DexFee::Standard(amount.clone().into()),
            test_dex_fee_addr_raw_pubkey(),
            &[],
        )
        .wait()
        .unwrap();
    let tx_hash: H256Json = match tx {
        TransactionEnum::UtxoTx(ref tx) => tx.hash().reversed().into(),
        _ => panic!("Expected UtxoTx"),
    };
    log!("Fee tx "[tx_hash]);

    let result = coin
        .validate_fee(ValidateFeeArgs {
            fee_tx: &tx,
            expected_sender: coin.my_public_key().unwrap(),
            fee_addr: test_dex_fee_addr_raw_pubkey(),
            dex_fee: &DexFee::Standard(amount.into()),
            min_block_number: 0,
            uuid: &[],
        })
        .wait();
    assert_eq!(result, Ok(()));
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_validate_fee() {
    // priv_key of qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG
    let priv_key = [
        3, 98, 177, 3, 108, 39, 234, 144, 131, 178, 103, 103, 127, 80, 230, 166, 53, 68, 147, 215, 42, 216, 144, 72,
        172, 110, 180, 13, 123, 179, 10, 49,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);

    // QRC20 transfer tx "f97d3a43dbea0993f1b7a6a299377d4ee164c84935a1eb7d835f70c9429e6a1d"
    let tx = TransactionEnum::UtxoTx("010000000160fd74b5714172f285db2b36f0b391cd6883e7291441631c8b18f165b0a4635d020000006a47304402205d409e141111adbc4f185ae856997730de935ac30a0d2b1ccb5a6c4903db8171022024fc59bbcfdbba283556d7eeee4832167301dc8e8ad9739b7865f67b9676b226012103693bff1b39e8b5a306810023c29b95397eb395530b106b1820ea235fd81d9ce9ffffffff020000000000000000625403a08601012844a9059cbb000000000000000000000000ca1e04745e8ca0c60d8c5881531d51bec470743f00000000000000000000000000000000000000000000000000000000000f424014d362e096e873eb7907e205fadc6175c6fec7bc44c200ada205000000001976a9149e032d4b0090a11dc40fe6c47601499a35d55fbb88acfe967d5f".into());
    let sender_pub = hex::decode("03693bff1b39e8b5a306810023c29b95397eb395530b106b1820ea235fd81d9ce9").unwrap();

    let amount = BigDecimal::from_str("0.01").unwrap();

    let result = coin
        .validate_fee(ValidateFeeArgs {
            fee_tx: &tx,
            expected_sender: &sender_pub,
            fee_addr: test_dex_fee_addr_raw_pubkey(),
            dex_fee: &DexFee::Standard(amount.clone().into()),
            min_block_number: 0,
            uuid: &[],
        })
        .wait();
    assert_eq!(result, Ok(()));

    let fee_addr_dif = hex::decode("03bc2c7ba671bae4a6fc835244c9762b41647b9827d4780a89a949b984a8ddcc05").unwrap();
    let err = coin
        .validate_fee(ValidateFeeArgs {
            fee_tx: &tx,
            expected_sender: &sender_pub,
            fee_addr: &fee_addr_dif,
            dex_fee: &DexFee::Standard(amount.clone().into()),
            min_block_number: 0,
            uuid: &[],
        })
        .wait()
        .err()
        .expect("Expected an error");
    log!("error: "[err]);
    assert!(err.contains("QRC20 Fee tx was sent to wrong address"));

    let err = coin
        .validate_fee(ValidateFeeArgs {
            fee_tx: &tx,
            expected_sender: test_dex_fee_addr_raw_pubkey(),
            fee_addr: test_dex_fee_addr_raw_pubkey(),
            dex_fee: &DexFee::Standard(amount.clone().into()),
            min_block_number: 0,
            uuid: &[],
        })
        .wait()
        .err()
        .expect("Expected an error");
    log!("error: "[err]);
    assert!(err.contains("was sent from wrong address"));

    let err = coin
        .validate_fee(ValidateFeeArgs {
            fee_tx: &tx,
            expected_sender: &sender_pub,
            fee_addr: test_dex_fee_addr_raw_pubkey(),
            dex_fee: &DexFee::Standard(amount.clone().into()),
            min_block_number: 2000000,
            uuid: &[],
        })
        .wait()
        .err()
        .expect("Expected an error");
    log!("error: "[err]);
    assert!(err.contains("confirmed before min_block"));

    let amount_dif = BigDecimal::from_str("0.02").unwrap();
    let err = coin
        .validate_fee(ValidateFeeArgs {
            fee_tx: &tx,
            expected_sender: &sender_pub,
            fee_addr: test_dex_fee_addr_raw_pubkey(),
            dex_fee: &DexFee::Standard(amount_dif.into()),
            min_block_number: 0,
            uuid: &[],
        })
        .wait()
        .err()
        .expect("Expected an error");
    log!("error: "[err]);
    assert!(err.contains("QRC20 Fee tx value 1000000 is less than expected 2000000"));

    // QTUM tx "8a51f0ffd45f34974de50f07c5bf2f0949da4e88433f8f75191953a442cf9310"
    let tx = TransactionEnum::UtxoTx("020000000113640281c9332caeddd02a8dd0d784809e1ad87bda3c972d89d5ae41f5494b85010000006a47304402207c5c904a93310b8672f4ecdbab356b65dd869a426e92f1064a567be7ccfc61ff02203e4173b9467127f7de4682513a21efb5980e66dbed4da91dff46534b8e77c7ef012102baefe72b3591de2070c0da3853226b00f082d72daa417688b61cb18c1d543d1afeffffff020001b2c4000000001976a9149e032d4b0090a11dc40fe6c47601499a35d55fbb88acbc4dd20c2f0000001976a9144208fa7be80dcf972f767194ad365950495064a488ac76e70800".into());
    let sender_pub = hex::decode("02baefe72b3591de2070c0da3853226b00f082d72daa417688b61cb18c1d543d1a").unwrap();
    let err = coin
        .validate_fee(ValidateFeeArgs {
            fee_tx: &tx,
            expected_sender: &sender_pub,
            fee_addr: test_dex_fee_addr_raw_pubkey(),
            dex_fee: &DexFee::Standard(amount.into()),
            min_block_number: 0,
            uuid: &[],
        })
        .wait()
        .err()
        .expect("Expected an error");
    log!("error: "[err]);
    assert!(err.contains("Expected 'transfer' contract call"));
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_wait_for_tx_spend_malicious() {
    // priv_key of qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG
    let priv_key = [
        3, 98, 177, 3, 108, 39, 234, 144, 131, 178, 103, 103, 127, 80, 230, 166, 53, 68, 147, 215, 42, 216, 144, 72,
        172, 110, 180, 13, 123, 179, 10, 49,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);
    wait_for_swap_admission(&coin);

    // f94d79f89e9ec785db40bb8bb8dca9bc01b7761429618d4c843bbebbc31836b7
    // the transaction has two outputs:
    //   1 - with an invalid secret (this case should be processed correctly)
    //   2 - correct spend tx
    let expected_tx: UtxoTx = "01000000022bc8299981ec0cea664cdf9df4f8306396a02e2067d6ac2d3770b34646d2bc2a010000006b483045022100eb13ef2d99ac1cd9984045c2365654b115dd8a7815b7fbf8e2a257f0b93d1592022060d648e73118c843e97f75fafc94e5ff6da70ec8ba36ae255f8c96e2626af6260121022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1affffffffd92a0a10ac6d144b36033916f67ae79889f40f35096629a5cd87be1a08f40ee7010000006b48304502210080cdad5c4770dfbeb760e215494c63cc30da843b8505e75e7bf9e8dad18568000220234c0b11c41bfbcdd50046c69059976aedabe17657fe43d809af71e9635678e20121022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1affffffff030000000000000000c35403a0860101284ca402ed292b8620ad3b72361a5aeba5dffd333fb64750089d935a1ec974d6a91ef4f24ff6ba0000000000000000000000000000000000000000000000000000000001312d000202020202020202020202020202020202020202020202020202020202020202000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc440000000000000000000000009e032d4b0090a11dc40fe6c47601499a35d55fbb14ba8b71f3544b93e2f681f996da519a98ace0107ac20000000000000000c35403a0860101284ca402ed292b8620ad3b72361a5aeba5dffd333fb64750089d935a1ec974d6a91ef4f24ff6ba0000000000000000000000000000000000000000000000000000000001312d000101010101010101010101010101010101010101010101010101010101010101000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc440000000000000000000000009e032d4b0090a11dc40fe6c47601499a35d55fbb14ba8b71f3544b93e2f681f996da519a98ace0107ac2b8ea82d3010000001976a914783cf0be521101942da509846ea476e683aad83288ac735d855f".into();

    // 15fd8f71be6b2678b021e1300e67fa99574a2ad877df08276ac275728ac12304
    let payment_tx = hex::decode("01000000016601daa208531d20532c460d0c86b74a275f4a126bbffcf4eafdf33835af2859010000006a47304402205825657548bc1b5acf3f4bb2f89635a02b04f3228cd08126e63c5834888e7ac402207ca05fa0a629a31908a97a508e15076e925f8e621b155312b7526a6666b06a76012103693bff1b39e8b5a306810023c29b95397eb395530b106b1820ea235fd81d9ce9ffffffff020000000000000000e35403a0860101284cc49b415b2a8620ad3b72361a5aeba5dffd333fb64750089d935a1ec974d6a91ef4f24ff6ba0000000000000000000000000000000000000000000000000000000001312d00000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc44000000000000000000000000783cf0be521101942da509846ea476e683aad8324b6b2e5444c2639cc0fb7bcea5afba3f3cdce239000000000000000000000000000000000000000000000000000000000000000000000000000000005f855c7614ba8b71f3544b93e2f681f996da519a98ace0107ac2203de400000000001976a9149e032d4b0090a11dc40fe6c47601499a35d55fbb88ac415d855f").unwrap();
    let wait_until = (now_ms() / 1000) + 1;
    let from_block = 696245;
    let found = coin
        .wait_for_tx_spend(&payment_tx, wait_until, from_block, &coin.swap_contract_address())
        .wait()
        .unwrap();

    let spend_tx = match found {
        TransactionEnum::UtxoTx(tx) => tx,
        _ => panic!("Unexpected Transaction type"),
    };

    assert_eq!(spend_tx, expected_tx);
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_extract_secret() {
    // priv_key of qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG
    let priv_key = [
        3, 98, 177, 3, 108, 39, 234, 144, 131, 178, 103, 103, 127, 80, 230, 166, 53, 68, 147, 215, 42, 216, 144, 72,
        172, 110, 180, 13, 123, 179, 10, 49,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);

    let expected_secret = &[1; 32];
    let secret_hash = &*dhash160(expected_secret);

    // taker spent maker payment - d3f5dab4d54c14b3d7ed8c7f5c8cc7f47ccf45ce589fdc7cd5140a3c1c3df6e1
    let tx_hex = hex::decode("01000000033f56ecafafc8602fde083ba868d1192d6649b8433e42e1a2d79ba007ea4f7abb010000006b48304502210093404e90e40d22730013035d31c404c875646dcf2fad9aa298348558b6d65ba60220297d045eac5617c1a3eddb71d4bca9772841afa3c4c9d6c68d8d2d42ee6de3950121022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1affffffff9cac7fe90d597922a1d92e05306c2215628e7ea6d5b855bfb4289c2944f4c73a030000006b483045022100b987da58c2c0c40ce5b6ef2a59e8124ed4ef7a8b3e60c7fb631139280019bc93022069649bcde6fe4dd5df9462a1fcae40598488d6af8c324cd083f5c08afd9568be0121022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1affffffff70b9870f2b0c65d220a839acecebf80f5b44c3ca4c982fa2fdc5552c037f5610010000006a473044022071b34dd3ebb72d29ca24f3fa0fc96571c815668d3b185dd45cc46a7222b6843f02206c39c030e618d411d4124f7b3e7ca1dd5436775bd8083a85712d123d933a51300121022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1affffffff020000000000000000c35403a0860101284ca402ed292b806a1835a1b514ad643f2acdb5c8db6b6a9714accff3275ea0d79a3f23be8fd00000000000000000000000000000000000000000000000000000000001312d000101010101010101010101010101010101010101010101010101010101010101000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc440000000000000000000000009e032d4b0090a11dc40fe6c47601499a35d55fbb14ba8b71f3544b93e2f681f996da519a98ace0107ac2c02288d4010000001976a914783cf0be521101942da509846ea476e683aad83288ac0f047f5f").unwrap();
    let secret = coin.extract_secret(secret_hash, &tx_hex).unwrap();

    assert_eq!(secret, expected_secret);
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_extract_secret_malicious() {
    // priv_key of qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG
    let priv_key = [
        3, 98, 177, 3, 108, 39, 234, 144, 131, 178, 103, 103, 127, 80, 230, 166, 53, 68, 147, 215, 42, 216, 144, 72,
        172, 110, 180, 13, 123, 179, 10, 49,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);

    // f94d79f89e9ec785db40bb8bb8dca9bc01b7761429618d4c843bbebbc31836b7
    // the transaction has two outputs:
    //   1 - with an invalid secret (this case should be processed correctly)
    //   2 - correct spend tx
    let spend_tx = hex::decode("01000000022bc8299981ec0cea664cdf9df4f8306396a02e2067d6ac2d3770b34646d2bc2a010000006b483045022100eb13ef2d99ac1cd9984045c2365654b115dd8a7815b7fbf8e2a257f0b93d1592022060d648e73118c843e97f75fafc94e5ff6da70ec8ba36ae255f8c96e2626af6260121022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1affffffffd92a0a10ac6d144b36033916f67ae79889f40f35096629a5cd87be1a08f40ee7010000006b48304502210080cdad5c4770dfbeb760e215494c63cc30da843b8505e75e7bf9e8dad18568000220234c0b11c41bfbcdd50046c69059976aedabe17657fe43d809af71e9635678e20121022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1affffffff030000000000000000c35403a0860101284ca402ed292b8620ad3b72361a5aeba5dffd333fb64750089d935a1ec974d6a91ef4f24ff6ba0000000000000000000000000000000000000000000000000000000001312d000202020202020202020202020202020202020202020202020202020202020202000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc440000000000000000000000009e032d4b0090a11dc40fe6c47601499a35d55fbb14ba8b71f3544b93e2f681f996da519a98ace0107ac20000000000000000c35403a0860101284ca402ed292b8620ad3b72361a5aeba5dffd333fb64750089d935a1ec974d6a91ef4f24ff6ba0000000000000000000000000000000000000000000000000000000001312d000101010101010101010101010101010101010101010101010101010101010101000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc440000000000000000000000009e032d4b0090a11dc40fe6c47601499a35d55fbb14ba8b71f3544b93e2f681f996da519a98ace0107ac2b8ea82d3010000001976a914783cf0be521101942da509846ea476e683aad83288ac735d855f").unwrap();
    let expected_secret = &[1; 32];
    let secret_hash = &*dhash160(expected_secret);
    let actual = coin.extract_secret(secret_hash, &spend_tx);
    assert_eq!(actual, Ok(expected_secret.to_vec()));
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_generate_token_transfer_script_pubkey() {
    // priv_key of qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG
    let priv_key = [
        3, 98, 177, 3, 108, 39, 234, 144, 131, 178, 103, 103, 127, 80, 230, 166, 53, 68, 147, 215, 42, 216, 144, 72,
        172, 110, 180, 13, 123, 179, 10, 49,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);

    let gas_limit = 2_500_000;
    let gas_price = 40;

    // sample QRC20 transfer from https://testnet.qtum.info/tx/51e9cec885d7eb26271f8b1434c000f6cf07aad47671268fc8d36cee9d48f6de
    // the script is a script_pubkey of one of the transaction output
    let expected_script: Script = "5403a02526012844a9059cbb0000000000000000000000000240b898276ad2cc0d2fe6f527e8e31104e7fde3000000000000000000000000000000000000000000000000000000003b9aca0014d362e096e873eb7907e205fadc6175c6fec7bc44c2".into();
    let expected = ContractCallOutput {
        value: 0,
        script_pubkey: expected_script.to_bytes(),
        gas_limit,
        gas_price,
    };

    let to_addr: UtxoAddress = "qHmJ3KA6ZAjR9wGjpFASn4gtUSeFAqdZgs".into();
    let to_addr = qtum::contract_addr_from_utxo_addr(to_addr).unwrap();
    let amount: U256 = 1000000000.into();
    let actual = coin
        .transfer_output(to_addr.clone(), amount, gas_limit, gas_price)
        .unwrap();
    assert_eq!(expected, actual);

    assert!(coin
        .transfer_output(
            to_addr.clone(),
            amount,
            0, // gas_limit cannot be zero
            gas_price,
        )
        .is_err());

    assert!(coin
        .transfer_output(
            to_addr.clone(),
            amount,
            gas_limit,
            0, // gas_price cannot be zero
        )
        .is_err());
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_transfer_details_by_hash() {
    // priv_key of qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG
    let priv_key = [
        3, 98, 177, 3, 108, 39, 234, 144, 131, 178, 103, 103, 127, 80, 230, 166, 53, 68, 147, 215, 42, 216, 144, 72,
        172, 110, 180, 13, 123, 179, 10, 49,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);
    let tx_hash_bytes = hex::decode("85ede12ccc12fb1709c4d9e403e96c0c394b0916f2f6098d41d8dfa00013fcdb").unwrap();
    let tx_hash: H256Json = tx_hash_bytes.as_slice().into();
    let tx_hex:BytesJson = hex::decode("0100000001426d27fde82e12e1ce84e73ca41e2a30420f4c94aaa37b30d4c5b8b4f762c042040000006a473044022032665891693ee732571cefaa6d322ec5114c78259f2adbe03a0d7e6b65fbf40d022035c9319ca41e5423e09a8a613ac749a20b8f5ad6ba4ad6bb60e4a020b085d009012103693bff1b39e8b5a306810023c29b95397eb395530b106b1820ea235fd81d9ce9ffffffff050000000000000000625403a08601012844095ea7b30000000000000000000000001549128bbfb33b997949b4105b6a6371c998e212000000000000000000000000000000000000000000000000000000000000000014d362e096e873eb7907e205fadc6175c6fec7bc44c20000000000000000625403a08601012844095ea7b30000000000000000000000001549128bbfb33b997949b4105b6a6371c998e21200000000000000000000000000000000000000000000000000000000000927c014d362e096e873eb7907e205fadc6175c6fec7bc44c20000000000000000835403a0860101284c640c565ae300000000000000000000000000000000000000000000000000000000000493e0000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc440000000000000000000000000000000000000000000000000000000000000000141549128bbfb33b997949b4105b6a6371c998e212c20000000000000000835403a0860101284c640c565ae300000000000000000000000000000000000000000000000000000000000493e0000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc440000000000000000000000000000000000000000000000000000000000000001141549128bbfb33b997949b4105b6a6371c998e212c231754b04000000001976a9149e032d4b0090a11dc40fe6c47601499a35d55fbb88acf7cd8b5f").unwrap().into();

    let details = block_on(coin.transfer_details_by_hash(tx_hash)).unwrap();
    let mut it = details.into_iter().sorted_by(|(id_x, _), (id_y, _)| id_x.cmp(&id_y));

    let expected_fee_details = |total_gas_fee: &str| -> TxFeeDetails {
        let fee = Qrc20FeeDetails {
            coin: "QTUM".into(),
            miner_fee: BigDecimal::from_str("0.15806792").unwrap(),
            gas_limit: 100000,
            gas_price: 40,
            total_gas_fee: BigDecimal::from_str(total_gas_fee).unwrap(),
        };
        TxFeeDetails::Qrc20(fee)
    };

    // qKVvtDqpnFGDxsDzck5jmLwdnD2jRH6aM8 is UTXO representation of 1549128bbfb33b997949b4105b6a6371c998e212 contract address
    let (_id, actual) = it.next().unwrap();
    let expected = TransactionDetails {
        unsigned: None,
        tx_json: None,
        tx_hex: tx_hex.clone(),
        tx_hash: tx_hash_bytes.to_tx_hash(),
        from: vec!["qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG".into()],
        to: vec!["qKVvtDqpnFGDxsDzck5jmLwdnD2jRH6aM8".into()],
        total_amount: BigDecimal::from_str("0.003").unwrap(),
        spent_by_me: BigDecimal::from_str("0.003").unwrap(),
        received_by_me: BigDecimal::zero(),
        my_balance_change: BigDecimal::from_str("-0.003").unwrap(),
        block_height: 699545,
        timestamp: 1602997840,
        fee_details: Some(expected_fee_details("0.00059074")),
        coin: "QRC20".into(),
        internal_id: hex::decode(
            "85ede12ccc12fb1709c4d9e403e96c0c394b0916f2f6098d41d8dfa00013fcdb00000000000000020000000000000000",
        )
        .unwrap()
        .into(),
        kmd_rewards: None,
        transaction_type: Default::default(),
        memo: None,
    };
    assert_eq!(actual, expected);

    let (_id, actual) = it.next().unwrap();
    let expected = TransactionDetails {
        unsigned: None,
        tx_json: None,
        tx_hex: tx_hex.clone(),
        tx_hash: tx_hash_bytes.to_tx_hash(),
        from: vec!["qKVvtDqpnFGDxsDzck5jmLwdnD2jRH6aM8".into()],
        to: vec!["qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG".into()],
        total_amount: BigDecimal::from_str("0.00295").unwrap(),
        spent_by_me: BigDecimal::zero(),
        received_by_me: BigDecimal::from_str("0.00295").unwrap(),
        my_balance_change: BigDecimal::from_str("0.00295").unwrap(),
        block_height: 699545,
        timestamp: 1602997840,
        fee_details: Some(expected_fee_details("0.00059074")),
        coin: "QRC20".into(),
        internal_id: hex::decode(
            "85ede12ccc12fb1709c4d9e403e96c0c394b0916f2f6098d41d8dfa00013fcdb00000000000000020000000000000001",
        )
        .unwrap()
        .into(),
        kmd_rewards: None,
        transaction_type: Default::default(),
        memo: None,
    };
    assert_eq!(actual, expected);

    let (_id, actual) = it.next().unwrap();
    let expected = TransactionDetails {
        unsigned: None,
        tx_json: None,
        tx_hex: tx_hex.clone(),
        tx_hash: tx_hash_bytes.to_tx_hash(),
        from: vec!["qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG".into()],
        to: vec!["qKVvtDqpnFGDxsDzck5jmLwdnD2jRH6aM8".into()],
        total_amount: BigDecimal::from_str("0.003").unwrap(),
        spent_by_me: BigDecimal::from_str("0.003").unwrap(),
        received_by_me: BigDecimal::zero(),
        my_balance_change: BigDecimal::from_str("-0.003").unwrap(),
        block_height: 699545,
        timestamp: 1602997840,
        fee_details: Some(expected_fee_details("0.00059118")),
        coin: "QRC20".into(),
        internal_id: hex::decode(
            "85ede12ccc12fb1709c4d9e403e96c0c394b0916f2f6098d41d8dfa00013fcdb00000000000000030000000000000000",
        )
        .unwrap()
        .into(),
        kmd_rewards: None,
        transaction_type: Default::default(),
        memo: None,
    };
    assert_eq!(actual, expected);

    let (_id, actual) = it.next().unwrap();
    let expected = TransactionDetails {
        unsigned: None,
        tx_json: None,
        tx_hex: tx_hex.clone(),
        tx_hash: tx_hash_bytes.to_tx_hash(),
        from: vec!["qKVvtDqpnFGDxsDzck5jmLwdnD2jRH6aM8".into()],
        to: vec!["qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG".into()],
        total_amount: BigDecimal::from_str("0.00295").unwrap(),
        spent_by_me: BigDecimal::zero(),
        received_by_me: BigDecimal::from_str("0.00295").unwrap(),
        my_balance_change: BigDecimal::from_str("0.00295").unwrap(),
        block_height: 699545,
        timestamp: 1602997840,
        fee_details: Some(expected_fee_details("0.00059118")),
        coin: "QRC20".into(),
        internal_id: hex::decode(
            "85ede12ccc12fb1709c4d9e403e96c0c394b0916f2f6098d41d8dfa00013fcdb00000000000000030000000000000001",
        )
        .unwrap()
        .into(),
        kmd_rewards: None,
        transaction_type: Default::default(),
        memo: None,
    };
    assert_eq!(actual, expected);

    let (_id, actual) = it.next().unwrap();
    let expected = TransactionDetails {
        unsigned: None,
        tx_json: None,
        tx_hex: tx_hex.clone(),
        tx_hash: tx_hash_bytes.to_tx_hash(),
        from: vec!["qKVvtDqpnFGDxsDzck5jmLwdnD2jRH6aM8".into()],
        to: vec!["qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG".into()],
        total_amount: BigDecimal::from_str("0.00005000").unwrap(),
        spent_by_me: BigDecimal::zero(),
        received_by_me: BigDecimal::from_str("0.00005000").unwrap(),
        my_balance_change: BigDecimal::from_str("0.00005000").unwrap(),
        block_height: 699545,
        timestamp: 1602997840,
        fee_details: Some(expected_fee_details("0.00059118")),
        coin: "QRC20".into(),
        internal_id: hex::decode(
            "85ede12ccc12fb1709c4d9e403e96c0c394b0916f2f6098d41d8dfa00013fcdb00000000000000030000000000000002",
        )
        .unwrap()
        .into(),
        kmd_rewards: None,
        transaction_type: Default::default(),
        memo: None,
    };
    assert_eq!(actual, expected);
    assert!(it.next().is_none());
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_get_trade_fee() {
    // priv_key of qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG
    let priv_key = [
        3, 98, 177, 3, 108, 39, 234, 144, 131, 178, 103, 103, 127, 80, 230, 166, 53, 68, 147, 215, 42, 216, 144, 72,
        172, 110, 180, 13, 123, 179, 10, 49,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);
    // check if the coin's tx fee is expected
    check_tx_fee(&coin, ActualTxFee::FixedPerKb(EXPECTED_TX_FEE as u64));

    let actual_trade_fee = coin.get_trade_fee().wait().unwrap();
    let expected_trade_fee_amount = big_decimal_from_sat(
        (2 * CONTRACT_CALL_GAS_FEE + SWAP_PAYMENT_GAS_FEE + EXPECTED_TX_FEE) as i64,
        coin.utxo.decimals,
    );
    let expected = TradeFee {
        coin: "QTUM".into(),
        amount: expected_trade_fee_amount.into(),
        paid_from_trading_vol: false,
    };
    assert_eq!(actual_trade_fee, expected);
}

/// `qKEDGuogDhtH9zBnc71QtqT1KDamaR1KJ3` address has `0` allowance,
/// so only one `approve` and one `erc20Payment` contract calls should be included in the estimated trade fee.
#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_sender_trade_preimage_zero_allowance() {
    // priv_key of qKEDGuogDhtH9zBnc71QtqT1KDamaR1KJ3
    // please note this address should have an immutable balance
    let priv_key = [
        222, 243, 64, 156, 9, 153, 78, 253, 85, 119, 62, 117, 230, 140, 75, 69, 171, 21, 243, 19, 119, 29, 97, 174, 63,
        231, 153, 202, 20, 238, 120, 64,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);
    // check if the coin's tx fee is expected
    check_tx_fee(&coin, ActualTxFee::FixedPerKb(EXPECTED_TX_FEE as u64));

    let allowance = block_on(coin.allowance(coin.swap_contract_address)).expect("!allowance");
    assert_eq!(allowance, 0.into());

    // The miner fee is 1000 satoshi per kilobyte in proportion to the size of each built transaction
    // (CRD ch.38 R38.6.6b). The `erc20Payment` transaction (with the `approve` output) and the refund transaction
    // are 931 bytes in all, so their miner fees are 931 satoshi in all.
    const TX_SIZES_TOTAL: i64 = 931;
    let erc20_payment_fee_with_one_approve =
        big_decimal_from_sat(CONTRACT_CALL_GAS_FEE + SWAP_PAYMENT_GAS_FEE, coin.utxo.decimals);
    let sender_refund_fee = big_decimal_from_sat(CONTRACT_CALL_GAS_FEE, coin.utxo.decimals);
    let tx_fees = big_decimal_from_sat(TX_SIZES_TOTAL * EXPECTED_TX_FEE / 1000, coin.utxo.decimals);

    let actual =
        block_on(coin.get_sender_trade_fee(TradePreimageValue::Exact(1.into()), FeeApproxStage::WithoutApprox))
            .expect("!get_sender_trade_fee");
    // one `approve` contract call should be included into the expected trade fee
    let expected = TradeFee {
        coin: "QTUM".to_owned(),
        amount: (erc20_payment_fee_with_one_approve + sender_refund_fee + tx_fees).into(),
        paid_from_trading_vol: false,
    };
    assert_eq!(actual, expected);
}

/// `qeUbAVgkPiF62syqd792VJeB9BaqMtLcZV` address has `3` allowance,
/// so if the value is `2.5`, then only one `erc20Payment` contract call should be included in the estimated trade fee,
/// if the value is `3.5`, then two `approve` and one `erc20Payment` contract call should be included in the estimated trade fee.
#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_sender_trade_preimage_with_allowance() {
    // priv_key of qeUbAVgkPiF62syqd792VJeB9BaqMtLcZV
    // please note this address should have an immutable balance
    let priv_key = [
        32, 192, 195, 65, 165, 53, 21, 68, 180, 241, 67, 147, 54, 54, 41, 117, 174, 253, 139, 155, 56, 101, 69, 39, 32,
        143, 221, 19, 47, 74, 175, 100,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);
    // check if the coin's tx fee is expected
    check_tx_fee(&coin, ActualTxFee::FixedPerKb(EXPECTED_TX_FEE as u64));

    let allowance = block_on(coin.allowance(coin.swap_contract_address)).expect("!allowance");
    assert_eq!(allowance, 300_000_000.into());

    // The miner fee is 1000 satoshi per kilobyte in proportion to the size of each built transaction
    // (CRD ch.38 R38.6.6b). Without an `approve` output, the `erc20Payment` transaction and the refund transaction
    // are 1120 bytes in all, so their miner fees are 1120 satoshi in all.
    const TX_SIZES_TOTAL: i64 = 1120;
    let erc20_payment_fee_without_approve = big_decimal_from_sat(SWAP_PAYMENT_GAS_FEE, coin.utxo.decimals);
    let erc20_payment_fee_with_two_approves =
        big_decimal_from_sat(2 * CONTRACT_CALL_GAS_FEE + SWAP_PAYMENT_GAS_FEE, coin.utxo.decimals);
    let sender_refund_fee = big_decimal_from_sat(CONTRACT_CALL_GAS_FEE, coin.utxo.decimals);
    let tx_fees = big_decimal_from_sat(TX_SIZES_TOTAL * EXPECTED_TX_FEE / 1000, coin.utxo.decimals);

    let actual = block_on(coin.get_sender_trade_fee(
        TradePreimageValue::Exact(BigDecimal::try_from(2.5).unwrap()),
        FeeApproxStage::WithoutApprox,
    ))
    .expect("!get_sender_trade_fee");
    // the expected fee should not include any `approve` contract call
    let expected = TradeFee {
        coin: "QTUM".to_owned(),
        amount: (erc20_payment_fee_without_approve + sender_refund_fee.clone() + tx_fees.clone()).into(),
        paid_from_trading_vol: false,
    };
    assert_eq!(actual, expected);

    let actual = block_on(coin.get_sender_trade_fee(
        TradePreimageValue::Exact(BigDecimal::try_from(3.5).unwrap()),
        FeeApproxStage::WithoutApprox,
    ))
    .expect("!get_sender_trade_fee");
    // Two `approve` contract calls should be included into the expected trade fee. The two `approve` outputs make
    // the `erc20Payment` transaction larger, so its miner fee grows by the size of the two outputs, which is
    // below one kilobyte (1000 satoshi): the miner fees stay below `tx_fees` plus 1000 satoshi.
    let expected_gas_fee = erc20_payment_fee_with_two_approves + sender_refund_fee;
    assert_eq!(actual.coin, "QTUM");
    assert!(!actual.paid_from_trading_vol);
    let actual_amount = actual.amount.to_decimal();
    assert!(
        actual_amount >= &expected_gas_fee + &tx_fees,
        "{} < {}",
        actual_amount,
        &expected_gas_fee + &tx_fees
    );
    assert!(
        actual_amount < &expected_gas_fee + &tx_fees + big_decimal_from_sat(EXPECTED_TX_FEE, coin.utxo.decimals),
        "{} is too large",
        actual_amount
    );
}

/// `receiverSpend` should be included in the estimated trade fee.
#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_receiver_trade_preimage() {
    // priv_key of qeUbAVgkPiF62syqd792VJeB9BaqMtLcZV
    // please note this address should have an immutable balance
    let priv_key = [
        32, 192, 195, 65, 165, 53, 21, 68, 180, 241, 67, 147, 54, 54, 41, 117, 174, 253, 139, 155, 56, 101, 69, 39, 32,
        143, 221, 19, 47, 74, 175, 100,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);
    // check if the coin's tx fee is expected
    check_tx_fee(&coin, ActualTxFee::FixedPerKb(EXPECTED_TX_FEE as u64));

    let actual = coin
        .get_receiver_trade_fee(FeeApproxStage::WithoutApprox)
        .wait()
        .expect("!get_receiver_trade_fee");
    // only one contract call should be included into the expected trade fee
    // The miner fee is 1000 satoshi per kilobyte in proportion to the size of the built transaction
    // (CRD ch.38 R38.6.6b). The `receiverSpend` transaction is 544 bytes, so its miner fee is 544 satoshi.
    let expected_receiver_fee = big_decimal_from_sat(CONTRACT_CALL_GAS_FEE + 544, coin.utxo.decimals);
    let expected = TradeFee {
        coin: "QTUM".to_owned(),
        amount: expected_receiver_fee.into(),
        paid_from_trading_vol: false,
    };
    assert_eq!(actual, expected);
}

/// `qeUbAVgkPiF62syqd792VJeB9BaqMtLcZV` address has `5` QRC20 tokens.
#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_taker_fee_tx_fee() {
    // priv_key of qeUbAVgkPiF62syqd792VJeB9BaqMtLcZV
    // please note this address should have an immutable balance
    let priv_key = [
        32, 192, 195, 65, 165, 53, 21, 68, 180, 241, 67, 147, 54, 54, 41, 117, 174, 253, 139, 155, 56, 101, 69, 39, 32,
        143, 221, 19, 47, 74, 175, 100,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);
    // check if the coin's tx fee is expected
    check_tx_fee(&coin, ActualTxFee::FixedPerKb(EXPECTED_TX_FEE as u64));
    let expected_balance = CoinBalance {
        spendable: BigDecimal::from(5u32),
        unspendable: BigDecimal::from(0u32),
    };
    assert_eq!(coin.my_balance().wait().expect("!my_balance"), expected_balance);

    let dex_fee_amount = BigDecimal::from(5u32);
    let actual = block_on(coin.get_fee_to_send_taker_fee(dex_fee_amount, FeeApproxStage::WithoutApprox))
        .expect("!get_fee_to_send_taker_fee");
    // only one contract call should be included into the expected trade fee
    // The miner fee is 1000 satoshi per kilobyte in proportion to the size of the built transaction
    // (CRD ch.38 R38.6.6b). The taker fee transaction is 447 bytes, so its miner fee is 447 satoshi.
    let expected_receiver_fee = big_decimal_from_sat(CONTRACT_CALL_GAS_FEE + 447, coin.utxo.decimals);
    let expected = TradeFee {
        coin: "QTUM".to_owned(),
        amount: expected_receiver_fee.into(),
        paid_from_trading_vol: false,
    };
    assert_eq!(actual, expected);
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_coin_from_conf_without_decimals() {
    // priv_key of qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG
    let priv_key = [
        3, 98, 177, 3, 108, 39, 234, 144, 131, 178, 103, 103, 127, 80, 230, 166, 53, 68, 147, 215, 42, 216, 144, 72,
        172, 110, 180, 13, 123, 179, 10, 49,
    ];
    let conf = json!({
        "coin":"QRC20",
        "required_confirmations":0,
        "pubtype":120,
        "p2shtype":110,
        "wiftype":128,
        "segwit":true,
        "mm2":1,
        "mature_confirmations":2000,
    });
    let req = json!({
        "method": "electrum",
        "servers": tqtum_test_servers(),
        "swap_contract_address": "0xba8b71f3544b93e2f681f996da519a98ace0107a",
    });
    // 0459c999c3edf05e73c83f3fbae9f0f020919f91 has 12 decimals instead of standard 8
    let contract_address = H160::from_slice(&hex::decode("0459c999c3edf05e73c83f3fbae9f0f020919f91").unwrap());
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let params = Qrc20ActivationParams::from_legacy_req(&req).unwrap();

    let coin = block_on(qrc20_coin_from_conf_and_params(
        &ctx,
        "QRC20",
        "QTUM",
        &conf,
        &params,
        &priv_key,
        contract_address,
    ))
    .unwrap();

    assert_eq!(coin.utxo.decimals, 12);
    assert_eq!(coin.decimals(), 12);
}

/// Test [`Qrc20Coin::validate_maker_payment`] and [`Qrc20Coin::erc20_payment_details_from_tx`]
/// with malicious maker payment.
///
/// Maker could send a payment to another malicious swap contract with the same `erc20Payment` function.
/// He could pass the correct arguments and this malicious swap contract could emit a `Transfer` event with the correct topics.
///
/// Example of malicious `erc20Payment` function:
///
/// ```solidity
/// function erc20Payment(
///     bytes32 _id,
///     uint256 _amount,
///     address _tokenAddress,
///     address _receiver,
///     bytes20 _secretHash,
///     uint64 _lockTime
/// ) external payable {
///     require(_receiver != address(0) && _amount > 0 && payments[_id].state == PaymentState.Uninitialized);
///     bytes20 paymentHash = ripemd160(abi.encodePacked(
///         _receiver,
///         msg.sender,
///         _secretHash,
///         _tokenAddress,
///         _amount
///     ));
///     payments[_id] = Payment(
///         paymentHash,
///         _lockTime,
///         PaymentState.PaymentSent
///     );
///     // actual swap contract address 0xba8b71f3544b93e2f681f996da519a98ace0107a in Mixed-case address format
///     address swapContract = 0xbA8B71f3544b93E2f681f996da519A98aCE0107A;
///     IERC20 token = IERC20(_tokenAddress);
///     // transfer some little amounts from the sender to actual swap contract to emit a `Transfer` event with the correct topics
///     require(token.transferFrom(msg.sender, swapContract, 1000));
///     emit PaymentSent(_id);
/// }
/// ```
///
/// In the function above maker spent only 1000 amount, but value is 100000000 in the arguments.
/// Note maker initialized payment with the corresponding swap_id in
/// b61ef2f9911d075e80a3623444cce8fd948932f66c9148283860d46e9af4f2c8 tx.
#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_validate_maker_payment_malicious() {
    // priv_key of qUX9FGHubczidVjWPCUWuwCUJWpkAtGCgf
    let priv_key = [
        24, 181, 194, 193, 18, 152, 142, 168, 71, 73, 70, 244, 9, 101, 92, 168, 243, 61, 132, 48, 25, 39, 103, 92, 29,
        17, 11, 29, 113, 235, 48, 70,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);
    wait_for_swap_admission(&coin);

    // Malicious tx 81540dc6abe59cf1e301a97a7e1c9b66d5f475da916faa3f0ef7ea896c0b3e5a
    let payment_tx = hex::decode("01000000010144e2b8b5e6da0666faf1db95075653ef49e2acaa8924e1ec595f6b89a6f715050000006a4730440220415adec5e24148db8e9654a6beda4b1af8aded596ab1cd8667af32187853e8f5022007a91d44ee13046194aafc07ca46ec44f770e75b41187acaa4e38e17d4eccb5d012103693bff1b39e8b5a306810023c29b95397eb395530b106b1820ea235fd81d9ce9ffffffff030000000000000000625403a08601012844095ea7b300000000000000000000000085a4df739bbb2d247746bea611d5d365204725830000000000000000000000000000000000000000000000000000000005f5e10014d362e096e873eb7907e205fadc6175c6fec7bc44c20000000000000000e35403a0860101284cc49b415b2a0a1a8b4af2762154115ced87e2424b3cb940c0181cc3c850523702f1ec298fef0000000000000000000000000000000000000000000000000000000005f5e100000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc44000000000000000000000000783cf0be521101942da509846ea476e683aad8324b6b2e5444c2639cc0fb7bcea5afba3f3cdce239000000000000000000000000000000000000000000000000000000000000000000000000000000005fa0fffb1485a4df739bbb2d247746bea611d5d36520472583c208535c01000000001976a9149e032d4b0090a11dc40fe6c47601499a35d55fbb88acc700a15f").unwrap();
    let maker_pub = hex::decode("03693bff1b39e8b5a306810023c29b95397eb395530b106b1820ea235fd81d9ce9").unwrap();
    let secret = &[1; 32];
    let secret_hash = dhash160(secret).to_vec();
    let amount = BigDecimal::from_str("1").unwrap();

    let input = ValidatePaymentInput {
        payment_tx,
        time_lock: 1604386811,
        taker_pub: vec![],
        maker_pub,
        secret_hash,
        amount,
        swap_contract_address: coin.swap_contract_address(),
        try_spv_proof_until: now_ms() / 1000 + 30,
        confirmations: 1,
    };
    let error = coin
        .validate_maker_payment(input)
        .wait()
        .err()
        .expect("'erc20Payment' was called from another swap contract, expected an error");
    log!("error: "(error));
    assert!(error.contains("Unexpected amount 1000 in 'Transfer' event, expected 100000000"));
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_negotiate_swap_contract_addr_no_fallback() {
    let (_, coin) = qrc20_coin_for_test(&[1; 32], None);

    let input = None;
    let error = coin.negotiate_swap_contract_addr(input).unwrap_err().into_inner();
    assert_eq!(NegotiateSwapContractAddrErr::NoOtherAddrAndNoFallback, error);

    let slice: &[u8] = &[1; 1];
    let error = coin.negotiate_swap_contract_addr(Some(slice)).unwrap_err().into_inner();
    assert_eq!(
        NegotiateSwapContractAddrErr::InvalidOtherAddrLen(slice.to_vec().into()),
        error
    );

    let slice: &[u8] = &[1; 20];
    let error = coin.negotiate_swap_contract_addr(Some(slice)).unwrap_err().into_inner();
    assert_eq!(
        NegotiateSwapContractAddrErr::UnexpectedOtherAddr(slice.to_vec().into()),
        error
    );

    let slice: &[u8] = coin.swap_contract_address.as_ref();
    let result = coin.negotiate_swap_contract_addr(Some(slice)).unwrap();
    assert_eq!(Some(slice.to_vec().into()), result);
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_negotiate_swap_contract_addr_has_fallback() {
    let fallback = "0x8500AFc0bc5214728082163326C2FF0C73f4a871";
    let fallback_addr = qtum::contract_addr_from_str(fallback).unwrap();

    let (_, coin) = qrc20_coin_for_test(&[1; 32], Some(fallback));

    let input = None;
    let result = coin.negotiate_swap_contract_addr(input).unwrap();
    assert_eq!(Some(fallback_addr.as_bytes().to_vec().into()), result);

    let slice: &[u8] = &[1; 1];
    let error = coin.negotiate_swap_contract_addr(Some(slice)).unwrap_err().into_inner();
    assert_eq!(
        NegotiateSwapContractAddrErr::InvalidOtherAddrLen(slice.to_vec().into()),
        error
    );

    let slice: &[u8] = &[1; 20];
    let error = coin.negotiate_swap_contract_addr(Some(slice)).unwrap_err().into_inner();
    assert_eq!(
        NegotiateSwapContractAddrErr::UnexpectedOtherAddr(slice.to_vec().into()),
        error
    );

    let slice: &[u8] = coin.swap_contract_address.as_ref();
    let result = coin.negotiate_swap_contract_addr(Some(slice)).unwrap();
    assert_eq!(Some(slice.to_vec().into()), result);

    let slice: &[u8] = fallback_addr.as_ref();
    let result = coin.negotiate_swap_contract_addr(Some(slice)).unwrap();
    assert_eq!(Some(fallback_addr.as_bytes().to_vec().into()), result);
}

/// A token built without any server, for the tests that only read its swap contracts.
fn offline_qrc20_coin(swap_contract: H160, fallback_swap_contract: Option<H160>) -> Qrc20Coin {
    use crate::utxo::rpc_clients::{NativeClient, NativeClientImpl};
    use crate::utxo::utxo_tests::utxo_coin_fields_for_test;

    let client = UtxoRpcClientEnum::Native(NativeClient(Arc::new(NativeClientImpl::default())));
    Qrc20Coin(Arc::new(Qrc20CoinFields {
        utxo: utxo_coin_fields_for_test(client, None, false),
        platform: "QTUM".into(),
        contract_address: H160::from([7u8; 20]),
        swap_contract_address: swap_contract,
        fallback_swap_contract,
        history_abort: HistoryAbort::new(),
        capability_probes: CapabilityProbes::new(),
    }))
}

/// CRD ch.51 R99 (taker side), T41 at the coin level: a maker address the token does not accept selects the
/// token's own fallback contract; without a fallback the taker's answer is the maker side's refusal. The maker side
/// is unchanged and still refuses the same value.
#[test]
fn test_negotiate_swap_contract_addr_as_taker() {
    let primary = H160::from([8u8; 20]);
    let fallback = H160::from([9u8; 20]);
    let fallback_bytes: Option<BytesJson> = Some(fallback.as_bytes().to_vec().into());
    let unknown: &[u8] = &[1; 20];
    let short: &[u8] = &[1; 1];
    let empty: &[u8] = &[];

    // Without a fallback: every value the token does not accept still ends the taker's negotiation.
    let coin = offline_qrc20_coin(primary, None);
    for declared in [None, Some(unknown), Some(short), Some(empty)] {
        let as_taker = coin
            .negotiate_swap_contract_addr_as_taker(declared)
            .unwrap_err()
            .into_inner();
        let as_maker = coin.negotiate_swap_contract_addr(declared).unwrap_err().into_inner();
        assert_eq!(as_taker, as_maker, "declared {declared:?}");
    }
    assert_eq!(
        coin.negotiate_swap_contract_addr_as_taker(Some(primary.as_bytes()))
            .unwrap(),
        Some(primary.as_bytes().to_vec().into())
    );

    // With a fallback: an unknown value of any length selects the own fallback; a known one is selected as is.
    let coin = offline_qrc20_coin(primary, Some(fallback));
    for declared in [None, Some(unknown), Some(short), Some(empty), Some(fallback.as_bytes())] {
        assert_eq!(
            coin.negotiate_swap_contract_addr_as_taker(declared).unwrap(),
            fallback_bytes,
            "declared {declared:?}"
        );
    }
    assert_eq!(
        coin.negotiate_swap_contract_addr_as_taker(Some(primary.as_bytes()))
            .unwrap(),
        Some(primary.as_bytes().to_vec().into())
    );
    // The maker never substitutes: the same unknown value is refused on its side.
    assert_eq!(
        coin.negotiate_swap_contract_addr(Some(unknown))
            .unwrap_err()
            .into_inner(),
        NegotiateSwapContractAddrErr::UnexpectedOtherAddr(unknown.to_vec().into())
    );
}

#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn test_send_contract_calls_recoverable_tx() {
    let priv_key = [
        3, 98, 177, 3, 108, 39, 234, 144, 131, 178, 103, 103, 127, 80, 230, 166, 53, 68, 147, 215, 42, 216, 144, 72,
        172, 110, 180, 13, 123, 179, 10, 49,
    ];
    let (_ctx, coin) = qrc20_coin_for_test(&priv_key, None);

    let tx = TransactionEnum::UtxoTx("010000000160fd74b5714172f285db2b36f0b391cd6883e7291441631c8b18f165b0a4635d020000006a47304402205d409e141111adbc4f185ae856997730de935ac30a0d2b1ccb5a6c4903db8171022024fc59bbcfdbba283556d7eeee4832167301dc8e8ad9739b7865f67b9676b226012103693bff1b39e8b5a306810023c29b95397eb395530b106b1820ea235fd81d9ce9ffffffff020000000000000000625403a08601012844a9059cbb000000000000000000000000ca1e04745e8ca0c60d8c5881531d51bec470743f00000000000000000000000000000000000000000000000000000000000f424014d362e096e873eb7907e205fadc6175c6fec7bc44c200ada205000000001976a9149e032d4b0090a11dc40fe6c47601499a35d55fbb88acfe967d5f".into());

    let fee_addr = hex::decode("03bc2c7ba671bae4a6fc835244c9762b41647b9827d4780a89a949b984a8ddcc05").unwrap();
    let to_address = coin.contract_address_from_raw_pubkey(&fee_addr).unwrap();
    let amount = BigDecimal::try_from(0.2).unwrap();
    let amount = wei_from_big_decimal(&amount, coin.utxo.decimals).unwrap();
    let mut transfer_output = coin
        .transfer_output(to_address, amount, QRC20_GAS_LIMIT_DEFAULT, QRC20_GAS_PRICE_DEFAULT)
        .unwrap();

    // break the transfer output
    transfer_output.value = 777;
    transfer_output.gas_limit = 777;
    transfer_output.gas_price = 777;

    let tx_err = block_on(coin.send_contract_calls(vec![transfer_output])).unwrap_err();

    // The error variant should equal to `TxRecoverable`
    assert_eq!(
        discriminant(&tx_err),
        discriminant(&TransactionErr::TxRecoverable(TransactionEnum::from(tx), String::new()))
    );
}

/// ch.57 T10 for the QRC20 layer (R57.7A.6): minimum trading volume is exactly 10^-decimals, minimum
/// transaction amount exactly zero, including a decimals value (24) for which `10u64.pow` would overflow.
#[test]
#[cfg_attr(not(feature = "live-network-tests"), ignore = "needs public servers")]
fn t10_qrc20_min_trading_vol_is_one_smallest_unit() {
    let priv_key = [1u8; 32];
    for decimals in [18u8, 8, 6, 24] {
        let (_ctx, coin) = qrc20_coin_for_test_with_decimals(&priv_key, None, decimals);
        assert_eq!(coin.utxo.decimals, decimals);
        let mut denom = mm2_number::BigInt::from(1);
        for _ in 0..decimals {
            denom *= 10;
        }
        assert_eq!(
            coin.min_trading_vol(),
            MmNumber::from(mm2_number::BigRational::new(1.into(), denom)),
            "decimals {decimals}"
        );
        assert_eq!(coin.min_tx_amount(), BigDecimal::from(0), "decimals {decimals}");
        if decimals == 8 {
            // The baseline integer-division formula yields 10^-2 for eight decimals.
            assert_ne!(coin.min_trading_vol(), MmNumber::from((1, 100)));
        }
    }
}

// ─── CRD ch.51 R72A: the swap contract's `bytes20` slot carries the value derived from the shared secret hash ───
//
// The literals were computed outside the code under test: `R72A_SHARED_HASH_32` is SHA-256 of 32 bytes of 0x42,
// `R72A_DERIVED_20` is RIPEMD-160 of those 32 hash bytes, and `R72A_SWAP_ID_32` is SHA-256 of the little-endian
// `u32` time lock 1_800_000_000 followed by `R72A_SHARED_HASH_32`. `R72A_EXTRACT_HASH_32` is SHA-256 of 32 bytes
// of 0x01, the secret of `test_extract_secret`, and its RIPEMD-160 is the `dhash160` of that secret.

const R72A_SHARED_HASH_32: &str = "425ed4e4a36b30ea21b90e21c712c649e8214c29b7eaf68089d1039c6e55384c";
const R72A_DERIVED_20: &str = "8739f40ec4dbf569dcb38134c6e7310908566981";
const R72A_SWAP_ID_32: &str = "7ab1069172a6ee74f38e0a0e76274430d5b34fa692a12db07ac75fe9003f1104";
const R72A_EXTRACT_HASH_32: &str = "72cd6e8422c407fb6d098690f1130b7ded7ec2f7f5e1d30bd9d521f015363793";
const R72A_TIME_LOCK: u32 = 1_800_000_000;

/// The token these tests use, built over a scripted loopback Electrum server instead of a public one: none of them
/// asks a server for anything after the build (the conf has `decimals`), so the stub only has to accept the
/// connection and answer the tip. The stub is returned to keep the server alive for the length of the test.
fn r72a_qrc20_coin() -> (Qrc20Coin, StubServer) {
    // priv_key of qXxsj5RtciAby9T7m98AgAATL4zTi4UwDG
    let priv_key = [
        3, 98, 177, 3, 108, 39, 234, 144, 131, 178, 103, 103, 127, 80, 230, 166, 53, 68, 147, 215, 42, 216, 144, 72,
        172, 110, 180, 13, 123, 179, 10, 49,
    ];
    let server = block_on(StubServer::start(StubBehavior::Answer));
    server.set_result("blockchain.headers.subscribe", json!({"height": 777, "hex": "00"}));
    let servers = json!([{ "url": server.addr() }]);
    (qrc20_coin_for_test_on_servers(&priv_key, None, 8, servers).1, server)
}

/// The `erc20Payment` call bytes for `secret_hash`, and the arguments decoded from them.
fn r72a_payment_call(coin: &Qrc20Coin, secret_hash: &[u8]) -> Qrc20AbiResult<(Vec<u8>, Vec<Token>)> {
    let swap_id = qrc20_swap_id(R72A_TIME_LOCK, secret_hash);
    let bytes = coin.erc20_payment_call_bytes(
        swap_id,
        U256::from(1000u64),
        R72A_TIME_LOCK,
        secret_hash,
        H160::default(),
    )?;
    let function = eth::SWAP_CONTRACT.function("erc20Payment").unwrap();
    let decoded = function.decode_input(&bytes[4..]).unwrap();
    Ok((bytes, decoded))
}

#[test]
fn r72a_qrc20_payment_embeds_the_derived_value_for_a_32_byte_secret_hash() {
    let (coin, _server) = r72a_qrc20_coin();
    let shared = hex::decode(R72A_SHARED_HASH_32).unwrap();
    let (_bytes, args) = r72a_payment_call(&coin, &shared).unwrap();
    assert_eq!(args[4], Token::FixedBytes(hex::decode(R72A_DERIVED_20).unwrap()));
}

#[test]
fn r72a_qrc20_payment_keeps_a_20_byte_secret_hash_unchanged() {
    let (coin, _server) = r72a_qrc20_coin();
    let narrow = vec![0x5au8; 20];
    let (bytes, args) = r72a_payment_call(&coin, &narrow).unwrap();
    assert_eq!(args[4], Token::FixedBytes(narrow.clone()));
    // Byte for byte what the call carried before the derivation existed: the raw value in the slot.
    let swap_id = qrc20_swap_id(R72A_TIME_LOCK, &narrow);
    let expected = eth::SWAP_CONTRACT
        .function("erc20Payment")
        .unwrap()
        .encode_input(&[
            Token::FixedBytes(swap_id),
            Token::Uint(U256::from(1000u64)),
            Token::Address(coin.contract_address),
            Token::Address(H160::default()),
            Token::FixedBytes(narrow),
            Token::Uint(U256::from(R72A_TIME_LOCK)),
        ])
        .unwrap();
    assert_eq!(bytes, expected);
}

#[test]
fn r72a_qrc20_payment_with_a_wrongly_sized_secret_hash_is_not_built() {
    let (coin, _server) = r72a_qrc20_coin();
    for len in [0usize, 19, 21, 33] {
        let err = r72a_payment_call(&coin, &vec![0u8; len]).unwrap_err();
        match err.get_inner() {
            Qrc20AbiError::InvalidParams(text) => {
                assert!(
                    text.contains(&format!("got {}", len)),
                    "unexpected error text: {}",
                    text
                )
            },
            _ => panic!("a wrongly sized secret hash must be refused as invalid params"),
        }
    }
}

#[test]
fn r72a_qrc20_swap_id_is_computed_over_the_shared_value() {
    let shared = hex::decode(R72A_SHARED_HASH_32).unwrap();
    assert_eq!(hex::encode(qrc20_swap_id(R72A_TIME_LOCK, &shared)), R72A_SWAP_ID_32);
}

#[test]
fn r72a_qrc20_validation_accepts_the_derived_value_for_a_32_byte_secret_hash() {
    let shared = hex::decode(R72A_SHARED_HASH_32).unwrap();
    let slot = Token::FixedBytes(hex::decode(R72A_DERIVED_20).unwrap());
    eth::check_payment_secret_hash_arg(&slot, &shared).unwrap();
}

#[test]
fn r72a_qrc20_validation_refuses_the_raw_leading_bytes_and_names_the_derived_value() {
    let shared = hex::decode(R72A_SHARED_HASH_32).unwrap();
    let slot = Token::FixedBytes(shared[..20].to_vec());
    let err = eth::check_payment_secret_hash_arg(&slot, &shared).unwrap_err();
    assert!(err.contains("secret_hash arg"), "unexpected error text: {}", err);
    assert!(err.contains("is invalid"), "unexpected error text: {}", err);
    let expected = format!(
        "expected {:?}",
        Token::FixedBytes(hex::decode(R72A_DERIVED_20).unwrap())
    );
    assert!(err.contains(&expected), "unexpected error text: {}", err);
}

#[test]
fn r72a_qrc20_validation_of_a_20_byte_secret_hash_is_unchanged() {
    let narrow = vec![0x5au8; 20];
    eth::check_payment_secret_hash_arg(&Token::FixedBytes(narrow.clone()), &narrow).unwrap();
    let err = eth::check_payment_secret_hash_arg(&Token::FixedBytes(vec![0x5bu8; 20]), &narrow).unwrap_err();
    assert!(err.contains("is invalid"), "unexpected error text: {}", err);
}

#[test]
fn r72a_qrc20_extract_secret_accepts_a_32_byte_secret_hash() {
    let (coin, _server) = r72a_qrc20_coin();
    // The spend of `test_extract_secret`: its secret is 32 bytes of 0x01, whose SHA-256 is the 32-byte shared value.
    let shared = hex::decode(R72A_EXTRACT_HASH_32).unwrap();
    let tx_hex = hex::decode("01000000033f56ecafafc8602fde083ba868d1192d6649b8433e42e1a2d79ba007ea4f7abb010000006b48304502210093404e90e40d22730013035d31c404c875646dcf2fad9aa298348558b6d65ba60220297d045eac5617c1a3eddb71d4bca9772841afa3c4c9d6c68d8d2d42ee6de3950121022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1affffffff9cac7fe90d597922a1d92e05306c2215628e7ea6d5b855bfb4289c2944f4c73a030000006b483045022100b987da58c2c0c40ce5b6ef2a59e8124ed4ef7a8b3e60c7fb631139280019bc93022069649bcde6fe4dd5df9462a1fcae40598488d6af8c324cd083f5c08afd9568be0121022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1affffffff70b9870f2b0c65d220a839acecebf80f5b44c3ca4c982fa2fdc5552c037f5610010000006a473044022071b34dd3ebb72d29ca24f3fa0fc96571c815668d3b185dd45cc46a7222b6843f02206c39c030e618d411d4124f7b3e7ca1dd5436775bd8083a85712d123d933a51300121022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1affffffff020000000000000000c35403a0860101284ca402ed292b806a1835a1b514ad643f2acdb5c8db6b6a9714accff3275ea0d79a3f23be8fd00000000000000000000000000000000000000000000000000000000001312d000101010101010101010101010101010101010101010101010101010101010101000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc440000000000000000000000009e032d4b0090a11dc40fe6c47601499a35d55fbb14ba8b71f3544b93e2f681f996da519a98ace0107ac2c02288d4010000001976a914783cf0be521101942da509846ea476e683aad83288ac0f047f5f").unwrap();
    assert_eq!(coin.extract_secret(&shared, &tx_hex).unwrap(), vec![1u8; 32]);
}

#[test]
fn r72a_qrc20_extract_secret_refuses_a_wrongly_sized_secret_hash() {
    let (coin, _server) = r72a_qrc20_coin();
    let tx_hex = hex::decode("01000000033f56ecafafc8602fde083ba868d1192d6649b8433e42e1a2d79ba007ea4f7abb010000006b48304502210093404e90e40d22730013035d31c404c875646dcf2fad9aa298348558b6d65ba60220297d045eac5617c1a3eddb71d4bca9772841afa3c4c9d6c68d8d2d42ee6de3950121022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1affffffff9cac7fe90d597922a1d92e05306c2215628e7ea6d5b855bfb4289c2944f4c73a030000006b483045022100b987da58c2c0c40ce5b6ef2a59e8124ed4ef7a8b3e60c7fb631139280019bc93022069649bcde6fe4dd5df9462a1fcae40598488d6af8c324cd083f5c08afd9568be0121022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1affffffff70b9870f2b0c65d220a839acecebf80f5b44c3ca4c982fa2fdc5552c037f5610010000006a473044022071b34dd3ebb72d29ca24f3fa0fc96571c815668d3b185dd45cc46a7222b6843f02206c39c030e618d411d4124f7b3e7ca1dd5436775bd8083a85712d123d933a51300121022b00078841f37b5d30a6a1defb82b3af4d4e2d24dd4204d41f0c9ce1e875de1affffffff020000000000000000c35403a0860101284ca402ed292b806a1835a1b514ad643f2acdb5c8db6b6a9714accff3275ea0d79a3f23be8fd00000000000000000000000000000000000000000000000000000000001312d000101010101010101010101010101010101010101010101010101010101010101000000000000000000000000d362e096e873eb7907e205fadc6175c6fec7bc440000000000000000000000009e032d4b0090a11dc40fe6c47601499a35d55fbb14ba8b71f3544b93e2f681f996da519a98ace0107ac2c02288d4010000001976a914783cf0be521101942da509846ea476e683aad83288ac0f047f5f").unwrap();
    let err = coin.extract_secret(&[0u8; 33], &tx_hex).unwrap_err();
    assert!(err.contains("got 33"), "unexpected error text: {}", err);
}

// ---- CRD ch.51 §51.6E R89: a found spend or refund is bound to its contract call ----

use super::swap::{bound_swap_event_output, holds_swap_call, ExpectedSwapEvent};

const R89_SWAP_ID: [u8; 32] = [7; 32];
const R89_SECRET: [u8; 32] = [1; 32];

fn r89_swap_contract() -> H160 { H160::from([0xba; 20]) }

fn r89_other_contract() -> H160 { H160::from([0xcc; 20]) }

fn r89_secret_hash() -> Vec<u8> { dhash160(&R89_SECRET).to_vec() }

/// A transaction with one output per call.
fn r89_tx(calls: Vec<ContractCallOutput>) -> UtxoTx {
    let mut tx = UtxoTx::default();
    tx.outputs = calls.into_iter().map(TransactionOutput::from).collect();
    tx
}

fn r89_spend_call(coin: &Qrc20Coin, contract: &H160, swap_id: &[u8], secret: &[u8]) -> ContractCallOutput {
    coin.receiver_spend_output(
        contract,
        swap_id.to_vec(),
        U256::from(1000u64),
        secret.to_vec(),
        H160::from([0x11; 20]),
    )
    .unwrap()
}

fn r89_refund_call(coin: &Qrc20Coin, contract: &H160, swap_id: &[u8]) -> ContractCallOutput {
    coin.sender_refund_output(
        contract,
        swap_id.to_vec(),
        U256::from(1000u64),
        r89_secret_hash(),
        H160::from([0x22; 20]),
    )
    .unwrap()
}

fn r89_log(topic: &str, emitter: &H160, data: &[u8]) -> LogEntry {
    LogEntry {
        address: format!("{:x}", emitter),
        topics: vec![topic.to_owned()],
        data: hex::encode(data),
    }
}

/// The data of a `ReceiverSpent` event: the swap id and the secret.
fn r89_spent_data(swap_id: &[u8]) -> Vec<u8> { [swap_id, &R89_SECRET[..]].concat() }

fn r89_receipt(output_index: u64, excepted: &str, log: Vec<LogEntry>) -> TxReceipt {
    TxReceipt {
        block_hash: H256Json::default(),
        block_number: 1,
        transaction_hash: H256Json::default(),
        transaction_index: 1,
        output_index,
        from: "22".repeat(20),
        to: None,
        cumulative_gas_used: 0,
        gas_used: 0,
        contract_address: None,
        log,
        excepted: Some(excepted.to_owned()),
        excepted_message: None,
    }
}

fn r89_spent_log(emitter: &H160, swap_id: &[u8]) -> LogEntry {
    r89_log(QRC20_RECEIVER_SPENT_TOPIC, emitter, &r89_spent_data(swap_id))
}

fn r89_expected_spend(secret_hash: &[u8]) -> ExpectedSwapEvent<'_> { ExpectedSwapEvent::ReceiverSpent { secret_hash } }

#[test]
fn r89_spend_with_a_completed_call_and_its_own_event_is_found() {
    let (coin, _server) = r72a_qrc20_coin();
    let hash = r89_secret_hash();
    let tx = r89_tx(vec![r89_spend_call(
        &coin,
        &r89_swap_contract(),
        &R89_SWAP_ID,
        &R89_SECRET,
    )]);
    let receipts = [r89_receipt(0, "None", vec![r89_spent_log(
        &r89_swap_contract(),
        &R89_SWAP_ID,
    )])];
    let found = bound_swap_event_output(
        &tx,
        &receipts,
        &r89_expected_spend(&hash),
        &R89_SWAP_ID,
        &r89_swap_contract(),
    );
    assert_eq!(found, Ok(0));
}

#[test]
fn r89_spend_whose_matched_output_is_excepted_is_skipped() {
    let (coin, _server) = r72a_qrc20_coin();
    let hash = r89_secret_hash();
    let tx = r89_tx(vec![r89_spend_call(
        &coin,
        &r89_swap_contract(),
        &R89_SWAP_ID,
        &R89_SECRET,
    )]);
    let receipts = [r89_receipt(0, "Revert", vec![r89_spent_log(
        &r89_swap_contract(),
        &R89_SWAP_ID,
    )])];
    let err = bound_swap_event_output(
        &tx,
        &receipts,
        &r89_expected_spend(&hash),
        &R89_SWAP_ID,
        &r89_swap_contract(),
    )
    .unwrap_err();
    assert!(err.contains("Revert"), "unexpected error text: {}", err);
}

#[test]
fn r89_spend_whose_event_is_in_the_receipt_of_another_output_is_skipped() {
    let (coin, _server) = r72a_qrc20_coin();
    let hash = r89_secret_hash();
    // output 0 holds the matched call, output 1 holds another call; the event is in the receipt of output 1.
    let tx = r89_tx(vec![
        r89_spend_call(&coin, &r89_swap_contract(), &R89_SWAP_ID, &R89_SECRET),
        r89_refund_call(&coin, &r89_swap_contract(), &[9; 32]),
    ]);
    let receipts = [
        r89_receipt(0, "None", vec![]),
        r89_receipt(1, "None", vec![r89_spent_log(&r89_swap_contract(), &R89_SWAP_ID)]),
    ];
    let err = bound_swap_event_output(
        &tx,
        &receipts,
        &r89_expected_spend(&hash),
        &R89_SWAP_ID,
        &r89_swap_contract(),
    )
    .unwrap_err();
    assert!(err.contains("holds no event"), "unexpected error text: {}", err);
}

#[test]
fn r89_spend_whose_event_is_emitted_by_another_address_is_skipped() {
    let (coin, _server) = r72a_qrc20_coin();
    let hash = r89_secret_hash();
    let tx = r89_tx(vec![r89_spend_call(
        &coin,
        &r89_swap_contract(),
        &R89_SWAP_ID,
        &R89_SECRET,
    )]);
    let receipts = [r89_receipt(0, "None", vec![r89_spent_log(
        &r89_other_contract(),
        &R89_SWAP_ID,
    )])];
    let err = bound_swap_event_output(
        &tx,
        &receipts,
        &r89_expected_spend(&hash),
        &R89_SWAP_ID,
        &r89_swap_contract(),
    )
    .unwrap_err();
    assert!(err.contains("holds no event"), "unexpected error text: {}", err);
}

#[test]
fn r89_spend_call_to_another_contract_is_skipped() {
    let (coin, _server) = r72a_qrc20_coin();
    let hash = r89_secret_hash();
    let tx = r89_tx(vec![r89_spend_call(
        &coin,
        &r89_other_contract(),
        &R89_SWAP_ID,
        &R89_SECRET,
    )]);
    let receipts = [r89_receipt(0, "None", vec![r89_spent_log(
        &r89_swap_contract(),
        &R89_SWAP_ID,
    )])];
    let err = bound_swap_event_output(
        &tx,
        &receipts,
        &r89_expected_spend(&hash),
        &R89_SWAP_ID,
        &r89_swap_contract(),
    )
    .unwrap_err();
    assert!(
        err.contains("expected the swap contract"),
        "unexpected error text: {}",
        err
    );
}

#[test]
fn r89_spend_whose_event_data_carries_another_swap_id_is_skipped() {
    let (coin, _server) = r72a_qrc20_coin();
    let hash = r89_secret_hash();
    let tx = r89_tx(vec![r89_spend_call(
        &coin,
        &r89_swap_contract(),
        &R89_SWAP_ID,
        &R89_SECRET,
    )]);
    let receipts = [r89_receipt(0, "None", vec![r89_spent_log(
        &r89_swap_contract(),
        &[8; 32],
    )])];
    let err = bound_swap_event_output(
        &tx,
        &receipts,
        &r89_expected_spend(&hash),
        &R89_SWAP_ID,
        &r89_swap_contract(),
    )
    .unwrap_err();
    assert!(err.contains("holds no event"), "unexpected error text: {}", err);
}

#[test]
fn r89_spend_event_with_more_than_one_topic_is_skipped() {
    let (coin, _server) = r72a_qrc20_coin();
    let hash = r89_secret_hash();
    let tx = r89_tx(vec![r89_spend_call(
        &coin,
        &r89_swap_contract(),
        &R89_SWAP_ID,
        &R89_SECRET,
    )]);
    let mut log = r89_spent_log(&r89_swap_contract(), &R89_SWAP_ID);
    log.topics.push("00".repeat(32));
    let receipts = [r89_receipt(0, "None", vec![log])];
    assert!(bound_swap_event_output(
        &tx,
        &receipts,
        &r89_expected_spend(&hash),
        &R89_SWAP_ID,
        &r89_swap_contract()
    )
    .is_err());
}

#[test]
fn r89_with_two_matching_outputs_the_first_that_passes_is_taken() {
    let (coin, _server) = r72a_qrc20_coin();
    let hash = r89_secret_hash();
    // output 0 calls another contract, output 1 is good.
    let tx = r89_tx(vec![
        r89_spend_call(&coin, &r89_other_contract(), &R89_SWAP_ID, &R89_SECRET),
        r89_spend_call(&coin, &r89_swap_contract(), &R89_SWAP_ID, &R89_SECRET),
    ]);
    let receipts = [
        r89_receipt(0, "None", vec![r89_spent_log(&r89_swap_contract(), &R89_SWAP_ID)]),
        r89_receipt(1, "None", vec![r89_spent_log(&r89_swap_contract(), &R89_SWAP_ID)]),
    ];
    let found = bound_swap_event_output(
        &tx,
        &receipts,
        &r89_expected_spend(&hash),
        &R89_SWAP_ID,
        &r89_swap_contract(),
    );
    assert_eq!(found, Ok(1));
}

#[test]
fn r89_spend_with_a_secret_of_another_hash_is_not_the_swap_call() {
    let (coin, _server) = r72a_qrc20_coin();
    let hash = r89_secret_hash();
    let tx = r89_tx(vec![r89_spend_call(
        &coin,
        &r89_swap_contract(),
        &R89_SWAP_ID,
        &[2; 32],
    )]);
    let receipts = [r89_receipt(0, "None", vec![r89_spent_log(
        &r89_swap_contract(),
        &R89_SWAP_ID,
    )])];
    assert!(bound_swap_event_output(
        &tx,
        &receipts,
        &r89_expected_spend(&hash),
        &R89_SWAP_ID,
        &r89_swap_contract()
    )
    .is_err());
}

#[test]
fn r89_refund_with_a_completed_call_and_its_own_event_is_found() {
    let (coin, _server) = r72a_qrc20_coin();
    let tx = r89_tx(vec![r89_refund_call(&coin, &r89_swap_contract(), &R89_SWAP_ID)]);
    let log = r89_log(QRC20_SENDER_REFUNDED_TOPIC, &r89_swap_contract(), &R89_SWAP_ID);
    let receipts = [r89_receipt(0, "None", vec![log])];
    let found = bound_swap_event_output(
        &tx,
        &receipts,
        &ExpectedSwapEvent::SenderRefunded,
        &R89_SWAP_ID,
        &r89_swap_contract(),
    );
    assert_eq!(found, Ok(0));
}

#[test]
fn r89_refund_whose_event_is_emitted_by_another_address_or_is_excepted_is_skipped() {
    let (coin, _server) = r72a_qrc20_coin();
    let tx = r89_tx(vec![r89_refund_call(&coin, &r89_swap_contract(), &R89_SWAP_ID)]);
    let foreign = r89_log(QRC20_SENDER_REFUNDED_TOPIC, &r89_other_contract(), &R89_SWAP_ID);
    let own = r89_log(QRC20_SENDER_REFUNDED_TOPIC, &r89_swap_contract(), &R89_SWAP_ID);
    for receipt in [
        r89_receipt(0, "None", vec![foreign]),
        r89_receipt(0, "OutOfGas", vec![own]),
    ] {
        assert!(bound_swap_event_output(
            &tx,
            &[receipt],
            &ExpectedSwapEvent::SenderRefunded,
            &R89_SWAP_ID,
            &r89_swap_contract()
        )
        .is_err());
    }
}

#[test]
fn r89_refund_whose_event_data_carries_another_swap_id_is_skipped() {
    let (coin, _server) = r72a_qrc20_coin();
    let tx = r89_tx(vec![r89_refund_call(&coin, &r89_swap_contract(), &R89_SWAP_ID)]);
    let log = r89_log(QRC20_SENDER_REFUNDED_TOPIC, &r89_swap_contract(), &[8; 32]);
    let receipts = [r89_receipt(0, "None", vec![log])];
    let err = bound_swap_event_output(
        &tx,
        &receipts,
        &ExpectedSwapEvent::SenderRefunded,
        &R89_SWAP_ID,
        &r89_swap_contract(),
    )
    .unwrap_err();
    assert!(err.contains("holds no event"), "unexpected error text: {}", err);
}

#[test]
fn r89_precheck_finds_the_swap_call_without_receipts() {
    let (coin, _server) = r72a_qrc20_coin();
    let hash = r89_secret_hash();
    let spend = r89_tx(vec![r89_spend_call(
        &coin,
        &r89_swap_contract(),
        &R89_SWAP_ID,
        &R89_SECRET,
    )]);
    assert!(holds_swap_call(&spend, &r89_expected_spend(&hash), &R89_SWAP_ID));
    // another swap id, a secret of another hash, a refund where a spend is expected, no outputs: no call of the swap
    assert!(!holds_swap_call(&spend, &r89_expected_spend(&hash), &[9; 32]));
    let wrong_secret = r89_tx(vec![r89_spend_call(
        &coin,
        &r89_swap_contract(),
        &R89_SWAP_ID,
        &[2; 32],
    )]);
    assert!(!holds_swap_call(
        &wrong_secret,
        &r89_expected_spend(&hash),
        &R89_SWAP_ID
    ));
    let refund = r89_tx(vec![r89_refund_call(&coin, &r89_swap_contract(), &R89_SWAP_ID)]);
    assert!(!holds_swap_call(&refund, &r89_expected_spend(&hash), &R89_SWAP_ID));
    assert!(holds_swap_call(
        &refund,
        &ExpectedSwapEvent::SenderRefunded,
        &R89_SWAP_ID
    ));
    assert!(!holds_swap_call(
        &UtxoTx::default(),
        &ExpectedSwapEvent::SenderRefunded,
        &R89_SWAP_ID
    ));
}

fn qrc20_refund_gate_answer(mtp: u32, locktime: u64) -> CanRefundHtlc {
    Qrc20Coin::get_current_mtp.mock_safe(move |_| MockResult::Return(Box::pin(futures::future::ok(mtp))));
    let (_ctx, mut coin) = qrc20_coin_for_test(&[1; 32], None);
    // The gate of a coin read through the operator's own daemon: one read, not agreed (CRD ch.51 R100 item 6). The
    // gate agreed between servers is covered in `qrc20_swap_evidence_tests`.
    Arc::get_mut(&mut coin.0).unwrap().utxo.swap_evidence = crate::SwapEvidencePolicy::OwnDaemon;
    block_on(coin.can_refund_htlc(locktime).compat()).unwrap()
}

#[test]
fn qrc20_refund_gate_waits_while_the_qtum_mtp_is_below_the_lock_time() {
    let locktime = now_ms() / 1000 - 7200;
    let answer = qrc20_refund_gate_answer((locktime - 10) as u32, locktime);
    assert!(matches!(answer, CanRefundHtlc::HaveToWait(11)));
}

#[test]
fn qrc20_refund_gate_opens_when_the_qtum_mtp_is_past_the_lock_time() {
    let locktime = now_ms() / 1000 - 7200;
    let answer = qrc20_refund_gate_answer((locktime + 10) as u32, locktime);
    assert!(matches!(answer, CanRefundHtlc::CanRefundNow));
}

/// A QRC20 token's sends are QTUM transactions: its builder takes the limit of unconfirmed transactions in one chain
/// from the platform's entry, not from its own.
#[test]
fn a_token_takes_the_unconfirmed_chain_limit_of_its_platform() {
    let ctx = MmCtxBuilder::new()
        .with_conf(json!({"coins": [{"coin": "QTUM", "unconfirmed_chain_limit": 7}]}))
        .into_mm_arc();
    let conf = json!({"coin": "QRC20", "unconfirmed_chain_limit": 40});
    let params = Qrc20ActivationParams::from_legacy_req(&json!({
        "method": "electrum",
        "servers": [{"url": "electrum.example:10001"}],
        "swap_contract_address": "0xba8b71f3544b93e2f681f996da519a98ace0107a",
    }))
    .unwrap();
    let builder = |platform: &str| {
        qrc20_helpers::Qrc20CoinBuilder::new(
            &ctx,
            "QRC20",
            &conf,
            &params,
            &[1; 32],
            platform.to_owned(),
            H160::default(),
        )
        .chain_limit_conf()
        .unwrap()
    };
    assert_eq!(builder("QTUM")["unconfirmed_chain_limit"], 7);
    assert!(
        builder("tQTUM").is_null(),
        "a platform without an entry: the limit is the default"
    );
}

/// The record a token shares belongs to its platform's chain: the token's builder gives it the header read policy of
/// the platform's entry, which the token's own entry need not match (CRD ch.38 R38.5B.10 item 5). With no entry for
/// the platform, the token's own entry is the one description of that chain.
#[test]
fn a_token_gives_its_shared_record_the_header_read_policy_of_its_platform() {
    use crate::utxo::header_layout_fallback::HeaderReadPolicy;
    use crate::utxo::utxo_builder::UtxoConfBuilder;
    use chain::header_layouts;

    let ctx = MmCtxBuilder::new()
        .with_conf(json!({"coins": [
            {"coin": "QTUM", "protocol": {"type": "QTUM", "chain_variant": "QTUM"}},
            {"coin": "pQTUM", "protocol": {"type": "QTUM", "header_layout": "riecoin"}},
            {"coin": "bQTUM", "protocol": {"type": "QTUM", "header_layout": "no-such-layout"}},
            {"coin": "vQTUM", "protocol": {"type": "QTUM", "chain_variant": "NOPE"}},
        ]}))
        .into_mm_arc();
    // The token's entry has neither key: the Qtum reader by its protocol type, and the family BTC, which the default
    // switch lets fall back.
    let conf = json!({"coin": "QRC20", "protocol": {"type": "QRC20", "protocol_data": {"platform": "QTUM"}}});
    let params = Qrc20ActivationParams::from_legacy_req(&json!({
        "method": "electrum",
        "servers": [{"url": "electrum.example:10001"}],
        "swap_contract_address": "0xba8b71f3544b93e2f681f996da519a98ace0107a",
    }))
    .unwrap();
    let own = UtxoConfBuilder::new(&conf, &params.utxo_params, "QRC20")
        .build()
        .unwrap();
    let token_policy = HeaderReadPolicy::for_conf(&own);
    assert_eq!(token_policy.layout(), header_layouts::QTUM);
    assert!(token_policy.falls_back());

    let policy = |platform: &str| {
        qrc20_helpers::Qrc20CoinBuilder::new(
            &ctx,
            "QRC20",
            &conf,
            &params,
            &[1; 32],
            platform.to_owned(),
            H160::default(),
        )
        .spent_record_read_policy(&own)
        .unwrap()
    };
    // The platform's family is QTUM, outside the default switch: the same reader, but no fallback.
    let qtum = policy("QTUM");
    assert_eq!(qtum.layout(), header_layouts::QTUM);
    assert!(!qtum.falls_back(), "the platform's policy, not the token's");
    // A platform entry that pins a layout: that layout.
    let pinned = policy("pQTUM");
    assert_eq!(pinned.layout(), header_layouts::RIECOIN);
    assert!(!pinned.falls_back());
    // A platform without an entry: the token's own.
    let unlisted = policy("tQTUM");
    assert_eq!(unlisted.layout(), header_layouts::QTUM);
    assert!(unlisted.falls_back());
    // A platform entry with an invalid header key: the token's own, and the token's build does not fail.
    for invalid in ["bQTUM", "vQTUM"] {
        let entry = crate::coin_conf(&ctx, invalid);
        assert!(
            UtxoConfBuilder::new(&entry, &params.utxo_params, invalid)
                .header_read_policy()
                .is_err(),
            "{invalid}: the platform's header keys are invalid"
        );
        let fallen_back = policy(invalid);
        assert_eq!(fallen_back.layout(), header_layouts::QTUM, "{invalid}");
        assert!(fallen_back.falls_back(), "{invalid}");
    }
}
