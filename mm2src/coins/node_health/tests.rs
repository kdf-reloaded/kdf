//! Tests of CRD ch.64 §64.7, T64.1 to T64.7, by timestamps alone.

use super::*;
use serde_json::json;

const T0: f64 = 1_700_000_000.;

fn failure(reason: FailureReason) -> NodeFailure { NodeFailure::new(reason) }

fn timeout() -> NodeFailure { failure(FailureReason::Timeout) }

fn held_for(reason: FailureReason) -> Option<HoldReason> { Some(HoldReason::Failure(reason)) }

/// A book of `nodes` nodes that have all passed the check.
fn checked(nodes: usize, settings: NodeHoldSettings) -> NodeHealthBook {
    let book = NodeHealthBook::new(nodes, settings);
    (0..nodes).for_each(|node| book.check_passed(node, T0));
    book
}

fn health(book: &NodeHealthBook, node: usize, now: f64) -> NodeHealth { book.health(node, now).unwrap() }

fn until(book: &NodeHealthBook, node: usize, now: f64) -> f64 { health(book, node, now).hold_until.unwrap() }

/// Fails `node` `times` times in a row, each exchange begun one second after the hold before it has ended, and returns
/// the lengths of the holds and the time of the last failure.
fn fail_in_a_row(
    book: &NodeHealthBook,
    node: usize,
    times: u32,
    mut now: f64,
    failure: &NodeFailure,
) -> (Vec<f64>, f64) {
    let first_row = health(book, node, now).row;
    let mut lengths = Vec::new();
    let mut at = now;
    for n in 1..=times {
        at = now;
        match book.failed(node, now - 0.5, now, failure.clone()) {
            FailureOutcome::NewHold { secs, row } => {
                assert_eq!(row, first_row + n);
                assert_eq!(until(book, node, now), now + secs);
                lengths.push(secs);
                now += secs + 1.;
            },
            other => panic!("failure {n} started no hold: {other:?}"),
        }
    }
    (lengths, at)
}

fn order(book: &NodeHealthBook, base: &[usize], now: f64) -> Vec<usize> {
    book.order(base, now).into_iter().map(|item| item.node).collect()
}

// ---- T64.1: length -----------------------------------------------------------------------------

#[test]
fn t64_1_holds_double_up_to_the_cap_and_an_answer_starts_the_row_over() {
    let book = checked(3, NodeHoldSettings::default());
    let (lengths, last) = fail_in_a_row(&book, 0, 12, T0, &timeout());
    assert_eq!(lengths, [
        20., 40., 80., 160., 320., 640., 1280., 2560., 3600., 3600., 3600., 3600.
    ]);
    book.served(0, last + 1.);
    let active = health(&book, 0, last + 1.);
    assert_eq!(
        (active.state, active.reason, active.row, active.last_failure),
        (NodeState::Active, None, 0, None)
    );
    assert_eq!(fail_in_a_row(&book, 0, 2, last + 2., &timeout()).0, [20., 40.]);
}

#[test]
fn t64_1_the_length_does_not_depend_on_the_reason() {
    let book = checked(3, NodeHoldSettings::default());
    let mut now = T0;
    let mut lengths = Vec::new();
    for reason in [
        FailureReason::Unreachable,
        FailureReason::Timeout,
        FailureReason::ServerError,
        FailureReason::Refused,
        FailureReason::NotFound,
        FailureReason::Lagging,
        FailureReason::WrongKind,
        FailureReason::WrongChain,
    ] {
        let (secs, _) = fail_in_a_row(&book, 0, 1, now, &failure(reason));
        assert_eq!(health(&book, 0, now).reason, held_for(reason));
        now += secs[0] + 1.;
        lengths.extend(secs);
    }
    assert_eq!(lengths, [20., 40., 80., 160., 320., 640., 1280., 2560.]);
}

#[test]
fn t64_1_with_fewer_than_three_free_nodes_every_hold_has_the_start_length() {
    for nodes in [1, 2] {
        let book = checked(nodes, NodeHoldSettings::default());
        let (lengths, last) = fail_in_a_row(&book, 0, 6, T0, &timeout());
        assert_eq!(lengths, [20.; 6]);
        assert_eq!(health(&book, 0, last).row, 6, "the failures are counted on");
    }
}

/// R64.4 item 3: judged when the hold starts. A node on hold and one left out for a wrong chain or kind is not free; a
/// node that was never checked is.
#[test]
fn t64_1_free_nodes_are_counted_when_the_hold_starts() {
    let settings = NodeHoldSettings::default();
    // Nodes 1 and 2 of three are on hold: the third one's holds have the start length, until one of them is free again.
    let book = checked(3, settings);
    fail_in_a_row(&book, 0, 3, T0, &timeout());
    let now = T0 + 1000.;
    book.failed(1, now - 1., now, NodeFailure::slow_down(None));
    book.failed(2, now - 1., now, NodeFailure::slow_down(None));
    let (lengths, last) = fail_in_a_row(&book, 0, 2, now + 1., &timeout());
    assert_eq!((lengths, last < now + 300.), (vec![20., 20.], true));
    assert_eq!(
        fail_in_a_row(&book, 0, 1, now + 301., &timeout()).0,
        [640.],
        "place 6 of the row, with three free nodes"
    );

    for (cause, second) in [
        (LeftOutCause::WrongChain, 20.),
        (LeftOutCause::WrongKind, 20.),
        (LeftOutCause::NotChecked, 40.),
    ] {
        let book = checked(3, settings);
        book.leave_out(1, cause);
        assert_eq!(fail_in_a_row(&book, 0, 2, T0, &timeout()).0, [20., second], "{cause:?}");
    }

    // The failing node counts as free when its last hold has ended, also when it is left out itself.
    let book = checked(3, settings);
    let wrong_kind = failure(FailureReason::WrongKind);
    assert_eq!(fail_in_a_row(&book, 0, 3, T0, &wrong_kind).0, [20., 40., 80.]);
    // It does not while its hold runs.
    let now = T0 + 63. + 10.;
    assert!(health(&book, 0, now).state == NodeState::OnHold);
    assert_eq!(book.failed(0, now - 1., now, wrong_kind), FailureOutcome::NewHold {
        secs: 20.,
        row: 4
    });
}

