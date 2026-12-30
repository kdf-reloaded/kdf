//! The recovery record of a swap (CRD ch.51 §51.6H, R101 and R102).
//!
//! Each call of `recover_funds_of_swap` that finds the saved record of a swap is one attempt. When the attempt ends,
//! one entry is written to the swap's recovery record, which is kept apart from the saved swap: in a native build the
//! file `SWAPS/RECOVERY/<uuid>.json` of the node's database directory, in a browser build the database
//! `swap_recovery` of its own, so the swap database and its version stay as they are. The record is never an event of the swap, and the saved swap is never written by an attempt (R76).

use super::{RecoveredSwap, RecoveredSwapAction, RecoveryStage, RecoveryStages};
use coins::broadcast_watch::{watch_broadcasts, BroadcastOutcome, BroadcastWatcher};
use coins::one_host_refund::{within, OneHostScope};
use coins::{Transaction, TransactionEnum};
use common::log::{error, id_for_log, info, warn};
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

/// A record holds at most this many entries of the variants of a claim that the swap's own run sent while it raised
/// the claim's fee ([`record_claim_variant`]; plan `legacy-claim-finality-and-fee-raise`, part 3). A 4 h lock time
/// gives about 52 raises, and the cap of the fee usually stops them sooner; 40 leaves room for the other entries
/// within [`MAX_RECOVERY_ENTRIES`], and a restart needs only the newest variant.
pub(super) const MAX_CLAIM_VARIANT_ENTRIES: usize = 40;

/// Whether an attempt may have put a transaction on the network (R101 item 3, R115, R117).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RecoveryBroadcast {
    /// The attempt built and sent nothing.
    None,
    /// A send path handed over its transaction and the attempt has not ended (R115 item 1).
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
    /// When the node saw the transaction of the entry confirmed, in milliseconds since the epoch: a claim that the
    /// taker's confirm stage or the check of a finished swap found confirmed ([`record_confirmed_claim`]). Absent in
    /// every other entry and in an entry written by an older build.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) confirmed_at: Option<u64>,
    /// Whether a read of the attempt took the answer of a single host toward the send of the refund of the own
    /// payment, because fewer than two hosts answered (CRD ch.51 §51.6G, status note of 2026-12-19). Stored only when
    /// `true`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(super) sent_on_one_host: bool,
}

fn is_false(value: &bool) -> bool { !*value }

impl RecoveryEntry {
    /// The entry of an attempt that ran from `started_at` to `ended_at` (milliseconds since the epoch), with the
    /// tracker it ran with and the answer of the call (R101). What a send path handed over decides between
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
            confirmed_at: None,
            sent_on_one_host: false,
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

    /// The entry written when a send path hands over `tx` (R115 item 1): `sending`, with the stage and the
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
            confirmed_at: None,
            sent_on_one_host: false,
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

/// Logs `line` at `warn` (and keeps it for the tests).
pub(super) fn log_warn(line: String) {
    note_logged(&line);
    warn!("{}", line);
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

/// The side of an attempt that the send paths hand over to (R114, R115). Each built transaction is written
/// as the attempt's `sending` entry before its broadcast; the entry of the end of the attempt takes its place.
struct AttemptWatcher {
    ctx: MmArc,
    uuid: Uuid,
    started_at: u64,
    stages: Arc<RecoveryStages>,
    /// The scope of the attempt's reads, which counts the reads that took a single host's answer.
    one_host: Arc<OneHostScope>,
    /// The entry this attempt last wrote, for the next write to take its place.
    written: Mutex<Option<RecoveryEntry>>,
}

impl BroadcastWatcher for AttemptWatcher {
    fn built(&self, tx: TransactionEnum) -> BoxFuture<'static, ()> {
        let refused_before = self.stages.hand_over_built(tx.clone());
        let mut entry = RecoveryEntry::sending(self.started_at, &self.stages, &tx, refused_before);
        entry.sent_on_one_host = sent_on_one_host(&entry, &self.one_host);
        let replaces = self.written.lock().replace(entry.clone());
        let (ctx, uuid) = (self.ctx.clone(), self.uuid);
        Box::pin(async move { write_entry(&ctx, &uuid, entry, replaces).await })
    }

    fn outcome(&self, outcome: BroadcastOutcome) { self.stages.hand_over_outcome(outcome); }
}

/// Whether `entry` of an attempt whose reads ran in `scope` carries `sent_on_one_host`: only a refund of the own
/// payment does, sent or not, once a read of the attempt took a single host's answer. A claim, and an attempt that
/// tried no send, never do.
fn sent_on_one_host(entry: &RecoveryEntry, scope: &OneHostScope) -> bool {
    scope.single_answers() > 0 && entry.action == Some(RecoveredSwapAction::RefundedMyPayment)
}

/// Runs one attempt of `recover_funds_of_swap` for `uuid` with the tracker `stages` and writes its entry before the
/// answer is given (R101). An attempt of a legacy swap is run with its watcher scoped, so that a send path that
/// hands over writes the entry before its broadcast (R115), and inside a relaxing scope of
/// [`coins::one_host_refund`]: a read of the refund of the own payment may take a single host's answer (CRD ch.51
/// §51.6G, status note of 2026-12-19). An attempt of a swap of version two ([`RecoveryStages::for_v2`]) runs inside
/// the relaxing scope as well, without a watcher. The entry of a refund attempt that took one carries
/// `sent_on_one_host` ([`sent_on_one_host`]), and one warning is logged for every attempt that took one. Such an
/// entry, and the entry of an attempt of a swap of version two that holds a claim not confirmed yet
/// ([`is_unconfirmed_claim`]), are noted for the follow-up. The answer is the one `work` gives, whether or not an
/// entry could be written.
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
    let one_host = OneHostScope::relaxing();
    let watcher = Arc::new(AttemptWatcher {
        ctx: ctx.clone(),
        uuid,
        started_at,
        stages: stages.clone(),
        one_host: one_host.clone(),
        written: Mutex::new(None),
    });
    let answer = if stages.watches_broadcasts() {
        watch_broadcasts(watcher.clone(), within(one_host.clone(), work(stages.clone()))).await
    } else if stages.relaxes_reads() {
        // An attempt of a swap of version two: the relaxing scope without the watcher, whose `sending` entry would
        // lack the action and the coin, since its send paths enter no stage.
        within(one_host.clone(), work(stages.clone())).await
    } else {
        work(stages.clone()).await
    };
    let mut entry = RecoveryEntry::of_attempt(started_at, now_ms(), &stages, &answer);
    entry.sent_on_one_host = sent_on_one_host(&entry, &one_host);
    if one_host.single_answers() > 0 {
        warn_one_host(&uuid, entry.coin.as_deref());
    }
    let replaces = watcher.written.lock().take();
    // A claim of an attempt of a swap of version two is read by the follow-up until an agreed read shows it
    // confirmed (CRD ch.52, the status note of 2026-12-22 after R34, item 8); the browser build has no such read.
    // The claim of an attempt of a legacy swap is not noted: the follow-up reads no claim of a legacy swap.
    let v2_claim = cfg!(not(target_arch = "wasm32")) && stages.is_v2_attempt() && is_unconfirmed_claim(&entry);
    let followed = entry.sent_on_one_host || v2_claim;
    write_entry(ctx, &uuid, entry, replaces).await;
    if followed {
        super::one_host_followup::note_new_entry(ctx, uuid);
    }
    answer
}

