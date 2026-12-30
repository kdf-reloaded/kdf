//! The watcher jobs kept over a restart (CRD ch.09 §9.10B B12): native builds only.
//!
//! The jobs are KDF Reloaded's own, so they live in a SQLite file of their own, [`WATCHER_JOBS_FILE`], next to
//! `MM2.db` in the wallet's database directory, not in `MM2.db`: the `MM2.db` migration ledger stays at the
//! interchange state 15 and gets no Reloaded state (CRD ch.44 R44.9.5). The file has a lineage of its own: its layout
//! version is SQLite's `user_version`, [`WATCHER_JOBS_VERSION`] today, so a later layout can be migrated without
//! touching `MM2.db`.
//!
//! A row holds the job's key, the swap's identifier and coins, the payload with its templates (never a secret), the
//! furthest check the job passed, the job's end, the job's delay share (CRD ch.09 §9.10B, status note of 2026-12-27 on
//! the two deadlines), and, once known, when the job ended, its outcome as a kind only and the identifier of the
//! watcher's own claim or refund.
//!
//! Layout version 1 had no delay share. Opening a version-1 file adds the column in one transaction and raises the
//! version to 2; its rows keep no share (NULL) and run with no delay. The deadlines are not stored: a resumed job reads
//! them again. An older build refuses a version-2 file, as it refuses every newer layout.
//!
//! The RPC `watcher::jobs` lists the rows through [`list_stored_jobs`], which opens the file read-only and never
//! creates it.

use crate::mm2::lp_swap::swap_watcher::{JobKey, StoredCheck, StoredJob, StoredOutcome, UnreadableJob, WatcherStore,
                                        MAX_DELAY_SHARE};
use db_common::sqlite::rusqlite::types::FromSql;
use db_common::sqlite::rusqlite::{params, Connection, OptionalExtension, Result as SqlResult, Row};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// The file of the stored watcher jobs in the wallet's database directory, next to `MM2.db`.
pub(crate) const WATCHER_JOBS_FILE: &str = "RELOADED_WATCHER_JOBS.db";

/// The layout version of [`WATCHER_JOBS_FILE`], kept in SQLite's `user_version`. A new file has 0.
///
/// Every new check code, outcome code or column meaning raises the version, not only a new column or table. An older
/// build then refuses the whole file, as it refuses any newer layout, instead of reading a newer build's rows as
/// unreadable and ending them after a downgrade.
pub(crate) const WATCHER_JOBS_VERSION: i64 = 2;

/// The first layout version whose table the listing reads: the listed columns are the same in every version from it
/// on, so a file that the node has not opened since an upgrade still lists unchanged.
const OLDEST_LISTED_VERSION: i64 = 1;

/// The table of the stored watcher jobs, created when the file is opened and the table does not exist yet.
const CREATE_WATCHER_JOBS_TABLE: &str = "CREATE TABLE IF NOT EXISTS reloaded_watcher_jobs (
    fee_id BLOB NOT NULL,
    publisher BLOB NOT NULL,
    taker_payment_id BLOB NOT NULL,
    swap_id TEXT NOT NULL,
    taker_coin TEXT NOT NULL,
    maker_coin TEXT NOT NULL,
    payload BLOB NOT NULL,
    furthest_check INTEGER NOT NULL,
    job_end INTEGER NOT NULL,
    ended_at INTEGER,
    outcome INTEGER,
    own_tx_id BLOB,
    delay_share INTEGER,
    PRIMARY KEY (fee_id, publisher, taker_payment_id)
);";

/// The change of a version-1 table to version 2: the delay share, NULL in the rows already stored.
const ADD_DELAY_SHARE: &str = "ALTER TABLE reloaded_watcher_jobs ADD COLUMN delay_share INTEGER";

/// Whether the table of the stored watcher jobs exists.
const SELECT_TABLE: &str = "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'reloaded_watcher_jobs'";

const INSERT_JOB: &str =
    "INSERT INTO reloaded_watcher_jobs (fee_id, publisher, taker_payment_id, swap_id, taker_coin, \
                          maker_coin, payload, furthest_check, job_end, ended_at, outcome, own_tx_id, delay_share) \
                          VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)";

const UPDATE_CHECK: &str = "UPDATE reloaded_watcher_jobs SET furthest_check = ?4 WHERE fee_id = ?1 AND publisher = ?2 \
                            AND taker_payment_id = ?3";

const UPDATE_OWN_TX: &str = "UPDATE reloaded_watcher_jobs SET own_tx_id = ?4 WHERE fee_id = ?1 AND publisher = ?2 AND \
                             taker_payment_id = ?3";

const UPDATE_JOB_END: &str = "UPDATE reloaded_watcher_jobs SET job_end = ?4 WHERE fee_id = ?1 AND publisher = ?2 AND \
                              taker_payment_id = ?3";

/// The first recorded end is kept: a job's own end and the sweep's never overwrite each other.
const UPDATE_ENDED: &str = "UPDATE reloaded_watcher_jobs SET ended_at = ?4, outcome = ?5 WHERE fee_id = ?1 AND \
                            publisher = ?2 AND taker_payment_id = ?3 AND ended_at IS NULL";