#[test]
fn t64_1_the_settings_give_the_figures() {
    let settings = NodeHoldSettings::from_conf(&json!({ "node_hold_start_s": 5, "node_hold_cap_s": 30 })).unwrap();
    let book = checked(3, settings);
    assert_eq!(fail_in_a_row(&book, 0, 5, T0, &timeout()).0, [5., 10., 20., 30., 30.]);
}

#[test]
fn t64_1_a_very_long_row_stays_at_the_cap() {
    let book = checked(3, NodeHoldSettings::default());
    let (lengths, last) = fail_in_a_row(&book, 0, 3000, T0, &timeout());
    assert!(lengths[8..].iter().all(|secs| *secs == 3600.));
    let (lengths, _) = fail_in_a_row(&book, 0, 1, last + 3601., &NodeFailure::slow_down(None));
    assert_eq!(lengths, [3600.]);
}

// ---- T64.2: failures at the same time ----------------------------------------------------------

#[test]
fn t64_2_failures_at_the_same_time_are_one_failure() {
    let book = checked(3, NodeHoldSettings::default());
    // The holds of the other exchanges begin at T0 + 10.
    assert_eq!(book.failed(0, T0, T0 + 10., timeout()), FailureOutcome::NewHold {
        secs: 20.,
        row: 1
    });
    // Eight more, among them one that began at the very moment the hold did and one that ends after it.
    for (started, now) in [
        (T0, 10.),
        (T0 + 1., 10.),
        (T0 + 2., 11.),
        (T0 + 3., 12.),
        (T0 + 4., 13.),
        (T0 + 9., 14.),
        (T0 + 10., 15.),
        (T0 + 9., 40.),
    ] {
        assert_eq!(
            book.failed(0, started, T0 + now, timeout()),
            FailureOutcome::SameFailure { lengthened: None }
        );
    }
    let after = health(&book, 0, T0 + 40.);
    assert_eq!(
        (after.row, after.hold_until, after.state),
        (1, Some(T0 + 30.), NodeState::HoldEnded)
    );
    // The tenth began after that hold did.
    assert_eq!(
        book.failed(0, T0 + 10.001, T0 + 41., timeout()),
        FailureOutcome::NewHold { secs: 40., row: 2 }
    );
}

/// R64.4 item 2: the beginning of the latest hold counts also when an answer has ended that hold since.
#[test]
fn t64_2_the_beginning_of_an_ended_hold_still_counts() {
    let book = checked(3, NodeHoldSettings::default());
    book.failed(0, T0, T0 + 10., timeout());
    book.served(0, T0 + 11.);
    assert_eq!(
        book.failed(0, T0 + 5., T0 + 12., timeout()),
        FailureOutcome::SameFailure { lengthened: None }
    );
    let after = health(&book, 0, T0 + 12.);
    assert_eq!((after.state, after.row), (NodeState::Active, 0));
    assert_eq!(after.last_failure, Some(FailureReason::Timeout));
}

/// R64.8 item 4: every exchange of an enable has the start of the wait, so the wait is one place in the row, and the
/// last reason is still known.
#[test]
fn t64_2_the_failures_of_one_wait_are_one_place_in_the_row() {
    let book = NodeHealthBook::new(3, NodeHoldSettings::default());
    book.failed(0, T0, T0 + 5., timeout());
    book.failed(0, T0, T0 + 12., failure(FailureReason::ServerError));
    book.failed(0, T0, T0 + 19., failure(FailureReason::Refused));
    let after = health(&book, 0, T0 + 19.);
    assert_eq!((after.row, after.hold_until), (1, Some(T0 + 25.)));
    assert_eq!(after.reason, held_for(FailureReason::Timeout));
    assert_eq!(after.last_failure, Some(FailureReason::Refused));
}

/// The beginning of a hold is told for as long as the hold or its end is, and a failure that belongs to it does not
/// move it.
#[test]
fn the_beginning_of_a_hold_is_told_with_the_hold() {
    let book = checked(2, NodeHoldSettings::default());
    let began = |now: f64| health(&book, 0, now).hold_began;
    assert_eq!(began(T0), None);
    book.failed(0, T0, T0 + 10., timeout());
    book.failed(0, T0 + 5., T0 + 12., failure(FailureReason::Unreachable));
    assert_eq!((began(T0 + 12.), began(T0 + 1_000.)), (Some(T0 + 10.), Some(T0 + 10.)));
    book.served(0, T0 + 1_001.);
    assert_eq!(began(T0 + 1_001.), None);
}

// ---- T64.3: slow down --------------------------------------------------------------------------

#[test]
fn t64_3_without_a_named_time_a_hold_lasts_300_s_at_least() {
    let book = checked(3, NodeHoldSettings::default());
    let (lengths, _) = fail_in_a_row(&book, 0, 6, T0, &NodeFailure::slow_down(None));
    assert_eq!(lengths, [300., 300., 300., 300., 320., 640.]);
}

