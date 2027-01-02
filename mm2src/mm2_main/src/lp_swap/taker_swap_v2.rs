//! # Purpose
//! Drives the taker side of an atomic-swap V2 trade as a persistent
//! state machine. The taker accepts the maker's negotiation, posts
//! funding, observes the maker payment plus the funding-spend
//! preimage, converts funding into the taker payment, and finally
//! spends the maker payment using the maker's revealed secret.
//!
//! # Public exports
//! - [`TakerSwapEvent`] — the persisted event variants
//! - [`TakerSwapDbRepr`] — DB row + replayable event log
//! - [`TakerSwapStateMachine`] — the state-machine driver
//! - [`taker_swap_v2_kickstart`] (via `swap_v2_common`) — entry point
//!   used by the recovery loop
//!
//! # Invariants
//! - Persisted state-machine variant names (the `TakerSwapEvent`
//!   discriminants and the `Stored*NegotiationData` field names) are
//!   serde-stable; never rename without a migration path.
//! - Happy-path order:
//!   `Initialize → Initialized → Negotiated → TakerFundingSent →
//!    MakerPaymentAndFundingSpendPreimgReceived →
//!    MakerPaymentConfirmed → TakerPaymentSent → TakerPaymentSpent →
//!    MakerPaymentSpent → Completed`.
//! - Error paths:
//!   `TakerFundingRefundRequired → TakerFundingRefunded`,
//!   `TakerPaymentRefundRequired → TakerPaymentRefunded`.
//! - Abort path: any pre-funding state → `Aborted`.

use coins::one_host_refund::within;
use coins::swap_evidence::is_undetermined;
use coins::{CanRefundHtlc, FeeApproxStage, FindPaymentSpendError, FundingTxSpend, GenTakerFundingSpendArgs,
            GenTakerPaymentSpendArgs, MakerCoinSwapOpsV2, MmCoin, RefundFundingSecretArgs, RefundTakerPaymentArgs,
            SendTakerFundingArgs, SpendMakerPaymentArgs, SwapTxTypeWithSecretHash, TakerCoinSwapOpsV2, ToBytes,
            TradePreimageValue, Transaction, TxPreimageWithSig, ValidateMakerPaymentArgs};
use common::custom_futures::FutureTimerExt;
use common::executor::Timer;
use common::log::{debug, error, id_for_log, info, warn};
use common::mm_number::MmNumber;
use common::now_ms;
use crypto::secret_hash_algo::{secret_matches_hash, SecretHashAlgo};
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
use super::evidence_wait::{recovery_unanswered_text, Read};
use super::legacy_claim_wait::CLAIM_WAIT_PACING;
use super::one_host_followup::OneHostTry;
use super::one_host_v2::{on_funding_branch, one_more_attempt_at_bound, refund_send_failed_on_one_host,
                         refund_sent_on_one_host, strict, waited_on_single_not_yet, FailedRefundSend};
use super::swap_lock::SwapLock;
use super::swap_step_stop::{answer_for_transition, V2Transition, WalletSendFailure};
use super::swap_v2_common::*;
use super::swap_v2_pb::*;
use super::swap_v2_record::{StoredTxs, SwapLeg};
use super::swap_v2_signed_store::{self, hash_text};
use super::v2_claim_care::{care_for_v2_claim, claim_broadcast_refused_answer, claim_display,
                           claim_look_unanswered_answer, claim_not_parsed_answer, claim_on_chain_answer,
                           is_taker_v2_claim_lost_text, recover_claim_at_care_end, refund_not_final_answer,
                           taker_care_next, taker_look_found, taker_nothing_left_answer, v2_claim_care_end,
                           ClaimCareRecovery, ClaimRecovery, TakerCareNext, V2ClaimLook, V2OwnClaim};
use super::SwapConfirmationsSettings;

// Events ---------------------------------------------------------------------

/// Stored as `{"event_type": <name>, "event_data": {...}}`, with transactions, trade fees and negotiation data in
/// the member shapes of CRD ch.52 §52.10A item 4 (items 7.3, 7.4). This project's older forms read through
/// [`super::swap_v2_record::events_from_json`].
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "event_type", content = "event_data")]
pub enum TakerSwapEvent {
    Initialized {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        taker_payment_fee: StoredTradeFee,
        maker_payment_spend_fee: StoredTradeFee,
        /// The part of `maker_payment_spend_fee` that must stay free in our own
        /// balance — zero when the maker coin takes the fee out of the payment we
        /// are claiming (CRD ch.52 R64). The coin that pays it is not persisted:
        /// it is that coin's platform ticker, which does not vary.
        ///
        /// Additive and defaulted: a log written before this field existed
        /// resumes with no headroom rather than failing to parse.
        #[serde(default)]
        maker_payment_spend_headroom: MmNumber,
        /// The reservable part of `taker_payment_fee` (CRD ch.52 R58, R62): the
        /// whole amount unless the taker coin marks it payable out of the
        /// trading volume, in which case zero. This project's addition inside
        /// `event_data`; a record without it (a reference record) takes the part
        /// from `taker_payment_fee` (CRD ch.52 §52.10A item 7.4; the status note
        /// of 2026-12-22 after §52.10A, item 5).
        #[serde(default)]
        taker_payment_fee_reservable: Option<MmNumber>,
        /// The premium the taker funding holds on top of the volume and the dex fee: the taker's fee of the spend of
        /// the funding into the taker payment, read at the start. This project's addition, additive and defaulted: a
        /// record without it resumes with a premium of zero.
        #[serde(default)]
        taker_premium: MmNumber,
    },
    Negotiated {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredTakerNegotiationData,
        taker_payment_fee: StoredTradeFee,
        maker_payment_spend_fee: StoredTradeFee,
    },
    TakerFundingSent {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredTakerNegotiationData,
        taker_funding: StoredTx,
    },
    TakerFundingRefundRequired {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredTakerNegotiationData,
        taker_funding: StoredTx,
        reason: AbortReason,
    },
    MakerPaymentAndFundingSpendPreimgReceived {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredTakerNegotiationData,
        taker_funding: StoredTx,
        funding_spend_preimage: StoredTxPreimage,
        maker_payment: StoredTx,
    },
    MakerPaymentConfirmed {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredTakerNegotiationData,
        taker_funding: StoredTx,
        funding_spend_preimage: StoredTxPreimage,
        maker_payment: StoredTx,
    },
    TakerPaymentSent {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredTakerNegotiationData,
        taker_payment: StoredTx,
        maker_payment: StoredTx,
    },
    /// Stored under the reference name; this project's older name reads (CRD ch.52 §52.10A item 8.4; the status note
    /// of 2026-12-22 after §52.10A, item 2).
    #[serde(
        rename = "TakerPaymentSentAndPreimageSendingSkipped",
        alias = "TakerPaymentSentPreimageSendingSkipped"
    )]
    TakerPaymentSentPreimageSendingSkipped {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        negotiation_data: StoredTakerNegotiationData,
        taker_payment: StoredTx,
        maker_payment: StoredTx,
    },
    TakerPaymentRefundRequired {
        taker_payment: StoredTx,
        negotiation_data: StoredTakerNegotiationData,
        reason: AbortReason,
    },
    TakerPaymentSpent {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        taker_payment_spend: StoredTx,
        maker_payment: StoredTx,
        negotiation_data: StoredTakerNegotiationData,
        /// The taker's own payment transaction (CRD ch.52 D8). Additive and defaulted:
        /// a log written before this field existed resumes with empty bytes here rather
        /// than failing to parse -- which is correct for such a log, since no swap logged
        /// before this field existed can still be waiting at `MakerPaymentSpent` today (V2
        /// swaps don't live that long), not a signal that empty bytes are fine going
        /// forward.
        #[serde(default)]
        taker_payment: StoredTx,
    },
    MakerPaymentSpent {
        maker_coin_start_block: u64,
        taker_coin_start_block: u64,
        maker_payment_spend: StoredTx,
        negotiation_data: StoredTakerNegotiationData,
        /// The taker's own payment transaction (CRD ch.52 D8). Additive and defaulted:
        /// a log written before this field existed resumes with empty bytes here rather
        /// than failing to parse -- which is correct for such a log, since no swap logged
        /// before this field existed can still be waiting at `MakerPaymentSpent` today (V2
        /// swaps don't live that long), not a signal that empty bytes are fine going
        /// forward.
        #[serde(default)]
        taker_payment: StoredTx,
        /// The maker payment and the spend of the taker payment (CRD ch.52 §52.10A item 4, item 8.9). Always
        /// written; missing only in this project's older records (the status note of 2026-12-22 after §52.10A,
        /// item 8).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        maker_payment: Option<StoredTx>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        taker_payment_spend: Option<StoredTx>,
    },
    TakerFundingRefunded {
        funding_tx: StoredTx,
        funding_tx_refund: StoredTx,
        reason: AbortReason,
    },
    TakerPaymentRefunded {
        taker_payment: StoredTx,
        taker_payment_refund: StoredTx,
        reason: AbortReason,
    },
    Aborted {
        reason: AbortReason,
    },
    Completed,
}

// Database representation ----------------------------------------------------

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TakerSwapDbRepr {
    pub maker_coin: String,
    pub maker_volume: MmNumber,
    pub taker_secret: H256Json,
    pub taker_secret_hash: BytesJson,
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
    pub p2p_keypair: Option<super::maker_swap_v2::SerializableKeypairBytes>,
    pub events: Vec<TakerSwapEvent>,
    pub maker_p2p_pub: BytesJson,
    pub swap_version: u8,
}

// State machine --------------------------------------------------------------

pub struct TakerSwapStateMachine<MakerCoin: MmCoin + MakerCoinSwapOpsV2, TakerCoin: MmCoin + TakerCoinSwapOpsV2> {
    pub ctx: MmArc,
    pub storage: TakerSwapStorage,
    pub started_at: u64,
    pub lock_duration: u64,
    pub maker_coin: MakerCoin,
    pub maker_volume: MmNumber,
    pub taker_coin: TakerCoin,
    pub taker_volume: MmNumber,
    pub taker_premium: MmNumber,
    pub secret_hash_algo: SecretHashAlgo,
    pub conf_settings: SwapConfirmationsSettings,
    pub uuid: Uuid,
    pub p2p_topic: String,
    pub p2p_keypair: Option<KeyPair>,
    pub taker_secret: primitives::hash::H256,
    pub maker_p2p_pubkey: Vec<u8>,
    pub require_maker_payment_confirm: bool,
    pub require_maker_payment_spend_confirm: bool,
    pub swap_version: u8,
    /// Maker-coin balance to keep free for spending the maker payment (ch.52
    /// R64). Learned from the `Initialized` event — on a live run when it is
    /// applied, on a resume by reading it back out of the persisted log — so
    /// that a swap resumed past initialisation still holds its headroom.
    pub maker_payment_spend_headroom: MmNumber,
    /// The reservable part of the fee to send the taker payment (ch.52 R58,
    /// R62). Populated the same way as `maker_payment_spend_headroom` — from
    /// the `Initialized` event, live or read back on resume — because
    /// `Negotiated`, which also re-creates this reservation on resume (R63),
    /// does not itself carry it.
    pub taker_payment_fee_reservable: MmNumber,
    /// What the failed taker funding send says about its error, from the send to the transition into `Aborted` that
    /// follows it. The hook before a transition reads it, and it is never persisted (it is not part of any event).
    wallet_send_failure: Option<WalletSendFailure>,
    /// Stops the renewal of the swap lock; set when the run starts and used when it ends (CRD ch.52 R5, R6, R59).
    lock_renewal: Option<AbortHandle>,
    /// The dex-fee part of the record (§52.10A item 2): on a fresh start the amount the taker funding is built with,
    /// from the same computation (`taker_dex_fee`); on a resume the stored value. Written once, with the record.
    pub(super) dex_fee_amount: MmNumber,
    /// The burn part of the dex fee, taken the same way as `dex_fee_amount`.
    pub(super) dex_fee_burn: MmNumber,
}

impl TakerSwapEvent {
    /// The name of the event and how its transition counts for the stop of the node: a failure is a transition into
    /// `Aborted`, `TakerFundingRefundRequired` or `TakerPaymentRefundRequired`. The match lists every variant with
    /// no wildcard arm, so a variant added later does not compile until it is decided here.
    pub(super) fn stop_class(&self) -> (&'static str, V2Transition) {
        match self {
            TakerSwapEvent::Initialized { .. } => ("Initialized", V2Transition::Success),
            TakerSwapEvent::Negotiated { .. } => ("Negotiated", V2Transition::Success),
            TakerSwapEvent::TakerFundingSent { .. } => ("TakerFundingSent", V2Transition::Success),
            TakerSwapEvent::TakerFundingRefundRequired { .. } => ("TakerFundingRefundRequired", V2Transition::Failure),
            TakerSwapEvent::MakerPaymentAndFundingSpendPreimgReceived { .. } => {
                ("MakerPaymentAndFundingSpendPreimgReceived", V2Transition::Success)
            },
            TakerSwapEvent::MakerPaymentConfirmed { .. } => ("MakerPaymentConfirmed", V2Transition::Success),
            TakerSwapEvent::TakerPaymentSent { .. } => ("TakerPaymentSent", V2Transition::Success),
            TakerSwapEvent::TakerPaymentSentPreimageSendingSkipped { .. } => {
                ("TakerPaymentSentAndPreimageSendingSkipped", V2Transition::Success)
            },
            TakerSwapEvent::TakerPaymentRefundRequired { .. } => ("TakerPaymentRefundRequired", V2Transition::Failure),
            TakerSwapEvent::TakerPaymentSpent { .. } => ("TakerPaymentSpent", V2Transition::Success),
            TakerSwapEvent::MakerPaymentSpent { .. } => ("MakerPaymentSpent", V2Transition::Success),
            TakerSwapEvent::TakerFundingRefunded { .. } => ("TakerFundingRefunded", V2Transition::SuccessFinal),
            TakerSwapEvent::TakerPaymentRefunded { .. } => ("TakerPaymentRefunded", V2Transition::SuccessFinal),
            TakerSwapEvent::Aborted { .. } => ("Aborted", V2Transition::Failure),
            TakerSwapEvent::Completed => ("Completed", V2Transition::SuccessFinal),
        }
    }
}

/// The reservable part of the fee to send the taker payment (CRD ch.52 R58, R62), from the `Initialized` event:
/// the part this project stores with the event, and for a record that lacks it (a reference record, or an older
/// one of this project) the part the stored trade fee gives: zero when it is paid out of the trading volume, else
/// its amount (CRD ch.52 §52.10A item 7.4; the status note of 2026-12-22 after §52.10A, item 5).
pub(super) fn taker_payment_fee_reservable(fee: &StoredTradeFee, stored_part: &Option<MmNumber>) -> MmNumber {
    match stored_part {
        Some(part) => part.clone(),
        None => super::fee_reservable_amount(&fee.to_trade_fee()),
    }
}

impl StoredTxs for TakerSwapEvent {
    /// Every transaction member with the coin it is on (CRD ch.52 §52.10A item 7.7). The match lists every variant
    /// with no wildcard arm, so a variant added later does not compile until its members are listed here.
    fn stored_txs_mut(&mut self) -> Vec<(SwapLeg, &mut StoredTx)> {
        match self {
            TakerSwapEvent::Initialized { .. }
            | TakerSwapEvent::Negotiated { .. }
            | TakerSwapEvent::Aborted { .. }
            | TakerSwapEvent::Completed => Vec::new(),
            TakerSwapEvent::TakerFundingSent { taker_funding, .. }
            | TakerSwapEvent::TakerFundingRefundRequired { taker_funding, .. } => {
                vec![(SwapLeg::Taker, taker_funding)]
            },
            TakerSwapEvent::MakerPaymentAndFundingSpendPreimgReceived {
                taker_funding,
                maker_payment,
                ..
            }
            | TakerSwapEvent::MakerPaymentConfirmed {
                taker_funding,
                maker_payment,
                ..
            } => vec![(SwapLeg::Taker, taker_funding), (SwapLeg::Maker, maker_payment)],
            TakerSwapEvent::TakerPaymentSent {
                taker_payment,
                maker_payment,
                ..
            }
            | TakerSwapEvent::TakerPaymentSentPreimageSendingSkipped {
                taker_payment,
                maker_payment,
                ..
            } => vec![(SwapLeg::Taker, taker_payment), (SwapLeg::Maker, maker_payment)],
            TakerSwapEvent::TakerPaymentRefundRequired { taker_payment, .. } => vec![(SwapLeg::Taker, taker_payment)],
            TakerSwapEvent::TakerPaymentSpent {
                taker_payment_spend,
                maker_payment,
                taker_payment,
                ..
            } => vec![
                (SwapLeg::Taker, taker_payment_spend),
                (SwapLeg::Maker, maker_payment),
                (SwapLeg::Taker, taker_payment),
            ],
            TakerSwapEvent::MakerPaymentSpent {
                maker_payment_spend,
                taker_payment,
                maker_payment,
                taker_payment_spend,
                ..
            } => {
                let mut txs = vec![(SwapLeg::Maker, maker_payment_spend), (SwapLeg::Taker, taker_payment)];
                if let Some(maker_payment) = maker_payment {
                    txs.push((SwapLeg::Maker, maker_payment));
                }
                if let Some(taker_payment_spend) = taker_payment_spend {
                    txs.push((SwapLeg::Taker, taker_payment_spend));
                }
                txs
            },
            TakerSwapEvent::TakerFundingRefunded {
                funding_tx,
                funding_tx_refund,
                ..
            } => vec![(SwapLeg::Taker, funding_tx), (SwapLeg::Taker, funding_tx_refund)],
            TakerSwapEvent::TakerPaymentRefunded {
                taker_payment,
                taker_payment_refund,
                ..
            } => vec![(SwapLeg::Taker, taker_payment), (SwapLeg::Taker, taker_payment_refund)],
        }
    }
}

