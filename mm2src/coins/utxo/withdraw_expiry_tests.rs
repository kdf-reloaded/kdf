//! Tests of the expiry of a promoted withdraw entry (CRD ch.38 R38.5B.10, tests T38.5B.11 to T38.5B.17 and
//! T38.5B.19). The clocks are given to the functions, so no test sleeps.

use super::*;
use crate::utxo::rpc_clients::{NativeClientImpl, UnspentConfirmation, UnspentInfo, UtxoRpcError, VerboseBlock,
                               VerboseBlockHeaderTime};
use crate::utxo::utxo_tests::native_client_for_test;
use crate::utxo::RecentlySpentOutPoints;
use chain::{OutPoint, TransactionOutput};
use futures01::Future;
use keys::bytes::Bytes;
use mm2_err_handle::prelude::MmError;
use mocktopus::mocking::*;
use primitives::hash::H256;
use rpc::v1::types::H256 as H256Json;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The wall clock of the tests, in seconds.
const WALL: u64 = 1_800_000_000;
const SECOND_MS: u64 = 1000;
const MINUTE_MS: u64 = 60 * SECOND_MS;
const HOUR_MS: u64 = 60 * MINUTE_MS;

fn own_script() -> Bytes { Bytes::from(vec![5u8; 25]) }

fn txid(seed: u8) -> H256 { H256::from([seed; 32]) }

fn outpoint(seed: u8, index: u32) -> OutPoint {
    OutPoint {
        hash: txid(seed),
        index,
    }
}

/// An output the backend lists: confirmed, at height 10.
fn listed(seed: u8, value: u64) -> UnspentInfo {
    UnspentInfo {
        outpoint: outpoint(seed, 0),
        value,
        height: Some(10),
        confirmation: UnspentConfirmation::Confirmed,
    }
}

/// The output `index` of the own transaction `seed`, as the record supplies it.
fn supplied(seed: u8, index: u32, value: u64) -> UnspentInfo {
    UnspentInfo {
        outpoint: outpoint(seed, index),
        value,
        height: None,
        confirmation: UnspentConfirmation::Unconfirmed,
    }
}

/// The outputs of a send of `seed`: one to another script, then the change to the record's script (index 1).
fn outputs(change: u64) -> Vec<TransactionOutput> {
    vec![
        TransactionOutput {
            value: 1_000,
            script_pubkey: Bytes::from(vec![6u8; 25]),
        },
        TransactionOutput {
            value: change,
            script_pubkey: own_script(),
        },
    ]
}

/// Builds a withdraw of `seed` spending `input`, keeps it pending at `noted_ms` and promotes it at `promoted_ms`.
fn promote(
    record: &mut RecentlySpentOutPoints,
    noted_ms: u64,
    promoted_ms: u64,
    seed: u8,
    input: UnspentInfo,
    change: u64,
) {
    record.note_pending_withdraw_at(noted_ms, &[seed], vec![input], txid(seed), outputs(change));
    assert!(record.promote_pending_withdraw_at(promoted_ms, &[seed]));
}

fn set_window(record: &RecentlySpentOutPoints, window: Option<BlockWindow>) {
    record.withdraw_expiry.state().window = window;
}

fn window(mean_gap: u64, newest: u64) -> Option<BlockWindow> {
    Some(BlockWindow {
        tip: 100,
        newest,
        mean_gap: Some(mean_gap),
    })
}

/// The outpoints the listing offers for the backend's `listed` outputs.
fn listing(record: &RecentlySpentOutPoints, listed: &[UnspentInfo]) -> HashSet<OutPoint> {
    record
        .replace_spent_outputs_with_cache(listed.iter().cloned().collect())
        .into_iter()
        .map(|unspent| unspent.outpoint)
        .collect()
}

fn set_of(outpoints: &[OutPoint]) -> HashSet<OutPoint> { outpoints.iter().cloned().collect() }

