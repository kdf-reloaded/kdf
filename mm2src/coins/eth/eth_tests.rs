use super::*;
use crate::hd_wallet::HDAccountsMutex;
use crate::hd_wallet_storage::HDWalletCoinStorage;
use common::block_on;
use crypto::{Bip32DerPathOps, Bip44Chain, Bip44PathToAccount, Bip44PathToCoin, ChildNumber, CryptoCtx, DerivationPath,
             HDPathToCoin, KeyPairPolicy};
use mm2_core::mm_ctx::{MmArc, MmCtxBuilder};
use mocktopus::mocking::*;
use std::collections::BTreeMap;

/// Test-only DEX-fee destination pubkey, resolved through `mm2_net_config`
/// for the community netid. Replaces direct use of
/// `common::DEX_FEE_ADDR_RAW_PUBKEY` so test fixtures go through the same
/// per-netid registry as production code (LP-3F.A1).
fn test_dex_fee_addr_raw_pubkey() -> &'static [u8] {
    mm2_net_config::net_config_or_panic(8762).dex_fee_addr_raw_pubkey()
}

/// The gas price for the tests
const GAS_PRICE: u64 = 50_000_000_000;

/// The fee fields of a gas-limit estimation are fetched for it and never through `get_gas_price` (CRD ch.56 R6),
/// so a test that stubs the node's gas price stubs that fetch too.
fn mock_estimation_fee(gas_price: u64) {
    EthCoin::fresh_estimation_fee.mock_safe(move |_, _| {
        MockResult::Return(Box::new(futures01::future::ok(SwapFee::Legacy {
            gas_price: gas_price.into(),
        })))
    });
}
// `GAS_PRICE` increased by 3%
const GAS_PRICE_APPROXIMATION_ON_START_SWAP: u64 = 51_500_000_000;
// `GAS_PRICE` increased by 5%
const GAS_PRICE_APPROXIMATION_ON_ORDER_ISSUE: u64 = 52_500_000_000;
// `GAS_PRICE` increased by 7%
const GAS_PRICE_APPROXIMATION_ON_TRADE_PREIMAGE: u64 = 53_500_000_000;

fn check_sum(addr: &str, expected: &str) {
    let actual = checksum_address(addr);
    assert_eq!(expected, actual);
}

pub(super) fn eth_coin_for_test(
    coin_type: EthCoinType,
    urls: Vec<String>,
    fallback_swap_contract: Option<Address>,
) -> (MmArc, EthCoin) {
    // Reloaded has no default operating network: a node only runs on a compiled
    // netid (see docs/GLEEC_COMPATIBILITY.md). Tests therefore pick a supported
    // netid explicitly instead of relying on the inherited default of 0.
    eth_coin_for_test_with_netid(
        coin_type,
        urls,
        fallback_swap_contract,
        mm2_net_config::SUPPORTED_NETIDS[0],
    )
}

fn eth_coin_for_test_with_netid(
    coin_type: EthCoinType,
    urls: Vec<String>,
    fallback_swap_contract: Option<Address>,
    netid: u16,
) -> (MmArc, EthCoin) {
    eth_coin_for_test_with_netid_and_decimals(coin_type, urls, fallback_swap_contract, netid, 18)
}

fn eth_coin_for_test_with_netid_and_decimals(
    coin_type: EthCoinType,
    urls: Vec<String>,
    fallback_swap_contract: Option<Address>,
    netid: u16,
    decimals: u8,
) -> (MmArc, EthCoin) {
    let web3 = crate::eth::alloy_compat::build_provider(crate::node_url::listed_nodes("TEST", urls), vec![]).unwrap();
    let web3_instances = vec![Web3Instance::for_test("", web3.clone()).parity_for_test()];
    eth_coin_for_test_with_providers(coin_type, web3, web3_instances, fallback_swap_contract, netid, decimals)
}

/// The coin of the tests above over ready-made providers: `web3` is the failover provider every request goes
/// through, `web3_instances` are the single-node providers of nonce gathering and the signed broadcast.
pub(super) fn eth_coin_for_test_with_providers(
    coin_type: EthCoinType,
    web3: crate::eth::alloy_compat::KdfProvider,
    web3_instances: Vec<Web3Instance>,
    fallback_swap_contract: Option<Address>,
    netid: u16,
    decimals: u8,
) -> (MmArc, EthCoin) {
    let conf = json!({
        "netid": netid,
        "coins":[
           {"coin":"ETH","name":"ethereum","protocol":{"type":"ETH"},"rpcport":80,"mm2":1},
           {"coin":"JST","name":"jst","rpcport":80,"mm2":1,"protocol":{"type":"ERC20","protocol_data":{"platform":"ETH","contract_address":"0x2b294F029Fde858b2c62184e8390591755521d8E"}}}
        ]
    });
    let ctx = MmCtxBuilder::new().with_conf(conf.clone()).into_mm_arc();
    let ticker = match coin_type {
        EthCoinType::Eth => "ETH".to_string(),
        EthCoinType::Erc20 { .. } => "JST".to_string(),
        EthCoinType::Tron | EthCoinType::Trc20 { .. } => panic!("TRON not used in this test helper"),
    };
    let eth_coin = eth_coin_on_ctx(
        &ctx,
        &ticker,
        coin_type,
        web3,
        web3_instances,
        fallback_swap_contract,
        decimals,
    );
    (ctx, eth_coin)
}

