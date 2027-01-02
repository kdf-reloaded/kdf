//! CRD ch.57, status note of 2026-12-27 after R57.2.7, row T17: the order loop's re-check of an own maker order that
//! is missing from the local order book takes its balance and allowance reads through the cache (CRD ch.35, status
//! note of 2026-12-27 after T35.69, item 4) and its fee readings through one request scope per pass, which reuses the
//! node's fee reading across passes within its lifetime. A loopback node plays the chain of the token; the passes are
//! run by hand.
//!
//! CRD ch.35, status note of 2026-12-31 after T35.75 (a maintainer decision), rows T35.76 to T35.78: an order that
//! stays missing is read at most once per window, the bot's refresh pass is one request, and the counts of one
//! simulated hour of a BNB-like maker.

use super::tendermint_saved_orders::{add_maker, announceable, Restart};
use super::*;
use crate::mm2::lp_ordermatch::lp_bot::{refresh_bot_orders, SimpleMakerBotRegistry};
use crate::mm2::lp_swap::evm_read_cache_tests::{allowance_of, balance_of, evm_coins_conf, register_evm_coins,
                                                sell_check, EvmNode, ETH_BALANCE, JST};
use coins::CoinsContext;
use common::request_caller::{with_caller, RequestCaller};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// A node with one own maker order of `JST` for `ETH`, kept out of the local order book, whose coins have the
/// members of `extra` in their coins-file entries.
fn node_with_a_missing_token_order(extra: Json) -> (Restart, EvmNode, Uuid) {
    node_with_a_missing_token_order_of(extra.clone(), extra)
}

/// [`node_with_a_missing_token_order`] with the members `eth_extra` in the entry of `ETH` and `jst_extra` in that of
/// `JST`.
fn node_with_a_missing_token_order_of(eth_extra: Json, jst_extra: Json) -> (Restart, EvmNode, Uuid) {
    let evm = EvmNode::start();
    let node = Restart::with_conf(json::json!({
        "netid": mm2_net_config::SUPPORTED_NETIDS[0],
        "coins": evm_coins_conf(eth_extra, jst_extra),
    }));
    register_evm_coins(&node.ctx, &evm);
    let order = announceable("JST", "ETH");
    add_maker(&node, &order);
    (node, evm, order.uuid)
}

/// Runs `passes` passes of the order loop's re-check, `step_ms` apart from now on, taking the order out of the order
/// book after each, so that it is missing again in the next one.
fn run_passes(node: &Restart, uuid: Uuid, passes: usize, step_ms: u64) {
    let start = now_ms();
    for pass in 0..passes as u64 {
        pass_at(node, uuid, start + pass * step_ms);
    }
}

/// One pass of the order loop's re-check at `now`, in milliseconds, after which the order is taken out of the order
/// book again.
fn pass_at(node: &Restart, uuid: Uuid, now: u64) {
    let octx = node.octx();
    block_on(reconcile_missing_own_maker_orders_at(&node.ctx, &octx, now));
    hide_my_order(&node.ctx, uuid);
    octx.wait_trie_ops_flushed();
}

#[test]
fn t57_17_twenty_passes_within_one_lifetime_read_each_input_at_most_once() {
    let (node, evm, uuid) = node_with_a_missing_token_order(json::json!({ "fee_estimate_cache_secs": 600 }));
    // The order loop's pace: 0.777 s apart.
    run_passes(&node, uuid, 20, 777);
    let state = &evm.state;
    assert!(
        state.count(&balance_of(JST)) >= 1,
        "the re-check read the token balance"
    );
    for label in [
        ETH_BALANCE.to_owned(),
        allowance_of(JST),
        balance_of(JST),
        "eth_gasPrice".to_owned(),
    ] {
        assert!(state.count(&label) <= 1, "{label}: {}", state.count(&label));
    }
}

