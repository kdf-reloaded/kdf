//! A busy shielded wallet database does not end a send (CRD ch.39 R39.8.0ay, test T39.8.0l).
//!
//! The harness is the one of the parent module: a real Light-mode `ZCoin` over a real `zcash_client_sqlite`
//! wallet database and the scripted lightwalletd transport. A second connection of the test holds the
//! wallet database file and gives it up with `COMMIT`, from another thread where the release has to happen
//! while the coin waits. The file is in rollback-journal mode: a holder with `BEGIN IMMEDIATE` keeps it
//! open for reads and refuses only writers, a holder with `BEGIN EXCLUSIVE` refuses the plain reads of a
//! build as well. The tests that build make real Sapling spend proofs and need the Sapling parameter
//! files; where those are absent they say so and return.

use super::*;
use crate::z_coin::z_coin_ops::{build_attempts, on_next_build_attempt};
use crate::z_coin::z_coin_wallet_db::{error_chain_is_busy, open_wallet_db_connection_for_reading,
                                      open_wallet_db_for_writing, sqlite_error_is_busy, wallet_db_error_is_busy,
                                      WALLET_DB_BUSY_WAIT};
use crate::{WithdrawError, WithdrawRequest};
use db_common::sqlite::rusqlite::{ffi, Connection, Error as SqliteError, OpenFlags};
use std::num::NonZeroU32;
use std::thread::JoinHandle;
use zcash_client_backend::data_api::{WalletCommitmentTrees, WalletRead, WalletWrite};
use zcash_client_sqlite::error::SqliteClientError;
use zcash_client_sqlite::util::SystemClock;
use zcash_client_sqlite::wallet::commitment_tree;
use zcash_client_sqlite::WalletDb;

/// How the test's connection holds the wallet database file.
#[derive(Clone, Copy, Debug)]
enum Hold {
    /// `BEGIN IMMEDIATE`: the write lock; other connections still read.
    Immediate,
    /// `BEGIN EXCLUSIVE`: other connections neither write nor read.
    Exclusive,
}

/// A connection of the test that holds the wallet database file at `path` as `hold` says.
fn hold_lock(path: &Path, hold: Hold) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(match hold {
        Hold::Immediate => "BEGIN IMMEDIATE",
        Hold::Exclusive => "BEGIN EXCLUSIVE",
    })
    .unwrap();
    conn
}

/// Gives up the lock `conn` holds after `after`, from another thread.
fn release_after(conn: Connection, after: Duration) -> JoinHandle<()> {
    std::thread::spawn(move || {
        std::thread::sleep(after);
        conn.execute_batch("COMMIT").unwrap();
    })
}

/// Takes the file at `path` as `hold` says at the start of the next build from it, before the build opens
/// it, and gives it up `after` later from another thread. The slot receives the releasing thread.
///
/// Taking it there, rather than before the call, makes the build itself meet the held file: an exclusive
/// hold also stops the reads the send path makes before the build, which wait for it (the same 15 s as a
/// writer) and would otherwise meet the hold first and absorb it.
fn hold_at_next_build_for(path: &Path, hold: Hold, after: Duration) -> Arc<parking_lot::Mutex<Option<JoinHandle<()>>>> {
    let releaser = Arc::new(parking_lot::Mutex::new(None));
    let (slot, held_path) = (releaser.clone(), path.to_path_buf());
    on_next_build_attempt(path, move || {
        *slot.lock() = Some(release_after(hold_lock(&held_path, hold), after));
    });
    releaser
}

/// Takes the file at `path` as `hold` says at the start of the next build from it and keeps it until the
/// test gives it up through the returned slot.
fn hold_at_next_build(path: &Path, hold: Hold) -> Arc<parking_lot::Mutex<Option<Connection>>> {
    let holder = Arc::new(parking_lot::Mutex::new(None));
    let (slot, held_path) = (holder.clone(), path.to_path_buf());
    on_next_build_attempt(path, move || {
        *slot.lock() = Some(hold_lock(&held_path, hold));
    });
    holder
}

/// The coin of `fixture` with the waits for a held wallet database shortened.
pub(super) fn with_busy_pacing(
    mut fixture: LightCoinFixture,
    wait: Duration,
    retry: Duration,
    budget: Duration,
) -> LightCoinFixture {
    let pacing = &mut Arc::get_mut(&mut fixture.coin.z_fields)
        .expect("the fixture's coin is not shared")
        .send_pacing;
    pacing.wallet_db_busy_wait = wait;
    pacing.wallet_db_busy_retry = retry;
    pacing.wallet_db_busy_budget = budget;
    fixture
}