/// T38.5B.11 (R38.5B.10 item 3): the mean gap and the bounds of the period.
#[test]
fn t38_5b_11_mean_gap_and_bounds() {
    // Unsorted times: (newest − oldest) / (n − 1).
    let times = [1_000_600u32, 1_000_000, 1_000_300, 1_001_000, 1_000_100];
    assert_eq!(
        BlockWindow::from_times(7, &times),
        Some(BlockWindow {
            tip: 7,
            newest: 1_001_000,
            mean_gap: Some(250),
        })
    );
    // Equal times: a mean gap of zero.
    let equal = BlockWindow::from_times(7, &[1_000_000; 11]).unwrap();
    assert_eq!(equal.mean_gap, Some(0));
    // One block: no mean gap; none: no window.
    assert_eq!(BlockWindow::from_times(7, &[1_000_000]).unwrap().mean_gap, None);
    assert_eq!(BlockWindow::from_times(7, &[]), None);

    // 3 × the mean gap inside the bounds.
    assert_eq!(expiry_period_secs(window(600, WALL).as_ref(), WALL), 1_800);
    // The floor of 5 minutes.
    assert_eq!(expiry_period_secs(window(60, WALL).as_ref(), WALL), 300);
    assert_eq!(expiry_period_secs(window(0, WALL).as_ref(), WALL), 300);
    // The ceiling of 24 hours.
    assert_eq!(expiry_period_secs(window(40_000, WALL).as_ref(), WALL), 86_400);
    // No window known: the ceiling.
    assert_eq!(expiry_period_secs(None, WALL), 86_400);
    // A newest block time ahead of the wall clock leaves the mean gap in force.
    assert_eq!(expiry_period_secs(window(600, WALL + 5_000).as_ref(), WALL), 1_800);
    // The time since the newest block counts when it is larger, also without a mean gap.
    assert_eq!(expiry_period_secs(window(600, WALL - 1_000).as_ref(), WALL), 3_000);
    let single = BlockWindow {
        tip: 100,
        newest: WALL - 200,
        mean_gap: None,
    };
    assert_eq!(expiry_period_secs(Some(&single), WALL), 600);
}

/// T38.5B.12 (R38.5B.10 items 4 and 7): an expired withdraw entry is removed and its input listed again; a fresh one
/// is kept.
#[test]
fn t38_5b_12_expired_withdraw_entry_is_removed_fresh_one_kept() {
    let mut record = RecentlySpentOutPoints::new(own_script());
    set_window(&record, window(600, WALL));
    let (a, b) = (listed(1, 900_000), listed(2, 900_000));
    promote(&mut record, 0, 0, 10, a.clone(), 800_000);
    promote(&mut record, HOUR_MS / 4, HOUR_MS / 4, 11, b.clone(), 800_000);

    // The period is 30 minutes. Just short of it the first entry is kept.
    assert!(!record.expire_withdraw_entries_at(30 * MINUTE_MS - 1, WALL));
    assert_eq!(listing(&record, &[a.clone()]), set_of(&[outpoint(10, 1)]));

    // At 30 minutes it is removed: its input is listed again and its change is no longer offered.
    assert!(record.expire_withdraw_entries_at(30 * MINUTE_MS, WALL));
    assert_eq!(listing(&record, &[a.clone()]), set_of(&[a.outpoint]));
    // The second entry, 15 minutes old, is kept.
    assert_eq!(listing(&record, &[b.clone()]), set_of(&[outpoint(11, 1)]));
    assert!(record.holds_withdraw_entry());
}

/// T38.5B.13 (R38.5B.10 item 1): a swap entry never expires.
#[test]
fn t38_5b_13_swap_entry_never_expires() {
    let mut record = RecentlySpentOutPoints::new(own_script());
    let a = listed(1, 900_000);
    record.add_spent(vec![a.clone()], txid(20), outputs(800_000));
    // A withdraw entry too, so that the check does not skip the record.
    promote(&mut record, 0, 0, 10, listed(2, 900_000), 800_000);

    for window in [None, window(60, WALL)] {
        set_window(&record, window);
        record.expire_withdraw_entries_at(48 * HOUR_MS, WALL);
        assert_eq!(listing(&record, &[a.clone()]), set_of(&[outpoint(20, 1)]));
    }
    assert!(!record.holds_withdraw_entry(), "the withdraw entry is gone");
}