/// The control of the test above: with both caches off, each pass reads again, so the order stayed missing in every
/// pass and the counts above come from the caches. The passes are one window of CRD ch.35, status note of 2026-12-31
/// after T35.75, apart, so that each of them reads.
#[test]
fn t57_17_with_the_caches_off_each_pass_reads_again() {
    let (node, evm, uuid) = node_with_a_missing_token_order(json::json!({
        "fee_estimate_cache_secs": 0,
        "balance_cache_secs": 0,
    }));
    run_passes(&node, uuid, 20, MISSING_ORDER_READ_WINDOW_MS);
    let state = &evm.state;
    for label in [allowance_of(JST), balance_of(JST), "eth_gasPrice".to_owned()] {
        assert!(state.count(&label) >= 20, "{label}: {}", state.count(&label));
    }
}

// ---- CRD ch.35, status note of 2026-12-31 after T35.75 -------------------------------------------------------------

/// The caches off, so that each read of the order reaches the node.
fn caches_off() -> Json { json::json!({ "fee_estimate_cache_secs": 0, "balance_cache_secs": 0 }) }

/// T35.76: an order that stays missing is read at once, then once per window of 15 seconds.
#[test]
fn t35_76_a_missing_order_is_read_at_once_and_then_once_per_window() {
    let (node, evm, uuid) = node_with_a_missing_token_order(caches_off());
    let reads = || evm.state.count(&balance_of(JST));
    let start = now_ms();
    pass_at(&node, uuid, start);
    assert_eq!(reads(), 1, "read at once");
    for pass in 1..20u64 {
        pass_at(&node, uuid, start + pass * 777);
    }
    assert_eq!(reads(), 1, "the passes within the window make no read");
    pass_at(&node, uuid, start + MISSING_ORDER_READ_WINDOW_MS);
    assert_eq!(reads(), 2, "read again once the window has passed");
    // A clock that steps back counts as the window having passed.
    pass_at(&node, uuid, start + 1_000);
    assert_eq!(reads(), 3);
}

/// T35.76: an order that the order book held in a pass is read at once when it goes missing again.
#[test]
fn t35_76_an_order_found_in_the_order_book_is_read_at_once_when_it_goes_missing_again() {
    let (node, evm, uuid) = node_with_a_missing_token_order(caches_off());
    let reads = || evm.state.count(&balance_of(JST));
    let octx = node.octx();
    let start = now_ms();
    pass_at(&node, uuid, start);
    assert_eq!(reads(), 1);
    // This pass reads and announces the order, and the order stays in the order book for the next pass.
    block_on(reconcile_missing_own_maker_orders_at(
        &node.ctx,
        &octx,
        start + MISSING_ORDER_READ_WINDOW_MS,
    ));
    octx.wait_trie_ops_flushed();
    assert_eq!(reads(), 2);
    pass_at(&node, uuid, start + MISSING_ORDER_READ_WINDOW_MS + 1_000);
    assert_eq!(reads(), 2, "not missing in this pass");
    pass_at(&node, uuid, start + MISSING_ORDER_READ_WINDOW_MS + 2_000);
    assert_eq!(reads(), 3, "missing again: read at once");
}

/// T35.76: the passes within the window still make the checks that need no read, and an order such a check held back
/// is read at once when it is no longer held back.
#[test]
fn t35_76_an_order_a_check_without_a_read_held_back_is_read_at_once_after_it() {
    let (node, evm, uuid) = node_with_a_missing_token_order(caches_off());
    let reads = || evm.state.count(&balance_of(JST));
    let octx = node.octx();
    let start = now_ms();
    pass_at(&node, uuid, start);
    assert_eq!(reads(), 1);
    // Held back as untradable within the window: no read.
    octx.set_kept_untradable(uuid, true);
    pass_at(&node, uuid, start + 1_000);
    assert_eq!(reads(), 1);
    octx.set_kept_untradable(uuid, false);
    pass_at(&node, uuid, start + 2_000);
    assert_eq!(reads(), 2, "no longer held back: read at once");
    pass_at(&node, uuid, start + 3_000);
    assert_eq!(reads(), 2, "and windowed again");
}

