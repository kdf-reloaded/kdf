//! # Purpose
//! Cross-cutting types, constants, and persistence helpers shared by
//! the Maker V2 and Taker V2 atomic-swap state machines.
//!
//! # Public exports
//! - [`AbortReason`] — tagged union of every reason a V2 swap can abort
//! - [`SwapStateMachineError`], [`SwapRecreateError`] — infrastructure errors
//! - [`SwapV2Type`], [`ActiveSwapV2Info`] — active-swap registry types
//! - [`StoredTxPreimage`], [`StoredMakerNegotiationData`],
//!   [`StoredTakerNegotiationData`] — DB-persisted negotiation artefacts
//! - [`SwapRecreateCtx`] — context plumbed through state-machine recreate
//! - `MakerSwapStorage`, `TakerSwapStorage` — `StateMachineStorage`
//!   impls (SQLite native / no-op WASM)
//! - [`spawn_reentrancy_lock_renew`], and the R6 lock of version-two runs (`acquire_v2_swap_lock`,
//!   [`V2_SWAP_LOCK_TTL`], [`V2_SWAP_LOCK_RENEW_INTERVAL`])
//! - On native: `read_swap_v2_events`, `get_swap_type` for RPC dispatch
//! - On `pub(super)`: `swap_kickstart_handler_for_{maker,taker}` and
//!   the [`GetSwapCoins`] trait used by recovery
//!
//! # Invariants
//! - DB schema (`my_swaps` columns) is shared with V1; do not change
//!   column names without a migration.
//! - `SwapV2Type` discriminant integers (1 = maker, 2 = taker) are
//!   persisted on disk: never reorder.
//! - `serde` tag/content names of [`AbortReason`] and the
//!   `Stored*NegotiationData` structs are part of the stored events
//!   format consumed by `swap_v2_rpcs`.
//! - The V2 protocol introduces a "funding" step before the actual
//!   payment. Confirmation gates (`require_*_confirm_before_*`) wait
//!   for `min(configured_confs, 1)` block confirmations; when disabled
//!   mempool visibility suffices, polled every
//!   [`SWAP_TX_VISIBILITY_POLL_SECS`] up to
//!   [`SWAP_TX_VISIBILITY_GRACE_SECS`].

use coins::lp_coinfind;
use coins::swap_evidence::is_undetermined;
use coins::{MakerCoinSwapOpsV2, MmCoin, MmCoinEnum, ParseCoinAssocTypes, RawTransactionRequest, TakerCoinSwapOpsV2,
            Transaction};
use common::executor::{spawn, Timer};
use common::log::log_crate::Level;
use common::log::{debug, error, id_for_log, info, warn};
use derive_more::Display;
use futures::compat::Future01CompatExt;
use futures::future::{abortable, AbortHandle};
use mm2_core::mm_ctx::MmArc;
use mm2_err_handle::prelude::*;
use mm2_state_machine::storable_state_machine::{StateMachineDbRepr, StateMachineStorage, StorableStateMachine};
use rpc::v1::types::Bytes as BytesJson;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg(test)] use mocktopus::macros::*;

use super::chain_places::{hold_places_of_resumed_swap, SwapPlacesGuard};
use super::evidence_wait::{funding_refund_cap_text, funding_refund_gate_cap_text, maker_refund_cap_text,
                           refund_cap_text, refund_gate_cap_text, Read, WaitLog};
use super::nft_maker_swap_v2::{select_nft_swap_v2_post_maker_payment_restart_from_tx,
                               select_nft_swap_v2_pre_maker_payment_restart, NftSwapV2PostMakerPaymentRestart,
                               NftSwapV2RestartDecision, NftSwapV2TakerAsset};
use super::swap_lock::{SwapLock, SwapLockOps};
pub use super::swap_v2_record::{RevealedFundingSecret, StoredTradeFee, StoredTx};
use super::swap_versioning::{SwapVersion, NFT_SWAP_V2_VERSION};
use super::{maker_swap_v2::MakerSwapDbRepr, maker_swap_v2::MakerSwapEvent, maker_swap_v2::MakerSwapStateMachine};
use super::{taker_swap_v2::TakerSwapDbRepr, taker_swap_v2::TakerSwapEvent, taker_swap_v2::TakerSwapStateMachine};

// Constants ------------------------------------------------------------------

/// Maximum time (seconds) to wait for a transaction to appear in the mempool
/// before considering it missing.
pub const SWAP_TX_VISIBILITY_GRACE_SECS: f64 = 30.0;

/// Polling interval when checking mempool visibility.
pub const SWAP_TX_VISIBILITY_POLL_SECS: f64 = 1.0;

/// P2P negotiation timeout — how long each side waits for the counterparty's
/// negotiation messages before aborting.
pub const NEGOTIATION_TIMEOUT_SEC: u64 = 90;

/// How long after the taker funding information arrived the maker still signs and sends its payment (seconds). It
/// stays inside the taker's 180 s wait for the maker payment (`NEGOTIATION_TIMEOUT_SEC` plus the 90 s grace
/// `BASIC_COMM_TIMEOUT`).
pub const MAKER_PAYMENT_SEND_WINDOW_SECS: u64 = 150;

/// How long after the taker funding information arrived the maker reads again its minimum fee of the funding spend
/// while the read cannot be made (seconds). It stays inside the taker's 180 s wait for the maker payment
/// (`NEGOTIATION_TIMEOUT_SEC` plus the 90 s grace `BASIC_COMM_TIMEOUT`).
pub const FUNDING_MIN_FEE_READ_WINDOW_SECS: u64 = 60;

/// The pause between two reads of the maker's minimum fee of the funding spend that could not be made (seconds).
pub const FUNDING_MIN_FEE_READ_INTERVAL_SECS: f64 = 5.0;

/// The topic prefix used for V2 swap P2P messages (canonical definition in lp_swap.rs).
pub const SWAP_V2_PREFIX: &str = "swapv2";

pub(super) fn confirmation_gate_confs(configured_confs: u64) -> u64 { configured_confs.min(1) }

// The propagation gate ------------------------------------------------------

/// How the propagation gate of a counterparty transaction ended (CRD ch.52 R20, R29 item 3).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TxVisibility {
    /// The backend showed the transaction, or answered the rebroadcast as one it already has.
    Visible,
    /// The window passed without the transaction being shown. `last_error` is the text of the last failed read, for
    /// the debug log only: it may name a node, so it never goes into an event.
    NotVisible { last_error: Option<String> },
}

/// The propagation gate (CRD ch.52 R20): reads the transaction with `read` every [`SWAP_TX_VISIBILITY_POLL_SECS`]
/// until it is shown or [`SWAP_TX_VISIBILITY_GRACE_SECS`] have passed since the start on the clock `now_ms`, and on
/// the first miss broadcasts it once more with `rebroadcast`, best effort.
///
/// `read` answers `Ok` when the backend shows the transaction; any error is a miss of that poll, never a failure of
/// the gate. A rebroadcast answered as a transaction the backend already has, waiting or mined, counts as visible;
/// any other answer of it changes nothing, and the next read decides.
pub(super) async fn poll_tx_visibility<Read, ReadFut, Again, AgainFut, Sleep, SleepFut>(
    mut read: Read,
    rebroadcast: Again,
    now_ms: impl Fn() -> u64,
    mut sleep: Sleep,
) -> TxVisibility
where
    Read: FnMut() -> ReadFut,
    ReadFut: std::future::Future<Output = Result<(), String>>,
    Again: FnOnce() -> AgainFut,
    AgainFut: std::future::Future<Output = Result<(), String>>,
    Sleep: FnMut(f64) -> SleepFut,
    SleepFut: std::future::Future<Output = ()>,
{
    let window_ms = (SWAP_TX_VISIBILITY_GRACE_SECS * 1000.) as u64;
    let start = now_ms();
    let mut rebroadcast = Some(rebroadcast);
    loop {
        let last_error = match read().await {
            Ok(()) => return TxVisibility::Visible,
            Err(e) => e,
        };
        if let Some(rebroadcast) = rebroadcast.take() {
            if let Err(e) = rebroadcast().await {
                if coins::saved_fee::answer_means_already_known(&e) {
                    return TxVisibility::Visible;
                }
            }
        }
        if now_ms().saturating_sub(start) >= window_ms {
            return TxVisibility::NotVisible {
                last_error: Some(last_error),
            };
        }
        sleep(SWAP_TX_VISIBILITY_POLL_SECS).await;
    }
}

/// [`poll_tx_visibility`] of `tx` on `coin`, for the swap `swap_uuid`: the read asks the coin's backend for the
/// transaction by its id, and the rebroadcast sends the bytes this node holds. `now_ms` and `sleep` are the clock
/// and the pause of the polls. The texts of failed reads and of a failed rebroadcast go to the debug log only.
pub(super) async fn tx_visibility_gate<C, Tx, Sleep, SleepFut>(
    coin: &C,
    swap_uuid: &Uuid,
    tx: &Tx,
    now_ms: impl Fn() -> u64,
    sleep: Sleep,
) -> TxVisibility
where
    C: MmCoin,
    Tx: Transaction + ?Sized,
    Sleep: FnMut(f64) -> SleepFut,
    SleepFut: std::future::Future<Output = ()>,
{
    let tx_hash = hex::encode(tx.tx_hash().0);
    let tx_bytes = tx.tx_hex();
    let read = || {
        let request = RawTransactionRequest {
            coin: coin.ticker().to_owned(),
            tx_hash: tx_hash.clone(),
        };
        let shown = coin.get_raw_transaction(request).compat();
        async move { shown.await.map(|_| ()).map_err(|e| e.to_string()) }
    };
    let rebroadcast = || {
        info!(
            "Swap {}: {} tx {} is not seen yet; it is broadcast once more",
            id_for_log(swap_uuid),
            coin.ticker(),
            tx_hash
        );
        let sent = coin.send_raw_tx_bytes(&tx_bytes).compat();
        async move {
            let sent = sent.await.map(|_| ());
            if let Err(e) = &sent {
                debug!("Swap {}: the rebroadcast failed: {}", id_for_log(swap_uuid), e);
            }
            sent
        }
    };
    let visibility = poll_tx_visibility(read, rebroadcast, now_ms, sleep).await;
    if let TxVisibility::NotVisible {
        last_error: Some(error),
    } = &visibility
    {
        debug!(
            "Swap {}: the last read of tx {} failed: {}",
            id_for_log(swap_uuid),
            tx_hash,
            error
        );
    }
    visibility
}

// Error / abort types --------------------------------------------------------

/// Reason a V2 swap was aborted.
#[derive(Clone, Debug, Deserialize, Display, Serialize)]
pub enum AbortReason {
    #[display(fmt = "Negotiation timed out")]
    NegotiationTimeout,
    #[display(fmt = "Negotiation failed: {}", _0)]
    NegotiationFailed(String),
    #[display(fmt = "Failed to send coin tx: {}", _0)]
    FailedToSendTx(String),
    #[display(fmt = "Failed to validate tx: {}", _0)]
    FailedToValidateTx(String),
    #[display(fmt = "Confirmation timed out: {}", _0)]
    ConfirmationTimeout(String),
    #[display(fmt = "Funding spend error: {}", _0)]
    FundingSpendError(String),
    #[display(fmt = "Taker aborted: {}", _0)]
    TakerAborted(String),
    #[display(fmt = "Maker aborted: {}", _0)]
    MakerAborted(String),
    #[display(fmt = "Internal error: {}", _0)]
    InternalError(String),
    // Taker-side abort reasons ----------------------------------------------
    #[display(fmt = "Failed to send payment: {}", _0)]
    FailedToSendPayment(String),
    #[display(fmt = "Did not receive maker payment: {}", _0)]
    DidNotReceiveMakerPayment(String),
    #[display(fmt = "Failed to parse maker payment: {}", _0)]
    FailedToParseMakerPayment(String),
    #[display(fmt = "Failed to parse funding spend preimage: {}", _0)]
    FailedToParseFundingSpendPreimg(String),
    #[display(fmt = "Failed to parse funding spend signature: {}", _0)]
    FailedToParseFundingSpendSig(String),
    #[display(fmt = "Maker payment validation failed: {}", _0)]
    MakerPaymentValidationFailed(String),
    #[display(fmt = "Funding spend preimage validation failed: {}", _0)]
    FundingSpendPreimageValidationFailed(String),
    #[display(fmt = "Maker payment not confirmed in time: {}", _0)]
    MakerPaymentNotConfirmedInTime(String),
    #[display(fmt = "Failed to generate spend preimage: {}", _0)]
    FailedToGenerateSpendPreimage(String),
    #[display(fmt = "Maker did not spend taker payment in time: {}", _0)]
    MakerDidNotSpendInTime(String),
    #[display(fmt = "Could not extract maker secret: {}", _0)]
    CouldNotExtractSecret(String),
    #[display(fmt = "Failed to spend maker payment: {}", _0)]
    FailedToSpendMakerPayment(String),
    #[display(fmt = "Maker payment spend not confirmed in time: {}", _0)]
    MakerPaymentSpendNotConfirmedInTime(String),
    #[display(fmt = "Taker funding refund failed: {}", _0)]
    TakerFundingRefundFailed(String),
    #[display(fmt = "Taker payment refund failed: {}", _0)]
    TakerPaymentRefundFailed(String),
    // The discriminants of the five reference vocabularies that the list above lacks, each with the value type of
    // its table (CRD ch.52 §52.10A item 4, item 7.5). This node reads them from stored records, and writes some of
    // them itself. It writes the first seven at the first state of either role (R12): the two start-height reasons and
    // the two fee-estimate reasons of the role's own list (R22, R36) for a failed read, and `BalanceCheckFailure` at
    // the balance check. It also writes `TakerPaymentSpendNotConfirmedInTime`, when the taker's confirmed refund of
    // the taker payment ended the maker's care of its claim (plan `claim-care-by-chain-time`, Part A).
    #[display(fmt = "Failed to get maker coin block: {}", _0)]
    FailedToGetMakerCoinBlock(String),
    #[display(fmt = "Failed to get taker coin block: {}", _0)]
    FailedToGetTakerCoinBlock(String),
    #[display(fmt = "Failed to get maker payment fee: {}", _0)]
    FailedToGetMakerPaymentFee(String),
    #[display(fmt = "Failed to get taker payment spend fee: {}", _0)]
    FailedToGetTakerPaymentSpendFee(String),
    #[display(fmt = "Failed to get taker payment fee: {}", _0)]
    FailedToGetTakerPaymentFee(String),
    #[display(fmt = "Failed to get maker payment spend fee: {}", _0)]
    FailedToGetMakerPaymentSpendFee(String),
    #[display(fmt = "Balance check failure: {}", _0)]
    BalanceCheckFailure(String),
    #[display(fmt = "Did not receive taker negotiation: {}", _0)]
    DidNotReceiveTakerNegotiation(String),
    #[display(fmt = "Taker aborted negotiation: {}", _0)]
    TakerAbortedNegotiation(String),
    #[display(fmt = "Received invalid taker negotiation")]
    ReceivedInvalidTakerNegotiation,
    #[display(fmt = "Too large started_at difference: {}", _0)]
    TooLargeStartedAtDiff(u64),
    #[display(fmt = "Taker provided invalid funding locktime: {}", _0)]
    TakerProvidedInvalidFundingLocktime(u64),
    #[display(fmt = "Taker provided invalid payment locktime: {}", _0)]
    TakerProvidedInvalidPaymentLocktime(u64),
    #[display(fmt = "Failed to parse pubkey: {}", _0)]
    FailedToParsePubkey(String),
    #[display(fmt = "Did not receive taker funding info: {}", _0)]
    DidNotReceiveTakerFundingInfo(String),
    #[display(fmt = "Failed to parse taker funding: {}", _0)]
    FailedToParseTakerFunding(String),
    #[display(fmt = "Taker funding validation failed: {}", _0)]
    TakerFundingValidationFailed(String),
    #[display(fmt = "Failed to generate funding spend: {}", _0)]
    FailedToGenerateFundingSpend(String),
    #[display(fmt = "Failed to send maker payment: {}", _0)]
    FailedToSendMakerPayment(String),
    #[display(fmt = "Maker payment refund failed: {}", _0)]
    MakerPaymentRefundFailed(String),
    #[display(fmt = "Did not get taker payment: {}", _0)]
    DidNotGetTakerPayment(String),
    #[display(fmt = "Failed to parse taker payment: {}", _0)]
    FailedToParseTakerPayment(String),
    #[display(fmt = "Taker payment not confirmed in time: {}", _0)]
    TakerPaymentNotConfirmedInTime(String),
    #[display(fmt = "Did not get taker payment spend preimage: {}", _0)]
    DidNotGetTakerPaymentSpendPreimage(String),
    #[display(fmt = "Taker payment spend preimage is not valid: {}", _0)]
    TakerPaymentSpendPreimageIsNotValid(String),
    #[display(fmt = "Taker payment spend not confirmed in time: {}", _0)]
    TakerPaymentSpendNotConfirmedInTime(String),
    #[display(fmt = "Failed to parse taker preimage: {}", _0)]
    FailedToParseTakerPreimage(String),
    #[display(fmt = "Failed to parse taker signature: {}", _0)]
    FailedToParseTakerSignature(String),
    #[display(fmt = "Taker payment spend broadcast failed: {}", _0)]
    TakerPaymentSpendBroadcastFailed(String),
    #[display(fmt = "Taker funding not spent in time")]
    TakerFundingNotSpentInTime,
    #[display(fmt = "Taker funding reclaimed via timelock")]
    TakerFundingReclaimedTimelock,
    /// The value is the taker's funding secret, public on chain after that refund. The display does not print it.
    #[display(fmt = "Taker funding reclaimed with its secret")]
    TakerFundingReclaimedSecret(RevealedFundingSecret),
    #[display(fmt = "Error on taker funding spend search: {}", _0)]
    ErrorOnTakerFundingSpendSearch(String),
    #[display(fmt = "Did not receive maker negotiation: {}", _0)]
    DidNotReceiveMakerNegotiation(String),
    #[display(fmt = "Failed to parse address: {}", _0)]
    FailedToParseAddress(String),
    #[display(fmt = "Maker provided invalid locktime: {}", _0)]
    MakerProvidedInvalidLocktime(u64),
    #[display(fmt = "Secret hash has unexpected length: {}", _0)]
    SecretHashUnexpectedLen(u64),
    #[display(fmt = "Did not receive maker negotiated: {}", _0)]
    DidNotReceiveMakerNegotiated(String),
    #[display(fmt = "Maker did not negotiate: {}", _0)]
    MakerDidNotNegotiate(String),
    #[display(fmt = "Failed to send taker funding: {}", _0)]
    FailedToSendTakerFunding(String),
    #[display(fmt = "Failed to send taker payment: {}", _0)]
    FailedToSendTakerPayment(String),
    // This project's additions ------------------------------------------------
    /// The taker could not read the fee of the spend of its funding, the premium the funding holds (the first state).
    #[display(fmt = "Failed to get taker funding spend fee: {}", _0)]
    FailedToGetTakerFundingSpendFee(String),
    /// The maker did not send its payment: the time to send it after the taker funding arrived has passed, or the
    /// record does not say when the funding arrived.
    #[display(fmt = "Maker payment send window passed: {}", _0)]
    MakerPaymentSendWindowPassed(String),
}

/// Seconds between two reads of a confirmation (CRD ch.52 R19, R33).
pub(super) const CONFIRMATION_POLL_SECS: u64 = 10;

/// Seconds a bounded wait of a swap step lasts past its lock time, and at least from the moment the step
/// first could act (CRD ch.51 §51.6G R100 item 9).
pub(super) const OWN_CLAIM_CONFIRMATION_WAIT_SECS: u64 = 3700;

/// How many times one run of the care of the node's own claim sends anew a claim that was mined and failed
/// (`v2_claim_care.rs`).
pub(super) const MAX_CLAIM_RESENDS: u32 = 3;

/// The end of a bounded wait of a swap step on undetermined reads (CRD ch.51 §51.6G R100 item 9): the later of
/// `lock_time` plus 3700 seconds and 3700 seconds after `entered_at`, the first unanswered read. The care of the
/// node's own claim no longer ends here (plan `claim-care-by-chain-time`, Part A; `v2_claim_care.rs`).
pub(super) fn own_claim_confirmation_deadline(lock_time: u64, entered_at: u64) -> u64 {
    lock_time.max(entered_at) + OWN_CLAIM_CONFIRMATION_WAIT_SECS
}

/// How the node's own claim is named in the abort text and in the log: the coin and the claim transaction, by
/// its hash, or by its bytes when they do not parse.
pub(super) fn own_claim_name(ticker: &str, claim_tx_hash: Result<String, String>) -> String {
    match claim_tx_hash {
        Ok(hash) => format!("{ticker} claim tx hash {hash}"),
        Err(tx_bytes) => format!("{ticker} claim tx bytes {tx_bytes}"),
    }
}

/// Writes one line of the care of the node's own claim to the log.
pub(super) fn log_own_claim_line(level: Level, line: String) { common::log::log_crate::log!(level, "{}", line) }

/// The fixed opening phrase of the abort text of a swap whose own claim was broadcast and whose confirmation
/// could not be read (CRD ch.52 R19, R33). By this phrase a reader of the event log tells such an abort from
/// one with nothing committed (CRD ch.52 R44); no other abort text starts with it.
pub const OWN_CLAIM_NOT_CONFIRMED_PHRASE: &str = "Own claim was broadcast but its confirmation could not be read: ";

/// What the abort text of the 30-day end of the care of an own claim says after the claim's name (plan
/// `claim-care-by-chain-time`, decision 9).
const OWN_CLAIM_CARE_LIMIT_TEXT: &str =
    "; it is not confirmed 30 days after the last lock time of the swap, and nothing more is sent";

/// The abort text of an own claim whose care ended 30 days after the swap's last lock time:
/// [`OWN_CLAIM_NOT_CONFIRMED_PHRASE`], then `claim`, the name [`own_claim_name`] gives, then what the end means. The
/// text is stored with the swap and shown by the status RPCs, so it carries no error text of a node call.
fn own_claim_not_confirmed_text(claim: &str) -> String {
    format!("{OWN_CLAIM_NOT_CONFIRMED_PHRASE}{claim}{OWN_CLAIM_CARE_LIMIT_TEXT}")
}

/// Whether `text`, the text of a version-two swap's failed state, is that of the 30-day end of the care of its own
/// claim ([`own_claim_not_confirmed_text`]); the manual recovery tells that end by it.
pub(super) fn is_own_claim_care_limit_text(text: &str) -> bool {
    text.starts_with(OWN_CLAIM_NOT_CONFIRMED_PHRASE) && text.ends_with(OWN_CLAIM_CARE_LIMIT_TEXT)
}

/// The maker's abort reason when the care of its claim of the taker payment ended 30 days after the swap's last lock
/// time with the claim not confirmed (CRD ch.52 R19; plan `claim-care-by-chain-time`, decision 9).
pub(super) fn maker_own_claim_not_confirmed_reason(claim: &str) -> AbortReason {
    AbortReason::InternalError(own_claim_not_confirmed_text(claim))
}

/// The taker's abort reason when the care of its claim of the maker payment ended 30 days after the swap's last lock
/// time with the claim not confirmed (CRD ch.52 R33; plan `claim-care-by-chain-time`, decision 9).
pub(super) fn taker_own_claim_not_confirmed_reason(claim: &str) -> AbortReason {
    AbortReason::MakerPaymentSpendNotConfirmedInTime(own_claim_not_confirmed_text(claim))
}

// Waits on undetermined reads ------------------------------------------------

/// What a swap step does after one chain read it rests on (CRD ch.51 §51.6G R100 items 3 and 9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AfterRead {
    /// The read gave a determined answer or failed in another way; the step handles it as its own rule says.
    Determined,
    /// The read is undetermined and the wait has not reached its bound: the step reads again.
    ReadAgain,
    /// The read is undetermined and the wait has reached its bound: the swap ends.
    BoundPassed,
}

/// How [`UndeterminedWait::read`] ended.
pub(super) enum ReadEnd<T, E> {
    /// A determined answer.
    Answer(T),
    /// A failure that is not an undetermined read.
    Failed(E),
    /// The read stayed undetermined until the bound of the wait. Carries the text of the last error, which may
    /// hold what an operator keeps private and is never put into an event.
    BoundPassed(String),
}

/// The wait of one swap step on chain reads that could not be determined (CRD ch.51 §51.6G R100 items 3 and 9).
///
/// A step neither refunds nor claims on an undetermined read; it reads again. The wait ends 3700 seconds after
/// the first undetermined answer that was read at or after `lock_time`, the moment the step first could act; an
/// undetermined answer before the lock time is waited on and does not start that count. So the wait never ends
/// before `lock_time` plus 3700 seconds. The moment is kept in memory only, so a resumed swap starts a new wait.
///
/// # What the coin must guarantee
///
/// A coin read with its own `wait_until` (a confirmation wait, a search for a spend) checks the clock before it
/// asks a node and answers "timed out" without a read once `wait_until` has passed. The step's own deadline and
/// the coin's `wait_until` are therefore two values: [`coin_wait_until`] gives every read after an undetermined
/// answer a `wait_until` that has not passed, and the step's deadline is judged here, by [`answered_too_late`].
/// The engine takes "timed out" from such a read as a determined "not in time". That rests on one rule for a coin
/// whose reads can be undetermined: a call whose `wait_until` has not passed asks its nodes at least once, and it
/// answers "timed out" only when its last read in that call was determined; an undetermined read is answered
/// with the marker and is never turned into "timed out", "nothing found" or "not confirmed".
pub(super) struct UndeterminedWait {
    lock_time: u64,
    waited: bool,
    first_at: Option<u64>,
    log: WaitLog,
}

/// The `wait_until` a coin read is given: the step's own `deadline` for the first read of a wait, and for a read
/// that follows an undetermined answer at least `min_wait_until`, so that the coin reads instead of answering
/// "timed out" from its clock alone. `min_wait_until` is what [`UndeterminedWait::read`] hands its `read`.
pub(super) fn coin_wait_until(deadline: u64, min_wait_until: u64) -> u64 { deadline.max(min_wait_until) }

impl UndeterminedWait {
    pub(super) fn new(lock_time: u64) -> Self {
        UndeterminedWait {
            lock_time,
            waited: false,
            first_at: None,
            log: WaitLog::new(),
        }
    }

    /// Whether a read of this wait was undetermined.
    pub(super) fn waited(&self) -> bool { self.waited }

    /// Judges one read at the time `now`: `error` is the text of its error, `None` for an answer. An error is an
    /// undetermined read when it carries the marker anywhere in its text.
    pub(super) fn after_read(&mut self, error: Option<&str>, now: u64) -> AfterRead {
        match error {
            Some(error) if is_undetermined(error) => self.after_unanswered(now),
            _ => AfterRead::Determined,
        }
    }

    /// Judges, at the time `now`, a read before a refund that gave no answer the step may act on: an undetermined
    /// read, a look that failed or found a spend it cannot act on, or a read whose inputs the swap's saved events
    /// do not hold. It counts toward the bound exactly as an undetermined read does, and never ends as
    /// [`AfterRead::Determined`].
    pub(super) fn after_unanswered(&mut self, now: u64) -> AfterRead {
        self.waited = true;
        if now >= self.lock_time && self.first_at.is_none() {
            self.first_at = Some(now);
        }
        match self.first_at {
            Some(first_at) if now >= own_claim_confirmation_deadline(self.lock_time, first_at) => {
                AfterRead::BoundPassed
            },
            _ => AfterRead::ReadAgain,
        }
    }

    /// Logs one wait of the step on `kind`: the first line at WARN, naming `ticker` and no error text; the repeats
    /// and `text` at DEBUG.
    pub(super) fn note(&mut self, swap_uuid: &Uuid, ticker: &str, kind: CappedRead, text: &str) {
        self.log.note(swap_uuid, ticker, kind.logged_as(), text);
    }

    /// Repeats `read` every `poll_secs` while it is undetermined, until it gives an answer, fails in another way,
    /// or the bound of the wait has passed. `now` is the clock in seconds. The first undetermined read gives one
    /// warning that names `ticker` and no error text; the repeats and every error text go to debug level.
    ///
    /// `read` is handed the earliest `wait_until` its coin call may use: zero for the first read, and one poll
    /// interval from now for a read that follows an undetermined answer (see [`coin_wait_until`]). The window is
    /// one poll interval and not the bound of the wait, because a coin read keeps polling until its `wait_until`.
    pub(super) async fn read<T, E, F, Fut>(
        &mut self,
        swap_uuid: &Uuid,
        ticker: &str,
        kind: CappedRead,
        poll_secs: u64,
        now: impl Fn() -> u64,
        mut read: F,
    ) -> ReadEnd<T, E>
    where
        E: std::fmt::Display,
        F: FnMut(u64) -> Fut,
        Fut: std::future::Future<Output = Result<T, E>>,
    {
        let mut min_wait_until = 0;
        loop {
            let error = match read(min_wait_until).await {
                Ok(answer) => return ReadEnd::Answer(answer),
                Err(error) => error,
            };
            let text = error.to_string();
            match self.after_read(Some(&text), now()) {
                AfterRead::Determined => return ReadEnd::Failed(error),
                AfterRead::BoundPassed => return ReadEnd::BoundPassed(text),
                AfterRead::ReadAgain => {
                    self.log.note(swap_uuid, ticker, kind.logged_as(), &text);
                    Timer::sleep(poll_secs as f64).await;
                    min_wait_until = now() + poll_secs;
                },
            }
        }
    }

    /// Reads a confirmation a step rests on, as [`UndeterminedWait::read`] does. `deadline` is the step's own
    /// deadline for the confirmation; `read` is handed the `wait_until` of its coin call, which is `deadline` for
    /// the first read and may be later for a read after an undetermined answer. Whether a confirmation came in
    /// time is judged against `deadline` alone.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn read_confirmation<F, Fut>(
        &mut self,
        swap_uuid: &Uuid,
        ticker: &str,
        kind: CappedRead,
        deadline: u64,
        poll_secs: u64,
        now: impl Fn() -> u64,
        mut read: F,
    ) -> ConfirmationEnd
    where
        F: FnMut(u64) -> Fut,
        Fut: std::future::Future<Output = Result<(), String>>,
    {
        let end = self
            .read(swap_uuid, ticker, kind, poll_secs, &now, |min_wait_until| {
                read(coin_wait_until(deadline, min_wait_until))
            })
            .await;
        confirmation_end(end, self.waited(), now(), deadline)
    }
}

/// How a confirmation read a step rests on ended.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ConfirmationEnd {
    Confirmed,
    /// Not confirmed, with the reason; the step handles it as its own rule says for a failed confirmation.
    NotConfirmed(String),
    /// Undetermined until the bound of the wait, with the text of the last error.
    BoundPassed(String),
}

/// Whether an answer that was read only after undetermined reads came too late to act on: the step's own
/// deadline for it has passed. This holds for a confirmation and for a funding spend that became the taker
/// payment. An answer read without such a wait is taken as the coin gave it.
pub(super) fn answered_too_late(waited: bool, now: u64, deadline: u64) -> bool { waited && now > deadline }

/// The reason text of a confirmation that [`answered_too_late`] refuses.
const CONFIRMED_AFTER_DEADLINE: &str = "the confirmation was read only after its deadline";

/// Turns the end of a confirmation read into what the step does. `waited` is whether a read of the wait was
/// undetermined, `now` the time the read ended, and `deadline` the step's own deadline for the confirmation.
fn confirmation_end(end: ReadEnd<(), String>, waited: bool, now: u64, deadline: u64) -> ConfirmationEnd {
    match end {
        ReadEnd::Answer(()) if answered_too_late(waited, now, deadline) => {
            ConfirmationEnd::NotConfirmed(CONFIRMED_AFTER_DEADLINE.to_string())
        },
        ReadEnd::Answer(()) => ConfirmationEnd::Confirmed,
        ReadEnd::Failed(error) => ConfirmationEnd::NotConfirmed(error),
        ReadEnd::BoundPassed(error) => ConfirmationEnd::BoundPassed(error),
    }
}

