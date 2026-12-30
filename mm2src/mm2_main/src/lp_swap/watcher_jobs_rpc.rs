//! The RPC `watcher::jobs` (mmrpc 2.0, native builds only): a paged listing of the watcher jobs kept over a restart
//! (CRD ch.09 §9.10B B12; plan `v1-taker-watchers`, PR 5).
//!
//! Each job is shown by its swap id, its coins, its state, its end, how it ended and the identifier of the watcher's
//! own claim or refund. Nothing else of the stored row is shown: no payload, no template, no key (the publishing key
//! neither), and no fee or payment identifier, which form the row's key and stay internal.
//!
//! The listing reads the file of the stored jobs read-only and never creates it, so it works on any node: a node that
//! never was a watcher has no file and gets an empty listing, and a node that was a watcher in an earlier run still
//! lists its rows with `is_watcher` off.
//!
//! A stored row that this build cannot show is skipped, not an error: the call lists the other rows and logs one
//! warning with the number of skipped rows and the names of the failing columns. The state of an ended job does not
//! depend on its check, so a check this build does not know does not hide an ended job.

use crate::mm2::database::watcher_jobs::{list_stored_jobs, ListedJob, ListedProgress, ListingError, SkippedRows,
                                         WATCHER_JOBS_VERSION};
use crate::mm2::lp_swap::swap_watcher::{StoredCheck, StoredOutcome};
use common::log::warn;
use common::{async_blocking, HttpStatusCode};
use derive_more::Display;
use http::StatusCode;
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use std::num::NonZeroUsize;
use std::path::Path;
use uuid::Uuid;

/// The number of jobs per page without `limit`.
const DEFAULT_LIMIT: usize = 50;

/// The largest `limit` the listing takes.
const MAX_LIMIT: usize = 500;

const fn default_limit() -> usize { DEFAULT_LIMIT }

/// The request of `watcher::jobs`. Every field is optional.
#[derive(Deserialize)]
pub(crate) struct WatcherJobsRequest {
    /// The number of jobs per page, at most [`MAX_LIMIT`]. A 0 gives the count of the jobs and no job, as the other
    /// paged v2 lists do.
    #[serde(default = "default_limit")]
    limit: usize,
    /// The page, counted from 1; a 0 is refused when the request is parsed, as in the other paged v2 lists.
    #[serde(default = "common::one")]
    page_number: NonZeroUsize,
    /// With `false`, only the jobs whose end is not stored are listed.
    #[serde(default = "common::true_f")]
    include_ended: bool,
}

/// The furthest point a listed job reached.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum JobState {
    /// The fee check passed.
    FeeChecked,
    /// The payment check passed.
    PaymentChecked,
    /// The job ended.
    Ended,
}

/// How a listed job ended.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum JobOutcome {
    ClaimedByWatcher,
    RefundedByWatcher,
    ClaimedByTaker,
    RefundedByTaker,
    StoppedOnError,
}

impl From<StoredOutcome> for JobOutcome {
    fn from(outcome: StoredOutcome) -> JobOutcome {
        match outcome {
            StoredOutcome::ClaimedByWatcher => JobOutcome::ClaimedByWatcher,
            StoredOutcome::RefundedByWatcher => JobOutcome::RefundedByWatcher,
            StoredOutcome::ClaimedByTaker => JobOutcome::ClaimedByTaker,
            StoredOutcome::RefundedByTaker => JobOutcome::RefundedByTaker,
            StoredOutcome::StoppedOnError => JobOutcome::StoppedOnError,
        }
    }
}

/// One job of the listing.
#[derive(Serialize)]
struct WatcherJobView {
    /// The swap id.
    uuid: Uuid,
    taker_coin: String,
    maker_coin: String,
    state: JobState,
    /// The job's end limit (B9), in seconds since the epoch.
    job_end: u64,
    /// When the job ended, in seconds since the epoch; `null` while it runs.
    ended_at: Option<u64>,
    /// How the job ended; `null` while it runs.
    outcome: Option<JobOutcome>,
    /// The identifier of the watcher's own claim or refund, or `null`. The stored bytes are the coin's displayed
    /// transaction id already, so they are written as lowercase hex as stored, with no `0x`, and no coin is needed.
    own_tx_hash: Option<String>,
}