/// T38.5B.14 (R38.5B.10 item 3): a stalled chain stretches the period; with a recent newest block the mean gap applies
/// again.
#[test]
fn t38_5b_14_stalled_chain_stretches_the_period() {
    let mut record = RecentlySpentOutPoints::new(own_script());
    // A window read at the promotion: the newest block just arrived, the mean gap is 2 minutes (period 6 minutes).
    set_window(&record, window(120, WALL));
    let a = listed(1, 900_000);
    promote(&mut record, 0, 0, 10, a.clone(), 800_000);

    // No block arrives: the time since the newest grows with the entry's age, and the period three times as fast.
    for minutes in [6u64, 10, 60, 600, 1_439] {
        let elapsed_ms = minutes * MINUTE_MS;
        assert!(
            !record.expire_withdraw_entries_at(elapsed_ms, WALL + elapsed_ms / SECOND_MS),
            "kept while no new block is known"
        );
    }
    assert_eq!(listing(&record, &[a.clone()]), set_of(&[outpoint(10, 1)]));

    // A block arrives an hour after the promotion: the mean gap applies again and the hour-old entry expires.
    let hour_later = WALL + 3_600;
    set_window(&record, window(120, hour_later));
    assert!(record.expire_withdraw_entries_at(HOUR_MS, hour_later));
    assert_eq!(listing(&record, &[a.clone()]), set_of(&[a.outpoint]));
}

/// T38.5B.14, the ceiling: with no block for a day the entry goes at 24 hours.
#[test]
fn t38_5b_14_stall_ends_at_the_ceiling() {
    let mut record = RecentlySpentOutPoints::new(own_script());
    set_window(&record, window(120, WALL));
    promote(&mut record, 0, 0, 10, listed(1, 900_000), 800_000);
    assert!(!record.expire_withdraw_entries_at(24 * HOUR_MS - 1, WALL + 86_399));
    assert!(record.expire_withdraw_entries_at(24 * HOUR_MS, WALL + 86_400));
}

/// T38.5B.15 (R38.5B.10 item 8): removal leaf first.
#[test]
fn t38_5b_15_leaf_first() {
    let a = listed(1, 900_000);

    // A chain of two withdraw entries: the parent goes only once the child is gone.
    let mut record = RecentlySpentOutPoints::new(own_script());
    set_window(&record, window(600, WALL));
    promote(&mut record, 0, 0, 10, a.clone(), 800_000);
    promote(
        &mut record,
        15 * MINUTE_MS,
        15 * MINUTE_MS,
        11,
        supplied(10, 1, 800_000),
        700_000,
    );
    assert!(
        !record.expire_withdraw_entries_at(30 * MINUTE_MS, WALL),
        "the parent is expired, but its child is kept and spends its change"
    );
    assert_eq!(listing(&record, &[a.clone()]), set_of(&[outpoint(11, 1)]));
    assert!(record.expire_withdraw_entries_at(45 * MINUTE_MS, WALL));
    assert_eq!(listing(&record, &[a.clone()]), set_of(&[a.outpoint]));
    assert!(record.spends.is_empty(), "the child, then the parent, in one check");

    // A withdraw entry that spends the change of a swap entry expires; the swap entry stays.
    let mut record = RecentlySpentOutPoints::new(own_script());
    set_window(&record, window(600, WALL));
    record.add_spent(vec![a.clone()], txid(20), outputs(800_000));
    promote(&mut record, 0, 0, 10, supplied(20, 1, 800_000), 700_000);
    assert!(record.expire_withdraw_entries_at(30 * MINUTE_MS, WALL));
    assert_eq!(listing(&record, &[a.clone()]), set_of(&[outpoint(20, 1)]));

    // A withdraw entry whose change a swap entry spends stays as long as that swap entry.
    let mut record = RecentlySpentOutPoints::new(own_script());
    set_window(&record, window(600, WALL));
    promote(&mut record, 0, 0, 10, a.clone(), 800_000);
    record.add_spent(vec![supplied(10, 1, 800_000)], txid(20), outputs(700_000));
    assert!(!record.expire_withdraw_entries_at(48 * HOUR_MS, WALL));
    assert_eq!(listing(&record, &[a.clone()]), set_of(&[outpoint(20, 1)]));
}

