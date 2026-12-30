//! The payment of a legacy swap on a coin that saves it before the broadcast, and the wait after a refusal because too
//! many transactions of the wallet wait for a block.
//!
//! A node derived from Bitcoin Core refuses a transaction with too many unconfirmed ancestors. The refusal does not
//! end the swap: the payment is sent again after the next block. Both roles use this module, for the coins that answer
//! [`coins::SwapOps::saves_payment_before_broadcast`] (the standard UTXO coins, QTUM, QRC20, BCH and SLP).
//!
//! Two payments of one swap must never both be mined, and a refusal does not prove that no node has the transaction.
//! So:
//!
//! 1. every signed version of the payment is in the swap's record before its broadcast; a save that fails broadcasts
//!    nothing;
//! 2. the saved bytes themselves are broadcast again, and nothing is signed for that;
//! 3. a new payment is signed only when the coin shows that no version of the saved one can still be mined
//!    ([`coins::SwapOps::is_saved_payment_dead`]) and the already-sent question finds no payment;
//! 4. every answer that decides nothing keeps the wait going.
//!
//! A taker that publishes a watcher payload hands each saved version to [`CopyBeforeBroadcast`] after its save and
//! before its broadcast (CRD ch.09 §9.10B B10).
//!
//! The run of a swap can end at any await. At the next start the step finds the saved bytes in the record and goes on
//! with the wait; it signs nothing before one pass of it. While the node is stopping, no failed event of the step
//! carries a transaction, so the run loop does not save it (`swap_step_stop.rs`) and the swap resumes the same way.

use super::resumed_payment::say;
use super::saved_swap::{SavedSwap, SavedSwapIo};
use super::signature_refusal::{say_refused_signature, with_signature_phrase};
use super::swap_rpc::SwapError;
use coins::saved_fee::SaveSignedFee;
use coins::saved_payment::{refused_for_unconfirmed_chain, SwapPaymentArgs};
use coins::{MmCoinEnum, TransactionEnum, TransactionErr};
use common::custom_futures::FutureTimerExt;
use common::executor::Timer;
use common::log::log_crate::Level;
use common::log::{debug, id_for_log, warn};
use common::now_ms;
use futures::compat::Future01CompatExt;
use futures::future::BoxFuture;
use mm2_core::mm_ctx::MmArc;
use parking_lot::Mutex as PaMutex;
use std::future::Future;
use std::sync::Arc;
use uuid::Uuid;

/// The pause between two reads of the coin's height while the payment waits for a block.
#[cfg(not(test))]
pub(super) const HEIGHT_POLL_SECS: f64 = 10.;
#[cfg(test)]
pub(super) const HEIGHT_POLL_SECS: f64 = 0.02;

/// The longest wait of a broadcast for the watcher copy of its version (CRD ch.09 §9.10B B10, plan D2 (c)), in seconds:
/// past it the broadcast goes on and the copy is dropped.
pub(super) const WATCHER_COPY_BOUND_SECS: f64 = 20.;

/// What stands in an error text in place of a signed payment.
pub(super) const SIGNED_PAYMENT_PLACEHOLDER: &str = "<signed payment transaction>";

/// What the text of the payment-failed event says after the node's refusal when the deadline ended the wait.
const SENT_AGAIN_UNTIL_DEADLINE: &str = " (sent again after each new block until the deadline)";

/// The side of the swap that pays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PaymentRole {
    Maker,
    Taker,
}

impl PaymentRole {
    fn name(self) -> &'static str {
        match self {
            PaymentRole::Maker => "maker",
            PaymentRole::Taker => "taker",
        }
    }
}

