use super::check_balance::{check_base_coin_balance_for_swap, check_my_coin_balance_for_swap, CheckBalanceError,
                           CheckBalanceResult};
use super::display_amounts::{display_decimals, display_rounded_up, display_truncated, DisplayDecimals};
use super::evidence_wait::{chain_refund_overdue_text, clock_secs, maker_refund_cap_text, maker_refund_gate_cap_text,
                           non_final_retry_text, own_payment_claimed_text, refund_by_text, refund_in_text,
                           retry_while_undetermined, spend_in_text, undetermined_refund_deadline, with_fix_hint, Read,
                           WaitLog};
use super::kept_send_follow::{followed_send, kept_refund_is_held, tx_of_the_failure_event, wait_if_followed,
                              with_wait_end, FollowedStep, KeptSendEnd, KeptSendPacing, KEPT_SEND_PACING};
use super::legacy_claim_wait::{broadcast_recorded_claim, claim_care_limit_text, classify_claim_look,
                               maker_claim_ended_at_once, maker_claim_ended_at_once_text, own_payment_allows_claim,
                               recheck_confirmed_claim, secret_of_claim_again, send_legacy_claim, wait_for_own_claim,
                               ClaimLook, ClaimRecheck, ClaimWait, ClaimWaitEnd, ClaimWaitPacing, OwnClaim,
                               RecheckTexts, RecordedClaimSent, CLAIM_WAIT_PACING};
use super::lock_choice::{lock_choice_name, maker_payment_block_lock, taker_payment_block_lock,
                         MAKER_PAYMENT_LOCKTIME_MULTIPLIER};
use super::one_host_followup::{one_host_refund_text, OneHostTry};
use super::payment_retry::{PaymentRole, SavedPayment};
use super::pubkey_banning::ban_pubkey_on_failed_swap;
use super::recovery_record::{record_run_refund_failure, record_run_refund_on_one_host, record_run_send_failure};
use super::resumed_payment::{ask_after_failed_send, ask_already_sent_resumed, failed_send_undetermined_at_cap_text,
                             no_node_took_it_text, not_sent_after_bound_text, undetermined_at_cap_text,
                             FailedSendStep, FailedSendWait, PaymentQuestion, ResumedPaymentAnswer,
                             ResumedPaymentPacing, RESUMED_PAYMENT_PACING};
use super::signature_refusal::{say_refused_signature, with_signature_phrase};
use super::stale_tip_watch::{sleep_observing_tip, StaleTipWatch};
use super::swap_lock::{hand_over_if_lost, run_while_lock_held, LockOutcome, SwapLock, SwapLockOps};
use super::taker_swap::refund_is_final;
use super::trade_preimage::{TradePreimageRequest, TradePreimageRpcError, TradePreimageRpcResult};
use super::{already_sent_check_pubkey, check_held_htlc_key, derive_htlc_pubkeys, recover_within, recovery_key_pairs,
            resolve_recovery_htlc_key, restored_htlc_key_pair, select_secret_hash_algo, start_htlc_key_pair,
            swap_node_key_pair, validate_wire_pubkey, HtlcDetectionParams, PaymentOwner, RecoveryKeyRequest,
            RecoveryStage, RecoveryStages, RECOVER_FUNDS_TOTAL_BOUND};
use super::{broadcast_my_swap_status, broadcast_swap_message_every, check_other_coin_balance_for_swap,
            compute_dex_fee_with_taker_pubkey, get_locked_amount, payment_fee_as_reserved, recv_swap_msg, swap_topic,
            AtomicSwap, LockedAmount, MySwapInfo, NegotiationDataMsg, NegotiationDataV2, NegotiationDataV3,
            RecoveredSwap, RecoveredSwapAction, SavedSwap, SavedSwapIo, SavedTradeFee, SwapConfirmationsSettings,
            SwapError, SwapMsg, SwapsContext, TransactionIdentifier, WAIT_CONFIRM_INTERVAL};
use crate::mm2::lp_dispatcher::{DispatcherContext, LpEvents};
use crate::mm2::lp_network::subscribe_to_topic;
use crate::mm2::lp_ordermatch::{check_pre_trade_spend_safety, maker_min_for_check, order_claim_fee_limit,
                                raised_default_for_check, raised_default_min_volume_term, swap_key_mismatch,
                                untradable_coin_ticker, MakerOrderBuilder, OrderConfirmationsSettings};
use crate::mm2::lp_swap::{broadcast_p2p_tx_msg, retried_refund_rejection, tx_helper_topic, NON_FINAL_REFUND_RETRY_SECS};
use crate::mm2::MM_VERSION;
use coins::one_host_refund::{within, OneHostScope};
use coins::saved_payment::SwapPaymentArgs;
use coins::swap_evidence::{is_mined_and_failed, is_not_in_sent_state, is_undetermined};
use coins::{CanRefundHtlc, ClaimGasStep, DexFee, FeeApproxStage, FoundSwapTxSpend, LegacyClaimant, MmCoinEnum,
            OwnPaymentLook, PaymentBlockLock, PaymentInstructions, ReadMode, TradeFee, TradePreimageValue,
            TransactionEnum, TransactionErr, TransactionFut, ValidateFeeArgs, ValidatePaymentInput};
use common::custom_futures::FutureTimerExt;
use common::log::{debug, error, id_for_log, info, warn};
use common::mm_number::{BigDecimal, MmNumber};
use common::{bits256, executor::Timer, now_ms};
use crypto::privkey::SerializableSecp256k1Keypair;
use futures::{compat::Future01CompatExt, select, FutureExt};
use kdf_crypto::dhash160;
use keys::KeyPair;
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use mm2_net_config::{net_config_or_panic, NetConfig};
use parking_lot::Mutex as PaMutex;
use primitives::hash::H264;
use rand::Rng;
use rpc::v1::types::{Bytes as BytesJson, H256 as H256Json, H264 as H264Json};
use serde::de::Error as DeError;
use serde::{Deserialize, Deserializer};
use serde_json::{self as json, Value as Json};
use std::any::TypeId;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use uuid::Uuid;

pub const MAKER_SUCCESS_EVENTS: [&str; 14] = [
    "Started",
    "Negotiated",
    "MakerPaymentInstructionsReceived",
    "TakerFeeValidated",
    "MakerPaymentSent",
    "TakerPaymentReceived",
    "TakerPaymentWaitConfirmStarted",
    "TakerPaymentValidatedAndConfirmed",
    "TakerPaymentSpent",
    "TakerPaymentSpendConfirmStarted",
    "TakerPaymentSpendConfirmed",
    "MakerPaymentRefundStarted",
    "MakerPaymentRefundFinished",
    "Finished",
];

pub const MAKER_ERROR_EVENTS: [&str; 13] = [
    "StartFailed",
    "NegotiateFailed",
    "TakerFeeValidateFailed",
    "MakerPaymentTransactionFailed",
    "MakerPaymentDataSendFailed",
    "MakerPaymentWaitConfirmFailed",
    "TakerPaymentValidateFailed",
    "TakerPaymentWaitConfirmFailed",
    "TakerPaymentSpendFailed",
    "TakerPaymentSpendConfirmFailed",
    "MakerPaymentWaitRefundStarted",
    "MakerPaymentRefunded",
    "MakerPaymentRefundFailed",
];

pub fn stats_maker_swap_dir(ctx: &MmArc) -> PathBuf { ctx.dbdir().join("SWAPS").join("STATS").join("MAKER") }

pub fn stats_maker_swap_file_path(ctx: &MmArc, uuid: &Uuid) -> PathBuf {
    stats_maker_swap_dir(ctx).join(format!("{}.json", uuid))
}

async fn save_my_maker_swap_event(ctx: &MmArc, swap: &MakerSwap, event: MakerSavedEvent) -> Result<(), String> {
    let swap = match SavedSwap::load_my_swap_from_db(ctx, swap.uuid).await {
        Ok(Some(swap)) => swap,
        Ok(None) => SavedSwap::Maker(MakerSavedSwap {
            uuid: swap.uuid,
            my_order_uuid: swap.my_order_uuid,
            maker_amount: Some(swap.maker_amount.clone()),
            maker_coin: Some(swap.maker_coin.ticker().to_owned()),
            taker_amount: Some(swap.taker_amount.clone()),
            taker_coin: Some(swap.taker_coin.ticker().to_owned()),
            gui: ctx.gui().map(|g| g.to_owned()),
            mm_version: Some(MM_VERSION.to_owned()),
            events: vec![],
            success_events: MAKER_SUCCESS_EVENTS.iter().map(|event| event.to_string()).collect(),
            error_events: MAKER_ERROR_EVENTS.iter().map(|event| event.to_string()).collect(),
            signed_payment: None,
            maker_coin_usd_price: None,
            taker_coin_usd_price: None,
        }),
        Err(e) => return ERR!("{}", e),
    };

    if let SavedSwap::Maker(mut maker_swap) = swap {
        maker_swap.events.push(event);
        let new_swap = SavedSwap::Maker(maker_swap);
        try_s!(new_swap.save_to_db(ctx).await);
        Ok(())
    } else {
        // The text names the swap and the two roles only, never the content of the record.
        ERR!(
            "Expected SavedSwap::Maker, got SavedSwap::Taker for the swap {}",
            swap.uuid()
        )
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TakerNegotiationData {
    pub taker_payment_locktime: u64,
    pub taker_pubkey: H264Json,
    pub maker_coin_swap_contract_addr: Option<BytesJson>,
    pub taker_coin_swap_contract_addr: Option<BytesJson>,
    pub maker_coin_htlc_pubkey: Option<H264Json>,
    pub taker_coin_htlc_pubkey: Option<H264Json>,
}

impl TakerNegotiationData {
    fn other_maker_coin_htlc_pub(&self) -> H264 { self.maker_coin_htlc_pubkey.unwrap_or(self.taker_pubkey).into() }

    fn other_taker_coin_htlc_pub(&self) -> H264 { self.taker_coin_htlc_pubkey.unwrap_or(self.taker_pubkey).into() }
}

/// The swap-unique input of the maker's derived HTLC key (CRD ch.39 R39.5.7): the secret-hash bytes as saved,
/// or for a swap that predates that member the hash of the saved secret under the default algorithm.
pub(crate) fn maker_htlc_key_input(data: &MakerSwapData) -> Vec<u8> {
    data.secret_hash
        .clone()
        .map(|h| h.0)
        .unwrap_or_else(|| dhash160(&data.secret.0).take().to_vec())
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct MakerSwapData {
    pub taker_coin: String,
    pub maker_coin: String,
    pub taker: H256Json,
    pub secret: H256Json,
    // Variable-length, not H160Json: CRD ch.51 R71/R72 selects a 32-byte
    // secret_hash algorithm whenever the maker or taker coin's own payment
    // construction commits to a native 32-byte hash (Sia, Lightning, a
    // Tendermint-family coin, TRX or TRC20) -- a fixed-20-byte field here
    // would silently truncate that value, corrupting the swap.
    pub secret_hash: Option<BytesJson>,
    pub my_persistent_pub: H264Json,
    pub lock_duration: u64,
    pub maker_amount: BigDecimal,
    pub taker_amount: BigDecimal,
    pub maker_payment_confirmations: u64,
    pub maker_payment_requires_nota: Option<bool>,
    pub taker_payment_confirmations: u64,
    pub taker_payment_requires_nota: Option<bool>,
    pub maker_payment_lock: u64,
    /// Allows to recognize one SWAP from the other in the logs. #274.
    pub uuid: Uuid,
    pub started_at: u64,
    pub maker_coin_start_block: u64,
    pub taker_coin_start_block: u64,
    /// A `MakerPayment` transaction fee.
    /// Note this value is used to calculate locked amount only.
    pub maker_payment_trade_fee: Option<SavedTradeFee>,
    /// A transaction fee that should be paid to spend a `TakerPayment`.
    /// Note this value is used to calculate locked amount only.
    pub taker_payment_spend_trade_fee: Option<SavedTradeFee>,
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

impl MakerSwapData {
    /// The tickers whose decimals [`MakerSwapData::round_for_display`] needs.
    pub(crate) fn display_tickers(&self) -> Vec<String> {
        let mut tickers = vec![self.maker_coin.clone(), self.taker_coin.clone()];
        for fee in [&self.maker_payment_trade_fee, &self.taker_payment_spend_trade_fee]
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
            &mut self.maker_payment_trade_fee,
            &mut self.taker_payment_spend_trade_fee,
        ]
        .into_iter()
        .flatten()
        {
            fee.round_for_display(decimals);
        }
    }

    /// Blanks the redaction set of a maker's start event (CRD ch.51 R50A item 3): the secret and the taker's public
    /// key are zeroed; when the swap signed its peer-to-peer traffic with a per-swap key, the node's own persistent
    /// public key is zeroed; the per-swap peer-to-peer key and the two per-swap HTLC private keys are emptied. No
    /// other field is touched.
    ///
    /// This is the one place that names the set for the maker role: [`SavedSwap::hide_secrets`] applies it to the
    /// start event of a record, and the swap-status stream applies it to the copy of a start event that it sends
    /// (CRD ch.51 §51.6I (status note of 2026-12-07)). The data is modified in place: callers pass a copy, never
    /// the data that the swap holds or stores.
    pub(super) fn hide_secrets(&mut self) {
        self.secret = H256Json::default();
        self.taker = H256Json::default();
        if self.p2p_privkey.is_some() {
            self.my_persistent_pub = H264Json::default();
        }
        self.maker_coin_htlc_privkey = None;
        self.taker_coin_htlc_privkey = None;
        self.p2p_privkey = None;
    }

    /// Whether the data is that of a redacted copy: the taker's public key is the all-zero value that
    /// [`MakerSwapData::hide_secrets`] writes. The start event of a swap that this role ran holds there the key
    /// that signed the taker's request, which is never all-zero. See [`SavedSwap::is_redacted_copy`].
    pub(super) fn is_redacted(&self) -> bool { self.taker == H256Json::default() }
}

pub struct MakerSwapMut {
    data: MakerSwapData,
    other_maker_coin_htlc_pub: H264,
    other_taker_coin_htlc_pub: H264,
    #[allow(dead_code)]
    taker_fee: Option<TransactionIdentifier>,
    maker_payment: Option<TransactionIdentifier>,
    taker_payment: Option<TransactionIdentifier>,
    taker_payment_spend: Option<TransactionIdentifier>,
    taker_payment_spend_confirmed: bool,
    maker_payment_refund: Option<TransactionIdentifier>,
    my_maker_coin_htlc_keypair: KeyPair,
    my_taker_coin_htlc_keypair: KeyPair,
    /// The keys this node negotiates with, as each coin derives them
    /// (ch.51 R63). On a secp256k1 chain these are the public halves of the
    /// keypairs above; on a chain that signs with another curve they are not,
    /// which is why the wire and the HTLC arguments read these and not the
    /// keypairs.
    my_maker_coin_htlc_pub: H264,
    my_taker_coin_htlc_pub: H264,
}

/// What the taker coin's chain says about the taker payment when the maker is about to refund (CRD ch.51 R82).
enum TakerPaymentOutcome {
    /// The maker's own claim of the taker payment is on the chain and has the confirmations the look asks for: the
    /// swap's own taker-coin count, at least one, in the refund step; one in the recovery's look.
    SpentByUs(Box<TransactionEnum>),
    /// A claim of the taker payment is found, but its confirmation could not be established; the reason is the
    /// confirmation check's error text.
    SpentUnconfirmed(String),
    /// The taker refunded its payment; the refund transaction is carried, its confirmation is not checked here.
    RefundedByTaker(Box<TransactionEnum>),
    /// Nothing spent the taker payment.
    Unspent,
    /// The search failed; the reason is the search's error text.
    Undetermined(String),
}

/// What the claim step does after the look before a new send of the claim ([`MakerSwap::look_before_new_claim`]).
enum BeforeNewClaim {
    /// Nothing spent the taker payment, and the deadline of the step has not passed.
    Send,
    /// A claim of the taker payment is on the chain.
    Spent(Box<TransactionEnum>),
    /// The taker payment is refunded, or the deadline of the step has passed.
    DoNotSend,
}

fn classify_taker_payment_search(result: Result<Option<FoundSwapTxSpend>, String>) -> TakerPaymentOutcome {
    match result {
        Ok(Some(FoundSwapTxSpend::Spent(tx))) => TakerPaymentOutcome::SpentByUs(Box::new(tx)),
        Ok(Some(FoundSwapTxSpend::Refunded(tx))) => TakerPaymentOutcome::RefundedByTaker(Box::new(tx)),
        // Only the sender's own read answers it (CRD ch.51, status note of 2026-12-19 after R118); a refund whose
        // transaction is not known is not acted on here.
        Ok(Some(FoundSwapTxSpend::RefundedWithoutTx)) => {
            TakerPaymentOutcome::Undetermined("the taker payment is shown refunded without its transaction".to_owned())
        },
        Ok(None) => TakerPaymentOutcome::Unspent,
        Err(e) => TakerPaymentOutcome::Undetermined(e),
    }
}

/// The maker in its claim stage (CRD ch.51 §51.6L R133): the claim of the taker payment and the look at it.
#[async_trait::async_trait]
impl OwnClaim for MakerSwap {
    fn claim_ctx(&self) -> &MmArc { &self.ctx }

    fn claim_uuid(&self) -> &Uuid { &self.uuid }

    fn claim_role(&self) -> &'static str { "maker" }

    fn claim_coin(&self) -> &MmCoinEnum { &self.taker_coin }

    /// The coin's spend search of the taker payment, bounded (R130 item 2, R138 item 2).
    async fn look_at_claimed_payment(&self, bound_secs: f64) -> ClaimLook {
        let (taker_payment, my_pub, other_pub, secret_hash, start_block, contract_address) = {
            let r = self.r();
            let Some(taker_payment) = r.taker_payment.as_ref().map(|tx| tx.tx_hex.0.clone()) else {
                return ClaimLook::Undetermined("the taker payment is not known".to_owned());
            };
            let secret_hash = r
                .data
                .secret_hash
                .clone()
                .map(|h| h.0)
                .unwrap_or_else(|| dhash160(&r.data.secret.0).take().to_vec());
            (
                taker_payment,
                r.my_taker_coin_htlc_pub,
                r.other_taker_coin_htlc_pub,
                secret_hash,
                r.data.taker_coin_start_block,
                r.data.taker_coin_swap_contract_address.clone(),
            )
        };
        let searched = self
            .taker_coin
            .search_for_swap_tx_spend_other(
                self.taker_payment_lock.load(Ordering::Relaxed) as u32,
                my_pub.as_slice(),
                other_pub.as_slice(),
                &secret_hash,
                &taker_payment,
                start_block,
                &contract_address,
            )
            .timeout_secs(bound_secs)
            .await;
        classify_claim_look(&self.taker_coin, &secret_hash, searched).await
    }

    /// The taker coin's refund gate about the taker payment, with `taker_payment_lock` (plan
    /// `claim-care-by-chain-time`, Part A, urgency).
    async fn claimed_payment_can_be_refunded(&self, bound_secs: f64) -> bool {
        let (taker_payment, secret_hash) = {
            let r = self.r();
            let Some(taker_payment) = r.taker_payment.as_ref().map(|tx| tx.tx_hex.0.clone()) else {
                return false;
            };
            let secret_hash = r
                .data
                .secret_hash
                .clone()
                .map(|h| h.0)
                .unwrap_or_else(|| dhash160(&r.data.secret.0).take().to_vec());
            (taker_payment, secret_hash)
        };
        let lock = self.taker_payment_lock.load(Ordering::Relaxed);
        matches!(
            self.taker_coin
                .can_refund_htlc_of_payment(&taker_payment, &secret_hash, lock)
                .timeout_secs(bound_secs)
                .await,
            Ok(Ok(CanRefundHtlc::CanRefundNow))
        )
    }

    /// The taker's refund of the taker payment counts as final with the swap's own taker-coin confirmation count, at
    /// least one (plan `claim-care-by-chain-time`, Part A: the claim is lost).
    async fn claimed_refund_is_final(&self, refund: &TransactionEnum, now: u64) -> bool {
        let confirmations = std::cmp::max(1, self.r().data.taker_payment_confirmations);
        refund_is_final(&self.taker_coin, refund, confirmations, now).await
    }

    /// The claim as the claim step builds it, without the four-fifths deadline of that step (R130 item 3).
    fn send_claim(&self, step: Option<ClaimGasStep>) -> TransactionFut {
        let r = self.r();
        let taker_payment = r
            .taker_payment
            .as_ref()
            .map(|tx| tx.tx_hex.0.clone())
            .unwrap_or_default();
        send_legacy_claim(
            &self.taker_coin,
            LegacyClaimant::Maker,
            step,
            &taker_payment,
            self.taker_payment_lock.load(Ordering::Relaxed) as u32,
            &*r.other_taker_coin_htlc_pub,
            &r.data.secret.0,
            r.my_taker_coin_htlc_keypair.private().secret.as_slice(),
            &r.data.taker_coin_swap_contract_address,
        )
    }

    /// The claim takes the taker's amount.
    fn claimed_amount(&self) -> BigDecimal { self.taker_amount.clone() }

    fn claimed_payment_lock(&self) -> u64 { self.taker_payment_lock.load(Ordering::Relaxed) }

    /// The moment of the event `TakerPaymentSpent` of the saved swap.
    async fn claim_recorded_at(&self) -> Result<Option<u64>, String> {
        match SavedSwap::load_my_swap_from_db(&self.ctx, self.uuid).await {
            Ok(Some(SavedSwap::Maker(saved))) => Ok(saved
                .events
                .iter()
                .rev()
                .find(|saved| matches!(saved.event, MakerSwapEvent::TakerPaymentSpent(_)))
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
        let (taker_payment, other_pub, secret, key, contract) = {
            let r = self.r();
            let Some(taker_payment) = r.taker_payment.as_ref().map(|tx| tx.tx_hex.0.clone()) else {
                return coins::ClaimReplacement::NotSent("the taker payment is not known".to_owned());
            };
            (
                taker_payment,
                r.other_taker_coin_htlc_pub,
                r.data.secret.0,
                r.my_taker_coin_htlc_keypair.private().secret,
                r.data.taker_coin_swap_contract_address.clone(),
            )
        };
        let claim = coins::PendingClaimReplacement {
            claimant: LegacyClaimant::Maker,
            payment_tx: &taker_payment,
            time_lock: self.taker_payment_lock.load(Ordering::Relaxed) as u32,
            other_pub: &*other_pub,
            secret: &secret,
            htlc_privkey: key.as_slice(),
            swap_contract_address: &contract,
            variants,
            first_variant,
            fee_floor,
            named_min_rate,
            claimed_amount: &self.taker_amount,
        };
        self.taker_coin.replace_pending_legacy_claim(claim).await
    }
}

/// The claim of the taker payment that the recovery sends again after its look found the payment unspent (plan
/// `legacy-claim-finality-and-fee-raise`, part 2).
struct ClaimAgain {
    /// The swap's secret, checked against its secret hash.
    secret: Vec<u8>,
    /// On a coin whose claim is a UTXO-based transaction: the recorded claim, whose bytes are broadcast first.
    recorded_bytes: Option<TransactionIdentifier>,
}

/// A spend or refund of the taker payment that was found is accepted only with `confirmations` confirmations,
/// checked for at most `bound_secs` (CRD ch.51 R82, R83). The error is the confirmation check's text.
async fn confirm_found_spend(
    coin: &MmCoinEnum,
    tx: &TransactionEnum,
    confirmations: u64,
    bound_secs: u64,
) -> Result<(), String> {
    // The claim read from the HTLC record was never sent: no transaction of it exists to confirm. The state of the
    // HTLC, read from the chain, is the answer already.
    if tx.is_claim_from_record() {
        return Ok(());
    }
    coin.wait_for_confirmations(
        &tx.tx_hex(),
        confirmations,
        false,
        now_ms() / 1000 + bound_secs,
        WAIT_CONFIRM_INTERVAL,
    )
    .compat()
    .await
}

pub struct MakerSwap {
    ctx: MmArc,
    maker_coin: MmCoinEnum,
    taker_coin: MmCoinEnum,
    maker_amount: BigDecimal,
    taker_amount: BigDecimal,
    my_persistent_pub: H264,
    /// The swap's own node key (CRD ch.05 R45, R47): the node key for a swap started by this build, or the
    /// legacy passphrase key for a restored swap that recorded it. The public key is `my_persistent_pub`.
    node_key_pair: KeyPair,
    taker: bits256,
    uuid: Uuid,
    my_order_uuid: Option<Uuid>,
    taker_payment_lock: AtomicU64,
    taker_payment_confirmed: AtomicBool,
    /// Whether the swap reached the claim step of the taker payment: the claim was sent, the claim call failed,
    /// or the wait for the claim's confirmation failed. Derived from the events in `apply_event`, so a swap
    /// restored from its saved log has it too (CRD ch.51 R82).
    taker_payment_spend_attempted: AtomicBool,
    errors: PaMutex<Vec<SwapError>>,
    finished_at: AtomicU64,
    mutable: RwLock<MakerSwapMut>,
    conf_settings: SwapConfirmationsSettings,
    payment_locktime: u64,
    /// The lock choice a swap that starts now saves in its `Started` data (CRD ch.18 R18.11.81, R18.11.82). It is
    /// read at the start only; a swap that is restored reads the choice from its saved data and never derives it.
    lock_multiplied: bool,
    /// Temporary privkey used to sign P2P messages when applicable
    p2p_privkey: Option<KeyPair>,
    /// Whether this process started the swap (`RunMakerSwapInput::StartNew`) rather than restoring it from
    /// its saved log. Set only by `run_maker_swap`; a swap restored by any other path stays `false` and
    /// asks every question (CRD ch.39 R39.11.27).
    started_in_this_process: AtomicBool,
    /// Whether this run restored the swap from its saved log with the payment step as its next step. Set only
    /// by the kick-start in `run_maker_swap`; such a swap may have sent its payment before the stop (CRD ch.39
    /// §39.11.5A).
    resumed_at_payment_step: AtomicBool,
    /// When the taker fee was validated, in seconds since the epoch; 0 while it is not known. A running swap notes
    /// it when it applies `TakerFeeValidated`; a swap restored from its saved log takes the time of the saved
    /// event. It is not stored.
    taker_fee_validated_at: AtomicU64,
}

/// The taker's wait for the maker payment, which the maker's payment step mirrors: a taker that has sent its fee
/// waits 600 s for the maker-payment message (`MAKER_PAYMENT_WAIT_TIMEOUT` of the taker swap), and then ends the
/// swap. The grace the taker adds for the way of the message is not counted here. The maker starts no new payment
/// send, and broadcasts a kept payment transaction no more, later than this many seconds after it validated the
/// taker fee.
const TAKER_WAIT_FOR_MAKER_PAYMENT_SECS: u64 = 600;

/// The bound of one read of the maker's own payment before its refund (CRD ch.51, status note of 2026-12-19 after
/// R118, item 4), the bound of one look of the taker's refund chain (R31a).
pub(super) const OWN_REFUND_READ_SECS: f64 = 120.;

/// How the wait for the chain's refund of the maker payment ended ([`MakerSwap::wait_for_chain_refund`]).
enum ChainRefundEnd {
    /// The step ends with these events: the refund by the chain, or the failure of the wait.
    Done(Vec<MakerSwapEvent>),
    /// The other side claimed the maker payment.
    Claimed,
    /// The record holds no maker payment; the step goes on as before.
    NoPayment,
}

/// After a maker payment send that ended with an error, and after the bound of
/// [`TAKER_WAIT_FOR_MAKER_PAYMENT_SECS`]: this many asks in a row that answer that no node returns the kept
/// transaction and its nonce is unused end the payment step.
const NO_NODE_TOOK_IT_ASKS: usize = 5;

/// Whether the taker's wait for the maker payment has passed at `now` for a taker fee validated at `validated_at`
/// (both in seconds since the epoch).
fn taker_wait_for_maker_payment_passed(now: u64, validated_at: u64) -> bool {
    now > validated_at + TAKER_WAIT_FOR_MAKER_PAYMENT_SECS
}

/// The text of the payment-failed event of a maker payment that is not sent because the taker's wait for it has
/// passed; `now` and `waited_until` are seconds since the epoch.
fn taker_wait_passed_text(now: u64, waited_until: u64) -> String {
    format!(
        "the taker's wait for the maker payment has passed ({} > {}); the maker payment is not sent",
        now, waited_until
    )
}

impl MakerSwap {
    fn w(&self) -> RwLockWriteGuard<'_, MakerSwapMut> { self.mutable.write().unwrap() }
    fn r(&self) -> RwLockReadGuard<'_, MakerSwapMut> { self.mutable.read().unwrap() }

    /// The send deadline of the maker payment (CRD ch.51 R17): the swap start plus a third of the lock duration.
    fn maker_payment_send_deadline(&self) -> u64 { self.r().data.started_at + self.r().data.lock_duration / 3 }

    /// When the taker fee was validated, in seconds since the epoch; `None` when it is not known.
    fn taker_fee_validated_at(&self) -> Option<u64> {
        match self.taker_fee_validated_at.load(Ordering::Relaxed) {
            0 => None,
            validated_at => Some(validated_at),
        }
    }

    fn generate_secret(&self) -> [u8; 32] {
        let mut rng = rand::thread_rng();
        rng.gen()
    }

    fn wait_refund_until(&self) -> u64 { self.r().data.maker_payment_lock + 3700 }

    /// The end of the care of the maker's claim of the taker payment by the wall clock: `limit_secs` (30 days) after the
    /// swap's last lock time, the later of the two lock times (plan `claim-care-by-chain-time`, decision 9).
    fn claim_care_end(&self, limit_secs: u64) -> u64 {
        let last_lock = self
            .r()
            .data
            .maker_payment_lock
            .max(self.taker_payment_lock.load(Ordering::Relaxed));
        last_lock.saturating_add(limit_secs)
    }

    /// The lock time of the maker payment, in seconds since the epoch.
    pub(super) fn own_payment_lock(&self) -> u64 { self.r().data.maker_payment_lock }

    /// The coin's search for a spend or a refund of the maker payment, made with the swap's own keys, for the
    /// follow-up of a refund sent on one host's answer (CRD ch.51 §51.6G, status note of 2026-12-19, item 10). An
    /// error when the swap holds no maker payment.
    pub(super) async fn own_payment_spend(&self) -> Result<Option<FoundSwapTxSpend>, String> {
        let (lock, my_pub, other_pub, secret_hash, payment, start_block, contract) = {
            let r = self.r();
            let Some(payment) = r.maker_payment.as_ref() else {
                return ERR!("the swap holds no maker payment");
            };
            let secret_hash = r
                .data
                .secret_hash
                .clone()
                .map(|h| h.0)
                .unwrap_or_else(|| dhash160(&r.data.secret.0).take().to_vec());
            (
                r.data.maker_payment_lock,
                r.my_maker_coin_htlc_pub,
                r.other_maker_coin_htlc_pub,
                secret_hash,
                payment.tx_hex.0.clone(),
                r.data.maker_coin_start_block,
                r.data.maker_coin_swap_contract_address.clone(),
            )
        };
        self.maker_coin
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

    fn apply_event(&self, event: MakerSwapEvent) {
        match event {
            MakerSwapEvent::Started(data) => {
                // CRD ch.39 R39.5.6/R39.5.11: a shielded coin's key is re-derived from the swap's secret hash
                // and never read from the record; a swap saved by an earlier build keeps its saved pair.
                let swap_unique_input = maker_htlc_key_input(&data);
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
            MakerSwapEvent::StartFailed(err) => self.errors.lock().push(err),
            MakerSwapEvent::Negotiated(data) => {
                self.taker_payment_lock
                    .store(data.taker_payment_locktime, Ordering::Relaxed);
                self.w().other_maker_coin_htlc_pub = data.other_maker_coin_htlc_pub();
                self.w().other_taker_coin_htlc_pub = data.other_taker_coin_htlc_pub();
                if data.maker_coin_swap_contract_addr.is_some() {
                    self.w().data.maker_coin_swap_contract_address = data.maker_coin_swap_contract_addr;
                }

                if data.taker_coin_swap_contract_addr.is_some() {
                    self.w().data.taker_coin_swap_contract_address = data.taker_coin_swap_contract_addr;
                }
            },
            MakerSwapEvent::NegotiateFailed(err) => self.errors.lock().push(err),
            // Journal-compat only: this node never emits payment instructions, so there is nothing to apply.
            MakerSwapEvent::MakerPaymentInstructionsReceived(_) => (),
            MakerSwapEvent::TakerFeeValidated(tx) => {
                // The time of a running swap; `load_from_saved` puts the time of the saved event in its place.
                self.taker_fee_validated_at.store(now_ms() / 1000, Ordering::Relaxed);
                self.w().taker_fee = Some(tx)
            },
            MakerSwapEvent::TakerFeeValidateFailed(err) => self.errors.lock().push(err),
            MakerSwapEvent::MakerPaymentSent(tx) => self.w().maker_payment = Some(tx),
            MakerSwapEvent::MakerPaymentTransactionFailed(err) => self.errors.lock().push(err),
            MakerSwapEvent::MakerPaymentDataSendFailed(err) => self.errors.lock().push(err),
            MakerSwapEvent::MakerPaymentWaitConfirmFailed(err) => self.errors.lock().push(err),
            MakerSwapEvent::TakerPaymentReceived(tx) => self.w().taker_payment = Some(tx),
            MakerSwapEvent::TakerPaymentWaitConfirmStarted => (),
            MakerSwapEvent::TakerPaymentValidatedAndConfirmed => {
                self.taker_payment_confirmed.store(true, Ordering::Relaxed)
            },
            MakerSwapEvent::TakerPaymentValidateFailed(err) => self.errors.lock().push(err),
            MakerSwapEvent::TakerPaymentWaitConfirmFailed(err) => self.errors.lock().push(err),
            MakerSwapEvent::TakerPaymentSpent(tx) => {
                self.taker_payment_spend_attempted.store(true, Ordering::Relaxed);
                self.w().taker_payment_spend = Some(tx)
            },
            MakerSwapEvent::TakerPaymentSpendFailed(err) => {
                self.taker_payment_spend_attempted.store(true, Ordering::Relaxed);
                self.errors.lock().push(err)
            },
            MakerSwapEvent::TakerPaymentSpendConfirmStarted => (),
            MakerSwapEvent::TakerPaymentSpendConfirmed => self.w().taker_payment_spend_confirmed = true,
            MakerSwapEvent::TakerPaymentSpendConfirmFailed(err) => {
                self.taker_payment_spend_attempted.store(true, Ordering::Relaxed);
                self.errors.lock().push(err)
            },
            MakerSwapEvent::MakerPaymentWaitRefundStarted { .. } => (),
            MakerSwapEvent::MakerPaymentRefundStarted => (),
            // CRD ch.51 §51.10A item 3.1: a null payload is a refund without a transaction of the node's own, which the
            // swap holds as the empty identifier of R14.
            MakerSwapEvent::MakerPaymentRefunded(tx) => {
                self.w().maker_payment_refund = Some(tx.unwrap_or_else(TransactionIdentifier::empty))
            },
            MakerSwapEvent::MakerPaymentRefundFailed(err) => self.errors.lock().push(err),
            MakerSwapEvent::MakerPaymentRefundFinished => (),
            MakerSwapEvent::Finished => self.finished_at.store(now_ms() / 1000, Ordering::Relaxed),
        }
    }

    async fn handle_command(
        &self,
        command: MakerSwapCommand,
    ) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        match command {
            MakerSwapCommand::Start => self.start().await,
            MakerSwapCommand::Negotiate => self.negotiate().await,
            MakerSwapCommand::WaitForTakerFee => self.wait_taker_fee().await,
            MakerSwapCommand::SendPayment => self.maker_payment().await,
            MakerSwapCommand::WaitForTakerPayment => self.wait_for_taker_payment().await,
            MakerSwapCommand::ValidateTakerPayment => self.validate_taker_payment().await,
            MakerSwapCommand::SpendTakerPayment => self.spend_taker_payment().await,
            MakerSwapCommand::ConfirmTakerPaymentSpend => self.confirm_taker_payment_spend(CLAIM_WAIT_PACING).await,
            MakerSwapCommand::RefundMakerPayment => self.refund_maker_payment().await,
            MakerSwapCommand::Finish => Ok((None, vec![MakerSwapEvent::Finished])),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ctx: MmArc,
        taker: bits256,
        maker_amount: BigDecimal,
        taker_amount: BigDecimal,
        node_key_pair: KeyPair,
        uuid: Uuid,
        my_order_uuid: Option<Uuid>,
        conf_settings: SwapConfirmationsSettings,
        maker_coin: MmCoinEnum,
        taker_coin: MmCoinEnum,
        payment_locktime: u64,
        p2p_privkey: Option<KeyPair>,
    ) -> Self {
        MakerSwap {
            maker_coin,
            taker_coin,
            maker_amount,
            taker_amount,
            my_persistent_pub: H264::from(&**node_key_pair.public()),
            node_key_pair,
            taker,
            uuid,
            my_order_uuid,
            taker_payment_lock: AtomicU64::new(0),
            errors: PaMutex::new(Vec::new()),
            finished_at: AtomicU64::new(0),
            taker_payment_confirmed: AtomicBool::new(false),
            taker_payment_spend_attempted: AtomicBool::new(false),
            conf_settings,
            payment_locktime,
            lock_multiplied: false,
            p2p_privkey,
            started_in_this_process: AtomicBool::new(false),
            resumed_at_payment_step: AtomicBool::new(false),
            taker_fee_validated_at: AtomicU64::new(0),
            mutable: RwLock::new(MakerSwapMut {
                data: MakerSwapData::default(),
                other_maker_coin_htlc_pub: H264::default(),
                other_taker_coin_htlc_pub: H264::default(),
                taker_fee: None,
                maker_payment: None,
                taker_payment: None,
                taker_payment_spend: None,
                maker_payment_refund: None,
                taker_payment_spend_confirmed: false,
                my_maker_coin_htlc_keypair: node_key_pair,
                my_taker_coin_htlc_keypair: node_key_pair,
                my_maker_coin_htlc_pub: H264::from(&**node_key_pair.public()),
                my_taker_coin_htlc_pub: H264::from(&**node_key_pair.public()),
            }),
            ctx,
        }
    }

    /// The block lock figure of the maker payment, from the start data the swap holds, whether the swap started in
    /// this run or was restored: the choice is read from the data and never derived again (CRD ch.18 R18.11.82,
    /// R18.11.83).
    fn own_payment_block_lock(&self) -> PaymentBlockLock {
        let r = self.r();
        maker_payment_block_lock(
            r.data.maker_lock_multiplied,
            r.data.lock_duration,
            r.data.maker_payment_lock,
            r.data.started_at,
        )
    }

    /// Sets the lock choice that the swap saves when it starts (CRD ch.18 R18.11.81): `true` is multiplied.
    pub(crate) fn with_lock_multiplied(mut self, multiplied: bool) -> Self {
        self.lock_multiplied = multiplied;
        self
    }

    /// Returns the network configuration for this swap's netid.
    /// Safe to call: netid was validated at node startup.
    fn net_cfg(&self) -> &'static dyn NetConfig { net_config_or_panic(self.ctx.netid()) }

    fn get_my_negotiation_data(&self) -> NegotiationDataMsg {
        let r = self.r();
        // Read the algorithm ch.51 R71/R72 already selected for this swap
        // (persisted in `Started`), rather than recomputing with the
        // 20-byte default -- this is what actually goes on the wire, so
        // getting it wrong here defeats the selection entirely. The
        // dhash160 fallback is for a swap resumed from before this field
        // existed, which negotiated with the 20-byte default unconditionally
        // and must keep doing so on resume.
        let secret_hash = r
            .data
            .secret_hash
            .clone()
            .map(|h| h.0)
            .unwrap_or_else(|| dhash160(&r.data.secret.0).take().to_vec());
        let maker_coin_swap_contract = self
            .maker_coin
            .swap_contract_address()
            .map_or_else(Vec::new, |addr| addr.0);
        let taker_coin_swap_contract = self
            .taker_coin
            .swap_contract_address()
            .map_or_else(Vec::new, |addr| addr.0);

        if r.my_maker_coin_htlc_pub != r.my_taker_coin_htlc_pub {
            NegotiationDataMsg::V3(NegotiationDataV3 {
                started_at: r.data.started_at,
                payment_locktime: r.data.maker_payment_lock,
                secret_hash,
                maker_coin_swap_contract,
                taker_coin_swap_contract,
                maker_coin_htlc_pub: r.my_maker_coin_htlc_pub.to_vec(),
                taker_coin_htlc_pub: r.my_taker_coin_htlc_pub.to_vec(),
            })
        } else {
            NegotiationDataMsg::V2(NegotiationDataV2 {
                started_at: r.data.started_at,
                payment_locktime: r.data.maker_payment_lock,
                persistent_pubkey: r.my_maker_coin_htlc_pub.to_vec(),
                secret_hash,
                maker_coin_swap_contract,
                taker_coin_swap_contract,
            })
        }
    }

    async fn start(&self) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        // do not use self.r().data here as it is not initialized at this step yet
        let preimage_value = TradePreimageValue::Exact(self.maker_amount.clone());
        let stage = FeeApproxStage::StartSwap;
        let get_sender_trade_fee_fut = self.maker_coin.get_sender_trade_fee(preimage_value, stage.clone());
        let maker_payment_trade_fee = match get_sender_trade_fee_fut.await {
            Ok(fee) => fee,
            Err(e) => {
                return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::StartFailed(
                    ERRL!("!maker_coin.get_sender_trade_fee {}", e).into(),
                )]))
            },
        };
        let taker_payment_spend_trade_fee_fut = self.taker_coin.get_receiver_trade_fee(stage.clone());
        let taker_payment_spend_trade_fee = match taker_payment_spend_trade_fee_fut.compat().await {
            Ok(fee) => fee,
            Err(e) => {
                return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::StartFailed(
                    ERRL!("!taker_coin.get_receiver_trade_fee {}", e).into(),
                )]))
            },
        };

        let params = MakerSwapPreparedParams {
            maker_payment_trade_fee: maker_payment_trade_fee.clone(),
            taker_payment_spend_trade_fee: taker_payment_spend_trade_fee.clone(),
        };
        // CRD ch.35, status note of 2026-12-27 after T35.69, item 1: a swap start reads fresh.
        match check_balance_for_maker_swap(
            &self.ctx,
            &self.maker_coin,
            &self.taker_coin,
            self.maker_amount.clone().into(),
            Some(&self.uuid),
            Some(params),
            stage,
            ReadMode::Fresh,
        )
        .await
        {
            Ok(_) => (),
            Err(e) => {
                return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::StartFailed(
                    ERRL!("!check_balance_for_maker_swap {}", e).into(),
                )]))
            },
        };

        let secret = self.generate_secret();
        let started_at = now_ms() / 1000;
        let maker_coin_start_block = match self.maker_coin.current_block().compat().await {
            Ok(b) => b,
            Err(e) => {
                return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::StartFailed(
                    ERRL!("!maker_coin.current_block {}", e).into(),
                )]))
            },
        };

        let taker_coin_start_block = match self.taker_coin.current_block().compat().await {
            Ok(b) => b,
            Err(e) => {
                return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::StartFailed(
                    ERRL!("!taker_coin.current_block {}", e).into(),
                )]))
            },
        };

        let maker_coin_swap_contract_address = self.maker_coin.swap_contract_address();
        let taker_coin_swap_contract_address = self.taker_coin.swap_contract_address();

        // ch.51 R71/R72: 32-byte SHA-256 instead of the 20-byte default
        // whenever either coin's own payment construction commits to a
        // native 32-byte hash (Sia, Lightning, a Tendermint-family coin,
        // TRX or TRC20) -- computed once here and persisted in
        // `secret_hash` below, rather
        // than re-derived from `secret` at each later use, so every
        // reference to this swap's secret hash agrees for its whole life.
        let secret_hash_algo = select_secret_hash_algo(&self.maker_coin, &self.taker_coin);
        let secret_hash = secret_hash_algo.hash_secret(&secret);

        // ch.51 R63: negotiate the key each coin actually uses, not this
        // node's secp256k1 key on behalf of both. A shielded coin's key is
        // derived from the secret hash (CRD ch.39 R39.5.6/R39.5.7) and is not
        // saved with the swap.
        let (maker_coin_htlc_key_pair, maker_coin_htlc_privkey) =
            match start_htlc_key_pair(&self.maker_coin, self.node_key_pair.public(), &secret_hash) {
                Ok(keys) => keys,
                Err(e) => {
                    return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::StartFailed(
                        ERRL!("{}", e).into(),
                    )]))
                },
            };
        let (taker_coin_htlc_key_pair, taker_coin_htlc_privkey) =
            match start_htlc_key_pair(&self.taker_coin, self.node_key_pair.public(), &secret_hash) {
                Ok(keys) => keys,
                Err(e) => {
                    return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::StartFailed(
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
                return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::StartFailed(
                    ERRL!("{}", e).into(),
                )]))
            },
        };

        let data = MakerSwapData {
            taker_coin: self.taker_coin.ticker().to_owned(),
            maker_coin: self.maker_coin.ticker().to_owned(),
            taker: self.taker.bytes.into(),
            secret_hash: Some(secret_hash.into()),
            secret: secret.into(),
            started_at,
            lock_duration: self.payment_locktime,
            maker_amount: self.maker_amount.clone(),
            taker_amount: self.taker_amount.clone(),
            maker_payment_confirmations: self.conf_settings.maker_coin_confs,
            maker_payment_requires_nota: Some(self.conf_settings.maker_coin_nota),
            taker_payment_confirmations: self.conf_settings.taker_coin_confs,
            taker_payment_requires_nota: Some(self.conf_settings.taker_coin_nota),
            maker_payment_lock: started_at + self.payment_locktime * MAKER_PAYMENT_LOCKTIME_MULTIPLIER,
            my_persistent_pub: self.my_persistent_pub.into(),
            uuid: self.uuid,
            maker_coin_start_block,
            taker_coin_start_block,
            maker_payment_trade_fee: Some(SavedTradeFee::from(maker_payment_trade_fee)),
            taker_payment_spend_trade_fee: Some(SavedTradeFee::from(taker_payment_spend_trade_fee)),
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

        Ok((Some(MakerSwapCommand::Negotiate), vec![MakerSwapEvent::Started(data)]))
    }

    async fn negotiate(&self) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        let negotiation_data = self.get_my_negotiation_data();

        let maker_negotiation_data = SwapMsg::Negotiation(negotiation_data);
        const NEGOTIATION_TIMEOUT: u64 = 90;

        debug!("Sending maker negotiation data {:?}", maker_negotiation_data);
        let send_abort_handle = broadcast_swap_message_every(
            self.ctx.clone(),
            swap_topic(&self.uuid),
            maker_negotiation_data,
            NEGOTIATION_TIMEOUT as f64 / 6.,
            self.p2p_privkey,
            self.node_key_pair,
        );
        let recv_fut = recv_swap_msg(
            self.ctx.clone(),
            |store| store.negotiation_reply.take(),
            &self.uuid,
            NEGOTIATION_TIMEOUT,
        );
        let taker_data = match recv_fut.await {
            Ok(d) => d,
            Err(e) => {
                return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::NegotiateFailed(
                    ERRL!("{:?}", e).into(),
                )]))
            },
        };
        drop(send_abort_handle);
        let time_dif = (self.r().data.started_at as i64 - taker_data.started_at() as i64).abs();
        if time_dif > 60 {
            return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::NegotiateFailed(
                ERRL!("Started_at time_dif over 60 {}", time_dif).into(),
            )]));
        }

        let expected_lock_time = taker_data.started_at() + self.r().data.lock_duration;
        if taker_data.payment_locktime() != expected_lock_time {
            return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::NegotiateFailed(
                ERRL!(
                    "taker_data.payment_locktime {} not equal to expected {}",
                    taker_data.payment_locktime(),
                    expected_lock_time
                )
                .into(),
            )]));
        }

        let maker_coin_swap_contract_addr = match self
            .maker_coin
            .negotiate_swap_contract_addr(taker_data.maker_coin_swap_contract())
        {
            Ok(addr) => addr,
            Err(e) => {
                return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::NegotiateFailed(
                    ERRL!("!maker_coin.negotiate_swap_contract_addr {}", e).into(),
                )]))
            },
        };

        let taker_coin_swap_contract_addr = match self
            .taker_coin
            .negotiate_swap_contract_addr(taker_data.taker_coin_swap_contract())
        {
            Ok(addr) => addr,
            Err(e) => {
                return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::NegotiateFailed(
                    ERRL!("!taker_coin.negotiate_swap_contract_addr {}", e).into(),
                )]))
            },
        };

        // See the taker-side counterpart: refuse a wrong-width key field
        // (ch.51 R62) before it is narrowed by an unchecked conversion.
        for (field, what) in [
            (taker_data.maker_coin_htlc_pub(), "maker_coin_htlc_pub"),
            (taker_data.taker_coin_htlc_pub(), "taker_coin_htlc_pub"),
        ] {
            if let Err(e) = validate_wire_pubkey(field, what) {
                return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::NegotiateFailed(
                    ERRL!("{}", e).into(),
                )]));
            }
        }

        // ch.51 R63: each coin checks the key its counterparty will be spending
        // against on that chain — the width is common, what makes a usable key
        // is not.
        for (coin, field, what) in [
            (
                &self.maker_coin,
                taker_data.maker_coin_htlc_pub(),
                "maker_coin_htlc_pub",
            ),
            (
                &self.taker_coin,
                taker_data.taker_coin_htlc_pub(),
                "taker_coin_htlc_pub",
            ),
        ] {
            if let Err(e) = coin.validate_other_pubkey(field) {
                return Ok((Some(MakerSwapCommand::Finish), vec![MakerSwapEvent::NegotiateFailed(
                    ERRL!("!{}.validate_other_pubkey {}: {}", coin.ticker(), what, e).into(),
                )]));
            }
        }

        Ok((Some(MakerSwapCommand::WaitForTakerFee), vec![
            MakerSwapEvent::Negotiated(TakerNegotiationData {
                taker_payment_locktime: taker_data.payment_locktime(),
                // using default to avoid misuse of this field
                // maker_coin_htlc_pubkey and taker_coin_htlc_pubkey must be used instead
                taker_pubkey: H264Json::default(),
                maker_coin_swap_contract_addr,
                taker_coin_swap_contract_addr,
                maker_coin_htlc_pubkey: Some(taker_data.maker_coin_htlc_pub().into()),
                taker_coin_htlc_pubkey: Some(taker_data.taker_coin_htlc_pub().into()),
            }),
        ]))
    }

    async fn wait_taker_fee(&self) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        const TAKER_FEE_RECV_TIMEOUT: u64 = 600;

        // The taker's `negotiate` step blocks on receiving this `Negotiated`
        // broadcast before it will do anything else (including deciding it
        // owes no fee), so it MUST run unconditionally, before any dex-fee
        // descriptor is even computed. Ch.51 R14's "MUST NOT require or
        // decode a fee transaction" governs the fee transaction only, not
        // this negotiation acknowledgement.
        let negotiated = SwapMsg::Negotiated(true);
        let send_abort_handle = broadcast_swap_message_every(
            self.ctx.clone(),
            swap_topic(&self.uuid),
            negotiated,
            TAKER_FEE_RECV_TIMEOUT as f64 / 6.,
            self.p2p_privkey,
            self.node_key_pair,
        );

        let recv_fut = recv_swap_msg(
            self.ctx.clone(),
            |store| store.taker_fee.take(),
            &self.uuid,
            TAKER_FEE_RECV_TIMEOUT,
        );
        let payload = match recv_fut.await {
            Ok(d) => d,
            Err(e) => {
                return Ok((Some(MakerSwapCommand::Finish), vec![
                    MakerSwapEvent::TakerFeeValidateFailed(ERRL!("{}", e).into()),
                ]))
            },
        };
        drop(send_abort_handle);

        let taker_amount = MmNumber::from(self.taker_amount.clone());
        let other_taker_coin_htlc_pub = self.r().other_taker_coin_htlc_pub;
        let dex_fee = compute_dex_fee_with_taker_pubkey(
            self.net_cfg(),
            &self.taker_coin,
            &self.r().data.maker_coin,
            &taker_amount,
            &*other_taker_coin_htlc_pub,
        );

        // CRD ch.51 R14 / ch.08 R15C / ch.16 R7 (issue #11): a `NoFee`
        // descriptor MUST NOT require or decode a fee transaction. The
        // negotiation acknowledgement above has already run; `payload` here
        // is the taker's empty `SwapMsg::TakerFee` (chapter 16 T4A), which is
        // deliberately left unparsed and unvalidated -- emit `TakerFeeValidated`
        // with an empty identifier and proceed.
        if matches!(dex_fee, DexFee::NoFee) {
            return Ok((Some(MakerSwapCommand::SendPayment), vec![
                MakerSwapEvent::TakerFeeValidated(TransactionIdentifier {
                    tx_hex: Vec::new().into(),
                    tx_hash: Vec::new().into(),
                    chain_refund: None,
                }),
            ]));
        }

        let taker_fee = match self.taker_coin.tx_enum_from_bytes(&payload) {
            Ok(tx) => tx,
            Err(e) => {
                return Ok((Some(MakerSwapCommand::Finish), vec![
                    MakerSwapEvent::TakerFeeValidateFailed(ERRL!("{}", e).into()),
                ]))
            },
        };

        let hash = taker_fee.tx_hash();
        log!({ "Taker fee tx {:02x}", hash });

        let taker_coin_start_block = self.r().data.taker_coin_start_block;

        let mut attempts = 0;
        loop {
            match self
                .taker_coin
                .validate_fee(ValidateFeeArgs {
                    fee_tx: &taker_fee,
                    expected_sender: &*other_taker_coin_htlc_pub,
                    fee_addr: self.net_cfg().dex_fee_addr_raw_pubkey(),
                    dex_fee: &dex_fee,
                    min_block_number: taker_coin_start_block,
                    uuid: self.uuid.as_bytes(),
                })
                .compat()
                .await
            {
                Ok(_) => break,
                Err(err) => {
                    if attempts >= 3 {
                        return Ok((Some(MakerSwapCommand::Finish), vec![
                            MakerSwapEvent::TakerFeeValidateFailed(ERRL!("{}", err).into()),
                        ]));
                    } else {
                        attempts += 1;
                        Timer::sleep(10.).await;
                    }
                },
            };
        }

        let fee_ident = TransactionIdentifier {
            tx_hex: taker_fee.tx_hex().into(),
            tx_hash: hash,
            chain_refund: None,
        };

        Ok((Some(MakerSwapCommand::SendPayment), vec![
            MakerSwapEvent::TakerFeeValidated(fee_ident),
        ]))
    }

    async fn maker_payment(&self) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        self.maker_payment_paced(RESUMED_PAYMENT_PACING).await
    }

    /// One run of the already-sent question for the maker payment (CRD ch.39 R39.11.18).
    async fn ask_maker_payment_sent(&self, secret_hash: &[u8]) -> Result<Option<TransactionEnum>, String> {
        let transaction_f = self
            .maker_coin
            .check_if_my_payment_sent_for_amount(
                self.r().data.maker_payment_lock as u32,
                &*self.r().my_maker_coin_htlc_pub,
                &*self.r().other_maker_coin_htlc_pub,
                secret_hash,
                self.r().data.maker_coin_start_block,
                &self.r().data.maker_coin_swap_contract_address,
                &self.maker_amount,
            )
            .compat();
        transaction_f.await
    }

    /// The maker payment on a coin that saves it before the broadcast (`payment_retry.rs`).
    fn saved_maker_payment(&self, secret_hash: &[u8]) -> SavedPayment<'_> {
        let r = self.r();
        SavedPayment {
            ctx: &self.ctx,
            uuid: self.uuid,
            role: PaymentRole::Maker,
            coin: &self.maker_coin,
            payment: SwapPaymentArgs {
                time_lock: r.data.maker_payment_lock as u32,
                my_pub: r.my_maker_coin_htlc_pub.to_vec(),
                other_pub: r.other_maker_coin_htlc_pub.to_vec(),
                secret_hash: secret_hash.to_vec(),
                amount: self.maker_amount.clone(),
                swap_contract_address: r.data.maker_coin_swap_contract_address.clone(),
                search_from_block: r.data.maker_coin_start_block,
            },
            copy_before_broadcast: None,
        }
    }

    /// The text of the payment-failed event when a new send of the maker payment is too late at `now`.
    ///
    /// ch.51 R17/R29: the send deadline applies only when no payment of ours is on chain yet. A second bound, for every
    /// maker coin: no new send is started after the taker's wait for the maker payment, counted from the validated
    /// taker fee, because the taker has ended the swap by then. Without that time only the send deadline applies.
    fn maker_payment_deadline_passed(&self, now: u64) -> Option<String> {
        let timeout = self.maker_payment_send_deadline();
        if now > timeout {
            return Some(ERRL!("Timeout {} > {}", now, timeout));
        }
        let validated_at = self.taker_fee_validated_at()?;
        taker_wait_for_maker_payment_passed(now, validated_at).then(|| {
            let waited_until = validated_at + TAKER_WAIT_FOR_MAKER_PAYMENT_SECS;
            ERRL!("{}", taker_wait_passed_text(now, waited_until))
        })
    }

    /// What follows a maker payment send that ended with the error `err` (CRD ch.51, status note of 2026-11-28
    /// after R29). Returns the payment the chain holds, which the swap adopts, or the text of the payment-failed
    /// event.
    ///
    /// An error that kept no signed transaction, and a coin without a read for such a send, end the step with the
    /// send's error at once. Otherwise the payment is possibly sent: no new payment is signed, and the coin's read
    /// is asked until it finds the payment, answers "not sent" twice in a row, or the refund deadline passes.
    ///
    /// While the read answers that no node returns the kept transaction and its nonce is unused, the transaction
    /// is broadcast again, not later than the taker's wait for the maker payment and the send deadline allow; a
    /// re-broadcast that a node took counts as the payment sent. A send that every asked node refused is not
    /// broadcast again, and that answer of the read is "not sent" for it. After the bound, when the read gives
    /// that answer [`NO_NODE_TOOK_IT_ASKS`] times in a row, the step ends: the taker has ended the swap by then,
    /// so the maker payment is not needed any more.
    async fn maker_payment_after_failed_send(
        &self,
        err: &TransactionErr,
        secret_hash: &[u8],
        pacing: ResumedPaymentPacing,
    ) -> Result<TransactionEnum, String> {
        let send_error = err.get_plain_text_format();
        let Some(failed_tx) = err.get_tx() else {
            return Err(send_error);
        };
        let lock = self.r().data.maker_payment_lock as u32;
        let start_block = self.r().data.maker_coin_start_block;
        let swap_contract = self.r().data.maker_coin_swap_contract_address.clone();
        let read = || {
            self.maker_coin.check_if_my_payment_sent_after_failed_send(
                &failed_tx,
                lock,
                secret_hash,
                start_block,
                &swap_contract,
            )
        };
        let Some(first_read) = read() else {
            return Err(send_error);
        };
        let mut first_read = Some(first_read);
        let ticker = self.maker_coin.ticker();
        let cap_until = self.wait_refund_until();
        // Both bounds of a new send hold for a re-broadcast too; the earlier one ends it.
        let send_deadline = self.maker_payment_send_deadline();
        let rebroadcast_until = match self.taker_fee_validated_at() {
            Some(validated_at) => send_deadline.min(validated_at + TAKER_WAIT_FOR_MAKER_PAYMENT_SECS),
            None => send_deadline,
        };
        let wait = FailedSendWait {
            kind: err.failed_broadcast_kind(),
            rebroadcast_until,
            // The maker's wait ends once the taker's wait has passed and no node holds the transaction. The taker's
            // wait after its own failed send does not end this way (`taker_payment_after_failed_send`).
            ends_after_asks: Some(NO_NODE_TOOK_IT_ASKS),
            cap_ends_fast_phase: false,
            claim_or_refund: false,
        };
        let answer = ask_after_failed_send(
            &self.uuid,
            FailedSendStep::payment("maker"),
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
                self.maker_coin
                    .rebroadcast_payment_after_failed_send(&failed_tx, lock, secret_hash, &swap_contract)
            },
        )
        .await;
        match answer {
            ResumedPaymentAnswer::Found(tx) => Ok(*tx),
            ResumedPaymentAnswer::NotSent | ResumedPaymentAnswer::NotSentAfterBound => Err(send_error),
            ResumedPaymentAnswer::NoNodeTookIt => Err(no_node_took_it_text(ticker, wait.kind)),
            // `Failed` is not an answer to this question; were it given, the payment would not be known to be
            // absent, so it reads as undetermined.
            ResumedPaymentAnswer::UndeterminedAtCap(e) | ResumedPaymentAnswer::Failed(e) => {
                Err(failed_send_undetermined_at_cap_text("maker", ticker, &e))
            },
            // Only the wait of a claim or a refund ends so; a payment that this wait follows is never signed again (a
            // coin with such a wait does not save its payment first, see `payment_retry.rs`).
            ResumedPaymentAnswer::NonceTaken => Err(failed_send_undetermined_at_cap_text(
                "maker",
                ticker,
                coins::swap_evidence::FAILED_SEND_NONCE_UNUSED,
            )),
        }
    }

    /// [`MakerSwap::maker_payment`] with the waits of a swap resumed at this step given, so a test can shorten
    /// them (CRD ch.39 §39.11.5A).
    async fn maker_payment_paced(
        &self,
        pacing: ResumedPaymentPacing,
    ) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        // ch.51 R71/R72: read the algorithm already selected for this swap
        // rather than recomputing with the 20-byte default -- this is the
        // hash the maker's own on-chain payment must actually commit to.
        let secret_hash = self
            .r()
            .data
            .secret_hash
            .clone()
            .map(|h| h.0)
            .unwrap_or_else(|| dhash160(&self.r().data.secret.0).take().to_vec());

        // CRD ch.39 R39.11.27: a shielded coin's payment in a swap this process started has nothing to find.
        let skip_already_sent = super::skips_already_sent_question(
            &self.maker_coin,
            &self.uuid,
            "maker",
            self.started_in_this_process.load(Ordering::Relaxed),
            self.r().maker_payment.is_some(),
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
            let ticker = self.maker_coin.ticker();
            let cap_until = self.wait_refund_until();
            let answer = ask_already_sent_resumed(&self.uuid, "maker", ticker, question, pacing, cap_until, || {
                self.ask_maker_payment_sent(&secret_hash)
            })
            .await;
            match answer {
                ResumedPaymentAnswer::Found(tx) => Ok(Some(*tx)),
                ResumedPaymentAnswer::NotSent => Ok(None),
                ResumedPaymentAnswer::NotSentAfterBound => {
                    return Ok((Some(MakerSwapCommand::Finish), vec![
                        MakerSwapEvent::MakerPaymentTransactionFailed(
                            self.saved_maker_payment(&secret_hash)
                                .failed_without_send(ERRL!("{}", not_sent_after_bound_text("maker", ticker)))
                                .await,
                        ),
                    ]))
                },
                ResumedPaymentAnswer::UndeterminedAtCap(e) => {
                    return Ok((Some(MakerSwapCommand::Finish), vec![
                        MakerSwapEvent::MakerPaymentTransactionFailed(
                            self.saved_maker_payment(&secret_hash)
                                .failed_without_send(ERRL!(
                                    "{}",
                                    undetermined_at_cap_text("maker", ticker, question, &e)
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
                None if self.maker_coin.saves_payment_before_broadcast() => {
                    let sent = self
                        .saved_maker_payment(&secret_hash)
                        .pay(
                            |now| self.maker_payment_deadline_passed(now),
                            || self.ask_maker_payment_sent(&secret_hash),
                        )
                        .await;
                    match sent {
                        Ok(tx) => tx,
                        Err(error) => {
                            return Ok((Some(MakerSwapCommand::Finish), vec![
                                MakerSwapEvent::MakerPaymentTransactionFailed(error),
                            ]))
                        },
                    }
                },
                None => {
                    if let Some(text) = self.maker_payment_deadline_passed(now_ms() / 1000) {
                        return Ok((Some(MakerSwapCommand::Finish), vec![
                            MakerSwapEvent::MakerPaymentTransactionFailed(text.into()),
                        ]));
                    }

                    let payment_fut = self.maker_coin.send_maker_payment_with_block_lock(
                        self.own_payment_block_lock(),
                        self.r().data.maker_payment_lock as u32,
                        &*self.r().my_maker_coin_htlc_pub,
                        &*self.r().other_maker_coin_htlc_pub,
                        &secret_hash,
                        self.maker_amount.clone(),
                        &self.r().data.maker_coin_swap_contract_address,
                    );

                    match payment_fut.compat().await {
                        Ok(t) => t,
                        Err(err) => {
                            // CRD ch.51 §51.6M, status note of 2026-12-29, item 3: a refusal of the payment's
                            // signatures is named.
                            let ticker = self.maker_coin.ticker();
                            say_refused_signature(&self.uuid, "maker", ticker, "payment", &err.get_plain_text_format());
                            match self.maker_payment_after_failed_send(&err, &secret_hash, pacing).await {
                                Ok(found) => found,
                                Err(text) => {
                                    // CRD ch.51, status note of 2026-12-14 after R50A: the event that ends the wait
                                    // after a failed send holds the transaction that the error of the send kept.
                                    return Ok((Some(MakerSwapCommand::Finish), vec![
                                        MakerSwapEvent::MakerPaymentTransactionFailed(SwapError::of_failed_send(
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
                return Ok((Some(MakerSwapCommand::Finish), vec![
                    MakerSwapEvent::MakerPaymentTransactionFailed(
                        self.saved_maker_payment(&secret_hash)
                            .failed_without_send(ERRL!("{}", e))
                            .await,
                    ),
                ]))
            },
        };

        let tx_hash = transaction.tx_hash();
        log!({ "Maker payment tx {:02x}", tx_hash });

        let tx_ident = TransactionIdentifier {
            tx_hex: transaction.tx_hex().into(),
            tx_hash,
            chain_refund: None,
        };

        Ok((Some(MakerSwapCommand::WaitForTakerPayment), vec![
            MakerSwapEvent::MakerPaymentSent(tx_ident),
        ]))
    }

    async fn wait_for_taker_payment(&self) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        let maker_payment_hex = self.r().maker_payment.as_ref().unwrap().tx_hex.0.clone();
        let msg = SwapMsg::MakerPayment(maker_payment_hex);
        let abort_send_handle = broadcast_swap_message_every(
            self.ctx.clone(),
            swap_topic(&self.uuid),
            msg,
            600.,
            self.p2p_privkey,
            self.node_key_pair,
        );

        let maker_payment_wait_confirm = self.r().data.started_at + (self.r().data.lock_duration * 2) / 5;
        let f = self.maker_coin.wait_for_confirmations(
            &self.r().maker_payment.clone().unwrap().tx_hex,
            self.r().data.maker_payment_confirmations,
            self.r().data.maker_payment_requires_nota.unwrap_or(false),
            maker_payment_wait_confirm,
            WAIT_CONFIRM_INTERVAL,
        );
        if let Err(err) = f.compat().await {
            return Ok((Some(MakerSwapCommand::RefundMakerPayment), vec![
                MakerSwapEvent::MakerPaymentWaitConfirmFailed(
                    ERRL!("!wait for maker payment confirmations: {}", err).into(),
                ),
                MakerSwapEvent::MakerPaymentWaitRefundStarted {
                    wait_until: self.wait_refund_until(),
                },
            ]));
        }

        // wait for 3/5, we need to leave some time space for transaction to be confirmed
        let wait_duration = (self.r().data.lock_duration * 3) / 5;
        let recv_fut = recv_swap_msg(
            self.ctx.clone(),
            |store| store.taker_payment.take(),
            &self.uuid,
            wait_duration,
        );
        let payload = match recv_fut.await {
            Ok(p) => p,
            Err(e) => {
                return Ok((Some(MakerSwapCommand::RefundMakerPayment), vec![
                    MakerSwapEvent::TakerPaymentValidateFailed(e.into()),
                    MakerSwapEvent::MakerPaymentWaitRefundStarted {
                        wait_until: self.wait_refund_until(),
                    },
                ]))
            },
        };
        drop(abort_send_handle);

        let taker_payment = match self.taker_coin.tx_enum_from_bytes(&payload) {
            Ok(tx) => tx,
            Err(err) => {
                return Ok((Some(MakerSwapCommand::RefundMakerPayment), vec![
                    MakerSwapEvent::TakerPaymentValidateFailed(ERRL!("!taker_coin.tx_enum_from_bytes: {}", err).into()),
                    MakerSwapEvent::MakerPaymentWaitRefundStarted {
                        wait_until: self.wait_refund_until(),
                    },
                ]))
            },
        };

        let tx_hash = taker_payment.tx_hash();
        log!({ "Taker payment tx {:02x}", tx_hash });
        let tx_ident = TransactionIdentifier {
            tx_hex: taker_payment.tx_hex().into(),
            tx_hash,
            chain_refund: None,
        };

        Ok((Some(MakerSwapCommand::ValidateTakerPayment), vec![
            MakerSwapEvent::TakerPaymentReceived(tx_ident),
            MakerSwapEvent::TakerPaymentWaitConfirmStarted,
        ]))
    }

    async fn validate_taker_payment(&self) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        self.validate_taker_payment_paced(WAIT_CONFIRM_INTERVAL as f64).await
    }

    /// [`MakerSwap::validate_taker_payment`] with the wait between two repeated payment checks given, so a test
    /// can shorten it (CRD ch.51 §51.6G R100 item 3).
    async fn validate_taker_payment_paced(
        &self,
        recheck_secs: f64,
    ) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        let wait_duration = (self.r().data.lock_duration * 4) / 5;
        let wait_taker_payment = self.r().data.started_at + wait_duration;
        let confirmations = self.r().data.taker_payment_confirmations;

        let wait_f = self
            .taker_coin
            .wait_for_confirmations(
                &self.r().taker_payment.clone().unwrap().tx_hex,
                confirmations,
                self.r().data.taker_payment_requires_nota.unwrap_or(false),
                wait_taker_payment,
                WAIT_CONFIRM_INTERVAL,
            )
            .compat();
        if let Err(err) = wait_f.await {
            return Ok((Some(MakerSwapCommand::RefundMakerPayment), vec![
                MakerSwapEvent::TakerPaymentWaitConfirmFailed(
                    ERRL!("!taker_coin.wait_for_confirmations: {}", err).into(),
                ),
                MakerSwapEvent::MakerPaymentWaitRefundStarted {
                    wait_until: self.wait_refund_until(),
                },
            ]));
        }

        let validate_input = ValidatePaymentInput {
            payment_tx: self.r().taker_payment.clone().unwrap().tx_hex.0,
            time_lock: self.taker_payment_lock.load(Ordering::Relaxed) as u32,
            taker_pub: self.r().other_taker_coin_htlc_pub.to_vec(),
            maker_pub: self.r().my_taker_coin_htlc_pub.to_vec(),
            // ch.51 R71/R72: read the algorithm already selected for this
            // swap; see the comment in maker_payment() above.
            secret_hash: self
                .r()
                .data
                .secret_hash
                .clone()
                .map(|h| h.0)
                .unwrap_or_else(|| dhash160(&self.r().data.secret.0).take().to_vec()),
            amount: self.taker_amount.clone(),
            swap_contract_address: self.r().data.taker_coin_swap_contract_address.clone(),
            try_spv_proof_until: wait_taker_payment,
            confirmations,
        };
        // CRD ch.18 R18.11.84: the taker payment carries the base block lock under either choice.
        let taker_lock = taker_payment_block_lock(self.r().data.lock_duration);
        // CRD ch.51 §51.6G R100 item 3: a payment check that rests on an undetermined read is repeated until the
        // step's own deadline.
        let validated = retry_while_undetermined(
            &self.uuid,
            self.taker_coin.ticker(),
            Read::TakerPaymentCheck,
            recheck_secs,
            wait_taker_payment,
            || {
                self.taker_coin
                    .validate_taker_payment_with_block_lock(validate_input.clone(), taker_lock)
                    .compat()
            },
        )
        .await;

        if let Err(e) = validated {
            return Ok((Some(MakerSwapCommand::RefundMakerPayment), vec![
                MakerSwapEvent::TakerPaymentValidateFailed(ERRL!("!taker_coin.validate_taker_payment: {}", e).into()),
                MakerSwapEvent::MakerPaymentWaitRefundStarted {
                    wait_until: self.wait_refund_until(),
                },
            ]));
        }

        Ok((Some(MakerSwapCommand::SpendTakerPayment), vec![
            MakerSwapEvent::TakerPaymentValidatedAndConfirmed,
        ]))
    }

    async fn spend_taker_payment(&self) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        self.spend_taker_payment_following(CLAIM_WAIT_PACING, KEPT_SEND_PACING)
            .await
    }

    /// Looks at the taker payment before the one new send of the claim that the claim step makes when another
    /// transaction of the address used the nonce of the first one ([`KeptSendEnd::NonceUsed`]). `timeout` is the
    /// four-fifths deadline of the step. A look that does not decide is made again after the wait of `claim`, until
    /// the deadline has passed.
    async fn look_before_new_claim(&self, timeout: u64, claim: ClaimWaitPacing) -> BeforeNewClaim {
        loop {
            if (claim.now_secs)() > timeout {
                return BeforeNewClaim::DoNotSend;
            }
            match self.look_at_claimed_payment(claim.look_bound_secs).await {
                ClaimLook::Spent(tx) => return BeforeNewClaim::Spent(Box::new(tx)),
                ClaimLook::Refunded(_) => return BeforeNewClaim::DoNotSend,
                // The look itself may have run past the deadline.
                ClaimLook::Nothing if (claim.now_secs)() > timeout => return BeforeNewClaim::DoNotSend,
                ClaimLook::Nothing => return BeforeNewClaim::Send,
                ClaimLook::Undetermined(reason) => {
                    debug!(
                        "Swap {}: the look at the taker payment before a new claim is undetermined: {}",
                        id_for_log(&self.uuid),
                        reason
                    );
                    Timer::sleep(claim.look_retry_secs).await;
                },
            }
        }
    }

    /// [`MakerSwap::spend_taker_payment`] with the waits of the look before a new claim and of the follow-up of a
    /// failed send given, so a test can shorten them (CRD ch.51 §51.6M R140 to R144).
    ///
    /// A claim send that ended with an error which kept the signed transaction is followed on a coin that has the
    /// read of a kept transaction: the transaction-helper message is sent at the error, then the wait of R142 runs
    /// not past the four-fifths deadline of this stage. A transaction a node holds is recorded as
    /// `TakerPaymentSpent` and the confirm stage follows (R143); otherwise the step ends with the entry of R118 and
    /// `TakerPaymentSpendFailed` as before (R144).
    ///
    /// When another transaction of the address used the nonce of the kept claim, the claim can never be mined. The
    /// entry of R118 is then written, and the claim is sent once more, at most once in a run of this step, after a
    /// look at the taker payment ([`MakerSwap::look_before_new_claim`]). The new send is followed as the first one.
    /// A claim that the look finds counts as sent. When the new send keeps no transaction, the failure event holds
    /// the one of the first send, unless the node is stopping ([`tx_of_the_failure_event`]).
    async fn spend_taker_payment_following(
        &self,
        claim: ClaimWaitPacing,
        follow: KeptSendPacing,
    ) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        let duration = (self.r().data.lock_duration * 4) / 5;
        let timeout = self.r().data.started_at + duration;

        let now = now_ms() / 1000;
        if now > timeout {
            return Ok((Some(MakerSwapCommand::RefundMakerPayment), vec![
                MakerSwapEvent::TakerPaymentSpendFailed(ERRL!("Timeout {} > {}", now, timeout).into()),
                MakerSwapEvent::MakerPaymentWaitRefundStarted {
                    wait_until: self.wait_refund_until(),
                },
            ]));
        }

        // The claim whose nonce another transaction used, once the step has made its one new send for it. In memory
        // for this run of the step.
        let mut sent_again_for: Option<TransactionEnum> = None;
        // The claim, and whether its transaction-helper message is still to be sent.
        let (transaction, announce) = loop {
            let spend_fut = self.taker_coin.send_maker_spends_taker_payment(
                &self.r().taker_payment.clone().unwrap().tx_hex,
                self.taker_payment_lock.load(Ordering::Relaxed) as u32,
                &*self.r().other_taker_coin_htlc_pub,
                &self.r().data.secret.0,
                self.r().my_taker_coin_htlc_keypair.private().secret.as_slice(),
                &self.r().data.taker_coin_swap_contract_address,
            );
            let err = match spend_fut.compat().await {
                Ok(t) => break (t, true),
                Err(err) => err,
            };
            // CRD ch.51 §51.6M, status note of 2026-12-29, item 3: a refusal of the claim's signatures is named.
            let ticker = self.taker_coin.ticker();
            say_refused_signature(&self.uuid, "maker", ticker, "claim", &err.get_plain_text_format());
            // CRD ch.51 §51.6M R140, R142, R144: a send that kept its transaction is followed on a coin with the
            // read. Its transaction-helper message is sent at the send's error, before the wait.
            let followed = followed_send(&self.taker_coin, &err);
            if let Some(tx) = err.get_tx() {
                broadcast_p2p_tx_msg(
                    &self.ctx,
                    tx_helper_topic(self.taker_coin.ticker()),
                    &tx,
                    &self.p2p_privkey,
                    &self.node_key_pair,
                );
            }
            let end = wait_if_followed(
                followed,
                &self.uuid,
                "maker",
                FollowedStep::Claim,
                Some(timeout),
                follow,
            );
            let (wait_end, nonce_used) = match end.await {
                // R143: the claim a node holds counts as sent.
                KeptSendEnd::Held(kept) => break (*kept, false),
                // R144: the step ends as before; the text says how the wait ended.
                KeptSendEnd::NotHeld(wait_end) => (wait_end, false),
                KeptSendEnd::NonceUsed(wait_end) => (wait_end, true),
            };
            let text = with_wait_end(
                ERRL!(
                    "!taker_coin.send_maker_spends_taker_payment: {}",
                    err.get_plain_text_format()
                ),
                wait_end,
            );
            // CRD ch.51 R118: a claim the run could not send is recorded with the transaction the error kept. For a
            // claim that is sent once more, the entry is written before the new send.
            record_run_send_failure(
                &self.ctx,
                &self.uuid,
                RecoveredSwapAction::SpentOtherPayment,
                self.taker_coin.ticker(),
                err.get_tx(),
                &text,
            )
            .await;
            if let (true, None, Some(kept)) = (nonce_used, &sent_again_for, err.get_tx()) {
                match self.look_before_new_claim(timeout, claim).await {
                    BeforeNewClaim::Send => {
                        info!(
                            "Swap {}: another transaction used the nonce of the claim of the taker payment; the claim \
                             is sent once more ({})",
                            id_for_log(&self.uuid),
                            self.taker_coin.ticker()
                        );
                        sent_again_for = Some(kept);
                        continue;
                    },
                    // R143: the claim on the chain counts as sent.
                    BeforeNewClaim::Spent(found) => break (*found, false),
                    BeforeNewClaim::DoNotSend => (),
                }
            }
            // CRD ch.51, status note of 2026-12-14 after R105: the event holds the transaction the error kept. A new
            // send that ended without one leaves the transaction of the first send, whose entry is written, unless
            // the node is stopping.
            let kept = tx_of_the_failure_event(&err, sent_again_for, self.ctx.is_stopping());
            let text = with_signature_phrase(text, ticker);
            return Ok((Some(MakerSwapCommand::RefundMakerPayment), vec![
                MakerSwapEvent::TakerPaymentSpendFailed(SwapError::of_failed_send(text, kept.as_ref())),
                MakerSwapEvent::MakerPaymentWaitRefundStarted {
                    wait_until: self.wait_refund_until(),
                },
            ]));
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
        log!({ "Taker payment spend tx {:02x}", tx_hash });
        let tx_ident = TransactionIdentifier {
            tx_hex: transaction.tx_hex().into(),
            tx_hash,
            chain_refund: None,
        };

        Ok((Some(MakerSwapCommand::ConfirmTakerPaymentSpend), vec![
            MakerSwapEvent::TakerPaymentSpent(tx_ident),
            MakerSwapEvent::TakerPaymentSpendConfirmStarted,
        ]))
    }

    /// `STAGE-CONFIRM-SPEND` (CRD ch.51 R19, §51.6L R133): the confirmation of the current claim is read until it is
    /// confirmed, the taker's refund of the taker payment is confirmed, or the 30 days after the swap's last lock time
    /// have passed (plan `claim-care-by-chain-time`, Part A); a claim that was mined and failed is sent again (R130), and
    /// on a UTXO-based taker coin a claim that is not confirmed is broadcast again (R138).
    ///
    /// The refund step follows only a lost claim: a confirmed refund of the taker payment, or the resends of the run used
    /// up. The 30 days end the swap with `TakerPaymentSpendConfirmFailed` and no refund attempt; `recover_funds_of_swap`
    /// stays available.
    async fn confirm_taker_payment_spend(
        &self,
        pacing: ClaimWaitPacing,
    ) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        // The claim counts as confirmed only with the swap's own taker-coin confirmation count; a count of zero
        // asks for no confirmation.
        let confirmations = self.r().data.taker_payment_confirmations;
        let wait = ClaimWait {
            claim: self.r().taker_payment_spend.clone().unwrap(),
            confirmations,
            deadline: self.claim_care_end(pacing.care_limit_secs),
            entered_at: (pacing.now_secs)(),
        };
        let end = wait_for_own_claim(self, wait, pacing).await;
        let text = match &end {
            ClaimWaitEnd::Confirmed => {
                return Ok((Some(MakerSwapCommand::Finish), vec![
                    MakerSwapEvent::TakerPaymentSpendConfirmed,
                ]))
            },
            // The 30 days after the last lock time: the swap ends with the failed event of the stage; no claim, refund or
            // other send follows (plan `claim-care-by-chain-time`, decision 9).
            ClaimWaitEnd::AtDeadline { claim, .. } => {
                let text = claim_care_limit_text(self.taker_coin.ticker(), claim);
                return Ok((Some(MakerSwapCommand::Finish), vec![
                    MakerSwapEvent::TakerPaymentSpendConfirmFailed(ERRL!("{}", text).into()),
                ]));
            },
            // R133 item 2: the stage ends at once; the claim is lost, and the refund chain follows.
            ClaimWaitEnd::AttemptsUsedUp { .. } | ClaimWaitEnd::Refunded { .. } => {
                let text = maker_claim_ended_at_once_text(self.taker_coin.ticker(), &end).unwrap_or_default();
                ERRL!("{}", text)
            },
        };
        Ok((Some(MakerSwapCommand::RefundMakerPayment), vec![
            MakerSwapEvent::TakerPaymentSpendConfirmFailed(text.into()),
            MakerSwapEvent::MakerPaymentWaitRefundStarted {
                wait_until: self.wait_refund_until(),
            },
        ]))
    }

    /// CRD ch.51 §51.6L R139: one read of the recorded claim's confirmation, bounded like the confirmation checks of
    /// R83, answers whether the claim was mined and failed.
    ///
    /// The exception is tried only on a taker coin whose claim carries a gas limit; on any other coin nothing is
    /// read and the arm refuses as before. Those coins are the families of R136 whose claim can be mined and fail
    /// and whose swaps are on (EVM and QRC20), so this is enough today. A TRON claim carries no gas limit, and the
    /// send of a TRON claim returns only after the claim is mined at its depth, so nothing is read for it; the
    /// other families of R136 (Tendermint, Solana) have their swaps off.
    async fn recorded_claim_is_mined_and_failed(&self) -> bool {
        if self.taker_coin.legacy_claim_gas_limit(ClaimGasStep::CAP).is_none() {
            return false;
        }
        let Some(claim) = self.r().taker_payment_spend.clone() else {
            return false;
        };
        let bound_secs = NON_FINAL_REFUND_RETRY_SECS.ceil() as u64;
        match self
            .taker_coin
            .wait_for_confirmations(
                &claim.tx_hex,
                1,
                false,
                now_ms() / 1000 + bound_secs,
                WAIT_CONFIRM_INTERVAL,
            )
            .compat()
            .await
        {
            Ok(()) => false,
            Err(e) => {
                debug!(
                    "Swap {}: the read of the recorded claim of the taker payment ended without a confirmation: {}",
                    self.uuid, e
                );
                is_mined_and_failed(&e)
            },
        }
    }

    /// Searches the taker coin's chain for the spend of the taker payment, with the swap's own keys
    /// (CRD ch.51 R82).
    /// A spend that is found is accepted only with the swap's own taker-coin confirmation count, at least one,
    /// checked for at most `confirm_wait_secs`; with fewer it is [`TakerPaymentOutcome::SpentUnconfirmed`].
    async fn look_at_taker_payment(&self, confirm_wait_secs: u64) -> TakerPaymentOutcome {
        // The guard returned by r() is not Send, so the values are read before the await.
        let (taker_payment_hex, my_pub, other_pub, start_block, contract_address, secret_hash, confirmations) = {
            let r = self.r();
            let secret_hash = r
                .data
                .secret_hash
                .clone()
                .map(|h| h.0)
                .unwrap_or_else(|| dhash160(&r.data.secret.0).take().to_vec());
            (
                match r.taker_payment.as_ref() {
                    Some(tx) => tx.tx_hex.clone(),
                    None => return TakerPaymentOutcome::Undetermined("the taker payment is not known".to_owned()),
                },
                r.my_taker_coin_htlc_pub,
                r.other_taker_coin_htlc_pub,
                r.data.taker_coin_start_block,
                r.data.taker_coin_swap_contract_address.clone(),
                secret_hash,
                std::cmp::max(1, r.data.taker_payment_confirmations),
            )
        };
        let timelock = self.taker_payment_lock.load(Ordering::Relaxed) as u32;
        let outcome = classify_taker_payment_search(
            self.taker_coin
                .search_for_swap_tx_spend_other(
                    timelock,
                    my_pub.as_slice(),
                    other_pub.as_slice(),
                    &secret_hash,
                    &taker_payment_hex,
                    start_block,
                    &contract_address,
                )
                .await,
        );
        let TakerPaymentOutcome::SpentByUs(tx) = outcome else {
            return outcome;
        };
        // A claim that is only in a mempool is not a spend yet: if it drops, the taker can refund.
        match confirm_found_spend(&self.taker_coin, &tx, confirmations, confirm_wait_secs).await {
            Ok(()) => TakerPaymentOutcome::SpentByUs(tx),
            Err(e) => TakerPaymentOutcome::SpentUnconfirmed(e),
        }
    }

    /// The recovery's look at the taker payment (CRD ch.51 R83): the search uses the key that rebuilds the taker
    /// payment's script, as the recovery's own spend of it does. A spend or a refund that is found counts only
    /// with one confirmation; a refund that cannot be confirmed is reported as undetermined.
    async fn look_at_taker_payment_for_recovery(
        &self,
        secret_hash: &[u8],
        stages: &RecoveryStages,
    ) -> TakerPaymentOutcome {
        // The guard returned by r() is not Send, so the values are read before the await.
        let (taker_payment_hex, other_pub, my_pub, my_keypair, start_block, contract_address, saved_privkey, unique) = {
            let r = self.r();
            (
                match r.taker_payment.as_ref() {
                    Some(tx) => tx.tx_hex.clone(),
                    None => return TakerPaymentOutcome::Undetermined("the taker payment is not known".to_owned()),
                },
                r.other_taker_coin_htlc_pub,
                r.my_taker_coin_htlc_pub,
                r.my_taker_coin_htlc_keypair,
                r.data.taker_coin_start_block,
                r.data.taker_coin_swap_contract_address.clone(),
                r.data.taker_coin_htlc_privkey,
                maker_htlc_key_input(&r.data),
            )
        };
        let timelock = self.taker_payment_lock.load(Ordering::Relaxed) as u32;
        let (derived_keypair, saved_keypair) =
            match recovery_key_pairs(&self.taker_coin, &unique, my_keypair, &saved_privkey) {
                Ok(pairs) => pairs,
                Err(e) => return TakerPaymentOutcome::Undetermined(e),
            };
        let taker_key = match resolve_recovery_htlc_key(RecoveryKeyRequest {
            ctx: &self.ctx,
            coin: &self.taker_coin,
            owner: PaymentOwner::Other,
            per_swap_pubkey: my_pub,
            derived_keypair,
            saved_keypair,
            other_pubkey: other_pub.as_slice(),
            time_lock: timelock,
            secret_hash,
            payment_tx: &taker_payment_hex,
            stages,
        })
        .await
        {
            Ok(key) => key,
            Err(e) => return TakerPaymentOutcome::Undetermined(e),
        };
        stages.enter(
            RecoveryStage::SearchSpend,
            &self.taker_coin,
            Some(&taker_payment_hex),
            Some(HtlcDetectionParams {
                time_lock: timelock,
                first_pub: other_pub.to_vec(),
                second_pub: taker_key.pubkey.to_vec(),
                secret_hash: secret_hash.to_vec(),
            }),
        );
        let outcome = classify_taker_payment_search(
            self.taker_coin
                .search_for_swap_tx_spend_other(
                    timelock,
                    taker_key.pubkey.as_slice(),
                    other_pub.as_slice(),
                    secret_hash,
                    &taker_payment_hex,
                    start_block,
                    &contract_address,
                )
                .await,
        );
        let confirm_secs = NON_FINAL_REFUND_RETRY_SECS.ceil() as u64;
        match outcome {
            TakerPaymentOutcome::SpentByUs(tx) => {
                match confirm_found_spend(&self.taker_coin, &tx, 1, confirm_secs).await {
                    Ok(()) => TakerPaymentOutcome::SpentByUs(tx),
                    Err(e) => TakerPaymentOutcome::SpentUnconfirmed(e),
                }
            },
            TakerPaymentOutcome::RefundedByTaker(tx) => {
                match confirm_found_spend(&self.taker_coin, &tx, 1, confirm_secs).await {
                    Ok(()) => TakerPaymentOutcome::RefundedByTaker(tx),
                    Err(e) => TakerPaymentOutcome::Undetermined(format!("the refund is found but not confirmed: {e}")),
                }
            },
            other => other,
        }
    }

    /// The look of the recovery of a record that holds its confirmed claim (plan `legacy-claim-finality-and-fee-raise`,
    /// part 2), see [`recheck_confirmed_claim`]: the claim found counts at the swap's own taker-coin count, at least
    /// one, and the taker's refund with one confirmation, as CRD ch.51 R83 reads it; each read is bounded as R83's are.
    async fn recheck_confirmed_claim(
        &self,
        secret_hash: &[u8],
        stages: &RecoveryStages,
    ) -> Result<ClaimRecheck, String> {
        let (taker_payment, detection, confirmations) = {
            let r = self.r();
            (
                r.taker_payment.as_ref().map(|tx| tx.tx_hex.0.clone()),
                HtlcDetectionParams {
                    time_lock: self.taker_payment_lock.load(Ordering::Relaxed) as u32,
                    first_pub: r.other_taker_coin_htlc_pub.to_vec(),
                    second_pub: r.my_taker_coin_htlc_pub.to_vec(),
                    secret_hash: secret_hash.to_vec(),
                },
                std::cmp::max(1, r.data.taker_payment_confirmations),
            )
        };
        stages.enter(
            RecoveryStage::SearchSpend,
            &self.taker_coin,
            taker_payment.as_deref(),
            Some(detection),
        );
        let bound_secs = NON_FINAL_REFUND_RETRY_SECS.ceil() as u64;
        recheck_confirmed_claim(
            self,
            RecheckTexts {
                confirmed: "Taker payment spend transaction has been sent and confirmed",
                payment: "taker payment",
                counterparty: "taker",
            },
            |claim| async move { confirm_found_spend(&self.taker_coin, &claim, confirmations, bound_secs).await },
            |refund| async move { confirm_found_spend(&self.taker_coin, &refund, 1, bound_secs).await },
        )
        .await
    }

    /// The read of the maker payment before the recovery sends the claim again after its look found the taker payment
    /// unspent (follow-up to plan `legacy-claim-finality-and-fee-raise`, part 2): the spend search of the maker
    /// payment as [`MakerSwap::own_refund_on_chain`] makes it, on every coin, bounded to [`OWN_REFUND_READ_SECS`]. The
    /// answer is [`own_payment_allows_claim`]'s. A record without the maker payment has none to read.
    async fn own_payment_before_claim_again(&self, secret_hash: &[u8], stages: &RecoveryStages) -> Result<(), String> {
        let (maker_payment, maker_payment_lock, my_pub, other_pub, start_block, swap_contract_address) = {
            let r = self.r();
            let Some(maker_payment) = r.maker_payment.as_ref().map(|tx| tx.tx_hex.0.clone()) else {
                return Ok(());
            };
            (
                maker_payment,
                r.data.maker_payment_lock as u32,
                r.my_maker_coin_htlc_pub,
                r.other_maker_coin_htlc_pub,
                r.data.maker_coin_start_block,
                r.data.maker_coin_swap_contract_address.clone(),
            )
        };
        stages.enter(
            RecoveryStage::SearchSpend,
            &self.maker_coin,
            Some(&maker_payment),
            Some(HtlcDetectionParams {
                time_lock: maker_payment_lock,
                first_pub: my_pub.to_vec(),
                second_pub: other_pub.to_vec(),
                secret_hash: secret_hash.to_vec(),
            }),
        );
        // The read leads to a claim, so it needs two agreeing hosts also inside the relaxing scope of the recovery:
        // the scope around it relaxes nothing.
        let read = within(
            OneHostScope::watching(),
            self.maker_coin
                .search_for_swap_tx_spend_my(
                    maker_payment_lock,
                    my_pub.as_slice(),
                    other_pub.as_slice(),
                    secret_hash,
                    &maker_payment,
                    start_block,
                    &swap_contract_address,
                )
                .timeout_secs(OWN_REFUND_READ_SECS),
        )
        .await;
        own_payment_allows_claim(self.maker_coin.ticker(), "maker payment", read)
    }

    /// What the claim that the recovery sends again after its look needs (plan part 2): the swap's secret, and on a coin
    /// whose claim is a UTXO-based transaction the recorded claim, whose bytes are broadcast first.
    async fn claim_again(&self, secret_hash: &[u8]) -> Result<ClaimAgain, String> {
        let (own, recorded) = {
            let r = self.r();
            (r.data.secret.0, r.taker_payment_spend.clone())
        };
        let Some(recorded) = recorded else {
            return ERR!("The recorded claim of the taker payment is not known; nothing was built");
        };
        let secret = secret_of_claim_again(&self.taker_coin, secret_hash, &own, &recorded.tx_hex).await?;
        let recorded_bytes = self.taker_coin.claim_is_utxo_transaction().then_some(recorded);
        Ok(ClaimAgain { secret, recorded_bytes })
    }

    /// The read of the maker's own payment on a coin that reads it before its refund is sent (CRD ch.51, status note
    /// of 2026-12-19 after R118, item 4; [`coins::SwapOps::reads_own_refund_before_refund_send`]): the agreed spend
    /// read of the maker payment, bounded to [`OWN_REFUND_READ_SECS`]. A payment the read shows refunded ends the step
    /// with `MakerPaymentRefunded`, carrying the transaction of the refund's log or, when no agreeing node returned it,
    /// the empty transaction identifier of R14. `None` for every other outcome: the step goes on as before.
    async fn own_refund_on_chain(&self, secret_hash: &[u8]) -> Option<Vec<MakerSwapEvent>> {
        if !self.maker_coin.reads_own_refund_before_refund_send() {
            return None;
        }
        let maker_payment = self.r().maker_payment.as_ref()?.tx_hex.0.clone();
        let maker_payment_lock = self.r().data.maker_payment_lock as u32;
        let my_maker_coin_htlc_pub = self.r().my_maker_coin_htlc_pub;
        let other_maker_coin_htlc_pub = self.r().other_maker_coin_htlc_pub;
        let maker_coin_start_block = self.r().data.maker_coin_start_block;
        let swap_contract_address = self.r().data.maker_coin_swap_contract_address.clone();
        let read = self
            .maker_coin
            .search_for_swap_tx_spend_my(
                maker_payment_lock,
                my_maker_coin_htlc_pub.as_slice(),
                other_maker_coin_htlc_pub.as_slice(),
                secret_hash,
                &maker_payment,
                maker_coin_start_block,
                &swap_contract_address,
            )
            .timeout_secs(OWN_REFUND_READ_SECS)
            .await;
        let refund = match read {
            Ok(Ok(Some(FoundSwapTxSpend::Refunded(tx)))) => {
                log!({"Swap {}: the maker payment is already refunded in {}", id_for_log(&self.uuid), refund_in_text(&tx)});
                TransactionIdentifier::of_transaction(&tx)
            },
            Ok(Ok(Some(FoundSwapTxSpend::RefundedWithoutTx))) => {
                log!({"Swap {}: the swap contract shows the maker payment refunded; no node returned the refund's transaction", id_for_log(&self.uuid)});
                TransactionIdentifier::empty()
            },
            Ok(Ok(_)) => return None,
            Ok(Err(e)) => {
                debug!(
                    "Swap {}: the read of the maker payment before its refund: {}",
                    id_for_log(&self.uuid),
                    e
                );
                return None;
            },
            Err(timeout) => {
                debug!(
                    "Swap {}: the read of the maker payment before its refund did not finish: {}",
                    id_for_log(&self.uuid),
                    timeout
                );
                return None;
            },
        };
        Some(vec![MakerSwapEvent::MakerPaymentRefunded(Some(refund))])
    }

    /// The wait for the chain's refund of the maker payment, for a coin whose payments the chain refunds by itself
    /// (CRD ch.18, status note of 2026-12-29 after D18.11.3, item 2): in place of the gate and the send of the refund,
    /// the state of the maker's own HTLC is polled at the coin's interval. It is read at once, so a payment the chain
    /// refunded while the node was off ends the step without a wait for the wall-clock lock time (item 5).
    ///
    /// A refunded payment ends the step with `MakerPaymentRefunded` carrying the refund by the chain. A payment the
    /// other side claimed ends the wait with [`ChainRefundEnd::Claimed`]. A payment still open when the chain is past
    /// the expiry height and the grace blocks, and not before the step's own refund deadline, ends the step with
    /// `MakerPaymentRefundFailed`. A read that fails is read again until the cap of an undetermined read (CRD ch.51
    /// §51.6G R100 item 3).
    async fn wait_for_chain_refund(
        &self,
        secret_hash: &[u8],
        now_secs: fn() -> u64,
        read_timeout_secs: f64,
    ) -> ChainRefundEnd {
        let Some(payment) = self.r().maker_payment.as_ref().map(|tx| tx.tx_hex.0.clone()) else {
            return ChainRefundEnd::NoPayment;
        };
        let ticker = self.maker_coin.ticker();
        let locktime = self.r().data.maker_payment_lock;
        let poll_secs = self.maker_coin.chain_refund_poll_secs();
        let mut first_could_act: Option<u64> = None;
        let mut read_log = WaitLog::new();
        loop {
            let look = self
                .maker_coin
                .look_at_own_payment_for_chain_refund(&payment, secret_hash)
                .timeout_secs(read_timeout_secs)
                .await;
            let reason = match look {
                Ok(Ok(OwnPaymentLook::Settled(FoundSwapTxSpend::Refunded(tx)))) => {
                    log!({"Swap {}: the chain refunded the maker payment", id_for_log(&self.uuid)});
                    return ChainRefundEnd::Done(vec![MakerSwapEvent::MakerPaymentRefunded(Some(
                        TransactionIdentifier::of_transaction(&tx),
                    ))]);
                },
                // The maker needs no claim transaction to know that its payment was claimed: the state is enough.
                Ok(Ok(OwnPaymentLook::Settled(FoundSwapTxSpend::Spent(_)) | OwnPaymentLook::Completed)) => {
                    info!(
                        "Swap {}: the maker payment on {} is claimed by the other side",
                        id_for_log(&self.uuid),
                        ticker
                    );
                    return ChainRefundEnd::Claimed;
                },
                Ok(Ok(OwnPaymentLook::Settled(FoundSwapTxSpend::RefundedWithoutTx))) => {
                    "the look showed a refund without a transaction".to_owned()
                },
                Ok(Ok(OwnPaymentLook::Open { overdue })) => {
                    if overdue && now_secs() >= self.wait_refund_until() {
                        return ChainRefundEnd::Done(vec![MakerSwapEvent::MakerPaymentRefundFailed(
                            ERRL!("{}", chain_refund_overdue_text(ticker, "maker")).into(),
                        )]);
                    }
                    Timer::sleep(poll_secs).await;
                    continue;
                },
                Ok(Err(e)) => e,
                Err(timeout) => format!("the look did not finish: {timeout}"),
            };
            // A read that gave no answer: the step waits and reads again, up to the cap counted from the first
            // moment the refund could act.
            let now = now_secs();
            if now >= locktime {
                first_could_act.get_or_insert(now);
            }
            if undetermined_refund_deadline(self.wait_refund_until(), first_could_act)
                .is_some_and(|deadline| now >= deadline)
            {
                return ChainRefundEnd::Done(vec![MakerSwapEvent::MakerPaymentRefundFailed(
                    ERRL!("{}", maker_refund_gate_cap_text(ticker, &reason)).into(),
                )]);
            }
            read_log.note(&self.uuid, ticker, Read::Gate, &reason);
            Timer::sleep(poll_secs).await;
        }
    }

    async fn refund_maker_payment(&self) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        self.refund_maker_payment_retrying(NON_FINAL_REFUND_RETRY_SECS).await
    }

    /// [`MakerSwap::refund_maker_payment`] with the wait after a non-final rejection given, so a test can
    /// shorten it (CRD ch.39 R39.5.13).
    async fn refund_maker_payment_retrying(
        &self,
        non_final_retry_secs: f64,
    ) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        self.refund_maker_payment_paced(non_final_retry_secs, clock_secs).await
    }

    /// [`MakerSwap::refund_maker_payment_retrying`] with the clock of the undetermined-read cap given
    /// (seconds since the epoch), so a test can control it (CRD ch.51 §51.6G R100 item 3).
    async fn refund_maker_payment_paced(
        &self,
        non_final_retry_secs: f64,
        now_secs: fn() -> u64,
    ) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        self.refund_maker_payment_following(non_final_retry_secs, now_secs, KEPT_SEND_PACING)
            .await
    }

    /// [`MakerSwap::refund_maker_payment_paced`] with the waits of the follow-up of a failed send given, so a test
    /// can shorten them (CRD ch.51 §51.6M R140 to R144).
    ///
    /// A refund send that ended with an error which kept the signed transaction is followed on a coin that has the
    /// read of a kept transaction: the transaction-helper message is sent at the error, then the wait of R142 runs.
    /// A transaction a node holds is recorded as `MakerPaymentRefunded` (R143); otherwise the step ends with the
    /// entry of R118 and `MakerPaymentRefundFailed` as before (R144).
    ///
    /// When another transaction of the address used the nonce of the kept refund, the entry of R118 is written and
    /// the step goes round its loop once more, at most once in a run: the gate and the look at the taker payment are
    /// made again before the new send, which is followed as the first one. Before a failure of the new send is
    /// recorded, the first refund is read once more: the contract refuses a second refund of a payment whose first
    /// one was mined. When the new send keeps no transaction, the failure event holds the one of the first send, unless
    /// the node is stopping ([`tx_of_the_failure_event`]).
    async fn refund_maker_payment_following(
        &self,
        non_final_retry_secs: f64,
        now_secs: fn() -> u64,
        follow: KeptSendPacing,
    ) -> Result<(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), String> {
        let locktime = self.r().data.maker_payment_lock;
        // The first moment the refund could act, for the cap of an undetermined read: the first `CanRefundNow`,
        // or the first undetermined gate answer or look at or after the lock time. In memory for this run of the
        // step, so a restart counts a fresh hour.
        let mut first_could_act: Option<u64> = None;
        // CRD ch.51 R79-R81: the refund wait reads the tip height of the paying coin between its sleeps.
        let mut stale_tip_watch = StaleTipWatch::new();
        // CRD ch.51 R82: a swap that reached the claim step looks at the taker payment before it refunds.
        let claim_step_reached =
            self.taker_payment_spend_attempted.load(Ordering::Relaxed) && self.r().taker_payment.is_some();
        // The warning is written once per distinct situation; its repeats are logged at debug.
        let mut warned_unconfirmed = false;
        // CRD ch.51 §51.6G R100 item 9: one WARN per refund step for each read that could not be determined.
        let mut evidence_log = WaitLog::new();
        let mut gate_log = WaitLog::new();
        // The refund whose nonce another transaction used, once the step goes round for its one new send. In memory
        // for this run of the step.
        let mut sent_again_for: Option<TransactionEnum> = None;
        // CRD ch.51 §51.6G, status note of 2026-12-19: the scope of the gate reads, and the one more attempt on one
        // host's answer at the cap. The look at the taker payment is never read inside it.
        let mut one_host = OneHostTry::new();
        // Whether the read of the maker's own payment before the first send was made (CRD ch.51, status note of
        // 2026-12-19 after R118, item 4). In memory for this run of the step.
        let mut own_refund_read = false;
        // CRD ch.18, status note of 2026-12-29 after D18.11.3, item 2: for a coin whose payments the chain refunds by
        // itself the wall-clock gate and the send are replaced by the wait for the chain's refund below; the look at the
        // taker payment of a swap that reached the claim step stays before it.
        let refunded_by_chain = self.maker_coin.refunds_own_payment_by_chain();
        // The refund, and whether its transaction-helper message is still to be sent.
        let (transaction, announce) = loop {
            loop {
                if refunded_by_chain {
                    break;
                }
                let gate = within(
                    one_host.scope_for_read(),
                    self.maker_coin.can_refund_htlc(locktime).compat(),
                );
                match gate.await {
                    Ok(CanRefundHtlc::CanRefundNow) => {
                        first_could_act.get_or_insert(now_secs());
                        break;
                    },
                    Ok(CanRefundHtlc::HaveToWait(to_sleep)) => {
                        sleep_observing_tip(&self.maker_coin, &self.uuid, to_sleep as f64, &mut stale_tip_watch).await
                    },
                    Err(e) => {
                        // CRD ch.51 §51.6G R100 items 3 and 9: an undetermined chain time is read again.
                        if is_undetermined(&e) {
                            // CRD ch.51 §51.6G, status note of 2026-12-19, item 2: one host's "not yet" in the one
                            // more attempt is a wait with growing pauses, read again in the relaxing scope; it ends
                            // the step only 30 days after the lock time. A pause is slept in steps, so that a stop of
                            // the node cuts it short.
                            let ticker = self.maker_coin.ticker();
                            let step = non_final_retry_secs;
                            let single =
                                one_host.waits_on_single_not_yet(&self.uuid, ticker, locktime, now_secs(), step);
                            if let Some(mut left) = single {
                                while left > 0. {
                                    let slice = if step > 0. { left.min(step) } else { left };
                                    sleep_observing_tip(&self.maker_coin, &self.uuid, slice, &mut stale_tip_watch)
                                        .await;
                                    left -= slice;
                                    if self.ctx.is_stopping() {
                                        break;
                                    }
                                }
                                continue;
                            }
                            // The cap of every read a refund step rests on, counted from the first moment the
                            // refund could act.
                            let now = now_secs();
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
                                return Ok((Some(MakerSwapCommand::Finish), vec![
                                    MakerSwapEvent::MakerPaymentRefundFailed(
                                        ERRL!("{}", maker_refund_gate_cap_text(self.maker_coin.ticker(), &e)).into(),
                                    ),
                                ]));
                            }
                            gate_log.note(&self.uuid, self.maker_coin.ticker(), Read::Gate, &e);
                        } else {
                            error!("Error {} on can_refund_htlc, retrying in 30 seconds", e);
                        }
                        Timer::sleep(non_final_retry_secs).await;
                    },
                }
            }

            if claim_step_reached {
                match self.look_at_taker_payment(non_final_retry_secs.ceil() as u64).await {
                    TakerPaymentOutcome::SpentByUs(tx) => {
                        info!(
                            "Swap {}: the spend of the taker payment is on the chain; the maker payment is not refunded ({})",
                            self.uuid,
                            self.taker_coin.ticker()
                        );
                        let mut events = Vec::with_capacity(2);
                        if self.r().taker_payment_spend.is_none() {
                            events.push(MakerSwapEvent::TakerPaymentSpent(
                                TransactionIdentifier::of_transaction(&tx),
                            ));
                        }
                        events.push(MakerSwapEvent::TakerPaymentSpendConfirmed);
                        return Ok((Some(MakerSwapCommand::Finish), events));
                    },
                    TakerPaymentOutcome::RefundedByTaker(_) | TakerPaymentOutcome::Unspent => (),
                    TakerPaymentOutcome::Undetermined(reason) => {
                        let ticker = self.taker_coin.ticker();
                        debug!("Swap {}: the taker payment search failed: {}", self.uuid, reason);
                        // CRD ch.51 §51.6G R100 item 3: a look that gave no determined answer, undetermined by
                        // the two-node rule or failed for any other reason, is held. The cap counts from the
                        // first moment the refund could act and ends the step with `MakerPaymentRefundFailed`
                        // naming the kind of failure; the reason goes to the debug log only (CRD ch.51 R80).
                        let now = now_secs();
                        if now >= locktime {
                            first_could_act.get_or_insert(now);
                        }
                        if undetermined_refund_deadline(self.wait_refund_until(), first_could_act)
                            .is_some_and(|deadline| now >= deadline)
                        {
                            return Ok((Some(MakerSwapCommand::Finish), vec![
                                MakerSwapEvent::MakerPaymentRefundFailed(
                                    ERRL!("{}", maker_refund_cap_text(ticker, &reason)).into(),
                                ),
                            ]));
                        }
                        evidence_log.note(&self.uuid, ticker, Read::Look, &reason);
                        Timer::sleep(non_final_retry_secs).await;
                        continue;
                    },
                    TakerPaymentOutcome::SpentUnconfirmed(reason) => {
                        let ticker = self.taker_coin.ticker();
                        debug!(
                            "Swap {}: the confirmation check of the taker payment spend failed: {}",
                            id_for_log(&self.uuid),
                            reason
                        );
                        if now_secs() >= self.wait_refund_until() {
                            return Ok((Some(MakerSwapCommand::Finish), vec![
                                MakerSwapEvent::MakerPaymentRefundFailed(
                                    ERRL!(
                                        "the claim of the taker payment on {} is found but not confirmed; the maker payment is not refunded; manual recovery applies",
                                        ticker
                                    )
                                    .into(),
                                ),
                            ]));
                        }
                        let text = format!(
                            "Swap {}: the claim of the taker payment on {} is found but not confirmed, the maker payment is not refunded, retrying in {} s",
                            self.uuid, ticker, non_final_retry_secs
                        );
                        if std::mem::replace(&mut warned_unconfirmed, true) {
                            debug!("{}", text);
                        } else {
                            warn!("{}", text);
                        }
                        Timer::sleep(non_final_retry_secs).await;
                        continue;
                    },
                }
            }

            // ch.51 R71/R72: must match whatever algorithm was actually used to
            // build the maker payment being refunded here; see the comment in
            // maker_payment() above.
            let secret_hash = self
                .r()
                .data
                .secret_hash
                .clone()
                .map(|h| h.0)
                .unwrap_or_else(|| dhash160(&self.r().data.secret.0).take().to_vec());
            if refunded_by_chain {
                match self
                    .wait_for_chain_refund(&secret_hash, now_secs, OWN_REFUND_READ_SECS)
                    .await
                {
                    ChainRefundEnd::Done(events) => return Ok((Some(MakerSwapCommand::Finish), events)),
                    // The other side claimed the maker payment: it is not refunded.
                    ChainRefundEnd::Claimed => {
                        // The look above found no claim of the taker payment of this side. With the taker payment known
                        // the claim path is taken first; the refund step ends only when that claim is impossible.
                        let failed = MakerSwapEvent::MakerPaymentRefundFailed(
                            ERRL!("{}", own_payment_claimed_text(self.maker_coin.ticker())).into(),
                        );
                        if self.r().taker_payment.is_none() {
                            return Ok((Some(MakerSwapCommand::Finish), vec![failed]));
                        }
                        let (command, mut events) =
                            self.spend_taker_payment_following(CLAIM_WAIT_PACING, follow).await?;
                        if matches!(command, Some(MakerSwapCommand::RefundMakerPayment)) {
                            // The claim failed: its events stay, the wait for a refund that cannot come is dropped.
                            events.retain(|e| !matches!(e, MakerSwapEvent::MakerPaymentWaitRefundStarted { .. }));
                            events.push(failed);
                            return Ok((Some(MakerSwapCommand::Finish), events));
                        }
                        return Ok((command, events));
                    },
                    ChainRefundEnd::NoPayment => (),
                }
            }
            // CRD ch.51, status note of 2026-12-19 after R118, item 4: once in the step, before the first send, the
            // maker's own payment is read; a refund it shows ends the step and nothing is sent.
            if !own_refund_read {
                own_refund_read = true;
                if let Some(events) = self.own_refund_on_chain(&secret_hash).await {
                    return Ok((Some(MakerSwapCommand::Finish), events));
                }
            }
            let spend_fut = self.maker_coin.send_maker_refunds_payment(
                &self.r().maker_payment.clone().unwrap().tx_hex,
                self.r().data.maker_payment_lock as u32,
                &*self.r().other_maker_coin_htlc_pub,
                &secret_hash,
                self.r().my_maker_coin_htlc_keypair.private().secret.as_slice(),
                &self.r().data.maker_coin_swap_contract_address,
            );

            // The send's own reads toward the refund are read in the same scope as the gate.
            match within(one_host.scope_for_read(), spend_fut.compat()).await {
                Ok(t) => break (t, true),
                Err(err) => {
                    let rejection = err.get_plain_text_format();
                    // CRD ch.51 §51.6M, status note of 2026-12-29, item 3: a refusal of the refund's signatures is
                    // named.
                    say_refused_signature(&self.uuid, "maker", self.maker_coin.ticker(), "refund", &rejection);
                    // R39.5.13: a refund the node rejected as non-final goes back to the gate until the
                    // refund deadline; nothing is published, the next attempt builds a fresh refund.
                    if let Some(node_text) =
                        retried_refund_rejection(&self.maker_coin, &rejection, now_secs(), self.wait_refund_until())
                    {
                        warn!(
                            "{}",
                            non_final_retry_text(&self.uuid, self.maker_coin.ticker(), "maker", non_final_retry_secs)
                        );
                        debug!(
                            "Swap {}: the node's text of the non-final rejection: {}",
                            self.uuid, node_text
                        );
                        Timer::sleep(non_final_retry_secs).await;
                        continue;
                    }

                    // CRD ch.51, status note of 2026-12-19 after R118, item 4: a refusal because the payment is no
                    // longer in the sent state comes from one node and concludes nothing on its own. It starts the read
                    // of the maker's own payment; a read that does not conclude leaves the step as before.
                    if self.maker_coin.reads_own_refund_before_refund_send() && is_not_in_sent_state(&rejection) {
                        if let Some(events) = self.own_refund_on_chain(&secret_hash).await {
                            return Ok((Some(MakerSwapCommand::Finish), events));
                        }
                    }

                    // CRD ch.51 §51.6M R140, R142, R144: a send that kept its transaction is followed on a coin
                    // with the read. Its transaction-helper message is sent at the send's error, before the wait.
                    let followed = followed_send(&self.maker_coin, &err);
                    if let Some(tx) = err.get_tx() {
                        broadcast_p2p_tx_msg(
                            &self.ctx,
                            tx_helper_topic(self.maker_coin.ticker()),
                            &tx,
                            &self.p2p_privkey,
                            &self.node_key_pair,
                        );
                    }
                    let end = wait_if_followed(followed, &self.uuid, "maker", FollowedStep::Refund, None, follow);
                    let (wait_end, nonce_used) = match end.await {
                        // R143: the refund a node holds counts as sent.
                        KeptSendEnd::Held(kept) => break (*kept, false),
                        KeptSendEnd::NotHeld(wait_end) => (wait_end, false),
                        KeptSendEnd::NonceUsed(wait_end) => (wait_end, true),
                    };
                    // R143: the refund of the first send may have been mined meanwhile and be the reason why the new
                    // send was refused.
                    if let Some(first) = sent_again_for.as_ref() {
                        if kept_refund_is_held(&self.maker_coin, first).await {
                            break (first.clone(), false);
                        }
                    }

                    let text = with_wait_end(ERRL!("!maker_coin.send_maker_refunds_payment: {}", rejection), wait_end);
                    // CRD ch.51 R118: a refund the run could not send is recorded with the transaction the error kept.
                    // For a refund that is sent once more, the entry is written before the new send.
                    record_run_refund_failure(
                        &self.ctx,
                        &self.uuid,
                        self.maker_coin.ticker(),
                        err.get_tx(),
                        &text,
                        one_host.took_single(&self.uuid, self.maker_coin.ticker()),
                    )
                    .await;
                    if let (true, None, Some(kept)) = (nonce_used, &sent_again_for, err.get_tx()) {
                        info!(
                            "Swap {}: another transaction used the nonce of the refund of the maker payment; the \
                             refund is sent once more after the same checks ({})",
                            id_for_log(&self.uuid),
                            self.maker_coin.ticker()
                        );
                        sent_again_for = Some(kept);
                        continue;
                    }
                    // CRD ch.51, status note of 2026-12-14 after R105: the event holds the transaction the error kept.
                    // A new send that ended without one leaves the transaction of the first send, whose entry is
                    // written, unless the node is stopping.
                    let kept = tx_of_the_failure_event(&err, sent_again_for, self.ctx.is_stopping());
                    let text = with_signature_phrase(text, self.maker_coin.ticker());
                    return Ok((Some(MakerSwapCommand::Finish), vec![
                        MakerSwapEvent::MakerPaymentRefundFailed(SwapError::of_failed_send(text, kept.as_ref())),
                    ]));
                },
            }
        };

        if announce {
            broadcast_p2p_tx_msg(
                &self.ctx,
                tx_helper_topic(self.maker_coin.ticker()),
                &transaction,
                &self.p2p_privkey,
                &self.node_key_pair,
            );
        }

        let tx_hash = transaction.tx_hash();
        log!({ "Maker payment refund tx {:02x}", tx_hash });
        // CRD ch.51 §51.6G, status note of 2026-12-19, item 8: a refund sent on one host's answer is recorded and
        // ends the step with its failure event, which names it.
        if one_host.took_single(&self.uuid, self.maker_coin.ticker()) {
            record_run_refund_on_one_host(&self.ctx, &self.uuid, self.maker_coin.ticker(), &transaction).await;
            let text = one_host_refund_text(self.maker_coin.ticker(), &tx_hash);
            return Ok((Some(MakerSwapCommand::Finish), vec![
                MakerSwapEvent::MakerPaymentRefundFailed(ERRL!("{}", text).into()),
            ]));
        }
        let tx_ident = TransactionIdentifier {
            tx_hex: transaction.tx_hex().into(),
            tx_hash,
            chain_refund: None,
        };

        Ok((Some(MakerSwapCommand::Finish), vec![
            MakerSwapEvent::MakerPaymentRefunded(Some(tx_ident)),
        ]))
    }

    pub async fn load_from_db_by_uuid(
        ctx: MmArc,
        maker_coin: MmCoinEnum,
        taker_coin: MmCoinEnum,
        swap_uuid: &Uuid,
    ) -> Result<(Self, Option<MakerSwapCommand>), String> {
        let saved = match SavedSwap::load_my_swap_from_db(&ctx, *swap_uuid).await {
            Ok(Some(saved)) => saved,
            Ok(None) => return ERR!("Couldn't find a swap with the uuid '{}'", swap_uuid),
            Err(e) => return ERR!("{}", e),
        };
        let saved = match saved {
            SavedSwap::Maker(swap) => swap,
            SavedSwap::Taker(_) => return ERR!("Can not load MakerSwap from SavedSwap::Taker uuid: {}", swap_uuid),
        };
        Self::load_from_saved(ctx, maker_coin, taker_coin, saved)
    }

    pub fn load_from_saved(
        ctx: MmArc,
        maker_coin: MmCoinEnum,
        taker_coin: MmCoinEnum,
        mut saved: MakerSavedSwap,
    ) -> Result<(Self, Option<MakerSwapCommand>), String> {
        if saved.events.is_empty() {
            return ERR!("Can't restore swap from empty events set");
        }

        let data = match saved.events[0].event {
            MakerSwapEvent::Started(ref mut data) => data,
            _ => return ERR!("First swap event must be Started"),
        };

        // refresh swap contract addresses if the swap file is out-dated (doesn't contain the fields yet)
        if data.maker_coin_swap_contract_address.is_none() {
            data.maker_coin_swap_contract_address = maker_coin.swap_contract_address();
        }
        if data.taker_coin_swap_contract_address.is_none() {
            data.taker_coin_swap_contract_address = taker_coin.swap_contract_address();
        }

        let mut taker = bits256::from([0; 32]);
        taker.bytes = data.taker.0;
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
        let swap = MakerSwap::new(
            ctx,
            taker,
            data.maker_amount.clone(),
            data.taker_amount.clone(),
            node_key_pair,
            saved.uuid,
            saved.my_order_uuid,
            conf_settings,
            maker_coin,
            taker_coin,
            data.lock_duration,
            data.p2p_privkey.map(SerializableSecp256k1Keypair::into_inner),
        );
        let command = saved.events.last().unwrap().get_command();
        // The failed event of the care, unless it is one of the two endings at once of R133 item 2 (the claim is lost, or
        // the resends of the run are used up), after which the refund chain follows.
        let care_ended = matches!(
            &saved.events.last().unwrap().event,
            MakerSwapEvent::TakerPaymentSpendConfirmFailed(err) if !maker_claim_ended_at_once(&err.error)
        );
        for saved_event in saved.events {
            // The saved time of the event, in milliseconds, is when the taker fee was validated.
            let fee_validated_at =
                matches!(saved_event.event, MakerSwapEvent::TakerFeeValidated(_)).then_some(saved_event.timestamp);
            swap.apply_event(saved_event.event);
            if let Some(validated_at_ms) = fee_validated_at {
                swap.taker_fee_validated_at
                    .store(validated_at_ms / 1000, Ordering::Relaxed);
            }
        }
        // Plan `claim-care-by-chain-time`, decision 9: a record whose last event is the failed event of the care and
        // that is resumed 30 days after the swap's last lock time or later finishes: no refund follows the 30-day end
        // by itself, and `recover_funds_of_swap` stays available. A record whose last event is the failed event of an
        // ending at once (the claim is lost, or the resends are used up) goes on to the refund, as before the limit.
        let command = match command {
            Some(MakerSwapCommand::RefundMakerPayment)
                if care_ended && clock_secs() >= swap.claim_care_end(CLAIM_WAIT_PACING.care_limit_secs) =>
            {
                Some(MakerSwapCommand::Finish)
            },
            other => other,
        };
        Ok((swap, command))
    }

    /// The places a swap resumed at `command` still needs in the chains of unconfirmed transactions: the payment
    /// it has not sent yet, and the QTUM places of its QRC20 coins until it finishes.
    fn remaining_chain_places(&self, command: &MakerSwapCommand) -> super::chain_places::SwapPlaces {
        use MakerSwapCommand::*;
        if matches!(command, Finish) {
            return super::chain_places::SwapPlaces::default();
        }
        let before_payment = matches!(command, Start | Negotiate | WaitForTakerFee | SendPayment);
        let payment = before_payment && self.r().maker_payment.is_none();
        super::chain_places::SwapPlaces {
            maker_coin: u32::from(payment) + u32::from(super::chain_places::is_qrc20(&self.maker_coin)),
            taker_coin: u32::from(super::chain_places::is_qrc20(&self.taker_coin)),
        }
    }

    /// Takes back, without a check, the places the swap resumed at `command` still needs.
    fn retake_chain_places(&self, command: &MakerSwapCommand) {
        let places = self.remaining_chain_places(command);
        super::chain_places::retake_swap_places(&self.ctx, self.uuid, &self.maker_coin, &self.taker_coin, places);
    }

    /// Releases the place of the payment from the maker coin once the swap recorded it as sent.
    fn release_chain_place_of(&self, event: &MakerSwapEvent) {
        if matches!(event, MakerSwapEvent::MakerPaymentSent(_)) {
            self.maker_coin.release_chain_place(self.uuid.as_bytes());
        }
    }

    /// Records, for a swap the kick-start is about to resume at `command`, whether that is the payment step
    /// (CRD ch.39 §39.11.5A).
    fn note_kick_start_command(&self, command: &MakerSwapCommand) {
        if matches!(command, MakerSwapCommand::SendPayment) {
            self.resumed_at_payment_step.store(true, Ordering::Relaxed);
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

    /// Recovers the swap's funds within [`RECOVER_FUNDS_TOTAL_BOUND`] (CRD ch.39 R39.5.5).
    pub async fn recover_funds(&self) -> Result<RecoveredSwap, String> {
        self.recover_funds_within(RECOVER_FUNDS_TOTAL_BOUND).await
    }

    /// [`MakerSwap::recover_funds`] with the total bound given, so a test can shorten it.
    pub(crate) async fn recover_funds_within(&self, bound: std::time::Duration) -> Result<RecoveredSwap, String> {
        self.recover_funds_traced(bound, Arc::new(RecoveryStages::default()))
            .await
    }

    /// [`MakerSwap::recover_funds_within`] with the stage tracker given, which holds afterwards what the recovery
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
        async fn try_spend_taker_payment(
            selfi: &MakerSwap,
            secret_hash: &[u8],
            stages: &RecoveryStages,
            step: Option<ClaimGasStep>,
            again: Option<ClaimAgain>,
        ) -> Result<RecoveredSwap, String> {
            let taker_payment_hex = &selfi
                .r()
                .taker_payment
                .clone()
                .ok_or(ERRL!("No info about taker payment, swap is not recoverable"))?
                .tx_hex;

            // have to do this because std::sync::RwLockReadGuard returned by r() is not Send,
            // so it can't be used across await
            let timelock = selfi.taker_payment_lock.load(Ordering::Relaxed) as u32;
            let other_taker_coin_htlc_pub = selfi.r().other_taker_coin_htlc_pub;
            let my_taker_coin_htlc_pub = selfi.r().my_taker_coin_htlc_pub;
            let my_taker_coin_htlc_keypair = selfi.r().my_taker_coin_htlc_keypair;
            let swap_unique_input = maker_htlc_key_input(&selfi.r().data);
            let saved_taker_coin_privkey = selfi.r().data.taker_coin_htlc_privkey;
            let (derived_keypair, saved_keypair) = recovery_key_pairs(
                &selfi.taker_coin,
                &swap_unique_input,
                my_taker_coin_htlc_keypair,
                &saved_taker_coin_privkey,
            )?;

            let taker_coin_start_block = selfi.r().data.taker_coin_start_block;
            let taker_coin_swap_contract_address = selfi.r().data.taker_coin_swap_contract_address.clone();

            let secret = match &again {
                Some(again) => again.secret.clone(),
                None => selfi.r().data.secret.0.to_vec(),
            };

            // The HTLC key that rebuilds the taker payment's script: the swap's own key, else the persistent
            // key (CRD ch.39 R39.5.4).
            let taker_key = resolve_recovery_htlc_key(RecoveryKeyRequest {
                ctx: &selfi.ctx,
                coin: &selfi.taker_coin,
                owner: PaymentOwner::Other,
                per_swap_pubkey: my_taker_coin_htlc_pub,
                derived_keypair,
                saved_keypair,
                other_pubkey: other_taker_coin_htlc_pub.as_slice(),
                time_lock: timelock,
                secret_hash,
                payment_tx: taker_payment_hex,
                stages,
            })
            .await?;
            let taker_coin_htlc_priv = taker_key.keypair.private().secret;

            // check if the taker payment is not spent yet; a claim sent again was preceded by the look that found
            // it unspent
            if again.is_none() {
                stages.enter(
                    RecoveryStage::SearchSpend,
                    &selfi.taker_coin,
                    Some(taker_payment_hex),
                    Some(HtlcDetectionParams {
                        time_lock: timelock,
                        first_pub: other_taker_coin_htlc_pub.to_vec(),
                        second_pub: taker_key.pubkey.to_vec(),
                        secret_hash: secret_hash.to_vec(),
                    }),
                );
                match selfi
                    .taker_coin
                    .search_for_swap_tx_spend_other(
                        timelock,
                        taker_key.pubkey.as_slice(),
                        other_taker_coin_htlc_pub.as_slice(),
                        secret_hash,
                        taker_payment_hex,
                        taker_coin_start_block,
                        &taker_coin_swap_contract_address,
                    )
                    .await
                {
                    Ok(Some(FoundSwapTxSpend::Spent(tx))) => {
                        // CRD ch.51 R117 item 3: a found spend that is a recorded transaction is answered.
                        if let Some(answer) = stages.answer_found(&selfi.uuid, &selfi.taker_coin, &tx) {
                            return answer;
                        }
                        return ERR!(
                            "Taker payment was already spent by {} tx {} (matched the {})",
                            selfi.taker_coin.ticker(),
                            spend_in_text(&tx),
                            taker_key.kind.label()
                        );
                    },
                    Ok(Some(FoundSwapTxSpend::Refunded(tx))) => {
                        if let Some(answer) = stages.answer_found(&selfi.uuid, &selfi.taker_coin, &tx) {
                            return answer;
                        }
                        return ERR!(
                            "Taker payment was already refunded by {} (matched the {})",
                            refund_by_text(&tx, &format!("{} tx", selfi.taker_coin.ticker())),
                            taker_key.kind.label()
                        );
                    },
                    // Only the sender's own read answers it (CRD ch.51, status note of 2026-12-19 after R118); the
                    // taker payment is the other side's.
                    Ok(Some(FoundSwapTxSpend::RefundedWithoutTx)) => {
                        return ERR!(
                            "Taker payment was already refunded on {} (matched the {})",
                            selfi.taker_coin.ticker(),
                            taker_key.kind.label()
                        );
                    },
                    Err(e) => return ERR!("Error {} when trying to find taker payment spend", e),
                    Ok(None) => (), // payment is not spent, continue
                }
            }

            stages.enter(
                RecoveryStage::SpendOtherPayment,
                &selfi.taker_coin,
                Some(taker_payment_hex),
                None,
            );
            // CRD ch.51 R116, R117 item 4: a recovery preview stops here; a repeated recovery may answer a
            // recorded claim.
            if let Some(answer) = stages
                .before_send(
                    &selfi.uuid,
                    &selfi.taker_coin,
                    RecoveredSwapAction::SpentOtherPayment,
                    taker_payment_hex,
                )
                .await
            {
                return answer;
            }
            // A claim sent again on a coin whose claim is a UTXO-based transaction broadcasts the recorded bytes first.
            if let Some(recorded) = again.as_ref().and_then(|again| again.recorded_bytes.as_ref()) {
                let ticker = selfi.taker_coin.ticker();
                match broadcast_recorded_claim(&selfi.taker_coin, recorded, &selfi.uuid, "maker").await {
                    RecordedClaimSent::Taken(transaction) => {
                        return Ok(RecoveredSwap {
                            action: RecoveredSwapAction::SpentOtherPayment,
                            coin: ticker.to_string(),
                            transaction: *transaction,
                        })
                    },
                    RecordedClaimSent::InputSpent(text) => {
                        return ERR!(
                            "The {} node refused the recorded claim {:02x} of the taker payment: its input is spent, \
                             missing or in conflict on that node ({}); nothing was built, call again later",
                            ticker,
                            recorded.tx_hash,
                            text
                        )
                    },
                    RecordedClaimSent::BuildAnew(text) => info!(
                        "Swap {}: the recorded claim {:02x} of the {} taker payment was not taken ({}); a new claim is built",
                        id_for_log(&selfi.uuid),
                        recorded.tx_hash,
                        ticker,
                        text
                    ),
                }
            }
            let transaction = send_legacy_claim(
                &selfi.taker_coin,
                LegacyClaimant::Maker,
                step,
                taker_payment_hex,
                timelock,
                other_taker_coin_htlc_pub.as_slice(),
                &secret,
                taker_coin_htlc_priv.as_slice(),
                &taker_coin_swap_contract_address,
            )
            .compat()
            .await
            .map_err(|e| {
                stages.send_failed(
                    RecoveredSwapAction::SpentOtherPayment,
                    selfi.taker_coin.ticker(),
                    e.get_tx(),
                );
                ERRL!("{:?}", e)
            })?;
            Ok(RecoveredSwap {
                action: RecoveredSwapAction::SpentOtherPayment,
                coin: selfi.taker_coin.ticker().to_string(),
                transaction,
            })
        }

        if self.finished_at.load(Ordering::Relaxed) == 0 {
            return ERR!("Swap must be finished before recover funds attempt");
        }

        if self.r().maker_payment_refund.is_some() {
            return ERR!("Maker payment is refunded, swap is not recoverable");
        }

        let secret_hash = self
            .r()
            .data
            .secret_hash
            .clone()
            .unwrap_or_else(|| dhash160(&self.r().data.secret.0).take().to_vec().into());

        // A record that holds its confirmed claim looks at the taker payment first (plan
        // `legacy-claim-finality-and-fee-raise`, part 2): the claim found at the swap's count is refused as before,
        // an unspent taker payment gets the claim again, and the taker's confirmed refund lets the maker payment be
        // refunded as by CRD ch.51 R83 item 1. A refusal changes nothing (R76).
        let mut taker_refund_shown = false;
        if self.r().taker_payment_spend.is_some() && self.r().taker_payment_spend_confirmed {
            match self.recheck_confirmed_claim(&secret_hash.0, stages).await? {
                ClaimRecheck::SendAgain => {
                    // The maker payment is read before anything is built: its refund stops the claim.
                    self.own_payment_before_claim_again(&secret_hash.0, stages).await?;
                    let again = self.claim_again(&secret_hash.0).await?;
                    return try_spend_taker_payment(self, &secret_hash.0, stages, None, Some(again)).await;
                },
                ClaimRecheck::RefundOwnPayment => taker_refund_shown = true,
            }
        }

        // have to do this because std::sync::RwLockReadGuard returned by r() is not Send,
        // so it can't be used across await
        let maker_payment_lock = self.r().data.maker_payment_lock as u32;
        let other_maker_coin_htlc_pub = self.r().other_maker_coin_htlc_pub;
        let maker_coin_start_block = self.r().data.maker_coin_start_block;
        let maker_coin_swap_contract_address = self.r().data.maker_coin_swap_contract_address.clone();
        let my_maker_coin_htlc_keypair = self.r().my_maker_coin_htlc_keypair;
        let my_maker_coin_htlc_pub = self.r().my_maker_coin_htlc_pub;
        let swap_unique_input = maker_htlc_key_input(&self.r().data);
        let saved_maker_coin_privkey = self.r().data.maker_coin_htlc_privkey;
        let (derived_keypair, saved_keypair) = recovery_key_pairs(
            &self.maker_coin,
            &swap_unique_input,
            my_maker_coin_htlc_keypair,
            &saved_maker_coin_privkey,
        )?;

        let maybe_maker_payment = self.r().maker_payment.clone();
        let maker_payment = match maybe_maker_payment {
            Some(tx) => tx.tx_hex.0.clone(),
            None => {
                // R39.5.11(c): a derived key searches with the key it re-derives.
                let search_pub = try_s!(already_sent_check_pubkey(
                    &self.maker_coin,
                    &derived_keypair,
                    &saved_keypair,
                    my_maker_coin_htlc_pub
                ));
                stages.enter(
                    RecoveryStage::CheckPaymentSent,
                    &self.maker_coin,
                    None,
                    Some(HtlcDetectionParams {
                        time_lock: maker_payment_lock,
                        first_pub: search_pub.to_vec(),
                        second_pub: other_maker_coin_htlc_pub.to_vec(),
                        secret_hash: secret_hash.0.to_vec(),
                    }),
                );
                let maybe_maker_payment = try_s!(
                    self.maker_coin
                        .check_if_my_payment_sent_for_amount(
                            maker_payment_lock,
                            search_pub.as_slice(),
                            other_maker_coin_htlc_pub.as_slice(),
                            &secret_hash.0,
                            maker_coin_start_block,
                            &maker_coin_swap_contract_address,
                            &self.maker_amount,
                        )
                        .compat()
                        .await
                );
                match maybe_maker_payment {
                    Some(tx) => tx.tx_hex(),
                    None => return ERR!("Maker payment transaction was not found"),
                }
            },
        };
        // The HTLC key that rebuilds the maker payment's script: the swap's own key, else the persistent key
        // (CRD ch.39 R39.5.4).
        let maker_key = try_s!(
            resolve_recovery_htlc_key(RecoveryKeyRequest {
                ctx: &self.ctx,
                coin: &self.maker_coin,
                owner: PaymentOwner::Mine,
                per_swap_pubkey: my_maker_coin_htlc_pub,
                derived_keypair,
                saved_keypair,
                other_pubkey: other_maker_coin_htlc_pub.as_slice(),
                time_lock: maker_payment_lock,
                secret_hash: &secret_hash.0,
                payment_tx: &maker_payment,
                stages,
            })
            .await
        );
        // validate that maker payment is not spent
        stages.enter(
            RecoveryStage::SearchSpend,
            &self.maker_coin,
            Some(&maker_payment),
            Some(HtlcDetectionParams {
                time_lock: maker_payment_lock,
                first_pub: maker_key.pubkey.to_vec(),
                second_pub: other_maker_coin_htlc_pub.to_vec(),
                secret_hash: secret_hash.0.to_vec(),
            }),
        );
        match self
            .maker_coin
            .search_for_swap_tx_spend_my(
                maker_payment_lock,
                maker_key.pubkey.as_slice(),
                other_maker_coin_htlc_pub.as_slice(),
                &secret_hash.0,
                &maker_payment,
                maker_coin_start_block,
                &maker_coin_swap_contract_address,
            )
            .await
        {
            Ok(Some(FoundSwapTxSpend::Spent(_))) => {
                log!("Warning: MakerPayment spent, but TakerPayment is not yet. Trying to spend TakerPayment");
                Ok(try_s!(
                    try_spend_taker_payment(self, &secret_hash.0, stages, None, None).await
                ))
            },
            Ok(Some(FoundSwapTxSpend::Refunded(tx))) => {
                // CRD ch.51 R117 item 3: a found refund that is a recorded transaction is answered.
                if let Some(answer) = stages.answer_found(&self.uuid, &self.maker_coin, &tx) {
                    return answer;
                }
                ERR!(
                    "Maker payment was already refunded by {} (matched the {})",
                    refund_by_text(&tx, &format!("{} tx", self.maker_coin.ticker())),
                    maker_key.kind.label()
                )
            },
            // CRD ch.51, status note of 2026-12-19 after R118, item 5: the contract shows the refund and no node
            // returned its transaction; answered as a refunded swap, nothing is looked up, signed or sent.
            Ok(Some(FoundSwapTxSpend::RefundedWithoutTx)) => ERR!(
                "Maker payment was already refunded on {}; the swap contract shows the refund and no node returned its \
                 transaction (matched the {})",
                self.maker_coin.ticker(),
                maker_key.kind.label()
            ),
            Err(e) => ERR!("Error {} when trying to find maker payment spend", e),
            Ok(None) => {
                // The look of a record with its confirmed claim found the taker's refund confirmed (plan part 2);
                // the maker payment is refunded as by CRD ch.51 R83 item 1.
                if taker_refund_shown {
                    info!(
                        "Swap {}: the taker payment on {} was refunded by the taker after the confirmed claim; the maker payment on {} is refunded",
                        id_for_log(&self.uuid),
                        self.taker_coin.ticker(),
                        self.maker_coin.ticker()
                    );
                }
                // CRD ch.51 R75 item 2: the record holds the sent spend of the taker payment (a confirmed one
                // was looked at above), so the unspent maker payment is not refunded, whatever its refund time.
                // CRD ch.51 R83: the taker payment is looked at first; the maker payment is refunded only when the
                // taker's refund of the taker payment is found with a confirmation. A refusal changes nothing (R76).
                else if self.r().taker_payment_spend.is_some() {
                    let taker_ticker = self.taker_coin.ticker();
                    match self.look_at_taker_payment_for_recovery(&secret_hash.0, stages).await {
                        TakerPaymentOutcome::RefundedByTaker(_) => info!(
                            "Swap {}: the taker payment on {} was refunded by the taker; the maker payment on {} is refunded",
                            self.uuid,
                            taker_ticker,
                            self.maker_coin.ticker()
                        ),
                        TakerPaymentOutcome::SpentByUs(tx) => {
                            // CRD ch.51 R117 item 3: the maker's own claim found before a refund, when recorded.
                            if let Some(answer) = stages.answer_found(&self.uuid, &self.taker_coin, &tx) {
                                return answer;
                            }
                            return ERR!(
                                "Taker payment spend transaction has been sent, the maker payment belongs to the taker and is not refunded"
                            );
                        },
                        TakerPaymentOutcome::SpentUnconfirmed(reason) => {
                            return ERR!(
                                "The spend of the taker payment on {} is found but not confirmed ({}), the maker payment is not refunded",
                                taker_ticker,
                                reason
                            );
                        },
                        TakerPaymentOutcome::Undetermined(reason) => {
                            return ERR!(
                                "The state of the taker payment on {} could not be determined ({}), the maker payment is not refunded",
                                taker_ticker,
                                reason
                            );
                        },
                        TakerPaymentOutcome::Unspent => {
                            // CRD ch.51 §51.6L R139: a recorded claim that was mined and failed is sent again, at
                            // the capped gas limit, instead of the refusal of R83 item 4.
                            if self.recorded_claim_is_mined_and_failed().await {
                                return try_spend_taker_payment(
                                    self,
                                    &secret_hash.0,
                                    stages,
                                    Some(ClaimGasStep::CAP),
                                    None,
                                )
                                .await;
                            }
                            return ERR!(
                                "Taker payment spend transaction has been sent, the maker payment belongs to the taker and is not refunded; the taker payment is still unspent on {}, repeat the call once the taker has refunded",
                                taker_ticker
                            );
                        },
                    }
                }
                // CRD ch.51 R84: the claim step was reached but no spend was recorded as sent (the claim call
                // failed), so the claim may still have been mined; the taker payment is looked at first.
                else if self.taker_payment_spend_attempted.load(Ordering::Relaxed) && self.r().taker_payment.is_some()
                {
                    let taker_ticker = self.taker_coin.ticker();
                    match self.look_at_taker_payment_for_recovery(&secret_hash.0, stages).await {
                        TakerPaymentOutcome::RefundedByTaker(_) => info!(
                            "Swap {}: the taker payment on {} is refunded by the taker; the maker payment on {} is refunded",
                            self.uuid,
                            taker_ticker,
                            self.maker_coin.ticker()
                        ),
                        TakerPaymentOutcome::Unspent => info!(
                            "Swap {}: the taker payment on {} is unspent after a failed claim call; the maker payment on {} is refunded",
                            self.uuid,
                            taker_ticker,
                            self.maker_coin.ticker()
                        ),
                        TakerPaymentOutcome::SpentByUs(tx) => {
                            if let Some(answer) = stages.answer_found(&self.uuid, &self.taker_coin, &tx) {
                                return answer;
                            }
                            return ERR!(
                                "The claim of the taker payment on {} is on the chain, the maker payment on {} belongs to the taker and is not refunded",
                                taker_ticker,
                                self.maker_coin.ticker()
                            );
                        },
                        TakerPaymentOutcome::SpentUnconfirmed(reason) => {
                            return ERR!(
                                "The spend of the taker payment on {} is found but not confirmed ({}), the maker payment is not refunded",
                                taker_ticker,
                                reason
                            );
                        },
                        TakerPaymentOutcome::Undetermined(reason) => {
                            return ERR!(
                                "The state of the taker payment on {} could not be determined ({}), the maker payment is not refunded",
                                taker_ticker,
                                reason
                            );
                        },
                    }
                }
                // our payment is not spent, try to refund
                log!("Trying to refund MakerPayment");
                if now_ms() / 1000 < self.r().data.maker_payment_lock + 3700 {
                    return ERR!(
                        "Too early to refund, wait until {} (matched the {})",
                        self.r().data.maker_payment_lock + 3700,
                        maker_key.kind.label()
                    );
                }
                // R39.5.13: a coin whose refund waits for the chain's median time past is asked now; any
                // other coin answers at once without a read.
                stages.enter(
                    RecoveryStage::CheckRefundGate,
                    &self.maker_coin,
                    Some(&maker_payment),
                    None,
                );
                match self
                    .maker_coin
                    .refund_gate_closed_note(maker_payment_lock as u64)
                    .compat()
                    .await
                {
                    Ok(None) => (),
                    Ok(Some(note)) => {
                        return ERR!("Too early to refund, {} (matched the {})", note, maker_key.kind.label());
                    },
                    Err(e) => {
                        return ERR!(
                            "Cannot tell whether the chain allows the refund yet, nothing was sent: {} (matched the {})",
                            e,
                            maker_key.kind.label()
                        );
                    },
                }
                stages.enter(
                    RecoveryStage::RefundMyPayment,
                    &self.maker_coin,
                    Some(&maker_payment),
                    None,
                );
                // CRD ch.51 R116, R117 item 4: a recovery preview stops here; a repeated recovery may answer a recorded
                // refund.
                if let Some(answer) = stages
                    .before_send(
                        &self.uuid,
                        &self.maker_coin,
                        RecoveredSwapAction::RefundedMyPayment,
                        &maker_payment,
                    )
                    .await
                {
                    return answer;
                }
                let fut = self.maker_coin.send_maker_refunds_payment(
                    &maker_payment,
                    maker_payment_lock,
                    other_maker_coin_htlc_pub.as_slice(),
                    &secret_hash.0,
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
                            RecoveredSwapAction::RefundedMyPayment,
                            self.maker_coin.ticker(),
                            err.get_tx(),
                        );

                        return ERR!("{}", err.get_plain_text_format());
                    },
                };

                Ok(RecoveredSwap {
                    action: RecoveredSwapAction::RefundedMyPayment,
                    coin: self.maker_coin.ticker().to_string(),
                    transaction,
                })
            },
        }
    }
}

impl AtomicSwap for MakerSwap {
    fn locked_amount(&self) -> Vec<LockedAmount> {
        // A finished swap reserves nothing; see the taker-side counterpart. The
        // checks below only ask whether a transaction was sent, so a swap that
        // ended before sending one would otherwise reserve its volume for the
        // rest of the process's life.
        if self.finished_at.load(Ordering::Relaxed) > 0 {
            return Vec::new();
        }

        let mut result = Vec::new();

        // if maker payment is not sent yet it must be virtually locked
        if self.r().maker_payment.is_none() {
            let trade_fee = payment_fee_as_reserved(
                &self.maker_coin,
                self.r().data.maker_payment_trade_fee.clone().map(TradeFee::from),
            );
            result.push(LockedAmount {
                coin: self.maker_coin.ticker().to_owned(),
                amount: self.maker_amount.clone().into(),
                trade_fee,
            });
        }

        // if taker payment is not spent yet the `TakerPaymentSpend` tx fee must be virtually locked
        if self.r().taker_payment_spend.is_none() {
            let trade_fee = self.r().data.taker_payment_spend_trade_fee.clone().map(TradeFee::from);
            result.push(LockedAmount {
                coin: self.taker_coin.ticker().to_owned(),
                amount: 0.into(),
                trade_fee,
            });
        }

        result
    }

    fn uuid(&self) -> &Uuid { &self.uuid }

    fn maker_coin(&self) -> &str { self.maker_coin.ticker() }

    fn taker_coin(&self) -> &str { self.taker_coin.ticker() }
}

#[derive(Debug)]
pub enum MakerSwapCommand {
    Start,
    Negotiate,
    WaitForTakerFee,
    SendPayment,
    WaitForTakerPayment,
    ValidateTakerPayment,
    SpendTakerPayment,
    ConfirmTakerPaymentSpend,
    RefundMakerPayment,
    Finish,
}

/// `MakerPaymentRefunded(None)` is the event with `"data": null`: the coin refunded the payment by itself, with no
/// refund transaction of the node's own (CRD ch.51 §51.10A item 3.1). The swap itself writes a transaction or the
/// empty identifier of R14.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", content = "data")]
#[allow(clippy::large_enum_variant)]
pub enum MakerSwapEvent {
    Started(MakerSwapData),
    StartFailed(SwapError),
    Negotiated(TakerNegotiationData),
    NegotiateFailed(SwapError),
    MakerPaymentInstructionsReceived(Option<PaymentInstructions>),
    TakerFeeValidated(TransactionIdentifier),
    TakerFeeValidateFailed(SwapError),
    MakerPaymentSent(TransactionIdentifier),
    MakerPaymentTransactionFailed(SwapError),
    MakerPaymentDataSendFailed(SwapError),
    MakerPaymentWaitConfirmFailed(SwapError),
    TakerPaymentReceived(TransactionIdentifier),
    TakerPaymentWaitConfirmStarted,
    TakerPaymentValidatedAndConfirmed,
    TakerPaymentValidateFailed(SwapError),
    TakerPaymentWaitConfirmFailed(SwapError),
    TakerPaymentSpent(TransactionIdentifier),
    TakerPaymentSpendFailed(SwapError),
    TakerPaymentSpendConfirmStarted,
    TakerPaymentSpendConfirmed,
    TakerPaymentSpendConfirmFailed(SwapError),
    MakerPaymentWaitRefundStarted { wait_until: u64 },
    MakerPaymentRefundStarted,
    MakerPaymentRefunded(Option<TransactionIdentifier>),
    MakerPaymentRefundFailed(SwapError),
    MakerPaymentRefundFinished,
    Finished,
}

impl MakerSwapEvent {
    /// The tickers whose decimals [`MakerSwapEvent::round_for_display`] needs: those of the start event, none for
    /// any other event.
    pub(crate) fn display_tickers(&self) -> Vec<String> {
        match self {
            MakerSwapEvent::Started(data) => data.display_tickers(),
            _ => Vec::new(),
        }
    }

    /// The amounts of the start event at the decimals of their coins. Used on the copy that the swap-status stream
    /// sends; the event that the swap applies and saves is not passed here.
    pub(crate) fn round_for_display(&mut self, decimals: &DisplayDecimals) {
        if let MakerSwapEvent::Started(data) = self {
            data.round_for_display(decimals);
        }
    }

    /// The error text of a failure event, or `None` for an event that carries none. The match lists every variant
    /// with no wildcard arm, so a variant added later does not compile until it is handled here.
    pub(crate) fn error_text_mut(&mut self) -> Option<&mut String> {
        match self {
            MakerSwapEvent::StartFailed(SwapError { error, .. })
            | MakerSwapEvent::NegotiateFailed(SwapError { error, .. })
            | MakerSwapEvent::TakerFeeValidateFailed(SwapError { error, .. })
            | MakerSwapEvent::MakerPaymentTransactionFailed(SwapError { error, .. })
            | MakerSwapEvent::MakerPaymentDataSendFailed(SwapError { error, .. })
            | MakerSwapEvent::MakerPaymentWaitConfirmFailed(SwapError { error, .. })
            | MakerSwapEvent::TakerPaymentValidateFailed(SwapError { error, .. })
            | MakerSwapEvent::TakerPaymentWaitConfirmFailed(SwapError { error, .. })
            | MakerSwapEvent::TakerPaymentSpendFailed(SwapError { error, .. })
            | MakerSwapEvent::TakerPaymentSpendConfirmFailed(SwapError { error, .. })
            | MakerSwapEvent::MakerPaymentRefundFailed(SwapError { error, .. }) => Some(error),
            MakerSwapEvent::Started(_)
            | MakerSwapEvent::Negotiated(_)
            | MakerSwapEvent::MakerPaymentInstructionsReceived(_)
            | MakerSwapEvent::TakerFeeValidated(_)
            | MakerSwapEvent::MakerPaymentSent(_)
            | MakerSwapEvent::TakerPaymentReceived(_)
            | MakerSwapEvent::TakerPaymentWaitConfirmStarted
            | MakerSwapEvent::TakerPaymentValidatedAndConfirmed
            | MakerSwapEvent::TakerPaymentSpent(_)
            | MakerSwapEvent::TakerPaymentSpendConfirmStarted
            | MakerSwapEvent::TakerPaymentSpendConfirmed
            | MakerSwapEvent::MakerPaymentWaitRefundStarted { .. }
            | MakerSwapEvent::MakerPaymentRefundStarted
            | MakerSwapEvent::MakerPaymentRefunded(_)
            | MakerSwapEvent::MakerPaymentRefundFinished
            | MakerSwapEvent::Finished => None,
        }
    }

    /// The events of a maker that carry a swap error, named in this one place: in a redacted copy the member
    /// `failed_tx` of each of them keeps the id and holds no bytes (CRD ch.51, the status notes of 2026-12-14 after
    /// R105 and in §51.6I, item 1; CRD ch.44, the status note of 2026-12-14 after R44.8A.2). The node sets the member
    /// in the three send-failure events of the role only: the payment, the claim of the taker payment and the refund
    /// (CRD ch.51, status note of 2026-12-14 after R50A, item 1). A record that was imported can hold the key in
    /// another failure event, and a redacted copy holds no bytes there either.
    ///
    /// Used on the copy of a record that `SavedSwap::hide_secrets` redacts and on the copy that the swap-status
    /// stream sends; the event that the swap applies and saves is not passed here. The match lists every variant with
    /// no wildcard arm, so a variant added later does not compile until it is handled here.
    pub(super) fn hide_failed_tx_bytes(&mut self) {
        match self {
            MakerSwapEvent::StartFailed(error)
            | MakerSwapEvent::NegotiateFailed(error)
            | MakerSwapEvent::TakerFeeValidateFailed(error)
            | MakerSwapEvent::MakerPaymentTransactionFailed(error)
            | MakerSwapEvent::MakerPaymentDataSendFailed(error)
            | MakerSwapEvent::MakerPaymentWaitConfirmFailed(error)
            | MakerSwapEvent::TakerPaymentValidateFailed(error)
            | MakerSwapEvent::TakerPaymentWaitConfirmFailed(error)
            | MakerSwapEvent::TakerPaymentSpendFailed(error)
            | MakerSwapEvent::TakerPaymentSpendConfirmFailed(error)
            | MakerSwapEvent::MakerPaymentRefundFailed(error) => error.hide_failed_tx_bytes(),
            MakerSwapEvent::Started(_)
            | MakerSwapEvent::Negotiated(_)
            | MakerSwapEvent::MakerPaymentInstructionsReceived(_)
            | MakerSwapEvent::TakerFeeValidated(_)
            | MakerSwapEvent::MakerPaymentSent(_)
            | MakerSwapEvent::TakerPaymentReceived(_)
            | MakerSwapEvent::TakerPaymentWaitConfirmStarted
            | MakerSwapEvent::TakerPaymentValidatedAndConfirmed
            | MakerSwapEvent::TakerPaymentSpent(_)
            | MakerSwapEvent::TakerPaymentSpendConfirmStarted
            | MakerSwapEvent::TakerPaymentSpendConfirmed
            | MakerSwapEvent::MakerPaymentWaitRefundStarted { .. }
            | MakerSwapEvent::MakerPaymentRefundStarted
            | MakerSwapEvent::MakerPaymentRefunded(_)
            | MakerSwapEvent::MakerPaymentRefundFinished
            | MakerSwapEvent::Finished => (),
        }
    }

    /// The name and the error of an event that is a failure of a step: the eleven variants whose name ends in
    /// `Failed`. `MakerPaymentWaitRefundStarted`, `MakerPaymentRefunded` and the like are not failures, even where
    /// `is_error` counts them. The match lists every variant with no wildcard arm, so a variant added later does not
    /// compile until it is decided here.
    pub(super) fn failure(&self) -> Option<(&'static str, &SwapError)> {
        match self {
            MakerSwapEvent::StartFailed(error) => Some(("StartFailed", error)),
            MakerSwapEvent::NegotiateFailed(error) => Some(("NegotiateFailed", error)),
            MakerSwapEvent::TakerFeeValidateFailed(error) => Some(("TakerFeeValidateFailed", error)),
            MakerSwapEvent::MakerPaymentTransactionFailed(error) => Some(("MakerPaymentTransactionFailed", error)),
            MakerSwapEvent::MakerPaymentDataSendFailed(error) => Some(("MakerPaymentDataSendFailed", error)),
            MakerSwapEvent::MakerPaymentWaitConfirmFailed(error) => Some(("MakerPaymentWaitConfirmFailed", error)),
            MakerSwapEvent::TakerPaymentValidateFailed(error) => Some(("TakerPaymentValidateFailed", error)),
            MakerSwapEvent::TakerPaymentWaitConfirmFailed(error) => Some(("TakerPaymentWaitConfirmFailed", error)),
            MakerSwapEvent::TakerPaymentSpendFailed(error) => Some(("TakerPaymentSpendFailed", error)),
            MakerSwapEvent::TakerPaymentSpendConfirmFailed(error) => Some(("TakerPaymentSpendConfirmFailed", error)),
            MakerSwapEvent::MakerPaymentRefundFailed(error) => Some(("MakerPaymentRefundFailed", error)),
            MakerSwapEvent::Started(_)
            | MakerSwapEvent::Negotiated(_)
            | MakerSwapEvent::MakerPaymentInstructionsReceived(_)
            | MakerSwapEvent::TakerFeeValidated(_)
            | MakerSwapEvent::MakerPaymentSent(_)
            | MakerSwapEvent::TakerPaymentReceived(_)
            | MakerSwapEvent::TakerPaymentWaitConfirmStarted
            | MakerSwapEvent::TakerPaymentValidatedAndConfirmed
            | MakerSwapEvent::TakerPaymentSpent(_)
            | MakerSwapEvent::TakerPaymentSpendConfirmStarted
            | MakerSwapEvent::TakerPaymentSpendConfirmed
            | MakerSwapEvent::MakerPaymentWaitRefundStarted { .. }
            | MakerSwapEvent::MakerPaymentRefundStarted
            | MakerSwapEvent::MakerPaymentRefunded(_)
            | MakerSwapEvent::MakerPaymentRefundFinished
            | MakerSwapEvent::Finished => None,
        }
    }

    /// Whether the event is not saved while the node is stopping: a failure that carries no kept transaction.
    ///
    /// `StartFailed` is always saved: it is the first event of a swap that cannot start, so a swap without it has
    /// no record and nothing to resume.
    pub(super) fn is_unsaved_while_stopping(&self) -> bool {
        !matches!(self, MakerSwapEvent::StartFailed(_))
            && self.failure().is_some_and(|(_, error)| error.failed_tx.is_none())
    }

    /// Whether a later start cannot resume from the record that ends with this event: `StartFailed`, whose record
    /// does not begin with the start event. The run goes on to the end of such a swap while stopping.
    pub(super) fn cannot_be_resumed(&self) -> bool { matches!(self, MakerSwapEvent::StartFailed(_)) }

    /// The decision of the run for the batch `events` of a step, when the stop flag is `stopping`.
    pub(super) fn decide_batch(
        events: &[MakerSwapEvent],
        has_next_step: bool,
        stopping: bool,
    ) -> super::swap_step_stop::BatchDecision {
        super::swap_step_stop::decide_batch(
            events,
            has_next_step,
            stopping,
            MakerSwapEvent::is_unsaved_while_stopping,
            MakerSwapEvent::cannot_be_resumed,
        )
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", content = "data")]
#[allow(clippy::large_enum_variant)]
enum MakerSwapEventDeser {
    Started(MakerSwapData),
    StartFailed(SwapError),
    Negotiated(TakerNegotiationData),
    NegotiateFailed(SwapError),
    MakerPaymentInstructionsReceived(Option<PaymentInstructions>),
    TakerFeeValidated(TransactionIdentifier),
    TakerFeeValidateFailed(SwapError),
    MakerPaymentSent(TransactionIdentifier),
    MakerPaymentTransactionFailed(SwapError),
    MakerPaymentDataSendFailed(SwapError),
    MakerPaymentWaitConfirmFailed(SwapError),
    TakerPaymentReceived(TransactionIdentifier),
    TakerPaymentWaitConfirmStarted,
    TakerPaymentValidatedAndConfirmed,
    TakerPaymentValidateFailed(SwapError),
    TakerPaymentWaitConfirmFailed(SwapError),
    TakerPaymentSpent(TransactionIdentifier),
    TakerPaymentSpendFailed(SwapError),
    TakerPaymentSpendConfirmStarted,
    TakerPaymentSpendConfirmed,
    TakerPaymentSpendConfirmFailed(SwapError),
    MakerPaymentWaitRefundStarted { wait_until: u64 },
    MakerPaymentRefundStarted,
    MakerPaymentRefunded(Option<TransactionIdentifier>),
    MakerPaymentRefundFailed(SwapError),
    MakerPaymentRefundFinished,
    Finished,
}

impl From<MakerSwapEventDeser> for MakerSwapEvent {
    fn from(event: MakerSwapEventDeser) -> Self {
        match event {
            MakerSwapEventDeser::Started(data) => MakerSwapEvent::Started(data),
            MakerSwapEventDeser::StartFailed(err) => MakerSwapEvent::StartFailed(err),
            MakerSwapEventDeser::Negotiated(data) => MakerSwapEvent::Negotiated(data),
            MakerSwapEventDeser::NegotiateFailed(err) => MakerSwapEvent::NegotiateFailed(err),
            MakerSwapEventDeser::MakerPaymentInstructionsReceived(instructions) => {
                MakerSwapEvent::MakerPaymentInstructionsReceived(instructions)
            },
            MakerSwapEventDeser::TakerFeeValidated(tx) => MakerSwapEvent::TakerFeeValidated(tx),
            MakerSwapEventDeser::TakerFeeValidateFailed(err) => MakerSwapEvent::TakerFeeValidateFailed(err),
            MakerSwapEventDeser::MakerPaymentSent(tx) => MakerSwapEvent::MakerPaymentSent(tx),
            MakerSwapEventDeser::MakerPaymentTransactionFailed(err) => {
                MakerSwapEvent::MakerPaymentTransactionFailed(err)
            },
            MakerSwapEventDeser::MakerPaymentDataSendFailed(err) => MakerSwapEvent::MakerPaymentDataSendFailed(err),
            MakerSwapEventDeser::MakerPaymentWaitConfirmFailed(err) => {
                MakerSwapEvent::MakerPaymentWaitConfirmFailed(err)
            },
            MakerSwapEventDeser::TakerPaymentReceived(tx) => MakerSwapEvent::TakerPaymentReceived(tx),
            MakerSwapEventDeser::TakerPaymentWaitConfirmStarted => MakerSwapEvent::TakerPaymentWaitConfirmStarted,
            MakerSwapEventDeser::TakerPaymentValidatedAndConfirmed => MakerSwapEvent::TakerPaymentValidatedAndConfirmed,
            MakerSwapEventDeser::TakerPaymentValidateFailed(err) => MakerSwapEvent::TakerPaymentValidateFailed(err),
            MakerSwapEventDeser::TakerPaymentWaitConfirmFailed(err) => {
                MakerSwapEvent::TakerPaymentWaitConfirmFailed(err)
            },
            MakerSwapEventDeser::TakerPaymentSpent(tx) => MakerSwapEvent::TakerPaymentSpent(tx),
            MakerSwapEventDeser::TakerPaymentSpendFailed(err) => MakerSwapEvent::TakerPaymentSpendFailed(err),
            MakerSwapEventDeser::TakerPaymentSpendConfirmStarted => MakerSwapEvent::TakerPaymentSpendConfirmStarted,
            MakerSwapEventDeser::TakerPaymentSpendConfirmed => MakerSwapEvent::TakerPaymentSpendConfirmed,
            MakerSwapEventDeser::TakerPaymentSpendConfirmFailed(err) => {
                MakerSwapEvent::TakerPaymentSpendConfirmFailed(err)
            },
            MakerSwapEventDeser::MakerPaymentWaitRefundStarted { wait_until } => {
                MakerSwapEvent::MakerPaymentWaitRefundStarted { wait_until }
            },
            MakerSwapEventDeser::MakerPaymentRefundStarted => MakerSwapEvent::MakerPaymentRefundStarted,
            MakerSwapEventDeser::MakerPaymentRefunded(tx) => MakerSwapEvent::MakerPaymentRefunded(tx),
            MakerSwapEventDeser::MakerPaymentRefundFailed(err) => MakerSwapEvent::MakerPaymentRefundFailed(err),
            MakerSwapEventDeser::MakerPaymentRefundFinished => MakerSwapEvent::MakerPaymentRefundFinished,
            MakerSwapEventDeser::Finished => MakerSwapEvent::Finished,
        }
    }
}

impl<'de> Deserialize<'de> for MakerSwapEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = Json::deserialize(deserializer)?;
        match value.get("type").and_then(Json::as_str) {
            // Some historical writers used the refund-start tag with the wait milestone payload.
            // Preserve that deadline when present, while accepting the canonical unit event too.
            Some("MakerPaymentRefundStarted") => {
                if let Some(wait_until) = value
                    .get("data")
                    .and_then(|data| data.get("wait_until"))
                    .and_then(Json::as_u64)
                {
                    return Ok(MakerSwapEvent::MakerPaymentWaitRefundStarted { wait_until });
                }
                return Ok(MakerSwapEvent::MakerPaymentRefundStarted);
            },
            Some("MakerPaymentRefundFinished") => return Ok(MakerSwapEvent::MakerPaymentRefundFinished),
            Some("MakerPaymentInstructionsReceived") if value.get("data").is_none() => {
                return Ok(MakerSwapEvent::MakerPaymentInstructionsReceived(None));
            },
            _ => (),
        }
        json::from_value::<MakerSwapEventDeser>(value)
            .map(MakerSwapEvent::from)
            .map_err(D::Error::custom)
    }
}

/// The payment step of the swap `uuid` from its saved record, as a kick-start runs it, for the tests of
/// `payment_retry.rs`: the events of the step, of which the kept ones are saved and applied as the run loop does, and
/// whether all of them are kept.
#[cfg(all(test, not(target_arch = "wasm32")))]
impl MakerSwap {
    pub(super) async fn run_saved_payment_step(
        ctx: &MmArc,
        maker_coin: MmCoinEnum,
        taker_coin: MmCoinEnum,
        uuid: &Uuid,
        pacing: ResumedPaymentPacing,
    ) -> (Vec<MakerSwapEvent>, bool) {
        let (swap, command) = MakerSwap::load_from_db_by_uuid(ctx.clone(), maker_coin, taker_coin, uuid)
            .await
            .unwrap();
        assert!(matches!(command, Some(MakerSwapCommand::SendPayment)));
        swap.note_kick_start_command(&MakerSwapCommand::SendPayment);
        let (next, events) = swap.maker_payment_paced(pacing).await.unwrap();
        let decision = MakerSwapEvent::decide_batch(&events, next.is_some(), ctx.is_stopping());
        for event in events.iter().take(decision.keep) {
            let to_save = MakerSavedEvent {
                timestamp: now_ms(),
                event: event.clone(),
            };
            save_my_maker_swap_event(ctx, &swap, to_save).await.unwrap();
            swap.apply_event(event.clone());
        }
        let all_are_kept = decision.keep == events.len();
        (events, all_are_kept)
    }
}

#[cfg(test)]
mod maker_event_deser_tests {
    use super::*;

    #[test]
    fn payment_instructions_received_accepts_missing_data() {
        let event: MakerSwapEvent = json::from_str(r#"{"type":"MakerPaymentInstructionsReceived"}"#).unwrap();
        assert_eq!(event, MakerSwapEvent::MakerPaymentInstructionsReceived(None));
    }

    #[test]
    fn refund_milestones_accept_missing_data() {
        let started: MakerSwapEvent = json::from_str(r#"{"type":"MakerPaymentRefundStarted"}"#).unwrap();
        assert_eq!(started, MakerSwapEvent::MakerPaymentRefundStarted);

        let started_with_null: MakerSwapEvent =
            json::from_str(r#"{"type":"MakerPaymentRefundStarted","data":null}"#).unwrap();
        assert_eq!(started_with_null, MakerSwapEvent::MakerPaymentRefundStarted);

        let finished: MakerSwapEvent = json::from_str(r#"{"type":"MakerPaymentRefundFinished"}"#).unwrap();
        assert_eq!(finished, MakerSwapEvent::MakerPaymentRefundFinished);
    }

    #[test]
    fn refund_started_preserves_historical_wait_deadline() {
        let event: MakerSwapEvent =
            json::from_str(r#"{"type":"MakerPaymentRefundStarted","data":{"wait_until":2}}"#).unwrap();
        assert_eq!(event, MakerSwapEvent::MakerPaymentWaitRefundStarted { wait_until: 2 });
    }
}

impl MakerSwapEvent {
    pub fn status_str(&self) -> String {
        match self {
            MakerSwapEvent::Started(_) => "Started...".to_owned(),
            MakerSwapEvent::StartFailed(_) => "Start failed...".to_owned(),
            MakerSwapEvent::Negotiated(_) => "Negotiated...".to_owned(),
            MakerSwapEvent::NegotiateFailed(_) => "Negotiate failed...".to_owned(),
            MakerSwapEvent::MakerPaymentInstructionsReceived(_) => "Maker payment instructions obtained...".to_owned(),
            MakerSwapEvent::TakerFeeValidated(_) => "Taker fee validated...".to_owned(),
            MakerSwapEvent::TakerFeeValidateFailed(_) => "Taker fee validate failed...".to_owned(),
            MakerSwapEvent::MakerPaymentSent(_) => "Maker payment sent...".to_owned(),
            MakerSwapEvent::MakerPaymentTransactionFailed(_) => "Maker payment failed...".to_owned(),
            MakerSwapEvent::MakerPaymentDataSendFailed(_) => "Maker payment failed...".to_owned(),
            MakerSwapEvent::MakerPaymentWaitConfirmFailed(_) => {
                "Maker payment wait for confirmation failed...".to_owned()
            },
            MakerSwapEvent::TakerPaymentReceived(_) => "Taker payment received...".to_owned(),
            MakerSwapEvent::TakerPaymentWaitConfirmStarted => "Taker payment wait confirm started...".to_owned(),
            MakerSwapEvent::TakerPaymentValidatedAndConfirmed => "Taker payment validated and confirmed...".to_owned(),
            MakerSwapEvent::TakerPaymentValidateFailed(_) => "Taker payment validate failed...".to_owned(),
            MakerSwapEvent::TakerPaymentWaitConfirmFailed(_) => {
                "Taker payment wait for confirmation failed...".to_owned()
            },
            MakerSwapEvent::TakerPaymentSpent(_) => "Taker payment spent...".to_owned(),
            MakerSwapEvent::TakerPaymentSpendFailed(_) => "Taker payment spend failed...".to_owned(),
            MakerSwapEvent::TakerPaymentSpendConfirmStarted => "Taker payment send wait confirm started...".to_owned(),
            MakerSwapEvent::TakerPaymentSpendConfirmed => "Taker payment spend confirmed...".to_owned(),
            MakerSwapEvent::TakerPaymentSpendConfirmFailed(_) => "Taker payment spend confirm failed...".to_owned(),
            MakerSwapEvent::MakerPaymentWaitRefundStarted { wait_until } => {
                format!("Maker payment wait refund till {} started...", wait_until)
            },
            MakerSwapEvent::MakerPaymentRefundStarted => "Maker payment refund started...".to_owned(),
            MakerSwapEvent::MakerPaymentRefunded(_) => "Maker payment refunded...".to_owned(),
            MakerSwapEvent::MakerPaymentRefundFailed(_) => "Maker payment refund failed...".to_owned(),
            MakerSwapEvent::MakerPaymentRefundFinished => "Maker payment refund finished...".to_owned(),
            MakerSwapEvent::Finished => "Finished".to_owned(),
        }
    }

    fn should_ban_taker(&self) -> bool {
        matches!(
            self,
            MakerSwapEvent::TakerFeeValidateFailed(_) | MakerSwapEvent::TakerPaymentValidateFailed(_)
        )
    }

    fn is_success(&self) -> bool {
        matches!(
            self,
            MakerSwapEvent::Started(_)
                | MakerSwapEvent::Negotiated(_)
                | MakerSwapEvent::MakerPaymentInstructionsReceived(_)
                | MakerSwapEvent::TakerFeeValidated(_)
                | MakerSwapEvent::MakerPaymentSent(_)
                | MakerSwapEvent::TakerPaymentReceived(_)
                | MakerSwapEvent::TakerPaymentWaitConfirmStarted
                | MakerSwapEvent::TakerPaymentValidatedAndConfirmed
                | MakerSwapEvent::TakerPaymentSpent(_)
                | MakerSwapEvent::TakerPaymentSpendConfirmStarted
                | MakerSwapEvent::TakerPaymentSpendConfirmed
                | MakerSwapEvent::MakerPaymentRefundStarted
                | MakerSwapEvent::MakerPaymentRefundFinished
                | MakerSwapEvent::Finished
        )
    }

    fn is_error(&self) -> bool { !self.is_success() }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct MakerSavedEvent {
    pub timestamp: u64,
    pub event: MakerSwapEvent,
}

impl MakerSavedEvent {
    /// next command that must be executed after swap is restored
    fn get_command(&self) -> Option<MakerSwapCommand> {
        match self.event {
            MakerSwapEvent::Started(_) => Some(MakerSwapCommand::Negotiate),
            MakerSwapEvent::StartFailed(_) => Some(MakerSwapCommand::Finish),
            MakerSwapEvent::Negotiated(_) => Some(MakerSwapCommand::WaitForTakerFee),
            MakerSwapEvent::NegotiateFailed(_) => Some(MakerSwapCommand::Finish),
            MakerSwapEvent::MakerPaymentInstructionsReceived(_) => Some(MakerSwapCommand::WaitForTakerFee),
            MakerSwapEvent::TakerFeeValidated(_) => Some(MakerSwapCommand::SendPayment),
            MakerSwapEvent::TakerFeeValidateFailed(_) => Some(MakerSwapCommand::Finish),
            MakerSwapEvent::MakerPaymentSent(_) => Some(MakerSwapCommand::WaitForTakerPayment),
            MakerSwapEvent::MakerPaymentTransactionFailed(_) => Some(MakerSwapCommand::Finish),
            MakerSwapEvent::MakerPaymentDataSendFailed(_) => Some(MakerSwapCommand::RefundMakerPayment),
            MakerSwapEvent::MakerPaymentWaitConfirmFailed(_) => Some(MakerSwapCommand::RefundMakerPayment),
            MakerSwapEvent::TakerPaymentReceived(_) => Some(MakerSwapCommand::ValidateTakerPayment),
            MakerSwapEvent::TakerPaymentWaitConfirmStarted => Some(MakerSwapCommand::ValidateTakerPayment),
            MakerSwapEvent::TakerPaymentValidatedAndConfirmed => Some(MakerSwapCommand::SpendTakerPayment),
            MakerSwapEvent::TakerPaymentValidateFailed(_) => Some(MakerSwapCommand::RefundMakerPayment),
            MakerSwapEvent::TakerPaymentWaitConfirmFailed(_) => Some(MakerSwapCommand::RefundMakerPayment),
            MakerSwapEvent::TakerPaymentSpent(_) => Some(MakerSwapCommand::ConfirmTakerPaymentSpend),
            MakerSwapEvent::TakerPaymentSpendFailed(_) => Some(MakerSwapCommand::RefundMakerPayment),
            MakerSwapEvent::TakerPaymentSpendConfirmStarted => Some(MakerSwapCommand::ConfirmTakerPaymentSpend),
            MakerSwapEvent::TakerPaymentSpendConfirmed => Some(MakerSwapCommand::Finish),
            MakerSwapEvent::TakerPaymentSpendConfirmFailed(_) => Some(MakerSwapCommand::RefundMakerPayment),
            MakerSwapEvent::MakerPaymentWaitRefundStarted { .. } => Some(MakerSwapCommand::RefundMakerPayment),
            MakerSwapEvent::MakerPaymentRefundStarted => Some(MakerSwapCommand::RefundMakerPayment),
            MakerSwapEvent::MakerPaymentRefunded(_) => Some(MakerSwapCommand::Finish),
            MakerSwapEvent::MakerPaymentRefundFailed(_) => Some(MakerSwapCommand::Finish),
            MakerSwapEvent::MakerPaymentRefundFinished => Some(MakerSwapCommand::Finish),
            MakerSwapEvent::Finished => None,
        }
    }
}

#[derive(Clone)]
pub struct MakerSwapStatusChanged {
    pub uuid: Uuid,
    pub taker_coin: String,
    pub maker_coin: String,
    pub taker_amount: BigDecimal,
    pub maker_amount: BigDecimal,
    pub event_status: String,
}

impl MakerSwapStatusChanged {
    pub fn event_id() -> TypeId { TypeId::of::<MakerSwapStatusChanged>() }
}

impl MakerSwapStatusChanged {
    fn from_maker_swap(maker_swap: &MakerSwap, saved_swap: &MakerSavedEvent) -> Self {
        MakerSwapStatusChanged {
            uuid: maker_swap.uuid,
            taker_coin: maker_swap.taker_coin.ticker().to_string(),
            maker_coin: maker_swap.maker_coin.ticker().to_string(),
            taker_amount: maker_swap.taker_amount.clone(),
            maker_amount: maker_swap.maker_amount.clone(),
            event_status: saved_swap.event.status_str(),
        }
    }
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MakerSavedSwap {
    pub uuid: Uuid,
    pub my_order_uuid: Option<Uuid>,
    pub events: Vec<MakerSavedEvent>,
    pub maker_amount: Option<BigDecimal>,
    pub maker_coin: Option<String>,
    pub taker_amount: Option<BigDecimal>,
    pub taker_coin: Option<String>,
    pub gui: Option<String>,
    pub mm_version: Option<String>,
    pub success_events: Vec<String>,
    pub error_events: Vec<String>,
    /// The signed transaction of the maker payment, saved before it is broadcast, for the coins that save their payment
    /// first (`payment_retry.rs`). It is the last signed version; a payment step that runs again sends these bytes
    /// again before it signs anything. Absent in a record whose payment step has not signed a payment, in a record
    /// written by an older build, and in every copy that an RPC answer or the swap-status report carries
    /// ([`SavedSwap::hide_secrets`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_payment: Option<BytesJson>,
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

#[cfg(test)]
impl MakerSavedSwap {
    pub fn new(maker_amount: &MmNumber, taker_amount: &MmNumber) -> MakerSavedSwap {
        let events: Vec<MakerSavedEvent> = vec![
            MakerSavedEvent {
                timestamp: 0,
                event: MakerSwapEvent::Started(MakerSwapData {
                    taker_coin: "".to_string(),
                    maker_coin: "".to_string(),
                    taker: Default::default(),
                    secret: Default::default(),
                    secret_hash: None,
                    my_persistent_pub: Default::default(),
                    lock_duration: 0,
                    maker_amount: maker_amount.to_decimal(),
                    taker_amount: taker_amount.to_decimal(),
                    maker_payment_confirmations: 0,
                    maker_payment_requires_nota: None,
                    taker_payment_confirmations: 0,
                    taker_payment_requires_nota: None,
                    maker_payment_lock: 0,
                    uuid: Default::default(),
                    started_at: 0,
                    maker_coin_start_block: 0,
                    taker_coin_start_block: 0,
                    maker_payment_trade_fee: None,
                    taker_payment_spend_trade_fee: None,
                    maker_coin_swap_contract_address: None,
                    taker_coin_swap_contract_address: None,
                    maker_coin_htlc_privkey: None,
                    maker_coin_htlc_pubkey: None,
                    taker_coin_htlc_privkey: None,
                    taker_coin_htlc_pubkey: None,
                    p2p_privkey: None,
                    maker_lock_multiplied: false,
                }),
            },
            MakerSavedEvent {
                timestamp: 0,
                event: MakerSwapEvent::Finished,
            },
        ];
        MakerSavedSwap {
            uuid: Default::default(),
            my_order_uuid: None,
            events,
            maker_amount: Some(maker_amount.to_decimal()),
            maker_coin: None,
            taker_amount: Some(taker_amount.to_decimal()),
            taker_coin: None,
            gui: None,
            mm_version: None,
            success_events: vec![],
            error_events: vec![],
            signed_payment: None,
            maker_coin_usd_price: None,
            taker_coin_usd_price: None,
        }
    }
}

impl MakerSavedSwap {
    pub fn maker_coin(&self) -> Result<String, String> {
        match self.events.first() {
            Some(event) => match &event.event {
                MakerSwapEvent::Started(data) => Ok(data.maker_coin.clone()),
                _ => ERR!("First swap event must be Started"),
            },
            None => ERR!("Can't get maker coin, events are empty"),
        }
    }

    pub fn taker_coin(&self) -> Result<String, String> {
        match self.events.first() {
            Some(event) => match &event.event {
                MakerSwapEvent::Started(data) => Ok(data.taker_coin.clone()),
                _ => ERR!("First swap event must be Started"),
            },
            None => ERR!("Can't get maker coin, events are empty"),
        }
    }

    pub fn is_finished(&self) -> bool {
        match self.events.last() {
            Some(event) => event.event == MakerSwapEvent::Finished,
            None => false,
        }
    }

    pub fn get_my_info(&self) -> Option<MySwapInfo> {
        match self.events.first() {
            Some(event) => match &event.event {
                MakerSwapEvent::Started(data) => Some(MySwapInfo {
                    my_coin: data.maker_coin.clone(),
                    other_coin: data.taker_coin.clone(),
                    my_amount: data.maker_amount.clone(),
                    other_amount: data.taker_amount.clone(),
                    started_at: data.started_at,
                }),
                _ => None,
            },
            None => None,
        }
    }

    pub fn is_recoverable(&self) -> bool {
        if !self.is_finished() {
            return false;
        };
        for event in self.events.iter() {
            match event.event {
                MakerSwapEvent::StartFailed(_)
                | MakerSwapEvent::NegotiateFailed(_)
                | MakerSwapEvent::TakerFeeValidateFailed(_)
                | MakerSwapEvent::TakerPaymentSpendConfirmed
                | MakerSwapEvent::MakerPaymentRefunded(_) => {
                    return false;
                },
                _ => (),
            }
        }
        true
    }

    pub fn swap_data(&self) -> Result<&MakerSwapData, String> {
        match self.events.first() {
            Some(event) => match &event.event {
                MakerSwapEvent::Started(data) => Ok(data),
                _ => ERR!("First swap event must be Started"),
            },
            None => ERR!("Can't get swap_data, events are empty"),
        }
    }

    pub fn finished_at(&self) -> Result<u64, String> {
        match self.events.last() {
            Some(event) => match &event.event {
                MakerSwapEvent::Finished => Ok(event.timestamp / 1000),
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
pub enum RunMakerSwapInput {
    StartNew(MakerSwap),
    KickStart {
        maker_coin: MmCoinEnum,
        taker_coin: MmCoinEnum,
        swap_uuid: Uuid,
    },
}

impl RunMakerSwapInput {
    fn uuid(&self) -> &Uuid {
        match self {
            RunMakerSwapInput::StartNew(swap) => &swap.uuid,
            RunMakerSwapInput::KickStart { swap_uuid, .. } => swap_uuid,
        }
    }

    /// The maker and the taker coin of a swap resumed from its record, `None` for a new swap.
    fn resumed_coins(&self) -> Option<(MmCoinEnum, MmCoinEnum)> {
        match self {
            RunMakerSwapInput::StartNew(_) => None,
            RunMakerSwapInput::KickStart {
                maker_coin, taker_coin, ..
            } => Some((maker_coin.clone(), taker_coin.clone())),
        }
    }
}

/// Starts the maker swap and drives it to completion (until None next command received).
/// Panics in case of command or event apply fails, not sure yet how to handle such situations
/// because it's usually means that swap is in invalid state which is possible only if there's developer error.
/// Every produced event is saved to local DB. Swap status is broadcasted to P2P network after completion.
pub async fn run_maker_swap(swap: RunMakerSwapInput, ctx: MmArc) {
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
        };
    };
    // Every place the swap holds in the chains of unconfirmed transactions is released when this run ends, those that
    // a coin's check entered for a resumed swap included.
    let places_guard = super::chain_places::SwapPlacesGuard::new(&ctx, uuid);
    if let Some((maker_coin, taker_coin)) = &resumed_coins {
        super::chain_places::hold_places_of_resumed_swap(&ctx, uuid, maker_coin, taker_coin);
    }

    let (swap, mut command) = match swap {
        RunMakerSwapInput::StartNew(swap) => {
            swap.started_in_this_process.store(true, Ordering::Relaxed);
            (swap, MakerSwapCommand::Start)
        },
        RunMakerSwapInput::KickStart {
            maker_coin,
            taker_coin,
            swap_uuid,
        } => match MakerSwap::load_from_db_by_uuid(ctx, maker_coin, taker_coin, &swap_uuid).await {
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
    let uuid_str = swap.uuid.to_string();
    macro_rules! swap_tags {
        () => {
            &[&"swap", &("uuid", uuid_str.as_str())]
        };
    }
    let running_swap = Arc::new(swap);
    let swap_ctx = SwapsContext::from_ctx(&ctx).unwrap();
    swap_ctx.init_msg_store(running_swap.uuid, running_swap.taker);
    // Removes the registry entry and the message store on every exit of this function (R58A, R58B).
    let _registry_guard = swap_ctx.register_running_swap(running_swap.clone());
    let shutdown_rx = swap_ctx.shutdown_rx.clone();
    let swap_for_log = running_swap.clone();
    let swap_fut = Box::pin(
        async move {
            let mut events;
            loop {
                let res = running_swap.handle_command(command).await.expect("!handle_command");
                events = res.1;
                // Before any effect of an event: while the node is stopping a failure of the step is not saved, and
                // the run does not start its next step (the decision is free of I/O: `swap_step_stop`).
                let decision = MakerSwapEvent::decide_batch(&events, res.0.is_some(), ctx.is_stopping());
                let unsaved_name = events
                    .get(decision.keep)
                    .and_then(MakerSwapEvent::failure)
                    .map(|(name, _)| name);
                for event in events.into_iter().take(decision.keep) {
                    let to_save = MakerSavedEvent {
                        timestamp: now_ms(),
                        event: event.clone(),
                    };

                    let dispatcher_ctx = DispatcherContext::from_ctx(&ctx).unwrap();
                    let dispatcher = dispatcher_ctx.dispatcher.read().await;
                    let event_to_send = MakerSwapStatusChanged::from_maker_swap(&running_swap, &to_save);
                    dispatcher
                        .dispatch_async(ctx.clone(), LpEvents::MakerSwapStatusChanged(event_to_send))
                        .await;
                    drop(dispatcher);
                    save_my_maker_swap_event(&ctx, &running_swap, to_save)
                        .await
                        .expect("!save_my_maker_swap_event");
                    if event.should_ban_taker() {
                        ban_pubkey_on_failed_swap(
                            &ctx,
                            running_swap.taker.bytes.into(),
                            &running_swap.uuid,
                            event.clone().into(),
                        )
                    }
                    status.status(swap_tags!(), &event.status_str());
                    // Notify the swap-status streamer of the new V1 maker event
                    // (mirrors the V2 emission in maker_swap_v2.rs).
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
                            super::swap_events::SwapStatusEvent::MakerV1 {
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
                        if let Err(e) = broadcast_my_swap_status(&ctx, uuid).await {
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
        super::swap_rpc::hand_over_maker_swap_to_kick_start(swap_for_log.ctx.clone(), uuid, maker_coin, taker_coin)
    });
}

pub struct MakerSwapPreparedParams {
    maker_payment_trade_fee: TradeFee,
    taker_payment_spend_trade_fee: TradeFee,
}

/// Returns the spendable balance of `my_coin` that the check read.
///
/// `mode` says how the balances and the allowance are read (CRD ch.35, status note of 2026-12-27 after T35.69, item 4).
/// A [`FeeApproxStage::StartSwap`] stage always reads fresh, whatever `mode` says.
#[allow(clippy::too_many_arguments)]
pub async fn check_balance_for_maker_swap(
    ctx: &MmArc,
    my_coin: &MmCoinEnum,
    other_coin: &MmCoinEnum,
    volume: MmNumber,
    swap_uuid: Option<&Uuid>,
    prepared_params: Option<MakerSwapPreparedParams>,
    stage: FeeApproxStage,
    mode: ReadMode,
) -> CheckBalanceResult<BigDecimal> {
    // Item 1: a swap start never reads from the cache, even when a caller passes the cached mode by mistake.
    let mode = if matches!(stage, FeeApproxStage::StartSwap) {
        ReadMode::Fresh
    } else {
        mode
    };
    let (maker_payment_trade_fee, taker_payment_spend_trade_fee) = match prepared_params {
        Some(MakerSwapPreparedParams {
            maker_payment_trade_fee,
            taker_payment_spend_trade_fee,
        }) => (maker_payment_trade_fee, taker_payment_spend_trade_fee),
        None => {
            let preimage_value = TradePreimageValue::Exact(volume.to_decimal());
            let maker_payment_trade_fee = my_coin
                .get_sender_trade_fee_by_mode(preimage_value, stage.clone(), mode)
                .await
                .mm_err(|e| CheckBalanceError::from_trade_preimage_error(e, my_coin.ticker()))?;
            let taker_payment_spend_trade_fee = other_coin
                .get_receiver_trade_fee(stage)
                .compat()
                .await
                .mm_err(|e| CheckBalanceError::from_trade_preimage_error(e, other_coin.ticker()))?;
            (maker_payment_trade_fee, taker_payment_spend_trade_fee)
        },
    };

    let my_coin_balance =
        check_my_coin_balance_for_swap(ctx, my_coin, swap_uuid, volume, maker_payment_trade_fee, None, mode).await?;
    check_other_coin_balance_for_swap(ctx, other_coin, swap_uuid, taker_payment_spend_trade_fee, mode).await?;
    Ok(my_coin_balance)
}

pub struct MakerTradePreimage {
    /// The fee is paid per swap concerning the `base` coin.
    pub base_coin_fee: TradeFee,
    /// The fee is paid per swap concerning the `rel` coin.
    pub rel_coin_fee: TradeFee,
    /// The max available volume that can be traded (in decimal representation). Empty if the `max` argument is missing or false.
    pub volume: Option<MmNumber>,
}

pub async fn maker_swap_trade_preimage(
    ctx: &MmArc,
    req: TradePreimageRequest,
    base_coin: MmCoinEnum,
    rel_coin: MmCoinEnum,
) -> TradePreimageRpcResult<MakerTradePreimage> {
    if let Some(coin) = untradable_coin_ticker(&base_coin, &rel_coin) {
        return MmError::err(TradePreimageRpcError::TradingNotSupported { coin });
    }
    // CRD ch.05 R37: a pair whose swap key is not the key it pays from is refused before any balance check.
    if let Some(mismatch) = swap_key_mismatch(ctx, &base_coin, &rel_coin) {
        return MmError::err(TradePreimageRpcError::from(mismatch));
    }
    // CRD ch.60 R60.6.8 item 1: the preview describes a `setprice` without `min_volume`, so it takes the same raised
    // default as the order would: the same term from the same fee reading, capped at the volume where it is known
    // (`max` false), and checked at that value; a `max` preview is checked again once its volume is computed.
    let raised_default_term = raised_default_min_volume_term(ctx, &base_coin, &rel_coin, &req.price)
        .await
        .map_to_mm(TradePreimageRpcError::from)?;
    let min_volume_checked = raised_default_term.as_ref().and_then(|term| {
        raised_default_for_check(
            &base_coin,
            &rel_coin,
            &req.price,
            term,
            (!req.max).then_some(&req.volume),
        )
    });
    // Plan `swap-minimum-for-claim-fee`, part 1: the preview refuses what `setprice` refuses, a volume below the least
    // one for the claim fee of the coins; a `max` preview once its volume is known.
    let claim_fee_limit = order_claim_fee_limit(ctx, &base_coin, &rel_coin, &req.price)
        .await
        .map_to_mm(TradePreimageRpcError::from)?;
    if let (false, Some(limit)) = (req.max, &claim_fee_limit) {
        limit.check_volume(&req.volume).map_to_mm(TradePreimageRpcError::from)?;
    }
    let min_volume_checked = maker_min_for_check(
        &base_coin,
        &rel_coin,
        &req.price,
        min_volume_checked,
        claim_fee_limit.as_ref(),
    );
    // CRD ch.60 R60.6.7 item 3: the preview applies the pre-trade spend-safety check of an order with the
    // default minimum volume, as the order the preview describes would carry; where a limit applies, at the effective
    // minimum.
    check_pre_trade_spend_safety(ctx, &base_coin, &rel_coin, min_volume_checked, &req.price)
        .await
        .map_to_mm(TradePreimageRpcError::from)?;
    let base_coin_ticker = base_coin.ticker();
    let rel_coin_ticker = rel_coin.ticker();
    // CRD ch.35, status note of 2026-12-27 after T35.69, item 4: `trade_preimage` reads through the cache.
    let volume = if req.max {
        let balance = base_coin
            .my_spendable_balance_by_mode(ReadMode::Cached)
            .compat()
            .await
            .mm_err(Into::into)?;
        calc_max_maker_vol(
            ctx,
            &base_coin,
            &balance,
            FeeApproxStage::TradePreimage,
            ReadMode::Cached,
        )
        .await
        .mm_err(Into::into)?
        .volume
    } else {
        // The minimum is a requirement: rounded up at the base coin's decimals; the volume is truncated.
        let decimals = base_coin.decimals();
        let threshold = display_rounded_up(&base_coin.min_trading_vol().to_decimal(), decimals);
        if req.volume.is_zero() {
            return MmError::err(TradePreimageRpcError::VolumeTooLow {
                coin: base_coin_ticker.to_owned(),
                volume: display_truncated(&req.volume.to_decimal(), decimals),
                threshold,
            });
        }
        req.volume
    };
    if let (true, Some(limit)) = (req.max, &claim_fee_limit) {
        limit.check_volume(&volume).map_to_mm(TradePreimageRpcError::from)?;
    }
    if let (true, Some(term)) = (req.max, raised_default_term.as_ref()) {
        let capped = raised_default_for_check(&base_coin, &rel_coin, &req.price, term, Some(&volume));
        let capped = maker_min_for_check(&base_coin, &rel_coin, &req.price, capped, claim_fee_limit.as_ref());
        check_pre_trade_spend_safety(ctx, &base_coin, &rel_coin, capped, &req.price)
            .await
            .map_to_mm(TradePreimageRpcError::from)?;
    }

    let preimage_value = TradePreimageValue::Exact(volume.to_decimal());
    let base_coin_fee = base_coin
        .get_sender_trade_fee_by_mode(preimage_value, FeeApproxStage::TradePreimage, ReadMode::Cached)
        .await
        .mm_err(|e| TradePreimageRpcError::from_trade_preimage_error(e, base_coin_ticker))?;
    let rel_coin_fee = rel_coin
        .get_receiver_trade_fee(FeeApproxStage::TradePreimage)
        .compat()
        .await
        .mm_err(|e| TradePreimageRpcError::from_trade_preimage_error(e, rel_coin_ticker))?;

    if req.max {
        // Note the `calc_max_maker_vol` returns [`CheckBalanceError::NotSufficientBalance`] error if the balance of `base_coin` is not sufficient.
        // So we have to check the balance of the other coin only.
        check_other_coin_balance_for_swap(ctx, &rel_coin, None, rel_coin_fee.clone(), ReadMode::Cached)
            .await
            .mm_err(Into::into)?
    } else {
        let prepared_params = MakerSwapPreparedParams {
            maker_payment_trade_fee: base_coin_fee.clone(),
            taker_payment_spend_trade_fee: rel_coin_fee.clone(),
        };
        check_balance_for_maker_swap(
            ctx,
            &base_coin,
            &rel_coin,
            volume.clone(),
            None,
            Some(prepared_params),
            FeeApproxStage::TradePreimage,
            ReadMode::Cached,
        )
        .await
        .mm_err(Into::into)?;
    }

    let conf_settings = OrderConfirmationsSettings {
        base_confs: base_coin.required_confirmations(),
        base_nota: base_coin.requires_notarization(),
        rel_confs: rel_coin.required_confirmations(),
        rel_nota: rel_coin.requires_notarization(),
    };
    let builder = MakerOrderBuilder::new(&base_coin, &rel_coin)
        .with_max_base_vol(volume.clone())
        .with_price(req.price)
        .with_conf_settings(conf_settings);
    // perform an additional validation
    let _order = builder.build().map_to_mm(|e| {
        TradePreimageRpcError::from_maker_order_build_error(
            e,
            base_coin_ticker,
            rel_coin_ticker,
            base_coin.decimals(),
            rel_coin.decimals(),
        )
    })?;

    let volume = if req.max { Some(volume) } else { None };
    Ok(MakerTradePreimage {
        base_coin_fee,
        rel_coin_fee,
        volume,
    })
}

pub struct CoinVolumeInfo {
    pub volume: MmNumber,
    pub balance: MmNumber,
    pub locked_by_swaps: MmNumber,
}

/// Get max maker volume by fetching spendable balance first. `mode` says how the balances and the allowance are read
/// (CRD ch.35, status note of 2026-12-27 after T35.69, item 4).
pub async fn get_max_maker_vol(
    ctx: &MmArc,
    my_coin: &MmCoinEnum,
    mode: ReadMode,
) -> CheckBalanceResult<CoinVolumeInfo> {
    let my_balance = my_coin
        .my_spendable_balance_by_mode(mode)
        .compat()
        .await
        .mm_err(Into::into)?;
    calc_max_maker_vol(ctx, my_coin, &my_balance, FeeApproxStage::OrderIssue, mode).await
}

/// Calculate max Maker volume.
/// Returns [`CheckBalanceError::NotSufficientBalance`] if the balance is not sufficient.
/// Note the function checks base coin balance if the trade fee should be paid in base coin.
/// `mode` says how the platform balance and the allowance are read (CRD ch.35, status note of 2026-12-27 after T35.69,
/// item 4).
pub async fn calc_max_maker_vol(
    ctx: &MmArc,
    coin: &MmCoinEnum,
    balance: &BigDecimal,
    stage: FeeApproxStage,
    mode: ReadMode,
) -> CheckBalanceResult<CoinVolumeInfo> {
    let ticker = coin.ticker();
    let locked = get_locked_amount(ctx, ticker);
    let available = &MmNumber::from(balance.clone()) - &locked;
    let mut vol = available.clone();

    let preimage_value = TradePreimageValue::UpperBound(vol.to_decimal());
    let trade_fee = coin
        .get_sender_trade_fee_by_mode(preimage_value, stage, mode)
        .await
        .mm_err(|e| CheckBalanceError::from_trade_preimage_error(e, ticker))?;

    let fee_decimals = display_decimals(ctx, &trade_fee.coin).await;
    debug!(
        "{} trade fee {}",
        trade_fee.coin,
        display_truncated(&trade_fee.amount.to_decimal(), fee_decimals)
    );
    let mut required_to_pay_fee = MmNumber::from(0);
    if trade_fee.coin == ticker {
        vol = &vol - &trade_fee.amount;
        required_to_pay_fee = trade_fee.amount;
    } else {
        let base_coin_balance = coin.base_coin_balance_by_mode(mode).compat().await.mm_err(Into::into)?;
        check_base_coin_balance_for_swap(ctx, &MmNumber::from(base_coin_balance), trade_fee.clone(), None).await?;
    }
    let min_tx_amount = MmNumber::from(coin.min_tx_amount());
    if vol < min_tx_amount {
        let required = min_tx_amount + required_to_pay_fee;
        return MmError::err(CheckBalanceError::not_sufficient_balance_shown(
            ticker,
            coin.decimals(),
            &available,
            &required,
            &locked,
        ));
    }
    Ok(CoinVolumeInfo {
        volume: vol,
        balance: MmNumber::from(balance.clone()),
        locked_by_swaps: locked,
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod maker_swap_tests {
    use super::*;
    use crate::mm2::lp_swap::recovery_record::{load_attempts, logged_lines_naming, recorded_attempt,
                                               RecoveryBroadcast, RecoveryEntry};
    use crate::mm2::lp_swap::SWAP_WIRE_PUBKEY_LEN;
    use coins::eth::{addr_from_str, signed_eth_tx_from_bytes, SignedEthTx};
    use coins::{FailedBroadcastKind, HtlcPaymentCheck, MarketCoinOps, MmCoin, PaymentRebroadcast, SwapOps, TestCoin};
    use common::{block_on, new_uuid};
    use crypto::privkey::key_pair_from_seed;
    use mm2_core::mm_ctx::MmCtxBuilder;
    use mocktopus::mocking::*;
    use serde_json as json;
    use std::sync::atomic::AtomicUsize;

    /// A finished maker swap whose payment transaction is reported as failed but was actually sent.
    const MAKER_SAVED_PAYMENT_ERRORED_BUT_SENT: &str = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","TakerPaymentValidateFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentRefunded","MakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker_amount":"3.54932734","maker_coin":"KMD","maker_coin_start_block":1452970,"maker_payment_confirmations":1,"maker_payment_lock":1563759539,"my_persistent_pub":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret":"0000000000000000000000000000000000000000000000000000000000000000","started_at":1563743939,"taker":"101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9","taker_amount":"0.02004833998671660000000000","taker_coin":"ETH","taker_coin_start_block":8196380,"taker_payment_confirmations":1,"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"},"type":"Started"},"timestamp":1563743939211},{"event":{"data":{"taker_payment_locktime":1563751737,"taker_pubkey":"03101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9"},"type":"Negotiated"},"timestamp":1563743979835},{"event":{"data":{"tx_hash":"a59203eb2328827de00bed699a29389792906e4f39fdea145eb40dc6b3821bd6","tx_hex":"f8690284ee6b280082520894d8997941dd1346e9231118d5685d866294f59e5b865af3107a4000801ca0743d2b7c9fad65805d882179062012261be328d7628ae12ee08eff8d7657d993a07eecbd051f49d35279416778faa4664962726d516ce65e18755c9b9406a9c2fd"},"type":"TakerFeeValidated"},"timestamp":1563744052878},{"event":{"data":{"error":"lp_swap:1888] eth:654] RPC error: Error { code: ServerError(-32010), message: \"Transaction with the same hash was already imported.\", data: None }"},"type":"MakerPaymentTransactionFailed"},"timestamp":1563744118577},{"event":{"type":"Finished"},"timestamp":1563763243350}],"success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"}"#;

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
    fn test_recover_funds_maker_swap_payment_errored_but_sent() {
        // the swap ends up with MakerPaymentTransactionFailed error but the transaction is actually
        // sent, need to find it and refund
        // TODO remove TransactionDetails from json
        let maker_saved_json = MAKER_SAVED_PAYMENT_ERRORED_BUT_SENT;
        let maker_saved_swap: MakerSavedSwap = json::from_str(maker_saved_json).unwrap();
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

        static mut MAKER_REFUND_CALLED: bool = false;
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            unsafe { MAKER_REFUND_CALLED = true };
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();
        let actual = block_on(maker_swap.recover_funds()).unwrap();
        let expected = RecoveredSwap {
            action: RecoveredSwapAction::RefundedMyPayment,
            coin: "ticker".to_string(),
            transaction: eth_tx_for_test().into(),
        };
        assert_eq!(expected, actual);
        assert!(unsafe { MY_PAYMENT_SENT_CALLED });
        assert!(unsafe { MAKER_REFUND_CALLED });
    }

    /// A maker swap loaded from the saved log of `MAKER_SAVED_PAYMENT_ERRORED_BUT_SENT`, with both coins mocked.
    /// Its `started_at` lies in 2019, so every swap built here is far past the payment send deadline until a test
    /// moves `started_at` forward.
    fn maker_swap_for_payment_stage() -> MakerSwap {
        let maker_saved_swap: MakerSavedSwap = json::from_str(MAKER_SAVED_PAYMENT_ERRORED_BUT_SENT).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);
        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap()
        .0
    }

    /// Puts `swap` inside both bounds of a new maker payment send: it started now, and its taker fee was validated
    /// now. The saved log of `maker_swap_for_payment_stage` holds the times of 2019 for both. Returns that time.
    fn start_and_validate_fee_now(swap: &MakerSwap) -> u64 {
        let now = now_ms() / 1000;
        swap.w().data.started_at = now;
        swap.taker_fee_validated_at.store(now, Ordering::Relaxed);
        now
    }

    /// T21 (CRD ch.51 R17): a maker payment already on chain is adopted when the stage is re-entered after the send
    /// deadline: `MakerPaymentSent` with that transaction, no second broadcast, no payment-failed event.
    #[test]
    fn maker_payment_resumed_after_deadline_with_payment_on_chain_adopts_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEND_CALLS: AtomicUsize = AtomicUsize::new(0);

        let maker_swap = maker_swap_for_payment_stage();
        assert!(maker_swap.r().data.started_at + maker_swap.r().data.lock_duration / 3 < now_ms() / 1000);
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(Some(eth_tx_for_test().into()))))
        });
        TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SEND_CALLS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let (command, events) = block_on(maker_swap.maker_payment()).unwrap();
        assert!(matches!(command, Some(MakerSwapCommand::WaitForTakerPayment)));
        assert_eq!(events.len(), 1);
        match &events[0] {
            MakerSwapEvent::MakerPaymentSent(ident) => {
                let tx: coins::TransactionEnum = eth_tx_for_test().into();
                assert_eq!(ident.tx_hash, tx.tx_hash());
                assert_eq!(ident.tx_hex, tx.tx_hex().into());
            },
            other => panic!("expected MakerPaymentSent, got {other:?}"),
        }
        assert_eq!(
            SEND_CALLS.load(Ordering::SeqCst),
            0,
            "a found payment is never sent again"
        );
    }

    /// T21 (CRD ch.51 R17): past the send deadline with nothing on chain the step fails with the timeout error and
    /// broadcasts nothing.
    #[test]
    fn maker_payment_after_deadline_without_payment_fails_without_sending() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEND_CALLS: AtomicUsize = AtomicUsize::new(0);

        let maker_swap = maker_swap_for_payment_stage();
        TestCoin::check_if_my_payment_sent
            .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(None))));
        TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SEND_CALLS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let (command, events) = block_on(maker_swap.maker_payment()).unwrap();
        assert!(matches!(command, Some(MakerSwapCommand::Finish)));
        assert_eq!(events.len(), 1);
        match &events[0] {
            MakerSwapEvent::MakerPaymentTransactionFailed(err) => {
                assert!(err.error.contains("Timeout"), "{}", err.error)
            },
            other => panic!("expected MakerPaymentTransactionFailed, got {other:?}"),
        }
        assert_eq!(SEND_CALLS.load(Ordering::SeqCst), 0);
    }

    /// T21 (CRD ch.51 R17): a failed already-sent search fails the step with that error, at any time, and broadcasts
    /// nothing.
    #[test]
    fn maker_payment_search_error_fails_the_step_without_sending() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEND_CALLS: AtomicUsize = AtomicUsize::new(0);

        let maker_swap = maker_swap_for_payment_stage();
        // Inside the deadline, so the failure cannot come from the timeout.
        maker_swap.w().data.started_at = now_ms() / 1000;
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::err("search backend down".to_string())))
        });
        TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SEND_CALLS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let (command, events) = block_on(maker_swap.maker_payment()).unwrap();
        assert!(matches!(command, Some(MakerSwapCommand::Finish)));
        assert_eq!(events.len(), 1);
        match &events[0] {
            MakerSwapEvent::MakerPaymentTransactionFailed(err) => {
                assert!(err.error.contains("search backend down"), "{}", err.error)
            },
            other => panic!("expected MakerPaymentTransactionFailed, got {other:?}"),
        }
        assert_eq!(SEND_CALLS.load(Ordering::SeqCst), 0);
    }

    /// T21 (CRD ch.51 R17): the normal path is unchanged: inside the deadline, nothing found, the payment is sent once
    /// and reported as `MakerPaymentSent`.
    #[test]
    fn maker_payment_within_deadline_not_found_sends() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEND_CALLS: AtomicUsize = AtomicUsize::new(0);

        let maker_swap = maker_swap_for_payment_stage();
        start_and_validate_fee_now(&maker_swap);
        TestCoin::check_if_my_payment_sent
            .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(None))));
        TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SEND_CALLS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let (command, events) = block_on(maker_swap.maker_payment()).unwrap();
        assert!(matches!(command, Some(MakerSwapCommand::WaitForTakerPayment)));
        assert_eq!(events.len(), 1);
        assert!(matches!(&events[0], MakerSwapEvent::MakerPaymentSent(_)));
        assert_eq!(SEND_CALLS.load(Ordering::SeqCst), 1);
    }

    thread_local! {
        static SEARCHES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        static SENDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Runs the maker payment step of a swap inside its send deadline, with the already-sent search finding
    /// nothing. `fresh` is whether this process started the swap, `shielded` whether the coin's HTLC key is
    /// random per swap, `with_payment_event` whether the log already holds `MakerPaymentSent`. Returns how
    /// many times the search ran, how many payments were sent, and the step's result.
    fn run_maker_payment_step(
        fresh: bool,
        shielded: bool,
        with_payment_event: bool,
    ) -> (usize, usize, (Option<MakerSwapCommand>, Vec<MakerSwapEvent>)) {
        SEARCHES.with(|c| c.set(0));
        SENDS.with(|c| c.set(0));
        let maker_swap = maker_swap_for_payment_stage();
        start_and_validate_fee_now(&maker_swap);
        maker_swap.started_in_this_process.store(fresh, Ordering::Relaxed);
        if with_payment_event {
            let tx: coins::TransactionEnum = eth_tx_for_test().into();
            maker_swap.w().maker_payment = Some(TransactionIdentifier {
                tx_hex: tx.tx_hex().into(),
                tx_hash: tx.tx_hash(),
                chain_refund: None,
            });
        }
        TestCoin::htlc_key_is_random_per_swap.mock_safe(move |_| MockResult::Return(shielded));
        // A maker never asks the taker's refusal question (CRD ch.39 R39.11.28).
        TestCoin::ensure_own_payment_watchable.mock_safe(|_| panic!("the maker payment step asked R39.11.28"));
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            SEARCHES.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::ok(None)))
        });
        TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let result = block_on(maker_swap.maker_payment()).unwrap();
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

    /// Runs the maker payment step of a swap inside its send deadline whose already-sent search answers an error
    /// `errors_first` times and then `then`: `Some(true)` a payment, `Some(false)` "not sent", `None` an error for
    /// ever. `resumed` is whether the kick-start resumed the swap at this step; `cap_in_secs` is how far ahead the
    /// refund deadline lies. Returns how many times the search ran, how many payments were sent, and the result.
    fn run_resumed_maker_payment_step(
        resumed: bool,
        errors_first: usize,
        then: Option<bool>,
        cap_in_secs: u64,
    ) -> (usize, usize, (Option<MakerSwapCommand>, Vec<MakerSwapEvent>)) {
        run_asking_maker_payment_step(resumed, 0, errors_first, then, cap_in_secs)
    }

    /// [`run_resumed_maker_payment_step`] with `marked_errors`: how many of the search's first errors carry the
    /// coin's undetermined mark.
    fn run_asking_maker_payment_step(
        resumed: bool,
        marked_errors: usize,
        errors_first: usize,
        then: Option<bool>,
        cap_in_secs: u64,
    ) -> (usize, usize, (Option<MakerSwapCommand>, Vec<MakerSwapEvent>)) {
        SEARCHES.with(|c| c.set(0));
        SENDS.with(|c| c.set(0));
        ERRORS_FIRST.with(|c| c.set(errors_first));
        THEN_FOUND.with(|c| c.set(then));
        MARKED_SEARCH_ERRORS.with(|c| c.set(marked_errors));
        let swap = maker_swap_for_payment_stage();
        let now = start_and_validate_fee_now(&swap);
        swap.w().data.maker_payment_lock = now + cap_in_secs - 3700;
        if resumed {
            swap.note_kick_start_command(&MakerSwapCommand::SendPayment);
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
        TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let result = block_on(swap.maker_payment_paced(TEST_RESUMED_PACING)).unwrap();
        (SEARCHES.with(|c| c.get()), SENDS.with(|c| c.get()), result)
    }

    /// The text of the single payment-failed event of a step that finished the swap.
    fn maker_payment_failed_text(result: &(Option<MakerSwapCommand>, Vec<MakerSwapEvent>)) -> String {
        assert!(matches!(result.0, Some(MakerSwapCommand::Finish)));
        assert_eq!(result.1.len(), 1);
        match &result.1[0] {
            MakerSwapEvent::MakerPaymentTransactionFailed(err) => err.error.clone(),
            other => panic!("expected MakerPaymentTransactionFailed, got {other:?}"),
        }
    }

    /// CRD ch.39 §39.11.5A, maker: a swap resumed at the payment step adopts a payment the first query finds.
    #[test]
    fn resumed_maker_payment_found_at_once_is_adopted() {
        let (searches, sends, result) = run_resumed_maker_payment_step(true, 0, Some(true), 100_000);
        assert_eq!((searches, sends), (1, 0));
        assert!(matches!(result.0, Some(MakerSwapCommand::WaitForTakerPayment)));
        assert!(matches!(&result.1[..], [MakerSwapEvent::MakerPaymentSent(_)]));
    }

    /// CRD ch.39 §39.11.5A, maker: an undetermined answer is asked again; "not sent" inside the send deadline then
    /// sends the payment once.
    #[test]
    fn resumed_maker_payment_undetermined_then_not_sent_sends_once() {
        let (searches, sends, result) = run_resumed_maker_payment_step(true, 1, Some(false), 100_000);
        assert_eq!((searches, sends), (2, 1));
        assert!(matches!(result.0, Some(MakerSwapCommand::WaitForTakerPayment)));
        assert!(matches!(&result.1[..], [MakerSwapEvent::MakerPaymentSent(_)]));
    }

    /// CRD ch.39 §39.11.5A, maker: undetermined through the bound, then found: the payment is adopted and nothing
    /// is sent.
    #[test]
    fn resumed_maker_payment_found_after_the_bound_is_adopted() {
        let (searches, sends, result) = run_resumed_maker_payment_step(true, 3, Some(true), 100_000);
        assert_eq!((searches, sends), (4, 0));
        assert!(matches!(result.0, Some(MakerSwapCommand::WaitForTakerPayment)));
        assert!(matches!(&result.1[..], [MakerSwapEvent::MakerPaymentSent(_)]));
    }

    /// CRD ch.39 §39.11.5A, maker: undetermined through the bound, then "not sent": the step fails and nothing is
    /// sent, although the send deadline has not passed.
    #[test]
    fn resumed_maker_payment_not_sent_after_the_bound_fails_without_sending() {
        let (searches, sends, result) = run_resumed_maker_payment_step(true, 3, Some(false), 100_000);
        assert_eq!((searches, sends), (4, 0));
        let text = maker_payment_failed_text(&result);
        assert!(text.contains("now reports no payment; nothing was sent"), "{text}");
    }

    /// CRD ch.39 §39.11.5A, maker: undetermined until the refund deadline: the step fails, names the manual
    /// recovery and the coin's last error, and nothing is sent.
    #[test]
    fn resumed_maker_payment_undetermined_to_the_cap_names_manual_recovery() {
        let (searches, sends, result) = run_resumed_maker_payment_step(true, 0, None, 2);
        assert!(searches > 3, "the slow phase must have asked: {searches}");
        assert_eq!(sends, 0);
        let text = maker_payment_failed_text(&result);
        assert!(text.contains("stayed undetermined until the refund deadline"), "{text}");
        assert!(text.contains("recover_funds_of_swap"), "{text}");
        assert!(text.contains("search backend down"), "{text}");
    }

    /// CRD ch.39 R39.11.19, maker: a swap that was not resumed at the payment step asks once and fails on an
    /// undetermined answer.
    #[test]
    fn not_resumed_maker_payment_undetermined_asks_once() {
        let (searches, sends, result) = run_resumed_maker_payment_step(false, 0, None, 100_000);
        assert_eq!((searches, sends), (1, 0));
        let text = maker_payment_failed_text(&result);
        assert!(text.contains("search backend down"), "{text}");
        assert!(!text.contains("recover_funds_of_swap"), "{text}");
    }

    /// CRD ch.51, status note of 2026-11-28 after R29, maker: a swap that was not resumed at the payment step asks
    /// again after an answer the coin marks as undetermined; "not sent" inside the send deadline then sends once.
    #[test]
    fn not_resumed_maker_payment_marked_error_then_not_sent_sends_once() {
        let (searches, sends, result) = run_asking_maker_payment_step(false, usize::MAX, 1, Some(false), 100_000);
        assert_eq!((searches, sends), (2, 1));
        assert!(matches!(result.0, Some(MakerSwapCommand::WaitForTakerPayment)));
        assert!(matches!(&result.1[..], [MakerSwapEvent::MakerPaymentSent(_)]));
    }

    /// The same, maker: marked answers through the fast phase, then found: the payment is adopted, nothing is sent.
    #[test]
    fn not_resumed_maker_payment_marked_errors_then_found_is_adopted() {
        let (searches, sends, result) = run_asking_maker_payment_step(false, usize::MAX, 3, Some(true), 100_000);
        assert_eq!((searches, sends), (4, 0));
        assert!(matches!(result.0, Some(MakerSwapCommand::WaitForTakerPayment)));
        assert!(matches!(&result.1[..], [MakerSwapEvent::MakerPaymentSent(_)]));
    }

    /// The same, maker: marked answers through the fast phase, then "not sent": the step fails, nothing is sent.
    #[test]
    fn not_resumed_maker_payment_marked_errors_then_not_sent_fails_without_sending() {
        let (searches, sends, result) = run_asking_maker_payment_step(false, usize::MAX, 3, Some(false), 100_000);
        assert_eq!((searches, sends), (4, 0));
        let text = maker_payment_failed_text(&result);
        assert!(
            text.contains("now reports no payment; nothing was sent"),
            "the payment-failed text does not say that the check reports no payment"
        );
    }

    /// The same, maker: marked answers until the refund deadline: the step fails, names the manual recovery and
    /// the kind of the last error only, and nothing is sent.
    #[test]
    fn not_resumed_maker_payment_marked_errors_to_the_cap_name_the_kind_only() {
        let (searches, sends, result) = run_asking_maker_payment_step(false, usize::MAX, 0, None, 2);
        assert!(searches > 3, "the slow phase did not ask");
        assert_eq!(sends, 0);
        let text = maker_payment_failed_text(&result);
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

    /// CRD ch.39 R39.11.19, maker: an error without the mark ends the step at once at any attempt, also after
    /// marked ones, in the fast phase and after it.
    #[test]
    fn not_resumed_maker_payment_unmarked_error_ends_the_step_at_any_attempt() {
        for marked_first in [2, 4] {
            let (searches, sends, result) = run_asking_maker_payment_step(false, marked_first, 0, None, 100_000);
            assert_eq!((searches, sends), (marked_first + 1, 0));
            let text = maker_payment_failed_text(&result);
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

    /// One answer of the scripted read for a failed send.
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
        /// The answers of the scripted read for a failed send, in order. After the last one the read answers
        /// `READ_THEN` for ever.
        static READ_SCRIPT: std::cell::RefCell<Vec<Read>> = const { std::cell::RefCell::new(Vec::new()) };
        static READ_THEN: std::cell::Cell<Read> = const { std::cell::Cell::new(Read::Fails) };
        /// How many times the coin was asked for the read, and how many times the read ran.
        static READ_REQUESTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        static SEND_KEEPS_TX: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static COIN_HAS_READ: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// The kind the error of the scripted send names, when it names one.
        static SEND_KIND: std::cell::Cell<Option<FailedBroadcastKind>> = const { std::cell::Cell::new(None) };
        /// What the scripted re-broadcast answers, call by call, and "open" after the last one; `None` when the
        /// coin has no such op.
        static REBROADCAST_SCRIPT: std::cell::Cell<Option<&'static [PaymentRebroadcast]>> =
            const { std::cell::Cell::new(None) };
        /// How many times the coin was asked for a re-broadcast.
        static REBROADCASTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// The error of the scripted send.
    const SEND_ERROR: &str = "the broadcast was answered by no node";
    /// The error of the scripted read for a failed send; no stored text may carry it.
    const READ_ERROR: &str = "read refused by node-b.example:8545";

    /// What a test of a failed maker payment send sets.
    #[derive(Clone, Copy)]
    struct FailedSend {
        /// Whether the send's error keeps the signed transaction.
        keeps_tx: bool,
        /// Whether the coin has a read for such a send.
        coin_has_read: bool,
        /// The kind the send's error names, when it names one.
        kind: Option<FailedBroadcastKind>,
        /// How long before the step runs the taker fee was validated, in seconds.
        fee_validated_secs_ago: u64,
        /// What the read answers after its script.
        read_then: Read,
        /// What the re-broadcast answers (see `REBROADCAST_SCRIPT`).
        rebroadcast: Option<&'static [PaymentRebroadcast]>,
        /// How far ahead the refund deadline lies, in seconds.
        cap_in_secs: u64,
    }

    /// A send whose error keeps the transaction and names no kind, of a coin with the read and without the
    /// re-broadcast, in a swap whose taker fee was validated now.
    const FAILED_SEND: FailedSend = FailedSend {
        keeps_tx: true,
        coin_has_read: true,
        kind: None,
        fee_validated_secs_ago: 0,
        read_then: Read::Fails,
        rebroadcast: None,
        cap_in_secs: 100_000,
    };

    /// The error of the scripted send: `SEND_KEEPS_TX` and `SEND_KIND` decide its variant.
    fn scripted_send_error() -> TransactionErr {
        let text = SEND_ERROR.to_string();
        match (SEND_KEEPS_TX.with(|c| c.get()), SEND_KIND.with(|c| c.get())) {
            (false, _) => TransactionErr::Plain(text),
            (true, None) => TransactionErr::TxRecoverable(eth_tx_for_test().into(), text),
            (true, Some(kind)) => TransactionErr::BroadcastFailed {
                tx: eth_tx_for_test().into(),
                text,
                kind,
            },
        }
    }

    /// A maker swap inside its send deadline, with the mocks of `case`: the already-sent search answers "not
    /// sent", the send ends with an error, and the read for a failed send answers `read_script` in order.
    fn maker_swap_with_failed_send(case: FailedSend, read_script: &[Read]) -> MakerSwap {
        SENDS.with(|c| c.set(0));
        READ_REQUESTS.with(|c| c.set(0));
        READS.with(|c| c.set(0));
        REBROADCASTS.with(|c| c.set(0));
        READ_SCRIPT.with(|script| *script.borrow_mut() = read_script.to_vec());
        READ_THEN.with(|c| c.set(case.read_then));
        SEND_KEEPS_TX.with(|c| c.set(case.keeps_tx));
        COIN_HAS_READ.with(|c| c.set(case.coin_has_read));
        SEND_KIND.with(|c| c.set(case.kind));
        REBROADCAST_SCRIPT.with(|c| c.set(case.rebroadcast));
        let swap = maker_swap_for_payment_stage();
        let now = start_and_validate_fee_now(&swap);
        swap.taker_fee_validated_at
            .store(now - case.fee_validated_secs_ago, Ordering::Relaxed);
        swap.w().data.maker_payment_lock = now + case.cap_in_secs - 3700;
        TestCoin::htlc_key_is_random_per_swap.mock_safe(|_| MockResult::Return(false));
        TestCoin::check_if_my_payment_sent
            .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(None))));
        TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::err(scripted_send_error())))
        });
        TestCoin::check_if_my_payment_sent_after_failed_send.mock_safe(|_, _, _, _, _, _| {
            READ_REQUESTS.with(|c| c.set(c.get() + 1));
            if !COIN_HAS_READ.with(|c| c.get()) {
                return MockResult::Return(None);
            }
            let asked = READS.with(|c| c.replace(c.get() + 1));
            let scripted = READ_SCRIPT.with(|script| script.borrow().get(asked).copied());
            let answer = match scripted.unwrap_or_else(|| READ_THEN.with(|c| c.get())) {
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

    /// What a run of the maker payment step with a failed send did.
    struct FailedSendRun {
        sends: usize,
        reads: usize,
        rebroadcasts: usize,
        result: (Option<MakerSwapCommand>, Vec<MakerSwapEvent>),
    }

    /// Runs the maker payment step of the swap of [`maker_swap_with_failed_send`].
    fn run_failed_maker_payment_send(case: FailedSend, read_script: &[Read]) -> FailedSendRun {
        let swap = maker_swap_with_failed_send(case, read_script);
        let result = block_on(swap.maker_payment_paced(TEST_RESUMED_PACING)).unwrap();
        FailedSendRun {
            sends: SENDS.with(|c| c.get()),
            reads: READS.with(|c| c.get()),
            rebroadcasts: REBROADCASTS.with(|c| c.get()),
            result,
        }
    }

    /// Runs only the wait that follows the failed send of the swap of [`maker_swap_with_failed_send`], so the
    /// taker fee of `case` may have been validated longer ago than a new send allows. Returns how many times the
    /// read ran, how many times the coin was asked for a re-broadcast, and the result of the wait.
    fn run_wait_after_failed_maker_payment_send(
        case: FailedSend,
        read_script: &[Read],
    ) -> (usize, usize, Result<coins::TransactionEnum, String>) {
        let swap = maker_swap_with_failed_send(case, read_script);
        let err = scripted_send_error();
        let result = block_on(swap.maker_payment_after_failed_send(&err, &[0; 20], TEST_RESUMED_PACING));
        (READS.with(|c| c.get()), REBROADCASTS.with(|c| c.get()), result)
    }

    /// Runs the maker payment step of a swap inside its send deadline whose already-sent search answers "not sent"
    /// and whose send ends with an error. `keeps_tx` is whether the error keeps the signed transaction,
    /// `coin_has_read` whether the coin has a read for such a send, `read_script` what that read answers:
    /// `Some(true)` the payment, `Some(false)` "not sent", `None` an error, and an error for ever after the last
    /// one; `cap_in_secs` is how far ahead the refund deadline lies. Returns how many payments were sent, how many
    /// times the read ran, and the result.
    fn run_maker_payment_step_with_failed_send(
        keeps_tx: bool,
        coin_has_read: bool,
        read_script: &[Option<bool>],
        cap_in_secs: u64,
    ) -> (usize, usize, (Option<MakerSwapCommand>, Vec<MakerSwapEvent>)) {
        let case = FailedSend {
            keeps_tx,
            coin_has_read,
            cap_in_secs,
            ..FAILED_SEND
        };
        let read_script: Vec<Read> = read_script
            .iter()
            .map(|answer| match answer {
                Some(true) => Read::Found,
                Some(false) => Read::NotSent,
                None => Read::Fails,
            })
            .collect();
        let run = run_failed_maker_payment_send(case, &read_script);
        (run.sends, run.reads, run.result)
    }

    /// Asserts that the step adopted a payment and goes on as after a successful send.
    fn assert_maker_payment_adopted(result: &(Option<MakerSwapCommand>, Vec<MakerSwapEvent>)) {
        assert!(matches!(result.0, Some(MakerSwapCommand::WaitForTakerPayment)));
        assert!(matches!(&result.1[..], [MakerSwapEvent::MakerPaymentSent(_)]));
    }

    /// Asserts that the step ended with the payment-failed event that carries the send's error.
    fn assert_maker_payment_failed_with_the_send_error(result: &(Option<MakerSwapCommand>, Vec<MakerSwapEvent>)) {
        let text = maker_payment_failed_text(result);
        assert!(
            text.contains(SEND_ERROR),
            "the payment-failed text does not carry the send's error"
        );
        assert!(
            !text.contains("recover_funds_of_swap"),
            "the payment-failed text of a payment that was not sent names the manual recovery"
        );
    }

    /// CRD ch.51, status note of 2026-11-28 after R29, maker: a send that ended with an error which kept the
    /// signed transaction, and the coin's read finds the payment: it is adopted, and the swap goes on as after a
    /// successful send.
    #[test]
    fn maker_payment_failed_send_found_by_the_read_is_adopted() {
        let (sends, reads, result) = run_maker_payment_step_with_failed_send(true, true, &[Some(true)], 100_000);
        assert_eq!((sends, reads), (1, 1));
        assert_maker_payment_adopted(&result);
    }

    /// CRD ch.51 T91 (§51.6M, status note of 2026-12-29, item 3), maker payment: a payment send that a server refused
    /// for its signatures ends the step with a payment-failed event whose text starts with the phrase, and writes one
    /// line at the error level, for an error that kept the transaction and for one that did not.
    #[test]
    fn t91_a_maker_payment_refused_for_its_signatures_is_named() {
        use crate::mm2::lp_swap::kept_send_follow::scripted::{assert_no_server_text, refused_by_server,
                                                              refused_signature_reasons};
        use crate::mm2::lp_swap::signature_refusal::take_refused_signature_lines;

        thread_local! {
            static REFUSAL: std::cell::RefCell<Option<TransactionErr>> = const { std::cell::RefCell::new(None) };
        }
        for (reason, group) in refused_signature_reasons() {
            let text = refused_by_server(reason);
            for err in [
                TransactionErr::TxRecoverable(eth_tx_for_test().into(), text.clone()),
                TransactionErr::Plain(text.clone()),
            ] {
                let case = FailedSend {
                    coin_has_read: false,
                    ..FAILED_SEND
                };
                let swap = maker_swap_with_failed_send(case, &[]);
                REFUSAL.with(|refusal| *refusal.borrow_mut() = Some(err));
                TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
                    let err = REFUSAL
                        .with(|refusal| refusal.borrow().clone())
                        .expect("the refusal is set");
                    MockResult::Return(Box::new(futures01::future::err(err)))
                });
                take_refused_signature_lines();
                let result = block_on(swap.maker_payment_paced(TEST_RESUMED_PACING)).unwrap();
                let ticker = swap.maker_coin.ticker();
                let phrase = group.phrase(ticker);
                let stored = maker_payment_failed_text(&result);
                let error = stored.strip_prefix(&format!("{phrase}; ")).unwrap_or_default();
                assert!(
                    error.contains(reason),
                    "the stored text does not start with the phrase, followed by the send's error"
                );
                assert!(!error.contains(&phrase), "the stored text holds the phrase twice");
                let line = format!(
                    "Swap {} (maker payment, {}): {}",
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

    /// The same, maker: the read answers an error, in the fast phase and after it, and is asked again; the payment
    /// it then finds is adopted, and nothing is sent again.
    #[test]
    fn maker_payment_failed_send_read_error_then_found_is_adopted() {
        let (sends, reads, result) = run_maker_payment_step_with_failed_send(true, true, &[None, Some(true)], 100_000);
        assert_eq!((sends, reads), (1, 2));
        assert_maker_payment_adopted(&result);

        let script = [None, None, None, None, Some(true)];
        let (sends, reads, result) = run_maker_payment_step_with_failed_send(true, true, &script, 100_000);
        assert_eq!((sends, reads), (1, 5));
        assert_maker_payment_adopted(&result);
    }

    /// The same, maker: "not sent" twice in a row ends the step with the send's error, in the fast phase and after
    /// it.
    #[test]
    fn maker_payment_failed_send_not_sent_twice_fails_with_the_send_error() {
        let script = [Some(false), Some(false)];
        let (sends, reads, result) = run_maker_payment_step_with_failed_send(true, true, &script, 100_000);
        assert_eq!((sends, reads), (1, 2));
        assert_maker_payment_failed_with_the_send_error(&result);

        let script = [None, None, None, Some(false), Some(false)];
        let (sends, reads, result) = run_maker_payment_step_with_failed_send(true, true, &script, 100_000);
        assert_eq!((sends, reads), (1, 5));
        assert_maker_payment_failed_with_the_send_error(&result);
    }

    /// The same, maker: "not sent" once and then the payment: it is adopted. A "not sent" followed by an error
    /// starts the count again.
    #[test]
    fn maker_payment_failed_send_not_sent_once_then_found_is_adopted() {
        let script = [Some(false), Some(true)];
        let (sends, reads, result) = run_maker_payment_step_with_failed_send(true, true, &script, 100_000);
        assert_eq!((sends, reads), (1, 2));
        assert_maker_payment_adopted(&result);

        let script = [Some(false), None, Some(false), Some(false)];
        let (sends, reads, result) = run_maker_payment_step_with_failed_send(true, true, &script, 100_000);
        assert_eq!((sends, reads), (1, 4));
        assert_maker_payment_failed_with_the_send_error(&result);
    }

    /// The same, maker: a coin without the read ends the step with the send's error at once.
    #[test]
    fn maker_payment_failed_send_of_a_coin_without_the_read_fails_at_once() {
        let (sends, reads, result) = run_maker_payment_step_with_failed_send(true, false, &[Some(true)], 100_000);
        assert_eq!((sends, reads), (1, 0));
        assert_eq!(READ_REQUESTS.with(|c| c.get()), 1);
        assert_maker_payment_failed_with_the_send_error(&result);
    }

    /// The same, maker: a send error that kept no transaction ends the step at once, and the coin is not asked for
    /// the read.
    #[test]
    fn maker_payment_failed_send_without_a_transaction_fails_at_once() {
        let (sends, reads, result) = run_maker_payment_step_with_failed_send(false, true, &[Some(true)], 100_000);
        assert_eq!((sends, reads), (1, 0));
        assert_eq!(READ_REQUESTS.with(|c| c.get()), 0);
        assert_maker_payment_failed_with_the_send_error(&result);
    }

    /// The same, maker: the read stays undetermined until the refund deadline: the step fails, the text names the
    /// manual recovery and the kind of the last error only, and nothing is sent again.
    #[test]
    fn maker_payment_failed_send_undetermined_to_the_cap_names_manual_recovery() {
        let (sends, reads, result) = run_maker_payment_step_with_failed_send(true, true, &[], 2);
        assert_eq!(sends, 1);
        assert!(reads > 3, "the slow phase did not ask");
        let text = maker_payment_failed_text(&result);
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

    /// A payment is never signed again. Another transaction has the nonce of the kept payment at every ask: the read
    /// alone ends the wait, and the payment was sent once.
    #[test]
    fn maker_payment_whose_nonce_is_taken_at_every_ask_is_signed_once() {
        for (answers, adopted) in [([Read::NotSent, Read::NotSent], false), ([Read::Found; 2], true)] {
            let case = FailedSend {
                rebroadcast: Some(&[PaymentRebroadcast::NonceTaken; 8]),
                ..FAILED_SEND
            };
            let script: Vec<Read> = [Read::NonceUnused; 6].into_iter().chain(answers).collect();
            let run = run_failed_maker_payment_send(case, &script);
            assert_eq!((run.sends, run.rebroadcasts), (1, 6));
            if adopted {
                assert_maker_payment_adopted(&run.result);
            } else {
                assert_maker_payment_failed_with_the_send_error(&run.result);
            }
        }
    }

    // ---- CRD ch.51 T68 item 3: the transaction of the failed send in the payment-failed event ----

    /// The member `failed_tx` of the single payment-failed event of a step that finished the swap.
    fn maker_payment_failed_tx(
        result: &(Option<MakerSwapCommand>, Vec<MakerSwapEvent>),
    ) -> Option<TransactionIdentifier> {
        assert!(matches!(result.0, Some(MakerSwapCommand::Finish)));
        match &result.1[..] {
            [MakerSwapEvent::MakerPaymentTransactionFailed(err)] => err.failed_tx.clone(),
            _ => panic!("the step did not end with the payment-failed event only"),
        }
    }

    /// T68 item 3, the maker payment (CRD ch.51, status note of 2026-12-14 after R50A, item 1): a payment send whose
    /// error kept the signed transaction, and whose wait ends without the payment, ends with
    /// `MakerPaymentTransactionFailed` that holds the id and the bytes of that transaction, on a coin with the read
    /// and on a coin without it. An error without a transaction, and a step that ends before a send, give an event
    /// without the member.
    #[test]
    fn t68_the_maker_payment_failed_event_holds_the_transaction_the_send_error_kept() {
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
        let (sends, _, result) = run_maker_payment_step_with_failed_send(true, true, &script, 100_000);
        assert_eq!(sends, 1);
        assert!(
            maker_payment_failed_tx(&result).as_ref() == Some(&kept),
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
        let (sends, _, result) = run_maker_payment_step_with_failed_send(true, false, &[Some(true)], 100_000);
        assert_eq!(sends, 1);
        assert!(
            maker_payment_failed_tx(&result).as_ref() == Some(&kept),
            "the payment-failed event of a coin without the read does not hold the kept transaction"
        );

        // An error that kept no transaction.
        let (sends, _, result) = run_maker_payment_step_with_failed_send(false, true, &[Some(true)], 100_000);
        assert_eq!(sends, 1);
        assert!(
            maker_payment_failed_tx(&result).is_none(),
            "the payment-failed event of an error without a transaction holds the member"
        );
        let event_json = json::to_value(&result.1[0]).unwrap();
        assert!(
            event_json["data"].get("failed_tx").is_none(),
            "the JSON of the payment-failed event without the member has the key"
        );

        // The taker's wait for the maker payment has passed: the step ends before a send.
        let (sends, _, result) = run_maker_payment_step_after_fee(Some(601));
        assert_eq!(sends, 0);
        assert!(
            maker_payment_failed_tx(&result).is_none(),
            "the payment-failed event of a step that sent nothing holds the member"
        );
    }

    // ---- The taker's wait for the maker payment as a second bound of a new send ----

    /// The time of the `TakerFeeValidated` event in the saved log of `maker_swap_for_payment_stage`, in seconds.
    const SAVED_FEE_VALIDATED_AT: u64 = 1_563_744_052;

    /// Runs the maker payment step of a swap that started now, whose taker fee was validated
    /// `fee_validated_secs_ago` seconds ago (`None`: the time is not known), with the already-sent search finding
    /// nothing. Returns how many payments were sent, the time the fee was validated at, and the result.
    fn run_maker_payment_step_after_fee(
        fee_validated_secs_ago: Option<u64>,
    ) -> (usize, u64, (Option<MakerSwapCommand>, Vec<MakerSwapEvent>)) {
        SENDS.with(|c| c.set(0));
        let swap = maker_swap_for_payment_stage();
        let now = start_and_validate_fee_now(&swap);
        let validated_at = fee_validated_secs_ago.map_or(0, |ago| now - ago);
        swap.taker_fee_validated_at.store(validated_at, Ordering::Relaxed);
        TestCoin::htlc_key_is_random_per_swap.mock_safe(|_| MockResult::Return(false));
        TestCoin::check_if_my_payment_sent
            .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(None))));
        TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let result = block_on(swap.maker_payment()).unwrap();
        (SENDS.with(|c| c.get()), validated_at, result)
    }

    /// The bound is the taker's wait of 600 s, counted from the validated taker fee: a time of exactly 600 s after
    /// it is within the bound, one second more is past it.
    #[test]
    fn the_taker_wait_for_the_maker_payment_is_600_s_from_the_validated_fee() {
        assert_eq!(TAKER_WAIT_FOR_MAKER_PAYMENT_SECS, 600);
        let validated_at = 1_700_000_000;
        assert!(!taker_wait_for_maker_payment_passed(validated_at, validated_at));
        assert!(!taker_wait_for_maker_payment_passed(validated_at + 599, validated_at));
        assert!(!taker_wait_for_maker_payment_passed(validated_at + 600, validated_at));
        assert!(taker_wait_for_maker_payment_passed(validated_at + 601, validated_at));
        assert_eq!(
            taker_wait_passed_text(validated_at + 601, validated_at + 600),
            "the taker's wait for the maker payment has passed (1700000601 > 1700000600); the maker payment is not sent"
        );
    }

    /// A maker payment is not sent later than 600 s after the taker fee was validated, although the send deadline
    /// has not passed: the step ends with the payment-failed event, whose text gives the two times, and nothing is
    /// sent.
    #[test]
    fn maker_payment_601_s_after_the_validated_fee_fails_without_sending() {
        let (sends, validated_at, result) = run_maker_payment_step_after_fee(Some(601));
        assert_eq!(sends, 0, "a maker payment was sent after the taker's wait had passed");
        let text = maker_payment_failed_text(&result);
        assert!(
            text.contains("the taker's wait for the maker payment has passed ("),
            "the payment-failed text does not say that the taker's wait has passed"
        );
        assert!(
            text.contains(&format!(" > {}); the maker payment is not sent", validated_at + 600)),
            "the payment-failed text does not give the end of the taker's wait"
        );
        assert!(
            !text.contains("Timeout"),
            "the payment-failed text names the send deadline, which has not passed"
        );
    }

    /// Within 600 s of the validated taker fee the payment is sent as before.
    #[test]
    fn maker_payment_599_s_after_the_validated_fee_sends() {
        let (sends, _, result) = run_maker_payment_step_after_fee(Some(599));
        assert_eq!(sends, 1);
        assert_maker_payment_adopted(&result);
    }

    /// Without the time of the validated taker fee only the send deadline applies.
    #[test]
    fn maker_payment_without_the_time_of_the_validated_fee_sends_within_the_send_deadline() {
        let (sends, _, result) = run_maker_payment_step_after_fee(None);
        assert_eq!(sends, 1);
        assert_maker_payment_adopted(&result);
    }

    /// A swap that runs is not touched by the readiness check (maintainer decision of 2026-12-17 under CRD ch.51
    /// R100): while a Light-mode shielded coin's wallet scan is behind its tip, its maker payment is sent as before.
    #[test]
    fn a_running_swap_sends_its_maker_payment_while_a_wallet_scan_is_behind() {
        use coins::z_coin::{wallet_scan_readiness, WalletScanState};
        let behind = || {
            wallet_scan_readiness("ARRR", WalletScanState {
                sync_failed: false,
                first_pass_done: true,
                known_tip: 110,
                scanned_through: 100,
            })
        };
        assert!(behind().is_err(), "the wallet scan is not ready");
        TestCoin::swap_evidence_ready.mock_safe(move |_| MockResult::Return(Box::pin(async move { behind() })));
        TestCoin::swap_evidence_ready_for_pause
            .mock_safe(move |_| MockResult::Return(Box::pin(async move { behind() })));
        let (sends, _, result) = run_maker_payment_step_after_fee(Some(0));
        assert_eq!(sends, 1);
        assert_maker_payment_adopted(&result);
    }

    /// A swap that runs is not touched by the readiness check (maintainer decision of 2026-12-17 under CRD ch.51
    /// R100): while the chain time of its coin cannot be read, its maker payment is sent as before.
    #[test]
    fn a_running_swap_sends_its_maker_payment_while_the_chain_time_cannot_be_read() {
        use coins::swap_evidence::{not_ready_text, NotReadyKind};
        let unreadable = || -> Result<(), String> { Err(not_ready_text("COIN", NotReadyKind::ChainTimeUnreadable)) };
        TestCoin::swap_evidence_ready.mock_safe(move |_| MockResult::Return(Box::pin(async move { unreadable() })));
        TestCoin::swap_evidence_ready_for_pause
            .mock_safe(move |_| MockResult::Return(Box::pin(async move { unreadable() })));
        let (sends, _, result) = run_maker_payment_step_after_fee(Some(0));
        assert_eq!(sends, 1);
        assert_maker_payment_adopted(&result);
    }

    /// A payment of the swap that is on chain is adopted whatever the time: the search comes first, and both
    /// bounds of a new send are far in the past here.
    #[test]
    fn maker_payment_on_chain_is_adopted_past_both_bounds_of_a_new_send() {
        SENDS.with(|c| c.set(0));
        let swap = maker_swap_for_payment_stage();
        let now = now_ms() / 1000;
        assert!(
            swap.maker_payment_send_deadline() < now,
            "the send deadline has not passed"
        );
        let validated_at = swap.taker_fee_validated_at().expect("the saved log holds the event");
        assert!(
            taker_wait_for_maker_payment_passed(now, validated_at),
            "the taker's wait has not passed"
        );
        TestCoin::htlc_key_is_random_per_swap.mock_safe(|_| MockResult::Return(false));
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(Some(eth_tx_for_test().into()))))
        });
        TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let result = block_on(swap.maker_payment()).unwrap();
        assert_maker_payment_adopted(&result);
        assert_eq!(SENDS.with(|c| c.get()), 0, "a found payment was sent again");
    }

    /// A restored swap takes the time from its saved `TakerFeeValidated` event, a running swap takes the time at
    /// which it applies that event, and a swap whose log does not hold the event has no such time.
    #[test]
    fn the_time_of_the_validated_taker_fee_comes_from_the_saved_event_or_the_running_swap() {
        let restored = maker_swap_for_payment_stage();
        assert_eq!(restored.taker_fee_validated_at(), Some(SAVED_FEE_VALIDATED_AT));

        // A log that ends before the taker fee was validated.
        let mut saved: MakerSavedSwap = json::from_str(MAKER_SAVED_PAYMENT_ERRORED_BUT_SENT).unwrap();
        saved.events.truncate(2);
        assert!(matches!(saved.events[1].event, MakerSwapEvent::Negotiated { .. }));
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);
        let (running, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            MmCoinEnum::Test(TestCoin::default()),
            MmCoinEnum::Test(TestCoin::default()),
            crate::mm2::lp_swap::recorded_by_maker(saved, &ctx),
        )
        .unwrap();
        assert_eq!(running.taker_fee_validated_at(), None);

        // The swap goes on in this process and validates the taker fee now.
        let before = now_ms() / 1000;
        running.apply_event(MakerSwapEvent::TakerFeeValidated(TransactionIdentifier {
            tx_hex: Vec::new().into(),
            tx_hash: Vec::new().into(),
            chain_refund: None,
        }));
        let validated_at = running.taker_fee_validated_at().expect("the event was applied");
        assert!(
            (before..=now_ms() / 1000).contains(&validated_at),
            "the time of the validated fee is not the time the event was applied at"
        );
    }

    /// A restored swap whose taker fee was validated more than 600 s before the restart sends no payment, although
    /// its send deadline has not passed: the time of the saved event decides.
    #[test]
    fn a_restored_maker_swap_past_the_taker_wait_fails_without_sending() {
        SENDS.with(|c| c.set(0));
        let swap = maker_swap_for_payment_stage();
        // Inside the send deadline; the time of the validated fee stays the one of the saved event.
        swap.w().data.started_at = now_ms() / 1000;
        TestCoin::htlc_key_is_random_per_swap.mock_safe(|_| MockResult::Return(false));
        TestCoin::check_if_my_payment_sent
            .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(None))));
        TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let result = block_on(swap.maker_payment()).unwrap();
        assert_eq!(SENDS.with(|c| c.get()), 0);
        let text = maker_payment_failed_text(&result);
        assert!(
            text.contains(&format!(
                " > {}); the maker payment is not sent",
                SAVED_FEE_VALIDATED_AT + 600
            )),
            "the payment-failed text does not give the end of the taker's wait of the saved event"
        );
    }

    // ---- The re-broadcast of the transaction a failed send kept, and the ends of the wait ----

    const NOT_ANSWERED: Option<FailedBroadcastKind> = Some(FailedBroadcastKind::NotEveryNodeAnswered);
    const REFUSED_BY_ALL: Option<FailedBroadcastKind> = Some(FailedBroadcastKind::EveryNodeRefused);

    /// Asserts that the step ended with `MakerPaymentSent` of the transaction the failed send kept.
    fn assert_kept_maker_payment_sent(result: &(Option<MakerSwapCommand>, Vec<MakerSwapEvent>)) {
        assert!(matches!(result.0, Some(MakerSwapCommand::WaitForTakerPayment)));
        let kept: coins::TransactionEnum = eth_tx_for_test().into();
        match &result.1[..] {
            [MakerSwapEvent::MakerPaymentSent(ident)] => {
                assert_eq!(ident.tx_hash, kept.tx_hash());
                assert_eq!(ident.tx_hex, kept.tx_hex().into());
            },
            _ => panic!("the step did not end with the payment-sent event alone"),
        }
    }

    /// A re-broadcast that a node took: the stage goes on as after a successful send, with the kept transaction.
    /// The transaction is broadcast again for a send whose error names no kind too.
    #[test]
    fn maker_payment_failed_send_taken_at_a_rebroadcast_counts_as_sent() {
        for kind in [NOT_ANSWERED, None, Some(FailedBroadcastKind::NodeAlreadyHasIt)] {
            let case = FailedSend {
                kind,
                read_then: Read::NonceUnused,
                rebroadcast: Some(&[PaymentRebroadcast::Held]),
                ..FAILED_SEND
            };
            let run = run_failed_maker_payment_send(case, &[]);
            assert_eq!((run.sends, run.reads, run.rebroadcasts), (1, 1, 1));
            assert_kept_maker_payment_sent(&run.result);
        }

        // A re-broadcast that no node took leaves the wait going; a later one is taken.
        let case = FailedSend {
            kind: NOT_ANSWERED,
            read_then: Read::NonceUnused,
            rebroadcast: Some(&[
                PaymentRebroadcast::Open,
                PaymentRebroadcast::Refused,
                PaymentRebroadcast::Open,
                PaymentRebroadcast::Held,
            ]),
            ..FAILED_SEND
        };
        let run = run_failed_maker_payment_send(case, &[]);
        assert_eq!((run.sends, run.reads, run.rebroadcasts), (1, 4, 4));
        assert_kept_maker_payment_sent(&run.result);
    }

    /// No other answer of the read is followed by a re-broadcast.
    #[test]
    fn maker_payment_failed_send_is_broadcast_again_only_for_an_unused_nonce() {
        let case = FailedSend {
            kind: NOT_ANSWERED,
            rebroadcast: Some(&[PaymentRebroadcast::Held]),
            ..FAILED_SEND
        };
        let script = [Read::Fails, Read::NotSent, Read::Fails, Read::Found];
        let run = run_failed_maker_payment_send(case, &script);
        assert_eq!((run.sends, run.reads, run.rebroadcasts), (1, 4, 0));
        assert_maker_payment_adopted(&run.result);

        let run = run_failed_maker_payment_send(case, &[Read::NotSent, Read::NotSent]);
        assert_eq!((run.sends, run.reads, run.rebroadcasts), (1, 2, 0));
        assert_maker_payment_failed_with_the_send_error(&run.result);
    }

    /// A send that every asked node refused: the answer of an unused nonce reads as "not sent", so two of them in
    /// a row end the step with the send's error, and the transaction is not broadcast again.
    #[test]
    fn maker_payment_send_refused_by_every_node_ends_as_not_sent_without_a_rebroadcast() {
        let case = FailedSend {
            kind: REFUSED_BY_ALL,
            read_then: Read::NonceUnused,
            rebroadcast: Some(&[PaymentRebroadcast::Held]),
            ..FAILED_SEND
        };
        let run = run_failed_maker_payment_send(case, &[]);
        assert_eq!((run.sends, run.reads, run.rebroadcasts), (1, 2, 0));
        assert_maker_payment_failed_with_the_send_error(&run.result);

        // Another answer between the two starts them again; a payment the read finds is still adopted.
        let run = run_failed_maker_payment_send(case, &[Read::NonceUnused, Read::Fails]);
        assert_eq!((run.sends, run.reads, run.rebroadcasts), (1, 4, 0));
        assert_maker_payment_failed_with_the_send_error(&run.result);

        let run = run_failed_maker_payment_send(case, &[Read::NonceUnused, Read::Found]);
        assert_eq!((run.sends, run.reads, run.rebroadcasts), (1, 2, 0));
        assert_maker_payment_adopted(&run.result);
    }

    /// Once the taker's wait has passed, nothing is broadcast again, and the wait ends when the read answered the
    /// unused nonce five times in a row: the text names the kind of the send failure and the manual recovery, and
    /// carries no text of a node.
    #[test]
    fn maker_wait_after_a_failed_send_ends_after_five_asks_past_the_taker_wait() {
        assert_eq!(NO_NODE_TOOK_IT_ASKS, 5);
        for kind in [NOT_ANSWERED, None] {
            let case = FailedSend {
                kind,
                fee_validated_secs_ago: 700,
                read_then: Read::NonceUnused,
                rebroadcast: Some(&[PaymentRebroadcast::Held]),
                ..FAILED_SEND
            };
            let (reads, rebroadcasts, result) = run_wait_after_failed_maker_payment_send(case, &[]);
            assert_eq!((reads, rebroadcasts), (5, 0));
            let text = result.expect_err("the wait ended with a payment");
            assert_eq!(text, no_node_took_it_text("ticker", kind));
            assert!(
                text.contains("recover_funds_of_swap") && text.contains("nothing more is sent"),
                "the text does not name the manual recovery or does not say that nothing more is sent"
            );
            assert!(
                !text.contains(MARKED_ERROR_NODE) && !text.contains(SEND_ERROR),
                "the text carries a text of a node or of the send's error"
            );
        }
    }

    /// Any other answer of the read starts the five asks again.
    #[test]
    fn maker_wait_after_a_failed_send_starts_its_asks_again_after_another_answer() {
        let case = FailedSend {
            kind: NOT_ANSWERED,
            fee_validated_secs_ago: 700,
            read_then: Read::NonceUnused,
            rebroadcast: Some(&[PaymentRebroadcast::Held]),
            ..FAILED_SEND
        };
        let unused = Read::NonceUnused;
        for other in [Read::Fails, Read::NotSent] {
            let script = [unused, unused, unused, unused, other];
            let (reads, rebroadcasts, result) = run_wait_after_failed_maker_payment_send(case, &script);
            assert_eq!((reads, rebroadcasts), (10, 0));
            assert_eq!(result.unwrap_err(), no_node_took_it_text("ticker", NOT_ANSWERED));
        }
        // A payment the read finds before the fifth ask is adopted.
        let script = [unused, unused, unused, unused, Read::Found];
        let (reads, rebroadcasts, result) = run_wait_after_failed_maker_payment_send(case, &script);
        assert_eq!((reads, rebroadcasts), (5, 0));
        assert!(result.is_ok(), "a found payment was not adopted");
    }

    /// The whole step: the taker's wait passes while the maker waits after its failed send. Until then the
    /// transaction is broadcast again at each ask; after it the step ends with the payment-failed event and
    /// `Finish` once five asks in a row found it held by no node.
    #[test]
    fn maker_payment_failed_send_ends_the_step_once_the_taker_wait_has_passed() {
        let case = FailedSend {
            kind: NOT_ANSWERED,
            // The taker's wait ends three seconds after the step starts.
            fee_validated_secs_ago: 597,
            read_then: Read::NonceUnused,
            rebroadcast: Some(&[]),
            ..FAILED_SEND
        };
        let run = run_failed_maker_payment_send(case, &[]);
        assert_eq!(run.sends, 1);
        assert!(
            run.rebroadcasts > 0,
            "nothing was broadcast again within the taker's wait"
        );
        // Each ask within the bound broadcast again; five asks after it ended the wait. One ask may have started
        // within the bound and ended after it: it neither broadcast nor counted.
        let asks_after_the_bound = run.reads - run.rebroadcasts;
        assert!(
            (5..=6).contains(&asks_after_the_bound),
            "the wait did not end after five asks past the taker's wait"
        );
        let text = maker_payment_failed_text(&run.result);
        assert!(
            text.contains(&no_node_took_it_text("ticker", NOT_ANSWERED)),
            "the payment-failed text is not the one of a wait that no node ended"
        );
    }

    /// CRD ch.39 §39.11.5A, maker: only a kick-start whose next step is the payment step marks the swap; a
    /// kick-start at an earlier step and a swap merely loaded from its saved log do not.
    #[test]
    fn only_a_kick_start_at_the_maker_payment_step_marks_the_swap_resumed_there() {
        let event = MakerSavedEvent {
            timestamp: 0,
            event: MakerSwapEvent::TakerFeeValidated(TransactionIdentifier {
                tx_hex: Vec::new().into(),
                tx_hash: Vec::new().into(),
                chain_refund: None,
            }),
        };
        let command = event.get_command().unwrap();
        assert!(matches!(command, MakerSwapCommand::SendPayment));

        let swap = maker_swap_for_payment_stage();
        assert!(!swap.resumed_at_payment_step.load(Ordering::Relaxed));
        swap.note_kick_start_command(&MakerSwapCommand::Negotiate);
        assert!(!swap.resumed_at_payment_step.load(Ordering::Relaxed));
        swap.note_kick_start_command(&command);
        assert!(swap.resumed_at_payment_step.load(Ordering::Relaxed));
    }

    /// T39.11.r (CRD ch.39 R39.11.27), maker: a swap started in this process with no payment event sends a
    /// shielded coin's payment without the already-sent query.
    #[test]
    fn fresh_maker_swap_skips_the_already_sent_question_for_a_shielded_coin() {
        let (searches, sends, (command, events)) = run_maker_payment_step(true, true, false);
        assert_eq!(searches, 0, "the already-sent search must not run");
        assert_eq!(sends, 1);
        assert!(matches!(command, Some(MakerSwapCommand::WaitForTakerPayment)));
        assert!(matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentSent(_)]));
    }

    /// T39.11.r, maker: the skip does not lift the step's deadline: past it, nothing is sent.
    #[test]
    fn fresh_maker_swap_past_the_send_deadline_still_fails_without_sending() {
        SEARCHES.with(|c| c.set(0));
        SENDS.with(|c| c.set(0));
        let maker_swap = maker_swap_for_payment_stage();
        assert!(maker_swap.r().data.started_at + maker_swap.r().data.lock_duration / 3 < now_ms() / 1000);
        maker_swap.started_in_this_process.store(true, Ordering::Relaxed);
        TestCoin::htlc_key_is_random_per_swap.mock_safe(|_| MockResult::Return(true));
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            SEARCHES.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::ok(None)))
        });
        TestCoin::send_maker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.with(|c| c.set(c.get() + 1));
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let (command, events) = block_on(maker_swap.maker_payment()).unwrap();

        assert!(matches!(command, Some(MakerSwapCommand::Finish)));
        match events.as_slice() {
            [MakerSwapEvent::MakerPaymentTransactionFailed(err)] => assert!(err.error.contains("Timeout")),
            other => panic!("expected MakerPaymentTransactionFailed, got {other:?}"),
        }
        assert_eq!(SEARCHES.with(|c| c.get()), 0);
        assert_eq!(SENDS.with(|c| c.get()), 0);
    }

    /// T39.11.r, maker: a swap restored from its saved log (kick-started) always asks, shielded coin or not.
    #[test]
    fn restored_maker_swap_asks_the_already_sent_question_for_a_shielded_coin() {
        let (searches, sends, (command, _)) = run_maker_payment_step(false, true, false);
        assert_eq!(searches, 1, "a restored swap must ask");
        assert_eq!(sends, 1);
        assert!(matches!(command, Some(MakerSwapCommand::WaitForTakerPayment)));
    }

    /// T39.11.r, maker: a log that already holds the payment event asks, even in a swap this process started.
    #[test]
    fn maker_swap_with_a_payment_event_asks_the_already_sent_question() {
        let (searches, _, _) = run_maker_payment_step(true, true, true);
        assert_eq!(searches, 1);
    }

    /// CRD ch.39 R39.11.27 with ch.51 R100 and ch.21 §21.11D, maker: a coin whose payment id is new for each swap (a
    /// TRON coin) sends the payment of a swap started in this process without the already-sent read, so nothing is
    /// asked of a node before the first send.
    #[test]
    fn fresh_maker_swap_skips_the_already_sent_question_for_a_payment_id_new_per_swap() {
        TestCoin::payment_id_is_new_per_swap.mock_safe(|_| MockResult::Return(true));
        let (searches, sends, (command, events)) = run_maker_payment_step(true, false, false);
        assert_eq!(searches, 0, "the already-sent read must not run");
        assert_eq!(sends, 1);
        assert!(matches!(command, Some(MakerSwapCommand::WaitForTakerPayment)));
        assert!(matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentSent(_)]));
    }

    /// The same coin asks the already-sent read in a swap restored from its saved log, and in a swap whose log holds
    /// the payment event: the coin's read then answers under its own rules.
    #[test]
    fn maker_swap_restored_or_with_a_payment_event_asks_for_a_payment_id_new_per_swap() {
        TestCoin::payment_id_is_new_per_swap.mock_safe(|_| MockResult::Return(true));
        let (searches, sends, _) = run_maker_payment_step(false, false, false);
        assert_eq!((searches, sends), (1, 1), "a restored swap must ask");
        let (searches, _, _) = run_maker_payment_step(true, false, true);
        assert_eq!(searches, 1, "a swap with a payment event must ask");
    }

    /// T39.11.r, maker: a transparent coin asks in a fresh swap and in a restored one.
    #[test]
    fn maker_swap_asks_the_already_sent_question_for_a_transparent_coin() {
        for fresh in [true, false] {
            let (searches, sends, _) = run_maker_payment_step(fresh, false, false);
            assert_eq!((searches, sends), (1, 1), "fresh: {fresh}");
        }
    }

    /// A real Tendermint platform coin or token on `ticker`, registered in `ctx` next to the other coins. Tendermint
    /// swaps are postponed for this beta (`coins::TENDERMINT_SWAPS_AVAILABLE`), so every such coin reports
    /// `wallet_only` true; the node it points at refuses connections.
    fn register_tendermint_for_recovery_test(ctx: &MmArc, ticker: &str) -> MmCoinEnum {
        use coins::tendermint::{tendermint_coin_from_conf_and_request, TendermintToken};
        use coins::CoinsContext;

        let platform_conf = json::json!({
            "coin": "IRIS", "avg_blocktime": 5, "mm2": 1,
            "protocol": { "type": "TENDERMINT", "protocol_data": {
                "denom": "uiris", "decimals": 6, "account_prefix": "iaa", "chain_id": "irishub-1" } },
        });
        let node = json::from_value(json::json!({ "url": "http://127.0.0.1:1" })).unwrap();
        let platform = block_on(tendermint_coin_from_conf_and_request(
            ctx,
            "IRIS".to_owned(),
            &platform_conf,
            vec![node],
            &*ctx.secp256k1_key_pair().private().secret,
            false,
        ))
        .unwrap_or_else(|e| panic!("cannot build the Tendermint platform: {e}"));
        let coin: MmCoinEnum = match ticker {
            "IRIS" => platform.into(),
            token => TendermintToken::from_protocol(token.to_owned(), platform, 6, "unyan")
                .unwrap_or_else(|e| panic!("cannot build the Tendermint token: {e}"))
                .into(),
        };
        assert!(coin.wallet_only(ctx), "{ticker} must be wallet-only for this test");
        block_on(CoinsContext::from_ctx(ctx).unwrap().add_coin(coin.clone())).unwrap();
        coin
    }

    /// A swap resumed from its record is not refused because its coins hold no key on this node that signs their
    /// swap transactions: its claims and refunds are how it finishes. The unfinished record loads with its next step,
    /// and the recovery of a finished one sends the refund.
    #[test]
    fn a_saved_swap_of_coins_without_a_local_swap_key_resumes_and_recovers() {
        TestCoin::no_local_swap_key.mock_safe(|_| MockResult::Return(true));
        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(Some(eth_tx_for_test().into()))))
        });
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        let coin = MmCoinEnum::Test(TestCoin::default());
        assert!(coin.no_local_swap_key());
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        let mut unfinished: MakerSavedSwap = json::from_str(MAKER_SAVED_PAYMENT_ERRORED_BUT_SENT).unwrap();
        unfinished.events.truncate(2);
        let (_, command) = MakerSwap::load_from_saved(
            ctx.clone(),
            coin.clone(),
            coin.clone(),
            crate::mm2::lp_swap::recorded_by_maker(unfinished, &ctx),
        )
        .unwrap();
        assert!(command.is_some(), "the swap resumes at its next step");

        let finished: MakerSavedSwap = json::from_str(MAKER_SAVED_PAYMENT_ERRORED_BUT_SENT).unwrap();
        let (swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            coin.clone(),
            coin,
            crate::mm2::lp_swap::recorded_by_maker(finished, &ctx),
        )
        .unwrap();
        let recovered = block_on(swap.recover_funds()).unwrap();
        assert_eq!(recovered.action, RecoveredSwapAction::RefundedMyPayment);
    }

    /// Funds-safety pin for the Tendermint beta switch: a coin forced wallet-only must not stand in the way of
    /// recovering a saved swap. This drives the real `recover_funds_of_swap` core (`SavedSwap::recover_funds`:
    /// coin lookup by ticker, `MakerSwap::load_from_saved`, `MakerSwap::recover_funds`) with a real Tendermint
    /// platform coin as the taker coin of a saved maker swap. The refund on the other (test) coin completes.
    #[test]
    fn recovering_a_saved_swap_is_not_blocked_by_a_wallet_only_tendermint_coin() {
        use coins::CoinsContext;

        let maker_saved_json =
            MAKER_SAVED_PAYMENT_ERRORED_BUT_SENT.replace(r#""taker_coin":"ETH""#, r#""taker_coin":"IRIS""#);
        let maker_saved_swap: MakerSavedSwap = json::from_str(&maker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(Some(eth_tx_for_test().into()))))
        });
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));

        block_on(
            CoinsContext::from_ctx(&ctx)
                .unwrap()
                .add_coin(MmCoinEnum::Test(TestCoin::new("KMD"))),
        )
        .unwrap();
        register_tendermint_for_recovery_test(&ctx, "IRIS");

        let recovered = block_on(
            SavedSwap::Maker(crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx)).recover_funds(ctx),
        )
        .unwrap_or_else(|e| panic!("recovery must not be refused: {e}"));
        assert_eq!(recovered.action, RecoveredSwapAction::RefundedMyPayment);
        assert_eq!(recovered.coin, "KMD");
    }

    /// The same funds-safety pin with the wallet-only Tendermint token on the leg that recovery has to act on:
    /// the saved maker swap's own payment is on the token, so `recover_funds` goes on to ask the token coin whether
    /// that payment was spent. The (refused) node makes that call fail; what is asserted is that the failure is the
    /// coin's, from the step after the lookup, not a wallet-only refusal before it.
    #[test]
    fn recovery_reaches_the_coin_operations_of_a_wallet_only_tendermint_token() {
        use coins::CoinsContext;

        let maker_saved_json = MAKER_SAVED_PAYMENT_ERRORED_BUT_SENT
            .replace(r#""maker_coin":"KMD""#, r#""maker_coin":"IRIS-NYAN""#)
            .replace(
                r#"{"event":{"data":{"error":"lp_swap:1888] eth:654] RPC error: Error { code: ServerError(-32010), message: \"Transaction with the same hash was already imported.\", data: None }"},"type":"MakerPaymentTransactionFailed"},"timestamp":1563744118577}"#,
                r#"{"event":{"data":{"tx_hash":"a59203eb2328827de00bed699a29389792906e4f39fdea145eb40dc6b3821bd6","tx_hex":"00"},"type":"MakerPaymentSent"},"timestamp":1563744118577}"#,
            );
        assert!(maker_saved_json.contains(r#""type":"MakerPaymentSent""#));
        let maker_saved_swap: MakerSavedSwap = json::from_str(&maker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        block_on(
            CoinsContext::from_ctx(&ctx)
                .unwrap()
                .add_coin(MmCoinEnum::Test(TestCoin::new("ETH"))),
        )
        .unwrap();
        register_tendermint_for_recovery_test(&ctx, "IRIS-NYAN");

        let err = block_on(
            SavedSwap::Maker(crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx)).recover_funds(ctx),
        )
        .unwrap_err();
        assert!(err.contains("when trying to find maker payment spend"), "{err}");
        assert!(!err.to_lowercase().contains("wallet"), "{err}");
    }

    const SAVED_WITH_MAKER_COIN_HTLC_PUB: &str = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","TakerPaymentValidateFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentRefunded","MakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker_amount":"3.54932734","maker_coin":"KMD","maker_coin_htlc_pubkey":"02ccd091588f2acb3b5320dc53950f7b00fff8dfae39286d745e96bed48f49c580","maker_coin_start_block":1452970,"maker_payment_confirmations":1,"maker_payment_lock":1563759539,"my_persistent_pub":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret":"0000000000000000000000000000000000000000000000000000000000000000","started_at":1563743939,"taker":"101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9","taker_amount":"0.02004833998671660000000000","taker_coin":"ETH","taker_coin_start_block":8196380,"taker_payment_confirmations":1,"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"},"type":"Started"},"timestamp":1563743939211},{"event":{"data":{"taker_payment_locktime":1563751737,"taker_pubkey":"03101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9"},"type":"Negotiated"},"timestamp":1563743979835},{"event":{"data":{"tx_hash":"a59203eb2328827de00bed699a29389792906e4f39fdea145eb40dc6b3821bd6","tx_hex":"f8690284ee6b280082520894d8997941dd1346e9231118d5685d866294f59e5b865af3107a4000801ca0743d2b7c9fad65805d882179062012261be328d7628ae12ee08eff8d7657d993a07eecbd051f49d35279416778faa4664962726d516ce65e18755c9b9406a9c2fd"},"type":"TakerFeeValidated"},"timestamp":1563744052878},{"event":{"data":{"error":"lp_swap:1888] eth:654] RPC error: Error { code: ServerError(-32010), message: \"Transaction with the same hash was already imported.\", data: None }"},"type":"MakerPaymentTransactionFailed"},"timestamp":1563744118577},{"event":{"type":"Finished"},"timestamp":1563763243350}],"success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"}"#;

    fn maker_swap_with_saved_htlc_key() -> (MakerSwap, KeyPair, KeyPair) {
        let maker_saved_swap: MakerSavedSwap = json::from_str(SAVED_WITH_MAKER_COIN_HTLC_PUB).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);
        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(Some(eth_tx_for_test().into()))))
        });
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();
        // The swap's per-swap key is a key pair: the saved public key is that pair's public key (R39.5.4).
        let per_swap_key_pair = KeyPair::random_compressed();
        maker_swap.w().my_maker_coin_htlc_keypair = per_swap_key_pair;
        maker_swap.w().my_maker_coin_htlc_pub = H264::from(&**per_swap_key_pair.public());
        (maker_swap, key_pair, per_swap_key_pair)
    }

    /// CRD ch.39 R39.5.4, maker side: the maker payment was built with the persistent key, so the saved
    /// per-swap key does not rebuild its script and the persistent key does. The spend search is given the
    /// persistent key, the refund is signed with it, and the result says "persistent key".
    #[test]
    fn test_recover_funds_maker_swap_falls_back_to_the_persistent_key() {
        let (maker_swap, key_pair, per_swap_key_pair) = maker_swap_with_saved_htlc_key();
        let persistent_pub = key_pair.public().to_vec();
        static PERSISTENT_PUB: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        *PERSISTENT_PUB.lock().unwrap() = persistent_pub.clone();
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
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, privkey, _| {
            *REFUND_PRIVKEY.lock().unwrap() = privkey.to_vec();
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let actual = block_on(maker_swap.recover_funds()).unwrap();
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

    /// R39.5.4, maker side: the swap's per-swap key matches first and is the one the search and the refund use;
    /// a payment found refunded says so and names the key.
    #[test]
    fn test_recover_funds_maker_swap_uses_the_per_swap_key_when_it_matches() {
        let (maker_swap, _, per_swap_key_pair) = maker_swap_with_saved_htlc_key();
        static SPEND_SEARCH_MY_PUB: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, my_pub, _, _, _, _, _| {
            *SPEND_SEARCH_MY_PUB.lock().unwrap() = my_pub.to_vec();
            MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
        });
        static REFUND_PRIVKEY: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, privkey, _| {
            *REFUND_PRIVKEY.lock().unwrap() = privkey.to_vec();
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let actual = block_on(maker_swap.recover_funds()).unwrap();
        assert_eq!(actual.action, RecoveredSwapAction::RefundedMyPayment);
        assert_eq!(
            *SPEND_SEARCH_MY_PUB.lock().unwrap(),
            per_swap_key_pair.public().to_vec()
        );
        assert_eq!(
            *REFUND_PRIVKEY.lock().unwrap(),
            per_swap_key_pair.private().secret.to_vec()
        );
    }

    /// R39.5.4, maker side: a payment that pays neither rebuilt script is the hard stop and says both keys
    /// were tried.
    #[test]
    fn test_recover_funds_maker_swap_foreign_payment_is_a_hard_stop_naming_both_keys() {
        let (maker_swap, _, _) = maker_swap_with_saved_htlc_key();
        TestCoin::check_payment_pays_htlc.mock_safe(|_, _, _, _, _, _| {
            MockResult::Return(Box::pin(futures::future::ready(Ok(
                HtlcPaymentCheck::PaysAnotherScript {
                    payment_id: "75566e4d322874d79db2661d334fa404e449df15723b482957815fef203cf1e2".to_owned(),
                },
            ))))
        });
        let err = block_on(maker_swap.recover_funds()).unwrap_err();
        assert!(
            err.contains("75566e4d322874d79db2661d334fa404e449df15723b482957815fef203cf1e2"),
            "{err}"
        );
        assert!(
            err.contains("both the swap's per-swap key and the persistent key were tried"),
            "{err}"
        );
    }

    /// The refund key, spend key, lock time and secret hash of the real ARRR payment of a September swap (public
    /// chain data, the fixture of `z_tx_read`'s tests), and the check a shielded coin makes of it: output 0 must pay
    /// the P2SH of the HTLC script rebuilt from the keys it is given.
    const SEPTEMBER_PAYMENT_HEX: &str =
        include_str!("../../../coins/z_coin/test-fixtures/arrr-htlc-payment-50408ff4.hex");
    const SEPTEMBER_TIME_LOCK: u64 = 1_790_763_971;
    const SEPTEMBER_REFUND_KEY: &str = "032d28070ec423fa8af21fb45d95c695c35591fa1639ce8ac4a4959fdc466377fa";
    const SEPTEMBER_SPEND_KEY: &str = "028a603ba6b638e4d4b39c3ee73db8e10bef607b81605d2cc772608439173f6656";
    const SEPTEMBER_SECRET_HASH: &str = "3b2403de80c871ca25719119e9a84a3ba96c3a68";

    fn september_payment_pays_htlc(
        time_lock: u32,
        first: &[u8],
        second: &[u8],
        secret_hash: &[u8],
    ) -> Result<HtlcPaymentCheck, String> {
        use coins::utxo::utxo_common::payment_script;
        use coins::utxo::UtxoTx;
        use kdf_crypto::dhash160;
        use script::Builder;

        let tx: UtxoTx = SEPTEMBER_PAYMENT_HEX.trim().into();
        let (first, second) = (
            keys::Public::from_slice(first).map_err(|e| e.to_string())?,
            keys::Public::from_slice(second).map_err(|e| e.to_string())?,
        );
        let script = payment_script(time_lock, secret_hash, &first, &second);
        let expected = Builder::build_p2sh(&dhash160(&script).into()).to_bytes();
        Ok(if tx.outputs[0].script_pubkey == expected {
            HtlcPaymentCheck::Pays
        } else {
            HtlcPaymentCheck::PaysAnotherScript {
                payment_id: "50408ff4".to_owned(),
            }
        })
    }

    /// A maker swap whose maker payment is the real September payment: the swap's lock time, secret hash and the
    /// counterparty's key are those of its script, and its saved HTLC public key is the payment's refund key.
    /// The private key saved with the swap is the pair of `per_swap_key_pair`, which is a different key.
    fn maker_swap_of_the_september_payment() -> (MakerSwap, KeyPair, KeyPair) {
        let (maker_swap, key_pair, other_key_pair) = maker_swap_with_saved_htlc_key();
        {
            let mut w = maker_swap.w();
            w.my_maker_coin_htlc_pub = H264::from(hex::decode(SEPTEMBER_REFUND_KEY).unwrap().as_slice());
            w.other_maker_coin_htlc_pub = H264::from(hex::decode(SEPTEMBER_SPEND_KEY).unwrap().as_slice());
            w.data.maker_payment_lock = SEPTEMBER_TIME_LOCK;
            w.data.secret_hash = Some(hex::decode(SEPTEMBER_SECRET_HASH).unwrap().into());
            w.maker_payment = Some(TransactionIdentifier {
                tx_hex: hex::decode(SEPTEMBER_PAYMENT_HEX.trim()).unwrap().into(),
                tx_hash: vec![0u8; 32].into(),
                chain_refund: None,
            });
        }
        TestCoin::check_payment_pays_htlc.mock_safe(|_, time_lock, first, second, secret_hash, _| {
            MockResult::Return(Box::pin(futures::future::ready(september_payment_pays_htlc(
                time_lock,
                first,
                second,
                secret_hash,
            ))))
        });
        (maker_swap, key_pair, other_key_pair)
    }

    /// CRD ch.39 R39.5.4, T39.5.4 (amendment 2026-10-28), the real payment: the swap's saved HTLC public key is the
    /// payment's refund key `032d2807...`, but the private key saved with it is another key, and the persistent key
    /// is neither. The payment is matched by the public key, there is no private key for it, so recovery stops with
    /// the error naming the public key, and neither the spend search nor the refund runs.
    #[test]
    fn test_recover_funds_maker_swap_real_payment_without_the_private_key_of_its_public_key_stops_naming_it() {
        let (maker_swap, key_pair, saved_private_key_pair) = maker_swap_of_the_september_payment();
        assert_ne!(hex::decode(SEPTEMBER_REFUND_KEY).unwrap(), key_pair.public().to_vec());
        assert_ne!(
            hex::decode(SEPTEMBER_REFUND_KEY).unwrap(),
            saved_private_key_pair.public().to_vec()
        );
        // The test helper is the real check: the refund key pays the payment's script, another key does not.
        assert_eq!(
            september_payment_pays_htlc(
                SEPTEMBER_TIME_LOCK as u32,
                &hex::decode(SEPTEMBER_REFUND_KEY).unwrap(),
                &hex::decode(SEPTEMBER_SPEND_KEY).unwrap(),
                &hex::decode(SEPTEMBER_SECRET_HASH).unwrap(),
            ),
            Ok(HtlcPaymentCheck::Pays)
        );
        assert!(matches!(
            september_payment_pays_htlc(
                SEPTEMBER_TIME_LOCK as u32,
                key_pair.public(),
                &hex::decode(SEPTEMBER_SPEND_KEY).unwrap(),
                &hex::decode(SEPTEMBER_SECRET_HASH).unwrap(),
            ),
            Ok(HtlcPaymentCheck::PaysAnotherScript { .. })
        ));

        static SEARCHED: AtomicBool = AtomicBool::new(false);
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            SEARCHED.store(true, Ordering::Relaxed);
            MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
        });
        static REFUND_CALLED: AtomicBool = AtomicBool::new(false);
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            REFUND_CALLED.store(true, Ordering::Relaxed);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let err = block_on(maker_swap.recover_funds()).unwrap_err();
        assert!(
            err.contains(&format!(
                "No private key is held for the HTLC public key {SEPTEMBER_REFUND_KEY}, which the ticker payment pays"
            )),
            "{err}"
        );
        assert!(err.contains("recovery stops before anything is built"), "{err}");
        assert!(!err.contains("Invalid address"), "{err}");
        assert!(!SEARCHED.load(Ordering::Relaxed));
        assert!(!REFUND_CALLED.load(Ordering::Relaxed));
    }

    /// R39.5.4, the unsignable key does not hide the persistent key: when the payment pays the persistent key and
    /// not the saved public key (whose private key is not held), recovery goes on with the persistent key pair.
    #[test]
    fn test_recover_funds_maker_swap_unsignable_saved_key_does_not_stop_a_payment_of_the_persistent_key() {
        let (maker_swap, key_pair, _) = maker_swap_with_saved_htlc_key();
        // The saved public key is a key nobody holds the private key of.
        maker_swap.w().my_maker_coin_htlc_pub = H264::from(KeyPair::random_compressed().public().to_vec().as_slice());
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
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        static REFUND_PRIVKEY: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, privkey, _| {
            *REFUND_PRIVKEY.lock().unwrap() = privkey.to_vec();
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let actual = block_on(maker_swap.recover_funds()).unwrap();
        assert_eq!(actual.action, RecoveredSwapAction::RefundedMyPayment);
        assert_eq!(*REFUND_PRIVKEY.lock().unwrap(), key_pair.private().secret.to_vec());
    }

    /// R39.5.4, a saved private key that does not belong to the saved public key, where the saved public key is the
    /// persistent one: the payment is paid by the persistent key and the refund is signed with the persistent key
    /// pair, not with the saved private key. The key that matched is reported as the persistent key.
    #[test]
    fn test_recover_funds_maker_swap_saved_private_key_of_the_persistent_pubkey_falls_back_to_the_persistent_pair() {
        let (maker_swap, key_pair, saved_private_key_pair) = maker_swap_with_saved_htlc_key();
        // The swap negotiated with the persistent public key, but carries another key's private half.
        maker_swap.w().my_maker_coin_htlc_pub = H264::from(&**key_pair.public());
        assert_ne!(key_pair.public(), saved_private_key_pair.public());
        static PERSISTENT_PUB: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        *PERSISTENT_PUB.lock().unwrap() = key_pair.public().to_vec();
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
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Refunded(
                eth_tx_for_test().into(),
            ))))))
        });

        // The error of a stopped recovery names the key that matched, the persistent key, which signs.
        let err = block_on(maker_swap.recover_funds()).unwrap_err();
        assert!(err.contains("(matched the persistent key)"), "{err}");
        // The persistent public key is the only candidate: the saved pair was replaced, not tried first.
        assert_eq!(*CANDIDATES_TRIED.lock().unwrap(), vec![key_pair.public().to_vec()]);
        assert_eq!(*SPEND_SEARCH_MY_PUB.lock().unwrap(), key_pair.public().to_vec());

        // And the refund of the unspent payment is signed with the persistent private key.
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        static REFUND_PRIVKEY: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, privkey, _| {
            *REFUND_PRIVKEY.lock().unwrap() = privkey.to_vec();
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let actual = block_on(maker_swap.recover_funds()).unwrap();
        assert_eq!(actual.action, RecoveredSwapAction::RefundedMyPayment);
        assert_eq!(*REFUND_PRIVKEY.lock().unwrap(), key_pair.private().secret.to_vec());
        assert_ne!(
            *REFUND_PRIVKEY.lock().unwrap(),
            saved_private_key_pair.private().secret.to_vec(),
            "the refund is not signed with the saved private key"
        );
    }

    /// CRD ch.39 R39.5.5 (T39.5.5 bullet 1), maker side: a spend search that never completes ends the
    /// recovery with the error naming the stage and the coin, and what a shielded coin's HTLC detection
    /// read last. A search is not a spend, so the error does not claim a transaction may have been sent.
    #[test]
    fn test_recover_funds_maker_swap_names_the_search_stage_when_the_search_never_completes() {
        let (maker_swap, _, _) = maker_swap_with_saved_htlc_key();
        TestCoin::tx_enum_from_bytes.mock_safe(|_, _| MockResult::Return(Ok(eth_tx_for_test().into())));
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::pending())));
        TestCoin::htlc_detection_progress.mock_safe(|_, _, _, _, _| {
            MockResult::Return(Some("a, PubkeyHash form, history of RPexample blocks 5..=9".to_owned()))
        });

        let err = block_on(maker_swap.recover_funds_within(std::time::Duration::from_millis(300))).unwrap_err();
        assert!(err.contains("searching for a spend of the payment"), "{err}");
        assert!(err.contains("coin ticker"), "{err}");
        assert!(err.contains(&format!("{:02x}", eth_tx_for_test().tx_hash())), "{err}");
        assert!(
            err.contains("the HTLC detection was reading last: a, PubkeyHash form, history of RPexample blocks 5..=9"),
            "{err}"
        );
        assert!(!err.contains("may already have been broadcast"), "{err}");
    }

    /// R39.5.5 (T39.5.5 bullet 2), maker side: a refund that stalls names the refund stage and says the
    /// transaction may already have been broadcast.
    #[test]
    fn test_recover_funds_maker_swap_names_the_refund_stage_when_the_refund_stalls() {
        let (maker_swap, _, _) = maker_swap_with_saved_htlc_key();
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        TestCoin::send_maker_refunds_payment
            .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::empty())));

        let err = block_on(maker_swap.recover_funds_within(std::time::Duration::from_millis(300))).unwrap_err();
        assert!(err.contains("refunding this node's payment"), "{err}");
        assert!(err.contains("coin ticker"), "{err}");
        assert!(err.contains("may already have been broadcast"), "{err}");
    }

    /// R39.5.5 (T39.5.5 bullet 3), maker side: a recovery that completes within the bound returns what it
    /// returned before the bound existed.
    #[test]
    fn test_recover_funds_maker_swap_within_the_bound_returns_the_same_response() {
        let (maker_swap, _, _) = maker_swap_with_saved_htlc_key();
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let actual = block_on(maker_swap.recover_funds_within(std::time::Duration::from_secs(600))).unwrap();
        assert_eq!(actual, RecoveredSwap {
            action: RecoveredSwapAction::RefundedMyPayment,
            coin: "ticker".to_string(),
            transaction: eth_tx_for_test().into(),
        });
    }

    /// A context whose database directory is a new temporary one, for the recovery record of a test.
    fn record_ctx() -> (MmArc, std::path::PathBuf) {
        let dbdir = std::env::temp_dir().join(format!("kdf-recovery-record-{}", Uuid::new_v4()));
        let ctx = MmCtxBuilder::default()
            .with_conf(json!({ "dbdir": dbdir.to_string_lossy() }))
            .into_mm_arc();
        (ctx, dbdir)
    }

    /// One recorded attempt of `maker_swap`'s recovery within `bound` (CRD ch.51 R101): the answer, the entries of the
    /// record afterwards, and the uuid the record and its log lines are kept under.
    fn recorded_maker_attempt(
        maker_swap: &MakerSwap,
        record_ctx: &MmArc,
        bound: std::time::Duration,
    ) -> (Result<RecoveredSwap, String>, Vec<RecoveryEntry>, Uuid) {
        let uuid = Uuid::new_v4();
        let answer = block_on(recorded_attempt(
            record_ctx,
            uuid,
            RecoveryStages::for_legacy(Vec::new()),
            |stages| maker_swap.recover_funds_traced(bound, stages),
        ));
        let entries = block_on(load_attempts(record_ctx, &uuid)).unwrap();
        (answer, entries, uuid)
    }

    /// T44 item 11: the attempt logged the line of R101 once, and no other line of the record.
    fn assert_logged_once(uuid: &Uuid, entry: &RecoveryEntry) {
        assert_eq!(logged_lines_naming(uuid), vec![entry.recorded_line(uuid)]);
    }

    /// The swap's own payment is sent and unspent; its refund is next.
    fn maker_swap_before_its_refund() -> MakerSwap {
        let (maker_swap, _, _) = maker_swap_with_saved_htlc_key();
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        maker_swap
    }

    /// CRD ch.51 T44 items 1 and 11, maker: a refusal by the clock is `none`, with the stage the attempt was in and the
    /// answered text.
    #[test]
    fn test_recovery_record_maker_refusal_by_the_clock_is_none_with_its_stage() {
        let maker_swap = maker_swap_before_its_refund();
        maker_swap.w().data.maker_payment_lock = now_ms() / 1000;
        let (record_ctx, dbdir) = record_ctx();
        let (answer, entries, uuid) = recorded_maker_attempt(&maker_swap, &record_ctx, RECOVER_FUNDS_TOTAL_BOUND);
        let text = answer.unwrap_err();
        assert!(text.contains("Too early to refund"), "{text}");
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.stage, Some(RecoveryStage::SearchSpend));
        assert_eq!(entry.broadcast, RecoveryBroadcast::None);
        assert_eq!(entry.error.as_deref(), Some(text.as_str()));
        assert!(entry.action.is_none() && entry.coin.is_none() && entry.tx_hash.is_none() && entry.tx_hex.is_none());
        assert_eq!(entry.repeats, 1);
        assert!(entry.started_at <= entry.ended_at);
        assert_logged_once(&uuid, entry);
        std::fs::remove_dir_all(dbdir).ok();
    }

    /// CRD ch.51 T44 items 3 and 11, maker: a refund whose send returns the transaction is `accepted`.
    #[test]
    fn test_recovery_record_maker_refund_returned_is_accepted() {
        let maker_swap = maker_swap_before_its_refund();
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let (record_ctx, dbdir) = record_ctx();
        let (answer, entries, uuid) = recorded_maker_attempt(&maker_swap, &record_ctx, RECOVER_FUNDS_TOTAL_BOUND);
        assert!(answer.is_ok());
        let tx: TransactionEnum = eth_tx_for_test().into();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.stage, Some(RecoveryStage::RefundMyPayment));
        assert_eq!(entry.broadcast, RecoveryBroadcast::Accepted);
        assert_eq!(entry.action, Some(RecoveredSwapAction::RefundedMyPayment));
        assert_eq!(entry.coin.as_deref(), Some("ticker"));
        assert_eq!(entry.tx_hash, Some(tx.tx_hash()));
        assert_eq!(entry.tx_hex, Some(BytesJson::from(tx.tx_hex())));
        assert!(entry.error.is_none());
        assert_logged_once(&uuid, entry);
        std::fs::remove_dir_all(dbdir).ok();
    }

    /// CRD ch.51 T44 item 4, maker: a refund send that ends with an error keeping the transaction is `unknown` with the
    /// transaction; one that ends with an error without it is `unknown` without a hash or hex. The publish of a kept
    /// transaction on the helper topic stays.
    #[test]
    fn test_recovery_record_maker_refund_error_is_unknown_with_the_kept_transaction() {
        let maker_swap = maker_swap_before_its_refund();
        let (tx_sender, _p2p_commands) = futures::channel::mpsc::channel(8);
        crate::mm2::lp_network::P2PContext::new(tx_sender).store_to_mm_arc(&maker_swap.ctx);
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::err(TransactionErr::TxRecoverable(
                eth_tx_for_test().into(),
                "the node did not answer".to_string(),
            ))))
        });
        let (record_ctx, dbdir) = record_ctx();
        let (answer, entries, uuid) = recorded_maker_attempt(&maker_swap, &record_ctx, RECOVER_FUNDS_TOTAL_BOUND);
        let text = answer.unwrap_err();
        let tx: TransactionEnum = eth_tx_for_test().into();
        let entry = &entries[0];
        assert_eq!(entry.broadcast, RecoveryBroadcast::Unknown);
        assert_eq!(entry.stage, Some(RecoveryStage::RefundMyPayment));
        assert_eq!(entry.action, Some(RecoveredSwapAction::RefundedMyPayment));
        assert_eq!(entry.coin.as_deref(), Some("ticker"));
        assert_eq!(entry.tx_hash, Some(tx.tx_hash()));
        assert_eq!(entry.tx_hex, Some(BytesJson::from(tx.tx_hex())));
        assert_eq!(entry.error.as_deref(), Some(text.as_str()));
        assert_logged_once(&uuid, entry);

        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::err(TransactionErr::Plain(
                "the node refused".to_string(),
            ))))
        });
        let (answer, entries, _) = recorded_maker_attempt(&maker_swap, &record_ctx, RECOVER_FUNDS_TOTAL_BOUND);
        let text = answer.unwrap_err();
        let entry = &entries[0];
        assert_eq!(entry.broadcast, RecoveryBroadcast::Unknown);
        assert_eq!(entry.action, Some(RecoveredSwapAction::RefundedMyPayment));
        assert_eq!(entry.coin.as_deref(), Some("ticker"));
        assert!(entry.tx_hash.is_none() && entry.tx_hex.is_none());
        assert_eq!(entry.error.as_deref(), Some(text.as_str()));
        std::fs::remove_dir_all(dbdir).ok();
    }

    /// The swap's own payment is spent and the taker payment is not; the claim of the taker payment is next.
    fn maker_swap_before_its_claim() -> MakerSwap {
        let (maker_swap, _, _) = maker_swap_with_saved_htlc_key();
        let taker_payment: TransactionEnum = eth_tx_for_test().into();
        maker_swap.w().taker_payment = Some(TransactionIdentifier {
            tx_hex: BytesJson::from(taker_payment.tx_hex()),
            tx_hash: taker_payment.tx_hash(),
            chain_refund: None,
        });
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                eth_tx_for_test().into(),
            ))))))
        });
        TestCoin::search_for_swap_tx_spend_other
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        maker_swap
    }

    /// CRD ch.51 T44 items 3, 4 and 11, maker claim: a claim whose send returns the transaction is `accepted` with
    /// `SpentOtherPayment` on the taker coin; one whose send ends with an error that kept the transaction is `unknown`
    /// with it.
    #[test]
    fn test_recovery_record_maker_claim_is_accepted_or_unknown_with_the_kept_transaction() {
        let maker_swap = maker_swap_before_its_claim();
        TestCoin::send_maker_spends_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        let (record_ctx, dbdir) = record_ctx();
        let (answer, entries, uuid) = recorded_maker_attempt(&maker_swap, &record_ctx, RECOVER_FUNDS_TOTAL_BOUND);
        assert_eq!(answer.map(|r| r.action), Ok(RecoveredSwapAction::SpentOtherPayment));
        let tx: TransactionEnum = eth_tx_for_test().into();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.stage, Some(RecoveryStage::SpendOtherPayment));
        assert_eq!(entry.broadcast, RecoveryBroadcast::Accepted);
        assert_eq!(entry.action, Some(RecoveredSwapAction::SpentOtherPayment));
        assert_eq!(entry.coin.as_deref(), Some("ticker"));
        assert_eq!(entry.tx_hash, Some(tx.tx_hash()));
        assert_eq!(entry.tx_hex, Some(BytesJson::from(tx.tx_hex())));
        assert!(entry.error.is_none());
        assert_logged_once(&uuid, entry);

        TestCoin::send_maker_spends_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            MockResult::Return(Box::new(futures01::future::err(TransactionErr::TxRecoverable(
                eth_tx_for_test().into(),
                "the node did not answer".to_string(),
            ))))
        });
        let (answer, entries, uuid) = recorded_maker_attempt(&maker_swap, &record_ctx, RECOVER_FUNDS_TOTAL_BOUND);
        let text = answer.unwrap_err();
        assert_eq!(entries.len(), 1);
        let entry = &entries[0];
        assert_eq!(entry.stage, Some(RecoveryStage::SpendOtherPayment));
        assert_eq!(entry.broadcast, RecoveryBroadcast::Unknown);
        assert_eq!(entry.action, Some(RecoveredSwapAction::SpentOtherPayment));
        assert_eq!(entry.coin.as_deref(), Some("ticker"));
        assert_eq!(entry.tx_hash, Some(tx.tx_hash()));
        assert_eq!(entry.tx_hex, Some(BytesJson::from(tx.tx_hex())));
        assert_eq!(entry.error.as_deref(), Some(text.as_str()));
        assert_logged_once(&uuid, entry);
        std::fs::remove_dir_all(dbdir).ok();
    }

    /// CRD ch.51 T45, first sentence: the recorded attempt is spawned, it waits in the refund stage, the caller's side
    /// is dropped, and the stage is then released: the attempt runs to its end and writes its entry. The attempt is
    /// spawned on a pool of this thread, because the stub coin's mocks hold on this thread only.
    #[test]
    fn test_recovery_record_maker_attempt_whose_caller_stops_waiting_writes_its_entry() {
        use futures::task::LocalSpawnExt;
        static RELEASE: std::sync::Mutex<Option<futures::channel::oneshot::Receiver<()>>> = std::sync::Mutex::new(None);
        let maker_swap = Arc::new(maker_swap_before_its_refund());
        let (release_tx, release_rx) = futures::channel::oneshot::channel();
        *RELEASE.lock().unwrap() = Some(release_rx);
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            let release = RELEASE.lock().unwrap().take();
            MockResult::Return(Box::new(futures::TryFutureExt::compat(Box::pin(async move {
                if let Some(release) = release {
                    let _ = release.await;
                }
                Ok::<TransactionEnum, TransactionErr>(eth_tx_for_test().into())
            }))))
        });
        let (record_ctx, dbdir) = record_ctx();
        let uuid = Uuid::new_v4();
        let (answer_tx, answer_rx) = futures::channel::oneshot::channel();

        block_on(async {
            let mut pool = futures::executor::LocalPool::new();
            let (ctx, swap) = (record_ctx.clone(), maker_swap.clone());
            pool.spawner()
                .spawn_local(async move {
                    let answer = recorded_attempt(
                        &ctx,
                        uuid,
                        RecoveryStages::for_legacy(Vec::new()),
                        move |stages| async move { swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages).await },
                    )
                    .await;
                    let _ = answer_tx.send(answer);
                })
                .unwrap();
            pool.run_until_stalled();
            assert!(
                RELEASE.lock().unwrap().is_none(),
                "the attempt reached the send of the refund"
            );
            assert!(
                block_on_entries(&record_ctx, &uuid).is_empty(),
                "the attempt waits in its stage"
            );

            drop(answer_rx);
            release_tx.send(()).unwrap();
            pool.run();
        });

        let entries = block_on_entries(&record_ctx, &uuid);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].stage, Some(RecoveryStage::RefundMyPayment));
        assert_eq!(entries[0].broadcast, RecoveryBroadcast::Accepted);
        assert_eq!(entries[0].action, Some(RecoveredSwapAction::RefundedMyPayment));
        std::fs::remove_dir_all(dbdir).ok();
    }

    /// The entries of the record of `uuid`, read without an executor of its own.
    fn block_on_entries(record_ctx: &MmArc, uuid: &Uuid) -> Vec<RecoveryEntry> {
        futures::executor::block_on(load_attempts(record_ctx, uuid)).unwrap()
    }

    /// CRD ch.51 T44 item 5, maker: the total bound reached in the refund stage is `unknown`; reached in the search
    /// stage it is `none`.
    #[test]
    fn test_recovery_record_maker_bound_reached_in_a_sending_stage_is_unknown() {
        let maker_swap = maker_swap_before_its_refund();
        TestCoin::send_maker_refunds_payment
            .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::empty())));
        let (record_ctx, dbdir) = record_ctx();
        let bound = std::time::Duration::from_millis(20);
        let (answer, entries, _) = recorded_maker_attempt(&maker_swap, &record_ctx, bound);
        let entry = &entries[0];
        assert_eq!(entry.stage, Some(RecoveryStage::RefundMyPayment));
        assert_eq!(entry.broadcast, RecoveryBroadcast::Unknown);
        assert_eq!(entry.action, Some(RecoveredSwapAction::RefundedMyPayment));
        assert_eq!(entry.error, answer.err());

        let (maker_swap, _, _) = maker_swap_with_saved_htlc_key();
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::pending())));
        let (_, entries, _) = recorded_maker_attempt(&maker_swap, &record_ctx, bound);
        let entry = &entries[0];
        assert_eq!(entry.stage, Some(RecoveryStage::SearchSpend));
        assert_eq!(entry.broadcast, RecoveryBroadcast::None);
        assert!(entry.action.is_none() && entry.coin.is_none());
        std::fs::remove_dir_all(dbdir).ok();
    }

    /// CRD ch.51 T44 item 9, maker: with a store that cannot be written the answer is the same, and one error line
    /// names the uuid.
    #[test]
    fn test_recovery_record_maker_unwritable_store_changes_no_answer() {
        let maker_swap = maker_swap_before_its_refund();
        maker_swap.w().data.maker_payment_lock = now_ms() / 1000;
        let (writable_ctx, writable_dir) = record_ctx();
        let (expected, _, _) = recorded_maker_attempt(&maker_swap, &writable_ctx, RECOVER_FUNDS_TOTAL_BOUND);

        let (broken_ctx, broken_dir) = record_ctx();
        // The record's directory is a file, so the store cannot be written.
        let swaps_dir = broken_ctx.dbdir().join("SWAPS");
        std::fs::create_dir_all(&swaps_dir).unwrap();
        std::fs::write(swaps_dir.join("RECOVERY"), b"not a directory").unwrap();
        let uuid = Uuid::new_v4();
        let answer = block_on(recorded_attempt(
            &broken_ctx,
            uuid,
            RecoveryStages::for_legacy(Vec::new()),
            |stages| maker_swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages),
        ));
        assert_eq!(answer, expected);
        let lines = logged_lines_naming(&uuid);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with(&format!("Swap {uuid}: the recovery attempt could not be recorded: ")));
        std::fs::remove_dir_all(writable_dir).ok();
        std::fs::remove_dir_all(broken_dir).ok();
    }

    #[test]
    fn test_recover_funds_maker_payment_refund_errored() {
        // the swap ends up with MakerPaymentRefundFailed error
        let maker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","TakerPaymentValidateFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentRefunded","MakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker_amount":"0.58610590","maker_coin":"KMD","maker_coin_start_block":1450923,"maker_payment_confirmations":1,"maker_payment_lock":1563636475,"my_persistent_pub":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret":"0000000000000000000000000000000000000000000000000000000000000000","started_at":1563620875,"taker":"14a96292bfcd7762ece8eb08ead915da927c2619277363853572f30880d5155e","taker_amount":"0.0077700000552410000000000","taker_coin":"LTC","taker_coin_start_block":1670837,"taker_payment_confirmations":1,"uuid":"9db641f5-4300-4527-9fa6-f1c391d42c35"},"type":"Started"},"timestamp":1563620875062},{"event":{"data":{"taker_payment_locktime":1563628675,"taker_pubkey":"02713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91"},"type":"Negotiated"},"timestamp":1563620915497},{"event":{"data":{"tx_hash":"6740136eaaa615d9d231969e3a9599d0fc59e53989237a8d31cd6fc86c160013","tx_hex":"0100000001a2586ea8294cedc55741bef625ba72c646399903391a7f6c604a58c6263135f2000000006b4830450221009c78c8ba4a7accab6b09f9a95da5bc59c81f4fc1e60b288ec3c5462b4d02ef01022056b63be1629cf17751d3cc5ffec51bcb1d7f9396e9ce9ca254d0f34104f7263a012102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ffffffff0210270000000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac78aa1900000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac5bf6325d"},"type":"TakerFeeValidated"},"timestamp":1563620976060},{"event":{"data":{"tx_hash":"d0f6e664cea9d89fe7b5cf8005fdca070d1ab1d05a482aaef95c08cdaecddf0a","tx_hex":"0400008085202f89019f1cbda354342cdf982046b331bbd3791f53b692efc6e4becc36be495b2977d9000000006b483045022100fa9d4557394141f6a8b9bfb8cd594a521fd8bcd1965dbf8bc4e04abc849ac66e0220589f521814c10a7561abfd5e432f7a2ee60d4875fe4604618af3207dae531ac00121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff029e537e030000000017a9145534898009f1467191065f6890b96914b39a1c018791857702000000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac72ee325d000000000000000000000000000000"},"type":"MakerPaymentSent"},"timestamp":1563620976189},{"event":{"data":{"tx_hash":"1e883eb2f3991e84ba27f53651f89b7dda708678a5b9813d043577f222b9ca30","tx_hex":"01000000011300166cc86fcd318d7a238939e559fcd099953a9e9631d2d915a6aa6e134067010000006a47304402206781d5f2db2ff13d2ec7e266f774ea5630cc2dba4019e18e9716131b8b026051022006ebb33857b6d180f13aa6be2fc532f9734abde9d00ae14757e7d7ba3741c08c012102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ffffffff0228db0b000000000017a91483818667161bf94adda3964a81a231cbf6f5338187b0480c00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac7cf7325d"},"type":"TakerPaymentReceived"},"timestamp":1563621268320},{"event":{"type":"TakerPaymentWaitConfirmStarted"},"timestamp":1563621268321},{"event":{"type":"TakerPaymentValidatedAndConfirmed"},"timestamp":1563621778471},{"event":{"data":{"error":"lp_swap:2025] utxo:938] rpc_clients:719] JsonRpcError { request: JsonRpcRequest { jsonrpc: \"2.0\", id: \"9\", method: \"blockchain.transaction.broadcast\", params: [String(\"010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d\")] }, error: Response(Object({\"code\": Number(1), \"message\": String(\"the transaction was rejected by network rules.\\n\\nMissing inputs\\n[010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d]\")})) }"},"type":"TakerPaymentSpendFailed"},"timestamp":1563638060583},{"event":{"data":{"error":"lp_swap:2025] utxo:938] rpc_clients:719] JsonRpcError { request: JsonRpcRequest { jsonrpc: \"2.0\", id: \"9\", method: \"blockchain.transaction.broadcast\", params: [String(\"010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d\")] }, error: Response(Object({\"code\": Number(1), \"message\": String(\"the transaction was rejected by network rules.\\n\\nMissing inputs\\n[010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d]\")})) }"},"type":"MakerPaymentRefundFailed"},"timestamp":1563638060583},{"event":{"type":"Finished"},"timestamp":1563621778483}],"success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"uuid":"9db641f5-4300-4527-9fa6-f1c391d42c35"}"#;
        let maker_saved_swap: MakerSavedSwap = json::from_str(maker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        static mut MAKER_REFUND_CALLED: bool = false;

        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            unsafe { MAKER_REFUND_CALLED = true };
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        // CRD ch.51 R84: the claim step was reached, so the taker payment is looked at; nothing spent it.
        static TAKER_SEARCHES: AtomicUsize = AtomicUsize::new(0);
        mock_taker_payment_search(|| Ok(None), &TAKER_SEARCHES);
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();
        let actual = block_on(maker_swap.recover_funds()).unwrap();
        let expected = RecoveredSwap {
            action: RecoveredSwapAction::RefundedMyPayment,
            coin: "ticker".to_string(),
            transaction: eth_tx_for_test().into(),
        };
        assert_eq!(expected, actual);
        assert!(unsafe { MAKER_REFUND_CALLED });
    }

    #[test]
    fn test_recover_funds_maker_payment_refund_errored_already_refunded() {
        // the swap ends up with MakerPaymentRefundFailed error
        let maker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","TakerPaymentValidateFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentRefunded","MakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker_amount":"0.58610590","maker_coin":"KMD","maker_coin_start_block":1450923,"maker_payment_confirmations":1,"maker_payment_lock":1563636475,"my_persistent_pub":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret":"0000000000000000000000000000000000000000000000000000000000000000","started_at":1563620875,"taker":"14a96292bfcd7762ece8eb08ead915da927c2619277363853572f30880d5155e","taker_amount":"0.0077700000552410000000000","taker_coin":"LTC","taker_coin_start_block":1670837,"taker_payment_confirmations":1,"uuid":"9db641f5-4300-4527-9fa6-f1c391d42c35"},"type":"Started"},"timestamp":1563620875062},{"event":{"data":{"taker_payment_locktime":1563628675,"taker_pubkey":"02713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91"},"type":"Negotiated"},"timestamp":1563620915497},{"event":{"data":{"tx_hash":"6740136eaaa615d9d231969e3a9599d0fc59e53989237a8d31cd6fc86c160013","tx_hex":"0100000001a2586ea8294cedc55741bef625ba72c646399903391a7f6c604a58c6263135f2000000006b4830450221009c78c8ba4a7accab6b09f9a95da5bc59c81f4fc1e60b288ec3c5462b4d02ef01022056b63be1629cf17751d3cc5ffec51bcb1d7f9396e9ce9ca254d0f34104f7263a012102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ffffffff0210270000000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac78aa1900000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac5bf6325d"},"type":"TakerFeeValidated"},"timestamp":1563620976060},{"event":{"data":{"tx_hash":"d0f6e664cea9d89fe7b5cf8005fdca070d1ab1d05a482aaef95c08cdaecddf0a","tx_hex":"0400008085202f89019f1cbda354342cdf982046b331bbd3791f53b692efc6e4becc36be495b2977d9000000006b483045022100fa9d4557394141f6a8b9bfb8cd594a521fd8bcd1965dbf8bc4e04abc849ac66e0220589f521814c10a7561abfd5e432f7a2ee60d4875fe4604618af3207dae531ac00121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff029e537e030000000017a9145534898009f1467191065f6890b96914b39a1c018791857702000000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac72ee325d000000000000000000000000000000"},"type":"MakerPaymentSent"},"timestamp":1563620976189},{"event":{"data":{"tx_hash":"1e883eb2f3991e84ba27f53651f89b7dda708678a5b9813d043577f222b9ca30","tx_hex":"01000000011300166cc86fcd318d7a238939e559fcd099953a9e9631d2d915a6aa6e134067010000006a47304402206781d5f2db2ff13d2ec7e266f774ea5630cc2dba4019e18e9716131b8b026051022006ebb33857b6d180f13aa6be2fc532f9734abde9d00ae14757e7d7ba3741c08c012102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ffffffff0228db0b000000000017a91483818667161bf94adda3964a81a231cbf6f5338187b0480c00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac7cf7325d"},"type":"TakerPaymentReceived"},"timestamp":1563621268320},{"event":{"type":"TakerPaymentWaitConfirmStarted"},"timestamp":1563621268321},{"event":{"type":"TakerPaymentValidatedAndConfirmed"},"timestamp":1563621778471},{"event":{"data":{"error":"lp_swap:2025] utxo:938] rpc_clients:719] JsonRpcError { request: JsonRpcRequest { jsonrpc: \"2.0\", id: \"9\", method: \"blockchain.transaction.broadcast\", params: [String(\"010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d\")] }, error: Response(Object({\"code\": Number(1), \"message\": String(\"the transaction was rejected by network rules.\\n\\nMissing inputs\\n[010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d]\")})) }"},"type":"TakerPaymentSpendFailed"},"timestamp":1563638060583},{"event":{"data":{"error":"lp_swap:2025] utxo:938] rpc_clients:719] JsonRpcError { request: JsonRpcRequest { jsonrpc: \"2.0\", id: \"9\", method: \"blockchain.transaction.broadcast\", params: [String(\"010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d\")] }, error: Response(Object({\"code\": Number(1), \"message\": String(\"the transaction was rejected by network rules.\\n\\nMissing inputs\\n[010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d]\")})) }"},"type":"MakerPaymentRefundFailed"},"timestamp":1563638060583},{"event":{"type":"Finished"},"timestamp":1563621778483}],"success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"uuid":"9db641f5-4300-4527-9fa6-f1c391d42c35"}"#;
        let maker_saved_swap: MakerSavedSwap = json::from_str(maker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));

        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Refunded(
                eth_tx_for_test().into(),
            ))))))
        });
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();
        assert!(block_on(maker_swap.recover_funds()).is_err());
    }

    #[test]
    fn test_recover_funds_maker_payment_refund_errored_already_spent() {
        // the swap ends up with MakerPaymentRefundFailed error
        let maker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","TakerPaymentValidateFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentRefunded","MakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker_amount":"0.58610590","maker_coin":"KMD","maker_coin_start_block":1450923,"maker_payment_confirmations":1,"maker_payment_lock":1563636475,"my_persistent_pub":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret":"0000000000000000000000000000000000000000000000000000000000000000","started_at":1563620875,"taker":"14a96292bfcd7762ece8eb08ead915da927c2619277363853572f30880d5155e","taker_amount":"0.0077700000552410000000000","taker_coin":"LTC","taker_coin_start_block":1670837,"taker_payment_confirmations":1,"uuid":"9db641f5-4300-4527-9fa6-f1c391d42c35"},"type":"Started"},"timestamp":1563620875062},{"event":{"data":{"taker_payment_locktime":1563628675,"taker_pubkey":"02713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91"},"type":"Negotiated"},"timestamp":1563620915497},{"event":{"data":{"tx_hash":"6740136eaaa615d9d231969e3a9599d0fc59e53989237a8d31cd6fc86c160013","tx_hex":"0100000001a2586ea8294cedc55741bef625ba72c646399903391a7f6c604a58c6263135f2000000006b4830450221009c78c8ba4a7accab6b09f9a95da5bc59c81f4fc1e60b288ec3c5462b4d02ef01022056b63be1629cf17751d3cc5ffec51bcb1d7f9396e9ce9ca254d0f34104f7263a012102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ffffffff0210270000000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac78aa1900000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac5bf6325d"},"type":"TakerFeeValidated"},"timestamp":1563620976060},{"event":{"data":{"tx_hash":"d0f6e664cea9d89fe7b5cf8005fdca070d1ab1d05a482aaef95c08cdaecddf0a","tx_hex":"0400008085202f89019f1cbda354342cdf982046b331bbd3791f53b692efc6e4becc36be495b2977d9000000006b483045022100fa9d4557394141f6a8b9bfb8cd594a521fd8bcd1965dbf8bc4e04abc849ac66e0220589f521814c10a7561abfd5e432f7a2ee60d4875fe4604618af3207dae531ac00121031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ffffffff029e537e030000000017a9145534898009f1467191065f6890b96914b39a1c018791857702000000001976a914c3f710deb7320b0efa6edb14e3ebeeb9155fa90d88ac72ee325d000000000000000000000000000000"},"type":"MakerPaymentSent"},"timestamp":1563620976189},{"event":{"data":{"tx_hash":"1e883eb2f3991e84ba27f53651f89b7dda708678a5b9813d043577f222b9ca30","tx_hex":"01000000011300166cc86fcd318d7a238939e559fcd099953a9e9631d2d915a6aa6e134067010000006a47304402206781d5f2db2ff13d2ec7e266f774ea5630cc2dba4019e18e9716131b8b026051022006ebb33857b6d180f13aa6be2fc532f9734abde9d00ae14757e7d7ba3741c08c012102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ffffffff0228db0b000000000017a91483818667161bf94adda3964a81a231cbf6f5338187b0480c00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac7cf7325d"},"type":"TakerPaymentReceived"},"timestamp":1563621268320},{"event":{"type":"TakerPaymentWaitConfirmStarted"},"timestamp":1563621268321},{"event":{"type":"TakerPaymentValidatedAndConfirmed"},"timestamp":1563621778471},{"event":{"data":{"error":"lp_swap:2025] utxo:938] rpc_clients:719] JsonRpcError { request: JsonRpcRequest { jsonrpc: \"2.0\", id: \"9\", method: \"blockchain.transaction.broadcast\", params: [String(\"010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d\")] }, error: Response(Object({\"code\": Number(1), \"message\": String(\"the transaction was rejected by network rules.\\n\\nMissing inputs\\n[010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d]\")})) }"},"type":"TakerPaymentSpendFailed"},"timestamp":1563638060583},{"event":{"data":{"error":"lp_swap:2025] utxo:938] rpc_clients:719] JsonRpcError { request: JsonRpcRequest { jsonrpc: \"2.0\", id: \"9\", method: \"blockchain.transaction.broadcast\", params: [String(\"010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d\")] }, error: Response(Object({\"code\": Number(1), \"message\": String(\"the transaction was rejected by network rules.\\n\\nMissing inputs\\n[010000000130cab922f27735043d81b9a5788670da7d9bf85136f527ba841e99f3b23e881e00000000b6473044022058a0c1da6bcf8c1418899ff8475f3ab6dddbff918528451c1fe71c2f7dad176302204c2e0bcf8f9b5f09e02ccfeb9256e9b34fb355ea655a5704a8a3fa920079b91501514c6b63048314335db1752102713015d3fa4d30259e90be5f131beb593bf0131f3af2dcdb304e3322d8d52b91ac6782012088a9147ed38daab6085c1a1e4426e61dc87a3c2c081a958821031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8ac68feffffff0188540a00000000001976a91406ccabfd5f9075ecd5e8d0d31c0e973a54d51e8288ac1c2b335d]\")})) }"},"type":"MakerPaymentRefundFailed"},"timestamp":1563638060583},{"event":{"type":"Finished"},"timestamp":1563621778483}],"success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"uuid":"9db641f5-4300-4527-9fa6-f1c391d42c35"}"#;
        let maker_saved_swap: MakerSavedSwap = json::from_str(maker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));

        static mut SEARCH_FOR_SWAP_TX_SPEND_MY_CALLED: bool = true;
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            unsafe { SEARCH_FOR_SWAP_TX_SPEND_MY_CALLED = true }
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                eth_tx_for_test().into(),
            ))))))
        });

        static mut SEARCH_FOR_SWAP_TX_SPEND_OTHER_CALLED: bool = true;
        TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
            unsafe { SEARCH_FOR_SWAP_TX_SPEND_OTHER_CALLED = true }
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Refunded(
                eth_tx_for_test().into(),
            ))))))
        });
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();
        let err = block_on(maker_swap.recover_funds()).expect_err("Expected an error");
        log!("Error: "(err));
        assert!(err.contains("Taker payment was already refunded"));
        assert!(unsafe { SEARCH_FOR_SWAP_TX_SPEND_MY_CALLED });
        assert!(unsafe { SEARCH_FOR_SWAP_TX_SPEND_OTHER_CALLED });
    }

    #[test]
    fn test_recover_funds_maker_swap_payment_errored_but_too_early_to_refund() {
        // the swap ends up with MakerPaymentTransactionFailed error but the transaction is actually
        // sent, need to find it and refund, prevent refund if payment is not spendable due to locktime restrictions
        let maker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","TakerPaymentValidateFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentRefunded","MakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker_amount":"3.54932734","maker_coin":"KMD","maker_coin_start_block":1452970,"maker_payment_confirmations":1,"maker_payment_lock":1563759539,"my_persistent_pub":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret":"0000000000000000000000000000000000000000000000000000000000000000","started_at":1563743939,"taker":"101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9","taker_amount":"0.02004833998671660000000000","taker_coin":"ETH","taker_coin_start_block":8196380,"taker_payment_confirmations":1,"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"},"type":"Started"},"timestamp":1563743939211},{"event":{"data":{"taker_payment_locktime":1563751737,"taker_pubkey":"03101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9"},"type":"Negotiated"},"timestamp":1563743979835},{"event":{"data":{"tx_hash":"a59203eb2328827de00bed699a29389792906e4f39fdea145eb40dc6b3821bd6","tx_hex":"f8690284ee6b280082520894d8997941dd1346e9231118d5685d866294f59e5b865af3107a4000801ca0743d2b7c9fad65805d882179062012261be328d7628ae12ee08eff8d7657d993a07eecbd051f49d35279416778faa4664962726d516ce65e18755c9b9406a9c2fd"},"type":"TakerFeeValidated"},"timestamp":1563744052878},{"event":{"data":{"error":"lp_swap:1888] eth:654] RPC error: Error { code: ServerError(-32010), message: \"Transaction with the same hash was already imported.\", data: None }"},"type":"MakerPaymentTransactionFailed"},"timestamp":1563744118577},{"event":{"type":"Finished"},"timestamp":1563763243350}],"success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"}"#;
        let maker_saved_swap: MakerSavedSwap = json::from_str(maker_saved_json).unwrap();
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
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();
        maker_swap.w().data.maker_payment_lock = (now_ms() / 1000) - 3690;
        assert!(block_on(maker_swap.recover_funds()).is_err());
        assert!(unsafe { MY_PAYMENT_SENT_CALLED });
    }

    #[test]
    fn test_recover_funds_maker_swap_payment_errored_and_not_sent() {
        // the swap ends up with MakerPaymentTransactionFailed error and transaction is not sent,
        // recover must return error in this case
        let maker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","TakerPaymentValidateFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentRefunded","MakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker_amount":"3.54932734","maker_coin":"KMD","maker_coin_start_block":1452970,"maker_payment_confirmations":1,"maker_payment_lock":1563759539,"my_persistent_pub":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret":"0000000000000000000000000000000000000000000000000000000000000000","started_at":1563743939,"taker":"101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9","taker_amount":"0.02004833998671660000000000","taker_coin":"ETH","taker_coin_start_block":8196380,"taker_payment_confirmations":1,"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"},"type":"Started"},"timestamp":1563743939211},{"event":{"data":{"taker_payment_locktime":1563751737,"taker_pubkey":"03101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9"},"type":"Negotiated"},"timestamp":1563743979835},{"event":{"data":{"tx_hash":"a59203eb2328827de00bed699a29389792906e4f39fdea145eb40dc6b3821bd6","tx_hex":"f8690284ee6b280082520894d8997941dd1346e9231118d5685d866294f59e5b865af3107a4000801ca0743d2b7c9fad65805d882179062012261be328d7628ae12ee08eff8d7657d993a07eecbd051f49d35279416778faa4664962726d516ce65e18755c9b9406a9c2fd"},"type":"TakerFeeValidated"},"timestamp":1563744052878},{"event":{"data":{"error":"lp_swap:1888] eth:654] RPC error: Error { code: ServerError(-32010), message: \"Transaction with the same hash was already imported.\", data: None }"},"type":"MakerPaymentTransactionFailed"},"timestamp":1563744118577},{"event":{"type":"Finished"},"timestamp":1563763243350}],"success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"}"#;
        let maker_saved_swap: MakerSavedSwap = json::from_str(maker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));

        static mut MY_PAYMENT_SENT_CALLED: bool = false;
        TestCoin::check_if_my_payment_sent.mock_safe(|_, _, _, _, _, _, _| {
            unsafe { MY_PAYMENT_SENT_CALLED = true };
            MockResult::Return(Box::new(futures01::future::ok(None)))
        });
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();
        assert!(block_on(maker_swap.recover_funds()).is_err());
        assert!(unsafe { MY_PAYMENT_SENT_CALLED });
    }

    #[test]
    fn test_recover_funds_maker_swap_not_finished() {
        // return error if swap is not finished
        let maker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","TakerPaymentValidateFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentRefunded","MakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker_amount":"3.54932734","maker_coin":"KMD","maker_coin_start_block":1452970,"maker_payment_confirmations":1,"maker_payment_lock":1563759539,"my_persistent_pub":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret":"0000000000000000000000000000000000000000000000000000000000000000","started_at":1563743939,"taker":"101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9","taker_amount":"0.02004833998671660000000000","taker_coin":"ETH","taker_coin_start_block":8196380,"taker_payment_confirmations":1,"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"},"type":"Started"},"timestamp":1563743939211},{"event":{"data":{"taker_payment_locktime":1563751737,"taker_pubkey":"03101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9"},"type":"Negotiated"},"timestamp":1563743979835},{"event":{"data":{"tx_hash":"a59203eb2328827de00bed699a29389792906e4f39fdea145eb40dc6b3821bd6","tx_hex":"f8690284ee6b280082520894d8997941dd1346e9231118d5685d866294f59e5b865af3107a4000801ca0743d2b7c9fad65805d882179062012261be328d7628ae12ee08eff8d7657d993a07eecbd051f49d35279416778faa4664962726d516ce65e18755c9b9406a9c2fd"},"type":"TakerFeeValidated"},"timestamp":1563744052878}],"success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"}"#;
        let maker_saved_swap: MakerSavedSwap = json::from_str(maker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();
        assert!(block_on(maker_swap.recover_funds()).is_err());
    }

    #[test]
    fn test_recover_funds_maker_swap_taker_payment_spent() {
        // return error if taker payment was spent by us
        let maker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","TakerPaymentValidateFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentRefunded","MakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker_amount":"1","maker_coin":"BEER","maker_coin_start_block":154892,"maker_payment_confirmations":1,"maker_payment_lock":1563444026,"my_persistent_pub":"02631dcf1d4b1b693aa8c2751afc68e4794b1e5996566cfc701a663f8b7bbbe640","secret":"e1c9bd12a83f810813dc078ac398069b63d56bf1e94657def995c43cd1975302","started_at":1563428426,"taker":"031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3","taker_amount":"1","taker_coin":"ETOMIC","taker_coin_start_block":150282,"taker_payment_confirmations":1,"uuid":"983ce732-62a8-4a44-b4ac-7e4271adc977"},"type":"Started"},"timestamp":1563428426510},{"event":{"data":{"taker_payment_locktime":1563436226,"taker_pubkey":"02031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3"},"type":"Negotiated"},"timestamp":1563428466880},{"event":{"data":{"tx_hash":"32f5bec2106dd3778dc32e3d856398ed0fa10b71c688672906a4fa0345cc4135","tx_hex":"0400008085202f89015ba9c8f0aec5b409bc824bcddc1a5a40148d4bd065c10169249e44ec44d62db2010000006a473044022050a213db7486e34871b9e7ef850845d55e0d53431350c16fa14fb60b81b1858302204f1042761f84e5f8d22948358b3c4103861adf5293d1d9e7f58f3b7491470b19012102031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3ffffffff02bcf60100000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac764d12ac010000001976a91405aab5342166f8594baf17a7d9bef5d56744332788ac8806305d000000000000000000000000000000"},"type":"TakerFeeValidated"},"timestamp":1563428507723},{"event":{"data":{"tx_hash":"1619d10a51925d2f3d0ef92d81cb6449b77d5dbe1f3ef5e7ae6c8bc19080cb5a","tx_hex":"0400008085202f890176ead03820bc0c4e92dba39b5d7e7a1e176b165f6cfc7a5e2c000ed62e8a8134010000006b48304502210086ca9a6ea5e787f4c3001c4ddb7b2f4732d8bb2642e9e43d0f39df4b736a4aa402206dbd17753f728d70c9631b6c2d1bba125745a5bc9be6112febf0e0c8ada786b1012102631dcf1d4b1b693aa8c2751afc68e4794b1e5996566cfc701a663f8b7bbbe640ffffffff0200e1f5050000000017a91410503cfea67f03f025c5e1eeb18524464adf77ee877f360c18c00000001976a91464ae8510aac9546d5e7704e31ce177451386455588ac9b06305d000000000000000000000000000000"},"type":"MakerPaymentSent"},"timestamp":1563428512925},{"event":{"data":{"tx_hash":"ee8b904efdee0d3bf0215d14a236489cde0b0efa92f7fa49faaa5fd97ed38ac0","tx_hex":"0400008085202f89013541cc4503faa406296788c6710ba10fed9863853d2ec38d77d36d10c2bef532010000006b483045022100a32e290d3a047ad75a512f9fd581c561c5153aa1b6be2b36915a9dd452cd0d4102204d1838b3cd15698ab424d15651d50983f0196e59b0b34abaad9cb792c97b527a012102031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3ffffffff0200e1f5050000000017a91424fc6f967eaa2751adbeb42a97c3497fbd9ddcce878e681ca6010000001976a91405aab5342166f8594baf17a7d9bef5d56744332788acbf06305d000000000000000000000000000000"},"type":"TakerPaymentReceived"},"timestamp":1563428664418},{"event":{"type":"TakerPaymentWaitConfirmStarted"},"timestamp":1563428664420},{"event":{"type":"TakerPaymentValidatedAndConfirmed"},"timestamp":1563428664824},{"event":{"data":{"tx_hash":"8b48d7452a2a1c6b1128aa83ab946e5a624037c5327b527b18c3dcadb404f139","tx_hex":"0400008085202f8901c08ad37ed95faafa49faf792fa0e0bde9c4836a2145d21f03b0deefd4e908bee00000000d747304402206ac1f2b5b856b86585b4d2147309e3a7ef9dd4c35ffd85a49c409a4acd11602902204be03e2114888fae460eaf99675bae0c834ff80be8531a5bd30ee14baf0a52e30120e1c9bd12a83f810813dc078ac398069b63d56bf1e94657def995c43cd1975302004c6b6304c224305db1752102031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3ac6782012088a9143501575fb9a12a689bb94adad33cc78c13b0688c882102631dcf1d4b1b693aa8c2751afc68e4794b1e5996566cfc701a663f8b7bbbe640ac68ffffffff0118ddf505000000001976a91464ae8510aac9546d5e7704e31ce177451386455588ac28f92f5d000000000000000000000000000000"},"type":"TakerPaymentSpent"},"timestamp":1563428666150},{"event":{"type":"Finished"},"timestamp":1563428666152}],"my_info":{"my_amount":"1","my_coin":"BEER","other_amount":"1","other_coin":"ETOMIC","started_at":1563428426},"success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"type":"Maker","uuid":"983ce732-62a8-4a44-b4ac-7e4271adc977"}"#;
        let maker_saved_swap: MakerSavedSwap = json::from_str(maker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));

        static mut SEARCH_FOR_SWAP_TX_SPEND_MY_CALLED: bool = true;
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            unsafe { SEARCH_FOR_SWAP_TX_SPEND_MY_CALLED = true }
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                eth_tx_for_test().into(),
            ))))))
        });

        static mut SEARCH_FOR_SWAP_TX_SPEND_OTHER_CALLED: bool = true;
        TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
            unsafe { SEARCH_FOR_SWAP_TX_SPEND_OTHER_CALLED = true }
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                eth_tx_for_test().into(),
            ))))))
        });

        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();
        let err = block_on(maker_swap.recover_funds()).expect_err("Expected an error");
        log!("Error: "(err));
        assert!(err.contains("Taker payment was already spent"));
        assert!(unsafe { SEARCH_FOR_SWAP_TX_SPEND_MY_CALLED });
        assert!(unsafe { SEARCH_FOR_SWAP_TX_SPEND_OTHER_CALLED });
    }

    #[test]
    fn test_recover_funds_maker_swap_maker_payment_refunded() {
        // return error if maker payment was refunded
        let maker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","TakerPaymentValidateFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentRefunded","MakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker_amount":"9.38455187130897","maker_coin":"VRSC","maker_coin_start_block":604407,"maker_payment_confirmations":1,"maker_payment_lock":1564317372,"my_persistent_pub":"03c2e08e48e6541b3265ccd430c5ecec7efc7d0d9fc4e310a9b052f9642673fb0a","secret":"0000000000000000000000000000000000000000000000000000000000000000","started_at":1564301772,"taker":"39c4bcdb1e6bbb29a3b131c2b82eba2552f4f8a804021b2064114ab857f00848","taker_amount":"0.999999999999999880468812552729","taker_coin":"KMD","taker_coin_start_block":1462209,"taker_payment_confirmations":1,"uuid":"8f5b267a-efa8-49d6-a92d-ec0523cca891"},"type":"Started"},"timestamp":1564301773193},{"event":{"data":{"taker_payment_locktime":1564309572,"taker_pubkey":"0339c4bcdb1e6bbb29a3b131c2b82eba2552f4f8a804021b2064114ab857f00848"},"type":"Negotiated"},"timestamp":1564301813664},{"event":{"data":{"tx_hash":"cf54a5f5dfdf2eb404855eaba6a05b41f893a20327d43770c0138bb9ed2cf9eb","tx_hex":"0400008085202f89018f03a4d46831ec541279d01998be6092a98ee0f103b69ab84697cdc3eea7e93c000000006a473044022046eb76ecf610832ef063a6d210b5d07bc90fd0f3b68550fd2945ce86b317252a02202d3438d2e83df49f1c8ab741553af65a0d97e6edccbb6c4d0c769b05426c637001210339c4bcdb1e6bbb29a3b131c2b82eba2552f4f8a804021b2064114ab857f00848ffffffff0276c40100000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88acddf7bd54000000001976a9144df806990ae0197402aeaa6d9b1ec60078d9eadf88ac01573d5d000000000000000000000000000000"},"type":"TakerFeeValidated"},"timestamp":1564301864738},{"event":{"data":{"tx_hash":"2252c9929707995aff6dbb03d23b7e7eb786611d26b6ae748ca13007e71d1de6","tx_hex":"0400008085202f8901f63aed15c53b794df1a9446755f452e9fd9db250e1f608636f6172b7d795358c010000006b483045022100b5adb583fbb4b1a628b9c58ec292bb7b1319bb881c2cf018af6fe33b7a182854022020d89a2d6cbf15a117e2e1122046941f95466af7507883c4fa05955f0dfb81f2012103c2e08e48e6541b3265ccd430c5ecec7efc7d0d9fc4e310a9b052f9642673fb0affffffff0293b0ef370000000017a914ca41def369fc07d8aea10ba26cf3e64a12470d4087163149f61c0000001976a914f4f89313803d610fa472a5849d2389ca6df3b90088ac285a3d5d000000000000000000000000000000"},"type":"MakerPaymentSent"},"timestamp":1564301867675},{"event":{"data":{"error":"timeout (2690.6 > 2690.0)"},"type":"TakerPaymentValidateFailed"},"timestamp":1564304558269},{"event":{"data":{"tx_hash":"96d0b50bc2371ab88052bc4d656f1b91b3e3e64eba650eac28ebce9387d234cb","tx_hex":"0400008085202f8901e61d1de70730a18c74aeb6261d6186b77e7e3bd203bb6dff5a99079792c9522200000000b647304402207d36206295eee6c936d0204552cc5a001d4de4bbc0c5ae1c6218cf8548b4f08b02204c2a6470e06a6caf407ea8f2704fdc1b1dee39f89d145f8c0460130cb1875b2b01514c6b6304bc963d5db1752103c2e08e48e6541b3265ccd430c5ecec7efc7d0d9fc4e310a9b052f9642673fb0aac6782012088a9145f5598259da7c0c0beffcc3e9da35e553bac727388210339c4bcdb1e6bbb29a3b131c2b82eba2552f4f8a804021b2064114ab857f00848ac68feffffff01abacef37000000001976a914f4f89313803d610fa472a5849d2389ca6df3b90088ac26973d5d000000000000000000000000000000"},"type":"MakerPaymentRefunded"},"timestamp":1564321080407},{"event":{"type":"Finished"},"timestamp":1564321080409}],"success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"uuid":"8f5b267a-efa8-49d6-a92d-ec0523cca891"}"#;
        let maker_saved_swap: MakerSavedSwap = json::from_str(maker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();
        assert!(block_on(maker_swap.recover_funds()).is_err());
    }

    #[test]
    /// https://github.com/KomodoPlatform/atomicDEX-API/issues/774
    fn test_recover_funds_my_payment_spent_other_not() {
        // The swap ends up with TakerPaymentSpendConfirmFailed error because the TakerPaymentSpend transaction was in mempool long time and finally not mined.
        // sent, need to find it and refund, prevent refund if payment is not spendable due to locktime restrictions
        let maker_saved_json = r#"{"uuid":"7f95db1d-2ea5-4cce-b056-400e8b288042","events":[{"timestamp":1607887364672,"event":{"type":"Started","data":{"taker_coin":"KMD","maker_coin":"EMC2","taker":"ae3cc37d2a7cc9077fb5b1baa962d1539e1ffe5fb318c99dcba43059ed97900d","secret":"0000000000000000000000000000000000000000000000000000000000000000","secret_hash":"4a40a42a7d7192e5cbeaa3871f734612acfeaf76","my_persistent_pub":"03005e349c71a17334a3d7b712ebeb593c692e2401e611bbd829b6948c3acc15e5","lock_duration":31200,"maker_amount":"24.69126200952912480678056188200573124484152642245967528226624133800833910867311611640128371388479323","taker_amount":"3.094308955034189920785740015052958239603540091262646506373605364479205057098914911707408875024042288","maker_payment_confirmations":1,"maker_payment_requires_nota":true,"taker_payment_confirmations":2,"taker_payment_requires_nota":true,"maker_payment_lock":1607949764,"uuid":"7f95db1d-2ea5-4cce-b056-400e8b288042","started_at":1607887364,"maker_coin_start_block":3526364,"taker_coin_start_block":2178701}}},{"timestamp":1607887366684,"event":{"type":"Negotiated","data":{"taker_payment_locktime":1607918567,"taker_pubkey":"03ae3cc37d2a7cc9077fb5b1baa962d1539e1ffe5fb318c99dcba43059ed97900d"}}},{"timestamp":1607887367745,"event":{"type":"TakerFeeValidated","data":{"tx_hex":"0400008085202f8902f02f23931783009e01b7f250234eb7b3a96bd7e7e16dd61f21988bbc7600b6f7020000006b483045022100d4610ef1f147417476877aa09b1f110f7e6773355d6dc8cae7af429707f9da4d02203f5d1890da9d6efffee55869761f9353dbd3bcafb2a560f4564eba658ae2807b012103ae3cc37d2a7cc9077fb5b1baa962d1539e1ffe5fb318c99dcba43059ed97900dffffffffb7599816287b72f939b8e6b59fe4706d7b6826e5f6c04db18e3689cb76e846ce000000006a473044022021a486a9920ff8b3d892c00c10abaf58b4509fe9d3a6f8320e198e312e220db402203fab57d7ccfda1eded606ab3de6a32f626b5904ecf9f41e4a7a4800376952d67012103ae3cc37d2a7cc9077fb5b1baa962d1539e1ffe5fb318c99dcba43059ed97900dffffffff020e780500000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac5bdb0c00000000001976a914851bf1c11fb48beecc0a0e50982b9d43357743e688ac0c62d65f000000000000000000000000000000","tx_hash":"8a7c0ddbc2a0e94e1f58c920780563eb71266d932fe9435cf66def905db91efb"}}},{"timestamp":1607887367887,"event":{"type":"MakerPaymentSent","data":{"tx_hex":"010000000118c570eab3ec0f07a33640aff42a7b3565f4fa72561473b9f55d23b7a5360351090000006a4730440220047c5a917e7ac72b55357c657581ebf60b7281466be3dd00a92f68b85e03ae2e02204b07643faf3ae88a1775794c5afc406be4aaec87d0a98fb49a2125e02b9ed21d012103005e349c71a17334a3d7b712ebeb593c692e2401e611bbd829b6948c3acc15e5ffffffff0338e02b930000000017a914e0ddc80814f50249d097c3242e355a5d6fae462b870000000000000000166a144a40a42a7d7192e5cbeaa3871f734612acfeaf76284bcb93000000001976a914b86cb58669cc65e2f880e1df5d6e11c3dcb7230988ac076ad65f","tx_hash":"aa06c1647cb0418ed6ca7666dc517bfe8de92bc163b6765f9370bb316af1c1ff"}}},{"timestamp":1607887416097,"event":{"type":"TakerPaymentReceived","data":{"tx_hex":"0400008085202f8903fb1eb95d90ef6df65c43e92f936d2671eb63057820c9581f4ee9a0c2db0d7c8a010000006b483045022100d55c02f8536f0c1e5f10833b901adc3d2a77d7f0701371a29dcc155426b8f280022028f540607c349f9a73489801c45445f594f2552d165b2bd004af00c0297ce494012103ae3cc37d2a7cc9077fb5b1baa962d1539e1ffe5fb318c99dcba43059ed97900dffffffffe83e674cb46d0862cbc3ade7e363c5eb3a73a9ad977fff60544093efc6a2682b000000006a47304402200a324d95e7e7193a479aed48c608068f6d81ee8d7dd9b13735427e18f53bb25b0220606e075b56c675f10f6cb3332e4a28011d88428f54e3f09b016deec16c1ac41b012103ae3cc37d2a7cc9077fb5b1baa962d1539e1ffe5fb318c99dcba43059ed97900dffffffff987b47469a16aac4adaf0a47d8fbf813f8b20cf28eef82e14b74d732a263584e000000006a473044022062badf692bea3f13b5adb5cd66ff87f8f3224624762a75caaffa6fd856a0cfa602204d2477941cb781bba824d20e562f2d52a85c6c1103dccf28ddbfcadead87925b012103ae3cc37d2a7cc9077fb5b1baa962d1539e1ffe5fb318c99dcba43059ed97900dffffffff036f8a71120000000017a91415d9f7c7ad4e88b91d92c1480902fedfea92b981870000000000000000166a144a40a42a7d7192e5cbeaa3871f734612acfeaf76967e1500000000001976a914851bf1c11fb48beecc0a0e50982b9d43357743e688ac3c62d65f000000000000000000000000000000","tx_hash":"3e01651b399901192067e24f60371f640e840d240956676a416d26dec6f051f4"}}},{"timestamp":1607887416115,"event":{"type":"TakerPaymentWaitConfirmStarted"}},{"timestamp":1607901459795,"event":{"type":"TakerPaymentValidatedAndConfirmed"}},{"timestamp":1607901459843,"event":{"type":"TakerPaymentSpent","data":{"tx_hex":"0400008085202f8901f451f0c6de266d416a675609240d840e641f37604fe26720190199391b65013e00000000d8483045022100f8a8dade217e2595d3aaa287adc6cbf895b3d9c13f28aa707873943c1412c36d022053efe8c35fefbab2b298e0e4e8b93ad05b1d98d872b656616520dee15d79ea6801202e3d520b3d396cd2fc4aaac03257d13b2c82772ffe4479b7e0841987f8f673a7004c6b6304e7e3d65fb1752103ae3cc37d2a7cc9077fb5b1baa962d1539e1ffe5fb318c99dcba43059ed97900dac6782012088a9144a40a42a7d7192e5cbeaa3871f734612acfeaf76882103005e349c71a17334a3d7b712ebeb593c692e2401e611bbd829b6948c3acc15e5ac68ffffffff0187867112000000001976a914b86cb58669cc65e2f880e1df5d6e11c3dcb7230988ac1599d65f000000000000000000000000000000","tx_hash":"21cb40785f3e768c38c502be378448f33634430277360dc1c20fcdc238ebf806"}}},{"timestamp":1607901459850,"event":{"type":"TakerPaymentSpendConfirmStarted"}},{"timestamp":1607957899314,"event":{"type":"TakerPaymentSpendConfirmFailed","data":{"error":"maker_swap:714] !wait for taker payment spend confirmations: rpc_clients:123] Waited too long until 1607953464 for transaction Transaction { version: 4, n_time: None, overwintered: true, version_group_id: 2301567109, inputs: [TransactionInput { previous_output: OutPoint { hash: f451f0c6de266d416a675609240d840e641f37604fe26720190199391b65013e, index: 0 }, script_sig: 483045022100f8a8dade217e2595d3aaa287adc6cbf895b3d9c13f28aa707873943c1412c36d022053efe8c35fefbab2b298e0e4e8b93ad05b1d98d872b656616520dee15d79ea6801202e3d520b3d396cd2fc4aaac03257d13b2c82772ffe4479b7e0841987f8f673a7004c6b6304e7e3d65fb1752103ae3cc37d2a7cc9077fb5b1baa962d1539e1ffe5fb318c99dcba43059ed97900dac6782012088a9144a40a42a7d7192e5cbeaa3871f734612acfeaf76882103005e349c71a17334a3d7b712ebeb593c692e2401e611bbd829b6948c3acc15e5ac68, sequence: 4294967295, script_witness: [] }], outputs: [TransactionOutput { value: 309429895, script_pubkey: 76a914b86cb58669cc65e2f880e1df5d6e11c3dcb7230988ac }], lock_time: 1607899413, expiry_height: 0, shielded_spends: [], shielded_outputs: [], join_splits: [], value_balance: 0, join_split_pubkey: 0000000000000000000000000000000000000000000000000000000000000000, join_split_sig: 00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000, binding_sig: 00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000, zcash: true, str_d_zeel: None } to be confirmed 1 times"}}},{"timestamp":1607957899319,"event":{"type":"MakerPaymentWaitRefundStarted","data":{"wait_until":1607953464}}},{"timestamp":1607957899367,"event":{"type":"MakerPaymentRefundFailed","data":{"error":"maker_swap:746] !maker_coin.send_maker_refunds_payment: utxo_common:791] rpc_clients:1440] JsonRpcError { client_info: \"coin: EMC2\", request: JsonRpcRequest { jsonrpc: \"2.0\", id: \"8\", method: \"blockchain.transaction.broadcast\", params: [String(\"0100000001ffc1f16a31bb70935f76b663c12be98dfe7b51dc6676cad68e41b07c64c106aa00000000b6473044022029d1626dde413ecb7af09c1609a0f1f3791539aef1a5f972787db39c6b8178f302202052b6c37f2334cbee21dc8c6ceeb368cc0bb69ab254da3a8b48a27d4542d84b01514c6b6304c45dd75fb1752103005e349c71a17334a3d7b712ebeb593c692e2401e611bbd829b6948c3acc15e5ac6782012088a9144a40a42a7d7192e5cbeaa3871f734612acfeaf76882103ae3cc37d2a7cc9077fb5b1baa962d1539e1ffe5fb318c99dcba43059ed97900dac68feffffff0198592a93000000001976a914b86cb58669cc65e2f880e1df5d6e11c3dcb7230988ac7b6fd75f\")] }, error: Response(electrum2.cipig.net:10062, Object({\"code\": Number(1), \"message\": String(\"the transaction was rejected by network rules.\\n\\n18: bad-txns-inputs-spent\\n[0100000001ffc1f16a31bb70935f76b663c12be98dfe7b51dc6676cad68e41b07c64c106aa00000000b6473044022029d1626dde413ecb7af09c1609a0f1f3791539aef1a5f972787db39c6b8178f302202052b6c37f2334cbee21dc8c6ceeb368cc0bb69ab254da3a8b48a27d4542d84b01514c6b6304c45dd75fb1752103005e349c71a17334a3d7b712ebeb593c692e2401e611bbd829b6948c3acc15e5ac6782012088a9144a40a42a7d7192e5cbeaa3871f734612acfeaf76882103ae3cc37d2a7cc9077fb5b1baa962d1539e1ffe5fb318c99dcba43059ed97900dac68feffffff0198592a93000000001976a914b86cb58669cc65e2f880e1df5d6e11c3dcb7230988ac7b6fd75f]\")})) }"}}},{"timestamp":1607957899372,"event":{"type":"Finished"}}],"maker_amount":"24.69126200952912480678056188200573124484152642245967528226624133800833910867311611640128371388479323","maker_coin":"EMC2","taker_amount":"3.094308955034189920785740015052958239603540091262646506373605364479205057098914911707408875024042288","taker_coin":"KMD","gui":"AtomicDex Desktop 0.3.1-beta","mm_version":"2.1.2793_mm2.1_19701cc87_Windows_NT_Release","success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","MakerPaymentWaitConfirmFailed","TakerPaymentValidateFailed","TakerPaymentWaitConfirmFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentWaitRefundStarted","MakerPaymentRefunded","MakerPaymentRefundFailed"]}"#;
        let maker_saved_swap: MakerSavedSwap = json::from_str(maker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));

        static mut SEARCH_FOR_SWAP_TX_SPEND_MY_CALLED: bool = false;
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            unsafe { SEARCH_FOR_SWAP_TX_SPEND_MY_CALLED = true }
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                eth_tx_for_test().into(),
            ))))))
        });

        static mut SEARCH_FOR_SWAP_TX_SPEND_OTHER_CALLED: bool = false;
        TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
            unsafe { SEARCH_FOR_SWAP_TX_SPEND_OTHER_CALLED = true }
            MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
        });

        static mut SEND_MAKER_SPENDS_TAKER_PAYMENT_CALLED: bool = false;
        TestCoin::send_maker_spends_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            unsafe { SEND_MAKER_SPENDS_TAKER_PAYMENT_CALLED = true }
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();
        let expected = Ok(RecoveredSwap {
            coin: "ticker".into(),
            action: RecoveredSwapAction::SpentOtherPayment,
            transaction: eth_tx_for_test().into(),
        });
        assert_eq!(block_on(maker_swap.recover_funds()), expected);
        assert!(unsafe { SEARCH_FOR_SWAP_TX_SPEND_MY_CALLED });
        assert!(unsafe { SEARCH_FOR_SWAP_TX_SPEND_OTHER_CALLED });
        assert!(unsafe { SEND_MAKER_SPENDS_TAKER_PAYMENT_CALLED });
    }

    #[test]
    fn test_recover_funds_should_not_refund_on_the_successful_swap() {
        let maker_saved_json = r#"{"type":"Maker","uuid":"12456076-58dd-4772-9d88-167d5fa103d2","my_order_uuid":"5ae22bf5-09cf-4828-87a7-c3aa7339ba10","events":[{"timestamp":1631695364907,"event":{"type":"Started","data":{"taker_coin":"KMD","maker_coin":"TKL","taker":"2b20b92e19e9e11b07f8309cebb1fcd1cce1606be8ab0de2c1b91f979c937996","secret":"0000000000000000000000000000000000000000000000000000000000000000","secret_hash":"65a10bd6dbdf6ebf7ec1f3bfb7451cde0582f9cb","my_persistent_pub":"03789c206e830f9e0083571f79e80eb58601d37bde8abb0c380d81127613060b74","lock_duration":31200,"maker_amount":"500","taker_amount":"140.7","maker_payment_confirmations":1,"maker_payment_requires_nota":false,"taker_payment_confirmations":2,"taker_payment_requires_nota":true,"maker_payment_lock":1631757764,"uuid":"12456076-58dd-4772-9d88-167d5fa103d2","started_at":1631695364,"maker_coin_start_block":61066,"taker_coin_start_block":2569118,"maker_payment_trade_fee":{"coin":"TKL","amount":"0.00001","paid_from_trading_vol":false},"taker_payment_spend_trade_fee":{"coin":"KMD","amount":"0.00001","paid_from_trading_vol":true}}}},{"timestamp":1631695366908,"event":{"type":"Negotiated","data":{"taker_payment_locktime":1631726564,"taker_pubkey":"032b20b92e19e9e11b07f8309cebb1fcd1cce1606be8ab0de2c1b91f979c937996","maker_coin_swap_contract_addr":null,"taker_coin_swap_contract_addr":null}}},{"timestamp":1631695367917,"event":{"type":"TakerFeeValidated","data":{"tx_hex":"0400008085202f8901562fdec6bbdac4c5c3212394e1fd439d3647ff04bdd79d51b9bbf697c9a925e7000000006a473044022074c71fcdc12654e3aa01c780b10d6c84b1d6ba28f0db476010002a1ed00e75cf022018e115923b1c1b5e872893fd6a1f270c0e8e3e84a869181c349aa78553e1423b0121032b20b92e19e9e11b07f8309cebb1fcd1cce1606be8ab0de2c1b91f979c937996ffffffff0251adf800000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac72731e4c080000001976a914dc1bea5367613f189da622e9bc5bdb2d61667e5b88ac08aa4161000000000000000000000000000000","tx_hash":"f315170aba20ff4d432b8a2d0a8fa0211444c8d27b56fc0d4fc2058e9f3c6e08"}}},{"timestamp":1631695368024,"event":{"type":"MakerPaymentSent","data":{"tx_hex":"0400008085202f8901bc488c4e0f9a3fe9d7f5dbcc17f61e7711a75c7ed277843988f3be4d236b9a02020000006a473044022027ac57a4a34b0d8561afc1ad63f9e1fb271d58577a80f26ba519017d65d882f802200b5617f32427b86b423de6740cd134fdb8b86c511943e778c65781573224cf4a012103789c206e830f9e0083571f79e80eb58601d37bde8abb0c380d81127613060b74ffffffff0300743ba40b00000017a914022be92579878d04c80d128cdfdcba4ed29a9f9a870000000000000000166a1465a10bd6dbdf6ebf7ec1f3bfb7451cde0582f9cb6494f93503c801001976a914bde146a76acf122caf5e460d01ddaf3be714247e88ac07b24161000000000000000000000000000000","tx_hash":"8693723462ef5ee6c3014230fd4a4aefe6bcd0eaeb727e1e5b33fe1105e9f8ad"}}},{"timestamp":1631696319310,"event":{"type":"TakerPaymentReceived","data":{"tx_hex":"0400008085202f8901086e3c9f8e05c24f0dfc567bd2c8441421a08f0a2d8a2b434dff20ba0a1715f3010000006a47304402207190691940b4834394c2a9e08a32b775f1c62a47ab76737c96c08e2937173988022040229094d51acb3d948413c349e36795b888a9b425b29ed7a96ed8eb97407d050121032b20b92e19e9e11b07f8309cebb1fcd1cce1606be8ab0de2c1b91f979c937996ffffffff038029a3460300000017a9146d0db00d111fcd0b83505cb805a3255cbaa8c747870000000000000000166a1465a10bd6dbdf6ebf7ec1f3bfb7451cde0582f9cb0a467b05050000001976a914dc1bea5367613f189da622e9bc5bdb2d61667e5b88acbfad4161000000000000000000000000000000","tx_hash":"a9b97c4c12c8eb637a7016459de644eae9e307efd2d051601d7d9f615fd62461"}}},{"timestamp":1631696319310,"event":{"type":"TakerPaymentWaitConfirmStarted"}},{"timestamp":1631697459816,"event":{"type":"TakerPaymentValidatedAndConfirmed"}},{"timestamp":1631697459821,"event":{"type":"TakerPaymentSpent","data":{"tx_hex":"0400008085202f89016124d65f619f7d1d6051d0d2ef07e3e9ea44e69d4516707a63ebc8124c7cb9a900000000d84830450221008c50c144382346247d7052a32e12f4d839fa22c12064b199d589cc62ead00c99022017e88f543e181fd92ebf32e1313ca6fb12f93226fd294c808b0904601102424f012068e659c506d57d94369ca520158d641ea997b0db39fdafb1e59b07867ad4be9d004c6b6304e42b4261b17521032b20b92e19e9e11b07f8309cebb1fcd1cce1606be8ab0de2c1b91f979c937996ac6782012088a91465a10bd6dbdf6ebf7ec1f3bfb7451cde0582f9cb882103789c206e830f9e0083571f79e80eb58601d37bde8abb0c380d81127613060b74ac68ffffffff019825a346030000001976a914bde146a76acf122caf5e460d01ddaf3be714247e88ace42b4261000000000000000000000000000000","tx_hash":"8a6d65518d3a01f6f659f11e0667373052ebfc2e600f80c6592dec556bee4a39"}}},{"timestamp":1631697459822,"event":{"type":"TakerPaymentSpendConfirmStarted"}},{"timestamp":1631697489840,"event":{"type":"TakerPaymentSpendConfirmed"}},{"timestamp":1631697489841,"event":{"type":"Finished"}}],"maker_amount":"500","maker_coin":"TKL","taker_amount":"140.7","taker_coin":"KMD","gui":"TOKEL-IDO","mm_version":"41170748d","success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","MakerPaymentWaitConfirmFailed","TakerPaymentValidateFailed","TakerPaymentWaitConfirmFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentWaitRefundStarted","MakerPaymentRefunded","MakerPaymentRefundFailed"]}"#;
        let maker_saved_swap: MakerSavedSwap = json::from_str(maker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));

        static mut SEARCH_FOR_SWAP_TX_SPEND_MY_CALLED: bool = false;
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            unsafe { SEARCH_FOR_SWAP_TX_SPEND_MY_CALLED = true }
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                eth_tx_for_test().into(),
            ))))))
        });

        // The look of the confirmed claim (plan `legacy-claim-finality-and-fee-raise`, part 2) finds the claim with
        // the swap's secret, at the swap's count.
        static SEARCH_FOR_SWAP_TX_SPEND_OTHER_CALLS: AtomicUsize = AtomicUsize::new(0);
        TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
            SEARCH_FOR_SWAP_TX_SPEND_OTHER_CALLS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                eth_tx_for_test().into(),
            ))))))
        });
        TestCoin::extract_secret_from_spend.mock_safe(|_, _, _| {
            let secret = hex::decode("68e659c506d57d94369ca520158d641ea997b0db39fdafb1e59b07867ad4be9d").unwrap();
            MockResult::Return(Box::pin(futures::future::ready(Ok(secret))))
        });
        static READS: AtomicUsize = AtomicUsize::new(0);
        TestCoin::wait_for_confirmations.mock_safe(|_, _, confirmations, _, _, _| {
            assert_eq!(confirmations, 2, "the swap's taker-coin count");
            READS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(())))
        });

        static mut SEND_MAKER_REFUNDS_PAYMENT_CALLED: bool = false;
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            unsafe { SEND_MAKER_REFUNDS_PAYMENT_CALLED = true }
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();
        let err = block_on(maker_swap.recover_funds()).unwrap_err();
        assert!(
            err.contains("Taker payment spend transaction has been sent and confirmed"),
            "{err}"
        );
        assert!(unsafe { !SEARCH_FOR_SWAP_TX_SPEND_MY_CALLED });
        assert_eq!(SEARCH_FOR_SWAP_TX_SPEND_OTHER_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(READS.load(Ordering::SeqCst), 1);
        assert!(unsafe { !SEND_MAKER_REFUNDS_PAYMENT_CALLED });
    }

    /// A finished maker swap whose record holds the spend of the taker payment (`TakerPaymentSpent`) and not
    /// its confirmation (CRD ch.51 §51.6A, a swap with a sent spend).
    pub(super) const SAVED_WITH_SENT_TAKER_PAYMENT_SPEND: &str = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","TakerPaymentValidateFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentRefunded","MakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker_amount":"1","maker_coin":"BEER","maker_coin_start_block":154892,"maker_payment_confirmations":1,"maker_payment_lock":1563444026,"my_persistent_pub":"02631dcf1d4b1b693aa8c2751afc68e4794b1e5996566cfc701a663f8b7bbbe640","secret":"e1c9bd12a83f810813dc078ac398069b63d56bf1e94657def995c43cd1975302","started_at":1563428426,"taker":"031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3","taker_amount":"1","taker_coin":"ETOMIC","taker_coin_start_block":150282,"taker_payment_confirmations":1,"uuid":"983ce732-62a8-4a44-b4ac-7e4271adc977"},"type":"Started"},"timestamp":1563428426510},{"event":{"data":{"taker_payment_locktime":1563436226,"taker_pubkey":"02031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3"},"type":"Negotiated"},"timestamp":1563428466880},{"event":{"data":{"tx_hash":"32f5bec2106dd3778dc32e3d856398ed0fa10b71c688672906a4fa0345cc4135","tx_hex":"0400008085202f89015ba9c8f0aec5b409bc824bcddc1a5a40148d4bd065c10169249e44ec44d62db2010000006a473044022050a213db7486e34871b9e7ef850845d55e0d53431350c16fa14fb60b81b1858302204f1042761f84e5f8d22948358b3c4103861adf5293d1d9e7f58f3b7491470b19012102031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3ffffffff02bcf60100000000001976a914ca1e04745e8ca0c60d8c5881531d51bec470743f88ac764d12ac010000001976a91405aab5342166f8594baf17a7d9bef5d56744332788ac8806305d000000000000000000000000000000"},"type":"TakerFeeValidated"},"timestamp":1563428507723},{"event":{"data":{"tx_hash":"1619d10a51925d2f3d0ef92d81cb6449b77d5dbe1f3ef5e7ae6c8bc19080cb5a","tx_hex":"0400008085202f890176ead03820bc0c4e92dba39b5d7e7a1e176b165f6cfc7a5e2c000ed62e8a8134010000006b48304502210086ca9a6ea5e787f4c3001c4ddb7b2f4732d8bb2642e9e43d0f39df4b736a4aa402206dbd17753f728d70c9631b6c2d1bba125745a5bc9be6112febf0e0c8ada786b1012102631dcf1d4b1b693aa8c2751afc68e4794b1e5996566cfc701a663f8b7bbbe640ffffffff0200e1f5050000000017a91410503cfea67f03f025c5e1eeb18524464adf77ee877f360c18c00000001976a91464ae8510aac9546d5e7704e31ce177451386455588ac9b06305d000000000000000000000000000000"},"type":"MakerPaymentSent"},"timestamp":1563428512925},{"event":{"data":{"tx_hash":"ee8b904efdee0d3bf0215d14a236489cde0b0efa92f7fa49faaa5fd97ed38ac0","tx_hex":"0400008085202f89013541cc4503faa406296788c6710ba10fed9863853d2ec38d77d36d10c2bef532010000006b483045022100a32e290d3a047ad75a512f9fd581c561c5153aa1b6be2b36915a9dd452cd0d4102204d1838b3cd15698ab424d15651d50983f0196e59b0b34abaad9cb792c97b527a012102031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3ffffffff0200e1f5050000000017a91424fc6f967eaa2751adbeb42a97c3497fbd9ddcce878e681ca6010000001976a91405aab5342166f8594baf17a7d9bef5d56744332788acbf06305d000000000000000000000000000000"},"type":"TakerPaymentReceived"},"timestamp":1563428664418},{"event":{"type":"TakerPaymentWaitConfirmStarted"},"timestamp":1563428664420},{"event":{"type":"TakerPaymentValidatedAndConfirmed"},"timestamp":1563428664824},{"event":{"data":{"tx_hash":"8b48d7452a2a1c6b1128aa83ab946e5a624037c5327b527b18c3dcadb404f139","tx_hex":"0400008085202f8901c08ad37ed95faafa49faf792fa0e0bde9c4836a2145d21f03b0deefd4e908bee00000000d747304402206ac1f2b5b856b86585b4d2147309e3a7ef9dd4c35ffd85a49c409a4acd11602902204be03e2114888fae460eaf99675bae0c834ff80be8531a5bd30ee14baf0a52e30120e1c9bd12a83f810813dc078ac398069b63d56bf1e94657def995c43cd1975302004c6b6304c224305db1752102031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3ac6782012088a9143501575fb9a12a689bb94adad33cc78c13b0688c882102631dcf1d4b1b693aa8c2751afc68e4794b1e5996566cfc701a663f8b7bbbe640ac68ffffffff0118ddf505000000001976a91464ae8510aac9546d5e7704e31ce177451386455588ac28f92f5d000000000000000000000000000000"},"type":"TakerPaymentSpent"},"timestamp":1563428666150},{"event":{"type":"Finished"},"timestamp":1563428666152}],"my_info":{"my_amount":"1","my_coin":"BEER","other_amount":"1","other_coin":"ETOMIC","started_at":1563428426},"success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"type":"Maker","uuid":"983ce732-62a8-4a44-b4ac-7e4271adc977"}"#;

    fn maker_swap_with_sent_taker_payment_spend() -> MakerSwap {
        let maker_saved_swap: MakerSavedSwap = json::from_str(SAVED_WITH_SENT_TAKER_PAYMENT_SPEND).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));

        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();
        assert!(maker_swap.r().taker_payment_spend.is_some());
        assert!(!maker_swap.r().taker_payment_spend_confirmed);
        maker_swap
    }

    /// The maker payment is unspent on the chain. A refund transaction and the refund gate are recorded when
    /// they are reached.
    fn mock_unspent_maker_payment(refund_built: &'static AtomicBool, gate_asked: &'static AtomicBool) {
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        TestCoin::refund_gate_closed_note.mock_safe(move |_, _| {
            gate_asked.store(true, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(None)))
        });
        TestCoin::send_maker_refunds_payment.mock_safe(move |_, _, _, _, _, _, _| {
            refund_built.store(true, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
    }

    const SENT_SPEND_REFUSAL: &str =
        "Taker payment spend transaction has been sent, the maker payment belongs to the taker and is not refunded";

    /// T32 item 7: the maker payment is unspent and the refund time has passed.
    #[test]
    fn test_recover_funds_sent_spend_unspent_maker_payment_after_the_lock_is_not_refunded() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        static GATE_ASKED: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_sent_taker_payment_spend();
        assert!(maker_swap.r().data.maker_payment_lock + 3700 < now_ms() / 1000);
        mock_unspent_maker_payment(&REFUND_BUILT, &GATE_ASKED);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        mock_taker_payment_search(|| Ok(None), &SEARCHES);
        let lock_before = maker_swap.r().data.maker_payment_lock;

        let err = block_on(maker_swap.recover_funds()).expect_err("Expected an error");
        assert!(err.contains(SENT_SPEND_REFUSAL), "{err}");
        assert!(!err.contains("Too early to refund"), "{err}");
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
        assert!(!GATE_ASKED.load(Ordering::SeqCst));
        // R76: the record is as it was.
        assert_eq!(maker_swap.r().data.maker_payment_lock, lock_before);
        assert!(maker_swap.r().taker_payment_spend.is_some());
        assert!(!maker_swap.r().taker_payment_spend_confirmed);
        assert!(maker_swap.r().maker_payment_refund.is_none());
    }

    /// T32 item 8: the maker payment is unspent and the refund time has not passed; the answer is the same
    /// refusal, not the refund-time one.
    #[test]
    fn test_recover_funds_sent_spend_unspent_maker_payment_before_the_lock_gets_the_same_refusal() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        static GATE_ASKED: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_sent_taker_payment_spend();
        maker_swap.w().data.maker_payment_lock = now_ms() / 1000 + 100_000;
        mock_unspent_maker_payment(&REFUND_BUILT, &GATE_ASKED);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        mock_taker_payment_search(|| Ok(None), &SEARCHES);

        let err = block_on(maker_swap.recover_funds()).expect_err("Expected an error");
        assert!(err.contains(SENT_SPEND_REFUSAL), "{err}");
        assert!(!err.contains("Too early to refund"), "{err}");
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
        assert!(!GATE_ASKED.load(Ordering::SeqCst));
    }

    /// T32 item 9: the maker payment is spent and the taker payment is not; the call spends the taker payment.
    #[test]
    fn test_recover_funds_sent_spend_spent_maker_payment_still_spends_the_unspent_taker_payment() {
        static SPEND_BUILT: AtomicBool = AtomicBool::new(false);
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_sent_taker_payment_spend();
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                eth_tx_for_test().into(),
            ))))))
        });
        TestCoin::search_for_swap_tx_spend_other
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        TestCoin::send_maker_spends_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SPEND_BUILT.store(true, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            REFUND_BUILT.store(true, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let expected = Ok(RecoveredSwap {
            coin: "ticker".into(),
            action: RecoveredSwapAction::SpentOtherPayment,
            transaction: eth_tx_for_test().into(),
        });
        assert_eq!(block_on(maker_swap.recover_funds()), expected);
        assert!(SPEND_BUILT.load(Ordering::SeqCst));
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
    }

    /// T32 item 10: the maker payment is spent and the taker payment is already spent; nothing is built.
    #[test]
    fn test_recover_funds_sent_spend_spent_maker_payment_and_spent_taker_payment_builds_nothing() {
        static SPEND_BUILT: AtomicBool = AtomicBool::new(false);
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_sent_taker_payment_spend();
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                eth_tx_for_test().into(),
            ))))))
        });
        TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                eth_tx_for_test().into(),
            ))))))
        });
        TestCoin::send_maker_spends_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SPEND_BUILT.store(true, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            REFUND_BUILT.store(true, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let err = block_on(maker_swap.recover_funds()).expect_err("Expected an error");
        assert!(err.contains("Taker payment was already spent"), "{err}");
        assert!(!SPEND_BUILT.load(Ordering::SeqCst));
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
    }

    /// T32 item 11: the maker payment is refunded on the chain; the answer is that of a swap without a spend.
    #[test]
    fn test_recover_funds_sent_spend_refunded_maker_payment_is_refused_as_already_refunded() {
        static SPEND_BUILT: AtomicBool = AtomicBool::new(false);
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_sent_taker_payment_spend();
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Refunded(
                eth_tx_for_test().into(),
            ))))))
        });
        TestCoin::send_maker_spends_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            SPEND_BUILT.store(true, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            REFUND_BUILT.store(true, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(eth_tx_for_test().into())))
        });

        let err = block_on(maker_swap.recover_funds()).expect_err("Expected an error");
        assert!(err.contains("Maker payment was already refunded"), "{err}");
        assert!(!err.contains(SENT_SPEND_REFUSAL), "{err}");
        assert!(!SPEND_BUILT.load(Ordering::SeqCst));
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
    }

    /// The recovery of a maker swap whose record holds the sent spend, the maker payment unspent, with the taker
    /// chain answering `search` and its confirmation check answering `confirm` (CRD ch.51 R83).
    fn recover_after_lost_claim(
        maker_swap: &MakerSwap,
        search: fn() -> Result<Option<FoundSwapTxSpend>, String>,
        confirm: fn() -> Result<(), String>,
        refund_built: &'static AtomicBool,
    ) -> Result<RecoveredSwap, String> {
        static GATE_ASKED: AtomicBool = AtomicBool::new(false);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static CHECKS: AtomicUsize = AtomicUsize::new(0);
        mock_unspent_maker_payment(refund_built, &GATE_ASKED);
        mock_taker_payment_search(search, &SEARCHES);
        mock_spend_confirmation(confirm, &CHECKS);
        block_on(maker_swap.recover_funds())
    }

    fn assert_record_unchanged_by_refusal(maker_swap: &MakerSwap) {
        // R76: a refusal writes no event, no status and no recoverable flag.
        assert!(maker_swap.r().taker_payment_spend.is_some());
        assert!(!maker_swap.r().taker_payment_spend_confirmed);
        assert!(maker_swap.r().maker_payment_refund.is_none());
        assert!(maker_swap.finished_at.load(Ordering::Relaxed) != 0);
    }

    /// R83 item 1: the taker's refund of the taker payment is found with a confirmation; the maker payment is
    /// refunded.
    #[test]
    fn test_recover_funds_lost_claim_taker_refund_confirmed_refunds_the_maker_payment() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_sent_taker_payment_spend();
        let result = recover_after_lost_claim(
            &maker_swap,
            || Ok(Some(FoundSwapTxSpend::Refunded(eth_tx_for_test().into()))),
            || Ok(()),
            &REFUND_BUILT,
        );
        let expected = Ok(RecoveredSwap {
            coin: "ticker".into(),
            action: RecoveredSwapAction::RefundedMyPayment,
            transaction: eth_tx_for_test().into(),
        });
        assert_eq!(result, expected);
        assert!(REFUND_BUILT.load(Ordering::SeqCst));
    }

    /// R83 item 1, the confirmation of the found refund fails: nothing is built.
    #[test]
    fn test_recover_funds_lost_claim_taker_refund_unconfirmed_is_refused() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_sent_taker_payment_spend();
        let err = recover_after_lost_claim(
            &maker_swap,
            || Ok(Some(FoundSwapTxSpend::Refunded(eth_tx_for_test().into()))),
            || Err("not confirmed".to_owned()),
            &REFUND_BUILT,
        )
        .expect_err("Expected an error");
        assert!(err.contains("could not be determined"), "{err}");
        assert!(err.contains("not confirmed"), "{err}");
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
        assert_record_unchanged_by_refusal(&maker_swap);
    }

    /// R83 item 2: our own confirmed claim is found; the R75 item 2 refusal, unchanged.
    #[test]
    fn test_recover_funds_lost_claim_own_confirmed_spend_keeps_the_sent_spend_refusal() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_sent_taker_payment_spend();
        let err = recover_after_lost_claim(
            &maker_swap,
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            || Ok(()),
            &REFUND_BUILT,
        )
        .expect_err("Expected an error");
        assert!(err.contains(SENT_SPEND_REFUSAL), "{err}");
        assert!(!err.contains("still unspent"), "{err}");
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
        assert_record_unchanged_by_refusal(&maker_swap);
    }

    /// R83 item 3: our claim is found without a confirmation.
    #[test]
    fn test_recover_funds_lost_claim_own_unconfirmed_spend_is_refused_naming_the_reason() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_sent_taker_payment_spend();
        let err = recover_after_lost_claim(
            &maker_swap,
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            || Err("not confirmed".to_owned()),
            &REFUND_BUILT,
        )
        .expect_err("Expected an error");
        assert!(err.contains("found but not confirmed"), "{err}");
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
        assert_record_unchanged_by_refusal(&maker_swap);
    }

    /// The claim is read from the HTLC record: the recovery counts it as the confirmed claim without a confirmation
    /// read, so the refusal is that of a claim that was sent, not the one of a claim found and not confirmed.
    #[test]
    fn test_recover_funds_lost_claim_read_from_the_htlc_record_is_final_without_a_confirmation() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_sent_taker_payment_spend();
        let err = recover_after_lost_claim(
            &maker_swap,
            || {
                Ok(Some(FoundSwapTxSpend::Spent(
                    coins::tendermint::CosmosTransaction::claim_from_record(vec![1, 2, 3], vec![4]).into(),
                )))
            },
            || Err("not confirmed".to_owned()),
            &REFUND_BUILT,
        )
        .expect_err("Expected an error");
        assert!(err.contains(SENT_SPEND_REFUSAL), "{err}");
        assert!(!err.contains("found but not confirmed"), "{err}");
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
        assert_record_unchanged_by_refusal(&maker_swap);
    }

    /// R83 item 4: nothing spent the taker payment; the refusal says to repeat the call.
    #[test]
    fn test_recover_funds_lost_claim_unspent_taker_payment_is_refused_with_a_repeat_note() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_sent_taker_payment_spend();
        let err = recover_after_lost_claim(&maker_swap, || Ok(None), || Ok(()), &REFUND_BUILT)
            .expect_err("Expected an error");
        assert!(err.contains(SENT_SPEND_REFUSAL), "{err}");
        assert!(err.contains("still unspent"), "{err}");
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
        assert_record_unchanged_by_refusal(&maker_swap);
    }

    /// R83 item 3, the search fails: the state cannot be determined, nothing is built.
    #[test]
    fn test_recover_funds_lost_claim_failed_taker_search_is_refused_as_undetermined() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_sent_taker_payment_spend();
        let err = recover_after_lost_claim(&maker_swap, || Err("backend down".to_owned()), || Ok(()), &REFUND_BUILT)
            .expect_err("Expected an error");
        assert!(err.contains("could not be determined"), "{err}");
        assert!(err.contains("backend down"), "{err}");
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
        assert_record_unchanged_by_refusal(&maker_swap);
    }

    /// A completed swap whose claim is found with the swap's secret at the swap's count refuses as before, after
    /// one look at the taker payment and one read of the claim (plan `legacy-claim-finality-and-fee-raise`, part 2).
    #[test]
    fn test_recover_funds_lost_claim_completed_swap_refuses_after_finding_its_claim() {
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static CHECKS: AtomicUsize = AtomicUsize::new(0);
        let maker_swap = maker_swap_with_sent_taker_payment_spend();
        maker_swap.w().taker_payment_spend_confirmed = true;
        mock_taker_payment_search(
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            &SEARCHES,
        );
        let secret = maker_swap.r().data.secret.0.to_vec();
        TestCoin::extract_secret_from_spend
            .mock_safe(move |_, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(secret.clone())))));
        mock_spend_confirmation(|| Ok(()), &CHECKS);
        let err = block_on(maker_swap.recover_funds()).expect_err("Expected an error");
        assert!(
            err.contains("Taker payment spend transaction has been sent and confirmed"),
            "{err}"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 1);
        assert_eq!(CHECKS.load(Ordering::SeqCst), 1);
    }

    /// The look at the taker payment comes first; the refund-time check after it is as before.
    #[test]
    fn test_recover_funds_lost_claim_taker_refund_confirmed_before_the_lock_is_too_early() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_sent_taker_payment_spend();
        maker_swap.w().data.maker_payment_lock = now_ms() / 1000 + 100_000;
        let err = recover_after_lost_claim(
            &maker_swap,
            || Ok(Some(FoundSwapTxSpend::Refunded(eth_tx_for_test().into()))),
            || Ok(()),
            &REFUND_BUILT,
        )
        .expect_err("Expected an error");
        assert!(err.contains("Too early to refund"), "{err}");
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
    }

    /// The saved swap with the sent spend, the log restored with the claim call having failed instead
    /// (`TakerPaymentSpendFailed`, no `TakerPaymentSpent`); the flag is set by the replay (CRD ch.51 R84).
    fn maker_swap_with_failed_claim_call(claim_step_reached: bool) -> MakerSwap {
        let mut saved: MakerSavedSwap = json::from_str(SAVED_WITH_SENT_TAKER_PAYMENT_SPEND).unwrap();
        for saved_event in saved.events.iter_mut() {
            match &saved_event.event {
                MakerSwapEvent::TakerPaymentSpent(_) if claim_step_reached => saved_event.event = spend_failed_event(),
                MakerSwapEvent::TakerPaymentSpent(_) => {
                    saved_event.event = MakerSwapEvent::TakerPaymentValidatedAndConfirmed
                },
                _ => (),
            }
        }
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);
        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            MmCoinEnum::Test(TestCoin::default()),
            MmCoinEnum::Test(TestCoin::default()),
            crate::mm2::lp_swap::recorded_by_maker(saved, &ctx),
        )
        .unwrap();
        assert!(maker_swap.r().taker_payment_spend.is_none());
        assert_eq!(
            maker_swap.taker_payment_spend_attempted.load(Ordering::Relaxed),
            claim_step_reached
        );
        maker_swap
    }

    fn assert_record_unchanged_by_claim_look_refusal(maker_swap: &MakerSwap) {
        assert!(maker_swap.r().taker_payment_spend.is_none());
        assert!(maker_swap.r().maker_payment_refund.is_none());
    }

    /// R84 item 1: the claim is found with a confirmation; the refund is refused.
    #[test]
    fn test_recover_funds_failed_claim_call_confirmed_own_claim_is_refused() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_failed_claim_call(true);
        let err = recover_after_lost_claim(
            &maker_swap,
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            || Ok(()),
            &REFUND_BUILT,
        )
        .expect_err("Expected an error");
        assert!(
            err.contains("The claim of the taker payment on ticker is on the chain, the maker payment on ticker belongs to the taker and is not refunded"),
            "{err}"
        );
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
        assert_record_unchanged_by_claim_look_refusal(&maker_swap);
    }

    /// R84 item 2: the claim is found, its confirmation fails.
    #[test]
    fn test_recover_funds_failed_claim_call_unconfirmed_own_claim_is_refused() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_failed_claim_call(true);
        let err = recover_after_lost_claim(
            &maker_swap,
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            || Err("not mined".to_owned()),
            &REFUND_BUILT,
        )
        .expect_err("Expected an error");
        assert!(err.contains("found but not confirmed"), "{err}");
        assert!(err.contains("not mined"), "{err}");
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
        assert_record_unchanged_by_claim_look_refusal(&maker_swap);
    }

    /// R84 item 2, the search fails.
    #[test]
    fn test_recover_funds_failed_claim_call_failed_taker_search_is_refused_as_undetermined() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_failed_claim_call(true);
        let err = recover_after_lost_claim(&maker_swap, || Err("backend down".to_owned()), || Ok(()), &REFUND_BUILT)
            .expect_err("Expected an error");
        assert!(err.contains("could not be determined"), "{err}");
        assert!(err.contains("backend down"), "{err}");
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
        assert_record_unchanged_by_claim_look_refusal(&maker_swap);
    }

    /// R84 item 3: the taker's refund is found and confirmed; the maker payment is refunded.
    #[test]
    fn test_recover_funds_failed_claim_call_taker_refund_confirmed_refunds_the_maker_payment() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_failed_claim_call(true);
        let result = recover_after_lost_claim(
            &maker_swap,
            || Ok(Some(FoundSwapTxSpend::Refunded(eth_tx_for_test().into()))),
            || Ok(()),
            &REFUND_BUILT,
        );
        let expected = Ok(RecoveredSwap {
            coin: "ticker".into(),
            action: RecoveredSwapAction::RefundedMyPayment,
            transaction: eth_tx_for_test().into(),
        });
        assert_eq!(result, expected);
        assert!(REFUND_BUILT.load(Ordering::SeqCst));
    }

    /// R84 item 3: nothing spent the taker payment; the maker payment is refunded after the lock.
    #[test]
    fn test_recover_funds_failed_claim_call_unspent_taker_payment_refunds_the_maker_payment() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_failed_claim_call(true);
        let result = recover_after_lost_claim(&maker_swap, || Ok(None), || Ok(()), &REFUND_BUILT);
        let expected = Ok(RecoveredSwap {
            coin: "ticker".into(),
            action: RecoveredSwapAction::RefundedMyPayment,
            transaction: eth_tx_for_test().into(),
        });
        assert_eq!(result, expected);
        assert!(REFUND_BUILT.load(Ordering::SeqCst));
    }

    /// R84 item 3: before the lock the existing too-early check answers and nothing is built.
    #[test]
    fn test_recover_funds_failed_claim_call_unspent_taker_payment_before_the_lock_is_too_early() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        let maker_swap = maker_swap_with_failed_claim_call(true);
        maker_swap.w().data.maker_payment_lock = now_ms() / 1000 + 100_000;
        let err = recover_after_lost_claim(&maker_swap, || Ok(None), || Ok(()), &REFUND_BUILT)
            .expect_err("Expected an error");
        assert!(err.contains("Too early to refund"), "{err}");
        assert!(!REFUND_BUILT.load(Ordering::SeqCst));
    }

    /// R84: a swap that did not reach the claim step makes no search of the taker payment.
    #[test]
    fn test_recover_funds_claim_step_not_reached_makes_no_taker_payment_search() {
        static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
        static GATE_ASKED: AtomicBool = AtomicBool::new(false);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        let maker_swap = maker_swap_with_failed_claim_call(false);
        mock_unspent_maker_payment(&REFUND_BUILT, &GATE_ASKED);
        mock_taker_payment_search(
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            &SEARCHES,
        );
        let result = block_on(maker_swap.recover_funds());
        assert_eq!(result.map(|r| r.action), Ok(RecoveredSwapAction::RefundedMyPayment));
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 0);
        assert!(REFUND_BUILT.load(Ordering::SeqCst));
    }

    #[test]
    fn swap_must_not_lock_funds_by_default() {
        use crate::mm2::lp_swap::get_locked_amount;

        let maker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","TakerPaymentValidateFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentRefunded","MakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker_amount":"3.54932734","maker_coin":"KMD","maker_coin_start_block":1452970,"maker_payment_confirmations":1,"maker_payment_lock":1563759539,"my_persistent_pub":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret":"0000000000000000000000000000000000000000000000000000000000000000","started_at":1563743939,"taker":"101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9","taker_amount":"0.02004833998671660000000000","taker_coin":"ETH","taker_coin_start_block":8196380,"taker_payment_confirmations":1,"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"},"type":"Started"},"timestamp":1563743939211},{"event":{"data":{"taker_payment_locktime":1563751737,"taker_pubkey":"03101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9"},"type":"Negotiated"},"timestamp":1563743979835},{"event":{"data":{"tx_hash":"a59203eb2328827de00bed699a29389792906e4f39fdea145eb40dc6b3821bd6","tx_hex":"f8690284ee6b280082520894d8997941dd1346e9231118d5685d866294f59e5b865af3107a4000801ca0743d2b7c9fad65805d882179062012261be328d7628ae12ee08eff8d7657d993a07eecbd051f49d35279416778faa4664962726d516ce65e18755c9b9406a9c2fd"},"type":"TakerFeeValidated"},"timestamp":1563744052878}],"success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"}"#;
        let maker_saved_swap: MakerSavedSwap = json::from_str(maker_saved_json).unwrap();
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        let maker_coin = MmCoinEnum::Test(TestCoin::default());
        let taker_coin = MmCoinEnum::Test(TestCoin::default());
        let (_maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();

        let actual = get_locked_amount(&ctx, "ticker");
        assert_eq!(actual, MmNumber::from(0));
    }

    #[test]
    fn test_recheck_swap_contract_address_if_none() {
        // swap file contains neither maker_coin_swap_contract_address nor taker_coin_swap_contract_address
        let maker_saved_json = r#"{"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","TakerPaymentValidateFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentRefunded","MakerPaymentRefundFailed"],"events":[{"event":{"data":{"lock_duration":7800,"maker_amount":"3.54932734","maker_coin":"KMD","maker_coin_start_block":1452970,"maker_payment_confirmations":1,"maker_payment_lock":1563759539,"my_persistent_pub":"031bb83b58ec130e28e0a6d5d2acf2eb01b0d3f1670e021d47d31db8a858219da8","secret":"0000000000000000000000000000000000000000000000000000000000000000","started_at":1563743939,"taker":"101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9","taker_amount":"0.02004833998671660000000000","taker_coin":"ETH","taker_coin_start_block":8196380,"taker_payment_confirmations":1,"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"},"type":"Started"},"timestamp":1563743939211},{"event":{"data":{"taker_payment_locktime":1563751737,"taker_pubkey":"03101ace6b08605b9424b0582b5cce044b70a3c8d8d10cb2965e039b0967ae92b9"},"type":"Negotiated"},"timestamp":1563743979835},{"event":{"data":{"tx_hash":"a59203eb2328827de00bed699a29389792906e4f39fdea145eb40dc6b3821bd6","tx_hex":"f8690284ee6b280082520894d8997941dd1346e9231118d5685d866294f59e5b865af3107a4000801ca0743d2b7c9fad65805d882179062012261be328d7628ae12ee08eff8d7657d993a07eecbd051f49d35279416778faa4664962726d516ce65e18755c9b9406a9c2fd"},"type":"TakerFeeValidated"},"timestamp":1563744052878}],"success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"uuid":"3447b727-fe93-4357-8e5a-8cf2699b7e86"}"#;
        let maker_saved_swap: MakerSavedSwap = json::from_str(maker_saved_json).unwrap();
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
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();

        assert_eq!(unsafe { SWAP_CONTRACT_ADDRESS_CALLED }, 2);
        assert_eq!(
            maker_swap.r().data.maker_coin_swap_contract_address,
            Some(BytesJson::default())
        );
        assert_eq!(
            maker_swap.r().data.taker_coin_swap_contract_address,
            Some(BytesJson::default())
        );
    }

    /// The record of a finished maker swap as an old build wrote it (`mm_version` 1a6082121). It has no per-swap
    /// key, and of the two swap contract addresses only that of the maker coin.
    const SAVED_WITH_ONE_SWAP_CONTRACT_ADDRESS: &str = r#"{"type":"Maker","uuid":"c52659d7-4e13-41f5-9c1a-30cc2f646033","events":[{"timestamp":1608541830095,"event":{"type":"Started","data":{"taker_coin":"JST","maker_coin":"ETH","taker":"031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3","secret":"dc45c1d22028970d8d30d1ddacbfc50eb92403b0d6076c94f2216c4c44512b41","secret_hash":"943e11f7c74e2d6493ef8ad01a06ef2ce9bd1fb3","my_persistent_pub":"03c6a78589e18b482aea046975e6d0acbdea7bf7dbf04d9d5bd67fda917815e3ed","lock_duration":7800,"maker_amount":"0.1","taker_amount":"0.1","maker_payment_confirmations":1,"maker_payment_requires_nota":false,"taker_payment_confirmations":1,"taker_payment_requires_nota":false,"maker_payment_lock":1608557429,"uuid":"c52659d7-4e13-41f5-9c1a-30cc2f646033","started_at":1608541829,"maker_coin_start_block":14353,"taker_coin_start_block":14353,"maker_coin_swap_contract_address":"a09ad3cd7e96586ebd05a2607ee56b56fb2db8fd"}}},{"timestamp":1608541830399,"event":{"type":"Negotiated","data":{"taker_payment_locktime":1608549629,"taker_pubkey":"02031d4256c4bc9f99ac88bf3dba21773132281f65f9bf23a59928bce08961e2f3"}}},{"timestamp":1608541831810,"event":{"type":"TakerFeeValidated","data":{"tx_hex":"f8a7821fb58083033450942b294f029fde858b2c62184e8390591755521d8e80b844a9059cbb000000000000000000000000d8997941dd1346e9231118d5685d866294f59e5b0000000000000000000000000000000000000000000000000000750d557426e01ba06ddad2dfe6933b8d70d5739beb3005c8f367bc72eac4e5609b81c2f8e5843cd9a07fa695cc42f8c6b6a7b10f6ae9e4dca3e750e37f64a85b54dec736236790f05e","tx_hash":"b13c3428f70b46d8c1d7f5863af020a27c380a8ede0927554beabf234998bcc8"}}},{"timestamp":1608541832884,"event":{"type":"MakerPaymentSent","data":{"tx_hex":"f8ef82021980830249f094a09ad3cd7e96586ebd05a2607ee56b56fb2db8fd88016345785d8a0000b884152cf3af7c7ce37fac65bd995eae3d58ccdc367d79f3a10e6ca55f609e6dcefac960982b000000000000000000000000bab36286672fbdc7b250804bf6d14be0df69fa29943e11f7c74e2d6493ef8ad01a06ef2ce9bd1fb3000000000000000000000000000000000000000000000000000000000000000000000000000000005fe0a3751ca03ab6306b8b8875c7d2cbaa71a3991eb8e7ae44e192dc9974cecc1f9dcfe5e4d6a04ec2808db06fe7b246134997fcce81ca201ced1257f1f8e93cacadd6554ca653","tx_hash":"ceba36dff0b2c7aec69cb2d5be7055858e09889959ba63f7957b45a15dceade4"}}},{"timestamp":1608541835207,"event":{"type":"TakerPaymentReceived","data":{"tx_hex":"f90127821fb680830249f094a09ad3cd7e96586ebd05a2607ee56b56fb2db8fd80b8c49b415b2a64bdf61f195a1767f547bb0886ed697f3c1a063ce928ff9a47222c0b5d099200000000000000000000000000000000000000000000000000016345785d8a00000000000000000000000000002b294f029fde858b2c62184e8390591755521d8e0000000000000000000000004b2d0d6c2c785217457b69b922a2a9cea98f71e9943e11f7c74e2d6493ef8ad01a06ef2ce9bd1fb3000000000000000000000000000000000000000000000000000000000000000000000000000000005fe084fd1ba0a5b6ef54217c5a03a588d01410ef1187ce6107bdb075306ced06a06e25a50984a03f541f1f392079ae2590d0f48f2065f8721a8b46c44a060ae53f00bfb5160118","tx_hash":"1247a1be3da89f3612ca33d83d493808388775e2897036f640c0efe69c3b162f"}}},{"timestamp":1608541835208,"event":{"type":"TakerPaymentWaitConfirmStarted"}},{"timestamp":1608541836196,"event":{"type":"TakerPaymentValidatedAndConfirmed"}},{"timestamp":1608541837173,"event":{"type":"TakerPaymentSpent","data":{"tx_hex":"f9010782021a80830249f094a09ad3cd7e96586ebd05a2607ee56b56fb2db8fd80b8a402ed292b64bdf61f195a1767f547bb0886ed697f3c1a063ce928ff9a47222c0b5d099200000000000000000000000000000000000000000000000000016345785d8a0000dc45c1d22028970d8d30d1ddacbfc50eb92403b0d6076c94f2216c4c44512b410000000000000000000000002b294f029fde858b2c62184e8390591755521d8e000000000000000000000000bab36286672fbdc7b250804bf6d14be0df69fa291ba053af89feb4ab066b26e76de9788c85ec1bf14ae6dcbdd7ff53e561e48e1b822ca043796d45bd4233500a120a1571b3fee95a34e8cc6b616c69552da4352c0d8e39","tx_hash":"d9a839c6eead3fbf538eca0a4ec39e28647104920a5c8b9c107524287dd90165"}}},{"timestamp":1608541837175,"event":{"type":"TakerPaymentSpendConfirmStarted"}},{"timestamp":1608541837612,"event":{"type":"TakerPaymentSpendConfirmed"}},{"timestamp":1608541837614,"event":{"type":"Finished"}}],"maker_amount":"0.1","maker_coin":"ETH","taker_amount":"0.1","taker_coin":"JST","gui":"nogui","mm_version":"1a6082121","success_events":["Started","Negotiated","TakerFeeValidated","MakerPaymentSent","TakerPaymentReceived","TakerPaymentWaitConfirmStarted","TakerPaymentValidatedAndConfirmed","TakerPaymentSpent","TakerPaymentSpendConfirmStarted","TakerPaymentSpendConfirmed","Finished"],"error_events":["StartFailed","NegotiateFailed","TakerFeeValidateFailed","MakerPaymentTransactionFailed","MakerPaymentDataSendFailed","MakerPaymentWaitConfirmFailed","TakerPaymentValidateFailed","TakerPaymentWaitConfirmFailed","TakerPaymentSpendFailed","TakerPaymentSpendConfirmFailed","MakerPaymentWaitRefundStarted","MakerPaymentRefunded","MakerPaymentRefundFailed"]}"#;

    /// The record of a maker swap that an old build wrote is redacted when it is loaded for an answer: the secret
    /// and the taker's public key are zeroed, the record holds no per-swap key, and everything else is the old
    /// record.
    #[test]
    fn an_old_maker_record_is_redacted_on_load() {
        use crate::mm2::lp_swap::swap_rpc::terminal_report_tests::{assert_old_record_is_redacted_on_load, Role};

        assert_old_record_is_redacted_on_load(SAVED_WITH_ONE_SWAP_CONTRACT_ADDRESS, Role::Maker);
    }

    #[test]
    fn test_recheck_only_one_swap_contract_address() {
        // swap file contains only maker_coin_swap_contract_address
        let maker_saved_swap: MakerSavedSwap = json::from_str(SAVED_WITH_ONE_SWAP_CONTRACT_ADDRESS).unwrap();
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
        let (maker_swap, _) = MakerSwap::load_from_saved(
            ctx.clone(),
            maker_coin,
            taker_coin,
            crate::mm2::lp_swap::recorded_by_maker(maker_saved_swap, &ctx),
        )
        .unwrap();

        assert_eq!(unsafe { SWAP_CONTRACT_ADDRESS_CALLED }, 1);
        let expected_addr = addr_from_str("0xa09ad3cd7e96586ebd05a2607ee56b56fb2db8fd").unwrap();
        let expected = BytesJson::from(&expected_addr.0[..]);
        assert_eq!(maker_swap.r().data.maker_coin_swap_contract_address, Some(expected));
        assert_eq!(
            maker_swap.r().data.taker_coin_swap_contract_address,
            Some(BytesJson::default())
        );
    }

    #[test]
    fn test_maker_swap_event_should_ban() {
        let event = MakerSwapEvent::TakerPaymentWaitConfirmFailed("err".into());
        assert!(!event.should_ban_taker());

        let event = MakerSwapEvent::MakerPaymentWaitConfirmFailed("err".into());
        assert!(!event.should_ban_taker());

        let event = MakerSwapEvent::TakerFeeValidateFailed("err".into());
        assert!(event.should_ban_taker());

        let event = MakerSwapEvent::TakerPaymentValidateFailed("err".into());
        assert!(event.should_ban_taker());
    }

    /// A 33-byte field in the form ch.51 R64 dictates for an ed25519 chain:
    /// the 32 native bytes first, the final byte zero.
    fn ed25519_wire_pubkey() -> H264 {
        let mut field = [0u8; SWAP_WIRE_PUBKEY_LEN];
        field[..32].copy_from_slice(&[7u8; 32]);
        H264::from(&field[..])
    }

    /// A maker swap of its own node whose start step fails, run as `run_maker_swap` runs its loop (the run itself
    /// needs the peer-to-peer context of a whole node, so the loop is driven here in its order: the step, the
    /// decision, the save and the apply of the kept events, then the end of the batch). Returns the saved record.
    fn drive_a_swap_whose_start_fails(stopping: bool) -> MakerSavedSwap {
        let dbdir = std::env::temp_dir().join(format!("kdf-maker-start-failed-{}", Uuid::new_v4()));
        let ctx = MmCtxBuilder::default()
            .with_conf(json!({ "netid": 8762, "dbdir": dbdir.to_string_lossy() }))
            .with_secp256k1_key_pair(
                key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                    .unwrap(),
            )
            .into_mm_arc();
        std::fs::create_dir_all(crate::mm2::lp_swap::my_swaps_dir(&ctx)).unwrap();
        if stopping {
            ctx.stop().unwrap();
        }
        assert_eq!(ctx.is_stopping(), stopping);
        TestCoin::get_sender_trade_fee.mock_safe(|_, _, _| {
            MockResult::Return(Box::pin(async {
                MmError::err(coins::TradePreimageError::InternalError("no fee estimate".to_owned()))
            }))
        });
        let swap = maker_swap_for_negotiation(ctx.clone());
        let mut command = MakerSwapCommand::Start;
        for _ in 0..4 {
            let (next, events) = block_on(swap.handle_command(command)).unwrap();
            let decision = MakerSwapEvent::decide_batch(&events, next.is_some(), ctx.is_stopping());
            for event in events.into_iter().take(decision.keep) {
                let to_save = MakerSavedEvent {
                    timestamp: now_ms(),
                    event: event.clone(),
                };
                block_on(save_my_maker_swap_event(&ctx, &swap, to_save)).unwrap();
                swap.apply_event(event);
            }
            if decision.end != super::super::swap_step_stop::RunEnd::Continues {
                break;
            }
            match next {
                Some(c) => command = c,
                None => break,
            }
        }
        let saved = match block_on(SavedSwap::load_my_swap_from_db(&ctx, swap.uuid)).unwrap() {
            Some(SavedSwap::Maker(saved)) => saved,
            _ => panic!("expected the record of a maker swap"),
        };
        std::fs::remove_dir_all(dbdir).ok();
        saved
    }

    /// A swap whose start fails has the record `StartFailed`, `Finished` whether the node is stopping or not, and
    /// the record is finished: a later start cannot finish it.
    #[test]
    fn a_maker_swap_whose_start_fails_is_finished_also_while_the_node_is_stopping() {
        for stopping in [true, false] {
            let saved = std::thread::spawn(move || drive_a_swap_whose_start_fails(stopping))
                .join()
                .unwrap();
            assert!(
                matches!(saved.events.iter().map(|e| &e.event).collect::<Vec<_>>().as_slice(), [
                    MakerSwapEvent::StartFailed(_),
                    MakerSwapEvent::Finished
                ]),
                "the record is not StartFailed, Finished"
            );
            assert!(saved.is_finished(), "the record is not finished");
        }
    }

    fn maker_swap_for_negotiation(ctx: MmArc) -> MakerSwap {
        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));

        let node_key_pair = *ctx.secp256k1_key_pair();
        MakerSwap::new(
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

    /// ch.51 R63, maker side: the key on the wire is the one the coin derived,
    /// per coin. Before this, both fields were the node's secp256k1 key
    /// regardless of what the coin signs with.
    #[test]
    fn negotiation_carries_the_key_each_coin_derived() {
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let node_pubkey = key_pair.public_slice().to_vec();
        let ctx = test_ctx_with_netid(key_pair);
        let swap = maker_swap_for_negotiation(ctx);

        let taker_coin_htlc_pubkey = ed25519_wire_pubkey();
        swap.apply_event(MakerSwapEvent::Started(MakerSwapData {
            maker_coin_htlc_pubkey: Some(H264::from(&node_pubkey[..]).into()),
            taker_coin_htlc_pubkey: Some(taker_coin_htlc_pubkey.into()),
            ..MakerSwapData::default()
        }));

        match swap.get_my_negotiation_data() {
            NegotiationDataMsg::V3(data) => {
                assert_eq!(data.maker_coin_htlc_pub, node_pubkey);
                assert_eq!(data.taker_coin_htlc_pub, taker_coin_htlc_pubkey.to_vec());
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
        let swap = maker_swap_for_negotiation(ctx);

        swap.apply_event(MakerSwapEvent::Started(MakerSwapData::default()));

        match swap.get_my_negotiation_data() {
            NegotiationDataMsg::V2(data) => assert_eq!(data.persistent_pubkey, node_pubkey),
            other => panic!("one key for both coins must be sent as shape 2, got {other:?}"),
        }
    }

    /// CRD ch.18 R18.11.82 (T18.11.25), maker role: the `Started` data names the choice only when it is multiplied,
    /// and a record without the member reads as base.
    #[test]
    fn the_started_data_names_the_lock_choice_only_when_multiplied() {
        let base = serde_json::to_value(MakerSwapData::default()).unwrap();
        assert!(base.get("maker_lock_multiplied").is_none(), "{base}");
        let multiplied = serde_json::to_value(MakerSwapData {
            maker_lock_multiplied: true,
            ..MakerSwapData::default()
        })
        .unwrap();
        assert_eq!(multiplied["maker_lock_multiplied"], json!(true));

        // A record that holds no member, as every older or reference record, reads as base; one that holds it,
        // reads as multiplied.
        let without: MakerSwapData = serde_json::from_value(base).unwrap();
        assert!(!without.maker_lock_multiplied);
        let with: MakerSwapData = serde_json::from_value(multiplied).unwrap();
        assert!(with.maker_lock_multiplied);
    }

    /// CRD ch.18 R18.11.82, R18.11.83 (T18.11.25), maker role: the figure of the maker payment is read from the
    /// saved start data and never derived again, whatever the choice the constructor was given.
    #[test]
    fn the_maker_payment_figure_follows_the_saved_choice() {
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let (lock_duration, started_at) = (7_800, 1_700_000_000);
        let data = |multiplied: bool| MakerSwapData {
            lock_duration,
            started_at,
            maker_payment_lock: started_at + lock_duration * 2,
            maker_lock_multiplied: multiplied,
            ..MakerSwapData::default()
        };
        for (saved, constructor, seconds) in [(true, false, 15_600), (false, true, 7_800), (false, false, 7_800)] {
            let swap = maker_swap_for_negotiation(test_ctx_with_netid(key_pair)).with_lock_multiplied(constructor);
            swap.apply_event(MakerSwapEvent::Started(data(saved)));
            let lock = swap.own_payment_block_lock();
            assert_eq!((lock.seconds, lock.at_least), (seconds, false));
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
        let dbdir = std::env::temp_dir().join(format!("kdf-maker-record-role-{}", new_uuid()));
        let ctx = MmCtxBuilder::default()
            .with_conf(json!({"netid": 8762, "dbdir": dbdir.to_string_lossy()}))
            .with_secp256k1_key_pair(key_pair)
            .into_mm_arc();
        std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
        let swap = maker_swap_for_negotiation(ctx.clone());
        let stored = record(swap.uuid, Role::Taker, "RIN", "KMD", Outcome::Success, true);
        block_on(stored.save_to_db(&ctx)).unwrap();
        let stored_file = std::fs::read(my_swap_file_path(&ctx, &swap.uuid)).unwrap();

        let event = MakerSavedEvent {
            timestamp: 0,
            event: MakerSwapEvent::Finished,
        };
        let Err(text) = block_on(save_my_maker_swap_event(&ctx, &swap, event)) else {
            panic!("a record of the other role is refused");
        };

        let roles_and_uuid = format!(
            "] Expected SavedSwap::Maker, got SavedSwap::Taker for the swap {}",
            swap.uuid
        );
        let place = text.strip_suffix(roles_and_uuid.as_str()).unwrap_or_default();
        let line = place.strip_prefix("maker_swap:").unwrap_or_default();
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
    fn maker_swap_ready_to_refund(
        lock_age_secs: u64,
    ) -> (
        MakerSwap,
        futures::channel::mpsc::Receiver<mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd>,
    ) {
        let (maker_swap, _, _) = maker_swap_with_saved_htlc_key();
        {
            let mut w = maker_swap.w();
            w.maker_payment = Some(TransactionIdentifier {
                tx_hex: vec![1u8].into(),
                tx_hash: vec![2u8].into(),
                chain_refund: None,
            });
            w.data.maker_payment_lock = now_ms() / 1000 - lock_age_secs;
        }
        // The refund is published on the P2P transaction-helper topic when it goes through; the
        // receiver shows what was published.
        let (tx, rx) = futures::channel::mpsc::channel(10);
        crate::mm2::lp_network::P2PContext::new(tx).store_to_mm_arc(&maker_swap.ctx);
        (maker_swap, rx)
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
        TestCoin::send_maker_refunds_payment.mock_safe(move |_, _, _, _, _, _, _| {
            let attempt = sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let answer: coins::TransactionFut = if attempt < rejections {
                Box::new(futures01::future::err(coins::TransactionErr::Plain(text.to_owned())))
            } else {
                Box::new(futures01::future::ok(eth_tx_for_test().into()))
            };
            MockResult::Return(answer)
        });
    }

    fn is_refund_failed(events: &[MakerSwapEvent]) -> bool {
        matches!(events, [MakerSwapEvent::MakerPaymentRefundFailed(_)])
    }

    // CRD ch.18, status note of 2026-12-29 after D18.11.3: the wait for the chain's refund of the maker payment
    // (items 2, 3 and 5; tests 2, 3 and 5 of the note).

    /// The refund by the chain that the tests of the wait find.
    fn chain_refund_of_the_test() -> coins::ChainRefund {
        coins::ChainRefund {
            htlc_id: "AB12CD34".to_owned(),
            closed_block: 321,
        }
    }

    fn chain_refund_placeholder() -> TransactionEnum {
        coins::tendermint::CosmosTransaction::refund_by_chain(chain_refund_of_the_test()).into()
    }

    /// The identifier a refund by the chain is recorded with: the empty placeholder and the member `chain_refund`.
    fn chain_refund_identifier() -> TransactionIdentifier {
        let placeholder = chain_refund_placeholder();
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
        Ok(coins::OwnPaymentLook::Settled(FoundSwapTxSpend::Refunded(
            chain_refund_placeholder(),
        )))
    }

    fn look_claimed_by_the_other_side() -> Result<coins::OwnPaymentLook, String> {
        Ok(coins::OwnPaymentLook::Settled(FoundSwapTxSpend::Spent(
            eth_tx_for_test().into(),
        )))
    }

    fn look_completed_without_the_claim() -> Result<coins::OwnPaymentLook, String> {
        Ok(coins::OwnPaymentLook::Completed)
    }

    fn look_failed() -> Result<coins::OwnPaymentLook, String> { Err("the node does not answer".to_owned()) }

    /// A maker coin that refunds its payments by the chain: its look answers `answers[n]` at the n-th look and the
    /// last entry after that; every look is counted. The polling interval is short.
    fn mock_chain_refunding_coin(answers: &'static [OwnLook], looks: &'static std::sync::atomic::AtomicUsize) {
        TestCoin::refunds_own_payment_by_chain.mock_safe(|_| MockResult::Return(true));
        TestCoin::chain_refund_poll_secs.mock_safe(|_| MockResult::Return(0.01));
        TestCoin::look_at_own_payment_for_chain_refund.mock_safe(move |_, _, _| {
            let look = looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let answer = answers[look.min(answers.len() - 1)]();
            MockResult::Return(Box::pin(futures::future::ready(answer)))
        });
    }

    /// Test 2 of the note, `Refunded`: the chain's refund ends the step with the event of item 3, at once, whether
    /// the lock time is still ahead (the base and the multiplied lock both), and sends nothing and does not ask the
    /// wall-clock gate.
    #[test]
    fn the_maker_records_the_refund_of_the_chain_at_once_under_both_lock_choices() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 1] = [look_refunded_by_the_chain];
        // The lock time ahead by the base figure and by the multiplied one.
        for lock_ahead_secs in [600, 2_400] {
            LOOKS.store(0, Ordering::SeqCst);
            let (maker_swap, mut published) = maker_swap_ready_to_refund(0);
            maker_swap.w().data.maker_payment_lock = now_ms() / 1000 + lock_ahead_secs;
            mock_chain_refunding_coin(&ANSWERS, &LOOKS);
            mock_gate_open_counting(&GATES);
            mock_refund_rejected_then_accepted(0, NOT_IN_SENT_STATE_TEXT, &SENDS);

            let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

            assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
            match events.as_slice() {
                [MakerSwapEvent::MakerPaymentRefunded(refund)] => {
                    assert_eq!(*refund, Some(chain_refund_identifier()))
                },
                other => panic!("expected the refund event of the chain, got {other:?}"),
            }
            assert_eq!(LOOKS.load(Ordering::SeqCst), 1, "the state is read at once");
            assert_eq!(GATES.load(Ordering::SeqCst), 0, "the wall-clock gate is not asked");
            assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is sent");
            assert_eq!(published_count(&mut published), 0);
            // The recorded refund is the identifier with the member; the swap keeps it.
            maker_swap.apply_event(events[0].clone());
            assert_eq!(maker_swap.r().maker_payment_refund, Some(chain_refund_identifier()));
        }
    }

    /// Test 2 of the note, `Open`: the wait goes on while the HTLC is open, with the chain not past the expiry height
    /// and the grace blocks, and ends when the chain refunds it.
    #[test]
    fn the_maker_keeps_polling_an_open_htlc_until_the_chain_refunds_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 3] = [look_open, look_open, look_refunded_by_the_chain];
        let (maker_swap, _published) = maker_swap_ready_to_refund(0);
        mock_chain_refunding_coin(&ANSWERS, &LOOKS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(Some(_))]),
            "{events:?}"
        );
        assert_eq!(LOOKS.load(Ordering::SeqCst), 3);
    }

    /// Test 2 of the note, `Open` past the expiry height plus the grace blocks: the step gives up only when its own
    /// refund deadline has passed as well, and not before. Before the deadline the wait goes on.
    #[test]
    fn the_maker_gives_up_only_when_the_chain_is_past_the_grace_and_the_deadline_has_passed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 3] = [look_open_overdue, look_open_overdue, look_refunded_by_the_chain];
        // The deadline (lock time + 3700 s) is 1000 s away: the chain is overdue and the step still waits.
        let (maker_swap, _published) = maker_swap_ready_to_refund(2_700);
        mock_chain_refunding_coin(&ANSWERS, &LOOKS);
        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();
        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(Some(_))]),
            "{events:?}"
        );
        assert_eq!(
            LOOKS.load(Ordering::SeqCst),
            3,
            "the overdue chain alone does not end the wait"
        );

        // Past the deadline and overdue: the refund-failed event, with a text that names no node.
        static LOOKS_PAST: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS_PAST: [OwnLook; 1] = [look_open_overdue];
        let (maker_swap, _published) = maker_swap_ready_to_refund(3_701);
        mock_chain_refunding_coin(&ANSWERS_PAST, &LOOKS_PAST);
        let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();
        assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(LOOKS_PAST.load(Ordering::SeqCst), 1);
        match events.as_slice() {
            [MakerSwapEvent::MakerPaymentRefundFailed(failure)] => {
                assert!(failure.error.contains("The chain did not refund"), "{}", failure.error)
            },
            other => panic!("expected the failure, got {other:?}"),
        }

        // Past the deadline and not overdue: the wait goes on.
        static LOOKS_NOT_OVERDUE: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS_NOT_OVERDUE: [OwnLook; 3] = [look_open, look_open, look_refunded_by_the_chain];
        let (maker_swap, _published) = maker_swap_ready_to_refund(3_701);
        mock_chain_refunding_coin(&ANSWERS_NOT_OVERDUE, &LOOKS_NOT_OVERDUE);
        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();
        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(Some(_))]),
            "{events:?}"
        );
        assert_eq!(LOOKS_NOT_OVERDUE.load(Ordering::SeqCst), 3);
    }

    /// Test 2 of the note, `Completed`: the other side claimed the maker payment. Nothing is sent and the step ends
    /// with the refund-failed event that says so.
    #[test]
    fn the_maker_finds_its_payment_claimed_and_sends_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 1] = [look_claimed_by_the_other_side];
        let (maker_swap, _published) = maker_swap_ready_to_refund(0);
        mock_chain_refunding_coin(&ANSWERS, &LOOKS);
        mock_refund_rejected_then_accepted(0, NOT_IN_SENT_STATE_TEXT, &SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        match events.as_slice() {
            [MakerSwapEvent::MakerPaymentRefundFailed(failure)] => {
                assert!(
                    failure.error.contains("was claimed by the other side"),
                    "{}",
                    failure.error
                )
            },
            other => panic!("expected the failure, got {other:?}"),
        }
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    }

    /// The other side claimed the maker payment and this side has not claimed the taker payment: the claim path is
    /// taken first, and the step ends with the failure only when that claim fails.
    #[test]
    fn the_maker_claims_the_taker_payment_first_when_its_own_payment_was_claimed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static CLAIMS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 1] = [look_claimed_by_the_other_side];
        let (maker_swap, _published) = maker_swap_ready_to_refund(0);
        {
            let mut w = maker_swap.w();
            w.taker_payment = Some(TransactionIdentifier {
                tx_hex: vec![3u8].into(),
                tx_hash: vec![4u8].into(),
                chain_refund: None,
            });
            // The time of the claim step has not run out.
            w.data.started_at = now_ms() / 1000;
            w.data.lock_duration = 100_000;
        }
        mock_chain_refunding_coin(&ANSWERS, &LOOKS);
        TestCoin::send_maker_spends_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            CLAIMS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::err(TransactionErr::Plain(
                "the claim is refused".into(),
            ))))
        });

        let (command, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(matches!(command, Some(MakerSwapCommand::Finish)));
        assert!(CLAIMS.load(Ordering::SeqCst) >= 1);
        assert!(
            matches!(events.first(), Some(MakerSwapEvent::TakerPaymentSpendFailed(_))),
            "{events:?}"
        );
        assert!(
            matches!(events.last(), Some(MakerSwapEvent::MakerPaymentRefundFailed(_))),
            "{events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, MakerSwapEvent::MakerPaymentWaitRefundStarted { .. })),
            "{events:?}"
        );
    }

    /// A completed HTLC whose claim the transaction search does not find: the state alone leads the maker on, and
    /// with a recorded taker payment it claims that payment.
    #[test]
    fn the_maker_claims_the_taker_payment_when_the_claim_of_its_own_is_not_found() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static CLAIMS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 1] = [look_completed_without_the_claim];
        let (maker_swap, _published) = maker_swap_ready_to_refund(0);
        {
            let mut w = maker_swap.w();
            w.taker_payment = Some(TransactionIdentifier {
                tx_hex: vec![3u8].into(),
                tx_hash: vec![4u8].into(),
                chain_refund: None,
            });
            w.data.started_at = now_ms() / 1000;
            w.data.lock_duration = 100_000;
        }
        mock_chain_refunding_coin(&ANSWERS, &LOOKS);
        TestCoin::send_maker_spends_taker_payment.mock_safe(|_, _, _, _, _, _, _| {
            CLAIMS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::err(TransactionErr::Plain(
                "the claim is refused".into(),
            ))))
        });

        let (command, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(matches!(command, Some(MakerSwapCommand::Finish)));
        assert!(CLAIMS.load(Ordering::SeqCst) >= 1);
        assert!(
            matches!(events.last(), Some(MakerSwapEvent::MakerPaymentRefundFailed(_))),
            "{events:?}"
        );
    }

    /// The same state without a recorded taker payment ends the step at once.
    #[test]
    fn the_maker_ends_at_once_on_a_completed_state_without_a_taker_payment() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 1] = [look_completed_without_the_claim];
        let (maker_swap, _published) = maker_swap_ready_to_refund(0);
        mock_chain_refunding_coin(&ANSWERS, &LOOKS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefundFailed(_)]),
            "{events:?}"
        );
        assert_eq!(LOOKS.load(Ordering::SeqCst), 1);
    }

    /// A look that fails is read again; the wait does not end on it before the cap of an undetermined read.
    #[test]
    fn the_maker_reads_again_after_a_look_that_failed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static LOOKS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnLook; 3] = [look_failed, look_failed, look_refunded_by_the_chain];
        let (maker_swap, _published) = maker_swap_ready_to_refund(0);
        mock_chain_refunding_coin(&ANSWERS, &LOOKS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(Some(_))]),
            "{events:?}"
        );
        assert_eq!(LOOKS.load(Ordering::SeqCst), 3);
    }

    /// Test 3 of the note: the refund event round-trips with and without `chain_refund`, writes the member only for a
    /// refund by the chain, and a record with a null payload or without the member loads as before.
    #[test]
    fn the_refund_event_round_trips_with_and_without_the_chain_refund() {
        let with = MakerSwapEvent::MakerPaymentRefunded(Some(chain_refund_identifier()));
        let json = serde_json::to_value(&with).unwrap();
        assert_eq!(json["type"], "MakerPaymentRefunded");
        assert_eq!(
            json["data"]["chain_refund"],
            serde_json::json!({ "htlc_id": "AB12CD34", "closed_block": 321 })
        );
        assert_eq!(json["data"]["tx_hex"], "");
        // The hash of the empty byte string.
        assert_eq!(
            json["data"]["tx_hash"],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(serde_json::from_value::<MakerSwapEvent>(json).unwrap(), with);

        // The refund of a transaction carries no member.
        let plain = MakerSwapEvent::MakerPaymentRefunded(Some(TransactionIdentifier::empty()));
        let json = serde_json::to_value(&plain).unwrap();
        assert!(json["data"].get("chain_refund").is_none(), "{json}");
        assert_eq!(serde_json::from_value::<MakerSwapEvent>(json).unwrap(), plain);

        // A record of a reference node: a null payload, and an identifier without the member.
        let null_payload: MakerSwapEvent =
            serde_json::from_value(serde_json::json!({ "type": "MakerPaymentRefunded", "data": null })).unwrap();
        assert_eq!(null_payload, MakerSwapEvent::MakerPaymentRefunded(None));
        let without_member: MakerSwapEvent = serde_json::from_value(
            serde_json::json!({ "type": "MakerPaymentRefunded", "data": { "tx_hex": "0102", "tx_hash": "0a0b" } }),
        )
        .unwrap();
        match without_member {
            MakerSwapEvent::MakerPaymentRefunded(Some(identifier)) => assert_eq!(identifier.chain_refund, None),
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[test]
    fn a_non_final_rejection_is_retried_through_the_gate_and_the_next_success_refunds() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static GATES: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, mut published) = maker_swap_ready_to_refund(100);
        mock_shielded_rejection_recognition();
        mock_gate_open_counting(&GATES);
        mock_refund_rejected_then_accepted(2, NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(_)]),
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
        let (maker_swap, mut published) = maker_swap_ready_to_refund(100);
        mock_shielded_rejection_recognition();
        mock_refund_rejected_then_accepted(usize::MAX, SCRIPT_FAILURE_TEXT, &SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        assert_eq!(published_count(&mut published), 0);
    }

    #[test]
    fn a_non_final_rejection_after_the_refund_deadline_is_terminal() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        // The lock time passed 3701 s ago: the deadline (lock time + 3700 s) has passed.
        let (maker_swap, mut published) = maker_swap_ready_to_refund(3_701);
        mock_shielded_rejection_recognition();
        mock_refund_rejected_then_accepted(usize::MAX, NON_FINAL_TEXT, &SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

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
        let (maker_swap, mut published) = maker_swap_ready_to_refund(100);
        mock_refund_rejected_then_accepted(usize::MAX, NON_FINAL_TEXT, &SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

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
        let (maker_swap, mut published) = maker_swap_ready_to_refund(100);
        mock_utxo_family_rejection_recognition();
        mock_gate_open_counting(&GATES);
        mock_refund_rejected_then_accepted(1, UTXO_NON_FINAL_TEXT, &SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(_)]),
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

    /// CRD ch.51 R100, ch.39 R39.5.13: a TRON maker refund that signed nothing because the agreed payment state before
    /// it was undetermined goes back through the refund gate, and the next refund that goes through refunds.
    #[test]
    fn a_tron_maker_refund_with_an_undetermined_state_read_is_retried_and_the_next_success_refunds() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static GATES: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, mut published) = maker_swap_ready_to_refund(100);
        mock_tron_refund_rejection_recognition();
        mock_gate_open_counting(&GATES);
        mock_refund_rejected_then_accepted(1, tron_refund_state_undetermined_text(), &SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(_)]),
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

    #[test]
    fn a_utxo_family_non_final_rejection_still_given_at_the_refund_deadline_is_terminal() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        // The refund attempts the step makes before its clock reaches the deadline; the rejection given at the
        // deadline ends the chain.
        const ATTEMPTS_TO_THE_DEADLINE: u64 = 3;
        // The wall clock is already past the deadline (the lock time passed 3701 s ago), so only the step's own
        // clock keeps the rejection retried: a step that read the wall clock would end at the first attempt.
        let (maker_swap, mut published) = maker_swap_ready_to_refund(3_701);
        let deadline = maker_swap.wait_refund_until();
        TEST_NOW.with(|c| c.set(deadline - ATTEMPTS_TO_THE_DEADLINE));
        mock_utxo_family_rejection_recognition();
        // Every refund attempt is rejected as non-final and takes one second on the test clock.
        TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
            SENDS.fetch_add(1, Ordering::SeqCst);
            advance_test_clock_by(1);
            let answer: coins::TransactionFut = Box::new(futures01::future::err(coins::TransactionErr::Plain(
                UTXO_NON_FINAL_TEXT.to_owned(),
            )));
            MockResult::Return(answer)
        });

        let (_, events) = block_on(maker_swap.refund_maker_payment_paced(0.01, test_clock)).unwrap();

        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(
            SENDS.load(Ordering::SeqCst) as u64,
            ATTEMPTS_TO_THE_DEADLINE,
            "retried before the deadline, ended by the rejection at the deadline"
        );
        assert_eq!(
            test_clock(),
            deadline,
            "the step ends when its clock reaches the deadline"
        );
        assert_eq!(published_count(&mut published), 0, "no rejected refund is published");
    }

    /// A node's refusal of the maker's refund because the payment is no longer in the sent state (CRD ch.51, status
    /// note of 2026-12-19 after R118, item 4), as the EVM coin's precheck gives it.
    const NOT_IN_SENT_STATE_TEXT: &str =
        "Payment 0x0000000000000000000000000000000000000000000000000000000000000001 state is not \
         PAYMENT_STATE_SENT, got 3";

    /// One scripted answer of the read of the maker's own payment.
    type OwnRefundRead = fn() -> Result<Option<FoundSwapTxSpend>, String>;

    /// A maker coin that reads its own payment before the refund is sent (CRD ch.51, status note of 2026-12-19 after
    /// R118, item 4), as an EVM coin does. Its read answers `answers[n]` at the n-th read and the last entry after
    /// that; every read is counted.
    fn mock_own_refund_read(answers: &'static [OwnRefundRead], reads: &'static std::sync::atomic::AtomicUsize) {
        TestCoin::reads_own_refund_before_refund_send.mock_safe(|_| MockResult::Return(true));
        TestCoin::search_for_swap_tx_spend_my.mock_safe(move |_, _, _, _, _, _, _, _| {
            let read = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let answer = answers[read.min(answers.len() - 1)]();
            MockResult::Return(Box::pin(futures::future::ready(answer)))
        });
    }

    fn read_refunded_without_its_tx() -> Result<Option<FoundSwapTxSpend>, String> {
        Ok(Some(FoundSwapTxSpend::RefundedWithoutTx))
    }

    fn read_refunded_by_its_log() -> Result<Option<FoundSwapTxSpend>, String> {
        Ok(Some(FoundSwapTxSpend::Refunded(eth_tx_for_test().into())))
    }

    fn read_undetermined() -> Result<Option<FoundSwapTxSpend>, String> {
        Err("undetermined: only one host answered under a two-host policy".to_owned())
    }

    fn read_unspent() -> Result<Option<FoundSwapTxSpend>, String> { Ok(None) }

    /// Counts the confirmation waits the swap asks of its coins; each ends at once.
    fn mock_confirmation_waits_counting(waits: &'static std::sync::atomic::AtomicUsize) {
        TestCoin::wait_for_confirmations.mock_safe(move |_, _, _, _, _, _| {
            waits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::ok(())))
        });
    }

    /// T81 item 3 and item 7 (the confirmation wait): the read before the maker's refund agrees that the maker payment
    /// is refunded and no node returned the refund's transaction. The step ends with `MakerPaymentRefunded` and the
    /// empty transaction identifier of R14; it sends and publishes nothing, and no confirmation wait takes the empty
    /// identifier.
    #[test]
    fn t81_the_maker_ends_refunded_with_the_empty_identifier_and_sends_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static READS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static WAITS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnRefundRead; 1] = [read_refunded_without_its_tx];
        let (maker_swap, mut published) = maker_swap_ready_to_refund(100);
        mock_own_refund_read(&ANSWERS, &READS);
        mock_refund_rejected_then_accepted(0, NOT_IN_SENT_STATE_TEXT, &SENDS);
        mock_confirmation_waits_counting(&WAITS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
        match events.as_slice() {
            [MakerSwapEvent::MakerPaymentRefunded(refund)] => {
                assert_eq!(*refund, Some(TransactionIdentifier::empty()))
            },
            other => panic!("expected the refund event with the empty identifier, got {other:?}"),
        }
        assert_eq!(READS.load(Ordering::SeqCst), 1);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is sent");
        assert_eq!(published_count(&mut published), 0);
        maker_swap.apply_event(events[0].clone());
        assert_eq!(
            maker_swap.r().maker_payment_refund,
            Some(TransactionIdentifier::empty())
        );
        assert_eq!(
            WAITS.load(Ordering::SeqCst),
            0,
            "no confirmation wait takes the empty identifier"
        );
    }

    /// T81 item 6 for the maker: a node that agreed returned the refund's log; the event carries its transaction.
    #[test]
    fn t81_the_maker_carries_the_refund_of_the_log_when_a_node_returned_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static READS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnRefundRead; 1] = [read_refunded_by_its_log];
        let (maker_swap, mut published) = maker_swap_ready_to_refund(100);
        mock_own_refund_read(&ANSWERS, &READS);
        mock_refund_rejected_then_accepted(0, NOT_IN_SENT_STATE_TEXT, &SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
        let refund: TransactionEnum = eth_tx_for_test().into();
        let expected = TransactionIdentifier {
            tx_hex: refund.tx_hex().into(),
            tx_hash: refund.tx_hash(),
            chain_refund: None,
        };
        match events.as_slice() {
            [MakerSwapEvent::MakerPaymentRefunded(found)] => assert_eq!(*found, Some(expected)),
            other => panic!("expected the refund event with the log's transaction, got {other:?}"),
        }
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is sent");
        assert_eq!(published_count(&mut published), 0);
    }

    /// T81 item 4: the read before the send does not conclude; a node refuses the send because the payment is not in
    /// the sent state. The refusal only starts the read again; that read does not conclude either, so the step ends
    /// as before, with `MakerPaymentRefundFailed`.
    #[test]
    fn t81_a_not_in_sent_state_refusal_alone_concludes_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static READS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnRefundRead; 1] = [read_undetermined];
        let (maker_swap, mut published) = maker_swap_ready_to_refund(100);
        mock_own_refund_read(&ANSWERS, &READS);
        mock_refund_rejected_then_accepted(usize::MAX, NOT_IN_SENT_STATE_TEXT, &SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        assert_eq!(
            READS.load(Ordering::SeqCst),
            2,
            "the read before the send and the read the refusal started"
        );
        assert_eq!(published_count(&mut published), 0);
    }

    /// T81 item 4: the read before the send finds the payment unspent; the refusal of the send starts the read again,
    /// and that read concludes: the step ends as refunded with the empty identifier after the one refused send.
    #[test]
    fn t81_the_read_a_refusal_started_concludes_the_refund() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static READS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static ANSWERS: [OwnRefundRead; 2] = [read_unspent, read_refunded_without_its_tx];
        let (maker_swap, mut published) = maker_swap_ready_to_refund(100);
        mock_own_refund_read(&ANSWERS, &READS);
        mock_refund_rejected_then_accepted(usize::MAX, NOT_IN_SENT_STATE_TEXT, &SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        match events.as_slice() {
            [MakerSwapEvent::MakerPaymentRefunded(refund)] => {
                assert_eq!(*refund, Some(TransactionIdentifier::empty()))
            },
            other => panic!("expected the refund event with the empty identifier, got {other:?}"),
        }
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        assert_eq!(READS.load(Ordering::SeqCst), 2);
        assert_eq!(published_count(&mut published), 0);
    }

    /// A coin that does not read its own payment before the refund (every coin outside the EVM family) neither reads
    /// before the send nor after a refusal of that text; the step is as before.
    #[test]
    fn t81_a_coin_without_the_read_keeps_the_step_as_before() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static READS: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, mut published) = maker_swap_ready_to_refund(100);
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            READS.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::pin(futures::future::ready(read_refunded_without_its_tx())))
        });
        mock_refund_rejected_then_accepted(usize::MAX, NOT_IN_SENT_STATE_TEXT, &SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(is_refund_failed(&events), "{events:?}");
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        assert_eq!(READS.load(Ordering::SeqCst), 0);
        assert_eq!(published_count(&mut published), 0);
    }

    /// T81 item 7: a saved maker swap whose refund event carries the empty identifier. `my_swap_status` shows the
    /// event with an empty `tx_hex` and `tx_hash`; the swap is read again as after a restart; `recover_funds_of_swap`
    /// answers as for a refunded swap and looks up, builds and sends nothing.
    #[test]
    fn t81_a_saved_maker_swap_with_the_empty_refund_is_shown_read_again_and_not_recovered() {
        use crate::mm2::lp_swap::my_swaps_dir;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static WAITS: AtomicUsize = AtomicUsize::new(0);
        let dbdir = std::env::temp_dir().join(format!("kdf-t81-maker-{}", Uuid::new_v4()));
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = MmCtxBuilder::default()
            .with_conf(json!({ "netid": 8762, "dbdir": dbdir.to_string_lossy() }))
            .with_secp256k1_key_pair(key_pair)
            .into_mm_arc();
        std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
        let mut saved: MakerSavedSwap = json::from_str(MAKER_SAVED_PAYMENT_ERRORED_BUT_SENT).unwrap();
        let finished = saved.events.pop().unwrap();
        assert!(matches!(finished.event, MakerSwapEvent::Finished));
        saved.events.push(MakerSavedEvent {
            timestamp: finished.timestamp,
            event: MakerSwapEvent::MakerPaymentRefunded(Some(TransactionIdentifier::empty())),
        });
        saved.events.push(finished);
        let saved = crate::mm2::lp_swap::recorded_by_maker(saved, &ctx);
        let uuid = saved.uuid;
        block_on(SavedSwap::Maker(saved).save_to_db(&ctx)).unwrap();

        let answer = block_on(crate::mm2::lp_swap::my_swap_status(
            ctx.clone(),
            json!({ "params": { "uuid": uuid } }),
        ))
        .unwrap();
        let body: json::Value = json::from_slice(answer.body()).unwrap();
        let refund = body["result"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["event"]["type"] == "MakerPaymentRefunded")
            .unwrap_or_else(|| panic!("no refund event in {body}"));
        assert_eq!(refund["event"]["data"], json!({ "tx_hex": "", "tx_hash": "" }));

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            SEARCHES.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
        });
        mock_refund_rejected_then_accepted(0, NOT_IN_SENT_STATE_TEXT, &SENDS);
        mock_confirmation_waits_counting(&WAITS);
        let (swap, _) = block_on(MakerSwap::load_from_db_by_uuid(
            ctx.clone(),
            MmCoinEnum::Test(TestCoin::default()),
            MmCoinEnum::Test(TestCoin::default()),
            &uuid,
        ))
        .unwrap();
        assert_eq!(swap.r().maker_payment_refund, Some(TransactionIdentifier::empty()));

        let err = block_on(swap.recover_funds()).expect_err("a refunded swap is not recovered");
        assert!(err.contains("Maker payment is refunded"), "{err}");
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 0, "nothing is looked up");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "nothing is built or sent");
        assert_eq!(
            WAITS.load(Ordering::SeqCst),
            0,
            "no confirmation wait takes the empty identifier"
        );
    }

    /// T89 (CRD ch.51 §51.10A item 3.1): a saved maker swap of a reference node whose refund event has `"data": null`
    /// and which holds both fiat price members. `my_swap_status` shows the null payload; the swap read again holds
    /// the payment as refunded, with the empty identifier of R14; `recover_funds_of_swap` answers as for a refunded
    /// swap and looks up, builds and sends nothing.
    #[test]
    fn t51_89_a_saved_maker_swap_with_a_null_refund_is_refunded_and_not_recovered() {
        use crate::mm2::lp_swap::my_swaps_dir;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static WAITS: AtomicUsize = AtomicUsize::new(0);
        let dbdir = std::env::temp_dir().join(format!("kdf-t51-89-maker-{}", Uuid::new_v4()));
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = MmCtxBuilder::default()
            .with_conf(json!({ "netid": 8762, "dbdir": dbdir.to_string_lossy() }))
            .with_secp256k1_key_pair(key_pair)
            .into_mm_arc();
        std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();
        let mut saved: MakerSavedSwap = json::from_str(MAKER_SAVED_PAYMENT_ERRORED_BUT_SENT).unwrap();
        let finished = saved.events.pop().unwrap();
        assert!(matches!(finished.event, MakerSwapEvent::Finished));
        let saved = crate::mm2::lp_swap::recorded_by_maker(saved, &ctx);
        let uuid = saved.uuid;
        let mut record = json::to_value(SavedSwap::Maker(saved)).unwrap();
        let events = record["events"].as_array_mut().unwrap();
        let refunded = json!({ "type": "MakerPaymentRefunded", "data": null });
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
        let body: json::Value = json::from_slice(answer.body()).unwrap();
        let refund = body["result"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["event"]["type"] == "MakerPaymentRefunded")
            .expect("the answer holds the refund event");
        assert!(
            refund["event"].get("data") == Some(&json::Value::Null),
            "the answer shows the null payload"
        );

        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
            SEARCHES.fetch_add(1, Ordering::SeqCst);
            MockResult::Return(Box::pin(futures::future::ready(Ok(None))))
        });
        mock_refund_rejected_then_accepted(0, NOT_IN_SENT_STATE_TEXT, &SENDS);
        mock_confirmation_waits_counting(&WAITS);
        let (swap, _) = block_on(MakerSwap::load_from_db_by_uuid(
            ctx.clone(),
            MmCoinEnum::Test(TestCoin::default()),
            MmCoinEnum::Test(TestCoin::default()),
            &uuid,
        ))
        .unwrap();
        assert!(
            swap.r().maker_payment_refund == Some(TransactionIdentifier::empty()),
            "the null refund marks the payment refunded"
        );

        let err = block_on(swap.recover_funds()).expect_err("a refunded swap is not recovered");
        assert!(
            err.contains("Maker payment is refunded"),
            "the answer of a refunded swap"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 0, "nothing is looked up");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "nothing is built or sent");
        assert_eq!(WAITS.load(Ordering::SeqCst), 0, "no confirmation wait is asked");
        let _ = std::fs::remove_dir_all(&dbdir);
    }

    /// T39.5.f: `recover_funds_of_swap` before the gate opens reports "too early", names the chain time it
    /// waits for, keeps the "(matched the ...)" suffix, and builds and broadcasts nothing.
    #[test]
    fn recovery_before_the_chain_gate_opens_reports_too_early_and_sends_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, _, _) = maker_swap_with_saved_htlc_key();
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        TestCoin::refund_gate_closed_note.mock_safe(|_, locktime| {
            MockResult::Return(Box::new(futures01::future::ok(Some(format!(
                "the chain's median time past must pass the lock time {locktime} (it is 1095 now)"
            )))))
        });
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let err = block_on(maker_swap.recover_funds()).unwrap_err();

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
        let (maker_swap, _, _) = maker_swap_with_saved_htlc_key();
        TestCoin::search_for_swap_tx_spend_my
            .mock_safe(|_, _, _, _, _, _, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(None)))));
        TestCoin::refund_gate_closed_note.mock_safe(|_, _| {
            MockResult::Return(Box::new(futures01::future::err(
                "cannot read the chain's median time past".to_owned(),
            )))
        });
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, &SENDS);

        let err = block_on(maker_swap.recover_funds()).unwrap_err();

        assert!(
            err.contains("nothing was sent") && err.contains("median time past"),
            "{err}"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    }

    // ---------------------------------------------------------------------------------------------
    // CRD ch.51 R82: a swap that reached the claim step looks at the taker payment before it refunds.
    // ---------------------------------------------------------------------------------------------

    /// A swap ready to refund that reached the claim step: the taker payment is known and the claim events
    /// were applied, as a restored swap would apply them.
    fn maker_swap_after_the_claim_step(
        lock_age_secs: u64,
        claim_events: Vec<MakerSwapEvent>,
    ) -> (
        MakerSwap,
        futures::channel::mpsc::Receiver<mm2_p2p::atomicdex_behaviour::AdexBehaviourCmd>,
    ) {
        let (maker_swap, published) = maker_swap_ready_to_refund(lock_age_secs);
        maker_swap.w().taker_payment = Some(TransactionIdentifier {
            tx_hex: vec![3u8].into(),
            tx_hash: vec![4u8].into(),
            chain_refund: None,
        });
        for event in claim_events {
            maker_swap.apply_event(event);
        }
        (maker_swap, published)
    }

    fn spend_failed_event() -> MakerSwapEvent { MakerSwapEvent::TakerPaymentSpendFailed(ERRL!("claim failed").into()) }

    fn spend_confirm_failed_event() -> MakerSwapEvent {
        MakerSwapEvent::TakerPaymentSpendConfirmFailed(ERRL!("confirmation failed").into())
    }

    fn spend_event() -> MakerSwapEvent {
        MakerSwapEvent::TakerPaymentSpent(TransactionIdentifier {
            tx_hex: vec![5u8].into(),
            tx_hash: vec![6u8].into(),
            chain_refund: None,
        })
    }

    /// Answers every search for the spend of the taker payment with `answer`, counting the searches.
    fn mock_taker_payment_search(
        answer: fn() -> Result<Option<FoundSwapTxSpend>, String>,
        searches: &'static std::sync::atomic::AtomicUsize,
    ) {
        TestCoin::search_for_swap_tx_spend_other.mock_safe(move |_, _, _, _, _, _, _, _| {
            searches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            MockResult::Return(Box::pin(futures::future::ready(answer())))
        });
    }

    /// Answers every confirmation check of a found spend with `answer`, counting the checks.
    fn mock_spend_confirmation(answer: fn() -> Result<(), String>, checks: &'static std::sync::atomic::AtomicUsize) {
        TestCoin::wait_for_confirmations.mock_safe(move |_, _, _, _, _, _| {
            checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            MockResult::Return(Box::new(futures01::future::result(answer())))
        });
    }

    /// Counts the refunds the swap builds; the refund is a transaction when it is built.
    fn mock_refund_counting(sends: &'static std::sync::atomic::AtomicUsize) {
        mock_refund_rejected_then_accepted(0, NON_FINAL_TEXT, sends);
    }

    #[test]
    fn a_taker_payment_spend_found_on_the_chain_stops_the_refund_and_completes_the_record() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, mut published) = maker_swap_after_the_claim_step(100, vec![spend_failed_event()]);
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_taker_payment_search(
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            &SEARCHES,
        );
        static CHECKS: AtomicUsize = AtomicUsize::new(0);
        mock_spend_confirmation(|| Ok(()), &CHECKS);
        mock_refund_counting(&SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        assert!(
            matches!(events.as_slice(), [
                MakerSwapEvent::TakerPaymentSpent(_),
                MakerSwapEvent::TakerPaymentSpendConfirmed
            ]),
            "{events:?}"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 1);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is built");
        assert_eq!(published_count(&mut published), 0);
    }

    #[test]
    fn a_taker_payment_spend_found_after_the_confirmation_failed_adds_only_the_confirmation() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, mut published) =
            maker_swap_after_the_claim_step(100, vec![spend_event(), spend_confirm_failed_event()]);
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_taker_payment_search(
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            &SEARCHES,
        );
        static CHECKS: AtomicUsize = AtomicUsize::new(0);
        mock_spend_confirmation(|| Ok(()), &CHECKS);
        mock_refund_counting(&SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::TakerPaymentSpendConfirmed]),
            "{events:?}"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is built");
        assert_eq!(published_count(&mut published), 0);
    }

    #[test]
    fn a_taker_refund_found_on_the_chain_lets_the_maker_refund() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, mut published) = maker_swap_after_the_claim_step(100, vec![spend_confirm_failed_event()]);
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_taker_payment_search(
            || Ok(Some(FoundSwapTxSpend::Refunded(eth_tx_for_test().into()))),
            &SEARCHES,
        );
        mock_refund_counting(&SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 1);
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        assert_eq!(published_count(&mut published), 1);
    }

    #[test]
    fn an_unspent_taker_payment_lets_the_maker_refund() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, _published) = maker_swap_after_the_claim_step(100, vec![spend_failed_event()]);
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_taker_payment_search(|| Ok(None), &SEARCHES);
        mock_refund_counting(&SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 1);
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
    }

    /// A look that fails for a plain reason is held; at the cap the step ends naming the kind of failure, not the
    /// error text, and with no claim about the cause.
    #[test]
    fn an_unreadable_taker_chain_holds_the_refund_until_the_cap_and_names_the_kind_of_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, mut published) = maker_swap_after_the_claim_step(100, vec![spend_confirm_failed_event()]);
        let start = start_test_clock();
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_failing_taker_payment_search("error sending request for url (http://node.example:443/)", &SEARCHES);
        mock_refund_counting(&SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_paced(0.01, test_clock)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        let text = refund_failed_text(&events);
        assert!(
            text.contains("the look for a spend or refund of the taker payment on ticker"),
            "{text}"
        );
        assert!(text.contains("(the search failed or did not finish)"), "{text}");
        assert!(!text.contains("node.example") && !text.contains("http"), "{text}");
        assert!(!text.contains("swap_evidence_node"), "{text}");
        assert!(
            text.ends_with("; run `recover_funds_of_swap` once the coin answers again"),
            "{text}"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 4, "the search is retried for an hour");
        assert_eq!(test_clock(), start + 4 * UNDETERMINED_ANSWER_SECS);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is built");
        assert_eq!(published_count(&mut published), 0);
    }

    // ---------------------------------------------------------------------------------------------
    // CRD ch.51 §51.6G R100 items 3 and 9, T42: the maker's steps wait on an undetermined read.
    // ---------------------------------------------------------------------------------------------

    fn undetermined_read() -> String {
        coins::swap_evidence::undetermined("the nodes differ", &["node-a.test", "node-b.test"])
    }

    /// T42 "differ -> wait", "agree -> go on": an undetermined look sends no refund; the first determined "not
    /// spent" before the cap lets the refund go.
    #[test]
    fn r100_an_undetermined_look_waits_and_a_determined_not_spent_lets_the_maker_refund() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, mut published) = maker_swap_after_the_claim_step(100, vec![spend_failed_event()]);
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
            let call = SEARCHES.fetch_add(1, Ordering::SeqCst);
            let answer = if call < 3 {
                assert_eq!(
                    SENDS.load(Ordering::SeqCst),
                    0,
                    "no refund while the look is undetermined"
                );
                Err(undetermined_read())
            } else {
                Ok(None)
            };
            MockResult::Return(Box::pin(futures::future::ready(answer)))
        });
        mock_refund_counting(&SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 4);
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        assert_eq!(published_count(&mut published), 1);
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

    fn advance_test_clock() { TEST_NOW.with(|c| c.set(c.get() + UNDETERMINED_ANSWER_SECS)); }

    /// Moves the test clock on by `secs`.
    fn advance_test_clock_by(secs: u64) { TEST_NOW.with(|c| c.set(c.get() + secs)); }

    /// Every search for the spend of the taker payment is undetermined and takes [`UNDETERMINED_ANSWER_SECS`].
    fn mock_undetermined_taker_payment_search(searches: &'static std::sync::atomic::AtomicUsize) {
        TestCoin::search_for_swap_tx_spend_other.mock_safe(move |_, _, _, _, _, _, _, _| {
            searches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            advance_test_clock();
            MockResult::Return(Box::pin(futures::future::ready(Err(undetermined_read()))))
        });
    }

    /// Every search for the spend of the taker payment fails with `text` and takes [`UNDETERMINED_ANSWER_SECS`].
    fn mock_failing_taker_payment_search(text: &'static str, searches: &'static std::sync::atomic::AtomicUsize) {
        TestCoin::search_for_swap_tx_spend_other.mock_safe(move |_, _, _, _, _, _, _, _| {
            searches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            advance_test_clock();
            MockResult::Return(Box::pin(futures::future::ready(Err(text.to_owned()))))
        });
    }

    /// The refund gate is undetermined at every answer and each answer takes [`UNDETERMINED_ANSWER_SECS`].
    fn mock_undetermined_gate(gates: &'static std::sync::atomic::AtomicUsize) {
        TestCoin::can_refund_htlc.mock_safe(move |_, _| {
            gates.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            advance_test_clock();
            MockResult::Return(Box::new(futures01::future::err(undetermined_read())))
        });
    }

    fn refund_failed_text(events: &[MakerSwapEvent]) -> String {
        match events {
            [MakerSwapEvent::MakerPaymentRefundFailed(err)] => err.error.clone(),
            other => panic!("expected the refund failure, got {other:?}"),
        }
    }

    /// A gate that opens (`CanRefundNow`) before `wait_refund_until()` with a look that stays undetermined ends
    /// the step one hour after it opened, with the text that names the cause and the fix.
    #[test]
    fn r100_an_undetermined_look_ends_an_hour_after_the_gate_opened_with_the_fix_text() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, mut published) = maker_swap_after_the_claim_step(100, vec![spend_failed_event()]);
        let start = start_test_clock();
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_undetermined_taker_payment_search(&SEARCHES);
        mock_refund_counting(&SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_paced(0.01, test_clock)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        let text = refund_failed_text(&events);
        assert!(
            text.contains("the look for a spend or refund of the taker payment on ticker"),
            "{text}"
        );
        assert!(text.contains("the maker payment is not refunded"), "{text}");
        assert!(text.contains("no two nodes agreed"), "{text}");
        assert!(text.contains("`swap_evidence_node`"), "{text}");
        assert!(text.ends_with("then run `recover_funds_of_swap`"), "{text}");
        assert_eq!(
            SEARCHES.load(Ordering::SeqCst),
            4,
            "the first answer past the hour ends the step"
        );
        assert_eq!(test_clock(), start + 4 * UNDETERMINED_ANSWER_SECS);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is built");
        assert_eq!(published_count(&mut published), 0);
    }

    /// A gate that opens after `wait_refund_until()` with an undetermined look does not end the step at once: it
    /// ends one hour after the gate opened.
    #[test]
    fn r100_a_gate_that_opens_after_the_refund_deadline_keeps_waiting_for_an_hour() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        // The lock time passed 3701 s ago: `wait_refund_until()` has passed.
        let (maker_swap, _published) = maker_swap_after_the_claim_step(3_701, vec![spend_failed_event()]);
        let start = start_test_clock();
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_undetermined_taker_payment_search(&SEARCHES);
        mock_refund_counting(&SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_paced(0.01, test_clock)).unwrap();

        assert!(refund_failed_text(&events).contains("swap_evidence_node"));
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 4);
        assert_eq!(test_clock(), start + 4 * UNDETERMINED_ANSWER_SECS);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    }

    /// A refund step that starts long after `wait_refund_until()`, with the gate open and the look at the taker
    /// payment undetermined, does not end at once: the hour counts from the gate opening, which came before the
    /// first undetermined look, and no refund is sent.
    #[test]
    fn r100_an_undetermined_look_long_after_the_refund_deadline_ends_an_hour_after_the_gate_opened() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        // The lock time passed 5000 s ago: `wait_refund_until()` passed 1300 s ago.
        let (maker_swap, mut published) = maker_swap_after_the_claim_step(5_000, vec![spend_failed_event()]);
        let start = start_test_clock();
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_undetermined_taker_payment_search(&SEARCHES);
        mock_refund_counting(&SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_paced(0.01, test_clock)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        assert!(refund_failed_text(&events).contains("swap_evidence_node"));
        assert!(
            SEARCHES.load(Ordering::SeqCst) > 1,
            "the first undetermined look does not end the step"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 4);
        assert_eq!(test_clock(), start + 4 * UNDETERMINED_ANSWER_SECS);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is built");
        assert_eq!(published_count(&mut published), 0);
    }

    /// An undetermined gate at or after the lock time starts the hour; the step ends one hour after the first
    /// such answer with the refundability text, and no refund is sent.
    #[test]
    fn r100_an_undetermined_gate_after_the_lock_starts_the_hour_and_ends_at_its_cap() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        // Past `wait_refund_until()`, so only the hour from the first undetermined answer counts.
        let (maker_swap, _published) = maker_swap_ready_to_refund(3_701);
        let start = start_test_clock();
        mock_undetermined_gate(&GATES);
        mock_refund_counting(&SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_paced(0.01, test_clock)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        let text = refund_failed_text(&events);
        assert!(text.contains("the refundability check on ticker"), "{text}");
        assert!(text.contains("swap_evidence_node"), "{text}");
        assert!(text.contains("recover_funds_of_swap"), "{text}");
        // The first answer (at 1000 s) starts the hour; the fifth is the first at or past 1000 + 3700 s.
        assert_eq!(GATES.load(Ordering::SeqCst), 5);
        assert_eq!(test_clock(), start + 5 * UNDETERMINED_ANSWER_SECS);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    }

    /// The refund gate answering an undetermined chain time is read again; no refund is sent meanwhile.
    #[test]
    fn r100_an_undetermined_gate_is_retried_without_a_refund() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, _published) = maker_swap_ready_to_refund(100);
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
        mock_refund_counting(&SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(GATES.load(Ordering::SeqCst), 3);
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
    }

    // ---------------------------------------------------------------------------------------------
    // CRD ch.51 §51.6G, status note of 2026-12-19, T83: one more attempt on one host's answer at the cap.
    // ---------------------------------------------------------------------------------------------

    use crate::mm2::lp_swap::one_host_followup::read_of_two_hosts;

    /// The refund gate read from two hosts that say `answers` (past the lock or not). An undetermined answer takes
    /// [`UNDETERMINED_ANSWER_SECS`] on the test clock.
    fn mock_gate_of_two_hosts(answers: [Option<bool>; 2], gates: &'static AtomicUsize) {
        use futures::{FutureExt, TryFutureExt};
        TestCoin::can_refund_htlc.mock_safe(move |_, _| {
            gates.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let read = async move {
                let past = read_of_two_hosts(answers).await;
                if past.is_err() {
                    advance_test_clock();
                }
                past.map(|past| match past {
                    true => CanRefundHtlc::CanRefundNow,
                    false => CanRefundHtlc::HaveToWait(1),
                })
            };
            MockResult::Return(Box::new(read.boxed().compat()))
        });
    }

    /// The refund gate read from two hosts whose answers change from read to read: the read with the index `read`,
    /// counted from zero, gets `answers(read)`. An undetermined answer takes [`UNDETERMINED_ANSWER_SECS`] on the test
    /// clock.
    fn mock_gate_of_two_hosts_by_read(answers: fn(usize) -> [Option<bool>; 2], gates: &'static AtomicUsize) {
        use futures::{FutureExt, TryFutureExt};
        TestCoin::can_refund_htlc.mock_safe(move |_, _| {
            let index = gates.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let read = async move {
                let past = read_of_two_hosts(answers(index)).await;
                if past.is_err() {
                    advance_test_clock();
                }
                past.map(|past| match past {
                    true => CanRefundHtlc::CanRefundNow,
                    false => CanRefundHtlc::HaveToWait(1),
                })
            };
            MockResult::Return(Box::new(read.boxed().compat()))
        });
    }

    /// The gate answers of a run whose one answering host says "the lock time has not passed" up to the read with
    /// the index 7, and "it has passed" from then on: five reads up to the cap, the one more attempt (index 5), two
    /// more reads of it that wait, and the read that opens the gate.
    fn not_yet_then_open(read: usize) -> [Option<bool>; 2] {
        match read {
            0..=7 => [Some(false), None],
            _ => [Some(true), None],
        }
    }

    /// CRD ch.51 §51.6G, status note of 2026-12-19, item 2 (T83): in the one more attempt, one host's answer that the
    /// lock time has not passed is a wait: the gate is read again in the relaxing scope until it opens on one host's
    /// answer, and the refund then goes out as in the one more attempt. Before the cap the same reads wait as before.
    #[test]
    fn t83_a_single_not_yet_of_the_maker_gate_in_the_one_more_attempt_is_a_wait() {
        use std::sync::atomic::Ordering;
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (mut maker_swap, _published) = maker_swap_ready_to_refund(3_701);
        recovery_stage_two::with_a_record_of_its_own(&mut maker_swap);
        start_test_clock();
        mock_gate_of_two_hosts_by_read(not_yet_then_open, &GATES);
        mock_refund_counting(&SENDS);
        // The wait reads the tip between its sleeps, as the wait for a determined "not yet" does.
        TestCoin::current_block.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(700))));

        let (next, events) = block_on(maker_swap.refund_maker_payment_paced(0.01, test_clock)).unwrap();
        let entries = block_on(load_attempts(&maker_swap.ctx, &maker_swap.uuid)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        let text = refund_failed_text(&events);
        assert!(text.contains("was sent on one host's answer"), "{text}");
        assert_eq!(
            GATES.load(Ordering::SeqCst),
            9,
            "five reads up to the cap, the one more, two that wait and the one that opens"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        let [entry] = entries.as_slice() else {
            panic!("the record does not hold exactly one entry");
        };
        assert!(entry.sent_on_one_host);
        assert_eq!(entry.broadcast, RecoveryBroadcast::Accepted);
        let waits = logged_lines_naming(&maker_swap.uuid)
            .into_iter()
            .filter(|line| line.contains("has not passed yet, by the answer of one host"))
            .count();
        assert_eq!(waits, 1, "the wait is logged once at info");
    }

    /// The gate answers of a run whose one answering host says "the lock time has not passed" up to the read with
    /// the index 11, and "it has passed" from then on: more reads than a run whose wait ends 7_500 s after the start
    /// of the test clock makes.
    fn not_yet_past_the_end(read: usize) -> [Option<bool>; 2] {
        match read {
            0..=11 => [Some(false), None],
            _ => [Some(true), None],
        }
    }

    /// CRD ch.51 §51.6G, status note of 2026-12-19, item 2, as the maintainer decided its end (T83): the wait of the
    /// one more attempt on one host's "not yet" ends 30 days after the lock time of the maker payment; the step then
    /// ends as at the end of its one more attempt, with the same failure, nothing sent and one info line of the end.
    #[test]
    fn t83_the_wait_on_a_single_not_yet_of_the_maker_gate_ends_30_days_after_the_lock_time() {
        use crate::mm2::lp_swap::taker_swap::REOPEN_LOOKBACK_SECS;
        use std::sync::atomic::Ordering;
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        // The wait ends 7_500 s after the start of the test clock: after the second wait of the one more attempt.
        let (mut maker_swap, _published) = maker_swap_ready_to_refund(REOPEN_LOOKBACK_SECS - 7_500);
        recovery_stage_two::with_a_record_of_its_own(&mut maker_swap);
        start_test_clock();
        mock_gate_of_two_hosts_by_read(not_yet_past_the_end, &GATES);
        mock_refund_counting(&SENDS);
        TestCoin::current_block.mock_safe(|_| MockResult::Return(Box::new(futures01::future::ok(700))));

        let (next, events) = block_on(maker_swap.refund_maker_payment_paced(0.01, test_clock)).unwrap();
        let entries = block_on(load_attempts(&maker_swap.ctx, &maker_swap.uuid)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        let text = refund_failed_text(&events);
        assert!(text.contains("the refundability check on ticker"), "{text}");
        assert_eq!(
            GATES.load(Ordering::SeqCst),
            8,
            "five reads up to the cap, the one more, two that wait and the one at the end"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        assert!(entries.is_empty());
        let lines = logged_lines_naming(&maker_swap.uuid);
        let count = |words: &str| lines.iter().filter(|line| line.contains(words)).count();
        assert_eq!(count("has not passed yet, by the answer of one host"), 1);
        assert_eq!(
            count("ended 30 days after that lock time; the step ends as at the end of its one more attempt"),
            1,
            "the end is logged once at info"
        );
    }

    /// The refund step of a maker swap past its refund deadline, with a record of its own, whose gate reads two hosts
    /// that say `answers`. Returns the swap, what follows the step, its events, the number of gate reads and of sends,
    /// and the entries of the record.
    fn maker_refund_step_with_gate(
        answers: [Option<bool>; 2],
        gates: &'static AtomicUsize,
        sends: &'static AtomicUsize,
    ) -> (
        MakerSwap,
        Option<MakerSwapCommand>,
        Vec<MakerSwapEvent>,
        Vec<RecoveryEntry>,
    ) {
        let (mut maker_swap, _published) = maker_swap_ready_to_refund(3_701);
        recovery_stage_two::with_a_record_of_its_own(&mut maker_swap);
        start_test_clock();
        mock_gate_of_two_hosts(answers, gates);
        mock_refund_counting(sends);
        let (next, events) = block_on(maker_swap.refund_maker_payment_paced(0.01, test_clock)).unwrap();
        let entries = block_on(load_attempts(&maker_swap.ctx, &maker_swap.uuid)).unwrap();
        (maker_swap, next, events, entries)
    }

    /// T83: a gate whose reads waited only because one of two hosts answered is read once more at its cap, now on
    /// one host's answer. The refund goes out, the step ends with its failure event naming the refund, the record
    /// holds the refund with the member, and one warning is logged.
    #[test]
    fn t83_the_maker_refund_step_sends_on_one_hosts_answer_at_its_cap() {
        use crate::mm2::lp_swap::recovery_record::RecoveryOrigin;
        use std::sync::atomic::Ordering;
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);

        let (maker_swap, next, events, entries) = maker_refund_step_with_gate([Some(true), None], &GATES, &SENDS);

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        let refund: TransactionEnum = eth_tx_for_test().into();
        let text = refund_failed_text(&events);
        assert!(text.contains("was sent on one host's answer"), "{text}");
        assert!(text.ends_with(&format!("{:02x}", refund.tx_hash())), "{text}");
        assert_eq!(
            GATES.load(Ordering::SeqCst),
            6,
            "five reads up to the cap and the one more"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
        let [entry] = entries.as_slice() else {
            panic!("the record does not hold exactly one entry");
        };
        assert!(entry.sent_on_one_host);
        assert_eq!(entry.origin, RecoveryOrigin::Swap);
        assert_eq!(entry.broadcast, RecoveryBroadcast::Accepted);
        assert_eq!(entry.action, Some(RecoveredSwapAction::RefundedMyPayment));
        assert_eq!(entry.confirmed_at, None);
        assert!(entry.tx_hash == Some(refund.tx_hash()), "not the hash of the refund");
        assert_eq!(
            crate::mm2::lp_swap::recovery_record::recovered_later_of(&entries, false),
            None
        );
        let warnings = logged_lines_naming(&maker_swap.uuid)
            .into_iter()
            .filter(|line| line.contains("took the answer of one host"))
            .count();
        assert_eq!(warnings, 1);
    }

    /// T83: two hosts that differ, and hosts of which none answers, end the step at its cap as before: no refund on
    /// one host's answer and no entry. A read whose two hosts agree refunds as before, without the member.
    #[test]
    fn t83_the_maker_refund_step_ends_as_before_unless_one_host_answers_toward_the_refund() {
        use std::sync::atomic::Ordering;
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static NO_ANSWER_GATES: AtomicUsize = AtomicUsize::new(0);
        static NO_ANSWER_SENDS: AtomicUsize = AtomicUsize::new(0);
        static AWAY_GATES: AtomicUsize = AtomicUsize::new(0);
        static AWAY_SENDS: AtomicUsize = AtomicUsize::new(0);
        static AGREED_GATES: AtomicUsize = AtomicUsize::new(0);
        static AGREED_SENDS: AtomicUsize = AtomicUsize::new(0);

        let (_, _, events, entries) = maker_refund_step_with_gate([Some(true), Some(false)], &GATES, &SENDS);
        assert!(refund_failed_text(&events).contains("the refundability check on ticker"));
        assert_eq!(GATES.load(Ordering::SeqCst), 5, "no read after the cap");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        assert!(entries.is_empty());

        // No host answers: the one more attempt gets no answer either and sends nothing.
        let (_, _, events, entries) = maker_refund_step_with_gate([None, None], &NO_ANSWER_GATES, &NO_ANSWER_SENDS);
        assert!(refund_failed_text(&events).contains("the refundability check on ticker"));
        assert_eq!(NO_ANSWER_GATES.load(Ordering::SeqCst), 6);
        assert_eq!(NO_ANSWER_SENDS.load(Ordering::SeqCst), 0);
        assert!(entries.is_empty());

        // One answering host that says the lock time has not passed is a wait in the one more attempt (see
        // `t83_a_single_not_yet_of_the_maker_gate_in_the_one_more_attempt_is_a_wait`); two hosts that differ about
        // it, one of which says so, end the step as above.
        let (_, _, events, entries) = maker_refund_step_with_gate([Some(false), Some(true)], &AWAY_GATES, &AWAY_SENDS);
        assert!(refund_failed_text(&events).contains("the refundability check on ticker"));
        assert_eq!(AWAY_GATES.load(Ordering::SeqCst), 5, "no read after the cap");
        assert_eq!(AWAY_SENDS.load(Ordering::SeqCst), 0);
        assert!(entries.is_empty());

        let (_, _, events, entries) =
            maker_refund_step_with_gate([Some(true), Some(true)], &AGREED_GATES, &AGREED_SENDS);
        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(AGREED_SENDS.load(Ordering::SeqCst), 1);
        assert!(entries.is_empty());
    }

    /// T83: the maker's look at the taker payment is never read on one host's answer, also in the one more attempt
    /// of its gate: the step ends at the cap of the look and sends nothing.
    #[test]
    fn t83_the_makers_look_at_the_taker_payment_is_not_relaxed() {
        use std::sync::atomic::Ordering;
        static GATES: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        let (mut maker_swap, _published) = maker_swap_after_the_claim_step(3_701, vec![spend_failed_event()]);
        recovery_stage_two::with_a_record_of_its_own(&mut maker_swap);
        start_test_clock();
        mock_gate_of_two_hosts([Some(true), None], &GATES);
        // The look is made as a coin that marked "not spent" toward the send would make it.
        TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
            SEARCHES.fetch_add(1, Ordering::SeqCst);
            let look = async {
                let not_spent = read_of_two_hosts([Some(true), None]).await;
                if not_spent.is_err() {
                    advance_test_clock();
                }
                not_spent.map(|_| None)
            };
            MockResult::Return(Box::pin(look))
        });
        mock_refund_counting(&SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_paced(0.01, test_clock)).unwrap();

        let text = refund_failed_text(&events);
        assert!(
            text.contains("the look for a spend or refund of the taker payment on ticker"),
            "{text}"
        );
        assert_eq!(GATES.load(Ordering::SeqCst), 6);
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 1);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        let entries = block_on(load_attempts(&maker_swap.ctx, &maker_swap.uuid)).unwrap();
        assert!(entries.is_empty());
    }

    /// A maker swap at the step that validates the taker payment, whose deadline is `deadline_in_secs` from now.
    fn maker_swap_validating_taker_payment(deadline_in_secs: i64) -> MakerSwap {
        let (maker_swap, _, _) = maker_swap_with_saved_htlc_key();
        {
            let mut w = maker_swap.w();
            w.taker_payment = Some(TransactionIdentifier {
                tx_hex: vec![3u8].into(),
                tx_hash: vec![4u8].into(),
                chain_refund: None,
            });
            w.data.lock_duration = 0;
            w.data.started_at = (now_ms() / 1000).saturating_add_signed(deadline_in_secs);
        }
        TestCoin::wait_for_confirmations
            .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
        maker_swap
    }

    /// The taker payment's check is repeated while it is undetermined, then the swap goes on.
    #[test]
    fn r100_an_undetermined_taker_payment_check_is_repeated_and_the_swap_goes_on() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CHECKS: AtomicUsize = AtomicUsize::new(0);
        let maker_swap = maker_swap_validating_taker_payment(100);
        TestCoin::validate_taker_payment.mock_safe(|_, _| {
            let answer: Box<dyn futures01::Future<Item = (), Error = String> + Send> =
                if CHECKS.fetch_add(1, Ordering::SeqCst) < 2 {
                    Box::new(futures01::future::err(undetermined_read()))
                } else {
                    Box::new(futures01::future::ok(()))
                };
            MockResult::Return(answer)
        });

        let (next, events) = block_on(maker_swap.validate_taker_payment_paced(0.01)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::SpendTakerPayment)), "{next:?}");
        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::TakerPaymentValidatedAndConfirmed]),
            "{events:?}"
        );
        assert_eq!(CHECKS.load(Ordering::SeqCst), 3);
    }

    /// A check that stays undetermined until the step's deadline fails as any failed check does.
    #[test]
    fn r100_an_undetermined_taker_payment_check_fails_at_the_deadline() {
        let maker_swap = maker_swap_validating_taker_payment(0);
        TestCoin::validate_taker_payment
            .mock_safe(|_, _| MockResult::Return(Box::new(futures01::future::err(undetermined_read()))));

        let (next, events) = block_on(maker_swap.validate_taker_payment_paced(0.01)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::RefundMakerPayment)), "{next:?}");
        assert!(
            matches!(events.as_slice(), [
                MakerSwapEvent::TakerPaymentValidateFailed(_),
                MakerSwapEvent::MakerPaymentWaitRefundStarted { .. }
            ]),
            "{events:?}"
        );
    }

    /// A gate that opens after `wait_refund_until()` with a look that fails for a plain reason does not end the
    /// step at once: it ends one hour after the gate opened, naming the kind of failure.
    #[test]
    fn an_unreadable_taker_chain_after_the_deadline_ends_an_hour_after_the_gate_opened() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, _published) = maker_swap_after_the_claim_step(3_701, vec![spend_failed_event()]);
        let start = start_test_clock();
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_failing_taker_payment_search("error sending request for url (http://node.example:443/)", &SEARCHES);
        mock_refund_counting(&SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_paced(0.01, test_clock)).unwrap();

        let text = refund_failed_text(&events);
        assert!(text.contains("(the search failed or did not finish)"), "{text}");
        assert!(!text.contains("node.example") && !text.contains("http"), "{text}");
        assert!(!text.contains("swap_evidence_node"), "{text}");
        assert!(
            SEARCHES.load(Ordering::SeqCst) > 1,
            "the first failed look does not end the step"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 4);
        assert_eq!(test_clock(), start + 4 * UNDETERMINED_ANSWER_SECS);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    }

    /// A claim that is found but not confirmed keeps its own text and the plain `wait_refund_until()` cap.
    #[test]
    fn a_found_but_unconfirmed_claim_ends_at_the_refund_deadline_with_its_own_text() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static CHECKS: AtomicUsize = AtomicUsize::new(0);
        // `wait_refund_until()` has passed, so the first unconfirmed look ends the step.
        let (maker_swap, _published) = maker_swap_after_the_claim_step(3_701, vec![spend_failed_event()]);
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_taker_payment_search(
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            &SEARCHES,
        );
        mock_spend_confirmation(|| Err("not confirmed".to_owned()), &CHECKS);
        mock_refund_counting(&SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        let text = refund_failed_text(&events);
        assert!(text.contains("is found but not confirmed"), "{text}");
        assert!(text.contains("manual recovery applies"), "{text}");
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 1);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_swap_that_never_reached_the_claim_step_refunds_without_a_search() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, _published) =
            maker_swap_after_the_claim_step(100, vec![MakerSwapEvent::TakerPaymentValidateFailed(
                ERRL!("validation failed").into(),
            )]);
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_taker_payment_search(
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            &SEARCHES,
        );
        mock_refund_counting(&SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(
            SEARCHES.load(Ordering::SeqCst),
            0,
            "the taker coin's chain is not searched"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_swap_without_a_taker_payment_refunds_without_a_search() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, _published) = maker_swap_ready_to_refund(100);
        maker_swap.apply_event(spend_failed_event());
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_taker_payment_search(
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            &SEARCHES,
        );
        mock_refund_counting(&SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 0);
    }

    /// A restart after the claim confirmation failed: the saved log ends in the two events that send the swap
    /// back to the refund, and the flag is set by the replay of the log.
    #[test]
    fn a_restored_swap_after_a_failed_claim_confirmation_does_not_refund_a_spent_taker_payment() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        let mut saved: MakerSavedSwap = json::from_str(SAVED_WITH_MAKER_COIN_HTLC_PUB).unwrap();
        saved.events.truncate(2);
        // The fixture has no taker coin key: save one, so the search is checked against it.
        let saved_taker_pub = match &mut saved.events[0].event {
            MakerSwapEvent::Started(data) => {
                data.taker_coin_htlc_pubkey = data.maker_coin_htlc_pubkey;
                let pubkey: H264 = data.taker_coin_htlc_pubkey.unwrap().into();
                pubkey
            },
            other => panic!("unexpected first event {other:?}"),
        };
        let negotiated_locktime = match &saved.events[1].event {
            MakerSwapEvent::Negotiated(data) => data.taker_payment_locktime,
            other => panic!("unexpected second event {other:?}"),
        };
        let at = saved.events[0].timestamp;
        let tx = |b: u8| TransactionIdentifier {
            tx_hex: vec![b].into(),
            tx_hash: vec![b + 1].into(),
            chain_refund: None,
        };
        for event in [
            MakerSwapEvent::TakerFeeValidated(tx(1)),
            MakerSwapEvent::MakerPaymentSent(tx(3)),
            MakerSwapEvent::TakerPaymentReceived(tx(5)),
            MakerSwapEvent::TakerPaymentValidatedAndConfirmed,
            MakerSwapEvent::TakerPaymentSpent(tx(7)),
            MakerSwapEvent::TakerPaymentSpendConfirmStarted,
            spend_confirm_failed_event(),
            MakerSwapEvent::MakerPaymentWaitRefundStarted { wait_until: at },
        ] {
            saved.events.push(MakerSavedEvent { timestamp: at, event });
        }
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);
        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        let (maker_swap, command) = MakerSwap::load_from_saved(
            ctx.clone(),
            MmCoinEnum::Test(TestCoin::default()),
            MmCoinEnum::Test(TestCoin::default()),
            crate::mm2::lp_swap::recorded_by_maker(saved, &ctx),
        )
        .unwrap();
        assert!(matches!(command, Some(MakerSwapCommand::RefundMakerPayment)));
        assert!(maker_swap.taker_payment_spend_attempted.load(Ordering::Relaxed));
        maker_swap.w().data.maker_payment_lock = now_ms() / 1000 - 100;
        let (tx, _rx) = futures::channel::mpsc::channel(10);
        crate::mm2::lp_network::P2PContext::new(tx).store_to_mm_arc(&maker_swap.ctx);
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        static SEARCH_TIME_LOCK: AtomicUsize = AtomicUsize::new(0);
        static SEARCH_MY_PUB: PaMutex<Vec<u8>> = parking_lot::const_mutex(Vec::new());
        TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, time_lock, my_pub, _, _, _, _, _| {
            SEARCHES.fetch_add(1, Ordering::SeqCst);
            SEARCH_TIME_LOCK.store(time_lock as usize, Ordering::SeqCst);
            *SEARCH_MY_PUB.lock() = my_pub.to_vec();
            MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                eth_tx_for_test().into(),
            ))))))
        });
        static CHECKS: AtomicUsize = AtomicUsize::new(0);
        mock_spend_confirmation(|| Ok(()), &CHECKS);
        mock_refund_counting(&SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::TakerPaymentSpendConfirmed]),
            "{events:?}"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is built");
        assert_eq!(
            SEARCH_TIME_LOCK.load(Ordering::SeqCst),
            negotiated_locktime as usize,
            "the search uses the restored taker payment lock time"
        );
        assert_eq!(
            *SEARCH_MY_PUB.lock(),
            saved_taker_pub.as_slice().to_vec(),
            "the search uses the saved taker coin key"
        );
    }

    // ---------------------------------------------------------------------------------------------
    // CRD ch.51 T35: a restart before the outcome of the claim is saved.
    // ---------------------------------------------------------------------------------------------

    /// A swap restored from a saved log that ends at `TakerPaymentValidatedAndConfirmed` (no claim event),
    /// with the maker payment's lock in the past and the refund gate open.
    fn restored_swap_before_the_claim(started_at_age_secs: u64) -> (MakerSwap, Option<MakerSwapCommand>) {
        use std::sync::atomic::AtomicUsize;
        let mut saved: MakerSavedSwap = json::from_str(SAVED_WITH_MAKER_COIN_HTLC_PUB).unwrap();
        saved.events.truncate(2);
        match &mut saved.events[0].event {
            MakerSwapEvent::Started(data) => data.taker_coin_htlc_pubkey = data.maker_coin_htlc_pubkey,
            other => panic!("unexpected first event {other:?}"),
        }
        let at = saved.events[0].timestamp;
        let tx = |b: u8| TransactionIdentifier {
            tx_hex: vec![b].into(),
            tx_hash: vec![b + 1].into(),
            chain_refund: None,
        };
        for event in [
            MakerSwapEvent::TakerFeeValidated(tx(1)),
            MakerSwapEvent::MakerPaymentSent(tx(3)),
            MakerSwapEvent::TakerPaymentReceived(tx(5)),
            MakerSwapEvent::TakerPaymentValidatedAndConfirmed,
        ] {
            saved.events.push(MakerSavedEvent { timestamp: at, event });
        }
        let key_pair =
            key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                .unwrap();
        let ctx = test_ctx_with_netid(key_pair);
        TestCoin::ticker.mock_safe(|_| MockResult::Return("ticker"));
        TestCoin::swap_contract_address.mock_safe(|_| MockResult::Return(None));
        let (maker_swap, command) = MakerSwap::load_from_saved(
            ctx.clone(),
            MmCoinEnum::Test(TestCoin::default()),
            MmCoinEnum::Test(TestCoin::default()),
            crate::mm2::lp_swap::recorded_by_maker(saved, &ctx),
        )
        .unwrap();
        // The fixture dates from 2019: move the start to `age` seconds ago, so the claim window is judged as in a
        // swap that is running now.
        maker_swap.w().data.started_at = now_ms() / 1000 - started_at_age_secs;
        maker_swap.w().data.maker_payment_lock = now_ms() / 1000 - 100;
        let (tx, rx) = futures::channel::mpsc::channel(10);
        crate::mm2::lp_network::P2PContext::new(tx).store_to_mm_arc(&maker_swap.ctx);
        // Keep the receiver alive for the whole test so publishing does not fail.
        Box::leak(Box::new(rx));
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        (maker_swap, command)
    }

    /// Mocks the claim send to fail, counting the calls.
    fn mock_claim_send_failing(sends: &'static std::sync::atomic::AtomicUsize) {
        TestCoin::send_maker_spends_taker_payment.mock_safe(move |_, _, _, _, _, _, _| {
            sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let failed: coins::TransactionFut = Box::new(futures01::future::err(coins::TransactionErr::Plain(
                "the claim is already on the chain".to_owned(),
            )));
            MockResult::Return(failed)
        });
    }

    /// Runs the claim step on a restored swap, checks it ends in the refund stage with `TakerPaymentSpendFailed`,
    /// and applies the events as the swap loop would.
    fn run_failed_claim_step(maker_swap: &MakerSwap) -> String {
        use std::sync::atomic::Ordering;
        assert!(!maker_swap.taker_payment_spend_attempted.load(Ordering::Relaxed));
        let (next, events) = block_on(maker_swap.spend_taker_payment()).unwrap();
        assert!(matches!(next, Some(MakerSwapCommand::RefundMakerPayment)));
        let text = match events.first() {
            Some(MakerSwapEvent::TakerPaymentSpendFailed(err)) => err.error.clone(),
            other => panic!("unexpected first event {other:?}"),
        };
        for event in events {
            maker_swap.apply_event(event);
        }
        assert!(maker_swap.taker_payment_spend_attempted.load(Ordering::Relaxed));
        text
    }

    fn assert_refund_stage_finds_the_claim(
        maker_swap: &MakerSwap,
        searches: &'static std::sync::atomic::AtomicUsize,
        refund_sends: &'static std::sync::atomic::AtomicUsize,
    ) {
        use std::sync::atomic::Ordering;
        let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();
        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        assert!(
            matches!(events.as_slice(), [
                MakerSwapEvent::TakerPaymentSpent(_),
                MakerSwapEvent::TakerPaymentSpendConfirmed
            ]),
            "{events:?}"
        );
        assert!(searches.load(Ordering::SeqCst) >= 1, "the taker payment is searched");
        assert_eq!(refund_sends.load(Ordering::SeqCst), 0, "no refund is built");
    }

    /// T35 items 1 and 2: the claim sent before the restart is on the chain, so the second send fails and the
    /// refund stage finds the claim instead of refunding.
    #[test]
    fn a_restart_before_the_claim_outcome_resumes_at_the_claim_and_a_failed_resend_finds_the_claim() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CLAIM_SENDS: AtomicUsize = AtomicUsize::new(0);
        static REFUND_SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static CHECKS: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, command) = restored_swap_before_the_claim(100);
        assert!(matches!(command, Some(MakerSwapCommand::SpendTakerPayment)));
        mock_claim_send_failing(&CLAIM_SENDS);
        mock_taker_payment_search(
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            &SEARCHES,
        );
        mock_spend_confirmation(|| Ok(()), &CHECKS);
        mock_refund_counting(&REFUND_SENDS);

        let text = run_failed_claim_step(&maker_swap);

        assert!(text.contains("send_maker_spends_taker_payment"), "{text}");
        assert_eq!(CLAIM_SENDS.load(Ordering::SeqCst), 1, "the claim is sent again");
        assert_refund_stage_finds_the_claim(&maker_swap, &SEARCHES, &REFUND_SENDS);
    }

    /// T35 item 3: past four fifths of the lock duration the claim is not sent; the outcome is the same.
    #[test]
    fn a_restart_before_the_claim_outcome_after_the_claim_window_records_the_failure_without_a_send() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CLAIM_SENDS: AtomicUsize = AtomicUsize::new(0);
        static REFUND_SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static CHECKS: AtomicUsize = AtomicUsize::new(0);
        // The fixture's lock duration is 7800 s, so four fifths is 6240 s.
        let (maker_swap, command) = restored_swap_before_the_claim(7_000);
        assert!(matches!(command, Some(MakerSwapCommand::SpendTakerPayment)));
        mock_claim_send_failing(&CLAIM_SENDS);
        mock_taker_payment_search(
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            &SEARCHES,
        );
        mock_spend_confirmation(|| Ok(()), &CHECKS);
        mock_refund_counting(&REFUND_SENDS);

        let text = run_failed_claim_step(&maker_swap);

        assert!(text.contains("Timeout"), "{text}");
        assert_eq!(CLAIM_SENDS.load(Ordering::SeqCst), 0, "no claim is sent");
        assert_refund_stage_finds_the_claim(&maker_swap, &SEARCHES, &REFUND_SENDS);
    }

    /// T35 item 4 (control): the same log, nothing found by the search, so the refund is built.
    #[test]
    fn a_restart_before_the_claim_outcome_with_nothing_found_refunds_the_maker_payment() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CLAIM_SENDS: AtomicUsize = AtomicUsize::new(0);
        static REFUND_SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, command) = restored_swap_before_the_claim(100);
        assert!(matches!(command, Some(MakerSwapCommand::SpendTakerPayment)));
        mock_claim_send_failing(&CLAIM_SENDS);
        mock_taker_payment_search(|| Ok(None), &SEARCHES);
        mock_refund_counting(&REFUND_SENDS);

        run_failed_claim_step(&maker_swap);
        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(_)]),
            "{events:?}"
        );
        assert_eq!(SEARCHES.load(Ordering::SeqCst), 1);
        assert_eq!(REFUND_SENDS.load(Ordering::SeqCst), 1, "the refund is built once");
    }

    #[test]
    fn a_taker_payment_spend_that_is_found_but_not_confirmed_holds_the_refund_until_the_deadline() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static CHECKS: AtomicUsize = AtomicUsize::new(0);
        // The rounds of search and confirmation check the step makes before its clock reaches the deadline.
        const ROUNDS_BEFORE_THE_DEADLINE: u64 = 3;
        // The wall clock is already past the deadline (the lock time passed 3701 s ago), so only the step's own
        // clock holds the refund: a step that read the wall clock would end at the first round.
        let (maker_swap, mut published) = maker_swap_after_the_claim_step(3_701, vec![spend_failed_event()]);
        let deadline = maker_swap.wait_refund_until();
        TEST_NOW.with(|c| c.set(deadline - ROUNDS_BEFORE_THE_DEADLINE));
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_taker_payment_search(
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            &SEARCHES,
        );
        // Every confirmation check fails and takes one second on the test clock.
        mock_spend_confirmation(
            || {
                advance_test_clock_by(1);
                Err("not confirmed".to_owned())
            },
            &CHECKS,
        );
        mock_refund_counting(&SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_paced(0.01, test_clock)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        match events.as_slice() {
            [MakerSwapEvent::MakerPaymentRefundFailed(err)] => {
                let text = err.error.clone();
                assert!(text.contains("found but not confirmed"), "{text}");
                assert!(text.contains("ticker"), "{text}");
                assert!(text.contains("manual recovery applies"), "{text}");
            },
            other => panic!("expected a refund failure, got {other:?}"),
        }
        assert_eq!(
            SEARCHES.load(Ordering::SeqCst) as u64,
            ROUNDS_BEFORE_THE_DEADLINE,
            "the search is repeated until the deadline"
        );
        assert_eq!(
            CHECKS.load(Ordering::SeqCst) as u64,
            ROUNDS_BEFORE_THE_DEADLINE,
            "the confirmation is checked again until the deadline"
        );
        assert_eq!(
            test_clock(),
            deadline,
            "the step ends when its clock reaches the deadline"
        );
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is built");
        assert_eq!(published_count(&mut published), 0);
    }

    #[test]
    fn an_unconfirmed_taker_payment_spend_after_the_deadline_reports_at_once_and_records_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static CHECKS: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, _published) = maker_swap_after_the_claim_step(3_701, vec![spend_confirm_failed_event()]);
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_taker_payment_search(
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            &SEARCHES,
        );
        mock_spend_confirmation(|| Err("not confirmed".to_owned()), &CHECKS);
        mock_refund_counting(&SENDS);

        let (_, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        // Neither TakerPaymentSpent nor TakerPaymentSpendConfirmed is recorded for an unconfirmed claim.
        assert!(
            matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefundFailed(_)]),
            "{events:?}"
        );
        assert_eq!(CHECKS.load(Ordering::SeqCst), 1);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0);
    }

    thread_local! {
        /// The confirmations of the spend that the refund step's look finds.
        static SPEND_HAS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        /// The confirmations each check of that spend asked for.
        static CHECKS_ASKED: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Answers each confirmation check of a found spend from the `has` confirmations the spend has: confirmed when the
    /// check asks for no more. Each check takes one second on the test clock.
    fn mock_spend_with_confirmations(has: u64) {
        SPEND_HAS.with(|c| c.set(has));
        CHECKS_ASKED.with(|asked| asked.borrow_mut().clear());
        TestCoin::wait_for_confirmations.mock_safe(|_, _, confirmations, _, _, _| {
            CHECKS_ASKED.with(|asked| asked.borrow_mut().push(confirmations));
            advance_test_clock_by(1);
            let answer = if confirmations <= SPEND_HAS.with(std::cell::Cell::get) {
                Ok(())
            } else {
                Err(format!(
                    "Waited too long for the transaction to be confirmed {confirmations} times"
                ))
            };
            MockResult::Return(Box::new(futures01::future::result(answer)))
        });
    }

    fn checks_asked() -> Vec<u64> { CHECKS_ASKED.with(|asked| asked.borrow().clone()) }

    fn claim_from_the_record_found() -> Result<Option<FoundSwapTxSpend>, String> {
        Ok(Some(FoundSwapTxSpend::Spent(
            coins::tendermint::CosmosTransaction::claim_from_record(vec![1, 2, 3], vec![4]).into(),
        )))
    }

    /// The claim of the taker payment is read from the HTLC record (the module shows it claimed, no claim is found):
    /// the refund step ends with `TakerPaymentSpendConfirmed` without a confirmation read, and the claim is recorded
    /// as the empty placeholder, not with its bytes.
    #[test]
    fn a_claim_read_from_the_htlc_record_is_final_without_a_confirmation_and_is_recorded_as_the_placeholder() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        static CHECKS: AtomicUsize = AtomicUsize::new(0);
        let (maker_swap, mut published) = maker_swap_after_the_claim_step(100, vec![spend_failed_event()]);
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_taker_payment_search(claim_from_the_record_found, &SEARCHES);
        mock_spend_confirmation(|| Err("not confirmed".to_owned()), &CHECKS);
        mock_refund_counting(&SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        match events.as_slice() {
            [MakerSwapEvent::TakerPaymentSpent(ident), MakerSwapEvent::TakerPaymentSpendConfirmed] => {
                assert!(ident.tx_hex.0.is_empty(), "no bytes of the stand-in are recorded");
                assert_eq!(
                    ident.tx_hash.0,
                    hex::decode("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855").unwrap()
                );
                assert!(ident.chain_refund.is_none());
            },
            other => panic!("{other:?}"),
        }
        assert_eq!(CHECKS.load(Ordering::SeqCst), 0, "no confirmation is read");
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is built");
        assert_eq!(published_count(&mut published), 0);
    }

    /// Maintainer decision of 2026-12-18: the refund step's look counts the maker's claim as confirmed only with the
    /// swap's own taker-coin count. A claim with one confirmation of three holds the refund, is looked at again, writes
    /// no `TakerPaymentSpendConfirmed`, and ends at the deadline with the failure of a claim found but not confirmed.
    #[test]
    fn a_claim_below_the_swaps_count_holds_the_refund_and_is_not_recorded_as_confirmed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SENDS: AtomicUsize = AtomicUsize::new(0);
        static SEARCHES: AtomicUsize = AtomicUsize::new(0);
        const ROUNDS_BEFORE_THE_DEADLINE: u64 = 3;
        let (maker_swap, mut published) = maker_swap_after_the_claim_step(3_701, vec![spend_failed_event()]);
        maker_swap.w().data.taker_payment_confirmations = 3;
        let deadline = maker_swap.wait_refund_until();
        TEST_NOW.with(|c| c.set(deadline - ROUNDS_BEFORE_THE_DEADLINE));
        mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
        mock_taker_payment_search(
            || Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))),
            &SEARCHES,
        );
        mock_spend_with_confirmations(1);
        mock_refund_counting(&SENDS);

        let (next, events) = block_on(maker_swap.refund_maker_payment_paced(0.01, test_clock)).unwrap();

        assert!(matches!(next, Some(MakerSwapCommand::Finish)));
        let text = refund_failed_text(&events);
        assert!(text.contains("is found but not confirmed"), "{text}");
        assert!(text.contains("manual recovery applies"), "{text}");
        assert_eq!(checks_asked(), [3, 3, 3]);
        assert_eq!(SEARCHES.load(Ordering::SeqCst) as u64, ROUNDS_BEFORE_THE_DEADLINE);
        assert_eq!(SENDS.load(Ordering::SeqCst), 0, "no refund is built");
        assert_eq!(published_count(&mut published), 0);
    }

    /// The same claim with the swap's three confirmations is recorded as before: `TakerPaymentSpent`, as the record
    /// lacks it, and `TakerPaymentSpendConfirmed`. A count of zero still asks for one confirmation.
    #[test]
    fn a_claim_at_the_swaps_count_is_recorded_as_confirmed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for (count, has, asked) in [(3, 3, 3), (0, 1, 1)] {
            let sends: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
            let searches: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
            let (maker_swap, mut published) = maker_swap_after_the_claim_step(100, vec![spend_failed_event()]);
            maker_swap.w().data.taker_payment_confirmations = count;
            mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
            mock_taker_payment_search(|| Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into()))), searches);
            mock_spend_with_confirmations(has);
            mock_refund_counting(sends);

            let (next, events) = block_on(maker_swap.refund_maker_payment_retrying(0.01)).unwrap();

            assert!(matches!(next, Some(MakerSwapCommand::Finish)));
            assert!(
                matches!(events.as_slice(), [
                    MakerSwapEvent::TakerPaymentSpent(_),
                    MakerSwapEvent::TakerPaymentSpendConfirmed
                ]),
                "count {count}: {events:?}"
            );
            assert_eq!(checks_asked(), [asked], "count {count}");
            assert_eq!(searches.load(Ordering::SeqCst), 1);
            assert_eq!(sends.load(Ordering::SeqCst), 0, "no refund is built");
            assert_eq!(published_count(&mut published), 0);
        }
    }

    #[test]
    fn the_taker_payment_search_result_is_classified_into_the_four_outcomes() {
        assert!(matches!(
            classify_taker_payment_search(Ok(Some(FoundSwapTxSpend::Spent(eth_tx_for_test().into())))),
            TakerPaymentOutcome::SpentByUs(_)
        ));
        assert!(matches!(
            classify_taker_payment_search(Ok(Some(FoundSwapTxSpend::Refunded(eth_tx_for_test().into())))),
            TakerPaymentOutcome::RefundedByTaker(_)
        ));
        assert!(matches!(
            classify_taker_payment_search(Ok(None)),
            TakerPaymentOutcome::Unspent
        ));
        assert!(matches!(
            classify_taker_payment_search(Err("boom".to_owned())),
            TakerPaymentOutcome::Undetermined(reason) if reason == "boom"
        ));
    }

    /// CRD ch.51 §51.6J: the entry before a broadcast (T47), the recovery preview (T48), the repeated recovery (T49) and
    /// the run's own entry (T50), maker side, with the stub coin.
    mod recovery_stage_two {
        use super::*;
        use crate::mm2::lp_swap::recovery_record::{RecordedTx, RecoveryOrigin, RefusedTx};
        use coins::broadcast_watch::{hand_over_built, hand_over_outcome, BroadcastOutcome, RecordedRebroadcast};
        use std::cell::RefCell;
        use std::sync::atomic::Ordering;

        thread_local! {
            /// The node and the uuid of the record of the attempt the stub runs in.
            static ATTEMPT: RefCell<Option<(MmArc, Uuid)>> = const { RefCell::new(None) };
            /// The entries of that record on disk at each moment the stub broadcast.
            static AT_BROADCAST: RefCell<Vec<Vec<RecoveryEntry>>> = const { RefCell::new(Vec::new()) };
        }

        /// Notes the entries of the record of the attempt as they are on disk now.
        async fn note_the_record_on_disk() {
            if let Some((ctx, uuid)) = ATTEMPT.with(|a| a.borrow().clone()) {
                let entries = load_attempts(&ctx, &uuid).await.unwrap_or_default();
                AT_BROADCAST.with(|seen| seen.borrow_mut().push(entries));
            }
        }

        fn seen_at_broadcast() -> Vec<Vec<RecoveryEntry>> { AT_BROADCAST.with(|seen| seen.borrow().clone()) }

        /// A send of a covered coin as the stub plays it: each of `sends` is handed over, broadcast (the record on disk
        /// is noted at that moment) and its outcome handed over; the send ends as the last outcome says. An outcome
        /// `None` is a broadcast that never ends.
        fn handing_over(sends: Vec<(TransactionEnum, Option<BroadcastOutcome>)>) -> coins::TransactionFut {
            Box::new(futures::TryFutureExt::compat(Box::pin(async move {
                let mut last = Err(TransactionErr::Plain("nothing was sent".to_owned()));
                for (tx, outcome) in sends {
                    hand_over_built(|| tx.clone()).await;
                    note_the_record_on_disk().await;
                    let Some(outcome) = outcome else {
                        return futures::future::pending().await;
                    };
                    hand_over_outcome(|| outcome.clone());
                    last = match outcome {
                        BroadcastOutcome::Accepted => Ok(tx),
                        BroadcastOutcome::Refused(text) | BroadcastOutcome::Unknown(text) => {
                            Err(TransactionErr::Plain(text))
                        },
                    };
                }
                last
            })))
        }

        /// Moves `swap` to a node of its own whose records are kept in a new temporary directory, under a uuid of its
        /// own, so that its record and its log lines are this test's. Returns the directory.
        pub(super) fn with_a_record_of_its_own(swap: &mut MakerSwap) -> std::path::PathBuf {
            let dbdir = std::env::temp_dir().join(format!("kdf-recovery-record-{}", Uuid::new_v4()));
            let key_pair =
                key_pair_from_seed("spice describe gravity federal blast come thank unfair canal monkey style afraid")
                    .unwrap();
            swap.ctx = MmCtxBuilder::default()
                .with_conf(json!({ "netid": 8762, "dbdir": dbdir.to_string_lossy() }))
                .with_secp256k1_key_pair(key_pair)
                .into_mm_arc();
            swap.uuid = Uuid::new_v4();
            let (tx_sender, rx) = futures::channel::mpsc::channel(10);
            crate::mm2::lp_network::P2PContext::new(tx_sender).store_to_mm_arc(&swap.ctx);
            Box::leak(Box::new(rx));
            dbdir
        }

        /// One recorded attempt of `swap`'s recovery into its own record, with the recorded transactions `recorded`
        /// (the member `use_recorded_tx`): the answer and the entries afterwards.
        fn attempt(
            swap: &MakerSwap,
            recorded: Vec<RecordedTx>,
            bound: std::time::Duration,
        ) -> (Result<RecoveredSwap, String>, Vec<RecoveryEntry>) {
            ATTEMPT.with(|a| *a.borrow_mut() = Some((swap.ctx.clone(), swap.uuid)));
            AT_BROADCAST.with(|seen| seen.borrow_mut().clear());
            let answer = block_on(recorded_attempt(
                &swap.ctx,
                swap.uuid,
                RecoveryStages::for_legacy(recorded),
                |stages| swap.recover_funds_traced(bound, stages),
            ));
            (answer, block_on_entries(&swap.ctx, &swap.uuid))
        }

        fn eth_tx() -> TransactionEnum { eth_tx_for_test().into() }

        /// A second transaction, other than [`eth_tx`].
        fn utxo_tx() -> TransactionEnum {
            let tx: coins::utxo::UtxoTx = SEPTEMBER_PAYMENT_HEX.trim().into();
            tx.into()
        }

        fn recorded(action: RecoveredSwapAction, tx: &TransactionEnum, refused: bool) -> RecordedTx {
            RecordedTx {
                action,
                coin: "ticker".to_owned(),
                tx_hash: tx.tx_hash(),
                tx_hex: BytesJson::from(tx.tx_hex()),
                refused,
            }
        }

        /// The stub coin reads the transactions it recorded.
        fn mock_tx_reading() {
            TestCoin::tx_enum_from_bytes
                .mock_safe(|_, bytes| MockResult::Return(signed_eth_tx_from_bytes(bytes).map(TransactionEnum::from)));
        }

        fn counting(counter: &'static AtomicUsize) -> coins::TransactionFut {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::new(futures01::future::ok(eth_tx()))
        }

        fn assert_carries(entry: &RecoveryEntry, action: RecoveredSwapAction, tx: &TransactionEnum) {
            assert_eq!(entry.action, Some(action));
            assert_eq!(entry.coin.as_deref(), Some("ticker"));
            assert_eq!(entry.tx_hash, Some(tx.tx_hash()));
            assert_eq!(entry.tx_hex, Some(BytesJson::from(tx.tx_hex())));
        }

        /// T47 items 1, 2 and 6, maker refund: when the stub broadcasts, the record on disk holds the attempt's entry
        /// `sending` with the action, the coin, the hash and the hex; afterwards the one entry of the attempt is
        /// `accepted`, `refused` with the text, or `unknown`, also when the total bound is reached in the broadcast.
        /// Each write logs its line.
        #[test]
        fn t47_maker_refund_is_sending_at_its_broadcast_and_then_its_outcome() {
            for (outcome, expected) in [
                (Some(BroadcastOutcome::Accepted), RecoveryBroadcast::Accepted),
                (
                    Some(BroadcastOutcome::Refused("rejected by network rules".to_owned())),
                    RecoveryBroadcast::Refused,
                ),
                (
                    Some(BroadcastOutcome::Unknown("no answer".to_owned())),
                    RecoveryBroadcast::Unknown,
                ),
                (None, RecoveryBroadcast::Unknown),
            ] {
                let mut swap = maker_swap_before_its_refund();
                let dbdir = with_a_record_of_its_own(&mut swap);
                let sends = vec![(eth_tx(), outcome.clone())];
                TestCoin::send_maker_refunds_payment
                    .mock_safe(move |_, _, _, _, _, _, _| MockResult::Return(handing_over(sends.clone())));
                // The broadcast that never ends is ended by the total bound. Before the stub reaches it, the bound also
                // covers the write of the entry `sending`, which is forced to stable storage: a bound of a few
                // milliseconds is used up by that write on a busy disk, and the attempt then ends before the stub
                // broadcasts. The bound is far above the time of that write; the test waits for it in full.
                let bound = match outcome {
                    Some(_) => RECOVER_FUNDS_TOTAL_BOUND,
                    None => std::time::Duration::from_secs(5),
                };
                let (answer, entries) = attempt(&swap, Vec::new(), bound);

                let seen = seen_at_broadcast();
                assert_eq!(seen.len(), 1, "{outcome:?}");
                assert_eq!(seen[0].len(), 1, "{outcome:?}");
                let sending = &seen[0][0];
                assert_eq!(sending.broadcast, RecoveryBroadcast::Sending);
                assert_eq!(sending.stage, Some(RecoveryStage::RefundMyPayment));
                assert_eq!(sending.origin, RecoveryOrigin::Recovery);
                assert_carries(sending, RecoveredSwapAction::RefundedMyPayment, &eth_tx());

                assert_eq!(entries.len(), 1, "{outcome:?}");
                let entry = &entries[0];
                assert_eq!(entry.broadcast, expected, "{outcome:?}");
                assert_eq!(entry.stage, Some(RecoveryStage::RefundMyPayment));
                assert_eq!(entry.origin, RecoveryOrigin::Recovery);
                assert_carries(entry, RecoveredSwapAction::RefundedMyPayment, &eth_tx());
                assert_eq!(entry.error, answer.as_ref().err().cloned());
                if let Some(BroadcastOutcome::Refused(text)) = &outcome {
                    assert!(answer.as_ref().unwrap_err().contains(text.as_str()));
                }
                if outcome.is_none() {
                    // The total bound ended the attempt, in the stage of the refund.
                    let text = answer.as_ref().unwrap_err();
                    assert!(text.contains("did not finish within 5 s"), "{text}");
                    assert!(text.contains("refunding this node's payment"), "{text}");
                }
                assert_eq!(logged_lines_naming(&swap.uuid), vec![
                    sending.recorded_line(&swap.uuid),
                    entry.recorded_line(&swap.uuid)
                ]);
                std::fs::remove_dir_all(dbdir).ok();
            }
        }

        /// T47 item 4: a second transaction of the same attempt leaves one entry that carries it, with the first in
        /// `refused_before`; the `sending` entry of the second broadcast took the place of the first.
        #[test]
        fn t47_maker_second_transaction_of_an_attempt_lists_the_first_as_refused_before() {
            let mut swap = maker_swap_before_its_refund();
            let dbdir = with_a_record_of_its_own(&mut swap);
            TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
                MockResult::Return(handing_over(vec![
                    (utxo_tx(), Some(BroadcastOutcome::Refused("fee too low".to_owned()))),
                    (eth_tx(), Some(BroadcastOutcome::Accepted)),
                ]))
            });
            let (answer, entries) = attempt(&swap, Vec::new(), RECOVER_FUNDS_TOTAL_BOUND);
            assert!(answer.is_ok(), "{answer:?}");
            let first = RefusedTx {
                tx_hash: utxo_tx().tx_hash(),
                tx_hex: BytesJson::from(utxo_tx().tx_hex()),
                error: "fee too low".to_owned(),
            };
            let seen = seen_at_broadcast();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[1].len(), 1);
            assert_eq!(seen[1][0].broadcast, RecoveryBroadcast::Sending);
            assert_carries(&seen[1][0], RecoveredSwapAction::RefundedMyPayment, &eth_tx());
            assert_eq!(seen[1][0].refused_before, vec![first.clone()]);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].broadcast, RecoveryBroadcast::Accepted);
            assert_carries(&entries[0], RecoveredSwapAction::RefundedMyPayment, &eth_tx());
            assert_eq!(entries[0].refused_before, vec![first]);
            std::fs::remove_dir_all(dbdir).ok();
        }

        /// T47 item 3: with a store that cannot be written the transaction is broadcast all the same, the call answers
        /// as with a store that can, and the error lines name the uuid.
        #[test]
        fn t47_maker_unwritable_store_broadcasts_all_the_same() {
            static SENDS: AtomicUsize = AtomicUsize::new(0);
            TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
                SENDS.fetch_add(1, Ordering::SeqCst);
                MockResult::Return(handing_over(vec![(eth_tx(), Some(BroadcastOutcome::Accepted))]))
            });
            let mut swap = maker_swap_before_its_refund();
            let dbdir = with_a_record_of_its_own(&mut swap);
            let (expected, _) = attempt(&swap, Vec::new(), RECOVER_FUNDS_TOTAL_BOUND);
            std::fs::remove_dir_all(&dbdir).ok();

            let mut swap = maker_swap_before_its_refund();
            let dbdir = with_a_record_of_its_own(&mut swap);
            let swaps_dir = swap.ctx.dbdir().join("SWAPS");
            std::fs::create_dir_all(&swaps_dir).unwrap();
            std::fs::write(swaps_dir.join("RECOVERY"), b"not a directory").unwrap();
            SENDS.store(0, Ordering::SeqCst);
            ATTEMPT.with(|a| *a.borrow_mut() = None);
            let answer = block_on(recorded_attempt(
                &swap.ctx,
                swap.uuid,
                RecoveryStages::for_legacy(Vec::new()),
                |stages| swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages),
            ));
            assert_eq!(answer, expected);
            assert_eq!(SENDS.load(Ordering::SeqCst), 1);
            let lines = logged_lines_naming(&swap.uuid);
            assert_eq!(lines.len(), 2, "{lines:?}");
            for line in lines {
                assert!(line.starts_with(&format!(
                    "Swap {}: the recovery attempt could not be recorded: ",
                    swap.uuid
                )));
            }
            std::fs::remove_dir_all(dbdir).ok();
        }

        /// The recovery preview of `swap`: where it would send, and the answer its routine ended with.
        fn checked(swap: &MakerSwap) -> (Option<(RecoveredSwapAction, String)>, Result<RecoveredSwap, String>) {
            let stages = Arc::new(RecoveryStages::preview_only());
            let answer = block_on(swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages.clone()));
            (stages.would_send(), answer)
        }

        /// T48, maker: after the refund time with the payment unspent the check would send the refund; with the
        /// taker payment to claim it would send the claim; before the refund time it stops with the text of the
        /// call. No send of the stub coin is called.
        #[test]
        fn t48_maker_recovery_preview_stops_before_the_send() {
            static SENDS: AtomicUsize = AtomicUsize::new(0);
            TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(counting(&SENDS)));
            TestCoin::send_maker_spends_taker_payment
                .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(counting(&SENDS)));

            let swap = maker_swap_before_its_refund();
            let (would_send, _) = checked(&swap);
            assert_eq!(
                would_send,
                Some((RecoveredSwapAction::RefundedMyPayment, "ticker".to_owned()))
            );

            let swap = maker_swap_before_its_claim();
            let (would_send, _) = checked(&swap);
            assert_eq!(
                would_send,
                Some((RecoveredSwapAction::SpentOtherPayment, "ticker".to_owned()))
            );

            let swap = maker_swap_before_its_refund();
            swap.w().data.maker_payment_lock = now_ms() / 1000;
            let (would_send, answer) = checked(&swap);
            assert_eq!(would_send, None);
            assert!(answer.unwrap_err().contains("Too early to refund"));
            assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        }

        /// A fixture that gives a maker swap with a record of its own, and the record's directory.
        type SwapWithRecord = fn() -> (MakerSwap, std::path::PathBuf);

        /// A maker swap whose own payment the stub finds refunded by [`eth_tx`], with a record of its own.
        fn maker_swap_found_refunded() -> (MakerSwap, std::path::PathBuf) {
            let mut swap = maker_swap_before_its_refund();
            TestCoin::search_for_swap_tx_spend_my.mock_safe(|_, _, _, _, _, _, _, _| {
                MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Refunded(
                    eth_tx(),
                ))))))
            });
            let dbdir = with_a_record_of_its_own(&mut swap);
            (swap, dbdir)
        }

        /// A maker swap whose taker payment the stub finds claimed by [`eth_tx`], with a record of its own.
        fn maker_swap_found_claimed() -> (MakerSwap, std::path::PathBuf) {
            let mut swap = maker_swap_before_its_claim();
            TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
                MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                    eth_tx(),
                ))))))
            });
            let dbdir = with_a_record_of_its_own(&mut swap);
            (swap, dbdir)
        }

        /// A maker swap whose record holds its sent claim of the taker payment and whose recovery finds that claim, by
        /// [`eth_tx`] with a confirmation, before a refund (R75), with a record of its own.
        fn maker_swap_found_own_claim() -> (MakerSwap, std::path::PathBuf) {
            let mut swap = maker_swap_before_its_refund();
            let claim = TransactionIdentifier {
                tx_hex: BytesJson::from(eth_tx().tx_hex()),
                tx_hash: eth_tx().tx_hash(),
                chain_refund: None,
            };
            swap.w().taker_payment = Some(claim.clone());
            swap.w().taker_payment_spend = Some(claim);
            TestCoin::search_for_swap_tx_spend_other.mock_safe(|_, _, _, _, _, _, _, _| {
                MockResult::Return(Box::pin(futures::future::ready(Ok(Some(FoundSwapTxSpend::Spent(
                    eth_tx(),
                ))))))
            });
            TestCoin::wait_for_confirmations
                .mock_safe(|_, _, _, _, _, _| MockResult::Return(Box::new(futures01::future::ok(()))));
            let dbdir = with_a_record_of_its_own(&mut swap);
            (swap, dbdir)
        }

        /// T49 items 2, 3 and 9, maker: the recovery finds its payment refunded, the taker payment claimed, or its own
        /// claim of the taker payment before a refund, by a recorded transaction: the answer is that transaction in the
        /// success shape, no send is called, and the entry is `found`. A found spend that is not recorded, or no
        /// `use_recorded_tx`, gives the answer as before.
        #[test]
        fn t49_maker_found_spend_that_is_recorded_is_answered() {
            static SENDS: AtomicUsize = AtomicUsize::new(0);
            mock_tx_reading();
            TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(counting(&SENDS)));
            TestCoin::send_maker_spends_taker_payment
                .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(counting(&SENDS)));

            let setups: [(SwapWithRecord, RecoveredSwapAction); 3] = [
                (maker_swap_found_refunded, RecoveredSwapAction::RefundedMyPayment),
                (maker_swap_found_claimed, RecoveredSwapAction::SpentOtherPayment),
                (maker_swap_found_own_claim, RecoveredSwapAction::SpentOtherPayment),
            ];
            for (setup, action) in setups {
                let (swap, dbdir) = setup();
                let (answer, entries) = attempt(
                    &swap,
                    vec![recorded(action, &eth_tx(), false)],
                    RECOVER_FUNDS_TOTAL_BOUND,
                );
                assert_eq!(
                    answer,
                    Ok(RecoveredSwap {
                        action,
                        coin: "ticker".to_owned(),
                        transaction: eth_tx(),
                    })
                );
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].broadcast, RecoveryBroadcast::Found);
                assert_carries(&entries[0], action, &eth_tx());
                assert!(logged_lines_naming(&swap.uuid).contains(&format!(
                    "Swap {}: the spend found is the recorded transaction {:02x} on ticker; answering it",
                    swap.uuid,
                    eth_tx().tx_hash()
                )));
                std::fs::remove_dir_all(dbdir).ok();

                let (swap, dbdir) = setup();
                let (without, _) = attempt(&swap, Vec::new(), RECOVER_FUNDS_TOTAL_BOUND);
                assert!(without.is_err(), "{action:?}");
                let (other, entries) = attempt(
                    &swap,
                    vec![recorded(action, &utxo_tx(), false)],
                    RECOVER_FUNDS_TOTAL_BOUND,
                );
                assert_eq!(other, without);
                // The two refusals are equal, so they are one entry.
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].repeats, 2);
                assert_eq!(entries[0].broadcast, RecoveryBroadcast::None);
                std::fs::remove_dir_all(dbdir).ok();
            }
            assert_eq!(SENDS.load(Ordering::SeqCst), 0);
        }

        // CRD ch.51, status note of 2026-12-22 after R117: a recorded refund that can still be mined holds a new
        // refund back.
        mod recorded_refund_wait {
            use super::*;
            use std::sync::atomic::Ordering as AtomicOrdering;

            fn mock_sends(refunds: &'static AtomicUsize, claims: &'static AtomicUsize) {
                TestCoin::send_maker_refunds_payment
                    .mock_safe(move |_, _, _, _, _, _, _| MockResult::Return(counting(refunds)));
                TestCoin::send_maker_spends_taker_payment
                    .mock_safe(move |_, _, _, _, _, _, _| MockResult::Return(counting(claims)));
            }

            fn refund_ready() -> (MakerSwap, std::path::PathBuf) {
                let mut swap = maker_swap_before_its_refund();
                let dbdir = with_a_record_of_its_own(&mut swap);
                (swap, dbdir)
            }

            fn refund_found() -> (MakerSwap, std::path::PathBuf) { maker_swap_found_refunded() }

            fn claim_ready() -> (MakerSwap, std::path::PathBuf) {
                let mut swap = maker_swap_before_its_claim();
                let dbdir = with_a_record_of_its_own(&mut swap);
                (swap, dbdir)
            }

            fn run(
                swap: &MakerSwap,
                held: Vec<RecordedTx>,
                recorded: Vec<RecordedTx>,
            ) -> (Result<RecoveredSwap, String>, Vec<RecoveryEntry>) {
                ATTEMPT.with(|a| *a.borrow_mut() = Some((swap.ctx.clone(), swap.uuid)));
                let stages = RecoveryStages::for_legacy(recorded);
                stages.hold_back_for_recorded_refunds(held);
                let answer = block_on(recorded_attempt(&swap.ctx, swap.uuid, stages, |stages| {
                    swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages)
                }));
                (answer, entries(swap))
            }

            fn preview(
                swap: &MakerSwap,
                held: Vec<RecordedTx>,
            ) -> (Option<(RecoveredSwapAction, String)>, Result<RecoveredSwap, String>) {
                let stages = Arc::new(RecoveryStages::preview_only());
                stages.hold_back_for_recorded_refunds(held);
                let answer = block_on(swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages.clone()));
                (stages.would_send(), answer)
            }

            fn entries(swap: &MakerSwap) -> Vec<RecoveryEntry> { block_on_entries(&swap.ctx, &swap.uuid) }

            recorded_refund_wait_cases!();
        }

        thread_local! {
            static REBROADCAST: RefCell<Option<RecordedRebroadcast>> = const { RefCell::new(None) };
        }

        /// The stub's second broadcast of recorded bytes: it notes the record on disk and answers `answer`.
        fn mock_rebroadcast(answer: RecordedRebroadcast, calls: &'static AtomicUsize) {
            REBROADCAST.with(|r| *r.borrow_mut() = Some(answer));
            TestCoin::rebroadcast_recorded_spend.mock_safe(move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                let answer = REBROADCAST.with(|r| r.borrow().clone());
                MockResult::Return(Box::pin(async move {
                    note_the_record_on_disk().await;
                    answer.unwrap_or(RecordedRebroadcast::Unknown("not scripted".to_owned()))
                }))
            });
        }

        /// T49 items 4 and 5, maker refund: the recovery reaches the refund and the record holds a refund that was not
        /// refused: its bytes are broadcast again, the record holds `sending` at that moment, and nothing is built.
        /// Taken: `accepted`; refused and known: `found`; refused otherwise: the stub builds and sends; no answer:
        /// the error of R117 item 4 and `unknown` with the transaction; not broadcast: an error that says so, and
        /// `unknown` too. A refused entry or one of the other action is not broadcast again.
        #[test]
        fn t49_maker_recorded_refund_is_broadcast_again() {
            static SENDS: AtomicUsize = AtomicUsize::new(0);
            static REBROADCASTS: AtomicUsize = AtomicUsize::new(0);
            mock_tx_reading();
            // A build hands its transaction over, as a covered send does.
            TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
                SENDS.fetch_add(1, Ordering::SeqCst);
                MockResult::Return(handing_over(vec![(utxo_tx(), Some(BroadcastOutcome::Accepted))]))
            });
            let refused = |text: &str, known_to_server| RecordedRebroadcast::Refused {
                text: text.to_owned(),
                known_to_server,
            };
            // What an EVM coin answers when it broadcast nothing, because another transaction has the nonce.
            let nonce_taken = "another transaction of the address has the nonce of the recorded transaction, \
                which was not sent again";
            for (answer, broadcast, stage, builds) in [
                (
                    RecordedRebroadcast::Accepted,
                    RecoveryBroadcast::Accepted,
                    RecoveryStage::SendRecordedAgain,
                    0,
                ),
                (
                    refused("txn-already-known", true),
                    RecoveryBroadcast::Found,
                    RecoveryStage::SendRecordedAgain,
                    0,
                ),
                (
                    refused("txn-already-known", false),
                    RecoveryBroadcast::Accepted,
                    RecoveryStage::RefundMyPayment,
                    1,
                ),
                (
                    refused(nonce_taken, false),
                    RecoveryBroadcast::Accepted,
                    RecoveryStage::RefundMyPayment,
                    1,
                ),
                (
                    RecordedRebroadcast::Unknown("no answer".to_owned()),
                    RecoveryBroadcast::Unknown,
                    RecoveryStage::SendRecordedAgain,
                    0,
                ),
                (
                    RecordedRebroadcast::NotMade("the nonce may be used".to_owned()),
                    RecoveryBroadcast::Unknown,
                    RecoveryStage::SendRecordedAgain,
                    0,
                ),
            ] {
                SENDS.store(0, Ordering::SeqCst);
                REBROADCASTS.store(0, Ordering::SeqCst);
                mock_rebroadcast(answer.clone(), &REBROADCASTS);
                let mut swap = maker_swap_before_its_refund();
                let dbdir = with_a_record_of_its_own(&mut swap);
                let (result, entries) = attempt(
                    &swap,
                    vec![recorded(RecoveredSwapAction::RefundedMyPayment, &eth_tx(), false)],
                    RECOVER_FUNDS_TOTAL_BOUND,
                );
                assert_eq!(REBROADCASTS.load(Ordering::SeqCst), 1, "{answer:?}");
                assert_eq!(SENDS.load(Ordering::SeqCst), builds, "{answer:?}");
                let seen = seen_at_broadcast();
                assert_eq!(seen[0].len(), 1);
                assert_eq!(seen[0][0].broadcast, RecoveryBroadcast::Sending);
                assert_eq!(seen[0][0].stage, Some(RecoveryStage::SendRecordedAgain));
                assert_carries(&seen[0][0], RecoveredSwapAction::RefundedMyPayment, &eth_tx());
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].broadcast, broadcast, "{answer:?}");
                assert_eq!(entries[0].stage, Some(stage), "{answer:?}");
                let built = builds == 1;
                let answered_tx = if built { utxo_tx() } else { eth_tx() };
                assert_carries(&entries[0], RecoveredSwapAction::RefundedMyPayment, &answered_tx);
                let lines = logged_lines_naming(&swap.uuid);
                assert!(lines.contains(&format!(
                    "Swap {}: broadcasting the recorded transaction {:02x} on ticker again",
                    swap.uuid,
                    eth_tx().tx_hash()
                )));
                match answer {
                    RecordedRebroadcast::Unknown(_) => {
                        let text = result.unwrap_err();
                        assert!(
                            text.contains(&format!(
                                "The recorded transaction {:02x} on ticker was broadcast again and the outcome is not known: no answer",
                                eth_tx().tx_hash()
                            )),
                            "{text}"
                        );
                        assert_eq!(entries[0].error.as_deref(), Some(text.as_str()));
                    },
                    RecordedRebroadcast::NotMade(_) => {
                        let text = result.unwrap_err();
                        assert!(
                            text.ends_with(&format!(
                                "The recorded transaction {:02x} on ticker was not broadcast again, and its outcome is \
                                 not known: the nonce may be used",
                                eth_tx().tx_hash()
                            )),
                            "the error does not say that nothing was broadcast"
                        );
                        assert!(
                            entries[0].error.as_deref() == Some(text.as_str()),
                            "the entry does not hold the error of the recovery"
                        );
                    },
                    RecordedRebroadcast::Refused {
                        text,
                        known_to_server: false,
                    } => {
                        assert_eq!(result.map(|r| r.transaction), Ok(utxo_tx()));
                        assert!(
                            lines.contains(&format!(
                                "Swap {}: the recorded transaction {:02x} on ticker cannot be used: {}; going on with \
                                 the recovery",
                                swap.uuid,
                                eth_tx().tx_hash(),
                                text
                            )),
                            "no line says why the recorded transaction cannot be used"
                        );
                        // R117 item 4: the refused transaction is in the `refused_before` list of the send that
                        // followed.
                        assert_eq!(entries[0].refused_before, vec![RefusedTx {
                            tx_hash: eth_tx().tx_hash(),
                            tx_hex: BytesJson::from(eth_tx().tx_hex()),
                            error: text,
                        }]);
                    },
                    _ => assert_eq!(
                        result,
                        Ok(RecoveredSwap {
                            action: RecoveredSwapAction::RefundedMyPayment,
                            coin: "ticker".to_owned(),
                            transaction: eth_tx(),
                        })
                    ),
                }
                std::fs::remove_dir_all(dbdir).ok();
            }

            // Item 5: only a refused refund and a claim are recorded.
            SENDS.store(0, Ordering::SeqCst);
            REBROADCASTS.store(0, Ordering::SeqCst);
            let mut swap = maker_swap_before_its_refund();
            let dbdir = with_a_record_of_its_own(&mut swap);
            let (result, _) = attempt(
                &swap,
                vec![
                    recorded(RecoveredSwapAction::RefundedMyPayment, &eth_tx(), true),
                    recorded(RecoveredSwapAction::SpentOtherPayment, &eth_tx(), false),
                ],
                RECOVER_FUNDS_TOTAL_BOUND,
            );
            assert!(result.is_ok());
            assert_eq!(REBROADCASTS.load(Ordering::SeqCst), 0);
            assert_eq!(SENDS.load(Ordering::SeqCst), 1);
            std::fs::remove_dir_all(dbdir).ok();

            // Item 7, last case (R117 item 5): recorded bytes the coin cannot read end the attempt with the error text
            // before the stage `send_recorded_again`; nothing is sent and the entry is `none`.
            SENDS.store(0, Ordering::SeqCst);
            let mut swap = maker_swap_before_its_refund();
            let dbdir = with_a_record_of_its_own(&mut swap);
            let unreadable = RecordedTx {
                tx_hex: BytesJson::from(vec![1, 2, 3]),
                ..recorded(RecoveredSwapAction::RefundedMyPayment, &eth_tx(), false)
            };
            let (result, entries) = attempt(&swap, vec![unreadable], RECOVER_FUNDS_TOTAL_BOUND);
            let text = result.unwrap_err();
            assert!(
                text.contains(&format!(
                    "The recorded transaction {:02x} on ticker cannot be read: ",
                    eth_tx().tx_hash()
                )),
                "{text}"
            );
            assert_eq!(REBROADCASTS.load(Ordering::SeqCst), 0);
            assert_eq!(SENDS.load(Ordering::SeqCst), 0);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].broadcast, RecoveryBroadcast::None);
            assert_ne!(entries[0].stage, Some(RecoveryStage::SendRecordedAgain));
            std::fs::remove_dir_all(dbdir).ok();
        }

        fn kept_tx_error() -> coins::TransactionFut {
            Box::new(futures01::future::err(TransactionErr::TxRecoverable(
                eth_tx(),
                "the node did not answer".to_owned(),
            )))
        }

        /// T50, maker claim and refund: a step that ends with its failure event after an error that kept the
        /// transaction adds one entry with `origin` `swap`, `unknown`, the action, the coin, the hash, the hex and the
        /// text of the event; an error without a transaction adds none.
        #[test]
        fn t50_maker_run_failure_with_a_kept_transaction_is_recorded() {
            TestCoin::send_maker_spends_taker_payment
                .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(kept_tx_error()));
            let (mut swap, _) = restored_swap_before_the_claim(100);
            let dbdir = with_a_record_of_its_own(&mut swap);
            let (next, events) = block_on(swap.spend_taker_payment()).unwrap();
            assert!(matches!(next, Some(MakerSwapCommand::RefundMakerPayment)));
            let text = match events.first() {
                Some(MakerSwapEvent::TakerPaymentSpendFailed(err)) => err.error.clone(),
                other => panic!("{other:?}"),
            };
            let entries = block_on_entries(&swap.ctx, &swap.uuid);
            assert_eq!(entries.len(), 1);
            let entry = &entries[0];
            assert_eq!(entry.origin, RecoveryOrigin::Swap);
            assert_eq!(entry.broadcast, RecoveryBroadcast::Unknown);
            assert_eq!(entry.stage, Some(RecoveryStage::SpendOtherPayment));
            assert_carries(entry, RecoveredSwapAction::SpentOtherPayment, &eth_tx());
            assert_eq!(entry.error.as_deref(), Some(text.as_str()));
            assert_eq!(logged_lines_naming(&swap.uuid), vec![entry.recorded_line(&swap.uuid)]);
            std::fs::remove_dir_all(dbdir).ok();

            TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(kept_tx_error()));
            let (mut swap, _) = maker_swap_ready_to_refund(100);
            let dbdir = with_a_record_of_its_own(&mut swap);
            let (_, events) = block_on(swap.refund_maker_payment_retrying(0.01)).unwrap();
            let text = match events.as_slice() {
                [MakerSwapEvent::MakerPaymentRefundFailed(err)] => err.error.clone(),
                other => panic!("{other:?}"),
            };
            let entries = block_on_entries(&swap.ctx, &swap.uuid);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].origin, RecoveryOrigin::Swap);
            assert_eq!(entries[0].broadcast, RecoveryBroadcast::Unknown);
            assert_eq!(entries[0].stage, Some(RecoveryStage::RefundMyPayment));
            assert_carries(&entries[0], RecoveredSwapAction::RefundedMyPayment, &eth_tx());
            assert_eq!(entries[0].error.as_deref(), Some(text.as_str()));
            std::fs::remove_dir_all(dbdir).ok();

            // Without a kept transaction: no entry.
            static CLAIMS: AtomicUsize = AtomicUsize::new(0);
            mock_claim_send_failing(&CLAIMS);
            let (mut swap, _) = restored_swap_before_the_claim(100);
            let dbdir = with_a_record_of_its_own(&mut swap);
            block_on(swap.spend_taker_payment()).unwrap();
            assert!(block_on_entries(&swap.ctx, &swap.uuid).is_empty());
            std::fs::remove_dir_all(dbdir).ok();
        }

        /// T50: a refund refused for its lock time and sent again adds no entry for the refused send; with a store that
        /// cannot be written the step ends as it would have, and one error line names the uuid.
        #[test]
        fn t50_maker_refund_retried_adds_nothing_and_an_unwritable_store_changes_nothing() {
            static SENDS: AtomicUsize = AtomicUsize::new(0);
            mock_shielded_rejection_recognition();
            mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
            TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| {
                let answer: coins::TransactionFut = if SENDS.fetch_add(1, Ordering::SeqCst) == 0 {
                    Box::new(futures01::future::err(TransactionErr::TxRecoverable(
                        eth_tx(),
                        NON_FINAL_TEXT.to_owned(),
                    )))
                } else {
                    Box::new(futures01::future::ok(eth_tx()))
                };
                MockResult::Return(answer)
            });
            let (mut swap, _) = maker_swap_ready_to_refund(100);
            let dbdir = with_a_record_of_its_own(&mut swap);
            let (_, events) = block_on(swap.refund_maker_payment_retrying(0.01)).unwrap();
            assert!(
                matches!(events.as_slice(), [MakerSwapEvent::MakerPaymentRefunded(_)]),
                "{events:?}"
            );
            assert_eq!(SENDS.load(Ordering::SeqCst), 2);
            assert!(block_on_entries(&swap.ctx, &swap.uuid).is_empty());
            std::fs::remove_dir_all(dbdir).ok();

            TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(kept_tx_error()));
            let (mut swap, _) = maker_swap_ready_to_refund(100);
            let dbdir = with_a_record_of_its_own(&mut swap);
            let (expected_next, expected_events) = block_on(swap.refund_maker_payment_retrying(0.01)).unwrap();
            std::fs::remove_dir_all(&dbdir).ok();
            let (mut swap, _) = maker_swap_ready_to_refund(100);
            let dbdir = with_a_record_of_its_own(&mut swap);
            let swaps_dir = swap.ctx.dbdir().join("SWAPS");
            std::fs::create_dir_all(&swaps_dir).unwrap();
            std::fs::write(swaps_dir.join("RECOVERY"), b"not a directory").unwrap();
            let (next, events) = block_on(swap.refund_maker_payment_retrying(0.01)).unwrap();
            assert_eq!(format!("{next:?}"), format!("{expected_next:?}"));
            assert_eq!(format!("{events:?}"), format!("{expected_events:?}"));
            let lines = logged_lines_naming(&swap.uuid);
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].starts_with(&format!(
                "Swap {}: the recovery attempt could not be recorded: ",
                swap.uuid
            )));
            std::fs::remove_dir_all(dbdir).ok();
        }
    }

    /// CRD ch.51 §51.6M, maker side: the maker's claim send and the maker's refund send that ended with an error
    /// which kept the signed transaction, with the stub coin, a scripted read and broadcast of the kept transaction
    /// and the shortened pace.
    mod kept_sends {
        use super::recovery_stage_two::with_a_record_of_its_own;
        use super::*;
        use crate::mm2::lp_swap::kept_send_follow::resend_cases::{self, Case, End, Outcome, ResendStep, QUICK_LOOKS};
        use crate::mm2::lp_swap::kept_send_follow::scripted::{self, coin_answers, kept_tx, Coin, Read, Step, StepRun,
                                                              COIN, QUICK};
        use coins::TransactionErr;
        use std::cell::RefCell;

        thread_local! {
            /// The error the scripted send of the step ends with.
            static SEND_ERROR: RefCell<Option<TransactionErr>> = const { RefCell::new(None) };
        }

        fn failing_send() -> coins::TransactionFut {
            let err = SEND_ERROR
                .with(|e| e.borrow().clone())
                .expect("the error of the scripted send is set");
            Box::new(futures01::future::err(err))
        }

        /// The claim step of a maker swap inside its claim window whose claim send ends with `err`, and what the
        /// swap published on the P2P layer.
        fn claim_step_with(
            script: Coin,
            err: TransactionErr,
            follow: KeptSendPacing,
        ) -> (
            MakerSwap,
            std::path::PathBuf,
            (Option<MakerSwapCommand>, Vec<MakerSwapEvent>),
            usize,
        ) {
            SEND_ERROR.with(|e| *e.borrow_mut() = Some(err));
            TestCoin::send_maker_spends_taker_payment
                .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(failing_send()));
            let (mut swap, _) = restored_swap_before_the_claim(100);
            let dbdir = with_a_record_of_its_own(&mut swap);
            let (tx, mut published) = futures::channel::mpsc::channel(10);
            crate::mm2::lp_network::P2PContext::new(tx).store_to_mm_arc(&swap.ctx);
            coin_answers(script, &kept_tx());
            let result = block_on(swap.spend_taker_payment_following(QUICK_LOOKS, follow)).unwrap();
            let published = published_count(&mut published);
            (swap, dbdir, result, published)
        }

        fn run_claim(script: Coin, err: TransactionErr, follow: KeptSendPacing) -> StepRun {
            let (swap, dbdir, (next, events), _) = claim_step_with(script, err, follow);
            let (sent, stored) = match events.as_slice() {
                [MakerSwapEvent::TakerPaymentSpent(claim), MakerSwapEvent::TakerPaymentSpendConfirmStarted] => {
                    assert!(
                        matches!(next, Some(MakerSwapCommand::ConfirmTakerPaymentSpend)),
                        "a claim that counts as sent is not followed by the confirm stage"
                    );
                    (Some(claim.tx_hash.0.clone()), None)
                },
                [MakerSwapEvent::TakerPaymentSpendFailed(err), started] => {
                    assert!(
                        matches!(started, MakerSwapEvent::MakerPaymentWaitRefundStarted { .. }),
                        "a failed claim send is not followed by the start of the wait for the refund"
                    );
                    assert!(
                        matches!(next, Some(MakerSwapCommand::RefundMakerPayment)),
                        "a failed claim send is not followed by the refund chain"
                    );
                    (None, Some(err.error.clone()))
                },
                _ => panic!("the claim step ended with other events than its success or its failure"),
            };
            let entries = block_on_entries(&swap.ctx, &swap.uuid).len();
            std::fs::remove_dir_all(dbdir).ok();
            StepRun {
                uuid: swap.uuid,
                ticker: swap.taker_coin.ticker().to_owned(),
                sent,
                stored,
                entries,
            }
        }

        const CLAIM: Step = Step {
            run: run_claim,
            role: "maker",
            step: FollowedStep::Claim,
            records: true,
        };

        /// R143, maker's claim: a claim a node holds at the first ask is recorded as `TakerPaymentSpent`, and the
        /// confirm stage follows.
        #[test]
        fn a_maker_claim_held_at_the_first_ask_counts_as_sent() { scripted::check_held_at_the_first_ask(&CLAIM); }

        /// R142 item 3, maker's claim: a broadcast of the same bytes that a node takes gives the same end.
        #[test]
        fn a_maker_claim_not_taken_and_then_taken_at_a_broadcast_counts_as_sent() {
            scripted::check_not_taken_then_a_broadcast_a_node_takes(&CLAIM);
        }

        /// R142 item 3, maker's claim: a send every node refused is not broadcast again and fails after two asks.
        #[test]
        fn a_maker_claim_every_node_refused_is_not_broadcast_again() {
            scripted::check_a_send_every_node_refused(&CLAIM);
        }

        /// R142 item 3, R144, maker's claim: past the bound two asks end the wait; the text names that end.
        #[test]
        fn a_maker_claim_not_taken_past_the_bound_fails_with_its_phrase() {
            scripted::check_not_taken_past_the_rebroadcast_bound(&CLAIM);
        }

        /// R142 item 5, R144, maker's claim: a wait that reaches its bound fails with the phrase of the bound.
        #[test]
        fn a_maker_claim_undetermined_to_the_bound_fails_with_the_phrase_of_the_bound() {
            scripted::check_undetermined_to_the_bound(&CLAIM);
        }

        /// R141 item 1, maker's claim: a claim that is mined and failed is held; the confirm stage owns it.
        #[test]
        fn a_maker_claim_mined_and_failed_is_held() { scripted::check_mined_and_failed(&CLAIM); }

        /// R140, maker's claim: a send error without a transaction, and a coin without the read, end as before.
        #[test]
        fn a_maker_claim_send_that_is_not_followed_fails_at_once() {
            scripted::check_a_send_that_is_not_followed(&CLAIM);
        }

        /// R144, R143, maker's claim: the transaction-helper message of a failed send that kept its transaction is
        /// sent once, at the send's error: a claim a node holds is not announced a second time.
        #[test]
        fn the_helper_message_of_a_followed_maker_claim_is_sent_once() {
            let held = Coin {
                reads: &[Read::Held],
                ..COIN
            };
            let err = scripted::send_error_keeping(&kept_tx(), None);
            let (_, dbdir, (_, events), published) = claim_step_with(held, err, QUICK);
            std::fs::remove_dir_all(dbdir).ok();
            assert!(
                matches!(events.first(), Some(MakerSwapEvent::TakerPaymentSpent(_))),
                "the claim a node holds was not recorded as the claim"
            );
            assert_eq!(published, 1);

            let (_, dbdir, (_, events), published) = claim_step_with(NOT_TAKEN, refused_send_error(), QUICK);
            std::fs::remove_dir_all(dbdir).ok();
            assert!(
                matches!(events.first(), Some(MakerSwapEvent::TakerPaymentSpendFailed(_))),
                "the claim step did not end with its failure event"
            );
            assert_eq!(published, 1);
        }

        /// The refund step of a maker swap past its lock time whose refund send ends with `err`: the swap, the
        /// directory of its record and the events of the step.
        fn refund_step_with(
            script: Coin,
            err: TransactionErr,
            follow: KeptSendPacing,
        ) -> (MakerSwap, std::path::PathBuf, Vec<MakerSwapEvent>) {
            mock_gate_open_counting(Box::leak(Box::new(AtomicUsize::new(0))));
            SEND_ERROR.with(|e| *e.borrow_mut() = Some(err));
            TestCoin::send_maker_refunds_payment.mock_safe(|_, _, _, _, _, _, _| MockResult::Return(failing_send()));
            let (mut swap, _) = maker_swap_ready_to_refund(100);
            let dbdir = with_a_record_of_its_own(&mut swap);
            coin_answers(script, &kept_tx());
            let (next, events) = block_on(swap.refund_maker_payment_following(0.01, clock_secs, follow)).unwrap();
            assert!(
                matches!(next, Some(MakerSwapCommand::Finish)),
                "the refund step is not followed by the finish"
            );
            (swap, dbdir, events)
        }

        /// The refund step of [`refund_step_with`], as the cases of a followed send read it.
        fn run_refund(script: Coin, err: TransactionErr, follow: KeptSendPacing) -> StepRun {
            let (swap, dbdir, events) = refund_step_with(script, err, follow);
            let (sent, stored) = match events.as_slice() {
                [MakerSwapEvent::MakerPaymentRefunded(Some(refund))] => (Some(refund.tx_hash.0.clone()), None),
                [MakerSwapEvent::MakerPaymentRefundFailed(err)] => (None, Some(err.error.clone())),
                _ => panic!("the refund step ended with other events than its success or its failure"),
            };
            let entries = block_on_entries(&swap.ctx, &swap.uuid).len();
            std::fs::remove_dir_all(dbdir).ok();
            StepRun {
                uuid: swap.uuid,
                ticker: swap.maker_coin.ticker().to_owned(),
                sent,
                stored,
                entries,
            }
        }

        const REFUND: Step = Step {
            run: run_refund,
            role: "maker",
            step: FollowedStep::Refund,
            records: true,
        };

        /// R143, maker's refund: a refund a node holds at the first ask is recorded as `MakerPaymentRefunded`.
        #[test]
        fn a_maker_refund_held_at_the_first_ask_counts_as_sent() { scripted::check_held_at_the_first_ask(&REFUND); }

        /// R142 item 3, maker's refund: a broadcast of the same bytes that a node takes gives the same end.
        #[test]
        fn a_maker_refund_not_taken_and_then_taken_at_a_broadcast_counts_as_sent() {
            scripted::check_not_taken_then_a_broadcast_a_node_takes(&REFUND);
        }

        /// R142 item 3, maker's refund: a send every node refused is not broadcast again and fails after two asks.
        #[test]
        fn a_maker_refund_every_node_refused_is_not_broadcast_again() {
            scripted::check_a_send_every_node_refused(&REFUND);
        }

        /// R142 item 3, R144, maker's refund: past the bound two asks end the wait; the text names that end.
        #[test]
        fn a_maker_refund_not_taken_past_the_bound_fails_with_its_phrase() {
            scripted::check_not_taken_past_the_rebroadcast_bound(&REFUND);
        }

        /// R142 item 5, R144, maker's refund: a wait that reaches its bound fails with the phrase of the bound.
        #[test]
        fn a_maker_refund_undetermined_to_the_bound_fails_with_the_phrase_of_the_bound() {
            scripted::check_undetermined_to_the_bound(&REFUND);
        }

        /// R141, maker's refund: a refund that is mined and failed is gone.
        #[test]
        fn a_maker_refund_mined_and_failed_is_gone() { scripted::check_mined_and_failed(&REFUND); }

        /// R140, maker's refund: a send error without a transaction, and a coin without the read, end as before.
        #[test]
        fn a_maker_refund_send_that_is_not_followed_fails_at_once() {
            scripted::check_a_send_that_is_not_followed(&REFUND);
        }

        /// T91, maker's claim: a claim refused for its signatures is named in the failure event and in one line.
        #[test]
        fn t91_a_maker_claim_refused_for_its_signatures_is_named() {
            scripted::check_a_refused_signature_is_named(&CLAIM, scripted::StoredText::Event);
        }

        /// T91, maker's refund: a refund refused for its signatures is named in the failure event and in one line.
        #[test]
        fn t91_a_maker_refund_refused_for_its_signatures_is_named() {
            scripted::check_a_refused_signature_is_named(&REFUND, scripted::StoredText::Event);
        }

        // ---- CRD ch.51 T68 item 3: the transaction of the failed send in the failure event ----

        /// The id and the bytes of the transaction the scripted sends keep.
        fn kept_ident() -> TransactionIdentifier {
            let tx = kept_tx();
            TransactionIdentifier {
                tx_hex: tx.tx_hex().into(),
                tx_hash: tx.tx_hash(),
                chain_refund: None,
            }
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

        /// A coin without the read of a kept transaction.
        const NO_READ: Coin = Coin {
            has_read: false,
            ..COIN
        };

        /// The member `failed_tx` of the claim-failed event that ends the claim step with `events`; the start of the
        /// wait for the refund follows it.
        fn failed_claim_tx(events: &[MakerSwapEvent]) -> Option<TransactionIdentifier> {
            use MakerSwapEvent::{MakerPaymentWaitRefundStarted, TakerPaymentSpendFailed};
            match events {
                [TakerPaymentSpendFailed(error), MakerPaymentWaitRefundStarted { .. }] => error.failed_tx.clone(),
                _ => panic!("the claim step did not end with its failure event"),
            }
        }

        /// The member `failed_tx` of the refund-failed event that ends the refund step with `events`.
        fn failed_refund_tx(events: &[MakerSwapEvent]) -> Option<TransactionIdentifier> {
            match events {
                [MakerSwapEvent::MakerPaymentRefundFailed(error)] => error.failed_tx.clone(),
                _ => panic!("the refund step did not end with its failure event"),
            }
        }

        /// T68 item 3, maker's claim (CRD ch.51, status note of 2026-12-14 after R50A, item 1): a claim send whose
        /// error kept its transaction ends with `TakerPaymentSpendFailed` that holds the id and the bytes of that
        /// transaction, on a coin with the read and on a coin without it; an error without a transaction, and a
        /// step that ends at its deadline without a send, give an event without the member.
        #[test]
        fn t68_the_claim_failed_event_of_a_maker_holds_the_transaction_the_send_error_kept() {
            let kept = refused_send_error();
            assert!(
                !kept_ident().tx_hex.0.is_empty() && !kept_ident().tx_hash.0.is_empty(),
                "the kept transaction has bytes and an id"
            );
            for coin in [NOT_TAKEN, NO_READ] {
                let (_, dbdir, (_, events), _) = claim_step_with(coin, kept.clone(), QUICK);
                std::fs::remove_dir_all(dbdir).ok();
                assert!(
                    failed_claim_tx(&events) == Some(kept_ident()),
                    "the claim-failed event does not hold the id and the bytes of the kept transaction"
                );
            }

            let without_tx = TransactionErr::Plain(scripted::SEND_ERROR.to_owned());
            let (_, dbdir, (_, events), _) = claim_step_with(NOT_TAKEN, without_tx, QUICK);
            std::fs::remove_dir_all(dbdir).ok();
            assert!(
                failed_claim_tx(&events).is_none(),
                "the claim-failed event of an error without a transaction holds the member"
            );

            // The claim window of the fixture is 6240 s: the step ends at its deadline and sends nothing.
            let (swap, _) = restored_swap_before_the_claim(7_000);
            let (_, events) = block_on(swap.spend_taker_payment_following(QUICK_LOOKS, QUICK)).unwrap();
            assert!(
                failed_claim_tx(&events).is_none(),
                "the claim-failed event of a step that sent nothing holds the member"
            );
        }

        /// T68 item 3, maker's refund: a refund send whose error kept its transaction ends with
        /// `MakerPaymentRefundFailed` that holds the id and the bytes of that transaction, on a coin with the read
        /// and on a coin without it; an error without a transaction, and a step that ends at the cap of an
        /// undetermined refund gate without a send, give an event without the member.
        #[test]
        fn t68_the_refund_failed_event_of_a_maker_holds_the_transaction_the_send_error_kept() {
            let kept = refused_send_error();
            for coin in [NOT_TAKEN, NO_READ] {
                let (_, dbdir, events) = refund_step_with(coin, kept.clone(), QUICK);
                std::fs::remove_dir_all(dbdir).ok();
                assert!(
                    failed_refund_tx(&events) == Some(kept_ident()),
                    "the refund-failed event does not hold the id and the bytes of the kept transaction"
                );
            }

            let without_tx = TransactionErr::Plain(scripted::SEND_ERROR.to_owned());
            let (_, dbdir, events) = refund_step_with(NOT_TAKEN, without_tx, QUICK);
            std::fs::remove_dir_all(dbdir).ok();
            assert!(
                failed_refund_tx(&events).is_none(),
                "the refund-failed event of an error without a transaction holds the member"
            );

            // The refund gate stays undetermined to its cap, on the clock of the test: nothing is sent.
            static GATES: AtomicUsize = AtomicUsize::new(0);
            static SENDS: AtomicUsize = AtomicUsize::new(0);
            let (swap, _published) = maker_swap_ready_to_refund(3_701);
            start_test_clock();
            mock_undetermined_gate(&GATES);
            mock_refund_counting(&SENDS);
            let (_, events) = block_on(swap.refund_maker_payment_paced(0.01, test_clock)).unwrap();
            assert!(
                SENDS.load(Ordering::SeqCst) == 0 && failed_refund_tx(&events).is_none(),
                "the refund-failed event of a step that sent nothing holds the member"
            );
        }

        // ---- one new send, when another transaction used the nonce of the kept one ----

        fn failed_end(error: &SwapError) -> End {
            End::Failed(
                error.error.clone(),
                error.failed_tx.as_ref().map(|tx| tx.tx_hash.0.clone()),
            )
        }

        /// Whether the run of `swap` saves every event of the batch `events`: its decision, asked as the run loop asks
        /// it.
        fn every_event_is_saved(swap: &MakerSwap, events: &[MakerSwapEvent], has_next_step: bool) -> bool {
            let decision = MakerSwapEvent::decide_batch(events, has_next_step, swap.ctx.is_stopping());
            decision.keep == events.len()
        }

        /// The claim step of a maker swap inside its claim window, run on `case`.
        fn run_claim_again(case: Case) -> Outcome {
            let (mut swap, _) = restored_swap_before_the_claim(100);
            let dbdir = with_a_record_of_its_own(&mut swap);
            // A spend that a look finds carries the secret of the swap.
            let secret = swap.r().data.secret.0.to_vec();
            TestCoin::extract_secret_from_spend
                .mock_safe(move |_, _, _| MockResult::Return(Box::pin(futures::future::ready(Ok(secret.clone())))));
            TestCoin::send_maker_spends_taker_payment
                .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(resend_cases::next_send()));
            resend_cases::install(case, &swap.ctx, swap.uuid);
            let (next, events) = block_on(swap.spend_taker_payment_following(QUICK_LOOKS, QUICK)).unwrap();
            let end = match events.as_slice() {
                [MakerSwapEvent::TakerPaymentSpent(claim), MakerSwapEvent::TakerPaymentSpendConfirmStarted] => {
                    assert!(
                        matches!(next, Some(MakerSwapCommand::ConfirmTakerPaymentSpend)),
                        "a claim that counts as sent is not followed by the confirm stage"
                    );
                    End::Sent(claim.tx_hash.0.clone())
                },
                [MakerSwapEvent::TakerPaymentSpendFailed(error), refund_wait] => {
                    assert!(
                        matches!(refund_wait, MakerSwapEvent::MakerPaymentWaitRefundStarted { .. })
                            && matches!(next, Some(MakerSwapCommand::RefundMakerPayment)),
                        "a failed claim send is not followed by the refund chain"
                    );
                    failed_end(error)
                },
                _ => panic!("the claim step ended with other events than its success or its failure"),
            };
            let entries = block_on_entries(&swap.ctx, &swap.uuid);
            std::fs::remove_dir_all(dbdir).ok();
            let saved = every_event_is_saved(&swap, &events, next.is_some());
            Outcome { end, entries, saved }
        }

        const CLAIM_AGAIN: ResendStep = ResendStep {
            run: run_claim_again,
            step: FollowedStep::Claim,
        };

        /// The refund step of a maker swap that reached its claim step, past its lock time, run on `case`.
        fn run_refund_again(case: Case) -> Outcome {
            TestCoin::send_maker_refunds_payment
                .mock_safe(|_, _, _, _, _, _, _| MockResult::Return(resend_cases::next_send()));
            let (mut swap, _) = maker_swap_ready_to_refund(100);
            let dbdir = with_a_record_of_its_own(&mut swap);
            swap.w().taker_payment = Some(TransactionIdentifier {
                tx_hex: vec![3u8].into(),
                tx_hash: vec![4u8].into(),
                chain_refund: None,
            });
            swap.taker_payment_spend_attempted.store(true, Ordering::Relaxed);
            resend_cases::install(case, &swap.ctx, swap.uuid);
            let (next, events) = block_on(swap.refund_maker_payment_following(0.01, clock_secs, QUICK)).unwrap();
            assert!(
                matches!(next, Some(MakerSwapCommand::Finish)),
                "the refund step is not followed by the finish"
            );
            let end = match events.as_slice() {
                [MakerSwapEvent::MakerPaymentRefunded(Some(refund))] => End::Sent(refund.tx_hash.0.clone()),
                [MakerSwapEvent::MakerPaymentRefundFailed(error)] => failed_end(error),
                [MakerSwapEvent::TakerPaymentSpent(claim), MakerSwapEvent::TakerPaymentSpendConfirmed] => {
                    assert!(
                        claim.tx_hash == resend_cases::found_tx().tx_hash(),
                        "the refund step recorded another spend than the one the look found"
                    );
                    End::OtherSpent
                },
                _ => panic!("the refund step ended with other events than expected"),
            };
            let entries = block_on_entries(&swap.ctx, &swap.uuid);
            std::fs::remove_dir_all(dbdir).ok();
            let saved = every_event_is_saved(&swap, &events, next.is_some());
            Outcome { end, entries, saved }
        }

        const REFUND_AGAIN: ResendStep = ResendStep {
            run: run_refund_again,
            step: FollowedStep::Refund,
        };

        #[test]
        fn a_maker_claim_whose_nonce_was_used_is_sent_once_more() {
            resend_cases::check_a_used_nonce_gives_one_new_send(&CLAIM_AGAIN);
        }

        #[test]
        fn a_maker_claim_whose_nonce_is_taken_once_is_not_sent_again() {
            resend_cases::check_a_nonce_taken_once_gives_no_new_send(&CLAIM_AGAIN);
        }

        #[test]
        fn a_maker_claim_that_is_mined_and_failed_is_not_sent_again() {
            resend_cases::check_mined_and_failed_gives_no_new_send(&CLAIM_AGAIN);
        }

        #[test]
        fn a_second_maker_claim_whose_nonce_was_used_ends_the_step() {
            resend_cases::check_a_second_used_nonce_ends_the_step(&CLAIM_AGAIN);
        }

        #[test]
        fn a_stop_of_the_node_at_a_new_maker_claim_leaves_the_failure_unsaved() {
            resend_cases::check_a_stop_of_the_node_at_the_new_send(&CLAIM_AGAIN);
        }

        #[test]
        fn a_new_maker_claim_that_signs_nothing_keeps_the_first_claim() {
            resend_cases::check_a_new_send_that_signs_nothing_keeps_the_first_transaction(&CLAIM_AGAIN);
        }

        #[test]
        fn the_look_at_the_taker_payment_decides_before_a_new_maker_claim() {
            resend_cases::check_the_look_before_a_new_claim(&CLAIM_AGAIN);
        }

        #[test]
        fn a_maker_refund_whose_nonce_was_used_is_sent_once_more() {
            resend_cases::check_a_used_nonce_gives_one_new_send(&REFUND_AGAIN);
        }

        #[test]
        fn a_maker_refund_whose_nonce_is_taken_once_is_not_sent_again() {
            resend_cases::check_a_nonce_taken_once_gives_no_new_send(&REFUND_AGAIN);
        }

        #[test]
        fn a_maker_refund_that_is_mined_and_failed_is_not_sent_again() {
            resend_cases::check_mined_and_failed_gives_no_new_send(&REFUND_AGAIN);
        }

        #[test]
        fn a_second_maker_refund_whose_nonce_was_used_ends_the_step() {
            resend_cases::check_a_second_used_nonce_ends_the_step(&REFUND_AGAIN);
        }

        #[test]
        fn a_stop_of_the_node_at_a_new_maker_refund_leaves_the_failure_unsaved() {
            resend_cases::check_a_stop_of_the_node_at_the_new_send(&REFUND_AGAIN);
        }

        #[test]
        fn a_new_maker_refund_that_signs_nothing_keeps_the_first_refund() {
            resend_cases::check_a_new_send_that_signs_nothing_keeps_the_first_transaction(&REFUND_AGAIN);
        }

        #[test]
        fn a_claim_found_before_a_new_maker_refund_stops_it() {
            resend_cases::check_a_spend_found_before_the_new_refund_stops_it(&REFUND_AGAIN);
        }

        #[test]
        fn a_failed_new_maker_refund_finds_the_first_refund_held() {
            resend_cases::check_a_failed_new_refund_finds_the_first_one_held(&REFUND_AGAIN);
        }
    }

    /// CRD ch.51 §51.6L, maker side: T56, T61 and T62 with the stub coin, a scripted chain and a scripted clock.
    mod ch51_claim_confirm {
        use super::*;
        use crate::mm2::lp_swap::legacy_claim_wait::scripted::{clock, failed, hash_of, lines_at, ops, pacing, pending,
                                                               script, start_clock, tx, unsure, with_chain, Chain,
                                                               Look, SECRET};
        use common::log::log_crate::Level;

        /// The maker after its claim of the taker payment, whose refund deadline is far ahead; the claim is not
        /// confirmed and four fifths of the lock duration have long passed.
        fn maker_swap_in_its_confirm_stage() -> MakerSwap {
            let maker_swap = maker_swap_with_sent_taker_payment_spend();
            {
                let mut w = maker_swap.w();
                w.data.secret = H256Json::from(SECRET.as_slice());
                w.data.secret_hash = None;
                w.data.maker_payment_lock = clock() + 10_000;
            }
            assert!(maker_swap.r().data.started_at + maker_swap.r().data.lock_duration < clock());
            maker_swap
        }

        fn recorded_claim(maker_swap: &MakerSwap) -> Vec<u8> {
            maker_swap.r().taker_payment_spend.clone().unwrap().tx_hex.0
        }

        fn confirm(maker_swap: &MakerSwap) -> (Option<MakerSwapCommand>, Vec<MakerSwapEvent>) {
            block_on(maker_swap.confirm_taker_payment_spend(pacing())).unwrap()
        }

        fn sent_steps() -> Vec<Option<ClaimGasStep>> { with_chain(|c| c.sent_steps.clone()) }

        /// The care limit of these tests: the span of the former cut-off after the maker payment lock time.
        const LIMIT: u64 = 3_700;

        /// The confirm stage with the end of the care at [`LIMIT`] after the last lock time.
        fn confirm_to_the_limit(maker_swap: &MakerSwap) -> (Option<MakerSwapCommand>, Vec<MakerSwapEvent>) {
            let pacing = ClaimWaitPacing {
                care_limit_secs: LIMIT,
                ..pacing()
            };
            block_on(maker_swap.confirm_taker_payment_spend(pacing)).unwrap()
        }

        /// The text of the one event that the end of the care writes; the swap finishes and no refund step follows.
        fn ended_at_the_limit_text(result: &(Option<MakerSwapCommand>, Vec<MakerSwapEvent>)) -> String {
            assert!(matches!(result.0, Some(MakerSwapCommand::Finish)), "{:?}", result.0);
            match result.1.as_slice() {
                [MakerSwapEvent::TakerPaymentSpendConfirmFailed(err)] => err.error.clone(),
                other => panic!("{other:?}"),
            }
        }

        fn failed_at_once_text(result: &(Option<MakerSwapCommand>, Vec<MakerSwapEvent>), wait_until: u64) -> String {
            assert!(
                matches!(result.0, Some(MakerSwapCommand::RefundMakerPayment)),
                "{:?}",
                result.0
            );
            match result.1.as_slice() {
                [MakerSwapEvent::TakerPaymentSpendConfirmFailed(err), MakerSwapEvent::MakerPaymentWaitRefundStarted { wait_until: until }] =>
                {
                    assert_eq!(*until, wait_until);
                    err.error.clone()
                },
                other => panic!("{other:?}"),
            }
        }

        /// T56 items 1 to 3: a claim that was mined and failed is sent again after four fifths of the lock duration
        /// have passed; the resend writes no event, the record keeps its one claim, and a confirmed resend gives
        /// `TakerPaymentSpendConfirmed`.
        #[test]
        fn t56_1_to_3_a_failed_claim_is_sent_again_and_confirmed() {
            start_clock();
            let maker_swap = maker_swap_in_its_confirm_stage();
            let recorded = maker_swap.r().taker_payment_spend.clone();
            script(Chain {
                reads: [failed(&tx(1)), Ok(())].into(),
                sends: [Ok(tx(2))].into(),
                ..Default::default()
            });
            let (next, events) = confirm(&maker_swap);
            assert!(matches!(next, Some(MakerSwapCommand::Finish)));
            assert!(matches!(events.as_slice(), [
                MakerSwapEvent::TakerPaymentSpendConfirmed
            ]));
            assert_eq!(ops(), ["read", "look", "send Some(OneAndAHalf)", "read"]);
            assert_eq!(with_chain(|c| c.read_args[1].0.clone()), tx(2).tx_hex());
            assert_eq!(maker_swap.r().taker_payment_spend, recorded);
            assert!(lines_at(Level::Warn)[0].contains("attempt 1 of 3, gas limit 97500"));
        }

        /// T56 item 4: after three resends that all failed the run records `TakerPaymentSpendConfirmFailed` and
        /// `MakerPaymentWaitRefundStarted` at once and goes to the refund chain; a look that finds the taker's
        /// refund does the same at once.
        #[test]
        fn t56_4_used_up_resends_or_a_found_refund_end_the_stage_at_once() {
            start_clock();
            let maker_swap = maker_swap_in_its_confirm_stage();
            let wait_until = maker_swap.wait_refund_until();
            script(Chain {
                reads: [failed(&tx(1)), failed(&tx(2)), failed(&tx(3)), failed(&tx(4))].into(),
                sends: [Ok(tx(2)), Ok(tx(3)), Ok(tx(4))].into(),
                ..Default::default()
            });
            let text = failed_at_once_text(&confirm(&maker_swap), wait_until);
            assert!(
                text.ends_with(&format!(
                    "The ticker spend {} of the taker payment was mined and failed after the 3 resends of this run",
                    hash_of(&tx(4))
                )),
                "{text}"
            );
            assert_eq!(sent_steps(), [
                Some(ClaimGasStep::OneAndAHalf),
                Some(ClaimGasStep::Double),
                Some(ClaimGasStep::Triple)
            ]);

            start_clock();
            let maker_swap = maker_swap_in_its_confirm_stage();
            let wait_until = maker_swap.wait_refund_until();
            script(Chain {
                reads: [failed(&tx(1))].into(),
                looks: [Look::Refunded(tx(9))].into(),
                ..Default::default()
            });
            let text = failed_at_once_text(&confirm(&maker_swap), wait_until);
            assert!(
                text.ends_with(&format!(
                    "The taker refunded the taker payment on ticker in {} before the spend {:02x} was confirmed",
                    hash_of(&tx(9)),
                    maker_swap.r().taker_payment_spend.clone().unwrap().tx_hash
                )),
                "{text}"
            );
            assert!(sent_steps().is_empty());
        }

        /// T56 items 5 and 6: a claim not confirmed by the cut-off ends as before, with the read's text; the read
        /// asks for the swap's own taker-coin confirmation count, and for none when that setting is zero (maintainer
        /// decision of 2026-12-18).
        #[test]
        fn t56_5_and_6_the_cut_off_and_the_confirmation_count() {
            start_clock();
            let maker_swap = maker_swap_in_its_confirm_stage();
            maker_swap.w().data.taker_payment_confirmations = 2;
            let wait_until = maker_swap.wait_refund_until();
            script(Chain {
                read_secs: 20_000,
                ..Default::default()
            });
            let text = ended_at_the_limit_text(&confirm_to_the_limit(&maker_swap));
            assert!(text.contains("30 days after the last lock time"), "{text}");
            // The first read waits until the first look, 600 s after the stage began, not until the end of the care.
            let first = with_chain(|c| c.read_args[0].clone());
            assert_eq!(
                (first.0.clone(), first.1, first.2, first.4),
                (recorded_claim(&maker_swap), 2, false, 15)
            );
            assert!(first.3 <= wait_until, "{} {wait_until}", first.3);

            maker_swap.w().data.taker_payment_confirmations = 0;
            script(Chain {
                reads: [Ok(())].into(),
                ..Default::default()
            });
            confirm(&maker_swap);
            assert_eq!(with_chain(|c| c.read_args[0].1), 0);
        }

        /// The read of the confirm stage asks for the swap's own taker-coin count: three, one or none (maintainer
        /// decision of 2026-12-18).
        #[test]
        fn the_read_asks_for_the_swaps_own_taker_coin_count() {
            for count in [3, 1, 0] {
                start_clock();
                let maker_swap = maker_swap_in_its_confirm_stage();
                maker_swap.w().data.taker_payment_confirmations = count;
                script(Chain {
                    reads: [Ok(())].into(),
                    ..Default::default()
                });
                let (next, events) = confirm(&maker_swap);
                assert!(matches!(next, Some(MakerSwapCommand::Finish)), "{next:?}");
                assert!(
                    matches!(events.as_slice(), [MakerSwapEvent::TakerPaymentSpendConfirmed]),
                    "{events:?}"
                );
                assert_eq!(with_chain(|c| c.read_args[0].1), count);
            }
        }

        /// A claim that stays below the swap's count, as one that a reorganization took confirmations from, is read
        /// again until the end of the care and ends with `TakerPaymentSpendConfirmFailed` as an unconfirmed claim does: no
        /// resend and no attempt are made for it, only the looks of each interval.
        #[test]
        fn a_claim_below_the_count_is_read_until_the_cut_off_without_a_resend() {
            use crate::mm2::lp_swap::legacy_claim_wait::scripted::advance;
            start_clock();
            let maker_swap = maker_swap_in_its_confirm_stage();
            maker_swap.w().data.taker_payment_confirmations = 3;
            let wait_until = maker_swap.wait_refund_until();
            script(Chain::default());
            // The claim has one confirmation; a read for more waits at most 3000 s and ends without it.
            TestCoin::wait_for_confirmations.mock_safe(|_, tx, confirmations, nota, until, every| {
                with_chain(|c| c.read_args.push((tx.to_vec(), confirmations, nota, until, every)));
                let answer = if confirmations <= 1 {
                    Ok(())
                } else {
                    advance(until.saturating_sub(clock()).min(3_000));
                    Err(format!(
                        "Waited too long until {until} for transaction to be confirmed {confirmations} times"
                    ))
                };
                MockResult::Return(Box::new(futures01::future::result(answer)))
            });
            let text = ended_at_the_limit_text(&confirm_to_the_limit(&maker_swap));
            assert!(text.contains("30 days after the last lock time"), "{text}");
            let asked: Vec<u64> = with_chain(|c| c.read_args.iter().map(|args| args.1).collect());
            assert!(asked.len() > 1, "the claim is read again: {asked:?}");
            assert!(asked.iter().all(|count| *count == 3), "{asked:?}");
            // The care looks at the taker payment once an interval to see the taker's refund; it sends and broadcasts
            // nothing.
            assert!(
                ops().iter().all(|op| op == "look" || op == "read"),
                "nothing is sent or broadcast: {:?}",
                ops()
            );
            assert!(sent_steps().is_empty());
            assert!(clock() >= wait_until);
        }

        /// T61, maker: on a UTXO-based taker coin an unconfirmed claim is broadcast again with the same bytes 600 s
        /// after the stage began, after a look; an unanswered look broadcasts nothing; a found refund ends the stage
        /// at once.
        #[test]
        fn t61_maker_the_same_bytes_are_broadcast_again() {
            TestCoin::claim_is_utxo_transaction.mock_safe(|_| MockResult::Return(true));
            start_clock();
            let maker_swap = maker_swap_in_its_confirm_stage();
            script(Chain {
                reads: [pending(), unsure(), Ok(())].into(),
                read_secs: 600,
                looks: [Look::Nothing, Look::Unanswered].into(),
                ..Default::default()
            });
            let (_, events) = confirm(&maker_swap);
            assert!(matches!(events.as_slice(), [
                MakerSwapEvent::TakerPaymentSpendConfirmed
            ]));
            assert_eq!(ops(), ["read", "look", "broadcast", "read", "look", "read"]);
            assert_eq!(with_chain(|c| c.broadcasts.clone()), [recorded_claim(&maker_swap)]);

            start_clock();
            let maker_swap = maker_swap_in_its_confirm_stage();
            let wait_until = maker_swap.wait_refund_until();
            script(Chain {
                reads: [pending(), Ok(())].into(),
                read_secs: 600,
                looks: [Look::Refunded(tx(8))].into(),
                ..Default::default()
            });
            let text = failed_at_once_text(&confirm(&maker_swap), wait_until);
            assert!(text.contains(&hash_of(&tx(8))), "{text}");
        }

        /// The maker record of T62: the sent claim unconfirmed and the maker payment unspent; the taker payment is
        /// looked at by the script.
        fn maker_swap_for_the_exception(taker_lock: u64) -> MakerSwap {
            static REFUND_BUILT: AtomicBool = AtomicBool::new(false);
            static GATE_ASKED: AtomicBool = AtomicBool::new(false);
            let maker_swap = maker_swap_with_sent_taker_payment_spend();
            maker_swap.taker_payment_lock.store(taker_lock, Ordering::Relaxed);
            mock_unspent_maker_payment(&REFUND_BUILT, &GATE_ASKED);
            maker_swap
        }

        /// T62 items 1 and 6: a recorded claim that reads mined and failed is sent again on the taker coin at three
        /// times the normal limit, before the taker payment lock time and after it alike; no event is written.
        #[test]
        fn t62_1_and_6_a_failed_recorded_claim_is_sent_again() {
            for taker_lock in [now_ms() / 1000 + 100_000, 1] {
                let maker_swap = maker_swap_for_the_exception(taker_lock);
                script(Chain {
                    reads: [failed(&tx(1))].into(),
                    ..Default::default()
                });
                let recovered = block_on(maker_swap.recover_funds()).unwrap();
                assert_eq!(recovered.action, RecoveredSwapAction::SpentOtherPayment);
                assert_eq!(sent_steps(), [Some(ClaimGasStep::Triple)]);
                assert!(maker_swap.r().taker_payment_spend.is_some());
                assert!(!maker_swap.r().taker_payment_spend_confirmed);
            }
        }

        /// T62 items 2, 3 and 7: a taker refund found with a confirmation is answered by R83 item 1, an
        /// unanswered look by R83 item 3, a pending or undetermined read refuses as R83 item 4 does, and a taker
        /// coin without a claim gas limit (a UTXO coin) never meets the exception. None sends a claim.
        #[test]
        fn t62_2_3_and_7_every_other_case_refuses_as_before() {
            let maker_swap = maker_swap_for_the_exception(1);
            script(Chain {
                looks: [Look::Refunded(tx(5))].into(),
                reads: [Ok(())].into(),
                ..Default::default()
            });
            let answer = block_on(maker_swap.recover_funds());
            assert!(answer.is_ok(), "R83 item 1 refunds the maker payment: {answer:?}");
            assert_eq!(answer.unwrap().action, RecoveredSwapAction::RefundedMyPayment);
            assert!(sent_steps().is_empty());

            let maker_swap = maker_swap_for_the_exception(1);
            script(Chain {
                looks: [Look::Unanswered].into(),
                ..Default::default()
            });
            let err = block_on(maker_swap.recover_funds()).unwrap_err();
            assert!(err.contains("could not be determined"), "{err}");
            assert!(sent_steps().is_empty());

            for read in [pending(), unsure()] {
                let maker_swap = maker_swap_for_the_exception(1);
                script(Chain {
                    reads: [read].into(),
                    ..Default::default()
                });
                let err = block_on(maker_swap.recover_funds()).unwrap_err();
                assert!(
                    err.contains(SENT_SPEND_REFUSAL) && err.contains("repeat the call"),
                    "{err}"
                );
                assert!(sent_steps().is_empty());
            }

            let maker_swap = maker_swap_for_the_exception(1);
            script(Chain {
                reads: [failed(&tx(1))].into(),
                ..Default::default()
            });
            TestCoin::legacy_claim_gas_limit.mock_safe(|_, _| MockResult::Return(None));
            let err = block_on(maker_swap.recover_funds()).unwrap_err();
            assert!(err.contains("repeat the call"), "{err}");
            assert_eq!(ops(), ["look"], "nothing is read");
            assert!(sent_steps().is_empty());
        }

        /// The 30-day end of the care (plan `claim-care-by-chain-time`) leaves the record with the claim unconfirmed
        /// and the swap finished: `recover_funds_of_swap` does what T62 says for that state, a claim that was mined
        /// and failed is sent once, a claim that cannot be read sends nothing, a second call sends nothing more, and the
        /// maker payment is never refunded.
        #[test]
        fn recovery_after_the_30_day_end_sends_what_the_state_needs_once() {
            start_clock();
            let maker_swap = maker_swap_for_the_exception(1);
            script(Chain {
                reads: [pending()].into(),
                ..Default::default()
            });
            let text = ended_at_the_limit_text(&confirm_to_the_limit(&maker_swap));
            assert!(text.contains("recover_funds_of_swap applies"), "{text}");
            assert!(sent_steps().is_empty() && with_chain(|c| c.broadcasts.is_empty()));

            script(Chain {
                reads: [pending()].into(),
                ..Default::default()
            });
            let err = block_on(maker_swap.recover_funds()).unwrap_err();
            assert!(err.contains(SENT_SPEND_REFUSAL), "{err}");
            assert!(sent_steps().is_empty());

            script(Chain {
                reads: [failed(&tx(1))].into(),
                ..Default::default()
            });
            let recovered = block_on(maker_swap.recover_funds()).unwrap();
            assert_eq!(recovered.action, RecoveredSwapAction::SpentOtherPayment);
            assert_eq!(sent_steps(), [Some(ClaimGasStep::Triple)]);

            script(Chain {
                reads: [pending()].into(),
                ..Default::default()
            });
            assert!(block_on(maker_swap.recover_funds()).is_err());
            assert!(sent_steps().is_empty(), "a second call sends nothing more");
        }

        /// T62 items 4 and 5: the preview answers `would_send` in case 1 and `would_refuse` otherwise; the
        /// recovery's claim is an entry of `attempts`.
        #[test]
        fn t62_4_and_5_preview_and_attempts() {
            let maker_swap = maker_swap_for_the_exception(1);
            script(Chain {
                reads: [failed(&tx(1))].into(),
                ..Default::default()
            });
            let stages = Arc::new(RecoveryStages::preview_only());
            block_on(maker_swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages.clone())).ok();
            assert_eq!(
                stages.would_send(),
                Some((RecoveredSwapAction::SpentOtherPayment, "ticker".to_owned()))
            );
            assert!(sent_steps().is_empty());

            script(Chain {
                reads: [pending()].into(),
                ..Default::default()
            });
            let stages = Arc::new(RecoveryStages::preview_only());
            assert!(block_on(maker_swap.recover_funds_traced(RECOVER_FUNDS_TOTAL_BOUND, stages.clone())).is_err());
            assert_eq!(stages.would_send(), None);

            let (record_ctx, dbdir) = record_ctx();
            script(Chain {
                reads: [failed(&tx(1))].into(),
                ..Default::default()
            });
            let (answer, entries, _) = recorded_maker_attempt(&maker_swap, &record_ctx, RECOVER_FUNDS_TOTAL_BOUND);
            assert!(answer.is_ok(), "{answer:?}");
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].action, Some(RecoveredSwapAction::SpentOtherPayment));
            assert_eq!(entries[0].stage, Some(RecoveryStage::SpendOtherPayment));
            std::fs::remove_dir_all(dbdir).ok();
        }
    }

    /// The places of the maker's sends in the chain of unconfirmed transactions (maintainer decisions of 2026-12-14
    /// and 2026-12-15).
    mod chain_places {
        use super::*;
        use crate::mm2::lp_swap::chain_places::SwapPlaces;

        /// A swap resumed from its record takes back the place of its payment until it sends it.
        #[test]
        fn a_resumed_swap_needs_the_place_of_its_payment_until_it_is_sent() {
            let swap = maker_swap_for_payment_stage();
            let places = |command| swap.remaining_chain_places(&command);
            let maker = |n| SwapPlaces {
                maker_coin: n,
                taker_coin: 0,
            };
            assert_eq!(places(MakerSwapCommand::Start), maker(1));
            assert_eq!(places(MakerSwapCommand::SendPayment), maker(1));
            assert_eq!(places(MakerSwapCommand::WaitForTakerPayment), maker(0));
            assert_eq!(places(MakerSwapCommand::RefundMakerPayment), maker(0));
            assert_eq!(places(MakerSwapCommand::Finish), maker(0));
        }

        /// The place of the payment is released when the swap records the payment as sent, and only then.
        #[test]
        fn the_recorded_payment_releases_one_place() {
            let swap = maker_swap_for_payment_stage();
            let released = std::sync::Arc::new(AtomicUsize::new(0));
            let counter = released.clone();
            TestCoin::release_chain_place.mock_safe(move |_, _| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                MockResult::Return(())
            });
            let ident = TransactionIdentifier {
                tx_hex: vec![1, 2, 3].into(),
                tx_hash: vec![4, 5, 6].into(),
                chain_refund: None,
            };
            swap.release_chain_place_of(&MakerSwapEvent::TakerPaymentReceived(ident.clone()));
            assert_eq!(released.load(std::sync::atomic::Ordering::SeqCst), 0);
            swap.release_chain_place_of(&MakerSwapEvent::MakerPaymentSent(ident));
            assert_eq!(released.load(std::sync::atomic::Ordering::SeqCst), 1);
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "maker_derived_htlc_key_tests.rs"]
mod maker_derived_htlc_key_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "maker_hd_coin_swap_key_tests.rs"]
mod maker_hd_coin_swap_key_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "claim_recheck_maker_tests.rs"]
mod claim_recheck_maker_tests;

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "claim_fee_raise_maker_tests.rs"]
mod claim_fee_raise_maker_tests;
