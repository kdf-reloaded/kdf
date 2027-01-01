//! Tests of the places swaps take in the wallet's chains of unconfirmed transactions: the places by role, the check
//! and its reservation, the release, and the places of the swaps found unfinished at start-up. The helpers for the
//! places a check entered before a swap resumed ([`coins_with_entered_places`]) also serve the tests of the swap runs,
//! and the ledger of places ([`mock_ledger`], [`places_of`]) those of the order matching.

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
pub(crate) struct Ledger {
    places: HashMap<(String, coins::SwapKey), u32>,
    full: Vec<String>,
    asked: Vec<String>,
}

pub(crate) type Shared = Arc<Mutex<Ledger>>;

fn ticker_of(coin: &TestCoin) -> String { coins::MarketCoinOps::ticker(coin).to_owned() }

/// Mocks the test coins' checks, reservations and releases on one ledger: a coin in `full` refuses, any other
/// reserves under the request's swap.
pub(crate) fn mock_ledger(full: &[&str]) -> Shared {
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
                cause: Default::default(),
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

pub(crate) fn places_of(ledger: &Shared, ticker: &str, uuid: &Uuid) -> Option<u32> {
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

/// The start-up entries of `ticker` that no coin check has entered yet.
fn pending(ctx: &MmArc, ticker: &str) -> Vec<(coins::SwapKey, u32)> { coins::unfinished_swap_places(ctx, ticker) }

#[test]
fn unfinished_swaps_note_their_places_in_the_coins_context_until_they_resume() {
    let ctx = ctx();
    let ledger = mock_ledger(&[]);
    let (maker, taker) = (coin("M"), coin("T"));
    let unfinished = Uuid::new_v4();
    note_unfinished_swap(&ctx, unfinished, "M", "T", false);
    assert_eq!(
        pending(&ctx, "T"),
        vec![(*unfinished.as_bytes(), 2)],
        "all the sends of a taker"
    );
    assert!(
        pending(&ctx, "M").is_empty(),
        "a taker sends nothing from the maker coin"
    );
    assert!(
        ledger.lock().unwrap().places.is_empty(),
        "a coin's own check enters them, not the swap layer"
    );

    // The swap resumes: its entries are dropped, and what it still needs is reserved.
    retake_swap_places(&ctx, unfinished, &maker, &taker, SwapPlaces {
        maker_coin: 0,
        taker_coin: 1,
    });
    assert!(pending(&ctx, "T").is_empty());
    assert_eq!(places_of(&ledger, "T", &unfinished), Some(1));

    release_swap_places(&ctx, &unfinished);
    assert_eq!(places_of(&ledger, "T", &unfinished), None);
}

#[test]
fn a_maker_found_unfinished_keeps_its_payment_and_its_qrc20_places() {
    let ctx = ctx();
    let _ledger = mock_ledger(&[]);
    let unfinished = Uuid::new_v4();
    // A maker of RIN for QRC: its payment on RIN, a place on QTUM for the QRC20 side.
    note_unfinished_swap(&ctx, unfinished, "RIN", "QRC", true);
    assert_eq!(pending(&ctx, "RIN"), vec![(*unfinished.as_bytes(), 1)]);
    assert_eq!(pending(&ctx, "QRC"), vec![(*unfinished.as_bytes(), 1)]);
    release_swap_places(&ctx, &unfinished);
    assert!(pending(&ctx, "RIN").is_empty());
    assert!(pending(&ctx, "QRC").is_empty());
}

#[test]
fn a_swap_whose_run_never_took_the_lock_drops_its_places() {
    let ctx = ctx();
    let ledger = mock_ledger(&[]);
    let taker = coin("T");

    // A new maker swap reserved at its answer: released.
    let new = Uuid::new_v4();
    block_on(check_swap_room(&ctx, Some(new), &[leg(&taker, 1)])).unwrap();
    drop_places_of_unrun_swap(&ctx, &new, None);
    assert_eq!(places_of(&ledger, "T", &new), None);

    // A swap resumed from its record: its start-up entries are dropped.
    let resumed = Uuid::new_v4();
    note_unfinished_swap(&ctx, resumed, "M", "T", false);
    drop_places_of_unrun_swap(&ctx, &resumed, Some(&(coin("M"), taker.clone())));
    assert!(pending(&ctx, "T").is_empty());

    // A version-two swap whose state machine started takes its places itself.
    let v2 = Uuid::new_v4();
    note_unfinished_swap(&ctx, v2, "M", "T", true);
    forget_unfinished_swap(&ctx, &v2);
    assert!(pending(&ctx, "M").is_empty());
}

// ---------------------------------------------------------------------------------------------------------------
// The places a coin's check entered into its ledger before the swap resumed. The coins are UTXO coins with their own
// ledgers, over a native daemon that answers only the wallet questions of an activation.

/// A node whose directory of saved swaps exists, so that a swap's lock can be taken.
pub(crate) fn node_with_swaps_dir() -> MmArc {
    let ctx = node_without_swaps_dir();
    std::fs::create_dir_all(crate::mm2::lp_swap::my_swaps_dir(&ctx)).unwrap();
    ctx
}

/// A node whose directory of saved swaps does not exist: taking a swap's lock is an error.
pub(crate) fn node_without_swaps_dir() -> MmArc {
    let dbdir = std::env::temp_dir().join(format!("kdf-chain-places-{}", Uuid::new_v4()));
    MmCtxBuilder::default()
        .with_conf(json!({ "netid": 8762, "dbdir": dbdir.to_str().unwrap() }))
        .with_secp256k1_key_pair(keys::KeyPair::random_compressed())
        .into_mm_arc()
}

/// A loopback daemon that answers the wallet questions an activation asks and nothing else: it has no named wallets
/// (`listwallets` is an unknown method), its default wallet is a legacy wallet, and every address is in it. Returns
/// the port. Its threads end with the test process.
pub(crate) fn wallet_daemon() -> u16 {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            std::thread::spawn(move || {
                let mut stream = stream.unwrap();
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                // The head and the body may arrive in separate segments: read up to the declared length.
                let body = loop {
                    let n = stream.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&chunk[..n]);
                    let Some(end) = raw.windows(4).position(|window| window == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&raw[..end]).to_ascii_lowercase();
                    let length = head
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if raw.len() >= end + 4 + length {
                        break raw[end + 4..].to_vec();
                    }
                };
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let (status, answer) = match request["method"].as_str().unwrap_or_default() {
                    "listwallets" => (
                        "404 Not Found",
                        json!({"result": null, "error": {"code": -32601, "message": "Method not found"}, "id": request["id"]}),
                    ),
                    "getwalletinfo" => (
                        "200 OK",
                        json!({"result": {"walletname": ""}, "error": null, "id": request["id"]}),
                    ),
                    "validateaddress" => (
                        "200 OK",
                        json!({"result": {"isvalid": true, "address": "", "scriptPubKey": "", "isscript": false,
                            "ismine": true, "iswatchonly": false}, "error": null, "id": request["id"]}),
                    ),
                    _ => (
                        "404 Not Found",
                        json!({"result": null, "error": {"code": -32601, "message": "Method not found"}, "id": request["id"]}),
                    ),
                };
                let answer = answer.to_string();
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            });
        }
    });
    port
}