/// `text` with every occurrence of `bytes`, a signed transaction, replaced by `placeholder`, in their hex form and, when
/// they are text themselves (a Sia transaction is JSON), as that text: the error text of a swap step is kept in the
/// record and shown in RPC answers, and a node's error answer may quote the transaction it was sent.
pub(super) fn without_signed_bytes(text: String, bytes: &[u8], placeholder: &str) -> String {
    if bytes.is_empty() {
        return text;
    }
    let hex_text = hex::encode(bytes);
    let text = text
        .replace(&hex_text, placeholder)
        .replace(&hex_text.to_uppercase(), placeholder);
    match std::str::from_utf8(bytes) {
        Ok(tx_text) => text.replace(tx_text, placeholder),
        Err(_) => text,
    }
}

/// Saves `bytes`, the signed payment of `role` in the swap `uuid`, in the swap's own record before they are broadcast:
/// the record is read and written back whole, with the durable replace of an event (the table write in the browser
/// build). The swap must have a record of that role. The error text never carries the bytes.
///
/// The save refuses when the record already holds another signed payment, unless that one is in `may_replace`: the
/// earlier versions of the same send, and the payment that was shown to be dead before a new one was signed. The same
/// bytes saved again are a success with nothing written. A refusal leaves the record as it was.
pub(super) async fn save_signed_payment(
    ctx: &MmArc,
    uuid: Uuid,
    role: PaymentRole,
    bytes: Vec<u8>,
    may_replace: &[Vec<u8>],
) -> Result<(), String> {
    let mut record = match SavedSwap::load_my_swap_from_db(ctx, uuid).await {
        Ok(Some(record)) => record,
        Ok(None) => return ERR!("the swap {} has no saved record", uuid),
        Err(e) => return ERR!("{}", e),
    };
    let held = match (&mut record, role) {
        (SavedSwap::Maker(maker), PaymentRole::Maker) => &mut maker.signed_payment,
        (SavedSwap::Taker(taker), PaymentRole::Taker) => &mut taker.signed_payment,
        _ => return ERR!("the saved record of the swap {} is not a {} record", uuid, role.name()),
    };
    match held.as_ref().map(|held| held.0.as_slice()) {
        None => {},
        Some(held) if held == bytes.as_slice() => return Ok(()),
        Some(held) if may_replace.iter().any(|old| old.as_slice() == held) => {},
        Some(_) => {
            return ERR!(
                "the record of the swap {} already holds another signed payment; no other payment is saved",
                uuid
            )
        },
    }
    *held = Some(bytes.into());
    try_s!(record.save_to_db(ctx).await);
    Ok(())
}

/// The signed payment of `role` that the record of the swap `uuid` holds: `None` when the record holds none or the swap
/// has no record.
pub(super) async fn load_signed_payment(ctx: &MmArc, uuid: Uuid, role: PaymentRole) -> Result<Option<Vec<u8>>, String> {
    let held = match (SavedSwap::load_my_swap_from_db(ctx, uuid).await, role) {
        (Ok(Some(SavedSwap::Maker(maker))), PaymentRole::Maker) => maker.signed_payment,
        (Ok(Some(SavedSwap::Taker(taker))), PaymentRole::Taker) => taker.signed_payment,
        (Ok(Some(_)), _) => return ERR!("the saved record of the swap {} is not a {} record", uuid, role.name()),
        (Ok(None), _) => None,
        (Err(e), _) => return ERR!("{}", e),
    };
    Ok(held.map(|bytes| bytes.0).filter(|bytes| !bytes.is_empty()))
}

/// The versions of the payment that one run of the step knows.
#[derive(Default)]
struct Versions {
    /// Every signed payment that this run handed to the save or loaded from the record: no text shows one.
    signed: Vec<Vec<u8>>,
    /// The signed payment in the record.
    saved: Option<Vec<u8>>,
    /// Whether the saved payment was shown to be dead.
    dead: bool,
    /// Every version whose copy this run handed to [`CopyBeforeBroadcast`]: at most one copy per version and run.
    copied: Vec<Vec<u8>>,
}

