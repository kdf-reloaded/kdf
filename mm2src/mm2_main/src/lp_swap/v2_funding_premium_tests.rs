//! The premium of a version-two taker funding at the level of the swap machines: the maker's read of its minimum fee
//! of the funding spend, the time the maker still sends its payment after the taker funding arrived, and a taker
//! that resumes with the premium of its `Initialized` event, and the taker's start balance check with the premium.
//! The read and the guard run with the clock and the sleep the tests give them; the resumed machines are recreated
//! from saved logs over coins whose daemon does not answer; the start runs over scripted daemons.

use super::maker_swap_v2::{funding_arrival_recorded, maker_payment_send_window, read_funding_spend_min_fee,
                           MakerSwapEvent, MinFeeReadEnd, TakerFundingReceived};
use super::swap_v2_common::TakerSwapStorage;
use super::swap_v2_common::{AbortReason, StoredTx, StoredTxPreimage, FUNDING_MIN_FEE_READ_INTERVAL_SECS,
                            FUNDING_MIN_FEE_READ_WINDOW_SECS, MAKER_PAYMENT_SEND_WINDOW_SECS, NEGOTIATION_TIMEOUT_SEC};
use super::swap_v2_record_tests::UTXO_TX_HEX;
use super::swap_v2_start::start_taker_swap_v2;
use super::swap_v2_start_tests::{assert_released, fresh_start, node_with_network};
use super::taker_swap_v2::TakerSwapEvent;
use super::v2_send_fee_reservation_tests::{fee, maker_initialized, maker_machine, maker_negotiation,
                                           maker_waiting_for_taker_funding, node, node_on, taker_initialized,
                                           taker_machine, utxo_coin, SEND_FEE, TAKER_PREMIUM};
use super::v2_start_read_reasons_tests::{assert_nothing_sent, end_with_a_failed_negotiation, first_stored_event,
                                         funding_amount, funding_premium, funding_without_premium, send_fee_estimate,
                                         Daemon, BLOCK, BLOCK_AND_SEND_FEE, UNCONFIRMED};
use super::{compute_dex_fee_v2_with_taker_pubkey_from_coin, get_locked_amount_by_other_swaps,
            release_all_v2_locked_amounts, reserve_v2_amount, LockedAmountV2Kind, BASIC_COMM_TIMEOUT};
use coins::utxo::utxo_standard::UtxoStandardCoin;
use coins::FundingSpendMinFeeError;
use common::block_on;
use common::mm_number::{BigDecimal, MmNumber};
use mm2_state_machine::storable_state_machine::StateMachineStorage;
use std::cell::{Cell, RefCell};
use uuid::Uuid;

/// The arrival time of the taker funding in the tests, in seconds.
const ARRIVED_AT: u64 = 1_800_000_000;

fn minimum() -> BigDecimal { BigDecimal::from(496) / BigDecimal::from(100_000_000) }

fn not_ready() -> Result<BigDecimal, FundingSpendMinFeeError> {
    Err(FundingSpendMinFeeError::NotReady("no connected server".to_owned()))
}

/// The outcome of a scripted read loop: its end, the skip lists of its reads, its sleeps and the clock at its end.
struct ReadRun {
    end: Result<BigDecimal, MinFeeReadEnd>,
    skips: Vec<Vec<String>>,
    sleeps: Vec<f64>,
    ended_at: u64,
}

/// Runs the maker's read loop from `start` with the arrival `arrived_at` over reads that give `outcomes` in order
/// (the last one repeats), with a clock that only the sleeps move.
fn run_reads(
    arrived_at: Option<u64>,
    start: u64,
    outcomes: Vec<Result<BigDecimal, FundingSpendMinFeeError>>,
) -> ReadRun {
    let clock = Cell::new(start);
    let skips = RefCell::new(Vec::new());
    let sleeps = RefCell::new(Vec::new());
    let end = block_on(read_funding_spend_min_fee(
        &Uuid::new_v4(),
        "T",
        arrived_at,
        |skip: Vec<String>| {
            let index = skips.borrow().len().min(outcomes.len() - 1);
            skips.borrow_mut().push(skip);
            let outcome = outcomes[index].clone();
            async move { outcome }
        },
        || clock.get(),
        |secs: f64| {
            sleeps.borrow_mut().push(secs);
            clock.set(clock.get() + secs as u64);
            async {}
        },
    ));
    ReadRun {
        end,
        skips: skips.into_inner(),
        sleeps: sleeps.into_inner(),
        ended_at: clock.get(),
    }
}

