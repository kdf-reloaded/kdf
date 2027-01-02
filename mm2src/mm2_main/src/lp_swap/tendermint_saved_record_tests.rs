//! Saved records of a reference node that swapped a Tendermint token (CRD ch.18, status note of 2027-01-01 after
//! D18.11.13; T18.11.20).
//!
//! The records are written here from the rules of R18.11.67 -- R18.11.69: the identifiers are the legacy transaction
//! identifier with lower-case hex, the refund-failed event carries only the error payload, and the payment fee of a
//! paying token names the token. No record saved by another node is used.

use super::maker_swap::{MakerSavedSwap, MakerSwap};
use super::taker_swap::{TakerSavedSwap, TakerSwap};
use super::{recorded_by_maker, recorded_by_taker, AtomicSwap, LockedAmount, TransactionIdentifier};
use coins::tendermint::{tendermint_coin_from_conf_and_request, CosmosTransaction, TendermintToken};
use coins::{MarketCoinOps, MmCoin, MmCoinEnum, SwapOps, TestCoin, Transaction};
use common::block_on;
use common::mm_number::MmNumber;
use crypto::privkey::key_pair_from_seed;
use mm2_core::mm_ctx::{MmArc, MmCtxBuilder};
use mocktopus::mocking::*;
use serde_json::{json, Value as Json};
use std::str::FromStr;

const SEED: &str = "spice describe gravity federal blast come thank unfair canal monkey style afraid";
const UUID: &str = "3447b727-fe93-4357-8e5a-8cf2699b7e86";
const SECRET_HASH: &str = "65a10bd6dbdf6ebf7ec1f3bfb7451cde0582f9cb";

fn test_ctx() -> MmArc {
    MmCtxBuilder::default()
        .with_conf(json!({ "netid": 8762 }))
        .with_secp256k1_key_pair(key_pair_from_seed(SEED).unwrap())
        .into_mm_arc()
}

/// The platform coin IRIS and its token IRIS-NYAN, built as a node builds them; the node they point at refuses
/// connections, and nothing here reads a chain.
fn iris_and_token(ctx: &MmArc) -> (MmCoinEnum, MmCoinEnum) {
    let conf = json!({
        "coin": "IRIS", "avg_blocktime": 5, "mm2": 1,
        "protocol": { "type": "TENDERMINT", "protocol_data": {
            "denom": "uiris", "decimals": 6, "account_prefix": "iaa", "chain_id": "irishub-1" } },
    });
    let rpc_node = serde_json::from_value(json!({ "url": "http://127.0.0.1:1" })).unwrap();
    let platform = block_on(tendermint_coin_from_conf_and_request(
        ctx,
        "IRIS".to_owned(),
        &conf,
        vec![rpc_node],
        &*ctx.secp256k1_key_pair().private().secret,
        false,
    ))
    .unwrap_or_else(|e| panic!("cannot build the Tendermint platform: {e}"));
    let token = TendermintToken::from_protocol("IRIS-NYAN".to_owned(), platform.clone(), 6, "unyan")
        .unwrap_or_else(|e| panic!("cannot build the Tendermint token: {e}"));
    (platform.into(), token.into())
}

/// A transaction identifier as R18.11.67 writes it: the lower-case hex of the `TxRaw` bytes and the lower-case hex of
/// their SHA-256. `seed` makes the bytes differ between the transactions of a record.
fn identifier(seed: u8) -> Json {
    let tx = CosmosTransaction::claim_from_record(vec![seed, 1, 2, 3], vec![seed, 4, 5]);
    json!({ "tx_hex": hex::encode(tx.tx_hex()), "tx_hash": hex::encode(tx.tx_hash().0) })
}

/// The same identifier with its hash in upper case, as the chain's RPC and explorers print it.
fn identifier_upper(seed: u8) -> Json {
    let mut id = identifier(seed);
    let upper = id["tx_hash"].as_str().unwrap().to_uppercase();
    id["tx_hash"] = json!(upper);
    id
}

fn fee(coin: &str, amount: &str) -> Json { json!({ "coin": coin, "amount": amount, "paid_from_trading_vol": false }) }

fn event(timestamp: u64, kind: &str, data: Option<Json>) -> Json {
    match data {
        Some(data) => json!({ "timestamp": timestamp, "event": { "type": kind, "data": data } }),
        None => json!({ "timestamp": timestamp, "event": { "type": kind } }),
    }
}

/// The error payload of R18.11.68: an object with the single member `error`.
fn refund_failed_payload() -> Json { json!({ "error": "the refund call answered that the HTLC needs no refund" }) }