const SELECT_BY_KEY: &str = "SELECT 1 FROM reloaded_watcher_jobs WHERE fee_id = ?1 AND publisher = ?2 AND \
                             taker_payment_id = ?3";

const SELECT_NOT_ENDED: &str = "SELECT fee_id, publisher, taker_payment_id, swap_id, taker_coin, maker_coin, payload, \
                                furthest_check, job_end, ended_at, outcome, own_tx_id, delay_share FROM \
                                reloaded_watcher_jobs WHERE ended_at IS NULL";

const DELETE_ENDED_BEFORE: &str = "DELETE FROM reloaded_watcher_jobs WHERE ended_at IS NOT NULL AND ended_at < ?1";

/// The number of stored jobs the listing shows: every job with `?1` true, else the jobs not ended.
const COUNT_LISTED: &str = "SELECT COUNT(*) FROM reloaded_watcher_jobs WHERE ?1 OR ended_at IS NULL";

/// One page of the listing, with the filter of [`COUNT_LISTED`]: the jobs not ended first, latest job end first; then
/// the ended jobs, latest end first; the key breaks ties, so that the pages are stable. `?2` rows from row `?3`.
const SELECT_LISTED: &str = "SELECT swap_id, taker_coin, maker_coin, furthest_check, job_end, ended_at, outcome, \
                             own_tx_id FROM reloaded_watcher_jobs WHERE ?1 OR ended_at IS NULL ORDER BY ended_at IS \
                             NOT NULL, CASE WHEN ended_at IS NULL THEN job_end ELSE ended_at END DESC, fee_id, \
                             publisher, taker_payment_id LIMIT ?2 OFFSET ?3";

/// How long a read of the listing waits for a write of the node's store to finish.
const LISTING_BUSY_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Creates the table of the stored watcher jobs when it does not exist.
///
/// # Errors
///
/// The SQLite error of the statement.
fn create_table(conn: &Connection) -> SqlResult<()> { conn.execute(CREATE_WATCHER_JOBS_TABLE, []).map(|_| ()) }

/// The layout version of the file of `conn`.
fn layout_version(conn: &Connection) -> SqlResult<i64> { conn.query_row("PRAGMA user_version", [], |row| row.get(0)) }

/// Brings the file of `conn` to the layout [`WATCHER_JOBS_VERSION`]: a new file (version 0) gets the table and the
/// version in one transaction; a version-1 file gets the column of the delay share and the version in one transaction
/// (or the table, if it is missing); a file at the version gets the table if it is missing.
///
/// # Errors
///
/// The SQLite error, or the version of a file whose layout is newer than this build's.
fn prepare(conn: &mut Connection) -> Result<(), String> {
    match layout_version(conn).map_err(|e| e.to_string())? {
        0 => {
            let tx = conn.transaction().map_err(|e| e.to_string())?;
            create_table(&tx).map_err(|e| e.to_string())?;
            tx.pragma_update(None, "user_version", WATCHER_JOBS_VERSION)
                .map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())
        },
        1 => {
            let tx = conn.transaction().map_err(|e| e.to_string())?;
            let has_table = tx
                .query_row(SELECT_TABLE, [], |_| Ok(()))
                .optional()
                .map_err(|e| e.to_string())?
                .is_some();
            match has_table {
                true => tx.execute(ADD_DELAY_SHARE, []).map(|_| ()),
                false => create_table(&tx),
            }
            .map_err(|e| e.to_string())?;
            tx.pragma_update(None, "user_version", WATCHER_JOBS_VERSION)
                .map_err(|e| e.to_string())?;
            tx.commit().map_err(|e| e.to_string())
        },
        WATCHER_JOBS_VERSION => create_table(conn).map_err(|e| e.to_string()),
        newer => Err(format!(
            "the file has layout version {newer}; this build knows version {WATCHER_JOBS_VERSION}"
        )),
    }
}

/// Opens [`WATCHER_JOBS_FILE`] in the wallet's database directory `dbdir`, creating it when it does not exist, and
/// prepares its layout.
///
/// # Errors
///
/// The reason the file cannot be opened or prepared.
pub(crate) fn open_store(dbdir: &Path) -> Result<SqliteWatcherStore, String> {
    let path = dbdir.join(WATCHER_JOBS_FILE);
    let mut conn = Connection::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    prepare(&mut conn).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(SqliteWatcherStore::new(Arc::new(Mutex::new(conn))))
}