/// The two time limits stay inside the taker's wait for the maker payment, the receive budget and the basic
/// communication time, and the read ends before the send window does.
#[test]
fn the_time_limits_stay_inside_the_takers_wait() {
    let takers_wait = NEGOTIATION_TIMEOUT_SEC + BASIC_COMM_TIMEOUT;
    assert!(takers_wait == 180, "the taker waits 180 s for the maker payment");
    assert!(
        MAKER_PAYMENT_SEND_WINDOW_SECS < takers_wait,
        "the send window is inside the taker's wait"
    );
}

// The read ends inside the send window and is made again every 5 s, checked when the tests compile.
const _: () = assert!(
    FUNDING_MIN_FEE_READ_WINDOW_SECS < MAKER_PAYMENT_SEND_WINDOW_SECS,
    "the read ends inside the send window"
);
const _: () = assert!(
    FUNDING_MIN_FEE_READ_INTERVAL_SECS == 5.0,
    "the read is made again every 5 s"
);

/// Addendum C: a read that is not ready for less than 60 s after the funding arrived, then answers, passes. It is
/// made again every 5 s.
#[test]
fn a_read_not_ready_for_a_while_then_answering_passes() {
    let run = run_reads(Some(ARRIVED_AT), ARRIVED_AT, vec![
        not_ready(),
        not_ready(),
        Ok(minimum()),
    ]);
    assert!(run.end == Ok(minimum()), "the read that answers gives the minimum");
    assert!(run.sleeps == vec![5.0, 5.0], "the read is made again every 5 s");
    assert!(run.skips.len() == 3, "three reads are made");
}

/// Addendum C: a read that is still not ready 60 s after the funding arrived refuses, then and no later; a read that
/// starts late waits only for the rest of the window.
#[test]
fn a_read_not_ready_past_60_s_refuses() {
    let run = run_reads(Some(ARRIVED_AT), ARRIVED_AT, vec![not_ready()]);
    assert!(
        run.end == Err(MinFeeReadEnd::NotReadyInTime),
        "a read not ready in time refuses"
    );
    assert!(
        run.ended_at == ARRIVED_AT + FUNDING_MIN_FEE_READ_WINDOW_SECS,
        "the read ends 60 s after the arrival"
    );
    assert!(
        run.skips.len() == 13,
        "a read every 5 s from the arrival to its 60th second"
    );

    let late = run_reads(Some(ARRIVED_AT), ARRIVED_AT + 58, vec![not_ready()]);
    assert!(
        late.end == Err(MinFeeReadEnd::NotReadyInTime),
        "a late read not ready in time refuses"
    );
    assert!(
        late.sleeps == vec![2.0],
        "a late read waits only for the rest of the window"
    );
}

/// Addendum C: a read that is refused (a native daemon's error answer, or the last Electrum server's bad answer)
/// refuses at once, with no wait.
#[test]
fn a_refused_read_refuses_at_once() {
    let refused = Err(FundingSpendMinFeeError::Refused("unknown method".to_owned()));
    let run = run_reads(Some(ARRIVED_AT), ARRIVED_AT, vec![refused]);
    assert!(run.end == Err(MinFeeReadEnd::Refused), "a refused read refuses");
    assert!(run.sleeps.is_empty(), "a refused read does not wait");
    assert!(run.skips.len() == 1, "a refused read is not made again");
}

/// Addendum 2: an Electrum server's bad answer moves the read to another server at once, within the same window.
#[test]
fn a_bad_answer_asks_another_server_at_once() {
    let bad = Err(FundingSpendMinFeeError::BadAnswer {
        server: "first".to_owned(),
        reason: "unknown method".to_owned(),
    });
    let run = run_reads(Some(ARRIVED_AT), ARRIVED_AT, vec![bad, Ok(minimum())]);
    assert!(run.end == Ok(minimum()), "the second server gives the minimum");
    assert!(run.sleeps.is_empty(), "a bad answer does not wait");
    assert!(
        run.skips == vec![Vec::<String>::new(), vec!["first".to_owned()]],
        "the second read skips the first server"
    );

    let late = Err(FundingSpendMinFeeError::BadAnswer {
        server: "first".to_owned(),
        reason: "unknown method".to_owned(),
    });
    let run = run_reads(Some(ARRIVED_AT), ARRIVED_AT + FUNDING_MIN_FEE_READ_WINDOW_SECS, vec![
        late,
        Ok(minimum()),
    ]);
    assert!(
        run.end == Err(MinFeeReadEnd::Refused),
        "a bad answer at the end of the window refuses"
    );
}

