//! The recovery record of a swap (CRD ch.51 §51.6H, R101 and R102).
//!
//! Each call of `recover_funds_of_swap` that finds the saved record of a swap is one attempt. When the attempt ends,
//! one entry is written to the swap's recovery record, which is kept apart from the saved swap: in a native build the
//! file `SWAPS/RECOVERY/<uuid>.json` of the node's database directory, in a browser build the database
//! `swap_recovery` of its own, so the swap database and its version stay as they are. The record is never an event of the swap, and the saved swap is never written by an attempt (R76).

use super::{RecoveredSwap, RecoveredSwapAction, RecoveryStage, RecoveryStages};
use coins::broadcast_watch::{watch_broadcasts, BroadcastOutcome, BroadcastWatcher};
use coins::TransactionEnum;
use common::log::{error, info};
use common::now_ms;
use futures::future::BoxFuture;
use mm2_core::mm_ctx::MmArc;
use parking_lot::Mutex;
use rpc::v1::types::Bytes as BytesJson;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock};
use uuid::Uuid;

/// A record holds at most this many entries (R102 item 4).
pub(super) const MAX_RECOVERY_ENTRIES: usize = 50;

/// A record holds at most this many claim entries of the taker's own run ([`record_taker_claim_failure`]).
pub(super) const MAX_TAKER_CLAIM_ENTRIES: usize = 5;

/// Whether an attempt may have put a transaction on the network (R101 item 3, R115, R117).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RecoveryBroadcast {
    /// The attempt built and sent nothing.
    None,
    /// A covered send path handed over its transaction and the attempt has not ended (R115 item 1).
    Sending,
    /// The send returned its transaction: a node accepted the broadcast.
    Accepted,
    /// The broadcast of a covered send path was refused (R114 item 2, R115 item 3).
    Refused,
    /// A send was begun and the attempt ended with an error or at the total bound: a transaction may have reached
    /// the network.
    Unknown,
    /// The recorded transaction is on the chain or known to the server, and was answered (R117).
    Found,
}

impl RecoveryBroadcast {
    fn name(self) -> &'static str {
        match self {
            RecoveryBroadcast::None => "none",
            RecoveryBroadcast::Sending => "sending",
            RecoveryBroadcast::Accepted => "accepted",
            RecoveryBroadcast::Refused => "refused",
            RecoveryBroadcast::Unknown => "unknown",
            RecoveryBroadcast::Found => "found",
        }
    }
}

/// Who wrote an entry (R118). An entry stored without the member reads as `recovery`, the one default of the record.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RecoveryOrigin {
    /// An attempt of `recover_funds_of_swap` (R101).
    #[default]
    Recovery,
    /// The swap's own run (R118).
    Swap,
}

/// A transaction of an attempt that the fee retry replaced (R115 item 4).
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) struct RefusedTx {
    pub(super) tx_hash: BytesJson,
    pub(super) tx_hex: BytesJson,
    pub(super) error: String,
}

/// One entry of the recovery record (R101). It holds no private key.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(super) struct RecoveryEntry {
    pub(super) started_at: u64,
    pub(super) ended_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) stage: Option<RecoveryStage>,
    pub(super) broadcast: RecoveryBroadcast,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) action: Option<RecoveredSwapAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) coin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tx_hash: Option<BytesJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tx_hex: Option<BytesJson>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) refused_before: Vec<RefusedTx>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<String>,
    pub(super) repeats: u32,
    #[serde(default)]
    pub(super) origin: RecoveryOrigin,
}

impl RecoveryEntry {
    /// The entry of an attempt that ran from `started_at` to `ended_at` (milliseconds since the epoch), with the
    /// tracker it ran with and the answer of the call (R101). What a covered send path handed over decides between
    /// `refused` and `unknown`, and gives the transaction when the error kept none (R115 item 3).
    pub(super) fn of_attempt(
        started_at: u64,
        ended_at: u64,
        stages: &RecoveryStages,
        answer: &Result<RecoveredSwap, String>,
    ) -> RecoveryEntry {
        let handed = stages.handed_over();
        let mut entry = RecoveryEntry {
            started_at,
            ended_at,
            stage: stages.last_stage(),
            broadcast: RecoveryBroadcast::None,
            action: None,
            coin: None,
            tx_hash: None,
            tx_hex: None,
            refused_before: handed.refused_before,
            error: None,
            repeats: 1,
            origin: RecoveryOrigin::Recovery,
        };
        match answer {
            Ok(recovered) => {
                entry.broadcast = if stages.found_recorded() {
                    RecoveryBroadcast::Found
                } else {
                    RecoveryBroadcast::Accepted
                };
                entry.action = Some(recovered.action);
                entry.coin = Some(recovered.coin.clone());
                entry.tx_hash = Some(recovered.transaction.tx_hash());
                entry.tx_hex = Some(BytesJson::from(recovered.transaction.tx_hex()));
            },
            Err(text) => {
                entry.error = Some(text.clone());
                if let Some(send) = stages.send_attempt() {
                    entry.broadcast = match handed.outcome {
                        Some(BroadcastOutcome::Refused(_)) => RecoveryBroadcast::Refused,
                        _ => RecoveryBroadcast::Unknown,
                    };
                    entry.action = Some(send.action);
                    entry.coin = Some(send.coin);
                    if let Some(tx) = send.kept_tx.or(handed.tx) {
                        entry.tx_hash = Some(tx.tx_hash());
                        entry.tx_hex = Some(BytesJson::from(tx.tx_hex()));
                    }
                }
            },
        }
        entry
    }