/// The text of the warning of an attempt whose reads took a single host's answer: it names the swap, the coin when
/// the attempt knows it, and how many hosts answered, and no host.
pub(super) fn one_host_warning(uuid: &Uuid, coin: Option<&str>) -> String {
    let coin = coin.map(|coin| format!(" on {coin}")).unwrap_or_default();
    format!(
        "Swap {}: a read of the refund{} took the answer of one host, the only one that answered where two are \
         needed; the refund counts as done only once agreed reads confirm it",
        id_for_log(uuid),
        coin
    )
}

/// Logs the warning of [`one_host_warning`] (and keeps it for the tests).
pub(super) fn warn_one_host(uuid: &Uuid, coin: Option<&str>) { log_warn(one_host_warning(uuid, coin)) }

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
    write_entry(ctx, uuid, entry_of_run(action, coin, &*tx, event_text), None).await
}

/// [`record_run_send_failure`] for a refund of the own payment; its entry carries `sent_on_one_host` when a read of
/// the attempt took a single host's answer (`sent_on_one_host`).
pub(super) async fn record_run_refund_failure(
    ctx: &MmArc,
    uuid: &Uuid,
    coin: &str,
    kept_tx: Option<TransactionEnum>,
    event_text: &str,
    sent_on_one_host: bool,
) {
    let Some(tx) = kept_tx else {
        return;
    };
    let mut entry = entry_of_run(RecoveredSwapAction::RefundedMyPayment, coin, &*tx, event_text);
    entry.sent_on_one_host = sent_on_one_host;
    write_entry(ctx, uuid, entry, None).await;
    if sent_on_one_host {
        super::one_host_followup::note_new_entry(ctx, *uuid);
    }
}

/// The entry of a refund `tx` of the own payment that the swap's own run sent on one host's answer and a server
/// accepted (CRD ch.51 §51.6G, status note of 2026-12-19, item 8): origin `swap`, `broadcast` `accepted`, with
/// `sent_on_one_host`. The follow-up of such refunds learns of it at once.
pub(super) async fn record_run_refund_on_one_host(ctx: &MmArc, uuid: &Uuid, coin: &str, tx: &TransactionEnum) {
    write_run_refund_on_one_host(ctx, uuid, run_refund_on_one_host(coin, &**tx)).await
}

/// The entry of [`record_run_refund_on_one_host`] for the refund `tx` on `coin`, of any transaction type (a swap of
/// version two holds the transaction of its coin).
pub(super) fn run_refund_on_one_host(coin: &str, tx: &dyn Transaction) -> RecoveryEntry {
    let mut entry = entry_of_run(RecoveredSwapAction::RefundedMyPayment, coin, tx, "");
    entry.broadcast = RecoveryBroadcast::Accepted;
    entry.error = None;
    entry.sent_on_one_host = true;
    entry
}

/// Writes `entry`, built by [`run_refund_on_one_host`], to the record of `uuid` and tells the follow-up of it.
pub(super) async fn write_run_refund_on_one_host(ctx: &MmArc, uuid: &Uuid, entry: RecoveryEntry) {
    write_entry(ctx, uuid, entry, None).await;
    super::one_host_followup::note_new_entry(ctx, *uuid);
}

/// The entry of a claim or a refund `tx` that the swap's own run could not send.
fn entry_of_run(action: RecoveredSwapAction, coin: &str, tx: &dyn Transaction, text: &str) -> RecoveryEntry {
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
        confirmed_at: None,
        sent_on_one_host: false,
    }
}