/// A swap whose record has no arrival time reads once: a read that is not ready refuses at once.
#[test]
fn a_read_without_an_arrival_time_is_made_once() {
    let run = run_reads(None, ARRIVED_AT, vec![not_ready(), Ok(minimum())]);
    assert!(
        run.end == Err(MinFeeReadEnd::NotReadyInTime),
        "a read not ready refuses at once"
    );
    assert!(run.sleeps.is_empty(), "the read does not wait");
}

fn window_passed(result: Result<(), AbortReason>) -> bool {
    matches!(result, Err(AbortReason::MakerPaymentSendWindowPassed(_)))
}

/// Addendum C: the maker sends its payment up to 150 s after the taker funding arrived, not later, and not when the
/// arrival time is not recorded.
#[test]
fn the_maker_payment_is_sent_only_within_150_s_of_the_arrival() {
    assert!(
        maker_payment_send_window(Some(ARRIVED_AT), ARRIVED_AT).is_ok(),
        "at the arrival"
    );
    assert!(
        maker_payment_send_window(Some(ARRIVED_AT), ARRIVED_AT + MAKER_PAYMENT_SEND_WINDOW_SECS).is_ok(),
        "at 150 s"
    );
    assert!(
        window_passed(maker_payment_send_window(
            Some(ARRIVED_AT),
            ARRIVED_AT + MAKER_PAYMENT_SEND_WINDOW_SECS + 1
        )),
        "after 150 s"
    );
    assert!(
        window_passed(maker_payment_send_window(None, ARRIVED_AT)),
        "with no arrival time"
    );
}

/// The text of a send-window refusal, `None` for any other result.
fn window_text(result: Result<(), AbortReason>) -> Option<String> {
    match result {
        Err(AbortReason::MakerPaymentSendWindowPassed(text)) => Some(text),
        _ => None,
    }
}

/// N3: a record without an arrival time is refused at the start of the first send with the send window's reason and
/// its text for an unknown arrival time; a recorded arrival time passes that check, however old it is, as the window
/// itself is checked just before the send.
#[test]
fn a_record_without_an_arrival_time_is_refused_before_the_read() {
    assert!(funding_arrival_recorded(Some(ARRIVED_AT)).is_ok(), "a recorded arrival");
    assert!(
        funding_arrival_recorded(Some(0)).is_ok(),
        "an old recorded arrival is left to the window"
    );
    let early = window_text(funding_arrival_recorded(None));
    assert!(early.is_some(), "no arrival time is a send-window refusal");
    assert!(
        early == window_text(maker_payment_send_window(None, ARRIVED_AT)),
        "the same text as the window gives"
    );
}

/// The body of `State for TakerFundingReceived<M, T>` in the maker's source.
fn funding_received_body() -> &'static str {
    let source = include_str!("maker_swap_v2.rs");
    let header = " State for TakerFundingReceived<M, T> {";
    let at = source.find(header).expect("the state is missing");
    let body = &source[at + header.len()..];
    let end = body.find("\nimpl").unwrap_or(body.len());
    &body[..end]
}

fn position(body: &str, step: &str) -> usize {
    match body.find(step) {
        Some(at) => at,
        None => panic!("a step of the state is missing"),
    }
}

/// Addendum B and C, N3: in the state that sends the maker payment, the re-entry with a saved maker payment broadcasts
/// it again and returns before the guard, so it is not stopped by the send window; a first send refuses a record
/// without an arrival time before it parses or reads anything, checks the minimum fee before the funding check and
/// the send window just before the payment is saved and sent, with the arrival time of the state.
#[test]
fn the_send_window_guards_the_first_send_only() {
    let body = funding_received_body();
    let saved_read = position(body, "saved_maker_payment(");
    let saved_return = position(
        body,
        ".after_maker_payment_send(sent, saved.funding_spend_preimage, taker_funding_premium, sm)",
    );
    let arrival_check = position(body, "funding_arrival_recorded(self.taker_funding_arrived_at)");
    let parse = position(body, "// Step 1: Parse the funding tx.");
    let min_fee_read = position(body, "read_funding_spend_min_fee(");
    assert!(
        saved_return < arrival_check && arrival_check < parse,
        "a missing arrival time is refused after the saved payment and before Step 1"
    );
    assert!(
        body.matches("funding_arrival_recorded(").count() == 1,
        "the arrival time is checked once"
    );
    let funding_check = position(body, ".validate_taker_funding(validation_args)");
    let guard = position(
        body,
        "maker_payment_send_window(self.taker_funding_arrived_at, now_ms() / 1000)",
    );
    let save = position(body, "maker_payment_save(");
    assert!(
        saved_read < saved_return && saved_return < min_fee_read,
        "the saved payment is sent again before the read"
    );
    assert!(
        min_fee_read < funding_check,
        "the minimum is read before the funding check"
    );
    assert!(
        funding_check < guard && guard < save,
        "the guard runs just before the save"
    );
    assert!(
        body.matches("maker_payment_send_window(").count() == 1,
        "the guard runs once, on the first send"
    );
    assert!(
        body.matches("self.taker_funding_arrived_at").count() == 3,
        "the arrival check, the read and the guard use the state's arrival time"
    );
}