impl<MakerCoin, TakerCoin> TakerSwapStateMachine<MakerCoin, TakerCoin>
where
    MakerCoin: MmCoin + MakerCoinSwapOpsV2,
    TakerCoin: MmCoin + TakerCoinSwapOpsV2,
{
    /// Builds the machine of a new taker swap from the inputs of CRD ch.52 the status note after R5, item 2: a
    /// premium of zero until `Initialize` takes it (the taker's fee of the funding spend, see `read_premium`; the
    /// fresh start reads it before its room check and hands it to `Initialize`), the node's persistent
    /// peer-to-peer key as the message key (R47), the fixed confirmation-order policy (item 6), and nothing reserved
    /// yet (the reservation is made when `Initialized` is applied, R58). The record is
    /// written by the start sequence of R5 when the run starts; its dex-fee columns hold the fee and burn the taker
    /// funding is built with, computed here by the same function.
    ///
    /// # Errors
    ///
    /// When the dex fee cannot be computed (see `taker_dex_fee`). Nothing is written or reserved then.
    pub(crate) fn new_fresh(start: FreshSwapV2<MakerCoin, TakerCoin>) -> Result<Self, String> {
        let policy = &V2_CONFIRMATION_ORDER_POLICY;
        let mut machine = TakerSwapStateMachine {
            storage: TakerSwapStorage::new(start.ctx.clone()),
            ctx: start.ctx,
            started_at: start.started_at,
            lock_duration: start.lock_duration,
            maker_coin: start.maker_coin,
            maker_volume: start.maker_volume,
            taker_coin: start.taker_coin,
            taker_volume: start.taker_volume,
            taker_premium: MmNumber::default(),
            secret_hash_algo: start.secret_hash_algo,
            conf_settings: start.conf_settings,
            uuid: start.uuid,
            p2p_topic: super::swap_v2_topic(&start.uuid),
            p2p_keypair: None,
            taker_secret: start.secret.into(),
            maker_p2p_pubkey: start.counterparty_p2p_pub.serialize().to_vec(),
            require_maker_payment_confirm: policy.taker_requires_maker_payment_confirm,
            require_maker_payment_spend_confirm: policy.taker_requires_maker_payment_spend_confirm,
            swap_version: start.swap_version,
            maker_payment_spend_headroom: MmNumber::default(),
            taker_payment_fee_reservable: MmNumber::default(),
            wallet_send_failure: None,
            lock_renewal: None,
            dex_fee_amount: MmNumber::default(),
            dex_fee_burn: MmNumber::default(),
        };
        let dex_fee = machine.taker_dex_fee()?;
        machine.dex_fee_amount = dex_fee.fee_amount();
        machine.dex_fee_burn = dex_fee.burn_amount();
        Ok(machine)
    }

    pub fn maker_payment_conf_timeout(&self) -> u64 { self.started_at + self.lock_duration / 3 }
    pub fn taker_funding_locktime(&self) -> u64 { self.started_at + 3 * self.lock_duration }
    pub fn taker_payment_locktime(&self) -> u64 { self.started_at + self.lock_duration }
    pub fn unique_data(&self) -> Vec<u8> { self.uuid.as_bytes().to_vec() }
    pub fn taker_secret_hash(&self) -> Vec<u8> { self.secret_hash_algo.hash_secret(self.taker_secret.as_slice()) }

    /// The coin whose balance pays for spending the maker payment. For an ERC20
    /// maker coin that is the platform coin, not the token — the same choice the
    /// coin makes when it reports the fee.
    fn maker_payment_spend_fee_coin(&self) -> &str { self.maker_coin.platform_ticker() }

    fn reserve_maker_payment_spend_headroom(&self) {
        super::reserve_v2_spend_headroom(
            &self.ctx,
            self.uuid,
            self.maker_payment_spend_fee_coin(),
            self.maker_payment_spend_headroom.clone(),
        );
    }

    fn release_maker_payment_spend_headroom(&self) {
        super::release_v2_spend_headroom(&self.ctx, &self.uuid, self.maker_payment_spend_fee_coin());
    }

    /// The coin whose balance pays for sending the taker payment. For an ERC20
    /// taker coin that is the platform coin, not the token — the same choice
    /// the coin makes when it reports the fee (ch.52 R58, R62).
    fn taker_payment_trade_fee_coin(&self) -> &str { self.taker_coin.platform_ticker() }

    /// The whole amount the taker pays for the dex fee, a burn part included, and zero when no dex fee applies to
    /// the pair (ch.52, the status note after R58, item 5). Computed from the same inputs as the dex fee of the
    /// funding step, so a resumed swap gets the same amount without anything new being persisted.
    ///
    /// # Errors
    ///
    /// When the dex fee cannot be computed (see `taker_dex_fee`).
    fn taker_dex_fee_total_spend(&self) -> Result<MmNumber, String> { Ok(self.taker_dex_fee()?.total_spend_amount()) }

    /// The dex fee of the swap, from the same inputs and the same function as the dex fee the taker funding is built
    /// with: the taker coin, the maker coin's ticker, the taker volume and the taker coin's own public key for the
    /// swap.
    ///
    /// # Errors
    ///
    /// When the node's netid has no network configuration, or the taker coin cannot derive its public key for the
    /// swap.
    pub(super) fn taker_dex_fee(&self) -> Result<coins::DexFee, String> {
        let taker_coin_htlc_pub = self
            .taker_coin
            .try_derive_htlc_pubkey_v2_bytes(&self.unique_data())
            .map_err(|e| format!("Failed to derive taker-coin V2 HTLC pubkey: {}", e))?;
        let net_config = mm2_net_config::net_config_for(self.ctx.netid())
            .ok_or_else(|| format!("No net config for netid {}", self.ctx.netid()))?;
        Ok(super::compute_dex_fee_v2_with_taker_pubkey_from_coin(
            net_config,
            &self.taker_coin,
            self.maker_coin.ticker(),
            &self.taker_volume,
            &taker_coin_htlc_pub,
        ))
    }

    /// The one read of the premium of the taker funding: the taker's own fee of the spend of the funding into the
    /// taker payment (`taker_funding_spend_fee_v2`), so that the taker pays that spend and the taker payment holds the
    /// volume and the dex fee exactly.
    ///
    /// # Errors
    ///
    /// The text of the read's error, which the reason `FailedToGetTakerFundingSpendFee` carries.
    pub(crate) async fn read_premium(&self) -> TakerPremiumRead {
        self.taker_coin
            .taker_funding_spend_fee_v2()
            .await
            .map(MmNumber::from)
            .map_err(|e| e.into_inner().to_string())
    }

    /// What the taker funding takes from the taker coin besides the fee to send it: the volume, the total dex-fee
    /// spend and the premium (ch.52, the status note after R58, item 6). The balance check at initialisation adds
    /// the send fee in the coin that pays it.
    ///
    /// # Errors
    ///
    /// When the dex fee cannot be computed (see `taker_dex_fee_total_spend`).
    pub(super) fn taker_start_required_amount(&self) -> Result<MmNumber, String> {
        let dex_fee = self.taker_dex_fee_total_spend()?;
        Ok(&(&self.taker_volume + &dex_fee) + &self.taker_premium)
    }

    /// Reserve both halves of the short-lived (R58) reservation: the taker's
    /// own outgoing volume (plus dex fee and premium), and the fee to send it — which may
    /// land in the same bucket as the volume or, for a token taker coin, in a
    /// different one. They are two entries, of the kinds `Volume` and
    /// `SendFee`, also in one bucket, and are released together by
    /// `release_taker_payment_volume`. The volume entry holds the taker volume,
    /// the total dex-fee spend and the premium; if the dex fee cannot be
    /// computed, it holds the volume and the premium and the error is logged
    /// (ch.52, the status note after R58, item 5).
    fn reserve_taker_payment_volume(&self) {
        let volume_entry = match self.taker_dex_fee_total_spend() {
            Ok(dex_fee) => &(&self.taker_volume + &dex_fee) + &self.taker_premium,
            Err(e) => {
                error!(
                    "Swap {}: the dex fee cannot be computed, so the volume reservation leaves it out: {}",
                    id_for_log(&self.uuid),
                    e
                );
                &self.taker_volume + &self.taker_premium
            },
        };
        super::reserve_v2_amount(
            &self.ctx,
            self.uuid,
            super::LockedAmountV2Kind::Volume,
            self.taker_coin.ticker(),
            volume_entry,
        );
        super::reserve_v2_amount(
            &self.ctx,
            self.uuid,
            super::LockedAmountV2Kind::SendFee,
            self.taker_payment_trade_fee_coin(),
            self.taker_payment_fee_reservable.clone(),
        );
    }

    /// Release both halves reserved by `reserve_taker_payment_volume`, in
    /// whichever bucket(s) they ended up in, and not the spend headroom (R64).
    fn release_taker_payment_volume(&self) {
        super::release_v2_amount(
            &self.ctx,
            &self.uuid,
            super::LockedAmountV2Kind::Volume,
            self.taker_coin.ticker(),
        );
        super::release_v2_amount(
            &self.ctx,
            &self.uuid,
            super::LockedAmountV2Kind::SendFee,
            self.taker_payment_trade_fee_coin(),
        );
    }
}

/// A read of the taker's premium ([`TakerSwapStateMachine::read_premium`]): the premium, or the text of the read's
/// error.
pub(crate) type TakerPremiumRead = Result<MmNumber, String>;

// States (PhantomData-bound to the generic state machine) --------------------

/// The first state of a taker swap.
pub struct Initialize<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    /// The read of the premium that the fresh start made before its room check (`start_taker_swap_v2`), handed over
    /// once: the state takes this value, or ends with this failed read, instead of reading again. `None`: nothing was
    /// handed, and the state reads the premium itself. Never persisted.
    premium_read: Option<TakerPremiumRead>,
    _p: PhantomData<(M, T)>,
}
/// No handed read: the state reads the premium itself.
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> Default for Initialize<M, T> {
    fn default() -> Self {
        Initialize {
            premium_read: None,
            _p: PhantomData,
        }
    }
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> Initialize<M, T> {
    /// The first state of a fresh start that read the premium already: `read` is that read, which the state uses as
    /// its own read of the premium, at the same point.
    pub(crate) fn with_premium_read(read: TakerPremiumRead) -> Self {
        Initialize {
            premium_read: Some(read),
            _p: PhantomData,
        }
    }
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> std::fmt::Debug for Initialize<M, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.debug_struct("Initialize").finish() }
}

pub struct Initialized<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub taker_payment_fee: StoredTradeFee,
    pub maker_payment_spend_fee: StoredTradeFee,
    pub maker_payment_spend_headroom: MmNumber,
    pub taker_payment_fee_reservable: Option<MmNumber>,
    pub taker_premium: MmNumber,
    _p: PhantomData<(M, T)>,
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> Initialized<M, T> {
    pub fn new(
        mb: u64,
        tb: u64,
        tf: StoredTradeFee,
        mf: StoredTradeFee,
        mh: MmNumber,
        tfr: Option<MmNumber>,
        premium: MmNumber,
    ) -> Self {
        Initialized {
            maker_coin_start_block: mb,
            taker_coin_start_block: tb,
            taker_payment_fee: tf,
            maker_payment_spend_fee: mf,
            maker_payment_spend_headroom: mh,
            taker_payment_fee_reservable: tfr,
            taker_premium: premium,
            _p: PhantomData,
        }
    }
}

pub struct Negotiated<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub negotiation_data: StoredTakerNegotiationData,
    pub taker_payment_fee: StoredTradeFee,
    pub maker_payment_spend_fee: StoredTradeFee,
    _p: PhantomData<(M, T)>,
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> Negotiated<M, T> {
    pub fn new(mb: u64, tb: u64, nd: StoredTakerNegotiationData, tf: StoredTradeFee, mf: StoredTradeFee) -> Self {
        Negotiated {
            maker_coin_start_block: mb,
            taker_coin_start_block: tb,
            negotiation_data: nd,
            taker_payment_fee: tf,
            maker_payment_spend_fee: mf,
            _p: PhantomData,
        }
    }
}

pub struct TakerFundingSent<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub negotiation_data: StoredTakerNegotiationData,
    pub taker_funding: StoredTx,
    _p: PhantomData<(M, T)>,
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerFundingSent<M, T> {
    pub fn new(mb: u64, tb: u64, nd: StoredTakerNegotiationData, tf: StoredTx) -> Self {
        TakerFundingSent {
            maker_coin_start_block: mb,
            taker_coin_start_block: tb,
            negotiation_data: nd,
            taker_funding: tf,
            _p: PhantomData,
        }
    }

    /// Shared body for this state's `on_changed` abort paths: they all carry the same
    /// fields forward into `TakerFundingRefundRequired` and differ only in `reason`.
    async fn abort_to_funding_refund_required(
        &self,
        reason: AbortReason,
        sm: &mut TakerSwapStateMachine<M, T>,
    ) -> StateResult<TakerSwapStateMachine<M, T>> {
        Self::change_state(
            TakerFundingRefundRequired::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                self.negotiation_data.clone(),
                self.taker_funding.clone(),
                reason,
            ),
            sm,
        )
        .await
    }
}

pub struct MakerPaymentAndFundingSpendPreimgReceived<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub negotiation_data: StoredTakerNegotiationData,
    pub taker_funding: StoredTx,
    pub funding_spend_preimage: StoredTxPreimage,
    pub maker_payment: StoredTx,
    _p: PhantomData<(M, T)>,
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> MakerPaymentAndFundingSpendPreimgReceived<M, T> {
    pub fn new(
        mb: u64,
        tb: u64,
        nd: StoredTakerNegotiationData,
        tf: StoredTx,
        fp: StoredTxPreimage,
        mp: StoredTx,
    ) -> Self {
        MakerPaymentAndFundingSpendPreimgReceived {
            maker_coin_start_block: mb,
            taker_coin_start_block: tb,
            negotiation_data: nd,
            taker_funding: tf,
            funding_spend_preimage: fp,
            maker_payment: mp,
            _p: PhantomData,
        }
    }

    /// Shared body for this state's `on_changed` abort paths: they all carry the same
    /// fields forward into `TakerFundingRefundRequired` and differ only in `reason`.
    async fn abort_to_funding_refund_required(
        &self,
        reason: AbortReason,
        sm: &mut TakerSwapStateMachine<M, T>,
    ) -> StateResult<TakerSwapStateMachine<M, T>> {
        Self::change_state(
            TakerFundingRefundRequired::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                self.negotiation_data.clone(),
                self.taker_funding.clone(),
                reason,
            ),
            sm,
        )
        .await
    }
}

pub struct MakerPaymentConfirmed<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub negotiation_data: StoredTakerNegotiationData,
    pub taker_funding: StoredTx,
    pub funding_spend_preimage: StoredTxPreimage,
    pub maker_payment: StoredTx,
    _p: PhantomData<(M, T)>,
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> MakerPaymentConfirmed<M, T> {
    pub fn new(
        mb: u64,
        tb: u64,
        nd: StoredTakerNegotiationData,
        tf: StoredTx,
        fp: StoredTxPreimage,
        mp: StoredTx,
    ) -> Self {
        MakerPaymentConfirmed {
            maker_coin_start_block: mb,
            taker_coin_start_block: tb,
            negotiation_data: nd,
            taker_funding: tf,
            funding_spend_preimage: fp,
            maker_payment: mp,
            _p: PhantomData,
        }
    }

    /// Shared body for this state's `on_changed` abort paths: they all carry the same
    /// fields forward into `TakerFundingRefundRequired` and differ only in `reason`.
    async fn abort_to_funding_refund_required(
        &self,
        reason: AbortReason,
        sm: &mut TakerSwapStateMachine<M, T>,
    ) -> StateResult<TakerSwapStateMachine<M, T>> {
        Self::change_state(
            TakerFundingRefundRequired::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                self.negotiation_data.clone(),
                self.taker_funding.clone(),
                reason,
            ),
            sm,
        )
        .await
    }
}

pub struct TakerPaymentSent<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub negotiation_data: StoredTakerNegotiationData,
    pub taker_payment: StoredTx,
    pub maker_payment: StoredTx,
    _p: PhantomData<(M, T)>,
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerPaymentSent<M, T> {
    pub fn new(mb: u64, tb: u64, nd: StoredTakerNegotiationData, tp: StoredTx, mp: StoredTx) -> Self {
        TakerPaymentSent {
            maker_coin_start_block: mb,
            taker_coin_start_block: tb,
            negotiation_data: nd,
            taker_payment: tp,
            maker_payment: mp,
            _p: PhantomData,
        }
    }

    /// Shared body for this state's `on_changed` abort paths: they all carry the same
    /// fields forward into `TakerPaymentRefundRequired` and differ only in `reason`.
    async fn abort_to_payment_refund_required(
        &self,
        reason: AbortReason,
        sm: &mut TakerSwapStateMachine<M, T>,
    ) -> StateResult<TakerSwapStateMachine<M, T>> {
        Self::change_state(
            TakerPaymentRefundRequired::new(self.taker_payment.clone(), self.negotiation_data.clone(), reason),
            sm,
        )
        .await
    }
}

pub struct TakerPaymentSentPreimageSendingSkipped<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub negotiation_data: StoredTakerNegotiationData,
    pub taker_payment: StoredTx,
    pub maker_payment: StoredTx,
    _p: PhantomData<(M, T)>,
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerPaymentSentPreimageSendingSkipped<M, T> {
    pub fn new(mb: u64, tb: u64, nd: StoredTakerNegotiationData, tp: StoredTx, mp: StoredTx) -> Self {
        TakerPaymentSentPreimageSendingSkipped {
            maker_coin_start_block: mb,
            taker_coin_start_block: tb,
            negotiation_data: nd,
            taker_payment: tp,
            maker_payment: mp,
            _p: PhantomData,
        }
    }

    /// Shared body for this state's `on_changed` abort paths: they all carry the same
    /// fields forward into `TakerPaymentRefundRequired` and differ only in `reason`.
    async fn abort_to_payment_refund_required(
        &self,
        reason: AbortReason,
        sm: &mut TakerSwapStateMachine<M, T>,
    ) -> StateResult<TakerSwapStateMachine<M, T>> {
        Self::change_state(
            TakerPaymentRefundRequired::new(self.taker_payment.clone(), self.negotiation_data.clone(), reason),
            sm,
        )
        .await
    }
}

pub struct TakerPaymentSpent<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub taker_payment_spend: StoredTx,
    pub maker_payment: StoredTx,
    pub negotiation_data: StoredTakerNegotiationData,
    /// The taker's own payment transaction, carried forward from `TakerPaymentSent`/
    /// `TakerPaymentSentPreimageSendingSkipped` (CRD ch.52 D8) so a later
    /// confirmation-timeout abort at `MakerPaymentSpent` still has real bytes to refund,
    /// instead of the state field scope dropping them two hops too early.
    pub taker_payment: StoredTx,
    _p: PhantomData<(M, T)>,
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerPaymentSpent<M, T> {
    pub fn new(mb: u64, tb: u64, tps: StoredTx, mp: StoredTx, nd: StoredTakerNegotiationData, tp: StoredTx) -> Self {
        TakerPaymentSpent {
            maker_coin_start_block: mb,
            taker_coin_start_block: tb,
            taker_payment_spend: tps,
            maker_payment: mp,
            negotiation_data: nd,
            taker_payment: tp,
            _p: PhantomData,
        }
    }
}

pub struct MakerPaymentSpent<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub maker_payment_spend: StoredTx,
    pub negotiation_data: StoredTakerNegotiationData,
    /// The taker's own payment transaction, carried forward from `TakerPaymentSpent`
    /// and kept in the persisted event (CRD ch.52 D8).
    pub taker_payment: StoredTx,
    /// The maker payment and the spend of the taker payment, carried forward from `TakerPaymentSpent` (CRD ch.52
    /// §52.10A item 4, item 8.9). `None` only for a state read back from this project's older event, which lacks
    /// them (the status note of 2026-12-22 after §52.10A, item 8).
    pub maker_payment: Option<StoredTx>,
    pub taker_payment_spend: Option<StoredTx>,
    _p: PhantomData<(M, T)>,
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> MakerPaymentSpent<M, T> {
    pub fn new(
        mb: u64,
        tb: u64,
        mps: StoredTx,
        nd: StoredTakerNegotiationData,
        tp: StoredTx,
        mp: Option<StoredTx>,
        tps: Option<StoredTx>,
    ) -> Self {
        MakerPaymentSpent {
            maker_coin_start_block: mb,
            taker_coin_start_block: tb,
            maker_payment_spend: mps,
            negotiation_data: nd,
            taker_payment: tp,
            maker_payment: mp,
            taker_payment_spend: tps,
            _p: PhantomData,
        }
    }
}

pub struct TakerFundingRefundRequired<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    pub negotiation_data: StoredTakerNegotiationData,
    pub taker_funding: StoredTx,
    pub reason: AbortReason,
    _p: PhantomData<(M, T)>,
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerFundingRefundRequired<M, T> {
    pub fn new(mb: u64, tb: u64, nd: StoredTakerNegotiationData, tf: StoredTx, r: AbortReason) -> Self {
        TakerFundingRefundRequired {
            maker_coin_start_block: mb,
            taker_coin_start_block: tb,
            negotiation_data: nd,
            taker_funding: tf,
            reason: r,
            _p: PhantomData,
        }
    }
}

pub struct TakerPaymentRefundRequired<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub taker_payment: StoredTx,
    pub negotiation_data: StoredTakerNegotiationData,
    pub reason: AbortReason,
    _p: PhantomData<(M, T)>,
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerPaymentRefundRequired<M, T> {
    pub fn new(tp: StoredTx, nd: StoredTakerNegotiationData, r: AbortReason) -> Self {
        TakerPaymentRefundRequired {
            taker_payment: tp,
            negotiation_data: nd,
            reason: r,
            _p: PhantomData,
        }
    }
}