#[test]
fn t64_3_the_named_time() {
    // T0 is Tue, 14 Nov 2023 22:13:20 GMT. The date has the three forms RFC 9110 binds a reader to accept.
    for (retry_after, secs) in [
        ("30", 30.),
        ("900", 900.),
        (" 900 ", 900.),
        ("7200", 3600.),
        ("99999999999999999999999999", 3600.),
        ("Tue, 14 Nov 2023 22:28:20 GMT", 900.),
        ("Tuesday, 14-Nov-23 22:28:20 GMT", 900.),
        ("Tue Nov 14 22:28:20 2023", 900.),
        ("Wed, 15 Nov 2023 22:13:20 GMT", 3600.),
        // Zero, and a date in the past: the common length.
        ("0", 20.),
        ("Tue, 14 Nov 2023 21:13:20 GMT", 20.),
        // What cannot be read names no time.
        ("", 300.),
        ("soon", 300.),
        ("-5", 300.),
        ("1.5", 300.),
        ("30 s", 300.),
    ] {
        let book = checked(3, NodeHoldSettings::default());
        let failure = classify_http(429, Some(retry_after), b"", T0, AnswerTo::Request).unwrap();
        assert_eq!(
            book.failed(0, T0 - 1., T0, failure),
            FailureOutcome::NewHold { secs, row: 1 },
            "{retry_after:?}"
        );
    }
}

#[test]
fn t64_3_the_cap_setting_shortens_the_300_s_and_the_named_time() {
    let settings = NodeHoldSettings::from_conf(&json!({ "node_hold_cap_s": 60 })).unwrap();
    for (named, secs) in [(None, 60.), (Some(900.), 60.), (Some(30.), 30.), (Some(10.), 20.)] {
        let book = checked(3, settings);
        let (lengths, _) = fail_in_a_row(&book, 0, 1, T0, &NodeFailure::slow_down(named));
        assert_eq!(lengths, [secs], "{named:?}");
        // Nor does a `slow_down` of an earlier exchange move the end of a running hold beyond the cap.
        let book = checked(3, settings);
        book.failed(0, T0, T0, timeout());
        book.failed(0, T0, T0 + 1., NodeFailure::slow_down(named));
        assert_eq!(
            until(&book, 0, T0 + 1.),
            T0 + f64::max(20., 1. + secs.min(named.unwrap_or(300.))),
            "{named:?}"
        );
    }
}

#[test]
fn t64_3_an_answer_ends_it_only_after_its_time() {
    let book = checked(3, NodeHoldSettings::default());
    book.failed(0, T0 - 1., T0, NodeFailure::slow_down(None));
    let held = health(&book, 0, T0 + 299.);
    book.served(0, T0 + 100.);
    book.responded(0, T0 + 200.);
    book.check_passed(0, T0 + 299.);
    assert_eq!(health(&book, 0, T0 + 299.), held);
    assert_eq!((held.state, held.row), (NodeState::OnHold, 1));
    book.responded(0, T0 + 300.);
    let after = health(&book, 0, T0 + 300.);
    assert_eq!((after.state, after.row), (NodeState::Active, 0));
}

#[test]
fn t64_3_another_failure_never_moves_its_end_earlier() {
    let slow_down = FailureReason::SlowDown;
    let book = checked(3, NodeHoldSettings::default());
    book.failed(0, T0 - 1., T0, NodeFailure::slow_down(None));
    // Of the same time, and of an exchange that began later: the second one takes the next place.
    assert_eq!(
        book.failed(0, T0 - 1., T0 + 5., timeout()),
        FailureOutcome::SameFailure { lengthened: None }
    );
    assert_eq!(book.failed(0, T0 + 10., T0 + 20., timeout()), FailureOutcome::NewHold {
        secs: 280.,
        row: 2
    });
    let after = health(&book, 0, T0 + 20.);
    assert_eq!(
        (after.reason, after.hold_until, after.row),
        (held_for(slow_down), Some(T0 + 300.), 2)
    );
    // Nor does a further `slow_down` that names a shorter time.
    book.failed(0, T0 + 30., T0 + 40., NodeFailure::slow_down(Some(30.)));
    assert_eq!(until(&book, 0, T0 + 40.), T0 + 300.);

    // It can move the end later. The reason stays until the time of the `slow_down` has passed, and then any answer
    // ends what is left.
    let settings = NodeHoldSettings {
        start: Duration::from_secs(1000),
        ..NodeHoldSettings::default()
    };
    let book = checked(3, settings);
    book.failed(0, T0 - 1., T0, NodeFailure::slow_down(None));
    assert_eq!(
        book.failed(0, T0 + 500., T0 + 600., timeout()),
        FailureOutcome::NewHold { secs: 1000., row: 2 }
    );
    assert_eq!(until(&book, 0, T0 + 600.), T0 + 1600.);
    assert_eq!(health(&book, 0, T0 + 999.).reason, held_for(slow_down));
    book.served(0, T0 + 999.);
    assert_eq!(health(&book, 0, T0 + 999.).state, NodeState::OnHold);
    assert_eq!(health(&book, 0, T0 + 1000.).reason, held_for(FailureReason::Timeout));
    book.served(0, T0 + 1000.);
    assert_eq!(health(&book, 0, T0 + 1000.).state, NodeState::Active);
}

/// R64.4 item 2 with item 4: a `slow_down` of an exchange that began before the running hold makes it longer, takes no
/// place in the row, and starts nothing when no hold runs.
#[test]
fn t64_3_an_earlier_exchange_can_make_the_running_hold_longer() {
    let book = checked(3, NodeHoldSettings::default());
    book.failed(0, T0, T0 + 10., timeout());
    // The named time ends before the hold does: the end stays, and no answer ends the hold before that time.
    assert_eq!(
        book.failed(0, T0, T0 + 11., NodeFailure::slow_down(Some(4.))),
        FailureOutcome::SameFailure { lengthened: None }
    );
    book.served(0, T0 + 14.);
    let held = health(&book, 0, T0 + 15.);
    assert_eq!(
        (held.state, held.hold_until, held.reason),
        (NodeState::OnHold, Some(T0 + 30.), held_for(FailureReason::Timeout))
    );
    assert_eq!(
        book.failed(0, T0, T0 + 20., NodeFailure::slow_down(None)),
        FailureOutcome::SameFailure { lengthened: Some(300.) }
    );
    let held = health(&book, 0, T0 + 20.);
    assert_eq!(
        (held.row, held.hold_until, held.reason),
        (1, Some(T0 + 320.), held_for(FailureReason::SlowDown))
    );
    assert_eq!(
        book.failed(0, T0, T0 + 320., NodeFailure::slow_down(None)),
        FailureOutcome::SameFailure { lengthened: None }
    );
    assert_eq!(health(&book, 0, T0 + 320.).state, NodeState::HoldEnded);
}

