//! CRD ch.35, status note of 2027-01-01 after T35.78 (a maintainer decision of 2027-01-01), rows T35.87 and T35.89:
//! the one balance watch of an EVM platform, and the counts of one simulated hour of a maker with two orders on a
//! platform with three tokens, with and without a Multicall3 group, and with a failing inner call; row T35.91: the wake
//! of the watch by a fresh read. A loopback node plays the chain; the passes are run by hand on a clock the test
//! holds.

use super::tendermint_saved_orders::{add_maker, announceable, Restart};
use super::*;
use crate::mm2::lp_ordermatch::maker_balance_watch::{evm_platform_of, poll_maker_balance, poll_platform_balances,
                                                     run_platform_balance_watch};
use crate::mm2::lp_swap::evm_read_cache_tests::{balance_of, build_evm_coin, evm_coins_conf, register_evm_coins,
                                                EvmNode, AGGREGATE3, ETH_BALANCE, JST, JST2, JST3, MULTICALL3};
use coins::CoinsContext;
use common::request_caller::{with_caller, RequestCaller};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// The coins file of the chain with a third token `JST3`; `eth_extra` is added to the entry of `ETH`.
fn coins_conf(eth_extra: Json) -> Json {
    let mut coins = evm_coins_conf(eth_extra, json::json!({}));
    coins
        .as_array_mut()
        .unwrap()
        .push(json::json!({"coin": "JST3", "mm2": 1, "decimals": 18,
        "protocol": {"type": "ERC20", "protocol_data": {"platform": "ETH",
            "contract_address": coins::eth::checksum_address(JST3)}}}));
    coins
}

/// A node with the four coins of the chain registered and one maker order of `JST` and one of `JST2`, both for `ETH`.
fn maker_node(eth_extra: Json) -> (Restart, EvmNode, [Uuid; 2]) {
    let evm = EvmNode::start();
    let node = Restart::with_conf(json::json!({
        "netid": mm2_net_config::SUPPORTED_NETIDS[0],
        "coins": coins_conf(eth_extra),
    }));
    register_evm_coins(&node.ctx, &evm);
    let jst3 = build_evm_coin(&node.ctx, &evm, "JST3");
    let coins_ctx = CoinsContext::from_ctx(&node.ctx).unwrap();
    block_on(coins_ctx.add_token("ETH", jst3)).unwrap();
    evm.state.set_token(JST3, 11);
    evm.state.set_allowance(JST3, 1000);
    let orders = [announceable("JST", "ETH"), announceable("JST2", "ETH")];
    for order in &orders {
        add_maker(&node, order);
    }
    evm.state.clear();
    (node, evm, [orders[0].uuid, orders[1].uuid])
}

fn grouped() -> Json { json::json!({ "multicall3_address": MULTICALL3, "avg_blocktime": 0.45 }) }

/// Puts the node's caches on a clock the test holds, starting now.
fn test_clock(node: &Restart) -> Arc<AtomicU64> {
    let clock = Arc::new(AtomicU64::new(now_ms()));
    let test_clock = clock.clone();
    CoinsContext::from_ctx(&node.ctx)
        .unwrap()
        .use_test_clock(Arc::new(move || test_clock.load(Ordering::SeqCst)));
    clock
}

fn poll(node: &Restart, generation: u64) -> bool {
    block_on(with_caller(
        RequestCaller::BalanceWatch,
        poll_platform_balances(&node.ctx, "ETH", generation),
    ))
}

// ---- T35.87: the watch of a platform ----------------------------------------------------------------------------------

