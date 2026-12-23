//! Finished legacy taker swaps whose maker payment may still be unclaimed: the records the start looks at, the checks
//! in the background, the swap that is reopened and claims, and the member `maker_payment_settled` of a record whose
//! maker payment is settled.
//!
//! The checks run with the scripted chain and clock of the parent module; the hand-over to the kick-start is noted
//! instead of run, and the reopened swap runs from its record as a restart runs it.

use super::*;
use crate::mm2::lp_swap::recovery_record::{record_attempt, record_confirmed_claim, recovered_later_of, RecoveredLater,
                                           RecoveryBroadcast};
use crate::mm2::lp_swap::swap_v2_common::{RecoveryInFlight, RECOVERY_IN_FLIGHT};
use crate::mm2::lp_swap::taker_swap::reopen_finished::{announce_candidates, check_candidates, reopen_ending,
                                                       ReopenCandidate, ReopenEnding, ReopenPace, REOPEN_LOOKBACK_SECS};
use crate::mm2::lp_swap::{swap_kick_starts, RecoveredSwapAction, RecoveryStage};
use coins::{CoinsContext, TradeFee};
use common::mm_number::MmNumber;
use db_common::sqlite::rusqlite::Connection;
use std::sync::Mutex;

const DAY: u64 = 24 * HOUR;
const ROUND: u64 = 15 * MINUTE;

thread_local! {
    /// The swaps the checks handed to the kick-start.
    static HANDED: RefCell<Vec<Uuid>> = const { RefCell::new(Vec::new()) };
    /// The node that the waits of the checks stop when the clock reaches the moment.
    static STOP_AT: RefCell<Option<(MmArc, u64)>> = const { RefCell::new(None) };
}

/// The waits of the checks: the scripted clock, the lines collected, the hand-over noted.
fn pace() -> ReopenPace {
    ReopenPace {
        round_secs: ROUND,
        coin_poll_secs: 5.,
        lock_touch_secs: 30.,
        look_bound_secs: 5.,
        now_secs: clock,
        sleep: |secs| {
            advance(secs.max(1.) as u64);
            STOP_AT.with(|stop| {
                if let Some((ctx, at)) = stop.borrow().as_ref() {
                    if clock() >= *at && !ctx.is_stopping() {
                        ctx.stop().unwrap();
                    }
                }
            });
            // Lets another future of the test run once.
            let mut yielded = false;
            futures::future::poll_fn(move |cx| {
                if std::mem::replace(&mut yielded, true) {
                    return std::task::Poll::Ready(());
                }
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            })
            .boxed()
        },
        report: |level, line| with_chain(|c| c.lines.push((level, line))),
        hand_over: |_, uuid, _, _| HANDED.with(|handed| handed.borrow_mut().push(uuid)),
    }
}