/// The coin of [`eth_coin_for_test_with_providers`] on a context the caller made, under `ticker`, so that a platform
/// coin and its tokens can share one context and its coins file.
pub(super) fn eth_coin_on_ctx(
    ctx: &MmArc,
    ticker: &str,
    coin_type: EthCoinType,
    web3: crate::eth::alloy_compat::KdfProvider,
    web3_instances: Vec<Web3Instance>,
    fallback_swap_contract: Option<Address>,
    decimals: u8,
) -> EthCoin {
    let key_pair = KeyPair::from_secret_slice(
        &hex::decode("809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f").unwrap(),
    )
    .unwrap();
    // The times of the cached reads as the activation reads them: from the coin's own coins-file entry and, for a
    // token, its platform coin's, else from the node's configuration (CRD ch.35, status note of 2027-01-01 after
    // T35.78, item 8).
    let platform_conf = match &coin_type {
        EthCoinType::Erc20 { platform, .. } => Some(crate::coin_conf(ctx, platform)),
        _ => None,
    };
    let read_cache_times =
        ReadCacheTimes::from_confs_on_node(&crate::coin_conf(ctx, ticker), platform_conf.as_ref(), &ctx.conf).unwrap();
    let ticker = ticker.to_owned();
    let my_addr = key_pair.address();
    EthCoin(Arc::new(EthCoinImpl {
        swap_evidence: crate::SwapEvidencePolicy::NotAdopted,
        coin_type,
        decimals,
        gas_station_url: None,
        gas_station_decimals: ETH_GAS_STATION_DECIMALS,
        history_sync_state: Mutex::new(HistorySyncState::NotEnabled),
        gas_station_policy: GasStationPricePolicy::MeanAverageFast,
        my_address: my_addr,
        sign_message_prefix: Some(String::from("Ethereum Signed Message:\n")),
        signer: EthSigner::Local(key_pair),
        swap_contract_address: Address::from_slice(&hex::decode("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap()),
        fallback_swap_contract,
        ticker,
        web3_instances,
        web3,
        ctx: ctx.weak(),
        required_confirmations: 1.into(),
        tron_api: None,
        tron_gasfree: None,
        nft_swap_v2_contract: None,
        swap_gas_fee_policy: Mutex::new(SwapGasFeePolicy::default()),
        erc20_tokens_infos: Default::default(),
        custom_token: false,
        kept_send_looks: Default::default(),
        claim_fee_raise_cap: None,
        read_cache_times,
        chain_id: None,
        logs_block_range: DEFAULT_LOGS_BLOCK_RANGE,
        logs_window: Default::default(),
        derivation_method: DerivationMethod::Iguana(my_addr),
        swap_v2_contracts: None,
        gas_limit: EthGasLimit::default(),
        gas_limit_v2: EthGasLimitV2::default(),
        estimate_gas_mult: None,
        taker_fee_quote_at_limit: true,
    }))
}

fn eth_hd_coin_for_test(coin_type: EthCoinType) -> (MmArc, EthCoin, Address) {
    let web3 = crate::eth::alloy_compat::build_provider(
        crate::node_url::listed_nodes("TEST", vec!["http://dummy.dummy".into()]),
        vec![],
    )
    .unwrap();
    let web3_instances = vec![Web3Instance::for_test("", web3.clone()).parity_for_test()];
    eth_hd_coin_for_test_with_providers(coin_type, web3, web3_instances)
}

/// The HD coin of the tests above over ready-made providers, as [`eth_coin_for_test_with_providers`] takes them. The
/// coin's own address is address 0 of account 0 of the wallet; the address in the answer is address 1 of it.
pub(super) fn eth_hd_coin_for_test_with_providers(
    coin_type: EthCoinType,
    web3: crate::eth::alloy_compat::KdfProvider,
    web3_instances: Vec<Web3Instance>,
) -> (MmArc, EthCoin, Address) {
    const TEST_MNEMONIC: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    let conf = json!({
        "enable_hd": true,
        "netid": mm2_net_config::SUPPORTED_NETIDS[0],
        "coins":[
           {"coin":"ETH","name":"ethereum","protocol":{"type":"ETH"},"rpcport":80,"mm2":1},
           {"coin":"JST","name":"jst","rpcport":80,"mm2":1,"protocol":{"type":"ERC20","protocol_data":{"platform":"ETH","contract_address":"0x2b294F029Fde858b2c62184e8390591755521d8E"}}}
        ]
    });
    let ctx = MmCtxBuilder::new().with_conf(conf).into_mm_arc();
    let crypto_ctx = CryptoCtx::init_with_global_hd_account(ctx.clone(), TEST_MNEMONIC).unwrap();
    let global_hd = match crypto_ctx.key_pair_policy() {
        KeyPairPolicy::GlobalHDAccount(global_hd) => global_hd.clone(),
        KeyPairPolicy::Iguana => panic!("expected global-HD test context"),
    };

    let derivation_path = Bip44PathToCoin::from_str("m/44'/60'").unwrap();
    let account_derivation_path: Bip44PathToAccount =
        derivation_path.derive(ChildNumber::new(0, true).unwrap()).unwrap();
    let extended_pubkey = global_hd
        .derive_account_extended_pubkey(&account_derivation_path.to_derivation_path())
        .unwrap();
    let account = eth_hd_wallet::EthHDAccount {
        account_id: 0,
        extended_pubkey,
        account_derivation_path,
        external_addresses_number: 2,
    };
    let mut accounts = BTreeMap::new();
    accounts.insert(0, account);

    let mut activated_path = DerivationPath::from_str("m/44'/60'/0'").unwrap();
    activated_path.push(Bip44Chain::External.to_child_number());
    activated_path.push(ChildNumber::from(0));
    let activated_secret = global_hd.derive_secp256k1_secret(&activated_path).unwrap();
    let activated_key = KeyPair::from_secret_slice(activated_secret.as_slice()).unwrap();
    let my_addr = activated_key.address();

    let mut selected_path = DerivationPath::from_str("m/44'/60'/0'").unwrap();
    selected_path.push(Bip44Chain::External.to_child_number());
    selected_path.push(ChildNumber::from(1));
    let selected_secret = global_hd.derive_secp256k1_secret(&selected_path).unwrap();
    let selected_addr = KeyPair::from_secret_slice(selected_secret.as_slice())
        .unwrap()
        .address();

    let ticker = match coin_type {
        EthCoinType::Eth => "ETH".to_string(),
        EthCoinType::Erc20 { .. } => "JST".to_string(),
        EthCoinType::Tron | EthCoinType::Trc20 { .. } => panic!("TRON not used in this test helper"),
    };
    let eth_coin = EthCoin(Arc::new(EthCoinImpl {
        swap_evidence: crate::SwapEvidencePolicy::NotAdopted,
        coin_type,
        decimals: 18,
        gas_station_url: None,
        gas_station_decimals: ETH_GAS_STATION_DECIMALS,
        history_sync_state: Mutex::new(HistorySyncState::NotEnabled),
        gas_station_policy: GasStationPricePolicy::MeanAverageFast,
        my_address: my_addr,
        sign_message_prefix: Some(String::from("Ethereum Signed Message:\n")),
        signer: EthSigner::Local(activated_key),
        swap_contract_address: Address::from_slice(&hex::decode("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap()),
        fallback_swap_contract: None,
        ticker,
        web3_instances,
        web3,
        ctx: ctx.weak(),
        required_confirmations: 1.into(),
        tron_api: None,
        tron_gasfree: None,
        nft_swap_v2_contract: None,
        swap_gas_fee_policy: Mutex::new(SwapGasFeePolicy::default()),
        erc20_tokens_infos: Default::default(),
        custom_token: false,
        kept_send_looks: Default::default(),
        claim_fee_raise_cap: None,
        read_cache_times: Default::default(),
        chain_id: None,
        logs_block_range: DEFAULT_LOGS_BLOCK_RANGE,
        logs_window: Default::default(),
        derivation_method: DerivationMethod::HDWallet(EthHDWallet {
            hd_wallet_storage: HDWalletCoinStorage::default(),
            derivation_path,
            accounts: HDAccountsMutex::new(accounts),
            gap_limit: 20,
        }),
        swap_v2_contracts: None,
        gas_limit: EthGasLimit::default(),
        gas_limit_v2: EthGasLimitV2::default(),
        estimate_gas_mult: None,
        taker_fee_quote_at_limit: true,
    }));
    (ctx, eth_coin, selected_addr)
}

#[test]
/// https://github.com/ethereum/EIPs/blob/master/EIPS/eip-55.md#test-cases
fn test_check_sum_address() {
    check_sum(
        "0xfb6916095ca1df60bb79ce92ce3ea74c37c5d359",
        "0xfB6916095ca1df60bB79Ce92cE3Ea74c37c5d359",
    );
    check_sum(
        "0x52908400098527886e0f7030069857d2e4169ee7",
        "0x52908400098527886E0F7030069857D2E4169EE7",
    );
    check_sum(
        "0x8617e340b3d01fa5f11f306f4090fd50e238070d",
        "0x8617E340B3D01FA5F11F306F4090FD50E238070D",
    );
    check_sum(
        "0xde709f2102306220921060314715629080e2fb77",
        "0xde709f2102306220921060314715629080e2fb77",
    );
    check_sum(
        "0x27b1fdb04752bbc536007a920d24acb045561c26",
        "0x27b1fdb04752bbc536007a920d24acb045561c26",
    );
    check_sum(
        "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed",
        "0x5aAeb6053F3E94C9b9A09f33669435E7Ef1BeAed",
    );
    check_sum(
        "0xfB6916095ca1df60bB79Ce92cE3Ea74c37c5d359",
        "0xfB6916095ca1df60bB79Ce92cE3Ea74c37c5d359",
    );
    check_sum(
        "0xdbF03B407c01E7cD3CBea99509d93f8DDDC8C6FB",
        "0xdbF03B407c01E7cD3CBea99509d93f8DDDC8C6FB",
    );
    check_sum(
        "0xD1220A0cf47c7B9Be7A2E6BA89F429762e7b9aDb",
        "0xD1220A0cf47c7B9Be7A2E6BA89F429762e7b9aDb",
    );
}

#[test]
fn test_is_valid_checksum_addr() {
    assert!(is_valid_checksum_addr("0xfB6916095ca1df60bB79Ce92cE3Ea74c37c5d359"));
    assert!(is_valid_checksum_addr("0x52908400098527886E0F7030069857D2E4169EE7"));
    assert!(!is_valid_checksum_addr("0x8617e340B3D01FA5F11F306F4090FD50E238070D"));
    assert!(!is_valid_checksum_addr("0xd1220A0cf47c7B9Be7A2E6BA89F429762e7b9aDb"));
}

#[test]
fn display_u256_with_point() {
    let number = U256::from_dec_str("1000000000000000000").unwrap();
    let string = display_u256_with_decimal_point(number, 18);
    assert_eq!("1.", string);

    let number = U256::from_dec_str("10000000000000000000000000000000000000000000000000000000000").unwrap();
    let string = display_u256_with_decimal_point(number, 18);
    assert_eq!("10000000000000000000000000000000000000000.", string);

    let number = U256::from_dec_str("1234567890000000000").unwrap();
    let string = display_u256_with_decimal_point(number, 18);
    assert_eq!("1.23456789", string);

    let number = U256::from_dec_str("1234567890000000000").unwrap();
    let string = display_u256_with_decimal_point(number, 16);
    assert_eq!("123.456789", string);

    let number = U256::from_dec_str("1234567890000000000").unwrap();
    let string = display_u256_with_decimal_point(number, 0);
    assert_eq!("1234567890000000000.", string);

    let number = U256::from_dec_str("1000000000000000").unwrap();
    let string = display_u256_with_decimal_point(number, 18);
    assert_eq!("0.001", string);

    let number = U256::from_dec_str("0").unwrap();
    let string = display_u256_with_decimal_point(number, 18);
    assert_eq!("0.", string);

    let number = U256::from_dec_str("0").unwrap();
    let string = display_u256_with_decimal_point(number, 0);
    assert_eq!("0.", string);
}

#[test]
fn test_wei_from_big_decimal() {
    let amount = "0.000001".parse().unwrap();
    let wei = wei_from_big_decimal(&amount, 18).unwrap();
    let expected_wei: U256 = 1000000000000u64.into();
    assert_eq!(expected_wei, wei);

    let amount = "1.000001".parse().unwrap();
    let wei = wei_from_big_decimal(&amount, 18).unwrap();
    let expected_wei: U256 = 1000001000000000000u64.into();
    assert_eq!(expected_wei, wei);

    let amount = 1.into();
    let wei = wei_from_big_decimal(&amount, 18).unwrap();
    let expected_wei: U256 = 1000000000000000000u64.into();
    assert_eq!(expected_wei, wei);

    let amount = "0.000000000000000001".parse().unwrap();
    let wei = wei_from_big_decimal(&amount, 18).unwrap();
    let expected_wei: U256 = 1u64.into();
    assert_eq!(expected_wei, wei);

    let amount = 1234.into();
    let wei = wei_from_big_decimal(&amount, 9).unwrap();
    let expected_wei: U256 = 1234000000000u64.into();
    assert_eq!(expected_wei, wei);

    let amount = 1234.into();
    let wei = wei_from_big_decimal(&amount, 0).unwrap();
    let expected_wei: U256 = 1234u64.into();
    assert_eq!(expected_wei, wei);

    let amount = 1234.into();
    let wei = wei_from_big_decimal(&amount, 1).unwrap();
    let expected_wei: U256 = 12340u64.into();
    assert_eq!(expected_wei, wei);

    let amount = "1234.12345".parse().unwrap();
    let wei = wei_from_big_decimal(&amount, 1).unwrap();
    let expected_wei: U256 = 12341u64.into();
    assert_eq!(expected_wei, wei);
}

#[test]
fn test_wait_for_payment_spend_timeout() {
    EthCoinImpl::spend_events.mock_safe(|_, _, _, _| MockResult::Return(Box::new(futures01::future::ok(vec![]))));
    EthCoin::current_block.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(900))));

    let key_pair = KeyPair::from_secret_slice(
        &hex::decode("809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f").unwrap(),
    )
    .unwrap();
    let web3 = crate::eth::alloy_compat::build_provider(
        crate::node_url::listed_nodes("TEST", vec!["http://127.0.0.1:1".into()]),
        vec![],
    )
    .unwrap();
    let ctx = MmCtxBuilder::new().into_mm_arc();

    let my_addr = key_pair.address();
    let coin = EthCoinImpl {
        swap_evidence: crate::SwapEvidencePolicy::NotAdopted,
        coin_type: EthCoinType::Eth,
        decimals: 18,
        gas_station_url: None,
        gas_station_decimals: ETH_GAS_STATION_DECIMALS,
        gas_station_policy: GasStationPricePolicy::MeanAverageFast,
        history_sync_state: Mutex::new(HistorySyncState::NotEnabled),
        my_address: my_addr,
        sign_message_prefix: Some(String::from("Ethereum Signed Message:\n")),
        signer: EthSigner::Local(key_pair),
        swap_contract_address: Address::from_slice(&hex::decode("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap()),
        fallback_swap_contract: None,
        ticker: "ETH".into(),
        web3_instances: vec![Web3Instance::for_test("", web3.clone()).parity_for_test()],
        web3,
        ctx: ctx.weak(),
        required_confirmations: 1.into(),
        tron_api: None,
        tron_gasfree: None,
        nft_swap_v2_contract: None,
        swap_gas_fee_policy: Mutex::new(SwapGasFeePolicy::default()),
        erc20_tokens_infos: Default::default(),
        custom_token: false,
        kept_send_looks: Default::default(),
        claim_fee_raise_cap: None,
        read_cache_times: Default::default(),
        chain_id: None,
        logs_block_range: DEFAULT_LOGS_BLOCK_RANGE,
        logs_window: Default::default(),
        derivation_method: DerivationMethod::Iguana(my_addr),
        swap_v2_contracts: None,
        gas_limit: EthGasLimit::default(),
        gas_limit_v2: EthGasLimitV2::default(),
        estimate_gas_mult: None,
        taker_fee_quote_at_limit: true,
    };

    let coin = EthCoin(Arc::new(coin));
    let wait_until = (now_ms() / 1000) - 1;
    let from_block = 1;
    // raw transaction bytes of https://etherscan.io/tx/0x0869be3e5d4456a29d488a533ad6c118620fef450f36778aecf31d356ff8b41f
    let tx_bytes = [
        248, 240, 3, 133, 1, 42, 5, 242, 0, 131, 2, 73, 240, 148, 133, 0, 175, 192, 188, 82, 20, 114, 128, 130, 22, 51,
        38, 194, 255, 12, 115, 244, 168, 113, 135, 110, 205, 245, 24, 127, 34, 254, 184, 132, 21, 44, 243, 175, 73, 33,
        143, 82, 117, 16, 110, 27, 133, 82, 200, 114, 233, 42, 140, 198, 35, 21, 201, 249, 187, 180, 20, 46, 148, 40,
        9, 228, 193, 130, 71, 199, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 152, 41, 132, 9, 201, 73, 19, 94, 237, 137, 35,
        61, 4, 194, 207, 239, 152, 75, 175, 245, 157, 174, 10, 214, 161, 207, 67, 70, 87, 246, 231, 212, 47, 216, 119,
        68, 237, 197, 125, 141, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 93, 72, 125, 102, 28, 159, 180, 237, 198, 97, 87, 80, 82, 200, 104, 40, 245,
        221, 7, 28, 122, 104, 91, 99, 1, 159, 140, 25, 131, 101, 74, 87, 50, 168, 146, 187, 90, 160, 51, 1, 123, 247,
        6, 108, 165, 181, 188, 40, 56, 47, 211, 229, 221, 73, 5, 15, 89, 81, 117, 225, 216, 108, 98, 226, 119, 232, 94,
        184, 42, 106,
    ];

    assert!(coin
        .wait_for_tx_spend(&tx_bytes, wait_until, from_block, &coin.swap_contract_address())
        .wait()
        .is_err());
}

#[test]
fn test_gas_station() {
    make_gas_station_request.mock_safe(|_| {
        let data = GasStationData {
            average: 500.into(),
            fast: 1000.into(),
        };
        MockResult::Return(Box::pin(async move { Ok(data) }))
    });
    let res_eth = GasStationData::get_gas_price(
        "https://ethgasstation.info/api/ethgasAPI.json",
        8,
        GasStationPricePolicy::MeanAverageFast,
    )
    .wait()
    .unwrap();
    let one_gwei = U256::from(10u64.pow(9));

    let expected_eth_wei = U256::from(75) * one_gwei;
    assert_eq!(expected_eth_wei, res_eth);

    let res_polygon = GasStationData::get_gas_price(
        "https://gasstation-mainnet.matic.network/",
        9,
        GasStationPricePolicy::Average,
    )
    .wait()
    .unwrap();

    let expected_eth_polygon = U256::from(500) * one_gwei;
    assert_eq!(expected_eth_polygon, res_polygon);
}

/// `search_for_swap_tx_spend` decides, after a restart, whether the counterparty took the payment or
/// the payer must refund it, so both outcomes are pinned on an EVM coin.
///
/// The two tests that used to live here (`test_search_for_swap_tx_spend_was_spent` and
/// `..._was_refunded`) queried a public Ropsten endpoint for frozen historical transactions. That
/// chain no longer exists and the endpoint is gone, so they could never pass again, and a keyless
/// public endpoint does not serve historical `eth_getLogs` ranges either. They now run the same
/// real function, over the same recorded raw transactions, against a scripted local node. Do not
/// point them back at a live network.
///
/// The function reads exactly four node methods, all scripted below: `eth_blockNumber`,
/// `eth_getTransactionReceipt` (the payment's block), `eth_getLogs` (once per window, first for
/// `ReceiverSpent`, then for `SenderRefunded`) and `eth_getTransactionByHash`.
mod search_for_swap_tx_spend_scripted {
    use super::scripted_evm_node::spawn;
    use super::*;
    use crate::CanRefundHtlc;
    use serde_json::{json, Value as Json};

    const SWAP_CONTRACT_ADDR: &str = "7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94";
    const CURRENT_BLOCK: u64 = 6_000_000;

    // Recorded Ropsten transactions (the chain is gone; only the bytes are kept).
    const SPENT_PAYMENT_TX: &[u8] = &[
        248, 240, 52, 132, 119, 53, 148, 0, 131, 2, 73, 240, 148, 123, 193, 187, 221, 106, 10, 114, 47, 201, 191, 252,
        73, 201, 33, 182, 133, 236, 184, 75, 148, 135, 71, 13, 228, 223, 130, 0, 0, 184, 132, 21, 44, 243, 175, 188,
        96, 248, 252, 165, 132, 81, 30, 243, 34, 85, 165, 46, 224, 176, 90, 137, 30, 19, 123, 224, 67, 83, 53, 74, 57,
        148, 140, 95, 45, 70, 147, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 117, 244, 28, 175, 51, 95, 91, 184, 141, 201,
        45, 116, 26, 102, 210, 119, 151, 124, 143, 52, 215, 128, 89, 116, 30, 25, 35, 128, 122, 186, 177, 228, 149,
        250, 55, 53, 62, 196, 51, 72, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 93, 56, 62, 80, 28, 160, 65, 22, 195, 212, 184, 202, 226, 151, 224, 111,
        174, 31, 160, 219, 39, 69, 137, 37, 8, 127, 177, 4, 104, 248, 27, 41, 245, 176, 131, 188, 215, 136, 160, 91,
        134, 199, 67, 1, 58, 57, 103, 23, 215, 176, 64, 124, 1, 44, 88, 161, 200, 160, 64, 110, 13, 145, 127, 180, 27,
        171, 131, 253, 90, 48, 147,
    ];
    const SPEND_TX: &[u8] = &[
        249, 1, 9, 37, 132, 119, 53, 148, 0, 131, 2, 73, 240, 148, 123, 193, 187, 221, 106, 10, 114, 47, 201, 191, 252,
        73, 201, 33, 182, 133, 236, 184, 75, 148, 128, 184, 164, 2, 237, 41, 43, 188, 96, 248, 252, 165, 132, 81, 30,
        243, 34, 85, 165, 46, 224, 176, 90, 137, 30, 19, 123, 224, 67, 83, 53, 74, 57, 148, 140, 95, 45, 70, 147, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 71, 13, 228, 223, 130, 0, 0, 168, 151, 11,
        232, 224, 253, 63, 180, 26, 114, 23, 184, 27, 10, 161, 80, 178, 251, 73, 204, 80, 174, 97, 118, 149, 204, 186,
        187, 243, 185, 19, 128, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 157, 73, 251, 238, 138, 245, 142, 240, 85, 44, 209, 63, 194, 242,
        109, 242, 246, 6, 76, 176, 27, 160, 29, 157, 226, 23, 81, 174, 34, 82, 93, 182, 41, 248, 119, 42, 221, 214, 38,
        243, 128, 2, 235, 208, 193, 192, 74, 208, 242, 26, 221, 83, 54, 74, 160, 111, 29, 92, 8, 75, 61, 97, 103, 199,
        100, 189, 72, 74, 221, 144, 66, 170, 68, 121, 29, 105, 19, 194, 35, 245, 196, 131, 236, 29, 105, 101, 30,
    ];
    const REFUNDED_PAYMENT_TX: &[u8] = &[
        249, 1, 43, 130, 10, 96, 132, 149, 2, 249, 0, 131, 2, 73, 240, 148, 123, 193, 187, 221, 106, 10, 114, 47, 201,
        191, 252, 73, 201, 33, 182, 133, 236, 184, 75, 148, 128, 184, 196, 155, 65, 91, 42, 192, 158, 192, 175, 210,
        198, 159, 244, 116, 46, 255, 28, 236, 147, 240, 68, 91, 16, 19, 6, 59, 187, 149, 138, 179, 151, 121, 47, 14,
        80, 251, 147, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 141, 126, 164, 198,
        128, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 192, 235, 122, 237, 116, 14, 23, 150, 153, 42, 8, 150, 44, 21, 102,
        27, 222, 181, 128, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 216, 153, 121, 65, 221, 19, 70, 233, 35, 17, 24, 213,
        104, 93, 134, 98, 148, 245, 158, 91, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 93,
        23, 98, 207, 27, 160, 4, 198, 61, 242, 141, 248, 157, 72, 229, 2, 162, 163, 250, 159, 26, 66, 37, 42, 159, 35,
        58, 94, 57, 121, 252, 166, 34, 25, 206, 193, 113, 198, 160, 68, 125, 142, 153, 210, 177, 60, 173, 67, 127, 138,
        52, 112, 9, 49, 108, 109, 44, 177, 142, 9, 124, 10, 200, 37, 100, 52, 137, 196, 74, 67, 192,
    ];
    const REFUND_TX: &[u8] = &[
        249, 1, 11, 130, 10, 97, 132, 149, 2, 249, 0, 131, 2, 73, 240, 148, 123, 193, 187, 221, 106, 10, 114, 47, 201,
        191, 252, 73, 201, 33, 182, 133, 236, 184, 75, 148, 128, 184, 164, 70, 252, 2, 148, 192, 158, 192, 175, 210,
        198, 159, 244, 116, 46, 255, 28, 236, 147, 240, 68, 91, 16, 19, 6, 59, 187, 149, 138, 179, 151, 121, 47, 14,
        80, 251, 147, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 141, 126, 164, 198,
        128, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 192, 235, 122, 237, 116, 14, 23, 150, 153, 42, 8, 150, 44, 21, 102, 27, 222, 181,
        128, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 216, 153, 121, 65, 221, 19, 70, 233, 35, 17, 24, 213, 104, 93, 134,
        98, 148, 245, 158, 91, 28, 160, 127, 220, 190, 77, 221, 188, 140, 162, 198, 6, 127, 102, 222, 66, 38, 96, 10,
        19, 27, 208, 119, 219, 60, 231, 2, 118, 91, 169, 99, 78, 209, 135, 160, 51, 115, 90, 189, 124, 172, 205, 134,
        203, 159, 238, 40, 39, 99, 88, 48, 160, 189, 37, 60, 20, 117, 65, 238, 36, 98, 226, 48, 22, 235, 86, 183,
    ];

    fn coin(url: &str, coin_type: EthCoinType) -> (MmArc, EthCoin) {
        coin_with(url, coin_type, "ETH", DEFAULT_LOGS_BLOCK_RANGE)
    }

    /// As [`coin`], with the ticker (which log lines name) and the coin's `logs_block_range`.
    fn coin_with(url: &str, coin_type: EthCoinType, ticker: &str, logs_block_range: u64) -> (MmArc, EthCoin) {
        let key_pair = KeyPair::from_secret_slice(
            &hex::decode("809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f").unwrap(),
        )
        .unwrap();
        let web3 = crate::eth::alloy_compat::build_provider(
            crate::node_url::listed_nodes("TEST", vec![url.to_owned()]),
            vec![],
        )
        .unwrap();
        let ctx = MmCtxBuilder::new().into_mm_arc();
        let swap_contract_address = Address::from_str(SWAP_CONTRACT_ADDR).unwrap();
        let my_addr = key_pair.address();
        let coin = EthCoin(Arc::new(EthCoinImpl {
            swap_evidence: crate::SwapEvidencePolicy::NotAdopted,
            coin_type,
            decimals: 18,
            gas_station_url: None,
            gas_station_decimals: ETH_GAS_STATION_DECIMALS,
            gas_station_policy: GasStationPricePolicy::MeanAverageFast,
            history_sync_state: Mutex::new(HistorySyncState::NotEnabled),
            my_address: my_addr,
            sign_message_prefix: Some(String::from("Ethereum Signed Message:\n")),
            signer: EthSigner::Local(key_pair),
            swap_contract_address,
            fallback_swap_contract: None,
            ticker: ticker.into(),
            web3_instances: vec![Web3Instance::for_test("", web3.clone()).parity_for_test()],
            web3,
            ctx: ctx.weak(),
            required_confirmations: 1.into(),
            tron_api: None,
            tron_gasfree: None,
            nft_swap_v2_contract: None,
            swap_gas_fee_policy: Mutex::new(SwapGasFeePolicy::default()),
            erc20_tokens_infos: Default::default(),
            custom_token: false,
            kept_send_looks: Default::default(),
            claim_fee_raise_cap: None,
            read_cache_times: Default::default(),
            chain_id: None,
            logs_block_range,
            logs_window: Default::default(),
            derivation_method: DerivationMethod::Iguana(my_addr),
            swap_v2_contracts: None,
            gas_limit: EthGasLimit::default(),
            gas_limit_v2: EthGasLimitV2::default(),
            estimate_gas_mult: None,
            taker_fee_quote_at_limit: true,
        }));
        (ctx, coin)
    }

    /// The `eth_getTransactionByHash` result a node reports for a legacy transaction.
    fn rpc_tx(tx: &SignedEthTx) -> Json {
        let to = match &tx.action {
            Action::Call(addr) => json!(format!("{:#x}", addr)),
            Action::Create => Json::Null,
        };
        let gas_price = tx.gas_price().expect("a legacy transaction");
        json!({
            "type": "0x0",
            "hash": format!("{:#x}", tx.tx_hash()),
            "nonce": format!("{:#x}", tx.nonce),
            "blockHash": format!("0x{}", "22".repeat(32)),
            "blockNumber": "0x5b8d80",
            "transactionIndex": "0x0",
            "from": format!("{:#x}", tx.sender()),
            "to": to,
            "value": format!("{:#x}", tx.value),
            "gas": format!("{:#x}", tx.gas),
            "gasPrice": format!("{:#x}", gas_price),
            "input": format!("0x{}", hex::encode(&tx.data)),
            "v": format!("{:#x}", tx.v),
            "r": format!("{:#x}", tx.r),
            "s": format!("{:#x}", tx.s),
        })
    }

    /// Runs the search with the node reporting `event` ("ReceiverSpent" or "SenderRefunded") for the
    /// payment's id in `found_tx`, and nothing for the other event.
    fn search(
        coin_type: EthCoinType,
        payment: &[u8],
        found_event: &'static str,
        found_tx: &[u8],
    ) -> Result<Option<FoundSwapTxSpend>, String> {
        let payment_tx = signed_eth_tx_from_bytes(payment).unwrap();
        let func = match coin_type {
            EthCoinType::Erc20 { .. } => "erc20Payment",
            _ => "ethPayment",
        };
        let decoded = SWAP_CONTRACT
            .function(func)
            .unwrap()
            .decode_input(&payment_tx.data[4..])
            .unwrap();
        let Token::FixedBytes(id) = decoded[0].clone() else {
            panic!("the payment id is bytes32")
        };
        let found = signed_eth_tx_from_bytes(found_tx).unwrap();
        let found_hash = found.tx_hash();
        let found_json = rpc_tx(&found);
        let event_topic = |name: &str| format!("{:#x}", SWAP_CONTRACT.event(name).unwrap().signature());
        let wanted_topic = event_topic(found_event);

        let node = spawn(move |method, params| match method {
            "eth_blockNumber" => json!(format!("{:#x}", CURRENT_BLOCK)),
            "eth_getLogs" => {
                // Only the event the test scripts has a log; the other query finds nothing.
                let asked = params[0]["topics"][0].to_string();
                if asked.contains(&wanted_topic) {
                    json!([{
                        "address": format!("0x{}", SWAP_CONTRACT_ADDR.to_lowercase()),
                        "topics": [wanted_topic],
                        "data": format!("0x{}", hex::encode(&id)),
                        "blockHash": format!("0x{}", "22".repeat(32)),
                        "blockNumber": "0x5b8d80",
                        "transactionHash": format!("{:#x}", found_hash),
                        "transactionIndex": "0x0",
                        "logIndex": "0x0",
                        "removed": false,
                    }])
                } else {
                    json!([])
                }
            },
            "eth_getTransactionByHash" => {
                assert_eq!(params[0].as_str().unwrap(), format!("{:#x}", found_hash));
                found_json.clone()
            },
            // The search reads the payment's receipt to find the payment's block; the node does not know it.
            "eth_getTransactionReceipt" => Json::Null,
            other => panic!("the scripted node does not serve `{}`", other),
        });
        let (_ctx, coin) = coin(&node.url, coin_type);
        block_on(coin.search_for_swap_tx_spend(
            payment,
            Address::from_str(SWAP_CONTRACT_ADDR).unwrap(),
            CURRENT_BLOCK - 100,
        ))
    }

    /// The `eth_getBlockByNumber` result of an empty block with the given timestamp.
    fn rpc_block(timestamp: u64) -> Json {
        json!({
            "hash": format!("0x{}", "11".repeat(32)),
            "parentHash": format!("0x{}", "22".repeat(32)),
            "sha3Uncles": format!("0x{}", "33".repeat(32)),
            "miner": format!("0x{}", "00".repeat(20)),
            "stateRoot": format!("0x{}", "44".repeat(32)),
            "transactionsRoot": format!("0x{}", "55".repeat(32)),
            "receiptsRoot": format!("0x{}", "66".repeat(32)),
            "logsBloom": format!("0x{}", "00".repeat(256)),
            "difficulty": "0x0",
            "number": "0x5b8d80",
            "gasLimit": "0x1c9c380",
            "gasUsed": "0x0",
            "timestamp": format!("{:#x}", timestamp),
            "extraData": "0x",
            "mixHash": format!("0x{}", "77".repeat(32)),
            "nonce": "0x0000000000000000",
            "transactions": [],
            "uncles": [],
        })
    }

    /// What `can_refund_htlc` asks the scripted node, and what it answers. `tip` is the latest block's
    /// timestamp, or `None` for a node error.
    fn refund_gate(
        coin_type: EthCoinType,
        locktime: u64,
        tip: Option<u64>,
    ) -> (Result<CanRefundHtlc, String>, Vec<String>) {
        use futures::compat::Future01CompatExt;
        use std::sync::Mutex as StdMutex;

        let asked = Arc::new(StdMutex::new(Vec::<String>::new()));
        let asked_in_node = asked.clone();
        let node = spawn(move |method, params| {
            asked_in_node.lock().unwrap().push(format!("{method} {params}"));
            match (method, tip) {
                ("eth_getBlockByNumber", Some(ts)) => rpc_block(ts),
                ("eth_getBlockByNumber", None) => json!({"__rpc_error": {"code": -32000, "message": "node down"}}),
                (other, _) => panic!("unscripted method {other}"),
            }
        });
        let (_ctx, coin) = coin(&node.url, coin_type);
        let answer = block_on(coin.can_refund_htlc(locktime).compat());
        let asked = asked.lock().unwrap().clone();
        (answer, asked)
    }

    #[test]
    fn refund_gate_before_the_lock_time_asks_no_node_and_waits() {
        let locktime = now_ms() / 1000 + 1000;
        let (answer, asked) = refund_gate(EthCoinType::Eth, locktime, Some(locktime + 10));
        assert!(asked.is_empty(), "{asked:?}");
        assert!(matches!(answer, Ok(CanRefundHtlc::HaveToWait(w)) if (1000..=1002).contains(&w)));
    }

    #[test]
    fn refund_gate_after_the_lock_time_reads_the_latest_block() {
        let locktime = now_ms() / 1000 - 7200;

        let (answer, asked) = refund_gate(EthCoinType::Eth, locktime, Some(locktime + 1));
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(
            asked[0].starts_with("eth_getBlockByNumber") && asked[0].contains("latest"),
            "{asked:?}"
        );
        assert!(matches!(answer, Ok(CanRefundHtlc::CanRefundNow)));

        let (answer, _) = refund_gate(EthCoinType::Eth, locktime, Some(locktime));
        assert!(matches!(answer, Ok(CanRefundHtlc::HaveToWait(1))));

        let (answer, _) = refund_gate(EthCoinType::Eth, locktime, Some(locktime - 5000));
        assert!(matches!(answer, Ok(CanRefundHtlc::HaveToWait(60))));
    }

    #[test]
    fn refund_gate_answers_a_node_error_with_an_error() {
        let locktime = now_ms() / 1000 - 7200;
        let (answer, asked) = refund_gate(EthCoinType::Eth, locktime, None);
        assert!(!asked.is_empty());
        assert!(answer.is_err());
    }

    /// A Tron-family coin is answered by the TRON watch side (`tron::swap::watch_tests` pins its answers); a coin
    /// without a node client has no answer, and the EVM node is not asked.
    #[test]
    fn refund_gate_of_the_tron_family_is_an_error_without_a_tron_node() {
        let locktime = now_ms() / 1000 - 7200;
        let (answer, asked) = refund_gate(EthCoinType::Tron, locktime, Some(locktime - 5000));
        assert!(asked.is_empty(), "{asked:?}");
        assert!(answer.is_err());
    }

    #[test]
    fn search_finds_the_spend_of_an_eth_payment() {
        let expected = FoundSwapTxSpend::Spent(signed_eth_tx_from_bytes(SPEND_TX).unwrap().into());
        let found = search(EthCoinType::Eth, SPENT_PAYMENT_TX, "ReceiverSpent", SPEND_TX)
            .unwrap()
            .unwrap();
        assert_eq!(expected, found);
    }

    #[test]
    fn search_finds_the_refund_of_an_erc20_payment() {
        let coin_type = EthCoinType::Erc20 {
            platform: "ETH".to_string(),
            token_addr: Address::from_slice(&hex::decode("c0eb7aed740e1796992a08962c15661bdeb58003").unwrap()),
        };
        let expected = FoundSwapTxSpend::Refunded(signed_eth_tx_from_bytes(REFUND_TX).unwrap().into());
        let found = search(coin_type, REFUNDED_PAYMENT_TX, "SenderRefunded", REFUND_TX)
            .unwrap()
            .unwrap();
        assert_eq!(expected, found);
    }

    /// The legacy ERC-20 payment validation compares the payment's amount argument with the expected trade amount
    /// whatever else the payment carries. This swap version has no watcher reward at all, so the amount is the only
    /// value the payment is checked against: a future change that makes the comparison depend on a reward (or drops
    /// it) must fail here. The payment is signed by the coin's own key and served by a scripted node, so the check
    /// runs through the real `validate_payment`; only the contract's payment-state read is mocked.
    #[test]
    fn erc20_payment_amount_is_compared_without_a_watcher_reward() {
        use futures::compat::Future01CompatExt;

        let token_addr = Address::from_slice(&hex::decode("c0eb7aed740e1796992a08962c15661bdeb58003").unwrap());
        // `EthCoinType` is not `Clone`: each of the two coins gets its own value.
        let coin_type = || EthCoinType::Erc20 {
            platform: "ETH".to_string(),
            token_addr,
        };
        let time_lock = 1_700_000_000u32;
        let secret_hash = vec![7u8; 20];
        let paid = U256::from(1_000_000_000_000_000_000u64);

        // The node answers the payment's lookup with the transaction as the coin signed it.
        let (_ctx, signer) = coin("http://unused.test", coin_type());
        let swap_contract = signer.swap_contract_address;
        let data = SWAP_CONTRACT
            .function("erc20Payment")
            .unwrap()
            .encode_input(&[
                Token::FixedBytes(signer.etomic_swap_id(time_lock, &secret_hash)),
                Token::Uint(paid),
                Token::Address(token_addr),
                Token::Address(signer.my_address),
                Token::FixedBytes(secret_hash.clone()),
                Token::Uint(U256::from(time_lock)),
            ])
            .unwrap();
        let payment = signer
            .sign_tx_for_send(UnSignedEthTx {
                nonce: 1.into(),
                value: 0.into(),
                action: Action::Call(swap_contract),
                data,
                gas: 200_000.into(),
                gas_price: 1_000_000_000u64.into(),
            })
            .unwrap();
        let payment_bytes = rlp::encode(&payment).to_vec();
        let payment_json = rpc_tx(&payment);
        let payment_hash = format!("{:#x}", payment.tx_hash());
        let node = spawn(move |method, params| match method {
            "eth_getTransactionByHash" => {
                assert_eq!(params[0].as_str().unwrap(), payment_hash);
                payment_json.clone()
            },
            other => panic!("the scripted node does not serve `{}`", other),
        });
        let (_ctx, coin) = coin(&node.url, coin_type());
        EthCoin::payment_status
            .mock_safe(|_, _, _| MockResult::Return(Box::new(futures01::future::ok(PAYMENT_STATE_SENT.into()))));
        let key_pair = KeyPair::from_secret_slice(
            &hex::decode("809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f").unwrap(),
        )
        .unwrap();
        let sender_pub = compressed_secp256k1_public(key_pair.public());
        let validate = |amount: &str| {
            block_on(
                coin.validate_payment(
                    &payment_bytes,
                    time_lock,
                    &sender_pub,
                    &secret_hash,
                    amount.parse::<BigDecimal>().unwrap(),
                    swap_contract,
                    0,
                )
                .compat(),
            )
        };

        // The amount the payment carries passes every check of the payment.
        validate("1").unwrap();
        // Any other amount, down to one wei either way, is the amount error and nothing else.
        for wrong in ["2", "0.5", "0.999999999999999999", "1.000000000000000001"] {
            let err = validate(wrong).unwrap_err();
            assert!(err.contains("Payment tx value arg"), "amount {wrong}: {err}");
        }
    }

    /// CRD ch.17 R17.8.1 -- R17.8.3 (T17.8.1 -- T17.8.7): every swap-path `eth_getLogs` is bounded to windows of
    /// at most `W` blocks, `W` shrinks when a node refuses a range, and the wait for a payment's spend moves a
    /// cursor forward and always reaches its deadline. The log-line assertions use one ticker per test, so the
    /// process-wide log capture of other tests does not interfere.
    mod bounded_windows {
        use super::super::scripted_evm_node::{spawn, ScriptedNode};
        use super::*;
        use crate::eth::alloy_compat::transport::test_support::{captured_log_lines, install_log_capture};
        use crate::eth::eth_logs_window::REORG_MARGIN_BLOCKS;
        use crate::eth::eth_swap_v2::SpendTxSearchParams;
        use serde_json::{json, Value as Json};
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrder};

        type Refusal = Option<(i64, &'static str)>;

        /// One `eth_getLogs` request the node saw.
        #[derive(Clone, Debug, PartialEq)]
        struct Req {
            event: &'static str,
            from: u64,
            to: u64,
            refused: bool,
        }

        struct Fixture {
            _node: ScriptedNode,
            reqs: Arc<Mutex<Vec<Req>>>,
            methods: Arc<Mutex<Vec<String>>>,
            coin: EthCoin,
            payment: SignedEthTx,
            id: Vec<u8>,
            /// The node's tip; a test may change it between calls.
            tip: Arc<AtomicU64>,
            /// The block that carries the payment's `ReceiverSpent` log; `NO_SPEND` while there is none. A test may
            /// change it between calls.
            spend_block: Arc<AtomicU64>,
            /// How many `eth_getLogs` requests the node has started to handle.
            started: Arc<AtomicUsize>,
            /// Whether a `ReceiverSpent` log carries its transaction hash; a test may turn it off to model a node
            /// that answers a log without one.
            hash_served: Arc<std::sync::atomic::AtomicBool>,
        }

        const NO_SPEND: u64 = u64::MAX;

        impl Fixture {
            fn windows(&self, event: &str) -> Vec<(u64, u64)> {
                self.reqs
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| r.event == event && !r.refused)
                    .map(|r| (r.from, r.to))
                    .collect()
            }

            fn requests(&self) -> Vec<Req> { self.reqs.lock().unwrap().clone() }

            fn calls_of(&self, method: &str) -> usize {
                self.methods.lock().unwrap().iter().filter(|m| *m == method).count()
            }
        }

        fn hex_u64(v: &Json) -> u64 { u64::from_str_radix(v.as_str().unwrap().trim_start_matches("0x"), 16).unwrap() }

        fn topic_of(name: &str) -> String { format!("{:#x}", SWAP_CONTRACT.event(name).unwrap().signature()) }

        fn swap_addr() -> Address { Address::from_str(SWAP_CONTRACT_ADDR).unwrap() }

        fn payment_id(payment: &SignedEthTx) -> Vec<u8> {
            let decoded = SWAP_CONTRACT
                .function("ethPayment")
                .unwrap()
                .decode_input(&payment.data[4..])
                .unwrap();
            let Token::FixedBytes(id) = decoded[0].clone() else {
                panic!("the payment id is bytes32")
            };
            id
        }

        /// A scripted node. `tip` is its block number; the payment's `ReceiverSpent` log sits in `spend_block`;
        /// the payment's receipt names `receipt_block`; `eth_call` reports the payment in `state`; `refuse`
        /// decides, per requested window, whether `eth_getLogs` answers with an error.
        fn fixture(
            ticker: &str,
            logs_block_range: u64,
            tip: u64,
            spend_block: Option<u64>,
            receipt_block: Option<u64>,
            state: u8,
            refuse: impl Fn(u64, u64) -> Refusal + Send + Sync + 'static,
        ) -> Fixture {
            fixture_with(
                ticker,
                logs_block_range,
                tip,
                spend_block,
                receipt_block,
                state,
                true,
                refuse,
            )
        }

        /// As [`fixture`]; with `spend_tx_served` false the node does not know the spend transaction
        /// (`eth_getTransactionByHash` answers null) although a log names it.
        #[allow(clippy::too_many_arguments)]
        fn fixture_with(
            ticker: &str,
            logs_block_range: u64,
            tip: u64,
            spend_block: Option<u64>,
            receipt_block: Option<u64>,
            state: u8,
            spend_tx_served: bool,
            refuse: impl Fn(u64, u64) -> Refusal + Send + Sync + 'static,
        ) -> Fixture {
            let payment = signed_eth_tx_from_bytes(SPENT_PAYMENT_TX).unwrap();
            let id = payment_id(&payment);
            let spend = signed_eth_tx_from_bytes(SPEND_TX).unwrap();
            let spend_json = rpc_tx(&spend);
            let spend_hash = spend.tx_hash();
            let (spend_topic, sent_topic, refund_topic) = (
                topic_of("ReceiverSpent"),
                topic_of("PaymentSent"),
                topic_of("SenderRefunded"),
            );
            let reqs = Arc::new(Mutex::new(Vec::new()));
            let methods = Arc::new(Mutex::new(Vec::new()));
            let (reqs_h, methods_h, id_h, payment_h) = (reqs.clone(), methods.clone(), id.clone(), payment.clone());
            let tip_cell = Arc::new(AtomicU64::new(tip));
            let spend_cell = Arc::new(AtomicU64::new(spend_block.unwrap_or(NO_SPEND)));
            let started = Arc::new(AtomicUsize::new(0));
            let hash_served = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let (tip_h, spend_h, started_h, hash_h) = (
                tip_cell.clone(),
                spend_cell.clone(),
                started.clone(),
                hash_served.clone(),
            );
            let node = spawn(move |method, params| {
                methods_h.lock().unwrap().push(method.to_owned());
                match method {
                    "eth_blockNumber" => json!(format!("{:#x}", tip_h.load(AtomicOrder::SeqCst))),
                    "eth_getLogs" => {
                        started_h.fetch_add(1, AtomicOrder::SeqCst);
                        let (from, to) = (hex_u64(&params[0]["fromBlock"]), hex_u64(&params[0]["toBlock"]));
                        let asked = params[0]["topics"][0].to_string();
                        let (event, topic) = if asked.contains(&spend_topic) {
                            ("ReceiverSpent", &spend_topic)
                        } else if asked.contains(&sent_topic) {
                            ("PaymentSent", &sent_topic)
                        } else {
                            assert!(asked.contains(&refund_topic), "an unexpected event topic: {asked}");
                            ("SenderRefunded", &refund_topic)
                        };
                        let refusal = refuse(from, to);
                        reqs_h.lock().unwrap().push(Req {
                            event,
                            from,
                            to,
                            refused: refusal.is_some(),
                        });
                        if let Some((code, message)) = refusal {
                            return json!({"__rpc_error": {"code": code, "message": message}});
                        }
                        match spend_h.load(AtomicOrder::SeqCst) {
                            block if block != NO_SPEND && event == "ReceiverSpent" && (from..=to).contains(&block) => {
                                json!([{
                                    "address": format!("0x{}", SWAP_CONTRACT_ADDR.to_lowercase()),
                                    "topics": [topic],
                                    "data": format!("0x{}", hex::encode(&id_h)),
                                    "blockHash": format!("0x{}", "22".repeat(32)),
                                    "blockNumber": format!("{:#x}", block),
                                    "transactionHash": if hash_h.load(AtomicOrder::SeqCst) {
                                    json!(format!("{:#x}", spend_hash))
                                } else {
                                    Json::Null
                                },
                                    "transactionIndex": "0x0",
                                    "logIndex": "0x0",
                                    "removed": false,
                                }])
                            },
                            _ => json!([]),
                        }
                    },
                    "eth_getTransactionByHash" if spend_tx_served => spend_json.clone(),
                    "eth_getTransactionByHash" => Json::Null,
                    "eth_getTransactionReceipt" => match receipt_block {
                        Some(block) => json!({
                            "type": "0x0",
                            "status": "0x1",
                            "cumulativeGasUsed": "0x5208",
                            "logsBloom": format!("0x{}", "00".repeat(256)),
                            "logs": [],
                            "transactionHash": format!("{:#x}", payment_h.tx_hash()),
                            "transactionIndex": "0x0",
                            "blockHash": format!("0x{}", "22".repeat(32)),
                            "blockNumber": format!("{:#x}", block),
                            "gasUsed": "0x5208",
                            "effectiveGasPrice": "0x1",
                            "from": format!("{:#x}", payment_h.sender()),
                            "to": format!("0x{}", SWAP_CONTRACT_ADDR.to_lowercase()),
                            "contractAddress": Json::Null,
                        }),
                        None => Json::Null,
                    },
                    // `payments(id)`: payment hash, lock time, state.
                    "eth_call" => json!(format!("0x{}{}{:064x}", "00".repeat(32), "00".repeat(32), state)),
                    other => panic!("the scripted node does not serve `{}`", other),
                }
            });
            let (_ctx, coin) = coin_with(&node.url, EthCoinType::Eth, ticker, logs_block_range);
            Fixture {
                _node: node,
                reqs,
                methods,
                coin,
                payment,
                id,
                tip: tip_cell,
                spend_block: spend_cell,
                started,
                hash_served,
            }
        }

        fn search(fx: &Fixture, from_block: u64) -> Result<Option<FoundSwapTxSpend>, String> {
            block_on(
                fx.coin
                    .search_for_swap_tx_spend(SPENT_PAYMENT_TX, swap_addr(), from_block),
            )
        }

        fn wait(fx: &Fixture, wait_until: u64, from_block: u64) -> Result<TransactionEnum, crate::TransactionErr> {
            block_on(
                fx.coin
                    .wait_for_payment_spend(&fx.payment, &fx.id, swap_addr(), wait_until, from_block, 0.05),
            )
        }

        fn lines(ticker: &str, level: &str) -> Vec<String> {
            let tag = format!("[{ticker}]");
            captured_log_lines()
                .into_iter()
                .filter(|l| l.starts_with(level) && l.contains(&tag))
                .collect()
        }

        fn too_large_above(blocks: u64, code: i64, message: &'static str) -> impl Fn(u64, u64) -> Refusal {
            move |from, to| (to - from + 1 > blocks).then_some((code, message))
        }

        /// T17.8.1.
        #[test]
        fn t17_8_1_the_window_shrinks_until_the_node_accepts_it() {
            let capturing = install_log_capture();
            let from = CURRENT_BLOCK - 3_600;
            let fx = fixture(
                "GLW1",
                1000,
                CURRENT_BLOCK,
                Some(CURRENT_BLOCK - 3_000),
                None,
                1,
                too_large_above(100, -32602, "block range too large"),
            );
            let found = search(&fx, from).unwrap().unwrap();
            assert_eq!(
                FoundSwapTxSpend::Spent(signed_eth_tx_from_bytes(SPEND_TX).unwrap().into()),
                found
            );
            let refused: Vec<u64> = fx
                .requests()
                .iter()
                .filter(|r| r.refused && r.event == "ReceiverSpent")
                .map(|r| r.to - r.from + 1)
                .collect();
            assert_eq!(refused, [1000, 500, 250, 125]);
            // The search starts at the newest window (R17.8.3a): the node refused `[tip - 999, tip]`, and the
            // retry with `W` = 62 starts at that window's low end.
            let first_accepted = fx.windows("ReceiverSpent")[0];
            assert_eq!(first_accepted, (CURRENT_BLOCK - 999, CURRENT_BLOCK - 999 + 61));
            assert_eq!(fx.coin.logs_window(), 62);
            if capturing {
                let warns = lines("GLW1", "WARN");
                assert_eq!(warns.len(), 1, "{warns:?}");
                // The WARN reports the one reduction, to the size the node answered (1000 -> 62): the refused
                // sizes in between never were the window.
                assert!(warns[0].contains("now 62 blocks"), "{}", warns[0]);
                assert!(
                    warns[0].contains(&format!("(node {})", fx._node.url)),
                    "the node is named by host only: {}",
                    warns[0]
                );
                // INFO carries the value: once at the first query, then on the change with its cause.
                let infos = lines("GLW1", "INFO");
                let windows: Vec<&String> = infos.iter().filter(|l| l.contains("eth_getLogs window is")).collect();
                assert_eq!(windows.len(), 2, "{infos:?}");
                assert!(
                    windows[0].contains("window is 1000 blocks") && !windows[0].contains("was"),
                    "{}",
                    windows[0]
                );
                assert!(windows[1].contains("window is 62 blocks (was 1000)"), "{}", windows[1]);
                assert!(windows[1].contains("block range too large"), "{}", windows[1]);
                assert!(
                    windows[1].contains(&format!("(node {})", fx._node.url)),
                    "{}",
                    windows[1]
                );
            }
        }

        /// T17.8.2.
        #[test]
        fn t17_8_2_a_named_limit_sets_the_window_at_once() {
            let from = CURRENT_BLOCK - 3_600;
            let fx = fixture(
                "GLW2",
                1000,
                CURRENT_BLOCK,
                Some(CURRENT_BLOCK - 3_000),
                None,
                1,
                too_large_above(100, -32602, "eth_getLogs is limited to 100 blocks"),
            );
            search(&fx, from).unwrap().unwrap();
            let spend_requests: Vec<Req> = fx
                .requests()
                .into_iter()
                .filter(|r| r.event == "ReceiverSpent")
                .collect();
            assert_eq!(spend_requests[0].to - spend_requests[0].from + 1, 1000);
            assert!(spend_requests[0].refused);
            assert_eq!(spend_requests[1].to - spend_requests[1].from + 1, 100);
            assert!(!spend_requests[1].refused);
            assert_eq!(fx.coin.logs_window(), 100);
        }

        /// T17.8.3: a bare -32602 is an ordinary failure.
        #[test]
        fn t17_8_3_a_bare_invalid_params_does_not_shrink() {
            let fx = fixture("GLW3", 1000, CURRENT_BLOCK, None, None, 1, |_, _| {
                Some((-32602, "invalid params"))
            });
            let err = search(&fx, CURRENT_BLOCK - 3_600).unwrap_err();
            assert!(err.contains("invalid params"), "{err}");
            assert_eq!(fx.coin.logs_window(), 1000);
            assert_eq!(fx.requests().len(), 1, "an ordinary failure is not retried at once");
        }

        /// T17.8.3: -32005 shrinks whatever its message says.
        #[test]
        fn t17_8_3_the_code_32005_always_shrinks() {
            let fx = fixture(
                "GLW3B",
                1000,
                CURRENT_BLOCK,
                Some(CURRENT_BLOCK - 3_000),
                None,
                1,
                too_large_above(100, -32005, "something else entirely"),
            );
            search(&fx, CURRENT_BLOCK - 3_600).unwrap().unwrap();
            assert_eq!(fx.coin.logs_window(), 62);
        }

        /// T17.8.4: the payment-sent search and the V2 event search cover `[0, 2499]` in `[0, 999]`, `[1000, 1999]`,
        /// `[2000, 2499]`; the spend and refund search covers it from the tip downwards (R17.8.3a), in the windows
        /// `[1500, 2499]`, `[500, 1499]`, `[0, 499]`: inclusive, contiguous, none skipped.
        #[test]
        fn t17_8_4_the_windows_are_inclusive_and_contiguous() {
            let expected = vec![(0, 999), (1000, 1999), (2000, 2499)];
            let newest_first = vec![(1500, 2499), (500, 1499), (0, 499)];
            let fx = fixture("GLW4", 1000, 2499, None, None, 1, |_, _| None);

            assert_eq!(search(&fx, 0).unwrap(), None);
            assert_eq!(fx.windows("ReceiverSpent"), newest_first);
            assert_eq!(fx.windows("SenderRefunded"), newest_first);

            let time_lock = 1_000;
            let secret_hash = [7u8; 20];
            // CRD ch.39 R39.11.5A.4, D39.11.5A.1 (a): the contract reports the payment and the whole range holds
            // no event for it, so the answer is undetermined; the windows searched are the same.
            let err = block_on(
                fx.coin
                    .check_if_my_payment_sent(time_lock, &[], &[], &secret_hash, 0, &fx.coin.swap_contract_address())
                    .compat(),
            )
            .unwrap_err();
            assert!(err.contains("Undetermined whether the payment was sent"), "{err}");
            assert!(err.contains("no payment event was found in blocks 0 to 2499"), "{err}");
            assert_eq!(fx.windows("PaymentSent"), expected);

            // V2 search: a poll covers the same windows (the search then polls until its deadline).
            let before = fx.windows("ReceiverSpent").len();
            let swap_id = [9u8; 32];
            let err = block_on(fx.coin.find_transaction_hash_by_event(SpendTxSearchParams {
                swap_contract_address: swap_addr(),
                event_name: "ReceiverSpent",
                abi_contract: &SWAP_CONTRACT,
                swap_id: &swap_id,
                from_block: 0,
                wait_until: now_ms() / 1000 + 1,
                check_every: 0.05,
            }))
            .unwrap_err();
            assert!(matches!(err.get_inner(), FindPaymentSpendError::Timeout { .. }));
            assert_eq!(fx.windows("ReceiverSpent")[before..before + 3], expected[..]);
        }

        /// T17.8.4: `W` never exceeds the coin's `logs_block_range`.
        #[test]
        fn t17_8_4_the_window_never_exceeds_the_configured_range() {
            let fx = fixture("GLW4B", 7, 20, None, None, 1, |_, _| None);
            assert_eq!(search(&fx, 0).unwrap(), None);
            assert_eq!(fx.windows("ReceiverSpent"), vec![(14, 20), (7, 13), (0, 6)]);
            assert_eq!(fx.coin.logs_window(), 7);

            // A coin configured with a range of 0 still searches, one block at a time.
            let fx = fixture("GLW4C", 0, 2, None, None, 1, |_, _| None);
            assert_eq!(search(&fx, 0).unwrap(), None);
            assert_eq!(fx.windows("ReceiverSpent"), vec![(2, 2), (1, 1), (0, 0)]);
        }

        /// T17.8.5: the wait's first query starts at the payment's block.
        #[test]
        fn t17_8_5_the_cursor_starts_at_the_receipt_block() {
            let payment_block = CURRENT_BLOCK - 20;
            let fx = fixture(
                "GLW5",
                1000,
                CURRENT_BLOCK,
                Some(payment_block + 5),
                Some(payment_block),
                2,
                |_, _| None,
            );
            let spend = wait(&fx, now_ms() / 1000 + 60, payment_block - 3_555).unwrap();
            assert_eq!(spend, signed_eth_tx_from_bytes(SPEND_TX).unwrap().into());
            let first = fx.requests()[0].clone();
            assert_eq!((first.from, first.to), (payment_block, CURRENT_BLOCK));
            assert!(fx.requests().iter().all(|r| r.from >= payment_block));
        }

        /// R17.8.3: without a receipt the wait starts at the search's start block, and a window scanned without
        /// error is never scanned again.
        #[test]
        fn t17_8_3_the_cursor_moves_past_scanned_windows() {
            let from = CURRENT_BLOCK - 2_499;
            let fx = fixture("GLW5B", 1000, CURRENT_BLOCK, None, None, 1, |_, _| None);
            let err = wait(&fx, now_ms() / 1000 + 1, from).unwrap_err();
            assert!(format!("{err:?}").contains("Waited too long"), "{err:?}");
            assert!(fx.calls_of("eth_blockNumber") >= 2, "the wait polled more than once");
            // The first poll scans the whole range; every later poll scans only the newest blocks again (the
            // cursor stays `REORG_MARGIN_BLOCKS` short of the tip), never an older window.
            let windows = fx.windows("ReceiverSpent");
            assert_eq!(windows[..3], [
                (from, from + 999),
                (from + 1000, from + 1999),
                (from + 2000, CURRENT_BLOCK)
            ]);
            let rescanned = (CURRENT_BLOCK - REORG_MARGIN_BLOCKS + 1, CURRENT_BLOCK);
            assert!(
                windows.len() > 3 && windows[3..].iter().all(|w| *w == rescanned),
                "{windows:?}"
            );
        }

        /// T17.8.8: the newest blocks of a poll are scanned again, so a spend that a reorganization puts into the
        /// block that was scanned empty is found by the next poll.
        #[test]
        fn t17_8_8_a_reorganized_tip_block_is_scanned_again() {
            let tip = CURRENT_BLOCK;
            let payment = signed_eth_tx_from_bytes(SPENT_PAYMENT_TX).unwrap();
            let id = payment_id(&payment);
            let spend = signed_eth_tx_from_bytes(SPEND_TX).unwrap();
            let (spend_json, spend_hash) = (rpc_tx(&spend), spend.tx_hash());
            let spend_topic = topic_of("ReceiverSpent");
            let block_number_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let spend_windows = Arc::new(Mutex::new(Vec::new()));
            let (calls_h, windows_h, id_h) = (block_number_calls.clone(), spend_windows.clone(), id.clone());
            let node = spawn(move |method, params| match method {
                // Poll 1 sees the tip `tip`; from poll 2 on, the chain has been reorganized and the tip is one higher.
                "eth_blockNumber" => {
                    let n = calls_h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    json!(format!("{:#x}", if n == 0 { tip } else { tip + 1 }))
                },
                "eth_getLogs" => {
                    let (from, to) = (hex_u64(&params[0]["fromBlock"]), hex_u64(&params[0]["toBlock"]));
                    windows_h.lock().unwrap().push((from, to));
                    // After the reorganization the block `tip` carries the spend.
                    let reorganized = calls_h.load(std::sync::atomic::Ordering::SeqCst) >= 2;
                    if reorganized && (from..=to).contains(&tip) {
                        json!([{
                            "address": format!("0x{}", SWAP_CONTRACT_ADDR.to_lowercase()),
                            "topics": [spend_topic],
                            "data": format!("0x{}", hex::encode(&id_h)),
                            "blockHash": format!("0x{}", "33".repeat(32)),
                            "blockNumber": format!("{:#x}", tip),
                            "transactionHash": format!("{:#x}", spend_hash),
                            "transactionIndex": "0x0",
                            "logIndex": "0x0",
                            "removed": false,
                        }])
                    } else {
                        json!([])
                    }
                },
                "eth_getTransactionReceipt" => Json::Null,
                "eth_getTransactionByHash" => spend_json.clone(),
                "eth_call" => json!(format!("0x{}{}{:064x}", "00".repeat(32), "00".repeat(32), 1)),
                other => panic!("the scripted node does not serve `{}`", other),
            });
            let (_ctx, coin) = coin_with(&node.url, EthCoinType::Eth, "GLW8", 1000);
            let from = tip - 50;
            let found =
                block_on(coin.wait_for_payment_spend(&payment, &id, swap_addr(), now_ms() / 1000 + 60, from, 0.05))
                    .unwrap();
            assert_eq!(found, spend.into());
            // Poll 1 scanned everything up to the tip; poll 2 starts at `tip - 11` (the cursor stayed 12 blocks
            // short of the tip), not at `tip + 1`.
            let windows = spend_windows.lock().unwrap().clone();
            assert_eq!(windows, vec![(from, tip), (tip - 11, tip + 1)]);
        }

        /// A payment event that the node reports without a transaction hash is an error, not a panic.
        #[test]
        fn payment_sent_event_without_tx_hash_is_an_error() {
            let sent_topic = topic_of("PaymentSent");
            // The payment id depends on the coin, which is built after the node it talks to.
            let id_cell: Arc<Mutex<Vec<u8>>> = Arc::default();
            let id_h = id_cell.clone();
            let node = spawn(move |method, _params| match method {
                "eth_blockNumber" => json!(format!("{:#x}", CURRENT_BLOCK)),
                "eth_getLogs" => json!([{
                    "address": format!("0x{}", SWAP_CONTRACT_ADDR.to_lowercase()),
                    "topics": [sent_topic],
                    "data": format!("0x{}", hex::encode(&*id_h.lock().unwrap())),
                    "blockHash": format!("0x{}", "22".repeat(32)),
                    "blockNumber": format!("{:#x}", CURRENT_BLOCK),
                    "transactionHash": Json::Null,
                    "transactionIndex": "0x0",
                    "logIndex": "0x0",
                    "removed": false,
                }]),
                // `payments(id)`: payment hash, lock time, state.
                "eth_call" => json!(format!("0x{}{}{:064x}", "00".repeat(32), "00".repeat(32), 1)),
                other => panic!("the scripted node does not serve `{}`", other),
            });
            let (_ctx, coin) = coin_with(&node.url, EthCoinType::Eth, "GLW9", 1000);
            let (time_lock, secret_hash) = (1_000, [7u8; 20]);
            *id_cell.lock().unwrap() = coin.etomic_swap_id(time_lock, &secret_hash);
            let err = block_on(
                coin.check_if_my_payment_sent(
                    time_lock,
                    &[],
                    &[],
                    &secret_hash,
                    CURRENT_BLOCK - 10,
                    &coin.swap_contract_address(),
                )
                .compat(),
            )
            .unwrap_err();
            assert!(err.contains("payment event without a transaction hash"), "{err}");
        }

        /// R17.8.3: a window that failed is searched again by the next poll.
        #[test]
        fn t17_8_3_a_failed_window_is_not_skipped() {
            let from = CURRENT_BLOCK - 999;
            let failed_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let fx = fixture(
                "GLW5C",
                1000,
                CURRENT_BLOCK,
                Some(CURRENT_BLOCK - 10),
                None,
                1,
                move |_, _| (!failed_once.swap(true, std::sync::atomic::Ordering::SeqCst)).then_some((-32000, "boom")),
            );
            let spend = wait(&fx, now_ms() / 1000 + 60, from).unwrap();
            assert_eq!(spend, signed_eth_tx_from_bytes(SPEND_TX).unwrap().into());
            let spend_requests: Vec<Req> = fx
                .requests()
                .into_iter()
                .filter(|r| r.event == "ReceiverSpent")
                .collect();
            assert_eq!(spend_requests.len(), 2);
            assert_eq!((spend_requests[0].from, spend_requests[1].from), (from, from));
        }

        /// T17.8.6: with every query failing, the wait returns its timeout error once the deadline has passed.
        #[test]
        fn t17_8_6_the_deadline_ends_the_wait_whatever_the_nodes_answer() {
            let payment = signed_eth_tx_from_bytes(SPENT_PAYMENT_TX).unwrap();
            let id = payment_id(&payment);
            let failing = spawn(|_, _| json!({"__rpc_error": {"code": -32000, "message": "boom"}}));
            for url in [failing.url.as_str(), "http://127.0.0.1:1"] {
                let (_ctx, coin) = coin_with(url, EthCoinType::Eth, "GLW6", 1000);
                for wait_until in [now_ms() / 1000 - 1, now_ms() / 1000 + 1] {
                    let started = std::time::Instant::now();
                    let err = block_on(coin.wait_for_payment_spend(&payment, &id, swap_addr(), wait_until, 1, 0.05))
                        .unwrap_err();
                    assert!(format!("{err:?}").contains("Waited too long"), "{err:?}");
                    assert!(
                        started.elapsed() < std::time::Duration::from_secs(8),
                        "the wait overran"
                    );
                }
            }
        }

        /// T17.8.6: a poll far behind the tip does not scan every window past the deadline.
        #[test]
        fn t17_8_6_the_deadline_is_checked_between_windows() {
            let tip = CURRENT_BLOCK;
            let from = tip - 1_000_000;
            // 1,000 windows of 1,000 blocks; the node takes 20 ms per window, so a full scan would take 20 s.
            let fx = fixture("GLW6B", 1000, tip, None, None, 1, |_, _| {
                std::thread::sleep(std::time::Duration::from_millis(20));
                None
            });
            let started = std::time::Instant::now();
            let err = wait(&fx, now_ms() / 1000, from).unwrap_err();
            assert!(format!("{err:?}").contains("Waited too long"), "{err:?}");
            let scanned = fx.windows("ReceiverSpent").len();
            assert!(scanned >= 1, "the first window of a poll is always scanned");
            assert!(scanned < 200, "the scan went on past the deadline: {scanned} windows");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(8),
                "the wait overran"
            );
        }

        /// R17.8.3: a spend found in the window just scanned wins over the deadline.
        #[test]
        fn t17_8_6_a_spend_found_in_the_last_window_wins_over_the_deadline() {
            let fx = fixture(
                "GLW6C",
                1000,
                CURRENT_BLOCK,
                Some(CURRENT_BLOCK - 10),
                None,
                1,
                |_, _| None,
            );
            let spend = wait(&fx, now_ms() / 1000 - 1, CURRENT_BLOCK - 100).unwrap();
            assert_eq!(spend, signed_eth_tx_from_bytes(SPEND_TX).unwrap().into());
        }

        /// R17.8.3: a known spend whose transaction cannot be fetched is named in the timeout error.
        #[test]
        fn t17_8_6_the_timeout_names_a_known_spend() {
            let spend_hash = signed_eth_tx_from_bytes(SPEND_TX).unwrap().tx_hash();
            let fx = fixture_with(
                "GLW6D",
                1000,
                CURRENT_BLOCK,
                Some(CURRENT_BLOCK - 10),
                None,
                2,
                false,
                |_, _| None,
            );
            let err = wait(&fx, now_ms() / 1000 + 1, CURRENT_BLOCK - 100).unwrap_err();
            let text = format!("{err:?}");
            assert!(text.contains("Waited too long"), "{text}");
            assert!(
                text.contains(&format!("(spend {:02x} found but not fetched)", spend_hash)),
                "{text}"
            );
            // Without a known spend the text carries no such note.
            let fx = fixture("GLW6E", 1000, CURRENT_BLOCK, None, None, 1, |_, _| None);
            let err = wait(&fx, now_ms() / 1000 - 1, CURRENT_BLOCK - 100).unwrap_err();
            assert!(!format!("{err:?}").contains("found but not fetched"), "{err:?}");
        }

        /// T17.8.7: the contract reports the payment as spent while the logs keep failing: one WARN.
        #[test]
        fn t17_8_7_a_spent_state_without_a_returned_spend_warns_once() {
            let capturing = install_log_capture();
            let fx = fixture("GLW7", 1000, CURRENT_BLOCK, None, None, 2, |_, _| {
                Some((-32000, "boom"))
            });
            let err = wait(&fx, now_ms() / 1000 + 1, CURRENT_BLOCK - 100).unwrap_err();
            assert!(format!("{err:?}").contains("Waited too long"), "{err:?}");
            assert!(fx.requests().len() >= 2, "the logs were queried on more than one poll");
            if capturing {
                let warns = lines("GLW7", "WARN");
                assert_eq!(warns.len(), 1, "{warns:?}");
                assert!(warns[0].contains("reports the payment"), "{}", warns[0]);
            }
        }

        // ---- CRD ch.17 R17.8.3a: the search for a spend or refund of a V1 payment, and the V2 cursor ----

        fn payment_key(fx: &Fixture) -> crate::eth::PaymentKey { (swap_addr(), fx.id.clone()) }

        fn spend_found() -> FoundSwapTxSpend {
            FoundSwapTxSpend::Spent(signed_eth_tx_from_bytes(SPEND_TX).unwrap().into())
        }

        /// Lets a test cut a search short: the node answers the requests up to a limit as usual, and then holds
        /// every further request for a while and refuses it, so that a request left behind by a dropped search
        /// is not recorded as a scanned window.
        struct Gate {
            calls: Arc<AtomicUsize>,
            limit: Arc<AtomicUsize>,
        }

        fn gate() -> (Gate, impl Fn(u64, u64) -> Refusal + Send + Sync + 'static) {
            let calls = Arc::new(AtomicUsize::new(0));
            let limit = Arc::new(AtomicUsize::new(usize::MAX));
            let (calls_h, limit_h) = (calls.clone(), limit.clone());
            let refuse = move |_: u64, _: u64| {
                if calls_h.fetch_add(1, AtomicOrder::SeqCst) >= limit_h.load(AtomicOrder::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    Some((-32000, "the caller has gone"))
                } else {
                    None
                }
            };
            (Gate { calls, limit }, refuse)
        }

        /// Runs the search and drops its future once it has scanned `windows` windows without finding anything
        /// (each costs two requests, the spend query and the refund query) and has started on the next one: a
        /// caller whose budget ends in the middle of the search.
        fn search_cut_after(fx: &Fixture, gate: &Gate, from_block: u64, windows: usize) {
            use futures::future::{select, Either};

            let limit = gate.calls.load(AtomicOrder::SeqCst) + 2 * windows;
            gate.limit.store(limit, AtomicOrder::SeqCst);
            block_on(async {
                let search = fx
                    .coin
                    .search_for_swap_tx_spend(SPENT_PAYMENT_TX, swap_addr(), from_block);
                let watch = async {
                    while fx.started.load(AtomicOrder::SeqCst) <= limit {
                        Timer::sleep(0.001).await;
                    }
                };
                futures::pin_mut!(search, watch);
                match select(search, watch).await {
                    Either::Left((done, _)) => panic!("the search ended before it was cut: {done:?}"),
                    Either::Right(_) => (),
                }
            });
            // Let the node finish the held request, then let the next call run freely.
            std::thread::sleep(std::time::Duration::from_millis(500));
            gate.limit.store(usize::MAX, AtomicOrder::SeqCst);
        }

        /// T17.8.9: a spend near the tip is found within the first windows, on a node that limits ranges to 100
        /// blocks, however far below the tip the payment is.
        #[test]
        fn t17_8_9_a_late_spend_is_found_in_the_top_windows() {
            let tip = CURRENT_BLOCK;
            let payment_block = tip - 18_000;

            // The spend is 50 blocks below the tip: the first window holds it, and nothing else is queried.
            let fx = fixture(
                "GLW9",
                100,
                tip,
                Some(tip - 50),
                Some(payment_block),
                1,
                too_large_above(100, -32602, "block range too large"),
            );
            assert_eq!(search(&fx, payment_block - 500).unwrap(), Some(spend_found()));
            assert_eq!(fx.requests().iter().filter(|r| r.refused).count(), 0);
            assert_eq!(fx.windows("ReceiverSpent"), vec![(tip - 99, tip)]);
            assert!(fx.windows("SenderRefunded").is_empty());

            // The spend is 250 blocks below the tip: three windows from the tip downwards, and the refund query of
            // the windows above it.
            let fx = fixture(
                "GLW9B",
                100,
                tip,
                Some(tip - 250),
                Some(payment_block),
                1,
                too_large_above(100, -32602, "block range too large"),
            );
            assert_eq!(search(&fx, payment_block - 500).unwrap(), Some(spend_found()));
            assert_eq!(fx.windows("ReceiverSpent"), vec![
                (tip - 99, tip),
                (tip - 199, tip - 100),
                (tip - 299, tip - 200)
            ]);
            assert_eq!(fx.windows("SenderRefunded"), vec![
                (tip - 99, tip),
                (tip - 199, tip - 100)
            ]);
            // The window that carried the spend is not recorded as scanned: a failure to fetch the transaction
            // must not lose it.
            assert_eq!(fx.coin.logs_window.scanned_intervals(&payment_key(&fx)), vec![(
                tip - 199,
                tip - 12
            )]);

            // With a coin configured for 1,000 blocks the node's refusal is met in the first window, and nothing
            // below that window is queried.
            let fx = fixture(
                "GLW9C",
                1000,
                tip,
                Some(tip - 50),
                Some(payment_block),
                1,
                too_large_above(100, -32602, "block range too large"),
            );
            assert_eq!(search(&fx, payment_block - 500).unwrap(), Some(spend_found()));
            assert!(fx.requests().iter().all(|r| r.from >= tip - 999));
        }

        /// Without a receipt the start block bounds the search below.
        #[test]
        fn t17_8_9_the_start_block_bounds_the_search_without_a_receipt() {
            let tip = CURRENT_BLOCK;
            let fx = fixture("GLW9D", 100, tip, None, None, 1, |_, _| None);
            assert_eq!(search(&fx, tip - 250).unwrap(), None);
            assert_eq!(fx.windows("ReceiverSpent"), vec![
                (tip - 99, tip),
                (tip - 199, tip - 100),
                (tip - 250, tip - 200)
            ]);
        }

        /// The search's low end is 12 blocks below the receipt's block (R17.8.3a, T17.8.13), and the receipt is read
        /// once per payment.
        #[test]
        fn t17_8_9_the_low_end_is_twelve_below_the_receipt_block_and_the_receipt_is_read_once() {
            let tip = CURRENT_BLOCK;
            let fx = fixture("GLW9E", 100, tip, None, Some(tip - 150), 1, |_, _| None);
            assert_eq!(search(&fx, tip - 10_000).unwrap(), None);
            assert_eq!(fx.windows("ReceiverSpent"), vec![
                (tip - 99, tip),
                (tip - 150 - REORG_MARGIN_BLOCKS, tip - 100)
            ]);
            assert_eq!(search(&fx, tip - 10_000).unwrap(), None);
            assert_eq!(fx.calls_of("eth_getTransactionReceipt"), 1);

            // The start block still bounds the search when it is higher than that.
            let fx = fixture("GLW9F", 100, tip, None, Some(tip - 150), 1, |_, _| None);
            assert_eq!(search(&fx, tip - 120).unwrap(), None);
            assert_eq!(fx.windows("ReceiverSpent"), vec![
                (tip - 99, tip),
                (tip - 120, tip - 100)
            ]);
        }

        /// Cancellation: a call dropped after K windows leaves the scanned interval covering exactly those K
        /// windows, less the newest 12 blocks of its tip.
        #[test]
        fn t17_8_10_a_cut_call_keeps_the_windows_it_scanned() {
            let tip = 10_000;
            let (gate, refuse) = gate();
            let fx = fixture("GLW10C", 100, tip, None, Some(1_000), 1, refuse);
            assert_eq!(fx.coin.logs_window.scanned_intervals(&payment_key(&fx)), vec![]);

            search_cut_after(&fx, &gate, 500, 3);
            assert_eq!(fx.coin.logs_window.scanned_intervals(&payment_key(&fx)), vec![(
                tip - 299,
                tip - REORG_MARGIN_BLOCKS
            )]);
            assert_eq!(fx.windows("ReceiverSpent"), vec![
                (tip - 99, tip),
                (tip - 199, tip - 100),
                (tip - 299, tip - 200)
            ]);
        }

        /// T17.8.10: an early spend in a range larger than one call can scan is found by a later call, and no
        /// window is queried twice except the newest 12 blocks of a call. Blocks added between calls are scanned
        /// first.
        #[test]
        fn t17_8_10_a_later_call_continues_where_the_earlier_ones_stopped() {
            let tip = 10_000;
            let (gate, refuse) = gate();
            // The payment is in block 1,000 and the spend in block 1,050: 91 windows of 100 blocks from the tip.
            let fx = fixture("GLW10", 100, tip, Some(1_050), Some(1_000), 1, refuse);

            // Call 1 is cut after 5 windows.
            search_cut_after(&fx, &gate, 500, 5);
            let after_first = fx.windows("ReceiverSpent").len();
            assert_eq!(after_first, 5);
            assert_eq!(fx.windows("ReceiverSpent")[0], (tip - 99, tip));

            // Thirty blocks are added; call 2 is cut after 7 windows. It scans the added blocks first, together with
            // the newest 12 blocks of call 1.
            fx.tip.store(tip + 30, AtomicOrder::SeqCst);
            search_cut_after(&fx, &gate, 500, 7);
            let windows = fx.windows("ReceiverSpent");
            assert_eq!(windows.len(), 5 + 7);
            assert_eq!(windows[after_first], (tip - REORG_MARGIN_BLOCKS + 1, tip + 30));
            assert_eq!(windows[after_first + 1], (tip - 599, tip - 500));

            // Call 3 runs to the end and finds the spend; it again starts with the newest 12 blocks.
            let before_third = windows.len();
            assert_eq!(search(&fx, 500).unwrap(), Some(spend_found()));
            let windows = fx.windows("ReceiverSpent");
            assert_eq!(windows[before_third], (tip + 30 - REORG_MARGIN_BLOCKS + 1, tip + 30));
            assert_eq!(windows[before_third + 1], (tip - 1_199, tip - 1_100));

            // Across the three calls, a block is queried once, except the newest 12 blocks of the first two calls.
            let mut times = std::collections::HashMap::<u64, usize>::new();
            for (from, to) in &windows {
                for block in *from..=*to {
                    *times.entry(block).or_default() += 1;
                }
            }
            for (block, count) in times {
                let rescanned = (tip - REORG_MARGIN_BLOCKS + 1..=tip).contains(&block)
                    || (tip + 30 - REORG_MARGIN_BLOCKS + 1..=tip + 30).contains(&block);
                assert_eq!(count, if rescanned { 2 } else { 1 }, "block {block}");
            }
        }

        /// R17.8.3a: when a call has scanned the whole range down to the low end with nothing found, the record of
        /// the payment is dropped: the next call scans the whole range again, newest first, and still answers `None`.
        #[test]
        fn t17_8_10_a_full_pass_without_a_result_drops_the_record() {
            let fx = fixture("GLW10B", 1000, 2499, None, None, 1, |_, _| None);
            let newest_first = vec![(1500, 2499), (500, 1499), (0, 499)];
            assert_eq!(search(&fx, 0).unwrap(), None);
            assert_eq!(fx.windows("ReceiverSpent"), newest_first);
            assert_eq!(fx.coin.logs_window.scanned_intervals(&payment_key(&fx)), vec![]);

            assert_eq!(search(&fx, 0).unwrap(), None);
            assert_eq!(fx.windows("ReceiverSpent")[3..], newest_first[..]);
            assert_eq!(fx.windows("SenderRefunded")[3..], newest_first[..]);

            fx.tip.store(2510, AtomicOrder::SeqCst);
            assert_eq!(search(&fx, 0).unwrap(), None);
            assert_eq!(fx.windows("ReceiverSpent")[6], (1511, 2510));
        }

        /// A window that failed is not recorded as scanned: the next call scans it.
        #[test]
        fn t17_8_10_a_failed_window_is_scanned_by_the_next_call() {
            let tip = 5_000;
            let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
            let failing_h = failing.clone();
            let fx = fixture("GLW10D", 1000, tip, None, None, 1, move |from, _| {
                (from < 4_000 && failing_h.load(AtomicOrder::SeqCst)).then_some((-32000, "boom"))
            });
            let err = search(&fx, 0).unwrap_err();
            assert!(err.contains("boom"), "{err}");
            // The newest window was scanned; the failed one was not.
            assert_eq!(fx.coin.logs_window.scanned_intervals(&payment_key(&fx)), vec![(
                tip - 999,
                tip - REORG_MARGIN_BLOCKS
            )]);
            failing.store(false, AtomicOrder::SeqCst);
            assert_eq!(search(&fx, 0).unwrap(), None);
            let windows = fx.windows("ReceiverSpent");
            // First call: the newest window, then the failed one (not counted: refused). Second call: the newest 12
            // blocks, then the window below the one scanned by the first call, and so on down to block 0.
            assert_eq!(windows[0], (tip - 999, tip));
            assert_eq!(windows[1], (tip - REORG_MARGIN_BLOCKS + 1, tip));
            assert_eq!(windows[2], (tip - 1_999, tip - 1_000));
        }

        /// T17.8.12: a block within 12 of the tip, scanned empty and then served with the spend, is found by the
        /// next call. The first call is cut short, so its record is kept.
        #[test]
        fn t17_8_12_a_reorganized_block_is_found_by_the_next_search() {
            let tip = 10_000;
            let (gate, refuse) = gate();
            let fx = fixture("GLW12", 100, tip, None, Some(1_000), 1, refuse);
            search_cut_after(&fx, &gate, 500, 2);
            let first = fx.windows("ReceiverSpent").len();
            assert_eq!(first, 2);

            fx.spend_block.store(tip - 3, AtomicOrder::SeqCst);
            assert_eq!(search(&fx, 500).unwrap(), Some(spend_found()));
            assert_eq!(fx.windows("ReceiverSpent")[first..], [(
                tip - REORG_MARGIN_BLOCKS + 1,
                tip
            )]);
        }

        /// T17.8.11: across the polls of the V2 funding-spend search, a window is queried once, except the newest
        /// 12 blocks of a poll.
        #[test]
        fn t17_8_11_the_v2_search_scans_each_window_once() {
            let tip = 999;
            let fx = fixture("GLW11", 100, tip, None, None, 1, |_, _| None);
            let swap_id = [9u8; 32];
            let err = block_on(fx.coin.find_transaction_hash_by_event(SpendTxSearchParams {
                swap_contract_address: swap_addr(),
                event_name: "ReceiverSpent",
                abi_contract: &SWAP_CONTRACT,
                swap_id: &swap_id,
                from_block: 0,
                wait_until: now_ms() / 1000 + 1,
                check_every: 0.05,
            }))
            .unwrap_err();
            assert!(matches!(err.get_inner(), FindPaymentSpendError::Timeout { .. }));
            let windows = fx.windows("ReceiverSpent");
            let first_poll: Vec<(u64, u64)> = (0..10).map(|i| (i * 100, i * 100 + 99)).collect();
            assert_eq!(windows[..10], first_poll[..]);
            let rescanned = (tip - REORG_MARGIN_BLOCKS + 1, tip);
            assert!(
                windows.len() > 11 && windows[10..].iter().all(|w| *w == rescanned),
                "{windows:?}"
            );
        }

        /// T17.8.12: the same for the V2 search: the poll after the one that scanned a block empty finds the event
        /// that a reorganization put into it.
        #[test]
        fn t17_8_12_a_reorganized_block_is_found_by_the_next_v2_poll() {
            let tip = 250;
            let spend = signed_eth_tx_from_bytes(SPEND_TX).unwrap();
            let flip: Arc<Mutex<Option<Arc<AtomicU64>>>> = Arc::new(Mutex::new(None));
            let (flip_h, calls) = (flip.clone(), Arc::new(AtomicUsize::new(0)));
            // The first poll is three windows, one request each (the V2 search asks for one event). The fourth
            // request, the first of the second poll, is answered after the chain has been reorganized.
            let fx = fixture("GLW12B", 100, tip, None, None, 1, move |_, _| {
                if calls.fetch_add(1, AtomicOrder::SeqCst) == 3 {
                    if let Some(spend_block) = flip_h.lock().unwrap().as_ref() {
                        spend_block.store(tip - 5, AtomicOrder::SeqCst);
                    }
                }
                None
            });
            *flip.lock().unwrap() = Some(fx.spend_block.clone());
            let swap_id: [u8; 32] = fx.id.clone().try_into().unwrap();
            let found = block_on(fx.coin.find_transaction_hash_by_event(SpendTxSearchParams {
                swap_contract_address: swap_addr(),
                event_name: "ReceiverSpent",
                abi_contract: &SWAP_CONTRACT,
                swap_id: &swap_id,
                from_block: 0,
                wait_until: now_ms() / 1000 + 30,
                check_every: 0.05,
            }))
            .unwrap();
            assert_eq!(found, spend.tx_hash());
            assert_eq!(fx.windows("ReceiverSpent"), vec![
                (0, 99),
                (100, 199),
                (200, 250),
                (tip - REORG_MARGIN_BLOCKS + 1, tip)
            ]);
        }

        /// A node whose request closure sets `spend_block` / `hash_served` of the fixture when it sees its n-th
        /// `eth_getLogs` (0-based), before it answers: the fixture does not exist yet when the closure is built, so
        /// the closure reaches the cells through this slot.
        type Slot = Arc<Mutex<Option<(Arc<AtomicU64>, Arc<std::sync::atomic::AtomicBool>)>>>;

        fn on_request(
            slot: &Slot,
            at: usize,
            action: impl Fn(&AtomicU64, &std::sync::atomic::AtomicBool) + Send + Sync + 'static,
        ) -> impl Fn(u64, u64) -> Refusal + Send + Sync + 'static {
            let (slot, calls) = (slot.clone(), Arc::new(AtomicUsize::new(0)));
            move |_, _| {
                if calls.fetch_add(1, AtomicOrder::SeqCst) == at {
                    if let Some((spend_block, hash_served)) = slot.lock().unwrap().as_ref() {
                        action(spend_block, hash_served);
                    }
                }
                None
            }
        }

        fn fill(slot: &Slot, fx: &Fixture) {
            *slot.lock().unwrap() = Some((fx.spend_block.clone(), fx.hash_served.clone()));
        }

        /// T17.8.13: the node answers the window that holds the spend as empty once, then correctly. The search of
        /// R17.8.3a ends its first pass with `None` and drops its record, so the next call finds the spend.
        #[test]
        fn t17_8_13_a_lagging_node_costs_the_search_one_more_pass() {
            let tip = 2_000;
            let fx = fixture("GLW13", 1000, tip, None, None, 1, |_, _| None);
            assert_eq!(search(&fx, 0).unwrap(), None);
            assert_eq!(fx.coin.logs_window.scanned_intervals(&payment_key(&fx)), vec![]);
            // The node now answers the window holding the spend (block 500) correctly.
            fx.spend_block.store(500, AtomicOrder::SeqCst);
            assert_eq!(search(&fx, 0).unwrap(), Some(spend_found()));
        }

        /// T17.8.13: the V1 wait finds the spend after its cursor has gone back to its start. The reset interval is
        /// shortened for the test; the default is a minute.
        #[test]
        fn t17_8_13_the_v1_wait_finds_the_spend_after_the_cursor_goes_back() {
            let tip = 250;
            let slot: Slot = Default::default();
            // Poll 1 is three requests (the wait asks for the spend only). From the fourth request on the node
            // serves the spend in block 50, which the cursor has passed.
            let fx = fixture(
                "GLW13B",
                100,
                tip,
                None,
                None,
                1,
                on_request(&slot, 3, |spend, _| spend.store(50, AtomicOrder::SeqCst)),
            );
            fill(&slot, &fx);
            fx.coin.logs_window.set_cursor_reset_every_ms(150);
            let spend = wait(&fx, now_ms() / 1000 + 30, 0).unwrap();
            assert_eq!(spend, signed_eth_tx_from_bytes(SPEND_TX).unwrap().into());
            let windows = fx.windows("ReceiverSpent");
            assert_eq!(windows[..3], [(0, 99), (100, 199), (200, 250)]);
            assert!(
                windows[3..windows.len() - 1].iter().all(|w| *w == (239, 250)),
                "{windows:?}"
            );
            assert_eq!(windows[windows.len() - 1], (0, 99));
        }

        /// T17.8.13: the same for the V2 search.
        #[test]
        fn t17_8_13_the_v2_search_finds_the_event_after_the_cursor_goes_back() {
            let tip = 250;
            let slot: Slot = Default::default();
            let fx = fixture(
                "GLW13C",
                100,
                tip,
                None,
                None,
                1,
                on_request(&slot, 3, |spend, _| spend.store(50, AtomicOrder::SeqCst)),
            );
            fill(&slot, &fx);
            fx.coin.logs_window.set_cursor_reset_every_ms(150);
            let swap_id: [u8; 32] = fx.id.clone().try_into().unwrap();
            let found = block_on(fx.coin.find_transaction_hash_by_event(SpendTxSearchParams {
                swap_contract_address: swap_addr(),
                event_name: "ReceiverSpent",
                abi_contract: &SWAP_CONTRACT,
                swap_id: &swap_id,
                from_block: 0,
                wait_until: now_ms() / 1000 + 30,
                check_every: 0.05,
            }))
            .unwrap();
            assert_eq!(found, signed_eth_tx_from_bytes(SPEND_TX).unwrap().tx_hash());
            let windows = fx.windows("ReceiverSpent");
            assert_eq!(windows[..3], [(0, 99), (100, 199), (200, 250)]);
            assert_eq!(windows[windows.len() - 1], (0, 99));
        }

        /// With the default interval of a minute the cursor does not go back within a short wait.
        #[test]
        fn t17_8_13_the_cursor_goes_back_at_most_once_per_interval() {
            let fx = fixture("GLW13D", 100, 250, None, None, 1, |_, _| None);
            assert_eq!(fx.coin.logs_window.cursor_reset_every_ms(), 60_000);
            let err = wait(&fx, now_ms() / 1000 + 1, 0).unwrap_err();
            assert!(format!("{err:?}").contains("Waited too long"), "{err:?}");
            let windows = fx.windows("ReceiverSpent");
            assert_eq!(windows[..3], [(0, 99), (100, 199), (200, 250)]);
            assert!(windows[3..].iter().all(|w| *w == (239, 250)), "{windows:?}");
        }

        /// T17.8.13: a V2 event without a transaction hash is not passed by the cursor; the next poll searches the
        /// window again and finds the event once the node serves the hash.
        #[test]
        fn t17_8_13_a_v2_event_without_a_hash_is_searched_again() {
            let tip = 250;
            let slot: Slot = Default::default();
            let fx = fixture(
                "GLW13E",
                100,
                tip,
                Some(245),
                None,
                1,
                // The third request answers the log without a hash; the fourth, the retry, with it.
                on_request(&slot, 3, |_, hash| hash.store(true, AtomicOrder::SeqCst)),
            );
            fx.hash_served.store(false, AtomicOrder::SeqCst);
            fill(&slot, &fx);
            let swap_id: [u8; 32] = fx.id.clone().try_into().unwrap();
            let found = block_on(fx.coin.find_transaction_hash_by_event(SpendTxSearchParams {
                swap_contract_address: swap_addr(),
                event_name: "ReceiverSpent",
                abi_contract: &SWAP_CONTRACT,
                swap_id: &swap_id,
                from_block: 0,
                wait_until: now_ms() / 1000 + 30,
                check_every: 0.05,
            }))
            .unwrap();
            assert_eq!(found, signed_eth_tx_from_bytes(SPEND_TX).unwrap().tx_hash());
            assert_eq!(fx.windows("ReceiverSpent"), vec![
                (0, 99),
                (100, 199),
                (200, 250),
                (200, 250)
            ]);
        }

        /// A V2 search whose every read fails answers an undetermined transport error with a fixed text, at once,
        /// and never "timed out".
        #[test]
        fn the_v2_search_with_every_read_failing_is_an_error_and_not_a_timeout() {
            let fx = fixture("GLW14", 100, 250, None, None, 1, |_, _| {
                Some((-32000, "node host.example refused"))
            });
            let swap_id = [9u8; 32];
            let err = block_on(fx.coin.find_transaction_hash_by_event(SpendTxSearchParams {
                swap_contract_address: swap_addr(),
                event_name: "ReceiverSpent",
                abi_contract: &SWAP_CONTRACT,
                swap_id: &swap_id,
                from_block: 0,
                wait_until: now_ms() / 1000 + 30,
                check_every: 0.05,
            }))
            .unwrap_err();
            match err.get_inner() {
                FindPaymentSpendError::Transport(text) => {
                    assert!(coins_is_undetermined(text), "{text}");
                    assert!(!text.contains("host.example"), "{text}");
                },
                other => panic!("a failed read is expected to be a transport error, got {other:?}"),
            }
            let asked: Vec<Req> = fx
                .requests()
                .into_iter()
                .filter(|r| r.event == "ReceiverSpent")
                .collect();
            assert_eq!(asked.len(), 1, "a failed read ends the call");
            assert!(asked[0].refused);
        }

        fn coins_is_undetermined(text: &str) -> bool { crate::swap_evidence::is_undetermined(text) }
    }
}

