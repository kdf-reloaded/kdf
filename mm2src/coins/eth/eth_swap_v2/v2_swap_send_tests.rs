//! CRD ch.51 R27a item 3 for the EVM sends of a version-two swap that spend or refund a swap payment: an error that
//! keeps the signed transaction and says that a node already has it counts as sent; after any other such error the
//! nodes are asked once for the transaction by its hash, and only a transaction they do not show is an error. An
//! error raised before a transaction was signed is returned as it is. The send is a mock and the look a closure, so
//! no node is needed.

use super::*;
use crate::eth::eth_gas_limit_call_site_tests::eth_coin;
use crate::eth::{KeyPair, Public, UnSignedEthTx, TAKER_SWAP_V2};
use crate::{DexFee, FeeCapBelowBaseFee, GenTakerFundingSpendArgs, RefundMakerPaymentSecretArgs};
use common::block_on;
use mm2_number::{BigDecimal, MmNumber};
use mocktopus::mocking::*;
use serde_json::json;
use std::cell::RefCell;

/// A claim or refund call that the coin signed at one nonce.
fn signed_spend() -> SignedEthTx {
    let key = KeyPair::from_secret_slice(&[0x17; 32]).unwrap();
    let tx = UnSignedEthTx {
        nonce: 5.into(),
        value: 0.into(),
        action: Action::Call(Address::from_slice(&[0x5b; 20])),
        data: vec![0xab; 36],
        gas: 150_000.into(),
        gas_price: 1_000_000_000u64.into(),
    };
    tx.sign(key.secret(), None)
}

fn broadcast_failed(kind: FailedBroadcastKind, text: &str) -> TransactionErr {
    TransactionErr::BroadcastFailed {
        tx: TransactionEnum::from(signed_spend()),
        text: text.to_owned(),
        kind,
    }
}

/// Runs [`v2_swap_send_outcome`] on `sent` with a look that answers `shown`, and returns the outcome and the hashes
/// the look was asked for.
fn outcome_of(
    sent: Result<SignedEthTx, TransactionErr>,
    shown: bool,
) -> (Result<SignedEthTx, TransactionErr>, Vec<H256>) {
    let asked = RefCell::new(Vec::new());
    let look = |hash| {
        asked.borrow_mut().push(hash);
        async move { shown }
    };
    let outcome = block_on(v2_swap_send_outcome(sent, look));
    (outcome, asked.into_inner())
}

/// A send that a node took is sent; the nodes are not asked.
#[test]
fn a_taken_send_is_sent_without_a_look() {
    let (outcome, asked) = outcome_of(Ok(signed_spend()), false);
    assert_eq!(outcome.unwrap(), signed_spend());
    assert!(asked.is_empty());
}

/// A broadcast that a node answered as already held counts as sent, with the kept transaction; no look.
#[test]
fn the_kind_node_already_has_it_counts_as_sent() {
    let err = broadcast_failed(FailedBroadcastKind::NodeAlreadyHasIt, "already known");
    let (outcome, asked) = outcome_of(Err(err), false);
    assert_eq!(outcome.unwrap(), signed_spend());
    assert!(asked.is_empty());
}

/// A failed text that says the node already has the transaction counts as sent, whatever the kind; no look.
#[test]
fn an_already_known_text_counts_as_sent() {
    let err = broadcast_failed(FailedBroadcastKind::EveryNodeRefused, "-32000: txn-already-known");
    let (outcome, asked) = outcome_of(Err(err), false);
    assert_eq!(outcome.unwrap(), signed_spend());
    assert!(asked.is_empty());
}

/// After another broadcast error the nodes are asked once for the transaction by its hash; a transaction they show
/// counts as sent.
#[test]
fn another_error_then_the_transaction_shown_counts_as_sent() {
    let err = broadcast_failed(FailedBroadcastKind::NotEveryNodeAnswered, "request timed out");
    let (outcome, asked) = outcome_of(Err(err), true);
    assert_eq!(outcome.unwrap(), signed_spend());
    assert_eq!(asked, vec![signed_spend().tx_hash()]);
}