/// Lets the other futures of the test run once.
async fn yield_now() {
    let mut yielded = false;
    futures::future::poll_fn(|cx| {
        if std::mem::replace(&mut yielded, true) {
            return std::task::Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        std::task::Poll::Pending
    })
    .await
}

fn handed() -> Vec<Uuid> { HANDED.with(|handed| handed.borrow().clone()) }

/// The node stops when a wait of the checks reaches `at` on the scripted clock.
fn stop_at(node: &Node, at: u64) { STOP_AT.with(|stop| *stop.borrow_mut() = Some((node.ctx.clone(), at))) }

/// The fee of a claim on the maker coin, in the maker coin, and its dust limit.
fn fee_of_the_claim(fee: &'static str, coin: &'static str) {
    TestCoin::get_receiver_trade_fee.mock_safe(move |_, _| {
        MockResult::Return(Box::new(futures01::future::ok(TradeFee {
            coin: coin.to_owned(),
            amount: MmNumber::from(fee),
            paid_from_trading_vol: false,
        })))
    });
    TestCoin::min_tx_amount.mock_safe(|_| MockResult::Return("0.0001".parse().unwrap()));
}

impl Node {
    /// A node with a finished swap of `ending`, whose coins are both named "ticker" and activated unless
    /// `maker_coin` names another one.
    fn finished(lock: u64, ending: ReopenEnding, maker_coin: &str) -> Node {
        HANDED.with(|handed| handed.borrow_mut().clear());
        STOP_AT.with(|stop| *stop.borrow_mut() = None);
        fee_of_the_claim("0.001", "ticker");
        let node = Node::new(lock);
        let mut record = node.record();
        if let TakerSwapEvent::Started(data) = &mut record.events[0].event {
            data.maker_coin = maker_coin.to_owned();
            data.taker_coin = "ticker".to_owned();
        }
        block_on(SavedSwap::Taker(record).save_to_db(&node.ctx)).unwrap();
        let coins_ctx = CoinsContext::from_ctx(&node.ctx).unwrap();
        block_on(coins_ctx.add_coin(MmCoinEnum::Test(TestCoin::default()))).unwrap();
        let node = match ending {
            ReopenEnding::SendFailed => node.after(TakerSwapEvent::MakerPaymentSpendFailed("the send failed".into())),
            ReopenEnding::ConfirmFailed => node
                .after(TakerSwapEvent::MakerPaymentSpent(ident(&tx(1))))
                .after(TakerSwapEvent::MakerPaymentSpendConfirmFailed("not confirmed".into())),
        };
        node.after(TakerSwapEvent::Finished)
    }

    fn candidate(&self) -> ReopenCandidate {
        let record = self.record();
        ReopenCandidate {
            uuid: self.uuid,
            maker_coin: record.maker_coin().unwrap(),
            taker_coin: record.taker_coin().unwrap(),
        }
    }

    /// Runs the checks of the candidates until each has a final answer or the node stops.
    fn check(&self, candidates: Vec<ReopenCandidate>) {
        block_on(check_candidates(self.ctx.clone(), candidates, pace()))
    }

    fn settled(&self) -> Option<MakerPaymentSettled> { self.record().maker_payment_settled }

    fn recovered_later(&self) -> Option<RecoveredLater> {
        let refunded = matches!(
            self.settled(),
            Some(MakerPaymentSettled {
                result: MakerPaymentSettlement::Refunded,
                ..
            })
        );
        recovered_later_of(&self.entries(), refunded)
    }
}

fn names(events: &[TakerSavedEvent]) -> Vec<String> {
    events
        .iter()
        .map(|saved| {
            let text = format!("{:?}", saved.event);
            text.split(['(', ' ', '{']).next().unwrap().to_owned()
        })
        .collect()
}

// ---- the records the start looks at ----

/// A record with one condition broken: its name, the record it is made from, and the change that breaks it.
type BrokenRecord<'a> = (&'a str, &'a TakerSavedSwap, Box<dyn Fn(&mut TakerSavedSwap)>);

/// A change of a saved taker record.
type RecordChange = fn(&mut TakerSavedSwap);

/// Each condition of a record that the start looks at, and each one broken: a broken one gives no ending.
#[test]
fn the_records_that_the_start_looks_at() {
    let now = start_clock();
    let lock = now + 100 * HOUR;
    let send_failed = Node::finished(lock, ReopenEnding::SendFailed, "ticker").record();
    let confirm_failed = Node::finished(lock, ReopenEnding::ConfirmFailed, "ticker").record();
    assert_eq!(reopen_ending(&send_failed, now), Some(ReopenEnding::SendFailed));
    assert_eq!(reopen_ending(&confirm_failed, now), Some(ReopenEnding::ConfirmFailed));

    let changed = |record: &TakerSavedSwap, change: &dyn Fn(&mut TakerSavedSwap)| {
        let mut copy: TakerSavedSwap = json::from_value(json::to_value(record).unwrap()).unwrap();
        change(&mut copy);
        copy
    };
    let insert_before_end = |event: TakerSwapEvent| {
        move |record: &mut TakerSavedSwap| {
            let at = record.events.len() - 2;
            record.events.insert(at, TakerSavedEvent {
                timestamp: 0,
                event: event.clone(),
            });
        }
    };
    let set_lock = |lock: u64| {
        move |record: &mut TakerSavedSwap| {
            for saved in record.events.iter_mut() {
                if let TakerSwapEvent::Negotiated(data) = &mut saved.event {
                    data.maker_payment_locktime = lock;
                }
            }
        }
    };
    let settled = |result| {
        move |record: &mut TakerSavedSwap| {
            record.maker_payment_settled = Some(MakerPaymentSettled { result, at: 1 });
        }
    };
    let broken: Vec<BrokenRecord> = vec![
        (
            "a redacted copy",
            &send_failed,
            Box::new(|record: &mut TakerSavedSwap| {
                if let TakerSwapEvent::Started(data) = &mut record.events[0].event {
                    data.maker = H256Json::default();
                }
            }),
        ),
        (
            "no spend of the taker payment",
            &send_failed,
            Box::new(|record: &mut TakerSavedSwap| {
                record
                    .events
                    .retain(|saved| !matches!(saved.event, TakerSwapEvent::TakerPaymentSpent(_)))
            }),
        ),
        (
            "a refund of the taker payment",
            &send_failed,
            Box::new(insert_before_end(TakerSwapEvent::TakerPaymentRefunded(Some(ident(
                &tx(5),
            ))))),
        ),
        (
            "a refund of the taker payment by a watcher",
            &confirm_failed,
            Box::new(insert_before_end(TakerSwapEvent::TakerPaymentRefundedByWatcher(ident(
                &tx(5),
            )))),
        ),
        (
            "a finished refund of the taker payment",
            &send_failed,
            Box::new(insert_before_end(TakerSwapEvent::TakerPaymentRefundFinished)),
        ),
        (
            "a failed send with a claim",
            &send_failed,
            Box::new(insert_before_end(TakerSwapEvent::MakerPaymentSpentByWatcher(ident(
                &tx(5),
            )))),
        ),
        (
            "a failed confirmation without a claim",
            &confirm_failed,
            Box::new(|record: &mut TakerSavedSwap| {
                record
                    .events
                    .retain(|saved| !matches!(saved.event, TakerSwapEvent::MakerPaymentSpent(_)))
            }),
        ),
        (
            "another ending",
            &confirm_failed,
            Box::new(|record: &mut TakerSavedSwap| {
                let at = record.events.len() - 2;
                record.events[at].event = TakerSwapEvent::MakerPaymentSpendConfirmed;
            }),
        ),
        (
            "not finished",
            &send_failed,
            Box::new(|record: &mut TakerSavedSwap| {
                record.events.pop();
            }),
        ),
        (
            "a lock time more than 30 days ago",
            &send_failed,
            Box::new(set_lock(now - REOPEN_LOOKBACK_SECS - 1)),
        ),
        (
            "claimed",
            &send_failed,
            Box::new(settled(MakerPaymentSettlement::Claimed)),
        ),
        (
            "refunded",
            &confirm_failed,
            Box::new(settled(MakerPaymentSettlement::Refunded)),
        ),
    ];
    for (name, record, change) in broken.iter() {
        assert_eq!(reopen_ending(&changed(record, &**change), now), None, "{name}");
    }
    let at_the_limit = changed(&send_failed, &set_lock(now - REOPEN_LOOKBACK_SECS));
    assert_eq!(reopen_ending(&at_the_limit, now), Some(ReopenEnding::SendFailed));
    assert_eq!(REOPEN_LOOKBACK_SECS, 30 * DAY);
}

/// A record with one condition broken is left byte for byte as it is, and its maker payment is not looked at, also
/// when it reaches the checks.
#[test]
fn a_record_with_a_broken_condition_is_not_looked_at() {
    let changes: [(&str, RecordChange); 3] = [
        ("refunded taker payment", |record| {
            let at = record.events.len() - 2;
            let event = TakerSwapEvent::TakerPaymentRefunded(Some(ident(&tx(5))));
            record.events.insert(at, TakerSavedEvent { timestamp: 0, event });
        }),
        ("settled", |record| {
            record.maker_payment_settled = Some(MakerPaymentSettled {
                result: MakerPaymentSettlement::Refunded,
                at: 1,
            });
        }),
        ("old lock", |record| {
            for saved in record.events.iter_mut() {
                if let TakerSwapEvent::Negotiated(data) = &mut saved.event {
                    data.maker_payment_locktime = 1;
                }
            }
        }),
    ];
    for (name, change) in changes {
        start_clock();
        let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
        let mut record = node.record();
        change(&mut record);
        block_on(SavedSwap::Taker(record).save_to_db(&node.ctx)).unwrap();
        let before = node.file();
        script(Chain::default());
        node.check(vec![node.candidate()]);
        assert_eq!(node.file(), before, "{name}");
        assert!(ops().is_empty(), "{name}: {:?}", ops());
        assert!(handed().is_empty(), "{name}");
    }
}

// ---- the checks ----

/// An unclaimed maker payment worth its claim: the record is saved without its finish and handed to the kick-start;
/// the run looks and claims, and the swap ends finished and failed, with the claim as what it got later.
#[test]
fn an_unclaimed_payment_reopens_the_swap_and_the_run_claims_it() {
    start_clock();
    let mut node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    let events_before = node.record().events.len();
    script(Chain {
        sends: [Ok(tx(5))].into(),
        then_read: confirms(&[5]),
        ..Default::default()
    });
    node.check(vec![node.candidate()]);
    assert_eq!(handed(), [node.uuid]);
    let record = node.record();
    assert_eq!(record.events.len(), events_before - 1);
    assert!(!record.is_finished());
    assert_eq!(ops(), ["look"]);
    let info = lines_at(Level::Info);
    assert!(
        info.iter().any(|line| line
            == &format!(
                "Swap {}: the ticker maker payment is unclaimed; the swap is reopened and resumed at its claim",
                node.uuid
            )),
        "{info:?}"
    );
    assert!(
        RecoveryInFlight::enter(node.uuid).is_ok(),
        "the check gave the mark back"
    );

    assert_eq!(node.restart(followed::QUICK), claimed_by(5));
    let record = node.record();
    assert_eq!(names(&record.events)[events_before - 2..], [
        "MakerPaymentSpendFailed",
        "MakerPaymentSpent",
        "MakerPaymentSpendConfirmed",
        "Finished"
    ]);
    assert_eq!(record.is_success(), Ok(false));
    assert!(!record.is_recoverable());
    assert_eq!(record.maker_payment_settled, None);
    assert_eq!(reopen_ending(&record, clock()), None);
    let entries = node.entries();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0].origin, RecoveryOrigin::Swap);
    assert!(entries[0].confirmed_at.is_some());
    let later = node.recovered_later().expect("the claim is what the swap got later");
    assert_eq!(
        (later.action, later.coin.as_str(), later.tx_hash.clone()),
        (RecoveredSwapAction::SpentOtherPayment, "ticker", tx(5).tx_hash())
    );
    assert_eq!(later.confirmed_at, entries[0].confirmed_at);
}