/// How many transactions the wallet database holds without a mined height: the records of sent
/// transactions that no scan has confirmed yet.
pub(super) fn unmined_records(fixture: &LightCoinFixture) -> i64 {
    let conn = Connection::open(fixture.history().wallet_db_path()).unwrap();
    conn.query_row(
        "SELECT COUNT(*) FROM transactions WHERE mined_height IS NULL",
        [],
        |row| row.get(0),
    )
    .unwrap()
}

fn busy_waited_secs(err: &GenTxError) -> Option<u64> {
    match err {
        GenTxError::ShieldedWalletDbBusy { waited_secs, .. } => Some(*waited_secs),
        _ => None,
    }
}

/// T39.8.0l, the installed values (R39.8.0ay items 1 and 4): a build waits 15 s for a held file and is
/// repeated after a 2 s pause for 120 s; the scan, the rewind, the rebuild and the record of a broadcast
/// wait the same 15 s. The builder installs `SendPacing::default()`, so a change here is a change to
/// production waits.
#[test]
fn t39_8_0l_the_busy_wait_the_pause_and_the_budget_are_installed() {
    let pacing = SendPacing::default();
    assert_eq!(pacing.wallet_db_busy_wait, Duration::from_secs(15));
    assert_eq!(pacing.wallet_db_busy_retry, Duration::from_secs(2));
    assert_eq!(pacing.wallet_db_busy_budget, Duration::from_secs(120));
    assert_eq!(WALLET_DB_BUSY_WAIT, Duration::from_secs(15));
}

/// A hold longer than the wait rusqlite installs by default (5 s) and well within [`WALLET_DB_BUSY_WAIT`].
const LONGER_THAN_THE_LIBRARY_DEFAULT: Duration = Duration::from_secs(6);

/// R39.8.0ay item 2: a connection that only reads waits for a held file as long as a writer does. The wait
/// is read back from SQLite.
#[test]
fn t39_8_0l_a_reading_connection_waits_the_busy_wait() {
    let path = test_db_dir("busy-reader").join("reader.db");
    for flags in [OpenFlags::default(), OpenFlags::SQLITE_OPEN_READ_ONLY] {
        if flags == OpenFlags::SQLITE_OPEN_READ_ONLY {
            Connection::open(&path)
                .unwrap()
                .execute_batch("CREATE TABLE IF NOT EXISTS t (x)")
                .unwrap();
        }
        let conn = open_wallet_db_connection_for_reading(&path, flags).unwrap();
        let busy_timeout_ms: i64 = conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0)).unwrap();
        assert_eq!(busy_timeout_ms, WALLET_DB_BUSY_WAIT.as_millis() as i64, "{flags:?}");
    }
}

/// R39.8.0ay item 2: a read of the coin started while the file is held exclusively, released after more than
/// the library's default wait of 5 s but within the reading wait, succeeds. The read is the scanned height,
/// which the send path also reads before a build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t39_8_0l_a_read_waits_for_an_exclusive_hold_longer_than_the_library_default() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    let path = fixture.history().wallet_db_path().to_path_buf();
    let scanned_before = fixture.history().scanned_height().unwrap();
    assert!(scanned_before.is_some(), "the fixture's wallet is scanned");

    let started = Instant::now();
    let releaser = release_after(hold_lock(&path, Hold::Exclusive), LONGER_THAN_THE_LIBRARY_DEFAULT);
    let scanned = fixture.history().scanned_height().expect("the read waits for the file");
    let elapsed = started.elapsed();
    releaser.join().unwrap();

    assert_eq!(scanned, scanned_before);
    assert!(
        elapsed >= LONGER_THAN_THE_LIBRARY_DEFAULT,
        "the read finished after {elapsed:?}, while the file was held"
    );
}

