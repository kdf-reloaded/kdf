//! The recovery record of a swap (CRD ch.51 §51.6H, R101 and R102).
//!
//! Each call of `recover_funds_of_swap` that finds the saved record of a swap is one attempt. When the attempt ends,
//! one entry is written to the swap's recovery record, which is kept apart from the saved swap: in a native build the
//! file `SWAPS/RECOVERY/<uuid>.json` of the node's database directory, in a browser build the database
//! `swap_recovery` of its own, so the swap database and its version stay as they are. The record is never an event of the swap, and the saved swap is never written by an attempt (R76).

use super::{RecoveredSwap, RecoveredSwapAction, RecoveryStage, RecoveryStages};
use common::log::{error, info};
use common::now_ms;
use mm2_core::mm_ctx::MmArc;
use rpc::v1::types::Bytes as BytesJson;
use std::future::Future;
use std::sync::Arc;
use uuid::Uuid;

/// A record holds at most this many entries (R102 item 4).
pub(super) const MAX_RECOVERY_ENTRIES: usize = 50;

/// Whether an attempt may have put a transaction on the network (R101 item 3).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RecoveryBroadcast {
    /// The attempt built and sent nothing.
    None,
    /// The send returned its transaction: a node accepted the broadcast.
    Accepted,
    /// A send was begun and the attempt ended with an error or at the total bound: a transaction may have reached
    /// the network.
    Unknown,
}

impl RecoveryBroadcast {
    fn name(self) -> &'static str {
        match self {
            RecoveryBroadcast::None => "none",
            RecoveryBroadcast::Accepted => "accepted",
            RecoveryBroadcast::Unknown => "unknown",
        }
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<String>,
    pub(super) repeats: u32,
}

impl RecoveryEntry {
    /// The entry of an attempt that ran from `started_at` to `ended_at` (milliseconds since the epoch), with the
    /// tracker it ran with and the answer of the call (R101).
    pub(super) fn of_attempt(
        started_at: u64,
        ended_at: u64,
        stages: &RecoveryStages,
        answer: &Result<RecoveredSwap, String>,
    ) -> RecoveryEntry {
        let mut entry = RecoveryEntry {
            started_at,
            ended_at,
            stage: stages.last_stage(),
            broadcast: RecoveryBroadcast::None,
            action: None,
            coin: None,
            tx_hash: None,
            tx_hex: None,
            error: None,
            repeats: 1,
        };
        match answer {
            Ok(recovered) => {
                entry.broadcast = RecoveryBroadcast::Accepted;
                entry.action = Some(recovered.action);
                entry.coin = Some(recovered.coin.clone());
                entry.tx_hash = Some(recovered.transaction.tx_hash());
                entry.tx_hex = Some(BytesJson::from(recovered.transaction.tx_hex()));
            },
            Err(text) => {
                entry.error = Some(text.clone());
                if let Some(send) = stages.send_attempt() {
                    entry.broadcast = RecoveryBroadcast::Unknown;
                    entry.action = Some(send.action);
                    entry.coin = Some(send.coin);
                    if let Some(tx) = send.kept_tx {
                        entry.tx_hash = Some(tx.tx_hash());
                        entry.tx_hex = Some(BytesJson::from(tx.tx_hex()));
                    }
                }
            },
        }
        entry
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

/// Adds `entry` to the record of `uuid` and writes it. A record that cannot be read or written is logged with one
/// error line naming the uuid and the reason; the caller's answer does not change (R102 item 5).
pub(super) async fn record_attempt(ctx: &MmArc, uuid: &Uuid, entry: RecoveryEntry) {
    let written = async {
        let mut attempts = store::load(ctx, uuid).await?;
        let recorded = add_entry(&mut attempts, entry);
        store::save(ctx, uuid, &attempts).await?;
        Ok::<_, String>(recorded)
    }
    .await;
    match written {
        Ok(recorded) => {
            let line = recorded.recorded_line(uuid);
            note_logged(&line);
            info!("{}", line);
        },
        Err(reason) => {
            let line = format!("Swap {}: the recovery attempt could not be recorded: {}", uuid, reason);
            note_logged(&line);
            error!("{}", line);
        },
    }
}

/// Runs one attempt of `recover_funds_of_swap` for `uuid` and writes its entry before the answer is given (R101). The
/// answer is the one `work` gives, whether or not the entry could be written.
pub(super) async fn recorded_attempt<F, Fut>(ctx: &MmArc, uuid: Uuid, work: F) -> Result<RecoveredSwap, String>
where
    F: FnOnce(Arc<RecoveryStages>) -> Fut,
    Fut: Future<Output = Result<RecoveredSwap, String>>,
{
    let started_at = now_ms();
    let stages = Arc::new(RecoveryStages::default());
    let answer = work(stages.clone()).await;
    let entry = RecoveryEntry::of_attempt(started_at, now_ms(), &stages, &answer);
    record_attempt(ctx, &uuid, entry).await;
    answer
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
            error: Some(text.to_owned()),
            repeats: 1,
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
            error: None,
            repeats: 1,
        }
    }

    /// T39 item 6: three equal refusals in a row are one entry with `repeats` 3, the `started_at` of the first and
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

    /// T39 item 7: with 50 entries of which the oldest holds a transaction and the second holds none, one more entry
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
    /// that failed is `unknown`, a refund that was broadcast is `accepted` (T39, the paragraph on version two).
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
            error: Some("This swap is not recoverable".to_owned()),
            repeats: 1,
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

    /// T39 item 8 and R102 item 2: the record is `SWAPS/RECOVERY/<uuid>.json`, no temporary file is left, and a store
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
}