/// A record that ends with a failed confirmation: the reopened run waits for its recorded claim again, and the claim
/// that confirms is written once, also when the confirm stage reads it confirmed twice.
#[test]
fn a_reopened_confirm_stage_writes_its_confirmed_claim_once() {
    start_clock();
    let mut node = Node::finished(clock() + 100 * HOUR, ReopenEnding::ConfirmFailed, "ticker");
    script(Chain {
        then_read: confirms(&[1]),
        ..Default::default()
    });
    node.check(vec![node.candidate()]);
    assert_eq!(handed(), [node.uuid]);
    assert_eq!(node.restart(followed::QUICK), [
        TakerSwapEvent::MakerPaymentSpendConfirmed,
        TakerSwapEvent::Finished
    ]);
    assert_eq!(node.entries().len(), 1);
    // As if the node had stopped between the entry and the event: the next start reads the claim confirmed once
    // more.
    let mut record = node.record();
    record.events.truncate(record.events.len() - 2);
    block_on(SavedSwap::Taker(record).save_to_db(&node.ctx)).unwrap();
    let first = node.entries()[0].clone();
    assert_eq!(node.restart(followed::QUICK), [
        TakerSwapEvent::MakerPaymentSpendConfirmed,
        TakerSwapEvent::Finished
    ]);
    assert_eq!(node.entries(), std::slice::from_ref(&first));
    assert_eq!(first.tx_hash, Some(tx(1).tx_hash()));
    assert_eq!(first.origin, RecoveryOrigin::Swap);
    let record = node.record();
    assert_eq!(record.is_success(), Ok(false));
    assert!(!record.is_recoverable());
}

/// A maker payment that a claim spent and that is final: the record keeps its events and gets the member, the claim is
/// written with `confirmed_at`, and the next start does not look at the swap again. A UTXO claim needs one
/// confirmation; without it the swap is looked at again in the next round, and nothing is written.
#[test]
fn a_claimed_payment_is_settled_and_not_looked_at_again() {
    for utxo in [false, true] {
        start_clock();
        let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
        if utxo {
            utxo_coin();
        }
        let events = node.record().events;
        script(Chain {
            looks: [Look::Spent(tx(9)), Look::Spent(tx(9))].into(),
            reads: match utxo {
                true => [pending(), Ok(())].into(),
                false => Default::default(),
            },
            ..Default::default()
        });
        node.check(vec![node.candidate()]);
        let looks = times_of("look");
        match utxo {
            true => assert_eq!(looks.len(), 2, "one more round after the unconfirmed claim"),
            false => assert_eq!(looks.len(), 1),
        }
        if utxo {
            assert!(looks[1] - looks[0] >= ROUND, "{looks:?}");
        }
        let record = node.record();
        assert_eq!(record.events, events, "utxo {utxo}");
        assert_eq!(
            record.maker_payment_settled.as_ref().map(|settled| settled.result),
            Some(MakerPaymentSettlement::Claimed)
        );
        assert!(!record.is_recoverable());
        assert_eq!(reopen_ending(&record, clock()), None);
        let later = node.recovered_later().unwrap();
        assert_eq!(later.tx_hash, tx(9).tx_hash());
        assert!(later.confirmed_at.is_some());
        assert!(handed().is_empty());
        // A second check of the same record makes no look.
        node.check(vec![node.candidate()]);
        assert_eq!(times_of("look").len(), looks.len());
    }
}

/// Sets the swap's maker-coin confirmation count in the record of `node`.
fn with_maker_coin_count(node: &Node, count: u64) {
    let mut record = node.record();
    match &mut record.events[0].event {
        TakerSwapEvent::Started(data) => data.maker_payment_confirmations = count,
        other => panic!("{other:?}"),
    }
    block_on(SavedSwap::Taker(record).save_to_db(&node.ctx)).unwrap();
}

/// The confirmations each read asked for.
fn counts_asked() -> Vec<u64> { with_chain(|c| c.read_args.iter().map(|args| args.1).collect()) }

/// Maintainer decision of 2026-12-18: a found claim is written as final only with the swap's own maker-coin count,
/// read on every coin. At a count of three a claim below it writes nothing and is looked at again in the next round;
/// at three confirmations it is written as before.
#[test]
fn a_found_claim_is_final_only_at_the_swaps_maker_coin_count() {
    for utxo in [false, true] {
        start_clock();
        let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
        if utxo {
            utxo_coin();
        }
        with_maker_coin_count(&node, 3);
        let before = node.file();
        stop_at(&node, clock() + ROUND / 2);
        script(Chain {
            looks: [Look::Spent(tx(9))].into(),
            reads: [pending()].into(),
            ..Default::default()
        });
        node.check(vec![node.candidate()]);
        assert_eq!(
            node.file(),
            before,
            "utxo {utxo}: a claim below the count writes nothing"
        );
        assert!(node.entries().is_empty(), "utxo {utxo}");
        assert_eq!(counts_asked(), [3], "utxo {utxo}");

        let mut node = node;
        node.ctx = context(&node.dir);
        let coins_ctx = CoinsContext::from_ctx(&node.ctx).unwrap();
        block_on(coins_ctx.add_coin(MmCoinEnum::Test(TestCoin::default()))).unwrap();
        script(Chain {
            looks: [Look::Spent(tx(9))].into(),
            reads: [Ok(())].into(),
            ..Default::default()
        });
        node.check(vec![node.candidate()]);
        assert_eq!(counts_asked(), [3], "utxo {utxo}");
        let record = node.record();
        assert_eq!(
            record.maker_payment_settled.as_ref().map(|settled| settled.result),
            Some(MakerPaymentSettlement::Claimed),
            "utxo {utxo}"
        );
        let later = node.recovered_later().unwrap();
        assert_eq!(later.tx_hash, tx(9).tx_hash());
        assert!(later.confirmed_at.is_some());
        assert!(handed().is_empty());
    }
}

/// At a count of one nothing changes: a coin whose claim is not a UTXO transaction reads nothing, and the found claim
/// is written at once.
#[test]
fn a_found_claim_at_a_count_of_one_is_not_read_on_a_coin_that_is_not_utxo() {
    start_clock();
    let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    with_maker_coin_count(&node, 1);
    script(Chain {
        looks: [Look::Spent(tx(9))].into(),
        ..Default::default()
    });
    node.check(vec![node.candidate()]);
    assert_eq!(ops(), ["look"]);
    assert_eq!(
        node.record().maker_payment_settled.map(|settled| settled.result),
        Some(MakerPaymentSettlement::Claimed)
    );
}