/// T39.8.0l, the recognizer (R39.8.0ay item 3): the busy and the locked result codes are recognized in
/// every error type the build turns into its errors, a real refusal by a held file included; any other
/// SQLite failure is not.
#[test]
fn t39_8_0l_busy_and_locked_are_recognized_by_their_result_code_only() {
    let params = test_params_with_zip212();
    let extsk = ExtendedSpendingKey::master(&[15; 32]).expect("a valid master key");
    #[allow(deprecated)]
    let extfvk = extsk.to_extended_full_viewing_key();
    let db_dir = test_db_dir("busy-recognizer");
    let history = LightCoinFixture::open_history(&db_dir, &params, &extfvk);
    let path = history.wallet_db_path();

    let failure = |code| SqliteError::SqliteFailure(ffi::Error::new(code), None);
    let busy = failure(ffi::SQLITE_BUSY);
    let locked = failure(ffi::SQLITE_LOCKED);
    let constraint = failure(ffi::SQLITE_CONSTRAINT);

    // The SQLite error itself.
    assert!(sqlite_error_is_busy(&busy));
    assert!(sqlite_error_is_busy(&locked));
    assert!(!sqlite_error_is_busy(&constraint));
    assert!(!sqlite_error_is_busy(&SqliteError::QueryReturnedNoRows));

    // The general error of the wallet library, carrying it.
    assert!(wallet_db_error_is_busy(&SqliteClientError::DbError(failure(
        ffi::SQLITE_BUSY
    ))));
    assert!(wallet_db_error_is_busy(&SqliteClientError::DbError(failure(
        ffi::SQLITE_LOCKED
    ))));
    assert!(!wallet_db_error_is_busy(&SqliteClientError::DbError(failure(
        ffi::SQLITE_CONSTRAINT
    ))));
    assert!(!wallet_db_error_is_busy(&SqliteClientError::AccountUnknown));

    // The storage error of the note commitment tree, carrying it as its source.
    assert!(error_chain_is_busy(&commitment_tree::Error::Query(failure(
        ffi::SQLITE_BUSY
    ))));
    assert!(error_chain_is_busy(&commitment_tree::Error::Query(failure(
        ffi::SQLITE_LOCKED
    ))));
    assert!(!error_chain_is_busy(&commitment_tree::Error::Query(failure(
        ffi::SQLITE_CONSTRAINT
    ))));

    // Real refusals: another connection holds the file and the writer does not wait at all.
    let holder = hold_lock(path, Hold::Immediate);
    let raw = Connection::open(path).unwrap();
    raw.busy_timeout(Duration::ZERO).unwrap();
    let refused = raw.execute_batch("BEGIN IMMEDIATE").unwrap_err();
    assert!(sqlite_error_is_busy(&refused), "{refused}");

    let mut writer = open_wallet_db_for_writing(path, params.clone(), Duration::ZERO).unwrap();
    // A write of the wallet library: its general error.
    let refused = writer.update_chain_tip(BlockHeight::from_u32(12)).unwrap_err();
    assert!(matches!(refused, SqliteClientError::DbError(_)), "{refused}");
    assert!(wallet_db_error_is_busy(&refused), "{refused}");
    // The commitment tree, as the build calls it: the tree's own error.
    let tree_refusal = match writer.with_sapling_tree_mut(|tree| tree.frontier()) {
        Err(e) => e,
        Ok(_) => panic!("the tree was read while another connection held the file"),
    };
    assert!(error_chain_is_busy(&tree_refusal), "{tree_refusal}");
    // The same refusal inside the general error, whose commitment-tree variant names no source.
    let refused = match writer.with_sapling_tree_mut(|tree| tree.frontier().map_err(SqliteClientError::from)) {
        Err(e) => e,
        Ok(_) => panic!("the tree was read while another connection held the file"),
    };
    assert!(matches!(refused, SqliteClientError::CommitmentTree(_)), "{refused}");
    assert!(wallet_db_error_is_busy(&refused), "{refused}");
    holder.execute_batch("ROLLBACK").unwrap();

    // A plain read of the wallet library, outside any transaction of its own, while the file is held
    // exclusively.
    let holder = hold_lock(path, Hold::Exclusive);
    let refused = writer.get_account_ids().unwrap_err();
    assert!(matches!(refused, SqliteClientError::DbError(_)), "{refused}");
    assert!(wallet_db_error_is_busy(&refused), "{refused}");
    holder.execute_batch("ROLLBACK").unwrap();

    // A real wallet library failure that is not a held file.
    Connection::open(path)
        .unwrap()
        .execute_batch("DROP TABLE accounts")
        .unwrap();
    let missing = writer.get_account_ids().unwrap_err();
    assert!(matches!(missing, SqliteClientError::DbError(_)), "{missing}");
    assert!(!wallet_db_error_is_busy(&missing), "{missing}");
}