/// After another broadcast error, a transaction the nodes do not show is the original error, unchanged.
#[test]
fn another_error_and_the_transaction_not_shown_is_the_original_error() {
    let err = broadcast_failed(
        FailedBroadcastKind::EveryNodeRefused,
        "insufficient funds for gas * price + value",
    );
    let (outcome, asked) = outcome_of(Err(err), false);
    assert_eq!(asked, vec![signed_spend().tx_hash()]);
    match outcome {
        Err(TransactionErr::BroadcastFailed {
            tx: TransactionEnum::SignedEthTx(kept),
            text,
            kind,
        }) => {
            assert_eq!(kept, signed_spend());
            assert_eq!(text, "insufficient funds for gas * price + value");
            assert_eq!(kind, FailedBroadcastKind::EveryNodeRefused);
        },
        other => panic!("expected the original error, got {other:?}"),
    }
}

/// A broadcast refused for a fee cap below the base fee keeps the signed transaction too: the nodes are asked once,
/// and a transaction they show counts as sent.
#[test]
fn a_refused_fee_cap_with_the_kept_transaction_is_looked_at() {
    let err = || TransactionErr::FeeCapBelowBaseFee {
        rejection: FeeCapBelowBaseFee {
            max_fee_per_gas: None,
            base_fee: None,
            node: None,
        },
        tx: Some(TransactionEnum::from(signed_spend())),
        broadcast: Some(FailedBroadcastKind::EveryNodeRefused),
    };
    let (outcome, asked) = outcome_of(Err(err()), true);
    assert_eq!(outcome.unwrap(), signed_spend());
    assert_eq!(asked.len(), 1);
    let (outcome, asked) = outcome_of(Err(err()), false);
    assert!(matches!(outcome, Err(TransactionErr::FeeCapBelowBaseFee { .. })));
    assert_eq!(asked.len(), 1);
}

/// An error raised before a transaction was signed is returned as it is, and the nodes are not asked.
#[test]
fn an_error_before_signing_is_returned_as_it_is() {
    let plain = TransactionErr::Plain("the nonce read failed".to_owned());
    let (outcome, asked) = outcome_of(Err(plain), true);
    assert!(matches!(outcome, Err(TransactionErr::Plain(ref text)) if text == "the nonce read failed"));
    assert!(asked.is_empty());
    let estimation = TransactionErr::FeeCapBelowBaseFee {
        rejection: FeeCapBelowBaseFee {
            max_fee_per_gas: None,
            base_fee: None,
            node: None,
        },
        tx: None,
        broadcast: None,
    };
    let (outcome, asked) = outcome_of(Err(estimation), true);
    assert!(matches!(
        outcome,
        Err(TransactionErr::FeeCapBelowBaseFee { tx: None, .. })
    ));
    assert!(asked.is_empty());
}

/// A version-two refund goes through the rule: with the send mocked to fail as already held, the refund answers the
/// kept transaction; with the send mocked to fail before signing, it answers that error. Both are decided without a
/// look, so no node is asked.
#[test]
fn a_maker_secret_refund_follows_the_rule() {
    let coin = eth_coin(json!({}));
    let refund = |coin: &EthCoin| {
        let payment = signed_spend();
        let taker_pub = Public::from_slice(&[0x02; 64]);
        block_on(coin.refund_maker_payment_v2_secret_impl(RefundMakerPaymentSecretArgs {
            maker_payment_tx: &payment,
            time_lock: 1_800_000_000,
            taker_secret_hash: &[0x11; 32],
            maker_secret_hash: &[0x22; 32],
            taker_secret: &[0x33; 32],
            taker_pub: &taker_pub,
            swap_unique_data: &[],
            amount: "1".parse().unwrap(),
        }))
    };

    EthCoin::sign_and_send_transaction.mock_safe(|_, value, _action, _data, _gas| {
        assert_eq!(value, U256::from(ZERO_VALUE));
        MockResult::Return(Box::new(futures01::future::err::<SignedEthTx, TransactionErr>(
            broadcast_failed(FailedBroadcastKind::NodeAlreadyHasIt, "already known"),
        )))
    });
    assert_eq!(refund(&coin).unwrap(), signed_spend());

    EthCoin::sign_and_send_transaction.mock_safe(|_, _value, _action, _data, _gas| {
        MockResult::Return(Box::new(futures01::future::err::<SignedEthTx, TransactionErr>(
            TransactionErr::Plain("Waiting for NONCE_LOCK stopped".to_owned()),
        )))
    });
    assert!(matches!(refund(&coin), Err(TransactionErr::Plain(ref text)) if text == "Waiting for NONCE_LOCK stopped"));
}