/// A maker payment refunded to the maker, final: the member says so, no claim is written, and the swap is not
/// recoverable. Without the confirmation of a UTXO refund nothing is written.
#[test]
fn a_refunded_payment_is_settled_without_a_claim() {
    start_clock();
    let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::ConfirmFailed, "ticker");
    utxo_coin();
    let before = node.file();
    stop_at(&node, clock() + ROUND / 2);
    script(Chain {
        looks: [Look::Refunded(tx(REFUND))].into(),
        reads: [pending()].into(),
        ..Default::default()
    });
    node.check(vec![node.candidate()]);
    assert_eq!(node.file(), before, "an unconfirmed refund writes nothing");

    let mut node = node;
    node.ctx = context(&node.dir);
    let coins_ctx = CoinsContext::from_ctx(&node.ctx).unwrap();
    block_on(coins_ctx.add_coin(MmCoinEnum::Test(TestCoin::default()))).unwrap();
    script(Chain {
        looks: [Look::Refunded(tx(REFUND))].into(),
        reads: [Ok(())].into(),
        ..Default::default()
    });
    node.check(vec![node.candidate()]);
    let record = node.record();
    assert_eq!(
        record.maker_payment_settled.as_ref().map(|settled| settled.result),
        Some(MakerPaymentSettlement::Refunded)
    );
    assert!(!record.is_recoverable());
    assert!(node.entries().is_empty());
    assert_eq!(node.recovered_later(), None);
}

/// A look without an agreed answer: nothing is written, and the swap is looked at again 15 minutes later, when the
/// payment is found unspent and the swap is reopened.
#[test]
fn a_look_without_an_answer_is_made_again_in_the_next_round() {
    start_clock();
    let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    script(Chain {
        looks: [Look::Unanswered, Look::Nothing].into(),
        ..Default::default()
    });
    node.check(vec![node.candidate()]);
    let looks = times_of("look");
    assert_eq!(looks.len(), 2);
    assert!(
        looks[1] - looks[0] >= ROUND && looks[1] - looks[0] < ROUND + MINUTE,
        "{looks:?}"
    );
    assert_eq!(handed(), [node.uuid]);
}

/// A payment worth no more than the fee of its claim and the dust limit: one warning, and the record stays. A token
/// payment, whose claim fee is paid in another coin, is reopened whatever the fee.
#[test]
fn a_payment_worth_less_than_its_claim_stays_finished() {
    start_clock();
    let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    // The maker amount of the record is 3.54932734.
    fee_of_the_claim("3.54922734", "ticker");
    let before = node.file();
    script(Chain::default());
    node.check(vec![node.candidate()]);
    assert_eq!(node.file(), before);
    assert!(handed().is_empty());
    let warnings = lines_at(Level::Warn);
    assert_eq!(warnings, [format!(
        "Swap {}: the ticker maker payment is unclaimed, but it is worth less than the fee of its claim and the dust \
         limit; the swap stays finished",
        node.uuid
    )]);

    start_clock();
    let token = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    fee_of_the_claim("100", "ETH");
    script(Chain::default());
    token.check(vec![token.candidate()]);
    assert_eq!(handed(), [token.uuid]);
}

/// A candidate whose coin is not activated does not hold up another one, which is checked at once; the first is
/// never looked at while its coin is missing.
#[test]
fn a_candidate_without_its_coins_does_not_hold_up_the_others() {
    start_clock();
    let started = clock();
    let waiting = Node::finished(started + 100 * HOUR, ReopenEnding::SendFailed, "NOTACTIVE");
    stop_at(&waiting, started + HOUR);
    script(Chain::default());
    // A second swap of the same node, whose coins are activated.
    let mut record = waiting.record();
    record.uuid = Uuid::new_v4();
    if let TakerSwapEvent::Started(data) = &mut record.events[0].event {
        data.uuid = record.uuid;
        data.maker_coin = "ticker".to_owned();
    }
    let second = record.uuid;
    block_on(SavedSwap::Taker(record).save_to_db(&waiting.ctx)).unwrap();
    let candidates = vec![waiting.candidate(), ReopenCandidate {
        uuid: second,
        maker_coin: "ticker".to_owned(),
        taker_coin: "ticker".to_owned(),
    }];
    waiting.check(candidates);
    assert_eq!(times_of("look"), [started]);
    assert_eq!(handed(), [second]);
    assert!(waiting.record().is_finished());
}

/// A recovery of the swap that is called during a check is refused as already running; the mark is given back when
/// the check ends.
#[test]
fn a_recovery_during_the_check_is_already_running() {
    start_clock();
    let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    let uuid = node.uuid;
    let answers = Rc::new(RefCell::new(Vec::new()));
    let seen = answers.clone();
    script(Chain {
        then_look: Some(Box::new(move |_| {
            seen.borrow_mut().push(RecoveryInFlight::enter(uuid).err());
            Look::Spent(tx(9))
        })),
        ..Default::default()
    });
    node.check(vec![node.candidate()]);
    assert_eq!(*answers.borrow(), [Some(RECOVERY_IN_FLIGHT.to_owned())]);
    assert!(RecoveryInFlight::enter(uuid).is_ok());
}

