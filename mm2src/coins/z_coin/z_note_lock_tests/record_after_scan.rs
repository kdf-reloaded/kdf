//! The record of a sent transaction in the wallet database (CRD ch.39 R39.8.0ap) when the block scan has
//! already stored the transaction: its block is scanned between the reads and the write of the record, or a
//! saved fee is recorded again after its block was scanned (ch.51 R27a, ch.39 status note of 2026-12-13 after
//! R39.8.0ap). Such a transaction is stored without its outputs to the wallet, so its change keeps what the
//! scan stored and stays spendable, and no note of it is held in flight. In every other order the record is
//! as it was before.
//!
//! The harness is the one of the parent module: a real Light-mode `ZCoin` over a real `zcash_client_sqlite`
//! wallet database and the scripted lightwalletd transport, with the Ironwood upgrade active, so every
//! transaction is of version 6 and its Sapling proofs are verified. A hook between the reads and the write of
//! the record makes the commits of the real scan, or of a real rewind, at exactly that point. A scan commits
//! twice: first the new chain tip, then the blocks.
//!
//! The tests make real Sapling spend proofs and need the Sapling parameter files; where those are absent they
//! say so and return.

use super::internal_change::{ironwood_params, sapling_verifies};
use super::wallet_db_busy::unmined_records;
use super::*;
use crate::z_coin::z_coin_ops::{after_next_wallet_db_step, WalletDbStep};
use crate::z_coin::z_coin_wallet_db::tests::compact_block_paying;
use crate::z_coin::z_coin_wallet_db::{open_wallet_db_for_writing, wallet_db_error_is_busy};
use crate::z_coin::z_htlc::z_broadcast_saved_dex_fee;
use crate::z_coin::z_tx_read::read_tx;
use crate::WithdrawRequest;
use db_common::sqlite::rusqlite::{params, Connection};
use zcash_client_backend::data_api::WalletWrite;

/// An amount that the one note of the wallet covers.
const ONE_NOTE_AMOUNT: u64 = 100_000_000;
/// How many checkpoints the note commitment tree of the wallet library keeps.
const KEPT_CHECKPOINTS: u32 = 100;
/// The height of the block that mines the transaction of a test.
const SEND_HEIGHT: u32 = 12;

/// The wallet of the tests: one note of 1.25 ARRR, mined at height 11, which is the scanned tip.
fn wallet() -> Option<LightCoinFixture> { LightCoinFixture::with_notes_under(1, 2, ironwood_params(), FEE_SAT) }

/// The block at `height` with one output that is not the wallet's, so the block changes the root of the note
/// commitment tree and gets a checkpoint.
fn foreign_block(fixture: &LightCoinFixture, height: u32) -> zcash_compact::CompactBlock {
    let ovk = sapling::keys::OutgoingViewingKey([7; 32]);
    let paid = [(fixture.to_addr, 1_000, 0, 1)];
    let mut block = compact_block_paying(u64::from(height), height as u8, (height - 1) as u8, ovk, &paid);
    block.vtx[0].txid = [[height as u8; 16], [0xee; 16]].concat();
    block.chain_metadata = None;
    block
}

/// The nullifier of the note of the wallet.
fn the_note(fixture: &LightCoinFixture) -> [u8; 32] { received_note_nullifier(&fixture.extsk, 42, 0) }

/// The chain grows by `blocks` up to `tip`: the endpoints report the new tip and the blocks are downloaded.
/// Returns the scan of those blocks, which has not run yet.
fn chain_grows(
    fixture: &mut LightCoinFixture,
    blocks: &[zcash_compact::CompactBlock],
    tip: u32,
) -> impl FnOnce() + Send + 'static {
    fixture.history().insert_compact_blocks_for_test(blocks).unwrap();
    fixture.set_tip(u64::from(tip));
    let coin = fixture.coin.clone();
    move || {
        let scanned = coin
            .scan_shielded_wallet_db_to_height(u64::from(tip), |_, _| {})
            .expect("the scan completes");
        assert_eq!(scanned, u64::from(tip));
    }
}