/// The reason for R39.8.0ay item 1 (T39.8.0l): the witness the build takes from the note commitment tree
/// is a transaction that reads and then writes. While another connection holds the write lock, such a
/// transaction on a connection with the library's defaults (a deferred start, a busy wait of 5 s) is
/// refused at its first write at once, without the busy wait, because it already reads. On a connection
/// of the writer helper the transaction starts with the write lock, so it waits and succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t39_8_0l_a_read_that_then_writes_is_refused_at_once_unless_it_starts_with_the_write_lock() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    let path = fixture.history().wallet_db_path().to_path_buf();
    let params = fixture.coin.z_fields.consensus_params.clone();
    let position = incrementalmerkletree::Position::from(
        Connection::open(&path)
            .unwrap()
            .query_row(
                "SELECT commitment_tree_position FROM sapling_received_notes ORDER BY id LIMIT 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap() as u64,
    );
    let mut defaults = WalletDb::for_path(&path, params.clone(), SystemClock, crate::z_coin::os_rng()).unwrap();
    let (_, anchor_height) = defaults
        .get_target_and_anchor_heights(NonZeroU32::MIN)
        .unwrap()
        .expect("the fixture's wallet is scanned");

    let holder = hold_lock(&path, Hold::Immediate);
    let started = Instant::now();
    let refused =
        defaults.with_sapling_tree_mut(|tree| tree.witness_at_checkpoint_id_caching(position, &anchor_height));
    let elapsed = started.elapsed();
    let refused = match refused {
        Err(e) => e,
        Ok(_) => panic!("the witness was taken without a write while another connection held the write lock"),
    };
    println!("the witness on a connection with the library's defaults was refused after {elapsed:?}: {refused}");
    assert!(error_chain_is_busy(&refused), "{refused}");
    assert!(
        elapsed < Duration::from_secs(1),
        "refused after {elapsed:?}, so the busy wait of 5 s was used"
    );

    let hold = Duration::from_secs(1);
    let mut writer = open_wallet_db_for_writing(&path, params, Duration::from_secs(10)).unwrap();
    let started = Instant::now();
    let releaser = release_after(holder, hold);
    let witness = writer
        .with_sapling_tree_mut(|tree| tree.witness_at_checkpoint_id_caching(position, &anchor_height))
        .unwrap_or_else(|e| panic!("the writer's witness waits for the lock: {e}"));
    let elapsed = started.elapsed();
    releaser.join().unwrap();
    println!("the witness on a connection of the writer helper succeeded after {elapsed:?}");
    assert!(witness.is_some(), "the fixture's note has a witness at the anchor");
    assert!(elapsed >= hold, "the witness was taken while the write lock was held");
}

/// T39.8.0l, first case (R39.8.0ay item 1), with the file held as `hold_mode` says when a build starts and
/// released within the wait of the build's connection: the build waits inside SQLite and succeeds in one
/// attempt.
async fn a_build_waits_for_a_file_released_within_the_busy_wait(hold_mode: Hold) {
    let Some(fixture) = LightCoinFixture::new() else { return };
    let fixture = with_busy_pacing(
        fixture,
        Duration::from_secs(10),
        Duration::from_millis(100),
        Duration::from_secs(30),
    );
    let path = fixture.history().wallet_db_path().to_path_buf();
    let attempts_before = build_attempts(&path);

    let hold = Duration::from_millis(1_500);
    let started = Instant::now();
    let releaser = hold_at_next_build_for(&path, hold_mode, hold);
    let (tx, _) = fixture
        .build(100_000_000)
        .await
        .expect("the build waits for the file and succeeds");
    releaser.lock().take().expect("the file was held").join().unwrap();

    assert!(started.elapsed() >= hold, "the build finished while the file was held");
    assert_eq!(build_attempts(&path) - attempts_before, 1, "one build, which waited");
    assert_eq!(
        nullifiers(&tx),
        BTreeSet::from([received_note_nullifier(&fixture.extsk, 42, 0)])
    );
    assert_eq!(fixture.broadcasts(), 0);
}