/// A recovery that runs when the round comes, and a swap lock that another runner holds, put the check off to the next
/// round; nothing is looked at or written before.
#[test]
fn a_held_mark_or_lock_puts_the_check_off_to_the_next_round() {
    start_clock();
    let started = clock();
    let node = Node::finished(started + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    let before = node.file();
    let in_flight = RefCell::new(Some(RecoveryInFlight::enter(node.uuid).unwrap()));
    script(Chain {
        then_look: Some(Box::new(|_| Look::Spent(tx(9)))),
        ..Default::default()
    });
    // The mark is given back during the first round.
    stop_at(&node, started + 3 * ROUND);
    let ctx = node.ctx.clone();
    let candidate = node.candidate();
    let ended = std::cell::Cell::new(false);
    block_on(async {
        let checks = async {
            check_candidates(ctx, vec![candidate], pace()).await;
            ended.set(true);
        };
        let release = async {
            // A check that ends before then does not leave this wait running.
            while clock() < started + ROUND / 2 && !ended.get() {
                yield_now().await;
            }
            assert_eq!(node.file(), before);
            in_flight.borrow_mut().take();
        };
        futures::join!(checks, release);
    });
    let looks = times_of("look");
    assert_eq!(looks.len(), 1);
    assert!(looks[0] >= started + ROUND, "{looks:?}");

    start_clock();
    let started = clock();
    let node = Node::finished(started + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    let lock = RefCell::new(Some(
        block_on(SwapLock::lock(&node.ctx, node.uuid, 40.)).unwrap().unwrap(),
    ));
    let before = node.file();
    script(Chain::default());
    // The lock is given back during the first round.
    stop_at(&node, started + 3 * ROUND);
    let ctx = node.ctx.clone();
    let candidate = node.candidate();
    let ended = std::cell::Cell::new(false);
    block_on(async {
        let checks = async {
            check_candidates(ctx, vec![candidate], pace()).await;
            ended.set(true);
        };
        let release = async {
            // A check that ends before then does not leave this wait running.
            while clock() < started + ROUND / 2 && !ended.get() {
                yield_now().await;
            }
            assert!(ops().is_empty());
            assert_eq!(node.file(), before);
            lock.borrow_mut().take();
        };
        futures::join!(checks, release);
    });
    let looks = times_of("look");
    assert_eq!(looks.len(), 1);
    assert!(looks[0] >= started + ROUND, "{looks:?}");
    assert_eq!(handed(), [node.uuid]);
}

/// A swap lock lost during a slow look: the check stops, writes nothing, says so in its own line, and the swap is
/// looked at again in the next round.
#[test]
fn a_lock_lost_during_a_slow_look_writes_nothing() {
    start_clock();
    let started = clock();
    let node = Node::finished(started + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    let before = node.file();
    let lock_file = my_swaps_dir(&node.ctx).join(format!("{}.lock", node.uuid));
    script(Chain::default());
    TestCoin::search_for_swap_tx_spend_other.mock_safe(move |_, _, _, _, _, _, _, _| {
        let lock_file = lock_file.clone();
        MockResult::Return(Box::pin(async move {
            // Another runner takes the lock while the look waits for its answer.
            std::fs::write(&lock_file, (common::now_ms() / 1000 + 100).to_string()).unwrap();
            Timer::sleep(1.).await;
            Ok(None)
        }))
    });
    stop_at(&node, started + ROUND / 2);
    block_on(check_candidates(node.ctx.clone(), vec![node.candidate()], ReopenPace {
        lock_touch_secs: 0.05,
        ..pace()
    }));
    assert_eq!(node.file(), before);
    assert!(handed().is_empty());
    let warnings = lines_at(Level::Warn);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].starts_with(&format!(
            "Swap {}: the look at the finished swap stopped because its swap lock was lost (",
            node.uuid
        )),
        "{}",
        warnings[0]
    );
    assert!(warnings[0].ends_with("); nothing was written, and the swap is looked at again in the next round"));
}

/// A swap whose HTLC keys this wallet does not re-derive: one warning with the hint, and the record stays.
#[test]
fn a_swap_of_another_wallet_is_left_as_it_is() {
    start_clock();
    let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    TestCoin::derives_swap_htlc_key.mock_safe(|_| MockResult::Return(true));
    TestCoin::derive_swap_htlc_key_pair
        .mock_safe(|_, _| MockResult::Return(Ok(key_pair_from_seed("another wallet").unwrap())));
    let before = node.file();
    script(Chain::default());
    node.check(vec![node.candidate()]);
    assert_eq!(node.file(), before);
    assert!(ops().is_empty());
    let warnings = lines_at(Level::Warn);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("HTLC key re-derived from this wallet is not"),
        "{}",
        warnings[0]
    );
    assert!(warnings[0].ends_with("Hint: start the node with the wallet (seed and key policy) the swap was started with; its maker payment is then looked at, and the swap is resumed when the payment is unclaimed."));
}

/// The node stops during the look: nothing is written, and the next start looks again and reopens the swap.
#[test]
fn a_stop_during_the_check_is_resumed_by_the_next_start() {
    for found in [Look::Nothing, Look::Spent(tx(9)), Look::Refunded(tx(REFUND))] {
        start_clock();
        let mut node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
        let before = node.file();
        let ctx = node.ctx.clone();
        let mut found = Some(found);
        script(Chain {
            then_look: Some(Box::new(move |_| {
                ctx.stop().unwrap();
                found.take().unwrap_or(Look::Nothing)
            })),
            ..Default::default()
        });
        node.check(vec![node.candidate()]);
        assert_eq!(node.file(), before);
        assert!(node.entries().is_empty());
        assert!(handed().is_empty());

        node.ctx = context(&node.dir);
        let coins_ctx = CoinsContext::from_ctx(&node.ctx).unwrap();
        block_on(coins_ctx.add_coin(MmCoinEnum::Test(TestCoin::default()))).unwrap();
        script(Chain::default());
        node.check(vec![node.candidate()]);
        assert_eq!(handed(), [node.uuid]);
    }
}

/// A stop between the entry of the claim and the member: the next start finds the claim again, writes no second entry
/// and saves the member.
#[test]
fn a_stop_between_the_entry_and_the_member_ends_with_one_entry_and_the_member() {
    start_clock();
    let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    block_on(record_confirmed_claim(
        &node.ctx,
        &node.uuid,
        "ticker",
        &ident(&tx(9)),
        1_700_000_000_000,
    ));
    script(Chain {
        looks: [Look::Spent(tx(9))].into(),
        ..Default::default()
    });
    node.check(vec![node.candidate()]);
    let entries = node.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].confirmed_at, Some(1_700_000_000_000));
    assert!(node.settled().is_some());
}

/// A claim that a recovery sent and that is found confirmed by the check: its entry gets `confirmed_at` and keeps its
/// origin and its time.
#[test]
fn a_manual_claim_found_confirmed_gets_its_time() {
    start_clock();
    let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    let manual = RecoveryEntry {
        started_at: 1_700_000_000_000,
        ended_at: 1_700_000_000_500,
        stage: Some(RecoveryStage::SpendOtherPayment),
        broadcast: RecoveryBroadcast::Accepted,
        action: Some(RecoveredSwapAction::SpentOtherPayment),
        coin: Some("ticker".to_owned()),
        tx_hash: Some(tx(9).tx_hash()),
        tx_hex: Some(BytesJson::from(tx(9).tx_hex())),
        refused_before: Vec::new(),
        error: None,
        repeats: 1,
        origin: RecoveryOrigin::Recovery,
        confirmed_at: None,
        sent_on_one_host: false,
    };
    block_on(record_attempt(&node.ctx, &node.uuid, manual.clone()));
    let before = node.recovered_later().unwrap();
    assert_eq!(before.confirmed_at, None);
    script(Chain {
        looks: [Look::Spent(tx(9))].into(),
        ..Default::default()
    });
    node.check(vec![node.candidate()]);
    let entries = node.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].origin, RecoveryOrigin::Recovery);
    assert_eq!(entries[0].ended_at, manual.ended_at);
    assert!(entries[0].confirmed_at.is_some());
    let after = node.recovered_later().unwrap();
    assert_eq!(
        (after.action, after.coin.clone(), after.tx_hash.clone(), after.timestamp),
        (before.action, before.coin, before.tx_hash, before.timestamp)
    );
    assert!(after.confirmed_at.is_some());
}