/// Addendum B: the arrival time is taken when the taker funding information arrives, in `WaitingForTakerFunding`.
#[test]
fn the_arrival_time_is_taken_when_the_funding_information_arrives() {
    let source = include_str!("maker_swap_v2.rs");
    let header = " State for WaitingForTakerFunding<M, T> {";
    let at = source.find(header).expect("the state is missing");
    let body = &source[at + header.len()..];
    let body = &body[..body.find("\nimpl").unwrap_or(body.len())];
    let arrival = position(body, "let taker_funding_arrived_at = now_ms() / 1000;");
    let next = position(body, "Some(taker_funding_arrived_at)");
    assert!(arrival < next, "the arrival time is passed to the next state");
}

fn funding_received(arrived_at: Option<u64>) -> MakerSwapEvent {
    MakerSwapEvent::TakerFundingReceived {
        maker_coin_start_block: 1,
        taker_coin_start_block: 2,
        negotiation_data: maker_negotiation(),
        taker_funding: StoredTx::with_fixed_hash(vec![0xAA]),
        maker_payment_trade_fee: fee("M", SEND_FEE),
        taker_funding_arrived_at: arrived_at,
    }
}

fn arrival_of(event: &MakerSwapEvent) -> Option<u64> {
    match event {
        MakerSwapEvent::TakerFundingReceived {
            taker_funding_arrived_at,
            ..
        } => *taker_funding_arrived_at,
        _ => panic!("the state is not TakerFundingReceived"),
    }
}

/// Addendum C: a maker resumed at `TakerFundingReceived` keeps the arrival time of its record, so more than 150 s
/// after it the payment is not sent; a record written before the arrival time was kept resumes without one and does
/// not send either.
#[test]
fn a_resumed_maker_keeps_the_arrival_time_of_its_record() {
    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let log = |last: MakerSwapEvent| vec![maker_initialized(SEND_FEE), maker_waiting_for_taker_funding(), last];

    let (_, resumed) = maker_machine(&ctx, &maker_coin, &taker_coin, log(funding_received(Some(ARRIVED_AT))));
    assert!(
        arrival_of(&resumed) == Some(ARRIVED_AT),
        "the resumed state keeps the arrival time"
    );
    assert!(
        window_passed(maker_payment_send_window(
            arrival_of(&resumed),
            ARRIVED_AT + MAKER_PAYMENT_SEND_WINDOW_SECS + 1
        )),
        "a resumed maker does not send more than 150 s after the arrival"
    );

    // A record written before the member existed has none.
    let mut stored = serde_json::to_value(funding_received(Some(ARRIVED_AT))).unwrap();
    stored["event_data"]
        .as_object_mut()
        .unwrap()
        .remove("taker_funding_arrived_at");
    let old: MakerSwapEvent = serde_json::from_value(stored).unwrap();
    assert!(arrival_of(&old).is_none(), "an old record has no arrival time");
    let (_, resumed) = maker_machine(&ctx, &maker_coin, &taker_coin, log(old));
    assert!(arrival_of(&resumed).is_none(), "the resumed state has no arrival time");
    assert!(
        window_passed(maker_payment_send_window(arrival_of(&resumed), ARRIVED_AT)),
        "a resumed maker without an arrival time does not send"
    );

    // The member is written only when there is a value.
    let written = serde_json::to_value(funding_received(None)).unwrap();
    assert!(
        written["event_data"].get("taker_funding_arrived_at").is_none(),
        "no arrival time is written as no member"
    );
}

/// Test 5: a taker resumed from a record takes the premium of its `Initialized` event, which its funding holds; a
/// record whose `Initialized` event has no premium resumes with zero, whatever the record's column says.
#[test]
fn a_resumed_taker_takes_the_premium_of_its_initialized_event() {
    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));

    let (resumed, _) = taker_machine(&ctx, &maker_coin, &taker_coin, vec![taker_initialized(SEND_FEE)]);
    assert!(
        resumed.taker_premium == MmNumber::from(TAKER_PREMIUM),
        "the premium comes from the Initialized event"
    );

    let mut stored = serde_json::to_value(taker_initialized(SEND_FEE)).unwrap();
    stored["event_data"].as_object_mut().unwrap().remove("taker_premium");
    let old: TakerSwapEvent = serde_json::from_value(stored).unwrap();
    let (resumed, _) = taker_machine(&ctx, &maker_coin, &taker_coin, vec![old]);
    assert!(
        resumed.taker_premium == MmNumber::from(0),
        "a record without the premium resumes with zero"
    );
}