/// T35.87: the EVM base coins of one platform share one watch of the platform; another coin keeps a watch of its own.
#[test]
fn t35_87_the_evm_coins_of_a_platform_share_one_watch() {
    let (node, _evm, _) = maker_node(grouped());
    for ticker in ["ETH", "JST", "JST2", "JST3"] {
        assert_eq!(
            evm_platform_of(&node.ctx, ticker).as_deref(),
            Some("ETH"),
            "an EVM coin"
        );
    }
    assert_eq!(evm_platform_of(&node.ctx, "DOC"), None, "a coin without an entry");
    let octx = node.octx();
    let mut maker_orders = octx.maker_orders_ctx.lock();
    let generation = maker_orders.begin_platform_balance_watch("ETH", "JST", None);
    assert!(generation.is_some(), "the first base coin starts the watch");
    assert_eq!(
        maker_orders.begin_platform_balance_watch("ETH", "JST2", None),
        None,
        "the second joins it"
    );
    assert_eq!(
        maker_orders.begin_platform_balance_watch("ETH", "JST3", None),
        None,
        "no order of JST3"
    );
    assert_eq!(
        maker_orders.platform_watch_members("ETH", generation.unwrap()),
        Some(vec!["JST".to_owned(), "JST2".to_owned()])
    );
    assert!(!maker_orders.has_balance_watch("JST"), "no watch of one coin");
    assert!(!maker_orders.has_balance_watch("JST2"), "no watch of one coin");
}

/// T35.87: a poll reads every watched base coin of the platform in one grouped call; a poll within the lifetime sends
/// no read; the first poll after the lifetime reads the group again in one grouped call.
#[test]
fn t35_87_a_poll_reads_the_platform_in_one_grouped_call() {
    let entry = json::json!({ "multicall3_address": MULTICALL3, "balance_cache_secs": 300 });
    let (node, evm, _) = maker_node(entry);
    *evm.state.multicall_code_at.lock().unwrap() = Some(MULTICALL3.to_owned());
    let clock = test_clock(&node);
    let generation = {
        let octx = node.octx();
        let mut maker_orders = octx.maker_orders_ctx.lock();
        let generation = maker_orders.begin_platform_balance_watch("ETH", "JST", None).unwrap();
        maker_orders.begin_platform_balance_watch("ETH", "JST2", None);
        generation
    };
    assert!(poll(&node, generation));
    assert_eq!(evm.state.count(AGGREGATE3), 1);
    assert_eq!(evm.state.count(&balance_of(JST)), 0, "no single read");
    assert_eq!(evm.state.count(&balance_of(JST2)), 0, "no single read");
    // Within the lifetime nothing is read, not even after a change on the chain.
    evm.state.set_token(JST2, 4);
    for _ in 0..9 {
        clock.fetch_add(30_000, Ordering::SeqCst);
        assert!(poll(&node, generation));
    }
    assert_eq!(evm.state.count(AGGREGATE3), 1, "nothing is read within the lifetime");
    // After the lifetime the group is read again, in one grouped call.
    clock.fetch_add(31_000, Ordering::SeqCst);
    assert!(poll(&node, generation));
    assert_eq!(
        evm.state.count(AGGREGATE3),
        2,
        "the group is read again after the lifetime"
    );
    assert_eq!(evm.state.count(&balance_of(JST2)), 0, "no single read");
}