/// T39.8.0l, first case, with the write lock held: the build's tree transaction waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t39_8_0l_a_build_waits_for_a_write_lock_released_within_the_busy_wait() {
    a_build_waits_for_a_file_released_within_the_busy_wait(Hold::Immediate).await
}

/// T39.8.0l, first case, with the file held exclusively: the build's plain reads wait for it too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t39_8_0l_a_build_waits_for_an_exclusive_hold_released_within_the_busy_wait() {
    a_build_waits_for_a_file_released_within_the_busy_wait(Hold::Exclusive).await
}

/// T39.8.0l, second case (R39.8.0ay items 3 to 5): the wait of the build's connection runs out while the
/// file is still held, so the first build fails with the typed error; the build is repeated and the send
/// succeeds once the file is released within the budget. The file is held exclusively from the start of the
/// first build, so the first build is refused at its first plain read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t39_8_0l_a_refused_build_is_repeated_and_the_send_succeeds() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    let fixture = with_busy_pacing(
        fixture,
        Duration::from_millis(200),
        Duration::from_millis(100),
        Duration::from_secs(30),
    );
    let path = fixture.history().wallet_db_path().to_path_buf();
    let attempts_before = build_attempts(&path);

    let releaser = hold_at_next_build_for(&path, Hold::Exclusive, Duration::from_millis(1_500));
    let tx = fixture.send(100_000_000).await.expect("the repeated build is sent");
    releaser.lock().take().expect("the file was held").join().unwrap();

    let attempts = build_attempts(&path) - attempts_before;
    assert!(attempts > 1, "the build was made {attempts} time(s)");
    assert_eq!(fixture.broadcasts(), 1);
    assert_eq!(fixture.broadcast_tx(0).txid(), tx.txid());
    assert_eq!(fixture.recorded_spend(&tx), NOTE_VALUE, "the send was recorded");
}

/// T39.8.0l, third case (R39.8.0ay item 4, R39.8.0ap): the file is held past the whole budget. The send
/// ends in the typed error naming the time waited; nothing reached the backend, nothing is recorded, the
/// balance is unchanged, and once the file is released the next send selects the same note and succeeds.
/// The file is held exclusively from the start of the first build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t39_8_0l_a_send_held_out_past_the_budget_fails_typed_and_changes_nothing() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    let fixture = with_busy_pacing(
        fixture,
        Duration::from_millis(100),
        Duration::from_millis(100),
        Duration::from_secs(1),
    );
    let path = fixture.history().wallet_db_path().to_path_buf();
    let balance_before = fixture.wallet_balance();
    let attempts_before = build_attempts(&path);

    let holder = hold_at_next_build(&path, Hold::Exclusive);
    let err = fixture.send(100_000_000).await.expect_err("the file is never released");
    holder
        .lock()
        .take()
        .expect("the file was held")
        .execute_batch("COMMIT")
        .unwrap();

    let waited = match err.get_inner() {
        SendOutputsErr::GenTxError(e) => busy_waited_secs(e),
        _ => None,
    }
    .unwrap_or_else(|| panic!("expected the typed busy error, got {err:?}"));
    assert!(waited >= 1, "the build gave up after {waited} s, before its 1 s budget");
    assert!(
        err.to_string().contains(&format!("repeated for {waited} s")),
        "the error names the time waited: {err}"
    );
    assert!(build_attempts(&path) - attempts_before > 1, "the build was repeated");
    assert_eq!(fixture.broadcasts(), 0, "nothing reached the backend");
    assert_eq!(unmined_records(&fixture), 0, "nothing was recorded as sent");
    assert!(fixture.in_flight().is_empty());
    assert_eq!(fixture.wallet_balance(), balance_before);

    let tx = fixture.send(100_000_000).await.expect("the released file is used");
    assert_eq!(
        nullifiers(&tx),
        BTreeSet::from([received_note_nullifier(&fixture.extsk, 42, 0)])
    );
    assert_eq!(fixture.broadcasts(), 1);
}