/// The events of a maker's record up to the validated taker fee. The maker pays with the token `maker_coin`; its
/// payment fee is labeled `payment_fee_coin`.
fn maker_events(maker_coin: &str, payment_fee_coin: &str) -> Vec<Json> {
    vec![
        event(
            1,
            "Started",
            Some(json!({
                "taker_coin": "KMD", "maker_coin": maker_coin,
                "taker": "101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9",
                "secret": "0000000000000000000000000000000000000000000000000000000000000000",
                "secret_hash": SECRET_HASH,
                "my_persistent_pub": "031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8",
                "lock_duration": 7800, "maker_amount": "3.5", "taker_amount": "0.5",
                "maker_payment_confirmations": 1, "maker_payment_requires_nota": false,
                "taker_payment_confirmations": 1, "taker_payment_requires_nota": false,
                "maker_payment_lock": 1_563_759_539u64, "uuid": UUID, "started_at": 1_563_743_939u64,
                "maker_coin_start_block": 100, "taker_coin_start_block": 200,
                "maker_payment_trade_fee": fee(payment_fee_coin, "0.0025"),
                "taker_payment_spend_trade_fee": fee("KMD", "0.00001"),
            })),
        ),
        event(
            2,
            "Negotiated",
            Some(json!({
                "taker_payment_locktime": 1_563_751_737u64,
                "taker_pubkey": "03101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9",
            })),
        ),
        event(3, "TakerFeeValidated", Some(identifier_upper(1))),
    ]
}

fn maker_saved(events: Vec<Json>) -> MakerSavedSwap {
    serde_json::from_value(
        json!({ "type": "Maker", "uuid": UUID, "events": events, "success_events": [], "error_events": [] }),
    )
    .unwrap_or_else(|e| panic!("a maker record: {e}"))
}

fn maker_swap(ctx: &MmArc, maker_coin: &MmCoinEnum, taker_coin: &MmCoinEnum, events: Vec<Json>) -> MakerSwap {
    MakerSwap::load_from_saved(
        ctx.clone(),
        maker_coin.clone(),
        taker_coin.clone(),
        recorded_by_maker(maker_saved(events), ctx),
    )
    .unwrap_or_else(|e| panic!("the record does not load: {e}"))
    .0
}

/// The coin and the fee coin of each reservation of a swap, with the amount of the fee.
fn reserved_fees(locked: &[LockedAmount]) -> Vec<(String, Option<(String, MmNumber)>)> {
    locked
        .iter()
        .map(|l| {
            (
                l.coin.clone(),
                l.trade_fee.as_ref().map(|f| (f.coin.clone(), f.amount.clone())),
            )
        })
        .collect()
}

fn amount(text: &str) -> MmNumber { MmNumber::from(common::mm_number::BigDecimal::from_str(text).unwrap()) }

// ---------------------------------------------------------------------------
// Item 3: the reserved amounts of a resumed swap
// ---------------------------------------------------------------------------

/// The coin the saved start data of the maker record names for the payment fee.
fn stored_maker_fee_coin() -> String {
    match &maker_saved(maker_events("IRIS-NYAN", "IRIS-NYAN")).events[0].event {
        super::maker_swap::MakerSwapEvent::Started(data) => {
            data.maker_payment_trade_fee.as_ref().unwrap().coin().to_owned()
        },
        other => panic!("{other:?}"),
    }
}

/// The coins the saved start data of the taker record names for the payment fee (first) and for the fee to send the
/// taker fee (second), for a record whose payment fee names the token and whose other fee names the platform coin.
fn stored_taker_fee_coins() -> (String, String) {
    match &taker_saved(taker_events("IRIS-NYAN", "IRIS-NYAN", "IRIS")).events[0].event {
        super::taker_swap::TakerSwapEvent::Started(data) => (
            data.taker_payment_trade_fee.as_ref().unwrap().coin().to_owned(),
            data.fee_to_send_taker_fee.as_ref().unwrap().coin().to_owned(),
        ),
        other => panic!("{other:?}"),
    }
}