/// Whether the entry is a claim of the swap's own run on `coin`.
fn is_claim_of_run(entry: &RecoveryEntry, coin: &str) -> bool {
    entry.origin == RecoveryOrigin::Swap
        && entry.action == Some(RecoveredSwapAction::SpentOtherPayment)
        && entry.coin.as_deref() == Some(coin)
}

/// Whether the entry is a variant of a claim that the swap's own run sent on `coin` ([`record_claim_variant`]).
fn is_claim_variant_of_run(entry: &RecoveryEntry, coin: &str) -> bool {
    is_claim_of_run(entry, coin) && entry.broadcast == RecoveryBroadcast::Accepted
}

/// Whether the entry is a claim of the swap's own run on `coin` other than a variant of [`record_claim_variant`]:
/// the entries [`record_taker_claim_failure`] counts.
fn is_other_claim_of_run(entry: &RecoveryEntry, coin: &str) -> bool {
    is_claim_of_run(entry, coin) && entry.broadcast != RecoveryBroadcast::Accepted
}

/// Writes `tx`, a variant of the claim on `coin` that the swap's own run sent (a replacement with a higher fee, or a
/// new claim at another nonce), to the record of `uuid` (plan `legacy-claim-finality-and-fee-raise`, part 3): an entry
/// of origin `swap` and `broadcast` `accepted`, with its hash and bytes, so that a restart, `my_swap_recovery_status`
/// and the recovery see every variant. An entry of the same transaction is not written twice. At
/// [`MAX_CLAIM_VARIANT_ENTRIES`] such entries the oldest of them gives way to the new one.
pub(super) async fn record_claim_variant(ctx: &MmArc, uuid: &Uuid, coin: &str, tx: &TransactionEnum) {
    // The claim read from the HTLC record was never sent: there is no variant to keep.
    if tx.is_claim_from_record() {
        return;
    }
    let at = now_ms();
    let entry = RecoveryEntry {
        started_at: at,
        ended_at: at,
        stage: Some(RecoveryStage::SpendOtherPayment),
        broadcast: RecoveryBroadcast::Accepted,
        action: Some(RecoveredSwapAction::SpentOtherPayment),
        coin: Some(coin.to_owned()),
        tx_hash: Some(tx.tx_hash()),
        tx_hex: Some(BytesJson::from(tx.tx_hex())),
        refused_before: Vec::new(),
        error: None,
        repeats: 1,
        origin: RecoveryOrigin::Swap,
        confirmed_at: None,
        sent_on_one_host: false,
    };
    change_record(ctx, uuid, |attempts| add_claim_variant_entry(attempts, coin, entry)).await
}

/// Adds `entry`, a variant of a claim of the swap's own run on `coin`, under the rules of [`record_claim_variant`], and
/// returns the entry as the record holds it afterwards.
pub(super) fn add_claim_variant_entry(
    attempts: &mut Vec<RecoveryEntry>,
    coin: &str,
    entry: RecoveryEntry,
) -> RecoveryEntry {
    if let Some(held) = attempts.iter().rev().find(|held| held.tx_hash == entry.tx_hash) {
        return held.clone();
    }
    while attempts
        .iter()
        .filter(|held| is_claim_variant_of_run(held, coin))
        .count()
        >= MAX_CLAIM_VARIANT_ENTRIES
    {
        let Some(oldest) = attempts.iter().position(|held| is_claim_variant_of_run(held, coin)) else {
            break;
        };
        attempts.remove(oldest);
    }
    add_entry(attempts, entry)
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
    let entry = entry_of_run(RecoveredSwapAction::SpentOtherPayment, coin, &*tx, text);
    change_record(ctx, uuid, |attempts| add_taker_claim_entry(attempts, coin, entry)).await
}

/// Adds `entry`, a failed claim of a taker's own run on `coin`, under the rules of [`record_taker_claim_failure`],
/// and returns the entry as the record holds it afterwards.
fn add_taker_claim_entry(attempts: &mut Vec<RecoveryEntry>, coin: &str, entry: RecoveryEntry) -> RecoveryEntry {
    let newest = attempts.iter_mut().rev().find(|held| is_other_claim_of_run(held, coin));
    if let Some(newest) = newest.filter(|held| held.tx_hex == entry.tx_hex) {
        newest.ended_at = entry.ended_at;
        newest.error = entry.error;
        newest.repeats = newest.repeats.saturating_add(1);
        return newest.clone();
    }
    while attempts.iter().filter(|held| is_other_claim_of_run(held, coin)).count() >= MAX_TAKER_CLAIM_ENTRIES {
        let Some(oldest) = attempts.iter().position(|held| is_other_claim_of_run(held, coin)) else {
            break;
        };
        attempts.remove(oldest);
    }
    add_entry(attempts, entry)
}

/// Whether the entry is a claim on `coin`, whoever wrote it: the swap's own run or a call of `recover_funds_of_swap`.
fn is_claim_on(entry: &RecoveryEntry, coin: &str) -> bool {
    entry.action == Some(RecoveredSwapAction::SpentOtherPayment) && entry.coin.as_deref() == Some(coin)
}

