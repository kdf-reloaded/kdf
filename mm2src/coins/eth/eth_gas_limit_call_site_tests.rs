//! The per-coin gas-limit overrides of CRD ch. 57 §57.5 and §57.6 at the places that consume them (T5, T6, T9),
//! and the gas-estimate multiplier of R57.5.3b (T13).
//!
//! Every coin here is built the way activation builds it: the gas-limit blocks come from coins-file JSON
//! through [`coin_gas_limits`], and the call sites run against mocks that capture the figure they were
//! given. Mocks are thread-local, so the tests do not disturb one another.

use super::*;
use common::block_on;
use mm2_core::mm_ctx::MmCtxBuilder;
use mm2_eth::keys::Secret;
use mocktopus::mocking::*;
use serde_json::json;
use std::cell::RefCell;

const TOKEN_ADDR: &str = "2b294F029Fde858b2c62184e8390591755521d8E";

thread_local! {
    /// The gas figures `sign_and_send_transaction` was called with, in call order.
    static SENT_GAS: RefCell<Vec<U256>> = const { RefCell::new(Vec::new()) };
}

fn token_address() -> Address { Address::from_str(TOKEN_ADDR).unwrap() }

/// A coin of `coin_type` over a coins file holding an `ETH` platform entry and a `JST` token entry, each merged
/// with the given extra members (`gas_limit`, `gas_limit_v2`, ...). The limits are resolved by the activation
/// helper from the entry of the coin itself, the platform entry being its fallback.
fn coin_over_entries(coin_type: EthCoinType, eth_extra: Json, jst_extra: Json) -> Result<(MmArc, EthCoin), String> {
    coin_over_entries_and_conf(coin_type, eth_extra, jst_extra, json!({}))
}

/// [`coin_over_entries`] over a node configuration that also holds the members of `mm2_extra`.
fn coin_over_entries_and_conf(
    coin_type: EthCoinType,
    eth_extra: Json,
    jst_extra: Json,
    mm2_extra: Json,
) -> Result<(MmArc, EthCoin), String> {
    let mut eth = json!({"coin": "ETH", "protocol": {"type": "ETH"}, "mm2": 1});
    let mut jst = json!({"coin": "JST", "mm2": 1, "decimals": 18, "protocol": {"type": "ERC20",
        "protocol_data": {"platform": "ETH", "contract_address": format!("0x{TOKEN_ADDR}")}}});
    for (entry, extra) in [(&mut eth, eth_extra), (&mut jst, jst_extra)] {
        for (key, value) in extra.as_object().unwrap() {
            entry[key] = value.clone();
        }
    }
    let mut conf = json!({"netid": mm2_net_config::SUPPORTED_NETIDS[0], "coins": [eth, jst]});
    for (key, value) in mm2_extra.as_object().unwrap() {
        conf[key] = value.clone();
    }
    let ctx = MmCtxBuilder::new().with_conf(conf).into_mm_arc();

    let (ticker, protocol) = match &coin_type {
        EthCoinType::Eth => ("ETH", CoinProtocol::ETH { chain_id: None }),
        EthCoinType::Erc20 { platform, .. } => ("JST", CoinProtocol::ERC20 {
            platform: platform.clone(),
            contract_address: format!("0x{TOKEN_ADDR}"),
        }),
        _ => panic!("EVM coin types only"),
    };
    let entry = crate::coin_conf(&ctx, ticker);
    let (gas_limit, gas_limit_v2) = coin_gas_limits(&ctx, &entry, &protocol).map_err(|e| e.to_string())?;
    let estimate_gas_mult = coin_estimate_gas_mult(&ctx, &entry, &protocol).map_err(|e| e.to_string())?;
    let (taker_fee_quote_at_limit, _warning) = evm_taker_fee_quote_at_limit_from_conf(&ctx.conf);

    let key_pair = KeyPair::from_secret_slice(
        &hex::decode("809465b17d0a4ddb3e4c69e8f23c2cabad868f51f8bed5c765ad1d6516c3306f").unwrap(),
    )
    .unwrap();
    let web3 = crate::eth::alloy_compat::build_provider(
        crate::node_url::listed_nodes("TEST", vec!["http://dummy.dummy".to_owned()]),
        vec![],
    )
    .unwrap();
    let my_address = key_pair.address();
    let coin = EthCoin(Arc::new(EthCoinImpl {
        swap_evidence: crate::SwapEvidencePolicy::NotAdopted,
        coin_type,
        decimals: 18,
        gas_station_url: None,
        gas_station_decimals: ETH_GAS_STATION_DECIMALS,
        history_sync_state: Mutex::new(HistorySyncState::NotEnabled),
        gas_station_policy: GasStationPricePolicy::MeanAverageFast,
        my_address,
        sign_message_prefix: None,
        signer: EthSigner::Local(key_pair),
        swap_contract_address: Address::from_str("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap(),
        fallback_swap_contract: None,
        ticker: ticker.to_owned(),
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
        derivation_method: DerivationMethod::Iguana(my_address),
        swap_v2_contracts: Some(SwapV2Contracts {
            maker_swap_v2_contract: Address::from_str("5Bc1bBDD6A0a722fC9bffC49c921B685ECB84b95").unwrap(),
            taker_swap_v2_contract: Address::from_str("6Bc1bBDD6A0a722fC9bffC49c921B685ECB84b96").unwrap(),
        }),
        gas_limit,
        gas_limit_v2,
        estimate_gas_mult,
        taker_fee_quote_at_limit,
    }));
    Ok((ctx, coin))
}

fn eth_coin_with_ctx(eth_extra: Json) -> (MmArc, EthCoin) {
    coin_over_entries(EthCoinType::Eth, eth_extra, json!({})).unwrap()
}

pub(super) fn eth_coin(eth_extra: Json) -> EthCoin { eth_coin_with_ctx(eth_extra).1 }

pub(super) fn token_coin(eth_extra: Json, jst_extra: Json) -> EthCoin {
    coin_over_entries(
        EthCoinType::Erc20 {
            platform: "ETH".to_owned(),
            token_addr: token_address(),
        },
        eth_extra,
        jst_extra,
    )
    .unwrap()
    .1
}

/// Makes `sign_and_send_transaction` record its gas figure and fail, so the call site is observed without a node.
fn capture_sent_gas() {
    SENT_GAS.with(|gas| gas.borrow_mut().clear());
    EthCoin::sign_and_send_transaction.mock_safe(|_, _value, _action, _data, gas| {
        SENT_GAS.with(|sent| sent.borrow_mut().push(gas));
        MockResult::Return(Box::new(futures01::future::err::<SignedEthTx, TransactionErr>(
            TransactionErr::Plain("captured".to_owned()),
        )))
    });
    EthCoin::sign_and_send_transaction_priced.mock_safe(|_, _value, _action, _data, gas, _fee| {
        SENT_GAS.with(|sent| sent.borrow_mut().push(gas));
        MockResult::Return(Box::new(futures01::future::err::<SignedEthTx, TransactionErr>(
            TransactionErr::Plain("captured".to_owned()),
        )))
    });
}

fn sent_gas() -> Vec<u64> { SENT_GAS.with(|gas| gas.borrow().iter().map(|g| g.as_u64()).collect()) }

fn run(fut: EthTxFut) { let _ = block_on(fut.compat()); }

/// The counterparty's HTLC payment transaction that a spend or a refund refers to.
fn payment_tx(coin: &EthCoin) -> SignedEthTx {
    let (function, inputs) = match coin.coin_type {
        EthCoinType::Eth => ("ethPayment", vec![
            Token::FixedBytes(vec![7u8; 32]),
            Token::Address(coin.my_address),
            Token::FixedBytes(vec![9u8; 20]),
            Token::Uint(U256::from(1_800_000_000u64)),
        ]),
        _ => ("erc20Payment", vec![
            Token::FixedBytes(vec![7u8; 32]),
            Token::Uint(U256::from(1_000_000u64)),
            Token::Address(token_address()),
            Token::Address(coin.my_address),
            Token::FixedBytes(vec![9u8; 20]),
            Token::Uint(U256::from(1_800_000_000u64)),
        ]),
    };
    let data = SWAP_CONTRACT.function(function).unwrap().encode_input(&inputs).unwrap();
    let unsigned = UnSignedEthTx {
        nonce: U256::from(3u64),
        gas_price: U256::from(1_000_000_000u64),
        gas: U256::from(150_000u64),
        action: Action::Call(coin.swap_contract_address),
        value: U256::from(1_000u64),
        data,
    };
    let secret = Secret::from_str("4646464646464646464646464646464646464646464646464646464646464646").unwrap();
    unsigned.sign(&secret, Some(1))
}

fn mock_payment_sent() {
    EthCoin::payment_status
        .mock_safe(|_, _, _| MockResult::Return(Box::new(futures01::future::ok(PAYMENT_STATE_SENT.into()))));
}

fn wei_amount(wei: u64) -> TradeFee {
    TradeFee {
        coin: "ETH".to_owned(),
        amount: u256_to_big_decimal(wei.into(), 18).unwrap().into(),
        paid_from_trading_vol: false,
    }
}

fn mock_gas_price_one() {
    EthCoin::get_gas_price.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(U256::one()))));
    mock_estimation_fee_one();
}

/// The fee fields of a gas-limit estimation are fetched for it and never through `get_gas_price` (CRD ch.56 R6),
/// so a test that stubs the node's price stubs that fetch too.
fn mock_estimation_fee_one() {
    EthCoin::fresh_estimation_fee.mock_safe(|_, _| {
        MockResult::Return(Box::new(futures01::future::ok(SwapFee::Legacy {
            gas_price: U256::one(),
        })))
    });
}