/// A time in seconds as SQLite's integer; a value past `i64::MAX` is refused.
fn secs(value: u64) -> SqlResult<i64> {
    i64::try_from(value).map_err(|e| db_common::sqlite::rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

/// Inserts `job`.
///
/// # Errors
///
/// The SQLite error, among them a row with the same key.
pub(crate) fn insert(conn: &Connection, job: &StoredJob) -> SqlResult<()> {
    let (fee_id, publisher, payment_id) = &job.key;
    conn.execute(INSERT_JOB, params![
        fee_id,
        publisher,
        payment_id,
        job.swap_id.to_string(),
        job.taker_coin,
        job.maker_coin,
        job.payload,
        job.check.code(),
        secs(job.job_end)?,
        job.ended.map(|(at, _)| secs(at)).transpose()?,
        job.ended.map(|(_, outcome)| outcome.code()),
        job.own_tx_id,
        job.delay_share,
    ])
    .map(|_| ())
}

/// Sets the furthest check of the job of `key`.
///
/// # Errors
///
/// The SQLite error.
pub(crate) fn set_check(conn: &Connection, key: &JobKey, check: StoredCheck) -> SqlResult<()> {
    conn.execute(UPDATE_CHECK, params![key.0, key.1, key.2, check.code()])
        .map(|_| ())
}

/// Sets the identifier of the watcher's own claim or refund of the job of `key`.
///
/// # Errors
///
/// The SQLite error.
pub(crate) fn set_own_tx(conn: &Connection, key: &JobKey, tx_id: &[u8]) -> SqlResult<()> {
    conn.execute(UPDATE_OWN_TX, params![key.0, key.1, key.2, tx_id])
        .map(|_| ())
}

/// Sets the job's end (B9) of the job of `key`.
///
/// # Errors
///
/// The SQLite error.
pub(crate) fn set_job_end(conn: &Connection, key: &JobKey, job_end: u64) -> SqlResult<()> {
    conn.execute(UPDATE_JOB_END, params![key.0, key.1, key.2, secs(job_end)?])
        .map(|_| ())
}

/// Sets the end and the outcome of the job of `key`, unless it has ended already.
///
/// # Errors
///
/// The SQLite error.
pub(crate) fn set_ended(conn: &Connection, key: &JobKey, ended_at: u64, outcome: StoredOutcome) -> SqlResult<()> {
    conn.execute(UPDATE_ENDED, params![
        key.0,
        key.1,
        key.2,
        secs(ended_at)?,
        outcome.code()
    ])
    .map(|_| ())
}

/// Whether a job of `key` is stored.
///
/// # Errors
///
/// The SQLite error.
pub(crate) fn contains(conn: &Connection, key: &JobKey) -> SqlResult<bool> {
    conn.query_row(SELECT_BY_KEY, params![key.0, key.1, key.2], |_| Ok(()))
        .optional()
        .map(|found| found.is_some())
}

/// A value of a row that this build does not write.
fn unreadable(column: usize, what: &str) -> db_common::sqlite::rusqlite::Error {
    db_common::sqlite::rusqlite::Error::FromSqlConversionFailure(
        column,
        db_common::sqlite::rusqlite::types::Type::Integer,
        format!("not a stored watcher job's {what}").into(),
    )
}

fn non_negative(column: usize, value: i64) -> SqlResult<u64> {
    u64::try_from(value).map_err(|_| unreadable(column, "time"))
}

fn key_from_row(row: &Row<'_>) -> SqlResult<JobKey> { Ok((row.get(0)?, row.get(1)?, row.get(2)?)) }

fn job_from_row(row: &Row<'_>) -> SqlResult<StoredJob> {
    let swap_id: String = row.get(3)?;
    let swap_id = Uuid::parse_str(&swap_id).map_err(|_| unreadable(3, "swap identifier"))?;
    let check: i64 = row.get(7)?;
    let check = StoredCheck::from_code(check).ok_or_else(|| unreadable(7, "check"))?;
    let ended_at: Option<i64> = row.get(9)?;
    let outcome: Option<i64> = row.get(10)?;
    let ended = match (ended_at, outcome) {
        (None, _) => None,
        (Some(at), Some(outcome)) => Some((
            non_negative(9, at)?,
            StoredOutcome::from_code(outcome).ok_or_else(|| unreadable(10, "outcome"))?,
        )),
        (Some(_), None) => return Err(unreadable(10, "outcome")),
    };
    let delay_share: Option<i64> = row.get(12)?;
    let delay_share = delay_share
        .map(|share| {
            u16::try_from(share)
                .ok()
                .filter(|share| *share <= MAX_DELAY_SHARE)
                .ok_or_else(|| unreadable(12, "delay share"))
        })
        .transpose()?;
    Ok(StoredJob {
        key: key_from_row(row)?,
        swap_id,
        taker_coin: row.get(4)?,
        maker_coin: row.get(5)?,
        payload: row.get(6)?,
        check,
        job_end: non_negative(8, row.get(8)?)?,
        ended,
        own_tx_id: row.get(11)?,
        delay_share,
    })
}

/// The stored jobs that have not ended, each read on its own: a row with a value this build does not write is given
/// as an [`UnreadableJob`], with its key when the key itself reads, and the other rows are still read.
///
/// # Errors
///
/// The SQLite error of the statement or of a step through the rows.
pub(crate) fn not_ended(conn: &Connection) -> SqlResult<Vec<Result<StoredJob, UnreadableJob>>> {
    let mut stmt = conn.prepare(SELECT_NOT_ENDED)?;
    let mut rows = stmt.query([])?;
    let mut jobs = Vec::new();
    while let Some(row) = rows.next()? {
        jobs.push(job_from_row(row).map_err(|e| UnreadableJob {
            key: key_from_row(row).ok(),
            reason: e.to_string(),
        }));
    }
    Ok(jobs)
}

/// Deletes the jobs that ended before `before`; returns how many.
///
/// # Errors
///
/// The SQLite error.
pub(crate) fn delete_ended_before(conn: &Connection, before: u64) -> SqlResult<usize> {
    // A cut beyond SQLite's integers deletes every ended job.
    let before = i64::try_from(before).unwrap_or(i64::MAX);
    conn.execute(DELETE_ENDED_BEFORE, params![before])
}

// ── The listing of the stored jobs (RPC `watcher::jobs`) ─────────────

/// How far a listed job got.
pub(crate) enum ListedProgress {
    /// The job has not ended; the furthest check it passed.
    Running(StoredCheck),
    /// The job ended at `at`, in seconds since the epoch, with `outcome`.
    Ended { at: u64, outcome: StoredOutcome },
}

/// A stored job as the listing shows it: no key, no payload and no template, which stay internal.
pub(crate) struct ListedJob {
    pub(crate) swap_id: Uuid,
    pub(crate) taker_coin: String,
    pub(crate) maker_coin: String,
    pub(crate) progress: ListedProgress,
    /// The job's end (B9), in seconds since the epoch.
    pub(crate) job_end: u64,
    /// The identifier of the watcher's own claim or refund, as stored.
    pub(crate) own_tx_id: Option<Vec<u8>>,
}

/// The rows of a page that this build cannot show: how many, and the name of the column that stopped the reading of
/// each. No value of a row is kept.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct SkippedRows {
    pub(crate) count: usize,
    pub(crate) columns: BTreeSet<&'static str>,
}

/// One page of the listing, the number of jobs that pass its filter, and the rows of the page that were skipped.
pub(crate) struct ListedPage {
    pub(crate) total: u64,
    pub(crate) jobs: Vec<ListedJob>,
    pub(crate) skipped: SkippedRows,
}

/// Why the listing cannot be read. No reason carries a value of the file.
#[derive(Debug, PartialEq)]
pub(crate) enum ListingError {
    /// The file has a layout newer than this build's.
    NewerLayout(i64),
    /// The file exists and cannot be opened or read.
    Read(String),
}

/// A plain reason for the SQLite error `e`: the error code without SQLite's message, which can quote SQL text, or the
/// column of a value this build does not write, never the value.
fn plain_reason(e: &db_common::sqlite::rusqlite::Error) -> String {
    use db_common::sqlite::rusqlite::Error;

    match e {
        Error::SqliteFailure(code, _) => code.to_string(),
        Error::InvalidColumnType(..) | Error::FromSqlConversionFailure(..) => e.to_string(),
        _ => "an unexpected SQLite error".to_owned(),
    }
}

/// The value of the column `name` of a row of [`SELECT_LISTED`], or `name` when the value is not of the column's type.
fn listed_column<T: FromSql>(row: &Row<'_>, name: &'static str) -> Result<T, &'static str> {
    row.get(name).map_err(|_| name)
}

/// The time in the column `name` of a row of [`SELECT_LISTED`], or `name` when it is not a time.
fn listed_time(row: &Row<'_>, name: &'static str) -> Result<u64, &'static str> {
    let time: i64 = listed_column(row, name)?;
    u64::try_from(time).map_err(|_| name)
}