    /// The entry written when a covered send path hands over `tx` (R115 item 1): `sending`, with the stage and the
    /// send of `stages`, the transactions it replaced, and the time of the write as `ended_at`.
    fn sending(started_at: u64, stages: &RecoveryStages, tx: &TransactionEnum, refused_before: Vec<RefusedTx>) -> Self {
        let send = stages.send_attempt();
        RecoveryEntry {
            started_at,
            ended_at: now_ms(),
            stage: stages.last_stage(),
            broadcast: RecoveryBroadcast::Sending,
            action: send.as_ref().map(|s| s.action),
            coin: send.map(|s| s.coin),
            tx_hash: Some(tx.tx_hash()),
            tx_hex: Some(BytesJson::from(tx.tx_hex())),
            refused_before,
            error: None,
            repeats: 1,
            origin: RecoveryOrigin::Recovery,
        }
    }

    fn has_transaction(&self) -> bool { self.tx_hex.is_some() }

    /// The line logged at `info` when the entry is written or merged (R101).
    pub(super) fn recorded_line(&self, uuid: &Uuid) -> String {
        let mut line = format!(
            "Swap {}: recovery attempt recorded: broadcast {}",
            uuid,
            self.broadcast.name()
        );
        if let (Some(action), Some(coin)) = (self.action, self.coin.as_ref()) {
            line.push_str(&format!(", {:?} on {}", action, coin));
        }
        if let Some(hash) = self.tx_hash.as_ref() {
            line.push_str(&format!(", transaction {:02x}", hash));
        }
        line
    }
}

/// Adds `entry` to `attempts` under the merge and cap rules of R102 items 3 and 4, and returns the entry as the record
/// holds it afterwards (the merged one when it was merged).
pub(super) fn add_entry(attempts: &mut Vec<RecoveryEntry>, entry: RecoveryEntry) -> RecoveryEntry {
    if let Some(last) = attempts.last_mut() {
        let same = !entry.has_transaction()
            && !last.has_transaction()
            && last.stage == entry.stage
            && last.broadcast == entry.broadcast
            && last.error == entry.error;
        if same {
            last.ended_at = entry.ended_at;
            last.repeats = last.repeats.saturating_add(1);
            return last.clone();
        }
    }
    if attempts.len() >= MAX_RECOVERY_ENTRIES {
        // The oldest entry without a transaction; when every entry holds one, the oldest entry.
        let removed = attempts.iter().position(|e| !e.has_transaction()).unwrap_or(0);
        attempts.remove(removed);
    }
    attempts.push(entry.clone());
    entry
}

/// The lines this module logged, for the tests: the `info` line of R101 and the `error` line of R102 item 5.
#[cfg(test)]
pub(super) static LOGGED_LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(super) fn logged_lines_naming(uuid: &Uuid) -> Vec<String> {
    let uuid = uuid.to_string();
    LOGGED_LINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|line| line.contains(&uuid))
        .cloned()
        .collect()
}

fn note_logged(_line: &str) {
    #[cfg(test)]
    LOGGED_LINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(_line.to_owned());
}

/// Logs `line` at `info` (and keeps it for the tests).
pub(super) fn log_info(line: String) {
    note_logged(&line);
    info!("{}", line);
}

/// Logs `line` at `error` (and keeps it for the tests).
pub(super) fn log_error(line: String) {
    note_logged(&line);
    error!("{}", line);
}

/// One lock per swap around every load-modify-save of its record, so that writes to one record do not overlap,
/// whoever makes them (R118).
static RECORD_LOCKS: LazyLock<Mutex<HashMap<Uuid, Arc<futures::lock::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// A write's share of the lock of one record. When the last share is dropped, the lock leaves the map, so that the
/// map holds only the records being written.
struct RecordLock {
    uuid: Uuid,
    lock: Arc<futures::lock::Mutex<()>>,
}

impl RecordLock {
    fn of(uuid: &Uuid) -> RecordLock {
        RecordLock {
            uuid: *uuid,
            lock: RECORD_LOCKS.lock().entry(*uuid).or_default().clone(),
        }
    }
}

