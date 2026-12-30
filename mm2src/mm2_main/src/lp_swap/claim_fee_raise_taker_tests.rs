//! The raise of the fee of the taker's pending claim of the maker payment in `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` (plan
//! `legacy-claim-finality-and-fee-raise`, part 3), over whole runs of the stage with the nodes of the claim-stage
//! tests. `Chain::raises_fee` makes the stub coin one that raises the fee of a pending claim; `Chain::raises` scripts
//! its answers to each ask to replace the claim. The taker stage has no deadline.

use super::*;
use crate::mm2::lp_swap::legacy_claim_wait::scripted::{named_rate_of, refused_for_fee, replaced_by};
use crate::mm2::lp_swap::recovery_record::{record_claim_variant, RecoveryBroadcast};
use crate::mm2::lp_swap::signature_refusal::take_refused_signature_lines;
use coins::utxo::utxo_common::SignatureRefusal;
use coins::ClaimReplacement;
use common::log::id_for_log;

/// A node whose swap recorded the claim `tx(1)` at `at`, with the maker payment's lock time `lock`.
fn node_with_claim_at(lock: u64, at: u64) -> Node {
    let node = Node::new(lock);
    let mut saved = node.record();
    saved.events.push(TakerSavedEvent {
        timestamp: at * 1000,
        event: TakerSwapEvent::MakerPaymentSpent(ident(&tx(1))),
    });
    block_on(SavedSwap::Taker(saved).save_to_db(&node.ctx)).unwrap();
    node
}

/// The node's claim and every replacement of these tests are kept transactions that a node holds.
fn held_claim() {
    let held: Vec<TransactionEnum> = [1, 2001, 2002, 2003, 2004, 4001].into_iter().map(tx).collect();
    let about: Vec<(&TransactionEnum, followed::Coin)> = held.iter().map(|tx| (tx, HELD)).collect();
    followed::coin_answers_about(&about);
}

/// The transactions of the record's entries of origin `swap` that the nodes took.
fn variants_of_the_record(node: &Node) -> Vec<Vec<u8>> {
    let entries = node.entries();
    let variants = entries
        .iter()
        .filter(|entry| entry.origin == RecoveryOrigin::Swap && entry.broadcast == RecoveryBroadcast::Accepted);
    variants
        .map(|entry| entry.tx_hex.clone().expect("a variant entry has its bytes").0)
        .collect()
}

fn asked_variants() -> Vec<Vec<Vec<u8>>> { with_chain(|c| c.raise_args.iter().map(|args| args.0.clone()).collect()) }

fn read_bytes() -> Vec<Vec<u8>> { with_chain(|c| c.read_args.iter().map(|args| args.0.clone()).collect()) }

fn hex_of(n: u32) -> Vec<u8> { tx(n).tx_hex() }

fn every_raise_follows_a_look() {
    let ops = ops();
    for (at, op) in ops.iter().enumerate() {
        if op == "raise" {
            assert_eq!(ops[at - 1], "look", "a raise without a look before it: {ops:?}");
        }
    }
}