/// T35.91: a fresh `my_balance` that stores a changed balance of the platform wakes the watch for one poll at once, so
/// the watch sees the new balance without waiting for its pause; a fresh read with no change does not wake it.
#[test]
fn t35_91_a_changed_fresh_read_wakes_the_watch_for_one_poll() {
    let (node, evm, _) = maker_node(grouped());
    *evm.state.multicall_code_at.lock().unwrap() = Some(MULTICALL3.to_owned());
    let clock = test_clock(&node);
    let generation = {
        let octx = node.octx();
        let mut maker_orders = octx.maker_orders_ctx.lock();
        let generation = maker_orders.begin_platform_balance_watch("ETH", "JST", None).unwrap();
        maker_orders.begin_platform_balance_watch("ETH", "JST2", None);
        generation
    };
    // A first poll by hand: the watch has seen both balances, the cache holds the group.
    assert!(poll(&node, generation));
    let seen = |ticker: &str| {
        node.octx()
            .maker_orders_ctx
            .lock()
            .platform_watch_last_seen("ETH", ticker)
    };
    let jst_before = seen("JST");
    assert!(jst_before.is_some(), "the watch saw the balance");
    let jst = match block_on(lp_coinfind(&node.ctx, "JST")) {
        Ok(Some(MmCoinEnum::EthCoin(coin))) => coin,
        _ => panic!("JST is an EVM coin"),
    };
    let wakes = CoinsContext::from_ctx(&node.ctx).unwrap().evm_balance_wakes("ETH");
    // The pause never ends by itself: only a wake makes the watch poll.
    let watch = run_platform_balance_watch(
        node.ctx.weak(),
        "ETH".to_owned(),
        generation,
        |_| futures::future::pending::<()>(),
        Some(wakes),
    );
    let drive = async {
        clock.fetch_add(1_000, Ordering::SeqCst);
        with_caller(RequestCaller::MyBalance, jst.refreshed_balance())
            .await
            .unwrap();
        for _ in 0..40 {
            Timer::sleep(0.05).await;
        }
        let unchanged = seen("JST");
        evm.state.set_token(JST, 8);
        clock.fetch_add(1_000, Ordering::SeqCst);
        with_caller(RequestCaller::MyBalance, jst.refreshed_balance())
            .await
            .unwrap();
        for _ in 0..200 {
            if seen("JST") != unchanged {
                return (unchanged, true);
            }
            Timer::sleep(0.05).await;
        }
        (unchanged, false)
    };
    let (unchanged, woken) = match block_on(futures::future::select(Box::pin(watch), Box::pin(drive))) {
        futures::future::Either::Right((outcome, _)) => outcome,
        futures::future::Either::Left(_) => panic!("the watch ended"),
    };
    assert_eq!(
        unchanged, jst_before,
        "an unchanged fresh read does not change what the watch saw"
    );
    assert!(woken, "the changed fresh read woke the watch");
    assert_eq!(
        evm.state.count(AGGREGATE3),
        3,
        "the first poll and two fresh reads; the woken poll read the cache"
    );
}

/// Counts the runs of the balance handlers, by ticker.
struct HandlerRuns(Arc<std::sync::Mutex<Vec<String>>>);

#[async_trait::async_trait]
impl coins::BalanceTradeFeeUpdatedHandler for HandlerRuns {
    async fn balance_updated(&self, coin: &MmCoinEnum, _new_balance: &BigDecimal) {
        self.0.lock().unwrap().push(coin.ticker().to_owned());
    }
}

