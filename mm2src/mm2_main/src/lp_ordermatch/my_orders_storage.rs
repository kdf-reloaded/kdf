use super::{MakerOrder, MakerOrderCancellationReason, MyOrdersFilter, Order, OrdermatchContext,
            RecentOrdersSelectResult, TakerOrder, TakerOrderCancellationReason};
use async_trait::async_trait;
use common::executor::Timer;
use common::log::{id_for_log, LogOnError};
use common::{now_ms, BoxFut, PagingOptions};
use derive_more::Display;
use futures::compat::Future01CompatExt;
use futures::{FutureExt, TryFutureExt};
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
#[cfg(test)] use mocktopus::macros::*;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use uuid::Uuid;

pub type MyOrdersResult<T> = Result<T, MmError<MyOrdersError>>;

#[cfg(target_arch = "wasm32")]
pub use wasm_impl::MyOrdersStorage;

#[cfg(not(target_arch = "wasm32"))]
pub use native_impl::MyOrdersStorage;

#[derive(Debug, Display, Eq, PartialEq)]
pub enum MyOrdersError {
    #[display(fmt = "Order with uuid {} is not found", uuid)]
    NoSuchOrder { uuid: Uuid },
    #[display(fmt = "Error saving an order: {}", _0)]
    ErrorSaving(String),
    #[display(fmt = "Error loading an order: {}", _0)]
    ErrorLoading(String),
    #[display(fmt = "Error deserializing an order: {}", _0)]
    ErrorDeserializing(String),
    #[display(fmt = "Error serializing an order: {}", _0)]
    ErrorSerializing(String),
    #[allow(dead_code)]
    #[display(fmt = "Internal error: {}", _0)]
    InternalError(String),
}

/// Saves a new maker order: its active record, then, when the order is kept in the history, its filtering-history
/// row. A failed write of the active record is only logged. When the history write fails, the active record just
/// written is deleted again and the history error is returned: the callers report the order as not placed, and a
/// record left behind would bring it back as a live order at the next start (CRD ch.32 R-GH8a).
///
/// # Errors
///
/// The error of the filtering-history write.
pub async fn save_my_new_maker_order(ctx: MmArc, order: &MakerOrder) -> MyOrdersResult<()> {
    let deletion_ctx = ctx.clone();
    let storage = MyOrdersStorage::new(ctx);
    storage
        .save_new_active_maker_order(order)
        .await
        .error_log_with_msg("!save_new_active_maker_order");

    if order.save_in_history {
        if let Err(e) = storage.save_maker_order_in_filtering_history(order).await {
            // A record that is already missing counts as deleted, so a failed active write adds no noise.
            delete_active_maker_order_with_retry(&deletion_ctx, order.uuid).await;
            return Err(e);
        }
    }
    Ok(())
}

/// Saves a new taker order: its active record, then, when the order is kept in the history, its filtering-history
/// row. A failed write of the active record is only logged. When the history write fails, the active record just
/// written is deleted again, with the retrying deletion of CRD ch.12 R7c item 4, and the history error is returned
/// (CRD ch.32 R-GH8a).
///
/// # Errors
///
/// The error of the filtering-history write.
pub async fn save_my_new_taker_order(ctx: MmArc, order: &TakerOrder) -> MyOrdersResult<()> {
    let deletion_ctx = ctx.clone();
    let storage = MyOrdersStorage::new(ctx);
    storage
        .save_new_active_taker_order(order)
        .await
        .error_log_with_msg("!save_new_active_taker_order");

    if order.save_in_history {
        if let Err(e) = storage.save_taker_order_in_filtering_history(order).await {
            // A record that is already missing counts as deleted, so a failed active write adds no noise.
            delete_active_taker_order_with_retry(&deletion_ctx, order.request.uuid).await;
            return Err(e);
        }
    }
    Ok(())
}

/// Writes the state of a maker order to storage: its active record, and the history database row when
/// `with_history` is set and the order is kept in the history. Every write of a changed maker order goes
/// through the order's write gate (CRD ch.12 R7b), which calls this function with no order lock held. The first
/// record of an order converted from taker to maker is written here directly, before the order is in the container
/// ([`replace_taker_record_by_maker_record`]). A record of the order that is already stored is replaced.
#[cfg_attr(test, mockable)]
pub fn write_maker_order_state(
    ctx: MmArc,
    order: MakerOrder,
    with_history: bool,
) -> BoxFut<(), MmError<MyOrdersError>> {
    let fut = async move {
        let storage = MyOrdersStorage::new(ctx);
        storage.update_active_maker_order(&order).await?;

        if with_history && order.save_in_history {
            storage.update_maker_order_in_filtering_history(&order).await?;
        }
        Ok(())
    };
    Box::new(fut.boxed().compat())
}

/// Deletes the active record of a taker order that has left the taker orders.
///
/// With the reason `ToMaker` the order does not end, it goes on as a maker order: only its taker record is deleted,
/// with the retrying deletion of CRD ch.12 R7c item 4, and `Err` says that the record is still there. The history
/// follows once the order is among the maker orders ([`save_conversion_in_history`]).
///
/// With any other reason the order ends: its record is deleted with the same retrying deletion and becomes a leftover
/// record if that fails ([`TakerConversions`]), since the next start would restore the order from it. Then its history
/// is written, its waiting time is forgotten and a leftover maker record of it is deleted. The answer is always `Ok`.
/// The caller may hold the lock of the taker orders.
#[cfg_attr(test, mockable)]
pub fn delete_my_taker_order(ctx: MmArc, order: TakerOrder, reason: TakerOrderCancellationReason) -> BoxFut<(), ()> {
    let fut = async move {
        let uuid = order.request.uuid;
        let save_in_history = order.save_in_history;

        if let TakerOrderCancellationReason::ToMaker = reason {
            return match delete_active_taker_order_with_retry(&ctx, uuid).await {
                true => Ok(()),
                false => Err(()),
            };
        }

        let record_deleted = delete_active_taker_order_with_retry(&ctx, uuid).await;
        let ordermatch_ctx = ordermatch_ctx_of(&ctx);
        if let (false, Some(ordermatch_ctx)) = (record_deleted, &ordermatch_ctx) {
            let mut conversions = ordermatch_ctx.taker_conversions.lock();
            conversions.add_leftover(uuid, ActiveRecord::Taker, now_ms());
        }

        let storage = MyOrdersStorage::new(ctx.clone());
        if save_in_history {
            storage
                .save_order_in_history(&Order::Taker(order))
                .await
                .error_log_with_msg("!save_order_in_history");
            storage
                .update_order_status_in_filtering_history(uuid, reason.to_string())
                .await
                .error_log_with_msg("!update_order_status_in_filtering_history");
        }
        if let Some(ordermatch_ctx) = ordermatch_ctx {
            forget_ended_order(&ctx, &ordermatch_ctx, uuid, ActiveRecord::Maker).await;
        }
        Ok(())
    };
    Box::new(fut.boxed().compat())
}

/// Time between two attempts to convert a taker order, and between two attempts to delete a leftover record.
pub(crate) const CONVERSION_RETRY_INTERVAL_MS: u64 = 60_000;

/// The active record of an order as a maker order or as a taker order.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum ActiveRecord {
    Maker,
    Taker,
}