/// The coin the saved start data of the taker record names for the fee to send the taker fee, when that fee names the
/// token.
fn stored_taker_fee_coins_sending() -> String {
    match &taker_saved(taker_events("IRIS-NYAN", "IRIS", "IRIS-NYAN")).events[0].event {
        super::taker_swap::TakerSwapEvent::Started(data) => {
            data.fee_to_send_taker_fee.as_ref().unwrap().coin().to_owned()
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_maker_payment_fee_named_by_the_token_counts_toward_the_platform_coin() {
    let ctx = test_ctx();
    let (_, token) = iris_and_token(&ctx);
    TestCoin::ticker.mock_safe(|_| MockResult::Return("KMD"));
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    let other = MmCoinEnum::Test(TestCoin::default());

    let swap = maker_swap(&ctx, &token, &other, maker_events("IRIS-NYAN", "IRIS-NYAN"));
    assert_eq!(reserved_fees(&swap.locked_amount()), vec![
        // The volume stays on the token; the fee, platform-coin gas, counts toward the platform coin as recorded.
        ("IRIS-NYAN".to_owned(), Some(("IRIS".to_owned(), amount("0.0025")))),
        ("KMD".to_owned(), Some(("KMD".to_owned(), amount("0.00001")))),
    ]);
    // The record itself is not changed: the saved data still names the token.
    assert_eq!(stored_maker_fee_coin(), "IRIS-NYAN");
}

#[test]
fn a_maker_payment_fee_named_by_the_platform_coin_is_read_as_before() {
    let ctx = test_ctx();
    let (_, token) = iris_and_token(&ctx);
    TestCoin::ticker.mock_safe(|_| MockResult::Return("KMD"));
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    let other = MmCoinEnum::Test(TestCoin::default());

    let swap = maker_swap(&ctx, &token, &other, maker_events("IRIS-NYAN", "IRIS"));
    assert_eq!(reserved_fees(&swap.locked_amount()), vec![
        ("IRIS-NYAN".to_owned(), Some(("IRIS".to_owned(), amount("0.0025")))),
        ("KMD".to_owned(), Some(("KMD".to_owned(), amount("0.00001")))),
    ]);
}

#[test]
fn a_maker_payment_fee_of_a_paying_platform_coin_is_not_moved() {
    // A fee that names the paying coin itself stays with it when the coin is not a token.
    let ctx = test_ctx();
    let (platform, _) = iris_and_token(&ctx);
    TestCoin::ticker.mock_safe(|_| MockResult::Return("KMD"));
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    let other = MmCoinEnum::Test(TestCoin::default());

    let swap = maker_swap(&ctx, &platform, &other, maker_events("IRIS", "IRIS"));
    assert_eq!(
        reserved_fees(&swap.locked_amount())[0],
        ("IRIS".to_owned(), Some(("IRIS".to_owned(), amount("0.0025"))))
    );
}

/// The events of a taker's record up to the negotiation. The taker pays with the token `taker_coin`; the three fees
/// carry the given labels.
fn taker_events(taker_coin: &str, payment_fee_coin: &str, fee_to_send_coin: &str) -> Vec<Json> {
    vec![
        event(
            1,
            "Started",
            Some(json!({
                "taker_coin": taker_coin, "maker_coin": "KMD",
                "maker": "1bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8",
                "my_persistent_pub": "03101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9",
                "lock_duration": 7800, "maker_amount": "0.5", "taker_amount": "3.5",
                "maker_payment_confirmations": 1, "maker_payment_requires_nota": false,
                "taker_payment_confirmations": 1, "taker_payment_requires_nota": false,
                "taker_payment_lock": 1_563_751_737u64, "uuid": UUID, "started_at": 1_563_743_937u64,
                "maker_payment_wait": 1_563_746_537u64, "maker_coin_start_block": 100, "taker_coin_start_block": 200,
                "fee_to_send_taker_fee": fee(fee_to_send_coin, "0.003"),
                "taker_payment_trade_fee": fee(payment_fee_coin, "0.0025"),
                "maker_payment_spend_trade_fee": fee("KMD", "0.00001"),
            })),
        ),
        event(
            2,
            "Negotiated",
            Some(json!({
                "maker_payment_locktime": 1_563_759_539u64,
                "maker_pubkey": "031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8",
                "secret_hash": SECRET_HASH,
            })),
        ),
    ]
}

fn taker_saved(events: Vec<Json>) -> TakerSavedSwap {
    serde_json::from_value(
        json!({ "type": "Taker", "uuid": UUID, "events": events, "success_events": [], "error_events": [] }),
    )
    .unwrap_or_else(|e| panic!("a taker record: {e}"))
}

fn taker_swap(ctx: &MmArc, maker_coin: &MmCoinEnum, taker_coin: &MmCoinEnum, events: Vec<Json>) -> TakerSwap {
    TakerSwap::load_from_saved(
        ctx.clone(),
        maker_coin.clone(),
        taker_coin.clone(),
        recorded_by_taker(taker_saved(events), ctx),
    )
    .unwrap_or_else(|e| panic!("the record does not load: {e}"))
    .0
}

fn mock_other_coin() -> MmCoinEnum {
    TestCoin::ticker.mock_safe(|_| MockResult::Return("KMD"));
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    MmCoinEnum::Test(TestCoin::default())
}

#[test]
fn a_taker_payment_fee_named_by_the_token_counts_toward_the_platform_coin() {
    let ctx = test_ctx();
    let (_, token) = iris_and_token(&ctx);
    let other = mock_other_coin();

    // The fee to send the taker fee names the platform coin here, so only the payment fee is in question.
    let swap = taker_swap(&ctx, &other, &token, taker_events("IRIS-NYAN", "IRIS-NYAN", "IRIS"));
    let fees = reserved_fees(&swap.locked_amount());
    assert_eq!(
        fees[1],
        ("IRIS-NYAN".to_owned(), Some(("IRIS".to_owned(), amount("0.0025"))))
    );
    // The record itself is not changed: the saved data still names the token.
    assert_eq!(stored_taker_fee_coins(), ("IRIS-NYAN".to_owned(), "IRIS".to_owned()));
}

#[test]
fn a_taker_payment_fee_named_by_the_platform_coin_is_read_as_before() {
    let ctx = test_ctx();
    let (_, token) = iris_and_token(&ctx);
    let other = mock_other_coin();

    let swap = taker_swap(&ctx, &other, &token, taker_events("IRIS-NYAN", "IRIS", "IRIS"));
    let fees = reserved_fees(&swap.locked_amount());
    assert_eq!(
        fees[1],
        ("IRIS-NYAN".to_owned(), Some(("IRIS".to_owned(), amount("0.0025"))))
    );
}

/// D18.11.13 (b), reading (i) (maintainer's decision of 2027-01-02): a fee to send the taker fee that names the token
/// counts toward the platform coin with the amount as recorded, and the record keeps its label.
#[test]
fn a_fee_to_send_the_taker_fee_named_by_the_token_counts_toward_the_platform_coin() {
    let ctx = test_ctx();
    let (_, token) = iris_and_token(&ctx);
    let other = mock_other_coin();

    let swap = taker_swap(&ctx, &other, &token, taker_events("IRIS-NYAN", "IRIS", "IRIS-NYAN"));
    let fees = reserved_fees(&swap.locked_amount());
    assert_eq!(fees[0].1, Some(("IRIS".to_owned(), amount("0.003"))));
    assert_eq!(stored_taker_fee_coins_sending(), "IRIS-NYAN");
}

// ---------------------------------------------------------------------------
// Item 1: identifiers
// ---------------------------------------------------------------------------

#[test]
fn an_identifier_loads_as_stored_and_a_hash_in_upper_case_is_the_same_hash() {
    let lower: TransactionIdentifier = serde_json::from_value(identifier(1)).unwrap();
    let upper: TransactionIdentifier = serde_json::from_value(identifier_upper(1)).unwrap();
    assert_eq!(lower, upper);
    // It shows as stored: lower-case hex, and no member that a reference record does not carry.
    assert_eq!(serde_json::to_value(&lower).unwrap(), identifier(1));
    assert_eq!(serde_json::to_value(&upper).unwrap(), identifier(1));
}

#[test]
fn a_reference_record_keeps_its_identifiers_as_stored() {
    let ctx = test_ctx();
    let (_, token) = iris_and_token(&ctx);
    let other = mock_other_coin();
    let events = maker_events("IRIS-NYAN", "IRIS-NYAN");
    let saved = recorded_by_maker(maker_saved(events), &ctx);
    let shown = serde_json::to_value(&saved).unwrap();
    // The fee event carried its hash in upper case; the record shows the identifier in its stored (lower-case) form.
    assert_eq!(shown["events"][2]["event"]["data"], identifier(1));
    // And the swap loads from it.
    let _ = maker_swap(&ctx, &token, &other, maker_events("IRIS-NYAN", "IRIS-NYAN"));
}

// ---------------------------------------------------------------------------
// Item 2: the refund-failed event, and manual recovery
// ---------------------------------------------------------------------------

fn finished_maker_record() -> Vec<Json> {
    let mut events = maker_events("KMD", "KMD");
    events.extend([
        event(4, "MakerPaymentSent", Some(identifier(2))),
        event(
            5,
            "MakerPaymentWaitRefundStarted",
            Some(json!({ "wait_until": 1_563_759_539u64 })),
        ),
        event(6, "MakerPaymentRefundStarted", None),
        event(7, "MakerPaymentRefundFailed", Some(refund_failed_payload())),
        event(8, "Finished", None),
    ]);
    events
}

fn finished_taker_record() -> Vec<Json> {
    let mut events = taker_events("KMD", "KMD", "KMD");
    events.extend([
        event(3, "TakerFeeSent", Some(identifier(3))),
        event(3, "MakerPaymentReceived", Some(identifier(5))),
        event(3, "MakerPaymentWaitConfirmStarted", None),
        event(3, "MakerPaymentValidatedAndConfirmed", None),
        event(4, "TakerPaymentSent", Some(identifier(4))),
        event(
            5,
            "TakerPaymentWaitRefundStarted",
            Some(json!({ "wait_until": 1_563_751_737u64 })),
        ),
        event(6, "TakerPaymentRefundStarted", None),
        event(7, "TakerPaymentRefundFailed", Some(refund_failed_payload())),
        event(8, "Finished", None),
    ]);
    events
}

/// A chain that shows the payment as refunded by the chain itself: the spend search answers the empty placeholder.
fn mock_htlc_refunded_by_the_chain() -> MmCoinEnum {
    use coins::tendermint::CosmosTransaction;
    use coins::{ChainRefund, FoundSwapTxSpend};
    TestCoin::ticker.mock_safe(|_| MockResult::Return("KMD"));
    TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
    TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
        let placeholder = CosmosTransaction::refund_by_chain(ChainRefund {
            htlc_id: "AB12CD34".to_owned(),
            closed_block: 321,
        });
        MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Refunded(
            placeholder.into(),
        ))))))
    });
    TestCoin::check_if_my_payment_sent
        .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(None))));
    MmCoinEnum::Test(TestCoin::default())
}

