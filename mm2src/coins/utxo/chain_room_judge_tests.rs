//! Tests of the room check for several swaps at once: its answers, its cost, and what makes it run again.

use super::super::chain_room_tests::{electrum_fields, mock_electrum_block, mock_electrum_mempool, mock_native_block,
                                     mock_native_entries, native_fields, unspent};
use super::*;
use crate::utxo::rpc_clients::{NativeClientImpl, UtxoRpcClientOps};
use crate::utxo::utxo_standard::UtxoStandardCoin;
use crate::utxo::utxo_tests::utxo_coin_from_fields;
use crate::{MarketCoinOps, MmCoin, UtxoRpcError};
use common::block_on;
use mocktopus::mocking::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const SWAP: SwapKey = [1; 16];

/// A coin whose listing answers `unspents` and counts its calls. The listing locks the record with the runtime's
/// `block_on`, so the judgements below run on a plain executor.
fn coin_listing(fields: UtxoCoinFields, unspents: Vec<UnspentInfo>) -> (UtxoStandardCoin, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    UtxoStandardCoin::get_unspent_ordered_list.mock_safe(move |coin, _| {
        counter.fetch_add(1, Ordering::SeqCst);
        let cache = block_on(coin.as_ref().recently_spent_outpoints.lock());
        MockResult::Return(Box::pin(futures::future::ok((unspents.clone(), cache))))
    });
    (utxo_coin_from_fields(fields), calls)
}

fn ask(places: u32, amount: &str) -> ChainRoomAsk {
    ChainRoomAsk {
        places,
        amount: amount.parse().unwrap(),
    }
}

fn judge(coin: &UtxoStandardCoin, asks: &[ChainRoomAsk], locked: &str) -> ChainRoomJudgement {
    futures::executor::block_on(coin.unconfirmed_chain_rooms(asks.to_vec(), locked.parse().unwrap()))
}

fn changed(coin: &UtxoStandardCoin, last: &ChainRoomState) -> bool {
    futures::executor::block_on(coin.unconfirmed_chain_changed(last.clone()))
}

/// The counts of the refusals, `None` for room.
fn counts(judgement: &ChainRoomJudgement) -> Vec<Option<u64>> {
    judgement
        .answers
        .iter()
        .map(|answer| answer.as_ref().err().map(|refusal| refusal.count))
        .collect()
}

/// One confirmed output of 1 and two unconfirmed ones of 1 each on chains of their own.
fn a_confirmed_and_two_unconfirmed() -> Vec<UnspentInfo> {
    vec![
        unspent(1, 0, 100_000_000, UnspentConfirmation::Confirmed),
        unspent(2, 0, 100_000_000, UnspentConfirmation::Unconfirmed),
        unspent(3, 0, 100_000_000, UnspentConfirmation::Unconfirmed),
    ]
}

/// Every ask gets the answer of the check of one swap, whatever the order of the asks, from one listing and one
/// measurement, and nothing is reserved.
#[test]
fn several_amounts_are_answered_as_the_single_check_does_from_one_listing() {
    let (coin, listings) = coin_listing(native_fields(), a_confirmed_and_two_unconfirmed());
    mock_native_block(100);
    let entries = mock_native_entries(|seed| if seed == 2 { Ok(Some(12)) } else { Ok(Some(11)) });
    let asks = [
        ask(2, "0.5"),
        ask(2, "2.5"),
        ask(2, "1.5"),
        ask(1, "2.5"),
        ask(2, "0.9"),
    ];
    for locked in ["0", "0.3"] {
        listings.store(0, Ordering::SeqCst);
        entries.store(0, Ordering::SeqCst);
        block_on(coin.as_ref().recently_spent_outpoints.lock()).note_own_send();
        let judgement = judge(&coin, &asks, locked);
        assert_eq!(listings.load(Ordering::SeqCst), 1);
        assert_eq!(
            entries.load(Ordering::SeqCst),
            2,
            "each unconfirmed transaction is asked once"
        );
        let single: Vec<_> = asks
            .iter()
            .map(|ask| {
                futures::executor::block_on(coin.unconfirmed_chain_room(ChainRoomRequest {
                    places: ask.places,
                    amount: ask.amount.clone(),
                    locked: locked.parse().unwrap(),
                    reserve_for: None,
                }))
            })
            .collect();
        assert_eq!(judgement.answers, single, "locked {locked}");
        // 1.5 takes the outputs 1 and 2 (12 + 2), 2.5 all three (23 + 2 and 23 + 1).
        assert_eq!(counts(&judgement), vec![None, Some(25), None, Some(24), None]);
    }
    assert_eq!(coin.as_ref().chain_places.reserved(), 0);
}

/// Without a new block, an own send or a change of the ledger nothing is asked, and a native daemon is not even asked
/// for its height while every swap has room: a new block only frees places.
#[test]
fn native_with_room_is_judged_again_after_an_own_send_or_a_ledger_change_only() {
    let (coin, listings) = coin_listing(native_fields(), a_confirmed_and_two_unconfirmed());
    mock_native_block(100);
    mock_native_entries(|_| Ok(Some(1)));
    let ticker = coin.ticker().to_owned();
    let state = judge(&coin, &[ask(1, "2.5")], "0").state.unwrap();
    assert_eq!(state.height, None);
    NativeClientImpl::get_block_count.mock_safe(|_| panic!("the height is not asked"));
    assert!(!changed(&coin, &state));
    assert_eq!(listings.load(Ordering::SeqCst), 1);

    reserve_chain_places(coin.as_ref(), &ticker, SWAP, 2);
    assert!(changed(&coin, &state), "a place was reserved");
    coin.as_ref().chain_places.release_all(&SWAP, &ticker);
    assert!(!changed(&coin, &state), "and given back");

    block_on(coin.as_ref().recently_spent_outpoints.lock()).note_own_send();
    assert!(changed(&coin, &state), "an own send");
}

