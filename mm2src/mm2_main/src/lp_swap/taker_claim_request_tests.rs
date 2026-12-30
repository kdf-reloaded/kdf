//! A call of `recover_funds_of_swap` for a legacy taker swap whose run still claims the maker payment: the call asks
//! the run for a try, the run stays the only sender, and its own tries keep their times.
//!
//! The runs are those of the parent module, with a pace whose pauses a test can step into.

use super::*;
use crate::mm2::lp_swap::claim_request::{Asked, ClaimStage, NoClaim, TryEnd, RECORDED_TX_IS_WITH_THE_RUN};
use crate::mm2::lp_swap::maker_swap::MakerSwapEvent;
use crate::mm2::lp_swap::recovery_status::{RecoveryPreview, SwapRecoveryStatusRequest};
use crate::mm2::lp_swap::swap_lock::LockOutcome;
use crate::mm2::lp_swap::swap_rpc::{answer_of_running_claim, recovery_preview};
use crate::mm2::lp_swap::swap_v2_common::{RecoveryInFlight, RECOVERY_IN_FLIGHT};
use crate::mm2::lp_swap::terminal_report_tests::{record as built_record, Outcome, Role};
use crate::mm2::lp_swap::{recover_funds_of_swap, register_running_swap_for_test, swap_recovery_status_core};
use coins::{CoinsContext, TransactionFut};
use db_common::sqlite::rusqlite::Connection;
use futures::channel::oneshot;
use futures::future::{join, poll_fn};
use futures::TryFutureExt;
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::task::Poll;

/// What a test does at each second of a pause, from the clock. `true` holds the clock still and asks again, so that
/// another future of the test can go on.
type AtStep = Box<dyn FnMut(u64) -> bool>;
/// What a test does at each read of the clock.
type AtClock = Box<dyn FnMut(u64)>;

thread_local! {
    static AT_STEP: RefCell<Option<AtStep>> = const { RefCell::new(None) };
    static AT_CLOCK: RefCell<Option<AtClock>> = const { RefCell::new(None) };
}