/// T38.5B.15, pending entries (R38.5B.10 item 8): an expired withdraw entry whose change a pending entry spends is kept
/// until that pending entry is promoted or dropped.
#[test]
fn t38_5b_15_pending_entry_holds_its_parent_back() {
    let a = listed(1, 900_000);
    let change = supplied(10, 1, 800_000);

    // Dropped: the pending entry's own ten minutes bound the hold.
    let mut record = RecentlySpentOutPoints::new(own_script());
    set_window(&record, window(600, WALL));
    promote(&mut record, 0, 0, 10, a.clone(), 800_000);
    record.note_pending_withdraw_at(25 * MINUTE_MS, &[11], vec![change.clone()], txid(11), outputs(700_000));
    assert!(!record.expire_withdraw_entries_at(30 * MINUTE_MS, WALL));
    // The pending entry hides nothing and offers nothing: the parent's change is what the listing offers.
    assert_eq!(listing(&record, &[a.clone()]), set_of(&[change.outpoint]));
    assert!(!record.expire_withdraw_entries_at(35 * MINUTE_MS - 1, WALL));
    assert!(
        record.expire_withdraw_entries_at(35 * MINUTE_MS, WALL),
        "the pending entry aged out, so the parent goes"
    );
    assert!(record.pending_withdraws.is_empty());
    assert_eq!(listing(&record, &[a.clone()]), set_of(&[a.outpoint]));

    // Promoted: the child is then a kept entry, which holds the parent as before.
    let mut record = RecentlySpentOutPoints::new(own_script());
    set_window(&record, window(600, WALL));
    promote(&mut record, 0, 0, 10, a.clone(), 800_000);
    record.note_pending_withdraw_at(25 * MINUTE_MS, &[11], vec![change], txid(11), outputs(700_000));
    assert!(!record.expire_withdraw_entries_at(30 * MINUTE_MS, WALL));
    assert!(record.promote_pending_withdraw_at(31 * MINUTE_MS, &[11]));
    assert!(!record.expire_withdraw_entries_at(40 * MINUTE_MS, WALL));
    assert_eq!(listing(&record, &[a.clone()]), set_of(&[outpoint(11, 1)]));
}

/// T38.5B.16 (R38.5B.10 item 9): after a removal the kept chain's replacement is unchanged, the maps are those the kept
/// entries alone make, and the count of own sends is unchanged.
#[test]
fn t38_5b_16_rebuild() {
    let (a, b) = (listed(1, 900_000), listed(2, 900_000));
    let mut record = RecentlySpentOutPoints::new(own_script());
    set_window(&record, window(600, WALL));
    // Chain Y: an old withdraw from B. Chain X: a swap from A and a young withdraw spending its change.
    promote(&mut record, 0, 0, 12, b.clone(), 800_000);
    record.add_spent(vec![a.clone()], txid(20), outputs(800_000));
    promote(
        &mut record,
        20 * MINUTE_MS,
        20 * MINUTE_MS,
        21,
        supplied(20, 1, 800_000),
        700_000,
    );
    let kept_before = listing(&record, &[a.clone()]);
    assert_eq!(kept_before, set_of(&[outpoint(21, 1)]));
    let sends_before = record.own_send_count();

    assert!(record.expire_withdraw_entries_at(30 * MINUTE_MS, WALL));
    assert_eq!(listing(&record, &[a.clone()]), kept_before);
    assert_eq!(listing(&record, &[b.clone()]), set_of(&[b.outpoint]));
    assert_eq!(record.own_send_count(), sends_before, "neither raised nor lowered");

    let mut alone = RecentlySpentOutPoints::new(own_script());
    alone.add_spent(vec![a.clone()], txid(20), outputs(800_000));
    promote(
        &mut alone,
        20 * MINUTE_MS,
        20 * MINUTE_MS,
        21,
        supplied(20, 1, 800_000),
        700_000,
    );
    assert_eq!(record.input_to_output_map, alone.input_to_output_map);
    assert_eq!(record.output_to_input_map, alone.output_to_input_map);
    assert_eq!(record.spenders, alone.spenders);
}

