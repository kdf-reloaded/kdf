//! The order-time estimate of the fee to send a taker's payment. For a pair that this node's own decision runs as a
//! version-two swap, `buy`/`sell` and `trade_preimage` ask the paying coin's estimate for the whole taker funding, the
//! volume and the dex fee's total spend, as the first state of the version-two taker does. For a pair the decision
//! runs as legacy, and at the start of a legacy swap, they ask it for the volume alone, as before.
//!
//! The coins are UTXO coins over scripted native daemons. The taker coin `T` lists two unspent outputs: the first
//! covers the volume and the fee to send it but not the whole funding, so the funding needs a second input and its
//! estimate is higher than the one for the volume. A lock of another swap leaves a chosen part of the balance
//! available, so a check can be judged right at the amount it requires.

use super::*;
use crate::mm2::lp_swap::v2_start_read_reasons_tests::{Daemon, BLOCK_AND_SEND_FEE};
use crate::mm2::lp_swap::{reserve_v2_amount, LockedAmountV2Kind};
use coins::{MmCoin, TestCoin};
use common::block_on;
use mm2_core::mm_ctx::MmCtxBuilder;
use mocktopus::mocking::*;

/// The volume of every order of these tests, in the paying coin `T`.
const VOLUME: &str = "20";
/// The unspent outputs of `T`: the first covers the volume and the fee to send it, both cover the whole funding.
const TAKER_UNSPENTS: &[&str] = &["20.01", "30"];
/// The sum of [`TAKER_UNSPENTS`], the spendable balance of `T`.
const TAKER_BALANCE: &str = "50.01";
/// The unspent output of the receiving coin `M`.
const MAKER_UNSPENTS: &[&str] = &["100"];

fn volume() -> MmNumber { MmNumber::from(VOLUME) }

/// One smallest unit of a coin of eight decimals.
fn one_sat() -> MmNumber { MmNumber::from("0.00000001") }

/// A node of netid 8762 whose setting `use_trading_proto_v2` is `v2_setting`.
fn node(v2_setting: bool) -> MmArc {
    let dbdir = std::env::temp_dir().join(format!("kdf-v2-order-time-{}", Uuid::new_v4()));
    MmCtxBuilder::default()
        .with_conf(json!({
            "netid": 8762, "dbdir": dbdir.to_str().unwrap(), "use_trading_proto_v2": v2_setting,
        }))
        .with_secp256k1_key_pair(KeyPair::random_compressed())
        .into_mm_arc()
}

/// A node with the paying coin `T` and the receiving coin `M`, each over its own scripted daemon.
struct Pair {
    ctx: MmArc,
    paying: MmCoinEnum,
    other: MmCoinEnum,
    _daemons: [Daemon; 2],
}

fn pair(v2_setting: bool) -> Pair {
    let ctx = node(v2_setting);
    let taker_daemon = Daemon::start_listing(BLOCK_AND_SEND_FEE, TAKER_UNSPENTS);
    let maker_daemon = Daemon::start_listing(BLOCK_AND_SEND_FEE, MAKER_UNSPENTS);
    let paying = taker_daemon.coin(&ctx, "T", false);
    let other = maker_daemon.coin(&ctx, "M", false);
    Pair {
        ctx,
        paying,
        other,
        _daemons: [taker_daemon, maker_daemon],
    }
}

/// What the order check of `paying` requires besides the fee to send the payment: the volume, the dex fee and the
/// fee to send the dex fee.
fn required_besides_send_fee(paying: &MmCoinEnum, other_ticker: &str, stage: FeeApproxStage) -> MmNumber {
    let net_cfg = net_config_or_panic(8762);
    let dex_fee = dex_fee_amount_from_taker_coin(net_cfg, paying, other_ticker, &volume());
    let fee_to_send_dex_fee = block_on(paying.get_fee_to_send_taker_fee(dex_fee.to_decimal(), stage))
        .unwrap_or_else(|_| panic!("the estimate of the fee to send the dex fee fails"))
        .amount;
    &(&volume() + &dex_fee) + &fee_to_send_dex_fee
}