fn at_each_step(hook: impl FnMut(u64) -> bool + 'static) { AT_STEP.with(|at| *at.borrow_mut() = Some(Box::new(hook))) }

fn step_is_held() -> bool { AT_STEP.with(|at| at.borrow_mut().as_mut().is_some_and(|hook| hook(clock()))) }

/// Lets the other futures of the test run once.
async fn yield_once() {
    let mut yielded = false;
    poll_fn(|cx| {
        if std::mem::replace(&mut yielded, true) {
            return Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

/// [`scripted_pace`] with the steps of [`at_each_step`].
fn pace() -> ClaimWaitPacing {
    ClaimWaitPacing {
        pause_step: |secs| {
            async move {
                while step_is_held() {
                    yield_once().await;
                }
                advance(secs as u64);
                yield_once().await;
            }
            .boxed()
        },
        ..scripted_pace()
    }
}

/// The swap of `node` as its run holds it, and the next step.
fn start(node: &Node) -> (Arc<TakerSwap>, TakerSwapCommand) {
    let (swap, command) = node.load();
    (Arc::new(swap), command)
}

fn run(swap: &TakerSwap, command: TakerSwapCommand, follow: KeptSendPacing) -> Vec<TakerSwapEvent> {
    block_on(drive_at(swap, command, follow, pace()))
}

fn ask(swap: &TakerSwap) -> oneshot::Receiver<TryEnd> {
    match swap.claim_requests.ask_for_try() {
        Asked::Waits(answer) => answer,
        Asked::NotHere => panic!("the run is in no claim stage"),
        Asked::Refused(reason) => panic!("no try follows: {reason:?}"),
    }
}

/// The requests of a test, in order.
#[derive(Clone, Default)]
struct Calls(Rc<RefCell<Vec<oneshot::Receiver<TryEnd>>>>);

impl Calls {
    fn push(&self, call: oneshot::Receiver<TryEnd>) { self.0.borrow_mut().push(call) }

    /// The answers; each request has one.
    fn ends(&self) -> Vec<TryEnd> {
        let mut calls = self.0.borrow_mut();
        let ends = calls.iter_mut().map(|call| call.try_recv());
        ends.map(|end| {
            end.expect("a request was lost")
                .expect("a request is still waiting for its answer")
        })
        .collect()
    }
}

/// Asks the run for a try at each of the moments `at` of its pauses.
fn ask_at(swap: &Arc<TakerSwap>, at: impl IntoIterator<Item = u64>) -> Calls {
    let calls = Calls::default();
    let (asked, swap) = (calls.clone(), swap.clone());
    let mut at: VecDeque<u64> = at.into_iter().collect();
    at_each_step(move |now| {
        if at.front().is_some_and(|next| *next <= now) {
            at.pop_front();
            asked.push(ask(&swap));
        }
        false
    });
    calls
}

fn failed_send() -> Result<TransactionEnum, TransactionErr> { Err(no_tx_error()) }

fn send_failed(next_try_at: u64) -> TryEnd {
    Err(NoClaim::SendFailed {
        kind: "the send of the claim ended with an error".to_owned(),
        next_try_at,
    })
}

// ---- a try on request ----

/// A request in the pause after the third failed try: one look and one send, whose transaction is the answer and the
/// one claim of the record.
#[test]
fn a_request_in_a_pause_gives_one_look_and_one_send() {
    let entered = start_clock();
    let node = Node::new(entered + 100 * HOUR);
    script(Chain {
        sends: [failed_send(), failed_send(), failed_send(), Ok(tx(4))].into(),
        then_read: confirms(&[4]),
        ..Default::default()
    });
    let (swap, command) = start(&node);
    let calls = ask_at(&swap, [entered + 35]);
    assert_eq!(run(&swap, command, followed::QUICK), claimed_by(4));
    assert_eq!(ops(), [SEND, "look", SEND, "look", SEND, "look", SEND, "read"]);
    assert_eq!(times_of(SEND), [0, 15, 30, 36].map(|secs| entered + secs));
    assert_eq!(calls.ends(), [Ok(tx(4))]);
    let record = node.record();
    let claims = record
        .events
        .iter()
        .filter(|saved| matches!(saved.event, TakerSwapEvent::MakerPaymentSpent(_)));
    assert_eq!(claims.count(), 1);
}

/// CRD ch.51 T91 (§51.6M, status note of 2026-12-29, item 3): the answer to a request whose try a server refused for a
/// signature of the claim names the kind by the phrase, for the coin of the claim, and holds no part of the server
/// text.
#[test]
fn t91_a_requested_claim_refused_for_its_signatures_answers_the_phrase() {
    use crate::mm2::lp_swap::kept_send_follow::scripted::{assert_no_server_text, refused_by_server,
                                                          refused_signature_reasons};

    for (reason, group) in refused_signature_reasons() {
        let entered = start_clock();
        let node = Node::new(entered + 100 * HOUR);
        let refused = Err(TransactionErr::Plain(refused_by_server(reason)));
        script(Chain {
            sends: [failed_send(), failed_send(), failed_send(), refused, Ok(tx(5))].into(),
            then_read: confirms(&[5]),
            ..Default::default()
        });
        let (swap, command) = start(&node);
        let calls = ask_at(&swap, [entered + 35]);
        assert_eq!(run(&swap, command, followed::QUICK), claimed_by(5));
        let phrase = group.phrase(swap.maker_coin.ticker());
        let ends = calls.ends();
        assert!(
            matches!(&ends[..], [Err(NoClaim::SendFailed { kind, .. })] if *kind == phrase),
            "the answer to the request does not name the refusal of the signatures by the phrase"
        );
        if let [Err(end)] = &ends[..] {
            assert_no_server_text(&end.text(swap.maker_coin.ticker()));
        }
    }
}

/// CRD ch.51 T91 (§51.6M, status note of 2026-12-29, item 3, the maintainer's decision of 2026-12-29): the answer to a
/// request whose try was sent again at a raised fee and then refused for its signature type names the phrase first,
/// and the kind for the fee after it, and holds no part of the server text.
#[test]
fn t91_a_requested_claim_refused_for_its_fee_and_its_signature_type_answers_the_phrase_first() {
    use crate::mm2::lp_swap::kept_send_follow::scripted::{assert_no_server_text, refused_by_server};
    use coins::utxo::utxo_common::SignatureRefusal;

    let clause = "(fee below the node's minimum: sent again at 3895 base units per kilobyte and refused again)";
    let entered = start_clock();
    let node = Node::new(entered + 100 * HOUR);
    let refused = Err(TransactionErr::Plain(format!(
        "{} {clause}",
        refused_by_server("old-style-sig-fork-id")
    )));
    script(Chain {
        sends: [failed_send(), failed_send(), failed_send(), refused, Ok(tx(5))].into(),
        then_read: confirms(&[5]),
        ..Default::default()
    });
    let (swap, command) = start(&node);
    let calls = ask_at(&swap, [entered + 35]);
    assert_eq!(run(&swap, command, followed::QUICK), claimed_by(5));
    let ticker = swap.maker_coin.ticker();
    let first = format!("{}; ", SignatureRefusal::SignatureType.phrase(ticker));
    let fee = format!("the claim was refused for its fee {clause}");
    let ends = calls.ends();
    let kind = match &ends[..] {
        [Err(NoClaim::SendFailed { kind, .. })] => kind.clone(),
        _ => panic!("the request was not answered with the failed send"),
    };
    assert!(
        kind.strip_prefix(&first).is_some_and(|rest| rest.starts_with(&fee)),
        "the answer does not name the phrase first and the kind for the fee after it"
    );
    if let [Err(end)] = &ends[..] {
        assert_no_server_text(&end.text(ticker));
    }
}

/// A request while the run looks, and one while it sends: no further try, and the end of the running one is the answer
/// of both.
#[test]
fn a_request_in_a_try_gets_the_end_of_that_try() {
    let entered = start_clock();
    let node = Node::new(entered + 100 * HOUR);
    let (swap, command) = start(&node);
    let calls = Calls::default();
    let (at_look, at_send) = ((swap.clone(), calls.clone()), (swap.clone(), calls.clone()));
    script(Chain {
        then_look: Some(Box::new(move |_| {
            at_look.1.push(ask(&at_look.0));
            Look::Nothing
        })),
        then_send: Some(Box::new(move |_, number| match number {
            1 => failed_send(),
            _ => {
                at_send.1.push(ask(&at_send.0));
                Ok(tx(number))
            },
        })),
        then_read: confirms(&[2]),
        ..Default::default()
    });
    assert_eq!(run(&swap, command, followed::QUICK), claimed_by(2));
    assert_eq!(ops(), [SEND, "look", SEND, "read"]);
    assert_eq!(times_of(SEND), [entered, entered + 15]);
    assert_eq!(calls.ends(), [Ok(tx(2)), Ok(tx(2))]);
}

/// A thousand pauses in a row with a request at the moment each of them ends, after the pause has looked for one: the
/// try that follows serves it.
#[test]
fn a_request_at_the_end_of_a_pause_is_served_by_the_next_try() {
    const REQUESTS: usize = 1_000;
    const PAUSE: u64 = 15 * MINUTE;
    let entered = start_clock();
    let node = Node::new(entered + 100_000 * HOUR);
    let (swap, command) = start(&node);
    let sent_at = Rc::new(Cell::new(0));
    let asked_at = Rc::new(RefCell::new(Vec::new()));
    let calls = Calls::default();
    let (sent, ctx) = (sent_at.clone(), node.ctx.clone());
    let asked = asked_at.clone();
    script(Chain {
        then_send: Some(Box::new(move |now, _| {
            sent.set(now);
            if asked.borrow().len() == REQUESTS {
                ctx.stop().unwrap();
            }
            failed_send()
        })),
        ..Default::default()
    });
    let hook = {
        let (swap, calls, asked_at) = (swap.clone(), calls.clone(), asked_at.clone());
        move |now| {
            let pause_ends = swap.claim_requests.stage() == ClaimStage::Pausing && now == sent_at.get() + PAUSE;
            if pause_ends && asked_at.borrow().last() != Some(&now) {
                asked_at.borrow_mut().push(now);
                calls.push(ask(&swap));
            }
        }
    };
    AT_CLOCK.with(|at| *at.borrow_mut() = Some(Box::new(hook)));
    let pace = ClaimWaitPacing {
        now_secs: || {
            let now = clock();
            AT_CLOCK.with(|at| at.borrow_mut().as_mut().unwrap()(now));
            now
        },
        // The pauses of the first tries are shorter; the steps end none of them 15 minutes after its try.
        pause_step: |_| {
            advance(5 * MINUTE);
            futures::future::ready(()).boxed()
        },
        ..scripted_pace()
    };
    block_on(drive_at(&swap, command, followed::QUICK, pace));
    let expected: Vec<TryEnd> = asked_at.borrow().iter().map(|at| send_failed(at + PAUSE)).collect();
    assert_eq!(expected.len(), REQUESTS);
    assert_eq!(calls.ends(), expected);
    AT_CLOCK.with(|at| at.borrow_mut().take());
}

/// A caller that went away ends no pause.
#[test]
fn a_caller_that_went_away_starts_no_try() {
    let entered = start_clock();
    let node = Node::new(entered + 100 * HOUR);
    script(Chain {
        sends: [failed_send(), failed_send(), Ok(tx(3))].into(),
        then_read: confirms(&[3]),
        ..Default::default()
    });
    let (swap, command) = start(&node);
    let asking = swap.clone();
    let gone = Rc::new(Cell::new(0));
    let count = gone.clone();
    at_each_step(move |_| {
        if asking.claim_requests.stage() == ClaimStage::Pausing {
            drop(ask(&asking));
            count.set(count.get() + 1);
        }
        false
    });
    assert_eq!(run(&swap, command, followed::QUICK), claimed_by(3));
    assert!(gone.get() > 20);
    assert_eq!(times_of(SEND), [0, 15, 30].map(|secs| entered + secs));
}

// ---- the node's own tries keep their times ----

/// Ten calls in the pause after the third try, then the planned try at its moment and 120 seconds after it, as without
/// the calls. The count of the tries holds the requested ones.
#[test]
fn ten_calls_leave_the_planned_try_and_the_pause_after_it() {
    let entered = start_clock();
    let node = Node::new(entered + 100 * HOUR);
    let path = my_swap_file_path(&node.ctx, &node.uuid);
    let shown = Rc::new(RefCell::new(Vec::new()));
    let seen = shown.clone();
    script(Chain {
        then_send: Some(Box::new(move |_, number| match number {
            15 => Ok(tx(15)),
            _ => failed_send(),
        })),
        then_look: Some(Box::new(move |_| {
            seen.borrow_mut().extend(tries_in(&path));
            Look::Nothing
        })),
        then_read: confirms(&[15]),
        ..Default::default()
    });
    let (swap, command) = start(&node);
    let calls = ask_at(&swap, (0..10).map(|call| entered + 35 + call));
    assert_eq!(run(&swap, command, followed::QUICK), claimed_by(15));
    assert_eq!(node.record().is_success(), Ok(true));

    let planned = entered + 90;
    assert_eq!(calls.ends(), vec![send_failed(planned); 10]);
    let sends = times_of(SEND);
    let requested: Vec<u64> = (0..10).map(|call| entered + 36 + call).collect();
    assert_eq!(sends[..3], [0, 15, 30].map(|secs| entered + secs));
    assert_eq!(sends[3..13], requested);
    assert_eq!(sends[13..], [planned, planned + 120]);

    let shown = shown.borrow();
    let attempts: Vec<u32> = shown.iter().map(|retry| retry.attempts).collect();
    assert_eq!(attempts, (3..=14).collect::<Vec<u32>>());
    assert!(shown[..11].iter().all(|retry| retry.next_try_at == planned));
    assert_eq!(shown[11].next_try_at, planned + 120);
}

/// What the stage meets at every look, for the test of the moments of its own looks.
struct Meets {
    name: &'static str,
    utxo: bool,
    look: fn() -> Look,
    kept_is_unreadable: bool,
    /// After which of the stage's own looks the ten calls come.
    calls_after: &'static [usize],
}

/// The moments of the looks of a run of three hours, counted from its start, and the answers of ten calls in the pause
/// after the look `calls_after`.
fn looks_of_a_run(meets: &Meets, calls_after: Option<u64>) -> (u64, Vec<u64>, Vec<TryEnd>) {
    let utxo = meets.utxo;
    TestCoin::claim_is_utxo_transaction.mock_safe(move |_| MockResult::Return(utxo));
    let entered = start_clock();
    let node = Node::new(entered + 100 * HOUR);
    followed::coin_answers(UNREADABLE, &tx(20));
    let (ctx, look) = (node.ctx.clone(), meets.look);
    let kept_is_unreadable = meets.kept_is_unreadable;
    script(Chain {
        then_look: Some(Box::new(move |now| {
            if now >= entered + 3 * HOUR {
                ctx.stop().unwrap();
            }
            look()
        })),
        then_send: Some(Box::new(move |_, _| match kept_is_unreadable {
            true => kept(tx(20)),
            false => failed_send(),
        })),
        ..Default::default()
    });
    let (swap, command) = start(&node);
    let asks = calls_after
        .into_iter()
        .flat_map(|after| (1..=10).map(move |call| entered + after + call));
    let calls = ask_at(&swap, asks);
    assert!(run(&swap, command, followed::AT_THE_BOUND).is_empty());
    if meets.kept_is_unreadable {
        assert_eq!(
            times_of(SEND).len(),
            1,
            "a claim was signed while the kept one is unread"
        );
    }
    let looks = times_of("look").iter().map(|at| at - entered).collect();
    (entered, looks, calls.ends())
}

/// The same for every pause of the send stage: after a failed send, after a look without an agreed answer, after a
/// refund that is not confirmed and after a kept claim whose state cannot be read. Ten calls add ten looks, and every
/// other look comes when it comes without them.
#[test]
fn calls_move_none_of_the_looks_of_the_stage() {
    for meets in [
        Meets {
            name: "failed sends",
            utxo: false,
            look: || Look::Nothing,
            kept_is_unreadable: false,
            calls_after: &[0, 1, 2, 5, 9],
        },
        Meets {
            name: "no agreed answer",
            utxo: false,
            look: || Look::Unanswered,
            kept_is_unreadable: false,
            calls_after: &[0, 7, 20, 21, 24],
        },
        Meets {
            name: "a refund without a confirmation",
            utxo: true,
            look: || Look::Refunded(tx(REFUND)),
            kept_is_unreadable: false,
            calls_after: &[0, 1, 2, 9],
        },
        Meets {
            name: "an unreadable kept claim",
            utxo: false,
            look: || Look::Nothing,
            kept_is_unreadable: true,
            calls_after: &[0, 1, 2, 5, 9],
        },
    ] {
        let (_, alone, _) = looks_of_a_run(&meets, None);
        for &place in meets.calls_after {
            let name = format!("{}, calls after look {place}", meets.name);
            let (entered, mut looks, ends) = looks_of_a_run(&meets, Some(alone[place]));
            let requested: Vec<u64> = looks.drain(place + 1..place + 11).collect();
            assert_eq!(
                requested,
                (2..12).map(|call| alone[place] + call).collect::<Vec<_>>(),
                "{name}"
            );
            assert_eq!(looks, alone, "{name}");
            let next = entered + alone[place + 1];
            for end in ends {
                match end.unwrap_err() {
                    NoClaim::SendFailed { next_try_at: at, .. }
                    | NoClaim::NoAgreedAnswer { next_look_at: at }
                    | NoClaim::RefundNotConfirmed { next_look_at: at } => assert_eq!(at, next, "{name}"),
                    NoClaim::EarlierClaimUnread { new_claim_from } => {
                        assert_eq!(new_claim_from, entered + 100 * HOUR - 30 * MINUTE, "{name}")
                    },
                    other => panic!("{name}: {other:?}"),
                }
            }
        }
    }
}

/// A requested try that takes some time: one that ends before the planned moment leaves it, one that ends at it or
/// after it takes its place, and the pause of the table follows from then on. The answer, the record and the line hold
/// the same moment, which has not passed.
#[test]
fn a_requested_try_that_ends_after_the_planned_moment_takes_its_place() {
    for takes in [1, 8, 9, 10, 20, 200] {
        let entered = start_clock();
        let node = Node::new(entered + 100 * HOUR);
        script(Chain {
            then_send: Some(Box::new(move |_, number| {
                if number == 4 {
                    advance(takes);
                }
                match number {
                    6 => Ok(tx(6)),
                    _ => failed_send(),
                }
            })),
            then_read: confirms(&[6]),
            ..Default::default()
        });
        let (swap, command) = start(&node);
        // The third try ended at 30 s, so the fourth one is planned at 90 s.
        let (planned, ended) = (entered + 90, entered + 81 + takes);
        let calls = ask_at(&swap, [entered + 80]);
        let shown = Rc::new(Cell::new(0));
        let (seen, path) = (shown.clone(), my_swap_file_path(&node.ctx, &node.uuid));
        let mut asks = AT_STEP.with(|at| at.borrow_mut().take()).unwrap();
        at_each_step(move |now| {
            if now == ended {
                seen.set(tries_in(&path).unwrap().next_try_at);
            }
            asks(now)
        });
        assert_eq!(run(&swap, command, followed::QUICK), claimed_by(6));

        let (next, after_it) = match ended < planned {
            true => (planned, 120),
            false => (ended + 120, 300),
        };
        assert_eq!(calls.ends(), [send_failed(next)], "{takes} s");
        assert_eq!(shown.get(), next, "{takes} s");
        let line = format!(
            "Swap {}: the next try to claim the ticker maker payment is in {} s",
            node.uuid,
            next - ended
        );
        assert_eq!(lines_at(Level::Info)[1], line, "{takes} s");
        assert_eq!(times_of(SEND)[3..], [entered + 81, next, next + after_it], "{takes} s");
    }
}

/// The short pauses between quick looks are not shown in the record, except when somebody gets their end as an answer.
#[test]
fn the_record_holds_the_moment_that_a_caller_is_told() {
    let entered = start_clock();
    let node = Node::new(entered + 100 * HOUR);
    let silent_until = entered + 200;
    script(Chain {
        sends: [failed_send(), failed_send(), failed_send(), Ok(tx(4))].into(),
        looks: [Look::Nothing, Look::Nothing].into(),
        then_look: Some(Box::new(move |now| match now < silent_until {
            true => Look::Unanswered,
            false => Look::Nothing,
        })),
        then_read: confirms(&[4]),
        ..Default::default()
    });
    let (swap, command) = start(&node);
    let calls = ask_at(&swap, [entered + 100]);
    let mut asks = AT_STEP.with(|at| at.borrow_mut().take()).unwrap();
    let shown = Rc::new(RefCell::new(Vec::new()));
    let (seen, path) = (shown.clone(), my_swap_file_path(&node.ctx, &node.uuid));
    at_each_step(move |now| {
        if now == entered + 95 || now == entered + 105 {
            seen.borrow_mut().push(tries_in(&path).unwrap().next_try_at);
        }
        asks(now)
    });
    assert_eq!(run(&swap, command, followed::QUICK), claimed_by(4));
    let next_look_at = entered + 120;
    assert_eq!(calls.ends(), [Err(NoClaim::NoAgreedAnswer { next_look_at })]);
    assert_eq!(*shown.borrow(), [entered + 90, next_look_at]);
    assert!(times_of("look").contains(&next_look_at));
}

// ---- the kept claim and the other coins ----

/// A node holds the kept claim only some seconds after its send failed. A request then asks about it, however short the
/// time since the last answer, and so does the planned try that comes soon after a requested one: the claim is the
/// answer, and nothing is signed.
#[test]
fn a_request_asks_about_the_kept_claim_before_anything_is_signed() {
    for planned_try in [false, true] {
        let entered = start_clock();
        let node = Node::new(entered + 100 * HOUR);
        followed::coin_answers_about(&[(&tx(20), NOT_TAKEN), (&tx(21), NOT_TAKEN)]);
        script(Chain {
            sends: [kept(tx(20)), kept(tx(21))].into(),
            then_read: confirms(&[20, 21]),
            ..Default::default()
        });
        let (swap, command) = start(&node);
        let calls = Calls::default();
        let (asked, asking) = (calls.clone(), swap.clone());
        at_each_step(move |now| {
            let is_held = || followed::coin_answers_about(&[(&tx(20), HELD), (&tx(21), HELD)]);
            match (planned_try, now - entered) {
                (false, 5) => {
                    is_held();
                    asked.push(ask(&asking));
                },
                (true, 5) => asked.push(ask(&asking)),
                (true, 10) => is_held(),
                _ => (),
            }
            false
        });
        let events = run(&swap, command, followed::PAST_THE_REBROADCAST_BOUND);
        match planned_try {
            false => {
                assert_eq!(events, claimed_by(20));
                assert_eq!(times_of(SEND), [entered]);
                assert_eq!(times_of("look"), [entered + 6]);
                assert_eq!(calls.ends(), [Ok(tx(20))]);
            },
            true => {
                assert_eq!(events, claimed_by(21));
                assert_eq!(times_of(SEND), [entered, entered + 6]);
                assert_eq!(times_of("look"), [entered + 6, entered + 15]);
                assert!(matches!(calls.ends()[..], [Err(NoClaim::SendFailed { .. })]));
            },
        }
    }
}

/// On a coin whose claim is a UTXO transaction a requested look without an agreed answer is followed by a send.
#[test]
fn a_request_on_a_utxo_coin_without_an_agreed_answer_leads_to_a_send() {
    utxo_coin();
    let entered = start_clock();
    let node = Node::new(entered + 100 * HOUR);
    script(Chain {
        sends: [failed_send(), Ok(tx(2))].into(),
        then_look: Some(Box::new(|_| Look::Unanswered)),
        then_read: confirms(&[2]),
        ..Default::default()
    });
    let (swap, command) = start(&node);
    let calls = ask_at(&swap, [entered + 3]);
    assert_eq!(run(&swap, command, followed::QUICK), claimed_by(2));
    assert_eq!(ops(), [SEND, "look", SEND, "read"]);
    assert_eq!(times_of(SEND), [entered, entered + 4]);
    assert_eq!(calls.ends(), [Ok(tx(2))]);
}

/// The run writes one entry for each failed try, the requested one included; a request writes none.
#[test]
fn a_failed_requested_try_has_the_one_entry_of_the_run() {
    let entered = start_clock();
    let node = node_for_calls(entered + 100 * HOUR);
    script(Chain {
        then_send: Some(Box::new(|_, number| kept(tx(number)))),
        ..Default::default()
    });
    let (_, answer) = call_at(&node, entered + 5, followed::QUICK);
    assert!(answer.unwrap_err().contains("could not be sent"));
    let entries = node.entries();
    let claims: Vec<_> = entries.iter().map(|entry| entry.tx_hash.clone()).collect();
    assert_eq!(claims, [Some(tx(1).tx_hash()), Some(tx(2).tx_hash())]);
    assert!(entries
        .iter()
        .all(|entry| entry.origin == RecoveryOrigin::Swap && entry.repeats == 1));
}

// ---- the confirm stage ----

/// Each way in which the confirm stage changes its claim: a request names the claim that is current at that moment.
#[test]
fn a_request_in_the_confirm_stage_names_the_current_claim() {
    const HELD_LATER: followed::Coin = followed::Coin {
        reads: &[followed::Read::NotTaken; 2],
        ..HELD
    };
    struct Way {
        name: &'static str,
        first: followed::Coin,
        second: followed::Coin,
        chain: fn() -> Chain,
    }
    let ways = [
        Way {
            name: "an adopted spend",
            first: HELD,
            second: HELD,
            chain: || Chain {
                looks: [Look::Spent(tx(2))].into(),
                ..Default::default()
            },
        },
        Way {
            name: "a claim that was mined and failed is sent again",
            first: HELD,
            second: HELD,
            chain: || Chain {
                reads: [failed(&tx(1))].into(),
                sends: [Ok(tx(2))].into(),
                ..Default::default()
            },
        },
        Way {
            name: "a new claim",
            first: GONE,
            second: HELD,
            chain: || Chain {
                sends: [Ok(tx(2))].into(),
                ..Default::default()
            },
        },
        Way {
            name: "a new claim whose send failed and which a node holds",
            first: GONE,
            second: HELD,
            chain: || Chain {
                sends: [kept(tx(2))].into(),
                ..Default::default()
            },
        },
        Way {
            name: "a kept claim that a node holds at a later ask",
            first: GONE,
            second: HELD_LATER,
            chain: || Chain {
                sends: [kept(tx(2))].into(),
                ..Default::default()
            },
        },
    ];
    for way in ways {
        let entered = start_clock();
        let node = node_with_claim(entered + 100 * HOUR);
        followed::coin_answers_about(&[(&tx(1), way.first), (&tx(2), way.second)]);
        script(Chain {
            reads_last: true,
            then_read: Some(Box::new(move |now, _| match now >= entered + HOUR {
                true => Ok(()),
                false => pending(),
            })),
            ..(way.chain)()
        });
        let (swap, command) = start(&node);
        let named = Rc::new(RefCell::new(Vec::new()));
        let (seen, asking) = (named.clone(), swap.clone());
        at_each_step(move |_| {
            let Asked::Refused(NoClaim::NotConfirmed(claim)) = asking.claim_requests.ask_for_try() else {
                panic!("the claim is sent, so no try follows");
            };
            let mut seen = seen.borrow_mut();
            if seen.last() != Some(&claim) {
                seen.push(claim);
            }
            false
        });
        assert_eq!(
            run(&swap, command, followed::PAST_THE_REBROADCAST_BOUND),
            CONFIRMED,
            "{}",
            way.name
        );
        let named = named.borrow();
        assert_eq!(named.last(), Some(&tx(2).tx_hash()), "{}", way.name);
        assert!(named.len() <= 2, "{}: {named:?}", way.name);
        // The claim that is read is the one that is named.
        let last_read = with_chain(|c| c.read_args.last().unwrap().0.clone());
        assert_eq!(last_read, tx(2).tx_hex(), "{}", way.name);
        assert!(matches!(
            swap.claim_requests.ask_for_try(),
            Asked::Refused(NoClaim::Finishing)
        ));
    }
}

// ---- the call ----

/// [`Node::new`] with what the method needs: the index of the swaps and the coins of the record.
fn node_for_calls(lock: u64) -> Node {
    let node = Node::new(lock);
    let mut record = node.record();
    if let TakerSwapEvent::Started(data) = &mut record.events[0].event {
        // The stub coin has this ticker only.
        data.maker_coin = "ticker".to_owned();
        data.taker_coin = "ticker".to_owned();
    }
    block_on(SavedSwap::Taker(record).save_to_db(&node.ctx)).unwrap();
    let database = Arc::new(Mutex::new(Connection::open_in_memory().unwrap()));
    let _ = node.ctx.sqlite_connection.pin(database);
    block_on(crate::mm2::database::init_and_migrate_db(&node.ctx)).unwrap();
    let coins_ctx = CoinsContext::from_ctx(&node.ctx).unwrap();
    block_on(coins_ctx.add_coin(MmCoinEnum::Test(TestCoin::default()))).unwrap();
    node
}

async fn call(node: &Node, params: Json) -> Result<Json, String> {
    let response = recover_funds_of_swap(node.ctx.clone(), json!({ "params": params })).await?;
    Ok(json::from_slice(response.body()).unwrap())
}

/// Holds the clock of the run from the moment `at` of a pause until a call waits for a try or [`Meeting::done`] is set.
#[derive(Clone, Default)]
struct Meeting {
    reached: Rc<Cell<bool>>,
    done: Rc<Cell<bool>>,
}

impl Meeting {
    fn at(swap: &Arc<TakerSwap>, at: u64) -> Meeting {
        let meeting = Meeting::default();
        let (held, swap) = (meeting.clone(), swap.clone());
        at_each_step(move |now| {
            if now < at || held.done.get() {
                return false;
            }
            held.reached.set(true);
            if swap.claim_requests.is_waited_for() {
                held.done.set(true);
            }
            !held.done.get()
        });
        meeting
    }

    async fn reached(&self) {
        while !self.reached.get() {
            yield_once().await;
        }
    }
}

/// A run of the swap of `node` and a call of the method that comes at the moment `at` of a pause. The node stops after
/// the answer, when the swap has not ended by then. The answer is the events of the run and that of the call.
fn call_at(node: &Node, at: u64, follow: KeptSendPacing) -> (Vec<TakerSwapEvent>, Result<Json, String>) {
    let (swap, command) = start(node);
    let _registered = register_running_swap_for_test(&node.ctx, swap.clone());
    let meeting = Meeting::at(&swap, at);
    let caller = async {
        meeting.reached().await;
        let answer = call(node, json!({ "uuid": node.uuid })).await;
        meeting.done.set(true);
        if answer.is_err() && !node.ctx.is_stopping() {
            node.ctx.stop().unwrap();
        }
        answer
    };
    block_on(join(drive_at(&swap, command, follow, pace()), caller))
}

/// The call answers the claim of the run with the four members of every successful recovery. A second call that comes
/// while the first one waits is refused as before.
#[test]
fn the_call_answers_the_claim_of_the_run() {
    let entered = start_clock();
    let node = node_for_calls(entered + 100 * HOUR);
    script(Chain {
        sends: [failed_send(), Ok(tx(2))].into(),
        then_read: confirms(&[2]),
        ..Default::default()
    });
    let (swap, command) = start(&node);
    let _registered = register_running_swap_for_test(&node.ctx, swap.clone());
    // The clock stands from five seconds after the failed try until both calls are there.
    let (reached, refused) = (Rc::new(Cell::new(false)), Rc::new(Cell::new(false)));
    let held = (reached.clone(), refused.clone());
    at_each_step(move |now| {
        held.0.set(now >= entered + 5);
        now >= entered + 5 && !held.1.get()
    });
    let request = json!({ "uuid": node.uuid });
    let first = async {
        while !reached.get() {
            yield_once().await;
        }
        call(&node, request.clone()).await
    };
    let second = async {
        while !swap.claim_requests.is_waited_for() {
            yield_once().await;
        }
        let answer = call(&node, request.clone()).await;
        refused.set(true);
        answer
    };
    let running = drive_at(&swap, command, followed::QUICK, pace());
    let (events, (answer, second)) = block_on(join(running, join(first, second)));
    assert_eq!(events, claimed_by(2));
    assert_eq!(times_of(SEND), [entered, entered + 6]);
    assert_eq!(
        answer.unwrap(),
        json!({
            "result": {
                "action": "SpentOtherPayment",
                "coin": "ticker",
                "tx_hash": tx(2).tx_hash(),
                "tx_hex": BytesJson::from(tx(2).tx_hex()),
            }
        })
    );
    assert_eq!(second.unwrap_err(), RECOVERY_IN_FLIGHT);
    assert!(node.entries().is_empty(), "the call wrote an entry");
    assert!(!RecoveryInFlight::is_running(&node.uuid));
}

/// Every error that names a reason, with its text. The scripted nodes name a host in each of their errors; no text
/// holds it.
#[test]
fn each_answer_without_a_claim_has_its_text() {
    struct Row {
        utxo: bool,
        kept: Option<followed::Coin>,
        chain: fn() -> Chain,
        /// The text from the start of the run and the lock time of the maker payment.
        text: fn(u64, u64) -> String,
    }
    fn names_a_host(number: u32) -> Result<TransactionEnum, TransactionErr> {
        let text = "no answer of https://node-c.example:50002".to_owned();
        Err(TransactionErr::TxRecoverable(tx(number), text))
    }
    let rows = [
        Row {
            utxo: false,
            kept: None,
            chain: || Chain {
                then_send: Some(Box::new(|_, number| names_a_host(number))),
                ..Default::default()
            },
            text: |entered, _| {
                format!(
                    "The claim of the ticker maker payment could not be sent: the send ended with an error after the \
                     claim was signed; the node keeps trying, and the next try is at {} (seconds since the epoch)",
                    entered + 15
                )
            },
        },
        Row {
            utxo: false,
            kept: None,
            chain: || Chain {
                sends: [names_a_host(1)].into(),
                looks: [Look::Unanswered].into(),
                ..Default::default()
            },
            text: |entered, _| {
                format!(
                    "The state of the ticker maker payment could not be determined, so nothing was sent; add a server \
                     on a second host to the coin's node list or set `swap_evidence_node`; the node looks at the \
                     payment again at {} (seconds since the epoch)",
                    entered + 15
                )
            },
        },
        Row {
            utxo: false,
            kept: Some(UNREADABLE),
            chain: || Chain {
                sends: [names_a_host(1)].into(),
                ..Default::default()
            },
            text: |_, lock| {
                format!(
                    "The state of an earlier ticker claim could not be read, so no new claim was signed; the node asks \
                     about that claim again, and a new one can be signed from {} (seconds since the epoch) on",
                    lock - 30 * MINUTE
                )
            },
        },
        Row {
            utxo: true,
            kept: None,
            chain: || Chain {
                sends: [names_a_host(1)].into(),
                looks: [Look::Refunded(tx(REFUND))].into(),
                then_read: Some(Box::new(|_, _| Err("no answer of node-c.example:50002".to_owned()))),
                ..Default::default()
            },
            text: |entered, _| {
                format!(
                    "The maker's refund of its ticker payment is seen but not confirmed, so nothing was sent; the node \
                     looks at the payment again at {} (seconds since the epoch)",
                    entered + 15
                )
            },
        },
        Row {
            utxo: false,
            kept: None,
            chain: || Chain {
                sends: [names_a_host(1)].into(),
                looks: [Look::Refunded(tx(REFUND))].into(),
                ..Default::default()
            },
            text: |_, _| {
                "The maker refunded its ticker payment, and the refund is confirmed; the maker payment cannot be claimed"
                    .to_owned()
            },
        },
    ];
    for (place, row) in rows.into_iter().enumerate() {
        let utxo = row.utxo;
        TestCoin::claim_is_utxo_transaction.mock_safe(move |_| MockResult::Return(utxo));
        let entered = start_clock();
        let lock = entered + 100 * HOUR;
        let node = node_for_calls(lock);
        // The look at the taker payment at the maker's confirmed refund has no answer; the refund stage that follows
        // finds the taker payment spent and ends the swap.
        own_payment_in_order(vec![|| Err("no answer of node-c.example:443".to_owned()), || {
            Ok(Some(FoundSwapTxSpend::Spent(tx(SPENT_BY))))
        }]);
        let no_read = followed::Coin {
            has_read: false,
            ..followed::COIN
        };
        let (one, two) = (tx(1), tx(2));
        let coin = row.kept.unwrap_or(no_read);
        followed::coin_answers_about(&[(&one, coin), (&two, coin)]);
        script((row.chain)());
        let (_, answer) = call_at(&node, entered + 5, followed::AT_THE_BOUND);
        let text = answer.unwrap_err();
        assert_eq!(text, (row.text)(entered, lock), "row {place}");
        assert!(!text.contains("example"), "row {place} names a host");
    }

    // The claim is sent, and the swap is finishing.
    let entered = start_clock();
    let node = node_for_calls(entered + 100 * HOUR).after(TakerSwapEvent::MakerPaymentSpent(ident(&tx(1))));
    script(Chain::default());
    let (_, answer) = call_at(&node, entered + 5, followed::QUICK);
    assert_eq!(
        answer.unwrap_err(),
        format!(
            "The ticker claim {} is sent and not confirmed yet; the node waits for its confirmation",
            hash_of(&tx(1))
        )
    );
    assert!(node.entries().is_empty(), "the call wrote an entry");

    let node = node_for_calls(clock() + 100 * HOUR);
    let (swap, _) = start(&node);
    let _registered = register_running_swap_for_test(&node.ctx, swap.clone());
    let mut stage = swap.claim_requests.enter_confirm_stage(tx(1).tx_hash());
    stage.finish(ClaimStage::Ending, Err(NoClaim::Finishing));
    drop(stage);
    assert_eq!(
        block_on(call(&node, json!({ "uuid": node.uuid }))).unwrap_err(),
        "The swap is finishing; call recover_funds_of_swap again"
    );
}

/// A look without an agreed answer and an unreadable kept claim, from 30 minutes before the lock time on: the look is
/// the reason, because a new claim could be signed already.
#[test]
fn an_unanswered_look_is_the_reason_once_a_new_claim_could_be_signed() {
    let entered = start_clock();
    let node = node_for_calls(entered);
    followed::coin_answers(UNREADABLE, &tx(20));
    script(Chain {
        sends: [kept(tx(20))].into(),
        then_look: Some(Box::new(|_| Look::Unanswered)),
        ..Default::default()
    });
    let (_, answer) = call_at(&node, entered + 5, followed::AT_THE_BOUND);
    let next_look_at = entered + 15;
    assert_eq!(
        answer.unwrap_err(),
        NoClaim::NoAgreedAnswer { next_look_at }.text("ticker")
    );
    assert_eq!(times_of(SEND), [entered]);
}

// ---- interruptions ----

const STOPPING: &str = "The node is stopping, so there is no result of a try; the swap goes on after the next start";
const INTERRUPTED: &str = "The run of the swap was interrupted, so there is no result of a try; the node starts the \
                           swap again by itself, at its next start at the latest";

/// Makes the claim sends after the first one, which fails, end when `released` is set. `begun` runs when such a send
/// begins.
fn sends_that_hang(released: Arc<AtomicBool>, begun: impl Fn() + 'static) {
    let first = Cell::new(true);
    TestCoin::send_taker_spends_maker_payment.mock_safe(move |_, _, _, _, _, _, _| {
        if first.replace(false) {
            return MockResult::Return(Box::new(futures01::future::result(failed_send())));
        }
        begun();
        let released = released.clone();
        let hangs = poll_fn(move |cx| match released.load(Ordering::Relaxed) {
            true => Poll::Ready(Err::<TransactionEnum, _>(no_tx_error())),
            false => {
                cx.waker().wake_by_ref();
                Poll::Pending
            },
        });
        let hangs: TransactionFut = Box::new(hangs.boxed().compat());
        MockResult::Return(hangs)
    });
}

/// The stage is dropped in the middle of a send while a call waits, after the swap lock was lost and at a stop of the
/// node: the call is answered at once, each time with its own text, and the run is in no stage any more.
#[test]
fn a_dropped_stage_answers_the_waiting_call_at_once() {
    for stops in [false, true] {
        let entered = start_clock();
        let node = node_for_calls(entered + 100 * HOUR);
        script(Chain::default());
        let lock_path = my_swaps_dir(&node.ctx).join(format!("{}.lock", node.uuid));
        let ctx = node.ctx.clone();
        sends_that_hang(Arc::new(AtomicBool::new(false)), move || {
            if stops {
                ctx.stop().unwrap();
            }
            // Another process takes the lock. A stop ends the run through the same drop.
            std::fs::write(&lock_path, (now_ms() / 1000 + 100).to_string()).unwrap();
        });
        let (swap, command) = start(&node);
        let _registered = register_running_swap_for_test(&node.ctx, swap.clone());
        let meeting = Meeting::at(&swap, entered + 5);
        let lock = block_on(SwapLock::lock(&node.ctx, node.uuid, 40.)).unwrap().unwrap();
        let running = drive_at(&swap, command, followed::QUICK, pace()).map(|_| ());
        let dropped_at = Cell::new(None);
        let running = async {
            let outcome = run_while_lock_held(running, lock, node.uuid, 0.05).await;
            dropped_at.set(Some(Instant::now()));
            outcome
        };
        let caller = async {
            meeting.reached().await;
            let answer = call(&node, json!({ "uuid": node.uuid })).await;
            (answer, Instant::now())
        };
        let (outcome, (answer, answered_at)) = block_on(join(running, caller));
        assert_eq!(outcome, LockOutcome::Lost);
        assert_eq!(answer.unwrap_err(), if stops { STOPPING } else { INTERRUPTED });
        assert!(answered_at - dropped_at.get().unwrap() < Duration::from_secs(1));
        assert_eq!(swap.claim_requests.stage(), ClaimStage::NotInStage);
        assert!(node.entries().is_empty());
    }
}

/// A stop of the node that the stage sees itself, in a send that then signs nothing, has the text of the stop.
#[test]
fn a_stop_in_a_requested_try_answers_the_call() {
    let entered = start_clock();
    let node = node_for_calls(entered + 100 * HOUR);
    let ctx = node.ctx.clone();
    script(Chain {
        then_send: Some(Box::new(move |_, number| match number {
            1 => failed_send(),
            _ => {
                ctx.stop().unwrap();
                Err(TransactionErr::Plain(send_stopped_before_signing_text("ticker")))
            },
        })),
        ..Default::default()
    });
    let (events, answer) = call_at(&node, entered + 5, followed::QUICK);
    assert!(events.is_empty());
    assert_eq!(answer.unwrap_err(), STOPPING);
}

/// A panic of the stage answers the request as well.
#[test]
fn a_panic_of_the_stage_answers_the_request() {
    let entered = start_clock();
    let node = Node::new(entered + 100 * HOUR);
    script(Chain {
        then_send: Some(Box::new(|_, number| match number {
            1 => failed_send(),
            _ => panic!("the stage panics"),
        })),
        ..Default::default()
    });
    let (swap, command) = start(&node);
    let calls = ask_at(&swap, [entered + 5]);
    let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&swap, command, followed::QUICK)));
    assert!(ended.is_err());
    assert_eq!(calls.ends(), [Err(NoClaim::Interrupted)]);
    assert_eq!(swap.claim_requests.stage(), ClaimStage::NotInStage);
    assert!(matches!(swap.claim_requests.ask_for_try(), Asked::NotHere));
}

/// The bound of a call passes while the send hangs, and another caller is dropped: the run goes on as before, and the
/// next call gets the claim.
#[test]
fn the_run_goes_on_when_the_bound_passes_or_the_caller_goes_away() {
    let entered = start_clock();
    let node = node_for_calls(entered + 100 * HOUR);
    script(Chain {
        then_read: confirms(&[9]),
        ..Default::default()
    });
    let released = Arc::new(AtomicBool::new(false));
    sends_that_hang(released.clone(), || ());
    let (swap, command) = start(&node);
    let _registered = register_running_swap_for_test(&node.ctx, swap.clone());
    let meeting = Meeting::at(&swap, entered + 5);
    let caller = async {
        meeting.reached().await;
        let bound = Duration::from_millis(50);
        let late = answer_of_running_claim(&node.ctx, &node.uuid, false, bound).await;
        assert_eq!(swap.claim_requests.stage(), ClaimStage::Trying);
        assert!(!swap.claim_requests.is_waited_for());

        let meeting = Meeting::at(&swap, 0);
        released.store(true, Ordering::Relaxed);
        meeting.reached().await;
        assert_eq!(swap.claim_requests.stage(), ClaimStage::Pausing);
        // This caller waits and goes away before the pause sees it.
        let dropped = answer_of_running_claim(&node.ctx, &node.uuid, false, bound).now_or_never();
        assert!(dropped.is_none() && !swap.claim_requests.is_waited_for());
        TestCoin::send_taker_spends_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            let sent: TransactionFut = Box::new(futures01::future::ok(tx(9)));
            MockResult::Return(sent)
        });
        (late, call(&node, json!({ "uuid": node.uuid })).await)
    };
    let (events, (late, next)) = block_on(join(drive_at(&swap, command, followed::QUICK, pace()), caller));
    assert_eq!(
        late.unwrap().unwrap_err(),
        "The try to claim the ticker maker payment gave no result within 0 s; its outcome is not known yet, and the \
         swap goes on"
    );
    assert_eq!(events, claimed_by(9));
    assert_eq!(next.unwrap()["result"]["tx_hash"], json!(tx(9).tx_hash()));
}

