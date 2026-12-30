//! # Purpose
//!
//! The own maker orders that the step for the missing own orders keeps although their volume could not be read (CRD
//! ch.60 R60.4.6 item 5, and its Reloaded divergence `keep_order_on_failed_read`): the balance read or the fee read of
//! the re-announcement failed for another cause than a balance too small. Such an order is not cancelled. It stays
//! stored and out of the order book, nothing about it is published, a request for it gets no answer, and the RPC
//! answers show it as paused; the next pass of the step reads again.
//!
//! An order is kept when the switch is on, or when the claim fee state has left it to the step to be announced
//! (`claim_fee_minimum`, whose own switch is `min_volume_claim_fee_multiple: 0`): that state has no counterpart in the
//! reference, so such an order is kept with the switch off too.
//!
//! # Public exports
//!
//! - [`FailedReadKeep`]: the kept orders, in the `OrdermatchContext`.
//! - [`keep_order_on_failed_read_enabled`]: the switch.
//! - [`keeps_after_failed_read`]: whether an order whose volume could not be read is kept; the first failure of an order
//!   is logged once.
//! - [`is_kept`], [`kept_reason`]: what the request handling, the announcements, the updates and the RPC answers ask.
//! - [`release`]: the order is announced, held back by the claim fee, or no longer an own order.
//!
//! # Invariants
//!
//! - The lock is never held across an await and no other lock is taken while it is held; the line is logged after it
//!   is released. It may be taken while another lock is held.
//! - An order stays kept only while it is not announced: its announcement and its removal release it.

use super::*;
use common::log::id_for_log;
use std::collections::HashSet;

/// Why a kept order is not announced, as the RPC answers show it.
const KEPT_REASON: &str = "not announced yet: its volume could not be read; it is tried again";

/// The own maker orders kept after a failed read.
#[derive(Default)]
pub(crate) struct FailedReadKeep {
    kept: HashSet<Uuid>,
    /// The lines logged since the node started, in order.
    #[cfg(test)]
    lines: Vec<String>,
}

impl FailedReadKeep {
    /// The lines logged since the node started.
    #[cfg(test)]
    pub(crate) fn lines(&self) -> Vec<String> { self.lines.clone() }
}

/// The MM2.json boolean `keep_order_on_failed_read`, default `true`. Only an explicit JSON `false` restores the
/// cancellation of R60.4.6 item 5 for an order whose volume could not be read, which is the reference behaviour.
pub(crate) fn keep_order_on_failed_read_enabled(ctx: &MmArc) -> bool {
    ctx.conf["keep_order_on_failed_read"].as_bool() != Some(false)
}

/// Whether the own order `uuid`, whose volume the step for the missing own orders could not read for another cause
/// than a balance too small, stays as it is instead of being cancelled: the switch is on, or the claim fee state left
/// the order to the step to be announced. A kept order is logged once, when it is first kept.
pub(crate) fn keeps_after_failed_read(ctx: &MmArc, ordermatch_ctx: &OrdermatchContext, uuid: Uuid) -> bool {
    if !keep_order_on_failed_read_enabled(ctx) && !claim_fee_minimum::is_to_announce(ordermatch_ctx, &uuid) {
        return false;
    }
    let line = {
        let mut keep = ordermatch_ctx.failed_read_keep.lock();
        let line = keep.kept.insert(uuid).then(|| {
            format!(
                "Maker order {} is not announced yet: its volume could not be read; it is tried again",
                id_for_log(&uuid)
            )
        });
        #[cfg(test)]
        keep.lines.extend(line.clone());
        line
    };
    if let Some(line) = line {
        log::warn!("{}", line);
    }
    true
}

/// Whether the own order is kept after a failed read.
pub(crate) fn is_kept(ordermatch_ctx: &OrdermatchContext, uuid: &Uuid) -> bool {
    ordermatch_ctx.failed_read_keep.lock().kept.contains(uuid)
}

/// Why the order is not announced, `None` when it is not kept.
pub(crate) fn kept_reason(ordermatch_ctx: &OrdermatchContext, uuid: &Uuid) -> Option<String> {
    is_kept(ordermatch_ctx, uuid).then(|| KEPT_REASON.to_owned())
}

/// Ends the keep of the order: it is announced, held back by the claim fee, or no longer an own order.
pub(crate) fn release(ordermatch_ctx: &OrdermatchContext, uuid: &Uuid) {
    ordermatch_ctx.failed_read_keep.lock().kept.remove(uuid);
}