pub struct TakerFundingRefunded<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub funding_tx: StoredTx,
    pub funding_tx_refund: StoredTx,
    pub reason: AbortReason,
    _p: PhantomData<(M, T)>,
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerFundingRefunded<M, T> {
    pub fn new(ft: StoredTx, ftr: StoredTx, r: AbortReason) -> Self {
        TakerFundingRefunded {
            funding_tx: ft,
            funding_tx_refund: ftr,
            reason: r,
            _p: PhantomData,
        }
    }
}

pub struct TakerPaymentRefunded<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    pub taker_payment: StoredTx,
    pub taker_payment_refund: StoredTx,
    pub reason: AbortReason,
    _p: PhantomData<(M, T)>,
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerPaymentRefunded<M, T> {
    pub fn new(tp: StoredTx, tpr: StoredTx, r: AbortReason) -> Self {
        TakerPaymentRefunded {
            taker_payment: tp,
            taker_payment_refund: tpr,
            reason: r,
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
    for Negotiated<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<Initialized<M, T>>
    for Aborted<M, T>
{
}

// Negotiated →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<Negotiated<M, T>>
    for TakerFundingSent<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<Negotiated<M, T>>
    for Aborted<M, T>
{
}

// TakerFundingSent →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerFundingSent<M, T>>
    for MakerPaymentAndFundingSpendPreimgReceived<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerFundingSent<M, T>>
    for TakerFundingRefundRequired<M, T>
{
}

// MakerPaymentAndFundingSpendPreimgReceived →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<MakerPaymentAndFundingSpendPreimgReceived<M, T>> for MakerPaymentConfirmed<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<MakerPaymentAndFundingSpendPreimgReceived<M, T>> for TakerPaymentSent<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<MakerPaymentAndFundingSpendPreimgReceived<M, T>> for TakerPaymentSentPreimageSendingSkipped<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<MakerPaymentAndFundingSpendPreimgReceived<M, T>> for TakerFundingRefundRequired<M, T>
{
}
// A confirmation read that stays undetermined until the bound of its wait ends the swap.
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<MakerPaymentAndFundingSpendPreimgReceived<M, T>> for Aborted<M, T>
{
}

// MakerPaymentConfirmed →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<MakerPaymentConfirmed<M, T>>
    for TakerPaymentSent<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<MakerPaymentConfirmed<M, T>>
    for TakerPaymentSentPreimageSendingSkipped<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<MakerPaymentConfirmed<M, T>>
    for TakerFundingRefundRequired<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<MakerPaymentConfirmed<M, T>>
    for TakerPaymentRefundRequired<M, T>
{
}

// TakerPaymentSent →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerPaymentSent<M, T>>
    for TakerPaymentSpent<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerPaymentSent<M, T>>
    for TakerPaymentRefundRequired<M, T>
{
}
// A search for the spend of the taker payment that stays undetermined until the bound of its wait ends the swap.
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerPaymentSent<M, T>>
    for Aborted<M, T>
{
}

// TakerPaymentSentPreimageSendingSkipped →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<TakerPaymentSentPreimageSendingSkipped<M, T>> for TakerPaymentSpent<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<TakerPaymentSentPreimageSendingSkipped<M, T>> for TakerPaymentRefundRequired<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>
    TransitionFrom<TakerPaymentSentPreimageSendingSkipped<M, T>> for Aborted<M, T>
{
}

// TakerPaymentSpent →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerPaymentSpent<M, T>>
    for MakerPaymentSpent<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerPaymentSpent<M, T>>
    for Aborted<M, T>
{
}

// MakerPaymentSpent →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<MakerPaymentSpent<M, T>>
    for Completed<M, T>
{
}
// The claim of the maker payment is broadcast in this state, so it has no transition to a refund state: the care of the
// claim ends in `Aborted` when it is lost or at its 30-day limit (plan `claim-care-by-chain-time`, Part A).
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<MakerPaymentSpent<M, T>>
    for Aborted<M, T>
{
}

// TakerFundingRefundRequired →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerFundingRefundRequired<M, T>>
    for TakerFundingRefunded<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerFundingRefundRequired<M, T>>
    for Aborted<M, T>
{
}
// The search before the funding refund found the funding spent into the taker payment.
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerFundingRefundRequired<M, T>>
    for TakerPaymentRefundRequired<M, T>
{
}

// TakerPaymentRefundRequired →
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerPaymentRefundRequired<M, T>>
    for TakerPaymentRefunded<M, T>
{
}
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerPaymentRefundRequired<M, T>>
    for Aborted<M, T>
{
}
// The look before the refund found the maker's spend of the taker payment, proven by the secret hash: the taker
// claims the maker payment instead of refunding (CRD ch.51 R31a).
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TransitionFrom<TakerPaymentRefundRequired<M, T>>
    for TakerPaymentSpent<M, T>
{
}

// StorableStateMachine -------------------------------------------------------

#[async_trait::async_trait]
impl<MakerCoin, TakerCoin> StorableStateMachine for TakerSwapStateMachine<MakerCoin, TakerCoin>
where
    MakerCoin: MmCoin + MakerCoinSwapOpsV2,
    TakerCoin: MmCoin + TakerCoinSwapOpsV2,
{
    type Storage = TakerSwapStorage;
    type Result = ();
    type Error = MmError<SwapStateMachineError>;
    type ReentrancyLock = SwapLock;
    type RecreateCtx = SwapRecreateCtx<MakerCoin, TakerCoin>;
    type RecreateError = MmError<SwapRecreateError>;

    fn to_db_repr(&self) -> TakerSwapDbRepr {
        TakerSwapDbRepr {
            maker_coin: self.maker_coin.ticker().into(),
            maker_volume: self.maker_volume.clone(),
            taker_secret: self.taker_secret.into(),
            taker_secret_hash: self.taker_secret_hash().into(),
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
                .map(|kp| super::maker_swap_v2::SerializableKeypairBytes(kp.private().secret.to_vec())),
            events: Vec::new(),
            maker_p2p_pub: BytesJson::from(self.maker_p2p_pubkey.clone()),
            swap_version: self.swap_version,
        }
    }

    fn storage(&mut self) -> &mut Self::Storage { &mut self.storage }
    fn id(&self) -> <Self::Storage as StateMachineStorage>::MachineId { self.uuid }

    async fn recreate_machine(
        uuid: Uuid,
        storage: TakerSwapStorage,
        mut repr: TakerSwapDbRepr,
        recreate_ctx: Self::RecreateCtx,
    ) -> Result<(RestoredMachine<Self>, Box<dyn RestoredState<StateMachine = Self>>), Self::RecreateError> {
        if repr.events.is_empty() {
            return MmError::err(SwapRecreateError::NoEvents);
        }
        let last_event = repr.events.remove(repr.events.len() - 1);

        // Only `Initialized` records the headroom, but the swap owes it for as
        // long as the maker payment is unspent, so recover it from the log
        // rather than from whichever event we happen to be resuming at. The
        // premium the funding holds is taken from the same event.
        let (maker_payment_spend_headroom, taker_payment_fee_reservable, taker_premium) = repr
            .events
            .iter()
            .chain(std::iter::once(&last_event))
            .find_map(|event| match event {
                TakerSwapEvent::Initialized {
                    taker_payment_fee,
                    maker_payment_spend_headroom,
                    taker_payment_fee_reservable,
                    taker_premium,
                    ..
                } => Some((
                    maker_payment_spend_headroom.clone(),
                    self::taker_payment_fee_reservable(taker_payment_fee, taker_payment_fee_reservable),
                    taker_premium.clone(),
                )),
                _ => None,
            })
            .unwrap_or_default();

        let current_state: Box<dyn RestoredState<StateMachine = Self>> = match last_event {
            TakerSwapEvent::Initialized {
                maker_coin_start_block,
                taker_coin_start_block,
                taker_payment_fee,
                maker_payment_spend_fee,
                maker_payment_spend_headroom,
                taker_payment_fee_reservable,
                taker_premium,
            } => Box::new(Initialized::new(
                maker_coin_start_block,
                taker_coin_start_block,
                taker_payment_fee,
                maker_payment_spend_fee,
                maker_payment_spend_headroom,
                taker_payment_fee_reservable,
                taker_premium,
            )),
            TakerSwapEvent::Negotiated {
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_payment_fee,
                maker_payment_spend_fee,
            } => Box::new(Negotiated::new(
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_payment_fee,
                maker_payment_spend_fee,
            )),
            TakerSwapEvent::TakerFundingSent {
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_funding,
            } => Box::new(TakerFundingSent::new(
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_funding,
            )),
            TakerSwapEvent::TakerFundingRefundRequired {
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_funding,
                reason,
            } => Box::new(TakerFundingRefundRequired::new(
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_funding,
                reason,
            )),
            TakerSwapEvent::MakerPaymentAndFundingSpendPreimgReceived {
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_funding,
                funding_spend_preimage,
                maker_payment,
            } => Box::new(MakerPaymentAndFundingSpendPreimgReceived::new(
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_funding,
                funding_spend_preimage,
                maker_payment,
            )),
            TakerSwapEvent::MakerPaymentConfirmed {
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_funding,
                funding_spend_preimage,
                maker_payment,
            } => Box::new(MakerPaymentConfirmed::new(
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_funding,
                funding_spend_preimage,
                maker_payment,
            )),
            TakerSwapEvent::TakerPaymentSent {
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_payment,
                maker_payment,
            } => Box::new(TakerPaymentSent::new(
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_payment,
                maker_payment,
            )),
            TakerSwapEvent::TakerPaymentSentPreimageSendingSkipped {
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_payment,
                maker_payment,
            } => Box::new(TakerPaymentSentPreimageSendingSkipped::new(
                maker_coin_start_block,
                taker_coin_start_block,
                negotiation_data,
                taker_payment,
                maker_payment,
            )),
            TakerSwapEvent::TakerPaymentRefundRequired {
                taker_payment,
                negotiation_data,
                reason,
            } => Box::new(TakerPaymentRefundRequired::new(taker_payment, negotiation_data, reason)),
            TakerSwapEvent::TakerPaymentSpent {
                maker_coin_start_block,
                taker_coin_start_block,
                taker_payment_spend,
                maker_payment,
                negotiation_data,
                taker_payment,
            } => Box::new(TakerPaymentSpent::new(
                maker_coin_start_block,
                taker_coin_start_block,
                taker_payment_spend,
                maker_payment,
                negotiation_data,
                taker_payment,
            )),
            TakerSwapEvent::MakerPaymentSpent {
                maker_coin_start_block,
                taker_coin_start_block,
                maker_payment_spend,
                negotiation_data,
                taker_payment,
                maker_payment,
                taker_payment_spend,
            } => Box::new(MakerPaymentSpent::new(
                maker_coin_start_block,
                taker_coin_start_block,
                maker_payment_spend,
                negotiation_data,
                taker_payment,
                maker_payment,
                taker_payment_spend,
            )),
            TakerSwapEvent::TakerFundingRefunded { .. } => {
                return MmError::err(SwapRecreateError::Internal(
                    "Cannot recreate from TakerFundingRefunded".into(),
                ))
            },
            TakerSwapEvent::TakerPaymentRefunded { .. } => {
                return MmError::err(SwapRecreateError::Internal(
                    "Cannot recreate from TakerPaymentRefunded".into(),
                ))
            },
            TakerSwapEvent::Aborted { .. } => {
                return MmError::err(SwapRecreateError::Internal("Cannot recreate from Aborted".into()))
            },
            TakerSwapEvent::Completed => {
                return MmError::err(SwapRecreateError::Internal("Cannot recreate from Completed".into()))
            },
        };

        let p2p_topic = super::swap_v2_topic(&uuid);
        let machine = TakerSwapStateMachine {
            ctx: storage.get_ctx(),
            storage,
            started_at: repr.started_at,
            lock_duration: repr.lock_duration,
            maker_coin: recreate_ctx.maker_coin,
            maker_volume: repr.maker_volume,
            taker_coin: recreate_ctx.taker_coin,
            taker_volume: repr.taker_volume,
            taker_premium,
            secret_hash_algo: repr.secret_hash_algo,
            conf_settings: repr.conf_settings,
            uuid,
            p2p_topic,
            p2p_keypair: super::swap_v2_common::p2p_keypair_from_repr(repr.p2p_keypair)?,
            taker_secret: repr.taker_secret.into(),
            maker_p2p_pubkey: repr.maker_p2p_pub.into(),
            require_maker_payment_confirm: V2_CONFIRMATION_ORDER_POLICY.taker_requires_maker_payment_confirm,
            require_maker_payment_spend_confirm: V2_CONFIRMATION_ORDER_POLICY
                .taker_requires_maker_payment_spend_confirm,
            swap_version: repr.swap_version,
            maker_payment_spend_headroom,
            taker_payment_fee_reservable,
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
    /// taker funding and payment, the swap topic, the inbox pinned to the maker's key, and the active-swap index.
    /// Every item is undone by `clean_up_context` (R59).
    fn init_additional_context(&mut self) {
        // The places of the taker funding and taker payment in the chain of unconfirmed transactions, without a
        // check of their own: the check at order matching covers the swap (`super::chain_places`). Released in
        // `clean_up_context`.
        super::chain_places::forget_unfinished_swap(&self.ctx, &self.uuid);
        self.taker_coin.reserve_chain_places(*self.uuid.as_bytes(), 2);
        crate::mm2::lp_network::subscribe_to_topic_if_connected(&self.ctx, self.p2p_topic.clone());
        let swap_info = ActiveSwapV2Info {
            uuid: self.uuid,
            maker_coin: self.maker_coin.ticker().into(),
            taker_coin: self.taker_coin.ticker().into(),
            swap_type: SwapV2Type::TakerV2,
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
        // (here `maker_p2p_pub`) is not a valid 33-byte point, with the parse failure
        // of CRD ch.52 R9 (fifth case; §52.10A item 7.6), using the same parser as
        // this line. A malformed key therefore never reaches this `.expect()`.
        let accept_from = secp256k1::PublicKey::from_slice(&self.maker_p2p_pubkey)
            .expect("maker_p2p_pubkey must be a valid 33-byte compressed pubkey");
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
        self.taker_coin.release_chain_places(self.uuid.as_bytes());
        super::chain_places::release_swap_places(&self.ctx, &self.uuid);
        if let Some(renewal) = self.lock_renewal.take() {
            renewal.abort();
        }
    }

    fn before_store(&mut self, event: &TakerSwapEvent) -> TransitionAnswer<Self::Error> {
        // Asked before `on_event`, so that a transition that is not stored changes nothing of the machine.
        answer_for_transition(
            event.stop_class(),
            self.wallet_send_failure.take(),
            self.ctx.is_stopping(),
        )
    }

    fn on_event(&mut self, event: &TakerSwapEvent) {
        match event {
            TakerSwapEvent::Initialized {
                taker_payment_fee,
                maker_payment_spend_headroom,
                taker_payment_fee_reservable,
                taker_premium,
                ..
            } => {
                self.taker_premium = taker_premium.clone();
                self.taker_payment_fee_reservable =
                    self::taker_payment_fee_reservable(taker_payment_fee, taker_payment_fee_reservable);
                self.reserve_taker_payment_volume();

                self.maker_payment_spend_headroom = maker_payment_spend_headroom.clone();
                self.reserve_maker_payment_spend_headroom();
            },
            // Both halves of R58's reservation die together: the payment being
            // broadcast is what both the volume and its send fee were held
            // against.
            TakerSwapEvent::TakerFundingSent { .. } => self.release_taker_payment_volume(),
            // The maker payment is ours now, so the fee to claim it is no longer
            // owed and its headroom is released (ch.52 R64).
            TakerSwapEvent::MakerPaymentSpent { .. } => self.release_maker_payment_spend_headroom(),
            TakerSwapEvent::Negotiated { .. }
            | TakerSwapEvent::TakerFundingRefundRequired { .. }
            | TakerSwapEvent::MakerPaymentAndFundingSpendPreimgReceived { .. }
            | TakerSwapEvent::TakerPaymentSent { .. }
            | TakerSwapEvent::TakerPaymentSentPreimageSendingSkipped { .. }
            | TakerSwapEvent::TakerPaymentRefundRequired { .. }
            | TakerSwapEvent::MakerPaymentConfirmed { .. }
            | TakerSwapEvent::TakerPaymentSpent { .. }
            | TakerSwapEvent::TakerFundingRefunded { .. }
            | TakerSwapEvent::TakerPaymentRefunded { .. }
            | TakerSwapEvent::Aborted { .. }
            | TakerSwapEvent::Completed => (),
        }
        // Send a notification to the swap status streamer about a new event.
        self.ctx
            .event_stream_manager
            .send_fn(&mm2_event_stream::StreamerId::SwapStatus, || {
                super::swap_events::SwapStatusEvent::TakerV2 {
                    uuid: self.uuid,
                    event: event.clone(),
                }
            })
            .ok();
    }

    fn on_kickstart_event(&mut self, event: TakerSwapEvent) {
        // The volume entry comes back only where the funding is still unsent, but
        // the headroom is owed for as long as the maker payment is unspent —
        // which is every resumable event but the spend itself. This is what the
        // legacy protocol reserves at the same points (ch.51 R55), and the two
        // answers have to agree.
        if !matches!(event, TakerSwapEvent::MakerPaymentSpent { .. }) {
            self.reserve_maker_payment_spend_headroom();
        }

        match event {
            // `self.taker_payment_fee_reservable` was already recovered from the
            // persisted `Initialized` event during `recreate_machine`, so the
            // volume reservation of R58 does not need to re-extract anything
            // from whichever of the two events below we are actually resuming
            // at.
            TakerSwapEvent::Initialized { .. } | TakerSwapEvent::Negotiated { .. } => {
                self.reserve_taker_payment_volume()
            },
            TakerSwapEvent::TakerFundingSent { .. }
            | TakerSwapEvent::TakerFundingRefundRequired { .. }
            | TakerSwapEvent::MakerPaymentAndFundingSpendPreimgReceived { .. }
            | TakerSwapEvent::TakerPaymentSent { .. }
            | TakerSwapEvent::TakerPaymentSentPreimageSendingSkipped { .. }
            | TakerSwapEvent::TakerPaymentRefundRequired { .. }
            | TakerSwapEvent::MakerPaymentConfirmed { .. }
            | TakerSwapEvent::TakerPaymentSpent { .. }
            | TakerSwapEvent::MakerPaymentSpent { .. }
            | TakerSwapEvent::TakerFundingRefunded { .. }
            | TakerSwapEvent::TakerPaymentRefunded { .. }
            | TakerSwapEvent::Aborted { .. }
            | TakerSwapEvent::Completed => (),
        }
    }
}

// InitialState / StorableState -----------------------------------------------

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> InitialState for Initialize<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for Initialized<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent {
        TakerSwapEvent::Initialized {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            taker_payment_fee: self.taker_payment_fee.clone(),
            maker_payment_spend_fee: self.maker_payment_spend_fee.clone(),
            maker_payment_spend_headroom: self.maker_payment_spend_headroom.clone(),
            taker_payment_fee_reservable: self.taker_payment_fee_reservable.clone(),
            taker_premium: self.taker_premium.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for Negotiated<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent {
        TakerSwapEvent::Negotiated {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            negotiation_data: self.negotiation_data.clone(),
            taker_payment_fee: self.taker_payment_fee.clone(),
            maker_payment_spend_fee: self.maker_payment_spend_fee.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for TakerFundingSent<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent {
        TakerSwapEvent::TakerFundingSent {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            negotiation_data: self.negotiation_data.clone(),
            taker_funding: self.taker_funding.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState
    for MakerPaymentAndFundingSpendPreimgReceived<M, T>
{
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent {
        TakerSwapEvent::MakerPaymentAndFundingSpendPreimgReceived {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            negotiation_data: self.negotiation_data.clone(),
            taker_funding: self.taker_funding.clone(),
            funding_spend_preimage: self.funding_spend_preimage.clone(),
            maker_payment: self.maker_payment.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for MakerPaymentConfirmed<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent {
        TakerSwapEvent::MakerPaymentConfirmed {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            negotiation_data: self.negotiation_data.clone(),
            taker_funding: self.taker_funding.clone(),
            funding_spend_preimage: self.funding_spend_preimage.clone(),
            maker_payment: self.maker_payment.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for TakerPaymentSent<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent {
        TakerSwapEvent::TakerPaymentSent {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            negotiation_data: self.negotiation_data.clone(),
            taker_payment: self.taker_payment.clone(),
            maker_payment: self.maker_payment.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState
    for TakerPaymentSentPreimageSendingSkipped<M, T>
{
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent {
        TakerSwapEvent::TakerPaymentSentPreimageSendingSkipped {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            negotiation_data: self.negotiation_data.clone(),
            taker_payment: self.taker_payment.clone(),
            maker_payment: self.maker_payment.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for TakerPaymentSpent<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent {
        TakerSwapEvent::TakerPaymentSpent {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            taker_payment_spend: self.taker_payment_spend.clone(),
            maker_payment: self.maker_payment.clone(),
            negotiation_data: self.negotiation_data.clone(),
            taker_payment: self.taker_payment.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for MakerPaymentSpent<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent {
        TakerSwapEvent::MakerPaymentSpent {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            maker_payment_spend: self.maker_payment_spend.clone(),
            negotiation_data: self.negotiation_data.clone(),
            taker_payment: self.taker_payment.clone(),
            maker_payment: self.maker_payment.clone(),
            taker_payment_spend: self.taker_payment_spend.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState
    for TakerFundingRefundRequired<M, T>
{
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent {
        TakerSwapEvent::TakerFundingRefundRequired {
            maker_coin_start_block: self.maker_coin_start_block,
            taker_coin_start_block: self.taker_coin_start_block,
            negotiation_data: self.negotiation_data.clone(),
            taker_funding: self.taker_funding.clone(),
            reason: self.reason.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState
    for TakerPaymentRefundRequired<M, T>
{
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent {
        TakerSwapEvent::TakerPaymentRefundRequired {
            taker_payment: self.taker_payment.clone(),
            negotiation_data: self.negotiation_data.clone(),
            reason: self.reason.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for TakerFundingRefunded<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent {
        TakerSwapEvent::TakerFundingRefunded {
            funding_tx: self.funding_tx.clone(),
            funding_tx_refund: self.funding_tx_refund.clone(),
            reason: self.reason.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for TakerPaymentRefunded<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent {
        TakerSwapEvent::TakerPaymentRefunded {
            taker_payment: self.taker_payment.clone(),
            taker_payment_refund: self.taker_payment_refund.clone(),
            reason: self.reason.clone(),
        }
    }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for Completed<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent { TakerSwapEvent::Completed }
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> StorableState for Aborted<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    fn get_event(&self) -> TakerSwapEvent {
        TakerSwapEvent::Aborted {
            reason: self.reason.clone(),
        }
    }
}

// State / LastState implementations ------------------------------------------

const MAX_STARTED_AT_DIFF: u64 = 60;

// Initialize → Initialized ----------------------------------------------

// Fetch start blocks, estimate fees, check balance.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for Initialize<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        let Initialize { premium_read, .. } = *self;
        // CRD ch.52 R12, R36: each failed read ends in `Aborted` with its own reason, whose text is the read's error.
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

        // The premium of the funding (`read_premium`), before anything is reserved or sent: the read the fresh start
        // handed over, which its room check counted, else a read made here. A failed read aborts with its own reason,
        // here after the two start-height reads, also when the fresh start made it.
        let premium_read = match premium_read {
            Some(read) => read,
            None => sm.read_premium().await,
        };
        sm.taker_premium = match premium_read {
            Ok(premium) => premium,
            Err(e) => {
                let reason = AbortReason::FailedToGetTakerFundingSpendFee(e);
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        // A dex fee that cannot be computed aborts before `Initialized`.
        let required = match sm.taker_start_required_amount() {
            Ok(required) => required,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to compute the dex fee: {}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        let stage = FeeApproxStage::StartSwap;
        // The send fee is estimated for the whole funding amount (volume, dex fee and premium), which is what
        // the taker funding's output holds, not for the volume alone.
        let taker_payment_trade_fee = match sm
            .taker_coin
            .get_sender_trade_fee(TradePreimageValue::Exact(required.to_decimal()), stage.clone())
            .await
        {
            Ok(f) => f,
            Err(e) => {
                let reason = AbortReason::FailedToGetTakerPaymentFee(e.into_inner().to_string());
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        let maker_payment_spend_trade_fee = match sm.maker_coin.get_receiver_trade_fee(stage).compat().await {
            Ok(f) => f,
            Err(e) => {
                let reason = AbortReason::FailedToGetMakerPaymentSpendFee(e.into_inner().to_string());
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        if let Err(e) = check_balance_for_v2_swap_start(
            &sm.ctx,
            &sm.uuid,
            &sm.taker_coin,
            required,
            taker_payment_trade_fee.clone(),
            &sm.maker_coin,
            maker_payment_spend_trade_fee.clone(),
        )
        .await
        {
            let reason = AbortReason::BalanceCheckFailure(e.into_inner().to_string());
            return Self::change_state(Aborted::new(reason), sm).await;
        }

        // Resolved here, where the coin's own descriptor is still available, and
        // stored next to the trade-fee objects as this project's additions.
        let maker_payment_spend_headroom = super::fee_reservable_amount(&maker_payment_spend_trade_fee);
        // Same resolution for our own payment's send fee (ch.52 R58, closing
        // V5): `taker_payment_trade_fee.coin` need not be the taker coin — an
        // ERC20 taker coin bills it to the platform coin — and only the
        // descriptor in hand right now says so.
        let taker_payment_fee_reservable = Some(super::fee_reservable_amount(&taker_payment_trade_fee));

        info!("Taker swap {} has successfully started", id_for_log(&sm.uuid));
        Self::change_state(
            Initialized::new(
                maker_coin_start_block,
                taker_coin_start_block,
                // CRD ch.52 §52.10A item 4: the coin's trade-fee answer, unchanged.
                taker_payment_trade_fee.into(),
                maker_payment_spend_trade_fee.into(),
                maker_payment_spend_headroom,
                taker_payment_fee_reservable,
                sm.taker_premium.clone(),
            ),
            sm,
        )
        .await
    }
}

// Initialized → Negotiated ----------------------------------------------

// Receive maker's negotiation, validate, respond with taker negotiation.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for Initialized<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        // Receive maker's negotiation message.
        let maker_negotiation = match super::recv_swap_v2_msg(
            sm.ctx.clone(),
            |store| store.maker_negotiation.take(),
            &sm.uuid,
            NEGOTIATION_TIMEOUT_SEC,
        )
        .await
        {
            Ok(msg) => msg,
            Err(e) => {
                warn!(
                    "Swap {}: failed to receive maker negotiation: {}",
                    id_for_log(&sm.uuid),
                    e
                );
                return Self::change_state(Aborted::new(AbortReason::NegotiationTimeout), sm).await;
            },
        };

        // Validate started_at difference.
        let started_at_diff = sm.started_at.abs_diff(maker_negotiation.started_at);
        if started_at_diff > MAX_STARTED_AT_DIFF {
            let reason = AbortReason::NegotiationFailed(format!(
                "started_at difference too large: {} > {}",
                started_at_diff, MAX_STARTED_AT_DIFF
            ));
            return Self::change_state(Aborted::new(reason), sm).await;
        }

        // Validate maker's secret hash length.
        if maker_negotiation.secret_hash.len() != 20 && maker_negotiation.secret_hash.len() != 32 {
            let reason = AbortReason::NegotiationFailed(format!(
                "Invalid maker secret hash length: {}",
                maker_negotiation.secret_hash.len()
            ));
            return Self::change_state(Aborted::new(reason), sm).await;
        }

        // Validate maker payment locktime: should be started_at + 2 * lock_duration.
        let expected_payment_locktime = sm.started_at + 2 * sm.lock_duration;
        if maker_negotiation.payment_locktime != expected_payment_locktime {
            let reason = AbortReason::NegotiationFailed(format!(
                "Unexpected maker payment locktime: got {}, expected {}",
                maker_negotiation.payment_locktime, expected_payment_locktime
            ));
            return Self::change_state(Aborted::new(reason), sm).await;
        }

        // Parse maker HTLC pubkeys (validates they're well-formed).
        if sm
            .maker_coin
            .parse_pubkey(&maker_negotiation.maker_coin_htlc_pub)
            .is_err()
        {
            let reason = AbortReason::NegotiationFailed("Invalid maker's maker-coin HTLC pubkey".into());
            return Self::change_state(Aborted::new(reason), sm).await;
        }
        let maker_taker_coin_pub = match sm.taker_coin.parse_pubkey(&maker_negotiation.taker_coin_htlc_pub) {
            Ok(pubkey) => pubkey,
            Err(_) => {
                let reason = AbortReason::NegotiationFailed("Invalid maker's taker-coin HTLC pubkey".into());
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        // The address the taker pays the maker at, checked before the taker answers, so that a maker whose address
        // the taker coin refuses never waits for a funding that does not come.
        if sm
            .taker_coin
            .maker_payout_address_v2(&maker_negotiation.taker_coin_address, &maker_taker_coin_pub)
            .is_err()
        {
            let reason = AbortReason::NegotiationFailed(MAKER_PAYOUT_ADDRESS_REFUSED.into());
            return Self::change_state(Aborted::new(reason), sm).await;
        }

        // Build and broadcast taker negotiation response.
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

        let taker_negotiation_msg = SwapMessage {
            inner: Some(swap_message::Inner::TakerNegotiation(TakerNegotiation {
                action: Some(taker_negotiation::Action::Continue(TakerNegotiationData {
                    started_at: sm.started_at,
                    funding_locktime: sm.taker_funding_locktime(),
                    payment_locktime: sm.taker_payment_locktime(),
                    taker_secret_hash: sm.taker_secret_hash().to_vec(),
                    maker_coin_htlc_pub: maker_coin_htlc_pub.to_vec(),
                    taker_coin_htlc_pub: taker_coin_htlc_pub.to_vec(),
                    maker_coin_swap_contract: sm.maker_coin.swap_contract_address().map(|b| b.0),
                    taker_coin_swap_contract: sm.taker_coin.swap_contract_address().map(|b| b.0),
                })),
            })),
            swap_uuid: sm.uuid.as_bytes().to_vec(),
        };

        let _abort_handle = super::broadcast_swap_v2_msg_every(
            sm.ctx.clone(),
            sm.p2p_topic.clone(),
            taker_negotiation_msg,
            super::NEGOTIATE_SEND_INTERVAL,
            sm.p2p_keypair,
        );

        // Wait for maker to acknowledge negotiation.
        let maker_negotiated = match super::recv_swap_v2_msg(
            sm.ctx.clone(),
            |store| store.maker_negotiated.take(),
            &sm.uuid,
            NEGOTIATION_TIMEOUT_SEC,
        )
        .await
        {
            Ok(msg) => msg,
            Err(e) => {
                warn!(
                    "Swap {}: failed to receive MakerNegotiated: {}",
                    id_for_log(&sm.uuid),
                    e
                );
                return Self::change_state(Aborted::new(AbortReason::NegotiationTimeout), sm).await;
            },
        };

        if !maker_negotiated.negotiated {
            let reason = AbortReason::MakerAborted(maker_negotiated.reason.unwrap_or_else(|| "unknown".into()));
            return Self::change_state(Aborted::new(reason), sm).await;
        }

        let negotiation_data = StoredTakerNegotiationData {
            maker_secret_hash: maker_negotiation.secret_hash.into(),
            maker_coin_htlc_pub: maker_negotiation.maker_coin_htlc_pub.into(),
            taker_coin_htlc_pub: maker_negotiation.taker_coin_htlc_pub.into(),
            maker_coin_swap_contract: maker_negotiation.maker_coin_swap_contract.map(Into::into),
            taker_coin_swap_contract: maker_negotiation.taker_coin_swap_contract.map(Into::into),
            maker_payment_locktime: maker_negotiation.payment_locktime,
            taker_coin_address: maker_negotiation.taker_coin_address,
        };

        Self::change_state(
            Negotiated::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                negotiation_data,
                self.taker_payment_fee.clone(),
                self.maker_payment_spend_fee.clone(),
            ),
            sm,
        )
        .await
    }
}

// Negotiated → TakerFundingSent -----------------------------------------

// Send taker funding transaction.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for Negotiated<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        // CRD ch.52 R4 and R8: a coin that saves first (only standard UTXO coins; other coins keep the plain send)
        // signs the funding once. The saved bytes are read before anything else of the state, and a funding saved by
        // an earlier run is broadcast again as it is.
        let saved = match swap_v2_signed_store::saved_taker_funding(&sm.ctx, &sm.uuid).await {
            Ok(saved) => saved,
            Err(e) => {
                warn!("Taker swap {}: {}", id_for_log(&sm.uuid), e);
                sm.wallet_send_failure = Some(WalletSendFailure::SavedSendsNotRead);
                let reason = AbortReason::InternalError(e);
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        let sent = match saved {
            Some(bytes) => {
                let taker_coin = &sm.taker_coin;
                let hash_of = |bytes: &[u8]| taker_coin.parse_tx(bytes).ok().map(|tx| hex::encode(tx.tx_hash().0));
                info!(
                    "Taker swap {}: the saved funding tx {} is sent again",
                    id_for_log(&sm.uuid),
                    hash_text(&bytes, &hash_of)
                );
                swap_v2_signed_store::send_saved_again(
                    bytes,
                    |bytes| async move { taker_coin.broadcast_saved_taker_funding(&bytes).await },
                    hash_of,
                )
                .await
            },
            None => {
                let unique_data = sm.unique_data();
                let taker_secret_hash = sm.taker_secret_hash();
                let taker_coin_htlc_pub = match sm.taker_coin.try_derive_htlc_pubkey_v2_bytes(&unique_data) {
                    Ok(pubkey) => pubkey,
                    Err(e) => {
                        let reason =
                            AbortReason::InternalError(format!("Failed to derive taker-coin V2 HTLC pubkey: {}", e));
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
                    &taker_coin_htlc_pub,
                );

                let funding_args = || SendTakerFundingArgs {
                    funding_time_lock: sm.taker_funding_locktime(),
                    payment_time_lock: sm.taker_payment_locktime(),
                    taker_secret_hash: &taker_secret_hash,
                    maker_secret_hash: &self.negotiation_data.maker_secret_hash,
                    maker_pub: &self.negotiation_data.taker_coin_htlc_pub,
                    dex_fee: &dex_fee,
                    premium_amount: sm.taker_premium.to_decimal(),
                    trading_amount: sm.taker_volume.to_decimal(),
                    swap_unique_data: &unique_data,
                };
                let taker_coin = &sm.taker_coin;
                let hash_of = |bytes: &[u8]| taker_coin.parse_tx(bytes).ok().map(|tx| hex::encode(tx.tx_hash().0));
                swap_v2_signed_store::first_send(
                    swap_v2_signed_store::taker_funding_save(&sm.ctx, sm.uuid),
                    |save| taker_coin.send_taker_funding_saved_first(funding_args(), save),
                    || taker_coin.send_taker_funding(funding_args()),
                    hash_of,
                )
                .await
            },
        };
        let funding_tx = match sent {
            swap_v2_signed_store::SendEnd::Sent(tx) => tx,
            swap_v2_signed_store::SendEnd::Failed { text, failure } => {
                sm.wallet_send_failure = Some(failure);
                let reason = AbortReason::FailedToSendPayment(format!("Failed to send taker funding: {text}"));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        info!(
            "Taker swap {}: funding tx sent: {:?}",
            id_for_log(&sm.uuid),
            funding_tx.tx_hash()
        );

        // The funding-info message is repeated by `TakerFundingSent` for its whole wait (CRD ch.52 R28, T21).
        Self::change_state(
            TakerFundingSent::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                self.negotiation_data.clone(),
                StoredTx::from_tx(&funding_tx),
            ),
            sm,
        )
        .await
    }
}

// TakerFundingSent → MakerPaymentAndFundingSpendPreimgReceived ----------

// Wait for maker's payment + funding-spend preimage.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for TakerFundingSent<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        // CRD ch.52 R28, T21: the funding-info message is repeated for the whole wait for the maker payment, also
        // after a resume at this state. The repeat ends when the handle is dropped, at the end of the state.
        let funding_info_msg = SwapMessage {
            inner: Some(swap_message::Inner::TakerFundingInfo(TakerFundingInfo {
                tx_bytes: self.taker_funding.tx_hex.0.clone(),
                next_step_instructions: None,
            })),
            swap_uuid: sm.uuid.as_bytes().to_vec(),
        };
        let _funding_info_repeat = super::broadcast_swap_v2_msg_two_phase(
            sm.ctx.clone(),
            sm.p2p_topic.clone(),
            funding_info_msg,
            sm.p2p_keypair,
        );

        let maker_payment_info = match super::recv_swap_v2_msg(
            sm.ctx.clone(),
            |store| store.maker_payment.take(),
            &sm.uuid,
            NEGOTIATION_TIMEOUT_SEC,
        )
        .await
        {
            Ok(msg) => msg,
            Err(e) => {
                warn!(
                    "Swap {}: did not receive maker payment info: {}",
                    id_for_log(&sm.uuid),
                    e
                );
                let reason = AbortReason::DidNotReceiveMakerPayment(e);
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };

        // Parse the maker payment tx.
        let maker_payment = match sm.maker_coin.parse_tx(&maker_payment_info.tx_bytes) {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::FailedToParseMakerPayment(format!("{:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };

        // Parse the funding spend preimage and signature.
        if let Err(e) = sm.taker_coin.parse_preimage(&maker_payment_info.funding_preimage_tx) {
            let reason = AbortReason::FailedToParseFundingSpendPreimg(format!("{:?}", e));
            return self.abort_to_funding_refund_required(reason, sm).await;
        }
        if let Err(e) = sm.taker_coin.parse_signature(&maker_payment_info.funding_preimage_sig) {
            let reason = AbortReason::FailedToParseFundingSpendSig(format!("{:?}", e));
            return self.abort_to_funding_refund_required(reason, sm).await;
        }

        let stored_preimage = StoredTxPreimage {
            preimage: maker_payment_info.funding_preimage_tx.clone().into(),
            signature: maker_payment_info.funding_preimage_sig.clone().into(),
        };

        Self::change_state(
            MakerPaymentAndFundingSpendPreimgReceived::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                self.negotiation_data.clone(),
                self.taker_funding.clone(),
                stored_preimage,
                // CRD ch.52 §52.10A item 4: the bytes and the identifier.
                StoredTx::from_tx(&maker_payment),
            ),
            sm,
        )
        .await
    }
}

// MakerPaymentAndFundingSpendPreimgReceived → (various) -----------------

// Validate maker payment, validate funding spend preimage, optionally confirm,
// then spend funding to create taker payment.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State
    for MakerPaymentAndFundingSpendPreimgReceived<M, T>
{
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        let unique_data = sm.unique_data();
        let taker_secret_hash = sm.taker_secret_hash();

        let maker_payment_tx = match sm.maker_coin.parse_tx(&self.maker_payment.tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::FailedToParseMakerPayment(format!("{:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };
        let taker_funding_tx = match sm.taker_coin.parse_tx(&self.taker_funding.tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse own funding tx: {:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };

        // Parse maker HTLC pubkeys for the validation call.
        let maker_maker_coin_pub = match sm.maker_coin.parse_pubkey(&self.negotiation_data.maker_coin_htlc_pub) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse maker's maker-coin pubkey: {:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };
        let maker_taker_coin_pub = match sm.taker_coin.parse_pubkey(&self.negotiation_data.taker_coin_htlc_pub) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse maker's taker-coin pubkey: {:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };

        // Step 1: Validate maker payment (offline semantic validation).
        let validate_args = ValidateMakerPaymentArgs {
            maker_payment_tx: &maker_payment_tx,
            time_lock: self.negotiation_data.maker_payment_locktime,
            taker_secret_hash: &taker_secret_hash,
            maker_secret_hash: &self.negotiation_data.maker_secret_hash,
            amount: sm.maker_volume.to_decimal(),
            maker_pub: &maker_maker_coin_pub,
            swap_unique_data: &unique_data,
        };
        if let Err(e) = sm.maker_coin.validate_maker_payment_v2(validate_args).await {
            let reason = AbortReason::MakerPaymentValidationFailed(format!("{:?}", e));
            return self.abort_to_funding_refund_required(reason, sm).await;
        }

        // Derive taker's own taker-coin pubkey.
        let taker_taker_coin_pub_bytes = match sm.taker_coin.try_derive_htlc_pubkey_v2_bytes(&unique_data) {
            Ok(pubkey) => pubkey,
            Err(e) => {
                let reason =
                    AbortReason::InternalError(format!("Failed to derive own taker-coin V2 HTLC pubkey: {}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };
        let taker_taker_coin_pub = match sm.taker_coin.parse_pubkey(&taker_taker_coin_pub_bytes) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse own taker-coin pubkey: {:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };

        // The dex fee of the swap, the same one the funding was built with: the taker payment holds the volume and its
        // total spend exactly.
        let dex_fee = match sm.taker_dex_fee() {
            Ok(dex_fee) => dex_fee,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to compute the dex fee: {}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };
        // Step 2: Validate funding spend preimage.
        let gen_funding_spend_args = GenTakerFundingSpendArgs {
            funding_tx: &taker_funding_tx,
            maker_pub: &maker_taker_coin_pub,
            taker_pub: &taker_taker_coin_pub,
            funding_time_lock: sm.taker_funding_locktime(),
            taker_secret_hash: &taker_secret_hash,
            taker_payment_time_lock: sm.taker_payment_locktime(),
            maker_secret_hash: &self.negotiation_data.maker_secret_hash,
            dex_fee: &dex_fee,
            trading_amount: sm.taker_volume.to_decimal(),
        };

        let preimage = match sm.taker_coin.parse_preimage(&self.funding_spend_preimage.preimage) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::FailedToParseFundingSpendPreimg(format!("{:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };
        let signature = match sm.taker_coin.parse_signature(&self.funding_spend_preimage.signature) {
            Ok(s) => s,
            Err(e) => {
                let reason = AbortReason::FailedToParseFundingSpendSig(format!("{:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };
        let preimage_with_sig = TxPreimageWithSig { preimage, signature };

        if let Err(e) = sm
            .taker_coin
            .validate_taker_funding_spend_preimage(&gen_funding_spend_args, &preimage_with_sig)
            .await
        {
            let reason = AbortReason::FundingSpendPreimageValidationFailed(format!("{:?}", e));
            return self.abort_to_funding_refund_required(reason, sm).await;
        }

        // The propagation gate on the maker payment (CRD ch.52 R29 item 3, R20), under either confirmation policy:
        // the funding is on chain, so a payment not seen in time leads to the funding refund.
        if let TxVisibility::NotVisible { .. } =
            tx_visibility_gate(&sm.maker_coin, &sm.uuid, &maker_payment_tx, now_ms, Timer::sleep).await
        {
            let (ticker, window) = (sm.maker_coin.ticker(), SWAP_TX_VISIBILITY_GRACE_SECS);
            warn!(
                "Taker swap {}: maker payment not seen on {ticker} in {window}s",
                id_for_log(&sm.uuid)
            );
            let reason =
                AbortReason::DidNotReceiveMakerPayment(format!("Maker payment not seen on {ticker} in {window}s"));
            return self.abort_to_funding_refund_required(reason, sm).await;
        }

        // Step 3: Optional confirmation gate for maker payment.
        if sm.require_maker_payment_confirm {
            // An undetermined read is repeated and never leads to a refund state; a confirmation that is read only
            // after such a wait and after the deadline is not acted on (CRD ch.51 R100 items 3 and 9). The funding
            // is the output at stake here, so the wait is bound by the funding locktime.
            let maker_payment_bytes = maker_payment_tx.tx_hex();
            let confirmation_end = UndeterminedWait::new(sm.taker_funding_locktime())
                .read_confirmation(
                    &sm.uuid,
                    sm.maker_coin.ticker(),
                    CappedRead::MakerPaymentConfirmation,
                    sm.maker_payment_conf_timeout(),
                    CONFIRMATION_POLL_SECS,
                    || now_ms() / 1000,
                    |wait_until| {
                        sm.maker_coin
                            .wait_for_confirmations(
                                &maker_payment_bytes,
                                confirmation_gate_confs(sm.conf_settings.maker_coin_confs),
                                sm.conf_settings.maker_coin_nota,
                                wait_until,
                                10,
                            )
                            .compat()
                    },
                )
                .await;
            match confirmation_end {
                ConfirmationEnd::Confirmed => (),
                ConfirmationEnd::NotConfirmed(e) => {
                    // The coin's error text may name a node; it goes to the debug log only (CRD ch.51 R80).
                    warn!("Swap {}: maker payment not confirmed in time", sm.uuid);
                    debug!("Swap {}: maker payment not confirmed in time: {}", sm.uuid, e);
                    let reason = AbortReason::MakerPaymentNotConfirmedInTime(e);
                    return self.abort_to_funding_refund_required(reason, sm).await;
                },
                ConfirmationEnd::BoundPassed(e) => {
                    let reason =
                        undetermined_cap_reason(CappedRead::MakerPaymentConfirmation, sm.maker_coin.ticker(), &e);
                    return Self::change_state(Aborted::new(reason), sm).await;
                },
            }
            info!(
                "Swap {}: maker payment confirmed, proceeding to spend funding",
                id_for_log(&sm.uuid)
            );
        }

        // Step 4: Spend funding → create taker payment.
        let taker_payment_tx = match sm
            .taker_coin
            .sign_and_send_taker_funding_spend(&preimage_with_sig, &gen_funding_spend_args, &unique_data)
            .await
        {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::FailedToSendPayment(format!("Failed to send taker payment: {:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };
        let taker_payment_bytes = StoredTx::from_tx(&taker_payment_tx);
        info!(
            "Taker swap {}: taker payment sent: {:?}",
            id_for_log(&sm.uuid),
            taker_payment_tx.tx_hash()
        );

        if sm.taker_coin.skip_taker_payment_spend_preimage() {
            Self::change_state(
                TakerPaymentSentPreimageSendingSkipped::new(
                    self.maker_coin_start_block,
                    self.taker_coin_start_block,
                    self.negotiation_data.clone(),
                    taker_payment_bytes,
                    self.maker_payment.clone(),
                ),
                sm,
            )
            .await
        } else {
            Self::change_state(
                TakerPaymentSent::new(
                    self.maker_coin_start_block,
                    self.taker_coin_start_block,
                    self.negotiation_data.clone(),
                    taker_payment_bytes,
                    self.maker_payment.clone(),
                ),
                sm,
            )
            .await
        }
    }
}

// MakerPaymentConfirmed → TakerPaymentSent (deferred funding spend) -----

// Maker payment already confirmed in prior state; now spend funding.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for MakerPaymentConfirmed<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        let unique_data = sm.unique_data();
        let taker_secret_hash = sm.taker_secret_hash();

        let taker_funding_tx = match sm.taker_coin.parse_tx(&self.taker_funding.tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse own funding tx: {:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };
        let maker_taker_coin_pub = match sm.taker_coin.parse_pubkey(&self.negotiation_data.taker_coin_htlc_pub) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse maker's taker-coin pubkey: {:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };
        let taker_taker_coin_pub_bytes = match sm.taker_coin.try_derive_htlc_pubkey_v2_bytes(&unique_data) {
            Ok(pubkey) => pubkey,
            Err(e) => {
                let reason =
                    AbortReason::InternalError(format!("Failed to derive own taker-coin V2 HTLC pubkey: {}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };
        let taker_taker_coin_pub = match sm.taker_coin.parse_pubkey(&taker_taker_coin_pub_bytes) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse own taker-coin pubkey: {:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };

        // The dex fee of the swap, the same one the funding was built with: the taker payment holds the volume and its
        // total spend exactly.
        let dex_fee = match sm.taker_dex_fee() {
            Ok(dex_fee) => dex_fee,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to compute the dex fee: {}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };
        let gen_funding_spend_args = GenTakerFundingSpendArgs {
            funding_tx: &taker_funding_tx,
            maker_pub: &maker_taker_coin_pub,
            taker_pub: &taker_taker_coin_pub,
            funding_time_lock: sm.taker_funding_locktime(),
            taker_secret_hash: &taker_secret_hash,
            taker_payment_time_lock: sm.taker_payment_locktime(),
            maker_secret_hash: &self.negotiation_data.maker_secret_hash,
            dex_fee: &dex_fee,
            trading_amount: sm.taker_volume.to_decimal(),
        };

        let preimage = match sm.taker_coin.parse_preimage(&self.funding_spend_preimage.preimage) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse preimage: {:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };
        let signature = match sm.taker_coin.parse_signature(&self.funding_spend_preimage.signature) {
            Ok(s) => s,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse signature: {:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };
        let preimage_with_sig = TxPreimageWithSig { preimage, signature };

        let taker_payment_tx = match sm
            .taker_coin
            .sign_and_send_taker_funding_spend(&preimage_with_sig, &gen_funding_spend_args, &unique_data)
            .await
        {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::FailedToSendPayment(format!("Failed to send taker payment: {:?}", e));
                return self.abort_to_funding_refund_required(reason, sm).await;
            },
        };
        let taker_payment_bytes = StoredTx::from_tx(&taker_payment_tx);
        info!(
            "Taker swap {}: taker payment sent (post-confirm): {:?}",
            id_for_log(&sm.uuid),
            taker_payment_tx.tx_hash()
        );

        if sm.taker_coin.skip_taker_payment_spend_preimage() {
            Self::change_state(
                TakerPaymentSentPreimageSendingSkipped::new(
                    self.maker_coin_start_block,
                    self.taker_coin_start_block,
                    self.negotiation_data.clone(),
                    taker_payment_bytes,
                    self.maker_payment.clone(),
                ),
                sm,
            )
            .await
        } else {
            Self::change_state(
                TakerPaymentSent::new(
                    self.maker_coin_start_block,
                    self.taker_coin_start_block,
                    self.negotiation_data.clone(),
                    taker_payment_bytes,
                    self.maker_payment.clone(),
                ),
                sm,
            )
            .await
        }
    }
}

// TakerPaymentSent → TakerPaymentSpent ----------------------------------

/// Searches for the maker's spend of the taker payment until the taker payment locktime (CRD ch.52 R31). An
/// undetermined search is never read as "the maker did not spend": it is repeated every ten seconds, also past the
/// locktime, up to the bound of the wait (CRD ch.51 R100 items 3 and 9). A search after an undetermined answer is
/// given a `wait_until` that has not passed, so the coin searches before it can answer "timed out"; a "timed out"
/// answer is then a search that found no spend after the locktime.
async fn await_taker_payment_spend<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>(
    sm: &TakerSwapStateMachine<M, T>,
    taker_payment_tx: &T::Tx,
    from_block: u64,
) -> ReadEnd<T::Tx, MmError<FindPaymentSpendError>> {
    let locktime = sm.taker_payment_locktime();
    UndeterminedWait::new(locktime)
        .read(
            &sm.uuid,
            sm.taker_coin.ticker(),
            CappedRead::TakerPaymentSpendSearch,
            CONFIRMATION_POLL_SECS,
            || now_ms() / 1000,
            |min_wait_until| {
                sm.taker_coin.find_taker_payment_spend_tx(
                    taker_payment_tx,
                    from_block,
                    coin_wait_until(locktime, min_wait_until),
                )
            },
        )
        .await
}

/// The fixed text of the taker's abort when its coin refuses the taker-coin address the maker sent in its negotiation:
/// at negotiation in `NegotiationFailed`, at the spend preimage in `FailedToParseAddress`. It never contains the
/// value.
pub(super) const MAKER_PAYOUT_ADDRESS_REFUSED: &str = "the taker coin refuses the maker's taker-coin address";

/// The `maker_address` of the taker's spend preimage: `negotiated`, the taker-coin address the maker sent in its
/// negotiation, as the taker coin maps it with `maker_pub`, the maker's taker-coin public key
/// ([`TakerCoinSwapOpsV2::maker_payout_address_v2`]). The taker's own address is never used there.
///
/// # Errors
///
/// `FailedToParseAddress` with [`MAKER_PAYOUT_ADDRESS_REFUSED`] when the coin refuses the value.
pub(super) fn maker_payout_address<T: TakerCoinSwapOpsV2>(
    taker_coin: &T,
    negotiated: &str,
    maker_pub: &T::Pubkey,
) -> Result<T::Address, AbortReason> {
    taker_coin
        .maker_payout_address_v2(negotiated, maker_pub)
        .map_err(|_| AbortReason::FailedToParseAddress(MAKER_PAYOUT_ADDRESS_REFUSED.to_owned()))
}

// Generate and broadcast taker payment spend preimage, then wait for maker
// to spend taker payment (revealing the maker secret).

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for TakerPaymentSent<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        let unique_data = sm.unique_data();

        let taker_payment_tx = match sm.taker_coin.parse_tx(&self.taker_payment.tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse own payment tx: {:?}", e));
                return self.abort_to_payment_refund_required(reason, sm).await;
            },
        };
        let maker_taker_coin_pub = match sm.taker_coin.parse_pubkey(&self.negotiation_data.taker_coin_htlc_pub) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse maker's taker-coin pubkey: {:?}", e));
                return self.abort_to_payment_refund_required(reason, sm).await;
            },
        };
        let taker_taker_coin_pub_bytes = match sm.taker_coin.try_derive_htlc_pubkey_v2_bytes(&unique_data) {
            Ok(pubkey) => pubkey,
            Err(e) => {
                let reason =
                    AbortReason::InternalError(format!("Failed to derive own taker-coin V2 HTLC pubkey: {}", e));
                return self.abort_to_payment_refund_required(reason, sm).await;
            },
        };
        let taker_taker_coin_pub = match sm.taker_coin.parse_pubkey(&taker_taker_coin_pub_bytes) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse own taker-coin pubkey: {:?}", e));
                return self.abort_to_payment_refund_required(reason, sm).await;
            },
        };
        // A record resumed from before the check at negotiation may carry a value the coin refuses.
        let maker_address = match maker_payout_address(
            &sm.taker_coin,
            &self.negotiation_data.taker_coin_address,
            &maker_taker_coin_pub,
        ) {
            Ok(address) => address,
            Err(reason) => return self.abort_to_payment_refund_required(reason, sm).await,
        };
        let net_config = match mm2_net_config::net_config_for(sm.ctx.netid()) {
            Some(cfg) => cfg,
            None => {
                let reason = AbortReason::InternalError(format!("No net config for netid {}", sm.ctx.netid()));
                return self.abort_to_payment_refund_required(reason, sm).await;
            },
        };
        let dex_fee = super::compute_dex_fee_v2_with_taker_pubkey_from_coin(
            net_config,
            &sm.taker_coin,
            sm.maker_coin.ticker(),
            &sm.taker_volume,
            &taker_taker_coin_pub_bytes,
        );

        let gen_spend_args = GenTakerPaymentSpendArgs {
            taker_tx: &taker_payment_tx,
            time_lock: sm.taker_payment_locktime(),
            maker_secret_hash: &self.negotiation_data.maker_secret_hash,
            maker_pub: &maker_taker_coin_pub,
            maker_address: &maker_address,
            taker_pub: &taker_taker_coin_pub,
            dex_fee: &dex_fee,
            premium_amount: sm.taker_premium.to_decimal(),
            trading_amount: sm.taker_volume.to_decimal(),
            dex_fee_addr_raw_pubkey: net_config.dex_fee_addr_raw_pubkey(),
        };

        // Generate taker payment spend preimage.
        let preimage_result = match sm
            .taker_coin
            .gen_taker_payment_spend_preimage(&gen_spend_args, &unique_data)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let reason = AbortReason::FailedToGenerateSpendPreimage(format!("{:?}", e));
                return self.abort_to_payment_refund_required(reason, sm).await;
            },
        };

        // Broadcast preimage via P2P so maker can spend taker payment.
        let preimage_msg = SwapMessage {
            inner: Some(swap_message::Inner::TakerPaymentSpendPreimage(
                TakerPaymentSpendPreimage {
                    signature: preimage_result.signature.to_bytes().to_vec(),
                    tx_preimage: preimage_result.preimage.to_bytes().to_vec(),
                },
            )),
            swap_uuid: sm.uuid.as_bytes().to_vec(),
        };
        let _abort_handle =
            super::broadcast_swap_v2_msg_two_phase(sm.ctx.clone(), sm.p2p_topic.clone(), preimage_msg, sm.p2p_keypair);

        // Wait for maker to spend taker payment (reveals maker secret).
        match await_taker_payment_spend(sm, &taker_payment_tx, self.maker_coin_start_block).await {
            ReadEnd::Answer(spend_tx) => {
                let spend_tx_bytes = StoredTx::from_tx(&spend_tx);
                info!("Taker swap {}: taker payment spent by maker", id_for_log(&sm.uuid));
                Self::change_state(
                    TakerPaymentSpent::new(
                        self.maker_coin_start_block,
                        self.taker_coin_start_block,
                        spend_tx_bytes,
                        self.maker_payment.clone(),
                        self.negotiation_data.clone(),
                        self.taker_payment.clone(),
                    ),
                    sm,
                )
                .await
            },
            ReadEnd::Failed(e) => {
                warn!(
                    "Swap {}: maker did not spend taker payment in time: {:?}",
                    id_for_log(&sm.uuid),
                    e
                );
                let reason = AbortReason::MakerDidNotSpendInTime(format!("{:?}", e));
                self.abort_to_payment_refund_required(reason, sm).await
            },
            ReadEnd::BoundPassed(e) => {
                let reason = undetermined_cap_reason(CappedRead::TakerPaymentSpendSearch, sm.taker_coin.ticker(), &e);
                Self::change_state(Aborted::new(reason), sm).await
            },
        }
    }
}

// TakerPaymentSentPreimageSendingSkipped → TakerPaymentSpent ------------

// EVM/contract coins: skip preimage, just poll for maker spend.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State
    for TakerPaymentSentPreimageSendingSkipped<M, T>
{
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        info!(
            "Taker swap {}: skipped generation of taker payment spend preimage (coin does not require it)",
            id_for_log(&sm.uuid)
        );

        let taker_payment_tx = match sm.taker_coin.parse_tx(&self.taker_payment.tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse own payment tx: {:?}", e));
                return self.abort_to_payment_refund_required(reason, sm).await;
            },
        };

        // Wait for maker to spend taker payment.
        match await_taker_payment_spend(sm, &taker_payment_tx, self.maker_coin_start_block).await {
            ReadEnd::Answer(spend_tx) => {
                let spend_tx_bytes = StoredTx::from_tx(&spend_tx);
                info!(
                    "Taker swap {}: taker payment spent by maker (preimage skipped)",
                    id_for_log(&sm.uuid)
                );
                Self::change_state(
                    TakerPaymentSpent::new(
                        self.maker_coin_start_block,
                        self.taker_coin_start_block,
                        spend_tx_bytes,
                        self.maker_payment.clone(),
                        self.negotiation_data.clone(),
                        self.taker_payment.clone(),
                    ),
                    sm,
                )
                .await
            },
            ReadEnd::Failed(e) => {
                warn!(
                    "Swap {}: maker did not spend taker payment in time: {:?}",
                    id_for_log(&sm.uuid),
                    e
                );
                let reason = AbortReason::MakerDidNotSpendInTime(format!("{:?}", e));
                self.abort_to_payment_refund_required(reason, sm).await
            },
            ReadEnd::BoundPassed(e) => {
                let reason = undetermined_cap_reason(CappedRead::TakerPaymentSpendSearch, sm.taker_coin.ticker(), &e);
                Self::change_state(Aborted::new(reason), sm).await
            },
        }
    }
}

// TakerPaymentSpent → MakerPaymentSpent ---------------------------------

// Extract maker secret from taker payment spend tx, then spend maker payment.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for TakerPaymentSpent<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        let unique_data = sm.unique_data();
        let taker_secret_hash = sm.taker_secret_hash();

        let spend_tx = match sm.taker_coin.parse_tx(&self.taker_payment_spend.tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse taker payment spend tx: {:?}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        // Extract the maker secret that was revealed when maker spent the taker payment.
        let maker_secret = match sm
            .taker_coin
            .extract_secret_v2(&self.negotiation_data.maker_secret_hash, &spend_tx)
            .await
        {
            Ok(secret) => secret,
            Err(e) => {
                let reason = AbortReason::CouldNotExtractSecret(e.to_string());
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        // Now spend the maker payment using the extracted secret.
        let maker_payment_tx = match sm.maker_coin.parse_tx(&self.maker_payment.tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse maker payment tx: {:?}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        let maker_maker_coin_pub = match sm.maker_coin.parse_pubkey(&self.negotiation_data.maker_coin_htlc_pub) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse maker's maker-coin pubkey: {:?}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };

        let spend_args = SpendMakerPaymentArgs {
            maker_payment_tx: &maker_payment_tx,
            time_lock: self.negotiation_data.maker_payment_locktime,
            taker_secret_hash: &taker_secret_hash,
            maker_secret_hash: &self.negotiation_data.maker_secret_hash,
            maker_secret,
            maker_pub: &maker_maker_coin_pub,
            swap_unique_data: &unique_data,
            amount: sm.maker_volume.to_decimal(),
        };

        let maker_payment_spend_tx = match sm.maker_coin.spend_maker_payment_v2(spend_args).await {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::FailedToSpendMakerPayment(format!("{:?}", e));
                return Self::change_state(Aborted::new(reason), sm).await;
            },
        };
        let maker_payment_spend_bytes = StoredTx::from_tx(&maker_payment_spend_tx);
        info!(
            "Taker swap {}: maker payment spent: {:?}",
            id_for_log(&sm.uuid),
            maker_payment_spend_tx.tx_hash()
        );

        Self::change_state(
            MakerPaymentSpent::new(
                self.maker_coin_start_block,
                self.taker_coin_start_block,
                maker_payment_spend_bytes,
                self.negotiation_data.clone(),
                self.taker_payment.clone(),
                // CRD ch.52 §52.10A item 4: the reference members of this event, always written.
                Some(self.maker_payment.clone()),
                Some(self.taker_payment_spend.clone()),
            ),
            sm,
        )
        .await
    }
}

// MakerPaymentSpent → Completed -----------------------------------------

// Optionally wait for maker payment spend confirmation.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for MakerPaymentSpent<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        if sm.require_maker_payment_spend_confirm {
            // The claim of the maker payment is broadcast. Its care ends only when it is confirmed, when the maker's
            // refund of the maker payment is confirmed, or 30 days after the swap's last lock time (plan
            // `claim-care-by-chain-time`, Part A; CRD ch.52 R33). Nothing of the taker is refunded after it: the
            // maker's spend of the taker payment gave the secret.
            let machine: &TakerSwapStateMachine<M, T> = sm;
            let party = TakerOwnClaim {
                sm: machine,
                state: &self,
            };
            let last_lock = machine
                .taker_payment_locktime()
                .max(self.negotiation_data.maker_payment_locktime);
            let care_end = v2_claim_care_end(last_lock, CLAIM_WAIT_PACING.care_limit_secs);
            let claim = self.maker_payment_spend.tx_hex.clone();
            let end = care_for_v2_claim(&party, claim, care_end, CLAIM_WAIT_PACING).await;
            let hash = |claim: &BytesJson| maker_claim_tx_hash(&machine.maker_coin, claim);
            match taker_care_next(end, machine.maker_coin.ticker(), hash) {
                TakerCareNext::Completed => (),
                // Lost (the failed state of the claim, which names the maker's refund) or the 30 days: nothing is sent
                // after it.
                TakerCareNext::Aborted(reason) => return Self::change_state(Aborted::new(reason), sm).await,
            }
        }
        info!("Taker swap {} completed successfully", id_for_log(&sm.uuid));
        Self::change_state(Completed::new(), sm).await
    }
}

/// The hash of the claim `claim` on `coin`, as hex; its bytes as hex when they do not parse.
fn maker_claim_tx_hash<C: MmCoin + MakerCoinSwapOpsV2>(coin: &C, claim: &BytesJson) -> Result<String, String> {
    match coin.parse_tx(claim) {
        Ok(tx) => Ok(hex::encode(tx.tx_hash().0)),
        Err(_) => Err(hex::encode(&claim.0)),
    }
}

/// One look at the spend of `maker_payment_tx` from `maker_coin_start_block` (claim care by chain time, step A2), in
/// the form of the maker's look at the taker payment: `Some((false, refund))` for the maker's refund of it,
/// `Some((true, claim))` for a claim that carries the maker's secret of `maker_secret_hash`, `None` for a determined
/// "not spent", and an error when the look gives no answer (see [`taker_look_found`] and [`spend_search_error`]).
async fn look_at_maker_payment<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>(
    sm: &TakerSwapStateMachine<M, T>,
    maker_payment_tx: &M::Tx,
    maker_coin_start_block: u64,
    maker_secret_hash: &[u8],
) -> Result<Option<(bool, StoredTx)>, String> {
    let wait_until = now_ms() / 1000 + REFUND_LOOK_WINDOW_SECS;
    // The look reads the counterparty's payment: it stays strict, also inside a relaxing scope.
    let look = sm
        .maker_coin
        .find_maker_payment_spend_tx(maker_payment_tx, maker_coin_start_block, wait_until);
    match strict(look).await {
        Ok(spend) => {
            let is_refund = sm.maker_coin.is_maker_payment_refund_v2(&spend);
            let extracted = sm
                .maker_coin
                .extract_secret_from_spend(maker_secret_hash, &spend.tx_hex())
                .await;
            taker_look_found(is_refund, extracted, StoredTx::from_tx(&spend))
        },
        Err(e) => spend_search_error(&e),
    }
}

/// The taker's care of its claim of the maker payment, on the maker coin (`v2_claim_care.rs`).
struct TakerOwnClaim<'a, M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    sm: &'a TakerSwapStateMachine<M, T>,
    state: &'a MakerPaymentSpent<M, T>,
}

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> V2OwnClaim for TakerOwnClaim<'_, M, T> {
    fn care_uuid(&self) -> &Uuid { &self.sm.uuid }

    fn claimed_ticker(&self) -> &str { self.sm.maker_coin.ticker() }

    fn claim_hash(&self, claim: &BytesJson) -> String { claim_display(maker_claim_tx_hash(&self.sm.maker_coin, claim)) }

    async fn read_claim(&self, claim: &BytesJson, wait_until: u64) -> Result<(), String> {
        let confs = confirmation_gate_confs(self.sm.conf_settings.maker_coin_confs);
        let nota = self.sm.conf_settings.maker_coin_nota;
        self.sm
            .maker_coin
            .wait_for_confirmations(claim, confs, nota, wait_until, super::WAIT_CONFIRM_INTERVAL)
            .compat()
            .await
    }

    /// The look at the maker payment ([`look_at_maker_payment`]); a refund it finds is final with the swap's maker-coin
    /// confirmations, at least one. A record of this project's older version holds no maker payment in this event: it
    /// has no look, and its claim is sent again without one. A family whose coin cannot read the spend answers
    /// undetermined (the default of [`MakerCoinSwapOpsV2::find_maker_payment_spend_tx`]).
    async fn look_at_claimed_payment(&self, bound_secs: f64) -> V2ClaimLook {
        let sm = self.sm;
        let Some(stored) = self.state.maker_payment.as_ref() else {
            return V2ClaimLook::NoLook;
        };
        let maker_payment = match sm.maker_coin.parse_tx(&stored.tx_hex) {
            Ok(tx) => tx,
            Err(_) => return V2ClaimLook::Undetermined,
        };
        let look = Box::pin(look_at_maker_payment(
            sm,
            &maker_payment,
            self.state.maker_coin_start_block,
            &self.state.negotiation_data.maker_secret_hash,
        ));
        match look.timeout_secs(bound_secs).await {
            Ok(Ok(None)) => V2ClaimLook::Nothing,
            Ok(Ok(Some((true, claim)))) => V2ClaimLook::Claimed(claim.tx_hex),
            Ok(Ok(Some((false, refund)))) => {
                let confirmations = std::cmp::max(1, sm.conf_settings.maker_coin_confs);
                let until = now_ms() / 1000 + REFUND_LOOK_WINDOW_SECS;
                let read = sm.maker_coin.wait_for_confirmations(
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

    /// The maker coin's refund gate about the maker payment, with its lock time. A record of this project's older
    /// version holds no maker payment in this event: its gate counts as "not yet".
    async fn counterparty_can_refund(&self, bound_secs: f64) -> bool {
        let Some(maker_payment) = self.state.maker_payment.as_ref() else {
            return false;
        };
        let gate = self.sm.maker_coin.can_refund_htlc_of_payment(
            &maker_payment.tx_hex,
            &self.state.negotiation_data.maker_secret_hash,
            self.state.negotiation_data.maker_payment_locktime,
        );
        matches!(gate.timeout_secs(bound_secs).await, Ok(Ok(CanRefundHtlc::CanRefundNow)))
    }

    async fn broadcast_claim(&self, claim: &BytesJson) -> Result<String, String> {
        self.sm.maker_coin.send_raw_tx_bytes(claim).compat().await
    }

    async fn send_failed_claim_again(&self) -> Result<BytesJson, String> {
        send_claim_of_maker_payment_again(self.sm, &self.state.negotiation_data).await
    }
}

// TakerFundingRefundRequired → TakerFundingRefunded ---------------------

// Refund taker funding using taker's secret (no timelock needed).

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for TakerFundingRefundRequired<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        // The refund is broadcast only after the search for the spend of the funding answered "not spent"; it
        // takes the timelock branch once the funding locktime has passed (CRD ch.52 R34; ch.51 §51.6G R100).
        let mut undetermined_wait = UndeterminedWait::new(sm.taker_funding_locktime());
        // The scope of the attempts, and the one more attempt on one host's answer at the bound of the wait (CRD
        // ch.52, the status note of 2026-12-22 after R34, items 1 and 5).
        let mut one_host = OneHostTry::new();
        loop {
            let (read, text) = match within(one_host.scope_for_read(), self.refund_attempt(sm)).await {
                FundingRefundAttempt::Refunded(refund_tx) => {
                    let ticker = sm.taker_coin.ticker();
                    let sent = refund_sent_on_one_host(&sm.ctx, &sm.uuid, ticker, &mut one_host, &refund_tx).await;
                    if let Some(text) = sent {
                        let reason = AbortReason::TakerFundingRefundFailed(text);
                        return Self::change_state(Aborted::new(reason), sm).await;
                    }
                    log_refund_step(&sm.uuid, &format!("funding refunded: {:?}", refund_tx.tx_hash()));
                    let next = TakerFundingRefunded::new(
                        self.taker_funding.clone(),
                        StoredTx::from_tx(&refund_tx),
                        self.reason.clone(),
                    );
                    return Self::change_state(next, sm).await;
                },
                FundingRefundAttempt::FoundRefund(refund_tx) => {
                    log_refund_step(&sm.uuid, "the refund of the funding is on chain");
                    let next = TakerFundingRefunded::new(self.taker_funding.clone(), refund_tx, self.reason.clone());
                    return Self::change_state(next, sm).await;
                },
                FundingRefundAttempt::BecamePayment(taker_payment) => {
                    log_refund_step(
                        &sm.uuid,
                        "the funding was spent into the taker payment, which is refunded instead",
                    );
                    let next = TakerPaymentRefundRequired::new(
                        taker_payment,
                        self.negotiation_data.clone(),
                        self.reason.clone(),
                    );
                    return Self::change_state(next, sm).await;
                },
                FundingRefundAttempt::Wait(secs) => {
                    log_refund_step(
                        &sm.uuid,
                        &format!("waiting {} seconds for taker funding refund window", secs),
                    );
                    Timer::sleep(secs as f64).await;
                    continue;
                },
                FundingRefundAttempt::GateFailed(e) => {
                    log_refund_gate_failed(&sm.uuid, &e, REFUND_RETRY_SECS);
                    Timer::sleep(REFUND_RETRY_SECS as f64).await;
                    continue;
                },
                FundingRefundAttempt::RefundFailed(reason) => {
                    return Self::change_state(Aborted::new(reason), sm).await;
                },
                FundingRefundAttempt::SendFailed(failed) => {
                    let ticker = sm.taker_coin.ticker();
                    refund_send_failed_on_one_host(&sm.ctx, &sm.uuid, ticker, &mut one_host, &failed).await;
                    return Self::change_state(Aborted::new(failed.reason), sm).await;
                },
                FundingRefundAttempt::Unanswered(read, text) => (read, text),
            };
            let ticker = sm.taker_coin.ticker();
            let lock = sm.taker_funding_locktime();
            if waited_on_single_not_yet(&sm.ctx, &mut one_host, read, &sm.uuid, ticker, lock).await {
                continue;
            }
            if let Some(reason) =
                wait_after_unanswered(&mut undetermined_wait, &sm.uuid, ticker, read, &text, false).await
            {
                if one_more_attempt_at_bound(&mut one_host, true) {
                    continue;
                }
                return Self::change_state(Aborted::new(reason), sm).await;
            }
        }
    }
}

/// What one attempt of the taker's funding refund ended with.
pub(super) enum FundingRefundAttempt<Tx> {
    /// The refund was broadcast.
    Refunded(Tx),
    /// A refund of the funding is already on chain (its stored form).
    FoundRefund(StoredTx),
    /// The funding was spent into the taker payment (its stored form); that payment is refunded instead.
    BecamePayment(StoredTx),
    /// The refund gate asks to wait this many seconds.
    Wait(u64),
    /// The refund gate failed with an error that is not an undetermined read; it is retried.
    GateFailed(String),
    /// A read the refund rests on gave no answer the step may act on (the text is for the log only).
    Unanswered(CappedRead, String),
    /// The refund could not be built.
    RefundFailed(AbortReason),
    /// The send of the refund failed, with the transaction its error kept.
    SendFailed(Box<FailedRefundSend>),
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerFundingRefundRequired<M, T> {
    /// One attempt of the funding refund: the search for the spend of the funding, then, before the funding
    /// locktime, the refund that reveals the taker's own secret, and after it the refund gate and the timelock
    /// refund (CRD ch.52 R34; ch.51 §51.6G R100). The state repeats it; the manual recovery makes it once.
    ///
    /// The branch is decided before the first read. The attempt of the refund that reveals the secret runs strict,
    /// also inside a relaxing scope: it is never sent on one host's answer (CRD ch.52, the status note of 2026-12-22
    /// after R34, item 4).
    pub(super) async fn refund_attempt(&self, sm: &TakerSwapStateMachine<M, T>) -> FundingRefundAttempt<T::Tx> {
        let branch = funding_refund_branch(now_ms() / 1000, sm.taker_funding_locktime());
        on_funding_branch(&branch, self.refund_attempt_on(sm, &branch)).await
    }

    /// [`Self::refund_attempt`] on the decided `branch`.
    async fn refund_attempt_on(
        &self,
        sm: &TakerSwapStateMachine<M, T>,
        branch: &FundingRefundBranch,
    ) -> FundingRefundAttempt<T::Tx> {
        let unique_data = sm.unique_data();
        let taker_secret_hash = sm.taker_secret_hash();

        let funding_tx = match sm.taker_coin.parse_tx(&self.taker_funding.tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse own funding tx for refund: {:?}", e));
                return FundingRefundAttempt::RefundFailed(reason);
            },
        };
        match sm
            .taker_coin
            .search_for_taker_funding_spend(&funding_tx, self.taker_coin_start_block, &taker_secret_hash)
            .await
        {
            Ok(None) => (),
            Ok(Some(FundingTxSpend::RefundedTimelock(tx))) | Ok(Some(FundingTxSpend::RefundedSecret { tx, .. })) => {
                return FundingRefundAttempt::FoundRefund(StoredTx::from_tx(&tx))
            },
            Ok(Some(FundingTxSpend::TransferredToTakerPayment(tx))) => {
                return FundingRefundAttempt::BecamePayment(StoredTx::from_tx(&tx))
            },
            Err(e) => return FundingRefundAttempt::Unanswered(CappedRead::FundingRefundSearch, e.to_string()),
        }

        let after_locktime = *branch == FundingRefundBranch::Timelock;
        if after_locktime {
            match sm
                .taker_coin
                .can_refund_htlc(sm.taker_funding_locktime())
                .compat()
                .await
            {
                Ok(CanRefundHtlc::CanRefundNow) => (),
                Ok(CanRefundHtlc::HaveToWait(secs)) => return FundingRefundAttempt::Wait(secs),
                Err(e) if is_undetermined(&e) => {
                    return FundingRefundAttempt::Unanswered(CappedRead::FundingRefundGate, e)
                },
                Err(e) => return FundingRefundAttempt::GateFailed(e),
            }
        }

        let maker_taker_coin_pub = match sm.taker_coin.parse_pubkey(&self.negotiation_data.taker_coin_htlc_pub) {
            Ok(p) => p,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse maker's taker-coin pubkey: {:?}", e));
                return FundingRefundAttempt::RefundFailed(reason);
            },
        };
        let taker_coin_htlc_pub = match sm.taker_coin.try_derive_htlc_pubkey_v2_bytes(&unique_data) {
            Ok(pubkey) => pubkey,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to derive taker-coin V2 HTLC pubkey: {}", e));
                return FundingRefundAttempt::RefundFailed(reason);
            },
        };
        let net_config = match mm2_net_config::net_config_for(sm.ctx.netid()) {
            Some(cfg) => cfg,
            None => {
                let reason = AbortReason::InternalError(format!("No net config for netid {}", sm.ctx.netid()));
                return FundingRefundAttempt::RefundFailed(reason);
            },
        };
        let dex_fee = super::compute_dex_fee_v2_with_taker_pubkey_from_coin(
            net_config,
            &sm.taker_coin,
            sm.maker_coin.ticker(),
            &sm.taker_volume,
            &taker_coin_htlc_pub,
        );

        let refunded = if after_locktime {
            let refund_args = RefundTakerPaymentArgs {
                payment_tx: &self.taker_funding.tx_hex,
                time_lock: sm.taker_funding_locktime(),
                maker_pub: &self.negotiation_data.taker_coin_htlc_pub,
                tx_type_with_secret_hash: SwapTxTypeWithSecretHash::TakerFunding {
                    taker_secret_hash: &taker_secret_hash,
                },
                swap_unique_data: &unique_data,
                watcher_reward: false,
                dex_fee: &dex_fee,
                premium_amount: sm.taker_premium.to_decimal(),
                trading_amount: sm.taker_volume.to_decimal(),
            };
            sm.taker_coin.refund_taker_funding_timelock(refund_args).await
        } else {
            let refund_args = RefundFundingSecretArgs {
                funding_tx: &funding_tx,
                funding_time_lock: sm.taker_funding_locktime(),
                payment_time_lock: sm.taker_payment_locktime(),
                maker_pubkey: &maker_taker_coin_pub,
                taker_secret: &sm.taker_secret,
                taker_secret_hash: &taker_secret_hash,
                maker_secret_hash: &self.negotiation_data.maker_secret_hash,
                dex_fee: &dex_fee,
                premium_amount: sm.taker_premium.to_decimal(),
                trading_amount: sm.taker_volume.to_decimal(),
                swap_unique_data: &unique_data,
                watcher_reward: false,
            };
            sm.taker_coin.refund_taker_funding_secret(refund_args).await
        };

        match refunded {
            Ok(refund_tx) => FundingRefundAttempt::Refunded(refund_tx),
            Err(e) => {
                error!("Swap {}: failed to refund taker funding: {:?}", id_for_log(&sm.uuid), e);
                FundingRefundAttempt::SendFailed(FailedRefundSend::of(&e, AbortReason::TakerFundingRefundFailed))
            },
        }
    }
}

// TakerPaymentRefundRequired → TakerPaymentRefunded ---------------------

// Wait for timelock, then refund taker payment.

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> State for TakerPaymentRefundRequired<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> StateResult<Self::StateMachine> {
        // The look before the refund reads the maker payment and the start blocks from the swap's saved events
        // (CRD ch.51 R31a); this state's own event does not hold them.
        let claim_inputs = match sm.storage.get_repr(sm.uuid).await {
            Ok(repr) => claim_inputs_from_history(&repr.events),
            Err(_) => None,
        };

        // Neither the gate nor the look is ever read as "refundable" while it gives no answer the step may act
        // on: the attempt is repeated up to the bound of the wait (CRD ch.51 R100 items 3 and 9).
        let mut undetermined_wait = UndeterminedWait::new(sm.taker_payment_locktime());
        // The scope of the attempts, and the one more attempt on one host's answer at the bound of the wait (CRD
        // ch.52, the status note of 2026-12-22 after R34, items 1 and 5).
        let mut one_host = OneHostTry::new();
        loop {
            let attempt = within(
                one_host.scope_for_read(),
                self.refund_attempt(sm, claim_inputs.as_ref()),
            );
            // Only a plain unanswered read may start the one more attempt at the bound; a spend without the secret
            // and saved events without the read's inputs end the step as before.
            let mut plain_unanswered = false;
            let (read, text, history_lacks_inputs) = match attempt.await {
                TakerRefundAttempt::Refunded(refund_tx) => {
                    let ticker = sm.taker_coin.ticker();
                    let sent = refund_sent_on_one_host(&sm.ctx, &sm.uuid, ticker, &mut one_host, &refund_tx).await;
                    if let Some(text) = sent {
                        let reason = AbortReason::TakerPaymentRefundFailed(text);
                        return Self::change_state(Aborted::new(reason), sm).await;
                    }
                    log_refund_step(&sm.uuid, &format!("taker payment refunded: {:?}", refund_tx.tx_hash()));
                    let next = TakerPaymentRefunded::new(
                        self.taker_payment.clone(),
                        StoredTx::from_tx(&refund_tx),
                        self.reason.clone(),
                    );
                    return Self::change_state(next, sm).await;
                },
                TakerRefundAttempt::Claimed {
                    inputs,
                    taker_payment_spend,
                } => {
                    log_refund_step(
                        &sm.uuid,
                        "the maker spent the taker payment, the maker payment is claimed instead of a refund",
                    );
                    let next = TakerPaymentSpent::new(
                        inputs.maker_coin_start_block,
                        inputs.taker_coin_start_block,
                        taker_payment_spend,
                        inputs.maker_payment,
                        self.negotiation_data.clone(),
                        self.taker_payment.clone(),
                    );
                    return Self::change_state(next, sm).await;
                },
                TakerRefundAttempt::Wait(secs) => {
                    log_refund_step(
                        &sm.uuid,
                        &format!("waiting {} seconds for taker payment refund window", secs),
                    );
                    Timer::sleep(secs as f64).await;
                    continue;
                },
                TakerRefundAttempt::GateFailed(e) => {
                    log_refund_gate_failed(&sm.uuid, &e, REFUND_RETRY_SECS);
                    Timer::sleep(REFUND_RETRY_SECS as f64).await;
                    continue;
                },
                TakerRefundAttempt::RefundFailed(reason) => {
                    return Self::change_state(Aborted::new(reason), sm).await;
                },
                TakerRefundAttempt::SendFailed(failed) => {
                    let ticker = sm.taker_coin.ticker();
                    refund_send_failed_on_one_host(&sm.ctx, &sm.uuid, ticker, &mut one_host, &failed).await;
                    return Self::change_state(Aborted::new(failed.reason), sm).await;
                },
                TakerRefundAttempt::Unanswered(read, text) => {
                    plain_unanswered = true;
                    (read, text, false)
                },
                TakerRefundAttempt::SpentWithoutSecret => {
                    (CappedRead::TakerRefundLook, SPEND_NOT_ACTED_ON.to_owned(), false)
                },
                TakerRefundAttempt::HistoryLacksInputs => {
                    (CappedRead::TakerRefundLook, HISTORY_LACKS_INPUTS.to_owned(), true)
                },
            };
            let ticker = sm.taker_coin.ticker();
            let lock = sm.taker_payment_locktime();
            if waited_on_single_not_yet(&sm.ctx, &mut one_host, read, &sm.uuid, ticker, lock).await {
                continue;
            }
            if let Some(reason) = wait_after_unanswered(
                &mut undetermined_wait,
                &sm.uuid,
                ticker,
                read,
                &text,
                history_lacks_inputs,
            )
            .await
            {
                if one_more_attempt_at_bound(&mut one_host, plain_unanswered) {
                    continue;
                }
                return Self::change_state(Aborted::new(reason), sm).await;
            }
        }
    }
}

/// The refund step a taker swap's manual recovery runs again (CRD ch.51 §51.6D, status note of 2026-11-24).
pub(super) enum RecoverableTakerRefund<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    /// The refund of the taker payment.
    Payment(TakerPaymentRefundRequired<M, T>),
    /// The refund of the taker funding.
    Funding(TakerFundingRefundRequired<M, T>),
}

/// The refund step of a taker swap whose last event is `Aborted` with the reason variant its refund step ends
/// with at the bound of its reads, right after the refund-required event of that step. Also the refund step that
/// holds the funds of a swap whose read outside a refund step ended at its bound, judged the same way by the event
/// before `Aborted` and the reason variant (docs/plans/v2-recovery-of-capped-endings.md): after `TakerPaymentSent`
/// or `TakerPaymentSentAndPreimageSendingSkipped` with `MakerDidNotSpendInTime`, the refund of the taker payment;
/// after `MakerPaymentAndFundingSpendPreimgReceived` with `MakerPaymentNotConfirmedInTime`, the refund of the taker
/// funding. Each of these states reaches `Aborted` with that variant only at the bound of its read, with its payment
/// or funding on chain; the step repeats every read it rests on. `None` for every other ending.
pub(super) fn recoverable_taker_refund<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>(
    events: &[TakerSwapEvent],
) -> Option<RecoverableTakerRefund<M, T>> {
    match events {
        [.., TakerSwapEvent::TakerPaymentSent {
            taker_payment,
            negotiation_data,
            ..
        }
        | TakerSwapEvent::TakerPaymentSentPreimageSendingSkipped {
            taker_payment,
            negotiation_data,
            ..
        }, TakerSwapEvent::Aborted {
            reason: reason @ AbortReason::MakerDidNotSpendInTime(_),
        }] => Some(RecoverableTakerRefund::Payment(TakerPaymentRefundRequired::new(
            taker_payment.clone(),
            negotiation_data.clone(),
            reason.clone(),
        ))),
        [.., TakerSwapEvent::MakerPaymentAndFundingSpendPreimgReceived {
            maker_coin_start_block,
            taker_coin_start_block,
            negotiation_data,
            taker_funding,
            ..
        }, TakerSwapEvent::Aborted {
            reason: reason @ AbortReason::MakerPaymentNotConfirmedInTime(_),
        }] => Some(RecoverableTakerRefund::Funding(TakerFundingRefundRequired::new(
            *maker_coin_start_block,
            *taker_coin_start_block,
            negotiation_data.clone(),
            taker_funding.clone(),
            reason.clone(),
        ))),
        [.., TakerSwapEvent::TakerPaymentRefundRequired {
            taker_payment,
            negotiation_data,
            reason,
        }, TakerSwapEvent::Aborted {
            reason: AbortReason::TakerPaymentRefundFailed(_),
        }] => Some(RecoverableTakerRefund::Payment(TakerPaymentRefundRequired::new(
            taker_payment.clone(),
            negotiation_data.clone(),
            reason.clone(),
        ))),
        [.., TakerSwapEvent::TakerFundingRefundRequired {
            maker_coin_start_block,
            taker_coin_start_block,
            negotiation_data,
            taker_funding,
            reason,
        }, TakerSwapEvent::Aborted {
            reason: AbortReason::TakerFundingRefundFailed(_),
        }] => Some(RecoverableTakerRefund::Funding(TakerFundingRefundRequired::new(
            *maker_coin_start_block,
            *taker_coin_start_block,
            negotiation_data.clone(),
            taker_funding.clone(),
            reason.clone(),
        ))),
        _ => None,
    }
}

/// `recover_funds_of_swap` for a taker swap of version two. A swap that ended at the bound of its refund step, or
/// at the bound of a read outside a refund step ([`recoverable_taker_refund`]), runs one attempt of the refund step
/// that holds its funds with fresh reads; it refunds only when every read gave an answer the refund may rest on. A
/// funding found spent into the taker payment goes on with one attempt of the refund of that payment. A swap at an
/// end of the care of its claim ([`taker_claim_care_end`]) is recovered when `claim_care` says so: the Lost end
/// answers that nothing is left, the 30-day end goes to [`recover_taker_claim_care_end`]. The answer is the RPC's
/// existing one; a swap with any other ending gets the RPC's existing "not recoverable" answer.
pub(super) async fn recover_taker_swap_v2<M, T>(
    uuid: Uuid,
    repr: TakerSwapDbRepr,
    storage: TakerSwapStorage,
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
    if let Some(end) = taker_claim_care_end::<M, T>(&repr.events) {
        return match (claim_care, end) {
            (ClaimCareRecovery::HeldOut, _) => ERR!("{}", NOT_RECOVERABLE_V2),
            (ClaimCareRecovery::Recovered, TakerClaimCareEnd::Lost) => {
                ERR!("{}", taker_nothing_left_answer(maker_coin.ticker(), None))
            },
            (ClaimCareRecovery::Recovered, TakerClaimCareEnd::AtLimit(spent)) => {
                recover_taker_claim_care_end(uuid, repr, storage, maker_coin, taker_coin, *spent).await
            },
        };
    }
    let step: RecoverableTakerRefund<M, T> = match recoverable_taker_refund(&repr.events) {
        Some(step) => step,
        None => return ERR!("{}", NOT_RECOVERABLE_V2),
    };
    let claim_inputs = claim_inputs_from_history(&repr.events);
    let mut repr = repr;
    repr.events.pop();
    let recreate_ctx = SwapRecreateCtx { maker_coin, taker_coin };
    let sm = match TakerSwapStateMachine::recreate_machine(uuid, storage, repr, recreate_ctx).await {
        Ok((machine, _)) => machine.into_inner(),
        Err(e) => return ERR!("{}", e),
    };
    let ticker = sm.taker_coin.ticker().to_owned();
    let refunded = |refund_tx: T::Tx| super::RecoveredSwap {
        action: super::RecoveredSwapAction::RefundedMyPayment,
        coin: ticker.clone(),
        transaction: refund_tx.into(),
    };
    let payment_state = match step {
        RecoverableTakerRefund::Payment(state) => state,
        RecoverableTakerRefund::Funding(state) => match state.refund_attempt(&sm).await {
            FundingRefundAttempt::Refunded(refund_tx) => return Ok(refunded(refund_tx)),
            FundingRefundAttempt::FoundRefund(_) => return ERR!("The taker funding on {} is already refunded", ticker),
            FundingRefundAttempt::BecamePayment(taker_payment) => {
                TakerPaymentRefundRequired::new(taker_payment, state.negotiation_data.clone(), state.reason.clone())
            },
            FundingRefundAttempt::Wait(secs) => {
                return ERR!(
                    "Too early to refund the taker funding on {}, wait {} seconds",
                    ticker,
                    secs
                )
            },
            FundingRefundAttempt::GateFailed(e) => {
                return ERR!("{}", recovery_unanswered_text(&ticker, Read::Gate, &e, "taker funding"))
            },
            FundingRefundAttempt::Unanswered(read, e) => {
                return ERR!(
                    "{}",
                    recovery_unanswered_text(&ticker, read.read_kind(), &e, "taker funding")
                )
            },
            FundingRefundAttempt::RefundFailed(reason) => return ERR!("{}", reason),
            FundingRefundAttempt::SendFailed(failed) => {
                failed.note_in(trace, &ticker);
                return ERR!("{}", failed.reason);
            },
        },
    };
    match payment_state.refund_attempt(&sm, claim_inputs.as_ref()).await {
        TakerRefundAttempt::Refunded(refund_tx) => Ok(refunded(refund_tx)),
        TakerRefundAttempt::Claimed {
            inputs,
            taker_payment_spend,
        } => {
            let claim = claim_maker_payment(
                &sm,
                &payment_state.negotiation_data,
                &inputs.maker_payment,
                &taker_payment_spend,
                Some(trace),
            )
            .await;
            match claim {
                Ok(claim_tx) => Ok(super::RecoveredSwap {
                    action: super::RecoveredSwapAction::SpentOtherPayment,
                    coin: sm.maker_coin.ticker().to_owned(),
                    transaction: claim_tx.into(),
                }),
                Err(e) => ERR!(
                    "The maker spent the taker payment on {}; the claim of the maker payment on {} failed: {}",
                    ticker,
                    sm.maker_coin.ticker(),
                    e
                ),
            }
        },
        TakerRefundAttempt::Wait(secs) => ERR!(
            "Too early to refund the taker payment on {}, wait {} seconds",
            ticker,
            secs
        ),
        TakerRefundAttempt::GateFailed(e) => {
            ERR!("{}", recovery_unanswered_text(&ticker, Read::Gate, &e, "taker payment"))
        },
        TakerRefundAttempt::Unanswered(read, e) => {
            ERR!(
                "{}",
                recovery_unanswered_text(&ticker, read.read_kind(), &e, "taker payment")
            )
        },
        TakerRefundAttempt::SpentWithoutSecret => ERR!("{}", taker_payment_already_refunded_text(&ticker)),
        TakerRefundAttempt::HistoryLacksInputs => {
            ERR!("{}", history_lacks_inputs_reason(CappedRead::TakerRefundLook, &ticker))
        },
        TakerRefundAttempt::RefundFailed(reason) => ERR!("{}", reason),
        // CRD ch.51 R101 item 3: the entry of the attempt holds the transaction the error of the send kept; the
        // answer keeps only the text of the error.
        TakerRefundAttempt::SendFailed(failed) => {
            failed.note_in(trace, &ticker);
            ERR!("{}", failed.reason)
        },
    }
}

/// The answer of the recovery when the taker payment on `ticker` is already refunded on chain; nothing is built.
fn taker_payment_already_refunded_text(ticker: &str) -> String {
    format!(
        "The taker payment on {ticker} is already spent and no maker secret was found in the spend; nothing is built"
    )
}

/// Sends the taker's claim of the maker payment again, after the coin reported the claim mined but failed. The
/// maker payment and the maker's spend of the taker payment come from the swap's saved events, and the secret is
/// taken from that spend only when its hash matches. Errors are for the debug log only.
async fn send_claim_of_maker_payment_again<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>(
    sm: &TakerSwapStateMachine<M, T>,
    negotiation_data: &StoredTakerNegotiationData,
) -> Result<BytesJson, String> {
    let repr = sm.storage.get_repr(sm.uuid).await.map_err(|e| e.to_string())?;
    let (maker_payment, taker_payment_spend) = repr
        .events
        .iter()
        .rev()
        .find_map(|event| match event {
            TakerSwapEvent::TakerPaymentSpent {
                maker_payment,
                taker_payment_spend,
                ..
            } => Some((maker_payment.clone(), taker_payment_spend.clone())),
            _ => None,
        })
        .ok_or(HISTORY_LACKS_INPUTS)?;
    let claim = claim_maker_payment(sm, negotiation_data, &maker_payment, &taker_payment_spend, None).await?;
    Ok(claim.tx_hex().into())
}

/// Claims the maker payment with the secret of the maker's spend of the taker payment, taken only when its hash
/// matches (CRD ch.52 R32). Errors are for the debug log or the recovery's answer. A recovery passes its `trace`, which
/// notes a send that ended with an error (CRD ch.51 R101).
async fn claim_maker_payment<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>(
    sm: &TakerSwapStateMachine<M, T>,
    negotiation_data: &StoredTakerNegotiationData,
    maker_payment: &StoredTx,
    taker_payment_spend: &StoredTx,
    trace: Option<&super::RecoveryStages>,
) -> Result<M::Tx, String> {
    let spend_tx = sm
        .taker_coin
        .parse_tx(&taker_payment_spend.tx_hex)
        .map_err(|e| format!("{:?}", e))?;
    let maker_secret = sm
        .taker_coin
        .extract_secret_v2(&negotiation_data.maker_secret_hash, &spend_tx)
        .await?;
    if secret_matches_hash(&maker_secret, &negotiation_data.maker_secret_hash) != Ok(true) {
        return Err(SPEND_NOT_ACTED_ON.to_owned());
    }
    let maker_payment_tx = sm
        .maker_coin
        .parse_tx(&maker_payment.tx_hex)
        .map_err(|e| format!("{:?}", e))?;
    let maker_pub = sm
        .maker_coin
        .parse_pubkey(&negotiation_data.maker_coin_htlc_pub)
        .map_err(|e| format!("{:?}", e))?;
    let unique_data = sm.unique_data();
    let taker_secret_hash = sm.taker_secret_hash();
    let spend_args = SpendMakerPaymentArgs {
        maker_payment_tx: &maker_payment_tx,
        time_lock: negotiation_data.maker_payment_locktime,
        taker_secret_hash: &taker_secret_hash,
        maker_secret_hash: &negotiation_data.maker_secret_hash,
        maker_secret,
        maker_pub: &maker_pub,
        swap_unique_data: &unique_data,
        amount: sm.maker_volume.to_decimal(),
    };
    sm.maker_coin.spend_maker_payment_v2(spend_args).await.map_err(|e| {
        if let Some(trace) = trace {
            trace.send_failed(
                super::RecoveredSwapAction::SpentOtherPayment,
                sm.maker_coin.ticker(),
                e.get_tx(),
            );
        }
        format!("{:?}", e)
    })
}

/// The values the taker's refund step reads from the swap's saved events, because the event of
/// `TakerPaymentRefundRequired` does not hold them: what the claim of the maker payment needs.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct ClaimInputs {
    pub(super) maker_coin_start_block: u64,
    pub(super) taker_coin_start_block: u64,
    pub(super) maker_payment: StoredTx,
}

/// An end of the taker's care of its claim in the saved events (claim care by chain time, step A2).
pub(super) enum TakerClaimCareEnd<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> {
    /// The 30-day end, with the state of the care rebuilt from its event.
    AtLimit(Box<MakerPaymentSpent<M, T>>),
    /// The Lost end: the maker's refund of the maker payment was confirmed before the claim.
    Lost,
}

/// The taker's end of the care of its claim in the saved events: `MakerPaymentSpent`, then `Aborted` with
/// `MakerPaymentSpendNotConfirmedInTime` and the text of the 30-day end ([`is_own_claim_care_limit_text`]) or of the
/// Lost end ([`is_taker_v2_claim_lost_text`]); `None` for every other ending.
pub(super) fn taker_claim_care_end<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2>(
    events: &[TakerSwapEvent],
) -> Option<TakerClaimCareEnd<M, T>> {
    match events {
        [.., TakerSwapEvent::MakerPaymentSpent {
            maker_coin_start_block,
            taker_coin_start_block,
            maker_payment_spend,
            negotiation_data,
            taker_payment,
            maker_payment,
            taker_payment_spend,
        }, TakerSwapEvent::Aborted {
            reason: AbortReason::MakerPaymentSpendNotConfirmedInTime(text),
        }] => {
            if is_own_claim_care_limit_text(text) {
                Some(TakerClaimCareEnd::AtLimit(Box::new(MakerPaymentSpent::new(
                    *maker_coin_start_block,
                    *taker_coin_start_block,
                    maker_payment_spend.clone(),
                    negotiation_data.clone(),
                    taker_payment.clone(),
                    maker_payment.clone(),
                    taker_payment_spend.clone(),
                ))))
            } else if is_taker_v2_claim_lost_text(text) {
                Some(TakerClaimCareEnd::Lost)
            } else {
                None
            }
        },
        _ => None,
    }
}

/// `recover_funds_of_swap` for a taker swap at the 30-day end of the care of its claim (plan `claim-care-by-chain-time`,
/// decision 18, on the model of CRD ch.51 T62). One strict look at the maker payment
/// ([`recover_claim_at_care_end`]): the claim on chain sends nothing; the maker's confirmed refund answers that
/// nothing of the taker is left; a determined "nothing spent it" broadcasts the recorded claim once; any other answer
/// sends nothing.
async fn recover_taker_claim_care_end<M, T>(
    uuid: Uuid,
    repr: TakerSwapDbRepr,
    storage: TakerSwapStorage,
    maker_coin: M,
    taker_coin: T,
    spent: MakerPaymentSpent<M, T>,
) -> Result<super::RecoveredSwap, String>
where
    M: MmCoin + MakerCoinSwapOpsV2,
    T: MmCoin + TakerCoinSwapOpsV2,
    M::Tx: Into<coins::TransactionEnum>,
{
    let mut repr = repr;
    repr.events.pop();
    let recreate_ctx = SwapRecreateCtx { maker_coin, taker_coin };
    let sm = match TakerSwapStateMachine::recreate_machine(uuid, storage, repr, recreate_ctx).await {
        Ok((machine, _)) => machine.into_inner(),
        Err(e) => return ERR!("{}", e),
    };
    let ticker = sm.maker_coin.ticker().to_owned();
    let claim = spent.maker_payment_spend.tx_hex.clone();
    let claim_tx = match sm.maker_coin.parse_tx(&claim) {
        Ok(tx) => tx,
        Err(_) => return ERR!("{}", claim_not_parsed_answer("maker payment", &ticker)),
    };
    let party = TakerOwnClaim { sm: &sm, state: &spent };
    match recover_claim_at_care_end(&party, &claim, CLAIM_WAIT_PACING.look_bound_secs).await {
        ClaimRecovery::OnChain { claim } => ERR!("{}", claim_on_chain_answer("maker payment", &ticker, &claim)),
        ClaimRecovery::RefundedFinal { refund } => ERR!("{}", taker_nothing_left_answer(&ticker, Some(&refund))),
        ClaimRecovery::RefundNotFinal { refund } => ERR!(
            "{}",
            refund_not_final_answer("maker", "maker payment", &ticker, &refund)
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
                claim_broadcast_refused_answer("maker payment", &ticker, &party.claim_hash(&claim))
            )
        },
        ClaimRecovery::Unanswered => ERR!("{}", claim_look_unanswered_answer("maker payment", &ticker)),
    }
}

/// Reads [`ClaimInputs`] from the latest saved event that holds them; `None` when no event does.
pub(super) fn claim_inputs_from_history(events: &[TakerSwapEvent]) -> Option<ClaimInputs> {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            TakerSwapEvent::MakerPaymentAndFundingSpendPreimgReceived {
                maker_coin_start_block,
                taker_coin_start_block,
                maker_payment,
                ..
            }
            | TakerSwapEvent::MakerPaymentConfirmed {
                maker_coin_start_block,
                taker_coin_start_block,
                maker_payment,
                ..
            }
            | TakerSwapEvent::TakerPaymentSent {
                maker_coin_start_block,
                taker_coin_start_block,
                maker_payment,
                ..
            }
            | TakerSwapEvent::TakerPaymentSentPreimageSendingSkipped {
                maker_coin_start_block,
                taker_coin_start_block,
                maker_payment,
                ..
            }
            | TakerSwapEvent::TakerPaymentSpent {
                maker_coin_start_block,
                taker_coin_start_block,
                maker_payment,
                ..
            } => Some(ClaimInputs {
                maker_coin_start_block: *maker_coin_start_block,
                taker_coin_start_block: *taker_coin_start_block,
                maker_payment: maker_payment.clone(),
            }),
            _ => None,
        })
        .filter(|inputs| !inputs.maker_payment.tx_hex.0.is_empty())
}

/// What one attempt of the taker's refund of the taker payment ended with.
pub(super) enum TakerRefundAttempt<Tx> {
    /// The refund was broadcast.
    Refunded(Tx),
    /// The maker's spend of the taker payment, proven by the secret hash, is on chain; the maker payment is
    /// claimed instead.
    Claimed {
        inputs: ClaimInputs,
        taker_payment_spend: StoredTx,
    },
    /// The refund gate asks to wait this many seconds.
    Wait(u64),
    /// The refund gate failed with an error that is not an undetermined read; it is retried as before.
    GateFailed(String),
    /// A read the refund rests on gave no answer the step may act on (the text is for the log only).
    Unanswered(CappedRead, String),
    /// The taker payment is spent and no maker secret was found in the spend: the step builds nothing. The
    /// state treats it as an unanswered look.
    SpentWithoutSecret,
    /// The look cannot run, because the saved events do not hold the maker payment or the start blocks.
    HistoryLacksInputs,
    /// The refund could not be built.
    RefundFailed(AbortReason),
    /// The send of the refund failed, with the transaction its error kept.
    SendFailed(Box<FailedRefundSend>),
}

impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> TakerPaymentRefundRequired<M, T> {
    /// One attempt of the refund step: the refund gate, the look at the taker payment for the maker's spend, and
    /// the refund only after a determined "not spent" (CRD ch.52 R34; ch.51 R31a, §51.6G R100). The state
    /// repeats it; the manual recovery makes it once.
    pub(super) async fn refund_attempt(
        &self,
        sm: &TakerSwapStateMachine<M, T>,
        claim_inputs: Option<&ClaimInputs>,
    ) -> TakerRefundAttempt<T::Tx> {
        let unique_data = sm.unique_data();
        let taker_secret_hash = sm.taker_secret_hash();

        match sm
            .taker_coin
            .can_refund_htlc(sm.taker_payment_locktime())
            .compat()
            .await
        {
            Ok(CanRefundHtlc::CanRefundNow) => (),
            Ok(CanRefundHtlc::HaveToWait(secs)) => return TakerRefundAttempt::Wait(secs),
            Err(e) if is_undetermined(&e) => return TakerRefundAttempt::Unanswered(CappedRead::TakerRefundGate, e),
            Err(e) => return TakerRefundAttempt::GateFailed(e),
        }

        let inputs = match claim_inputs {
            Some(inputs) => inputs,
            None => return TakerRefundAttempt::HistoryLacksInputs,
        };
        let taker_payment_tx = match sm.taker_coin.parse_tx(&self.taker_payment.tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to parse own payment tx: {:?}", e));
                return TakerRefundAttempt::RefundFailed(reason);
            },
        };
        let maker_secret_hash = &self.negotiation_data.maker_secret_hash;
        let wait_until = now_ms() / 1000 + REFUND_LOOK_WINDOW_SECS;
        let found = match sm
            .taker_coin
            .find_taker_payment_spend_tx(&taker_payment_tx, inputs.taker_coin_start_block, wait_until)
            .await
        {
            Ok(spend) => {
                let proven = match sm.taker_coin.extract_secret_v2(maker_secret_hash, &spend).await {
                    Ok(secret) => secret_matches_hash(&secret, maker_secret_hash) == Ok(true),
                    Err(_) => false,
                };
                Ok(Some((proven, StoredTx::from_tx(&spend))))
            },
            Err(e) => spend_search_error(&e),
        };
        let spent_without_secret = matches!(found, Ok(Some((false, _))));
        match judge_look(found, false) {
            Look::RefundGoesOn => (),
            Look::Claimed(taker_payment_spend) => {
                return TakerRefundAttempt::Claimed {
                    inputs: inputs.clone(),
                    taker_payment_spend,
                }
            },
            Look::Unanswered(_) if spent_without_secret => return TakerRefundAttempt::SpentWithoutSecret,
            Look::Unanswered(text) => return TakerRefundAttempt::Unanswered(CappedRead::TakerRefundLook, text),
        }

        let taker_coin_htlc_pub = match sm.taker_coin.try_derive_htlc_pubkey_v2_bytes(&unique_data) {
            Ok(pubkey) => pubkey,
            Err(e) => {
                let reason = AbortReason::InternalError(format!("Failed to derive taker-coin V2 HTLC pubkey: {}", e));
                return TakerRefundAttempt::RefundFailed(reason);
            },
        };
        let net_config = match mm2_net_config::net_config_for(sm.ctx.netid()) {
            Some(cfg) => cfg,
            None => {
                let reason = AbortReason::InternalError(format!("No net config for netid {}", sm.ctx.netid()));
                return TakerRefundAttempt::RefundFailed(reason);
            },
        };
        let dex_fee = super::compute_dex_fee_v2_with_taker_pubkey_from_coin(
            net_config,
            &sm.taker_coin,
            sm.maker_coin.ticker(),
            &sm.taker_volume,
            &taker_coin_htlc_pub,
        );
        let refund_args = RefundTakerPaymentArgs {
            payment_tx: &self.taker_payment.tx_hex,
            time_lock: sm.taker_payment_locktime(),
            maker_pub: &self.negotiation_data.taker_coin_htlc_pub,
            tx_type_with_secret_hash: SwapTxTypeWithSecretHash::TakerPaymentV2 {
                maker_secret_hash: &self.negotiation_data.maker_secret_hash,
                taker_secret_hash: &taker_secret_hash,
            },
            swap_unique_data: &unique_data,
            watcher_reward: false,
            dex_fee: &dex_fee,
            premium_amount: sm.taker_premium.to_decimal(),
            trading_amount: sm.taker_volume.to_decimal(),
        };

        match sm.taker_coin.refund_combined_taker_payment(refund_args).await {
            Ok(refund_tx) => TakerRefundAttempt::Refunded(refund_tx),
            Err(e) => {
                error!("Swap {}: failed to refund taker payment: {:?}", id_for_log(&sm.uuid), e);
                TakerRefundAttempt::SendFailed(FailedRefundSend::of(&e, AbortReason::TakerPaymentRefundFailed))
            },
        }
    }
}

// Terminal states -------------------------------------------------------

#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> LastState for TakerFundingRefunded<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> () {
        info!(
            "Taker swap {} ended: funding refunded ({})",
            id_for_log(&sm.uuid),
            self.reason
        );
    }
}
#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> LastState for TakerPaymentRefunded<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> () {
        info!(
            "Taker swap {} ended: taker payment refunded ({})",
            id_for_log(&sm.uuid),
            self.reason
        );
    }
}
#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> LastState for Completed<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> () {
        info!("Taker swap {} completed successfully", id_for_log(&sm.uuid));
    }
}
#[async_trait::async_trait]
impl<M: MmCoin + MakerCoinSwapOpsV2, T: MmCoin + TakerCoinSwapOpsV2> LastState for Aborted<M, T> {
    type StateMachine = TakerSwapStateMachine<M, T>;
    async fn on_changed(self: Box<Self>, sm: &mut Self::StateMachine) -> () {
        error!("Taker swap {} aborted: {}", id_for_log(&sm.uuid), self.reason);
    }
}

// Regression tests for CRD ch.52 D8 ------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    // `EthCoin` is used only as a compile-time type parameter (the states carry no
    // coin-typed field, only `PhantomData<(M, T)>`): it is real production code that
    // implements `MmCoin + MakerCoinSwapOpsV2 + TakerCoinSwapOpsV2`, but no coin
    // instance, network access, or mocking is needed to exercise `new`/`get_event`.
    use coins::eth::EthCoin;

    fn negotiation_data_for_test() -> StoredTakerNegotiationData {
        StoredTakerNegotiationData {
            maker_secret_hash: BytesJson::from(vec![1, 2]),
            maker_coin_htlc_pub: BytesJson::from(vec![3, 4]),
            taker_coin_htlc_pub: BytesJson::from(vec![5, 6]),
            maker_coin_swap_contract: None,
            taker_coin_swap_contract: None,
            maker_payment_locktime: 3000,
            taker_coin_address: "Raddress".into(),
        }
    }

    /// CRD ch.52 D8, state-field-scope half: `TakerPaymentSpent` and `MakerPaymentSpent`
    /// must carry the real `taker_payment` bytes forward, not drop them. Before the fix,
    /// neither state (nor `TakerSwapEvent::TakerPaymentSpent`/`::MakerPaymentSpent`) had a
    /// `taker_payment` field at all, so this test would not have compiled against the
    /// pre-fix code -- the strongest possible "fails before, passes after".
    #[test]
    fn taker_payment_survives_taker_payment_spent_and_maker_payment_spent_events() {
        let negotiation_data = negotiation_data_for_test();
        let real_taker_payment = StoredTx::with_fixed_hash(vec![0xEE, 0xAD, 0xBE, 0xEF]);

        let taker_payment_spent = TakerPaymentSpent::<EthCoin, EthCoin>::new(
            100,
            200,
            StoredTx::with_fixed_hash(vec![0x11]), // taker_payment_spend
            StoredTx::with_fixed_hash(vec![0xBB]), // maker_payment
            negotiation_data.clone(),
            real_taker_payment.clone(),
        );
        match taker_payment_spent.get_event() {
            TakerSwapEvent::TakerPaymentSpent { taker_payment, .. } => {
                assert_eq!(taker_payment, real_taker_payment);
            },
            other => panic!("unexpected event: {:?}", other),
        }

        let maker_payment_spent = MakerPaymentSpent::<EthCoin, EthCoin>::new(
            100,
            200,
            StoredTx::with_fixed_hash(vec![0x22]), // maker_payment_spend
            negotiation_data,
            real_taker_payment.clone(),
            Some(StoredTx::with_fixed_hash(vec![0xBB])),
            Some(StoredTx::with_fixed_hash(vec![0x11])),
        );
        match maker_payment_spent.get_event() {
            TakerSwapEvent::MakerPaymentSpent { taker_payment, .. } => {
                assert_eq!(
                    taker_payment, real_taker_payment,
                    "MakerPaymentSpent must retain the real taker_payment bytes (CRD ch.52 D8)"
                );
            },
            other => panic!("unexpected event: {:?}", other),
        }
    }

    /// CRD ch.52 D8: no state of the taker machine is built from empty payment bytes.
    #[test]
    fn taker_states_are_never_built_from_empty_payment_bytes() {
        let whole_file = include_str!("taker_swap_v2.rs");
        // Only the production code above this test module is inspected.
        let mod_tests_pos = whole_file.find("mod tests {").expect("this test module should exist");
        let source = &whole_file[..mod_tests_pos];
        assert!(!source.contains("BytesJson::default()"));
    }

    /// CRD ch.52 R33: after the claim of the maker payment is broadcast, `MakerPaymentSpent` ends in `Completed`
    /// or `Aborted` only. The transition markers are what `change_state` accepts, so a transition to a refund
    /// state from this state does not compile.
    #[test]
    fn maker_payment_spent_has_no_transition_to_a_refund_state() {
        fn accepts<Next: TransitionFrom<Prev>, Prev>() {}
        accepts::<Completed<EthCoin, EthCoin>, MakerPaymentSpent<EthCoin, EthCoin>>();
        accepts::<Aborted<EthCoin, EthCoin>, MakerPaymentSpent<EthCoin, EthCoin>>();

        let whole_file = include_str!("taker_swap_v2.rs");
        let mod_tests_pos = whole_file.find("mod tests {").expect("this test module should exist");
        let source: String = whole_file[..mod_tests_pos]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(!source.contains("TransitionFrom<MakerPaymentSpent<M, T>> for TakerPaymentRefundRequired<M, T>"));
        assert!(!source.contains("TransitionFrom<MakerPaymentSpent<M, T>> for TakerFundingRefundRequired<M, T>"));
    }

    /// CRD ch.51 R100 item 9: a state whose read stays undetermined until the bound of its wait ends in `Aborted`,
    /// and it keeps the transitions of its own rule for a determined read.
    #[test]
    fn states_that_wait_on_an_undetermined_read_can_end_in_aborted() {
        fn accepts<Next: TransitionFrom<Prev>, Prev>() {}
        type Abort = Aborted<EthCoin, EthCoin>;
        accepts::<Abort, MakerPaymentAndFundingSpendPreimgReceived<EthCoin, EthCoin>>();
        accepts::<Abort, TakerPaymentSent<EthCoin, EthCoin>>();
        accepts::<Abort, TakerPaymentSentPreimageSendingSkipped<EthCoin, EthCoin>>();
        accepts::<Abort, TakerPaymentRefundRequired<EthCoin, EthCoin>>();

        type FundingRefund = TakerFundingRefundRequired<EthCoin, EthCoin>;
        type PaymentRefund = TakerPaymentRefundRequired<EthCoin, EthCoin>;
        accepts::<FundingRefund, MakerPaymentAndFundingSpendPreimgReceived<EthCoin, EthCoin>>();
        accepts::<PaymentRefund, TakerPaymentSent<EthCoin, EthCoin>>();
        accepts::<PaymentRefund, TakerPaymentSentPreimageSendingSkipped<EthCoin, EthCoin>>();
    }

    /// The search for the spend of the taker payment is made at two places: the wait for the maker's spend, and
    /// the look of the refund attempt. The refund gate is read at two places: the refund attempts of the taker
    /// payment and of the funding. Both states of the search use the one wait.
    #[test]
    fn the_reads_before_a_refund_are_made_at_their_known_places() {
        let whole_file = include_str!("taker_swap_v2.rs");
        let mod_tests_pos = whole_file.find("mod tests {").expect("this test module should exist");
        let source = &whole_file[..mod_tests_pos];
        assert_eq!(source.matches(".find_taker_payment_spend_tx(").count(), 2);
        assert_eq!(source.matches(".can_refund_htlc(").count(), 2);
        assert_eq!(source.matches("await_taker_payment_spend(sm,").count(), 2);
    }

    /// A taker payment found spent without a maker secret is answered as already spent by the recovery, which
    /// builds nothing; the refund state keeps it as an unanswered look.
    #[test]
    fn a_spend_without_the_secret_is_answered_as_refunded_and_builds_nothing() {
        let text = taker_payment_already_refunded_text("BTC");
        assert!(
            text.contains("BTC") && text.contains("already spent") && !text.contains("refunded"),
            "{text}"
        );
        let whole_file = include_str!("taker_swap_v2.rs");
        let mod_tests_pos = whole_file.find("mod tests {").expect("this test module should exist");
        let source = &whole_file[..mod_tests_pos];
        assert_eq!(source.matches("TakerRefundAttempt::SpentWithoutSecret").count(), 3);
    }
}