impl Drop for RecordLock {
    fn drop(&mut self) {
        let mut locks = RECORD_LOCKS.lock();
        // Shares are taken under the map's mutex, so two counts here are the map's and this one: no one else waits.
        if Arc::strong_count(&self.lock) == 2 {
            locks.remove(&self.uuid);
        }
    }
}

/// Writes `entry` to the record of `uuid`: in the place of `replaces` when the record holds that entry, otherwise
/// added under the merge and cap rules. A record that cannot be read or written is logged with one error line naming
/// the uuid and the reason; the caller's answer does not change (R102 item 5).
async fn write_entry(ctx: &MmArc, uuid: &Uuid, entry: RecoveryEntry, replaces: Option<RecoveryEntry>) {
    change_record(ctx, uuid, |attempts| {
        let place = replaces.and_then(|old| attempts.iter().rposition(|e| *e == old));
        match place {
            Some(place) => {
                attempts[place] = entry.clone();
                entry
            },
            None => add_entry(attempts, entry),
        }
    })
    .await
}

/// Reads the record of `uuid`, changes it with `change`, which answers the entry it wrote, and saves it, under the
/// lock of the record. A failure is logged as [`write_entry`] says.
async fn change_record<F>(ctx: &MmArc, uuid: &Uuid, change: F)
where
    F: FnOnce(&mut Vec<RecoveryEntry>) -> RecoveryEntry,
{
    let share = RecordLock::of(uuid);
    let _guard = share.lock.lock().await;
    let written = async {
        let mut attempts = store::load(ctx, uuid).await?;
        let recorded = change(&mut attempts);
        store::save(ctx, uuid, &attempts).await?;
        Ok::<_, String>(recorded)
    }
    .await;
    match written {
        Ok(recorded) => log_info(recorded.recorded_line(uuid)),
        Err(reason) => log_error(format!(
            "Swap {}: the recovery attempt could not be recorded: {}",
            uuid, reason
        )),
    }
}

/// Adds `entry` to the record of `uuid` and writes it (see [`write_entry`]).
pub(super) async fn record_attempt(ctx: &MmArc, uuid: &Uuid, entry: RecoveryEntry) {
    write_entry(ctx, uuid, entry, None).await
}

/// The side of an attempt that the covered send paths hand over to (R114, R115). Each built transaction is written
/// as the attempt's `sending` entry before its broadcast; the entry of the end of the attempt takes its place.
struct AttemptWatcher {
    ctx: MmArc,
    uuid: Uuid,
    started_at: u64,
    stages: Arc<RecoveryStages>,
    /// The entry this attempt last wrote, for the next write to take its place.
    written: Mutex<Option<RecoveryEntry>>,
}

impl BroadcastWatcher for AttemptWatcher {
    fn built(&self, tx: TransactionEnum) -> BoxFuture<'static, ()> {
        let refused_before = self.stages.hand_over_built(tx.clone());
        let entry = RecoveryEntry::sending(self.started_at, &self.stages, &tx, refused_before);
        let replaces = self.written.lock().replace(entry.clone());
        let (ctx, uuid) = (self.ctx.clone(), self.uuid);
        Box::pin(async move { write_entry(&ctx, &uuid, entry, replaces).await })
    }

    fn outcome(&self, outcome: BroadcastOutcome) { self.stages.hand_over_outcome(outcome); }
}

/// Runs one attempt of `recover_funds_of_swap` for `uuid` with the tracker `stages` and writes its entry before the
/// answer is given (R101). An attempt of a legacy swap is run with its watcher scoped, so that a covered send path
/// writes the entry before its broadcast (R115). The answer is the one `work` gives, whether or not an entry could
/// be written.
pub(super) async fn recorded_attempt<F, Fut>(
    ctx: &MmArc,
    uuid: Uuid,
    stages: RecoveryStages,
    work: F,
) -> Result<RecoveredSwap, String>
where
    F: FnOnce(Arc<RecoveryStages>) -> Fut,
    Fut: Future<Output = Result<RecoveredSwap, String>>,
{
    let started_at = now_ms();
    let stages = Arc::new(stages);
    let watcher = Arc::new(AttemptWatcher {
        ctx: ctx.clone(),
        uuid,
        started_at,
        stages: stages.clone(),
        written: Mutex::new(None),
    });
    let answer = if stages.watches_broadcasts() {
        watch_broadcasts(watcher.clone(), work(stages.clone())).await
    } else {
        work(stages.clone()).await
    };
    let entry = RecoveryEntry::of_attempt(started_at, now_ms(), &stages, &answer);
    let replaces = watcher.written.lock().take();
    write_entry(ctx, &uuid, entry, replaces).await;
    answer
}