/// The approve that moves the taker funding into the taker payment goes through the rule: with the send mocked to
/// fail as already held, the approve answers the kept transaction; with the send mocked to fail before signing, it
/// answers that error. Both are decided without a look, so no node is asked.
#[test]
fn a_taker_payment_approve_follows_the_rule() {
    let coin = eth_coin(json!({}));
    let dex_fee = U256::from(1_000u64);
    let funding_data = TAKER_SWAP_V2
        .function("ethTakerPayment")
        .unwrap()
        .encode_input(&[
            Token::FixedBytes(vec![0x44; 32]),
            Token::Uint(dex_fee),
            Token::Address(Address::from_slice(&[0x66; 20])),
            Token::FixedBytes(vec![0x11; 32]),
            Token::FixedBytes(vec![0x22; 32]),
            Token::Uint(1_800_000_000u64.into()),
            Token::Uint(1_800_003_600u64.into()),
        ])
        .unwrap();
    let key = KeyPair::from_secret_slice(&[0x18; 32]).unwrap();
    let funding = UnSignedEthTx {
        nonce: 4.into(),
        value: dex_fee + U256::from(1_000_000u64),
        action: Action::Call(Address::from_slice(&[0x6b; 20])),
        data: funding_data,
        gas: 150_000.into(),
        gas_price: 1_000_000_000u64.into(),
    }
    .sign(key.secret(), None);
    // The EVM approve reads the amounts from the funding itself; the dex fee and the trading amount of the arguments
    // are there for the UTXO funding spend only.
    let dex_fee = DexFee::Standard(MmNumber::from(1u64));
    let approve = |coin: &EthCoin| {
        let (maker_pub, taker_pub) = (Public::from_slice(&[0x02; 64]), Public::from_slice(&[0x03; 64]));
        block_on(coin.taker_payment_approve(&GenTakerFundingSpendArgs {
            funding_tx: &funding,
            maker_pub: &maker_pub,
            taker_pub: &taker_pub,
            funding_time_lock: 1_800_000_000,
            taker_secret_hash: &[0x11; 32],
            taker_payment_time_lock: 1_800_003_600,
            maker_secret_hash: &[0x22; 32],
            dex_fee: &dex_fee,
            trading_amount: BigDecimal::from(1u64),
        }))
    };
    let approve_gas = U256::from(coin.gas_limit_v2.taker.approve_payment);

    EthCoin::sign_and_send_transaction.mock_safe(move |_, value, _action, _data, gas| {
        assert_eq!(value, U256::from(ZERO_VALUE));
        assert_eq!(gas, approve_gas, "the gas limit of the approve changed");
        MockResult::Return(Box::new(futures01::future::err::<SignedEthTx, TransactionErr>(
            broadcast_failed(FailedBroadcastKind::NodeAlreadyHasIt, "already known"),
        )))
    });
    assert_eq!(approve(&coin).unwrap(), signed_spend());

    EthCoin::sign_and_send_transaction.mock_safe(|_, _value, _action, _data, _gas| {
        MockResult::Return(Box::new(futures01::future::err::<SignedEthTx, TransactionErr>(
            TransactionErr::Plain("Waiting for NONCE_LOCK stopped".to_owned()),
        )))
    });
    assert!(matches!(approve(&coin), Err(TransactionErr::Plain(ref text)) if text == "Waiting for NONCE_LOCK stopped"));
}