/// What publishes a copy of the payment before each broadcast of a saved version (CRD ch.09 §9.10B B10, plan D2 (c)):
/// the taker's watcher payload. It is called with the saved bytes of a version: after each successful save and before
/// the coin broadcasts that version, and once for bytes loaded from the record before their first broadcast in a run;
/// never for the broadcast of the same version after a new block. The broadcast waits for it at most `bound_secs`;
/// past that the copy is dropped with one DEBUG line.
#[derive(Clone)]
pub(super) struct CopyBeforeBroadcast {
    pub publish: Arc<dyn Fn(Vec<u8>) -> BoxFuture<'static, ()> + Send + Sync>,
    pub bound_secs: f64,
}

impl CopyBeforeBroadcast {
    /// Publishes the copy of `bytes` unless this run copied that version already, waiting at most the bound.
    async fn publish_once(&self, versions: &PaMutex<Versions>, bytes: Vec<u8>, uuid: &Uuid, role: PaymentRole) {
        {
            let mut versions = versions.lock();
            if versions.copied.contains(&bytes) {
                return;
            }
            versions.copied.push(bytes.clone());
        }
        if (self.publish)(bytes).timeout_secs(self.bound_secs).await.is_err() {
            debug!(
                "Swap {}: the watcher copy of the {} payment did not finish within {} s; the payment is broadcast \
                 without it",
                id_for_log(uuid),
                role.name(),
                self.bound_secs
            );
        }
    }
}

/// The payment of one role in one swap, on a coin that saves it before the broadcast.
pub(super) struct SavedPayment<'a> {
    pub ctx: &'a MmArc,
    pub uuid: Uuid,
    pub role: PaymentRole,
    pub coin: &'a MmCoinEnum,
    pub payment: SwapPaymentArgs,
    /// The copy published before each broadcast of a saved version, when the swap publishes one.
    pub copy_before_broadcast: Option<CopyBeforeBroadcast>,
}

