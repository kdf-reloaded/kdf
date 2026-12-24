//! The total bound and the stage tracking of `recover_funds_of_swap` (CRD ch.39 R39.5.5).
//!
//! Recovery walks a fixed sequence of stages, each of which waits on a coin. The maker and the taker side
//! share one tracker: a stage is entered (and logged) just before the coin call it names, and when the bound
//! is reached the tracker says which stage was waiting, on which coin and payment.

use super::recovery_record::{log_info, RecordedTx, RefusedTx};
use super::{RecoveredSwap, RecoveredSwapAction};
use coins::broadcast_watch::{hand_over_built, hand_over_outcome, BroadcastOutcome, RecordedRebroadcast};
use coins::{MmCoinEnum, TransactionEnum};
use common::custom_futures::FutureTimerExt;
use common::log::{id_for_log, info};
use parking_lot::Mutex;
use rpc::v1::types::Bytes as BytesJson;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// `recover_funds_of_swap` returns within this long, for every coin (R39.5.5).
pub(crate) const RECOVER_FUNDS_TOTAL_BOUND: Duration = Duration::from_secs(600);

/// The stages of a recovery. The serialized names are those of the recovery record (CRD ch.51 R101 item 2).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RecoveryStage {
    ResolveHtlcKey,
    CheckPaymentSent,
    SearchSpend,
    SpendOtherPayment,
    CheckRefundGate,
    RefundMyPayment,
    /// The second broadcast of a recorded transaction (CRD ch.51 R117 item 5).
    SendRecordedAgain,
}

impl RecoveryStage {
    fn label(self) -> &'static str {
        match self {
            RecoveryStage::ResolveHtlcKey => "resolving the HTLC key",
            RecoveryStage::CheckPaymentSent => "checking whether this node's own payment was sent",
            RecoveryStage::SearchSpend => "searching for a spend of the payment",
            RecoveryStage::SpendOtherPayment => "spending the counterparty's payment",
            RecoveryStage::CheckRefundGate => "checking whether the chain allows the refund yet",
            RecoveryStage::RefundMyPayment => "refunding this node's payment",
            RecoveryStage::SendRecordedAgain => "broadcasting the recorded transaction again",
        }
    }

    /// A spend or a refund may have reached the network before the bound was hit.
    fn may_have_broadcast(self) -> bool {
        matches!(
            self,
            RecoveryStage::SpendOtherPayment | RecoveryStage::RefundMyPayment | RecoveryStage::SendRecordedAgain
        )
    }

    /// The action of the call's answer that a stage which sends would give.
    fn send_action(self) -> Option<RecoveredSwapAction> {
        match self {
            RecoveryStage::SpendOtherPayment => Some(RecoveredSwapAction::SpentOtherPayment),
            RecoveryStage::RefundMyPayment => Some(RecoveredSwapAction::RefundedMyPayment),
            _ => None,
        }
    }
}

/// A send that a recovery began: the action, the coin, and the built transaction when the send's error kept it.
#[derive(Clone)]
pub(crate) struct SendAttempt {
    pub(crate) action: RecoveredSwapAction,
    pub(crate) coin: String,
    pub(crate) kept_tx: Option<TransactionEnum>,
}

/// The parameters of the HTLC a detection stage looks at, in the order the coin's detection builds the
/// payment script from them. The coin turns them into whatever it keys its progress by.
pub(crate) struct HtlcDetectionParams {
    pub(crate) time_lock: u32,
    /// The refund key.
    pub(crate) first_pub: Vec<u8>,
    /// The spend key.
    pub(crate) second_pub: Vec<u8>,
    pub(crate) secret_hash: Vec<u8>,
}

struct CurrentStage {
    stage: RecoveryStage,
    coin: MmCoinEnum,
    payment: String,
    detection: Option<HtlcDetectionParams>,
}

/// What the send paths handed an attempt (CRD ch.51 R114, R115).
#[derive(Clone, Default)]
pub(crate) struct HandedOver {
    /// The transaction handed over last.
    pub(crate) tx: Option<TransactionEnum>,
    /// The outcome of its broadcast, once handed over.
    pub(crate) outcome: Option<BroadcastOutcome>,
    /// The transactions it replaced (R115 item 4).
    pub(crate) refused_before: Vec<RefusedTx>,
}