/// What the node remembers about conversions from taker to maker order, and about deletions of active records, that
/// storage did not let it finish. It is kept in memory only; after a restart the stored records decide
/// ([`super::orders_kick_start`]).
///
/// * A *waiting* order is a taker order whose conversion has failed. It is listed and can be cancelled like any taker
///   order, but takes no reservation, and its conversion is tried again after [`CONVERSION_RETRY_INTERVAL_MS`]. The
///   entry is removed when a conversion succeeds ([`replace_taker_record_by_maker_record`]) and when the order ends
///   ([`delete_my_taker_order`]).
/// * A *leftover* record is an active record that could not be deleted and that no live order owns: the maker record of
///   a waiting taker order, the taker record of a maker order, or the taker record of a taker order that has ended.
///   Left alone, it would bring the order back at the next start. So the entry outlives the order and is removed only
///   when the record is gone, or when it is the live one again because the conversion has succeeded. The places are
///   [`replace_taker_record_by_maker_record`], [`retry_leftover_deletions`] and [`forget_ended_order`].
///
/// An order can have both leftover records at once: a waiting order whose maker record is a leftover one ends, and its
/// taker record cannot be deleted either. The taker record of a live taker order is never a leftover one: an entry for
/// it is made only for an order that has left the taker orders or is not restored to them, and the UUID of an order is
/// not used again.
///
/// The lock of this structure is short and synchronous; it is never held across an `await`, and no other lock is taken
/// under it.
#[derive(Default)]
pub(crate) struct TakerConversions {
    /// The waiting orders, each with the time of its next attempt, in milliseconds.
    waiting: HashMap<Uuid, u64>,
    /// The leftover records, each with the time of the next attempt to delete it, in milliseconds.
    leftover: HashMap<(Uuid, ActiveRecord), u64>,
}

impl TakerConversions {
    /// Whether the taker order waits for another attempt to convert it, also when the attempt is due.
    pub(crate) fn is_waiting(&self, uuid: &Uuid) -> bool { self.waiting.contains_key(uuid) }

    /// Whether a conversion of the order may be tried at `now`: its first one, or the next one when its time has come.
    pub(crate) fn may_convert(&self, uuid: &Uuid, now: u64) -> bool {
        self.waiting.get(uuid).is_none_or(|next_attempt| now >= *next_attempt)
    }

    /// The order waits from `now` on.
    pub(crate) fn wait(&mut self, uuid: Uuid, now: u64) {
        self.waiting.insert(uuid, now + CONVERSION_RETRY_INTERVAL_MS);
    }

    /// The `record` of the order could not be deleted.
    pub(crate) fn add_leftover(&mut self, uuid: Uuid, record: ActiveRecord, now: u64) {
        self.leftover.insert((uuid, record), now + CONVERSION_RETRY_INTERVAL_MS);
    }

    /// Whether the `record` of the order is a leftover one.
    pub(crate) fn is_leftover(&self, uuid: Uuid, record: ActiveRecord) -> bool {
        self.leftover.contains_key(&(uuid, record))
    }

    /// The `record` of the order is gone, or is the live one again.
    fn remove_leftover(&mut self, uuid: Uuid, record: ActiveRecord) { self.leftover.remove(&(uuid, record)); }

    /// The leftover records whose next attempt is due at `now`. The one after it is planned in the same step.
    fn take_due_leftovers(&mut self, now: u64) -> Vec<(Uuid, ActiveRecord)> {
        let mut due = Vec::new();
        for (leftover, next_attempt) in self.leftover.iter_mut() {
            if now >= *next_attempt {
                *next_attempt = now + CONVERSION_RETRY_INTERVAL_MS;
                due.push(*leftover);
            }
        }
        due
    }
}

/// Makes the stored taker order a stored maker order: writes the maker record, replacing one that is there, and then
/// deletes the taker record. Only after `Ok` may the order become a live maker order. On an error the order is still a
/// taker order with its taker record, and the text says why; a maker record that was written is deleted again, and is
/// a leftover record if that fails too (see [`TakerConversions`]). `now` is the time of the attempt.
///
/// The caller holds the lock of the taker orders, and the order is in no container.
///
/// # Errors
///
/// Why the order stays a taker order.
pub(crate) async fn replace_taker_record_by_maker_record(
    ctx: &MmArc,
    ordermatch_ctx: &OrdermatchContext,
    taker_order: &TakerOrder,
    maker_order: &MakerOrder,
    now: u64,
) -> Result<(), String> {
    let uuid = maker_order.uuid;
    // After a failed write an older leftover maker record is still stored, so its entry stays.
    write_maker_order_state(ctx.clone(), maker_order.clone(), false)
        .compat()
        .await
        .map_err(|e| format!("its maker record cannot be written: {}", e))?;

    let taker_record_deleted =
        delete_my_taker_order(ctx.clone(), taker_order.clone(), TakerOrderCancellationReason::ToMaker)
            .compat()
            .await
            .is_ok();
    if taker_record_deleted {
        let mut conversions = ordermatch_ctx.taker_conversions.lock();
        conversions.waiting.remove(&uuid);
        // The maker record is the live one now, and the taker record is gone.
        conversions.remove_leftover(uuid, ActiveRecord::Maker);
        conversions.remove_leftover(uuid, ActiveRecord::Taker);
        return Ok(());
    }

    let maker_record_deleted = delete_active_maker_order_with_retry(ctx, uuid).await;
    let mut conversions = ordermatch_ctx.taker_conversions.lock();
    if maker_record_deleted {
        conversions.remove_leftover(uuid, ActiveRecord::Maker);
    } else {
        conversions.add_leftover(uuid, ActiveRecord::Maker, now);
    }
    Err("its taker record cannot be deleted".to_owned())
}

/// Tries once more to delete each leftover record whose time has come, one attempt each. The caller holds the lock of
/// the taker orders, so no conversion writes a maker record meanwhile. A failed attempt is logged at debug level only:
/// the first failure had its warn lines.
pub(crate) async fn retry_leftover_deletions(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext, now: u64) {
    let due = ordermatch_ctx.taker_conversions.lock().take_due_leftovers(now);
    for (uuid, record) in due {
        let attempt = match record {
            ActiveRecord::Maker => delete_active_maker_order_attempt(ctx.clone(), uuid),
            ActiveRecord::Taker => delete_active_taker_order_attempt(ctx.clone(), uuid),
        };
        match attempt.compat().await {
            Ok(()) => {
                ordermatch_ctx.taker_conversions.lock().remove_leftover(uuid, record);
            },
            Err(e) => common::log::debug!(
                "The leftover {:?} record of order {} is still not deleted: {}",
                record,
                id_for_log(&uuid),
                e
            ),
        }
    }
}

/// The order-matching context, or `None` after an error line. Only a context of another type in its place, a
/// programming error, makes it fail.
fn ordermatch_ctx_of(ctx: &MmArc) -> Option<Arc<OrdermatchContext>> {
    match OrdermatchContext::from_ctx(ctx) {
        Ok(ordermatch_ctx) => Some(ordermatch_ctx),
        Err(e) => {
            common::log::error!("!OrdermatchContext::from_ctx: {}", e);
            None
        },
    }
}

/// Forgets the waiting time of an order that has ended, and tries to delete its record of the `other` form, if that is
/// a leftover one, with the three attempts of CRD ch.12 R7c item 4. If they fail, the entry stays for
/// [`retry_leftover_deletions`]. The record of the form in which the order has ended is not looked at: the caller has
/// just tried to delete it. The order has left its container, so no conversion of it can run, and the lock of the taker
/// orders is not needed. It must not be taken here: the caller may hold it.
async fn forget_ended_order(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext, uuid: Uuid, other: ActiveRecord) {
    let is_leftover = {
        let mut conversions = ordermatch_ctx.taker_conversions.lock();
        conversions.waiting.remove(&uuid);
        conversions.is_leftover(uuid, other)
    };
    if !is_leftover {
        return;
    }
    let deleted = match other {
        ActiveRecord::Maker => delete_active_maker_order_with_retry(ctx, uuid).await,
        ActiveRecord::Taker => delete_active_taker_order_with_retry(ctx, uuid).await,
    };
    if deleted {
        ordermatch_ctx.taker_conversions.lock().remove_leftover(uuid, other);
    }
}

