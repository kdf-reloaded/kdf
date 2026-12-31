//! `my_swap_recovery_status` (CRD ch.51 R105): what the node knows about the recovery of one swap, from the saved swap
//! and the recovery record only. It asks no node, needs no coin to be activated, builds and sends nothing and writes
//! nothing.
//!
//! The method's name lives in [`SWAP_RECOVERY_STATUS_METHOD`] only, which both dispatchers use.

use super::claim_retry::ClaimRetry;
use super::maker_swap::MakerSwapEvent as LegacyMakerEvent;
use super::maker_swap_v2::{maker_claim_care_limit_state, recoverable_maker_refund, MakerSwapEvent as MakerV2Event};
use super::one_host_v2::{maker_completed, recovered_later_of_v2, taker_completed, v2_swap_failed};
use super::recovery_record::{load_attempts, recovered_later_of, refunded_to_the_maker, RecoveredLater, RecoveryEntry};
use super::swap_v2_common::RecoveryInFlight;
use super::taker_swap::TakerSwapEvent as LegacyTakerEvent;
use super::taker_swap_v2::{recoverable_taker_refund, taker_claim_care_end, TakerClaimCareEnd,
                           TakerSwapEvent as TakerV2Event};
use super::v2_claim_care::{claim_care_end_shown_recoverable, claimed_coin};
use super::{RecoveredSwapAction, SavedSwap, SavedSwapIo, SwapError, TransactionIdentifier, MAKER_SWAP_V2_TYPE,
            TAKER_SWAP_V2_TYPE};
use coins::utxo::utxo_standard::UtxoStandardCoin;
use common::HttpStatusCode;
use derive_more::Display;
use http::{Response, StatusCode};
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use rpc::v1::types::Bytes as BytesJson;
use serde_json::Value as Json;
use uuid::Uuid;

/// The name of the method on both surfaces. Renaming the method means changing this constant only.
pub const SWAP_RECOVERY_STATUS_METHOD: &str = "my_swap_recovery_status";

/// After the lock time of its own payment plus this many seconds a legacy swap's refund is no longer refused by the
/// node's clock (CRD ch.51 R18, R31).
const LEGACY_REFUND_DELAY_SECS: u64 = 3700;

/// The request of `my_swap_recovery_status`.
#[derive(Deserialize)]
pub struct SwapRecoveryStatusRequest {
    pub uuid: Uuid,
    #[serde(flatten)]
    pub options: SwapRecoveryStatusOptions,
}

/// The optional members of the request (CRD ch.51 R116; status note of 2026-12-14 after R105, item 10).
#[derive(Default, Deserialize)]
pub struct SwapRecoveryStatusOptions {
    #[serde(default)]
    pub include_recovery_preview: bool,
    /// The bytes of a claim are answered on request (CRD ch.51, status note of 2026-12-14 after R105, items 10 and
    /// 11): with `true`, the item of a claim in `failed_sends` and in `recorded_by_swap` and a claim entry of
    /// `attempts` have their bytes in full; without it, their `tx_hex` is empty. An entry of `attempts` without an
    /// action is answered like a claim entry.
    #[serde(default)]
    pub include_claim_bytes: bool,
}

/// What the recovery preview found (CRD ch.51 R116 item 1).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RecoveryPreview {
    /// The recovery reached the point where it would hand a claim or a refund to the coin.
    WouldSend { action: RecoveredSwapAction, coin: String },
    /// The recovery ended before it, with the text `recover_funds_of_swap` would have answered.
    WouldRefuse { error: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SwapRole {
    Maker,
    Taker,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SwapRecordVersion {
    Legacy,
    V2,
}

/// Who sent a transaction that the saved events hold.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordedSource {
    /// The node's own run of the swap.
    Swap,
    /// A watcher.
    Watcher,
}

/// A claim or a refund that the saved events of the swap hold (R105 item 6).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RecordedTransaction {
    pub action: RecoveredSwapAction,
    pub coin: String,
    /// Absent for a swap of version two: its events hold the bytes of the transaction and not its hash.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tx_hash: Option<BytesJson>,
    pub tx_hex: BytesJson,
    pub source: RecordedSource,
}