/// The first commit of a scan to `tip`: the new chain tip, without its blocks.
fn first_commit_of_a_scan(fixture: &LightCoinFixture, tip: u32) -> impl FnOnce() + Send + 'static {
    let path = fixture.history().wallet_db_path().to_path_buf();
    let params = fixture.params.clone();
    move || {
        open_wallet_db_for_writing(&path, params, Duration::ZERO)
            .unwrap()
            .update_chain_tip(BlockHeight::from_u32(tip))
            .expect("the chain tip is written");
    }
}

/// Pays [`ONE_NOTE_AMOUNT`] to the fixture's recipient through `send_outputs`.
async fn send(fixture: &LightCoinFixture) -> ZTransaction {
    fixture.send(ONE_NOTE_AMOUNT).await.expect("the send works")
}

/// Withdraws [`ONE_NOTE_AMOUNT`] to the fixture's recipient and submits the transaction through `send_raw_tx`,
/// which records it.
async fn withdraw_and_submit(fixture: &LightCoinFixture) -> ZTransaction {
    let to = encode_payment_address(fixture.params.hrp_sapling_payment_address(), &fixture.to_addr);
    let amount = sat(ONE_NOTE_AMOUNT).to_string();
    let request: WithdrawRequest =
        serde_json::from_value(json!({ "coin": "ARRR", "to": to, "amount": amount, "max": false })).unwrap();
    let details = fixture
        .coin
        .withdraw(request)
        .compat()
        .await
        .expect("the withdrawal is built");
    fixture
        .coin
        .send_raw_tx(&hex::encode(&details.tx_hex.0))
        .compat()
        .await
        .expect("the withdrawal is submitted");
    read_tx(&details.tx_hex.0).unwrap()
}

/// What the wallet database holds of the notes a transaction pays the wallet, by output index: the key
/// scope the note is stored with, the address row it is tied to and whether it is marked as change.
type NoteRows = Vec<(u32, Option<i64>, Option<i64>, bool)>;

fn own_notes_of(wallet_db_path: &Path, txid: &[u8; 32]) -> NoteRows {
    let conn = Connection::open(wallet_db_path).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT rn.output_index, rn.recipient_key_scope, rn.address_id, rn.is_change
             FROM sapling_received_notes rn
             JOIN transactions t ON t.id_tx = rn.transaction_id
             WHERE t.txid = ?1 ORDER BY rn.output_index",
        )
        .unwrap();
    let rows = stmt
        .query_map(params![&txid[..]], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    rows
}

