//! Which nodes of an EVM coin count in the agreed reads and in the readiness check (CRD ch.51 R100, status note of
//! 2026-12-16; ch.35, status note of 2026-12-16 after T35.47, item (j)).
//!
//! The nodes are the scripted nodes of the swap-evidence tests.

use super::*;
use crate::eth::alloy_compat::provider::alloy_transport_of;
use crate::node_health::{FailureReason, LeftOutCause, NodeFailure};

const CHECK: [&str; 2] = ["eth_chainId", "web3_clientVersion"];

fn node_of<'a>(fx: &'a Fixture, url: &str) -> &'a Web3Instance {
    let mut nodes = fx.coin.web3_instances.iter();
    nodes.find(|node| node.url == url).expect("a node of the fixture")
}

/// The node `url` is on hold.
fn hold(fx: &Fixture, url: &str) {
    let place = &node_of(fx, url).place;
    let now = common::now_float();
    let failure = NodeFailure::new(FailureReason::Unreachable);
    place.set().book().failed(place.index(), now, now, failure);
}

/// The node `url` was down when the coin was enabled: it is left out and on hold.
fn leave_out(fx: &Fixture, url: &str) {
    let place = &node_of(fx, url).place;
    place.set().book().leave_out(place.index(), LeftOutCause::NotChecked);
    hold(fx, url);
}

/// The requests that the node `url` got, without those of its check.
fn reads_of(fx: &Fixture, url: &str) -> Vec<String> {
    let mut asked = fx.asked(url);
    asked.retain(|method| !CHECK.contains(&method.as_str()));
    asked
}

fn ready(fx: &Fixture) -> Result<(), String> { block_on(fx.coin.swap_evidence_ready()) }

/// Item 3: an agreed read asks no left-out node and counts it as no voice, also when it would be the second one; it is
/// asked again when it has passed its check.
#[test]
fn an_agreed_read_asks_no_left_out_node() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    leave_out(&fx, A);
    fx.validate(0).unwrap();
    assert_eq!(fx.asked(A), Vec::<String>::new(), "a left-out node is asked");
    assert_eq!((fx.call_blocks(B), fx.call_blocks(C)), (vec![100], vec![100]));

    leave_out(&fx, B);
    assert_undetermined(&fx.validate(0).unwrap_err(), "fewer than two");
    assert_eq!(fx.asked(A), Vec::<String>::new(), "a left-out node is asked");
    assert_eq!(fx.call_blocks(B), [100], "a left-out node is asked");

    let place = &node_of(&fx, B).place;
    place.set().book().check_passed(place.index(), common::now_float());
    fx.validate(0).unwrap();
}

/// Item 3: a node on hold is asked after the others.
#[test]
fn an_agreed_read_asks_a_held_node_after_the_others() {
    let fx = Fixture::eth(&[A, B, C], listed(&[A, B, C]));
    hold(&fx, A);
    fx.validate(0).unwrap();
    assert_eq!(
        fx.asked(A),
        Vec::<String>::new(),
        "the held node is one of the first pair"
    );
    // It is a voice when another node does not answer.
    fx.set(B, |node| node.down = true);
    fx.validate(0).unwrap();
    assert_eq!(fx.call_blocks(A), [100]);
}

/// Item 4: a trusted node that was down when the coin was enabled is found by the read that needs it, also while it is
/// on hold. The read makes its check first, takes its answer once it has passed, and asks no other node for it.
#[test]
fn a_trusted_node_that_was_down_at_activation_is_checked_and_then_read() {
    let fx = Fixture::eth(&[A, B], trusting("b.example:8545", &[A, B]));
    leave_out(&fx, B);
    fx.set(B, |node| node.down = true);
    let err = fx.validate(0).unwrap_err();
    assert_undetermined(&err, "the trusted node did not answer");
    assert_eq!(
        reads_of(&fx, B),
        Vec::<String>::new(),
        "the node is read before its check has passed"
    );
    assert!(fx.asked(B).contains(&CHECK[0].to_owned()), "the read makes no check");
    assert_eq!(fx.asked(A), Vec::<String>::new(), "another node is asked in its place");

    fx.set(B, |node| node.down = false);
    fx.validate(0).unwrap();
    assert_eq!(fx.call_blocks(B), [100]);
    assert_eq!(fx.asked(A), Vec::<String>::new(), "another node is asked in its place");

    // The spend read, which may take a proven claim of any node, finds it as well.
    let fx = Fixture::eth(&[A, B], trusting("b.example:8545", &[A, B]));
    leave_out(&fx, B);
    let refund = fx.refund(95);
    fx.spent_on(B, REFUNDED, &refund);
    assert_eq!(fx.search(), Ok(refunded(&refund)));
}