/// Brief items 1, 7 and 9, taker: no raise before 600 s; one every 600 s before the half point between the send and
/// the maker's refund time, one every 180 s from it on; each follows a look, is read from then on, is given every
/// variant before it, and gets one entry of origin `swap` and one info line with the swap id. No event is written for
/// a replacement, and the confirmation of the newest one ends the stage as confirmed.
#[test]
fn the_taker_raises_on_the_schedule() {
    let entered = start_clock();
    let node = node_with_claim_at(entered + 20_000, entered);
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        then_read: Some(Box::new(move |now, _| match now >= entered + 11_000 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    let early = (1..=16).map(|n| entered + 600 * n);
    let late = (0..=5).map(|n| entered + 10_000 + 180 * n);
    let expected: Vec<u64> = early.chain(late).collect();
    assert_eq!(times_of("raise"), expected);
    every_raise_follows_a_look();
    assert!(times_of(SEND).is_empty() && times_of("broadcast").is_empty());
    for (read_at, limit) in times_of("read").iter().zip(with_chain(|c| {
        c.read_args.iter().map(|args| args.3).collect::<Vec<_>>()
    })) {
        let next = expected
            .iter()
            .find(|at| **at >= *read_at)
            .copied()
            .unwrap_or(entered + 11_080);
        assert!(
            limit <= next,
            "a read at {read_at} waits until {limit}, past the raise at {next}"
        );
    }
    let mut held = vec![hex_of(1)];
    for (n, variants) in asked_variants().iter().enumerate() {
        assert_eq!(*variants, held);
        held.push(hex_of(2001 + n as u32));
    }
    assert_eq!(read_bytes().last(), held.last());
    assert_eq!(variants_of_the_record(&node), held[1..].to_vec());
    let replaced: Vec<String> = lines_at(Level::Info)
        .into_iter()
        .filter(|line| line.contains("it is replaced by"))
        .collect();
    assert_eq!(replaced.len(), expected.len());
    assert!(replaced
        .iter()
        .all(|line| line.starts_with(&format!("Swap {}:", node.uuid))));
    let claims = node
        .record()
        .events
        .into_iter()
        .filter(|saved| matches!(saved.event, TakerSwapEvent::MakerPaymentSpent(_)));
    assert_eq!(claims.count(), 1, "a replacement writes no event");
}

/// Brief item 2, taker: an unanswered look asks nothing and keeps the schedule; a look that finds an older variant
/// mined adopts it and nothing is asked, and its count is read on it; a refund of the maker ends the stage.
#[test]
fn the_look_before_a_raise_decides_for_the_taker() {
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        looks: [Look::Nothing, Look::Unanswered, Look::Nothing, Look::Spent(tx(2001))].into(),
        then_read: Some(Box::new(move |now, bytes| {
            match bytes == tx(2001).tx_hex() && now >= entered + 2_400 {
                true => Ok(()),
                false => pending(),
            }
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(times_of("raise"), [600, 1800].map(|s| entered + s));
    assert_eq!(read_bytes().last(), Some(&hex_of(2001)));
    assert!(times_of(SEND).is_empty());

    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        then_look: Some(Box::new(move |now| match now >= entered + 1_200 {
            true => Look::Refunded(tx(REFUND)),
            false => Look::Nothing,
        })),
        ..Default::default()
    });
    let events = node.run(followed::QUICK);
    assert!(refunded_text(&events).contains("the maker refunded"), "{events:?}");
    assert_eq!(times_of("raise"), [entered + 600]);
}

/// Brief items 5 and 5a, taker: a taken nonce gets a new claim through the ordinary send, written to the record as a
/// variant and read from then on; past the half point its first raise is 180 s after its send. The recorded claim
/// was sent long ago, so the stage raises at once, and the half point is 500 s after it was entered.
#[test]
fn a_taken_nonce_gets_a_fresh_taker_claim() {
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered - 99_000);
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        raises: [replaced_by(tx(2001)), ClaimReplacement::NonceTaken].into(),
        // A new block with every read of the height.
        then_height: Some(Box::new({
            let mut blocks = 0;
            move |_| {
                blocks += 1;
                Ok(blocks)
            }
        })),
        sends: [Ok(tx(4001))].into(),
        then_read: Some(Box::new(move |now, _| match now >= entered + 700 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(times_of("raise"), [entered, entered + 500, entered + 680]);
    assert_eq!(times_of(SEND), [entered + 500]);
    assert_eq!(asked_variants()[2], [hex_of(1), hex_of(2001), hex_of(4001)]);
    assert_eq!(read_bytes()[2], hex_of(4001));
    assert_eq!(variants_of_the_record(&node), [
        hex_of(2001),
        hex_of(4001),
        hex_of(2003)
    ]);
}

/// Brief items 4 and 8, taker, with the raise at the cap of 2026-12-23 (items g and h): a refusal for the fee is the
/// floor of the next ask, with the minimum it named; an answer at the cap writes one warning, clears that floor and
/// that minimum, and the next scheduled raise asks the coin again, from the pending variant; its replacement is
/// recorded.
#[test]
fn the_floor_and_the_cap_for_the_taker() {
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        raises: [
            ClaimReplacement::RefusedForFee {
                tx: tx(3001),
                named_min_rate: Some(77_000),
            },
            ClaimReplacement::AtCap { node_answered: false },
            replaced_by(tx(2003)),
        ]
        .into(),
        then_read: Some(Box::new(move |now, bytes| {
            match bytes == tx(2003).tx_hex() && now >= entered + 2_000 {
                true => Ok(()),
                false => pending(),
            }
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(times_of("raise"), [600, 1200, 1800].map(|s| entered + s));
    every_raise_follows_a_look();
    let floors: Vec<Option<Vec<u8>>> = with_chain(|c| c.raise_args.iter().map(|args| args.1.clone()).collect());
    assert_eq!(floors, [None, Some(hex_of(3001)), None]);
    assert_eq!(with_chain(|c| c.raise_rates.clone()), [None, Some(77_000), None]);
    let cap: Vec<String> = lines_at(Level::Warn)
        .into_iter()
        .filter(|line| line.contains("more than the cap"))
        .collect();
    assert_eq!(cap.len(), 1);
    assert!(cap[0].starts_with(&format!("Swap {}:", node.uuid)));
    assert_eq!(variants_of_the_record(&node), [hex_of(2003)]);
    assert_eq!(read_bytes().last(), Some(&hex_of(2003)));
}

/// The raise at the cap, items h and i2, taker: on a coin whose claim is not a UTXO transaction and that answers at
/// the cap on every raise, each scheduled raise follows a look and asks the coin again, nothing is broadcast and no
/// new claim is sent, and one warning is written in the run.
#[test]
fn a_taker_coin_that_stays_at_the_cap_is_asked_on_every_raise_and_warned_about_once() {
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        then_raise: Some(Box::new(|_, _| ClaimReplacement::AtCap { node_answered: false })),
        then_read: Some(Box::new(move |now, _| match now >= entered + 2_900 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    let expected = [600, 1200, 1800, 2400].map(|s| entered + s);
    assert_eq!(times_of("raise"), expected);
    assert_eq!(times_of("look"), expected);
    every_raise_follows_a_look();
    assert!(times_of("broadcast").is_empty(), "{:?}", ops());
    assert!(times_of(SEND).is_empty(), "{:?}", ops());
    assert!(variants_of_the_record(&node).is_empty());
    assert!(with_chain(|c| c.raise_args.iter().all(|args| args.1.is_none())));
    assert_eq!(
        lines_at(Level::Warn)
            .iter()
            .filter(|line| line.contains("more than the cap"))
            .count(),
        1
    );
}

/// The raise at the cap, item j, taker (review N1): a version at the cap that the nodes refuse for its fee is the floor
/// of the next ask, which answers at the cap and clears it; the ask after that starts again without a floor, so the
/// version at the cap is asked for on every second scheduled raise until one is sent.
#[test]
fn a_refused_version_at_the_cap_is_asked_for_on_every_second_raise_of_the_taker() {
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    let at_cap = || ClaimReplacement::AtCap { node_answered: false };
    script(Chain {
        raises_fee: true,
        reads_last: true,
        raises: [
            refused_for_fee(tx(3001)),
            at_cap(),
            refused_for_fee(tx(3002)),
            at_cap(),
            replaced_by(tx(2001)),
        ]
        .into(),
        then_read: Some(Box::new(move |now, bytes| {
            match bytes == tx(2001).tx_hex() && now >= entered + 3_100 {
                true => Ok(()),
                false => pending(),
            }
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(times_of("raise"), [600, 1200, 1800, 2400, 3000].map(|s| entered + s));
    let floors: Vec<Option<Vec<u8>>> = with_chain(|c| c.raise_args.iter().map(|args| args.1.clone()).collect());
    assert_eq!(floors, [None, Some(hex_of(3001)), None, Some(hex_of(3002)), None]);
    assert_eq!(variants_of_the_record(&node), [hex_of(2001)]);
    assert!(times_of(SEND).is_empty(), "{:?}", ops());
}

/// Brief item 7, taker: a restart starts from the newest variant of the record and gives every variant to the next
/// ask; when an older variant was mined, the look adopts it.
#[test]
fn a_taker_restart_starts_from_the_newest_variant() {
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered - 1_000);
    for n in [2001, 2002] {
        block_on(record_claim_variant(&node.ctx, &node.uuid, "ticker", &tx(n)));
    }
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        raises: [replaced_by(tx(2003))].into(),
        looks: [Look::Nothing, Look::Spent(tx(2001))].into(),
        then_read: Some(Box::new(|_, bytes| match bytes == tx(2001).tx_hex() {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(read_bytes()[0], hex_of(2002));
    assert_eq!(asked_variants(), [vec![hex_of(1), hex_of(2002)]]);
    assert_eq!(
        with_chain(|c| c.raise_firsts.clone()),
        [hex_of(1)],
        "the first variant is the recorded claim"
    );
    assert_eq!(times_of("raise"), [entered + 600]);
    assert_eq!(read_bytes().last(), Some(&hex_of(2001)));
}

/// The default cap of a token follows the claim's first fee: after a restart whose record starts with a raise that
/// the stage sent itself, the next ask still gets the recorded claim as the first variant.
#[test]
fn after_a_restart_the_first_variant_is_the_recorded_claim() {
    let entered = start_clock();
    let mut node = node_with_claim_at(entered + 100_000, entered - 1);
    held_claim();
    let ctx = node.ctx.clone();
    let mut looks = 0;
    script(Chain {
        raises_fee: true,
        reads_last: true,
        raises: [replaced_by(tx(2001))].into(),
        then_look: Some(Box::new(move |_| {
            looks += 1;
            if looks > 1 {
                ctx.stop().unwrap();
            }
            Look::Nothing
        })),
        ..Default::default()
    });
    assert!(node.run(followed::QUICK).is_empty(), "a stopped stage saved an event");
    assert_eq!(times_of("raise").len(), 1);
    assert_eq!(with_chain(|c| c.raise_firsts.clone()), [hex_of(1)]);
    assert_eq!(variants_of_the_record(&node), [hex_of(2001)]);

    script(Chain {
        raises_fee: true,
        reads_last: true,
        raises: [replaced_by(tx(2002))].into(),
        then_read: Some(Box::new(|_, bytes| match bytes == tx(2002).tx_hex() {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.restart(followed::QUICK), CONFIRMED);
    assert_eq!(
        read_bytes()[0],
        hex_of(2001),
        "the restart reads the raise of the record"
    );
    assert_eq!(asked_variants(), [vec![hex_of(1), hex_of(2001)]]);
    assert_eq!(
        with_chain(|c| c.raise_firsts.clone()),
        [hex_of(1)],
        "the first variant is the recorded claim, not the record's first entry"
    );
}

/// Plan part 4, test 6 (mutation f), with test 8: on a gated UTXO coin the servers' refusal of the claim's bytes for
/// their fee gets a replacement through the raise, not a new claim at the current fee; the replacement is written to
/// the record as a variant, so a restart starts from it. The raises come every 900 s here, so that the broadcast of
/// R138 at 600 s is not a raise.
#[test]
fn a_taker_restart_starts_from_a_replacement_sent_for_a_refused_fee() {
    utxo_coin();
    let entered = start_clock();
    let mut node = node_with_claim_at(entered + 100_000, entered - 1);
    held_claim();
    let ctx = node.ctx.clone();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        broadcast_refusal: Some("node.example:50002: min relay fee not met, 200 < 1000".to_owned()),
        looks: [Look::Nothing].into(),
        then_look: Some(Box::new(move |_| {
            ctx.stop().unwrap();
            Look::Nothing
        })),
        ..Default::default()
    });
    assert!(run_with_slow_raises(&node).is_empty(), "a stopped stage saved an event");
    assert!(times_of(SEND).is_empty(), "{:?}", ops());
    assert_eq!(ops()[..4].to_vec(), ["read", "look", "broadcast", "raise"]);
    assert_eq!(asked_variants(), [vec![hex_of(1)]]);
    assert_eq!(read_bytes()[..2].to_vec(), [hex_of(1), hex_of(2001)]);
    assert_eq!(variants_of_the_record(&node), [hex_of(2001)]);

    script(Chain {
        raises_fee: true,
        reads_last: true,
        reads: [Ok(())].into(),
        ..Default::default()
    });
    assert_eq!(node.restart(followed::QUICK), CONFIRMED);
    assert_eq!(read_bytes(), [hex_of(2001)], "the restart starts from the replacement");
    assert!(times_of(SEND).is_empty());
}

/// Review F1, taker: on a coin that raises, the resend after a claim that was mined and failed (R130) is written to
/// the record as a variant, so a restart starts from it.
#[test]
fn a_taker_restart_starts_from_a_claim_resent_after_a_failed_one() {
    let entered = start_clock();
    let mut node = node_with_claim_at(entered + 100_000, entered - 1);
    held_claim();
    let ctx = node.ctx.clone();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        reads: [failed(&tx(1))].into(),
        sends: [Ok(tx(4001))].into(),
        looks: [Look::Nothing].into(),
        then_look: Some(Box::new(move |_| {
            ctx.stop().unwrap();
            Look::Nothing
        })),
        ..Default::default()
    });
    assert!(node.run(followed::QUICK).is_empty(), "a stopped stage saved an event");
    assert_eq!(ops()[..3].to_vec(), ["read", "look", "send Some(OneAndAHalf)"]);
    assert!(times_of("raise").is_empty());
    assert_eq!(read_bytes()[..2].to_vec(), [hex_of(1), hex_of(4001)]);
    assert_eq!(variants_of_the_record(&node), [hex_of(4001)]);

    script(Chain {
        raises_fee: true,
        reads_last: true,
        reads: [Ok(())].into(),
        ..Default::default()
    });
    assert_eq!(node.restart(followed::QUICK), CONFIRMED);
    assert_eq!(read_bytes(), [hex_of(4001)], "the restart starts from the resent claim");
    assert!(ops().iter().all(|op| !op.starts_with("send")), "{:?}", ops());
}

/// Brief item 9, taker: a coin that does not raise asks nothing and looks every 10 minutes as before.
#[test]
fn a_taker_coin_that_does_not_raise_behaves_as_before() {
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    script(Chain {
        reads_last: true,
        then_read: Some(Box::new(move |now, _| match now >= entered + 1_900 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert!(times_of("raise").is_empty());
    assert_eq!(times_of("look"), [600, 1200, 1800].map(|s| entered + s));
    assert!(variants_of_the_record(&node).is_empty());
}

/// Brief item 8b, taker: the cap of five entries of the taker's failed claims counts only those entries, so the
/// variants of the raise stay; the variants have a cap of their own.
#[test]
fn the_failure_cap_of_the_taker_keeps_the_variants() {
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    for n in [2001, 2002, 2003] {
        block_on(record_claim_variant(&node.ctx, &node.uuid, "ticker", &tx(n)));
    }
    for n in 0..7 {
        block_on(record_taker_claim_failure(
            &node.ctx,
            &node.uuid,
            "ticker",
            Some(tx(6000 + n)),
            "the node did not answer",
        ));
    }
    assert_eq!(variants_of_the_record(&node), [
        hex_of(2001),
        hex_of(2002),
        hex_of(2003)
    ]);
    let failures = node
        .entries()
        .into_iter()
        .filter(|entry| entry.broadcast != RecoveryBroadcast::Accepted)
        .count();
    assert_eq!(failures, 5);
}

/// The stage of `node` with raises every 900 s instead of every 600 s, so that the looks and broadcasts of R138, every
/// 600 s, fall between them.
fn run_with_slow_raises(node: &Node) -> Vec<TakerSwapEvent> {
    let pace = ClaimWaitPacing {
        raise_first_secs: 900,
        raise_every_secs: 900,
        ..scripted_pace()
    };
    let (swap, command) = node.load();
    block_on(drive_at(&swap, command, followed::QUICK, pace))
}

/// Plan part 4, test 5 (mutation e): on a gated UTXO coin a due raise runs in the place of the broadcast of R138 that
/// is due at the same moment.
#[test]
fn on_a_utxo_coin_the_taker_raises_in_the_place_of_the_broadcast() {
    utxo_coin();
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        then_read: Some(Box::new(move |now, _| match now >= entered + 1_900 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(times_of("raise"), [600, 1200, 1800].map(|s| entered + s));
    every_raise_follows_a_look();
    assert!(times_of("broadcast").is_empty(), "{:?}", ops());
    assert!(times_of(SEND).is_empty());
    assert_eq!(variants_of_the_record(&node), [2001, 2002, 2003].map(hex_of));
}

/// Plan part 4, test 5: between the raises the broadcast of R138 sends the newest variant, and a read ends at the
/// earlier of the next raise and the next look.
#[test]
fn on_a_utxo_coin_the_taker_broadcasts_the_newest_variant_between_raises() {
    utxo_coin();
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        then_read: Some(Box::new(move |now, _| match now >= entered + 1_900 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(run_with_slow_raises(&node), CONFIRMED);
    assert_eq!(times_of("raise"), [900, 1800].map(|s| entered + s));
    assert_eq!(times_of("broadcast"), [600, 1500].map(|s| entered + s));
    assert_eq!(with_chain(|c| c.broadcasts.clone()), [hex_of(1), hex_of(2001)]);
    let limits: Vec<u64> = with_chain(|c| c.read_args.iter().map(|args| args.3).collect());
    assert_eq!(limits, [600, 900, 1500, 1800, 2400].map(|s| entered + s));
}

/// Plan part 4, tests 1a, 4 and 5: an output spent by another transaction of the node, or a claim that cannot be
/// replaced, ends the raises of the run with one info line with the swap id; the looks and broadcasts of R138 go on
/// with the newest variant.
#[test]
fn on_a_utxo_coin_a_taker_raise_that_stops_leaves_the_broadcasts_to_r138() {
    // The broadcast follows in the step of the raise that stopped, unless a node answered that raise.
    for (stop, phrase, broadcasts) in [
        (
            ClaimReplacement::OutputSpent,
            "is spent by another transaction of the node",
            &[1200, 1800, 2400][..],
        ),
        (
            ClaimReplacement::NotReplaceable { node_answered: false },
            "cannot be replaced",
            &[1200, 1800, 2400],
        ),
        (
            ClaimReplacement::NotReplaceable { node_answered: true },
            "cannot be replaced",
            &[1800, 2400],
        ),
    ] {
        utxo_coin();
        let entered = start_clock();
        let node = node_with_claim_at(entered + 100_000, entered);
        held_claim();
        script(Chain {
            raises_fee: true,
            reads_last: true,
            raises: [replaced_by(tx(2001)), stop].into(),
            then_read: Some(Box::new(move |now, _| match now >= entered + 2_500 {
                true => Ok(()),
                false => pending(),
            })),
            ..Default::default()
        });
        assert_eq!(node.run(followed::QUICK), CONFIRMED, "{phrase}");
        assert_eq!(times_of("raise"), [600, 1200].map(|s| entered + s), "{phrase}");
        let expected: Vec<u64> = broadcasts.iter().map(|s| entered + s).collect();
        assert_eq!(times_of("broadcast"), expected, "{phrase}");
        assert!(
            with_chain(|c| c.broadcasts.iter().all(|bytes| *bytes == hex_of(2001))),
            "{phrase}"
        );
        let stopped: Vec<String> = lines_at(Level::Info)
            .into_iter()
            .filter(|line| line.contains(phrase))
            .collect();
        assert_eq!(stopped.len(), 1, "{phrase}: {stopped:?}");
        assert!(
            stopped[0].starts_with(&format!("Swap {}:", node.uuid)),
            "{}",
            stopped[0]
        );
    }
}

/// Plan part 4: on a UTXO coin the look before a raise also sees the pending claim in a memory pool; the raise goes on.
#[test]
fn on_a_utxo_coin_a_taker_look_that_sees_the_pending_claim_goes_on_to_the_raise() {
    utxo_coin();
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        looks: [Look::Spent(tx(1)), Look::Spent(tx(2001))].into(),
        then_read: Some(Box::new(move |now, _| match now >= entered + 1_300 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(times_of("raise"), [600, 1200].map(|s| entered + s));
    assert_eq!(asked_variants(), [vec![hex_of(1)], vec![hex_of(1), hex_of(2001)]]);
}

/// Plan part 4, test 6: on a UTXO coin without the setting the refusal of the claim's bytes for their fee gets a new
/// claim at the current fee, as before.
#[test]
fn on_a_utxo_coin_without_the_setting_a_refused_fee_gets_a_new_claim() {
    utxo_coin();
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    script(Chain {
        reads_last: true,
        broadcast_refusal: Some("node.example:50002: min relay fee not met, 200 < 1000".to_owned()),
        sends: [Ok(tx(4001))].into(),
        then_read: Some(Box::new(|_, bytes| match bytes == tx(4001).tx_hex() {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(times_of(SEND), [entered + 600]);
    assert!(times_of("raise").is_empty());
}

/// The servers' refusal of a broadcast of R138 for its fee, with the minimum they ask for.
const REFUSAL: &str = "node.example:50002: min relay fee not met, 200 < 1000";

/// Fix F1b, taker (mutation k): after the raises of the run stopped because the output of the claim is spent, or
/// because the claim cannot be replaced, each refusal of the broadcast of R138 for its fee gets one attempt to replace
/// the claim. The scheduled raises stay ended, also after such an attempt was sent, and the reason is said once.
#[test]
fn after_a_stop_a_refused_broadcast_gets_one_attempt() {
    for (spent, phrase) in [
        (true, "is spent by another transaction of the node"),
        (false, "cannot be replaced"),
    ] {
        let stop = || match spent {
            true => ClaimReplacement::OutputSpent,
            false => ClaimReplacement::NotReplaceable { node_answered: false },
        };
        utxo_coin();
        let entered = start_clock();
        let node = node_with_claim_at(entered + 100_000, entered);
        held_claim();
        script(Chain {
            raises_fee: true,
            reads_last: true,
            broadcast_refusal: Some(REFUSAL.to_owned()),
            raises: [stop(), stop(), replaced_by(tx(2001)), stop()].into(),
            then_read: Some(Box::new(move |now, _| match now >= entered + 2_500 {
                true => Ok(()),
                false => pending(),
            })),
            ..Default::default()
        });
        // The raises are due every 180 s after the first one, so one that is not ended would show.
        let pace = ClaimWaitPacing {
            raise_every_secs: 180,
            ..scripted_pace()
        };
        let (swap, command) = node.load();
        assert_eq!(
            block_on(drive_at(&swap, command, followed::QUICK, pace)),
            CONFIRMED,
            "{phrase}"
        );
        // The scheduled raise at 600 s, whose broadcast is refused too but gets no second attempt in the same step,
        // then one attempt at each refused broadcast.
        assert_eq!(
            times_of("raise"),
            [600, 1200, 1800, 2400].map(|s| entered + s),
            "{phrase}"
        );
        assert_eq!(
            times_of("broadcast"),
            [600, 1200, 1800, 2400].map(|s| entered + s),
            "{phrase}"
        );
        assert_eq!(
            with_chain(|c| c.broadcasts.clone()),
            [hex_of(1), hex_of(1), hex_of(1), hex_of(2001)],
            "{phrase}"
        );
        assert!(times_of(SEND).is_empty(), "{phrase}: {:?}", ops());
        assert_eq!(variants_of_the_record(&node), [hex_of(2001)], "{phrase}");
        let said = lines_at(Level::Info)
            .into_iter()
            .filter(|line| line.contains(phrase))
            .count();
        assert_eq!(said, 1, "{phrase}");
    }
}

/// Fixes F1c and F1d, taker (mutations p and r): on a UTXO coin the cap does not end the raises of the run: each raise
/// due asks the coin again and is followed in the same step by the broadcast of the newest variant, whose refusal for
/// the fee starts no second attempt and only leaves the named minimum to the next raise; a later raise goes through.
/// The warning is written once, and no new claim is sent.
#[test]
fn at_the_cap_the_taker_goes_on_with_raises_and_broadcasts() {
    utxo_coin();
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    let at_cap = |node_answered| ClaimReplacement::AtCap { node_answered };
    script(Chain {
        raises_fee: true,
        reads_last: true,
        broadcast_refusal: Some(REFUSAL.to_owned()),
        raises: [at_cap(false), at_cap(false), at_cap(true), replaced_by(tx(2001))].into(),
        then_read: Some(Box::new(move |now, _| match now >= entered + 2_500 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(times_of("raise"), [600, 1200, 1800, 2400].map(|s| entered + s));
    // A node answered the raise at 1800 s, so no broadcast follows it.
    assert_eq!(times_of("broadcast"), [600, 1200].map(|s| entered + s));
    assert_eq!(ops()[..6].to_vec(), [
        "read",
        "look",
        "raise",
        "broadcast",
        "read",
        "look"
    ]);
    let named = Some(named_rate_of(REFUSAL, &tx(1)));
    assert_eq!(with_chain(|c| c.raise_rates.clone()), [None, named, named, None]);
    assert!(times_of(SEND).is_empty(), "{:?}", ops());
    assert_eq!(variants_of_the_record(&node), [hex_of(2001)]);
    let cap = lines_at(Level::Warn)
        .into_iter()
        .filter(|line| line.contains("more than the cap"))
        .count();
    assert_eq!(cap, 1);
}

/// Fix F1d, taker: no broadcast follows a raise whose replacement a node answered, or one that found a variant mined.
#[test]
fn no_broadcast_follows_a_raise_that_a_node_answered() {
    for answer in [
        refused_for_fee(tx(3001)),
        ClaimReplacement::NotTaken("no server took the replacement".to_owned()),
        ClaimReplacement::Mined(tx(1)),
    ] {
        utxo_coin();
        let entered = start_clock();
        let node = node_with_claim_at(entered + 100_000, entered);
        held_claim();
        let what = format!("{answer:?}");
        script(Chain {
            raises_fee: true,
            reads_last: true,
            raises: [answer].into(),
            then_read: Some(Box::new(move |now, _| match now >= entered + 700 {
                true => Ok(()),
                false => pending(),
            })),
            ..Default::default()
        });
        assert_eq!(node.run(followed::QUICK), CONFIRMED, "{what}");
        assert_eq!(times_of("raise"), [entered + 600], "{what}");
        assert!(times_of("broadcast").is_empty(), "{what}");
    }
}

/// Fix F1a on the stage side: a replacement that was not sent, such as one whose claim's output the server does not
/// list, does not end the raises of the run.
#[test]
fn a_replacement_that_was_not_sent_leaves_the_next_raise_of_the_taker() {
    utxo_coin();
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        raises: [
            ClaimReplacement::NotSent("not listed".to_owned()),
            replaced_by(tx(2001)),
        ]
        .into(),
        then_read: Some(Box::new(move |now, _| match now >= entered + 1_300 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(times_of("raise"), [600, 1200].map(|s| entered + s));
    assert_eq!(times_of("broadcast"), [entered + 600]);
    assert_eq!(variants_of_the_record(&node), [hex_of(2001)]);
}

/// Fix F2, taker (mutation l): while no look agrees, nothing is replaced, and the newest variant is broadcast every
/// 600 s as R138 does. Past the half point (10,000 s after the entry), where a raise is due every 180 s, it is
/// broadcast at the last look for a raise before the 600 s have passed.
#[test]
fn without_an_agreed_look_the_taker_broadcasts_at_the_pace_of_r138() {
    utxo_coin();
    let entered = start_clock();
    let node = node_with_claim_at(entered + 20_000, entered);
    block_on(record_claim_variant(&node.ctx, &node.uuid, "ticker", &tx(2001)));
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        then_look: Some(Box::new(|_| Look::Unanswered)),
        then_read: Some(Box::new(move |now, _| match now >= entered + 11_900 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    let early = (1..=16).map(|n| 600 * n);
    let expected: Vec<u64> = early
        .chain([10_180, 10_720, 11_260, 11_800])
        .map(|s| entered + s)
        .collect();
    assert_eq!(times_of("broadcast"), expected);
    assert!(with_chain(|c| c.broadcasts.iter().all(|bytes| *bytes == hex_of(2001))));
    assert!(times_of("raise").is_empty(), "{:?}", ops());
    assert!(times_of(SEND).is_empty());
}

/// Fix F1d, taker (mutation r): raises that come every 180 s and send nothing do not put off the broadcasts of R138,
/// and do not make them more frequent than their pace asks: the last raise before the 600 s have passed is followed by
/// the broadcast.
#[test]
fn raises_that_send_nothing_do_not_put_off_the_broadcasts_of_the_taker() {
    utxo_coin();
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        then_raise: Some(Box::new(|_, _| ClaimReplacement::NotSent("not listed".to_owned()))),
        then_read: Some(Box::new(move |now, _| match now >= entered + 2_000 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    let pace = ClaimWaitPacing {
        raise_first_secs: 180,
        raise_every_secs: 180,
        ..scripted_pace()
    };
    let (swap, command) = node.load();
    assert_eq!(block_on(drive_at(&swap, command, followed::QUICK, pace)), CONFIRMED);
    assert_eq!(times_of("broadcast"), [540, 1080, 1620].map(|s| entered + s));
    let raises = (1..=11).map(|n| entered + 180 * n).collect::<Vec<_>>();
    assert_eq!(times_of("raise"), raises);
}

/// Fix F2, taker: a broadcast after a look that did not agree, refused for its fee, gets a replacement as R138 does.
#[test]
fn a_broadcast_without_an_agreed_look_that_is_refused_gets_a_replacement() {
    utxo_coin();
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        broadcast_refusal: Some(REFUSAL.to_owned()),
        then_look: Some(Box::new(|_| Look::Unanswered)),
        then_read: Some(Box::new(|_, bytes| match bytes == hex_of(2001) {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(ops()[..4].to_vec(), ["read", "look", "broadcast", "raise"]);
    assert_eq!(times_of("raise"), [entered + 600]);
}

/// Fix F3, taker (mutation m): the minimum the servers name when they refuse a broadcast of R138 is given to the
/// replacement that follows, and a replacement that was sent clears it.
#[test]
fn the_named_minimum_reaches_the_replacement_of_the_taker() {
    utxo_coin();
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        broadcast_refusal: Some(REFUSAL.to_owned()),
        raises: [
            replaced_by(tx(2001)),
            ClaimReplacement::NotSent("not listed".to_owned()),
        ]
        .into(),
        then_read: Some(Box::new(move |now, _| match now >= entered + 1_600 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(run_with_slow_raises(&node), CONFIRMED);
    // The broadcasts at 600 s and 1500 s are refused and get a replacement; the raise at 900 s is a scheduled one that
    // sends nothing, so the broadcast that follows it, refused too, gets none.
    assert_eq!(times_of("broadcast"), [600, 900, 1500].map(|s| entered + s));
    assert_eq!(times_of("raise"), [600, 900, 1500].map(|s| entered + s));
    assert_eq!(with_chain(|c| c.raise_rates.clone()), [
        Some(named_rate_of(REFUSAL, &tx(1))),
        None,
        Some(named_rate_of(REFUSAL, &tx(2001))),
    ]);
}

// ---- CRD ch.51 T92 (§51.6M, status note of 2026-12-30): the refusal for the signatures of a broadcast again and of a
// fee raise ----

/// A refusal of a broadcast for a signature, inside the text of the server.
const SIGNATURE_REFUSAL: &str =
    "node.example:50002: mandatory-script-verify-flag-failed (Signature must be zero for failed CHECK(MULTI)SIG \
     operation)";
/// A refusal of a broadcast for a script check that is not one of a signature: no group of the note.
const PLAIN_REFUSAL: &str =
    "node.example:50002: mandatory-script-verify-flag-failed (Script failed an OP_EQUALVERIFY operation)";

/// The line at the error level of the taker's step `step` for a refusal of the group `refusal`.
fn taker_line(node: &Node, step: &str, refusal: SignatureRefusal) -> String {
    format!(
        "Swap {} (taker {step}, ticker): {}",
        id_for_log(&node.uuid),
        refusal.phrase("ticker")
    )
}

/// The answer of a replacement refused for its signatures, without a refusal for the fee before it.
fn refused_for_signatures(refusal: SignatureRefusal) -> ClaimReplacement {
    ClaimReplacement::RefusedForSignatures {
        refusal,
        fee_floor: None,
        named_min_rate: None,
    }
}

/// No line holds a part of the server's text.
fn assert_no_server_text(lines: &[String]) {
    for line in lines {
        for part in ["node.example", "50002", "mandatory-script", "CHECK(MULTI)SIG"] {
            assert!(!line.contains(part), "a line holds a part of the server text");
        }
    }
}

/// T92 items 1 to 3, taker (mutations s1, s3 and s4): in one run two broadcasts of R138 and two replacements refused
/// for their signatures write one line of each step, the broadcast first; neither the broadcasts nor the raises stop.
#[test]
fn t92_the_taker_writes_one_line_per_step_in_a_run() {
    utxo_coin();
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    take_refused_signature_lines();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        broadcast_refusal: Some(SIGNATURE_REFUSAL.to_owned()),
        then_raise: Some(Box::new(|_, _| refused_for_signatures(SignatureRefusal::SignatureType))),
        then_read: Some(Box::new(move |now, _| match now >= entered + 2_000 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(run_with_slow_raises(&node), CONFIRMED);
    assert_eq!(times_of("broadcast"), [600, 1500].map(|s| entered + s));
    assert_eq!(times_of("raise"), [900, 1800].map(|s| entered + s));
    let lines = take_refused_signature_lines();
    assert!(
        lines
            == [
                taker_line(&node, "claim broadcast", SignatureRefusal::Signature),
                taker_line(&node, "claim fee raise", SignatureRefusal::SignatureType),
            ],
        "the lines are not one of each step"
    );
    assert_no_server_text(&lines);
    assert!(times_of(SEND).is_empty(), "{:?}", ops());
    assert!(variants_of_the_record(&node).is_empty());
}

/// What a run of the taker's stage on a UTXO coin without raises did when the servers refuse every broadcast of R138
/// with `refusal`: the operations, the events, the record's entries and the lines at the error level.
fn r138_run_of_the_taker(refusal: &str) -> (Vec<String>, Vec<TakerSwapEvent>, Vec<RecoveryEntry>, Vec<String>) {
    utxo_coin();
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    take_refused_signature_lines();
    script(Chain {
        reads_last: true,
        broadcast_refusal: Some(refusal.to_owned()),
        then_read: Some(Box::new(move |now, _| match now >= entered + 1_900 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    let events = node.run(followed::QUICK);
    let mut entries = node.entries();
    // The two runs start at different moments of the clock.
    for entry in entries.iter_mut() {
        entry.started_at = 0;
        entry.ended_at = 0;
        entry.confirmed_at = entry.confirmed_at.map(|_| 0);
    }
    let ops: Vec<String> = ops()
        .into_iter()
        .zip(times_of_all().into_iter().map(|at| at - entered))
        .map(|(op, at)| format!("{op} {at}"))
        .collect();
    (ops, events, entries, take_refused_signature_lines())
}

/// The clock at the start of every operation so far.
fn times_of_all() -> Vec<u64> { with_chain(|c| c.op_times.clone()) }

/// T92 item 1, taker (mutation s1): the broadcasts of R138 refused for their signatures write one line in the run, and
/// otherwise the run is the one of the same script with a refusal of no group: the same operations at the same times,
/// the same events and the same entries of the record. That refusal writes no line.
#[test]
fn t92_a_taker_broadcast_refused_for_its_signatures_changes_nothing_but_the_line() {
    let (ops, events, entries, lines) = r138_run_of_the_taker(SIGNATURE_REFUSAL);
    let (plain_ops, plain_events, plain_entries, plain_lines) = r138_run_of_the_taker(PLAIN_REFUSAL);
    assert_eq!(lines.len(), 1, "the refused broadcasts are not named once");
    assert!(lines[0].contains("(taker claim broadcast, ticker): "));
    assert_no_server_text(&lines);
    assert!(plain_lines.is_empty(), "a refusal of no group is named");
    assert_eq!(ops.iter().filter(|op| op.starts_with("broadcast")).count(), 3);
    assert_eq!(ops, plain_ops);
    assert_eq!(events, plain_events);
    assert_eq!(events, CONFIRMED);
    assert_eq!(entries, plain_entries);
}

/// T92 item 2, taker (mutation s5): when the first replacement of an attempt was refused for its fee and the second for
/// its signatures, the line is written and the next ask gets the first one as its floor, with the minimum it named.
#[test]
fn t92_the_floor_of_a_refused_fee_reaches_the_next_ask_of_the_taker() {
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    take_refused_signature_lines();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        raises: [
            ClaimReplacement::RefusedForSignatures {
                refusal: SignatureRefusal::Signature,
                fee_floor: Some(tx(3001)),
                named_min_rate: Some(77_000),
            },
            replaced_by(tx(2002)),
        ]
        .into(),
        then_read: Some(Box::new(move |now, bytes| {
            match bytes == tx(2002).tx_hex() && now >= entered + 1_300 {
                true => Ok(()),
                false => pending(),
            }
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(times_of("raise"), [600, 1200].map(|s| entered + s));
    let floors: Vec<Option<Vec<u8>>> = with_chain(|c| c.raise_args.iter().map(|args| args.1.clone()).collect());
    assert_eq!(floors, [None, Some(hex_of(3001))]);
    assert_eq!(with_chain(|c| c.raise_rates.clone()), [None, Some(77_000)]);
    assert!(
        take_refused_signature_lines() == [taker_line(&node, "claim fee raise", SignatureRefusal::Signature)],
        "the refused replacement is not named once"
    );
    assert_eq!(variants_of_the_record(&node), [hex_of(2002)]);
}