/// The fee and the mined height of the wallet database's row of a transaction.
fn fee_and_height_of(wallet_db_path: &Path, txid: &[u8; 32]) -> (Option<i64>, Option<u32>) {
    let conn = Connection::open(wallet_db_path).unwrap();
    conn.query_row(
        "SELECT fee, mined_height FROM transactions WHERE txid = ?1",
        params![&txid[..]],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

/// What the wallet database held right after the scan that a hook made: the notes the transaction pays the
/// wallet, and the fee and the mined height of its row.
#[derive(Debug, Default)]
struct AfterTheScan {
    notes: NoteRows,
    fee_and_height: (Option<i64>, Option<u32>),
}

/// Makes the next record of a sent transaction on the wallet of `fixture` scan, between its reads and its
/// write, the block at [`SEND_HEIGHT`] made of the first transaction the backend was handed. Returns what the
/// wallet database held right after that scan, filled in when the hook has run.
fn scan_the_block_before_the_write(fixture: &LightCoinFixture) -> Arc<Mutex<Option<AfterTheScan>>> {
    let seen = Arc::new(Mutex::new(None));
    let seen_in_hook = seen.clone();
    let (coin, transport) = (fixture.coin.clone(), fixture.transport.clone());
    let path = fixture.history().wallet_db_path().to_path_buf();
    after_next_wallet_db_step(
        fixture.history().wallet_db_path(),
        WalletDbStep::RecordReadsDone,
        move || {
            let tx = read_tx(&transport.sent.lock()[0]).unwrap();
            let history = &coin.z_fields.shielded_history;
            history
                .insert_compact_blocks_for_test(&[compact_block_containing(&tx, SEND_HEIGHT)])
                .unwrap();
            assert_eq!(
                coin.scan_shielded_wallet_db_to_height(u64::from(SEND_HEIGHT), |_, _| {}),
                Ok(u64::from(SEND_HEIGHT))
            );
            let txid = *tx.txid().as_ref();
            *seen_in_hook.lock().unwrap() = Some(AfterTheScan {
                notes: own_notes_of(&path, &txid),
                fee_and_height: fee_and_height_of(&path, &txid),
            });
        },
    );
    seen
}

/// What the scan of a hook saw, once the hook has run.
fn after_the_scan(seen: &Arc<Mutex<Option<AfterTheScan>>>) -> AfterTheScan {
    seen.lock()
        .unwrap()
        .take()
        .expect("the block was scanned during the record")
}

/// What the scan does between the reads and the write of the record of a sent transaction.
#[derive(Clone, Copy, Debug)]
enum DuringTheRecord {
    OneBlock,
    OnlyTheTip,
    BlockWithTheTransaction,
    MoreBlocksThanKeptCheckpoints,
    Rewind,
}

/// A send, with `during` between the reads and the write of its record: the note it spent is recorded as spent
/// by it, and is not selected again.
async fn the_record_marks_the_note_as_spent(during: DuringTheRecord) {
    let Some(mut fixture) = wallet() else { return };
    let path = fixture.history().wallet_db_path().to_path_buf();
    let step = WalletDbStep::RecordReadsDone;
    let mut finish_the_scan = None;
    match during {
        DuringTheRecord::OneBlock => {
            let blocks = [foreign_block(&fixture, 12)];
            after_next_wallet_db_step(&path, step, chain_grows(&mut fixture, &blocks, 12));
        },
        DuringTheRecord::OnlyTheTip => {
            let blocks = [foreign_block(&fixture, 12)];
            finish_the_scan = Some(chain_grows(&mut fixture, &blocks, 12));
            after_next_wallet_db_step(&path, step, first_commit_of_a_scan(&fixture, 12));
        },
        DuringTheRecord::BlockWithTheTransaction => {
            scan_the_block_before_the_write(&fixture);
        },
        DuringTheRecord::MoreBlocksThanKeptCheckpoints => {
            let tip = NOTES_HEIGHT + KEPT_CHECKPOINTS;
            let blocks: Vec<_> = (NOTES_HEIGHT + 1..=tip)
                .map(|height| foreign_block(&fixture, height))
                .collect();
            after_next_wallet_db_step(&path, step, chain_grows(&mut fixture, &blocks, tip));
        },
        DuringTheRecord::Rewind => {
            let blocks: Vec<_> = (12..=14).map(|height| foreign_block(&fixture, height)).collect();
            chain_grows(&mut fixture, &blocks, 14)();
            let (rewind_path, params) = (path.clone(), fixture.params.clone());
            after_next_wallet_db_step(&path, step, move || {
                let rewound = open_wallet_db_for_writing(&rewind_path, params, Duration::ZERO)
                    .unwrap()
                    .truncate_to_height(BlockHeight::from_u32(12))
                    .expect("the wallet is rewound");
                assert_eq!(rewound, BlockHeight::from_u32(12));
            });
        },
    }

    let sent = send(&fixture).await;
    if let Some(finish_the_scan) = finish_the_scan {
        finish_the_scan();
    }
    assert_eq!(fixture.broadcasts(), 1);
    assert_eq!(
        fixture.recorded_spend(&sent),
        NOTE_VALUE,
        "the note is recorded as spent"
    );

    if let DuringTheRecord::BlockWithTheTransaction = during {
        assert!(
            fixture.in_flight().is_empty(),
            "no spend of a mined transaction is held"
        );
        assert_the_change_is_spendable(&mut fixture, &sent).await;
    } else {
        assert_eq!(fixture.in_flight(), BTreeSet::from([*sent.txid().as_ref()]));
        assert_eq!(unmined_records(&fixture), 1, "the transaction is recorded as unmined");
        let err = fixture.build(10_000_000).await.expect_err("the only note is spent");
        assert!(
            matches!(err.get_inner(), GenTxError::BalanceLockedByUnconfirmedTransaction { available, .. }
                if *available == sat(0)),
            "the spent note is not offered"
        );
    }
}

/// The wallet has scanned the block at height 12 with `sent`, which spent its only note: it holds the change of
/// `sent`, and builds that spend the change work, right away and after another block.
async fn assert_the_change_is_spendable(fixture: &mut LightCoinFixture, sent: &ZTransaction) {
    assert_eq!(unmined_records(fixture), 0, "the transaction has its mined height");
    let change = NOTE_VALUE - ONE_NOTE_AMOUNT - FEE_SAT;
    assert_eq!(fixture.wallet_balance(), change, "the change is in the balance");
    let mut failed = Vec::new();
    for next_block in [None, Some(foreign_block(fixture, 13))] {
        if let Some(block) = next_block {
            chain_grows(fixture, &[block], 13)();
        }
        match fixture.build(10_000_000).await {
            Ok((next, _)) => {
                assert!(sapling_verifies(fixture, &next), "the proofs and the signatures verify");
                assert!(
                    nullifiers(&next).is_disjoint(&nullifiers(sent)),
                    "the spent note is not selected again"
                );
            },
            Err(e) => failed.push(format!("{:?}", e.get_inner())),
        }
    }
    assert_eq!(failed, Vec::<String>::new(), "every build that spends the change works");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sent_transaction_is_recorded_when_one_block_is_scanned_before_the_write() {
    the_record_marks_the_note_as_spent(DuringTheRecord::OneBlock).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sent_transaction_is_recorded_when_only_the_tip_is_committed_before_the_write() {
    the_record_marks_the_note_as_spent(DuringTheRecord::OnlyTheTip).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sent_transaction_is_recorded_when_its_own_block_is_scanned_before_the_write() {
    the_record_marks_the_note_as_spent(DuringTheRecord::BlockWithTheTransaction).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sent_transaction_is_recorded_when_the_anchor_is_pruned_before_the_write() {
    the_record_marks_the_note_as_spent(DuringTheRecord::MoreBlocksThanKeptCheckpoints).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sent_transaction_is_recorded_when_the_wallet_is_rewound_before_the_write() {
    the_record_marks_the_note_as_spent(DuringTheRecord::Rewind).await
}

/// A swap that is continued after a restart sends its saved fee again. When the fee was mined in the meantime
/// and its block is scanned, nothing is broadcast, and the records of the send are written once more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_change_of_a_saved_fee_stays_spendable_when_the_fee_is_recorded_again_once_scanned() {
    let Some(mut fixture) = wallet() else { return };
    let sent = send(&fixture).await;
    let saved = fixture.transport.sent.lock()[0].clone();
    fixture.scan_block_containing(&sent, SEND_HEIGHT);

    let again = z_broadcast_saved_dex_fee(&fixture.coin, &saved)
        .await
        .expect("the saved transaction is on the chain");
    assert_eq!(again.txid(), sent.txid());
    assert_eq!(fixture.broadcasts(), 1, "nothing is broadcast again");
    assert_the_change_is_spendable(&mut fixture, &sent).await;
}

/// The change note the scan stored for a transaction keeps its key scope, its address and its change mark
/// when the record writes after the scan.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_change_keeps_the_scope_the_scan_stored_when_the_record_writes_after_the_scan() {
    let Some(fixture) = wallet() else { return };
    let seen = scan_the_block_before_the_write(&fixture);
    let sent = send(&fixture).await;
    let scanned = after_the_scan(&seen);

    let change = scanned
        .notes
        .iter()
        .find(|(_, _, _, is_change)| *is_change)
        .expect("the scan stored the change");
    assert!(change.1.is_some(), "the scan stored a key scope");
    let after = own_notes_of(fixture.history().wallet_db_path(), sent.txid().as_ref());
    assert_eq!(after, scanned.notes, "the notes are as the scan stored them");
}

/// As the test above, for a saved fee recorded again after a restart, once its block is scanned.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_change_of_a_saved_fee_keeps_the_scope_the_scan_stored_when_it_is_recorded_again() {
    let Some(mut fixture) = wallet() else { return };
    let sent = send(&fixture).await;
    let saved = fixture.transport.sent.lock()[0].clone();
    fixture.scan_block_containing(&sent, SEND_HEIGHT);
    let path = fixture.history().wallet_db_path().to_path_buf();
    let scanned = own_notes_of(&path, sent.txid().as_ref());
    assert!(
        scanned
            .iter()
            .any(|(_, scope, _, is_change)| *is_change && scope.is_some()),
        "the scan stored the change with a key scope"
    );

    let fixture = fixture.reopen();
    z_broadcast_saved_dex_fee(&fixture.coin, &saved)
        .await
        .expect("the saved transaction is on the chain");
    assert_eq!(
        own_notes_of(&path, sent.txid().as_ref()),
        scanned,
        "the notes are as the scan stored them"
    );
    assert!(
        fixture.in_flight().is_empty(),
        "no spend of a mined transaction is held"
    );
}

/// A saved fee recorded again after a restart, before its block is scanned: the wallet database holds it
/// unmined, so it is recorded as unmined again, and the spent note is held in flight as after the first send.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_fee_recorded_again_before_its_scan_is_held_in_flight_as_before() {
    let Some(fixture) = wallet() else { return };
    let sent = send(&fixture).await;
    let saved = fixture.transport.sent.lock()[0].clone();
    let path = fixture.history().wallet_db_path().to_path_buf();
    let recorded = own_notes_of(&path, sent.txid().as_ref());

    let mut fixture = fixture.reopen();
    assert!(fixture.in_flight().is_empty(), "a restart holds nothing in flight");
    // The backend of the restarted coin has not seen the broadcast: its tip is moved to the block that mines it.
    fixture.set_tip(u64::from(SEND_HEIGHT));
    z_broadcast_saved_dex_fee(&fixture.coin, &saved)
        .await
        .expect("the saved transaction is shown by the backend");
    assert_eq!(fixture.broadcasts(), 0, "nothing is broadcast again");
    assert_eq!(fixture.in_flight(), BTreeSet::from([*sent.txid().as_ref()]));
    assert_eq!(unmined_records(&fixture), 1, "the transaction is recorded as unmined");
    assert_eq!(
        own_notes_of(&path, sent.txid().as_ref()),
        recorded,
        "the record is written again as it was"
    );
}

/// The history row of a transaction whose record writes after its scan: the fee is the one the record adds,
/// and the mined height is the one the scan stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_history_row_keeps_the_fee_and_the_mined_height_when_the_record_writes_after_the_scan() {
    let Some(fixture) = wallet() else { return };
    let seen = scan_the_block_before_the_write(&fixture);
    let sent = send(&fixture).await;
    let scanned = after_the_scan(&seen);
    assert_eq!(
        scanned.fee_and_height.1,
        Some(SEND_HEIGHT),
        "the scan stored the mined height"
    );

    let path = fixture.history().wallet_db_path();
    assert_eq!(
        fee_and_height_of(path, sent.txid().as_ref()),
        (Some(FEE_SAT as i64), Some(SEND_HEIGHT)),
        "the record adds the fee and keeps the mined height"
    );
    let page = fixture.history_page(false);
    let hash = sent.txid().to_string();
    let row = page
        .transactions
        .iter()
        .find(|row| row.tx_hash == hash)
        .expect("the row of the transaction is served");
    assert_eq!(row.block_height, u64::from(SEND_HEIGHT));
    assert_eq!(row.transaction_fee, sat(FEE_SAT));
    assert_eq!(row.spent_by_me, sat(NOTE_VALUE));
    assert_eq!(row.received_by_me, sat(NOTE_VALUE - ONE_NOTE_AMOUNT - FEE_SAT));
}

/// The note a transaction spends stays marked as spent by it when its record writes after its scan, and the
/// balance holds only the change.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_spent_note_stays_marked_as_spent_when_the_record_writes_after_the_scan() {
    let Some(fixture) = wallet() else { return };
    let seen = scan_the_block_before_the_write(&fixture);
    let sent = send(&fixture).await;
    after_the_scan(&seen);

    assert_eq!(nullifiers(&sent), BTreeSet::from([the_note(&fixture)]));
    assert_eq!(
        fixture.recorded_spend(&sent),
        NOTE_VALUE,
        "the note is recorded as spent"
    );
    assert_eq!(
        fixture.wallet_balance(),
        NOTE_VALUE - ONE_NOTE_AMOUNT - FEE_SAT,
        "only the change is in the balance"
    );
}

/// A transaction recorded before its scan, the usual order: the record holds the spent note and the change as
/// an unmined transaction with its fee, and the later scan gives the change the scope the scan stores for it,
/// keeps the fee, and makes the change spendable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transaction_recorded_before_its_scan_is_recorded_and_scanned_as_before() {
    let Some(mut fixture) = wallet() else { return };
    let sent = send(&fixture).await;
    let path = fixture.history().wallet_db_path().to_path_buf();
    let txid = *sent.txid().as_ref();

    assert_eq!(unmined_records(&fixture), 1, "the transaction is recorded as unmined");
    assert_eq!(fixture.in_flight(), BTreeSet::from([txid]));
    assert_eq!(
        fixture.recorded_spend(&sent),
        NOTE_VALUE,
        "the note is recorded as spent"
    );
    assert_eq!(fee_and_height_of(&path, &txid), (Some(FEE_SAT as i64), None));
    let recorded = own_notes_of(&path, &txid);
    assert!(
        recorded.iter().any(|(_, _, _, is_change)| *is_change),
        "the record declares the change"
    );
    assert_eq!(fixture.wallet_balance(), 0, "unmined change is not spendable");

    fixture.scan_block_containing(&sent, SEND_HEIGHT);
    assert_eq!(
        fee_and_height_of(&path, &txid),
        (Some(FEE_SAT as i64), Some(SEND_HEIGHT))
    );
    let scanned = own_notes_of(&path, &txid);
    assert_eq!(scanned.len(), recorded.len(), "one note per output");
    for ((index, recorded_scope, recorded_address, _), (scanned_index, scanned_scope, scanned_address, _)) in
        recorded.iter().zip(&scanned)
    {
        assert_eq!(index, scanned_index);
        assert!(scanned_scope.is_some(), "the scan stores a key scope");
        assert_ne!(
            scanned_scope, recorded_scope,
            "the scan replaces the scope the record declared"
        );
        assert!(recorded_address.is_none(), "the record ties the change to no address");
        assert!(scanned_address.is_some(), "the scan ties the note to its address");
    }

    assert_the_change_is_spendable(&mut fixture, &sent).await;
}