/// The entry of a claim or a refund that the swap's own run could not send (R118), when the error kept the built
/// transaction: written with `origin` `swap` and `broadcast` `unknown`. Without a kept transaction nothing is written.
pub(super) async fn record_run_send_failure(
    ctx: &MmArc,
    uuid: &Uuid,
    action: RecoveredSwapAction,
    coin: &str,
    kept_tx: Option<TransactionEnum>,
    event_text: &str,
) {
    let Some(tx) = kept_tx else {
        return;
    };
    write_entry(ctx, uuid, entry_of_run(action, coin, &tx, event_text), None).await
}

/// The entry of a claim or a refund `tx` that the swap's own run could not send.
fn entry_of_run(action: RecoveredSwapAction, coin: &str, tx: &TransactionEnum, text: &str) -> RecoveryEntry {
    let stage = match action {
        RecoveredSwapAction::SpentOtherPayment => RecoveryStage::SpendOtherPayment,
        RecoveredSwapAction::RefundedMyPayment => RecoveryStage::RefundMyPayment,
    };
    let at = now_ms();
    RecoveryEntry {
        started_at: at,
        ended_at: at,
        stage: Some(stage),
        broadcast: RecoveryBroadcast::Unknown,
        action: Some(action),
        coin: Some(coin.to_owned()),
        tx_hash: Some(tx.tx_hash()),
        tx_hex: Some(BytesJson::from(tx.tx_hex())),
        refused_before: Vec::new(),
        error: Some(text.to_owned()),
        repeats: 1,
        origin: RecoveryOrigin::Swap,
    }
}

/// Whether the entry is a claim of the swap's own run on `coin`.
fn is_claim_of_run(entry: &RecoveryEntry, coin: &str) -> bool {
    entry.origin == RecoveryOrigin::Swap
        && entry.action == Some(RecoveredSwapAction::SpentOtherPayment)
        && entry.coin.as_deref() == Some(coin)
}

/// [`record_run_send_failure`] for the claim of a taker, which is tried until it is in or the maker's refund is
/// confirmed. Such a run can fail any number of times, so its entries do not grow with the tries: the same
/// transaction as in the newest of them updates that entry, and the record holds at most [`MAX_TAKER_CLAIM_ENTRIES`]
/// of them, the sixth taking the place of the oldest. An entry of another origin and an entry of a refund is never
/// removed for that limit; the limit of the whole record ([`MAX_RECOVERY_ENTRIES`]) holds as for every entry.
pub(super) async fn record_taker_claim_failure(
    ctx: &MmArc,
    uuid: &Uuid,
    coin: &str,
    kept_tx: Option<TransactionEnum>,
    text: &str,
) {
    let Some(tx) = kept_tx else {
        return;
    };
    let entry = entry_of_run(RecoveredSwapAction::SpentOtherPayment, coin, &tx, text);
    change_record(ctx, uuid, |attempts| add_taker_claim_entry(attempts, coin, entry)).await
}

/// Adds `entry`, a failed claim of a taker's own run on `coin`, under the rules of [`record_taker_claim_failure`],
/// and returns the entry as the record holds it afterwards.
fn add_taker_claim_entry(attempts: &mut Vec<RecoveryEntry>, coin: &str, entry: RecoveryEntry) -> RecoveryEntry {
    let newest = attempts.iter_mut().rev().find(|held| is_claim_of_run(held, coin));
    if let Some(newest) = newest.filter(|held| held.tx_hex == entry.tx_hex) {
        newest.ended_at = entry.ended_at;
        newest.error = entry.error;
        newest.repeats = newest.repeats.saturating_add(1);
        return newest.clone();
    }
    while attempts.iter().filter(|held| is_claim_of_run(held, coin)).count() >= MAX_TAKER_CLAIM_ENTRIES {
        let Some(oldest) = attempts.iter().position(|held| is_claim_of_run(held, coin)) else {
            break;
        };
        attempts.remove(oldest);
    }
    add_entry(attempts, entry)
}

/// The bytes of the newest claim on `coin` that the swap's own run could not send and that the record of `uuid` holds.
pub(super) async fn newest_claim_of_run(ctx: &MmArc, uuid: &Uuid, coin: &str) -> Result<Option<Vec<u8>>, String> {
    let attempts = store::load(ctx, uuid).await?;
    Ok(attempts
        .into_iter()
        .rev()
        .filter(|entry| is_claim_of_run(entry, coin))
        .find_map(|entry| entry.tx_hex)
        .map(|bytes| bytes.0))
}

/// A transaction of the record that a repeated recovery can answer (R117 item 1).
#[derive(Clone, Debug)]
pub(crate) struct RecordedTx {
    pub(crate) action: RecoveredSwapAction,
    pub(crate) coin: String,
    pub(crate) tx_hash: BytesJson,
    pub(crate) tx_hex: BytesJson,
    /// Whether the broadcast of its entry was refused (R117 item 4).
    pub(crate) refused: bool,
}