/// T35.91: a fresh read after an own broadcast dropped the platform's entries stores them anew, and that counts as a
/// change: it wakes the watch. The woken poll reads the entries the fresh read stored from the cache, with no request,
/// and runs the balance handlers only for a balance that differs from what the watch saw last.
#[test]
fn t35_91_a_fresh_read_after_an_own_broadcast_wakes_the_watch_and_its_poll_reads_the_cache() {
    let (node, evm, _) = maker_node(grouped());
    *evm.state.multicall_code_at.lock().unwrap() = Some(MULTICALL3.to_owned());
    let clock = test_clock(&node);
    let generation = {
        let octx = node.octx();
        let mut maker_orders = octx.maker_orders_ctx.lock();
        let generation = maker_orders.begin_platform_balance_watch("ETH", "JST", None).unwrap();
        maker_orders.begin_platform_balance_watch("ETH", "JST2", None);
        generation
    };
    let runs = Arc::new(std::sync::Mutex::new(Vec::new()));
    block_on(coins::register_balance_update_handler(
        node.ctx.clone(),
        Box::new(HandlerRuns(runs.clone())),
    ));
    let handled = || std::mem::take(&mut *runs.lock().unwrap());
    // A first poll by hand: the watch has seen both balances.
    assert!(poll(&node, generation));
    assert_eq!(handled().len(), 2, "the first poll saw both balances");
    let jst = match block_on(lp_coinfind(&node.ctx, "JST")) {
        Ok(Some(MmCoinEnum::EthCoin(coin))) => coin,
        _ => panic!("JST is an EVM coin"),
    };
    let coins_ctx = CoinsContext::from_ctx(&node.ctx).unwrap();
    let mut wakes = coins_ctx.evm_balance_wakes("ETH");
    let labels = [
        AGGREGATE3.to_owned(),
        ETH_BALANCE.to_owned(),
        balance_of(JST),
        balance_of(JST2),
    ];
    let requests = || labels.iter().map(|label| evm.state.count(label)).sum::<usize>();
    for (round, jst_units) in [(0, None), (1, Some(8))] {
        if let Some(units) = jst_units {
            evm.state.set_token(JST, units);
        }
        // An own broadcast drops the entries; the fresh read comes after the settle time.
        coins_ctx.drop_evm_reads_after_broadcast("ETH");
        clock.fetch_add(61_000, Ordering::SeqCst);
        block_on(with_caller(RequestCaller::MyBalance, jst.refreshed_balance())).unwrap();
        assert!(wakes.try_recv().is_ok(), "the fresh read after the drop woke the watch");
        assert!(wakes.try_recv().is_err(), "one wake");
        evm.state.clear();
        // The woken poll.
        assert!(poll(&node, generation));
        assert_eq!(requests(), 0, "the woken poll read the cache");
        match round {
            0 => assert!(handled().is_empty(), "an unchanged balance runs no handler"),
            _ => assert_eq!(
                handled(),
                vec!["JST".to_owned()],
                "a changed balance runs the handlers once"
            ),
        }
    }
}

/// T35.87: a base coin whose last order left leaves the watch, and the watch ends with its last member.
#[test]
fn t35_87_the_watch_ends_with_its_last_order() {
    let (node, _evm, [jst, jst2]) = maker_node(grouped());
    let octx = node.octx();
    let generation = {
        let mut maker_orders = octx.maker_orders_ctx.lock();
        let generation = maker_orders.begin_platform_balance_watch("ETH", "JST", None).unwrap();
        maker_orders.begin_platform_balance_watch("ETH", "JST2", None);
        generation
    };
    octx.maker_orders_ctx.lock().remove_order(&jst);
    assert_eq!(
        octx.maker_orders_ctx.lock().platform_watch_members("ETH", generation),
        Some(vec!["JST2".to_owned()])
    );
    octx.maker_orders_ctx.lock().remove_order(&jst2);
    assert!(!octx.maker_orders_ctx.lock().has_platform_balance_watch("ETH"));
    assert!(!poll(&node, generation), "the task ends");
}

// ---- T35.89: one simulated hour -----------------------------------------------------------------------------------------

/// The cases of the hour.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hour {
    /// The watch as it was: one watch per base coin, no group.
    Before,
    /// The Multicall3 address in the entry and code at it.
    Grouped,
    /// No address in the entry.
    NoAddress,
    /// The address in the entry and no code at it.
    NoCode,
    /// As [`Hour::Grouped`], with the inner call of the balance of `JST2` failing.
    FailingInner,
}

impl Hour {
    /// The fixed name of the case, for the texts of the assertions and the printed counts.
    fn name(self) -> &'static str {
        match self {
            Hour::Before => "before",
            Hour::Grouped => "address and code",
            Hour::NoAddress => "no address",
            Hour::NoCode => "address without code",
            Hour::FailingInner => "failing inner call",
        }
    }
}

/// The counts of one simulated hour by method, summed over the node sets and callers, and by caller.
struct HourCounts {
    by_method: BTreeMap<String, u64>,
    by_caller: BTreeMap<String, u64>,
    aggregate3: usize,
}

