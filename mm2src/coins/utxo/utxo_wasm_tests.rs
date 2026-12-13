use super::rpc_clients::{ElectrumClient, ElectrumClientImpl, ElectrumProtocol};
use super::*;
use crate::utxo::rpc_clients::UtxoRpcClientOps;
use crate::utxo::utxo_common_tests;
use common::executor::Timer;
use serialization::deserialize;
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_browser);

const TEST_COIN_NAME: &'static str = "DOC";

pub async fn electrum_client_for_test(servers: &[&str]) -> ElectrumClient {
    let client = ElectrumClientImpl::new(TEST_COIN_NAME.into(), Default::default());
    for server in servers {
        client
            .add_server(&ElectrumRpcRequest {
                url: server.to_string(),
                protocol: ElectrumProtocol::WSS,
                disable_cert_verification: false,
                spki_sha256: None,
                timeout_sec: None,
            })
            .expect("!add_server");
    }
    let client = Arc::new(client);
    client.start_pool(false);

    let mut attempts = 0;
    while !client.is_connected().await {
        if attempts >= 10 {
            panic!("Failed to connect to at least 1 of {:?} in 5 seconds.", servers);
        }

        Timer::sleep(0.5).await;
        attempts += 1;
    }

    ElectrumClient(client)
}

#[wasm_bindgen_test]
async fn test_electrum_rpc_client() {
    let client = electrum_client_for_test(&["doc.electrum1.cipig.net:30020", "doc.electrum2.cipig.net:30020"]).await;

    let tx_hash: H256Json = hex::decode("0a0fda88364b960000f445351fe7678317a1e0c80584de0413377ede00ba696f")
        .unwrap()
        .as_slice()
        .into();
    let verbose_tx = client
        .get_verbose_transaction(&tx_hash)
        .compat()
        .await
        .expect("!get_verbose_transaction");
    let actual: UtxoTx = deserialize(verbose_tx.hex.as_slice()).unwrap();
    let expected = UtxoTx::from("0400008085202f8902358549fe3cf9a66bf61fb57bca1b3b49434a148a4dc29450b5eefe583f2f9ecf000000006a4730440220112aa3737672f8aa16a58426f5e7656ad13d21a219390c7a0b2e266ee6b216a8022008e9f9e94db91f069f831b0d40b7f75938122cddceaa25197146dfb00fe82599012102031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3ffffffff358549fe3cf9a66bf61fb57bca1b3b49434a148a4dc29450b5eefe583f2f9ecf010000006b483045022100d054464799246254b09f96333bf52537938abe31c24bacf41c9ef600b28155950220527ec33c4a5bef79dcabf97e38aa240fecdd14c96f698560b2f10ec2abc2e992012102031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3ffffffff0240420f00000000001976a91405aab5342166f8594baf17a7d9bef5d56744332788ac66418f00000000001976a91405aab5342166f8594baf17a7d9bef5d56744332788ac0e2aa85f000000000000000000000000000000");
    assert_eq!(actual, expected);
}

#[wasm_bindgen_test]
async fn test_electrum_display_balances() {
    let rpc_client =
        electrum_client_for_test(&["doc.electrum1.cipig.net:30020", "doc.electrum2.cipig.net:30020"]).await;
    utxo_common_tests::test_electrum_display_balances(&rpc_client).await;
}

/// CRD ch.38 T38.6.4.15 (e), browser build: no reason of a removal before any connection carries a source position or
/// the configured address.
#[wasm_bindgen_test]
fn t38_6_4_15_e_no_removal_reason_carries_a_source_position_in_a_browser() {
    use super::rpc_clients::electrum_rpc_client::server_spec;
    let entry = |url: &str, protocol: ElectrumProtocol, pin: Option<serde_json::Value>| ElectrumRpcRequest {
        url: url.to_owned(),
        protocol,
        disable_cert_verification: false,
        spki_sha256: pin,
        timeout_sec: None,
    };
    let cases = [
        (
            entry(
                "marker.example:443",
                ElectrumProtocol::WSS,
                Some(serde_json::json!("ab")),
            ),
            "spki_sha256 is not supported in a browser",
        ),
        (
            entry("marker example:443", ElectrumProtocol::WSS, None),
            "the address cannot be parsed",
        ),
        (
            entry("wss://marker.example:443", ElectrumProtocol::WSS, None),
            "There has not to be a scheme in the url. 'ws://' scheme is used by default. Consider using 'protocol: \
             \"WSS\"' in the electrum request to switch to the 'wss://' scheme.",
        ),
        (
            entry("marker.example:50002", ElectrumProtocol::SSL, None),
            "'TCP' and 'SSL' are not supported in a browser. Please use 'WS' or 'WSS' protocols",
        ),
        (
            entry("/marker", ElectrumProtocol::WS, None),
            "the address has no usable host",
        ),
    ];
    for (request, expected) in cases {
        let reason = server_spec(&request).err().expect("the server is refused");
        assert_eq!(reason, expected);
        assert!(!reason.contains("marker"), "{}", reason);
    }
}