/// T39.8.0l, a send whose bound under R39.8.0at is shorter than the budget of R39.8.0ay item 4: with the
/// file held exclusively from the start of the first build and never released, the send ends with the
/// typed error at its bound of 1 s, long before the budget of 30 s; nothing reached the backend and nothing
/// is recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t39_8_0l_a_send_ends_at_its_bound_before_the_busy_budget() {
    let Some(fixture) = LightCoinFixture::with_notes(1, 1) else {
        return;
    };
    let fixture = with_busy_pacing(
        fixture,
        Duration::from_millis(200),
        Duration::from_millis(100),
        Duration::from_secs(30),
    );
    let path = fixture.history().wallet_db_path().to_path_buf();
    let attempts_before = build_attempts(&path);

    let holder = hold_at_next_build(&path, Hold::Exclusive);
    let started = Instant::now();
    let err = fixture.send(100_000_000).await.expect_err("the file is never released");
    let elapsed = started.elapsed();
    holder
        .lock()
        .take()
        .expect("the file was held")
        .execute_batch("COMMIT")
        .unwrap();

    match err.get_inner() {
        SendOutputsErr::GenTxError(e) => assert!(busy_waited_secs(e).is_some(), "{err:?}"),
        _ => panic!("expected the typed busy error, got {err:?}"),
    }
    assert!(
        elapsed >= Duration::from_secs(1),
        "the send ended after {elapsed:?}, before its bound"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "the send ended after {elapsed:?}: the busy budget, not its bound, ended it"
    );
    assert!(build_attempts(&path) - attempts_before > 1, "the build was repeated");
    assert_eq!(fixture.broadcasts(), 0, "nothing reached the backend");
    assert_eq!(unmined_records(&fixture), 0, "nothing was recorded as sent");
    assert!(fixture.in_flight().is_empty());
}

/// T39.8.0l, fourth case: the third case for a withdrawal. The build ends in the typed error and the
/// withdrawal request in the error a plain wallet database error gives it; nothing changed, and once the
/// file is released the build selects the same note. The write lock is held, so the build is refused at
/// its tree transaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t39_8_0l_a_withdrawal_held_out_past_the_budget_fails_typed_and_changes_nothing() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    let fixture = with_busy_pacing(
        fixture,
        Duration::from_millis(100),
        Duration::from_millis(100),
        Duration::from_secs(1),
    );
    let path = fixture.history().wallet_db_path().to_path_buf();
    let balance_before = fixture.wallet_balance();
    let to = encode_payment_address(
        fixture.coin.z_fields.consensus_params.hrp_sapling_payment_address(),
        &fixture.to_addr,
    );
    let request: WithdrawRequest =
        serde_json::from_value(json!({ "coin": "ARRR", "to": to, "amount": "0.01", "max": false })).unwrap();

    let holder = hold_lock(&path, Hold::Immediate);
    let err = fixture
        .build(100_000_000)
        .await
        .expect_err("the file is never released");
    let waited =
        busy_waited_secs(err.get_inner()).unwrap_or_else(|| panic!("expected the typed busy error, got {err:?}"));
    assert!(waited >= 1, "the build gave up after {waited} s, before its 1 s budget");
    let withdraw_err = fixture
        .coin
        .withdraw(request)
        .compat()
        .await
        .expect_err("the file is never released");
    assert!(
        matches!(withdraw_err.get_inner(), WithdrawError::InternalError(_)),
        "{withdraw_err:?}"
    );
    holder.execute_batch("COMMIT").unwrap();

    assert_eq!(fixture.broadcasts(), 0);
    assert_eq!(unmined_records(&fixture), 0);
    assert!(fixture.in_flight().is_empty());
    assert_eq!(fixture.wallet_balance(), balance_before);

    let (tx, _) = fixture.build(100_000_000).await.expect("the released file is used");
    assert_eq!(
        nullifiers(&tx),
        BTreeSet::from([received_note_nullifier(&fixture.extsk, 42, 0)])
    );
}

/// T39.8.0l, fifth case (R39.8.0ay items 1 and 2): a scan that starts while the file is held as `hold_mode`
/// says, released `hold` later and within the scan's wait, completes, and the coin still reports the wallet
/// as scanned. The file is held before the scan is called, so its first read meets the held file too.
async fn a_scan_waits_for_a_file_released_within_the_busy_wait(hold_mode: Hold, hold: Duration) {
    let Some(fixture) = LightCoinFixture::new() else { return };
    let path = fixture.history().wallet_db_path().to_path_buf();
    let mut block = empty_compact_block(12, 12, 11);
    block.chain_metadata = None;
    fixture.history().insert_compact_blocks_for_test(&[block]).unwrap();
    assert!(fixture.coin.shielded_wallet_db_scan_complete());

    let started = Instant::now();
    let releaser = release_after(hold_lock(&path, hold_mode), hold);
    let scanned = fixture
        .coin
        .scan_shielded_wallet_db_to_height(12, |_, _| {})
        .expect("the scan waits for the file and completes");
    releaser.join().unwrap();

    assert_eq!(scanned, 12);
    assert!(started.elapsed() >= hold, "the scan finished while the file was held");
    assert!(fixture.coin.shielded_wallet_db_scan_complete());
    assert_eq!(fixture.coin.shielded_sync_error(), None);
    assert_eq!(fixture.history().scanned_height().unwrap(), Some(12));
}