/// `{coin: {caller: {method: count}}}` of the four coins' node sets.
fn status_counts(ctx: &MmArc) -> BTreeMap<String, BTreeMap<String, BTreeMap<String, u64>>> {
    let mut counts = BTreeMap::new();
    for coin in ["ETH", "JST", "JST2", "JST3"] {
        let req = json::from_value(json::json!({ "coin": coin })).unwrap();
        let status = block_on(coins::rpc_command::node_status::node_status_rpc(ctx.clone(), req)).unwrap();
        let status = json::to_value(&status).unwrap();
        let by_caller: &mut BTreeMap<String, BTreeMap<String, u64>> = counts.entry(coin.to_owned()).or_default();
        for (caller, totals) in status["calls_by_caller"].as_object().unwrap() {
            let by_method = by_caller.entry(caller.clone()).or_default();
            for (method, count) in totals["by_method"].as_object().unwrap() {
                *by_method.entry(method.clone()).or_default() += count.as_u64().unwrap();
            }
        }
    }
    counts
}

/// One simulated hour of case `hour`: blocks of 0.45 s, the order loop's re-check of both orders every 2 s and a poll
/// of the balance watch every 30 s; a transfer of `JST` arrives every 5 minutes. The counts are printed.
fn maker_hour(hour: Hour) -> HourCounts {
    let name = hour.name();
    let entry = match hour {
        Hour::Before | Hour::NoAddress => json::json!({ "avg_blocktime": 0.45 }),
        _ => grouped(),
    };
    let (mut node, evm, uuids) = maker_node(entry);
    if hour != Hour::NoCode {
        *evm.state.multicall_code_at.lock().unwrap() = Some(MULTICALL3.to_owned());
    }
    if hour == Hour::FailingInner {
        *evm.state.inner_fails.lock().unwrap() = Some(balance_of(JST2));
    }
    let clock = test_clock(&node);
    let start = clock.load(Ordering::SeqCst);
    let octx = node.octx();
    let generations: Vec<(String, u64)> = {
        let mut maker_orders = octx.maker_orders_ctx.lock();
        if hour == Hour::Before {
            ["JST", "JST2"]
                .into_iter()
                .map(|ticker| {
                    (
                        ticker.to_owned(),
                        maker_orders.begin_balance_watch(ticker, None).unwrap(),
                    )
                })
                .collect()
        } else {
            let generation = maker_orders.begin_platform_balance_watch("ETH", "JST", None).unwrap();
            maker_orders.begin_platform_balance_watch("ETH", "JST2", None);
            vec![("ETH".to_owned(), generation)]
        }
    };
    let before = status_counts(&node.ctx);
    const PASS_MS: u64 = 2_000;
    const WATCH_EVERY: u64 = 15;
    let mut jst = 7;
    for pass in 0..(3_600_000 / PASS_MS) {
        let now = start + pass * PASS_MS;
        clock.store(now, Ordering::SeqCst);
        if pass % 150 == 75 {
            jst += 1;
            evm.state.set_token(JST, jst);
        }
        block_on(with_caller(
            RequestCaller::OrderCheck,
            reconcile_missing_own_maker_orders_at(&node.ctx, &octx, now),
        ));
        if pass % WATCH_EVERY == WATCH_EVERY - 1 {
            for (ticker, generation) in &generations {
                let live = if hour == Hour::Before {
                    block_on(with_caller(
                        RequestCaller::BalanceWatch,
                        poll_maker_balance(&node.ctx, ticker, *generation),
                    ))
                } else {
                    poll(&node, *generation)
                };
                assert!(live, "the watch stays for the hour");
            }
        }
        for uuid in uuids {
            hide_my_order(&node.ctx, uuid);
        }
        octx.wait_trie_ops_flushed();
        node.published();
    }
    for uuid in uuids {
        assert!(
            octx.maker_orders_ctx.lock().get_order(&uuid).is_some(),
            "the orders stayed for the hour"
        );
    }
    let after = status_counts(&node.ctx);
    let mut counts = HourCounts {
        by_method: BTreeMap::new(),
        by_caller: BTreeMap::new(),
        aggregate3: evm.state.count(AGGREGATE3),
    };
    for (coin, by_caller) in &after {
        for (caller, by_method) in by_caller {
            for (method, count) in by_method {
                let earlier = before
                    .get(coin)
                    .and_then(|callers| callers.get(caller))
                    .and_then(|methods| methods.get(method))
                    .copied()
                    .unwrap_or(0);
                let count = count - earlier;
                if count > 0 {
                    println!("T35.89 {name} {coin} {caller} {method} {count}");
                    *counts.by_method.entry(method.clone()).or_default() += count;
                    *counts.by_caller.entry(caller.clone()).or_default() += count;
                }
            }
        }
    }
    let total: u64 = counts.by_method.values().sum();
    println!(
        "T35.89 {name} total {total} aggregate3 {} {:?} by caller {:?}",
        counts.aggregate3, counts.by_method, counts.by_caller
    );
    counts
}