#[test]
fn test_withdraw_impl_manual_fee() {
    let (ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None);

    evm_withdraw_balance.mock_safe(|_, _| {
        let balance = wei_from_big_decimal(&1000000000.into(), 18).unwrap();
        MockResult::Return(Box::new(futures01::future::ok(balance)))
    });
    EthCoin::nonce_for_build.mock_safe(|_, _, _, _| MockResult::Return(Box::new(futures01::future::ok(0.into()))));

    let withdraw_req = WithdrawRequest {
        memo: None,
        expiration_seconds: None,
        fee_method: None,
        gasless: None,
        amount: 1.into(),
        from: None,
        to: "0x7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94".to_string(),
        coin: "ETH".to_string(),
        max: false,
        fee: Some(WithdrawFee::EthGas {
            gas: 150000,
            gas_price: 1.into(),
        }),
    };
    let tx_details = block_on(withdraw_impl(ctx, coin.clone(), withdraw_req)).unwrap();
    let expected = Some(
        EthTxFeeDetails {
            coin: "ETH".into(),
            gas_price: "0.000000001".parse().unwrap(),
            gas: 150000,
            total_fee: "0.00015".parse().unwrap(),
        }
        .into(),
    );
    assert_eq!(expected, tx_details.fee_details);
}

#[test]
fn test_withdraw_impl_fee_details() {
    let (ctx, coin) = eth_coin_for_test(
        EthCoinType::Erc20 {
            platform: "ETH".to_string(),
            token_addr: Address::from_slice(&hex::decode("2b294F029Fde858b2c62184e8390591755521d8E").unwrap()),
        },
        vec!["http://dummy.dummy".into()],
        None,
    );

    evm_withdraw_balance.mock_safe(|_, _| {
        let balance = wei_from_big_decimal(&1000000000.into(), 18).unwrap();
        MockResult::Return(Box::new(futures01::future::ok(balance)))
    });
    EthCoin::nonce_for_build.mock_safe(|_, _, _, _| MockResult::Return(Box::new(futures01::future::ok(0.into()))));

    let withdraw_req = WithdrawRequest {
        memo: None,
        expiration_seconds: None,
        fee_method: None,
        gasless: None,
        amount: 1.into(),
        from: None,
        to: "0x7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94".to_string(),
        coin: "ETH".to_string(),
        max: false,
        fee: Some(WithdrawFee::EthGas {
            gas: 150000,
            gas_price: 1.into(),
        }),
    };
    let tx_details = block_on(withdraw_impl(ctx, coin.clone(), withdraw_req)).unwrap();
    let expected = Some(
        EthTxFeeDetails {
            coin: "ETH".into(),
            gas_price: "0.000000001".parse().unwrap(),
            gas: 150000,
            total_fee: "0.00015".parse().unwrap(),
        }
        .into(),
    );
    assert_eq!(expected, tx_details.fee_details);
}