/// The read a step waits on while it is undetermined. It names the read in the log line of the wait and in the
/// abort of a wait that ended at its bound.
#[derive(Clone, Copy, Debug)]
pub(super) enum CappedRead {
    /// The maker's search for the spend of the taker funding.
    FundingSpendSearch,
    /// The maker's read of the taker payment's confirmation, before it claims.
    TakerPaymentConfirmation,
    /// The taker's read of the maker payment's confirmation, before it spends its funding.
    MakerPaymentConfirmation,
    /// The taker's search for the spend of the taker payment.
    TakerPaymentSpendSearch,
    /// The refund gate of the maker payment.
    MakerRefundGate,
    /// The refund gate of the taker payment.
    TakerRefundGate,
    /// The maker's look at the taker payment before it refunds the maker payment.
    MakerRefundLook,
    /// The taker's look at the taker payment before it refunds it.
    TakerRefundLook,
    /// The taker's search for the spend of its funding before it refunds the funding.
    FundingRefundSearch,
    /// The refund gate of the taker funding.
    FundingRefundGate,
}

/// The answer of `recover_funds_of_swap` for a version-two swap whose ending it does not recover.
pub(super) const NOT_RECOVERABLE_V2: &str =
    "Swap is not recoverable: only a swap that ended at the deadline of its refund step, or at the deadline of a chain \
     read with its own funds on chain, is recovered";

impl CappedRead {
    /// The kind of the read, for a text that names it.
    pub(super) fn read_kind(self) -> Read { self.logged_as() }

    /// Whether the read is a refund gate.
    pub(super) fn is_gate(self) -> bool { matches!(self.logged_as(), Read::Gate) }

    /// How the read is named in the log line of its wait.
    fn logged_as(self) -> Read {
        match self {
            CappedRead::FundingSpendSearch | CappedRead::FundingRefundSearch => Read::TakerFundingSearch,
            CappedRead::TakerPaymentConfirmation => Read::TakerPaymentConfirmation,
            CappedRead::MakerPaymentConfirmation => Read::MakerPaymentConfirmation,
            CappedRead::TakerPaymentSpendSearch | CappedRead::MakerRefundLook | CappedRead::TakerRefundLook => {
                Read::Look
            },
            CappedRead::MakerRefundGate | CappedRead::TakerRefundGate | CappedRead::FundingRefundGate => Read::Gate,
        }
    }
}

/// What a refund step's look at a payment, made before the refund is built, decided (CRD ch.51 R31a, R82;
/// §51.6G R100).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Look<S> {
    /// No spend the step must respect: the refund goes on.
    RefundGoesOn,
    /// The claim, proven by the swap's secret hash, is on chain: the step goes to the claim and never refunds.
    /// Carries the found spend.
    Claimed(S),
    /// No answer the step may act on: it builds no refund, waits and looks again. Carries the text for the log.
    Unanswered(String),
}

/// The text a look logs when it found a spend that it may not act on.
pub(super) const SPEND_NOT_ACTED_ON: &str = "a spend was found whose secret does not match the swap's secret hash";

/// Judges the look of a refund step. `found` is what the search read: `Ok(None)` when it asked its nodes and
/// found no spend, `Ok(Some((matches, spend)))` for a found `spend`, `matches` telling whether it carries the
/// secret of the hash the swap holds, and `Err(text)` when the search failed or was undetermined.
/// `other_spend_refunds` is whether a found spend without that secret lets the refund go on: true for the maker,
/// for whom it is the taker's refund of the taker payment (CRD ch.51 R82 item 2); false for the taker, who acts on
/// one answer only when the secret proves it (ch.51 R31a, status note of 2026-11-23).
pub(super) fn judge_look<S>(found: Result<Option<(bool, S)>, String>, other_spend_refunds: bool) -> Look<S> {
    match found {
        Ok(None) => Look::RefundGoesOn,
        Ok(Some((true, spend))) => Look::Claimed(spend),
        Ok(Some((false, _))) if other_spend_refunds => Look::RefundGoesOn,
        Ok(Some((false, _))) => Look::Unanswered(SPEND_NOT_ACTED_ON.to_owned()),
        Err(error) => Look::Unanswered(error),
    }
}

/// The text a maker's look logs when it found a spend from which no secret could be extracted.
pub(super) const SPEND_SECRET_NOT_EXTRACTED: &str = "a spend was found whose secret could not be extracted";

/// What the maker's look makes of a spend of the taker payment it found, in the form [`judge_look`] takes.
/// `is_refund` is the coin's answer, from the structure of the spend, whether it is the taker's own refund of the
/// taker payment (the refund path carries no secret). Then:
/// - a spend told to be the taker's refund is positively that refund (`false`: no secret of the maker is in it);
/// - any other spend is a claim: the maker's own secret is its own claim (`true`); a failed extraction or another
///   secret answers nothing the step may act on, so it is an `Err` with a fixed text.
pub(super) fn maker_look_found<S, E>(
    is_refund: bool,
    extracted: Result<[u8; 32], E>,
    own_secret: &[u8],
    spend: S,
) -> Result<Option<(bool, S)>, String> {
    if is_refund {
        return Ok(Some((false, spend)));
    }
    match extracted {
        Ok(secret) if secret.as_slice() == own_secret => Ok(Some((true, spend))),
        Ok(_) => Err(SPEND_NOT_ACTED_ON.to_owned()),
        Err(_) => Err(SPEND_SECRET_NOT_EXTRACTED.to_owned()),
    }
}

/// What a failed search for the spend of a payment means to the look before a refund: "timed out" is a
/// determined "not spent", because the coin asked its nodes within the window it was given (see
/// [`UndeterminedWait`]); any other error leaves the look without an answer, with its text for the log.
pub(super) fn spend_search_error<S>(error: &MmError<coins::FindPaymentSpendError>) -> Result<Option<S>, String> {
    match error.get_inner() {
        coins::FindPaymentSpendError::Timeout { .. } => Ok(None),
        _ => Err(error.to_string()),
    }
}

/// Which refund of the taker funding a refund attempt builds (CRD ch.52 R34, maintainer decision of 2026-11-24).
#[derive(Debug, PartialEq, Eq)]
pub(super) enum FundingRefundBranch {
    /// Before the funding locktime: the refund that reveals the taker's own secret.
    Secret,
    /// At or after the funding locktime: the timelock refund, after the refund gate.
    Timelock,
}

/// The branch of the funding refund at the time `now`.
pub(super) fn funding_refund_branch(now: u64, funding_locktime: u64) -> FundingRefundBranch {
    if now >= funding_locktime {
        FundingRefundBranch::Timelock
    } else {
        FundingRefundBranch::Secret
    }
}

/// How long one look before a refund may search, in seconds. A coin search answers "timed out" only after it
/// asked its nodes within this window (see [`UndeterminedWait`]); that answer is then a determined "not spent".
pub(super) const REFUND_LOOK_WINDOW_SECS: u64 = 30;

/// The log text of a read before a refund whose inputs the swap's saved events do not hold.
pub(super) const HISTORY_LACKS_INPUTS: &str = "the swap's saved events do not hold the transaction or start block \
                                               this read needs";

/// The abort reason of a refund step that could not make its read `read` on the coin `ticker` until the bound of
/// its wait, because the swap's saved events do not hold what the read needs. It carries no error text.
pub(super) fn history_lacks_inputs_reason(read: CappedRead, ticker: &str) -> AbortReason {
    let text = |what: &str, not_refunded: &str| {
        format!(
            "{what} on {ticker} could not be made before the refund deadline: the swap's saved events do not hold \
             the transaction or start block it needs; {not_refunded} is not refunded and needs a manual refund"
        )
    };
    match read {
        CappedRead::FundingRefundSearch | CappedRead::FundingRefundGate => AbortReason::TakerFundingRefundFailed(text(
            "the search for the spend of the taker funding",
            "the taker funding",
        )),
        CappedRead::TakerRefundLook | CappedRead::TakerRefundGate | CappedRead::TakerPaymentSpendSearch => {
            AbortReason::TakerPaymentRefundFailed(text(
                "the look for a spend or refund of the taker payment",
                "the taker payment",
            ))
        },
        _ => AbortReason::InternalError(text(
            "the look for a spend or refund of the taker payment",
            "the maker payment",
        )),
    }
}

/// Logs an event of a refund step at info level under the swap's uuid. The uuid is passed on as a value of its
/// own, as the wait of the undetermined reads does.
pub(super) fn log_refund_step(swap_uuid: &Uuid, step: &str) {
    info!("Swap {}: {}", swap_uuid, step);
}

/// Logs a failed refund gate at error level under the swap's uuid, with the retry in `retry_secs` seconds.
pub(super) fn log_refund_gate_failed(swap_uuid: &Uuid, error: &str, retry_secs: u64) {
    error!(
        "Swap {}: can_refund_htlc error: {}, retrying in {}s",
        swap_uuid, error, retry_secs
    );
}

/// How long a refund step waits before it repeats a read that gave no answer it may act on, in seconds.
pub(super) const REFUND_RETRY_SECS: u64 = 30;

/// Handles one read before a refund that gave no answer the step may act on (CRD ch.51 §51.6G R100 items 3 and
/// 9): once the bound of `wait` has passed it answers the abort reason, which names `read` on `ticker`;
/// otherwise it logs the wait and sleeps [`REFUND_RETRY_SECS`] and answers `None`. `text` is for the log only.
/// `history_lacks_inputs` tells that the read could not run because the swap's saved events lack its inputs.
pub(super) async fn wait_after_unanswered(
    wait: &mut UndeterminedWait,
    swap_uuid: &Uuid,
    ticker: &str,
    read: CappedRead,
    text: &str,
    history_lacks_inputs: bool,
) -> Option<AbortReason> {
    if wait.after_unanswered(common::now_ms() / 1000) == AfterRead::BoundPassed {
        return Some(if history_lacks_inputs {
            history_lacks_inputs_reason(read, ticker)
        } else {
            undetermined_cap_reason(read, ticker, text)
        });
    }
    wait.note(swap_uuid, ticker, read, text);
    Timer::sleep(REFUND_RETRY_SECS as f64).await;
    None
}

/// The text of the abort of a step whose read stayed undetermined until the bound of its wait: the kind of the
/// read, the coin, what was not done, and the fix (CRD ch.51 §51.6G R100 item 9). It carries no error text.
fn undetermined_cap_text(read: &str, ticker: &str, left_undone: &str) -> String {
    format!(
        "{read} on {ticker} did not give a determined answer before its deadline (no two nodes agreed, or the \
         trusted node did not answer); {left_undone}; add a server on a second host to the coin's node list or set \
         `swap_evidence_node`, then run `recover_funds_of_swap`"
    )
}

/// The text of the abort of a step outside a refund step whose read stayed undetermined until the bound of its wait,
/// with funds of the swap on chain: the kind of the read, the coin, what was not done, and the `action` a later
/// `recover_funds_of_swap` takes (docs/plans/v2-recovery-of-capped-endings.md). It carries no error text. Such a
/// read reaches its bound only while it is undetermined, so the cause is named as such.
fn recoverable_cap_text(read: &str, ticker: &str, left_undone: &str, action: &str) -> String {
    format!(
        "{read} on {ticker} did not give a determined answer before its deadline (no two nodes agreed, or the \
         trusted node did not answer); {left_undone}; run `recover_funds_of_swap` once the servers of the swap's \
         coins answer again: it {action}"
    )
}

/// The text of the abort of the taker's search for the maker's claim of the taker payment that stayed undetermined
/// until the bound of its wait. The refund step's own look keeps its text ([`refund_cap_text`]).
fn taker_payment_spend_cap_text(ticker: &str) -> String {
    recoverable_cap_text(
        "the look for a spend or refund of the taker payment",
        ticker,
        "the taker payment is not refunded",
        "looks for the maker's claim of the taker payment and otherwise refunds the taker payment",
    )
}

/// The abort reason of a step whose `read` on the coin `ticker` stayed undetermined until the bound of its wait.
/// Each read ends with the reason variant its state already uses. `last_error` only decides the kind named in the
/// texts shared with the legacy swap; no part of it is in the reason.
pub(super) fn undetermined_cap_reason(read: CappedRead, ticker: &str, last_error: &str) -> AbortReason {
    match read {
        CappedRead::FundingSpendSearch => AbortReason::FundingSpendError(recoverable_cap_text(
            "the search for the spend of the taker funding",
            ticker,
            "the maker payment is not refunded",
            "refunds the maker payment",
        )),
        // Not `ConfirmationTimeout`: the maker's aborts with that reason commit nothing (CRD ch.52 R19, R44),
        // and this one is reached with the maker payment on chain.
        CappedRead::TakerPaymentConfirmation => AbortReason::InternalError(recoverable_cap_text(
            "the read of the confirmation of the taker payment",
            ticker,
            "the maker payment is on chain, the taker payment is not claimed and the maker payment is not refunded",
            "refunds the maker payment",
        )),
        CappedRead::MakerPaymentConfirmation => AbortReason::MakerPaymentNotConfirmedInTime(recoverable_cap_text(
            "the read of the confirmation of the maker payment",
            ticker,
            "the taker funding is not spent and not refunded",
            "refunds the taker funding",
        )),
        CappedRead::TakerPaymentSpendSearch => {
            AbortReason::MakerDidNotSpendInTime(taker_payment_spend_cap_text(ticker))
        },
        CappedRead::MakerRefundGate => AbortReason::InternalError(undetermined_cap_text(
            "the refundability check",
            ticker,
            "the maker payment is not refunded",
        )),
        CappedRead::TakerRefundGate => AbortReason::TakerPaymentRefundFailed(refund_gate_cap_text(ticker, last_error)),
        CappedRead::MakerRefundLook => AbortReason::InternalError(maker_refund_cap_text(ticker, last_error)),
        CappedRead::TakerRefundLook => AbortReason::TakerPaymentRefundFailed(refund_cap_text(ticker, last_error)),
        CappedRead::FundingRefundSearch => {
            AbortReason::TakerFundingRefundFailed(funding_refund_cap_text(ticker, last_error))
        },
        CappedRead::FundingRefundGate => {
            AbortReason::TakerFundingRefundFailed(funding_refund_gate_cap_text(ticker, last_error))
        },
    }
}

/// Errors produced by the V2 state machine infrastructure itself.
#[derive(Debug, Display)]
pub enum SwapStateMachineError {
    #[display(fmt = "Storage error: {}", _0)]
    Storage(String),
    #[display(fmt = "Reentrancy lock error: {}", _0)]
    ReentrancyLock(String),
    #[display(fmt = "Recreate error: {}", _0)]
    Recreate(String),
    /// The run ended because the node is stopping, and the event of the transition `event` was not saved. The swap
    /// resumes at its last saved step at the next start. Not an error of the swap: the handler logs it as the stop
    /// it is ([`SwapStateMachineError::is_node_stop`]).
    #[display(
        fmt = "the node is stopping, the event {} is not saved, the swap resumes at this step at the next start",
        event
    )]
    StopEventNotSaved { event: &'static str },
    /// The run ended because the node is stopping: the event of the last transition is saved, and the next state
    /// does not run. The swap resumes from its saved record at the next start.
    #[display(fmt = "the node is stopping, the swap stops before its next step")]
    StopBeforeNextStep,
    /// The stored record of the swap does not parse: a column or an event does not read (CRD ch.52 R9, fifth case;
    /// §52.10A items 7.1, 7.2, 7.6). The swap is not resumed and stays unfinished in storage.
    #[display(fmt = "The stored swap record does not parse: {}", _0)]
    StoredRecordParse(String),
}

impl SwapStateMachineError {
    /// Whether the error is the end of a run by the stop of the node, not a failure.
    pub fn is_node_stop(&self) -> bool {
        match self {
            SwapStateMachineError::StopEventNotSaved { .. } | SwapStateMachineError::StopBeforeNextStep => true,
            SwapStateMachineError::StoredRecordParse(_)
            | SwapStateMachineError::Storage(_)
            | SwapStateMachineError::ReentrancyLock(_)
            | SwapStateMachineError::Recreate(_) => false,
        }
    }
}

/// Errors when recreating a state machine from stored events.
#[derive(Debug, Display)]
pub enum SwapRecreateError {
    #[display(fmt = "No events to recreate from")]
    NoEvents,
    #[display(fmt = "Coin not found: {}", _0)]
    CoinNotFound(String),
    #[display(fmt = "Coin not active: {}", _0)]
    CoinNotActive(String),
    #[display(fmt = "Internal: {}", _0)]
    Internal(String),
}

/// The per-swap peer-to-peer key pair of a stored swap. Every stored record reaches a recreate through `get_repr`,
/// which refuses a key of any width but 32 bytes (CRD ch.52 §52.10A item 7.6), so the key is never shortened or
/// zero-filled here; a key of another width refuses the recreate.
pub(super) fn p2p_keypair_from_repr(
    stored: Option<super::maker_swap_v2::SerializableKeypairBytes>,
) -> Result<Option<keys::KeyPair>, MmError<SwapRecreateError>> {
    let Some(stored) = stored else { return Ok(None) };
    let secret: [u8; 32] = stored.0.as_slice().try_into().map_err(|_| {
        MmError::new(SwapRecreateError::Internal(format!(
            "the stored p2p key holds {} bytes, not 32",
            stored.0.len()
        )))
    })?;
    let private = keys::Private {
        prefix: 0,
        secret: keys::Secret::from(secret),
        compressed: true,
        checksum_type: Default::default(),
    };
    Ok(keys::KeyPair::from_private(private).ok())
}

/// Context needed to recreate coin instances during swap recovery.
pub struct SwapRecreateCtx<MakerCoin, TakerCoin> {
    pub maker_coin: MakerCoin,
    pub taker_coin: TakerCoin,
}

// Active swap tracking -------------------------------------------------------

/// Metadata about a running V2 swap, stored in `SwapsContext` for UI queries.
#[derive(Clone, Debug)]
pub struct ActiveSwapV2Info {
    pub uuid: Uuid,
    pub maker_coin: String,
    pub taker_coin: String,
    pub swap_type: SwapV2Type,
}

/// Distinguishes maker V2 from taker V2 swaps in storage.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum SwapV2Type {
    MakerV2 = 1,
    TakerV2 = 2,
}

// Serializable preimage (for DB persistence) ---------------------------------

/// A preimage + signature pair stored as raw bytes in the DB.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StoredTxPreimage {
    pub preimage: BytesJson,
    pub signature: BytesJson,
}

// Negotiation data (what gets stored in events for reconstruction) -----------

/// Stored negotiation data from the maker side (used in maker events). The stored member names are those of the
/// reference (CRD ch.52 §52.10A item 4, item 7.4); this project's older names read as aliases (the status note of
/// 2026-12-22 after §52.10A, item 2).
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StoredMakerNegotiationData {
    pub taker_secret_hash: BytesJson,
    #[serde(rename = "taker_coin_htlc_pub_from_taker", alias = "taker_coin_htlc_pub")]
    pub taker_coin_htlc_pub: BytesJson,
    #[serde(rename = "maker_coin_htlc_pub_from_taker", alias = "maker_coin_htlc_pub")]
    pub maker_coin_htlc_pub: BytesJson,
    pub taker_coin_swap_contract: Option<BytesJson>,
    pub maker_coin_swap_contract: Option<BytesJson>,
    pub taker_payment_locktime: u64,
    pub taker_funding_locktime: u64,
    /// The taker-coin address the maker sent in its negotiation (`MakerNegotiation.taker_coin_address`), as it wrote
    /// it, under the name the taker's stored negotiation gives the same value. `None` in a record written before the
    /// maker stored it; then no member is written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taker_coin_maker_address: Option<String>,
}

/// Stored negotiation data from the taker side (used in taker events). The stored member names are those of the
/// reference (CRD ch.52 §52.10A item 4, item 7.4); this project's older names read as aliases (the status note of
/// 2026-12-22 after §52.10A, item 2).
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct StoredTakerNegotiationData {
    pub maker_secret_hash: BytesJson,
    #[serde(rename = "maker_coin_htlc_pub_from_maker", alias = "maker_coin_htlc_pub")]
    pub maker_coin_htlc_pub: BytesJson,
    #[serde(rename = "taker_coin_htlc_pub_from_maker", alias = "taker_coin_htlc_pub")]
    pub taker_coin_htlc_pub: BytesJson,
    pub maker_coin_swap_contract: Option<BytesJson>,
    pub taker_coin_swap_contract: Option<BytesJson>,
    pub maker_payment_locktime: u64,
    #[serde(rename = "taker_coin_maker_address", alias = "taker_coin_address")]
    pub taker_coin_address: String,
}

// Reentrancy lock helpers ----------------------------------------------------

/// Time-to-live of the swap lock of a version-two swap, fresh or resumed (CRD ch.52 R6, the same value as the
/// legacy swap lock of ch.51 R5, in the same lock namespace).
pub const V2_SWAP_LOCK_TTL: f64 = 40.0;

/// How often a version-two run renews its swap lock: strictly more often than [`V2_SWAP_LOCK_TTL`] (CRD ch.52 R6).
pub const V2_SWAP_LOCK_RENEW_INTERVAL: f64 = 30.0;

/// How long a version-two run waits before its one retry when the swap lock is held: one full time-to-live (CRD
/// ch.52 R6). A function so that a test can shorten the wait.
#[cfg_attr(test, mockable)]
pub(super) fn v2_lock_retry_wait(ttl_sec: f64) -> f64 { ttl_sec }

/// Takes the swap lock of a version-two swap by CRD ch.52 R6, for a fresh start and a resume alike: one attempt;
/// if the lock is held, one wait of a full time-to-live and exactly one retry; if it is still held, the
/// lock-contention error, before any event. An error of the lock itself ends the attempt at once.
pub(super) async fn acquire_v2_swap_lock(ctx: &MmArc, uuid: Uuid) -> Result<SwapLock, MmError<SwapStateMachineError>> {
    lock_with_one_retry(
        || SwapLock::lock(ctx, uuid, V2_SWAP_LOCK_TTL),
        v2_lock_retry_wait(V2_SWAP_LOCK_TTL),
        uuid,
    )
    .await
}

/// The retry sequence of [`acquire_v2_swap_lock`], over any way to try the lock.
pub(super) async fn lock_with_one_retry<L, F, Fut>(
    mut try_lock: F,
    wait_sec: f64,
    uuid: Uuid,
) -> Result<L, MmError<SwapStateMachineError>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = super::swap_lock::SwapLockResult<Option<L>>>,
{
    for attempt in 0..2 {
        match try_lock().await {
            Ok(Some(lock)) => return Ok(lock),
            Ok(None) if attempt == 0 => {
                info!(
                    "Swap {} lock is held by another run; waiting {} s before the one retry",
                    id_for_log(&uuid),
                    wait_sec
                );
                Timer::sleep(wait_sec).await;
            },
            Ok(None) => break,
            Err(e) => return MmError::err(SwapStateMachineError::ReentrancyLock(e.to_string())),
        }
    }
    MmError::err(SwapStateMachineError::ReentrancyLock(format!(
        "Swap {} is already locked by another instance",
        uuid
    )))
}

/// Spawn a background loop that periodically touches the swap lock to renew its TTL. The answer stops the loop:
/// aborting it drops the lock, which removes its file if the lock is still this run's (CRD ch.52 R5, R6, R59).
pub fn spawn_reentrancy_lock_renew(lock: SwapLock, interval_sec: f64) -> AbortHandle {
    let (renew, handle) = abortable(async move {
        loop {
            Timer::sleep(interval_sec).await;
            if let Err(e) = lock.touch().await {
                // If renewal fails the lock will eventually expire, allowing recovery.
                info!("Failed to renew swap lock: {}", e);
                break;
            }
        }
    });
    spawn(async move {
        // An aborted renewal is the normal end of a run.
        let _ = renew.await;
    });
    handle
}

/// The inputs of a fresh version-two start, the same for both roles (CRD ch.52 the status note after R5, item 2;
/// plan `v2-swap-start-path` section 3 item 4). The premium is zero and the message key is the node's persistent
/// peer-to-peer key (ch.52 R47), so neither is an input; the dex fee is computed inside the machine.
pub(crate) struct FreshSwapV2<MakerCoin, TakerCoin> {
    pub ctx: MmArc,
    /// The identifier of the taker request, on both sides.
    pub uuid: Uuid,
    pub maker_coin: MakerCoin,
    pub taker_coin: TakerCoin,
    /// The base amount of the reservation.
    pub maker_volume: common::mm_number::MmNumber,
    /// The rel amount of the reservation.
    pub taker_volume: common::mm_number::MmNumber,
    /// The node's clock, in seconds, when the machine is created.
    pub started_at: u64,
    /// One value for the pair, by the legacy rule (ch.51 §51.6K).
    pub lock_duration: u64,
    /// Chosen as for a legacy swap.
    pub conf_settings: super::SwapConfirmationsSettings,
    /// 32 fresh random bytes: the maker secret, or the taker's immediate-refund secret of the funding.
    pub secret: [u8; 32],
    /// From the two coins' families (ch.52 the status note after R70).
    pub secret_hash_algo: crypto::secret_hash_algo::SecretHashAlgo,
    /// The signer of the connect message the start follows: `TakerConnect` for the maker, `MakerConnected` for the
    /// taker. The per-swap inbox accepts messages only from this key (R5).
    pub counterparty_p2p_pub: secp256k1::PublicKey,
    /// This node's own tag: its order's tag for the maker, its request's tag for the taker.
    pub swap_version: u8,
}

/// The confirmation-order policy of version-two swaps. It is fixed, at the same values for a fresh start and a
/// resume; no setting and no RPC member selects another one, and the stricter alternatives stay in the machines as
/// unused internal values (CRD ch.52 the status note after R5, item 6, with R20 and R30; plan `v2-swap-start-path`
/// section 3 item 6).
pub(super) struct ConfirmationOrderPolicy {
    /// The maker waits for the taker funding's confirmations before it sends its payment (`false`: visibility is
    /// enough).
    pub(super) maker_requires_taker_funding_confirm: bool,
    /// The maker waits for the confirmation of its claim of the taker payment before `Completed`.
    pub(super) maker_requires_taker_payment_spend_confirm: bool,
    /// The taker waits for the maker payment's confirmations before it spends its funding.
    pub(super) taker_requires_maker_payment_confirm: bool,
    /// The taker waits for the confirmation of its claim of the maker payment before `Completed`.
    pub(super) taker_requires_maker_payment_spend_confirm: bool,
}

/// The only confirmation-order policy a version-two machine runs with.
pub(super) const V2_CONFIRMATION_ORDER_POLICY: ConfirmationOrderPolicy = ConfirmationOrderPolicy {
    maker_requires_taker_funding_confirm: false,
    maker_requires_taker_payment_spend_confirm: true,
    taker_requires_maker_payment_confirm: true,
    taker_requires_maker_payment_spend_confirm: true,
};

/// Logs how a version-two run ended with an error: the stop of the node at info level, as it is not an error of the
/// swap; anything else as an error. Shared by the fresh start and the resume.
pub(super) fn log_v2_run_end(uuid: &Uuid, e: &MmError<SwapStateMachineError>) {
    if e.get_inner().is_node_stop() {
        info!("swap {}: {}", id_for_log(uuid), e.get_inner());
    } else {
        error!("Error {} on trying to run the swap {}", e, id_for_log(uuid));
    }
}

// StateMachineDbRepr impls ---------------------------------------------------

impl StateMachineDbRepr for MakerSwapDbRepr {
    type Event = MakerSwapEvent;

    fn add_event(&mut self, event: Self::Event) { self.events.push(event); }
}

impl StateMachineDbRepr for TakerSwapDbRepr {
    type Event = TakerSwapEvent;

    fn add_event(&mut self, event: Self::Event) { self.events.push(event); }
}

// V2 Swap Storage — Native (SQLite) ------------------------------------------