/// The stage a recovery is in. Shared by the maker and the taker `recover_funds`. It also carries what the recovery
/// record needs when the attempt ends (CRD ch.51 R101): the last stage, the send that was begun and what a
/// send path handed over (R115); and the two ways a recovery can run besides the plain one: the recovery preview,
/// which stops before a send (R116), and the repeated recovery that answers a recorded transaction (R117).
#[derive(Default)]
pub(crate) struct RecoveryStages {
    current: Mutex<Option<CurrentStage>>,
    send: Mutex<Option<SendAttempt>>,
    /// Whether the attempt is of a legacy swap, whose send paths hand over (R114).
    watch: bool,
    /// Whether the attempt's reads run in a relaxing scope of `coins::one_host_refund` without the watcher of
    /// `watch`: an attempt of a swap of version two (CRD ch.52, the status note of 2026-12-22 after R34, item 1).
    relax_reads: bool,
    handed: Mutex<HandedOver>,
    /// Set when the answer is a recorded transaction (R117 items 3 and 4).
    found_recorded: Mutex<bool>,
    /// The recovery preview: the routine ends where it would hand a claim or a refund to the coin (R116).
    preview_only: bool,
    would_send: Mutex<Option<(RecoveredSwapAction, String)>>,
    /// The recorded transactions a repeated recovery can answer, newest first (R117 item 1).
    recorded: Vec<RecordedTx>,
    /// The record of the swap exists and could not be read when the repeated recovery was asked for (R117 item 2).
    record_unreadable: bool,
    /// The recorded refunds of the node's own payment on a coin whose transactions expire, of any origin and whatever
    /// the option `use_recorded_tx`. They are not answered; they only hold a new refund back (CRD ch.51, status note
    /// of 2026-12-22 after R117).
    recorded_refunds: Mutex<Vec<RecordedTx>>,
}

/// The error a recovery preview ends its routine with at a send site; the check reads [`RecoveryStages::would_send`].
const PREVIEW_STOPS_HERE: &str = "the recovery preview stops before the send";

impl RecoveryStages {
    /// The tracker of an attempt of a legacy swap, with the recorded transactions it may answer (R117; an empty list
    /// without `use_recorded_tx`).
    pub(crate) fn for_legacy(recorded: Vec<RecordedTx>) -> Self {
        RecoveryStages {
            watch: true,
            recorded,
            ..Default::default()
        }
    }

    /// The tracker of an attempt of a legacy swap asked to answer a recorded transaction whose record cannot be read
    /// (R117 item 2).
    pub(crate) fn for_legacy_with_unreadable_record() -> Self {
        RecoveryStages {
            watch: true,
            record_unreadable: true,
            ..Default::default()
        }
    }

    /// The tracker of a recovery preview (R116).
    pub(crate) fn preview_only() -> Self {
        RecoveryStages {
            preview_only: true,
            ..Default::default()
        }
    }

    /// The tracker of an attempt of a swap of version two: no watcher, since its send paths enter no stage, and its
    /// reads in a relaxing scope, so that a read of the refund of the own payment may take a single host's answer.
    pub(crate) fn for_v2() -> Self {
        RecoveryStages {
            relax_reads: true,
            ..Default::default()
        }
    }

    pub(crate) fn watches_broadcasts(&self) -> bool { self.watch }

    /// Whether the attempt's reads run in a relaxing scope: an attempt of a legacy swap (with its watcher) or of a
    /// swap of version two (without one).
    pub(crate) fn relaxes_reads(&self) -> bool { self.watch || self.relax_reads }

    /// Whether the tracker is of an attempt of a swap of version two ([`RecoveryStages::for_v2`]).
    pub(crate) fn is_v2_attempt(&self) -> bool { self.relax_reads }

    /// Sets the recorded refunds of the own payment that [`RecoveryStages::before_send`] asks the coin about.
    pub(crate) fn hold_back_for_recorded_refunds(&self, refunds: Vec<RecordedTx>) {
        *self.recorded_refunds.lock() = refunds;
    }

    /// The refusal while a recorded refund of the own payment on `coin` can still be mined, `None` when none can
    /// (CRD ch.51, status note of 2026-12-22 after R117). Each recorded refund is asked of the coin on its own, and
    /// the latest time that holds a refund back is answered, as an absolute unix time in seconds rounded up.
    fn recorded_refund_wait(&self, coin: &MmCoinEnum) -> Option<String> {
        let now_ms = common::now_ms();
        let refunds = self.recorded_refunds.lock();
        let (until_ms, refund) = refunds
            .iter()
            .filter(|refund| refund.coin == coin.ticker())
            .filter_map(|refund| {
                coin.recorded_refund_blocks_until_ms(&refund.tx_hex, now_ms)
                    .map(|until_ms| (until_ms, refund))
            })
            .max_by_key(|(until_ms, _)| *until_ms)?;
        Some(ERRL!(
            "Too early to refund again, wait until {}: the refund {:02x} on {} that was signed earlier can still be \
             mined; nothing was signed",
            until_ms.div_ceil(1000),
            refund.tx_hash,
            refund.coin
        ))
    }