// ─── T5: the nine V1 keys at their call sites ───────────────────────────────────────────────────────

#[test]
fn t5_sends_use_eth_send_coins_and_eth_send_erc20() {
    capture_sent_gas();
    let cfg = json!({"gas_limit": {"eth_send_coins": 31_111, "eth_send_erc20": 422_222}});
    let eth = eth_coin(cfg.clone());
    run(eth.send_to_address(token_address(), U256::one()));
    // The token entry is silent, so it inherits the platform's block.
    let token = token_coin(cfg, json!({}));
    run(token.send_to_address(token_address(), U256::one()));
    assert_eq!(sent_gas(), vec![31_111, 422_222]);
}

#[test]
fn t5_payment_uses_eth_payment_and_erc20_payment() {
    capture_sent_gas();
    EthCoin::allowance.mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(U256::max_value()))));
    let cfg = json!({"gas_limit": {"eth_payment": 12_345, "erc20_payment": 234_567}});
    let swap = Address::from_str("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap();
    let eth = eth_coin(cfg.clone());
    run(eth.send_hash_time_locked_payment(vec![1; 32], U256::one(), 1_800_000_000, &[2; 20], swap, swap));
    let token = token_coin(cfg, json!({}));
    run(token.send_hash_time_locked_payment(vec![1; 32], U256::one(), 1_800_000_000, &[2; 20], swap, swap));
    assert_eq!(sent_gas(), vec![12_345, 234_567]);
}

#[test]
fn t5_erc20_payment_after_an_approval_still_uses_erc20_payment() {
    capture_sent_gas();
    // Allowance below the value: the payment follows an `approve`, which is mocked out here.
    EthCoin::allowance.mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(U256::zero()))));
    let approved = payment_tx(&token_coin(json!({}), json!({})));
    EthCoin::approve_for_v1_payment
        .mock_safe(move |_, _, _| MockResult::Return(Box::new(futures01::future::ok(approved.clone()))));
    let swap = Address::from_str("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap();
    let token = token_coin(json!({"gas_limit": {"erc20_payment": 234_567}}), json!({}));
    run(token.send_hash_time_locked_payment(vec![1; 32], U256::one(), 1_800_000_000, &[2; 20], swap, swap));
    assert_eq!(sent_gas(), vec![234_567]);
}

#[test]
fn t5_receiver_spend_uses_eth_receiver_spend_and_erc20_receiver_spend() {
    capture_sent_gas();
    mock_payment_sent();
    let cfg = json!({"gas_limit": {"eth_receiver_spend": 13_579, "erc20_receiver_spend": 246_802}});
    let swap = Address::from_str("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap();
    let eth = eth_coin(cfg.clone());
    run(eth.spend_hash_time_locked_payment(payment_tx(&eth), swap, &[5; 32]));
    let token = token_coin(cfg, json!({}));
    run(token.spend_hash_time_locked_payment(payment_tx(&token), swap, &[5; 32]));
    assert_eq!(sent_gas(), vec![13_579, 246_802]);
}

#[test]
fn t5_broadcast_refund_uses_the_refund_keys_and_never_a_payment_key() {
    capture_sent_gas();
    mock_payment_sent();
    // Payment keys set far apart from the refund keys: a refund priced by a payment key would show.
    let cfg = json!({"gas_limit": {"eth_sender_refund": 98_765, "erc20_sender_refund": 187_654,
                                   "eth_payment": 1, "erc20_payment": 2}});
    let swap = Address::from_str("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap();
    let eth = eth_coin(cfg.clone());
    run(eth.refund_hash_time_locked_payment(swap, payment_tx(&eth)));
    let token = token_coin(cfg, json!({}));
    run(token.refund_hash_time_locked_payment(swap, payment_tx(&token)));
    assert_eq!(sent_gas(), vec![98_765, 187_654]);
}

#[test]
fn t5_upper_bound_sender_preimage_adds_the_refund_keys() {
    mock_gas_price_one();
    EthCoin::allowance.mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(U256::max_value()))));
    let cfg = json!({"gas_limit": {"eth_payment": 1_000, "eth_sender_refund": 2_000,
                                   "erc20_payment": 10_000, "erc20_sender_refund": 20_000}});
    let value = || TradePreimageValue::UpperBound(1.into());

    // Platform coin: `eth_payment + eth_sender_refund` (the baseline's single 300000 constant, consolidated).
    let eth = eth_coin(cfg.clone());
    let fee = block_on(eth.get_sender_trade_fee(value(), FeeApproxStage::WithoutApprox)).unwrap();
    assert_eq!(fee, wei_amount(3_000));
    // Every stage of this build reserves the refund leg (CRD D1: no separate non-upper-bound stage yet).
    for stage in [
        FeeApproxStage::StartSwap,
        FeeApproxStage::OrderIssue,
        FeeApproxStage::TradePreimage,
    ] {
        let fee = block_on(eth.get_sender_trade_fee(value(), stage.clone())).unwrap();
        let expected = increase_gas_price_by_stage(U256::one(), &stage).as_u64() * 3_000;
        assert_eq!(fee, wei_amount(expected), "{stage:?}");
    }

    // Token: `erc20_payment + erc20_sender_refund`, allowance sufficient so no approve estimate is added.
    let token = token_coin(cfg, json!({}));
    let fee = block_on(token.get_sender_trade_fee(value(), FeeApproxStage::WithoutApprox)).unwrap();
    assert_eq!(fee, wei_amount(30_000));
}

#[test]
fn t5_token_sender_preimage_adds_the_approve_estimate_when_the_allowance_is_short() {
    mock_gas_price_one();
    EthCoin::allowance.mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(U256::zero()))));
    // The approve figure arrives through the one `approve_gas_estimate` seam, from the node's estimate.
    EthCoinImpl::estimate_gas
        .mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(U256::from(60_000u64)))));
    let token = token_coin(
        json!({"gas_limit": {"erc20_payment": 10_000, "erc20_sender_refund": 20_000}}),
        json!({}),
    );
    let fee = block_on(token.get_sender_trade_fee(TradePreimageValue::Exact(1.into()), FeeApproxStage::WithoutApprox))
        .unwrap();
    assert_eq!(fee, wei_amount(10_000 + 20_000 + 60_000));
}

#[test]
fn t5_receiver_preimage_uses_the_receiver_spend_keys() {
    mock_gas_price_one();
    let cfg = json!({"gas_limit": {"eth_receiver_spend": 5_000, "erc20_receiver_spend": 50_000}});
    let eth = eth_coin(cfg.clone());
    let fee = eth
        .get_receiver_trade_fee(FeeApproxStage::WithoutApprox)
        .wait()
        .unwrap();
    assert_eq!(fee, wei_amount(5_000));
    let token = token_coin(cfg, json!({}));
    let fee = token
        .get_receiver_trade_fee(FeeApproxStage::WithoutApprox)
        .wait()
        .unwrap();
    assert_eq!(fee, wei_amount(50_000));
}

#[test]
fn t5_flat_trade_fee_uses_eth_max_trade_gas_for_the_platform_coin_and_tokens() {
    mock_gas_price_one();
    let cfg = json!({"gas_limit": {"eth_max_trade_gas": 7_000}});
    let eth = eth_coin(cfg.clone());
    assert_eq!(eth.get_trade_fee().wait().unwrap(), wei_amount(7_000));
    let token = token_coin(cfg, json!({}));
    assert_eq!(token.get_trade_fee().wait().unwrap(), wei_amount(7_000));
}

#[test]
fn t5_max_native_withdrawal_deducts_eth_send_coins() {
    const BALANCE: u64 = 10_000_000;
    const GAS_PRICE: u64 = 3;
    EthCoin::get_gas_price.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(U256::from(GAS_PRICE)))));
    evm_withdraw_balance.mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(U256::from(BALANCE)))));
    EthCoin::nonce_for_build.mock_safe(|_, _, _, _| MockResult::Return(Box::new(futures01::future::ok(0.into()))));
    // The estimate is asked about the balance less `eth_send_coins * gas_price`, the standard transfer fee.
    thread_local! { static ESTIMATED_VALUE: RefCell<Option<U256>> = const { RefCell::new(None) }; }
    EthCoinImpl::estimate_gas.mock_safe(|_, req| {
        ESTIMATED_VALUE.with(|v| *v.borrow_mut() = req.value);
        MockResult::Return(Box::new(futures01::future::ok(U256::from(21_000u64))))
    });

    let (ctx, eth) = eth_coin_with_ctx(json!({"gas_limit": {"eth_send_coins": 50_000}}));
    let req = WithdrawRequest {
        memo: None,
        expiration_seconds: None,
        fee_method: None,
        gasless: None,
        amount: 0.into(),
        from: None,
        to: "0x7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94".to_owned(),
        coin: "ETH".to_owned(),
        max: true,
        fee: None,
    };
    block_on(withdraw_impl(ctx, eth, req)).unwrap();
    assert_eq!(
        ESTIMATED_VALUE.with(|v| *v.borrow()),
        Some(U256::from(BALANCE - 50_000 * GAS_PRICE))
    );
}