/// A row of [`SELECT_LISTED`] as the listing shows it, or the name of the first column that this build cannot show.
/// A job whose end is stored has ended, so its check is not read: its state does not depend on that column.
fn listed_job_from_row(row: &Row<'_>) -> Result<ListedJob, &'static str> {
    let swap_id: String = listed_column(row, "swap_id")?;
    let swap_id = Uuid::parse_str(&swap_id).map_err(|_| "swap_id")?;
    let progress = match listed_column::<Option<i64>>(row, "ended_at")? {
        None => {
            let check = listed_column(row, "furthest_check")?;
            ListedProgress::Running(StoredCheck::from_code(check).ok_or("furthest_check")?)
        },
        Some(at) => {
            let at = u64::try_from(at).map_err(|_| "ended_at")?;
            let outcome = listed_column::<Option<i64>>(row, "outcome")?
                .and_then(StoredOutcome::from_code)
                .ok_or("outcome")?;
            ListedProgress::Ended { at, outcome }
        },
    };
    Ok(ListedJob {
        swap_id,
        taker_coin: listed_column(row, "taker_coin")?,
        maker_coin: listed_column(row, "maker_coin")?,
        progress,
        job_end: listed_time(row, "job_end")?,
        own_tx_id: listed_column(row, "own_tx_id")?,
    })
}

/// Reads one page of the listing from the open file `conn`: `limit` jobs after the first `offset`, every job with
/// `include_ended`, else the jobs not ended, and the number of jobs that pass that filter. The count and the page are
/// read in one transaction, so that they agree. A file with layout version 0 was never prepared and holds no job; a
/// file from [`OLDEST_LISTED_VERSION`] up to this build's version is read as it is.
///
/// A row of the page that this build cannot show is skipped and noted in [`ListedPage::skipped`]; it still counts in
/// the total, which is read without reading the rows. A failure of a statement fails the whole read.
fn read_listing(
    conn: &mut Connection,
    include_ended: bool,
    limit: i64,
    offset: i64,
) -> Result<ListedPage, ListingError> {
    let read = |e: db_common::sqlite::rusqlite::Error| ListingError::Read(plain_reason(&e));
    let tx = conn.transaction().map_err(read)?;
    match layout_version(&tx).map_err(read)? {
        0 => {
            return Ok(ListedPage {
                total: 0,
                jobs: Vec::new(),
                skipped: SkippedRows::default(),
            })
        },
        OLDEST_LISTED_VERSION..=WATCHER_JOBS_VERSION => (),
        newer if newer > WATCHER_JOBS_VERSION => return Err(ListingError::NewerLayout(newer)),
        _ => {
            return Err(ListingError::Read(
                "the file has a layout version this build does not write".to_owned(),
            ))
        },
    }
    let total: i64 = tx
        .query_row(COUNT_LISTED, params![include_ended], |row| row.get(0))
        .map_err(read)?;
    let total = u64::try_from(total).map_err(|_| ListingError::Read("a negative count of jobs".to_owned()))?;
    let mut jobs = Vec::new();
    let mut skipped = SkippedRows::default();
    if limit > 0 {
        let mut stmt = tx.prepare(SELECT_LISTED).map_err(read)?;
        let mut rows = stmt.query(params![include_ended, limit, offset]).map_err(read)?;
        while let Some(row) = rows.next().map_err(read)? {
            match listed_job_from_row(row) {
                Ok(job) => jobs.push(job),
                Err(column) => {
                    skipped.count += 1;
                    skipped.columns.insert(column);
                },
            }
        }
    }
    Ok(ListedPage { total, jobs, skipped })
}

/// Reads one page of the stored jobs from [`WATCHER_JOBS_FILE`] in the wallet's database directory `dbdir`, as
/// [`read_listing`] describes, without creating the file: a missing file is an empty listing, and an existing file is
/// opened read-only, with no change of its layout. A node that never was a watcher never gets the file this way.
///
/// # Errors
///
/// [`ListingError::NewerLayout`] for a file whose layout is newer than this build's; [`ListingError::Read`] when the
/// file exists and cannot be opened or read.
pub(crate) fn list_stored_jobs(
    dbdir: &Path,
    include_ended: bool,
    limit: i64,
    offset: i64,
) -> Result<ListedPage, ListingError> {
    use db_common::sqlite::rusqlite::OpenFlags;

    let path = dbdir.join(WATCHER_JOBS_FILE);
    let exists = path
        .try_exists()
        .map_err(|_| ListingError::Read("the file cannot be looked up".to_owned()))?;
    if !exists {
        return Ok(ListedPage {
            total: 0,
            jobs: Vec::new(),
            skipped: SkippedRows::default(),
        });
    }
    let read = |e: db_common::sqlite::rusqlite::Error| ListingError::Read(plain_reason(&e));
    let mut conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(read)?;
    conn.busy_timeout(LISTING_BUSY_WAIT).map_err(read)?;
    read_listing(&mut conn, include_ended, limit, offset)
}

/// The node's store of the watcher jobs: the table above on the connection to [`WATCHER_JOBS_FILE`].
pub(crate) struct SqliteWatcherStore {
    conn: Arc<Mutex<Connection>>,
}

impl SqliteWatcherStore {
    pub(crate) fn new(conn: Arc<Mutex<Connection>>) -> SqliteWatcherStore { SqliteWatcherStore { conn } }

    fn with_conn<T>(&self, run: impl FnOnce(&Connection) -> SqlResult<T>) -> Result<T, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "the connection to the stored watcher jobs is poisoned".to_owned())?;
        run(&conn).map_err(|e| e.to_string())
    }
}

