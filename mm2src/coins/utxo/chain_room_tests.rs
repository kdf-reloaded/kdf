//! Tests of the room of the wallet's chain of unconfirmed transactions: the limit, the rule, the ledger of places,
//! the measurement of `A` against a native daemon and an Electrum server (both mocked), the swap check and the
//! withdraw check.

use super::*;
use crate::utxo::rpc_clients::{ElectrumClientImpl, ElectrumMempoolEntry, NativeClientImpl, NativeMempoolEntry,
                               UtxoRpcClientOps};
use crate::utxo::utxo_standard::UtxoStandardCoin;
use crate::utxo::utxo_tests::{native_client_for_test, utxo_coin_fields_for_test, utxo_coin_from_fields};
use crate::{MarketCoinOps, MmCoin, WithdrawError, WithdrawRequest};
use chain::{TransactionInput, TransactionOutput};
use common::block_on;
use common::jsonrpc_client::{JsonRpcError, JsonRpcErrorType, JsonRpcRemoteAddr, JsonRpcRequest, JsonRpcRequestEnum};
use futures01::Future;
use mocktopus::mocking::*;
use rpc::v1::types::Bytes as BytesJson;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const SWAP_A: SwapKey = [1; 16];
const SWAP_B: SwapKey = [2; 16];

pub(super) fn txid(seed: u8) -> H256 { H256::from([seed; 32]) }

pub(super) fn unspent(seed: u8, index: u32, value: u64, confirmation: UnspentConfirmation) -> UnspentInfo {
    UnspentInfo {
        outpoint: OutPoint {
            hash: txid(seed),
            index,
        },
        value,
        height: None,
        confirmation,
    }
}

fn own_script() -> keys::bytes::Bytes { vec![0x51].into() }

fn own_output(value: u64) -> TransactionOutput {
    TransactionOutput {
        value,
        script_pubkey: own_script(),
    }
}

fn record() -> RecentlySpentOutPoints { RecentlySpentOutPoints::new(own_script()) }

fn rpc_error(error: JsonRpcErrorType) -> JsonRpcError {
    JsonRpcError {
        client_info: "test".into(),
        request: JsonRpcRequestEnum::Single(JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id: "1".into(),
            method: "getmempoolentry".into(),
            params: vec![],
        }),
        error,
    }
}

pub(super) fn not_in_mempool() -> JsonRpcError {
    rpc_error(JsonRpcErrorType::Response(
        JsonRpcRemoteAddr("node".into()),
        json!({"code": -5, "message": "Transaction not in mempool"}),
    ))
}

// ---------------------------------------------------------------------------------------------------------------
// The limit and the rule.

#[test]
fn the_limit_is_25_when_the_key_is_absent_and_any_32_bit_count_otherwise() {
    assert_eq!(unconfirmed_chain_limit_from_conf(&json!({})), Ok(25));
    assert_eq!(
        unconfirmed_chain_limit_from_conf(&json!({ "unconfirmed_chain_limit": null })),
        Ok(25)
    );
    assert_eq!(
        unconfirmed_chain_limit_from_conf(&json!({ "unconfirmed_chain_limit": 0 })),
        Ok(0)
    );
    assert_eq!(
        unconfirmed_chain_limit_from_conf(&json!({ "unconfirmed_chain_limit": 101 })),
        Ok(101)
    );
    assert_eq!(
        unconfirmed_chain_limit_from_conf(&json!({ "unconfirmed_chain_limit": u32::MAX })),
        Ok(u32::MAX)
    );
    for bad in [
        json!(-1),
        json!("25"),
        json!(2.5),
        json!(u64::from(u32::MAX) + 1),
        json!(false),
    ] {
        assert_eq!(
            unconfirmed_chain_limit_from_conf(&json!({ "unconfirmed_chain_limit": bad.clone() })),
            Err(bad.to_string())
        );
    }
}

#[test]
fn the_rule_allows_up_to_the_limit_less_the_margin() {
    assert_eq!(CHAIN_ROOM_MARGIN, 2);
    // 25 - 2 = 23.
    assert_eq!(chain_room_verdict("RIN", 25, 20, 1, 2), Ok(()));
    assert_eq!(chain_room_verdict("RIN", 25, 0, 21, 2), Ok(()));
    assert_eq!(chain_room_verdict("RIN", 25, 22, 0, 1), Ok(()));
    let refusal = chain_room_verdict("RIN", 25, 21, 1, 2).unwrap_err();
    assert_eq!(refusal, ChainRoomRefusal {
        ticker: "RIN".into(),
        count: 24,
        limit: 23,
        cause: Default::default(),
    });
    assert_eq!(
        refusal.to_string(),
        "RIN: too many of this wallet's transactions are waiting for a block (24 of 23); wait for the next block and \
         try again"
    );
    // A limit at or below the margin leaves no room.
    assert!(chain_room_verdict("RIN", 2, 0, 0, 1).is_err());
    assert!(chain_room_verdict("RIN", 1, 0, 0, 1).is_err());
    // The sum does not overflow.
    assert!(chain_room_verdict("RIN", u32::MAX, u64::MAX, u64::MAX, u32::MAX).is_err());
}

// ---------------------------------------------------------------------------------------------------------------
// The ledger of places.

#[test]
fn the_ledger_reserves_releases_one_place_and_all_places() {
    let ledger = ChainPlaces::default();
    ledger.reserve(SWAP_A, "RIN", 2);
    ledger.reserve(SWAP_B, "RIN", 1);
    ledger.reserve(SWAP_B, "TOKEN", 1);
    ledger.reserve(SWAP_A, "OTHER", 0);
    assert_eq!(ledger.reserved(), 4);
    assert!(ledger.holds(&SWAP_A, "RIN"));
    assert!(!ledger.holds(&SWAP_A, "OTHER"), "no place is no entry");
    // A swap that holds places keeps them when it reserves again.
    ledger.reserve(SWAP_A, "RIN", 5);
    assert_eq!(ledger.reserved(), 4);
    ledger.release_one(&SWAP_A, "RIN");
    assert_eq!(ledger.reserved(), 3);
    ledger.release_one(&SWAP_A, "RIN");
    assert!(!ledger.holds(&SWAP_A, "RIN"), "the last place released ends the entry");
    ledger.release_one(&SWAP_A, "RIN");
    assert_eq!(ledger.reserved(), 2);
    ledger.release_all(&SWAP_B, "RIN");
    assert_eq!(ledger.reserved(), 1, "the token entry of the swap stays");
    ledger.release_all(&SWAP_B, "TOKEN");
    assert_eq!(ledger.reserved(), 0);
}

