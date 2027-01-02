//! # Purpose
//! Drives the maker side of an atomic-swap V2 trade as a persistent
//! state machine. The maker initiates negotiation, receives the
//! taker funding tx, broadcasts its own payment, generates the
//! funding-spend preimage, and ultimately spends the taker payment.
//!
//! # Public exports
//! - [`MakerSwapEvent`] — the persisted event variants
//! - [`MakerSwapDbRepr`] — DB row + replayable event log
//! - [`MakerSwapStateMachine`] — the state-machine driver
//! - [`SerializableKeypairBytes`] — wire-format wrapper around
//!   `[u8; 32]` for the optional p2p keypair
//! - [`maker_swap_v2_kickstart`] (via `swap_v2_common`) — entry point
//!   used by the recovery loop
//!
//! # Invariants
//! - Persisted state-machine variant names (the `MakerSwapEvent`
//!   discriminants and the `Stored*NegotiationData` field names) are
//!   serde-stable; never rename without a migration path.
//! - Happy-path order:
//!   `Initialize → Initialized → WaitingForTakerFunding →
//!    TakerFundingReceived →
//!    MakerPaymentSentFundingSpendGenerated →
//!    TakerPaymentReceived → TakerPaymentSpent → Completed`.
//! - Error path: `MakerPaymentRefundRequired → MakerPaymentRefunded`.
//! - Abort path: any pre-payment state → `Aborted`.
//! - Started-at clock skew between maker and taker must not exceed
//!   [`MAX_STARTED_AT_DIFF`] seconds.

use coins::one_host_refund::within;
use coins::swap_evidence::is_undetermined;
use coins::{CanRefundHtlc, FeeApproxStage, FundingTxSpend, MakerCoinSwapOpsV2, MmCoin, RefundMakerPaymentTimelockArgs,
            SearchForFundingSpendErr, SendMakerPaymentArgs, SwapTxTypeWithSecretHash, TakerCoinSwapOpsV2, ToBytes,
            TradePreimageValue, Transaction, ValidateTakerFundingArgs};
use common::custom_futures::FutureTimerExt;
use common::executor::Timer;
use common::log::{debug, error, id_for_log, info, warn};
use common::mm_number::{BigDecimal, MmNumber};
use common::now_ms;
use crypto::secret_hash_algo::SecretHashAlgo;
use futures::compat::Future01CompatExt;
use futures::future::AbortHandle;
use keys::KeyPair;
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use mm2_state_machine::prelude::*;
use mm2_state_machine::storable_state_machine::*;
use rpc::v1::types::{Bytes as BytesJson, H256 as H256Json};
use serde::{Deserialize, Serialize};
use std::marker::PhantomData;
use uuid::Uuid;

use super::check_balance::check_balance_for_v2_swap_start;
use super::evidence_wait::{recovery_unanswered_text, Read, WaitLog};
use super::legacy_claim_wait::CLAIM_WAIT_PACING;
use super::one_host_followup::OneHostTry;
use super::one_host_v2::{one_more_attempt_at_bound, refund_send_failed_on_one_host, refund_sent_on_one_host, strict,
                         waited_on_single_not_yet, FailedRefundSend};
use super::swap_lock::SwapLock;
use super::swap_step_stop::{answer_for_transition, V2Transition, WalletSendFailure};
use super::swap_v2_common::*;
use super::swap_v2_pb::*;
use super::swap_v2_record::{StoredTxs, SwapLeg};
use super::swap_v2_signed_store::{self, hash_text};
use super::v2_claim_care::{care_for_v2_claim, claim_broadcast_refused_answer, claim_display,
                           claim_look_unanswered_answer, claim_not_parsed_answer, claim_on_chain_answer,
                           maker_care_next, maker_v2_claim_lost_reason, recover_claim_at_care_end,
                           refund_not_final_answer, v2_claim_care_end, ClaimCareRecovery, ClaimRecovery,
                           MakerCareNext, V2ClaimLook, V2OwnClaim};
use super::SwapConfirmationsSettings;

/// Maximum allowed difference between maker and taker `started_at` timestamps (seconds).
const MAX_STARTED_AT_DIFF: u64 = 60;

// Events (persisted to DB for recovery) --------------------------------------

/// Every state transition emits one of these events, which is appended to the
/// swap's event log in storage.  On recovery, events are replayed to reach the
/// last known state.
///
/// Stored as `{"event_type": <name>, "event_data": {...}}`, with transactions, trade fees and negotiation data in
/// the member shapes of CRD ch.52 §52.10A item 4 (items 7.3, 7.4). This project's older forms read through
/// [`super::swap_v2_record::events_from_json`].
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "event_type", content = "event_data")]
pub enum MakerSwapEvent {
    /// Swap initialisation completed; trade fees estimated.
    Initialized {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        maker_payment_trade_fee: StoredTradeFee,
        taker_payment_spend_trade_fee: StoredTradeFee,
        /// The part of `taker_payment_spend_trade_fee` that must stay free in
        /// our own balance — zero when the taker coin takes the fee out of the
        /// payment we are claiming (CRD ch.52 R64). The coin that pays it is not
        /// persisted: it is that coin's platform ticker, which does not vary.
        ///
        /// Additive and defaulted: a log written before this field existed
        /// resumes with no headroom rather than failing to parse.
        #[serde(default)]
        taker_payment_spend_headroom: MmNumber,
        /// The reservable part of `maker_payment_trade_fee` (CRD ch.52 R58,
        /// R62): the whole amount unless the maker coin marks it payable out of
        /// the trading volume, in which case zero. This project's addition inside
        /// `event_data`; a record without it (a reference record) takes the part
        /// from `maker_payment_trade_fee` (CRD ch.52 §52.10A item 7.4; the status
        /// note of 2026-12-22 after §52.10A, item 5).
        #[serde(default)]
        maker_payment_trade_fee_reservable: Option<MmNumber>,
    },
    /// Waiting for taker to send funding; negotiation data exchanged.
    WaitingForTakerFunding {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredMakerNegotiationData,
        maker_payment_trade_fee: StoredTradeFee,
    },
    /// Taker funding transaction received and validated.
    TakerFundingReceived {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredMakerNegotiationData,
        taker_funding: StoredTx,
        maker_payment_trade_fee: StoredTradeFee,
        /// When the taker funding information arrived, in seconds since the epoch: the maker sends its payment only
        /// within [`MAKER_PAYMENT_SEND_WINDOW_SECS`] after it. This project's addition, additive and defaulted; a
        /// record written before it has none, and such a swap does not send the maker payment.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        taker_funding_arrived_at: Option<u64>,
    },
    /// Maker payment broadcast and funding-spend preimage generated.
    MakerPaymentSentFundingSpendGenerated {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredMakerNegotiationData,
        maker_payment: StoredTx,
        taker_funding: StoredTx,
        funding_spend_preimage: StoredTxPreimage,
        /// The premium the validated taker funding holds, in coin units: the value of its funding output less the
        /// exact taker payment ([`TakerCoinSwapOpsV2::taker_funding_premium_v2`]). The status shows it as the
        /// premium. This project's addition, additive and defaulted; a record without it shows the premium column,
        /// as before.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        taker_funding_premium: Option<MmNumber>,
    },
    /// Maker payment needs to be refunded (error recovery).
    MakerPaymentRefundRequired {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredMakerNegotiationData,
        maker_payment: StoredTx,
        reason: AbortReason,
    },
    /// Maker payment was successfully refunded.
    MakerPaymentRefunded {
        maker_payment: StoredTx,
        maker_payment_refund: StoredTx,
        reason: AbortReason,
    },
    /// Taker payment transaction received and validated.
    TakerPaymentReceived {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredMakerNegotiationData,
        maker_payment: StoredTx,
        taker_payment: StoredTx,
    },
    /// Like TakerPaymentReceived but taker sends no spend preimage (EVM coins). Stored under the reference name;
    /// this project's older name reads (CRD ch.52 §52.10A item 8.4; the status note of 2026-12-22 after §52.10A,
    /// item 2).
    #[serde(
        rename = "TakerPaymentReceivedAndPreimageValidationSkipped",
        alias = "TakerPaymentReceivedPreimageSkipped"
    )]
    TakerPaymentReceivedPreimageSkipped {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredMakerNegotiationData,
        maker_payment: StoredTx,
        taker_payment: StoredTx,
    },
    /// Taker payment was successfully spent (happy path near-completion).
    TakerPaymentSpent {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        maker_payment: StoredTx,
        taker_payment: StoredTx,
        taker_payment_spend: StoredTx,
        negotiation_data: StoredMakerNegotiationData,
    },
    /// Swap aborted before maker payment was sent.
    Aborted { reason: AbortReason },
    /// Swap completed successfully.
    Completed,
}

// Database representation ----------------------------------------------------

/// Serialisable representation of the maker swap stored in the DB.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct MakerSwapDbRepr {
    pub maker_coin: String,
    pub maker_volume: MmNumber,
    pub maker_secret: H256Json,
    pub maker_secret_hash: BytesJson,
    pub secret_hash_algo: SecretHashAlgo,
    pub started_at: u64,
    pub lock_duration: u64,
    pub taker_coin: String,
    pub taker_volume: MmNumber,
    pub taker_premium: MmNumber,
    pub dex_fee_amount: MmNumber,
    pub dex_fee_burn: MmNumber,
    pub conf_settings: SwapConfirmationsSettings,
    pub uuid: Uuid,
    pub p2p_keypair: Option<SerializableKeypairBytes>,
    pub events: Vec<MakerSwapEvent>,
    pub taker_p2p_pub: BytesJson,
    pub swap_version: u8,
}

/// Opaque serialized P2P keypair bytes.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SerializableKeypairBytes(pub Vec<u8>);

// State machine --------------------------------------------------------------

pub struct MakerSwapStateMachine<MakerCoin: MmCoin + MakerCoinSwapOpsV2, TakerCoin: MmCoin + TakerCoinSwapOpsV2> {
    pub ctx: MmArc,
    pub storage: MakerSwapStorage,
    pub maker_coin: MakerCoin,
    pub maker_volume: MmNumber,
    pub secret: primitives::hash::H256,
    pub secret_hash_algo: SecretHashAlgo,
    pub started_at: u64,
    pub lock_duration: u64,
    pub taker_coin: TakerCoin,
    pub taker_volume: MmNumber,
    pub taker_premium: MmNumber,
    pub conf_settings: SwapConfirmationsSettings,
    pub uuid: Uuid,
    pub p2p_topic: String,
    pub p2p_keypair: Option<KeyPair>,
    pub taker_p2p_pubkey: Vec<u8>,
    pub require_taker_funding_confirm: bool,
    pub require_taker_payment_spend_confirm: bool,
    pub swap_version: u8,
    /// Taker-coin balance to keep free for spending the taker payment (ch.52
    /// R64). Learned from the `Initialized` event — on a live run when it is
    /// applied, on a resume by reading it back out of the persisted log — so
    /// that a swap resumed past initialisation still holds its headroom.
    pub taker_payment_spend_headroom: MmNumber,
    /// The reservable part of the fee to send the maker payment (ch.52 R58,
    /// R62). Populated the same way as `taker_payment_spend_headroom` — from
    /// the `Initialized` event, live or read back on resume — because
    /// `WaitingForTakerFunding` and `TakerFundingReceived`, which also
    /// re-create this reservation on resume (R63), do not themselves carry it.
    pub maker_payment_trade_fee_reservable: MmNumber,
    /// What the failed maker payment send says about its error, from the send to the transition into `Aborted` that
    /// follows it. The hook before a transition reads it, and it is never persisted (it is not part of any event).
    wallet_send_failure: Option<WalletSendFailure>,
    /// Stops the renewal of the swap lock; set when the run starts and used when it ends (CRD ch.52 R5, R6, R59).
    lock_renewal: Option<AbortHandle>,
    /// The dex-fee part of the record (§52.10A item 2): on a fresh start the estimate made before the taker's public
    /// key is known (§52.10A item 2.2, see `new_fresh`); on a resume the stored value. Written once, with the record;
    /// no step of the swap reads it.
    pub(super) dex_fee_amount: MmNumber,
    /// The burn part of the dex fee, taken the same way as `dex_fee_amount`.
    pub(super) dex_fee_burn: MmNumber,
}

impl MakerSwapEvent {
    /// The name of the event and how its transition counts for the stop of the node: a failure is a transition into
    /// `Aborted` or into `MakerPaymentRefundRequired`. The match lists every variant with no wildcard arm, so a
    /// variant added later does not compile until it is decided here.
    pub(super) fn stop_class(&self) -> (&'static str, V2Transition) {
        match self {
            MakerSwapEvent::Initialized { .. } => ("Initialized", V2Transition::Success),
            MakerSwapEvent::WaitingForTakerFunding { .. } => ("WaitingForTakerFunding", V2Transition::Success),
            MakerSwapEvent::TakerFundingReceived { .. } => ("TakerFundingReceived", V2Transition::Success),
            MakerSwapEvent::MakerPaymentSentFundingSpendGenerated { .. } => {
                ("MakerPaymentSentFundingSpendGenerated", V2Transition::Success)
            },
            MakerSwapEvent::MakerPaymentRefundRequired { .. } => ("MakerPaymentRefundRequired", V2Transition::Failure),
            MakerSwapEvent::MakerPaymentRefunded { .. } => ("MakerPaymentRefunded", V2Transition::SuccessFinal),
            MakerSwapEvent::TakerPaymentReceived { .. } => ("TakerPaymentReceived", V2Transition::Success),
            MakerSwapEvent::TakerPaymentReceivedPreimageSkipped { .. } => (
                "TakerPaymentReceivedAndPreimageValidationSkipped",
                V2Transition::Success,
            ),
            MakerSwapEvent::TakerPaymentSpent { .. } => ("TakerPaymentSpent", V2Transition::Success),
            MakerSwapEvent::Aborted { .. } => ("Aborted", V2Transition::Failure),
            MakerSwapEvent::Completed => ("Completed", V2Transition::SuccessFinal),
        }
    }
}

/// The reservable part of the fee to send the maker payment (CRD ch.52 R58, R62), from the `Initialized` event:
/// the part this project stores with the event, and for a record that lacks it (a reference record, or an older
/// one of this project) the part the stored trade fee gives: zero when it is paid out of the trading volume, else
/// its amount (CRD ch.52 §52.10A item 7.4; the status note of 2026-12-22 after §52.10A, item 5).
pub(super) fn maker_payment_fee_reservable(fee: &StoredTradeFee, stored_part: &Option<MmNumber>) -> MmNumber {
    match stored_part {
        Some(part) => part.clone(),
        None => super::fee_reservable_amount(&fee.to_trade_fee()),
    }
}

impl StoredTxs for MakerSwapEvent {
    /// Every transaction member with the coin it is on (CRD ch.52 §52.10A item 7.7). The match lists every variant
    /// with no wildcard arm, so a variant added later does not compile until its members are listed here.
    fn stored_txs_mut(&mut self) -> Vec<(SwapLeg, &mut StoredTx)> {
        match self {
            MakerSwapEvent::Initialized { .. }
            | MakerSwapEvent::WaitingForTakerFunding { .. }
            | MakerSwapEvent::Aborted { .. }
            | MakerSwapEvent::Completed => Vec::new(),
            MakerSwapEvent::TakerFundingReceived { taker_funding, .. } => vec![(SwapLeg::Taker, taker_funding)],
            MakerSwapEvent::MakerPaymentSentFundingSpendGenerated {
                maker_payment,
                taker_funding,
                ..
            } => vec![(SwapLeg::Maker, maker_payment), (SwapLeg::Taker, taker_funding)],
            MakerSwapEvent::MakerPaymentRefundRequired { maker_payment, .. } => vec![(SwapLeg::Maker, maker_payment)],
            MakerSwapEvent::MakerPaymentRefunded {
                maker_payment,
                maker_payment_refund,
                ..
            } => vec![(SwapLeg::Maker, maker_payment), (SwapLeg::Maker, maker_payment_refund)],
            MakerSwapEvent::TakerPaymentReceived {
                maker_payment,
                taker_payment,
                ..
            }
            | MakerSwapEvent::TakerPaymentReceivedPreimageSkipped {
                maker_payment,
                taker_payment,
                ..
            } => vec![(SwapLeg::Maker, maker_payment), (SwapLeg::Taker, taker_payment)],
            MakerSwapEvent::TakerPaymentSpent {
                maker_payment,
                taker_payment,
                taker_payment_spend,
                ..
            } => vec![
                (SwapLeg::Maker, maker_payment),
                (SwapLeg::Taker, taker_payment),
                (SwapLeg::Taker, taker_payment_spend),
            ],
        }
    }
}