/// The bot's configuration of the pairs `JST/ETH` and `JST2/ETH`, and prices of 1 for the three coins.
fn bot_inputs() -> (
    SimpleMakerBotRegistry,
    crate::mm2::lp_ordermatch::lp_bot::TickerInfosRegistry,
) {
    use crate::mm2::lp_ordermatch::price_service::{parse_price_document, registry_from_table,
                                                   stub_server::price_document};
    let pair = |base: &str| {
        let cfg = json::json!({"base": base, "rel": "ETH", "spread": "1.01", "enable": true, "max": true,
                               "price_elapsed_validity": 1.0e9});
        (format!("{base}/ETH"), json::from_value(cfg).unwrap())
    };
    let cfg: SimpleMakerBotRegistry = [pair("JST"), pair("JST2")].into_iter().collect();
    let now = now_ms() / 1000;
    let document = price_document(&[
        ("ETH", "1", "binance", now),
        ("JST", "1", "binance", now),
        ("JST2", "1", "binance", now),
    ]);
    (cfg, registry_from_table(parse_price_document(&document).unwrap()))
}

/// One refresh pass of the bot over its two pairs.
fn bot_pass(node: &Restart) {
    let (cfg, rates) = bot_inputs();
    block_on(refresh_bot_orders(&node.ctx, cfg, rates));
}

/// T35.77: the bot's refresh pass is one order-posting request: its two `update_maker_order` calls resolve the gas
/// price of their chain once, also with `fee_estimate_cache_secs` 0, where two separate updates resolve it twice.
#[test]
fn t35_77_the_bots_refresh_pass_resolves_the_gas_price_of_a_chain_once() {
    let (node, evm, uuid) = node_with_a_missing_token_order(json::json!({ "fee_estimate_cache_secs": 0 }));
    let second = announceable("JST2", "ETH");
    add_maker(&node, &second);
    evm.state.clear();
    bot_pass(&node);
    let octx = node.octx();
    let first_kept = octx.maker_orders_ctx.lock().get_order(&uuid).is_some();
    assert!(first_kept, "the bot updated the first order and did not cancel it");
    let second_kept = octx.maker_orders_ctx.lock().get_order(&second.uuid).is_some();
    assert!(second_kept, "the bot updated the second order and did not cancel it");
    assert!(
        evm.state.count(&balance_of(JST)) >= 1,
        "the bot read the order's balance"
    );
    assert_eq!(evm.state.count("eth_gasPrice"), 1);
    // The control: two separate updates as the bot makes them, with `max`, are two requests.
    evm.state.clear();
    for order in [uuid, second.uuid] {
        let req = json::from_value(json::json!({ "uuid": order, "new_price": "1.02", "max": true })).unwrap();
        block_on(update_maker_order(&node.ctx, req)).unwrap();
    }
    assert_eq!(evm.state.count("eth_gasPrice"), 2);
}

// ---- CRD ch.42, status note of 2026-12-31 after R42.3.2 -------------------------------------------------------------

/// The uuids of the own maker orders of `base` for `rel`.
fn own_orders_of(octx: &OrdermatchContext, base: &str, rel: &str) -> Vec<Uuid> {
    let orders: Vec<_> = {
        let maker_orders = octx.maker_orders_ctx.lock();
        maker_orders
            .keys()
            .into_iter()
            .filter_map(|uuid| maker_orders.get_order(&uuid))
            .collect()
    };
    orders
        .into_iter()
        .filter_map(|order| {
            let order = block_on(order.lock());
            (order.base == base && order.rel == rel).then_some(order.uuid)
        })
        .collect()
}

/// T42.3.3: the order loop's re-check changes the bot's order between the checks of the bot's update and its write;
/// the update is made again against the changed order. The bot's order keeps its uuid and gets the bot's price, and it
/// is neither cancelled nor placed again. The re-check runs exactly there, by the update's test step, not by timing.
#[test]
fn t42_3_3_a_bot_update_that_finds_its_order_changed_by_the_recheck_updates_the_same_order() {
    let (node, evm, uuid) = node_with_a_missing_token_order(caches_off());
    // The order offers 10 JST and the wallet holds 5, so the re-check lowers the order's volume when it reads it.
    evm.state.set_token(JST, 5);
    let octx = node.octx();
    let before = block_on(octx.maker_orders_ctx.lock().get_order(&uuid).unwrap().lock()).clone();
    let ran = Arc::new(AtomicBool::new(false));
    let (ctx, recheck_octx, recheck_ran) = (node.ctx.clone(), octx.clone(), ran.clone());
    update_hooks::after_checks_of(
        uuid,
        Box::new(move || {
            Box::pin(async move {
                reconcile_missing_own_maker_orders(&ctx, &recheck_octx).await;
                recheck_ran.store(true, Ordering::SeqCst);
            })
        }),
    );
    bot_pass(&node);
    assert!(ran.load(Ordering::SeqCst), "the re-check ran inside the bot's update");
    assert_eq!(
        own_orders_of(&octx, "JST", "ETH"),
        vec![uuid],
        "the same order, not a new one"
    );
    let after = block_on(octx.maker_orders_ctx.lock().get_order(&uuid).unwrap().lock()).clone();
    assert_ne!(after.price, before.price, "the bot's price was applied");
    assert!(after.max_base_vol <= MmNumber::from(5), "the volume the wallet holds");
}