#[test]
fn test_withdraw_impl_refuses_the_cosmos_fee_forms() {
    // CRD ch.49 R49.28, R49.29: the two Cosmos fee forms are a fee type an EVM coin does not take, so they are the
    // invalid-fee-policy error, not ignored and not read as an `EthGas` descriptor.
    let (ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None);

    evm_withdraw_balance.mock_safe(|_, _| {
        let balance = wei_from_big_decimal(&1000000000.into(), 18).unwrap();
        MockResult::Return(Box::new(futures01::future::ok(balance)))
    });
    get_addr_nonce.mock_safe(|_, _, _| MockResult::Return(Box::new(futures01::future::ok(0.into()))));

    for fee in [
        WithdrawFee::CosmosGas {
            gas_limit: 125_000,
            gas_price: 0.03,
        },
        WithdrawFee::CosmosGasPriority {
            gas_limit: 125_000,
            gas_price_option: crate::CosmosGasPriceOption::High,
        },
    ] {
        let withdraw_req = WithdrawRequest {
            memo: None,
            expiration_seconds: None,
            fee_method: None,
            gasless: None,
            amount: 1.into(),
            from: None,
            to: "0x7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94".to_string(),
            coin: "ETH".to_string(),
            max: false,
            fee: Some(fee),
        };
        let err = block_on(withdraw_impl(ctx.clone(), coin.clone(), withdraw_req)).unwrap_err();
        assert!(matches!(err.into_inner(), WithdrawError::InvalidFeePolicy(_)));
    }
}

#[test]
fn test_withdraw_impl_refuses_the_tron_fee_form() {
    // CRD ch.21 R-WP6, ch.49 R49.27a: the `Tron` fee form is a fee type an EVM coin does not take, so it is the
    // invalid-fee-policy error, not ignored and not read as an `EthGas` descriptor.
    let (ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None);

    evm_withdraw_balance.mock_safe(|_, _| {
        let balance = wei_from_big_decimal(&1000000000.into(), 18).unwrap();
        MockResult::Return(Box::new(futures01::future::ok(balance)))
    });
    get_addr_nonce.mock_safe(|_, _, _| MockResult::Return(Box::new(futures01::future::ok(0.into()))));

    let withdraw_req = WithdrawRequest {
        memo: None,
        expiration_seconds: None,
        fee_method: None,
        gasless: None,
        amount: 1.into(),
        from: None,
        to: "0x7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94".to_string(),
        coin: "ETH".to_string(),
        max: false,
        fee: Some(WithdrawFee::Tron),
    };
    let err = block_on(withdraw_impl(ctx, coin, withdraw_req)).unwrap_err();
    assert!(matches!(err.into_inner(), WithdrawError::InvalidFeePolicy(_)));
}

#[test]
fn task_withdraw_evm_native_accepts_omitted_from_sender() {
    let (_ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None);
    let withdraw_req = WithdrawRequest {
        memo: None,
        expiration_seconds: None,
        fee_method: None,
        gasless: None,
        amount: 1.into(),
        from: None,
        to: "0x7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94".to_string(),
        coin: "JST".to_string(),
        max: false,
        fee: Some(WithdrawFee::EthGas {
            gas: 150000,
            gas_price: 1.into(),
        }),
    };

    validate_evm_withdraw_request(&coin, &withdraw_req).unwrap();
}

#[test]
fn task_withdraw_evm_token_accepts_omitted_from_sender() {
    let (_ctx, coin) = eth_coin_for_test(
        EthCoinType::Erc20 {
            platform: "ETH".to_string(),
            token_addr: Address::from_slice(&hex::decode("2b294F029Fde858b2c62184e8390591755521d8E").unwrap()),
        },
        vec!["http://dummy.dummy".into()],
        None,
    );
    let withdraw_req = WithdrawRequest {
        memo: None,
        expiration_seconds: None,
        fee_method: None,
        gasless: None,
        amount: 1.into(),
        from: None,
        to: "0x7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94".to_string(),
        coin: "JST".to_string(),
        max: false,
        fee: Some(WithdrawFee::EthGas {
            gas: 150000,
            gas_price: 1.into(),
        }),
    };

    validate_evm_withdraw_request(&coin, &withdraw_req).unwrap();
}

#[test]
fn task_withdraw_evm_token_explicit_hd_from_resolves_selected_sender() {
    let (ctx, coin, selected_addr) = eth_hd_coin_for_test(EthCoinType::Erc20 {
        platform: "ETH".to_string(),
        token_addr: Address::from_slice(&hex::decode("2b294F029Fde858b2c62184e8390591755521d8E").unwrap()),
    });
    let withdraw_req = WithdrawRequest {
        memo: None,
        expiration_seconds: None,
        fee_method: None,
        gasless: None,
        amount: 1.into(),
        from: Some(crate::WithdrawFrom::AddressId(crate::HDAddressId {
            account_id: 0,
            chain: Bip44Chain::External,
            address_id: 1,
        })),
        to: "0x7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94".to_string(),
        coin: "ETH".to_string(),
        max: false,
        fee: Some(WithdrawFee::EthGas {
            gas: 150000,
            gas_price: 1.into(),
        }),
    };

    validate_evm_withdraw_request(&coin, &withdraw_req).unwrap();
    let sender = block_on(resolve_evm_withdraw_sender(&ctx, &coin, &withdraw_req)).unwrap();

    assert_eq!(sender.address(), selected_addr);
}

#[test]
fn direct_withdraw_evm_explicit_hd_from_signs_with_selected_sender() {
    let (ctx, coin, selected_addr) = eth_hd_coin_for_test(EthCoinType::Eth);
    let withdraw_req = WithdrawRequest {
        memo: None,
        expiration_seconds: None,
        fee_method: None,
        gasless: None,
        amount: 1.into(),
        from: Some(crate::WithdrawFrom::AddressId(crate::HDAddressId {
            account_id: 0,
            chain: Bip44Chain::External,
            address_id: 1,
        })),
        to: "0x7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94".to_string(),
        coin: "ETH".to_string(),
        max: false,
        fee: Some(WithdrawFee::EthGas {
            gas: 150000,
            gas_price: 1.into(),
        }),
    };

    evm_withdraw_balance.mock_safe(move |_, sender| {
        assert_eq!(sender, selected_addr);
        let balance = wei_from_big_decimal(&1000000000.into(), 18).unwrap();
        MockResult::Return(Box::new(futures01::future::ok(balance)))
    });
    EthCoin::nonce_for_build.mock_safe(move |_, _, addr, _| {
        assert_eq!(addr, selected_addr);
        MockResult::Return(Box::new(futures01::future::ok(0.into())))
    });

    let tx_details = block_on(withdraw_impl(ctx, coin, withdraw_req)).unwrap();
    let signed = signed_eth_tx_from_bytes(&tx_details.tx_hex.0).unwrap();

    assert_eq!(tx_details.from, vec![checksum_address(&format!(
        "{:#02x}",
        selected_addr
    ))]);
    assert_eq!(signed.sender(), selected_addr);
}

#[test]
fn direct_withdraw_evm_single_key_explicit_from_is_structured_sender_error() {
    let (ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None);
    let withdraw_req = WithdrawRequest {
        memo: None,
        expiration_seconds: None,
        fee_method: None,
        gasless: None,
        amount: 1.into(),
        from: Some(crate::WithdrawFrom::AddressId(crate::HDAddressId {
            account_id: 0,
            chain: Bip44Chain::External,
            address_id: 1,
        })),
        to: "0x7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94".to_string(),
        coin: "ETH".to_string(),
        max: false,
        fee: Some(WithdrawFee::EthGas {
            gas: 150000,
            gas_price: 1.into(),
        }),
    };

    let err = block_on(withdraw_impl(ctx, coin, withdraw_req))
        .unwrap_err()
        .into_inner();

    assert!(matches!(err, WithdrawError::UnexpectedFromAddress(_)));
}

#[test]
fn test_increase_by_percent_no_gwei_floor() {
    // Sub-gigawei base: purely proportional, no +1 gwei jump (CRD ch.57 R57.3.2).
    let num = wei_from_big_decimal(&"0.033".parse().unwrap(), 9).unwrap();
    let expected = wei_from_big_decimal(&"0.03729".parse().unwrap(), 9).unwrap();
    assert_eq!(expected, increase_by_percent(num, 13));

    let num = wei_from_big_decimal(&"0.005".parse().unwrap(), 9).unwrap();
    let expected = wei_from_big_decimal(&"0.00565".parse().unwrap(), 9).unwrap();
    assert_eq!(expected, increase_by_percent(num, 13));

    // At and above the old floor threshold the result is unchanged.
    let num = wei_from_big_decimal(&"100".parse().unwrap(), 9).unwrap();
    let expected = wei_from_big_decimal(&"113".parse().unwrap(), 9).unwrap();
    assert_eq!(expected, increase_by_percent(num, 13));

    let num = wei_from_big_decimal(&"30.1".parse().unwrap(), 9).unwrap();
    let expected = wei_from_big_decimal(&"34.013".parse().unwrap(), 9).unwrap();
    assert_eq!(expected, increase_by_percent(num, 13));

    // Zero and sub-100-wei bases get a zero increment.
    assert_eq!(U256::zero(), increase_by_percent(U256::zero(), 13));
    assert_eq!(U256::from(99), increase_by_percent(U256::from(99), 13));
    assert_eq!(U256::from(113), increase_by_percent(U256::from(100), 13));
}

#[test]
fn test_trade_preimage_stage_is_single_proportional_increase() {
    let num = wei_from_big_decimal(&"0.033".parse().unwrap(), 9).unwrap();
    // 33_000_000 wei at 7%: 330_000 * 7 = 2_310_000, no gigawei added.
    assert_eq!(
        num + U256::from(2_310_000u64),
        increase_gas_price_by_stage(num, &FeeApproxStage::TradePreimage)
    );
    assert_eq!(num, increase_gas_price_by_stage(num, &FeeApproxStage::WithoutApprox));
}

#[test]
fn get_sender_trade_preimage() {
    /// Trade fee for the ETH coin is `(eth_payment + eth_sender_refund) * gas_price` always: 65_000 + 100_000
    /// (CRD R57.5.2; the baseline constant was 300_000).
    fn expected_fee(gas_price: u64) -> TradeFee {
        let amount = u256_to_big_decimal(((65_000 + 100_000) * gas_price).into(), 18).expect("!u256_to_big_decimal");
        TradeFee {
            coin: "ETH".to_owned(),
            amount: amount.into(),
            paid_from_trading_vol: false,
        }
    }

    EthCoin::get_gas_price.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(GAS_PRICE.into()))));

    let (_ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None);

    let actual = block_on(coin.get_sender_trade_fee(
        TradePreimageValue::UpperBound(150.into()),
        FeeApproxStage::WithoutApprox,
    ))
    .expect("!get_sender_trade_fee");
    let expected = expected_fee(GAS_PRICE);
    assert_eq!(actual, expected);

    let value = u256_to_big_decimal(100.into(), 18).expect("!u256_to_big_decimal");
    let actual = block_on(coin.get_sender_trade_fee(TradePreimageValue::Exact(value), FeeApproxStage::OrderIssue))
        .expect("!get_sender_trade_fee");
    let expected = expected_fee(GAS_PRICE_APPROXIMATION_ON_ORDER_ISSUE);
    assert_eq!(actual, expected);

    let value = u256_to_big_decimal(1.into(), 18).expect("!u256_to_big_decimal");
    let actual = block_on(coin.get_sender_trade_fee(TradePreimageValue::Exact(value), FeeApproxStage::StartSwap))
        .expect("!get_sender_trade_fee");
    let expected = expected_fee(GAS_PRICE_APPROXIMATION_ON_START_SWAP);
    assert_eq!(actual, expected);

    let value = u256_to_big_decimal(10000000000u64.into(), 18).expect("!u256_to_big_decimal");
    let actual = block_on(coin.get_sender_trade_fee(TradePreimageValue::Exact(value), FeeApproxStage::TradePreimage))
        .expect("!get_sender_trade_fee");
    let expected = expected_fee(GAS_PRICE_APPROXIMATION_ON_TRADE_PREIMAGE);
    assert_eq!(actual, expected);
}

#[test]
fn get_erc20_sender_trade_preimage() {
    const APPROVE_GAS_LIMIT: u64 = 60_000;
    static mut ALLOWANCE: u64 = 0;
    static mut ESTIMATE_GAS_CALLED: bool = false;

    EthCoin::allowance
        .mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(unsafe { ALLOWANCE.into() }))));

    EthCoin::get_gas_price.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(GAS_PRICE.into()))));
    mock_estimation_fee(GAS_PRICE);
    EthCoinImpl::estimate_gas.mock_safe(|_, _| {
        unsafe { ESTIMATE_GAS_CALLED = true };
        MockResult::Return(Box::new(futures01::future::ok(APPROVE_GAS_LIMIT.into())))
    });

    fn expected_trade_fee(gas_limit: u64, gas_price: u64) -> TradeFee {
        let amount = u256_to_big_decimal((gas_limit * gas_price).into(), 18).expect("!u256_to_big_decimal");
        TradeFee {
            coin: "ETH".to_owned(),
            amount: amount.into(),
            paid_from_trading_vol: false,
        }
    }

    let (_ctx, coin) = eth_coin_for_test(
        EthCoinType::Erc20 {
            platform: "ETH".to_string(),
            token_addr: Address::default(),
        },
        vec!["http://dummy.dummy".into()],
        None,
    );

    // value is allowed
    unsafe { ALLOWANCE = 1000 };
    let value = u256_to_big_decimal(1000.into(), 18).expect("u256_to_big_decimal");
    let actual =
        block_on(coin.get_sender_trade_fee(TradePreimageValue::UpperBound(value), FeeApproxStage::WithoutApprox))
            .expect("!get_sender_trade_fee");
    log!([actual.amount.to_decimal()]);
    unsafe { assert!(!ESTIMATE_GAS_CALLED) }
    assert_eq!(actual, expected_trade_fee(300_000, GAS_PRICE));

    // value is greater than allowance
    unsafe { ALLOWANCE = 999 };
    let value = u256_to_big_decimal(1000.into(), 18).expect("u256_to_big_decimal");
    let actual = block_on(coin.get_sender_trade_fee(TradePreimageValue::UpperBound(value), FeeApproxStage::StartSwap))
        .expect("!get_sender_trade_fee");
    unsafe {
        assert!(ESTIMATE_GAS_CALLED);
        ESTIMATE_GAS_CALLED = false;
    }
    assert_eq!(
        actual,
        expected_trade_fee(360_000, GAS_PRICE_APPROXIMATION_ON_START_SWAP)
    );

    // value is allowed
    unsafe { ALLOWANCE = 1000 };
    let value = u256_to_big_decimal(999.into(), 18).expect("u256_to_big_decimal");
    let actual = block_on(coin.get_sender_trade_fee(TradePreimageValue::Exact(value), FeeApproxStage::OrderIssue))
        .expect("!get_sender_trade_fee");
    unsafe { assert!(!ESTIMATE_GAS_CALLED) }
    assert_eq!(
        actual,
        expected_trade_fee(300_000, GAS_PRICE_APPROXIMATION_ON_ORDER_ISSUE)
    );

    // value is greater than allowance
    unsafe { ALLOWANCE = 1000 };
    let value = u256_to_big_decimal(1500.into(), 18).expect("u256_to_big_decimal");
    let actual = block_on(coin.get_sender_trade_fee(TradePreimageValue::Exact(value), FeeApproxStage::TradePreimage))
        .expect("!get_sender_trade_fee");
    unsafe {
        assert!(ESTIMATE_GAS_CALLED);
        ESTIMATE_GAS_CALLED = false;
    }
    assert_eq!(
        actual,
        expected_trade_fee(360_000, GAS_PRICE_APPROXIMATION_ON_TRADE_PREIMAGE)
    );
}

#[test]
fn get_receiver_trade_preimage() {
    EthCoin::get_gas_price.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(GAS_PRICE.into()))));

    let (_ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None);
    // `eth_receiver_spend` default (CRD R57.5.2); the baseline constant was 150_000.
    let amount = u256_to_big_decimal((65_000 * GAS_PRICE).into(), 18).expect("!u256_to_big_decimal");
    let expected_fee = TradeFee {
        coin: "ETH".to_owned(),
        amount: amount.into(),
        paid_from_trading_vol: false,
    };

    let actual = coin
        .get_receiver_trade_fee(FeeApproxStage::WithoutApprox)
        .wait()
        .expect("!get_sender_trade_fee");
    assert_eq!(actual, expected_fee);
}

#[test]
fn test_get_fee_to_send_taker_fee() {
    const DEX_FEE_AMOUNT: u64 = 100_000;
    const TRANSFER_GAS_LIMIT: u64 = 15_000;

    EthCoin::get_gas_price.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(GAS_PRICE.into()))));
    mock_estimation_fee(GAS_PRICE);
    EthCoinImpl::estimate_gas
        .mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(TRANSFER_GAS_LIMIT.into()))));

    // The fee to send the taker fee is the fixed limit the transfer is sent with times the price, not the node's
    // estimate (CRD ch.57 R57.4.2): `eth_send_coins` for the platform coin, `eth_send_erc20` for a token.
    let limits = EthGasLimit::default();
    assert!(TRANSFER_GAS_LIMIT < limits.eth_send_coins && TRANSFER_GAS_LIMIT < limits.eth_send_erc20);
    let fee_at = |gas_limit: u64| {
        let amount = u256_to_big_decimal((gas_limit * GAS_PRICE).into(), 18).expect("!u256_to_big_decimal");
        TradeFee {
            coin: "ETH".to_owned(),
            amount: amount.into(),
            paid_from_trading_vol: false,
        }
    };

    let dex_fee_amount = u256_to_big_decimal(DEX_FEE_AMOUNT.into(), 18).expect("!u256_to_big_decimal");

    // Reloaded operates only on its compiled netids (no default network; see
    // docs/GLEEC_COMPATIBILITY.md). Exercise every supported netid so each
    // network's DEX-fee address stays valid; the fee itself is netid-independent.
    for &netid in mm2_net_config::SUPPORTED_NETIDS {
        let (_ctx, coin) =
            eth_coin_for_test_with_netid(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None, netid);
        let actual = block_on(coin.get_fee_to_send_taker_fee(dex_fee_amount.clone(), FeeApproxStage::WithoutApprox))
            .expect("!get_fee_to_send_taker_fee");
        assert_eq!(actual, fee_at(limits.eth_send_coins), "netid {netid}");

        let (_ctx, coin) = eth_coin_for_test_with_netid(
            EthCoinType::Erc20 {
                platform: "ETH".to_string(),
                token_addr: Address::from_slice(&hex::decode("aD22f63404f7305e4713CcBd4F296f34770513f4").unwrap()),
            },
            vec!["http://dummy.dummy".into()],
            None,
            netid,
        );
        let actual = block_on(coin.get_fee_to_send_taker_fee(dex_fee_amount.clone(), FeeApproxStage::WithoutApprox))
            .expect("!get_fee_to_send_taker_fee");
        assert_eq!(actual, fee_at(limits.eth_send_erc20), "netid {netid}");
    }
}

/// Some ERC20 tokens return the `error: -32016, message: \"The execution failed due to an exception.\"` error
/// if the balance is insufficient.
/// So [`EthCoin::get_fee_to_send_taker_fee`] must return [`TradePreimageError::NotSufficientBalance`].
///
/// `estimate_gas` and `my_balance` are mocked so the check runs offline and deterministically:
/// `estimate_gas` reverts the way an insufficient-balance transfer does, and the mocked balance
/// cannot cover the dex fee, so the code must classify it as `NotSufficientBalance`.
#[test]
fn test_get_fee_to_send_taker_fee_insufficient_balance() {
    const DEX_FEE_AMOUNT: u64 = 100_000_000_000;
    const GAS_PRICE: u64 = 40;

    EthCoin::get_gas_price.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(GAS_PRICE.into()))));
    mock_estimation_fee(GAS_PRICE);
    // Reproduce the revert some ERC20 tokens raise when the sender can't afford the transfer.
    EthCoinImpl::estimate_gas.mock_safe(|_, _| {
        MockResult::Return(Box::new(futures01::future::err(MmError::new(Web3RpcError::Transport(
            "error code -32016: The execution failed due to an exception.".to_string(),
        )))))
    });
    // The wallet holds fewer tokens than the dex fee it is asked to send.
    EthCoin::my_balance.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(U256::from(1u64)))));

    let (_ctx, coin) = eth_coin_for_test(
        EthCoinType::Erc20 {
            platform: "ETH".to_string(),
            token_addr: Address::from_slice(&hex::decode("aD22f63404f7305e4713CcBd4F296f34770513f4").unwrap()),
        },
        vec!["http://dummy.dummy".into()],
        None,
    );
    let dex_fee_amount = u256_to_big_decimal(DEX_FEE_AMOUNT.into(), 18).expect("!u256_to_big_decimal");

    let error =
        block_on(coin.get_fee_to_send_taker_fee(dex_fee_amount.clone(), FeeApproxStage::WithoutApprox)).unwrap_err();
    log!((error));
    assert!(
        matches!(error.get_inner(), TradePreimageError::NotSufficientBalance { .. }),
        "Expected TradePreimageError::NotSufficientBalance"
    );
}

/// A wallet can hold plenty of the token being sent yet none of the platform coin the
/// gas is paid in — BSC reports this as `-32000 "gas required exceeds allowance (0)"`.
/// The shortfall must be reported against the *platform* ticker, because that is what
/// makes callers classify it as `NotSufficientBaseCoinBalance` ("not enough ETH/BNB
/// for fees") instead of surfacing the raw provider error.
#[test]
fn test_get_fee_to_send_taker_fee_insufficient_gas_balance() {
    const DEX_FEE_AMOUNT: u64 = 100_000_000_000;
    const GAS_PRICE: u64 = 40;

    EthCoin::get_gas_price.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(GAS_PRICE.into()))));
    mock_estimation_fee(GAS_PRICE);
    EthCoinImpl::estimate_gas.mock_safe(|_, _| {
        MockResult::Return(Box::new(futures01::future::err(MmError::new(Web3RpcError::Transport(
            "error code -32000: gas required exceeds allowance (0)".to_string(),
        )))))
    });
    // Plenty of the token being sent, so the sent-coin check must not fire...
    EthCoin::my_balance.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(U256::from(u64::MAX)))));
    // ...but no platform coin at all to pay the gas with.
    EthCoin::base_coin_balance.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(BigDecimal::from(0)))));

    let (_ctx, coin) = eth_coin_for_test(
        EthCoinType::Erc20 {
            platform: "ETH".to_string(),
            token_addr: Address::from_slice(&hex::decode("aD22f63404f7305e4713CcBd4F296f34770513f4").unwrap()),
        },
        vec!["http://dummy.dummy".into()],
        None,
    );
    let dex_fee_amount = u256_to_big_decimal(DEX_FEE_AMOUNT.into(), 18).expect("!u256_to_big_decimal");

    let error = block_on(coin.get_fee_to_send_taker_fee(dex_fee_amount, FeeApproxStage::WithoutApprox)).unwrap_err();
    log!((error));
    match error.get_inner() {
        // Reported against the platform coin, not the token: that ticker mismatch is
        // what `CheckBalanceError::from_trade_preimage_error` keys on.
        TradePreimageError::NotSufficientBalance { coin, .. } => assert_eq!(coin, "ETH"),
        other => panic!("Expected TradePreimageError::NotSufficientBalance for the platform coin, got {other:?}"),
    }
}

fn sender_compressed_pub(tx: &SignedEthTx) -> [u8; 33] {
    let tx_pubkey = tx.public.unwrap();
    let mut raw_pubkey = [0; 65];
    raw_pubkey[0] = 0x04;
    raw_pubkey[1..].copy_from_slice(tx_pubkey.as_bytes());
    let secp_public = PublicKey::from_slice(&raw_pubkey).unwrap();
    secp_public.serialize()
}