/// Writes to the filtering history that the taker order `uuid` has become a maker order: the status `ToMaker` and the
/// flag `was_taker`. A failure is only logged.
pub(crate) async fn save_conversion_in_history(storage: &MyOrdersStorage, uuid: Uuid) {
    storage
        .update_order_status_in_filtering_history(uuid, TakerOrderCancellationReason::ToMaker.to_string())
        .await
        .error_log_with_msg("!update_order_status_in_filtering_history");
    storage
        .update_was_taker_in_filtering_history(uuid)
        .await
        .error_log_with_msg("!update_was_taker_in_filtering_history");
}

/// Completes at start the history of a conversion that was interrupted: like [`save_conversion_in_history`], but a
/// status later than `Created`, the one an order is saved with, stays. A failure is only logged.
pub(crate) async fn complete_conversion_in_history(storage: &MyOrdersStorage, uuid: Uuid) {
    match storage.select_order_status(uuid).await {
        Ok(status) if status == "Created" => return save_conversion_in_history(storage, uuid).await,
        Ok(_) => (),
        Err(e) => common::log::error!("!select_order_status of order {}: {}", id_for_log(&uuid), e),
    }
    storage
        .update_was_taker_in_filtering_history(uuid)
        .await
        .error_log_with_msg("!update_was_taker_in_filtering_history");
}

/// Number of times the deletion of an active record is tried (CRD ch.12 R7c item 4).
const ACTIVE_RECORD_DELETE_ATTEMPTS: usize = 3;
/// Pause between two such attempts.
const ACTIVE_RECORD_DELETE_PAUSE_SECS: f64 = 0.2;

/// CRD ch.12 R7c item 3: the top-level `MM2.json` boolean `maker_restore_skips_cancelled`, default `true`;
/// only a JSON `false` turns it off. On, a stored active maker record whose removal the history already records
/// is not restored at start and the deletion of the record of a removed order is retried; off, the reference's
/// behavior.
pub(crate) fn maker_restore_skips_cancelled(ctx: &MmArc) -> bool {
    ctx.conf["maker_restore_skips_cancelled"].as_bool() != Some(false)
}

/// One attempt to delete the active record of a maker order (CRD ch.12 R7c item 4). A record that is already
/// missing counts as deleted: the WASM storage answers success for it, the native storage fails with an error
/// that does not tell the missing file from other failures, so a failed deletion is followed by a read, and a
/// record the read reports as missing counts as deleted.
#[cfg_attr(test, mockable)]
pub(crate) fn delete_active_maker_order_attempt(ctx: MmArc, uuid: Uuid) -> BoxFut<(), MmError<MyOrdersError>> {
    let fut = async move {
        let storage = MyOrdersStorage::new(ctx);
        match storage.delete_active_maker_order(uuid).await {
            Ok(()) => Ok(()),
            Err(delete_err) => match storage.load_active_maker_order(uuid).await {
                Err(load_err) if matches!(load_err.get_inner(), MyOrdersError::NoSuchOrder { .. }) => Ok(()),
                _ => Err(delete_err),
            },
        }
    };
    Box::new(fut.boxed().compat())
}

/// One attempt to delete the active record of a taker order, with the same rule as
/// [`delete_active_maker_order_attempt`]: a failed deletion is followed by a read of that one record, and only a
/// record the read reports as missing counts as deleted. One that is there but cannot be read does not.
#[cfg_attr(test, mockable)]
pub(crate) fn delete_active_taker_order_attempt(ctx: MmArc, uuid: Uuid) -> BoxFut<(), MmError<MyOrdersError>> {
    let fut = async move {
        let storage = MyOrdersStorage::new(ctx);
        match storage.delete_active_taker_order(uuid).await {
            Ok(()) => Ok(()),
            Err(delete_err) => match storage.load_active_taker_order(uuid).await {
                Err(load_err) if matches!(load_err.get_inner(), MyOrdersError::NoSuchOrder { .. }) => Ok(()),
                _ => Err(delete_err),
            },
        }
    };
    Box::new(fut.boxed().compat())
}

/// CRD ch.12 R7c item 4: tries to delete the active record of a maker order up to [`ACTIVE_RECORD_DELETE_ATTEMPTS`]
/// times, 200 ms apart. Returns whether the record is gone. See [`delete_active_record_with_retry`].
async fn delete_active_maker_order_with_retry(ctx: &MmArc, uuid: Uuid) -> bool {
    delete_active_record_with_retry("maker", uuid, || {
        delete_active_maker_order_attempt(ctx.clone(), uuid).compat()
    })
    .await
}

/// CRD ch.12 R7c item 4: the same retrying deletion for the active record of a taker order, which
/// `orders_kick_start` restores like a maker record.
pub(crate) async fn delete_active_taker_order_with_retry(ctx: &MmArc, uuid: Uuid) -> bool {
    delete_active_record_with_retry("taker", uuid, || {
        delete_active_taker_order_attempt(ctx.clone(), uuid).compat()
    })
    .await
}