/// The bytes of the newest claim on `coin` that the record of `uuid` holds, of any origin: a claim that the swap's own
/// run could not send, or one that a call of `recover_funds_of_swap` built, which may still wait in a pool. A run asks
/// about it before it signs a claim of its own.
pub(super) async fn newest_kept_claim(ctx: &MmArc, uuid: &Uuid, coin: &str) -> Result<Option<Vec<u8>>, String> {
    let attempts = store::load(ctx, uuid).await?;
    Ok(attempts
        .into_iter()
        .rev()
        .filter(|entry| is_claim_on(entry, coin))
        .find_map(|entry| entry.tx_hex)
        .map(|bytes| bytes.0))
}

/// The bytes of the newest claim on `coin` of the record of `uuid`, of any origin, that is another transaction than
/// `recorded` and whose entry ended after `after` (milliseconds since the epoch). The confirm stage of a taker asks
/// about it besides its recorded claim.
pub(super) async fn newest_claim_after(
    ctx: &MmArc,
    uuid: &Uuid,
    coin: &str,
    recorded: &BytesJson,
    after: u64,
) -> Result<Option<Vec<u8>>, String> {
    let attempts = store::load(ctx, uuid).await?;
    Ok(attempts
        .into_iter()
        .rev()
        .filter(|entry| is_claim_on(entry, coin) && entry.tx_hash.as_ref() != Some(recorded) && entry.ended_at > after)
        .find_map(|entry| entry.tx_hex)
        .map(|bytes| bytes.0))
}

/// [`newest_claim_after`] with the moment the entry ended, in milliseconds since the epoch: the newest variant of a
/// claim that a stage raising the claim's fee starts from after a restart (plan `legacy-claim-finality-and-fee-raise`,
/// part 3).
pub(super) async fn newest_claim_entry_after(
    ctx: &MmArc,
    uuid: &Uuid,
    coin: &str,
    recorded: &BytesJson,
    after: u64,
) -> Result<Option<(Vec<u8>, u64)>, String> {
    let attempts = store::load(ctx, uuid).await?;
    Ok(attempts
        .into_iter()
        .rev()
        .filter(|entry| is_claim_on(entry, coin) && entry.tx_hash.as_ref() != Some(recorded) && entry.ended_at > after)
        .find_map(|entry| entry.tx_hex.map(|bytes| (bytes.0, entry.ended_at))))
}

/// Notes in the record of `uuid` that the claim `claim` on `coin` is confirmed, at `now` (milliseconds since the
/// epoch): the transaction that really confirmed, which a wallet is shown as the money a failed swap got later
/// ([`recovered_later_of`]).
///
/// The entry that holds the transaction is found by its hash and changed in one step under the lock of the record: it
/// becomes `found`, with `confirmed_at`, and without `error`; its `origin` stays. Its `ended_at` stays when it was
/// `accepted` or `found`, and becomes `now` otherwise. Without such an entry one of origin `swap` is added. A second
/// write of the same claim changes nothing. A record that cannot be read or written is logged, as every write is.
pub(super) async fn record_confirmed_claim(
    ctx: &MmArc,
    uuid: &Uuid,
    coin: &str,
    claim: &super::TransactionIdentifier,
    now: u64,
) {
    change_record(ctx, uuid, |attempts| confirm_claim_entry(attempts, coin, claim, now)).await
}

/// The change of [`record_confirmed_claim`], and the entry as the record holds it afterwards.
fn confirm_claim_entry(
    attempts: &mut Vec<RecoveryEntry>,
    coin: &str,
    claim: &super::TransactionIdentifier,
    now: u64,
) -> RecoveryEntry {
    confirm_entry(attempts, RecoveredSwapAction::SpentOtherPayment, coin, claim, now)
}

/// Notes in the record of `uuid` that the refund `refund` of the own payment on `coin` is confirmed, at `now`
/// (milliseconds since the epoch), as [`record_confirmed_claim`] notes a claim: the refund counterpart of it, for a
/// refund that was sent on one host's answer and is then confirmed under the normal rule (CRD ch.51 §51.6G, status
/// note of 2026-12-19, item 9). A second write of the same refund changes nothing.
pub(super) async fn record_confirmed_refund(
    ctx: &MmArc,
    uuid: &Uuid,
    coin: &str,
    refund: &super::TransactionIdentifier,
    now: u64,
) {
    change_record(ctx, uuid, |attempts| confirm_refund_entry(attempts, coin, refund, now)).await
}

/// The change of [`record_confirmed_refund`], and the entry as the record holds it afterwards.
fn confirm_refund_entry(
    attempts: &mut Vec<RecoveryEntry>,
    coin: &str,
    refund: &super::TransactionIdentifier,
    now: u64,
) -> RecoveryEntry {
    confirm_entry(attempts, RecoveredSwapAction::RefundedMyPayment, coin, refund, now)
}