/// The transactions of the entries of `attempts`, newest first, whatever their origin; those of a `refused_before`
/// list are not among them (R117 item 1).
pub(super) fn recorded_transactions(attempts: &[RecoveryEntry]) -> Vec<RecordedTx> {
    attempts
        .iter()
        .rev()
        .filter_map(
            |entry| match (entry.action, &entry.coin, &entry.tx_hash, &entry.tx_hex) {
                (Some(action), Some(coin), Some(tx_hash), Some(tx_hex)) => Some(RecordedTx {
                    action,
                    coin: coin.clone(),
                    tx_hash: tx_hash.clone(),
                    tx_hex: tx_hex.clone(),
                    refused: entry.broadcast == RecoveryBroadcast::Refused,
                }),
                _ => None,
            },
        )
        .collect()
}

/// The entries of the record of `uuid`, oldest first; an empty list when there is no record.
pub(super) async fn load_attempts(ctx: &MmArc, uuid: &Uuid) -> Result<Vec<RecoveryEntry>, String> {
    store::load(ctx, uuid).await
}

/// The record as it is stored.
#[derive(Deserialize, Serialize)]
struct StoredRecord {
    uuid: Uuid,
    attempts: Vec<RecoveryEntry>,
}

#[cfg(not(target_arch = "wasm32"))]
mod store {
    use super::*;
    use mm2_io::fs::{read_json, write_json_durable};
    use std::path::PathBuf;

    /// The directory of the recovery records, beside `SWAPS/MY` (R102 item 2).
    pub(super) fn recovery_dir(ctx: &MmArc) -> PathBuf { ctx.dbdir().join("SWAPS").join("RECOVERY") }

    fn record_path(ctx: &MmArc, uuid: &Uuid) -> PathBuf { recovery_dir(ctx).join(format!("{}.json", uuid)) }

    pub(super) async fn load(ctx: &MmArc, uuid: &Uuid) -> Result<Vec<RecoveryEntry>, String> {
        let record: Option<StoredRecord> = read_json(&record_path(ctx, uuid))
            .await
            .map_err(|e| e.get_inner().to_string())?;
        Ok(record.map(|r| r.attempts).unwrap_or_default())
    }

    /// Writes the record through a temporary file that does not end in `json`, forced to stable storage before it
    /// replaces the record.
    pub(super) async fn save(ctx: &MmArc, uuid: &Uuid, attempts: &[RecoveryEntry]) -> Result<(), String> {
        std::fs::create_dir_all(recovery_dir(ctx)).map_err(|e| e.to_string())?;
        let record = StoredRecord {
            uuid: *uuid,
            attempts: attempts.to_vec(),
        };
        write_json_durable(&record, &record_path(ctx, uuid))
            .await
            .map_err(|e| e.get_inner().to_string())
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) use wasm_db::RecoveryRecordDb;

/// The browser database of the recovery records (R102 item 2): a database of its own, not a table of the swap
/// database, so that the swap database keeps its version and a build that expects that version still opens it.
#[cfg(target_arch = "wasm32")]
mod wasm_db {
    use async_trait::async_trait;
    use mm2_db::indexed_db::{DbIdentifier, DbInstance, DbUpgrader, IndexedDb, IndexedDbBuilder, InitDbResult,
                             OnUpgradeResult, TableSignature};
    use serde_json::Value as Json;
    use std::ops::Deref;
    use uuid::Uuid;

    const DB_NAME: &str = "swap_recovery";
    const DB_VERSION: u32 = 1;

    pub struct RecoveryRecordDb {
        inner: IndexedDb,
    }

    #[async_trait]
    impl DbInstance for RecoveryRecordDb {
        fn db_name() -> &'static str { DB_NAME }

        async fn init(db_id: DbIdentifier) -> InitDbResult<Self> {
            let inner = IndexedDbBuilder::new(db_id)
                .with_version(DB_VERSION)
                .with_table::<RecoveryRecordTable>()
                .build()
                .await?;
            Ok(RecoveryRecordDb { inner })
        }
    }

    impl Deref for RecoveryRecordDb {
        type Target = IndexedDb;

        fn deref(&self) -> &Self::Target { &self.inner }
    }

    /// The recovery record of one swap, under the swap's uuid.
    #[derive(Debug, Serialize, Deserialize, PartialEq)]
    pub struct RecoveryRecordTable {
        pub uuid: Uuid,
        pub record: Json,
    }

    impl TableSignature for RecoveryRecordTable {
        fn table_name() -> &'static str { "swap_recovery_record" }