/// The UTXO coin `ticker` of the node `ctx`.
pub(crate) fn utxo_coin(ctx: &MmArc, ticker: &str) -> MmCoinEnum {
    let confpath = std::env::temp_dir().join(format!("kdf-chain-places-{}.conf", Uuid::new_v4()));
    // The daemon answers the wallet questions of the activation and nothing else.
    std::fs::write(
        &confpath,
        format!("rpcuser=user\nrpcpassword=password\nrpcport={}\n", wallet_daemon()),
    )
    .unwrap();
    let conf = json!({
        "coin": ticker, "asset": ticker, "txfee": 1000, "decimals": 8, "confpath": confpath.to_str().unwrap(),
    });
    let params = coins::utxo::UtxoActivationParams::from_legacy_req(&json!({ "method": "enable" })).unwrap();
    let coin = block_on(coins::utxo::utxo_standard::utxo_standard_coin_with_priv_key(
        ctx, ticker, &conf, &params, &[1; 32],
    ))
    .unwrap();
    std::fs::remove_file(confpath).unwrap();
    MmCoinEnum::UtxoCoin(coin)
}

/// The places reserved in the ledger of a coin of [`coins_with_entered_places`].
pub(crate) fn reserved(coin: &MmCoinEnum) -> u64 {
    match coin {
        MmCoinEnum::UtxoCoin(coin) => coin.as_ref().chain_places.reserved(),
        other => panic!("not a UTXO coin: {}", other.ticker()),
    }
}