/// The start collects a finished swap with an unclaimed maker payment without returning its coins.
#[test]
fn the_start_does_not_wait_for_the_coins_of_a_finished_swap() {
    start_clock();
    // The coins of the record are not activated, so the background checks only wait.
    let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "NOTACTIVE");
    let mut record = node.record();
    if let TakerSwapEvent::Started(data) = &mut record.events[0].event {
        data.taker_coin = "NOTACTIVE".to_owned();
    }
    block_on(SavedSwap::Taker(record).save_to_db(&node.ctx)).unwrap();
    let database = Arc::new(Mutex::new(Connection::open_in_memory().unwrap()));
    let _ = node.ctx.sqlite_connection.pin(database);
    block_on(crate::mm2::database::init_and_migrate_db(&node.ctx)).unwrap();
    let coins = block_on(swap_kick_starts(node.ctx.clone())).unwrap();
    assert!(coins.is_empty(), "{coins:?}");
    node.ctx.stop().unwrap();
}

/// With TRON swaps on, a finished legacy taker swap that names a TRON coin is a candidate of the look at the start, as
/// one without a TRON coin is: the look goes through the spend search and the fee figures of the coin, which a TRON
/// coin answers from its own reads (tested in the `coins` crate). The candidate is the same, whether the coins
/// configuration knows the TRON coin or not.
#[test]
fn a_finished_swap_with_a_tron_coin_is_a_candidate_of_the_start() {
    use crate::mm2::lp_swap::reopen_candidate_of_the_start;
    const { assert!(coins::TRON_SWAPS_AVAILABLE) };

    start_clock();
    let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "TRX");
    let swap = SavedSwap::Taker(node.record());
    let tron_ctx = MmCtxBuilder::default()
        .with_conf(serde_json::json!({ "coins": [{ "coin": "TRX", "mm2": 1,
            "protocol": { "type": "TRX", "protocol_data": { "network": "Nile" } } }] }))
        .into_mm_arc();
    let plain_ctx = MmCtxBuilder::default().into_mm_arc();
    for ctx in [&tron_ctx, &plain_ctx] {
        assert_eq!(
            reopen_candidate_of_the_start(ctx, &swap, clock()),
            Some(node.candidate())
        );
    }
    node.ctx.stop().unwrap();
}

// ---- the member `maker_payment_settled` of a run that ends on the maker's refund ----

/// A run that ends on the maker's confirmed refund saves the member with its failure event, in the send stage and in
/// the confirm stage, for a swap that was never reopened and for a reopened one. The swap is then not recoverable.
#[test]
fn a_run_that_ends_on_the_refund_saves_the_member_with_the_failure() {
    for confirm_stage in [false, true] {
        for reopened in [false, true] {
            start_clock();
            let mut node = match (confirm_stage, reopened) {
                (false, false) => Node::new(clock() + 100 * HOUR),
                (true, false) => node_with_claim(clock() + 100 * HOUR),
                (false, true) => Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker"),
                (true, true) => Node::finished(clock() + 100 * HOUR, ReopenEnding::ConfirmFailed, "ticker"),
            };
            if reopened {
                script(Chain::default());
                node.check(vec![node.candidate()]);
                assert_eq!(handed(), [node.uuid]);
            }
            script(Chain {
                looks: [Look::Refunded(tx(REFUND))].into(),
                then_send: Some(Box::new(|_, number| kept(tx(number)))),
                ..Default::default()
            });
            let events = match reopened {
                true => node.restart(followed::QUICK),
                false => node.run(followed::QUICK),
            };
            refunded_text(&events);
            let record = node.record();
            let settled = record.maker_payment_settled.clone().expect("the member is saved");
            assert_eq!(settled.result, MakerPaymentSettlement::Refunded);
            let failure = &record.events[record.events.len() - 2];
            assert_eq!(settled.at, failure.timestamp, "{confirm_stage} {reopened}");
            assert!(!record.is_recoverable());
            assert_eq!(reopen_ending(&record, clock()), None);
        }
    }
}

/// A record whose failure event set the member and that then gets a claim and its confirmation (an older record
/// without the finish): the claim and its confirmation remove the member when they are saved. A run of such a record
/// no longer claims: it refunds the taker payment (`a_resume_after_the_failure_event_refunds`).
#[test]
fn a_claim_after_the_failure_event_removes_the_member() {
    start_clock();
    let node = Node::new(clock() + 100 * HOUR);
    let swap = node.load().0;
    let failure = TakerSavedEvent {
        timestamp: 5,
        event: TakerSwapEvent::MakerPaymentSpendFailed("the maker refunded".into()),
    };
    block_on(save_my_taker_swap_event(&node.ctx, &swap, failure)).unwrap();
    assert!(node.settled().is_some());
    assert!(!node.record().is_recoverable());
    for event in [
        TakerSwapEvent::MakerPaymentSpent(ident(&tx(5))),
        TakerSwapEvent::MakerPaymentSpendConfirmed,
    ] {
        let saved = TakerSavedEvent { timestamp: 6, event };
        block_on(save_my_taker_swap_event(&node.ctx, &swap, saved)).unwrap();
        assert_eq!(node.record().maker_payment_settled, None);
    }
    let record = node.record();
    assert!(!record.is_recoverable());
}

/// `is_recoverable` is false with the member, whatever its result and the ending; without it a record of a failed
/// send stays recoverable as before.
#[test]
fn a_record_with_the_member_is_not_recoverable() {
    start_clock();
    for ending in [ReopenEnding::SendFailed, ReopenEnding::ConfirmFailed] {
        let node = Node::finished(clock() + 100 * HOUR, ending, "ticker");
        let mut record = node.record();
        assert!(record.is_recoverable(), "{ending:?}");
        for result in [MakerPaymentSettlement::Claimed, MakerPaymentSettlement::Refunded] {
            record.maker_payment_settled = Some(MakerPaymentSettled { result, at: 1 });
            assert!(!record.is_recoverable(), "{ending:?} {result:?}");
        }
    }
}

/// The member is written by its name and its two results; a record without it, as an older build wrote it, loads
/// without it, and a reader that does not know it reads the rest of the record.
#[test]
fn the_member_is_stored_and_a_record_without_it_loads() {
    start_clock();
    let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    let mut record = node.record();
    let without = json::to_value(&record).unwrap();
    assert!(without.get("maker_payment_settled").is_none());
    record.maker_payment_settled = Some(MakerPaymentSettled {
        result: MakerPaymentSettlement::Refunded,
        at: 7,
    });
    let with = json::to_value(&record).unwrap();
    assert_eq!(with["maker_payment_settled"], json!({ "result": "refunded", "at": 7 }));
    let read: TakerSavedSwap = json::from_value(without).unwrap();
    assert_eq!(read.maker_payment_settled, None);

    /// The members an older build reads.
    #[derive(Deserialize)]
    struct OlderReader {
        uuid: Uuid,
        events: Vec<Json>,
    }
    let older: OlderReader = json::from_value(with).unwrap();
    assert_eq!((older.uuid, older.events.len()), (record.uuid, record.events.len()));
}

// ---- the claims of the recovery record in the claim stages ----

/// A claim that a recovery sent with this wallet and that waits in a pool: the reopened send stage asks about it first
/// and takes it as its claim, without a second signature.
#[test]
fn a_kept_claim_of_a_recovery_is_asked_about_before_the_send_stage_signs() {
    start_clock();
    let mut node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    block_on(record_attempt(&node.ctx, &node.uuid, manual_claim(3)));
    followed::coin_answers_about(&[(&tx(3), HELD)]);
    script(Chain {
        then_read: confirms(&[3]),
        ..Default::default()
    });
    node.check(vec![node.candidate()]);
    assert_eq!(handed(), [node.uuid]);
    assert_eq!(node.restart(followed::QUICK), claimed_by(3));
    assert!(times_of(SEND).is_empty(), "{:?}", ops());
}