impl SavedPayment<'_> {
    /// The payment step after the already-sent question answered "not sent". Returns the payment that was sent, or that
    /// the chain holds, or the error of the payment-failed event.
    ///
    /// `deadline_passed` says whether the time for a send has passed at a given second, with the text of the event that
    /// a step without a saved payment ends with. `ask_sent` is the already-sent question of the step.
    ///
    /// Without a payment in the record the step signs one, saves it and sends it. A refusal because too many
    /// transactions of the wallet wait for a block leads to the wait ([`Self::wait_for_block`]); any other error ends
    /// the step. A payment in the record may have been broadcast before the node stopped, so the step goes on with the
    /// wait at once.
    pub(super) async fn pay<Ask, AskFut>(
        &self,
        deadline_passed: impl Fn(u64) -> Option<String>,
        ask_sent: Ask,
    ) -> Result<TransactionEnum, SwapError>
    where
        Ask: Fn() -> AskFut,
        AskFut: Future<Output = Result<Option<TransactionEnum>, String>>,
    {
        let loaded = match load_signed_payment(self.ctx, self.uuid, self.role).await {
            Ok(loaded) => loaded,
            Err(e) => {
                return Err(ERRL!("the saved record could not be read before the payment step: {}", e).into());
            },
        };
        let versions = Arc::new(PaMutex::new(Versions {
            signed: loaded.iter().cloned().collect(),
            saved: loaded.clone(),
            dead: false,
            copied: Vec::new(),
        }));
        if let Some(loaded) = loaded {
            say(
                Level::Info,
                format!(
                    "{}: the {} payment of swap {} was signed before the restart and is not found; the same \
                     transaction is sent again now, and after each new block",
                    self.coin.ticker(),
                    self.role.name(),
                    id_for_log(&self.uuid)
                ),
            );
            // The loaded bytes get their copy once, before their first broadcast in this run.
            if let Some(copy) = &self.copy_before_broadcast {
                copy.publish_once(&versions, loaded, &self.uuid, self.role).await;
            }
            return self.wait_for_block(&versions, None, deadline_passed, ask_sent).await;
        }
        if let Some(text) = deadline_passed(now_ms() / 1000) {
            return Err(text.into());
        }
        match self.sign_and_send(&versions, None).await {
            Ok(tx) => Ok(tx),
            Err(err) if refused_for_unconfirmed_chain(&err) => {
                say(
                    Level::Info,
                    format!(
                        "{}: the {} payment of swap {} was refused because too many of this wallet's transactions \
                         are waiting for a block; it is sent again after the next block",
                        self.coin.ticker(),
                        self.role.name(),
                        id_for_log(&self.uuid)
                    ),
                );
                let refusal = hidden(&versions, err.get_plain_text_format());
                self.wait_for_block(&versions, Some(refusal), deadline_passed, ask_sent)
                    .await
            },
            Err(err) => Err(self.failed_send(&versions, &err)),
        }
    }

    /// The error of a payment-failed event that ends the step without a send: `text`, and the payment the record holds,
    /// if any, so that a later recovery can follow it. While the node is stopping the event carries no transaction and
    /// is not saved (`swap_step_stop.rs`). For a coin that saves no payment it is the text alone.
    pub(super) async fn failed_without_send(&self, text: String) -> SwapError {
        if !self.coin.saves_payment_before_broadcast() {
            return text.into();
        }
        let saved = match load_signed_payment(self.ctx, self.uuid, self.role).await {
            Ok(saved) => saved,
            Err(e) => {
                warn!(
                    "Swap {}: the saved record could not be read at the end of the payment step: {}",
                    id_for_log(&self.uuid),
                    e
                );
                None
            },
        };
        SwapError::of_failed_send(text, self.transaction_to_follow(saved).as_ref())
    }

    /// Signs the payment, saves every signed version, and broadcasts it. `dead` is the saved payment that was shown to
    /// be dead: the new one may replace it in the record, and so may a version of this send the earlier ones of it.
    async fn sign_and_send(
        &self,
        versions: &Arc<PaMutex<Versions>>,
        dead: Option<&[u8]>,
    ) -> Result<TransactionEnum, TransactionErr> {
        let (ctx, uuid, role, versions) = (self.ctx.clone(), self.uuid, self.role, versions.clone());
        let copy = self.copy_before_broadcast.clone();
        let replaceable = PaMutex::new(dead.map(<[u8]>::to_vec).into_iter().collect::<Vec<_>>());
        let save: SaveSignedFee = Arc::new(move |bytes: Vec<u8>| {
            let may_replace = {
                let mut replaceable = replaceable.lock();
                let before = replaceable.clone();
                replaceable.push(bytes.clone());
                before
            };
            versions.lock().signed.push(bytes.clone());
            let (ctx, versions, copy) = (ctx.clone(), versions.clone(), copy.clone());
            Box::pin(async move {
                save_signed_payment(&ctx, uuid, role, bytes.clone(), &may_replace).await?;
                {
                    let mut versions = versions.lock();
                    versions.saved = Some(bytes.clone());
                    versions.dead = false;
                }
                // A saved version gets its copy before the coin broadcasts it; a failed save publishes nothing.
                if let Some(copy) = copy {
                    copy.publish_once(&versions, bytes, &uuid, role).await;
                }
                Ok(())
            })
        });
        match self.coin.send_payment_saved_first(&self.payment, save).await {
            Some(sent) => {
                if let Err(err) = &sent {
                    self.say_if_signatures_refused(&err.get_plain_text_format());
                }
                sent
            },
            None => Err(TransactionErr::Plain(format!(
                "{} cannot save the payment of this swap before its broadcast; no payment is sent",
                self.coin.ticker()
            ))),
        }
    }

    /// Waits for new blocks and sends the saved payment again after each of them, until a node accepts it, the chain
    /// shows a payment of this swap, or the deadline passes. `refusal` is the text of the refused send; without one the
    /// payment was saved before a restart, and the first pass is made at once instead of at the next block.
    ///
    /// A pass asks in this order, and every answer that decides nothing waits for the next block: the broadcast of the
    /// saved bytes; the already-sent question, since another server can have taken an earlier version; whether the
    /// saved payment is dead; the already-sent question once more. Only then a new payment is signed.
    async fn wait_for_block<Ask, AskFut>(
        &self,
        versions: &Arc<PaMutex<Versions>>,
        mut refusal: Option<String>,
        deadline_passed: impl Fn(u64) -> Option<String>,
        ask_sent: Ask,
    ) -> Result<TransactionEnum, SwapError>
    where
        Ask: Fn() -> AskFut,
        AskFut: Future<Output = Result<Option<TransactionEnum>, String>>,
    {
        let mut pass_is_due = refusal.is_none();
        let mut answer_to_resend = None;
        let mut seen_height = self.height().await;
        loop {
            if self.ctx.is_stopping() {
                return Err(self.stopped());
            }
            if deadline_passed(now_ms() / 1000).is_some() {
                return match ask_sent().await {
                    Ok(Some(tx)) => Ok(tx),
                    Ok(None) | Err(_) => Err(self.ended_at_deadline(versions, refusal, answer_to_resend)),
                };
            }
            if !pass_is_due {
                Timer::sleep(HEIGHT_POLL_SECS).await;
                // A height that cannot be read is no new block. After a read that failed at the start of the wait the
                // first height that can be read counts as one: the blocks before it are not known.
                if let Some(height) = self.height().await {
                    if seen_height.is_none_or(|seen| height > seen) {
                        seen_height = Some(height);
                        pass_is_due = true;
                    }
                }
                // The stop flag and the deadline are looked at again before the pass.
                continue;
            }
            pass_is_due = false;

            let saved = {
                let mut versions = versions.lock();
                versions.dead = false;
                versions.saved.clone()
            };
            let Some(saved) = saved else {
                // The wait is entered with a saved payment only.
                return Err(ERRL!("the {} payment to send again is not known", self.role.name()).into());
            };
            match self.coin.broadcast_saved_payment(&saved).await {
                Some(Ok(tx)) => {
                    say(
                        Level::Info,
                        format!(
                            "{}: the {} payment of swap {} was sent again and accepted",
                            self.coin.ticker(),
                            self.role.name(),
                            id_for_log(&self.uuid)
                        ),
                    );
                    return Ok(tx);
                },
                Some(Err(e)) => {
                    let answer = e.get_plain_text_format();
                    self.say_if_signatures_refused(&answer);
                    answer_to_resend = Some(hidden(versions, answer));
                },
                None => {},
            }
            match ask_sent().await {
                Ok(Some(tx)) => return Ok(tx),
                Ok(None) => {},
                Err(_) => continue,
            }
            if !matches!(self.coin.is_saved_payment_dead(&saved, &self.payment).await, Ok(true)) {
                continue;
            }
            versions.lock().dead = true;
            match ask_sent().await {
                Ok(Some(tx)) => return Ok(tx),
                Ok(None) => {},
                Err(_) => continue,
            }
            if self.ctx.is_stopping() || deadline_passed(now_ms() / 1000).is_some() {
                // The head of the loop ends the wait.
                continue;
            }

            let signed_before = versions.lock().signed.len();
            let sent = self.sign_and_send(versions, Some(&saved)).await;
            if versions.lock().signed.len() > signed_before {
                say(
                    Level::Info,
                    format!(
                        "{}: a new {} payment of swap {} was signed, because the refused one can no longer be mined: \
                         another transaction in a block spends its first input",
                        self.coin.ticker(),
                        self.role.name(),
                        id_for_log(&self.uuid)
                    ),
                );
            }
            match sent {
                Ok(tx) => return Ok(tx),
                Err(err) if refused_for_unconfirmed_chain(&err) => {
                    refusal = Some(hidden(versions, err.get_plain_text_format()));
                },
                Err(err) => return Err(self.failed_send(versions, &err)),
            }
        }
    }

    /// The height of the coin's chain, `None` when it cannot be read.
    async fn height(&self) -> Option<u64> { self.coin.current_block().compat().await.ok() }

    /// The error of the event for a send that ended with `err` and no refusal that the wait answers. It keeps the
    /// transaction that the error kept. An error without one can still follow a version that was saved and broadcast:
    /// the next version could not be built or saved. The saved payment is kept then.
    ///
    /// While the node is stopping it keeps none, whatever `err` holds, so the event is not saved
    /// (`swap_step_stop.rs`): the record holds every payment that was broadcast, and the next start sends it again.
    fn failed_send(&self, versions: &PaMutex<Versions>, err: &TransactionErr) -> SwapError {
        let text = with_signature_phrase(
            ERRL!("{}", hidden(versions, err.get_plain_text_format())),
            self.coin.ticker(),
        );
        let kept = err
            .get_tx()
            .filter(|_| !self.ctx.is_stopping())
            .or_else(|| self.saved_to_follow(versions));
        SwapError::of_failed_send(text, kept.as_ref())
    }

    /// The error of the event for a wait that the deadline ended.
    fn ended_at_deadline(
        &self,
        versions: &PaMutex<Versions>,
        refusal: Option<String>,
        answer_to_resend: Option<String>,
    ) -> SwapError {
        let text = match (refusal, answer_to_resend) {
            (Some(refusal), _) => format!("{}{}", ERRL!("{}", refusal), SENT_AGAIN_UNTIL_DEADLINE),
            (None, answer) => {
                let mut text = ERRL!(
                    "the {} payment was signed before the restart, it was not found, and its deadline has passed",
                    self.role.name()
                );
                if let Some(answer) = answer {
                    text.push_str(&format!("; the last answer when it was sent again: {}", answer));
                }
                text
            },
        };
        let text = with_signature_phrase(text, self.coin.ticker());
        SwapError::of_failed_send(text, self.saved_to_follow(versions).as_ref())
    }

    /// The line at the error level for a broadcast of the payment that was refused with `rejection`, when the refusal
    /// is one of the signatures (CRD ch.51 §51.6M, status note of 2026-12-29, item 3).
    fn say_if_signatures_refused(&self, rejection: &str) {
        say_refused_signature(&self.uuid, self.role.name(), self.coin.ticker(), "payment", rejection);
    }

    /// The error of the event for a node that is stopping. It carries no transaction, so the event is not saved, and
    /// the swap resumes at this step at the next start (`swap_step_stop.rs`).
    fn stopped(&self) -> SwapError {
        ERRL!(
            "the node is stopping while the {} payment waits for a block",
            self.role.name()
        )
        .into()
    }

    /// The saved payment for the event of a step that failed, unless it was shown to be dead.
    fn saved_to_follow(&self, versions: &PaMutex<Versions>) -> Option<TransactionEnum> {
        let saved = {
            let versions = versions.lock();
            versions.saved.clone().filter(|_| !versions.dead)
        };
        self.transaction_to_follow(saved)
    }

    /// The transaction of the `saved` bytes, `None` while the node is stopping.
    fn transaction_to_follow(&self, saved: Option<Vec<u8>>) -> Option<TransactionEnum> {
        let bytes = saved.filter(|_| !self.ctx.is_stopping())?;
        match self.coin.tx_enum_from_bytes(&bytes) {
            Ok(tx) => Some(tx),
            Err(_) => {
                warn!(
                    "Swap {}: the saved {} payment cannot be read for its failure event",
                    id_for_log(&self.uuid),
                    self.role.name()
                );
                None
            },
        }
    }
}

/// `text` with a placeholder in place of every signed payment this run knows.
fn hidden(versions: &PaMutex<Versions>, text: String) -> String {
    versions.lock().signed.iter().fold(text, |text, bytes| {
        without_signed_bytes(text, bytes, SIGNED_PAYMENT_PLACEHOLDER)
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "payment_retry_tests.rs"]
mod payment_retry_tests;