/// Test 6, the start: the taker's balance check at the start asks for the premium with the volume and the dex fee. A
/// balance of `T` that covers the volume, the dex fee and the fee to send the funding, but not the premium, is
/// refused with `BalanceCheckFailure` before anything is reserved or sent; one that covers the premium too starts.
#[test]
fn the_takers_start_balance_check_asks_for_the_premium() {
    for (with_premium, case) in [(false, "short of the premium"), (true, "the premium covered")] {
        let (ctx, _rx) = node_with_network();
        let maker_daemon = Daemon::start_listing(BLOCK, &["100"]);
        let taker_daemon = Daemon::start_listing(BLOCK_AND_SEND_FEE, &["100"]);
        let m = maker_daemon.coin(&ctx, "M", false);
        let t = taker_daemon.coin(&ctx, "T", false);
        let uuid = Uuid::new_v4();

        let funding = funding_amount(&ctx, uuid, &t);
        let Some(send_fee) = send_fee_estimate(&t, &funding) else {
            panic!("the estimate of the fee to send the funding fails");
        };
        let mut available = &funding + &send_fee;
        if !with_premium {
            available = &available - &funding_premium();
        }
        let locked = &MmNumber::from("100") - &available;
        let other_swap = Uuid::new_v4();
        reserve_v2_amount(&ctx, other_swap, LockedAmountV2Kind::Volume, "T", locked);

        let storage = TakerSwapStorage::new(ctx.clone());
        if with_premium {
            let run = {
                let (ctx, m, t) = (ctx.clone(), m.clone(), t.clone());
                std::thread::spawn(move || block_on(start_taker_swap_v2(fresh_start(&ctx, uuid, &m, &t), (&m, &t))))
            };
            assert!(
                matches!(
                    first_stored_event(&storage, uuid),
                    Some(TakerSwapEvent::Initialized { .. })
                ),
                "a balance that covers the premium does not start"
            );
            end_with_a_failed_negotiation(&ctx, uuid, case);
            assert!(run.join().is_ok(), "the run panicked");
        } else {
            block_on(start_taker_swap_v2(fresh_start(&ctx, uuid, &m, &t), (&m, &t)));
            let repr = block_on(storage.get_repr(uuid)).unwrap();
            assert!(
                matches!(repr.events.as_slice(), [TakerSwapEvent::Aborted {
                    reason: AbortReason::BalanceCheckFailure(_)
                }]),
                "a balance short of the premium is not refused at the start"
            );
        }
        // The other swap's lock is released first, so that what is left is the swap's own.
        release_all_v2_locked_amounts(&ctx, &other_swap);
        assert_released(&ctx, uuid, &m, &t);
        assert_nothing_sent([&maker_daemon, &taker_daemon], case);
    }
}

/// The methods the taker coin's daemon answers in the tests of the room check: those of [`BLOCK_AND_SEND_FEE`] and the
/// mempool entry of an unconfirmed output's transaction, which the room check asks.
const ROOM_CHECK_ANSWERS: &[&str] = &[
    "getblockcount",
    "listunspent",
    "importaddress",
    "getnetworkinfo",
    "getmempoolentry",
];

/// The unspent outputs of `T` in the tests of the room check: one confirmed output of `confirmed`, then one unconfirmed
/// output of 30 on a chain too long for the taker's two sends, as one leaked list.
fn confirmed_then_deep_chain(confirmed: &MmNumber) -> &'static [&'static str] {
    let confirmed: &'static str = Box::leak(confirmed.to_decimal().to_string().into_boxed_str());
    let unconfirmed: &'static str = Box::leak(format!("{UNCONFIRMED}30").into_boxed_str());
    Box::leak(vec![confirmed, unconfirmed].into_boxed_slice())
}

/// How often the daemon was asked `method`.
fn times_asked(daemon: &Daemon, method: &str) -> usize { daemon.asked().iter().filter(|m| *m == method).count() }