/// Counts of requests: by node set (the coin whose node set sent them), then by caller, then by method.
type CallCounts =
    std::collections::BTreeMap<String, std::collections::BTreeMap<String, std::collections::BTreeMap<String, u64>>>;

/// The counts of `node_status` of the three coins. The coins of this fixture are built one by one, as the legacy
/// `enable` builds a token: each has a node set of its own, which counts the requests the coin sends, while the
/// gas-price reading and the read cache are shared under the platform's ticker.
fn counts_by_node_set(ctx: &MmArc) -> CallCounts {
    let mut counts = CallCounts::default();
    for coin in ["ETH", "JST", "JST2"] {
        let req = json::from_value(json::json!({ "coin": coin })).unwrap();
        let status = block_on(coins::rpc_command::node_status::node_status_rpc(ctx.clone(), req)).unwrap();
        let status = json::to_value(&status).unwrap();
        let by_caller = counts.entry(coin.to_owned()).or_default();
        for (caller, totals) in status["calls_by_caller"].as_object().unwrap() {
            let by_method = by_caller.entry(caller.clone()).or_default();
            for (method, count) in totals["by_method"].as_object().unwrap() {
                *by_method.entry(method.clone()).or_default() += count.as_u64().unwrap();
            }
        }
    }
    counts
}

/// T35.78: one simulated hour of a BNB-like maker: blocks of 0.45 s, legacy transactions only, a fee history without a
/// base fee and with rewards that jump, a stable gas price of 0.05 gwei, one token order with no allowance that stays
/// missing, the order loop's re-check every 2 s and a bot pass every 30 s. The counts of `node_status` stay within the bounds below
/// (CRD ch.35, status note of 2026-12-31 after T35.75, and the notes it names).
#[test]
fn t35_78_an_hour_of_a_bnb_like_maker_stays_within_the_bounds() {
    let methods = bnb_like_hour(GasPrices::Bnb, false).by_method;
    let total: u64 = methods.values().sum();
    let count = |method: &str| methods.get(method).copied().unwrap_or(0);
    assert_eq!(count("eth_feeHistory"), 0);
    for (method, bound) in [
        ("eth_gasPrice", 100),
        ("eth_estimateGas", 80),
        ("eth_call", 600),
        ("eth_getBalance", 100),
    ] {
        assert!(count(method) <= bound, "{method}: {} above {bound}", count(method));
    }
    assert!(total <= 900, "{total}");
}

/// T35.78, the variant whose gas price wanders by 1 percent between answers (CRD ch.38, status note of 2026-12-31
/// after R38.6.6k, item 4): within the band the lifetime grows as for a stable price, so the gas price is resolved
/// no more often than in the hour above.
#[test]
fn t35_78_an_hour_with_a_gas_price_that_wanders_by_one_percent_stays_within_the_bound_of_a_stable_one() {
    let methods = bnb_like_hour(GasPrices::WanderByOnePercent, false).by_method;
    let count = |method: &str| methods.get(method).copied().unwrap_or(0);
    assert_eq!(count("eth_feeHistory"), 0);
    assert!(count("eth_gasPrice") <= 100, "eth_gasPrice: {}", count("eth_gasPrice"));
}