/// Items 1 and 2: a coin with two configured hosts of which one is left out may trade, and is not ready until the
/// second host answers. The left-out node gets its check in place of the readiness probe.
#[test]
fn a_coin_is_ready_when_its_second_host_passes_its_check() {
    const DA: &str = "http://rdy-da.example:8545";
    const DB: &str = "http://rdy-db.example:8545";
    let fx = Fixture::eth(&[DA, DB], listed(&[DA, DB]));
    leave_out(&fx, DB);
    set_down(&fx, DB, true);
    assert_eq!(fx.coin.swap_evidence_refusal(), None);
    assert_eq!(
        ready(&fx),
        Err("ETH: swap evidence not available (fewer than two hosts answering)".to_owned())
    );
    assert_eq!(probes_of(&fx, "rdy-db.example"), 0, "a left-out node gets the probe");
    let asked = fx.asked(DB);
    assert_eq!(asked.len(), 2, "not one check: {asked:?}");

    // A later check passes, and the record has heard from the node. The host is not probed again for that.
    set_down(&fx, DB, false);
    assert_eq!(block_on(node_of(&fx, DB).check(common::now_float())), Ok(()));
    assert_eq!(ready(&fx), Ok(()));
    assert_eq!(probes_of(&fx, "rdy-db.example"), 0);

    const EA: &str = "http://rdy-ea.example:8545";
    const EB: &str = "http://rdy-eb.example:8545";
    let fx = Fixture::eth(&[EA, EB], listed(&[EA, EB]));
    leave_out(&fx, EB);
    assert_eq!(ready(&fx), Ok(()), "the check does not stand in for the probe");
    assert_eq!(probes_of(&fx, "rdy-eb.example"), 0, "a left-out node gets the probe");
}

/// Item 2 and R64.6 item 4: what the record heard within the window counts, until the node is left out.
#[test]
fn a_node_that_the_record_heard_from_gets_no_probe() {
    const HA: &str = "http://rdy-ha.example:8545";
    const HB: &str = "http://rdy-hb.example:8545";
    let fx = Fixture::eth(&[HA, HB], listed(&[HA, HB]));
    fx.validate(0).unwrap();
    assert_eq!(ready(&fx), Ok(()));
    assert_eq!(
        (probes_of(&fx, "rdy-ha.example"), probes_of(&fx, "rdy-hb.example")),
        (0, 0)
    );

    leave_out(&fx, HB);
    set_down(&fx, HB, true);
    assert!(ready(&fx).is_err(), "a left-out node counts as answering");
}

/// Of two entries of one host the readiness check asks the one that is not left out.
#[test]
fn readiness_asks_the_usable_entry_of_a_host() {
    const IA: &str = "http://rdy-ia.example:8545";
    const IA2: &str = "http://rdy-ia.example:9545";
    const IB: &str = "http://rdy-ib.example:8545";
    let fx = Fixture::eth(&[IA, IA2, IB], listed(&[IA, IA2, IB]));
    leave_out(&fx, IA);
    assert_eq!(ready(&fx), Ok(()));
    assert_eq!(fx.asked(IA), ["eth_blockNumber"], "the left-out entry is asked");
}

/// Item (j) of chapter 35: the check in place of the probe is bounded by one attempt, and cut there it is a
/// `timeout`. A probe that finds a check running waits for that one and stops at its own bound, while the check goes
/// on.
#[test]
fn the_check_in_place_of_a_probe_is_bounded() {
    const BOUND: f64 = 0.3;
    let seconds = |started: std::time::Instant| started.elapsed().as_secs_f64();
    let fx = Fixture::eth(&[A], listed(&[A]));
    leave_out(&fx, A);
    *fx.world.hook.lock().unwrap() = Some(Arc::new(|_| Some(Reply::Hang)));
    let node = node_of(&fx, A);
    let health = || node.place.health().unwrap();

    let started = std::time::Instant::now();
    assert!(!block_on(node.readiness_probe(BOUND)));
    assert!(seconds(started) >= 0.9 * BOUND, "the probe ended before its bound");
    while health().last_failure != Some(FailureReason::Timeout) {
        assert!(seconds(started) < 8., "the check is not cut at the bound of the probe");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    // The record is told just before the check ends. A check cut at once joins that check while it still runs, and
    // is one of its own that ends at once when it does not: no check runs after it.
    let cut = alloy_transport_of(&node.web3).unwrap().with_cutoff(0.001);
    assert!(block_on(cut.check(common::now_float())).is_err());

    // A check with a bound of its own, which a probe joins.
    fx.forget_requests();
    let started = std::time::Instant::now();
    let ended = block_on(futures::future::select(
        Box::pin(node.check(common::now_float())),
        Box::pin(async { node.readiness_probe(BOUND).await }),
    ));
    match ended {
        futures::future::Either::Right((answered, _check)) => assert!(!answered),
        futures::future::Either::Left(_) => panic!("the probe waits for the whole check"),
    }
    assert!(
        (0.9 * BOUND..8.).contains(&seconds(started)),
        "the probe has another bound"
    );
    assert_eq!(
        fx.asked(A).len(),
        2,
        "the probe started a check beside the one that runs"
    );
}

/// The progress of the spend search names every configured node that has a record, also one that is left out now.
#[test]
fn the_progress_of_the_spend_search_names_a_left_out_node() {
    let fx = Fixture::eth(&[A, B], listed(&[A, B]));
    // The contract shows the payment as claimed and no log of the claim is found, so each node keeps its record.
    for node in [A, B] {
        fx.set(node, |node| node.states.push((95, SPENT)));
    }
    assert_undetermined(&fx.search().unwrap_err(), "fewer than two nodes answered");
    leave_out(&fx, B);
    let progress = fx.coin.agreed_spend_scan_progress(&fx.id).unwrap();
    assert!(
        progress.contains("a.example:8545") && progress.contains("b.example:8545"),
        "{progress}"
    );
}