/// The change of a confirmed claim or refund `tx` of `action` on `coin`: the entry that holds the transaction becomes
/// `found` with `confirmed_at`, or one of origin `swap` is added.
fn confirm_entry(
    attempts: &mut Vec<RecoveryEntry>,
    action: RecoveredSwapAction,
    coin: &str,
    claim: &super::TransactionIdentifier,
    now: u64,
) -> RecoveryEntry {
    let held = attempts
        .iter_mut()
        .rev()
        .find(|entry| entry.tx_hash.as_ref() == Some(&claim.tx_hash));
    if let Some(entry) = held {
        if !matches!(entry.broadcast, RecoveryBroadcast::Accepted | RecoveryBroadcast::Found) {
            entry.ended_at = now;
        }
        entry.broadcast = RecoveryBroadcast::Found;
        entry.error = None;
        entry.confirmed_at.get_or_insert(now);
        return entry.clone();
    }
    let stage = match action {
        RecoveredSwapAction::SpentOtherPayment => RecoveryStage::SpendOtherPayment,
        RecoveredSwapAction::RefundedMyPayment => RecoveryStage::RefundMyPayment,
    };
    let entry = RecoveryEntry {
        started_at: now,
        ended_at: now,
        stage: Some(stage),
        broadcast: RecoveryBroadcast::Found,
        action: Some(action),
        coin: Some(coin.to_owned()),
        tx_hash: Some(claim.tx_hash.clone()),
        tx_hex: Some(claim.tx_hex.clone()),
        refused_before: Vec::new(),
        error: None,
        repeats: 1,
        origin: RecoveryOrigin::Swap,
        confirmed_at: Some(now),
        sent_on_one_host: false,
    };
    add_entry(attempts, entry)
}

/// What a wallet is shown of a swap that ended as failed and got its money later: the member `recovered_later` of the
/// answers that carry a legacy swap. It is computed when an answer is built and is never part of the saved swap. The
/// times are in milliseconds since the epoch.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RecoveredLater {
    pub action: RecoveredSwapAction,
    pub coin: String,
    pub tx_hash: BytesJson,
    /// When the transaction was accepted or found.
    pub timestamp: u64,
    /// When the node saw it confirmed; absent when the node has not seen that.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmed_at: Option<u64>,
}

/// The member `recovered_later` from the entries `attempts` of a swap that is finished and failed. With
/// `without_claims` (a taker whose maker refunded its payment) no claim entry is taken. Of the other entries with an
/// action, a coin and a transaction, the newest one with `confirmed_at` is taken, otherwise the newest `accepted` or
/// `found` one; `None` when there is none. An entry with `sent_on_one_host` is taken only once it has `confirmed_at`.
pub(super) fn recovered_later_of(attempts: &[RecoveryEntry], without_claims: bool) -> Option<RecoveredLater> {
    let shown: Vec<&RecoveryEntry> = attempts
        .iter()
        .filter(|entry| !(without_claims && entry.action == Some(RecoveredSwapAction::SpentOtherPayment)))
        .filter(|entry| !(entry.sent_on_one_host && entry.confirmed_at.is_none()))
        .filter(|entry| entry.action.is_some() && entry.coin.is_some() && entry.tx_hash.is_some())
        .collect();
    let entry = shown
        .iter()
        .rev()
        .find(|entry| entry.confirmed_at.is_some())
        .or_else(|| {
            shown
                .iter()
                .rev()
                .find(|entry| matches!(entry.broadcast, RecoveryBroadcast::Accepted | RecoveryBroadcast::Found))
        })?;
    Some(RecoveredLater {
        action: entry.action?,
        coin: entry.coin.clone()?,
        tx_hash: entry.tx_hash.clone()?,
        timestamp: entry.ended_at,
        confirmed_at: entry.confirmed_at,
    })
}

/// The member `recovered_later` of an answer that carries `swap`, a legacy swap: present for a swap that is finished,
/// that failed and whose recovery record holds such an entry ([`recovered_later_of`]). The record is read for such a
/// swap only. A record that cannot be read gives no member and one log line; the answer is given all the same.
pub(super) async fn recovered_later_for_answer(ctx: &MmArc, swap: &super::SavedSwap) -> Option<RecoveredLater> {
    if !swap.is_finished() || swap.is_finished_and_success() {
        return None;
    }
    let uuid = swap.uuid();
    match store::load(ctx, uuid).await {
        Ok(attempts) => recovered_later_of(&attempts, refunded_to_the_maker(swap)),
        Err(reason) => {
            log_error(format!(
                "Swap {}: the recovery record could not be read, so the answer has no member recovered_later: {}",
                uuid, reason
            ));
            None
        },
    }
}