/// What the version-two taker funding of the order holds: the volume and the dex fee's total spend.
fn funding(paying: &MmCoinEnum, other_ticker: &str) -> MmNumber {
    let net_cfg = net_config_or_panic(8762);
    &volume() + &compute_dex_fee_v2_from_coin(net_cfg, &**paying, other_ticker, &volume()).total_spend_amount()
}

/// The coin's estimate of the fee to send a payment of `amount`.
fn send_fee(coin: &MmCoinEnum, amount: &MmNumber, stage: FeeApproxStage) -> MmNumber {
    block_on(coin.get_sender_trade_fee(TradePreimageValue::Exact(amount.to_decimal()), stage))
        .unwrap_or_else(|_| panic!("the send-fee estimate fails"))
        .amount
}

/// Locks, for another swap, the part of the balance of `T` above `available`.
fn leave_available(ctx: &MmArc, available: &MmNumber) {
    let lock = &MmNumber::from(TAKER_BALANCE) - available;
    reserve_v2_amount(ctx, Uuid::new_v4(), LockedAmountV2Kind::Volume, "T", lock);
}

/// The balance check of a `sell` of [`VOLUME`] of `paying`, with the arguments `buy`/`sell` pass.
fn order_check(ctx: &MmArc, paying: &MmCoinEnum, other: &MmCoinEnum) -> CheckBalanceResult<()> {
    block_on(check_balance_for_taker_swap(
        ctx,
        paying,
        other,
        volume(),
        None,
        None,
        FeeApproxStage::OrderIssue,
        ReadMode::Fresh,
    ))
}

/// Whether a balance check was refused for the balance of `T`.
fn refused_for_t(result: CheckBalanceResult<()>) -> bool {
    matches!(
        result.map_err(MmError::into_inner),
        Err(CheckBalanceError::NotSufficientBalance { ref coin, .. }) if coin == "T"
    )
}

/// The preview of a `sell` of [`VOLUME`] of `T` for `M`.
fn preview(pair: &Pair) -> TradePreimageRpcResult<TakerTradePreimage> {
    let req: TradePreimageRequest = json::from_value(json!({
        "base": "T", "rel": "M", "swap_method": "sell", "price": "1", "volume": VOLUME,
    }))
    .unwrap();
    block_on(taker_swap_trade_preimage(
        &pair.ctx,
        req,
        pair.paying.clone(),
        pair.other.clone(),
    ))
}

/// Whether a preview was refused for the balance of `T`.
fn preview_refused_for_t(result: TradePreimageRpcResult<TakerTradePreimage>) -> bool {
    matches!(
        result.map_err(MmError::into_inner),
        Err(TradePreimageRpcError::NotSufficientBalance { ref coin, .. }) if coin == "T"
    )
}

/// The estimates the tests compare, at `stage`: for the volume alone and for the whole funding.
fn estimates(stage: FeeApproxStage) -> (MmNumber, MmNumber) {
    let probe = pair(true);
    let volume_fee = send_fee(&probe.paying, &volume(), stage.clone());
    let funding_fee = send_fee(&probe.paying, &funding(&probe.paying, "M"), stage);
    assert!(
        funding_fee > volume_fee,
        "the estimate for the whole funding is not higher than the one for the volume"
    );
    (volume_fee, funding_fee)
}

/// Test 1, `buy`/`sell`: a version-two pair is checked with the send fee of the whole funding. A balance that covers
/// what the check required before, with the fee to send the volume, is refused; one that covers it with the fee to
/// send the whole funding passes.
#[test]
fn a_version_two_order_is_checked_with_the_send_fee_of_the_whole_funding() {
    let stage = FeeApproxStage::OrderIssue;
    let (volume_fee, funding_fee) = estimates(stage.clone());

    let short = pair(true);
    let besides = required_besides_send_fee(&short.paying, "M", stage.clone());
    leave_available(&short.ctx, &(&besides + &volume_fee));
    assert!(
        refused_for_t(order_check(&short.ctx, &short.paying, &short.other)),
        "a balance that covers the volume's send fee but not the funding's is not refused"
    );

    let enough = pair(true);
    leave_available(&enough.ctx, &(&besides + &funding_fee));
    assert!(
        order_check(&enough.ctx, &enough.paying, &enough.other).is_ok(),
        "a balance that covers the funding's send fee is refused"
    );
}