/// T35.78, the variant with the check of a `sell` with each bot pass (CRD ch.57, status note of 2026-12-31 after
/// R57.5.3b, item 6): the taker-fee send is estimated at most once per balance lifetime. The `approve` estimate of
/// each `sell` check, whose reads are fresh (decision D9), stays live and asks every fee source: one `eth_feeHistory`
/// per check.
#[test]
fn t35_78_an_hour_with_a_sell_check_every_30_seconds_stays_within_the_bounds() {
    let methods = bnb_like_hour(GasPrices::Bnb, true).by_method;
    let count = |method: &str| methods.get(method).copied().unwrap_or(0);
    for (method, bound) in [
        ("eth_feeHistory", 120),
        ("eth_gasPrice", 300),
        ("eth_estimateGas", 260),
        ("eth_getBalance", 320),
    ] {
        assert!(count(method) <= bound, "{method}: {} above {bound}", count(method));
    }
}

/// T35.78, the variant of a token on its own node set on an Arbitrum-like chain (CRD ch.38, status note of 2026-12-31
/// after R38.6.6k, and ch.57, status note of 2026-12-31 after R57.5.3b): blocks of 0.25 s and a base fee that moves with
/// every block, so the legacy gas price, the higher of `eth_gasPrice` and the base fee raised by 13 percent, differs at
/// every reading and its lifetime stays at the start value; a `sell` is checked with each bot pass.
/// - The gas-price reading, shared under the platform's ticker, misses at most once per 15 seconds: the resolutions
///   that price no estimate stay within 3600 / 15 plus a margin.
/// - Each request counts on the node set of the coin that sent it: the estimates are the token's, so they count on the
///   token's node set and none on the platform's.
/// - The approve and DEX-fee estimates of the token stay within one per balance lifetime each, plus the live approve
///   estimate of each `sell` check.
#[test]
fn t35_78_an_hour_of_a_token_on_its_own_node_set_with_a_moving_base_fee_stays_within_the_bounds() {
    let hour = bnb_like_hour(GasPrices::MovingBaseFee, true);
    let count = |method: &str| hour.by_method.get(method).copied().unwrap_or(0);
    let on = |set: &str, method: &str| {
        hour.by_node_set
            .get(set)
            .and_then(|methods| methods.get(method))
            .copied()
            .unwrap_or(0)
    };
    // Every resolution sends one `eth_gasPrice`; one per estimate prices it, the others are misses of the shared
    // reading.
    let shared_misses = count("eth_gasPrice") - count("eth_estimateGas");
    assert!(shared_misses <= 260, "misses of the shared reading: {shared_misses}");
    assert_eq!(
        on("ETH", "eth_estimateGas"),
        0,
        "the platform's node set sends no estimate of the token"
    );
    assert!(
        on("JST", "eth_estimateGas") >= 1,
        "the token's node set sends its estimates"
    );
    assert!(
        count("eth_estimateGas") <= 260,
        "eth_estimateGas: {}",
        count("eth_estimateGas")
    );
    assert!(
        count("eth_feeHistory") <= 600,
        "eth_feeHistory: {}",
        count("eth_feeHistory")
    );
}

/// T35.78, the L2-like variants (CRD ch.38, status note of 2026-12-31 after R38.6.6k, items 1, 4 and 5): blocks of
/// 0.25 s, the policy `Medium`, a token with an allowance, and the bot's pass run at the same time as the re-check.
/// With a base fee near zero that moves within the band's floor, the shared reading grows its lifetime and is fetched
/// rarely; with a base fee that moves outside the band it is fetched at most once per 15 seconds.
#[test]
fn t35_78_an_hour_of_an_l2_like_chain_stays_within_the_bounds() {
    for (prices, bound) in [(GasPrices::L2NearZeroBaseFee, 60), (GasPrices::L2MovingBaseFee, 260)] {
        let hour = bnb_like_hour(prices, false);
        let name = prices.name();
        let count = |method: &str| hour.by_method.get(method).copied().unwrap_or(0);
        assert!(
            count("eth_gasPrice") <= bound,
            "{name}: eth_gasPrice {}",
            count("eth_gasPrice")
        );
        assert!(
            count("eth_feeHistory") <= bound,
            "{name}: eth_feeHistory {}",
            count("eth_feeHistory")
        );
        assert_eq!(count("eth_estimateGas"), 0, "{name}: the allowance needs no approve");
    }
}