        fn on_upgrade_needed(upgrader: &DbUpgrader, old_version: u32, new_version: u32) -> OnUpgradeResult<()> {
            if let (0, 1) = (old_version, new_version) {
                let table = upgrader.create_table(Self::table_name())?;
                table.create_index("uuid", true)?;
            }
            Ok(())
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod store {
    use super::wasm_db::RecoveryRecordTable;
    use super::*;
    use crate::mm2::lp_swap::SwapsContext;

    pub(super) async fn load(ctx: &MmArc, uuid: &Uuid) -> Result<Vec<RecoveryEntry>, String> {
        let swaps_ctx = SwapsContext::from_ctx(ctx)?;
        let db = swaps_ctx.recovery_record_db().await.map_err(|e| e.to_string())?;
        let transaction = db.transaction().await.map_err(|e| e.to_string())?;
        let table = transaction
            .table::<RecoveryRecordTable>()
            .await
            .map_err(|e| e.to_string())?;
        match table
            .get_item_by_unique_index("uuid", *uuid)
            .await
            .map_err(|e| e.to_string())?
        {
            Some((_id, item)) => {
                let record: StoredRecord = serde_json::from_value(item.record).map_err(|e| e.to_string())?;
                Ok(record.attempts)
            },
            None => Ok(Vec::new()),
        }
    }

    /// Writes the record in one transaction of the database of the recovery records.
    pub(super) async fn save(ctx: &MmArc, uuid: &Uuid, attempts: &[RecoveryEntry]) -> Result<(), String> {
        let record = StoredRecord {
            uuid: *uuid,
            attempts: attempts.to_vec(),
        };
        let item = RecoveryRecordTable {
            uuid: *uuid,
            record: serde_json::to_value(&record).map_err(|e| e.to_string())?,
        };
        let swaps_ctx = SwapsContext::from_ctx(ctx)?;
        let db = swaps_ctx.recovery_record_db().await.map_err(|e| e.to_string())?;
        let transaction = db.transaction().await.map_err(|e| e.to_string())?;
        let table = transaction
            .table::<RecoveryRecordTable>()
            .await
            .map_err(|e| e.to_string())?;
        table
            .replace_item_by_unique_index("uuid", *uuid, &item)
            .await
            .map_err(|e| e.to_string())?;
        transaction.wait_for_complete().await.map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use serde_json::json;

    fn refusal(started_at: u64, ended_at: u64, text: &str) -> RecoveryEntry {
        RecoveryEntry {
            started_at,
            ended_at,
            stage: Some(RecoveryStage::SearchSpend),
            broadcast: RecoveryBroadcast::None,
            action: None,
            coin: None,
            tx_hash: None,
            tx_hex: None,
            refused_before: Vec::new(),
            error: Some(text.to_owned()),
            repeats: 1,
            origin: RecoveryOrigin::Recovery,
        }
    }

    fn refund(at: u64, byte: u8) -> RecoveryEntry {
        RecoveryEntry {
            started_at: at,
            ended_at: at,
            stage: Some(RecoveryStage::RefundMyPayment),
            broadcast: RecoveryBroadcast::Accepted,
            action: Some(RecoveredSwapAction::RefundedMyPayment),
            coin: Some("RIN".to_owned()),
            tx_hash: Some(BytesJson::from(vec![byte; 32])),
            tx_hex: Some(BytesJson::from(vec![byte; 4])),
            refused_before: Vec::new(),
            error: None,
            repeats: 1,
            origin: RecoveryOrigin::Recovery,
        }
    }

    /// T44 item 6: three equal refusals in a row are one entry with `repeats` 3, the `started_at` of the first and
    /// the `ended_at` of the third; a different refusal after them is a second entry.
    #[test]
    fn equal_refusals_in_a_row_are_merged_into_one_entry() {
        let mut attempts = Vec::new();
        add_entry(&mut attempts, refusal(10, 11, "Too early to refund"));
        add_entry(&mut attempts, refusal(20, 21, "Too early to refund"));
        let merged = add_entry(&mut attempts, refusal(30, 31, "Too early to refund"));
        assert_eq!(attempts.len(), 1);
        assert_eq!(merged, attempts[0]);
        assert_eq!(
            (attempts[0].started_at, attempts[0].ended_at, attempts[0].repeats),
            (10, 31, 3)
        );

        add_entry(&mut attempts, refusal(40, 41, "Coin RIN is not activated"));
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[1], refusal(40, 41, "Coin RIN is not activated"));
    }

    /// R102 item 3: an entry with a transaction is never merged, nor is one merged into it.
    #[test]
    fn entries_with_a_transaction_are_not_merged() {
        let mut attempts = Vec::new();
        add_entry(&mut attempts, refund(10, 1));
        add_entry(&mut attempts, refund(20, 1));
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts.iter().map(|e| e.repeats).collect::<Vec<_>>(), vec![1, 1]);
    }

    /// T44 item 7: with 50 entries of which the oldest holds a transaction and the second holds none, one more entry
    /// removes the second. With every entry holding a transaction, the oldest goes.
    #[test]
    fn the_cap_removes_the_oldest_entry_without_a_transaction() {
        let mut attempts = vec![refund(0, 0)];
        for i in 1..MAX_RECOVERY_ENTRIES as u64 {
            attempts.push(refusal(i, i, &format!("refusal {i}")));
        }
        add_entry(&mut attempts, refusal(100, 100, "the new one"));
        assert_eq!(attempts.len(), MAX_RECOVERY_ENTRIES);
        assert_eq!(attempts[0], refund(0, 0));
        assert_eq!(attempts[1].error.as_deref(), Some("refusal 2"));
        assert_eq!(attempts[49].error.as_deref(), Some("the new one"));

        let mut all_with_tx: Vec<_> = (0..MAX_RECOVERY_ENTRIES as u64).map(|i| refund(i, i as u8)).collect();
        add_entry(&mut all_with_tx, refund(100, 100));
        assert_eq!(all_with_tx.len(), MAX_RECOVERY_ENTRIES);
        assert_eq!(all_with_tx[0], refund(1, 1));
        assert_eq!(all_with_tx[49], refund(100, 100));
    }

    /// R101: the line logged when an entry is recorded, whole.
    #[test]
    fn the_recorded_line_names_the_state_the_action_the_coin_and_the_transaction() {
        let uuid = Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap();
        assert_eq!(
            refusal(1, 2, "x").recorded_line(&uuid),
            "Swap 11111111-2222-3333-4444-555555555555: recovery attempt recorded: broadcast none"
        );
        let mut unknown = refund(1, 0xab);
        unknown.broadcast = RecoveryBroadcast::Unknown;
        unknown.tx_hash = None;
        unknown.tx_hex = None;
        assert_eq!(
            unknown.recorded_line(&uuid),
            "Swap 11111111-2222-3333-4444-555555555555: recovery attempt recorded: broadcast unknown, RefundedMyPayment on RIN"
        );
        assert_eq!(
            refund(1, 0xab).recorded_line(&uuid),
            format!(
                "Swap 11111111-2222-3333-4444-555555555555: recovery attempt recorded: broadcast accepted, RefundedMyPayment on RIN, transaction {}",
                "ab".repeat(32)
            )
        );
    }

    /// A version-two attempt enters no stage: an error answer without a failed send is `none` without `stage`, a send
    /// that failed is `unknown`, a refund that was broadcast is `accepted` (T44, the paragraph on version two).
    #[test]
    fn a_version_two_attempt_is_classified_without_a_stage() {
        let stages = RecoveryStages::default();
        let none = RecoveryEntry::of_attempt(5, 6, &stages, &Err("This swap is not recoverable".to_owned()));
        assert_eq!(none, RecoveryEntry {
            started_at: 5,
            ended_at: 6,
            stage: None,
            broadcast: RecoveryBroadcast::None,
            action: None,
            coin: None,
            tx_hash: None,
            tx_hex: None,
            refused_before: Vec::new(),
            error: Some("This swap is not recoverable".to_owned()),
            repeats: 1,
            origin: RecoveryOrigin::Recovery,
        });

        stages.send_failed(RecoveredSwapAction::RefundedMyPayment, "RIN", None);
        let unknown = RecoveryEntry::of_attempt(5, 6, &stages, &Err("Maker payment refund failed".to_owned()));
        assert_eq!(
            (
                unknown.stage,
                unknown.broadcast,
                unknown.action,
                unknown.coin.as_deref()
            ),
            (
                None,
                RecoveryBroadcast::Unknown,
                Some(RecoveredSwapAction::RefundedMyPayment),
                Some("RIN")
            )
        );
        assert!(unknown.tx_hash.is_none() && unknown.tx_hex.is_none());
    }

    fn ctx_in(dbdir: &std::path::Path) -> MmArc {
        MmCtxBuilder::default()
            .with_conf(json!({ "dbdir": dbdir.to_string_lossy() }))
            .into_mm_arc()
    }

    /// T44 item 8 and R102 item 2: the record is `SWAPS/RECOVERY/<uuid>.json`, no temporary file is left, and a store
    /// opened anew on the same directory answers the same entries.
    #[test]
    fn a_store_opened_anew_answers_the_same_entries() {
        let dbdir = std::env::temp_dir().join(format!("kdf-recovery-record-{}", Uuid::new_v4()));
        let uuid = Uuid::new_v4();
        let entries = vec![refusal(1, 2, "Too early to refund"), refund(3, 7)];
        {
            let ctx = ctx_in(&dbdir);
            common::block_on(store::save(&ctx, &uuid, &entries)).unwrap();
        }
        let ctx = ctx_in(&dbdir);
        assert_eq!(common::block_on(load_attempts(&ctx, &uuid)).unwrap(), entries);
        let files: Vec<String> = std::fs::read_dir(store::recovery_dir(&ctx))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files, vec![format!("{uuid}.json")]);
        assert_eq!(
            common::block_on(load_attempts(&ctx, &Uuid::new_v4())).unwrap(),
            Vec::new()
        );
        std::fs::remove_dir_all(&dbdir).ok();
    }