/// The transaction of a send-failure event of a legacy swap that holds the member `failed_tx` (CRD ch.51, status note
/// of 2026-12-14 after R105, item 9).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FailedSend {
    /// The type name of the event.
    pub event: String,
    /// The ticker of the coin the transaction is of.
    pub coin: String,
    pub tx_hash: BytesJson,
    /// The bytes in full, as the saved record holds them. In the item of a claim they are empty unless the request
    /// sets `include_claim_bytes` (CRD ch.51, status note of 2026-12-14 after R105, item 10).
    pub tx_hex: BytesJson,
}

/// The result of `my_swap_recovery_status` (R105).
#[derive(Debug, Serialize)]
pub struct SwapRecoveryStatus {
    pub uuid: Uuid,
    pub role: SwapRole,
    pub version: SwapRecordVersion,
    pub finished: bool,
    pub recoverable: bool,
    /// For a legacy swap only: the lock time of the node's own payment plus 3700 seconds, in seconds since the epoch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refund_not_before: Option<u64>,
    /// A claim item has its bytes on request only (CRD ch.51, status note of 2026-12-14 after R105, item 11).
    pub recorded_by_swap: Vec<RecordedTransaction>,
    pub recovery_running: bool,
    /// The entries of the recovery record. A claim entry, and an entry without an action, has its bytes and those of
    /// its replaced transactions on request only (CRD ch.51, status note of 2026-12-14 after R105, item 11).
    pub(super) attempts: Vec<RecoveryEntry>,
    /// One item per send-failure event of the saved swap that holds the member `failed_tx`, in the order of the
    /// events (CRD ch.51, status note of 2026-12-14 after R105, item 9). Always present; empty when the events hold
    /// no such member and for a swap of version two. The item of a claim has its bytes on request only (item 10).
    pub failed_sends: Vec<FailedSend>,
    /// The tries to send the claim of a legacy taker swap, as the saved swap holds them; absent when it holds none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim_retry: Option<ClaimRetry>,
    /// What a swap that ended as failed got later, from the entries of `attempts` ([`recovered_later_of`], for a swap
    /// of version two [`recovered_later_of_v2`]); absent for every other swap and when the record holds no such entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovered_later: Option<RecoveredLater>,
    /// Only with `include_recovery_preview` (R116).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_preview: Option<RecoveryPreview>,
}

/// The failures of `my_swap_recovery_status`. The `Display` text of `NoSwapWithUuid` is the text `recover_funds_of_swap`
/// answers for a uuid without a saved swap.
#[derive(Debug, Display, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum SwapRecoveryStatusError {
    #[display(fmt = "swap data is not found")]
    NoSwapWithUuid(Uuid),
    /// `include_recovery_preview` for a swap of version two (R116).
    #[display(fmt = "The recovery preview is not available for a swap of version two")]
    RecoveryPreviewNotAvailable(Uuid),
    /// The saved swap or the recovery record could not be read. The payload is the whole text.
    #[display(fmt = "{}", _0)]
    InternalError(String),
}