impl WatcherStore for SqliteWatcherStore {
    fn insert(&self, job: &StoredJob) -> Result<(), String> { self.with_conn(|conn| insert(conn, job)) }

    fn set_check(&self, key: &JobKey, check: StoredCheck) -> Result<(), String> {
        self.with_conn(|conn| set_check(conn, key, check))
    }

    fn set_own_tx(&self, key: &JobKey, tx_id: &[u8]) -> Result<(), String> {
        self.with_conn(|conn| set_own_tx(conn, key, tx_id))
    }

    fn set_job_end(&self, key: &JobKey, job_end: u64) -> Result<(), String> {
        self.with_conn(|conn| set_job_end(conn, key, job_end))
    }

    fn set_ended(&self, key: &JobKey, ended_at: u64, outcome: StoredOutcome) -> Result<(), String> {
        self.with_conn(|conn| set_ended(conn, key, ended_at, outcome))
    }

    fn contains(&self, key: &JobKey) -> Result<bool, String> { self.with_conn(|conn| contains(conn, key)) }

    fn not_ended(&self) -> Result<Vec<Result<StoredJob, UnreadableJob>>, String> { self.with_conn(not_ended) }

    fn delete_ended_before(&self, before: u64) -> Result<usize, String> {
        self.with_conn(|conn| delete_ended_before(conn, before))
    }
}