    /// T50: an entry stored without `origin` reads as `recovery`; every entry is written with its `origin`, and the
    /// members of R115 are written by their names.
    #[test]
    fn an_entry_without_origin_reads_as_recovery_and_origin_is_always_written() {
        let mut stored = serde_json::to_value(refund(1, 2)).unwrap();
        assert_eq!(stored["origin"], "recovery");
        stored.as_object_mut().unwrap().remove("origin");
        let read: RecoveryEntry = serde_json::from_value(stored).unwrap();
        assert_eq!(read, refund(1, 2));

        let mut sending = refund(1, 2);
        sending.broadcast = RecoveryBroadcast::Sending;
        sending.origin = RecoveryOrigin::Swap;
        sending.refused_before = vec![RefusedTx {
            tx_hash: BytesJson::from(vec![3; 32]),
            tx_hex: BytesJson::from(vec![4; 4]),
            error: "fee too low".to_owned(),
        }];
        let written = serde_json::to_value(&sending).unwrap();
        assert_eq!(written["broadcast"], "sending");
        assert_eq!(written["origin"], "swap");
        assert_eq!(
            written["refused_before"],
            json!([{ "tx_hash": "03".repeat(32), "tx_hex": "04040404", "error": "fee too low" }])
        );
        for (state, name) in [
            (RecoveryBroadcast::Refused, "refused"),
            (RecoveryBroadcast::Found, "found"),
        ] {
            sending.broadcast = state;
            assert_eq!(serde_json::to_value(&sending).unwrap()["broadcast"], name);
        }
        assert!(serde_json::to_value(refund(1, 2))
            .unwrap()
            .get("refused_before")
            .is_none());
    }