/// T38.5B.17 (R38.5B.10 items 2 and 3): a step of the wall clock does not age an entry, a backward step does not bring
/// the period below 3 × the mean gap, and the pending entries age on the monotonic clock.
#[test]
fn t38_5b_17_clocks() {
    let a = listed(1, 900_000);
    let mut record = RecentlySpentOutPoints::new(own_script());
    set_window(&record, window(600, WALL));
    promote(&mut record, 0, 0, 10, a.clone(), 800_000);

    // Ten days forward on the wall clock, one minute on the monotonic clock: kept.
    assert!(!record.expire_withdraw_entries_at(MINUTE_MS, WALL + 10 * 86_400));
    // Ten days backward: the period is 3 × the mean gap, not less.
    assert!(!record.expire_withdraw_entries_at(30 * MINUTE_MS - 1, WALL - 10 * 86_400));
    assert!(record.expire_withdraw_entries_at(30 * MINUTE_MS, WALL - 10 * 86_400));
    assert_eq!(listing(&record, &[a]), set_of(&[outpoint(1, 0)]));

    // A pending entry made through the public call is stamped on the monotonic clock.
    let before = monotonic_ms();
    record.note_pending_withdraw(&[7], vec![], txid(7), vec![]);
    let after = monotonic_ms();
    let stamped = record
        .pending_withdraws
        .values()
        .map(|pending| pending.created_ms)
        .max()
        .unwrap();
    assert!(
        before <= stamped && stamped <= after,
        "pending entries age on the monotonic clock"
    );
    // And so is a promotion.
    let input = listed(3, 900_000);
    record.note_pending_withdraw(&[8], vec![input], txid(8), outputs(800_000));
    let before = monotonic_ms();
    assert!(record.promote_pending_withdraw(&[8]));
    let after = monotonic_ms();
    match record.spends.last().map(|spend| spend.kind) {
        Some(crate::utxo::SpendKind::Withdraw { promoted_ms }) => {
            assert!(
                before <= promoted_ms && promoted_ms <= after,
                "promoted on the monotonic clock"
            )
        },
        _ => panic!("the promoted entry is a withdraw entry"),
    }
}

/// The refresh is admitted once at a time and not within 60 seconds of the last start (R38.5B.10 item 6).
#[test]
fn refresh_is_admitted_once_per_interval() {
    let expiry = WithdrawExpiry::default();
    assert!(expiry.begin_refresh_at(1_000), "the first check starts one at once");
    assert!(
        !expiry.begin_refresh_at(1_000 + 2 * REFRESH_INTERVAL_MS),
        "one is running"
    );
    expiry.state().running = false;
    assert!(!expiry.begin_refresh_at(1_000 + REFRESH_INTERVAL_MS - 1));
    assert!(expiry.begin_refresh_at(1_000 + REFRESH_INTERVAL_MS));
}

/// A `getblock` answer of `height` with the block time `time` and, if given, the node's `mediantime`.
fn verbose_block(height: u64, time: u32, mediantime: Option<u32>) -> VerboseBlock {
    let mut answer = json!({
        "hash": format!("{:064x}", height),
        "confirmations": 1,
        "size": 285,
        "height": height,
        "version": 4,
        "merkleroot": format!("{:064x}", height + 0x1000),
        "tx": [],
        "time": time,
        "nonce": 0,
        "bits": "1d00ffff",
        "difficulty": 1.0,
        "chainwork": format!("{:064x}", height),
        "previousblockhash": format!("{:064x}", height - 1),
    });
    if let Some(median) = mediantime {
        answer["mediantime"] = json!(median);
    }
    serde_json::from_value(answer).unwrap()
}

/// The eleven blocks of a native window that ends at `tip`, keyed by hash, the hash of each height, and the block times
/// in the order of the heights.
fn native_window_blocks(tip: u64) -> (HashMap<H256Json, VerboseBlock>, HashMap<u64, H256Json>, Vec<u32>) {
    const BASE: u32 = 1_760_000_000;
    let offsets: [u32; 11] = [0, 120, 60, 240, 180, 300, 420, 360, 480, 600, 540];
    let blocks: HashMap<_, VerboseBlock> = (0..11u64)
        .map(|i| {
            let height = tip - 10 + i;
            let block = verbose_block(height, BASE + offsets[i as usize], Some(BASE + 1));
            (block.hash.clone(), block)
        })
        .collect();
    let hashes = blocks
        .values()
        .map(|block| (block.height.unwrap() as u64, block.hash.clone()))
        .collect();
    let times = offsets.iter().map(|offset| BASE + offset).collect();
    (blocks, hashes, times)
}

/// Answers `getblockhash` from `hashes` and notes each height asked in the returned list.
fn mock_block_hashes(hashes: HashMap<u64, H256Json>) -> Arc<Mutex<Vec<u64>>> {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let asked_in_mock = asked.clone();
    NativeClientImpl::get_block_hash.mock_safe(move |_, height| {
        asked_in_mock.lock().unwrap().push(height);
        let hash = hashes.get(&height).cloned().expect("a height of the window");
        MockResult::Return(Box::new(futures01::future::ok(hash)))
    });
    asked
}