#[test]
fn a_refused_check_reserves_nothing() {
    let ledger = ChainPlaces::default();
    ledger.reserve(SWAP_B, "RIN", 22);
    let refused = ledger.judge_and_reserve(
        &LedgerScope::coin("RIN"),
        |reserved| chain_room_verdict("RIN", 25, 0, reserved, 2),
        Some((SWAP_A, "RIN", 2)),
    );
    assert!(refused.is_err());
    assert!(!ledger.holds(&SWAP_A, "RIN"));
    assert_eq!(ledger.reserved(), 22);
    ledger
        .judge_and_reserve(
            &LedgerScope::coin("RIN"),
            |reserved| chain_room_verdict("RIN", 25, 0, reserved, 1),
            Some((SWAP_A, "RIN", 1)),
        )
        .unwrap();
    assert_eq!(ledger.reserved(), 23);
}

/// Checks that run at once never reserve past the limit together: the comparison and the reservation are one step.
#[test]
fn concurrent_checks_never_reserve_past_the_limit() {
    let ledger = Arc::new(ChainPlaces::default());
    let threads: Vec<_> = (0..64u8)
        .map(|i| {
            let ledger = ledger.clone();
            std::thread::spawn(move || {
                let mut key = [0u8; 16];
                key[0] = i;
                ledger
                    .judge_and_reserve(
                        &LedgerScope::coin("RIN"),
                        |reserved| chain_room_verdict("RIN", 25, 1, reserved, 2),
                        Some((key, "RIN", 2)),
                    )
                    .is_ok()
            })
        })
        .collect();
    let allowed = threads.into_iter().map(|t| t.join().unwrap()).filter(|ok| *ok).count();
    // A = 1, so 22 places fit: 11 swaps of two.
    assert_eq!(allowed, 11);
    assert_eq!(ledger.reserved(), 22);
}

// ---------------------------------------------------------------------------------------------------------------
// The own record and the outputs a send spends.

#[test]
fn the_own_record_counts_only_the_sends_the_backend_does_not_list_yet() {
    let mut record = record();
    let root = unspent(10, 0, 100_000, UnspentConfirmation::Unconfirmed);
    record.note_listed([&root]);
    record.add_spent(vec![root.clone()], txid(11), vec![own_output(90_000)]);
    let first = unspent(11, 0, 90_000, UnspentConfirmation::Unconfirmed);
    record.add_spent(vec![first.clone()], txid(12), vec![own_output(80_000)]);
    let second = unspent(12, 0, 80_000, UnspentConfirmation::Unconfirmed);

    let chain = record.own_chain(&second).unwrap();
    assert_eq!(chain.txs, HashSet::from([txid(11), txid(12)]));
    assert_eq!(chain.roots, vec![(root.outpoint, UnspentConfirmation::Unconfirmed)]);
    assert_eq!(record.known_ancestor_count(&second), Some(2));
    assert_eq!(
        record.own_chain(&root),
        None,
        "the record did not supply the listed output"
    );
    assert_eq!(record.known_ancestor_count(&root), None);

    // The backend now lists the first send's output: only the second send is not listed yet.
    record.note_listed([&first]);
    let chain = record.own_chain(&second).unwrap();
    assert_eq!(chain.txs, HashSet::from([txid(12)]));
    assert_eq!(chain.roots, vec![(first.outpoint, UnspentConfirmation::Unconfirmed)]);
}

#[test]
fn sends_that_spend_one_another_lie_on_one_own_chain() {
    let mut record = record();
    let root = unspent(20, 0, 100_000, UnspentConfirmation::Confirmed);
    record.add_spent(vec![root], txid(21), vec![own_output(40_000), own_output(50_000)]);
    record.add_spent(
        vec![unspent(21, 0, 40_000, UnspentConfirmation::Unconfirmed)],
        txid(22),
        vec![own_output(30_000)],
    );
    let other_root = unspent(23, 0, 100_000, UnspentConfirmation::Confirmed);
    record.add_spent(vec![other_root], txid(24), vec![own_output(90_000)]);
    assert!(record.on_one_own_chain(&[txid(21), txid(22)]));
    assert!(record.on_one_own_chain(&[txid(22)]));
    assert!(!record.on_one_own_chain(&[txid(22), txid(24)]));
}

#[test]
fn a_send_measures_only_the_unconfirmed_outputs_it_takes() {
    use UnspentConfirmation::*;
    let listing = vec![
        unspent(1, 0, 50, Confirmed),
        unspent(2, 0, 50, NotKnown),
        unspent(3, 0, 50, Unconfirmed),
        unspent(4, 0, 50, Unconfirmed),
    ];
    assert!(unconfirmed_outputs_spent(&listing, 50).is_empty());
    let spent: Vec<u8> = unconfirmed_outputs_spent(&listing, 101)
        .iter()
        .map(|u| u.outpoint.hash.as_slice()[0])
        .collect();
    assert_eq!(spent, vec![2, 3]);
    assert_eq!(unconfirmed_outputs_spent(&listing, u64::MAX).len(), 3);
}

// ---------------------------------------------------------------------------------------------------------------
// The Electrum ancestry rule.