#[test]
fn test_negotiate_swap_contract_addr_no_fallback() {
    let (_, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://eth1.cipig.net:8555".into()], None);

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
fn test_negotiate_swap_contract_addr_refuses_a_coin_without_a_swap_contract() {
    // A wallet-only coin is activated without a swap contract; it must never take part in a swap, not even
    // against a peer that names the zero address.
    let (_, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://eth1.cipig.net:8555".into()], None);
    let mut inner = Arc::try_unwrap(coin.0).unwrap_or_else(|_| panic!("a fresh coin has one owner"));
    inner.swap_contract_address = Address::default();
    let coin = EthCoin(Arc::new(inner));

    let zero: &[u8] = &[0; 20];
    for other_side in [None, Some(zero)] {
        let error = coin.negotiate_swap_contract_addr(other_side).unwrap_err().into_inner();
        assert_eq!(NegotiateSwapContractAddrErr::NoSwapContract, error);
    }
}

#[test]
fn test_negotiate_swap_contract_addr_has_fallback() {
    let fallback = Address::from_slice(&hex::decode("8500AFc0bc5214728082163326C2FF0C73f4a871").unwrap());

    let (_, coin) = eth_coin_for_test(
        EthCoinType::Eth,
        vec!["http://eth1.cipig.net:8555".into()],
        Some(fallback),
    );

    let input = None;
    let result = coin.negotiate_swap_contract_addr(input).unwrap();
    assert_eq!(Some(fallback.as_bytes().to_vec().into()), result);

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

    let slice: &[u8] = fallback.as_ref();
    let result = coin.negotiate_swap_contract_addr(Some(slice)).unwrap();
    assert_eq!(Some(fallback.as_bytes().to_vec().into()), result);
}

/// CRD ch.51 R99 (taker side), T41 at the coin level: a maker address the coin does not accept selects the coin's
/// own fallback contract; without a fallback the taker's answer is the maker side's refusal. The maker side is
/// unchanged and still refuses the same value.
#[test]
fn test_negotiate_swap_contract_addr_as_taker() {
    let urls = vec!["http://eth1.cipig.net:8555".to_owned()];
    let fallback = Address::from_slice(&hex::decode("8500AFc0bc5214728082163326C2FF0C73f4a871").unwrap());
    let fallback_bytes: Option<BytesJson> = Some(fallback.as_bytes().to_vec().into());
    let unknown: &[u8] = &[1; 20];
    let short: &[u8] = &[1; 1];
    let empty: &[u8] = &[];

    // Without a fallback: every value the coin does not accept still ends the taker's negotiation.
    let (_, coin) = eth_coin_for_test(EthCoinType::Eth, urls.clone(), None);
    for declared in [None, Some(unknown), Some(short), Some(empty)] {
        let as_taker = coin
            .negotiate_swap_contract_addr_as_taker(declared)
            .unwrap_err()
            .into_inner();
        let as_maker = coin.negotiate_swap_contract_addr(declared).unwrap_err().into_inner();
        assert_eq!(as_taker, as_maker, "declared {declared:?}");
    }
    let primary: &[u8] = coin.swap_contract_address.as_ref();
    assert_eq!(
        coin.negotiate_swap_contract_addr_as_taker(Some(primary)).unwrap(),
        Some(primary.to_vec().into())
    );

    // With a fallback: an unknown value of any length selects the own fallback; a known one is selected as is.
    let (_, coin) = eth_coin_for_test(EthCoinType::Eth, urls.clone(), Some(fallback));
    for declared in [None, Some(unknown), Some(short), Some(empty), Some(fallback.as_bytes())] {
        assert_eq!(
            coin.negotiate_swap_contract_addr_as_taker(declared).unwrap(),
            fallback_bytes,
            "declared {declared:?}"
        );
    }
    let primary: &[u8] = coin.swap_contract_address.as_ref();
    assert_eq!(
        coin.negotiate_swap_contract_addr_as_taker(Some(primary)).unwrap(),
        Some(primary.to_vec().into())
    );
    // The maker never substitutes: the same unknown value is refused on its side.
    assert_eq!(
        coin.negotiate_swap_contract_addr(Some(unknown))
            .unwrap_err()
            .into_inner(),
        NegotiateSwapContractAddrErr::UnexpectedOtherAddr(unknown.to_vec().into())
    );

    // A coin without a swap contract never selects its fallback.
    let (_, coin) = eth_coin_for_test(EthCoinType::Eth, urls, Some(fallback));
    let mut inner = Arc::try_unwrap(coin.0).unwrap_or_else(|_| panic!("a fresh coin has one owner"));
    inner.swap_contract_address = Address::default();
    let coin = EthCoin(Arc::new(inner));
    for declared in [None, Some(unknown)] {
        assert_eq!(
            coin.negotiate_swap_contract_addr_as_taker(declared)
                .unwrap_err()
                .into_inner(),
            NegotiateSwapContractAddrErr::NoSwapContract
        );
    }
}

#[test]
fn polygon_check_if_my_payment_sent() {
    // Network-gated: set POLYGON_RPC_URL to run it (Alchemy or Ankr free tier is
    // fine). Skipped otherwise so the offline suite stays green; a network CI job
    // runs it by setting the secret.
    let url = match std::env::var("POLYGON_RPC_URL") {
        Ok(url) => url,
        Err(_) => {
            log!("skipping polygon_check_if_my_payment_sent: set POLYGON_RPC_URL to run it");
            return;
        },
    };

    let ctx = MmCtxBuilder::new().into_mm_arc();
    let conf = json!({
      "coin": "MATIC",
      "name": "matic",
      "fname": "Polygon",
      "rpcport": 80,
      "mm2": 1,
      "chain_id": 137,
      "avg_blocktime": 0.03,
      "required_confirmations": 3,
      // Small log-scan chunk so the very first eth_getLogs call is tiny and stays
      // within free-tier getLogs range limits (Alchemy/Ankr free tiers reject wide
      // ranges).
      "logs_block_range": 5,
      "protocol": {
        "type": "ETH"
      }
    });

    let request = json!({
        "method": "enable",
        "coin": "MATIC",
        "urls": [url],
        "swap_contract_address": "0x9130b257d37a52e52f21054c4da3450c72f595ce",
    });

    // The node URL can carry an API key, and an error from a call to the node can
    // carry that URL. So no assert or panic message in this test prints an error
    // text: every `Result` of a network call is matched and fails with a fixed
    // message instead of `unwrap()`.
    let priv_key = [1; 32];
    let Ok(coin) = block_on(eth_coin_from_conf_and_request(
        &ctx,
        "MATIC",
        &conf,
        &request,
        &priv_key,
        CoinProtocol::ETH { chain_id: None },
    )) else {
        panic!("eth_coin_from_conf_and_request failed");
    };

    // A known, immutable historical maker payment on Polygon mainnet (Dec 2021),
    // emitted in block 22_185_152. We start the scan two blocks before it with a
    // small `logs_block_range` (see conf) so `check_if_my_payment_sent` finds the
    // PaymentSent event in its very first getLogs chunk and returns immediately —
    // no crawl toward chain head, and the query stays within free-tier limits.
    //
    // `from_block` is a fixed historical constant, deliberately NOT derived from
    // the coin's own `current_block()` (the method the tested code uses), so the
    // fixture stays independent of the code under test. Because the event is found
    // in that first bounded chunk, the outcome does not depend on `current_block()`.
    // This verifies the real found-path (locating and reconstructing the payment
    // tx) and never goes stale, since the history is immutable.
    const PAYMENT_BLOCK: u64 = 22_185_152;
    let from_block = PAYMENT_BLOCK - 2;

    let secret_hash = hex::decode("fc33114b389f0ee1212abf2867e99e89126f4860").unwrap();
    let swap_contract_address: BytesJson = "9130b257d37a52e52f21054c4da3450c72f595ce".into();
    let found = coin
        .check_if_my_payment_sent(
            1638764369,
            &[],
            &[],
            &secret_hash,
            from_block,
            &Some(swap_contract_address.clone()),
        )
        .wait();
    let my_payment = match found {
        Ok(Some(payment)) => payment,
        Ok(None) => panic!("the known payment was not found"),
        Err(_) => panic!("check_if_my_payment_sent failed"),
    };
    let expected_hash = BytesJson::from("69a20008cea0c15ee483b5bbdff942752634aa072dfd2ff715fe87eec302de11");
    assert_eq!(expected_hash, my_payment.tx_hash());

    // Undetermined case: scan only the last several blocks for the same payment id.
    // The swap contract knows this payment (its state is not `Uninitialized`), but
    // its PaymentSent event is in 2021, so the recent window holds no event for it.
    // A contract state without the event is a contradiction, so the answer is
    // undetermined (an error), never "not sent" (CRD ch.39 R39.11.5A.4). The head
    // is read via the alloy provider directly, NOT the coin's `current_block()`
    // (the method the tested code uses), so the fixture stays independent of the
    // code under test. The window is small (a handful of `logs_block_range`
    // chunks), so it stays within free-tier getLogs limits.
    let recent_head = {
        use alloy::providers::Provider as _;
        let Ok(head) = block_on(coin.alloy_provider().get_block_number()) else {
            panic!("get_block_number failed");
        };
        head
    };
    let recent_from_block = recent_head.saturating_sub(20);
    let undetermined = coin
        .check_if_my_payment_sent(
            1638764369,
            &[],
            &[],
            &secret_hash,
            recent_from_block,
            &Some(swap_contract_address.clone()),
        )
        .wait();
    let Err(undetermined) = undetermined else {
        panic!("a payment the contract knows must not get an Ok answer in the recent window");
    };
    // The error text carries a source-location prefix, so the fixed leading phrase
    // of the message is matched rather than the whole text. The text itself is not
    // printed (see the note on error texts above).
    assert!(
        undetermined.contains("Undetermined whether the payment was sent"),
        "a payment the contract knows must be undetermined in the recent {}..{} window",
        recent_from_block,
        recent_head
    );

    // Not-sent case: the same lock time with a secret hash whose last byte is
    // flipped. The payment id is derived from the lock time and the secret hash,
    // so this id differs from the known payment's and no payment was ever sent
    // under it: the contract reports `Uninitialized`, and the answer is `None`.
    let mut unknown_secret_hash = secret_hash.clone();
    *unknown_secret_hash.last_mut().unwrap() ^= 0xff;
    let not_sent = coin
        .check_if_my_payment_sent(
            1638764369,
            &[],
            &[],
            &unknown_secret_hash,
            recent_from_block,
            &Some(swap_contract_address),
        )
        .wait();
    let Ok(not_sent) = not_sent else {
        panic!("check_if_my_payment_sent failed");
    };
    assert!(
        not_sent.is_none(),
        "a payment id unknown to the contract must be reported as not sent"
    );
}

#[test]
fn test_message_hash() {
    let key_pair = KeyPair::from_secret_slice(
        &hex::decode("809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f").unwrap(),
    )
    .unwrap();
    let web3 = crate::eth::alloy_compat::build_provider(
        crate::node_url::listed_nodes("TEST", vec!["http://195.201.0.6:8545".into()]),
        vec![],
    )
    .unwrap();
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let my_addr = key_pair.address();
    let coin = EthCoin(Arc::new(EthCoinImpl {
        swap_evidence: crate::SwapEvidencePolicy::NotAdopted,
        ticker: "ETH".into(),
        coin_type: EthCoinType::Eth,
        my_address: my_addr,
        sign_message_prefix: Some(String::from("Ethereum Signed Message:\n")),
        signer: EthSigner::Local(key_pair),
        swap_contract_address: Address::from_slice(&hex::decode("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap()),
        fallback_swap_contract: None,
        web3_instances: vec![Web3Instance::for_test("", web3.clone()).parity_for_test()],
        web3,
        decimals: 18,
        gas_station_url: None,
        gas_station_decimals: ETH_GAS_STATION_DECIMALS,
        gas_station_policy: GasStationPricePolicy::MeanAverageFast,
        history_sync_state: Mutex::new(HistorySyncState::NotStarted),
        ctx: ctx.weak(),
        required_confirmations: 1.into(),
        tron_api: None,
        tron_gasfree: None,
        nft_swap_v2_contract: None,
        swap_gas_fee_policy: Mutex::new(SwapGasFeePolicy::default()),
        erc20_tokens_infos: Default::default(),
        custom_token: false,
        kept_send_looks: Default::default(),
        claim_fee_raise_cap: None,
        read_cache_times: Default::default(),
        chain_id: None,
        logs_block_range: DEFAULT_LOGS_BLOCK_RANGE,
        logs_window: Default::default(),
        derivation_method: DerivationMethod::Iguana(my_addr),
        swap_v2_contracts: None,
        gas_limit: EthGasLimit::default(),
        gas_limit_v2: EthGasLimitV2::default(),
        estimate_gas_mult: None,
        taker_fee_quote_at_limit: true,
    }));

    let message_hash = coin.sign_message_hash("test").unwrap();
    assert_eq!(
        hex::encode(message_hash),
        "4a5c5d454721bbbb25540c3317521e71c373ae36458f960d2ad46ef088110e95"
    );
}

#[test]
fn test_sign_verify_message() {
    let key_pair = KeyPair::from_secret_slice(
        &hex::decode("809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f").unwrap(),
    )
    .unwrap();
    let web3 = crate::eth::alloy_compat::build_provider(
        crate::node_url::listed_nodes("TEST", vec!["http://195.201.0.6:8545".into()]),
        vec![],
    )
    .unwrap();
    let ctx = MmCtxBuilder::new().into_mm_arc();
    let my_addr = key_pair.address();
    let coin = EthCoin(Arc::new(EthCoinImpl {
        swap_evidence: crate::SwapEvidencePolicy::NotAdopted,
        ticker: "ETH".into(),
        coin_type: EthCoinType::Eth,
        my_address: my_addr,
        sign_message_prefix: Some(String::from("Ethereum Signed Message:\n")),
        signer: EthSigner::Local(key_pair),
        swap_contract_address: Address::from_slice(&hex::decode("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap()),
        fallback_swap_contract: None,
        web3_instances: vec![Web3Instance::for_test("", web3.clone()).parity_for_test()],
        web3,
        decimals: 18,
        gas_station_url: None,
        gas_station_decimals: ETH_GAS_STATION_DECIMALS,
        gas_station_policy: GasStationPricePolicy::MeanAverageFast,
        history_sync_state: Mutex::new(HistorySyncState::NotStarted),
        ctx: ctx.weak(),
        required_confirmations: 1.into(),
        tron_api: None,
        tron_gasfree: None,
        nft_swap_v2_contract: None,
        swap_gas_fee_policy: Mutex::new(SwapGasFeePolicy::default()),
        erc20_tokens_infos: Default::default(),
        custom_token: false,
        kept_send_looks: Default::default(),
        claim_fee_raise_cap: None,
        read_cache_times: Default::default(),
        chain_id: None,
        logs_block_range: DEFAULT_LOGS_BLOCK_RANGE,
        logs_window: Default::default(),
        derivation_method: DerivationMethod::Iguana(my_addr),
        swap_v2_contracts: None,
        gas_limit: EthGasLimit::default(),
        gas_limit_v2: EthGasLimitV2::default(),
        estimate_gas_mult: None,
        taker_fee_quote_at_limit: true,
    }));

    let message = "test";
    let signature = coin.sign_message(message).unwrap();
    assert_eq!(signature, "0xcdf11a9c4591fb7334daa4b21494a2590d3f7de41c7d2b333a5b61ca59da9b311b492374cc0ba4fbae53933260fa4b1c18f15d95b694629a7b0620eec77a938600");

    let is_valid = coin
        .verify_message(&signature, message, "0xbAB36286672fbdc7B250804bf6D14Be0dF69fa29")
        .unwrap();
    assert!(is_valid);
}

// ---------------------------------------------------------------------------
// addr_from_pubkey_str — pure pubkey-to-address conversion
// ---------------------------------------------------------------------------

#[test]
fn test_addr_from_pubkey_str_valid() {
    // Use secp256k1 to derive a proper compressed pubkey (33 bytes)
    let secret = hex::decode("809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f").unwrap();
    let secp = secp256k1::Secp256k1::new();
    let secret_key = secp256k1::SecretKey::from_slice(&secret).unwrap();
    let pubkey = secp256k1::PublicKey::from_secret_key(&secp, &secret_key);
    let pubkey_hex = hex::encode(pubkey.serialize()); // 33-byte compressed
    let addr = addr_from_pubkey_str(&pubkey_hex).unwrap();
    // Should produce a valid Ethereum address (0x-prefixed, 42 chars)
    assert!(addr.starts_with("0x"));
    assert_eq!(addr.len(), 42);
}

#[test]
fn test_addr_from_pubkey_str_invalid_hex() {
    let result = addr_from_pubkey_str("not_a_hex_string");
    assert!(result.is_err());
}

#[test]
fn test_addr_from_pubkey_str_wrong_length() {
    // Only 3 bytes instead of 33/65
    let result = addr_from_pubkey_str("aabbcc");
    assert!(result.is_err());
}

// ---------------------------------------------------------------------------
// wei_from_gwei_decimal — gwei to wei conversion
// ---------------------------------------------------------------------------

#[test]
fn test_wei_from_gwei_decimal_one() {
    use common::mm_number::BigDecimal;
    let one_gwei: BigDecimal = "1".parse().unwrap();
    let wei = wei_from_gwei_decimal(&one_gwei).unwrap();
    assert_eq!(wei, U256::from(1_000_000_000u64));
}

#[test]
fn test_wei_from_gwei_decimal_fractional() {
    use common::mm_number::BigDecimal;
    let half_gwei: BigDecimal = "0.5".parse().unwrap();
    let wei = wei_from_gwei_decimal(&half_gwei).unwrap();
    assert_eq!(wei, U256::from(500_000_000u64));
}

#[test]
fn test_wei_from_gwei_decimal_large() {
    use common::mm_number::BigDecimal;
    let amount: BigDecimal = "100".parse().unwrap();
    let wei = wei_from_gwei_decimal(&amount).unwrap();
    assert_eq!(wei, U256::from(100_000_000_000u64));
}

// ---------------------------------------------------------------------------
// GasStationData — JSON deserialization
// ---------------------------------------------------------------------------

#[test]
fn test_gas_station_data_standard_format() {
    let json = r#"{"average": 30, "fast": 50}"#;
    let data: GasStationData = serde_json::from_str(json).unwrap();
    // GasStationData fields are private — just verify it deserializes
    let _ = format!("{:?}", serde_json::to_value(&data));
}

#[test]
fn test_gas_station_data_matic_format() {
    // Matic gas station uses "standard" instead of "average"
    let json = r#"{"standard": 25, "fast": 40}"#;
    let _data: GasStationData = serde_json::from_str(json).unwrap();
}

#[test]
fn test_gas_station_data_missing_average() {
    let json = r#"{"fast": 50}"#;
    let result = serde_json::from_str::<GasStationData>(json);
    assert!(result.is_err());
}

// ---------------------------------------------------------------------------
// u256_to_big_decimal — roundtrip with wei_from_big_decimal
// ---------------------------------------------------------------------------

#[test]
fn test_u256_big_decimal_roundtrip() {
    use common::mm_number::BigDecimal;
    let original: BigDecimal = "1.5".parse().unwrap();
    let wei = wei_from_big_decimal(&original, 18).unwrap();
    let reconstructed = u256_to_big_decimal(wei, 18).unwrap();
    assert_eq!(original, reconstructed);
}

#[test]
fn test_u256_to_big_decimal_zero() {
    let result = u256_to_big_decimal(U256::from(0), 18).unwrap();
    assert_eq!(result, 0.into());
}

// ---------------------------------------------------------------------------
// wei_to_gwei_decimal — inverse of wei_from_gwei_decimal
// ---------------------------------------------------------------------------

#[test]
fn test_wei_to_gwei_roundtrip() {
    use common::mm_number::BigDecimal;
    let gwei: BigDecimal = "42.123456789".parse().unwrap();
    let wei = wei_from_gwei_decimal(&gwei).unwrap();
    let back = wei_to_gwei_decimal(wei).unwrap();
    assert_eq!(gwei, back);
}

// ---------------------------------------------------------------------------
// EVM Trezor signing policy (CRD §50). These fixtures build an EthCoin with an
// `EthSigner::Trezor` policy directly (no device, no task handle): the signer
// stores only the address / public key / derivation path (R50.1).
// ---------------------------------------------------------------------------

#[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
pub(super) fn trezor_eth_coin_for_test(coin_type: EthCoinType) -> (MmArc, EthCoin) {
    // Fixed key material only to source a stable address + public key for the
    // Trezor signer fixture; no secret is stored on the coin (CRD R50.1).
    let key_pair = KeyPair::from_secret_slice(
        &hex::decode("809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f").unwrap(),
    )
    .unwrap();
    let address = key_pair.address();
    let public = *key_pair.public();
    let derivation_path = DerivationPath::from_str("m/44'/60'/0'/0/0").unwrap();

    let web3 = crate::eth::alloy_compat::build_provider(
        crate::node_url::listed_nodes("TEST", vec!["http://dummy.dummy".into()]),
        vec![],
    )
    .unwrap();
    let conf = json!({ "netid": mm2_net_config::SUPPORTED_NETIDS[0], "coins": [] });
    let ctx = MmCtxBuilder::new().with_conf(conf).into_mm_arc();
    let ticker = match coin_type {
        EthCoinType::Eth => "ETH",
        EthCoinType::Erc20 { .. } => "JST",
        EthCoinType::Tron => "TRX",
        EthCoinType::Trc20 { .. } => "TRC20",
    }
    .to_string();

    let eth_coin = EthCoin(Arc::new(EthCoinImpl {
        swap_evidence: crate::SwapEvidencePolicy::NotAdopted,
        coin_type,
        decimals: 18,
        gas_station_url: None,
        gas_station_decimals: ETH_GAS_STATION_DECIMALS,
        history_sync_state: Mutex::new(HistorySyncState::NotEnabled),
        gas_station_policy: GasStationPricePolicy::MeanAverageFast,
        my_address: address,
        sign_message_prefix: Some(String::from("Ethereum Signed Message:\n")),
        signer: EthSigner::Trezor(EthTrezorSigner {
            derivation_path,
            address,
            public,
            hw_ctx: crate::utxo::utxo_tests::hd_accounts_at_index_tests::device_context(
                crate::utxo::utxo_tests::hd_accounts_at_index_tests::DEVICE_PUBKEY,
            ),
        }),
        swap_contract_address: Address::from_slice(&hex::decode("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap()),
        fallback_swap_contract: None,
        ticker,
        web3_instances: vec![Web3Instance::for_test("", web3.clone()).parity_for_test()],
        web3,
        ctx: ctx.weak(),
        required_confirmations: 1.into(),
        tron_api: None,
        tron_gasfree: None,
        nft_swap_v2_contract: None,
        swap_gas_fee_policy: Mutex::new(SwapGasFeePolicy::default()),
        erc20_tokens_infos: Default::default(),
        custom_token: false,
        kept_send_looks: Default::default(),
        claim_fee_raise_cap: None,
        read_cache_times: Default::default(),
        chain_id: Some(1),
        logs_block_range: DEFAULT_LOGS_BLOCK_RANGE,
        logs_window: Default::default(),
        derivation_method: DerivationMethod::Iguana(address),
        swap_v2_contracts: None,
        gas_limit: EthGasLimit::default(),
        gas_limit_v2: EthGasLimitV2::default(),
        estimate_gas_mult: None,
        taker_fee_quote_at_limit: true,
    }));
    (ctx, eth_coin)
}

/// A hardware-backed coin is never a software HD wallet, so the one-shot `enable_erc20` keeps refusing it: that
/// call has no `user_action` channel for the device to confirm through (CRD R35.2.5). The coin under test keeps
/// its `HDWallet` derivation and differs from the software one only by its signer, so the hardware clauses of the
/// predicate are the ones being exercised.
#[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
#[test]
fn a_trezor_signed_hd_coin_is_not_a_software_hd_wallet() {
    let (_ctx, software, address) = eth_hd_coin_for_test(EthCoinType::Eth);
    assert!(matches!(software.derivation_method, DerivationMethod::HDWallet(_)));
    assert!(software.uses_software_hd_wallet(), "the control: a software HD coin");

    let key_pair = KeyPair::from_secret_slice(
        &hex::decode("809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f").unwrap(),
    )
    .unwrap();
    let mut inner = Arc::try_unwrap(software.0).unwrap_or_else(|_| panic!("a sole owner of the fixture"));
    inner.signer = EthSigner::Trezor(EthTrezorSigner {
        derivation_path: DerivationPath::from_str("m/44'/60'/0'/0/0").unwrap(),
        address,
        public: *key_pair.public(),
        hw_ctx: crate::utxo::utxo_tests::hd_accounts_at_index_tests::device_context(
            crate::utxo::utxo_tests::hd_accounts_at_index_tests::DEVICE_PUBKEY,
        ),
    });
    let hardware = EthCoin(Arc::new(inner));

    assert!(matches!(hardware.derivation_method, DerivationMethod::HDWallet(_)));
    assert!(hardware.uses_hardware_signer());
    assert!(hardware.hardware_derivation_path().is_some());
    assert!(!hardware.uses_software_hd_wallet());
}

/// CRD ch.05 R58a, T36: the account extended public key of an EVM coin of the Trezor policy is read from the
/// device it was activated with. A hardware context of another device is refused with `FoundUnexpectedDevice`
/// before the extractor is asked; the device of the activation is asked.
#[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
#[test]
fn r58a_t36_evm_xpub_read_refuses_a_replaced_device() {
    use crate::hd_pubkey::{ExtractExtendedPubkey, HDExtractPubkeyError};
    use crate::utxo::utxo_tests::hd_accounts_at_index_tests::{device_context, CountingDevice, DEVICE_PUBKEY,
                                                              DEVICE_PUBKEY_B};

    let (_ctx, coin) = trezor_eth_coin_for_test(EthCoinType::Eth);
    let path = || DerivationPath::from_str("m/44'/60'/0'").unwrap();

    let device_b = CountingDevice::with_context(device_context(DEVICE_PUBKEY_B));
    let error = block_on(coin.extract_extended_pubkey(Some(&device_b), path()))
        .err()
        .expect("the replaced device must be refused")
        .into_inner();
    assert!(matches!(
        error,
        HDExtractPubkeyError::HardwareWalletError(crypto::HwError::FoundUnexpectedDevice { .. })
    ));
    assert_eq!(device_b.calls.load(std::sync::atomic::Ordering::SeqCst), 0);

    // The device of the activation passes the check and reaches the extractor, which has no EVM device here.
    let device_a = CountingDevice::with_context(device_context(DEVICE_PUBKEY));
    let error = block_on(coin.extract_extended_pubkey(Some(&device_a), path()))
        .err()
        .expect("the test extractor answers no key")
        .into_inner();
    assert!(matches!(error, HDExtractPubkeyError::CoinDoesntSupportTrezor));
}

/// An EVM or TRON coin under the Trezor signer holds no key on this node that signs its swap transactions, so it is
/// wallet-only and `setprice`, `buy` and `sell` refuse it; a coin with a local signer is not.
#[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
#[test]
fn a_trezor_signed_coin_has_no_local_swap_key_and_is_wallet_only() {
    for coin_type in [EthCoinType::Eth, EthCoinType::Tron] {
        let (ctx, coin) = trezor_eth_coin_for_test(coin_type);
        assert!(coin.no_local_swap_key(), "{}", coin.ticker());
        assert!(coin.wallet_only_with_switch(&ctx, true), "{}", coin.ticker());
        assert!(coin.wallet_only(&ctx), "{}", coin.ticker());
    }
    let (ctx, local) = eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None);
    assert!(!local.no_local_swap_key());
    assert!(!local.wallet_only(&ctx));
}

/// R50.24 / R49.6: the direct legacy `withdraw` method rejects a Trezor-policy
/// coin, steering clients to the `task::withdraw` API. No device interaction.
#[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
#[test]
fn direct_withdraw_rejected_for_trezor_signer() {
    use futures::compat::Future01CompatExt;
    let (_ctx, coin) = trezor_eth_coin_for_test(EthCoinType::Eth);
    let req = WithdrawRequest {
        memo: None,
        expiration_seconds: None,
        fee_method: None,
        gasless: None,
        amount: 1.into(),
        from: None,
        to: "0x7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94".to_string(),
        coin: "ETH".to_string(),
        max: false,
        fee: None,
    };
    let err = block_on(coin.withdraw(req).compat()).unwrap_err();
    assert!(matches!(err.into_inner(), WithdrawError::UnsupportedError(_)));
}

/// R50.20: a TRON-family coin under the Trezor policy is rejected as unsupported
/// before any device exchange (no connect, PIN, passphrase, or signing).
#[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
#[test]
fn trezor_withdraw_rejects_tron_without_device() {
    let (_ctx, coin) = trezor_eth_coin_for_test(EthCoinType::Tron);
    let err = crate::eth::eth_trezor_withdraw::ensure_trezor_withdraw_supported(&coin).unwrap_err();
    assert!(matches!(err.into_inner(), WithdrawError::UnsupportedError(_)));
}

#[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
#[test]
fn tron_v1_sender_trade_fee_returns_error_without_network() {
    let (_ctx, coin) = trezor_eth_coin_for_test(EthCoinType::Tron);
    let err = block_on(coin.get_sender_trade_fee(TradePreimageValue::Exact(1.into()), FeeApproxStage::WithoutApprox))
        .unwrap_err();
    assert!(matches!(
        err.into_inner(),
        TradePreimageError::InternalError(msg) if msg.contains("not a TRON coin with a node client")
    ));
}

#[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
#[test]
fn tron_v1_wait_for_tx_spend_returns_error_without_decoding() {
    let (_ctx, coin) = trezor_eth_coin_for_test(EthCoinType::Tron);
    let err = coin
        .wait_for_tx_spend(&[], 0, 0, &coin.swap_contract_address())
        .wait()
        .unwrap_err();
    // The TRON spend watch is `tron::swap::watch`'s: a coin without a node client answers a plain error.
    assert!(matches!(err, TransactionErr::Plain(msg) if msg.contains("not a TRON coin")));
}

fn legacy_eip155_vector_bytes() -> Vec<u8> {
    hex::decode(
        "f86c098504a817c800825208943535353535353535353535353535353535353535880de0b6b3a76400008025a028ef61340bd939bc2195fe537567866003e1a15d3c71ff63e1590620aa636276a067cbe9d8997f761aecb703304b3800ccf555c9f3dc64214b297fb1966a3b6d83",
    )
    .unwrap()
}

#[test]
fn test_signed_eth_tx_from_bytes_legacy_unchanged() {
    let bytes = legacy_eip155_vector_bytes();
    let signed = signed_eth_tx_from_bytes(&bytes).unwrap();
    assert_eq!(alloy::rlp::encode(&*signed), bytes);
    assert_eq!(
        format!("{:x}", signed.tx_hash()),
        "33469b22e9f636356c4160a87eb19df52b7412e8eac32a4a55ffe88ea8350788"
    );
}

fn typed_envelope(type_byte: u8) -> Vec<u8> {
    // `type_byte || rlp(list of a few plausible fields)`; need not be a valid typed transaction.
    let mut bytes = vec![type_byte];
    bytes.extend_from_slice(&alloy::rlp::encode(&vec![1u64, 2, 3]));
    bytes
}

#[test]
fn test_signed_eth_tx_from_bytes_typed_eip4844_and_eip7702_rejected() {
    for (type_byte, name) in [(0x03u8, "EIP-4844"), (0x04, "EIP-7702")] {
        let bytes = typed_envelope(type_byte);
        let err = signed_eth_tx_from_bytes(&bytes).unwrap_err();
        assert!(err.contains(&format!("type 0x{type_byte:02x}")), "{err}");
        assert!(err.contains(name), "{err}");
        assert!(err.contains("only legacy, EIP-2930 and EIP-1559"), "{err}");
        assert!(err.contains(&format!("payload length {} bytes", bytes.len())), "{err}");
        assert!(!err.contains('\n'));
    }
}

#[test]
fn test_signed_eth_tx_from_bytes_typed_unknown() {
    let bytes = typed_envelope(0x7f);
    let err = signed_eth_tx_from_bytes(&bytes).unwrap_err();
    assert!(err.contains("type 0x7f"), "{err}");
    assert!(err.contains("unknown type"), "{err}");
    assert!(err.contains("only legacy, EIP-2930 and EIP-1559"), "{err}");
}

#[test]
fn test_signed_eth_tx_from_bytes_malformed_supported_typed_reports_length_and_prefix() {
    for type_byte in [0x01u8, 0x02] {
        let bytes = typed_envelope(type_byte);
        let err = signed_eth_tx_from_bytes(&bytes).unwrap_err();
        assert!(err.contains(&format!("payload length {} bytes", bytes.len())), "{err}");
        assert!(err.contains(&format!("0x{type_byte:02x}")), "{err}");
    }
}

#[test]
fn test_signed_eth_tx_from_bytes_non_transaction_payload() {
    // A bare RLP-encoded 32-byte string (e.g. a hash): 0xa0 || 32 bytes.
    let bytes = alloy::rlp::encode(&[0xabu8; 32][..]);
    assert_eq!(bytes.len(), 33);
    let err = signed_eth_tx_from_bytes(&bytes).unwrap_err();
    assert!(err.contains("payload length 33 bytes"), "{err}");
    assert!(err.contains(&format!("first 10 bytes 0xa0{}", "ab".repeat(9))), "{err}");
    assert!(!err.contains("typed EIP-2718"), "{err}");
    assert!(!err.contains('\n'));

    let err = signed_eth_tx_from_bytes(&[]).unwrap_err();
    assert!(err.contains("payload length 0 bytes"), "{err}");
}

mod swap_gas_fee_policy_tx_form {
    //! CRD R35.6.6 / R35.6A.17: the stored swap gas-fee policy decides the pricing and the
    //! serialized form of a swap transaction. These tests exercise the construction and signing
    //! path, not the store-and-echo behaviour of the policy RPCs.
    use super::*;
    use crate::eth::fee_estimation::eip1559::{EstimationSource, FeePerGasEstimated, FeePerGasLevel};
    use mm2_eth::keys::{public_to_address, Secret};
    use std::str::FromStr;

    const SECRET: &str = "4646464646464646464646464646464646464646464646464646464646464646";
    const CHAIN_ID: u64 = 1;

    fn secret() -> Secret { Secret::from_str(SECRET).unwrap() }

    fn sender() -> Address {
        let pair = mm2_eth::keys::KeyPair::from_secret(secret()).unwrap();
        public_to_address(&pair.public())
    }

    fn level(prio: u64, max_fee: u64) -> FeePerGasLevel {
        FeePerGasLevel {
            max_priority_fee_per_gas: U256::from(prio),
            max_fee_per_gas: U256::from(max_fee),
            min_wait_time: None,
            max_wait_time: None,
        }
    }

    /// Three distinguishable tiers, none equal to the legacy gas price used below.
    fn estimate() -> FeePerGasEstimated {
        FeePerGasEstimated {
            base_fee: U256::from(10_000_000_000u64),
            source: EstimationSource::Simple,
            base_fee_trend: String::new(),
            priority_fee_trend: String::new(),
            low: level(1_000_000_000, 12_000_000_000),
            medium: level(2_000_000_000, 14_000_000_000),
            high: level(3_000_000_000, 17_000_000_000),
        }
    }

    fn swap_tx(fee: SwapFee) -> SwapTx {
        SwapTx::new(
            fee,
            U256::from(9u64),
            U256::from(21000u64),
            Action::Call(Address::from_str("3535353535353535353535353535353535353535").unwrap()),
            U256::from(1_000_000_000_000_000_000u64),
            vec![0xde, 0xad, 0xbe, 0xef],
        )
    }

    fn sign_legacy(tx: SwapTx) -> SignedEthTx {
        match tx {
            SwapTx::Legacy(tx) => tx.sign(&secret(), Some(CHAIN_ID)),
            SwapTx::Eip1559(_) => panic!("expected the legacy form"),
        }
    }

    fn sign_typed(tx: SwapTx) -> SignedEthTx {
        match tx {
            SwapTx::Eip1559(tx) => tx.sign(&secret()).unwrap(),
            SwapTx::Legacy(_) => panic!("expected the EIP-1559 form"),
        }
    }

    #[test]
    fn non_legacy_tiers_produce_type_2_with_the_tiers_fee_fields() {
        let est = estimate();
        for (policy, expect) in [
            (SwapGasFeePolicy::Low, &est.low),
            (SwapGasFeePolicy::Medium, &est.medium),
            (SwapGasFeePolicy::High, &est.high),
        ] {
            let fee = eip1559_swap_fee(policy, CHAIN_ID, &est).unwrap();
            let signed = sign_typed(swap_tx(fee));
            let bytes = alloy::rlp::encode(&signed);
            assert_eq!(bytes[0], 0x02, "{:?} must emit a type-2 envelope", policy);
            match &signed.kind {
                TxKind::Typed(t) => {
                    assert_eq!(t.tx_type, 2);
                    assert_eq!(t.chain_id, CHAIN_ID);
                    assert_eq!(t.max_fee_per_gas, Some(expect.max_fee_per_gas), "{:?}", policy);
                    assert_eq!(
                        t.max_priority_fee_per_gas,
                        Some(expect.max_priority_fee_per_gas),
                        "{:?}",
                        policy
                    );
                    assert_eq!(t.gas_price, None, "a type-2 transaction carries no legacy gas_price");
                },
                TxKind::Legacy { .. } => panic!("{:?} emitted the legacy form", policy),
            }
        }
    }

    #[test]
    fn tiers_are_distinct_and_ordered() {
        let est = estimate();
        let fee = |p| match eip1559_swap_fee(p, CHAIN_ID, &est).unwrap() {
            SwapFee::Eip1559 {
                max_fee_per_gas,
                max_priority_fee_per_gas,
                ..
            } => (max_fee_per_gas, max_priority_fee_per_gas),
            SwapFee::Legacy { .. } => panic!("unexpected legacy fee"),
        };
        let (low, medium, high) = (
            fee(SwapGasFeePolicy::Low),
            fee(SwapGasFeePolicy::Medium),
            fee(SwapGasFeePolicy::High),
        );
        assert!(low < medium && medium < high);
    }

    #[test]
    fn legacy_policy_has_no_eip1559_tier() {
        assert!(eip1559_swap_fee(SwapGasFeePolicy::Legacy, CHAIN_ID, &estimate()).is_err());
    }

    #[test]
    fn inconsistent_estimate_is_rejected_not_clamped() {
        let mut est = estimate();
        est.high = level(5_000_000_000, 1_000_000_000);
        assert!(eip1559_swap_fee(SwapGasFeePolicy::High, CHAIN_ID, &est).is_err());
    }

    #[test]
    fn typed_signed_transaction_round_trips_through_our_decoder() {
        let est = estimate();
        for policy in [SwapGasFeePolicy::Low, SwapGasFeePolicy::Medium, SwapGasFeePolicy::High] {
            let fee = eip1559_swap_fee(policy, CHAIN_ID, &est).unwrap();
            let signed = sign_typed(swap_tx(fee));
            assert_eq!(signed.sender(), sender(), "sender recovered at signing time");

            let bytes = alloy::rlp::encode(&signed);
            // Decode the emitted bytes the way a counterparty's bytes are decoded.
            let decoded = signed_eth_tx_from_bytes(&bytes).unwrap();
            assert_eq!(decoded.sender(), sender());
            assert_eq!(decoded.tx_hash(), signed.tx_hash());
            // The identifier is the hash of the whole envelope.
            assert_eq!(decoded.tx_hash(), H256::from_slice(keccak256(&bytes).as_slice()));
            assert_eq!(alloy::rlp::encode(&decoded), bytes);
            assert_eq!(decoded.nonce, U256::from(9u64));
            assert_eq!(decoded.gas, U256::from(21000u64));
            assert_eq!(decoded.value, U256::from(1_000_000_000_000_000_000u64));
            assert_eq!(decoded.data, vec![0xde, 0xad, 0xbe, 0xef]);
        }
    }

    #[test]
    fn typed_signing_message_is_keccak_of_type_byte_and_unsigned_payload() {
        use alloy::rlp::{Encodable, Header};
        let fee = eip1559_swap_fee(SwapGasFeePolicy::Medium, CHAIN_ID, &estimate()).unwrap();
        let SwapTx::Eip1559(tx) = swap_tx(fee) else {
            panic!("expected the EIP-1559 form")
        };
        // Independent construction of 0x02 || rlp([chain_id, nonce, prio, max_fee, gas, to, value,
        // data, access_list]) straight from the EIP, not through alloy's transaction type.
        let to = Address::from_str("3535353535353535353535353535353535353535").unwrap();
        let mut payload = Vec::new();
        CHAIN_ID.encode(&mut payload);
        9u64.encode(&mut payload);
        2_000_000_000u64.encode(&mut payload);
        14_000_000_000u64.encode(&mut payload);
        21000u64.encode(&mut payload);
        to.0[..].encode(&mut payload);
        1_000_000_000_000_000_000u64.encode(&mut payload);
        [0xdeu8, 0xad, 0xbe, 0xef][..].encode(&mut payload);
        Header {
            list: true,
            payload_length: 0,
        }
        .encode(&mut payload); // empty access list
        let mut msg = vec![0x02];
        Header {
            list: true,
            payload_length: payload.len(),
        }
        .encode(&mut msg);
        msg.extend_from_slice(&payload);
        assert_eq!(tx.signing_hash().unwrap(), H256::from_slice(keccak256(&msg).as_slice()));
    }

    #[test]
    fn legacy_form_is_unchanged_and_pinned() {
        let fee = SwapFee::Legacy {
            gas_price: U256::from(20_000_000_000u64),
        };
        // EIP-155 specification vector (empty data) to pin the bytes of the legacy form.
        let tx = SwapTx::new(
            fee,
            U256::from(9u64),
            U256::from(21000u64),
            Action::Call(Address::from_str("3535353535353535353535353535353535353535").unwrap()),
            U256::from(1_000_000_000_000_000_000u64),
            Vec::new(),
        );
        let signed = sign_legacy(tx);
        let expected = hex::decode(
            "f86c098504a817c800825208943535353535353535353535353535353535353535880de0b6b3a76400008025a028ef61340bd939bc2195fe537567866003e1a15d3c71ff63e1590620aa636276a067cbe9d8997f761aecb703304b3800ccf555c9f3dc64214b297fb1966a3b6d83",
        )
        .unwrap();
        assert_eq!(alloy::rlp::encode(&signed), expected);
        assert_eq!(signed.gas_price(), Some(U256::from(20_000_000_000u64)));
        assert!(matches!(signed.kind, TxKind::Legacy { .. }));
    }

    #[test]
    fn legacy_form_with_data_round_trips_and_is_untyped() {
        let signed = sign_legacy(swap_tx(SwapFee::Legacy {
            gas_price: U256::from(7u64),
        }));
        let bytes = alloy::rlp::encode(&signed);
        assert!(bytes[0] >= 0xc0, "legacy form leads with an RLP list header");
        let decoded = signed_eth_tx_from_bytes(&bytes).unwrap();
        assert_eq!(decoded.sender(), sender());
        assert_eq!(decoded.tx_hash(), signed.tx_hash());
    }

    #[test]
    fn default_policy_is_legacy() {
        assert_eq!(SwapGasFeePolicy::default(), SwapGasFeePolicy::Legacy);
    }
}

/// A scripted EVM JSON-RPC node on a local socket, shared by the tests that must run the real
/// network-facing code without a network: every request is answered by the handler closure
/// (`method`, `params` -> `result`). Its thread stops when the node is dropped.
mod scripted_evm_node {
    use serde_json::{json, Value as Json};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    pub struct ScriptedNode {
        pub url: String,
        stop: Arc<AtomicBool>,
    }

    impl Drop for ScriptedNode {
        fn drop(&mut self) { self.stop.store(true, Ordering::SeqCst); }
    }

    type Handler = Arc<dyn Fn(&str, &Json) -> Json + Send + Sync>;

    fn serve(mut stream: TcpStream, handler: &Handler) {
        stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).ok();
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let body_at = loop {
            let n = match stream.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            raw.extend_from_slice(&buf[..n]);
            if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&raw[..end]).to_lowercase();
                let len = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if raw.len() >= end + 4 + len {
                    break end + 4;
                }
            }
        };
        let request: Json = serde_json::from_slice(&raw[body_at..]).unwrap();
        let reply = |req: &Json| {
            let answer = handler(req["method"].as_str().unwrap(), &req["params"]);
            // A handler answers with an error response by returning `{"__rpc_error": {"code": .., "message": ..}}`.
            match answer.get("__rpc_error") {
                Some(error) => json!({"jsonrpc": "2.0", "id": req["id"], "error": error}),
                None => json!({"jsonrpc": "2.0", "id": req["id"], "result": answer}),
            }
        };
        let body = match request.as_array() {
            Some(batch) => Json::Array(batch.iter().map(reply).collect()),
            None => reply(&request),
        }
        .to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).ok();
    }

    /// Starts a node answering every request through `handler`. A method the test did not script
    /// must panic in the handler, so a test never silently depends on an unscripted read.
    pub fn spawn(handler: impl Fn(&str, &Json) -> Json + Send + Sync + 'static) -> ScriptedNode {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = stop.clone();
        let handler: Handler = Arc::new(handler);
        std::thread::spawn(move || {
            while !stop_t.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let handler = handler.clone();
                        std::thread::spawn(move || serve(stream, &handler));
                    },
                    Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
                }
            }
        });
        ScriptedNode { url, stop }
    }
}

/// The serialized form of what the swap send path really broadcasts is pinned against the swap
/// gas-fee policy: the whole path (`SwapOps` entry point, `sign_and_send_transaction_impl`, signing,
/// `eth_sendRawTransaction`) runs against a scripted node on a local socket and the assertion reads
/// the first byte of the broadcast bytes -- the EIP-2718 envelope byte a counterparty parses.
mod swap_send_path_wire_form {
    use super::scripted_evm_node::{spawn, ScriptedNode};
    use super::*;
    use mm2_eth::keys::{public_to_address, KeyPair as EthKeyPair, Secret};
    use serde_json::{json, Value as Json};

    const POLYGON_CHAIN_ID: u64 = 137;

    fn answer(method: &str, params: &Json, sent: &Mutex<Vec<Vec<u8>>>) -> Json {
        match method {
            "parity_nextNonce" | "eth_getTransactionCount" => {
                // The send path polls until the node reports the nonce moved past the used one.
                json!(if sent.lock().unwrap().is_empty() { "0x0" } else { "0x1" })
            },
            "eth_gasPrice" => json!("0x3b9aca00"),
            "eth_feeHistory" => {
                let count = match &params[0] {
                    Json::String(s) => u64::from_str_radix(s.trim_start_matches("0x"), 16).unwrap(),
                    other => other.as_u64().unwrap(),
                } as usize;
                let percentiles = params[2].as_array().map(|p| p.len()).unwrap_or(0);
                json!({
                    "oldestBlock": "0x1",
                    "baseFeePerGas": vec!["0x2540be400"; count + 1],
                    "gasUsedRatio": vec![0.5; count],
                    "reward": vec![vec!["0x3b9aca00"; percentiles]; count],
                })
            },
            "eth_sendRawTransaction" => {
                let raw = params[0].as_str().unwrap().trim_start_matches("0x");
                sent.lock().unwrap().push(hex::decode(raw).unwrap());
                json!(format!("0x{}", "11".repeat(32)))
            },
            other => panic!("the scripted node does not serve `{}`", other),
        }
    }

    fn spawn_send_node() -> (ScriptedNode, Arc<Mutex<Vec<Vec<u8>>>>) {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let sent_h = sent.clone();
        (spawn(move |method, params| answer(method, params, &sent_h)), sent)
    }

    /// An ERC-20 token coin on a chain-137 platform with `policy` as its stored swap gas-fee policy. The
    /// platform carries `"max_eth_tx_type": 2`, as every shipped coin with a non-legacy policy does.
    pub(super) fn polygon_token(url: &str, policy: SwapGasFeePolicy, token_addr: Address) -> (MmArc, EthCoin) {
        polygon_token_with_conf(
            url,
            policy,
            token_addr,
            json!([{"coin": "MATIC", "max_eth_tx_type": 2}]),
            json!({}),
        )
    }

    /// As [`polygon_token`], with `extra_coins` appended to the coins file and `node_conf` merged into the
    /// node configuration (compatibility switches).
    fn polygon_token_with_conf(
        url: &str,
        policy: SwapGasFeePolicy,
        token_addr: Address,
        extra_coins: Json,
        node_conf: Json,
    ) -> (MmArc, EthCoin) {
        let key_pair = EthKeyPair::from_secret_slice(
            &hex::decode("809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f").unwrap(),
        )
        .unwrap();
        let web3 = crate::eth::alloy_compat::build_provider(
            crate::node_url::listed_nodes("TEST", vec![url.to_owned()]),
            vec![],
        )
        .unwrap();
        let mut coins = vec![
            json!({"coin": "USDC-PLG20", "protocol": {"type": "ERC20", "protocol_data":
                {"platform": "MATIC", "contract_address": format!("{:#x}", token_addr)}}}),
        ];
        coins.extend(extra_coins.as_array().unwrap().iter().cloned());
        let mut conf = json!({
            "netid": mm2_net_config::SUPPORTED_NETIDS[0],
            "coins": coins,
        });
        for (k, v) in node_conf.as_object().unwrap() {
            conf[k] = v.clone();
        }
        let ctx = MmCtxBuilder::new().with_conf(conf).into_mm_arc();
        let my_address = public_to_address(&key_pair.public());
        let coin = EthCoin(Arc::new(EthCoinImpl {
            swap_evidence: crate::SwapEvidencePolicy::NotAdopted,
            coin_type: EthCoinType::Erc20 {
                platform: "MATIC".to_owned(),
                token_addr,
            },
            decimals: 6,
            gas_station_url: None,
            gas_station_decimals: ETH_GAS_STATION_DECIMALS,
            history_sync_state: Mutex::new(HistorySyncState::NotEnabled),
            gas_station_policy: GasStationPricePolicy::MeanAverageFast,
            my_address,
            sign_message_prefix: None,
            signer: EthSigner::Local(key_pair),
            swap_contract_address: Address::from_str("9130b257d37a52e52f21054c4da3450c72f595ce").unwrap(),
            fallback_swap_contract: None,
            ticker: "USDC-PLG20".to_owned(),
            web3_instances: vec![Web3Instance::for_test("", web3.clone()).parity_for_test()],
            web3,
            ctx: ctx.weak(),
            required_confirmations: 1.into(),
            tron_api: None,
            tron_gasfree: None,
            nft_swap_v2_contract: None,
            swap_gas_fee_policy: Mutex::new(policy),
            erc20_tokens_infos: Default::default(),
            custom_token: false,
            kept_send_looks: Default::default(),
            claim_fee_raise_cap: None,
            read_cache_times: Default::default(),
            chain_id: Some(POLYGON_CHAIN_ID),
            logs_block_range: DEFAULT_LOGS_BLOCK_RANGE,
            logs_window: Default::default(),
            derivation_method: DerivationMethod::Iguana(my_address),
            swap_v2_contracts: None,
            gas_limit: EthGasLimit::default(),
            gas_limit_v2: EthGasLimitV2::default(),
            estimate_gas_mult: None,
            taker_fee_quote_at_limit: true,
        }));
        (ctx, coin)
    }

    /// The counterparty's `erc20Payment` transaction (legacy form) that the spend refers to.
    fn counterparty_payment(coin: &EthCoin, token_addr: Address) -> Vec<u8> {
        let function = SWAP_CONTRACT.function("erc20Payment").unwrap();
        let data = function
            .encode_input(&[
                Token::FixedBytes(vec![7u8; 32]),
                Token::Uint(U256::from(1_000_000u64)),
                Token::Address(token_addr),
                Token::Address(coin.my_address),
                Token::FixedBytes(vec![9u8; 20]),
                Token::Uint(U256::from(1_800_000_000u64)),
            ])
            .unwrap();
        let unsigned = UnSignedEthTx {
            nonce: U256::from(3u64),
            gas_price: U256::from(1_000_000_000u64),
            gas: U256::from(150_000u64),
            action: Action::Call(coin.swap_contract_address),
            value: U256::zero(),
            data,
        };
        let counterparty =
            Secret::from_str("4646464646464646464646464646464646464646464646464646464646464646").unwrap();
        rlp::encode(&unsigned.sign(&counterparty, Some(POLYGON_CHAIN_ID))).to_vec()
    }

    /// Drives one swap send and returns the bytes the node received.
    fn broadcast(policy: SwapGasFeePolicy, send: impl Fn(&EthCoin, &[u8]) -> TransactionFut) -> Vec<u8> {
        EthCoin::payment_status
            .mock_safe(|_, _, _| MockResult::Return(Box::new(futures01::future::ok(PAYMENT_STATE_SENT.into()))));
        let (node, sent) = spawn_send_node();
        let token_addr = Address::from_str("3c499c542cef5e3811e1192ce70d8cc03d5c3359").unwrap();
        let (_ctx, coin) = polygon_token(&node.url, policy, token_addr);
        let payment = counterparty_payment(&coin, token_addr);
        block_on(send(&coin, &payment).compat()).expect("the swap send succeeds");
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1, "exactly one transaction is broadcast");
        sent[0].clone()
    }

    fn spend_maker_payment(coin: &EthCoin, payment: &[u8]) -> TransactionFut {
        coin.send_taker_spends_maker_payment(
            payment,
            0,
            &[],
            &[5u8; 32],
            &[],
            &Some(BytesJson::from(coin.swap_contract_address.as_bytes().to_vec())),
        )
    }

    fn refund_own_payment(coin: &EthCoin, payment: &[u8]) -> TransactionFut {
        coin.send_taker_refunds_payment(
            payment,
            0,
            &[],
            &[],
            &[],
            &Some(BytesJson::from(coin.swap_contract_address.as_bytes().to_vec())),
        )
    }

    fn assert_untyped_legacy(raw: &[u8]) {
        assert!(
            raw[0] >= 0xc0,
            "legacy form leads with an RLP list header, got 0x{:02x}",
            raw[0]
        );
        let decoded = signed_eth_tx_from_bytes(raw).unwrap();
        assert!(matches!(decoded.kind, TxKind::Legacy { .. }));
    }

    fn assert_type_2(raw: &[u8]) {
        assert_eq!(raw[0], 0x02, "a tier must emit the EIP-1559 envelope byte");
        let decoded = signed_eth_tx_from_bytes(raw).unwrap();
        match &decoded.kind {
            TxKind::Typed(t) => {
                assert_eq!(t.tx_type, 2);
                assert_eq!(t.chain_id, POLYGON_CHAIN_ID);
            },
            TxKind::Legacy { .. } => panic!("decoded as legacy"),
        }
    }

    #[test]
    fn legacy_policy_spend_of_the_counterpartys_payment_is_untyped() {
        assert_untyped_legacy(&broadcast(SwapGasFeePolicy::Legacy, spend_maker_payment));
    }

    #[test]
    fn every_tier_spend_of_the_counterpartys_payment_is_type_2() {
        for policy in [SwapGasFeePolicy::Low, SwapGasFeePolicy::Medium, SwapGasFeePolicy::High] {
            assert_type_2(&broadcast(policy, spend_maker_payment));
        }
    }

    #[test]
    fn refund_follows_the_policy_form() {
        assert_untyped_legacy(&broadcast(SwapGasFeePolicy::Legacy, refund_own_payment));
        assert_type_2(&broadcast(SwapGasFeePolicy::Medium, refund_own_payment));
    }

    // ── CRD D35.7: the per-coin cap on the emitted transaction type ─────────────────────────────

    /// Drives one swap send and returns its outcome with every transaction the node received.
    fn try_broadcast(
        policy: SwapGasFeePolicy,
        extra_coins: Json,
        node_conf: Json,
    ) -> (Result<(), String>, Vec<Vec<u8>>) {
        EthCoin::payment_status
            .mock_safe(|_, _, _| MockResult::Return(Box::new(futures01::future::ok(PAYMENT_STATE_SENT.into()))));
        let (node, sent) = spawn_send_node();
        let token_addr = Address::from_str("3c499c542cef5e3811e1192ce70d8cc03d5c3359").unwrap();
        let (_ctx, coin) = polygon_token_with_conf(&node.url, policy, token_addr, extra_coins, node_conf);
        let payment = counterparty_payment(&coin, token_addr);
        let result = block_on(spend_maker_payment(&coin, &payment).compat())
            .map(|_| ())
            .map_err(|e| format!("{:?}", e));
        let sent = sent.lock().unwrap().clone();
        (result, sent)
    }

    fn platform_with_cap(cap: Json) -> Json { json!([{"coin": "MATIC", "max_eth_tx_type": cap}]) }

    fn assert_refused_without_broadcast(outcome: (Result<(), String>, Vec<Vec<u8>>)) -> String {
        let (result, sent) = outcome;
        let err = result.expect_err("a type above the coin's maximum must be refused at signing");
        assert!(err.contains("refusing to sign a type-2 transaction"), "{err}");
        assert!(
            sent.is_empty(),
            "nothing is broadcast, and in particular no lower type is substituted"
        );
        err
    }

    #[test]
    fn a_sufficient_cap_lets_the_typed_send_proceed() {
        for cap in [2, 3] {
            let (result, sent) = try_broadcast(SwapGasFeePolicy::Medium, platform_with_cap(json!(cap)), json!({}));
            result.expect("the send succeeds");
            assert_eq!(sent.len(), 1);
            assert_type_2(&sent[0]);
        }
    }

    #[test]
    fn an_insufficient_cap_refuses_the_typed_send_at_signing() {
        for cap in [0, 1] {
            let err = assert_refused_without_broadcast(try_broadcast(
                SwapGasFeePolicy::Medium,
                platform_with_cap(json!(cap)),
                json!({}),
            ));
            assert!(err.contains(&format!("is {}", cap)), "{err}");
        }
    }

    #[test]
    fn the_cap_does_not_affect_an_untyped_send() {
        let (result, sent) = try_broadcast(SwapGasFeePolicy::Legacy, platform_with_cap(json!(0)), json!({}));
        result.expect("the send succeeds");
        assert_untyped_legacy(&sent[0]);
    }

    #[test]
    fn an_absent_cap_is_refused_by_default() {
        // The token and its platform are both silent: the default matches the reference, where the absent
        // key reads as 0.
        let absent = assert_refused_without_broadcast(try_broadcast(
            SwapGasFeePolicy::Medium,
            json!([{"coin": "MATIC"}]),
            json!({}),
        ));
        // The refusal is the one an explicit cap of 0 gets, down to the stated maximum.
        let explicit_zero = assert_refused_without_broadcast(try_broadcast(
            SwapGasFeePolicy::Medium,
            platform_with_cap(json!(0)),
            json!({}),
        ));
        assert!(
            absent.contains("is 0 ") && explicit_zero.contains("is 0 "),
            "{absent} / {explicit_zero}"
        );
        // An untyped send is unaffected by the default.
        let (result, sent) = try_broadcast(SwapGasFeePolicy::Legacy, json!([{"coin": "MATIC"}]), json!({}));
        result.expect("the send succeeds");
        assert_untyped_legacy(&sent[0]);
    }

    #[test]
    fn the_switch_makes_an_absent_cap_unrestricted() {
        let switch = json!({ "max_eth_tx_type_absent_unrestricted": true });
        let (result, sent) = try_broadcast(SwapGasFeePolicy::Medium, json!([{"coin": "MATIC"}]), switch.clone());
        result.expect("the send succeeds");
        assert_type_2(&sent[0]);
        // An untyped send is unaffected by the switch.
        let (result, sent) = try_broadcast(SwapGasFeePolicy::Legacy, json!([]), switch.clone());
        result.expect("the send succeeds");
        assert_untyped_legacy(&sent[0]);
        // The switch never overrides a key that is present.
        assert_refused_without_broadcast(try_broadcast(
            SwapGasFeePolicy::Medium,
            platform_with_cap(json!(0)),
            switch.clone(),
        ));
        let (result, sent) = try_broadcast(SwapGasFeePolicy::Medium, platform_with_cap(json!(2)), switch);
        result.expect("the send succeeds");
        assert_type_2(&sent[0]);
    }

    #[test]
    fn anything_but_the_boolean_true_leaves_the_switch_off() {
        for off in [json!("true"), json!(1), json!(false), json!(null)] {
            assert_refused_without_broadcast(try_broadcast(
                SwapGasFeePolicy::Medium,
                json!([]),
                json!({ "max_eth_tx_type_absent_unrestricted": off }),
            ));
        }
    }

    /// The token coin (USDC-PLG20) has no `max_eth_tx_type` of its own; its platform (MATIC) does. The
    /// precedence of a token's own entry over the platform's is pinned by `resolve_max_eth_tx_type`.
    #[test]
    fn a_token_inherits_its_platforms_cap() {
        assert_refused_without_broadcast(try_broadcast(
            SwapGasFeePolicy::High,
            platform_with_cap(json!(0)),
            json!({}),
        ));
        let (result, sent) = try_broadcast(SwapGasFeePolicy::High, platform_with_cap(json!(2)), json!({}));
        result.expect("the send succeeds");
        assert_type_2(&sent[0]);
    }
}