impl HttpStatusCode for SwapRecoveryStatusError {
    fn status_code(&self) -> StatusCode {
        match self {
            SwapRecoveryStatusError::NoSwapWithUuid(_) | SwapRecoveryStatusError::RecoveryPreviewNotAvailable(_) => {
                StatusCode::BAD_REQUEST
            },
            SwapRecoveryStatusError::InternalError(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

fn internal(e: impl ToString) -> MmError<SwapRecoveryStatusError> {
    MmError::new(SwapRecoveryStatusError::InternalError(e.to_string()))
}

/// The form of hidden bytes in the answer: an empty `tx_hex` (CRD ch.51, status note of 2026-12-14 after R105, items 10
/// and 11).
fn hidden_bytes() -> BytesJson { BytesJson::default() }

impl SwapRecoveryStatus {
    /// The bytes of a claim are answered on request (CRD ch.51, status note of 2026-12-14 after R105, item 11). A
    /// claim is an item of `recorded_by_swap` whose action is `SpentOtherPayment`, and an entry of `attempts` whose
    /// action is `SpentOtherPayment`. An entry of `attempts` without an action is treated as a claim: the record
    /// then does not say what its transaction is. In the answer's own copy:
    /// * such an entry of `attempts` keeps `tx_hash`; its `tx_hex`, when the entry has the member, is emptied; every
    ///   item of its `refused_before` keeps `tx_hash` and `error` and has `tx_hex` emptied;
    /// * a claim item of `recorded_by_swap` has `tx_hex` emptied, of a legacy swap and of a swap of version two, sent
    ///   by the swap or by a watcher.
    ///
    /// An entry or an item of another action is not changed. An entry without an action and without a transaction
    /// has no member to empty. The claim items of `failed_sends` are built without their bytes (item 10).
    fn hide_claim_bytes(&mut self) {
        let claims = self
            .attempts
            .iter_mut()
            .filter(|entry| matches!(entry.action, None | Some(RecoveredSwapAction::SpentOtherPayment)));
        for entry in claims {
            if let Some(tx_hex) = entry.tx_hex.as_mut() {
                *tx_hex = hidden_bytes();
            }
            for replaced in entry.refused_before.iter_mut() {
                replaced.tx_hex = hidden_bytes();
            }
        }
        let claims = self
            .recorded_by_swap
            .iter_mut()
            .filter(|item| item.action == RecoveredSwapAction::SpentOtherPayment);
        for item in claims {
            item.tx_hex = hidden_bytes();
        }
    }
}

/// The typed core of `my_swap_recovery_status`: reads the saved swap and the recovery record of `req.uuid`.
///
/// The bytes of a claim are answered on request (CRD ch.51, status note of 2026-12-14 after R105, items 10 and 11):
/// without `include_claim_bytes` they are emptied in the answer as its last step, after every other member is built.
/// The answer is a copy of its own: the saved swap, the recovery record and what the recovery reads are not changed.
pub async fn swap_recovery_status_core(
    ctx: MmArc,
    req: SwapRecoveryStatusRequest,
) -> Result<SwapRecoveryStatus, MmError<SwapRecoveryStatusError>> {
    let include_claim_bytes = req.options.include_claim_bytes;
    let mut answer = status_of_request(ctx, req).await?;
    if !include_claim_bytes {
        answer.hide_claim_bytes();
    }
    Ok(answer)
}

/// The status of the swap of `req.uuid` as the saved swap and the recovery record hold it. The claim items of
/// `failed_sends` follow `include_claim_bytes`; `attempts` and `recorded_by_swap` are as stored.
async fn status_of_request(
    ctx: MmArc,
    req: SwapRecoveryStatusRequest,
) -> Result<SwapRecoveryStatus, MmError<SwapRecoveryStatusError>> {
    let uuid = req.uuid;
    let include_recovery_preview = req.options.include_recovery_preview;
    if let Ok(Some(swap_type)) = super::swap_v2_rpcs::get_swap_type(&ctx, &uuid).await {
        if include_recovery_preview && (swap_type == MAKER_SWAP_V2_TYPE || swap_type == TAKER_SWAP_V2_TYPE) {
            return MmError::err(SwapRecoveryStatusError::RecoveryPreviewNotAvailable(uuid));
        }
        // The stored record of a version-two swap holds the finished flag that `my_swap_status` answers; it is used
        // as it is. The coins and the events are read from the same row.
        if swap_type == MAKER_SWAP_V2_TYPE {
            let row = super::swap_v2_rpcs::get_maker_swap_data_for_rpc(&ctx, &uuid)
                .await
                .map_err(|e| internal(e.get_inner()))?
                .or_mm_err(|| SwapRecoveryStatusError::NoSwapWithUuid(uuid))?;
            let (maker_coin, taker_coin) = (row.my_coin(), row.other_coin());
            return status(&ctx, uuid, SwapRole::Maker, SwapRecordVersion::V2, StatusFacts {
                finished: row.is_finished(),
                // A refund-step ending, or the 30-day end of the claim's care on a claimed coin whose config entry
                // is of the UTXO family ([`claim_care_end_shown_recoverable`]).
                recoverable: recoverable_maker_refund::<UtxoStandardCoin, UtxoStandardCoin>(row.events()).is_some()
                    || (maker_claim_care_limit_state::<UtxoStandardCoin, UtxoStandardCoin>(row.events()).is_some()
                        && claim_care_end_shown_recoverable(
                            &ctx,
                            claimed_coin(MAKER_SWAP_V2_TYPE, maker_coin, taker_coin),
                        )),
                refund_not_before: None,
                recorded_by_swap: maker_v2_recorded(row.events(), maker_coin, taker_coin),
                failed_sends: Vec::new(),
                claim_retry: None,
                recovered_later: v2_swap_failed(row.is_finished(), maker_completed(row.events().last())).then_some(
                    RecoveredLaterRule::V2 {
                        swap_type: MAKER_SWAP_V2_TYPE,
                    },
                ),
            })
            .await;
        }
        if swap_type == TAKER_SWAP_V2_TYPE {
            let row = super::swap_v2_rpcs::get_taker_swap_data_for_rpc(&ctx, &uuid)
                .await
                .map_err(|e| internal(e.get_inner()))?
                .or_mm_err(|| SwapRecoveryStatusError::NoSwapWithUuid(uuid))?;
            // The taker's row names its own coin, the taker coin, first.
            let (maker_coin, taker_coin) = (row.other_coin(), row.my_coin());
            return status(&ctx, uuid, SwapRole::Taker, SwapRecordVersion::V2, StatusFacts {
                finished: row.is_finished(),
                // As for the maker; the taker's Lost end is answered without a send and is not shown recoverable.
                recoverable: recoverable_taker_refund::<UtxoStandardCoin, UtxoStandardCoin>(row.events()).is_some()
                    || (matches!(
                        taker_claim_care_end::<UtxoStandardCoin, UtxoStandardCoin>(row.events()),
                        Some(TakerClaimCareEnd::AtLimit(_))
                    ) && claim_care_end_shown_recoverable(
                        &ctx,
                        claimed_coin(TAKER_SWAP_V2_TYPE, maker_coin, taker_coin),
                    )),
                refund_not_before: None,
                recorded_by_swap: taker_v2_recorded(row.events(), maker_coin, taker_coin),
                failed_sends: Vec::new(),
                claim_retry: None,
                recovered_later: v2_swap_failed(row.is_finished(), taker_completed(row.events().last())).then_some(
                    RecoveredLaterRule::V2 {
                        swap_type: TAKER_SWAP_V2_TYPE,
                    },
                ),
            })
            .await;
        }
    }
    let swap = match SavedSwap::load_my_swap_from_db(&ctx, uuid).await {
        Ok(Some(swap)) => swap,
        Ok(None) => return MmError::err(SwapRecoveryStatusError::NoSwapWithUuid(uuid)),
        Err(e) => return Err(internal(e.get_inner())),
    };
    let maker_coin = swap.maker_coin_ticker().map_err(internal)?;
    let taker_coin = swap.taker_coin_ticker().map_err(internal)?;
    let facts = StatusFacts {
        finished: match &swap {
            SavedSwap::Maker(saved) => saved.is_finished(),
            SavedSwap::Taker(saved) => saved.is_finished(),
        },
        recoverable: swap.is_recoverable(),
        refund_not_before: legacy_refund_not_before(&swap),
        recorded_by_swap: legacy_recorded(&swap, &maker_coin, &taker_coin),
        failed_sends: legacy_failed_sends(&swap, &maker_coin, &taker_coin, req.options.include_claim_bytes),
        claim_retry: match &swap {
            SavedSwap::Maker(_) => None,
            SavedSwap::Taker(saved) => saved.claim_retry.clone(),
        },
        recovered_later: (swap.is_finished() && !swap.is_finished_and_success()).then(|| RecoveredLaterRule::Legacy {
            without_claims: refunded_to_the_maker(&swap),
        }),
    };
    let role = match swap {
        SavedSwap::Maker(_) => SwapRole::Maker,
        SavedSwap::Taker(_) => SwapRole::Taker,
    };
    // R116: without `include_recovery_preview` no coin is reached.
    let recovery_preview = match include_recovery_preview {
        true => Some(super::swap_rpc::recovery_preview(&ctx, uuid).await.map_err(internal)?),
        false => None,
    };
    let mut answer = status(&ctx, uuid, role, SwapRecordVersion::Legacy, facts).await?;
    answer.recovery_preview = recovery_preview;
    Ok(answer)
}

/// The legacy `my_swap_recovery_status`: the uuid is `params.uuid`, as for `recover_funds_of_swap`, and the answer is
/// `{"result": <status>}`.
pub async fn swap_recovery_status(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let uuid: Uuid = try_s!(serde_json::from_value(req["params"]["uuid"].clone()));
    let options: SwapRecoveryStatusOptions = try_s!(serde_json::from_value(req["params"].clone()));
    crate::mm2::rpc::legacy_adapter::legacy_result(
        swap_recovery_status_core(ctx, SwapRecoveryStatusRequest { uuid, options }).await,
    )
}

/// What the saved swap says.
struct StatusFacts {
    finished: bool,
    recoverable: bool,
    refund_not_before: Option<u64>,
    recorded_by_swap: Vec<RecordedTransaction>,
    failed_sends: Vec<FailedSend>,
    claim_retry: Option<ClaimRetry>,
    /// For a swap that is finished and failed: the rule of its member `recovered_later`. `None` gives no member.
    recovered_later: Option<RecoveredLaterRule>,
}

/// The rule of the member `recovered_later` of a finished swap that failed.
enum RecoveredLaterRule {
    /// A legacy swap: whether the claims are left out (a taker whose maker refunded its payment).
    Legacy { without_claims: bool },
    /// A swap of version two of this swap type ([`recovered_later_of_v2`]).
    V2 { swap_type: u8 },
}

async fn status(
    ctx: &MmArc,
    uuid: Uuid,
    role: SwapRole,
    version: SwapRecordVersion,
    facts: StatusFacts,
) -> Result<SwapRecoveryStatus, MmError<SwapRecoveryStatusError>> {
    let attempts = load_attempts(ctx, &uuid).await.map_err(internal)?;
    let recovered_later = facts.recovered_later.and_then(|rule| match rule {
        RecoveredLaterRule::Legacy { without_claims } => recovered_later_of(&attempts, without_claims),
        RecoveredLaterRule::V2 { swap_type } => recovered_later_of_v2(&attempts, swap_type),
    });
    Ok(SwapRecoveryStatus {
        uuid,
        role,
        version,
        finished: facts.finished,
        recoverable: facts.recoverable,
        refund_not_before: facts.refund_not_before,
        recorded_by_swap: facts.recorded_by_swap,
        recovery_running: RecoveryInFlight::is_running(&uuid),
        attempts,
        failed_sends: facts.failed_sends,
        claim_retry: facts.claim_retry,
        recovered_later,
        recovery_preview: None,
    })
}

/// The lock time of the node's own payment plus 3700, read from the `Started` event; `None` without that event.
fn legacy_refund_not_before(swap: &SavedSwap) -> Option<u64> {
    let lock = match swap {
        SavedSwap::Maker(saved) => saved.events.first().and_then(|e| match &e.event {
            LegacyMakerEvent::Started(data) => Some(data.maker_payment_lock),
            _ => None,
        }),
        SavedSwap::Taker(saved) => saved.events.first().and_then(|e| match &e.event {
            LegacyTakerEvent::Started(data) => Some(data.taker_payment_lock),
            _ => None,
        }),
    };
    lock.map(|lock| lock + LEGACY_REFUND_DELAY_SECS)
}

fn legacy_tx(
    action: RecoveredSwapAction,
    coin: &str,
    id: &TransactionIdentifier,
    source: RecordedSource,
) -> RecordedTransaction {
    RecordedTransaction {
        action,
        coin: coin.to_owned(),
        tx_hash: Some(id.tx_hash.clone()),
        tx_hex: id.tx_hex.clone(),
        source,
    }
}

/// The claims and refunds of a legacy swap's events, in the order of the events. A refund event with a null payload
/// (CRD ch.51 §51.10A item 3.1) is listed as one with the empty identifier of R14.
fn legacy_recorded(swap: &SavedSwap, maker_coin: &str, taker_coin: &str) -> Vec<RecordedTransaction> {
    use RecordedSource::{Swap, Watcher};
    use RecoveredSwapAction::{RefundedMyPayment, SpentOtherPayment};
    let refund = |coin: &str, id: &Option<TransactionIdentifier>| match id {
        Some(id) => legacy_tx(RefundedMyPayment, coin, id, Swap),
        None => legacy_tx(RefundedMyPayment, coin, &TransactionIdentifier::empty(), Swap),
    };
    match swap {
        SavedSwap::Maker(saved) => saved
            .events
            .iter()
            .filter_map(|e| match &e.event {
                LegacyMakerEvent::TakerPaymentSpent(id) => Some(legacy_tx(SpentOtherPayment, taker_coin, id, Swap)),
                LegacyMakerEvent::MakerPaymentRefunded(id) => Some(refund(maker_coin, id)),
                _ => None,
            })
            .collect(),
        SavedSwap::Taker(saved) => saved
            .events
            .iter()
            .filter_map(|e| match &e.event {
                LegacyTakerEvent::MakerPaymentSpent(id) => Some(legacy_tx(SpentOtherPayment, maker_coin, id, Swap)),
                LegacyTakerEvent::MakerPaymentSpentByWatcher(id) => {
                    Some(legacy_tx(SpentOtherPayment, maker_coin, id, Watcher))
                },
                LegacyTakerEvent::TakerPaymentRefunded(id) => Some(refund(taker_coin, id)),
                LegacyTakerEvent::TakerPaymentRefundedByWatcher(id) => {
                    Some(legacy_tx(RefundedMyPayment, taker_coin, id, Watcher))
                },
                _ => None,
            })
            .collect(),
    }
}

/// The item of a send-failure event whose error holds the member `failed_tx`; `None` without the member. With
/// `with_bytes` the item has the bytes of the saved record, without it `tx_hex` is empty.
fn failed_send(event: &str, coin: &str, error: &SwapError, with_bytes: bool) -> Option<FailedSend> {
    let tx = error.failed_tx.as_ref()?;
    Some(FailedSend {
        event: event.to_owned(),
        coin: coin.to_owned(),
        tx_hash: tx.tx_hash.clone(),
        tx_hex: match with_bytes {
            true => tx.tx_hex.clone(),
            false => hidden_bytes(),
        },
    })
}

/// The transactions of the failed sends that the events of a legacy swap hold, in the order of the events (CRD ch.51,
/// status note of 2026-12-14 after R105, item 9). A payment and a refund are of the node's own coin, a claim is of
/// the other side's coin. The saved record is read, which holds the bytes.
///
/// The bytes of a claim are answered on request (CRD ch.51, status note of 2026-12-14 after R105, item 10): the item
/// of a claim (`TakerPaymentSpendFailed` of a maker, `MakerPaymentSpendFailed` of a taker) has its id and an empty
/// `tx_hex` unless `include_claim_bytes` is set. The item of a payment or of a refund has the bytes in every case.
fn legacy_failed_sends(
    swap: &SavedSwap,
    maker_coin: &str,
    taker_coin: &str,
    include_claim_bytes: bool,
) -> Vec<FailedSend> {
    match swap {
        SavedSwap::Maker(saved) => saved
            .events
            .iter()
            .filter_map(|e| match &e.event {
                LegacyMakerEvent::MakerPaymentTransactionFailed(error) => {
                    failed_send("MakerPaymentTransactionFailed", maker_coin, error, true)
                },
                LegacyMakerEvent::TakerPaymentSpendFailed(error) => {
                    failed_send("TakerPaymentSpendFailed", taker_coin, error, include_claim_bytes)
                },
                LegacyMakerEvent::MakerPaymentRefundFailed(error) => {
                    failed_send("MakerPaymentRefundFailed", maker_coin, error, true)
                },
                _ => None,
            })
            .collect(),
        SavedSwap::Taker(saved) => saved
            .events
            .iter()
            .filter_map(|e| match &e.event {
                LegacyTakerEvent::TakerPaymentTransactionFailed(error) => {
                    failed_send("TakerPaymentTransactionFailed", taker_coin, error, true)
                },
                LegacyTakerEvent::MakerPaymentSpendFailed(error) => {
                    failed_send("MakerPaymentSpendFailed", maker_coin, error, include_claim_bytes)
                },
                LegacyTakerEvent::TakerPaymentRefundFailed(error) => {
                    failed_send("TakerPaymentRefundFailed", taker_coin, error, true)
                },
                _ => None,
            })
            .collect(),
    }
}

/// A transaction of a version-two event as this answer records it: its bytes only, as before the stored form carried
/// the identifier too (CRD ch.52 §52.10A item 4), so that this answer does not change.
fn v2_tx(action: RecoveredSwapAction, coin: &str, tx: &super::swap_v2_record::StoredTx) -> RecordedTransaction {
    RecordedTransaction {
        action,
        coin: coin.to_owned(),
        tx_hash: None,
        tx_hex: tx.tx_hex.clone(),
        source: RecordedSource::Swap,
    }
}

/// The claim and the refund of a maker swap of version two: the claim of the taker payment, the refund of the maker
/// payment.
fn maker_v2_recorded(events: &[MakerV2Event], maker_coin: &str, taker_coin: &str) -> Vec<RecordedTransaction> {
    events
        .iter()
        .filter_map(|event| match event {
            MakerV2Event::TakerPaymentSpent {
                taker_payment_spend, ..
            } => Some(v2_tx(
                RecoveredSwapAction::SpentOtherPayment,
                taker_coin,
                taker_payment_spend,
            )),
            MakerV2Event::MakerPaymentRefunded {
                maker_payment_refund, ..
            } => Some(v2_tx(
                RecoveredSwapAction::RefundedMyPayment,
                maker_coin,
                maker_payment_refund,
            )),
            _ => None,
        })
        .collect()
}

/// The claim and the refunds of a taker swap of version two: the claim of the maker payment, the refund of the
/// funding and the refund of the taker payment.
fn taker_v2_recorded(events: &[TakerV2Event], maker_coin: &str, taker_coin: &str) -> Vec<RecordedTransaction> {
    events
        .iter()
        .filter_map(|event| match event {
            TakerV2Event::MakerPaymentSpent {
                maker_payment_spend, ..
            } => Some(v2_tx(
                RecoveredSwapAction::SpentOtherPayment,
                maker_coin,
                maker_payment_spend,
            )),
            TakerV2Event::TakerFundingRefunded { funding_tx_refund, .. } => Some(v2_tx(
                RecoveredSwapAction::RefundedMyPayment,
                taker_coin,
                funding_tx_refund,
            )),
            TakerV2Event::TakerPaymentRefunded {
                taker_payment_refund, ..
            } => Some(v2_tx(
                RecoveredSwapAction::RefundedMyPayment,
                taker_coin,
                taker_payment_refund,
            )),
            _ => None,
        })
        .collect()
}