#[test]
fn t5_insufficient_gas_funds_threshold_is_eth_send_coins() {
    EthCoin::get_gas_price.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(U256::from(40u64)))));
    mock_estimation_fee_one();
    EthCoinImpl::estimate_gas.mock_safe(|_, _| {
        MockResult::Return(Box::new(futures01::future::err(MmError::new(Web3RpcError::Transport(
            "error code -32000: gas required exceeds allowance (0)".to_string(),
        )))))
    });
    EthCoin::my_balance.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(U256::from(u64::MAX)))));
    EthCoin::base_coin_balance.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(BigDecimal::from(0)))));

    let token = token_coin(json!({"gas_limit": {"eth_send_coins": 123_456}}), json!({}));
    let dex_fee = u256_to_big_decimal(100_000_000_000u64.into(), 18).unwrap();
    let err = block_on(token.get_fee_to_send_taker_fee(dex_fee, FeeApproxStage::WithoutApprox)).unwrap_err();
    match err.get_inner() {
        TradePreimageError::NotSufficientBalance { required, .. } => {
            assert_eq!(
                *required,
                u256_to_big_decimal(U256::from(123_456u64 * 40), ETH_DECIMALS).unwrap()
            );
        },
        other => panic!("expected NotSufficientBalance, got {other:?}"),
    }
}

// ─── defaults, inheritance and the absent block ─────────────────────────────────────────────────────

#[test]
fn defaults_reach_the_call_sites_when_no_block_is_configured() {
    capture_sent_gas();
    mock_payment_sent();
    mock_gas_price_one();
    let swap = Address::from_str("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap();
    let eth = eth_coin(json!({}));
    run(eth.send_to_address(token_address(), U256::one()));
    run(eth.send_hash_time_locked_payment(vec![1; 32], U256::one(), 1_800_000_000, &[2; 20], swap, swap));
    run(eth.spend_hash_time_locked_payment(payment_tx(&eth), swap, &[5; 32]));
    run(eth.refund_hash_time_locked_payment(swap, payment_tx(&eth)));
    // The platform coin's defaults: send 21000, payment 65000, receiver spend 65000, sender refund 100000.
    assert_eq!(sent_gas(), vec![21_000, 65_000, 65_000, 100_000]);
    assert_eq!(eth.get_trade_fee().wait().unwrap(), wei_amount(150_000));
    let fee = block_on(eth.get_sender_trade_fee(TradePreimageValue::Exact(1.into()), FeeApproxStage::WithoutApprox));
    assert_eq!(fee.unwrap(), wei_amount(165_000));
    assert_eq!(
        eth.get_receiver_trade_fee(FeeApproxStage::WithoutApprox)
            .wait()
            .unwrap(),
        wei_amount(65_000)
    );
}

#[test]
fn a_token_with_its_own_block_wins_and_a_silent_token_inherits_the_platform_block() {
    capture_sent_gas();
    let platform = json!({"gas_limit": {"eth_send_erc20": 111_111}});
    let own = json!({"gas_limit": {"eth_send_erc20": 222_222}});
    run(token_coin(platform.clone(), own).send_to_address(token_address(), U256::one()));
    run(token_coin(platform.clone(), json!({})).send_to_address(token_address(), U256::one()));
    // The platform coin is not changed by what a token configures.
    run(eth_coin(platform).send_to_address(token_address(), U256::one()));
    // Both outcomes above are token sends or a native send; the native one is the default 21000.
    assert_eq!(sent_gas(), vec![222_222, 111_111, 21_000]);
}

/// A token's own `gas_limit` block with no block on its platform entry -- the shape and values of a coins file
/// running in production (2026-10). Every call site of the four keys uses the token's values, and a key the
/// block omits is the code default. A platform block, when one exists, contributes nothing to such a token.
#[test]
fn a_token_with_its_own_block_and_a_platform_without_one_uses_its_values_at_every_call_site() {
    mock_payment_sent();
    mock_gas_price_one();
    EthCoin::allowance.mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(U256::max_value()))));
    let swap = Address::from_str("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap();
    let own = json!({"gas_limit": {"eth_send_erc20": 150_000, "erc20_payment": 250_000,
                                   "erc20_receiver_spend": 200_000, "erc20_sender_refund": 200_000}});
    let default_trade_gas = EthGasLimit::default().eth_max_trade_gas;

    // The first platform entry has no block. The second has one whose every member differs, and the token's own
    // block replaces it as a whole.
    let platform_block = json!({"gas_limit": {"eth_send_erc20": 1_111, "erc20_payment": 2_222,
                                              "erc20_receiver_spend": 3_333, "erc20_sender_refund": 4_444,
                                              "eth_max_trade_gas": 5_555}});
    for platform in [json!({}), platform_block] {
        capture_sent_gas();
        let token = token_coin(platform.clone(), own.clone());
        run(token.send_to_address(token_address(), U256::one()));
        run(token.send_hash_time_locked_payment(vec![1; 32], U256::one(), 1_800_000_000, &[2; 20], swap, swap));
        run(token.spend_hash_time_locked_payment(payment_tx(&token), swap, &[5; 32]));
        run(token.refund_hash_time_locked_payment(swap, payment_tx(&token)));
        assert_eq!(
            sent_gas(),
            vec![150_000, 250_000, 200_000, 200_000],
            "platform {platform}"
        );

        // The fee quotes read the same keys: payment plus refund for the sender, the spend for the receiver.
        let fee =
            block_on(token.get_sender_trade_fee(TradePreimageValue::Exact(1.into()), FeeApproxStage::WithoutApprox));
        assert_eq!(fee.unwrap(), wei_amount(250_000 + 200_000), "platform {platform}");
        let fee = token.get_receiver_trade_fee(FeeApproxStage::WithoutApprox).wait();
        assert_eq!(fee.unwrap(), wei_amount(200_000), "platform {platform}");

        // `eth_max_trade_gas` is not in the token's block, so it is the code default, never the platform's 5555.
        assert_eq!(
            token.get_trade_fee().wait().unwrap(),
            wei_amount(default_trade_gas),
            "platform {platform}"
        );
    }
}

// ─── T6: the V2 selection matrix ────────────────────────────────────────────────────────────────────

fn v2_config() -> Json {
    json!({"gas_limit_v2": {
        "maker": {"eth_payment": 101, "erc20_payment": 102, "eth_taker_spend": 103, "erc20_taker_spend": 104,
                  "eth_maker_refund_timelock": 105, "erc20_maker_refund_timelock": 106,
                  "eth_maker_refund_secret": 107, "erc20_maker_refund_secret": 108},
        "taker": {"eth_payment": 201, "erc20_payment": 202, "eth_maker_spend": 203, "erc20_maker_spend": 204,
                  "eth_taker_refund_timelock": 205, "erc20_taker_refund_timelock": 206,
                  "eth_taker_refund_secret": 207, "erc20_taker_refund_secret": 208, "approve_payment": 209},
        "nft_maker": {"erc721_payment": 301, "erc1155_payment": 302, "erc721_taker_spend": 303,
                      "erc1155_taker_spend": 304, "erc721_maker_refund_timelock": 305,
                      "erc1155_maker_refund_timelock": 306, "erc721_maker_refund_secret": 307,
                      "erc1155_maker_refund_secret": 308}
    }})
}

#[test]
fn t6_selection_matrix_resolves_to_the_configured_members() {
    use eth_swap_v2::{EthPaymentType::*, PaymentMethod::*};
    let eth = eth_coin(v2_config());
    let token = token_coin(v2_config(), json!({}));
    let rows = || {
        [
            (MakerPayments, Send, 101, 102),
            (MakerPayments, Spend, 103, 104),
            (MakerPayments, RefundTimelock, 105, 106),
            (MakerPayments, RefundSecret, 107, 108),
            (TakerPayments, Send, 201, 202),
            (TakerPayments, Spend, 203, 204),
            (TakerPayments, RefundTimelock, 205, 206),
            (TakerPayments, RefundSecret, 207, 208),
        ]
    };
    for (side, method, eth_expected, _) in rows() {
        assert_eq!(
            eth.gas_limit_v2.gas_limit(&eth.coin_type, side, method),
            Ok(eth_expected)
        );
    }
    for (side, method, _, erc20_expected) in rows() {
        assert_eq!(
            token.gas_limit_v2.gas_limit(&token.coin_type, side, method),
            Ok(erc20_expected)
        );
    }
    assert_eq!(token.gas_limit_v2.taker.approve_payment, 209);
}

#[test]
fn t6_nft_matrix_resolves_to_the_nft_maker_members() {
    use eth_swap_v2::nft_swap_v2::NftKind::*;
    use eth_swap_v2::PaymentMethod::*;
    let eth = eth_coin(v2_config());
    for (method, erc721, erc1155) in [
        (Send, 301, 302),
        (Spend, 303, 304),
        (RefundTimelock, 305, 306),
        (RefundSecret, 307, 308),
    ] {
        assert_eq!(eth.gas_limit_v2.nft_gas_limit(Erc721, method), erc721);
        assert_eq!(eth.gas_limit_v2.nft_gas_limit(Erc1155, method), erc1155);
    }
}

#[test]
fn t6_an_unconfigured_coin_resolves_to_the_chapter_defaults() {
    use eth_swap_v2::{EthPaymentType::*, PaymentMethod::*};
    let eth = eth_coin(json!({}));
    let token = token_coin(json!({}), json!({}));
    let rows = || {
        [
            (MakerPayments, Send, 65_000, 150_000),
            (MakerPayments, Spend, 100_000, 150_000),
            (MakerPayments, RefundTimelock, 90_000, 100_000),
            (MakerPayments, RefundSecret, 90_000, 100_000),
            (TakerPayments, Send, 65_000, 150_000),
            (TakerPayments, Spend, 100_000, 115_000),
            (TakerPayments, RefundTimelock, 90_000, 100_000),
            (TakerPayments, RefundSecret, 90_000, 100_000),
        ]
    };
    for (side, method, eth_expected, _) in rows() {
        assert_eq!(
            eth.gas_limit_v2.gas_limit(&eth.coin_type, side, method),
            Ok(eth_expected)
        );
    }
    for (side, method, _, erc20_expected) in rows() {
        assert_eq!(
            token.gas_limit_v2.gas_limit(&token.coin_type, side, method),
            Ok(erc20_expected)
        );
    }
    assert_eq!(token.gas_limit_v2.taker.approve_payment, 50_000);
}