    /// Notes that a send path built `tx`, and answers the transactions it replaced: the one handed over before
    /// it in this attempt, if any, with the text of its outcome (R115 item 4).
    pub(crate) fn hand_over_built(&self, tx: TransactionEnum) -> Vec<RefusedTx> {
        let mut handed = self.handed.lock();
        if let Some(previous) = handed.tx.take() {
            // A transaction is replaced only after its broadcast failed; one without such an outcome is not listed.
            if let Some(BroadcastOutcome::Refused(error) | BroadcastOutcome::Unknown(error)) = handed.outcome.take() {
                handed.refused_before.push(RefusedTx {
                    tx_hash: previous.tx_hash(),
                    tx_hex: BytesJson::from(previous.tx_hex()),
                    error,
                });
            }
        }
        handed.tx = Some(tx);
        handed.outcome = None;
        handed.refused_before.clone()
    }

    pub(crate) fn hand_over_outcome(&self, outcome: BroadcastOutcome) { self.handed.lock().outcome = Some(outcome); }

    pub(crate) fn handed_over(&self) -> HandedOver { self.handed.lock().clone() }

    pub(crate) fn found_recorded(&self) -> bool { *self.found_recorded.lock() }

    /// The action and the coin a recovery preview stopped before (R116 item 1).
    pub(crate) fn would_send(&self) -> Option<(RecoveredSwapAction, String)> { self.would_send.lock().clone() }

    /// The refusal of a repeated recovery before its first stage (R117 item 2): the record could not be read, or a
    /// recorded transaction is on a coin that is not among `coins` or not covered. `None`: the attempt runs.
    pub(crate) fn use_recorded_tx_refusal(&self, coins: &[&MmCoinEnum]) -> Option<String> {
        if self.record_unreadable {
            return Some(
                "use_recorded_tx is not available: the recovery record of this swap cannot be read; call again without it"
                    .to_owned(),
            );
        }
        self.recorded
            .iter()
            .find(|recorded| {
                !coins
                    .iter()
                    .any(|coin| coin.ticker() == recorded.coin && coin.legacy_htlc_spend_is_covered())
            })
            .map(|recorded| {
                format!(
                    "use_recorded_tx is not available for {}; call again without it",
                    recorded.coin
                )
            })
    }

    /// The answer of a repeated recovery where the recovery found that the payment it looks at was spent or refunded by
    /// `found` on `coin` (R117 item 3): the recorded transaction with the same id, or `None` when there is none.
    pub(crate) fn answer_found(
        &self,
        uuid: &Uuid,
        coin: &MmCoinEnum,
        found: &TransactionEnum,
    ) -> Option<Result<RecoveredSwap, String>> {
        let found_hash = found.tx_hash();
        let recorded = self
            .recorded
            .iter()
            .find(|recorded| recorded.coin == coin.ticker() && recorded.tx_hash == found_hash)?;
        log_info(format!(
            "Swap {}: the spend found is the recorded transaction {:02x} on {}; answering it",
            uuid, recorded.tx_hash, recorded.coin
        ));
        let answer = recorded_answer(coin, recorded);
        if answer.is_ok() {
            *self.found_recorded.lock() = true;
        }
        Some(answer)
    }