// ---- the order of the call, and the swaps whose run does not claim ----

/// A run that ends between the mark of the call and the load of the record: when it is asked for its claim stage, it
/// saves its last events and is in no stage any more.
struct EndsWhenAsked {
    node: Arc<Node>,
    finished: Vec<u8>,
}

impl AtomicSwap for EndsWhenAsked {
    fn locked_amount(&self) -> Vec<LockedAmount> { Vec::new() }

    fn uuid(&self) -> &Uuid { &self.node.uuid }

    fn maker_coin(&self) -> &str { "ticker" }

    fn taker_coin(&self) -> &str { "ticker" }

    fn claim_requests(&self) -> Option<&ClaimRequests> {
        assert!(RecoveryInFlight::is_running(&self.node.uuid), "the mark comes first");
        std::fs::write(my_swap_file_path(&self.node.ctx, &self.node.uuid), &self.finished).unwrap();
        None
    }
}

/// The call and the preview read the record after the mark and after the question whether the swap claims: the record
/// that the run wrote in between is the one they answer from.
#[test]
fn the_record_is_read_after_the_mark() {
    for preview in [false, true] {
        let node = Arc::new(node_for_calls(start_clock() + 100 * HOUR));
        // The look of the confirmed claim finds that claim on the chain.
        script(Chain {
            then_look: Some(Box::new(|_| Look::Spent(tx(1)))),
            ..Default::default()
        });
        let mut record = node.record();
        for event in claimed_by(1) {
            record.events.push(TakerSavedEvent { timestamp: 0, event });
        }
        let ends = EndsWhenAsked {
            finished: json::to_vec(&SavedSwap::Taker(record)).unwrap(),
            node: node.clone(),
        };
        let _registered = register_running_swap_for_test(&node.ctx, Arc::new(ends));
        let text = match preview {
            false => block_on(call(&node, json!({ "uuid": node.uuid }))).unwrap_err(),
            true => {
                let request = json!({ "uuid": node.uuid, "include_recovery_preview": true });
                let request: SwapRecoveryStatusRequest = json::from_value(request).unwrap();
                let status = block_on(swap_recovery_status_core(node.ctx.clone(), request)).unwrap();
                match status.recovery_preview {
                    Some(RecoveryPreview::WouldRefuse { error }) => error,
                    other => panic!("the swap has its claim: {other:?}"),
                }
            },
        };
        assert!(
            text.ends_with("Maker payment is spent and its claim is confirmed, swap is not recoverable"),
            "{text}"
        );
    }
}