/// A new, empty wallet database directory for a test in the system's temporary directory. It is removed with
/// everything in it when the guard is dropped, also when the test fails.
#[cfg(test)]
pub(crate) struct TestWalletDir(std::path::PathBuf);

#[cfg(test)]
impl TestWalletDir {
    pub(crate) fn new(tag: &str) -> TestWalletDir {
        use std::sync::atomic::{AtomicU32, Ordering};

        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "kdf-watcher-jobs-{}-{}-{}",
            tag,
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        TestWalletDir(dir)
    }

    pub(crate) fn path(&self) -> &Path { &self.0 }
}

#[cfg(test)]
impl Drop for TestWalletDir {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A connection to a new file of the stored watcher jobs in `dir`, prepared as the node opens it.
    fn conn(dir: &TestWalletDir) -> Connection {
        let mut conn = Connection::open(dir.path().join(WATCHER_JOBS_FILE)).unwrap();
        prepare(&mut conn).unwrap();
        conn
    }

    fn readable(rows: Vec<Result<StoredJob, UnreadableJob>>) -> Vec<StoredJob> {
        rows.into_iter().map(|row| row.ok().expect("every row reads")).collect()
    }

    fn key(n: u8) -> JobKey { (vec![n; 32], vec![2; 33], vec![n.wrapping_add(1); 32]) }

    fn job(n: u8) -> StoredJob {
        StoredJob {
            key: key(n),
            swap_id: Uuid::from_bytes([n; 16]),
            taker_coin: "RIN".to_owned(),
            maker_coin: "LTC".to_owned(),
            payload: vec![0x90, n, 0x17],
            check: StoredCheck::Fee,
            job_end: 1_700_000_000 + u64::from(n),
            ended: None,
            own_tx_id: None,
            delay_share: Some(u16::from(n) * 50),
        }
    }

    fn only_not_ended(conn: &Connection) -> StoredJob {
        let mut rows = readable(not_ended(conn).unwrap());
        assert_eq!(rows.len(), 1, "one job not ended");
        rows.remove(0)
    }