    /// What happens where the recovery would hand a claim or a refund of `action` to `coin` to be built and sent.
    /// `None`: the send goes on. A recovery preview ends the routine here (R116). A repeated recovery broadcasts the
    /// newest recorded transaction of that action on that coin whose entry is not `refused` again, and answers unless
    /// the server refused it (R117 item 4).
    pub(crate) async fn before_send(
        &self,
        uuid: &Uuid,
        coin: &MmCoinEnum,
        action: RecoveredSwapAction,
        payment_tx: &[u8],
    ) -> Option<Result<RecoveredSwap, String>> {
        // CRD ch.51, status note of 2026-12-22 after R117: a refund of the own payment waits for a recorded refund that
        // can still be mined. Before the preview check, so that the preview answers the same text.
        if action == RecoveredSwapAction::RefundedMyPayment {
            if let Some(refusal) = self.recorded_refund_wait(coin) {
                // The caller's send stage noted a send that never started: the entry is `none`, not `unknown`.
                *self.send.lock() = None;
                return Some(Err(refusal));
            }
        }
        if self.preview_only {
            *self.would_send.lock() = Some((action, coin.ticker().to_owned()));
            return Some(Err(PREVIEW_STOPS_HERE.to_owned()));
        }
        let recorded = self
            .recorded
            .iter()
            .find(|recorded| recorded.action == action && recorded.coin == coin.ticker() && !recorded.refused)?;
        // R117 item 5: bytes the coin cannot read end the attempt before the stage, with nothing sent.
        let tx = match coin.tx_enum_from_bytes(&recorded.tx_hex) {
            Ok(tx) => tx,
            Err(e) => {
                // The caller's send stage noted a send that never started: the entry is `none`, not `unknown`.
                *self.send.lock() = None;
                return Some(Err(unreadable_recorded(recorded, e)));
            },
        };
        // The stage the caller entered for its own send, entered again when the recovery goes on to that send.
        let own_stage = self.last_stage();
        self.enter(RecoveryStage::SendRecordedAgain, coin, Some(payment_tx), None);
        self.send_failed(action, coin.ticker(), None);
        log_info(format!(
            "Swap {}: broadcasting the recorded transaction {:02x} on {} again",
            uuid, recorded.tx_hash, recorded.coin
        ));
        hand_over_built(|| tx.clone()).await;
        let outcome = coin.rebroadcast_recorded_spend(&recorded.tx_hex).await;
        hand_over_outcome(|| match &outcome {
            RecordedRebroadcast::Accepted => BroadcastOutcome::Accepted,
            RecordedRebroadcast::Refused { text, .. } => BroadcastOutcome::Refused(text.clone()),
            // Without a broadcast it is not known either what became of the recorded transaction.
            RecordedRebroadcast::Unknown(text) | RecordedRebroadcast::NotMade(text) => {
                BroadcastOutcome::Unknown(text.clone())
            },
        });
        match outcome {
            RecordedRebroadcast::Accepted => Some(Ok(RecoveredSwap {
                action: recorded.action,
                coin: recorded.coin.clone(),
                transaction: tx,
            })),
            RecordedRebroadcast::Refused {
                known_to_server: true, ..
            } => {
                *self.found_recorded.lock() = true;
                Some(Ok(RecoveredSwap {
                    action: recorded.action,
                    coin: recorded.coin.clone(),
                    transaction: tx,
                }))
            },
            RecordedRebroadcast::Refused { text, .. } => {
                log_info(format!(
                    "Swap {}: the recorded transaction {:02x} on {} cannot be used: {}; going on with the recovery",
                    id_for_log(uuid),
                    recorded.tx_hash,
                    recorded.coin,
                    text
                ));
                if let Some(stage) = own_stage {
                    self.enter(stage, coin, Some(payment_tx), None);
                }
                None
            },
            RecordedRebroadcast::Unknown(reason) => Some(Err(ERRL!(
                "The recorded transaction {:02x} on {} was broadcast again and the outcome is not known: {}",
                recorded.tx_hash,
                recorded.coin,
                reason
            ))),
            RecordedRebroadcast::NotMade(reason) => Some(Err(ERRL!(
                "The recorded transaction {:02x} on {} was not broadcast again, and its outcome is not known: {}",
                recorded.tx_hash,
                recorded.coin,
                reason
            ))),
        }
    }
    /// Records that `stage` starts on `coin` and logs it at `info`. `payment_tx` is the payment the stage is
    /// about, when it is known: its id is logged in the usual display order.
    pub(crate) fn enter(
        &self,
        stage: RecoveryStage,
        coin: &MmCoinEnum,
        payment_tx: Option<&[u8]>,
        detection: Option<HtlcDetectionParams>,
    ) {
        let payment = match payment_tx {
            Some(bytes) => match coin.tx_enum_from_bytes(bytes) {
                Ok(tx) => format!("{:02x}", tx.tx_hash()),
                Err(e) => format!("(its id could not be read: {})", e),
            },
            None => "(not found yet)".to_owned(),
        };
        info!(
            "Swap recovery: stage \"{}\": coin {}, payment {}",
            stage.label(),
            coin.ticker(),
            payment
        );
        if let Some(action) = stage.send_action() {
            *self.send.lock() = Some(SendAttempt {
                action,
                coin: coin.ticker().to_owned(),
                kept_tx: None,
            });
        }
        *self.current.lock() = Some(CurrentStage {
            stage,
            coin: coin.clone(),
            payment,
            detection,
        });
    }