impl From<ListedJob> for WatcherJobView {
    fn from(job: ListedJob) -> WatcherJobView {
        let (state, ended_at, outcome) = match job.progress {
            ListedProgress::Running(StoredCheck::Fee) => (JobState::FeeChecked, None, None),
            ListedProgress::Running(StoredCheck::Payment) => (JobState::PaymentChecked, None, None),
            ListedProgress::Ended { at, outcome } => (JobState::Ended, Some(at), Some(outcome.into())),
        };
        WatcherJobView {
            uuid: job.swap_id,
            taker_coin: job.taker_coin,
            maker_coin: job.maker_coin,
            state,
            job_end: job.job_end,
            ended_at,
            outcome,
            own_tx_hash: job.own_tx_id.map(hex::encode),
        }
    }
}

/// The response of `watcher::jobs`.
#[derive(Serialize)]
pub(crate) struct WatcherJobsResponse {
    /// `total` counts the stored jobs that pass the filter, including any this build cannot show, so a page can come
    /// back with fewer jobs than `limit`. It is the same on every page.
    total: u64,
    limit: usize,
    page_number: NonZeroUsize,
    jobs: Vec<WatcherJobView>,
}

/// The errors of `watcher::jobs`. No text carries a byte of the file or a key.
#[derive(Debug, Display, PartialEq, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub(crate) enum WatcherJobsError {
    #[display(fmt = "limit {} is above the largest limit {}", limit, max)]
    InvalidLimit { limit: usize, max: usize },
    #[display(
        fmt = "the file of the stored watcher jobs has layout version {}, newer than version {} that this build reads",
        version,
        known
    )]
    NewerLayout { version: i64, known: i64 },
    #[display(fmt = "the stored watcher jobs cannot be read: {}", _0)]
    StoreReadError(String),
}

impl HttpStatusCode for WatcherJobsError {
    fn status_code(&self) -> StatusCode {
        match self {
            WatcherJobsError::InvalidLimit { .. } => StatusCode::BAD_REQUEST,
            WatcherJobsError::NewerLayout { .. } | WatcherJobsError::StoreReadError(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            },
        }
    }
}

impl From<ListingError> for WatcherJobsError {
    fn from(e: ListingError) -> WatcherJobsError {
        match e {
            ListingError::NewerLayout(version) => WatcherJobsError::NewerLayout {
                version,
                known: WATCHER_JOBS_VERSION,
            },
            ListingError::Read(reason) => WatcherJobsError::StoreReadError(reason),
        }
    }
}

/// The warning of the rows of a page that this build cannot show, or `None` when no row was skipped: the number of
/// rows and the names of the failing columns, never a value or a key.
fn skipped_rows_warning(skipped: &SkippedRows) -> Option<String> {
    if skipped.count == 0 {
        return None;
    }
    let columns: Vec<&str> = skipped.columns.iter().copied().collect();
    Some(format!(
        "watcher::jobs: skipped {} stored watcher job row(s) that this build cannot show; failing columns: {}",
        skipped.count,
        columns.join(", ")
    ))
}

/// Lists one page of the stored watcher jobs of the wallet's database directory `dbdir`, as the request asks. When
/// rows of the page were skipped, `warn` gets the one line of [`skipped_rows_warning`].
///
/// # Errors
///
/// [`WatcherJobsError::InvalidLimit`] for a `limit` above [`MAX_LIMIT`]; [`WatcherJobsError::NewerLayout`] and
/// [`WatcherJobsError::StoreReadError`] when the file exists and cannot be read.
pub(super) fn list_watcher_jobs(
    dbdir: &Path,
    req: WatcherJobsRequest,
    warn: impl FnOnce(String),
) -> MmResult<WatcherJobsResponse, WatcherJobsError> {
    if req.limit > MAX_LIMIT {
        return MmError::err(WatcherJobsError::InvalidLimit {
            limit: req.limit,
            max: MAX_LIMIT,
        });
    }
    // The limit is at most MAX_LIMIT; a page that starts beyond SQLite's integers holds no job, so only the count is
    // read for it.
    let limit = req.limit as i64;
    let offset = (req.page_number.get() - 1)
        .checked_mul(req.limit)
        .and_then(|offset| i64::try_from(offset).ok());
    let (limit, offset) = match offset {
        Some(offset) => (limit, offset),
        None => (0, 0),
    };
    let page = list_stored_jobs(dbdir, req.include_ended, limit, offset).map_to_mm(WatcherJobsError::from)?;
    if let Some(line) = skipped_rows_warning(&page.skipped) {
        warn(line);
    }
    Ok(WatcherJobsResponse {
        total: page.total,
        limit: req.limit,
        page_number: req.page_number,
        jobs: page.jobs.into_iter().map(WatcherJobView::from).collect(),
    })
}