/// The maker coin `M` and the taker coin `T` after the swap `uuid` was noted at start-up and another swap's check of
/// each coin entered its places into the coin's ledger.
pub(crate) fn coins_with_entered_places(ctx: &MmArc, uuid: Uuid, is_maker: bool) -> (MmCoinEnum, MmCoinEnum) {
    let coins = (utxo_coin(ctx, "M"), utxo_coin(ctx, "T"));
    note_unfinished_swap(ctx, uuid, "M", "T", is_maker);
    // The side the role sends nothing from has a place too, as a coin of a QRC20 token's side has.
    let other_side = if is_maker { "T" } else { "M" };
    note_unfinished_swap_places(ctx, *uuid.as_bytes(), other_side, 1);
    block_on(check_swap_room(ctx, None, &[leg(&coins.0, 1), leg(&coins.1, 1)])).unwrap();
    assert!(pending(ctx, "M").is_empty() && pending(ctx, "T").is_empty());
    assert_eq!(
        (reserved(&coins.0), reserved(&coins.1)),
        if is_maker { (1, 1) } else { (1, 2) },
        "the checks entered the places into the ledgers"
    );
    coins
}

/// A resumed swap whose lock was not obtained: places that nothing in this process holds are released from the
/// ledgers of both coins.
#[test]
fn an_unobtained_lock_releases_the_places_a_check_entered_when_no_run_holds_them() {
    for is_maker in [true, false] {
        let ctx = node_with_swaps_dir();
        let uuid = Uuid::new_v4();
        let coins = coins_with_entered_places(&ctx, uuid, is_maker);
        // An entry that no check has entered goes too.
        note_unfinished_swap_places(&ctx, *uuid.as_bytes(), "OTHER", 1);
        // Another swap's places stay.
        coins.1.reserve_chain_places([7; 16], 4);
        drop_places_of_unrun_swap(&ctx, &uuid, Some(&coins));
        assert_eq!((reserved(&coins.0), reserved(&coins.1)), (0, 4), "is_maker: {is_maker}");
        assert!(pending(&ctx, "OTHER").is_empty());
    }
}

/// A resumed swap whose lock was not obtained because another run in this process has it: that run keeps the places,
/// from its start until it ends.
#[test]
fn an_unobtained_lock_releases_nothing_that_another_run_holds() {
    for is_maker in [true, false] {
        let ctx = node_with_swaps_dir();
        let uuid = Uuid::new_v4();
        let coins = coins_with_entered_places(&ctx, uuid, is_maker);
        let both = || (reserved(&coins.0), reserved(&coins.1));
        let entered = both();

        let running = SwapPlacesGuard::new(&ctx, uuid);
        assert!(hold_places_of_resumed_swap(&ctx, uuid, &coins.0, &coins.1));
        drop_places_of_unrun_swap(&ctx, &uuid, Some(&coins));
        assert_eq!(both(), entered, "the run has not taken its places back yet");
        assert!(!hold_places_of_resumed_swap(&ctx, uuid, &coins.0, &coins.1));

        retake_swap_places(&ctx, uuid, &coins.0, &coins.1, SwapPlaces {
            maker_coin: 1,
            taker_coin: 1,
        });
        drop_places_of_unrun_swap(&ctx, &uuid, Some(&coins));
        assert_eq!(both(), (1, 1), "the run took the places it still needs");

        drop(running);
        assert_eq!(both(), (0, 0));
    }
}