    /// Records that the send of `action` on `coin` ended with an error, with the built transaction when the error
    /// kept it. A recovery of version two, which enters no stage, says so here as well.
    pub(crate) fn send_failed(&self, action: RecoveredSwapAction, coin: &str, kept_tx: Option<TransactionEnum>) {
        *self.send.lock() = Some(SendAttempt {
            action,
            coin: coin.to_owned(),
            kept_tx,
        });
    }

    /// The last stage entered, `None` before the first.
    pub(crate) fn last_stage(&self) -> Option<RecoveryStage> { self.current.lock().as_ref().map(|c| c.stage) }

    /// The send that was begun, `None` when the attempt entered no stage that sends.
    pub(crate) fn send_attempt(&self) -> Option<SendAttempt> { self.send.lock().clone() }

    /// The error returned when `bound` was reached: the stage, the coin and the payment; what a shielded
    /// coin's detection read last; for the search for a spend, what the coin's spend search has done so far, when
    /// the coin reports it; and, for a spend or a refund, that the transaction may have been sent.
    fn deadline_error(&self, bound: Duration) -> String {
        let guard = self.current.lock();
        let Some(current) = guard.as_ref() else {
            return format!(
                "recover_funds_of_swap did not finish within {} s, before the first recovery stage started",
                bound.as_secs()
            );
        };
        let mut message = format!(
            "recover_funds_of_swap did not finish within {} s: it was in the stage \"{}\" on coin {}, payment {}",
            bound.as_secs(),
            current.stage.label(),
            current.coin.ticker(),
            current.payment
        );
        let progress = current.detection.as_ref().and_then(|d| {
            current
                .coin
                .htlc_detection_progress(d.time_lock, &d.first_pub, &d.second_pub, &d.secret_hash)
        });
        if let Some(progress) = progress {
            message.push_str(&format!("; the HTLC detection was reading last: {}", progress));
        }
        // CRD ch.39, status note of 2026-12-13 after R39.5.5: what the coin's spend search has done so far.
        let search = match (current.stage, current.detection.as_ref()) {
            (RecoveryStage::SearchSpend, Some(d)) => {
                current
                    .coin
                    .spend_search_progress(d.time_lock, &d.first_pub, &d.second_pub, &d.secret_hash)
            },
            _ => None,
        };
        if let Some(search) = search {
            message.push_str(&format!("; the progress of the spend search: {}", search));
        }
        if current.stage.may_have_broadcast() {
            message.push_str(
                ". The transaction may already have been broadcast: check the chain before assuming the outcome",
            );
        }
        message
    }
}

/// The answer of a recorded transaction: its action, coin, hash and hex in the shape of a successful recovery
/// (R117 item 3).
fn recorded_answer(coin: &MmCoinEnum, recorded: &RecordedTx) -> Result<RecoveredSwap, String> {
    match coin.tx_enum_from_bytes(&recorded.tx_hex) {
        Ok(transaction) => Ok(RecoveredSwap {
            action: recorded.action,
            coin: recorded.coin.clone(),
            transaction,
        }),
        Err(e) => Err(unreadable_recorded(recorded, e)),
    }
}

/// The error when the coin cannot read the bytes it recorded itself.
fn unreadable_recorded(recorded: &RecordedTx, e: impl std::fmt::Display) -> String {
    ERRL!(
        "The recorded transaction {:02x} on {} cannot be read: {}",
        recorded.tx_hash,
        recorded.coin,
        e
    )
}

/// Runs `work` with the stage tracker `stages`, and returns the error of [`RecoveryStages::deadline_error`] when it
/// has not finished within `bound`. The work in flight is dropped. Works on native and wasm.
pub(crate) async fn recover_within<F, Fut>(
    bound: Duration,
    stages: Arc<RecoveryStages>,
    work: F,
) -> Result<RecoveredSwap, String>
where
    F: FnOnce(Arc<RecoveryStages>) -> Fut,
    Fut: Future<Output = Result<RecoveredSwap, String>>,
{
    match Box::pin(work(stages.clone())).timeout(bound).await {
        Ok(result) => result,
        Err(_) => Err(stages.deadline_error(bound)),
    }
}