/// `watcher::jobs`: lists the watcher jobs kept over a restart in the wallet's database directory, without creating
/// their file (module doc). The file is read on a blocking thread, and skipped rows are logged as a warning.
///
/// # Errors
///
/// As [`list_watcher_jobs`].
pub(crate) async fn watcher_jobs_rpc(
    ctx: MmArc,
    req: WatcherJobsRequest,
) -> MmResult<WatcherJobsResponse, WatcherJobsError> {
    let dbdir = ctx.dbdir();
    async_blocking(move || list_watcher_jobs(&dbdir, req, |line| warn!("{}", line))).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm2::database::watcher_jobs::{open_store, TestWalletDir, WATCHER_JOBS_FILE};
    use crate::mm2::lp_swap::swap_watcher::{JobKey, StoredJob, WatcherStore};
    use coins::utxo::UtxoTx;
    use coins::Transaction;
    use common::block_on;
    use db_common::sqlite::rusqlite::Connection;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use serde_json::{json, Value as Json};

    /// The coinbase transaction of the Bitcoin genesis block and its displayed transaction id.
    const GENESIS_TX: &str = "01000000010000000000000000000000000000000000000000000000000000000000000000ffffffff4d04ffff001d0104455468652054696d65732030332f4a616e2f32303039204368616e63656c6c6f72206f6e206272696e6b206f66207365636f6e64206261696c6f757420666f722062616e6b73ffffffff0100f2052a01000000434104678afdb0fe5548271967f1a67130b7105cd6a828e03909a67962e0ea1f61deb649f6bc3f4cef38c4f35504e51ec112de5c384df7ba0b8d578a4c702b6bf11d5fac00000000";
    const GENESIS_TXID: &str = "4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b";

    fn key(n: u8) -> JobKey { (vec![0xf0, n, 0xf1], vec![0x02, n, 0xb2, 0xb3], vec![0xe0, n, 0xe1]) }

    fn swap_id(n: u8) -> Uuid { Uuid::from_bytes([n; 16]) }

    fn job(n: u8, job_end: u64) -> StoredJob {
        StoredJob {
            key: key(n),
            swap_id: swap_id(n),
            taker_coin: "RIN".to_owned(),
            maker_coin: "LTC".to_owned(),
            payload: vec![0xd0, n, 0xd1, 0xd2],
            check: StoredCheck::Fee,
            job_end,
            ended: None,
            own_tx_id: None,
            delay_share: Some(u16::from(n)),
        }
    }

    fn request(params: Json) -> WatcherJobsRequest { serde_json::from_value(params).unwrap() }

    /// The listing as JSON and the warning lines of the call.
    fn list_with_warnings(dir: &TestWalletDir, params: Json) -> (Json, Vec<String>) {
        let mut warnings = Vec::new();
        let response = list_watcher_jobs(dir.path(), request(params), |line| warnings.push(line)).unwrap();
        (serde_json::to_value(response).unwrap(), warnings)
    }

    /// The listing as JSON, of a call that logs no warning.
    fn list(dir: &TestWalletDir, params: Json) -> Json {
        let (response, warnings) = list_with_warnings(dir, params);
        assert!(warnings.is_empty(), "no row was skipped");
        response
    }

    fn list_err(dir: &TestWalletDir, params: Json) -> WatcherJobsError {
        let mut warnings = Vec::new();
        let result = list_watcher_jobs(dir.path(), request(params), |line| warnings.push(line));
        assert!(warnings.is_empty(), "a failed listing logs no skipped row");
        match result {
            Ok(_) => panic!("the listing was expected to fail"),
            Err(e) => e.into_inner(),
        }
    }

    /// Sets `set` (SQL) on the stored row of job `n`, as a corrupt file or another build could have written it.
    fn corrupt(dir: &TestWalletDir, n: u8, set: &str) {
        let conn = Connection::open(dir.path().join(WATCHER_JOBS_FILE)).unwrap();
        let changed = conn
            .execute(&format!("UPDATE reloaded_watcher_jobs SET {set} WHERE fee_id = ?1"), [
                key(n).0,
            ])
            .unwrap();
        assert_eq!(changed, 1);
    }

    fn listed_ids(response: &Json) -> Vec<String> {
        response["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|job| job["uuid"].as_str().unwrap().to_owned())
            .collect()
    }

    fn ids(ns: &[u8]) -> Vec<String> { ns.iter().map(|n| swap_id(*n).to_string()).collect() }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A running job at the fee check, a running job at the payment check with the watcher's transaction, and an ended
    /// job with its outcome: every field as the listing shows it.
    #[test]
    fn running_and_ended_jobs_are_listed_with_every_field() {
        let dir = TestWalletDir::new("rpc-fields");
        let store = open_store(dir.path()).unwrap();
        store.insert(&job(1, 1_700_000_100)).unwrap();
        store.insert(&job(2, 1_700_000_200)).unwrap();
        store.set_check(&key(2), StoredCheck::Payment).unwrap();
        store.set_own_tx(&key(2), &[0xab, 0x01, 0xcd]).unwrap();
        store.insert(&job(3, 1_700_000_300)).unwrap();
        store.set_check(&key(3), StoredCheck::Payment).unwrap();
        store.set_own_tx(&key(3), &[0x0e, 0xf0]).unwrap();
        store
            .set_ended(&key(3), 1_700_000_050, StoredOutcome::RefundedByWatcher)
            .unwrap();

        let response = list(&dir, json!({}));
        let expected = json!({
            "total": 3,
            "limit": 50,
            "page_number": 1,
            "jobs": [
                {
                    "uuid": swap_id(2).to_string(),
                    "taker_coin": "RIN",
                    "maker_coin": "LTC",
                    "state": "payment_checked",
                    "job_end": 1_700_000_200,
                    "ended_at": null,
                    "outcome": null,
                    "own_tx_hash": "ab01cd",
                },
                {
                    "uuid": swap_id(1).to_string(),
                    "taker_coin": "RIN",
                    "maker_coin": "LTC",
                    "state": "fee_checked",
                    "job_end": 1_700_000_100,
                    "ended_at": null,
                    "outcome": null,
                    "own_tx_hash": null,
                },
                {
                    "uuid": swap_id(3).to_string(),
                    "taker_coin": "RIN",
                    "maker_coin": "LTC",
                    "state": "ended",
                    "job_end": 1_700_000_300,
                    "ended_at": 1_700_000_050,
                    "outcome": "refunded_by_watcher",
                    "own_tx_hash": "0ef0",
                },
            ],
        });
        assert!(response == expected, "the listing of the three jobs");
    }

    /// Every outcome is named as the listing documents it.
    #[test]
    fn every_outcome_has_its_name() {
        let names = [
            (StoredOutcome::ClaimedByWatcher, "claimed_by_watcher"),
            (StoredOutcome::RefundedByWatcher, "refunded_by_watcher"),
            (StoredOutcome::ClaimedByTaker, "claimed_by_taker"),
            (StoredOutcome::RefundedByTaker, "refunded_by_taker"),
            (StoredOutcome::StoppedOnError, "stopped_on_error"),
        ];
        for (outcome, name) in names {
            assert_eq!(serde_json::to_value(JobOutcome::from(outcome)).unwrap(), json!(name));
        }
    }

    /// With `include_ended: false` only the jobs not ended are listed and counted.
    #[test]
    fn include_ended_false_lists_only_the_jobs_not_ended() {
        let dir = TestWalletDir::new("rpc-filter");
        let store = open_store(dir.path()).unwrap();
        for n in 1..=4 {
            store.insert(&job(n, 1_700_000_000 + u64::from(n))).unwrap();
        }
        store.set_ended(&key(2), 10, StoredOutcome::ClaimedByTaker).unwrap();
        store.set_ended(&key(4), 20, StoredOutcome::StoppedOnError).unwrap();

        let running = list(&dir, json!({"include_ended": false}));
        assert_eq!(running["total"], json!(2));
        assert!(listed_ids(&running) == ids(&[3, 1]), "the jobs not ended");

        let all = list(&dir, json!({"include_ended": true}));
        assert_eq!(all["total"], json!(4));
        assert!(listed_ids(&all) == ids(&[3, 1, 4, 2]), "every job");
    }

    /// The jobs not ended come first, latest job end first; then the ended jobs, latest end first; equal times are
    /// ordered by the key, so the same request gives the same order.
    #[test]
    fn the_order_is_running_by_job_end_then_ended_by_end_then_key() {
        let dir = TestWalletDir::new("rpc-order");
        let store = open_store(dir.path()).unwrap();
        // Inserted out of order; jobs 5 and 2 share a job end, jobs 6 and 3 share an end.
        store.insert(&job(5, 500)).unwrap();
        store.insert(&job(1, 100)).unwrap();
        store.insert(&job(2, 500)).unwrap();
        store.insert(&job(4, 900)).unwrap();
        // Ended jobs: their job end does not count, their end does.
        store.insert(&job(6, 9_999)).unwrap();
        store.set_ended(&key(6), 700, StoredOutcome::ClaimedByWatcher).unwrap();
        store.insert(&job(3, 1)).unwrap();
        store.set_ended(&key(3), 700, StoredOutcome::ClaimedByWatcher).unwrap();
        store.insert(&job(7, 2)).unwrap();
        store.set_ended(&key(7), 800, StoredOutcome::RefundedByTaker).unwrap();
        store.insert(&job(8, 3)).unwrap();
        store.set_ended(&key(8), 50, StoredOutcome::StoppedOnError).unwrap();

        let response = list(&dir, json!({}));
        assert!(listed_ids(&response) == ids(&[4, 2, 5, 1, 7, 3, 6, 8]), "the order");
        assert!(list(&dir, json!({})) == response, "the same order again");
    }

    /// `total` counts every job that passes the filter on each page; the pages follow the order without gaps or
    /// repeats; a page after the last one is empty.
    #[test]
    fn paging_gives_the_total_and_the_later_pages() {
        let dir = TestWalletDir::new("rpc-paging");
        let store = open_store(dir.path()).unwrap();
        for n in 1..=5 {
            store.insert(&job(n, 1_000 + u64::from(n))).unwrap();
        }
        let page = |number: usize| list(&dir, json!({"limit": 2, "page_number": number}));

        let first = page(1);
        assert_eq!(first["total"], json!(5));
        assert_eq!(first["limit"], json!(2));
        assert_eq!(first["page_number"], json!(1));
        assert!(listed_ids(&first) == ids(&[5, 4]), "page 1");
        let second = page(2);
        assert_eq!(second["total"], json!(5));
        assert_eq!(second["page_number"], json!(2));
        assert!(listed_ids(&second) == ids(&[3, 2]), "page 2");
        assert!(listed_ids(&page(3)) == ids(&[1]), "page 3");
        let beyond = page(4);
        assert_eq!(beyond["total"], json!(5));
        assert!(listed_ids(&beyond).is_empty());
        // A page that starts beyond SQLite's integers is empty too, with the count.
        let far = list(&dir, json!({"limit": 500, "page_number": usize::MAX}));
        assert_eq!(far["total"], json!(5));
        assert!(listed_ids(&far).is_empty());
    }

    /// The defaults: 50 jobs per page, page 1, ended jobs included. A 0 page is refused when the request is parsed,
    /// as in the other paged v2 lists.
    #[test]
    fn the_request_defaults_and_a_zero_page() {
        let req = request(json!({}));
        assert_eq!((req.limit, req.page_number.get(), req.include_ended), (50, 1, true));
        assert!(serde_json::from_value::<WatcherJobsRequest>(json!({"page_number": 0})).is_err());
        assert!(serde_json::from_value::<WatcherJobsRequest>(json!({"limit": -1})).is_err());
    }

    /// A limit above 500 is refused with a 400 naming the bound; 500 is taken; 0 gives the count and no job, as the
    /// other paged v2 lists treat a 0 limit.
    #[test]
    fn a_limit_above_500_is_refused_and_0_gives_only_the_count() {
        let dir = TestWalletDir::new("rpc-limit");
        let store = open_store(dir.path()).unwrap();
        store.insert(&job(1, 10)).unwrap();

        let err = list_err(&dir, json!({"limit": 501}));
        assert_eq!(err, WatcherJobsError::InvalidLimit { limit: 501, max: 500 });
        assert_eq!(err.status_code(), StatusCode::BAD_REQUEST);
        assert!(err.to_string().contains("500"), "the error names the bound");
        assert_eq!(
            serde_json::to_value(&err).unwrap(),
            json!({"error_type": "InvalidLimit", "error_data": {"limit": 501, "max": 500}})
        );

        assert!(
            listed_ids(&list(&dir, json!({"limit": 500}))) == ids(&[1]),
            "a limit of 500"
        );
        let count_only = list(&dir, json!({"limit": 0}));
        assert_eq!(count_only["total"], json!(1));
        assert_eq!(count_only["limit"], json!(0));
        assert!(listed_ids(&count_only).is_empty());
    }

    /// Without the file the listing is empty, and the call creates nothing: on a node that never was a watcher the
    /// wallet's database directory stays as it was, and a missing directory stays missing.
    #[test]
    fn no_store_gives_an_empty_listing_and_creates_no_file() {
        let root = TestWalletDir::new("rpc-no-store");
        let ctx = MmCtxBuilder::default()
            .with_conf(json!({ "dbdir": root.path().to_str().unwrap() }))
            .into_mm_arc();
        let dbdir = ctx.dbdir();
        assert!(!dbdir.exists());

        let empty = json!({"total": 0, "limit": 50, "page_number": 1, "jobs": []});
        let response = block_on(watcher_jobs_rpc(ctx.clone(), request(json!({})))).unwrap();
        assert!(serde_json::to_value(response).unwrap() == empty, "an empty listing");
        assert!(!dbdir.exists(), "a missing directory stays missing");

        std::fs::create_dir_all(&dbdir).unwrap();
        std::fs::write(dbdir.join("MM2.db"), b"").unwrap();
        let before = entries(&dbdir);
        let response = block_on(watcher_jobs_rpc(ctx.clone(), request(json!({"include_ended": false})))).unwrap();
        assert!(serde_json::to_value(response).unwrap()["total"] == json!(0));
        assert_eq!(entries(&dbdir), before, "the directory is as it was");
        assert!(!dbdir.join(WATCHER_JOBS_FILE).exists());
    }

    /// A node with `is_watcher` off lists the rows of a file from an earlier run, and the file is left as it was.
    #[test]
    fn a_node_without_is_watcher_lists_the_rows_of_an_earlier_run() {
        let root = TestWalletDir::new("rpc-earlier-run");
        let ctx = MmCtxBuilder::default()
            .with_conf(json!({ "dbdir": root.path().to_str().unwrap(), "is_watcher": false }))
            .into_mm_arc();
        let dbdir = ctx.dbdir();
        std::fs::create_dir_all(&dbdir).unwrap();
        let store = open_store(&dbdir).unwrap();
        store.insert(&job(1, 100)).unwrap();
        store.insert(&job(2, 200)).unwrap();
        store.set_ended(&key(2), 300, StoredOutcome::ClaimedByWatcher).unwrap();
        drop(store);
        let before = std::fs::read(dbdir.join(WATCHER_JOBS_FILE)).unwrap();

        let response = block_on(watcher_jobs_rpc(ctx.clone(), request(json!({})))).unwrap();
        let response = serde_json::to_value(response).unwrap();
        assert_eq!(response["total"], json!(2));
        assert!(listed_ids(&response) == ids(&[1, 2]), "the rows of the earlier run");
        assert!(
            std::fs::read(dbdir.join(WATCHER_JOBS_FILE)).unwrap() == before,
            "the file is not changed"
        );
    }

    /// A file whose layout is newer than this build's gives the error, not an empty listing, and keeps its layout.
    #[test]
    fn a_file_with_a_newer_layout_gives_the_error() {
        let dir = TestWalletDir::new("rpc-newer");
        let conn = Connection::open(dir.path().join(WATCHER_JOBS_FILE)).unwrap();
        conn.pragma_update(None, "user_version", WATCHER_JOBS_VERSION + 1)
            .unwrap();
        drop(conn);

        let err = list_err(&dir, json!({}));
        assert_eq!(err, WatcherJobsError::NewerLayout {
            version: WATCHER_JOBS_VERSION + 1,
            known: WATCHER_JOBS_VERSION,
        });
        assert_eq!(err.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        let conn = Connection::open(dir.path().join(WATCHER_JOBS_FILE)).unwrap();
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
        assert_eq!(version, WATCHER_JOBS_VERSION + 1);
    }

    /// A file that exists and is not a database gives a read error with a plain reason, and is left as it was: a
    /// failure of a statement fails the call, rows are skipped only one by one.
    #[test]
    fn a_file_that_cannot_be_read_gives_a_read_error() {
        let dir = TestWalletDir::new("rpc-unreadable");
        let junk = b"not a database file at all, long enough to be looked at by SQLite as a header".to_vec();
        std::fs::write(dir.path().join(WATCHER_JOBS_FILE), &junk).unwrap();

        let err = list_err(&dir, json!({}));
        assert!(matches!(err, WatcherJobsError::StoreReadError(_)), "a read error");
        assert_eq!(err.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            !err.to_string().contains("not a database file at all"),
            "no byte of the file"
        );
        assert!(
            std::fs::read(dir.path().join(WATCHER_JOBS_FILE)).unwrap() == junk,
            "the file is not changed"
        );
    }

    /// A file with this build's layout version but without the table fails when the statement is prepared: a read
    /// error, not an empty listing and not a skipped row.
    #[test]
    fn a_statement_that_fails_gives_a_read_error() {
        let dir = TestWalletDir::new("rpc-no-table");
        let conn = Connection::open(dir.path().join(WATCHER_JOBS_FILE)).unwrap();
        conn.pragma_update(None, "user_version", WATCHER_JOBS_VERSION).unwrap();
        drop(conn);

        let err = list_err(&dir, json!({}));
        assert!(matches!(err, WatcherJobsError::StoreReadError(_)), "a read error");
        assert_eq!(err.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!err.to_string().contains("reloaded_watcher_jobs"), "no SQL text");
    }

    /// An ended job is listed as ended whatever its check column holds: a check code this build does not know, or a
    /// value that is not a code at all, is not read for it.
    #[test]
    fn an_ended_job_with_a_corrupt_check_is_listed_as_ended() {
        let dir = TestWalletDir::new("rpc-ended-bad-check");
        let store = open_store(dir.path()).unwrap();
        store.insert(&job(1, 100)).unwrap();
        store.set_ended(&key(1), 300, StoredOutcome::ClaimedByWatcher).unwrap();
        store.insert(&job(2, 200)).unwrap();
        store.set_ended(&key(2), 400, StoredOutcome::StoppedOnError).unwrap();
        corrupt(&dir, 1, "furthest_check = 99");
        corrupt(&dir, 2, "furthest_check = 'not a code'");

        let response = list(&dir, json!({}));
        assert_eq!(response["total"], json!(2));
        assert!(listed_ids(&response) == ids(&[2, 1]), "both ended jobs");
        for (job, outcome) in response["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .zip(["stopped_on_error", "claimed_by_watcher"])
        {
            assert_eq!(job["state"], json!("ended"));
            assert_eq!(job["outcome"], json!(outcome));
        }
    }

    /// A row whose swap id does not read is skipped among good rows: the good rows are listed, `total` still counts
    /// the skipped row, and one warning gives the count and the column, and no value of the row.
    #[test]
    fn a_row_with_a_bad_swap_id_is_skipped_and_still_counted() {
        const BAD_SWAP_ID: &str = "swap-id-that-does-not-read-5d1e";
        let dir = TestWalletDir::new("rpc-bad-swap-id");
        let store = open_store(dir.path()).unwrap();
        for n in 1..=3 {
            store.insert(&job(n, 100 + u64::from(n))).unwrap();
        }
        corrupt(&dir, 2, &format!("swap_id = '{BAD_SWAP_ID}'"));

        let (response, warnings) = list_with_warnings(&dir, json!({}));
        assert_eq!(response["total"], json!(3));
        assert!(listed_ids(&response) == ids(&[3, 1]), "the good rows");
        let [line] = warnings.as_slice() else {
            panic!("not exactly one warning");
        };
        assert_eq!(
            line.as_str(),
            "watcher::jobs: skipped 1 stored watcher job row(s) that this build cannot show; failing columns: swap_id"
        );
        let (fee_id, publisher, payment_id) = key(2);
        assert!(!line.contains(BAD_SWAP_ID), "no swap id in the warning");
        for bytes in [fee_id, publisher, payment_id, job(2, 0).payload] {
            assert!(!line.contains(&hex::encode(bytes)), "no key or payload in the warning");
        }
        assert!(!line.contains("RIN") && !line.contains("LTC"), "no coin in the warning");
    }

    /// Every other row this build cannot show is skipped too, with one warning per call that names each failing
    /// column once: an unknown outcome of an ended job, an end without an outcome, and an unknown check of a job not
    /// ended.
    #[test]
    fn rows_this_build_cannot_show_are_skipped_with_one_warning() {
        let dir = TestWalletDir::new("rpc-skipped");
        let store = open_store(dir.path()).unwrap();
        for n in 1..=4 {
            store.insert(&job(n, 100 + u64::from(n))).unwrap();
        }
        store.set_ended(&key(1), 500, StoredOutcome::ClaimedByTaker).unwrap();
        store.set_ended(&key(2), 600, StoredOutcome::ClaimedByTaker).unwrap();
        corrupt(&dir, 1, "outcome = 99");
        corrupt(&dir, 2, "outcome = NULL");
        corrupt(&dir, 3, "furthest_check = 99");

        let (all, warnings) = list_with_warnings(&dir, json!({}));
        assert_eq!(all["total"], json!(4));
        assert!(listed_ids(&all) == ids(&[4]), "the one good row");
        assert_eq!(warnings, vec![
            "watcher::jobs: skipped 3 stored watcher job row(s) that this build cannot show; failing columns: \
             furthest_check, outcome"
                .to_owned()
        ]);

        let (running, warnings) = list_with_warnings(&dir, json!({"include_ended": false}));
        assert_eq!(running["total"], json!(2));
        assert!(listed_ids(&running) == ids(&[4]), "the good row not ended");
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("skipped 1 ") && warnings[0].ends_with("failing columns: furthest_check"));
    }

    /// The watcher's own transaction of a UTXO coin is shown by its displayed transaction id: the coin's identifier
    /// of the transaction, as stored, written as hex without reversing it again.
    #[test]
    fn own_tx_hash_of_a_utxo_transaction_is_its_displayed_id() {
        let tx: UtxoTx = serialization::deserialize(hex::decode(GENESIS_TX).unwrap().as_slice()).unwrap();
        let stored_id = tx.tx_hash().0;
        assert!(
            hex::encode(&stored_id) == GENESIS_TXID,
            "the coin's identifier is the displayed id"
        );

        let dir = TestWalletDir::new("rpc-own-tx");
        let store = open_store(dir.path()).unwrap();
        store.insert(&job(1, 10)).unwrap();
        store.set_own_tx(&key(1), &stored_id).unwrap();

        let response = list(&dir, json!({}));
        assert!(
            response["jobs"][0]["own_tx_hash"] == json!(GENESIS_TXID),
            "the displayed transaction id"
        );
    }

    /// The response holds no payload, no publishing key and no fee or payment identifier, as hex in any case.
    #[test]
    fn the_response_shows_no_payload_key_or_identifiers() {
        let dir = TestWalletDir::new("rpc-no-bytes");
        let store = open_store(dir.path()).unwrap();
        // Bytes that differ along their length, so that a reversed copy differs from the bytes.
        let run = |first: u8, len: u8| {
            (0..len)
                .map(|i| first.wrapping_add(i.wrapping_mul(7)))
                .collect::<Vec<u8>>()
        };
        let mut stored = job(9, 10);
        stored.key = (run(0x50, 32), run(0x02, 33), run(0x90, 32));
        stored.payload = run(0xc0, 40);
        store.insert(&stored).unwrap();
        store.set_check(&stored.key, StoredCheck::Payment).unwrap();
        store.set_own_tx(&stored.key, &run(0x11, 32)).unwrap();

        let response = list_watcher_jobs(dir.path(), request(json!({})), |_| panic!("no row was skipped")).unwrap();
        let text = serde_json::to_string(&response).unwrap().to_lowercase();
        assert!(
            text.contains(&hex::encode(run(0x11, 32))),
            "the watcher's transaction is shown"
        );
        let (fee_id, publisher, payment_id) = &stored.key;
        for (bytes, what) in [
            (&stored.payload, "the payload"),
            (publisher, "the publishing key"),
            (fee_id, "the fee identifier"),
            (payment_id, "the payment identifier"),
        ] {
            let hex = hex::encode(bytes);
            assert!(!text.contains(&hex), "the response shows no {}", what);
            let reversed: Vec<u8> = bytes.iter().rev().copied().collect();
            assert!(
                !text.contains(&hex::encode(reversed)),
                "the response shows no {} reversed",
                what
            );
        }
    }
}
