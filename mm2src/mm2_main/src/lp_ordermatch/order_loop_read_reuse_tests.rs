//! CRD ch.57, status note of 2026-12-27 after R57.2.7, row T17: the order loop's re-check of an own maker order that
//! is missing from the local order book takes its balance and allowance reads through the cache (CRD ch.35, status
//! note of 2026-12-27 after T35.69, item 4) and its fee readings through one request scope per pass, which reuses the
//! node's fee reading across passes within its lifetime. A loopback node plays the chain of the token; the passes are
//! run by hand.

use super::tendermint_saved_orders::{add_maker, announceable, Restart};
use super::*;
use crate::mm2::lp_swap::evm_read_cache_tests::{allowance_of, balance_of, evm_coins_conf, register_evm_coins, EvmNode,
                                                ETH_BALANCE, JST};

/// A node with one own maker order of `JST` for `ETH`, kept out of the local order book, whose coins have the
/// members of `extra` in their coins-file entries.
fn node_with_a_missing_token_order(extra: Json) -> (Restart, EvmNode, Uuid) {
    let evm = EvmNode::start();
    let node = Restart::with_conf(json::json!({
        "netid": mm2_net_config::SUPPORTED_NETIDS[0],
        "coins": evm_coins_conf(extra.clone(), extra),
    }));
    register_evm_coins(&node.ctx, &evm);
    let order = announceable("JST", "ETH");
    add_maker(&node, &order);
    (node, evm, order.uuid)
}

/// Runs `passes` passes of the order loop's re-check, taking the order out of the order book after each, so that it
/// is missing again in the next one.
fn run_passes(node: &Restart, uuid: Uuid, passes: usize) {
    let octx = node.octx();
    for _ in 0..passes {
        block_on(reconcile_missing_own_maker_orders(&node.ctx, &octx));
        hide_my_order(&node.ctx, uuid);
        octx.wait_trie_ops_flushed();
    }
}

#[test]
fn t57_17_twenty_passes_within_one_lifetime_read_each_input_at_most_once() {
    let (node, evm, uuid) = node_with_a_missing_token_order(json::json!({ "fee_estimate_cache_secs": 600 }));
    run_passes(&node, uuid, 20);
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
/// pass and the counts above come from the caches.
#[test]
fn t57_17_with_the_caches_off_each_pass_reads_again() {
    let (node, evm, uuid) = node_with_a_missing_token_order(json::json!({
        "fee_estimate_cache_secs": 0,
        "balance_cache_secs": 0,
    }));
    run_passes(&node, uuid, 20);
    let state = &evm.state;
    for label in [allowance_of(JST), balance_of(JST), "eth_gasPrice".to_owned()] {
        assert!(state.count(&label) >= 20, "{label}: {}", state.count(&label));
    }
}