// ---- T64.4: the mark ---------------------------------------------------------------------------

#[test]
fn t64_4_a_node_never_checked_is_asked_by_no_request() {
    let book = NodeHealthBook::new(2, NodeHoldSettings::default());
    book.check_passed(1, T0);
    assert_eq!(order(&book, &[0, 1], T0), [1]);
    book.served(0, T0 + 1.);
    book.responded(0, T0 + 1.);
    assert_eq!(order(&book, &[0, 1], T0 + 1.), [1]);
    assert_eq!(health(&book, 0, T0 + 1.).left_out, Some(LeftOutCause::NotChecked));
    assert!(!book.heard_within(0, T0 + 1., 60.), "a left-out node never counts");
    book.check_passed(0, T0 + 2.);
    assert_eq!(order(&book, &[0, 1], T0 + 2.), [0, 1]);
    assert_eq!(health(&book, 0, T0 + 2.).left_out, None);
}

#[test]
fn t64_4_no_failure_and_no_answer_clears_the_mark() {
    let book = checked(3, NodeHoldSettings::default());
    book.failed(0, T0, T0 + 1., failure(FailureReason::WrongChain));
    let marked = health(&book, 0, T0 + 1.);
    assert_eq!(
        (marked.left_out, marked.reason),
        (Some(LeftOutCause::WrongChain), held_for(FailureReason::WrongChain))
    );
    // A late answer to a request sent before the mark was set.
    book.served(0, T0 + 2.);
    book.responded(0, T0 + 3.);
    assert_eq!(health(&book, 0, T0 + 3.), marked);
    // The next check times out: the reason of the hold changes, the mark and its cause stay.
    book.failed(0, T0 + 22., T0 + 27., timeout());
    let after = health(&book, 0, T0 + 27.);
    assert_eq!(
        (after.left_out, after.reason, after.row),
        (Some(LeftOutCause::WrongChain), held_for(FailureReason::Timeout), 2)
    );
    let mut now = T0 + 100.;
    for reason in [
        FailureReason::Unreachable,
        FailureReason::ServerError,
        FailureReason::SlowDown,
        FailureReason::Refused,
        FailureReason::NotFound,
        FailureReason::Lagging,
        FailureReason::WrongKind,
    ] {
        book.failed(0, now - 1., now, failure(reason));
        book.served(0, now + 1.);
        book.responded(0, now + 4000.);
        book.served(0, now + 4001.);
        book.caught_up(0, now + 4001.);
        let after = health(&book, 0, now + 4001.);
        assert_eq!(after.left_out, Some(LeftOutCause::WrongChain), "{reason:?}");
        assert_eq!(after.state, NodeState::HoldEnded, "{reason:?}");
        assert_eq!(order(&book, &[0, 1, 2], now + 4001.), [1, 2], "{reason:?}");
        now += 5000.;
    }
    // Only the family's check does.
    book.check_passed(0, now);
    let after = health(&book, 0, now);
    assert_eq!((after.left_out, after.state, after.row), (None, NodeState::Active, 0));
}

/// R64.2 items 1 and 3 with R64.4 item 2: the failure of an earlier exchange changes neither the hold nor the row, but
/// sets the mark.
#[test]
fn t64_4_an_earlier_exchange_sets_the_mark() {
    for (reason, cause) in [
        (FailureReason::WrongChain, LeftOutCause::WrongChain),
        (FailureReason::WrongKind, LeftOutCause::WrongKind),
    ] {
        for start_left_out in [false, true] {
            let book = if start_left_out {
                NodeHealthBook::new(3, NodeHoldSettings::default())
            } else {
                checked(3, NodeHoldSettings::default())
            };
            book.failed(0, T0, T0 + 10., timeout());
            book.failed(0, T0, T0 + 12., failure(reason));
            let after = health(&book, 0, T0 + 12.);
            assert_eq!(
                (after.left_out, after.reason, after.row, after.hold_until),
                (Some(cause), held_for(FailureReason::Timeout), 1, Some(T0 + 30.))
            );
        }
    }
}

#[test]
fn t64_4_the_checks_that_are_due_name_the_left_out_nodes() {
    let book = NodeHealthBook::new(3, NodeHoldSettings::default());
    assert!(book.order(&[0, 1, 2], T0).is_empty());
    assert_eq!(book.due_checks(T0), [0, 1, 2]);
    for (node, reason) in [
        (0, FailureReason::WrongChain),
        (1, FailureReason::WrongKind),
        (2, FailureReason::Unreachable),
    ] {
        book.failed(node, T0, T0 + f64::from(node as u32), failure(reason));
    }
    assert!(book.due_checks(T0 + 19.).is_empty(), "none while its hold runs");
    assert_eq!(book.due_checks(T0 + 21.), [0, 1]);
    assert_eq!(book.due_checks(T0 + 22.), [0, 1, 2]);
    assert!(book.order(&[0, 1, 2], T0 + 22.).is_empty());
    // A checked node is due when its hold has ended, and no longer when it has passed.
    book.check_passed(1, T0 + 23.);
    assert_eq!(book.due_checks(T0 + 23.), [0, 2]);
    book.failed(1, T0 + 24., T0 + 25., timeout());
    assert_eq!(book.due_checks(T0 + 44.), [0, 2]);
    assert_eq!(book.due_checks(T0 + 45.), [0, 1, 2]);
}

