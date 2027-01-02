use super::check_balance::{check_my_coin_balance_for_swap, CheckBalanceError, CheckBalanceResult,
                           TakerFeeAdditionalInfo};
use super::claim_request::ClaimRequests;
use super::claim_retry::{still_claiming_text, ClaimRetry};
use super::display_amounts::DisplayDecimals;
use super::evidence_wait::{chain_refund_overdue_text, claimed_secret_unread_text, clock_secs, doubling_pause_secs,
                           non_final_retry_text, refund_by_text, refund_cap_text, refund_gate_cap_text,
                           refund_in_text, retry_while_undetermined, secret_unread_maker_refunded_text, spend_in_text,
                           undetermined_refund_deadline, with_fix_hint, Read, WaitLog};
use super::kept_send_follow::{followed_send, kept_refund_is_held, tx_of_the_failure_event, wait_if_followed,
                              with_wait_end, FollowedStep, KeptSendEnd, KeptSendPacing, KEPT_SEND_PACING};
use super::legacy_claim_wait::{broadcast_recorded_claim, classify_claim_look, identifier, own_payment_allows_claim,
                               recheck_confirmed_claim, secret_of_claim_again, send_legacy_claim, ClaimLook,
                               ClaimRecheck, OwnClaim, RecheckTexts, RecordedClaimSent, CLAIM_WAIT_PACING};
use super::lock_choice::{lock_choice_name, maker_payment_block_lock_to_validate, taker_payment_block_lock,
                         MAKER_PAYMENT_LOCKTIME_MULTIPLIER};
use super::maker_swap::OWN_REFUND_READ_SECS;
use super::one_host_followup::{one_host_refund_text, OneHostTry};
use super::payment_retry::{without_signed_bytes, CopyBeforeBroadcast, PaymentRole, SavedPayment,
                           WATCHER_COPY_BOUND_SECS};
use super::pubkey_banning::ban_pubkey_on_failed_swap;
use super::recovery_record::{record_run_refund_failure, record_run_refund_on_one_host, record_taker_claim_failure};
use super::resumed_payment::{ask_after_failed_send, ask_already_sent_resumed, failed_send_undetermined_at_cap_text,
                             not_sent_after_bound_text, undetermined_at_cap_text, FailedSendStep, FailedSendWait,
                             PaymentQuestion, ResumedPaymentAnswer, ResumedPaymentPacing, RESUMED_PAYMENT_PACING};
use super::signature_refusal::{say_refused_signature, with_signature_phrase};
use super::stale_tip_watch::{sleep_observing_tip, StaleTipWatch};
use super::swap_lock::{hand_over_if_lost, run_while_lock_held, LockOutcome, SwapLock, SwapLockOps};
use super::swap_v2_start::new_order_swap_version;
use super::swap_versioning::TPU_SWAP_VERSION;
use super::swap_watcher::{use_watchers, SwapWatcherMsg, TakerSwapWatcherData, TAKER_WATCHER_REPEAT_SECS};
use super::trade_preimage::{TradePreimageRequest, TradePreimageRpcError, TradePreimageRpcResult};
use super::{already_sent_check_pubkey, check_held_htlc_key, derive_htlc_pubkeys, recover_within, recovery_key_pairs,
            resolve_recovery_htlc_key, restored_htlc_key_pair, start_htlc_key_pair, swap_node_key_pair,
            validate_wire_field_len, validate_wire_pubkey, HtlcDetectionParams, PaymentOwner, RecoveryHtlcKey,
            RecoveryKeyRequest, RecoveryStage, RecoveryStages, RECOVER_FUNDS_TOTAL_BOUND};
use super::{broadcast_my_swap_status, broadcast_swap_message_every, check_other_coin_balance_for_swap,
            compute_dex_fee_v2_from_coin, compute_dex_fee_with_taker_pubkey, dex_fee_amount_from_taker_coin,
            dex_fee_rate, dex_fee_threshold, get_locked_amount, payment_fee_as_reserved, recv_swap_msg, swap_topic,
            AbortOnDropHandle, AtomicSwap, LockedAmount, MySwapInfo, NegotiationDataMsg, NegotiationDataV2,
            NegotiationDataV3, RecoveredSwap, RecoveredSwapAction, SavedSwap, SavedSwapIo, SavedTradeFee,
            SwapConfirmationsSettings, SwapError, SwapMsg, SwapsContext, TransactionIdentifier,
            SWAP_WIRE_SECRET_HASH_MIN_LEN, WAIT_CONFIRM_INTERVAL};
use crate::mm2::lp_network::subscribe_to_topic;
use crate::mm2::lp_ordermatch::{check_pre_trade_spend_safety, order_claim_fee_limit, swap_key_mismatch,
                                untradable_coin_ticker, MatchBy, OrderConfirmationsSettings, TakerAction,
                                TakerOrderBuilder};
use crate::mm2::lp_swap::{broadcast_msg_signed_by, broadcast_msg_signed_by_every, broadcast_p2p_tx_msg,
                          retried_refund_rejection, tx_helper_topic, watcher_topic, NON_FINAL_REFUND_RETRY_SECS};
use crate::mm2::MM_VERSION;
use coins::one_host_refund::{within, OneHostScope};
use coins::request_fee_scope::with_request_fee_scope;
use coins::saved_payment::SwapPaymentArgs;
use coins::swap_evidence::is_undetermined;
use coins::{is_tron_ticker_without_swaps, lp_coinfind, CanRefundHtlc, ClaimGasStep, DexFee, FeeApproxStage,
            FoundSwapTxSpend, LegacyClaimant, MmCoinEnum, OwnPaymentLook, PaymentBlockLock, PaymentInstructions,
            ReadMode, TakerCoinSwapOpsV2, TradeFee, TradePreimageError, TradePreimageValue, TransactionFut,
            ValidatePaymentInput};
use common::custom_futures::FutureTimerExt;
use common::executor::Timer;
use common::log::log_crate::Level;
use common::log::{debug, error, id_for_log, info, warn};
use common::mm_number::{BigDecimal, MmNumber};
use common::request_caller::{with_caller, RequestCaller};
use common::{bits256, now_ms, HttpStatusCode};
use crypto::privkey::SerializableSecp256k1Keypair;
use derive_more::Display;
use futures::{compat::Future01CompatExt, select, FutureExt};
use http::{Response, StatusCode};
use keys::KeyPair;
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use mm2_net_config::{net_config_or_panic, NetConfig};
use parking_lot::Mutex as PaMutex;
use primitives::hash::H264;
use rpc::v1::types::{Bytes as BytesJson, H256 as H256Json, H264 as H264Json};
use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer};
use serde_json::{self as json, Value as Json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use uuid::Uuid;

#[cfg(test)] use mocktopus::macros::*;

/// The waits of the taker's refund chain (CRD ch.39 R39.5.13, ch.51 R31a); tests shorten them.
#[derive(Clone, Copy, Debug)]
struct RefundPacing {
    /// Wait after a refund rejected as non-final, before the next attempt (R39.5.13).
    non_final_retry_secs: f64,
    /// Longest step of the wait for the taker payment to become refundable (R31a item 2).
    max_wait_step_secs: f64,
    /// Shortest step, so a refund gate that answers "wait 0 s" again and again does not spin.
    min_wait_step_secs: f64,
    /// Least time between two looks at the chain during the wait (R31a item 2).
    chain_look_interval_secs: f64,
    /// Longest one look at the chain may take; a look that takes longer counts as failed.
    chain_look_timeout_secs: f64,
    /// The clock the cap of an undetermined look or gate is counted on, in seconds since the epoch.
    now_secs: fn() -> u64,
}

/// What the look at the chain found while the taker is in its refund chain (CRD ch.51 R31a, §51.6G R100).
enum RefundChainLook {
    /// A determined answer: nothing spent, nothing refunded.
    NotSpent,
    /// A spend or a refund was found; the swap goes on as the events say.
    Outcome(Option<TakerSwapCommand>, Vec<TakerSwapEvent>),
    /// The look could not be determined (the reason is the error of the read).
    Undetermined(String),
}

/// The longest pause between two reads of the secret of the maker's spend of the taker payment while the read stays
/// undetermined (CRD ch.51 §51.6G R100 items 3 and 9), in seconds.
const TAKER_SECRET_REREAD_CAP_SECS: f64 = 600.;

/// The pause before the search for the maker's spend of the taker payment starts again, when it ended with an error
/// before the taker payment locktime while the wait for the payment's own confirmations still runs (CRD ch.51 R30's
/// poll interval).
const SPEND_SEARCH_RESTART_SECS: f64 = 10.;

/// The level of the line that says the search for the spend of the taker payment starts again: `info` the first
/// time in a run of the stage, `debug` at every later restart of the same run. `restarted` is the run's own flag.
fn spend_search_restart_log_level(restarted: &mut bool) -> Level {
    if std::mem::replace(restarted, true) {
        Level::Debug
    } else {
        Level::Info
    }
}

const REFUND_PACING: RefundPacing = RefundPacing {
    non_final_retry_secs: NON_FINAL_REFUND_RETRY_SECS,
    max_wait_step_secs: 300.,
    min_wait_step_secs: 5.,
    chain_look_interval_secs: 60.,
    chain_look_timeout_secs: 120.,
    now_secs: clock_secs,
};

construct_detailed!(DetailedAmount, amount);

pub const TAKER_SUCCESS_EVENTS: [&str; 17] = [
    "Started",
    "Negotiated",
    "TakerFeeSent",
    "TakerPaymentInstructionsReceived",
    "MakerPaymentReceived",
    "MakerPaymentWaitConfirmStarted",
    "MakerPaymentValidatedAndConfirmed",
    "TakerPaymentSent",
    "WatcherMessageSent",
    "TakerPaymentSpent",
    "MakerPaymentSpent",
    "MakerPaymentSpendConfirmed",
    "MakerPaymentSpentByWatcher",
    "TakerPaymentRefundStarted",
    "TakerPaymentRefundFinished",
    "TakerPaymentRefundedByWatcher",
    "Finished",
];

pub const TAKER_ERROR_EVENTS: [&str; 14] = [
    "StartFailed",
    "NegotiateFailed",
    "TakerFeeSendFailed",
    "MakerPaymentValidateFailed",
    "MakerPaymentWaitConfirmFailed",
    "TakerPaymentTransactionFailed",
    "TakerPaymentWaitConfirmFailed",
    "TakerPaymentDataSendFailed",
    "TakerPaymentWaitForSpendFailed",
    "MakerPaymentSpendFailed",
    "MakerPaymentSpendConfirmFailed",
    "TakerPaymentWaitRefundStarted",
    "TakerPaymentRefunded",
    "TakerPaymentRefundFailed",
];

#[path = "reopen_finished.rs"] mod reopen_finished;
#[path = "taker_claim.rs"] mod taker_claim;
pub(crate) use reopen_finished::{reopen_candidate, spawn_reopen_checks, ReopenCandidate, REOPEN_LOOKBACK_SECS};
pub use reopen_finished::{MakerPaymentSettled, MakerPaymentSettlement};
pub(crate) use taker_claim::{refund_is_final, spend_is_final};

pub fn stats_taker_swap_dir(ctx: &MmArc) -> PathBuf { ctx.dbdir().join("SWAPS").join("STATS").join("TAKER") }

pub fn stats_taker_swap_file_path(ctx: &MmArc, uuid: &Uuid) -> PathBuf {
    stats_taker_swap_dir(ctx).join(format!("{}.json", uuid))
}

async fn save_my_taker_swap_event(ctx: &MmArc, swap: &TakerSwap, event: TakerSavedEvent) -> Result<(), String> {
    let swap = match SavedSwap::load_my_swap_from_db(ctx, swap.uuid).await {
        Ok(Some(swap)) => swap,
        Ok(None) => SavedSwap::Taker(TakerSavedSwap {
            uuid: swap.uuid,
            my_order_uuid: swap.my_order_uuid,
            maker_amount: Some(swap.maker_amount.to_decimal()),
            maker_coin: Some(swap.maker_coin.ticker().to_owned()),
            taker_amount: Some(swap.taker_amount.to_decimal()),
            taker_coin: Some(swap.taker_coin.ticker().to_owned()),
            gui: ctx.gui().map(|g| g.to_owned()),
            mm_version: Some(MM_VERSION.to_owned()),
            events: vec![],
            success_events: TAKER_SUCCESS_EVENTS.iter().map(|event| event.to_string()).collect(),
            error_events: TAKER_ERROR_EVENTS.iter().map(|event| event.to_string()).collect(),
            signed_taker_fee: None,
            claim_retry: None,
            signed_payment: None,
            maker_payment_settled: None,
            maker_coin_usd_price: None,
            taker_coin_usd_price: None,
        }),
        Err(e) => return ERR!("{}", e),
    };

    if let SavedSwap::Taker(mut taker_swap) = swap {
        // A recorded claim and a failed claim stage end the tries to send it; every other event keeps their state.
        if matches!(
            event.event,
            TakerSwapEvent::MakerPaymentSpent(_)
                | TakerSwapEvent::MakerPaymentSpentByWatcher(_)
                | TakerSwapEvent::MakerPaymentSpendFailed(_)
        ) {
            taker_swap.claim_retry = None;
        }
        // The run writes the two failure events of its claim stages only after the maker's refund is confirmed, so
        // they say in the same write that the maker payment is settled; the next start then does not look at the swap
        // again. A claim, or a confirmed one, says that it is not: a run that resumes after the failure event and
        // claims after all removes the member.
        match event.event {
            TakerSwapEvent::MakerPaymentSpendFailed(_) | TakerSwapEvent::MakerPaymentSpendConfirmFailed(_) => {
                taker_swap.maker_payment_settled = Some(MakerPaymentSettled {
                    result: MakerPaymentSettlement::Refunded,
                    at: event.timestamp,
                });
            },
            TakerSwapEvent::MakerPaymentSpent(_)
            | TakerSwapEvent::MakerPaymentSpentByWatcher(_)
            | TakerSwapEvent::MakerPaymentSpendConfirmed => taker_swap.maker_payment_settled = None,
            _ => (),
        }
        taker_swap.events.push(event);
        let new_swap = SavedSwap::Taker(taker_swap);
        try_s!(new_swap.save_to_db(ctx).await);
        Ok(())
    } else {
        // The text names the swap and the two roles only, never the content of the record.
        ERR!(
            "Expected SavedSwap::Taker, got SavedSwap::Maker for the swap {}",
            swap.uuid()
        )
    }
}

/// Saves `bytes`, the signed taker fee of the swap `uuid`, in the swap's own record before they are broadcast
/// (CRD ch.51 R27): the record is read and written back whole, with the durable replace of an event (the table write
/// in the browser build). The swap must have a taker record. The error text never carries the bytes.
///
/// The save refuses when the record already holds a different signed fee, unless that fee is one of
/// `saved_by_this_step`, the bytes the same fee step handed to its save before (every repeat at a raised fee rate may
/// replace the versions this step saved before it): within one swap a fee that another step saved is never replaced.
/// The same bytes saved again are a success with nothing written. A refusal leaves the record as it was.
async fn save_signed_taker_fee(
    ctx: &MmArc,
    uuid: Uuid,
    bytes: Vec<u8>,
    saved_by_this_step: &[Vec<u8>],
) -> Result<(), String> {
    let mut saved = match SavedSwap::load_my_swap_from_db(ctx, uuid).await {
        Ok(Some(SavedSwap::Taker(saved))) => saved,
        Ok(Some(SavedSwap::Maker(_))) => return ERR!("the saved record of the swap {} is a maker record", uuid),
        Ok(None) => return ERR!("the swap {} has no saved record", uuid),
        Err(e) => return ERR!("{}", e),
    };
    match saved.signed_taker_fee.as_ref().map(|held| held.0.as_slice()) {
        None => {},
        Some(held) if held == bytes.as_slice() => return Ok(()),
        Some(held) if saved_by_this_step.iter().any(|mine| mine.as_slice() == held) => {},
        Some(_) => {
            return ERR!(
                "the record of the swap {} already holds a signed fee that this fee step did not save; no other fee \
                 is saved",
                uuid
            )
        },
    }
    saved.signed_taker_fee = Some(bytes.into());
    try_s!(SavedSwap::Taker(saved).save_to_db(ctx).await);
    Ok(())
}

/// The signed taker fee that the record of the swap `uuid` holds (CRD ch.51 R27): `None` when the record holds none
/// or the swap has no record.
async fn load_signed_taker_fee(ctx: &MmArc, uuid: Uuid) -> Result<Option<Vec<u8>>, String> {
    match SavedSwap::load_my_swap_from_db(ctx, uuid).await {
        Ok(Some(SavedSwap::Taker(saved))) => Ok(saved.signed_taker_fee.map(|bytes| bytes.0)),
        Ok(Some(SavedSwap::Maker(_))) => ERR!("the saved record of the swap {} is a maker record", uuid),
        Ok(None) => Ok(None),
        Err(e) => ERR!("{}", e),
    }
}

/// `text` with every occurrence of `bytes`, a signed fee transaction, replaced by a placeholder, in their hex form and,
/// when they are text themselves (a Sia transaction is JSON), as that text: the error text of a fee step is kept in the
/// record and shown in RPC answers, and a node's error answer may quote the transaction it was sent (CRD ch.51 R27).
fn without_signed_fee(text: String, bytes: &[u8]) -> String {
    without_signed_bytes(text, bytes, "<signed fee transaction>")
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub struct TakerSavedEvent {
    pub timestamp: u64,
    pub event: TakerSwapEvent,
}

impl TakerSavedEvent {
    /// get the next swap command that must be executed after swap restore
    fn get_command(&self) -> Option<TakerSwapCommand> {
        match self.event {
            TakerSwapEvent::Started(_) => Some(TakerSwapCommand::Negotiate),
            TakerSwapEvent::StartFailed(_) => Some(TakerSwapCommand::Finish),
            TakerSwapEvent::Negotiated(_) => Some(TakerSwapCommand::SendTakerFee),
            TakerSwapEvent::NegotiateFailed(_) => Some(TakerSwapCommand::Finish),
            TakerSwapEvent::TakerFeeSent(_) => Some(TakerSwapCommand::WaitForMakerPayment),
            TakerSwapEvent::TakerFeeSendFailed(_) => Some(TakerSwapCommand::Finish),
            TakerSwapEvent::TakerPaymentInstructionsReceived(_) => Some(TakerSwapCommand::ValidateMakerPayment),
            TakerSwapEvent::MakerPaymentReceived(_) => Some(TakerSwapCommand::ValidateMakerPayment),
            TakerSwapEvent::MakerPaymentWaitConfirmStarted => Some(TakerSwapCommand::ValidateMakerPayment),
            TakerSwapEvent::MakerPaymentValidatedAndConfirmed => Some(TakerSwapCommand::SendTakerPayment),
            TakerSwapEvent::MakerPaymentValidateFailed(_) => Some(TakerSwapCommand::Finish),
            TakerSwapEvent::MakerPaymentWaitConfirmFailed(_) => Some(TakerSwapCommand::Finish),
            TakerSwapEvent::TakerPaymentSent(_) => Some(TakerSwapCommand::WaitForTakerPaymentSpend),
            TakerSwapEvent::WatcherMessageSent(_) => Some(TakerSwapCommand::WaitForTakerPaymentSpend),
            TakerSwapEvent::TakerPaymentTransactionFailed(_) => Some(TakerSwapCommand::Finish),
            TakerSwapEvent::TakerPaymentDataSendFailed(_) => Some(TakerSwapCommand::RefundTakerPayment),
            TakerSwapEvent::TakerPaymentSpent(_) => Some(TakerSwapCommand::SpendMakerPayment),
            TakerSwapEvent::TakerPaymentWaitForSpendFailed(_) => Some(TakerSwapCommand::RefundTakerPayment),
            TakerSwapEvent::TakerPaymentWaitConfirmFailed(_) => Some(TakerSwapCommand::RefundTakerPayment),
            // CRD ch.51 R32, §51.6L R128: a recorded claim resumes at its confirm stage; a failed confirmation
            // resumes at the refund stage, which hands it over (R132).
            TakerSwapEvent::MakerPaymentSpent(_) => Some(TakerSwapCommand::ConfirmMakerPaymentSpend),
            TakerSwapEvent::MakerPaymentSpendConfirmed => Some(TakerSwapCommand::Finish),
            TakerSwapEvent::MakerPaymentSpendConfirmFailed(_) => Some(TakerSwapCommand::RefundTakerPayment),
            TakerSwapEvent::MakerPaymentSpentByWatcher(_) => Some(TakerSwapCommand::ConfirmMakerPaymentSpend),
            TakerSwapEvent::MakerPaymentSpendFailed(_) => Some(TakerSwapCommand::RefundTakerPayment),
            TakerSwapEvent::TakerPaymentWaitRefundStarted { .. } => Some(TakerSwapCommand::RefundTakerPayment),
            TakerSwapEvent::TakerPaymentRefundStarted => Some(TakerSwapCommand::RefundTakerPayment),
            TakerSwapEvent::TakerPaymentRefunded(_) => Some(TakerSwapCommand::Finish),
            TakerSwapEvent::TakerPaymentRefundFinished => Some(TakerSwapCommand::Finish),
            TakerSwapEvent::TakerPaymentRefundedByWatcher(_) => Some(TakerSwapCommand::Finish),
            TakerSwapEvent::TakerPaymentRefundFailed(_) => Some(TakerSwapCommand::Finish),
            TakerSwapEvent::Finished => None,
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub struct TakerSavedSwap {
    pub uuid: Uuid,
    pub my_order_uuid: Option<Uuid>,
    pub events: Vec<TakerSavedEvent>,
    pub maker_amount: Option<BigDecimal>,
    pub maker_coin: Option<String>,
    pub taker_amount: Option<BigDecimal>,
    pub taker_coin: Option<String>,
    pub gui: Option<String>,
    pub mm_version: Option<String>,
    pub success_events: Vec<String>,
    pub error_events: Vec<String>,
    /// The signed taker fee transaction, saved by the fee step before it is broadcast (CRD ch.51 R27). A fee step
    /// that runs again broadcasts these bytes and signs nothing. Absent in a record whose fee step has not signed
    /// a fee, in a record written by an older build, and in every copy that an RPC answer or the swap-status report
    /// carries ([`SavedSwap::hide_secrets`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_taker_fee: Option<BytesJson>,
    /// The state of the tries to send the claim of the maker payment, from the third failed one until the claim is
    /// recorded or the maker's refund ends the stage ([`ClaimRetry`]). Absent in every other record
    /// and in the swap-status report to the network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_retry: Option<ClaimRetry>,
    /// The signed transaction of the taker payment, saved before it is broadcast, for the coins that save their payment
    /// first (`payment_retry.rs`). It is the last signed version; a payment step that runs again sends these bytes
    /// again before it signs anything. Absent in a record whose payment step has not signed a payment, in a record
    /// written by an older build, and in every copy that an RPC answer or the swap-status report carries
    /// ([`SavedSwap::hide_secrets`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_payment: Option<BytesJson>,
    /// How the maker payment of a finished swap whose claim failed was settled after all, when the node knows it
    /// ([`MakerPaymentSettled`]): the start of the node then does not look at the swap again. Absent in every other
    /// record, in a record written by an older build, and in the swap-status report to the network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maker_payment_settled: Option<MakerPaymentSettled>,
    /// The fiat price members (CRD ch.51 §51.10A item 3.3): absent, `null` or a decimal text, kept exactly as read.
    /// A swap that finishes with success sets both from the completion prices, the decimal strings or `null` each
    /// (CRD ch.51 R50C item 1.1). The swap-status report to the network carries both, with `null` for an absent
    /// member (R50A item 2, R50C item 1.1); the stored record keeps an absent member absent.
    #[serde(
        default,
        deserialize_with = "super::saved_swap::kept_as_read",
        skip_serializing_if = "Option::is_none"
    )]
    pub maker_coin_usd_price: Option<Json>,
    #[serde(
        default,
        deserialize_with = "super::saved_swap::kept_as_read",
        skip_serializing_if = "Option::is_none"
    )]
    pub taker_coin_usd_price: Option<Json>,
}

impl TakerSavedSwap {
    pub fn maker_coin(&self) -> Result<String, String> {
        match self.events.first() {
            Some(event) => match &event.event {
                TakerSwapEvent::Started(data) => Ok(data.maker_coin.clone()),
                _ => ERR!("First swap event must be Started"),
            },
            None => ERR!("Can't get maker coin, events are empty"),
        }
    }

    pub fn taker_coin(&self) -> Result<String, String> {
        match self.events.first() {
            Some(event) => match &event.event {
                TakerSwapEvent::Started(data) => Ok(data.taker_coin.clone()),
                _ => ERR!("First swap event must be Started"),
            },
            None => ERR!("Can't get maker coin, events are empty"),
        }
    }

    pub fn is_finished(&self) -> bool {
        match self.events.last() {
            Some(event) => event.event == TakerSwapEvent::Finished,
            None => false,
        }
    }

    pub fn get_my_info(&self) -> Option<MySwapInfo> {
        match self.events.first() {
            Some(event) => match &event.event {
                TakerSwapEvent::Started(data) => Some(MySwapInfo {
                    my_coin: data.taker_coin.clone(),
                    other_coin: data.maker_coin.clone(),
                    my_amount: data.taker_amount.clone(),
                    other_amount: data.maker_amount.clone(),
                    started_at: data.started_at,
                }),
                _ => None,
            },
            None => None,
        }
    }

    /// CRD ch.51 §51.6L R135 item 1: false for a record with a failure before the taker payment, a refund of the
    /// taker payment, or a confirmed claim, and for a record that holds a claim without
    /// `MakerPaymentSpendConfirmFailed`.
    ///
    /// Of the records that are not finished, it is true for one that holds `claim_retry` and no claim: the node still
    /// tries to send the claim, and `recover_funds_of_swap` makes it try at once.
    ///
    /// A record that holds `maker_payment_settled` with the result `claimed` is not recoverable: the maker payment is
    /// claimed. With the result `refunded` the maker payment cannot be claimed any more, and the record is recoverable
    /// only when its refund stage failed: it holds `TakerPaymentRefundFailed` and no refund of the taker payment. The
    /// recovery then refunds the taker payment. A refund stage that ended on a spend of the taker payment wrote no
    /// failure, so such a record is not recoverable.
    pub fn is_recoverable(&self) -> bool {
        match self.maker_payment_settled.as_ref().map(|settled| settled.result) {
            Some(MakerPaymentSettlement::Claimed) => return false,
            Some(MakerPaymentSettlement::Refunded) => return self.taker_refund_failed_after_maker_refund(),
            None => (),
        }
        if !self.is_finished() {
            let holds_a_claim = self.events.iter().any(|saved| {
                matches!(
                    saved.event,
                    TakerSwapEvent::MakerPaymentSpent(_) | TakerSwapEvent::MakerPaymentSpentByWatcher(_)
                )
            });
            return self.claim_retry.is_some() && !holds_a_claim;
        };
        let mut claim_recorded = false;
        let mut claim_confirm_failed = false;
        for event in self.events.iter() {
            match event.event {
                TakerSwapEvent::StartFailed(_)
                | TakerSwapEvent::NegotiateFailed(_)
                | TakerSwapEvent::TakerFeeSendFailed(_)
                | TakerSwapEvent::MakerPaymentValidateFailed(_)
                | TakerSwapEvent::TakerPaymentRefunded(_)
                | TakerSwapEvent::MakerPaymentSpendConfirmed
                | TakerSwapEvent::TakerPaymentRefundedByWatcher(_)
                | TakerSwapEvent::MakerPaymentWaitConfirmFailed(_) => {
                    return false;
                },
                TakerSwapEvent::MakerPaymentSpent(_) | TakerSwapEvent::MakerPaymentSpentByWatcher(_) => {
                    claim_recorded = true
                },
                TakerSwapEvent::MakerPaymentSpendConfirmFailed(_) => claim_confirm_failed = true,
                _ => (),
            }
        }
        !claim_recorded || claim_confirm_failed
    }

    /// Whether the record holds `TakerPaymentRefundFailed` and no refund of the taker payment, by the node or by a
    /// watcher.
    fn taker_refund_failed_after_maker_refund(&self) -> bool {
        let mut refund_failed = false;
        for saved in self.events.iter() {
            match saved.event {
                TakerSwapEvent::TakerPaymentRefunded(_) | TakerSwapEvent::TakerPaymentRefundedByWatcher(_) => {
                    return false
                },
                TakerSwapEvent::TakerPaymentRefundFailed(_) => refund_failed = true,
                _ => (),
            }
        }
        refund_failed
    }

    pub fn swap_data(&self) -> Result<&TakerSwapData, String> {
        match self.events.first() {
            Some(event) => match &event.event {
                TakerSwapEvent::Started(data) => Ok(data),
                _ => ERR!("First swap event must be Started"),
            },
            None => ERR!("Can't get swap_data, events are empty"),
        }
    }

    pub fn finished_at(&self) -> Result<u64, String> {
        match self.events.last() {
            Some(event) => match &event.event {
                TakerSwapEvent::Finished => Ok(event.timestamp / 1000),
                _ => ERR!("Last swap event must be Finished"),
            },
            None => ERR!("Can't get finished_at, events are empty"),
        }
    }

    pub fn is_success(&self) -> Result<bool, String> {
        if !self.is_finished() {
            return ERR!("Can not determine is_success state for not finished swap");
        }

        for event in self.events.iter() {
            if event.event.is_error() {
                return Ok(false);
            }
        }

        Ok(true)
    }
}

#[allow(clippy::large_enum_variant)]
pub enum RunTakerSwapInput {
    StartNew(TakerSwap),
    KickStart {
        maker_coin: MmCoinEnum,
        taker_coin: MmCoinEnum,
        swap_uuid: Uuid,
    },
}

impl RunTakerSwapInput {
    fn uuid(&self) -> &Uuid {
        match self {
            RunTakerSwapInput::StartNew(swap) => &swap.uuid,
            RunTakerSwapInput::KickStart { swap_uuid, .. } => swap_uuid,
        }
    }

    /// The maker and the taker coin of a swap resumed from its record, `None` for a new swap.
    fn resumed_coins(&self) -> Option<(MmCoinEnum, MmCoinEnum)> {
        match self {
            RunTakerSwapInput::StartNew(_) => None,
            RunTakerSwapInput::KickStart {
                maker_coin, taker_coin, ..
            } => Some((maker_coin.clone(), taker_coin.clone())),
        }
    }
}

/// Penalises `maker` when `event` is one of the outcomes of CRD ch.59 R59.5.2, naming the swap and the
/// event in the record.
pub(crate) fn penalise_maker_if_due(ctx: &MmArc, maker: chain::hash::H256, uuid: &Uuid, event: &TakerSwapEvent) {
    if event.should_ban_maker() {
        ban_pubkey_on_failed_swap(ctx, maker, uuid, event.clone().into());
    }
}

/// Starts the taker swap and drives it to completion (until None next command received).
/// Panics in case of command or event apply fails, not sure yet how to handle such situations
/// because it's usually means that swap is in invalid state which is possible only if there's developer error
/// Every produced event is saved to local DB. Swap status is broadcast to P2P network after completion.
pub async fn run_taker_swap(swap: RunTakerSwapInput, ctx: MmArc) {
    let uuid = swap.uuid().to_owned();
    let resumed_coins = swap.resumed_coins();
    let mut attempts = 0;
    let swap_lock = loop {
        match SwapLock::lock(&ctx, uuid, 40.).await {
            Ok(Some(l)) => break l,
            Ok(None) => {
                if attempts >= 1 {
                    warn!(
                        "Swap {} file lock is acquired by another process/thread, aborting",
                        uuid
                    );
                    super::chain_places::drop_places_of_unrun_swap(&ctx, &uuid, resumed_coins.as_ref());
                    return;
                } else {
                    attempts += 1;
                    Timer::sleep(40.).await;
                }
            },
            Err(e) => {
                error!("Swap {} file lock error: {}", uuid, e);
                super::chain_places::drop_places_of_unrun_swap(&ctx, &uuid, resumed_coins.as_ref());
                return;
            },
        }
    };
    // Every place the swap holds in the chains of unconfirmed transactions is released when this run ends, those that
    // a coin's check entered for a resumed swap included.
    let places_guard = super::chain_places::SwapPlacesGuard::new(&ctx, uuid);
    if let Some((maker_coin, taker_coin)) = &resumed_coins {
        super::chain_places::hold_places_of_resumed_swap(&ctx, uuid, maker_coin, taker_coin);
    }

    // CRD ch.09 §9.10A item 7.2, §9.10B B11: a kick-started swap looks for a watcher's action before it resumes.
    let mut look_for_watcher_action = false;
    let (swap, mut command) = match swap {
        RunTakerSwapInput::StartNew(swap) => {
            swap.started_in_this_process.store(true, Ordering::Relaxed);
            (swap, TakerSwapCommand::Start)
        },
        RunTakerSwapInput::KickStart {
            maker_coin,
            taker_coin,
            swap_uuid,
        } => match TakerSwap::load_from_db_by_uuid(ctx, maker_coin, taker_coin, &swap_uuid).await {
            Ok((swap, command)) => match command {
                Some(c) => {
                    // CRD ch.39 R39.5.11: the re-derived HTLC key must be the one the swap negotiated.
                    if let Err(e) = swap.check_rederived_htlc_keys() {
                        warn!(
                            "{} Hint: start the node with the wallet (seed and key policy) the swap was started \
                             with; the swap then resumes, and recover_funds_of_swap can recover it.",
                            e
                        );
                        return;
                    }
                    log!("Swap " (uuid) " kick started.");
                    swap.note_kick_start_command(&c);
                    swap.retake_chain_places(&c);
                    look_for_watcher_action = true;
                    (swap, c)
                },
                None => {
                    log!("Swap " (uuid) " has been finished already, aborting.");
                    return;
                },
            },
            Err(e) => {
                log!("Error " (e) " loading swap " (uuid));
                return;
            },
        },
    };

    let lock_uuid = uuid;

    let ctx = swap.ctx.clone();
    subscribe_to_topic(&ctx, swap_topic(&swap.uuid));
    let mut status = ctx.log.status_handle();
    let uuid = swap.uuid.to_string();
    let running_swap = Arc::new(swap);
    let swap_ctx = SwapsContext::from_ctx(&ctx).unwrap();
    swap_ctx.init_msg_store(running_swap.uuid, running_swap.maker);
    // Removes the registry entry and the message store on every exit of this function (R58A, R58B).
    let _registry_guard = swap_ctx.register_running_swap(running_swap.clone());
    let shutdown_rx = swap_ctx.shutdown_rx.clone();
    let swap_for_log = running_swap.clone();

    let swap_fut = Box::pin(
        async move {
            let mut events;
            loop {
                // The look's events go through the save below, together, before the resumed command runs.
                let res = if std::mem::take(&mut look_for_watcher_action) {
                    let (resumed, found) = running_swap
                        .look_for_watcher_action(command, WATCHER_START_LOOK_BOUND_SECS)
                        .await;
                    (Some(resumed), found)
                } else {
                    running_swap.handle_command(command).await.expect("!handle_command")
                };
                events = res.1;
                // Before any effect of an event: while the node is stopping a failure of the step is not saved, and
                // the run does not start its next step (the decision is free of I/O: `swap_step_stop`).
                let decision = running_swap.decide_batch(&events, res.0.is_some(), ctx.is_stopping());
                let unsaved_name = events
                    .get(decision.keep)
                    .and_then(TakerSwapEvent::failure)
                    .map(|(name, _)| name);
                for event in events.into_iter().take(decision.keep) {
                    let to_save = TakerSavedEvent {
                        timestamp: now_ms(),
                        event: event.clone(),
                    };

                    save_my_taker_swap_event(&ctx, &running_swap, to_save)
                        .await
                        .expect("!save_my_taker_swap_event");
                    penalise_maker_if_due(&ctx, running_swap.maker.bytes.into(), &running_swap.uuid, &event);
                    status.status(&[&"swap", &("uuid", uuid.as_str())], &event.status_str());
                    // Notify the swap-status streamer of the new V1 taker event
                    // (mirrors the V2 emission in taker_swap_v2.rs).
                    // The stream's own copy shows the amounts of the start event at the coins' decimals; the
                    // event that the swap saved above and applies below is not changed.
                    let stream_event = match event.display_tickers() {
                        tickers if tickers.is_empty() => event.clone(),
                        tickers => {
                            let mut shown = event.clone();
                            let decimals = DisplayDecimals::resolve(&ctx, tickers.iter().map(String::as_str)).await;
                            shown.round_for_display(&decimals);
                            shown
                        },
                    };
                    ctx.event_stream_manager
                        .send_fn(&mm2_event_stream::StreamerId::SwapStatus, || {
                            super::swap_events::SwapStatusEvent::TakerV1 {
                                uuid: running_swap.uuid,
                                event: stream_event.clone(),
                            }
                        })
                        .ok();
                    running_swap.release_chain_place_of(&event);
                    running_swap.apply_event(event);
                }
                match decision.end {
                    super::swap_step_stop::RunEnd::Continues => (),
                    super::swap_step_stop::RunEnd::UnsavedFailure => {
                        if let Some(name) = unsaved_name {
                            log!((super::swap_step_stop::unsaved_event_line(&running_swap.uuid, name)));
                        }
                        break;
                    },
                    super::swap_step_stop::RunEnd::BeforeNextStep => {
                        log!((super::swap_step_stop::stops_before_next_step_line(&running_swap.uuid)));
                        break;
                    },
                }
                match res.0 {
                    Some(c) => {
                        command = c;
                    },
                    None => {
                        // R50A item 1: the terminal report is made for every swap, privacy coins included.
                        if let Err(e) = broadcast_my_swap_status(&ctx, running_swap.uuid).await {
                            log!("!broadcast_my_swap_status(" (uuid) "): " (e));
                        }
                        break;
                    },
                }
            }
        }
        .fuse(),
    );
    let mut shutdown_fut = Box::pin(shutdown_rx.recv().fuse());
    // Ends when the swap finishes, or, if the swap lock is lost, the run is stopped where it stands and starts no
    // further step (ch.44 R44.9A.13).
    let mut held_swap_fut = Box::pin(run_while_lock_held(swap_fut, swap_lock, lock_uuid, 30.).fuse());
    let outcome = select! {
        outcome = held_swap_fut => outcome, // swap finished normally, or its lock was lost
        _shutdown = shutdown_fut => {
            log!("on_stop] swap " (swap_for_log.uuid) " stopped!");
            LockOutcome::Finished
        },
    };
    // The registry entry and message store are released first; nothing is held across the hand-over. After a lost
    // lock the swap goes to the ordinary kick-start, which takes the lock by ch.51 R5 and resumes it from its saved
    // record if the lock is free (R6, R7).
    drop(_registry_guard);
    drop(places_guard);
    let (maker_coin, taker_coin) = (swap_for_log.maker_coin.clone(), swap_for_log.taker_coin.clone());
    hand_over_if_lost(outcome, lock_uuid, |uuid| {
        super::swap_rpc::hand_over_taker_swap_to_kick_start(swap_for_log.ctx.clone(), uuid, maker_coin, taker_coin)
    });
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct TakerSwapData {
    pub taker_coin: String,
    pub maker_coin: String,
    pub maker: H256Json,
    pub my_persistent_pub: H264Json,
    pub lock_duration: u64,
    pub maker_amount: BigDecimal,
    pub taker_amount: BigDecimal,
    pub maker_payment_confirmations: u64,
    pub maker_payment_requires_nota: Option<bool>,
    pub taker_payment_confirmations: u64,
    pub taker_payment_requires_nota: Option<bool>,
    pub taker_payment_lock: u64,
    /// Allows to recognize one SWAP from the other in the logs. #274.
    pub uuid: Uuid,
    pub started_at: u64,
    pub maker_payment_wait: u64,
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    /// A transaction fee that should be paid to send a `TakerFee`.
    /// Note this value is used to calculate locked amount only.
    pub fee_to_send_taker_fee: Option<SavedTradeFee>,
    /// A `TakerPayment` transaction fee.
    /// Note this value is used to calculate locked amount only.
    pub taker_payment_trade_fee: Option<SavedTradeFee>,
    /// A transaction fee that should be paid to spend a `MakerPayment`.
    /// Note this value is used to calculate locked amount only.
    pub maker_payment_spend_trade_fee: Option<SavedTradeFee>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub maker_coin_swap_contract_address: Option<BytesJson>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub taker_coin_swap_contract_address: Option<BytesJson>,
    /// Temporary privkey used in HTLC redeem script when applicable for maker coin
    pub maker_coin_htlc_privkey: Option<SerializableSecp256k1Keypair>,
    /// Temporary pubkey used in HTLC redeem script when applicable for maker coin
    pub maker_coin_htlc_pubkey: Option<H264Json>,
    /// Temporary privkey used in HTLC redeem script when applicable for taker coin
    pub taker_coin_htlc_privkey: Option<SerializableSecp256k1Keypair>,
    /// Temporary pubkey used in HTLC redeem script when applicable for taker coin
    pub taker_coin_htlc_pubkey: Option<H264Json>,
    /// Temporary privkey used to sign P2P messages when applicable
    pub p2p_privkey: Option<SerializableSecp256k1Keypair>,
    /// Whether the block lock of the maker payment is the multiplied one (CRD ch.18 R18.11.82). Written as `true`
    /// when the swap's lock choice is multiplied and omitted otherwise; an absent member reads as the base choice,
    /// which also reads every record saved before it existed or by another node.
    #[serde(default, skip_serializing_if = "coins::swap_evidence::is_false")]
    pub maker_lock_multiplied: bool,
}

impl TakerSwapData {
    /// The tickers whose decimals [`TakerSwapData::round_for_display`] needs.
    pub(crate) fn display_tickers(&self) -> Vec<String> {
        let mut tickers = vec![self.maker_coin.clone(), self.taker_coin.clone()];
        for fee in [
            &self.fee_to_send_taker_fee,
            &self.taker_payment_trade_fee,
            &self.maker_payment_spend_trade_fee,
        ]
        .into_iter()
        .flatten()
        {
            tickers.push(fee.coin().to_owned());
        }
        tickers
    }

    /// The amounts and the fee descriptors at the decimals of their coins, for a shown copy only: the maker amount
    /// in the maker coin, the taker amount in the taker coin, each fee in its own coin. The copy that is saved,
    /// published to the peers or stored in the statistics is never passed here.
    pub(crate) fn round_for_display(&mut self, decimals: &DisplayDecimals) {
        self.maker_amount = decimals.truncated(&self.maker_coin, &self.maker_amount);
        self.taker_amount = decimals.truncated(&self.taker_coin, &self.taker_amount);
        for fee in [
            &mut self.fee_to_send_taker_fee,
            &mut self.taker_payment_trade_fee,
            &mut self.maker_payment_spend_trade_fee,
        ]
        .into_iter()
        .flatten()
        {
            fee.round_for_display(decimals);
        }
    }

    /// Blanks the redaction set of a taker's start event (CRD ch.51 R50A item 3): the maker's public key is zeroed;
    /// when the swap signed its peer-to-peer traffic with a per-swap key, the node's own persistent public key is
    /// zeroed; the per-swap peer-to-peer key and the two per-swap HTLC private keys are emptied. No other field is
    /// touched.
    ///
    /// This is the one place that names the set for the taker role: [`SavedSwap::hide_secrets`] applies it to the
    /// start event of a record, and the swap-status stream applies it to the copy of a start event that it sends
    /// (CRD ch.51 §51.6I (status note of 2026-12-07)). The data is modified in place: callers pass a copy, never
    /// the data that the swap holds or stores.
    pub(super) fn hide_secrets(&mut self) {
        self.maker = H256Json::default();
        if self.p2p_privkey.is_some() {
            self.my_persistent_pub = H264Json::default();
        }
        self.maker_coin_htlc_privkey = None;
        self.taker_coin_htlc_privkey = None;
        self.p2p_privkey = None;
    }

    /// Whether the data is that of a redacted copy: the maker's public key is the all-zero value that
    /// [`TakerSwapData::hide_secrets`] writes. The start event of a swap that this role ran holds there the key
    /// that signed the maker's reservation, which is never all-zero. See [`SavedSwap::is_redacted_copy`].
    pub(super) fn is_redacted(&self) -> bool { self.maker == H256Json::default() }
}

pub struct TakerSwapMut {
    data: TakerSwapData,
    other_maker_coin_htlc_pub: H264,
    other_taker_coin_htlc_pub: H264,
    taker_fee: Option<TransactionIdentifier>,
    maker_payment: Option<TransactionIdentifier>,
    taker_payment: Option<TransactionIdentifier>,
    maker_payment_spend: Option<TransactionIdentifier>,
    taker_payment_spend: Option<TransactionIdentifier>,
    taker_payment_refund: Option<TransactionIdentifier>,
    // Variable-length, not H160Json: CRD ch.51 R71/R72 selects a 32-byte
    // secret_hash algorithm whenever the maker or taker coin's own payment
    // construction commits to a native 32-byte hash (Sia, Lightning, a
    // Tendermint-family coin, TRX or TRC20) -- a fixed-20-byte field here
    // would silently truncate that value, corrupting the swap.
    secret_hash: BytesJson,
    secret: H256Json,
    my_maker_coin_htlc_keypair: KeyPair,
    my_taker_coin_htlc_keypair: KeyPair,
    /// The keys this node negotiates with, as each coin derives them
    /// (ch.51 R63). On a secp256k1 chain these are the public halves of the
    /// keypairs above; on a chain that signs with another curve they are not,
    /// which is why the wire and the HTLC arguments read these and not the
    /// keypairs.
    my_maker_coin_htlc_pub: H264,
    my_taker_coin_htlc_pub: H264,
    /// The recorded `WatcherMessageSent`: `None` without the event, `Some(None)` for the event without data (CRD ch.09
    /// §9.10B B11). The spend wait publishes from it, and the look at start-up reads its templates.
    watcher_message: Option<Option<WatcherMessageData>>,
}

pub struct TakerSwap {
    ctx: MmArc,
    maker_coin: MmCoinEnum,
    taker_coin: MmCoinEnum,
    maker_amount: MmNumber,
    taker_amount: MmNumber,
    my_persistent_pub: H264,
    /// The swap's own node key (CRD ch.05 R45, R47): the node key for a swap started by this build, or the
    /// legacy passphrase key for a restored swap that recorded it. The public key is `my_persistent_pub`.
    node_key_pair: KeyPair,
    maker: bits256,
    uuid: Uuid,
    my_order_uuid: Option<Uuid>,
    maker_payment_lock: AtomicU64,
    maker_payment_confirmed: AtomicBool,
    /// Whether the record holds `MakerPaymentSpendConfirmed` (CRD ch.51 §51.6L R132, R135 item 3).
    maker_payment_spend_confirmed: AtomicBool,
    /// Whether the maker's refund of the maker payment is confirmed: a claim stage of this run ended on it, or the saved
    /// swap holds `maker_payment_settled` with the result `refunded`. It is never derived from the failure events of
    /// the claim stages, which records of older builds hold after a failed send. A swap with it set refunds its taker
    /// payment in the refund stage instead of being handed back to the claim stages.
    maker_payment_refunded: AtomicBool,
    /// Whether the record holds `TakerPaymentRefundFailed`.
    taker_payment_refund_failed: AtomicBool,
    errors: PaMutex<Vec<SwapError>>,
    finished_at: AtomicU64,
    mutable: RwLock<TakerSwapMut>,
    conf_settings: SwapConfirmationsSettings,
    payment_locktime: u64,
    /// The lock choice a swap that starts now saves in its `Started` data (CRD ch.18 R18.11.81, R18.11.82). It is
    /// read at the start only; a swap that is restored reads the choice from its saved data and never derives it.
    lock_multiplied: bool,
    p2p_privkey: Option<KeyPair>,
    /// Whether this process started the swap (`RunTakerSwapInput::StartNew`) rather than restoring it from
    /// its saved log. Set only by `run_taker_swap`; a swap restored by any other path stays `false` and
    /// asks every question (CRD ch.39 R39.11.27).
    started_in_this_process: AtomicBool,
    /// Whether this run restored the swap from its saved log with the payment step as its next step. Set only
    /// by the kick-start in `run_taker_swap`; such a swap may have sent its payment before the stop (CRD ch.39
    /// §39.11.5A).
    resumed_at_payment_step: AtomicBool,
    /// Whether a `TakerFeeSendFailed` that the fee step just returned may stay unsaved while the node is stopping:
    /// the swap then resumes at the fee step from its record, and that run signs no second fee. Set by the fee step
    /// only (see `send_taker_fee_following`), read and cleared once by [`TakerSwap::decide_batch`] for the batch of
    /// that step, and never persisted. While it is `false` the event is saved.
    fee_step_resumes: AtomicBool,
    /// Whether this run restored the swap from its saved log with the claim of the maker payment as its next step. Set
    /// only by the kick-start in `run_taker_swap`; such a swap may have sent its claim before the stop.
    resumed_at_claim_step: AtomicBool,
    /// The state of the tries to send the claim as the record held it when the swap was restored from it.
    restored_claim_retry: Option<ClaimRetry>,
    /// Where this run is with its claim of the maker payment, and the callers that asked it for a try.
    claim_requests: ClaimRequests,
    /// Whether this run restored the swap from its saved log with the wait for the spend of the taker payment as its
    /// next step. Set only by the kick-start in `run_taker_swap`; the watcher payload is then published at once (CRD
    /// ch.09 §9.10B B10).
    resumed_at_spend_wait: AtomicBool,
    /// The watcher payloads this run built and the once-per-run log lines of their builds (CRD ch.09 §9.10B B2).
    watcher_runs: WatcherRunState,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TakerPaymentSpentData {
    pub transaction: TransactionIdentifier,
    pub secret: H256Json,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct MakerNegotiationData {
    pub maker_payment_locktime: u64,
    pub maker_pubkey: H264Json,
    // Variable-length: see the comment on TakerSwapMut::secret_hash. The
    // maker may have negotiated the 32-byte algorithm (CRD ch.51 R71/R72);
    // this is the field that receives whatever width the maker actually sent.
    pub secret_hash: BytesJson,
    pub maker_coin_swap_contract_addr: Option<BytesJson>,
    pub taker_coin_swap_contract_addr: Option<BytesJson>,
    pub maker_coin_htlc_pubkey: Option<H264Json>,
    pub taker_coin_htlc_pubkey: Option<H264Json>,
}

impl MakerNegotiationData {
    fn other_maker_coin_htlc_pub(&self) -> H264 { self.maker_coin_htlc_pubkey.unwrap_or(self.maker_pubkey).into() }

    fn other_taker_coin_htlc_pub(&self) -> H264 { self.taker_coin_htlc_pubkey.unwrap_or(self.maker_pubkey).into() }
}

/// The payload of `WatcherMessageSent` in a saved record (CRD ch.51 §51.10A item 3.2): the maker-payment-spend
/// preimage and the taker-payment-refund preimage the taker handed to watchers, each the bytes of the preimage or
/// absent. Its JSON form is a two-element array, the claim preimage first, each slot an array of byte values or `null`.
/// The taker fills it with the two templates of its watcher payload and reads them when the swap resumes (CRD ch.09
/// §9.10B B11); a record that holds it keeps it when it is rewritten. The swap-status report
/// writes an event without it as two `null` slots (CRD ch.51 R50D item 2.4); the stored record keeps it without.
#[derive(Clone, Debug, PartialEq)]
pub struct WatcherMessageData {
    pub claim: Option<Vec<u8>>,
    pub refund: Option<Vec<u8>>,
}

impl serde::Serialize for WatcherMessageData {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&(&self.claim, &self.refund), serializer)
    }
}

/// Reads exactly the two-element form; any other shape is an error, which the reader of the event turns into an
/// event without payload.
impl<'de> Deserialize<'de> for WatcherMessageData {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (claim, refund) = <(Option<Vec<u8>>, Option<Vec<u8>>)>::deserialize(deserializer)?;
        Ok(WatcherMessageData { claim, refund })
    }
}

/// The bound of each read of the look at a watcher's action at start-up (CRD ch.09 §9.10A item 7.2, §9.10B B11), in
/// seconds: the look cannot hold the start of the swap longer than its reads.
const WATCHER_START_LOOK_BOUND_SECS: f64 = 120.;

/// One template of the watcher payload (CRD ch.09 §9.10A item 3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum WatcherTemplate {
    /// The claim of the maker payment, built on the maker coin.
    Claim,
    /// The refund of the taker payment, built on the taker coin.
    Refund,
}

/// The template `template` built and signed by `coin` from the signed `payment` (CRD ch.09 §9.10A item 3): `time_lock`
/// is that payment's lock, `maker_pub` the maker's key in its HTLC and `htlc_privkey` the taker's key there. A free
/// function so that a test can stand in for the coin.
#[cfg_attr(test, mockable)]
pub(super) fn watcher_template(
    coin: &MmCoinEnum,
    template: WatcherTemplate,
    payment: &[u8],
    time_lock: u32,
    maker_pub: &[u8],
    secret_hash: &[u8],
    htlc_privkey: &[u8],
) -> TransactionFut {
    match template {
        WatcherTemplate::Claim => {
            coin.create_maker_payment_spend_preimage(payment, time_lock, maker_pub, secret_hash, htlc_privkey, &[])
        },
        WatcherTemplate::Refund => {
            coin.create_taker_payment_refund_preimage(payment, time_lock, maker_pub, secret_hash, htlc_privkey, &[])
        },
    }
}

/// Whether `coin` opts in to watchers (CRD ch.09 R16). A free function so that a test can make a coin opt in: no coin
/// family opts in yet.
#[cfg_attr(test, mockable)]
pub(super) fn watcher_coin_opts_in(coin: &MmCoinEnum) -> bool { coin.is_supported_by_watchers() }

/// The lines the taker side of watchers wrote, with their level, for the tests.
#[cfg(test)]
static WATCHER_LINES: std::sync::Mutex<Vec<(Level, String)>> = std::sync::Mutex::new(Vec::new());

/// The lines of [`WATCHER_LINES`] that name the swap `swap_id`, in the order they were written.
#[cfg(test)]
fn watcher_lines_naming(swap_id: &Uuid) -> Vec<(Level, String)> {
    let swap_id = id_for_log(swap_id);
    WATCHER_LINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(_, line)| line.contains(&swap_id))
        .cloned()
        .collect()
}

/// Writes a line of the taker side of watchers at `level` (and keeps it for the tests).
fn watcher_line(level: Level, line: String) {
    #[cfg(test)]
    WATCHER_LINES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((level, line.clone()));
    common::log::log_crate::log!(level, "{}", line);
}

/// The watcher payload of one taker payment, and the data of the event that records its templates.
#[derive(Clone)]
struct WatcherPayload {
    data: TakerSwapWatcherData,
    recorded: WatcherMessageData,
}

/// Each payload built, by the identifier of its taker payment. A build that failed is not kept.
type BuiltPayloads = HashMap<Vec<u8>, WatcherPayload>;

/// What one run of a swap keeps of its watcher payloads: each payload built, by the identifier of its taker payment
/// (CRD ch.09 §9.10B B2; a failed build is not kept, so the next copy tries again), and whether the lines that are
/// logged once per run were logged.
#[derive(Clone, Default)]
struct WatcherRunState {
    built: Arc<PaMutex<BuiltPayloads>>,
    build_warned: Arc<AtomicBool>,
    keys_noted: Arc<AtomicBool>,
}

/// What the watcher payload of a taker payment is made of (CRD ch.09 §9.10B B2, §9.10A item 20.1, and position 17 of
/// the second status note of 2026-12-23 after B13), copied from the swap so that the copy before the broadcast can be
/// built inside the coin's send. It holds the taker's HTLC key pairs and has no `Debug`.
#[derive(Clone)]
struct WatcherPayloadSource {
    ctx: MmArc,
    maker_coin: MmCoinEnum,
    taker_coin: MmCoinEnum,
    swap_id: Uuid,
    secret_hash: Vec<u8>,
    started_at: u64,
    lock_duration: u64,
    maker_lock: u64,
    taker_lock: u64,
    /// The identifier of the taker fee the record holds: empty for a swap without a fee (ch.51 R14).
    fee_id: Option<Vec<u8>>,
    maker_payment: Option<TransactionIdentifier>,
    taker_coin_start_block: u64,
    taker_payment_confirmations: u64,
    taker_payment_requires_nota: Option<bool>,
    maker_coin_start_block: u64,
    /// The maker's HTLC key on the maker coin, the refunding side of the maker payment.
    maker_maker_coin_pub: Vec<u8>,
    /// The maker's HTLC key on the taker coin, the claiming side of the taker payment.
    maker_taker_coin_pub: Vec<u8>,
    /// The taker's HTLC key pair on the maker coin, the claiming side of the maker payment.
    my_maker_coin_key_pair: KeyPair,
    /// The taker's HTLC key pair on the taker coin: the refunding side of the taker payment, and the signer of the
    /// payload (CRD ch.09 §9.10A item 6.1).
    my_taker_coin_key_pair: KeyPair,
    run: WatcherRunState,
}

impl WatcherPayloadSource {
    /// The payload of the signed taker payment `payment`. A payload built is kept per payment identifier for the run,
    /// so that every copy of a payment and its recorded event carry the same templates. `None` when it cannot be built:
    /// a failed build is not kept, so the next copy of the payment tries again, and the WARN line is logged once per
    /// run.
    async fn payload_of(&self, payment: &[u8]) -> Option<WatcherPayload> {
        let payment_id = match self.taker_coin.tx_enum_from_bytes(payment) {
            Ok(tx) => tx.tx_hash().0,
            Err(_) => {
                self.warn_once(&format!(
                    "the {} taker payment cannot be read",
                    self.taker_coin.ticker()
                ));
                return None;
            },
        };
        let kept = self.run.built.lock().get(&payment_id).cloned();
        if let Some(payload) = kept {
            return Some(payload);
        }
        match self.build(payment, &payment_id).await {
            Ok(payload) => Some(self.run.built.lock().entry(payment_id).or_insert(payload).clone()),
            Err(reason) => {
                self.warn_once(&reason);
                None
            },
        }
    }

    async fn build(&self, payment: &[u8], payment_id: &[u8]) -> Result<WatcherPayload, String> {
        let fee_id = self
            .fee_id
            .clone()
            .ok_or_else(|| "the record holds no taker fee".to_owned())?;
        let maker_payment = self
            .maker_payment
            .clone()
            .ok_or_else(|| "the record holds no maker payment".to_owned())?;
        let claim = self.template(WatcherTemplate::Claim, &maker_payment.tx_hex.0).await?;
        let refund = self.template(WatcherTemplate::Refund, payment).await?;
        let data = self.data(
            claim.clone(),
            refund.clone(),
            payment_id.to_vec(),
            fee_id,
            maker_payment.tx_hash.0,
        );
        Ok(WatcherPayload {
            data,
            recorded: WatcherMessageData {
                claim: Some(claim),
                refund: Some(refund),
            },
        })
    }

    /// One template (CRD ch.09 §9.10A item 3): the claim on the maker coin with the maker lock, the maker's maker-coin
    /// key and the taker's maker-coin key; the refund on the taker coin with the taker lock, the maker's taker-coin key
    /// and the taker's taker-coin key. A fee not below the output value is the coin's error (item 3.2).
    async fn template(&self, template: WatcherTemplate, payment: &[u8]) -> Result<Vec<u8>, String> {
        let (coin, time_lock, maker_pub, key_pair, name) = match template {
            WatcherTemplate::Claim => (
                &self.maker_coin,
                self.maker_lock,
                &self.maker_maker_coin_pub,
                &self.my_maker_coin_key_pair,
                "claim",
            ),
            WatcherTemplate::Refund => (
                &self.taker_coin,
                self.taker_lock,
                &self.maker_taker_coin_pub,
                &self.my_taker_coin_key_pair,
                "refund",
            ),
        };
        let built = watcher_template(
            coin,
            template,
            payment,
            time_lock as u32,
            maker_pub,
            &self.secret_hash,
            &key_pair.private_bytes(),
        )
        .compat()
        .await;
        built.map(|tx| tx.tx_hex()).map_err(|e| {
            let text = format!(
                "the {} {} template could not be built: {}",
                coin.ticker(),
                name,
                e.get_plain_text_format()
            );
            without_signed_bytes(text, payment, "<payment transaction>")
        })
    }

    /// The payload's positions in the order of CRD ch.09 §9.10A item 20.1, and position 17, the maker's taker-coin key.
    fn data(
        &self,
        claim: Vec<u8>,
        refund: Vec<u8>,
        payment_id: Vec<u8>,
        fee_id: Vec<u8>,
        maker_payment_id: Vec<u8>,
    ) -> TakerSwapWatcherData {
        TakerSwapWatcherData {
            uuid: self.swap_id,
            secret_hash: self.secret_hash.clone(),
            maker_payment_spend_preimage: claim,
            taker_payment_refund_preimage: refund,
            swap_started_at: self.started_at,
            lock_duration: self.lock_duration,
            taker_coin: self.taker_coin.ticker().to_owned(),
            taker_fee_hash: fee_id,
            taker_payment_hash: payment_id,
            taker_coin_start_block: self.taker_coin_start_block,
            taker_payment_confirmations: self.taker_payment_confirmations,
            taker_payment_requires_nota: self.taker_payment_requires_nota,
            maker_coin: self.maker_coin.ticker().to_owned(),
            maker_pub: self.maker_maker_coin_pub.clone(),
            maker_payment_hash: maker_payment_id,
            maker_coin_start_block: self.maker_coin_start_block,
            maker_taker_coin_pub: Some(self.maker_taker_coin_pub.clone()),
        }
    }

    /// The payload made from recorded templates and the recorded identifier of the taker payment; nothing is built.
    /// `None` when the record holds no fee or no maker payment.
    fn recorded_payload(&self, claim: Vec<u8>, refund: Vec<u8>, payment_id: Vec<u8>) -> Option<TakerSwapWatcherData> {
        let fee_id = self.fee_id.clone()?;
        let maker_payment_id = self.maker_payment.as_ref()?.tx_hash.0.clone();
        Some(self.data(claim, refund, payment_id, fee_id, maker_payment_id))
    }

    /// Publishes `data` once on the taker coin's watcher topic, signed with the taker's taker-coin HTLC key.
    fn publish(&self, data: &TakerSwapWatcherData) {
        self.note_maker_keys();
        let msg = SwapWatcherMsg::TakerSwapWatcherMsg(data.clone());
        broadcast_msg_signed_by(
            &self.ctx,
            watcher_topic(self.taker_coin.ticker()),
            &msg,
            &self.my_taker_coin_key_pair,
        );
    }

    /// Publishes `data` as [`Self::publish`] does every `interval` seconds, the first time after one interval, until
    /// the returned handle is dropped.
    fn publish_every(&self, data: TakerSwapWatcherData, interval: f64) -> AbortOnDropHandle {
        self.note_maker_keys();
        broadcast_msg_signed_by_every(
            self.ctx.clone(),
            watcher_topic(self.taker_coin.ticker()),
            SwapWatcherMsg::TakerSwapWatcherMsg(data),
            interval,
            self.my_taker_coin_key_pair,
        )
    }

    /// The INFO line, once per run, of a maker whose HTLC keys on the two coins differ (plan "Risks", CRD ch.09
    /// §9.10B, the second status note of 2026-12-23): the taker still publishes.
    fn note_maker_keys(&self) {
        if self.maker_maker_coin_pub != self.maker_taker_coin_pub && !self.run.keys_noted.swap(true, Ordering::Relaxed)
        {
            watcher_line(
                Level::Info,
                format!(
                    "Swap {}: the maker's HTLC keys on {} and {} differ; only watchers that read the maker's {} key \
                     from the payload can accept this swap",
                    id_for_log(&self.swap_id),
                    self.maker_coin.ticker(),
                    self.taker_coin.ticker(),
                    self.taker_coin.ticker()
                ),
            );
        }
    }

    fn warn_once(&self, reason: &str) {
        if !self.run.build_warned.swap(true, Ordering::Relaxed) {
            watcher_line(
                Level::Warn,
                format!(
                    "Swap {}: no watcher payload is published for this swap: {}",
                    id_for_log(&self.swap_id),
                    reason
                ),
            );
        }
    }
}

/// Why the look at a watcher's action at start-up ends without events (CRD ch.09 §9.10A item 7.2, §9.10B B11).
enum WatcherLookEnd {
    /// Where item 7.2 fails the load: one WARN line, and the swap resumes as recorded.
    Fails(String),
    /// A read that failed or is undetermined: one DEBUG line, and the swap resumes as recorded.
    Undetermined(String),
}

/// What the look at start-up found at the maker payment.
enum MakerPaymentAtStart {
    /// A claim whose output 0 pays the taker as the recorded claim template does, by its identifier.
    ClaimedForTaker(TransactionIdentifier),
    /// A determined "not claimed".
    NotClaimed,
}

/// Whether `found` pays as `template` does (CRD ch.09 §9.10A item 7.2, as the brief of this work defines "pays the
/// taker's own address"): output 0 of both has the same script. Both are UTXO transactions of `coin`; a template that
/// is not recorded or cannot be read decides nothing.
fn pays_as_template(
    coin: &MmCoinEnum,
    template: Option<&[u8]>,
    found: &coins::TransactionEnum,
) -> Result<bool, WatcherLookEnd> {
    let Some(template) = template else {
        return Err(WatcherLookEnd::Undetermined(format!(
            "the record holds no {} template to compare with",
            coin.ticker()
        )));
    };
    let template = coin
        .tx_enum_from_bytes(template)
        .map_err(|_| WatcherLookEnd::Undetermined(format!("the recorded {} template cannot be read", coin.ticker())))?;
    match (&template, found) {
        (coins::TransactionEnum::UtxoTx(template), coins::TransactionEnum::UtxoTx(found)) => {
            match (template.outputs.first(), found.outputs.first()) {
                (Some(expected), Some(output)) => Ok(expected.script_pubkey == output.script_pubkey),
                _ => Ok(false),
            }
        },
        _ => Err(WatcherLookEnd::Undetermined(format!(
            "a {} transaction that is not UTXO-based cannot be compared",
            coin.ticker()
        ))),
    }
}

/// `WatcherMessageSent(None)` is the event without `data`, as older builds of this project wrote it (CRD ch.51
/// §51.10A item 3.2). `TakerPaymentRefunded(None)` is the event with `"data": null`: the coin refunded the payment by
/// itself, with no refund transaction of the node's own (§51.10A item 3.1). The swap itself writes a transaction or
/// the empty identifier of R14.
// `remote = "Self"` turns the derived `serialize` into an inherent function; the `Serialize` impl below calls it for
// every event but `WatcherMessageSent` without payload, which is written without a `data` member (CRD ch.51 §51.10A
// item 3.2).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(remote = "Self", tag = "type", content = "data")]
#[allow(clippy::large_enum_variant)]
pub enum TakerSwapEvent {
    Started(TakerSwapData),
    StartFailed(SwapError),
    Negotiated(MakerNegotiationData),
    NegotiateFailed(SwapError),
    TakerFeeSent(TransactionIdentifier),
    TakerFeeSendFailed(SwapError),
    TakerPaymentInstructionsReceived(Option<PaymentInstructions>),
    MakerPaymentReceived(TransactionIdentifier),
    MakerPaymentWaitConfirmStarted,
    MakerPaymentValidatedAndConfirmed,
    MakerPaymentValidateFailed(SwapError),
    MakerPaymentWaitConfirmFailed(SwapError),
    TakerPaymentSent(TransactionIdentifier),
    WatcherMessageSent(Option<WatcherMessageData>),
    TakerPaymentTransactionFailed(SwapError),
    TakerPaymentDataSendFailed(SwapError),
    TakerPaymentWaitConfirmFailed(SwapError),
    TakerPaymentSpent(TakerPaymentSpentData),
    TakerPaymentWaitForSpendFailed(SwapError),
    MakerPaymentSpent(TransactionIdentifier),
    MakerPaymentSpendConfirmed,
    MakerPaymentSpendConfirmFailed(SwapError),
    MakerPaymentSpentByWatcher(TransactionIdentifier),
    MakerPaymentSpendFailed(SwapError),
    TakerPaymentWaitRefundStarted { wait_until: u64 },
    TakerPaymentRefundStarted,
    TakerPaymentRefunded(Option<TransactionIdentifier>),
    TakerPaymentRefundFinished,
    TakerPaymentRefundedByWatcher(TransactionIdentifier),
    TakerPaymentRefundFailed(SwapError),
    Finished,
}

impl serde::Serialize for TakerSwapEvent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let TakerSwapEvent::WatcherMessageSent(None) = self {
            use serde::ser::SerializeStruct;
            let mut event = serializer.serialize_struct("TakerSwapEvent", 1)?;
            event.serialize_field("type", "WatcherMessageSent")?;
            return event.end();
        }
        TakerSwapEvent::serialize(self, serializer)
    }
}

impl TakerSwapEvent {
    /// The tickers whose decimals [`TakerSwapEvent::round_for_display`] needs: those of the start event, none for
    /// any other event.
    pub(crate) fn display_tickers(&self) -> Vec<String> {
        match self {
            TakerSwapEvent::Started(data) => data.display_tickers(),
            _ => Vec::new(),
        }
    }

    /// The amounts of the start event at the decimals of their coins. Used on the copy that the swap-status stream
    /// sends; the event that the swap applies and saves is not passed here.
    pub(crate) fn round_for_display(&mut self, decimals: &DisplayDecimals) {
        if let TakerSwapEvent::Started(data) = self {
            data.round_for_display(decimals);
        }
    }

    /// The error text of a failure event, or `None` for an event that carries none. The match lists every variant
    /// with no wildcard arm, so a variant added later does not compile until it is handled here.
    pub(crate) fn error_text_mut(&mut self) -> Option<&mut String> {
        match self {
            TakerSwapEvent::StartFailed(SwapError { error, .. })
            | TakerSwapEvent::NegotiateFailed(SwapError { error, .. })
            | TakerSwapEvent::TakerFeeSendFailed(SwapError { error, .. })
            | TakerSwapEvent::MakerPaymentValidateFailed(SwapError { error, .. })
            | TakerSwapEvent::MakerPaymentWaitConfirmFailed(SwapError { error, .. })
            | TakerSwapEvent::TakerPaymentTransactionFailed(SwapError { error, .. })
            | TakerSwapEvent::TakerPaymentDataSendFailed(SwapError { error, .. })
            | TakerSwapEvent::TakerPaymentWaitConfirmFailed(SwapError { error, .. })
            | TakerSwapEvent::TakerPaymentWaitForSpendFailed(SwapError { error, .. })
            | TakerSwapEvent::MakerPaymentSpendConfirmFailed(SwapError { error, .. })
            | TakerSwapEvent::MakerPaymentSpendFailed(SwapError { error, .. })
            | TakerSwapEvent::TakerPaymentRefundFailed(SwapError { error, .. }) => Some(error),
            TakerSwapEvent::Started(_)
            | TakerSwapEvent::Negotiated(_)
            | TakerSwapEvent::TakerFeeSent(_)
            | TakerSwapEvent::TakerPaymentInstructionsReceived(_)
            | TakerSwapEvent::MakerPaymentReceived(_)
            | TakerSwapEvent::MakerPaymentWaitConfirmStarted
            | TakerSwapEvent::MakerPaymentValidatedAndConfirmed
            | TakerSwapEvent::TakerPaymentSent(_)
            | TakerSwapEvent::WatcherMessageSent(_)
            | TakerSwapEvent::TakerPaymentSpent(_)
            | TakerSwapEvent::MakerPaymentSpent(_)
            | TakerSwapEvent::MakerPaymentSpendConfirmed
            | TakerSwapEvent::MakerPaymentSpentByWatcher(_)
            | TakerSwapEvent::TakerPaymentWaitRefundStarted { .. }
            | TakerSwapEvent::TakerPaymentRefundStarted
            | TakerSwapEvent::TakerPaymentRefunded(_)
            | TakerSwapEvent::TakerPaymentRefundFinished
            | TakerSwapEvent::TakerPaymentRefundedByWatcher(_)
            | TakerSwapEvent::Finished => None,
        }
    }

    /// The events of a taker that carry a swap error, named in this one place: in a redacted copy the member
    /// `failed_tx` of each of them keeps the id and holds no bytes (CRD ch.51, the status notes of 2026-12-14 after
    /// R105 and in §51.6I, item 1; CRD ch.44, the status note of 2026-12-14 after R44.8A.2). The node sets the member
    /// in the three send-failure events of the role only: the payment, the claim of the maker payment and the refund
    /// (CRD ch.51, status note of 2026-12-14 after R50A, item 1). A record that was imported can hold the key in
    /// another failure event, and a redacted copy holds no bytes there either.
    ///
    /// Used on the copy of a record that `SavedSwap::hide_secrets` redacts and on the copy that the swap-status
    /// stream sends; the event that the swap applies and saves is not passed here. The match lists every variant with
    /// no wildcard arm, so a variant added later does not compile until it is handled here.
    pub(super) fn hide_failed_tx_bytes(&mut self) {
        match self {
            TakerSwapEvent::StartFailed(error)
            | TakerSwapEvent::NegotiateFailed(error)
            | TakerSwapEvent::TakerFeeSendFailed(error)
            | TakerSwapEvent::MakerPaymentValidateFailed(error)
            | TakerSwapEvent::MakerPaymentWaitConfirmFailed(error)
            | TakerSwapEvent::TakerPaymentTransactionFailed(error)
            | TakerSwapEvent::TakerPaymentDataSendFailed(error)
            | TakerSwapEvent::TakerPaymentWaitConfirmFailed(error)
            | TakerSwapEvent::TakerPaymentWaitForSpendFailed(error)
            | TakerSwapEvent::MakerPaymentSpendConfirmFailed(error)
            | TakerSwapEvent::MakerPaymentSpendFailed(error)
            | TakerSwapEvent::TakerPaymentRefundFailed(error) => error.hide_failed_tx_bytes(),
            TakerSwapEvent::Started(_)
            | TakerSwapEvent::Negotiated(_)
            | TakerSwapEvent::TakerFeeSent(_)
            | TakerSwapEvent::TakerPaymentInstructionsReceived(_)
            | TakerSwapEvent::MakerPaymentReceived(_)
            | TakerSwapEvent::MakerPaymentWaitConfirmStarted
            | TakerSwapEvent::MakerPaymentValidatedAndConfirmed
            | TakerSwapEvent::TakerPaymentSent(_)
            | TakerSwapEvent::WatcherMessageSent(_)
            | TakerSwapEvent::TakerPaymentSpent(_)
            | TakerSwapEvent::MakerPaymentSpent(_)
            | TakerSwapEvent::MakerPaymentSpendConfirmed
            | TakerSwapEvent::MakerPaymentSpentByWatcher(_)
            | TakerSwapEvent::TakerPaymentWaitRefundStarted { .. }
            | TakerSwapEvent::TakerPaymentRefundStarted
            | TakerSwapEvent::TakerPaymentRefunded(_)
            | TakerSwapEvent::TakerPaymentRefundFinished
            | TakerSwapEvent::TakerPaymentRefundedByWatcher(_)
            | TakerSwapEvent::Finished => (),
        }
    }

    /// The name and the error of an event that is a failure of a step: the twelve variants whose name ends in
    /// `Failed`. `TakerPaymentWaitRefundStarted`, `TakerPaymentRefunded` and the like are not failures, even where
    /// `is_error` counts them. The match lists every variant with no wildcard arm, so a variant added later does not
    /// compile until it is decided here.
    pub(super) fn failure(&self) -> Option<(&'static str, &SwapError)> {
        match self {
            TakerSwapEvent::StartFailed(error) => Some(("StartFailed", error)),
            TakerSwapEvent::NegotiateFailed(error) => Some(("NegotiateFailed", error)),
            TakerSwapEvent::TakerFeeSendFailed(error) => Some(("TakerFeeSendFailed", error)),
            TakerSwapEvent::MakerPaymentValidateFailed(error) => Some(("MakerPaymentValidateFailed", error)),
            TakerSwapEvent::MakerPaymentWaitConfirmFailed(error) => Some(("MakerPaymentWaitConfirmFailed", error)),
            TakerSwapEvent::TakerPaymentTransactionFailed(error) => Some(("TakerPaymentTransactionFailed", error)),
            TakerSwapEvent::TakerPaymentDataSendFailed(error) => Some(("TakerPaymentDataSendFailed", error)),
            TakerSwapEvent::TakerPaymentWaitConfirmFailed(error) => Some(("TakerPaymentWaitConfirmFailed", error)),
            TakerSwapEvent::TakerPaymentWaitForSpendFailed(error) => Some(("TakerPaymentWaitForSpendFailed", error)),
            TakerSwapEvent::MakerPaymentSpendConfirmFailed(error) => Some(("MakerPaymentSpendConfirmFailed", error)),
            TakerSwapEvent::MakerPaymentSpendFailed(error) => Some(("MakerPaymentSpendFailed", error)),
            TakerSwapEvent::TakerPaymentRefundFailed(error) => Some(("TakerPaymentRefundFailed", error)),
            TakerSwapEvent::Started(_)
            | TakerSwapEvent::Negotiated(_)
            | TakerSwapEvent::TakerFeeSent(_)
            | TakerSwapEvent::TakerPaymentInstructionsReceived(_)
            | TakerSwapEvent::MakerPaymentReceived(_)
            | TakerSwapEvent::MakerPaymentWaitConfirmStarted
            | TakerSwapEvent::MakerPaymentValidatedAndConfirmed
            | TakerSwapEvent::TakerPaymentSent(_)
            | TakerSwapEvent::WatcherMessageSent(_)
            | TakerSwapEvent::TakerPaymentSpent(_)
            | TakerSwapEvent::MakerPaymentSpent(_)
            | TakerSwapEvent::MakerPaymentSpendConfirmed
            | TakerSwapEvent::MakerPaymentSpentByWatcher(_)
            | TakerSwapEvent::TakerPaymentWaitRefundStarted { .. }
            | TakerSwapEvent::TakerPaymentRefundStarted
            | TakerSwapEvent::TakerPaymentRefunded(_)
            | TakerSwapEvent::TakerPaymentRefundFinished
            | TakerSwapEvent::TakerPaymentRefundedByWatcher(_)
            | TakerSwapEvent::Finished => None,
        }
    }

    /// Whether the event is not saved while the node is stopping: a failure that carries no kept transaction.
    ///
    /// `StartFailed` is always saved: it is the first event of a swap that cannot start, so a swap without it has
    /// no record and nothing to resume. `TakerFeeSendFailed` is unsaved only when the fee step said that its run
    /// may be repeated (`fee_step_resumes`, set by `send_taker_fee_following`): the swap then resumes at the fee
    /// step and signs no second fee there.
    pub(super) fn is_unsaved_while_stopping(&self, fee_step_resumes: bool) -> bool {
        match self {
            TakerSwapEvent::StartFailed(_) => false,
            TakerSwapEvent::TakerFeeSendFailed(error) => error.failed_tx.is_none() && fee_step_resumes,
            _ => self.failure().is_some_and(|(_, error)| error.failed_tx.is_none()),
        }
    }

    /// Whether a later start cannot resume from the record that ends with this event: `StartFailed`, whose record
    /// does not begin with the start event. The run goes on to the end of such a swap while stopping.
    pub(super) fn cannot_be_resumed(&self) -> bool { matches!(self, TakerSwapEvent::StartFailed(_)) }

    /// The decision of the run for the batch `events` of a step, when the stop flag is `stopping`.
    /// `fee_step_resumes` is the answer of the fee step for this batch.
    pub(super) fn decide_batch(
        events: &[TakerSwapEvent],
        has_next_step: bool,
        stopping: bool,
        fee_step_resumes: bool,
    ) -> super::swap_step_stop::BatchDecision {
        super::swap_step_stop::decide_batch(
            events,
            has_next_step,
            stopping,
            |event| event.is_unsaved_while_stopping(fee_step_resumes),
            TakerSwapEvent::cannot_be_resumed,
        )
    }
}

impl TakerSwap {
    /// The decision of the run for the batch `events` that a step returned. It reads and clears the answer of the
    /// fee step once, for this batch whatever its events are, so that an answer never reaches a later batch. The
    /// run loop and the tests ask this one function.
    pub(super) fn decide_batch(
        &self,
        events: &[TakerSwapEvent],
        has_next_step: bool,
        stopping: bool,
    ) -> super::swap_step_stop::BatchDecision {
        let fee_step_resumes = self.fee_step_resumes.swap(false, Ordering::SeqCst);
        TakerSwapEvent::decide_batch(events, has_next_step, stopping, fee_step_resumes)
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", content = "data")]
#[allow(clippy::large_enum_variant)]
enum TakerSwapEventDeser {
    Started(TakerSwapData),
    StartFailed(SwapError),
    Negotiated(MakerNegotiationData),
    NegotiateFailed(SwapError),
    TakerFeeSent(TransactionIdentifier),
    TakerFeeSendFailed(SwapError),
    TakerPaymentInstructionsReceived(Option<PaymentInstructions>),
    MakerPaymentReceived(TransactionIdentifier),
    MakerPaymentWaitConfirmStarted,
    MakerPaymentValidatedAndConfirmed,
    MakerPaymentValidateFailed(SwapError),
    MakerPaymentWaitConfirmFailed(SwapError),
    TakerPaymentSent(TransactionIdentifier),
    TakerPaymentTransactionFailed(SwapError),
    TakerPaymentDataSendFailed(SwapError),
    TakerPaymentWaitConfirmFailed(SwapError),
    TakerPaymentSpent(TakerPaymentSpentData),
    TakerPaymentWaitForSpendFailed(SwapError),
    MakerPaymentSpent(TransactionIdentifier),
    MakerPaymentSpendConfirmed,
    MakerPaymentSpendConfirmFailed(SwapError),
    MakerPaymentSpentByWatcher(TransactionIdentifier),
    MakerPaymentSpendFailed(SwapError),
    TakerPaymentWaitRefundStarted { wait_until: u64 },
    TakerPaymentRefundStarted,
    TakerPaymentRefunded(Option<TransactionIdentifier>),
    TakerPaymentRefundFinished,
    TakerPaymentRefundedByWatcher(TransactionIdentifier),
    TakerPaymentRefundFailed(SwapError),
    Finished,
}

impl From<TakerSwapEventDeser> for TakerSwapEvent {
    fn from(event: TakerSwapEventDeser) -> Self {
        match event {
            TakerSwapEventDeser::Started(data) => TakerSwapEvent::Started(data),
            TakerSwapEventDeser::StartFailed(err) => TakerSwapEvent::StartFailed(err),
            TakerSwapEventDeser::Negotiated(data) => TakerSwapEvent::Negotiated(data),
            TakerSwapEventDeser::NegotiateFailed(err) => TakerSwapEvent::NegotiateFailed(err),
            TakerSwapEventDeser::TakerFeeSent(tx) => TakerSwapEvent::TakerFeeSent(tx),
            TakerSwapEventDeser::TakerFeeSendFailed(err) => TakerSwapEvent::TakerFeeSendFailed(err),
            TakerSwapEventDeser::TakerPaymentInstructionsReceived(instructions) => {
                TakerSwapEvent::TakerPaymentInstructionsReceived(instructions)
            },
            TakerSwapEventDeser::MakerPaymentReceived(tx) => TakerSwapEvent::MakerPaymentReceived(tx),
            TakerSwapEventDeser::MakerPaymentWaitConfirmStarted => TakerSwapEvent::MakerPaymentWaitConfirmStarted,
            TakerSwapEventDeser::MakerPaymentValidatedAndConfirmed => TakerSwapEvent::MakerPaymentValidatedAndConfirmed,
            TakerSwapEventDeser::MakerPaymentValidateFailed(err) => TakerSwapEvent::MakerPaymentValidateFailed(err),
            TakerSwapEventDeser::MakerPaymentWaitConfirmFailed(err) => {
                TakerSwapEvent::MakerPaymentWaitConfirmFailed(err)
            },
            TakerSwapEventDeser::TakerPaymentSent(tx) => TakerSwapEvent::TakerPaymentSent(tx),
            TakerSwapEventDeser::TakerPaymentTransactionFailed(err) => {
                TakerSwapEvent::TakerPaymentTransactionFailed(err)
            },
            TakerSwapEventDeser::TakerPaymentDataSendFailed(err) => TakerSwapEvent::TakerPaymentDataSendFailed(err),
            TakerSwapEventDeser::TakerPaymentWaitConfirmFailed(err) => {
                TakerSwapEvent::TakerPaymentWaitConfirmFailed(err)
            },
            TakerSwapEventDeser::TakerPaymentSpent(data) => TakerSwapEvent::TakerPaymentSpent(data),
            TakerSwapEventDeser::TakerPaymentWaitForSpendFailed(err) => {
                TakerSwapEvent::TakerPaymentWaitForSpendFailed(err)
            },
            TakerSwapEventDeser::MakerPaymentSpent(tx) => TakerSwapEvent::MakerPaymentSpent(tx),
            TakerSwapEventDeser::MakerPaymentSpendConfirmed => TakerSwapEvent::MakerPaymentSpendConfirmed,
            TakerSwapEventDeser::MakerPaymentSpendConfirmFailed(err) => {
                TakerSwapEvent::MakerPaymentSpendConfirmFailed(err)
            },
            TakerSwapEventDeser::MakerPaymentSpentByWatcher(tx) => TakerSwapEvent::MakerPaymentSpentByWatcher(tx),
            TakerSwapEventDeser::MakerPaymentSpendFailed(err) => TakerSwapEvent::MakerPaymentSpendFailed(err),
            TakerSwapEventDeser::TakerPaymentWaitRefundStarted { wait_until } => {
                TakerSwapEvent::TakerPaymentWaitRefundStarted { wait_until }
            },
            TakerSwapEventDeser::TakerPaymentRefundStarted => TakerSwapEvent::TakerPaymentRefundStarted,
            TakerSwapEventDeser::TakerPaymentRefunded(tx) => TakerSwapEvent::TakerPaymentRefunded(tx),
            TakerSwapEventDeser::TakerPaymentRefundFinished => TakerSwapEvent::TakerPaymentRefundFinished,
            TakerSwapEventDeser::TakerPaymentRefundedByWatcher(tx) => TakerSwapEvent::TakerPaymentRefundedByWatcher(tx),
            TakerSwapEventDeser::TakerPaymentRefundFailed(err) => TakerSwapEvent::TakerPaymentRefundFailed(err),
            TakerSwapEventDeser::Finished => TakerSwapEvent::Finished,
        }
    }
}

impl<'de> Deserialize<'de> for TakerSwapEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Json::deserialize(deserializer)?;
        match value.get("type").and_then(Json::as_str) {
            // CRD ch.51 §51.10A item 3.2: the two-element payload is kept as read. Without `data`, or with a payload
            // of any other shape, the event still reads, without payload.
            Some("WatcherMessageSent") => {
                let payload = value
                    .get("data")
                    .and_then(|data| json::from_value::<WatcherMessageData>(data.clone()).ok());
                return Ok(TakerSwapEvent::WatcherMessageSent(payload));
            },
            // Historical files have been observed with and without payloads on this milestone event.
            Some("MakerPaymentSpendConfirmed") => return Ok(TakerSwapEvent::MakerPaymentSpendConfirmed),
            Some("TakerPaymentInstructionsReceived") if value.get("data").is_none() => {
                return Ok(TakerSwapEvent::TakerPaymentInstructionsReceived(None));
            },
            _ => (),
        }
        json::from_value::<TakerSwapEventDeser>(value)
            .map(TakerSwapEvent::from)
            .map_err(D::Error::custom)
    }
}

/// The payment step of the swap `uuid` from its saved record, as a kick-start runs it, for the tests of
/// `payment_retry.rs`: the events of the step, of which the kept ones are saved and applied as the run loop does, and
/// whether all of them are kept.
#[cfg(all(test, not(target_arch = "wasm32")))]
impl TakerSwap {
    pub(super) async fn run_saved_payment_step(
        ctx: &MmArc,
        maker_coin: MmCoinEnum,
        taker_coin: MmCoinEnum,
        uuid: &Uuid,
        pacing: ResumedPaymentPacing,
    ) -> (Vec<TakerSwapEvent>, bool) {
        let (swap, command) = TakerSwap::load_from_db_by_uuid(ctx.clone(), maker_coin, taker_coin, uuid)
            .await
            .unwrap();
        assert!(matches!(command, Some(TakerSwapCommand::SendTakerPayment)));
        swap.note_kick_start_command(&TakerSwapCommand::SendTakerPayment);
        let (next, events) = swap.send_taker_payment_paced(pacing).await.unwrap();
        let decision = swap.decide_batch(&events, next.is_some(), ctx.is_stopping());
        for event in events.iter().take(decision.keep) {
            let to_save = TakerSavedEvent {
                timestamp: now_ms(),
                event: event.clone(),
            };
            save_my_taker_swap_event(ctx, &swap, to_save).await.unwrap();
            swap.apply_event(event.clone());
        }
        let all_are_kept = decision.keep == events.len();
        (events, all_are_kept)
    }
}

#[cfg(test)]
mod taker_event_deser_tests {
    use super::*;

    #[test]
    fn payment_instructions_received_accepts_missing_data() {
        let event: TakerSwapEvent = json::from_str(r#"{"type":"TakerPaymentInstructionsReceived"}"#).unwrap();
        assert_eq!(event, TakerSwapEvent::TakerPaymentInstructionsReceived(None));
    }
}

impl TakerSwapEvent {
    pub fn status_str(&self) -> String {
        match self {
            TakerSwapEvent::Started(_) => "Started...".to_owned(),
            TakerSwapEvent::StartFailed(_) => "Start failed...".to_owned(),
            TakerSwapEvent::Negotiated(_) => "Negotiated...".to_owned(),
            TakerSwapEvent::NegotiateFailed(_) => "Negotiate failed...".to_owned(),
            TakerSwapEvent::TakerFeeSent(_) => "Taker fee sent...".to_owned(),
            TakerSwapEvent::TakerFeeSendFailed(_) => "Taker fee send failed...".to_owned(),
            TakerSwapEvent::TakerPaymentInstructionsReceived(_) => "Taker payment instructions obtained...".to_owned(),
            TakerSwapEvent::MakerPaymentReceived(_) => "Maker payment received...".to_owned(),
            TakerSwapEvent::MakerPaymentWaitConfirmStarted => "Maker payment wait confirm started...".to_owned(),
            TakerSwapEvent::MakerPaymentValidatedAndConfirmed => "Maker payment validated and confirmed...".to_owned(),
            TakerSwapEvent::MakerPaymentValidateFailed(_) => "Maker payment validate failed...".to_owned(),
            TakerSwapEvent::MakerPaymentWaitConfirmFailed(_) => {
                "Maker payment wait for confirmation failed...".to_owned()
            },
            TakerSwapEvent::TakerPaymentSent(_) => "Taker payment sent...".to_owned(),
            TakerSwapEvent::WatcherMessageSent(_) => "Watcher message sent...".to_owned(),
            TakerSwapEvent::TakerPaymentTransactionFailed(_) => "Taker payment transaction failed...".to_owned(),
            TakerSwapEvent::TakerPaymentDataSendFailed(_) => "Taker payment data send failed...".to_owned(),
            TakerSwapEvent::TakerPaymentWaitConfirmFailed(_) => {
                "Taker payment wait for confirmation failed...".to_owned()
            },
            TakerSwapEvent::TakerPaymentSpent(_) => "Taker payment spent...".to_owned(),
            TakerSwapEvent::TakerPaymentWaitForSpendFailed(_) => "Taker payment wait for spend failed...".to_owned(),
            TakerSwapEvent::MakerPaymentSpent(_) => "Maker payment spent...".to_owned(),
            TakerSwapEvent::MakerPaymentSpendConfirmed => "Maker payment spend confirmed...".to_owned(),
            TakerSwapEvent::MakerPaymentSpendConfirmFailed(_) => "Maker payment spend confirm failed...".to_owned(),
            TakerSwapEvent::MakerPaymentSpentByWatcher(_) => "Maker payment spent by watcher...".to_owned(),
            TakerSwapEvent::MakerPaymentSpendFailed(_) => "Maker payment spend failed...".to_owned(),
            TakerSwapEvent::TakerPaymentWaitRefundStarted { wait_until } => {
                format!("Taker payment wait refund till {} started...", wait_until)
            },
            TakerSwapEvent::TakerPaymentRefundStarted => "Taker payment refund started...".to_owned(),
            TakerSwapEvent::TakerPaymentRefunded(_) => "Taker payment refunded...".to_owned(),
            TakerSwapEvent::TakerPaymentRefundFinished => "Taker payment refund finished...".to_owned(),
            TakerSwapEvent::TakerPaymentRefundedByWatcher(_) => "Taker payment refunded by watcher...".to_owned(),
            TakerSwapEvent::TakerPaymentRefundFailed(_) => "Taker payment refund failed...".to_owned(),
            TakerSwapEvent::Finished => "Finished".to_owned(),
        }
    }

    /// The taker-swap outcomes that penalise the maker for an hour (CRD ch.59 R59.5.2): a failed
    /// negotiation, a maker payment that fails validation, and a taker payment the maker never spends.
    fn should_ban_maker(&self) -> bool {
        matches!(
            self,
            TakerSwapEvent::NegotiateFailed(_)
                | TakerSwapEvent::MakerPaymentValidateFailed(_)
                | TakerSwapEvent::TakerPaymentWaitForSpendFailed(_)
        )
    }

    fn is_success(&self) -> bool {
        matches!(
            self,
            TakerSwapEvent::Started(_)
                | TakerSwapEvent::Negotiated(_)
                | TakerSwapEvent::TakerFeeSent(_)
                | TakerSwapEvent::TakerPaymentInstructionsReceived(_)
                | TakerSwapEvent::MakerPaymentReceived(_)
                | TakerSwapEvent::MakerPaymentWaitConfirmStarted
                | TakerSwapEvent::MakerPaymentValidatedAndConfirmed
                | TakerSwapEvent::TakerPaymentSent(_)
                | TakerSwapEvent::WatcherMessageSent(_)
                | TakerSwapEvent::TakerPaymentSpent(_)
                | TakerSwapEvent::MakerPaymentSpent(_)
                | TakerSwapEvent::MakerPaymentSpendConfirmed
                | TakerSwapEvent::MakerPaymentSpentByWatcher(_)
                | TakerSwapEvent::TakerPaymentRefundStarted
                | TakerSwapEvent::TakerPaymentRefundFinished
                | TakerSwapEvent::TakerPaymentRefundedByWatcher(_)
                | TakerSwapEvent::Finished
        )
    }

    fn is_error(&self) -> bool { !self.is_success() }
}

#[derive(Debug)]
pub enum TakerSwapCommand {
    Start,
    Negotiate,
    SendTakerFee,
    WaitForMakerPayment,
    ValidateMakerPayment,
    SendTakerPayment,
    WaitForTakerPaymentSpend,
    SpendMakerPayment,
    /// `STAGE-SPEND-MAKER-PAYMENT` of a swap resumed after a failed claim send (CRD ch.51 §51.6L R137).
    SpendMakerPaymentAfterFailedSend,
    /// `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` (CRD ch.51 §51.6L R128).
    ConfirmMakerPaymentSpend,
    RefundTakerPayment,
    Finish,
}

impl TakerSwap {
    fn w(&self) -> RwLockWriteGuard<'_, TakerSwapMut> { self.mutable.write().unwrap() }
    fn r(&self) -> RwLockReadGuard<'_, TakerSwapMut> { self.mutable.read().unwrap() }

    fn wait_refund_until(&self) -> u64 { self.r().data.taker_payment_lock + 3700 }

    /// The lock time of the taker payment, in seconds since the epoch.
    pub(super) fn own_payment_lock(&self) -> u64 { self.r().data.taker_payment_lock }

    /// The coin's search for a spend or a refund of the taker payment, made with the swap's own keys, for the
    /// follow-up of a refund sent on one host's answer (CRD ch.51 §51.6G, status note of 2026-12-19, item 10). An
    /// error when the swap holds no taker payment.
    pub(super) async fn own_payment_spend(&self) -> Result<Option<FoundSwapTxSpend>, String> {
        let (lock, my_pub, other_pub, secret_hash, payment, start_block, contract) = {
            let r = self.r();
            let Some(payment) = r.taker_payment.as_ref() else {
                return ERR!("the swap holds no taker payment");
            };
            (
                r.data.taker_payment_lock,
                r.my_taker_coin_htlc_pub,
                r.other_taker_coin_htlc_pub,
                r.secret_hash.0.clone(),
                payment.tx_hex.0.clone(),
                r.data.taker_coin_start_block,
                r.data.taker_coin_swap_contract_address.clone(),
            )
        };
        self.taker_coin
            .search_for_swap_tx_spend_my(
                lock as u32,
                my_pub.as_slice(),
                other_pub.as_slice(),
                &secret_hash,
                &payment,
                start_block,
                &contract,
            )
            .await
    }

    fn apply_event(&self, event: TakerSwapEvent) {
        match event {
            TakerSwapEvent::Started(data) => {
                // CRD ch.39 R39.5.6/R39.5.11: a shielded coin's key is re-derived from the swap uuid and never
                // read from the record; a swap saved by an earlier build keeps its saved pair.
                let swap_unique_input = data.uuid.as_bytes().to_vec();
                let saved_pub_maker: Option<H264> = data.maker_coin_htlc_pubkey.map(Into::into);
                let saved_pub_taker: Option<H264> = data.taker_coin_htlc_pubkey.map(Into::into);
                if let Some(keypair) = restored_htlc_key_pair(
                    &self.maker_coin,
                    &self.uuid,
                    &swap_unique_input,
                    data.maker_coin_htlc_privkey
                        .map(SerializableSecp256k1Keypair::into_inner),
                    saved_pub_maker,
                ) {
                    self.w().my_maker_coin_htlc_keypair = keypair;
                }

                if let Some(keypair) = restored_htlc_key_pair(
                    &self.taker_coin,
                    &self.uuid,
                    &swap_unique_input,
                    data.taker_coin_htlc_privkey
                        .map(SerializableSecp256k1Keypair::into_inner),
                    saved_pub_taker,
                ) {
                    self.w().my_taker_coin_htlc_keypair = keypair;
                }

                // ch.51 R63: the negotiated key is the one the coin derived at
                // start, which is not the secp256k1 keypair above on a chain
                // that signs with another curve. A swap persisted before these
                // fields were written falls back to the keypair, which is what
                // it did negotiate with.
                let (my_maker_coin_htlc_pub, my_taker_coin_htlc_pub) = {
                    let r = self.r();
                    (
                        data.maker_coin_htlc_pubkey
                            .map_or_else(|| H264::from(&**r.my_maker_coin_htlc_keypair.public()), Into::into),
                        data.taker_coin_htlc_pubkey
                            .map_or_else(|| H264::from(&**r.my_taker_coin_htlc_keypair.public()), Into::into),
                    )
                };

                let mut w = self.w();
                w.my_maker_coin_htlc_pub = my_maker_coin_htlc_pub;
                w.my_taker_coin_htlc_pub = my_taker_coin_htlc_pub;
                w.data = data;
            },
            TakerSwapEvent::StartFailed(err) => self.errors.lock().push(err),
            TakerSwapEvent::Negotiated(data) => {
                self.maker_payment_lock
                    .store(data.maker_payment_locktime, Ordering::Relaxed);
                self.w().other_maker_coin_htlc_pub = data.other_maker_coin_htlc_pub();
                self.w().other_taker_coin_htlc_pub = data.other_taker_coin_htlc_pub();
                self.w().secret_hash = data.secret_hash;

                if data.maker_coin_swap_contract_addr.is_some() {
                    self.w().data.maker_coin_swap_contract_address = data.maker_coin_swap_contract_addr;
                }

                if data.taker_coin_swap_contract_addr.is_some() {
                    self.w().data.taker_coin_swap_contract_address = data.taker_coin_swap_contract_addr;
                }
            },
            TakerSwapEvent::NegotiateFailed(err) => self.errors.lock().push(err),
            TakerSwapEvent::TakerFeeSent(tx) => self.w().taker_fee = Some(tx),
            TakerSwapEvent::TakerFeeSendFailed(err) => self.errors.lock().push(err),
            // Journal-compat only: this node never emits payment instructions, so there is nothing to apply.
            TakerSwapEvent::TakerPaymentInstructionsReceived(_) => (),
            TakerSwapEvent::MakerPaymentReceived(tx) => self.w().maker_payment = Some(tx),
            TakerSwapEvent::MakerPaymentWaitConfirmStarted => (),
            TakerSwapEvent::MakerPaymentValidatedAndConfirmed => {
                self.maker_payment_confirmed.store(true, Ordering::Relaxed)
            },
            TakerSwapEvent::MakerPaymentValidateFailed(err) => self.errors.lock().push(err),
            TakerSwapEvent::MakerPaymentWaitConfirmFailed(err) => self.errors.lock().push(err),
            TakerSwapEvent::TakerPaymentSent(tx) => self.w().taker_payment = Some(tx),
            TakerSwapEvent::WatcherMessageSent(data) => self.w().watcher_message = Some(data),
            TakerSwapEvent::TakerPaymentTransactionFailed(err) => self.errors.lock().push(err),
            TakerSwapEvent::TakerPaymentDataSendFailed(err) => self.errors.lock().push(err),
            TakerSwapEvent::TakerPaymentWaitConfirmFailed(err) => self.errors.lock().push(err),
            TakerSwapEvent::TakerPaymentSpent(data) => {
                self.w().taker_payment_spend = Some(data.transaction);
                self.w().secret = data.secret;
            },
            TakerSwapEvent::TakerPaymentWaitForSpendFailed(err) => self.errors.lock().push(err),
            TakerSwapEvent::MakerPaymentSpent(tx) => self.w().maker_payment_spend = Some(tx),
            TakerSwapEvent::MakerPaymentSpendConfirmed => {
                self.maker_payment_spend_confirmed.store(true, Ordering::Relaxed)
            },
            TakerSwapEvent::MakerPaymentSpendConfirmFailed(err) => self.errors.lock().push(err),
            TakerSwapEvent::MakerPaymentSpentByWatcher(tx) => self.w().maker_payment_spend = Some(tx),
            TakerSwapEvent::MakerPaymentSpendFailed(err) => self.errors.lock().push(err),
            TakerSwapEvent::TakerPaymentWaitRefundStarted { .. } => (),
            TakerSwapEvent::TakerPaymentRefundStarted => (),
            // CRD ch.51 §51.10A item 3.1: a null payload is a refund without a transaction of the node's own, which the
            // swap holds as the empty identifier of R14.
            TakerSwapEvent::TakerPaymentRefunded(tx) => {
                self.w().taker_payment_refund = Some(tx.unwrap_or_else(TransactionIdentifier::empty))
            },
            TakerSwapEvent::TakerPaymentRefundFinished => (),
            TakerSwapEvent::TakerPaymentRefundedByWatcher(tx) => self.w().taker_payment_refund = Some(tx),
            TakerSwapEvent::TakerPaymentRefundFailed(err) => {
                self.taker_payment_refund_failed.store(true, Ordering::Relaxed);
                self.errors.lock().push(err)
            },
            TakerSwapEvent::Finished => self.finished_at.store(now_ms() / 1000, Ordering::Relaxed),
        }
    }

    async fn handle_command(
        &self,
        command: TakerSwapCommand,
    ) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        match command {
            TakerSwapCommand::Start => self.start().await,
            TakerSwapCommand::Negotiate => self.negotiate().await,
            TakerSwapCommand::SendTakerFee => self.send_taker_fee().await,
            TakerSwapCommand::WaitForMakerPayment => self.wait_for_maker_payment().await,
            TakerSwapCommand::ValidateMakerPayment => self.validate_maker_payment().await,
            TakerSwapCommand::SendTakerPayment => self.send_taker_payment().await,
            TakerSwapCommand::WaitForTakerPaymentSpend => self.wait_for_taker_payment_spend().await,
            TakerSwapCommand::SpendMakerPayment => self.spend_maker_payment().await,
            TakerSwapCommand::SpendMakerPaymentAfterFailedSend => {
                self.spend_maker_payment_after_failed_send(CLAIM_WAIT_PACING, KEPT_SEND_PACING)
                    .await
            },
            TakerSwapCommand::ConfirmMakerPaymentSpend => {
                self.confirm_maker_payment_spend(CLAIM_WAIT_PACING, KEPT_SEND_PACING)
                    .await
            },
            TakerSwapCommand::RefundTakerPayment => self.refund_taker_payment().await,
            TakerSwapCommand::Finish => Ok((None, vec![TakerSwapEvent::Finished])),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ctx: MmArc,
        maker: bits256,
        maker_amount: MmNumber,
        taker_amount: MmNumber,
        node_key_pair: KeyPair,
        uuid: Uuid,
        my_order_uuid: Option<Uuid>,
        conf_settings: SwapConfirmationsSettings,
        maker_coin: MmCoinEnum,
        taker_coin: MmCoinEnum,
        payment_locktime: u64,
        p2p_privkey: Option<KeyPair>,
    ) -> Self {
        TakerSwap {
            maker_coin,
            taker_coin,
            maker_amount,
            taker_amount,
            my_persistent_pub: H264::from(&**node_key_pair.public()),
            node_key_pair,
            maker,
            uuid,
            my_order_uuid,
            maker_payment_confirmed: AtomicBool::new(false),
            maker_payment_spend_confirmed: AtomicBool::new(false),
            maker_payment_refunded: AtomicBool::new(false),
            taker_payment_refund_failed: AtomicBool::new(false),
            finished_at: AtomicU64::new(0),
            maker_payment_lock: AtomicU64::new(0),
            errors: PaMutex::new(Vec::new()),
            conf_settings,
            payment_locktime,
            lock_multiplied: false,
            p2p_privkey,
            started_in_this_process: AtomicBool::new(false),
            resumed_at_payment_step: AtomicBool::new(false),
            fee_step_resumes: AtomicBool::new(false),
            resumed_at_claim_step: AtomicBool::new(false),
            restored_claim_retry: None,
            claim_requests: ClaimRequests::default(),
            resumed_at_spend_wait: AtomicBool::new(false),
            watcher_runs: WatcherRunState::default(),
            mutable: RwLock::new(TakerSwapMut {
                data: TakerSwapData::default(),
                other_maker_coin_htlc_pub: H264::default(),
                other_taker_coin_htlc_pub: H264::default(),
                taker_fee: None,
                maker_payment: None,
                taker_payment: None,
                taker_payment_spend: None,
                maker_payment_spend: None,
                taker_payment_refund: None,
                secret_hash: BytesJson::default(),
                secret: H256Json::default(),
                my_maker_coin_htlc_keypair: node_key_pair,
                my_taker_coin_htlc_keypair: node_key_pair,
                my_maker_coin_htlc_pub: H264::from(&**node_key_pair.public()),
                my_taker_coin_htlc_pub: H264::from(&**node_key_pair.public()),
                watcher_message: None,
            }),
            ctx,
        }
    }

    /// The block lock the taker asks of the maker payment, from the start data the swap holds, whether the swap
    /// started in this run or was restored: the choice is read from the data and never derived again (CRD ch.18
    /// R18.11.82, R18.11.84).
    fn maker_payment_block_lock_asked(&self) -> PaymentBlockLock {
        let r = self.r();
        maker_payment_block_lock_to_validate(r.data.maker_lock_multiplied, r.data.lock_duration)
    }

    /// Sets the lock choice that the swap saves when it starts (CRD ch.18 R18.11.81): `true` is multiplied.
    pub(crate) fn with_lock_multiplied(mut self, multiplied: bool) -> Self {
        self.lock_multiplied = multiplied;
        self
    }

    /// Returns the network configuration for this swap's netid.
    /// Safe to call: netid was validated at node startup.
    fn net_cfg(&self) -> &'static dyn NetConfig { net_config_or_panic(self.ctx.netid()) }

    fn get_my_negotiation_data(
        &self,
        secret_hash: Vec<u8>,
        maker_coin_swap_contract: Vec<u8>,
        taker_coin_swap_contract: Vec<u8>,
    ) -> NegotiationDataMsg {
        let r = self.r();
        if r.my_maker_coin_htlc_pub != r.my_taker_coin_htlc_pub {
            NegotiationDataMsg::V3(NegotiationDataV3 {
                started_at: r.data.started_at,
                payment_locktime: r.data.taker_payment_lock,
                secret_hash,
                maker_coin_swap_contract,
                taker_coin_swap_contract,
                maker_coin_htlc_pub: r.my_maker_coin_htlc_pub.to_vec(),
                taker_coin_htlc_pub: r.my_taker_coin_htlc_pub.to_vec(),
            })
        } else {
            NegotiationDataMsg::V2(NegotiationDataV2 {
                started_at: r.data.started_at,
                secret_hash,
                payment_locktime: r.data.taker_payment_lock,
                persistent_pubkey: r.my_maker_coin_htlc_pub.to_vec(),
                maker_coin_swap_contract,
                taker_coin_swap_contract,
            })
        }
    }

    /// CRD ch.39 R39.11.28: before the taker fee is sent, the taker's own payment coin must have a source that
    /// can watch the payment for the maker's spend (the spend watch is the taker's only way to learn the
    /// secret). `Some` is the step's result when it cannot: `StartFailed`, nothing sent. A coin that has
    /// nothing to check answers `Ok` and the swap goes on.
    async fn refuse_if_own_payment_unwatchable(&self) -> Option<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>)> {
        match self.taker_coin.ensure_own_payment_watchable().await {
            Ok(()) => None,
            Err(e) => Some((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::StartFailed(
                ERRL!("!taker_coin.ensure_own_payment_watchable {}", e).into(),
            )])),
        }
    }

    async fn start(&self) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        // do not use self.r().data here as it is not initialized at this step yet
        let stage = FeeApproxStage::StartSwap;

        // ch.51 R63: negotiate the key each coin actually uses. Deriving this
        // before the fee estimates below keeps the dex fee computed from the
        // taker's own key on the taker coin (R56).
        // A shielded coin's key is derived from the swap uuid (CRD ch.39 R39.5.6/R39.5.7) and is not saved
        // with the swap.
        let swap_unique_input = self.uuid.as_bytes();
        let (maker_coin_htlc_key_pair, maker_coin_htlc_privkey) =
            match start_htlc_key_pair(&self.maker_coin, self.node_key_pair.public(), swap_unique_input) {
                Ok(keys) => keys,
                Err(e) => {
                    return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::StartFailed(
                        ERRL!("{}", e).into(),
                    )]))
                },
            };
        let (taker_coin_htlc_key_pair, taker_coin_htlc_privkey) =
            match start_htlc_key_pair(&self.taker_coin, self.node_key_pair.public(), swap_unique_input) {
                Ok(keys) => keys,
                Err(e) => {
                    return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::StartFailed(
                        ERRL!("{}", e).into(),
                    )]))
                },
            };
        let (maker_coin_htlc_pubkey, taker_coin_htlc_pubkey) = match derive_htlc_pubkeys(
            self.node_key_pair.public(),
            &self.maker_coin,
            &maker_coin_htlc_key_pair,
            &self.taker_coin,
            &taker_coin_htlc_key_pair,
        ) {
            Ok(pubkeys) => pubkeys,
            Err(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::StartFailed(
                    ERRL!("{}", e).into(),
                )]))
            },
        };
        let my_taker_coin_htlc_pub = taker_coin_htlc_pubkey.to_vec();
        let dex_fee = compute_dex_fee_with_taker_pubkey(
            self.net_cfg(),
            &self.taker_coin,
            self.maker_coin.ticker(),
            &self.taker_amount,
            &my_taker_coin_htlc_pub,
        );
        let preimage_value = TradePreimageValue::Exact(self.taker_amount.to_decimal());

        let fee_to_send_dex_fee_fut = self
            .taker_coin
            .get_fee_to_send_taker_fee(dex_fee.total_spend_amount().to_decimal(), stage.clone());
        let fee_to_send_dex_fee = match fee_to_send_dex_fee_fut.await {
            Ok(fee) => fee,
            Err(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::StartFailed(
                    ERRL!("!taker_coin.get_fee_to_send_taker_fee {}", e).into(),
                )]))
            },
        };
        let get_sender_trade_fee_fut = self.taker_coin.get_sender_trade_fee(preimage_value, stage.clone());
        let taker_payment_trade_fee = match get_sender_trade_fee_fut.await {
            Ok(fee) => fee,
            Err(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::StartFailed(
                    ERRL!("!taker_coin.get_sender_trade_fee {}", e).into(),
                )]))
            },
        };
        let maker_payment_spend_trade_fee_fut = self.maker_coin.get_receiver_trade_fee(stage.clone());
        let maker_payment_spend_trade_fee = match maker_payment_spend_trade_fee_fut.compat().await {
            Ok(fee) => fee,
            Err(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::StartFailed(
                    ERRL!("!maker_coin.get_receiver_trade_fee {}", e).into(),
                )]))
            },
        };

        let params = TakerSwapPreparedParams {
            dex_fee: dex_fee.total_spend_amount(),
            fee_to_send_dex_fee: fee_to_send_dex_fee.clone(),
            taker_payment_trade_fee: taker_payment_trade_fee.clone(),
            maker_payment_spend_trade_fee: maker_payment_spend_trade_fee.clone(),
            // A legacy swap has no funding and so no premium.
            funding_premium: MmNumber::default(),
        };
        // CRD ch.35, status note of 2026-12-27 after T35.69, item 1: a swap start reads fresh.
        let check_balance_f = check_balance_for_taker_swap(
            &self.ctx,
            &self.taker_coin,
            &self.maker_coin,
            self.taker_amount.clone(),
            Some(&self.uuid),
            Some(params),
            stage,
            ReadMode::Fresh,
        );
        if let Err(e) = check_balance_f.await {
            return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::StartFailed(
                ERRL!("!check_balance_for_taker_swap {}", e).into(),
            )]));
        }

        if let Some(refusal) = self.refuse_if_own_payment_unwatchable().await {
            return Ok(refusal);
        }

        let started_at = now_ms() / 1000;

        let maker_coin_start_block = match self.maker_coin.current_block().compat().await {
            Ok(b) => b,
            Err(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::StartFailed(
                    ERRL!("!maker_coin.current_block {}", e).into(),
                )]))
            },
        };

        let taker_coin_start_block = match self.taker_coin.current_block().compat().await {
            Ok(b) => b,
            Err(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::StartFailed(
                    ERRL!("!taker_coin.current_block {}", e).into(),
                )]))
            },
        };

        let maker_coin_swap_contract_address = self.maker_coin.swap_contract_address();
        let taker_coin_swap_contract_address = self.taker_coin.swap_contract_address();

        let data = TakerSwapData {
            taker_coin: self.taker_coin.ticker().to_owned(),
            maker_coin: self.maker_coin.ticker().to_owned(),
            maker: self.maker.bytes.into(),
            started_at,
            lock_duration: self.payment_locktime,
            maker_amount: self.maker_amount.to_decimal(),
            taker_amount: self.taker_amount.to_decimal(),
            maker_payment_confirmations: self.conf_settings.maker_coin_confs,
            maker_payment_requires_nota: Some(self.conf_settings.maker_coin_nota),
            taker_payment_confirmations: self.conf_settings.taker_coin_confs,
            taker_payment_requires_nota: Some(self.conf_settings.taker_coin_nota),
            taker_payment_lock: started_at + self.payment_locktime,
            my_persistent_pub: self.my_persistent_pub.into(),
            uuid: self.uuid,
            maker_payment_wait: maker_payment_wait(started_at, self.payment_locktime),
            maker_coin_start_block,
            taker_coin_start_block,
            fee_to_send_taker_fee: Some(SavedTradeFee::from(fee_to_send_dex_fee)),
            taker_payment_trade_fee: Some(SavedTradeFee::from(taker_payment_trade_fee)),
            maker_payment_spend_trade_fee: Some(SavedTradeFee::from(maker_payment_spend_trade_fee)),
            maker_coin_swap_contract_address,
            taker_coin_swap_contract_address,
            maker_coin_htlc_privkey,
            maker_coin_htlc_pubkey: Some(maker_coin_htlc_pubkey.into()),
            taker_coin_htlc_privkey,
            taker_coin_htlc_pubkey: Some(taker_coin_htlc_pubkey.into()),
            p2p_privkey: self.p2p_privkey.map(SerializableSecp256k1Keypair::from),
            maker_lock_multiplied: self.lock_multiplied,
        };

        // CRD ch.18 R18.11.85: one debug line at swap start.
        debug!(
            "Swap {} lock choice: maker coin {}, {}",
            id_for_log(&self.uuid),
            self.maker_coin.ticker(),
            lock_choice_name(self.lock_multiplied)
        );

        Ok((Some(TakerSwapCommand::Negotiate), vec![TakerSwapEvent::Started(data)]))
    }

    async fn negotiate(&self) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        const NEGOTIATE_TIMEOUT: u64 = 90;

        let recv_fut = recv_swap_msg(
            self.ctx.clone(),
            |store| store.negotiation.take(),
            &self.uuid,
            NEGOTIATE_TIMEOUT,
        );
        let maker_data = match recv_fut.await {
            Ok(d) => d,
            Err(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::NegotiateFailed(
                    ERRL!("{:?}", e).into(),
                )]))
            },
        };

        debug!("Received maker negotiation data {:?}", maker_data);
        let time_dif = (self.r().data.started_at as i64 - maker_data.started_at() as i64).abs();
        if time_dif > 60 {
            return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::NegotiateFailed(
                ERRL!("Started_at time_dif over 60 {}", time_dif).into(),
            )]));
        }

        let expected_lock_time =
            maker_data.started_at() + self.r().data.lock_duration * MAKER_PAYMENT_LOCKTIME_MULTIPLIER;
        if maker_data.payment_locktime() != expected_lock_time {
            return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::NegotiateFailed(
                ERRL!(
                    "maker_data.payment_locktime {} not equal to expected {}",
                    maker_data.payment_locktime(),
                    expected_lock_time
                )
                .into(),
            )]));
        }

        // CRD ch.51 R99: a maker address a coin does not accept selects the taker's own fallback contract when the
        // coin has one, and the reply below carries it for the maker to judge; without one the swap ends here,
        // with no reply.
        let maker_coin_swap_contract_addr = match self
            .maker_coin
            .negotiate_swap_contract_addr_as_taker(maker_data.maker_coin_swap_contract())
        {
            Ok(addr) => addr,
            Err(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::NegotiateFailed(
                    ERRL!("!maker_coin.negotiate_swap_contract_addr {}", e).into(),
                )]))
            },
        };

        let taker_coin_swap_contract_addr = match self
            .taker_coin
            .negotiate_swap_contract_addr_as_taker(maker_data.taker_coin_swap_contract())
        {
            Ok(addr) => addr,
            Err(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::NegotiateFailed(
                    ERRL!("!taker_coin.negotiate_swap_contract_addr {}", e).into(),
                )]))
            },
        };

        let maker_coin_swap_contract_bytes = maker_coin_swap_contract_addr
            .clone()
            .map_or_else(Vec::new, |bytes| bytes.0);
        let taker_coin_swap_contract_bytes = taker_coin_swap_contract_addr
            .clone()
            .map_or_else(Vec::new, |bytes| bytes.0);
        let my_negotiation_data = self.get_my_negotiation_data(
            maker_data.secret_hash().to_vec(),
            maker_coin_swap_contract_bytes,
            taker_coin_swap_contract_bytes,
        );

        let taker_data = SwapMsg::NegotiationReply(my_negotiation_data);
        debug!("Sending taker negotiation data {:?}", taker_data);
        let send_abort_handle = broadcast_swap_message_every(
            self.ctx.clone(),
            swap_topic(&self.uuid),
            taker_data,
            NEGOTIATE_TIMEOUT as f64 / 6.,
            self.p2p_privkey,
            self.node_key_pair,
        );
        let recv_fut = recv_swap_msg(
            self.ctx.clone(),
            |store| store.negotiated.take(),
            &self.uuid,
            NEGOTIATE_TIMEOUT,
        );
        let negotiated = match recv_fut.await {
            Ok(d) => d,
            Err(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::NegotiateFailed(
                    ERRL!("{:?}", e).into(),
                )]))
            },
        };
        drop(send_abort_handle);

        if !negotiated {
            return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::NegotiateFailed(
                ERRL!("Maker sent negotiated = false").into(),
            )]));
        }

        // Counterparty-supplied fields are narrowed to fixed-width types below,
        // and that conversion indexes the slice unchecked. Refuse a wrong width
        // here (ch.51 R62) so a short field cannot panic this task and a long
        // one cannot be silently truncated.
        for (field, what) in [
            (maker_data.maker_coin_htlc_pub(), "maker_coin_htlc_pub"),
            (maker_data.taker_coin_htlc_pub(), "taker_coin_htlc_pub"),
        ] {
            if let Err(e) = validate_wire_pubkey(field, what) {
                return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::NegotiateFailed(
                    ERRL!("{}", e).into(),
                )]));
            }
        }
        if let Err(e) = validate_wire_field_len(maker_data.secret_hash(), SWAP_WIRE_SECRET_HASH_MIN_LEN, "secret_hash")
        {
            return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::NegotiateFailed(
                ERRL!("{}", e).into(),
            )]));
        }

        // ch.51 R63: each coin checks the key its counterparty will be spending
        // against on that chain — the width is common, what makes a usable key
        // is not.
        for (coin, field, what) in [
            (
                &self.maker_coin,
                maker_data.maker_coin_htlc_pub(),
                "maker_coin_htlc_pub",
            ),
            (
                &self.taker_coin,
                maker_data.taker_coin_htlc_pub(),
                "taker_coin_htlc_pub",
            ),
        ] {
            if let Err(e) = coin.validate_other_pubkey(field) {
                return Ok((Some(TakerSwapCommand::Finish), vec![TakerSwapEvent::NegotiateFailed(
                    ERRL!("!{}.validate_other_pubkey {}: {}", coin.ticker(), what, e).into(),
                )]));
            }
        }

        Ok((Some(TakerSwapCommand::SendTakerFee), vec![TakerSwapEvent::Negotiated(
            MakerNegotiationData {
                maker_payment_locktime: maker_data.payment_locktime(),
                // using default to avoid misuse of this field
                // maker_coin_htlc_pubkey and taker_coin_htlc_pubkey must be used instead
                maker_pubkey: H264Json::default(),
                secret_hash: maker_data.secret_hash().into(),
                maker_coin_swap_contract_addr,
                taker_coin_swap_contract_addr,
                maker_coin_htlc_pubkey: Some(maker_data.maker_coin_htlc_pub().into()),
                taker_coin_htlc_pubkey: Some(maker_data.taker_coin_htlc_pub().into()),
            },
        )]))
    }

    async fn send_taker_fee(&self) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        self.send_taker_fee_following(KEPT_SEND_PACING).await
    }

    /// [`TakerSwap::send_taker_fee`] with the waits of the follow-up of a failed send given, so a test can shorten
    /// them (CRD ch.51 §51.6M R140 to R144).
    ///
    /// A fee send that ended with an error which kept the signed transaction is followed on a coin that has the
    /// read of a kept transaction: the wait of R142 runs not past the fee send deadline of R22. A transaction a
    /// node holds is recorded as `TakerFeeSent` and the swap goes on (R143); otherwise the step ends with
    /// `TakerFeeSendFailed` as before (R144).
    async fn send_taker_fee_following(
        &self,
        follow: KeptSendPacing,
    ) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        let timeout = self.r().data.started_at + self.r().data.lock_duration / 3;
        let now = now_ms() / 1000;
        if now > timeout {
            // Nothing was signed in this run of the step: while the node is stopping it may resume here.
            self.fee_step_resumes.store(true, Ordering::SeqCst);
            return Ok((Some(TakerSwapCommand::Finish), vec![
                TakerSwapEvent::TakerFeeSendFailed(ERRL!("Timeout {} > {}", now, timeout).into()),
            ]));
        }

        // A coin whose swap-evidence reads cannot be agreed now: the swap stops before any fee is sent (maintainer
        // decision of 2026-11-25/26 under CRD ch.51 R100).
        if let Some(not_ready) = crate::mm2::lp_ordermatch::pair_not_ready(&self.maker_coin, &self.taker_coin).await {
            // Nothing was signed in this run of the step: while the node is stopping it may resume here.
            self.fee_step_resumes.store(true, Ordering::SeqCst);
            return Ok((Some(TakerSwapCommand::Finish), vec![
                TakerSwapEvent::TakerFeeSendFailed(
                    ERRL!("{}", crate::mm2::lp_ordermatch::taker_refusal_text(&not_ready)).into(),
                ),
            ]));
        }

        let my_taker_coin_htlc_pub = self.r().my_taker_coin_htlc_pub.to_vec();
        let dex_fee = compute_dex_fee_with_taker_pubkey(
            self.net_cfg(),
            &self.taker_coin,
            &self.r().data.maker_coin,
            &self.taker_amount,
            &my_taker_coin_htlc_pub,
        );

        // CRD ch.51 R14 / ch.08 R15C / ch.16 R7 (issue #11): a `NoFee`
        // descriptor (the taker's taker-coin swap public key equals the
        // active network's burn/waiver key) sends no on-chain transaction.
        // The room of the wallet's chains of unconfirmed transactions for the sends of the swap: the swap stops
        // before any fee is sent when a coin has none; otherwise the places are reserved in the same step
        // (maintainer decisions of 2026-12-14 and 2026-12-15).
        let with_fee = !matches!(dex_fee, DexFee::NoFee);
        let places = super::chain_places::taker_places(
            with_fee,
            super::chain_places::is_qrc20(&self.maker_coin),
            super::chain_places::is_qrc20(&self.taker_coin),
        );
        let legs = [
            super::chain_places::SwapLeg {
                coin: &self.taker_coin,
                places: places.taker_coin,
                amount: (&self.taker_amount + &dex_fee.total_spend_amount()).to_decimal(),
            },
            super::chain_places::SwapLeg {
                coin: &self.maker_coin,
                places: places.maker_coin,
                amount: 0.into(),
            },
        ];
        if let Err(refusal) = super::chain_places::check_swap_room(&self.ctx, Some(self.uuid), &legs).await {
            // No answer of `fee_step_resumes` here, on purpose: while the node is stopping this event is saved and the
            // swap ends. A resumed swap gets its places without a new check, so a swap that was refused must not
            // resume at the fee step. Nothing was spent, so ending it costs nothing.
            return Ok((Some(TakerSwapCommand::Finish), vec![
                TakerSwapEvent::TakerFeeSendFailed(ERRL!("{}", refusal).into()),
            ]));
        }

        if matches!(dex_fee, DexFee::NoFee) {
            return Ok((Some(TakerSwapCommand::WaitForMakerPayment), vec![
                TakerSwapEvent::TakerFeeSent(TransactionIdentifier {
                    tx_hex: Vec::new().into(),
                    tx_hash: Vec::new().into(),
                    chain_refund: None,
                }),
            ]));
        }

        // CRD ch.51 R27: within one swap the taker signs at most one fee transaction. A fee the record already holds is
        // broadcast again and nothing is signed; otherwise a coin that supports it signs, the swap saves the bytes,
        // and only then are they broadcast. A coin on the default sends its fee as before.
        let saved_fee = match load_signed_taker_fee(&self.ctx, self.uuid).await {
            Ok(saved_fee) => saved_fee,
            Err(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![
                    TakerSwapEvent::TakerFeeSendFailed(
                        ERRL!("the saved record could not be read before the fee step: {}", e).into(),
                    ),
                ]));
            },
        };
        let fee_addr = self.net_cfg().dex_fee_addr_raw_pubkey();
        // Every signed fee handed to the record in this step, so that no error text carries one.
        let handed_over = Arc::new(PaMutex::new(Vec::<Vec<u8>>::new()));
        let fee_tx = match saved_fee {
            Some(bytes) => {
                handed_over.lock().push(bytes.clone());
                match self.taker_coin.broadcast_saved_taker_fee(&bytes).await {
                    Some(sent) => sent,
                    None => Err(coins::TransactionErr::Plain(format!(
                        "{} cannot broadcast the saved fee transaction of this swap; no other fee is signed",
                        self.taker_coin.ticker()
                    ))),
                }
            },
            None => {
                let (ctx, uuid, noted) = (self.ctx.clone(), self.uuid, handed_over.clone());
                let save: coins::saved_fee::SaveSignedFee = Arc::new(move |bytes: Vec<u8>| {
                    let ctx = ctx.clone();
                    // The bytes this step handed to its save before these: the only fee the save may replace.
                    let saved_by_this_step = {
                        let mut noted = noted.lock();
                        let before = noted.clone();
                        noted.push(bytes.clone());
                        before
                    };
                    Box::pin(async move { save_signed_taker_fee(&ctx, uuid, bytes, &saved_by_this_step).await })
                });
                match self
                    .taker_coin
                    .send_taker_fee_saved_first(&dex_fee, fee_addr, self.uuid.as_bytes(), save)
                    .await
                {
                    Some(sent) => sent,
                    None => {
                        self.taker_coin
                            .send_taker_fee(&dex_fee, fee_addr, self.uuid.as_bytes())
                            .compat()
                            .await
                    },
                }
            },
        };
        let transaction = match fee_tx {
            Ok(t) => t,
            Err(err) => {
                // CRD ch.51 §51.6M, status note of 2026-12-29, item 3: a refusal of the fee's signatures is named.
                let ticker = self.taker_coin.ticker();
                say_refused_signature(&self.uuid, "taker", ticker, "fee", &err.get_plain_text_format());
                // CRD ch.51 §51.6M R140, R142: a send that kept its transaction is followed on a coin with the read.
                let followed = followed_send(&self.taker_coin, &err);
                let end = wait_if_followed(followed, &self.uuid, "taker", FollowedStep::Fee, Some(timeout), follow);
                match end.await {
                    // R143: the fee a node holds counts as sent.
                    KeptSendEnd::Held(kept) => *kept,
                    // R144: the step ends as before. The text carries a placeholder in place of every signed fee
                    // this step handed to the record (R27a item 2), and it says how the wait ended. The wait of a fee
                    // never ends with the second answer, and a fee is never signed again
                    // ([`FollowedStep::may_sign_again`]).
                    KeptSendEnd::NotHeld(wait_end) | KeptSendEnd::NonceUsed(wait_end) => {
                        // While the node is stopping the failure stays unsaved, and the swap resumes at this step,
                        // only when a second run signs no second fee: the error says the send signed nothing
                        // because the node is stopping, or the record holds a signed fee after the send. The error
                        // value is read before its text is formatted; `handed_over` is not asked, because bytes are
                        // handed to the save also when the save then refuses or fails.
                        let marked = coins::swap_evidence::is_send_stopped_before_signing(&err.get_plain_text_format());
                        // The record is read only when the marker is absent.
                        let record_holds_fee = !marked
                            && matches!(
                                load_signed_taker_fee(&self.ctx, self.uuid).await,
                                Ok(Some(bytes)) if !bytes.is_empty()
                            );
                        self.fee_step_resumes
                            .store(marked || record_holds_fee, Ordering::SeqCst);
                        let text = handed_over
                            .lock()
                            .iter()
                            .fold(err.get_plain_text_format(), |text, bytes| {
                                without_signed_fee(text, bytes)
                            });
                        let text = with_signature_phrase(with_wait_end(ERRL!("{}", text), wait_end), ticker);
                        return Ok((Some(TakerSwapCommand::Finish), vec![
                            TakerSwapEvent::TakerFeeSendFailed(text.into()),
                        ]));
                    },
                }
            },
        };

        let tx_hash = transaction.tx_hash();
        log!({"Taker fee tx hash {:02x}", tx_hash});
        let tx_ident = TransactionIdentifier {
            tx_hex: transaction.tx_hex().into(),
            tx_hash,
            chain_refund: None,
        };

        Ok((Some(TakerSwapCommand::WaitForMakerPayment), vec![
            TakerSwapEvent::TakerFeeSent(tx_ident),
        ]))
    }

    async fn wait_for_maker_payment(&self) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        const MAKER_PAYMENT_WAIT_TIMEOUT: u64 = 600;
        let tx_hex = self.r().taker_fee.as_ref().unwrap().tx_hex.0.clone();
        let msg = SwapMsg::TakerFee(tx_hex);
        let abort_send_handle = broadcast_swap_message_every(
            self.ctx.clone(),
            swap_topic(&self.uuid),
            msg,
            MAKER_PAYMENT_WAIT_TIMEOUT as f64 / 6.,
            self.p2p_privkey,
            self.node_key_pair,
        );

        let recv_fut = recv_swap_msg(
            self.ctx.clone(),
            |store| store.maker_payment.take(),
            &self.uuid,
            MAKER_PAYMENT_WAIT_TIMEOUT,
        );
        let payload = match recv_fut.await {
            Ok(p) => p,
            Err(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![
                    TakerSwapEvent::MakerPaymentValidateFailed(
                        ERRL!("Error waiting for 'maker-payment' data: {}", e).into(),
                    ),
                ]))
            },
        };
        drop(abort_send_handle);
        let maker_payment = match self.maker_coin.tx_enum_from_bytes(&payload) {
            Ok(p) => p,
            Err(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![
                    TakerSwapEvent::MakerPaymentValidateFailed(
                        ERRL!("Error parsing the 'maker-payment': {}", e).into(),
                    ),
                ]))
            },
        };

        let tx_hash = maker_payment.tx_hash();
        log!({"Got maker payment {:02x}", tx_hash});
        let tx_ident = TransactionIdentifier {
            tx_hex: maker_payment.tx_hex().into(),
            tx_hash,
            chain_refund: None,
        };

        Ok((Some(TakerSwapCommand::ValidateMakerPayment), vec![
            TakerSwapEvent::MakerPaymentReceived(tx_ident),
            TakerSwapEvent::MakerPaymentWaitConfirmStarted,
        ]))
    }

    async fn validate_maker_payment(&self) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        self.validate_maker_payment_paced(WAIT_CONFIRM_INTERVAL as f64).await
    }

    /// [`TakerSwap::validate_maker_payment`] with the wait between two repeated payment checks given, so a test
    /// can shorten it (CRD ch.51 §51.6G R100 item 3).
    async fn validate_maker_payment_paced(
        &self,
        recheck_secs: f64,
    ) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        log!({ "Before wait confirm" });
        let confirmations = self.r().data.maker_payment_confirmations;
        let f = self.maker_coin.wait_for_confirmations(
            &self.r().maker_payment.clone().unwrap().tx_hex,
            confirmations,
            self.r().data.maker_payment_requires_nota.unwrap_or(false),
            self.r().data.maker_payment_wait,
            WAIT_CONFIRM_INTERVAL,
        );
        if let Err(err) = f.compat().await {
            return Ok((Some(TakerSwapCommand::Finish), vec![
                TakerSwapEvent::MakerPaymentWaitConfirmFailed(
                    ERRL!("!wait for maker payment confirmations: {}", err).into(),
                ),
            ]));
        }
        log!({ "After wait confirm" });

        let validate_input = ValidatePaymentInput {
            payment_tx: self.r().maker_payment.clone().unwrap().tx_hex.0,
            time_lock: self.maker_payment_lock.load(Ordering::Relaxed) as u32,
            taker_pub: self.r().my_maker_coin_htlc_pub.to_vec(),
            maker_pub: self.r().other_maker_coin_htlc_pub.to_vec(),
            secret_hash: self.r().secret_hash.0.to_vec(),
            amount: self.maker_amount.to_decimal(),
            swap_contract_address: self.r().data.maker_coin_swap_contract_address.clone(),
            try_spv_proof_until: self.r().data.maker_payment_wait,
            confirmations,
        };
        // CRD ch.18 R18.11.84: exactly the base lock, or at least the multiplied one when the saved choice says so.
        let maker_lock = self.maker_payment_block_lock_asked();
        // CRD ch.51 §51.6G R100 item 3: a payment check that rests on an undetermined read is repeated until the
        // step's own deadline.
        let maker_payment_wait = self.r().data.maker_payment_wait;
        let validated = retry_while_undetermined(
            &self.uuid,
            self.maker_coin.ticker(),
            Read::MakerPaymentCheck,
            recheck_secs,
            maker_payment_wait,
            || {
                self.maker_coin
                    .validate_maker_payment_with_block_lock(validate_input.clone(), maker_lock)
                    .compat()
            },
        )
        .await;

        if let Err(e) = validated {
            return Ok((Some(TakerSwapCommand::Finish), vec![
                TakerSwapEvent::MakerPaymentValidateFailed(ERRL!("!validate maker payment: {}", e).into()),
            ]));
        }

        Ok((Some(TakerSwapCommand::SendTakerPayment), vec![
            TakerSwapEvent::MakerPaymentValidatedAndConfirmed,
        ]))
    }

    async fn send_taker_payment(&self) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        self.send_taker_payment_paced(RESUMED_PAYMENT_PACING).await
    }

    /// One run of the already-sent question for the taker payment (CRD ch.39 R39.11.18).
    async fn ask_taker_payment_sent(&self) -> Result<Option<coins::TransactionEnum>, String> {
        let f = self.taker_coin.check_if_my_payment_sent_for_amount(
            self.r().data.taker_payment_lock as u32,
            &*self.r().my_taker_coin_htlc_pub,
            self.r().other_taker_coin_htlc_pub.as_slice(),
            &self.r().secret_hash.0,
            self.r().data.taker_coin_start_block,
            &self.r().data.taker_coin_swap_contract_address,
            &self.taker_amount.to_decimal(),
        );
        f.compat().await
    }

    /// The taker payment on a coin that saves it before the broadcast (`payment_retry.rs`).
    fn saved_taker_payment(&self) -> SavedPayment<'_> {
        let r = self.r();
        SavedPayment {
            ctx: &self.ctx,
            uuid: self.uuid,
            role: PaymentRole::Taker,
            coin: &self.taker_coin,
            payment: SwapPaymentArgs {
                time_lock: r.data.taker_payment_lock as u32,
                my_pub: r.my_taker_coin_htlc_pub.to_vec(),
                other_pub: r.other_taker_coin_htlc_pub.to_vec(),
                secret_hash: r.secret_hash.0.clone(),
                amount: self.taker_amount.to_decimal(),
                swap_contract_address: r.data.taker_coin_swap_contract_address.clone(),
                search_from_block: r.data.taker_coin_start_block,
            },
            copy_before_broadcast: None,
        }
    }

    /// ch.51 R17/R29: the send deadline applies only when no payment of ours is on chain yet, and it is the stored
    /// maker-payment wait deadline. The text of the payment-failed event when it has passed at `now`.
    fn taker_payment_deadline_passed(&self, now: u64) -> Option<String> {
        let timeout = self.r().data.maker_payment_wait;
        (now > timeout).then(|| ERRL!("Timeout {} > {}", now, timeout))
    }

    /// What follows a taker payment send that ended with the error `err` (CRD ch.51, status note of 2026-11-28
    /// after R29). Returns the payment the chain holds, which the swap adopts, or the text of the payment-failed
    /// event.
    ///
    /// An error that kept no signed transaction, and a coin without a read for such a send, end the step with the
    /// send's error at once. Otherwise the payment is possibly sent: no new payment is signed, and the coin's read
    /// is asked until it finds the payment, answers "not sent" twice in a row, or the refund deadline passes.
    ///
    /// While the read answers that no node returns the kept transaction and its nonce is unused, the transaction
    /// is broadcast again, not later than the deadline of the taker payment send; a re-broadcast that a node took
    /// counts as the payment sent. A send that every asked node refused is not broadcast again, and that answer
    /// of the read is "not sent" for it.
    async fn taker_payment_after_failed_send(
        &self,
        err: &coins::TransactionErr,
        pacing: ResumedPaymentPacing,
    ) -> Result<coins::TransactionEnum, String> {
        let send_error = err.get_plain_text_format();
        let Some(failed_tx) = err.get_tx() else {
            return Err(send_error);
        };
        let lock = self.r().data.taker_payment_lock as u32;
        let secret_hash = self.r().secret_hash.0.clone();
        let start_block = self.r().data.taker_coin_start_block;
        let swap_contract = self.r().data.taker_coin_swap_contract_address.clone();
        let read = || {
            self.taker_coin.check_if_my_payment_sent_after_failed_send(
                &failed_tx,
                lock,
                &secret_hash,
                start_block,
                &swap_contract,
            )
        };
        let Some(first_read) = read() else {
            return Err(send_error);
        };
        let mut first_read = Some(first_read);
        let ticker = self.taker_coin.ticker();
        let cap_until = self.wait_refund_until();
        let wait = FailedSendWait {
            kind: err.failed_broadcast_kind(),
            // The deadline that a new send of the taker payment has.
            rebroadcast_until: self.r().data.maker_payment_wait,
            // The roles differ here. The maker's wait ends after a number of asks past its bound, because its
            // payment is not needed once the taker has ended the swap. The taker's wait does not end that way: the
            // maker payment is already on chain, and the taker payment decides whether this swap goes on. It ends
            // with the payment found, with "not sent" twice in a row, or at the refund deadline.
            ends_after_asks: None,
            cap_ends_fast_phase: false,
            claim_or_refund: false,
        };
        let answer = ask_after_failed_send(
            &self.uuid,
            FailedSendStep::payment("taker"),
            ticker,
            pacing,
            cap_until,
            wait,
            &failed_tx,
            || {
                let asked = first_read.take().or_else(&read);
                async move {
                    match asked {
                        Some(asked) => asked.compat().await,
                        None => ERR!("the coin has no read for a payment whose send ended with an error"),
                    }
                }
            },
            || {
                self.taker_coin
                    .rebroadcast_payment_after_failed_send(&failed_tx, lock, &secret_hash, &swap_contract)
            },
        )
        .await;
        match answer {
            ResumedPaymentAnswer::Found(tx) => Ok(*tx),
            ResumedPaymentAnswer::NotSent | ResumedPaymentAnswer::NotSentAfterBound => Err(send_error),
            // Neither is an answer to this question for the taker: `Failed` belongs to another question, and the
            // wait above has no number of asks that ends it. Were one given, the payment would not be known to be
            // absent, so it reads as undetermined.
            ResumedPaymentAnswer::UndeterminedAtCap(e) | ResumedPaymentAnswer::Failed(e) => {
                Err(failed_send_undetermined_at_cap_text("taker", ticker, &e))
            },
            // The second one is an end of the wait of a claim or a refund; a payment that this wait follows is never
            // signed again (a coin with such a wait does not save its payment first, see `payment_retry.rs`).
            ResumedPaymentAnswer::NoNodeTookIt | ResumedPaymentAnswer::NonceTaken => Err(
                failed_send_undetermined_at_cap_text("taker", ticker, coins::swap_evidence::FAILED_SEND_NONCE_UNUSED),
            ),
        }
    }

    /// [`TakerSwap::send_taker_payment`] with the waits of a swap resumed at this step given, so a test can
    /// shorten them (CRD ch.39 §39.11.5A).
    async fn send_taker_payment_paced(
        &self,
        pacing: ResumedPaymentPacing,
    ) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        // CRD ch.39 R39.11.27: a shielded coin's payment in a swap this process started has nothing to find.
        let skip_already_sent = super::skips_already_sent_question(
            &self.taker_coin,
            &self.uuid,
            "taker",
            self.started_in_this_process.load(Ordering::Relaxed),
            self.r().taker_payment.is_some(),
        );
        let already_sent = if skip_already_sent {
            Ok(None)
        } else {
            // CRD ch.39 §39.11.5A: a swap resumed at this step may have sent its payment before the stop, so an
            // undetermined answer is asked again and never read as "not sent". CRD ch.51, status note of
            // 2026-11-28 after R29: any other swap does the same for an answer the coin marks as undetermined.
            let question = if self.resumed_at_payment_step.load(Ordering::Relaxed) {
                PaymentQuestion::Resumed
            } else {
                PaymentQuestion::NotResumed
            };
            let ticker = self.taker_coin.ticker();
            let cap_until = self.wait_refund_until();
            let answer = ask_already_sent_resumed(&self.uuid, "taker", ticker, question, pacing, cap_until, || {
                self.ask_taker_payment_sent()
            })
            .await;
            match answer {
                ResumedPaymentAnswer::Found(tx) => Ok(Some(*tx)),
                ResumedPaymentAnswer::NotSent => Ok(None),
                ResumedPaymentAnswer::NotSentAfterBound => {
                    return Ok((Some(TakerSwapCommand::Finish), vec![
                        TakerSwapEvent::TakerPaymentTransactionFailed(
                            self.saved_taker_payment()
                                .failed_without_send(ERRL!("{}", not_sent_after_bound_text("taker", ticker)))
                                .await,
                        ),
                    ]))
                },
                ResumedPaymentAnswer::UndeterminedAtCap(e) => {
                    return Ok((Some(TakerSwapCommand::Finish), vec![
                        TakerSwapEvent::TakerPaymentTransactionFailed(
                            self.saved_taker_payment()
                                .failed_without_send(ERRL!(
                                    "{}",
                                    undetermined_at_cap_text("taker", ticker, question, &e)
                                ))
                                .await,
                        ),
                    ]))
                },
                ResumedPaymentAnswer::Failed(e) => Err(e),
                // Only the wait after a failed send gives these answers; were one given here, nothing is sent.
                ResumedPaymentAnswer::NoNodeTookIt | ResumedPaymentAnswer::NonceTaken => Err(ERRL!(
                    "the already-sent check gave an answer of the wait after a failed send"
                )),
            }
        };
        let transaction = match already_sent {
            Ok(res) => match res {
                Some(tx) => tx,
                // The coin saves its payment before the broadcast: a payment that was refused, or that the record
                // holds from before a restart, is sent again after each new block.
                None if self.taker_coin.saves_payment_before_broadcast() => {
                    let mut saved_payment = self.saved_taker_payment();
                    // CRD ch.09 §9.10B B10: each saved version gets a copy of the watcher payload before its broadcast.
                    saved_payment.copy_before_broadcast = self.watcher_copy_before_broadcast();
                    let sent = saved_payment
                        .pay(
                            |now| self.taker_payment_deadline_passed(now),
                            || self.ask_taker_payment_sent(),
                        )
                        .await;
                    match sent {
                        Ok(tx) => tx,
                        Err(error) => {
                            return Ok((Some(TakerSwapCommand::Finish), vec![
                                TakerSwapEvent::TakerPaymentTransactionFailed(error),
                            ]))
                        },
                    }
                },
                None => {
                    if let Some(text) = self.taker_payment_deadline_passed(now_ms() / 1000) {
                        return Ok((Some(TakerSwapCommand::Finish), vec![
                            TakerSwapEvent::TakerPaymentTransactionFailed(text.into()),
                        ]));
                    }

                    // CRD ch.18 R18.11.83: the taker payment carries the base block lock under either choice.
                    let block_lock = taker_payment_block_lock(self.r().data.lock_duration);
                    let payment_fut = self.taker_coin.send_taker_payment_with_block_lock(
                        block_lock,
                        self.r().data.taker_payment_lock as u32,
                        &*self.r().my_taker_coin_htlc_pub,
                        &*self.r().other_taker_coin_htlc_pub,
                        &self.r().secret_hash.0,
                        self.taker_amount.to_decimal(),
                        &self.r().data.taker_coin_swap_contract_address,
                    );

                    match payment_fut.compat().await {
                        Ok(t) => t,
                        Err(err) => {
                            // CRD ch.51 §51.6M, status note of 2026-12-29, item 3: a refusal of the payment's
                            // signatures is named.
                            let ticker = self.taker_coin.ticker();
                            say_refused_signature(&self.uuid, "taker", ticker, "payment", &err.get_plain_text_format());
                            match self.taker_payment_after_failed_send(&err, pacing).await {
                                Ok(found) => found,
                                Err(text) => {
                                    // CRD ch.51, status note of 2026-12-14 after R50A: the event that ends the wait
                                    // after a failed send holds the transaction that the error of the send kept.
                                    return Ok((Some(TakerSwapCommand::Finish), vec![
                                        TakerSwapEvent::TakerPaymentTransactionFailed(SwapError::of_failed_send(
                                            with_signature_phrase(ERRL!("{}", text), ticker),
                                            err.get_tx().as_ref(),
                                        )),
                                    ]));
                                },
                            }
                        },
                    }
                },
            },
            Err(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![
                    TakerSwapEvent::TakerPaymentTransactionFailed(
                        self.saved_taker_payment().failed_without_send(ERRL!("{}", e)).await,
                    ),
                ]))
            },
        };

        let tx_hash = transaction.tx_hash();
        log!({"Taker payment tx hash {:02x}", tx_hash });
        let tx_ident = TransactionIdentifier {
            tx_hex: transaction.tx_hex().into(),
            tx_hash,
            chain_refund: None,
        };

        let mut events = vec![TakerSwapEvent::TakerPaymentSent(tx_ident)];
        // CRD ch.09 §9.10A item 18.1, §9.10B B11: the payload of this payment is published once, and its templates are
        // recorded right after the payment.
        if let Some(data) = self.publish_watcher_payload_of(&transaction).await {
            events.push(TakerSwapEvent::WatcherMessageSent(Some(data)));
        }
        Ok((Some(TakerSwapCommand::WaitForTakerPaymentSpend), events))
    }

    /// Whether both coins of the swap opt in to watchers (CRD ch.09 R16).
    fn watcher_coins_opt_in(&self) -> bool {
        watcher_coin_opts_in(&self.maker_coin) && watcher_coin_opts_in(&self.taker_coin)
    }

    /// Whether this swap publishes a watcher payload: `use_watchers` is on and both coins opt in (CRD ch.09 R16, R22,
    /// §9.10B B4). Otherwise the taker builds no template, publishes nothing and records no `WatcherMessageSent`.
    fn publishes_watcher_payload(&self) -> bool { use_watchers(&self.ctx) && self.watcher_coins_opt_in() }

    /// What the watcher payloads of this swap are made of, as the swap holds it now.
    fn watcher_payload_source(&self) -> WatcherPayloadSource {
        let r = self.r();
        WatcherPayloadSource {
            ctx: self.ctx.clone(),
            maker_coin: self.maker_coin.clone(),
            taker_coin: self.taker_coin.clone(),
            swap_id: self.uuid,
            secret_hash: r.secret_hash.0.clone(),
            started_at: r.data.started_at,
            lock_duration: r.data.lock_duration,
            maker_lock: self.maker_payment_lock.load(Ordering::Relaxed),
            taker_lock: r.data.taker_payment_lock,
            fee_id: r.taker_fee.as_ref().map(|fee| fee.tx_hash.0.clone()),
            maker_payment: r.maker_payment.clone(),
            taker_coin_start_block: r.data.taker_coin_start_block,
            taker_payment_confirmations: r.data.taker_payment_confirmations,
            taker_payment_requires_nota: r.data.taker_payment_requires_nota,
            maker_coin_start_block: r.data.maker_coin_start_block,
            maker_maker_coin_pub: r.other_maker_coin_htlc_pub.to_vec(),
            maker_taker_coin_pub: r.other_taker_coin_htlc_pub.to_vec(),
            my_maker_coin_key_pair: r.my_maker_coin_htlc_keypair,
            my_taker_coin_key_pair: r.my_taker_coin_htlc_keypair,
            run: self.watcher_runs.clone(),
        }
    }

    /// The copy of the watcher payload published before each broadcast of a saved version of the taker payment (CRD
    /// ch.09 §9.10B B10, plan D2 (c)), when this swap publishes one.
    fn watcher_copy_before_broadcast(&self) -> Option<CopyBeforeBroadcast> {
        if !self.publishes_watcher_payload() {
            return None;
        }
        let source = self.watcher_payload_source();
        Some(CopyBeforeBroadcast {
            publish: Arc::new(move |bytes: Vec<u8>| {
                let source = source.clone();
                Box::pin(async move {
                    if let Some(payload) = source.payload_of(&bytes).await {
                        source.publish(&payload.data);
                    }
                })
            }),
            bound_secs: WATCHER_COPY_BOUND_SECS,
        })
    }

    /// The copy of the watcher payload published once the payment step has its payment (CRD ch.09 §9.10A item 18.1,
    /// §9.10B B11): the data of the `WatcherMessageSent` that follows `TakerPaymentSent`, or `None` when this swap
    /// publishes no payload or the payload could not be built.
    async fn publish_watcher_payload_of(&self, payment: &coins::TransactionEnum) -> Option<WatcherMessageData> {
        if !self.publishes_watcher_payload() {
            return None;
        }
        let source = self.watcher_payload_source();
        let payload = source.payload_of(&payment.tx_hex()).await?;
        source.publish(&payload.data);
        Some(payload.recorded)
    }

    /// The publication of the watcher payload while the swap waits for the spend of its payment (CRD ch.09 §9.10B
    /// B10, plan D1, D2): the payload is made from the recorded templates and identifiers, never built. It is
    /// published at once when this run resumed in this step, and then every `repeat_secs`, until the returned handle
    /// is dropped. Nothing is published when this swap publishes no payload, or when the record holds no
    /// `WatcherMessageSent`, the event without data, or a `null` slot.
    fn publish_recorded_watcher_payload(&self, repeat_secs: f64) -> Option<AbortOnDropHandle> {
        if !self.publishes_watcher_payload() {
            return None;
        }
        let (claim, refund, payment_id) = {
            let r = self.r();
            let Some(Some(WatcherMessageData {
                claim: Some(claim),
                refund: Some(refund),
            })) = &r.watcher_message
            else {
                return None;
            };
            (
                claim.clone(),
                refund.clone(),
                r.taker_payment.as_ref()?.tx_hash.0.clone(),
            )
        };
        let source = self.watcher_payload_source();
        let data = source.recorded_payload(claim, refund, payment_id)?;
        if self.resumed_at_spend_wait.load(Ordering::Relaxed) {
            source.publish(&data);
        }
        Some(source.publish_every(data, repeat_secs))
    }

    /// The look at a watcher's action before the swap resumes at `command` (CRD ch.09 §9.10A item 7.2, §9.10B B11,
    /// plan D9 (b)): the resumed command and the events to save before it runs. It runs when the record holds
    /// `WatcherMessageSent` and both coins opt in, at any time after the swap start. Its events are returned together
    /// and only when the whole look ends without a case where item 7.2 fails the load; such a case logs one WARN line,
    /// a read that fails or is undetermined one DEBUG line, and the swap resumes as recorded with no event. Each read
    /// is bounded by `bound_secs`.
    async fn look_for_watcher_action(
        &self,
        command: TakerSwapCommand,
        bound_secs: f64,
    ) -> (TakerSwapCommand, Vec<TakerSwapEvent>) {
        if self.r().watcher_message.is_none() || !self.watcher_coins_opt_in() {
            return (command, Vec::new());
        }
        let found = match command {
            TakerSwapCommand::WaitForTakerPaymentSpend => self.look_at_start_in_spend_wait(bound_secs).await,
            TakerSwapCommand::SpendMakerPayment => match self.look_at_maker_payment_at_start(bound_secs).await {
                Ok(MakerPaymentAtStart::ClaimedForTaker(claim)) => {
                    Ok(Some((TakerSwapCommand::ConfirmMakerPaymentSpend, vec![
                        TakerSwapEvent::MakerPaymentSpentByWatcher(claim),
                    ])))
                },
                Ok(MakerPaymentAtStart::NotClaimed) => Ok(None),
                Err(end) => Err(end),
            },
            TakerSwapCommand::RefundTakerPayment => self.look_at_start_in_refund_stages(bound_secs).await,
            _ => Ok(None),
        };
        match found {
            Ok(Some((next, events))) => (next, events),
            Ok(None) => (command, Vec::new()),
            Err(WatcherLookEnd::Fails(reason)) => {
                let reason = self.without_payment_bytes(reason);
                watcher_line(
                    Level::Warn,
                    format!(
                        "Swap {}: the look for a watcher's action at start-up found {}; the swap resumes as recorded",
                        id_for_log(&self.uuid),
                        reason
                    ),
                );
                (command, Vec::new())
            },
            Err(WatcherLookEnd::Undetermined(reason)) => {
                let reason = self.without_payment_bytes(reason);
                watcher_line(
                    Level::Debug,
                    format!(
                        "Swap {}: the look for a watcher's action at start-up decided nothing: {}; the swap resumes \
                         as recorded",
                        id_for_log(&self.uuid),
                        reason
                    ),
                );
                (command, Vec::new())
            },
        }
    }

    /// `reason`, a reason of the look at start-up that can hold a coin's search error text, without the signed bytes
    /// of the taker payment and of the maker payment, the payments the look searches (as the WARN line of the payload
    /// builder).
    fn without_payment_bytes(&self, reason: String) -> String {
        let r = self.r();
        let reason = match &r.taker_payment {
            Some(payment) => without_signed_bytes(reason, &payment.tx_hex.0, "<taker payment transaction>"),
            None => reason,
        };
        match &r.maker_payment {
            Some(payment) => without_signed_bytes(reason, &payment.tx_hex.0, "<maker payment transaction>"),
            None => reason,
        }
    }

    /// The bounded search for a spend of the taker payment that the look at start-up makes.
    async fn taker_payment_spend_at_start(&self, bound_secs: f64) -> Result<Option<FoundSwapTxSpend>, WatcherLookEnd> {
        match Box::pin(self.own_payment_spend()).timeout_secs(bound_secs).await {
            Ok(Ok(found)) => Ok(found),
            Ok(Err(e)) => Err(WatcherLookEnd::Undetermined(format!(
                "the search for a spend of the taker payment failed: {e}"
            ))),
            Err(_) => Err(WatcherLookEnd::Undetermined(
                "the search for a spend of the taker payment did not finish".to_owned(),
            )),
        }
    }

    /// A refund of the taker payment found by the look at start-up: `TakerPaymentRefundedByWatcher` when its output 0
    /// pays as the recorded refund template does, and the finish; otherwise item 7.2 fails the load.
    fn refund_found_at_start(
        &self,
        refund: &coins::TransactionEnum,
    ) -> Result<Option<(TakerSwapCommand, Vec<TakerSwapEvent>)>, WatcherLookEnd> {
        let template = self.recorded_watcher_template(WatcherTemplate::Refund);
        if pays_as_template(&self.taker_coin, template.as_deref(), refund)? {
            Ok(Some((TakerSwapCommand::Finish, vec![
                TakerSwapEvent::TakerPaymentRefundedByWatcher(identifier(refund)),
            ])))
        } else {
            Err(WatcherLookEnd::Fails(
                "a refund of the taker payment whose output 0 does not pay as the recorded refund template".to_owned(),
            ))
        }
    }

    /// The look at start-up in the wait for the spend of the taker payment.
    async fn look_at_start_in_spend_wait(
        &self,
        bound_secs: f64,
    ) -> Result<Option<(TakerSwapCommand, Vec<TakerSwapEvent>)>, WatcherLookEnd> {
        match self.taker_payment_spend_at_start(bound_secs).await? {
            None => Ok(None),
            Some(FoundSwapTxSpend::RefundedWithoutTx) => Err(WatcherLookEnd::Undetermined(
                "the taker payment is shown refunded without its transaction".to_owned(),
            )),
            Some(FoundSwapTxSpend::Refunded(refund)) => self.refund_found_at_start(&refund),
            Some(FoundSwapTxSpend::Spent(claim)) => {
                let secret_hash = self.r().secret_hash.0.clone();
                let secret = match spend_secret(&self.taker_coin, &secret_hash, &claim.tx_hex()).await {
                    Ok(secret) => secret,
                    Err(e) if is_undetermined(&e) => {
                        return Err(WatcherLookEnd::Undetermined(format!(
                            "the secret of the claim of the taker payment could not be read: {e}"
                        )))
                    },
                    Err(e) => {
                        return Err(WatcherLookEnd::Fails(format!(
                            "a claim of the taker payment without the swap's secret: {e}"
                        )))
                    },
                };
                let spent = TakerSwapEvent::TakerPaymentSpent(TakerPaymentSpentData {
                    transaction: identifier(&claim),
                    secret: H256Json::from(secret.as_slice()),
                });
                match self.look_at_maker_payment_at_start(bound_secs).await? {
                    MakerPaymentAtStart::ClaimedForTaker(maker_claim) => {
                        Ok(Some((TakerSwapCommand::ConfirmMakerPaymentSpend, vec![
                            spent,
                            TakerSwapEvent::MakerPaymentSpentByWatcher(maker_claim),
                        ])))
                    },
                    MakerPaymentAtStart::NotClaimed => Ok(Some((TakerSwapCommand::SpendMakerPayment, vec![spent]))),
                }
            },
        }
    }

    /// The look at start-up at the maker payment: a claim that carries the swap's secret and pays as the recorded claim
    /// template does, or a determined "not claimed". A refunded maker payment, or a claim that pays otherwise, fails
    /// the load (item 7.2).
    async fn look_at_maker_payment_at_start(&self, bound_secs: f64) -> Result<MakerPaymentAtStart, WatcherLookEnd> {
        match self.look_at_claimed_payment(bound_secs).await {
            ClaimLook::Spent(claim) => {
                let template = self.recorded_watcher_template(WatcherTemplate::Claim);
                if pays_as_template(&self.maker_coin, template.as_deref(), &claim)? {
                    Ok(MakerPaymentAtStart::ClaimedForTaker(identifier(&claim)))
                } else {
                    Err(WatcherLookEnd::Fails(
                        "a claim of the maker payment whose output 0 does not pay as the recorded claim template"
                            .to_owned(),
                    ))
                }
            },
            ClaimLook::Refunded(_) => Err(WatcherLookEnd::Fails("the maker payment refunded".to_owned())),
            ClaimLook::Nothing => Ok(MakerPaymentAtStart::NotClaimed),
            ClaimLook::Undetermined(e) => Err(WatcherLookEnd::Undetermined(format!(
                "the look at the maker payment decided nothing: {e}"
            ))),
        }
    }

    /// The look at start-up in the refund stages.
    async fn look_at_start_in_refund_stages(
        &self,
        bound_secs: f64,
    ) -> Result<Option<(TakerSwapCommand, Vec<TakerSwapEvent>)>, WatcherLookEnd> {
        match self.taker_payment_spend_at_start(bound_secs).await? {
            None => Ok(None),
            Some(FoundSwapTxSpend::RefundedWithoutTx) => Err(WatcherLookEnd::Undetermined(
                "the taker payment is shown refunded without its transaction".to_owned(),
            )),
            Some(FoundSwapTxSpend::Refunded(refund)) => self.refund_found_at_start(&refund),
            // A claim the record already holds as `TakerPaymentSpent` (the refund stages after a failed claim of the
            // maker payment, CRD ch.51 R132) is known, not a fail case; compared by its identifier.
            Some(FoundSwapTxSpend::Spent(claim)) if self.is_recorded_taker_payment_claim(&claim) => {
                watcher_line(
                    Level::Debug,
                    format!(
                        "Swap {}: the look for a watcher's action at start-up found the recorded claim of the taker \
                         payment; the swap resumes as recorded",
                        id_for_log(&self.uuid)
                    ),
                );
                Ok(None)
            },
            Some(FoundSwapTxSpend::Spent(_)) => Err(WatcherLookEnd::Fails(
                "a claim of the taker payment in the refund stages that the record does not hold".to_owned(),
            )),
        }
    }

    /// Whether `claim`, a claim of the taker payment, has the identifier of the recorded `TakerPaymentSpent`.
    fn is_recorded_taker_payment_claim(&self, claim: &coins::TransactionEnum) -> bool {
        match &self.r().taker_payment_spend {
            Some(recorded) => !recorded.tx_hash.0.is_empty() && recorded.tx_hash == claim.tx_hash(),
            None => false,
        }
    }

    /// The recorded template `template` (`WatcherMessageSent` data), if the record holds it.
    fn recorded_watcher_template(&self, template: WatcherTemplate) -> Option<Vec<u8>> {
        let r = self.r();
        let data = r.watcher_message.as_ref()?.as_ref()?;
        match template {
            WatcherTemplate::Claim => data.claim.clone(),
            WatcherTemplate::Refund => data.refund.clone(),
        }
    }

    /// Whether `refund`, a refund of the taker payment found while the swap runs, is the recorded refund template that
    /// a watcher broadcast (CRD ch.09 §9.10B B11, plan D9): its output 0 pays as the template does and its identifier
    /// is the template's.
    fn is_watchers_refund(&self, refund: &coins::TransactionEnum) -> bool {
        let Some(template) = self.recorded_watcher_template(WatcherTemplate::Refund) else {
            return false;
        };
        let Ok(template_tx) = self.taker_coin.tx_enum_from_bytes(&template) else {
            return false;
        };
        template_tx.tx_hash() == refund.tx_hash()
            && matches!(pays_as_template(&self.taker_coin, Some(&template), refund), Ok(true))
    }

    async fn wait_for_taker_payment_spend(&self) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        self.wait_for_taker_payment_spend_paced(SPEND_SEARCH_RESTART_SECS).await
    }

    /// `STAGE-AWAIT-TAKER-PAYMENT-SPEND` (CRD ch.51 R30). The wait for the taker payment's own confirmations runs
    /// beside R30's search for the maker's spend of that payment (0.6.0 parity item A-1c, option 2). A spend found
    /// ends the wait at once. The end of the wait, a failed one included, leaves the search running alone until
    /// the taker payment locktime, so a failed wait no longer leads into the refund chain. A search that ends with
    /// an error before the locktime starts again after `restart_secs`, whether the wait still runs or has ended;
    /// at or after the locktime R30's exit applies.
    async fn wait_for_taker_payment_spend_paced(
        &self,
        restart_secs: f64,
    ) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        self.wait_for_taker_payment_spend_repeating(restart_secs, TAKER_WATCHER_REPEAT_SECS)
            .await
    }

    /// [`Self::wait_for_taker_payment_spend_paced`], publishing the recorded watcher payload every
    /// `watcher_repeat_secs` while the wait runs (CRD ch.09 §9.10B B10). The publication ends on every exit.
    async fn wait_for_taker_payment_spend_repeating(
        &self,
        restart_secs: f64,
        watcher_repeat_secs: f64,
    ) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        let tx_hex = self.r().taker_payment.as_ref().unwrap().tx_hex.0.clone();
        let msg = SwapMsg::TakerPayment(tx_hex.clone());
        let send_abort_handle = broadcast_swap_message_every(
            self.ctx.clone(),
            swap_topic(&self.uuid),
            msg,
            600.,
            self.p2p_privkey,
            self.node_key_pair,
        );

        // CRD ch.09 §9.10B B10: the recorded watcher payload, published while the wait runs.
        let watcher_publication = self.publish_recorded_watcher_payload(watcher_repeat_secs);

        let (confirmations, requires_nota, confirm_until, taker_payment_lock, from_block, swap_contract_address) = {
            let r = self.r();
            (
                r.data.taker_payment_confirmations,
                r.data.taker_payment_requires_nota.unwrap_or(false),
                r.data.started_at + (r.data.lock_duration * 4) / 5,
                r.data.taker_payment_lock,
                r.data.taker_coin_start_block,
                r.data.taker_coin_swap_contract_address.clone(),
            )
        };
        let ticker = self.taker_coin.ticker().to_owned();
        let note_wait_end = |end: Result<(), String>| {
            if let Err(e) = end {
                // The coin's error text can carry a node's request; it goes to the debug log only.
                debug!("Swap {}: {} taker payment confirmation wait: {}", self.uuid, ticker, e);
                warn!(
                    "Swap {}: the {} taker payment was not seen confirmed; the search for its spend goes on until the lock time {}",
                    self.uuid, ticker, taker_payment_lock
                );
            }
        };
        let new_search = || {
            self.taker_coin
                .wait_for_tx_spend(&tx_hex, taker_payment_lock, from_block, &swap_contract_address)
                .compat()
        };
        let mut confirm_wait = Some(
            self.taker_coin
                .wait_for_confirmations(
                    &tx_hex,
                    confirmations,
                    requires_nota,
                    confirm_until,
                    WAIT_CONFIRM_INTERVAL,
                )
                .compat(),
        );
        let mut spend_search = new_search();
        let mut restarted = false;
        let found = loop {
            // The search's end, and the confirmation wait when it still runs.
            let (search_end, running_wait) = match confirm_wait.take() {
                Some(wait) => match futures::future::select(wait, spend_search).await {
                    futures::future::Either::Left((wait_end, running_search)) => {
                        note_wait_end(wait_end);
                        spend_search = running_search;
                        continue;
                    },
                    futures::future::Either::Right((search_end, running_wait)) => (search_end, Some(running_wait)),
                },
                None => (spend_search.await, None),
            };
            let e = match search_end {
                Ok(tx) => break Ok(tx),
                Err(e) => e,
            };
            // R30: the search goes on until the taker payment locktime, whether the wait still runs or not. A payment
            // the chain has refunded is not waited for any longer: the refund step takes it up at once (CRD ch.18,
            // status note of 2026-12-29 after D18.11.3, item 5).
            if now_ms() / 1000 >= taker_payment_lock || self.taker_payment_refunded_by_chain(&tx_hex).await {
                break Err(e);
            }
            debug!(
                "Swap {}: {} taker payment spend search: {}",
                self.uuid,
                ticker,
                e.get_plain_text_format()
            );
            common::log::log_crate::log!(
                spend_search_restart_log_level(&mut restarted),
                "Swap {}: the search for the spend of the {} taker payment ended before the lock time; it starts again in {} s",
                self.uuid,
                ticker,
                restart_secs
            );
            let pause = Box::pin(Timer::sleep(restart_secs));
            confirm_wait = match running_wait {
                Some(wait) => match futures::future::select(wait, pause).await {
                    futures::future::Either::Left((wait_end, _)) => {
                        note_wait_end(wait_end);
                        None
                    },
                    futures::future::Either::Right((_, running_wait)) => Some(running_wait),
                },
                None => {
                    pause.await;
                    None
                },
            };
            spend_search = new_search();
        };
        // The publication of the watcher payload ends with the wait for the spend, whatever ends it.
        drop(watcher_publication);
        let tx = match found {
            Ok(t) => t,
            Err(err) => {
                return Ok((Some(TakerSwapCommand::RefundTakerPayment), vec![
                    TakerSwapEvent::TakerPaymentWaitForSpendFailed(err.get_plain_text_format().into()),
                    TakerSwapEvent::TakerPaymentWaitRefundStarted {
                        wait_until: self.wait_refund_until(),
                    },
                ]));
            },
        };
        drop(send_abort_handle);
        log!({"Taker payment spend tx {}", spend_in_text(&tx) });
        // A claim the node could not find, stood in for by the secret of the module's record, is named by the empty
        // placeholder; the secret is read from the claim itself.
        let tx_ident = TransactionIdentifier::of_transaction(&tx);
        let secret_hash = self.r().secret_hash.0.clone();
        let secret = match self
            .read_secret_of_found_spend(&secret_hash, &tx.tx_hex(), restart_secs)
            .await
        {
            SecretOfSpend::Read(bytes) => H256Json::from(bytes.as_slice()),
            // A watcher's claim of the maker payment is recorded as it is; nothing is built or sent.
            SecretOfSpend::ClaimedByWatcher { secret, claim } => {
                return Ok((Some(TakerSwapCommand::ConfirmMakerPaymentSpend), vec![
                    TakerSwapEvent::TakerPaymentSpent(TakerPaymentSpentData {
                        transaction: tx_ident,
                        secret: H256Json::from(secret.as_slice()),
                    }),
                    TakerSwapEvent::MakerPaymentSpentByWatcher(claim),
                ]))
            },
            SecretOfSpend::Failed(e) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![
                    TakerSwapEvent::TakerPaymentWaitForSpendFailed(ERRL!("{}", e).into()),
                ]))
            },
            SecretOfSpend::MakerRefunded(text) => {
                return Ok((Some(TakerSwapCommand::Finish), vec![
                    TakerSwapEvent::TakerPaymentWaitForSpendFailed(text.into()),
                ]))
            },
            // No event: the next start runs this step again, finds the spend and reads the secret again.
            SecretOfSpend::Stopping => return Ok((Some(TakerSwapCommand::WaitForTakerPaymentSpend), Vec::new())),
        };

        Ok((Some(TakerSwapCommand::SpendMakerPayment), vec![
            TakerSwapEvent::TakerPaymentSpent(TakerPaymentSpentData {
                transaction: tx_ident,
                secret,
            }),
        ]))
    }

    /// Whether the coin refunds its payments by the chain and the chain has refunded the taker payment `payment`
    /// (CRD ch.18, status note of 2026-12-29 after D18.11.3, item 5). Any other answer, a failed read included, is
    /// `false`.
    async fn taker_payment_refunded_by_chain(&self, payment: &[u8]) -> bool {
        if !self.taker_coin.refunds_own_payment_by_chain() {
            return false;
        }
        let secret_hash = self.r().secret_hash.0.clone();
        let look = self
            .taker_coin
            .look_at_own_payment_for_chain_refund(payment, &secret_hash)
            .timeout_secs(REFUND_PACING.chain_look_timeout_secs)
            .await;
        matches!(look, Ok(Ok(OwnPaymentLook::Settled(FoundSwapTxSpend::Refunded(_)))))
    }

    /// Reads the secret from `spend_tx`, the maker's spend of the taker payment that the search found (CRD ch.51
    /// §51.6G R100 items 3 and 9). A read that is undetermined is repeated from the same spend, after a pause that
    /// starts at `pause_secs` and doubles with each round up to [`TAKER_SECRET_REREAD_CAP_SECS`], with no end by
    /// time: the maker has spent the taker payment, so the maker payment is the taker's, and only the
    /// secret lets it be claimed. After each undetermined read the agreed look at the maker payment of the claim
    /// stage runs as well. The wait ends when the secret is read; when the read fails otherwise (a spend without the
    /// swap's secret); when the node is stopping; when the look finds a claim of the maker payment that carries the
    /// swap's secret, which can only be a watcher's, since this node has no secret to claim with yet, and the secret
    /// is read from that claim; or when, from the maker payment's lock time on, the look finds the maker's refund of
    /// the maker payment and that refund is final, so that no claim can succeed any more.
    async fn read_secret_of_found_spend(&self, secret_hash: &[u8], spend_tx: &[u8], pause_secs: f64) -> SecretOfSpend {
        let uuid = id_for_log(&self.uuid);
        let ticker = self.taker_coin.ticker();
        let maker_ticker = self.maker_coin.ticker();
        let mut secret_log = WaitLog::new();
        let mut look_log = WaitLog::new();
        let mut claim_log = WaitLog::new();
        let mut unconfirmed_refund_said = false;
        let mut round = 0u32;
        loop {
            let reason = match spend_secret(&self.taker_coin, secret_hash, spend_tx).await {
                Ok(secret) => return SecretOfSpend::Read(secret),
                Err(e) if is_undetermined(&e) => e,
                Err(e) => return SecretOfSpend::Failed(e),
            };
            if self.ctx.is_stopping() {
                return SecretOfSpend::Stopping;
            }
            let (level, line) = secret_log.next_line(ticker, Read::SpendSecret, &reason);
            common::log::log_crate::log!(level, "Swap {}: {}", uuid, line);
            debug!("Swap {}: the secret read on {}: {}", uuid, ticker, reason);
            match self.look_at_claimed_payment(CLAIM_WAIT_PACING.look_bound_secs).await {
                ClaimLook::Spent(claim) => {
                    // The claim proves itself by the secret it carries, checked against the swap's hash.
                    match spend_secret(&self.maker_coin, secret_hash, &claim.tx_hex()).await {
                        Ok(secret) => {
                            info!(
                                "Swap {}: the {} maker payment is claimed by {}, a watcher's claim that carries the swap's secret; it is recorded and its confirmation is followed",
                                uuid,
                                maker_ticker,
                                spend_in_text(&claim)
                            );
                            return SecretOfSpend::ClaimedByWatcher {
                                secret,
                                claim: identifier(&claim),
                            };
                        },
                        Err(e) if is_undetermined(&e) => {
                            let e = self.without_node_names(&e);
                            let (level, line) = claim_log.next_line(maker_ticker, Read::ClaimSecret, &e);
                            common::log::log_crate::log!(level, "Swap {}: {}", uuid, line);
                        },
                        // The claim stays the evidence; the next round reads it again.
                        Err(e) => debug!(
                            "Swap {}: the secret of the claim {} on {} was not read: {}",
                            uuid,
                            spend_in_text(&claim),
                            maker_ticker,
                            self.without_node_names(&e)
                        ),
                    }
                },
                // The maker can refund its payment only from its lock time on.
                ClaimLook::Refunded(refund) if clock_secs() >= self.maker_payment_lock.load(Ordering::Relaxed) => {
                    if self.spend_of_maker_payment_is_final(&refund, clock_secs()).await {
                        let refund_hash = refund_in_text(&refund);
                        return SecretOfSpend::MakerRefunded(secret_unread_maker_refunded_text(
                            ticker,
                            maker_ticker,
                            &refund_hash,
                            &reason,
                        ));
                    }
                    if !std::mem::replace(&mut unconfirmed_refund_said, true) {
                        info!(
                                "Swap {}: the maker's refund {} of its {} payment is not confirmed; the secret is read again",
                                uuid,
                                refund_in_text(&refund),
                                maker_ticker
                            );
                    }
                },
                ClaimLook::Refunded(refund) => debug!(
                    "Swap {}: a refund {} of the {} maker payment was found before its lock time; it is not acted on",
                    uuid,
                    refund_in_text(&refund),
                    maker_ticker
                ),
                ClaimLook::Undetermined(look_reason) => {
                    let look_reason = self.without_node_names(&look_reason);
                    let (level, line) = look_log.next_line(maker_ticker, Read::MakerPaymentLook, &look_reason);
                    common::log::log_crate::log!(level, "Swap {}: {}", uuid, line);
                },
                ClaimLook::Nothing => (),
            }
            round = round.saturating_add(1);
            // The pause is slept in steps of `pause_secs`, so that a stop of the node does not wait for its end.
            let mut left = doubling_pause_secs(pause_secs, round, TAKER_SECRET_REREAD_CAP_SECS);
            while left > 0. {
                if self.ctx.is_stopping() {
                    return SecretOfSpend::Stopping;
                }
                let step = if pause_secs > 0. { left.min(pause_secs) } else { left };
                Timer::sleep(step).await;
                left -= step;
            }
        }
    }

    async fn refund_taker_payment(&self) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        self.refund_stage(REFUND_PACING).await
    }

    /// [`TakerSwap::refund_taker_payment`] with its waits given, so a test can shorten them.
    async fn refund_stage(
        &self,
        pacing: RefundPacing,
    ) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        // CRD ch.51 §51.6L R132: a taker payment the maker has spent is not refunded; the swap is handed over
        // without an event.
        if let Some(next) = self.refund_hand_over() {
            return Ok((Some(next), Vec::new()));
        }
        self.refund_taker_payment_paced(pacing).await
    }

    /// Whether the record holds the maker's spend of the taker payment and the maker's refund of the maker payment is
    /// confirmed: that spend never got into the chain, and the taker payment may be refunded.
    fn refunds_after_maker_refund(&self) -> bool {
        self.maker_payment_refunded.load(Ordering::Relaxed) && self.r().taker_payment_spend.is_some()
    }

    /// CRD ch.51 §51.6L R132: where the refund stages hand over a swap whose record holds `TakerPaymentSpent`
    /// and no `MakerPaymentSpendConfirmed`: the confirm stage when a claim is recorded, else the claim stage of
    /// R137. `None` for every other swap, which goes on with the refund chain.
    ///
    /// A swap whose maker payment refund is confirmed is not handed over: the maker payment cannot be claimed any
    /// more, and its refund stage runs with a real look at the taker payment.
    fn refund_hand_over(&self) -> Option<TakerSwapCommand> {
        if self.refunds_after_maker_refund() {
            return None;
        }
        let r = self.r();
        if r.taker_payment_spend.is_none() || self.maker_payment_spend_confirmed.load(Ordering::Relaxed) {
            return None;
        }
        Some(if r.maker_payment_spend.is_some() {
            TakerSwapCommand::ConfirmMakerPaymentSpend
        } else {
            TakerSwapCommand::SpendMakerPaymentAfterFailedSend
        })
    }

    /// [`TakerSwap::refund_taker_payment`] with its waits given, so a test can shorten them (CRD ch.39
    /// R39.5.13, ch.51 R31a).
    async fn refund_taker_payment_paced(
        &self,
        pacing: RefundPacing,
    ) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        self.refund_taker_payment_following(pacing, KEPT_SEND_PACING).await
    }

    /// [`TakerSwap::refund_taker_payment_paced`] with the waits of the follow-up of a failed send given, so a test
    /// can shorten them (CRD ch.51 §51.6M R140 to R144).
    ///
    /// A refund send that ended with an error which kept the signed transaction is followed on a coin that has the
    /// read of a kept transaction: the transaction-helper message is sent at the error, then the wait of R142 runs.
    /// A transaction a node holds is recorded as `TakerPaymentRefunded` (R143). Otherwise the look of R31a item 3
    /// follows the wait, and the step ends with the entry of R118 and `TakerPaymentRefundFailed` as before (R144).
    ///
    /// When another transaction of the address used the nonce of the kept refund, the entry of R118 is written and
    /// the step goes round its loop once more, at most once in a run: the gate and the look at the taker payment are
    /// made again before the new send, which is followed as the first one. Before a failure of the new send is
    /// recorded, the first refund is read once more: the contract refuses a second refund of a payment whose first
    /// one was mined. When the new send keeps no transaction, the failure event holds the one of the first send, unless
    /// the node is stopping ([`tx_of_the_failure_event`]).
    async fn refund_taker_payment_following(
        &self,
        pacing: RefundPacing,
        follow: KeptSendPacing,
    ) -> Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String> {
        let non_final_retry_secs = pacing.non_final_retry_secs;
        // CRD ch.51 §51.6G R100 item 9: one WARN per refund step for what could not be determined.
        let mut wait_log = WaitLog::new();
        let mut gate_log = WaitLog::new();
        // In memory for this run of the step: a restart counts a fresh hour.
        let mut first_could_act: Option<u64> = None;
        // CRD ch.51 §51.6G, status note of 2026-12-19: the scope of the gate reads and the looks, and the one more
        // attempt on one host's answer at the cap.
        let mut one_host = OneHostTry::new();
        // CRD ch.51 R31a item 1: a payment the maker has already spent, or that is already refunded, ends the
        // refund chain before it starts.
        if let Some(outcome) = self
            .settled_refund_look(pacing, &mut wait_log, &mut first_could_act, &mut one_host)
            .await
        {
            return Ok(outcome);
        }
        // CRD ch.18, status note of 2026-12-29 after D18.11.3, item 2: for a coin whose payments the chain refunds by
        // itself the gate and the send are replaced by the wait for the chain's refund. The look above has read the
        // state of the payment at once (item 5).
        if self.taker_coin.refunds_own_payment_by_chain() {
            return Ok(self
                .wait_for_chain_refund(pacing, &mut wait_log, &mut first_could_act, &mut one_host)
                .await);
        }
        let mut last_chain_look_ms = now_ms();

        let locktime = self.r().data.taker_payment_lock;
        // CRD ch.51 R79-R81: the refund wait reads the tip height of the paying coin between its sleeps.
        let mut stale_tip_watch = StaleTipWatch::new();
        // The refund whose nonce another transaction used, once the step goes round for its one new send. In memory
        // for this run of the step.
        let mut sent_again_for: Option<coins::TransactionEnum> = None;
        // The refund, and whether its transaction-helper message is still to be sent.
        let (transaction, announce) = loop {
            loop {
                let gate = within(
                    one_host.scope_for_read(),
                    self.taker_coin.can_refund_htlc(locktime).compat(),
                );
                let gate = gate.await;
                // CRD ch.51 §51.6G, status note of 2026-12-19, item 2: one host's "not yet" in the one more attempt is
                // a wait with growing pauses, as a determined "not yet" is a wait: the gate is read again in the
                // relaxing scope, and the step ends only 30 days after the lock time. A pause is slept in steps, so
                // that a stop of the node cuts it short, and the chain is looked at after it as in that wait (R31a
                // item 2).
                let single = match &gate {
                    Err(e) if is_undetermined(e) => {
                        let now = (pacing.now_secs)();
                        let ticker = self.taker_coin.ticker();
                        one_host.waits_on_single_not_yet(&self.uuid, ticker, locktime, now, non_final_retry_secs)
                    },
                    _ => None,
                };
                if let Some(mut left) = single {
                    let step = non_final_retry_secs;
                    while left > 0. {
                        let slice = if step > 0. { left.min(step) } else { left };
                        sleep_observing_tip(&self.taker_coin, &self.uuid, slice, &mut stale_tip_watch).await;
                        left -= slice;
                        if self.ctx.is_stopping() {
                            break;
                        }
                    }
                    let since_look_secs = now_ms().saturating_sub(last_chain_look_ms) as f64 / 1000.;
                    if since_look_secs < pacing.chain_look_interval_secs {
                        continue;
                    }
                    last_chain_look_ms = now_ms();
                    if let Some(outcome) = self
                        .settled_refund_look(pacing, &mut wait_log, &mut first_could_act, &mut one_host)
                        .await
                    {
                        return Ok(outcome);
                    }
                    continue;
                }
                match gate {
                    Ok(CanRefundHtlc::CanRefundNow) => {
                        first_could_act.get_or_insert((pacing.now_secs)());
                        break;
                    },
                    Ok(CanRefundHtlc::HaveToWait(to_sleep)) => {
                        // R31a item 2: the wait for the lock time is cut into steps; after a step the chain is
                        // looked at when the previous look is old enough, so a gate that answers "wait a few
                        // seconds" again and again does not search the chain each time.
                        let step = (to_sleep as f64).clamp(pacing.min_wait_step_secs, pacing.max_wait_step_secs);
                        sleep_observing_tip(&self.taker_coin, &self.uuid, step, &mut stale_tip_watch).await;
                        let since_look_secs = now_ms().saturating_sub(last_chain_look_ms) as f64 / 1000.;
                        if since_look_secs < pacing.chain_look_interval_secs {
                            continue;
                        }
                        last_chain_look_ms = now_ms();
                        if let Some(outcome) = self
                            .settled_refund_look(pacing, &mut wait_log, &mut first_could_act, &mut one_host)
                            .await
                        {
                            return Ok(outcome);
                        }
                    },
                    Err(e) => {
                        // CRD ch.51 §51.6G R100 items 3 and 9: an undetermined chain time is read again.
                        if is_undetermined(&e) {
                            // The cap of every read a refund step rests on, counted from the first moment the
                            // refund could act.
                            let now = (pacing.now_secs)();
                            if now >= locktime {
                                first_could_act.get_or_insert(now);
                            }
                            if undetermined_refund_deadline(self.wait_refund_until(), first_could_act)
                                .is_some_and(|deadline| now >= deadline)
                            {
                                // One more attempt, in which a read toward the send may take one host's answer.
                                if one_host.start_at_cap() {
                                    continue;
                                }
                                return Ok((Some(TakerSwapCommand::Finish), vec![
                                    TakerSwapEvent::TakerPaymentRefundFailed(
                                        ERRL!("{}", refund_gate_cap_text(self.taker_coin.ticker(), &e)).into(),
                                    ),
                                ]));
                            }
                            gate_log.note(&self.uuid, self.taker_coin.ticker(), Read::Gate, &e);
                        } else {
                            error!("Error {} on can_refund_htlc, retrying in 30 seconds", e);
                        }
                        Timer::sleep(non_final_retry_secs).await;
                    },
                }
            }

            // CRD ch.51 §51.6G R100 item 3: the refund is sent only after a look that found the payment not
            // spent.
            if let Some(outcome) = self
                .settled_refund_look(pacing, &mut wait_log, &mut first_could_act, &mut one_host)
                .await
            {
                return Ok(outcome);
            }

            let refund_fut = self.taker_coin.send_taker_refunds_payment(
                &self.r().taker_payment.clone().unwrap().tx_hex.0,
                self.r().data.taker_payment_lock as u32,
                &*self.r().other_taker_coin_htlc_pub,
                &self.r().secret_hash.0,
                self.r().my_taker_coin_htlc_keypair.private().secret.as_slice(),
                &self.r().data.taker_coin_swap_contract_address,
            );

            // The send's own reads toward the refund are read in the same scope as the gate.
            match within(one_host.scope_for_read(), refund_fut.compat()).await {
                Ok(t) => break (t, true),
                Err(err) => {
                    let rejection = err.get_plain_text_format();
                    // CRD ch.51 §51.6M, status note of 2026-12-29, item 3: a refusal of the refund's signatures is
                    // named.
                    say_refused_signature(&self.uuid, "taker", self.taker_coin.ticker(), "refund", &rejection);
                    // R39.5.13: a refund the node rejected as non-final goes back to the gate until the
                    // refund deadline; nothing is published, the next attempt builds a fresh refund.
                    if let Some(node_text) = retried_refund_rejection(
                        &self.taker_coin,
                        &rejection,
                        now_ms() / 1000,
                        self.wait_refund_until(),
                    ) {
                        warn!(
                            "{}",
                            non_final_retry_text(&self.uuid, self.taker_coin.ticker(), "taker", non_final_retry_secs)
                        );
                        debug!(
                            "Swap {}: the node's text of the non-final rejection: {}",
                            self.uuid, node_text
                        );
                        Timer::sleep(non_final_retry_secs).await;
                        continue;
                    }

                    // CRD ch.51 §51.6M R140, R142, R144: a send that kept its transaction is followed on a coin
                    // with the read. Its transaction-helper message is sent at the send's error, before the wait.
                    let followed = followed_send(&self.taker_coin, &err);
                    let helper_message_sent = followed.is_some();
                    let (mut wait_end, mut nonce_used) = (None, false);
                    if let Some(followed) = followed {
                        if let Some(tx) = err.get_tx() {
                            broadcast_p2p_tx_msg(
                                &self.ctx,
                                tx_helper_topic(self.taker_coin.ticker()),
                                &tx,
                                &self.p2p_privkey,
                                &self.node_key_pair,
                            );
                        }
                        let end = followed.wait(&self.uuid, "taker", FollowedStep::Refund, None, follow);
                        match end.await {
                            // R143: the refund a node holds counts as sent.
                            KeptSendEnd::Held(kept) => break (*kept, false),
                            KeptSendEnd::NotHeld(end) => wait_end = end,
                            KeptSendEnd::NonceUsed(end) => {
                                wait_end = end;
                                nonce_used = true;
                            },
                        }
                    }

                    let text = with_wait_end(ERRL!("{:?}", rejection), wait_end);
                    // Another transaction of the address used the nonce of the refund, which can never be mined: the
                    // entry of R118 is written, and the step goes round its loop for one new send. The gate and the
                    // look at the taker payment are made again there.
                    if let (true, None, Some(kept)) = (nonce_used, &sent_again_for, err.get_tx()) {
                        record_run_refund_failure(
                            &self.ctx,
                            &self.uuid,
                            self.taker_coin.ticker(),
                            err.get_tx(),
                            &text,
                            one_host.took_single(&self.uuid, self.taker_coin.ticker()),
                        )
                        .await;
                        info!(
                            "Swap {}: another transaction used the nonce of the refund of the taker payment; the \
                             refund is sent once more after the same checks ({})",
                            id_for_log(&self.uuid),
                            self.taker_coin.ticker()
                        );
                        sent_again_for = Some(kept);
                        continue;
                    }

                    // R31a item 3: before the rejection ends the swap, the chain is asked once more; a maker
                    // that spent the payment is the usual cause. After a followed send the look comes after the
                    // wait (§51.6M R144).
                    if let Some((next, events)) = self
                        .settled_refund_look(pacing, &mut wait_log, &mut first_could_act, &mut one_host)
                        .await
                    {
                        // CRD ch.51 R118: a look that ends at its cap ends the step with the refund not sent, so the
                        // transaction the error kept is recorded. A spend or a refund that was found needs no entry.
                        if let [TakerSwapEvent::TakerPaymentRefundFailed(failure)] = events.as_slice() {
                            record_run_refund_failure(
                                &self.ctx,
                                &self.uuid,
                                self.taker_coin.ticker(),
                                err.get_tx(),
                                &failure.error,
                                one_host.took_single(&self.uuid, self.taker_coin.ticker()),
                            )
                            .await;
                        }
                        return Ok((next, events));
                    }

                    if !helper_message_sent {
                        if let Some(tx) = err.get_tx() {
                            broadcast_p2p_tx_msg(
                                &self.ctx,
                                tx_helper_topic(self.taker_coin.ticker()),
                                &tx,
                                &self.p2p_privkey,
                                &self.node_key_pair,
                            );
                        }
                    }

                    // R143: the refund of the first send may have been mined meanwhile and be the reason why the new
                    // send was refused.
                    if let Some(first) = sent_again_for.as_ref() {
                        if kept_refund_is_held(&self.taker_coin, first).await {
                            break (first.clone(), false);
                        }
                    }

                    // CRD ch.51 R118: a refund the run could not send is recorded with the transaction the error kept.
                    record_run_refund_failure(
                        &self.ctx,
                        &self.uuid,
                        self.taker_coin.ticker(),
                        err.get_tx(),
                        &text,
                        one_host.took_single(&self.uuid, self.taker_coin.ticker()),
                    )
                    .await;
                    // CRD ch.51, status note of 2026-12-14 after R105: the event holds the transaction the error kept.
                    // A new send that ended without one leaves the transaction of the first send, whose entry is
                    // written, unless the node is stopping.
                    let kept = tx_of_the_failure_event(&err, sent_again_for, self.ctx.is_stopping());
                    let text = with_signature_phrase(text, self.taker_coin.ticker());
                    return Ok((Some(TakerSwapCommand::Finish), vec![
                        TakerSwapEvent::TakerPaymentRefundFailed(SwapError::of_failed_send(text, kept.as_ref())),
                    ]));
                },
            }
        };

        if announce {
            broadcast_p2p_tx_msg(
                &self.ctx,
                tx_helper_topic(self.taker_coin.ticker()),
                &transaction,
                &self.p2p_privkey,
                &self.node_key_pair,
            );
        }

        let tx_hash = transaction.tx_hash();
        log!({"Taker refund tx hash {:02x}", tx_hash });
        // CRD ch.51 §51.6G, status note of 2026-12-19, item 8: a refund sent on one host's answer is recorded and
        // ends the step with its failure event, which names it.
        if one_host.took_single(&self.uuid, self.taker_coin.ticker()) {
            record_run_refund_on_one_host(&self.ctx, &self.uuid, self.taker_coin.ticker(), &transaction).await;
            let text = one_host_refund_text(self.taker_coin.ticker(), &tx_hash);
            return Ok((Some(TakerSwapCommand::Finish), vec![
                TakerSwapEvent::TakerPaymentRefundFailed(ERRL!("{}", text).into()),
            ]));
        }
        let tx_ident = TransactionIdentifier {
            tx_hex: transaction.tx_hex().into(),
            tx_hash,
            chain_refund: None,
        };

        Ok((Some(TakerSwapCommand::Finish), vec![
            TakerSwapEvent::TakerPaymentRefunded(Some(tx_ident)),
        ]))
    }

    /// The wait for the chain's refund of the taker payment (CRD ch.18, status note of 2026-12-29 after D18.11.3,
    /// item 2), for a coin whose payments the chain refunds by itself. At the coin's polling interval the look at the
    /// payment ([`TakerSwap::settled_refund_look`]) is made: a refund by the chain ends the step with
    /// `TakerPaymentRefunded` carrying it, and a spend by the maker takes the path of any spend the look finds. A
    /// payment still open when the chain is past the expiry height and the grace blocks, and not before the step's own
    /// refund deadline, ends the step with `TakerPaymentRefundFailed`. The caller has made the first look.
    async fn wait_for_chain_refund(
        &self,
        pacing: RefundPacing,
        wait_log: &mut WaitLog,
        first_could_act: &mut Option<u64>,
        one_host: &mut OneHostTry,
    ) -> (Option<TakerSwapCommand>, Vec<TakerSwapEvent>) {
        let (payment, secret_hash) = {
            let r = self.r();
            (
                r.taker_payment.as_ref().map(|tx| tx.tx_hex.0.clone()),
                r.secret_hash.0.clone(),
            )
        };
        let Some(payment) = payment else {
            return (Some(TakerSwapCommand::Finish), vec![
                TakerSwapEvent::TakerPaymentRefundFailed(ERRL!("The record holds no taker payment to wait for").into()),
            ]);
        };
        let poll_secs = self.taker_coin.chain_refund_poll_secs();
        let ticker = self.taker_coin.ticker();
        let mut look_done = true;
        loop {
            if !std::mem::replace(&mut look_done, false) {
                if let Some(outcome) = self
                    .settled_refund_look(pacing, wait_log, first_could_act, one_host)
                    .await
                {
                    return outcome;
                }
            }
            let look = self
                .taker_coin
                .look_at_own_payment_for_chain_refund(&payment, &secret_hash)
                .timeout_secs(pacing.chain_look_timeout_secs)
                .await;
            match look {
                Ok(Ok(OwnPaymentLook::Open { overdue: true })) if (pacing.now_secs)() >= self.wait_refund_until() => {
                    return (Some(TakerSwapCommand::Finish), vec![
                        TakerSwapEvent::TakerPaymentRefundFailed(
                            ERRL!("{}", chain_refund_overdue_text(ticker, "taker")).into(),
                        ),
                    ]);
                },
                // Open and not overdue, or settled since the look above: the next round reads it.
                Ok(Ok(_)) => (),
                Ok(Err(e)) => debug!(
                    "Swap {}: the look at the {} taker payment while the chain's refund is awaited: {}",
                    id_for_log(&self.uuid),
                    ticker,
                    e
                ),
                Err(timeout) => debug!(
                    "Swap {}: the look at the {} taker payment while the chain's refund is awaited did not finish: {}",
                    id_for_log(&self.uuid),
                    ticker,
                    timeout
                ),
            }
            Timer::sleep(poll_secs).await;
        }
    }

    /// [`TakerSwap::refund_outcome_from_chain`] repeated until it is determined (CRD ch.51 §51.6G R100 item 3).
    ///
    /// `None` is a determined "not spent": the refund may go on. `Some` is the outcome of a spend or a refund that
    /// was found. While the look is undetermined the step waits (`pacing.non_final_retry_secs` between looks) and
    /// neither refunds nor ends; at `undetermined_refund_deadline` it ends with `TakerPaymentRefundFailed` naming
    /// the cause and the fix. An undetermined look at or after the lock time starts the hour if none has started.
    ///
    /// Each look is read in the scope of `one_host`. At the cap, a look that waited only because too few hosts
    /// answered is made once more, in which a read toward the send may take one host's answer (CRD ch.51 §51.6G,
    /// status note of 2026-12-19).
    async fn settled_refund_look(
        &self,
        pacing: RefundPacing,
        wait_log: &mut WaitLog,
        first_could_act: &mut Option<u64>,
        one_host: &mut OneHostTry,
    ) -> Option<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>)> {
        loop {
            let look = within(
                one_host.scope_for_read(),
                self.refund_outcome_from_chain(pacing.chain_look_timeout_secs),
            );
            match look.await {
                RefundChainLook::NotSpent => return None,
                RefundChainLook::Outcome(command, events) => return Some((command, events)),
                RefundChainLook::Undetermined(reason) => {
                    // An undetermined look at or after the lock time is a moment the refund could have acted.
                    let now = (pacing.now_secs)();
                    if now >= self.r().data.taker_payment_lock {
                        first_could_act.get_or_insert(now);
                    }
                    // An own payment the other side has claimed has no refund to give up on: the search goes on until the
                    // claim, or the secret in the module's record, is read (CRD ch.18, status note of 2026-12-29
                    // after D18.11.3, item 2).
                    // The search ends only when the maker payment can be refunded by the maker; no wall clock ends it.
                    if coins::swap_evidence::is_claim_unseen(&reason) {
                        if self.maker_payment_can_be_refunded(pacing.chain_look_timeout_secs).await {
                            return Some((Some(TakerSwapCommand::Finish), vec![
                                TakerSwapEvent::TakerPaymentRefundFailed(
                                    ERRL!(
                                        "{}",
                                        claimed_secret_unread_text(self.taker_coin.ticker(), self.maker_coin.ticker())
                                    )
                                    .into(),
                                ),
                            ]));
                        }
                    } else if undetermined_refund_deadline(self.wait_refund_until(), *first_could_act)
                        .is_some_and(|deadline| now >= deadline)
                    {
                        if one_host.start_at_cap() {
                            continue;
                        }
                        return Some((Some(TakerSwapCommand::Finish), vec![
                            TakerSwapEvent::TakerPaymentRefundFailed(
                                ERRL!("{}", refund_cap_text(self.taker_coin.ticker(), &reason)).into(),
                            ),
                        ]));
                    }
                    wait_log.note(&self.uuid, self.taker_coin.ticker(), Read::Look, &reason);
                    Timer::sleep(pacing.non_final_retry_secs).await;
                },
            }
        }
    }

    /// Whether the maker payment can be refunded by the maker: the look at it finds its refund final, or the maker
    /// coin's refund gate about the maker payment answers that the refund can be made now (the gate by the payment's
    /// record for a Tendermint coin, by the lock time for every other: plan `claim-care-by-chain-time`, decision 7). A
    /// look or a gate that cannot be read, or a gate that says to wait, is no.
    async fn maker_payment_can_be_refunded(&self, bound_secs: f64) -> bool {
        if let ClaimLook::Refunded(refund) = self.look_at_claimed_payment(bound_secs).await {
            if self.spend_of_maker_payment_is_final(&refund, clock_secs()).await {
                return true;
            }
        }
        self.claimed_payment_can_be_refunded(bound_secs).await
    }

    /// The outcome of a spend of the taker payment whose secret is proven by the swap's hash: the swap goes on to
    /// spend the maker payment (CRD ch.51 R31a).
    fn claim_outcome(&self, tx: coins::TransactionEnum, secret: H256Json) -> RefundChainLook {
        log!({"Swap {}: the maker spent the taker payment in {}, spending the maker payment", self.uuid, spend_in_text(&tx)});
        RefundChainLook::Outcome(Some(TakerSwapCommand::SpendMakerPayment), vec![
            TakerSwapEvent::TakerPaymentSpent(TakerPaymentSpentData {
                transaction: TransactionIdentifier::of_transaction(&tx),
                secret,
            }),
        ])
    }

    /// The end of the refund stage of a swap whose maker payment refund is confirmed, when the look found the spend
    /// `tx` of the taker payment: no event, one line, and the finish. The swap does not go back to the claim stage.
    fn spend_ends_refund(&self, tx: &coins::TransactionEnum) -> RefundChainLook {
        info!(
            "Swap {}: the {} taker payment is spent by {}, so it is not refunded; the maker's refund of the maker \
             payment is confirmed, and the swap ends",
            id_for_log(&self.uuid),
            self.taker_coin.ticker(),
            spend_in_text(tx)
        );
        RefundChainLook::Outcome(Some(TakerSwapCommand::Finish), Vec::new())
    }

    /// CRD ch.51 R31a: what the chain says about the taker payment while the swap is in its refund chain.
    ///
    /// A spend by the maker reveals the secret, so the swap goes on to spend the maker payment, exactly as
    /// after R30's wait; a refund already on chain ends the swap as refunded. `NotSpent` is a determined "not
    /// spent", and also what a swap that has already recorded a spend of the taker payment (a resumed swap whose
    /// spend of the maker payment failed must not go round again) gets without a look.
    ///
    /// The coin's own search is an agreed read (CRD ch.51 §51.6G R100): what it finds, a spend or a refund, is
    /// acted on. A spend whose secret cannot be read from it goes on with the refund, unless the error is
    /// undetermined. A search that fails, or takes longer than `timeout_secs`, is `Undetermined`: the step waits.
    /// When the look ends without a spend or a refund, an Electrum-backed taker coin is searched once more on
    /// every usable server at the same time, within one bound of `timeout_secs` (status note of 2026-11-21).
    /// That is one server's answer, so only a spend whose secret matches the swap's hash is acted on (R100 item
    /// 3: such a secret proves itself). Any other finding there, a refund or a spend whose secret does not
    /// extract or does not match, goes beyond or disagrees with the agreed read: the result is `Undetermined`
    /// whatever the coin's own search gave, and a later look whose own search agrees acts on it (R100 items 3
    /// and 8).
    ///
    /// A swap whose maker payment refund is confirmed while its record holds the maker's spend of the taker payment
    /// ([`TakerSwap::refunds_after_maker_refund`]) looks as well, but a spend it finds ends the refund stage without an
    /// event: the swap does not go back to the claim, whose payment the maker has refunded. Only a spend whose secret
    /// proves itself ends the stage, from either search. A spend that the coin's own search finds but whose secret
    /// cannot be read is treated as for any other swap: an undetermined error waits, any other error goes on with the
    /// refund.
    async fn refund_outcome_from_chain(&self, timeout_secs: f64) -> RefundChainLook {
        let after_maker_refund = self.refunds_after_maker_refund();
        if self.r().taker_payment_spend.is_some() && !after_maker_refund {
            return RefundChainLook::NotSpent;
        }
        let Some(taker_payment) = self.r().taker_payment.as_ref().map(|tx| tx.tx_hex.0.clone()) else {
            return RefundChainLook::NotSpent;
        };
        let my_taker_coin_htlc_pub = self.r().my_taker_coin_htlc_pub;
        let other_taker_coin_htlc_pub = self.r().other_taker_coin_htlc_pub;
        let secret_hash = self.r().secret_hash.0.clone();
        let taker_payment_lock = self.r().data.taker_payment_lock;
        let taker_coin_start_block = self.r().data.taker_coin_start_block;
        let taker_coin_swap_contract_address = self.r().data.taker_coin_swap_contract_address.clone();

        let single = self
            .taker_coin
            .search_for_swap_tx_spend_my(
                taker_payment_lock as u32,
                my_taker_coin_htlc_pub.as_slice(),
                other_taker_coin_htlc_pub.as_slice(),
                &secret_hash,
                &taker_payment,
                taker_coin_start_block,
                &taker_coin_swap_contract_address,
            )
            .timeout_secs(timeout_secs)
            .await;
        let without_a_spend = match single {
            Ok(Ok(Some(FoundSwapTxSpend::Spent(tx)))) => {
                let tx_hex = tx.tx_hex();
                // After the maker's confirmed refund, only a spend whose secret proves itself ends the stage; the
                // error cases are the same as for any other spend.
                return match spend_secret(&self.taker_coin, &secret_hash, &tx_hex).await {
                    Ok(_) if after_maker_refund => self.spend_ends_refund(&tx),
                    Ok(bytes) => self.claim_outcome(tx, H256Json::from(bytes.as_slice())),
                    Err(e) if is_undetermined(&e) => RefundChainLook::Undetermined(e),
                    Err(e) => {
                        warn!(
                            "Swap {}: the taker payment was spent, but the secret could not be read from the spend, going on with the refund: {}",
                            self.uuid, e
                        );
                        RefundChainLook::NotSpent
                    },
                };
            },
            Ok(Ok(Some(FoundSwapTxSpend::Refunded(tx)))) => {
                log!({"Swap {}: the taker payment is already refunded in {}", id_for_log(&self.uuid), refund_in_text(&tx)});
                let refund = TransactionIdentifier::of_transaction(&tx);
                // CRD ch.09 §9.10B B11, plan D9: the recorded refund template, broadcast by a watcher.
                let event = if self.is_watchers_refund(&tx) {
                    TakerSwapEvent::TakerPaymentRefundedByWatcher(refund)
                } else {
                    TakerSwapEvent::TakerPaymentRefunded(Some(refund))
                };
                return RefundChainLook::Outcome(Some(TakerSwapCommand::Finish), vec![event]);
            },
            // CRD ch.51, status note of 2026-12-19 after R118, item 3: the contract shows the taker payment refunded
            // by this node and no agreeing node returned the refund's log. Nothing is sent, and the event carries the
            // empty transaction identifier of R14.
            Ok(Ok(Some(FoundSwapTxSpend::RefundedWithoutTx))) => {
                log!({"Swap {}: the swap contract shows the taker payment refunded; no node returned the refund's transaction", id_for_log(&self.uuid)});
                return RefundChainLook::Outcome(Some(TakerSwapCommand::Finish), vec![
                    TakerSwapEvent::TakerPaymentRefunded(Some(TransactionIdentifier::empty())),
                ]);
            },
            Ok(Err(e)) => {
                debug!(
                    "Swap {}: could not look for a spend of the taker payment: {}",
                    self.uuid, e
                );
                RefundChainLook::Undetermined(e)
            },
            Err(timeout) => {
                debug!(
                    "Swap {}: the look for a spend of the taker payment did not finish: {}",
                    self.uuid, timeout
                );
                RefundChainLook::Undetermined(format!("the look did not finish: {timeout}"))
            },
            Ok(Ok(None)) => RefundChainLook::NotSpent,
        };

        // CRD ch.51 R31a, status note of 2026-11-21: the look ended without a spend or a refund, so every server
        // of an Electrum-backed taker coin is asked once, within one shared bound.
        let on_every_server = self
            .taker_coin
            .search_for_swap_tx_spend_my_on_every_server(
                taker_payment_lock as u32,
                my_taker_coin_htlc_pub.as_slice(),
                other_taker_coin_htlc_pub.as_slice(),
                &secret_hash,
                &taker_payment,
            )
            .timeout_secs(timeout_secs)
            .await;
        match on_every_server {
            Ok(Some(FoundSwapTxSpend::Spent(tx))) => {
                match spend_secret(&self.taker_coin, &secret_hash, &tx.tx_hex()).await {
                    Ok(_) if after_maker_refund => self.spend_ends_refund(&tx),
                    Ok(bytes) => self.claim_outcome(tx, H256Json::from(bytes.as_slice())),
                    Err(e) => {
                        debug!(
                            "Swap {}: one server shows a spend of the taker payment whose secret does not prove itself, waiting: {}",
                            self.uuid, e
                        );
                        RefundChainLook::Undetermined(coins::swap_evidence::undetermined(
                            "a spend of the taker payment without a matching secret was found by one server only",
                            &[],
                        ))
                    },
                }
            },
            Ok(Some(FoundSwapTxSpend::Refunded(_) | FoundSwapTxSpend::RefundedWithoutTx)) => {
                debug!(
                    "Swap {}: one server shows a refund of the taker payment; it is acted on only when the coin's own search agrees",
                    self.uuid
                );
                RefundChainLook::Undetermined(coins::swap_evidence::undetermined(
                    "a refund of the taker payment was found by one server only",
                    &[],
                ))
            },
            _ => without_a_spend,
        }
    }

    pub async fn load_from_db_by_uuid(
        ctx: MmArc,
        maker_coin: MmCoinEnum,
        taker_coin: MmCoinEnum,
        swap_uuid: &Uuid,
    ) -> Result<(Self, Option<TakerSwapCommand>), String> {
        let saved = match SavedSwap::load_my_swap_from_db(&ctx, *swap_uuid).await {
            Ok(Some(saved)) => saved,
            Ok(None) => return ERR!("Couldn't find a swap with the uuid '{}'", swap_uuid),
            Err(e) => return ERR!("{}", e),
        };
        let saved = match saved {
            SavedSwap::Taker(swap) => swap,
            SavedSwap::Maker(_) => return ERR!("Can not load TakerSwap from SavedSwap::Maker uuid: {}", swap_uuid),
        };
        Self::load_from_saved(ctx, maker_coin, taker_coin, saved)
    }

    pub fn load_from_saved(
        ctx: MmArc,
        maker_coin: MmCoinEnum,
        taker_coin: MmCoinEnum,
        mut saved: TakerSavedSwap,
    ) -> Result<(Self, Option<TakerSwapCommand>), String> {
        if saved.events.is_empty() {
            return ERR!("Can't restore swap from empty events set");
        };

        let data = match saved.events[0].event {
            TakerSwapEvent::Started(ref mut data) => data,
            _ => return ERR!("First swap event must be Started"),
        };

        // refresh swap contract addresses if the swap file is out-dated (doesn't contain the fields yet)
        if data.maker_coin_swap_contract_address.is_none() {
            data.maker_coin_swap_contract_address = maker_coin.swap_contract_address();
        }
        if data.taker_coin_swap_contract_address.is_none() {
            data.taker_coin_swap_contract_address = taker_coin.swap_contract_address();
        }

        let mut maker = bits256::from([0; 32]);
        maker.bytes = data.maker.0;
        // CRD ch.05 R47: the node key pair is the one whose public key the Started event recorded.
        let node_key_pair = swap_node_key_pair(&ctx, &saved.uuid, &data.my_persistent_pub.0[..])?;
        let conf_settings = SwapConfirmationsSettings {
            maker_coin_confs: data.maker_payment_confirmations,
            maker_coin_nota: data
                .maker_payment_requires_nota
                .unwrap_or_else(|| maker_coin.requires_notarization()),
            taker_coin_confs: data.taker_payment_confirmations,
            taker_coin_nota: data
                .taker_payment_requires_nota
                .unwrap_or_else(|| taker_coin.requires_notarization()),
        };

        let mut swap = TakerSwap::new(
            ctx,
            maker,
            data.maker_amount.clone().into(),
            data.taker_amount.clone().into(),
            node_key_pair,
            saved.uuid,
            Some(saved.uuid),
            conf_settings,
            maker_coin,
            taker_coin,
            data.lock_duration,
            data.p2p_privkey.map(SerializableSecp256k1Keypair::into_inner),
        );
        swap.restored_claim_retry = saved.claim_retry.take();
        // Only the member says that the maker's refund is confirmed, never the failure events of the claim stages.
        let maker_payment_refunded = matches!(
            saved.maker_payment_settled,
            Some(MakerPaymentSettled {
                result: MakerPaymentSettlement::Refunded,
                ..
            })
        );
        swap.maker_payment_refunded
            .store(maker_payment_refunded, Ordering::Relaxed);
        let command = saved.events.last().unwrap().get_command();
        let care_ended = matches!(
            saved.events.last().unwrap().event,
            TakerSwapEvent::MakerPaymentSpendConfirmFailed(_) | TakerSwapEvent::MakerPaymentSpendFailed(_)
        );
        for saved_event in saved.events {
            swap.apply_event(saved_event.event);
        }
        // Plan `claim-care-by-chain-time`, decision 9: a record whose last event is a failed event of the claim care
        // and that is resumed 30 days after the swap's last lock time or later finishes: no refund follows the 30-day
        // end by itself, and `recover_funds_of_swap` stays available. A swap whose maker payment refund is confirmed
        // keeps its way to the refund of the taker payment.
        let command = match command {
            Some(TakerSwapCommand::RefundTakerPayment)
                if care_ended
                    && !maker_payment_refunded
                    && clock_secs() >= swap.claim_care_end(CLAIM_WAIT_PACING.care_limit_secs) =>
            {
                Some(TakerSwapCommand::Finish)
            },
            other => other,
        };
        Ok((swap, command))
    }

    /// The end of the care of the claim by the wall clock: `limit_secs` after the swap's last lock time.
    pub(super) fn claim_care_end(&self, limit_secs: u64) -> u64 {
        let last_lock = self
            .maker_payment_lock
            .load(Ordering::Relaxed)
            .max(self.r().data.taker_payment_lock);
        last_lock.saturating_add(limit_secs)
    }

    /// The public key the already-sent check of the taker payment is made with (CRD ch.39 R39.5.11(c)).
    fn taker_coin_already_sent_pubkey(&self, saved_pubkey: H264) -> Result<H264, String> {
        let (held_pair, saved_privkey, swap_unique_input) = {
            let r = self.r();
            (
                r.my_taker_coin_htlc_keypair,
                r.data.taker_coin_htlc_privkey,
                r.data.uuid.as_bytes().to_vec(),
            )
        };
        let (derived, saved) = recovery_key_pairs(&self.taker_coin, &swap_unique_input, held_pair, &saved_privkey)?;
        already_sent_check_pubkey(&self.taker_coin, &derived, &saved, saved_pubkey)
    }

    /// Whether the taker sends a fee transaction in this swap: no fee transaction is sent when the fee descriptor
    /// is `NoFee`.
    fn sends_dex_fee(&self) -> bool {
        let my_taker_coin_htlc_pub = self.r().my_taker_coin_htlc_pub.to_vec();
        let maker_coin = self.r().data.maker_coin.clone();
        !matches!(
            compute_dex_fee_with_taker_pubkey(
                self.net_cfg(),
                &self.taker_coin,
                &maker_coin,
                &self.taker_amount,
                &my_taker_coin_htlc_pub,
            ),
            DexFee::NoFee
        )
    }

    /// The places a swap resumed at `command` still needs in the chains of unconfirmed transactions: the fee and
    /// the payment it has not sent yet, and the QTUM places of its QRC20 coins until it finishes.
    fn remaining_chain_places(&self, command: &TakerSwapCommand) -> super::chain_places::SwapPlaces {
        use TakerSwapCommand::*;
        if matches!(command, Finish) {
            return super::chain_places::SwapPlaces::default();
        }
        let before_fee = matches!(command, Start | Negotiate | SendTakerFee);
        let before_payment =
            before_fee || matches!(command, WaitForMakerPayment | ValidateMakerPayment | SendTakerPayment);
        let fee = before_fee && self.r().taker_fee.is_none() && self.sends_dex_fee();
        let payment = before_payment && self.r().taker_payment.is_none();
        super::chain_places::SwapPlaces {
            maker_coin: u32::from(super::chain_places::is_qrc20(&self.maker_coin)),
            taker_coin: u32::from(fee)
                + u32::from(payment)
                + u32::from(super::chain_places::is_qrc20(&self.taker_coin)),
        }
    }

    /// Takes back, without a check, the places the swap resumed at `command` still needs.
    fn retake_chain_places(&self, command: &TakerSwapCommand) {
        let places = self.remaining_chain_places(command);
        super::chain_places::retake_swap_places(&self.ctx, self.uuid, &self.maker_coin, &self.taker_coin, places);
    }

    /// Releases the place of a send the swap recorded as accepted: the fee (a swap without a fee sends none) and
    /// the payment, both from the taker coin.
    fn release_chain_place_of(&self, event: &TakerSwapEvent) {
        let sent = match event {
            TakerSwapEvent::TakerFeeSent(tx) => !tx.tx_hex.is_empty(),
            TakerSwapEvent::TakerPaymentSent(_) => true,
            _ => false,
        };
        if sent {
            self.taker_coin.release_chain_place(self.uuid.as_bytes());
        }
    }

    /// Records, for a swap the kick-start is about to resume at `command`, whether that is the payment step
    /// (CRD ch.39 §39.11.5A), the claim step, or the wait for the spend of the taker payment (CRD ch.09 §9.10B B10).
    fn note_kick_start_command(&self, command: &TakerSwapCommand) {
        match command {
            TakerSwapCommand::SendTakerPayment => self.resumed_at_payment_step.store(true, Ordering::Relaxed),
            TakerSwapCommand::SpendMakerPayment => self.resumed_at_claim_step.store(true, Ordering::Relaxed),
            TakerSwapCommand::WaitForTakerPaymentSpend => self.resumed_at_spend_wait.store(true, Ordering::Relaxed),
            _ => (),
        }
    }

    /// The pre-check of CRD ch.39 R39.5.11 for a swap about to be resumed: the HTLC key held for each leg of a
    /// coin that derives it is the key whose public half the swap saved.
    fn check_rederived_htlc_keys(&self) -> Result<(), String> {
        let (maker_keypair, taker_keypair, maker_pub, taker_pub) = {
            let r = self.r();
            (
                r.my_maker_coin_htlc_keypair,
                r.my_taker_coin_htlc_keypair,
                r.my_maker_coin_htlc_pub,
                r.my_taker_coin_htlc_pub,
            )
        };
        check_held_htlc_key(&self.maker_coin, &self.uuid, &maker_keypair, &maker_pub)?;
        check_held_htlc_key(&self.taker_coin, &self.uuid, &taker_keypair, &taker_pub)
    }

    /// The HTLC key recovery uses for the maker payment, which the maker sent (CRD ch.39 R39.5.4).
    async fn recovery_maker_coin_key(
        &self,
        maker_payment: &[u8],
        stages: &RecoveryStages,
    ) -> Result<RecoveryHtlcKey, String> {
        let (per_swap_pubkey, per_swap_keypair, other_pubkey, secret_hash, saved_privkey, swap_unique_input) = {
            let r = self.r();
            (
                r.my_maker_coin_htlc_pub,
                r.my_maker_coin_htlc_keypair,
                r.other_maker_coin_htlc_pub,
                r.secret_hash.0.clone(),
                r.data.maker_coin_htlc_privkey,
                r.data.uuid.as_bytes().to_vec(),
            )
        };
        let (derived_keypair, saved_keypair) =
            recovery_key_pairs(&self.maker_coin, &swap_unique_input, per_swap_keypair, &saved_privkey)?;
        resolve_recovery_htlc_key(RecoveryKeyRequest {
            ctx: &self.ctx,
            coin: &self.maker_coin,
            owner: PaymentOwner::Other,
            per_swap_pubkey,
            derived_keypair,
            saved_keypair,
            other_pubkey: other_pubkey.as_slice(),
            time_lock: self.maker_payment_lock.load(Ordering::Relaxed) as u32,
            secret_hash: &secret_hash,
            payment_tx: maker_payment,
            stages,
        })
        .await
    }

    /// The HTLC key recovery uses for the taker payment, which this node sent (CRD ch.39 R39.5.4).
    async fn recovery_taker_coin_key(
        &self,
        taker_payment: &[u8],
        stages: &RecoveryStages,
    ) -> Result<RecoveryHtlcKey, String> {
        let (per_swap_pubkey, per_swap_keypair, other_pubkey, secret_hash, time_lock, saved_privkey, swap_unique_input) = {
            let r = self.r();
            (
                r.my_taker_coin_htlc_pub,
                r.my_taker_coin_htlc_keypair,
                r.other_taker_coin_htlc_pub,
                r.secret_hash.0.clone(),
                r.data.taker_payment_lock as u32,
                r.data.taker_coin_htlc_privkey,
                r.data.uuid.as_bytes().to_vec(),
            )
        };
        let (derived_keypair, saved_keypair) =
            recovery_key_pairs(&self.taker_coin, &swap_unique_input, per_swap_keypair, &saved_privkey)?;
        resolve_recovery_htlc_key(RecoveryKeyRequest {
            ctx: &self.ctx,
            coin: &self.taker_coin,
            owner: PaymentOwner::Mine,
            per_swap_pubkey,
            derived_keypair,
            saved_keypair,
            other_pubkey: other_pubkey.as_slice(),
            time_lock,
            secret_hash: &secret_hash,
            payment_tx: taker_payment,
            stages,
        })
        .await
    }

    /// The look of the recovery of a record that holds its confirmed claim (plan `legacy-claim-finality-and-fee-raise`,
    /// part 2), see [`recheck_confirmed_claim`]: the claim found is final at the swap's own maker-coin count
    /// ([`TakerSwap::claim_of_maker_payment_is_final`]), and the maker's refund by the rule of the maker's refund that
    /// the claim stage applies ([`TakerSwap::spend_of_maker_payment_is_final`]).
    async fn recheck_confirmed_claim(&self, stages: &RecoveryStages) -> Result<ClaimRecheck, String> {
        let (maker_payment, detection, confirmations) = {
            let r = self.r();
            (
                r.maker_payment.as_ref().map(|tx| tx.tx_hex.0.clone()),
                HtlcDetectionParams {
                    time_lock: self.maker_payment_lock.load(Ordering::Relaxed) as u32,
                    first_pub: r.other_maker_coin_htlc_pub.to_vec(),
                    second_pub: r.my_maker_coin_htlc_pub.to_vec(),
                    secret_hash: r.secret_hash.0.clone(),
                },
                std::cmp::max(1, r.data.maker_payment_confirmations),
            )
        };
        stages.enter(
            RecoveryStage::SearchSpend,
            &self.maker_coin,
            maker_payment.as_deref(),
            Some(detection),
        );
        recheck_confirmed_claim(
            self,
            RecheckTexts {
                confirmed: "Maker payment is spent and its claim is confirmed, swap is not recoverable",
                payment: "maker payment",
                counterparty: "maker",
            },
            |claim| async move {
                match self.claim_of_maker_payment_is_final(&claim, clock_secs()).await {
                    true => Ok(()),
                    false => Err(format!(
                        "it does not have the swap's {confirmations} confirmations, or they could not be read"
                    )),
                }
            },
            |refund| async move {
                match self.spend_of_maker_payment_is_final(&refund, clock_secs()).await {
                    true => Ok(()),
                    false => Err("it does not have a confirmation, or it could not be read".to_owned()),
                }
            },
        )
        .await
    }

    /// The read of the taker payment `taker_payment` before the recovery sends the claim again after its look found
    /// the maker payment unspent (follow-up to plan `legacy-claim-finality-and-fee-raise`, part 2): the spend search
    /// of the taker payment with the inputs of the taker's own refund-time read, bounded to [`OWN_REFUND_READ_SECS`].
    /// The answer is [`own_payment_allows_claim`]'s.
    async fn own_payment_before_claim_again(
        &self,
        taker_payment: &[u8],
        stages: &RecoveryStages,
    ) -> Result<(), String> {
        let (taker_payment_lock, my_pub, other_pub, secret_hash, start_block, swap_contract_address) = {
            let r = self.r();
            (
                r.data.taker_payment_lock as u32,
                r.my_taker_coin_htlc_pub,
                r.other_taker_coin_htlc_pub,
                r.secret_hash.0.clone(),
                r.data.taker_coin_start_block,
                r.data.taker_coin_swap_contract_address.clone(),
            )
        };
        stages.enter(
            RecoveryStage::SearchSpend,
            &self.taker_coin,
            Some(taker_payment),
            Some(HtlcDetectionParams {
                time_lock: taker_payment_lock,
                first_pub: my_pub.to_vec(),
                second_pub: other_pub.to_vec(),
                secret_hash: secret_hash.clone(),
            }),
        );
        // The read leads to a claim, so it needs two agreeing hosts also inside the relaxing scope of the recovery:
        // the scope around it relaxes nothing.
        let read = within(
            OneHostScope::watching(),
            self.taker_coin
                .search_for_swap_tx_spend_my(
                    taker_payment_lock,
                    my_pub.as_slice(),
                    other_pub.as_slice(),
                    &secret_hash,
                    taker_payment,
                    start_block,
                    &swap_contract_address,
                )
                .timeout_secs(OWN_REFUND_READ_SECS),
        )
        .await;
        own_payment_allows_claim(self.taker_coin.ticker(), "taker payment", read)
    }

    /// Recovers the swap's funds within [`RECOVER_FUNDS_TOTAL_BOUND`] (CRD ch.39 R39.5.5).
    pub async fn recover_funds(&self) -> Result<RecoveredSwap, String> {
        self.recover_funds_within(RECOVER_FUNDS_TOTAL_BOUND).await
    }

    /// [`TakerSwap::recover_funds`] with the total bound given, so a test can shorten it.
    pub(crate) async fn recover_funds_within(&self, bound: std::time::Duration) -> Result<RecoveredSwap, String> {
        self.recover_funds_traced(bound, Arc::new(RecoveryStages::default()))
            .await
    }

    /// [`TakerSwap::recover_funds_within`] with the stage tracker given, which holds afterwards what the recovery
    /// record needs (CRD ch.51 R101).
    pub(crate) async fn recover_funds_traced(
        &self,
        bound: std::time::Duration,
        stages: Arc<RecoveryStages>,
    ) -> Result<RecoveredSwap, String> {
        // CRD ch.51 §51.6G R100 item 9: a recovery that ends on an undetermined read says how to fix it.
        recover_within(bound, stages, |stages| async move {
            self.recover_funds_tracked(&stages).await
        })
        .await
        .map_err(with_fix_hint)
    }

    async fn recover_funds_tracked(&self, stages: &RecoveryStages) -> Result<RecoveredSwap, String> {
        if self.finished_at.load(Ordering::Relaxed) == 0 {
            if let Some(retry) = self.restored_claim_retry.as_ref() {
                return ERR!("{}", still_claiming_text(self.maker_coin.ticker(), retry));
            }
            return ERR!("Swap must be finished before recover funds attempt");
        }

        if self.r().taker_payment_refund.is_some() {
            return ERR!("Taker payment is refunded, swap is not recoverable");
        }

        // A record that holds its confirmed claim looks at the maker payment first (plan
        // `legacy-claim-finality-and-fee-raise`, part 2; it replaces the refusal of CRD ch.51 R135 item 3): the claim
        // found at the swap's count is refused as before, an unspent maker payment gets the claim again, and the
        // maker's final refund lets the taker payment be refunded. A refusal changes nothing (R76).
        let recheck = match self.maker_payment_spend_confirmed.load(Ordering::Relaxed) {
            true => Some(self.recheck_confirmed_claim(stages).await?),
            false => None,
        };
        let claim_again = recheck == Some(ClaimRecheck::SendAgain);
        // R135 item 4: a claim the record holds is sent again at the capped gas limit; with none, the normal one. The
        // claim sent again after the look of a confirmed claim is the ordinary send.
        let claim_step = match claim_again {
            true => None,
            false => self.r().maker_payment_spend.is_some().then_some(ClaimGasStep::CAP),
        };

        let maker_payment = match &self.r().maker_payment {
            Some(tx) => tx.tx_hex.0.clone(),
            None => return ERR!("No info about maker payment, swap is not recoverable"),
        };

        // have to do this because std::sync::RwLockReadGuard returned by r() is not Send,
        // so it can't be used across await
        let other_maker_coin_htlc_pub = self.r().other_maker_coin_htlc_pub;
        let other_taker_coin_htlc_pub = self.r().other_taker_coin_htlc_pub;
        let secret_hash = self.r().secret_hash.0.clone();
        let maker_coin_start_block = self.r().data.maker_coin_start_block;
        let maker_coin_swap_contract_address = self.r().data.maker_coin_swap_contract_address.clone();

        let taker_payment_lock = self.r().data.taker_payment_lock;
        let taker_coin_start_block = self.r().data.taker_coin_start_block;
        let taker_coin_swap_contract_address = self.r().data.taker_coin_swap_contract_address.clone();
        let my_taker_coin_htlc_pub = self.r().my_taker_coin_htlc_pub;

        // The HTLC key that rebuilds each payment's script is picked when the payment is first looked at:
        // the swap's own key, else the persistent key (CRD ch.39 R39.5.4).
        macro_rules! maker_payment_key {
            () => {
                try_s!(self.recovery_maker_coin_key(&maker_payment, stages).await)
            };
        }

        macro_rules! check_maker_payment_is_not_spent {
            // validate that maker payment is not spent
            ($maker_key:expr) => {
                stages.enter(
                    RecoveryStage::SearchSpend,
                    &self.maker_coin,
                    Some(&maker_payment),
                    Some(HtlcDetectionParams {
                        time_lock: self.maker_payment_lock.load(Ordering::Relaxed) as u32,
                        first_pub: other_maker_coin_htlc_pub.to_vec(),
                        second_pub: $maker_key.pubkey.to_vec(),
                        secret_hash: secret_hash.to_vec(),
                    }),
                );
                match self
                    .maker_coin
                    .search_for_swap_tx_spend_other(
                        self.maker_payment_lock.load(Ordering::Relaxed) as u32,
                        $maker_key.pubkey.as_slice(),
                        other_maker_coin_htlc_pub.as_slice(),
                        &secret_hash,
                        &maker_payment,
                        maker_coin_start_block,
                        &maker_coin_swap_contract_address,
                    )
                    .await
                {
                    Ok(Some(FoundSwapTxSpend::Spent(tx))) => {
                        // CRD ch.51 R117 item 3: a found spend that is a recorded transaction is answered.
                        if let Some(answer) = stages.answer_found(&self.uuid, &self.maker_coin, &tx) {
                            return answer;
                        }
                        return ERR!(
                            "Maker payment was already spent by {} tx {} (matched the {})",
                            self.maker_coin.ticker(),
                            spend_in_text(&tx),
                            $maker_key.kind.label()
                        );
                    },
                    Ok(Some(FoundSwapTxSpend::Refunded(tx))) => {
                        if let Some(answer) = stages.answer_found(&self.uuid, &self.maker_coin, &tx) {
                            return answer;
                        }
                        return ERR!(
                            "Maker payment was already refunded by {} (matched the {})",
                            refund_by_text(&tx, &format!("{} tx", self.maker_coin.ticker())),
                            $maker_key.kind.label()
                        );
                    },
                    // Only the sender's own read answers it (CRD ch.51, status note of 2026-12-19 after R118); the
                    // maker payment is the other side's.
                    Ok(Some(FoundSwapTxSpend::RefundedWithoutTx)) => {
                        return ERR!(
                            "Maker payment was already refunded on {} (matched the {})",
                            self.maker_coin.ticker(),
                            $maker_key.kind.label()
                        );
                    },
                    Err(e) => return ERR!("Error {} when trying to find maker payment spend", e),
                    Ok(None) => (), // payment is not spent, continue
                }
            };
        }

        let maybe_taker_payment = self.r().taker_payment.clone();
        let taker_payment = match maybe_taker_payment {
            Some(tx) => tx.tx_hex.0.clone(),
            None => {
                // R39.5.11(c): a derived key searches with the key it re-derives.
                let search_pub = try_s!(self.taker_coin_already_sent_pubkey(my_taker_coin_htlc_pub));
                stages.enter(
                    RecoveryStage::CheckPaymentSent,
                    &self.taker_coin,
                    None,
                    Some(HtlcDetectionParams {
                        time_lock: taker_payment_lock as u32,
                        first_pub: search_pub.to_vec(),
                        second_pub: other_taker_coin_htlc_pub.to_vec(),
                        secret_hash: secret_hash.to_vec(),
                    }),
                );
                let maybe_sent = try_s!(
                    self.taker_coin
                        .check_if_my_payment_sent_for_amount(
                            taker_payment_lock as u32,
                            search_pub.as_slice(),
                            other_taker_coin_htlc_pub.as_slice(),
                            &secret_hash,
                            taker_coin_start_block,
                            &taker_coin_swap_contract_address,
                            &self.taker_amount.to_decimal(),
                        )
                        .compat()
                        .await
                );
                match maybe_sent {
                    Some(tx) => tx.tx_hex(),
                    None => return ERR!("Taker payment is not found, swap is not recoverable"),
                }
            },
        };

        // The maker's refund of the maker payment is confirmed and the refund stage failed (the recoverable flag of such
        // a record): the taker payment is refunded as for any taker refund, after a real look at it, and the maker
        // payment is not claimed.
        // A record with a refund of the taker payment was refused above.
        // After the look of a confirmed claim (plan part 2) the look alone decides: the maker's final refund that it
        // found opens the refund on its own condition, and the flags above are not read.
        let refunds_own_payment = match recheck {
            Some(ClaimRecheck::RefundOwnPayment) => true,
            Some(ClaimRecheck::SendAgain) => false,
            None => self.refunds_after_maker_refund() && self.taker_payment_refund_failed.load(Ordering::Relaxed),
        };

        if (claim_again || self.r().taker_payment_spend.is_some()) && !refunds_own_payment {
            // The taker payment is read before anything is built: its refund stops the claim sent again.
            if claim_again {
                self.own_payment_before_claim_again(&taker_payment, stages).await?;
            }
            let maker_key = maker_payment_key!();
            // The look of a confirmed claim found the maker payment unspent already.
            if !claim_again {
                check_maker_payment_is_not_spent!(maker_key);
            }
            // has to do this because std::sync::RwLockReadGuard returned by r() is not Send,
            // so it can't be used across await
            let other_maker_coin_htlc_pub = self.r().other_maker_coin_htlc_pub;
            let (own_secret, recorded_claim) = (self.r().secret.0, self.r().maker_payment_spend.clone());
            let secret = match (claim_again, &recorded_claim) {
                (true, Some(recorded)) => {
                    secret_of_claim_again(&self.maker_coin, &secret_hash, &own_secret, &recorded.tx_hex).await?
                },
                (true, None) => return ERR!("The recorded claim of the maker payment is not known; nothing was built"),
                (false, _) => own_secret.to_vec(),
            };
            let maker_coin_swap_contract_address = self.r().data.maker_coin_swap_contract_address.clone();

            stages.enter(
                RecoveryStage::SpendOtherPayment,
                &self.maker_coin,
                Some(&maker_payment),
                None,
            );
            // CRD ch.51 R116, R117 item 4: a recovery preview stops here; a repeated recovery may answer a
            // recorded claim.
            if let Some(answer) = stages
                .before_send(
                    &self.uuid,
                    &self.maker_coin,
                    RecoveredSwapAction::SpentOtherPayment,
                    &maker_payment,
                )
                .await
            {
                return answer;
            }
            // A claim sent again on a coin whose claim is a UTXO-based transaction broadcasts the recorded bytes first.
            let recorded_bytes = recorded_claim.filter(|_| claim_again && self.maker_coin.claim_is_utxo_transaction());
            if let Some(recorded) = recorded_bytes {
                let ticker = self.maker_coin.ticker();
                match broadcast_recorded_claim(&self.maker_coin, &recorded, &self.uuid, "taker").await {
                    RecordedClaimSent::Taken(transaction) => {
                        return Ok(RecoveredSwap {
                            action: RecoveredSwapAction::SpentOtherPayment,
                            coin: ticker.to_string(),
                            transaction: *transaction,
                        })
                    },
                    RecordedClaimSent::InputSpent(text) => {
                        return ERR!(
                            "The {} node refused the recorded claim {:02x} of the maker payment: its input is spent, \
                             missing or in conflict on that node ({}); nothing was built, call again later",
                            ticker,
                            recorded.tx_hash,
                            text
                        )
                    },
                    RecordedClaimSent::BuildAnew(text) => info!(
                        "Swap {}: the recorded claim {:02x} of the {} maker payment was not taken ({}); a new claim is built",
                        id_for_log(&self.uuid),
                        recorded.tx_hash,
                        ticker,
                        text
                    ),
                }
            }
            let fut = send_legacy_claim(
                &self.maker_coin,
                LegacyClaimant::Taker,
                claim_step,
                &maker_payment,
                self.maker_payment_lock.load(Ordering::Relaxed) as u32,
                other_maker_coin_htlc_pub.as_slice(),
                &secret,
                maker_key.keypair.private().secret.as_slice(),
                &maker_coin_swap_contract_address,
            );

            let transaction = match fut.compat().await {
                Ok(t) => t,
                Err(err) => {
                    if let Some(tx) = err.get_tx() {
                        broadcast_p2p_tx_msg(
                            &self.ctx,
                            tx_helper_topic(self.maker_coin.ticker()),
                            &tx,
                            &self.p2p_privkey,
                            &self.node_key_pair,
                        );
                    }
                    stages.send_failed(
                        RecoveredSwapAction::SpentOtherPayment,
                        self.maker_coin.ticker(),
                        err.get_tx(),
                    );

                    return ERR!("{}", err.get_plain_text_format());
                },
            };

            return Ok(RecoveredSwap {
                action: RecoveredSwapAction::SpentOtherPayment,
                coin: self.maker_coin.ticker().to_string(),
                transaction,
            });
        }

        let taker_key = try_s!(self.recovery_taker_coin_key(&taker_payment, stages).await);
        stages.enter(
            RecoveryStage::SearchSpend,
            &self.taker_coin,
            Some(&taker_payment),
            Some(HtlcDetectionParams {
                time_lock: taker_payment_lock as u32,
                first_pub: taker_key.pubkey.to_vec(),
                second_pub: other_taker_coin_htlc_pub.to_vec(),
                secret_hash: secret_hash.to_vec(),
            }),
        );
        let taker_payment_spend = try_s!(
            self.taker_coin
                .search_for_swap_tx_spend_my(
                    taker_payment_lock as u32,
                    taker_key.pubkey.as_slice(),
                    other_taker_coin_htlc_pub.as_slice(),
                    &secret_hash,
                    &taker_payment,
                    taker_coin_start_block,
                    &taker_coin_swap_contract_address,
                )
                .await
        );

        match taker_payment_spend {
            Some(spend) => match spend {
                FoundSwapTxSpend::Spent(tx) if refunds_own_payment => ERR!(
                    "The {} taker payment was spent by tx {}, so it cannot be refunded; the maker's refund of the \
                     maker payment is confirmed, and nothing was built (matched the {})",
                    self.taker_coin.ticker(),
                    spend_in_text(&tx),
                    taker_key.kind.label()
                ),
                FoundSwapTxSpend::Spent(tx) => {
                    let maker_key = maker_payment_key!();
                    check_maker_payment_is_not_spent!(maker_key);
                    let recovery_secret_hash = self.r().secret_hash.0.clone();
                    let secret = try_s!(spend_secret(&self.taker_coin, &recovery_secret_hash, &tx.tx_hex()).await);

                    stages.enter(
                        RecoveryStage::SpendOtherPayment,
                        &self.maker_coin,
                        Some(&maker_payment),
                        None,
                    );
                    // CRD ch.51 R116, R117 item 4: a recovery preview stops here; a repeated recovery may answer a
                    // recorded claim.
                    if let Some(answer) = stages
                        .before_send(
                            &self.uuid,
                            &self.maker_coin,
                            RecoveredSwapAction::SpentOtherPayment,
                            &maker_payment,
                        )
                        .await
                    {
                        return answer;
                    }
                    let fut = send_legacy_claim(
                        &self.maker_coin,
                        LegacyClaimant::Taker,
                        claim_step,
                        &maker_payment,
                        self.maker_payment_lock.load(Ordering::Relaxed) as u32,
                        other_maker_coin_htlc_pub.as_slice(),
                        &secret,
                        maker_key.keypair.private().secret.as_slice(),
                        &maker_coin_swap_contract_address,
                    );

                    let transaction = match fut.compat().await {
                        Ok(t) => t,
                        Err(err) => {
                            if let Some(tx) = err.get_tx() {
                                broadcast_p2p_tx_msg(
                                    &self.ctx,
                                    tx_helper_topic(self.maker_coin.ticker()),
                                    &tx,
                                    &self.p2p_privkey,
                                    &self.node_key_pair,
                                );
                            }
                            stages.send_failed(
                                RecoveredSwapAction::SpentOtherPayment,
                                self.maker_coin.ticker(),
                                err.get_tx(),
                            );

                            return ERR!("{}", err.get_plain_text_format());
                        },
                    };

                    Ok(RecoveredSwap {
                        action: RecoveredSwapAction::SpentOtherPayment,
                        coin: self.maker_coin.ticker().to_string(),
                        transaction,
                    })
                },
                FoundSwapTxSpend::Refunded(tx) => {
                    // CRD ch.51 R117 item 3: a found refund that is a recorded transaction is answered.
                    if let Some(answer) = stages.answer_found(&self.uuid, &self.taker_coin, &tx) {
                        return answer;
                    }
                    ERR!(
                        "Taker payment has been refunded already by {} (matched the {})",
                        refund_by_text(&tx, "transaction"),
                        taker_key.kind.label()
                    )
                },
                // CRD ch.51, status note of 2026-12-19 after R118, item 5: the contract shows the refund and no node
                // returned its transaction; answered as a refunded swap, nothing is looked up, signed or sent.
                FoundSwapTxSpend::RefundedWithoutTx => ERR!(
                    "Taker payment has been refunded already; the swap contract shows the refund and no node returned \
                     its transaction (matched the {})",
                    taker_key.kind.label()
                ),
            },
            None => {
                if now_ms() / 1000 < self.r().data.taker_payment_lock + 3700 {
                    return ERR!(
                        "Too early to refund, wait until {} (matched the {})",
                        self.r().data.taker_payment_lock + 3700,
                        taker_key.kind.label()
                    );
                }

                // R39.5.13: a coin whose refund waits for the chain's median time past is asked now; any
                // other coin answers at once without a read.
                stages.enter(
                    RecoveryStage::CheckRefundGate,
                    &self.taker_coin,
                    Some(&taker_payment),
                    None,
                );
                match self
                    .taker_coin
                    .refund_gate_closed_note(taker_payment_lock)
                    .compat()
                    .await
                {
                    Ok(None) => (),
                    Ok(Some(note)) => {
                        return ERR!("Too early to refund, {} (matched the {})", note, taker_key.kind.label());
                    },
                    Err(e) => {
                        return ERR!(
                            "Cannot tell whether the chain allows the refund yet, nothing was sent: {} (matched the {})",
                            e,
                            taker_key.kind.label()
                        );
                    },
                }

                stages.enter(
                    RecoveryStage::RefundMyPayment,
                    &self.taker_coin,
                    Some(&taker_payment),
                    None,
                );
                // CRD ch.51 R116, R117 item 4: a recovery preview stops here; a repeated recovery may answer a
                // recorded refund.
                if let Some(answer) = stages
                    .before_send(
                        &self.uuid,
                        &self.taker_coin,
                        RecoveredSwapAction::RefundedMyPayment,
                        &taker_payment,
                    )
                    .await
                {
                    return answer;
                }
                let fut = self.taker_coin.send_taker_refunds_payment(
                    &taker_payment,
                    taker_payment_lock as u32,
                    other_taker_coin_htlc_pub.as_slice(),
                    &secret_hash,
                    taker_key.keypair.private().secret.as_slice(),
                    &taker_coin_swap_contract_address,
                );

                let transaction = match fut.compat().await {
                    Ok(t) => t,
                    Err(err) => {
                        if let Some(tx) = err.get_tx() {
                            broadcast_p2p_tx_msg(
                                &self.ctx,
                                tx_helper_topic(self.taker_coin.ticker()),
                                &tx,
                                &self.p2p_privkey,
                                &self.node_key_pair,
                            );
                        }
                        stages.send_failed(
                            RecoveredSwapAction::RefundedMyPayment,
                            self.taker_coin.ticker(),
                            err.get_tx(),
                        );

                        return ERR!("{:?}", err.get_plain_text_format());
                    },
                };

                Ok(RecoveredSwap {
                    action: RecoveredSwapAction::RefundedMyPayment,
                    coin: self.taker_coin.ticker().to_string(),
                    transaction,
                })
            },
        }
    }
}

impl AtomicSwap for TakerSwap {
    fn locked_amount(&self) -> Vec<LockedAmount> {
        // A finished swap reserves nothing, whatever it did or did not send.
        //
        // The checks below ask only whether a transaction was sent, so a swap
        // that ended without sending one — a failed negotiation, for instance —
        // answers "not sent yet" forever and keeps reserving its full volume.
        // That reservation is subtracted from `max_taker_vol`, so every such
        // swap permanently shrank the tradable balance until restart, the
        // registry of running swaps being in-memory only.
        if self.finished_at.load(Ordering::Relaxed) > 0 {
            return Vec::new();
        }

        let mut result = Vec::new();

        // if taker fee is not sent yet it must be virtually locked
        let taker_fee_amount = dex_fee_amount_from_taker_coin(
            self.net_cfg(),
            &self.taker_coin,
            &self.r().data.maker_coin,
            &self.taker_amount,
        );
        // CRD ch.18 D18.11.13 (b), decided 2027-01-02, reading (i): a fee to send the taker fee that names a paying
        // Tendermint token counts toward the token's platform coin, with the amount as recorded.
        let trade_fee = payment_fee_as_reserved(
            &self.taker_coin,
            self.r().data.fee_to_send_taker_fee.clone().map(TradeFee::from),
        );
        if self.r().taker_fee.is_none() {
            result.push(LockedAmount {
                coin: self.taker_coin.ticker().to_owned(),
                amount: taker_fee_amount,
                trade_fee,
            });
        }

        // if taker payment is not sent yet it must be virtually locked
        if self.r().taker_payment.is_none() {
            let trade_fee = payment_fee_as_reserved(
                &self.taker_coin,
                self.r().data.taker_payment_trade_fee.clone().map(TradeFee::from),
            );
            result.push(LockedAmount {
                coin: self.taker_coin.ticker().to_owned(),
                amount: self.taker_amount.clone(),
                trade_fee,
            });
        }

        // if maker payment is not spent yet the `MakerPaymentSpend` tx fee must be virtually locked
        if self.r().maker_payment_spend.is_none() {
            let trade_fee = self.r().data.maker_payment_spend_trade_fee.clone().map(TradeFee::from);
            result.push(LockedAmount {
                coin: self.maker_coin.ticker().to_owned(),
                amount: 0.into(),
                trade_fee,
            });
        }

        result
    }

    fn uuid(&self) -> &Uuid { &self.uuid }

    fn maker_coin(&self) -> &str { self.maker_coin.ticker() }

    fn taker_coin(&self) -> &str { self.taker_coin.ticker() }

    fn claim_requests(&self) -> Option<&ClaimRequests> { Some(&self.claim_requests) }
}

pub struct TakerSwapPreparedParams {
    dex_fee: MmNumber,
    fee_to_send_dex_fee: TradeFee,
    taker_payment_trade_fee: TradeFee,
    maker_payment_spend_trade_fee: TradeFee,
    /// The premium a version-two taker funding holds on top of the volume and the dex fee (see
    /// [`taker_order_funding_premium`]); zero for a legacy swap. The balance check asks for it with the volume.
    funding_premium: MmNumber,
}

/// The premium the taker funding of an order of `my_coin` for `other_coin` holds, estimated at order time.
///
/// When this node's own decision for a new order of the pair is version two (`new_order_swap_version`), it is the
/// taker's fee of the spend of the funding into the taker payment, read with the coin's own fee policy, the same read a
/// version-two swap start makes for the premium. Otherwise it is zero, as a legacy swap has no funding. Version two runs
/// here only for a standard UTXO coin, so any other coin gets zero.
async fn taker_order_funding_premium(
    ctx: &MmArc,
    my_coin: &MmCoinEnum,
    other_coin: &MmCoinEnum,
) -> MmResult<MmNumber, TradePreimageError> {
    if new_order_swap_version(ctx, my_coin, other_coin).version != TPU_SWAP_VERSION {
        return Ok(MmNumber::default());
    }
    match my_coin {
        MmCoinEnum::UtxoCoin(coin) => coin.taker_funding_spend_fee_v2().await.map(MmNumber::from),
        _ => Ok(MmNumber::default()),
    }
}

/// The amount whose send fee is estimated at order time for a taker order of `volume` of `my_coin` for `other_coin`.
///
/// When this node's own decision for a new order of the pair is version two (`new_order_swap_version`, the decision
/// that sets the order's tag; it reads both coins alike), the amount is what the taker funding holds: the volume, the
/// dex fee's total spend, from the pubkey-blind version-two dex fee, before the swap's own key is known, and the
/// `funding_premium` (see [`taker_order_funding_premium`]). If the other side turns the match into a legacy swap, this
/// estimate is the higher one. Otherwise the amount is the volume, as for a legacy swap.
fn taker_order_send_amount(
    ctx: &MmArc,
    my_coin: &MmCoinEnum,
    other_coin: &MmCoinEnum,
    volume: &MmNumber,
    funding_premium: &MmNumber,
) -> MmNumber {
    if new_order_swap_version(ctx, my_coin, other_coin).version != TPU_SWAP_VERSION {
        return volume.clone();
    }
    let net_cfg = net_config_or_panic(ctx.netid());
    let dex_fee = compute_dex_fee_v2_from_coin(net_cfg, &**my_coin, other_coin.ticker(), volume);
    &(volume + &dex_fee.total_spend_amount()) + funding_premium
}

/// Checks the balances of a taker swap of `volume` of `my_coin` for `other_coin`.
///
/// `mode` says how the balances and the allowance are read (CRD ch.35, status note of 2026-12-27 after T35.69, item 4).
/// A [`FeeApproxStage::StartSwap`] stage always reads fresh, whatever `mode` says.
#[allow(clippy::too_many_arguments)]
pub async fn check_balance_for_taker_swap(
    ctx: &MmArc,
    my_coin: &MmCoinEnum,
    other_coin: &MmCoinEnum,
    volume: MmNumber,
    swap_uuid: Option<&Uuid>,
    prepared_params: Option<TakerSwapPreparedParams>,
    stage: FeeApproxStage,
    mode: ReadMode,
) -> CheckBalanceResult<()> {
    // Item 1: a swap start never reads from the cache, even when a caller passes the cached mode by mistake.
    let mode = if matches!(stage, FeeApproxStage::StartSwap) {
        ReadMode::Fresh
    } else {
        mode
    };
    let params = match prepared_params {
        Some(params) => params,
        None => {
            let net_cfg = net_config_or_panic(ctx.netid());
            let dex_fee = dex_fee_amount_from_taker_coin(net_cfg, my_coin, other_coin.ticker(), &volume);
            // CRD ch.57, status note of 2026-12-31 after R57.5.3b, item 6: the gas of the taker-fee send is an
            // order-time figure in every check but that of a swap start, also in the check of `buy` and `sell`, whose
            // balances read fresh (decision D9): it is no balance read, and nothing is signed with it.
            let send_fee_mode = if matches!(stage, FeeApproxStage::StartSwap) {
                ReadMode::Fresh
            } else {
                ReadMode::Cached
            };
            let fee_to_send_dex_fee = my_coin
                .get_fee_to_send_taker_fee_by_mode(dex_fee.to_decimal(), stage.clone(), send_fee_mode)
                .await
                .mm_err(|e| CheckBalanceError::from_trade_preimage_error(e, my_coin.ticker()))?;
            let funding_premium = taker_order_funding_premium(ctx, my_coin, other_coin)
                .await
                .mm_err(|e| CheckBalanceError::from_trade_preimage_error(e, my_coin.ticker()))?;
            let send_amount = taker_order_send_amount(ctx, my_coin, other_coin, &volume, &funding_premium);
            let preimage_value = TradePreimageValue::Exact(send_amount.to_decimal());
            let taker_payment_trade_fee = my_coin
                .get_sender_trade_fee_by_mode(preimage_value, stage.clone(), mode)
                .await
                .mm_err(|e| CheckBalanceError::from_trade_preimage_error(e, my_coin.ticker()))?;
            let maker_payment_spend_trade_fee = other_coin
                .get_receiver_trade_fee(stage)
                .compat()
                .await
                .mm_err(|e| CheckBalanceError::from_trade_preimage_error(e, other_coin.ticker()))?;
            TakerSwapPreparedParams {
                dex_fee,
                fee_to_send_dex_fee,
                taker_payment_trade_fee,
                maker_payment_spend_trade_fee,
                funding_premium,
            }
        },
    };

    let taker_fee = TakerFeeAdditionalInfo {
        dex_fee: params.dex_fee,
        fee_to_send_dex_fee: params.fee_to_send_dex_fee,
    };

    // A version-two taker funding holds the premium on top of the volume, so the balance must cover both.
    let volume = &volume + &params.funding_premium;
    check_my_coin_balance_for_swap(
        ctx,
        my_coin,
        swap_uuid,
        volume,
        params.taker_payment_trade_fee,
        Some(taker_fee),
        mode,
    )
    .await?;
    if !params.maker_payment_spend_trade_fee.paid_from_trading_vol {
        check_other_coin_balance_for_swap(ctx, other_coin, swap_uuid, params.maker_payment_spend_trade_fee, mode)
            .await?;
    }
    Ok(())
}

pub struct TakerTradePreimage {
    /// The fee is paid per swap concerning the `base` coin.
    pub base_coin_fee: TradeFee,
    /// The fee is paid per swap concerning the `rel` coin.
    pub rel_coin_fee: TradeFee,
    /// The dex fee to be paid by taker coin.
    pub taker_fee: TradeFee,
    /// The miner fee is paid to send the dex fee.
    pub fee_to_send_taker_fee: TradeFee,
    /// The fee of the spend of the taker funding into the taker payment, in the taker coin: the premium the funding
    /// holds ([`taker_order_funding_premium`]). Only for a pair whose order this node tags version two; `None`
    /// otherwise.
    pub fee_to_spend_taker_funding: Option<TradeFee>,
}

pub async fn taker_swap_trade_preimage(
    ctx: &MmArc,
    req: TradePreimageRequest,
    base_coin: MmCoinEnum,
    rel_coin: MmCoinEnum,
) -> TradePreimageRpcResult<TakerTradePreimage> {
    if let Some(coin) = untradable_coin_ticker(&base_coin, &rel_coin) {
        return MmError::err(TradePreimageRpcError::TradingNotSupported { coin });
    }
    // CRD ch.05 R37: a pair whose swap key is not the key it pays from is refused before any balance check.
    if let Some(mismatch) = swap_key_mismatch(ctx, &base_coin, &rel_coin) {
        return MmError::err(TradePreimageRpcError::from(mismatch));
    }
    let action = req
        .swap_method
        .to_taker_action()
        .map_to_mm(TradePreimageRpcError::InternalError)?;
    let (my_coin, other_coin) = match action {
        TakerAction::Sell => (base_coin.clone(), rel_coin.clone()),
        TakerAction::Buy => (rel_coin.clone(), base_coin.clone()),
    };
    let my_coin_ticker = my_coin.ticker();
    let other_coin_ticker = other_coin.ticker();

    if req.max {
        return MmError::err(TradePreimageRpcError::InvalidParam {
            param: "max".to_owned(),
            reason: "'max' cannot be used with 'sell' or 'buy' method".to_owned(),
        });
    }

    // Plan `swap-minimum-for-claim-fee`, part 1: the preview refuses what `buy` and `sell` refuse, a whole volume below
    // the least one for the claim fee of the coins.
    let claim_fee_limit = order_claim_fee_limit(ctx, &base_coin, &rel_coin, &req.price)
        .await
        .map_to_mm(TradePreimageRpcError::from)?;
    let min_volume_checked = match &claim_fee_limit {
        Some(limit) => {
            limit.check_volume(&req.volume).map_to_mm(TradePreimageRpcError::from)?;
            Some(req.volume.clone())
        },
        None => None,
    };
    // CRD ch.60 R60.6.7 item 3: the preview applies the pre-trade spend-safety check of an order with the
    // default minimum volume, as the order the preview describes would carry; where a limit applies, of the whole
    // volume.
    check_pre_trade_spend_safety(ctx, &base_coin, &rel_coin, min_volume_checked, &req.price)
        .await
        .map_to_mm(TradePreimageRpcError::from)?;

    let base_amount = req.volume.clone();
    let rel_amount = &req.price * &req.volume;

    let stage = FeeApproxStage::TradePreimage;
    let my_coin_volume = match action {
        TakerAction::Sell => base_amount.clone(),
        TakerAction::Buy => rel_amount.clone(),
    };

    let net_cfg = net_config_or_panic(ctx.netid());
    let dex_amount = dex_fee_amount_from_taker_coin(net_cfg, &my_coin, other_coin_ticker, &my_coin_volume);
    let taker_fee = TradeFee {
        coin: my_coin_ticker.to_owned(),
        amount: dex_amount.clone(),
        paid_from_trading_vol: false,
    };

    // CRD ch.57, status note of 2026-12-31 after R57.5.3b, item 6: `trade_preimage` takes the gas of the taker-fee
    // send through the cache, as it reads its sender fee below.
    let fee_to_send_taker_fee = my_coin
        .get_fee_to_send_taker_fee_by_mode(dex_amount.to_decimal(), stage.clone(), ReadMode::Cached)
        .await
        .mm_err(|e| TradePreimageRpcError::from_trade_preimage_error(e, my_coin_ticker))?;

    // CRD ch.35, status note of 2026-12-27 after T35.69, item 4: `trade_preimage` reads through the cache. The
    // estimate is the one the balance check below gets, so the preview and `buy`/`sell` ask for the same amount.
    let funding_premium = taker_order_funding_premium(ctx, &my_coin, &other_coin)
        .await
        .mm_err(|e| TradePreimageRpcError::from_trade_preimage_error(e, my_coin_ticker))?;
    // The premium is its own fee of the answer for a pair whose order this node tags version two, the decision of
    // `taker_order_funding_premium`; the balance check below counts it once, with the volume.
    let fee_to_spend_taker_funding = (new_order_swap_version(ctx, &my_coin, &other_coin).version == TPU_SWAP_VERSION)
        .then(|| TradeFee {
            coin: my_coin_ticker.to_owned(),
            amount: funding_premium.clone(),
            paid_from_trading_vol: false,
        });
    let send_amount = taker_order_send_amount(ctx, &my_coin, &other_coin, &my_coin_volume, &funding_premium);
    let preimage_value = TradePreimageValue::Exact(send_amount.to_decimal());
    let my_coin_trade_fee = my_coin
        .get_sender_trade_fee_by_mode(preimage_value, stage.clone(), ReadMode::Cached)
        .await
        .mm_err(|e| TradePreimageRpcError::from_trade_preimage_error(e, my_coin_ticker))?;
    let other_coin_trade_fee = other_coin
        .get_receiver_trade_fee(stage.clone())
        .compat()
        .await
        .mm_err(|e| TradePreimageRpcError::from_trade_preimage_error(e, other_coin_ticker))?;

    let prepared_params = TakerSwapPreparedParams {
        dex_fee: dex_amount,
        fee_to_send_dex_fee: fee_to_send_taker_fee.clone(),
        taker_payment_trade_fee: my_coin_trade_fee.clone(),
        maker_payment_spend_trade_fee: other_coin_trade_fee.clone(),
        funding_premium,
    };
    check_balance_for_taker_swap(
        ctx,
        &my_coin,
        &other_coin,
        my_coin_volume.clone(),
        None,
        Some(prepared_params),
        stage,
        ReadMode::Cached,
    )
    .await
    .mm_err(Into::into)?;

    let conf_settings = OrderConfirmationsSettings {
        base_confs: base_coin.required_confirmations(),
        base_nota: base_coin.requires_notarization(),
        rel_confs: rel_coin.required_confirmations(),
        rel_nota: rel_coin.requires_notarization(),
    };
    let our_public_id = ctx.public_id().expect("!ctx.public_id()");
    let order_builder = TakerOrderBuilder::new(&base_coin, &rel_coin)
        .with_base_amount(base_amount)
        .with_rel_amount(rel_amount)
        .with_action(action.clone())
        .with_match_by(MatchBy::Any)
        .with_conf_settings(conf_settings)
        .with_sender_pubkey(H256Json::from(our_public_id.bytes));
    let _ = order_builder.build().map_to_mm(|e| {
        TradePreimageRpcError::from_taker_order_build_error(
            e,
            &req.base,
            &req.rel,
            base_coin.decimals(),
            rel_coin.decimals(),
        )
    })?;

    let (base_coin_fee, rel_coin_fee) = match action {
        TakerAction::Sell => (my_coin_trade_fee, other_coin_trade_fee),
        TakerAction::Buy => (other_coin_trade_fee, my_coin_trade_fee),
    };
    Ok(TakerTradePreimage {
        base_coin_fee,
        rel_coin_fee,
        taker_fee,
        fee_to_send_taker_fee,
        fee_to_spend_taker_funding,
    })
}

#[derive(Deserialize)]
struct MaxTakerVolRequest {
    coin: String,
    trade_with: Option<String>,
}

#[derive(Deserialize)]
pub struct MaxTakerVolV2Request {
    coin: String,
    trade_with: Option<String>,
}

#[derive(Deserialize)]
pub struct MinTradingVolV2Request {
    coin: String,
}

#[derive(Serialize)]
pub struct TradingVolumeResponse {
    coin: String,
    #[serde(flatten)]
    amount: DetailedAmount,
}

#[derive(Display, Serialize, SerializeErrorType)]
#[serde(tag = "error_type", content = "error_data")]
pub enum TradingRpcError {
    #[display(fmt = "No such coin: {}", coin)]
    NoSuchCoin { coin: String },
    /// The coin cannot trade, so it has no taker volume: a TRON coin whose coins-config entry says `wallet_only`, or
    /// any TRON coin while `coins::TRON_SWAPS_AVAILABLE` is `false` (CRD ch.21 R21.10B.9). Only `max_taker_vol`
    /// answers it.
    #[display(fmt = "Coin {} is wallet only", coin)]
    CoinIsWalletOnly { coin: String },
    #[display(fmt = "Internal error: {}", _0)]
    Internal(String),
}

impl HttpStatusCode for TradingRpcError {
    fn status_code(&self) -> StatusCode {
        match self {
            TradingRpcError::NoSuchCoin { .. } | TradingRpcError::CoinIsWalletOnly { .. } => StatusCode::BAD_REQUEST,
            TradingRpcError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

pub async fn max_taker_vol_v2(
    ctx: MmArc,
    req: MaxTakerVolV2Request,
) -> MmResult<TradingVolumeResponse, TradingRpcError> {
    let scope_ctx = ctx.clone();
    with_caller(
        RequestCaller::MaxVolume,
        with_request_fee_scope(&scope_ctx, max_taker_vol_v2_impl(ctx, req)),
    )
    .await
}

async fn max_taker_vol_v2_impl(
    ctx: MmArc,
    req: MaxTakerVolV2Request,
) -> MmResult<TradingVolumeResponse, TradingRpcError> {
    let coin = lp_coinfind(&ctx, &req.coin)
        .await
        .map_to_mm(TradingRpcError::Internal)?
        .or_mm_err(|| TradingRpcError::NoSuchCoin { coin: req.coin.clone() })?;
    // A TRON coin that cannot trade (its entry says `wallet_only`, or TRON swaps are off) has no taker volume (CRD
    // ch.21 R21.10B.9). Refused with the typed wallet-only answer, as on `max_maker_vol` and `trade_preimage`,
    // before the balance and the fee figure are asked from the coin. `trade_with` is only a ticker for the DEX fee
    // rate: no figure is asked from that coin.
    if is_tron_ticker_without_swaps(&ctx, &req.coin) {
        return MmError::err(TradingRpcError::CoinIsWalletOnly { coin: req.coin });
    }
    let other_coin = req.trade_with.as_ref().unwrap_or(&req.coin);
    let max_vol =
        match calc_max_taker_vol(&ctx, &coin, other_coin, FeeApproxStage::TradePreimage, ReadMode::Cached).await {
            Ok(max_vol) => max_vol,
            Err(e) if e.get_inner().not_sufficient_balance() => {
                warn!("{}", e);
                MmNumber::from(0)
            },
            Err(e) => return MmError::err(TradingRpcError::Internal(e.to_string())),
        };

    // The answer shows the volume at the coin's decimals; `amount_fraction` and `amount_rat` stay exact.
    Ok(TradingVolumeResponse {
        coin: coin.ticker().to_owned(),
        amount: DetailedAmount::from(max_vol).with_decimal_truncated(coin.decimals()),
    })
}

pub async fn min_trading_vol_v2(
    ctx: MmArc,
    req: MinTradingVolV2Request,
) -> MmResult<TradingVolumeResponse, TradingRpcError> {
    let coin = lp_coinfind(&ctx, &req.coin)
        .await
        .map_to_mm(TradingRpcError::Internal)?
        .or_mm_err(|| TradingRpcError::NoSuchCoin { coin: req.coin.clone() })?;
    // A minimum is a requirement: its decimal member is rounded up at the coin's decimals.
    Ok(TradingVolumeResponse {
        coin: req.coin,
        amount: DetailedAmount::from(coin.min_trading_vol()).with_decimal_rounded_up(coin.decimals()),
    })
}

pub async fn max_taker_vol(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let scope_ctx = ctx.clone();
    with_caller(
        RequestCaller::MaxVolume,
        with_request_fee_scope(&scope_ctx, max_taker_vol_impl(ctx, req)),
    )
    .await
}

async fn max_taker_vol_impl(ctx: MmArc, req: Json) -> Result<Response<Vec<u8>>, String> {
    let req: MaxTakerVolRequest = try_s!(json::from_value(req));
    let coin = match lp_coinfind(&ctx, &req.coin).await {
        Ok(Some(t)) => t,
        Ok(None) => return ERR!("No such coin: {}", req.coin),
        Err(err) => return ERR!("!lp_coinfind({}): {}", req.coin, err),
    };
    // As in the versioned form: a TRON coin that cannot trade has no taker volume.
    if is_tron_ticker_without_swaps(&ctx, &req.coin) {
        return ERR!("Coin {} is wallet only", req.coin);
    }
    let other_coin = req.trade_with.as_ref().unwrap_or(&req.coin);
    let fut = calc_max_taker_vol(&ctx, &coin, other_coin, FeeApproxStage::TradePreimage, ReadMode::Cached);
    let max_vol = match fut.await {
        Ok(max_vol) => max_vol,
        Err(e) if e.get_inner().not_sufficient_balance() => {
            warn!("{}", e);
            MmNumber::from(0)
        },
        Err(err) => {
            return ERR!("{}", err);
        },
    };

    let res = try_s!(json::to_vec(&json!({
        "result": max_vol.to_fraction(),
        "coin": coin.ticker(),
    })));
    Ok(try_s!(Response::builder().body(res)))
}

/// If we want to calculate the maximum taker volume, we should solve the following equation:
/// `max_vol = balance - locked_amount - trade_fee(max_vol) - fee_to_send_taker_fee(dex_fee(max_vol)) - dex_fee(max_vol)`
///
/// 1) If the `trade_fee` and `fee_to_send_taker_fee` should be paid in base coin, the equation can be simplified:
///    `max_vol = balance - locked_amount - dex_fee(max_vol)`,
///    where we can calculate the exact `max_vol` since the function inverse to `dex_fee(x)` can be obtained.
///
/// 2) Otherwise we cannot express the `max_vol` from the equation above, but we can find smallest of the largest `max_vol`.
///    It means if we find the largest `trade_fee` and `fee_to_send_taker_fee` values and pass them into the equation, we will get:
///    `min_max_vol = balance - locked_amount - max_trade_fee - max_fee_to_send_taker_fee - dex_fee(max_vol)`
///    and then `min_max_vol` can be calculated as in the first case.
///
/// Please note the following condition is satisfied for any `x` and `y`:
/// `if x < y then trade_fee(x) <= trade_fee(y) and fee_to_send_taker_fee(x) <= fee_to_send_taker_fee(y) and dex_fee(x) <= dex_fee(y)`
/// Let `real_max_vol` is a real desired volume.
/// Performing the following steps one by one, we will get an approximate maximum volume:
/// - `max_possible = balance - locked_amount` is a largest possible max volume. Hint, we've replaced unknown subtracted `trade_fee`, `fee_to_send_taker_fee`, `dex_fee` variables with zeros.
/// - `max_trade_fee = trade_fee(max_possible)` is a largest possible `trade_fee` value.
/// - `max_possible_2 = balance - locked_amount - max_trade_fee` is more accurate max volume than `max_possible`. Please note `real_max_vol <= max_possible_2 <= max_possible`.
/// - `max_dex_fee = dex_fee(max_possible_2)` is an intermediate value that will be passed into the `fee_to_send_taker_fee`.
/// - `max_fee_to_send_taker_fee = fee_to_send_taker_fee(max_dex_fee)`
///
/// After that `min_max_vol = balance - locked_amount - max_trade_fee - max_fee_to_send_taker_fee - dex_fee(max_vol)` can be solved as in the first case.
///
/// `mode` says how the balance and the allowance are read (CRD ch.35, status note of 2026-12-27 after T35.69, item 4).
pub async fn calc_max_taker_vol(
    ctx: &MmArc,
    coin: &MmCoinEnum,
    other_coin: &str,
    stage: FeeApproxStage,
    mode: ReadMode,
) -> CheckBalanceResult<MmNumber> {
    let my_coin = coin.ticker();
    let balance: MmNumber = coin
        .my_spendable_balance_by_mode(mode)
        .compat()
        .await
        .mm_err(Into::into)?
        .into();
    let locked = get_locked_amount(ctx, my_coin);
    let min_tx_amount = MmNumber::from(coin.min_tx_amount());

    let max_possible = &balance - &locked;
    let preimage_value = TradePreimageValue::UpperBound(max_possible.to_decimal());
    let max_trade_fee = coin
        .get_sender_trade_fee_by_mode(preimage_value, stage.clone(), mode)
        .await
        .mm_err(|e| CheckBalanceError::from_trade_preimage_error(e, my_coin))?;

    let net_cfg = net_config_or_panic(ctx.netid());

    let max_vol = if my_coin == max_trade_fee.coin {
        // second case
        let max_possible_2 = &max_possible - &max_trade_fee.amount;
        let max_dex_fee = dex_fee_amount_from_taker_coin(net_cfg, coin, other_coin, &max_possible_2);
        let max_fee_to_send_taker_fee = coin
            .get_fee_to_send_taker_fee_by_mode(max_dex_fee.to_decimal(), stage, mode)
            .await
            .mm_err(|e| CheckBalanceError::from_trade_preimage_error(e, my_coin))?;
        let min_max_possible = &max_possible_2 - &max_fee_to_send_taker_fee.amount;

        debug!(
            "max_taker_vol case 2: min_max_possible {:?}, balance {:?}, locked {:?}, max_trade_fee {:?}, max_dex_fee {:?}, max_fee_to_send_taker_fee {:?}",
            min_max_possible.to_fraction(),
            balance.to_fraction(),
            locked.to_fraction(),
            max_trade_fee.amount.to_fraction(),
            max_dex_fee.to_fraction(),
            max_fee_to_send_taker_fee.amount.to_fraction()
        );
        max_taker_vol_from_available(net_cfg, min_max_possible, my_coin, other_coin, &min_tx_amount).mm_err(|e| {
            CheckBalanceError::from_max_taker_vol_error(e, my_coin.to_owned(), coin.decimals(), locked.to_decimal())
        })?
    } else {
        // first case
        debug!(
            "max_taker_vol case 1: balance {:?}, locked {:?}",
            balance.to_fraction(),
            locked.to_fraction()
        );
        max_taker_vol_from_available(net_cfg, max_possible, my_coin, other_coin, &min_tx_amount).mm_err(|e| {
            CheckBalanceError::from_max_taker_vol_error(e, my_coin.to_owned(), coin.decimals(), locked.to_decimal())
        })?
    };
    // do not check if `max_vol < min_tx_amount`, because it is checked within `max_taker_vol_from_available` already
    Ok(max_vol)
}

#[derive(Debug)]
pub struct MaxTakerVolumeLessThanDust {
    pub max_vol: MmNumber,
    pub min_tx_amount: MmNumber,
}

pub fn max_taker_vol_from_available(
    net_cfg: &dyn NetConfig,
    available: MmNumber,
    base: &str,
    rel: &str,
    min_tx_amount: &MmNumber,
) -> Result<MmNumber, MmError<MaxTakerVolumeLessThanDust>> {
    let fee_threshold = dex_fee_threshold(net_cfg, min_tx_amount.clone());
    let dex_fee_rate = dex_fee_rate(net_cfg, base, rel);
    let threshold_coef = &(&MmNumber::from(1) + &dex_fee_rate) / &dex_fee_rate;
    let max_vol = if available > &fee_threshold * &threshold_coef {
        available / (MmNumber::from(1) + dex_fee_rate)
    } else {
        available - fee_threshold
    };

    if &max_vol <= min_tx_amount {
        return MmError::err(MaxTakerVolumeLessThanDust {
            max_vol,
            min_tx_amount: min_tx_amount.clone(),
        });
    }
    Ok(max_vol)
}

pub fn maker_payment_wait(swap_started_at: u64, payment_locktime: u64) -> u64 {
    swap_started_at + (payment_locktime * 2) / 5
}

/// The taker in its claim stages (CRD ch.51 §51.6L): the claim of the maker payment and the look at it.
#[async_trait::async_trait]
impl OwnClaim for TakerSwap {
    fn claim_ctx(&self) -> &MmArc { &self.ctx }

    fn claim_uuid(&self) -> &Uuid { &self.uuid }

    fn claim_role(&self) -> &'static str { "taker" }

    fn claim_coin(&self) -> &MmCoinEnum { &self.maker_coin }

    /// The coin's spend search of the maker payment, bounded (R130 item 2, R137 item 1, R138 item 2).
    async fn look_at_claimed_payment(&self, bound_secs: f64) -> ClaimLook {
        let (maker_payment, my_pub, other_pub, secret_hash, start_block, contract_address) = {
            let r = self.r();
            let Some(maker_payment) = r.maker_payment.as_ref().map(|tx| tx.tx_hex.0.clone()) else {
                return ClaimLook::Undetermined("the maker payment is not known".to_owned());
            };
            (
                maker_payment,
                r.my_maker_coin_htlc_pub,
                r.other_maker_coin_htlc_pub,
                r.secret_hash.0.clone(),
                r.data.maker_coin_start_block,
                r.data.maker_coin_swap_contract_address.clone(),
            )
        };
        let searched = self
            .maker_coin
            .search_for_swap_tx_spend_other(
                self.maker_payment_lock.load(Ordering::Relaxed) as u32,
                my_pub.as_slice(),
                other_pub.as_slice(),
                &secret_hash,
                &maker_payment,
                start_block,
                &contract_address,
            )
            .timeout_secs(bound_secs)
            .await;
        classify_claim_look(&self.maker_coin, &secret_hash, searched).await
    }

    /// The maker coin's refund gate about the maker payment, with `maker_payment_lock` (plan
    /// `claim-care-by-chain-time`, Part A, urgency, and decision 7 for the gate of a Tendermint coin).
    async fn claimed_payment_can_be_refunded(&self, bound_secs: f64) -> bool {
        let (maker_payment, secret_hash) = {
            let r = self.r();
            let Some(maker_payment) = r.maker_payment.as_ref().map(|tx| tx.tx_hex.0.clone()) else {
                return false;
            };
            (maker_payment, r.secret_hash.0.clone())
        };
        let lock = self.maker_payment_lock.load(Ordering::Relaxed);
        matches!(
            self.maker_coin
                .can_refund_htlc_of_payment(&maker_payment, &secret_hash, lock)
                .timeout_secs(bound_secs)
                .await,
            Ok(Ok(CanRefundHtlc::CanRefundNow))
        )
    }

    /// The maker's refund counts as final by the rule of the taker's claim stage.
    async fn claimed_refund_is_final(&self, refund: &coins::TransactionEnum, now: u64) -> bool {
        self.spend_of_maker_payment_is_final(refund, now).await
    }

    /// The entry of a taker's claim, whose tries have no end by number: see [`record_taker_claim_failure`]. Its text
    /// names no server.
    async fn record_failed_claim(&self, kept_tx: Option<coins::TransactionEnum>, text: &str) {
        let text = self.without_node_names(text);
        record_taker_claim_failure(&self.ctx, &self.uuid, self.maker_coin.ticker(), kept_tx, &text).await
    }

    fn send_claim(&self, step: Option<ClaimGasStep>) -> TransactionFut {
        let r = self.r();
        let maker_payment = r
            .maker_payment
            .as_ref()
            .map(|tx| tx.tx_hex.0.clone())
            .unwrap_or_default();
        send_legacy_claim(
            &self.maker_coin,
            LegacyClaimant::Taker,
            step,
            &maker_payment,
            self.maker_payment_lock.load(Ordering::Relaxed) as u32,
            &*r.other_maker_coin_htlc_pub,
            &r.secret.0,
            r.my_maker_coin_htlc_keypair.private().secret.as_slice(),
            &r.data.maker_coin_swap_contract_address,
        )
    }

    /// The claim takes the maker's amount.
    fn claimed_amount(&self) -> BigDecimal { self.maker_amount.to_decimal() }

    fn claimed_payment_lock(&self) -> u64 { self.maker_payment_lock.load(Ordering::Relaxed) }

    /// The moment of the last event of the saved swap that recorded a claim of the maker payment.
    async fn claim_recorded_at(&self) -> Result<Option<u64>, String> {
        match SavedSwap::load_my_swap_from_db(&self.ctx, self.uuid).await {
            Ok(Some(SavedSwap::Taker(saved))) => Ok(saved
                .events
                .iter()
                .rev()
                .find(|saved| {
                    matches!(
                        saved.event,
                        TakerSwapEvent::MakerPaymentSpent(_) | TakerSwapEvent::MakerPaymentSpentByWatcher(_)
                    )
                })
                .map(|saved| saved.timestamp)),
            Ok(_) => Ok(None),
            Err(e) => ERR!("{}", e),
        }
    }

    /// The claim's inputs as [`OwnClaim::send_claim`] gives them.
    async fn replace_claim(
        &self,
        variants: &[Vec<u8>],
        first_variant: &[u8],
        fee_floor: Option<&[u8]>,
        named_min_rate: Option<u64>,
    ) -> coins::ClaimReplacement {
        let (maker_payment, other_pub, secret, key, contract) = {
            let r = self.r();
            let Some(maker_payment) = r.maker_payment.as_ref().map(|tx| tx.tx_hex.0.clone()) else {
                return coins::ClaimReplacement::NotSent("the maker payment is not known".to_owned());
            };
            (
                maker_payment,
                r.other_maker_coin_htlc_pub,
                r.secret.0,
                r.my_maker_coin_htlc_keypair.private().secret,
                r.data.maker_coin_swap_contract_address.clone(),
            )
        };
        let claimed_amount = self.maker_amount.to_decimal();
        let claim = coins::PendingClaimReplacement {
            claimant: LegacyClaimant::Taker,
            payment_tx: &maker_payment,
            time_lock: self.maker_payment_lock.load(Ordering::Relaxed) as u32,
            other_pub: &*other_pub,
            secret: &secret,
            htlc_privkey: key.as_slice(),
            swap_contract_address: &contract,
            variants,
            first_variant,
            fee_floor,
            named_min_rate,
            claimed_amount: &claimed_amount,
        };
        self.maker_coin.replace_pending_legacy_claim(claim).await
    }
}

/// How the taker's read of the secret from the spend of its payment ended (CRD ch.51 §51.6G R100 items 3 and 9).
enum SecretOfSpend {
    /// The secret, checked against the swap's hash.
    Read(Vec<u8>),
    /// An error that is not an undetermined read.
    Failed(String),
    /// The read stayed undetermined until the maker's refund of its payment was final: the text of the event.
    MakerRefunded(String),
    /// A watcher's claim of the maker payment carries the secret, read from it.
    ClaimedByWatcher {
        secret: Vec<u8>,
        claim: TransactionIdentifier,
    },
    /// The node is stopping.
    Stopping,
}

/// The secret of the swap read from the transaction that spent the taker payment (CRD ch.51 §51.6E R85, R86,
/// R91): the coin's extraction, then the secret-hash rule applied here for every coin family. A value that
/// fails the rule is an extraction error.
pub(super) async fn spend_secret(coin: &MmCoinEnum, secret_hash: &[u8], spend_tx: &[u8]) -> Result<Vec<u8>, String> {
    let secret = coin.extract_secret_from_spend(secret_hash, spend_tx).await?;
    crypto::secret_hash_algo::ensure_secret_matches_hash(secret, secret_hash)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "taker_watcher_tests.rs"]
mod taker_watcher_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod taker_swap_tests {
    use super::*;
    use crate::mm2::lp_swap::recovery_record::{load_attempts, logged_lines_naming, recorded_attempt,
                                               RecoveryBroadcast, RecoveryEntry};
    use crate::mm2::lp_swap::{dex_fee_amount, get_locked_amount_by_other_swaps, SWAP_WIRE_PUBKEY_LEN};
    use coins::eth::{addr_from_str, signed_eth_tx_from_bytes, SignedEthTx};
    use coins::utxo::UtxoTx;
    use coins::{FailedBroadcastKind, FoundSwapTxSpend, HtlcPaymentCheck, MarketCoinOps, MmCoin,
                NegotiateSwapContractAddrErr, PaymentRebroadcast, SwapOps, TestCoin};
    use common::{block_on, new_uuid};
    use crypto::privkey::key_pair_from_seed;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use mocktopus::mocking::*;

    /// CRD ch.51 §51.6E: a value that the coin's extraction answers is the secret only when it passes the
    /// secret-hash rule; the machine's shared check refuses the others, for every coin family.
    #[test]
    fn spend_secret_refuses_a_value_that_is_not_the_secret_of_the_hash() {
        use crypto::secret_hash_algo::SecretHashAlgo;

        TestCoin::extract_secret_from_spend
            .mock_safe(|_, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(vec![0x45; 32])))));
        let coin = MmCoinEnum::Test(TestCoin::default());

        let hash_of_other = SecretHashAlgo::DHASH160.hash_secret(&[0x44; 32]);
        assert!(block_on(spend_secret(&coin, &hash_of_other, b"tx")).is_err());
        let hash_32_of_other = SecretHashAlgo::SHA256.hash_secret(&[0x44; 32]);
        assert!(block_on(spend_secret(&coin, &hash_32_of_other, b"tx")).is_err());
        assert!(block_on(spend_secret(&coin, &[0u8; 19], b"tx")).is_err());

        let hash_of_value = SecretHashAlgo::DHASH160.hash_secret(&[0x45; 32]);
        assert_eq!(block_on(spend_secret(&coin, &hash_of_value, b"tx")), Ok(vec![0x45; 32]));
    }

    /// Build a test MmCtx with netid 8762 so that NetConfig lookups succeed.
    fn test_ctx_with_netid(key_pair: KeyPair) -> MmArc {
        MmCtxBuilder::default()
            .with_conf(json!({"netid": 8762}))
            .with_secp256k1_key_pair(key_pair)
            .into_mm_arc()
    }

    pub(super) fn eth_tx_for_test() -> SignedEthTx {
        // raw transaction bytes of https://etherscan.io/tx/0x0869be3e5d4456a29d488a533ad6c118620fef450f36778aecf31d356ff8b41f
        let tx_bytes = [
            248, 240, 3, 133, 1, 42, 5, 242, 0, 131, 2, 73, 240, 148, 133, 0, 175, 192, 188, 82, 20, 114, 128, 130, 22,
            51, 38, 194, 255, 12, 115, 244, 168, 113, 135, 110, 205, 245, 24, 127, 34, 254, 184, 132, 21, 44, 243, 175,
            73, 33, 143, 82, 117, 16, 110, 27, 133, 82, 200, 114, 233, 42, 140, 198, 35, 21, 201, 249, 187, 180, 20,
            46, 148, 40, 9, 228, 193, 130, 71, 199, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 152, 41, 132, 9, 201, 73, 19,
            94, 237, 137, 35, 61, 4, 194, 207, 239, 152, 75, 175, 245, 157, 174, 10, 214, 161, 207, 67, 70, 87, 246,
            231, 212, 47, 216, 119, 68, 237, 197, 125, 141, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 93, 72, 125, 102, 28, 159, 180, 237, 198, 97,
            87, 80, 82, 200, 104, 40, 245, 221, 7, 28, 122, 104, 91, 99, 1, 159, 140, 25, 131, 101, 74, 87, 50, 168,
            146, 187, 90, 160, 51, 1, 123, 247, 6, 108, 165, 181, 188, 40, 56, 47, 211, 229, 221, 73, 5, 15, 89, 81,
            117, 225, 216, 108, 98, 226, 119, 232, 94, 184, 42, 106,
        ];
        signed_eth_tx_from_bytes(&tx_bytes).unwrap()
    }

    #[test]
    fn test_recover_funds_taker_swap_maker_payment_spend_errored() {
        let taker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeSendFailed","MakerPaymentValidateFailed","TakerPaymentTransactionFailed","TakerPaymentDataSendFailed","TakerPaymentWaitForSpendFailed","MakerPaymentSpendFailed","TakerPaymentRefunded","TakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker":"1bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","maker_amount":"0.12596566232185483","maker_coin":"KMD","maker_coin_start_block":1458035,"maker_payment_confirmations":1,"maker_payment_wait":1564053079,"my_persistent_pub":"0326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0a","started_at":1564050479,"taker_amount":"50.000000000000001504212457800000","taker_coin":"DOGE","taker_coin_start_block":2823448,"taker_payment_confirmations":1,"taker_payment_lock":1564058279,"uuid":"41383f43-46a5-478c-9386-3b2cce0aca20"},"type":"Started"},"timestamp":1564050480269},{"event":{"data":{"maker_payment_locktime":1564066080,"maker_pubkey":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret_hash":"3669eb83a007a3c507448d79f45a9f06ec2f36a8"},"type":"Negotiated"},"timestamp":1564050540991},{"event":{"data":{"tx_hash":"bdde828b492d6d1cc25cd2322fd592dafd722fcc7d8b0fedce4d3bb4a1a8c8ff","tx_hex":"0100000002c7efa995c8b7be0a8b6c2d526c6c444c1634d65584e9ee89904e9d8675eac88c010000006a473044022051f34d5e3b7d0b9098d5e35333f3550f9cb9e57df83d5e4635b7a8d2986d6d5602200288c98da05de6950e01229a637110a1800ba643e75cfec59d4eb1021ad9b40801210326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0affffffffae6c233989efa7c7d2aa6534adc96078917ff395b7f09f734a147b2f44ade164000000006a4730440220393a784c2da74d0e2a28ec4f7df6c8f9d8b2af6ae6957f1e68346d744223a8fd02201b7a96954ac06815a43a6c7668d829ae9cbb5de76fa77189ddfd9e3038df662c01210326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0affffffff02115f5800000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac41a84641020000001976a914444f0e1099709ba4d742454a7d98a5c9c162ceab88ac6d84395d"},"type":"TakerFeeSent"},"timestamp":1564050545296},{"event":{"data":{"tx_hash":"0a0f11fa82802c2c30862c50ab2162185dae8de7f7235f32c506f814c142b382","tx_hex":"0400008085202f8902ace337db2dd4c56b0697f58fb8cfb6bd1cd6f469d925fc0376d1dcfb7581bf82000000006b483045022100d1f95be235c5c8880f5d703ace287e2768548792c58c5dbd27f5578881b30ea70220030596106e21c7e0057ee0dab283f9a1fe273f15208cba80870c447bd559ef0d0121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff9f339752567c404427fd77f2b35cecdb4c21489edc64e25e729fdb281785e423000000006a47304402203179e95877dbc107123a417f1e648e3ff13d384890f1e4a67b6dd5087235152e0220102a8ab799fadb26b5d89ceb9c7bc721a7e0c2a0d0d7e46bbe0cf3d130010d430121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff025635c0000000000017a91480a95d366d65e34a465ab17b0c9eb1d5a33bae08876cbfce05000000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac8d7c395d000000000000000000000000000000"},"type":"MakerPaymentReceived"},"timestamp":1564050588176},{"event":{"type":"MakerPaymentWaitConfirmStarted"},"timestamp":1564050588178},{"event":{"type":"MakerPaymentValidatedAndConfirmed"},"timestamp":1564050693585},{"event":{"data":{"tx_hash":"539cb6dbdc25465bbccc575554f05d1bb04c70efce4316e41194e747375c3659","tx_hex":"0100000001ffc8a8a1b43b4dceed0f8b7dcc2f72fdda92d52f32d25cc21c6d2d498b82debd010000006a47304402203967b7f9f5532fa47116585c7d1bcba51861ea2059cca00409f34660db18e33a0220640991911852533a12fdfeb039fb9c8ca2c45482c6993bd84636af3670d49c1501210326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0affffffff0200f2052a0100000017a914f2fa08ae416b576779ae5da975e5442663215fce87415173f9000000001976a914444f0e1099709ba4d742454a7d98a5c9c162ceab88ac0585395d"},"type":"TakerPaymentSent"},"timestamp":1564050695611},{"event":{"data":{"secret":"1b8886b8a2cdb62505699400b694ac20f04d7bd4abd80e1ab154aa8d861fc093","transaction":{"tx_hash":"cc5af1cf68d246419fee49c3d74c0cd173599d115b86efe274368a614951bc47","tx_hex":"010000000159365c3747e79411e41643ceef704cb01b5df0545557ccbc5b4625dcdbb69c5300000000d747304402200e78e27d2f1c18676f98ca3dfa4e4a9eeaa8209b55f57b4dd5d9e1abdf034cfa0220623b5c22b62234cec230342aa306c497e43494b44ec2425b84e236b1bf01257001201b8886b8a2cdb62505699400b694ac20f04d7bd4abd80e1ab154aa8d861fc093004c6b6304a7a2395db175210326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0aac6782012088a9143669eb83a007a3c507448d79f45a9f06ec2f36a88821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68ffffffff01008d380c010000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac8c77395d"}},"type":"TakerPaymentSpent"},"timestamp":1564051092890},{"event":{"data":{"error":"lp_swap:1981] utxo:891] rpc_clients:738] JsonRpcError { request: JsonRpcRequest { jsonrpc: \"2.0\", id: \"67\", method: \"blockchain.transaction.broadcast\", params: [String(\"0400008085202f890182b342c114f806c5325f23f7e78dae5d186221ab502c86302c2c8082fa110f0a00000000d7473044022035791ea5548f87484065c9e1f0bdca9ebc699f2c7f51182c84f360102e32dc3d02200612ed53bca52d9c2568437f087598531534badf26229fe0f652ea72ddf03ca501201b8886b8a2cdb62505699400b694ac20f04d7bd4abd80e1ab154aa8d861fc093004c6b630420c1395db17521031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac6782012088a9143669eb83a007a3c507448d79f45a9f06ec2f36a888210326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0aac68ffffffff01460ec000000000001976a914444f0e1099709ba4d742454a7d98a5c9c162ceab88ac967e395d000000000000000000000000000000\")] }, error: Transport(\"rpc_clients:668] All electrums are currently disconnected\") }"},"type":"MakerPaymentSpendFailed"},"timestamp":1564051092897},{"event":{"type":"Finished"},"timestamp":1564051092900}],"success_events":["Started","Negotiated","TakerFeeSent","MakerPaymentReceived","MakerPaymentWaitConfirmStarted","MakerPaymentValidatedAndConfirmed","TakerPaymentSent","TakerPaymentSpent","MakerPaymentSpent","Finished"],"uuid":"41383f43-46a5-478c-9386-3b2cce0aca20"}"#;
        let taker_saved_swap: TakerSavedSwap = json::from_str(taker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));

        static mut MAKER_PAYMENT_SPEND_CALLED: bool = false;
        TestCoin::send_taker_spends_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            unsafe { MAKER_PAYMENT_SPEND_CALLED = true };
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        TestCoin::search_for_swap_tx_spend_other
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (taker_swap, _) = TakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_taker(taker_saved_swap, &ctx),
        )
        .unwrap();
        let actual = block_on(taker_swap.recover_funds()).unwrap();
        let expected = RecoveredSwap {
            action: RecoveredSwapAction::SpentOtherPayment,
            coin: "ticker".to_string(),
            transaction: eth_tx_for_test().into(),
        };
        assert_eq!(expected, actual);
        assert!(unsafe { MAKER_PAYMENT_SPEND_CALLED });
    }

    /// A taker swap loaded from the saved log of `SAVED_WITH_TAKER_COIN_HTLC_PUB`, both coins mocked. Its `started_at`
    /// lies in 2019, so it is far past the payment send deadline until a test moves `started_at` forward.
    fn taker_swap_for_payment_stage() -> TakerSwap {
        let taker_saved_swap: TakerSavedSwap = json::from_str(SAVED_WITH_TAKER_COIN_HTLC_PUB).unwrap();
        let key_pair = key_pair_from_seed(SEED).unwrap();
        let ctx = test_ctx_with_netid(key_pair);
        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        TakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_taker(taker_saved_swap, &ctx),
        )
        .unwrap()
        .0
    }

    /// T21 (CRD ch.51 R29): a taker payment already on chain is adopted when the stage is re-entered after the send
    /// deadline: `TakerPaymentSent` with that transaction, no second broadcast, no payment-failed event.
    #[test]
    fn taker_payment_resumed_after_deadline_with_payment_on_chain_adopts_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEND_CALLS: AtomicUsize = AtomicUsize::new(0);

        let taker_swap = taker_swap_for_payment_stage();
        assert!(taker_swap.r().data.maker_payment_wait < now_ms() / 1000);
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(Some(eth_tx_for_test().into()))))
        });
        TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SEND_CALLS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let (command, events) = block_on(taker_swap.send_taker_payment()).unwrap();
        assert!(matches!(command, Some(TakerSwapCommand::WaitForTakerPaymentSpend)));
        assert_eq!(events.len(), 1);
        match &events[0] {
            TakerSwapEvent::TakerPaymentSent(ident) => {
                let tx: coins::TransactionEnum = eth_tx_for_test().into();
                assert_eq!(ident.tx_hash, tx.tx_hash());
                assert_eq!(ident.tx_hex, tx.tx_hex().into());
            },
            other => panic!("expected TakerPaymentSent, got {other:?}"),
        }
        assert_eq!(
            SEND_CALLS.load(Ordering::SeqCst),
            0,
            "a found payment is never sent again"
        );
    }

    /// T21 (CRD ch.51 R29): past the send deadline with nothing on chain the step fails with the timeout error and
    /// broadcasts nothing.
    #[test]
    fn taker_payment_after_deadline_without_payment_fails_without_sending() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEND_CALLS: AtomicUsize = AtomicUsize::new(0);

        let taker_swap = taker_swap_for_payment_stage();
        TestCoin::check_if_my_payment_sent
            .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(None))));
        TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SEND_CALLS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let (command, events) = block_on(taker_swap.send_taker_payment()).unwrap();
        assert!(matches!(command, Some(TakerSwapCommand::Finish)));
        assert_eq!(events.len(), 1);
        match &events[0] {
            TakerSwapEvent::TakerPaymentTransactionFailed(err) => {
                assert!(err.error.contains("Timeout"), "{}", err.error)
            },
            other => panic!("expected TakerPaymentTransactionFailed, got {other:?}"),
        }
        assert_eq!(SEND_CALLS.load(Ordering::SeqCst), 0);
    }

    /// T21 (CRD ch.51 R29): a failed already-sent search fails the step with that error, at any time, and broadcasts
    /// nothing.
    #[test]
    fn taker_payment_search_error_fails_the_step_without_sending() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEND_CALLS: AtomicUsize = AtomicUsize::new(0);

        let taker_swap = taker_swap_for_payment_stage();
        // Inside the deadline, so the failure cannot come from the timeout.
        taker_swap.w().data.started_at = now_ms() / 1000;
        taker_swap.w().data.maker_payment_wait = now_ms() / 1000 + 1000;
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::err("search backend down".to_string())))
        });
        TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SEND_CALLS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let (command, events) = block_on(taker_swap.send_taker_payment()).unwrap();
        assert!(matches!(command, Some(TakerSwapCommand::Finish)));
        assert_eq!(events.len(), 1);
        match &events[0] {
            TakerSwapEvent::TakerPaymentTransactionFailed(err) => {
                assert!(err.error.contains("search backend down"), "{}", err.error)
            },
            other => panic!("expected TakerPaymentTransactionFailed, got {other:?}"),
        }
        assert_eq!(SEND_CALLS.load(Ordering::SeqCst), 0);
    }

    /// T21 (CRD ch.51 R29): the normal path is unchanged: inside the deadline, nothing found, the payment is sent once
    /// and reported as `TakerPaymentSent`.
    #[test]
    fn taker_payment_within_deadline_not_found_sends() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEND_CALLS: AtomicUsize = AtomicUsize::new(0);

        let taker_swap = taker_swap_for_payment_stage();
        taker_swap.w().data.started_at = now_ms() / 1000;
        taker_swap.w().data.maker_payment_wait = now_ms() / 1000 + 1000;
        TestCoin::check_if_my_payment_sent
            .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(None))));
        TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SEND_CALLS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let (command, events) = block_on(taker_swap.send_taker_payment()).unwrap();
        assert!(matches!(command, Some(TakerSwapCommand::WaitForTakerPaymentSpend)));
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], TakerSwapEvent::TakerPaymentSent(_)));
        assert_eq!(SEND_CALLS.load(Ordering::SeqCst), 1);
    }

    thread_local! {
        static SEARCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        static SENDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Runs the taker payment step of a swap inside its send deadline, with the already-sent search finding
    /// nothing. `fresh` is whether this process started the swap, `shielded` whether the coin's HTLC key is
    /// random per swap, `with_payment_event` whether the log already holds `TakerPaymentSent`. Returns how
    /// many times the search ran, how many payments were sent, and the step's result.
    fn run_taker_payment_step(
        fresh: bool,
        shielded: bool,
        with_payment_event: bool,
    ) -> (usize, usize, (Option<TakerSwapCommand>, Vec<TakerSwapEvent>)) {
        SEARCHES.with(|c| c.set(0));
        SENDS.with(|c| c.set(0));
        let taker_swap = taker_swap_for_payment_stage();
        taker_swap.w().data.started_at = now_ms() / 1000;
        taker_swap.w().data.maker_payment_wait = now_ms() / 1000 + 1000;
        taker_swap.started_in_this_process.store(fresh, Ordering::Relaxed);
        if with_payment_event {
            let tx: coins::TransactionEnum = eth_tx_for_test().into();
            taker_swap.w().taker_payment = Some(TransactionIdentifier {
                tx_hex: tx.tx_hex().into(),
                tx_hash: tx.tx_hash(),
                chain_refund: None,
            });
        }
        TestCoin::htlc_key_is_random_per_swap.mock_safe(move |_| MockResult::Return(shielded));
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            SEARCHES.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::ok(None)))
        });
        TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let result = block_on(taker_swap.send_taker_payment()).unwrap();
        (SEARCHES.with(|c| c.get()), SENDS.with(|c| c.get()), result)
    }

    thread_local! {
        static ERRORS_FIRST: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        static THEN_FOUND: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
        /// How many of the first errors of the scripted search carry the coin's undetermined mark.
        static MARKED_SEARCH_ERRORS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// The fast phase of the tests below: three attempts, a few milliseconds apart.
    const TEST_RESUMED_PACING: ResumedPaymentPacing = ResumedPaymentPacing {
        fast_interval_secs: 0.01,
        fast_attempts: 3,
        fast_window_secs: 600.,
        slow_interval_secs: 0.01,
    };

    /// The label of a node in the marked error of the scripted search; no stored text may carry it.
    const MARKED_ERROR_NODE: &str = "node-a.example:8545";

    /// The error of the scripted already-sent search at its `asked`-th run (from 0): the coin's undetermined mark
    /// with a node label for the first `MARKED_SEARCH_ERRORS` runs, a plain failure afterwards.
    fn search_error(asked: usize) -> String {
        if asked < MARKED_SEARCH_ERRORS.with(|c| c.get()) {
            coins::swap_evidence::undetermined("the nodes disagree", &[MARKED_ERROR_NODE])
        } else {
            "search backend down".to_string()
        }
    }

    /// Runs the taker payment step of a swap inside its send deadline whose already-sent search answers an error
    /// `errors_first` times and then `then`: `Some(true)` a payment, `Some(false)` "not sent", `None` an error for
    /// ever. `resumed` is whether the kick-start resumed the swap at this step; `cap_in_secs` is how far ahead the
    /// refund deadline lies. Returns how many times the search ran, how many payments were sent, and the result.
    fn run_resumed_taker_payment_step(
        resumed: bool,
        errors_first: usize,
        then: Option<bool>,
        cap_in_secs: u64,
    ) -> (usize, usize, (Option<TakerSwapCommand>, Vec<TakerSwapEvent>)) {
        run_asking_taker_payment_step(resumed, 0, errors_first, then, cap_in_secs)
    }

    /// [`run_resumed_taker_payment_step`] with `marked_errors`: how many of the search's first errors carry the
    /// coin's undetermined mark.
    fn run_asking_taker_payment_step(
        resumed: bool,
        marked_errors: usize,
        errors_first: usize,
        then: Option<bool>,
        cap_in_secs: u64,
    ) -> (usize, usize, (Option<TakerSwapCommand>, Vec<TakerSwapEvent>)) {
        SEARCHES.with(|c| c.set(0));
        SENDS.with(|c| c.set(0));
        ERRORS_FIRST.with(|c| c.set(errors_first));
        THEN_FOUND.with(|c| c.set(then));
        MARKED_SEARCH_ERRORS.with(|c| c.set(marked_errors));
        let swap = taker_swap_for_payment_stage();
        let now = now_ms() / 1000;
        swap.w().data.started_at = now;
        swap.w().data.maker_payment_wait = now + 1000;
        swap.w().data.taker_payment_lock = now + cap_in_secs - 3700;
        if resumed {
            swap.note_kick_start_command(&TakerSwapCommand::SendTakerPayment);
        }
        TestCoin::htlc_key_is_random_per_swap.mock_safe(|_| MockResult::Return(false));
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            let asked = SEARCHES.with(|c| c.replace(c.get() + 1));
            let answer = if asked < ERRORS_FIRST.with(|c| c.get()) {
                Err(search_error(asked))
            } else {
                match THEN_FOUND.with(|c| c.get()) {
                    Some(true) => Ok(Some(eth_tx_for_test().into())),
                    Some(false) => Ok(None),
                    None => Err(search_error(asked)),
                }
            };
            MockResult::Return(Box::new(futures01::future::result(answer)))
        });
        TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let result = block_on(swap.send_taker_payment_paced(TEST_RESUMED_PACING)).unwrap();
        (SEARCHES.with(|c| c.get()), SENDS.with(|c| c.get()), result)
    }

    /// The text of the single payment-failed event of a step that finished the swap.
    fn taker_payment_failed_text(result: &(Option<TakerSwapCommand>, Vec<TakerSwapEvent>)) -> String {
        assert!(matches!(result.0, Some(TakerSwapCommand::Finish)));
        assert_eq!(result.1.len(), 1);
        match &result.1[0] {
            TakerSwapEvent::TakerPaymentTransactionFailed(err) => err.error.clone(),
            other => panic!("expected TakerPaymentTransactionFailed, got {other:?}"),
        }
    }

    /// CRD ch.39 §39.11.5A, taker: a swap resumed at the payment step adopts a payment the first query finds.
    #[test]
    fn resumed_taker_payment_found_at_once_is_adopted() {
        let (searches, sends, result) = run_resumed_taker_payment_step(true, 0, Some(true), 100_000);
        assert_eq!((searches, sends), (1, 0));
        assert!(matches!(result.0, Some(TakerSwapCommand::WaitForTakerPaymentSpend)));
        assert!(matches!(&result.1[..], [TakerSwapEvent::TakerPaymentSent(_)]));
    }

    /// CRD ch.39 §39.11.5A, taker: an undetermined answer is asked again; "not sent" inside the send deadline then
    /// sends the payment once.
    #[test]
    fn resumed_taker_payment_undetermined_then_not_sent_sends_once() {
        let (searches, sends, result) = run_resumed_taker_payment_step(true, 1, Some(false), 100_000);
        assert_eq!((searches, sends), (2, 1));
        assert!(matches!(result.0, Some(TakerSwapCommand::WaitForTakerPaymentSpend)));
        assert!(matches!(&result.1[..], [TakerSwapEvent::TakerPaymentSent(_)]));
    }

    /// CRD ch.39 §39.11.5A, taker: undetermined through the bound, then found: the payment is adopted and nothing
    /// is sent.
    #[test]
    fn resumed_taker_payment_found_after_the_bound_is_adopted() {
        let (searches, sends, result) = run_resumed_taker_payment_step(true, 3, Some(true), 100_000);
        assert_eq!((searches, sends), (4, 0));
        assert!(matches!(result.0, Some(TakerSwapCommand::WaitForTakerPaymentSpend)));
        assert!(matches!(&result.1[..], [TakerSwapEvent::TakerPaymentSent(_)]));
    }

    /// CRD ch.39 §39.11.5A, taker: undetermined through the bound, then "not sent": the step fails and nothing is
    /// sent, although the send deadline has not passed.
    #[test]
    fn resumed_taker_payment_not_sent_after_the_bound_fails_without_sending() {
        let (searches, sends, result) = run_resumed_taker_payment_step(true, 3, Some(false), 100_000);
        assert_eq!((searches, sends), (4, 0));
        let text = taker_payment_failed_text(&result);
        assert!(text.contains("now reports no payment; nothing was sent"), "{text}");
    }

    /// CRD ch.39 §39.11.5A, taker: undetermined until the refund deadline: the step fails, names the manual
    /// recovery and the coin's last error, and nothing is sent.
    #[test]
    fn resumed_taker_payment_undetermined_to_the_cap_names_manual_recovery() {
        let (searches, sends, result) = run_resumed_taker_payment_step(true, 0, None, 2);
        assert!(searches > 3, "the slow phase must have asked: {searches}");
        assert_eq!(sends, 0);
        let text = taker_payment_failed_text(&result);
        assert!(text.contains("stayed undetermined until the refund deadline"), "{text}");
        assert!(text.contains("recover_funds_of_swap"), "{text}");
        assert!(text.contains("search backend down"), "{text}");
    }

    /// CRD ch.39 R39.11.19, taker: a swap that was not resumed at the payment step asks once and fails on an
    /// undetermined answer.
    #[test]
    fn not_resumed_taker_payment_undetermined_asks_once() {
        let (searches, sends, result) = run_resumed_taker_payment_step(false, 0, None, 100_000);
        assert_eq!((searches, sends), (1, 0));
        let text = taker_payment_failed_text(&result);
        assert!(text.contains("search backend down"), "{text}");
        assert!(!text.contains("recover_funds_of_swap"), "{text}");
    }

    /// CRD ch.51, status note of 2026-11-28 after R29, taker: a swap that was not resumed at the payment step asks
    /// again after an answer the coin marks as undetermined; "not sent" inside the send deadline then sends once.
    #[test]
    fn not_resumed_taker_payment_marked_error_then_not_sent_sends_once() {
        let (searches, sends, result) = run_asking_taker_payment_step(false, usize::MAX, 1, Some(false), 100_000);
        assert_eq!((searches, sends), (2, 1));
        assert!(matches!(result.0, Some(TakerSwapCommand::WaitForTakerPaymentSpend)));
        assert!(matches!(&result.1[..], [TakerSwapEvent::TakerPaymentSent(_)]));
    }

    /// The same, taker: marked answers through the fast phase, then found: the payment is adopted, nothing is sent.
    #[test]
    fn not_resumed_taker_payment_marked_errors_then_found_is_adopted() {
        let (searches, sends, result) = run_asking_taker_payment_step(false, usize::MAX, 3, Some(true), 100_000);
        assert_eq!((searches, sends), (4, 0));
        assert!(matches!(result.0, Some(TakerSwapCommand::WaitForTakerPaymentSpend)));
        assert!(matches!(&result.1[..], [TakerSwapEvent::TakerPaymentSent(_)]));
    }

    /// The same, taker: marked answers through the fast phase, then "not sent": the step fails, nothing is sent.
    #[test]
    fn not_resumed_taker_payment_marked_errors_then_not_sent_fails_without_sending() {
        let (searches, sends, result) = run_asking_taker_payment_step(false, usize::MAX, 3, Some(false), 100_000);
        assert_eq!((searches, sends), (4, 0));
        let text = taker_payment_failed_text(&result);
        assert!(
            text.contains("now reports no payment; nothing was sent"),
            "the payment-failed text does not say that the check reports no payment"
        );
    }

    /// The same, taker: marked answers until the refund deadline: the step fails, names the manual recovery and
    /// the kind of the last error only, and nothing is sent.
    #[test]
    fn not_resumed_taker_payment_marked_errors_to_the_cap_name_the_kind_only() {
        let (searches, sends, result) = run_asking_taker_payment_step(false, usize::MAX, 0, None, 2);
        assert!(searches > 3, "the slow phase did not ask");
        assert_eq!(sends, 0);
        let text = taker_payment_failed_text(&result);
        assert!(
            text.contains("stayed undetermined until the refund deadline"),
            "the payment-failed text does not name the refund deadline"
        );
        assert!(
            text.contains("recover_funds_of_swap"),
            "the payment-failed text does not name the manual recovery"
        );
        assert!(
            text.contains("last error: the nodes disagree"),
            "the payment-failed text does not name the kind of the last error"
        );
        assert!(
            !text.contains(MARKED_ERROR_NODE),
            "the payment-failed text carries a node of the coin's error"
        );
    }

    /// CRD ch.39 R39.11.19, taker: an error without the mark ends the step at once at any attempt, also after
    /// marked ones, in the fast phase and after it.
    #[test]
    fn not_resumed_taker_payment_unmarked_error_ends_the_step_at_any_attempt() {
        for marked_first in [2, 4] {
            let (searches, sends, result) = run_asking_taker_payment_step(false, marked_first, 0, None, 100_000);
            assert_eq!((searches, sends), (marked_first + 1, 0));
            let text = taker_payment_failed_text(&result);
            assert!(
                text.contains("search backend down"),
                "the payment-failed text does not carry the coin's error"
            );
            assert!(
                !text.contains("recover_funds_of_swap"),
                "the payment-failed text of a plain error names the manual recovery"
            );
        }
    }

    thread_local! {
        /// The answers of the scripted read for a failed send, in order: `Some(true)` the payment, `Some(false)`
        /// "not sent", `None` an error. After the last one the read answers an error for ever.
        static READ_SCRIPT: std::cell::RefCell<Vec<Option<bool>>> = const { std::cell::RefCell::new(Vec::new()) };
        /// How many times the coin was asked for the read, and how many times the read ran.
        static READ_REQUESTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        static SEND_KEEPS_TX: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static COIN_HAS_READ: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// The error of the scripted send.
    const SEND_ERROR: &str = "the broadcast was answered by no node";
    /// The error of the scripted read for a failed send; no stored text may carry it.
    const READ_ERROR: &str = "read refused by node-b.example:8545";

    /// Runs the taker payment step of a swap inside its send deadline whose already-sent search answers "not sent"
    /// and whose send ends with an error. `keeps_tx` is whether the error keeps the signed transaction,
    /// `coin_has_read` whether the coin has a read for such a send, `read_script` what that read answers (see
    /// `READ_SCRIPT`); `cap_in_secs` is how far ahead the refund deadline lies. Returns how many payments were sent,
    /// how many times the read ran, and the result.
    fn run_taker_payment_step_with_failed_send(
        keeps_tx: bool,
        coin_has_read: bool,
        read_script: &[Option<bool>],
        cap_in_secs: u64,
    ) -> (usize, usize, (Option<TakerSwapCommand>, Vec<TakerSwapEvent>)) {
        SENDS.with(|c| c.set(0));
        READ_REQUESTS.with(|c| c.set(0));
        READS.with(|c| c.set(0));
        READ_SCRIPT.with(|script| *script.borrow_mut() = read_script.to_vec());
        SEND_KEEPS_TX.with(|c| c.set(keeps_tx));
        COIN_HAS_READ.with(|c| c.set(coin_has_read));
        let swap = taker_swap_for_payment_stage();
        let now = now_ms() / 1000;
        swap.w().data.started_at = now;
        swap.w().data.maker_payment_wait = now + 1000;
        swap.w().data.taker_payment_lock = now + cap_in_secs - 3700;
        TestCoin::htlc_key_is_random_per_swap.mock_safe(|_| MockResult::Return(false));
        TestCoin::check_if_my_payment_sent
            .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(None))));
        TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.with(|c| c.set(c.get() + 1));
            let err = if SEND_KEEPS_TX.with(|c| c.get()) {
                coins::TransactionErr::TxRecoverable(eth_tx_for_test().into(), SEND_ERROR.to_string())
            } else {
                coins::TransactionErr::Plain(SEND_ERROR.to_string())
            };
            MockResult::Return(Box::new(futures01::future::err(err)))
        });
        TestCoin::check_if_my_payment_sent_after_failed_send.mock_safe(|_, _, _, _, _, _| {
            READ_REQUESTS.with(|c| c.set(c.get() + 1));
            if !COIN_HAS_READ.with(|c| c.get()) {
                return MockResult::Return(None);
            }
            let asked = READS.with(|c| c.replace(c.get() + 1));
            let answer = match READ_SCRIPT.with(|script| script.borrow().get(asked).copied()) {
                Some(Some(true)) => Ok(Some(eth_tx_for_test().into())),
                Some(Some(false)) => Ok(None),
                Some(None) | None => Err(READ_ERROR.to_string()),
            };
            MockResult::Return(Some(Box::new(futures01::future::result(answer))))
        });
        let result = block_on(swap.send_taker_payment_paced(TEST_RESUMED_PACING)).unwrap();
        (SENDS.with(|c| c.get()), READS.with(|c| c.get()), result)
    }

    /// Asserts that the step adopted a payment and goes on as after a successful send.
    fn assert_taker_payment_adopted(result: &(Option<TakerSwapCommand>, Vec<TakerSwapEvent>)) {
        assert!(matches!(result.0, Some(TakerSwapCommand::WaitForTakerPaymentSpend)));
        assert!(matches!(&result.1[..], [TakerSwapEvent::TakerPaymentSent(_)]));
    }

    /// Asserts that the step ended with the payment-failed event that carries the send's error.
    fn assert_taker_payment_failed_with_the_send_error(result: &(Option<TakerSwapCommand>, Vec<TakerSwapEvent>)) {
        let text = taker_payment_failed_text(result);
        assert!(
            text.contains(SEND_ERROR),
            "the payment-failed text does not carry the send's error"
        );
        assert!(
            !text.contains("recover_funds_of_swap"),
            "the payment-failed text of a payment that was not sent names the manual recovery"
        );
    }

    /// CRD ch.51, status note of 2026-11-28 after R29, taker: a send that ended with an error which kept the
    /// signed transaction, and the coin's read finds the payment: it is adopted, and the swap goes on as after a
    /// successful send.
    #[test]
    fn taker_payment_failed_send_found_by_the_read_is_adopted() {
        let (sends, reads, result) = run_taker_payment_step_with_failed_send(true, true, &[Some(true)], 100_000);
        assert_eq!((sends, reads), (1, 1));
        assert_taker_payment_adopted(&result);
    }

    /// CRD ch.51 T91 (§51.6M, status note of 2026-12-29, item 3), taker payment: a payment send that a server refused
    /// for its signatures ends the step with a payment-failed event whose text starts with the phrase, and writes one
    /// line at the error level, for an error that kept the transaction and for one that did not.
    #[test]
    fn t91_a_taker_payment_refused_for_its_signatures_is_named() {
        use crate::mm2::lp_swap::kept_send_follow::scripted::{assert_no_server_text, refused_by_server,
                                                              refused_signature_reasons};
        use crate::mm2::lp_swap::signature_refusal::take_refused_signature_lines;

        thread_local! {
            static REFUSAL: std::cell::RefCell<Option<coins::TransactionErr>> = const { std::cell::RefCell::new(None) };
        }
        for (reason, group) in refused_signature_reasons() {
            let text = refused_by_server(reason);
            for err in [
                coins::TransactionErr::TxRecoverable(eth_tx_for_test().into(), text.clone()),
                coins::TransactionErr::Plain(text.clone()),
            ] {
                let swap = taker_swap_for_payment_stage();
                let now = now_ms() / 1000;
                swap.w().data.started_at = now;
                swap.w().data.maker_payment_wait = now + 1000;
                swap.w().data.taker_payment_lock = now + 100_000 - 3700;
                TestCoin::htlc_key_is_random_per_swap.mock_safe(|_| MockResult::Return(false));
                TestCoin::check_if_my_payment_sent
                    .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(None))));
                TestCoin::check_if_my_payment_sent_after_failed_send
                    .mock_safe(|_, _, _, _, _, _| MockResult::Return(None));
                REFUSAL.with(|refusal| *refusal.borrow_mut() = Some(err));
                TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
                    let err = REFUSAL
                        .with(|refusal| refusal.borrow().clone())
                        .expect("the refusal is set");
                    MockResult::Return(Box::new(futures01::future::err(err)))
                });
                take_refused_signature_lines();
                let result = block_on(swap.send_taker_payment_paced(TEST_RESUMED_PACING)).unwrap();
                let ticker = swap.taker_coin.ticker();
                let phrase = group.phrase(ticker);
                let stored = taker_payment_failed_text(&result);
                let error = stored.strip_prefix(&format!("{phrase}; ")).unwrap_or_default();
                assert!(
                    error.contains(reason),
                    "the stored text does not start with the phrase, followed by the send's error"
                );
                assert!(!error.contains(&phrase), "the stored text holds the phrase twice");
                let line = format!(
                    "Swap {} (taker payment, {}): {}",
                    id_for_log(&swap.uuid),
                    ticker,
                    phrase
                );
                assert!(
                    take_refused_signature_lines() == [line.clone()],
                    "not one line at the error level per refused broadcast"
                );
                assert_no_server_text(&line);
            }
        }
    }

    /// The same, taker: the read answers an error, in the fast phase and after it, and is asked again; the payment
    /// it then finds is adopted, and nothing is sent again.
    #[test]
    fn taker_payment_failed_send_read_error_then_found_is_adopted() {
        let (sends, reads, result) = run_taker_payment_step_with_failed_send(true, true, &[None, Some(true)], 100_000);
        assert_eq!((sends, reads), (1, 2));
        assert_taker_payment_adopted(&result);

        let script = [None, None, None, None, Some(true)];
        let (sends, reads, result) = run_taker_payment_step_with_failed_send(true, true, &script, 100_000);
        assert_eq!((sends, reads), (1, 5));
        assert_taker_payment_adopted(&result);
    }

    /// The same, taker: "not sent" twice in a row ends the step with the send's error, in the fast phase and after
    /// it.
    #[test]
    fn taker_payment_failed_send_not_sent_twice_fails_with_the_send_error() {
        let script = [Some(false), Some(false)];
        let (sends, reads, result) = run_taker_payment_step_with_failed_send(true, true, &script, 100_000);
        assert_eq!((sends, reads), (1, 2));
        assert_taker_payment_failed_with_the_send_error(&result);

        let script = [None, None, None, Some(false), Some(false)];
        let (sends, reads, result) = run_taker_payment_step_with_failed_send(true, true, &script, 100_000);
        assert_eq!((sends, reads), (1, 5));
        assert_taker_payment_failed_with_the_send_error(&result);
    }

    /// The same, taker: "not sent" once and then the payment: it is adopted. A "not sent" followed by an error
    /// starts the count again.
    #[test]
    fn taker_payment_failed_send_not_sent_once_then_found_is_adopted() {
        let script = [Some(false), Some(true)];
        let (sends, reads, result) = run_taker_payment_step_with_failed_send(true, true, &script, 100_000);
        assert_eq!((sends, reads), (1, 2));
        assert_taker_payment_adopted(&result);

        let script = [Some(false), None, Some(false), Some(false)];
        let (sends, reads, result) = run_taker_payment_step_with_failed_send(true, true, &script, 100_000);
        assert_eq!((sends, reads), (1, 4));
        assert_taker_payment_failed_with_the_send_error(&result);
    }

    /// The same, taker: a coin without the read ends the step with the send's error at once.
    #[test]
    fn taker_payment_failed_send_of_a_coin_without_the_read_fails_at_once() {
        let (sends, reads, result) = run_taker_payment_step_with_failed_send(true, false, &[Some(true)], 100_000);
        assert_eq!((sends, reads), (1, 0));
        assert_eq!(READ_REQUESTS.with(|c| c.get()), 1);
        assert_taker_payment_failed_with_the_send_error(&result);
    }

    /// The same, taker: a send error that kept no transaction ends the step at once, and the coin is not asked for
    /// the read.
    #[test]
    fn taker_payment_failed_send_without_a_transaction_fails_at_once() {
        let (sends, reads, result) = run_taker_payment_step_with_failed_send(false, true, &[Some(true)], 100_000);
        assert_eq!((sends, reads), (1, 0));
        assert_eq!(READ_REQUESTS.with(|c| c.get()), 0);
        assert_taker_payment_failed_with_the_send_error(&result);
    }

    // ---- CRD ch.51 T68 item 3: the transaction of the failed send in the payment-failed event ----

    /// The member `failed_tx` of the single payment-failed event of a step that finished the swap.
    fn taker_payment_failed_tx(
        result: &(Option<TakerSwapCommand>, Vec<TakerSwapEvent>),
    ) -> Option<TransactionIdentifier> {
        assert!(matches!(result.0, Some(TakerSwapCommand::Finish)));
        match &result.1[..] {
            [TakerSwapEvent::TakerPaymentTransactionFailed(err)] => err.failed_tx.clone(),
            _ => panic!("the step did not end with the payment-failed event only"),
        }
    }

    /// T68 item 3, the taker payment (CRD ch.51, status note of 2026-12-14 after R50A, item 1): a payment send whose
    /// error kept the signed transaction, and whose wait ends without the payment, ends with
    /// `TakerPaymentTransactionFailed` that holds the id and the bytes of that transaction, on a coin with the read
    /// and on a coin without it. An error without a transaction, and a step that ends before a send, give an event
    /// without the member.
    #[test]
    fn t68_the_taker_payment_failed_event_holds_the_transaction_the_send_error_kept() {
        let kept = coins::TransactionEnum::from(eth_tx_for_test());
        let kept = TransactionIdentifier {
            tx_hex: kept.tx_hex().into(),
            tx_hash: kept.tx_hash(),
            chain_refund: None,
        };
        assert!(
            !kept.tx_hex.0.is_empty() && !kept.tx_hash.0.is_empty(),
            "the kept transaction has bytes and an id"
        );

        // The read answers "not sent" twice: the step ends with the send's error.
        let script = [Some(false), Some(false)];
        let (sends, _, result) = run_taker_payment_step_with_failed_send(true, true, &script, 100_000);
        assert_eq!(sends, 1);
        assert!(
            taker_payment_failed_tx(&result).as_ref() == Some(&kept),
            "the payment-failed event does not hold the id and the bytes of the kept transaction"
        );
        let event_json = json::to_value(&result.1[0]).unwrap();
        assert!(
            event_json["data"]["failed_tx"] == json::to_value(&kept).unwrap()
                && event_json["data"]["failed_tx"]["tx_hex"].is_string()
                && event_json["data"]["failed_tx"]["tx_hash"].is_string(),
            "the JSON of the payment-failed event does not hold the member with both fields"
        );

        // A coin without the read: the step ends at once, and the error of the send kept the transaction.
        let (sends, _, result) = run_taker_payment_step_with_failed_send(true, false, &[Some(true)], 100_000);
        assert_eq!(sends, 1);
        assert!(
            taker_payment_failed_tx(&result).as_ref() == Some(&kept),
            "the payment-failed event of a coin without the read does not hold the kept transaction"
        );

        // An error that kept no transaction.
        let (sends, _, result) = run_taker_payment_step_with_failed_send(false, true, &[Some(true)], 100_000);
        assert_eq!(sends, 1);
        assert!(
            taker_payment_failed_tx(&result).is_none(),
            "the payment-failed event of an error without a transaction holds the member"
        );
        let event_json = json::to_value(&result.1[0]).unwrap();
        assert!(
            event_json["data"].get("failed_tx").is_none(),
            "the JSON of the payment-failed event without the member has the key"
        );

        // The send deadline of the saved swap has passed: the step ends before a send.
        SENDS.with(|c| c.set(0));
        let swap = taker_swap_for_payment_stage();
        swap.started_in_this_process.store(true, Ordering::Relaxed);
        TestCoin::htlc_key_is_random_per_swap.mock_safe(|_| MockResult::Return(true));
        TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let result = block_on(swap.send_taker_payment()).unwrap();
        assert_eq!(SENDS.with(|c| c.get()), 0);
        assert!(
            taker_payment_failed_tx(&result).is_none(),
            "the payment-failed event of a step that sent nothing holds the member"
        );
    }

    /// The same, taker: the read stays undetermined until the refund deadline: the step fails, the text names the
    /// manual recovery and the kind of the last error only, and nothing is sent again.
    #[test]
    fn taker_payment_failed_send_undetermined_to_the_cap_names_manual_recovery() {
        let (sends, reads, result) = run_taker_payment_step_with_failed_send(true, true, &[], 2);
        assert_eq!(sends, 1);
        assert!(reads > 3, "the slow phase did not ask");
        let text = taker_payment_failed_text(&result);
        assert!(
            text.contains("whether the payment reached the chain stayed undetermined until the refund deadline"),
            "the payment-failed text does not say that the payment stayed undetermined"
        );
        assert!(
            text.contains("no new payment was signed"),
            "the payment-failed text does not say that no new payment was signed"
        );
        assert!(
            text.contains("recover_funds_of_swap"),
            "the payment-failed text does not name the manual recovery"
        );
        assert!(
            text.contains("kind of the last error: the read failed"),
            "the payment-failed text does not name the kind of the last error"
        );
        assert!(
            !text.contains(READ_ERROR) && !text.contains("node-b.example"),
            "the payment-failed text carries the text of the coin's error"
        );
    }

    // ---- The re-broadcast of the transaction a failed send kept, and the ends of the wait ----

    /// One answer of the scripted read of the tests below.
    #[derive(Clone, Copy)]
    enum Read {
        /// The payment.
        Found,
        /// "Not sent".
        NotSent,
        /// A plain error.
        Fails,
        /// The coin's marked answer that no node returns the kept transaction and its nonce is unused.
        NonceUnused,
    }

    thread_local! {
        /// The answers of the scripted read, in order. After the last one the read answers `KEPT_READ_THEN` for
        /// ever.
        static KEPT_READ_SCRIPT: std::cell::RefCell<Vec<Read>> = const { std::cell::RefCell::new(Vec::new()) };
        static KEPT_READ_THEN: std::cell::Cell<Read> = const { std::cell::Cell::new(Read::Fails) };
        static KEPT_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// The kind the error of the scripted send names, when it names one.
        static SEND_KIND: std::cell::Cell<Option<FailedBroadcastKind>> = const { std::cell::Cell::new(None) };
        /// What the scripted re-broadcast answers, call by call, and "open" after the last one; `None` when the
        /// coin has no such op.
        static REBROADCAST_SCRIPT: std::cell::Cell<Option<&'static [PaymentRebroadcast]>> =
            const { std::cell::Cell::new(None) };
        /// How many times the coin was asked for a re-broadcast.
        static REBROADCASTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// What a test of a failed taker payment send sets.
    #[derive(Clone, Copy)]
    struct FailedSend {
        /// The kind the send's error names, when it names one.
        kind: Option<FailedBroadcastKind>,
        /// How far ahead the deadline of the taker payment send lies, in seconds; in the past when negative.
        send_deadline_in_secs: i64,
        /// What the read answers after its script.
        read_then: Read,
        /// What the re-broadcast answers (see `REBROADCAST_SCRIPT`).
        rebroadcast: Option<&'static [PaymentRebroadcast]>,
        /// How far ahead the refund deadline lies, in seconds.
        cap_in_secs: u64,
    }

    /// A send whose error names that not every asked node answered, inside its send deadline, of a coin whose
    /// re-broadcast is taken by a node at once.
    const FAILED_SEND: FailedSend = FailedSend {
        kind: Some(FailedBroadcastKind::NotEveryNodeAnswered),
        send_deadline_in_secs: 1000,
        read_then: Read::NonceUnused,
        rebroadcast: Some(&[PaymentRebroadcast::Held]),
        cap_in_secs: 100_000,
    };

    /// The error of the scripted send: it keeps the signed transaction, and `SEND_KIND` decides its variant.
    fn scripted_send_error() -> coins::TransactionErr {
        let text = SEND_ERROR.to_string();
        match SEND_KIND.with(|c| c.get()) {
            None => coins::TransactionErr::TxRecoverable(eth_tx_for_test().into(), text),
            Some(kind) => coins::TransactionErr::BroadcastFailed {
                tx: eth_tx_for_test().into(),
                text,
                kind,
            },
        }
    }

    /// A taker swap with the mocks of `case`: the already-sent search answers "not sent", the send ends with an
    /// error that keeps the signed transaction, and the read for a failed send answers `read_script` in order.
    fn taker_swap_with_failed_send(case: FailedSend, read_script: &[Read]) -> TakerSwap {
        SENDS.with(|c| c.set(0));
        KEPT_READS.with(|c| c.set(0));
        REBROADCASTS.with(|c| c.set(0));
        KEPT_READ_SCRIPT.with(|script| *script.borrow_mut() = read_script.to_vec());
        KEPT_READ_THEN.with(|c| c.set(case.read_then));
        SEND_KIND.with(|c| c.set(case.kind));
        REBROADCAST_SCRIPT.with(|c| c.set(case.rebroadcast));
        let swap = taker_swap_for_payment_stage();
        let now = now_ms() / 1000;
        swap.w().data.started_at = now;
        swap.w().data.maker_payment_wait = now.saturating_add_signed(case.send_deadline_in_secs);
        swap.w().data.taker_payment_lock = now + case.cap_in_secs - 3700;
        TestCoin::htlc_key_is_random_per_swap.mock_safe(|_| MockResult::Return(false));
        TestCoin::check_if_my_payment_sent
            .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(None))));
        TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::err(scripted_send_error())))
        });
        TestCoin::check_if_my_payment_sent_after_failed_send.mock_safe(|_, _, _, _, _, _| {
            let asked = KEPT_READS.with(|c| c.replace(c.get() + 1));
            let scripted = KEPT_READ_SCRIPT.with(|script| script.borrow().get(asked).copied());
            let answer = match scripted.unwrap_or_else(|| KEPT_READ_THEN.with(|c| c.get())) {
                Read::Found => Ok(Some(eth_tx_for_test().into())),
                Read::NotSent => Ok(None),
                Read::Fails => Err(READ_ERROR.to_string()),
                Read::NonceUnused => Err(coins::swap_evidence::undetermined(
                    coins::swap_evidence::FAILED_SEND_NONCE_UNUSED,
                    &[MARKED_ERROR_NODE],
                )),
            };
            MockResult::Return(Some(Box::new(futures01::future::result(answer))))
        });
        TestCoin::rebroadcast_payment_after_failed_send.mock_safe(|_, kept, _, _, _| {
            let call = REBROADCASTS.with(|c| c.replace(c.get() + 1));
            let kept_is_the_failed_tx = kept.tx_hash() == coins::TransactionEnum::from(eth_tx_for_test()).tx_hash();
            assert!(
                kept_is_the_failed_tx,
                "another transaction than the kept one is broadcast again"
            );
            let outcome = REBROADCAST_SCRIPT
                .with(|c| c.get())
                .map(|script| script.get(call).copied().unwrap_or(PaymentRebroadcast::Open));
            MockResult::Return(Box::pin(futures::future::ready(outcome)))
        });
        swap
    }

    /// Runs the taker payment step of the swap of [`taker_swap_with_failed_send`]. Returns how many payments were
    /// sent, how many times the read ran, how many times the coin was asked for a re-broadcast, and the result.
    fn run_failed_taker_payment_send(
        case: FailedSend,
        read_script: &[Read],
    ) -> (usize, usize, usize, (Option<TakerSwapCommand>, Vec<TakerSwapEvent>)) {
        let swap = taker_swap_with_failed_send(case, read_script);
        let result = block_on(swap.send_taker_payment_paced(TEST_RESUMED_PACING)).unwrap();
        (
            SENDS.with(|c| c.get()),
            KEPT_READS.with(|c| c.get()),
            REBROADCASTS.with(|c| c.get()),
            result,
        )
    }

    /// A re-broadcast that a node took: the stage goes on as after a successful send, with the kept transaction.
    #[test]
    fn taker_payment_failed_send_taken_at_a_rebroadcast_counts_as_sent() {
        for kind in [FAILED_SEND.kind, None] {
            let case = FailedSend { kind, ..FAILED_SEND };
            let (sends, reads, rebroadcasts, result) = run_failed_taker_payment_send(case, &[]);
            assert_eq!((sends, reads, rebroadcasts), (1, 1, 1));
            assert!(matches!(result.0, Some(TakerSwapCommand::WaitForTakerPaymentSpend)));
            let kept: coins::TransactionEnum = eth_tx_for_test().into();
            match &result.1[..] {
                [TakerSwapEvent::TakerPaymentSent(ident)] => {
                    assert_eq!(ident.tx_hash, kept.tx_hash());
                    assert_eq!(ident.tx_hex, kept.tx_hex().into());
                },
                _ => panic!("the step did not end with the payment-sent event alone"),
            }
        }
    }

    /// A payment is never signed again. Another transaction has the nonce of the kept payment at every ask: the read
    /// alone ends the wait, and the payment was sent once.
    #[test]
    fn taker_payment_whose_nonce_is_taken_at_every_ask_is_signed_once() {
        for (answers, adopted) in [([Read::NotSent, Read::NotSent], false), ([Read::Found; 2], true)] {
            let case = FailedSend {
                rebroadcast: Some(&[PaymentRebroadcast::NonceTaken; 8]),
                ..FAILED_SEND
            };
            let script: Vec<Read> = [Read::NonceUnused; 6].into_iter().chain(answers).collect();
            let (sends, _, rebroadcasts, result) = run_failed_taker_payment_send(case, &script);
            assert_eq!((sends, rebroadcasts), (1, 6));
            if adopted {
                assert_taker_payment_adopted(&result);
            } else {
                assert_taker_payment_failed_with_the_send_error(&result);
            }
        }
    }

    /// No other answer of the read is followed by a re-broadcast.
    #[test]
    fn taker_payment_failed_send_is_broadcast_again_only_for_an_unused_nonce() {
        let script = [Read::Fails, Read::NotSent, Read::Fails, Read::Found];
        let (sends, reads, rebroadcasts, result) = run_failed_taker_payment_send(FAILED_SEND, &script);
        assert_eq!((sends, reads, rebroadcasts), (1, 4, 0));
        assert_taker_payment_adopted(&result);
    }

    /// A send that every asked node refused: the answer of an unused nonce reads as "not sent", so two of them in
    /// a row end the step with the send's error, and the transaction is not broadcast again.
    #[test]
    fn taker_payment_send_refused_by_every_node_ends_as_not_sent_without_a_rebroadcast() {
        let case = FailedSend {
            kind: Some(FailedBroadcastKind::EveryNodeRefused),
            ..FAILED_SEND
        };
        let (sends, reads, rebroadcasts, result) = run_failed_taker_payment_send(case, &[]);
        assert_eq!((sends, reads, rebroadcasts), (1, 2, 0));
        assert_taker_payment_failed_with_the_send_error(&result);
    }

    /// The taker's wait does not end after a number of asks. Past the deadline of the taker payment send nothing is
    /// broadcast again, and the wait goes on to the refund deadline, well above the five asks that end the wait of
    /// a maker payment.
    #[test]
    fn taker_wait_after_a_failed_send_runs_to_the_refund_deadline_and_does_not_end_after_five_asks() {
        let case = FailedSend {
            send_deadline_in_secs: -10,
            cap_in_secs: 2,
            ..FAILED_SEND
        };
        let swap = taker_swap_with_failed_send(case, &[]);
        let result = block_on(swap.taker_payment_after_failed_send(&scripted_send_error(), TEST_RESUMED_PACING));
        let reads = KEPT_READS.with(|c| c.get());
        assert!(reads > 20, "the wait did not ask well above five times");
        assert_eq!(
            REBROADCASTS.with(|c| c.get()),
            0,
            "the transaction was broadcast again past the deadline of the taker payment send"
        );
        let text = result.expect_err("the wait ended with a payment");
        assert!(
            text.contains("whether the payment reached the chain stayed undetermined until the refund deadline"),
            "the wait did not end at the refund deadline"
        );
        assert!(
            !text.contains("no node took the transaction"),
            "the wait of a taker payment ended as the wait of a maker payment does"
        );
        assert!(
            !text.contains(MARKED_ERROR_NODE),
            "the text carries a node of the coin's error"
        );
    }

    /// CRD ch.39 §39.11.5A, taker: only a kick-start whose next step is the payment step marks the swap; a
    /// kick-start at an earlier step and a swap merely loaded from its saved log do not.
    #[test]
    fn only_a_kick_start_at_the_taker_payment_step_marks_the_swap_resumed_there() {
        let event = TakerSavedEvent {
            timestamp: 0,
            event: TakerSwapEvent::MakerPaymentValidatedAndConfirmed,
        };
        let command = event.get_command().unwrap();
        assert!(matches!(command, TakerSwapCommand::SendTakerPayment));

        let swap = taker_swap_for_payment_stage();
        assert!(!swap.resumed_at_payment_step.load(Ordering::Relaxed));
        swap.note_kick_start_command(&TakerSwapCommand::Negotiate);
        assert!(!swap.resumed_at_payment_step.load(Ordering::Relaxed));
        swap.note_kick_start_command(&command);
        assert!(swap.resumed_at_payment_step.load(Ordering::Relaxed));
    }

    /// T39.11.r (CRD ch.39 R39.11.27), taker: a swap started in this process with no payment event sends a
    /// shielded coin's payment without the already-sent query.
    #[test]
    fn fresh_taker_swap_skips_the_already_sent_question_for_a_shielded_coin() {
        let (searches, sends, (command, events)) = run_taker_payment_step(true, true, false);
        assert_eq!(searches, 0, "the already-sent search must not run");
        assert_eq!(sends, 1);
        assert!(matches!(command, Some(TakerSwapCommand::WaitForTakerPaymentSpend)));
        assert!(matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentSent(_)]));
    }

    /// T39.11.r, taker: the skip does not lift the step's deadline: past it, nothing is sent.
    #[test]
    fn fresh_taker_swap_past_the_send_deadline_still_fails_without_sending() {
        SEARCHES.with(|c| c.set(0));
        SENDS.with(|c| c.set(0));
        let taker_swap = taker_swap_for_payment_stage();
        assert!(taker_swap.r().data.maker_payment_wait < now_ms() / 1000);
        taker_swap.started_in_this_process.store(true, Ordering::Relaxed);
        TestCoin::htlc_key_is_random_per_swap.mock_safe(|_| MockResult::Return(true));
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            SEARCHES.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::ok(None)))
        });
        TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let (command, events) = block_on(taker_swap.send_taker_payment()).unwrap();

        assert!(matches!(command, Some(TakerSwapCommand::Finish)));
        match events.as_slice() {
            [TakerSwapEvent::TakerPaymentTransactionFailed(err)] => assert!(err.error.contains("Timeout")),
            other => panic!("expected TakerPaymentTransactionFailed, got {other:?}"),
        }
        assert_eq!(SEARCHES.with(|c| c.get()), 0);
        assert_eq!(SENDS.with(|c| c.get()), 0);
    }

    /// T39.11.r, taker: a swap restored from its saved log (kick-started) always asks.
    #[test]
    fn restored_taker_swap_asks_the_already_sent_question_for_a_shielded_coin() {
        let (searches, sends, (command, _)) = run_taker_payment_step(false, true, false);
        assert_eq!(searches, 1, "a restored swap must ask");
        assert_eq!(sends, 1);
        assert!(matches!(command, Some(TakerSwapCommand::WaitForTakerPaymentSpend)));
    }

    /// T39.11.r, taker: a log that already holds the payment event asks, even in a swap this process started.
    #[test]
    fn taker_swap_with_a_payment_event_asks_the_already_sent_question() {
        let (searches, _, _) = run_taker_payment_step(true, true, true);
        assert_eq!(searches, 1);
    }

    /// CRD ch.39 R39.11.27 with ch.51 R100 and ch.21 §21.11D, taker: a coin whose payment id is new for each swap (a
    /// TRON coin) sends the payment of a swap started in this process without the already-sent read, so nothing is
    /// asked of a node before the first send.
    #[test]
    fn fresh_taker_swap_skips_the_already_sent_question_for_a_payment_id_new_per_swap() {
        TestCoin::payment_id_is_new_per_swap.mock_safe(|_| MockResult::Return(true));
        let (searches, sends, (command, events)) = run_taker_payment_step(true, false, false);
        assert_eq!(searches, 0, "the already-sent read must not run");
        assert_eq!(sends, 1);
        assert!(matches!(command, Some(TakerSwapCommand::WaitForTakerPaymentSpend)));
        assert!(matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentSent(_)]));
    }

    /// The same coin asks the already-sent read in a swap restored from its saved log, and in a swap whose log holds
    /// the payment event: the coin's read then answers under its own rules.
    #[test]
    fn taker_swap_restored_or_with_a_payment_event_asks_for_a_payment_id_new_per_swap() {
        TestCoin::payment_id_is_new_per_swap.mock_safe(|_| MockResult::Return(true));
        let (searches, sends, _) = run_taker_payment_step(false, false, false);
        assert_eq!((searches, sends), (1, 1), "a restored swap must ask");
        let (searches, _, _) = run_taker_payment_step(true, false, true);
        assert_eq!(searches, 1, "a swap with a payment event must ask");
    }

    /// A taker swap whose maker coin is `maker_ticker` and whose taker coin is `taker_ticker`, both test coins.
    fn taker_swap_with_coins(maker_ticker: &str, taker_ticker: &str) -> TakerSwap {
        let key_pair = key_pair_from_seed(SEED).unwrap();
        TakerSwap::new(
            test_ctx_with_netid(key_pair),
            H256Json::default().0.into(),
            1.into(),
            1.into(),
            key_pair,
            new_uuid(),
            None,
            SwapConfirmationsSettings {
                maker_coin_confs: 1,
                maker_coin_nota: false,
                taker_coin_confs: 1,
                taker_coin_nota: false,
            },
            MmCoinEnum::Test(TestCoin::new(maker_ticker)),
            MmCoinEnum::Test(TestCoin::new(taker_ticker)),
            7800,
            None,
        )
    }

    /// The readiness check before a swap starts (maintainer decision of 2026-11-25/26 under CRD ch.51 R100): a coin
    /// whose swap-evidence reads cannot be agreed now fails the swap on the step that sends the fee, before the fee:
    /// no fee transaction is built or sent.
    #[test]
    fn the_taker_fee_is_not_sent_while_a_coin_is_not_ready() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static FEES: AtomicUsize = AtomicUsize::new(0);

        let swap = taker_swap_with_coins("MAKERRDY", "TAKERRDY");
        {
            let mut data = swap.w();
            data.data.started_at = now_ms() / 1000;
            data.data.lock_duration = 7800;
        }
        TestCoin::swap_evidence_ready.mock_safe(|coin| {
            let result = match coins::MarketCoinOps::ticker(coin) {
                "MAKERRDY" => Err(coins::swap_evidence::not_ready_text(
                    "MAKERRDY",
                    coins::swap_evidence::NotReadyKind::TooFewHostsAnswering,
                )),
                _ => Ok(()),
            };
            MockResult::Return(Box::pin(async move { result }))
        });
        TestCoin::send_taker_fee.mock_safe(|_, _, _, _| {
            FEES.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let (command, events) = block_on(swap.send_taker_fee()).unwrap();
        assert!(matches!(command, Some(TakerSwapCommand::Finish)));
        match events.as_slice() {
            [TakerSwapEvent::TakerFeeSendFailed(err)] => assert!(
                err.error.ends_with(
                    "MAKERRDY: swap evidence not available (fewer than two hosts answering); the log names the host \
                     that is not answering; try again when the coin's servers answer"
                ),
                "{}",
                err.error
            ),
            other => panic!("expected TakerFeeSendFailed, got {other:?}"),
        }
        assert_eq!(FEES.load(Ordering::SeqCst), 0, "no fee was sent");
    }

    /// A coin whose chain time cannot be read is not ready (maintainer decision of 2026-12-17 under CRD ch.51 R100):
    /// the swap fails on the step that sends the fee, before the fee, with the text that names the claim and the refund.
    #[test]
    fn the_taker_fee_is_not_sent_while_the_chain_time_cannot_be_read() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static FEES: AtomicUsize = AtomicUsize::new(0);

        let swap = taker_swap_with_coins("MAKERTIME", "TAKERTIME");
        {
            let mut data = swap.w();
            data.data.started_at = now_ms() / 1000;
            data.data.lock_duration = 7800;
        }
        TestCoin::swap_evidence_ready.mock_safe(|coin| {
            let result = match coins::MarketCoinOps::ticker(coin) {
                "MAKERTIME" => Err(coins::swap_evidence::not_ready_text(
                    "MAKERTIME",
                    coins::swap_evidence::NotReadyKind::ChainTimeUnreadable,
                )),
                _ => Ok(()),
            };
            MockResult::Return(Box::pin(async move { result }))
        });
        TestCoin::send_taker_fee.mock_safe(|_, _, _, _| {
            FEES.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let (command, events) = block_on(swap.send_taker_fee()).unwrap();
        assert!(matches!(command, Some(TakerSwapCommand::Finish)));
        match events.as_slice() {
            [TakerSwapEvent::TakerFeeSendFailed(err)] => assert!(
                err.error.ends_with(
                    "MAKERTIME: swap evidence not available (the chain time cannot be read); a claim or refund of this \
                     coin could not be built now; try again later"
                ),
                "{}",
                err.error
            ),
            other => panic!("expected TakerFeeSendFailed, got {other:?}"),
        }
        assert_eq!(FEES.load(Ordering::SeqCst), 0, "no fee was sent");
    }

    /// A Light-mode shielded coin whose wallet scan is more than the margin behind its tip is not ready (maintainer
    /// decision of 2026-12-17 under CRD ch.51 R100): the swap fails on the step that sends the fee, before the fee,
    /// with the coin's text.
    #[test]
    fn the_taker_fee_is_not_sent_while_a_wallet_scan_is_behind_its_tip() {
        use coins::z_coin::{wallet_scan_readiness, WalletScanState};
        use std::sync::atomic::{AtomicUsize, Ordering};
        static FEES: AtomicUsize = AtomicUsize::new(0);

        let swap = taker_swap_with_coins("MAKERSCAN", "TAKERSCAN");
        {
            let mut data = swap.w();
            data.data.started_at = now_ms() / 1000;
            data.data.lock_duration = 7800;
        }
        TestCoin::swap_evidence_ready.mock_safe(|coin| {
            let ticker = coins::MarketCoinOps::ticker(coin);
            let result = match ticker {
                "TAKERSCAN" => wallet_scan_readiness(ticker, WalletScanState {
                    sync_failed: false,
                    first_pass_done: true,
                    known_tip: 104,
                    scanned_through: 100,
                }),
                _ => Ok(()),
            };
            MockResult::Return(Box::pin(async move { result }))
        });
        TestCoin::send_taker_fee.mock_safe(|_, _, _, _| {
            FEES.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let (command, events) = block_on(swap.send_taker_fee()).unwrap();
        assert!(matches!(command, Some(TakerSwapCommand::Finish)));
        match events.as_slice() {
            [TakerSwapEvent::TakerFeeSendFailed(err)] => assert!(
                err.error.ends_with(
                    "TAKERSCAN: swap evidence not available (the wallet scan is 4 blocks behind the chain tip); try \
                     again when the coin's wallet scan has caught up"
                ),
                "{}",
                err.error
            ),
            other => panic!("expected TakerFeeSendFailed, got {other:?}"),
        }
        assert_eq!(FEES.load(Ordering::SeqCst), 0, "no fee was sent");
    }

    /// CRD ch.51 R27: within one swap the taker signs at most one fee transaction; its bytes are saved by the swap
    /// before they are broadcast, and a fee step that runs again broadcasts the saved bytes and signs nothing.
    ///
    /// The scripted coin keeps a chain of its own on the test thread: each signature gives a new, distinct
    /// transaction, each broadcast ask is noted, and a transaction it broadcast is on its chain.
    mod taker_fee_signed_once {
        use super::*;
        use crate::mm2::lp_swap::{my_swap_file_path, my_swaps_dir};
        use std::cell::RefCell;

        #[derive(Default)]
        struct ScriptedChain {
            /// How many fee transactions the coin signed.
            signed: u32,
            /// The bytes of every broadcast the coin was asked for, in order.
            broadcast: Vec<Vec<u8>>,
            /// The bytes of the transactions the chain shows.
            on_chain: Vec<Vec<u8>>,
            /// Whether the node refuses every broadcast, with an answer that quotes the transaction.
            refuses: bool,
        }

        thread_local! {
            static CHAIN: RefCell<ScriptedChain> = RefCell::new(ScriptedChain::default());
        }

        /// The fee transaction of the `n`th signature: distinct for every `n`.
        fn fee_tx(n: u32) -> coins::TransactionEnum {
            UtxoTx {
                lock_time: n,
                ..UtxoTx::default()
            }
            .into()
        }

        fn sign() -> coins::TransactionEnum {
            CHAIN.with(|chain| {
                let mut chain = chain.borrow_mut();
                chain.signed += 1;
                fee_tx(chain.signed)
            })
        }

        /// One broadcast ask: the transaction is on the chain afterwards unless the node refuses it.
        fn broadcast(tx: &coins::TransactionEnum) -> Result<(), coins::TransactionErr> {
            CHAIN.with(|chain| {
                let mut chain = chain.borrow_mut();
                chain.broadcast.push(tx.tx_hex());
                if chain.refuses {
                    return Err(coins::TransactionErr::Plain(format!(
                        "the node refused the transaction {}",
                        hex::encode(tx.tx_hex())
                    )));
                }
                chain.on_chain.push(tx.tx_hex());
                Ok(())
            })
        }

        fn signed() -> u32 { CHAIN.with(|chain| chain.borrow().signed) }

        fn broadcast_asks() -> usize { CHAIN.with(|chain| chain.borrow().broadcast.len()) }

        /// The chain forgets every transaction it shows, and the node refuses every broadcast from now on.
        fn chain_drops_and_refuses() {
            CHAIN.with(|chain| {
                let mut chain = chain.borrow_mut();
                chain.on_chain.clear();
                chain.refuses = true;
            })
        }

        /// How many distinct fee transactions the coin was asked to broadcast.
        fn distinct_broadcast() -> usize {
            CHAIN.with(|chain| {
                let mut distinct = chain.borrow().broadcast.clone();
                distinct.sort();
                distinct.dedup();
                distinct.len()
            })
        }

        /// A coin on the default: its fee send signs and broadcasts in one call, and it keeps no signed fee for
        /// the swap to save.
        fn script_default_fee_coin() {
            CHAIN.with(|chain| *chain.borrow_mut() = ScriptedChain::default());
            TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
            TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
            TestCoin::min_tx_amount.mock_safe(|_| MockResult::Return("0.00001".parse().unwrap()));
            TestCoin::send_taker_fee.mock_safe(|_, _, _, _| {
                let tx = sign();
                MockResult::Return(Box::new(futures01::future::result(broadcast(&tx).map(|_| tx))))
            });
        }

        /// A coin that supports the saved fee: it signs, hands the bytes to the swap, and broadcasts them only once
        /// the swap saved them; a saved fee is broadcast unless the chain already shows it.
        fn script_fee_coin() {
            script_default_fee_coin();
            TestCoin::send_taker_fee_saved_first.mock_safe(|_, _, _, _, save| {
                let tx = sign();
                MockResult::Return(Box::pin(async move {
                    if let Err(e) = save(tx.tx_hex()).await {
                        return Some(Err(coins::TransactionErr::Plain(format!(
                            "the signed fee transaction was not saved, so it was not broadcast: {e}"
                        ))));
                    }
                    Some(broadcast(&tx).map(|_| tx))
                }))
            });
            TestCoin::broadcast_saved_taker_fee.mock_safe(|_, bytes| {
                // The saved bytes are those of one of the transactions the coin signed.
                let tx = match (1..=signed()).map(fee_tx).find(|tx| tx.tx_hex() == bytes) {
                    Some(tx) => tx,
                    None => {
                        let err = coins::TransactionErr::Plain("not a transaction this coin signed".into());
                        return MockResult::Return(Box::pin(futures::future::ready(Some(Err(err)))));
                    },
                };
                let shown = CHAIN.with(|chain| chain.borrow().on_chain.contains(&tx.tx_hex()));
                let sent = if shown { Ok(tx) } else { broadcast(&tx).map(|_| tx) };
                MockResult::Return(Box::pin(futures::future::ready(Some(sent))))
            });
        }

        /// A node of its own, whose records are kept in a new temporary directory.
        fn node_with_records() -> MmArc {
            let dbdir = std::env::temp_dir().join(format!("kdf-taker-fee-{}", Uuid::new_v4()));
            let ctx = MmCtxBuilder::default()
                .with_conf(json!({ "netid": 8762, "dbdir": dbdir.to_string_lossy() }))
                .with_secp256k1_key_pair(key_pair_from_seed(SEED).unwrap())
                .into_mm_arc();
            std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
            ctx
        }

        /// Saves the record of a swap whose last saved event is `Negotiated`, started now, and returns its uuid.
        fn save_record_at_negotiated(ctx: &MmArc) -> Uuid {
            let mut saved: TakerSavedSwap = json::from_str(SAVED_WITH_TAKER_COIN_HTLC_PUB).unwrap();
            saved.events.truncate(2);
            if let TakerSwapEvent::Started(ref mut data) = saved.events[0].event {
                data.started_at = now_ms() / 1000;
            }
            let saved = crate::mm2::lp_swap::recorded_by_taker(saved, ctx);
            let uuid = saved.uuid;
            block_on(SavedSwap::Taker(saved).save_to_db(ctx)).unwrap();
            uuid
        }

        /// One run of the fee step from the swap's saved record, as a kick-start after a restart, or the resume after a
        /// lost swap lock, runs it. The events it returns are not saved: the run ends before they are.
        fn run_fee_step_from_record(ctx: &MmArc, uuid: &Uuid) -> (Option<TakerSwapCommand>, Vec<TakerSwapEvent>) {
            let maker_coin = MmCoinEnum::Test(TestCoin::default());
            let taker_coin = MmCoinEnum::Test(TestCoin::default());
            let (swap, command) = block_on(TakerSwap::load_from_db_by_uuid(
                ctx.clone(),
                maker_coin,
                taker_coin,
                uuid,
            ))
            .unwrap();
            assert!(matches!(command, Some(TakerSwapCommand::SendTakerFee)), "{command:?}");
            block_on(swap.handle_command(TakerSwapCommand::SendTakerFee)).unwrap()
        }

        fn fee_sent(events: &[TakerSwapEvent]) -> TransactionIdentifier {
            match events {
                [TakerSwapEvent::TakerFeeSent(ident)] => ident.clone(),
                other => panic!("expected TakerFeeSent, got {other:?}"),
            }
        }

        /// The fee is broadcast, the run ends before `TakerFeeSent` is saved, and the swap goes on from its saved
        /// record: the second run broadcasts the same transaction, so the coin was asked for one fee transaction.
        #[test]
        fn a_fee_step_that_runs_again_broadcasts_the_saved_transaction() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();

            let (_, first) = run_fee_step_from_record(&ctx, &uuid);
            let first = fee_sent(&first);
            let (command, second) = run_fee_step_from_record(&ctx, &uuid);
            let second = fee_sent(&second);

            assert_eq!(
                distinct_broadcast(),
                1,
                "distinct fee transactions the coin was asked to broadcast"
            );
            assert_eq!(first, second, "the second run reports the transaction of the first");
            assert!(matches!(command, Some(TakerSwapCommand::WaitForMakerPayment)));
        }

        fn fee_send_failed(events: &[TakerSwapEvent]) -> String {
            match events {
                [TakerSwapEvent::TakerFeeSendFailed(err)] => err.error.clone(),
                other => panic!("expected TakerFeeSendFailed, got {other:?}"),
            }
        }

        fn saved_fee_of(ctx: &MmArc, uuid: Uuid) -> Option<Vec<u8>> {
            match block_on(SavedSwap::load_my_swap_from_db(ctx, uuid)).unwrap() {
                Some(SavedSwap::Taker(saved)) => saved.signed_taker_fee.map(|bytes| bytes.0),
                other => panic!("expected a taker record, got {other:?}"),
            }
        }

        /// The signed fee is in the swap's record before the coin is asked to broadcast it.
        #[test]
        fn the_signed_fee_is_saved_before_it_is_broadcast() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            let (ctx_seen, uuid_seen) = (ctx.clone(), uuid);
            TestCoin::send_taker_fee_saved_first.mock_safe(move |_, _, _, _, save| {
                let tx = sign();
                let (ctx, uuid) = (ctx_seen.clone(), uuid_seen);
                MockResult::Return(Box::pin(async move {
                    if save(tx.tx_hex()).await.is_err() {
                        return Some(Err(coins::TransactionErr::Plain("not saved".into())));
                    }
                    let saved = match SavedSwap::load_my_swap_from_db(&ctx, uuid).await {
                        Ok(Some(SavedSwap::Taker(saved))) => saved.signed_taker_fee.map(|bytes| bytes.0),
                        other => panic!("expected a taker record, got {other:?}"),
                    };
                    assert_eq!(saved, Some(tx.tx_hex()), "saved before the broadcast");
                    Some(broadcast(&tx).map(|_| tx))
                }))
            });

            let (_, events) = run_fee_step_from_record(&ctx, &uuid);
            let sent = fee_sent(&events);

            assert_eq!(
                saved_fee_of(&ctx, uuid),
                Some(sent.tx_hex.0),
                "the record keeps the broadcast fee"
            );
            assert_eq!(broadcast_asks(), 1);
        }

        /// A save that fails ends the step as a failed fee send, and nothing is broadcast.
        #[test]
        fn a_fee_that_cannot_be_saved_is_not_broadcast() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            let maker_coin = MmCoinEnum::Test(TestCoin::default());
            let taker_coin = MmCoinEnum::Test(TestCoin::default());
            let (swap, _) = block_on(TakerSwap::load_from_db_by_uuid(
                ctx.clone(),
                maker_coin,
                taker_coin,
                &uuid,
            ))
            .unwrap();
            // The record is gone between the load and the fee step: the save cannot be done.
            std::fs::remove_file(my_swap_file_path(&ctx, &uuid)).unwrap();

            let (command, events) = block_on(swap.handle_command(TakerSwapCommand::SendTakerFee)).unwrap();

            let error = fee_send_failed(&events);
            assert!(error.contains("not saved"), "{error}");
            assert_eq!(signed(), 1);
            assert_eq!(broadcast_asks(), 0, "nothing was broadcast");
            assert!(matches!(command, Some(TakerSwapCommand::Finish)));
        }

        /// A fee step that runs again, after a run that saved the fee, signs nothing: it broadcasts the saved bytes.
        #[test]
        fn a_fee_step_that_runs_again_signs_nothing() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();

            let (_, first) = run_fee_step_from_record(&ctx, &uuid);
            fee_sent(&first);
            let (_, second) = run_fee_step_from_record(&ctx, &uuid);
            fee_sent(&second);
            let (_, third) = run_fee_step_from_record(&ctx, &uuid);
            fee_sent(&third);

            assert_eq!(signed(), 1, "one fee transaction was signed in the swap");
        }

        /// A run cut before `TakerFeeSent` is saved leaves the fee in the record and `Negotiated` as the last saved
        /// event; the step that resumes from that record signs nothing and reports the same transaction.
        #[test]
        fn a_run_cut_before_the_fee_event_resumes_with_the_saved_fee() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();

            let (_, first) = run_fee_step_from_record(&ctx, &uuid);
            let first = fee_sent(&first);

            assert_eq!(
                saved_fee_of(&ctx, uuid),
                Some(first.tx_hex.0.clone()),
                "the record holds the fee"
            );
            match block_on(SavedSwap::load_my_swap_from_db(&ctx, uuid)).unwrap() {
                Some(SavedSwap::Taker(saved)) => {
                    let last = saved.events.last().expect("the record has events");
                    assert!(matches!(last.event, TakerSwapEvent::Negotiated(_)), "the run was cut");
                },
                _ => panic!("expected a taker record"),
            }
            assert_eq!(signed(), 1);

            let (_, resumed) = run_fee_step_from_record(&ctx, &uuid);
            let resumed = fee_sent(&resumed);

            assert_eq!(signed(), 1, "the resumed step signed nothing");
            assert_eq!(resumed, first, "the resumed step reports the same transaction");
        }

        /// A saved fee that cannot be broadcast and that the chain does not show ends the step as a failed fee
        /// send; no replacement is signed, and the error text does not carry the signed transaction.
        #[test]
        fn a_saved_fee_that_cannot_be_broadcast_and_is_not_on_chain_fails_the_step() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            let (_, first) = run_fee_step_from_record(&ctx, &uuid);
            let first = fee_sent(&first);
            chain_drops_and_refuses();

            let (command, second) = run_fee_step_from_record(&ctx, &uuid);

            let error = fee_send_failed(&second);
            assert!(error.contains("<signed fee transaction>"), "{error}");
            assert!(!error.contains(&hex::encode(&first.tx_hex.0)), "{error}");
            assert_eq!(signed(), 1, "no replacement was signed");
            assert_eq!(distinct_broadcast(), 1);
            assert!(matches!(command, Some(TakerSwapCommand::Finish)));
        }

        /// A coin on the default sends its fee as before, and the record keeps no signed fee.
        #[test]
        fn a_coin_on_the_default_sends_its_fee_as_before() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_default_fee_coin();

            let (command, events) = run_fee_step_from_record(&ctx, &uuid);

            fee_sent(&events);
            assert_eq!((signed(), broadcast_asks()), (1, 1));
            assert_eq!(saved_fee_of(&ctx, uuid), None);
            assert!(matches!(command, Some(TakerSwapCommand::WaitForMakerPayment)));
        }

        /// A record written before the saved fee existed loads unchanged, is written back without the new member,
        /// and its fee step runs.
        #[test]
        fn an_old_record_loads_unchanged_and_its_fee_step_runs() {
            let old: TakerSavedSwap = json::from_str(SAVED_WITH_TAKER_COIN_HTLC_PUB).unwrap();
            assert_eq!(old.signed_taker_fee, None);
            let written = json::to_value(&old).unwrap();
            assert!(written.get("signed_taker_fee").is_none(), "{written}");
            let reread: TakerSavedSwap = json::from_value(written).unwrap();
            assert_eq!(reread, old);

            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            let (command, events) = run_fee_step_from_record(&ctx, &uuid);
            fee_sent(&events);
            assert!(matches!(command, Some(TakerSwapCommand::WaitForMakerPayment)));
        }

        /// The saved fee is in no RPC answer: the redacted copy that every answer, the report and the statistics
        /// copy are made from does not carry it, nor does the `my_swap_status` answer.
        #[test]
        fn the_saved_fee_is_in_no_rpc_answer() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            let (_, events) = run_fee_step_from_record(&ctx, &uuid);
            let sent = fee_sent(&events);
            let fee_hex = hex::encode(&sent.tx_hex.0);
            assert_eq!(saved_fee_of(&ctx, uuid), Some(sent.tx_hex.0.clone()));

            match block_on(SavedSwap::load_my_swap_secrets_hidden(&ctx, uuid)).unwrap() {
                Some(SavedSwap::Taker(hidden)) => assert_eq!(hidden.signed_taker_fee, None),
                other => panic!("expected a taker record, got {other:?}"),
            }
            let answer = block_on(crate::mm2::lp_swap::my_swap_status(
                ctx.clone(),
                json!({ "params": { "uuid": uuid } }),
            ))
            .unwrap();
            let body = String::from_utf8(answer.into_body()).unwrap();
            assert!(!body.contains("signed_taker_fee"), "{body}");
            assert!(!body.contains(&fee_hex), "{body}");
        }

        /// Writes `bytes` into the record of the swap as its saved fee, as another fee step of the same swap would.
        async fn record_gains_signed_fee(ctx: &MmArc, uuid: Uuid, bytes: Vec<u8>) {
            let mut saved = match SavedSwap::load_my_swap_from_db(ctx, uuid).await {
                Ok(Some(SavedSwap::Taker(saved))) => saved,
                other => panic!("expected a taker record, got {other:?}"),
            };
            saved.signed_taker_fee = Some(bytes.into());
            SavedSwap::Taker(saved).save_to_db(ctx).await.unwrap();
        }

        /// The save refuses when the record already holds a signed fee that this fee step did not save: the record
        /// gains another fee after the step's first read and before its save. Nothing is broadcast, the step fails,
        /// and the record keeps the fee it held.
        #[test]
        fn the_save_refuses_a_record_holding_a_fee_this_step_did_not_save() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            let other = fee_tx(100).tx_hex();
            let (ctx_seen, uuid_seen, other_seen) = (ctx.clone(), uuid, other.clone());
            TestCoin::send_taker_fee_saved_first.mock_safe(move |_, _, _, _, save| {
                let tx = sign();
                let (ctx, uuid, other) = (ctx_seen.clone(), uuid_seen, other_seen.clone());
                MockResult::Return(Box::pin(async move {
                    record_gains_signed_fee(&ctx, uuid, other).await;
                    if let Err(e) = save(tx.tx_hex()).await {
                        return Some(Err(coins::TransactionErr::Plain(format!("not saved: {e}"))));
                    }
                    Some(broadcast(&tx).map(|_| tx))
                }))
            });

            let (command, events) = run_fee_step_from_record(&ctx, &uuid);

            let error = fee_send_failed(&events);
            assert!(error.contains("not saved"), "{error}");
            assert!(!error.contains(&hex::encode(&other)), "{error}");
            assert!(!error.contains(&hex::encode(fee_tx(1).tx_hex())), "{error}");
            assert_eq!(broadcast_asks(), 0, "nothing was broadcast");
            assert_eq!(
                saved_fee_of(&ctx, uuid),
                Some(other),
                "the record keeps the fee it held"
            );
            assert!(matches!(command, Some(TakerSwapCommand::Finish)));
        }

        /// The repeat inside one send (the retry at a raised fee rate) replaces the fee this same step saved: the
        /// record holds the second bytes.
        #[test]
        fn the_repeat_inside_one_send_replaces_the_fee_this_step_saved() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            TestCoin::send_taker_fee_saved_first.mock_safe(|_, _, _, _, save| {
                let (first, second) = (sign(), sign());
                MockResult::Return(Box::pin(async move {
                    for tx in [&first, &second] {
                        if let Err(e) = save(tx.tx_hex()).await {
                            return Some(Err(coins::TransactionErr::Plain(format!("not saved: {e}"))));
                        }
                    }
                    Some(broadcast(&second).map(|_| second))
                }))
            });

            let (_, events) = run_fee_step_from_record(&ctx, &uuid);

            let sent = fee_sent(&events);
            assert_eq!(sent.tx_hex.0, fee_tx(2).tx_hex());
            assert_eq!(
                saved_fee_of(&ctx, uuid),
                Some(fee_tx(2).tx_hex()),
                "the record holds the second bytes"
            );
        }

        /// The same bytes saved twice succeed: the record holds them once.
        #[test]
        fn the_same_fee_saved_twice_succeeds() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            TestCoin::send_taker_fee_saved_first.mock_safe(|_, _, _, _, save| {
                let tx = sign();
                MockResult::Return(Box::pin(async move {
                    for _ in 0..2 {
                        if let Err(e) = save(tx.tx_hex()).await {
                            return Some(Err(coins::TransactionErr::Plain(format!("not saved: {e}"))));
                        }
                    }
                    Some(broadcast(&tx).map(|_| tx))
                }))
            });

            let (_, events) = run_fee_step_from_record(&ctx, &uuid);

            let sent = fee_sent(&events);
            assert_eq!(saved_fee_of(&ctx, uuid), Some(sent.tx_hex.0));
            assert_eq!(broadcast_asks(), 1);
        }

        /// The placeholder replaces the signed fee in an error text, in either case of its hex.
        #[test]
        fn an_error_text_never_carries_the_signed_fee() {
            let bytes = [0xab, 0xcd, 0x01];
            let text = "lower abcd01, upper ABCD01, other abcd02".to_owned();
            assert_eq!(
                without_signed_fee(text, &bytes),
                "lower <signed fee transaction>, upper <signed fee transaction>, other abcd02"
            );
            assert_eq!(without_signed_fee("abc".to_owned(), &[]), "abc");
        }

        /// A signed fee that is text itself, the JSON of a Sia transaction, is replaced as that text and as its hex.
        #[test]
        fn an_error_text_never_carries_a_signed_fee_that_is_text() {
            let fee = r#"{"siacoinInputs":[],"minerFee":"1"}"#;
            let text = format!("refused {fee}, hex {}, other {{\"minerFee\":\"1\"}}", hex::encode(fee));
            assert_eq!(
                without_signed_fee(text, fee.as_bytes()),
                "refused <signed fee transaction>, hex <signed fee transaction>, other {\"minerFee\":\"1\"}"
            );
        }

        /// R27a item 2 with §51.6M R144: a fee send that ended with an error which kept the transaction is followed
        /// on a coin with the read. When no node holds the transaction, the stored text carries the placeholder in
        /// place of the fee the step handed to its save, and it ends with the phrase of how the wait ended.
        #[test]
        fn a_followed_fee_send_that_is_not_held_stores_the_placeholder_and_the_phrase_of_the_wait() {
            use crate::mm2::lp_swap::kept_send_follow::scripted as followed;
            use crate::mm2::lp_swap::kept_send_follow::NO_NODE_HELD_IT;

            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            chain_drops_and_refuses();
            // The coin signs and the swap saves; the broadcast ends with an error that keeps the transaction, and
            // whose text quotes it.
            TestCoin::send_taker_fee_saved_first.mock_safe(|_, _, _, _, save| {
                let tx = sign();
                MockResult::Return(Box::pin(async move {
                    if let Err(e) = save(tx.tx_hex()).await {
                        return Some(Err(coins::TransactionErr::Plain(format!("not saved: {e}"))));
                    }
                    let text = match broadcast(&tx) {
                        Err(refusal) => refusal.get_plain_text_format(),
                        Ok(()) => panic!("the scripted node took a broadcast it refuses"),
                    };
                    Some(Err(coins::TransactionErr::TxRecoverable(tx, text)))
                }))
            });
            // The coin has the read: no node returns the transaction, and the bound for broadcasting it again has
            // passed.
            let script = followed::Coin {
                then: followed::Read::NotTaken,
                ..followed::COIN
            };
            followed::coin_answers(script, &fee_tx(1));
            let (swap, _) = block_on(TakerSwap::load_from_db_by_uuid(
                ctx.clone(),
                MmCoinEnum::Test(TestCoin::default()),
                MmCoinEnum::Test(TestCoin::default()),
                &uuid,
            ))
            .unwrap();

            let follow = followed::PAST_THE_REBROADCAST_BOUND;
            let (command, events) = block_on(swap.send_taker_fee_following(follow)).unwrap();

            let error = fee_send_failed(&events);
            let fee_hex = hex::encode(fee_tx(1).tx_hex());
            assert!(
                error.contains("the node refused the transaction <signed fee transaction>"),
                "the stored text does not carry the send's error with the placeholder"
            );
            assert!(
                !error.contains(&fee_hex) && !error.contains(&fee_hex.to_uppercase()),
                "the stored text carries the signed fee"
            );
            assert!(
                error.ends_with(&format!("; {}", NO_NODE_HELD_IT)),
                "the stored text does not end with the phrase of how the wait ended"
            );
            assert!(
                followed::lines(&uuid).iter().all(|(_, line)| !line.contains(&fee_hex)),
                "a line of the wait carries the signed fee"
            );
            assert_eq!(
                saved_fee_of(&ctx, uuid),
                Some(fee_tx(1).tx_hex()),
                "the record keeps the fee it saved"
            );
            assert_eq!((signed(), broadcast_asks()), (1, 1));
            assert_eq!((followed::reads(), followed::broadcasts()), (2, 0));
            assert!(
                matches!(command, Some(TakerSwapCommand::Finish)),
                "a failed fee send does not finish the swap"
            );
        }

        /// The record holds the fee, the run is cut before `TakerFeeSent` is saved, and the broadcast of the saved
        /// fee in the resumed step ends with an error that keeps the transaction, once per kind of such an error:
        /// the step follows the saved fee and signs nothing, whether a node holds it in the end or not.
        #[test]
        fn a_saved_fee_whose_broadcast_ends_with_an_error_is_followed_and_signed_once() {
            use crate::mm2::lp_swap::kept_send_follow::scripted as followed;
            use coins::FailedBroadcastKind::*;

            let held = followed::Coin {
                then: followed::Read::Held,
                ..followed::COIN
            };
            let not_held = followed::Coin {
                then: followed::Read::NotTaken,
                ..followed::COIN
            };
            for kind in [
                None,
                Some(EveryNodeRefused),
                Some(NotEveryNodeAnswered),
                Some(NodeAlreadyHasIt),
            ] {
                for (script, is_held) in [(held, true), (not_held, false)] {
                    let ctx = node_with_records();
                    let uuid = save_record_at_negotiated(&ctx);
                    script_fee_coin();
                    let (_, first) = run_fee_step_from_record(&ctx, &uuid);
                    let first = fee_sent(&first);
                    assert_eq!(saved_fee_of(&ctx, uuid), Some(first.tx_hex.0.clone()));

                    TestCoin::broadcast_saved_taker_fee.mock_safe(move |_, bytes| {
                        assert!(
                            bytes == fee_tx(1).tx_hex(),
                            "the step broadcasts other bytes than the saved ones"
                        );
                        let err = followed::send_error_keeping(&fee_tx(1), kind);
                        MockResult::Return(Box::pin(futures::future::ready(Some(Err(err)))))
                    });
                    followed::coin_answers(script, &fee_tx(1));
                    let swap = loaded_swap(&ctx, &uuid);
                    let follow = followed::PAST_THE_REBROADCAST_BOUND;
                    let (command, resumed) = block_on(swap.send_taker_fee_following(follow)).unwrap();

                    if is_held {
                        assert_eq!(fee_sent(&resumed), first, "the resumed step reports another fee");
                        assert!(matches!(command, Some(TakerSwapCommand::WaitForMakerPayment)));
                    } else {
                        assert!(fee_send_failed(&resumed).contains(followed::SEND_ERROR));
                        assert!(matches!(command, Some(TakerSwapCommand::Finish)));
                    }
                    assert_eq!((kind, is_held, signed()), (kind, is_held, 1));
                    assert_eq!(saved_fee_of(&ctx, uuid), Some(first.tx_hex.0));
                }
            }
        }

        // The failed fee send of a node that is stopping (CRD ch.51 R27 with the stop rule of the swap steps): the
        // fee step runs from a saved record, and the decision of the run for its batch is asked with the stop flag
        // set or not. The decision is `TakerSwap::decide_batch`, the function the run loop asks.

        use crate::mm2::lp_swap::swap_step_stop::RunEnd;

        /// What the decision does with the single failed event of the fee step: the event is not saved, and the run
        /// ends before the step is repeated.
        const NOT_SAVED: (usize, RunEnd) = (0, RunEnd::UnsavedFailure);
        /// The event is saved, and the run ends before its next step.
        const SAVED_AND_ENDS: (usize, RunEnd) = (1, RunEnd::BeforeNextStep);
        /// The node is not stopping: the event is saved, and the run goes on.
        const SAVED_AND_GOES_ON: (usize, RunEnd) = (1, RunEnd::Continues);

        fn loaded_swap(ctx: &MmArc, uuid: &Uuid) -> TakerSwap {
            block_on(TakerSwap::load_from_db_by_uuid(
                ctx.clone(),
                MmCoinEnum::Test(TestCoin::default()),
                MmCoinEnum::Test(TestCoin::default()),
                uuid,
            ))
            .unwrap()
            .0
        }

        /// A failed fee step: the swap that ran it, its next command and its events.
        struct FailedStep {
            swap: TakerSwap,
            command: Option<TakerSwapCommand>,
            events: Vec<TakerSwapEvent>,
            ctx: MmArc,
            uuid: Uuid,
        }

        impl FailedStep {
            fn run(ctx: MmArc, uuid: Uuid, swap: TakerSwap) -> FailedStep {
                let (command, events) = block_on(swap.handle_command(TakerSwapCommand::SendTakerFee)).unwrap();
                assert!(matches!(command, Some(TakerSwapCommand::Finish)), "{command:?}");
                fee_send_failed(&events);
                FailedStep {
                    swap,
                    command,
                    events,
                    ctx,
                    uuid,
                }
            }

            /// The decision of the run for the batch of this step.
            fn decision(&self, stopping: bool) -> (usize, RunEnd) {
                let decision = self.swap.decide_batch(&self.events, self.command.is_some(), stopping);
                (decision.keep, decision.end)
            }
        }

        /// A failed fee send whose error keeps the transaction, on a coin on the default; no node holds it.
        fn case_default_coin_error_keeps_the_transaction() -> FailedStep {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_default_fee_coin();
            TestCoin::send_taker_fee.mock_safe(|_, _, _, _| {
                let tx = sign();
                MockResult::Return(Box::new(futures01::future::err::<coins::TransactionEnum, _>(
                    coins::TransactionErr::TxRecoverable(tx, "the send failed".to_owned()),
                )))
            });
            let swap = loaded_swap(&ctx, &uuid);
            FailedStep::run(ctx, uuid, swap)
        }

        /// A failed fee send with a plain error without the marker, on a coin on the default.
        fn case_default_coin_plain_error() -> FailedStep {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_default_fee_coin();
            TestCoin::send_taker_fee.mock_safe(|_, _, _, _| {
                sign();
                MockResult::Return(Box::new(futures01::future::err::<coins::TransactionEnum, _>(
                    coins::TransactionErr::Plain("the send failed".to_owned()),
                )))
            });
            let swap = loaded_swap(&ctx, &uuid);
            FailedStep::run(ctx, uuid, swap)
        }

        /// A coin that saves first, whose broadcast is refused: the record holds the fee.
        fn case_saves_first_and_the_broadcast_is_refused() -> FailedStep {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            chain_drops_and_refuses();
            let swap = loaded_swap(&ctx, &uuid);
            FailedStep::run(ctx, uuid, swap)
        }

        /// A coin that saves first, whose save fails: the record holds no fee.
        fn case_saves_first_and_the_save_fails() -> FailedStep {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            let swap = loaded_swap(&ctx, &uuid);
            // The record is gone between the load and the fee step: the save cannot be done.
            std::fs::remove_file(my_swap_file_path(&ctx, &uuid)).unwrap();
            FailedStep::run(ctx, uuid, swap)
        }

        /// A coin on the default whose first send ends with the error that carries the marker: it signed nothing.
        /// Later sends sign and broadcast.
        fn script_marker_error_then_signing() {
            use std::sync::atomic::{AtomicBool, Ordering};
            script_default_fee_coin();
            let first = Arc::new(AtomicBool::new(true));
            TestCoin::send_taker_fee.mock_safe(move |_, _, _, _| {
                if first.swap(false, Ordering::SeqCst) {
                    let text = coins::swap_evidence::send_stopped_before_signing_text("TICKER");
                    return MockResult::Return(Box::new(futures01::future::err::<coins::TransactionEnum, _>(
                        coins::TransactionErr::Plain(text),
                    )));
                }
                let tx = sign();
                MockResult::Return(Box::new(futures01::future::result(broadcast(&tx).map(|_| tx))))
            });
        }

        fn case_default_coin_error_carries_the_marker() -> FailedStep {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_marker_error_then_signing();
            let swap = loaded_swap(&ctx, &uuid);
            FailedStep::run(ctx, uuid, swap)
        }

        /// The step ends at the fee deadline, before any send.
        fn case_the_deadline_passed() -> FailedStep {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            let swap = loaded_swap(&ctx, &uuid);
            swap.w().data.started_at = 1;
            FailedStep::run(ctx, uuid, swap)
        }

        /// The step ends before any send because a coin is not ready.
        fn case_a_coin_is_not_ready() -> FailedStep {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            TestCoin::swap_evidence_ready.mock_safe(|_| {
                let result = Err(coins::swap_evidence::not_ready_text(
                    "TICKER",
                    coins::swap_evidence::NotReadyKind::TooFewHostsAnswering,
                ));
                MockResult::Return(Box::pin(async move { result }))
            });
            let swap = loaded_swap(&ctx, &uuid);
            FailedStep::run(ctx, uuid, swap)
        }

        /// The record cannot be read before the send.
        fn case_the_record_cannot_be_read() -> FailedStep {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            let swap = loaded_swap(&ctx, &uuid);
            std::fs::write(my_swap_file_path(&ctx, &uuid), "this is not a record").unwrap();
            FailedStep::run(ctx, uuid, swap)
        }

        /// The step ends before any fee is signed because the taker coin's chain of unconfirmed transactions has no
        /// room.
        fn case_a_full_chain() -> FailedStep {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            let _asked = mock_chain_room(true);
            let swap = loaded_swap(&ctx, &uuid);
            FailedStep::run(ctx, uuid, swap)
        }

        /// Case 1: no node holds the kept transaction, and the record holds no fee: saved, and the event carries no
        /// transaction.
        #[test]
        fn a_stopping_node_saves_a_failed_fee_send_that_kept_the_transaction_on_a_default_coin() {
            let step = case_default_coin_error_keeps_the_transaction();
            let hex = hex::encode(fee_tx(1).tx_hex());
            match step.events.as_slice() {
                [TakerSwapEvent::TakerFeeSendFailed(err)] => {
                    assert!(err.failed_tx.is_none(), "the event carries the fee transaction");
                    assert!(
                        !err.error.contains(&hex),
                        "the text of the event carries the fee transaction"
                    );
                },
                other => panic!("expected TakerFeeSendFailed, got {other:?}"),
            }
            assert_eq!(saved_fee_of(&step.ctx, step.uuid), None);
            assert_eq!(step.decision(true), SAVED_AND_ENDS);
        }

        /// Case 2.
        #[test]
        fn a_stopping_node_saves_a_failed_fee_send_with_a_plain_error() {
            let step = case_default_coin_plain_error();
            assert_eq!(step.decision(true), SAVED_AND_ENDS);
        }

        /// Case 3: the record holds the fee, so the event is not saved, and the repeat of the step signs nothing.
        /// Case 8 (the answer does not outlive its batch) follows in the same test.
        #[test]
        fn a_stopping_node_does_not_save_a_failed_fee_send_when_the_record_holds_the_fee() {
            let step = case_saves_first_and_the_broadcast_is_refused();
            assert!(saved_fee_of(&step.ctx, step.uuid).is_some(), "the record holds no fee");
            assert_eq!(step.decision(true), NOT_SAVED);
            assert_eq!(signed(), 1);

            // The member does not outlive its batch: a later fee failure without an answer is saved.
            let later = [TakerSwapEvent::TakerFeeSendFailed("later".to_owned().into())];
            let decision = step.swap.decide_batch(&later, true, true);
            assert_eq!((decision.keep, decision.end), SAVED_AND_ENDS);

            // The swap resumes at the fee step from its record and signs nothing.
            let (_, again) = run_fee_step_from_record(&step.ctx, &step.uuid);
            fee_send_failed(&again);
            assert_eq!(signed(), 1, "a second fee was signed");
        }

        /// Case 4.
        #[test]
        fn a_stopping_node_saves_a_failed_fee_send_when_the_save_failed() {
            let step = case_saves_first_and_the_save_fails();
            assert_eq!(
                block_on(load_signed_taker_fee(&step.ctx, step.uuid)),
                Ok(None),
                "the record holds a fee"
            );
            assert_eq!(step.decision(true), SAVED_AND_ENDS);
        }

        /// Case 5: the error carries the marker, so the event is not saved, and the repeat of the step signs
        /// exactly one fee.
        #[test]
        fn a_stopping_node_does_not_save_a_failed_fee_send_that_signed_nothing() {
            let step = case_default_coin_error_carries_the_marker();
            assert_eq!(signed(), 0);
            assert_eq!(step.decision(true), NOT_SAVED);

            let (command, events) = run_fee_step_from_record(&step.ctx, &step.uuid);
            fee_sent(&events);
            assert_eq!(signed(), 1, "the repeat did not sign exactly one fee");
            assert!(matches!(command, Some(TakerSwapCommand::WaitForMakerPayment)));
        }

        /// Case 6: the step ended before the send, by the deadline or because a coin is not ready.
        #[test]
        fn a_stopping_node_does_not_save_a_fee_failure_of_a_step_that_ended_before_its_send() {
            assert_eq!(case_the_deadline_passed().decision(true), NOT_SAVED);
            // A thread of its own: the mocks of the first case must not reach the second.
            let decision = std::thread::spawn(|| case_a_coin_is_not_ready().decision(true))
                .join()
                .unwrap();
            assert_eq!(decision, NOT_SAVED);
        }

        /// Case 7.
        #[test]
        fn a_stopping_node_saves_a_fee_failure_when_the_record_cannot_be_read() {
            let step = case_the_record_cannot_be_read();
            assert!(fee_send_failed(&step.events).contains("could not be read"));
            assert_eq!(signed(), 0);
            assert_eq!(step.decision(true), SAVED_AND_ENDS);
        }

        /// A full chain: the refusal is saved while the node is stopping and the swap ends, because a resumed swap
        /// gets its places without a new check. No fee was signed or sent.
        #[test]
        fn a_stopping_node_saves_the_refusal_of_a_full_chain_and_the_swap_ends() {
            let step = case_a_full_chain();
            assert!(fee_send_failed(&step.events).contains("waiting for a block"));
            assert_eq!((signed(), broadcast_asks()), (0, 0), "a fee was signed or sent");
            assert_eq!(step.decision(true), SAVED_AND_ENDS);
        }

        /// Case 9: with the stop flag not set, every one of the cases is saved and the run goes on.
        #[test]
        fn a_node_that_is_not_stopping_saves_every_failed_fee_send_and_goes_on() {
            let cases: [fn() -> FailedStep; 9] = [
                case_a_full_chain,
                case_default_coin_error_keeps_the_transaction,
                case_default_coin_plain_error,
                case_saves_first_and_the_broadcast_is_refused,
                case_saves_first_and_the_save_fails,
                case_default_coin_error_carries_the_marker,
                case_the_deadline_passed,
                case_a_coin_is_not_ready,
                case_the_record_cannot_be_read,
            ];
            for case in cases {
                // Each case in a thread of its own: its mocks and its scripted chain stay in it.
                let decision = std::thread::spawn(move || case().decision(false)).join().unwrap();
                assert_eq!(decision, SAVED_AND_GOES_ON);
            }
        }

        /// A taker swap of its own node whose start step fails, run as `run_taker_swap` runs its loop (the run itself
        /// needs the peer-to-peer context of a whole node, so the loop is driven here in its order: the step, the
        /// decision, the save and the apply of the kept events, then the end of the batch). Returns the saved record.
        fn drive_a_swap_whose_start_fails(stopping: bool) -> TakerSavedSwap {
            let ctx = node_with_records();
            if stopping {
                ctx.stop().unwrap();
            }
            assert_eq!(ctx.is_stopping(), stopping);
            TestCoin::ticker.mock_safe(|_| MockResult::Return("TICKER"));
            TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
            TestCoin::min_tx_amount.mock_safe(|_| MockResult::Return(0.into()));
            TestCoin::get_htlc_key_pair.mock_safe(|_| MockResult::Return(key_pair_from_seed(SEED).ok()));
            TestCoin::get_fee_to_send_taker_fee.mock_safe(|_, _, _| {
                MockResult::Return(Box::pin(async {
                    MmError::err(coins::TradePreimageError::InternalError("no fee estimate".to_owned()))
                }))
            });
            let key_pair = key_pair_from_seed(SEED).unwrap();
            let swap = TakerSwap::new(
                ctx.clone(),
                H256Json::default().0.into(),
                1.into(),
                1.into(),
                key_pair,
                new_uuid(),
                None,
                SwapConfirmationsSettings {
                    maker_coin_confs: 1,
                    maker_coin_nota: false,
                    taker_coin_confs: 1,
                    taker_coin_nota: false,
                },
                MmCoinEnum::Test(TestCoin::default()),
                MmCoinEnum::Test(TestCoin::default()),
                7800,
                None,
            );
            let mut command = TakerSwapCommand::Start;
            for _ in 0..4 {
                let (next, events) = block_on(swap.handle_command(command)).unwrap();
                let decision = swap.decide_batch(&events, next.is_some(), ctx.is_stopping());
                for event in events.into_iter().take(decision.keep) {
                    let to_save = TakerSavedEvent {
                        timestamp: now_ms(),
                        event: event.clone(),
                    };
                    block_on(save_my_taker_swap_event(&ctx, &swap, to_save)).unwrap();
                    swap.apply_event(event);
                }
                if decision.end != RunEnd::Continues {
                    break;
                }
                match next {
                    Some(c) => command = c,
                    None => break,
                }
            }
            match block_on(SavedSwap::load_my_swap_from_db(&ctx, swap.uuid)).unwrap() {
                Some(SavedSwap::Taker(saved)) => saved,
                _ => panic!("expected the record of a taker swap"),
            }
        }

        /// A swap whose start fails has the record `StartFailed`, `Finished` whether the node is stopping or not, and
        /// the record is finished: a later start cannot finish it.
        #[test]
        fn a_swap_whose_start_fails_is_finished_also_while_the_node_is_stopping() {
            for stopping in [true, false] {
                let saved = std::thread::spawn(move || drive_a_swap_whose_start_fails(stopping))
                    .join()
                    .unwrap();
                assert!(
                    matches!(saved.events.iter().map(|e| &e.event).collect::<Vec<_>>().as_slice(), [
                        TakerSwapEvent::StartFailed(_),
                        TakerSwapEvent::Finished
                    ]),
                    "the record is not StartFailed, Finished"
                );
                assert!(saved.is_finished(), "the record is not finished");
            }
        }

        /// The record of a send of `tx`.
        fn sent_ident(tx: coins::TransactionEnum) -> TransactionIdentifier {
            TransactionIdentifier {
                tx_hex: tx.tx_hex().into(),
                tx_hash: tx.tx_hash(),
                chain_refund: None,
            }
        }

        /// The requests the taker coin's chain-room check was asked, in order.
        type Asked = std::sync::Arc<std::sync::Mutex<Vec<coins::ChainRoomRequest>>>;

        fn mock_chain_room(refuse: bool) -> Asked {
            let asked: Asked = Default::default();
            let seen = asked.clone();
            TestCoin::unconfirmed_chain_room.mock_safe(move |_, request| {
                seen.lock().unwrap().push(request);
                let answer = match refuse {
                    true => Err(coins::ChainRoomRefusal {
                        ticker: "ticker".into(),
                        count: 24,
                        limit: 23,
                        cause: Default::default(),
                    }),
                    false => Ok(()),
                };
                MockResult::Return(Box::pin(async move { answer }))
            });
            asked
        }

        /// Maintainer decisions of 2026-12-14 and 2026-12-15: a taker coin whose chain of unconfirmed transactions
        /// has no room for the swap's sends stops the swap before any fee is signed or sent.
        #[test]
        fn a_full_chain_stops_the_swap_before_the_fee() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            let asked = mock_chain_room(true);

            let (command, events) = run_fee_step_from_record(&ctx, &uuid);

            let error = fee_send_failed(&events);
            assert!(
                error.ends_with(
                    "ticker: too many of this wallet's transactions are waiting for a block (24 of 23); wait for the \
                     next block and try again"
                ),
                "{error}"
            );
            assert!(matches!(command, Some(TakerSwapCommand::Finish)));
            assert_eq!((signed(), broadcast_asks()), (0, 0), "no fee was signed or sent");
            let asked = asked.lock().unwrap();
            assert_eq!(asked.len(), 1, "only the taker coin has places: {asked:?}");
            assert_eq!(asked[0].places, 2, "the fee and the payment");
            assert_eq!(asked[0].reserve_for, Some(*uuid.as_bytes()));
        }

        /// A shielded taker coin whose own change would cover the payment but is not confirmed yet stops the swap before
        /// any fee is signed or sent, with the text of that cause (maintainer decision of 2026-12-30, Reloaded-original).
        #[test]
        fn unconfirmed_change_stops_the_swap_before_the_fee() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            TestCoin::unconfirmed_chain_room.mock_safe(|_, _| {
                let answer = Err(coins::ChainRoomRefusal::change_unconfirmed("ticker"));
                MockResult::Return(Box::pin(async move { answer }))
            });

            let (command, events) = run_fee_step_from_record(&ctx, &uuid);

            let error = fee_send_failed(&events);
            assert!(
                error.ends_with("ticker: the change of an own transaction is not confirmed yet"),
                "{error}"
            );
            assert!(matches!(command, Some(TakerSwapCommand::Finish)));
            assert_eq!((signed(), broadcast_asks()), (0, 0), "no fee was signed or sent");
        }

        /// A taker coin with room: the places are asked for in the step of the check, and the fee is sent.
        #[test]
        fn a_chain_with_room_reserves_the_places_and_sends_the_fee() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            let asked = mock_chain_room(false);

            let (_, events) = run_fee_step_from_record(&ctx, &uuid);

            fee_sent(&events);
            let asked = asked.lock().unwrap();
            assert_eq!(asked.len(), 1);
            assert_eq!((asked[0].places, asked[0].reserve_for), (2, Some(*uuid.as_bytes())));
            assert!(asked[0].amount > 0.into(), "the swap's amount and its fee");
        }

        /// A swap resumed from its record takes back the places of the sends it has not made yet: the fee and the
        /// payment before the fee step, the payment after it, none at the end.
        #[test]
        fn a_resumed_swap_needs_the_places_of_the_sends_it_has_not_made() {
            use crate::mm2::lp_swap::chain_places::SwapPlaces;
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            let (swap, _) = block_on(TakerSwap::load_from_db_by_uuid(
                ctx.clone(),
                MmCoinEnum::Test(TestCoin::default()),
                MmCoinEnum::Test(TestCoin::default()),
                &uuid,
            ))
            .unwrap();
            let places = |command| swap.remaining_chain_places(&command);
            let taker = |n| SwapPlaces {
                maker_coin: 0,
                taker_coin: n,
            };
            assert_eq!(places(TakerSwapCommand::SendTakerFee), taker(2));
            assert_eq!(places(TakerSwapCommand::WaitForMakerPayment), taker(1));
            assert_eq!(places(TakerSwapCommand::SendTakerPayment), taker(1));
            assert_eq!(places(TakerSwapCommand::WaitForTakerPaymentSpend), taker(0));
            assert_eq!(places(TakerSwapCommand::Finish), taker(0));
            swap.apply_event(TakerSwapEvent::TakerFeeSent(sent_ident(fee_tx(1))));
            assert_eq!(
                places(TakerSwapCommand::SendTakerFee),
                taker(1),
                "the fee is sent already"
            );
        }

        /// The place of a send is released when the swap records it as sent: a fee transaction, the payment; a
        /// swap without a fee records an empty fee, which released nothing.
        #[test]
        fn a_recorded_send_releases_one_place() {
            let ctx = node_with_records();
            let uuid = save_record_at_negotiated(&ctx);
            script_fee_coin();
            let released = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counter = released.clone();
            TestCoin::release_chain_place.mock_safe(move |_, _| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                MockResult::Return(())
            });
            let (swap, _) = block_on(TakerSwap::load_from_db_by_uuid(
                ctx.clone(),
                MmCoinEnum::Test(TestCoin::default()),
                MmCoinEnum::Test(TestCoin::default()),
                &uuid,
            ))
            .unwrap();
            let count = || released.load(std::sync::atomic::Ordering::SeqCst);
            swap.release_chain_place_of(&TakerSwapEvent::TakerFeeSent(TransactionIdentifier {
                tx_hex: Vec::new().into(),
                tx_hash: Vec::new().into(),
                chain_refund: None,
            }));
            assert_eq!(count(), 0);
            swap.release_chain_place_of(&TakerSwapEvent::TakerFeeSent(sent_ident(fee_tx(1))));
            assert_eq!(count(), 1);
            swap.release_chain_place_of(&TakerSwapEvent::TakerPaymentSent(sent_ident(fee_tx(2))));
            assert_eq!(count(), 2);
            swap.release_chain_place_of(&TakerSwapEvent::MakerPaymentWaitConfirmStarted);
            assert_eq!(count(), 2);
        }
    }

    /// T39.11.s (CRD ch.39 R39.11.28): a taker whose own payment coin cannot be watched is refused at start with
    /// `StartFailed` carrying the coin's error, and the step moves to `Finish`: nothing is sent.
    #[test]
    fn taker_whose_payment_coin_cannot_be_watched_fails_at_start() {
        let swap = taker_swap_with_coins("MAKERCOIN", "SHIELDED");
        TestCoin::ensure_own_payment_watchable.mock_safe(|coin| {
            MockResult::Return(Box::pin(futures::future::ready(if coin.ticker() == "SHIELDED" {
                Err("SHIELDED: the taker could not watch its payment for the maker's spend".to_owned())
            } else {
                Ok(())
            })))
        });
        TestCoin::send_taker_fee.mock_safe(|_, _, _, _| panic!("no taker fee may be sent"));

        let (command, events) = block_on(swap.refuse_if_own_payment_unwatchable()).expect("a refusal");

        assert!(matches!(command, Some(TakerSwapCommand::Finish)));
        match events.as_slice() {
            [TakerSwapEvent::StartFailed(err)] => {
                assert!(
                    err.error
                        .contains("SHIELDED: the taker could not watch its payment for the maker's spend"),
                    "{}",
                    err.error
                )
            },
            other => panic!("expected StartFailed, got {other:?}"),
        }
    }

    /// T39.11.s, taker: a coin that can be watched, or one with nothing to check, lets the swap proceed; the
    /// question is put to the taker coin only, so a taker paying another coin is unaffected by a maker coin
    /// that could not be watched.
    #[test]
    fn taker_paying_another_coin_is_not_refused() {
        let swap = taker_swap_with_coins("SHIELDED", "TRANSPARENT");
        TestCoin::ensure_own_payment_watchable.mock_safe(|coin| {
            MockResult::Return(Box::pin(futures::future::ready(if coin.ticker() == "SHIELDED" {
                Err("SHIELDED cannot be watched".to_owned())
            } else {
                Ok(())
            })))
        });

        assert!(block_on(swap.refuse_if_own_payment_unwatchable()).is_none());
    }

    /// The default answer, unmocked, is `Ok`: a coin with nothing to check never refuses.
    #[test]
    fn taker_coin_with_nothing_to_check_is_not_refused() {
        let swap = taker_swap_with_coins("MAKERCOIN", "TRANSPARENT");
        assert!(block_on(swap.refuse_if_own_payment_unwatchable()).is_none());
    }

    /// T39.11.r, taker: a transparent coin asks in a fresh swap and in a restored one.
    #[test]
    fn taker_swap_asks_the_already_sent_question_for_a_transparent_coin() {
        for fresh in [true, false] {
            let (searches, sends, _) = run_taker_payment_step(fresh, false, false);
            assert_eq!((searches, sends), (1, 1), "fresh: {fresh}");
        }
    }

    /// T21 (CRD ch.51 R29): the send deadline is the swap's stored `maker_payment_wait`, not start + 1/3 of the lock
    /// duration. The stored value is set well apart from start + 1/3 so the test proves which one is used.
    #[test]
    fn taker_payment_deadline_is_the_stored_maker_payment_wait() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEND_CALLS: AtomicUsize = AtomicUsize::new(0);

        let taker_swap = taker_swap_for_payment_stage();
        let now = now_ms() / 1000;
        let lock_duration = taker_swap.r().data.lock_duration;
        // Started so that start + 1/3 of the lock duration is already 100 s past, while the stored wait is 1000 s ahead.
        taker_swap.w().data.started_at = now - lock_duration / 3 - 100;
        taker_swap.w().data.maker_payment_wait = now + 1000;
        assert!(taker_swap.r().data.started_at + lock_duration / 3 < now);
        TestCoin::check_if_my_payment_sent
            .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(None))));
        TestCoin::send_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SEND_CALLS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        // Between start + 1/3 and the stored wait: the payment is sent.
        let (command, events) = block_on(taker_swap.send_taker_payment()).unwrap();
        assert!(matches!(command, Some(TakerSwapCommand::WaitForTakerPaymentSpend)));
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], TakerSwapEvent::TakerPaymentSent(_)));
        assert_eq!(SEND_CALLS.load(Ordering::SeqCst), 1);

        // Past the stored wait: payment-failed Timeout naming that deadline, no further send.
        let passed = now_ms() / 1000 - 10;
        taker_swap.w().data.maker_payment_wait = passed;
        let (command, events) = block_on(taker_swap.send_taker_payment()).unwrap();
        assert!(matches!(command, Some(TakerSwapCommand::Finish)));
        assert_eq!(events.len(), 1);
        match &events[0] {
            TakerSwapEvent::TakerPaymentTransactionFailed(err) => {
                assert!(err.error.contains("Timeout"), "{}", err.error);
                assert!(err.error.contains(&format!("> {passed}")), "{}", err.error);
            },
            other => panic!("expected TakerPaymentTransactionFailed, got {other:?}"),
        }
        assert_eq!(SEND_CALLS.load(Ordering::SeqCst), 1, "no second send past the deadline");
    }

    #[test]
    fn test_recover_funds_taker_swap_taker_payment_errored_but_sent_not_spent() {
        let taker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeSendFailed","MakerPaymentValidateFailed","TakerPaymentTransactionFailed","TakerPaymentDataSendFailed","TakerPaymentWaitForSpendFailed","MakerPaymentSpendFailed","TakerPaymentRefunded","TakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker":"1bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","maker_amount":"3.54932734","maker_coin":"KMD","maker_coin_start_block":1452970,"maker_payment_confirmations":1,"maker_payment_wait":1563746537,"my_persistent_pub":"03101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9","started_at":1563743937,"taker_amount":"0.02004833998671660000000000","taker_coin":"ETH","taker_coin_start_block":8196380,"taker_payment_confirmations":1,"taker_payment_lock":1563751737,"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"},"type":"Started"},"timestamp":1563743937741},{"event":{"data":{"maker_payment_locktime":1563759539,"maker_pubkey":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret_hash":"432c8272ac59b47dea2d299b5cf1ee64ea1917b9"},"type":"Negotiated"},"timestamp":1563744003530},{"event":{"data":{"tx_hash":"a59203eb2328827de00bed699a29389792906e4f39fdea145eb40dc6b3821bd6","tx_hex":"f8690284ee6b280082520894d8997941dd1346e9231118d5685d866294f59e5b865af3107a4000801ca0743d2b7c9fad65805d882179062012261be328d7628ae12ee08eff8d7657d993a07eecbd051f49d35279416778faa4664962726d516ce65e18755c9b9406a9c2fd"},"type":"TakerFeeSent"},"timestamp":1563744020598},{"event":{"data":{"tx_hash":"0cf4acbcefde53645851c5c6053ea61fe0cbb5f828a906d69eb809e0b071a03b","tx_hex":"0400008085202f89025d5ae3e8c87418c9b735f8f2f7d29e26820c33c9f30d53f2d31f8b99ea9b1490010000006a47304402201185c06ca575261c539b287175751b7de642eb7466c59128639a19b4c2dd2f9b02201c8c4167d581864bedd4d1deb5596472e6e3ce29fe9e7996907a7b59c905d5490121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff06dbf9971c8dfd4a0c8c49f4f15c51de59ba13b2efa702682e26869843af9a87000000006a473044022012b47c12c7f6ad7d8b778fc4b5dcfd56a39325daf302f56e7b84753ba5216cfa022076bf571cf9e20facf70d2f134e8ed2de67aa08581a27ff3128bf93a9b594ac770121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff02fed727150000000017a914d5268b31131a652f9b6ddf57db62f02285cdfad1874e1d7835000000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac37cf345d000000000000000000000000000000"},"type":"MakerPaymentReceived"},"timestamp":1563744071778},{"event":{"type":"MakerPaymentWaitConfirmStarted"},"timestamp":1563744071781},{"event":{"type":"MakerPaymentValidatedAndConfirmed"},"timestamp":1563744118073},{"event":{"data":{"error":"lp_swap:1888] eth:654] RPC error: Error { code: ServerError(-32010), message: \"Transaction with the same hash was already imported.\", data: None }"},"type":"TakerPaymentTransactionFailed"},"timestamp":1563744118577},{"event":{"type":"Finished"},"timestamp":1563744118580}],"success_events":["Started","Negotiated","TakerFeeSent","MakerPaymentReceived","MakerPaymentWaitConfirmStarted","MakerPaymentValidatedAndConfirmed","TakerPaymentSent","TakerPaymentSpent","MakerPaymentSpent","Finished"],"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"}"#;
        let taker_saved_swap: TakerSavedSwap = json::from_str(taker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));

        static mut MY_PAYMENT_SENT_CALLED: bool = false;
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            unsafe { MY_PAYMENT_SENT_CALLED = true };
            MockResult::Return(Box::new(futures01::future::ok(Some(eth_tx_for_test().into()))))
        });

        static mut TX_SPEND_CALLED: bool = false;
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            unsafe { TX_SPEND_CALLED = true };
            MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
        });

        static mut TAKER_PAYMENT_REFUND_CALLED: bool = false;
        TestCoin::send_taker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            unsafe { TAKER_PAYMENT_REFUND_CALLED = true };
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (taker_swap, _) = TakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_taker(taker_saved_swap, &ctx),
        )
        .unwrap();
        let actual = block_on(taker_swap.recover_funds()).unwrap();
        let expected = RecoveredSwap {
            action: RecoveredSwapAction::RefundedMyPayment,
            coin: "ticker".to_string(),
            transaction: eth_tx_for_test().into(),
        };
        assert_eq!(expected, actual);
        assert!(unsafe { MY_PAYMENT_SENT_CALLED });
        assert!(unsafe { TX_SPEND_CALLED });
        assert!(unsafe { TAKER_PAYMENT_REFUND_CALLED });
    }

    /// The saved swap of the tests below: a taker payment of a shielded-style coin whose HTLC key is a per-swap
    /// key pair, which is not the node's persistent key.
    pub(super) const SAVED_WITH_TAKER_COIN_HTLC_PUB: &str = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeSendFailed","MakerPaymentValidateFailed","TakerPaymentTransactionFailed","TakerPaymentDataSendFailed","TakerPaymentWaitForSpendFailed","MakerPaymentSpendFailed","TakerPaymentRefunded","TakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker":"1bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","maker_amount":"3.54932734","maker_coin":"KMD","maker_coin_start_block":1452970,"maker_payment_confirmations":1,"maker_payment_wait":1563746537,"my_persistent_pub":"03101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9","started_at":1563743937,"taker_amount":"0.02004833998671660000000000","taker_coin":"ETH","taker_coin_htlc_pubkey":"02ccd091588f2acb3b5320dc53950f7b00fff8dfae39286d745e96bed48f49c580","taker_coin_start_block":8196380,"taker_payment_confirmations":1,"taker_payment_lock":1563751737,"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"},"type":"Started"},"timestamp":1563743937741},{"event":{"data":{"maker_payment_locktime":1563759539,"maker_pubkey":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret_hash":"432c8272ac59b47dea2d299b5cf1ee64ea1917b9"},"type":"Negotiated"},"timestamp":1563744003530},{"event":{"data":{"tx_hash":"a59203eb2328827de00bed699a29389792906e4f39fdea145eb40dc6b3821bd6","tx_hex":"f8690284ee6b280082520894d8997941dd1346e9231118d5685d866294f59e5b865af3107a4000801ca0743d2b7c9fad65805d882179062012261be328d7628ae12ee08eff8d7657d993a07eecbd051f49d35279416778faa4664962726d516ce65e18755c9b9406a9c2fd"},"type":"TakerFeeSent"},"timestamp":1563744020598},{"event":{"data":{"tx_hash":"0cf4acbcefde53645851c5c6053ea61fe0cbb5f828a906d69eb809e0b071a03b","tx_hex":"0400008085202f89025d5ae3e8c87418c9b735f8f2f7d29e26820c33c9f30d53f2d31f8b99ea9b1490010000006a47304402201185c06ca575261c539b287175751b7de642eb7466c59128639a19b4c2dd2f9b02201c8c4167d581864bedd4d1deb5596472e6e3ce29fe9e7996907a7b59c905d5490121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff06dbf9971c8dfd4a0c8c49f4f15c51de59ba13b2efa702682e26869843af9a87000000006a473044022012b47c12c7f6ad7d8b778fc4b5dcfd56a39325daf302f56e7b84753ba5216cfa022076bf571cf9e20facf70d2f134e8ed2de67aa08581a27ff3128bf93a9b594ac770121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff02fed727150000000017a914d5268b31131a652f9b6ddf57db62f02285cdfad1874e1d7835000000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac37cf345d000000000000000000000000000000"},"type":"MakerPaymentReceived"},"timestamp":1563744071778},{"event":{"type":"MakerPaymentWaitConfirmStarted"},"timestamp":1563744071781},{"event":{"type":"MakerPaymentValidatedAndConfirmed"},"timestamp":1563744118073},{"event":{"data":{"error":"lp_swap:1888] eth:654] RPC error: Error { code: ServerError(-32010), message: \"Transaction with the same hash was already imported.\", data: None }"},"type":"TakerPaymentTransactionFailed"},"timestamp":1563744118577},{"event":{"type":"Finished"},"timestamp":1563744118580}],"success_events":["Started","Negotiated","TakerFeeSent","MakerPaymentReceived","MakerPaymentWaitConfirmStarted","MakerPaymentValidatedAndConfirmed","TakerPaymentSent","TakerPaymentSpent","MakerPaymentSpent","Finished"],"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"}"#;
    const SEED: &str = "spice describe gravity federal blast come thank unfair canal monkey style afraid";

    fn taker_swap_with_saved_htlc_key() -> (TakerSwap, KeyPair, KeyPair) {
        let taker_saved_swap: TakerSavedSwap = json::from_str(SAVED_WITH_TAKER_COIN_HTLC_PUB).unwrap();
        let key_pair = key_pair_from_seed(SEED).unwrap();
        let ctx = test_ctx_with_netid(key_pair);
        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(Some(eth_tx_for_test().into()))))
        });
        TestCoin::search_for_swap_tx_spend_other
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (taker_swap, _) = TakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_taker(taker_saved_swap, &ctx),
        )
        .unwrap();
        // The swap's per-swap key is a key pair: the saved public key is that pair's public key (R39.5.4).
        let per_swap_key_pair = KeyPair::random_compressed();
        taker_swap.w().my_taker_coin_htlc_keypair = per_swap_key_pair;
        taker_swap.w().my_taker_coin_htlc_pub = H264::from(&**per_swap_key_pair.public());
        (taker_swap, key_pair, per_swap_key_pair)
    }

    /// T39.5.4 (CRD ch.39 R39.5.4): recovery of a swap whose taker coin used a per-swap HTLC key hands
    /// that saved key, not the persistent key, to both the already-sent lookup and the spend search, and a
    /// payment found refunded is reported as such, naming the refund transaction and the key that matched.
    #[test]
    fn test_recover_funds_taker_swap_uses_the_saved_taker_coin_htlc_key() {
        let (taker_swap, key_pair, per_swap_key_pair) = taker_swap_with_saved_htlc_key();
        let persistent_pub = key_pair.public().to_vec();

        static SENT_LOOKUP_MY_PUB: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, my_pub, _, _, _, _| {
            *SENT_LOOKUP_MY_PUB.lock().unwrap() = my_pub.to_vec();
            MockResult::Return(Box::new(futures01::future::ok(Some(eth_tx_for_test().into()))))
        });

        static SPEND_SEARCH_MY_PUB: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, my_pub, _, _, _, _, _| {
            *SPEND_SEARCH_MY_PUB.lock().unwrap() = my_pub.to_vec();
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Refunded(
                eth_tx_for_test().into(),
            ))))))
        });

        let err = block_on(taker_swap.recover_funds()).unwrap_err();
        // `ERR!` prefixes the source location.
        assert!(
            err.ends_with(&format!(
                "Taker payment has been refunded already by transaction {:02x} (matched the per-swap key)",
                eth_tx_for_test().tx_hash()
            )),
            "{err}"
        );

        let saved_pub = per_swap_key_pair.public().to_vec();
        assert_ne!(
            saved_pub, persistent_pub,
            "the saved swap key is not the persistent key"
        );
        assert_eq!(*SENT_LOOKUP_MY_PUB.lock().unwrap(), saved_pub);
        assert_eq!(*SPEND_SEARCH_MY_PUB.lock().unwrap(), saved_pub);
    }

    /// R39.5.4, the fallback: the payment was built with the persistent key, so the swap's per-swap key does
    /// not rebuild its script and the persistent key does. The persistent key is then the one the spend search
    /// is given and the one the refund is signed with, and the result says "persistent key".
    #[test]
    fn test_recover_funds_taker_swap_falls_back_to_the_persistent_key() {
        let (taker_swap, key_pair, per_swap_key_pair) = taker_swap_with_saved_htlc_key();
        let persistent_pub = key_pair.public().to_vec();
        static PERSISTENT_PUB: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        *PERSISTENT_PUB.lock().unwrap() = persistent_pub.clone();

        // Only a script rebuilt with the persistent key is the one the payment pays.
        static CANDIDATES_TRIED: std::sync::Mutex<Vec<Vec<u8>>> = std::sync::Mutex::new(Vec::new());
        TestCoin::check_payment_pays_htlc.mock_safe(|_, _, first, _, _, _| {
            CANDIDATES_TRIED.lock().unwrap().push(first.to_vec());
            let check = if first == PERSISTENT_PUB.lock().unwrap().as_slice() {
                HtlcPaymentCheck::Pays
            } else {
                HtlcPaymentCheck::PaysAnotherScript {
                    payment_id: "abcd".to_owned(),
                }
            };
            MockResult::Return(Box::pin(futures::future::ready(Ok(check))))
        });
        static SPEND_SEARCH_MY_PUB: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, my_pub, _, _, _, _, _| {
            *SPEND_SEARCH_MY_PUB.lock().unwrap() = my_pub.to_vec();
            MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
        });
        static REFUND_PRIVKEY: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        TestCoin::send_taker_refunds_payment.mock_safe(|_, _, _, _, _, privkey, _| {
            *REFUND_PRIVKEY.lock().unwrap() = privkey.to_vec();
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let actual = block_on(taker_swap.recover_funds()).unwrap();
        assert_eq!(actual, RecoveredSwap {
            action: RecoveredSwapAction::RefundedMyPayment,
            coin: "ticker".to_string(),
            transaction: eth_tx_for_test().into(),
        });
        assert_eq!(*CANDIDATES_TRIED.lock().unwrap(), vec![
            per_swap_key_pair.public().to_vec(),
            persistent_pub.clone()
        ]);
        assert_eq!(*SPEND_SEARCH_MY_PUB.lock().unwrap(), persistent_pub);
        assert_eq!(*REFUND_PRIVKEY.lock().unwrap(), key_pair.private().secret.to_vec());
        assert_ne!(
            *REFUND_PRIVKEY.lock().unwrap(),
            per_swap_key_pair.private().secret.to_vec(),
            "the refund is not signed with the per-swap key"
        );
    }

    /// R39.5.4: the error of a recovery that stops names the key that matched, here the persistent key.
    #[test]
    fn test_recover_funds_taker_swap_error_names_the_persistent_key_when_it_matched() {
        let (taker_swap, key_pair, _) = taker_swap_with_saved_htlc_key();
        static PERSISTENT_PUB: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        *PERSISTENT_PUB.lock().unwrap() = key_pair.public().to_vec();
        TestCoin::check_payment_pays_htlc.mock_safe(|_, _, first, _, _, _| {
            let check = if first == PERSISTENT_PUB.lock().unwrap().as_slice() {
                HtlcPaymentCheck::Pays
            } else {
                HtlcPaymentCheck::PaysAnotherScript {
                    payment_id: "abcd".to_owned(),
                }
            };
            MockResult::Return(Box::pin(futures::future::ready(Ok(check))))
        });
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Refunded(
                eth_tx_for_test().into(),
            ))))))
        });

        let err = block_on(taker_swap.recover_funds()).unwrap_err();
        assert!(
            err.ends_with(&format!(
                "Taker payment has been refunded already by transaction {:02x} (matched the persistent key)",
                eth_tx_for_test().tx_hash()
            )),
            "{err}"
        );
    }

    /// R39.5.4: with the per-swap key matching, the refund is signed with the per-swap key.
    #[test]
    fn test_recover_funds_taker_swap_refunds_with_the_per_swap_key_when_it_matches() {
        let (taker_swap, _, per_swap_key_pair) = taker_swap_with_saved_htlc_key();
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        static REFUND_PRIVKEY: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        TestCoin::send_taker_refunds_payment.mock_safe(|_, _, _, _, _, privkey, _| {
            *REFUND_PRIVKEY.lock().unwrap() = privkey.to_vec();
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let actual = block_on(taker_swap.recover_funds()).unwrap();
        assert_eq!(actual.action, RecoveredSwapAction::RefundedMyPayment);
        assert_eq!(
            *REFUND_PRIVKEY.lock().unwrap(),
            per_swap_key_pair.private().secret.to_vec()
        );
    }

    /// R39.5.4 (amendment 2026-10-28), taker side: a saved private key that does not belong to the saved public key,
    /// where the saved public key is the persistent one, is replaced by the persistent key pair: the refund is
    /// signed with the persistent private key.
    #[test]
    fn test_recover_funds_taker_swap_saved_private_key_of_the_persistent_pubkey_falls_back_to_the_persistent_pair() {
        let (taker_swap, key_pair, saved_private_key_pair) = taker_swap_with_saved_htlc_key();
        taker_swap.w().my_taker_coin_htlc_pub = H264::from(&**key_pair.public());
        assert_ne!(key_pair.public(), saved_private_key_pair.public());
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        static REFUND_PRIVKEY: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        TestCoin::send_taker_refunds_payment.mock_safe(|_, _, _, _, _, privkey, _| {
            *REFUND_PRIVKEY.lock().unwrap() = privkey.to_vec();
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let actual = block_on(taker_swap.recover_funds()).unwrap();
        assert_eq!(actual.action, RecoveredSwapAction::RefundedMyPayment);
        assert_eq!(*REFUND_PRIVKEY.lock().unwrap(), key_pair.private().secret.to_vec());
        assert_ne!(
            *REFUND_PRIVKEY.lock().unwrap(),
            saved_private_key_pair.private().secret.to_vec(),
            "the refund is not signed with the saved private key"
        );
    }

    /// R39.5.4 (amendment 2026-10-28), taker side: the payment pays the saved public key, whose private key is
    /// held neither in the swap record nor as the persistent key. Recovery stops before the spend search and the
    /// refund, with the error naming the public key.
    #[test]
    fn test_recover_funds_taker_swap_without_the_private_key_of_the_paid_public_key_stops_naming_it() {
        let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
        let unheld = KeyPair::random_compressed();
        taker_swap.w().my_taker_coin_htlc_pub = H264::from(&**unheld.public());
        static UNHELD_PUB: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        *UNHELD_PUB.lock().unwrap() = unheld.public().to_vec();
        TestCoin::check_payment_pays_htlc.mock_safe(|_, _, first, _, _, _| {
            let check = if first == UNHELD_PUB.lock().unwrap().as_slice() {
                HtlcPaymentCheck::Pays
            } else {
                HtlcPaymentCheck::PaysAnotherScript {
                    payment_id: "abcd".to_owned(),
                }
            };
            MockResult::Return(Box::pin(futures::future::ready(Ok(check))))
        });
        static SEARCHED: AtomicBool = AtomicBool::new(false);
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            SEARCHED.store(true, Ordering::Relaxed);
            MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
        });
        static REFUND_CALLED: AtomicBool = AtomicBool::new(false);
        TestCoin::send_taker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            REFUND_CALLED.store(true, Ordering::Relaxed);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let err = block_on(taker_swap.recover_funds()).unwrap_err();
        assert!(
            err.contains(&format!(
                "No private key is held for the HTLC public key {}",
                hex::encode(unheld.public().to_vec())
            )),
            "{err}"
        );
        assert!(!SEARCHED.load(Ordering::Relaxed));
        assert!(!REFUND_CALLED.load(Ordering::Relaxed));
    }

    /// CRD ch.39 R39.5.5 (T39.5.5 bullet 1), taker side: a spend search that never completes ends the
    /// recovery with the error naming the stage and the coin, and what a shielded coin's HTLC detection
    /// read last. A search is not a spend, so the error does not claim a transaction may have been sent.
    #[test]
    fn test_recover_funds_taker_swap_names_the_search_stage_when_the_search_never_completes() {
        let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
        TestCoin::tx_enum_from_bytes.mock_safe(|_, _| MockResult::Return(Ok(eth_tx_for_test().into())));
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::pending())));
        TestCoin::htlc_detection_progress.mock_safe(|_, _, _, _, _| {
            MockResult::Return(Some("a, PubkeyHash form, history of RPexample blocks 5..=9".to_owned()))
        });

        let err = block_on(taker_swap.recover_funds_within(std::time::Duration::from_millis(300))).unwrap_err();
        assert!(err.contains("searching for a spend of the payment"), "{err}");
        assert!(err.contains("coin ticker"), "{err}");
        assert!(err.contains(&format!("{:02x}", eth_tx_for_test().tx_hash())), "{err}");
        assert!(
            err.contains("the HTLC detection was reading last: a, PubkeyHash form, history of RPexample blocks 5..=9"),
            "{err}"
        );
        assert!(!err.contains("may already have been broadcast"), "{err}");
    }

    /// CRD ch.51 R100 item 9, taker side: a recovery that ends on an undetermined spend read says how to fix it
    /// once. The text of an EVM coin names the fix itself and is answered as the coin wrote it; a text without a
    /// fix of the coin gets the fix of the swap layer.
    #[test]
    fn test_recover_funds_taker_swap_undetermined_spend_read_names_the_fix_once() {
        fn recovery_error(search_error: String) -> String {
            let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
            TestCoin::tx_enum_from_bytes.mock_safe(|_, _| MockResult::Return(Ok(eth_tx_for_test().into())));
            TestCoin::search_for_swap_tx_spend_my.mock_safe(move |_, _, _, _, _, _, _, _| {
                MockResult::Return(Box::pin(futures::future::ready(Err(search_error.clone()))))
            });
            block_on(taker_swap.recover_funds_within(std::time::Duration::from_secs(600))).unwrap_err()
        }

        let undetermined = coins::swap_evidence::undetermined("fewer than two nodes answered", &["a.example:8545"]);
        let of_an_evm_coin = format!(
            "[ETH] the spend state of payment 0a0b is undetermined and the step waits: {undetermined}. To fix it, \
             add a node on another host to the coin's node list or set swap_evidence_node"
        );
        let err = recovery_error(of_an_evm_coin.clone());
        let from_the_coin = err.find("[ETH]").expect("the error carries the text of the coin");
        assert_eq!(err[from_the_coin..], of_an_evm_coin);
        assert_eq!(err.matches("swap_evidence_node").count(), 1);

        let err = recovery_error(undetermined.clone());
        let from_the_coin = err.find(&undetermined).expect("the error carries the text of the coin");
        assert_eq!(
            err[from_the_coin..],
            format!(
                "{undetermined}; to fix it, add a server on a second host to the coin's node list or set \
                 `swap_evidence_node`"
            )
        );
    }

    /// CRD ch.51 §51.6G R100 items 3 and 9, taker side: a recovery that finds the taker payment spent and whose
    /// read of the secret from that spend is undetermined answers an error that keeps the core's marker and
    /// the fix, and builds, signs and sends nothing.
    #[test]
    fn r100_recovery_on_an_undetermined_secret_read_answers_the_marker_and_builds_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
        TestCoin::tx_enum_from_bytes.mock_safe(|_, _| MockResult::Return(Ok(eth_tx_for_test().into())));
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(spent_by_the_maker())))))
        });
        TestCoin::extract_secret.mock_safe(|_, _, _| {
            MockResult::Return(Err(coins::swap_evidence::undetermined("the nodes differ", &[
                "node-a.test",
                "node-b.test",
            ])))
        });
        TestCoin::send_taker_spends_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        TestCoin::send_taker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let err = block_on(taker_swap.recover_funds_within(std::time::Duration::from_secs(600))).unwrap_err();

        assert!(coins::swap_evidence::is_undetermined(&err), "{err}");
        assert!(err.contains("`swap_evidence_node`"), "{err}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "nothing is built or sent");
    }

    /// R39.5.5 (T39.5.5 bullet 2), taker side: a refund that stalls names the refund stage and says the
    /// transaction may already have been broadcast.
    #[test]
    fn test_recover_funds_taker_swap_names_the_refund_stage_when_the_refund_stalls() {
        let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        TestCoin::send_taker_refunds_payment
            .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::empty())));

        let err = block_on(taker_swap.recover_funds_within(std::time::Duration::from_millis(300))).unwrap_err();
        assert!(err.contains("refunding this node's payment"), "{err}");
        assert!(err.contains("coin ticker"), "{err}");
        assert!(err.contains("may already have been broadcast"), "{err}");
    }

    /// R39.5.5 (T39.5.5 bullet 3), taker side: a recovery that completes within the bound returns what it
    /// returned before the bound existed.
    #[test]
    fn test_recover_funds_taker_swap_within_the_bound_returns_the_same_response() {
        let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        TestCoin::send_taker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let actual = block_on(taker_swap.recover_funds_within(std::time::Duration::from_secs(600))).unwrap();
        assert_eq!(actual, RecoveredSwap {
            action: RecoveredSwapAction::RefundedMyPayment,
            coin: "ticker".to_string(),
            transaction: eth_tx_for_test().into(),
        });
    }

    /// One recorded attempt of `taker_swap`'s recovery (CRD ch.51 R101) into a record in a new temporary directory:
    /// the answer, the entries of the record afterwards, and the uuid the record and its log lines are kept under.
    fn recorded_taker_attempt(taker_swap: &TakerSwap) -> (Result<RecoveredSwap, String>, Vec<RecoveryEntry>, Uuid) {
        let dbdir = std::env::temp_dir().join(format!("kdf-recovery-record-{}", Uuid::new_v4()));
        let record_ctx = MmCtxBuilder::default()
            .with_conf(json!({ "dbdir": dbdir.to_string_lossy() }))
            .into_mm_arc();
        let uuid = Uuid::new_v4();
        let answer = block_on(recorded_attempt(
            &record_ctx,
            uuid,
            RecoveryStages::for_legacy(Vec::new()),
            |stages| taker_swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages),
        ));
        let entries = block_on(load_attempts(&record_ctx, &uuid)).unwrap();
        std::fs::remove_dir_all(dbdir).ok();
        (answer, entries, uuid)
    }

    /// The taker's record holds the maker's spend of the taker payment: the claim of the maker payment is next.
    fn taker_swap_before_its_claim() -> TakerSwap {
        let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
        let (tx_sender, _) = futures::channel::mpsc::channel(8);
        crate::mm2::lp_network::P2PContext::new(tx_sender).store_to_mm_arc(&taker_swap.ctx);
        taker_swap.w().taker_payment_spend = Some(TransactionIdentifier {
            tx_hex: BytesJson::from(vec![0x0a, 0x0b]),
            tx_hash: BytesJson::from(vec![0x0c, 0x0d]),
            chain_refund: None,
        });
        taker_swap
    }

    /// CRD ch.51 T44 items 1 and 11, taker: a refusal by the clock is `none`, with the stage and the answered text.
    #[test]
    fn test_recovery_record_taker_refusal_by_the_clock_is_none_with_its_stage() {
        let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        taker_swap.w().data.taker_payment_lock = now_ms() / 1000;
        let (answer, entries, uuid) = recorded_taker_attempt(&taker_swap);
        let text = answer.unwrap_err();
        assert!(text.contains("Too early to refund"), "{text}");
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.stage, Some(RecoveryStage::SearchSpend));
        assert_eq!(entry.broadcast, RecoveryBroadcast::None);
        assert_eq!(entry.error.as_deref(), Some(text.as_str()));
        assert!(entry.action.is_none() && entry.coin.is_none() && entry.tx_hash.is_none() && entry.tx_hex.is_none());
        assert_eq!(logged_lines_naming(&uuid), vec![entry.recorded_line(&uuid)]);
    }

    /// CRD ch.51 T44 item 3, taker: a refund whose send returns the transaction is `accepted`.
    #[test]
    fn test_recovery_record_taker_refund_returned_is_accepted() {
        let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        TestCoin::send_taker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let (answer, entries, uuid) = recorded_taker_attempt(&taker_swap);
        assert!(answer.is_ok());
        let tx: coins::TransactionEnum = eth_tx_for_test().into();
        let entry = &entries[0];
        assert_eq!(entry.stage, Some(RecoveryStage::RefundMyPayment));
        assert_eq!(entry.broadcast, RecoveryBroadcast::Accepted);
        assert_eq!(entry.action, Some(RecoveredSwapAction::RefundedMyPayment));
        assert_eq!(entry.coin.as_deref(), Some("ticker"));
        assert_eq!(entry.tx_hash, Some(tx.tx_hash()));
        assert_eq!(entry.tx_hex, Some(BytesJson::from(tx.tx_hex())));
        assert!(entry.error.is_none());
        assert_eq!(logged_lines_naming(&uuid), vec![entry.recorded_line(&uuid)]);
    }

    /// CRD ch.51 T44 items 3 and 4, taker: a claim whose send returns the transaction is `accepted` with
    /// `SpentOtherPayment`; a claim send whose error keeps the transaction is `unknown` with it, one without it is
    /// `unknown` without a hash or hex.
    #[test]
    fn test_recovery_record_taker_claim_is_accepted_or_unknown() {
        let taker_swap = taker_swap_before_its_claim();
        TestCoin::send_taker_spends_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let tx: coins::TransactionEnum = eth_tx_for_test().into();
        let (answer, entries, _) = recorded_taker_attempt(&taker_swap);
        assert!(answer.is_ok());
        let entry = &entries[0];
        assert_eq!(entry.stage, Some(RecoveryStage::SpendOtherPayment));
        assert_eq!(entry.broadcast, RecoveryBroadcast::Accepted);
        assert_eq!(entry.action, Some(RecoveredSwapAction::SpentOtherPayment));
        assert_eq!(entry.coin.as_deref(), Some("ticker"));
        assert_eq!(entry.tx_hash, Some(tx.tx_hash()));

        TestCoin::send_taker_spends_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::err(coins::TransactionErr::TxRecoverable(
                eth_tx_for_test().into(),
                "the node did not answer".to_string(),
            ))))
        });
        let (answer, entries, uuid) = recorded_taker_attempt(&taker_swap);
        let text = answer.unwrap_err();
        let entry = &entries[0];
        assert_eq!(entry.broadcast, RecoveryBroadcast::Unknown);
        assert_eq!(entry.action, Some(RecoveredSwapAction::SpentOtherPayment));
        assert_eq!(entry.coin.as_deref(), Some("ticker"));
        assert_eq!(entry.tx_hash, Some(tx.tx_hash()));
        assert_eq!(entry.tx_hex, Some(BytesJson::from(tx.tx_hex())));
        assert_eq!(entry.error.as_deref(), Some(text.as_str()));
        assert_eq!(logged_lines_naming(&uuid), vec![entry.recorded_line(&uuid)]);

        TestCoin::send_taker_spends_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::err(coins::TransactionErr::Plain(
                "the node refused".to_string(),
            ))))
        });
        let (answer, entries, _) = recorded_taker_attempt(&taker_swap);
        let entry = &entries[0];
        assert_eq!(entry.broadcast, RecoveryBroadcast::Unknown);
        assert_eq!(entry.action, Some(RecoveredSwapAction::SpentOtherPayment));
        assert!(entry.tx_hash.is_none() && entry.tx_hex.is_none());
        assert_eq!(entry.error, answer.err());
    }

    /// R39.5.4: a payment that pays neither rebuilt script is the hard stop; it names the payment by its
    /// display-order transaction id and says that both keys were tried. Nothing is searched or refunded.
    #[test]
    fn test_recover_funds_taker_swap_foreign_payment_is_a_hard_stop_naming_both_keys() {
        let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
        TestCoin::check_payment_pays_htlc.mock_safe(|_, _, _, _, _, _| {
            MockResult::Return(Box::pin(futures::future::ready(Ok(
                HtlcPaymentCheck::PaysAnotherScript {
                    payment_id: "75566e4d322874d79db2661d334fa404e449df15723b482957815fef203cf1e2".to_owned(),
                },
            ))))
        });
        static SEARCHED: AtomicBool = AtomicBool::new(false);
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            SEARCHED.store(true, Ordering::Relaxed);
            MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
        });

        let err = block_on(taker_swap.recover_funds()).unwrap_err();
        assert!(
            err.contains("75566e4d322874d79db2661d334fa404e449df15723b482957815fef203cf1e2"),
            "{err}"
        );
        assert!(
            err.contains("does not pay the HTLC script this swap negotiated"),
            "{err}"
        );
        assert!(
            err.contains("both the swap's per-swap key and the persistent key were tried"),
            "{err}"
        );
        assert!(!SEARCHED.load(Ordering::Relaxed));
    }

    #[test]
    fn test_recover_funds_taker_swap_taker_payment_errored_but_sent_and_spent_by_maker() {
        let taker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeSendFailed","MakerPaymentValidateFailed","TakerPaymentTransactionFailed","TakerPaymentDataSendFailed","TakerPaymentWaitForSpendFailed","MakerPaymentSpendFailed","TakerPaymentRefunded","TakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker":"1bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","maker_amount":"3.54932734","maker_coin":"KMD","maker_coin_start_block":1452970,"maker_payment_confirmations":1,"maker_payment_wait":1563746537,"my_persistent_pub":"03101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9","started_at":1563743937,"taker_amount":"0.02004833998671660000000000","taker_coin":"ETH","taker_coin_start_block":8196380,"taker_payment_confirmations":1,"taker_payment_lock":1563751737,"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"},"type":"Started"},"timestamp":1563743937741},{"event":{"data":{"maker_payment_locktime":1563759539,"maker_pubkey":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret_hash":"444aad09fee6d7b23bf6b2bf583674b5c0b8037d"},"type":"Negotiated"},"timestamp":1563744003530},{"event":{"data":{"tx_hash":"a59203eb2328827de00bed699a29389792906e4f39fdea145eb40dc6b3821bd6","tx_hex":"f8690284ee6b280082520894d8997941dd1346e9231118d5685d866294f59e5b865af3107a4000801ca0743d2b7c9fad65805d882179062012261be328d7628ae12ee08eff8d7657d993a07eecbd051f49d35279416778faa4664962726d516ce65e18755c9b9406a9c2fd"},"type":"TakerFeeSent"},"timestamp":1563744020598},{"event":{"data":{"tx_hash":"0cf4acbcefde53645851c5c6053ea61fe0cbb5f828a906d69eb809e0b071a03b","tx_hex":"0400008085202f89025d5ae3e8c87418c9b735f8f2f7d29e26820c33c9f30d53f2d31f8b99ea9b1490010000006a47304402201185c06ca575261c539b287175751b7de642eb7466c59128639a19b4c2dd2f9b02201c8c4167d581864bedd4d1deb5596472e6e3ce29fe9e7996907a7b59c905d5490121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff06dbf9971c8dfd4a0c8c49f4f15c51de59ba13b2efa702682e26869843af9a87000000006a473044022012b47c12c7f6ad7d8b778fc4b5dcfd56a39325daf302f56e7b84753ba5216cfa022076bf571cf9e20facf70d2f134e8ed2de67aa08581a27ff3128bf93a9b594ac770121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff02fed727150000000017a914d5268b31131a652f9b6ddf57db62f02285cdfad1874e1d7835000000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac37cf345d000000000000000000000000000000"},"type":"MakerPaymentReceived"},"timestamp":1563744071778},{"event":{"type":"MakerPaymentWaitConfirmStarted"},"timestamp":1563744071781},{"event":{"type":"MakerPaymentValidatedAndConfirmed"},"timestamp":1563744118073},{"event":{"data":{"error":"lp_swap:1888] eth:654] RPC error: Error { code: ServerError(-32010), message: \"Transaction with the same hash was already imported.\", data: None }"},"type":"TakerPaymentTransactionFailed"},"timestamp":1563744118577},{"event":{"type":"Finished"},"timestamp":1563744118580}],"success_events":["Started","Negotiated","TakerFeeSent","MakerPaymentReceived","MakerPaymentWaitConfirmStarted","MakerPaymentValidatedAndConfirmed","TakerPaymentSent","TakerPaymentSpent","MakerPaymentSpent","Finished"],"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"}"#;
        let taker_saved_swap: TakerSavedSwap = json::from_str(taker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        // The secret of the saved swap's secret hash: the extraction is accepted by the secret-hash rule.
        TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Ok(vec![0x44; 32])));

        static mut MY_PAYMENT_SENT_CALLED: bool = false;
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            unsafe { MY_PAYMENT_SENT_CALLED = true };
            MockResult::Return(Box::new(futures01::future::ok(Some(eth_tx_for_test().into()))))
        });

        static mut SEARCH_TX_SPEND_CALLED: bool = false;
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            unsafe { SEARCH_TX_SPEND_CALLED = true };
            let tx: UtxoTx = "0100000001de7aa8d29524906b2b54ee2e0281f3607f75662cbc9080df81d1047b78e21dbc00000000d7473044022079b6c50820040b1fbbe9251ced32ab334d33830f6f8d0bf0a40c7f1336b67d5b0220142ccf723ddabb34e542ed65c395abc1fbf5b6c3e730396f15d25c49b668a1a401209da937e5609680cb30bff4a7661364ca1d1851c2506fa80c443f00a3d3bf7365004c6b6304f62b0e5cb175210270e75970bb20029b3879ec76c4acd320a8d0589e003636264d01a7d566504bfbac6782012088a9142fb610d856c19fd57f2d0cffe8dff689074b3d8a882103f368228456c940ac113e53dad5c104cf209f2f102a409207269383b6ab9b03deac68ffffffff01d0dc9800000000001976a9146d9d2b554d768232320587df75c4338ecc8bf37d88ac40280e5c".into();
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(tx.into()))))))
        });

        TestCoin::search_for_swap_tx_spend_other
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));

        static mut MAKER_PAYMENT_SPEND_CALLED: bool = false;
        TestCoin::send_taker_spends_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            unsafe { MAKER_PAYMENT_SPEND_CALLED = true };
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (taker_swap, _) = TakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_taker(taker_saved_swap, &ctx),
        )
        .unwrap();
        let actual = block_on(taker_swap.recover_funds()).unwrap();
        let expected = RecoveredSwap {
            action: RecoveredSwapAction::SpentOtherPayment,
            coin: "ticker".to_string(),
            transaction: eth_tx_for_test().into(),
        };
        assert_eq!(expected, actual);
        assert!(unsafe { MY_PAYMENT_SENT_CALLED });
        assert!(unsafe { SEARCH_TX_SPEND_CALLED });
        assert!(unsafe { MAKER_PAYMENT_SPEND_CALLED });
    }

    #[test]
    fn test_recover_funds_taker_swap_taker_payment_refund_failed_not_spent() {
        let taker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeSendFailed","MakerPaymentValidateFailed","TakerPaymentTransactionFailed","TakerPaymentDataSendFailed","TakerPaymentWaitForSpendFailed","MakerPaymentSpendFailed","TakerPaymentRefunded","TakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker":"1bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","maker_amount":"0.58610590","maker_coin":"KMD","maker_coin_start_block":1450923,"maker_payment_confirmations":1,"maker_payment_wait":1563623475,"my_persistent_pub":"02713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91","started_at":1563620875,"taker_amount":"0.0077700000552410000000000","taker_coin":"LTC","taker_coin_start_block":1670837,"taker_payment_confirmations":1,"taker_payment_lock":1563628675,"uuid":"9db641f5-4300-4527-9fa6-f1c391d42c35"},"type":"Started"},"timestamp":1563620875766},{"event":{"data":{"maker_payment_locktime":1563636475,"maker_pubkey":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret_hash":"7ed38daab6085c1a1e4426e61dc87a3c2c081a95"},"type":"Negotiated"},"timestamp":1563620955014},{"event":{"data":{"tx_hash":"6740136eaaa615d9d231969e3a9599d0fc59e53989237a8d31cd6fc86c160013","tx_hex":"0100000001a2586ea8294cedc55741bef625ba72c646399903391a7f6c604a58c6263135f2000000006b4830450221009c78c8ba4a7accab6b09f9a95da5bc59c81f4fc1e60b288ec3c5462b4d02ef01022056b63be1629cf17751d3cc5ffec51bcb1d7f9396e9ce9ca254d0f34104f7263a012102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ffffffff0210270000000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac78aa1900000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac5bf6325d"},"type":"TakerFeeSent"},"timestamp":1563620958220},{"event":{"data":{"tx_hash":"d0f6e664cea9d89fe7b5cf8005fdca070d1ab1d05a482aaef95c08cdaecddf0a","tx_hex":"0400008085202f89019f1cbda354342cdf982046b331bbd3791f53b692efc6e4becc36be495b2977d9000000006b483045022100fa9d4557394141f6a8b9bfb8cd594a521fd8bcd1965dbf8bc4e04abc849ac66e0220589f521814c10a7561abfd5e432f7a2ee60d4875fe4604618af3207dae531ac00121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff029e537e030000000017a9145534898009f1467191065f6890b96914b39a1c018791857702000000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac72ee325d000000000000000000000000000000"},"type":"MakerPaymentReceived"},"timestamp":1563620999307},{"event":{"type":"MakerPaymentWaitConfirmStarted"},"timestamp":1563620999310},{"event":{"type":"MakerPaymentValidatedAndConfirmed"},"timestamp":1563621244153},{"event":{"data":{"tx_hash":"1e883eb2f3991e84ba27f53651f89b7dda708678a5b9813d043577f222b9ca30","tx_hex":"01000000011300166cc86fcd318d7a238939e559fcd099953a9e9631d2d915a6aa6e134067010000006a47304402206781d5f2db2ff13d2ec7e266f774ea5630cc2dba4019e18e9716131b8b026051022006ebb33857b6d180f13aa6be2fc532f9734abde9d00ae14757e7d7ba3741c08c012102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ffffffff0228db0b000000000017a91483818667161bf94adda3964a81a231cbf6f5338187b0480c00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac7cf7325d"},"type":"TakerPaymentSent"},"timestamp":1563621246370},{"event":{"data":{"error":"utxo:1145] rpc_clients:782] Waited too long until 1563628675 for output TransactionOutput { value: 777000, script_pubkey: a91483818667161bf94adda3964a81a231cbf6f5338187 } to be spent "},"type":"TakerPaymentWaitForSpendFailed"},"timestamp":1563638060370},{"event":{"data":{"error":"lp_swap:2025] utxo:938] rpc_clients:719] JsonRpcError { request: JsonRpcRequest { jsonrpc: \"2.0\", id: \"9\", method: \"blockchain.transaction.broadcast\", params: [String(\"010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d\")] }, error: Response(Object({\"code\": Number(1), \"message\": String(\"the transaction was rejected by network rules.\\n\\nMissing inputs\\n[010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d]\")})) }"},"type":"TakerPaymentRefundFailed"},"timestamp":1563638060583},{"event":{"type":"Finished"},"timestamp":1563638060585}],"success_events":["Started","Negotiated","TakerFeeSent","MakerPaymentReceived","MakerPaymentWaitConfirmStarted","MakerPaymentValidatedAndConfirmed","TakerPaymentSent","TakerPaymentSpent","MakerPaymentSpent","Finished"],"uuid":"9db641f5-4300-4527-9fa6-f1c391d42c35"}"#;
        let taker_saved_swap: TakerSavedSwap = json::from_str(taker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));

        static mut SEARCH_TX_SPEND_CALLED: bool = false;
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            unsafe { SEARCH_TX_SPEND_CALLED = true };
            MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
        });

        static mut REFUND_CALLED: bool = false;
        TestCoin::send_taker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            unsafe { REFUND_CALLED = true };
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (taker_swap, _) = TakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_taker(taker_saved_swap, &ctx),
        )
        .unwrap();
        let actual = block_on(taker_swap.recover_funds()).unwrap();
        let expected = RecoveredSwap {
            action: RecoveredSwapAction::RefundedMyPayment,
            coin: "ticker".to_string(),
            transaction: eth_tx_for_test().into(),
        };
        assert_eq!(expected, actual);
        assert!(unsafe { SEARCH_TX_SPEND_CALLED });
        assert!(unsafe { REFUND_CALLED });
    }

    #[test]
    fn test_recover_funds_taker_swap_taker_payment_refund_failed_not_spent_too_early_to_refund() {
        let taker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeSendFailed","MakerPaymentValidateFailed","TakerPaymentTransactionFailed","TakerPaymentDataSendFailed","TakerPaymentWaitForSpendFailed","MakerPaymentSpendFailed","TakerPaymentRefunded","TakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker":"1bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","maker_amount":"0.58610590","maker_coin":"KMD","maker_coin_start_block":1450923,"maker_payment_confirmations":1,"maker_payment_wait":1563623475,"my_persistent_pub":"02713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91","started_at":1563620875,"taker_amount":"0.0077700000552410000000000","taker_coin":"LTC","taker_coin_start_block":1670837,"taker_payment_confirmations":1,"taker_payment_lock":1563628675,"uuid":"9db641f5-4300-4527-9fa6-f1c391d42c35"},"type":"Started"},"timestamp":1563620875766},{"event":{"data":{"maker_payment_locktime":1563636475,"maker_pubkey":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret_hash":"7ed38daab6085c1a1e4426e61dc87a3c2c081a95"},"type":"Negotiated"},"timestamp":1563620955014},{"event":{"data":{"tx_hash":"6740136eaaa615d9d231969e3a9599d0fc59e53989237a8d31cd6fc86c160013","tx_hex":"0100000001a2586ea8294cedc55741bef625ba72c646399903391a7f6c604a58c6263135f2000000006b4830450221009c78c8ba4a7accab6b09f9a95da5bc59c81f4fc1e60b288ec3c5462b4d02ef01022056b63be1629cf17751d3cc5ffec51bcb1d7f9396e9ce9ca254d0f34104f7263a012102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ffffffff0210270000000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac78aa1900000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac5bf6325d"},"type":"TakerFeeSent"},"timestamp":1563620958220},{"event":{"data":{"tx_hash":"d0f6e664cea9d89fe7b5cf8005fdca070d1ab1d05a482aaef95c08cdaecddf0a","tx_hex":"0400008085202f89019f1cbda354342cdf982046b331bbd3791f53b692efc6e4becc36be495b2977d9000000006b483045022100fa9d4557394141f6a8b9bfb8cd594a521fd8bcd1965dbf8bc4e04abc849ac66e0220589f521814c10a7561abfd5e432f7a2ee60d4875fe4604618af3207dae531ac00121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff029e537e030000000017a9145534898009f1467191065f6890b96914b39a1c018791857702000000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac72ee325d000000000000000000000000000000"},"type":"MakerPaymentReceived"},"timestamp":1563620999307},{"event":{"type":"MakerPaymentWaitConfirmStarted"},"timestamp":1563620999310},{"event":{"type":"MakerPaymentValidatedAndConfirmed"},"timestamp":1563621244153},{"event":{"data":{"tx_hash":"1e883eb2f3991e84ba27f53651f89b7dda708678a5b9813d043577f222b9ca30","tx_hex":"01000000011300166cc86fcd318d7a238939e559fcd099953a9e9631d2d915a6aa6e134067010000006a47304402206781d5f2db2ff13d2ec7e266f774ea5630cc2dba4019e18e9716131b8b026051022006ebb33857b6d180f13aa6be2fc532f9734abde9d00ae14757e7d7ba3741c08c012102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ffffffff0228db0b000000000017a91483818667161bf94adda3964a81a231cbf6f5338187b0480c00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac7cf7325d"},"type":"TakerPaymentSent"},"timestamp":1563621246370},{"event":{"data":{"error":"utxo:1145] rpc_clients:782] Waited too long until 1563628675 for output TransactionOutput { value: 777000, script_pubkey: a91483818667161bf94adda3964a81a231cbf6f5338187 } to be spent "},"type":"TakerPaymentWaitForSpendFailed"},"timestamp":1563638060370},{"event":{"data":{"error":"lp_swap:2025] utxo:938] rpc_clients:719] JsonRpcError { request: JsonRpcRequest { jsonrpc: \"2.0\", id: \"9\", method: \"blockchain.transaction.broadcast\", params: [String(\"010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d\")] }, error: Response(Object({\"code\": Number(1), \"message\": String(\"the transaction was rejected by network rules.\\n\\nMissing inputs\\n[010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d]\")})) }"},"type":"TakerPaymentRefundFailed"},"timestamp":1563638060583},{"event":{"type":"Finished"},"timestamp":1563638060585}],"success_events":["Started","Negotiated","TakerFeeSent","MakerPaymentReceived","MakerPaymentWaitConfirmStarted","MakerPaymentValidatedAndConfirmed","TakerPaymentSent","TakerPaymentSpent","MakerPaymentSpent","Finished"],"uuid":"9db641f5-4300-4527-9fa6-f1c391d42c35"}"#;
        let taker_saved_swap: TakerSavedSwap = json::from_str(taker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));

        static mut SEARCH_TX_SPEND_CALLED: bool = false;
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            unsafe { SEARCH_TX_SPEND_CALLED = true };
            MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
        });
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (taker_swap, _) = TakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_taker(taker_saved_swap, &ctx),
        )
        .unwrap();
        taker_swap.w().data.taker_payment_lock = (now_ms() / 1000) - 3690;
        assert!(block_on(taker_swap.recover_funds()).is_err());
        assert!(unsafe { SEARCH_TX_SPEND_CALLED });
    }

    #[test]
    fn test_recover_funds_taker_swap_taker_payment_refund_failed_spent_by_maker() {
        let taker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeSendFailed","MakerPaymentValidateFailed","TakerPaymentTransactionFailed","TakerPaymentDataSendFailed","TakerPaymentWaitForSpendFailed","MakerPaymentSpendFailed","TakerPaymentRefunded","TakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker":"1bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","maker_amount":"0.58610590","maker_coin":"KMD","maker_coin_start_block":1450923,"maker_payment_confirmations":1,"maker_payment_wait":1563623475,"my_persistent_pub":"02713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91","started_at":1563620875,"taker_amount":"0.0077700000552410000000000","taker_coin":"LTC","taker_coin_start_block":1670837,"taker_payment_confirmations":1,"taker_payment_lock":1563628675,"uuid":"9db641f5-4300-4527-9fa6-f1c391d42c35"},"type":"Started"},"timestamp":1563620875766},{"event":{"data":{"maker_payment_locktime":1563636475,"maker_pubkey":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret_hash":"444aad09fee6d7b23bf6b2bf583674b5c0b8037d"},"type":"Negotiated"},"timestamp":1563620955014},{"event":{"data":{"tx_hash":"6740136eaaa615d9d231969e3a9599d0fc59e53989237a8d31cd6fc86c160013","tx_hex":"0100000001a2586ea8294cedc55741bef625ba72c646399903391a7f6c604a58c6263135f2000000006b4830450221009c78c8ba4a7accab6b09f9a95da5bc59c81f4fc1e60b288ec3c5462b4d02ef01022056b63be1629cf17751d3cc5ffec51bcb1d7f9396e9ce9ca254d0f34104f7263a012102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ffffffff0210270000000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac78aa1900000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac5bf6325d"},"type":"TakerFeeSent"},"timestamp":1563620958220},{"event":{"data":{"tx_hash":"d0f6e664cea9d89fe7b5cf8005fdca070d1ab1d05a482aaef95c08cdaecddf0a","tx_hex":"0400008085202f89019f1cbda354342cdf982046b331bbd3791f53b692efc6e4becc36be495b2977d9000000006b483045022100fa9d4557394141f6a8b9bfb8cd594a521fd8bcd1965dbf8bc4e04abc849ac66e0220589f521814c10a7561abfd5e432f7a2ee60d4875fe4604618af3207dae531ac00121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff029e537e030000000017a9145534898009f1467191065f6890b96914b39a1c018791857702000000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac72ee325d000000000000000000000000000000"},"type":"MakerPaymentReceived"},"timestamp":1563620999307},{"event":{"type":"MakerPaymentWaitConfirmStarted"},"timestamp":1563620999310},{"event":{"type":"MakerPaymentValidatedAndConfirmed"},"timestamp":1563621244153},{"event":{"data":{"tx_hash":"1e883eb2f3991e84ba27f53651f89b7dda708678a5b9813d043577f222b9ca30","tx_hex":"01000000011300166cc86fcd318d7a238939e559fcd099953a9e9631d2d915a6aa6e134067010000006a47304402206781d5f2db2ff13d2ec7e266f774ea5630cc2dba4019e18e9716131b8b026051022006ebb33857b6d180f13aa6be2fc532f9734abde9d00ae14757e7d7ba3741c08c012102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ffffffff0228db0b000000000017a91483818667161bf94adda3964a81a231cbf6f5338187b0480c00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac7cf7325d"},"type":"TakerPaymentSent"},"timestamp":1563621246370},{"event":{"data":{"error":"utxo:1145] rpc_clients:782] Waited too long until 1563628675 for output TransactionOutput { value: 777000, script_pubkey: a91483818667161bf94adda3964a81a231cbf6f5338187 } to be spent "},"type":"TakerPaymentWaitForSpendFailed"},"timestamp":1563638060370},{"event":{"data":{"error":"lp_swap:2025] utxo:938] rpc_clients:719] JsonRpcError { request: JsonRpcRequest { jsonrpc: \"2.0\", id: \"9\", method: \"blockchain.transaction.broadcast\", params: [String(\"010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a914444aad09fee6d7b23bf6b2bf583674b5c0b8037d8821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d\")] }, error: Response(Object({\"code\": Number(1), \"message\": String(\"the transaction was rejected by network rules.\\n\\nMissing inputs\\n[010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a914444aad09fee6d7b23bf6b2bf583674b5c0b8037d8821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d]\")})) }"},"type":"TakerPaymentRefundFailed"},"timestamp":1563638060583},{"event":{"type":"Finished"},"timestamp":1563638060585}],"success_events":["Started","Negotiated","TakerFeeSent","MakerPaymentReceived","MakerPaymentWaitConfirmStarted","MakerPaymentValidatedAndConfirmed","TakerPaymentSent","TakerPaymentSpent","MakerPaymentSpent","Finished"],"uuid":"9db641f5-4300-4527-9fa6-f1c391d42c35"}"#;
        let taker_saved_swap: TakerSavedSwap = json::from_str(taker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        // The secret of the saved swap's secret hash: the extraction is accepted by the secret-hash rule.
        TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Ok(vec![0x44; 32])));

        static mut SEARCH_TX_SPEND_CALLED: bool = false;
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            unsafe { SEARCH_TX_SPEND_CALLED = true };
            let tx: UtxoTx = "0100000001de7aa8d29524906b2b54ee2e0281f3607f75662cbc9080df81d1047b78e21dbc00000000d7473044022079b6c50820040b1fbbe9251ced32ab334d33830f6f8d0bf0a40c7f1336b67d5b0220142ccf723ddabb34e542ed65c395abc1fbf5b6c3e730396f15d25c49b668a1a401209da937e5609680cb30bff4a7661364ca1d1851c2506fa80c443f00a3d3bf7365004c6b6304f62b0e5cb175210270e75970bb20029b3879ec76c4acd320a8d0589e003636264d01a7d566504bfbac6782012088a9142fb610d856c19fd57f2d0cffe8dff689074b3d8a882103f368228456c940ac113e53dad5c104cf209f2f102a409207269383b6ab9b03deac68ffffffff01d0dc9800000000001976a9146d9d2b554d768232320587df75c4338ecc8bf37d88ac40280e5c".into();
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(tx.into()))))))
        });

        TestCoin::search_for_swap_tx_spend_other
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));

        static mut MAKER_PAYMENT_SPEND_CALLED: bool = false;
        TestCoin::send_taker_spends_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            unsafe { MAKER_PAYMENT_SPEND_CALLED = true };
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (taker_swap, _) = TakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_taker(taker_saved_swap, &ctx),
        )
        .unwrap();
        let actual = block_on(taker_swap.recover_funds()).unwrap();
        let expected = RecoveredSwap {
            action: RecoveredSwapAction::SpentOtherPayment,
            coin: "ticker".to_string(),
            transaction: eth_tx_for_test().into(),
        };
        assert_eq!(expected, actual);
        assert!(unsafe { SEARCH_TX_SPEND_CALLED });
        assert!(unsafe { MAKER_PAYMENT_SPEND_CALLED });
    }

    #[test]
    fn test_recover_funds_taker_swap_not_finished() {
        // the json doesn't have Finished event at the end
        let taker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeSendFailed","MakerPaymentValidateFailed","TakerPaymentTransactionFailed","TakerPaymentDataSendFailed","TakerPaymentWaitForSpendFailed","MakerPaymentSpendFailed","TakerPaymentRefunded","TakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker":"1bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","maker_amount":"0.12596566232185483","maker_coin":"KMD","maker_coin_start_block":1458035,"maker_payment_confirmations":1,"maker_payment_wait":1564053079,"my_persistent_pub":"0326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0a","started_at":1564050479,"taker_amount":"50.000000000000001504212457800000","taker_coin":"DOGE","taker_coin_start_block":2823448,"taker_payment_confirmations":1,"taker_payment_lock":1564058279,"uuid":"41383f43-46a5-478c-9386-3b2cce0aca20"},"type":"Started"},"timestamp":1564050480269},{"event":{"data":{"maker_payment_locktime":1564066080,"maker_pubkey":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret_hash":"3669eb83a007a3c507448d79f45a9f06ec2f36a8"},"type":"Negotiated"},"timestamp":1564050540991},{"event":{"data":{"tx_hash":"bdde828b492d6d1cc25cd2322fd592dafd722fcc7d8b0fedce4d3bb4a1a8c8ff","tx_hex":"0100000002c7efa995c8b7be0a8b6c2d526c6c444c1634d65584e9ee89904e9d8675eac88c010000006a473044022051f34d5e3b7d0b9098d5e35333f3550f9cb9e57df83d5e4635b7a8d2986d6d5602200288c98da05de6950e01229a637110a1800ba643e75cfec59d4eb1021ad9b40801210326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0affffffffae6c233989efa7c7d2aa6534adc96078917ff395b7f09f734a147b2f44ade164000000006a4730440220393a784c2da74d0e2a28ec4f7df6c8f9d8b2af6ae6957f1e68346d744223a8fd02201b7a96954ac06815a43a6c7668d829ae9cbb5de76fa77189ddfd9e3038df662c01210326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0affffffff02115f5800000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac41a84641020000001976a914444f0e1099709ba4d742454a7d98a5c9c162ceab88ac6d84395d"},"type":"TakerFeeSent"},"timestamp":1564050545296},{"event":{"data":{"tx_hash":"0a0f11fa82802c2c30862c50ab2162185dae8de7f7235f32c506f814c142b382","tx_hex":"0400008085202f8902ace337db2dd4c56b0697f58fb8cfb6bd1cd6f469d925fc0376d1dcfb7581bf82000000006b483045022100d1f95be235c5c8880f5d703ace287e2768548792c58c5dbd27f5578881b30ea70220030596106e21c7e0057ee0dab283f9a1fe273f15208cba80870c447bd559ef0d0121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff9f339752567c404427fd77f2b35cecdb4c21489edc64e25e729fdb281785e423000000006a47304402203179e95877dbc107123a417f1e648e3ff13d384890f1e4a67b6dd5087235152e0220102a8ab799fadb26b5d89ceb9c7bc721a7e0c2a0d0d7e46bbe0cf3d130010d430121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff025635c0000000000017a91480a95d366d65e34a465ab17b0c9eb1d5a33bae08876cbfce05000000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac8d7c395d000000000000000000000000000000"},"type":"MakerPaymentReceived"},"timestamp":1564050588176},{"event":{"type":"MakerPaymentWaitConfirmStarted"},"timestamp":1564050588178},{"event":{"type":"MakerPaymentValidatedAndConfirmed"},"timestamp":1564050693585},{"event":{"data":{"tx_hash":"539cb6dbdc25465bbccc575554f05d1bb04c70efce4316e41194e747375c3659","tx_hex":"0100000001ffc8a8a1b43b4dceed0f8b7dcc2f72fdda92d52f32d25cc21c6d2d498b82debd010000006a47304402203967b7f9f5532fa47116585c7d1bcba51861ea2059cca00409f34660db18e33a0220640991911852533a12fdfeb039fb9c8ca2c45482c6993bd84636af3670d49c1501210326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0affffffff0200f2052a0100000017a914f2fa08ae416b576779ae5da975e5442663215fce87415173f9000000001976a914444f0e1099709ba4d742454a7d98a5c9c162ceab88ac0585395d"},"type":"TakerPaymentSent"},"timestamp":1564050695611},{"event":{"data":{"secret":"1b8886b8a2cdb62505699400b694ac20f04d7bd4abd80e1ab154aa8d861fc093","transaction":{"tx_hash":"cc5af1cf68d246419fee49c3d74c0cd173599d115b86efe274368a614951bc47","tx_hex":"010000000159365c3747e79411e41643ceef704cb01b5df0545557ccbc5b4625dcdbb69c5300000000d747304402200e78e27d2f1c18676f98ca3dfa4e4a9eeaa8209b55f57b4dd5d9e1abdf034cfa0220623b5c22b62234cec230342aa306c497e43494b44ec2425b84e236b1bf01257001201b8886b8a2cdb62505699400b694ac20f04d7bd4abd80e1ab154aa8d861fc093004c6b6304a7a2395db175210326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0aac6782012088a9143669eb83a007a3c507448d79f45a9f06ec2f36a88821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68ffffffff01008d380c010000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac8c77395d"}},"type":"TakerPaymentSpent"},"timestamp":1564051092890},{"event":{"data":{"error":"lp_swap:1981] utxo:891] rpc_clients:738] JsonRpcError { request: JsonRpcRequest { jsonrpc: \"2.0\", id: \"67\", method: \"blockchain.transaction.broadcast\", params: [String(\"0400008085202f890182b342c114f806c5325f23f7e78dae5d186221ab502c86302c2c8082fa110f0a00000000d7473044022035791ea5548f87484065c9e1f0bdca9ebc699f2c7f51182c84f360102e32dc3d02200612ed53bca52d9c2568437f087598531534badf26229fe0f652ea72ddf03ca501201b8886b8a2cdb62505699400b694ac20f04d7bd4abd80e1ab154aa8d861fc093004c6b630420c1395db17521031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac6782012088a9143669eb83a007a3c507448d79f45a9f06ec2f36a888210326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0aac68ffffffff01460ec000000000001976a914444f0e1099709ba4d742454a7d98a5c9c162ceab88ac967e395d000000000000000000000000000000\")] }, error: Transport(\"rpc_clients:668] All electrums are currently disconnected\") }"},"type":"MakerPaymentSpendFailed"},"timestamp":1564051092897}],"success_events":["Started","Negotiated","TakerFeeSent","MakerPaymentReceived","MakerPaymentWaitConfirmStarted","MakerPaymentValidatedAndConfirmed","TakerPaymentSent","TakerPaymentSpent","MakerPaymentSpent","Finished"],"uuid":"41383f43-46a5-478c-9386-3b2cce0aca20"}"#;
        let taker_saved_swap: TakerSavedSwap = json::from_str(taker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (taker_swap, _) = TakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_taker(taker_saved_swap, &ctx),
        )
        .unwrap();
        assert!(block_on(taker_swap.recover_funds()).is_err());
    }

    #[test]
    fn test_taker_swap_event_should_ban() {
        let event = TakerSwapEvent::TakerPaymentWaitConfirmFailed("err".into());
        assert!(!event.should_ban_maker());

        let event = TakerSwapEvent::MakerPaymentWaitConfirmFailed("err".into());
        assert!(!event.should_ban_maker());

        let event = TakerSwapEvent::NegotiateFailed("err".into());
        assert!(event.should_ban_maker());

        let event = TakerSwapEvent::MakerPaymentValidateFailed("err".into());
        assert!(event.should_ban_maker());

        let event = TakerSwapEvent::TakerPaymentWaitForSpendFailed("err".into());
        assert!(event.should_ban_maker());
    }

    #[test]
    fn test_recheck_swap_contract_address_if_none() {
        // swap file contains neither maker_coin_swap_contract_address nor taker_coin_swap_contract_address
        let taker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeSendFailed","MakerPaymentValidateFailed","TakerPaymentTransactionFailed","TakerPaymentDataSendFailed","TakerPaymentWaitForSpendFailed","MakerPaymentSpendFailed","TakerPaymentRefunded","TakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker":"1bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","maker_amount":"0.58610590","maker_coin":"KMD","maker_coin_start_block":1450923,"maker_payment_confirmations":1,"maker_payment_wait":1563623475,"my_persistent_pub":"02713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91","started_at":1563620875,"taker_amount":"0.0077700000552410000000000","taker_coin":"LTC","taker_coin_start_block":1670837,"taker_payment_confirmations":1,"taker_payment_lock":1563628675,"uuid":"9db641f5-4300-4527-9fa6-f1c391d42c35"},"type":"Started"},"timestamp":1563620875766},{"event":{"data":{"maker_payment_locktime":1563636475,"maker_pubkey":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret_hash":"7ed38daab6085c1a1e4426e61dc87a3c2c081a95"},"type":"Negotiated"},"timestamp":1563620955014},{"event":{"data":{"tx_hash":"6740136eaaa615d9d231969e3a9599d0fc59e53989237a8d31cd6fc86c160013","tx_hex":"0100000001a2586ea8294cedc55741bef625ba72c646399903391a7f6c604a58c6263135f2000000006b4830450221009c78c8ba4a7accab6b09f9a95da5bc59c81f4fc1e60b288ec3c5462b4d02ef01022056b63be1629cf17751d3cc5ffec51bcb1d7f9396e9ce9ca254d0f34104f7263a012102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ffffffff0210270000000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac78aa1900000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac5bf6325d"},"type":"TakerFeeSent"},"timestamp":1563620958220},{"event":{"data":{"tx_hash":"d0f6e664cea9d89fe7b5cf8005fdca070d1ab1d05a482aaef95c08cdaecddf0a","tx_hex":"0400008085202f89019f1cbda354342cdf982046b331bbd3791f53b692efc6e4becc36be495b2977d9000000006b483045022100fa9d4557394141f6a8b9bfb8cd594a521fd8bcd1965dbf8bc4e04abc849ac66e0220589f521814c10a7561abfd5e432f7a2ee60d4875fe4604618af3207dae531ac00121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff029e537e030000000017a9145534898009f1467191065f6890b96914b39a1c018791857702000000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac72ee325d000000000000000000000000000000"},"type":"MakerPaymentReceived"},"timestamp":1563620999307},{"event":{"type":"MakerPaymentWaitConfirmStarted"},"timestamp":1563620999310},{"event":{"type":"MakerPaymentValidatedAndConfirmed"},"timestamp":1563621244153},{"event":{"data":{"tx_hash":"1e883eb2f3991e84ba27f53651f89b7dda708678a5b9813d043577f222b9ca30","tx_hex":"01000000011300166cc86fcd318d7a238939e559fcd099953a9e9631d2d915a6aa6e134067010000006a47304402206781d5f2db2ff13d2ec7e266f774ea5630cc2dba4019e18e9716131b8b026051022006ebb33857b6d180f13aa6be2fc532f9734abde9d00ae14757e7d7ba3741c08c012102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ffffffff0228db0b000000000017a91483818667161bf94adda3964a81a231cbf6f5338187b0480c00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac7cf7325d"},"type":"TakerPaymentSent"},"timestamp":1563621246370},{"event":{"data":{"error":"utxo:1145] rpc_clients:782] Waited too long until 1563628675 for output TransactionOutput { value: 777000, script_pubkey: a91483818667161bf94adda3964a81a231cbf6f5338187 } to be spent "},"type":"TakerPaymentWaitForSpendFailed"},"timestamp":1563638060370},{"event":{"data":{"error":"lp_swap:2025] utxo:938] rpc_clients:719] JsonRpcError { request: JsonRpcRequest { jsonrpc: \"2.0\", id: \"9\", method: \"blockchain.transaction.broadcast\", params: [String(\"010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d\")] }, error: Response(Object({\"code\": Number(1), \"message\": String(\"the transaction was rejected by network rules.\\n\\nMissing inputs\\n[010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d]\")})) }"},"type":"TakerPaymentRefundFailed"},"timestamp":1563638060583},{"event":{"type":"Finished"},"timestamp":1563638060585}],"success_events":["Started","Negotiated","TakerFeeSent","MakerPaymentReceived","MakerPaymentWaitConfirmStarted","MakerPaymentValidatedAndConfirmed","TakerPaymentSent","TakerPaymentSpent","MakerPaymentSpent","Finished"],"uuid":"9db641f5-4300-4527-9fa6-f1c391d42c35"}"#;
        let taker_saved_swap: TakerSavedSwap = json::from_str(taker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        static mut SWAP_CONTRACT_ADDRESS_CALLED: usize = 0;
        TestCoin::swap_contract_address.mock_safe(|_| {
            unsafe { SWAP_CONTRACT_ADDRESS_CALLED += 1 };
            MockResult::Return(Some(BytesJson::default()))
        });
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (taker_swap, _) = TakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_taker(taker_saved_swap, &ctx),
        )
        .unwrap();

        assert_eq!(unsafe { SWAP_CONTRACT_ADDRESS_CALLED }, 2);
        assert_eq!(
            taker_swap.r().data.maker_coin_swap_contract_address,
            Some(BytesJson::default())
        );
        assert_eq!(
            taker_swap.r().data.taker_coin_swap_contract_address,
            Some(BytesJson::default())
        );
    }

    /// The record of a finished taker swap as an old build wrote it (`mm_version` 1a6082121). It has no per-swap
    /// key, and of the two swap contract addresses only that of the maker coin.
    const SAVED_WITH_ONE_SWAP_CONTRACT_ADDRESS: &str = r#"{"type":"Taker","uuid":"49c79ea4-e1eb-4fb2-a0ef-265bded0b77f","events":[{"timestamp":1608542326909,"event":{"type":"Started","data":{"taker_coin":"DOC","maker_coin":"ETH","maker":"c6a78589e18b482aea046975e6d0acbdea7bf7dbf04d9d5bd67fda917815e3ed","my_persistent_pub":"02031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3","lock_duration":7800,"maker_amount":"0.1","taker_amount":"0.1","maker_payment_confirmations":1,"maker_payment_requires_nota":false,"taker_payment_confirmations":0,"taker_payment_requires_nota":false,"taker_payment_lock":1608550126,"uuid":"49c79ea4-e1eb-4fb2-a0ef-265bded0b77f","started_at":1608542326,"maker_payment_wait":1608545446,"maker_coin_start_block":14360,"taker_coin_start_block":723123,"maker_coin_swap_contract_address":"a09ad3cd7e96586ebd05a2607ee56b56fb2db8fd"}}},{"timestamp":1608542327416,"event":{"type":"Negotiated","data":{"maker_payment_locktime":1608557926,"maker_pubkey":"03c6a78589e18b482aea046975e6d0acbdea7bf7dbf04d9d5bd67fda917815e3ed","secret_hash":"8b0221f3b977c1c65dddf17c1c28e2bbced9e7b4"}}},{"timestamp":1608542332604,"event":{"type":"TakerFeeSent","data":{"tx_hex":"0400008085202f89011ca964f77200b73d64b481f47de84098041d3470d6256e44f2741f080e2b11cf020000006b4830450221008a064f5e51ef8281d43eb7bcd016fed7e560ea1eb7b0713ec977602c96d8f79b02205bfaa6655b849b9922c03276b938273f2edb8fb9ffcaa2a9212d7220560f6060012102031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3ffffffff0246320000000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac62752e27000000001976a91405aab5342166f8594baf17a7d9bef5d56744332788ac7768e05f000000000000000000000000000000","tx_hash":"3793df28ed2aac6188d2c48ec65eff12eea301089d60da655fc96f598326d708"}}},{"timestamp":1608542334018,"event":{"type":"MakerPaymentReceived","data":{"tx_hex":"f8ef82021c80830249f094a09ad3cd7e96586ebd05a2607ee56b56fb2db8fd88016345785d8a0000b884152cf3af50aebafeaf827c62c2eed09e265fa5aa9e013c0f27f0a88259f1aaa1279f0c32000000000000000000000000bab36286672fbdc7b250804bf6d14be0df69fa298b0221f3b977c1c65dddf17c1c28e2bbced9e7b4000000000000000000000000000000000000000000000000000000000000000000000000000000005fe0a5661ba0f18a0c5c349462b51dacd1a0761e4997d4572a01e48480c4e310d69a40308ad3a04510513f01a79c59f22c9cb79952547c8dfc4c74785b630f512d64369323e0c1","tx_hash":"6782323490584a2bc768cd5199506bfa1ed91e7515b35bb72fa269604b7dc0aa"}}},{"timestamp":1608542334019,"event":{"type":"MakerPaymentWaitConfirmStarted"}},{"timestamp":1608542334825,"event":{"type":"MakerPaymentValidatedAndConfirmed"}},{"timestamp":1608542337671,"event":{"type":"TakerPaymentSent","data":{"tx_hex":"0400008085202f890108d72683596fc95f65da609d0801a3ee12ff5ec68ec4d28861ac2aed28df9337010000006b48304502210086a03db599438b243bee2b02af56e23447f85d09854416b51305536b9ca5890e02204b288acdea4cdc7ab1ffbd9766a7bdf95f5bd02d2917dfb7089dbf29032591b0012102031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3ffffffff03809698000000000017a914888e9e1816214c3960eac7b55e35521ca4426b0c870000000000000000166a148b0221f3b977c1c65dddf17c1c28e2bbced9e7b4fada9526000000001976a91405aab5342166f8594baf17a7d9bef5d56744332788ac7f68e05f000000000000000000000000000000","tx_hash":"44fa493757df5fdca823bbac05a8b8feb5862d799d4947fd544abcd129feceea"}}},{"timestamp":1608542348271,"event":{"type":"TakerPaymentSpent","data":{"transaction":{"tx_hex":"0400008085202f8901eacefe29d1bc4a54fd47499d792d86b5feb8a805acbb23a8dc5fdf573749fa4400000000d74730440220508c853cc4f1fcb9e6aa00e704eef99adaee9a4ea63a1fd6393bb7ff18da02c802200396bb5d52157bd77ff26ac521ed75aca388d3ec1e5e3ebb7b3aed73c3d33ec50120df871242dcbcc4fe9ed4d3413e21b2f8ce606a3ee7128c9b2d2e31fcedc1848e004c6b6304ee86e05fb1752102031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3ac6782012088a9148b0221f3b977c1c65dddf17c1c28e2bbced9e7b4882103c6a78589e18b482aea046975e6d0acbdea7bf7dbf04d9d5bd67fda917815e3edac68ffffffff0198929800000000001976a9146d9d2b554d768232320587df75c4338ecc8bf37d88ac725ae05f000000000000000000000000000000","tx_hash":"9376dde62249802a0aba8259f51def9bb2e509af85a5ec7df04b479a9da28a29"},"secret":"df871242dcbcc4fe9ed4d3413e21b2f8ce606a3ee7128c9b2d2e31fcedc1848e"}}},{"timestamp":1608542349372,"event":{"type":"MakerPaymentSpent","data":{"tx_hex":"f90107821fb980830249f094a09ad3cd7e96586ebd05a2607ee56b56fb2db8fd80b8a402ed292b50aebafeaf827c62c2eed09e265fa5aa9e013c0f27f0a88259f1aaa1279f0c32000000000000000000000000000000000000000000000000016345785d8a0000df871242dcbcc4fe9ed4d3413e21b2f8ce606a3ee7128c9b2d2e31fcedc1848e00000000000000000000000000000000000000000000000000000000000000000000000000000000000000004b2d0d6c2c785217457b69b922a2a9cea98f71e91ca0ed6a4942a78c7ae6eb3c9dec496459a9ef68b34cb389acd939d13d3ecaf7e4aca021bb77e80fc60acf25a7a01cc1272b1b76594a521fb1abe1322d650e58a672c2","tx_hash":"c2d206e665aee159a5ab9aff60f76444e97bdad8f9152eccb6ca07d9204974ca"}}},{"timestamp":1608542349373,"event":{"type":"Finished"}}],"maker_amount":"0.1","maker_coin":"ETH","taker_amount":"0.1","taker_coin":"DOC","gui":"nogui","mm_version":"1a6082121","success_events":["Started","Negotiated","TakerFeeSent","MakerPaymentReceived","MakerPaymentWaitConfirmStarted","MakerPaymentValidatedAndConfirmed","TakerPaymentSent","TakerPaymentSpent","MakerPaymentSpent","Finished"],"error_events":["StartFailed","NegotiateFailed","TakerFeeSendFailed","MakerPaymentValidateFailed","MakerPaymentWaitConfirmFailed","TakerPaymentTransactionFailed","TakerPaymentWaitConfirmFailed","TakerPaymentDataSendFailed","TakerPaymentWaitForSpendFailed","MakerPaymentSpendFailed","TakerPaymentWaitRefundStarted","TakerPaymentRefunded","TakerPaymentRefundFailed"]}"#;

    /// The record of a taker swap that an old build wrote is redacted when it is loaded for an answer: the maker's
    /// public key is zeroed, the record holds no per-swap key, and everything else is the old record.
    #[test]
    fn an_old_taker_record_is_redacted_on_load() {
        use crate::mm2::lp_swap::swap_rpc::terminal_report_tests::{assert_old_record_is_redacted_on_load, Role};

        assert_old_record_is_redacted_on_load(SAVED_WITH_ONE_SWAP_CONTRACT_ADDRESS, Role::Taker);
    }

    #[test]
    fn test_recheck_only_one_swap_contract_address() {
        // swap file contains only maker_coin_swap_contract_address
        let taker_saved_swap: TakerSavedSwap = json::from_str(SAVED_WITH_ONE_SWAP_CONTRACT_ADDRESS).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        static mut SWAP_CONTRACT_ADDRESS_CALLED: usize = 0;
        TestCoin::swap_contract_address.mock_safe(|_| {
            unsafe { SWAP_CONTRACT_ADDRESS_CALLED += 1 };
            MockResult::Return(Some(BytesJson::default()))
        });
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (taker_swap, _) = TakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_taker(taker_saved_swap, &ctx),
        )
        .unwrap();

        assert_eq!(unsafe { SWAP_CONTRACT_ADDRESS_CALLED }, 1);
        let expected_addr = addr_from_str("0xa09ad3cd7e96586ebd05a2607ee56b56fb2db8fd").unwrap();
        let expected = BytesJson::from(&expected_addr.0[..]);
        assert_eq!(taker_swap.r().data.maker_coin_swap_contract_address, Some(expected));
        assert_eq!(
            taker_swap.r().data.taker_coin_swap_contract_address,
            Some(BytesJson::default())
        );
    }

    #[test]
    // https://github.com/KomodoPlatform/atomicDEX-API/issues/647
    fn test_recoverable() {
        // Swap ended with MakerPaymentWaitConfirmFailed event.
        // MM2 did not attempt to send the payment in this case so swap is not recoverable.
        let swap: TakerSavedSwap = json::from_str(r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeSendFailed","MakerPaymentValidateFailed","MakerPaymentWaitConfirmFailed","TakerPaymentTransactionFailed","TakerPaymentWaitConfirmFailed","TakerPaymentDataSendFailed","TakerPaymentWaitForSpendFailed","MakerPaymentSpendFailed","TakerPaymentWaitRefundStarted","TakerPaymentRefunded","TakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker":"1bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","maker_amount":"0.12596566232185483","maker_coin":"KMD","maker_coin_start_block":1458035,"maker_payment_confirmations":1,"maker_payment_wait":1564053079,"my_persistent_pub":"0326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0a","started_at":1564050479,"taker_amount":"50.000000000000001504212457800000","taker_coin":"DOGE","taker_coin_start_block":2823448,"taker_payment_confirmations":1,"taker_payment_lock":1564058279,"uuid":"41383f43-46a5-478c-9386-3b2cce0aca20"},"type":"Started"},"timestamp":1564050480269},{"event":{"data":{"maker_payment_locktime":1564066080,"maker_pubkey":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret_hash":"3669eb83a007a3c507448d79f45a9f06ec2f36a8"},"type":"Negotiated"},"timestamp":1564050540991},{"event":{"data":{"tx_hash":"bdde828b492d6d1cc25cd2322fd592dafd722fcc7d8b0fedce4d3bb4a1a8c8ff","tx_hex":"0100000002c7efa995c8b7be0a8b6c2d526c6c444c1634d65584e9ee89904e9d8675eac88c010000006a473044022051f34d5e3b7d0b9098d5e35333f3550f9cb9e57df83d5e4635b7a8d2986d6d5602200288c98da05de6950e01229a637110a1800ba643e75cfec59d4eb1021ad9b40801210326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0affffffffae6c233989efa7c7d2aa6534adc96078917ff395b7f09f734a147b2f44ade164000000006a4730440220393a784c2da74d0e2a28ec4f7df6c8f9d8b2af6ae6957f1e68346d744223a8fd02201b7a96954ac06815a43a6c7668d829ae9cbb5de76fa77189ddfd9e3038df662c01210326846707a52a233cfc49a61ef51b1698bbe6aa78fa8b8d411c02743c09688f0affffffff02115f5800000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac41a84641020000001976a914444f0e1099709ba4d742454a7d98a5c9c162ceab88ac6d84395d"},"type":"TakerFeeSent"},"timestamp":1564050545296},{"event":{"data":{"tx_hash":"0a0f11fa82802c2c30862c50ab2162185dae8de7f7235f32c506f814c142b382","tx_hex":"0400008085202f8902ace337db2dd4c56b0697f58fb8cfb6bd1cd6f469d925fc0376d1dcfb7581bf82000000006b483045022100d1f95be235c5c8880f5d703ace287e2768548792c58c5dbd27f5578881b30ea70220030596106e21c7e0057ee0dab283f9a1fe273f15208cba80870c447bd559ef0d0121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff9f339752567c404427fd77f2b35cecdb4c21489edc64e25e729fdb281785e423000000006a47304402203179e95877dbc107123a417f1e648e3ff13d384890f1e4a67b6dd5087235152e0220102a8ab799fadb26b5d89ceb9c7bc721a7e0c2a0d0d7e46bbe0cf3d130010d430121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff025635c0000000000017a91480a95d366d65e34a465ab17b0c9eb1d5a33bae08876cbfce05000000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac8d7c395d000000000000000000000000000000"},"type":"MakerPaymentReceived"},"timestamp":1564050588176},{"event":{"type":"MakerPaymentWaitConfirmStarted"},"timestamp":1564050588178},{"event":{"data":{"error":"error"},"type":"MakerPaymentWaitConfirmFailed"},"timestamp":1564051092897},{"event":{"type":"Finished"},"timestamp":1564051092900}],"success_events":["Started","Negotiated","TakerFeeSent","MakerPaymentReceived","MakerPaymentWaitConfirmStarted","MakerPaymentValidatedAndConfirmed","TakerPaymentSent","TakerPaymentSpent","MakerPaymentSpent","Finished"],"uuid":"41383f43-46a5-478c-9386-3b2cce0aca20"}"#).unwrap();
        assert!(!swap.is_recoverable());
    }

    #[test]
    fn test_legacy_taker_watcher_message_sent_event_is_accepted() {
        let event: TakerSavedEvent =
            json::from_str(r#"{"timestamp":1,"event":{"type":"WatcherMessageSent","data":{"ignored":true}}}"#).unwrap();

        assert_eq!(event.event, TakerSwapEvent::WatcherMessageSent(None));
        assert!(event.event.is_success());
        assert!(matches!(
            event.get_command(),
            Some(TakerSwapCommand::WaitForTakerPaymentSpend)
        ));
    }

    #[test]
    fn test_legacy_taker_maker_payment_spend_confirmed_event_is_accepted() {
        let event: TakerSavedEvent = json::from_str(
            r#"{"timestamp":1,"event":{"type":"MakerPaymentSpendConfirmed","data":{"confirmations":1}}}"#,
        )
        .unwrap();

        assert_eq!(event.event, TakerSwapEvent::MakerPaymentSpendConfirmed);
        assert!(event.event.is_success());
        assert!(matches!(event.get_command(), Some(TakerSwapCommand::Finish)));
    }

    #[test]
    fn test_max_taker_vol_from_available() {
        let net_cfg = mm2_net_config::net_config_or_panic(8762);
        // `max_taker_vol_from_available` derives its own threshold from the net
        // config and `min_tx_amount`, so deriving it the same way here is what
        // keeps the two in step. Hard-coding it is what broke this test: the
        // 8762 config leaves the configured minimum at zero, so the effective
        // threshold follows `min_tx_amount`, and the constant no longer matched
        // it. The case values below are chosen against this threshold.
        let min_tx_amount = MmNumber::from("0.0001");
        let dex_fee_threshold = super::dex_fee_threshold(net_cfg, min_tx_amount.clone());

        // For these `availables` the dex_fee must be greater than threshold
        let source = vec![
            ("0.0779", false),
            ("0.1", false),
            ("0.135", false),
            ("12.000001", false),
            ("999999999999999999999999999999999999999999999999999999", false),
            ("0.0778000000000000000000000000000000000000000000000002", false),
            ("0.0779", false),
            ("0.0778000000000000000000000000000000000000000000000001", false),
            ("0.0863333333333333333333333333333333333333333333333334", true),
            ("0.0863333333333333333333333333333333333333333333333333", true),
        ];
        for (available, is_kmd) in source {
            let available = MmNumber::from(available);
            // no matter base or rel is KMD
            let base = if is_kmd { "DOC" } else { "MARTY" };
            let max_taker_vol =
                max_taker_vol_from_available(net_cfg, available.clone(), "DOC", "MARTY", &min_tx_amount)
                    .expect("!max_taker_vol_from_available");

            let dex_fee = dex_fee_amount(net_cfg, base, "MARTY", &max_taker_vol, &dex_fee_threshold);
            assert!(dex_fee_threshold < dex_fee);
            assert!(min_tx_amount <= max_taker_vol);
            assert_eq!(max_taker_vol + dex_fee, available);
        }

        // for these `availables` the dex_fee must be the same as `threshold`
        let source = vec![
            ("0.0863333333333333333333333333333333333333333333333332", true),
            ("0.0863333333333333333333333333333333333333333333333331", true),
            ("0.0777999999999999999999999999999999999999999999999999", false),
            ("0.0777", false),
            // Must clear threshold + dust strictly: at exactly twice the
            // threshold the remaining volume equals `min_tx_amount` and the
            // call is expected to fail as dust instead.
            ("0.00021", false),
        ];
        for (available, is_kmd) in source {
            let available = MmNumber::from(available);
            // no matter base or rel is KMD
            let base = if is_kmd { "KMD" } else { "DOC" };
            let max_taker_vol = max_taker_vol_from_available(net_cfg, available.clone(), base, "MARTY", &min_tx_amount)
                .expect("!max_taker_vol_from_available");
            let dex_fee = dex_fee_amount(net_cfg, base, "MARTY", &max_taker_vol, &dex_fee_threshold);
            log!("available "[available.to_decimal()]" max_taker_vol "[max_taker_vol.to_decimal()]", dex_fee "[dex_fee.to_decimal()]);
            assert_eq!(dex_fee_threshold, dex_fee);
            assert!(min_tx_amount <= max_taker_vol);
            assert_eq!(max_taker_vol + dex_fee, available);
        }

        // these `availables` must return an error
        let availables = vec![
            "0.0001999",
            "0.00011",
            "0.0001000000000000000000000000000000000000000000000001",
            "0.0001",
            "0.0000999999999999999999999999999999999999999999999999",
            "0.0000000000000000000000000000000000000000000000000001",
            "0",
            "-2",
        ];
        for available in availables {
            let available = MmNumber::from(available);
            max_taker_vol_from_available(net_cfg, available.clone(), "KMD", "MARTY", &dex_fee_threshold)
                .expect_err("!max_taker_vol_from_available success but should be error");
        }
    }

    #[test]
    fn locked_amount_should_not_use_paid_from_trading_vol_fee() {
        use crate::mm2::lp_swap::get_locked_amount;

        let taker_saved_json = r#"{
            "type": "Taker",
            "uuid": "af5e0383-97f6-4408-8c03-a8eb8d17e46d",
            "my_order_uuid": "af5e0383-97f6-4408-8c03-a8eb8d17e46d",
            "events": [
                {
                    "timestamp": 1617096259172,
                    "event": {
                        "type": "Started",
                        "data": {
                            "taker_coin": "MARTY",
                            "maker_coin": "DOC",
                            "maker": "15d9c51c657ab1be4ae9d3ab6e76a619d3bccfe830d5363fa168424c0d044732",
                            "my_persistent_pub": "03ad6f89abc2e5beaa8a3ac28e22170659b3209fe2ddf439681b4b8f31508c36fa",
                            "lock_duration": 7800,
                            "maker_amount": "0.1",
                            "taker_amount": "0.11",
                            "maker_payment_confirmations": 1,
                            "maker_payment_requires_nota": false,
                            "taker_payment_confirmations": 1,
                            "taker_payment_requires_nota": false,
                            "taker_payment_lock": 1617104058,
                            "uuid": "af5e0383-97f6-4408-8c03-a8eb8d17e46d",
                            "started_at": 1617096258,
                            "maker_payment_wait": 1617099378,
                            "maker_coin_start_block": 865240,
                            "taker_coin_start_block": 869167,
                            "fee_to_send_taker_fee": {
                                "coin": "MARTY",
                                "amount": "0.00001",
                                "paid_from_trading_vol": false
                            },
                            "taker_payment_trade_fee": {
                                "coin": "MARTY",
                                "amount": "0.00001",
                                "paid_from_trading_vol": false
                            },
                            "maker_payment_spend_trade_fee": {
                                "coin": "DOC",
                                "amount": "0.00001",
                                "paid_from_trading_vol": true
                            }
                        }
                    }
                }
            ],
            "maker_amount": "0.1",
            "maker_coin": "DOC",
            "taker_amount": "0.11",
            "taker_coin": "MARTY",
            "gui": null,
            "mm_version": "21867da64",
            "success_events": [],
            "error_events": []
        }"#;
        let taker_saved_swap: TakerSavedSwap = json::from_str(taker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        let maker_coin = MmCoinEnum::Test(TestCoin::new("DOC"));
        let taker_coin = MmCoinEnum::Test(TestCoin::new("MARTY"));

        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        TestCoin::min_tx_amount.mock_safe(|_| MockResult::Return(BigDecimal::from(0)));

        let (swap, _) = TakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_taker(taker_saved_swap, &ctx),
        )
        .unwrap();
        let swaps_ctx = SwapsContext::from_ctx(&ctx).unwrap();
        let arc = Arc::new(swap);
        let _registry_guard = swaps_ctx.register_running_swap(arc.clone());

        let actual = get_locked_amount(&ctx, "DOC");
        assert_eq!(actual, MmNumber::from(0));

        let actual = get_locked_amount_by_other_swaps(&ctx, &new_uuid(), "DOC");
        assert_eq!(actual, MmNumber::from(0));
    }

    /// A swap that ends without sending anything must stop reserving its volume.
    ///
    /// The reservation is derived from "no transaction sent yet", which stays
    /// true forever for a swap that failed during negotiation. Because the
    /// running-swap registry is in-memory, such a swap used to shrink
    /// `max_taker_vol` by its full amount until the process restarted, so two
    /// failed attempts cost the user twice over.
    #[test]
    fn finished_swap_releases_its_reservation() {
        use crate::mm2::lp_swap::get_locked_amount;

        // Same swap, twice: once left mid-flight, once negotiated-failed and
        // finished. Only the finished one must release.
        fn locked_for(events_tail: &str) -> MmNumber {
            let taker_saved_json = format!(
                r#"{{
                "type": "Taker",
                "uuid": "af5e0383-97f6-4408-8c03-a8eb8d17e46d",
                "my_order_uuid": "af5e0383-97f6-4408-8c03-a8eb8d17e46d",
                "events": [
                    {{
                        "timestamp": 1617096259172,
                        "event": {{
                            "type": "Started",
                            "data": {{
                                "taker_coin": "MARTY",
                                "maker_coin": "DOC",
                                "maker": "15d9c51c657ab1be4ae9d3ab6e76a619d3bccfe830d5363fa168424c0d044732",
                                "my_persistent_pub": "03ad6f89abc2e5beaa8a3ac28e22170659b3209fe2ddf439681b4b8f31508c36fa",
                                "lock_duration": 7800,
                                "maker_amount": "0.1",
                                "taker_amount": "0.11",
                                "maker_payment_confirmations": 1,
                                "maker_payment_requires_nota": false,
                                "taker_payment_confirmations": 1,
                                "taker_payment_requires_nota": false,
                                "taker_payment_lock": 1617104058,
                                "uuid": "af5e0383-97f6-4408-8c03-a8eb8d17e46d",
                                "started_at": 1617096258,
                                "maker_payment_wait": 1617099378,
                                "maker_coin_start_block": 865240,
                                "taker_coin_start_block": 869167,
                                "fee_to_send_taker_fee": {{
                                    "coin": "MARTY",
                                    "amount": "0.00001",
                                    "paid_from_trading_vol": false
                                }},
                                "taker_payment_trade_fee": {{
                                    "coin": "MARTY",
                                    "amount": "0.00001",
                                    "paid_from_trading_vol": false
                                }},
                                "maker_payment_spend_trade_fee": {{
                                    "coin": "DOC",
                                    "amount": "0.00001",
                                    "paid_from_trading_vol": true
                                }}
                            }}
                        }}
                    }}{events_tail}
                ],
                "maker_amount": "0.1",
                "maker_coin": "DOC",
                "taker_amount": "0.11",
                "taker_coin": "MARTY",
                "gui": null,
                "mm_version": "21867da64",
                "success_events": [],
                "error_events": []
            }}"#
            );
            let taker_saved_swap: TakerSavedSwap = json::from_str(&taker_saved_json).unwrap();
            let key_pair =
                key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                    .unwrap();
            let ctx = test_ctx_with_netid(key_pair);

            let maker_coin = MmCoinEnum::Test(TestCoin::new("DOC"));
            let taker_coin = MmCoinEnum::Test(TestCoin::new("MARTY"));

            TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
            TestCoin::min_tx_amount.mock_safe(|_| MockResult::Return(BigDecimal::from(0)));

            let (swap, _) = TakerSwap::load_from_saved(
                ctx.clone(),
                maker_coin,
                taker_coin,
                crate::mm2::lp_swap::recorded_by_taker(taker_saved_swap, &ctx),
            )
            .unwrap();
            let swaps_ctx = SwapsContext::from_ctx(&ctx).unwrap();
            let arc = Arc::new(swap);
            let _registry_guard = swaps_ctx.register_running_swap(arc.clone());

            get_locked_amount(&ctx, "MARTY")
        }

        // Still running: the volume it has not yet paid is genuinely reserved.
        let in_flight = locked_for("");
        assert!(
            in_flight > MmNumber::from(0),
            "a swap still in flight must reserve its taker volume, got {in_flight:?}"
        );

        // Negotiation failed and the swap finished: nothing was ever sent, and
        // nothing may stay reserved.
        let finished = locked_for(
            r#",
                    {
                        "timestamp": 1617096259180,
                        "event": {
                            "type": "NegotiateFailed",
                            "data": { "error": "maker refused" }
                        }
                    },
                    {
                        "timestamp": 1617096259190,
                        "event": { "type": "Finished" }
                    }"#,
        );
        assert_eq!(
            finished,
            MmNumber::from(0),
            "a finished swap must release its reservation, got {finished:?}"
        );
    }

    /// A 33-byte field in the form ch.51 R64 dictates for an ed25519 chain:
    /// the 32 native bytes first, the final byte zero.
    fn ed25519_wire_pubkey() -> H264 {
        let mut field = [0u8; SWAP_WIRE_PUBKEY_LEN];
        field[..32].copy_from_slice(&[7u8; 32]);
        H264::from(&field[..])
    }

    fn taker_swap_for_negotiation(ctx: MmArc) -> TakerSwap {
        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));

        let node_key_pair = *ctx.secp256k1_key_pair();
        TakerSwap::new(
            ctx,
            H256Json::default().0.into(),
            1.into(),
            1.into(),
            node_key_pair,
            new_uuid(),
            None,
            SwapConfirmationsSettings {
                maker_coin_confs: 1,
                maker_coin_nota: false,
                taker_coin_confs: 1,
                taker_coin_nota: false,
            },
            MmCoinEnum::Test(TestCoin::default()),
            MmCoinEnum::Test(TestCoin::default()),
            7800,
            None,
        )
    }

    /// CRD ch.18 R18.11.82 (T18.11.25), taker role: the `Started` data names the choice only when it is multiplied,
    /// and a record without the member reads as base.
    #[test]
    fn the_started_data_names_the_lock_choice_only_when_multiplied() {
        let base = serde_json::to_value(TakerSwapData::default()).unwrap();
        assert!(base.get("maker_lock_multiplied").is_none(), "{base}");
        let multiplied = serde_json::to_value(TakerSwapData {
            maker_lock_multiplied: true,
            ..TakerSwapData::default()
        })
        .unwrap();
        assert_eq!(multiplied["maker_lock_multiplied"], json!(true));

        let without: TakerSwapData = serde_json::from_value(base).unwrap();
        assert!(!without.maker_lock_multiplied);
        let with: TakerSwapData = serde_json::from_value(multiplied).unwrap();
        assert!(with.maker_lock_multiplied);
    }

    /// CRD ch.18 R18.11.82, R18.11.84 (T18.11.25), taker role: what the taker asks of the maker payment is read from
    /// the saved start data and never derived again, whatever the choice the constructor was given.
    #[test]
    fn the_block_lock_asked_of_the_maker_payment_follows_the_saved_choice() {
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let data = |multiplied: bool| TakerSwapData {
            lock_duration: 7_800,
            maker_lock_multiplied: multiplied,
            ..TakerSwapData::default()
        };
        for (saved, constructor, seconds, at_least) in [
            (true, false, 15_600, true),
            (false, true, 7_800, false),
            (false, false, 7_800, false),
        ] {
            let swap = taker_swap_for_negotiation(test_ctx_with_netid(key_pair)).with_lock_multiplied(constructor);
            swap.apply_event(TakerSwapEvent::Started(data(saved)));
            let lock = swap.maker_payment_block_lock_asked();
            assert_eq!((lock.seconds, lock.at_least), (seconds, at_least));
        }
    }

    /// ch.51 R63: the key on the wire is the one the coin derived, per coin.
    /// Before this, both fields were the node's secp256k1 key regardless of
    /// what the coin signs with, so a swap against an ed25519 chain negotiated
    /// a key that chain could never produce or spend against.
    #[test]
    fn negotiation_carries_the_key_each_coin_derived() {
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let node_pubkey = key_pair.public_slice().to_vec();
        let ctx = test_ctx_with_netid(key_pair);
        let swap = taker_swap_for_negotiation(ctx);

        let maker_coin_htlc_pubkey = ed25519_wire_pubkey();
        swap.apply_event(TakerSwapEvent::Started(TakerSwapData {
            maker_coin_htlc_pubkey: Some(maker_coin_htlc_pubkey.into()),
            taker_coin_htlc_pubkey: Some(H264::from(&node_pubkey[..]).into()),
            ..TakerSwapData::default()
        }));

        match swap.get_my_negotiation_data(vec![], vec![], vec![]) {
            NegotiationDataMsg::V3(data) => {
                assert_eq!(data.maker_coin_htlc_pub, maker_coin_htlc_pubkey.to_vec());
                assert_eq!(data.taker_coin_htlc_pub, node_pubkey);
            },
            other => panic!("two differing per-coin keys must be sent as shape 3, got {other:?}"),
        }
    }

    /// A swap persisted before the per-coin keys were recorded still negotiates
    /// the key it started with: the secp256k1 keypair the swap carries.
    #[test]
    fn negotiation_falls_back_to_the_swap_keypair_when_the_log_has_no_keys() {
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let node_pubkey = key_pair.public_slice().to_vec();
        let ctx = test_ctx_with_netid(key_pair);
        let swap = taker_swap_for_negotiation(ctx);

        swap.apply_event(TakerSwapEvent::Started(TakerSwapData::default()));

        match swap.get_my_negotiation_data(vec![], vec![], vec![]) {
            NegotiationDataMsg::V2(data) => assert_eq!(data.persistent_pubkey, node_pubkey),
            other => panic!("one key for both coins must be sent as shape 2, got {other:?}"),
        }
    }

    /// The swap contracts of the tests of CRD ch.51 R99 at the taker (T41): the old contract both sides know, the
    /// maker's new primary, and a contract only one side knows.
    const OLD_CONTRACT: [u8; 20] = [0x0a; 20];
    const NEW_CONTRACT: [u8; 20] = [0x0b; 20];
    const OTHER_CONTRACT: [u8; 20] = [0x0c; 20];

    /// Both coins of the taker select their contract as an EVM coin does by the table of CRD ch.51 R99, taker side,
    /// with `primary` as the primary contract and `fallback` as the fallback contract.
    fn mock_taker_contract_selection(primary: [u8; 20], fallback: Option<[u8; 20]>) {
        TestCoin::negotiate_swap_contract_addr_as_taker.mock_safe(move |_, declared| {
            let selected = match (declared, fallback) {
                (Some(declared), _) if declared == primary.as_slice() => Ok(Some(primary.to_vec().into())),
                (Some(_) | None, Some(fallback)) => Ok(Some(fallback.to_vec().into())),
                (Some(declared), None) => MmError::err(NegotiateSwapContractAddrErr::UnexpectedOtherAddr(
                    declared.to_vec().into(),
                )),
                (None, None) => MmError::err(NegotiateSwapContractAddrErr::NoOtherAddrAndNoFallback),
            };
            MockResult::Return(selected)
        });
    }

    /// What one run of the taker's `STAGE-NEGOTIATE` did: its answer and the swap messages it published.
    struct NegotiationRun {
        swap: TakerSwap,
        answer: Result<(Option<TakerSwapCommand>, Vec<TakerSwapEvent>), String>,
        published: Vec<SwapMsg>,
    }

    /// Runs the taker's `STAGE-NEGOTIATE` against a maker whose `Negotiation` declares the two contracts and whose
    /// acknowledgement, when given, is `maker_ack`. The taker's coins have `primary` as their own primary contract,
    /// which is what its `Started` data hold.
    fn run_taker_negotiation(
        primary: [u8; 20],
        maker_coin_contract: [u8; 20],
        taker_coin_contract: [u8; 20],
        maker_ack: Option<bool>,
    ) -> NegotiationRun {
        use crate::mm2::lp_swap::{NegotiationDataV2, SwapsContext};
        use mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd;

        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let node_pubkey = key_pair.public_slice().to_vec();
        let ctx = test_ctx_with_netid(key_pair);
        let swap = taker_swap_for_negotiation(ctx.clone());
        let started_at = now_ms() / 1000;
        swap.apply_event(TakerSwapEvent::Started(TakerSwapData {
            started_at,
            lock_duration: 7800,
            uuid: swap.uuid,
            maker_coin_swap_contract_address: Some(primary.to_vec().into()),
            taker_coin_swap_contract_address: Some(primary.to_vec().into()),
            ..TakerSwapData::default()
        }));

        let (tx, mut rx) = futures::channel::mpsc::channel(64);
        crate::mm2::lp_network::P2PContext::new(tx).store_to_mm_arc(&ctx);
        let swap_ctx = SwapsContext::from_ctx(&ctx).unwrap();
        swap_ctx.init_msg_store(swap.uuid, swap.maker);
        {
            let mut stores = swap_ctx.swap_msgs.lock().unwrap();
            let store = stores.get_mut(&swap.uuid).unwrap();
            store.negotiation = Some(NegotiationDataMsg::V2(NegotiationDataV2 {
                started_at,
                payment_locktime: started_at + 7800 * 2,
                secret_hash: vec![0x11; 20],
                persistent_pubkey: node_pubkey,
                maker_coin_swap_contract: maker_coin_contract.to_vec(),
                taker_coin_swap_contract: taker_coin_contract.to_vec(),
            }));
            store.negotiated = maker_ack;
        }

        let answer = block_on(swap.negotiate());

        let mut published = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            let msg = match cmd {
                AdexBehaviourCmd::PublishMsg { msg, .. } | AdexBehaviourCmd::PublishMsgFrom { msg, .. } => msg,
                _ => continue,
            };
            let (swap_msg, _, _) = mm2_p2p::decode_signed::<SwapMsg>(&msg).unwrap();
            published.push(swap_msg);
        }
        NegotiationRun {
            swap,
            answer,
            published,
        }
    }

    /// The two contracts of the taker's `NegotiationReply`, each time the reply was published; it must be published.
    fn replied_contracts(published: &[SwapMsg]) -> Vec<(Vec<u8>, Vec<u8>)> {
        let replies: Vec<_> = published
            .iter()
            .filter_map(|msg| match msg {
                SwapMsg::NegotiationReply(reply) => Some((
                    reply.maker_coin_swap_contract().unwrap().to_vec(),
                    reply.taker_coin_swap_contract().unwrap().to_vec(),
                )),
                _ => None,
            })
            .collect();
        assert!(
            !replies.is_empty(),
            "the taker must send its reply, published {published:?}"
        );
        replies
    }

    /// The maker coin's and the taker coin's contracts a maker with a new primary declares, the unknown one first
    /// for the maker coin, then for the taker coin; the other coin declares the old contract.
    fn declared_with_one_new_contract() -> [([u8; 20], [u8; 20]); 2] {
        [(NEW_CONTRACT, OLD_CONTRACT), (OLD_CONTRACT, NEW_CONTRACT)]
    }

    /// CRD ch.51 R99 (taker with a fallback configured), T41: a maker that moved to a new primary contract and keeps
    /// the old one as its fallback, against a taker whose primary and fallback are the old contract. The taker
    /// answers the new contract with its fallback instead of ending the swap, and the swap negotiates on the old
    /// contract, for the maker coin and for the taker coin.
    #[test]
    fn taker_answers_an_unknown_maker_contract_with_its_fallback_and_negotiates_on_it() {
        mock_taker_contract_selection(OLD_CONTRACT, Some(OLD_CONTRACT));
        for (maker_coin_contract, taker_coin_contract) in declared_with_one_new_contract() {
            let run = run_taker_negotiation(OLD_CONTRACT, maker_coin_contract, taker_coin_contract, Some(true));

            for replied in replied_contracts(&run.published) {
                assert_eq!(replied, (OLD_CONTRACT.to_vec(), OLD_CONTRACT.to_vec()));
            }
            let (next, events) = run.answer.unwrap();
            assert!(matches!(next, Some(TakerSwapCommand::SendTakerFee)), "{next:?}");
            match events.as_slice() {
                [TakerSwapEvent::Negotiated(data)] => {
                    assert_eq!(data.maker_coin_swap_contract_addr, Some(OLD_CONTRACT.to_vec().into()));
                    assert_eq!(data.taker_coin_swap_contract_addr, Some(OLD_CONTRACT.to_vec().into()));
                },
                other => panic!("the swap must negotiate, got {other:?}"),
            }
        }
    }

    /// CRD ch.51 R98 "Status", R99: the fallback the taker substituted is the address its `Negotiated` data show and
    /// the one stored for every later step, in place of its own primary of the `Started` data.
    #[test]
    fn the_substituted_fallback_is_the_stored_contract_from_negotiated_on() {
        mock_taker_contract_selection(OTHER_CONTRACT, Some(OLD_CONTRACT));
        for (maker_coin_contract, taker_coin_contract) in declared_with_one_new_contract() {
            let run = run_taker_negotiation(OTHER_CONTRACT, maker_coin_contract, taker_coin_contract, Some(true));

            for replied in replied_contracts(&run.published) {
                assert_eq!(replied, (OLD_CONTRACT.to_vec(), OLD_CONTRACT.to_vec()));
            }
            let (_, events) = run.answer.unwrap();
            let [event @ TakerSwapEvent::Negotiated(_)] = events.as_slice() else {
                panic!("the swap must negotiate, got {events:?}")
            };
            run.swap.apply_event(event.clone());
            let state = run.swap.r();
            let data = &state.data;
            assert_eq!(
                data.maker_coin_swap_contract_address,
                Some(OLD_CONTRACT.to_vec().into())
            );
            assert_eq!(
                data.taker_coin_swap_contract_address,
                Some(OLD_CONTRACT.to_vec().into())
            );
        }
    }

    /// CRD ch.51 R99 (taker without a fallback), T41: a maker contract the taker does not accept ends the swap at once
    /// with `NegotiateFailed`, and the taker sends no reply, for the maker coin and for the taker coin.
    #[test]
    fn taker_without_a_fallback_ends_on_an_unknown_maker_contract_without_a_reply() {
        mock_taker_contract_selection(OLD_CONTRACT, None);
        for (maker_coin_contract, taker_coin_contract) in declared_with_one_new_contract() {
            let run = run_taker_negotiation(OLD_CONTRACT, maker_coin_contract, taker_coin_contract, None);

            assert!(run.published.is_empty(), "no reply, got {:?}", run.published);
            let (next, events) = run.answer.unwrap();
            assert!(matches!(next, Some(TakerSwapCommand::Finish)), "{next:?}");
            assert!(
                matches!(events.as_slice(), [TakerSwapEvent::NegotiateFailed(_)]),
                "{events:?}"
            );
        }
    }

    /// CRD ch.51 R99, R26 check 7, T41: a taker fallback the maker does not know. The taker sends its fallback, the
    /// maker refuses, and the taker ends with `NegotiateFailed`, for the maker coin and for the taker coin.
    #[test]
    fn taker_ends_when_the_maker_refuses_its_fallback() {
        mock_taker_contract_selection(OLD_CONTRACT, Some(OTHER_CONTRACT));
        for (maker_coin_contract, taker_coin_contract) in declared_with_one_new_contract() {
            let run = run_taker_negotiation(OLD_CONTRACT, maker_coin_contract, taker_coin_contract, Some(false));

            let expected = if maker_coin_contract == NEW_CONTRACT {
                (OTHER_CONTRACT.to_vec(), OLD_CONTRACT.to_vec())
            } else {
                (OLD_CONTRACT.to_vec(), OTHER_CONTRACT.to_vec())
            };
            for replied in replied_contracts(&run.published) {
                assert_eq!(replied, expected);
            }
            let (next, events) = run.answer.unwrap();
            assert!(matches!(next, Some(TakerSwapCommand::Finish)), "{next:?}");
            match events.as_slice() {
                [TakerSwapEvent::NegotiateFailed(error)] => {
                    assert!(format!("{error:?}").contains("negotiated = false"), "{error:?}")
                },
                other => panic!("the swap must end, got {other:?}"),
            }
        }
    }

    /// A stored record of the other role under the swap's uuid is refused when an event is saved, and the text of
    /// the refusal is the place, the two roles and the uuid, nothing else of the record (CRD ch.51 §51.6I (status
    /// note of 2026-12-07)). The stored record is not changed.
    #[test]
    fn saving_an_event_over_a_record_of_the_other_role_names_the_uuid_and_the_roles_only() {
        use crate::mm2::lp_swap::swap_rpc::terminal_report_tests::{record, Outcome, Role};
        use crate::mm2::lp_swap::{my_swap_file_path, my_swaps_dir};

        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let dbdir = std::env::temp_dir().join(format!("kdf-taker-record-role-{}", new_uuid()));
        let ctx = MmCtxBuilder::default()
            .with_conf(json!({"netid": 8762, "dbdir": dbdir.to_string_lossy()}))
            .with_secp256k1_key_pair(key_pair)
            .into_mm_arc();
        std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
        let swap = taker_swap_for_negotiation(ctx.clone());
        let stored = record(swap.uuid, Role::Maker, "RIN", "KMD", Outcome::Success, true);
        block_on(stored.save_to_db(&ctx)).unwrap();
        let stored_file = std::fs::read(my_swap_file_path(&ctx, &swap.uuid)).unwrap();

        let event = TakerSavedEvent {
            timestamp: 0,
            event: TakerSwapEvent::Finished,
        };
        let Err(text) = block_on(save_my_taker_swap_event(&ctx, &swap, event)) else {
            panic!("a record of the other role is refused");
        };

        let roles_and_uuid = format!(
            "] Expected SavedSwap::Taker, got SavedSwap::Maker for the swap {}",
            swap.uuid
        );
        let place = text.strip_suffix(roles_and_uuid.as_str()).unwrap_or_default();
        let line = place.strip_prefix("taker_swap:").unwrap_or_default();
        assert!(
            !line.is_empty() && line.chars().all(|c| c.is_ascii_digit()),
            "the text is the place, the two roles and the uuid"
        );
        assert!(
            std::fs::read(my_swap_file_path(&ctx, &swap.uuid)).unwrap() == stored_file,
            "the stored record is unchanged"
        );
        std::fs::remove_dir_all(&dbdir).ok();
    }

    // ---------------------------------------------------------------------------------------------
    // CRD ch.39 R39.5.13 / T39.5.f: the refund stage retries a refund the node rejected as non-final.
    // ---------------------------------------------------------------------------------------------

    /// How many commands the swap published on the P2P layer so far.
    fn published_count(
        rx: &mut futures::channel::mpsc::Receiver<mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd>,
    ) -> usize {
        let mut n = 0;
        while rx.try_recv().is_ok() {
            n += 1;
        }
        n
    }

    /// A maker swap whose payment is known and whose lock time passed `lock_age_secs` ago, so its refund
    /// deadline (lock time + 3700 s) is `3700 - lock_age_secs` away.
    fn taker_swap_ready_to_refund(
        lock_age_secs: u64,
    ) -> (
        TakerSwap,
        futures::channel::mpsc::Receiver<mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd>,
    ) {
        let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
        {
            let mut w = taker_swap.w();
            w.taker_payment = Some(TransactionIdentifier {
                tx_hex: vec![1u8].into(),
                tx_hash: vec![2u8].into(),
                chain_refund: None,
            });
            w.data.taker_payment_lock = now_ms() / 1000 - lock_age_secs;
            w.secret_hash = crypto::secret_hash_algo::SecretHashAlgo::DHASH160
                .hash_secret(&MAKER_SECRET)
                .into();
        }
        // The refund is published on the P2P transaction-helper topic when it goes through; the
        // receiver shows what was published.
        let (tx, rx) = futures::channel::mpsc::channel(10);
        crate::mm2::lp_network::P2PContext::new(tx).store_to_mm_arc(&taker_swap.ctx);
        // The refund chain asks the chain about the payment (CRD ch.51 R31a); by default nothing is found.
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        (taker_swap, rx)
    }

    const NON_FINAL_TEXT: &str = "lightwalletd rejected the transaction (code 64): non-final";
    const SCRIPT_FAILURE_TEXT: &str =
        "lightwalletd rejected the transaction (code 16): mandatory-script-verify-flag-failed";

    /// What the shielded coin does with a rejection text: the node's text for a non-final one, nothing else.
    fn mock_shielded_rejection_recognition() {
        TestCoin::retriable_refund_rejection.mock_safe(|_, text| {
            MockResult::Return(text.to_lowercase().contains("non-final").then(|| text.to_owned()))
        });
    }

    fn mock_gate_open_counting(calls: &'static std::sync::atomic::AtomicUsize) {
        TestCoin::can_refund_htlc.mock_safe(move |_, _| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(CanRefundHtlc::CanRefundNow)))
        });
    }

    /// Answers the first `rejections` refund attempts with `text`, the next one with a refund transaction.
    fn mock_refund_rejected_then_accepted(
        rejections: usize,
        text: &'static str,
        sends: &'static std::sync::atomic::AtomicUsize,
    ) {
        TestCoin::send_taker_refunds_payment.mock_safe(move |_, _, _, _, _, _, _| {
            let attempt = sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let answer: coins::TransactionFut = if attempt < rejections {
                Box::new(futures01::future::err(coins::TransactionErr::Plain(text.to_owned())))
            } else {
                Box::new(futures01::future::ok(eth_tx_for_test().into()))
            };
            MockResult::Return(answer)
        });
    }

    fn is_refund_failed(events: &[TakerSwapEvent]) -> bool {
        matches!(events, [TakerSwapEvent::TakerPaymentRefundFailed(_)])
    }

    /// The refund chain's waits shortened for a test: no floor on a wait step and a look at the chain after
    /// every step.
    fn fast_pacing() -> RefundPacing {
        RefundPacing {
            non_final_retry_secs: 0.01,
            max_wait_step_secs: 0.01,
            min_wait_step_secs: 0.,
            chain_look_interval_secs: 0.,
            chain_look_timeout_secs: 5.,
            now_secs: clock_secs,
        }
    }

    #[test]
    fn the_undetermined_deadline_is_the_later_of_the_refund_deadline_and_an_hour_after_the_first_chance() {
        // No chance to act yet: no cap.
        assert_eq!(undetermined_refund_deadline(10_000, None), None);
        // The first chance came after the lock: its hour is the later one.
        assert_eq!(undetermined_refund_deadline(10_000, Some(9_000)), Some(12_700));
        // The first chance came early: the refund deadline is the later one.
        assert_eq!(undetermined_refund_deadline(10_000, Some(5_000)), Some(10_000));
        assert_eq!(undetermined_refund_deadline(10_000, Some(6_300)), Some(10_000));
        assert_eq!(undetermined_refund_deadline(10_000, Some(6_301)), Some(10_001));
    }

    thread_local! {
        /// The clock of the tests that count the cap of an undetermined look or gate (seconds since the epoch).
        static TEST_NOW: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    fn test_clock() -> u64 { TEST_NOW.with(std::cell::Cell::get) }

    /// Starts the test clock at the real time and returns that time.
    fn start_test_clock() -> u64 {
        let now = now_ms() / 1000;
        TEST_NOW.with(|c| c.set(now));
        now
    }

    /// Every undetermined answer of a mocked read takes this long on the test clock.
    const UNDETERMINED_ANSWER_SECS: u64 = 1_000;

    fn advance_test_clock(secs: u64) { TEST_NOW.with(|c| c.set(c.get() + secs)); }

    /// [`fast_pacing`] with the cap counted on the test clock.
    fn cap_pacing() -> RefundPacing {
        RefundPacing {
            now_secs: test_clock,
            ..fast_pacing()
        }
    }

    #[test]
    fn a_non_final_rejection_is_retried_through_the_gate_and_the_next_success_refunds() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static GATES: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_shielded_rejection_recognition();
        mock_gate_open_counting(&GATES);
        mock_refund_rejected_then_accepted(2, NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(
            SENDS.load(Ordering::SeqCst),
            3,
            "two rejections and the refund that went through"
        );
        assert_eq!(
            published_count(&mut published),
            1,
            "only the refund that went through is published"
        );
        assert_eq!(
            GATES.load(Ordering::SeqCst),
            3,
            "every attempt goes back through the gate"
        );
    }

    #[test]
    fn a_script_failure_rejection_is_terminal() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_shielded_rejection_recognition();
        mock_refund_rejected_then_accepted(usize::MAX, SCRIPT_FAILURE_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        assert_eq!(published_count(&mut published), 0);
    }

    #[test]
    fn a_non_final_rejection_after_the_refund_deadline_is_terminal() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        // The lock time passed 3701 s ago: the deadline (lock time + 3700 s) has passed.
        let (taker_swap, mut published) = taker_swap_ready_to_refund(3_701);
        mock_shielded_rejection_recognition();
        mock_refund_rejected_then_accepted(usize::MAX, NON_FINAL_TEXT, &SENDS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        assert_eq!(published_count(&mut published), 0);
    }

    #[test]
    fn a_coin_without_a_retriable_rejection_ends_the_swap_on_a_non_final_rejection() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        // The coin keeps the default of the trait, which retries nothing, as every coin outside the shielded coin
        // and the UTXO family does.
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_refund_rejected_then_accepted(usize::MAX, NON_FINAL_TEXT, &SENDS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        assert_eq!(published_count(&mut published), 0);
    }

    /// A non-final rejection as an Electrum server relays it for a UTXO-family coin (CRD ch.51 R88 item 3).
    const UTXO_NON_FINAL_TEXT: &str = "JsonRpcError { request: \"blockchain.transaction.broadcast\", error: \
         Response(\"electrum1.example:50002\", Object({\"code\": Number(1), \"message\": String(\"the \
         transaction was rejected by network rules.\\n\\nnon-final (code 64)\\n[0100]\")})) }";

    /// What a UTXO-family coin does with a rejection text: the shared classification of the coins crate.
    fn mock_utxo_family_rejection_recognition() {
        TestCoin::retriable_refund_rejection
            .mock_safe(|_, text| MockResult::Return(coins::utxo::utxo_common::non_final_rejection(text)));
    }

    #[test]
    fn a_utxo_family_non_final_rejection_is_retried_and_the_next_success_refunds() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static GATES: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_utxo_family_rejection_recognition();
        mock_gate_open_counting(&GATES);
        mock_refund_rejected_then_accepted(1, UTXO_NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(
            SENDS.load(Ordering::SeqCst),
            2,
            "one rejection and the refund that went through"
        );
        assert_eq!(
            published_count(&mut published),
            1,
            "only the refund that went through is published"
        );
        assert_eq!(GATES.load(Ordering::SeqCst), 2, "the retry goes back through the gate");
    }

    #[test]
    fn a_utxo_family_non_final_rejection_still_given_at_the_refund_deadline_is_terminal() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        // The lock time passed 3699 s ago: the deadline (lock time + 3700 s) comes within a second, so the
        // rejection is retried until then and the one given at the deadline ends the chain.
        let (taker_swap, mut published) = taker_swap_ready_to_refund(3_699);
        mock_utxo_family_rejection_recognition();
        mock_refund_rejected_then_accepted(usize::MAX, UTXO_NON_FINAL_TEXT, &SENDS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(is_refund_failed(&events), "{events:?}");
        assert!(
            SENDS.load(Ordering::SeqCst) >= 2,
            "retried before the deadline: {} attempts",
            SENDS.load(Ordering::SeqCst)
        );
        assert_eq!(published_count(&mut published), 0, "no rejected refund is published");
    }

    /// What a TRON coin does with a refund's error: the classification of the coins crate (CRD ch.51 R100).
    fn mock_tron_refund_rejection_recognition() {
        TestCoin::retriable_refund_rejection
            .mock_safe(|_, text| MockResult::Return(coins::eth::tron::swap::watch::retriable_refund_rejection(text)));
    }

    /// The error of a TRON refund whose agreed payment state before it was undetermined: the core's text of the
    /// undetermined read, then the refund's own words.
    fn tron_refund_state_undetermined_text() -> &'static str {
        let text = format!(
            "{}; {}",
            coins::swap_evidence::undetermined("the nodes disagree", &["node-a.example", "node-b.example"]),
            coins::eth::tron::swap::watch::REFUND_STATE_UNDETERMINED
        );
        Box::leak(text.into_boxed_str())
    }

    /// CRD ch.51 R100, ch.39 R39.5.13: a TRON refund that signed nothing because the agreed payment state before it was
    /// undetermined goes back through the refund gate, and the next refund that goes through refunds.
    #[test]
    fn a_tron_refund_with_an_undetermined_state_read_is_retried_and_the_next_success_refunds() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static GATES: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_tron_refund_rejection_recognition();
        mock_gate_open_counting(&GATES);
        mock_refund_rejected_then_accepted(1, tron_refund_state_undetermined_text(), &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 2, "one undetermined read and the refund");
        assert_eq!(
            published_count(&mut published),
            1,
            "only the refund that went through is published"
        );
        assert_eq!(GATES.load(Ordering::SeqCst), 2, "the retry goes back through the gate");
    }

    const MAKER_SECRET: [u8; 32] = [7; 32];

    fn spent_by_the_maker() -> FoundSwapTxSpend { FoundSwapTxSpend::Spent(eth_tx_for_test().into()) }

    fn already_refunded() -> FoundSwapTxSpend { FoundSwapTxSpend::Refunded(eth_tx_for_test().into()) }

    /// The chain as the refund chain sees it (CRD ch.51 R31a): the first `quiet` searches find nothing, every
    /// later one finds `found`. The spend reveals [`MAKER_SECRET`].
    fn mock_chain(quiet: usize, found: fn() -> FoundSwapTxSpend, searches: &'static std::sync::atomic::AtomicUsize) {
        TestCoin::search_for_swap_tx_spend_my.mock_safe(move |_, _, _, _, _, _, _, _| {
            let search = searches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let answer = if search < quiet { None } else { Some(found()) };
            MockResult::Return(Box::pin(futures::future::ready(Ok(answer))))
        });
        TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Ok(MAKER_SECRET.to_vec())));
    }

    fn assert_goes_on_to_spend_the_maker_payment(
        next: Option<TakerSwapCommand>,
        events: &[TakerSwapEvent],
        taker_swap: &TakerSwap,
    ) {
        assert!(matches!(next, Some(TakerSwapCommand::SpendMakerPayment)), "{next:?}");
        let data = match events {
            [TakerSwapEvent::TakerPaymentSpent(data)] => data,
            other => panic!("expected the spend of the taker payment, got {other:?}"),
        };
        assert_eq!(data.secret, H256Json::from(MAKER_SECRET));
        // Applying the event arms the spend of the maker payment with the secret, as after R30's wait.
        taker_swap.apply_event(events[0].clone());
        assert_eq!(taker_swap.r().secret, H256Json::from(MAKER_SECRET));
        assert!(taker_swap.r().taker_payment_spend.is_some());
    }

    // CRD ch.18, status note of 2026-12-29 after D18.11.3: the wait for the chain's refund of the taker payment
    // (items 2, 3 and 5; tests 2, 3 and 5 of the note).

    fn chain_refund_of_the_test() -> coins::ChainRefund {
        coins::ChainRefund {
            htlc_id: "AB12CD34".to_owned(),
            closed_block: 321,
        }
    }

    fn refunded_by_the_chain() -> FoundSwapTxSpend {
        FoundSwapTxSpend::Refunded(
            coins::tendermint::CosmosTransaction::refund_by_chain(chain_refund_of_the_test()).into(),
        )
    }

    /// The identifier a refund by the chain is recorded with: the empty placeholder and the member `chain_refund`.
    fn chain_refund_identifier() -> TransactionIdentifier {
        let placeholder: coins::TransactionEnum =
            coins::tendermint::CosmosTransaction::refund_by_chain(chain_refund_of_the_test()).into();
        assert!(placeholder.tx_hex().is_empty());
        TransactionIdentifier {
            tx_hex: Vec::new().into(),
            tx_hash: placeholder.tx_hash(),
            chain_refund: Some(chain_refund_of_the_test()),
        }
    }

    type OwnLook = fn() -> Result<coins::OwnPaymentLook, String>;

    fn look_open() -> Result<coins::OwnPaymentLook, String> { Ok(coins::OwnPaymentLook::Open { overdue: false }) }

    fn look_open_overdue() -> Result<coins::OwnPaymentLook, String> {
        Ok(coins::OwnPaymentLook::Open { overdue: true })
    }

    fn look_refunded_by_the_chain() -> Result<coins::OwnPaymentLook, String> {
        Ok(coins::OwnPaymentLook::Settled(refunded_by_the_chain()))
    }

    /// A taker coin that refunds its payments by the chain: its own-payment look answers `answers[n]` at the n-th look
    /// and the last entry after that. The polling interval is short.
    fn mock_chain_refunding_coin(answers: &'static [OwnLook], looks: &'static std::sync::atomic::AtomicUsize) {
        TestCoin::refunds_own_payment_by_chain.mock_safe(|_| MockResult::Return(true));
        TestCoin::chain_refund_poll_secs.mock_safe(|_| MockResult::Return(0.01));
        TestCoin::look_at_own_payment_for_chain_refund.mock_safe(move |_, _, _| {
            let look = looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let answer = answers[look.min(answers.len() - 1)]();
            MockResult::Return(Box::pin(futures::future::ready(answer)))
        });
    }

    /// Test 2 and test 5 of the note, `Refunded`: a payment the chain refunded, also while the node was off, ends the
    /// step at once with the event of item 3 (the first look on entry), without the gate or a send, whatever the
    /// lock time (the base and the multiplied lock both).
    #[test]
    fn the_taker_records_the_refund_of_the_chain_at_once_under_both_lock_choices() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 1] = [look_open];
        for lock_ahead_secs in [600, 2_400] {
            SEARCHES.store(0, Ordering::SeqCst);
            let (taker_swap, mut published) = taker_swap_ready_to_refund(0);
            taker_swap.w().data.taker_payment_lock = now_ms() / 1000 + lock_ahead_secs;
            mock_chain(0, refunded_by_the_chain, &SEARCHES);
            mock_chain_refunding_coin(&ANSWERS, &LOOKS);
            mock_gate_open_counting(&GATES);
            mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

            let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

            assert!(matches!(next, Some(TakerSwapCommand::Finish)), "{next:?}");
            match events.as_slice() {
                [TakerSwapEvent::TakerPaymentRefunded(refund)] => {
                    assert_eq!(*refund, Some(chain_refund_identifier()))
                },
                other => panic!("expected the refund event of the chain, got {other:?}"),
            }
            assert_eq!(SEARCHES.load(Ordering::SeqCst), 1, "the state is read at once");
            assert_eq!(GATES.load(Ordering::SeqCst), 0, "the wall-clock gate is not asked");
            assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is sent");
            assert_eq!(published_count(&mut published), 0);
            taker_swap.apply_event(events[0].clone());
            assert_eq!(taker_swap.r().taker_payment_refund, Some(chain_refund_identifier()));
        }
    }

    /// Test 2 of the note, `Open`: the wait goes on while the HTLC is open and the chain is not past the expiry
    /// height and the grace blocks, and ends when the chain refunds it.
    #[test]
    fn the_taker_keeps_polling_an_open_htlc_until_the_chain_refunds_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 1] = [look_open];
        let (taker_swap, _published) = taker_swap_ready_to_refund(0);
        // The look on entry and the first poll find nothing; the second poll finds the refund.
        mock_chain(2, refunded_by_the_chain, &SEARCHES);
        mock_chain_refunding_coin(&ANSWERS, &LOOKS);
        mock_gate_open_counting(&GATES);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(Some(_))]),
            "{events:?}"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 3);
        assert_eq!(GATES.load(Ordering::SeqCst), 0);
    }

    /// Test 2 of the note, `Open` past the expiry height plus the grace blocks: the step gives up only when its own
    /// refund deadline has passed as well, and not before it.
    #[test]
    fn the_taker_gives_up_only_when_the_chain_is_past_the_grace_and_the_deadline_has_passed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static OVERDUE: [OwnLook; 1] = [look_open_overdue];
        static NOT_OVERDUE: [OwnLook; 1] = [look_open];

        // The deadline is 1000 s away: the chain is overdue and the step still waits.
        let (taker_swap, _published) = taker_swap_ready_to_refund(2_700);
        mock_chain(3, refunded_by_the_chain, &SEARCHES);
        mock_chain_refunding_coin(&OVERDUE, &LOOKS);
        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();
        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(Some(_))]),
            "{events:?}"
        );
        assert_eq!(
            SEARCHES.load(Ordering::SeqCst),
            4,
            "the overdue chain alone does not end the wait"
        );

        // Past the deadline and overdue: the refund-failed event.
        SEARCHES.store(0, Ordering::SeqCst);
        let (taker_swap, _published) = taker_swap_ready_to_refund(3_701);
        mock_chain(usize::MAX, refunded_by_the_chain, &SEARCHES);
        mock_chain_refunding_coin(&OVERDUE, &LOOKS);
        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();
        assert!(matches!(next, Some(TakerSwapCommand::Finish)), "{next:?}");
        match events.as_slice() {
            [TakerSwapEvent::TakerPaymentRefundFailed(failure)] => {
                assert!(failure.error.contains("The chain did not refund"), "{}", failure.error)
            },
            other => panic!("expected the failure, got {other:?}"),
        }

        // Past the deadline and not overdue: the wait goes on.
        SEARCHES.store(0, Ordering::SeqCst);
        let (taker_swap, _published) = taker_swap_ready_to_refund(3_701);
        mock_chain(3, refunded_by_the_chain, &SEARCHES);
        mock_chain_refunding_coin(&NOT_OVERDUE, &LOOKS);
        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();
        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(Some(_))]),
            "{events:?}"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 4);
    }

    /// Test 2 of the note, `Completed`: the maker claimed the taker payment while the wait runs; the swap takes the
    /// path it takes for any spend the look finds, and goes on to spend the maker payment.
    #[test]
    fn the_taker_finds_the_claim_while_waiting_for_the_chain_and_spends_the_maker_payment() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 1] = [look_open];
        let (taker_swap, _published) = taker_swap_ready_to_refund(0);
        mock_chain(2, spent_by_the_maker, &SEARCHES);
        mock_chain_refunding_coin(&ANSWERS, &LOOKS);
        mock_gate_open_counting(&GATES);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 3);
        assert_eq!(GATES.load(Ordering::SeqCst), 0);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    }

    /// The stand-in for a claim that the search did not find, as the Tendermint coin builds it from the secret of the
    /// module's record. The secret it carries is [`MAKER_SECRET`] (the mocked reading of every claim).
    fn claim_from_the_record() -> FoundSwapTxSpend {
        FoundSwapTxSpend::Spent(coins::tendermint::CosmosTransaction::claim_from_record(vec![1, 2, 3], vec![4]).into())
    }

    /// The identifier a claim from the record is recorded with: the empty placeholder, without a transaction.
    fn placeholder_identifier_of_the_claim() -> TransactionIdentifier {
        let FoundSwapTxSpend::Spent(claim) = claim_from_the_record() else {
            unreachable!()
        };
        let (tx_hex, tx_hash) = claim.record_claim_placeholder().expect("a claim from the record");
        assert!(tx_hex.is_empty());
        TransactionIdentifier {
            tx_hex: tx_hex.into(),
            tx_hash,
            chain_refund: None,
        }
    }

    /// Test 2 of the note: the own HTLC is `Completed` and the claim is not found, but the module's
    /// record holds the secret. The chain-refund wait takes the path of a found claim: `TakerPaymentSpent` with the
    /// secret and the empty placeholder, then the claim of the maker payment.
    #[test]
    fn the_taker_goes_on_with_the_secret_of_the_record_when_its_htlc_is_completed_and_the_claim_is_not_found() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 1] = [look_open];
        let (taker_swap, _published) = taker_swap_ready_to_refund(0);
        mock_chain(2, claim_from_the_record, &SEARCHES);
        mock_chain_refunding_coin(&ANSWERS, &LOOKS);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
        match events.as_slice() {
            [TakerSwapEvent::TakerPaymentSpent(data)] => {
                assert_eq!(data.transaction, placeholder_identifier_of_the_claim())
            },
            other => panic!("{other:?}"),
        }
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    }

    /// Test 6 and test 7: while the HTLC is `Completed` and the claim is not found and the
    /// record's secret is not usable, the search goes on past the cap of an undetermined read and past the refund
    /// deadline, and no refund-failed event is written; the claim found later takes the normal path.
    #[test]
    fn the_taker_keeps_searching_past_the_cap_while_its_htlc_is_completed_and_the_claim_is_not_found() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 1] = [look_open];
        // The lock time passed a day ago: the refund deadline and the cap of an undetermined read are long past.
        let (taker_swap, _published) = taker_swap_ready_to_refund(86_400 * 2);
        with_a_maker_payment(&taker_swap);
        start_test_clock();
        // The maker payment is neither refunded nor can it be refunded yet.
        maker_payment_search_answering(|| Ok(None));
        TestCoin::can_refund_htlc
            .mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(CanRefundHtlc::HaveToWait(10)))));
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            let search = SEARCHES.fetch_add(1, Ordering::SeqCst);
            let answer = if search < 6 {
                // Each answer takes 1,000 s on the test clock: six of them are past the cap of an hour.
                advance_test_clock(UNDETERMINED_ANSWER_SECS);
                Err(coins::swap_evidence::claim_unseen("ClaimHtlcTxNotFound"))
            } else {
                Ok(Some(spent_by_the_maker()))
            };
            MockResult::Return(Box::pin(futures::future::ready(answer)))
        });
        TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Ok(MAKER_SECRET.to_vec())));
        mock_chain_refunding_coin(&ANSWERS, &LOOKS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(cap_pacing())).unwrap();

        assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
        assert!(SEARCHES.load(Ordering::SeqCst) >= 7);
    }

    fn maker_payment_search_answering(answer: fn() -> Result<Option<FoundSwapTxSpend>, String>) {
        TestCoin::search_for_swap_tx_spend_other
            .mock_safe(move |_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(answer()))));
    }

    /// Mocks the taker's own search: six answers "claim shown, not found", each taking 1,000 s on the test clock,
    /// then the maker's claim.
    fn own_search_claim_not_found_six_times(searches: &'static std::sync::atomic::AtomicUsize) {
        use std::sync::atomic::Ordering;
        TestCoin::search_for_swap_tx_spend_my.mock_safe(move |_, _, _, _, _, _, _, _| {
            let answer = if searches.fetch_add(1, Ordering::SeqCst) < 6 {
                advance_test_clock(UNDETERMINED_ANSWER_SECS);
                Err(coins::swap_evidence::claim_unseen("ClaimHtlcTxNotFound"))
            } else {
                Ok(Some(spent_by_the_maker()))
            };
            MockResult::Return(Box::pin(futures::future::ready(answer)))
        });
    }

    fn with_a_maker_payment(taker_swap: &TakerSwap) {
        taker_swap.w().maker_payment = Some(TransactionIdentifier {
            tx_hex: vec![5u8].into(),
            tx_hash: vec![6u8].into(),
            chain_refund: None,
        });
    }

    fn refund_failed_text_of(events: &[TakerSwapEvent]) -> String {
        match events {
            [TakerSwapEvent::TakerPaymentRefundFailed(error)] => error.error.clone(),
            other => panic!("{other:?}"),
        }
    }

    /// N2: the own HTLC is claimed, no claim is found and no secret is usable; the search ends when the look at the
    /// maker payment finds its refund, whatever the gate says.
    #[test]
    fn the_search_for_an_unreadable_secret_ends_when_the_maker_payment_is_refunded() {
        use std::sync::atomic::AtomicUsize;
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 1] = [look_open];
        let (taker_swap, _published) = taker_swap_ready_to_refund(86_400 * 2);
        with_a_maker_payment(&taker_swap);
        start_test_clock();
        own_search_claim_not_found_six_times(&SEARCHES);
        maker_payment_search_answering(|| Ok(Some(FoundSwapTxSpend::Refunded(eth_tx_for_test().into()))));
        TestCoin::can_refund_htlc
            .mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(CanRefundHtlc::HaveToWait(10)))));
        mock_chain_refunding_coin(&ANSWERS, &LOOKS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(cap_pacing())).unwrap();

        let text = refund_failed_text_of(&events);
        assert!(
            text.ends_with(&claimed_secret_unread_text("ticker", "ticker")),
            "{text}"
        );
        assert!(text.contains("manual recovery applies"), "{text}");
    }

    /// N2: the maker coin's refund gate answers that the refund can be made now.
    #[test]
    fn the_search_for_an_unreadable_secret_ends_when_the_maker_refund_gate_opens() {
        use std::sync::atomic::AtomicUsize;
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 1] = [look_open];
        let (taker_swap, _published) = taker_swap_ready_to_refund(86_400 * 2);
        with_a_maker_payment(&taker_swap);
        start_test_clock();
        own_search_claim_not_found_six_times(&SEARCHES);
        maker_payment_search_answering(|| Ok(None));
        TestCoin::can_refund_htlc
            .mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(CanRefundHtlc::CanRefundNow))));
        mock_chain_refunding_coin(&ANSWERS, &LOOKS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(cap_pacing())).unwrap();

        assert!(refund_failed_text_of(&events).contains("has reached its refund time"));
    }

    /// N2: a gate that says to wait, or one that cannot be read, keeps the search going, past any time on the clock,
    /// until the claim is found.
    #[test]
    fn the_search_for_an_unreadable_secret_goes_on_while_the_maker_gate_waits_or_cannot_be_read() {
        use std::sync::atomic::AtomicUsize;
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 1] = [look_open];
        static WAITING: AtomicUsize = AtomicUsize::new(0);
        static UNREADABLE: AtomicUsize = AtomicUsize::new(0);
        for (searches, gate_waits) in [(&WAITING, true), (&UNREADABLE, false)] {
            let (taker_swap, _published) = taker_swap_ready_to_refund(86_400 * 2);
            with_a_maker_payment(&taker_swap);
            start_test_clock();
            own_search_claim_not_found_six_times(searches);
            maker_payment_search_answering(|| Ok(None));
            if gate_waits {
                TestCoin::can_refund_htlc.mock_safe(|_, _| {
                    MockResult::Return(Box::new(futures01::future::ok(CanRefundHtlc::HaveToWait(10))))
                });
            } else {
                TestCoin::can_refund_htlc.mock_safe(|_, _| {
                    MockResult::Return(Box::new(futures01::future::err("the node does not answer".to_owned())))
                });
            }
            TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Ok(MAKER_SECRET.to_vec())));
            mock_chain_refunding_coin(&ANSWERS, &LOOKS);

            let (next, events) = block_on(taker_swap.refund_taker_payment_paced(cap_pacing())).unwrap();

            assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
            assert!(searches.load(std::sync::atomic::Ordering::SeqCst) >= 7);
        }
    }

    /// A claim read from the HTLC record is named in a log line without a hash.
    #[test]
    fn a_claim_read_from_the_htlc_record_is_named_without_a_hash_in_the_text_of_a_line() {
        let FoundSwapTxSpend::Spent(claim) = claim_from_the_record() else {
            unreachable!()
        };
        assert_eq!(spend_in_text(&claim), "the claim read from the HTLC record");
        assert_eq!(
            spend_in_text(&eth_tx_for_test().into()),
            format!("{:02x}", eth_tx_for_test().tx_hash())
        );
    }

    /// The same read as any other undetermined look is still capped: only a claim that is shown and not found has no
    /// end by time.
    #[test]
    fn an_undetermined_look_that_is_not_a_claim_not_found_still_ends_at_the_cap() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 1] = [look_open];
        let (taker_swap, _published) = taker_swap_ready_to_refund(86_400 * 2);
        start_test_clock();
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            SEARCHES.fetch_add(1, Ordering::SeqCst);
            advance_test_clock(UNDETERMINED_ANSWER_SECS);
            MockResult::Return(Box::pin(futures::future::ready(Err(
                coins::swap_evidence::undetermined("the node does not answer", &[]),
            ))))
        });
        mock_chain_refunding_coin(&ANSWERS, &LOOKS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(cap_pacing())).unwrap();

        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefundFailed(_)]),
            "{events:?}"
        );
    }

    /// Test 3 of the note: the refund event round-trips with and without `chain_refund`, and a record with a null
    /// payload or without the member loads as before.
    #[test]
    fn the_taker_refund_event_round_trips_with_and_without_the_chain_refund() {
        let with = TakerSwapEvent::TakerPaymentRefunded(Some(chain_refund_identifier()));
        let json = serde_json::to_value(&with).unwrap();
        assert_eq!(json["type"], "TakerPaymentRefunded");
        assert_eq!(
            json["data"]["chain_refund"],
            serde_json::json!({ "htlc_id": "AB12CD34", "closed_block": 321 })
        );
        assert_eq!(json["data"]["tx_hex"], "");
        assert_eq!(
            json["data"]["tx_hash"],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(serde_json::from_value::<TakerSwapEvent>(json).unwrap(), with);

        let plain = TakerSwapEvent::TakerPaymentRefunded(Some(TransactionIdentifier::empty()));
        let json = serde_json::to_value(&plain).unwrap();
        assert!(json["data"].get("chain_refund").is_none(), "{json}");
        assert_eq!(serde_json::from_value::<TakerSwapEvent>(json).unwrap(), plain);

        let null_payload: TakerSwapEvent =
            serde_json::from_value(serde_json::json!({ "type": "TakerPaymentRefunded", "data": null })).unwrap();
        assert_eq!(null_payload, TakerSwapEvent::TakerPaymentRefunded(None));
    }

    /// T51.31a.1: a payment the maker spent before the refund chain starts is never refunded; the swap goes on
    /// to spend the maker payment.
    #[test]
    fn r31a_a_spend_found_on_entry_spends_the_maker_payment() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_chain(0, spent_by_the_maker, &SEARCHES);
        mock_gate_open_counting(&GATES);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 1);
        assert_eq!(GATES.load(Ordering::SeqCst), 0, "the refund gate is not reached");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is built");
        assert_eq!(published_count(&mut published), 0);
    }

    /// T51.31a.2: the wait for the lock time looks at the chain after each step and stops at a spend.
    #[test]
    fn r31a_a_spend_found_while_waiting_for_the_lock_time_spends_the_maker_payment() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        // On entry and after the first step nothing is spent; the second step finds the spend.
        mock_chain(2, spent_by_the_maker, &SEARCHES);
        // The refund wait reads the tip height between its sleeps (CRD ch.51 R79).
        TestCoin::current_block.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(700))));
        TestCoin::can_refund_htlc.mock_safe(|_, _| {
            GATES.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(CanRefundHtlc::HaveToWait(0))))
        });
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 3);
        assert_eq!(GATES.load(Ordering::SeqCst), 2);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    }

    /// T51.31a.7: a gate that answers "wait 0 s" again and again does not make the chain be searched on each
    /// step; within the look interval only the look on entry and the look before the refund are made, and the refund goes
    /// through.
    #[test]
    fn r31a_short_wait_steps_do_not_search_the_chain_each_time() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        mock_chain(usize::MAX, spent_by_the_maker, &SEARCHES);
        // The refund wait reads the tip height between its sleeps (CRD ch.51 R79).
        TestCoin::current_block.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(700))));
        TestCoin::can_refund_htlc.mock_safe(|_, _| {
            let answer = if GATES.fetch_add(1, Ordering::SeqCst) < 5 {
                CanRefundHtlc::HaveToWait(0)
            } else {
                CanRefundHtlc::CanRefundNow
            };
            MockResult::Return(Box::new(futures01::future::ok(answer)))
        });
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);
        let pacing = RefundPacing {
            chain_look_interval_secs: 3600.,
            ..fast_pacing()
        };

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(pacing)).unwrap();

        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(GATES.load(Ordering::SeqCst), 6);
        assert_eq!(
            SEARCHES.load(Ordering::SeqCst),
            2,
            "the look on entry and the look before the refund, none during the wait steps"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
    }

    /// CRD ch.51 §51.6G R100 item 3 and the cap: a search that fails leaves the look undetermined; no refund is
    /// sent, and at the cap the step ends with the refund failure that names the kind of failure.
    #[test]
    fn a_failed_search_holds_the_refund_until_the_cap_and_then_names_the_kind_of_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [ScriptedSearch; 2] = [
            Ok(None),
            Err("error sending request for url (http://node.example:443/)"),
        ];
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        start_test_clock();
        mock_scripted_single_search(&ANSWERS, &SEARCHES, &SENDS);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(cap_pacing())).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        assert!(is_refund_failed(&events), "{events:?}");
        // The coin gave a plain error: the event names the kind of failure, not the error text, and claims no cause.
        let text = format!("{events:?}");
        assert!(text.contains("(the search failed or did not finish)"), "{text}");
        assert!(!text.contains("node.example") && !text.contains("http"), "{text}");
        assert!(!text.contains("swap_evidence_node"), "{text}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        assert_eq!(published_count(&mut published), 0);
    }

    #[test]
    fn r31a_a_spend_without_a_readable_secret_leaves_the_refund_chain_as_it_was() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        mock_chain(0, spent_by_the_maker, &SEARCHES);
        TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Err("no secret in the spend".to_owned())));
        mock_refund_rejected_then_accepted(usize::MAX, SCRIPT_FAILURE_TEXT, &SENDS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(
            SEARCHES.load(Ordering::SeqCst),
            3,
            "on entry, before the refund and after the rejection"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn r31a_a_search_that_does_not_finish_is_undetermined_and_holds_the_refund_until_the_cap() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        start_test_clock();
        // The look on entry is answered; every later search does not finish within its bound.
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            let answer: std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<Option<FoundSwapTxSpend>, String>> + Send>,
            > = if SEARCHES.fetch_add(1, Ordering::SeqCst) == 0 {
                Box::pin(futures::future::ready(Ok(None)))
            } else {
                advance_test_clock(UNDETERMINED_ANSWER_SECS);
                Box::pin(futures::future::pending())
            };
            MockResult::Return(answer)
        });
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);
        let pacing = RefundPacing {
            chain_look_timeout_secs: 0.05,
            ..cap_pacing()
        };

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(pacing)).unwrap();

        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    }

    /// T51.31a.3: a terminal refund rejection asks the chain once more; the maker's spend found then replaces
    /// the refund failure, and the rejected refund is not published.
    #[test]
    fn r31a_a_rejected_refund_with_the_payment_spent_spends_the_maker_payment() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        // Nothing on entry and before the refund; the look after the rejection finds the spend.
        mock_chain(2, spent_by_the_maker, &SEARCHES);
        mock_refund_rejected_then_accepted(usize::MAX, SCRIPT_FAILURE_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
        assert_eq!(
            SEARCHES.load(Ordering::SeqCst),
            3,
            "on entry, before the refund and after the rejection"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        assert_eq!(published_count(&mut published), 0);
    }

    /// T51.31a.4: with nothing on chain the refund chain ends as before, after asking on entry, before the refund
    /// and after the rejection.
    #[test]
    fn r31a_nothing_on_chain_keeps_the_refund_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_chain(usize::MAX, spent_by_the_maker, &SEARCHES);
        mock_refund_rejected_then_accepted(usize::MAX, SCRIPT_FAILURE_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(
            SEARCHES.load(Ordering::SeqCst),
            3,
            "on entry, before the refund and after the rejection"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        assert_eq!(published_count(&mut published), 0);
    }

    /// T51.31a.5: a swap that has already recorded the spend of its payment (resumed after a failed spend of
    /// the maker payment) does not ask the chain and refunds as before, so it cannot go round again.
    #[test]
    fn r31a_a_recorded_spend_is_not_looked_for_again() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        taker_swap.w().taker_payment_spend = Some(TransactionIdentifier {
            tx_hex: vec![3u8].into(),
            tx_hash: vec![4u8].into(),
            chain_refund: None,
        });
        mock_chain(0, spent_by_the_maker, &SEARCHES);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 0);
    }

    /// T51.31a.6: a refund already on chain (a restart after it was broadcast) ends the swap as refunded
    /// without building another.
    #[test]
    fn r31a_a_refund_already_on_chain_ends_the_swap_as_refunded() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_chain(0, already_refunded, &SEARCHES);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        assert_eq!(published_count(&mut published), 0);
    }

    /// The agreed read of a payment that the swap contract shows refunded by this node while no agreeing node returned
    /// the refund's transaction (CRD ch.51, status note of 2026-12-19 after R118).
    fn refunded_without_its_tx() -> FoundSwapTxSpend { FoundSwapTxSpend::RefundedWithoutTx }

    /// Counts the confirmation waits the swap asks of its coins; each ends at once.
    fn mock_confirmation_waits_counting(waits: &'static std::sync::atomic::AtomicUsize) {
        TestCoin::wait_for_confirmations.mock_safe(move |_, _, _, _, _, _| {
            waits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(())))
        });
    }

    /// T81 item 2 and item 7 (the confirmation wait): the read agrees that the taker payment is refunded and no node
    /// returned the refund's transaction. The refund step ends with `TakerPaymentRefunded` and the empty transaction
    /// identifier of R14; it builds, sends and publishes nothing, and no confirmation wait takes the empty identifier.
    #[test]
    fn t81_the_taker_ends_refunded_with_the_empty_identifier_and_sends_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static WAITS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_chain(0, refunded_without_its_tx, &SEARCHES);
        mock_gate_open_counting(&GATES);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);
        mock_confirmation_waits_counting(&WAITS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)), "{next:?}");
        match events.as_slice() {
            [TakerSwapEvent::TakerPaymentRefunded(refund)] => {
                assert_eq!(*refund, Some(TransactionIdentifier::empty()))
            },
            other => panic!("expected the refund event with the empty identifier, got {other:?}"),
        }
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 1);
        assert_eq!(GATES.load(Ordering::SeqCst), 0, "the refund gate is not reached");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is built");
        assert_eq!(published_count(&mut published), 0);
        // The swap applies the event and ends: no confirmation wait is asked for the empty identifier.
        taker_swap.apply_event(events[0].clone());
        assert_eq!(
            taker_swap.r().taker_payment_refund,
            Some(TransactionIdentifier::empty())
        );
        assert_eq!(
            WAITS.load(Ordering::SeqCst),
            0,
            "no confirmation wait takes the empty identifier"
        );
    }

    /// T81 item 7: a saved taker swap whose refund event carries the empty identifier. `my_swap_status` shows the
    /// event with an empty `tx_hex` and `tx_hash`; the swap is read again as after a restart; `recover_funds_of_swap`
    /// answers as for a refunded swap and looks up, builds and sends nothing.
    #[test]
    fn t81_a_saved_taker_swap_with_the_empty_refund_is_shown_read_again_and_not_recovered() {
        use crate::mm2::lp_swap::my_swaps_dir;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static WAITS: AtomicUsize = AtomicUsize::new(0);
        let dbdir = std::env::temp_dir().join(format!("kdf-t81-taker-{}", Uuid::new_v4()));
        let ctx = MmCtxBuilder::default()
            .with_conf(json!({ "netid": 8762, "dbdir": dbdir.to_string_lossy() }))
            .with_secp256k1_key_pair(key_pair_from_seed(SEED).unwrap())
            .into_mm_arc();
        std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
        let mut saved: TakerSavedSwap = json::from_str(SAVED_WITH_TAKER_COIN_HTLC_PUB).unwrap();
        let finished = saved.events.pop().unwrap();
        assert!(matches!(finished.event, TakerSwapEvent::Finished));
        saved.events.push(TakerSavedEvent {
            timestamp: finished.timestamp,
            event: TakerSwapEvent::TakerPaymentRefunded(Some(TransactionIdentifier::empty())),
        });
        saved.events.push(finished);
        let saved = crate::mm2::lp_swap::recorded_by_taker(saved, &ctx);
        let uuid = saved.uuid;
        block_on(SavedSwap::Taker(saved).save_to_db(&ctx)).unwrap();

        let answer = block_on(crate::mm2::lp_swap::my_swap_status(
            ctx.clone(),
            json!({ "params": { "uuid": uuid } }),
        ))
        .unwrap();
        let body: Json = json::from_slice(answer.body()).unwrap();
        let refund = body["result"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["event"]["type"] == "TakerPaymentRefunded")
            .unwrap_or_else(|| panic!("no refund event in {body}"));
        assert_eq!(refund["event"]["data"], json!({ "tx_hex": "", "tx_hash": "" }));

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            SEARCHES.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
        });
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);
        mock_confirmation_waits_counting(&WAITS);
        let (swap, _) = block_on(TakerSwap::load_from_db_by_uuid(
            ctx.clone(),
            MmCoinEnum::Test(TestCoin::default()),
            MmCoinEnum::Test(TestCoin::default()),
            &uuid,
        ))
        .unwrap();
        assert_eq!(swap.r().taker_payment_refund, Some(TransactionIdentifier::empty()));

        let err = block_on(swap.recover_funds()).expect_err("a refunded swap is not recovered");
        assert!(err.contains("Taker payment is refunded"), "{err}");
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 0, "nothing is looked up");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "nothing is built or sent");
        assert_eq!(
            WAITS.load(Ordering::SeqCst),
            0,
            "no confirmation wait takes the empty identifier"
        );
    }

    /// T89 (CRD ch.51 §51.10A items 3.1 to 3.3): a saved taker swap of a reference node whose refund event has
    /// `"data": null`, with the payload of `WatcherMessageSent` and both fiat price members. `my_swap_status` shows
    /// them; the swap read again holds the payment as refunded, with the empty identifier of R14;
    /// `recover_funds_of_swap` answers as for a refunded swap and looks up, builds and sends nothing.
    #[test]
    fn t51_89_a_saved_taker_swap_with_a_null_refund_is_refunded_and_not_recovered() {
        use crate::mm2::lp_swap::my_swaps_dir;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static WAITS: AtomicUsize = AtomicUsize::new(0);
        let dbdir = std::env::temp_dir().join(format!("kdf-t51-89-taker-{}", Uuid::new_v4()));
        let ctx = MmCtxBuilder::default()
            .with_conf(json!({ "netid": 8762, "dbdir": dbdir.to_string_lossy() }))
            .with_secp256k1_key_pair(key_pair_from_seed(SEED).unwrap())
            .into_mm_arc();
        std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
        let mut saved: TakerSavedSwap = json::from_str(SAVED_WITH_TAKER_COIN_HTLC_PUB).unwrap();
        let finished = saved.events.pop().unwrap();
        assert!(matches!(finished.event, TakerSwapEvent::Finished));
        let saved = crate::mm2::lp_swap::recorded_by_taker(saved, &ctx);
        let uuid = saved.uuid;
        let mut record = json::to_value(SavedSwap::Taker(saved)).unwrap();
        let events = record["events"].as_array_mut().unwrap();
        let watcher = json!({ "type": "WatcherMessageSent", "data": [[1, 2, 3], null] });
        events.push(json!({ "timestamp": finished.timestamp, "event": watcher }));
        let refunded = json!({ "type": "TakerPaymentRefunded", "data": null });
        events.push(json!({ "timestamp": finished.timestamp, "event": refunded }));
        events.push(json!({ "timestamp": finished.timestamp, "event": { "type": "Finished" } }));
        record["maker_coin_usd_price"] = json!("0.5");
        record["taker_coin_usd_price"] = json!(null);
        let path = crate::mm2::lp_swap::my_swap_file_path(&ctx, &uuid);
        std::fs::write(path, json::to_vec(&record).unwrap()).unwrap();

        let answer = block_on(crate::mm2::lp_swap::my_swap_status(
            ctx.clone(),
            json!({ "params": { "uuid": uuid } }),
        ))
        .unwrap();
        let body: Json = json::from_slice(answer.body()).unwrap();
        let event_of = |name: &str| {
            body["result"]["events"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["event"]["type"] == name)
                .map(|e| e["event"].clone())
                .expect("the answer holds the event")
        };
        assert!(
            event_of("TakerPaymentRefunded").get("data") == Some(&Json::Null),
            "the answer shows the null payload"
        );
        assert!(
            event_of("WatcherMessageSent")["data"] == json!([[1, 2, 3], null]),
            "the answer shows the watcher payload"
        );
        assert!(
            body["result"]["maker_coin_usd_price"] == json!("0.5")
                && body["result"].get("taker_coin_usd_price") == Some(&Json::Null),
            "the answer shows the price members"
        );

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            SEARCHES.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
        });
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);
        mock_confirmation_waits_counting(&WAITS);
        let (swap, _) = block_on(TakerSwap::load_from_db_by_uuid(
            ctx.clone(),
            MmCoinEnum::Test(TestCoin::default()),
            MmCoinEnum::Test(TestCoin::default()),
            &uuid,
        ))
        .unwrap();
        assert!(
            swap.r().taker_payment_refund == Some(TransactionIdentifier::empty()),
            "the null refund marks the payment refunded"
        );

        let err = block_on(swap.recover_funds()).expect_err("a refunded swap is not recovered");
        assert!(
            err.contains("Taker payment is refunded"),
            "the answer of a refunded swap"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 0, "nothing is looked up");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "nothing is built or sent");
        assert_eq!(WAITS.load(Ordering::SeqCst), 0, "no confirmation wait is asked");
        let _ = std::fs::remove_dir_all(&dbdir);
    }

    /// The other servers of an Electrum-backed taker coin (CRD ch.51 R31a, status note of 2026-11-21): the first
    /// `quiet` asks find nothing, every later one finds `found`.
    fn mock_other_servers(
        quiet: usize,
        found: fn() -> FoundSwapTxSpend,
        asks: &'static std::sync::atomic::AtomicUsize,
    ) {
        TestCoin::search_for_swap_tx_spend_my_on_every_server.mock_safe(move |_, _, _, _, _, _| {
            let ask = asks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let answer = if ask < quiet { None } else { Some(found()) };
            MockResult::Return(Box::pin(futures::future::ready(answer)))
        });
    }

    /// [`mock_other_servers`] whose findings take [`UNDETERMINED_ANSWER_SECS`] on the test clock, so the cap of
    /// the undetermined looks they cause is reached.
    fn mock_other_servers_advancing_the_clock(
        quiet: usize,
        found: fn() -> FoundSwapTxSpend,
        asks: &'static std::sync::atomic::AtomicUsize,
    ) {
        TestCoin::search_for_swap_tx_spend_my_on_every_server.mock_safe(move |_, _, _, _, _, _| {
            let ask = asks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let answer = if ask < quiet {
                None
            } else {
                advance_test_clock(UNDETERMINED_ANSWER_SECS);
                Some(found())
            };
            MockResult::Return(Box::pin(futures::future::ready(answer)))
        });
    }

    /// The single search of the coin ends without an answer: it fails, or finds nothing.
    fn mock_single_search_without_an_answer(fails: bool, searches: &'static std::sync::atomic::AtomicUsize) {
        TestCoin::search_for_swap_tx_spend_my.mock_safe(move |_, _, _, _, _, _, _, _| {
            searches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let answer = if fails {
                Err("the server answered an error".to_owned())
            } else {
                Ok(None)
            };
            MockResult::Return(Box::pin(futures::future::ready(answer)))
        });
        TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Ok(MAKER_SECRET.to_vec())));
    }

    /// T34.1: a spend another server holds is found when the single search fails or finds nothing: the look on
    /// entry emits the spend, no refund is built.
    #[test]
    fn r31a_the_look_on_entry_asks_every_server_when_the_search_has_no_answer() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for (fails, case) in [(true, "the search fails"), (false, "the search finds nothing")] {
            static SEARCHES: AtomicUsize = AtomicUsize::new(0);
            static ASKS: AtomicUsize = AtomicUsize::new(0);
            static GATES: AtomicUsize = AtomicUsize::new(0);
            static SENDS: AtomicUsize = AtomicUsize::new(0);
            for counter in [&SEARCHES, &ASKS, &GATES, &SENDS] {
                counter.store(0, Ordering::SeqCst);
            }
            let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
            mock_single_search_without_an_answer(fails, &SEARCHES);
            mock_other_servers(0, spent_by_the_maker, &ASKS);
            mock_gate_open_counting(&GATES);
            mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

            let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

            assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
            assert_eq!(SEARCHES.load(Ordering::SeqCst), 1, "{case}");
            assert_eq!(ASKS.load(Ordering::SeqCst), 1, "{case}");
            assert_eq!(
                GATES.load(Ordering::SeqCst),
                0,
                "{case}: the refund gate is not reached"
            );
            assert_eq!(SENDS.load(Ordering::SeqCst), 0, "{case}: no refund is built");
            assert_eq!(published_count(&mut published), 0, "{case}");
        }
    }

    /// T34.1 (the bound): a single search that does not finish within its bound is followed by the search on
    /// every server, with a bound of its own.
    #[test]
    fn r31a_a_single_search_that_does_not_finish_is_followed_by_the_search_on_every_server() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static ASKS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            MockResult::Return(Box::pin(futures::future::pending::<
                Result<Option<FoundSwapTxSpend>, String>,
            >()))
        });
        TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Ok(MAKER_SECRET.to_vec())));
        mock_other_servers(0, spent_by_the_maker, &ASKS);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);
        let pacing = RefundPacing {
            chain_look_timeout_secs: 0.05,
            ..fast_pacing()
        };

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(pacing)).unwrap();

        assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
        assert_eq!(ASKS.load(Ordering::SeqCst), 1);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    }

    /// T34.2: the same after a refund rejected for a terminal reason; the rejected refund is not published.
    #[test]
    fn r31a_the_look_after_a_rejected_refund_asks_every_server() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static ASKS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_single_search_without_an_answer(false, &SEARCHES);
        // Nothing on entry and before the refund; the spend is found by the look after the rejection.
        mock_other_servers(2, spent_by_the_maker, &ASKS);
        mock_refund_rejected_then_accepted(usize::MAX, SCRIPT_FAILURE_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
        assert_eq!(
            SEARCHES.load(Ordering::SeqCst),
            3,
            "on entry, before the refund and after the rejection"
        );
        assert_eq!(ASKS.load(Ordering::SeqCst), 3);
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        assert_eq!(published_count(&mut published), 0);
    }

    /// T34.3 with CRD ch.51 §51.6G R100 item 3: a refund that only one server shows is not acted on; the step
    /// waits, and the look whose own search agrees on the refund ends the chain as refunded.
    #[test]
    fn r100_a_refund_found_by_one_server_waits_until_the_coins_own_search_agrees() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static ASKS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [ScriptedSearch; 2] = [Err("undetermined"), Ok(Some(already_refunded))];
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_scripted_single_search(&ANSWERS, &SEARCHES, &SENDS);
        mock_other_servers(0, already_refunded, &ASKS);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 2, "the first look waited");
        assert_eq!(ASKS.load(Ordering::SeqCst), 1, "only the first look asked every server");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is built");
        assert_eq!(published_count(&mut published), 0);
    }

    /// What the refund step does when every look is `Undetermined` until the cap: no refund is built, nothing
    /// is recorded as refunded, and the step ends with the refund failure that names the fix.
    fn assert_waits_until_the_cap_without_a_refund(
        taker_swap: &TakerSwap,
        sends: &'static std::sync::atomic::AtomicUsize,
        published: &mut futures::channel::mpsc::Receiver<mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd>,
    ) {
        start_test_clock();
        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(cap_pacing())).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        assert!(is_refund_failed(&events), "{events:?}");
        assert!(format!("{events:?}").contains("swap_evidence_node"), "{events:?}");
        assert_eq!(sends.load(std::sync::atomic::Ordering::SeqCst), 0, "no refund is built");
        assert_eq!(published_count(published), 0);
    }

    /// A refund that one server shows, while the coin's own search found nothing, is not acted on.
    #[test]
    fn r100_a_refund_found_by_one_server_after_a_determined_none_waits() {
        use std::sync::atomic::AtomicUsize;
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static ASKS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_single_search_without_an_answer(false, &SEARCHES);
        // No server shows the refund on entry; the look before the refund does.
        mock_other_servers_advancing_the_clock(1, already_refunded, &ASKS);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        assert_waits_until_the_cap_without_a_refund(&taker_swap, &SENDS, &mut published);
    }

    /// A spend whose secret does not match the swap's hash, shown by one server while the coin's own search is
    /// undetermined, is not used: the step waits and builds no refund.
    #[test]
    fn r100_a_spend_with_a_non_matching_secret_found_by_one_server_waits_after_an_undetermined_search() {
        use std::sync::atomic::AtomicUsize;
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static ASKS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [ScriptedSearch; 2] = [Ok(None), Err("undetermined")];
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_scripted_single_search(&ANSWERS, &SEARCHES, &SENDS);
        mock_other_servers_advancing_the_clock(1, spent_by_the_maker, &ASKS);
        TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Ok(vec![9u8; 32])));
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        assert_waits_until_the_cap_without_a_refund(&taker_swap, &SENDS, &mut published);
    }

    /// T34.4 (a spend whose secret cannot be read) with R100 item 3: a spend that one server shows and whose
    /// secret cannot be read, while the coin's own search found nothing, is not used and does not let the refund
    /// go: the step waits.
    #[test]
    fn r100_a_spend_without_a_readable_secret_found_by_one_server_waits_after_a_determined_none() {
        use std::sync::atomic::AtomicUsize;
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static ASKS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_single_search_without_an_answer(false, &SEARCHES);
        mock_other_servers_advancing_the_clock(1, spent_by_the_maker, &ASKS);
        TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Err("no secret in the spend".to_owned())));
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        assert_waits_until_the_cap_without_a_refund(&taker_swap, &SENDS, &mut published);
    }

    /// T34.4: when every server fails, does not answer within the shared bound or finds nothing, the chain
    /// continues as R31 states: here a terminal rejection ends in the refund failure, and an accepted refund
    /// goes through.
    #[test]
    fn r31a_when_no_server_finds_anything_the_chain_continues_as_before() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static ASKS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        // Nothing found anywhere.
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_single_search_without_an_answer(false, &SEARCHES);
        mock_other_servers(usize::MAX, spent_by_the_maker, &ASKS);
        mock_refund_rejected_then_accepted(usize::MAX, SCRIPT_FAILURE_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(
            ASKS.load(Ordering::SeqCst),
            3,
            "on entry, before the refund and after the rejection"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        assert_eq!(published_count(&mut published), 0);

        // The servers do not answer within the shared bound: the same, and the bound is the look's.
        SENDS.store(0, Ordering::SeqCst);
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        TestCoin::search_for_swap_tx_spend_my_on_every_server.mock_safe(|_, _, _, _, _, _| {
            MockResult::Return(Box::pin(futures::future::pending::<Option<FoundSwapTxSpend>>()))
        });
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);
        let pacing = RefundPacing {
            chain_look_timeout_secs: 0.05,
            ..fast_pacing()
        };

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(pacing)).unwrap();

        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
    }

    /// T34.5: a coin that is not Electrum-backed (the test coin keeps the default of the trait: no other
    /// source) makes its single search only.
    #[test]
    fn r31a_a_coin_without_electrum_makes_its_single_search_only() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        mock_single_search_without_an_answer(false, &SEARCHES);
        mock_refund_rejected_then_accepted(usize::MAX, SCRIPT_FAILURE_TEXT, &SENDS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(
            SEARCHES.load(Ordering::SeqCst),
            3,
            "on entry, before the refund and after the rejection, one search each"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
    }

    // ---------------------------------------------------------------------------------------------
    // CRD ch.51 §51.6G R100 items 3 and 9, T42: the refund chain waits on an undetermined look.
    // ---------------------------------------------------------------------------------------------

    /// One answer of the scripted single search: a spend (or none) or an error text ("undetermined" stands for
    /// an undetermined read).
    type ScriptedSearch = Result<Option<fn() -> FoundSwapTxSpend>, &'static str>;

    fn undetermined_read() -> String {
        coins::swap_evidence::undetermined("the nodes differ", &["node-a.test", "node-b.test"])
    }

    /// The single search answers `answers[i]` on its i-th call (the last one afterwards); an answer of `Err` is
    /// returned as the text. While it answers an error, `sends` must still be zero.
    fn mock_scripted_single_search(
        answers: &'static [ScriptedSearch],
        searches: &'static std::sync::atomic::AtomicUsize,
        sends: &'static std::sync::atomic::AtomicUsize,
    ) {
        TestCoin::search_for_swap_tx_spend_my.mock_safe(move |_, _, _, _, _, _, _, _| {
            let call = searches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let answer = match &answers[call.min(answers.len() - 1)] {
                Ok(found) => Ok(found.map(|f| f())),
                Err(text) if *text == "undetermined" => Err(undetermined_read()),
                Err(text) => Err((*text).to_owned()),
            };
            if answer.is_err() {
                assert_eq!(
                    sends.load(std::sync::atomic::Ordering::SeqCst),
                    0,
                    "no refund while the look is undetermined"
                );
                advance_test_clock(UNDETERMINED_ANSWER_SECS);
            }
            MockResult::Return(Box::pin(futures::future::ready(answer)))
        });
        TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Ok(MAKER_SECRET.to_vec())));
    }

    /// T42 "differ -> wait", "agree -> go on": an undetermined look on entry sends no refund; once the look is a
    /// determined "not spent" the refund is sent.
    #[test]
    fn r100_an_undetermined_look_on_entry_waits_and_the_refund_follows_a_determined_not_spent() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [ScriptedSearch; 4] = [Err("undetermined"), Err("undetermined"), Err("undetermined"), Ok(None)];
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_scripted_single_search(&ANSWERS, &SEARCHES, &SENDS);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(
            SEARCHES.load(Ordering::SeqCst),
            5,
            "three undetermined looks, the determined one on entry, the look before the refund"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        assert_eq!(published_count(&mut published), 1);
    }

    /// A secret proven by its hash is used on one answer: the search on every server finds a spend while the
    /// single search stays undetermined, and the swap claims the maker payment.
    #[test]
    fn r100_a_spend_found_on_one_answer_is_used_while_the_single_search_is_undetermined() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static ASKS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [ScriptedSearch; 1] = [Err("undetermined")];
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        mock_scripted_single_search(&ANSWERS, &SEARCHES, &SENDS);
        mock_other_servers(0, spent_by_the_maker, &ASKS);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        assert_eq!(published_count(&mut published), 0);
    }

    /// A single search that finds a spend is used on that one answer as well.
    #[test]
    fn r100_a_spend_found_by_the_single_search_is_used() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [ScriptedSearch; 1] = [Ok(Some(spent_by_the_maker))];
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        mock_scripted_single_search(&ANSWERS, &SEARCHES, &SENDS);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    }

    /// The gate opens (`CanRefundNow`) while the look is undetermined: no refund until the look is a determined
    /// "not spent".
    #[test]
    fn r100_an_open_gate_with_an_undetermined_look_sends_no_refund() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        // The look on entry is determined; the look before the refund is undetermined twice.
        static ANSWERS: [ScriptedSearch; 4] = [Ok(None), Err("undetermined"), Err("undetermined"), Ok(None)];
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        mock_scripted_single_search(&ANSWERS, &SEARCHES, &SENDS);
        mock_gate_open_counting(&GATES);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 4);
        assert_eq!(GATES.load(Ordering::SeqCst), 1);
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
    }

    /// A search error that is not an undetermined read holds the refund as well.
    #[test]
    fn r100_a_plain_search_error_holds_the_refund_too() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [ScriptedSearch; 3] = [
            Err("the server answered an error"),
            Err("the server answered an error"),
            Ok(None),
        ];
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        mock_scripted_single_search(&ANSWERS, &SEARCHES, &SENDS);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
    }

    /// A refund rejected for a reason that ends the chain is followed by a look; while the look is undetermined
    /// the refund failure is not emitted, and the spend it finds later is acted on.
    #[test]
    fn r100_a_rejected_refund_with_an_undetermined_look_does_not_end_the_swap() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        // Entry and before the refund: nothing; after the rejection: undetermined twice, then the spend.
        static ANSWERS: [ScriptedSearch; 5] = [
            Ok(None),
            Ok(None),
            Err("undetermined"),
            Err("undetermined"),
            Ok(Some(spent_by_the_maker)),
        ];
        let (taker_swap, mut published) = taker_swap_ready_to_refund(100);
        // The one rejected attempt is counted by `SENDS`, so the search mock's check of "no refund while
        // undetermined" reads a counter that stays at zero.
        static NO_SENDS: AtomicUsize = AtomicUsize::new(0);
        mock_scripted_single_search(&ANSWERS, &SEARCHES, &NO_SENDS);
        mock_refund_rejected_then_accepted(usize::MAX, SCRIPT_FAILURE_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 5);
        assert_eq!(SENDS.load(Ordering::SeqCst), 1, "the one rejected attempt");
        assert_eq!(published_count(&mut published), 0);
    }

    /// An undetermined look after a rejected refund ends, at the cap, with the refund failure that names the
    /// cause and the fix.
    #[test]
    fn r100_an_undetermined_look_after_a_rejection_ends_at_the_cap_with_the_fix_text() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static NO_SENDS: AtomicUsize = AtomicUsize::new(0);
        // Entry and before the refund: nothing; after the rejection: undetermined for good.
        static ANSWERS: [ScriptedSearch; 3] = [Ok(None), Ok(None), Err("undetermined")];
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        start_test_clock();
        mock_scripted_single_search(&ANSWERS, &SEARCHES, &NO_SENDS);
        mock_refund_rejected_then_accepted(usize::MAX, SCRIPT_FAILURE_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(cap_pacing())).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        let text = match events.as_slice() {
            [TakerSwapEvent::TakerPaymentRefundFailed(text)] => format!("{text:?}"),
            other => panic!("expected the refund failure, got {other:?}"),
        };
        assert!(text.contains("swap_evidence_node"), "{text}");
        assert!(text.contains("recover_funds_of_swap"), "{text}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 1, "the one rejected attempt");
    }

    /// Runs the refund step of a swap with a record of its own, whose refund send ends with `err`. The look on entry
    /// and the look before the send find nothing; the look after the send answers `after_the_send`, as often as it is
    /// asked. Returns what follows the step, its events and the entries of the record.
    fn refund_step_whose_send_fails(
        err: coins::TransactionErr,
        after_the_send: fn() -> Result<Option<FoundSwapTxSpend>, String>,
    ) -> (Option<TakerSwapCommand>, Vec<TakerSwapEvent>, Vec<RecoveryEntry>) {
        use std::sync::atomic::{AtomicBool, Ordering};
        let sent: &'static AtomicBool = Box::leak(Box::default());
        let (mut taker_swap, _published) = taker_swap_ready_to_refund(100);
        let dbdir = recovery_stage_two::with_a_record_of_its_own(&mut taker_swap);
        start_test_clock();
        TestCoin::search_for_swap_tx_spend_my.mock_safe(move |_, _, _, _, _, _, _, _| {
            let answer = if sent.load(Ordering::SeqCst) {
                advance_test_clock(UNDETERMINED_ANSWER_SECS);
                after_the_send()
            } else {
                Ok(None)
            };
            MockResult::Return(Box::pin(futures::future::ready(answer)))
        });
        TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Ok(MAKER_SECRET.to_vec())));
        TestCoin::send_taker_refunds_payment.mock_safe(move |_, _, _, _, _, _, _| {
            assert!(!sent.swap(true, Ordering::SeqCst), "the refund is sent once");
            MockResult::Return(Box::new(futures01::future::err(err.clone())))
        });
        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(cap_pacing())).unwrap();
        let entries = recovery_stage_two::entries_of(&taker_swap);
        std::fs::remove_dir_all(dbdir).ok();
        (next, events, entries)
    }

    fn refund_error_with_its_tx() -> coins::TransactionErr {
        coins::TransactionErr::TxRecoverable(eth_tx_for_test().into(), "the node did not answer".to_owned())
    }

    /// CRD ch.51 R118: a refund send failed and kept its transaction, and the look after it stays undetermined until
    /// its cap. The step ends with the refund failure, which holds no transaction, and the record gets one entry with
    /// the kept transaction and the text of that event.
    #[test]
    fn r118_a_look_that_ends_at_its_cap_after_a_failed_refund_records_the_kept_transaction() {
        use crate::mm2::lp_swap::recovery_record::RecoveryOrigin;

        let (next, events, entries) =
            refund_step_whose_send_fails(refund_error_with_its_tx(), || Err(undetermined_read()));

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        let [TakerSwapEvent::TakerPaymentRefundFailed(failure)] = events.as_slice() else {
            panic!("the step did not end with the refund failure");
        };
        assert!(
            failure.error.contains("recover_funds_of_swap"),
            "not the text of the cap"
        );
        assert!(failure.failed_tx.is_none(), "the event holds a transaction");
        let kept: coins::TransactionEnum = eth_tx_for_test().into();
        let [entry] = entries.as_slice() else {
            panic!("the record does not hold exactly one entry");
        };
        assert_eq!(entry.origin, RecoveryOrigin::Swap);
        assert_eq!(entry.broadcast, RecoveryBroadcast::Unknown);
        assert_eq!(entry.stage, Some(RecoveryStage::RefundMyPayment));
        assert_eq!(entry.action, Some(RecoveredSwapAction::RefundedMyPayment));
        assert_eq!(entry.coin.as_deref(), Some("ticker"));
        assert!(
            entry.tx_hash == Some(kept.tx_hash()),
            "not the hash of the kept transaction"
        );
        assert!(
            entry.tx_hex == Some(kept.tx_hex().into()),
            "not the bytes of the kept transaction"
        );
        assert!(
            entry.error.as_deref() == Some(failure.error.as_str()),
            "the entry does not carry the text of the event"
        );
    }

    /// CRD ch.51 R118: without a kept transaction the cap of the look after a failed refund adds no entry.
    #[test]
    fn r118_a_look_that_ends_at_its_cap_after_a_refund_without_a_transaction_records_nothing() {
        let err = coins::TransactionErr::Plain(SCRIPT_FAILURE_TEXT.to_owned());

        let (_, events, entries) = refund_step_whose_send_fails(err, || Err(undetermined_read()));

        assert!(
            is_refund_failed(&events),
            "the step did not end with the refund failure"
        );
        assert!(entries.is_empty(), "an entry without a transaction is written");
    }

    /// CRD ch.51 R118: a look after a failed refund that finds the maker's spend, or the payment already refunded, ends
    /// the step without the failure event, so the record gets no entry although the error kept its transaction.
    #[test]
    fn r118_a_spend_or_a_refund_found_after_a_failed_refund_records_nothing() {
        let (next, events, entries) =
            refund_step_whose_send_fails(refund_error_with_its_tx(), || Ok(Some(spent_by_the_maker())));
        assert!(matches!(next, Some(TakerSwapCommand::SpendMakerPayment)));
        assert!(matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentSpent(_)]));
        assert!(
            entries.is_empty(),
            "an entry is written although the maker spent the payment"
        );

        let (next, events, entries) =
            refund_step_whose_send_fails(refund_error_with_its_tx(), || Ok(Some(already_refunded())));
        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        assert!(matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]));
        assert!(
            entries.is_empty(),
            "an entry is written although the payment is refunded"
        );
    }

    /// The refund gate stays undetermined after the lock time: no refund, and one hour after the first
    /// undetermined answer the step ends with the refund failure that names the cause and the fix.
    #[test]
    fn r100_an_undetermined_gate_after_the_lock_starts_the_hour_and_ends_at_its_cap() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        let start = start_test_clock();
        TestCoin::can_refund_htlc.mock_safe(|_, _| {
            GATES.fetch_add(1, Ordering::SeqCst);
            advance_test_clock(UNDETERMINED_ANSWER_SECS);
            MockResult::Return(Box::new(futures01::future::err(undetermined_read())))
        });
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(cap_pacing())).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        let text = match events.as_slice() {
            [TakerSwapEvent::TakerPaymentRefundFailed(err)] => format!("{err:?}"),
            other => panic!("expected the refund failure, got {other:?}"),
        };
        assert!(text.contains("refundability check"), "{text}");
        assert!(text.contains("swap_evidence_node"), "{text}");
        assert!(text.contains("recover_funds_of_swap"), "{text}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        // The first answer (at 1000 s) starts the hour; the fifth is the first at or past 1000 + 3700 s.
        assert_eq!(GATES.load(Ordering::SeqCst), 5);
        assert_eq!(test_clock(), start + 5 * UNDETERMINED_ANSWER_SECS);
    }

    // ---------------------------------------------------------------------------------------------
    // CRD ch.51 §51.6G, status note of 2026-12-19, T83: one more attempt on one host's answer at the cap.
    // ---------------------------------------------------------------------------------------------

    use crate::mm2::lp_swap::one_host_followup::read_of_two_hosts;

    /// A read of two hosts that say `answers`, as [`read_of_two_hosts`]; an undetermined answer takes
    /// [`UNDETERMINED_ANSWER_SECS`] on the test clock.
    async fn timed_read_of_two_hosts(answers: [Option<bool>; 2]) -> Result<bool, String> {
        let read = read_of_two_hosts(answers).await;
        if read.is_err() {
            advance_test_clock(UNDETERMINED_ANSWER_SECS);
        }
        read
    }

    /// The refund gate read from two hosts that say `answers` (past the lock or not).
    fn mock_gate_of_two_hosts(answers: [Option<bool>; 2], gates: &'static std::sync::atomic::AtomicUsize) {
        use futures::{FutureExt, TryFutureExt};
        TestCoin::can_refund_htlc.mock_safe(move |_, _| {
            gates.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let read = async move {
                timed_read_of_two_hosts(answers).await.map(|past| match past {
                    true => CanRefundHtlc::CanRefundNow,
                    false => CanRefundHtlc::HaveToWait(1),
                })
            };
            MockResult::Return(Box::new(read.boxed().compat()))
        });
    }

    /// The look at the taker payment read from two hosts that say `answers` ("not spent" or not); an answer of two
    /// hosts that is not "not spent" is a refund found.
    fn mock_look_of_two_hosts(answers: [Option<bool>; 2], looks: &'static std::sync::atomic::AtomicUsize) {
        TestCoin::search_for_swap_tx_spend_my.mock_safe(move |_, _, _, _, _, _, _, _| {
            looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let look = async move {
                timed_read_of_two_hosts(answers).await.map(|not_spent| match not_spent {
                    true => None,
                    false => Some(already_refunded()),
                })
            };
            MockResult::Return(Box::pin(look))
        });
    }

    /// The refund step of a taker swap with a record of its own, after `mock` has set its reads. Returns the swap,
    /// what follows the step, its events and the entries of the record.
    fn taker_refund_step(
        mock: impl FnOnce(),
        sends: &'static std::sync::atomic::AtomicUsize,
    ) -> (
        TakerSwap,
        Option<TakerSwapCommand>,
        Vec<TakerSwapEvent>,
        Vec<RecoveryEntry>,
    ) {
        taker_refund_step_with_lock_age(100, mock, sends)
    }

    /// [`taker_refund_step`] with the taker payment's lock time `lock_age_secs` before the start of the test clock.
    fn taker_refund_step_with_lock_age(
        lock_age_secs: u64,
        mock: impl FnOnce(),
        sends: &'static std::sync::atomic::AtomicUsize,
    ) -> (
        TakerSwap,
        Option<TakerSwapCommand>,
        Vec<TakerSwapEvent>,
        Vec<RecoveryEntry>,
    ) {
        let (mut taker_swap, _published) = taker_swap_ready_to_refund(lock_age_secs);
        let dbdir = recovery_stage_two::with_a_record_of_its_own(&mut taker_swap);
        start_test_clock();
        mock();
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, sends);
        let (next, events) = block_on(taker_swap.refund_taker_payment_paced(cap_pacing())).unwrap();
        let entries = recovery_stage_two::entries_of(&taker_swap);
        std::fs::remove_dir_all(dbdir).ok();
        (taker_swap, next, events, entries)
    }

    fn assert_sent_on_one_host(
        taker_swap: &TakerSwap,
        events: &[TakerSwapEvent],
        entries: &[RecoveryEntry],
        sends: &std::sync::atomic::AtomicUsize,
    ) {
        use crate::mm2::lp_swap::recovery_record::RecoveryOrigin;
        let refund: coins::TransactionEnum = eth_tx_for_test().into();
        let [TakerSwapEvent::TakerPaymentRefundFailed(failure)] = events else {
            panic!("the step did not end with the refund failure");
        };
        assert!(
            failure.error.contains("was sent on one host's answer"),
            "{}",
            failure.error
        );
        assert!(
            failure.error.ends_with(&format!("{:02x}", refund.tx_hash())),
            "{}",
            failure.error
        );
        assert_eq!(sends.load(std::sync::atomic::Ordering::SeqCst), 1);
        let [entry] = entries else {
            panic!("the record does not hold exactly one entry");
        };
        assert!(entry.sent_on_one_host);
        assert_eq!(entry.origin, RecoveryOrigin::Swap);
        assert_eq!(entry.broadcast, RecoveryBroadcast::Accepted);
        assert_eq!(entry.action, Some(RecoveredSwapAction::RefundedMyPayment));
        assert_eq!(entry.confirmed_at, None);
        assert!(entry.tx_hash == Some(refund.tx_hash()), "not the hash of the refund");
        assert_eq!(
            crate::mm2::lp_swap::recovery_record::recovered_later_of(entries, false),
            None
        );
        let warnings = logged_lines_naming(&taker_swap.uuid)
            .into_iter()
            .filter(|line| line.contains("took the answer of one host"))
            .count();
        assert_eq!(warnings, 1);
    }

    /// T83: the gate waited only because one of two hosts answered; at its cap it is read once more on one host's
    /// answer and the refund goes out, recorded with the member and named by the failure event.
    #[test]
    fn t83_the_taker_refund_step_sends_on_one_hosts_gate_answer_at_its_cap() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);

        let (taker_swap, next, events, entries) =
            taker_refund_step(|| mock_gate_of_two_hosts([Some(true), None], &GATES), &SENDS);

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        assert_eq!(
            GATES.load(Ordering::SeqCst),
            6,
            "five reads up to the cap and the one more"
        );
        assert_sent_on_one_host(&taker_swap, &events, &entries, &SENDS);
    }

    /// CRD ch.51 §51.6G, status note of 2026-12-19, item 2 (T83): in the one more attempt, one host's answer that the
    /// lock time has not passed is a wait: the gate is read again in the relaxing scope until it opens on one host's
    /// answer, and the refund then goes out as in the one more attempt. The read with the index `read`, counted from
    /// zero, says "not yet" up to the index 7: five reads up to the cap, the one more attempt (index 5), two more reads
    /// of it that wait, and the read that opens the gate.
    #[test]
    fn t83_a_single_not_yet_of_the_taker_gate_in_the_one_more_attempt_is_a_wait() {
        use futures::{FutureExt, TryFutureExt};
        use std::sync::atomic::{AtomicUsize, Ordering};
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);

        let mock = || {
            // The wait reads the tip between its sleeps, as the wait for a determined "not yet" does.
            TestCoin::current_block.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(700))));
            TestCoin::can_refund_htlc.mock_safe(|_, _| {
                let answers = match GATES.fetch_add(1, Ordering::SeqCst) {
                    0..=7 => [Some(false), None],
                    _ => [Some(true), None],
                };
                let read = async move {
                    timed_read_of_two_hosts(answers).await.map(|past| match past {
                        true => CanRefundHtlc::CanRefundNow,
                        false => CanRefundHtlc::HaveToWait(1),
                    })
                };
                MockResult::Return(Box::new(read.boxed().compat()))
            })
        };
        let (taker_swap, next, events, entries) = taker_refund_step(mock, &SENDS);

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        assert_eq!(
            GATES.load(Ordering::SeqCst),
            9,
            "five reads up to the cap, the one more, two that wait and the one that opens"
        );
        assert_sent_on_one_host(&taker_swap, &events, &entries, &SENDS);
        let waits = logged_lines_naming(&taker_swap.uuid)
            .into_iter()
            .filter(|line| line.contains("has not passed yet, by the answer of one host"))
            .count();
        assert_eq!(waits, 1, "the wait is logged once at info");
    }

    /// CRD ch.51 §51.6G, status note of 2026-12-19, item 2, as the maintainer decided its end (T83): the wait of the
    /// one more attempt on one host's "not yet" ends 30 days after the lock time of the taker payment; the step then
    /// ends as at the end of its one more attempt, with the same failure, nothing sent and one info line of the end.
    /// The lock time is set so that the wait ends 7_500 s after the start of the test clock, after the second wait of
    /// the one more attempt; the gate would open with the read of the index 12.
    #[test]
    fn t83_the_wait_on_a_single_not_yet_of_the_taker_gate_ends_30_days_after_the_lock_time() {
        use futures::{FutureExt, TryFutureExt};
        use std::sync::atomic::{AtomicUsize, Ordering};
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);

        let mock = || {
            TestCoin::current_block.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(700))));
            TestCoin::can_refund_htlc.mock_safe(|_, _| {
                let answers = match GATES.fetch_add(1, Ordering::SeqCst) {
                    0..=11 => [Some(false), None],
                    _ => [Some(true), None],
                };
                let read = async move {
                    timed_read_of_two_hosts(answers).await.map(|past| match past {
                        true => CanRefundHtlc::CanRefundNow,
                        false => CanRefundHtlc::HaveToWait(1),
                    })
                };
                MockResult::Return(Box::new(read.boxed().compat()))
            })
        };
        let (taker_swap, next, events, entries) =
            taker_refund_step_with_lock_age(REOPEN_LOOKBACK_SECS - 7_500, mock, &SENDS);

        assert!(matches!(next, Some(TakerSwapCommand::Finish)));
        let text = match events.as_slice() {
            [TakerSwapEvent::TakerPaymentRefundFailed(err)] => format!("{err:?}"),
            other => panic!("expected the refund failure, got {other:?}"),
        };
        assert!(text.contains("refundability check"), "{text}");
        assert!(text.contains("swap_evidence_node"), "{text}");
        assert_eq!(
            GATES.load(Ordering::SeqCst),
            8,
            "five reads up to the cap, the one more, two that wait and the one at the end"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        assert!(entries.is_empty());
        let lines = logged_lines_naming(&taker_swap.uuid);
        let count = |words: &str| lines.iter().filter(|line| line.contains(words)).count();
        assert_eq!(count("has not passed yet, by the answer of one host"), 1);
        assert_eq!(
            count("ended 30 days after that lock time; the step ends as at the end of its one more attempt"),
            1,
            "the end is logged once at info"
        );
    }

    /// T83: the look at the own payment waited only because one of two hosts answered; at its cap the look is made
    /// once more on one host's "not spent", and the refund goes out as on the gate's answer.
    #[test]
    fn t83_the_taker_refund_step_sends_on_one_hosts_look_at_its_cap() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);

        let (taker_swap, _, events, entries) = taker_refund_step(
            || {
                mock_gate_of_two_hosts([Some(true), Some(true)], &GATES);
                mock_look_of_two_hosts([Some(true), None], &LOOKS);
            },
            &SENDS,
        );

        assert!(LOOKS.load(Ordering::SeqCst) > 1);
        assert_sent_on_one_host(&taker_swap, &events, &entries, &SENDS);
    }

    /// T83: a look whose one answering host shows a refund, and a gate whose hosts differ, end the step at the cap as
    /// before, without a refund and without an entry. Reads that all agree refund as before, without the member.
    #[test]
    fn t83_the_taker_refund_step_ends_as_before_unless_one_host_answers_toward_the_refund() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static DIFFERING_GATES: AtomicUsize = AtomicUsize::new(0);
        static DIFFERING_SENDS: AtomicUsize = AtomicUsize::new(0);
        static AGREED_GATES: AtomicUsize = AtomicUsize::new(0);
        static AGREED_LOOKS: AtomicUsize = AtomicUsize::new(0);
        static AGREED_SENDS: AtomicUsize = AtomicUsize::new(0);

        let (_, _, events, entries) = taker_refund_step(
            || {
                mock_gate_of_two_hosts([Some(true), Some(true)], &GATES);
                mock_look_of_two_hosts([Some(false), None], &LOOKS);
            },
            &SENDS,
        );
        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        assert!(entries.is_empty());

        let (_, _, events, entries) = taker_refund_step(
            || mock_gate_of_two_hosts([Some(true), Some(false)], &DIFFERING_GATES),
            &DIFFERING_SENDS,
        );
        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(DIFFERING_GATES.load(Ordering::SeqCst), 5);
        assert_eq!(DIFFERING_SENDS.load(Ordering::SeqCst), 0);
        assert!(entries.is_empty());

        // Every read agrees: the refund goes out as before, without the member.
        let (_, _, events, entries) = taker_refund_step(
            || {
                mock_gate_of_two_hosts([Some(true), Some(true)], &AGREED_GATES);
                mock_look_of_two_hosts([Some(true), Some(true)], &AGREED_LOOKS);
            },
            &AGREED_SENDS,
        );
        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(AGREED_SENDS.load(Ordering::SeqCst), 1);
        assert!(entries.is_empty());
    }

    /// A gate that opens after `wait_refund_until()` with a look that stays undetermined does not end the step
    /// at once: it ends one hour after the gate opened.
    #[test]
    fn r100_a_gate_that_opens_after_the_refund_deadline_keeps_waiting_for_an_hour() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static NO_SENDS: AtomicUsize = AtomicUsize::new(0);
        // The look on entry is determined; the look before the refund stays undetermined.
        static ANSWERS: [ScriptedSearch; 2] = [Ok(None), Err("undetermined")];
        // The lock time passed 3701 s ago: `wait_refund_until()` has passed.
        let (taker_swap, _published) = taker_swap_ready_to_refund(3_701);
        let start = start_test_clock();
        mock_scripted_single_search(&ANSWERS, &SEARCHES, &NO_SENDS);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(cap_pacing())).unwrap();

        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        // The gate opened at `start`; the undetermined looks end at the first answer at or past start + 3700 s.
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 1 + 4);
        assert_eq!(test_clock(), start + 4 * UNDETERMINED_ANSWER_SECS);
    }

    /// A gate that opens before `wait_refund_until()` counts its hour from the opening, which is the later
    /// deadline.
    /// A chain that starts after `wait_refund_until()` with an undetermined look on entry does not end at once:
    /// the look starts the hour.
    #[test]
    fn r100_an_undetermined_entry_look_after_the_refund_deadline_ends_an_hour_after_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [ScriptedSearch; 1] = [Err("undetermined")];
        let (taker_swap, _published) = taker_swap_ready_to_refund(3_701);
        let start = start_test_clock();
        mock_scripted_single_search(&ANSWERS, &SEARCHES, &SENDS);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(cap_pacing())).unwrap();

        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        // The first look answers at `start + 1000` and starts the hour; the fifth is the first at or past
        // `start + 1000 + 3700`.
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 5);
        assert_eq!(test_clock(), start + 5 * UNDETERMINED_ANSWER_SECS);
    }

    #[test]
    fn r100_a_gate_that_opens_before_the_refund_deadline_ends_the_wait_an_hour_after_it_opened() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static NO_SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [ScriptedSearch; 2] = [Ok(None), Err("undetermined")];
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        let start = start_test_clock();
        mock_scripted_single_search(&ANSWERS, &SEARCHES, &NO_SENDS);
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(cap_pacing())).unwrap();

        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 1 + 4);
        assert_eq!(test_clock(), start + 4 * UNDETERMINED_ANSWER_SECS);
    }

    /// The refund gate answering an undetermined chain time is read again; no refund is sent meanwhile.
    #[test]
    fn r100_an_undetermined_gate_is_retried_without_a_refund() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, _published) = taker_swap_ready_to_refund(100);
        TestCoin::can_refund_htlc.mock_safe(|_, _| {
            let call = GATES.fetch_add(1, Ordering::SeqCst);
            let answer: Box<dyn futures01::Future<Item = CanRefundHtlc, Error = String> + Send> = if call < 2 {
                assert_eq!(SENDS.load(Ordering::SeqCst), 0);
                Box::new(futures01::future::err(undetermined_read()))
            } else {
                Box::new(futures01::future::ok(CanRefundHtlc::CanRefundNow))
            };
            MockResult::Return(answer)
        });
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let (_, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(GATES.load(Ordering::SeqCst), 3);
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
    }

    /// The maker payment's check is repeated while it is undetermined, then the swap goes on.
    #[test]
    fn r100_an_undetermined_maker_payment_check_is_repeated_and_the_swap_goes_on() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CHECKS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
        {
            let mut w = taker_swap.w();
            w.maker_payment = Some(TransactionIdentifier {
                tx_hex: vec![1u8].into(),
                tx_hash: vec![2u8].into(),
                chain_refund: None,
            });
            w.data.maker_payment_wait = now_ms() / 1000 + 100;
        }
        TestCoin::wait_for_confirmations
            .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
        TestCoin::validate_maker_payment.mock_safe(|_, _| {
            let answer: Box<dyn futures01::Future<Item = (), Error = String> + Send> =
                if CHECKS.fetch_add(1, Ordering::SeqCst) < 2 {
                    Box::new(futures01::future::err(undetermined_read()))
                } else {
                    Box::new(futures01::future::ok(()))
                };
            MockResult::Return(answer)
        });

        let (next, events) = block_on(taker_swap.validate_maker_payment_paced(0.01)).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::SendTakerPayment)), "{next:?}");
        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::MakerPaymentValidatedAndConfirmed]),
            "{events:?}"
        );
        assert_eq!(CHECKS.load(Ordering::SeqCst), 3);
    }

    /// A check that stays undetermined until the step's deadline fails as any failed check does.
    #[test]
    fn r100_an_undetermined_maker_payment_check_fails_at_the_deadline() {
        let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
        {
            let mut w = taker_swap.w();
            w.maker_payment = Some(TransactionIdentifier {
                tx_hex: vec![1u8].into(),
                tx_hash: vec![2u8].into(),
                chain_refund: None,
            });
            w.data.maker_payment_wait = now_ms() / 1000;
        }
        TestCoin::wait_for_confirmations
            .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
        TestCoin::validate_maker_payment
            .mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::err(undetermined_read()))));

        let (next, events) = block_on(taker_swap.validate_maker_payment_paced(0.01)).unwrap();

        assert!(matches!(next, Some(TakerSwapCommand::Finish)), "{next:?}");
        assert!(
            matches!(events.as_slice(), [TakerSwapEvent::MakerPaymentValidateFailed(_)]),
            "{events:?}"
        );
    }

    /// T39.5.f: `recover_funds_of_swap` before the gate opens reports "too early", names the chain time it
    /// waits for, keeps the "(matched the ...)" suffix, and builds and broadcasts nothing.
    #[test]
    fn recovery_before_the_chain_gate_opens_reports_too_early_and_sends_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        TestCoin::refund_gate_closed_note.mock_safe(|_, locktime| {
            MockResult::Return(Box::new(futures01::future::ok(Some(format!(
                "the chain's median time past must pass the lock time {locktime} (it is 1095 now)"
            )))))
        });
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let err = block_on(taker_swap.recover_funds()).unwrap_err();

        assert!(
            err.contains("Too early to refund, the chain's median time past must pass the lock time"),
            "{err}"
        );
        assert!(err.contains("it is 1095 now"), "{err}");
        assert!(err.contains("(matched the "), "{err}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "nothing is built or broadcast");
    }

    /// A gate that cannot be read leaves recovery without a refund rather than guessing it open.
    #[test]
    fn recovery_with_an_unreadable_chain_gate_sends_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        TestCoin::refund_gate_closed_note.mock_safe(|_, _| {
            MockResult::Return(Box::new(futures01::future::err(
                "cannot read the chain's median time past".to_owned(),
            )))
        });
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let err = block_on(taker_swap.recover_funds()).unwrap_err();

        assert!(
            err.contains("nothing was sent") && err.contains("median time past"),
            "{err}"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    }

    /// CRD ch.51 §51.6M, taker side: the taker fee send and the taker's refund send that ended with an error which
    /// kept the signed transaction, with the stub coin, a scripted read and broadcast of the kept transaction and
    /// the shortened pace. The taker's claim is in `ch51_claim_confirm`.
    mod kept_sends {
        use super::recovery_stage_two::{entries_of, with_a_record_of_its_own};
        use super::*;
        use crate::mm2::lp_swap::kept_send_follow::resend_cases::{self, Case, End, Outcome, ResendStep};
        use crate::mm2::lp_swap::kept_send_follow::scripted::{self, coin_answers, kept_tx, Coin, Read, Step, StepRun,
                                                              COIN, QUICK};
        use coins::{FailedBroadcastKind, PaymentRebroadcast, TransactionErr};
        use std::cell::RefCell;

        thread_local! {
            /// The error the scripted send of the step ends with.
            static SEND_ERROR: RefCell<Option<TransactionErr>> = const { RefCell::new(None) };
            /// How many fees were sent.
            static FEE_SENDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
            /// The number of reads of the kept transaction the coin had given at each look at the taker payment.
            static READS_AT_LOOKS: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
        }

        fn failing_send() -> coins::TransactionFut {
            let err = SEND_ERROR
                .with(|e| e.borrow().clone())
                .expect("the error of the scripted send is set");
            Box::new(futures01::future::err(err))
        }

        /// The fee step of a taker swap inside its fee send deadline whose fee send ends with `err`.
        fn run_fee(script: Coin, err: TransactionErr, follow: KeptSendPacing) -> StepRun {
            let mut swap = taker_swap_with_coins("MAKERFEE", "TAKERFEE");
            let dbdir = with_a_record_of_its_own(&mut swap);
            {
                let mut data = swap.w();
                data.data.started_at = now_ms() / 1000;
                data.data.lock_duration = 7800;
            }
            TestCoin::swap_evidence_ready.mock_safe(|_| MockResult::Return(Box::pin(async { Ok(()) })));
            TestCoin::min_tx_amount.mock_safe(|_| MockResult::Return(BigDecimal::from(0)));
            TestCoin::should_burn_dex_fee.mock_safe(|_| MockResult::Return(false));
            SEND_ERROR.with(|e| *e.borrow_mut() = Some(err));
            TestCoin::send_taker_fee.mock_safe(|_, _, _, _| {
                FEE_SENDS.with(|c| c.set(c.get() + 1));
                MockResult::Return(failing_send())
            });
            coin_answers(script, &kept_tx());

            let (next, events) = block_on(swap.send_taker_fee_following(follow)).unwrap();
            let (sent, stored) = match events.as_slice() {
                [TakerSwapEvent::TakerFeeSent(fee)] => {
                    assert!(
                        matches!(next, Some(TakerSwapCommand::WaitForMakerPayment)),
                        "a fee that counts as sent is not followed by the wait for the maker payment"
                    );
                    (Some(fee.tx_hash.0.clone()), None)
                },
                [TakerSwapEvent::TakerFeeSendFailed(err)] => {
                    assert!(
                        matches!(next, Some(TakerSwapCommand::Finish)),
                        "a failed fee send does not finish the swap"
                    );
                    (None, Some(err.error.clone()))
                },
                _ => panic!("the fee step ended with other events than its success or its failure"),
            };
            let entries = entries_of(&swap).len();
            std::fs::remove_dir_all(dbdir).ok();
            StepRun {
                uuid: swap.uuid,
                ticker: "TAKERFEE".to_owned(),
                sent,
                stored,
                entries,
            }
        }

        const FEE: Step = Step {
            run: run_fee,
            role: "taker",
            step: FollowedStep::Fee,
            records: false,
        };

        /// R143, taker fee: a fee transaction a node holds at the first ask is recorded as `TakerFeeSent`, and the
        /// swap waits for the maker payment.
        #[test]
        fn a_taker_fee_held_at_the_first_ask_counts_as_sent() { scripted::check_held_at_the_first_ask(&FEE); }

        /// R142 item 3, taker fee: a broadcast of the same bytes that a node takes gives the same end.
        #[test]
        fn a_taker_fee_not_taken_and_then_taken_at_a_broadcast_counts_as_sent() {
            scripted::check_not_taken_then_a_broadcast_a_node_takes(&FEE);
        }

        /// R142 item 3, taker fee: a send every node refused is not broadcast again and fails after two asks.
        #[test]
        fn a_taker_fee_every_node_refused_is_not_broadcast_again() { scripted::check_a_send_every_node_refused(&FEE); }

        /// R142 item 3, R144, taker fee: past the bound two asks end the wait; the text names that end.
        #[test]
        fn a_taker_fee_not_taken_past_the_bound_fails_with_its_phrase() {
            scripted::check_not_taken_past_the_rebroadcast_bound(&FEE);
        }

        /// R142 item 5, R144, taker fee: a wait that reaches its bound fails with the phrase of the bound.
        #[test]
        fn a_taker_fee_undetermined_to_the_bound_fails_with_the_phrase_of_the_bound() {
            scripted::check_undetermined_to_the_bound(&FEE);
        }

        /// R141, taker fee: a fee transaction that is mined and failed is gone.
        #[test]
        fn a_taker_fee_mined_and_failed_is_gone() { scripted::check_mined_and_failed(&FEE); }

        /// A fee is never signed again: another transaction has its nonce at every ask, or used it, and the step
        /// fails after one send.
        #[test]
        fn a_taker_fee_whose_nonce_was_used_is_signed_once() {
            let taken = Coin {
                reads: &[Read::NotTaken; 6],
                then: Read::Gone,
                broadcasts: Some(&[PaymentRebroadcast::NonceTaken; 8]),
                ..COIN
            };
            for script in [resend_cases::GONE, taken] {
                FEE_SENDS.with(|c| c.set(0));
                let run = run_fee(script, scripted::send_error_keeping(&kept_tx(), None), QUICK);
                assert!(
                    run.sent.is_none() && run.stored.is_some(),
                    "a fee whose nonce another transaction used did not fail the step"
                );
                assert_eq!(FEE_SENDS.with(|c| c.get()), 1, "a second fee was sent");
            }
        }

        /// R140, taker fee: a send error without a transaction, and a coin without the read, fail at once.
        #[test]
        fn a_taker_fee_send_that_is_not_followed_fails_at_once() { scripted::check_a_send_that_is_not_followed(&FEE); }

        /// T91, taker fee: a fee refused for its signatures is named in the failure event and in one line.
        #[test]
        fn t91_a_taker_fee_refused_for_its_signatures_is_named() {
            scripted::check_a_refused_signature_is_named(&FEE, scripted::StoredText::Event);
        }

        /// The refund step of a taker swap past its lock time whose refund send ends with `err`. Every look at
        /// the taker payment finds nothing and notes how many reads of the kept transaction came before it.
        fn refund_step_with(
            script: Coin,
            err: TransactionErr,
            follow: KeptSendPacing,
        ) -> (
            TakerSwap,
            std::path::PathBuf,
            (Option<TakerSwapCommand>, Vec<TakerSwapEvent>),
        ) {
            mock_gate_open_counting(Box::leak(Box::new(std::sync::atomic::AtomicUsize::new(0))));
            SEND_ERROR.with(|e| *e.borrow_mut() = Some(err));
            TestCoin::send_taker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(failing_send()));
            let (mut swap, _) = taker_swap_ready_to_refund(100);
            let dbdir = with_a_record_of_its_own(&mut swap);
            READS_AT_LOOKS.with(|looks| looks.borrow_mut().clear());
            TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
                READS_AT_LOOKS.with(|looks| looks.borrow_mut().push(scripted::reads()));
                MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
            });
            coin_answers(script, &kept_tx());
            let result = block_on(swap.refund_taker_payment_following(fast_pacing(), follow)).unwrap();
            (swap, dbdir, result)
        }

        fn run_refund(script: Coin, err: TransactionErr, follow: KeptSendPacing) -> StepRun {
            let (swap, dbdir, (next, events)) = refund_step_with(script, err, follow);
            assert!(
                matches!(next, Some(TakerSwapCommand::Finish)),
                "the refund step is not followed by the finish"
            );
            let (sent, stored) = match events.as_slice() {
                [TakerSwapEvent::TakerPaymentRefunded(Some(refund))] => (Some(refund.tx_hash.0.clone()), None),
                [TakerSwapEvent::TakerPaymentRefundFailed(err)] => (None, Some(err.error.clone())),
                _ => panic!("the refund step ended with other events than its success or its failure"),
            };
            let entries = entries_of(&swap).len();
            std::fs::remove_dir_all(dbdir).ok();
            StepRun {
                uuid: swap.uuid,
                ticker: swap.taker_coin.ticker().to_owned(),
                sent,
                stored,
                entries,
            }
        }

        const REFUND: Step = Step {
            run: run_refund,
            role: "taker",
            step: FollowedStep::Refund,
            records: true,
        };

        /// R143, taker's refund: a refund a node holds at the first ask is recorded as `TakerPaymentRefunded`.
        #[test]
        fn a_taker_refund_held_at_the_first_ask_counts_as_sent() { scripted::check_held_at_the_first_ask(&REFUND); }

        /// R142 item 3, taker's refund: a broadcast of the same bytes that a node takes gives the same end.
        #[test]
        fn a_taker_refund_not_taken_and_then_taken_at_a_broadcast_counts_as_sent() {
            scripted::check_not_taken_then_a_broadcast_a_node_takes(&REFUND);
        }

        /// R142 item 3, taker's refund: a send every node refused is not broadcast again and fails after two asks.
        #[test]
        fn a_taker_refund_every_node_refused_is_not_broadcast_again() {
            scripted::check_a_send_every_node_refused(&REFUND);
        }

        /// R142 item 3, R144, taker's refund: past the bound two asks end the wait; the text names that end.
        #[test]
        fn a_taker_refund_not_taken_past_the_bound_fails_with_its_phrase() {
            scripted::check_not_taken_past_the_rebroadcast_bound(&REFUND);
        }

        /// R142 item 5, R144, taker's refund: a wait that reaches its bound fails with the phrase of the bound.
        #[test]
        fn a_taker_refund_undetermined_to_the_bound_fails_with_the_phrase_of_the_bound() {
            scripted::check_undetermined_to_the_bound(&REFUND);
        }

        /// R141, taker's refund: a refund that is mined and failed is gone.
        #[test]
        fn a_taker_refund_mined_and_failed_is_gone() { scripted::check_mined_and_failed(&REFUND); }

        /// R140, taker's refund: a send error without a transaction, and a coin without the read, end as before.
        #[test]
        fn a_taker_refund_send_that_is_not_followed_fails_at_once() {
            scripted::check_a_send_that_is_not_followed(&REFUND);
        }

        /// T91, taker's refund: a refund refused for its signatures is named in the failure event and in one line.
        #[test]
        fn t91_a_taker_refund_refused_for_its_signatures_is_named() {
            scripted::check_a_refused_signature_is_named(&REFUND, scripted::StoredText::Event);
        }

        // ---- one new send of the refund, when another transaction used the nonce of the kept one ----

        /// The refund step of a taker swap past its lock time, run on `case`.
        fn run_refund_again(case: Case) -> Outcome {
            TestCoin::send_taker_refunds_payment
                .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(resend_cases::next_send()));
            // A spend that a look finds carries the secret of the swap.
            TestCoin::extract_secret_from_spend
                .mock_safe(|_, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(MAKER_SECRET.to_vec())))));
            let (mut swap, _) = taker_swap_ready_to_refund(100);
            let dbdir = with_a_record_of_its_own(&mut swap);
            resend_cases::install(case, &swap.ctx, swap.uuid);
            // The cap of a look is counted on the clock that the looks of the case move.
            let pacing = RefundPacing {
                now_secs: resend_cases::look_clock,
                ..fast_pacing()
            };
            let (next, events) = block_on(swap.refund_taker_payment_following(pacing, QUICK)).unwrap();
            let end = match events.as_slice() {
                [TakerSwapEvent::TakerPaymentRefunded(Some(refund))] => End::Sent(refund.tx_hash.0.clone()),
                [TakerSwapEvent::TakerPaymentRefundFailed(error)] => End::Failed(
                    error.error.clone(),
                    error.failed_tx.as_ref().map(|tx| tx.tx_hash.0.clone()),
                ),
                [TakerSwapEvent::TakerPaymentSpent(spent)] => {
                    assert!(
                        spent.transaction.tx_hash == resend_cases::found_tx().tx_hash(),
                        "the refund step recorded another spend than the one the look found"
                    );
                    End::OtherSpent
                },
                _ => panic!("the refund step ended with other events than expected"),
            };
            let next_is_right = match end {
                End::OtherSpent => matches!(next, Some(TakerSwapCommand::SpendMakerPayment)),
                End::Sent(_) | End::Failed(..) => matches!(next, Some(TakerSwapCommand::Finish)),
            };
            assert!(next_is_right, "the refund step is not followed by the stage of its end");
            let entries = entries_of(&swap);
            std::fs::remove_dir_all(dbdir).ok();
            // The decision of the run for the batch, asked as the run loop asks it.
            let decision = swap.decide_batch(&events, next.is_some(), swap.ctx.is_stopping());
            let saved = decision.keep == events.len();
            Outcome { end, entries, saved }
        }

        const REFUND_AGAIN: ResendStep = ResendStep {
            run: run_refund_again,
            step: FollowedStep::Refund,
        };

        #[test]
        fn a_taker_refund_whose_nonce_was_used_is_sent_once_more() {
            resend_cases::check_a_used_nonce_gives_one_new_send(&REFUND_AGAIN);
        }

        #[test]
        fn a_taker_refund_whose_nonce_is_taken_once_is_not_sent_again() {
            resend_cases::check_a_nonce_taken_once_gives_no_new_send(&REFUND_AGAIN);
        }

        #[test]
        fn a_taker_refund_that_is_mined_and_failed_is_not_sent_again() {
            resend_cases::check_mined_and_failed_gives_no_new_send(&REFUND_AGAIN);
        }

        #[test]
        fn a_second_taker_refund_whose_nonce_was_used_ends_the_step() {
            resend_cases::check_a_second_used_nonce_ends_the_step(&REFUND_AGAIN);
        }

        #[test]
        fn a_stop_of_the_node_at_a_new_taker_refund_leaves_the_failure_unsaved() {
            resend_cases::check_a_stop_of_the_node_at_the_new_send(&REFUND_AGAIN);
        }

        #[test]
        fn a_new_taker_refund_that_signs_nothing_keeps_the_first_refund() {
            resend_cases::check_a_new_send_that_signs_nothing_keeps_the_first_transaction(&REFUND_AGAIN);
        }

        #[test]
        fn a_claim_found_before_a_new_taker_refund_stops_it() {
            resend_cases::check_a_spend_found_before_the_new_refund_stops_it(&REFUND_AGAIN);
        }

        #[test]
        fn a_look_at_its_cap_around_a_new_taker_refund_records_each_refund_once() {
            resend_cases::check_a_look_at_its_cap_records_each_refund_once(&REFUND_AGAIN);
        }

        #[test]
        fn a_failed_new_taker_refund_finds_the_first_refund_held() {
            resend_cases::check_a_failed_new_refund_finds_the_first_one_held(&REFUND_AGAIN);
        }

        /// A coin with the read, on which no node holds the kept transaction and its nonce is unused. After
        /// [`refused_send_error`] two asks end the wait, and the step fails without a new send.
        const NOT_TAKEN: Coin = Coin {
            then: Read::NotTaken,
            ..COIN
        };

        /// The error of a send that kept its transaction and that every asked node refused.
        fn refused_send_error() -> TransactionErr {
            scripted::send_error_keeping(&kept_tx(), Some(FailedBroadcastKind::EveryNodeRefused))
        }

        // ---- CRD ch.51 T68 item 3: the transaction of the failed send in the refund-failed event ----

        /// The member `failed_tx` of the refund-failed event that ends the refund step with `events`.
        fn failed_refund_tx(events: &[TakerSwapEvent]) -> Option<TransactionIdentifier> {
            match events {
                [TakerSwapEvent::TakerPaymentRefundFailed(error)] => error.failed_tx.clone(),
                _ => panic!("the refund step did not end with its failure event"),
            }
        }

        /// T68 item 3, taker's refund (CRD ch.51, status note of 2026-12-14 after R50A, item 1): a refund send whose
        /// error kept its transaction ends with `TakerPaymentRefundFailed` that holds the id and the bytes of that
        /// transaction, on a coin with the read and on a coin without it; an error without a transaction, and a
        /// step that ends at the cap of an undetermined refund gate without a send, give an event without the
        /// member.
        #[test]
        fn t68_the_refund_failed_event_of_a_taker_holds_the_transaction_the_send_error_kept() {
            let kept = kept_tx();
            let kept_ident = TransactionIdentifier {
                tx_hex: kept.tx_hex().into(),
                tx_hash: kept.tx_hash(),
                chain_refund: None,
            };
            assert!(
                !kept_ident.tx_hex.0.is_empty() && !kept_ident.tx_hash.0.is_empty(),
                "the kept transaction has bytes and an id"
            );
            let no_read = Coin {
                has_read: false,
                ..COIN
            };
            for coin in [NOT_TAKEN, no_read] {
                let (_swap, dbdir, (_, events)) = refund_step_with(coin, refused_send_error(), QUICK);
                std::fs::remove_dir_all(dbdir).ok();
                assert!(
                    failed_refund_tx(&events).as_ref() == Some(&kept_ident),
                    "the refund-failed event does not hold the id and the bytes of the kept transaction"
                );
            }

            let without_tx = TransactionErr::Plain(scripted::SEND_ERROR.to_owned());
            let (_swap, dbdir, (_, events)) = refund_step_with(NOT_TAKEN, without_tx, QUICK);
            std::fs::remove_dir_all(dbdir).ok();
            assert!(
                failed_refund_tx(&events).is_none(),
                "the refund-failed event of an error without a transaction holds the member"
            );

            // The refund gate stays undetermined to its cap, on the clock of the test: nothing is sent.
            use std::sync::atomic::{AtomicUsize, Ordering};
            static SENDS: AtomicUsize = AtomicUsize::new(0);
            let (swap, _published) = taker_swap_ready_to_refund(100);
            start_test_clock();
            TestCoin::can_refund_htlc.mock_safe(|_, _| {
                advance_test_clock(UNDETERMINED_ANSWER_SECS);
                MockResult::Return(Box::new(futures01::future::err(undetermined_read())))
            });
            mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);
            let (_, events) = block_on(swap.refund_taker_payment_paced(cap_pacing())).unwrap();
            assert!(
                SENDS.load(Ordering::SeqCst) == 0 && failed_refund_tx(&events).is_none(),
                "the refund-failed event of a step that sent nothing holds the member"
            );
        }

        /// R144, taker's refund: the look of R31a item 3 runs after the wait and before the failure event. The
        /// looks before the send saw no read of the kept transaction; the look after the send saw both.
        #[test]
        fn the_look_of_the_taker_refund_runs_after_the_wait() {
            let (_swap, dbdir, (_, events)) = refund_step_with(NOT_TAKEN, refused_send_error(), QUICK);
            std::fs::remove_dir_all(dbdir).ok();
            assert!(
                matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefundFailed(_)]),
                "the refund step did not end with its failure event"
            );
            assert_eq!(scripted::reads(), 2);
            let reads_at_looks = READS_AT_LOOKS.with(|looks| looks.borrow().clone());
            let (after_the_wait, before_the_send) = reads_at_looks.split_last().expect("the chain was looked at");
            assert_eq!(*after_the_wait, 2, "the last look did not come after the wait");
            assert!(
                !before_the_send.is_empty() && before_the_send.iter().all(|reads| *reads == 0),
                "a look before the send came after a read of the kept transaction"
            );
        }

        /// R144, R143, taker's refund: the transaction-helper message of a followed send is sent once, at the
        /// send's error: a refund a node holds is not announced a second time.
        #[test]
        fn the_helper_message_of_a_followed_taker_refund_is_sent_once() {
            mock_gate_open_counting(Box::leak(Box::new(std::sync::atomic::AtomicUsize::new(0))));
            let err = scripted::send_error_keeping(&kept_tx(), None);
            SEND_ERROR.with(|e| *e.borrow_mut() = Some(err));
            TestCoin::send_taker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(failing_send()));
            // A swap with a record of its own, and what it publishes on the P2P layer.
            let swap_and_published = || {
                let (mut swap, _) = taker_swap_ready_to_refund(100);
                let dbdir = with_a_record_of_its_own(&mut swap);
                let (tx, rx) = futures::channel::mpsc::channel(10);
                crate::mm2::lp_network::P2PContext::new(tx).store_to_mm_arc(&swap.ctx);
                (swap, dbdir, rx)
            };

            let (swap, dbdir, mut published) = swap_and_published();
            let script = Coin {
                reads: &[Read::Held],
                ..COIN
            };
            coin_answers(script, &kept_tx());
            let (_, events) = block_on(swap.refund_taker_payment_following(fast_pacing(), QUICK)).unwrap();
            std::fs::remove_dir_all(dbdir).ok();
            assert!(
                matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
                "the refund a node holds was not recorded as the refund"
            );
            assert_eq!(published_count(&mut published), 1);

            // Not held: the message of the failed send is still sent once.
            SEND_ERROR.with(|e| *e.borrow_mut() = Some(refused_send_error()));
            let (swap, dbdir, mut published) = swap_and_published();
            coin_answers(NOT_TAKEN, &kept_tx());
            let (_, events) = block_on(swap.refund_taker_payment_following(fast_pacing(), QUICK)).unwrap();
            std::fs::remove_dir_all(dbdir).ok();
            assert!(
                matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefundFailed(_)]),
                "the refund step did not end with its failure event"
            );
            assert_eq!(published_count(&mut published), 1);
        }
    }

    /// CRD ch.51 §51.6J, taker side with the stub coin: the entry before a broadcast (T47), the recovery preview (T48),
    /// the repeated recovery (T49) and the run's own entry (T50).
    mod recovery_stage_two {
        use super::*;
        use crate::mm2::lp_swap::recovery_record::{RecordedTx, RecoveryOrigin};
        use coins::broadcast_watch::{hand_over_built, hand_over_outcome, BroadcastOutcome, RecordedRebroadcast};
        use coins::{TransactionEnum, TransactionErr};
        use std::sync::atomic::{AtomicUsize, Ordering};

        fn eth_tx() -> TransactionEnum { eth_tx_for_test().into() }

        /// Moves `swap` to a node of its own whose records are kept in a new temporary directory, under a uuid of its
        /// own. Returns the directory.
        pub(super) fn with_a_record_of_its_own(swap: &mut TakerSwap) -> std::path::PathBuf {
            let dbdir = std::env::temp_dir().join(format!("kdf-recovery-record-{}", Uuid::new_v4()));
            swap.ctx = MmCtxBuilder::default()
                .with_conf(json!({ "netid": 8762, "dbdir": dbdir.to_string_lossy() }))
                .with_secp256k1_key_pair(key_pair_from_seed(SEED).unwrap())
                .into_mm_arc();
            swap.uuid = Uuid::new_v4();
            let (tx_sender, rx) = futures::channel::mpsc::channel(10);
            crate::mm2::lp_network::P2PContext::new(tx_sender).store_to_mm_arc(&swap.ctx);
            Box::leak(Box::new(rx));
            dbdir
        }

        pub(super) fn entries_of(swap: &TakerSwap) -> Vec<RecoveryEntry> {
            block_on(load_attempts(&swap.ctx, &swap.uuid)).unwrap()
        }

        fn attempt(swap: &TakerSwap, recorded: Vec<RecordedTx>) -> (Result<RecoveredSwap, String>, Vec<RecoveryEntry>) {
            let answer = block_on(recorded_attempt(
                &swap.ctx,
                swap.uuid,
                RecoveryStages::for_legacy(recorded),
                |stages| swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages),
            ));
            (answer, entries_of(swap))
        }

        fn recorded(action: RecoveredSwapAction, tx: &TransactionEnum) -> RecordedTx {
            RecordedTx {
                action,
                coin: "ticker".to_owned(),
                tx_hash: tx.tx_hash(),
                tx_hex: BytesJson::from(tx.tx_hex()),
                refused: false,
            }
        }

        fn assert_carries(entry: &RecoveryEntry, action: RecoveredSwapAction) {
            assert_eq!(entry.action, Some(action));
            assert_eq!(entry.coin.as_deref(), Some("ticker"));
            assert_eq!(entry.tx_hash, Some(eth_tx().tx_hash()));
            assert_eq!(entry.tx_hex, Some(BytesJson::from(eth_tx().tx_hex())));
        }

        fn counting(counter: &'static AtomicUsize) -> coins::TransactionFut {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::new(futures01::future::ok(eth_tx()))
        }

        /// The swap's own payment is sent and unspent; its refund is next.
        fn taker_swap_before_its_refund() -> TakerSwap {
            let (swap, _, _) = taker_swap_with_saved_htlc_key();
            TestCoin::search_for_swap_tx_spend_my
                .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
            swap
        }

        /// T47 items 1 and 2, taker claim: the claim handed over by a covered send is `sending` before its broadcast
        /// and `accepted` after it.
        #[test]
        fn t47_taker_claim_is_sending_at_its_broadcast_and_then_accepted() {
            let mut swap = taker_swap_before_its_claim();
            let dbdir = with_a_record_of_its_own(&mut swap);
            static RECORD: parking_lot::Mutex<Option<(MmArc, Uuid)>> = parking_lot::Mutex::new(None);
            static SEEN: parking_lot::Mutex<Vec<RecoveryEntry>> = parking_lot::Mutex::new(Vec::new());
            *RECORD.lock() = Some((swap.ctx.clone(), swap.uuid));
            TestCoin::send_taker_spends_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
                MockResult::Return(Box::new(futures::TryFutureExt::compat(Box::pin(async {
                    hand_over_built(eth_tx).await;
                    let record = RECORD.lock().clone();
                    if let Some((ctx, uuid)) = record {
                        *SEEN.lock() = load_attempts(&ctx, &uuid).await.unwrap_or_default();
                    }
                    hand_over_outcome(|| BroadcastOutcome::Accepted);
                    Ok::<_, TransactionErr>(eth_tx())
                }))))
            });
            let (answer, entries) = attempt(&swap, Vec::new());
            assert!(answer.is_ok(), "{answer:?}");
            let seen = SEEN.lock().clone();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].broadcast, RecoveryBroadcast::Sending);
            assert_eq!(seen[0].stage, Some(RecoveryStage::SpendOtherPayment));
            assert_carries(&seen[0], RecoveredSwapAction::SpentOtherPayment);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].broadcast, RecoveryBroadcast::Accepted);
            assert_carries(&entries[0], RecoveredSwapAction::SpentOtherPayment);
            std::fs::remove_dir_all(dbdir).ok();
        }

        /// T48, taker: the check would send the claim, or the refund, and no send of the stub is called.
        #[test]
        fn t48_taker_recovery_preview_stops_before_the_send() {
            static SENDS: AtomicUsize = AtomicUsize::new(0);
            TestCoin::send_taker_spends_maker_payment
                .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(counting(&SENDS)));
            TestCoin::send_taker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(counting(&SENDS)));
            for (swap, action) in [
                (taker_swap_before_its_claim(), RecoveredSwapAction::SpentOtherPayment),
                (taker_swap_before_its_refund(), RecoveredSwapAction::RefundedMyPayment),
            ] {
                let stages = Arc::new(RecoveryStages::preview_only());
                let answer = block_on(swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages.clone()));
                assert_eq!(stages.would_send(), Some((action, "ticker".to_owned())), "{answer:?}");
            }
            assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        }

        // CRD ch.51, status note of 2026-12-22 after R117: a recorded refund that can still be mined holds a new
        // refund back.
        mod recorded_refund_wait {
            use super::*;
            use std::sync::atomic::Ordering as AtomicOrdering;

            fn mock_sends(refunds: &'static AtomicUsize, claims: &'static AtomicUsize) {
                TestCoin::send_taker_refunds_payment
                    .mock_safe(move |_, _, _, _, _, _, _| MockResult::Return(counting(refunds)));
                TestCoin::send_taker_spends_maker_payment
                    .mock_safe(move |_, _, _, _, _, _, _| MockResult::Return(counting(claims)));
            }

            fn refund_ready() -> (TakerSwap, std::path::PathBuf) {
                let mut swap = taker_swap_before_its_refund();
                let dbdir = with_a_record_of_its_own(&mut swap);
                (swap, dbdir)
            }

            fn refund_found() -> (TakerSwap, std::path::PathBuf) {
                let mut swap = taker_swap_before_its_refund();
                TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
                    MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Refunded(
                        eth_tx(),
                    ))))))
                });
                let dbdir = with_a_record_of_its_own(&mut swap);
                (swap, dbdir)
            }

            fn claim_ready() -> (TakerSwap, std::path::PathBuf) {
                let mut swap = taker_swap_before_its_claim();
                let dbdir = with_a_record_of_its_own(&mut swap);
                (swap, dbdir)
            }

            fn run(
                swap: &TakerSwap,
                held: Vec<RecordedTx>,
                recorded: Vec<RecordedTx>,
            ) -> (Result<RecoveredSwap, String>, Vec<RecoveryEntry>) {
                let stages = RecoveryStages::for_legacy(recorded);
                stages.hold_back_for_recorded_refunds(held);
                let answer = block_on(recorded_attempt(&swap.ctx, swap.uuid, stages, |stages| {
                    swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages)
                }));
                (answer, entries_of(swap))
            }

            fn preview(
                swap: &TakerSwap,
                held: Vec<RecordedTx>,
            ) -> (Option<(RecoveredSwapAction, String)>, Result<RecoveredSwap, String>) {
                let stages = Arc::new(RecoveryStages::preview_only());
                stages.hold_back_for_recorded_refunds(held);
                let answer = block_on(swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages.clone()));
                (stages.would_send(), answer)
            }

            fn entries(swap: &TakerSwap) -> Vec<RecoveryEntry> { entries_of(swap) }

            recorded_refund_wait_cases!();
        }

        /// T49 items 2 and 4, taker: a found claim of the maker payment that is recorded is answered as `found`; a
        /// recorded refund that the recovery reaches is broadcast again and, taken, answered as `accepted` in the
        /// stage `send_recorded_again`. Nothing is built.
        #[test]
        fn t49_taker_recorded_claim_found_and_recorded_refund_broadcast_again() {
            static SENDS: AtomicUsize = AtomicUsize::new(0);
            TestCoin::tx_enum_from_bytes
                .mock_safe(|_, bytes| MockResult::Return(signed_eth_tx_from_bytes(bytes).map(TransactionEnum::from)));
            TestCoin::send_taker_spends_maker_payment
                .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(counting(&SENDS)));
            TestCoin::send_taker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(counting(&SENDS)));
            TestCoin::rebroadcast_recorded_spend
                .mock_safe(|_, _| MockResult::Return(Box::pin(futures::future::ready(RecordedRebroadcast::Accepted))));

            let mut swap = taker_swap_before_its_claim();
            TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
                MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                    eth_tx(),
                ))))))
            });
            let dbdir = with_a_record_of_its_own(&mut swap);
            let (answer, entries) = attempt(&swap, vec![recorded(RecoveredSwapAction::SpentOtherPayment, &eth_tx())]);
            assert_eq!(answer.map(|r| r.action), Ok(RecoveredSwapAction::SpentOtherPayment));
            assert_eq!(entries[0].broadcast, RecoveryBroadcast::Found);
            assert_carries(&entries[0], RecoveredSwapAction::SpentOtherPayment);
            std::fs::remove_dir_all(dbdir).ok();

            let mut swap = taker_swap_before_its_refund();
            let dbdir = with_a_record_of_its_own(&mut swap);
            let (answer, entries) = attempt(&swap, vec![recorded(RecoveredSwapAction::RefundedMyPayment, &eth_tx())]);
            assert_eq!(answer.map(|r| r.action), Ok(RecoveredSwapAction::RefundedMyPayment));
            assert_eq!(entries[0].broadcast, RecoveryBroadcast::Accepted);
            assert_eq!(entries[0].stage, Some(RecoveryStage::SendRecordedAgain));
            assert_carries(&entries[0], RecoveredSwapAction::RefundedMyPayment);
            std::fs::remove_dir_all(dbdir).ok();
            assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        }

        fn kept_tx_error() -> coins::TransactionFut {
            Box::new(futures01::future::err(TransactionErr::TxRecoverable(
                eth_tx(),
                "the node did not answer".to_owned(),
            )))
        }

        /// T50, taker claim and refund: a send of the run that ended with an error which kept the transaction adds one
        /// entry with `origin` `swap`, `unknown`, the action, the coin, the hash, the hex and a text; an error without
        /// a transaction adds none. The text is that of the failure event of the refund step. A failed send of the
        /// claim writes no event (§51.6M R145): its entry carries the send's error, and the run sends the claim again.
        #[test]
        fn t50_taker_run_failure_with_a_kept_transaction_is_recorded() {
            use crate::mm2::lp_swap::legacy_claim_wait::scripted as chain;

            chain::start_clock();
            chain::script(chain::Chain {
                sends: [chain::kept(eth_tx())].into(),
                ..Default::default()
            });
            let mut swap = taker_swap_before_its_claim();
            let dbdir = with_a_record_of_its_own(&mut swap);
            let (_, events) = block_on(swap.spend_maker_payment_following(
                crate::mm2::lp_swap::legacy_claim_wait::ClaimWaitPacing {
                    care_limit_secs: u64::MAX / 2,
                    ..chain::pacing()
                },
                KEPT_SEND_PACING,
            ))
            .unwrap();
            assert!(
                matches!(events.as_slice(), [TakerSwapEvent::MakerPaymentSpent(_)]),
                "the second send of the run did not end the stage with the claim"
            );
            let entries = entries_of(&swap);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].origin, RecoveryOrigin::Swap);
            assert_eq!(entries[0].broadcast, RecoveryBroadcast::Unknown);
            assert_eq!(entries[0].stage, Some(RecoveryStage::SpendOtherPayment));
            assert_carries(&entries[0], RecoveredSwapAction::SpentOtherPayment);
            let text = entries[0].error.as_deref().expect("the entry carries the send's error");
            assert!(
                text.ends_with("the node did not answer"),
                "the entry does not carry the send's error"
            );
            std::fs::remove_dir_all(dbdir).ok();

            mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
            TestCoin::send_taker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(kept_tx_error()));
            let (mut swap, _) = taker_swap_ready_to_refund(100);
            let dbdir = with_a_record_of_its_own(&mut swap);
            let (_, events) = block_on(swap.refund_taker_payment_paced(fast_pacing())).unwrap();
            let text = match events.as_slice() {
                [TakerSwapEvent::TakerPaymentRefundFailed(err)] => err.error.clone(),
                other => panic!("{other:?}"),
            };
            let entries = entries_of(&swap);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].origin, RecoveryOrigin::Swap);
            assert_eq!(entries[0].broadcast, RecoveryBroadcast::Unknown);
            assert_eq!(entries[0].stage, Some(RecoveryStage::RefundMyPayment));
            assert_carries(&entries[0], RecoveredSwapAction::RefundedMyPayment);
            assert_eq!(entries[0].error.as_deref(), Some(text.as_str()));
            assert_eq!(logged_lines_naming(&swap.uuid), vec![
                entries[0].recorded_line(&swap.uuid)
            ]);
            std::fs::remove_dir_all(dbdir).ok();

            // Without a kept transaction: no entry.
            chain::start_clock();
            chain::script(chain::Chain {
                sends: [Err(TransactionErr::Plain("the node refused".to_owned()))].into(),
                ..Default::default()
            });
            let mut swap = taker_swap_before_its_claim();
            let dbdir = with_a_record_of_its_own(&mut swap);
            block_on(swap.spend_maker_payment_following(chain::pacing(), KEPT_SEND_PACING)).unwrap();
            assert!(entries_of(&swap).is_empty());
            std::fs::remove_dir_all(dbdir).ok();
        }
    }
    /// CRD ch.51 §51.6L, taker side: T52 to T55, T57, T60 and T61 with the stub coin, a scripted chain and a scripted
    /// clock.
    pub(super) mod ch51_claim_confirm {
        use super::*;
        use crate::mm2::lp_swap::kept_send_follow::scripted as followed;
        use crate::mm2::lp_swap::legacy_claim_wait::scripted::{clock, failed, hash_of, ident, kept, lines_at, ops,
                                                               pacing, pending, script, start_clock, times_of, tx,
                                                               unsure, with_chain, Chain, Look, SECRET};
        use crate::mm2::lp_swap::legacy_claim_wait::CLAIM_WAIT_PACING;
        use crate::mm2::lp_swap::recovery_record::RecoveryOrigin;
        use coins::TransactionEnum;
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// The taker after the maker's spend of the taker payment, with the swap's secret; `lock` is the maker
        /// payment's lock time.
        fn taker_swap_with_the_secret(lock: u64) -> TakerSwap {
            let swap = taker_swap_before_its_claim();
            swap.w().secret_hash = crypto::secret_hash_algo::SecretHashAlgo::DHASH160
                .hash_secret(&SECRET)
                .into();
            swap.w().secret = H256Json::from(SECRET.as_slice());
            swap.maker_payment_lock.store(lock, Ordering::Relaxed);
            swap
        }

        /// The same with the claim `claim` recorded.
        fn taker_swap_with_claim(claim: &TransactionEnum, lock: u64) -> TakerSwap {
            let swap = taker_swap_with_the_secret(lock);
            swap.apply_event(TakerSwapEvent::MakerPaymentSpent(ident(claim)));
            swap
        }

        fn confirm(swap: &TakerSwap) -> (Option<TakerSwapCommand>, Vec<TakerSwapEvent>) {
            block_on(swap.confirm_maker_payment_spend(pacing(), followed::QUICK)).unwrap()
        }

        /// The taker's claim stage with the claim read from the HTLC record (the module shows the maker payment
        /// claimed, no claim is found): the claim is recorded as the empty placeholder, the confirm stage ends with
        /// `MakerPaymentSpendConfirmed`, and no claim is sent, broadcast, raised or read for confirmation and no
        /// claim variant is recorded.
        #[test]
        fn a_claim_read_from_the_htlc_record_is_final_in_the_claim_stages_and_nothing_is_sent_or_recorded() {
            let now = start_clock();
            let mut swap = taker_swap_with_the_secret(now + 3_600);
            let dbdir = with_a_record_of_its_own(&mut swap);
            swap.resumed_at_claim_step.store(true, Ordering::Relaxed);
            TestCoin::refunds_own_payment_by_chain.mock_safe(|_| MockResult::Return(true));
            let stand_in: TransactionEnum =
                coins::tendermint::CosmosTransaction::claim_from_record(vec![1, 2, 3], vec![4]).into();
            script(Chain {
                looks: [Look::Spent(stand_in.clone())].into(),
                ..Default::default()
            });

            let (next, events) = block_on(swap.spend_maker_payment_following(pacing(), followed::QUICK)).unwrap();

            assert!(
                matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)),
                "{next:?}"
            );
            let [TakerSwapEvent::MakerPaymentSpent(recorded)] = events.as_slice() else {
                panic!("{events:?}")
            };
            assert!(recorded.tx_hex.0.is_empty(), "no bytes of the stand-in are recorded");
            assert_eq!(*recorded, TransactionIdentifier::of_transaction(&stand_in));
            swap.apply_event(events[0].clone());

            let (next, events) = confirm(&swap);

            assert!(matches!(next, Some(TakerSwapCommand::Finish)), "{next:?}");
            assert_eq!(events, [TakerSwapEvent::MakerPaymentSpendConfirmed]);
            assert_eq!(ops(), ["look"], "no send, broadcast, raise or confirmation read");
            assert!(
                crate::mm2::lp_swap::taker_swap::taker_swap_tests::recovery_stage_two::entries_of(&swap).is_empty(),
                "no claim is recorded for recovery"
            );
            std::fs::remove_dir_all(dbdir).ok();
        }

        /// An empty recorded claim ends the confirm stage early only when it carries the placeholder hash and the
        /// coin refunds its payments by the chain. Otherwise the stage takes its old path: the recorded claim is read
        /// for confirmation.
        #[test]
        fn an_empty_recorded_claim_without_the_placeholder_hash_or_the_chain_refund_takes_the_old_path() {
            let placeholder = TransactionIdentifier::of_transaction(
                &coins::tendermint::CosmosTransaction::claim_from_record(vec![1], vec![2]).into(),
            );
            assert!(placeholder.is_record_claim_placeholder());
            // The placeholder of a refund by the chain has the same bytes and hash, and is not this one.
            assert!(!super::chain_refund_identifier().is_record_claim_placeholder());
            // (identifier, the coin refunds by the chain)
            let cases = [
                (placeholder.clone(), false),
                (TransactionIdentifier::empty(), true),
                (TransactionIdentifier::empty(), false),
                (super::chain_refund_identifier(), true),
            ];
            for (recorded, by_chain) in cases {
                let now = start_clock();
                let swap = taker_swap_with_the_secret(now + 3_600);
                swap.apply_event(TakerSwapEvent::MakerPaymentSpent(recorded));
                if by_chain {
                    TestCoin::refunds_own_payment_by_chain.mock_safe(|_| MockResult::Return(true));
                } else {
                    TestCoin::refunds_own_payment_by_chain.mock_safe(|_| MockResult::Return(false));
                }
                script(Chain {
                    reads: [Ok(())].into(),
                    ..Default::default()
                });

                let (_, events) = confirm(&swap);

                assert_eq!(events, [TakerSwapEvent::MakerPaymentSpendConfirmed]);
                assert_eq!(ops(), ["read"], "the recorded claim was read for its confirmation");
            }
        }

        fn confirm_failed_text(events: &[TakerSwapEvent]) -> String {
            match events {
                [TakerSwapEvent::MakerPaymentSpendConfirmFailed(err)] => err.error.clone(),
                other => panic!("{other:?}"),
            }
        }

        fn spend_failed_text(events: &[TakerSwapEvent]) -> String {
            match events {
                [TakerSwapEvent::MakerPaymentSpendFailed(err)] => err.error.clone(),
                other => panic!("{other:?}"),
            }
        }

        fn read_bytes(index: usize) -> Vec<u8> { with_chain(|c| c.read_args[index].0.clone()) }

        fn sent_steps() -> Vec<Option<ClaimGasStep>> { with_chain(|c| c.sent_steps.clone()) }

        /// Counts the refund gate, the refund and the look of R31a, none of which a claim stage may reach.
        fn mock_refund_chain(calls: &'static AtomicUsize) {
            mock_gate_open_counting(calls);
            TestCoin::send_taker_refunds_payment.mock_safe(move |_, _, _, _, _, _, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                MockResult::Return(Box::new(futures01::future::ok(tx(77))))
            });
            TestCoin::search_for_swap_tx_spend_my.mock_safe(move |_, _, _, _, _, _, _, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
            });
        }

        /// T52 item 1: after the claim the run goes to the confirm stage; a confirmed claim gives
        /// `MakerPaymentSpent`, `MakerPaymentSpendConfirmed` and `Finished`, in that order.
        #[test]
        fn t52_1_the_claim_goes_to_the_confirm_stage_and_a_confirmed_claim_finishes() {
            start_clock();
            let swap = taker_swap_with_the_secret(clock());
            script(Chain {
                reads: [Ok(())].into(),
                sends: [Ok(tx(1))].into(),
                ..Default::default()
            });
            let (next, mut events) = block_on(swap.spend_maker_payment()).unwrap();
            assert!(
                matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)),
                "{next:?}"
            );
            for event in events.clone() {
                swap.apply_event(event);
            }
            let (next, confirmed) = confirm(&swap);
            assert!(matches!(next, Some(TakerSwapCommand::Finish)), "{next:?}");
            for event in confirmed.clone() {
                swap.apply_event(event);
            }
            events.extend(confirmed);
            events.extend(block_on(swap.handle_command(TakerSwapCommand::Finish)).unwrap().1);
            assert!(
                matches!(events.as_slice(), [
                    TakerSwapEvent::MakerPaymentSpent(_),
                    TakerSwapEvent::MakerPaymentSpendConfirmed,
                    TakerSwapEvent::Finished
                ]),
                "{events:?}"
            );
            assert_eq!(read_bytes(0), tx(1).tx_hex());
            assert!(swap.maker_payment_spend_confirmed.load(Ordering::Relaxed));
        }

        /// T52 item 2: a swap resumed with `MakerPaymentSpent` or `MakerPaymentSpentByWatcher` as its last event
        /// resumes at the confirm stage and reads the latest claim of the record.
        #[test]
        fn t52_2_a_resumed_swap_reads_the_latest_recorded_claim() {
            for event in [
                TakerSwapEvent::MakerPaymentSpent(ident(&tx(1))),
                TakerSwapEvent::MakerPaymentSpentByWatcher(ident(&tx(1))),
            ] {
                let saved = TakerSavedEvent { timestamp: 0, event };
                assert!(matches!(
                    saved.get_command(),
                    Some(TakerSwapCommand::ConfirmMakerPaymentSpend)
                ));
            }
            start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            swap.apply_event(TakerSwapEvent::MakerPaymentSpentByWatcher(ident(&tx(2))));
            script(Chain {
                reads: [Ok(())].into(),
                ..Default::default()
            });
            confirm(&swap);
            assert_eq!(read_bytes(0), tx(2).tx_hex());
        }

        /// T52 item 3: the read asks for the swap's maker-coin confirmation count, without notarization, polling
        /// every 15 seconds.
        #[test]
        fn t52_3_the_read_asks_for_the_maker_coin_count_without_notarization() {
            start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            swap.w().data.maker_payment_confirmations = 3;
            swap.w().data.maker_payment_requires_nota = Some(true);
            script(Chain {
                reads: [Ok(())].into(),
                ..Default::default()
            });
            confirm(&swap);
            let (_, confirmations, nota, _, every) = with_chain(|c| c.read_args[0].clone());
            assert_eq!((confirmations, nota, every), (3, false, 15));
        }

        /// Maintainer decision of 2026-12-18: a claim below the swap's maker-coin count is read again, and the stage
        /// ends as confirmed only when the claim has the count.
        #[test]
        fn a_claim_below_the_maker_coin_count_does_not_end_the_stage() {
            start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            swap.w().data.maker_payment_confirmations = 3;
            script(Chain::default());
            // The claim has one confirmation at the first two reads and three from the third on.
            TestCoin::wait_for_confirmations.mock_safe(|_, tx, confirmations, nota, until, every| {
                let reads = with_chain(|c| {
                    c.read_args.push((tx.to_vec(), confirmations, nota, until, every));
                    c.read_args.len()
                });
                let has = if reads <= 2 { 1 } else { 3 };
                let answer = if confirmations <= has {
                    Ok(())
                } else {
                    Err(format!(
                        "Waited too long until {until} for transaction to be confirmed {confirmations} times"
                    ))
                };
                MockResult::Return(Box::new(futures01::future::result(answer)))
            });
            let (next, events) = confirm(&swap);
            assert!(matches!(next, Some(TakerSwapCommand::Finish)), "{next:?}");
            assert!(
                matches!(events.as_slice(), [TakerSwapEvent::MakerPaymentSpendConfirmed]),
                "{events:?}"
            );
            let asked: Vec<u64> = with_chain(|c| c.read_args.iter().map(|args| args.1).collect());
            assert_eq!(asked, [3, 3, 3]);
        }

        /// T52 item 4: a claim that is not confirmed is read again, 15 seconds apart, and is never sent again.
        #[test]
        fn t52_4_a_claim_not_confirmed_is_read_again_and_never_sent_again() {
            start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            script(Chain {
                reads: [pending(), pending(), unsure(), Ok(())].into(),
                ..Default::default()
            });
            let (_, events) = confirm(&swap);
            assert!(matches!(events.as_slice(), [
                TakerSwapEvent::MakerPaymentSpendConfirmed
            ]));
            assert_eq!(ops(), ["read", "read", "read", "read"]);
            assert_eq!(CLAIM_WAIT_PACING.read_retry_secs, 15.);
        }

        /// T52 item 5: one read waits for at most 10 minutes, and no longer than until 30 minutes before the maker
        /// payment's lock time when that moment comes first.
        #[test]
        fn t52_5_a_read_is_bounded_to_10_minutes_and_ends_before_the_lock_time() {
            for (lock_offset, expected_offset) in [(100i64, 600u64), (-100, 600), (2_000, 200), (9_000, 600)] {
                let now = start_clock();
                let lock = (now as i64 + lock_offset) as u64;
                let swap = taker_swap_with_claim(&tx(1), lock);
                script(Chain {
                    reads: [Ok(())].into(),
                    ..Default::default()
                });
                confirm(&swap);
                assert_eq!(with_chain(|c| c.read_args[0].3), now + expected_offset);
            }
        }

        /// T52 items 6 and 7, and T55 item 4: the stage has no deadline. A claim that is confirmed long after the later
        /// of the lock time and the stage entry ends as confirmed; until then no refund is built, no refundability
        /// check is asked, and no line above the debug level carries a node text.
        #[test]
        fn t52_6_and_7_a_claim_confirmed_after_days_ends_the_stage_as_confirmed() {
            static REFUND_CHAIN: AtomicUsize = AtomicUsize::new(0);
            let three_days = 3 * 24 * 60 * 60;
            for undetermined in [false, true] {
                let entered = start_clock();
                let swap = taker_swap_with_claim(&tx(1), clock());
                mock_refund_chain(&REFUND_CHAIN);
                script(Chain {
                    reads_last: true,
                    then_read: Some(Box::new(move |now, _| match now >= entered + three_days {
                        true => Ok(()),
                        false if undetermined => unsure(),
                        false => pending(),
                    })),
                    ..Default::default()
                });
                let (next, events) = confirm(&swap);
                assert!(matches!(next, Some(TakerSwapCommand::Finish)), "{next:?}");
                assert_eq!(events, [TakerSwapEvent::MakerPaymentSpendConfirmed]);
                assert!(clock() >= entered + three_days);
                for line in lines_at(Level::Warn).iter().chain(&lines_at(Level::Info)) {
                    assert!(!line.contains("node.example"), "a line carries a text of a node");
                }
                assert!(sent_steps().is_empty());
            }
            assert_eq!(REFUND_CHAIN.load(Ordering::SeqCst), 0);
        }

        /// T52 item 8: the warning of R129 is written once per wait and carries no node text.
        #[test]
        fn t52_8_the_warning_is_written_once_per_wait() {
            start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            script(Chain {
                reads: [pending(), unsure(), pending(), Ok(())].into(),
                ..Default::default()
            });
            confirm(&swap);
            let warnings = lines_at(Level::Warn);
            assert_eq!(warnings, [format!(
                "Swap {}: the ticker claim {} is not confirmed yet; its confirmation is read again every 15 s",
                swap.uuid,
                hash_of(&tx(1))
            )]);
        }

        /// T53 items 1, 2 and 7: a claim that was mined and failed is sent again after a look that finds nothing,
        /// at 1.5 times the limit; no event is written, the next read reads the new claim, one read is followed by
        /// at most one attempt, and the confirmed resend ends the stage with the one recorded claim.
        #[test]
        fn t53_1_2_and_7_a_failed_claim_is_sent_again_after_an_empty_look() {
            start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            script(Chain {
                reads: [failed(&tx(1)), Ok(())].into(),
                sends: [Ok(tx(2))].into(),
                ..Default::default()
            });
            let (next, events) = confirm(&swap);
            assert!(matches!(next, Some(TakerSwapCommand::Finish)));
            assert!(matches!(events.as_slice(), [
                TakerSwapEvent::MakerPaymentSpendConfirmed
            ]));
            assert_eq!(ops(), ["read", "look", "send Some(OneAndAHalf)", "read"]);
            assert_eq!(read_bytes(1), tx(2).tx_hex());
            assert_eq!(
                swap.r().maker_payment_spend,
                Some(ident(&tx(1))),
                "the record keeps one claim"
            );
            assert_eq!(lines_at(Level::Warn)[1], format!(
                "Swap {}: the ticker claim {} was mined and failed; sent it again as {}, attempt 1 of 3, gas limit 97500",
                swap.uuid,
                hash_of(&tx(1)),
                hash_of(&tx(2))
            ));
        }

        /// T53 item 3 and T59 item 2: three resends that were all mined and failed, at 1.5, 2 and 3 times the limit, do
        /// not end the stage: the later resends are an hour apart, at the last of these limits, and the claim they
        /// send ends the stage when it is confirmed.
        #[test]
        fn t53_3_after_three_failed_resends_one_resend_an_hour_follows() {
            let entered = start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            script(Chain {
                sends: (2..8).map(|n| Ok(tx(n))).collect(),
                then_read: Some(Box::new(|_, bytes| {
                    match (1..7).map(tx).find(|claim| claim.tx_hex() == bytes) {
                        Some(claim) => failed(&claim),
                        None => Ok(()),
                    }
                })),
                ..Default::default()
            });
            let (next, events) = confirm(&swap);
            assert!(matches!(next, Some(TakerSwapCommand::Finish)));
            assert_eq!(events, [TakerSwapEvent::MakerPaymentSpendConfirmed]);
            assert_eq!(sent_steps(), [
                Some(ClaimGasStep::OneAndAHalf),
                Some(ClaimGasStep::Double),
                Some(ClaimGasStep::Triple),
                Some(ClaimGasStep::Triple),
                Some(ClaimGasStep::Triple),
                Some(ClaimGasStep::Triple)
            ]);
            let hour = 60 * 60;
            assert_eq!(times_of("send Some(OneAndAHalf)"), [entered]);
            assert_eq!(times_of("send Some(Double)"), [entered]);
            assert_eq!(times_of("send Some(Triple)"), [
                entered,
                entered + hour,
                entered + 2 * hour,
                entered + 3 * hour
            ]);
            let warnings = lines_at(Level::Warn);
            assert!(
                warnings[3].ends_with("attempt 3 of 3, gas limit 195000"),
                "{}",
                warnings[3]
            );
            assert!(warnings[4].ends_with("attempt 4, gas limit 195000"), "{}", warnings[4]);
        }

        /// T53 item 4 and T59 item 3: a restart after two resends starts a new count of three at 1.5 times the
        /// limit; a look that finds a spend with the swap's secret adopts it, sends nothing and reads it.
        #[test]
        fn t53_4_a_restart_starts_a_new_count_and_a_found_spend_is_adopted() {
            start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            script(Chain {
                reads: [failed(&tx(1)), failed(&tx(2)), pending(), Ok(())].into(),
                read_advances: [0, 0, 5_000].into(),
                sends: [Ok(tx(2)), Ok(tx(3))].into(),
                ..Default::default()
            });
            confirm(&swap);
            assert_eq!(sent_steps(), [
                Some(ClaimGasStep::OneAndAHalf),
                Some(ClaimGasStep::Double)
            ]);

            // The restart reads the recorded claim, which is the one that failed.
            start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            script(Chain {
                reads: [failed(&tx(1)), failed(&tx(5)), failed(&tx(6)), Ok(())].into(),
                sends: [Ok(tx(5)), Ok(tx(6)), Ok(tx(7))].into(),
                ..Default::default()
            });
            confirm(&swap);
            assert_eq!(sent_steps(), [
                Some(ClaimGasStep::OneAndAHalf),
                Some(ClaimGasStep::Double),
                Some(ClaimGasStep::Triple)
            ]);

            start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            script(Chain {
                reads: [failed(&tx(1)), Ok(())].into(),
                looks: [Look::Spent(tx(3))].into(),
                ..Default::default()
            });
            let (_, events) = confirm(&swap);
            assert!(matches!(events.as_slice(), [
                TakerSwapEvent::MakerPaymentSpendConfirmed
            ]));
            assert_eq!(ops(), ["read", "look", "read"]);
            assert_eq!(read_bytes(1), tx(3).tx_hex());
            assert_eq!(lines_at(Level::Info), [format!(
                "Swap {}: the ticker payment is spent by {}, which carries the swap's secret; that claim is read from now on",
                swap.uuid,
                hash_of(&tx(3))
            )]);
        }

        /// T53 item 5: a look that finds the maker's refund in the state of the chain ends the stage at once; a look
        /// that is not answered sends nothing and is not an attempt.
        #[test]
        fn t53_5_a_found_refund_ends_at_once_and_an_unanswered_look_is_no_attempt() {
            start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            script(Chain {
                reads: [failed(&tx(1))].into(),
                looks: [Look::Refunded(tx(9))].into(),
                ..Default::default()
            });
            let (next, events) = confirm(&swap);
            assert!(matches!(next, Some(TakerSwapCommand::Finish)));
            let text = confirm_failed_text(&events);
            assert!(
                text.contains(&format!("the maker refunded its payment in {}", hash_of(&tx(9)))),
                "{text}"
            );
            assert!(sent_steps().is_empty());

            start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            script(Chain {
                reads: [failed(&tx(1)), failed(&tx(1)), Ok(())].into(),
                looks: [Look::Unanswered, Look::Nothing].into(),
                sends: [Ok(tx(2))].into(),
                ..Default::default()
            });
            let (_, events) = confirm(&swap);
            assert!(matches!(events.as_slice(), [
                TakerSwapEvent::MakerPaymentSpendConfirmed
            ]));
            assert_eq!(ops(), [
                "read",
                "look",
                "read",
                "look",
                "send Some(OneAndAHalf)",
                "read"
            ]);
            let waits = lines_at(Level::Warn).concat();
            assert_eq!(
                waits.matches("the state of the maker payment on ").count(),
                1,
                "{waits}"
            );
        }

        /// Moves `swap` to a node of its own whose records are kept in a new temporary directory.
        fn with_a_record_of_its_own(swap: &mut TakerSwap) -> std::path::PathBuf {
            let dbdir = std::env::temp_dir().join(format!("kdf-claim-confirm-{}", Uuid::new_v4()));
            swap.ctx = MmCtxBuilder::default()
                .with_conf(json!({ "netid": 8762, "dbdir": dbdir.to_string_lossy() }))
                .with_secp256k1_key_pair(key_pair_from_seed(SEED).unwrap())
                .into_mm_arc();
            swap.uuid = Uuid::new_v4();
            let (tx_sender, rx) = futures::channel::mpsc::channel(10);
            crate::mm2::lp_network::P2PContext::new(tx_sender).store_to_mm_arc(&swap.ctx);
            Box::leak(Box::new(rx));
            dbdir
        }

        /// T53 item 6 and T59 item 6: a failed send counts as an attempt and writes no event; with the kept
        /// transaction it adds an entry with `origin` `swap` and action `SpentOtherPayment`.
        #[test]
        fn t53_6_a_failed_send_is_an_attempt_with_its_entry() {
            start_clock();
            let mut swap = taker_swap_with_claim(&tx(1), clock());
            let dbdir = with_a_record_of_its_own(&mut swap);
            script(Chain {
                reads: [failed(&tx(1)), failed(&tx(1)), failed(&tx(1)), Ok(())].into(),
                sends: [kept(tx(2)), kept(tx(3)), kept(tx(4))].into(),
                ..Default::default()
            });
            let (_, events) = confirm(&swap);
            assert_eq!(events, [TakerSwapEvent::MakerPaymentSpendConfirmed]);
            let entries = block_on(load_attempts(&swap.ctx, &swap.uuid)).unwrap();
            assert_eq!(entries.len(), 3);
            for entry in &entries {
                assert_eq!(entry.origin, RecoveryOrigin::Swap);
                assert_eq!(entry.action, Some(RecoveredSwapAction::SpentOtherPayment));
            }
            assert_eq!(lines_at(Level::Warn)[1], format!(
                "Swap {}: the ticker claim {} was mined and failed; sending it again failed, attempt 1 of 3, gas limit 97500",
                swap.uuid,
                hash_of(&tx(1))
            ));
            std::fs::remove_dir_all(dbdir).ok();
        }

        /// T53 item 8: a watcher's claim that was mined and failed leads to the taker's own claim, which counts
        /// as a resend.
        #[test]
        fn t53_8_a_watchers_failed_claim_leads_to_the_takers_own_claim() {
            start_clock();
            let swap = taker_swap_with_the_secret(clock());
            swap.apply_event(TakerSwapEvent::MakerPaymentSpentByWatcher(ident(&tx(1))));
            script(Chain {
                reads: [failed(&tx(1)), Ok(())].into(),
                sends: [Ok(tx(2))].into(),
                ..Default::default()
            });
            let (_, events) = confirm(&swap);
            assert!(matches!(events.as_slice(), [
                TakerSwapEvent::MakerPaymentSpendConfirmed
            ]));
            assert_eq!(sent_steps(), [Some(ClaimGasStep::OneAndAHalf)]);
        }

        /// T54 item 1: a record that ends with `MakerPaymentSpendConfirmFailed`, `TakerPaymentWaitRefundStarted`
        /// or `TakerPaymentRefundStarted` after a claim that is not confirmed reaches the confirm stage, without
        /// an event, a refund or a look of R31a.
        #[test]
        fn t54_1_a_recorded_claim_in_a_refund_stage_goes_to_the_confirm_stage() {
            static REFUND_CHAIN: AtomicUsize = AtomicUsize::new(0);
            for last in [
                TakerSwapEvent::MakerPaymentSpendConfirmFailed("not confirmed".into()),
                TakerSwapEvent::TakerPaymentWaitRefundStarted { wait_until: 0 },
                TakerSwapEvent::TakerPaymentRefundStarted,
            ] {
                let swap = taker_swap_with_claim(&tx(1), 0);
                mock_refund_chain(&REFUND_CHAIN);
                let saved = TakerSavedEvent {
                    timestamp: 0,
                    event: last.clone(),
                };
                assert!(matches!(
                    saved.get_command(),
                    Some(TakerSwapCommand::RefundTakerPayment)
                ));
                swap.apply_event(last);
                let (next, events) = block_on(swap.refund_taker_payment()).unwrap();
                assert!(
                    matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)),
                    "{next:?}"
                );
                assert!(events.is_empty(), "{events:?}");
            }
            assert_eq!(REFUND_CHAIN.load(Ordering::SeqCst), 0);
        }

        /// T54 item 2 and T60 item 6: a record that holds `TakerPaymentSpent` and ends with
        /// `MakerPaymentSpendFailed`, with no claim, reaches the claim stage of R137 and builds no refund.
        #[test]
        fn t54_2_a_failed_claim_send_in_a_refund_stage_goes_to_the_claim_stage() {
            static REFUND_CHAIN: AtomicUsize = AtomicUsize::new(0);
            let swap = taker_swap_with_the_secret(0);
            mock_refund_chain(&REFUND_CHAIN);
            let last = TakerSwapEvent::MakerPaymentSpendFailed("the send failed".into());
            let saved = TakerSavedEvent {
                timestamp: 0,
                event: last.clone(),
            };
            assert!(matches!(
                saved.get_command(),
                Some(TakerSwapCommand::RefundTakerPayment)
            ));
            swap.apply_event(last);
            let (next, events) = block_on(swap.refund_taker_payment()).unwrap();
            assert!(
                matches!(next, Some(TakerSwapCommand::SpendMakerPaymentAfterFailedSend)),
                "{next:?}"
            );
            assert!(events.is_empty(), "{events:?}");
            assert_eq!(REFUND_CHAIN.load(Ordering::SeqCst), 0);
        }

        /// T54 items 3 and 4: a record without `TakerPaymentSpent` stays in the refund chain, and so does a
        /// record with a confirmed claim; `TakerPaymentRefunded` is finished without a build.
        #[test]
        fn t54_3_and_4_other_records_keep_the_refund_chain_and_a_refund_finishes() {
            let (swap, _, _) = taker_swap_with_saved_htlc_key();
            swap.apply_event(TakerSwapEvent::TakerPaymentWaitRefundStarted { wait_until: 0 });
            assert!(swap.refund_hand_over().is_none());

            let swap = taker_swap_with_claim(&tx(1), 0);
            swap.apply_event(TakerSwapEvent::MakerPaymentSpendConfirmed);
            assert!(swap.refund_hand_over().is_none());

            let saved = TakerSavedEvent {
                timestamp: 0,
                event: TakerSwapEvent::TakerPaymentRefunded(Some(ident(&tx(1)))),
            };
            assert!(matches!(saved.get_command(), Some(TakerSwapCommand::Finish)));
            let saved = TakerSavedEvent {
                timestamp: 0,
                event: TakerSwapEvent::MakerPaymentSpendConfirmed,
            };
            assert!(matches!(saved.get_command(), Some(TakerSwapCommand::Finish)));
        }

        /// T55 items 2 and 5 on the engine side (item 4 is in the test of T52 items 6 and 7): a read that is
        /// undetermined (one node reports the claim failed or confirmed, the other not) leads to no look and no
        /// resend, and the stage reads again.
        #[test]
        fn t55_2_and_5_an_undetermined_read_is_read_again_without_a_resend() {
            start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            script(Chain {
                reads: [unsure(), unsure(), Ok(())].into(),
                ..Default::default()
            });
            let (_, events) = confirm(&swap);
            assert!(matches!(events.as_slice(), [
                TakerSwapEvent::MakerPaymentSpendConfirmed
            ]));
            assert_eq!(ops(), ["read", "read", "read"]);
        }

        /// A finished taker record: the start of the saved swap, then `events`, then `Finished`.
        fn record_ending_with(events: Vec<TakerSwapEvent>) -> TakerSavedSwap {
            let mut saved: TakerSavedSwap = json::from_str(SAVED_WITH_TAKER_COIN_HTLC_PUB).unwrap();
            saved.events.truncate(6);
            saved.events.extend(
                events
                    .into_iter()
                    .chain([TakerSwapEvent::Finished])
                    .map(|event| TakerSavedEvent { timestamp: 0, event }),
            );
            saved
        }

        /// T57 item 1: the `recoverable` flag of a finished taker record.
        #[test]
        fn t57_1_the_flag_follows_the_claim_events() {
            let spent = || {
                TakerSwapEvent::TakerPaymentSpent(TakerPaymentSpentData {
                    transaction: ident(&tx(1)),
                    secret: H256Json::default(),
                })
            };
            let claim = || TakerSwapEvent::MakerPaymentSpent(ident(&tx(2)));
            let sent = || TakerSwapEvent::TakerPaymentSent(ident(&tx(3)));
            let cases = [
                (
                    vec![sent(), spent(), claim(), TakerSwapEvent::MakerPaymentSpendConfirmed],
                    false,
                ),
                (vec![sent(), spent(), claim()], false),
                (
                    vec![
                        sent(),
                        spent(),
                        claim(),
                        TakerSwapEvent::MakerPaymentSpendConfirmFailed("x".into()),
                    ],
                    true,
                ),
                (
                    vec![
                        sent(),
                        spent(),
                        claim(),
                        TakerSwapEvent::MakerPaymentSpendConfirmFailed("x".into()),
                        TakerSwapEvent::TakerPaymentWaitRefundStarted { wait_until: 0 },
                        TakerSwapEvent::TakerPaymentRefundStarted,
                        TakerSwapEvent::TakerPaymentRefundFailed("x".into()),
                    ],
                    true,
                ),
                (
                    vec![sent(), spent(), TakerSwapEvent::MakerPaymentSpendFailed("x".into())],
                    true,
                ),
            ];
            for (events, recoverable) in cases {
                let names: Vec<String> = events.iter().map(|e| e.status_str()).collect();
                assert_eq!(record_ending_with(events).is_recoverable(), recoverable, "{names:?}");
            }
        }

        /// A finished taker swap whose claim `claim` is recorded, or none.
        fn finished_taker_swap(claim: Option<&TransactionEnum>) -> TakerSwap {
            let swap = taker_swap_with_the_secret(0);
            if let Some(claim) = claim {
                swap.apply_event(TakerSwapEvent::MakerPaymentSpent(ident(claim)));
            } else {
                swap.apply_event(TakerSwapEvent::MakerPaymentSpendFailed("the send failed".into()));
            }
            swap.apply_event(TakerSwapEvent::Finished);
            swap
        }

        /// T57 item 2, as the plan `legacy-claim-finality-and-fee-raise` (part 2) changes it: a record with
        /// `MakerPaymentSpendConfirmed` is refused as before when one look finds its claim, final at the swap's
        /// count; nothing is built.
        #[test]
        fn t57_2_a_confirmed_claim_found_on_the_chain_is_refused() {
            let swap = finished_taker_swap(Some(&tx(1)));
            swap.apply_event(TakerSwapEvent::MakerPaymentSpendConfirmed);
            script(Chain {
                looks: [Look::Spent(tx(1))].into(),
                ..Default::default()
            });
            let err = block_on(swap.recover_funds()).unwrap_err();
            assert!(
                err.contains("Maker payment is spent and its claim is confirmed"),
                "{err}"
            );
            assert_eq!(ops(), ["look"]);
        }

        /// T57 items 3, 6 and 7: a claim without confirmation is sent again at three times the limit when the
        /// maker payment is unspent; a spend, a refund or an undetermined search is answered with an error and
        /// nothing is built. A record without a claim gets the normal limit. No event is appended.
        #[test]
        fn t57_3_6_and_7_the_recovery_of_a_recorded_claim() {
            let swap = finished_taker_swap(Some(&tx(1)));
            script(Chain::default());
            let recovered = block_on(swap.recover_funds()).unwrap();
            assert_eq!(recovered.action, RecoveredSwapAction::SpentOtherPayment);
            assert_eq!(sent_steps(), [Some(ClaimGasStep::Triple)]);
            assert_eq!(swap.r().maker_payment_spend, Some(ident(&tx(1))), "no event is applied");

            for (look, expected) in [
                (
                    Look::Spent(tx(4)),
                    format!("Maker payment was already spent by ticker tx {}", hash_of(&tx(4))),
                ),
                (
                    Look::Refunded(tx(5)),
                    format!("Maker payment was already refunded by ticker tx {}", hash_of(&tx(5))),
                ),
                (Look::Unanswered, "when trying to find maker payment spend".to_owned()),
            ] {
                let swap = finished_taker_swap(Some(&tx(1)));
                script(Chain {
                    looks: [look].into(),
                    ..Default::default()
                });
                let err = block_on(swap.recover_funds()).unwrap_err();
                assert!(err.contains(&expected), "{err}");
                assert!(sent_steps().is_empty());
            }

            let swap = finished_taker_swap(None);
            script(Chain::default());
            block_on(swap.recover_funds()).unwrap();
            assert_eq!(sent_steps(), [None]);
        }

        /// T57 items 4 and 5: the preview answers `would_send` for an unspent maker payment and `would_refuse` for a
        /// spent one; the recovery's claim is an entry of `attempts`.
        #[test]
        fn t57_4_and_5_preview_and_attempts() {
            let swap = finished_taker_swap(Some(&tx(1)));
            script(Chain::default());
            let stages = Arc::new(RecoveryStages::preview_only());
            block_on(swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages.clone())).ok();
            assert_eq!(
                stages.would_send(),
                Some((RecoveredSwapAction::SpentOtherPayment, "ticker".to_owned()))
            );
            assert!(sent_steps().is_empty());

            script(Chain {
                looks: [Look::Spent(tx(4))].into(),
                ..Default::default()
            });
            let stages = Arc::new(RecoveryStages::preview_only());
            let answer = block_on(swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages.clone()));
            assert!(answer.is_err());
            assert_eq!(stages.would_send(), None);

            let mut swap = finished_taker_swap(Some(&tx(1)));
            let dbdir = with_a_record_of_its_own(&mut swap);
            script(Chain::default());
            let answer = block_on(recorded_attempt(
                &swap.ctx,
                swap.uuid,
                RecoveryStages::for_legacy(Vec::new()),
                |stages| swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages),
            ));
            assert!(answer.is_ok(), "{answer:?}");
            let entries = block_on(load_attempts(&swap.ctx, &swap.uuid)).unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].action, Some(RecoveredSwapAction::SpentOtherPayment));
            std::fs::remove_dir_all(dbdir).ok();
        }

        fn claim_again(swap: &TakerSwap) -> (Option<TakerSwapCommand>, Vec<TakerSwapEvent>) {
            block_on(swap.spend_maker_payment_after_failed_send(pacing(), followed::QUICK)).unwrap()
        }

        /// T60 items 1 and 2: an unspent maker payment gets the claim at the normal limit; a spend with the swap's
        /// secret is recorded with nothing sent. Both go on to the confirm stage.
        #[test]
        fn t60_1_and_2_the_claim_is_sent_or_a_found_spend_is_recorded() {
            start_clock();
            let swap = taker_swap_with_the_secret(clock());
            script(Chain {
                sends: [Ok(tx(2))].into(),
                ..Default::default()
            });
            let (next, events) = claim_again(&swap);
            assert!(matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)));
            assert_eq!(events, [TakerSwapEvent::MakerPaymentSpent(ident(&tx(2)))]);
            assert_eq!(ops(), ["look", "send None"]);

            start_clock();
            let swap = taker_swap_with_the_secret(clock());
            script(Chain {
                looks: [Look::Spent(tx(3))].into(),
                ..Default::default()
            });
            let (next, events) = claim_again(&swap);
            assert!(matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)));
            assert_eq!(events, [TakerSwapEvent::MakerPaymentSpent(ident(&tx(3)))]);
            assert!(sent_steps().is_empty());
        }

        /// T60 items 3 and 4: a found refund ends with `MakerPaymentSpendFailed` naming it; an unanswered look
        /// sends nothing and looks again after 30 s.
        #[test]
        fn t60_3_and_4_a_refund_ends_and_an_unanswered_look_is_repeated() {
            start_clock();
            let swap = taker_swap_with_the_secret(clock());
            script(Chain {
                looks: [Look::Refunded(tx(4))].into(),
                ..Default::default()
            });
            let (next, events) = claim_again(&swap);
            assert!(matches!(next, Some(TakerSwapCommand::Finish)));
            assert_eq!(
                spend_failed_text(&events),
                format!(
                    "The maker refunded its ticker payment in {}; the maker payment cannot be claimed",
                    hash_of(&tx(4))
                )
            );
            assert!(sent_steps().is_empty());

            start_clock();
            let swap = taker_swap_with_the_secret(clock());
            script(Chain {
                looks: [Look::Unanswered, Look::Nothing].into(),
                ..Default::default()
            });
            let (_, events) = claim_again(&swap);
            assert!(matches!(events.as_slice(), [TakerSwapEvent::MakerPaymentSpent(_)]));
            assert_eq!(ops(), ["look", "look", "send None"]);
            let looks = times_of("look");
            assert_eq!(looks[1] - looks[0], 30);
        }

        /// T60 items 5 and 6: neither three failed sends nor hours without an answer end the stage. Each failed send
        /// that kept its transaction has its entry, and no refund is built.
        #[test]
        fn t60_5_and_6_failed_sends_and_hours_without_an_answer_do_not_end_the_stage() {
            static REFUND_CHAIN: AtomicUsize = AtomicUsize::new(0);
            let entered = start_clock();
            let mut swap = taker_swap_with_the_secret(clock());
            let dbdir = with_a_record_of_its_own(&mut swap);
            mock_refund_chain(&REFUND_CHAIN);
            script(Chain {
                sends: [kept(tx(2)), kept(tx(3)), kept(tx(4)), Ok(tx(5))].into(),
                ..Default::default()
            });
            let (next, events) = claim_again(&swap);
            assert!(matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)));
            assert_eq!(events, [TakerSwapEvent::MakerPaymentSpent(ident(&tx(5)))]);
            assert_eq!(ops(), [
                "look",
                "send None",
                "look",
                "send None",
                "look",
                "send None",
                "look",
                "send None"
            ]);
            assert_eq!(times_of("send None"), [
                entered,
                entered + 15,
                entered + 30,
                entered + 90
            ]);
            // R137 item 2: each failed send that kept its transaction has its entry.
            let entries = block_on(load_attempts(&swap.ctx, &swap.uuid)).unwrap();
            assert_eq!(entries.len(), 3);
            assert!(entries.iter().all(|e| e.origin == RecoveryOrigin::Swap));
            assert_eq!(lines_at(Level::Warn), [
                attempt_line(&swap, 1),
                attempt_line(&swap, 2),
                attempt_line(&swap, 3)
            ]);
            std::fs::remove_dir_all(dbdir).ok();

            let entered = start_clock();
            let swap = taker_swap_with_the_secret(clock());
            mock_refund_chain(&REFUND_CHAIN);
            script(Chain {
                looks: [Look::Unanswered, Look::Unanswered, Look::Unanswered, Look::Nothing].into(),
                look_secs: 4_000,
                ..Default::default()
            });
            let (_, events) = claim_again(&swap);
            assert!(matches!(events.as_slice(), [TakerSwapEvent::MakerPaymentSpent(_)]));
            assert_eq!(ops(), ["look", "look", "look", "look", "send None"]);
            assert!(clock() >= entered + 16_000);
            assert_eq!(REFUND_CHAIN.load(Ordering::SeqCst), 0);
        }

        // ---- CRD ch.51 §51.6M: the taker's claim send that fails in a run (R145), and its follow-up (R140 to R144)

        /// The end of a claim stage whose look finds the maker's refund `refund`.
        fn refunded_text(refund: &TransactionEnum) -> String {
            format!(
                "The maker refunded its ticker payment in {}; the maker payment cannot be claimed",
                hash_of(refund)
            )
        }

        /// A send error that kept no transaction.
        pub(crate) fn no_tx_error() -> coins::TransactionErr {
            coins::TransactionErr::Plain("the node refused".to_owned())
        }

        /// The claim stage of a run with the scripted clock and without sleeps; `follow` paces the wait of R142.
        fn claim_in_a_run(swap: &TakerSwap, follow: KeptSendPacing) -> (Option<TakerSwapCommand>, Vec<TakerSwapEvent>) {
            block_on(swap.spend_maker_payment_following(pacing(), follow)).unwrap()
        }

        pub(crate) fn attempt_line(swap: &TakerSwap, attempt: u32) -> String {
            format!(
                "Swap {}: sending the claim of the ticker maker payment failed, try {}; the node keeps trying until \
                 the claim is in or the maker's refund is confirmed",
                swap.uuid, attempt
            )
        }

        /// R145 (replaces T60 item 7): a claim send that fails in a run does not finish the swap. It is the first
        /// of the sends of R137: no event is written for it, the entry of R118 is added when the error kept
        /// the transaction, and the look of R137 item 1 and the next send follow. On a coin without the read of
        /// R141 nothing is asked about the kept transaction.
        #[test]
        fn t60_7_a_failed_claim_send_in_a_run_is_the_first_send_of_the_run() {
            start_clock();
            let mut swap = taker_swap_with_the_secret(clock());
            let dbdir = with_a_record_of_its_own(&mut swap);
            script(Chain {
                sends: [kept(tx(2)), Ok(tx(3))].into(),
                ..Default::default()
            });
            let (next, events) = claim_in_a_run(&swap, followed::QUICK);
            assert!(
                matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)),
                "the run did not go on to the confirm stage"
            );
            // The one event of the stage is the claim of the second send.
            assert_eq!(events, [TakerSwapEvent::MakerPaymentSpent(ident(&tx(3)))]);
            assert_eq!(ops(), ["send None", "look", "send None"]);
            let entries = block_on(load_attempts(&swap.ctx, &swap.uuid)).unwrap();
            std::fs::remove_dir_all(dbdir).ok();
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].origin, RecoveryOrigin::Swap);
            assert_eq!(entries[0].action, Some(RecoveredSwapAction::SpentOtherPayment));
            assert_eq!(entries[0].tx_hash, Some(tx(2).tx_hash()));
            let text = entries[0].error.as_deref().expect("the entry carries the send's error");
            assert!(
                text.ends_with("the node did not answer"),
                "the entry does not carry the send's error alone"
            );
            assert_eq!(lines_at(Level::Warn), [attempt_line(&swap, 1)]);
            assert!(
                followed::lines(&swap.uuid).is_empty(),
                "a coin without the read wrote a line of a wait"
            );
            // The look follows the failed send after the wait between the reads of the claim stages.
            assert_eq!(CLAIM_WAIT_PACING.read_retry_secs, 15.);

            // An error that kept no transaction: the same, without an entry.
            start_clock();
            let mut swap = taker_swap_with_the_secret(clock());
            let dbdir = with_a_record_of_its_own(&mut swap);
            script(Chain {
                sends: [Err(no_tx_error()), Ok(tx(3))].into(),
                ..Default::default()
            });
            let (_, events) = claim_in_a_run(&swap, followed::QUICK);
            assert_eq!(events, [TakerSwapEvent::MakerPaymentSpent(ident(&tx(3)))]);
            assert_eq!(ops(), ["send None", "look", "send None"]);
            let entries = block_on(load_attempts(&swap.ctx, &swap.uuid)).unwrap();
            std::fs::remove_dir_all(dbdir).ok();
            assert!(entries.is_empty(), "a send that kept no transaction added an entry");
        }

        /// R145: three failed sends of a run do not finish the swap: the tries go on at longer pauses, with a look
        /// before each, until a claim is in. No event is written for a failed try and no refund chain starts.
        #[test]
        fn r145_three_failed_sends_of_a_run_are_followed_by_more_tries() {
            static REFUND_CHAIN: AtomicUsize = AtomicUsize::new(0);
            let entered = start_clock();
            let mut swap = taker_swap_with_the_secret(clock());
            let dbdir = with_a_record_of_its_own(&mut swap);
            mock_refund_chain(&REFUND_CHAIN);
            script(Chain {
                sends: [kept(tx(2)), kept(tx(3)), kept(tx(4)), kept(tx(5)), Ok(tx(6))].into(),
                ..Default::default()
            });
            let (next, events) = claim_in_a_run(&swap, followed::QUICK);
            assert!(
                matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)),
                "the run did not go on to the confirm stage"
            );
            assert_eq!(events, [TakerSwapEvent::MakerPaymentSpent(ident(&tx(6)))]);
            assert_eq!(ops(), [
                "send None",
                "look",
                "send None",
                "look",
                "send None",
                "look",
                "send None",
                "look",
                "send None"
            ]);
            assert_eq!(times_of("send None"), [
                entered,
                entered + 15,
                entered + 30,
                entered + 90,
                entered + 210
            ]);
            let entries = block_on(load_attempts(&swap.ctx, &swap.uuid)).unwrap();
            std::fs::remove_dir_all(dbdir).ok();
            assert_eq!(entries.len(), 4);
            assert!(
                entries.iter().all(|e| e.origin == RecoveryOrigin::Swap),
                "an entry of a failed send of the run has another origin"
            );
            let lines: Vec<String> = (1..=4).map(|attempt| attempt_line(&swap, attempt)).collect();
            assert_eq!(lines_at(Level::Warn), lines);
            assert_eq!(REFUND_CHAIN.load(Ordering::SeqCst), 0);
        }

        /// R145: the look after the failed first send can end the stage. A spend with the swap's secret is
        /// recorded as the claim and nothing more is sent; the maker's refund ends the stage with its text, also when
        /// the looks before it were not answered for hours.
        #[test]
        fn r145_the_look_after_a_failed_first_send_can_end_the_stage() {
            start_clock();
            let mut swap = taker_swap_with_the_secret(clock());
            let dbdir = with_a_record_of_its_own(&mut swap);
            script(Chain {
                sends: [kept(tx(2))].into(),
                looks: [Look::Spent(tx(5))].into(),
                ..Default::default()
            });
            let (next, events) = claim_in_a_run(&swap, followed::QUICK);
            std::fs::remove_dir_all(dbdir).ok();
            assert!(
                matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)),
                "the run did not go on to the confirm stage"
            );
            assert_eq!(events, [TakerSwapEvent::MakerPaymentSpent(ident(&tx(5)))]);
            assert_eq!(ops(), ["send None", "look"]);

            start_clock();
            let mut swap = taker_swap_with_the_secret(clock());
            let dbdir = with_a_record_of_its_own(&mut swap);
            script(Chain {
                sends: [kept(tx(2))].into(),
                looks: [Look::Unanswered, Look::Unanswered, Look::Refunded(tx(9))].into(),
                look_secs: 4_000,
                ..Default::default()
            });
            let (next, events) = claim_in_a_run(&swap, followed::QUICK);
            std::fs::remove_dir_all(dbdir).ok();
            assert!(
                matches!(next, Some(TakerSwapCommand::Finish)),
                "the run did not end at the finish"
            );
            assert_eq!(spend_failed_text(&events), refunded_text(&tx(9)));
            assert_eq!(ops(), ["send None", "look", "look", "look"]);
        }

        // ---- CRD ch.51 T68 item 3: the transaction of the failed send in the claim-failed event ----

        /// The member `failed_tx` of the claim-failed event that ends the claim stage with `events`.
        fn spend_failed_tx(events: &[TakerSwapEvent]) -> Option<TransactionIdentifier> {
            match events {
                [TakerSwapEvent::MakerPaymentSpendFailed(err)] => err.failed_tx.clone(),
                _ => panic!("the claim stage did not end with its failure event"),
            }
        }

        /// T68 item 3, the taker's claim (CRD ch.51, note of 2026-12-14 after R50A, item 1): the stage ends as failed
        /// only when the maker payment is found refunded, and that event holds no transaction: not after failed sends
        /// that kept theirs, and not in a stage that sent nothing.
        #[test]
        fn t68_the_claim_failed_event_of_a_found_refund_holds_no_transaction() {
            start_clock();
            let mut swap = taker_swap_with_the_secret(clock());
            let dbdir = with_a_record_of_its_own(&mut swap);
            script(Chain {
                sends: [kept(tx(2)), kept(tx(3)), kept(tx(4))].into(),
                looks: [Look::Nothing, Look::Nothing, Look::Refunded(tx(9))].into(),
                ..Default::default()
            });
            let (_, events) = claim_in_a_run(&swap, followed::QUICK);
            std::fs::remove_dir_all(dbdir).ok();
            assert_eq!(sent_steps().len(), 3);
            assert!(
                spend_failed_text(&events) == refunded_text(&tx(9)) && spend_failed_tx(&events).is_none(),
                "the claim-failed event after failed sends holds the member"
            );

            start_clock();
            let swap = taker_swap_with_the_secret(clock());
            script(Chain {
                looks: [Look::Refunded(tx(4))].into(),
                ..Default::default()
            });
            let (_, events) = claim_again(&swap);
            assert!(
                sent_steps().is_empty()
                    && spend_failed_text(&events) == refunded_text(&tx(4))
                    && spend_failed_tx(&events).is_none(),
                "the claim-failed event of a found refund holds the member"
            );
        }

        /// The claim stage of a run whose first claim send ends with `err`, on a coin that answers about the kept
        /// transaction as `coin` says. The look after that send finds the maker's refund, which ends the stage.
        fn run_claim(coin: followed::Coin, err: coins::TransactionErr, follow: KeptSendPacing) -> followed::StepRun {
            start_clock();
            let mut swap = taker_swap_with_the_secret(clock());
            let dbdir = with_a_record_of_its_own(&mut swap);
            script(Chain {
                sends: [Err(err)].into(),
                looks: [Look::Refunded(tx(9))].into(),
                ..Default::default()
            });
            followed::coin_answers(coin, &followed::kept_tx());
            let (next, events) = claim_in_a_run(&swap, follow);
            let entries = block_on(load_attempts(&swap.ctx, &swap.uuid)).unwrap();
            std::fs::remove_dir_all(dbdir).ok();
            let sent = match events.as_slice() {
                [TakerSwapEvent::MakerPaymentSpent(claim)] => {
                    assert!(
                        matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)),
                        "a claim that counts as sent is not followed by the confirm stage"
                    );
                    assert_eq!(ops(), ["send None"]);
                    Some(claim.tx_hash.0.clone())
                },
                [TakerSwapEvent::MakerPaymentSpendFailed(err)] => {
                    assert!(
                        matches!(next, Some(TakerSwapCommand::Finish)),
                        "the found refund did not end the stage at the finish"
                    );
                    // R145: the text of the event names the refund; the wait changes no word of it.
                    assert_eq!(err.error, refunded_text(&tx(9)));
                    assert_eq!(ops(), ["send None", "look"]);
                    None
                },
                _ => panic!("the claim stage ended with other events than its claim or its failure"),
            };
            followed::StepRun {
                uuid: swap.uuid,
                ticker: swap.maker_coin.ticker().to_owned(),
                sent,
                // R145: a failed send of the claim writes no event; its text is in its entry of R118.
                stored: entries.first().and_then(|entry| entry.error.clone()),
                entries: entries.len(),
            }
        }

        const CLAIM: followed::Step = followed::Step {
            run: run_claim,
            role: "taker",
            step: FollowedStep::Claim,
            records: true,
        };

        /// R143, taker's claim: a claim a node holds at the first ask is recorded as `MakerPaymentSpent`, and the
        /// confirm stage follows; nothing more is sent.
        #[test]
        fn a_taker_claim_held_at_the_first_ask_counts_as_sent() { followed::check_held_at_the_first_ask(&CLAIM); }

        /// R142 item 3, taker's claim: a broadcast of the same bytes that a node takes gives the same end.
        #[test]
        fn a_taker_claim_not_taken_and_then_taken_at_a_broadcast_counts_as_sent() {
            followed::check_not_taken_then_a_broadcast_a_node_takes(&CLAIM);
        }

        /// R142 item 3, R145, taker's claim: a send every node refused is not broadcast again; after two asks the
        /// entry of R118 is added and the looks and sends of R137 follow.
        #[test]
        fn a_taker_claim_every_node_refused_is_not_broadcast_again() {
            followed::check_a_send_every_node_refused(&CLAIM);
        }

        /// R142 item 3, R144, taker's claim: past the bound two asks end the wait; the entry names that end.
        #[test]
        fn a_taker_claim_not_taken_past_the_bound_goes_on_with_its_phrase_in_the_entry() {
            followed::check_not_taken_past_the_rebroadcast_bound(&CLAIM);
        }

        /// R142 item 5, R144, taker's claim: a wait that reaches its bound goes on with the phrase of the bound
        /// in the entry.
        #[test]
        fn a_taker_claim_undetermined_to_the_bound_goes_on_with_the_phrase_of_the_bound() {
            followed::check_undetermined_to_the_bound(&CLAIM);
        }

        /// R141 item 1, taker's claim: a claim that is mined and failed is held; the confirm stage owns it.
        #[test]
        fn a_taker_claim_mined_and_failed_is_held() { followed::check_mined_and_failed(&CLAIM); }

        /// R140, R145, taker's claim: a send error without a transaction, and a coin without the read, are not
        /// followed; the looks and sends of R137 come at once.
        #[test]
        fn a_taker_claim_send_that_is_not_followed_goes_on_at_once() {
            followed::check_a_send_that_is_not_followed(&CLAIM);
        }

        /// T91, taker's claim: a claim refused for its signatures is named in the text of its entry in the record
        /// file (R118), which a failed send of the claim writes in the place of an event (R145), and in one line. The
        /// kind of the failure is tested with `claim_failure_kind` and through a request.
        #[test]
        fn t91_a_taker_claim_refused_for_its_signatures_is_named_in_its_entry_and_one_line() {
            followed::check_a_refused_signature_is_named(&CLAIM, followed::StoredText::EntryOfAKeptSend);
        }

        /// R145: a later send of the run that kept its transaction is followed as the first one is; a transaction
        /// a node holds ends the stage as the claim, without an entry of R118.
        #[test]
        fn r145_a_later_send_of_the_run_that_kept_its_transaction_is_followed() {
            start_clock();
            let mut swap = taker_swap_with_the_secret(clock());
            let dbdir = with_a_record_of_its_own(&mut swap);
            let kept_tx = followed::kept_tx();
            script(Chain {
                sends: [Err(no_tx_error()), Err(followed::send_error_keeping(&kept_tx, None))].into(),
                ..Default::default()
            });
            let coin = followed::Coin {
                reads: &[followed::Read::Held],
                ..followed::COIN
            };
            followed::coin_answers(coin, &kept_tx);
            let (next, events) = claim_in_a_run(&swap, followed::QUICK);
            let entries = block_on(load_attempts(&swap.ctx, &swap.uuid)).unwrap();
            std::fs::remove_dir_all(dbdir).ok();
            assert!(
                matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)),
                "the run did not go on to the confirm stage"
            );
            assert_eq!(events, [TakerSwapEvent::MakerPaymentSpent(ident(&kept_tx))]);
            assert_eq!(ops(), ["send None", "look", "send None"]);
            assert_eq!(followed::reads(), 1);
            assert!(entries.is_empty(), "a claim a node holds added an entry of R118");
            assert_eq!(lines_at(Level::Warn), [attempt_line(&swap, 1), attempt_line(&swap, 2)]);
        }

        /// R145, taker's claim: another transaction used the nonce of every claim the run sent, or has it at every
        /// ask. Each of them is followed by a look and one new claim, and none of them is asked about again before
        /// the next send.
        #[test]
        fn r145_a_claim_whose_nonce_was_used_is_followed_by_a_look_and_a_new_claim() {
            use crate::mm2::lp_swap::kept_send_follow::resend_cases::{GONE, TAKEN};

            for coin in [GONE, TAKEN] {
                start_clock();
                let mut swap = taker_swap_with_the_secret(clock());
                let dbdir = with_a_record_of_its_own(&mut swap);
                let claims = [tx(2), tx(3), tx(4)];
                script(Chain {
                    sends: claims.clone().map(kept).into_iter().chain([Ok(tx(5))]).collect(),
                    ..Default::default()
                });
                followed::coin_answers_about(&[(&claims[0], coin), (&claims[1], coin), (&claims[2], coin)]);
                let mut alone = Vec::new();
                for claim in &claims {
                    // The reads of one wait, counted on a wait of its own.
                    let err = followed::send_error_keeping(claim, None);
                    let followed_one = followed_send(&swap.maker_coin, &err);
                    let end = wait_if_followed(
                        followed_one,
                        &swap.uuid,
                        "taker",
                        FollowedStep::Claim,
                        None,
                        followed::QUICK,
                    );
                    assert!(matches!(block_on(end), KeptSendEnd::NonceUsed(_)));
                    alone.push(followed::asked_about(claim));
                }
                followed::coin_answers_about(&[(&claims[0], coin), (&claims[1], coin), (&claims[2], coin)]);
                let (next, events) = claim_in_a_run(&swap, followed::QUICK);
                let entries = block_on(load_attempts(&swap.ctx, &swap.uuid)).unwrap();
                std::fs::remove_dir_all(dbdir).ok();
                assert!(
                    matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)),
                    "the run did not go on to the confirm stage"
                );
                assert_eq!(events, [TakerSwapEvent::MakerPaymentSpent(ident(&tx(5)))]);
                assert_eq!(ops(), [
                    "send None",
                    "look",
                    "send None",
                    "look",
                    "send None",
                    "look",
                    "send None"
                ]);
                let recorded: Vec<_> = entries.into_iter().map(|entry| entry.tx_hash).collect();
                assert_eq!(recorded, claims.clone().map(|claim| Some(claim.tx_hash())));
                for (claim, alone) in claims.iter().zip(alone) {
                    assert!(alone.0 >= 1, "a claim that kept its transaction was not followed");
                    assert_eq!(
                        followed::asked_about(claim),
                        alone,
                        "a claim whose nonce was used was asked about again"
                    );
                }
            }
        }

        /// R142 item 5, taker's claim: the wait for a kept claim has no other end than its own bound: long after the
        /// maker payment's lock time it still asks until a node holds the claim.
        #[test]
        fn r145_the_wait_of_a_claim_is_not_cut_short_by_the_lock_time() {
            start_clock();
            let mut swap = taker_swap_with_the_secret(clock() - 100_000);
            let dbdir = with_a_record_of_its_own(&mut swap);
            let kept_tx = followed::kept_tx();
            script(Chain {
                sends: [Err(followed::send_error_keeping(&kept_tx, None))].into(),
                ..Default::default()
            });
            let coin = followed::Coin {
                reads: &[
                    followed::Read::Undetermined,
                    followed::Read::Undetermined,
                    followed::Read::Held,
                ],
                ..followed::COIN
            };
            followed::coin_answers(coin, &kept_tx);
            let (_, events) = claim_in_a_run(&swap, followed::QUICK);
            let entries = block_on(load_attempts(&swap.ctx, &swap.uuid)).unwrap();
            std::fs::remove_dir_all(dbdir).ok();
            assert_eq!(events, [TakerSwapEvent::MakerPaymentSpent(ident(&kept_tx))]);
            assert_eq!(followed::reads(), 3);
            assert!(entries.is_empty(), "a claim a node holds added an entry of R118");
            followed::assert_no_node_text(&swap.uuid, &[]);
        }

        /// T61 items 1 to 5, taker: on a coin whose claim is a UTXO-based transaction an unconfirmed claim is
        /// broadcast again with the same bytes 600 s after the stage began and every 600 s after that, each after
        /// a look, also one without an agreed answer; a look that finds the current claim broadcasts nothing; a
        /// refused broadcast changes nothing; a found refund ends the stage when it has one confirmation.
        #[test]
        fn t61_taker_the_same_bytes_are_broadcast_again() {
            TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true));
            let entered = start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            script(Chain {
                reads: [pending(), pending(), pending(), pending(), Ok(())].into(),
                read_secs: 600,
                looks: [Look::Nothing, Look::Spent(tx(1)), Look::Unanswered, Look::Nothing].into(),
                broadcast_refused: true,
                ..Default::default()
            });
            let (_, events) = confirm(&swap);
            assert!(matches!(events.as_slice(), [
                TakerSwapEvent::MakerPaymentSpendConfirmed
            ]));
            assert_eq!(ops(), [
                "read",
                "look",
                "broadcast",
                "read",
                "look",
                "read",
                "look",
                "broadcast",
                "read",
                "look",
                "broadcast",
                "read"
            ]);
            let bytes = || tx(1).tx_hex();
            assert_eq!(with_chain(|c| c.broadcasts.clone()), [bytes(), bytes(), bytes()]);
            let limits: Vec<u64> = with_chain(|c| c.read_args.iter().map(|a| a.3).collect());
            assert_eq!(limits, [
                entered + 600,
                entered + 1_200,
                entered + 1_800,
                entered + 2_400,
                entered + 3_000
            ]);
            assert_eq!(
                lines_at(Level::Info)[0],
                format!(
                    "Swap {}: the ticker claim {} is not confirmed yet; its bytes are broadcast again",
                    swap.uuid,
                    hash_of(&tx(1))
                )
            );
            assert!(sent_steps().is_empty());

            start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            script(Chain {
                reads: [pending(), Ok(())].into(),
                read_secs: 600,
                looks: [Look::Refunded(tx(8))].into(),
                ..Default::default()
            });
            let (next, events) = confirm(&swap);
            assert!(matches!(next, Some(TakerSwapCommand::Finish)));
            assert!(confirm_failed_text(&events).contains(&hash_of(&tx(8))));
            // The last read is that of the refund, with one confirmation.
            assert_eq!(ops(), ["read", "look", "read"]);
            assert_eq!((read_bytes(1), with_chain(|c| c.read_args[1].1)), (tx(8).tx_hex(), 1));
        }

        /// T61 item 7 on the engine side: a claim that is not a UTXO-based transaction is never broadcast again.
        #[test]
        fn t61_7_a_claim_of_another_family_is_never_broadcast_again() {
            start_clock();
            let swap = taker_swap_with_claim(&tx(1), clock());
            script(Chain {
                reads: [pending(), pending(), Ok(())].into(),
                read_secs: 700,
                ..Default::default()
            });
            confirm(&swap);
            assert_eq!(ops(), ["read", "look", "read", "look", "read"]);
        }
    }

    /// `STAGE-AWAIT-TAKER-PAYMENT-SPEND` (CRD ch.51 R30; 0.6.0 parity item A-1c, option 2): the wait for the
    /// taker payment's own confirmations runs beside the search for the maker's spend of it.
    mod await_spend_beside_the_confirmation_wait {
        use super::*;
        use futures::TryFutureExt;
        use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

        type ConfirmFut = Box<dyn futures01::Future<Item = (), Error = String> + Send>;

        /// A taker swap at the stage: its payment is sent, its lock time is `lock_in_secs` from now, and the
        /// coin's extraction answers [`MAKER_SECRET`], whose hash is the swap's secret hash.
        fn taker_swap_awaiting_the_spend(
            lock_in_secs: i64,
        ) -> (
            TakerSwap,
            futures::channel::mpsc::Receiver<mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd>,
        ) {
            let (taker_swap, _, _) = taker_swap_with_saved_htlc_key();
            {
                let mut w = taker_swap.w();
                let now = now_ms() / 1000;
                w.taker_payment = Some(TransactionIdentifier {
                    tx_hex: vec![1u8].into(),
                    tx_hash: vec![2u8].into(),
                    chain_refund: None,
                });
                w.data.started_at = now;
                w.data.lock_duration = 7800;
                w.data.taker_payment_lock = now.saturating_add_signed(lock_in_secs);
                w.secret_hash = crypto::secret_hash_algo::SecretHashAlgo::DHASH160
                    .hash_secret(&MAKER_SECRET)
                    .into();
            }
            // The taker payment message is published on the P2P layer while the stage runs.
            let (tx, rx) = futures::channel::mpsc::channel(100);
            crate::mm2::lp_network::P2PContext::new(tx).store_to_mm_arc(&taker_swap.ctx);
            TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Ok(MAKER_SECRET.to_vec())));
            (taker_swap, rx)
        }

        fn failed_confirmation_wait() -> ConfirmFut {
            Box::new(futures01::future::err("the server did not answer".to_owned()))
        }

        /// A confirmation wait that never ends by itself; `dropped` is set when the stage drops it.
        fn endless_confirmation_wait(dropped: &'static AtomicBool) -> ConfirmFut {
            struct OnDrop(&'static AtomicBool);
            impl Drop for OnDrop {
                fn drop(&mut self) { self.0.store(true, Ordering::SeqCst); }
            }
            let guard = OnDrop(dropped);
            Box::new(
                async move {
                    let _guard = guard;
                    futures::future::pending::<()>().await;
                    Ok::<(), String>(())
                }
                .boxed()
                .compat(),
            )
        }

        /// A search that finds the maker's spend after `delay_secs`.
        fn spend_found_after(delay_secs: f64) -> coins::TransactionFut {
            Box::new(
                async move {
                    Timer::sleep(delay_secs).await;
                    Ok(eth_tx_for_test().into())
                }
                .boxed()
                .compat(),
            )
        }

        fn search_timed_out() -> coins::TransactionFut {
            Box::new(futures01::future::err(coins::TransactionErr::Plain(
                "Waited too long for the payment to be spent".to_owned(),
            )))
        }

        fn has_wait_confirm_failed(events: &[TakerSwapEvent]) -> bool {
            events
                .iter()
                .any(|e| matches!(e, TakerSwapEvent::TakerPaymentWaitConfirmFailed(_)))
        }

        /// The confirmation read of the own payment fails and the maker's claim is found: the swap goes on to the
        /// claim of the maker payment and records no `TakerPaymentWaitConfirmFailed`.
        #[test]
        fn a_failed_confirmation_wait_does_not_stop_a_claim_that_is_found() {
            static SEARCHES: AtomicUsize = AtomicUsize::new(0);
            let (taker_swap, _published) = taker_swap_awaiting_the_spend(3600);
            TestCoin::wait_for_confirmations
                .mock_safe(|_, _, _, _, _, _| MockResult::Return(failed_confirmation_wait()));
            TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| {
                SEARCHES.fetch_add(1, Ordering::SeqCst);
                MockResult::Return(spend_found_after(0.05))
            });
            TestCoin::send_taker_spends_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
                MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
            });

            let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

            assert!(!has_wait_confirm_failed(&events), "{events:?}");
            assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
            assert_eq!(SEARCHES.load(Ordering::SeqCst), 1, "the running search is kept");

            let (next, events) = block_on(taker_swap.spend_maker_payment()).unwrap();
            assert!(
                matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)),
                "{next:?}"
            );
            assert!(
                matches!(events.as_slice(), [TakerSwapEvent::MakerPaymentSpent(_)]),
                "{events:?}"
            );
        }

        /// A claim found while the confirmation wait still runs cuts the wait short.
        #[test]
        fn a_claim_found_while_the_confirmation_wait_runs_cuts_it_short() {
            static WAIT_DROPPED: AtomicBool = AtomicBool::new(false);
            let (taker_swap, _published) = taker_swap_awaiting_the_spend(3600);
            TestCoin::wait_for_confirmations
                .mock_safe(|_, _, _, _, _, _| MockResult::Return(endless_confirmation_wait(&WAIT_DROPPED)));
            TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| MockResult::Return(spend_found_after(0.)));

            let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

            assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
            assert!(WAIT_DROPPED.load(Ordering::SeqCst), "the confirmation wait is dropped");
        }

        /// The confirmation wait fails and no claim is found until the lock time: R30's timeout leads into the
        /// refund chain, without `TakerPaymentWaitConfirmFailed`.
        #[test]
        fn a_failed_confirmation_wait_without_a_claim_ends_at_r30s_timeout() {
            let (taker_swap, _published) = taker_swap_awaiting_the_spend(-1);
            TestCoin::wait_for_confirmations
                .mock_safe(|_, _, _, _, _, _| MockResult::Return(failed_confirmation_wait()));
            TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| MockResult::Return(search_timed_out()));

            let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

            assert!(matches!(next, Some(TakerSwapCommand::RefundTakerPayment)), "{next:?}");
            let wait_until = taker_swap.r().data.taker_payment_lock + 3700;
            assert!(
                matches!(events.as_slice(), [
                    TakerSwapEvent::TakerPaymentWaitForSpendFailed(_),
                    TakerSwapEvent::TakerPaymentWaitRefundStarted { wait_until: w },
                ] if *w == wait_until),
                "{events:?}"
            );
        }

        /// CRD ch.18, status note of 2026-12-29 after D18.11.3, item 5 (T18.11.18): the search for the maker's claim
        /// of the taker payment ends with an error while the lock time is far ahead, and the chain has refunded the
        /// payment: the wait ends at once and the swap enters the refund path.
        #[test]
        fn a_taker_payment_the_chain_refunded_ends_the_wait_for_the_claim_at_once() {
            use std::sync::atomic::AtomicUsize;
            static LOOKS: AtomicUsize = AtomicUsize::new(0);
            static ANSWERS: [OwnLook; 1] = [look_refunded_by_the_chain];
            let (taker_swap, _published) = taker_swap_awaiting_the_spend(3600);
            TestCoin::wait_for_confirmations
                .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
            TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| MockResult::Return(search_timed_out()));
            mock_chain_refunding_coin(&ANSWERS, &LOOKS);

            let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

            assert!(matches!(next, Some(TakerSwapCommand::RefundTakerPayment)), "{next:?}");
            assert!(
                matches!(events.as_slice(), [
                    TakerSwapEvent::TakerPaymentWaitForSpendFailed(_),
                    TakerSwapEvent::TakerPaymentWaitRefundStarted { .. },
                ]),
                "{events:?}"
            );
        }

        /// The same search error with a payment still open, or on a coin that does not refund by the chain, does not
        /// end the wait before the lock time: the search starts again.
        #[test]
        fn a_search_error_does_not_end_the_wait_unless_the_chain_refunded_the_payment() {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static SEARCHES: AtomicUsize = AtomicUsize::new(0);
            static LOOKS: AtomicUsize = AtomicUsize::new(0);
            static ANSWERS: [OwnLook; 1] = [look_open];
            let (taker_swap, _published) = taker_swap_awaiting_the_spend(3600);
            TestCoin::wait_for_confirmations
                .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
            TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| {
                if SEARCHES.fetch_add(1, Ordering::SeqCst) < 2 {
                    MockResult::Return(search_timed_out())
                } else {
                    MockResult::Return(spend_found_after(0.))
                }
            });
            mock_chain_refunding_coin(&ANSWERS, &LOOKS);

            let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

            assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
            assert_eq!(SEARCHES.load(Ordering::SeqCst), 3);
            assert_eq!(
                LOOKS.load(Ordering::SeqCst),
                2,
                "the payment was looked at after each search error"
            );
        }

        /// A search that ends with an error before the lock time while the confirmation wait runs starts again,
        /// and the claim it then finds is taken.
        #[test]
        fn a_search_that_fails_before_the_lock_time_during_the_wait_starts_again() {
            static SEARCHES: AtomicUsize = AtomicUsize::new(0);
            static WAIT_DROPPED: AtomicBool = AtomicBool::new(false);
            let (taker_swap, _published) = taker_swap_awaiting_the_spend(3600);
            TestCoin::wait_for_confirmations
                .mock_safe(|_, _, _, _, _, _| MockResult::Return(endless_confirmation_wait(&WAIT_DROPPED)));
            TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| {
                let answer = if SEARCHES.fetch_add(1, Ordering::SeqCst) == 0 {
                    search_timed_out()
                } else {
                    spend_found_after(0.)
                };
                MockResult::Return(answer)
            });

            let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

            assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
            assert_eq!(SEARCHES.load(Ordering::SeqCst), 2);
        }

        fn ended_confirmation_wait(confirmed: bool) -> ConfirmFut {
            if confirmed {
                Box::new(futures01::future::ok(()))
            } else {
                failed_confirmation_wait()
            }
        }

        /// A search that ends with an error after `delay_secs`, as one that could not read the chain.
        fn search_failed_after(delay_secs: f64) -> coins::TransactionFut {
            Box::new(
                async move {
                    Timer::sleep(delay_secs).await;
                    Err(coins::TransactionErr::Plain("the server did not answer".to_owned()))
                }
                .boxed()
                .compat(),
            )
        }

        /// Once the confirmation wait has ended, with or without the confirmations, a search that ends with an
        /// error before the lock time starts again, and the claim the next search finds is taken.
        #[test]
        fn after_the_wait_ends_a_search_that_fails_before_the_lock_time_starts_again() {
            static SEARCHES: AtomicUsize = AtomicUsize::new(0);
            for confirmed in [true, false] {
                SEARCHES.store(0, Ordering::SeqCst);
                let (taker_swap, _published) = taker_swap_awaiting_the_spend(3600);
                TestCoin::wait_for_confirmations
                    .mock_safe(move |_, _, _, _, _, _| MockResult::Return(ended_confirmation_wait(confirmed)));
                TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| {
                    let answer = if SEARCHES.fetch_add(1, Ordering::SeqCst) == 0 {
                        // Ends after the wait has ended.
                        search_failed_after(0.05)
                    } else {
                        spend_found_after(0.)
                    };
                    MockResult::Return(answer)
                });
                TestCoin::send_taker_spends_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
                    MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
                });

                let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

                assert!(!has_wait_confirm_failed(&events), "{confirmed}: {events:?}");
                assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
                assert_eq!(SEARCHES.load(Ordering::SeqCst), 2, "{confirmed}");
                let (next, events) = block_on(taker_swap.spend_maker_payment()).unwrap();
                assert!(
                    matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)),
                    "{confirmed}: {next:?}"
                );
                assert!(
                    matches!(events.as_slice(), [TakerSwapEvent::MakerPaymentSpent(_)]),
                    "{confirmed}: {events:?}"
                );
            }
        }

        /// Once the confirmation wait has ended, a search that keeps ending with an error is started again until
        /// the lock time, and then R30's exit leads into the refund chain.
        ///
        /// The stage reads the lock time once, when it starts, and compares it with the system clock, so the test
        /// cannot let the lock time come after a given number of searches. A run says something only when its first
        /// search failed before the lock time. That search fails at once, and the test notes when: on a host so slow
        /// that less than a second was left then, the run is repeated with a lock time twice as far away.
        #[test]
        fn after_the_wait_ends_a_search_that_keeps_failing_takes_r30s_exit_at_the_lock_time() {
            static SEARCHES: AtomicUsize = AtomicUsize::new(0);
            static FIRST_FAILED_AT_MS: AtomicU64 = AtomicU64::new(0);
            for confirmed in [true, false] {
                let mut lock_in_secs = 2;
                let (taker_swap, next, events) = loop {
                    SEARCHES.store(0, Ordering::SeqCst);
                    let (taker_swap, _published) = taker_swap_awaiting_the_spend(lock_in_secs);
                    TestCoin::wait_for_confirmations
                        .mock_safe(move |_, _, _, _, _, _| MockResult::Return(ended_confirmation_wait(confirmed)));
                    TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| {
                        let answer = if SEARCHES.fetch_add(1, Ordering::SeqCst) == 0 {
                            FIRST_FAILED_AT_MS.store(now_ms(), Ordering::SeqCst);
                            search_timed_out()
                        } else {
                            search_failed_after(0.05)
                        };
                        MockResult::Return(answer)
                    });

                    let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

                    let lock_ms = taker_swap.r().data.taker_payment_lock * 1000;
                    if FIRST_FAILED_AT_MS.load(Ordering::SeqCst) + 1000 <= lock_ms {
                        break (taker_swap, next, events);
                    }
                    lock_in_secs *= 2;
                    assert!(lock_in_secs <= 64, "{confirmed}: the host is too slow for this test");
                };

                assert!(
                    matches!(next, Some(TakerSwapCommand::RefundTakerPayment)),
                    "{confirmed}: {next:?}"
                );
                let wait_until = taker_swap.r().data.taker_payment_lock + 3700;
                assert!(
                    matches!(events.as_slice(), [
                        TakerSwapEvent::TakerPaymentWaitForSpendFailed(_),
                        TakerSwapEvent::TakerPaymentWaitRefundStarted { wait_until: w },
                    ] if *w == wait_until),
                    "{confirmed}: {events:?}"
                );
                assert!(now_ms() / 1000 >= taker_swap.r().data.taker_payment_lock, "{confirmed}");
                assert!(
                    SEARCHES.load(Ordering::SeqCst) >= 2,
                    "{confirmed}: the search was started again"
                );
            }
        }

        /// The restart line of a run of the stage is written at the information level once, then at the debug
        /// level.
        #[test]
        fn the_first_restart_is_logged_at_info_and_later_ones_at_debug() {
            let mut restarted = false;
            let levels: Vec<Level> = (0..3).map(|_| spend_search_restart_log_level(&mut restarted)).collect();
            assert_eq!(levels, [Level::Info, Level::Debug, Level::Debug]);
            // A new run of the stage starts with its own flag.
            assert_eq!(spend_search_restart_log_level(&mut false), Level::Info);
        }

        /// The confirmation wait succeeds and the claim comes later: the swap goes on as before.
        #[test]
        fn a_confirmed_payment_and_a_later_claim_go_on_as_before() {
            static SEARCHES: AtomicUsize = AtomicUsize::new(0);
            let (taker_swap, _published) = taker_swap_awaiting_the_spend(3600);
            TestCoin::wait_for_confirmations
                .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
            TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| {
                SEARCHES.fetch_add(1, Ordering::SeqCst);
                MockResult::Return(spend_found_after(0.05))
            });

            let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

            assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
            assert_eq!(SEARCHES.load(Ordering::SeqCst), 1);
        }

        /// The confirmation wait succeeds and no claim is found until the lock time: R30's timeout, as before.
        #[test]
        fn a_confirmed_payment_without_a_claim_ends_at_r30s_timeout() {
            let (taker_swap, _published) = taker_swap_awaiting_the_spend(-1);
            TestCoin::wait_for_confirmations
                .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
            TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| {
                MockResult::Return(Box::new(
                    async {
                        Timer::sleep(0.05).await;
                        Err(coins::TransactionErr::Plain("Waited too long".to_owned()))
                    }
                    .boxed()
                    .compat(),
                ))
            });

            let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

            assert!(matches!(next, Some(TakerSwapCommand::RefundTakerPayment)), "{next:?}");
            assert!(
                matches!(events.as_slice(), [
                    TakerSwapEvent::TakerPaymentWaitForSpendFailed(_),
                    TakerSwapEvent::TakerPaymentWaitRefundStarted { .. },
                ]),
                "{events:?}"
            );
        }

        /// A spend whose secret cannot be extracted ends the swap as R30 states, also while the wait runs.
        #[test]
        fn a_spend_without_the_secret_finishes_as_r30_states() {
            static WAIT_DROPPED: AtomicBool = AtomicBool::new(false);
            let (taker_swap, _published) = taker_swap_awaiting_the_spend(3600);
            TestCoin::wait_for_confirmations
                .mock_safe(|_, _, _, _, _, _| MockResult::Return(endless_confirmation_wait(&WAIT_DROPPED)));
            TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| MockResult::Return(spend_found_after(0.)));
            TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Ok(vec![0x45; 32])));

            let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

            assert!(matches!(next, Some(TakerSwapCommand::Finish)), "{next:?}");
            assert!(
                matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentWaitForSpendFailed(_)]),
                "{events:?}"
            );
        }

        /// CRD ch.51 §51.6G R100 items 3 and 9: a read of the secret from the maker's spend that is undetermined
        /// does not end the swap. The step reads again, and once the secret is read it goes on to claim the maker
        /// payment as for a secret read at once.
        #[test]
        fn r100_an_undetermined_secret_read_waits_and_the_claim_follows_a_readable_secret() {
            static READS: AtomicUsize = AtomicUsize::new(0);
            let (taker_swap, _published) = taker_swap_awaiting_the_spend(3600);
            taker_swap
                .maker_payment_lock
                .store(now_ms() / 1000 + 7200, Ordering::Relaxed);
            TestCoin::wait_for_confirmations
                .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
            TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| MockResult::Return(spend_found_after(0.)));
            TestCoin::extract_secret.mock_safe(|_, _, _| {
                let answer = if READS.fetch_add(1, Ordering::SeqCst) == 0 {
                    Err(coins::swap_evidence::undetermined("the nodes differ", &[
                        "node-a.test",
                        "node-b.test",
                    ]))
                } else {
                    Ok(MAKER_SECRET.to_vec())
                };
                MockResult::Return(answer)
            });

            let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

            assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
            assert_eq!(READS.load(Ordering::SeqCst), 2, "the secret is read again");
        }

        /// CRD ch.51 §51.6G R100 items 3 and 9: the pause between two reads of an undetermined secret starts at the
        /// step's restart pause and doubles with each round up to [`TAKER_SECRET_REREAD_CAP_SECS`] (10 minutes).
        #[test]
        fn r100_the_taker_secret_reread_pause_doubles_from_the_restart_pause_up_to_ten_minutes() {
            let pauses: Vec<f64> = (1..=8)
                .map(|round| doubling_pause_secs(SPEND_SEARCH_RESTART_SECS, round, TAKER_SECRET_REREAD_CAP_SECS))
                .collect();
            assert_eq!(pauses, [10., 20., 40., 80., 160., 320., 600., 600.]);
            assert_eq!(TAKER_SECRET_REREAD_CAP_SECS, 600.);
        }

        fn undetermined_secret_read() -> Result<Vec<u8>, String> {
            Err(coins::swap_evidence::undetermined("the nodes differ", &[
                "node-a.test",
                "node-b.test",
            ]))
        }

        fn found_refund_of_the_maker() -> Result<Option<FoundSwapTxSpend>, String> {
            Ok(Some(FoundSwapTxSpend::Refunded(eth_tx_for_test().into())))
        }

        fn undetermined_look() -> Result<Option<FoundSwapTxSpend>, String> {
            Err(coins::swap_evidence::undetermined("the nodes differ", &["node-a.test"]))
        }

        /// CRD ch.51 §51.6G R100 items 3 and 9: while the secret read stays undetermined, the wait has no end by
        /// time; from the maker payment's lock time on, an agreed look at the maker payment that finds the maker's
        /// refund of it, final, ends the wait, because no claim can succeed any more. An undetermined look keeps
        /// the wait going. The step ends with `TakerPaymentWaitForSpendFailed` and the swap is finished.
        #[test]
        fn r100_an_undetermined_secret_read_ends_when_the_maker_refund_is_final_and_waits_on_an_undetermined_look() {
            static READS: AtomicUsize = AtomicUsize::new(0);
            static LOOKS: AtomicUsize = AtomicUsize::new(0);
            let (taker_swap, _published) = taker_swap_awaiting_the_spend(3600);
            taker_swap
                .maker_payment_lock
                .store(now_ms() / 1000 - 1, Ordering::Relaxed);
            TestCoin::wait_for_confirmations
                .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
            TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| MockResult::Return(spend_found_after(0.)));
            TestCoin::extract_secret.mock_safe(|_, _, _| {
                READS.fetch_add(1, Ordering::SeqCst);
                MockResult::Return(undetermined_secret_read())
            });
            TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
                let answer = match LOOKS.fetch_add(1, Ordering::SeqCst) {
                    0 | 1 => undetermined_look(),
                    _ => found_refund_of_the_maker(),
                };
                MockResult::Return(Box::pin(futures::future::ready(answer)))
            });

            let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

            assert!(matches!(next, Some(TakerSwapCommand::Finish)), "{next:?}");
            let text = match events.as_slice() {
                [TakerSwapEvent::TakerPaymentWaitForSpendFailed(err)] => err.error.clone(),
                other => panic!("expected the failed wait, got {other:?}"),
            };
            assert!(text.contains("the maker payment cannot be claimed"), "{text}");
            assert!(text.contains("no two nodes agreed"), "{text}");
            assert!(text.contains("`swap_evidence_node`"), "{text}");
            assert!(!text.contains("node-a.test"), "{text}");
            assert_eq!(
                LOOKS.load(Ordering::SeqCst),
                3,
                "two undetermined looks, then the refund"
            );
            assert_eq!(
                READS.load(Ordering::SeqCst),
                3,
                "one read of the secret before each look"
            );
        }

        /// A refund of the maker that is not final does not end the wait: the secret is read again, and once it is
        /// read the swap goes on to its claim. The maker payment is looked at in every round; before its lock time
        /// a refund found there is not acted on, and its confirmation is not read.
        #[test]
        fn r100_a_maker_refund_is_acted_on_only_from_the_lock_time_and_only_when_final() {
            static READS: AtomicUsize = AtomicUsize::new(0);
            static LOOKS: AtomicUsize = AtomicUsize::new(0);
            static CONFIRM_READS: AtomicUsize = AtomicUsize::new(0);
            static WAIT_DROPPED: AtomicBool = AtomicBool::new(false);
            for before_the_lock in [true, false] {
                READS.store(0, Ordering::SeqCst);
                LOOKS.store(0, Ordering::SeqCst);
                CONFIRM_READS.store(0, Ordering::SeqCst);
                let (taker_swap, _published) = taker_swap_awaiting_the_spend(3600);
                let now = now_ms() / 1000;
                let lock = if before_the_lock { now + 7200 } else { now - 1 };
                taker_swap.maker_payment_lock.store(lock, Ordering::Relaxed);
                TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true));
                // The first read is the wait for the taker payment's confirmations; the later ones read the refund.
                TestCoin::wait_for_confirmations.mock_safe(|_, _, _, _, _, _| {
                    let answer: ConfirmFut = match CONFIRM_READS.fetch_add(1, Ordering::SeqCst) {
                        0 => endless_confirmation_wait(&WAIT_DROPPED),
                        _ => Box::new(futures01::future::err("not confirmed yet".to_owned())),
                    };
                    MockResult::Return(answer)
                });
                TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| MockResult::Return(spend_found_after(0.)));
                TestCoin::extract_secret.mock_safe(|_, _, _| {
                    let answer = match READS.fetch_add(1, Ordering::SeqCst) {
                        0..=2 => undetermined_secret_read(),
                        _ => Ok(MAKER_SECRET.to_vec()),
                    };
                    MockResult::Return(answer)
                });
                TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
                    LOOKS.fetch_add(1, Ordering::SeqCst);
                    MockResult::Return(Box::pin(futures::future::ready(found_refund_of_the_maker())))
                });

                let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

                assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
                assert_eq!(READS.load(Ordering::SeqCst), 4, "{before_the_lock}");
                assert_eq!(LOOKS.load(Ordering::SeqCst), 3, "{before_the_lock}");
                // The wait for the taker payment's confirmations, then one read of the refund in each round.
                let confirm_reads = if before_the_lock { 1 } else { 4 };
                assert_eq!(CONFIRM_READS.load(Ordering::SeqCst), confirm_reads, "{before_the_lock}");
            }
        }

        /// The claim of a watcher that the look finds: a transaction of its own hash.
        fn watchers_claim() -> coins::TransactionEnum {
            UtxoTx {
                lock_time: 77,
                ..Default::default()
            }
            .into()
        }

        /// The stub coin's extraction: the taker payment's spend answers from `spend_read(n)` on its read number
        /// `n` (from 0), the watcher's claim from `claim_read(n)`; both are counted.
        fn mock_secret_reads(
            spend_read: fn(usize) -> Result<Vec<u8>, String>,
            claim_read: fn(usize) -> Result<Vec<u8>, String>,
            spend_reads: &'static AtomicUsize,
            claim_reads: &'static AtomicUsize,
        ) {
            TestCoin::extract_secret.mock_safe(move |_, _, spend_tx| {
                let answer = if spend_tx == watchers_claim().tx_hex().as_slice() {
                    claim_read(claim_reads.fetch_add(1, Ordering::SeqCst))
                } else {
                    spend_read(spend_reads.fetch_add(1, Ordering::SeqCst))
                };
                MockResult::Return(answer)
            });
        }

        /// Counts every claim the stub coin would build or send.
        fn mock_claim_sends(sends: &'static AtomicUsize) {
            TestCoin::send_taker_spends_maker_payment.mock_safe(move |_, _, _, _, _, _, _| {
                sends.fetch_add(1, Ordering::SeqCst);
                MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
            });
            TestCoin::send_legacy_claim_at_gas_step.mock_safe(move |_, _, _, _, _, _, _, _, _| {
                sends.fetch_add(1, Ordering::SeqCst);
                MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
            });
        }

        /// CRD ch.51 §51.6G R100 items 3 and 9: while the secret read of the taker payment's spend stays
        /// undetermined, the look at the maker payment finds a claim that carries the swap's secret. This node has
        /// not read the secret, so the claim is a watcher's: the step records the spend with the secret read from
        /// the claim and the watcher's claim, goes on to the confirmation of that claim, and builds and sends
        /// nothing. Before the maker payment's lock time as well as after it.
        #[test]
        fn r100_a_watchers_claim_found_while_the_secret_is_undetermined_is_recorded_and_nothing_is_sent() {
            static SPEND_READS: AtomicUsize = AtomicUsize::new(0);
            static CLAIM_READS: AtomicUsize = AtomicUsize::new(0);
            static SENDS: AtomicUsize = AtomicUsize::new(0);
            for before_the_lock in [true, false] {
                SPEND_READS.store(0, Ordering::SeqCst);
                CLAIM_READS.store(0, Ordering::SeqCst);
                SENDS.store(0, Ordering::SeqCst);
                let (taker_swap, _published) = taker_swap_awaiting_the_spend(3600);
                let now = now_ms() / 1000;
                let lock = if before_the_lock { now + 7200 } else { now - 1 };
                taker_swap.maker_payment_lock.store(lock, Ordering::Relaxed);
                TestCoin::wait_for_confirmations
                    .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
                TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| MockResult::Return(spend_found_after(0.)));
                // The spend's secret would become readable in the fourth round: the claim must end the wait first.
                mock_secret_reads(
                    |n| match n {
                        0..=2 => undetermined_secret_read(),
                        _ => Ok(MAKER_SECRET.to_vec()),
                    },
                    |_| Ok(MAKER_SECRET.to_vec()),
                    &SPEND_READS,
                    &CLAIM_READS,
                );
                TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
                    MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                        watchers_claim(),
                    ))))))
                });
                mock_claim_sends(&SENDS);

                let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

                assert!(
                    matches!(next, Some(TakerSwapCommand::ConfirmMakerPaymentSpend)),
                    "{before_the_lock}: {next:?}"
                );
                let claim = identifier(&watchers_claim());
                match events.as_slice() {
                    [TakerSwapEvent::TakerPaymentSpent(data), TakerSwapEvent::MakerPaymentSpentByWatcher(recorded)] => {
                        assert_eq!(data.secret, H256Json::from(MAKER_SECRET), "{before_the_lock}");
                        assert_eq!(
                            data.transaction.tx_hash,
                            coins::TransactionEnum::from(eth_tx_for_test()).tx_hash(),
                            "{before_the_lock}"
                        );
                        assert_eq!(recorded, &claim, "{before_the_lock}");
                    },
                    other => panic!("{before_the_lock}: expected the spend and the watcher's claim, got {other:?}"),
                }
                assert_eq!(SPEND_READS.load(Ordering::SeqCst), 1, "{before_the_lock}");
                assert_eq!(
                    SENDS.load(Ordering::SeqCst),
                    0,
                    "{before_the_lock}: a claim was built or sent"
                );

                // Applied, the two events arm the confirm stage with the watcher's claim and the secret.
                for event in &events {
                    taker_swap.apply_event(event.clone());
                }
                assert_eq!(taker_swap.r().secret, H256Json::from(MAKER_SECRET));
                assert_eq!(taker_swap.r().maker_payment_spend, Some(claim));
                assert!(taker_swap.r().taker_payment_spend.is_some());
            }
        }

        /// A watcher's claim whose secret cannot be determined either does not end the wait: the next round reads
        /// both again, and the secret of the taker payment's spend, once read, is used as before.
        #[test]
        fn r100_a_watchers_claim_whose_secret_read_is_undetermined_keeps_the_wait() {
            static SPEND_READS: AtomicUsize = AtomicUsize::new(0);
            static CLAIM_READS: AtomicUsize = AtomicUsize::new(0);
            static SENDS: AtomicUsize = AtomicUsize::new(0);
            let (taker_swap, _published) = taker_swap_awaiting_the_spend(3600);
            taker_swap
                .maker_payment_lock
                .store(now_ms() / 1000 + 7200, Ordering::Relaxed);
            TestCoin::wait_for_confirmations
                .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
            TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| MockResult::Return(spend_found_after(0.)));
            // The look's own check of the claim reads its secret (even reads); the read of the step does not.
            mock_secret_reads(
                |n| match n {
                    0 | 1 => undetermined_secret_read(),
                    _ => Ok(MAKER_SECRET.to_vec()),
                },
                |n| match n % 2 {
                    0 => Ok(MAKER_SECRET.to_vec()),
                    _ => undetermined_secret_read(),
                },
                &SPEND_READS,
                &CLAIM_READS,
            );
            TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
                MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                    watchers_claim(),
                ))))))
            });
            mock_claim_sends(&SENDS);

            let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

            assert_goes_on_to_spend_the_maker_payment(next, &events, &taker_swap);
            assert_eq!(SPEND_READS.load(Ordering::SeqCst), 3);
            assert_eq!(
                CLAIM_READS.load(Ordering::SeqCst),
                4,
                "two rounds, two reads of the claim in each"
            );
            assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        }

        /// A stop of the node during the wait ends it without an event, so the record is unchanged; the next start
        /// runs the step again, finds the spend, reads the secret and goes on to the claim.
        #[test]
        fn r100_a_stop_during_the_secret_wait_saves_no_event_and_the_next_start_claims() {
            static READS: AtomicUsize = AtomicUsize::new(0);
            let (taker_swap, _published) = taker_swap_awaiting_the_spend(3600);
            taker_swap
                .maker_payment_lock
                .store(now_ms() / 1000 + 7200, Ordering::Relaxed);
            TestCoin::wait_for_confirmations
                .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
            TestCoin::wait_for_tx_spend.mock_safe(|_, _, _, _, _| MockResult::Return(spend_found_after(0.)));
            let ctx = taker_swap.ctx.clone();
            TestCoin::extract_secret.mock_safe(move |_, _, _| {
                if READS.fetch_add(1, Ordering::SeqCst) == 1 {
                    ctx.stop().unwrap();
                }
                MockResult::Return(undetermined_secret_read())
            });

            let (next, events) = block_on(taker_swap.wait_for_taker_payment_spend_paced(0.01)).unwrap();

            assert!(
                matches!(next, Some(TakerSwapCommand::WaitForTakerPaymentSpend)),
                "{next:?}"
            );
            assert!(events.is_empty(), "{events:?}");
            assert_eq!(READS.load(Ordering::SeqCst), 2);
            let decision = taker_swap.decide_batch(&events, next.is_some(), true);
            assert_eq!(decision.keep, 0);
            assert!(matches!(
                decision.end,
                crate::mm2::lp_swap::swap_step_stop::RunEnd::BeforeNextStep
            ));

            // The next start: a node that is not stopping, the same step, a readable secret.
            let (restarted, _published) = taker_swap_awaiting_the_spend(3600);
            TestCoin::extract_secret.mock_safe(|_, _, _| MockResult::Return(Ok(MAKER_SECRET.to_vec())));
            let (next, events) = block_on(restarted.wait_for_taker_payment_spend_paced(0.01)).unwrap();
            assert_goes_on_to_spend_the_maker_payment(next, &events, &restarted);
        }

        /// A record an older version wrote with `TakerPaymentWaitConfirmFailed` still reads, resumes in the
        /// refund chain (CRD ch.51 R32), and the refund chain runs as before.
        #[test]
        fn a_stored_wait_confirm_failed_still_resumes_in_the_refund_chain() {
            let mut saved: TakerSavedSwap = json::from_str(SAVED_WITH_TAKER_COIN_HTLC_PUB).unwrap();
            saved.events.truncate(6);
            let ident = TransactionIdentifier {
                tx_hex: vec![1u8].into(),
                tx_hash: vec![2u8].into(),
                chain_refund: None,
            };
            saved.events.extend(
                [
                    TakerSwapEvent::TakerPaymentSent(ident),
                    TakerSwapEvent::TakerPaymentWaitConfirmFailed("the server did not answer".into()),
                    TakerSwapEvent::TakerPaymentWaitRefundStarted { wait_until: 0 },
                ]
                .map(|event| TakerSavedEvent { timestamp: 0, event }),
            );
            let saved: TakerSavedSwap = json::from_str(&json::to_string(&saved).unwrap()).unwrap();
            assert!(matches!(
                saved.events[7].event,
                TakerSwapEvent::TakerPaymentWaitConfirmFailed(_)
            ));
            // Each of the two last events resumes in the refund chain.
            for at in [7, 8] {
                assert!(
                    matches!(
                        saved.events[at].get_command(),
                        Some(TakerSwapCommand::RefundTakerPayment)
                    ),
                    "{at}"
                );
            }

            let key_pair = key_pair_from_seed(SEED).unwrap();
            let ctx = test_ctx_with_netid(key_pair);
            TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
            TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
            let (loaded, command) = TakerSwap::load_from_saved(
                ctx.clone(),
                MmCoinEnum::Test(TestCoin::default()),
                MmCoinEnum::Test(TestCoin::default()),
                crate::mm2::lp_swap::recorded_by_taker(saved, &ctx),
            )
            .unwrap();
            assert!(
                matches!(command, Some(TakerSwapCommand::RefundTakerPayment)),
                "{command:?}"
            );
            assert!(loaded.refund_hand_over().is_none(), "no spend is recorded");

            // The refund chain itself, on a swap in the same state.
            static SENDS: AtomicUsize = AtomicUsize::new(0);
            let (taker_swap, _published) = taker_swap_ready_to_refund(100);
            taker_swap.apply_event(TakerSwapEvent::TakerPaymentWaitConfirmFailed(
                "the server did not answer".into(),
            ));
            taker_swap.apply_event(TakerSwapEvent::TakerPaymentWaitRefundStarted { wait_until: 0 });
            assert!(taker_swap.refund_hand_over().is_none());
            TestCoin::can_refund_htlc
                .mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::ok(CanRefundHtlc::CanRefundNow))));
            mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

            let (_, events) = block_on(taker_swap.refund_taker_payment_paced(fast_pacing())).unwrap();

            assert!(
                matches!(events.as_slice(), [TakerSwapEvent::TakerPaymentRefunded(_)]),
                "{events:?}"
            );
            assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        }
    }
}

/// ch.57 T11 (preview and version-2 parts) and T12 (R57.7A.3, R57.7A.4). `TestCoin::min_trading_vol` is mocked
/// because a real EVM coin cannot be built here without live endpoints; the EVM values are pinned by T10 in the
/// `coins` crate.
#[cfg(all(test, not(target_arch = "wasm32")))]
mod ch57_min_trading_vol_tests {
    use super::*;
    use crate::mm2::lp_ordermatch::{MakerOrderBuilder, TakerOrderBuilder};
    use crate::mm2::lp_swap::dex_fee::dex_fee_amount_from_taker_coin_ref;
    use crate::mm2::lp_swap::maker_swap::maker_swap_trade_preimage;
    use crate::mm2::lp_swap::trade_preimage::{TradePreimageRequest, TradePreimageRpcError};
    use coins::{CoinsContext, MarketCoinOps, TestCoin};
    use common::block_on;
    use common::mm_number::BigRational;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use mocktopus::mocking::*;

    fn one_smallest_unit_8() -> MmNumber { MmNumber::from(BigRational::new(1.into(), 100_000_000.into())) }

    fn half_smallest_unit_8() -> MmNumber { MmNumber::from(BigRational::new(1.into(), 200_000_000.into())) }

    fn mock_floor() { TestCoin::min_trading_vol.mock_safe(|_| MockResult::Return(one_smallest_unit_8())); }

    fn conf_settings() -> OrderConfirmationsSettings {
        OrderConfirmationsSettings {
            base_confs: 1,
            base_nota: false,
            rel_confs: 1,
            rel_nota: false,
        }
    }

    fn coins() -> (MmCoinEnum, MmCoinEnum) {
        (
            MmCoinEnum::Test(TestCoin::new("WBTC8")),
            MmCoinEnum::Test(TestCoin::new("REL")),
        )
    }

    /// Both previews end by running the order builder of the real request and mapping its refusal with
    /// `from_{maker,taker}_order_build_error`; the balance and fee steps before it need live coins. This pins
    /// that tail: the same refusals map to the typed volume-too-low error carrying 10^-8.
    #[test]
    fn t11_preview_refusal_mapping_carries_the_floor() {
        mock_floor();
        let (base, rel) = coins();

        let maker_err = match MakerOrderBuilder::new(&base, &rel)
            .with_max_base_vol(half_smallest_unit_8())
            .with_price(1.into())
            .with_conf_settings(conf_settings())
            .build()
        {
            Err(e) => e,
            Ok(_) => panic!("maker build must be refused"),
        };
        match TradePreimageRpcError::from_maker_order_build_error(maker_err, "WBTC8", "REL", 8, 8) {
            TradePreimageRpcError::VolumeTooLow { coin, threshold, .. } => {
                assert_eq!(coin, "WBTC8");
                assert_eq!(MmNumber::from(threshold), one_smallest_unit_8());
            },
            other => panic!("unexpected maker preview error: {}", other),
        }

        let taker_err = match TakerOrderBuilder::new(&base, &rel)
            .with_base_amount(half_smallest_unit_8())
            .with_rel_amount(1.into())
            .with_sender_pubkey(H256Json::from([1u8; 32]))
            .with_conf_settings(conf_settings())
            .build()
        {
            Err(e) => e,
            Ok(_) => panic!("taker build must be refused"),
        };
        match TradePreimageRpcError::from_taker_order_build_error(taker_err, "WBTC8", "REL", 8, 8) {
            TradePreimageRpcError::VolumeTooLow { coin, threshold, .. } => {
                assert_eq!(coin, "WBTC8");
                assert_eq!(MmNumber::from(threshold), one_smallest_unit_8());
            },
            other => panic!("unexpected taker preview error: {}", other),
        }
    }

    /// R57.7A.4: the maker preview reports the base coin's floor as the threshold for a zero volume. This
    /// path returns before any balance or fee lookup, so the real preview function runs here.
    #[test]
    fn t11_maker_preview_zero_volume_reports_the_floor() {
        mock_floor();
        let ctx = MmCtxBuilder::default().into_mm_arc();
        let (base, rel) = coins();
        let req: TradePreimageRequest = json::from_value(json!({
            "base": "WBTC8", "rel": "REL", "swap_method": "setprice", "price": "1", "volume": "0"
        }))
        .unwrap();
        let err = match block_on(maker_swap_trade_preimage(&ctx, req, base, rel)) {
            Err(e) => e,
            Ok(_) => panic!("zero volume must be refused"),
        };
        match err.into_inner() {
            TradePreimageRpcError::VolumeTooLow { coin, threshold, .. } => {
                assert_eq!(coin, "WBTC8");
                assert_eq!(MmNumber::from(threshold), one_smallest_unit_8());
            },
            other => panic!("unexpected error: {}", other),
        }
    }

    #[test]
    fn t11_v2_min_trading_vol_reports_the_floor() {
        mock_floor();
        let ctx = MmCtxBuilder::default().into_mm_arc();
        let coins_ctx = CoinsContext::from_ctx(&ctx).unwrap();
        block_on(coins_ctx.add_coin(MmCoinEnum::Test(TestCoin::new("WBTC8")))).unwrap();

        let req: MinTradingVolV2Request = json::from_value(json!({"coin": "WBTC8"})).unwrap();
        let v2 = match block_on(min_trading_vol_v2(ctx, req)) {
            Ok(v2) => json::to_value(&v2).unwrap(),
            Err(e) => panic!("min_trading_vol_v2 failed: {}", e),
        };
        assert_eq!(v2["coin"], "WBTC8");
        assert_eq!(v2["amount"], "0.00000001");
        assert_eq!(v2["amount_fraction"]["numer"], "1");
        assert_eq!(v2["amount_fraction"]["denom"], "100000000");
    }

    /// T12: for a taker coin whose `min_tx_amount` is zero (the EVM case), the DEX fee is rate times amount with
    /// no absolute floor, and the maximum taker volume ignores `min_trading_vol`. `min_trading_vol` is mocked to
    /// panic, so the test fails if either path starts to read the trading-volume floor.
    #[test]
    fn t12_dex_fee_and_max_taker_vol_do_not_read_min_trading_vol() {
        TestCoin::min_tx_amount.mock_safe(|_| MockResult::Return(BigDecimal::from(0)));
        TestCoin::min_trading_vol
            .mock_safe(|_| panic!("the DEX fee and max taker volume must not read min_trading_vol"));

        let net_cfg = net_config_or_panic(8762);
        let taker = TestCoin::new("WBTC8");

        // Amount far below any plausible floor: the fee must still be exactly rate * amount.
        let tiny = one_smallest_unit_8();
        let rate = dex_fee_rate(net_cfg, "WBTC8", "REL");
        let fee = dex_fee_amount_from_taker_coin_ref(net_cfg, &taker, "REL", &tiny);
        assert_eq!(fee, &tiny * &rate);
        assert!(fee < one_smallest_unit_8(), "no absolute fee floor may apply");

        // Max taker volume: the zero minimum transaction amount makes it balance / (1 + rate), exactly.
        let available = MmNumber::from(1);
        let max_vol = max_taker_vol_from_available(net_cfg, available.clone(), "WBTC8", "REL", &MmNumber::from(0))
            .unwrap_or_else(|_| panic!("max taker volume must be computable"));
        assert_eq!(max_vol, available / (MmNumber::from(1) + rate));
    }
}

/// CRD ch.60 T60.6 (d): both `trade_preimage` previews report the pre-trade spend-safety refusal with the same
/// threshold as the order paths. `TestCoin` reports the safe amount, so no network is needed; the check runs
/// before any balance or fee lookup. The maker preview describes an order without `min_volume`, which R60.6.8
/// raises past the refusal, so `spend_safe_min_volume` is `false` here (T60.8 (j) covers the raised preview).
#[cfg(all(test, not(target_arch = "wasm32")))]
mod t60_6_trade_preimage_tests {
    use super::*;
    use crate::mm2::lp_swap::maker_swap::maker_swap_trade_preimage;
    use crate::mm2::lp_swap::trade_preimage::{TradePreimageRequest, TradePreimageRpcError};
    use coins::{MarketCoinOps, MmCoin, SpendSafeAmountError, TestCoin};
    use common::block_on;
    use common::mm_number::BigRational;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use mocktopus::mocking::*;

    fn units_8(units: i64) -> MmNumber { MmNumber::from(BigRational::new(units.into(), 100_000_000.into())) }

    /// `DYN` is the dynamic-fee coin of T60.6 (a) with S = 0.0001092; `KMD` is covered with S = 0.00001496.
    fn mock_coins() {
        TestCoin::min_trading_vol.mock_safe(|_| MockResult::Return(units_8(10_000)));
        TestCoin::spend_safe_amount.mock_safe(|coin| {
            let safe: Option<MmNumber> = match coin.ticker() {
                "DYN" => Some(units_8(10_920)),
                "KMD" => Some(units_8(1_496)),
                _ => None,
            };
            MockResult::Return(Box::pin(async move { Ok::<_, MmError<SpendSafeAmountError>>(safe) }))
        });
    }

    #[test]
    fn t60_6_d_both_previews_report_the_same_refusal() {
        mock_coins();
        let ctx = MmCtxBuilder::new()
            .with_conf(json!({ "spend_safe_min_volume": false }))
            .into_mm_arc();
        for method in ["setprice", "sell", "buy"] {
            let base = MmCoinEnum::Test(TestCoin::new("DYN"));
            let rel = MmCoinEnum::Test(TestCoin::new("KMD"));
            let req: TradePreimageRequest = json::from_value(json!({
                "base": "DYN", "rel": "KMD", "swap_method": method, "price": "1", "volume": "1"
            }))
            .unwrap();
            let err = if method == "setprice" {
                block_on(maker_swap_trade_preimage(&ctx, req, base, rel)).err()
            } else {
                block_on(taker_swap_trade_preimage(&ctx, req, base, rel)).err()
            };
            match err.map(MmError::into_inner) {
                Some(TradePreimageRpcError::VolumeTooLow { coin, threshold, .. }) => {
                    assert_eq!(coin, "DYN", "{method}");
                    assert_eq!(MmNumber::from(threshold), MmNumber::from("0.0001092"), "{method}");
                },
                other => panic!(
                    "{method}: expected VolumeTooLow, got {:?}",
                    other.map(|e| e.to_string())
                ),
            }
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "taker_derived_htlc_key_tests.rs"]
mod taker_derived_htlc_key_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "v2_order_time_estimate_tests.rs"]
mod v2_order_time_estimate_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "taker_claim_tests.rs"]
mod taker_claim_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "claim_recheck_taker_tests.rs"]
mod claim_recheck_taker_tests;