#[test]
fn server_ancestry_follows_listed_parents_and_counts_unlisted_parents_of_an_own_send_as_confirmed() {
    let mempool: HashMap<H256, i64> = [
        (txid(1), 0),
        (txid(2), -1),
        (txid(3), -1),
        (txid(4), -1),
        (txid(5), -1),
        (txid(8), -1),
    ]
    .into_iter()
    .collect();
    let spends = |parents: &[u8]| -> Vec<OutPoint> {
        parents
            .iter()
            .map(|p| OutPoint {
                hash: txid(*p),
                index: 0,
            })
            .collect()
    };
    // 2 spends 1; 3 spends 2 and 9, which the list does not hold (a confirmed output beside an unconfirmed one);
    // 8 spends 3 and 1 (a diamond); 4 spends only 9 (a payment from someone else); 5 is not read.
    let raw: HashMap<H256, Vec<OutPoint>> = [
        (txid(2), spends(&[1])),
        (txid(3), spends(&[2, 9])),
        (txid(8), spends(&[3, 1])),
        (txid(4), spends(&[9])),
    ]
    .into_iter()
    .collect();
    let mut memo = HashMap::new();
    let set = |ids: &[u8]| Ancestry::Set(ids.iter().map(|i| txid(*i)).collect());
    assert_eq!(server_ancestry(&txid(1), &mempool, &raw, &mut memo, 0), set(&[1]));
    assert_eq!(server_ancestry(&txid(2), &mempool, &raw, &mut memo, 0), set(&[1, 2]));
    assert_eq!(
        server_ancestry(&txid(3), &mempool, &raw, &mut memo, 0),
        set(&[1, 2, 3]),
        "an own send: its unlisted parent 9 is confirmed and adds nothing"
    );
    assert_eq!(
        server_ancestry(&txid(8), &mempool, &raw, &mut memo, 0),
        set(&[1, 2, 3, 8])
    );
    assert_eq!(
        server_ancestry(&txid(4), &mempool, &raw, &mut memo, 0),
        Ancestry::Unknown,
        "no listed parent: a payment from someone else stays unknown"
    );
    assert_eq!(
        server_ancestry(&txid(5), &mempool, &raw, &mut memo, 0),
        Ancestry::Unknown,
        "not read"
    );
    assert_eq!(
        server_ancestry(&txid(6), &mempool, &raw, &mut memo, 0),
        Ancestry::Unknown,
        "not listed"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// The measurement against a native daemon.

pub(super) fn native_fields() -> UtxoCoinFields {
    utxo_coin_fields_for_test(UtxoRpcClientEnum::Native(native_client_for_test()), None, false)
}

pub(super) fn mock_native_block(height: u64) {
    NativeClientImpl::get_block_count.mock_safe(move |_| MockResult::Return(Box::new(futures01::future::ok(height))));
}

/// Serves `getmempoolentry` from `answers` (by the first byte of the txid) and counts the requests.
pub(super) fn mock_native_entries(answers: fn(u8) -> Result<Option<u64>, JsonRpcError>) -> Arc<AtomicUsize> {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    NativeClientImpl::get_mempool_entry.mock_safe(move |_, txid_json| {
        counter.fetch_add(1, Ordering::SeqCst);
        let txid: H256 = txid_json.reversed().into();
        let answer = answers(txid.as_slice()[0]).map(|ancestorcount| NativeMempoolEntry { ancestorcount });
        MockResult::Return(Box::new(futures01::future::result(answer)))
    });
    calls
}

fn address_of(fields: &UtxoCoinFields) -> Address {
    block_on(active_utxo_sender_address(fields, "test")).unwrap().address
}

#[test]
fn native_confirmed_outputs_ask_nothing() {
    let fields = native_fields();
    let calls = mock_native_entries(|_| panic!("nothing is asked"));
    let inputs = vec![unspent(1, 0, 10, UnspentConfirmation::Confirmed)];
    let measured = block_on(measure_ancestors(&fields, &mut record(), &address_of(&fields), &inputs));
    assert_eq!(measured, Measured {
        ancestors: 0,
        source: MeasureSource::AllConfirmed,
    });
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn native_counts_of_separate_chains_add_up_and_one_transaction_counts_once() {
    let fields = native_fields();
    mock_native_block(100);
    let calls = mock_native_entries(|seed| match seed {
        1 => Ok(Some(3)),
        2 => Ok(Some(4)),
        _ => Ok(Some(1)),
    });
    let address = address_of(&fields);
    let mut record = record();
    let two_chains = vec![
        unspent(1, 0, 10, UnspentConfirmation::Unconfirmed),
        unspent(2, 0, 10, UnspentConfirmation::NotKnown),
    ];
    let measured = block_on(measure_ancestors(&fields, &mut record, &address, &two_chains));
    assert_eq!(measured, Measured {
        ancestors: 7,
        source: MeasureSource::Backend,
    });
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Two outputs of one transaction: its count once, asked again only for nothing (kept answers).
    let one_tx = vec![
        unspent(1, 0, 10, UnspentConfirmation::Unconfirmed),
        unspent(1, 1, 10, UnspentConfirmation::Unconfirmed),
    ];
    let measured = block_on(measure_ancestors(&fields, &mut record, &address, &one_tx));
    assert_eq!(measured.ancestors, 3);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the answers are kept until a new block or an own send"
    );
}

#[test]
fn native_counts_on_one_own_chain_take_the_largest() {
    let fields = native_fields();
    mock_native_block(100);
    mock_native_entries(|seed| match seed {
        21 => Ok(Some(2)),
        22 => Ok(Some(3)),
        _ => Ok(Some(1)),
    });
    let mut record = record();
    record.add_spent(
        vec![unspent(20, 0, 100_000, UnspentConfirmation::Confirmed)],
        txid(21),
        vec![own_output(40_000), own_output(50_000)],
    );
    record.add_spent(
        vec![unspent(21, 0, 40_000, UnspentConfirmation::Unconfirmed)],
        txid(22),
        vec![own_output(30_000)],
    );
    let inputs = vec![
        unspent(21, 1, 50_000, UnspentConfirmation::Unconfirmed),
        unspent(22, 0, 30_000, UnspentConfirmation::Unconfirmed),
    ];
    let measured = block_on(measure_ancestors(&fields, &mut record, &address_of(&fields), &inputs));
    assert_eq!(measured.ancestors, 3);
}

#[test]
fn native_not_in_mempool_is_confirmed_and_another_error_falls_back_to_the_own_record() {
    let fields = native_fields();
    mock_native_block(100);
    mock_native_entries(|seed| match seed {
        1 => Err(not_in_mempool()),
        2 => Err(rpc_error(JsonRpcErrorType::Transport("daemon error code -5".into()))),
        _ => Err(rpc_error(JsonRpcErrorType::Transport("connection refused".into()))),
    });
    let address = address_of(&fields);
    let mut record = record();
    let measured = block_on(measure_ancestors(&fields, &mut record, &address, &[
        unspent(1, 0, 10, UnspentConfirmation::Unconfirmed),
        unspent(2, 0, 10, UnspentConfirmation::Unconfirmed),
    ]));
    assert_eq!(measured, Measured {
        ancestors: 0,
        source: MeasureSource::Backend,
    });

    // The daemon cannot tell about 3, an output of an own send whose input the daemon listed: the record counts it.
    let root = unspent(9, 0, 100_000, UnspentConfirmation::Unconfirmed);
    record.note_listed([&root]);
    record.add_spent(vec![root], txid(3), vec![own_output(90_000)]);
    let measured = block_on(measure_ancestors(&fields, &mut record, &address, &[unspent(
        3,
        0,
        90_000,
        UnspentConfirmation::Unconfirmed,
    )]));
    assert_eq!(measured, Measured {
        ancestors: 1,
        source: MeasureSource::OwnRecord,
    });
}

#[test]
fn native_answers_are_asked_again_after_a_new_block_or_an_own_send() {
    let fields = native_fields();
    mock_native_block(100);
    let calls = mock_native_entries(|_| Ok(Some(2)));
    let address = address_of(&fields);
    let mut record = record();
    let inputs = vec![unspent(1, 0, 10, UnspentConfirmation::Unconfirmed)];
    block_on(measure_ancestors(&fields, &mut record, &address, &inputs));
    block_on(measure_ancestors(&fields, &mut record, &address, &inputs));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    record.add_spent(vec![unspent(5, 0, 10, UnspentConfirmation::Confirmed)], txid(6), vec![]);
    block_on(measure_ancestors(&fields, &mut record, &address, &inputs));
    assert_eq!(calls.load(Ordering::SeqCst), 2, "an own send");
    mock_native_block(101);
    block_on(measure_ancestors(&fields, &mut record, &address, &inputs));
    assert_eq!(calls.load(Ordering::SeqCst), 3, "a new block");
}

// ---------------------------------------------------------------------------------------------------------------
// The measurement against an Electrum server.

pub(super) fn electrum_fields() -> UtxoCoinFields {
    let client = ElectrumClient(Arc::new(ElectrumClientImpl::new("TEST".into(), Default::default())));
    utxo_coin_fields_for_test(UtxoRpcClientEnum::Electrum(client), None, false)
}

pub(super) fn mock_electrum_block(height: u64) {
    ElectrumClient::get_block_count.mock_safe(move |_| MockResult::Return(Box::new(futures01::future::ok(height))));
}

/// Serves `blockchain.scripthash.get_mempool` with `entries` for the first script hash (the P2PKH one) and nothing
/// for any other, and counts the requests.
pub(super) fn mock_electrum_mempool(entries: Vec<(u8, i64)>) -> Arc<AtomicUsize> {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    ElectrumClient::scripthash_get_mempool_batch.mock_safe(move |_, hashes| {
        counter.fetch_add(1, Ordering::SeqCst);
        let mut lists = vec![Vec::new(); hashes.len()];
        lists[0] = entries
            .iter()
            .map(|(seed, height)| ElectrumMempoolEntry {
                tx_hash: txid(*seed).reversed().into(),
                height: *height,
            })
            .collect();
        MockResult::Return(Box::new(futures01::future::ok(lists)))
    });
    calls
}

/// A serialized transaction whose inputs spend output 0 of each of `parents`.
fn raw_tx(parents: &[u8]) -> BytesJson {
    let mut tx = crate::utxo::UtxoTx::default();
    tx.version = 1;
    for parent in parents {
        tx.inputs.push(TransactionInput {
            previous_output: OutPoint {
                hash: txid(*parent),
                index: 0,
            },
            ..Default::default()
        });
    }
    tx.outputs.push(own_output(1_000));
    serialization::serialize(&tx).take().into()
}

/// Serves `blockchain.transaction.get` from `txs` (by the first byte of the txid) and counts the requests.
fn mock_electrum_raw(txs: fn(u8) -> Vec<u8>) -> Arc<AtomicUsize> {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    ElectrumClient::blockchain_transaction_get_batch.mock_safe(move |_, ids| {
        counter.fetch_add(1, Ordering::SeqCst);
        let raw = ids
            .iter()
            .map(|id| {
                let txid: H256 = id.reversed().into();
                raw_tx(&txs(txid.as_slice()[0]))
            })
            .collect();
        MockResult::Return(Box::new(futures01::future::ok(raw)))
    });
    calls
}

#[test]
fn electrum_counts_the_distinct_union_of_the_ancestor_sets() {
    let fields = electrum_fields();
    mock_electrum_block(100);
    // 1 is confirmed-funded, 2 spends 1, 3 spends 2.
    let mempool_calls = mock_electrum_mempool(vec![(1, 0), (2, -1), (3, -1)]);
    let raw_calls = mock_electrum_raw(|seed| match seed {
        2 => vec![1],
        3 => vec![2],
        _ => vec![],
    });
    let address = address_of(&fields);
    let mut record = record();
    let inputs = vec![
        unspent(1, 1, 10, UnspentConfirmation::Unconfirmed),
        unspent(3, 0, 10, UnspentConfirmation::Unconfirmed),
    ];
    let measured = block_on(measure_ancestors(&fields, &mut record, &address, &inputs));
    assert_eq!(measured, Measured {
        ancestors: 3,
        source: MeasureSource::Backend,
    });
    assert_eq!(mempool_calls.load(Ordering::SeqCst), 1);
    // 3 is read first, then its parent 2; 1 has height 0 and is not read.
    assert_eq!(raw_calls.load(Ordering::SeqCst), 2);

    // The same block and no own send: nothing is asked again.
    let measured = block_on(measure_ancestors(&fields, &mut record, &address, &inputs));
    assert_eq!(measured.ancestors, 3);
    assert_eq!(mempool_calls.load(Ordering::SeqCst), 1);
    assert_eq!(raw_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn electrum_a_foreign_parent_or_a_failed_list_counts_only_the_own_record() {
    let fields = electrum_fields();
    mock_electrum_block(100);
    // 4 spends 9, which is not a transaction of the address.
    mock_electrum_mempool(vec![(4, -1)]);
    mock_electrum_raw(|seed| if seed == 4 { vec![9] } else { vec![] });
    let address = address_of(&fields);
    let measured = block_on(measure_ancestors(&fields, &mut record(), &address, &[unspent(
        4,
        0,
        10,
        UnspentConfirmation::Unconfirmed,
    )]));
    assert_eq!(measured, Measured {
        ancestors: 0,
        source: MeasureSource::OwnRecord,
    });

    ElectrumClient::scripthash_get_mempool_batch.mock_safe(|_, _| {
        MockResult::Return(Box::new(futures01::future::err(rpc_error(
            JsonRpcErrorType::Transport("down".into()),
        ))))
    });
    let measured = block_on(measure_ancestors(&fields, &mut record(), &address, &[unspent(
        5,
        0,
        10,
        UnspentConfirmation::Unconfirmed,
    )]));
    assert_eq!(measured.source, MeasureSource::OwnRecord);
}

#[test]
fn electrum_measures_an_own_send_that_also_spends_a_confirmed_output_with_an_empty_record() {
    let fields = electrum_fields();
    mock_electrum_block(100);
    // After a restart the record is empty. 3 spends the listed 2 and the confirmed 9; 2 spends 1.
    mock_electrum_mempool(vec![(1, 0), (2, -1), (3, -1)]);
    let raw_calls = mock_electrum_raw(|seed| match seed {
        2 => vec![1],
        3 => vec![2, 9],
        _ => panic!("only listed transactions of height -1 are read"),
    });
    let address = address_of(&fields);
    let measured = block_on(measure_ancestors(&fields, &mut record(), &address, &[unspent(
        3,
        0,
        10,
        UnspentConfirmation::Unconfirmed,
    )]));
    assert_eq!(measured, Measured {
        ancestors: 3,
        source: MeasureSource::Backend,
    });
    assert_eq!(raw_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn electrum_adds_the_own_sends_the_server_does_not_list_yet() {
    let fields = electrum_fields();
    mock_electrum_block(100);
    // The server lists 7 (all inputs confirmed); the own send 8 spends 7's output and is not listed yet.
    mock_electrum_mempool(vec![(7, 0)]);
    mock_electrum_raw(|_| panic!("a transaction of height 0 is not read"));
    let address = address_of(&fields);
    let mut record = record();
    let listed = unspent(7, 0, 100_000, UnspentConfirmation::Unconfirmed);
    record.note_listed([&listed]);
    record.add_spent(vec![listed], txid(8), vec![own_output(90_000)]);
    let measured = block_on(measure_ancestors(&fields, &mut record, &address, &[unspent(
        8,
        0,
        90_000,
        UnspentConfirmation::Unconfirmed,
    )]));
    assert_eq!(measured, Measured {
        ancestors: 2,
        source: MeasureSource::Backend,
    });
}

// ---------------------------------------------------------------------------------------------------------------
// The swap check and the withdraw check.

/// A coin whose listing answers `unspents`. The listing locks the record with the runtime's `block_on`, so the swap
/// checks below run on a plain executor.
fn coin_listing(unspents: Vec<UnspentInfo>) -> UtxoStandardCoin { coin_listing_from(native_fields(), unspents) }

fn coin_listing_from(fields: UtxoCoinFields, unspents: Vec<UnspentInfo>) -> UtxoStandardCoin {
    UtxoStandardCoin::get_unspent_ordered_list.mock_safe(move |coin, _| {
        let cache = block_on(coin.as_ref().recently_spent_outpoints.lock());
        MockResult::Return(Box::pin(futures::future::ok((unspents.clone(), cache))))
    });
    utxo_coin_from_fields(fields)
}

fn request(places: u32, amount: &str, reserve_for: Option<SwapKey>) -> ChainRoomRequest {
    ChainRoomRequest {
        places,
        amount: amount.parse().unwrap(),
        locked: 0.into(),
        reserve_for,
    }
}

#[test]
fn swap_check_reserves_in_the_step_of_the_check_and_refuses_past_the_limit() {
    // Confirmed outputs cover the amount: `A` is 0 and nothing is asked.
    let coin = coin_listing(vec![unspent(1, 0, 100_000_000, UnspentConfirmation::Confirmed)]);
    mock_native_entries(|_| panic!("nothing is asked"));
    let ticker = coin.ticker().to_owned();
    coin.as_ref().chain_places.reserve([9; 16], &ticker, 20);

    futures::executor::block_on(swap_chain_room(
        &coin,
        &LedgerScope::coin(&ticker),
        &request(2, "0.5", Some(SWAP_A)),
    ))
    .unwrap();
    assert_eq!(coin.as_ref().chain_places.reserved(), 22);
    // A check without a reservation reserves nothing.
    futures::executor::block_on(swap_chain_room(
        &coin,
        &LedgerScope::coin(&ticker),
        &request(1, "0.5", None),
    ))
    .unwrap();
    assert_eq!(coin.as_ref().chain_places.reserved(), 22);
    let refusal = futures::executor::block_on(swap_chain_room(
        &coin,
        &LedgerScope::coin(&ticker),
        &request(2, "0.5", Some(SWAP_B)),
    ))
    .unwrap_err();
    assert_eq!((refusal.count, refusal.limit), (24, 23));
    assert!(!coin.as_ref().chain_places.holds(&SWAP_B, &ticker));
    // A swap that holds its places is not judged again.
    futures::executor::block_on(swap_chain_room(
        &coin,
        &LedgerScope::coin(&ticker),
        &request(2, "0.5", Some(SWAP_A)),
    ))
    .unwrap();
    assert_eq!(coin.as_ref().chain_places.reserved(), 22);
}

#[test]
fn swap_check_counts_the_unconfirmed_outputs_the_amount_and_the_locked_amounts_take() {
    let coin = coin_listing(vec![
        unspent(1, 0, 100_000_000, UnspentConfirmation::Confirmed),
        unspent(2, 0, 100_000_000, UnspentConfirmation::Unconfirmed),
    ]);
    mock_native_block(100);
    mock_native_entries(|seed| if seed == 2 { Ok(Some(22)) } else { Ok(Some(1)) });
    let ticker = coin.ticker().to_owned();
    // The confirmed output covers 0.5: allowed whatever the chain of the other.
    futures::executor::block_on(swap_chain_room(
        &coin,
        &LedgerScope::coin(&ticker),
        &request(2, "0.5", None),
    ))
    .unwrap();
    // With the locked amounts of running swaps the unconfirmed output is taken too: 22 + 2 > 23.
    let mut locked = request(2, "0.5", None);
    locked.locked = "0.6".parse().unwrap();
    let refusal =
        futures::executor::block_on(swap_chain_room(&coin, &LedgerScope::coin(&ticker), &locked)).unwrap_err();
    assert_eq!((refusal.count, refusal.limit), (24, 23));
}

#[test]
fn a_limit_of_zero_checks_and_reserves_nothing() {
    let mut fields = native_fields();
    fields.conf.unconfirmed_chain_limit = 0;
    UtxoStandardCoin::get_unspent_ordered_list.mock_safe(|_, _| panic!("nothing is listed"));
    let coin = utxo_coin_from_fields(fields);
    let ticker = coin.ticker().to_owned();
    coin.as_ref().chain_places.reserve([9; 16], &ticker, 500);
    futures::executor::block_on(swap_chain_room(
        &coin,
        &LedgerScope::coin(&ticker),
        &request(2, "1", Some(SWAP_A)),
    ))
    .unwrap();
    assert!(!coin.as_ref().chain_places.holds(&SWAP_A, &ticker));
    reserve_chain_places(coin.as_ref(), &ticker, SWAP_B, 2);
    assert!(!coin.as_ref().chain_places.holds(&SWAP_B, &ticker));
}

fn withdraw_request(coin: &str) -> WithdrawRequest {
    WithdrawRequest {
        memo: None,
        expiration_seconds: None,
        fee_method: None,
        gasless: None,
        amount: 1u64.into(),
        from: None,
        to: "RQq6fWoy8aGGMLjvRfMY5mBNVm2RQxJyLa".to_string(),
        coin: coin.into(),
        max: false,
        fee: None,
    }
}

#[test]
fn a_withdraw_needs_one_place_beside_the_running_swaps() {
    let coin = coin_listing(vec![unspent(1, 0, 1_000_000_000, UnspentConfirmation::Confirmed)]);
    mock_native_entries(|_| panic!("nothing is asked"));
    let ticker = coin.ticker().to_owned();
    coin.as_ref().chain_places.reserve([9; 16], &ticker, 22);
    coin.withdraw(withdraw_request(&ticker)).wait().unwrap();
    assert_eq!(coin.as_ref().chain_places.reserved(), 22, "a withdraw reserves nothing");

    coin.as_ref().chain_places.reserve([8; 16], &ticker, 1);
    let error = coin
        .withdraw(withdraw_request(&ticker))
        .wait()
        .unwrap_err()
        .into_inner();
    let expected = format!(
        "{ticker}: too many of this wallet's transactions are waiting for a block (24 of 23); wait for the next \
         block and try again"
    );
    match error {
        WithdrawError::UnconfirmedChainFull(text) => assert_eq!(text, expected),
        other => panic!("expected UnconfirmedChainFull, got {other:?}"),
    }
}

#[test]
fn a_withdraw_counts_the_unconfirmed_ancestors_of_its_inputs() {
    let coin = coin_listing(vec![unspent(2, 0, 1_000_000_000, UnspentConfirmation::Unconfirmed)]);
    mock_native_block(100);
    mock_native_entries(|_| Ok(Some(23)));
    let ticker = coin.ticker().to_owned();
    let error = coin
        .withdraw(withdraw_request(&ticker))
        .wait()
        .unwrap_err()
        .into_inner();
    assert!(matches!(error, WithdrawError::UnconfirmedChainFull(_)), "{error:?}");
    // 22 ancestors and the withdraw fit.
    mock_native_entries(|_| Ok(Some(22)));
    block_on(coin.as_ref().recently_spent_outpoints.lock())
        .chain
        .answers
        .clear();
    coin.withdraw(withdraw_request(&ticker)).wait().unwrap();
}

#[test]
fn only_the_daemon_code_minus_5_means_not_in_the_mempool() {
    assert!(is_not_in_mempool_error(&not_in_mempool()));
    assert!(is_not_in_mempool_error(&rpc_error(JsonRpcErrorType::Transport(
        "status 500, daemon error code -5: No such mempool transaction".into()
    ))));
    for other in [
        "status 500, daemon error code -50: invalid parameter",
        "status 500, daemon error code -8",
        "connection refused",
    ] {
        assert!(
            !is_not_in_mempool_error(&rpc_error(JsonRpcErrorType::Transport(other.into()))),
            "{other}"
        );
    }
    let other_code = rpc_error(JsonRpcErrorType::Response(
        JsonRpcRemoteAddr("node".into()),
        json!({"code": -8, "message": "x"}),
    ));
    assert!(!is_not_in_mempool_error(&other_code));
}

// ---------------------------------------------------------------------------------------------------------------
// The places of the swaps found unfinished at start-up.

fn pending_entry(uuid: SwapKey, ticker: &str, chain: &str) -> PendingPlaces {
    PendingPlaces {
        uuid,
        ticker: ticker.to_owned(),
        chain: chain.to_owned(),
        places: 1,
    }
}

#[test]
fn a_ledger_takes_the_start_up_entries_of_the_coins_that_use_it() {
    let rin = LedgerScope::coin("RIN");
    assert!(rin.takes(&pending_entry(SWAP_A, "RIN", "RIN")));
    assert!(!rin.takes(&pending_entry(SWAP_A, "KMD", "KMD")));

    // BCH and its SLP tokens: one ledger, whichever coin checks.
    let bch = LedgerScope::platform("BCH", true);
    let usdf = LedgerScope::token("USDF", "BCH", true);
    for scope in [&bch, &usdf] {
        assert!(scope.takes(&pending_entry(SWAP_A, "BCH", "BCH")), "{scope:?}");
        assert!(scope.takes(&pending_entry(SWAP_A, "USDF", "BCH")), "{scope:?}");
        assert!(scope.takes(&pending_entry(SWAP_A, "SPICE", "BCH")), "{scope:?}");
        assert!(!scope.takes(&pending_entry(SWAP_A, "tBCH", "tBCH")), "{scope:?}");
    }

    // QTUM on the tokens' address takes their entries; QTUM on an HD address does not; a token takes the entries
    // of every token of its platform, and only counts QTUM's own.
    assert!(LedgerScope::platform("QTUM", true).takes(&pending_entry(SWAP_A, "QRC", "QTUM")));
    assert!(!LedgerScope::platform("QTUM", false).takes(&pending_entry(SWAP_A, "QRC", "QTUM")));
    let qrc = LedgerScope::token("QRC", "QTUM", false);
    assert!(qrc.takes(&pending_entry(SWAP_A, "QRC", "QTUM")));
    assert!(qrc.takes(&pending_entry(SWAP_A, "QC", "QTUM")));
    assert!(!qrc.takes(&pending_entry(SWAP_A, "QTUM", "QTUM")));
    assert!(qrc.only_counts(&pending_entry(SWAP_A, "QTUM", "QTUM")));
    assert!(!qrc.only_counts(&pending_entry(SWAP_A, "QC", "QTUM")));
    assert!(!qrc.only_counts(&pending_entry(SWAP_A, "tQTUM", "tQTUM")));
    for scope in [rin, bch, usdf, LedgerScope::platform("QTUM", false)] {
        for entry in [
            ("QTUM", "QTUM"),
            ("QRC", "QTUM"),
            ("BCH", "BCH"),
            ("USDF", "BCH"),
            ("RIN", "RIN"),
        ] {
            assert!(
                !scope.only_counts(&pending_entry(SWAP_A, entry.0, entry.1)),
                "{scope:?}"
            );
        }
    }
}

#[test]
fn start_up_entries_are_taken_once_and_forgotten_by_swap() {
    let pending = PendingChainPlaces::default();
    pending.note(SWAP_A, "RIN", "RIN", 2);
    pending.note(SWAP_A, "RIN", "RIN", 5);
    pending.note(SWAP_A, "KMD", "KMD", 1);
    pending.note(SWAP_B, "RIN", "RIN", 0);
    assert_eq!(
        pending.of("RIN"),
        vec![(SWAP_A, 2)],
        "one entry per swap and coin; no empty one"
    );
    let ledger = ChainPlaces::with_pending(Arc::new(pending));
    assert_eq!(ledger.reserved_with_pending(&LedgerScope::coin("RIN")), 2);
    let pending = ledger.pending.clone().unwrap();
    assert!(pending.of("RIN").is_empty());
    assert_eq!(pending.of("KMD"), vec![(SWAP_A, 1)]);
    pending.forget(&SWAP_A);
    assert!(pending.of("KMD").is_empty());
}

/// A coin whose ledger takes the start-up entries of `pending`.
fn coin_with_pending(pending: &Arc<PendingChainPlaces>, unspents: Vec<UnspentInfo>) -> UtxoStandardCoin {
    let mut fields = native_fields();
    fields.chain_places = Arc::new(ChainPlaces::with_pending(pending.clone()));
    coin_listing_from(fields, unspents)
}

/// A swap found unfinished at start-up keeps its places against a withdraw made before it resumes: the withdraw
/// enters them first, is refused at the boundary and allowed one below it.
#[test]
fn a_withdraw_before_an_unfinished_swap_resumes_counts_its_places() {
    let pending = Arc::new(PendingChainPlaces::default());
    let coin = coin_with_pending(&pending, vec![unspent(
        1,
        0,
        1_000_000_000,
        UnspentConfirmation::Confirmed,
    )]);
    mock_native_entries(|_| panic!("nothing is asked"));
    let ticker = coin.ticker().to_owned();

    pending.note(SWAP_A, &ticker, &ticker, 23);
    let error = coin
        .withdraw(withdraw_request(&ticker))
        .wait()
        .unwrap_err()
        .into_inner();
    let expected = format!(
        "{ticker}: too many of this wallet's transactions are waiting for a block (24 of 23); wait for the next \
         block and try again"
    );
    match error {
        WithdrawError::UnconfirmedChainFull(text) => assert_eq!(text, expected),
        other => panic!("expected UnconfirmedChainFull, got {other:?}"),
    }
    assert!(
        coin.as_ref().chain_places.holds(&SWAP_A, &ticker),
        "entered into the ledger"
    );
    assert!(pending.of(&ticker).is_empty());

    // The swap resumed and ended; another unfinished swap keeps one place fewer.
    coin.as_ref().chain_places.release_all(&SWAP_A, &ticker);
    pending.note(SWAP_B, &ticker, &ticker, 22);
    coin.withdraw(withdraw_request(&ticker)).wait().unwrap();
    assert_eq!(coin.as_ref().chain_places.reserved(), 22);
}

/// A swap check enters the start-up entries before it judges, and a resuming swap's entries forgotten before any
/// check are never entered.
#[test]
fn a_swap_check_counts_the_places_of_unfinished_swaps() {
    let pending = Arc::new(PendingChainPlaces::default());
    let coin = coin_with_pending(&pending, vec![unspent(
        1,
        0,
        100_000_000,
        UnspentConfirmation::Confirmed,
    )]);
    mock_native_entries(|_| panic!("nothing is asked"));
    let ticker = coin.ticker().to_owned();
    let scope = LedgerScope::coin(&ticker);
    pending.note(SWAP_A, &ticker, &ticker, 22);
    pending.note([3; 16], &ticker, &ticker, 1);
    pending.forget(&[3; 16]);
    let refusal =
        futures::executor::block_on(swap_chain_room(&coin, &scope, &request(2, "0.5", Some(SWAP_B)))).unwrap_err();
    assert_eq!((refusal.count, refusal.limit), (24, 23));
    assert_eq!(coin.as_ref().chain_places.reserved(), 22);
    futures::executor::block_on(swap_chain_room(&coin, &scope, &request(1, "0.5", Some(SWAP_B)))).unwrap();
    assert_eq!(coin.as_ref().chain_places.reserved(), 23);
}

/// A QRC20 token cannot tell whether QTUM uses its address. Its checks count QTUM's own start-up entries, so that
/// they are refused when those fill the chain, and leave them pending for QTUM's check, which takes them.
#[test]
fn a_token_check_counts_the_start_up_entries_of_its_platform_and_leaves_them() {
    let pending = Arc::new(PendingChainPlaces::default());
    let coin = coin_with_pending(&pending, vec![unspent(
        1,
        0,
        100_000_000,
        UnspentConfirmation::Confirmed,
    )]);
    mock_native_entries(|_| panic!("nothing is asked"));
    let ledger = &coin.as_ref().chain_places;
    let token = LedgerScope::token("QRC", "QTUM", false);
    pending.note(SWAP_A, "QTUM", "QTUM", 20);
    pending.note([3; 16], "QTUM", "QTUM", 1);
    pending.note([3; 16], "QC", "QTUM", 1);
    // The entries of another platform are none of the token's.
    pending.note([4; 16], "tQTUM", "tQTUM", 9);

    let check =
        |places| futures::executor::block_on(swap_chain_room(&coin, &token, &request(places, "0.5", Some(SWAP_B))));
    let refusal = check(2).unwrap_err();
    assert_eq!((refusal.ticker.as_str(), refusal.count, refusal.limit), ("QRC", 24, 23));
    assert_eq!(
        pending.of("QTUM"),
        vec![(SWAP_A, 20), ([3; 16], 1)],
        "QTUM's entries stay pending"
    );
    assert!(!ledger.holds(&SWAP_A, "QTUM") && !ledger.holds(&[3; 16], "QTUM"));
    assert!(ledger.holds(&[3; 16], "QC"), "a token's entry is taken as before");
    assert_eq!(ledger.reserved(), 1);
    check(1).unwrap();
    assert_eq!(ledger.reserved(), 2);

    // QTUM shares the ledger and checks: it takes its entries, and the token counts them once.
    assert_eq!(ledger.reserved_with_pending(&LedgerScope::platform("QTUM", true)), 23);
    assert!(pending.of("QTUM").is_empty());
    assert!(ledger.holds(&SWAP_A, "QTUM"));
    assert_eq!(ledger.reserved_with_pending(&token), 23);
    pending.note(SWAP_A, "QTUM", "QTUM", 20);
    assert_eq!(
        ledger.reserved_with_pending(&token),
        23,
        "an entry the ledger holds already is not counted again"
    );
}

/// The entries a token only counts stop counting when the swap resumes, and when a QTUM on another address takes them
/// into its own ledger, which in turn does not count the tokens' entries.
#[test]
fn a_token_stops_counting_the_platforms_entries_once_they_are_gone() {
    let pending = Arc::new(PendingChainPlaces::default());
    let tokens = ChainPlaces::with_pending(pending.clone());
    let token = LedgerScope::token("QRC", "QTUM", false);
    pending.note(SWAP_A, "QTUM", "QTUM", 2);
    pending.note(SWAP_B, "QTUM", "QTUM", 3);
    assert_eq!(tokens.reserved_with_pending(&token), 5);
    pending.forget(&SWAP_A);
    assert_eq!(tokens.reserved_with_pending(&token), 3, "the swap resumed");

    pending.note(SWAP_A, "QRC", "QTUM", 1);
    let qtum = ChainPlaces::with_pending(pending.clone());
    assert_eq!(qtum.reserved_with_pending(&LedgerScope::platform("QTUM", false)), 3);
    assert_eq!(pending.of("QRC"), vec![(SWAP_A, 1)]);
    assert_eq!(
        tokens.reserved_with_pending(&token),
        1,
        "only the token's own entry is left"
    );
}

/// The withdraw check of a token counts QTUM's own start-up entries the same way.
#[test]
fn a_token_withdraw_counts_the_start_up_entries_of_its_platform() {
    let pending = Arc::new(PendingChainPlaces::default());
    let coin = coin_with_pending(&pending, Vec::new());
    let token = LedgerScope::token("QRC", "QTUM", false);
    let fields = coin.as_ref();
    let withdraw = || {
        block_on(async {
            let sender = active_utxo_sender_address(fields, "test").await.unwrap();
            let mut record = fields.recently_spent_outpoints.lock().await;
            withdraw_chain_room(fields, &token, &mut record, &sender.address, &[]).await
        })
    };
    pending.note(SWAP_A, "QTUM", "QTUM", 23);
    let refusal = withdraw().unwrap_err();
    assert_eq!((refusal.ticker.as_str(), refusal.count, refusal.limit), ("QRC", 24, 23));
    assert_eq!(pending.of("QTUM"), vec![(SWAP_A, 23)]);
    assert_eq!(fields.chain_places.reserved(), 0);
    pending.forget(&SWAP_A);
    withdraw().unwrap();
}

#[test]
fn the_texts_of_both_causes_read_as_before_and_as_new() {
    assert_eq!(
        chain_room_verdict("RIN", 25, 21, 1, 2).unwrap_err().to_string(),
        "RIN: too many of this wallet's transactions are waiting for a block (24 of 23); wait for the next block and \
         try again"
    );
    let refusal = ChainRoomRefusal::change_unconfirmed("ARRR");
    assert_eq!(refusal.cause, ChainRoomCause::ChangeUnconfirmed);
    assert_eq!(
        refusal.to_string(),
        "ARRR: the change of an own transaction is not confirmed yet"
    );
}