impl<MakerCoin, TakerCoin> MakerSwapStateMachine<MakerCoin, TakerCoin>
where
    MakerCoin: MmCoin + MakerCoinSwapOpsV2,
    TakerCoin: MmCoin + TakerCoinSwapOpsV2,
{
    /// Builds the machine of a new maker swap from the inputs of CRD ch.52 the status note after R5, item 2: no
    /// premium, the node's persistent peer-to-peer key as the message key (R47), the fixed confirmation-order policy
    /// (item 6), and nothing reserved yet (the reservation is made when `Initialized` is applied, R58). The record is
    /// written by the start sequence of R5 when the run starts, so this writes and reserves nothing.
    ///
    /// The record's dex-fee columns hold the estimate made before the taker's public key is known (CRD ch.52 §52.10A
    /// item 2.2): the same version-two fee function the maker uses later, without the taker's key, so the standard,
    /// non-exempt case. A maker row can therefore show a fee for a swap whose real fee is waived; a resume does not
    /// use the columns.
    ///
    /// # Errors
    ///
    /// When the node's netid has no network configuration, so that the estimate cannot be made. Nothing is written or
    /// reserved then.
    pub(crate) fn new_fresh(start: FreshSwapV2<MakerCoin, TakerCoin>) -> Result<Self, String> {
        let net_config = mm2_net_config::net_config_for(start.ctx.netid())
            .ok_or_else(|| format!("No net config for netid {}", start.ctx.netid()))?;
        let dex_fee_estimate = super::compute_dex_fee_v2_from_coin(
            net_config,
            &start.taker_coin,
            start.maker_coin.ticker(),
            &start.taker_volume,
        );
        let policy = &V2_CONFIRMATION_ORDER_POLICY;
        Ok(MakerSwapStateMachine {
            storage: MakerSwapStorage::new(start.ctx.clone()),
            ctx: start.ctx,
            maker_coin: start.maker_coin,
            maker_volume: start.maker_volume,
            secret: start.secret.into(),
            secret_hash_algo: start.secret_hash_algo,
            started_at: start.started_at,
            lock_duration: start.lock_duration,
            taker_coin: start.taker_coin,
            taker_volume: start.taker_volume,
            taker_premium: MmNumber::default(),
            conf_settings: start.conf_settings,
            uuid: start.uuid,
            p2p_topic: super::swap_v2_topic(&start.uuid),
            p2p_keypair: None,
            taker_p2p_pubkey: start.counterparty_p2p_pub.serialize().to_vec(),
            require_taker_funding_confirm: policy.maker_requires_taker_funding_confirm,
            require_taker_payment_spend_confirm: policy.maker_requires_taker_payment_spend_confirm,
            swap_version: start.swap_version,
            taker_payment_spend_headroom: MmNumber::default(),
            maker_payment_trade_fee_reservable: MmNumber::default(),
            wallet_send_failure: None,
            lock_renewal: None,
            dex_fee_amount: dex_fee_estimate.fee_amount(),
            dex_fee_burn: dex_fee_estimate.burn_amount(),
        })
    }

    pub fn taker_payment_conf_timeout(&self) -> u64 { self.started_at + self.lock_duration * 2 / 3 }

    pub fn maker_payment_locktime(&self) -> u64 { self.started_at + 2 * self.lock_duration }

    pub fn secret_hash(&self) -> Vec<u8> { self.secret_hash_algo.hash_secret(self.secret.as_slice()) }

    pub fn unique_data(&self) -> Vec<u8> { self.secret_hash() }

    /// The coin whose balance pays for spending the taker payment. For an ERC20
    /// taker coin that is the platform coin, not the token — the same choice the
    /// coin makes when it reports the fee.
    fn taker_payment_spend_fee_coin(&self) -> &str { self.taker_coin.platform_ticker() }

    fn reserve_taker_payment_spend_headroom(&self) {
        super::reserve_v2_spend_headroom(
            &self.ctx,
            self.uuid,
            self.taker_payment_spend_fee_coin(),
            self.taker_payment_spend_headroom.clone(),
        );
    }

    fn release_taker_payment_spend_headroom(&self) {
        super::release_v2_spend_headroom(&self.ctx, &self.uuid, self.taker_payment_spend_fee_coin());
    }

    /// The coin whose balance pays for sending the maker payment. For an ERC20
    /// maker coin that is the platform coin, not the token — the same choice
    /// the coin makes when it reports the fee (ch.52 R58, R62).
    fn maker_payment_trade_fee_coin(&self) -> &str { self.maker_coin.platform_ticker() }

    /// Reserve both halves of the short-lived (R58) reservation: the maker's
    /// own outgoing volume, and the fee to send it — which may land in the same
    /// bucket as the volume or, for a token maker coin, in a different one.
    /// They are two entries, of the kinds `Volume` and `SendFee`, also in one
    /// bucket, and are released together by `release_maker_payment_volume`.
    fn reserve_maker_payment_volume(&self) {
        super::reserve_v2_amount(
            &self.ctx,
            self.uuid,
            super::LockedAmountV2Kind::Volume,
            self.maker_coin.ticker(),
            self.maker_volume.clone(),
        );
        super::reserve_v2_amount(
            &self.ctx,
            self.uuid,
            super::LockedAmountV2Kind::SendFee,
            self.maker_payment_trade_fee_coin(),
            self.maker_payment_trade_fee_reservable.clone(),
        );
    }

    /// Release both halves reserved by `reserve_maker_payment_volume`, in
    /// whichever bucket(s) they ended up in, and not the spend headroom (R64).
    fn release_maker_payment_volume(&self) {
        super::release_v2_amount(
            &self.ctx,
            &self.uuid,
            super::LockedAmountV2Kind::Volume,
            self.maker_coin.ticker(),
        );
        super::release_v2_amount(
            &self.ctx,
            &self.uuid,
            super::LockedAmountV2Kind::SendFee,
            self.maker_payment_trade_fee_coin(),
        );
    }
}

// States — each carries PhantomData to bind to the generic state machine -----

pub struct Initialize<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>(PhantomData<(M, T)>);

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> Default for Initialize<M, T> {
    fn default() -> Self { Initialize(PhantomData) }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> std::fmt::Debug for Initialize<M, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_struct("Initialize").finish() }
}

pub struct Initialized<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub maker_payment_trade_fee: StoredTradeFee,
    pub taker_payment_spend_trade_fee: StoredTradeFee,
    pub taker_payment_spend_headroom: MmNumber,
    pub maker_payment_trade_fee_reservable: Option<MmNumber>,
    _p: PhantomData<(M, T)>,
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> Initialized<M, T> {
    pub fn new(
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        maker_payment_trade_fee: StoredTradeFee,
        taker_payment_spend_trade_fee: StoredTradeFee,
        taker_payment_spend_headroom: MmNumber,
        maker_payment_trade_fee_reservable: Option<MmNumber>,
    ) -> Self {
        Initialized {
            maker_coin_start_block,
            taker_coin_start_block,
            maker_payment_trade_fee,
            taker_payment_spend_trade_fee,
            taker_payment_spend_headroom,
            maker_payment_trade_fee_reservable,
            _p: PhantomData,
        }
    }
}

pub struct WaitingForTakerFunding<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub negotiation_data: StoredMakerNegotiationData,
    pub maker_payment_trade_fee: StoredTradeFee,
    _p: PhantomData<(M, T)>,
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> WaitingForTakerFunding<M, T> {
    pub fn new(
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredMakerNegotiationData,
        maker_payment_trade_fee: StoredTradeFee,
    ) -> Self {
        WaitingForTakerFunding {
            maker_coin_start_block,
            taker_coin_start_block,
            negotiation_data,
            maker_payment_trade_fee,
            _p: PhantomData,
        }
    }
}

pub struct TakerFundingReceived<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub negotiation_data: StoredMakerNegotiationData,
    pub taker_funding: StoredTx,
    pub maker_payment_trade_fee: StoredTradeFee,
    /// When the taker funding information arrived (seconds since the epoch); `None` for a record written before it.
    pub taker_funding_arrived_at: Option<u64>,
    _p: PhantomData<(M, T)>,
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerFundingReceived<M, T> {
    pub fn new(
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredMakerNegotiationData,
        taker_funding: StoredTx,
        maker_payment_trade_fee: StoredTradeFee,
        taker_funding_arrived_at: Option<u64>,
    ) -> Self {
        TakerFundingReceived {
            maker_coin_start_block,
            taker_coin_start_block,
            negotiation_data,
            taker_funding,
            maker_payment_trade_fee,
            taker_funding_arrived_at,
            _p: PhantomData,
        }
    }
}

pub struct MakerPaymentSentFundingSpendGenerated<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub negotiation_data: StoredMakerNegotiationData,
    pub maker_payment: StoredTx,
    pub taker_funding: StoredTx,
    pub funding_spend_preimage: StoredTxPreimage,
    /// The premium the validated taker funding holds, in coin units, where the taker coin shows one.
    pub taker_funding_premium: Option<MmNumber>,
    _p: PhantomData<(M, T)>,
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> MakerPaymentSentFundingSpendGenerated<M, T> {
    pub fn new(
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredMakerNegotiationData,
        maker_payment: StoredTx,
        taker_funding: StoredTx,
        funding_spend_preimage: StoredTxPreimage,
        taker_funding_premium: Option<MmNumber>,
    ) -> Self {
        MakerPaymentSentFundingSpendGenerated {
            maker_coin_start_block,
            taker_coin_start_block,
            negotiation_data,
            maker_payment,
            taker_funding,
            funding_spend_preimage,
            taker_funding_premium,
            _p: PhantomData,
        }
    }

    /// Shared body for this state's `on_changed` abort paths: they all carry the same
    /// fields forward into `MakerPaymentRefundRequired` and differ only in `reason`.
    async fn abort_to_maker_payment_refund_required(
        &self,
        reason: AbortReason,
        sm: &mut MakerSwapStateMachine<M, T>,
    ) -> StateResult<MakerSwapStateMachine<M, T>> {
        Self::change_state(
            MakerPaymentRefundRequired::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                self.negotiation_data.clone(),
                self.maker_payment.clone(),
                reason,
            ),
            sm,
        )
        .await
    }
}

pub struct TakerPaymentReceived<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub negotiation_data: StoredMakerNegotiationData,
    pub maker_payment: StoredTx,
    pub taker_payment: StoredTx,
    _p: PhantomData<(M, T)>,
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerPaymentReceived<M, T> {
    pub fn new(
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredMakerNegotiationData,
        maker_payment: StoredTx,
        taker_payment: StoredTx,
    ) -> Self {
        TakerPaymentReceived {
            maker_coin_start_block,
            taker_coin_start_block,
            negotiation_data,
            maker_payment,
            taker_payment,
            _p: PhantomData,
        }
    }

    /// Shared body for this state's `on_changed` abort paths: they all carry the same
    /// fields forward into `MakerPaymentRefundRequired` and differ only in `reason`.
    async fn abort_to_maker_payment_refund_required(
        &self,
        reason: AbortReason,
        sm: &mut MakerSwapStateMachine<M, T>,
    ) -> StateResult<MakerSwapStateMachine<M, T>> {
        Self::change_state(
            MakerPaymentRefundRequired::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                self.negotiation_data.clone(),
                self.maker_payment.clone(),
                reason,
            ),
            sm,
        )
        .await
    }
}

pub struct TakerPaymentReceivedPreimageSkipped<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub negotiation_data: StoredMakerNegotiationData,
    pub maker_payment: StoredTx,
    pub taker_payment: StoredTx,
    _p: PhantomData<(M, T)>,
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerPaymentReceivedPreimageSkipped<M, T> {
    pub fn new(
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredMakerNegotiationData,
        maker_payment: StoredTx,
        taker_payment: StoredTx,
    ) -> Self {
        TakerPaymentReceivedPreimageSkipped {
            maker_coin_start_block,
            taker_coin_start_block,
            negotiation_data,
            maker_payment,
            taker_payment,
            _p: PhantomData,
        }
    }

    /// Shared body for this state's `on_changed` abort paths: they all carry the same
    /// fields forward into `MakerPaymentRefundRequired` and differ only in `reason`.
    async fn abort_to_maker_payment_refund_required(
        &self,
        reason: AbortReason,
        sm: &mut MakerSwapStateMachine<M, T>,
    ) -> StateResult<MakerSwapStateMachine<M, T>> {
        Self::change_state(
            MakerPaymentRefundRequired::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                self.negotiation_data.clone(),
                self.maker_payment.clone(),
                reason,
            ),
            sm,
        )
        .await
    }
}

pub struct TakerPaymentSpent<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub maker_payment: StoredTx,
    pub taker_payment: StoredTx,
    pub taker_payment_spend: StoredTx,
    pub negotiation_data: StoredMakerNegotiationData,
    _p: PhantomData<(M, T)>,
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerPaymentSpent<M, T> {
    pub fn new(
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        maker_payment: StoredTx,
        taker_payment: StoredTx,
        taker_payment_spend: StoredTx,
        negotiation_data: StoredMakerNegotiationData,
    ) -> Self {
        TakerPaymentSpent {
            maker_coin_start_block,
            taker_coin_start_block,
            maker_payment,
            taker_payment,
            taker_payment_spend,
            negotiation_data,
            _p: PhantomData,
        }
    }
}

pub struct MakerPaymentRefundRequired<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub negotiation_data: StoredMakerNegotiationData,
    pub maker_payment: StoredTx,
    pub reason: AbortReason,
    _p: PhantomData<(M, T)>,
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> MakerPaymentRefundRequired<M, T> {
    pub fn new(
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredMakerNegotiationData,
        maker_payment: StoredTx,
        reason: AbortReason,
    ) -> Self {
        MakerPaymentRefundRequired {
            maker_coin_start_block,
            taker_coin_start_block,
            negotiation_data,
            maker_payment,
            reason,
            _p: PhantomData,
        }
    }
}

pub struct MakerPaymentRefunded<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_payment: StoredTx,
    pub maker_payment_refund: StoredTx,
    pub reason: AbortReason,
    _p: PhantomData<(M, T)>,
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> MakerPaymentRefunded<M, T> {
    pub fn new(maker_payment: StoredTx, maker_payment_refund: StoredTx, reason: AbortReason) -> Self {
        MakerPaymentRefunded {
            maker_payment,
            maker_payment_refund,
            reason,
            _p: PhantomData,
        }
    }
}