/// T39.8.0l, fifth case, with the write lock held: the scan's first write transaction waits for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t39_8_0l_a_scan_waits_for_a_write_lock_released_within_the_busy_wait() {
    a_scan_waits_for_a_file_released_within_the_busy_wait(Hold::Immediate, Duration::from_secs(1)).await
}

/// T39.8.0l, fifth case, with the file held exclusively: the scan's reads wait for it as well. The hold
/// outlasts the library's default wait of 5 s, so the scan's first read, which only reads, shows the wait of
/// a reading connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t39_8_0l_a_scan_waits_for_an_exclusive_hold_released_within_the_busy_wait() {
    a_scan_waits_for_a_file_released_within_the_busy_wait(Hold::Exclusive, LONGER_THAN_THE_LIBRARY_DEFAULT).await
}

/// T39.8.0l, sixth case (R39.8.0ay items 3 and 4): a wallet database error that is not a held file keeps
/// the plain error and is not repeated.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t39_8_0l_another_wallet_db_error_is_plain_and_not_repeated() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    let path = fixture.history().wallet_db_path().to_path_buf();
    Connection::open(&path)
        .unwrap()
        .execute_batch("DROP TABLE accounts")
        .unwrap();
    let attempts_before = build_attempts(&path);

    let started = Instant::now();
    let err = fixture
        .build(100_000_000)
        .await
        .expect_err("the wallet database is broken");

    assert!(
        matches!(err.get_inner(), GenTxError::ShieldedWalletDb(_)),
        "the plain wallet database error: {err:?}"
    );
    assert_eq!(build_attempts(&path) - attempts_before, 1, "the build was not repeated");
    assert!(
        started.elapsed() < SendPacing::default().wallet_db_busy_retry,
        "the build failed without a pause"
    );
}

/// T39.8.0l, the record of a sent transaction (R39.8.0ay items 1 and 6, R39.8.0ap): the write lock is
/// taken while the backend accepts the transaction and released within the record's wait. The record
/// waits for it and is written: the send succeeds, the transaction is recorded as sent, and the note it
/// spends is not selectable by the next build.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn t39_8_0l_the_record_of_a_send_waits_for_a_write_lock_released_within_the_busy_wait() {
    let Some(fixture) = LightCoinFixture::new() else { return };
    let path = fixture.history().wallet_db_path().to_path_buf();
    let hold = Duration::from_secs(1);
    let releaser = Arc::new(parking_lot::Mutex::new(None));
    {
        let path = path.clone();
        let releaser = releaser.clone();
        *fixture.transport.on_send.lock() = Some(Arc::new(move |_: &[u8]| {
            *releaser.lock() = Some((Instant::now(), release_after(hold_lock(&path, Hold::Immediate), hold)));
        }));
    }

    let tx = fixture.send(100_000_000).await.expect("the send succeeds");
    let (held_at, handle) = releaser.lock().take().expect("the lock was taken at the broadcast");
    handle.join().unwrap();

    assert!(held_at.elapsed() >= hold);
    assert_eq!(fixture.broadcasts(), 1);
    assert_eq!(
        fixture.recorded_spend(&tx),
        NOTE_VALUE,
        "the transaction is recorded as sent"
    );
    assert_eq!(unmined_records(&fixture), 1);
    assert_eq!(
        fixture.in_flight(),
        BTreeSet::from([*tx.txid().as_ref()]),
        "the record succeeded, so the spend is tracked"
    );
    let err = fixture
        .build(50_000_000)
        .await
        .expect_err("the only note is recorded as spent");
    assert!(
        matches!(err.get_inner(), GenTxError::BalanceLockedByUnconfirmedTransaction { available, .. } if *available == sat(0)),
        "{err:?}"
    );
}