cfg_native! {
    use async_trait::async_trait;
    use db_common::sqlite::rusqlite::params;
    use serde_json;
    use std::str::FromStr;
    use super::{MAKER_SWAP_V2_TYPE, TAKER_SWAP_V2_TYPE};
    use super::swap_v2_record::{amount_from_text, amount_to_text, check_other_p2p_pub, events_from_json,
                                normalized_events, p2p_privkey_from_column, p2p_privkey_to_column,
                                secret_from_column, secret_hash_algo_code, secret_hash_algo_from_row, FeeCoins,
                                StoredTxs, SwapLeg};
    use serde::de::DeserializeOwned;

    /// Why a stored row could not be turned into the record of a swap.
    enum RowReadError {
        /// The database could not be read.
        Storage(String),
        /// A column or an event does not read (CRD ch.52 R9, fifth case).
        Parse(String),
    }

    impl From<RowReadError> for SwapStateMachineError {
        fn from(e: RowReadError) -> Self {
            match e {
                RowReadError::Storage(e) => SwapStateMachineError::Storage(e),
                RowReadError::Parse(e) => SwapStateMachineError::StoredRecordParse(e),
            }
        }
    }

    /// SQLite-backed storage for V2 maker swaps.
    #[derive(Clone)]
    pub struct MakerSwapStorage {
        ctx: MmArc,
    }

    impl MakerSwapStorage {
        pub fn new(ctx: MmArc) -> Self { MakerSwapStorage { ctx } }
        pub fn get_ctx(&self) -> MmArc { self.ctx.clone() }
    }

    #[async_trait]
    impl StateMachineStorage for MakerSwapStorage {
        type MachineId = Uuid;
        type DbRepr = MakerSwapDbRepr;
        type Error = MmError<SwapStateMachineError>;

        async fn store_repr(&mut self, id: Self::MachineId, repr: Self::DbRepr) -> Result<(), Self::Error> {
            insert_swap_v2_maker(&self.ctx, &id, &repr)
                .map_to_mm(|e| SwapStateMachineError::Storage(e.to_string()))
        }

        async fn get_repr(&self, id: Self::MachineId) -> Result<Self::DbRepr, Self::Error> {
            get_swap_repr::<MakerSwapDbRepr>(&self.ctx, &id, MAKER_SWAP_V2_TYPE).map_to_mm(SwapStateMachineError::from)
        }

        async fn has_record_for(&mut self, id: &Self::MachineId) -> Result<bool, Self::Error> {
            has_swap_v2_record(&self.ctx, id)
                .map_to_mm(|e| SwapStateMachineError::Storage(e.to_string()))
        }

        async fn store_event(&mut self, id: Self::MachineId, event: MakerSwapEvent) -> Result<(), Self::Error> {
            append_swap_v2_event::<MakerSwapEvent>(&self.ctx, &id, event)
                .await
                .map_to_mm(|e| SwapStateMachineError::Storage(e.to_string()))
        }

        async fn get_unfinished(&self) -> Result<Vec<Self::MachineId>, Self::Error> {
            get_unfinished_swap_uuids(&self.ctx, MAKER_SWAP_V2_TYPE)
                .map_to_mm(|e| SwapStateMachineError::Storage(e.to_string()))
        }

        async fn mark_finished(&mut self, id: Self::MachineId) -> Result<(), Self::Error> {
            mark_swap_v2_finished(&self.ctx, &id)
                .map_to_mm(|e| SwapStateMachineError::Storage(e.to_string()))
        }
    }

    /// SQLite-backed storage for V2 taker swaps.
    #[derive(Clone)]
    pub struct TakerSwapStorage {
        ctx: MmArc,
    }

    impl TakerSwapStorage {
        pub fn new(ctx: MmArc) -> Self { TakerSwapStorage { ctx } }
        pub fn get_ctx(&self) -> MmArc { self.ctx.clone() }
    }

    #[async_trait]
    impl StateMachineStorage for TakerSwapStorage {
        type MachineId = Uuid;
        type DbRepr = TakerSwapDbRepr;
        type Error = MmError<SwapStateMachineError>;

        async fn store_repr(&mut self, id: Self::MachineId, repr: Self::DbRepr) -> Result<(), Self::Error> {
            insert_swap_v2_taker(&self.ctx, &id, &repr)
                .map_to_mm(|e| SwapStateMachineError::Storage(e.to_string()))
        }

        async fn get_repr(&self, id: Self::MachineId) -> Result<Self::DbRepr, Self::Error> {
            get_swap_repr::<TakerSwapDbRepr>(&self.ctx, &id, TAKER_SWAP_V2_TYPE).map_to_mm(SwapStateMachineError::from)
        }

        async fn has_record_for(&mut self, id: &Self::MachineId) -> Result<bool, Self::Error> {
            has_swap_v2_record(&self.ctx, id)
                .map_to_mm(|e| SwapStateMachineError::Storage(e.to_string()))
        }

        async fn store_event(&mut self, id: Self::MachineId, event: TakerSwapEvent) -> Result<(), Self::Error> {
            append_swap_v2_event::<TakerSwapEvent>(&self.ctx, &id, event)
                .await
                .map_to_mm(|e| SwapStateMachineError::Storage(e.to_string()))
        }

        async fn get_unfinished(&self) -> Result<Vec<Self::MachineId>, Self::Error> {
            get_unfinished_swap_uuids(&self.ctx, TAKER_SWAP_V2_TYPE)
                .map_to_mm(|e| SwapStateMachineError::Storage(e.to_string()))
        }

        async fn mark_finished(&mut self, id: Self::MachineId) -> Result<(), Self::Error> {
            mark_swap_v2_finished(&self.ctx, &id)
                .map_to_mm(|e| SwapStateMachineError::Storage(e.to_string()))
        }
    }

    // SQL helper functions --------------------------------------------------

    /// Fields extracted from either a maker or taker V2 swap DB repr, already
    /// resolved to the plain values the shared `my_swaps` INSERT statement
    /// binds. `insert_swap_v2_maker`/`insert_swap_v2_taker` each populate one
    /// of these from their own repr type and hand it to [`insert_swap_v2`].
    struct SwapV2InsertFields {
        my_coin: String,
        other_coin: String,
        started_at: u64,
        swap_type: u8,
        maker_volume: String,
        taker_volume: String,
        premium: String,
        dex_fee: String,
        dex_fee_burn: String,
        secret: Vec<u8>,
        secret_hash: Vec<u8>,
        secret_hash_algo: i64,
        p2p_privkey: Vec<u8>,
        lock_duration: u64,
        maker_coin_confs: u64,
        maker_coin_nota: bool,
        taker_coin_confs: u64,
        taker_coin_nota: bool,
        other_p2p_pub: Vec<u8>,
        swap_version: u8,
    }

    /// Insert a new V2 swap record into the my_swaps table.
    /// For maker swaps: my_coin = maker_coin, other_coin = taker_coin.
    /// For taker swaps: my_coin = taker_coin, other_coin = maker_coin.
    fn insert_swap_v2(ctx: &MmArc, uuid: &Uuid, fields: SwapV2InsertFields, role: &str) -> Result<(), String> {
        let conn = ctx.sqlite_connection();
        let uuid_str = uuid.to_string();
        let events_json = serde_json::to_string(&serde_json::json!([])).unwrap();

        conn.execute(
            "INSERT INTO my_swaps (
                my_coin, other_coin, uuid, started_at, swap_type, is_finished, events_json,
                maker_volume, taker_volume, premium, dex_fee, dex_fee_burn,
                secret, secret_hash, secret_hash_algo, p2p_privkey, lock_duration,
                maker_coin_confs, maker_coin_nota, taker_coin_confs, taker_coin_nota,
                other_p2p_pub, swap_version
            ) VALUES (?1,?2,?3,?4,?5,0,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22)",
            params![
                fields.my_coin, fields.other_coin, uuid_str, fields.started_at as i64,
                fields.swap_type as i64, events_json,
                fields.maker_volume, fields.taker_volume, fields.premium, fields.dex_fee, fields.dex_fee_burn,
                fields.secret, fields.secret_hash, fields.secret_hash_algo, fields.p2p_privkey,
                fields.lock_duration as i64,
                fields.maker_coin_confs as i64, fields.maker_coin_nota as i64,
                fields.taker_coin_confs as i64, fields.taker_coin_nota as i64,
                fields.other_p2p_pub, fields.swap_version as i64,
            ],
        )
        .map(|_| ())
        .map_err(|e| format!("Failed to insert V2 {} swap {}: {}", role, uuid, e))
    }

    fn insert_swap_v2_maker(ctx: &MmArc, uuid: &Uuid, repr: &MakerSwapDbRepr) -> Result<(), String> {
        let fields = SwapV2InsertFields {
            my_coin: repr.maker_coin.clone(),
            other_coin: repr.taker_coin.clone(),
            started_at: repr.started_at,
            swap_type: MAKER_SWAP_V2_TYPE,
            // CRD ch.52 §52.10A item 7.1: rational text; item 7.2: the reference code; item 7.6: 32 zero bytes
            // for "no own key".
            maker_volume: amount_to_text(&repr.maker_volume),
            taker_volume: amount_to_text(&repr.taker_volume),
            premium: amount_to_text(&repr.taker_premium),
            dex_fee: amount_to_text(&repr.dex_fee_amount),
            dex_fee_burn: amount_to_text(&repr.dex_fee_burn),
            secret: repr.maker_secret.0.to_vec(),
            secret_hash: repr.maker_secret_hash.to_vec(),
            secret_hash_algo: secret_hash_algo_code(repr.secret_hash_algo),
            p2p_privkey: p2p_privkey_to_column(repr.p2p_keypair.as_ref().map(|k| k.0.as_slice())),
            lock_duration: repr.lock_duration,
            maker_coin_confs: repr.conf_settings.maker_coin_confs,
            maker_coin_nota: repr.conf_settings.maker_coin_nota,
            taker_coin_confs: repr.conf_settings.taker_coin_confs,
            taker_coin_nota: repr.conf_settings.taker_coin_nota,
            other_p2p_pub: repr.taker_p2p_pub.to_vec(),
            swap_version: repr.swap_version,
        };
        insert_swap_v2(ctx, uuid, fields, "maker")
    }

    fn insert_swap_v2_taker(ctx: &MmArc, uuid: &Uuid, repr: &TakerSwapDbRepr) -> Result<(), String> {
        let fields = SwapV2InsertFields {
            my_coin: repr.taker_coin.clone(),
            other_coin: repr.maker_coin.clone(),
            started_at: repr.started_at,
            swap_type: TAKER_SWAP_V2_TYPE,
            // CRD ch.52 §52.10A items 7.1, 7.2 and 7.6, as for the maker row.
            maker_volume: amount_to_text(&repr.maker_volume),
            taker_volume: amount_to_text(&repr.taker_volume),
            premium: amount_to_text(&repr.taker_premium),
            dex_fee: amount_to_text(&repr.dex_fee_amount),
            dex_fee_burn: amount_to_text(&repr.dex_fee_burn),
            secret: repr.taker_secret.0.to_vec(),
            secret_hash: repr.taker_secret_hash.to_vec(),
            secret_hash_algo: secret_hash_algo_code(repr.secret_hash_algo),
            p2p_privkey: p2p_privkey_to_column(repr.p2p_keypair.as_ref().map(|k| k.0.as_slice())),
            lock_duration: repr.lock_duration,
            maker_coin_confs: repr.conf_settings.maker_coin_confs,
            maker_coin_nota: repr.conf_settings.maker_coin_nota,
            taker_coin_confs: repr.conf_settings.taker_coin_confs,
            taker_coin_nota: repr.conf_settings.taker_coin_nota,
            other_p2p_pub: repr.maker_p2p_pub.to_vec(),
            swap_version: repr.swap_version,
        };
        insert_swap_v2(ctx, uuid, fields, "taker")
    }

    /// Check if a V2 swap record exists for the given UUID.
    fn has_swap_v2_record(ctx: &MmArc, uuid: &Uuid) -> Result<bool, String> {
        let conn = ctx.sqlite_connection();
        let uuid_str = uuid.to_string();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM my_swaps WHERE uuid = ?1",
                params![uuid_str],
                |row| row.get(0),
            )
            .map_err(|e| format!("Failed to check swap record for {}: {}", uuid, e))?;
        Ok(count > 0)
    }

    /// The event array of a V2 row with the tickers of the swap's maker and taker coins.
    struct EventsRow {
        events_json: String,
        maker_coin: String,
        taker_coin: String,
    }

    /// Reads the event array of a V2 row and the tickers of its two coins.
    fn read_events_row(ctx: &MmArc, uuid: &Uuid) -> Result<EventsRow, String> {
        let conn = ctx.sqlite_connection();
        let (events_json, my_coin, other_coin, swap_type): (String, String, String, i64) = conn
            .query_row(
                "SELECT events_json, my_coin, other_coin, swap_type FROM my_swaps WHERE uuid = ?1",
                params![uuid.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(|e| format!("Failed to read events for {}: {}", id_for_log(uuid), e))?;
        let (maker_coin, taker_coin) = if swap_type == MAKER_SWAP_V2_TYPE as i64 {
            (my_coin, other_coin)
        } else {
            (other_coin, my_coin)
        };
        Ok(EventsRow { events_json, maker_coin, taker_coin })
    }

    /// Fills in the identifier of every stored transaction that has none by parsing its bytes with the coin of its
    /// leg (CRD ch.52 §52.10A item 7.7; the status note of 2026-12-22 after §52.10A, item 3). Only this project's
    /// older records lack identifiers; the running swap has both coins active. An empty member (an older record's
    /// missing transaction) stays as it is.
    async fn fill_missing_tx_hashes<E: StoredTxs>(
        ctx: &MmArc,
        events: &mut [E],
        maker_ticker: &str,
        taker_ticker: &str,
    ) -> Result<(), String> {
        let mut maker_coin: Option<MmCoinEnum> = None;
        let mut taker_coin: Option<MmCoinEnum> = None;
        for event in events.iter_mut() {
            for (leg, tx) in event.stored_txs_mut() {
                if tx.tx_hash.is_some() || tx.tx_hex.0.is_empty() {
                    continue;
                }
                let (slot, ticker) = match leg {
                    SwapLeg::Maker => (&mut maker_coin, maker_ticker),
                    SwapLeg::Taker => (&mut taker_coin, taker_ticker),
                };
                if slot.is_none() {
                    let coin = lp_coinfind(ctx, ticker)
                        .await?
                        .ok_or_else(|| format!("the coin {} is not active", ticker))?;
                    *slot = Some(coin);
                }
                let coin = slot.as_ref().ok_or_else(|| format!("the coin {} is not active", ticker))?;
                let parsed = coin
                    .tx_enum_from_bytes(&tx.tx_hex.0)
                    .map_err(|e| format!("a stored transaction of {} does not parse: {}", ticker, e))?;
                tx.tx_hash = Some(parsed.tx_hash());
            }
        }
        Ok(())
    }

    /// Appends an event to the event array of a V2 swap (CRD ch.52 §52.10A item 7.7). The whole array is read in any
    /// form it was stored in and written again in the newest form, with the identifier of every stored transaction,
    /// so that one record never mixes two forms. Only `events_json` is written; the other columns stay as they are.
    async fn append_swap_v2_event<E>(ctx: &MmArc, uuid: &Uuid, event: E) -> Result<(), String>
    where
        E: Serialize + DeserializeOwned + StoredTxs,
    {
        let stored = read_events_row(ctx, uuid)?;
        let fee_coins = FeeCoins::from_conf(ctx, &stored.maker_coin, &stored.taker_coin);
        let mut events: Vec<E> = events_from_json(&stored.events_json, &fee_coins)
            .map_err(|e| format!("Failed to read the events of {}: {}", id_for_log(uuid), e))?;
        events.push(event);
        fill_missing_tx_hashes(ctx, &mut events, &stored.maker_coin, &stored.taker_coin)
            .await
            .map_err(|e| format!("Failed to complete the events of {}: {}", id_for_log(uuid), e))?;
        let updated = serde_json::to_string(&events)
            .map_err(|e| format!("Failed to serialize updated events for {}: {}", id_for_log(uuid), e))?;

        // The array was read before the coin lookups above; it is written only if it is still the one read.
        let conn = ctx.sqlite_connection();
        let changed = conn
            .execute(
                "UPDATE my_swaps SET events_json = ?1 WHERE uuid = ?2 AND events_json = ?3",
                params![updated, uuid.to_string(), stored.events_json],
            )
            .map_err(|e| format!("Failed to update events for swap {}: {}", id_for_log(uuid), e))?;
        if changed == 0 {
            return Err(format!(
                "The events of swap {} changed while an event was appended",
                id_for_log(uuid)
            ));
        }
        Ok(())
    }

    /// Get the full swap DB repr for a V2 swap.
    /// We reconstruct it from the row columns + deserialized events. A row in the reference form and a row in this
    /// project's older form both read; a column or an event that does not read refuses the whole row (CRD ch.52
    /// R9, fifth case; §52.10A items 7.1–7.6; the status note of 2026-12-22 after §52.10A, items 2 and 4).
    fn get_swap_repr<R: DeserializeOwned>(ctx: &MmArc, uuid: &Uuid, swap_type: u8) -> Result<R, RowReadError> {
        let conn = ctx.sqlite_connection();
        let uuid_str = uuid.to_string();

        let row = conn
            .query_row(
                "SELECT my_coin, other_coin, started_at, events_json,
                        maker_volume, taker_volume, premium, dex_fee, dex_fee_burn,
                        secret, secret_hash, secret_hash_algo, p2p_privkey,
                        lock_duration, maker_coin_confs, maker_coin_nota,
                        taker_coin_confs, taker_coin_nota, other_p2p_pub, swap_version
                 FROM my_swaps WHERE uuid = ?1",
                params![uuid_str],
                |row| {
                    Ok(SwapV2Row {
                        my_coin: row.get(0)?,
                        other_coin: row.get(1)?,
                        started_at: row.get::<_, i64>(2)? as u64,
                        events_json: row.get(3)?,
                        maker_volume: row.get(4)?,
                        taker_volume: row.get(5)?,
                        premium: row.get(6)?,
                        dex_fee: row.get(7)?,
                        dex_fee_burn: row.get(8)?,
                        secret: row.get(9)?,
                        secret_hash: row.get(10)?,
                        secret_hash_algo: row.get::<_, i64>(11)?,
                        p2p_privkey: row.get(12)?,
                        lock_duration: row.get::<_, i64>(13)? as u64,
                        maker_coin_confs: row.get::<_, i64>(14)? as u64,
                        maker_coin_nota: row.get::<_, i64>(15)? != 0,
                        taker_coin_confs: row.get::<_, i64>(16)? as u64,
                        taker_coin_nota: row.get::<_, i64>(17)? != 0,
                        other_p2p_pub: row.get(18)?,
                        swap_version: row.get::<_, i64>(19)? as u8,
                    })
                },
            )
            .map_err(|e| RowReadError::Storage(format!("Failed to read swap repr for {}: {}", id_for_log(uuid), e)))?;

        let parse = |e: String| RowReadError::Parse(format!("swap {}: {}", id_for_log(uuid), e));
        let (maker_ticker, taker_ticker) = if swap_type == MAKER_SWAP_V2_TYPE {
            (&row.my_coin, &row.other_coin)
        } else {
            (&row.other_coin, &row.my_coin)
        };

        // Build the full repr as JSON, then deserialize to R.
        // This works because MakerSwapDbRepr and TakerSwapDbRepr are both Deserialize.
        let fee_coins = FeeCoins::from_conf(ctx, maker_ticker, taker_ticker);
        let events_val = normalized_events(&row.events_json, &fee_coins).map_err(parse)?;

        // CRD ch.52 §52.10A item 7.1 and the status note of 2026-12-22 after §52.10A, item 2: rational text, or
        // this project's older decimal.
        let amount = |text: &str| {
            amount_from_text(text)
                .and_then(|amount| serde_json::to_value(amount).map_err(|e| e.to_string()))
                .map_err(parse)
        };
        let maker_volume = amount(&row.maker_volume)?;
        let taker_volume = amount(&row.taker_volume)?;
        let premium = amount(&row.premium)?;
        let dex_fee = amount(&row.dex_fee)?;
        let dex_fee_burn = amount(&row.dex_fee_burn)?;

        // CRD ch.52 §52.10A item 7.6: exact widths, nothing shortened, padded or zero-filled.
        let secret_h256 = secret_from_column(&row.secret).map_err(parse)?;
        let p2p_keypair = p2p_privkey_from_column(&row.p2p_privkey).map_err(parse)?.map(|key| serde_json::json!(key));
        check_other_p2p_pub(&row.other_p2p_pub).map_err(parse)?;

        // CRD ch.52 §52.10A item 7.2: the code, checked against the stored secret hash.
        let secret_hash_algo = secret_hash_algo_from_row(row.secret_hash_algo, &row.secret, &row.secret_hash)
            .map_err(parse)?;
        let secret_hash_algo_str = serde_json::to_value(secret_hash_algo).map_err(|e| parse(e.to_string()))?;

        let conf_settings = serde_json::json!({
            "maker_coin_confs": row.maker_coin_confs,
            "maker_coin_nota": row.maker_coin_nota,
            "taker_coin_confs": row.taker_coin_confs,
            "taker_coin_nota": row.taker_coin_nota,
        });

        // BytesJson (rpc::v1::types::Bytes) serializes to/from hex strings,
        // so we must wrap raw Vec<u8> in BytesJson before putting into json!().
        let secret_hash_bytes = BytesJson::from(row.secret_hash);
        let other_p2p_pub_bytes = BytesJson::from(row.other_p2p_pub);

        let repr_json = if swap_type == MAKER_SWAP_V2_TYPE {
            serde_json::json!({
                "maker_coin": row.my_coin,
                "maker_volume": maker_volume,
                "maker_secret": secret_h256,
                "maker_secret_hash": secret_hash_bytes,
                "secret_hash_algo": secret_hash_algo_str,
                "started_at": row.started_at,
                "lock_duration": row.lock_duration,
                "taker_coin": row.other_coin,
                "taker_volume": taker_volume,
                "taker_premium": premium,
                "dex_fee_amount": dex_fee,
                "dex_fee_burn": dex_fee_burn,
                "conf_settings": conf_settings,
                "uuid": uuid_str,
                "p2p_keypair": p2p_keypair,
                "events": events_val,
                "taker_p2p_pub": other_p2p_pub_bytes,
                "swap_version": row.swap_version,
            })
        } else {
            serde_json::json!({
                "maker_coin": row.other_coin,
                "maker_volume": maker_volume,
                "taker_secret": secret_h256,
                "taker_secret_hash": secret_hash_bytes,
                "secret_hash_algo": secret_hash_algo_str,
                "started_at": row.started_at,
                "lock_duration": row.lock_duration,
                "taker_coin": row.my_coin,
                "taker_volume": taker_volume,
                "taker_premium": premium,
                "dex_fee_amount": dex_fee,
                "dex_fee_burn": dex_fee_burn,
                "conf_settings": conf_settings,
                "uuid": uuid_str,
                "p2p_keypair": p2p_keypair,
                "events": events_val,
                "maker_p2p_pub": other_p2p_pub_bytes,
                "swap_version": row.swap_version,
            })
        };

        serde_json::from_value(repr_json).map_err(|e| parse(e.to_string()))
    }

    /// Helper struct to hold a row from my_swaps.
    struct SwapV2Row {
        my_coin: String,
        other_coin: String,
        started_at: u64,
        events_json: String,
        maker_volume: String,
        taker_volume: String,
        premium: String,
        dex_fee: String,
        dex_fee_burn: String,
        secret: Vec<u8>,
        secret_hash: Vec<u8>,
        secret_hash_algo: i64,
        p2p_privkey: Vec<u8>,
        lock_duration: u64,
        maker_coin_confs: u64,
        maker_coin_nota: bool,
        taker_coin_confs: u64,
        taker_coin_nota: bool,
        other_p2p_pub: Vec<u8>,
        swap_version: u8,
    }

    /// Get UUIDs of all unfinished V2 swaps of the given type.
    fn get_unfinished_swap_uuids(ctx: &MmArc, swap_type: u8) -> Result<Vec<Uuid>, String> {
        let conn = ctx.sqlite_connection();
        let mut stmt = conn
            .prepare("SELECT uuid FROM my_swaps WHERE is_finished = 0 AND swap_type = ?1")
            .map_err(|e| format!("Failed to prepare unfinished swaps query: {}", e))?;

        let uuids = stmt
            .query_map(params![swap_type as i64], |row| {
                let uuid_str: String = row.get(0)?;
                Ok(uuid_str)
            })
            .map_err(|e| format!("Failed to query unfinished swaps: {}", e))?
            .filter_map(|r| r.ok())
            .filter_map(|s| Uuid::from_str(&s).ok())
            .collect();

        Ok(uuids)
    }

    /// The uuids of the finished swaps of version two, maker and taker, each with its swap type: the start-up
    /// candidates of the follow-up of refunds sent on one host's answer.
    pub(super) fn get_finished_v2_swap_uuids(ctx: &MmArc) -> Result<Vec<(Uuid, u8)>, String> {
        let conn = ctx.sqlite_connection();
        let mut stmt = conn
            .prepare("SELECT uuid, swap_type FROM my_swaps WHERE is_finished = 1 AND swap_type IN (?1, ?2)")
            .map_err(|e| format!("Failed to prepare finished swaps query: {}", e))?;
        let uuids = stmt
            .query_map(
                params![MAKER_SWAP_V2_TYPE as i64, TAKER_SWAP_V2_TYPE as i64],
                |row| {
                    let uuid: String = row.get(0)?;
                    let swap_type: i64 = row.get(1)?;
                    Ok((uuid, swap_type))
                },
            )
            .map_err(|e| format!("Failed to query finished swaps: {}", e))?
            .filter_map(|r| r.ok())
            .filter_map(|(uuid, swap_type)| Some((Uuid::from_str(&uuid).ok()?, u8::try_from(swap_type).ok()?)))
            .collect();
        Ok(uuids)
    }

    /// Mark a V2 swap as finished.
    fn mark_swap_v2_finished(ctx: &MmArc, uuid: &Uuid) -> Result<(), String> {
        let conn = ctx.sqlite_connection();
        let uuid_str = uuid.to_string();
        conn.execute(
            "UPDATE my_swaps SET is_finished = 1 WHERE uuid = ?1",
            params![uuid_str],
        )
        .map(|_| ())
        .map_err(|e| format!("Failed to mark swap {} as finished: {}", uuid, e))
    }

    /// Read all events for a V2 swap from the DB (for recovery).
    /// The events read in any form they were stored in (CRD ch.52 §52.10A item 7.3).
    pub fn read_swap_v2_events<E: DeserializeOwned>(ctx: &MmArc, uuid: &Uuid) -> Result<Vec<E>, String> {
        let stored = read_events_row(ctx, uuid)?;
        let fee_coins = FeeCoins::from_conf(ctx, &stored.maker_coin, &stored.taker_coin);
        events_from_json(&stored.events_json, &fee_coins)
            .map_err(|e| format!("Failed to deserialize events for {}: {}", id_for_log(uuid), e))
    }

    /// Read the swap_type for a given UUID (for dispatch during RPC).
    pub fn get_swap_type(ctx: &MmArc, uuid: &Uuid) -> Result<u8, String> {
        let conn = ctx.sqlite_connection();
        let uuid_str = uuid.to_string();
        let swap_type: i64 = conn
            .query_row(
                "SELECT swap_type FROM my_swaps WHERE uuid = ?1",
                params![uuid_str],
                |row| row.get(0),
            )
            .map_err(|e| format!("Failed to read swap_type for {}: {}", uuid, e))?;
        Ok(swap_type as u8)
    }
}

// V2 Swap Storage — WASM (IndexedDB) -----------------------------------------

cfg_wasm32! {
    use async_trait::async_trait;
    use serde_json;
    use super::{MAKER_SWAP_V2_TYPE, TAKER_SWAP_V2_TYPE};

    /// IndexedDB-backed storage for V2 maker swaps.
    pub struct MakerSwapStorage {
        ctx: MmArc,
    }

    impl MakerSwapStorage {
        pub fn new(ctx: MmArc) -> Self { MakerSwapStorage { ctx } }
        pub fn get_ctx(&self) -> MmArc { self.ctx.clone() }
    }

    #[async_trait]
    impl StateMachineStorage for MakerSwapStorage {
        type MachineId = Uuid;
        type DbRepr = MakerSwapDbRepr;
        type Error = MmError<SwapStateMachineError>;

        async fn store_repr(&mut self, _id: Self::MachineId, _repr: Self::DbRepr) -> Result<(), Self::Error> {
            // TODO: WASM IndexedDB storage
            Ok(())
        }

        async fn get_repr(&self, _id: Self::MachineId) -> Result<Self::DbRepr, Self::Error> {
            MmError::err(SwapStateMachineError::Storage("WASM get_repr not yet implemented".into()))
        }

        async fn has_record_for(&mut self, _id: &Self::MachineId) -> Result<bool, Self::Error> {
            Ok(false)
        }

        async fn store_event(&mut self, _id: Self::MachineId, _event: MakerSwapEvent) -> Result<(), Self::Error> {
            Ok(())
        }

        async fn get_unfinished(&self) -> Result<Vec<Self::MachineId>, Self::Error> {
            Ok(vec![])
        }

        async fn mark_finished(&mut self, _id: Self::MachineId) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    /// IndexedDB-backed storage for V2 taker swaps.
    pub struct TakerSwapStorage {
        ctx: MmArc,
    }

    impl TakerSwapStorage {
        pub fn new(ctx: MmArc) -> Self { TakerSwapStorage { ctx } }
        pub fn get_ctx(&self) -> MmArc { self.ctx.clone() }
    }

    #[async_trait]
    impl StateMachineStorage for TakerSwapStorage {
        type MachineId = Uuid;
        type DbRepr = TakerSwapDbRepr;
        type Error = MmError<SwapStateMachineError>;

        async fn store_repr(&mut self, _id: Self::MachineId, _repr: Self::DbRepr) -> Result<(), Self::Error> {
            Ok(())
        }

        async fn get_repr(&self, _id: Self::MachineId) -> Result<Self::DbRepr, Self::Error> {
            MmError::err(SwapStateMachineError::Storage("WASM get_repr not yet implemented".into()))
        }

        async fn has_record_for(&mut self, _id: &Self::MachineId) -> Result<bool, Self::Error> {
            Ok(false)
        }

        async fn store_event(&mut self, _id: Self::MachineId, _event: TakerSwapEvent) -> Result<(), Self::Error> {
            Ok(())
        }

        async fn get_unfinished(&self) -> Result<Vec<Self::MachineId>, Self::Error> {
            Ok(vec![])
        }

        async fn mark_finished(&mut self, _id: Self::MachineId) -> Result<(), Self::Error> {
            Ok(())
        }
    }
}

// V2 Swap Kickstart / Recovery -----------------------------------------------

/// Trait for extracting coin tickers from a swap DB repr so the kickstart
/// logic can wait for the required coins to activate.
pub(super) trait GetSwapCoins {
    fn maker_coin(&self) -> &str;
    fn taker_coin(&self) -> &str;
}

impl GetSwapCoins for MakerSwapDbRepr {
    fn maker_coin(&self) -> &str { &self.maker_coin }
    fn taker_coin(&self) -> &str { &self.taker_coin }
}

impl GetSwapCoins for TakerSwapDbRepr {
    fn maker_coin(&self) -> &str { &self.maker_coin }
    fn taker_coin(&self) -> &str { &self.taker_coin }
}

/// Waits until both maker and taker coins are activated, then returns them.
/// Returns `None` if an unrecoverable error occurs on coin lookup.
pub(super) async fn swap_kickstart_coins<T: GetSwapCoins>(
    ctx: &MmArc,
    swap_repr: &T,
    uuid: &Uuid,
) -> Option<(MmCoinEnum, MmCoinEnum)> {
    let taker_coin_ticker = swap_repr.taker_coin();
    let taker_coin = loop {
        match lp_coinfind(ctx, taker_coin_ticker).await {
            Ok(Some(c)) => break c,
            Ok(None) => {
                info!(
                    "Can't kickstart the swap {} until the coin {} is activated",
                    id_for_log(uuid),
                    taker_coin_ticker,
                );
                Timer::sleep(5.).await;
            },
            Err(e) => {
                error!(
                    "Error {} on {} find attempt for swap {}",
                    e,
                    taker_coin_ticker,
                    id_for_log(uuid)
                );
                return None;
            },
        };
    };

    let maker_coin_ticker = swap_repr.maker_coin();
    let maker_coin = loop {
        match lp_coinfind(ctx, maker_coin_ticker).await {
            Ok(Some(c)) => break c,
            Ok(None) => {
                info!(
                    "Can't kickstart the swap {} until the coin {} is activated",
                    id_for_log(uuid),
                    maker_coin_ticker,
                );
                Timer::sleep(5.).await;
            },
            Err(e) => {
                error!(
                    "Error {} on {} find attempt for swap {}",
                    e,
                    maker_coin_ticker,
                    id_for_log(uuid)
                );
                return None;
            },
        };
    };

    Some((maker_coin, taker_coin))
}

/// Generic V2 swap kickstart: recreates the state machine from stored events
/// and resumes execution from the last persisted state.
pub(super) async fn swap_kickstart_handler<
    T: StorableStateMachine<RecreateCtx = SwapRecreateCtx<MakerCoin, TakerCoin>, Error = MmError<SwapStateMachineError>>,
    MakerCoin: MmCoin + MakerCoinSwapOpsV2,
    TakerCoin: MmCoin + TakerCoinSwapOpsV2,
>(
    swap_repr: <T::Storage as StateMachineStorage>::DbRepr,
    storage: T::Storage,
    uuid: <T::Storage as StateMachineStorage>::MachineId,
    maker_coin: MakerCoin,
    taker_coin: TakerCoin,
) where
    T::Storage: StateMachineStorage<MachineId = Uuid>,
    T::RecreateError: std::fmt::Display,
{
    let recreate_context = SwapRecreateCtx { maker_coin, taker_coin };

    let (mut state_machine, state) = match T::recreate_machine(uuid, storage, swap_repr, recreate_context).await {
        Ok((machine, from_state)) => (machine, from_state),
        Err(e) => {
            error!("Error {} on trying to recreate the swap {}", e, uuid);
            return;
        },
    };

    if let Err(e) = state_machine.kickstart(state).await {
        // The end of a run by the stop of the node is not an error of the swap.
        log_v2_run_end(&uuid, &e);
    }
}

fn latest_maker_payment_from_maker_events(events: &[MakerSwapEvent]) -> Option<&BytesJson> {
    events.iter().rev().find_map(|event| match event {
        MakerSwapEvent::MakerPaymentSentFundingSpendGenerated { maker_payment, .. }
        | MakerSwapEvent::MakerPaymentRefundRequired { maker_payment, .. }
        | MakerSwapEvent::MakerPaymentRefunded { maker_payment, .. }
        | MakerSwapEvent::TakerPaymentReceived { maker_payment, .. }
        | MakerSwapEvent::TakerPaymentReceivedPreimageSkipped { maker_payment, .. }
        | MakerSwapEvent::TakerPaymentSpent { maker_payment, .. } => Some(&maker_payment.tx_hex),
        MakerSwapEvent::Initialized { .. }
        | MakerSwapEvent::WaitingForTakerFunding { .. }
        | MakerSwapEvent::TakerFundingReceived { .. }
        | MakerSwapEvent::Aborted { .. }
        | MakerSwapEvent::Completed => None,
    })
}

fn latest_maker_payment_from_taker_events(events: &[TakerSwapEvent]) -> Option<&BytesJson> {
    events.iter().rev().find_map(|event| match event {
        TakerSwapEvent::MakerPaymentAndFundingSpendPreimgReceived { maker_payment, .. }
        | TakerSwapEvent::MakerPaymentConfirmed { maker_payment, .. }
        | TakerSwapEvent::TakerPaymentSent { maker_payment, .. }
        | TakerSwapEvent::TakerPaymentSentPreimageSendingSkipped { maker_payment, .. }
        | TakerSwapEvent::TakerPaymentSpent { maker_payment, .. } => Some(&maker_payment.tx_hex),
        TakerSwapEvent::Initialized { .. }
        | TakerSwapEvent::Negotiated { .. }
        | TakerSwapEvent::TakerFundingSent { .. }
        | TakerSwapEvent::TakerFundingRefundRequired { .. }
        | TakerSwapEvent::TakerPaymentRefundRequired { .. }
        | TakerSwapEvent::MakerPaymentSpent { .. }
        | TakerSwapEvent::TakerFundingRefunded { .. }
        | TakerSwapEvent::TakerPaymentRefunded { .. }
        | TakerSwapEvent::Aborted { .. }
        | TakerSwapEvent::Completed => None,
    })
}

fn nft_swap_version(version: u8) -> SwapVersion { SwapVersion { version } }

fn nft_v2_restart_decision_for_eth_maker(
    maker_coin: &coins::eth::EthCoin,
    swap_version: u8,
    maker_payment: Option<&BytesJson>,
) -> NftSwapV2RestartDecision {
    let Some(maker_payment) = maker_payment else {
        return select_nft_swap_v2_pre_maker_payment_restart();
    };

    let maker_payment_tx = match maker_coin.parse_tx(&maker_payment.0) {
        Ok(tx) => tx,
        Err(e) => {
            return NftSwapV2RestartDecision::Park(
                super::nft_maker_swap_v2::NftSwapV2RestartParkReason::MakerPaymentCalldataMalformed(format!("{:?}", e)),
            )
        },
    };

    let version = nft_swap_version(swap_version);
    let input = NftSwapV2PostMakerPaymentRestart {
        maker_version: version,
        taker_version: version,
        configured_nft_contract: maker_coin.nft_swap_v2_contract_addr().ok(),
        taker_asset: NftSwapV2TakerAsset::Fungible,
        token_standard: None,
        tx_to: Default::default(),
        calldata: &[],
        expected: None,
    };
    select_nft_swap_v2_post_maker_payment_restart_from_tx(input, &maker_payment_tx)
}

fn intercept_nft_v2_maker_restart(
    uuid: Uuid,
    role: &str,
    swap_version: u8,
    maker_coin: &MmCoinEnum,
    maker_payment: Option<&BytesJson>,
) -> bool {
    if swap_version != NFT_SWAP_V2_VERSION {
        return false;
    }

    let decision = match maker_coin {
        MmCoinEnum::EthCoin(maker_coin) => {
            nft_v2_restart_decision_for_eth_maker(maker_coin, swap_version, maker_payment)
        },
        _ => NftSwapV2RestartDecision::Park(
            super::nft_maker_swap_v2::NftSwapV2RestartParkReason::PreMakerPaymentNftIdentityUnavailable,
        ),
    };
    warn!(
        "NFT V2 {} swap {} restart is parked/refused before generic V2 restoration: {:?}",
        role,
        id_for_log(&uuid),
        decision
    );
    true
}

/// Kickstart a V2 maker swap: wait for coins, match variants, recreate + resume.
pub(super) async fn swap_kickstart_handler_for_maker(
    ctx: MmArc,
    swap_repr: MakerSwapDbRepr,
    storage: MakerSwapStorage,
    uuid: Uuid,
) {
    if let Some((maker_coin, taker_coin)) = swap_kickstart_coins(&ctx, &swap_repr, &uuid).await {
        // Every place a check entered for the swap, or the state machine takes, is released when this kick-start ends,
        // whatever the end.
        let _places_guard =
            hold_places_of_resumed_swap(&ctx, uuid, &maker_coin, &taker_coin).then(|| SwapPlacesGuard::new(&ctx, uuid));
        if intercept_nft_v2_maker_restart(
            uuid,
            "maker",
            swap_repr.swap_version,
            &maker_coin,
            latest_maker_payment_from_maker_events(&swap_repr.events),
        ) {
            return;
        }

        match (maker_coin, taker_coin) {
            (MmCoinEnum::EthCoin(m), MmCoinEnum::EthCoin(t)) => {
                swap_kickstart_handler::<MakerSwapStateMachine<_, _>, _, _>(swap_repr, storage, uuid, m, t).await
            },
            (MmCoinEnum::UtxoCoin(m), MmCoinEnum::UtxoCoin(t)) => {
                swap_kickstart_handler::<MakerSwapStateMachine<_, _>, _, _>(swap_repr, storage, uuid, m, t).await
            },
            (MmCoinEnum::UtxoCoin(m), MmCoinEnum::EthCoin(t)) => {
                swap_kickstart_handler::<MakerSwapStateMachine<_, _>, _, _>(swap_repr, storage, uuid, m, t).await
            },
            (MmCoinEnum::EthCoin(m), MmCoinEnum::UtxoCoin(t)) => {
                swap_kickstart_handler::<MakerSwapStateMachine<_, _>, _, _>(swap_repr, storage, uuid, m, t).await
            },
            _ => {
                warn!(
                    "V2 kickstart for maker swap {} not supported for this coin pair ({}/{})",
                    id_for_log(&uuid),
                    swap_repr.maker_coin,
                    swap_repr.taker_coin,
                );
            },
        }
    }
}

/// Kickstart a V2 taker swap: wait for coins, match variants, recreate + resume.
pub(super) async fn swap_kickstart_handler_for_taker(
    ctx: MmArc,
    swap_repr: TakerSwapDbRepr,
    storage: TakerSwapStorage,
    uuid: Uuid,
) {
    if let Some((maker_coin, taker_coin)) = swap_kickstart_coins(&ctx, &swap_repr, &uuid).await {
        // Every place a check entered for the swap, or the state machine takes, is released when this kick-start ends,
        // whatever the end.
        let _places_guard =
            hold_places_of_resumed_swap(&ctx, uuid, &maker_coin, &taker_coin).then(|| SwapPlacesGuard::new(&ctx, uuid));
        if intercept_nft_v2_maker_restart(
            uuid,
            "taker",
            swap_repr.swap_version,
            &maker_coin,
            latest_maker_payment_from_taker_events(&swap_repr.events),
        ) {
            return;
        }

        match (maker_coin, taker_coin) {
            (MmCoinEnum::EthCoin(m), MmCoinEnum::EthCoin(t)) => {
                swap_kickstart_handler::<TakerSwapStateMachine<_, _>, _, _>(swap_repr, storage, uuid, m, t).await
            },
            (MmCoinEnum::UtxoCoin(m), MmCoinEnum::UtxoCoin(t)) => {
                swap_kickstart_handler::<TakerSwapStateMachine<_, _>, _, _>(swap_repr, storage, uuid, m, t).await
            },
            (MmCoinEnum::UtxoCoin(m), MmCoinEnum::EthCoin(t)) => {
                swap_kickstart_handler::<TakerSwapStateMachine<_, _>, _, _>(swap_repr, storage, uuid, m, t).await
            },
            (MmCoinEnum::EthCoin(m), MmCoinEnum::UtxoCoin(t)) => {
                swap_kickstart_handler::<TakerSwapStateMachine<_, _>, _, _>(swap_repr, storage, uuid, m, t).await
            },
            _ => {
                warn!(
                    "V2 kickstart for taker swap {} not supported for this coin pair ({}/{})",
                    id_for_log(&uuid),
                    swap_repr.maker_coin,
                    swap_repr.taker_coin,
                );
            },
        }
    }
}

/// The two coins of a swap that the manual recovery needs, as activated now.
async fn recovery_coins<T: GetSwapCoins>(ctx: &MmArc, swap_repr: &T) -> Result<(MmCoinEnum, MmCoinEnum), String> {
    let mut coins = Vec::with_capacity(2);
    for ticker in [swap_repr.maker_coin(), swap_repr.taker_coin()] {
        match lp_coinfind(ctx, ticker).await {
            Ok(Some(coin)) => coins.push(coin),
            Ok(None) => return ERR!("Coin {} must be activated to recover the swap", ticker),
            Err(e) => return ERR!("{}", e),
        }
    }
    let taker_coin = coins.pop().ok_or("the taker coin is not found")?;
    let maker_coin = coins.pop().ok_or("the maker coin is not found")?;
    Ok((maker_coin, taker_coin))
}

/// The answer of `recover_funds_of_swap` for a swap whose recovery is already running, legacy or version two (CRD
/// ch.51 R104).
pub(super) const RECOVERY_IN_FLIGHT: &str = "A recovery of this swap is already running; wait for its answer";

static RECOVERIES_IN_FLIGHT: std::sync::Mutex<Vec<Uuid>> = std::sync::Mutex::new(Vec::new());

/// Holds the right to run the recovery of one swap: a second call for the same uuid gets an error answer at
/// once. The right is given back when the guard is dropped.
pub(super) struct RecoveryInFlight(Uuid);

impl RecoveryInFlight {
    pub(super) fn enter(uuid: Uuid) -> Result<RecoveryInFlight, String> {
        let mut running = RECOVERIES_IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
        if running.contains(&uuid) {
            return Err(RECOVERY_IN_FLIGHT.to_owned());
        }
        running.push(uuid);
        Ok(RecoveryInFlight(uuid))
    }

    /// Whether a recovery of `uuid` is running now (CRD ch.51 R105 item 7).
    pub(super) fn is_running(uuid: &Uuid) -> bool {
        RECOVERIES_IN_FLIGHT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(uuid)
    }
}

impl Drop for RecoveryInFlight {
    fn drop(&mut self) {
        let mut running = RECOVERIES_IN_FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
        running.retain(|u| *u != self.0);
    }
}

/// `recover_funds_of_swap` for a swap of version two (CRD ch.51 §51.6D, status note of 2026-11-24): a swap that
/// ended at the bound of its refund step runs that step once more with fresh reads, and a swap that ended at the
/// bound of a read outside a refund step runs the refund step that holds its funds once
/// (docs/plans/v2-recovery-of-capped-endings.md). A swap at the 30-day end of the care of its claim, and the taker's
/// Lost end, is recovered when the claimed coin is of the UTXO family (claim care by chain time, step A2); any other
/// ending gets the RPC's "not recoverable" answer. The
/// caller holds the [`RecoveryInFlight`] guard of the swap. A send that ends with an error is noted in `trace` for the
/// recovery record (CRD ch.51 R101).
pub(super) async fn recover_funds_of_swap_v2(
    ctx: &MmArc,
    uuid: Uuid,
    swap_type: u8,
    trace: &super::RecoveryStages,
) -> Result<super::RecoveredSwap, String> {
    use super::maker_swap_v2::recover_maker_swap_v2;
    use super::taker_swap_v2::recover_taker_swap_v2;
    // The claimed coin's family decides whether the end of a claim's care is recovered: the taker coin for the maker,
    // the maker coin for the taker. Version two with EVM is held out of release 0.7.0.
    use super::v2_claim_care::ClaimCareRecovery;

    if swap_type == super::MAKER_SWAP_V2_TYPE {
        let storage = MakerSwapStorage::new(ctx.clone());
        let repr = try_s!(storage.get_repr(uuid).await);
        let (maker_coin, taker_coin) = recovery_coins(ctx, &repr).await?;
        match (maker_coin, taker_coin) {
            (MmCoinEnum::EthCoin(m), MmCoinEnum::EthCoin(t)) => {
                recover_maker_swap_v2(uuid, repr, storage, m, t, ClaimCareRecovery::HeldOut, trace).await
            },
            (MmCoinEnum::UtxoCoin(m), MmCoinEnum::UtxoCoin(t)) => {
                recover_maker_swap_v2(uuid, repr, storage, m, t, ClaimCareRecovery::Recovered, trace).await
            },
            (MmCoinEnum::UtxoCoin(m), MmCoinEnum::EthCoin(t)) => {
                recover_maker_swap_v2(uuid, repr, storage, m, t, ClaimCareRecovery::HeldOut, trace).await
            },
            (MmCoinEnum::EthCoin(m), MmCoinEnum::UtxoCoin(t)) => {
                recover_maker_swap_v2(uuid, repr, storage, m, t, ClaimCareRecovery::Recovered, trace).await
            },
            _ => ERR!("{}", NOT_RECOVERABLE_V2),
        }
    } else if swap_type == super::TAKER_SWAP_V2_TYPE {
        let storage = TakerSwapStorage::new(ctx.clone());
        let repr = try_s!(storage.get_repr(uuid).await);
        let (maker_coin, taker_coin) = recovery_coins(ctx, &repr).await?;
        match (maker_coin, taker_coin) {
            (MmCoinEnum::EthCoin(m), MmCoinEnum::EthCoin(t)) => {
                recover_taker_swap_v2(uuid, repr, storage, m, t, ClaimCareRecovery::HeldOut, trace).await
            },
            (MmCoinEnum::UtxoCoin(m), MmCoinEnum::UtxoCoin(t)) => {
                recover_taker_swap_v2(uuid, repr, storage, m, t, ClaimCareRecovery::Recovered, trace).await
            },
            (MmCoinEnum::UtxoCoin(m), MmCoinEnum::EthCoin(t)) => {
                recover_taker_swap_v2(uuid, repr, storage, m, t, ClaimCareRecovery::Recovered, trace).await
            },
            (MmCoinEnum::EthCoin(m), MmCoinEnum::UtxoCoin(t)) => {
                recover_taker_swap_v2(uuid, repr, storage, m, t, ClaimCareRecovery::HeldOut, trace).await
            },
            _ => ERR!("{}", NOT_RECOVERABLE_V2),
        }
    } else {
        ERR!("{}", NOT_RECOVERABLE_V2)
    }
}

#[cfg(test)]
mod tests {
    use super::super::swap_v2_pb::*;
    use super::*;

    #[test]
    fn should_roundtrip_when_encoding_swap_v2_protobuf() {
        use prost::Message;

        let maker_neg = MakerNegotiation {
            started_at: 1234567890,
            payment_locktime: 9999,
            secret_hash: vec![1, 2, 3],
            maker_coin_htlc_pub: vec![4, 5, 6],
            taker_coin_htlc_pub: vec![7, 8, 9],
            maker_coin_swap_contract: None,
            taker_coin_swap_contract: None,
            taker_coin_address: "R9abc123".into(),
        };
        let swap_msg = SwapMessage {
            inner: Some(swap_message::Inner::MakerNegotiation(maker_neg)),
            swap_uuid: vec![0u8; 16],
        };
        let encoded = swap_msg.encode_to_vec();
        let decoded = SwapMessage::decode(encoded.as_slice()).unwrap();
        match decoded.inner {
            Some(swap_message::Inner::MakerNegotiation(n)) => {
                assert_eq!(n.started_at, 1234567890);
                assert_eq!(n.payment_locktime, 9999);
                assert_eq!(n.taker_coin_address, "R9abc123");
            },
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn should_preserve_reason_when_serializing_taker_abort() {
        use prost::Message;

        let taker_neg = TakerNegotiation {
            action: Some(taker_negotiation::Action::Abort(Abort {
                reason: "bad coin".into(),
            })),
        };
        let swap_msg = SwapMessage {
            inner: Some(swap_message::Inner::TakerNegotiation(taker_neg)),
            swap_uuid: vec![0u8; 16],
        };
        let encoded = swap_msg.encode_to_vec();
        let decoded = SwapMessage::decode(encoded.as_slice()).unwrap();
        match decoded.inner {
            Some(swap_message::Inner::TakerNegotiation(tn)) => match tn.action {
                Some(taker_negotiation::Action::Abort(abort)) => {
                    assert_eq!(abort.reason, "bad coin");
                },
                _ => panic!("Expected Abort"),
            },
            _ => panic!("Wrong variant"),
        }
    }

    #[test]
    fn should_roundtrip_when_serializing_stored_tx_preimage() {
        let stored = StoredTxPreimage {
            preimage: BytesJson::from(vec![0xAA, 0xBB]),
            signature: BytesJson::from(vec![0xCC, 0xDD]),
        };
        let json = serde_json::to_string(&stored).unwrap();
        let back: StoredTxPreimage = serde_json::from_str(&json).unwrap();
        assert_eq!(back.preimage.0, vec![0xAA, 0xBB]);
        assert_eq!(back.signature.0, vec![0xCC, 0xDD]);
    }

    #[test]
    fn should_format_message_when_displaying_abort_reason() {
        let reason = AbortReason::NegotiationTimeout;
        assert_eq!(format!("{}", reason), "Negotiation timed out");

        let reason = AbortReason::FailedToSendTx("insufficient funds".into());
        assert!(format!("{}", reason).contains("insufficient funds"));
    }

    /// ch.52 R58/R64: both fields are additive, so a log written before either
    /// existed — the JSON below has neither — must still deserialize, defaulting
    /// the headroom to zero (its pre-existing, always-correct-for-a-gap value)
    /// and the reservable-fee marker to absent (recovered from the raw fee
    /// amount by the caller, not by serde; see `recreate_machine`).
    #[test]
    fn old_persisted_initialized_event_without_the_new_fields_still_deserializes() {
        use common::mm_number::MmNumber;

        // Round-trip through JSON rather than a hand-written literal, so this
        // test does not depend on guessing the enum's wire tagging shape — only
        // on the two new fields genuinely being optional. Serialise a fully
        // populated event, delete the two fields a pre-fix log would never have
        // written, and confirm it still parses.
        let maker_event = MakerSwapEvent::Initialized {
            maker_coin_start_block: 100,
            taker_coin_start_block: 200,
            maker_payment_trade_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.001")),
            taker_payment_spend_trade_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.002")),
            taker_payment_spend_headroom: MmNumber::from("0.002"),
            maker_payment_trade_fee_reservable: Some(MmNumber::from("0.001")),
        };
        let mut maker_value = serde_json::to_value(&maker_event).unwrap();
        let maker_fields = maker_value.get_mut("event_data").expect("Initialized has event_data");
        maker_fields
            .as_object_mut()
            .unwrap()
            .remove("taker_payment_spend_headroom");
        maker_fields
            .as_object_mut()
            .unwrap()
            .remove("maker_payment_trade_fee_reservable");
        let event: MakerSwapEvent = serde_json::from_value(maker_value).unwrap();
        match event {
            MakerSwapEvent::Initialized {
                taker_payment_spend_headroom,
                maker_payment_trade_fee_reservable,
                ..
            } => {
                assert_eq!(taker_payment_spend_headroom, MmNumber::from(0));
                assert_eq!(maker_payment_trade_fee_reservable, None);
            },
            other => panic!("expected Initialized, got {other:?}"),
        }

        let taker_event = TakerSwapEvent::Initialized {
            maker_coin_start_block: 100,
            taker_coin_start_block: 200,
            taker_payment_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.001")),
            maker_payment_spend_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.002")),
            maker_payment_spend_headroom: MmNumber::from("0.002"),
            taker_payment_fee_reservable: Some(MmNumber::from("0.001")),
            taker_premium: MmNumber::from(0),
        };
        let mut taker_value = serde_json::to_value(&taker_event).unwrap();
        let taker_fields = taker_value.get_mut("event_data").expect("Initialized has event_data");
        taker_fields
            .as_object_mut()
            .unwrap()
            .remove("maker_payment_spend_headroom");
        taker_fields
            .as_object_mut()
            .unwrap()
            .remove("taker_payment_fee_reservable");
        taker_fields.as_object_mut().unwrap().remove("taker_premium");
        let event: TakerSwapEvent = serde_json::from_value(taker_value).unwrap();
        match event {
            TakerSwapEvent::Initialized {
                maker_payment_spend_headroom,
                taker_payment_fee_reservable,
                taker_premium,
                ..
            } => {
                assert_eq!(maker_payment_spend_headroom, MmNumber::from(0));
                assert_eq!(taker_payment_fee_reservable, None);
                assert!(
                    taker_premium == MmNumber::from(0),
                    "a record without the premium reads zero"
                );
            },
            other => panic!("expected Initialized, got {other:?}"),
        }
    }

    #[test]
    fn t17_9_10_maker_kickstart_guard_extracts_latest_maker_payment() {
        let old_payment = StoredTx::with_fixed_hash(vec![0x01]);
        let latest_payment = StoredTx::with_fixed_hash(vec![0x02]);
        let events = vec![
            MakerSwapEvent::MakerPaymentRefunded {
                maker_payment: old_payment,
                maker_payment_refund: StoredTx::with_fixed_hash(vec![0xAA]),
                reason: AbortReason::InternalError("old".into()),
            },
            MakerSwapEvent::MakerPaymentRefunded {
                maker_payment: latest_payment.clone(),
                maker_payment_refund: StoredTx::with_fixed_hash(vec![0xBB]),
                reason: AbortReason::InternalError("latest".into()),
            },
        ];

        assert_eq!(
            latest_maker_payment_from_maker_events(&events),
            Some(&latest_payment.tx_hex)
        );
    }

    #[test]
    fn t17_9_10_taker_kickstart_guard_extracts_latest_maker_payment() {
        let old_payment = StoredTx::with_fixed_hash(vec![0x11]);
        let latest_payment = StoredTx::with_fixed_hash(vec![0x22]);
        let negotiation_data = StoredTakerNegotiationData {
            maker_secret_hash: BytesJson::from(vec![0x01; 32]),
            maker_coin_htlc_pub: BytesJson::from(vec![0x02; 33]),
            taker_coin_htlc_pub: BytesJson::from(vec![0x03; 33]),
            maker_coin_swap_contract: None,
            taker_coin_swap_contract: None,
            maker_payment_locktime: 1,
            taker_coin_address: "0x0".into(),
        };
        let events = vec![
            TakerSwapEvent::TakerPaymentSent {
                maker_coin_start_block: 1,
                taker_coin_start_block: 1,
                negotiation_data: negotiation_data.clone(),
                taker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
                maker_payment: old_payment,
            },
            TakerSwapEvent::TakerPaymentSent {
                maker_coin_start_block: 2,
                taker_coin_start_block: 2,
                negotiation_data,
                taker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
                maker_payment: latest_payment.clone(),
            },
        ];

        assert_eq!(
            latest_maker_payment_from_taker_events(&events),
            Some(&latest_payment.tx_hex)
        );
    }

    /// An error text as a node call may give it, with a part an operator keeps private.
    const NODE_ERROR: &str = "error sending request for url (https://node.example/v3/PRIVATE-KEY-MARKER)";
    const PRIVATE_MARKER: &str = "PRIVATE-KEY-MARKER";

    /// The error text of a confirmation read whose claim was mined but failed, as the coin marks it.
    fn mined_and_failed_error() -> String {
        format!(
            "{} (ETH receipt status failed)",
            coins::swap_evidence::mined_and_failed("ab12")
        )
    }

    /// A second recovery of the same swap is answered at once, and the right is given back when the first ends.
    #[test]
    fn a_second_recovery_of_the_same_swap_is_refused_at_once() {
        let uuid = Uuid::from_slice(&[1u8; 16]).expect("sixteen bytes");
        let first = RecoveryInFlight::enter(uuid).expect("the first recovery runs");
        assert_eq!(RecoveryInFlight::enter(uuid).err().as_deref(), Some(RECOVERY_IN_FLIGHT));
        let another_uuid = Uuid::from_slice(&[2u8; 16]).expect("sixteen bytes");
        let other = RecoveryInFlight::enter(another_uuid).expect("another swap is not held");
        drop(other);
        drop(first);
        drop(RecoveryInFlight::enter(uuid).expect("the right is given back"));
    }

    /// A UTXO coin never marks a confirmation error as a mined claim that failed; only the marker does.
    #[test]
    fn only_the_marker_tells_a_mined_claim_that_failed() {
        assert!(coins::swap_evidence::is_mined_and_failed(&mined_and_failed_error()));
        for other in [
            "not confirmed yet",
            NODE_ERROR,
            "Waited too long until 10 for transaction",
        ] {
            assert!(
                !coins::swap_evidence::is_mined_and_failed(other),
                "an unmarked error is not a failed claim"
            );
        }
    }

    // The reads before a refund (CRD ch.51 R31a, R82, §51.6G R100) -------------------------------------------

    /// The search answer as the coin gives it: "timed out" only after it asked its nodes (clock-first, as a coin
    /// whose reads can be undetermined must answer), and the marker while the nodes do not agree.
    fn scripted_search(answer: &str) -> Result<Option<(bool, &'static str)>, String> {
        let error = match answer {
            "timed out" => coins::FindPaymentSpendError::Timeout {
                wait_until: 10,
                now: 11,
            },
            _ => coins::FindPaymentSpendError::Transport(undetermined_error()),
        };
        spend_search_error(&MmError::new(error))
    }

    /// A determined "not spent" lets the refund go on, for the maker and for the taker.
    #[test]
    fn a_determined_not_spent_look_lets_the_refund_go_on() {
        for other_spend_refunds in [false, true] {
            assert_eq!(
                judge_look(scripted_search("timed out"), other_spend_refunds),
                Look::RefundGoesOn,
                "a determined not-spent refunds"
            );
        }
    }

    /// An undetermined look never refunds, for the maker and for the taker.
    #[test]
    fn an_undetermined_look_never_refunds() {
        for other_spend_refunds in [false, true] {
            assert!(
                matches!(
                    judge_look(scripted_search("undetermined"), other_spend_refunds),
                    Look::Unanswered(_)
                ),
                "an undetermined look does not refund"
            );
        }
    }

    /// A spend whose secret matches the swap's secret hash leads to the claim, never to the refund.
    #[test]
    fn a_spent_payment_leads_to_the_claim_not_the_refund() {
        for other_spend_refunds in [false, true] {
            assert_eq!(
                judge_look(Ok(Some((true, "spend"))), other_spend_refunds),
                Look::Claimed("spend"),
                "a proven spend leads to the claim"
            );
        }
    }

    /// The maker's look: a spend told to be the taker's refund lets the refund go on whatever the extraction says;
    /// a claim with the maker's own secret is its own claim; a claim whose secret cannot be extracted or does not
    /// match is no answer: the refund does not go on and the look waits.
    #[test]
    fn the_maker_look_refunds_after_a_taker_refund_and_waits_on_an_unreadable_claim() {
        let own = [7u8; 32];
        let no_secret = || Err::<[u8; 32], _>("no secret".to_owned());
        assert_eq!(
            judge_look(maker_look_found(true, no_secret(), &own, "spend"), true),
            Look::RefundGoesOn,
            "the taker's refund of the taker payment"
        );
        assert_eq!(
            judge_look(maker_look_found(false, Ok::<_, String>(own), &own, "spend"), true),
            Look::Claimed("spend"),
            "a claim with the maker's secret"
        );
        assert_eq!(
            judge_look(maker_look_found(false, no_secret(), &own, "spend"), true),
            Look::Unanswered(SPEND_SECRET_NOT_EXTRACTED.to_owned()),
            "a claim whose secret cannot be extracted, or a spend of an unknown kind"
        );
        assert_eq!(
            judge_look(maker_look_found(false, Ok::<_, String>([8u8; 32]), &own, "spend"), true),
            Look::Unanswered(SPEND_NOT_ACTED_ON.to_owned()),
            "a claim with another secret"
        );
    }

    /// A failed read of a spend search is no "not spent": the look stays unanswered, for both sides.
    #[test]
    fn a_failed_spend_read_leaves_the_look_unanswered() {
        let failed = MmError::new(coins::FindPaymentSpendError::Transport(undetermined_error()));
        for other_spend_refunds in [false, true] {
            assert!(matches!(
                judge_look::<&str>(spend_search_error(&failed), other_spend_refunds),
                Look::Unanswered(_)
            ));
        }
    }

    /// A spend without the secret is the taker's own refund for the maker (the refund goes on), and no answer
    /// the taker may act on.
    #[test]
    fn a_spend_without_the_secret_refunds_only_for_the_maker() {
        assert_eq!(judge_look(Ok(Some((false, "spend"))), true), Look::RefundGoesOn);
        assert_eq!(
            judge_look(Ok(Some((false, "spend"))), false),
            Look::Unanswered(SPEND_NOT_ACTED_ON.to_owned())
        );
    }

    /// A refund step whose reads give no answer waits; the count starts at the lock time, and the step ends
    /// at the bound of R100 item 9 and not before.
    #[test]
    fn a_refund_step_without_an_answer_waits_until_the_bound() {
        let mut wait = UndeterminedWait::new(10_000);
        assert_eq!(
            wait.after_unanswered(9_000),
            AfterRead::ReadAgain,
            "before the lock time"
        );
        assert_eq!(wait.after_unanswered(10_100), AfterRead::ReadAgain, "the count starts");
        assert_eq!(wait.after_unanswered(13_799), AfterRead::ReadAgain, "before the bound");
        assert_eq!(wait.after_unanswered(13_800), AfterRead::BoundPassed, "at the bound");
    }

    /// The abort of a refund step whose saved events lack the read's inputs says so, names the coin and keeps
    /// the reason variant of its state.
    #[test]
    fn the_abort_of_a_read_without_its_inputs_says_so() {
        let cases = [
            (CappedRead::MakerRefundLook, "maker payment"),
            (CappedRead::TakerRefundLook, "taker payment"),
            (CappedRead::FundingRefundSearch, "taker funding"),
        ];
        for (read, payment) in cases {
            let reason = history_lacks_inputs_reason(read, "RIN");
            let own_variant = match read {
                CappedRead::MakerRefundLook => matches!(reason, AbortReason::InternalError(_)),
                CappedRead::TakerRefundLook => matches!(reason, AbortReason::TakerPaymentRefundFailed(_)),
                _ => matches!(reason, AbortReason::TakerFundingRefundFailed(_)),
            };
            assert!(own_variant, "the state's own reason variant");
            let text = reason.to_string();
            assert!(text.contains("RIN"), "the coin is named");
            assert!(text.contains("saved events"), "the missing inputs are named");
            assert!(text.contains(payment), "what is not refunded is named");
        }
    }

    /// Before the funding locktime the funding is refunded with the taker's secret; from the locktime on by
    /// its timelock, after the refund gate.
    #[test]
    fn the_funding_refund_takes_the_timelock_branch_from_the_locktime_on() {
        assert_eq!(funding_refund_branch(9_999, 10_000), FundingRefundBranch::Secret);
        assert_eq!(funding_refund_branch(10_000, 10_000), FundingRefundBranch::Timelock);
        assert_eq!(funding_refund_branch(20_000, 10_000), FundingRefundBranch::Timelock);
    }

    // What the refund steps and the recovery read from the saved events -------------------------------------

    fn maker_negotiation() -> StoredMakerNegotiationData {
        StoredMakerNegotiationData {
            taker_secret_hash: BytesJson::from(vec![1; 20]),
            taker_coin_htlc_pub: BytesJson::from(vec![2; 33]),
            maker_coin_htlc_pub: BytesJson::from(vec![3; 33]),
            taker_coin_swap_contract: None,
            maker_coin_swap_contract: None,
            taker_payment_locktime: 1,
            taker_funding_locktime: 2,
            taker_coin_maker_address: None,
        }
    }

    fn taker_negotiation() -> StoredTakerNegotiationData {
        StoredTakerNegotiationData {
            maker_secret_hash: BytesJson::from(vec![1; 20]),
            maker_coin_htlc_pub: BytesJson::from(vec![2; 33]),
            taker_coin_htlc_pub: BytesJson::from(vec![3; 33]),
            maker_coin_swap_contract: None,
            taker_coin_swap_contract: None,
            maker_payment_locktime: 1,
            taker_coin_address: "0x0".into(),
        }
    }

    fn maker_refund_required() -> MakerSwapEvent {
        MakerSwapEvent::MakerPaymentRefundRequired {
            maker_coin_start_block: 1,
            taker_coin_start_block: 2,
            negotiation_data: maker_negotiation(),
            maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
            reason: AbortReason::MakerDidNotSpendInTime("late".into()),
        }
    }

    /// The maker's look reads the taker payment of its claim step; a swap that never reached it needs no look,
    /// and saved events with neither leave the look without its inputs.
    #[test]
    fn the_maker_reads_its_claim_step_from_the_saved_events() {
        use super::super::maker_swap_v2::{claim_step_from_history, ClaimStep};

        let paid = MakerSwapEvent::MakerPaymentSentFundingSpendGenerated {
            maker_coin_start_block: 1,
            taker_coin_start_block: 2,
            negotiation_data: maker_negotiation(),
            maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
            taker_funding: StoredTx::with_fixed_hash(vec![0xBB]),
            funding_spend_preimage: StoredTxPreimage {
                preimage: BytesJson::from(vec![0xCC]),
                signature: BytesJson::from(vec![0xDD]),
            },
            taker_funding_premium: None,
        };
        let received = MakerSwapEvent::TakerPaymentReceived {
            maker_coin_start_block: 1,
            taker_coin_start_block: 2,
            negotiation_data: maker_negotiation(),
            maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
            taker_payment: StoredTx::with_fixed_hash(vec![0xEE]),
        };
        let reached = vec![paid.clone(), received, maker_refund_required()];
        assert_eq!(claim_step_from_history(&reached), ClaimStep::Reached {
            taker_payment: StoredTx::with_fixed_hash(vec![0xEE])
        });
        assert_eq!(
            claim_step_from_history(&[paid, maker_refund_required()]),
            ClaimStep::NotReached
        );
        assert_eq!(claim_step_from_history(&[maker_refund_required()]), ClaimStep::Unknown);
    }

    /// The taker's look reads the maker payment and the start blocks from the latest event that holds them.
    #[test]
    fn the_taker_reads_the_claim_inputs_from_the_saved_events() {
        use super::super::taker_swap_v2::{claim_inputs_from_history, ClaimInputs};

        let sent = TakerSwapEvent::TakerPaymentSent {
            maker_coin_start_block: 7,
            taker_coin_start_block: 8,
            negotiation_data: taker_negotiation(),
            taker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
            maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
        };
        let refund = TakerSwapEvent::TakerPaymentRefundRequired {
            taker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
            negotiation_data: taker_negotiation(),
            reason: AbortReason::MakerDidNotSpendInTime("late".into()),
        };
        assert_eq!(
            claim_inputs_from_history(&[sent, refund.clone()]),
            Some(ClaimInputs {
                maker_coin_start_block: 7,
                taker_coin_start_block: 8,
                maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
            })
        );
        assert_eq!(claim_inputs_from_history(&[refund]), None, "no event holds the inputs");
    }

    /// The recovery accepts a maker swap that ended at the bound of its refund step, and no other ending.
    #[test]
    fn the_recovery_accepts_only_a_maker_swap_that_ended_at_its_refund_bound() {
        use super::super::maker_swap_v2::recoverable_maker_refund;
        use coins::eth::EthCoin;

        let bound = MakerSwapEvent::Aborted {
            reason: undetermined_cap_reason(CappedRead::MakerRefundLook, "RIN", &undetermined_error()),
        };
        let ended_at_bound = vec![maker_refund_required(), bound.clone()];
        assert!(recoverable_maker_refund::<EthCoin, EthCoin>(&ended_at_bound).is_some());

        let other_endings = [
            vec![maker_refund_required(), MakerSwapEvent::Completed],
            vec![bound.clone()],
            vec![maker_refund_required(), MakerSwapEvent::Aborted {
                reason: AbortReason::TakerPaymentRefundFailed("not the maker's".into()),
            }],
            vec![maker_refund_required(), MakerSwapEvent::MakerPaymentRefunded {
                maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
                maker_payment_refund: StoredTx::with_fixed_hash(vec![0xAB]),
                reason: AbortReason::MakerDidNotSpendInTime("late".into()),
            }],
        ];
        for events in other_endings {
            assert!(
                recoverable_maker_refund::<EthCoin, EthCoin>(&events).is_none(),
                "another ending is not recovered"
            );
        }
    }

    /// The recovery accepts a taker swap that ended at the bound of either refund step, and no other ending.
    #[test]
    fn the_recovery_accepts_only_a_taker_swap_that_ended_at_a_refund_bound() {
        use super::super::taker_swap_v2::{recoverable_taker_refund, RecoverableTakerRefund};
        use coins::eth::EthCoin;

        let payment_refund = TakerSwapEvent::TakerPaymentRefundRequired {
            taker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
            negotiation_data: taker_negotiation(),
            reason: AbortReason::MakerDidNotSpendInTime("late".into()),
        };
        let funding_refund = TakerSwapEvent::TakerFundingRefundRequired {
            maker_coin_start_block: 1,
            taker_coin_start_block: 2,
            negotiation_data: taker_negotiation(),
            taker_funding: StoredTx::with_fixed_hash(vec![0xCC]),
            reason: AbortReason::MakerDidNotSpendInTime("late".into()),
        };
        let payment_bound = TakerSwapEvent::Aborted {
            reason: undetermined_cap_reason(CappedRead::TakerRefundLook, "RIN", &undetermined_error()),
        };
        let funding_bound = TakerSwapEvent::Aborted {
            reason: undetermined_cap_reason(CappedRead::FundingRefundSearch, "RIN", &undetermined_error()),
        };
        assert!(matches!(
            recoverable_taker_refund::<EthCoin, EthCoin>(&[payment_refund.clone(), payment_bound.clone()]),
            Some(RecoverableTakerRefund::Payment(_))
        ));
        assert!(matches!(
            recoverable_taker_refund::<EthCoin, EthCoin>(&[funding_refund.clone(), funding_bound.clone()]),
            Some(RecoverableTakerRefund::Funding(_))
        ));
        let other_endings = [
            vec![payment_refund.clone(), funding_bound],
            vec![funding_refund, payment_bound],
            vec![payment_refund, TakerSwapEvent::Completed],
        ];
        for events in other_endings {
            assert!(
                recoverable_taker_refund::<EthCoin, EthCoin>(&events).is_none(),
                "another ending is not recovered"
            );
        }
    }

    /// Claim care by chain time, step A2: the recovery takes the maker's 30-day end after `TakerPaymentSpent`, told by
    /// the shared text of that end, and no other text after it.
    #[test]
    fn the_recovery_takes_the_maker_claim_care_end_by_its_text() {
        use super::super::maker_swap_v2::{maker_claim_care_limit_state, recoverable_maker_refund};
        use coins::eth::EthCoin;

        let spent = MakerSwapEvent::TakerPaymentSpent {
            maker_coin_start_block: 1,
            taker_coin_start_block: 2,
            maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
            taker_payment: StoredTx::with_fixed_hash(vec![0xEE]),
            taker_payment_spend: StoredTx::with_fixed_hash(vec![0xEF]),
            negotiation_data: maker_negotiation(),
        };
        let at_limit = MakerSwapEvent::Aborted {
            reason: maker_own_claim_not_confirmed_reason(&own_claim_name("RIN", Ok("ef".to_owned()))),
        };
        let state = maker_claim_care_limit_state::<EthCoin, EthCoin>(&[spent.clone(), at_limit.clone()])
            .expect("the 30-day end is recovered");
        assert_eq!(state.taker_payment_spend, StoredTx::with_fixed_hash(vec![0xEF]));
        assert_eq!(state.maker_payment, StoredTx::with_fixed_hash(vec![0xAA]));
        assert!(recoverable_maker_refund::<EthCoin, EthCoin>(&[spent.clone(), at_limit.clone()]).is_none());

        let other_texts = [
            format!("{OWN_CLAIM_NOT_CONFIRMED_PHRASE}RIN claim tx hash ef"),
            "Own claim of the taker payment was not sent".to_owned(),
            OWN_CLAIM_CARE_LIMIT_TEXT.to_owned(),
        ];
        for text in other_texts {
            let events = [spent.clone(), MakerSwapEvent::Aborted {
                reason: AbortReason::InternalError(text.clone()),
            }];
            assert!(
                maker_claim_care_limit_state::<EthCoin, EthCoin>(&events).is_none(),
                "{text}"
            );
        }
        assert!(maker_claim_care_limit_state::<EthCoin, EthCoin>(std::slice::from_ref(&at_limit)).is_none());
        assert!(maker_claim_care_limit_state::<EthCoin, EthCoin>(&[maker_refund_required(), at_limit]).is_none());
        assert!(maker_claim_care_limit_state::<EthCoin, EthCoin>(&[spent, MakerSwapEvent::Completed]).is_none());
    }

    /// Claim care by chain time, step A2: the recovery takes the taker's 30-day end and its Lost end after
    /// `MakerPaymentSpent`, each told by its shared text, and no other text after it.
    #[test]
    fn the_recovery_takes_the_taker_claim_care_ends_by_their_texts() {
        use super::super::taker_swap_v2::{taker_claim_care_end, TakerClaimCareEnd};
        use super::super::v2_claim_care::{taker_care_next, TakerCareNext, V2ClaimCareEnd};
        use coins::eth::EthCoin;

        let spent = TakerSwapEvent::MakerPaymentSpent {
            maker_coin_start_block: 7,
            taker_coin_start_block: 8,
            maker_payment_spend: StoredTx::with_fixed_hash(vec![0xAB]),
            negotiation_data: taker_negotiation(),
            taker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
            maker_payment: Some(StoredTx::with_fixed_hash(vec![0xAA])),
            taker_payment_spend: Some(StoredTx::with_fixed_hash(vec![0xBC])),
        };
        let aborted = |reason| TakerSwapEvent::Aborted { reason };
        let at_limit = aborted(taker_own_claim_not_confirmed_reason(&own_claim_name(
            "RIN",
            Ok("ab".to_owned()),
        )));
        let lost = match taker_care_next(
            V2ClaimCareEnd::Lost {
                claim: BytesJson::from(vec![0xAB]),
                refund: "ac".to_owned(),
            },
            "RIN",
            |_| Ok("ab".to_owned()),
        ) {
            TakerCareNext::Aborted(reason) => aborted(reason),
            TakerCareNext::Completed => panic!("the Lost end aborts"),
        };
        match taker_claim_care_end::<EthCoin, EthCoin>(&[spent.clone(), at_limit]) {
            Some(TakerClaimCareEnd::AtLimit(state)) => {
                assert_eq!(state.maker_payment_spend, StoredTx::with_fixed_hash(vec![0xAB]));
                assert_eq!(state.maker_payment, Some(StoredTx::with_fixed_hash(vec![0xAA])));
            },
            _ => panic!("the 30-day end is recovered"),
        }
        assert!(matches!(
            taker_claim_care_end::<EthCoin, EthCoin>(&[spent.clone(), lost.clone()]),
            Some(TakerClaimCareEnd::Lost)
        ));
        let other_texts = [
            format!("{OWN_CLAIM_NOT_CONFIRMED_PHRASE}RIN claim tx hash ab"),
            "Maker payment spend was not confirmed in time".to_owned(),
        ];
        for text in other_texts {
            let events = [
                spent.clone(),
                aborted(AbortReason::MakerPaymentSpendNotConfirmedInTime(text.clone())),
            ];
            assert!(taker_claim_care_end::<EthCoin, EthCoin>(&events).is_none(), "{text}");
        }
        // The same texts under another variant, or after another event, are not these ends.
        let limit_text = own_claim_not_confirmed_text("RIN claim tx hash ab");
        let events = [spent.clone(), aborted(AbortReason::InternalError(limit_text))];
        assert!(taker_claim_care_end::<EthCoin, EthCoin>(&events).is_none());
        assert!(taker_claim_care_end::<EthCoin, EthCoin>(&[lost]).is_none());
        assert!(taker_claim_care_end::<EthCoin, EthCoin>(&[spent, TakerSwapEvent::Completed]).is_none());
    }

    /// Claim care by chain time, step A2: the end of a claim's care is recovered only when the claimed coin is of the
    /// UTXO family, the taker coin for the maker and the maker coin for the taker; version two with EVM keeps the
    /// "not recoverable" answer.
    #[test]
    fn the_claim_care_end_is_recovered_only_on_a_utxo_claimed_coin() {
        let source = include_str!("swap_v2_common.rs");
        let start = source.find("pub(super) async fn recover_funds_of_swap_v2(").unwrap();
        let body = &source[start..start + source[start..].find("\n}\n").unwrap()];
        for (maker, taker) in [
            ("EthCoin", "EthCoin"),
            ("UtxoCoin", "UtxoCoin"),
            ("UtxoCoin", "EthCoin"),
            ("EthCoin", "UtxoCoin"),
        ] {
            let arm = format!("(MmCoinEnum::{maker}(m), MmCoinEnum::{taker}(t)) => {{");
            let care = |utxo: bool| match utxo {
                true => "ClaimCareRecovery::Recovered",
                false => "ClaimCareRecovery::HeldOut",
            };
            let maker_call = format!(
                "recover_maker_swap_v2(uuid, repr, storage, m, t, {}, trace)",
                care(taker == "UtxoCoin")
            );
            let taker_call = format!(
                "recover_taker_swap_v2(uuid, repr, storage, m, t, {}, trace)",
                care(maker == "UtxoCoin")
            );
            for call in [maker_call, taker_call] {
                assert!(body.contains(&format!("{arm}\n                {call}.await")), "{call}");
            }
        }
    }

    // Endings at the bound of a read outside a refund step (docs/plans/v2-recovery-of-capped-endings.md) ------

    /// Every reason variant that carries a text, one of each, for the endings a gate must refuse.
    fn reasons_with_a_text() -> Vec<AbortReason> {
        let text = || "another cause".to_owned();
        vec![
            AbortReason::NegotiationFailed(text()),
            AbortReason::FailedToSendTx(text()),
            AbortReason::FailedToValidateTx(text()),
            AbortReason::ConfirmationTimeout(text()),
            AbortReason::FundingSpendError(text()),
            AbortReason::TakerAborted(text()),
            AbortReason::MakerAborted(text()),
            AbortReason::InternalError(text()),
            AbortReason::FailedToSendPayment(text()),
            AbortReason::DidNotReceiveMakerPayment(text()),
            AbortReason::FailedToParseMakerPayment(text()),
            AbortReason::FailedToParseFundingSpendPreimg(text()),
            AbortReason::FailedToParseFundingSpendSig(text()),
            AbortReason::MakerPaymentValidationFailed(text()),
            AbortReason::FundingSpendPreimageValidationFailed(text()),
            AbortReason::MakerPaymentNotConfirmedInTime(text()),
            AbortReason::FailedToGenerateSpendPreimage(text()),
            AbortReason::MakerDidNotSpendInTime(text()),
            AbortReason::CouldNotExtractSecret(text()),
            AbortReason::FailedToSpendMakerPayment(text()),
            AbortReason::MakerPaymentSpendNotConfirmedInTime(text()),
            AbortReason::TakerFundingRefundFailed(text()),
            AbortReason::TakerPaymentRefundFailed(text()),
        ]
    }

    /// The reasons of [`reasons_with_a_text`] whose variant is not the one of `accepted`.
    fn other_reasons_than(accepted: &AbortReason) -> Vec<AbortReason> {
        reasons_with_a_text()
            .into_iter()
            .filter(|reason| std::mem::discriminant(reason) != std::mem::discriminant(accepted))
            .collect()
    }

    fn funding_spend_preimage() -> StoredTxPreimage {
        StoredTxPreimage {
            preimage: BytesJson::from(vec![0xCC]),
            signature: BytesJson::from(vec![0xDD]),
        }
    }

    /// The taker's states that search for the maker's claim of the taker payment.
    fn taker_payment_sent_states() -> [TakerSwapEvent; 2] {
        [
            TakerSwapEvent::TakerPaymentSent {
                maker_coin_start_block: 7,
                taker_coin_start_block: 8,
                negotiation_data: taker_negotiation(),
                taker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
                maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
            },
            TakerSwapEvent::TakerPaymentSentPreimageSendingSkipped {
                maker_coin_start_block: 7,
                taker_coin_start_block: 8,
                negotiation_data: taker_negotiation(),
                taker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
                maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
            },
        ]
    }

    /// The taker's state that reads the confirmation of the maker payment.
    fn maker_payment_received() -> TakerSwapEvent {
        TakerSwapEvent::MakerPaymentAndFundingSpendPreimgReceived {
            maker_coin_start_block: 7,
            taker_coin_start_block: 8,
            negotiation_data: taker_negotiation(),
            taker_funding: StoredTx::with_fixed_hash(vec![0xCC]),
            funding_spend_preimage: funding_spend_preimage(),
            maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
        }
    }

    /// The maker's state that searches for the spend of the taker funding.
    fn maker_payment_sent() -> MakerSwapEvent {
        MakerSwapEvent::MakerPaymentSentFundingSpendGenerated {
            maker_coin_start_block: 1,
            taker_coin_start_block: 2,
            negotiation_data: maker_negotiation(),
            maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
            taker_funding: StoredTx::with_fixed_hash(vec![0xCC]),
            funding_spend_preimage: funding_spend_preimage(),
            taker_funding_premium: None,
        }
    }

    /// The maker's states that read the confirmation of the taker payment.
    fn taker_payment_received_states() -> [MakerSwapEvent; 2] {
        [
            MakerSwapEvent::TakerPaymentReceived {
                maker_coin_start_block: 1,
                taker_coin_start_block: 2,
                negotiation_data: maker_negotiation(),
                maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
                taker_payment: StoredTx::with_fixed_hash(vec![0xEE]),
            },
            MakerSwapEvent::TakerPaymentReceivedPreimageSkipped {
                maker_coin_start_block: 1,
                taker_coin_start_block: 2,
                negotiation_data: maker_negotiation(),
                maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
                taker_payment: StoredTx::with_fixed_hash(vec![0xEE]),
            },
        ]
    }

    fn taker_aborted_at_bound(read: CappedRead, ticker: &str) -> TakerSwapEvent {
        TakerSwapEvent::Aborted {
            reason: undetermined_cap_reason(read, ticker, &undetermined_error()),
        }
    }

    fn maker_aborted_at_bound(read: CappedRead, ticker: &str) -> MakerSwapEvent {
        MakerSwapEvent::Aborted {
            reason: undetermined_cap_reason(read, ticker, &undetermined_error()),
        }
    }

    /// The recovery accepts a taker swap whose search for the maker's claim of the taker payment ended at its bound,
    /// in both states that search, and builds the refund of the taker payment from the saved events; it accepts a
    /// taker swap whose read of the maker payment's confirmation ended at its bound and builds the refund of the taker
    /// funding. The same state followed by `Aborted` with any other reason variant is refused, and so is the
    /// accepted variant after another state.
    #[test]
    fn the_recovery_accepts_a_taker_swap_that_ended_at_the_bound_of_a_read_outside_its_refund_steps() {
        use super::super::taker_swap_v2::{recoverable_taker_refund, RecoverableTakerRefund};
        use coins::eth::EthCoin;

        let search_bound = taker_aborted_at_bound(CappedRead::TakerPaymentSpendSearch, "RIN");
        for sent in taker_payment_sent_states() {
            match recoverable_taker_refund::<EthCoin, EthCoin>(&[sent.clone(), search_bound.clone()]) {
                Some(RecoverableTakerRefund::Payment(step)) => {
                    assert_eq!(step.taker_payment, StoredTx::with_fixed_hash(vec![0xBB]));
                    assert_eq!(
                        step.negotiation_data.maker_secret_hash,
                        taker_negotiation().maker_secret_hash
                    );
                    assert!(matches!(step.reason, AbortReason::MakerDidNotSpendInTime(_)));
                },
                _ => panic!("the ending of the search for the claim is not the refund of the taker payment"),
            }
            let TakerSwapEvent::Aborted { reason } = &search_bound else {
                unreachable!()
            };
            for other in other_reasons_than(reason) {
                let events = [sent.clone(), TakerSwapEvent::Aborted { reason: other.clone() }];
                assert!(
                    recoverable_taker_refund::<EthCoin, EthCoin>(&events).is_none(),
                    "{other:?} after the search is recovered"
                );
            }
        }

        let confirmation_bound = taker_aborted_at_bound(CappedRead::MakerPaymentConfirmation, "MARTY");
        match recoverable_taker_refund::<EthCoin, EthCoin>(&[maker_payment_received(), confirmation_bound.clone()]) {
            Some(RecoverableTakerRefund::Funding(step)) => {
                assert_eq!(step.taker_funding, StoredTx::with_fixed_hash(vec![0xCC]));
                assert_eq!((step.maker_coin_start_block, step.taker_coin_start_block), (7, 8));
                assert!(matches!(step.reason, AbortReason::MakerPaymentNotConfirmedInTime(_)));
            },
            _ => panic!("the ending of the confirmation read is not the refund of the taker funding"),
        }
        let TakerSwapEvent::Aborted { reason } = &confirmation_bound else {
            unreachable!()
        };
        for other in other_reasons_than(reason) {
            let events = [maker_payment_received(), TakerSwapEvent::Aborted {
                reason: other.clone(),
            }];
            assert!(
                recoverable_taker_refund::<EthCoin, EthCoin>(&events).is_none(),
                "{other:?} after the confirmation read is recovered"
            );
        }

        // The accepted variant after another state, and `Aborted` alone, are refused.
        let [sent, _] = taker_payment_sent_states();
        let confirmed = TakerSwapEvent::MakerPaymentConfirmed {
            maker_coin_start_block: 7,
            taker_coin_start_block: 8,
            negotiation_data: taker_negotiation(),
            taker_funding: StoredTx::with_fixed_hash(vec![0xCC]),
            funding_spend_preimage: funding_spend_preimage(),
            maker_payment: StoredTx::with_fixed_hash(vec![0xAA]),
        };
        // A refused swap gets the RPC's "not recoverable" answer, which names both kinds of recovered endings.
        assert_eq!(
            NOT_RECOVERABLE_V2,
            "Swap is not recoverable: only a swap that ended at the deadline of its refund step, or at the deadline of \
             a chain read with its own funds on chain, is recovered"
        );
        let refused = [
            vec![maker_payment_received(), search_bound.clone()],
            vec![confirmed.clone(), search_bound.clone()],
            vec![confirmed, confirmation_bound.clone()],
            vec![sent, confirmation_bound.clone()],
            vec![search_bound],
            vec![confirmation_bound],
        ];
        for events in refused {
            assert!(
                recoverable_taker_refund::<EthCoin, EthCoin>(&events).is_none(),
                "another ending is recovered"
            );
        }
    }

    /// The recovery accepts a maker swap whose search for the spend of the taker funding ended at its bound, and one
    /// whose read of the taker payment's confirmation ended at its bound in both states that read it; it builds the
    /// refund of the maker payment from the saved events. The same state followed by `Aborted` with any other reason
    /// variant is refused, and so is the accepted variant after another state.
    #[test]
    fn the_recovery_accepts_a_maker_swap_that_ended_at_the_bound_of_a_read_outside_its_refund_step() {
        use super::super::maker_swap_v2::recoverable_maker_refund;
        use coins::eth::EthCoin;

        let search_bound = maker_aborted_at_bound(CappedRead::FundingSpendSearch, "MARTY");
        let confirmation_bound = maker_aborted_at_bound(CappedRead::TakerPaymentConfirmation, "MARTY");
        let [received, received_skipped] = taker_payment_received_states();
        let accepted = [
            (maker_payment_sent(), search_bound.clone()),
            (received.clone(), confirmation_bound.clone()),
            (received_skipped, confirmation_bound.clone()),
        ];
        for (state, bound) in accepted {
            let step = recoverable_maker_refund::<EthCoin, EthCoin>(&[state.clone(), bound.clone()])
                .expect("the ending at the bound is not the refund of the maker payment");
            assert_eq!(step.maker_payment, StoredTx::with_fixed_hash(vec![0xAA]));
            assert_eq!((step.maker_coin_start_block, step.taker_coin_start_block), (1, 2));
            assert_eq!(
                step.negotiation_data.taker_secret_hash,
                maker_negotiation().taker_secret_hash
            );
            let MakerSwapEvent::Aborted { reason } = &bound else {
                unreachable!()
            };
            assert_eq!(std::mem::discriminant(&step.reason), std::mem::discriminant(reason));
            for other in other_reasons_than(reason) {
                let events = [state.clone(), MakerSwapEvent::Aborted { reason: other.clone() }];
                assert!(
                    recoverable_maker_refund::<EthCoin, EthCoin>(&events).is_none(),
                    "{other:?} after the read is recovered"
                );
            }
        }

        // The accepted variant after another state, and `Aborted` alone, are refused.
        let funding_received = MakerSwapEvent::TakerFundingReceived {
            maker_coin_start_block: 1,
            taker_coin_start_block: 2,
            negotiation_data: maker_negotiation(),
            taker_funding: StoredTx::with_fixed_hash(vec![0xCC]),
            maker_payment_trade_fee: StoredTradeFee::of_coin("RIN", common::mm_number::MmNumber::from("0.001")),
            taker_funding_arrived_at: None,
        };
        let refused = [
            vec![maker_payment_sent(), confirmation_bound.clone()],
            vec![received, search_bound.clone()],
            vec![funding_received.clone(), search_bound.clone()],
            vec![funding_received, confirmation_bound.clone()],
            vec![search_bound],
            vec![confirmation_bound],
        ];
        for events in refused {
            assert!(
                recoverable_maker_refund::<EthCoin, EthCoin>(&events).is_none(),
                "another ending is recovered"
            );
        }
    }

    /// The new transitions: the refund states go to the claim when the look finds it, and the funding refund
    /// goes to the refund of the taker payment when the funding became that payment.
    #[test]
    fn the_refund_states_may_go_to_the_claim_and_the_funding_refund_to_the_payment_refund() {
        use super::super::maker_swap_v2 as maker;
        use super::super::taker_swap_v2 as taker;
        use coins::eth::EthCoin;
        use mm2_state_machine::prelude::TransitionFrom;

        fn accepts<Next: TransitionFrom<Prev>, Prev>() {}
        accepts::<maker::TakerPaymentSpent<EthCoin, EthCoin>, maker::MakerPaymentRefundRequired<EthCoin, EthCoin>>();
        accepts::<taker::TakerPaymentSpent<EthCoin, EthCoin>, taker::TakerPaymentRefundRequired<EthCoin, EthCoin>>();
        accepts::<
            taker::TakerPaymentRefundRequired<EthCoin, EthCoin>,
            taker::TakerFundingRefundRequired<EthCoin, EthCoin>,
        >();
    }

    /// CRD ch.51 R100 item 9: the wait lasts 3700 seconds past the lock time, and a state entered later, as
    /// after a restart, has a full 3700 seconds.
    #[test]
    fn own_claim_confirmation_deadline_is_the_later_of_the_two_moments() {
        assert_eq!(own_claim_confirmation_deadline(10_000, 2_000), 13_700);
        assert_eq!(own_claim_confirmation_deadline(10_000, 10_000), 13_700);
        assert_eq!(own_claim_confirmation_deadline(10_000, 50_000), 53_700);
    }

    /// The abort text is the fixed phrase and then the claim, named by its hash, or by its bytes when they do
    /// not parse.
    #[test]
    fn own_claim_reason_text_opens_with_the_phrase_and_names_the_claim_transaction() {
        let by_hash = own_claim_not_confirmed_text(&own_claim_name("ETH", Ok("ab12".into())));
        assert_eq!(
            by_hash,
            "Own claim was broadcast but its confirmation could not be read: ETH claim tx hash ab12; it is not \
             confirmed 30 days after the last lock time of the swap, and nothing more is sent"
        );
        let by_bytes = own_claim_not_confirmed_text(&own_claim_name("ETH", Err("f86b".into())));
        assert_eq!(
            by_bytes,
            format!("{OWN_CLAIM_NOT_CONFIRMED_PHRASE}ETH claim tx bytes f86b{OWN_CLAIM_CARE_LIMIT_TEXT}")
        );
    }

    /// The abort reason of a wait whose reads failed with a node error carries no part of that error text.
    #[test]
    fn own_claim_abort_reasons_carry_no_error_text() {
        let claim = own_claim_name("ETH", Ok("ab12".into()));
        for reason in [
            maker_own_claim_not_confirmed_reason(&claim),
            taker_own_claim_not_confirmed_reason(&claim),
        ] {
            let shown = reason.to_string();
            let stored = serde_json::to_string(&reason).unwrap();
            for text in [shown, stored] {
                assert!(!text.contains(PRIVATE_MARKER), "{text}");
                assert!(!text.contains("url"), "{text}");
                assert!(
                    text.contains("ETH claim tx hash ab12; it is not confirmed 30 days after"),
                    "{text}"
                );
            }
        }
    }

    /// CRD ch.52 R19, R44: the maker's abort after its own claim is `InternalError` with the phrase first.
    #[test]
    fn maker_own_claim_abort_is_an_internal_error_that_opens_with_the_phrase() {
        match maker_own_claim_not_confirmed_reason(&own_claim_name("ETH", Ok("ab12".into()))) {
            AbortReason::InternalError(text) => {
                assert!(text.starts_with(OWN_CLAIM_NOT_CONFIRMED_PHRASE), "{text}");
                assert!(text.contains("ETH") && text.contains("ab12"), "{text}");
            },
            other => panic!("unexpected reason: {other:?}"),
        }
    }

    /// CRD ch.52 R33, R44: the taker's abort after its own claim is `MakerPaymentSpendNotConfirmedInTime` with
    /// the phrase first.
    #[test]
    fn taker_own_claim_abort_is_a_spend_not_confirmed_reason_that_opens_with_the_phrase() {
        match taker_own_claim_not_confirmed_reason(&own_claim_name("RIN", Ok("cd34".into()))) {
            AbortReason::MakerPaymentSpendNotConfirmedInTime(text) => {
                assert!(text.starts_with(OWN_CLAIM_NOT_CONFIRMED_PHRASE), "{text}");
                assert!(text.contains("RIN") && text.contains("cd34"), "{text}");
            },
            other => panic!("unexpected reason: {other:?}"),
        }
    }

    /// CRD ch.52 R44: the phrase is written in one place, and the reasons of both machines that carry it are
    /// built there. An abort with nothing committed, such as the maker's `ConfirmationTimeout`, is built from
    /// its own text and so never carries the phrase.
    #[test]
    fn only_the_own_claim_abort_carries_the_phrase() {
        fn production(file: &str) -> &str {
            let end = file.find("mod tests {").expect("the file has a test module");
            &file[..end]
        }
        let phrase = OWN_CLAIM_NOT_CONFIRMED_PHRASE.trim_end();
        let maker = production(include_str!("maker_swap_v2.rs"));
        let taker = production(include_str!("taker_swap_v2.rs"));
        let common = production(include_str!("swap_v2_common.rs"));

        assert_eq!(common.matches(phrase).count(), 1);
        assert_eq!(common.matches("own_claim_not_confirmed_text(").count(), 3);
        for source in [maker, taker] {
            assert!(!source.contains(phrase));
            assert!(!source.contains("OWN_CLAIM_NOT_CONFIRMED_PHRASE"));
            assert!(!source.contains("own_claim_not_confirmed_text"));
        }
        // The care of the claim builds both reasons in one place each (`v2_claim_care.rs`), and neither machine builds
        // them itself.
        let care = production(include_str!("v2_claim_care.rs"));
        assert!(!care.contains(phrase));
        assert_eq!(care.matches("maker_own_claim_not_confirmed_reason(").count(), 1);
        assert_eq!(care.matches("taker_own_claim_not_confirmed_reason(").count(), 1);
        assert!(!maker.contains("own_claim_not_confirmed_reason("));
        assert!(!taker.contains("own_claim_not_confirmed_reason("));

        let timeouts: Vec<&str> = maker.split("AbortReason::ConfirmationTimeout(").skip(1).collect();
        assert!(!timeouts.is_empty());
        for after in timeouts {
            assert!(after.starts_with("format!(\"Taker "), "{}", &after[..40]);
        }
        let nothing_committed = AbortReason::ConfirmationTimeout("Taker funding not confirmed in time: late".into());
        assert!(!nothing_committed.to_string().contains(phrase));
    }

    /// An undetermined read as a coin reports it, with node names that must not reach an event.
    fn undetermined_error() -> String {
        coins::swap_evidence::undetermined("the nodes disagree", &["node.example:443", "node-b.example"])
    }

    /// A scripted read under [`UndeterminedWait::read`]: each attempt takes the next answer and moves the clock on
    /// by `step`. The answer is how the read ended, the number of attempts, and whether the wait saw an
    /// undetermined read.
    fn run_read<T, E: std::fmt::Display>(
        lock_time: u64,
        start: u64,
        step: u64,
        answers: Vec<Result<T, E>>,
    ) -> (ReadEnd<T, E>, usize, bool) {
        use std::cell::Cell;

        let clock = Cell::new(start);
        let attempts = Cell::new(0usize);
        let mut answers = answers.into_iter();
        let mut wait = UndeterminedWait::new(lock_time);
        let end = common::block_on(wait.read(
            &Uuid::nil(),
            "RIN",
            CappedRead::TakerPaymentSpendSearch,
            0,
            || clock.get(),
            |_| {
                attempts.set(attempts.get() + 1);
                clock.set(clock.get() + step);
                let answer = answers.next().expect("no further attempt is expected");
                async move { answer }
            },
        ));
        (end, attempts.get(), wait.waited())
    }

    /// CRD ch.51 R100, the note on how the code applies it, item 6: the marker is recognized wherever the error
    /// text carries it, also inside the text of another error.
    #[test]
    fn an_undetermined_read_is_recognized_when_its_text_is_wrapped() {
        let wrapped = format!("lp_coins:1234] RPC error: \"{}\"", undetermined_error());
        let mut wait = UndeterminedWait::new(10_000);
        assert_eq!(wait.after_read(Some(&wrapped), 100), AfterRead::ReadAgain);
        assert!(wait.waited());

        let in_a_search_error = coins::SearchForFundingSpendErr::Rpc(undetermined_error()).to_string();
        assert_eq!(wait.after_read(Some(&in_a_search_error), 100), AfterRead::ReadAgain);

        let in_a_find_error = MmError::new(coins::FindPaymentSpendError::Transport(undetermined_error())).to_string();
        assert_eq!(wait.after_read(Some(&in_a_find_error), 100), AfterRead::ReadAgain);
    }

    /// An answer, and an error without the marker, are determined: the step keeps its own handling of them.
    #[test]
    fn an_answer_and_a_plain_error_are_determined() {
        let mut wait = UndeterminedWait::new(10_000);
        assert_eq!(wait.after_read(None, 100), AfterRead::Determined);
        assert_eq!(wait.after_read(Some(NODE_ERROR), 100), AfterRead::Determined);
        assert_eq!(wait.after_read(Some(NODE_ERROR), 99_999), AfterRead::Determined);
        assert!(!wait.waited());
    }

    /// CRD ch.51 R100 item 9, its second note: only an undetermined answer at or after the lock time is the
    /// moment the step first could act. One before the lock time is waited on and does not start the 3700
    /// seconds.
    #[test]
    fn an_undetermined_answer_before_the_lock_time_does_not_start_the_bound() {
        let undetermined = undetermined_error();
        let lock_time = 10_000;
        let mut wait = UndeterminedWait::new(lock_time);
        assert_eq!(wait.after_read(Some(&undetermined), 2_000), AfterRead::ReadAgain);
        assert!(wait.waited());
        assert_eq!(wait.after_read(None, 9_000), AfterRead::Determined);
        assert_eq!(wait.after_read(None, lock_time + 2_999), AfterRead::Determined);
        assert_eq!(
            wait.after_read(Some(&undetermined), lock_time + 3_000),
            AfterRead::ReadAgain
        );
        assert_eq!(
            wait.after_read(Some(&undetermined), lock_time + 3_700),
            AfterRead::ReadAgain
        );
        assert_eq!(
            wait.after_read(Some(&undetermined), lock_time + 6_699),
            AfterRead::ReadAgain
        );
        assert_eq!(
            wait.after_read(Some(&undetermined), lock_time + 6_700),
            AfterRead::BoundPassed
        );

        // Undetermined answers that all come before the lock time never end the wait.
        let mut before = UndeterminedWait::new(lock_time);
        assert_eq!(before.after_read(Some(&undetermined), 100), AfterRead::ReadAgain);
        assert_eq!(
            before.after_read(Some(&undetermined), lock_time - 1),
            AfterRead::ReadAgain
        );
    }

    /// CRD ch.51 R100 item 9 with its notes: the wait ends at the later of the lock time plus 3700 seconds and
    /// 3700 seconds after its first undetermined read at or after the lock time. A determined read in between
    /// does not move that moment.
    #[test]
    fn an_undetermined_wait_ends_at_the_later_of_the_two_moments() {
        let undetermined = undetermined_error();

        let mut early = UndeterminedWait::new(10_000);
        assert_eq!(early.after_read(Some(&undetermined), 2_000), AfterRead::ReadAgain);
        assert_eq!(early.after_read(Some(&undetermined), 10_000), AfterRead::ReadAgain);
        assert_eq!(early.after_read(None, 12_000), AfterRead::Determined);
        assert_eq!(early.after_read(Some(&undetermined), 13_699), AfterRead::ReadAgain);
        assert_eq!(early.after_read(Some(&undetermined), 13_700), AfterRead::BoundPassed);

        let mut late = UndeterminedWait::new(10_000);
        assert_eq!(late.after_read(Some(&undetermined), 50_000), AfterRead::ReadAgain);
        assert_eq!(late.after_read(Some(&undetermined), 53_699), AfterRead::ReadAgain);
        assert_eq!(late.after_read(Some(&undetermined), 53_700), AfterRead::BoundPassed);

        // A wait that is started again, as after a restart, has a full 3700 seconds.
        let mut resumed = UndeterminedWait::new(10_000);
        assert_eq!(resumed.after_read(Some(&undetermined), 53_700), AfterRead::ReadAgain);
    }

    /// An undetermined read is read again, and the determined answer that follows is what the step gets.
    #[test]
    fn a_read_goes_on_after_undetermined_answers_once_it_is_determined() {
        let answers: Vec<Result<u8, String>> = vec![Err(undetermined_error()), Err(undetermined_error()), Ok(7)];
        let (end, attempts, waited) = run_read(10_000, 100, 10, answers);
        assert!(matches!(end, ReadEnd::Answer(7)));
        assert_eq!(attempts, 3);
        assert!(waited);
    }

    /// A read that stays undetermined through the lock time gives no answer and no other failure: it ends only at
    /// the bound, and then as `BoundPassed`.
    #[test]
    fn a_read_that_stays_undetermined_ends_only_at_the_bound() {
        // The first undetermined read is at 9_000, so the bound is 10_000 + 3700; the clock moves 1000 per read.
        let answers: Vec<Result<u8, String>> = vec![Err(undetermined_error()); 6];
        let (end, attempts, waited) = run_read(10_000, 8_000, 1_000, answers);
        assert!(matches!(end, ReadEnd::BoundPassed(_)));
        assert_eq!(
            attempts, 6,
            "reads at 9000, 10000, 11000, 12000 and 13000 wait; the one at 14000 ends"
        );
        assert!(waited);
    }

    /// An error without the marker ends the read at once as a failure, at any time, with its own error.
    #[test]
    fn a_read_ends_at_once_on_an_error_that_is_not_undetermined() {
        let (end, attempts, waited) = run_read::<u8, String>(10_000, 100, 10, vec![Err(NODE_ERROR.to_string())]);
        assert!(matches!(end, ReadEnd::Failed(ref e) if e == NODE_ERROR));
        assert_eq!(attempts, 1);
        assert!(!waited);

        let answers: Vec<Result<u8, String>> = vec![Err(undetermined_error()), Err(NODE_ERROR.to_string())];
        let (end, attempts, _) = run_read(10_000, 100, 10, answers);
        assert!(matches!(end, ReadEnd::Failed(_)));
        assert_eq!(attempts, 2);
    }

    /// CRD ch.52 R18: an undetermined search for the funding spend is never taken as "nothing found" or as a
    /// passing node error; the answer of the search that follows is taken.
    #[test]
    fn the_funding_spend_search_waits_on_an_undetermined_answer() {
        use coins::SearchForFundingSpendErr;

        let answers: Vec<Result<Option<u8>, SearchForFundingSpendErr>> =
            vec![Err(SearchForFundingSpendErr::Rpc(undetermined_error())), Ok(Some(1))];
        let (end, attempts, _) = run_read(10_000, 100, 10, answers);
        assert!(matches!(end, ReadEnd::Answer(Some(1))));
        assert_eq!(attempts, 2);

        // Past the search deadline and the lock time the search still waits, up to the bound.
        let answers: Vec<Result<Option<u8>, SearchForFundingSpendErr>> = vec![
            Err(SearchForFundingSpendErr::Rpc(undetermined_error())),
            Err(SearchForFundingSpendErr::Rpc(undetermined_error())),
            Ok(None),
        ];
        let (end, attempts, _) = run_read(10_000, 11_000, 1_000, answers);
        assert!(matches!(end, ReadEnd::Answer(None)));
        assert_eq!(attempts, 3);

        let plain: Vec<Result<Option<u8>, SearchForFundingSpendErr>> =
            vec![Err(SearchForFundingSpendErr::Rpc(NODE_ERROR.to_string()))];
        let (end, _, _) = run_read(10_000, 100, 10, plain);
        assert!(matches!(end, ReadEnd::Failed(SearchForFundingSpendErr::Rpc(_))));
    }

    /// What the nodes of [`ClockFirstCoin`] answer to one read.
    #[derive(Clone, Copy)]
    enum NodeRead {
        /// The spend is found, or the transaction is confirmed.
        Yes,
        /// A determined "not spent" or "not confirmed".
        NotYet,
        Undetermined,
    }

    const TIMED_OUT: &str = "Waited too long";

    /// A scripted coin read that keeps the order of the real ones: it checks the clock first and answers "timed
    /// out" without asking a node once `wait_until` has passed; otherwise it asks every ten seconds until
    /// `wait_until`. An undetermined read is answered with the marker at once.
    struct ClockFirstCoin {
        clock: std::cell::Cell<u64>,
        calls: std::cell::Cell<usize>,
        node_reads: std::cell::Cell<usize>,
        script: std::cell::RefCell<std::collections::VecDeque<NodeRead>>,
        wait_untils: std::cell::RefCell<Vec<u64>>,
    }

    impl ClockFirstCoin {
        fn new(start: u64, script: Vec<NodeRead>) -> Self {
            ClockFirstCoin {
                clock: std::cell::Cell::new(start),
                calls: std::cell::Cell::new(0),
                node_reads: std::cell::Cell::new(0),
                script: std::cell::RefCell::new(script.into()),
                wait_untils: std::cell::RefCell::new(Vec::new()),
            }
        }

        fn read(&self, wait_until: u64) -> Result<(), String> {
            self.calls.set(self.calls.get() + 1);
            self.wait_untils.borrow_mut().push(wait_until);
            loop {
                if self.clock.get() > wait_until {
                    return Err(TIMED_OUT.to_string());
                }
                self.node_reads.set(self.node_reads.get() + 1);
                let answer = self
                    .script
                    .borrow_mut()
                    .pop_front()
                    .expect("no further node read is expected");
                self.clock.set(self.clock.get() + 10);
                match answer {
                    NodeRead::Yes => return Ok(()),
                    NodeRead::Undetermined => return Err(undetermined_error()),
                    NodeRead::NotYet => (),
                }
            }
        }

        /// The search for a spend under [`UndeterminedWait::read`], as the taker's states run it: the step's
        /// deadline is the lock time.
        fn search(&self, lock_time: u64) -> ReadEnd<(), String> {
            common::block_on(UndeterminedWait::new(lock_time).read(
                &Uuid::nil(),
                "RIN",
                CappedRead::TakerPaymentSpendSearch,
                0,
                || self.clock.get(),
                |min_wait_until| {
                    let answer = self.read(coin_wait_until(lock_time, min_wait_until));
                    async move { answer }
                },
            ))
        }

        /// A confirmation wait under [`UndeterminedWait::read_confirmation`].
        fn confirmation(&self, lock_time: u64, deadline: u64) -> ConfirmationEnd {
            common::block_on(UndeterminedWait::new(lock_time).read_confirmation(
                &Uuid::nil(),
                "RIN",
                CappedRead::TakerPaymentConfirmation,
                deadline,
                0,
                || self.clock.get(),
                |wait_until| {
                    let answer = self.read(wait_until);
                    async move { answer }
                },
            ))
        }
    }

    /// CRD ch.52 R31: a search for the spend of the taker payment that is undetermined just before the locktime
    /// is never ended by the coin's clock. Every search after it reaches the nodes, also past the locktime, and
    /// the wait ends only at its bound.
    #[test]
    fn an_undetermined_spend_search_near_the_locktime_is_not_ended_by_the_clock() {
        let coin = ClockFirstCoin::new(9_995, vec![NodeRead::Undetermined; 400]);
        let end = coin.search(10_000);
        assert!(matches!(end, ReadEnd::BoundPassed(_)));
        // The first answer at or after the locktime comes at 10_005, so the bound is 13_705.
        assert!(coin.clock.get() >= 13_705);
        assert_eq!(
            coin.calls.get(),
            coin.node_reads.get(),
            "every call of the coin reached the nodes"
        );
        assert_eq!(coin.wait_untils.borrow()[0], 10_000);
        assert!(coin.wait_untils.borrow()[1..]
            .iter()
            .all(|wait_until| *wait_until > 10_000));
    }

    /// CRD ch.52 R31: after an undetermined search, "timed out" past the locktime is taken as "the maker did not
    /// spend" only from a search that reached the nodes and found no spend; a spend that is found is taken.
    #[test]
    fn a_spend_search_after_an_undetermined_one_times_out_only_after_a_real_read() {
        let coin = ClockFirstCoin::new(9_995, vec![NodeRead::Undetermined, NodeRead::NotYet]);
        let end = coin.search(10_000);
        assert!(matches!(end, ReadEnd::Failed(ref e) if e == TIMED_OUT));
        assert_eq!(
            coin.node_reads.get(),
            2,
            "the second search asked the nodes before it timed out"
        );

        let coin = ClockFirstCoin::new(9_995, vec![NodeRead::Undetermined, NodeRead::Yes]);
        assert!(matches!(coin.search(10_000), ReadEnd::Answer(())));

        let coin = ClockFirstCoin::new(9_000, vec![
            NodeRead::Undetermined,
            NodeRead::Undetermined,
            NodeRead::Yes,
        ]);
        assert!(matches!(coin.search(10_000), ReadEnd::Answer(())));
        assert_eq!(*coin.wait_untils.borrow(), vec![10_000, 10_000, 10_000]);
    }

    /// A search that starts after the locktime without an undetermined answer before it keeps its own handling:
    /// the coin answers "timed out" and the step takes it.
    #[test]
    fn a_first_spend_search_after_the_locktime_keeps_its_own_handling() {
        let coin = ClockFirstCoin::new(10_001, vec![]);
        assert!(matches!(coin.search(10_000), ReadEnd::Failed(ref e) if e == TIMED_OUT));
        assert_eq!(coin.node_reads.get(), 0);
    }

    /// CRD ch.52 R21, R34: an undetermined answer of the refund gate is never taken as "refundable"; the gate is
    /// read again and its later answer is taken, and an error without the marker keeps its own retry.
    #[test]
    fn the_refund_gate_waits_on_an_undetermined_answer() {
        use coins::CanRefundHtlc;

        let answers: Vec<Result<CanRefundHtlc, String>> =
            vec![Err(undetermined_error()), Ok(CanRefundHtlc::CanRefundNow)];
        let (end, attempts, _) = run_read(10_000, 10_000, 30, answers);
        assert!(matches!(end, ReadEnd::Answer(CanRefundHtlc::CanRefundNow)));
        assert_eq!(attempts, 2);

        let answers: Vec<Result<CanRefundHtlc, String>> = (0..3).map(|_| Err(undetermined_error())).collect();
        let (end, attempts, _) = run_read(10_000, 10_000, 1_850, answers);
        assert!(matches!(end, ReadEnd::BoundPassed(_)));
        assert_eq!(attempts, 3, "reads at 11850 and 13700 wait; the one at 15550 ends");

        let (end, _, _) = run_read::<CanRefundHtlc, String>(10_000, 10_000, 30, vec![Err(NODE_ERROR.to_string())]);
        assert!(matches!(end, ReadEnd::Failed(_)));
    }

    /// CRD ch.52 R18: a funding spend that became the taker payment and is found after undetermined searches and
    /// after the ⅔ deadline is not acted on, so the maker takes its refund path. Found without such a wait, or
    /// before the deadline, it is acted on as the search gave it.
    #[test]
    fn a_taker_payment_found_after_a_wait_and_after_the_deadline_is_too_late() {
        let deadline = 6_000;
        assert!(answered_too_late(true, 6_001, deadline));
        assert!(answered_too_late(true, 13_000, deadline));
        assert!(!answered_too_late(true, 6_000, deadline));
        assert!(!answered_too_late(true, 100, deadline));
        assert!(!answered_too_late(false, 6_001, deadline));
        assert!(!answered_too_late(false, 13_000, deadline));

        // The same through a scripted search: the wait of the search is what makes a late find too late.
        let found_late: Vec<Result<Option<u8>, String>> = vec![Err(undetermined_error()), Ok(Some(1))];
        let (end, _, waited) = run_read(10_000, 6_500, 500, found_late);
        assert!(matches!(end, ReadEnd::Answer(Some(1))));
        assert!(answered_too_late(waited, 7_500, deadline));

        let found_at_once: Vec<Result<Option<u8>, String>> = vec![Ok(Some(1))];
        let (end, _, waited) = run_read(10_000, 6_500, 500, found_at_once);
        assert!(matches!(end, ReadEnd::Answer(Some(1))));
        assert!(!answered_too_late(waited, 7_000, deadline));
    }

    /// CRD ch.52 R19, R30: a confirmation read keeps its own outcome when it was determined at once; after
    /// undetermined reads a confirmation is acted on only when it is read before the step's deadline.
    #[test]
    fn a_confirmation_read_after_a_wait_is_acted_on_only_before_its_deadline() {
        let ok = || ReadEnd::<(), String>::Answer(());
        assert_eq!(confirmation_end(ok(), false, 100, 1_000), ConfirmationEnd::Confirmed);
        assert_eq!(confirmation_end(ok(), false, 1_001, 1_000), ConfirmationEnd::Confirmed);
        assert_eq!(confirmation_end(ok(), true, 1_000, 1_000), ConfirmationEnd::Confirmed);
        assert_eq!(
            confirmation_end(ok(), true, 1_001, 1_000),
            ConfirmationEnd::NotConfirmed(CONFIRMED_AFTER_DEADLINE.to_string())
        );
        assert_eq!(
            confirmation_end(ReadEnd::Failed("timed out".to_string()), false, 1_001, 1_000),
            ConfirmationEnd::NotConfirmed("timed out".to_string())
        );
        assert_eq!(
            confirmation_end(ReadEnd::BoundPassed("x".to_string()), true, 9_999, 1_000),
            ConfirmationEnd::BoundPassed("x".to_string())
        );
    }

    /// CRD ch.52 R19, R30: a confirmation read that is undetermined just before the step's deadline is never
    /// ended by the coin's clock as "not confirmed", which would lead to a refund state. Every read after it
    /// reaches the nodes, and the wait ends only at its bound.
    #[test]
    fn an_undetermined_confirmation_read_near_the_deadline_is_not_ended_by_the_clock() {
        let coin = ClockFirstCoin::new(2_995, vec![NodeRead::Undetermined; 1_200]);
        let end = coin.confirmation(10_000, 3_000);
        assert!(matches!(end, ConfirmationEnd::BoundPassed(_)));
        assert!(coin.clock.get() >= 13_700);
        assert_eq!(
            coin.calls.get(),
            coin.node_reads.get(),
            "every call of the coin reached the nodes"
        );
    }

    /// CRD ch.52 R19, R30: the step's deadline is judged apart from the `wait_until` the coin is given. A
    /// confirmation read in time after a wait is taken; one read after the deadline is not, although the coin was
    /// given a later `wait_until`; "timed out" is taken as "not confirmed" only after a read of the nodes.
    #[test]
    fn a_confirmation_after_an_undetermined_read_is_judged_by_the_steps_deadline() {
        let coin = ClockFirstCoin::new(2_000, vec![NodeRead::Undetermined, NodeRead::Yes]);
        assert_eq!(coin.confirmation(10_000, 3_000), ConfirmationEnd::Confirmed);
        assert_eq!(*coin.wait_untils.borrow(), vec![3_000, 3_000]);

        let coin = ClockFirstCoin::new(2_995, vec![NodeRead::Undetermined, NodeRead::Yes]);
        assert_eq!(
            coin.confirmation(10_000, 3_000),
            ConfirmationEnd::NotConfirmed(CONFIRMED_AFTER_DEADLINE.to_string())
        );
        assert_eq!(*coin.wait_untils.borrow(), vec![3_000, 3_005]);

        let coin = ClockFirstCoin::new(2_995, vec![NodeRead::Undetermined, NodeRead::NotYet]);
        assert_eq!(
            coin.confirmation(10_000, 3_000),
            ConfirmationEnd::NotConfirmed(TIMED_OUT.to_string())
        );
        assert_eq!(
            coin.node_reads.get(),
            2,
            "the second read asked the nodes before it timed out"
        );

        // Without an undetermined read the coin's own answer is taken as it is.
        let coin = ClockFirstCoin::new(3_001, vec![]);
        assert_eq!(
            coin.confirmation(10_000, 3_000),
            ConfirmationEnd::NotConfirmed(TIMED_OUT.to_string())
        );
    }

    /// The `wait_until` of a coin read is the step's deadline until a read after an undetermined answer needs a
    /// later one.
    #[test]
    fn the_coin_is_given_the_steps_deadline_or_a_later_window() {
        assert_eq!(coin_wait_until(10_000, 0), 10_000);
        assert_eq!(coin_wait_until(10_000, 9_000), 10_000);
        assert_eq!(coin_wait_until(10_000, 10_015), 10_015);
    }

    /// Every abort of a wait that reached its bound uses the reason variant its state already has, names the
    /// coin and the fix, and carries no part of the error text of the read.
    #[test]
    fn the_abort_of_a_wait_at_its_bound_names_the_coin_and_the_fix_and_no_error_text() {
        let last_error = format!("{} at {NODE_ERROR}", undetermined_error());
        let all = [
            CappedRead::FundingSpendSearch,
            CappedRead::TakerPaymentConfirmation,
            CappedRead::MakerPaymentConfirmation,
            CappedRead::TakerPaymentSpendSearch,
            CappedRead::MakerRefundGate,
            CappedRead::TakerRefundGate,
            CappedRead::MakerRefundLook,
            CappedRead::TakerRefundLook,
            CappedRead::FundingRefundSearch,
            CappedRead::FundingRefundGate,
        ];
        for read in all {
            let reason = undetermined_cap_reason(read, "RIN", &last_error);
            let variant_is_the_states_own = match read {
                CappedRead::MakerRefundLook => matches!(reason, AbortReason::InternalError(_)),
                CappedRead::TakerRefundLook => matches!(reason, AbortReason::TakerPaymentRefundFailed(_)),
                CappedRead::FundingRefundSearch | CappedRead::FundingRefundGate => {
                    matches!(reason, AbortReason::TakerFundingRefundFailed(_))
                },
                CappedRead::FundingSpendSearch => matches!(reason, AbortReason::FundingSpendError(_)),
                CappedRead::TakerPaymentConfirmation => matches!(reason, AbortReason::InternalError(_)),
                CappedRead::MakerPaymentConfirmation => {
                    matches!(reason, AbortReason::MakerPaymentNotConfirmedInTime(_))
                },
                CappedRead::TakerPaymentSpendSearch => matches!(reason, AbortReason::MakerDidNotSpendInTime(_)),
                CappedRead::MakerRefundGate => matches!(reason, AbortReason::InternalError(_)),
                CappedRead::TakerRefundGate => matches!(reason, AbortReason::TakerPaymentRefundFailed(_)),
            };
            assert!(variant_is_the_states_own, "{read:?}");

            // A read outside a refund step names what the recovery does; a read of a refund step names the fix.
            let outside_a_refund_step = matches!(
                read,
                CappedRead::FundingSpendSearch
                    | CappedRead::TakerPaymentConfirmation
                    | CappedRead::MakerPaymentConfirmation
                    | CappedRead::TakerPaymentSpendSearch
            );
            let shown = reason.to_string();
            let stored = serde_json::to_string(&reason).unwrap();
            for text in [&shown, &stored] {
                assert!(text.contains("RIN"), "{read:?}");
                assert_eq!(text.contains("second host"), !outside_a_refund_step, "{read:?}");
                assert_eq!(
                    text.contains("`swap_evidence_node`"),
                    !outside_a_refund_step,
                    "{read:?}"
                );
                assert_eq!(
                    text.contains("once the servers of the swap's coins answer again: it "),
                    outside_a_refund_step,
                    "{read:?}"
                );
                assert!(text.contains("`recover_funds_of_swap`"), "{read:?}");
                assert!(text.contains("no two nodes agreed"), "{read:?}");
                assert!(!text.contains(PRIVATE_MARKER), "{read:?}");
                assert!(!text.contains("node.example"), "{read:?}");
                assert!(!text.contains("node-b"), "{read:?}");
                assert!(!text.contains("http"), "{read:?}");
                assert!(!text.contains(OWN_CLAIM_NOT_CONFIRMED_PHRASE.trim_end()), "{read:?}");
            }
        }
    }

    /// The warning of each wait names its own read and coin, the cause and the fix, and no part of the error
    /// text of the read.
    #[test]
    fn the_warning_of_each_wait_names_its_read_and_no_error_text() {
        use super::super::evidence_wait::wait_text;

        let reason = format!("{} at {NODE_ERROR}", undetermined_error());
        let expected = [
            (
                CappedRead::FundingSpendSearch,
                "the search for the spend of the taker funding on RIN could not be determined",
            ),
            (
                CappedRead::TakerPaymentConfirmation,
                "the confirmation of the taker payment on RIN could not be determined",
            ),
            (
                CappedRead::MakerPaymentConfirmation,
                "the confirmation of the maker payment on RIN could not be determined",
            ),
            (
                CappedRead::TakerPaymentSpendSearch,
                "the state of the taker payment on RIN could not be determined",
            ),
            (
                CappedRead::MakerRefundGate,
                "the chain time of the refund gate on RIN could not be determined",
            ),
            (
                CappedRead::TakerRefundGate,
                "the chain time of the refund gate on RIN could not be determined",
            ),
        ];
        for (read, opening) in expected {
            let warning = wait_text("RIN", read.logged_as(), &reason);
            assert!(warning.starts_with(opening), "{read:?}");
            assert!(warning.contains("no two nodes agreed"), "{read:?}");
            assert!(warning.contains("`swap_evidence_node`"), "{read:?}");
            assert!(!warning.contains(PRIVATE_MARKER), "{read:?}");
            assert!(!warning.contains("node.example"), "{read:?}");
            assert!(!warning.contains("node-b"), "{read:?}");
            assert!(!warning.contains("http"), "{read:?}");
        }
    }

    /// The abort text says which payment was left as it is, so a reader knows what to recover.
    #[test]
    fn the_abort_of_a_wait_at_its_bound_says_what_was_not_done() {
        let text = |read| undetermined_cap_reason(read, "RIN", &undetermined_error()).to_string();
        assert!(text(CappedRead::FundingSpendSearch).contains("the maker payment is not refunded"));
        assert!(text(CappedRead::TakerPaymentConfirmation).contains("the taker payment is not claimed"));
        assert!(text(CappedRead::TakerPaymentConfirmation).contains("the maker payment is on chain"));
        assert!(text(CappedRead::MakerPaymentConfirmation).contains("the taker funding is not spent"));
        assert!(text(CappedRead::TakerPaymentSpendSearch).contains("the taker payment is not refunded"));
        assert!(text(CappedRead::MakerRefundGate).contains("the maker payment is not refunded"));
        assert!(text(CappedRead::TakerRefundGate).contains("the taker payment is not refunded"));
    }

    /// The abort of a read outside a refund step that ended at its bound names what `recover_funds_of_swap` does for
    /// it, and neither a server on a second host nor a refusing call. The look of the taker's refund step keeps its
    /// own text.
    #[test]
    fn the_abort_of_a_read_outside_a_refund_step_names_what_the_recovery_does() {
        let text = |read| undetermined_cap_reason(read, "RIN", &undetermined_error()).to_string();
        let head = |read: &str| {
            format!(
                "{read} on RIN did not give a determined answer before its deadline (no two nodes agreed, or the \
                 trusted node did not answer); "
            )
        };
        let tail = "; run `recover_funds_of_swap` once the servers of the swap's coins answer again: it ";
        assert_eq!(
            text(CappedRead::TakerPaymentSpendSearch),
            format!(
                "Maker did not spend taker payment in time: {}the taker payment is not refunded{tail}looks for the \
                 maker's claim of the taker payment and otherwise refunds the taker payment",
                head("the look for a spend or refund of the taker payment")
            )
        );
        assert_eq!(
            text(CappedRead::MakerPaymentConfirmation),
            format!(
                "Maker payment not confirmed in time: {}the taker funding is not spent and not refunded{tail}refunds \
                 the taker funding",
                head("the read of the confirmation of the maker payment")
            )
        );
        assert_eq!(
            text(CappedRead::FundingSpendSearch),
            format!(
                "Funding spend error: {}the maker payment is not refunded{tail}refunds the maker payment",
                head("the search for the spend of the taker funding")
            )
        );
        assert_eq!(
            text(CappedRead::TakerPaymentConfirmation),
            format!(
                "Internal error: {}the maker payment is on chain, the taker payment is not claimed and the maker \
                 payment is not refunded{tail}refunds the maker payment",
                head("the read of the confirmation of the taker payment")
            )
        );

        let refund_look = text(CappedRead::TakerRefundLook);
        assert!(refund_look.contains("before the refund deadline"));
        assert!(refund_look.contains("second host"));
        assert!(!refund_look.contains("answer again: it "));
    }

    /// CRD ch.52 R19, R44: the maker's `ConfirmationTimeout` aborts commit nothing. No abort of a wait that
    /// reached its bound carries that reason, because each of them is reached with funds on chain.
    #[test]
    fn no_abort_of_a_wait_at_its_bound_is_a_confirmation_timeout() {
        for read in [
            CappedRead::FundingSpendSearch,
            CappedRead::TakerPaymentConfirmation,
            CappedRead::MakerPaymentConfirmation,
            CappedRead::TakerPaymentSpendSearch,
            CappedRead::MakerRefundGate,
            CappedRead::TakerRefundGate,
        ] {
            let reason = undetermined_cap_reason(read, "RIN", &undetermined_error());
            assert!(
                !matches!(reason, AbortReason::ConfirmationTimeout(_)),
                "a wait that ends with funds on chain must not abort as a confirmation timeout"
            );
        }
    }

    #[test]
    fn should_format_message_when_displaying_abort_reason_all_variants() {
        let cases: Vec<(AbortReason, &str)> = vec![
            (AbortReason::NegotiationTimeout, "Negotiation timed out"),
            (AbortReason::NegotiationFailed("bad".into()), "bad"),
            (AbortReason::FailedToSendTx("tx err".into()), "tx err"),
            (AbortReason::FailedToValidateTx("invalid".into()), "invalid"),
            (AbortReason::ConfirmationTimeout("timeout".into()), "timeout"),
            (AbortReason::FundingSpendError("spend".into()), "spend"),
            (AbortReason::TakerAborted("taker".into()), "taker"),
            (AbortReason::MakerAborted("maker".into()), "maker"),
            (AbortReason::InternalError("internal".into()), "internal"),
            (AbortReason::FailedToSendPayment("pay".into()), "pay"),
            (AbortReason::DidNotReceiveMakerPayment("no pay".into()), "no pay"),
            (AbortReason::FailedToParseMakerPayment("parse".into()), "parse"),
            (AbortReason::FailedToParseFundingSpendPreimg("preimg".into()), "preimg"),
            (AbortReason::FailedToParseFundingSpendSig("sig".into()), "sig"),
            (AbortReason::MakerPaymentValidationFailed("fail".into()), "fail"),
            (AbortReason::FundingSpendPreimageValidationFailed("bad".into()), "bad"),
            (AbortReason::MakerPaymentNotConfirmedInTime("slow".into()), "slow"),
            (AbortReason::FailedToGenerateSpendPreimage("gen".into()), "gen"),
            (AbortReason::MakerDidNotSpendInTime("late".into()), "late"),
            (AbortReason::CouldNotExtractSecret("secret".into()), "secret"),
            (AbortReason::FailedToSpendMakerPayment("spend".into()), "spend"),
            (AbortReason::MakerPaymentSpendNotConfirmedInTime("conf".into()), "conf"),
            (AbortReason::TakerFundingRefundFailed("refund".into()), "refund"),
            (AbortReason::TakerPaymentRefundFailed("refund".into()), "refund"),
        ];
        for (reason, expected_substr) in cases {
            let display = format!("{}", reason);
            assert!(
                display.contains(expected_substr),
                "AbortReason display '{}' doesn't contain '{}'",
                display,
                expected_substr
            );
        }
    }

    #[test]
    fn should_roundtrip_when_encoding_each_swap_message_variant() {
        use prost::Message;

        let test_uuid = vec![1u8; 16];

        // MakerNegotiation
        let msg = SwapMessage {
            inner: Some(swap_message::Inner::MakerNegotiation(MakerNegotiation {
                started_at: 100,
                payment_locktime: 200,
                secret_hash: vec![1],
                maker_coin_htlc_pub: vec![2],
                taker_coin_htlc_pub: vec![3],
                maker_coin_swap_contract: Some(vec![4]),
                taker_coin_swap_contract: None,
                taker_coin_address: "addr".into(),
            })),
            swap_uuid: test_uuid.clone(),
        };
        let decoded = SwapMessage::decode(msg.encode_to_vec().as_slice()).unwrap();
        assert!(matches!(decoded.inner, Some(swap_message::Inner::MakerNegotiation(_))));

        // TakerNegotiation::Continue
        let msg = SwapMessage {
            inner: Some(swap_message::Inner::TakerNegotiation(TakerNegotiation {
                action: Some(taker_negotiation::Action::Continue(TakerNegotiationData {
                    started_at: 100,
                    funding_locktime: 300,
                    payment_locktime: 200,
                    taker_secret_hash: vec![5],
                    maker_coin_htlc_pub: vec![6],
                    taker_coin_htlc_pub: vec![7],
                    maker_coin_swap_contract: None,
                    taker_coin_swap_contract: Some(vec![8]),
                })),
            })),
            swap_uuid: test_uuid.clone(),
        };
        let decoded = SwapMessage::decode(msg.encode_to_vec().as_slice()).unwrap();
        assert!(matches!(decoded.inner, Some(swap_message::Inner::TakerNegotiation(_))));

        // MakerNegotiated (true)
        let msg = SwapMessage {
            inner: Some(swap_message::Inner::MakerNegotiated(MakerNegotiated {
                negotiated: true,
                reason: None,
            })),
            swap_uuid: test_uuid.clone(),
        };
        let decoded = SwapMessage::decode(msg.encode_to_vec().as_slice()).unwrap();
        assert!(matches!(decoded.inner, Some(swap_message::Inner::MakerNegotiated(_))));

        // MakerNegotiated (false + reason)
        let msg = SwapMessage {
            inner: Some(swap_message::Inner::MakerNegotiated(MakerNegotiated {
                negotiated: false,
                reason: Some("bad terms".into()),
            })),
            swap_uuid: test_uuid.clone(),
        };
        let decoded = SwapMessage::decode(msg.encode_to_vec().as_slice()).unwrap();
        match decoded.inner {
            Some(swap_message::Inner::MakerNegotiated(n)) => {
                assert!(!n.negotiated);
                assert_eq!(n.reason.unwrap(), "bad terms");
            },
            _ => panic!("Wrong variant"),
        }

        // TakerFundingInfo
        let msg = SwapMessage {
            inner: Some(swap_message::Inner::TakerFundingInfo(TakerFundingInfo {
                tx_bytes: vec![0xAA],
                next_step_instructions: Some(vec![1, 2, 3]),
            })),
            swap_uuid: test_uuid.clone(),
        };
        let decoded = SwapMessage::decode(msg.encode_to_vec().as_slice()).unwrap();
        assert!(matches!(decoded.inner, Some(swap_message::Inner::TakerFundingInfo(_))));

        // MakerPaymentInfo
        let msg = SwapMessage {
            inner: Some(swap_message::Inner::MakerPaymentInfo(MakerPaymentInfo {
                tx_bytes: vec![0xBB],
                next_step_instructions: None,
                funding_preimage_sig: vec![0xCC],
                funding_preimage_tx: vec![0xDD],
            })),
            swap_uuid: test_uuid.clone(),
        };
        let decoded = SwapMessage::decode(msg.encode_to_vec().as_slice()).unwrap();
        assert!(matches!(decoded.inner, Some(swap_message::Inner::MakerPaymentInfo(_))));

        // TakerPaymentInfo
        let msg = SwapMessage {
            inner: Some(swap_message::Inner::TakerPaymentInfo(TakerPaymentInfo {
                tx_bytes: vec![0xEE],
                next_step_instructions: None,
            })),
            swap_uuid: test_uuid.clone(),
        };
        let decoded = SwapMessage::decode(msg.encode_to_vec().as_slice()).unwrap();
        assert!(matches!(decoded.inner, Some(swap_message::Inner::TakerPaymentInfo(_))));

        // TakerPaymentSpendPreimage
        let msg = SwapMessage {
            inner: Some(swap_message::Inner::TakerPaymentSpendPreimage(
                TakerPaymentSpendPreimage {
                    signature: vec![0xFF],
                    tx_preimage: vec![0x11],
                },
            )),
            swap_uuid: test_uuid,
        };
        let decoded = SwapMessage::decode(msg.encode_to_vec().as_slice()).unwrap();
        assert!(matches!(
            decoded.inner,
            Some(swap_message::Inner::TakerPaymentSpendPreimage(_))
        ));
    }

    #[test]
    fn should_track_messages_when_populating_swap_v2_msg_store() {
        use super::super::SwapV2MsgStore;

        // secp256k1 requires a valid public key; use an uncompressed generator point
        let pubkey = secp256k1::PublicKey::from_slice(&[
            2, 0xc6, 0x04, 0x7f, 0x94, 0x41, 0xed, 0x7d, 0x6d, 0x30, 0x45, 0x40, 0x6e, 0x95, 0xc0, 0x7c, 0xd8, 0x5c,
            0x77, 0x8e, 0x4b, 0x8c, 0xef, 0x3c, 0xa7, 0xab, 0xac, 0x09, 0xb9, 0x5c, 0x70, 0x9e, 0xe5,
        ])
        .unwrap();

        let mut store = SwapV2MsgStore::new(pubkey);

        // All fields start as None
        assert!(store.maker_negotiation.is_none());
        assert!(store.taker_negotiation.is_none());
        assert!(store.maker_negotiated.is_none());
        assert!(store.taker_funding.is_none());
        assert!(store.maker_payment.is_none());
        assert!(store.taker_payment.is_none());
        assert!(store.taker_payment_spend_preimage.is_none());

        // Populate all fields with protobuf types
        store.maker_negotiation = Some(MakerNegotiation {
            started_at: 1,
            payment_locktime: 2,
            secret_hash: vec![],
            maker_coin_htlc_pub: vec![],
            taker_coin_htlc_pub: vec![],
            maker_coin_swap_contract: None,
            taker_coin_swap_contract: None,
            taker_coin_address: "addr".into(),
        });
        store.taker_negotiation = Some(TakerNegotiation {
            action: Some(taker_negotiation::Action::Abort(Abort {
                reason: "cancel".into(),
            })),
        });
        store.maker_negotiated = Some(MakerNegotiated {
            negotiated: true,
            reason: None,
        });
        store.taker_funding = Some(TakerFundingInfo {
            tx_bytes: vec![1],
            next_step_instructions: None,
        });
        store.maker_payment = Some(MakerPaymentInfo {
            tx_bytes: vec![2],
            next_step_instructions: None,
            funding_preimage_sig: vec![3],
            funding_preimage_tx: vec![4],
        });
        store.taker_payment = Some(TakerPaymentInfo {
            tx_bytes: vec![5],
            next_step_instructions: None,
        });
        store.taker_payment_spend_preimage = Some(TakerPaymentSpendPreimage {
            signature: vec![6],
            tx_preimage: vec![7],
        });

        // All fields now populated
        assert!(store.maker_negotiation.is_some());
        assert!(store.taker_negotiation.is_some());
        assert!(store.maker_negotiated.is_some());
        assert!(store.taker_funding.is_some());
        assert!(store.maker_payment.is_some());
        assert!(store.taker_payment.is_some());
        assert!(store.taker_payment_spend_preimage.is_some());

        // Verify specific stored data
        assert_eq!(store.maker_negotiation.as_ref().unwrap().started_at, 1);
        match &store.taker_negotiation.as_ref().unwrap().action {
            Some(taker_negotiation::Action::Abort(abort)) => assert_eq!(abort.reason, "cancel"),
            _ => panic!("Expected Abort"),
        }
    }

    #[test]
    fn should_roundtrip_when_serializing_each_maker_swap_event() {
        use super::super::maker_swap_v2::MakerSwapEvent;
        use common::mm_number::MmNumber;

        let negotiation_data = StoredMakerNegotiationData {
            taker_secret_hash: BytesJson::from(vec![1, 2]),
            taker_coin_htlc_pub: BytesJson::from(vec![3, 4]),
            maker_coin_htlc_pub: BytesJson::from(vec![5, 6]),
            taker_coin_swap_contract: None,
            maker_coin_swap_contract: None,
            taker_payment_locktime: 1000,
            taker_funding_locktime: 2000,
            taker_coin_maker_address: None,
        };

        let events = vec![
            MakerSwapEvent::Initialized {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                maker_payment_trade_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.001")),
                taker_payment_spend_trade_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.002")),
                taker_payment_spend_headroom: MmNumber::from("0.002"),
                maker_payment_trade_fee_reservable: Some(MmNumber::from("0.001")),
            },
            MakerSwapEvent::WaitingForTakerFunding {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                negotiation_data: negotiation_data.clone(),
                maker_payment_trade_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.001")),
            },
            MakerSwapEvent::TakerFundingReceived {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                negotiation_data: negotiation_data.clone(),
                taker_funding: StoredTx::with_fixed_hash(vec![0xAA]),
                maker_payment_trade_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.001")),
                taker_funding_arrived_at: None,
            },
            MakerSwapEvent::MakerPaymentSentFundingSpendGenerated {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                negotiation_data: negotiation_data.clone(),
                maker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
                taker_funding: StoredTx::with_fixed_hash(vec![0xAA]),
                funding_spend_preimage: StoredTxPreimage {
                    preimage: BytesJson::from(vec![0xCC]),
                    signature: BytesJson::from(vec![0xDD]),
                },
                taker_funding_premium: None,
            },
            MakerSwapEvent::MakerPaymentRefundRequired {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                negotiation_data: negotiation_data.clone(),
                maker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
                reason: AbortReason::NegotiationTimeout,
            },
            MakerSwapEvent::MakerPaymentRefunded {
                maker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
                maker_payment_refund: StoredTx::with_fixed_hash(vec![0xEE]),
                reason: AbortReason::NegotiationTimeout,
            },
            MakerSwapEvent::TakerPaymentReceived {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                negotiation_data: negotiation_data.clone(),
                maker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
                taker_payment: StoredTx::with_fixed_hash(vec![0xFF]),
            },
            MakerSwapEvent::TakerPaymentReceivedPreimageSkipped {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                negotiation_data: negotiation_data.clone(),
                maker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
                taker_payment: StoredTx::with_fixed_hash(vec![0xFF]),
            },
            MakerSwapEvent::TakerPaymentSpent {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                maker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
                taker_payment: StoredTx::with_fixed_hash(vec![0xFF]),
                taker_payment_spend: StoredTx::with_fixed_hash(vec![0x11]),
                negotiation_data: negotiation_data.clone(),
            },
            MakerSwapEvent::Aborted {
                reason: AbortReason::InternalError("oops".into()),
            },
            MakerSwapEvent::Completed,
        ];

        for event in &events {
            let json = serde_json::to_string(event).unwrap();
            let back: MakerSwapEvent = serde_json::from_str(&json).unwrap();
            // Verify roundtrip by re-serializing
            let json2 = serde_json::to_string(&back).unwrap();
            assert_eq!(json, json2, "MakerSwapEvent serde roundtrip mismatch");
        }
    }

    #[test]
    fn should_roundtrip_when_serializing_each_taker_swap_event() {
        use super::super::taker_swap_v2::TakerSwapEvent;
        use common::mm_number::MmNumber;

        let negotiation_data = StoredTakerNegotiationData {
            maker_secret_hash: BytesJson::from(vec![1, 2]),
            maker_coin_htlc_pub: BytesJson::from(vec![3, 4]),
            taker_coin_htlc_pub: BytesJson::from(vec![5, 6]),
            maker_coin_swap_contract: None,
            taker_coin_swap_contract: None,
            maker_payment_locktime: 3000,
            taker_coin_address: "Raddress".into(),
        };

        let events = vec![
            TakerSwapEvent::Initialized {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                taker_payment_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.001")),
                maker_payment_spend_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.002")),
                maker_payment_spend_headroom: MmNumber::from("0.002"),
                taker_payment_fee_reservable: Some(MmNumber::from("0.001")),
                taker_premium: MmNumber::from(0),
            },
            TakerSwapEvent::Negotiated {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                negotiation_data: negotiation_data.clone(),
                taker_payment_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.001")),
                maker_payment_spend_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.002")),
            },
            TakerSwapEvent::TakerFundingSent {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                negotiation_data: negotiation_data.clone(),
                taker_funding: StoredTx::with_fixed_hash(vec![0xAA]),
            },
            TakerSwapEvent::TakerFundingRefundRequired {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                negotiation_data: negotiation_data.clone(),
                taker_funding: StoredTx::with_fixed_hash(vec![0xAA]),
                reason: AbortReason::NegotiationTimeout,
            },
            TakerSwapEvent::MakerPaymentAndFundingSpendPreimgReceived {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                negotiation_data: negotiation_data.clone(),
                taker_funding: StoredTx::with_fixed_hash(vec![0xAA]),
                funding_spend_preimage: StoredTxPreimage {
                    preimage: BytesJson::from(vec![0xCC]),
                    signature: BytesJson::from(vec![0xDD]),
                },
                maker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
            },
            TakerSwapEvent::MakerPaymentConfirmed {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                negotiation_data: negotiation_data.clone(),
                taker_funding: StoredTx::with_fixed_hash(vec![0xAA]),
                funding_spend_preimage: StoredTxPreimage {
                    preimage: BytesJson::from(vec![0xCC]),
                    signature: BytesJson::from(vec![0xDD]),
                },
                maker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
            },
            TakerSwapEvent::TakerPaymentSent {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                negotiation_data: negotiation_data.clone(),
                taker_payment: StoredTx::with_fixed_hash(vec![0xEE]),
                maker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
            },
            TakerSwapEvent::TakerPaymentSentPreimageSendingSkipped {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                negotiation_data: negotiation_data.clone(),
                taker_payment: StoredTx::with_fixed_hash(vec![0xEE]),
                maker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
            },
            TakerSwapEvent::TakerPaymentRefundRequired {
                taker_payment: StoredTx::with_fixed_hash(vec![0xEE]),
                negotiation_data: negotiation_data.clone(),
                reason: AbortReason::ConfirmationTimeout("too slow".into()),
            },
            TakerSwapEvent::TakerPaymentSpent {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                taker_payment_spend: StoredTx::with_fixed_hash(vec![0x11]),
                maker_payment: StoredTx::with_fixed_hash(vec![0xBB]),
                negotiation_data: negotiation_data.clone(),
                taker_payment: StoredTx::with_fixed_hash(vec![0xEE]),
            },
            TakerSwapEvent::MakerPaymentSpent {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                maker_payment_spend: StoredTx::with_fixed_hash(vec![0x22]),
                negotiation_data: negotiation_data.clone(),
                taker_payment: StoredTx::with_fixed_hash(vec![0xEE]),
                maker_payment: Some(StoredTx::with_fixed_hash(vec![0xBB])),
                taker_payment_spend: Some(StoredTx::with_fixed_hash(vec![0x11])),
            },
            TakerSwapEvent::TakerFundingRefunded {
                funding_tx: StoredTx::with_fixed_hash(vec![0xAA]),
                funding_tx_refund: StoredTx::with_fixed_hash(vec![0x33]),
                reason: AbortReason::TakerFundingRefundFailed("failed".into()),
            },
            TakerSwapEvent::TakerPaymentRefunded {
                taker_payment: StoredTx::with_fixed_hash(vec![0xEE]),
                taker_payment_refund: StoredTx::with_fixed_hash(vec![0x44]),
                reason: AbortReason::TakerPaymentRefundFailed("failed".into()),
            },
            TakerSwapEvent::Aborted {
                reason: AbortReason::InternalError("oops".into()),
            },
            TakerSwapEvent::Completed,
        ];

        for event in &events {
            let json = serde_json::to_string(event).unwrap();
            let back: TakerSwapEvent = serde_json::from_str(&json).unwrap();
            let json2 = serde_json::to_string(&back).unwrap();
            assert_eq!(json, json2, "TakerSwapEvent serde roundtrip mismatch");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn should_roundtrip_when_serializing_maker_swap_db_repr() {
        use super::super::maker_swap_v2::{MakerSwapDbRepr, MakerSwapEvent, SerializableKeypairBytes};
        use super::super::SwapConfirmationsSettings;
        use common::mm_number::MmNumber;
        use rpc::v1::types::H256 as H256Json;

        let repr = MakerSwapDbRepr {
            maker_coin: "DOC".into(),
            maker_volume: MmNumber::from("10.5"),
            maker_secret: H256Json::from([0xABu8; 32]),
            maker_secret_hash: BytesJson::from(vec![
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20,
            ]),
            secret_hash_algo: crypto::secret_hash_algo::SecretHashAlgo::DHASH160,
            started_at: 1700000000,
            lock_duration: 7200,
            taker_coin: "MARTY".into(),
            taker_volume: MmNumber::from("20.5"),
            taker_premium: MmNumber::from("0.1"),
            dex_fee_amount: MmNumber::from("0.01"),
            dex_fee_burn: MmNumber::from("0.005"),
            conf_settings: SwapConfirmationsSettings {
                maker_coin_confs: 1,
                maker_coin_nota: false,
                taker_coin_confs: 2,
                taker_coin_nota: true,
            },
            uuid: Uuid::new_v4(),
            p2p_keypair: Some(SerializableKeypairBytes(vec![0xDE; 32])),
            events: vec![
                MakerSwapEvent::Initialized {
                    maker_coin_start_block: 100,
                    taker_coin_start_block: 200,
                    maker_payment_trade_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.001")),
                    taker_payment_spend_trade_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.002")),
                    taker_payment_spend_headroom: MmNumber::from("0.002"),
                    maker_payment_trade_fee_reservable: Some(MmNumber::from("0.001")),
                },
                MakerSwapEvent::Completed,
            ],
            taker_p2p_pub: BytesJson::from(vec![0x02; 33]),
            swap_version: 2,
        };

        let json = serde_json::to_string(&repr).unwrap();
        let back: MakerSwapDbRepr = serde_json::from_str(&json).unwrap();
        assert_eq!(back.maker_coin, "DOC");
        assert_eq!(back.taker_coin, "MARTY");
        assert_eq!(back.uuid, repr.uuid);
        assert_eq!(back.events.len(), 2);
        assert_eq!(back.swap_version, 2);
        assert!(back.conf_settings.taker_coin_nota);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn should_roundtrip_when_serializing_taker_swap_db_repr() {
        use super::super::taker_swap_v2::{TakerSwapDbRepr, TakerSwapEvent};
        use super::super::SwapConfirmationsSettings;
        use common::mm_number::MmNumber;
        use rpc::v1::types::H256 as H256Json;

        let repr = TakerSwapDbRepr {
            maker_coin: "DOC".into(),
            maker_volume: MmNumber::from("10.5"),
            taker_secret: H256Json::from([0xCDu8; 32]),
            taker_secret_hash: BytesJson::from(vec![
                1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20,
            ]),
            secret_hash_algo: crypto::secret_hash_algo::SecretHashAlgo::SHA256,
            started_at: 1700000000,
            lock_duration: 7200,
            taker_coin: "MARTY".into(),
            taker_volume: MmNumber::from("20.5"),
            taker_premium: MmNumber::from("0.1"),
            dex_fee_amount: MmNumber::from("0.01"),
            dex_fee_burn: MmNumber::from("0.005"),
            conf_settings: SwapConfirmationsSettings {
                maker_coin_confs: 3,
                maker_coin_nota: true,
                taker_coin_confs: 1,
                taker_coin_nota: false,
            },
            uuid: Uuid::new_v4(),
            p2p_keypair: None,
            events: vec![
                TakerSwapEvent::Initialized {
                    maker_coin_start_block: 100,
                    taker_coin_start_block: 200,
                    taker_payment_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.001")),
                    maker_payment_spend_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.002")),
                    maker_payment_spend_headroom: MmNumber::from("0.002"),
                    taker_payment_fee_reservable: Some(MmNumber::from("0.001")),
                    taker_premium: MmNumber::from(0),
                },
                TakerSwapEvent::Completed,
            ],
            maker_p2p_pub: BytesJson::from(vec![0x03; 33]),
            swap_version: 2,
        };

        let json = serde_json::to_string(&repr).unwrap();
        let back: TakerSwapDbRepr = serde_json::from_str(&json).unwrap();
        assert_eq!(back.maker_coin, "DOC");
        assert_eq!(back.taker_coin, "MARTY");
        assert_eq!(back.uuid, repr.uuid);
        assert_eq!(back.events.len(), 2);
        assert_eq!(back.swap_version, 2);
        assert!(back.conf_settings.maker_coin_nota);
    }

    #[test]
    fn should_use_stable_discriminants_when_encoding_swap_v2_type() {
        assert_eq!(SwapV2Type::MakerV2 as u8, 1);
        assert_eq!(SwapV2Type::TakerV2 as u8, 2);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn should_carry_fields_when_constructing_active_swap_info() {
        let uuid = Uuid::new_v4();
        let info = ActiveSwapV2Info {
            uuid,
            maker_coin: "DOC".into(),
            taker_coin: "MARTY".into(),
            swap_type: SwapV2Type::MakerV2,
        };
        assert_eq!(info.uuid, uuid);
        assert_eq!(info.maker_coin, "DOC");
        assert_eq!(info.taker_coin, "MARTY");
        assert_eq!(info.swap_type, SwapV2Type::MakerV2);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn should_append_when_calling_add_event_on_db_repr() {
        use super::super::maker_swap_v2::{MakerSwapDbRepr, MakerSwapEvent};
        use super::super::SwapConfirmationsSettings;
        use common::mm_number::MmNumber;
        use mm2_state_machine::storable_state_machine::StateMachineDbRepr;
        use rpc::v1::types::H256 as H256Json;

        let mut repr = MakerSwapDbRepr {
            maker_coin: "DOC".into(),
            maker_volume: MmNumber::from("1"),
            maker_secret: H256Json::from([0u8; 32]),
            maker_secret_hash: BytesJson::from(vec![0u8; 20]),
            secret_hash_algo: crypto::secret_hash_algo::SecretHashAlgo::DHASH160,
            started_at: 0,
            lock_duration: 3600,
            taker_coin: "MARTY".into(),
            taker_volume: MmNumber::from("1"),
            taker_premium: MmNumber::from("0"),
            dex_fee_amount: MmNumber::from("0"),
            dex_fee_burn: MmNumber::from("0"),
            conf_settings: SwapConfirmationsSettings {
                maker_coin_confs: 1,
                maker_coin_nota: false,
                taker_coin_confs: 1,
                taker_coin_nota: false,
            },
            uuid: Uuid::new_v4(),
            p2p_keypair: None,
            events: vec![],
            taker_p2p_pub: BytesJson::from(vec![0u8; 33]),
            swap_version: 2,
        };

        assert_eq!(repr.events.len(), 0);

        repr.add_event(MakerSwapEvent::Initialized {
            maker_coin_start_block: 1,
            taker_coin_start_block: 2,
            maker_payment_trade_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.001")),
            taker_payment_spend_trade_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.002")),
            taker_payment_spend_headroom: MmNumber::from("0.002"),
            maker_payment_trade_fee_reservable: Some(MmNumber::from("0.001")),
        });
        assert_eq!(repr.events.len(), 1);

        repr.add_event(MakerSwapEvent::Completed);
        assert_eq!(repr.events.len(), 2);
    }

    // Native-only DB integration tests --------------------------------------

    #[cfg(not(target_arch = "wasm32"))]
    mod db_tests {
        use super::super::super::maker_swap_v2::{MakerSwapDbRepr, MakerSwapEvent, SerializableKeypairBytes};
        use super::super::super::taker_swap_v2::{TakerSwapDbRepr, TakerSwapEvent};
        use super::super::super::{SwapConfirmationsSettings, MAKER_SWAP_V2_TYPE, TAKER_SWAP_V2_TYPE};
        use super::super::*;
        use common::block_on;
        use common::mm_number::MmNumber;
        use db_common::sqlite::rusqlite::Connection;
        use mm2_core::mm_ctx::MmCtxBuilder;
        use mm2_state_machine::storable_state_machine::StateMachineStorage;
        use rpc::v1::types::H256 as H256Json;
        use std::sync::{Arc, Mutex};
        use uuid::Uuid;

        /// Create an MmArc with an in-memory SQLite DB, fully migrated.
        fn setup_test_ctx() -> mm2_core::mm_ctx::MmArc {
            let ctx = MmCtxBuilder::default().into_mm_arc();
            let conn = Connection::open_in_memory().unwrap();
            let _ = ctx.sqlite_connection.pin(Arc::new(Mutex::new(conn)));
            // Run init + migrations to create schema with V2 columns
            block_on(crate::mm2::database::init_and_migrate_db(&ctx)).unwrap();
            ctx
        }

        fn sample_maker_repr(uuid: Uuid) -> MakerSwapDbRepr {
            MakerSwapDbRepr {
                maker_coin: "DOC".into(),
                maker_volume: MmNumber::from("10"),
                maker_secret: H256Json::from([0xABu8; 32]),
                // The stored hash matches the stored secret (CRD ch.52 §52.10A item 7.2).
                maker_secret_hash: BytesJson::from(
                    crypto::secret_hash_algo::SecretHashAlgo::DHASH160.hash_secret(&[0xABu8; 32]),
                ),
                secret_hash_algo: crypto::secret_hash_algo::SecretHashAlgo::DHASH160,
                started_at: 1700000000,
                lock_duration: 7200,
                taker_coin: "MARTY".into(),
                taker_volume: MmNumber::from("20"),
                taker_premium: MmNumber::from("0.1"),
                dex_fee_amount: MmNumber::from("0.01"),
                dex_fee_burn: MmNumber::from("0.005"),
                conf_settings: SwapConfirmationsSettings {
                    maker_coin_confs: 1,
                    maker_coin_nota: false,
                    taker_coin_confs: 2,
                    taker_coin_nota: true,
                },
                uuid,
                p2p_keypair: Some(SerializableKeypairBytes(vec![0xDE; 32])),
                events: vec![],
                // A valid point (CRD ch.52 §52.10A item 7.6): the generator of secp256k1.
                taker_p2p_pub: BytesJson::from(VALID_POINT.to_vec()),
                swap_version: 2,
            }
        }

        /// The compressed generator point of secp256k1.
        const VALID_POINT: [u8; 33] = [
            0x02, 0x79, 0xbe, 0x66, 0x7e, 0xf9, 0xdc, 0xbb, 0xac, 0x55, 0xa0, 0x62, 0x95, 0xce, 0x87, 0x0b, 0x07, 0x02,
            0x9b, 0xfc, 0xdb, 0x2d, 0xce, 0x28, 0xd9, 0x59, 0xf2, 0x81, 0x5b, 0x16, 0xf8, 0x17, 0x98,
        ];

        fn sample_taker_repr(uuid: Uuid) -> TakerSwapDbRepr {
            TakerSwapDbRepr {
                maker_coin: "DOC".into(),
                maker_volume: MmNumber::from("10"),
                taker_secret: H256Json::from([0xCDu8; 32]),
                // The stored hash matches the stored secret (CRD ch.52 §52.10A item 7.2).
                taker_secret_hash: BytesJson::from(
                    crypto::secret_hash_algo::SecretHashAlgo::SHA256.hash_secret(&[0xCDu8; 32]),
                ),
                secret_hash_algo: crypto::secret_hash_algo::SecretHashAlgo::SHA256,
                started_at: 1700000000,
                lock_duration: 7200,
                taker_coin: "MARTY".into(),
                taker_volume: MmNumber::from("20"),
                taker_premium: MmNumber::from("0.1"),
                dex_fee_amount: MmNumber::from("0.01"),
                dex_fee_burn: MmNumber::from("0.005"),
                conf_settings: SwapConfirmationsSettings {
                    maker_coin_confs: 3,
                    maker_coin_nota: true,
                    taker_coin_confs: 1,
                    taker_coin_nota: false,
                },
                uuid,
                p2p_keypair: None,
                events: vec![],
                maker_p2p_pub: BytesJson::from(VALID_POINT.to_vec()),
                swap_version: 2,
            }
        }

        /// CRD ch.21 R-D1, R21.B3: TRON has V1 swaps only. With TRON swaps on, an unfinished saved legacy swap whose
        /// maker or taker coin is a TRON coin (by the coins-config protocol) is resumed at startup and its coins
        /// are asked for, while an unfinished saved version-2 swap that names a TRON coin is not resumed, in either
        /// v2 storage: its record stays as it was, unfinished, and its coins are not asked for. An unrelated
        /// unfinished swap is still kick-started.
        #[test]
        fn saved_v2_swaps_with_a_tron_coin_are_not_resumed_at_startup() {
            use crate::mm2::lp_swap::maker_swap::{MakerSavedSwap, MakerSwapEvent as LegacyMakerEvent};
            use crate::mm2::lp_swap::saved_swap::{SavedSwap, SavedSwapIo};
            use crate::mm2::lp_swap::{my_swaps_dir, swap_kick_starts, tron_swap_skip_message,
                                      tron_v2_swap_skip_message};
            use std::collections::HashSet;

            const { assert!(coins::TRON_SWAPS_AVAILABLE) };
            let dbdir = std::env::temp_dir().join(format!("kdf-tron-saved-swaps-{}", Uuid::new_v4()));
            let ctx = MmCtxBuilder::default()
                .with_conf(serde_json::json!({
                    "dbdir": dbdir.to_str().unwrap(),
                    "coins": [
                        { "coin": "DOC", "asset": "DOC", "mm2": 1, "protocol": { "type": "UTXO" } },
                        { "coin": "MARTY", "asset": "MARTY", "mm2": 1, "protocol": { "type": "UTXO" } },
                        { "coin": "TRX", "mm2": 1, "wallet_only": false,
                          "protocol": { "type": "TRX", "protocol_data": { "network": "Mainnet" } } },
                        { "coin": "USDT-TRC20", "mm2": 1, "decimals": 6, "protocol": { "type": "TRC20",
                          "protocol_data": { "platform": "TRX",
                                             "contract_address": "TR7NHqjeKQxGTCi8q8ZY4pL8otSzgjLj6t" } } },
                    ],
                }))
                .into_mm_arc();
            let conn = Connection::open_in_memory().unwrap();
            let _ = ctx.sqlite_connection.pin(Arc::new(Mutex::new(conn)));
            block_on(crate::mm2::database::init_and_migrate_db(&ctx)).unwrap();
            std::fs::create_dir_all(my_swaps_dir(&ctx)).unwrap();

            // An unfinished legacy maker swap: the saved log holds the `Started` event only.
            let legacy = |maker_coin: &str, taker_coin: &str| {
                let mut swap = MakerSavedSwap::new(&MmNumber::from("1"), &MmNumber::from("1"));
                swap.uuid = Uuid::new_v4();
                swap.events.truncate(1);
                match &mut swap.events[0].event {
                    LegacyMakerEvent::Started(data) => {
                        data.maker_coin = maker_coin.to_owned();
                        data.taker_coin = taker_coin.to_owned();
                        data.uuid = swap.uuid;
                    },
                    _ => panic!("the first event of the sample is Started"),
                }
                let saved = SavedSwap::from(swap);
                assert!(!saved.is_finished());
                block_on(saved.save_to_db(&ctx)).unwrap();
                *saved.uuid()
            };
            let legacy_tron = legacy("DOC", "TRX");
            let legacy_plain = legacy("DOC", "MARTY");

            let mut maker_storage = MakerSwapStorage::new(ctx.clone());
            let (v2_maker_tron, v2_maker_plain) = (Uuid::new_v4(), Uuid::new_v4());
            let mut repr = sample_maker_repr(v2_maker_tron);
            repr.maker_coin = "USDT-TRC20".into();
            block_on(maker_storage.store_repr(v2_maker_tron, repr)).unwrap();
            block_on(maker_storage.store_repr(v2_maker_plain, sample_maker_repr(v2_maker_plain))).unwrap();

            let mut taker_storage = TakerSwapStorage::new(ctx.clone());
            let v2_taker_tron = Uuid::new_v4();
            let mut repr = sample_taker_repr(v2_taker_tron);
            repr.taker_coin = "TRX".into();
            block_on(taker_storage.store_repr(v2_taker_tron, repr)).unwrap();

            let needed = block_on(swap_kick_starts(ctx.clone())).unwrap();

            // The coins to enable come from the swaps that are resumed: the legacy TRON swap is one of them, and no
            // coin of a version-2 TRON swap is among them (the plain version-2 swap names DOC and MARTY).
            assert_eq!(
                needed,
                ["DOC", "MARTY", "TRX"]
                    .iter()
                    .map(|c| c.to_string())
                    .collect::<HashSet<_>>()
            );

            // The skipped records are untouched and still unfinished.
            let unfinished: HashSet<Uuid> = block_on(maker_storage.get_unfinished()).unwrap().into_iter().collect();
            assert!(unfinished.contains(&v2_maker_tron) && unfinished.contains(&v2_maker_plain));
            assert_eq!(
                block_on(maker_storage.get_repr(v2_maker_tron)).unwrap().maker_coin,
                "USDT-TRC20"
            );
            assert_eq!(block_on(taker_storage.get_unfinished()).unwrap(), vec![v2_taker_tron]);

            // The version-2 gate names the swap and the reason, whatever the switch says; a swap without a TRON coin
            // gets none.
            assert_eq!(
                tron_v2_swap_skip_message(&ctx, &v2_maker_tron, "USDT-TRC20", "MARTY").unwrap(),
                format!(
                    "Not resuming saved swap {v2_maker_tron} (USDT-TRC20/MARTY): TRON has no version-2 swap; the \
                     saved swap is kept"
                )
            );
            assert!(tron_v2_swap_skip_message(&ctx, &v2_taker_tron, "DOC", "TRX").is_some());
            assert!(tron_v2_swap_skip_message(&ctx, &legacy_plain, "DOC", "MARTY").is_none());
            // The legacy gate lets every legacy swap through while TRON swaps are on.
            assert!(tron_swap_skip_message(&ctx, &legacy_tron, "DOC", "TRX").is_none());
            assert!(tron_swap_skip_message(&ctx, &legacy_plain, "DOC", "MARTY").is_none());
        }

        /// How a kick-start of a version-two swap ends in the tests of the chain places.
        #[derive(Clone, Copy, Debug)]
        enum KickStartEnd {
            /// The swap is an NFT swap: it is not resumed.
            NftSwapParked,
            /// The taker coin has no version-two kick-start.
            UnsupportedPair,
            /// The record holds no event, so the state machine cannot be recreated.
            NotRecreated,
            /// The swap's lock is held elsewhere.
            Locked,
            /// The run stops after the state machine took its places: the counterparty's key in the record is unusable.
            StoppedAfterStart,
        }

        /// Kick-starts a version-two swap whose places a coin's check entered into the ledgers before, so that the
        /// kick-start ends as `end` says, and returns what is reserved then on the maker and the taker coin.
        /// `held_by_another_run` notes another run in this process as the holder of the places.
        fn reserved_after_v2_kick_start(is_maker: bool, end: KickStartEnd, held_by_another_run: bool) -> (u64, u64) {
            use crate::mm2::lp_swap::chain_places::chain_places_tests::{coins_with_entered_places,
                                                                        node_with_swaps_dir, reserved};
            let ctx = node_with_swaps_dir();
            let conn = Connection::open_in_memory().unwrap();
            let _ = ctx.sqlite_connection.pin(Arc::new(Mutex::new(conn)));
            block_on(crate::mm2::database::init_and_migrate_db(&ctx)).unwrap();
            let uuid = Uuid::new_v4();
            let (maker_coin, taker_coin) = coins_with_entered_places(&ctx, uuid, is_maker);
            if held_by_another_run {
                assert!(hold_places_of_resumed_swap(&ctx, uuid, &maker_coin, &taker_coin));
            }
            let coins_ctx = coins::CoinsContext::from_ctx(&ctx).unwrap();
            block_on(coins_ctx.add_coin(maker_coin.clone())).unwrap();
            let active_taker_coin = match end {
                KickStartEnd::UnsupportedPair => MmCoinEnum::Test(coins::TestCoin::new("T")),
                _ => taker_coin.clone(),
            };
            block_on(coins_ctx.add_coin(active_taker_coin)).unwrap();
            let _lock = match end {
                KickStartEnd::Locked => {
                    // The one wait of CRD ch.52 R6 is shortened, so the retry finds the lock still held.
                    use mocktopus::mocking::{MockResult, Mockable};
                    v2_lock_retry_wait.mock_safe(|_| MockResult::Return(0.));
                    block_on(SwapLock::lock(&ctx, uuid, 40.)).unwrap()
                },
                _ => None,
            };
            let swap_version = match end {
                KickStartEnd::NftSwapParked => NFT_SWAP_V2_VERSION,
                _ => 2,
            };
            let has_events = !matches!(end, KickStartEnd::NotRecreated);
            let other_pubkey = match end {
                KickStartEnd::StoppedAfterStart => BytesJson::from(vec![0u8; 33]),
                _ => BytesJson::from(vec![0x02; 33]),
            };

            let run = || {
                if is_maker {
                    let mut repr = sample_maker_repr(uuid);
                    (repr.maker_coin, repr.taker_coin) = ("M".into(), "T".into());
                    repr.swap_version = swap_version;
                    repr.taker_p2p_pub = other_pubkey;
                    if has_events {
                        repr.events.push(MakerSwapEvent::Initialized {
                            maker_coin_start_block: 1,
                            taker_coin_start_block: 2,
                            maker_payment_trade_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.001")),
                            taker_payment_spend_trade_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.002")),
                            taker_payment_spend_headroom: MmNumber::from("0.002"),
                            maker_payment_trade_fee_reservable: Some(MmNumber::from("0.001")),
                        });
                    }
                    let storage = MakerSwapStorage::new(ctx.clone());
                    block_on(swap_kickstart_handler_for_maker(ctx.clone(), repr, storage, uuid));
                } else {
                    let mut repr = sample_taker_repr(uuid);
                    (repr.maker_coin, repr.taker_coin) = ("M".into(), "T".into());
                    repr.swap_version = swap_version;
                    repr.maker_p2p_pub = other_pubkey;
                    if has_events {
                        repr.events.push(TakerSwapEvent::Initialized {
                            maker_coin_start_block: 1,
                            taker_coin_start_block: 2,
                            taker_payment_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.001")),
                            maker_payment_spend_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.002")),
                            maker_payment_spend_headroom: MmNumber::from("0.002"),
                            taker_payment_fee_reservable: Some(MmNumber::from("0.001")),
                            taker_premium: MmNumber::from(0),
                        });
                    }
                    let storage = TakerSwapStorage::new(ctx.clone());
                    block_on(swap_kickstart_handler_for_taker(ctx.clone(), repr, storage, uuid));
                }
            };
            // The start of a run with an unusable counterparty key panics after the state machine took its places,
            // before its inbox and its entry among the active swaps (the order of CRD ch.52 R5); its thread ends there,
            // as in a node.
            let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
            let started = matches!(end, KickStartEnd::StoppedAfterStart);
            assert_eq!(ended.is_err(), started, "{end:?}");
            let swap_ctx = crate::mm2::lp_swap::SwapsContext::from_ctx(&ctx).unwrap();
            assert!(swap_ctx.active_swaps_v2_snapshot().is_empty(), "{end:?}");
            (reserved(&maker_coin), reserved(&taker_coin))
        }

        /// Every end of the kick-start of a version-two swap releases the swap's places, those a coin's check entered
        /// before the state machine took them included.
        #[test]
        fn a_v2_kick_start_releases_the_places_a_check_entered_whatever_its_end() {
            for is_maker in [true, false] {
                for end in [
                    KickStartEnd::NftSwapParked,
                    KickStartEnd::NotRecreated,
                    KickStartEnd::Locked,
                    KickStartEnd::StoppedAfterStart,
                ] {
                    assert_eq!(
                        reserved_after_v2_kick_start(is_maker, end, false),
                        (0, 0),
                        "is_maker: {is_maker}, {end:?}"
                    );
                }
                // The taker coin of this case is a coin without a ledger; the entry of the coin `T` is not its own.
                assert_eq!(
                    reserved_after_v2_kick_start(is_maker, KickStartEnd::UnsupportedPair, false).0,
                    0,
                    "is_maker: {is_maker}"
                );
            }
        }

        /// A kick-start that cannot take the lock because another run in this process has it releases nothing.
        #[test]
        fn a_v2_kick_start_leaves_the_places_another_run_holds() {
            assert_eq!(reserved_after_v2_kick_start(true, KickStartEnd::Locked, true), (1, 1));
            assert_eq!(reserved_after_v2_kick_start(false, KickStartEnd::Locked, true), (1, 2));
        }

        /// CRD ch.18 and ch.36 beta notes: a swap that has already started still completes or is recovered. Only
        /// TRON's saved swaps are skipped at startup while their swaps are off; a saved swap that names a Tendermint
        /// coin is resumed although `coins::TENDERMINT_SWAPS_AVAILABLE` is `false`, so `tron_swap_skip_message`
        /// gives no skip line for a Tendermint pair or a Tendermint/UTXO pair.
        #[test]
        fn a_saved_swap_with_a_tendermint_coin_is_resumed_while_tendermint_swaps_are_off() {
            use crate::mm2::lp_swap::tron_swap_skip_message;

            const { assert!(!coins::TENDERMINT_SWAPS_AVAILABLE) };
            let ctx = MmCtxBuilder::default()
                .with_conf(serde_json::json!({
                    "coins": [
                        { "coin": "DOC", "asset": "DOC", "mm2": 1, "protocol": { "type": "UTXO" } },
                        { "coin": "IRIS", "mm2": 1, "protocol": { "type": "TENDERMINT", "protocol_data": {
                            "decimals": 6, "denom": "uiris", "account_prefix": "iaa", "chain_id": "irishub-1" } } },
                        { "coin": "IRIS-NYAN", "mm2": 1, "protocol": { "type": "TENDERMINTTOKEN",
                            "protocol_data": { "platform": "IRIS", "decimals": 6, "denom": "nyan" } } },
                    ],
                }))
                .into_mm_arc();
            let uuid = Uuid::new_v4();
            assert!(tron_swap_skip_message(&ctx, &uuid, "IRIS", "IRIS-NYAN").is_none());
            assert!(tron_swap_skip_message(&ctx, &uuid, "IRIS-NYAN", "IRIS").is_none());
            assert!(tron_swap_skip_message(&ctx, &uuid, "IRIS", "DOC").is_none());
            assert!(tron_swap_skip_message(&ctx, &uuid, "DOC", "IRIS-NYAN").is_none());
        }

        #[test]
        fn should_handle_full_lifecycle_when_using_maker_swap_storage() {
            let ctx = setup_test_ctx();
            let uuid = Uuid::new_v4();
            let repr = sample_maker_repr(uuid);

            let mut storage = MakerSwapStorage::new(ctx.clone());

            // Initially no record
            assert!(!block_on(storage.has_record_for(&uuid)).unwrap());

            // Store repr
            block_on(storage.store_repr(uuid, repr.clone())).unwrap();

            // Now has record
            assert!(block_on(storage.has_record_for(&uuid)).unwrap());

            // get_repr roundtrip — verify core fields
            let loaded: MakerSwapDbRepr = block_on(storage.get_repr(uuid)).unwrap();
            assert_eq!(loaded.maker_coin, "DOC");
            assert_eq!(loaded.taker_coin, "MARTY");
            assert_eq!(loaded.started_at, 1700000000);
            assert_eq!(loaded.lock_duration, 7200);
            assert_eq!(loaded.swap_version, 2);
            assert_eq!(loaded.events.len(), 0);

            // Append events
            let event1 = MakerSwapEvent::Initialized {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                maker_payment_trade_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.001")),
                taker_payment_spend_trade_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.002")),
                taker_payment_spend_headroom: MmNumber::from("0.002"),
                maker_payment_trade_fee_reservable: Some(MmNumber::from("0.001")),
            };
            block_on(storage.store_event(uuid, event1)).unwrap();

            let event2 = MakerSwapEvent::Completed;
            block_on(storage.store_event(uuid, event2)).unwrap();

            // Read events back
            let events: Vec<MakerSwapEvent> = read_swap_v2_events(&ctx, &uuid).unwrap();
            assert_eq!(events.len(), 2);
            // Verify first event
            match &events[0] {
                MakerSwapEvent::Initialized {
                    maker_coin_start_block,
                    taker_coin_start_block,
                    ..
                } => {
                    assert_eq!(*maker_coin_start_block, 100);
                    assert_eq!(*taker_coin_start_block, 200);
                },
                _ => panic!("Expected Initialized event"),
            }
            match &events[1] {
                MakerSwapEvent::Completed => {},
                _ => panic!("Expected Completed event"),
            }

            // Swap type
            assert_eq!(get_swap_type(&ctx, &uuid).unwrap(), MAKER_SWAP_V2_TYPE);

            // Unfinished list
            let unfinished = block_on(storage.get_unfinished()).unwrap();
            assert!(unfinished.contains(&uuid));

            // Mark finished
            block_on(storage.mark_finished(uuid)).unwrap();

            // No longer in unfinished
            let unfinished = block_on(storage.get_unfinished()).unwrap();
            assert!(!unfinished.contains(&uuid));
        }

        #[test]
        fn should_handle_full_lifecycle_when_using_taker_swap_storage() {
            let ctx = setup_test_ctx();
            let uuid = Uuid::new_v4();
            let repr = sample_taker_repr(uuid);

            let mut storage = TakerSwapStorage::new(ctx.clone());

            assert!(!block_on(storage.has_record_for(&uuid)).unwrap());

            block_on(storage.store_repr(uuid, repr.clone())).unwrap();
            assert!(block_on(storage.has_record_for(&uuid)).unwrap());

            let loaded: TakerSwapDbRepr = block_on(storage.get_repr(uuid)).unwrap();
            assert_eq!(loaded.maker_coin, "DOC");
            assert_eq!(loaded.taker_coin, "MARTY");
            assert_eq!(loaded.started_at, 1700000000);
            assert_eq!(loaded.swap_version, 2);

            // Append events
            let event1 = TakerSwapEvent::Initialized {
                maker_coin_start_block: 100,
                taker_coin_start_block: 200,
                taker_payment_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.001")),
                maker_payment_spend_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.002")),
                maker_payment_spend_headroom: MmNumber::from("0.002"),
                taker_payment_fee_reservable: Some(MmNumber::from("0.001")),
                taker_premium: MmNumber::from(0),
            };
            block_on(storage.store_event(uuid, event1)).unwrap();

            let event2 = TakerSwapEvent::Completed;
            block_on(storage.store_event(uuid, event2)).unwrap();

            let events: Vec<TakerSwapEvent> = read_swap_v2_events(&ctx, &uuid).unwrap();
            assert_eq!(events.len(), 2);

            assert_eq!(get_swap_type(&ctx, &uuid).unwrap(), TAKER_SWAP_V2_TYPE);

            let unfinished = block_on(storage.get_unfinished()).unwrap();
            assert!(unfinished.contains(&uuid));

            block_on(storage.mark_finished(uuid)).unwrap();
            let unfinished = block_on(storage.get_unfinished()).unwrap();
            assert!(!unfinished.contains(&uuid));
        }

        #[test]
        fn should_track_per_role_when_querying_unfinished_swaps() {
            let ctx = setup_test_ctx();
            let mut maker_storage = MakerSwapStorage::new(ctx.clone());
            let mut taker_storage = TakerSwapStorage::new(ctx.clone());

            let maker_uuid1 = Uuid::new_v4();
            let maker_uuid2 = Uuid::new_v4();
            let taker_uuid1 = Uuid::new_v4();

            block_on(maker_storage.store_repr(maker_uuid1, sample_maker_repr(maker_uuid1))).unwrap();
            block_on(maker_storage.store_repr(maker_uuid2, sample_maker_repr(maker_uuid2))).unwrap();
            block_on(taker_storage.store_repr(taker_uuid1, sample_taker_repr(taker_uuid1))).unwrap();

            // All maker swaps unfinished
            let maker_unfinished = block_on(maker_storage.get_unfinished()).unwrap();
            assert_eq!(maker_unfinished.len(), 2);
            assert!(maker_unfinished.contains(&maker_uuid1));
            assert!(maker_unfinished.contains(&maker_uuid2));

            // Taker unfinished
            let taker_unfinished = block_on(taker_storage.get_unfinished()).unwrap();
            assert_eq!(taker_unfinished.len(), 1);
            assert!(taker_unfinished.contains(&taker_uuid1));

            // Finish one maker swap
            block_on(maker_storage.mark_finished(maker_uuid1)).unwrap();
            let maker_unfinished = block_on(maker_storage.get_unfinished()).unwrap();
            assert_eq!(maker_unfinished.len(), 1);
            assert!(maker_unfinished.contains(&maker_uuid2));

            // Taker unfinished unchanged
            let taker_unfinished = block_on(taker_storage.get_unfinished()).unwrap();
            assert_eq!(taker_unfinished.len(), 1);
        }

        #[test]
        fn should_return_role_when_dispatching_via_get_swap_type() {
            let ctx = setup_test_ctx();
            let maker_uuid = Uuid::new_v4();
            let taker_uuid = Uuid::new_v4();

            let mut maker_storage = MakerSwapStorage::new(ctx.clone());
            let mut taker_storage = TakerSwapStorage::new(ctx.clone());

            block_on(maker_storage.store_repr(maker_uuid, sample_maker_repr(maker_uuid))).unwrap();
            block_on(taker_storage.store_repr(taker_uuid, sample_taker_repr(taker_uuid))).unwrap();

            assert_eq!(get_swap_type(&ctx, &maker_uuid).unwrap(), MAKER_SWAP_V2_TYPE);
            assert_eq!(get_swap_type(&ctx, &taker_uuid).unwrap(), TAKER_SWAP_V2_TYPE);

            // Non-existent UUID should error
            let missing = Uuid::new_v4();
            assert!(get_swap_type(&ctx, &missing).is_err());
        }

        #[test]
        fn should_preserve_order_when_appending_multiple_events() {
            let ctx = setup_test_ctx();
            let uuid = Uuid::new_v4();
            let mut storage = MakerSwapStorage::new(ctx.clone());

            block_on(storage.store_repr(uuid, sample_maker_repr(uuid))).unwrap();

            let negotiation_data = StoredMakerNegotiationData {
                taker_secret_hash: BytesJson::from(vec![1, 2]),
                taker_coin_htlc_pub: BytesJson::from(vec![3, 4]),
                maker_coin_htlc_pub: BytesJson::from(vec![5, 6]),
                taker_coin_swap_contract: None,
                maker_coin_swap_contract: None,
                taker_payment_locktime: 1000,
                taker_funding_locktime: 2000,
                taker_coin_maker_address: None,
            };

            // Append a sequence of events matching the happy path
            let events_to_store = vec![
                MakerSwapEvent::Initialized {
                    maker_coin_start_block: 100,
                    taker_coin_start_block: 200,
                    maker_payment_trade_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.001")),
                    taker_payment_spend_trade_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.002")),
                    taker_payment_spend_headroom: MmNumber::from("0.002"),
                    maker_payment_trade_fee_reservable: Some(MmNumber::from("0.001")),
                },
                MakerSwapEvent::WaitingForTakerFunding {
                    maker_coin_start_block: 100,
                    taker_coin_start_block: 200,
                    negotiation_data: negotiation_data.clone(),
                    maker_payment_trade_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.001")),
                },
                MakerSwapEvent::TakerFundingReceived {
                    maker_coin_start_block: 100,
                    taker_coin_start_block: 200,
                    negotiation_data: negotiation_data.clone(),
                    taker_funding: StoredTx::with_fixed_hash(vec![0xAA]),
                    maker_payment_trade_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.001")),
                    taker_funding_arrived_at: None,
                },
                MakerSwapEvent::Completed,
            ];

            for event in &events_to_store {
                block_on(storage.store_event(uuid, event.clone())).unwrap();
            }

            let loaded_events: Vec<MakerSwapEvent> = read_swap_v2_events(&ctx, &uuid).unwrap();
            assert_eq!(loaded_events.len(), 4);

            // Verify order by checking discriminants
            assert!(matches!(loaded_events[0], MakerSwapEvent::Initialized { .. }));
            assert!(matches!(
                loaded_events[1],
                MakerSwapEvent::WaitingForTakerFunding { .. }
            ));
            assert!(matches!(loaded_events[2], MakerSwapEvent::TakerFundingReceived { .. }));
            assert!(matches!(loaded_events[3], MakerSwapEvent::Completed));
        }

        #[test]
        fn should_include_events_when_loading_maker_repr_from_db() {
            let ctx = setup_test_ctx();
            let uuid = Uuid::new_v4();
            let mut storage = MakerSwapStorage::new(ctx.clone());

            block_on(storage.store_repr(uuid, sample_maker_repr(uuid))).unwrap();

            // Store events
            block_on(storage.store_event(uuid, MakerSwapEvent::Initialized {
                maker_coin_start_block: 42,
                taker_coin_start_block: 84,
                maker_payment_trade_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.001")),
                taker_payment_spend_trade_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.002")),
                taker_payment_spend_headroom: MmNumber::from("0.002"),
                maker_payment_trade_fee_reservable: Some(MmNumber::from("0.001")),
            }))
            .unwrap();

            // get_repr should include the events
            let loaded: MakerSwapDbRepr = block_on(storage.get_repr(uuid)).unwrap();
            assert_eq!(loaded.events.len(), 1);
            match &loaded.events[0] {
                MakerSwapEvent::Initialized {
                    maker_coin_start_block, ..
                } => assert_eq!(*maker_coin_start_block, 42),
                _ => panic!("Expected Initialized"),
            }

            // Verify numeric fields survived the roundtrip
            assert_eq!(loaded.maker_volume, MmNumber::from("10"));
            assert_eq!(loaded.taker_volume, MmNumber::from("20"));
            assert_eq!(loaded.taker_premium, MmNumber::from("0.1"));
            assert_eq!(loaded.dex_fee_amount, MmNumber::from("0.01"));
            assert_eq!(loaded.dex_fee_burn, MmNumber::from("0.005"));
        }

        #[test]
        fn should_include_events_when_loading_taker_repr_from_db() {
            let ctx = setup_test_ctx();
            let uuid = Uuid::new_v4();
            let mut storage = TakerSwapStorage::new(ctx.clone());

            block_on(storage.store_repr(uuid, sample_taker_repr(uuid))).unwrap();

            block_on(storage.store_event(uuid, TakerSwapEvent::Initialized {
                maker_coin_start_block: 42,
                taker_coin_start_block: 84,
                taker_payment_fee: StoredTradeFee::of_coin("TAKER", MmNumber::from("0.001")),
                maker_payment_spend_fee: StoredTradeFee::of_coin("MAKER", MmNumber::from("0.002")),
                maker_payment_spend_headroom: MmNumber::from("0.002"),
                taker_payment_fee_reservable: Some(MmNumber::from("0.001")),
                taker_premium: MmNumber::from(0),
            }))
            .unwrap();

            let loaded: TakerSwapDbRepr = block_on(storage.get_repr(uuid)).unwrap();
            assert_eq!(loaded.events.len(), 1);
            match &loaded.events[0] {
                TakerSwapEvent::Initialized {
                    maker_coin_start_block, ..
                } => assert_eq!(*maker_coin_start_block, 42),
                _ => panic!("Expected Initialized"),
            }
            assert_eq!(loaded.maker_volume, MmNumber::from("10"));
            assert_eq!(loaded.taker_volume, MmNumber::from("20"));
        }

        #[test]
        fn should_roundtrip_conf_settings_when_persisting_via_db() {
            let ctx = setup_test_ctx();
            let uuid = Uuid::new_v4();
            let mut storage = MakerSwapStorage::new(ctx.clone());

            let mut repr = sample_maker_repr(uuid);
            repr.conf_settings = SwapConfirmationsSettings {
                maker_coin_confs: 5,
                maker_coin_nota: true,
                taker_coin_confs: 3,
                taker_coin_nota: false,
            };

            block_on(storage.store_repr(uuid, repr)).unwrap();
            let loaded: MakerSwapDbRepr = block_on(storage.get_repr(uuid)).unwrap();
            assert_eq!(loaded.conf_settings.maker_coin_confs, 5);
            assert!(loaded.conf_settings.maker_coin_nota);
            assert_eq!(loaded.conf_settings.taker_coin_confs, 3);
            assert!(!loaded.conf_settings.taker_coin_nota);
        }

        #[test]
        fn confirmation_gate_confs_caps_configured_confs_to_one() {
            assert_eq!(confirmation_gate_confs(0), 0);
            assert_eq!(confirmation_gate_confs(1), 1);
            assert_eq!(confirmation_gate_confs(4), 1);
        }

        #[test]
        fn should_return_false_when_checking_record_for_wrong_uuid() {
            let ctx = setup_test_ctx();
            let uuid = Uuid::new_v4();
            let wrong_uuid = Uuid::new_v4();
            let mut storage = MakerSwapStorage::new(ctx.clone());

            block_on(storage.store_repr(uuid, sample_maker_repr(uuid))).unwrap();
            assert!(block_on(storage.has_record_for(&uuid)).unwrap());
            assert!(!block_on(storage.has_record_for(&wrong_uuid)).unwrap());
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod v2_start_lock_and_policy_tests {
    use super::*;
    use crate::mm2::lp_swap::swap_lock::SwapLockError;
    use common::block_on;

    /// Runs the retry sequence over a lock whose attempts answer `answers` in turn, with no wait, and returns the
    /// outcome and how many attempts were made.
    fn retry_over(answers: Vec<Result<bool, ()>>) -> (Result<(), MmError<SwapStateMachineError>>, usize) {
        let mut attempts = 0;
        let outcome = block_on(lock_with_one_retry(
            || {
                let answer = match answers[attempts] {
                    Ok(true) => Ok(Some(())),
                    Ok(false) => Ok(None),
                    Err(()) => MmError::err(SwapLockError::InternalError("disk".into())),
                };
                attempts += 1;
                async move { answer }
            },
            0.,
            Uuid::new_v4(),
        ));
        (outcome, attempts)
    }

    /// CRD ch.52 R6: one attempt; if the lock is held, one wait and exactly one retry; if it is still held, the
    /// lock-contention error. An error of the lock itself ends the attempt at once.
    #[test]
    fn the_v2_lock_is_retried_exactly_once() {
        let (outcome, attempts) = retry_over(vec![Ok(true)]);
        assert!(outcome.is_ok() && attempts == 1, "a free lock is taken at once");

        let (outcome, attempts) = retry_over(vec![Ok(false), Ok(true)]);
        assert!(
            outcome.is_ok() && attempts == 2,
            "a lock freed during the wait is taken by the retry"
        );

        let (outcome, attempts) = retry_over(vec![Ok(false), Ok(false)]);
        assert_eq!(attempts, 2, "more or fewer than one retry");
        assert!(
            matches!(
                outcome.unwrap_err().into_inner(),
                SwapStateMachineError::ReentrancyLock(_)
            ),
            "a lock still held is not the lock-contention error"
        );

        let (outcome, attempts) = retry_over(vec![Err(())]);
        assert_eq!(attempts, 1, "an error of the lock was retried");
        assert!(outcome.is_err());
    }

    /// The lock values of CRD ch.52 R6: a forty-second time-to-live, renewed every thirty seconds, and a wait of one
    /// full time-to-live before the retry.
    #[test]
    fn the_v2_lock_values_are_those_of_r6() {
        assert_eq!(V2_SWAP_LOCK_TTL, 40.);
        assert_eq!(V2_SWAP_LOCK_RENEW_INTERVAL, 30.);
        const { assert!(V2_SWAP_LOCK_RENEW_INTERVAL < V2_SWAP_LOCK_TTL) };
        assert_eq!(v2_lock_retry_wait(V2_SWAP_LOCK_TTL), V2_SWAP_LOCK_TTL);
    }

    /// The fixed confirmation-order policy (CRD ch.52 the status note after R5, item 6; plan `v2-swap-start-path`
    /// section 3 item 6): the maker proceeds on the visibility of the taker funding, the taker waits for the maker
    /// payment's confirmations, and both wait for the confirmation of their own claim.
    #[test]
    fn the_confirmation_order_policy_keeps_its_defaults() {
        let policy = &V2_CONFIRMATION_ORDER_POLICY;
        assert!(!policy.maker_requires_taker_funding_confirm);
        assert!(policy.maker_requires_taker_payment_spend_confirm);
        assert!(policy.taker_requires_maker_payment_confirm);
        assert!(policy.taker_requires_maker_payment_spend_confirm);
    }
}