pub struct Completed<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>(PhantomData<(M, T)>);

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> Completed<M, T> {
    pub fn new() -> Self { Completed(PhantomData) }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> Default for Completed<M, T> {
    fn default() -> Self { Self::new() }
}

pub struct Aborted<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub reason: AbortReason,
    _p: PhantomData<(M, T)>,
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> Aborted<M, T> {
    pub fn new(reason: AbortReason) -> Self {
        Aborted {
            reason,
            _p: PhantomData,
        }
    }
}

// Transition declarations (state → state) ------------------------------------

// Initialize →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<Initialize<M, T>>
    for Initialized<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<Initialize<M, T>>
    for Aborted<M, T>
{
}

// Initialized →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<Initialized<M, T>>
    for WaitingForTakerFunding<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<Initialized<M, T>>
    for Aborted<M, T>
{
}

// WaitingForTakerFunding →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<WaitingForTakerFunding<M, T>>
    for TakerFundingReceived<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<WaitingForTakerFunding<M, T>>
    for Aborted<M, T>
{
}

// TakerFundingReceived →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerFundingReceived<M, T>>
    for MakerPaymentSentFundingSpendGenerated<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerFundingReceived<M, T>>
    for Aborted<M, T>
{
}

// MakerPaymentSentFundingSpendGenerated →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<MakerPaymentSentFundingSpendGenerated<M, T>> for TakerPaymentReceived<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<MakerPaymentSentFundingSpendGenerated<M, T>> for TakerPaymentReceivedPreimageSkipped<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<MakerPaymentSentFundingSpendGenerated<M, T>> for MakerPaymentRefundRequired<M, T>
{
}
// A search for the funding spend that stays undetermined until the bound of its wait ends the swap.
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<MakerPaymentSentFundingSpendGenerated<M, T>> for Aborted<M, T>
{
}

// TakerPaymentReceived →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerPaymentReceived<M, T>>
    for TakerPaymentSpent<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerPaymentReceived<M, T>>
    for MakerPaymentRefundRequired<M, T>
{
}
// A confirmation read that stays undetermined until the bound of its wait ends the swap.
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerPaymentReceived<M, T>>
    for Aborted<M, T>
{
}

// TakerPaymentReceivedPreimageSkipped →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<TakerPaymentReceivedPreimageSkipped<M, T>> for TakerPaymentSpent<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<TakerPaymentReceivedPreimageSkipped<M, T>> for MakerPaymentRefundRequired<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<TakerPaymentReceivedPreimageSkipped<M, T>> for Aborted<M, T>
{
}

// TakerPaymentSpent →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerPaymentSpent<M, T>>
    for Completed<M, T>
{
}
// The 30-day end of the care of the claim (plan `claim-care-by-chain-time`, decision 9).
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerPaymentSpent<M, T>>
    for Aborted<M, T>
{
}
// The claim is lost: the taker's refund of the taker payment is confirmed, and the maker payment is refunded (plan
// `claim-care-by-chain-time`, Part A).
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerPaymentSpent<M, T>>
    for MakerPaymentRefundRequired<M, T>
{
}

// MakerPaymentRefundRequired →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<MakerPaymentRefundRequired<M, T>>
    for MakerPaymentRefunded<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<MakerPaymentRefundRequired<M, T>>
    for Aborted<M, T>
{
}
// The look before the refund found the maker's own claim of the taker payment on chain (CRD ch.51 R82 item 1).
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<MakerPaymentRefundRequired<M, T>>
    for TakerPaymentSpent<M, T>
{
}

// StorableStateMachine implementation ----------------------------------------

#[async_trait::async_trait]
impl<MakerCoin, TakerCoin> StorableStateMachine for MakerSwapStateMachine<MakerCoin, TakerCoin>
where
    MakerCoin: MmCoin + MakerCoinSwapOpsV2,
    TakerCoin: MmCoin + TakerCoinSwapOpsV2,
{
    type Storage = MakerSwapStorage;
    type Result = ();
    type Error = MmError<SwapStateMachineError>;
    type ReentrancyLock = SwapLock;
    type RecreateCtx = SwapRecreateCtx<MakerCoin, TakerCoin>;
    type RecreateError = MmError<SwapRecreateError>;

    fn to_db_repr(&self) -> MakerSwapDbRepr {
        MakerSwapDbRepr {
            maker_coin: self.maker_coin.ticker().into(),
            maker_volume: self.maker_volume.clone(),
            maker_secret: self.secret.into(),
            maker_secret_hash: self.secret_hash().into(),
            secret_hash_algo: self.secret_hash_algo,
            started_at: self.started_at,
            lock_duration: self.lock_duration,
            taker_coin: self.taker_coin.ticker().into(),
            taker_volume: self.taker_volume.clone(),
            taker_premium: self.taker_premium.clone(),
            dex_fee_amount: self.dex_fee_amount.clone(),
            dex_fee_burn: self.dex_fee_burn.clone(),
            conf_settings: self.conf_settings,
            uuid: self.uuid,
            p2p_keypair: self
                .p2p_keypair
                .as_ref()
                .map(|kp| SerializableKeypairBytes(kp.private().secret.to_vec())),
            events: Vec::new(),
            taker_p2p_pub: BytesJson::from(self.taker_p2p_pubkey.clone()),
            swap_version: self.swap_version,
        }
    }

    fn storage(&mut self) -> &mut Self::Storage { &mut self.storage }

    fn id(&self) -> <Self::Storage as StateMachineStorage>::MachineId { self.uuid }

    async fn recreate_machine(
        uuid: Uuid,
        storage: MakerSwapStorage,
        mut repr: MakerSwapDbRepr,
        recreate_ctx: Self::RecreateCtx,
    ) -> Result<(RestoredMachine<Self>, Box<dyn RestoredState<StateMachine = Self>>), Self::RecreateError> {
        if repr.events.is_empty() {
            return MmError::err(SwapRecreateError::NoEvents);
        }

        let last_event = repr.events.remove(repr.events.len() - 1);

        // Only `Initialized` records the headroom, but the swap owes it for as
        // long as the taker payment is unspent, so recover it from the log
        // rather than from whichever event we happen to be resuming at.
        let (taker_payment_spend_headroom, maker_payment_trade_fee_reservable) = repr
            .events
            .iter()
            .chain(std::iter::once(&last_event))
            .find_map(|event| match event {
                MakerSwapEvent::Initialized {
                    maker_payment_trade_fee,
                    taker_payment_spend_headroom,
                    maker_payment_trade_fee_reservable,
                    ..
                } => Some((
                    taker_payment_spend_headroom.clone(),
                    maker_payment_fee_reservable(maker_payment_trade_fee, maker_payment_trade_fee_reservable),
                )),
                _ => None,
            })
            .unwrap_or_default();

        let current_state: Box<dyn RestoredState<StateMachine = Self>> = match last_event {
            MakerSwapEvent::Initialized {
                maker_coin_start_block,
                taker_coin_start_block,
                maker_payment_trade_fee,
                taker_payment_spend_trade_fee,
                taker_payment_spend_headroom,
                maker_payment_trade_fee_reservable,
            } => Box::new(Initialized::new(
                maker_coin_start_block,
                taker_coin_start_block,
                maker_payment_trade_fee,
                taker_payment_spend_trade_fee,
                taker_payment_spend_headroom,
                maker_payment_trade_fee_reservable,
            )),
            MakerSwapEvent::WaitingForTakerFunding {
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                maker_payment_trade_fee,
            } => Box::new(WaitingForTakerFunding::new(
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                maker_payment_trade_fee,
            )),
            MakerSwapEvent::TakerFundingReceived {
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_funding,
                maker_payment_trade_fee,
                taker_funding_arrived_at,
            } => Box::new(TakerFundingReceived::new(
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_funding,
                maker_payment_trade_fee,
                taker_funding_arrived_at,
            )),
            MakerSwapEvent::MakerPaymentSentFundingSpendGenerated {
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                maker_payment,
                taker_funding,
                funding_spend_preimage,
                taker_funding_premium,
            } => Box::new(MakerPaymentSentFundingSpendGenerated::new(
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                maker_payment,
                taker_funding,
                funding_spend_preimage,
                taker_funding_premium,
            )),
            MakerSwapEvent::MakerPaymentRefundRequired {
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                maker_payment,
                reason,
            } => Box::new(MakerPaymentRefundRequired::new(
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                maker_payment,
                reason,
            )),
            MakerSwapEvent::MakerPaymentRefunded {
                maker_payment,
                maker_payment_refund,
                reason,
            } => Box::new(MakerPaymentRefunded::new(maker_payment, maker_payment_refund, reason)),
            MakerSwapEvent::TakerPaymentReceived {
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                maker_payment,
                taker_payment,
            } => Box::new(TakerPaymentReceived::new(
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                maker_payment,
                taker_payment,
            )),
            MakerSwapEvent::TakerPaymentReceivedPreimageSkipped {
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                maker_payment,
                taker_payment,
            } => Box::new(TakerPaymentReceivedPreimageSkipped::new(
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                maker_payment,
                taker_payment,
            )),
            MakerSwapEvent::TakerPaymentSpent {
                maker_coin_start_block,
                taker_coin_start_block,
                maker_payment,
                taker_payment,
                taker_payment_spend,
                negotiation_data,
            } => Box::new(TakerPaymentSpent::new(
                maker_coin_start_block,
                taker_coin_start_block,
                maker_payment,
                taker_payment,
                taker_payment_spend,
                negotiation_data,
            )),
            MakerSwapEvent::Aborted { .. } => {
                return MmError::err(SwapRecreateError::Internal("Cannot recreate from Aborted".into()))
            },
            MakerSwapEvent::Completed => {
                return MmError::err(SwapRecreateError::Internal("Cannot recreate from Completed".into()))
            },
        };

        let p2p_topic = super::swap_v2_topic(&uuid);
        let machine = MakerSwapStateMachine {
            ctx: storage.get_ctx(),
            storage,
            maker_coin: recreate_ctx.maker_coin,
            maker_volume: repr.maker_volume,
            secret: repr.maker_secret.into(),
            secret_hash_algo: repr.secret_hash_algo,
            started_at: repr.started_at,
            lock_duration: repr.lock_duration,
            taker_coin: recreate_ctx.taker_coin,
            taker_volume: repr.taker_volume,
            taker_premium: repr.taker_premium,
            conf_settings: repr.conf_settings,
            uuid,
            p2p_topic,
            p2p_keypair: super::swap_v2_common::p2p_keypair_from_repr(repr.p2p_keypair)?,
            taker_p2p_pubkey: repr.taker_p2p_pub.into(),
            require_taker_funding_confirm: V2_CONFIRMATION_ORDER_POLICY.maker_requires_taker_funding_confirm,
            require_taker_payment_spend_confirm: V2_CONFIRMATION_ORDER_POLICY
                .maker_requires_taker_payment_spend_confirm,
            swap_version: repr.swap_version,
            taker_payment_spend_headroom,
            maker_payment_trade_fee_reservable,
            wallet_send_failure: None,
            lock_renewal: None,
            dex_fee_amount: repr.dex_fee_amount,
            dex_fee_burn: repr.dex_fee_burn,
        };

        Ok((RestoredMachine::new(machine), current_state))
    }

    /// The lock of CRD ch.52 R6, for a fresh start and a resume alike.
    async fn acquire_reentrancy_lock(&self) -> Result<Self::ReentrancyLock, Self::Error> {
        acquire_v2_swap_lock(&self.ctx, self.uuid).await
    }

    fn spawn_reentrancy_lock_renew(&mut self, guard: Self::ReentrancyLock) {
        self.lock_renewal = Some(spawn_reentrancy_lock_renew(guard, V2_SWAP_LOCK_RENEW_INTERVAL));
    }

    /// The rest of the start sequence of CRD ch.52 R5, after the lock, the record and the renewal: the places of the
    /// maker payment, the swap topic, the inbox pinned to the taker's key, and the active-swap index. Every item is
    /// undone by `clean_up_context` (R59).
    fn init_additional_context(&mut self) {
        // The places of the maker payment in the chain of unconfirmed transactions, without a check of their own: the
        // check at order matching covers the swap (`super::chain_places`). Released in `clean_up_context`.
        super::chain_places::forget_unfinished_swap(&self.ctx, &self.uuid);
        self.maker_coin.reserve_chain_places(*self.uuid.as_bytes(), 1);
        crate::mm2::lp_network::subscribe_to_topic_if_connected(&self.ctx, self.p2p_topic.clone());
        let swap_info = ActiveSwapV2Info {
            uuid: self.uuid,
            maker_coin: self.maker_coin.ticker().into(),
            taker_coin: self.taker_coin.ticker().into(),
            swap_type: SwapV2Type::MakerV2,
        };
        // Safe: `from_ctx` (mm2_core::mm_ctx::from_ctx) memoizes a per-process
        // singleton keyed on `ctx.swaps_ctx`. Every other call site in this
        // codebase (dozens, across lp_swap.rs, swap_v2_rpcs.rs, swap_msg.rs, ...)
        // already treats it as infallible via `.unwrap()`, and the constructor
        // closure has no fallible/panicking step of its own — failure here would
        // require a poisoned `ctx.swaps_ctx` mutex, i.e. an earlier panic while
        // holding that exact lock, which nothing in `from_ctx`'s own closure does.
        // See docs/plans/v2-swap-engine-hardening.md (T10/P2.3) for the full
        // reachability analysis.
        let swap_ctx = super::SwapsContext::from_ctx(&self.ctx).expect("SwapsContext should exist");
        // Safe as well: the machine is built in two ways only. `new_fresh` stores the
        // serialization of an already parsed `secp256k1::PublicKey`, the signer of the
        // connect message. `recreate_machine` takes the key from a record that
        // `get_repr` read, and `get_repr` refuses a record whose `other_p2p_pub`
        // (here `taker_p2p_pub`) is not a valid 33-byte point, with the parse failure
        // of CRD ch.52 R9 (fifth case; §52.10A item 7.6), using the same parser as
        // this line. A malformed key therefore never reaches this `.expect()`.
        let accept_from = secp256k1::PublicKey::from_slice(&self.taker_p2p_pubkey)
            .expect("taker_p2p_pubkey must be a valid 33-byte compressed pubkey");
        swap_ctx.init_v2_msg_store(self.uuid, accept_from);
        swap_ctx.add_active_swap_v2(swap_info);
    }

    /// The inverse of the start sequence of CRD ch.52 R5, run on every end of a run that got past its start (R59):
    /// the swap topic, the inbox, the active-swap index, every reserved amount, every place, and last the renewal of
    /// the swap lock, whose stop releases the lock.
    fn clean_up_context(&mut self) {
        crate::mm2::lp_network::unsubscribe_from_topic(&self.ctx, self.p2p_topic.clone());
        // See the `init_additional_context` comment above — same guarantee applies.
        let swap_ctx = super::SwapsContext::from_ctx(&self.ctx).expect("SwapsContext should exist");
        swap_ctx.remove_v2_msg_store(&self.uuid);
        swap_ctx.remove_active_swap_v2(&self.uuid);

        // Every entry, not just the two the swap trades in: an ERC20 leg files
        // its spend headroom under the platform coin (ch.52 R59).
        super::release_all_v2_locked_amounts(&self.ctx, &self.uuid);
        // Every place of the swap in the chains of unconfirmed transactions.
        self.maker_coin.release_chain_places(self.uuid.as_bytes());
        super::chain_places::release_swap_places(&self.ctx, &self.uuid);
        if let Some(renewal) = self.lock_renewal.take() {
            renewal.abort();
        }
    }

    fn before_store(&mut self, event: &MakerSwapEvent) -> TransitionAnswer<Self::Error> {
        // Asked before `on_event`, so that a transition that is not stored changes nothing of the machine.
        answer_for_transition(
            event.stop_class(),
            self.wallet_send_failure.take(),
            self.ctx.is_stopping(),
        )
    }

    fn on_event(&mut self, event: &MakerSwapEvent) {
        match event {
            MakerSwapEvent::Initialized {
                maker_payment_trade_fee,
                taker_payment_spend_headroom,
                maker_payment_trade_fee_reservable,
                ..
            } => {
                self.maker_payment_trade_fee_reservable =
                    maker_payment_fee_reservable(maker_payment_trade_fee, maker_payment_trade_fee_reservable);
                self.reserve_maker_payment_volume();

                self.taker_payment_spend_headroom = taker_payment_spend_headroom.clone();
                self.reserve_taker_payment_spend_headroom();
            },
            // Both halves of R58's reservation die together: the payment being
            // broadcast is what both the volume and its send fee were held
            // against.
            MakerSwapEvent::MakerPaymentSentFundingSpendGenerated { .. } => self.release_maker_payment_volume(),
            // The taker payment is ours now, so the fee to claim it is no longer
            // owed and its headroom is released (ch.52 R64).
            MakerSwapEvent::TakerPaymentSpent { .. } => self.release_taker_payment_spend_headroom(),
            MakerSwapEvent::WaitingForTakerFunding { .. }
            | MakerSwapEvent::TakerFundingReceived { .. }
            | MakerSwapEvent::MakerPaymentRefundRequired { .. }
            | MakerSwapEvent::MakerPaymentRefunded { .. }
            | MakerSwapEvent::TakerPaymentReceived { .. }
            | MakerSwapEvent::TakerPaymentReceivedPreimageSkipped { .. }
            | MakerSwapEvent::Aborted { .. }
            | MakerSwapEvent::Completed => (),
        }
        // Send a notification to the swap status streamer about a new event.
        self.ctx
            .event_stream_manager
            .send_fn(&mm2_event_stream::StreamerId::SwapStatus, || {
                super::swap_events::SwapStatusEvent::MakerV2 {
                    uuid: self.uuid,
                    event: event.clone(),
                }
            })
            .ok();
    }

    fn on_kickstart_event(&mut self, event: MakerSwapEvent) {
        // The volume entry comes back only where the maker payment is still
        // unsent, but the headroom is owed for as long as the taker payment is
        // unspent — which is every resumable event but the spend itself. This is
        // what the legacy protocol reserves at the same points (ch.51 R54), and
        // the two answers have to agree.
        if !matches!(event, MakerSwapEvent::TakerPaymentSpent { .. }) {
            self.reserve_taker_payment_spend_headroom();
        }

        // `self.maker_payment_trade_fee_reservable` was already recovered from
        // the persisted `Initialized` event during `recreate_machine`, so the
        // volume reservation of R58 does not need to re-extract anything from
        // whichever of the three events below we are actually resuming at.
        match event {
            MakerSwapEvent::Initialized { .. }
            | MakerSwapEvent::WaitingForTakerFunding { .. }
            | MakerSwapEvent::TakerFundingReceived { .. } => self.reserve_maker_payment_volume(),
            MakerSwapEvent::MakerPaymentSentFundingSpendGenerated { .. }
            | MakerSwapEvent::MakerPaymentRefundRequired { .. }
            | MakerSwapEvent::MakerPaymentRefunded { .. }
            | MakerSwapEvent::TakerPaymentReceived { .. }
            | MakerSwapEvent::TakerPaymentReceivedPreimageSkipped { .. }
            | MakerSwapEvent::TakerPaymentSpent { .. }
            | MakerSwapEvent::Aborted { .. }
            | MakerSwapEvent::Completed => (),
        }
    }
}

// InitialState / StorableState -----------------------------------------------

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> InitialState for Initialize<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for Initialized<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;
    fn get_event(&self) -> MakerSwapEvent {
        MakerSwapEvent::Initialized {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            maker_payment_trade_fee: self.maker_payment_trade_fee.clone(),
            taker_payment_spend_trade_fee: self.taker_payment_spend_trade_fee.clone(),
            taker_payment_spend_headroom: self.taker_payment_spend_headroom.clone(),
            maker_payment_trade_fee_reservable: self.maker_payment_trade_fee_reservable.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for WaitingForTakerFunding<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;
    fn get_event(&self) -> MakerSwapEvent {
        MakerSwapEvent::WaitingForTakerFunding {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            negotiation_data: self.negotiation_data.clone(),
            maker_payment_trade_fee: self.maker_payment_trade_fee.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for TakerFundingReceived<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;
    fn get_event(&self) -> MakerSwapEvent {
        MakerSwapEvent::TakerFundingReceived {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            negotiation_data: self.negotiation_data.clone(),
            taker_funding: self.taker_funding.clone(),
            maker_payment_trade_fee: self.maker_payment_trade_fee.clone(),
            taker_funding_arrived_at: self.taker_funding_arrived_at,
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState
    for MakerPaymentSentFundingSpendGenerated<M, T>
{
    type StateMachine = MakerSwapStateMachine<M, T>;
    fn get_event(&self) -> MakerSwapEvent {
        MakerSwapEvent::MakerPaymentSentFundingSpendGenerated {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            negotiation_data: self.negotiation_data.clone(),
            maker_payment: self.maker_payment.clone(),
            taker_funding: self.taker_funding.clone(),
            funding_spend_preimage: self.funding_spend_preimage.clone(),
            taker_funding_premium: self.taker_funding_premium.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for TakerPaymentReceived<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;
    fn get_event(&self) -> MakerSwapEvent {
        MakerSwapEvent::TakerPaymentReceived {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            negotiation_data: self.negotiation_data.clone(),
            maker_payment: self.maker_payment.clone(),
            taker_payment: self.taker_payment.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState
    for TakerPaymentReceivedPreimageSkipped<M, T>
{
    type StateMachine = MakerSwapStateMachine<M, T>;
    fn get_event(&self) -> MakerSwapEvent {
        MakerSwapEvent::TakerPaymentReceivedPreimageSkipped {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            negotiation_data: self.negotiation_data.clone(),
            maker_payment: self.maker_payment.clone(),
            taker_payment: self.taker_payment.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for TakerPaymentSpent<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;
    fn get_event(&self) -> MakerSwapEvent {
        MakerSwapEvent::TakerPaymentSpent {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            maker_payment: self.maker_payment.clone(),
            taker_payment: self.taker_payment.clone(),
            taker_payment_spend: self.taker_payment_spend.clone(),
            negotiation_data: self.negotiation_data.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState
    for MakerPaymentRefundRequired<M, T>
{
    type StateMachine = MakerSwapStateMachine<M, T>;
    fn get_event(&self) -> MakerSwapEvent {
        MakerSwapEvent::MakerPaymentRefundRequired {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            negotiation_data: self.negotiation_data.clone(),
            maker_payment: self.maker_payment.clone(),
            reason: self.reason.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for MakerPaymentRefunded<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;
    fn get_event(&self) -> MakerSwapEvent {
        MakerSwapEvent::MakerPaymentRefunded {
            maker_payment: self.maker_payment.clone(),
            maker_payment_refund: self.maker_payment_refund.clone(),
            reason: self.reason.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for Completed<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;
    fn get_event(&self) -> MakerSwapEvent { MakerSwapEvent::Completed }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for Aborted<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;
    fn get_event(&self) -> MakerSwapEvent {
        MakerSwapEvent::Aborted {
            reason: self.reason.clone(),
        }
    }
}

// State implementations (P6.4 — swap execution logic) ------------------------

// Initialize → Initialized ----------------------------------------------

// Get start blocks, estimate fees, check balance.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for Initialize<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;

    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        // CRD ch.52 R12, R22: each failed read ends in `Aborted` with its own reason, whose text is the read's error.
        let maker_coin_start_block = match sm.maker_coin.current_block().compat().await {
            Ok(b) => b,
            Err(e) => {
                let reason = AbortReason::FailedToGetMakerCoinBlock(e);
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        let taker_coin_start_block = match sm.taker_coin.current_block().compat().await {
            Ok(b) => b,
            Err(e) => {
                let reason = AbortReason::FailedToGetTakerCoinBlock(e);
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        let preimage_value = TradePreimageValue::Exact(sm.maker_volume.to_decimal());
        let maker_payment_trade_fee = match sm
            .maker_coin
            .get_sender_trade_fee(preimage_value, FeeApproxStage::StartSwap)
            .await
        {
            Ok(fee) => fee,
            Err(e) => {
                let reason = AbortReason::FailedToGetMakerPaymentFee(e.into_inner().to_string());
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        let taker_payment_spend_trade_fee = match sm
            .taker_coin
            .get_receiver_trade_fee(FeeApproxStage::StartSwap)
            .compat()
            .await
        {
            Ok(fee) => fee,
            Err(e) => {
                let reason = AbortReason::FailedToGetTakerPaymentSpendFee(e.into_inner().to_string());
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        if let Err(e) = check_balance_for_v2_swap_start(
            &sm.ctx,
            &sm.uuid,
            &sm.maker_coin,
            sm.maker_volume.clone(),
            maker_payment_trade_fee.clone(),
            &sm.taker_coin,
            taker_payment_spend_trade_fee.clone(),
        )
        .await
        {
            let reason = AbortReason::BalanceCheckFailure(e.into_inner().to_string());
            return Self::change_state(Aborted::new(reason), sm).await;
        }

        // Resolved here, where the coin's own descriptor is still available, and
        // stored next to the trade-fee objects as this project's additions.
        let taker_payment_spend_headroom = super::fee_reservable_amount(&taker_payment_spend_trade_fee);
        // Same resolution for our own payment's send fee (ch.52 R58, closing
        // V5): `maker_payment_trade_fee.coin` need not be the maker coin — an
        // ERC20 maker coin bills it to the platform coin — and only the
        // descriptor in hand right now says so.
        let maker_payment_trade_fee_reservable = Some(super::fee_reservable_amount(&maker_payment_trade_fee));

        info!("Maker swap {} has successfully started", id_for_log(&sm.uuid));
        Self::change_state(
            Initialized::new(
                maker_coin_start_block,
                taker_coin_start_block,
                // CRD ch.52 §52.10A item 4: the coin's trade-fee answer, unchanged.
                maker_payment_trade_fee.into(),
                taker_payment_spend_trade_fee.into(),
                taker_payment_spend_headroom,
                maker_payment_trade_fee_reservable,
            ),
            sm,
        )
        .await
    }
}

// Initialized → WaitingForTakerFunding ----------------------------------

// Exchange negotiation data via P2P, validate taker's parameters.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for Initialized<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;

    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        let unique_data = sm.unique_data();
        let maker_coin_htlc_pub = match sm.maker_coin.try_derive_htlc_pubkey_v2_bytes(&unique_data) {
            Ok(pubkey) => pubkey,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to derive maker-coin V2 HTLC pubkey: {}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        let taker_coin_htlc_pub = match sm.taker_coin.try_derive_htlc_pubkey_v2_bytes(&unique_data) {
            Ok(pubkey) => pubkey,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to derive taker-coin V2 HTLC pubkey: {}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        let taker_coin_address = match sm.taker_coin.try_my_addr().await {
            Ok(address) => format!("{}", address),
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to select taker-coin V2 address: {}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        let negotiation_msg = SwapMessage {
            inner: Some(swap_message::Inner::MakerNegotiation(MakerNegotiation {
                started_at: sm.started_at,
                payment_locktime: sm.maker_payment_locktime(),
                secret_hash: sm.secret_hash().to_vec(),
                maker_coin_htlc_pub: maker_coin_htlc_pub.to_vec(),
                taker_coin_htlc_pub: taker_coin_htlc_pub.to_vec(),
                maker_coin_swap_contract: sm.maker_coin.swap_contract_address().map(|b| b.0),
                taker_coin_swap_contract: sm.taker_coin.swap_contract_address().map(|b| b.0),
                taker_coin_address: taker_coin_address.clone(),
            })),
            swap_uuid: sm.uuid.as_bytes().to_vec(),
        };

        let _abort_handle = super::broadcast_swap_v2_msg_every(
            sm.ctx.clone(),
            sm.p2p_topic.clone(),
            negotiation_msg,
            super::NEGOTIATE_SEND_INTERVAL,
            sm.p2p_keypair,
        );

        let taker_negotiation = match super::recv_swap_v2_msg(
            sm.ctx.clone(),
            |store| store.taker_negotiation.take(),
            &sm.uuid,
            NEGOTIATION_TIMEOUT_SEC,
        )
        .await
        {
            Ok(msg) => msg,
            Err(e) => {
                let reason = AbortReason::NegotiationTimeout;
                warn!(
                    "Swap {}: failed to receive taker negotiation: {}",
                    id_for_log(&sm.uuid),
                    e
                );
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        let taker_data = match taker_negotiation.action {
            Some(taker_negotiation::Action::Continue(data)) => data,
            Some(taker_negotiation::Action::Abort(abort)) => {
                return Self::change_state(Aborted::new(AbortReason::TakerAborted(abort.reason)), sm).await;
            },
            None => {
                let reason = AbortReason::NegotiationFailed("Empty taker negotiation action".into());
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        // Validate started_at difference.
        let started_at_diff = sm.started_at.abs_diff(taker_data.started_at);
        if started_at_diff > MAX_STARTED_AT_DIFF {
            let reason = AbortReason::NegotiationFailed(format!(
                "started_at difference too large: {} > {}",
                started_at_diff, MAX_STARTED_AT_DIFF
            ));
            return Self::change_state(Aborted::new(reason), sm).await;
        }

        // Validate taker's locktimes.
        let expected_payment_locktime = taker_data.started_at + sm.lock_duration;
        if taker_data.payment_locktime != expected_payment_locktime {
            let reason = AbortReason::NegotiationFailed(format!(
                "Unexpected taker payment locktime: got {}, expected {}",
                taker_data.payment_locktime, expected_payment_locktime
            ));
            return Self::change_state(Aborted::new(reason), sm).await;
        }
        let expected_funding_locktime = taker_data.started_at + 3 * sm.lock_duration;
        if taker_data.funding_locktime != expected_funding_locktime {
            let reason = AbortReason::NegotiationFailed(format!(
                "Unexpected taker funding locktime: got {}, expected {}",
                taker_data.funding_locktime, expected_funding_locktime
            ));
            return Self::change_state(Aborted::new(reason), sm).await;
        }

        // Parse taker's HTLC pubkeys (validates they're well-formed).
        if sm.taker_coin.parse_pubkey(&taker_data.taker_coin_htlc_pub).is_err() {
            let reason = AbortReason::NegotiationFailed("Invalid taker coin HTLC pubkey".into());
            return Self::change_state(Aborted::new(reason), sm).await;
        }
        if sm.maker_coin.parse_pubkey(&taker_data.maker_coin_htlc_pub).is_err() {
            let reason = AbortReason::NegotiationFailed("Invalid taker's maker-coin HTLC pubkey".into());
            return Self::change_state(Aborted::new(reason), sm).await;
        }

        let negotiation_data = StoredMakerNegotiationData {
            taker_secret_hash: taker_data.taker_secret_hash.into(),
            taker_coin_htlc_pub: taker_data.taker_coin_htlc_pub.into(),
            maker_coin_htlc_pub: taker_data.maker_coin_htlc_pub.into(),
            taker_coin_swap_contract: taker_data.taker_coin_swap_contract.map(Into::into),
            maker_coin_swap_contract: taker_data.maker_coin_swap_contract.map(Into::into),
            taker_payment_locktime: taker_data.payment_locktime,
            taker_funding_locktime: taker_data.funding_locktime,
            taker_coin_maker_address: Some(taker_coin_address),
        };

        Self::change_state(
            WaitingForTakerFunding::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                negotiation_data,
                self.maker_payment_trade_fee.clone(),
            ),
            sm,
        )
        .await
    }
}

// WaitingForTakerFunding → TakerFundingReceived -------------------------

// Confirm negotiation to taker, receive funding tx.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for WaitingForTakerFunding<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;

    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        let negotiated_msg = SwapMessage {
            inner: Some(swap_message::Inner::MakerNegotiated(MakerNegotiated {
                negotiated: true,
                reason: None,
            })),
            swap_uuid: sm.uuid.as_bytes().to_vec(),
        };
        let _abort_handle = super::broadcast_swap_v2_msg_every(
            sm.ctx.clone(),
            sm.p2p_topic.clone(),
            negotiated_msg,
            super::NEGOTIATE_SEND_INTERVAL,
            sm.p2p_keypair,
        );

        let funding_info = match super::recv_swap_v2_msg(
            sm.ctx.clone(),
            |store| store.taker_funding.take(),
            &sm.uuid,
            NEGOTIATION_TIMEOUT_SEC,
        )
        .await
        {
            Ok(msg) => msg,
            Err(e) => {
                let reason = AbortReason::NegotiationFailed(format!("Did not receive taker funding info: {}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        // The time the maker payment window and the reads of the minimum fee of the funding spend count from.
        let taker_funding_arrived_at = now_ms() / 1000;

        // Parse the funding tx to verify it's well-formed.
        let taker_funding = match sm.taker_coin.parse_tx(&funding_info.tx_bytes) {
            Ok(tx) => tx,
            Err(_) => {
                let reason = AbortReason::FailedToValidateTx("Failed to parse taker funding transaction".into());
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        Self::change_state(
            TakerFundingReceived::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                self.negotiation_data.clone(),
                // CRD ch.52 §52.10A item 4: the bytes and the identifier.
                StoredTx::from_tx(&taker_funding),
                self.maker_payment_trade_fee.clone(),
                Some(taker_funding_arrived_at),
            ),
            sm,
        )
        .await
    }
}

// TakerFundingReceived → MakerPaymentSentFundingSpendGenerated ----------

// Validate taker funding, generate funding-spend preimage, send maker payment.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for TakerFundingReceived<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;

    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        // CRD ch.52 R4 and R8: a coin that saves first (only standard UTXO coins; other coins keep the plain send)
        // signs the maker payment once. The saved bytes are read before anything else of the state. A payment saved
        // by an earlier run is broadcast again as it is, with the preimage saved with it; the steps below ran before
        // that save and are not run again.
        let saved = match swap_v2_signed_store::saved_maker_payment(&sm.ctx, &sm.uuid).await {
            Ok(saved) => saved,
            Err(e) => {
                warn!("Maker swap {}: {}", id_for_log(&sm.uuid), e);
                sm.wallet_send_failure = Some(WalletSendFailure::SavedSendsNotRead);
                let reason = AbortReason::InternalError(e);
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        if let Some(saved) = saved {
            let maker_coin = &sm.maker_coin;
            let hash_of = |bytes: &[u8]| maker_coin.parse_tx(bytes).ok().map(|tx| hex::encode(tx.tx_hash().0));
            info!(
                "Maker swap {}: the saved maker payment tx {} is sent again",
                id_for_log(&sm.uuid),
                hash_text(&saved.tx_bytes, &hash_of)
            );
            let sent = swap_v2_signed_store::send_saved_again(
                saved.tx_bytes,
                |bytes| async move { maker_coin.broadcast_saved_maker_payment_v2(&bytes).await },
                hash_of,
            )
            .await;
            // The premium of the funding, for the status, once the saved payment was sent again: best effort, offline,
            // and `None` when it cannot be computed; it never stops the state.
            let taker_funding_premium = self.resent_funding_premium(sm);
            return self
                .after_maker_payment_send(sent, saved.funding_spend_preimage, taker_funding_premium, sm)
                .await;
        }

        // A record without the arrival time of the taker funding information (written before it was kept) cannot pass
        // the send window before the payment: it ends here, with the window's reason, before anything is read.
        if let Err(reason) = funding_arrival_recorded(self.taker_funding_arrived_at) {
            warn!(
                "Maker swap {}: the taker funding is not checked, its arrival time is not recorded",
                id_for_log(&sm.uuid)
            );
            return Self::change_state(Aborted::new(reason), sm).await;
        }

        let unique_data = sm.unique_data();

        // Step 1: Parse the funding tx.
        let taker_funding = match sm.taker_coin.parse_tx(&self.taker_funding.tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::FailedToValidateTx(format!("Failed to parse taker funding: {:?}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        // Step 2: Offline semantic validation of taker funding.
        let taker_htlc_pub = match sm.taker_coin.parse_pubkey(&self.negotiation_data.taker_coin_htlc_pub) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse taker HTLC pub: {:?}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        let net_config = match mm2_net_config::net_config_for(sm.ctx.netid()) {
            Some(cfg) => cfg,
            None => {
                let reason = AbortReason::InternalError(format!("No net config for netid {}", sm.ctx.netid()));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        let dex_fee = super::compute_dex_fee_v2_with_taker_pubkey_from_coin(
            net_config,
            &sm.taker_coin,
            sm.maker_coin.ticker(),
            &sm.taker_volume,
            &self.negotiation_data.taker_coin_htlc_pub,
        );
        // The least premium the funding must hold: the maker's minimum fee of the funding spend, read again while the
        // read cannot be made, for at most `FUNDING_MIN_FEE_READ_WINDOW_SECS` after the funding arrived.
        let taker_coin = &sm.taker_coin;
        let funding_spend_min_fee = match read_funding_spend_min_fee(
            &sm.uuid,
            sm.taker_coin.ticker(),
            self.taker_funding_arrived_at,
            |skip: Vec<String>| async move { taker_coin.funding_spend_min_fee_v2(&skip).await },
            || now_ms() / 1000,
            Timer::sleep,
        )
        .await
        {
            Ok(fee) => fee,
            Err(end) => {
                let reason = AbortReason::FailedToValidateTx(format!("Taker funding validation failed: {}", end));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        let validation_args = ValidateTakerFundingArgs {
            funding_tx: &taker_funding,
            payment_time_lock: self.negotiation_data.taker_payment_locktime,
            funding_time_lock: self.negotiation_data.taker_funding_locktime,
            taker_secret_hash: &self.negotiation_data.taker_secret_hash,
            maker_secret_hash: &sm.secret_hash(),
            taker_pub: &taker_htlc_pub,
            dex_fee: &dex_fee,
            premium_amount: sm.taker_premium.to_decimal(),
            trading_amount: sm.taker_volume.to_decimal(),
            funding_spend_min_fee,
            swap_unique_data: &unique_data,
        };
        if let Err(e) = sm.taker_coin.validate_taker_funding(validation_args).await {
            let reason = AbortReason::FailedToValidateTx(format!("Taker funding validation failed: {}", e));
            return Self::change_state(Aborted::new(reason), sm).await;
        }
        // The premium the validated funding holds above the exact taker payment, for the status; nothing is read from
        // the network, and `None` where the coin shows none.
        let taker_funding_premium = sm
            .taker_coin
            .taker_funding_premium_v2(&taker_funding, &dex_fee, &sm.taker_volume.to_decimal())
            .map(MmNumber::from);

        // Step 3: The propagation gate (CRD ch.52 R17 step 2, R20): by default the taker funding must be seen on
        // the network, with one rebroadcast; the stricter policy waits for its confirmation instead. Nothing of the
        // maker's is sent before it passes.
        if sm.require_taker_funding_confirm {
            if let Err(e) = sm
                .taker_coin
                .wait_for_confirmations(
                    &taker_funding.tx_hex(),
                    confirmation_gate_confs(sm.conf_settings.taker_coin_confs),
                    sm.conf_settings.taker_coin_nota,
                    sm.maker_payment_locktime(),
                    10,
                )
                .compat()
                .await
            {
                let reason = AbortReason::ConfirmationTimeout(format!("Taker funding not confirmed in time: {}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            }
        } else if let TxVisibility::NotVisible { .. } =
            tx_visibility_gate(&sm.taker_coin, &sm.uuid, &taker_funding, now_ms, Timer::sleep).await
        {
            let (ticker, window) = (sm.taker_coin.ticker(), SWAP_TX_VISIBILITY_GRACE_SECS);
            warn!(
                "Maker swap {}: taker funding not seen on {ticker} in {window}s",
                id_for_log(&sm.uuid)
            );
            let reason = AbortReason::ConfirmationTimeout(format!("Taker funding not seen on {ticker} in {window}s"));
            return Self::change_state(Aborted::new(reason), sm).await;
        }

        // Step 4: Generate funding-spend preimage.
        let maker_taker_coin_pub = match sm.taker_coin.try_derive_htlc_pubkey_v2(&unique_data) {
            Ok(pubkey) => pubkey,
            Err(e) => {
                let reason =
                    AbortReason::InternalError(format!("Failed to derive maker taker-coin V2 HTLC pubkey: {}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        let gen_args = coins::GenTakerFundingSpendArgs {
            funding_tx: &taker_funding,
            maker_pub: &maker_taker_coin_pub,
            taker_pub: &taker_htlc_pub,
            funding_time_lock: self.negotiation_data.taker_funding_locktime,
            taker_secret_hash: &self.negotiation_data.taker_secret_hash,
            taker_payment_time_lock: self.negotiation_data.taker_payment_locktime,
            maker_secret_hash: &sm.secret_hash(),
            dex_fee: &dex_fee,
            trading_amount: sm.taker_volume.to_decimal(),
        };
        let preimage_result = match sm
            .taker_coin
            .gen_taker_funding_spend_preimage(&gen_args, &unique_data)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to generate funding spend preimage: {}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        // Step 5: Send maker payment.
        let maker_coin_taker_pub = match sm.maker_coin.parse_pubkey(&self.negotiation_data.maker_coin_htlc_pub) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse taker's maker-coin pub: {:?}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        let maker_secret_hash = sm.secret_hash();
        let send_args = || SendMakerPaymentArgs {
            time_lock: sm.maker_payment_locktime(),
            maker_secret_hash: &maker_secret_hash,
            taker_secret_hash: &self.negotiation_data.taker_secret_hash,
            taker_pub: &maker_coin_taker_pub,
            amount: sm.maker_volume.to_decimal(),
            swap_unique_data: &unique_data,
        };
        let stored_preimage = StoredTxPreimage {
            preimage: preimage_result.preimage.to_bytes().into(),
            signature: preimage_result.signature.to_bytes().into(),
        };
        // The last check before the maker payment is signed and sent: the taker waits for it for 180 s after it sent the
        // funding information, so the maker sends only within `MAKER_PAYMENT_SEND_WINDOW_SECS` after it arrived.
        if let Err(reason) = maker_payment_send_window(self.taker_funding_arrived_at, now_ms() / 1000) {
            warn!(
                "Maker swap {}: the maker payment is not sent, its send window has passed",
                id_for_log(&sm.uuid)
            );
            return Self::change_state(Aborted::new(reason), sm).await;
        }
        // The save writes the preimage with the payment, in one write before the broadcast.
        let save = swap_v2_signed_store::maker_payment_save(&sm.ctx, sm.uuid, stored_preimage.clone());
        let maker_coin = &sm.maker_coin;
        let hash_of = |bytes: &[u8]| maker_coin.parse_tx(bytes).ok().map(|tx| hex::encode(tx.tx_hash().0));
        let sent = swap_v2_signed_store::first_send(
            save,
            |save| maker_coin.send_maker_payment_v2_saved_first(send_args(), save),
            || maker_coin.send_maker_payment_v2(send_args()),
            hash_of,
        )
        .await;
        self.after_maker_payment_send(sent, stored_preimage, taker_funding_premium, sm)
            .await
    }
}

/// Why the maker's read of its minimum fee of the funding spend ended without a value. The text names no server and
/// no error; the reads' errors went to the debug log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MinFeeReadEnd {
    /// The read could not be made until `FUNDING_MIN_FEE_READ_WINDOW_SECS` after the funding arrived.
    NotReadyInTime,
    /// The node, or every server of the coin, answered with an error or with an answer that does not parse.
    Refused,
}

impl std::fmt::Display for MinFeeReadEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MinFeeReadEnd::NotReadyInTime => write!(
                f,
                "the minimum fee of the funding spend could not be read (the read could not be made in time)"
            ),
            MinFeeReadEnd::Refused => write!(
                f,
                "the minimum fee of the funding spend could not be read (no server gave a usable answer)"
            ),
        }
    }
}

/// The maker's minimum fee of the funding spend, read by `read` with the list of the Electrum servers that gave an
/// error or an unreadable answer, on the model of `retry_while_undetermined`. A read that could not be made is made
/// again every `FUNDING_MIN_FEE_READ_INTERVAL_SECS` until `FUNDING_MIN_FEE_READ_WINDOW_SECS` after `arrived_at`, the
/// arrival of the taker funding information; the first wait is logged at WARN, the later ones at DEBUG, in fixed texts.
/// A server's bad answer moves the read to another server at once, within the same window; a refusal ends it at once.
/// With no arrival time (a record written before it was kept) the read is made once.
pub(super) async fn read_funding_spend_min_fee<R, RFut, Sleep, SleepFut>(
    swap_uuid: &Uuid,
    ticker: &str,
    arrived_at: Option<u64>,
    mut read: R,
    now_secs: impl Fn() -> u64,
    mut sleep: Sleep,
) -> Result<BigDecimal, MinFeeReadEnd>
where
    R: FnMut(Vec<String>) -> RFut,
    RFut: std::future::Future<Output = Result<BigDecimal, coins::FundingSpendMinFeeError>>,
    Sleep: FnMut(f64) -> SleepFut,
    SleepFut: std::future::Future<Output = ()>,
{
    let deadline = match arrived_at {
        Some(arrived_at) => arrived_at.saturating_add(FUNDING_MIN_FEE_READ_WINDOW_SECS),
        None => now_secs(),
    };
    let mut skip = Vec::new();
    let mut log = WaitLog::new();
    loop {
        let reason = match read(skip.clone()).await {
            Ok(fee) => return Ok(fee),
            Err(coins::FundingSpendMinFeeError::Refused(reason)) => {
                debug!("Maker swap {}: {}", id_for_log(swap_uuid), reason);
                return Err(MinFeeReadEnd::Refused);
            },
            Err(coins::FundingSpendMinFeeError::BadAnswer { server, reason }) => {
                debug!("Maker swap {}: {}", id_for_log(swap_uuid), reason);
                if now_secs() >= deadline {
                    return Err(MinFeeReadEnd::Refused);
                }
                skip.push(server);
                continue;
            },
            Err(coins::FundingSpendMinFeeError::NotReady(reason)) => reason,
        };
        let now = now_secs();
        if now >= deadline {
            debug!("Maker swap {}: {}", id_for_log(swap_uuid), reason);
            return Err(MinFeeReadEnd::NotReadyInTime);
        }
        log.note(swap_uuid, ticker, Read::FundingSpendMinFee, &reason);
        sleep(FUNDING_MIN_FEE_READ_INTERVAL_SECS.min((deadline - now) as f64)).await;
    }
}

/// The guard before the maker payment is signed and sent: `Ok` while no more than `MAKER_PAYMENT_SEND_WINDOW_SECS`
/// have passed at `now_secs` since `arrived_at`, the arrival of the taker funding information. An unknown arrival
/// time (a record written before it was kept) does not send either.
///
/// # Errors
///
/// [`AbortReason::MakerPaymentSendWindowPassed`] with a fixed text.
pub(super) fn maker_payment_send_window(arrived_at: Option<u64>, now_secs: u64) -> Result<(), AbortReason> {
    match arrived_at {
        Some(arrived_at) if now_secs.saturating_sub(arrived_at) <= MAKER_PAYMENT_SEND_WINDOW_SECS => Ok(()),
        Some(_) => Err(AbortReason::MakerPaymentSendWindowPassed(format!(
            "more than {MAKER_PAYMENT_SEND_WINDOW_SECS} s passed since the taker funding arrived"
        ))),
        None => Err(arrival_time_not_recorded()),
    }
}

/// The check at the start of a first send of the maker payment, before the read of the minimum fee and the funding
/// check: `Ok` when `arrived_at`, the arrival time of the taker funding information, is recorded. A record without it
/// would not pass [`maker_payment_send_window`] either, and is refused with the same reason.
///
/// # Errors
///
/// [`AbortReason::MakerPaymentSendWindowPassed`] with the fixed text [`maker_payment_send_window`] gives an arrival
/// time that is not recorded.
pub(super) fn funding_arrival_recorded(arrived_at: Option<u64>) -> Result<(), AbortReason> {
    match arrived_at {
        Some(_) => Ok(()),
        None => Err(arrival_time_not_recorded()),
    }
}

/// The one reason of a taker funding whose arrival time is not recorded, for [`maker_payment_send_window`] and
/// [`funding_arrival_recorded`].
fn arrival_time_not_recorded() -> AbortReason {
    AbortReason::MakerPaymentSendWindowPassed("the arrival time of the taker funding is not recorded".to_owned())
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerFundingReceived<M, T> {
    /// The end of the state after the send of the maker payment, first or again: the next state with the payment,
    /// `funding_spend_preimage` and `taker_funding_premium` (the premium the validated funding holds, for the status),
    /// or `Aborted` with the reason of today's failed send.
    async fn after_maker_payment_send(
        &self,
        sent: swap_v2_signed_store::SendEnd<M::Tx>,
        funding_spend_preimage: StoredTxPreimage,
        taker_funding_premium: Option<MmNumber>,
        sm: &mut MakerSwapStateMachine<M, T>,
    ) -> StateResult<MakerSwapStateMachine<M, T>> {
        let maker_payment = match sent {
            swap_v2_signed_store::SendEnd::Sent(tx) => tx,
            swap_v2_signed_store::SendEnd::Failed { text, failure } => {
                sm.wallet_send_failure = Some(failure);
                let reason = AbortReason::FailedToSendTx(format!("Maker payment send failed: {text}"));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        info!(
            "Sent maker payment {} tx {:?} during swap {}",
            sm.maker_coin.ticker(),
            maker_payment.tx_hash(),
            id_for_log(&sm.uuid)
        );
        Self::change_state(
            MakerPaymentSentFundingSpendGenerated::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                self.negotiation_data.clone(),
                StoredTx::from_tx(&maker_payment),
                self.taker_funding.clone(),
                funding_spend_preimage,
                taker_funding_premium,
            ),
            sm,
        )
        .await
    }

    /// The premium of the funding of this state for the event after a saved maker payment was sent again: the run that
    /// saved the payment validated the funding, and the premium is read from it again with the dex fee of that check.
    /// Nothing is read from the network. Best effort: when the funding does not parse, the network has no
    /// configuration or the coin shows no premium, the answer is `None` with a DEBUG line, and the status of the record
    /// shows its premium column.
    pub(super) fn resent_funding_premium(&self, sm: &MakerSwapStateMachine<M, T>) -> Option<MmNumber> {
        let Ok(funding) = sm.taker_coin.parse_tx(&self.taker_funding.tx_hex) else {
            debug!(
                "Maker swap {}: no premium for the status, the saved taker funding does not parse",
                id_for_log(&sm.uuid)
            );
            return None;
        };
        let Some(net_config) = mm2_net_config::net_config_for(sm.ctx.netid()) else {
            debug!(
                "Maker swap {}: no premium for the status, the network has no configuration",
                id_for_log(&sm.uuid)
            );
            return None;
        };
        let dex_fee = super::compute_dex_fee_v2_with_taker_pubkey_from_coin(
            net_config,
            &sm.taker_coin,
            sm.maker_coin.ticker(),
            &sm.taker_volume,
            &self.negotiation_data.taker_coin_htlc_pub,
        );
        let premium = sm
            .taker_coin
            .taker_funding_premium_v2(&funding, &dex_fee, &sm.taker_volume.to_decimal());
        if premium.is_none() {
            debug!(
                "Maker swap {}: no premium for the status, the taker funding shows none",
                id_for_log(&sm.uuid)
            );
        }
        premium.map(MmNumber::from)
    }
}

// MakerPaymentSentFundingSpendGenerated → (polling loop) ----------------

/// Whether a failed search for the funding spend is a node or transport error. The search is repeated after
/// such an error (CRD ch.52 R18); any other error ends the search.
fn funding_spend_search_error_is_transient(err: &SearchForFundingSpendErr) -> bool {
    matches!(err, SearchForFundingSpendErr::Rpc(_))
}

// Broadcast maker payment info, poll for taker funding spend on-chain.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State
    for MakerPaymentSentFundingSpendGenerated<M, T>
{
    type StateMachine = MakerSwapStateMachine<M, T>;

    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        let payment_info_msg = SwapMessage {
            inner: Some(swap_message::Inner::MakerPaymentInfo(MakerPaymentInfo {
                tx_bytes: self.maker_payment.tx_hex.0.clone(),
                next_step_instructions: None,
                funding_preimage_sig: self.funding_spend_preimage.signature.0.clone(),
                funding_preimage_tx: self.funding_spend_preimage.preimage.0.clone(),
            })),
            swap_uuid: sm.uuid.as_bytes().to_vec(),
        };
        let _abort_handle = super::broadcast_swap_v2_msg_every(
            sm.ctx.clone(),
            sm.p2p_topic.clone(),
            payment_info_msg,
            super::TX_INFO_SEND_INTERVAL,
            sm.p2p_keypair,
        );

        let taker_funding = match sm.taker_coin.parse_tx(&self.taker_funding.tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to re-parse taker funding: {:?}", e));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
        };

        let wait_until = sm.started_at + sm.lock_duration * 2 / 3;
        // An undetermined search is never read as "nothing found": it is repeated inside `read`, also past
        // `wait_until`, up to the bound of the wait (CRD ch.51 R100 items 3 and 9).
        let mut undetermined_wait = UndeterminedWait::new(sm.maker_payment_locktime());

        loop {
            let now = now_ms() / 1000;
            if now > wait_until {
                let reason = AbortReason::FundingSpendError("Taker funding not spent in time".into());
                break self.abort_to_maker_payment_refund_required(reason, sm).await;
            }

            let search_end = undetermined_wait
                .read(
                    &sm.uuid,
                    sm.taker_coin.ticker(),
                    CappedRead::FundingSpendSearch,
                    30,
                    || now_ms() / 1000,
                    |_| {
                        sm.taker_coin.search_for_taker_funding_spend(
                            &taker_funding,
                            self.taker_coin_start_block,
                            &self.negotiation_data.taker_secret_hash,
                        )
                    },
                )
                .await;
            let search_result = match search_end {
                ReadEnd::Answer(found) => Ok(found),
                ReadEnd::Failed(e) => Err(e),
                ReadEnd::BoundPassed(e) => {
                    let reason = undetermined_cap_reason(CappedRead::FundingSpendSearch, sm.taker_coin.ticker(), &e);
                    break Self::change_state(Aborted::new(reason), sm).await;
                },
            };

            match search_result {
                // A taker payment that is found only after an undetermined wait and after the deadline is not
                // claimed: the maker's secret stays unused and the maker payment is refunded.
                Ok(Some(FundingTxSpend::TransferredToTakerPayment(_)))
                    if answered_too_late(undetermined_wait.waited(), now_ms() / 1000, wait_until) =>
                {
                    let reason = AbortReason::FundingSpendError("Taker funding not spent in time".into());
                    break self.abort_to_maker_payment_refund_required(reason, sm).await;
                },
                Ok(Some(FundingTxSpend::TransferredToTakerPayment(taker_payment))) => {
                    let taker_payment_bytes = StoredTx::from_tx(&taker_payment);
                    if sm.taker_coin.skip_taker_payment_spend_preimage() {
                        break Self::change_state(
                            TakerPaymentReceivedPreimageSkipped::new(
                                self.maker_coin_start_block,
                                self.taker_coin_start_block,
                                self.negotiation_data.clone(),
                                self.maker_payment.clone(),
                                taker_payment_bytes,
                            ),
                            sm,
                        )
                        .await;
                    } else {
                        break Self::change_state(
                            TakerPaymentReceived::new(
                                self.maker_coin_start_block,
                                self.taker_coin_start_block,
                                self.negotiation_data.clone(),
                                self.maker_payment.clone(),
                                taker_payment_bytes,
                            ),
                            sm,
                        )
                        .await;
                    }
                },
                Ok(Some(FundingTxSpend::RefundedTimelock(_))) => {
                    let reason = AbortReason::FundingSpendError("Taker funding reclaimed via timelock".into());
                    break self.abort_to_maker_payment_refund_required(reason, sm).await;
                },
                Ok(Some(FundingTxSpend::RefundedSecret { secret, .. })) => {
                    // Taker revealed their secret while reclaiming — maker can use it
                    // for a secret-based refund in MakerPaymentRefundRequired.
                    let reason = AbortReason::FundingSpendError(match secret {
                        Some(secret) => format!("Taker funding reclaimed via secret: {}", hex::encode(secret)),
                        None => "Taker funding reclaimed via secret; no push of the spend matches the taker's secret \
                                 hash"
                            .to_owned(),
                    });
                    break self.abort_to_maker_payment_refund_required(reason, sm).await;
                },
                Ok(None) => {
                    Timer::sleep(30.).await;
                },
                Err(e) if funding_spend_search_error_is_transient(&e) => {
                    error!("Transient error in search_for_taker_funding_spend: {}", e);
                    Timer::sleep(30.).await;
                },
                Err(e) => {
                    let reason = AbortReason::FundingSpendError(format!("Irrecoverable search error: {:?}", e));
                    break self.abort_to_maker_payment_refund_required(reason, sm).await;
                },
            }
        }
    }
}

// TakerPaymentReceived → TakerPaymentSpent ------------------------------

/// Waits for the confirmations of the taker payment before the maker claims it (CRD ch.52 R19). An undetermined
/// read is repeated and never leads to the refund state; a confirmation that is read only after such a wait and
/// after the deadline is not acted on (CRD ch.51 R100 items 3 and 9).
async fn await_taker_payment_confirmation<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>(
    sm: &MakerSwapStateMachine<M, T>,
    taker_payment: &[u8],
) -> ConfirmationEnd {
    UndeterminedWait::new(sm.maker_payment_locktime())
        .read_confirmation(
            &sm.uuid,
            sm.taker_coin.ticker(),
            CappedRead::TakerPaymentConfirmation,
            sm.taker_payment_conf_timeout(),
            CONFIRMATION_POLL_SECS,
            || now_ms() / 1000,
            |wait_until| {
                sm.taker_coin
                    .wait_for_confirmations(
                        taker_payment,
                        sm.conf_settings.taker_coin_confs,
                        sm.conf_settings.taker_coin_nota,
                        wait_until,
                        10,
                    )
                    .compat()
            },
        )
        .await
}

// Wait for confirmation, receive + validate preimage, spend taker payment.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for TakerPaymentReceived<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;

    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        let unique_data = sm.unique_data();

        // Step 1: Wait for taker payment confirmations.
        match await_taker_payment_confirmation(sm, &self.taker_payment.tx_hex).await {
            ConfirmationEnd::Confirmed => (),
            ConfirmationEnd::NotConfirmed(e) => {
                let reason = AbortReason::ConfirmationTimeout(format!("Taker payment not confirmed in time: {}", e));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
            ConfirmationEnd::BoundPassed(e) => {
                let reason = undetermined_cap_reason(CappedRead::TakerPaymentConfirmation, sm.taker_coin.ticker(), &e);
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        }

        // Step 2: Receive taker payment spend preimage.
        let preimage_data = match super::recv_swap_v2_msg(
            sm.ctx.clone(),
            |store| store.taker_payment_spend_preimage.take(),
            &sm.uuid,
            NEGOTIATION_TIMEOUT_SEC,
        )
        .await
        {
            Ok(msg) => msg,
            Err(e) => {
                let reason =
                    AbortReason::NegotiationFailed(format!("Did not receive taker payment spend preimage: {}", e));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
        };

        // Step 3: Parse preimage and signature.
        let tx_preimage = match sm.taker_coin.parse_preimage(&preimage_data.tx_preimage) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse taker preimage: {:?}", e));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
        };
        let signature = match sm.taker_coin.parse_signature(&preimage_data.signature) {
            Ok(s) => s,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse taker signature: {:?}", e));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
        };

        let preimage_with_sig = coins::TxPreimageWithSig {
            preimage: tx_preimage,
            signature,
        };

        // Step 4: Parse taker payment and build spend args.
        let taker_payment_tx = match sm.taker_coin.parse_tx(&self.taker_payment.tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to re-parse taker payment: {:?}", e));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
        };

        let taker_coin_maker_pub = match sm.taker_coin.try_derive_htlc_pubkey_v2(&unique_data) {
            Ok(pubkey) => pubkey,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to derive taker-coin V2 HTLC pubkey: {}", e));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
        };
        let taker_coin_maker_addr =
            match maker_taker_coin_address(&sm.taker_coin, &self.negotiation_data, &taker_coin_maker_pub).await {
                Ok(address) => address,
                Err(e) => {
                    let reason = AbortReason::InternalError(format!("Failed to select taker-coin V2 address: {}", e));
                    return self.abort_to_maker_payment_refund_required(reason, sm).await;
                },
            };
        let taker_htlc_pub = match sm.taker_coin.parse_pubkey(&self.negotiation_data.taker_coin_htlc_pub) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse taker HTLC pub: {:?}", e));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
        };

        let net_config = match mm2_net_config::net_config_for(sm.ctx.netid()) {
            Some(cfg) => cfg,
            None => {
                let reason = AbortReason::InternalError(format!("No net config for netid {}", sm.ctx.netid()));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
        };
        let dex_fee = super::compute_dex_fee_v2_with_taker_pubkey_from_coin(
            net_config,
            &sm.taker_coin,
            sm.maker_coin.ticker(),
            &sm.taker_volume,
            &self.negotiation_data.taker_coin_htlc_pub,
        );
        let gen_args = coins::GenTakerPaymentSpendArgs {
            taker_tx: &taker_payment_tx,
            time_lock: self.negotiation_data.taker_payment_locktime,
            maker_secret_hash: &sm.secret_hash(),
            maker_pub: &taker_coin_maker_pub,
            maker_address: &taker_coin_maker_addr,
            taker_pub: &taker_htlc_pub,
            dex_fee: &dex_fee,
            premium_amount: sm.taker_premium.to_decimal(),
            trading_amount: sm.taker_volume.to_decimal(),
            dex_fee_addr_raw_pubkey: net_config.dex_fee_addr_raw_pubkey(),
        };

        // Step 5: Validate the preimage.
        if let Err(e) = sm
            .taker_coin
            .validate_taker_payment_spend_preimage(&gen_args, &preimage_with_sig)
            .await
        {
            let reason = AbortReason::FailedToValidateTx(format!("Taker payment spend preimage invalid: {}", e));
            return self.abort_to_maker_payment_refund_required(reason, sm).await;
        }

        // Step 6: Sign and broadcast the taker payment spend (reveals maker secret).
        let taker_payment_spend = match sm
            .taker_coin
            .sign_and_broadcast_taker_payment_spend(
                Some(&preimage_with_sig),
                &gen_args,
                sm.secret.as_slice(),
                &unique_data,
            )
            .await
        {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::FailedToSendTx(format!("Failed to spend taker payment: {:?}", e));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
        };

        info!(
            "Spent taker payment {} tx {:?} during swap {}",
            sm.taker_coin.ticker(),
            taker_payment_spend.tx_hash(),
            id_for_log(&sm.uuid)
        );

        Self::change_state(
            TakerPaymentSpent::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                self.maker_payment.clone(),
                self.taker_payment.clone(),
                StoredTx::from_tx(&taker_payment_spend),
                self.negotiation_data.clone(),
            ),
            sm,
        )
        .await
    }
}

// TakerPaymentReceivedPreimageSkipped → TakerPaymentSpent ---------------

// Same as TakerPaymentReceived but skips preimage exchange (EVM coins).

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State
    for TakerPaymentReceivedPreimageSkipped<M, T>
{
    type StateMachine = MakerSwapStateMachine<M, T>;

    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        let unique_data = sm.unique_data();
        info!(
            "Skipping taker payment spend preimage validation for {} swap {}",
            sm.taker_coin.ticker(),
            id_for_log(&sm.uuid)
        );

        // Wait for taker payment confirmations.
        match await_taker_payment_confirmation(sm, &self.taker_payment.tx_hex).await {
            ConfirmationEnd::Confirmed => (),
            ConfirmationEnd::NotConfirmed(e) => {
                let reason = AbortReason::ConfirmationTimeout(format!("Taker payment not confirmed in time: {}", e));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
            ConfirmationEnd::BoundPassed(e) => {
                let reason = undetermined_cap_reason(CappedRead::TakerPaymentConfirmation, sm.taker_coin.ticker(), &e);
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        }

        // Parse taker payment and build spend args.
        let taker_payment_tx = match sm.taker_coin.parse_tx(&self.taker_payment.tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to re-parse taker payment: {:?}", e));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
        };

        let taker_coin_maker_pub = match sm.taker_coin.try_derive_htlc_pubkey_v2(&unique_data) {
            Ok(pubkey) => pubkey,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to derive taker-coin V2 HTLC pubkey: {}", e));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
        };
        let taker_coin_maker_addr =
            match maker_taker_coin_address(&sm.taker_coin, &self.negotiation_data, &taker_coin_maker_pub).await {
                Ok(address) => address,
                Err(e) => {
                    let reason = AbortReason::InternalError(format!("Failed to select taker-coin V2 address: {}", e));
                    return self.abort_to_maker_payment_refund_required(reason, sm).await;
                },
            };
        let taker_htlc_pub = match sm.taker_coin.parse_pubkey(&self.negotiation_data.taker_coin_htlc_pub) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse taker pub: {:?}", e));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
        };

        let net_config = match mm2_net_config::net_config_for(sm.ctx.netid()) {
            Some(cfg) => cfg,
            None => {
                let reason = AbortReason::InternalError(format!("No net config for netid {}", sm.ctx.netid()));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
        };
        let dex_fee = super::compute_dex_fee_v2_with_taker_pubkey_from_coin(
            net_config,
            &sm.taker_coin,
            sm.maker_coin.ticker(),
            &sm.taker_volume,
            &self.negotiation_data.taker_coin_htlc_pub,
        );
        let gen_args = coins::GenTakerPaymentSpendArgs {
            taker_tx: &taker_payment_tx,
            time_lock: self.negotiation_data.taker_payment_locktime,
            maker_secret_hash: &sm.secret_hash(),
            maker_pub: &taker_coin_maker_pub,
            maker_address: &taker_coin_maker_addr,
            taker_pub: &taker_htlc_pub,
            dex_fee: &dex_fee,
            premium_amount: sm.taker_premium.to_decimal(),
            trading_amount: sm.taker_volume.to_decimal(),
            dex_fee_addr_raw_pubkey: net_config.dex_fee_addr_raw_pubkey(),
        };

        // Sign and broadcast without preimage (None).
        let taker_payment_spend = match sm
            .taker_coin
            .sign_and_broadcast_taker_payment_spend(None, &gen_args, sm.secret.as_slice(), &[])
            .await
        {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::FailedToSendTx(format!("Failed to spend taker payment: {:?}", e));
                return self.abort_to_maker_payment_refund_required(reason, sm).await;
            },
        };

        info!(
            "Spent taker payment (preimage skipped) {} tx {:?} during swap {}",
            sm.taker_coin.ticker(),
            taker_payment_spend.tx_hash(),
            id_for_log(&sm.uuid)
        );

        Self::change_state(
            TakerPaymentSpent::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                self.maker_payment.clone(),
                self.taker_payment.clone(),
                StoredTx::from_tx(&taker_payment_spend),
                self.negotiation_data.clone(),
            ),
            sm,
        )
        .await
    }
}

// TakerPaymentSpent → Completed -----------------------------------------

// Optionally wait for taker-payment-spend confirmation, then complete.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for TakerPaymentSpent<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;

    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        if sm.require_taker_payment_spend_confirm {
            // The claim of the taker payment is broadcast. Its care ends only when it is confirmed, when the taker's
            // refund of the taker payment is confirmed, or 30 days after the swap's last lock time (plan
            // `claim-care-by-chain-time`, Part A; CRD ch.52 R19).
            let machine: &MakerSwapStateMachine<M, T> = sm;
            let party = MakerOwnClaim {
                sm: machine,
                state: &self,
            };
            let last_lock = machine
                .maker_payment_locktime()
                .max(self.negotiation_data.taker_payment_locktime);
            let care_end = v2_claim_care_end(last_lock, CLAIM_WAIT_PACING.care_limit_secs);
            let claim = self.taker_payment_spend.tx_hex.clone();
            let end = care_for_v2_claim(&party, claim, care_end, CLAIM_WAIT_PACING).await;
            let hash = |claim: &BytesJson| claim_tx_hash(&machine.taker_coin, claim);
            match maker_care_next(end, machine.taker_coin.ticker(), hash) {
                MakerCareNext::Completed => (),
                // The claim is lost: the refund of the maker payment follows, through the refund state, which looks at
                // the taker payment first (CRD ch.52 R21).
                MakerCareNext::RefundMakerPayment(reason) => {
                    let next = MakerPaymentRefundRequired::new(
                        self.maker_coin_start_block,
                        self.taker_coin_start_block,
                        self.negotiation_data.clone(),
                        self.maker_payment.clone(),
                        reason,
                    );
                    return Self::change_state(next, sm).await;
                },
                // The 30 days: the swap ends with its existing failed state; nothing is sent after it.
                MakerCareNext::Aborted(reason) => return Self::change_state(Aborted::new(reason), sm).await,
            }
        }

        Self::change_state(Completed::new(), sm).await
    }
}

/// The hash of the claim `claim` on `coin`, as hex; its bytes as hex when they do not parse.
fn claim_tx_hash<C: MmCoin + TakerCoinSwapOpsV2>(coin: &C, claim: &BytesJson) -> Result<String, String> {
    match coin.parse_tx(claim) {
        Ok(tx) => Ok(hex::encode(tx.tx_hash().0)),
        Err(_) => Err(hex::encode(&claim.0)),
    }
}

/// The maker's care of its claim of the taker payment, on the taker coin (`v2_claim_care.rs`).
struct MakerOwnClaim<'a, M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    sm: &'a MakerSwapStateMachine<M, T>,
    state: &'a TakerPaymentSpent<M, T>,
}

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> V2OwnClaim for MakerOwnClaim<'_, M, T> {
    fn care_uuid(&self) -> &Uuid { &self.sm.uuid }

    fn claimed_ticker(&self) -> &str { self.sm.taker_coin.ticker() }

    fn claim_hash(&self, claim: &BytesJson) -> String { claim_display(claim_tx_hash(&self.sm.taker_coin, claim)) }

    async fn read_claim(&self, claim: &BytesJson, wait_until: u64) -> Result<(), String> {
        let confs = confirmation_gate_confs(self.sm.conf_settings.taker_coin_confs);
        let nota = self.sm.conf_settings.taker_coin_nota;
        self.sm
            .taker_coin
            .wait_for_confirmations(claim, confs, nota, wait_until, super::WAIT_CONFIRM_INTERVAL)
            .compat()
            .await
    }

    /// The look of the refund step at the taker payment ([`look_at_taker_payment`]); a refund it finds is final with
    /// the swap's taker-coin confirmations, at least one.
    async fn look_at_claimed_payment(&self, bound_secs: f64) -> V2ClaimLook {
        let sm = self.sm;
        let taker_payment = match sm.taker_coin.parse_tx(&self.state.taker_payment.tx_hex) {
            Ok(tx) => tx,
            Err(_) => return V2ClaimLook::Undetermined,
        };
        let look = Box::pin(look_at_taker_payment(
            sm,
            &taker_payment,
            self.state.taker_coin_start_block,
        ));
        match look.timeout_secs(bound_secs).await {
            Ok(Ok(None)) => V2ClaimLook::Nothing,
            Ok(Ok(Some((true, claim)))) => V2ClaimLook::Claimed(claim.tx_hex),
            Ok(Ok(Some((false, refund)))) => {
                let confirmations = std::cmp::max(1, sm.conf_settings.taker_coin_confs);
                let until = now_ms() / 1000 + REFUND_LOOK_WINDOW_SECS;
                let read = sm.taker_coin.wait_for_confirmations(
                    &refund.tx_hex,
                    confirmations,
                    false,
                    until,
                    super::WAIT_CONFIRM_INTERVAL,
                );
                V2ClaimLook::Refunded {
                    refund: self.claim_hash(&refund.tx_hex),
                    is_final: read.compat().await.is_ok(),
                }
            },
            Ok(Err(_)) | Err(_) => V2ClaimLook::Undetermined,
        }
    }

    async fn counterparty_can_refund(&self, bound_secs: f64) -> bool {
        let sm = self.sm;
        let secret_hash = sm.secret_hash();
        let gate = sm.taker_coin.can_refund_htlc_of_payment(
            &self.state.taker_payment.tx_hex,
            &secret_hash,
            self.state.negotiation_data.taker_payment_locktime,
        );
        matches!(gate.timeout_secs(bound_secs).await, Ok(Ok(CanRefundHtlc::CanRefundNow)))
    }

    async fn broadcast_claim(&self, claim: &BytesJson) -> Result<String, String> {
        self.sm.taker_coin.send_raw_tx_bytes(claim).compat().await
    }

    async fn send_failed_claim_again(&self) -> Result<BytesJson, String> {
        send_claim_of_taker_payment_again(self.sm, &self.state.taker_payment.tx_hex, &self.state.negotiation_data).await
    }
}

// MakerPaymentRefundRequired → MakerPaymentRefunded / Aborted -----------

// Wait for refund readiness, then refund via timelock (or secret if available).

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for MakerPaymentRefundRequired<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;

    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        warn!(
            "Swap {} entering maker payment refund; reason: {}",
            id_for_log(&sm.uuid),
            self.reason
        );

        // The look before the refund reads the taker payment from the swap's saved events (CRD ch.51 R82).
        let claim_step = match sm.storage.get_repr(sm.uuid).await {
            Ok(repr) => claim_step_from_history(&repr.events),
            Err(_) => ClaimStep::Unknown,
        };

        // Neither the gate nor the look is ever read as "refundable" while it gives no answer the step may act
        // on: the attempt is repeated up to the bound of the wait (CRD ch.51 R100 items 3 and 9).
        let mut undetermined_wait = UndeterminedWait::new(sm.maker_payment_locktime());
        // The scope of the attempts, and the one more attempt on one host's answer at the bound of the wait (CRD
        // ch.52, the status note of 2026-12-22 after R34, items 1, 3 and 5): the gate only, the look at the taker
        // payment stays strict.
        let mut one_host = OneHostTry::new();
        loop {
            let attempt = within(one_host.scope_for_read(), self.refund_attempt(sm, &claim_step));
            // Only a plain unanswered read may start the one more attempt at the bound; saved events without the
            // look's inputs end the step as before.
            let mut plain_unanswered = false;
            let (read, text, history_lacks_inputs) = match attempt.await {
                MakerRefundAttempt::Refunded(refund_tx) => {
                    let ticker = sm.maker_coin.ticker();
                    let sent = refund_sent_on_one_host(&sm.ctx, &sm.uuid, ticker, &mut one_host, &refund_tx).await;
                    if let Some(text) = sent {
                        return Self::change_state(Aborted::new(AbortReason::InternalError(text)), sm).await;
                    }
                    log_refund_step(
                        &sm.uuid,
                        &format!(
                            "refunded maker payment {} tx {:?}",
                            sm.maker_coin.ticker(),
                            refund_tx.tx_hash()
                        ),
                    );
                    let next = MakerPaymentRefunded::new(
                        self.maker_payment.clone(),
                        StoredTx::from_tx(&refund_tx),
                        self.reason.clone(),
                    );
                    return Self::change_state(next, sm).await;
                },
                MakerRefundAttempt::Claimed {
                    taker_payment,
                    taker_payment_spend,
                } => {
                    log_refund_step(
                        &sm.uuid,
                        &format!(
                            "the claim of the {} taker payment is on chain, the maker payment is not refunded",
                            sm.taker_coin.ticker()
                        ),
                    );
                    let next = TakerPaymentSpent::new(
                        self.maker_coin_start_block,
                        self.taker_coin_start_block,
                        self.maker_payment.clone(),
                        taker_payment,
                        taker_payment_spend,
                        self.negotiation_data.clone(),
                    );
                    return Self::change_state(next, sm).await;
                },
                MakerRefundAttempt::Wait(secs) => {
                    info!(
                        "Swap {} waiting {} seconds until refund is possible",
                        id_for_log(&sm.uuid),
                        secs
                    );
                    Timer::sleep(secs as f64).await;
                    continue;
                },
                MakerRefundAttempt::GateFailed(e) => {
                    error!(
                        "Swap {} can_refund_htlc error: {}, retrying in 30s",
                        id_for_log(&sm.uuid),
                        e
                    );
                    Timer::sleep(30.).await;
                    continue;
                },
                MakerRefundAttempt::SendFailed(failed) => {
                    let ticker = sm.maker_coin.ticker();
                    refund_send_failed_on_one_host(&sm.ctx, &sm.uuid, ticker, &mut one_host, &failed).await;
                    return Self::change_state(Aborted::new(failed.reason), sm).await;
                },
                MakerRefundAttempt::Unanswered(read, text) => {
                    plain_unanswered = true;
                    (read, text, false)
                },
                MakerRefundAttempt::HistoryLacksInputs => {
                    (CappedRead::MakerRefundLook, HISTORY_LACKS_INPUTS.to_owned(), true)
                },
            };
            let ticker = match read {
                CappedRead::MakerRefundGate => sm.maker_coin.ticker(),
                _ => sm.taker_coin.ticker(),
            };
            let lock = sm.maker_payment_locktime();
            if waited_on_single_not_yet(&sm.ctx, &mut one_host, read, &sm.uuid, ticker, lock).await {
                continue;
            }
            let bound = wait_after_unanswered(
                &mut undetermined_wait,
                &sm.uuid,
                ticker,
                read,
                &text,
                history_lacks_inputs,
            )
            .await;
            if let Some(reason) = bound {
                if one_more_attempt_at_bound(&mut one_host, plain_unanswered) {
                    continue;
                }
                return Self::change_state(Aborted::new(reason), sm).await;
            }
        }
    }
}

/// The maker's `maker_address` of [`coins::GenTakerPaymentSpendArgs`], for the check of the taker's spend preimage
/// and for the spend of the taker payment. It is the taker-coin address the maker sent in its negotiation, stored in
/// `negotiation_data`, as `taker_coin` maps it with `maker_pub`, the maker's taker-coin public key
/// ([`TakerCoinSwapOpsV2::maker_payout_address_v2`]): the taker maps the same value with the same method, so both
/// sides pay the maker at the same script even when the coin's current address writes another one. A record written
/// before the maker stored that value, or a stored value the coin refuses, gives the coin's current address, as
/// before; neither is an error of the swap.
///
/// # Errors
///
/// The error of `try_my_addr` when the current address is needed and cannot be selected.
pub(super) async fn maker_taker_coin_address<T: TakerCoinSwapOpsV2>(
    taker_coin: &T,
    negotiation_data: &StoredMakerNegotiationData,
    maker_pub: &T::Pubkey,
) -> Result<T::Address, String> {
    if let Some(sent) = &negotiation_data.taker_coin_maker_address {
        match taker_coin.maker_payout_address_v2(sent, maker_pub) {
            Ok(address) => return Ok(address),
            Err(_) => {
                debug!("The taker coin refuses the stored taker-coin address of the maker; its current address is used")
            },
        }
    }
    taker_coin.try_my_addr().await
}

/// Sends the maker's claim of the taker payment again, built as the state that claims without a preimage builds
/// it, after the coin reported the claim mined but failed. Only a coin that skips the preimage exchange marks a
/// claim so; for any other coin this answers an error, and the claim is only read again. Errors are for the debug
/// log only.
async fn send_claim_of_taker_payment_again<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>(
    sm: &MakerSwapStateMachine<M, T>,
    taker_payment: &BytesJson,
    negotiation_data: &StoredMakerNegotiationData,
) -> Result<BytesJson, String> {
    if !sm.taker_coin.skip_taker_payment_spend_preimage() {
        return Err("the claim of this coin is not sent again".to_owned());
    }
    let unique_data = sm.unique_data();
    let taker_payment_tx = sm.taker_coin.parse_tx(taker_payment).map_err(|e| format!("{:?}", e))?;
    let taker_coin_maker_pub = sm
        .taker_coin
        .try_derive_htlc_pubkey_v2(&unique_data)
        .map_err(|e| e.to_string())?;
    let taker_coin_maker_addr =
        maker_taker_coin_address(&sm.taker_coin, negotiation_data, &taker_coin_maker_pub).await?;
    let taker_htlc_pub = sm
        .taker_coin
        .parse_pubkey(&negotiation_data.taker_coin_htlc_pub)
        .map_err(|e| format!("{:?}", e))?;
    let net_config = mm2_net_config::net_config_for(sm.ctx.netid()).ok_or("no net config for this netid")?;
    let dex_fee = super::compute_dex_fee_v2_with_taker_pubkey_from_coin(
        net_config,
        &sm.taker_coin,
        sm.maker_coin.ticker(),
        &sm.taker_volume,
        &negotiation_data.taker_coin_htlc_pub,
    );
    let gen_args = coins::GenTakerPaymentSpendArgs {
        taker_tx: &taker_payment_tx,
        time_lock: negotiation_data.taker_payment_locktime,
        maker_secret_hash: &sm.secret_hash(),
        maker_pub: &taker_coin_maker_pub,
        maker_address: &taker_coin_maker_addr,
        taker_pub: &taker_htlc_pub,
        dex_fee: &dex_fee,
        premium_amount: sm.taker_premium.to_decimal(),
        trading_amount: sm.taker_volume.to_decimal(),
        dex_fee_addr_raw_pubkey: net_config.dex_fee_addr_raw_pubkey(),
    };
    let claim = sm
        .taker_coin
        .sign_and_broadcast_taker_payment_spend(None, &gen_args, sm.secret.as_slice(), &[])
        .await
        .map_err(|e| format!("{:?}", e))?;
    Ok(claim.tx_hex().into())
}

/// The refund step a maker swap's manual recovery runs again (CRD ch.51 §51.6D, status note of 2026-11-24): the
/// swap's last event is `Aborted` with the reason variant its refund step ends with at the bound of its reads,
/// right after `MakerPaymentRefundRequired`. Also a swap whose read outside the refund step ended at its bound,
/// judged the same way by the event before `Aborted` and the reason variant
/// (docs/plans/v2-recovery-of-capped-endings.md): after `MakerPaymentSentFundingSpendGenerated` with
/// `FundingSpendError`, and after `TakerPaymentReceived` or `TakerPaymentReceivedAndPreimageValidationSkipped` with
/// `InternalError`. Each of these states reaches `Aborted` with that variant only at the bound of its read, with the
/// maker payment on chain; the refund step repeats every read it rests on. `None` for every other ending.
pub(super) fn recoverable_maker_refund<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>(
    events: &[MakerSwapEvent],
) -> Option<MakerPaymentRefundRequired<M, T>> {
    match events {
        [.., MakerSwapEvent::MakerPaymentSentFundingSpendGenerated {
            maker_coin_start_block,
            taker_coin_start_block,
            negotiation_data,
            maker_payment,
            ..
        }, MakerSwapEvent::Aborted {
            reason: reason @ AbortReason::FundingSpendError(_),
        }]
        | [.., MakerSwapEvent::TakerPaymentReceived {
            maker_coin_start_block,
            taker_coin_start_block,
            negotiation_data,
            maker_payment,
            ..
        }
        | MakerSwapEvent::TakerPaymentReceivedPreimageSkipped {
            maker_coin_start_block,
            taker_coin_start_block,
            negotiation_data,
            maker_payment,
            ..
        }, MakerSwapEvent::Aborted {
            reason: reason @ AbortReason::InternalError(_),
        }] => Some(MakerPaymentRefundRequired::new(
            *maker_coin_start_block,
            *taker_coin_start_block,
            negotiation_data.clone(),
            maker_payment.clone(),
            reason.clone(),
        )),
        [.., MakerSwapEvent::MakerPaymentRefundRequired {
            maker_coin_start_block,
            taker_coin_start_block,
            negotiation_data,
            maker_payment,
            reason,
        }, MakerSwapEvent::Aborted {
            reason: AbortReason::InternalError(_),
        }] => Some(MakerPaymentRefundRequired::new(
            *maker_coin_start_block,
            *taker_coin_start_block,
            negotiation_data.clone(),
            maker_payment.clone(),
            reason.clone(),
        )),
        _ => None,
    }
}

/// `recover_funds_of_swap` for a maker swap of version two. A swap that ended at the bound of its refund step, or at
/// the bound of a read outside it ([`recoverable_maker_refund`]), runs one attempt of the refund step with fresh
/// reads (the gate, and the look at the taker payment when the swap reached the claim step); it refunds only when
/// every read gave an answer the refund may rest on. A swap at the 30-day end of the care of its claim
/// ([`maker_claim_care_limit_state`]) is recovered by [`recover_maker_claim_care_end`] when `claim_care` says so. The
/// answer is the RPC's existing one; a swap with any other ending gets the RPC's existing "not recoverable" answer.
pub(super) async fn recover_maker_swap_v2<M, T>(
    uuid: Uuid,
    repr: MakerSwapDbRepr,
    storage: MakerSwapStorage,
    maker_coin: M,
    taker_coin: T,
    claim_care: ClaimCareRecovery,
    trace: &super::RecoveryStages,
) -> Result<super::RecoveredSwap, String>
where
    M: MmCoin + MakerCoinSwapOpsV2,
    T: MmCoin + TakerCoinSwapOpsV2,
    M::Tx: Into<coins::TransactionEnum>,
    T::Tx: Into<coins::TransactionEnum>,
{
    if let Some(spent) = maker_claim_care_limit_state::<M, T>(&repr.events) {
        return match claim_care {
            ClaimCareRecovery::Recovered => {
                recover_maker_claim_care_end(uuid, repr, storage, maker_coin, taker_coin, spent, trace).await
            },
            ClaimCareRecovery::HeldOut => ERR!("{}", NOT_RECOVERABLE_V2),
        };
    }
    let state: MakerPaymentRefundRequired<M, T> = match recoverable_maker_refund(&repr.events) {
        Some(state) => state,
        None => return ERR!("{}", NOT_RECOVERABLE_V2),
    };
    let claim_step = claim_step_from_history(&repr.events);
    let mut repr = repr;
    repr.events.pop();
    let recreate_ctx = SwapRecreateCtx { maker_coin, taker_coin };
    let sm = match MakerSwapStateMachine::recreate_machine(uuid, storage, repr, recreate_ctx).await {
        Ok((machine, _)) => machine.into_inner(),
        Err(e) => return ERR!("{}", e),
    };
    let attempt = state.refund_attempt(&sm, &claim_step).await;
    maker_refund_answer(&sm, attempt, trace)
}

/// The answer of `recover_funds_of_swap` after one attempt of the maker's refund step.
fn maker_refund_answer<M, T>(
    sm: &MakerSwapStateMachine<M, T>,
    attempt: MakerRefundAttempt<M::Tx>,
    trace: &super::RecoveryStages,
) -> Result<super::RecoveredSwap, String>
where
    M: MmCoin + MakerCoinSwapOpsV2,
    T: MmCoin + TakerCoinSwapOpsV2,
    M::Tx: Into<coins::TransactionEnum>,
{
    match attempt {
        MakerRefundAttempt::Refunded(refund_tx) => Ok(super::RecoveredSwap {
            action: super::RecoveredSwapAction::RefundedMyPayment,
            coin: sm.maker_coin.ticker().to_owned(),
            transaction: refund_tx.into(),
        }),
        MakerRefundAttempt::Claimed { .. } => ERR!(
            "The claim of the taker payment on {} is on the chain; the maker payment on {} belongs to the taker and is \
             not refunded",
            sm.taker_coin.ticker(),
            sm.maker_coin.ticker()
        ),
        MakerRefundAttempt::Wait(secs) => ERR!(
            "Too early to refund the maker payment on {}, wait {} seconds",
            sm.maker_coin.ticker(),
            secs
        ),
        MakerRefundAttempt::GateFailed(e) => ERR!(
            "{}",
            recovery_unanswered_text(sm.maker_coin.ticker(), Read::Gate, &e, "maker payment")
        ),
        MakerRefundAttempt::Unanswered(read, e) => {
            let ticker = match read {
                CappedRead::MakerRefundGate => sm.maker_coin.ticker(),
                _ => sm.taker_coin.ticker(),
            };
            ERR!(
                "{}",
                recovery_unanswered_text(ticker, read.read_kind(), &e, "maker payment")
            )
        },
        MakerRefundAttempt::HistoryLacksInputs => ERR!(
            "{}",
            history_lacks_inputs_reason(CappedRead::MakerRefundLook, sm.taker_coin.ticker())
        ),
        MakerRefundAttempt::SendFailed(failed) => {
            // The refund send failed: a transaction may have reached the network. The entry of the attempt holds the
            // transaction the error kept; the answer keeps only the text of the error.
            failed.note_in(trace, sm.maker_coin.ticker());
            match failed.reason {
                AbortReason::InternalError(reason) => ERR!("{}", reason),
                other => ERR!("{}", other),
            }
        },
    }
}

/// The maker's 30-day end of the care of its claim in the saved events (claim care by chain time, step A2):
/// `TakerPaymentSpent`, then `Aborted` with the text of that end ([`is_own_claim_care_limit_text`]). The state of the
/// care, rebuilt from that event; `None` for every other ending.
pub(super) fn maker_claim_care_limit_state<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>(
    events: &[MakerSwapEvent],
) -> Option<TakerPaymentSpent<M, T>> {
    match events {
        [.., MakerSwapEvent::TakerPaymentSpent {
            maker_coin_start_block,
            taker_coin_start_block,
            maker_payment,
            taker_payment,
            taker_payment_spend,
            negotiation_data,
        }, MakerSwapEvent::Aborted {
            reason: AbortReason::InternalError(text),
        }] if is_own_claim_care_limit_text(text) => Some(TakerPaymentSpent::new(
            *maker_coin_start_block,
            *taker_coin_start_block,
            maker_payment.clone(),
            taker_payment.clone(),
            taker_payment_spend.clone(),
            negotiation_data.clone(),
        )),
        _ => None,
    }
}

/// `recover_funds_of_swap` for a maker swap at the 30-day end of the care of its claim (plan `claim-care-by-chain-time`,
/// decision 18, on the model of CRD ch.51 T62). One strict look at the taker payment
/// ([`recover_claim_at_care_end`]): the claim on chain sends nothing; the taker's confirmed refund runs one attempt
/// of the refund step of the maker payment; a determined "nothing spent it" broadcasts the recorded claim once; any
/// other answer sends nothing.
async fn recover_maker_claim_care_end<M, T>(
    uuid: Uuid,
    repr: MakerSwapDbRepr,
    storage: MakerSwapStorage,
    maker_coin: M,
    taker_coin: T,
    spent: TakerPaymentSpent<M, T>,
    trace: &super::RecoveryStages,
) -> Result<super::RecoveredSwap, String>
where
    M: MmCoin + MakerCoinSwapOpsV2,
    T: MmCoin + TakerCoinSwapOpsV2,
    M::Tx: Into<coins::TransactionEnum>,
    T::Tx: Into<coins::TransactionEnum>,
{
    let claim_step = claim_step_from_history(&repr.events);
    let mut repr = repr;
    repr.events.pop();
    let recreate_ctx = SwapRecreateCtx { maker_coin, taker_coin };
    let sm = match MakerSwapStateMachine::recreate_machine(uuid, storage, repr, recreate_ctx).await {
        Ok((machine, _)) => machine.into_inner(),
        Err(e) => return ERR!("{}", e),
    };
    let ticker = sm.taker_coin.ticker().to_owned();
    let claim = spent.taker_payment_spend.tx_hex.clone();
    let claim_tx = match sm.taker_coin.parse_tx(&claim) {
        Ok(tx) => tx,
        Err(_) => return ERR!("{}", claim_not_parsed_answer("taker payment", &ticker)),
    };
    let party = MakerOwnClaim { sm: &sm, state: &spent };
    match recover_claim_at_care_end(&party, &claim, CLAIM_WAIT_PACING.look_bound_secs).await {
        ClaimRecovery::OnChain { claim } => ERR!("{}", claim_on_chain_answer("taker payment", &ticker, &claim)),
        ClaimRecovery::RefundedFinal { refund } => {
            let reason = maker_v2_claim_lost_reason(&ticker, &refund, &party.claim_hash(&claim));
            let state = MakerPaymentRefundRequired::new(
                spent.maker_coin_start_block,
                spent.taker_coin_start_block,
                spent.negotiation_data.clone(),
                spent.maker_payment.clone(),
                reason,
            );
            let attempt = state.refund_attempt(&sm, &claim_step).await;
            maker_refund_answer(&sm, attempt, trace)
        },
        ClaimRecovery::RefundNotFinal { refund } => ERR!(
            "{}",
            refund_not_final_answer("taker", "taker payment", &ticker, &refund)
        ),
        ClaimRecovery::Broadcast(Ok(_)) => Ok(super::RecoveredSwap {
            action: super::RecoveredSwapAction::SpentOtherPayment,
            coin: ticker,
            transaction: claim_tx.into(),
        }),
        ClaimRecovery::Broadcast(Err(e)) => {
            debug!(
                "Swap {}: the broadcast of the recorded {} claim was not taken: {}",
                id_for_log(&uuid),
                ticker,
                e
            );
            ERR!(
                "{}",
                claim_broadcast_refused_answer("taker payment", &ticker, &party.claim_hash(&claim))
            )
        },
        ClaimRecovery::Unanswered => ERR!("{}", claim_look_unanswered_answer("taker payment", &ticker)),
    }
}

/// What the maker's saved events say about its claim of the taker payment (CRD ch.51 R82).
#[derive(Debug, PartialEq)]
pub(super) enum ClaimStep {
    /// The swap did not reach the claim step: the maker's secret was never sent, and the refund needs no look.
    NotReached,
    /// The swap reached the claim step; the look reads this taker payment.
    Reached { taker_payment: StoredTx },
    /// The saved events hold neither the taker payment nor the maker payment's own event, so the look cannot run.
    Unknown,
}

/// Reads the claim step of a maker swap from its saved events.
pub(super) fn claim_step_from_history(events: &[MakerSwapEvent]) -> ClaimStep {
    let taker_payment = events.iter().rev().find_map(|event| match event {
        MakerSwapEvent::TakerPaymentReceived { taker_payment, .. }
        | MakerSwapEvent::TakerPaymentReceivedPreimageSkipped { taker_payment, .. }
        | MakerSwapEvent::TakerPaymentSpent { taker_payment, .. } => Some(taker_payment.clone()),
        _ => None,
    });
    let maker_paid = events
        .iter()
        .any(|event| matches!(event, MakerSwapEvent::MakerPaymentSentFundingSpendGenerated { .. }));
    match taker_payment {
        Some(taker_payment) if !taker_payment.tx_hex.0.is_empty() => ClaimStep::Reached { taker_payment },
        Some(_) => ClaimStep::Unknown,
        None if maker_paid => ClaimStep::NotReached,
        None => ClaimStep::Unknown,
    }
}

/// What one attempt of the maker's refund step ended with.
pub(super) enum MakerRefundAttempt<Tx> {
    /// The refund was broadcast.
    Refunded(Tx),
    /// The maker's own claim of the taker payment is on chain; nothing is refunded.
    Claimed {
        taker_payment: StoredTx,
        taker_payment_spend: StoredTx,
    },
    /// The refund gate asks to wait this many seconds.
    Wait(u64),
    /// The refund gate failed with an error that is not an undetermined read; it is retried as before.
    GateFailed(String),
    /// A read the refund rests on gave no answer the step may act on (the text is for the log only).
    Unanswered(CappedRead, String),
    /// The look cannot run, because the saved events do not hold the taker payment.
    HistoryLacksInputs,
    /// The send of the refund failed, with the abort reason and the transaction its error kept.
    SendFailed(Box<FailedRefundSend>),
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> MakerPaymentRefundRequired<M, T> {
    /// One attempt of the refund step: the refund gate, then, for a swap that reached the claim step, the look at
    /// the taker payment, and the refund only when both allow it (CRD ch.52 R21; ch.51 R82, §51.6G R100). The
    /// state repeats it; the manual recovery makes it once.
    pub(super) async fn refund_attempt(
        &self,
        sm: &MakerSwapStateMachine<M, T>,
        claim_step: &ClaimStep,
    ) -> MakerRefundAttempt<M::Tx> {
        match sm
            .maker_coin
            .can_refund_htlc(sm.maker_payment_locktime())
            .compat()
            .await
        {
            Ok(CanRefundHtlc::CanRefundNow) => (),
            Ok(CanRefundHtlc::HaveToWait(secs)) => return MakerRefundAttempt::Wait(secs),
            Err(e) if is_undetermined(&e) => return MakerRefundAttempt::Unanswered(CappedRead::MakerRefundGate, e),
            Err(e) => return MakerRefundAttempt::GateFailed(e),
        }

        match claim_step {
            ClaimStep::NotReached => (),
            ClaimStep::Unknown => return MakerRefundAttempt::HistoryLacksInputs,
            ClaimStep::Reached { taker_payment } => {
                let taker_payment_tx = match sm.taker_coin.parse_tx(&taker_payment.tx_hex) {
                    Ok(tx) => tx,
                    Err(_) => return MakerRefundAttempt::HistoryLacksInputs,
                };
                let found = look_at_taker_payment(sm, &taker_payment_tx, self.taker_coin_start_block).await;
                match judge_look(found, true) {
                    Look::RefundGoesOn => (),
                    Look::Claimed(taker_payment_spend) => {
                        return MakerRefundAttempt::Claimed {
                            taker_payment: taker_payment.clone(),
                            taker_payment_spend,
                        }
                    },
                    Look::Unanswered(text) => return MakerRefundAttempt::Unanswered(CappedRead::MakerRefundLook, text),
                }
            },
        }

        let unique_data = sm.unique_data();
        let refund_args = RefundMakerPaymentTimelockArgs {
            payment_tx: &self.maker_payment.tx_hex,
            time_lock: sm.maker_payment_locktime(),
            taker_pub: &self.negotiation_data.maker_coin_htlc_pub,
            tx_type_with_secret_hash: SwapTxTypeWithSecretHash::MakerPaymentV2 {
                maker_secret_hash: &sm.secret_hash(),
                taker_secret_hash: &self.negotiation_data.taker_secret_hash,
            },
            swap_unique_data: &unique_data,
            watcher_reward: false,
            amount: sm.maker_volume.to_decimal(),
        };

        match sm.maker_coin.refund_maker_payment_v2_timelock(refund_args).await {
            Ok(tx) => MakerRefundAttempt::Refunded(tx),
            Err(e) => MakerRefundAttempt::SendFailed(FailedRefundSend::of(&e, |text| {
                AbortReason::InternalError(format!("Maker payment refund failed: {}", text))
            })),
        }
    }
}

/// The maker's look at the taker payment `taker_payment_tx` from `taker_coin_start_block`, in the form
/// [`judge_look`] takes: the refund step and the care of the claim make it (CRD ch.52 R21; plan
/// `claim-care-by-chain-time`, Part A). A found spend is told by its structure: the taker's refund, or a claim that
/// carries the maker's own secret.
async fn look_at_taker_payment<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>(
    sm: &MakerSwapStateMachine<M, T>,
    taker_payment_tx: &T::Tx,
    taker_coin_start_block: u64,
) -> Result<Option<(bool, StoredTx)>, String> {
    let wait_until = now_ms() / 1000 + REFUND_LOOK_WINDOW_SECS;
    // The look reads the counterparty's payment: it stays strict, also inside a relaxing scope (CRD ch.52, the status
    // note of 2026-12-22 after R34, item 3).
    let look = sm
        .taker_coin
        .find_taker_payment_spend_tx(taker_payment_tx, taker_coin_start_block, wait_until);
    match strict(look).await {
        Ok(spend) => {
            let is_refund = sm.taker_coin.is_taker_payment_refund_v2(&spend);
            let extracted = sm.taker_coin.extract_secret_v2(&sm.secret_hash(), &spend).await;
            maker_look_found(is_refund, extracted, sm.secret.as_slice(), StoredTx::from_tx(&spend))
        },
        Err(e) => spend_search_error(&e),
    }
}

// Terminal states -------------------------------------------------------

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> LastState for MakerPaymentRefunded<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> () {
        info!(
            "Swap {} has been finished with maker payment refund; reason: {}",
            id_for_log(&sm.uuid),
            self.reason
        );
    }
}

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> LastState for Completed<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> () {
        info!("Swap {} has been completed successfully", id_for_log(&sm.uuid));
    }
}

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> LastState for Aborted<M, T> {
    type StateMachine = MakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> () {
        warn!("Swap {} was aborted with reason: {}", id_for_log(&sm.uuid), self.reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // `EthCoin` is a compile-time type parameter only; no coin instance is built.
    use coins::eth::EthCoin;

    /// CRD ch.52 R18: a node or transport error repeats the search for the funding spend.
    #[test]
    fn funding_spend_search_repeats_after_a_node_error() {
        let node_error = SearchForFundingSpendErr::Rpc("connection refused".into());
        assert!(funding_spend_search_error_is_transient(&node_error));
    }

    /// CRD ch.52 R18: an error that is not a node error ends the search.
    #[test]
    fn funding_spend_search_ends_on_an_error_that_is_not_a_node_error() {
        for err in [
            SearchForFundingSpendErr::InvalidInputTx("no output".into()),
            SearchForFundingSpendErr::FailedToProcessSpendTx("no input".into()),
            SearchForFundingSpendErr::FromBlockConversionErr("height".into()),
            SearchForFundingSpendErr::Internal("contract not set".into()),
        ] {
            assert!(!funding_spend_search_error_is_transient(&err), "{err}");
        }
    }

    /// Plan `claim-care-by-chain-time`, Part A: the care of the claim of the taker payment ends in `Completed`
    /// (done), in `MakerPaymentRefundRequired` (lost: the taker's refund of the taker payment is confirmed) or in
    /// `Aborted` (30 days after the swap's last lock time). The transition markers are what `change_state` accepts.
    #[test]
    fn taker_payment_spent_ends_done_lost_or_at_the_limit() {
        fn accepts<Next: TransitionFrom<Prev>, Prev>() {}
        accepts::<Completed<EthCoin, EthCoin>, TakerPaymentSpent<EthCoin, EthCoin>>();
        accepts::<Aborted<EthCoin, EthCoin>, TakerPaymentSpent<EthCoin, EthCoin>>();
        accepts::<MakerPaymentRefundRequired<EthCoin, EthCoin>, TakerPaymentSpent<EthCoin, EthCoin>>();

        // The state takes the next state of each end from `maker_care_next`, whose ends `v2_claim_care.rs` tests.
        let whole_file = include_str!("maker_swap_v2.rs");
        let mod_tests_pos = whole_file.find("mod tests {").expect("this test module should exist");
        let source = &whole_file[..mod_tests_pos];
        assert_eq!(source.matches("maker_care_next(end,").count(), 1);
        assert_eq!(source.matches("care_for_v2_claim(").count(), 1);
    }

    /// CRD ch.51 R100 item 9: a state whose read stays undetermined until the bound of its wait ends in `Aborted`,
    /// and it keeps the transitions of its own rule for a determined read.
    #[test]
    fn states_that_wait_on_an_undetermined_read_can_end_in_aborted() {
        fn accepts<Next: TransitionFrom<Prev>, Prev>() {}
        type Abort = Aborted<EthCoin, EthCoin>;
        accepts::<Abort, MakerPaymentSentFundingSpendGenerated<EthCoin, EthCoin>>();
        accepts::<Abort, TakerPaymentReceived<EthCoin, EthCoin>>();
        accepts::<Abort, TakerPaymentReceivedPreimageSkipped<EthCoin, EthCoin>>();
        accepts::<Abort, MakerPaymentRefundRequired<EthCoin, EthCoin>>();

        type Refund = MakerPaymentRefundRequired<EthCoin, EthCoin>;
        accepts::<Refund, MakerPaymentSentFundingSpendGenerated<EthCoin, EthCoin>>();
        accepts::<Refund, TakerPaymentReceived<EthCoin, EthCoin>>();
        accepts::<Refund, TakerPaymentReceivedPreimageSkipped<EthCoin, EthCoin>>();
    }

    /// The search for the funding spend and the refund gate are each read at one place, the one inside the wait
    /// on undetermined reads; both states that wait for the taker payment's confirmation use the same wait.
    #[test]
    fn the_reads_before_a_refund_are_made_at_one_place_each() {
        let whole_file = include_str!("maker_swap_v2.rs");
        let mod_tests_pos = whole_file.find("mod tests {").expect("this test module should exist");
        let source = &whole_file[..mod_tests_pos];
        assert_eq!(source.matches(".search_for_taker_funding_spend(").count(), 1);
        assert_eq!(source.matches(".can_refund_htlc(").count(), 1);
        assert_eq!(source.matches("await_taker_payment_confirmation(sm,").count(), 2);
    }

    /// The look at the taker payment is made at one place, `look_at_taker_payment`, which the refund step
    /// (`refund_attempt`, run by the refund state and the manual recovery) and the care of the claim both use; the
    /// look asks the coin whether a found spend is the taker's refund. The manual recovery runs the refund step after
    /// a refund-step ending and after the taker's confirmed refund at the 30-day end of the claim's care.
    #[test]
    fn the_state_and_the_recovery_share_the_look_that_tells_a_taker_refund() {
        let whole_file = include_str!("maker_swap_v2.rs");
        let mod_tests_pos = whole_file.find("mod tests {").expect("this test module should exist");
        let source = &whole_file[..mod_tests_pos];
        assert_eq!(source.matches(".find_taker_payment_spend_tx(").count(), 1);
        assert_eq!(source.matches(".is_taker_payment_refund_v2(").count(), 1);
        assert_eq!(source.matches("look_at_taker_payment(").count(), 2);
        assert_eq!(source.matches("self.refund_attempt(sm, &claim_step)").count(), 1);
        assert_eq!(source.matches("state.refund_attempt(&sm, &claim_step)").count(), 2);
    }

    /// CRD ch.52 R18: the search for the funding spend judges a found taker payment by its own wait and the ⅔
    /// deadline before it is acted on, and the late case comes first.
    #[test]
    fn the_funding_spend_search_checks_a_found_taker_payment_for_being_too_late() {
        let whole_file = include_str!("maker_swap_v2.rs");
        let mod_tests_pos = whole_file.find("mod tests {").expect("this test module should exist");
        let source = &whole_file[..mod_tests_pos];
        let guard = "if answered_too_late(undetermined_wait.waited(), now_ms() / 1000, wait_until) =>";
        let guard_pos = source.find(guard).expect("the search has the late guard");
        let acted_on = "Ok(Some(FundingTxSpend::TransferredToTakerPayment(taker_payment))) =>";
        let acted_on_pos = source.find(acted_on).expect("the search acts on a found taker payment");
        assert!(guard_pos < acted_on_pos);
    }
}