/// A native daemon is asked for its height while a swap has no room, and a height that cannot be learned is no change.
#[test]
fn native_without_room_is_judged_again_after_a_new_block() {
    let (coin, _) = coin_listing(native_fields(), a_confirmed_and_two_unconfirmed());
    mock_native_block(100);
    mock_native_entries(|_| Ok(Some(12)));
    let judgement = judge(&coin, &[ask(1, "0.5"), ask(1, "2.5")], "0");
    assert_eq!(counts(&judgement), vec![None, Some(25)]);
    let state = judgement.state.unwrap();
    assert_eq!(state.height, Some(100));
    assert!(!changed(&coin, &state));
    mock_native_block(101);
    assert!(changed(&coin, &state));
    NativeClientImpl::get_block_count.mock_safe(|_| {
        MockResult::Return(Box::new(futures01::future::err(
            super::super::chain_room_tests::not_in_mempool(),
        )))
    });
    assert!(!changed(&coin, &state));
}

/// The Electrum servers report their tips by themselves: learning of a new block asks nothing, and one measurement
/// answers every amount.
#[test]
fn electrum_is_judged_again_after_a_reported_block_without_a_request() {
    let (coin, listings) = coin_listing(electrum_fields(), a_confirmed_and_two_unconfirmed());
    ElectrumClient::reported_tips.mock_safe(|_| MockResult::Return(vec![99, 100]));
    mock_electrum_block(100);
    let mempool = mock_electrum_mempool(vec![(2, 0), (3, 0)]);
    reserve_chain_places(coin.as_ref(), coin.ticker(), SWAP, 21);
    let judgement = judge(&coin, &[ask(1, "0.5"), ask(1, "1.5"), ask(1, "2.5")], "0");
    assert_eq!(counts(&judgement), vec![None, None, Some(24)]);
    assert_eq!(listings.load(Ordering::SeqCst), 1);
    assert_eq!(mempool.load(Ordering::SeqCst), 1);

    let state = judgement.state.unwrap();
    assert_eq!((state.tips.clone(), state.height), (vec![99, 100], None));
    ElectrumClient::get_block_count.mock_safe(|_| panic!("the height is not asked"));
    assert!(!changed(&coin, &state));
    ElectrumClient::reported_tips.mock_safe(|_| MockResult::Return(vec![]));
    assert!(
        !changed(&coin, &state),
        "no connection now: nothing is known to have changed"
    );
    ElectrumClient::reported_tips.mock_safe(|_| MockResult::Return(vec![100, 101]));
    assert!(changed(&coin, &state));
}

/// A mempool list that cannot be read is asked once for all the amounts; the own record answers, as for one swap.
#[test]
fn electrum_asks_a_failed_mempool_list_once() {
    let (coin, _) = coin_listing(electrum_fields(), a_confirmed_and_two_unconfirmed());
    ElectrumClient::reported_tips.mock_safe(|_| MockResult::Return(vec![100]));
    mock_electrum_block(100);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    ElectrumClient::scripthash_get_mempool_batch.mock_safe(move |_, _| {
        counter.fetch_add(1, Ordering::SeqCst);
        MockResult::Return(Box::new(futures01::future::err(
            super::super::chain_room_tests::not_in_mempool(),
        )))
    });
    let judgement = judge(&coin, &[ask(1, "1.5"), ask(1, "2.5"), ask(2, "2.5")], "0");
    assert_eq!(counts(&judgement), vec![None, None, None]);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(judgement.state.is_some());
}

/// Outputs that cannot be listed refuse nothing but what the reserved places alone refuse, and the judgement is made
/// again at the next pass.
#[test]
fn a_failed_listing_counts_only_the_reserved_places_and_is_made_again() {
    UtxoStandardCoin::get_unspent_ordered_list.mock_safe(|_, _| {
        MockResult::Return(Box::pin(futures::future::err(
            UtxoRpcError::Internal("no server answers".into()).into(),
        )))
    });
    let coin = utxo_coin_from_fields(native_fields());
    let judgement = judge(&coin, &[ask(1, "0.5"), ask(2, "9")], "0");
    assert_eq!(judgement, ChainRoomJudgement {
        answers: vec![Ok(()), Ok(())],
        state: None,
    });
    reserve_chain_places(coin.as_ref(), coin.ticker(), SWAP, 22);
    assert_eq!(counts(&judge(&coin, &[ask(1, "0.5"), ask(2, "9")], "0")), vec![
        None,
        Some(24)
    ]);
}

/// A coin whose limit is 0 is not checked.
#[test]
fn a_limit_of_zero_asks_nothing() {
    let mut fields = native_fields();
    fields.conf.unconfirmed_chain_limit = 0;
    let (coin, listings) = coin_listing(fields, a_confirmed_and_two_unconfirmed());
    let judgement = judge(&coin, &[ask(30, "2.5")], "0");
    assert_eq!(judgement, ChainRoomJudgement::room_for_all(1));
    assert!(!changed(&coin, &judgement.state.unwrap()));
    assert_eq!(listings.load(Ordering::SeqCst), 0);
}