/// A passed check clears the mark during a `slow_down` hold and leaves the hold as it is (R64.4 item 5).
#[test]
fn t64_4_a_passed_check_does_not_cut_a_slow_down_short() {
    let book = NodeHealthBook::new(3, NodeHoldSettings::default());
    book.failed(0, T0, T0, NodeFailure::slow_down(None));
    book.check_passed(0, T0 + 10.);
    let after = health(&book, 0, T0 + 10.);
    assert_eq!((after.left_out, after.hold_until), (None, Some(T0 + 300.)));
    assert_eq!(order(&book, &[0], T0 + 10.), [0]);
}

/// A check that takes its verdict back leaves the node out without a hold (R64.2).
#[test]
fn t64_4_a_node_can_be_left_out_without_a_hold() {
    let book = checked(2, NodeHoldSettings::default());
    book.leave_out(0, LeftOutCause::NotChecked);
    assert_eq!(order(&book, &[0, 1], T0), [1]);
    assert_eq!(
        (health(&book, 0, T0).state, health(&book, 0, T0).left_out),
        (NodeState::Active, Some(LeftOutCause::NotChecked))
    );
    book.leave_out(0, LeftOutCause::WrongChain);
    book.leave_out(0, LeftOutCause::NotChecked);
    book.leave_out(0, LeftOutCause::WrongKind);
    assert_eq!(health(&book, 0, T0).left_out, Some(LeftOutCause::WrongChain));
    assert_eq!(book.due_checks(T0), [0]);
    book.check_passed(0, T0);
    assert_eq!(order(&book, &[0, 1], T0), [0, 1]);
}

// ---- T64.5: order ------------------------------------------------------------------------------

#[test]
fn t64_5_active_nodes_then_ended_holds_then_holds_by_their_end() {
    let book = checked(7, NodeHoldSettings::default());
    // 0 and 5: holds that have ended; 1, 3 and 6: on hold until 350, 340 and 345; 2 and 4: active.
    book.failed(0, T0, T0 + 1., timeout());
    book.failed(5, T0, T0 + 2., timeout());
    book.failed(1, T0, T0 + 50., NodeFailure::slow_down(None));
    book.failed(3, T0, T0 + 40., NodeFailure::slow_down(None));
    book.failed(6, T0, T0 + 45., NodeFailure::slow_down(None));
    let now = T0 + 60.;
    let item = |node, check_first| OrderedNode { node, check_first };
    assert_eq!(book.order(&[0, 1, 2, 3, 4, 5, 6], now), [
        item(2, false),
        item(4, false),
        item(0, true),
        item(5, true),
        item(3, false),
        item(6, false),
        item(1, false),
    ]);
    // Another list over the same record keeps its own order, and a part of the nodes stays a part.
    assert_eq!(order(&book, &[6, 5, 4, 3, 2, 1, 0], now), [4, 2, 5, 0, 3, 6, 1]);
    assert_eq!(order(&book, &[1, 3], now), [3, 1]);
    assert_eq!(order(&book, &[1], now), [1], "a hold alone makes no list empty");
}

#[test]
fn t64_5_holds_that_end_together_keep_the_order_of_the_list() {
    let book = checked(3, NodeHoldSettings::default());
    (0..3).for_each(|node| {
        book.failed(node, T0, T0 + 1., timeout());
    });
    assert_eq!(order(&book, &[2, 0, 1], T0 + 2.), [2, 0, 1]);
}

#[test]
fn an_unknown_index_changes_nothing_and_is_in_no_answer() {
    let book = checked(1, NodeHoldSettings::default());
    assert_eq!(book.failed(7, T0, T0, timeout()), FailureOutcome::SameFailure {
        lengthened: None
    });
    book.served(7, T0);
    book.check_passed(7, T0);
    assert_eq!(book.set_aside(7, T0), None);
    assert_eq!(order(&book, &[7, 0], T0), [0]);
    assert!(book.health(7, T0).is_none() && !book.heard_within(7, T0, 60.));
    assert_eq!(book.snapshot(T0).len(), 1);
}

// ---- what ends a hold (R64.6) ------------------------------------------------------------------

#[test]
fn r64_6_what_ends_a_hold_by_its_reason() {
    #[derive(Clone, Copy, Debug)]
    enum Event {
        Served,
        ServedSameKind,
        ServedOtherKind,
        Responded,
        CheckPassed,
        CaughtUp,
    }
    use Event::*;
    use FailureReason::*;
    let cases = [
        (Unreachable, vec![Served, ServedOtherKind, Responded, CheckPassed]),
        (Timeout, vec![Served, ServedOtherKind, Responded, CheckPassed]),
        (ServerError, vec![Served, ServedOtherKind, Responded, CheckPassed]),
        (SlowDown, vec![]),
        (Refused, vec![ServedSameKind, CheckPassed]),
        (NotFound, vec![ServedSameKind, CheckPassed]),
        (Lagging, vec![CaughtUp]),
    ];
    for (reason, ending) in cases {
        for event in [
            Served,
            ServedSameKind,
            ServedOtherKind,
            Responded,
            CheckPassed,
            CaughtUp,
        ] {
            let book = checked(3, NodeHoldSettings::default());
            book.failed(0, T0, T0, failure(reason).to_request("logs"));
            let now = T0 + 1.;
            match event {
                Served => book.served(0, now),
                ServedSameKind => book.served_request(0, now, "logs"),
                ServedOtherKind => book.served_request(0, now, "height"),
                Responded => book.responded(0, now),
                CheckPassed => book.check_passed(0, now),
                CaughtUp => book.caught_up(0, now),
            }
            let same_for_all = matches!(reason, Unreachable | Timeout | ServerError);
            let ends =
                ending.iter().any(|e| *e as u8 == event as u8) || (same_for_all && matches!(event, ServedSameKind));
            let after = health(&book, 0, now);
            let expected = if ends {
                (NodeState::Active, 0)
            } else {
                (NodeState::OnHold, 1)
            };
            assert_eq!((after.state, after.row), expected, "{reason:?} {event:?}");
        }
        // Once its time has passed, a passed check brings the node back whatever the reason was (R64.6 item 2).
        let book = checked(3, NodeHoldSettings::default());
        book.failed(0, T0, T0, failure(reason));
        assert!(book.order(&[0], T0 + 300.)[0].check_first, "{reason:?}");
        book.check_passed(0, T0 + 300.);
        assert_eq!(health(&book, 0, T0 + 300.).state, NodeState::Active, "{reason:?}");
    }
}