#[test]
fn t6_a_token_inherits_and_overrides_the_v2_block() {
    use eth_swap_v2::{EthPaymentType::*, PaymentMethod::*};
    let inherited = token_coin(v2_config(), json!({}));
    assert_eq!(
        inherited
            .gas_limit_v2
            .gas_limit(&inherited.coin_type, MakerPayments, Send),
        Ok(102)
    );
    let own = token_coin(v2_config(), json!({"gas_limit_v2": {"maker": {"erc20_payment": 999}}}));
    assert_eq!(own.gas_limit_v2.gas_limit(&own.coin_type, MakerPayments, Send), Ok(999));
    // The token's block replaces the platform's as a whole: an unmentioned member is the default.
    assert_eq!(
        own.gas_limit_v2.gas_limit(&own.coin_type, TakerPayments, Send),
        Ok(150_000)
    );
}

// ─── T9: no clamp, and the type rejection naming the key ────────────────────────────────────────────

#[test]
fn t9_a_huge_configured_limit_reaches_the_call_site_unchanged() {
    capture_sent_gas();
    // Ten times the default of `eth_max_trade_gas` and then some, with `eth_max_trade_gas` itself far below.
    let cfg = json!({"gas_limit": {"eth_send_erc20": 90_000_000_000u64, "eth_max_trade_gas": 1}});
    let token = token_coin(cfg, json!({}));
    run(token.send_to_address(token_address(), U256::one()));
    assert_eq!(sent_gas(), vec![90_000_000_000]);
    // `eth_max_trade_gas` below another member leaves that member unchanged, and prices only the flat fee.
    assert_eq!(token.gas_limit.eth_send_erc20, 90_000_000_000);
    assert_eq!(token.gas_limit.eth_max_trade_gas, 1);

    // A V2 member far above every default is read back unchanged too.
    let v2 = eth_coin(json!({"gas_limit_v2": {"maker": {"eth_payment": 90_000_000_000u64}}}));
    assert_eq!(v2.gas_limit_v2.maker.eth_payment, 90_000_000_000);
}

#[test]
fn t9_a_negative_a_decimal_and_a_string_fail_activation_naming_the_key() {
    let bad = [
        (json!({"gas_limit": {"eth_payment": -1}}), "gas_limit.eth_payment"),
        (
            json!({"gas_limit": {"eth_max_trade_gas": 1.5}}),
            "gas_limit.eth_max_trade_gas",
        ),
        (
            json!({"gas_limit": {"erc20_receiver_spend": "150000"}}),
            "gas_limit.erc20_receiver_spend",
        ),
        (
            json!({"gas_limit_v2": {"taker": {"approve_payment": -50_000}}}),
            "gas_limit_v2.taker.approve_payment",
        ),
        (
            json!({"gas_limit_v2": {"nft_maker": {"erc721_payment": "1"}}}),
            "gas_limit_v2.nft_maker.erc721_payment",
        ),
    ];
    for (extra, key) in bad {
        let err = coin_over_entries(EthCoinType::Eth, extra.clone(), json!({}))
            .map(|_| ())
            .unwrap_err();
        assert!(err.contains(key), "{err} should name {key}");
        // A token without a block of its own inherits the platform's block, and with it the rejection.
        let err = coin_over_entries(
            EthCoinType::Erc20 {
                platform: "ETH".to_owned(),
                token_addr: token_address(),
            },
            extra,
            json!({}),
        )
        .map(|_| ())
        .unwrap_err();
        assert!(err.contains(key), "{err} should name {key}");
    }
}

