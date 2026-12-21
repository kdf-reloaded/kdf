//! Hosts that can read the swap history (CRD ch.51, status note of 2026-12-19 after the keep-alives note of
//! 2026-12-18 under R100; test row T82), over the scripted nodes of the swap-evidence tests.

use super::*;
use crate::swap_evidence::relax_single_host;

/// *D* of the tests: what the probe measures for 12 s blocks and the longest default lock time of 31,200 s.
const D: u64 = 5_212;

const TOO_FEW: &str = "ETH: swap evidence not available (fewer than two hosts can read the swap history)";
const TRUSTED_CANNOT: &str = "ETH: swap evidence not available (the trusted node cannot read the swap history)";

fn node_of<'a>(fx: &'a Fixture, url: &str) -> &'a Web3Instance {
    let mut nodes = fx.coin.web3_instances.iter();
    nodes.find(|node| node.url == url).expect("a node of the fixture")
}

/// The node `url` refused log reads (CRD ch.17, status note of 2026-12-19 after R17.8.2).
fn refuse(fx: &Fixture, url: &str) { fx.coin.logs_window.refuse_node_for_test(&node_of(fx, url).scan_name()); }

/// The node `url` failed a read at `depth` blocks below the tip with a lookback phrase, *D* being known.
fn short_at(fx: &Fixture, url: &str, depth: u64) {
    let place = &node_of(fx, url).place;
    place.set().capabilities().set_depth(D);
    place.set().capabilities().short_at(place.index(), depth);
}

/// The node `url` answered a read at `depth` blocks below the tip.
fn answered_at(fx: &Fixture, url: &str, depth: u64) {
    let place = &node_of(fx, url).place;
    place.set().capabilities().answered_at(place.index(), depth);
}

fn ready(fx: &Fixture) -> Result<(), String> { block_on(fx.coin.swap_evidence_ready()) }

fn ready_for_pause(fx: &Fixture) -> Result<(), String> { block_on(fx.coin.swap_evidence_ready_for_pause()) }

/// The policy activation gives a coin listed with `urls` and no `swap_evidence_node`, with the single-host setting
/// `allow`.
fn activated(urls: &[&str], allow: bool) -> SwapEvidencePolicy {
    relax_single_host(listed(urls), None, &urls_of(urls), allow).0
}

/// T82, two refused hosts: the coin is not ready whatever the single-host setting says; a maker's orders pause and a
/// taker is refused with the kind's text. The orders resume when a second host becomes able.
#[test]
fn t82_two_refused_hosts_of_three_are_not_ready_whatever_the_setting() {
    for allow in [true, false] {
        let policy = activated(&[A, B, C], allow);
        assert!(matches!(policy, SwapEvidencePolicy::TwoNodes { .. }), "{policy:?}");
        let fx = Fixture::eth(&[A, B, C], policy);
        assert_eq!(ready(&fx), Ok(()), "allow {allow}");
        refuse(&fx, A);
        assert_eq!(ready(&fx), Ok(()), "one refused host of three; allow {allow}");
        refuse(&fx, B);
        assert_eq!(ready(&fx), Err(TOO_FEW.to_owned()), "allow {allow}");
        assert_eq!(ready_for_pause(&fx), Err(TOO_FEW.to_owned()), "allow {allow}");
        assert_eq!(fx.coin.able_hosts(), 1);
    }

    // A second host becomes able again: C is short at D, then answers at D.
    let fx = Fixture::eth(&[A, B, C], activated(&[A, B, C], true));
    refuse(&fx, A);
    short_at(&fx, C, 900);
    assert_eq!(ready_for_pause(&fx), Err(TOO_FEW.to_owned()));
    answered_at(&fx, C, D);
    assert_eq!(ready_for_pause(&fx), Ok(()));
    assert_eq!(ready(&fx), Ok(()));
}

/// T82, listed with one host: a coin relaxed by the setting is ready while that host is able and not ready while it
/// is refused.
#[test]
fn t82_a_coin_listed_with_one_host_needs_that_host_able() {
    let policy = activated(&[A], true);
    assert!(matches!(policy, SwapEvidencePolicy::Trusted { .. }), "{policy:?}");
    let fx = Fixture::eth(&[A], policy);
    assert_eq!(ready(&fx), Ok(()));
    refuse(&fx, A);
    assert_eq!(ready(&fx), Err(TRUSTED_CANNOT.to_owned()));
    assert_eq!(ready_for_pause(&fx), Err(TRUSTED_CANNOT.to_owned()));
}

/// T82, three refused hosts: not ready.
#[test]
fn t82_three_refused_hosts_are_not_ready() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    for url in [A, B, C] {
        refuse(&fx, url);
    }
    assert_eq!(ready(&fx), Err(TOO_FEW.to_owned()));
    assert_eq!(fx.coin.able_hosts(), 0);
}

/// T82, unknown hosts: three hosts of which nothing is known yet are ready.
#[test]
fn t82_three_unknown_hosts_are_ready() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    assert_eq!(fx.coin.node_capabilities().unwrap().depth(), None);
    assert_eq!(ready(&fx), Ok(()));
    assert_eq!(fx.coin.able_hosts(), 3);
}

/// T82, a trusted node: the coin is not ready while the trusted node is short at D, and is again once it answers at
/// D. The other node does not stand in for it.
#[test]
fn t82_a_trusted_node_short_at_the_swap_depth_is_not_ready() {
    let fx = Fixture::eth(&[A, B], trusting("b.example:8545", &[A, B]));
    assert_eq!(ready(&fx), Ok(()));
    short_at(&fx, B, D);
    assert_eq!(ready(&fx), Err(TRUSTED_CANNOT.to_owned()));
    answered_at(&fx, B, D);
    assert_eq!(ready(&fx), Ok(()));
    // The other node being short does not matter.
    short_at(&fx, A, 10);
    assert_eq!(ready(&fx), Ok(()));
}

/// T82, a running swap: when the count of able hosts drops below two, the reads of a swap that is running go on and
/// still ask every node.
#[test]
fn t82_a_running_swap_reads_on_when_the_count_drops() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    fx.validate(0).unwrap();
    refuse(&fx, A);
    short_at(&fx, B, 100);
    assert_eq!(ready(&fx), Err(TOO_FEW.to_owned()));
    fx.forget_requests();
    fx.validate(0).unwrap();
    assert_eq!(
        fx.call_blocks(A),
        [100],
        "the read skipped a node that cannot read the swap history"
    );
    assert_eq!(
        fx.call_blocks(B),
        [100],
        "the read skipped a node that cannot read the swap history"
    );
    fx.assert_failover_unused();
}