/// A family that does not name the kinds of its requests has requests of one kind only.
#[test]
fn r64_6_refused_without_a_kind_is_ended_by_any_result() {
    let book = checked(3, NodeHoldSettings::default());
    book.failed(0, T0, T0, failure(FailureReason::Refused));
    book.responded(0, T0 + 1.);
    assert_eq!(health(&book, 0, T0 + 1.).state, NodeState::OnHold);
    book.served(0, T0 + 2.);
    assert_eq!(health(&book, 0, T0 + 2.).state, NodeState::Active);
}

/// R64.6 item 4: a result counts as heard from, an error about the request and a passed check do not.
#[test]
fn r64_6_heard_within_counts_results_only() {
    let book = checked(1, NodeHoldSettings::default());
    book.responded(0, T0);
    book.check_passed(0, T0);
    assert!(!book.heard_within(0, T0, 60.));
    book.served(0, T0);
    book.responded(0, T0 + 59.);
    assert!(book.heard_within(0, T0 + 59.9, 60.));
    assert!(!book.heard_within(0, T0 + 60., 60.));
    // A hold does not change it, the mark does.
    book.failed(0, T0 + 1., T0 + 2., timeout());
    assert!(book.heard_within(0, T0 + 3., 60.));
    book.failed(0, T0 + 1., T0 + 4., failure(FailureReason::WrongKind));
    assert!(!book.heard_within(0, T0 + 5., 60.));
}

// ---- what a family with a row of its own needs (ch.38, status note of 2026-12-15, items (b) to (d)) ------------

#[test]
fn a_connection_that_is_the_check_ends_the_hold_and_keeps_the_row() {
    let book = NodeHealthBook::with_check_on_connect(0, NodeHoldSettings::default());
    assert_eq!((book.add_node(), book.add_node(), book.add_node()), (0, 1, 2));
    assert_eq!(
        order(&book, &[2, 1, 0], T0),
        [2, 1, 0],
        "whoever connects a node checks it"
    );
    assert!(book.due_checks(T0).is_empty());

    book.failed(0, T0, T0 + 1., failure(FailureReason::WrongKind));
    assert_eq!(order(&book, &[0, 1, 2], T0 + 1.), [1, 2]);
    assert_eq!(book.due_checks(T0 + 21.), [0]);
    book.check_passed_keep_row(0, T0 + 22.);
    let connected = health(&book, 0, T0 + 22.);
    assert_eq!(
        (connected.left_out, connected.state, connected.row),
        (None, NodeState::Active, 1)
    );
    // An answered request does not start such a row over either: no hold is left that it could end.
    book.served(0, T0 + 23.);
    assert_eq!(
        book.failed(0, T0 + 21.5, T0 + 24., failure(FailureReason::Unreachable)),
        FailureOutcome::NewHold { secs: 40., row: 2 }
    );
    book.check_passed_keep_row(0, T0 + 70.);
    assert_eq!(
        book.failed_in_new_row(0, T0 + 69., T0 + 110., failure(FailureReason::Unreachable)),
        FailureOutcome::NewHold { secs: 20., row: 1 }
    );
    // A failure that belongs to one counted already changes no row, also not by starting it over.
    assert_eq!(
        book.failed(0, T0 + 111., T0 + 112., failure(FailureReason::Unreachable)),
        FailureOutcome::NewHold { secs: 20., row: 2 }
    );
    assert_eq!(
        book.failed_in_new_row(0, T0 + 111., T0 + 113., failure(FailureReason::Unreachable)),
        FailureOutcome::SameFailure { lengthened: None }
    );
    assert_eq!(health(&book, 0, T0 + 113.).row, 2);
}

#[test]
fn a_new_row_without_a_hold_takes_the_first_place() {
    let book = checked(3, NodeHoldSettings::default());
    fail_in_a_row(&book, 0, 3, T0, &timeout());
    let now = T0 + 70.;
    assert_eq!(health(&book, 0, now).state, NodeState::OnHold);
    book.new_row_without_hold(0, now);
    let after = health(&book, 0, now);
    assert_eq!((after.state, after.row), (NodeState::Active, 1));
    assert_eq!(book.failed(0, now, now + 1., timeout()), FailureOutcome::NewHold {
        secs: 40.,
        row: 2
    });
}

#[test]
fn a_node_set_aside_is_on_hold_for_the_start_length() {
    let book = checked(3, NodeHoldSettings::default());
    let (_, last) = fail_in_a_row(&book, 0, 4, T0, &timeout());
    book.check_passed_keep_row(0, last + 1.);
    assert_eq!(book.set_aside(0, last + 2.), Some(20.));
    let after = health(&book, 0, last + 2.);
    assert_eq!(
        (after.state, after.reason, after.row, after.last_failure),
        (NodeState::OnHold, Some(HoldReason::SetAside), 1, None)
    );
    book.served(0, last + 3.);
    assert_eq!(health(&book, 0, last + 3.).state, NodeState::Active);
}