/// The real activation entry point rejects an unusable member, before any node is contacted.
#[test]
fn t9_the_activation_builder_rejects_an_unusable_member_naming_the_key() {
    let ctx = MmCtxBuilder::new()
        .with_conf(json!({"netid": mm2_net_config::SUPPORTED_NETIDS[0], "coins": []}))
        .into_mm_arc();
    let conf = json!({"coin": "ETH", "protocol": {"type": "ETH"}, "gas_limit": {"eth_payment": "65000"}});
    let params = EthCoinActivationParams {
        urls: vec!["http://dummy.dummy".to_owned()],
        swap_contract_address: Some(Address::from_str("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap()),
        ..Default::default()
    };
    let err = block_on(eth_coin_from_params_with_priv_key(
        &ctx,
        "ETH",
        &conf,
        &params,
        &[1u8; 32],
        CoinProtocol::ETH { chain_id: None },
    ))
    .unwrap_err();
    match err.get_inner() {
        EthCoinBuildError::InvalidConfig(message) => assert!(message.contains("gas_limit.eth_payment"), "{message}"),
        other => panic!("expected InvalidConfig, got {other:?}"),
    }
}

/// CRD ch.38 R38.6.6k item 1: a per-coin `fee_estimate_cache_secs` outside 0 to 600 fails the coin's activation,
/// naming the key, before any node is contacted; a token reads its own entry, else its platform coin's.
#[test]
fn t10_an_unusable_fee_estimate_cache_secs_fails_the_activation_naming_the_key() {
    let params = EthCoinActivationParams {
        urls: vec!["http://dummy.dummy".to_owned()],
        swap_contract_address: Some(Address::from_str("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap()),
        ..Default::default()
    };
    let activate = |ctx: &MmArc, ticker: &str, conf: &Json, protocol: CoinProtocol| {
        block_on(eth_coin_from_params_with_priv_key(
            ctx, ticker, conf, &params, &[1u8; 32], protocol,
        ))
    };
    let platform_conf =
        |secs: Json| json!({"coin": "ETH", "protocol": {"type": "ETH"}, "fee_estimate_cache_secs": secs});
    let token_conf = json!({"coin": "JST", "mm2": 1, "decimals": 18, "protocol": {"type": "ERC20",
        "protocol_data": {"platform": "ETH", "contract_address": format!("0x{TOKEN_ADDR}")}}});
    let erc20 = || CoinProtocol::ERC20 {
        platform: "ETH".to_owned(),
        contract_address: format!("0x{TOKEN_ADDR}"),
    };
    for bad in [json!(601), json!(-1), json!("5"), json!(1.5)] {
        let conf = platform_conf(bad.clone());
        let ctx = MmCtxBuilder::new()
            .with_conf(
                json!({"netid": mm2_net_config::SUPPORTED_NETIDS[0], "coins": [conf.clone(), token_conf.clone()]}),
            )
            .into_mm_arc();
        // The platform coin's own entry.
        let err = activate(&ctx, "ETH", &conf, CoinProtocol::ETH { chain_id: None }).unwrap_err();
        match err.get_inner() {
            EthCoinBuildError::InvalidConfig(message) => {
                assert!(message.contains("fee_estimate_cache_secs"), "{bad}: {message}")
            },
            other => panic!("expected InvalidConfig for {bad}, got {other:?}"),
        }
        // A token with no value of its own reads the platform's.
        let err = activate(&ctx, "JST", &token_conf, erc20()).unwrap_err();
        match err.get_inner() {
            EthCoinBuildError::InvalidConfig(message) => {
                assert!(message.contains("fee_estimate_cache_secs"), "{bad}: {message}")
            },
            other => panic!("expected InvalidConfig for the token over {bad}, got {other:?}"),
        }
    }
    // A usable value does not fail on the key (the activation then goes on to its nodes, which are unreachable).
    let conf = platform_conf(json!(600));
    let ctx = MmCtxBuilder::new()
        .with_conf(json!({"netid": mm2_net_config::SUPPORTED_NETIDS[0], "coins": [conf.clone()]}))
        .into_mm_arc();
    if let Err(err) = activate(&ctx, "ETH", &conf, CoinProtocol::ETH { chain_id: None }) {
        assert!(!err.to_string().contains("fee_estimate_cache_secs"), "{err}");
    }
}

// ─── T13: the gas-estimate multiplier (R57.5.3b) ────────────────────────────────────────────────────

/// The node's `eth_estimateGas` answers `estimate` to everything and the gas price is one.
fn stub_node_estimate(estimate: u64) {
    mock_gas_price_one();
    EthCoinImpl::estimate_gas
        .mock_safe(move |_, _| MockResult::Return(Box::new(futures01::future::ok(U256::from(estimate)))));
}

/// Like [`capture_sent_gas`], but every send succeeds, so a payment that follows an approve is reached.
fn capture_sent_gas_ok(tx: SignedEthTx) {
    SENT_GAS.with(|gas| gas.borrow_mut().clear());
    let priced_tx = tx.clone();
    EthCoin::sign_and_send_transaction.mock_safe(move |_, _value, _action, _data, gas| {
        SENT_GAS.with(|sent| sent.borrow_mut().push(gas));
        MockResult::Return(Box::new(futures01::future::ok(tx.clone())))
    });
    EthCoin::sign_and_send_transaction_priced.mock_safe(move |_, _value, _action, _data, gas, _fee| {
        SENT_GAS.with(|sent| sent.borrow_mut().push(gas));
        MockResult::Return(Box::new(futures01::future::ok(priced_tx.clone())))
    });
}

fn mock_allowance(allowed: U256) {
    EthCoin::allowance.mock_safe(move |_, _| MockResult::Return(Box::new(futures01::future::ok(allowed))));
}

fn swap_contract() -> Address { Address::from_str("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap() }

/// The gas figures of the legacy ERC-20 payment of `token` over a node estimating `estimate`, allowance short:
/// the approve first, the payment second.
fn v1_token_payment_gas(token: &EthCoin, estimate: u64) -> Vec<u64> {
    stub_node_estimate(estimate);
    mock_allowance(U256::zero());
    capture_sent_gas_ok(payment_tx(token));
    run(token.send_hash_time_locked_payment(
        vec![1; 32],
        U256::one(),
        1_800_000_000,
        &[2; 20],
        swap_contract(),
        swap_contract(),
    ));
    sent_gas()
}

#[test]
fn t13a_a_token_inherits_the_platform_multiplier_and_the_approve_carries_the_truncated_product() {
    let token = token_coin(json!({"estimate_gas_mult": 1.3}), json!({}));
    assert_eq!(token.estimate_gas_mult, Some(1.3));
    // 1.3 x 50000: the double nearest 1.3 is a little above it, so the exact product is just above 65000.
    // The payment that follows carries `erc20_payment`, unchanged.
    assert_eq!(v1_token_payment_gas(&token, 50_000), vec![65_000, 150_000]);
}

#[test]
fn t13b_the_tokens_own_multiplier_wins_over_the_platforms() {
    let token = token_coin(json!({"estimate_gas_mult": 1.3}), json!({"estimate_gas_mult": 2.0}));
    assert_eq!(token.estimate_gas_mult, Some(2.0));
    assert_eq!(v1_token_payment_gas(&token, 50_000), vec![100_000, 150_000]);
    // The platform coin itself is not changed by what a token configures.
    let platform = eth_coin(json!({"estimate_gas_mult": 1.3}));
    assert_eq!(platform.estimate_gas_mult, Some(1.3));
}

#[test]
fn t13b_an_own_multiplier_of_one_is_a_value_not_an_absence_and_overrides_the_platform() {
    let token = token_coin(json!({"estimate_gas_mult": 1.3}), json!({"estimate_gas_mult": 1.0}));
    assert_eq!(v1_token_payment_gas(&token, 50_000), vec![50_000, 150_000]);
}

#[test]
fn t13c_neither_entry_setting_the_member_leaves_the_estimate_exactly() {
    let token = token_coin(json!({}), json!({}));
    assert_eq!(token.estimate_gas_mult, None);
    assert_eq!(v1_token_payment_gas(&token, 50_001), vec![50_001, 150_000]);
    // A platform coin consults only its own entry; a multiplier on a token never reaches the platform.
    let (_ctx, platform) = coin_over_entries(EthCoinType::Eth, json!({}), json!({"estimate_gas_mult": 3.0})).unwrap();
    assert_eq!(platform.estimate_gas_mult, None);
}

#[test]
fn t13d_the_preimage_adds_the_raw_estimate_and_the_fixed_limits_do_not_move() {
    let cfg = json!({"estimate_gas_mult": 1.3,
                     "gas_limit": {"erc20_payment": 10_000, "erc20_sender_refund": 20_000}});
    let token = token_coin(cfg, json!({}));
    stub_node_estimate(50_000);
    mock_allowance(U256::zero());
    let fee = block_on(token.get_sender_trade_fee(TradePreimageValue::Exact(1.into()), FeeApproxStage::WithoutApprox))
        .unwrap();
    // The RAW 50000, not 65000.
    assert_eq!(fee, wei_amount(10_000 + 20_000 + 50_000));
    // The broadcast approve is scaled and the payment after it is the configured `erc20_payment`.
    assert_eq!(v1_token_payment_gas(&token, 50_000), vec![65_000, 10_000]);
}

#[test]
fn t13d_a_v2_payment_and_its_allowance_step_are_not_scaled() {
    // The V2 allowance step reaches the same estimation, and is not multiplied; the V2 payment carries its
    // R57.6.2 limit.
    let token = token_coin(json!({"estimate_gas_mult": 1.3}), json!({}));
    stub_node_estimate(50_000);
    mock_allowance(U256::zero());
    EthCoin::wait_for_required_allowance
        .mock_safe(|_, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
    capture_sent_gas_ok(payment_tx(&token));
    let maker_pub = [3u8; 64];
    let args = SendTakerFundingArgs {
        funding_time_lock: 1_800_000_000,
        payment_time_lock: 1_800_000_100,
        taker_secret_hash: &[4; 32],
        maker_secret_hash: &[5; 32],
        maker_pub: &maker_pub,
        dex_fee: &DexFee::NoFee,
        premium_amount: 0.into(),
        trading_amount: 1.into(),
        swap_unique_data: &[],
    };
    block_on(token.send_taker_funding_impl(args)).unwrap();
    assert_eq!(sent_gas(), vec![50_000, 150_000]);
}

#[test]
fn t13d_the_v2_payment_follows_a_configured_v2_limit_when_the_member_is_set() {
    let mut cfg = v2_config();
    cfg["estimate_gas_mult"] = json!(9.5);
    let token = token_coin(cfg, json!({}));
    stub_node_estimate(50_000);
    mock_allowance(U256::zero());
    EthCoin::wait_for_required_allowance
        .mock_safe(|_, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
    capture_sent_gas_ok(payment_tx(&token));
    let maker_pub = [3u8; 64];
    let args = SendTakerFundingArgs {
        funding_time_lock: 1_800_000_000,
        payment_time_lock: 1_800_000_100,
        taker_secret_hash: &[4; 32],
        maker_secret_hash: &[5; 32],
        maker_pub: &maker_pub,
        dex_fee: &DexFee::NoFee,
        premium_amount: 0.into(),
        trading_amount: 1.into(),
        swap_unique_data: &[],
    };
    block_on(token.send_taker_funding_impl(args)).unwrap();
    // Raw approve estimate, then the configured taker `erc20_payment`.
    assert_eq!(sent_gas(), vec![50_000, 202]);
}

#[test]
fn t13e_a_value_that_is_not_a_number_fails_activation_naming_the_key() {
    for bad in [json!("1.3"), json!(true), json!(null), json!([1.3]), json!({"x": 1.3})] {
        let extra = json!({ "estimate_gas_mult": bad });
        let err = coin_over_entries(EthCoinType::Eth, extra.clone(), json!({}))
            .map(|_| ())
            .unwrap_err();
        assert!(err.contains("estimate_gas_mult"), "{err}");
        // A token without a member of its own inherits the platform's entry, and with it the rejection.
        let token_type = || EthCoinType::Erc20 {
            platform: "ETH".to_owned(),
            token_addr: token_address(),
        };
        let err = coin_over_entries(token_type(), extra.clone(), json!({}))
            .map(|_| ())
            .unwrap_err();
        assert!(err.contains("estimate_gas_mult"), "{err}");
        // The token's own malformed member is rejected too.
        let err = coin_over_entries(token_type(), json!({}), extra)
            .map(|_| ())
            .unwrap_err();
        assert!(err.contains("estimate_gas_mult"), "{err}");
    }
}

#[test]
fn t13e_a_malformed_platform_member_is_not_consulted_when_the_token_has_its_own() {
    let token_type = EthCoinType::Erc20 {
        platform: "ETH".to_owned(),
        token_addr: token_address(),
    };
    let (_ctx, token) = coin_over_entries(
        token_type,
        json!({"estimate_gas_mult": "bad"}),
        json!({"estimate_gas_mult": 2.0}),
    )
    .unwrap();
    assert_eq!(token.estimate_gas_mult, Some(2.0));
}

/// The real activation entry point rejects a malformed member, before any node is contacted.
#[test]
fn t13e_the_activation_builder_rejects_a_string_member_naming_the_key() {
    let ctx = MmCtxBuilder::new()
        .with_conf(json!({"netid": mm2_net_config::SUPPORTED_NETIDS[0], "coins": []}))
        .into_mm_arc();
    let conf = json!({"coin": "ETH", "protocol": {"type": "ETH"}, "estimate_gas_mult": "1.3"});
    let params = EthCoinActivationParams {
        urls: vec!["http://dummy.dummy".to_owned()],
        swap_contract_address: Some(swap_contract()),
        ..Default::default()
    };
    let err = block_on(eth_coin_from_params_with_priv_key(
        &ctx,
        "ETH",
        &conf,
        &params,
        &[1u8; 32],
        CoinProtocol::ETH { chain_id: None },
    ))
    .unwrap_err();
    match err.get_inner() {
        EthCoinBuildError::InvalidConfig(message) => assert!(message.contains("estimate_gas_mult"), "{message}"),
        other => panic!("expected InvalidConfig, got {other:?}"),
    }
}

/// The token route of a platform coin (the one the legacy and the task token activations share) applies the
/// same inheritance and rejection.
#[test]
fn t13_the_token_route_of_a_platform_coin_inherits_overrides_and_rejects() {
    let build = |platform_extra: Json, jst_extra: Json| {
        let (ctx, platform) = coin_over_entries(EthCoinType::Eth, platform_extra, jst_extra).unwrap();
        let token = block_on(platform.erc20_token_from_conf_or_contract("JST".to_owned(), token_address(), 1, false));
        drop(ctx);
        token
    };
    let inherited = build(json!({"estimate_gas_mult": 1.3}), json!({})).unwrap();
    assert_eq!(inherited.estimate_gas_mult, Some(1.3));
    let own = build(json!({"estimate_gas_mult": 1.3}), json!({"estimate_gas_mult": 2.0})).unwrap();
    assert_eq!(own.estimate_gas_mult, Some(2.0));
    let none = build(json!({}), json!({})).unwrap();
    assert_eq!(none.estimate_gas_mult, None);
    let err = build(json!({}), json!({"estimate_gas_mult": "2.0"})).unwrap_err();
    assert!(err.to_string().contains("estimate_gas_mult"), "{err}");
}

#[test]
fn t13e_a_product_with_a_fractional_part_is_truncated_not_rounded() {
    // 0.7 x 10: the double nearest 0.7 lies just below it, so the exact product is just below 7 and truncates
    // to 6, one unit below the decimal arithmetic result.
    let token = token_coin(json!({"estimate_gas_mult": 0.7}), json!({}));
    assert_eq!(v1_token_payment_gas(&token, 10), vec![6, 150_000]);
    // 1.5 x 3 = 4.5 truncates to 4 (a rounding implementation would give 5).
    let token = token_coin(json!({"estimate_gas_mult": 1.5}), json!({}));
    assert_eq!(v1_token_payment_gas(&token, 3), vec![4, 150_000]);
}

#[test]
fn t13_a_negative_multiplier_activates_and_fails_the_approve_at_send_time() {
    let token = token_coin(json!({"estimate_gas_mult": -1.5}), json!({}));
    assert_eq!(token.estimate_gas_mult, Some(-1.5));
    stub_node_estimate(50_000);
    mock_allowance(U256::zero());
    capture_sent_gas_ok(payment_tx(&token));
    let err = block_on(
        token
            .send_hash_time_locked_payment(
                vec![1; 32],
                U256::one(),
                1_800_000_000,
                &[2; 20],
                swap_contract(),
                swap_contract(),
            )
            .compat(),
    )
    .unwrap_err();
    assert!(err.get_plain_text_format().contains("negative"), "{err:?}");
    // Nothing was broadcast: neither the approve nor the payment.
    assert!(sent_gas().is_empty());
}

#[test]
fn t13_a_zero_multiplier_gives_a_zero_approve_limit() {
    let token = token_coin(json!({"estimate_gas_mult": 0.0}), json!({}));
    assert_eq!(v1_token_payment_gas(&token, 50_000), vec![0, 150_000]);
}

/// The multiplier reaches no fixed limit: with a distinctive member set, every R57.5.2 and R57.6.2 limit
/// equals its configured or default value at its call site.
#[test]
fn t13f_no_fixed_limit_changes_when_the_member_is_set() {
    for (platform_extra, defaults) in [
        // Defaults.
        (json!({"estimate_gas_mult": 7.75}), true),
        // Configured values.
        (
            {
                let mut cfg = v2_config();
                cfg["estimate_gas_mult"] = json!(7.75);
                cfg["gas_limit"] = json!({"eth_send_coins": 31_111, "eth_send_erc20": 422_222, "eth_payment": 12_345,
                    "erc20_payment": 234_567, "eth_receiver_spend": 13_579, "erc20_receiver_spend": 246_802,
                    "eth_sender_refund": 98_765, "erc20_sender_refund": 187_654, "eth_max_trade_gas": 7_000});
                cfg
            },
            false,
        ),
    ] {
        let v = |configured: u64, default: u64| if defaults { default } else { configured };
        let eth = eth_coin(platform_extra.clone());
        let token = token_coin(platform_extra, json!({}));
        assert_eq!(eth.estimate_gas_mult, Some(7.75));
        assert_eq!(token.estimate_gas_mult, Some(7.75));

        // Every V1 call site: sends, payments (following an approve for the token), spends, refunds.
        stub_node_estimate(1_000);
        mock_allowance(U256::zero());
        mock_payment_sent();
        capture_sent_gas_ok(payment_tx(&token));
        run(eth.send_to_address(token_address(), U256::one()));
        run(token.send_to_address(token_address(), U256::one()));
        run(eth.send_hash_time_locked_payment(
            vec![1; 32],
            U256::one(),
            1_800_000_000,
            &[2; 20],
            swap_contract(),
            swap_contract(),
        ));
        run(token.send_hash_time_locked_payment(
            vec![1; 32],
            U256::one(),
            1_800_000_000,
            &[2; 20],
            swap_contract(),
            swap_contract(),
        ));
        run(eth.spend_hash_time_locked_payment(payment_tx(&eth), swap_contract(), &[5; 32]));
        run(token.spend_hash_time_locked_payment(payment_tx(&token), swap_contract(), &[5; 32]));
        run(eth.refund_hash_time_locked_payment(swap_contract(), payment_tx(&eth)));
        run(token.refund_hash_time_locked_payment(swap_contract(), payment_tx(&token)));
        assert_eq!(sent_gas(), vec![
            v(31_111, 21_000),
            v(422_222, 210_000),
            v(12_345, 65_000),
            // The token payment: the approve (1000 x 7.75) and then the payment itself.
            7_750,
            v(234_567, 150_000),
            v(13_579, 65_000),
            v(246_802, 150_000),
            v(98_765, 100_000),
            v(187_654, 150_000),
        ]);

        // The fee-quote figures.
        assert_eq!(eth.get_trade_fee().wait().unwrap(), wei_amount(v(7_000, 150_000)));
        assert_eq!(
            eth.get_receiver_trade_fee(FeeApproxStage::WithoutApprox)
                .wait()
                .unwrap(),
            wei_amount(v(13_579, 65_000))
        );
        mock_allowance(U256::max_value());
        let fee = block_on(
            token.get_sender_trade_fee(TradePreimageValue::UpperBound(1.into()), FeeApproxStage::WithoutApprox),
        )
        .unwrap();
        assert_eq!(fee, wei_amount(v(234_567 + 187_654, 300_000)));

        // The V2 limits, as resolved for the selection matrix.
        let (maker_pay, taker_pay, approve) = if defaults {
            (150_000, 150_000, 50_000)
        } else {
            (102, 202, 209)
        };
        assert_eq!(token.gas_limit_v2.maker.erc20_payment, maker_pay);
        assert_eq!(token.gas_limit_v2.taker.erc20_payment, taker_pay);
        assert_eq!(token.gas_limit_v2.taker.approve_payment, approve);
    }
}

// ─── T14: the logged gas limits at the token-with-platform activation site (CRD R57.5.5) ────────────────

/// Activates the token `JST` on the platform `ETH` the way the token-with-platform route does
/// (`erc20_token_from_conf_or_contract`) and returns the (INFO, DEBUG) texts that activation logged.
fn logged_by_token_activation(eth_extra: Json, jst_extra: Json) -> (String, String) {
    LOGGED_GAS_LIMITS.with(|logged| logged.borrow_mut().clear());
    let (_ctx, platform) = coin_over_entries(EthCoinType::Eth, eth_extra, jst_extra).unwrap();
    block_on(platform.erc20_token_from_conf_or_contract("JST".to_owned(), token_address(), 1, false)).unwrap();
    LOGGED_GAS_LIMITS.with(|logged| {
        let logged = logged.borrow();
        assert_eq!(logged.len(), 1, "exactly one pair of lines per activation: {logged:?}");
        logged[0].clone()
    })
}

#[test]
fn t14_token_with_platform_route_names_its_own_block_and_the_inherited_platform_block() {
    // (a) the token's own block; the platform carries none.
    let (info, _) = logged_by_token_activation(
        json!({}),
        json!({"gas_limit": {"erc20_payment": 250_000, "erc20_receiver_spend": 200_000,
                             "erc20_sender_refund": 200_000, "eth_send_erc20": 150_000}}),
    );
    assert_eq!(
        info,
        "JST gas limits: gas_limit from its own entry (erc20_payment 250000, erc20_receiver_spend 200000, \
         erc20_sender_refund 200000, eth_send_erc20 150000); gas_limit_v2: defaults; estimate_gas_mult: none"
    );
    // (b) a silent token on a platform whose entry sets one member: the platform's entry is the source.
    let (info, _) = logged_by_token_activation(json!({"gas_limit": {"eth_send_erc20": 111_111}}), json!({}));
    assert_eq!(
        info,
        "JST gas limits: gas_limit from its platform coin's entry (eth_send_erc20 111111); gas_limit_v2: defaults; \
         estimate_gas_mult: none"
    );
    // (c) nothing configured anywhere.
    let (info, _) = logged_by_token_activation(json!({}), json!({}));
    assert_eq!(
        info,
        "JST gas limits: gas_limit: defaults; gas_limit_v2: defaults; estimate_gas_mult: none"
    );
    // (d) the token's own V2 block and a multiplier the token takes from its platform.
    let (info, full) = logged_by_token_activation(
        json!({"estimate_gas_mult": 1.5}),
        json!({"gas_limit_v2": {"taker": {"approve_payment": 77}}}),
    );
    assert_eq!(
        info,
        "JST gas limits: gas_limit: defaults; gas_limit_v2 from its own entry (gas_limit_v2.taker.approve_payment \
         77); estimate_gas_mult: 1.5 from its platform coin's entry"
    );
    // (e) the full list of the same activation holds the values in effect.
    assert!(full.contains("gas_limit_v2.taker.approve_payment 77"));
    assert!(full.contains("eth_send_erc20 210000"));
}

#[test]
fn t14_an_invalid_member_fails_the_token_activation_and_logs_no_gas_limit_line() {
    LOGGED_GAS_LIMITS.with(|logged| logged.borrow_mut().clear());
    // The platform entry is fine; the token's own block is not, so the token's activation fails on the member.
    let (_ctx, platform) =
        coin_over_entries(EthCoinType::Eth, json!({}), json!({"gas_limit": {"eth_payment": -1}})).unwrap();
    let result = block_on(platform.erc20_token_from_conf_or_contract("JST".to_owned(), token_address(), 1, false));
    assert!(result.is_err());
    assert!(LOGGED_GAS_LIMITS.with(|logged| logged.borrow().is_empty()));
}

// ─── T15: the DEX-fee preimage at the fixed gas limit (CRD ch.57 R57.4.2) ──────────────────────────────

mod t15_taker_fee_quote_at_limit {
    use super::*;

    /// A price high enough for every stage increase to change it.
    const GAS_PRICE: u64 = 1_000;
    /// The node's `eth_estimateGas` answer for the fee transfer, below every limit used here.
    const ESTIMATE: u64 = 15_000;
    const WEI_AMOUNT: u64 = 1_000_000;

    thread_local! {
        /// How many times the node was asked for the gas estimate of the fee transfer.
        static ESTIMATE_CALLS: RefCell<u32> = const { RefCell::new(0) };
    }

    fn estimate_calls() -> u32 { ESTIMATE_CALLS.with(|calls| *calls.borrow()) }

    /// A node pricing at [`GAS_PRICE`] and answering the estimate with `answer`.
    fn node_answers(answer: Result<u64, Web3RpcError>) {
        ESTIMATE_CALLS.with(|calls| *calls.borrow_mut() = 0);
        EthCoin::get_gas_price
            .mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(U256::from(GAS_PRICE)))));
        EthCoin::fresh_estimation_fee.mock_safe(|_, _| {
            MockResult::Return(Box::new(futures01::future::ok(SwapFee::Legacy {
                gas_price: U256::from(GAS_PRICE),
            })))
        });
        EthCoinImpl::estimate_gas.mock_safe(move |_, _| {
            ESTIMATE_CALLS.with(|calls| *calls.borrow_mut() += 1);
            let answer = match &answer {
                Ok(gas) => Ok(U256::from(*gas)),
                Err(Web3RpcError::FeeCapBelowBaseFee(rejection)) => {
                    Err(MmError::new(Web3RpcError::FeeCapBelowBaseFee(rejection.clone())))
                },
                Err(Web3RpcError::Transport(text)) => Err(MmError::new(Web3RpcError::Transport(text.clone()))),
                Err(other) => panic!("unscripted estimate error {other:?}"),
            };
            let answer: Result<U256, MmError<Web3RpcError>> = answer;
            let fut: Box<dyn futures01::Future<Item = U256, Error = MmError<Web3RpcError>> + Send> = match answer {
                Ok(gas) => Box::new(futures01::future::ok(gas)),
                Err(err) => Box::new(futures01::future::err(err)),
            };
            MockResult::Return(fut)
        });
    }

    fn mm2_conf(at_limit: bool) -> Json { json!({ "evm_taker_fee_quote_at_limit": at_limit }) }

    fn coin(coin_type: EthCoinType, eth_extra: Json, jst_extra: Json, at_limit: bool) -> EthCoin {
        coin_over_entries_and_conf(coin_type, eth_extra, jst_extra, mm2_conf(at_limit))
            .unwrap()
            .1
    }

    fn token_type() -> EthCoinType {
        EthCoinType::Erc20 {
            platform: "ETH".to_owned(),
            token_addr: token_address(),
        }
    }

    fn preview(coin: &EthCoin, stage: FeeApproxStage) -> Result<TradeFee, MmError<TradePreimageError>> {
        let dex_fee = u256_to_big_decimal(WEI_AMOUNT.into(), 18).unwrap();
        block_on(coin.get_fee_to_send_taker_fee(dex_fee, stage))
    }

    fn fee_of(gas: u64, price: u64) -> TradeFee { wei_amount(gas * price) }

    #[test]
    fn a_token_is_quoted_at_eth_send_erc20_and_the_switch_false_quotes_the_estimate() {
        node_answers(Ok(ESTIMATE));
        let default_limit = EthGasLimit::default().eth_send_erc20;
        assert!(default_limit > ESTIMATE);
        let token = coin(token_type(), json!({}), json!({}), true);
        assert_eq!(
            preview(&token, FeeApproxStage::WithoutApprox).unwrap(),
            fee_of(default_limit, GAS_PRICE)
        );
        assert_eq!(estimate_calls(), 1, "the estimate is still asked for");

        node_answers(Ok(ESTIMATE));
        let token = coin(token_type(), json!({}), json!({}), false);
        assert_eq!(
            preview(&token, FeeApproxStage::WithoutApprox).unwrap(),
            fee_of(ESTIMATE, GAS_PRICE)
        );
        assert_eq!(estimate_calls(), 1);
    }

    #[test]
    fn a_platform_coin_is_quoted_at_eth_send_coins_and_the_switch_false_quotes_the_estimate() {
        node_answers(Ok(ESTIMATE));
        let limit = EthGasLimit::default().eth_send_coins;
        assert!(limit > ESTIMATE);
        let eth = coin(EthCoinType::Eth, json!({}), json!({}), true);
        assert_eq!(
            preview(&eth, FeeApproxStage::WithoutApprox).unwrap(),
            fee_of(limit, GAS_PRICE)
        );
        // The platform coin's figure is its own limit, not the token's.
        assert_ne!(limit, EthGasLimit::default().eth_send_erc20);
        assert_eq!(estimate_calls(), 1);

        node_answers(Ok(ESTIMATE));
        let eth = coin(EthCoinType::Eth, json!({}), json!({}), false);
        assert_eq!(
            preview(&eth, FeeApproxStage::WithoutApprox).unwrap(),
            fee_of(ESTIMATE, GAS_PRICE)
        );
        // The configured platform limit is the figure, whatever the token limit is.
        node_answers(Ok(ESTIMATE));
        let eth = coin(
            EthCoinType::Eth,
            json!({"gas_limit": {"eth_send_coins": 33_333, "eth_send_erc20": 44_444}}),
            json!({}),
            true,
        );
        assert_eq!(
            preview(&eth, FeeApproxStage::WithoutApprox).unwrap(),
            fee_of(33_333, GAS_PRICE)
        );
    }

    #[test]
    fn a_token_whose_entry_sets_eth_send_erc20_to_150000_quotes_150000() {
        node_answers(Ok(83_436));
        let own = json!({"gas_limit": {"eth_send_erc20": 150_000}});
        let token = coin(token_type(), json!({}), own.clone(), true);
        assert_eq!(
            preview(&token, FeeApproxStage::WithoutApprox).unwrap(),
            fee_of(150_000, GAS_PRICE)
        );
        // The platform coin's block reaches a token that has none.
        let token = coin(token_type(), own, json!({}), true);
        assert_eq!(
            preview(&token, FeeApproxStage::WithoutApprox).unwrap(),
            fee_of(150_000, GAS_PRICE)
        );
    }

    #[test]
    fn the_stage_increase_applies_to_the_price_as_before() {
        for at_limit in [true, false] {
            node_answers(Ok(ESTIMATE));
            let token = coin(token_type(), json!({}), json!({}), at_limit);
            let gas = if at_limit {
                EthGasLimit::default().eth_send_erc20
            } else {
                ESTIMATE
            };
            let unstaged = preview(&token, FeeApproxStage::WithoutApprox).unwrap();
            assert_eq!(unstaged, fee_of(gas, GAS_PRICE));
            for stage in [
                FeeApproxStage::StartSwap,
                FeeApproxStage::OrderIssue,
                FeeApproxStage::TradePreimage,
            ] {
                let raised = increase_gas_price_by_stage(U256::from(GAS_PRICE), &stage).as_u64();
                assert!(raised > GAS_PRICE, "{stage:?}");
                assert_eq!(preview(&token, stage).unwrap(), fee_of(gas, raised), "{at_limit}");
            }
        }
    }

    /// What the preview answers, as text, so the two switch values can be compared.
    fn outcome(result: Result<TradeFee, MmError<TradePreimageError>>) -> String {
        match result {
            Ok(fee) => format!("Ok({fee:?})"),
            Err(err) => format!("Err({:?})", err.get_inner()),
        }
    }

    #[test]
    fn an_estimate_that_fails_gives_the_same_error_under_both_switch_values() {
        let revert =
            || Web3RpcError::Transport("error code -32016: The execution failed due to an exception.".to_owned());
        let no_gas = || Web3RpcError::Transport("error code -32000: gas required exceeds allowance (0)".to_owned());
        let rejection = crate::FeeCapBelowBaseFee {
            max_fee_per_gas: Some(U256::from(100u64)),
            base_fee: Some(U256::from(200u64)),
            node: Some("node.example".to_owned()),
        };

        let mut seen = Vec::new();
        for at_limit in [true, false] {
            // The coin balance is short: reported against the token, with the required amount.
            node_answers(Err(revert()));
            EthCoin::my_balance.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(U256::one()))));
            let token = coin(token_type(), json!({}), json!({}), at_limit);
            let coin_balance = outcome(preview(&token, FeeApproxStage::WithoutApprox));
            assert!(coin_balance.contains("NotSufficientBalance"), "{coin_balance}");
            assert!(coin_balance.contains("JST"), "{coin_balance}");
            assert_eq!(estimate_calls(), 1);

            // The platform coin is short for gas: reported against the platform coin, at `eth_send_coins`.
            node_answers(Err(no_gas()));
            EthCoin::my_balance
                .mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(U256::from(u64::MAX)))));
            EthCoin::base_coin_balance
                .mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(BigDecimal::from(0)))));
            let platform_balance = preview(&token, FeeApproxStage::WithoutApprox);
            match platform_balance.as_ref().map_err(|e| e.get_inner()) {
                Err(TradePreimageError::NotSufficientBalance { coin, required, .. }) => {
                    assert_eq!(coin, "ETH");
                    let min_gas_fee = EthGasLimit::default().eth_send_coins * GAS_PRICE;
                    assert_eq!(
                        *required,
                        u256_to_big_decimal(min_gas_fee.into(), ETH_DECIMALS).unwrap()
                    );
                },
                other => panic!("expected the platform-coin shortfall, got {other:?}"),
            }
            let platform_balance = outcome(platform_balance);
            assert_eq!(estimate_calls(), 1);

            // A fee cap below the base fee is the typed error and never a balance error.
            node_answers(Err(Web3RpcError::FeeCapBelowBaseFee(rejection.clone())));
            let fee_cap = preview(&token, FeeApproxStage::WithoutApprox);
            match fee_cap.as_ref().map_err(|e| e.get_inner()) {
                Err(TradePreimageError::FeeCapBelowBaseFee(typed)) => assert_eq!(*typed, rejection),
                other => panic!("expected the typed fee-cap error, got {other:?}"),
            }
            seen.push((coin_balance, platform_balance, outcome(fee_cap)));
        }
        assert_eq!(seen[0], seen[1], "the errors do not depend on the switch");
    }

    #[test]
    fn the_switch_is_true_unless_it_is_a_json_boolean_and_only_a_bad_value_warns() {
        use crate::eth::eth_activation::evm_taker_fee_quote_at_limit_from_conf as parse;
        assert_eq!(parse(&json!({})), (true, None));
        assert_eq!(parse(&json!({"evm_taker_fee_quote_at_limit": true})), (true, None));
        assert_eq!(parse(&json!({"evm_taker_fee_quote_at_limit": false})), (false, None));
        for (bad, shown) in [
            (json!("false"), "\"false\""),
            (json!("true"), "\"true\""),
            (json!(0), "0"),
            (json!(1), "1"),
            (json!(null), "null"),
            (json!([]), "[]"),
        ] {
            let (value, warning) = parse(&json!({ "evm_taker_fee_quote_at_limit": bad }));
            assert!(value, "{shown}");
            let warning = warning.unwrap_or_else(|| panic!("no warning for {shown}"));
            assert_eq!(
                warning,
                format!(
                    "MM2.json key evm_taker_fee_quote_at_limit is {shown}, which is not a boolean: using the default true"
                )
            );
        }
    }

    #[test]
    fn the_coin_keeps_the_switch_and_a_token_takes_the_one_of_its_platform() {
        let build = |mm2: Json| coin_over_entries_and_conf(EthCoinType::Eth, json!({}), json!({}), mm2).unwrap();
        assert!(build(json!({})).1.taker_fee_quote_at_limit);
        assert!(
            build(json!({"evm_taker_fee_quote_at_limit": "no"}))
                .1
                .taker_fee_quote_at_limit
        );
        // The context stays alive: the token is built from its coin entry through it.
        let (_ctx, platform) = build(json!({"evm_taker_fee_quote_at_limit": false}));
        assert!(!platform.taker_fee_quote_at_limit);
        let token =
            block_on(platform.erc20_token_from_conf_or_contract("JST".to_owned(), token_address(), 1, false)).unwrap();
        assert!(!token.taker_fee_quote_at_limit);
    }
}

