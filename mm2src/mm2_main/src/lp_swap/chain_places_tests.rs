//! Tests of the places swaps take in the wallet's chains of unconfirmed transactions: the places by role, the check
//! and its reservation, the release, and the places of the swaps found unfinished at start-up.

use super::*;
use coins::{MmCoin, TestCoin};
use common::block_on;
use mm2_core::mm_ctx::MmCtxBuilder;
use mocktopus::mocking::*;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A ledger of places shared by every test coin, by coin ticker and swap, and the coins without room.
#[derive(Default)]
struct Ledger {
    places: HashMap<(String, coins::SwapKey), u32>,
    full: Vec<String>,
    asked: Vec<String>,
}

type Shared = Arc<Mutex<Ledger>>;

fn ticker_of(coin: &TestCoin) -> String { coins::MarketCoinOps::ticker(coin).to_owned() }

/// Mocks the test coins' checks, reservations and releases on one ledger: a coin in `full` refuses, any other
/// reserves under the request's swap.
fn mock_ledger(full: &[&str]) -> Shared {
    let ledger: Shared = Arc::new(Mutex::new(Ledger {
        full: full.iter().map(|t| (*t).to_owned()).collect(),
        ..Default::default()
    }));
    let shared = ledger.clone();
    TestCoin::unconfirmed_chain_room.mock_safe(move |coin, request| {
        let ticker = ticker_of(coin);
        let mut ledger = shared.lock().unwrap();
        ledger.asked.push(ticker.clone());
        let answer = if ledger.full.contains(&ticker) {
            Err(ChainRoomRefusal {
                ticker,
                count: 24,
                limit: 23,
            })
        } else {
            if let Some(key) = request.reserve_for {
                ledger.places.entry((ticker, key)).or_insert(request.places);
            }
            Ok(())
        };
        MockResult::Return(Box::pin(async move { answer }))
    });
    let shared = ledger.clone();
    TestCoin::reserve_chain_places.mock_safe(move |coin, key, places| {
        shared
            .lock()
            .unwrap()
            .places
            .entry((ticker_of(coin), key))
            .or_insert(places);
        MockResult::Return(())
    });
    let shared = ledger.clone();
    TestCoin::release_chain_places.mock_safe(move |coin, key| {
        shared.lock().unwrap().places.remove(&(ticker_of(coin), *key));
        MockResult::Return(())
    });
    ledger
}

fn places_of(ledger: &Shared, ticker: &str, uuid: &Uuid) -> Option<u32> {
    ledger
        .lock()
        .unwrap()
        .places
        .get(&(ticker.to_owned(), *uuid.as_bytes()))
        .copied()
}

fn asked(ledger: &Shared) -> Vec<String> { std::mem::take(&mut ledger.lock().unwrap().asked) }

fn ctx() -> MmArc {
    MmCtxBuilder::default()
        .with_conf(json!({
            "coins": [
                {"coin": "QRC", "protocol": {"type": "QRC20", "protocol_data": {"platform": "QTUM"}}},
                {"coin": "RIN", "protocol": {"type": "UTXO"}}
            ]
        }))
        .into_mm_arc()
}

fn coin(ticker: &str) -> MmCoinEnum { MmCoinEnum::Test(TestCoin::new(ticker)) }

fn leg<'a>(coin: &'a MmCoinEnum, places: u32) -> SwapLeg<'a> {
    SwapLeg {
        coin,
        places,
        amount: 1.into(),
    }
}

#[test]
fn the_places_of_each_role() {
    let places = |maker_coin, taker_coin| SwapPlaces { maker_coin, taker_coin };
    // The taker: the fee and the payment, the payment alone without a fee.
    assert_eq!(taker_places(true, false, false), places(0, 2));
    assert_eq!(taker_places(false, false, false), places(0, 1));
    // The maker: the payment.
    assert_eq!(maker_places(false, false), places(1, 0));
    // A QRC20 coin adds a place on QTUM for each side it is on.
    assert_eq!(taker_places(true, true, false), places(1, 2));
    assert_eq!(taker_places(true, false, true), places(0, 3));
    assert_eq!(maker_places(true, false), places(2, 0));
    assert_eq!(maker_places(false, true), places(1, 1));
    assert_eq!(maker_places(true, true), places(2, 1));
}

#[test]
fn a_check_with_a_swap_reserves_and_the_swap_end_releases() {
    let ctx = ctx();
    let ledger = mock_ledger(&[]);
    let (maker, taker) = (coin("M"), coin("T"));
    let uuid = Uuid::new_v4();
    block_on(check_swap_room(&ctx, Some(uuid), &[leg(&taker, 2), leg(&maker, 0)])).unwrap();
    assert_eq!(asked(&ledger), vec!["T"], "a coin with no place is not checked");
    assert_eq!(places_of(&ledger, "T", &uuid), Some(2));

    // The swap holds its places: it is not judged again.
    block_on(check_swap_room(&ctx, Some(uuid), &[leg(&taker, 2)])).unwrap();
    assert!(asked(&ledger).is_empty());

    // A check without a swap reserves nothing.
    block_on(check_swap_room(&ctx, None, &[leg(&taker, 2)])).unwrap();
    assert_eq!(asked(&ledger), vec!["T"]);
    assert_eq!(ledger.lock().unwrap().places.len(), 1);

    {
        let _guard = SwapPlacesGuard::new(&ctx, uuid);
    }
    assert_eq!(
        places_of(&ledger, "T", &uuid),
        None,
        "the end of the run releases every place"
    );
}