    /// The insert, the three updates, the key lookup, the read of the jobs not ended and the deletion, as SQL.
    #[test]
    fn the_statements_write_read_and_delete_a_stored_job() {
        let dir = TestWalletDir::new("statements");
        let conn = conn(&dir);
        assert!(!contains(&conn, &key(1)).unwrap());
        insert(&conn, &job(1)).unwrap();
        assert!(contains(&conn, &key(1)).unwrap());
        assert!(!contains(&conn, &key(2)).unwrap(), "another key");
        assert!(insert(&conn, &job(1)).is_err(), "one row per key");
        assert!(only_not_ended(&conn) == job(1), "the row as inserted");

        set_check(&conn, &key(1), StoredCheck::Payment).unwrap();
        set_own_tx(&conn, &key(1), &[0xab; 32]).unwrap();
        let mut expected = job(1);
        expected.check = StoredCheck::Payment;
        expected.own_tx_id = Some(vec![0xab; 32]);
        assert!(
            only_not_ended(&conn) == expected,
            "the check and the watcher's transaction"
        );

        insert(&conn, &job(2)).unwrap();
        set_ended(&conn, &key(1), 1_800_000_000, StoredOutcome::RefundedByWatcher).unwrap();
        assert!(
            only_not_ended(&conn) == job(2),
            "the ended job is not read as not ended"
        );
        // The first recorded end is kept.
        set_ended(&conn, &key(1), 1_800_000_500, StoredOutcome::StoppedOnError).unwrap();
        let (ended_at, outcome): (i64, i64) = conn
            .query_row(
                "SELECT ended_at, outcome FROM reloaded_watcher_jobs WHERE swap_id = ?1",
                [Uuid::from_bytes([1; 16]).to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (ended_at, outcome),
            (1_800_000_000, StoredOutcome::RefundedByWatcher.code())
        );

        assert_eq!(
            delete_ended_before(&conn, 1_800_000_000).unwrap(),
            0,
            "not before its end"
        );
        assert_eq!(delete_ended_before(&conn, 1_800_000_001).unwrap(), 1);
        assert!(!contains(&conn, &key(1)).unwrap());
        assert!(contains(&conn, &key(2)).unwrap(), "a job not ended is never deleted");
        assert_eq!(delete_ended_before(&conn, u64::MAX).unwrap(), 0);
    }

    /// The node's store runs the same statements through its connection to the file.
    #[test]
    fn the_node_store_uses_the_connection() {
        let dir = TestWalletDir::new("node-store");
        let store = open_store(dir.path()).unwrap();
        store.insert(&job(3)).unwrap();
        assert!(store.contains(&key(3)).unwrap());
        store.set_check(&key(3), StoredCheck::Payment).unwrap();
        store.set_own_tx(&key(3), &[1; 32]).unwrap();
        store.set_ended(&key(3), 5, StoredOutcome::ClaimedByWatcher).unwrap();
        assert!(store.not_ended().unwrap().is_empty());
        assert_eq!(store.delete_ended_before(6).unwrap(), 1);
        assert!(!store.contains(&key(3)).unwrap());
    }

    /// A row with a value this build does not write is given as unreadable, with its key, and is never read as some
    /// other job; the rows around it are still read.
    #[test]
    fn an_unreadable_row_does_not_stop_the_read_of_the_others() {
        let dir = TestWalletDir::new("unreadable");
        let conn = conn(&dir);
        for n in 4..=7 {
            insert(&conn, &job(n)).unwrap();
        }
        conn.execute(
            "UPDATE reloaded_watcher_jobs SET furthest_check = 9 WHERE swap_id = ?1",
            [Uuid::from_bytes([5; 16]).to_string()],
        )
        .unwrap();
        conn.execute(
            "UPDATE reloaded_watcher_jobs SET swap_id = 'not-a-swap-id' WHERE swap_id = ?1",
            [Uuid::from_bytes([6; 16]).to_string()],
        )
        .unwrap();
        let rows = not_ended(&conn).unwrap();
        assert_eq!(rows.len(), 4);
        let good: Vec<_> = rows.iter().filter_map(|row| row.as_ref().ok()).collect();
        assert!(good == [&job(4), &job(7)], "the good rows");
        let bad: Vec<_> = rows.iter().filter_map(|row| row.as_ref().err()).collect();
        assert!(
            bad.iter().map(|bad| bad.key.clone()).collect::<Vec<_>>() == [Some(key(5)), Some(key(6))],
            "the keys of the unreadable rows"
        );
        // An unreadable row is ended by its key.
        set_ended(&conn, &key(5), 9, StoredOutcome::StoppedOnError).unwrap();
        assert_eq!(not_ended(&conn).unwrap().len(), 3);
    }

    /// A new file gets the table and the layout version 2; the next opening reuses the file and its rows.
    #[test]
    fn a_new_file_gets_the_table_and_its_layout_version_and_is_reused() {
        let dir = TestWalletDir::new("reuse");
        let store = open_store(dir.path()).unwrap();
        store.insert(&job(8)).unwrap();
        drop(store);
        let conn = Connection::open(dir.path().join(WATCHER_JOBS_FILE)).unwrap();
        assert_eq!(layout_version(&conn).unwrap(), WATCHER_JOBS_VERSION);
        drop(conn);
        let store = open_store(dir.path()).unwrap();
        let rows = readable(store.not_ended().unwrap());
        assert!(rows == [job(8)], "the row is kept");
    }

    /// The table of layout version 1, without the delay share.
    const VERSION_1_TABLE: &str = "CREATE TABLE reloaded_watcher_jobs (
        fee_id BLOB NOT NULL,
        publisher BLOB NOT NULL,
        taker_payment_id BLOB NOT NULL,
        swap_id TEXT NOT NULL,
        taker_coin TEXT NOT NULL,
        maker_coin TEXT NOT NULL,
        payload BLOB NOT NULL,
        furthest_check INTEGER NOT NULL,
        job_end INTEGER NOT NULL,
        ended_at INTEGER,
        outcome INTEGER,
        own_tx_id BLOB,
        PRIMARY KEY (fee_id, publisher, taker_payment_id)
    );";