/// Test 1, `trade_preimage`: the preview of a version-two pair reports the send fee of the whole funding for the
/// paying coin and refuses a balance that covers only the volume's.
#[test]
fn a_version_two_preview_reports_and_checks_the_send_fee_of_the_whole_funding() {
    let stage = FeeApproxStage::TradePreimage;
    let (volume_fee, funding_fee) = estimates(stage.clone());

    let open = pair(true);
    let answer = preview(&open).unwrap_or_else(|_| panic!("the preview of a covered order fails"));
    assert!(answer.base_coin_fee.coin == "T", "the paying coin's fee is not in T");
    assert!(
        answer.base_coin_fee.amount == funding_fee,
        "the preview does not report the send fee of the whole funding"
    );

    let short = pair(true);
    let besides = required_besides_send_fee(&short.paying, "M", stage);
    leave_available(&short.ctx, &(&besides + &volume_fee));
    assert!(
        preview_refused_for_t(preview(&short)),
        "the preview does not refuse a balance that covers the volume's send fee but not the funding's"
    );
}

/// Test 3: for a version-two pair the preview and the `buy`/`sell` check use one estimate. The fee the preview reports
/// is the one at which each check turns: a balance that covers it passes both, one smallest unit less fails both.
#[test]
fn the_preview_and_the_order_check_of_a_version_two_pair_use_one_estimate() {
    let reported = preview(&pair(true))
        .unwrap_or_else(|_| panic!("the preview of a covered order fails"))
        .base_coin_fee
        .amount;

    for (short_by, case) in [(MmNumber::from(0), "covered"), (one_sat(), "one unit short")] {
        let for_preview = pair(true);
        let besides = required_besides_send_fee(&for_preview.paying, "M", FeeApproxStage::TradePreimage);
        leave_available(&for_preview.ctx, &(&(&besides + &reported) - &short_by));
        let preview_passes = preview(&for_preview).is_ok();

        let for_order = pair(true);
        let besides = required_besides_send_fee(&for_order.paying, "M", FeeApproxStage::OrderIssue);
        leave_available(&for_order.ctx, &(&(&besides + &reported) - &short_by));
        let order_passes = order_check(&for_order.ctx, &for_order.paying, &for_order.other).is_ok();

        let expected = short_by == MmNumber::from(0);
        assert!(
            preview_passes == expected,
            "{case}: the preview does not turn at its fee"
        );
        assert!(
            order_passes == expected,
            "{case}: the order check does not turn at the preview's fee"
        );
    }
}

/// Test 2, the setting off: the preview reports the send fee of the volume alone, and the `buy`/`sell` check passes a
/// balance that covers it and refuses one smallest unit less.
#[test]
fn with_the_setting_off_the_order_and_its_preview_ask_for_the_volume_alone() {
    let (volume_fee, _) = estimates(FeeApproxStage::TradePreimage);
    let answer = preview(&pair(false)).unwrap_or_else(|_| panic!("the preview of a covered order fails"));
    assert!(
        answer.base_coin_fee.amount == volume_fee,
        "the preview of a legacy pair does not report the send fee of the volume"
    );

    let stage = FeeApproxStage::OrderIssue;
    let (volume_fee, _) = estimates(stage.clone());
    let enough = pair(false);
    let besides = required_besides_send_fee(&enough.paying, "M", stage);
    leave_available(&enough.ctx, &(&besides + &volume_fee));
    assert!(
        order_check(&enough.ctx, &enough.paying, &enough.other).is_ok(),
        "a legacy order that covers the volume's send fee is refused"
    );

    let short = pair(false);
    leave_available(&short.ctx, &(&(&besides + &volume_fee) - &one_sat()));
    assert!(
        refused_for_t(order_check(&short.ctx, &short.paying, &short.other)),
        "a legacy order one unit short of the volume's send fee is not refused"
    );
}