/// The uuid of an own maker order of `base` for `rel`, if there is one.
fn own_order_of(octx: &OrdermatchContext, base: &str, rel: &str) -> Option<Uuid> {
    own_orders_of(octx, base, rel).into_iter().next()
}

/// How the loopback node's gas price changes between answers.
#[derive(Clone, Copy, Debug)]
enum GasPrices {
    /// As the BNB nodes answer: a stable 0.05 gwei; the fee history's rewards jump from block to block.
    Bnb,
    /// 1.01, 0.99 and 1 gwei in turn.
    WanderByOnePercent,
    /// An Arbitrum-like chain: blocks of 0.25 s, EIP-1559 transactions, a stable `eth_gasPrice` of 0.01 gwei and a
    /// base fee that differs at every answer, from 0.0100 to 0.0115 gwei, by more than the band of 2 percent.
    MovingBaseFee,
    /// An L2-like chain: blocks of 0.25 s, EIP-1559 transactions under the swap gas-fee policy `Medium`, a token
    /// with an allowance, an `eth_gasPrice` of 0.001 gwei and a base fee near zero, from 2.9 to 3.2 million wei,
    /// that moves by at most 300,000 wei between answers: well within the band's floor of 1,000,000 wei.
    L2NearZeroBaseFee,
    /// As [`GasPrices::L2NearZeroBaseFee`], with a base fee of about 0.05 gwei that moves by 4 to 7 percent between
    /// answers: above the floor and outside the band.
    L2MovingBaseFee,
}

impl GasPrices {
    /// Whether the drive runs the bot's pass and the order loop's re-check at the same time, as a node does, so that
    /// two order-time requests can miss the shared gas-price reading together.
    fn concurrent(self) -> bool { matches!(self, GasPrices::L2NearZeroBaseFee | GasPrices::L2MovingBaseFee) }

    /// The fixed name of the case, for the texts of the assertions and the printed counts.
    fn name(self) -> &'static str {
        match self {
            GasPrices::Bnb => "BNB-like",
            GasPrices::WanderByOnePercent => "wandering by 1 percent",
            GasPrices::MovingBaseFee => "Arbitrum-like",
            GasPrices::L2NearZeroBaseFee => "L2, base fee near zero",
            GasPrices::L2MovingBaseFee => "L2, moving base fee",
        }
    }
}

/// The counts of one simulated hour.
struct HourCounts {
    /// Summed over the node sets and callers, by method.
    by_method: std::collections::BTreeMap<String, u64>,
    /// Summed over the callers, by node set and method.
    by_node_set: std::collections::BTreeMap<String, std::collections::BTreeMap<String, u64>>,
}