#[test]
fn neither_a_new_row_nor_setting_aside_cuts_a_slow_down_short() {
    let book = checked(3, NodeHoldSettings::default());
    book.failed(0, T0, T0, NodeFailure::slow_down(None));
    book.new_row_without_hold(0, T0 + 10.);
    assert_eq!(until(&book, 0, T0 + 10.), T0 + 300.);
    assert_eq!(book.set_aside(0, T0 + 100.), Some(200.));
    let after = health(&book, 0, T0 + 100.);
    assert_eq!(
        (after.hold_until, after.reason),
        (Some(T0 + 300.), held_for(FailureReason::SlowDown))
    );
}

// ---- T64.6: mapping ----------------------------------------------------------------------------

#[test]
fn t64_6_http_answers() {
    use FailureReason::*;
    let rpc = |code: i64, message: &str| {
        json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": code, "message": message } }).to_string()
    };
    let result = json!({ "jsonrpc": "2.0", "id": 1, "result": "0x1" }).to_string();
    let reverted = rpc(3, "execution reverted");
    let limited = rpc(-32005, "project rate limit exceeded");
    let batch = format!("[{result},{reverted},{limited}]");
    let batch_about_request = format!("[{result},{reverted}]");
    let oversized = format!("{}{limited}", " ".repeat(FAILURE_BODY_BOUND));
    let page = "<html>too many requests</html>".to_owned();
    let empty = String::new();
    // Status, `Retry-After`, body, the reason for a request and for the check.
    let cases: Vec<(u16, Option<&str>, &str, Option<FailureReason>, Option<FailureReason>)> = vec![
        (200, None, &page, None, None),
        (200, Some("5"), &empty, None, None),
        (301, None, &empty, Some(ServerError), Some(WrongKind)),
        (429, None, &empty, Some(SlowDown), Some(SlowDown)),
        (429, None, &reverted, Some(SlowDown), Some(SlowDown)),
        (500, None, &empty, Some(ServerError), Some(ServerError)),
        // A JSON-RPC error in the body of a 500 decides; a 500 without one, and every other 5xx, is the node's failure.
        (500, None, &reverted, None, Some(WrongKind)),
        (500, None, &limited, Some(SlowDown), Some(SlowDown)),
        (500, None, &batch, Some(SlowDown), Some(SlowDown)),
        (500, None, &batch_about_request, None, Some(WrongKind)),
        (500, None, &result, Some(ServerError), Some(ServerError)),
        (500, None, &page, Some(ServerError), Some(ServerError)),
        (500, Some("5"), &reverted, Some(SlowDown), Some(SlowDown)),
        (502, None, &page, Some(ServerError), Some(ServerError)),
        (503, None, &reverted, Some(ServerError), Some(ServerError)),
        (503, None, &empty, Some(ServerError), Some(ServerError)),
        (503, Some("5"), &empty, Some(SlowDown), Some(SlowDown)),
        (503, Some("unreadable"), &empty, Some(SlowDown), Some(SlowDown)),
        (504, None, &empty, Some(ServerError), Some(ServerError)),
        (408, None, &empty, Some(ServerError), Some(ServerError)),
        (401, None, &empty, Some(Refused), Some(Refused)),
        (403, None, &empty, Some(Refused), Some(Refused)),
        (403, None, &reverted, Some(Refused), Some(Refused)),
        (403, Some("5"), &empty, Some(SlowDown), Some(SlowDown)),
        (404, None, &empty, Some(NotFound), Some(NotFound)),
        (404, None, &limited, Some(NotFound), Some(NotFound)),
        // The codes the table does not name give no hold; the check has failed with them.
        (400, None, &empty, None, Some(WrongKind)),
        (405, None, &empty, None, Some(WrongKind)),
        (410, None, &empty, None, Some(WrongKind)),
        (413, None, &empty, None, Some(WrongKind)),
        (422, None, &empty, None, Some(WrongKind)),
        (451, None, &empty, None, Some(WrongKind)),
        (400, Some("5"), &empty, Some(SlowDown), Some(SlowDown)),
        // The text of a body that is no JSON-RPC answer is not read.
        (400, None, &page, None, Some(WrongKind)),
        // A JSON-RPC answer in the body decides.
        (400, None, &reverted, None, Some(WrongKind)),
        (400, None, &limited, Some(SlowDown), Some(SlowDown)),
        (413, None, &limited, Some(SlowDown), Some(SlowDown)),
        (400, None, &result, None, None),
        (400, None, &batch, Some(SlowDown), Some(SlowDown)),
        (400, None, &batch_about_request, None, Some(WrongKind)),
        // The body is read up to the bound.
        (400, None, &oversized, None, Some(WrongKind)),
    ];
    let mut wrong = Vec::new();
    for (status, retry_after, body, request, check) in cases {
        for (to, expected) in [(AnswerTo::Request, request), (AnswerTo::Check, check)] {
            let failure = classify_http(status, retry_after, body.as_bytes(), T0, to);
            let reason = failure.as_ref().map(|f| f.reason);
            if reason != expected {
                wrong.push(format!(
                    "{status} {retry_after:?} {body:.80} {to:?}: {reason:?}, not {expected:?}"
                ));
            }
            if failure.map_or(false, |f| f.named_secs.is_some()) {
                assert_eq!(retry_after, Some("5"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert_eq!(undecodable_answer(AnswerTo::Request).reason, ServerError);
    assert_eq!(undecodable_answer(AnswerTo::Check).reason, WrongKind);
}

/// R64.3 item 2: where a JSON-RPC error in the body of a failure answer decides, the caller gets that error, and only
/// there.
#[test]
fn t64_6_the_error_in_the_body_is_the_answer_where_it_decides() {
    let reverted = json!({ "code": 3, "message": "execution reverted", "data": "0x08c379a0" });
    let one = json!({ "jsonrpc": "2.0", "id": 1, "error": reverted }).to_string();
    let result = json!({ "jsonrpc": "2.0", "id": 1, "result": "0x1" }).to_string();
    let limited = json!({ "jsonrpc": "2.0", "id": 3, "error": { "code": -32005, "message": "rate limit" } });
    let batch = format!("[{result},{one},{limited}]");
    let bare = json!({ "error": { "code": -32000 } }).to_string();
    let error = |code, message: &str, data| {
        Some(JsonRpcError {
            code,
            message: message.to_owned(),
            data,
        })
    };
    let revert = || error(3, "execution reverted", Some(json!("0x08c379a0")));
    let cases = [
        (500, None, one.as_str(), revert()),
        (400, None, one.as_str(), revert()),
        (413, None, one.as_str(), revert()),
        (400, None, batch.as_str(), revert()),
        (400, None, bare.as_str(), error(-32000, "", None)),
        // No error in the body, or a status that decides itself.
        (500, None, result.as_str(), None),
        (400, None, result.as_str(), None),
        (400, None, "a page", None),
        (200, None, one.as_str(), None),
        (401, None, one.as_str(), None),
        (403, None, one.as_str(), None),
        (404, None, one.as_str(), None),
        (408, None, one.as_str(), None),
        (429, None, one.as_str(), None),
        (502, None, one.as_str(), None),
        (503, None, one.as_str(), None),
        (500, Some("5"), one.as_str(), None),
        (400, Some("5"), one.as_str(), None),
    ];
    for (status, retry_after, body, expected) in cases {
        let answer = json_rpc_error_of_http(status, retry_after, body.as_bytes());
        assert_eq!(answer, expected, "{status} {retry_after:?} {body:.40}");
    }
}

#[test]
fn t64_6_json_rpc_errors() {
    let cases = [
        (429, "", true),
        (429, "compute units exceeded", true),
        (-32005, "Too Many Requests", true),
        (-32005, "daily request count exceeded, request rate limited", true),
        (-32000, "Rate limit reached", true),
        (-32000, "rate-limited", true),
        (-32000, "you may send 10 requests per second", true),
        (-32000, "more than 25 requests/second", true),
        (-32000, "quota of 100 req/min used up", true),
        (-32000, "60 requests per 10 seconds", true),
        // -32005 alone, and the words "limit" and "exceed" alone, are about the request.
        (-32005, "", false),
        (-32005, "query returned more than 10000 results", false),
        (-32005, "limit exceeded", false),
        (-32000, "block range limit exceeded", false),
        (-32000, "separate limits apply to this call", false),
        (-32000, "exceeds the gas limit of 30000000", false),
        (-32601, "the method does not exist", false),
        (3, "execution reverted", false),
        (-32000, "already known", false),
        (-32000, "at most 100 requests per batch", false),
    ];
    for (code, message, slow_down) in cases {
        let expected = slow_down.then(|| NodeFailure::slow_down(None));
        assert_eq!(
            classify_json_rpc(code, message, AnswerTo::Request),
            expected,
            "{code} {message}"
        );
        assert_eq!(
            classify_json_rpc(code, message, AnswerTo::Check),
            Some(expected.unwrap_or(failure(FailureReason::WrongKind))),
            "{code} {message}"
        );
    }
}

// ---- T64.7: settings ---------------------------------------------------------------------------

#[test]
fn t64_7_absent_and_null_keys_take_the_defaults() {
    let default = NodeHoldSettings::default();
    assert_eq!(
        (default.start, default.cap, default.slow_down),
        (
            Duration::from_secs(20),
            Duration::from_secs(3600),
            Duration::from_secs(300)
        )
    );
    for conf in [
        json!({}),
        json!({ "node_hold_start_s": null }),
        json!({ "node_hold_start_s": null, "node_hold_cap_s": null }),
        json!({ "node_hold_start_s": 20, "node_hold_cap_s": 3600 }),
    ] {
        assert_eq!(NodeHoldSettings::from_conf(&conf), Ok(default), "{conf}");
    }
    let equal = NodeHoldSettings::from_conf(&json!({ "node_hold_start_s": 7, "node_hold_cap_s": 7 })).unwrap();
    assert_eq!(
        (equal.start, equal.cap),
        (Duration::from_secs(7), Duration::from_secs(7))
    );
}

#[test]
fn t64_7_other_values_are_refused_with_the_key_and_the_value() {
    for value in [
        json!(0),
        json!(-1),
        json!(1.5),
        json!(20.0),
        json!("20"),
        json!(true),
        json!([20]),
    ] {
        for key in [NODE_HOLD_START_KEY, NODE_HOLD_CAP_KEY] {
            let err = NodeHoldSettings::from_conf(&json!({ key: value })).unwrap_err();
            assert_eq!(err.key, key, "{value}");
            let text = err.to_string();
            assert!(
                text.starts_with(&format!("invalid value {value} for the configuration key \"{key}\"")),
                "{text}"
            );
        }
    }
    // A start above the cap; a key that is absent takes part with its default, and the key that was set is named.
    for (conf, key, value) in [
        (
            json!({ "node_hold_start_s": 61, "node_hold_cap_s": 60 }),
            NODE_HOLD_START_KEY,
            "61",
        ),
        (json!({ "node_hold_start_s": 3601 }), NODE_HOLD_START_KEY, "3601"),
        (json!({ "node_hold_cap_s": 19 }), NODE_HOLD_CAP_KEY, "19"),
    ] {
        let err = NodeHoldSettings::from_conf(&conf).unwrap_err();
        assert_eq!(err.key, key, "{conf}");
        let text = err.to_string();
        assert!(
            text.contains(&format!("invalid value {value} for the configuration key \"{key}\"")),
            "{text}"
        );
    }
}