/// T38.5B.19 (R38.5B.10 item 5): on a native node the window is the block times of the eleven heights up to the tip,
/// read block by block even when the node gives a `mediantime`. Only the block headers are asked, never a full block
/// with its transaction list.
#[test]
fn t38_5b_19_native_window_is_read_from_the_block_times() {
    const TIP: u64 = 500_010;
    let (blocks, hashes, expected) = native_window_blocks(TIP);
    let asked = mock_block_hashes(hashes);
    let headers_asked = Arc::new(Mutex::new(Vec::new()));
    let headers_in_mock = headers_asked.clone();
    NativeClientImpl::get_block_header_time.mock_safe(move |_, hash| {
        headers_in_mock.lock().unwrap().push(hash.clone());
        let time = blocks.get(&hash).expect("a block of the window").time;
        MockResult::Return(Box::new(futures01::future::ok(VerboseBlockHeaderTime { time })))
    });
    let full_blocks_asked = Arc::new(AtomicUsize::new(0));
    let full_blocks_in_mock = full_blocks_asked.clone();
    NativeClientImpl::get_block.mock_safe(move |_, _| {
        full_blocks_in_mock.fetch_add(1, Ordering::SeqCst);
        MockResult::Return(Box::new(futures01::future::err(MmError::new(UtxoRpcError::Internal(
            "no full block on the window read".to_owned(),
        )))))
    });

    let client = crate::utxo::rpc_clients::UtxoRpcClientEnum::Native(native_client_for_test());
    let times = client
        .window_block_times(TIP, WINDOW_BLOCKS, HeaderReadPolicy::standard())
        .wait()
        .unwrap();
    let asked_heights = asked.lock().unwrap().clone();
    assert_eq!(
        asked_heights,
        (TIP - 10..=TIP).collect::<Vec<_>>(),
        "the eleven heights up to the tip"
    );
    assert_eq!(headers_asked.lock().unwrap().len(), 11, "one header per height");
    assert_eq!(full_blocks_asked.load(Ordering::SeqCst), 0, "no full block is asked");
    assert_eq!(times, expected);
    let window = BlockWindow::from_times(TIP, &times).unwrap();
    assert_eq!(window.newest, u64::from(expected[9]));
    assert_eq!(window.mean_gap, Some(60));
}

/// T38.5B.19, a node that fails the header read (R38.5B.10 item 5): the window is read from the full blocks, as the
/// median time past reads them, and the times are the same.
#[test]
fn t38_5b_19_native_window_falls_back_to_the_full_blocks() {
    const TIP: u64 = 500_010;
    let (mut blocks, hashes, expected) = native_window_blocks(TIP);
    let asked = mock_block_hashes(hashes);
    NativeClientImpl::get_block_header_time.mock_safe(|_, _| {
        MockResult::Return(Box::new(futures01::future::err(MmError::new(UtxoRpcError::Internal(
            "Method not found".to_owned(),
        )))))
    });
    NativeClientImpl::get_block.mock_safe(move |_, hash| {
        let block = blocks.remove(&hash).expect("a block of the window, asked once");
        MockResult::Return(Box::new(futures01::future::ok(block)))
    });

    let client = crate::utxo::rpc_clients::UtxoRpcClientEnum::Native(native_client_for_test());
    let times = client
        .window_block_times(TIP, WINDOW_BLOCKS, HeaderReadPolicy::standard())
        .wait()
        .unwrap();
    assert_eq!(times, expected);
    let mut heights = vec![TIP - 10];
    heights.extend(TIP - 10..=TIP);
    assert_eq!(
        *asked.lock().unwrap(),
        heights,
        "the first header read fails, then the eleven blocks"
    );
}