/// The premium in the taker's room check: the check judges the sends of the whole funding, the volume, the dex fee and
/// the premium. The one confirmed output of `T` covers the volume and the dex fee; an unconfirmed output on a chain too
/// long for the taker's two sends comes after it. When the confirmed output is short of the premium, the funding
/// would spend the unconfirmed output too, so the check refuses and the start ends before the run, as any refusal of
/// the room check does: no record, nothing held, nothing sent. When it covers the premium as well, the check passes
/// and the swap starts.
#[test]
fn the_takers_room_check_counts_the_premium() {
    for (covers_premium, case) in [(false, "short of the premium"), (true, "the premium covered")] {
        let uuid = Uuid::new_v4();
        let without = {
            let (ctx, _rx) = node_with_network();
            let probe = Daemon::start_listing(BLOCK, &["100"]);
            funding_without_premium(&ctx, uuid, &probe.coin(&ctx, "T", false))
        };
        // Half the premium short, or a whole coin over: clear of any rounding to base units.
        let confirmed = if covers_premium {
            &(&without + &funding_premium()) + &MmNumber::from(1)
        } else {
            &without + &(&funding_premium() / &MmNumber::from(2))
        };
        let (ctx, _rx) = node_with_network();
        let maker_daemon = Daemon::start_listing(BLOCK, &["100"]);
        let taker_daemon = Daemon::start_listing(ROOM_CHECK_ANSWERS, confirmed_then_deep_chain(&confirmed));
        let m = maker_daemon.coin(&ctx, "M", false);
        let t = taker_daemon.coin(&ctx, "T", false);
        assert!(
            without == funding_without_premium(&ctx, uuid, &t),
            "the volume and the dex fee differ between the two nodes"
        );

        let storage = TakerSwapStorage::new(ctx.clone());
        if covers_premium {
            let run = {
                let (ctx, m, t) = (ctx.clone(), m.clone(), t.clone());
                std::thread::spawn(move || block_on(start_taker_swap_v2(fresh_start(&ctx, uuid, &m, &t), (&m, &t))))
            };
            assert!(
                matches!(
                    first_stored_event(&storage, uuid),
                    Some(TakerSwapEvent::Initialized { .. })
                ),
                "a confirmed output that covers the premium does not start"
            );
            end_with_a_failed_negotiation(&ctx, uuid, case);
            assert!(run.join().is_ok(), "the run panicked");
        } else {
            block_on(start_taker_swap_v2(fresh_start(&ctx, uuid, &m, &t), (&m, &t)));
            assert!(
                block_on(storage.get_repr(uuid)).is_err(),
                "a confirmed output short of the premium passes the room check"
            );
            assert!(
                times_asked(&taker_daemon, "getmempoolentry") > 0,
                "the room check did not measure the unconfirmed output"
            );
        }
        assert_released(&ctx, uuid, &m, &t);
        assert_nothing_sent([&maker_daemon, &taker_daemon], case);
    }
}