/// Whether `swap` is a taker swap whose saved swap says that the maker refunded its payment.
pub(super) fn refunded_to_the_maker(swap: &super::SavedSwap) -> bool {
    match swap {
        super::SavedSwap::Taker(taker) => taker
            .maker_payment_settled
            .as_ref()
            .is_some_and(|settled| settled.result == super::MakerPaymentSettlement::Refunded),
        super::SavedSwap::Maker(_) => false,
    }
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

/// The refunds of `attempts` that were sent on one host's answer and are not confirmed yet, newest first: entries of
/// a refund of the own payment with `sent_on_one_host`, a coin and a transaction, and without `confirmed_at`.
pub(super) fn unconfirmed_one_host_refunds(attempts: &[RecoveryEntry]) -> Vec<RecordedTx> {
    let pending: Vec<RecoveryEntry> = attempts
        .iter()
        .filter(|entry| entry.sent_on_one_host && entry.confirmed_at.is_none())
        .filter(|entry| entry.action == Some(RecoveredSwapAction::RefundedMyPayment))
        .cloned()
        .collect();
    recorded_transactions(&pending)
}

/// Whether `entry` is a claim of the counterparty's payment with a coin and a recorded transaction (hash and bytes)
/// and without `confirmed_at`, whatever its `broadcast`.
pub(super) fn is_unconfirmed_claim(entry: &RecoveryEntry) -> bool {
    entry.action == Some(RecoveredSwapAction::SpentOtherPayment)
        && entry.confirmed_at.is_none()
        && entry.coin.is_some()
        && entry.tx_hash.is_some()
        && entry.tx_hex.is_some()
}

/// The claims of `attempts` that are not confirmed yet ([`is_unconfirmed_claim`]), newest first.
pub(super) fn unconfirmed_claims(attempts: &[RecoveryEntry]) -> Vec<RecordedTx> {
    let pending: Vec<RecoveryEntry> = attempts
        .iter()
        .filter(|entry| is_unconfirmed_claim(entry))
        .cloned()
        .collect();
    recorded_transactions(&pending)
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
            confirmed_at: None,
            sent_on_one_host: false,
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
            confirmed_at: None,
            sent_on_one_host: false,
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
            confirmed_at: None,
            sent_on_one_host: false,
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

    fn claim(byte: u8) -> super::super::TransactionIdentifier {
        super::super::TransactionIdentifier {
            tx_hex: BytesJson::from(vec![byte; 4]),
            tx_hash: BytesJson::from(vec![byte; 32]),
            chain_refund: None,
        }
    }

    fn claim_entry(at: u64, byte: u8, broadcast: RecoveryBroadcast, origin: RecoveryOrigin) -> RecoveryEntry {
        let mut entry = refund(at, byte);
        entry.stage = Some(RecoveryStage::SpendOtherPayment);
        entry.action = Some(RecoveredSwapAction::SpentOtherPayment);
        entry.broadcast = broadcast;
        entry.origin = origin;
        if broadcast != RecoveryBroadcast::Accepted {
            entry.error = Some("the send failed".to_owned());
        }
        entry
    }

    /// A confirmed claim found among the entries: the entry becomes `found`, without `error`, with `confirmed_at`, and
    /// keeps its origin. Its `ended_at` stays for an `accepted` or `found` entry and becomes the time of the find
    /// otherwise. A second write of the same claim changes nothing.
    #[test]
    fn a_confirmed_claim_changes_its_entry_once() {
        let cases = [
            (RecoveryBroadcast::Accepted, RecoveryOrigin::Recovery, 10),
            (RecoveryBroadcast::Found, RecoveryOrigin::Recovery, 10),
            (RecoveryBroadcast::Unknown, RecoveryOrigin::Swap, 500),
            (RecoveryBroadcast::Refused, RecoveryOrigin::Recovery, 500),
            (RecoveryBroadcast::Sending, RecoveryOrigin::Recovery, 500),
        ];
        for (broadcast, origin, ended_at) in cases {
            let mut attempts = vec![claim_entry(10, 7, broadcast, origin), refund(20, 8)];
            let written = confirm_claim_entry(&mut attempts, "RIN", &claim(7), 500);
            assert_eq!(attempts.len(), 2, "{broadcast:?}");
            assert_eq!(written, attempts[0]);
            let entry = &attempts[0];
            assert_eq!(
                (
                    entry.broadcast,
                    entry.error.clone(),
                    entry.origin,
                    entry.ended_at,
                    entry.confirmed_at
                ),
                (RecoveryBroadcast::Found, None, origin, ended_at, Some(500)),
                "{broadcast:?}"
            );
            let once = attempts.clone();
            confirm_claim_entry(&mut attempts, "RIN", &claim(7), 900);
            assert_eq!(attempts, once, "{broadcast:?}");
        }
    }

    /// A confirmed claim that no entry holds is added as an entry of the swap's own run.
    #[test]
    fn a_confirmed_claim_without_an_entry_is_added() {
        let mut attempts = vec![refund(20, 8)];
        confirm_claim_entry(&mut attempts, "RIN", &claim(7), 500);
        assert_eq!(attempts.len(), 2);
        let added = &attempts[1];
        assert_eq!(
            (
                added.broadcast,
                added.action,
                added.coin.as_deref(),
                added.origin,
                added.confirmed_at,
                added.ended_at
            ),
            (
                RecoveryBroadcast::Found,
                Some(RecoveredSwapAction::SpentOtherPayment),
                Some("RIN"),
                RecoveryOrigin::Swap,
                Some(500),
                500
            )
        );
        assert_eq!(added.tx_hash, Some(claim(7).tx_hash));
    }

    /// The entry shown as what a failed swap got later: the newest one with `confirmed_at`, otherwise the newest
    /// `accepted` or `found` one; claims left out for a taker whose maker refunded its payment; the time is `ended_at`.
    #[test]
    fn the_entry_shown_as_recovered_later() {
        let unknown = claim_entry(5, 1, RecoveryBroadcast::Unknown, RecoveryOrigin::Swap);
        assert_eq!(recovered_later_of(std::slice::from_ref(&unknown), false), None);
        assert_eq!(recovered_later_of(&[], false), None);

        let mut confirmed = claim_entry(10, 2, RecoveryBroadcast::Found, RecoveryOrigin::Swap);
        confirmed.confirmed_at = Some(15);
        let accepted = claim_entry(20, 3, RecoveryBroadcast::Accepted, RecoveryOrigin::Recovery);
        let attempts = vec![unknown, confirmed, accepted.clone(), refusal(30, 31, "x")];
        assert_eq!(
            recovered_later_of(&attempts, false),
            Some(RecoveredLater {
                action: RecoveredSwapAction::SpentOtherPayment,
                coin: "RIN".to_owned(),
                tx_hash: BytesJson::from(vec![2; 32]),
                timestamp: 10,
                confirmed_at: Some(15),
            })
        );
        let without_confirmed = vec![accepted.clone(), refusal(30, 31, "x")];
        let shown = recovered_later_of(&without_confirmed, false).unwrap();
        assert_eq!(
            (shown.tx_hash, shown.timestamp, shown.confirmed_at),
            (BytesJson::from(vec![3; 32]), 20, None)
        );
        let serialized = serde_json::to_value(recovered_later_of(&without_confirmed, false)).unwrap();
        assert!(serialized.get("confirmed_at").is_none(), "{serialized}");

        // The maker refunded its payment: a claim is never shown, another action is.
        let mut with_refund = attempts.clone();
        with_refund.insert(0, refund(1, 9));
        let shown = recovered_later_of(&with_refund, true).unwrap();
        assert_eq!(shown.action, RecoveredSwapAction::RefundedMyPayment);
        assert_eq!(recovered_later_of(&attempts, true), None);
    }

    /// An entry stored by an older build, without `confirmed_at`, loads without it, and an entry without it is written
    /// without the member.
    #[test]
    fn an_entry_without_confirmed_at_loads() {
        let stored = serde_json::to_value(refund(1, 2)).unwrap();
        assert!(stored.get("confirmed_at").is_none());
        let read: RecoveryEntry = serde_json::from_value(stored).unwrap();
        assert_eq!(read.confirmed_at, None);
        let mut confirmed = refund(1, 2);
        confirmed.confirmed_at = Some(3);
        assert_eq!(serde_json::to_value(&confirmed).unwrap()["confirmed_at"], 3);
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

    fn one_host_refund(at: u64, byte: u8) -> RecoveryEntry {
        let mut entry = refund(at, byte);
        entry.sent_on_one_host = true;
        entry
    }

    /// The identifier of the refund of [`one_host_refund`] with `byte`.
    fn refund_tx(byte: u8) -> super::super::TransactionIdentifier { claim(byte) }

    /// T83, the run and the task: `recovered_later` does not take a refund sent on one host's answer before its
    /// confirmation, and takes it once the confirmation is written. An older entry is shown meanwhile.
    #[test]
    fn t83_a_one_host_refund_is_shown_only_once_confirmed() {
        let mut attempts = vec![one_host_refund(10, 4)];
        assert_eq!(recovered_later_of(&attempts, false), None);
        let older = claim_entry(5, 1, RecoveryBroadcast::Accepted, RecoveryOrigin::Recovery);
        attempts.insert(0, older);
        let shown = recovered_later_of(&attempts, false).unwrap();
        assert_eq!(shown.action, RecoveredSwapAction::SpentOtherPayment);

        confirm_refund_entry(&mut attempts, "RIN", &refund_tx(4), 700);
        let shown = recovered_later_of(&attempts, false).unwrap();
        assert_eq!(
            (shown.action, shown.tx_hash, shown.confirmed_at),
            (
                RecoveredSwapAction::RefundedMyPayment,
                BytesJson::from(vec![4; 32]),
                Some(700)
            )
        );
    }

    /// T83, the task: the confirmation of a refund makes its entry `found` with `confirmed_at` and keeps the member;
    /// a second write of the same refund changes nothing, and a refund no entry holds is added as one of the run.
    #[test]
    fn t83_a_confirmed_refund_changes_its_entry_once() {
        let mut attempts = vec![one_host_refund(10, 4)];
        let first = confirm_refund_entry(&mut attempts, "RIN", &refund_tx(4), 700);
        assert_eq!(
            (
                first.broadcast,
                first.confirmed_at,
                first.ended_at,
                first.sent_on_one_host
            ),
            (RecoveryBroadcast::Found, Some(700), 10, true)
        );
        let held = attempts.clone();
        confirm_refund_entry(&mut attempts, "RIN", &refund_tx(4), 900);
        assert_eq!(attempts, held);

        confirm_refund_entry(&mut attempts, "RIN", &refund_tx(6), 950);
        let added = &attempts[1];
        assert_eq!(
            (added.action, added.stage, added.origin, added.confirmed_at),
            (
                Some(RecoveredSwapAction::RefundedMyPayment),
                Some(RecoveryStage::RefundMyPayment),
                RecoveryOrigin::Swap,
                Some(950)
            )
        );
    }

    /// T83: the member is stored only when it is `true`, and an entry without it loads as `false`.
    #[test]
    fn t83_the_member_is_stored_only_when_true() {
        let stored = serde_json::to_value(refund(1, 2)).unwrap();
        assert!(stored.get("sent_on_one_host").is_none());
        let read: RecoveryEntry = serde_json::from_value(stored).unwrap();
        assert!(!read.sent_on_one_host);
        assert_eq!(
            serde_json::to_value(one_host_refund(1, 2)).unwrap()["sent_on_one_host"],
            true
        );
    }

    /// T83, the task: the entries it follows are the refunds with the member and without `confirmed_at`.
    #[test]
    fn t83_the_task_follows_unconfirmed_one_host_refunds_only() {
        let mut confirmed = one_host_refund(3, 3);
        confirmed.confirmed_at = Some(4);
        let mut one_host_claim = claim_entry(5, 5, RecoveryBroadcast::Accepted, RecoveryOrigin::Recovery);
        one_host_claim.sent_on_one_host = true;
        let attempts = vec![refund(1, 1), one_host_refund(2, 2), confirmed, one_host_claim];
        let pending = unconfirmed_one_host_refunds(&attempts);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].tx_hash, BytesJson::from(vec![2; 32]));
    }

    /// A refund that the swap's own run sent on one host's answer, with the outcome `broadcast`.
    fn one_host_refund_of_run(at: u64, byte: u8, broadcast: RecoveryBroadcast) -> RecoveryEntry {
        let mut entry = one_host_refund(at, byte);
        entry.origin = RecoveryOrigin::Swap;
        entry.broadcast = broadcast;
        entry
    }

    fn variant(at: u64, byte: u8) -> RecoveryEntry {
        claim_entry(at, byte, RecoveryBroadcast::Accepted, RecoveryOrigin::Swap)
    }

    /// T83 with T86: the limit of the variants of a claim and the limit of the failed claims of the run neither count
    /// nor drop a refund sent on one host's answer, although the refunds are the oldest entries, are of origin `swap`
    /// and have the `broadcast` that each limit looks at. The follow-up still finds both refunds.
    #[test]
    fn t83_the_limits_of_claim_entries_neither_count_nor_drop_a_one_host_refund() {
        let refunds = [
            one_host_refund_of_run(1, 200, RecoveryBroadcast::Accepted),
            one_host_refund_of_run(2, 201, RecoveryBroadcast::Unknown),
        ];
        let mut attempts = refunds.to_vec();
        for n in 1..=MAX_CLAIM_VARIANT_ENTRIES as u8 + 3 {
            add_claim_variant_entry(&mut attempts, "RIN", variant(10 + u64::from(n), n));
        }
        for n in 100..100 + MAX_TAKER_CLAIM_ENTRIES as u8 + 3 {
            let failed = claim_entry(u64::from(n), n, RecoveryBroadcast::Unknown, RecoveryOrigin::Swap);
            add_taker_claim_entry(&mut attempts, "RIN", failed);
        }

        assert!(
            attempts[..2] == refunds,
            "a refund sent on one host's answer was dropped"
        );
        let claims = |broadcast| {
            attempts
                .iter()
                .filter(|entry| entry.action == Some(RecoveredSwapAction::SpentOtherPayment))
                .filter(|entry| entry.broadcast == broadcast)
                .count()
        };
        assert_eq!(claims(RecoveryBroadcast::Accepted), MAX_CLAIM_VARIANT_ENTRIES);
        assert_eq!(claims(RecoveryBroadcast::Unknown), MAX_TAKER_CLAIM_ENTRIES);
        assert_eq!(unconfirmed_one_host_refunds(&attempts).len(), 2);
    }

    /// T83 with T86: beside older and newer variants of a claim, `recovered_later` does not take an unconfirmed
    /// refund sent on one host's answer, and takes nothing when claims are left out; it takes the refund once its
    /// confirmation is written.
    #[test]
    fn t83_an_unconfirmed_one_host_refund_beside_claim_variants_is_not_shown() {
        let refund = || one_host_refund_of_run(10, 200, RecoveryBroadcast::Accepted);
        for (attempts, shown) in [
            (vec![variant(5, 1), refund()], 1),
            (vec![refund(), variant(15, 2)], 2),
            (vec![variant(5, 1), refund(), variant(15, 2)], 2),
        ] {
            let mut attempts = attempts;
            let later = recovered_later_of(&attempts, false).unwrap();
            assert_eq!(later.action, RecoveredSwapAction::SpentOtherPayment);
            assert_eq!(later.tx_hash, BytesJson::from(vec![shown; 32]));
            assert_eq!(recovered_later_of(&attempts, true), None);

            confirm_refund_entry(&mut attempts, "RIN", &refund_tx(200), 700);
            let later = recovered_later_of(&attempts, false).unwrap();
            assert_eq!(later.action, RecoveredSwapAction::RefundedMyPayment);
            assert_eq!(later.tx_hash, BytesJson::from(vec![200; 32]));
        }
    }

    /// T83 with T86: the claim that a stage starts from after a restart, and the claims a run asks about, are never a
    /// refund, also when a refund on the same coin is the newest entry.
    #[test]
    fn t83_a_refund_is_never_taken_as_a_variant_of_a_claim() {
        let dbdir = std::env::temp_dir().join(format!("kdf-recovery-record-{}", Uuid::new_v4()));
        let ctx = ctx_in(&dbdir);
        let recorded = claim(9).tx_hash;
        let newest = |uuid: &Uuid| {
            common::block_on(async {
                (
                    newest_claim_entry_after(&ctx, uuid, "RIN", &recorded, 0).await.unwrap(),
                    newest_claim_after(&ctx, uuid, "RIN", &recorded, 0).await.unwrap(),
                    newest_kept_claim(&ctx, uuid, "RIN").await.unwrap(),
                )
            })
        };
        let refund = || one_host_refund_of_run(20, 200, RecoveryBroadcast::Accepted);

        let uuid = Uuid::new_v4();
        common::block_on(record_attempt(&ctx, &uuid, refund()));
        assert_eq!(newest(&uuid), (None, None, None));

        let uuid = Uuid::new_v4();
        common::block_on(record_attempt(&ctx, &uuid, variant(10, 3)));
        common::block_on(record_attempt(&ctx, &uuid, refund()));
        let bytes = variant(10, 3).tx_hex.unwrap().0;
        assert_eq!(
            newest(&uuid),
            (Some((bytes.clone(), 10)), Some(bytes.clone()), Some(bytes))
        );
        std::fs::remove_dir_all(&dbdir).ok();
    }
}