    /// T49 items 1 and 6: the recorded transactions are those of the entries with an action, a coin, a hash and a
    /// hex, newest first, whatever their origin; a `refused` entry is marked; a `refused_before` list is not among
    /// them.
    #[test]
    fn the_recorded_transactions_are_newest_first_whatever_their_origin() {
        let mut by_the_run = refund(1, 1);
        by_the_run.origin = RecoveryOrigin::Swap;
        by_the_run.broadcast = RecoveryBroadcast::Unknown;
        let mut refused = refund(2, 2);
        refused.broadcast = RecoveryBroadcast::Refused;
        refused.refused_before = vec![RefusedTx {
            tx_hash: BytesJson::from(vec![9; 32]),
            tx_hex: BytesJson::from(vec![9; 4]),
            error: "x".to_owned(),
        }];
        let attempts = vec![by_the_run, refusal(3, 3, "Too early to refund"), refused];
        let recorded = recorded_transactions(&attempts);
        assert_eq!(
            recorded
                .iter()
                .map(|r| (r.tx_hash.clone(), r.refused, r.coin.clone(), r.action))
                .collect::<Vec<_>>(),
            vec![
                (
                    BytesJson::from(vec![2; 32]),
                    true,
                    "RIN".to_owned(),
                    RecoveredSwapAction::RefundedMyPayment
                ),
                (
                    BytesJson::from(vec![1; 32]),
                    false,
                    "RIN".to_owned(),
                    RecoveredSwapAction::RefundedMyPayment
                ),
            ]
        );
        assert!(recorded_transactions(&[]).is_empty());
    }

    /// T50, last sentence: two writes to the record of one swap that are started together both end up in it.
    #[test]
    fn two_writes_started_together_both_end_up_in_the_record() {
        let dbdir = std::env::temp_dir().join(format!("kdf-recovery-record-{}", Uuid::new_v4()));
        let ctx = ctx_in(&dbdir);
        let uuid = Uuid::new_v4();
        common::block_on(async {
            futures::join!(
                record_attempt(&ctx, &uuid, refund(1, 1)),
                record_run_send_failure(
                    &ctx,
                    &uuid,
                    RecoveredSwapAction::SpentOtherPayment,
                    "KMD",
                    Some(TransactionEnum::from(coins::utxo::UtxoTx::default())),
                    "the claim failed",
                ),
                record_attempt(&ctx, &uuid, refund(3, 3)),
            )
        });
        let entries = common::block_on(load_attempts(&ctx, &uuid)).unwrap();
        assert_eq!(entries.len(), 3, "{entries:?}");
        assert!(entries.contains(&refund(1, 1)) && entries.contains(&refund(3, 3)));
        assert!(!RECORD_LOCKS.lock().contains_key(&uuid), "the lock left the map");
        assert!(entries.iter().any(|e| e.origin == RecoveryOrigin::Swap
            && e.error.as_deref() == Some("the claim failed")
            && e.coin.as_deref() == Some("KMD")));
        std::fs::remove_dir_all(&dbdir).ok();
    }
}