/// The record's spends hold everything its maps are made of (CRD ch.38 R38.5B.10 item 9): replaying the kept spends
/// gives the maps the recording made, for swap and withdraw entries, a chain, an input given twice and an input that a
/// later send spends again. The listing and the spender of each input answer as before the replay.
#[test]
fn replaying_the_spends_gives_the_maps_the_recording_made() {
    let (a, b, c) = (listed(1, 900_000), listed(2, 900_000), listed(3, 500_000));
    let mut record = RecentlySpentOutPoints::new(own_script());
    record.add_spent(vec![a.clone(), a.clone()], txid(20), outputs(800_000));
    promote(&mut record, 0, 0, 21, supplied(20, 1, 800_000), 700_000);
    record.add_spent(vec![b.clone(), c.clone()], txid(22), outputs(1_300_000));
    // A later send of the same input, as a raised fee replaces a send.
    record.add_spent(vec![b.clone(), c.clone()], txid(23), outputs(1_200_000));
    promote(&mut record, 0, 0, 24, supplied(23, 1, 1_200_000), 1_100_000);

    let all = [a.clone(), b.clone(), c.clone()];
    let listing_before = listing(&record, &all);
    assert_eq!(listing_before, set_of(&[outpoint(21, 1), outpoint(24, 1)]));
    let (i2o, o2i, spenders) = (
        record.input_to_output_map.clone(),
        record.output_to_input_map.clone(),
        record.spenders.clone(),
    );
    assert_eq!(record.spends[0].inputs.len(), 1, "an input given twice is kept once");

    record.rebuild_maps();
    assert_eq!(record.input_to_output_map, i2o);
    assert_eq!(record.output_to_input_map, o2i);
    assert_eq!(record.spenders, spenders);
    assert_eq!(listing(&record, &all), listing_before);
    assert_eq!(record.spender_of(&b.outpoint), Some(txid(23)));
    assert_eq!(record.spender_of(&outpoint(20, 1)), Some(txid(21)));
}

/// A refresh whose request never answers ends at the cutoff like a failed read: the held window is kept, `running` is
/// cleared, and a later check starts a refresh again (R38.5B.10 item 6).
#[test]
fn a_refresh_whose_request_never_answers_ends_at_the_cutoff() {
    NativeClientImpl::get_block_count.mock_safe(|_| MockResult::Return(Box::new(futures01::future::empty())));
    let expiry = WithdrawExpiry::default();
    let held = window(600, WALL);
    expiry.state().window = held.clone();
    assert!(expiry.begin_refresh_at(1_000));

    let client = crate::utxo::rpc_clients::UtxoRpcClientEnum::Native(native_client_for_test());
    let cutoff = std::time::Duration::from_millis(200);
    let started = std::time::Instant::now();
    common::block_on(refresh_window_within(
        std::sync::Arc::downgrade(&expiry.state),
        client,
        HeaderReadPolicy::standard(),
        cutoff,
    ));
    assert!(started.elapsed() >= cutoff, "it waited for the cutoff");

    let state = expiry.state();
    assert!(!state.running, "the cut-off refresh is no longer running");
    assert_eq!(state.window, held, "the held window is kept");
    assert_eq!(state.attempted_tip, None, "no tip was answered");
    drop(state);
    assert!(
        !expiry.begin_refresh_at(1_000 + REFRESH_INTERVAL_MS - 1),
        "still no start within 60 seconds of the last"
    );
    assert!(
        expiry.begin_refresh_at(1_000 + REFRESH_INTERVAL_MS),
        "a later check starts one again"
    );
}

/// The cutoff of one refresh is 60 seconds, the tip request and the window read together (R38.5B.10 item 6).
#[test]
fn the_refresh_cutoff_is_sixty_seconds() {
    assert_eq!(REFRESH_CUTOFF, std::time::Duration::from_secs(60));
}

/// A shared record reads its window with the platform's policy, given when it was made; a record one coin owns reads
/// with that coin's own (R38.5B.10 item 5).
#[test]
fn a_shared_record_reads_with_the_platform_policy() {
    let platform = HeaderReadPolicy::with_layout(chain::header_layouts::QTUM);
    let token_conf = crate::utxo::utxo_builder::UtxoConfBuilder::new(
        &json!({"coin": "TKN", "protocol": {"type": "QRC20", "header_layout": "riecoin"}}),
        &serde_json::from_value(json!({"mode": {"rpc": "Native"}})).unwrap(),
        "TKN",
    )
    .build()
    .unwrap();
    assert_eq!(
        HeaderReadPolicy::for_conf(&token_conf).layout(),
        chain::header_layouts::RIECOIN
    );

    let shared = WithdrawExpiry::shared(platform);
    assert_eq!(
        shared.read_policy(&token_conf).layout(),
        chain::header_layouts::QTUM,
        "the platform's, whichever coin's listing asks"
    );
    assert_eq!(
        WithdrawExpiry::default().read_policy(&token_conf).layout(),
        chain::header_layouts::RIECOIN,
        "an owned record reads with its owner's"
    );
}