/// The entry of a claim that a call of `recover_funds_of_swap` sent and the node accepted.
fn manual_claim(number: u32) -> RecoveryEntry {
    let at = common::now_ms();
    RecoveryEntry {
        started_at: at,
        ended_at: at,
        stage: Some(RecoveryStage::SpendOtherPayment),
        broadcast: RecoveryBroadcast::Accepted,
        action: Some(RecoveredSwapAction::SpentOtherPayment),
        coin: Some("ticker".to_owned()),
        tx_hash: Some(tx(number).tx_hash()),
        tx_hex: Some(BytesJson::from(tx(number).tx_hex())),
        refused_before: Vec::new(),
        error: None,
        repeats: 1,
        origin: RecoveryOrigin::Recovery,
        confirmed_at: None,
        sent_on_one_host: false,
    }
}

/// The confirm stage with a claim of the recovery record that is older than the event of its recorded claim: after a
/// restart the recorded claim stays the stage's claim, the older one is never asked about, and nothing is signed.
#[test]
fn an_older_claim_of_the_record_is_not_asked_about_by_the_confirm_stage() {
    let entered = start_clock();
    let mut node = Node::new(entered + 100 * HOUR).with_failed_claim(&tx(2));
    let mut record = node.record();
    let event = TakerSwapEvent::MakerPaymentSpent(ident(&tx(1)));
    record.events.push(TakerSavedEvent {
        timestamp: common::now_ms() + 1000 * HOUR,
        event,
    });
    block_on(SavedSwap::Taker(record).save_to_db(&node.ctx)).unwrap();
    // Asking about another transaction than the recorded claim fails the test.
    followed::coin_answers_about(&[(&tx(1), HELD)]);
    script(Chain {
        reads_last: true,
        then_read: Some(Box::new(move |now, bytes| {
            match now >= entered + 2 * HOUR && bytes == tx(1).tx_hex() {
                true => Ok(()),
                false => pending(),
            }
        })),
        ..Default::default()
    });
    assert_eq!(node.restart(followed::QUICK), [
        TakerSwapEvent::MakerPaymentSpendConfirmed,
        TakerSwapEvent::Finished
    ]);
    assert!(times_of("look").len() >= 2, "{:?}", ops());
    assert!(ops().iter().all(|op| !op.starts_with("send")), "{:?}", ops());
    assert_eq!(followed::asked_about(&tx(1)).0, times_of("look").len());
}

/// A recorded claim that was mined and failed, and a newer claim of the recovery record (ending with a failed
/// confirmation, reopened): before the resend the newer claim is asked about. A node that holds it makes it the
/// current claim, and nothing is signed; a newer claim that was mined and failed as well becomes the current claim
/// first, and one resend follows.
#[test]
fn a_newer_claim_of_the_record_is_asked_about_before_the_resend() {
    for newer in [followed::Read::Held, followed::Read::MinedFailed] {
        start_clock();
        let mut node = Node::finished(clock() + 100 * HOUR, ReopenEnding::ConfirmFailed, "ticker");
        script(Chain::default());
        node.check(vec![node.candidate()]);
        assert_eq!(handed(), [node.uuid]);
        block_on(record_attempt(&node.ctx, &node.uuid, manual_claim(2)));
        let coin = followed::Coin {
            then: newer,
            ..followed::COIN
        };
        followed::coin_answers_about(&[(&tx(1), HELD), (&tx(2), coin), (&tx(1001), HELD)]);
        script(Chain {
            then_read: Some(Box::new(move |_, bytes| {
                if bytes == tx(1).tx_hex() {
                    failed(&tx(1))
                } else if bytes == tx(2).tx_hex() {
                    match newer {
                        followed::Read::Held => Ok(()),
                        _ => failed(&tx(2)),
                    }
                } else {
                    Ok(())
                }
            })),
            ..Default::default()
        });
        assert_eq!(node.restart(followed::QUICK), [
            TakerSwapEvent::MakerPaymentSpendConfirmed,
            TakerSwapEvent::Finished
        ]);
        let sends = ops().iter().filter(|op| op.starts_with("send")).count();
        match newer {
            followed::Read::Held => assert_eq!(sends, 0, "{:?}", ops()),
            _ => assert_eq!(sends, 1, "{:?}", ops()),
        }
        let adopted = format!("Swap {}: ", node.uuid);
        assert!(lines_at(Level::Info)
            .iter()
            .any(|line| line.starts_with(&adopted) && line.contains(&hash_of(&tx(2)))));
        // The claim that confirmed is the one the swap got later.
        let later = node.recovered_later().unwrap();
        let confirmed = match newer {
            followed::Read::Held => tx(2),
            _ => tx(1001),
        };
        assert_eq!(later.tx_hash, confirmed.tx_hash());
        assert!(later.confirmed_at.is_some());
    }
}

/// A recorded claim that another address signed (here the claim of a watcher) on an EVM coin: the rules of the nonces
/// of the node's own address are not used. While a node returns it, the stage waits for it and signs nothing; when no
/// node returns it, a look that finds the payment unspent is followed by one normal send.
#[test]
fn a_claim_of_another_sender_is_waited_for_while_a_node_knows_it() {
    use coins::eth::signed_eth_tx_from_bytes;
    use coins::{RawTransactionError, RawTransactionRes};

    let watcher_claim = TransactionEnum::from(super::super::taker_swap_tests::eth_tx_for_test());
    for known in [true, false] {
        let entered = start_clock();
        let lock = entered + 100 * HOUR;
        let mut node = Node::finished(lock, ReopenEnding::SendFailed, "ticker");
        let mut record = node.record();
        let at = record.events.len() - 2;
        record.events.insert(at, TakerSavedEvent {
            timestamp: 0,
            event: TakerSwapEvent::MakerPaymentSpentByWatcher(ident(&watcher_claim)),
        });
        let last = record.events.len() - 2;
        record.events[last].event = TakerSwapEvent::MakerPaymentSpendConfirmFailed("not confirmed".into());
        block_on(SavedSwap::Taker(record).save_to_db(&node.ctx)).unwrap();
        script(Chain::default());
        node.check(vec![node.candidate()]);
        assert_eq!(handed(), [node.uuid]);

        TestCoin::tx_enum_from_bytes.mock_safe(|_, bytes| {
            let number = bytes.len().checked_sub(4).map(|at| {
                let mut last = [0; 4];
                last.copy_from_slice(&bytes[at..]);
                u32::from_le_bytes(last)
            });
            if let Some(read) = number.map(tx).filter(|read| read.tx_hex() == bytes) {
                return MockResult::Return(Ok(read));
            }
            MockResult::Return(signed_eth_tx_from_bytes(bytes).map(TransactionEnum::from))
        });
        TestCoin::my_address
            .mock_safe(|_| MockResult::Return(Ok("0x00000000000000000000000000000000000000aa".to_owned())));
        match known {
            true => TestCoin::get_raw_transaction.mock_safe(|_, req| {
                MockResult::Return(Box::new(futures01::future::ok(RawTransactionRes {
                    tx_hex: BytesJson::from(req.tx_hash.into_bytes()),
                    tx_json: None,
                })))
            }),
            false => TestCoin::get_raw_transaction.mock_safe(|_, req| {
                MockResult::Return(Box::new(futures01::future::err(
                    RawTransactionError::HashNotExist(req.tx_hash).into(),
                )))
            }),
        }
        followed::coin_answers_about(&[(&tx(1001), HELD)]);
        let watcher_hex = watcher_claim.tx_hex();
        script(Chain {
            reads_last: true,
            then_read: Some(Box::new(move |now, bytes| {
                if bytes == watcher_hex {
                    match now >= entered + 3 * HOUR {
                        true => Ok(()),
                        false => pending(),
                    }
                } else {
                    Ok(())
                }
            })),
            ..Default::default()
        });
        assert_eq!(node.restart(followed::QUICK), [
            TakerSwapEvent::MakerPaymentSpendConfirmed,
            TakerSwapEvent::Finished
        ]);
        let sends = times_of(SEND).len();
        match known {
            true => assert_eq!(sends, 0, "{:?}", ops()),
            false => assert_eq!(sends, 1, "{:?}", ops()),
        }
    }
}