/// CRD ch.51 §51.12 T59 items 1, 2, 4 and 5, EVM: the first claim uses the claim limit of the `gas_limit` block;
/// resend attempts 1, 2 and 3 use 1.5, 2 and 3 times it, rounded up, through the same send and so at the price the
/// coin's rule gives; a configured block sets the normal limit. T61 item 7: an EVM claim is not broadcast again.
#[test]
fn t59_a_resend_raises_the_claim_gas_limit_by_step() {
    use crate::{ClaimGasStep, LegacyClaimant, SwapOps};
    use rpc::v1::types::Bytes as BytesJson;
    capture_sent_gas();
    mock_payment_sent();
    let swap = Address::from_str("7Bc1bBDD6A0a722fC9bffC49c921B685ECB84b94").unwrap();
    let steps = [ClaimGasStep::OneAndAHalf, ClaimGasStep::Double, ClaimGasStep::Triple];
    let eth = eth_coin(json!({}));
    run(eth.spend_hash_time_locked_payment(payment_tx(&eth), swap, &[5; 32]));
    for step in steps {
        run(eth.spend_hash_time_locked_payment_at_gas_step(payment_tx(&eth), swap, &[5; 32], Some(step)));
    }
    assert_eq!(sent_gas(), vec![65_000, 97_500, 130_000, 195_000]);
    assert_eq!(eth.legacy_claim_gas_limit(ClaimGasStep::CAP), Some(195_000));
    assert!(!eth.claim_is_utxo_transaction());

    capture_sent_gas();
    let token = token_coin(json!({"gas_limit": {"erc20_receiver_spend": 100_001}}), json!({}));
    run(token.spend_hash_time_locked_payment(payment_tx(&token), swap, &[5; 32]));
    for step in steps {
        run(token.spend_hash_time_locked_payment_at_gas_step(payment_tx(&token), swap, &[5; 32], Some(step)));
    }
    assert_eq!(sent_gas(), vec![100_001, 150_002, 200_002, 300_003]);
    assert_eq!(steps.map(|step| token.legacy_claim_gas_limit(step)), [
        Some(150_002),
        Some(200_002),
        Some(300_003)
    ]);

    // The trait method the engine calls builds the same claim from the payment's bytes.
    capture_sent_gas();
    let payment = rlp::encode(&payment_tx(&eth)).to_vec();
    let fut = eth.send_legacy_claim_at_gas_step(
        LegacyClaimant::Taker,
        &payment,
        0,
        &[],
        &[5; 32],
        &[1; 32],
        &Some(BytesJson::from(swap.as_bytes())),
        ClaimGasStep::Double,
    );
    let _ = block_on(fut.compat());
    assert_eq!(sent_gas(), vec![130_000]);
}