/// Tests that used to talk to live EVM nodes and now run the same real code against a scripted local
/// node (see [`scripted_evm_node`]). Do not point them back at a network: the hosts and the Ropsten
/// chain they used are gone, and a keyless public endpoint refuses the archive reads such tests need.
mod scripted_node_ports {
    use super::scripted_evm_node::spawn;
    use super::*;
    use mm2_eth::keys::{KeyPair as EthKeyPair, Secret};
    use serde_json::{json, Value as Json};
    use std::collections::HashMap;

    const TEST_KEY: &str = "809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f";
    const TOKEN_ADDR: &str = "a1d6df714f91debf4e0802a542e13067f31b8262";
    const FEE_BLOCK: u64 = 1_000;
    const ETH_FEE: &str = "0.000526435076465";
    const ERC20_FEE: &str = "5.548262548262548262";

    fn fee_addr() -> Address { addr_from_raw_pubkey(test_dex_fee_addr_raw_pubkey()).unwrap() }

    /// The `eth_getTransactionByHash` result a node reports for a legacy transaction mined in `block`.
    fn rpc_tx(tx: &SignedEthTx, block: u64) -> Json {
        let to = match &tx.action {
            Action::Call(addr) => json!(format!("{:#x}", addr)),
            Action::Create => Json::Null,
        };
        json!({
            "type": "0x0",
            "hash": format!("{:#x}", tx.tx_hash()),
            "nonce": format!("{:#x}", tx.nonce),
            "blockHash": format!("0x{}", "22".repeat(32)),
            "blockNumber": format!("{:#x}", block),
            "transactionIndex": "0x0",
            "from": format!("{:#x}", tx.sender()),
            "to": to,
            "value": format!("{:#x}", tx.value),
            "gas": format!("{:#x}", tx.gas),
            "gasPrice": format!("{:#x}", tx.gas_price().expect("a legacy transaction")),
            "input": format!("0x{}", hex::encode(&tx.data)),
            "v": format!("{:#x}", tx.v),
            "r": format!("{:#x}", tx.r),
            "s": format!("{:#x}", tx.s),
        })
    }

    /// A dex-fee transaction signed by the test key, as the fee payer would have sent it:
    /// a plain transfer for ETH, `transfer(fee_addr, amount)` on the token contract for an ERC20.
    fn fee_tx(erc20: bool) -> SignedEthTx {
        let (to, value, data) = if erc20 {
            let amount = wei_from_big_decimal(&ERC20_FEE.parse().unwrap(), 18).unwrap();
            let data = ERC20_CONTRACT
                .function("transfer")
                .unwrap()
                .encode_input(&[Token::Address(fee_addr()), Token::Uint(amount)])
                .unwrap();
            (Address::from_str(TOKEN_ADDR).unwrap(), U256::zero(), data)
        } else {
            let amount = wei_from_big_decimal(&ETH_FEE.parse().unwrap(), 18).unwrap();
            (fee_addr(), amount, vec![])
        };
        let secret = Secret::from_str(TEST_KEY).unwrap();
        let tx = SwapTx::new(
            SwapFee::Legacy {
                gas_price: U256::from(50_000_000_000u64),
            },
            U256::from(7u64),
            U256::from(100_000u64),
            Action::Call(to),
            value,
            data,
        );
        match tx {
            SwapTx::Legacy(tx) => tx.sign(&secret, Some(1)),
            SwapTx::Eip1559(_) => unreachable!("a legacy fee was given"),
        }
    }

    /// Runs `validate_fee` for `fee_tx(erc20)` against a node that reports it mined in `FEE_BLOCK`.
    /// `expected_sender` is `None` for the sender that really signed it.
    fn validate(erc20: bool, wrong_sender: bool, min_block_number: u64) -> Result<(), String> {
        let tx = fee_tx(erc20);
        let reported = rpc_tx(&tx, FEE_BLOCK);
        let hash = format!("{:#x}", tx.tx_hash());
        // `validate_fee` reads the transaction by hash and nothing else.
        let node = spawn(move |method, params| match method {
            "eth_getTransactionByHash" => {
                assert_eq!(params[0].as_str().unwrap(), hash);
                reported.clone()
            },
            other => panic!("the scripted node does not serve `{}`", other),
        });
        let coin_type = if erc20 {
            EthCoinType::Erc20 {
                platform: "ETH".to_string(),
                token_addr: Address::from_str(TOKEN_ADDR).unwrap(),
            }
        } else {
            EthCoinType::Eth
        };
        let (_ctx, coin) = eth_coin_for_test(coin_type, vec![node.url.clone()], None);
        // As the original tests did: the transaction is fetched back through the node's own answer.
        let fetched = {
            use alloy::providers::Provider as _;
            let hash = alloy::primitives::B256::from_slice(tx.tx_hash().as_bytes());
            let alloy_tx = block_on(coin.web3.get_transaction_by_hash(hash)).unwrap().unwrap();
            signed_tx_from_alloy_tx(alloy_tx).unwrap()
        };
        let sender = sender_compressed_pub(&fetched);
        let fetched = fetched.into();
        let amount: BigDecimal = if erc20 { ERC20_FEE } else { ETH_FEE }.parse().unwrap();
        let expected_sender: &[u8] = if wrong_sender {
            test_dex_fee_addr_raw_pubkey()
        } else {
            &sender
        };
        coin.validate_fee(ValidateFeeArgs {
            fee_tx: &fetched,
            expected_sender,
            fee_addr: test_dex_fee_addr_raw_pubkey(),
            dex_fee: &DexFee::Standard(amount.into()),
            min_block_number,
            uuid: &[],
        })
        .wait()
    }