#[test]
fn a_refusal_on_one_coin_releases_what_the_check_reserved_on_the_other() {
    let ctx = ctx();
    let ledger = mock_ledger(&["M"]);
    let (maker, taker) = (coin("M"), coin("T"));
    let uuid = Uuid::new_v4();
    let refusal = block_on(check_swap_room(&ctx, Some(uuid), &[leg(&taker, 2), leg(&maker, 1)])).unwrap_err();
    assert_eq!(refusal.ticker, "M");
    assert_eq!(asked(&ledger), vec!["T", "M"]);
    assert!(ledger.lock().unwrap().places.is_empty());
    // Nothing is left noted for the swap: a later check judges both coins again.
    ledger.lock().unwrap().full.clear();
    block_on(check_swap_room(&ctx, Some(uuid), &[leg(&taker, 2), leg(&maker, 1)])).unwrap();
    assert_eq!(asked(&ledger), vec!["T", "M"]);
}

#[test]
fn unfinished_swaps_take_their_places_before_a_coin_is_judged() {
    let ctx = ctx();
    let ledger = mock_ledger(&[]);
    let (maker, taker) = (coin("M"), coin("T"));
    let unfinished = Uuid::new_v4();
    note_unfinished_swap(&ctx, unfinished, "M", "T", false);
    assert!(
        ledger.lock().unwrap().places.is_empty(),
        "nothing is taken before a coin is judged"
    );

    // A new swap judged on T: the unfinished swap's places come first, without a check.
    let new = Uuid::new_v4();
    block_on(check_swap_room(&ctx, Some(new), &[leg(&taker, 2)])).unwrap();
    assert_eq!(
        places_of(&ledger, "T", &unfinished),
        Some(2),
        "all the sends of a taker"
    );
    assert_eq!(
        places_of(&ledger, "M", &unfinished),
        None,
        "the maker coin was not judged"
    );

    // The swap resumes: what it still needs replaces what it held, and its other start-up entries are dropped.
    retake_swap_places(&ctx, unfinished, &maker, &taker, SwapPlaces {
        maker_coin: 0,
        taker_coin: 1,
    });
    assert_eq!(places_of(&ledger, "T", &unfinished), Some(1));
    block_on(check_swap_room(&ctx, None, &[leg(&maker, 1)])).unwrap();
    assert_eq!(places_of(&ledger, "M", &unfinished), None);

    release_swap_places(&ctx, &unfinished);
    assert_eq!(places_of(&ledger, "T", &unfinished), None);
    assert_eq!(places_of(&ledger, "T", &new), Some(2));
}

#[test]
fn a_maker_found_unfinished_keeps_its_payment_and_its_qrc20_places() {
    let ctx = ctx();
    let ledger = mock_ledger(&[]);
    let (qrc, rin) = (coin("QRC"), coin("RIN"));
    let unfinished = Uuid::new_v4();
    // A maker of RIN for QRC: its payment on RIN, a place on QTUM for the QRC20 side.
    note_unfinished_swap(&ctx, unfinished, "RIN", "QRC", true);
    block_on(check_swap_room(&ctx, None, &[leg(&rin, 1), leg(&qrc, 1)])).unwrap();
    assert_eq!(places_of(&ledger, "RIN", &unfinished), Some(1));
    assert_eq!(places_of(&ledger, "QRC", &unfinished), Some(1));
    release_swap_places(&ctx, &unfinished);
    assert!(ledger.lock().unwrap().places.is_empty());
}

#[test]
fn a_swap_whose_run_never_took_the_lock_drops_its_places() {
    let ctx = ctx();
    let ledger = mock_ledger(&[]);
    let taker = coin("T");

    // A new maker swap reserved at its answer: released.
    let new = Uuid::new_v4();
    block_on(check_swap_room(&ctx, Some(new), &[leg(&taker, 1)])).unwrap();
    drop_places_of_unrun_swap(&ctx, &new, true);
    assert_eq!(places_of(&ledger, "T", &new), None);

    // A swap resumed from its record: its start-up entries are dropped, nothing is taken for it.
    let resumed = Uuid::new_v4();
    note_unfinished_swap(&ctx, resumed, "M", "T", false);
    drop_places_of_unrun_swap(&ctx, &resumed, false);
    block_on(check_swap_room(&ctx, None, &[leg(&taker, 1)])).unwrap();
    assert_eq!(places_of(&ledger, "T", &resumed), None);

    // A version-two swap whose state machine started takes its places itself.
    let v2 = Uuid::new_v4();
    note_unfinished_swap(&ctx, v2, "M", "T", true);
    forget_unfinished_swap(&ctx, &v2);
    block_on(check_swap_room(&ctx, None, &[leg(&coin("M"), 1)])).unwrap();
    assert_eq!(places_of(&ledger, "M", &v2), None);
}
