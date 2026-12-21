//! The raise of the fee of the taker's pending claim of the maker payment in `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` (plan
//! `legacy-claim-finality-and-fee-raise`, part 3), over whole runs of the stage with the nodes of the claim-stage
//! tests. `Chain::raises_fee` makes the stub coin one that raises the fee of a pending claim; `Chain::raises` scripts
//! its answers to each ask to replace the claim. The taker stage has no deadline.

use super::*;
use crate::mm2::lp_swap::legacy_claim_wait::scripted::replaced_by;
use crate::mm2::lp_swap::recovery_record::{record_claim_variant, RecoveryBroadcast};
use coins::ClaimReplacement;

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

/// Brief items 4 and 8, taker: a refusal for the fee is the floor of the next ask; at the cap one warning, and no
/// further ask in the run while the looks go on.
#[test]
fn the_floor_and_the_cap_for_the_taker() {
    let entered = start_clock();
    let node = node_with_claim_at(entered + 100_000, entered);
    held_claim();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        raises: [ClaimReplacement::RefusedForFee(tx(3001)), ClaimReplacement::AtCap].into(),
        then_read: Some(Box::new(move |now, _| match now >= entered + 3_000 {
            true => Ok(()),
            false => pending(),
        })),
        ..Default::default()
    });
    assert_eq!(node.run(followed::QUICK), CONFIRMED);
    assert_eq!(times_of("raise"), [600, 1200].map(|s| entered + s));
    assert!(times_of("look").len() >= 4, "the looks go on at the cap: {:?}", ops());
    let floors: Vec<Option<Vec<u8>>> = with_chain(|c| c.raise_args.iter().map(|args| args.1.clone()).collect());
    assert_eq!(floors, [None, Some(hex_of(3001))]);
    let cap: Vec<String> = lines_at(Level::Warn)
        .into_iter()
        .filter(|line| line.contains("more than the cap"))
        .collect();
    assert_eq!(cap.len(), 1);
    assert!(cap[0].starts_with(&format!("Swap {}:", node.uuid)));
    assert!(variants_of_the_record(&node).is_empty());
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

/// Review F1, taker: on a coin that raises, a new claim sent outside a raise (here because the servers refuse the fee
/// of the old one) is written to the record as a variant, so a restart starts from it.
#[test]
fn a_taker_restart_starts_from_a_claim_sent_for_a_refused_fee() {
    utxo_coin();
    let entered = start_clock();
    let mut node = node_with_claim_at(entered + 100_000, entered - 1);
    held_claim();
    let ctx = node.ctx.clone();
    script(Chain {
        raises_fee: true,
        reads_last: true,
        sends: [Ok(tx(4001))].into(),
        broadcast_refusal: Some("node.example:50002: min relay fee not met, 200 < 1000".to_owned()),
        looks: [Look::Nothing].into(),
        then_look: Some(Box::new(move |_| {
            ctx.stop().unwrap();
            Look::Nothing
        })),
        ..Default::default()
    });
    assert!(node.run(followed::QUICK).is_empty(), "a stopped stage saved an event");
    assert_eq!(times_of(SEND).len(), 1);
    assert_eq!(read_bytes(), [hex_of(1), hex_of(4001)]);
    assert_eq!(variants_of_the_record(&node), [hex_of(4001)]);

    script(Chain {
        raises_fee: true,
        reads_last: true,
        reads: [Ok(())].into(),
        ..Default::default()
    });
    assert_eq!(node.restart(followed::QUICK), CONFIRMED);
    assert_eq!(read_bytes(), [hex_of(4001)], "the restart starts from the new claim");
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