    // The four tests below used to fetch two real mainnet dex-fee transactions through a hosted
    // Infura project and a community node; both hosts are gone or keyless-refused. Each now signs an
    // equivalent fee transaction with the test key and serves it from a scripted node.

    #[test]
    fn validate_dex_fee_invalid_sender_eth() {
        let err = validate(false, true, 0).unwrap_err();
        assert!(err.contains("was sent from wrong address"), "{err}");
    }

    #[test]
    fn validate_dex_fee_invalid_sender_erc() {
        let err = validate(true, true, 0).unwrap_err();
        assert!(err.contains("was sent from wrong address"), "{err}");
    }

    #[test]
    fn validate_dex_fee_eth_confirmed_before_min_block() {
        // Mined in FEE_BLOCK, so a min_block at or above it must be rejected, one below it accepted.
        let err = validate(false, false, FEE_BLOCK + 1).unwrap_err();
        assert!(err.contains("confirmed before min_block"), "{err}");
        let err = validate(false, false, FEE_BLOCK).unwrap_err();
        assert!(err.contains("confirmed before min_block"), "{err}");
        validate(false, false, FEE_BLOCK - 1).unwrap();
    }

    #[test]
    fn validate_dex_fee_erc_confirmed_before_min_block() {
        let err = validate(true, false, FEE_BLOCK + 1).unwrap_err();
        assert!(err.contains("confirmed before min_block"), "{err}");
        let err = validate(true, false, FEE_BLOCK).unwrap_err();
        assert!(err.contains("confirmed before min_block"), "{err}");
        validate(true, false, FEE_BLOCK - 1).unwrap();
    }

    /// A fee transaction of another coin family is refused with an error before any node request:
    /// the coin's only node address is unreachable and the call still answers at once.
    #[test]
    fn validate_dex_fee_non_evm_tx_is_an_error() {
        let (_ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None);
        let fee_tx = TransactionEnum::UtxoTx(crate::UtxoTx::default());
        let err = coin
            .validate_fee(ValidateFeeArgs {
                fee_tx: &fee_tx,
                expected_sender: test_dex_fee_addr_raw_pubkey(),
                fee_addr: test_dex_fee_addr_raw_pubkey(),
                dex_fee: &DexFee::Standard("0.001".into()),
                min_block_number: 0,
                uuid: &[],
            })
            .wait()
            .unwrap_err();
        assert!(err.contains("is not an EVM transaction"), "{err}");
    }

    /// Several transactions sent at once must each get a distinct, consecutive nonce.
    ///
    /// The original sent five transactions at once to a public dev node and only checked that every
    /// send succeeded and the nonce lookup was logged, which cannot detect a nonce collision on its
    /// own. The scripted node here behaves like a real one in the one respect that matters: its
    /// next nonce moves only when a transaction is actually broadcast. Without the nonce lock the five
    /// concurrent sends would all read nonce 0; the assertion is that the nodes saw 0..5 exactly once.
    #[test]
    fn test_nonce_lock() {
        use futures::future::join_all;
        use mm2_test_helpers::for_tests::wait_for_log;

        let sent: Arc<std::sync::Mutex<Vec<u64>>> = Arc::default();
        let sent_h = sent.clone();
        let node = spawn(move |method, params| match method {
            "parity_nextNonce" | "eth_getTransactionCount" => json!(format!("{:#x}", sent_h.lock().unwrap().len())),
            "eth_gasPrice" => json!("0x3b9aca00"),
            "eth_feeHistory" => json!({
                "oldestBlock": "0x1",
                "baseFeePerGas": ["0x3b9aca00", "0x3b9aca00"],
                "gasUsedRatio": [0.5],
                "reward": [[]],
            }),
            "eth_sendRawTransaction" => {
                let raw = hex::decode(params[0].as_str().unwrap().trim_start_matches("0x")).unwrap();
                let tx = signed_eth_tx_from_bytes(&raw).unwrap();
                sent_h.lock().unwrap().push(tx.nonce.as_u64());
                json!(format!("{:#x}", tx.tx_hash()))
            },
            other => panic!("the scripted node does not serve `{}`", other),
        });
        let (ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec![node.url.clone()], None);
        let futures: Vec<_> = (0..5)
            .map(|_| {
                sign_and_send_transaction_impl(
                    ctx.clone(),
                    coin.clone(),
                    1000000000000u64.into(),
                    Action::Call(coin.my_address),
                    vec![],
                    21000.into(),
                )
            })
            .collect();
        for result in block_on(join_all(futures)) {
            result.unwrap();
        }
        let mut nonces = sent.lock().unwrap().clone();
        nonces.sort_unstable();
        assert_eq!(nonces, vec![0, 1, 2, 3, 4], "each transaction must use its own nonce");
        block_on(wait_for_log(&ctx, 1.1, |line| line.contains("get_addr_nonce…"))).unwrap();
    }

    /// `get_addr_nonce` asks every configured node and answers with the highest nonce (CRD ch.35 R35.1.12).
    ///
    /// The original (`#[ignore]`d, Ropsten via a hosted project key, a gas station that is gone, and a
    /// real broadcast) only logged the nonce afterwards. What it was after, several URLs of which one
    /// is dead, is checked here: one node lags and one never answers. The lagging node must not hold the
    /// answer: the highest value wins in the first round.
    #[test]
    fn test_nonce_several_urls() {
        let lagging_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lag = lagging_calls.clone();
        let behind = spawn(move |method, _| match method {
            "eth_getTransactionCount" => {
                lag.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                json!("0x4")
            },
            other => panic!("the scripted node does not serve `{}`", other),
        });
        let ahead = spawn(|method, _| match method {
            "eth_getTransactionCount" => json!("0x5"),
            other => panic!("the scripted node does not serve `{}`", other),
        });
        // A closed loopback port stands in for the node that never answers.
        let dead_url = crate::closed_port::closed_url();
        let instances: Vec<Web3Instance> = [behind.url.clone(), ahead.url.clone(), dead_url]
            .into_iter()
            .map(|url| {
                Web3Instance::for_test(
                    "",
                    crate::eth::alloy_compat::build_provider(crate::node_url::listed_nodes("TEST", vec![url]), vec![])
                        .unwrap(),
                )
            })
            .collect();
        let key = EthKeyPair::from_secret_slice(&hex::decode(TEST_KEY).unwrap()).unwrap();
        let nonce = get_addr_nonce(key.address(), instances, vec![]).wait().unwrap();
        assert_eq!(nonce, U256::from(5u64));
        assert_eq!(
            lagging_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the lagging node is asked once; its disagreement forces no second round"
        );
    }

    /// CRD ch.56 R5, R6, D5 (tests T4, T5, T6): the "fee cap below block base fee" rejection is a typed error,
    /// and a gas-limit estimation carries the fee fields the transaction is signed with.
    mod fee_cap_below_base_fee {
        use super::super::swap_send_path_wire_form::polygon_token;
        use super::*;
        use crate::request_fee_scope::with_request_fee_scope;
        use crate::FeeCapBelowBaseFee;
        use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};

        // ── T4: the classification, no node ─────────────────────────────────────────────────────────────────

        /// The observed text of CRD ch.56 §56.1A, as the daemon's own log renders the error.
        const FIELD_LINE: &str = "Transport error: server returned an error response: error code -32000: failed \
            with 16777216 gas: max fee per gas less than block base fee: address \
            0x8F7248e7a636aEc5b175AA30d742f99504fC2D4c, maxFeePerGas: 260384509, baseFee: 289502753 \
            (node https://ethereum.public.blockpi.network)";

        const PHRASES: [&str; 3] = [
            "max fee per gas less than block base fee",
            "fee cap less than block base fee",
            "miner premium is negative",
        ];

        fn rejection(cap: u64, base: u64, node: Option<&str>) -> FeeCapBelowBaseFee {
            FeeCapBelowBaseFee {
                max_fee_per_gas: Some(U256::from(cap)),
                base_fee: Some(U256::from(base)),
                node: node.map(str::to_owned),
            }
        }

        #[test]
        fn the_observed_field_line_is_classified_with_both_amounts_and_the_node() {
            assert_eq!(
                classify_fee_cap_below_base_fee(FIELD_LINE),
                Some(rejection(
                    260_384_509,
                    289_502_753,
                    Some("https://ethereum.public.blockpi.network")
                ))
            );
        }

        #[test]
        fn every_phrasing_is_classified_embedded_in_the_observed_shape_and_bare() {
            for phrase in PHRASES {
                let embedded = format!(
                    "server returned an error response: error code -32000: failed with 16777216 gas: {phrase}: \
                     address 0x8F7248e7a636aEc5b175AA30d742f99504fC2D4c, maxFeePerGas: 260384509, \
                     baseFee: 289502753"
                );
                assert_eq!(
                    classify_fee_cap_below_base_fee(&embedded),
                    Some(rejection(260_384_509, 289_502_753, None)),
                    "{phrase}"
                );
                assert_eq!(
                    classify_fee_cap_below_base_fee(phrase),
                    Some(FeeCapBelowBaseFee {
                        max_fee_per_gas: None,
                        base_fee: None,
                        node: None
                    }),
                    "bare: {phrase}"
                );
                // The node label alone, without the amounts.
                let labelled = format!("{phrase} (node http://127.0.0.1:8545)");
                assert_eq!(
                    classify_fee_cap_below_base_fee(&labelled).and_then(|r| r.node),
                    Some("http://127.0.0.1:8545".to_owned()),
                    "{phrase}"
                );
            }
        }

        #[test]
        fn a_similar_error_about_something_else_is_not_classified() {
            for text in [
                "server returned an error response: error code -32000: failed with 16777216 gas: insufficient \
                 funds for gas * price + value: address 0x8F7248e7a636aEc5b175AA30d742f99504fC2D4c have 0 want \
                 5000000000000000",
                "error code -32000: gas required exceeds allowance (0)",
                "error code -32016: The execution failed due to an exception.",
                "execution reverted",
                // The spelling is the node's: a near miss is not a match.
                "Max Fee Per Gas Less Than Block Base Fee",
                "max fee per gas less than block",
                "",
            ] {
                assert_eq!(classify_fee_cap_below_base_fee(text), None, "{text}");
            }
        }

        #[test]
        fn the_typed_error_reaches_every_error_type_of_the_coin_layer_unflattened() {
            let typed = || Web3RpcError::FeeCapBelowBaseFee(classify_fee_cap_below_base_fee(FIELD_LINE).unwrap());
            let expected = classify_fee_cap_below_base_fee(FIELD_LINE).unwrap();
            assert!(matches!(WithdrawError::from(typed()), WithdrawError::FeeCapBelowBaseFee(r) if r == expected));
            assert!(
                matches!(TradePreimageError::from(typed()), TradePreimageError::FeeCapBelowBaseFee(r) if r == expected)
            );
            assert!(matches!(BalanceError::from(typed()), BalanceError::FeeCapBelowBaseFee(r) if r == expected));
            // The rejection of a Transport text stays what it was.
            assert!(matches!(
                TradePreimageError::from(Web3RpcError::Transport("down".to_owned())),
                TradePreimageError::Transport(_)
            ));
        }

        #[test]
        fn the_user_text_names_both_amounts_and_the_host_only_node_label() {
            let text = classify_fee_cap_below_base_fee(FIELD_LINE).unwrap().to_string();
            assert!(text.contains("0.260384509 gwei (260384509 wei)"), "{text}");
            assert!(text.contains("0.289502753 gwei (289502753 wei)"), "{text}");
            assert!(
                text.contains("(node https://ethereum.public.blockpi.network)"),
                "{text}"
            );
            assert!(
                !text.contains("0x8F7248e7"),
                "the account address is not repeated: {text}"
            );
            // Whole gwei and amounts above a gwei.
            let text = rejection(3_000_000_000, 12_500_000_001, None).to_string();
            assert!(text.contains("3 gwei (3000000000 wei)"), "{text}");
            assert!(text.contains("12.500000001 gwei (12500000001 wei)"), "{text}");
            // Without the amounts the text still says what happened.
            assert!(classify_fee_cap_below_base_fee(PHRASES[0])
                .unwrap()
                .to_string()
                .contains("below the block base fee"));
        }

        #[test]
        fn the_rpc_error_types_carry_it_as_their_own_variant_with_decimal_wei_in_the_json() {
            let err = WithdrawError::FeeCapBelowBaseFee(classify_fee_cap_below_base_fee(FIELD_LINE).unwrap());
            assert_eq!(
                common::HttpStatusCode::status_code(&err),
                http::StatusCode::INTERNAL_SERVER_ERROR
            );
            let json = serde_json::to_value(&err).unwrap();
            assert_eq!(json["error_type"], "FeeCapBelowBaseFee");
            assert_eq!(json["error_data"]["max_fee_per_gas"], "260384509");
            assert_eq!(json["error_data"]["base_fee"], "289502753");
            let back: WithdrawError = serde_json::from_value(json).unwrap();
            assert!(matches!(back, WithdrawError::FeeCapBelowBaseFee(_)));
        }

        // ── the scripted fee market ─────────────────────────────────────────────────────────────────────────

        /// How the base fee moves when an `eth_estimateGas` arrives, before the node validates it.
        #[derive(Clone, Copy, PartialEq)]
        enum Rise {
            /// It does not move.
            Never,
            /// It rises by one-eighth, once: the first estimation arrives one block later than the price query.
            Once,
            /// It rises by one-eighth at every estimation: no retry can catch up.
            Always,
        }

        /// A chain whose base fee is `seen` when the daemon asks for a price, and whose node validates the fee
        /// fields of every estimation request against the base fee of that moment.
        struct FeeMarket {
            seen: AtomicU64,
            rise: Rise,
            risen: AtomicBool,
            /// The `eth_estimateGas` request objects, in arrival order.
            estimates: Mutex<Vec<Json>>,
            /// The raw transactions broadcast, and whether a broadcast is rejected as underpriced.
            sent: Mutex<Vec<Vec<u8>>>,
            reject_broadcast: bool,
            gas_price_queries: AtomicUsize,
            fee_history_queries: AtomicUsize,
        }

        const BASE_FEE: u64 = 100_000_000_000;
        const ESTIMATED_GAS: u64 = 60_000;
        const TIP: u64 = 1_000_000_000;

        impl FeeMarket {
            fn new(rise: Rise) -> Arc<FeeMarket> {
                Arc::new(FeeMarket {
                    seen: AtomicU64::new(BASE_FEE),
                    rise,
                    risen: AtomicBool::new(false),
                    estimates: Mutex::default(),
                    sent: Mutex::default(),
                    reject_broadcast: false,
                    gas_price_queries: AtomicUsize::new(0),
                    fee_history_queries: AtomicUsize::new(0),
                })
            }

            fn rejecting_broadcast() -> Arc<FeeMarket> {
                Arc::new(FeeMarket {
                    seen: AtomicU64::new(BASE_FEE),
                    rise: Rise::Never,
                    risen: AtomicBool::new(false),
                    estimates: Mutex::default(),
                    sent: Mutex::default(),
                    reject_broadcast: true,
                    gas_price_queries: AtomicUsize::new(0),
                    fee_history_queries: AtomicUsize::new(0),
                })
            }

            fn node(self: &Arc<Self>) -> super::super::scripted_evm_node::ScriptedNode {
                let market = self.clone();
                spawn(move |method, params| market.answer(method, params))
            }

            fn quantity(value: &Json) -> u64 {
                match value {
                    Json::String(s) => u64::from_str_radix(s.trim_start_matches("0x"), 16).unwrap(),
                    other => other.as_u64().unwrap(),
                }
            }

            fn answer(&self, method: &str, params: &Json) -> Json {
                let hex = |v: u64| json!(format!("{v:#x}"));
                match method {
                    "parity_nextNonce" | "eth_getTransactionCount" => hex(self.sent.lock().unwrap().len() as u64),
                    "eth_gasPrice" => {
                        self.gas_price_queries.fetch_add(1, AtomicOrdering::SeqCst);
                        hex(self.seen.load(AtomicOrdering::SeqCst))
                    },
                    "eth_feeHistory" => {
                        self.fee_history_queries.fetch_add(1, AtomicOrdering::SeqCst);
                        let seen = self.seen.load(AtomicOrdering::SeqCst);
                        let count = Self::quantity(&params[0]) as usize;
                        let percentiles = params[2].as_array().map(|p| p.len()).unwrap_or(0);
                        // The oldest entry is a block old: the mined block of a one-block request is below the
                        // base fee the pending block carries, as on a chain whose blocks are full.
                        let mut base_fees = vec![hex(seen); count + 1];
                        base_fees[0] = hex(seen / 10 * 9);
                        json!({
                            "oldestBlock": "0x1",
                            "baseFeePerGas": base_fees,
                            "gasUsedRatio": vec![0.5; count],
                            "reward": vec![vec![hex(TIP); percentiles]; count],
                        })
                    },
                    // The allowance of the swap contract: none.
                    "eth_call" => json!(format!("0x{}", "00".repeat(32))),
                    "eth_estimateGas" => {
                        let request = params[0].clone();
                        self.estimates.lock().unwrap().push(request.clone());
                        let base = match self.rise {
                            Rise::Never => self.seen.load(AtomicOrdering::SeqCst),
                            Rise::Once if self.risen.swap(true, AtomicOrdering::SeqCst) => {
                                self.seen.load(AtomicOrdering::SeqCst)
                            },
                            Rise::Once | Rise::Always => {
                                let risen = self.seen.load(AtomicOrdering::SeqCst) / 8 * 9;
                                self.seen.store(risen, AtomicOrdering::SeqCst);
                                risen
                            },
                        };
                        // A legacy price counts as both caps.
                        let cap = request
                            .get("maxFeePerGas")
                            .or_else(|| request.get("gasPrice"))
                            .map(Self::quantity);
                        match cap {
                            Some(cap) if cap < base => json!({"__rpc_error": {
                                "code": -32000,
                                "message": format!(
                                    "failed with 16777216 gas: max fee per gas less than block base fee: address \
                                     {}, maxFeePerGas: {cap}, baseFee: {base}",
                                    request["from"].as_str().unwrap_or("0x")
                                ),
                            }}),
                            _ => hex(ESTIMATED_GAS),
                        }
                    },
                    "eth_sendRawTransaction" => {
                        let raw = hex::decode(params[0].as_str().unwrap().trim_start_matches("0x")).unwrap();
                        if self.reject_broadcast {
                            let tx = signed_eth_tx_from_bytes(&raw).unwrap();
                            let (max_fee, _, price) = Self::fees_of(&tx);
                            let cap = max_fee.or(price).unwrap();
                            return json!({"__rpc_error": {
                                "code": -32000,
                                "message": format!(
                                    "max fee per gas less than block base fee: address {:#x}, maxFeePerGas: {cap}, \
                                     baseFee: {}",
                                    tx.sender(),
                                    cap + 1
                                ),
                            }});
                        }
                        self.sent.lock().unwrap().push(raw);
                        json!(format!("0x{}", "11".repeat(32)))
                    },
                    other => panic!("the scripted node does not serve `{}`", other),
                }
            }

            /// `(max fee, max priority fee, gas price)` of a signed transaction, whichever form it has.
            fn fees_of(tx: &SignedEthTx) -> (Option<U256>, Option<U256>, Option<U256>) {
                match &tx.kind {
                    TxKind::Legacy { gas_price } => (None, None, Some(*gas_price)),
                    TxKind::Typed(t) => (t.max_fee_per_gas, t.max_priority_fee_per_gas, t.gas_price),
                }
            }

            /// Wei out of a quantity member of a recorded estimation request.
            fn field(request: &Json, member: &str) -> Option<U256> {
                request.get(member).map(|v| U256::from(Self::quantity(v)))
            }
        }

        fn token(node: &super::super::scripted_evm_node::ScriptedNode, policy: SwapGasFeePolicy) -> (MmArc, EthCoin) {
            polygon_token(
                &node.url,
                policy,
                Address::from_str("3c499c542cef5e3811e1192ce70d8cc03d5c3359").unwrap(),
            )
        }

        fn spender() -> Address { Address::from_str("9130b257d37a52e52f21054c4da3450c72f595ce").unwrap() }

        /// The fee fields of the one signed transaction the node received: `(max fee, max priority fee, price)`.
        fn signed_fees(market: &FeeMarket) -> (Option<U256>, Option<U256>, Option<U256>) {
            let sent = market.sent.lock().unwrap();
            assert_eq!(sent.len(), 1, "exactly one transaction is broadcast");
            FeeMarket::fees_of(&signed_eth_tx_from_bytes(&sent[0]).unwrap())
        }

        fn approve(coin: &EthCoin) -> Result<SignedEthTx, TransactionErr> {
            block_on(coin.approve_for_v1_payment(spender(), U256::max_value()).compat())
        }

        // ── T5: the estimation carries the fee fields the transaction is signed with ──────────────────────────

        #[test]
        fn t5_the_swap_approve_estimate_carries_the_pair_of_the_signed_approve_under_a_tier() {
            for policy in [SwapGasFeePolicy::Low, SwapGasFeePolicy::Medium, SwapGasFeePolicy::High] {
                let market = FeeMarket::new(Rise::Never);
                let node = market.node();
                let (_ctx, coin) = token(&node, policy);
                approve(&coin).expect("the approve succeeds");

                let estimates = market.estimates.lock().unwrap().clone();
                assert_eq!(estimates.len(), 1, "{policy:?}");
                let (max_fee, priority, price) = signed_fees(&market);
                assert!(price.is_none(), "a tier signs a type-2 transaction");
                assert!(max_fee.is_some() && priority.is_some());
                assert_eq!(FeeMarket::field(&estimates[0], "maxFeePerGas"), max_fee, "{policy:?}");
                assert_eq!(
                    FeeMarket::field(&estimates[0], "maxPriorityFeePerGas"),
                    priority,
                    "{policy:?}"
                );
                assert!(estimates[0].get("gasPrice").is_none(), "{policy:?}: no legacy price");
                // One fee fetch priced both the estimation and the signature.
                assert_eq!(market.fee_history_queries.load(AtomicOrdering::SeqCst), 1, "{policy:?}");
            }
        }

        #[test]
        fn t5_the_swap_approve_estimate_carries_the_gas_price_of_the_signed_approve_under_the_legacy_policy() {
            let market = FeeMarket::new(Rise::Never);
            let node = market.node();
            let (_ctx, coin) = token(&node, SwapGasFeePolicy::Legacy);
            approve(&coin).expect("the approve succeeds");

            let estimates = market.estimates.lock().unwrap().clone();
            assert_eq!(estimates.len(), 1);
            let (max_fee, priority, price) = signed_fees(&market);
            assert!(
                max_fee.is_none() && priority.is_none(),
                "the legacy policy signs an untyped transaction"
            );
            assert!(price.is_some());
            assert_eq!(FeeMarket::field(&estimates[0], "gasPrice"), price);
            assert!(estimates[0].get("maxFeePerGas").is_none() && estimates[0].get("maxPriorityFeePerGas").is_none());
            assert_eq!(
                market.gas_price_queries.load(AtomicOrdering::SeqCst),
                1,
                "one price fetch"
            );
        }

        fn allowance_is_short(coin: &EthCoin) -> Result<TradeFee, MmError<TradePreimageError>> {
            block_on(coin.get_sender_trade_fee(TradePreimageValue::Exact(1.into()), FeeApproxStage::WithoutApprox))
        }

        #[test]
        fn t5_the_trade_preimage_approve_estimate_carries_the_tier_pair_or_the_legacy_price() {
            // A tier: both caps of the tier, which the signing path would take, and no legacy price.
            let market = FeeMarket::new(Rise::Never);
            let node = market.node();
            let (_ctx, coin) = token(&node, SwapGasFeePolicy::Medium);
            allowance_is_short(&coin).expect("the preview succeeds");
            let tier = block_on(coin.get_eip1559_gas_fee(false)).unwrap().medium;
            let estimates = market.estimates.lock().unwrap().clone();
            assert_eq!(estimates.len(), 1);
            assert_eq!(
                FeeMarket::field(&estimates[0], "maxFeePerGas"),
                Some(tier.max_fee_per_gas)
            );
            assert_eq!(
                FeeMarket::field(&estimates[0], "maxPriorityFeePerGas"),
                Some(tier.max_priority_fee_per_gas)
            );
            assert!(estimates[0].get("gasPrice").is_none());

            // The legacy policy: the price alone.
            let market = FeeMarket::new(Rise::Never);
            let node = market.node();
            let (_ctx, coin) = token(&node, SwapGasFeePolicy::Legacy);
            allowance_is_short(&coin).expect("the preview succeeds");
            let estimates = market.estimates.lock().unwrap().clone();
            assert_eq!(estimates.len(), 1);
            assert!(FeeMarket::field(&estimates[0], "gasPrice").is_some());
            assert!(estimates[0].get("maxFeePerGas").is_none() && estimates[0].get("maxPriorityFeePerGas").is_none());
        }

        fn taker_fee_preview(coin: &EthCoin) -> Result<TradeFee, MmError<TradePreimageError>> {
            let dex_fee = u256_to_big_decimal(1_000_000u64.into(), 6).unwrap();
            block_on(coin.get_fee_to_send_taker_fee(dex_fee, FeeApproxStage::WithoutApprox))
        }

        #[test]
        fn t5_the_taker_fee_preview_estimate_carries_the_tier_pair_or_the_legacy_price() {
            let market = FeeMarket::new(Rise::Never);
            let node = market.node();
            let (_ctx, coin) = token(&node, SwapGasFeePolicy::High);
            taker_fee_preview(&coin).expect("the preview succeeds");
            let tier = block_on(coin.get_eip1559_gas_fee(false)).unwrap().high;
            let estimates = market.estimates.lock().unwrap().clone();
            assert_eq!(estimates.len(), 1);
            assert_eq!(
                FeeMarket::field(&estimates[0], "maxFeePerGas"),
                Some(tier.max_fee_per_gas)
            );
            assert_eq!(
                FeeMarket::field(&estimates[0], "maxPriorityFeePerGas"),
                Some(tier.max_priority_fee_per_gas)
            );
            assert!(estimates[0].get("gasPrice").is_none());

            let market = FeeMarket::new(Rise::Never);
            let node = market.node();
            let (_ctx, coin) = token(&node, SwapGasFeePolicy::Legacy);
            taker_fee_preview(&coin).expect("the preview succeeds");
            let estimates = market.estimates.lock().unwrap().clone();
            assert!(FeeMarket::field(&estimates[0], "gasPrice").is_some());
            assert!(estimates[0].get("maxFeePerGas").is_none() && estimates[0].get("maxPriorityFeePerGas").is_none());
        }

        // ── T6: the field symptom, end to end ─────────────────────────────────────────────────────────────────

        #[test]
        fn t6_a_legacy_priced_step_is_accepted_on_the_d5_retry_and_signs_with_the_accepted_price() {
            let market = FeeMarket::new(Rise::Once);
            let node = market.node();
            let (_ctx, coin) = token(&node, SwapGasFeePolicy::Legacy);
            approve(&coin).expect("the retry is accepted");

            let estimates = market.estimates.lock().unwrap().clone();
            assert_eq!(estimates.len(), 2, "one rejected request and one retry");
            let (first, retry) = (
                FeeMarket::field(&estimates[0], "gasPrice").unwrap(),
                FeeMarket::field(&estimates[1], "gasPrice").unwrap(),
            );
            let risen = U256::from(BASE_FEE / 8 * 9);
            assert!(
                first < risen,
                "the first price is below the base fee one block later: {first}"
            );
            assert!(retry >= risen, "the retry is priced again, afresh: {retry}");
            // The approve is signed with the price that was accepted, not the rejected one.
            assert_eq!(signed_fees(&market).2, Some(retry));
        }

        #[test]
        fn t6_without_a_retry_the_legacy_priced_step_surfaces_the_typed_error_not_a_transport_error() {
            let market = FeeMarket::new(Rise::Always);
            let node = market.node();
            let (_ctx, coin) = token(&node, SwapGasFeePolicy::Legacy);

            let err = approve(&coin).expect_err("the node rejects twice");
            let TransactionErr::FeeCapBelowBaseFee {
                rejection,
                tx,
                broadcast,
            } = &err
            else {
                panic!("expected the typed fee-cap error, got {err:?}");
            };
            assert!(tx.is_none(), "nothing was signed");
            assert!(broadcast.is_none(), "nothing was broadcast, so no broadcast failed");
            assert!(rejection.max_fee_per_gas.is_some() && rejection.base_fee.is_some());
            assert!(rejection.max_fee_per_gas < rejection.base_fee);
            assert!(
                rejection.node.as_deref().is_some_and(|node| node.contains("127.0.0.1")),
                "{rejection:?}"
            );
            assert_eq!(market.estimates.lock().unwrap().len(), 2, "exactly one retry");
            assert!(market.sent.lock().unwrap().is_empty(), "nothing is broadcast");

            // The same two rejections reach a trade preimage and the taker-fee preview typed. The preview
            // returns it before it looks at any balance: the scripted node serves no balance read.
            match allowance_is_short(&coin) {
                Err(e) if matches!(e.get_inner(), TradePreimageError::FeeCapBelowBaseFee(_)) => {},
                other => panic!("expected the typed error from the trade preimage, got {other:?}"),
            }
            match taker_fee_preview(&coin) {
                Err(e) if matches!(e.get_inner(), TradePreimageError::FeeCapBelowBaseFee(_)) => {},
                other => panic!("expected the typed error from the taker-fee preview, got {other:?}"),
            }
        }

        #[test]
        fn t6_the_eip1559_tier_is_accepted_first_time_because_its_headroom_covers_one_block() {
            let market = FeeMarket::new(Rise::Once);
            let node = market.node();
            let (_ctx, coin) = token(&node, SwapGasFeePolicy::Medium);
            approve(&coin).expect("the approve succeeds");
            assert_eq!(market.estimates.lock().unwrap().len(), 1, "no retry was needed");
            let (max_fee, _, _) = signed_fees(&market);
            assert!(max_fee.unwrap() >= U256::from(BASE_FEE / 8 * 9));
        }

        #[test]
        fn t6_a_reading_cached_in_the_request_scope_is_not_used_for_the_estimate() {
            let market = FeeMarket::new(Rise::Never);
            let node = market.node();
            let (ctx, coin) = token(&node, SwapGasFeePolicy::Legacy);

            let (cached, estimated_price) = block_on(with_request_fee_scope(&ctx, async {
                // An order-posting request reads the gas price: the reading is kept in the request and the cache.
                let cached = coin.get_gas_price().compat().await.unwrap();
                // Several blocks later the chain is far above that reading.
                market.seen.store(2 * BASE_FEE, AtomicOrdering::SeqCst);
                // The approve estimate of the same request is priced afresh.
                coin.approve_gas_estimate(coin.get_token_address().unwrap(), Bytes::default())
                    .compat()
                    .await
                    .unwrap();
                let estimates = market.estimates.lock().unwrap().clone();
                assert_eq!(estimates.len(), 1, "accepted first time");
                (cached, FeeMarket::field(&estimates[0], "gasPrice").unwrap())
            }));
            assert!(estimated_price >= U256::from(2 * BASE_FEE), "{estimated_price}");
            assert!(cached < estimated_price, "the stale reading {cached} was not sent");
        }