// ─── The token's `claim_fee_raise_cap` (plan `legacy-claim-finality-and-fee-raise`, part 3) ─────────────────

/// The token route of a platform coin reads the token's own `claim_fee_raise_cap`: absent gives a token with the
/// default cap, 0 a token whose pending claim is never replaced, a value the cap in wei; a malformed one refuses the
/// activation and names the setting, and the platform entry's value is never used for the token.
#[test]
fn the_token_route_reads_the_tokens_own_claim_fee_raise_cap() {
    let build = |platform_extra: Json, jst_extra: Json| {
        let (ctx, platform) = coin_over_entries(EthCoinType::Eth, platform_extra, jst_extra).unwrap();
        let token = block_on(platform.erc20_token_from_conf_or_contract("JST".to_owned(), token_address(), 1, false));
        drop(ctx);
        token
    };
    let absent = build(json!({}), json!({})).unwrap();
    assert_eq!(absent.claim_fee_raise_cap, None);
    assert!(absent.replaces_pending_claim());
    let zero = build(json!({}), json!({"claim_fee_raise_cap": 0})).unwrap();
    assert_eq!(zero.claim_fee_raise_cap, Some(U256::zero()));
    assert!(!zero.replaces_pending_claim());
    let own = build(json!({}), json!({"claim_fee_raise_cap": "0.005"})).unwrap();
    assert_eq!(own.claim_fee_raise_cap, Some(U256::from(5_000_000_000_000_000u64)));
    assert!(own.replaces_pending_claim());
    let not_inherited = build(json!({"claim_fee_raise_cap": "0.005"}), json!({})).unwrap();
    assert_eq!(not_inherited.claim_fee_raise_cap, None);
    assert!(not_inherited.replaces_pending_claim());
    let err = build(json!({}), json!({"claim_fee_raise_cap": "a lot"})).unwrap_err();
    assert!(err.to_string().contains("claim_fee_raise_cap"), "{err}");
}