/// A run without a claim stage, such as that of a maker.
struct OtherRun(Uuid);

impl AtomicSwap for OtherRun {
    fn locked_amount(&self) -> Vec<LockedAmount> { Vec::new() }

    fn uuid(&self) -> &Uuid { &self.0 }

    fn maker_coin(&self) -> &str { "ticker" }

    fn taker_coin(&self) -> &str { "ticker" }
}

/// `text` without the source lines that the layers of the recovery put before it.
fn last_part(text: &str) -> &str { text.rsplit("] ").next().unwrap() }

/// The answers of the call and of the preview for a swap in an earlier stage, one with tries whose run does not claim
/// now, one whose coins are not active, a finished one, a maker's and an unknown one: as without a running swap.
#[test]
fn the_other_swaps_are_answered_as_before() {
    let retry = ClaimRetry {
        attempts: 5,
        first_failed_at: 1,
        last_tried_at: 2,
        next_try_at: 3,
        last_error: "the send of the claim ended with an error".to_owned(),
    };
    let earlier = |node: &Node| node.record();
    let with_tries = {
        let retry = retry.clone();
        move |node: &Node| TakerSavedSwap {
            claim_retry: Some(retry.clone()),
            ..node.record()
        }
    };
    let without_coins = |node: &Node| {
        let mut record = node.record();
        if let TakerSwapEvent::Started(data) = &mut record.events[0].event {
            data.maker_coin = "NOTACTIVE".to_owned();
        }
        record.claim_retry = Some(retry.clone());
        record
    };
    let finished = |node: &Node| {
        let mut record = node.record();
        for event in claimed_by(1) {
            record.events.push(TakerSavedEvent { timestamp: 0, event });
        }
        record
    };
    let unfinished = "Swap must be finished before recover funds attempt";
    /// Makes the record of a case from that of the node.
    type RecordOf<'a> = &'a dyn Fn(&Node) -> TakerSavedSwap;
    let cases: [(RecordOf<'_>, String); 4] = [
        (&earlier, unfinished.to_owned()),
        (
            &with_tries,
            format!(
                "{unfinished}: the node keeps trying to claim the ticker maker payment until the claim is in or the \
                 maker's refund is confirmed; failed tries: 5, last error: the send of the claim ended with an error, \
                 next try at 3 (seconds since the epoch)"
            ),
        ),
        (&without_coins, "Coin NOTACTIVE is not activated".to_owned()),
        (
            &finished,
            "Maker payment is spent and its claim is confirmed, swap is not recoverable".to_owned(),
        ),
    ];
    let answers = |node: &Node| {
        let called = block_on(call(node, json!({ "uuid": node.uuid }))).unwrap_err();
        let preview = match block_on(recovery_preview(&node.ctx, node.uuid)).unwrap() {
            RecoveryPreview::WouldRefuse { error } => error,
            other => panic!("{other:?}"),
        };
        [called, preview].map(|text| last_part(&text).to_owned())
    };
    for (record, text) in cases {
        for runs in [false, true] {
            let node = node_for_calls(start_clock() + 100 * HOUR);
            // Only the finished swap, whose record holds its confirmed claim, looks: it finds that claim.
            script(Chain {
                then_look: Some(Box::new(|_| Look::Spent(tx(1)))),
                ..Default::default()
            });
            let (swap, _) = start(&node);
            let _registered = runs.then(|| register_running_swap_for_test(&node.ctx, swap));
            block_on(SavedSwap::Taker(record(&node)).save_to_db(&node.ctx)).unwrap();
            assert_eq!(answers(&node), [text.clone(), text.clone()]);
            assert_eq!(node.entries().len(), 1, "the call writes its entry");
            let looks = match text.contains("its claim is confirmed") {
                true => vec!["look"; 2],
                false => Vec::new(),
            };
            assert_eq!(ops(), looks, "the call and the preview look once each");
        }
    }

    for runs in [false, true] {
        let node = node_for_calls(start_clock() + 100 * HOUR);
        let mut record = built_record(node.uuid, Role::Maker, "ticker", "ticker", Outcome::Success, false);
        if let SavedSwap::Maker(maker) = &mut record {
            maker.events.pop();
            if let MakerSwapEvent::Started(data) = &mut maker.events[0].event {
                data.my_persistent_pub = H264::from(&**node.ctx.secp256k1_key_pair().public()).into();
            }
        }
        block_on(record.save_to_db(&node.ctx)).unwrap();
        let _registered = runs.then(|| register_running_swap_for_test(&node.ctx, Arc::new(OtherRun(node.uuid))));
        assert_eq!(answers(&node), [unfinished; 2]);
    }

    let node = node_for_calls(start_clock());
    let unknown = block_on(call(&node, json!({ "uuid": Uuid::new_v4() }))).unwrap_err();
    assert_eq!(last_part(&unknown), "swap data is not found");
}

/// `use_recorded_tx` and the preview in each state of the run. Neither asks for a try, and neither reaches the coin.
#[test]
fn use_recorded_tx_and_the_preview_in_each_state() {
    let node = node_for_calls(start_clock() + 100 * HOUR);
    script(Chain::default());
    let (swap, _) = start(&node);
    let _registered = register_running_swap_for_test(&node.ctx, swap.clone());
    let recorded = || block_on(call(&node, json!({ "uuid": node.uuid, "use_recorded_tx": true }))).unwrap_err();
    let preview = || block_on(recovery_preview(&node.ctx, node.uuid)).unwrap();
    let would_send = RecoveryPreview::WouldSend {
        action: RecoveredSwapAction::SpentOtherPayment,
        coin: "ticker".to_owned(),
    };
    let refuses = |error: String| RecoveryPreview::WouldRefuse { error };
    let with_the_run = "use_recorded_tx is not available while the swap is running: the run handles its recorded \
                        claims itself; call again without it";
    assert_eq!(RECORDED_TX_IS_WITH_THE_RUN, with_the_run);

    assert_eq!(
        last_part(&recorded()),
        "Swap must be finished before recover funds attempt"
    );
    assert_eq!(node.entries().len(), 1);

    let mut stage = swap.claim_requests.enter_send_stage();
    assert_eq!((recorded(), preview()), (with_the_run.to_owned(), would_send.clone()));
    stage.pause(NoClaim::NoAgreedAnswer { next_look_at: 0 });
    assert_eq!((recorded(), preview()), (with_the_run.to_owned(), would_send));
    assert!(!swap.claim_requests.is_waited_for(), "a pause would end");

    stage.finish(ClaimStage::Confirming(tx(1).tx_hash()), Ok(tx(1)));
    let sent = format!(
        "The ticker claim {} is sent and not confirmed yet; the node waits for its confirmation",
        hash_of(&tx(1))
    );
    assert_eq!((recorded(), preview()), (with_the_run.to_owned(), refuses(sent)));

    let mut stage = swap.claim_requests.enter_confirm_stage(tx(1).tx_hash());
    stage.finish(ClaimStage::Ending, Err(NoClaim::Finishing));
    let finishing = "The swap is finishing; call recover_funds_of_swap again".to_owned();
    assert_eq!((recorded(), preview()), (finishing.clone(), refuses(finishing)));

    assert_eq!(node.entries().len(), 1, "an answer of the claim stage wrote an entry");
    assert!(ops().is_empty());
}

/// A preview in a pause of a run does not end it.
#[test]
fn a_preview_does_not_wake_the_run() {
    let entered = start_clock();
    let node = node_for_calls(entered + 100 * HOUR);
    script(Chain {
        sends: [failed_send(), Ok(tx(2))].into(),
        then_read: confirms(&[2]),
        ..Default::default()
    });
    let (swap, command) = start(&node);
    let _registered = register_running_swap_for_test(&node.ctx, swap.clone());
    let meeting = Meeting::at(&swap, entered + 5);
    let caller = async {
        meeting.reached().await;
        let check = recovery_preview(&node.ctx, node.uuid).await.unwrap();
        meeting.done.set(true);
        check
    };
    let (events, check) = block_on(join(drive_at(&swap, command, followed::QUICK, pace()), caller));
    assert!(matches!(check, RecoveryPreview::WouldSend { .. }));
    assert_eq!(events, claimed_by(2));
    assert_eq!(ops(), [SEND, "look", SEND, "read"]);
    assert_eq!(times_of(SEND), [entered, entered + 15]);
}

/// The flag `recoverable` of a record that is not finished: true while it holds the state of the tries and no claim.
#[test]
fn an_unfinished_record_is_recoverable_while_it_holds_tries_and_no_claim() {
    let retry = || {
        Some(ClaimRetry {
            attempts: 3,
            first_failed_at: 1,
            last_tried_at: 2,
            next_try_at: 3,
            last_error: "the send of the claim ended with an error".to_owned(),
        })
    };
    let claim = || TakerSwapEvent::MakerPaymentSpent(ident(&tx(1)));
    let by_a_watcher = || TakerSwapEvent::MakerPaymentSpentByWatcher(ident(&tx(1)));
    let refunded = || TakerSwapEvent::MakerPaymentSpendFailed("the maker refunded".into());
    let finish = || TakerSwapEvent::Finished;
    let node = Node::new(0);
    // (the events after the maker's spend, the tries, the flag)
    let cases = [
        (vec![], None, false),
        (vec![], retry(), true),
        (vec![claim()], None, false),
        (vec![claim()], retry(), false),
        (vec![by_a_watcher()], retry(), false),
        (vec![refunded()], None, false),
        (vec![refunded(), finish()], None, true),
        (vec![claim(), finish()], None, false),
        (
            vec![claim(), TakerSwapEvent::MakerPaymentSpendConfirmed, finish()],
            None,
            false,
        ),
        (
            vec![
                claim(),
                TakerSwapEvent::MakerPaymentSpendConfirmFailed("the maker refunded".into()),
                finish(),
            ],
            None,
            true,
        ),
    ];
    for (place, (events, claim_retry, recoverable)) in cases.into_iter().enumerate() {
        let mut record = node.record();
        record.claim_retry = claim_retry;
        for event in events {
            record.events.push(TakerSavedEvent { timestamp: 0, event });
        }
        assert_eq!(record.is_recoverable(), recoverable, "case {place}");
    }
}