/// Test 2, a pair the local decision runs as legacy with the setting on: a UTXO coin paid for a coin that is not a
/// UTXO coin. The `buy`/`sell` check passes a balance that covers the send fee of the volume and refuses one smallest
/// unit less.
#[test]
fn a_legacy_pair_on_a_version_two_node_asks_for_the_volume_alone() {
    TestCoin::get_receiver_trade_fee.mock_safe(|_, _| {
        let fee = TradeFee {
            coin: "TEST".to_owned(),
            amount: MmNumber::from("0.001"),
            paid_from_trading_vol: true,
        };
        MockResult::Return(Box::new(futures01::future::ok(fee)))
    });
    let stage = FeeApproxStage::OrderIssue;
    let (volume_fee, _) = estimates(stage.clone());
    let legacy = pair(true);
    let other = MmCoinEnum::Test(TestCoin::new("TEST"));
    assert!(
        new_order_swap_version(&legacy.ctx, &legacy.paying, &other).version != TPU_SWAP_VERSION,
        "the pair is not a legacy pair for the local decision"
    );
    let besides = required_besides_send_fee(&legacy.paying, "TEST", stage);
    leave_available(&legacy.ctx, &(&besides + &volume_fee));
    assert!(
        order_check(&legacy.ctx, &legacy.paying, &other).is_ok(),
        "a legacy pair that covers the volume's send fee is refused"
    );

    let short = pair(true);
    leave_available(&short.ctx, &(&(&besides + &volume_fee) - &one_sat()));
    assert!(
        refused_for_t(order_check(&short.ctx, &short.paying, &other)),
        "a legacy pair one unit short of the volume's send fee is not refused"
    );
}

/// Test 2, the legacy swap start: on a node whose local decision runs the pair as version two, a swap that runs the
/// legacy machine estimates the fee to send its payment for the volume alone, and its `Started` event carries that
/// estimate.
#[test]
fn the_legacy_swap_start_asks_for_the_volume_alone_on_a_version_two_node() {
    let (volume_fee, funding_fee) = estimates(FeeApproxStage::StartSwap);
    let legacy = pair(true);
    assert!(
        new_order_swap_version(&legacy.ctx, &legacy.paying, &legacy.other).version == TPU_SWAP_VERSION,
        "the pair is not a version-two pair for the local decision"
    );
    let swap = TakerSwap::new(
        legacy.ctx.clone(),
        H256Json::default().0.into(),
        volume(),
        volume(),
        *legacy.ctx.secp256k1_key_pair(),
        Uuid::new_v4(),
        None,
        SwapConfirmationsSettings {
            maker_coin_confs: 1,
            maker_coin_nota: false,
            taker_coin_confs: 1,
            taker_coin_nota: false,
        },
        legacy.other.clone(),
        legacy.paying.clone(),
        7800,
        None,
    );
    let (_, events) = block_on(swap.start()).unwrap_or_else(|_| panic!("the legacy start fails"));
    let stored_fee = match events.as_slice() {
        [TakerSwapEvent::Started(data)] => data.taker_payment_trade_fee.clone(),
        _ => panic!("the legacy start does not end in the one event Started"),
    };
    let Some(stored_fee) = stored_fee.map(TradeFee::from) else {
        panic!("the Started event carries no send fee");
    };
    assert!(stored_fee.coin == "T", "the send fee is not in T");
    assert!(
        stored_fee.amount == volume_fee,
        "the legacy start does not estimate for the volume"
    );
    assert!(
        stored_fee.amount != funding_fee,
        "the legacy start estimates for the whole funding"
    );
}