// ---- the taker payment of a swap whose maker payment was refunded ----

/// The line of a candidate at the start names both payments.
#[test]
fn the_line_of_a_candidate_names_both_payments() {
    start_clock();
    let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    script(Chain::default());
    announce_candidates(&[node.candidate()], pace());
    assert_eq!(lines_at(Level::Info), [format!(
        "Swap {} (ticker/ticker) is finished and its maker payment may be unclaimed or its taker payment unrefunded; \
         it is looked at when both coins are activated",
        node.uuid
    )]);
}

/// The maker payment is refunded to the maker and final, and the taker payment is unspent: the member and the removal
/// of the finish are one write, the swap goes to the kick-start, and its run refunds the taker payment. A maker payment
/// worth less than the fee of its claim does not hold this up. Both endings of a record.
#[test]
fn a_refunded_maker_payment_with_an_unspent_taker_payment_reopens_the_swap_for_its_refund() {
    for ending in [ReopenEnding::SendFailed, ReopenEnding::ConfirmFailed] {
        for small in [false, true] {
            start_clock();
            let mut node = Node::finished(clock() + 100 * HOUR, ending, "ticker");
            if small {
                // The maker amount of the record is 3.54932734.
                fee_of_the_claim("3.54922734", "ticker");
            }
            let events_before = node.record().events;
            let looks = own_payment_in_order(vec![|| Ok(None)]);
            let refunds = refunds_of_the_taker_payment();
            script(Chain {
                looks: [Look::Refunded(tx(REFUND))].into(),
                ..Default::default()
            });
            node.check(vec![node.candidate()]);
            let case = format!("{ending:?}, small {small}");
            assert_eq!(handed(), [node.uuid], "{case}");
            assert_eq!(looks.get(), 1, "{case}");
            let record = node.record();
            assert!(!record.is_finished(), "{case}");
            assert_eq!(record.events[..], events_before[..events_before.len() - 1], "{case}");
            assert_eq!(
                record.maker_payment_settled.as_ref().map(|settled| settled.result),
                Some(MakerPaymentSettlement::Refunded),
                "{case}"
            );
            assert_eq!(reopen_ending(&record, clock()), None, "{case}");
            let info = lines_at(Level::Info);
            assert!(
                info.contains(&format!(
                    "Swap {}: the ticker maker payment was refunded to the maker in {} and the ticker taker payment is \
                     not spent by the maker; the swap is reopened and resumed at the refund of the taker payment",
                    node.uuid,
                    hash_of(&tx(REFUND))
                )),
                "{case}: {info:?}"
            );

            script(Chain::default());
            assert_eq!(
                node.restart(followed::QUICK),
                [
                    TakerSwapEvent::TakerPaymentRefunded(Some(ident(&tx(MY_REFUND)))),
                    TakerSwapEvent::Finished
                ],
                "{case}"
            );
            assert_eq!(refunds.get(), 1, "{case}");
            assert!(ops().is_empty(), "{case}: {:?}", ops());
            let record = node.record();
            assert_eq!(record.is_success(), Ok(false), "{case}");
            assert!(!record.is_recoverable(), "{case}");
            assert_eq!(reopen_ending(&record, clock()), None, "{case}");
        }
    }
}

/// The maker payment is refunded to the maker and final, and the taker payment is spent: the swap is settled as
/// before, without a reopen and without a refund.
#[test]
fn a_refunded_maker_payment_with_a_spent_taker_payment_is_settled() {
    start_clock();
    let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    let events = node.record().events;
    let looks = own_payment_in_order(vec![|| Ok(Some(FoundSwapTxSpend::Spent(tx(SPENT_BY))))]);
    script(Chain {
        looks: [Look::Refunded(tx(REFUND))].into(),
        ..Default::default()
    });
    node.check(vec![node.candidate()]);
    assert_eq!(looks.get(), 1);
    assert!(handed().is_empty());
    let record = node.record();
    assert_eq!(record.events, events);
    assert_eq!(
        record.maker_payment_settled.as_ref().map(|settled| settled.result),
        Some(MakerPaymentSettlement::Refunded)
    );
    assert!(!record.is_recoverable());
}

/// A look at the taker payment without an answer: nothing is written, and the swap is looked at again in the next
/// round, when the taker payment is found unspent and the swap is reopened for its refund.
#[test]
fn a_look_at_the_taker_payment_without_an_answer_writes_nothing() {
    start_clock();
    let node = Node::finished(clock() + 100 * HOUR, ReopenEnding::SendFailed, "ticker");
    let before = node.file();
    let path = my_swap_file_path(&node.ctx, &node.uuid);
    let looks = own_payment_in_order(vec![|| Err("no answer of node.example:443".to_owned()), || Ok(None)]);
    let seen_before_the_second = Rc::new(RefCell::new(None));
    let seen = seen_before_the_second.clone();
    let mut made = 0;
    script(Chain {
        then_look: Some(Box::new(move |_| {
            made += 1;
            if made == 2 {
                *seen.borrow_mut() = Some(std::fs::read(&path).unwrap());
            }
            Look::Refunded(tx(REFUND))
        })),
        ..Default::default()
    });
    node.check(vec![node.candidate()]);
    let maker_looks = times_of("look");
    assert_eq!(maker_looks.len(), 2);
    assert!(maker_looks[1] - maker_looks[0] >= ROUND, "{maker_looks:?}");
    assert_eq!(looks.get(), 2);
    assert_eq!(seen_before_the_second.borrow().as_deref(), Some(before.as_slice()));
    assert_eq!(handed(), [node.uuid]);
    assert_eq!(
        node.settled().map(|settled| settled.result),
        Some(MakerPaymentSettlement::Refunded)
    );
}