fn count(counts: &HourCounts, method: &str) -> u64 { counts.by_method.get(method).copied().unwrap_or(0) }

/// T35.89: the hour of the watch as it was, the baseline of the others: each entry read alone.
#[test]
fn t35_89_the_hour_before_reads_each_entry_alone() {
    let counts = maker_hour(Hour::Before);
    assert_eq!(counts.aggregate3, 0);
    assert_eq!(count(&counts, "eth_getCode"), 0);
    assert!(count(&counts, ETH_BALANCE) >= 50, "about one read of each lifetime");
}

/// T35.89: with the address and code, the balances and allowances of the group are read in grouped calls only: one
/// code check, about one grouped call per lifetime, no single balance read.
#[test]
fn t35_89_the_hour_with_address_and_code_reads_the_group_in_grouped_calls() {
    let counts = maker_hour(Hour::Grouped);
    assert_eq!(count(&counts, "eth_getCode"), 1);
    assert!(counts.aggregate3 >= 50, "aggregate3: {}", counts.aggregate3);
    assert!(counts.aggregate3 <= 60 + 12 + 5, "aggregate3: {}", counts.aggregate3);
    assert_eq!(count(&counts, ETH_BALANCE), 0);
}

/// T35.89: without the address nothing is grouped and no code is asked for.
#[test]
fn t35_89_the_hour_without_the_address_reads_alone() {
    let counts = maker_hour(Hour::NoAddress);
    assert_eq!(counts.aggregate3, 0);
    assert_eq!(count(&counts, "eth_getCode"), 0);
    assert!(count(&counts, ETH_BALANCE) >= 50);
}

/// T35.89: with the address and no code, the one code check switches the group off for the session.
#[test]
fn t35_89_the_hour_with_an_address_without_code_reads_alone_after_one_check() {
    let counts = maker_hour(Hour::NoCode);
    assert_eq!(count(&counts, "eth_getCode"), 1);
    assert_eq!(counts.aggregate3, 0);
    assert!(count(&counts, ETH_BALANCE) >= 50);
}

/// T35.89: a failing inner call is read alone each time, the rest of the group stays grouped.
#[test]
fn t35_89_the_hour_with_a_failing_inner_call_reads_that_entry_alone() {
    let grouped = maker_hour(Hour::Grouped);
    let failing = maker_hour(Hour::FailingInner);
    assert_eq!(count(&failing, ETH_BALANCE), 0, "the platform balance stays grouped");
    assert!(failing.aggregate3 >= 50 && failing.aggregate3 <= grouped.aggregate3 + 12);
    let extra = count(&failing, "eth_call") - count(&grouped, "eth_call");
    assert!(
        (50..=60 + 12 + 5).contains(&extra),
        "single reads of the failing entry: {extra}"
    );
}