/// The withdrawal path: a withdrawal submitted through `send_raw_tx` whose block is scanned between the reads
/// and the write of its record. The change keeps what the scan stored and stays spendable, and no note is held
/// in flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_change_of_a_withdrawal_stays_spendable_when_its_block_is_scanned_before_the_record_writes() {
    let Some(mut fixture) = wallet() else { return };
    let seen = scan_the_block_before_the_write(&fixture);
    let sent = withdraw_and_submit(&fixture).await;
    let scanned = after_the_scan(&seen);

    assert_eq!(fixture.broadcasts(), 1);
    let path = fixture.history().wallet_db_path();
    assert_eq!(
        own_notes_of(path, sent.txid().as_ref()),
        scanned.notes,
        "the notes are as the scan stored them"
    );
    assert_eq!(
        fixture.recorded_spend(&sent),
        NOTE_VALUE,
        "the note is recorded as spent"
    );
    assert!(
        fixture.in_flight().is_empty(),
        "no spend of a mined transaction is held"
    );
    assert_the_change_is_spendable(&mut fixture, &sent).await;
}

/// The record reads the mined height and stores the transaction in one write transaction: between the two, no
/// other connection can begin a write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_record_holds_the_write_lock_from_its_height_read_to_its_store() {
    let Some(fixture) = wallet() else { return };
    let path = fixture.history().wallet_db_path().to_path_buf();
    let params = fixture.params.clone();
    let refused = Arc::new(Mutex::new(None));
    let refused_in_hook = refused.clone();
    after_next_wallet_db_step(
        fixture.history().wallet_db_path(),
        WalletDbStep::RecordHeightRead,
        move || {
            let written = open_wallet_db_for_writing(&path, params, Duration::ZERO)
                .unwrap()
                .update_chain_tip(BlockHeight::from_u32(NOTES_HEIGHT));
            *refused_in_hook.lock().unwrap() = Some(written.as_ref().err().is_some_and(wallet_db_error_is_busy));
        },
    );

    let sent = send(&fixture).await;
    assert_eq!(
        refused.lock().unwrap().take(),
        Some(true),
        "a write of another connection is refused as busy"
    );
    assert_eq!(
        fixture.recorded_spend(&sent),
        NOTE_VALUE,
        "the note is recorded as spent"
    );
}