/// The legacy token activation refuses a malformed `claim_fee_raise_cap` before any node is contacted.
#[test]
fn the_legacy_token_route_refuses_a_malformed_claim_fee_raise_cap() {
    let ctx = MmCtxBuilder::new()
        .with_conf(json!({"netid": mm2_net_config::SUPPORTED_NETIDS[0], "coins": []}))
        .into_mm_arc();
    let conf = json!({"coin": "JST", "decimals": 18, "claim_fee_raise_cap": [1], "protocol": {"type": "ERC20",
        "protocol_data": {"platform": "ETH", "contract_address": format!("0x{TOKEN_ADDR}")}}});
    let params = EthCoinActivationParams {
        urls: vec!["http://dummy.dummy".to_owned()],
        swap_contract_address: Some(swap_contract()),
        ..Default::default()
    };
    let err = block_on(eth_coin_from_params_with_priv_key(
        &ctx,
        "JST",
        &conf,
        &params,
        &[1u8; 32],
        CoinProtocol::ERC20 {
            platform: "ETH".to_owned(),
            contract_address: format!("0x{TOKEN_ADDR}"),
        },
    ))
    .unwrap_err();
    match err.get_inner() {
        EthCoinBuildError::InvalidConfig(message) => assert!(message.contains("claim_fee_raise_cap"), "{message}"),
        other => panic!("expected InvalidConfig, got {other:?}"),
    }
}