/// The hour of [`t35_78_an_hour_of_a_bnb_like_maker_stays_within_the_bounds`] with the gas prices `prices`, and with
/// the check of a `sell` of JST for ETH with each bot pass when `sells`: the requests of every caller, by method. The
/// counts by caller and method are printed.
fn bnb_like_hour(prices: GasPrices, sells: bool) -> HourCounts {
    let name = prices.name();
    // The chain's members are those of the platform's entry; the token takes them from there.
    let platform = match prices {
        GasPrices::Bnb | GasPrices::WanderByOnePercent => json::json!({ "avg_blocktime": 0.45, "max_eth_tx_type": 0 }),
        GasPrices::MovingBaseFee => json::json!({ "avg_blocktime": 0.25, "max_eth_tx_type": 2 }),
        GasPrices::L2NearZeroBaseFee | GasPrices::L2MovingBaseFee => {
            json::json!({ "avg_blocktime": 0.25, "max_eth_tx_type": 2, "swap_gas_fee_policy": "Medium" })
        },
    };
    let (mut node, evm, uuid) = node_with_a_missing_token_order_of(platform, json::json!({}));
    if !prices.concurrent() {
        evm.state.set_allowance(JST, 0);
    }
    *evm.state.base_fee_wei.lock().unwrap() = Some(0);
    match prices {
        GasPrices::Bnb => {
            *evm.state.gas_price_wei.lock().unwrap() = Some(50_000_000);
            *evm.state.rewards_wei.lock().unwrap() = vec![50_000_000, 53_000_000, 60_000_000, 71_070_000, 75_000_000];
        },
        GasPrices::WanderByOnePercent => evm.state.gas_price_wanders.store(true, Ordering::SeqCst),
        GasPrices::MovingBaseFee => {
            *evm.state.gas_price_wei.lock().unwrap() = Some(10_000_000);
            *evm.state.base_fees_wei.lock().unwrap() = vec![10_000_000, 10_900_000, 10_200_000, 11_500_000, 10_600_000];
        },
        GasPrices::L2NearZeroBaseFee => {
            *evm.state.gas_price_wei.lock().unwrap() = Some(1_000_000);
            *evm.state.base_fees_wei.lock().unwrap() = vec![3_000_000, 3_200_000, 2_900_000, 3_100_000, 3_050_000];
        },
        GasPrices::L2MovingBaseFee => {
            *evm.state.gas_price_wei.lock().unwrap() = Some(1_000_000);
            *evm.state.base_fees_wei.lock().unwrap() = vec![50_000_000, 53_000_000, 50_500_000, 54_000_000, 51_000_000];
        },
    }
    let start = now_ms();
    let clock = Arc::new(AtomicU64::new(start));
    let test_clock = clock.clone();
    CoinsContext::from_ctx(&node.ctx)
        .unwrap()
        .use_test_clock(Arc::new(move || test_clock.load(Ordering::SeqCst)));
    let before = counts_by_node_set(&node.ctx);
    let octx = node.octx();
    let (mut uuid, mut replaced) = (uuid, 0);
    const PASS_MS: u64 = 2_000;
    const BOT_EVERY: u64 = 15;
    for pass in 0..(3_600_000 / PASS_MS) {
        let now = start + pass * PASS_MS;
        clock.store(now, Ordering::SeqCst);
        let recheck = with_caller(
            RequestCaller::OrderCheck,
            reconcile_missing_own_maker_orders_at(&node.ctx, &octx, now),
        );
        if pass % BOT_EVERY == 0 {
            let (cfg, rates) = bot_inputs();
            let bot = refresh_bot_orders(&node.ctx, cfg, rates);
            if prices.concurrent() {
                block_on(futures::future::join(bot, recheck));
            } else {
                block_on(bot);
                if sells {
                    assert!(sell_check(&node.ctx, "JST", "ETH"), "the sell check passed");
                }
                block_on(recheck);
            }
        } else {
            block_on(recheck);
        }
        // Should the bot place its order again in the concurrent drive (CRD ch.42, status note of 2026-12-31 after
        // R42.3.2, item 3: an update that fails for another cause than a changed order), the drive follows the bot's
        // current order.
        if prices.concurrent() && octx.maker_orders_ctx.lock().get_order(&uuid).is_none() {
            uuid = own_order_of(&octx, "JST", "ETH").expect("the bot placed its order again");
            replaced += 1;
        }
        hide_my_order(&node.ctx, uuid);
        octx.wait_trie_ops_flushed();
        node.published();
    }
    println!("T35.78 {name} sells={sells} the bot placed its order again {replaced} times");
    assert!(
        octx.maker_orders_ctx.lock().get_order(&uuid).is_some(),
        "the order stayed for the hour"
    );
    let after = counts_by_node_set(&node.ctx);
    let mut hour = HourCounts {
        by_method: Default::default(),
        by_node_set: Default::default(),
    };
    for (set, by_caller) in &after {
        for (caller, by_method) in by_caller {
            for (method, count) in by_method {
                let earlier = before
                    .get(set)
                    .and_then(|callers| callers.get(caller))
                    .and_then(|methods| methods.get(method))
                    .copied()
                    .unwrap_or(0);
                let count = count - earlier;
                if count > 0 {
                    println!("T35.78 {name} sells={sells} {set} {caller} {method} {count}");
                    *hour.by_method.entry(method.clone()).or_default() += count;
                    *hour
                        .by_node_set
                        .entry(set.clone())
                        .or_default()
                        .entry(method.clone())
                        .or_default() += count;
                }
            }
        }
    }
    let total: u64 = hour.by_method.values().sum();
    println!(
        "T35.78 {name} sells={sells} total {total} {:?} by node set {:?}",
        hour.by_method, hour.by_node_set
    );
    hour
}