    /// A file of layout version 1 in `dir` with one job not ended (job 9) and one ended (job 10), as a build before
    /// the delay share wrote them.
    fn version_1_file(dir: &TestWalletDir) {
        let conn = Connection::open(dir.path().join(WATCHER_JOBS_FILE)).unwrap();
        conn.execute(VERSION_1_TABLE, []).unwrap();
        for (n, ended) in [
            (9u8, None),
            (10, Some((1_800_000_000i64, StoredOutcome::ClaimedByWatcher.code()))),
        ] {
            let job = job(n);
            conn.execute(
                "INSERT INTO reloaded_watcher_jobs (fee_id, publisher, taker_payment_id, swap_id, taker_coin, \
                 maker_coin, payload, furthest_check, job_end, ended_at, outcome, own_tx_id) VALUES (?1, ?2, ?3, ?4, \
                 ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL)",
                params![
                    job.key.0,
                    job.key.1,
                    job.key.2,
                    job.swap_id.to_string(),
                    job.taker_coin,
                    job.maker_coin,
                    job.payload,
                    job.check.code(),
                    job.job_end as i64,
                    ended.map(|(at, _)| at),
                    ended.map(|(_, outcome)| outcome),
                ],
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", 1).unwrap();
    }

    /// (e13) A new file has the column of the delay share; a stored share is read back as written.
    #[test]
    fn e13_a_new_file_has_the_delay_share_and_reads_it_back() {
        let dir = TestWalletDir::new("share-new");
        let conn = conn(&dir);
        assert_eq!(layout_version(&conn).unwrap(), 2);
        let mut with_share = job(11);
        with_share.delay_share = Some(MAX_DELAY_SHARE);
        insert(&conn, &with_share).unwrap();
        assert!(only_not_ended(&conn) == with_share);
        let mut without = job(12);
        without.delay_share = None;
        insert(&conn, &without).unwrap();
        let rows = readable(not_ended(&conn).unwrap());
        assert!(
            rows.contains(&with_share) && rows.contains(&without),
            "NULL reads as no share"
        );
    }

    /// (e13) A file of layout version 1 is brought to version 2 when the node opens it: both rows are kept, the job not
    /// ended reads with no share, and the ended one stays ended. The listing reads the file before and after.
    #[test]
    fn e13_a_version_1_file_is_upgraded_with_its_rows_kept_and_no_share() {
        let dir = TestWalletDir::new("share-upgrade");
        version_1_file(&dir);
        let listed = list_stored_jobs(dir.path(), true, 10, 0).unwrap();
        assert_eq!(
            (listed.total, listed.jobs.len(), listed.skipped.count),
            (2, 2, 0),
            "before the upgrade"
        );

        let store = open_store(dir.path()).unwrap();
        let mut expected = job(9);
        expected.delay_share = None;
        let rows = readable(store.not_ended().unwrap());
        assert!(rows == [expected], "the job not ended, with no share");
        assert!(store.contains(&key(10)).unwrap(), "the ended job is kept");
        drop(store);
        let conn = Connection::open(dir.path().join(WATCHER_JOBS_FILE)).unwrap();
        assert_eq!(layout_version(&conn).unwrap(), WATCHER_JOBS_VERSION);
        let ended: (i64, i64) = conn
            .query_row(
                "SELECT ended_at, outcome FROM reloaded_watcher_jobs WHERE swap_id = ?1",
                [Uuid::from_bytes([10; 16]).to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(ended, (1_800_000_000, StoredOutcome::ClaimedByWatcher.code()));
        drop(conn);
        let listed = list_stored_jobs(dir.path(), true, 10, 0).unwrap();
        assert_eq!(
            (listed.total, listed.jobs.len(), listed.skipped.count),
            (2, 2, 0),
            "after the upgrade"
        );

        // The upgraded file is opened again as it is, and takes new rows with a share.
        let store = open_store(dir.path()).unwrap();
        store.insert(&job(13)).unwrap();
        assert_eq!(readable(store.not_ended().unwrap()).len(), 2);
    }

    /// (e13) A version-1 file without the table gets the table of version 2.
    #[test]
    fn e13_a_version_1_file_without_the_table_gets_the_new_table() {
        let dir = TestWalletDir::new("share-no-table");
        let conn = Connection::open(dir.path().join(WATCHER_JOBS_FILE)).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        drop(conn);
        let store = open_store(dir.path()).unwrap();
        store.insert(&job(14)).unwrap();
        assert!(readable(store.not_ended().unwrap()) == [job(14)]);
    }

    /// (e13) A share above 1000 or below 0 is a value this build does not write: the row is unreadable, with its key,
    /// and is ended by its key.
    #[test]
    fn e13_a_share_out_of_range_makes_the_row_unreadable() {
        let dir = TestWalletDir::new("share-range");
        let conn = conn(&dir);
        for n in 15..=17 {
            insert(&conn, &job(n)).unwrap();
        }
        for (n, share) in [(15u8, 1001i64), (16, -1)] {
            conn.execute(
                "UPDATE reloaded_watcher_jobs SET delay_share = ?1 WHERE swap_id = ?2",
                params![share, Uuid::from_bytes([n; 16]).to_string()],
            )
            .unwrap();
        }
        let rows = not_ended(&conn).unwrap();
        let good: Vec<_> = rows.iter().filter_map(|row| row.as_ref().ok()).collect();
        assert!(good == [&job(17)], "the good row");
        let bad: Vec<_> = rows.iter().filter_map(|row| row.as_ref().err()).collect();
        assert!(
            bad.iter().map(|bad| bad.key.clone()).collect::<Vec<_>>() == [Some(key(15)), Some(key(16))],
            "the keys of the unreadable rows"
        );
        set_ended(&conn, &key(15), 9, StoredOutcome::StoppedOnError).unwrap();
        set_ended(&conn, &key(16), 9, StoredOutcome::StoppedOnError).unwrap();
        assert!(readable(not_ended(&conn).unwrap()) == [job(17)]);
    }

    /// A file whose layout is newer than this build's is not opened, and is left as it is.
    #[test]
    fn a_file_with_a_newer_layout_is_not_opened() {
        let dir = TestWalletDir::new("newer");
        let conn = Connection::open(dir.path().join(WATCHER_JOBS_FILE)).unwrap();
        conn.pragma_update(None, "user_version", WATCHER_JOBS_VERSION + 1)
            .unwrap();
        drop(conn);
        assert!(open_store(dir.path()).is_err());
        let conn = Connection::open(dir.path().join(WATCHER_JOBS_FILE)).unwrap();
        assert_eq!(layout_version(&conn).unwrap(), WATCHER_JOBS_VERSION + 1);
    }
}