        #[test]
        fn t6_a_fee_cap_rejection_discards_the_cached_gas_price_of_the_chain() {
            let market = FeeMarket::new(Rise::Once);
            let node = market.node();
            let (ctx, coin) = token(&node, SwapGasFeePolicy::Legacy);

            // Request 1 reads and caches the gas price, then its approve estimate is rejected once (D5(a)).
            block_on(with_request_fee_scope(&ctx, async {
                coin.get_gas_price().compat().await.unwrap();
                coin.approve_gas_estimate(coin.get_token_address().unwrap(), Bytes::default())
                    .compat()
                    .await
                    .unwrap();
            }));
            let queries = market.gas_price_queries.load(AtomicOrdering::SeqCst);
            // Request 2 would reuse the cached reading (15 s default) if the rejection had not discarded it.
            block_on(with_request_fee_scope(&ctx, async {
                coin.get_gas_price().compat().await.unwrap();
            }));
            assert_eq!(
                market.gas_price_queries.load(AtomicOrdering::SeqCst),
                queries + 1,
                "the next order-posting request read the gas price afresh"
            );
        }

        // ── the broadcast sites ───────────────────────────────────────────────────────────────────────────────

        #[test]
        fn a_rejected_swap_broadcast_surfaces_the_typed_error_with_the_signed_transaction_and_is_not_retried() {
            for policy in [SwapGasFeePolicy::Legacy, SwapGasFeePolicy::Medium] {
                let market = FeeMarket::rejecting_broadcast();
                let node = market.node();
                let (_ctx, coin) = token(&node, policy);
                let err = block_on(coin.send_to_address(spender(), U256::one()).compat())
                    .expect_err("the node rejects the broadcast");
                let TransactionErr::FeeCapBelowBaseFee {
                    rejection,
                    tx,
                    broadcast,
                } = &err
                else {
                    panic!("{policy:?}: expected the typed fee-cap error, got {err:?}");
                };
                assert!(tx.is_some(), "{policy:?}: the signed transaction is kept for recovery");
                // The one asked node answered with an error of its own, so the send was refused by every asked node.
                assert_eq!(
                    *broadcast,
                    Some(crate::FailedBroadcastKind::EveryNodeRefused),
                    "{policy:?}"
                );
                assert_eq!(err.failed_broadcast_kind(), *broadcast, "{policy:?}");
                assert!(
                    rejection.max_fee_per_gas.is_some() && rejection.base_fee.is_some(),
                    "{policy:?}"
                );
                assert!(err.get_tx().is_some());
                assert!(
                    err.get_plain_text_format().contains("below the block base fee"),
                    "{policy:?}"
                );
            }
        }

        #[test]
        fn the_raw_transaction_send_reports_the_rejection_with_both_amounts() {
            use crate::eth::eth_market_ops::*;
            let market = FeeMarket::rejecting_broadcast();
            let node = market.node();
            let (_ctx, coin) = token(&node, SwapGasFeePolicy::Legacy);
            // Any signed transaction will do for the scripted node.
            let unsigned = UnSignedEthTx {
                nonce: 0.into(),
                gas_price: 1_000_000_000u64.into(),
                gas: 21_000.into(),
                action: Action::Call(spender()),
                value: 1.into(),
                data: vec![],
            };
            let secret = Secret::from_str(TEST_KEY).unwrap();
            let raw = rlp::encode(&unsigned.sign(&secret, Some(137))).to_vec();
            let err = coin.send_raw_tx_bytes(&raw).wait().expect_err("the node rejects it");
            assert!(err.contains("(1000000000 wei)"), "{err}");
            assert!(err.contains("(1000000001 wei)"), "{err}");
            assert!(err.contains("below the block base fee"), "{err}");
        }
    }

    /// CRD ch.39 §39.11.5A (T39.11.5A.2 -- T39.11.5A.5): what the already-sent query of an EVM coin answers for
    /// each read of R39.11.5A.2. A contradictory read is an undetermined answer that names the condition
    /// (D39.11.5A.1 (a)), never "not sent".
    mod already_sent_query {
        use super::*;

        const TIP: u64 = 150;
        const FROM_BLOCK: u64 = 100;
        const TIME_LOCK: u32 = 1_000;
        const SECRET_HASH: [u8; 20] = [7u8; 20];
        const UNDETERMINED: &str = "Undetermined whether the payment was sent";

        /// What the scripted node answers.
        #[derive(Clone)]
        struct Script {
            /// The state `payments(id)` reports (0 is `Uninitialized`).
            state: u8,
            tip: u64,
            /// Whether `eth_getLogs` reports the `PaymentSent` event of the payment.
            event: bool,
            /// Whether the reported event lacks its transaction hash.
            event_without_hash: bool,
            /// Whether `eth_getTransactionByHash` knows the transaction the event names (otherwise it answers null).
            transaction: bool,
            /// A method that answers with an error response.
            failing: Option<&'static str>,
        }

        impl Script {
            fn state(state: u8) -> Script {
                Script {
                    state,
                    tip: TIP,
                    event: false,
                    event_without_hash: false,
                    transaction: false,
                    failing: None,
                }
            }
        }

        struct Outcome {
            answer: Result<Option<TransactionEnum>, String>,
            /// The methods the node was asked, in order.
            methods: Vec<String>,
            /// The inclusive block ranges of the `eth_getLogs` requests, in order.
            windows: Vec<(u64, u64)>,
            payment: SignedEthTx,
        }

        fn hex_u64(v: &Json) -> u64 { u64::from_str_radix(v.as_str().unwrap().trim_start_matches("0x"), 16).unwrap() }

        /// Asserts that `err` is the error of an answer that cannot decide: it carries the undetermined mark the
        /// swap machine recognizes and `reason`, and not the node's answer ("boom").
        fn assert_cannot_decide(err: &str, reason: &str) {
            assert!(
                crate::swap_evidence::is_undetermined(err),
                "the error does not carry the undetermined mark"
            );
            assert!(err.contains(UNDETERMINED), "the error does not name the question");
            assert!(err.contains(reason), "the error does not name its reason");
            assert!(!err.contains("boom"), "the error carries the node's answer");
        }

        /// Runs the query from `FROM_BLOCK` against a node that follows `script`.
        fn query(script: Script) -> Outcome {
            // Any legacy transaction serves as the one the event names: the query returns it as it is.
            let payment = fee_tx(false);
            let payment_json = rpc_tx(&payment, FROM_BLOCK + 1);
            let payment_hash = format!("{:#x}", payment.tx_hash());
            let sent_topic = format!("{:#x}", SWAP_CONTRACT.event("PaymentSent").unwrap().signature());
            // The payment id depends on the coin, which is built after the node it talks to.
            let id_cell: Arc<Mutex<Vec<u8>>> = Arc::default();
            let methods: Arc<Mutex<Vec<String>>> = Arc::default();
            let windows: Arc<Mutex<Vec<(u64, u64)>>> = Arc::default();
            let (id_h, methods_h, windows_h, script_h) = (id_cell.clone(), methods.clone(), windows.clone(), script);
            let node = spawn(move |method, params| {
                methods_h.lock().unwrap().push(method.to_owned());
                if script_h.failing == Some(method) {
                    return json!({"__rpc_error": {"code": -32000, "message": "boom"}});
                }
                match method {
                    // `payments(id)`: payment hash, lock time, state.
                    "eth_call" => json!(format!(
                        "0x{}{}{:064x}",
                        "00".repeat(32),
                        "00".repeat(32),
                        script_h.state
                    )),
                    "eth_blockNumber" => json!(format!("{:#x}", script_h.tip)),
                    "eth_getLogs" => {
                        let (from, to) = (hex_u64(&params[0]["fromBlock"]), hex_u64(&params[0]["toBlock"]));
                        windows_h.lock().unwrap().push((from, to));
                        if !script_h.event {
                            return json!([]);
                        }
                        let event_hash = if script_h.event_without_hash {
                            Json::Null
                        } else {
                            json!(payment_hash)
                        };
                        json!([{
                            "address": params[0]["address"],
                            "topics": [sent_topic],
                            "data": format!("0x{}", hex::encode(&*id_h.lock().unwrap())),
                            "blockHash": format!("0x{}", "22".repeat(32)),
                            "blockNumber": format!("{:#x}", from),
                            "transactionHash": event_hash,
                            "transactionIndex": "0x0",
                            "logIndex": "0x0",
                            "removed": false,
                        }])
                    },
                    "eth_getTransactionByHash" if script_h.transaction => payment_json.clone(),
                    "eth_getTransactionByHash" => Json::Null,
                    other => panic!("the scripted node does not serve `{}`", other),
                }
            });
            let (_ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec![node.url.clone()], None);
            *id_cell.lock().unwrap() = coin.etomic_swap_id(TIME_LOCK, &SECRET_HASH);
            let answer = block_on(
                coin.check_if_my_payment_sent(
                    TIME_LOCK,
                    &[],
                    &[],
                    &SECRET_HASH,
                    FROM_BLOCK,
                    &coin.swap_contract_address(),
                )
                .compat(),
            );
            let (methods, windows) = (methods.lock().unwrap().clone(), windows.lock().unwrap().clone());
            Outcome {
                answer,
                methods,
                windows,
                payment,
            }
        }

        /// The harness itself: with the state, the event and the transaction all served, the answer is "sent".
        #[test]
        fn r39_11_5a_2_evm_state_event_and_transaction_answer_sent() {
            let outcome = query(Script {
                event: true,
                transaction: true,
                ..Script::state(1)
            });
            assert_eq!(outcome.answer.unwrap(), Some(outcome.payment.into()));
            assert_eq!(outcome.methods, [
                "eth_call",
                "eth_blockNumber",
                "eth_getLogs",
                "eth_getTransactionByHash"
            ]);
        }

        /// T39.11.5A.2: an `Uninitialized` state answers "not sent" at once; a failing state read is an error. The
        /// error carries the undetermined mark and not the node's answer (CRD ch.51, status note of 2026-11-28 after
        /// R29).
        #[test]
        fn t39_11_5a_2_evm_uninitialized_state_is_not_sent_without_a_block_number_or_log_request() {
            let outcome = query(Script::state(0));
            assert_eq!(outcome.answer.unwrap(), None);
            assert_eq!(outcome.methods, ["eth_call"]);

            let outcome = query(Script {
                failing: Some("eth_call"),
                ..Script::state(0)
            });
            let err = outcome.answer.unwrap_err();
            assert_cannot_decide(&err, "the read of the payment state failed");
            assert!(outcome.windows.is_empty());
        }

        /// T39.11.5A.3: with the state present, a failing block-number read, a failing log request and a failing
        /// transaction read each give an error. The error carries the undetermined mark and the kind of the read,
        /// and not the node's answer (CRD ch.51, status note of 2026-11-28 after R29).
        #[test]
        fn t39_11_5a_3_evm_failed_reads_are_errors() {
            let reads = [
                ("eth_blockNumber", "the read of the block number failed"),
                ("eth_getLogs", "a payment-events request failed (blocks 100 to 150)"),
                ("eth_getTransactionByHash", "the read of the payment transaction failed"),
            ];
            for (failing, reason) in reads {
                let outcome = query(Script {
                    event: true,
                    transaction: true,
                    failing: Some(failing),
                    ..Script::state(1)
                });
                let err = outcome.answer.expect_err(failing);
                assert_cannot_decide(&err, reason);
            }
        }

        /// CRD ch.51, status note of 2026-11-28 after R29: a payment event without a transaction hash is an answer
        /// that cannot decide, never "not sent".
        #[test]
        fn evm_payment_event_without_a_transaction_hash_cannot_decide() {
            let outcome = query(Script {
                event: true,
                event_without_hash: true,
                transaction: true,
                ..Script::state(1)
            });
            let err = outcome.answer.unwrap_err();
            assert_cannot_decide(
                &err,
                "the node returned a payment event without a transaction hash (blocks 100 to 150)",
            );
            assert!(
                !outcome.methods.iter().any(|m| m == "eth_getTransactionByHash"),
                "a transaction was read although the event names none"
            );
        }

        /// T39.11.5A.4: with the node's block number below the start block, the search asks for the start block
        /// alone. The state is present and that block holds no event, so the answer is undetermined.
        #[test]
        fn t39_11_5a_4_evm_tip_below_the_start_block_asks_for_the_start_block_only() {
            let outcome = query(Script {
                tip: FROM_BLOCK - 50,
                ..Script::state(1)
            });
            assert_eq!(outcome.windows, [(FROM_BLOCK, FROM_BLOCK)]);
            let err = outcome.answer.unwrap_err();
            assert!(err.contains(UNDETERMINED), "{err}");
            assert!(err.contains("in blocks 100 to 100"), "{err}");
            assert!(
                crate::swap_evidence::is_undetermined(&err),
                "the error does not carry the undetermined mark"
            );
        }

        /// T39.11.5A.5 (R39.11.5A.4): every state but `Uninitialized` without an event in the searched range is
        /// undetermined, and the error names the condition and the range.
        #[test]
        fn t39_11_5a_5_evm_state_without_event_is_undetermined() {
            // Sent, spent by the receiver, refunded to the sender.
            for state in [1, 2, 3] {
                let outcome = query(Script::state(state));
                let err = outcome.answer.unwrap_err();
                assert!(err.contains(UNDETERMINED), "{err}");
                assert!(
                    err.contains(
                        "the swap contract reports a payment for this swap, but no payment event was found in blocks \
                         100 to 150"
                    ),
                    "{err}"
                );
                assert!(
                    crate::swap_evidence::is_undetermined(&err),
                    "the error does not carry the undetermined mark"
                );
                assert_eq!(outcome.windows, [(FROM_BLOCK, TIP)]);
                assert!(!outcome.methods.iter().any(|m| m == "eth_getTransactionByHash"));
            }
        }

        /// T39.11.5A.5 (R39.11.5A.6): an event whose transaction the node does not return is undetermined, and the
        /// error names the condition and the transaction.
        #[test]
        fn t39_11_5a_5_evm_event_without_transaction_is_undetermined() {
            let outcome = query(Script {
                event: true,
                ..Script::state(1)
            });
            let err = outcome.answer.unwrap_err();
            assert!(err.contains(UNDETERMINED), "{err}");
            assert!(
                err.contains(&format!(
                    "a payment event was found, but the node does not return its transaction {:#x} (block range 100 \
                     to 150)",
                    outcome.payment.tx_hash()
                )),
                "{err}"
            );
            assert!(
                crate::swap_evidence::is_undetermined(&err),
                "the error does not carry the undetermined mark"
            );
        }
    }

    /// CRD ch.35 R35.1.12, status note of 2026-12-12: the look after an accepted send. Its nodes are stub senders,
    /// not scripted sockets; the module is a child of this one so that the test workflow's cell for this path runs
    /// it.
    mod look_after_send;

    /// CRD ch.51 §51.6J, status note of 2026-12-14 (T69): EVM coins and ERC20 tokens in the recovery record of a
    /// legacy swap. Its nodes are stub senders as well. The test watcher of the hand-over exists in a native build
    /// only.
    #[cfg(not(target_arch = "wasm32"))]
    mod recovery_record;
}

/// ch.57 T10 (R57.7A.1, R57.7A.3): an EVM coin's minimum trading volume is exactly one smallest unit,
/// 10^-decimals, and its minimum transaction amount is exactly zero.
#[test]
fn t10_evm_min_trading_vol_is_one_smallest_unit() {
    let erc20 = || EthCoinType::Erc20 {
        platform: "ETH".to_string(),
        token_addr: Address::from_slice(&hex::decode("2b294F029Fde858b2c62184e8390591755521d8E").unwrap()),
    };
    // 24 > 19: `10u64.pow(24)` would overflow, so this pins the absence of a machine-integer power.
    for decimals in [18u8, 8, 6, 24] {
        for coin_type in [EthCoinType::Eth, erc20()] {
            let (_ctx, coin) = eth_coin_for_test_with_netid_and_decimals(
                coin_type,
                vec!["http://dummy.dummy".into()],
                None,
                mm2_net_config::SUPPORTED_NETIDS[0],
                decimals,
            );
            let expected = MmNumber::from(mm2_number::BigRational::new(1.into(), num_bigint_pow10(decimals)));
            assert_eq!(coin.min_trading_vol(), expected, "decimals {decimals}");
            assert_eq!(coin.min_tx_amount(), BigDecimal::from(0), "decimals {decimals}");
        }
    }

    let (_ctx, coin8) = eth_coin_for_test_with_netid_and_decimals(
        erc20(),
        vec!["http://dummy.dummy".into()],
        None,
        mm2_net_config::SUPPORTED_NETIDS[0],
        8,
    );
    // The baseline integer-division formula yields 10^-2 for eight decimals; it must not come back.
    assert_ne!(coin8.min_trading_vol(), MmNumber::from((1, 100)));
    assert_eq!(coin8.min_trading_vol(), MmNumber::from((1, 100_000_000)));
}

fn num_bigint_pow10(decimals: u8) -> mm2_number::BigInt {
    let mut v = mm2_number::BigInt::from(1);
    for _ in 0..decimals {
        v *= 10;
    }
    v
}

/// CRD ch.57 R57.2.1 (the node queries of one gas-price resolution are concurrent) and R57.2.6 item 1 (one
/// resolution per coin and order-posting request), against a scripted node whose queries take time.
mod gas_price_resolution {
    use super::scripted_evm_node::spawn;
    use super::*;
    use crate::request_fee_scope::with_request_fee_scope;
    use serde_json::{json, Value as Json};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    const NODE_LATENCY: Duration = Duration::from_millis(400);
    const GAS_PRICE_WEI: u64 = 1_000_000_000;
    const BASE_FEE_WEI: u64 = 10_000_000_000;

    #[derive(Default)]
    struct Calls {
        gas_price: AtomicUsize,
        fee_history: AtomicUsize,
    }

    /// A node answering both gas-price sources after [`NODE_LATENCY`]. A source in `broken` answers a value
    /// that is not a result of that method.
    fn node(calls: Arc<Calls>, broken: &'static [&'static str]) -> super::scripted_evm_node::ScriptedNode {
        spawn(move |method, _params| {
            std::thread::sleep(NODE_LATENCY);
            match method {
                "eth_gasPrice" => {
                    calls.gas_price.fetch_add(1, Ordering::SeqCst);
                    if broken.contains(&method) {
                        return json!("not a price");
                    }
                    json!(format!("{:#x}", GAS_PRICE_WEI))
                },
                "eth_feeHistory" => {
                    calls.fee_history.fetch_add(1, Ordering::SeqCst);
                    if broken.contains(&method) {
                        return json!("not a fee history");
                    }
                    json!({
                        "oldestBlock": "0x1",
                        "baseFeePerGas": [format!("{:#x}", BASE_FEE_WEI), format!("{:#x}", BASE_FEE_WEI)],
                        "gasUsedRatio": [0.5],
                    })
                },
                other => panic!("the scripted node does not serve `{}`", other),
            }
        })
    }

    fn coin_on(node: &super::scripted_evm_node::ScriptedNode) -> EthCoin {
        eth_coin_for_test(EthCoinType::Eth, vec![node.url.clone()], None).1
    }

    fn fee_history_price() -> U256 { increase_by_percent(U256::from(BASE_FEE_WEI), BASE_BLOCK_FEE_DIFF_PCT) }

    /// R57.2.1: two queries of N ms each resolve in about N ms, not 2N, and the maximum wins.
    #[test]
    fn the_node_queries_are_concurrent_and_the_maximum_wins() {
        let calls = Arc::new(Calls::default());
        let node = node(calls.clone(), &[]);
        let coin = coin_on(&node);

        let started = Instant::now();
        let price = block_on(coin.get_gas_price().compat()).unwrap();
        let elapsed = started.elapsed();

        assert_eq!(price, fee_history_price());
        assert!(price > U256::from(GAS_PRICE_WEI));
        assert!(
            elapsed < NODE_LATENCY * 2 - Duration::from_millis(100),
            "the two queries ran one after another: {elapsed:?}"
        );
        assert_eq!(calls.gas_price.load(Ordering::SeqCst), 1);
        assert_eq!(calls.fee_history.load(Ordering::SeqCst), 1);
    }

    /// R57.2.1: a source that errors is dropped; with none left the resolution fails.
    #[test]
    fn a_failing_source_is_dropped_and_no_source_is_an_error() {
        let calls = Arc::new(Calls::default());
        let node_without_history = node(calls.clone(), &["eth_feeHistory"]);
        let price = block_on(coin_on(&node_without_history).get_gas_price().compat()).unwrap();
        assert_eq!(price, U256::from(GAS_PRICE_WEI));

        let node_without_price = node(calls.clone(), &["eth_gasPrice"]);
        let price = block_on(coin_on(&node_without_price).get_gas_price().compat()).unwrap();
        assert_eq!(price, fee_history_price());

        let dead_node = node(calls, &["eth_gasPrice", "eth_feeHistory"]);
        let err = block_on(coin_on(&dead_node).get_gas_price().compat()).unwrap_err();
        assert!(matches!(err.into_inner(), Web3RpcError::Internal(m) if m == "All requests failed"));
    }

    /// R57.2.7: the platform coin and a token of it share one gas-price reading, within a request and across
    /// requests of the node; outside a request each resolves afresh.
    #[test]
    fn a_platform_and_its_token_share_one_gas_price_reading() {
        let calls = Arc::new(Calls::default());
        let node = node(calls.clone(), &[]);
        let platform = coin_on(&node);
        let token = eth_coin_for_test(
            EthCoinType::Erc20 {
                platform: "ETH".to_owned(),
                token_addr: Address::from_slice(&[7; 20]),
            },
            vec![node.url.clone()],
            None,
        )
        .1;
        assert_eq!((platform.ticker.as_str(), token.ticker.as_str()), ("ETH", "JST"));
        // The node whose cache is used: its coins file lists the token under its platform.
        let ctx = mm2_core::mm_ctx::MmCtxBuilder::new()
            .with_conf(json!({"coins": [
                {"coin": "ETH", "protocol": {"type": "ETH"}},
                {"coin": "JST", "protocol": {"type": "ERC20", "protocol_data": {"platform": "ETH"}}},
            ]}))
            .into_mm_arc();

        // Within one request the token asks first, then the platform.
        let (from_token, from_platform) = block_on(with_request_fee_scope(&ctx, async {
            let token_price = token.get_gas_price().compat().await.unwrap();
            let platform_price = platform.get_gas_price().compat().await.unwrap();
            (token_price, platform_price)
        }));
        assert_eq!((from_token, from_platform), (fee_history_price(), fee_history_price()));
        assert_eq!(calls.gas_price.load(Ordering::SeqCst), 1);
        assert_eq!(calls.fee_history.load(Ordering::SeqCst), 1);

        // A later request, platform first this time: the same reading.
        block_on(with_request_fee_scope(&ctx, async {
            platform.get_gas_price().compat().await.unwrap();
            token.get_gas_price().compat().await.unwrap();
        }));
        assert_eq!(calls.gas_price.load(Ordering::SeqCst), 1);

        // Outside a request (swap execution) every coin resolves afresh.
        block_on(async {
            token.get_gas_price().compat().await.unwrap();
            platform.get_gas_price().compat().await.unwrap();
        });
        assert_eq!(calls.gas_price.load(Ordering::SeqCst), 3);
        assert_eq!(calls.fee_history.load(Ordering::SeqCst), 3);
    }

    /// R57.2.6 item 1: inside one order-posting request the sender fee, the receiver fee and the maximum volume
    /// resolve the gas price once; outside a request (swap execution) every consumer resolves it afresh.
    #[test]
    fn the_gas_price_is_resolved_once_per_order_posting_request() {
        let calls = Arc::new(Calls::default());
        let node = node(calls.clone(), &[]);
        let coin = coin_on(&node);

        let prices = block_on(with_request_fee_scope(
            &mm2_core::mm_ctx::MmCtxBuilder::default().into_mm_arc(),
            async {
                let sender = coin.get_gas_price().compat().await.unwrap();
                let receiver = coin.get_gas_price().compat().await.unwrap();
                let max_volume = coin.get_gas_price().compat().await.unwrap();
                (sender, receiver, max_volume)
            },
        ));
        assert_eq!(prices, (fee_history_price(), fee_history_price(), fee_history_price()));
        assert_eq!(calls.gas_price.load(Ordering::SeqCst), 1);
        assert_eq!(calls.fee_history.load(Ordering::SeqCst), 1);

        // The same three consumers outside a request, as in swap execution, read three times.
        block_on(async {
            for _ in 0..3 {
                coin.get_gas_price().compat().await.unwrap();
            }
        });
        assert_eq!(calls.gas_price.load(Ordering::SeqCst), 4);
        assert_eq!(calls.fee_history.load(Ordering::SeqCst), 4);
    }
}

/// CRD ch.05 R36, T15: an EVM coin announces the node's persistent key and pays from its signer.
mod swap_key_agreement_tests {
    use super::*;
    use crate::eth::eth_impl::compressed_secp256k1_public;
    use crate::{SwapKeyDisagreement, SwapOps};
    use crypto::privkey::key_pair_from_secret;

    /// The signer's key of `eth_coin_for_test`, in the form the swap wire carries.
    fn signer_pubkey() -> keys::Public {
        let secret = hex::decode("809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f").unwrap();
        *key_pair_from_secret(&secret).unwrap().public()
    }

    #[test]
    fn the_compressed_form_of_a_signer_key_is_the_sec1_form() {
        // Keys of both parities of `Y`.
        let mut parities = std::collections::HashSet::new();
        for seed in 1u8..=8 {
            let secret = [seed; 32];
            let eth_public = *KeyPair::from_secret_slice(&secret).unwrap().public();
            let expected = *key_pair_from_secret(&secret).unwrap().public();
            let expected: &[u8] = &expected;
            let compressed = compressed_secp256k1_public(&eth_public);
            assert_eq!(&compressed[..], expected);
            parities.insert(compressed[0]);
        }
        assert_eq!(parities.len(), 2, "both parities of Y were exercised");
    }

    /// T15 after §5.12C (R41 item 3, T24): under a global-HD login the node's persistent key is the passphrase
    /// hash, which is not the signer. The coin announces its signer's key, so it agrees, token and platform
    /// coin alike.
    #[test]
    fn an_evm_coin_whose_signer_is_not_the_node_key_agrees() {
        let (_ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None);
        let node_pubkey = *key_pair_from_secret(&[7u8; 32]).unwrap().public();
        assert_eq!(coin.swap_key_disagreement(&node_pubkey), None);
        let (_ctx, token) = eth_coin_for_test(
            EthCoinType::Erc20 {
                platform: "ETH".into(),
                token_addr: Address::default(),
            },
            vec!["http://dummy.dummy".into()],
            None,
        );
        assert_eq!(token.swap_key_disagreement(&node_pubkey), None);
    }

    /// T19 (R41 item 3): an EVM coin with a software signer announces the compressed public key of its signer
    /// as its V1 HTLC public key, and offers the signer's pair to be saved with the swap. The pair is the
    /// signer's own key, so R36 holds for the coin whatever the node's persistent key is.
    #[test]
    fn t19_an_evm_coin_announces_the_compressed_signer_key() {
        for coin_type in [EthCoinType::Eth, EthCoinType::Erc20 {
            platform: "ETH".into(),
            token_addr: Address::default(),
        }] {
            let (_ctx, coin) = eth_coin_for_test(coin_type, vec!["http://dummy.dummy".into()], None);
            let own = coin.own_signing_key_pair().expect("a software signer has a key pair");
            assert_eq!(own.public(), &signer_pubkey());
            assert!(coin.get_htlc_key_pair().is_none());
            let on_wire = coin.derive_htlc_pubkey(own.public()).unwrap();
            assert_eq!(&on_wire[..], &compressed_secp256k1_public(&coin.signer.public())[..]);
            assert_eq!(on_wire.len(), 33);
            let other_node_key = *key_pair_from_secret(&[7u8; 32]).unwrap().public();
            assert_eq!(coin.swap_key_disagreement(&other_node_key), None);
        }
    }

    /// T22 (R41 item 3, R43), EVM coin: under an iguana login the signer's compressed key is the node's
    /// persistent key (one secret derives both). The swap start therefore finds that the coin's own pair is the
    /// persistent key and announces and saves nothing, as before.
    #[test]
    fn t22_an_evm_coins_own_key_is_the_persistent_key_under_an_iguana_login() {
        let (_ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None);
        // An iguana login derives the persistent key and the signer from one secret.
        let persistent = signer_pubkey();
        let own = coin.own_signing_key_pair().expect("a software signer has a key pair");
        assert_eq!(*own.public(), persistent);
        assert_eq!(*own.public(), signer_pubkey());
        assert_eq!(&compressed_secp256k1_public(&coin.signer.public())[..], &persistent[..]);
        assert_eq!(coin.swap_key_disagreement(&persistent), None);
    }

    /// A signer that is the node's persistent key agrees, as under an iguana login.
    #[test]
    fn an_evm_coin_whose_signer_is_the_node_key_agrees() {
        let (_ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None);
        assert_eq!(coin.swap_key_disagreement(&signer_pubkey()), None);
    }

    /// T18: a coin under the Trezor policy is out of the rule's scope, and it has no key pair to offer: it
    /// keeps announcing the node's persistent key.
    #[cfg(all(not(target_arch = "wasm32"), not(target_os = "ios")))]
    #[test]
    fn an_evm_coin_under_the_trezor_policy_is_exempt() {
        let (_ctx, coin) = trezor_eth_coin_for_test(EthCoinType::Eth);
        let node_pubkey = *key_pair_from_secret(&[7u8; 32]).unwrap().public();
        assert_eq!(coin.swap_key_disagreement(&node_pubkey), None);
        assert!(coin.own_signing_key_pair().is_none());
    }
}

#[test]
fn tron_refusal_text_is_plain() {
    let text = tron_swaps_unsupported("approve");
    assert_eq!(text, "The EVM operation (approve) is not available for TRON coins");
    assert!(!text.contains("P10"));
    assert!(!text.contains("pending"));
}

/// Claim care by chain time, step A2: version two with EVM keeps the default read of the maker payment's spend. It
/// answers undetermined at once, without a node call, so the taker's claim care never takes it for "not spent", and
/// no spend is told to be the maker's refund.
#[test]
fn the_default_read_of_the_maker_payment_spend_is_undetermined_on_evm() {
    let (_ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None);
    let unsigned = UnSignedEthTx {
        nonce: U256::from(3u64),
        gas_price: U256::from(1_000_000_000u64),
        gas: U256::from(150_000u64),
        action: Action::Call(coin.swap_contract_address),
        value: U256::zero(),
        data: vec![],
    };
    let key =
        mm2_eth::keys::Secret::from_str("4646464646464646464646464646464646464646464646464646464646464646").unwrap();
    let payment = unsigned.sign(&key, Some(1));
    let read = block_on(crate::MakerCoinSwapOpsV2::find_maker_payment_spend_tx(
        &coin,
        &payment,
        0,
        u64::MAX,
    ));
    match read {
        Err(e) => match e.get_inner() {
            crate::FindPaymentSpendError::Internal(text) => {
                assert!(crate::swap_evidence::is_undetermined(text), "{text}");
                assert!(text.contains(crate::MAKER_PAYMENT_SPEND_NOT_READ));
            },
            other => panic!("the default answers undetermined, not {other:?}"),
        },
        Ok(_) => panic!("the default finds no spend"),
    }
    assert!(!crate::MakerCoinSwapOpsV2::is_maker_payment_refund_v2(&coin, &payment));
}

/// The address a version-two taker pays the maker at, for an EVM taker coin, is that of the maker's taker-coin public
/// key. The value the maker sends, its address as `Display` writes it, is shortened and does not parse, so it is not
/// used: it is never refused, whatever it holds.
#[test]
fn v2_maker_payout_address_of_an_evm_taker_is_the_address_of_the_makers_key() {
    use crate::{CommonSwapOpsV2, ParseCoinAssocTypes, TakerCoinSwapOpsV2};

    let (_ctx, coin) = eth_coin_for_test(EthCoinType::Eth, vec!["http://dummy.dummy".into()], None);
    let makers_pub = coin.derive_htlc_pubkey_v2(&[]);
    let makers_own = block_on(coin.my_addr());
    let sent = format!("{}", makers_own);
    assert!(
        coin.parse_address(&sent).is_err(),
        "the shown EVM address parses, so the case does not show the shortened form"
    );
    let mapped = coin.maker_payout_address_v2(&sent, &makers_pub);
    assert!(
        mapped == Ok(makers_own),
        "the maker's sent value does not give the address of its key"
    );
    assert!(
        mapped == Ok(public_to_address(&makers_pub)),
        "the address is not that of the maker's key"
    );

    let other_pub = Public::from_slice(&[7u8; 64]);
    for value in ["", "garbage", sent.as_str()] {
        assert!(
            coin.maker_payout_address_v2(value, &other_pub) == Ok(public_to_address(&other_pub)),
            "an EVM taker coin refuses or reads the sent value"
        );
    }
}
