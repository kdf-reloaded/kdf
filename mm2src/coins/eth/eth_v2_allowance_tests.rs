//! The ERC-20 allowance the version-two sends require before they call the swap contract (CRD ch.17 §17.5.3,
//! §17.4.1). The taker funding pulls the payment amount and the dex fee, so the allowance must cover both; the maker
//! payment pulls its amount alone. The tests set the current allowance on each side of that figure and observe
//! whether an `approve` is sent: `allowance`, `approve` and `sign_and_send_transaction` are mocked, so no node is
//! needed.

use super::eth_gas_limit_call_site_tests::token_coin;
use super::*;
use common::block_on;
use mocktopus::mocking::*;
use serde_json::json;
use std::cell::Cell;

thread_local! {
    /// Whether `approve` was called since the last `mock_sends`.
    static APPROVED: Cell<bool> = const { Cell::new(false) };
}

/// The token coin's amounts, at its 18 decimals: the trading amount, the premium and the dex fee of the funding.
const TRADING: &str = "1";
const PREMIUM: &str = "0.25";
const DEX_FEE: &str = "0.5";

fn wei(amount: &str) -> U256 { u256_from_big_decimal(&BigDecimal::from_str(amount).unwrap(), 18).unwrap() }

/// The current allowance is `allowed`; an `approve` is recorded and fails, the contract call fails as `"sent"`.
fn mock_sends(allowed: U256) {
    APPROVED.with(|approved| approved.set(false));
    EthCoin::allowance.mock_safe(move |_, _| MockResult::Return(Box::new(futures01::future::ok(allowed))));
    EthCoin::approve.mock_safe(|_, _, _| {
        APPROVED.with(|approved| approved.set(true));
        MockResult::Return(Box::new(futures01::future::err(TransactionErr::Plain(
            "approve".to_owned(),
        ))))
    });
    EthCoin::sign_and_send_transaction.mock_safe(|_, _, _, _, _| {
        MockResult::Return(Box::new(futures01::future::err(TransactionErr::Plain(
            "sent".to_owned(),
        ))))
    });
}

fn approved() -> bool { APPROVED.with(Cell::get) }

fn send_taker_funding(token: &EthCoin) -> Result<SignedEthTx, TransactionErr> {
    let maker_pub = [3u8; 64];
    let args = SendTakerFundingArgs {
        funding_time_lock: 1_800_000_000,
        payment_time_lock: 1_800_000_100,
        taker_secret_hash: &[4; 32],
        maker_secret_hash: &[5; 32],
        maker_pub: &maker_pub,
        dex_fee: &DexFee::Standard(MmNumber::from(DEX_FEE)),
        premium_amount: BigDecimal::from_str(PREMIUM).unwrap(),
        trading_amount: BigDecimal::from_str(TRADING).unwrap(),
        swap_unique_data: &[],
    };
    block_on(token.send_taker_funding_impl(args))
}

fn send_maker_payment(token: &EthCoin) -> Result<SignedEthTx, TransactionErr> {
    let taker_pub = Public::from_slice(&[3u8; 64]);
    let args = SendMakerPaymentArgs {
        time_lock: 1_800_000_000,
        taker_secret_hash: &[4; 32],
        maker_secret_hash: &[5; 32],
        amount: BigDecimal::from_str(TRADING).unwrap(),
        taker_pub: &taker_pub,
        swap_unique_data: &[],
    };
    block_on(token.send_maker_payment_v2_impl(args))
}

/// The error text of a failed send.
fn failure(result: Result<SignedEthTx, TransactionErr>) -> String {
    match result {
        Ok(_) => panic!("the mocks fail every send"),
        Err(e) => e.get_plain_text_format(),
    }
}

/// ch.17 §17.5.3: an allowance that covers the payment amount but not the dex fee is short, and one that covers both
/// is enough.
#[test]
fn the_taker_funding_allowance_covers_the_payment_and_the_dex_fee() {
    let token = token_coin(json!({}), json!({}));
    let payment = wei(TRADING) + wei(PREMIUM);
    let needed = payment + wei(DEX_FEE);

    for allowed in [payment, needed - U256::one()] {
        mock_sends(allowed);
        assert!(failure(send_taker_funding(&token)).contains("approve"), "{allowed}");
        assert!(approved(), "an allowance of {allowed} is short of {needed}");
    }

    mock_sends(needed);
    assert!(failure(send_taker_funding(&token)).contains("sent"));
    assert!(!approved(), "an allowance of {needed} is enough");
}

/// ch.17 §17.4.1: the maker payment carries no dex fee, so its allowance covers the payment amount alone.
#[test]
fn the_maker_payment_allowance_covers_the_payment_amount() {
    let token = token_coin(json!({}), json!({}));
    let payment = wei(TRADING);

    mock_sends(payment - U256::one());
    assert!(failure(send_maker_payment(&token)).contains("approve"));
    assert!(approved());

    mock_sends(payment);
    assert!(failure(send_maker_payment(&token)).contains("sent"));
    assert!(!approved(), "an allowance of the payment amount is enough");
}