/// The premium is read once: a fresh taker start asks for it before its room check, and its first state takes that
/// read instead of asking again. The premium's only network read is the relay fee of `T` (its own fee is fixed, and
/// no other read of the start asks the relay fee of a coin that does not force it), so the daemon of `T` is asked
/// for it once. The `Initialized` event holds the value read, and the reservation made when it is applied holds the
/// same funding the room check judged, the volume, the dex fee and the premium, with the fee to send it; that
/// reservation counts for any other swap's start (`get_locked_amount_by_other_swaps`).
#[test]
fn a_fresh_taker_start_reads_its_premium_once() {
    const CASE: &str = "one read of the premium";
    let (ctx, _rx) = node_with_network();
    let maker_daemon = Daemon::start_listing(BLOCK, &["100"]);
    let taker_daemon = Daemon::start_listing(BLOCK_AND_SEND_FEE, &["100"]);
    let m = maker_daemon.coin(&ctx, "M", false);
    let t = taker_daemon.coin(&ctx, "T", false);
    let uuid = Uuid::new_v4();

    let run = {
        let (ctx, m, t) = (ctx.clone(), m.clone(), t.clone());
        std::thread::spawn(move || block_on(start_taker_swap_v2(fresh_start(&ctx, uuid, &m, &t), (&m, &t))))
    };
    let storage = TakerSwapStorage::new(ctx.clone());
    let (premium, send_fee) = match first_stored_event(&storage, uuid) {
        Some(TakerSwapEvent::Initialized {
            taker_premium,
            taker_payment_fee_reservable: Some(send_fee),
            ..
        }) => (taker_premium, send_fee),
        Some(_) => panic!("{CASE}: the first event is not Initialized with a reservable send fee"),
        None => panic!("{CASE}: no event was stored"),
    };
    assert!(
        premium == funding_premium(),
        "{CASE}: the Initialized event does not hold the premium read"
    );
    let expected = &funding_amount(&ctx, uuid, &t) + &send_fee;
    let another_start = Uuid::new_v4();
    let mut reserved = false;
    for _ in 0..100 {
        if get_locked_amount_by_other_swaps(&ctx, &another_start, "T") == expected {
            reserved = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(
        reserved,
        "{CASE}: another start does not see the funding with the premium and its send fee"
    );

    end_with_a_failed_negotiation(&ctx, uuid, CASE);
    assert!(run.join().is_ok(), "{CASE}: the run panicked");
    assert!(
        times_asked(&taker_daemon, "getnetworkinfo") == 1,
        "{CASE}: the premium was not read exactly once"
    );
    assert_released(&ctx, uuid, &m, &t);
    assert_nothing_sent([&maker_daemon, &taker_daemon], CASE);
}

/// The maker's status premium: the premium of the validated funding is read right after the funding check, from the
/// funding and the dex fee the check used, and goes with the first send into the event after the maker payment; the
/// send of a saved maker payment again passes none. Nothing is read from the network for it.
#[test]
fn the_maker_reads_the_premium_of_the_validated_funding_after_the_check() {
    let body = funding_received_body();
    let check = position(body, ".validate_taker_funding(validation_args)");
    let read = position(
        body,
        ".taker_funding_premium_v2(&taker_funding, &dex_fee, &sm.taker_volume.to_decimal())",
    );
    let first_send = position(
        body,
        ".after_maker_payment_send(sent, stored_preimage, taker_funding_premium, sm)",
    );
    let send_again = position(
        body,
        ".after_maker_payment_send(sent, saved.funding_spend_preimage, taker_funding_premium, sm)",
    );
    let resent = position(body, "send_saved_again(");
    let resent_premium = position(body, "let taker_funding_premium = self.resent_funding_premium(sm);");
    assert!(check < read, "the premium is read before the funding check");
    assert!(read < first_send, "the first send does not get the premium");
    assert!(send_again < check, "the send again does not come before the check");
    assert!(
        resent < resent_premium && resent_premium < send_again,
        "the premium of a send again is not computed after the saved payment is sent and passed on"
    );
    assert!(
        body.matches(".taker_funding_premium_v2(").count() == 1,
        "the premium is read more than once"
    );

    let source = include_str!("maker_swap_v2.rs");
    let header = "    async fn after_maker_payment_send(";
    let Some(at) = source.find(header) else {
        panic!("the end of the state after the send is missing");
    };
    let end = &source[at..];
    let end = &end[..end.find("\n    }\n").unwrap_or(end.len())];
    assert!(
        end.contains("                taker_funding_premium,\n            ),"),
        "the event after the maker payment does not get the premium"
    );
}

/// A maker resumed at `MakerPaymentSentFundingSpendGenerated` keeps the premium of its record, and the coin's reading
/// of a funding is the premium that record holds: the funding output of 0.1 less the exact taker payment.
#[test]
fn a_resumed_maker_keeps_the_premium_of_its_record() {
    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    // The funding of the test holds 0.1 of `T` in its output 0; the swap's volume is below it.
    let volume = MmNumber::from("0.09");
    let dex_fee = compute_dex_fee_v2_with_taker_pubkey_from_coin(
        mm2_net_config::net_config_for(8762).unwrap(),
        &taker_coin,
        "M",
        &volume,
        &maker_negotiation().taker_coin_htlc_pub,
    );
    let payment = &volume + &dex_fee.total_spend_amount();
    let payment_sat = coins::utxo::sat_from_big_decimal(&payment.to_decimal(), 8).unwrap();
    let expected = MmNumber::from(coins::utxo::utxo_common::big_decimal_from_sat_unsigned(
        10_000_000 - payment_sat,
        8,
    ));
    let Ok(funding) = coins::ParseCoinAssocTypes::parse_tx(&taker_coin, &hex::decode(UTXO_TX_HEX).unwrap()) else {
        panic!("the funding of the test does not parse");
    };
    let read =
        coins::TakerCoinSwapOpsV2::taker_funding_premium_v2(&taker_coin, &funding, &dex_fee, &volume.to_decimal());
    assert!(
        read.map(MmNumber::from) == Some(expected.clone()),
        "the coin does not read the premium of the funding"
    );

    let sent = MakerSwapEvent::MakerPaymentSentFundingSpendGenerated {
        maker_coin_start_block: 1,
        taker_coin_start_block: 2,
        negotiation_data: maker_negotiation(),
        maker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
        taker_funding: StoredTx::with_fixed_hash(vec![0xAA]),
        funding_spend_preimage: StoredTxPreimage {
            preimage: vec![0xCC].into(),
            signature: vec![0xDD].into(),
        },
        taker_funding_premium: Some(expected.clone()),
    };
    let log = vec![maker_initialized(SEND_FEE), maker_waiting_for_taker_funding(), sent];
    let (_, resumed) = maker_machine(&ctx, &maker_coin, &taker_coin, log);
    assert!(
        matches!(
            resumed,
            MakerSwapEvent::MakerPaymentSentFundingSpendGenerated {
                taker_funding_premium: Some(ref premium),
                ..
            } if *premium == expected
        ),
        "a resumed maker does not keep the premium of its record"
    );
}

/// The body of the best-effort read of the premium after a send again, in the maker's source.
fn resent_premium_body() -> &'static str {
    let source = include_str!("maker_swap_v2.rs");
    let header = "    pub(super) fn resent_funding_premium(";
    let Some(at) = source.find(header) else {
        panic!("the read of the premium after a send again is missing");
    };
    let body = &source[at..];
    &body[..body.find("\n    }\n").unwrap_or(body.len())]
}

/// The read of the premium after a saved maker payment was sent again is best effort: it is not async, it does not
/// end the state, and each failure gives `None` with a DEBUG line.
#[test]
fn the_premium_after_a_send_again_is_best_effort() {
    let body = resent_premium_body();
    assert!(
        body.contains("-> Option<MmNumber> {"),
        "the read does not answer an optional premium"
    );
    for forbidden in [
        ".await",
        "change_state(",
        "Aborted",
        "AbortReason",
        "panic!(",
        ".unwrap()",
        ".expect(",
    ] {
        assert!(!body.contains(forbidden), "the read can wait, end the state or panic");
    }
    assert!(
        body.matches("mm2_net_config::net_config_for(sm.ctx.netid())").count() == 1,
        "the read does not take the net configuration once"
    );
    assert!(
        body.matches("return None;").count() == 2,
        "a failure of the read does not give None"
    );
    assert!(
        body.matches("debug!(").count() == 3,
        "a failure of the read has no DEBUG line"
    );
}

/// The read of the premium after a send again: the premium of a funding that parses, and none for a funding that does
/// not parse or on a network without configuration. It answers at once, so the send again goes on in every case.
#[test]
fn the_premium_after_a_send_again_is_read_or_none() {
    let state = |funding: Vec<u8>| {
        TakerFundingReceived::<UtxoStandardCoin, UtxoStandardCoin>::new(
            1,
            2,
            maker_negotiation(),
            StoredTx::with_fixed_hash(funding),
            fee("M", SEND_FEE),
            Some(ARRIVED_AT),
        )
    };
    let ctx = node();
    let (maker_coin, taker_coin) = (utxo_coin(&ctx, "M"), utxo_coin(&ctx, "T"));
    let (mut machine, _) = maker_machine(&ctx, &maker_coin, &taker_coin, vec![maker_initialized(SEND_FEE)]);
    // The funding of the test holds 0.1 of `T` in its output 0; the swap's volume is set below it.
    machine.taker_volume = MmNumber::from("0.09");
    let dex_fee = compute_dex_fee_v2_with_taker_pubkey_from_coin(
        mm2_net_config::net_config_for(8762).unwrap(),
        &taker_coin,
        "M",
        &machine.taker_volume,
        &maker_negotiation().taker_coin_htlc_pub,
    );
    let payment = &machine.taker_volume + &dex_fee.total_spend_amount();
    let payment_sat = coins::utxo::sat_from_big_decimal(&payment.to_decimal(), 8).unwrap();
    let expected = MmNumber::from(coins::utxo::utxo_common::big_decimal_from_sat_unsigned(
        10_000_000 - payment_sat,
        8,
    ));
    let funding = hex::decode(UTXO_TX_HEX).unwrap();
    assert!(
        state(funding.clone()).resent_funding_premium(&machine) == Some(expected),
        "the premium of a funding that parses is not read"
    );
    assert!(
        state(vec![0xAA]).resent_funding_premium(&machine).is_none(),
        "a funding that does not parse gives a premium"
    );

    // A network without configuration: no dex fee can be computed, and no premium is given.
    let other = node_on(1);
    let (maker_coin, taker_coin) = (utxo_coin(&other, "M"), utxo_coin(&other, "T"));
    let (mut machine, _) = maker_machine(&other, &maker_coin, &taker_coin, vec![maker_initialized(SEND_FEE)]);
    machine.taker_volume = MmNumber::from("0.09");
    assert!(
        state(funding).resent_funding_premium(&machine).is_none(),
        "a network without configuration gives a premium"
    );
}