#[test]
fn a_maker_record_ending_in_the_refund_failed_event_loads_and_recovery_answers_by_the_htlc_state() {
    let ctx = test_ctx();
    let coin = mock_htlc_refunded_by_the_chain();
    let swap = maker_swap(&ctx, &coin, &coin, finished_maker_record());
    let err = block_on(swap.recover_funds()).expect_err("the payment is already refunded");
    assert!(err.contains("Maker payment was already refunded"), "{err}");
}

#[test]
fn a_taker_record_ending_in_the_refund_failed_event_loads_and_recovery_answers_by_the_htlc_state() {
    let ctx = test_ctx();
    let coin = mock_htlc_refunded_by_the_chain();
    let swap = taker_swap(&ctx, &coin, &coin, finished_taker_record());
    let err = block_on(swap.recover_funds()).expect_err("the payment is already refunded");
    assert!(
        err.contains("Taker payment has been refunded already by the chain"),
        "{err}"
    );
}

// ---------------------------------------------------------------------------
// What `my_swap_status` shows of a token-labeled fee
// ---------------------------------------------------------------------------

#[test]
fn a_token_labeled_fee_is_shown_as_stored_only_when_the_token_has_the_platform_decimals() {
    // The shown copy truncates a fee at the decimals of the coin it names (CRD ch.51 display rule). A token-labeled
    // fee is platform-coin gas in the platform coin's decimals, so it is shown as stored when the token has at least
    // those decimals, and truncated when it has fewer. The stored record is the same in both cases.
    use super::display_amounts::DisplayDecimals;
    let platform_decimals = 6;
    let stored_fee = || {
        let mut events = maker_events("IRIS-NYAN", "IRIS-NYAN");
        events[0]["event"]["data"]["maker_payment_trade_fee"]["amount"] = json!("0.002512");
        maker_saved(events)
    };
    let shown_with = |token_decimals: u8| {
        let mut saved = stored_fee();
        let decimals =
            DisplayDecimals::from_pairs(&[("IRIS-NYAN", token_decimals), ("IRIS", platform_decimals), ("KMD", 8)]);
        if let super::maker_swap::MakerSwapEvent::Started(data) = &mut saved.events[0].event {
            data.round_for_display(&decimals);
            serde_json::to_value(data.maker_payment_trade_fee.as_ref().unwrap()).unwrap()["amount"].to_string()
        } else {
            panic!("the first event is the start event");
        }
    };
    assert_eq!(shown_with(6), r#""0.002512""#);
    assert_eq!(shown_with(8), r#""0.002512""#);
    assert_eq!(shown_with(2), r#""0""#);
}