/// Runs `attempt` up to [`ACTIVE_RECORD_DELETE_ATTEMPTS`] times, 200 ms apart, until it succeeds. Each failed
/// attempt is logged once at warn level; after the last failure one more warn line gives up and names the order.
/// Nothing else is logged. `kind` is `maker` or `taker`. Returns whether the record is gone.
async fn delete_active_record_with_retry<F, Fut>(kind: &str, uuid: Uuid, mut attempt: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = MyOrdersResult<()>>,
{
    for attempt_number in 1..=ACTIVE_RECORD_DELETE_ATTEMPTS {
        match attempt().await {
            Ok(()) => return true,
            Err(e) => common::log::warn!(
                "Deleting the active record of {} order {} failed (attempt {} of {}): {}",
                kind,
                uuid,
                attempt_number,
                ACTIVE_RECORD_DELETE_ATTEMPTS,
                e
            ),
        }
        if attempt_number < ACTIVE_RECORD_DELETE_ATTEMPTS {
            Timer::sleep(ACTIVE_RECORD_DELETE_PAUSE_SECS).await;
        }
    }
    common::log::warn!(
        "Giving up deleting the active record of {} order {} after {} attempts",
        kind,
        uuid,
        ACTIVE_RECORD_DELETE_ATTEMPTS
    );
    false
}

/// Deletes the active record of a maker order that has left the container, writes its history, and deletes a leftover
/// taker record of it ([`TakerConversions`]). The caller may hold the lock of the taker orders.
#[cfg_attr(test, mockable)]
pub fn delete_my_maker_order(ctx: MmArc, order: MakerOrder, reason: MakerOrderCancellationReason) -> BoxFut<(), ()> {
    let fut = async move {
        let mut order_to_save = order;
        let uuid = order_to_save.uuid;
        let save_in_history = order_to_save.save_in_history;

        let retry_deletion = maker_restore_skips_cancelled(&ctx);
        let deletion_ctx = ctx.clone();
        let storage = MyOrdersStorage::new(ctx);
        if order_to_save.was_updated() {
            if let Ok(order_from_file) = storage.load_active_maker_order(order_to_save.uuid).await {
                order_to_save = order_from_file;
            }
        }
        if retry_deletion {
            delete_active_maker_order_with_retry(&deletion_ctx, uuid).await;
        } else {
            storage
                .delete_active_maker_order(uuid)
                .await
                .error_log_with_msg("!delete_active_maker_order");
        }

        if save_in_history {
            storage
                .save_order_in_history(&Order::Maker(order_to_save.clone()))
                .await
                .error_log_with_msg("!save_order_in_history");
            storage
                .update_order_status_in_filtering_history(uuid, reason.to_string())
                .await
                .error_log_with_msg("!update_order_status_in_filtering_history");
        }
        if let Some(ordermatch_ctx) = ordermatch_ctx_of(&deletion_ctx) {
            forget_ended_order(&deletion_ctx, &ordermatch_ctx, uuid, ActiveRecord::Taker).await;
        }
        Ok(())
    };
    Box::new(fut.boxed().compat())
}

/// The statuses of the filtering history that only a removed maker order carries: the reasons
/// `delete_my_maker_order` writes. An active maker order carries `Created` (written when it is saved) or
/// `Updated` (written by an update of its price or volume), on the native and on the WASM storage alike;
/// nothing else writes a status of a maker order.
fn is_removal_status(status: &str) -> bool {
    [
        MakerOrderCancellationReason::Fulfilled,
        MakerOrderCancellationReason::InsufficientBalance,
        MakerOrderCancellationReason::Cancelled,
        MakerOrderCancellationReason::Expired,
    ]
    .iter()
    .any(|reason| reason.to_string() == status)
}

/// CRD ch.12 R7c item 1: tells whether the history already records the removal of the order whose stored
/// active record is `order`, and returns the status to log: the filtering-history status when there is one, else
/// `none`. The removal is recorded when the history holds a record of the order, or when the filtering history
/// carries a status only a removed order carries ([`is_removal_status`]). A lookup that fails counts as nothing
/// found, so the order is restored: a missing record is not an error (the statuses are read only for an order
/// kept in the history, as nothing writes them for another).
pub(crate) async fn removal_recorded_in_history(storage: &MyOrdersStorage, order: &MakerOrder) -> Option<String> {
    let in_history = storage.load_order_from_history(order.uuid).await.is_ok();
    let status = if order.save_in_history {
        storage.select_order_status(order.uuid).await.ok()
    } else {
        None
    };
    match status {
        Some(status) if in_history || is_removal_status(&status) => Some(status),
        None if in_history => Some("none".to_owned()),
        _ => None,
    }
}

#[async_trait]
pub trait MyActiveOrders {
    async fn load_active_maker_orders(&self) -> MyOrdersResult<Vec<MakerOrder>>;

    async fn load_active_maker_order(&self, uuid: Uuid) -> MyOrdersResult<MakerOrder>;

    async fn load_active_taker_orders(&self) -> MyOrdersResult<Vec<TakerOrder>>;

    async fn load_active_taker_order(&self, uuid: Uuid) -> MyOrdersResult<TakerOrder>;

    async fn save_new_active_maker_order(&self, order: &MakerOrder) -> MyOrdersResult<()>;

    async fn save_new_active_taker_order(&self, order: &TakerOrder) -> MyOrdersResult<()>;

    async fn delete_active_maker_order(&self, uuid: Uuid) -> MyOrdersResult<()>;

    async fn delete_active_taker_order(&self, uuid: Uuid) -> MyOrdersResult<()>;

    async fn update_active_maker_order(&self, order: &MakerOrder) -> MyOrdersResult<()>;

    async fn update_active_taker_order(&self, order: &TakerOrder) -> MyOrdersResult<()>;
}

#[async_trait]
pub trait MyOrdersHistory {
    async fn save_order_in_history(&self, order: &Order) -> MyOrdersResult<()>;

    async fn load_order_from_history(&self, uuid: Uuid) -> MyOrdersResult<Order>;
}

#[async_trait]
pub trait MyOrdersFilteringHistory {
    async fn select_orders_by_filter(
        &self,
        filter: &MyOrdersFilter,
        paging_options: Option<&PagingOptions>,
    ) -> MyOrdersResult<RecentOrdersSelectResult>;

    async fn select_order_status(&self, uuid: Uuid) -> MyOrdersResult<String>;

    async fn save_maker_order_in_filtering_history(&self, order: &MakerOrder) -> MyOrdersResult<()>;

    async fn save_taker_order_in_filtering_history(&self, order: &TakerOrder) -> MyOrdersResult<()>;

    async fn update_maker_order_in_filtering_history(&self, order: &MakerOrder) -> MyOrdersResult<()>;

    async fn update_order_status_in_filtering_history(&self, uuid: Uuid, status: String) -> MyOrdersResult<()>;

    async fn update_was_taker_in_filtering_history(&self, uuid: Uuid) -> MyOrdersResult<()>;
}

#[cfg(not(target_arch = "wasm32"))]
mod native_impl {
    use super::*;
    use crate::mm2::database::my_orders::{insert_maker_order, insert_taker_order, select_orders_by_filter,
                                          select_status_by_uuid, update_maker_order, update_order_status,
                                          update_was_taker};
    use crate::mm2::lp_ordermatch::{my_maker_order_file_path, my_maker_orders_dir, my_order_history_file_path,
                                    my_taker_order_file_path, my_taker_orders_dir};
    use mm2_io::fs::{read_dir_json, read_json, remove_file_async, write_json_durable, FsJsonError};

    // Order records are replaced atomically and durably by `write_json_durable` (same write path as the saved
    // swaps, ch.51 R3, ch.44 R44.8A.6).

    impl From<FsJsonError> for MyOrdersError {
        fn from(fs: FsJsonError) -> Self {
            match fs {
                FsJsonError::IoReading(reading) => MyOrdersError::ErrorLoading(reading.to_string()),
                FsJsonError::IoWriting(writing) => MyOrdersError::ErrorSaving(writing.to_string()),
                FsJsonError::Serializing(serializing) => MyOrdersError::ErrorSerializing(serializing.to_string()),
                FsJsonError::Deserializing(deserializing) => {
                    MyOrdersError::ErrorDeserializing(deserializing.to_string())
                },
            }
        }
    }

    #[derive(Clone)]
    pub struct MyOrdersStorage {
        ctx: MmArc,
    }

    impl MyOrdersStorage {
        pub fn new(ctx: MmArc) -> MyOrdersStorage { MyOrdersStorage { ctx } }
    }

    #[async_trait]
    impl MyActiveOrders for MyOrdersStorage {
        async fn load_active_maker_orders(&self) -> MyOrdersResult<Vec<MakerOrder>> {
            let dir_path = my_maker_orders_dir(&self.ctx);
            Ok(read_dir_json(&dir_path).await.mm_err(Into::into)?)
        }

        async fn load_active_maker_order(&self, uuid: Uuid) -> MyOrdersResult<MakerOrder> {
            let path = my_maker_order_file_path(&self.ctx, &uuid);
            read_json(&path)
                .await
                .mm_err(Into::into)?
                .or_mm_err(|| MyOrdersError::NoSuchOrder { uuid })
        }

        async fn load_active_taker_orders(&self) -> MyOrdersResult<Vec<TakerOrder>> {
            let dir_path = my_taker_orders_dir(&self.ctx);
            Ok(read_dir_json(&dir_path).await.mm_err(Into::into)?)
        }

        async fn load_active_taker_order(&self, uuid: Uuid) -> MyOrdersResult<TakerOrder> {
            let path = my_taker_order_file_path(&self.ctx, &uuid);
            read_json(&path)
                .await
                .mm_err(Into::into)?
                .or_mm_err(|| MyOrdersError::NoSuchOrder { uuid })
        }

        async fn save_new_active_maker_order(&self, order: &MakerOrder) -> MyOrdersResult<()> {
            let path = my_maker_order_file_path(&self.ctx, &order.uuid);
            write_json_durable(order, &path).await.mm_err(Into::into)?;
            Ok(())
        }

        async fn save_new_active_taker_order(&self, order: &TakerOrder) -> MyOrdersResult<()> {
            let path = my_taker_order_file_path(&self.ctx, &order.request.uuid);
            write_json_durable(order, &path).await.mm_err(Into::into)?;
            Ok(())
        }

        async fn delete_active_maker_order(&self, uuid: Uuid) -> MyOrdersResult<()> {
            let path = my_maker_order_file_path(&self.ctx, &uuid);
            remove_file_async(&path)
                .await
                .mm_err(|e| MyOrdersError::ErrorSaving(e.to_string()))?;
            Ok(())
        }

        async fn delete_active_taker_order(&self, uuid: Uuid) -> MyOrdersResult<()> {
            let path = my_taker_order_file_path(&self.ctx, &uuid);
            remove_file_async(&path)
                .await
                .mm_err(|e| MyOrdersError::ErrorSaving(e.to_string()))?;
            Ok(())
        }

        async fn update_active_maker_order(&self, order: &MakerOrder) -> MyOrdersResult<()> {
            self.save_new_active_maker_order(order).await
        }

        async fn update_active_taker_order(&self, order: &TakerOrder) -> MyOrdersResult<()> {
            self.save_new_active_taker_order(order).await
        }
    }

    #[async_trait]
    impl MyOrdersHistory for MyOrdersStorage {
        async fn save_order_in_history(&self, order: &Order) -> MyOrdersResult<()> {
            let path = my_order_history_file_path(&self.ctx, &order.uuid());
            write_json_durable(order, &path).await.mm_err(Into::into)?;
            Ok(())
        }

        async fn load_order_from_history(&self, uuid: Uuid) -> MyOrdersResult<Order> {
            let path = my_order_history_file_path(&self.ctx, &uuid);
            read_json(&path)
                .await
                .mm_err(Into::into)?
                .or_mm_err(|| MyOrdersError::NoSuchOrder { uuid })
        }
    }

    #[async_trait]
    impl MyOrdersFilteringHistory for MyOrdersStorage {
        async fn select_orders_by_filter(
            &self,
            filter: &MyOrdersFilter,
            paging_options: Option<&PagingOptions>,
        ) -> MyOrdersResult<RecentOrdersSelectResult> {
            select_orders_by_filter(&self.ctx.sqlite_connection(), filter, paging_options)
                .map_to_mm(|e| MyOrdersError::ErrorLoading(e.to_string()))
        }

        async fn select_order_status(&self, uuid: Uuid) -> MyOrdersResult<String> {
            select_status_by_uuid(&self.ctx.sqlite_connection(), &uuid)
                .map_to_mm(|e| MyOrdersError::ErrorLoading(e.to_string()))
        }

        async fn save_maker_order_in_filtering_history(&self, order: &MakerOrder) -> MyOrdersResult<()> {
            insert_maker_order(&self.ctx, order.uuid, order).map_to_mm(|e| MyOrdersError::ErrorSaving(e.to_string()))
        }

        async fn save_taker_order_in_filtering_history(&self, order: &TakerOrder) -> MyOrdersResult<()> {
            insert_taker_order(&self.ctx, order.request.uuid, order)
                .map_to_mm(|e| MyOrdersError::ErrorSaving(e.to_string()))
        }

        async fn update_maker_order_in_filtering_history(&self, order: &MakerOrder) -> MyOrdersResult<()> {
            update_maker_order(&self.ctx, order.uuid, order).map_to_mm(|e| MyOrdersError::ErrorSaving(e.to_string()))
        }

        async fn update_order_status_in_filtering_history(&self, uuid: Uuid, status: String) -> MyOrdersResult<()> {
            update_order_status(&self.ctx, uuid, status).map_to_mm(|e| MyOrdersError::ErrorSaving(e.to_string()))
        }

        async fn update_was_taker_in_filtering_history(&self, uuid: Uuid) -> MyOrdersResult<()> {
            update_was_taker(&self.ctx, uuid).map_to_mm(|e| MyOrdersError::ErrorSaving(e.to_string()))
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod wasm_impl {
    use super::*;
    use crate::mm2::lp_ordermatch::ordermatch_wasm_db::{DbTransactionError, InitDbError, MyActiveMakerOrdersTable,
                                                        MyActiveTakerOrdersTable, MyFilteringHistoryOrdersTable,
                                                        MyHistoryOrdersTable};
    use crate::mm2::lp_ordermatch::{OrdermatchContext, TakerAction};
    use common::log::warn;
    use num_traits::ToPrimitive;
    use std::sync::Arc;

    impl From<InitDbError> for MyOrdersError {
        fn from(e: InitDbError) -> Self { MyOrdersError::InternalError(e.to_string()) }
    }

    impl From<DbTransactionError> for MyOrdersError {
        fn from(e: DbTransactionError) -> Self {
            let stringified_error = e.to_string();
            match e {
                DbTransactionError::NoSuchTable { .. }
                | DbTransactionError::ErrorCreatingTransaction(_)
                | DbTransactionError::ErrorOpeningTable { .. }
                // We don't expect that the `Uuid` type serialization to fail.
                | DbTransactionError::ErrorSerializingIndex { .. }
                | DbTransactionError::MultipleItemsByUniqueIndex { .. }
                | DbTransactionError::NoSuchIndex { .. }
                | DbTransactionError::InvalidIndex { .. }
                | DbTransactionError::UnexpectedState(_)
                | DbTransactionError::TransactionAborted => MyOrdersError::InternalError(stringified_error),
                DbTransactionError::ErrorSerializingItem(_) => MyOrdersError::ErrorSerializing(stringified_error),
                DbTransactionError::ErrorDeserializingItem(_) => MyOrdersError::ErrorDeserializing(stringified_error),
                DbTransactionError::ErrorUploadingItem(_)
                | DbTransactionError::ErrorDeletingItems(_) => MyOrdersError::ErrorSaving(stringified_error),
                DbTransactionError::ErrorGettingItems(_) => MyOrdersError::ErrorLoading(stringified_error),
            }
        }
    }

    #[derive(Clone)]
    pub struct MyOrdersStorage {
        ctx: Arc<OrdermatchContext>,
    }

    impl MyOrdersStorage {
        pub fn new(ctx: MmArc) -> MyOrdersStorage {
            MyOrdersStorage {
                ctx: OrdermatchContext::from_ctx(&ctx).expect("!OrdermatchContext::from_ctx"),
            }
        }
    }

    #[async_trait]
    impl MyActiveOrders for MyOrdersStorage {
        async fn load_active_maker_orders(&self) -> MyOrdersResult<Vec<MakerOrder>> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<MyActiveMakerOrdersTable>().await.map_mm_err()?;
            let maker_orders = table.get_all_items().await.map_mm_err()?;
            Ok(maker_orders
                .into_iter()
                .map(|(_item_id, MyActiveMakerOrdersTable { order_payload, .. })| order_payload)
                .collect())
        }

        async fn load_active_maker_order(&self, uuid: Uuid) -> MyOrdersResult<MakerOrder> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<MyActiveMakerOrdersTable>().await.map_mm_err()?;

            table
                .get_item_by_unique_index("uuid", uuid)
                .await
                .map_mm_err()?
                .map(|(_item_id, MyActiveMakerOrdersTable { order_payload, .. })| order_payload)
                .or_mm_err(|| MyOrdersError::NoSuchOrder { uuid })
        }

        async fn load_active_taker_orders(&self) -> MyOrdersResult<Vec<TakerOrder>> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<MyActiveTakerOrdersTable>().await.map_mm_err()?;
            let maker_orders = table.get_all_items().await.map_mm_err()?;
            Ok(maker_orders
                .into_iter()
                .map(|(_item_id, MyActiveTakerOrdersTable { order_payload, .. })| order_payload)
                .collect())
        }

        async fn load_active_taker_order(&self, uuid: Uuid) -> MyOrdersResult<TakerOrder> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<MyActiveTakerOrdersTable>().await.map_mm_err()?;

            table
                .get_item_by_unique_index("uuid", uuid)
                .await
                .map_mm_err()?
                .map(|(_item_id, MyActiveTakerOrdersTable { order_payload, .. })| order_payload)
                .or_mm_err(|| MyOrdersError::NoSuchOrder { uuid })
        }

        async fn save_new_active_maker_order(&self, order: &MakerOrder) -> MyOrdersResult<()> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<MyActiveMakerOrdersTable>().await.map_mm_err()?;

            let item = MyActiveMakerOrdersTable {
                uuid: order.uuid,
                order_payload: order.clone(),
            };
            table.add_item(&item).await.map_mm_err()?;
            Ok(())
        }

        async fn save_new_active_taker_order(&self, order: &TakerOrder) -> MyOrdersResult<()> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<MyActiveTakerOrdersTable>().await.map_mm_err()?;

            let item = MyActiveTakerOrdersTable {
                uuid: order.request.uuid,
                order_payload: order.clone(),
            };
            table.add_item(&item).await.map_mm_err()?;
            Ok(())
        }

        async fn delete_active_maker_order(&self, uuid: Uuid) -> MyOrdersResult<()> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<MyActiveMakerOrdersTable>().await.map_mm_err()?;
            Ok(table.delete_item_by_unique_index("uuid", uuid).await.map_mm_err()?)
        }

        async fn delete_active_taker_order(&self, uuid: Uuid) -> MyOrdersResult<()> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<MyActiveTakerOrdersTable>().await.map_mm_err()?;
            Ok(table.delete_item_by_unique_index("uuid", uuid).await.map_mm_err()?)
        }

        async fn update_active_maker_order(&self, order: &MakerOrder) -> MyOrdersResult<()> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<MyActiveMakerOrdersTable>().await.map_mm_err()?;

            let item = MyActiveMakerOrdersTable {
                uuid: order.uuid,
                order_payload: order.clone(),
            };
            table
                .replace_item_by_unique_index("uuid", order.uuid, &item)
                .await
                .map_mm_err()?;
            Ok(())
        }

        async fn update_active_taker_order(&self, order: &TakerOrder) -> MyOrdersResult<()> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<MyActiveTakerOrdersTable>().await.map_mm_err()?;

            let item = MyActiveTakerOrdersTable {
                uuid: order.request.uuid,
                order_payload: order.clone(),
            };
            table
                .replace_item_by_unique_index("uuid", order.request.uuid, &item)
                .await
                .map_mm_err()?;
            Ok(())
        }
    }

    #[async_trait]
    impl MyOrdersHistory for MyOrdersStorage {
        async fn save_order_in_history(&self, order: &Order) -> MyOrdersResult<()> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<MyHistoryOrdersTable>().await.map_mm_err()?;

            let item = MyHistoryOrdersTable {
                uuid: order.uuid(),
                order_payload: order.clone(),
            };
            table.add_item(&item).await.map_mm_err()?;
            Ok(())
        }

        async fn load_order_from_history(&self, uuid: Uuid) -> MyOrdersResult<Order> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction.table::<MyHistoryOrdersTable>().await.map_mm_err()?;

            table
                .get_item_by_unique_index("uuid", uuid)
                .await
                .map_mm_err()?
                .map(|(_item_id, MyHistoryOrdersTable { order_payload, .. })| order_payload)
                .or_mm_err(|| MyOrdersError::NoSuchOrder { uuid })
        }
    }

    #[async_trait]
    impl MyOrdersFilteringHistory for MyOrdersStorage {
        async fn select_orders_by_filter(
            &self,
            _filter: &MyOrdersFilter,
            _paging_options: Option<&PagingOptions>,
        ) -> MyOrdersResult<RecentOrdersSelectResult> {
            warn!("'select_orders_by_filter' not supported in WASM yet");
            MmError::err(MyOrdersError::InternalError(
                "'select_orders_by_filter' not supported in WASM".to_owned(),
            ))
        }

        async fn select_order_status(&self, uuid: Uuid) -> MyOrdersResult<String> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction
                .table::<MyFilteringHistoryOrdersTable>()
                .await
                .map_mm_err()?;

            table
                .get_item_by_unique_index("uuid", uuid)
                .await
                .map_mm_err()?
                .map(|(_item_id, MyFilteringHistoryOrdersTable { status, .. })| status)
                .or_mm_err(|| MyOrdersError::NoSuchOrder { uuid })
        }

        async fn save_maker_order_in_filtering_history(&self, order: &MakerOrder) -> MyOrdersResult<()> {
            let item = maker_order_to_filtering_history_item(order, "Created".to_owned(), false)?;

            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction
                .table::<MyFilteringHistoryOrdersTable>()
                .await
                .map_mm_err()?;
            table.add_item(&item).await.map_mm_err()?;
            Ok(())
        }

        async fn save_taker_order_in_filtering_history(&self, order: &TakerOrder) -> MyOrdersResult<()> {
            let item = taker_order_to_filtering_history_item(order, "Created".to_owned())?;

            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction
                .table::<MyFilteringHistoryOrdersTable>()
                .await
                .map_mm_err()?;
            table.add_item(&item).await.map_mm_err()?;
            Ok(())
        }

        async fn update_maker_order_in_filtering_history(&self, order: &MakerOrder) -> MyOrdersResult<()> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction
                .table::<MyFilteringHistoryOrdersTable>()
                .await
                .map_mm_err()?;
            // get the previous item to see if the order was taker
            let (item_id, prev_item) = table
                .get_item_by_unique_index("uuid", order.uuid)
                .await
                .map_mm_err()?
                .or_mm_err(|| MyOrdersError::NoSuchOrder { uuid: order.uuid })?;

            let item = maker_order_to_filtering_history_item(order, "Updated".to_owned(), prev_item.was_taker)?;
            table.replace_item(item_id, &item).await.map_mm_err()?;
            Ok(())
        }

        async fn update_order_status_in_filtering_history(&self, uuid: Uuid, status: String) -> MyOrdersResult<()> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction
                .table::<MyFilteringHistoryOrdersTable>()
                .await
                .map_mm_err()?;

            let (item_id, mut item) = table
                .get_item_by_unique_index("uuid", uuid)
                .await
                .map_mm_err()?
                .or_mm_err(|| MyOrdersError::NoSuchOrder { uuid })?;

            item.status = status;
            table.replace_item(item_id, &item).await.map_mm_err()?;
            Ok(())
        }

        async fn update_was_taker_in_filtering_history(&self, uuid: Uuid) -> MyOrdersResult<()> {
            let db = self.ctx.ordermatch_db().await.map_mm_err()?;
            let transaction = db.transaction().await.map_mm_err()?;
            let table = transaction
                .table::<MyFilteringHistoryOrdersTable>()
                .await
                .map_mm_err()?;

            let (item_id, mut item) = table
                .get_item_by_unique_index("uuid", uuid)
                .await
                .map_mm_err()?
                .or_mm_err(|| MyOrdersError::NoSuchOrder { uuid })?;

            item.was_taker = true;
            table.replace_item(item_id, &item).await.map_mm_err()?;
            Ok(())
        }
    }

    pub(super) fn maker_order_to_filtering_history_item(
        order: &MakerOrder,
        status: String,
        was_taker: bool,
    ) -> MyOrdersResult<MyFilteringHistoryOrdersTable> {
        let price_dec = order.price.to_decimal();
        let price = price_dec.to_f64().or_mm_err(|| {
            let error = format!("Couldn't convert the order price '{}' to f64", price_dec);
            MyOrdersError::ErrorSerializing(error)
        })?;

        let volume_dec = order.max_base_vol.to_decimal();
        let volume = volume_dec.to_f64().or_mm_err(|| {
            let error = format!("Couldn't convert the order volume '{}' to f64", volume_dec);
            MyOrdersError::ErrorSerializing(error)
        })?;

        Ok(MyFilteringHistoryOrdersTable {
            uuid: order.uuid,
            order_type: "Maker".to_owned(),
            initial_action: "Sell".to_owned(),
            base: order.base.clone(),
            rel: order.rel.clone(),
            price,
            volume,
            created_at: order.created_at as u32,
            last_updated: order.updated_at.unwrap_or(0) as u32,
            was_taker,
            status,
        })
    }

    pub(super) fn taker_order_to_filtering_history_item(
        order: &TakerOrder,
        status: String,
    ) -> MyOrdersResult<MyFilteringHistoryOrdersTable> {
        let price_dec = order.request.rel_amount.to_decimal() / order.request.base_amount.to_decimal();
        let price = price_dec.to_f64().or_mm_err(|| {
            let error = format!("Couldn't convert the order price '{}' to f64", price_dec);
            MyOrdersError::ErrorSerializing(error)
        })?;

        let volume_dec = order.request.base_amount.to_decimal();
        let volume = volume_dec.to_f64().or_mm_err(|| {
            let error = format!("Couldn't convert the order volume '{}' to f64", volume_dec);
            MyOrdersError::ErrorSerializing(error)
        })?;

        Ok(MyFilteringHistoryOrdersTable {
            uuid: order.request.uuid,
            order_type: "Taker".to_owned(),
            initial_action: format!("{:?}", order.request.action),
            base: order.request.base.clone(),
            rel: order.request.rel.clone(),
            price,
            volume,
            created_at: order.created_at as u32,
            last_updated: order.created_at as u32,
            was_taker: false,
            status,
        })
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod native_tests {
    use super::*;
    use crate::mm2::lp_ordermatch::{my_maker_order_file_path, my_maker_orders_dir};
    use crate::mm2::lp_swap::swap_versioning::SwapVersion;
    use common::{block_on, new_uuid, now_ms};
    use mm2_core::mm_ctx::MmCtxBuilder;
    use std::collections::HashMap;

    fn maker_order_for_test() -> MakerOrder {
        MakerOrder {
            base: "BASE".to_owned(),
            rel: "REL".to_owned(),
            created_at: now_ms(),
            updated_at: Some(now_ms()),
            max_base_vol: 10.into(),
            min_base_vol: 0.into(),
            price: 1.into(),
            matches: HashMap::new(),
            started_swaps: Vec::new(),
            uuid: new_uuid(),
            conf_settings: None,
            changes_history: None,
            save_in_history: true,
            base_orderbook_ticker: None,
            rel_orderbook_ticker: None,
            p2p_privkey: None,
            swap_version: SwapVersion::default(),
            timeout_in_minutes: None,
        }
    }

    /// Saving an order record twice replaces it atomically: the second content loads back and no temp file is
    /// left in the orders directory.
    #[test]
    fn save_order_twice_loads_latest_and_leaves_no_tmp() {
        let dbdir = std::env::temp_dir().join(format!("kdf-my-orders-{}", Uuid::new_v4()));
        let ctx = MmCtxBuilder::default()
            .with_conf(serde_json::json!({ "dbdir": dbdir.to_str().unwrap() }))
            .into_mm_arc();
        std::fs::create_dir_all(my_maker_orders_dir(&ctx)).unwrap();
        let storage = MyOrdersStorage::new(ctx.clone());

        let mut order = maker_order_for_test();
        block_on(storage.save_new_active_maker_order(&order)).unwrap();
        order.max_base_vol = 7.into();
        block_on(storage.save_new_active_maker_order(&order)).unwrap();

        let loaded = block_on(storage.load_active_maker_order(order.uuid)).unwrap();
        assert_eq!(loaded, order);

        let names: Vec<_> = std::fs::read_dir(my_maker_orders_dir(&ctx))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let expected = my_maker_order_file_path(&ctx, &order.uuid)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(names, vec![expected]);
        let _ = std::fs::remove_dir_all(&dbdir);
    }
}

#[cfg(all(test, target_arch = "wasm32"))]
mod tests {
    use super::wasm_impl::{maker_order_to_filtering_history_item, taker_order_to_filtering_history_item};
    use super::*;
    use crate::mm2::lp_ordermatch::ordermatch_wasm_db::{ItemId, MyFilteringHistoryOrdersTable};
    use crate::mm2::lp_ordermatch::{MatchBy, OrderType, OrdermatchContext, TakerAction, TakerRequest};
    use crate::mm2::lp_swap::swap_versioning::SwapVersion;
    use common::{new_uuid, now_ms};
    use futures::compat::Future01CompatExt;
    use itertools::Itertools;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use mm2_db::indexed_db::TableSignature;
    use std::collections::HashMap;
    use wasm_bindgen_test::*;

    wasm_bindgen_test_configure!(run_in_browser);

    fn maker_order_for_test() -> MakerOrder {
        MakerOrder {
            base: "BASE".to_owned(),
            rel: "REL".to_owned(),
            created_at: now_ms(),
            updated_at: Some(now_ms()),
            max_base_vol: 10.into(),
            min_base_vol: 0.into(),
            price: 1.into(),
            matches: HashMap::new(),
            started_swaps: Vec::new(),
            uuid: new_uuid(),
            conf_settings: None,
            changes_history: None,
            save_in_history: true,
            base_orderbook_ticker: None,
            rel_orderbook_ticker: None,
            p2p_privkey: None,
            swap_version: SwapVersion::default(),
            timeout_in_minutes: None,
        }
    }

    fn taker_order_for_test() -> TakerOrder {
        TakerOrder {
            request: TakerRequest {
                base: "BASE".to_owned(),
                rel: "REL".to_owned(),
                uuid: new_uuid(),
                dest_pub_key: Default::default(),
                sender_pubkey: Default::default(),
                base_amount: 10.into(),
                rel_amount: 20.into(),
                action: TakerAction::Buy,
                match_by: MatchBy::Any,
                conf_settings: None,
                base_protocol_info: None,
                rel_protocol_info: None,
                swap_version: SwapVersion::default(),
            },
            matches: HashMap::new(),
            created_at: now_ms(),
            order_type: OrderType::GoodTillCancelled,
            min_volume: 0.into(),
            timeout: 30,
            save_in_history: true,
            base_orderbook_ticker: None,
            rel_orderbook_ticker: None,
            p2p_privkey: None,
            request_offers_swap_v2: false,
        }
    }

    async fn get_all_items<Table: TableSignature>(ctx: &MmArc) -> Vec<Table> {
        let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).unwrap();
        let db = ordermatch_ctx.ordermatch_db().await.unwrap();
        let transaction = db.transaction().await.unwrap();
        let table = transaction.table::<Table>().await.unwrap();
        table
            .get_all_items()
            .await
            .expect("Error getting items")
            .into_iter()
            .map(|(_item_id, item)| item)
            .collect()
    }

    #[wasm_bindgen_test]
    async fn test_delete_my_maker_order() {
        let ctx = MmCtxBuilder::new().with_test_db_namespace().into_mm_arc();
        let storage = MyOrdersStorage::new(ctx.clone());

        let maker1 = maker_order_for_test();

        // Save the `maker1` order and remove it with the `InsufficientBalance` reason.
        // The order has to be saved in history table.

        save_my_new_maker_order(ctx.clone(), &maker1).await.unwrap();
        delete_my_maker_order(
            ctx.clone(),
            maker1.clone(),
            MakerOrderCancellationReason::InsufficientBalance,
        )
        .compat()
        .await
        .unwrap();

        let actual_active_maker_orders = storage
            .load_active_taker_orders()
            .await
            .expect("!MyOrdersStorage::load_active_taker_orders");
        assert!(actual_active_maker_orders.is_empty());
        let actual_history_order = storage
            .load_order_from_history(maker1.uuid)
            .await
            .expect("!MyOrdersStorage::load_order_from_history");
        assert_eq!(actual_history_order, Order::Maker(maker1.clone()));
        let actual_filtering_history_items = get_all_items::<MyFilteringHistoryOrdersTable>(&ctx).await;
        let expected_filtering_history_items =
            vec![maker_order_to_filtering_history_item(&maker1, "InsufficientBalance".to_owned(), false).unwrap()];
        assert_eq!(actual_filtering_history_items, expected_filtering_history_items);
    }

    #[wasm_bindgen_test]
    async fn test_delete_my_taker_order() {
        let ctx = MmCtxBuilder::new().with_test_db_namespace().into_mm_arc();
        let storage = MyOrdersStorage::new(ctx.clone());

        let taker1 = taker_order_for_test();
        let taker2 = TakerOrder {
            created_at: 10000,
            timeout: 10,
            ..taker_order_for_test()
        };

        // Save the `taker1` order and remove it with the `TimedOut` reason.
        // The order has to be saved in history table.

        save_my_new_taker_order(ctx.clone(), &taker1).await.unwrap();
        delete_my_taker_order(ctx.clone(), taker1.clone(), TakerOrderCancellationReason::TimedOut)
            .compat()
            .await
            .unwrap();

        let actual_active_taker_orders = storage
            .load_active_taker_orders()
            .await
            .expect("!MyOrdersStorage::load_active_taker_orders");
        assert!(actual_active_taker_orders.is_empty());
        let actual_history_order = storage
            .load_order_from_history(taker1.request.uuid)
            .await
            .expect("!MyOrdersStorage::load_order_from_history");
        assert_eq!(actual_history_order, Order::Taker(taker1.clone()));
        let actual_filtering_history_items = get_all_items::<MyFilteringHistoryOrdersTable>(&ctx).await;
        let expected_filtering_history_items =
            vec![taker_order_to_filtering_history_item(&taker1, "TimedOut".to_owned()).unwrap()];
        assert_eq!(actual_filtering_history_items, expected_filtering_history_items);

        // Save the `taker2` order and remove it with the `ToMaker` reason.
        // The order hasn't to be saved in history as it's assumed to be active as a `MakerOrder`.

        save_my_new_taker_order(ctx.clone(), &taker2).await.unwrap();
        delete_my_taker_order(ctx.clone(), taker2.clone(), TakerOrderCancellationReason::ToMaker)
            .compat()
            .await
            .unwrap();

        let actual_active_taker_orders = storage
            .load_active_taker_orders()
            .await
            .expect("!MyOrdersStorage::load_active_taker_orders");
        assert!(actual_active_taker_orders.is_empty());
        let error = storage.load_order_from_history(taker2.request.uuid).await.expect_err(
            "!MyOrdersStorage::load_order_from_history should have failed with the 'MyOrdersError::NoSuchOrder' error",
        );
        assert_eq!(error.into_inner(), MyOrdersError::NoSuchOrder {
            uuid: taker2.request.uuid
        });
    }

    /// A conversion replaces a maker record of the same order that is stored already, and deletes the taker record.
    #[wasm_bindgen_test]
    async fn test_replace_taker_record_by_maker_record() {
        let ctx = MmCtxBuilder::new().with_test_db_namespace().into_mm_arc();
        let storage = MyOrdersStorage::new(ctx.clone());
        let ordermatch_ctx = OrdermatchContext::from_ctx(&ctx).unwrap();

        let taker = taker_order_for_test();
        let uuid = taker.request.uuid;
        let maker = MakerOrder::from(taker.clone());
        let older = MakerOrder {
            max_base_vol: 1.into(),
            ..maker.clone()
        };
        save_my_new_taker_order(ctx.clone(), &taker).await.unwrap();
        storage.save_new_active_maker_order(&older).await.unwrap();
        assert_eq!(storage.load_active_taker_order(uuid).await.unwrap(), taker);

        replace_taker_record_by_maker_record(&ctx, &ordermatch_ctx, &taker, &maker, now_ms())
            .await
            .unwrap();

        assert_eq!(storage.load_active_maker_orders().await.unwrap(), vec![maker]);
        let error = storage.load_active_taker_order(uuid).await.unwrap_err();
        assert_eq!(error.into_inner(), MyOrdersError::NoSuchOrder { uuid });
    }

    #[wasm_bindgen_test]
    async fn test_load_active_maker_taker_orders() {
        let ctx = MmCtxBuilder::new().with_test_db_namespace().into_mm_arc();
        let storage = MyOrdersStorage::new(ctx.clone());

        let maker1 = maker_order_for_test();
        let mut maker2 = MakerOrder {
            base: "DOC".to_owned(),
            rel: "MARTY".to_owned(),
            ..maker_order_for_test()
        };
        let taker1 = taker_order_for_test();

        // Save the `taker1` order and remove it with the `TimedOut` reason.
        // The order has to be saved in history table.

        save_my_new_taker_order(ctx.clone(), &taker1).await.unwrap();
        save_my_new_maker_order(ctx.clone(), &maker1).await.unwrap();
        save_my_new_maker_order(ctx.clone(), &maker2).await.unwrap();

        maker2.rel = "KMD".to_owned();
        storage
            .update_active_maker_order(&maker2)
            .await
            .expect("!MyOrdersStorage::update_active_maker_order");

        let actual_maker_orders: Vec<_> = storage
            .load_active_maker_orders()
            .await
            .expect("!MyOrdersStorage::load_active_maker_orders")
            .into_iter()
            .sorted_by(|x, y| x.uuid.cmp(&y.uuid))
            .collect();
        let expected_maker_orders: Vec<_> = vec![maker1, maker2]
            .into_iter()
            .sorted_by(|x, y| x.uuid.cmp(&y.uuid))
            .collect();
        assert_eq!(actual_maker_orders, expected_maker_orders);

        let actual_taker_orders: Vec<_> = storage
            .load_active_taker_orders()
            .await
            .expect("!MyOrdersStorage::load_active_taker_orders");
        let expected_taker_orders = vec![taker1];
        assert_eq!(actual_taker_orders, expected_taker_orders);
    }

    #[wasm_bindgen_test]
    async fn test_filtering_history() {
        let ctx = MmCtxBuilder::new().with_test_db_namespace().into_mm_arc();
        let storage = MyOrdersStorage::new(ctx.clone());

        let maker1 = maker_order_for_test();
        let mut maker2 = MakerOrder {
            base: "DOC".to_owned(),
            rel: "MARTY".to_owned(),
            ..maker_order_for_test()
        };
        let taker1 = taker_order_for_test();

        storage
            .save_maker_order_in_filtering_history(&maker1)
            .await
            .expect("!MyOrdersStorage::save_maker_order_in_filtering_history");
        storage
            .save_maker_order_in_filtering_history(&maker2)
            .await
            .expect("!MyOrdersStorage::save_maker_order_in_filtering_history");
        storage
            .save_taker_order_in_filtering_history(&taker1)
            .await
            .expect("!MyOrdersStorage::save_taker_order_in_filtering_history");

        storage
            .update_order_status_in_filtering_history(taker1.request.uuid, "MyCustomStatus".to_owned())
            .await
            .expect("!MyOrdersStorage::update_order_status_in_filtering_history");

        maker2.base = "KMD".to_owned();
        storage
            .update_maker_order_in_filtering_history(&maker2)
            .await
            .expect("MyOrdersStorage::update_maker_order_in_filtering_history");

        storage
            .update_was_taker_in_filtering_history(maker1.uuid)
            .await
            .expect("MyOrdersStorage::update_was_taker_in_filtering_history");

        let actual_items: Vec<_> = get_all_items::<MyFilteringHistoryOrdersTable>(&ctx)
            .await
            .into_iter()
            .sorted_by(|x, y| x.uuid.cmp(&y.uuid))
            .collect();

        let expected_items: Vec<_> = vec![
            maker_order_to_filtering_history_item(&maker1, "Created".to_owned(), true).unwrap(),
            maker_order_to_filtering_history_item(&maker2, "Updated".to_owned(), false).unwrap(),
            taker_order_to_filtering_history_item(&taker1, "MyCustomStatus".to_owned()).unwrap(),
        ]
        .into_iter()
        .sorted_by(|x, y| x.uuid.cmp(&y.uuid))
        .collect();

        assert_eq!(actual_items, expected_items);

        let taker1_status = storage
            .select_order_status(taker1.request.uuid)
            .await
            .expect("!MyOrdersStorage::select_order_status");
        assert_eq!(taker1_status, "MyCustomStatus");

        let unknown_uuid = new_uuid();
        let err = storage
            .select_order_status(unknown_uuid)
            .await
            .expect_err("!MyOrdersStorage::select_order_status should have failed");
        assert_eq!(err.into_inner(), MyOrdersError::NoSuchOrder { uuid: unknown_uuid });
    }
}
