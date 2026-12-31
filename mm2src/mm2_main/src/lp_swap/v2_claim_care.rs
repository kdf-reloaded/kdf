//! The care of a version-two swap's own claim (plan `claim-care-by-chain-time`, Part A, step A2).
//!
//! The maker's `TakerPaymentSpent` cares for its claim of the taker payment, the taker's `MakerPaymentSpent` for its
//! claim of the maker payment. The care has no end by the wall clock other than the 30-day limit (decision 9). It ends:
//!
//! - *Done*: a read of the claim answers that it has the required confirmations;
//! - *Lost*: a look at the claimed payment finds the counterparty's refund of it, and the refund has the swap's
//!   confirmations of the claimed coin (at least one);
//! - *30 days* after the swap's last lock time, by the wall clock.
//!
//! A read or a look that gives no answer ends nothing. Each round asks the claimed coin's refund gate about the
//! counterparty's payment, with that payment's lock time (the urgency): the answer "can refund now" opens the race, said
//! once in an info line, and ends nothing. The pauses are those of the legacy stage the care adopts
//! ([`ClaimWaitPacing`]), and they do not grow, before the race or while it is open.
//!
//! The current claim is sent again every [`ClaimWaitPacing::rebroadcast_interval_secs`] on every family, as its bytes
//! stand, after a look that found nothing: on a UTXO coin the bytes of the maker's claim are fixed by the taker's
//! signature, and on an EVM coin they are the signed transaction under its nonce. A read that answers "mined and failed"
//! stops these broadcasts until a new claim is sent. Such a claim is built and sent anew, as before, at most
//! [`MAX_CLAIM_RESENDS`] times per run; the claim sent anew is not stored with the swap. A restart resumes the care at
//! the claim the swap's event holds and reaches the same ends, as they are chain facts and a recorded lock time.
//!
//! `recover_funds_of_swap` on a swap at the 30-day end ([`recover_claim_at_care_end`]) makes one strict look at the
//! claimed payment and sends at most the recorded claim, once, after a determined "nothing spent it". A second call
//! sees the first one's send by its look: the claim the servers took is in their history, waiting or mined, so the look
//! answers that the claim is on the chain. The look is a read of the chain, not of the node's memory, so this holds
//! after a restart between the calls. Only the UTXO family is recovered ([`ClaimCareRecovery`]).

use super::legacy_claim_wait::ClaimWaitPacing;
use super::swap_v2_common::{maker_own_claim_not_confirmed_reason, own_claim_name,
                            taker_own_claim_not_confirmed_reason, AbortReason, MAX_CLAIM_RESENDS,
                            SPEND_SECRET_NOT_EXTRACTED};
use super::MAKER_SWAP_V2_TYPE;
use async_trait::async_trait;
use coins::swap_evidence::is_mined_and_failed;
use coins::CoinProtocol;
use common::executor::Timer;
use common::log::id_for_log;
use common::log::log_crate::Level;
use mm2_core::mm_ctx::MmArc;
use rpc::v1::types::Bytes as BytesJson;
use uuid::Uuid;

/// What a look at the claimed payment found.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum V2ClaimLook {
    /// The payment is spent by a claim that carries the swap's secret: the bytes of that claim.
    Claimed(BytesJson),
    /// The counterparty's refund of the payment: how it is named in a text, and whether it has the swap's
    /// confirmations of the claimed coin.
    Refunded { refund: String, is_final: bool },
    /// A determined "nothing spent the payment".
    Nothing,
    /// The look failed, ran past its bound or was not determined.
    Undetermined,
    /// The coin has no read of the claimed payment: nothing can end the care as lost, and the claim is sent again
    /// without a look.
    NoLook,
}

/// The role of a version-two swap in the care of its own claim: the claim it sends and the payment it claims.
#[async_trait]
pub(super) trait V2OwnClaim: Sync {
    fn care_uuid(&self) -> &Uuid;
    /// The ticker of the claimed coin.
    fn claimed_ticker(&self) -> &str;
    /// How `claim` is named in a line or a text: its hash, or its bytes when they do not parse.
    fn claim_hash(&self, claim: &BytesJson) -> String;
    /// Reads whether `claim` has the required confirmations, waiting at most until `wait_until`.
    async fn read_claim(&self, claim: &BytesJson, wait_until: u64) -> Result<(), String>;
    /// Looks at the claimed payment, within `bound_secs`.
    async fn look_at_claimed_payment(&self, bound_secs: f64) -> V2ClaimLook;
    /// Whether the claimed coin's refund gate answers "can refund now" about the counterparty's payment, with that
    /// payment's lock time. A gate that cannot be read, or does not answer within `bound_secs`, counts as "not yet".
    async fn counterparty_can_refund(&self, bound_secs: f64) -> bool;
    /// Broadcasts the bytes of `claim` as they are.
    async fn broadcast_claim(&self, claim: &BytesJson) -> Result<String, String>;
    /// Builds and sends the claim anew after the current one was mined and failed; the answer is its bytes.
    async fn send_failed_claim_again(&self) -> Result<BytesJson, String>;
}

/// How the care of a version-two claim ended.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum V2ClaimCareEnd {
    /// The current claim has the required confirmations.
    Confirmed,
    /// The counterparty's refund of the claimed payment has the swap's confirmations: the claim is lost.
    Lost { claim: BytesJson, refund: String },
    /// The 30 days after the swap's last lock time passed with the current claim not confirmed.
    AtLimit { claim: BytesJson },
}

/// When the care of a claim ends by the wall clock: `limit_secs` (30 days) after `last_lock`, the latest lock time the
/// swap recorded (plan `claim-care-by-chain-time`, decision 9).
pub(super) fn v2_claim_care_end(last_lock: u64, limit_secs: u64) -> u64 { last_lock.saturating_add(limit_secs) }

/// The INFO line of the race: the counterparty can now refund the claimed payment and the claim is not confirmed.
pub(super) fn v2_race_open_line(uuid: &Uuid, ticker: &str, claim: &str) -> String {
    format!(
        "Swap {}: the counterparty can now refund its {} payment, and the claim {} is not confirmed yet",
        id_for_log(uuid),
        ticker,
        claim
    )
}

/// The text of the maker's refund state after the taker's refund of the taker payment ended the care of the claim.
fn maker_v2_claim_lost_text(ticker: &str, refund: &str, claim: &str) -> String {
    format!("The taker refunded the taker payment on {ticker} in {refund} before the claim {claim} was confirmed")
}

/// The reason of the maker's refund state after the taker's refund `refund` of the taker payment on `ticker` ended
/// the care of the claim `claim` (the Lost end); the manual recovery gives its refund attempt the same reason.
pub(super) fn maker_v2_claim_lost_reason(ticker: &str, refund: &str, claim: &str) -> AbortReason {
    AbortReason::TakerPaymentSpendNotConfirmedInTime(maker_v2_claim_lost_text(ticker, refund, claim))
}

/// The opening of the text of [`taker_v2_claim_lost_text`], the one test of that end in a saved event (see
/// [`is_taker_v2_claim_lost_text`]).
const TAKER_V2_CLAIM_LOST_OPENING: &str = "The maker refunded the maker payment on ";

/// The text of the taker's failed state after the maker's refund of the maker payment ended the care of the claim;
/// nothing of the taker is left to refund, as the maker's spend of the taker payment gave the secret.
fn taker_v2_claim_lost_text(ticker: &str, refund: &str, claim: &str) -> String {
    format!(
        "{TAKER_V2_CLAIM_LOST_OPENING}{ticker} in {refund} before the claim {claim} was confirmed; nothing of the taker is \
         left to refund"
    )
}

/// Whether `text`, the text of a taker's failed state, is that of the Lost end of the care of its claim
/// ([`taker_v2_claim_lost_text`]).
pub(super) fn is_taker_v2_claim_lost_text(text: &str) -> bool { text.starts_with(TAKER_V2_CLAIM_LOST_OPENING) }

/// What the taker's look makes of a spend of the maker payment it found, in the form of the maker's look
/// ([`super::swap_v2_common::maker_look_found`]). `is_refund` is the coin's answer, from the branch flags of the spend,
/// whether it is the maker's own refund of the maker payment. Then:
/// - a spend told to be the maker's refund is that refund (`false`);
/// - any other spend is the taker's claim (`true`) when the maker's secret can be read from it, as only the taker's key
///   signs the branch that takes that secret; a spend without it answers nothing the step may act on, so it is an
///   `Err` with a fixed text.
pub(super) fn taker_look_found<S, E>(
    is_refund: bool,
    extracted: Result<Vec<u8>, E>,
    spend: S,
) -> Result<Option<(bool, S)>, String> {
    if is_refund {
        return Ok(Some((false, spend)));
    }
    match extracted {
        Ok(_) => Ok(Some((true, spend))),
        Err(_) => Err(SPEND_SECRET_NOT_EXTRACTED.to_owned()),
    }
}

/// How a claim is named in a line or a text from the answer of its parse: its hash, or its bytes when they do not
/// parse.
pub(super) fn claim_display(hash: Result<String, String>) -> String {
    hash.unwrap_or_else(|bytes| format!("of bytes {bytes}"))
}

/// Where the maker's `TakerPaymentSpent` goes after the care of its claim.
#[derive(Debug)]
pub(super) enum MakerCareNext {
    /// Done: `Completed`.
    Completed,
    /// Lost: `MakerPaymentRefundRequired` with this reason; the refund state looks at the taker payment first (CRD
    /// ch.52 R21).
    RefundMakerPayment(AbortReason),
    /// The 30 days: `Aborted` with this reason, and nothing is sent after it.
    Aborted(AbortReason),
}

/// The maker's next state after `end`, the end of the care of its claim of the taker payment on `ticker`; `hash` parses
/// a claim (see [`claim_display`]).
pub(super) fn maker_care_next(
    end: V2ClaimCareEnd,
    ticker: &str,
    hash: impl Fn(&BytesJson) -> Result<String, String>,
) -> MakerCareNext {
    match end {
        V2ClaimCareEnd::Confirmed => MakerCareNext::Completed,
        V2ClaimCareEnd::Lost { claim, refund } => MakerCareNext::RefundMakerPayment(maker_v2_claim_lost_reason(
            ticker,
            &refund,
            &claim_display(hash(&claim)),
        )),
        V2ClaimCareEnd::AtLimit { claim } => MakerCareNext::Aborted(maker_own_claim_not_confirmed_reason(
            &own_claim_name(ticker, hash(&claim)),
        )),
    }
}

/// Where the taker's `MakerPaymentSpent` goes after the care of its claim.
#[derive(Debug)]
pub(super) enum TakerCareNext {
    /// Done: `Completed`.
    Completed,
    /// Lost or the 30 days: `Aborted` with this reason; nothing of the taker is refunded or sent after it.
    Aborted(AbortReason),
}

/// The taker's next state after `end`, the end of the care of its claim of the maker payment on `ticker`; `hash` parses
/// a claim (see [`claim_display`]).
pub(super) fn taker_care_next(
    end: V2ClaimCareEnd,
    ticker: &str,
    hash: impl Fn(&BytesJson) -> Result<String, String>,
) -> TakerCareNext {
    match end {
        V2ClaimCareEnd::Confirmed => TakerCareNext::Completed,
        V2ClaimCareEnd::Lost { claim, refund } => {
            let text = taker_v2_claim_lost_text(ticker, &refund, &claim_display(hash(&claim)));
            TakerCareNext::Aborted(AbortReason::MakerPaymentSpendNotConfirmedInTime(text))
        },
        V2ClaimCareEnd::AtLimit { claim } => TakerCareNext::Aborted(taker_own_claim_not_confirmed_reason(
            &own_claim_name(ticker, hash(&claim)),
        )),
    }
}

/// Cares for `claim`, the claim the swap's event holds, until it is confirmed, the counterparty's refund of the claimed
/// payment is confirmed, or `care_end` has passed (see the module documentation).
pub(super) async fn care_for_v2_claim<C: V2OwnClaim + ?Sized>(
    party: &C,
    claim: BytesJson,
    care_end: u64,
    pacing: ClaimWaitPacing,
) -> V2ClaimCareEnd {
    let ticker = party.claimed_ticker();
    let uuid = party.care_uuid();
    let interval = pacing.rebroadcast_interval_secs;
    let report = pacing.report;
    let entered_at = (pacing.now_secs)();
    let mut claim = claim;
    let mut next_broadcast = entered_at + interval;
    let mut next_look = entered_at + interval;
    // A read that answered "mined and failed" stops the broadcasts of that claim.
    let mut broadcast_stopped = false;
    let mut resends = 0u32;
    let mut race_open = false;
    let mut warned = false;
    loop {
        let now = (pacing.now_secs)();
        // A read waits at most until the end of the care, the next look and the next broadcast: the earliest of them.
        let mut read_until = care_end.min(next_look.max(now));
        if !broadcast_stopped {
            read_until = read_until.min(next_broadcast.max(now));
        }
        let error = match party.read_claim(&claim, read_until).await {
            Ok(()) => return V2ClaimCareEnd::Confirmed,
            Err(e) => e,
        };
        let hash = party.claim_hash(&claim);
        // The error text may name nodes: it goes to the debug log only.
        report(
            Level::Debug,
            format!(
                "Swap {}: the read of the confirmation of the {} claim {} ended without it: {}",
                id_for_log(uuid),
                ticker,
                hash,
                error
            ),
        );
        if !std::mem::replace(&mut warned, true) {
            report(
                Level::Warn,
                format!(
                    "Swap {}: the {} claim {} is not confirmed yet; it is read again until it is confirmed",
                    id_for_log(uuid),
                    ticker,
                    hash
                ),
            );
        }
        if (pacing.now_secs)() >= care_end {
            return V2ClaimCareEnd::AtLimit { claim };
        }
        // The urgency: the gate ends nothing, and a gate that cannot be read counts as "not yet".
        if !race_open && party.counterparty_can_refund(pacing.look_bound_secs).await {
            race_open = true;
            report(Level::Info, v2_race_open_line(uuid, ticker, &hash));
        }

        if is_mined_and_failed(&error) {
            broadcast_stopped = true;
            if resends < MAX_CLAIM_RESENDS {
                resends += 1;
                match party.send_failed_claim_again().await {
                    Ok(again) => {
                        report(
                            Level::Warn,
                            format!(
                                "Swap {}: the {} claim {} was mined but failed; the claim is sent again as {}",
                                id_for_log(uuid),
                                ticker,
                                hash,
                                party.claim_hash(&again)
                            ),
                        );
                        claim = again;
                        broadcast_stopped = false;
                        next_broadcast = (pacing.now_secs)() + interval;
                    },
                    Err(e) => report(
                        Level::Debug,
                        format!(
                            "Swap {}: sending the {} claim again failed: {}",
                            id_for_log(uuid),
                            ticker,
                            e
                        ),
                    ),
                }
            }
        } else {
            let broadcast_due = !broadcast_stopped && (pacing.now_secs)() >= next_broadcast;
            if broadcast_due || (pacing.now_secs)() >= next_look {
                if broadcast_due {
                    next_broadcast = (pacing.now_secs)() + interval;
                }
                let look = party.look_at_claimed_payment(pacing.look_bound_secs).await;
                next_look = (pacing.now_secs)() + interval;
                match look {
                    V2ClaimLook::Claimed(found) if found == claim => (),
                    V2ClaimLook::Claimed(found) => {
                        claim = found;
                        broadcast_stopped = false;
                        next_broadcast = (pacing.now_secs)() + interval;
                        report(
                            Level::Info,
                            format!(
                                "Swap {}: the {} payment is spent by {}, which carries the swap's secret; that claim is \
                                 read from now on",
                                id_for_log(uuid),
                                ticker,
                                party.claim_hash(&claim)
                            ),
                        );
                    },
                    V2ClaimLook::Refunded { refund, is_final: true } => return V2ClaimCareEnd::Lost { claim, refund },
                    V2ClaimLook::Refunded {
                        refund,
                        is_final: false,
                    } => report(
                        Level::Debug,
                        format!(
                            "Swap {}: the counterparty's refund {} of the {} payment is not confirmed yet; nothing is \
                             sent, and the care of the claim goes on",
                            id_for_log(uuid),
                            refund,
                            ticker
                        ),
                    ),
                    V2ClaimLook::Undetermined => report(
                        Level::Debug,
                        format!(
                            "Swap {}: the look at the {} payment gave no answer, nothing is sent",
                            id_for_log(uuid),
                            ticker
                        ),
                    ),
                    V2ClaimLook::Nothing | V2ClaimLook::NoLook if broadcast_due => {
                        report(
                            Level::Info,
                            format!(
                                "Swap {}: the {} claim {} is not confirmed yet; its bytes are broadcast again",
                                id_for_log(uuid),
                                ticker,
                                hash
                            ),
                        );
                        // The outcome changes nothing and is logged at debug level only.
                        let outcome = match party.broadcast_claim(&claim).await {
                            Ok(_) => "the servers took the claim's bytes".to_owned(),
                            Err(e) => format!("the servers did not take the claim's bytes: {e}"),
                        };
                        report(
                            Level::Debug,
                            format!("Swap {}: {} {}", id_for_log(uuid), ticker, outcome),
                        );
                    },
                    V2ClaimLook::Nothing | V2ClaimLook::NoLook => (),
                }
            }
        }
        Timer::sleep(pacing.read_retry_secs).await;
    }
}

// The manual recovery at the 30-day end ------------------------------------------------------------------------------

/// Whether `recover_funds_of_swap` recovers the 30-day end of a claim's care, and the taker's Lost end, by the family
/// of the claimed coin (plan `claim-care-by-chain-time`, decision 18).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClaimCareRecovery {
    /// The claimed coin is of the UTXO family: the end is recovered.
    Recovered,
    /// Version two with EVM is held out of release 0.7.0: the end keeps the "not recoverable" answer.
    HeldOut,
}

/// The claimed coin of a version-two swap of `swap_type`: the taker coin for the maker ([`MAKER_SWAP_V2_TYPE`]), the
/// maker coin for the taker.
pub(super) fn claimed_coin<T>(swap_type: u8, maker_coin: T, taker_coin: T) -> T {
    if swap_type == MAKER_SWAP_V2_TYPE {
        taker_coin
    } else {
        maker_coin
    }
}

/// Whether `my_swap_recovery_status` shows the 30-day end of a claim's care as recoverable by the claimed coin
/// `ticker`: its entry in the coins config of `ctx` has the protocol type "UTXO". The status reads the config, so its
/// answer does not depend on whether the coin is enabled, as for the refund endings; a missing entry, another type or
/// an entry that does not parse answers `false`.
///
/// The dispatch of `recover_funds_of_swap` tests the variant of the enabled coin instead, `MmCoinEnum::UtxoCoin`
/// ([`ClaimCareRecovery`]). The two agree: an entry of protocol type "UTXO" activates as that variant, the legacy
/// activation and the task activation alike, and no other type does.
pub(super) fn claim_care_end_shown_recoverable(ctx: &MmArc, ticker: &str) -> bool {
    let protocol = coins::coin_conf(ctx, ticker)["protocol"].clone();
    !protocol.is_null() && matches!(CoinProtocol::from_conf_json(protocol), Ok(CoinProtocol::UTXO))
}

/// What one manual recovery of a claim at the 30-day end of its care found and did. It makes one look at the claimed
/// payment, strict and bounded, and sends at most the recorded claim, once.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum ClaimRecovery {
    /// A spend of the claimed payment that carries the swap's secret is on the chain or waiting to be mined, named
    /// here: nothing is sent.
    OnChain { claim: String },
    /// The counterparty's refund of the claimed payment, named here, has the swap's confirmations: nothing is sent
    /// here; the role decides what follows.
    RefundedFinal { refund: String },
    /// The counterparty's refund is found but does not have the swap's confirmations yet: nothing is sent.
    RefundNotFinal { refund: String },
    /// A determined "nothing spent the payment": the recorded claim was broadcast once, with this answer.
    Broadcast(Result<String, String>),
    /// The look gave no answer, or the swap's event holds no payment to look at: nothing is sent.
    Unanswered,
}

/// One manual recovery of `claim`, the claim the swap's event holds, at the 30-day end of its care: one look at the
/// claimed payment within `bound_secs`, and the broadcast of `claim` only after a determined "nothing spent it".
pub(super) async fn recover_claim_at_care_end<C: V2OwnClaim + ?Sized>(
    party: &C,
    claim: &BytesJson,
    bound_secs: f64,
) -> ClaimRecovery {
    match party.look_at_claimed_payment(bound_secs).await {
        V2ClaimLook::Claimed(found) => ClaimRecovery::OnChain {
            claim: party.claim_hash(&found),
        },
        V2ClaimLook::Refunded { refund, is_final: true } => ClaimRecovery::RefundedFinal { refund },
        V2ClaimLook::Refunded {
            refund,
            is_final: false,
        } => ClaimRecovery::RefundNotFinal { refund },
        V2ClaimLook::Nothing => ClaimRecovery::Broadcast(party.broadcast_claim(claim).await),
        V2ClaimLook::Undetermined | V2ClaimLook::NoLook => ClaimRecovery::Unanswered,
    }
}

/// The answer when a spend of the claimed `payment` ("taker payment" or "maker payment") with the swap's secret,
/// `claim`, was found.
pub(super) fn claim_on_chain_answer(payment: &str, ticker: &str, claim: &str) -> String {
    format!("The claim {claim} of the {payment} on {ticker} is on the chain or waiting to be mined; nothing is sent")
}

/// The answer when the refund `refund` of the claimed `payment` by `refunder` ("taker" or "maker") is not confirmed
/// yet.
pub(super) fn refund_not_final_answer(refunder: &str, payment: &str, ticker: &str, refund: &str) -> String {
    format!(
        "The {refunder}'s refund {refund} of the {payment} on {ticker} is not confirmed yet; nothing is sent, run \
         `recover_funds_of_swap` again later"
    )
}

/// The answer when the look at the claimed `payment` gave no answer.
pub(super) fn claim_look_unanswered_answer(payment: &str, ticker: &str) -> String {
    format!(
        "The look at the {payment} on {ticker} gave no answer; nothing is sent, run `recover_funds_of_swap` again once \
         the coin answers"
    )
}

/// The answer when the servers did not take the broadcast of the recorded claim `claim`. Their error goes to the
/// debug log only.
pub(super) fn claim_broadcast_refused_answer(payment: &str, ticker: &str, claim: &str) -> String {
    format!(
        "The claim {claim} of the {payment} on {ticker} was broadcast again, and the servers did not take it; run \
         `recover_funds_of_swap` again later"
    )
}

/// The answer when the recorded claim does not parse on the claimed coin: nothing is sent.
pub(super) fn claim_not_parsed_answer(payment: &str, ticker: &str) -> String {
    format!("The recorded claim of the {payment} on {ticker} cannot be read; nothing is sent")
}

/// The taker's answer when the maker refunded the maker payment on `ticker`: `refund` names a refund the look found,
/// `None` stands for the swap's failed state that names it (the Lost end).
pub(super) fn taker_nothing_left_answer(ticker: &str, refund: Option<&str>) -> String {
    match refund {
        Some(refund) => format!(
            "The maker refunded the maker payment on {ticker} in {refund}; nothing of the taker is left to refund, and \
             nothing is sent"
        ),
        None => format!(
            "The maker refunded the maker payment on {ticker} before the claim was confirmed; nothing of the taker is \
             left to refund, and nothing is sent"
        ),
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::mm2::lp_swap::legacy_claim_wait::CLAIM_WAIT_PACING;
    use coins::swap_evidence::mined_and_failed;
    use futures::FutureExt;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    thread_local! {
        static NOW: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        static LINES: std::cell::RefCell<Vec<(Level, String)>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    fn clock() -> u64 { NOW.with(std::cell::Cell::get) }

    fn set_clock(at: u64) { NOW.with(|c| c.set(at)) }

    fn advance(secs: u64) { NOW.with(|c| c.set(c.get() + secs)) }

    fn collect(level: Level, line: String) { LINES.with(|l| l.borrow_mut().push((level, line))) }

    fn lines_at(level: Level) -> Vec<String> {
        LINES.with(|l| {
            l.borrow()
                .iter()
                .filter(|(at, _)| *at == level)
                .map(|(_, line)| line.clone())
                .collect()
        })
    }

    fn pacing(limit: u64) -> ClaimWaitPacing {
        ClaimWaitPacing {
            read_retry_secs: 0.,
            look_retry_secs: 0.,
            care_limit_secs: limit,
            now_secs: clock,
            pause_step: |secs| {
                advance(secs as u64);
                futures::future::ready(()).boxed()
            },
            report: collect,
            ..CLAIM_WAIT_PACING
        }
    }

    fn bytes(n: u8) -> BytesJson { BytesJson::from(vec![n]) }

    /// A scripted chain of one role: the answers of each kind of call in order, and what happened.
    #[derive(Default)]
    struct Script {
        /// The answers of the reads; "not confirmed yet" when used up.
        reads: VecDeque<Result<(), String>>,
        /// Whether a read without a scripted answer moves the clock to its limit, as the read of a claim that does not
        /// confirm does; otherwise it moves the clock by `read_secs`.
        reads_last: bool,
        read_secs: u64,
        /// The answers of the looks; `then_look` decides when used up, otherwise "nothing".
        looks: VecDeque<V2ClaimLook>,
        then_look: Option<fn(u64) -> V2ClaimLook>,
        /// The answers of the gate; `then_gate` decides when used up, otherwise "not yet".
        gates: VecDeque<bool>,
        then_gate: Option<fn(u64) -> bool>,
        /// The answers of the sends of a new claim; a new claim numbered from 100 when used up.
        sends: VecDeque<Result<BytesJson, String>>,
        /// What happened: "read", "look", "gate", "broadcast", "send", with the clock.
        ops: Vec<(String, u64)>,
        /// The claim each read and broadcast was given, and the limit of each read.
        read_claims: Vec<BytesJson>,
        read_limits: Vec<u64>,
        broadcasts: Vec<BytesJson>,
        /// After this many reads the next read never answers: the node stops.
        stop_after_reads: Option<usize>,
        /// Whether the node stopped.
        stopped: bool,
        /// Whether the servers refuse every broadcast.
        refuse_broadcasts: bool,
    }

    struct Party {
        uuid: Uuid,
        script: Mutex<Script>,
    }

    impl Party {
        fn new(script: Script) -> Party {
            LINES.with(|l| l.borrow_mut().clear());
            Party {
                uuid: Uuid::new_v4(),
                script: Mutex::new(script),
            }
        }

        fn with<R>(&self, f: impl FnOnce(&mut Script) -> R) -> R {
            let mut script = self.script.lock().unwrap();
            assert!(script.ops.len() < 50_000, "the care does not end with this script");
            f(&mut script)
        }

        fn note(&self, op: &str) { self.with(|s| s.ops.push((op.to_owned(), clock()))) }

        fn ops(&self) -> Vec<String> { self.with(|s| s.ops.iter().map(|(op, _)| op.clone()).collect()) }

        fn times_of(&self, op: &str) -> Vec<u64> {
            self.with(|s| s.ops.iter().filter(|(name, _)| name == op).map(|(_, at)| *at).collect())
        }
    }

    #[async_trait]
    impl V2OwnClaim for Party {
        fn care_uuid(&self) -> &Uuid { &self.uuid }

        fn claimed_ticker(&self) -> &str { "RIN" }

        fn claim_hash(&self, claim: &BytesJson) -> String { hex::encode(&claim.0) }

        async fn read_claim(&self, claim: &BytesJson, wait_until: u64) -> Result<(), String> {
            let stops = self.with(|s| {
                s.stopped = s.stop_after_reads == Some(s.read_claims.len());
                s.stopped
            });
            if stops {
                futures::future::pending::<()>().await;
            }
            self.note("read");
            self.with(|s| {
                s.read_claims.push(claim.clone());
                s.read_limits.push(wait_until);
                match s.reads.pop_front() {
                    Some(answer) => {
                        advance(s.read_secs);
                        answer
                    },
                    None => {
                        match s.reads_last {
                            true => advance(wait_until.saturating_sub(clock()).max(1)),
                            false => advance(s.read_secs),
                        }
                        Err("Waited too long until 1 for transaction to be confirmed".to_owned())
                    },
                }
            })
        }

        async fn look_at_claimed_payment(&self, _bound_secs: f64) -> V2ClaimLook {
            self.note("look");
            self.with(|s| match (s.looks.pop_front(), s.then_look) {
                (Some(look), _) => look,
                (None, Some(then)) => then(clock()),
                (None, None) => V2ClaimLook::Nothing,
            })
        }

        async fn counterparty_can_refund(&self, _bound_secs: f64) -> bool {
            self.note("gate");
            self.with(|s| match (s.gates.pop_front(), s.then_gate) {
                (Some(answer), _) => answer,
                (None, Some(then)) => then(clock()),
                (None, None) => false,
            })
        }

        async fn broadcast_claim(&self, claim: &BytesJson) -> Result<String, String> {
            self.note("broadcast");
            self.with(|s| {
                s.broadcasts.push(claim.clone());
                match s.refuse_broadcasts {
                    true => Err("refused by a.example:50002".to_owned()),
                    false => Ok("taken".to_owned()),
                }
            })
        }

        async fn send_failed_claim_again(&self) -> Result<BytesJson, String> {
            self.note("send");
            self.with(|s| {
                let number = s.ops.iter().filter(|(op, _)| op == "send").count() as u8;
                s.sends.pop_front().unwrap_or(Ok(bytes(100 + number)))
            })
        }
    }

    fn care(party: &Party, care_end: u64, limit: u64) -> V2ClaimCareEnd {
        common::block_on(care_for_v2_claim(party, bytes(1), care_end, pacing(limit)))
    }

    fn mined_failed() -> Result<(), String> { Err(format!("{} (receipt status failed)", mined_and_failed("01"))) }

    /// The swap's last lock time of these tests, and the old end of the care: that lock plus 3,700 s.
    const LOCK: u64 = 1_000_000;
    const OLD_END: u64 = LOCK + 3_700;
    const DAYS_30: u64 = 30 * 86_400;

    /// The care goes on past the old `max(own lock, entered) + 3700`: a claim confirmed a day after the lock ends it
    /// as done.
    #[test]
    fn the_care_goes_on_past_the_old_end_and_a_confirmed_claim_ends_it() {
        set_clock(LOCK - 600);
        let party = Party::new(Script {
            reads_last: true,
            then_look: Some(|_| V2ClaimLook::Nothing),
            ..Default::default()
        });
        // The read confirms once the clock is a day past the lock.
        party.with(|s| {
            let reads = ((LOCK + 86_400 - clock()) / 600) as usize + 1;
            s.reads = std::iter::repeat_n(Err("not confirmed yet".to_owned()), reads).collect();
            s.reads.push_back(Ok(()));
            s.read_secs = 600;
        });
        assert_eq!(
            care(&party, v2_claim_care_end(LOCK, DAYS_30), DAYS_30),
            V2ClaimCareEnd::Confirmed
        );
        assert!(clock() > OLD_END + 80_000, "{}", clock());
    }

    /// The 30-day end: the care ends with the claim it holds, and nothing is sent at or after it.
    #[test]
    fn the_30_day_end_holds_the_claim_and_sends_nothing_after_it() {
        set_clock(LOCK);
        let party = Party::new(Script {
            reads_last: true,
            ..Default::default()
        });
        let end = care(&party, v2_claim_care_end(LOCK, 5_000), 5_000);
        assert_eq!(end, V2ClaimCareEnd::AtLimit { claim: bytes(1) });
        let last_read = *party.times_of("read").last().unwrap();
        assert!(party.times_of("broadcast").iter().all(|at| *at < LOCK + 5_000));
        assert!(clock() >= LOCK + 5_000 && last_read < LOCK + 5_000);
        assert_eq!(
            party.ops().last().map(String::as_str),
            Some("read"),
            "{:?}",
            party.ops()
        );
        // No read waits past the end of the care.
        assert!(party.with(|s| s.read_limits.iter().all(|until| *until <= LOCK + 5_000)));
    }

    /// The Lost end: a refund that has the confirmations ends the care with the claim and the refund; one without them
    /// ends nothing.
    #[test]
    fn a_confirmed_refund_of_the_counterparty_ends_the_care_as_lost() {
        set_clock(LOCK);
        let party = Party::new(Script {
            reads_last: true,
            looks: [
                V2ClaimLook::Refunded {
                    refund: "r1".to_owned(),
                    is_final: false,
                },
                V2ClaimLook::Undetermined,
                V2ClaimLook::Refunded {
                    refund: "r1".to_owned(),
                    is_final: true,
                },
            ]
            .into(),
            ..Default::default()
        });
        let end = care(&party, v2_claim_care_end(LOCK, DAYS_30), DAYS_30);
        assert_eq!(end, V2ClaimCareEnd::Lost {
            claim: bytes(1),
            refund: "r1".to_owned()
        });
        assert_eq!(party.times_of("look").len(), 3);
        assert!(
            party.times_of("broadcast").is_empty(),
            "nothing is broadcast after a refund or no answer"
        );
    }

    /// The claim is sent again every interval with its bytes unchanged, after a look that found nothing; a look
    /// without an answer sends nothing that time. A coin without a look sends it again all the same.
    #[test]
    fn the_claim_is_sent_again_with_its_bytes_unchanged() {
        set_clock(LOCK);
        let party = Party::new(Script {
            reads_last: true,
            looks: [V2ClaimLook::Nothing, V2ClaimLook::Undetermined, V2ClaimLook::Nothing].into(),
            then_look: Some(|_| V2ClaimLook::NoLook),
            ..Default::default()
        });
        let end = care(&party, v2_claim_care_end(LOCK, 3_000), 3_000);
        assert_eq!(end, V2ClaimCareEnd::AtLimit { claim: bytes(1) });
        let broadcasts = party.with(|s| s.broadcasts.clone());
        assert_eq!(broadcasts, vec![bytes(1); 3], "{:?}", party.ops());
        assert_eq!(party.times_of("broadcast"), [600, 1_800, 2_400].map(|s| LOCK + s));
        assert!(party.with(|s| s.read_claims.iter().all(|claim| *claim == bytes(1))));
        assert!(!party.ops().contains(&"send".to_owned()), "nothing is built anew");
    }

    /// A claim that was mined and failed is built anew, at most three times in a run, and is read and broadcast from
    /// then on; a mined-and-failed read stops the broadcasts of that claim.
    #[test]
    fn a_mined_and_failed_claim_is_sent_anew_three_times_at_most() {
        set_clock(LOCK);
        let party = Party::new(Script {
            reads: [mined_failed(), Err("pending".to_owned())].into(),
            read_secs: 600,
            ..Default::default()
        });
        party.with(|s| s.reads.extend(std::iter::repeat_n(mined_failed(), 6)));
        let end = care(&party, v2_claim_care_end(LOCK, 6_000), 6_000);
        let claims = party.with(|s| s.read_claims.clone());
        assert_eq!(claims[1], bytes(101), "the new claim is read");
        assert_eq!(party.times_of("send").len(), 3);
        assert_eq!(party.with(|s| s.broadcasts.clone()), [bytes(101)], "{:?}", party.ops());
        assert!(matches!(end, V2ClaimCareEnd::AtLimit { .. }));
    }

    /// A spend with the swap's secret by another transaction than the current claim is adopted, read and broadcast.
    #[test]
    fn a_found_claim_with_the_secret_is_adopted() {
        set_clock(LOCK);
        let party = Party::new(Script {
            reads_last: true,
            looks: [V2ClaimLook::Claimed(bytes(9))].into(),
            ..Default::default()
        });
        party.with(|s| {
            s.reads = std::iter::repeat_n(Err("pending".to_owned()), 2).collect();
            s.reads.push_back(Ok(()));
            s.read_secs = 600;
        });
        assert_eq!(
            care(&party, v2_claim_care_end(LOCK, DAYS_30), DAYS_30),
            V2ClaimCareEnd::Confirmed
        );
        assert_eq!(party.with(|s| s.read_claims.last().cloned()), Some(bytes(9)));
    }

    /// An unreadable gate and unreadable reads and looks end nothing.
    #[test]
    fn an_unreadable_gate_read_or_look_ends_nothing() {
        set_clock(LOCK);
        let party = Party::new(Script {
            reads_last: true,
            then_look: Some(|_| V2ClaimLook::Undetermined),
            // "not yet" is also the answer of a gate that cannot be read.
            then_gate: Some(|_| false),
            ..Default::default()
        });
        let end = care(&party, v2_claim_care_end(LOCK, 20_000), 20_000);
        assert_eq!(end, V2ClaimCareEnd::AtLimit { claim: bytes(1) });
        assert!(lines_at(Level::Info)
            .iter()
            .all(|line| !line.contains("can now refund")));
        assert!(party.times_of("look").len() > 30);
    }

    /// With the race open, the reads, looks and broadcasts keep their interval past one hour and past 24 hours after
    /// the lock: the pauses do not grow. The race is said once.
    #[test]
    fn with_the_race_open_the_pauses_stay_at_their_interval_past_24_hours() {
        set_clock(LOCK - 1_200);
        let party = Party::new(Script {
            reads_last: true,
            then_gate: Some(|now| now >= LOCK),
            ..Default::default()
        });
        let end = care(&party, v2_claim_care_end(LOCK, 30 * 3_600), 30 * 3_600);
        assert!(matches!(end, V2ClaimCareEnd::AtLimit { .. }));
        let race = lines_at(Level::Info)
            .into_iter()
            .filter(|line| line.contains("can now refund its RIN payment"))
            .count();
        assert_eq!(race, 1);
        for op in ["read", "broadcast"] {
            let times = party.times_of(op);
            let late: Vec<u64> = times.iter().copied().filter(|at| *at > LOCK + 3_600).collect();
            assert!(late.iter().any(|at| *at > LOCK + 86_400), "{op}: {late:?}");
            for pair in late.windows(2) {
                assert!(pair[1] - pair[0] <= 600, "{op}: {pair:?}");
            }
        }
    }

    /// A restart in the middle resumes the care at the claim the swap's event holds and reaches the same end.
    #[test]
    fn a_restart_in_the_middle_reaches_the_same_end() {
        set_clock(LOCK);
        let refunded_late = |now: u64| match now >= LOCK + 4_000 {
            true => V2ClaimLook::Refunded {
                refund: "r7".to_owned(),
                is_final: true,
            },
            false => V2ClaimLook::Nothing,
        };
        let first = Party::new(Script {
            reads_last: true,
            stop_after_reads: Some(3),
            then_look: Some(refunded_late),
            ..Default::default()
        });
        // The node stops during the fourth read of the first run, before any end.
        common::block_on(async {
            let run = care_for_v2_claim(&first, bytes(1), v2_claim_care_end(LOCK, DAYS_30), pacing(DAYS_30)).boxed();
            let stopped = futures::future::poll_fn(|_| match first.with(|s| s.stopped) {
                true => std::task::Poll::Ready(()),
                false => std::task::Poll::Pending,
            });
            match futures::future::select(run, stopped.boxed()).await {
                futures::future::Either::Left((end, _)) => panic!("the first run ended: {end:?}"),
                futures::future::Either::Right(_) => (),
            }
        });
        assert!(clock() < LOCK + 4_000);
        let resumed = Party::new(Script {
            reads_last: true,
            then_look: Some(refunded_late),
            ..Default::default()
        });
        let end = care(&resumed, v2_claim_care_end(LOCK, DAYS_30), DAYS_30);
        assert_eq!(end, V2ClaimCareEnd::Lost {
            claim: bytes(1),
            refund: "r7".to_owned()
        });
        assert_eq!(resumed.with(|s| s.read_claims[0].clone()), bytes(1));
    }

    fn hash(claim: &BytesJson) -> Result<String, String> { Ok(hex::encode(&claim.0)) }

    /// The three ends of the care, each for the role's script: done after a day, lost at a confirmed refund, and the
    /// 30-day limit.
    fn the_three_ends() -> [V2ClaimCareEnd; 3] {
        let run = |script: Script, limit: u64| {
            set_clock(LOCK);
            let party = Party::new(script);
            let end = care(&party, v2_claim_care_end(LOCK, limit), limit);
            if !matches!(end, V2ClaimCareEnd::Confirmed) {
                // Nothing is sent at or after an end but the confirmed one.
                let last = party.ops().last().cloned();
                assert!(matches!(last.as_deref(), Some("read" | "look")), "{:?}", party.ops());
            }
            end
        };
        let done = run(
            Script {
                reads: std::iter::repeat_n(Err("pending".to_owned()), 144)
                    .chain([Ok(())])
                    .collect(),
                read_secs: 600,
                ..Default::default()
            },
            DAYS_30,
        );
        let lost = run(
            Script {
                reads_last: true,
                then_look: Some(|now| match now > OLD_END + 3_600 {
                    true => V2ClaimLook::Refunded {
                        refund: "ee55".to_owned(),
                        is_final: true,
                    },
                    false => V2ClaimLook::Nothing,
                }),
                ..Default::default()
            },
            DAYS_30,
        );
        let at_limit = run(
            Script {
                reads_last: true,
                ..Default::default()
            },
            8_000,
        );
        [done, lost, at_limit]
    }

    /// The maker: done is `Completed`; lost goes to the refund of the maker payment with the discriminant of a taker
    /// payment spend not confirmed in time and the text that names the refund; the 30 days are the maker's existing
    /// abort, with the opening phrase.
    #[test]
    fn the_maker_ends_done_lost_and_at_the_limit_in_their_states() {
        let phrase = super::super::swap_v2_common::OWN_CLAIM_NOT_CONFIRMED_PHRASE;
        let [done, lost, at_limit] = the_three_ends();
        assert!(matches!(maker_care_next(done, "RIN", hash), MakerCareNext::Completed));
        match maker_care_next(lost, "RIN", hash) {
            MakerCareNext::RefundMakerPayment(AbortReason::TakerPaymentSpendNotConfirmedInTime(text)) => assert_eq!(
                text,
                "The taker refunded the taker payment on RIN in ee55 before the claim 01 was confirmed"
            ),
            other => panic!("{other:?}"),
        }
        match maker_care_next(at_limit, "RIN", hash) {
            MakerCareNext::Aborted(AbortReason::InternalError(text)) => {
                assert!(text.starts_with(phrase), "{text}");
                assert!(
                    text.contains("RIN claim tx hash 01; it is not confirmed 30 days after"),
                    "{text}"
                );
            },
            other => panic!("{other:?}"),
        }
    }

    /// The taker: done is `Completed`; lost is the failed state of the claim, which names the maker's refund and says
    /// that nothing of the taker is left to refund; the 30 days are the taker's existing abort, with the opening
    /// phrase.
    #[test]
    fn the_taker_ends_done_lost_and_at_the_limit_in_their_states() {
        let phrase = super::super::swap_v2_common::OWN_CLAIM_NOT_CONFIRMED_PHRASE;
        let [done, lost, at_limit] = the_three_ends();
        assert!(matches!(taker_care_next(done, "RIN", hash), TakerCareNext::Completed));
        match taker_care_next(lost, "RIN", hash) {
            TakerCareNext::Aborted(AbortReason::MakerPaymentSpendNotConfirmedInTime(text)) => {
                assert!(text.starts_with("The maker refunded the maker payment on RIN in ee55 before the claim 01"));
                assert!(!text.contains(phrase.trim_end()), "{text}");
            },
            other => panic!("{other:?}"),
        }
        match taker_care_next(at_limit, "RIN", hash) {
            TakerCareNext::Aborted(AbortReason::MakerPaymentSpendNotConfirmedInTime(text)) => {
                assert!(text.starts_with(phrase), "{text}")
            },
            other => panic!("{other:?}"),
        }
    }

    /// The texts of the Lost end name the refund and the claim, and do not carry the opening phrase of the 30-day end.
    #[test]
    fn the_lost_texts_name_the_refund_and_the_claim() {
        let phrase = super::super::swap_v2_common::OWN_CLAIM_NOT_CONFIRMED_PHRASE.trim_end();
        let maker = maker_v2_claim_lost_text("BTC", "aa11", "bb22");
        assert_eq!(
            maker,
            "The taker refunded the taker payment on BTC in aa11 before the claim bb22 was confirmed"
        );
        let taker = taker_v2_claim_lost_text("RIN", "cc33", "dd44");
        assert!(taker.starts_with("The maker refunded the maker payment on RIN in cc33 before the claim dd44"));
        assert!(!maker.contains(phrase) && !taker.contains(phrase));
        assert!(is_taker_v2_claim_lost_text(&taker));
        assert!(!is_taker_v2_claim_lost_text(&maker));
        match taker_own_claim_not_confirmed_reason(&own_claim_name("RIN", Ok("dd44".to_owned()))) {
            AbortReason::MakerPaymentSpendNotConfirmedInTime(at_limit) => {
                assert!(!is_taker_v2_claim_lost_text(&at_limit))
            },
            other => panic!("the 30-day end of the taker: {other:?}"),
        }
    }

    /// The taker's look: a spend told by its branch flags to be the maker's refund is the refund, whatever it pushes;
    /// any other spend is the taker's claim only when the maker's secret is read from it.
    #[test]
    fn the_taker_look_tells_the_refund_by_its_flags_and_the_claim_by_the_secret() {
        let secret: Result<Vec<u8>, String> = Ok(vec![7; 32]);
        let none: Result<Vec<u8>, String> = Err("Secret not found".to_owned());
        assert_eq!(
            taker_look_found(true, secret.clone(), "spend"),
            Ok(Some((false, "spend")))
        );
        assert_eq!(
            taker_look_found(true, none.clone(), "spend"),
            Ok(Some((false, "spend")))
        );
        assert_eq!(taker_look_found(false, secret, "spend"), Ok(Some((true, "spend"))));
        assert_eq!(
            taker_look_found(false, none, "spend"),
            Err(SPEND_SECRET_NOT_EXTRACTED.to_owned())
        );
    }

    // The manual recovery at the 30-day end ------------------------------------------------------------------

    fn recover(party: &Party) -> ClaimRecovery { common::block_on(recover_claim_at_care_end(party, &bytes(1), 120.)) }

    /// One branch per answer of the look: only a determined "nothing spent it" sends, and it sends the recorded
    /// claim's bytes once; every other answer sends nothing.
    #[test]
    fn the_recovery_sends_the_recorded_claim_once_and_only_after_a_determined_nothing() {
        let cases = [
            (V2ClaimLook::Claimed(bytes(9)), ClaimRecovery::OnChain {
                claim: "09".to_owned(),
            }),
            (
                V2ClaimLook::Refunded {
                    refund: "ref".to_owned(),
                    is_final: true,
                },
                ClaimRecovery::RefundedFinal {
                    refund: "ref".to_owned(),
                },
            ),
            (
                V2ClaimLook::Refunded {
                    refund: "ref".to_owned(),
                    is_final: false,
                },
                ClaimRecovery::RefundNotFinal {
                    refund: "ref".to_owned(),
                },
            ),
            (V2ClaimLook::Undetermined, ClaimRecovery::Unanswered),
            (V2ClaimLook::NoLook, ClaimRecovery::Unanswered),
        ];
        for (look, expected) in cases {
            let party = Party::new(Script {
                looks: VecDeque::from([look.clone()]),
                ..Default::default()
            });
            assert_eq!(recover(&party), expected, "{look:?}");
            assert_eq!(party.ops(), ["look"], "only the look, nothing sent: {look:?}");
        }

        let party = Party::new(Script {
            looks: VecDeque::from([V2ClaimLook::Nothing]),
            ..Default::default()
        });
        assert_eq!(recover(&party), ClaimRecovery::Broadcast(Ok("taken".to_owned())));
        assert_eq!(party.ops(), ["look", "broadcast"]);
        assert_eq!(
            party.with(|s| s.broadcasts.clone()),
            [bytes(1)],
            "the recorded bytes, unchanged"
        );

        let party = Party::new(Script {
            looks: VecDeque::from([V2ClaimLook::Nothing]),
            refuse_broadcasts: true,
            ..Default::default()
        });
        assert!(matches!(recover(&party), ClaimRecovery::Broadcast(Err(_))));
        assert_eq!(party.ops(), ["look", "broadcast"]);
    }

    /// A model of the claimed coin's chain as the look reads it: a claim the servers took is seen by the next look,
    /// in a block or waiting (the UTXO spend search reads the server history, waiting entries included); a look may
    /// give no answer.
    #[derive(Clone, Copy, Debug)]
    struct Chain {
        /// The claim is seen on the chain or waiting.
        claim_seen: bool,
        /// The counterparty's refund is seen, final or not.
        refund: Option<bool>,
        /// The answers of the looks of the first and the second call: `false` gives no answer.
        looks_answer: [bool; 2],
        /// Whether the servers take a broadcast.
        servers_take: bool,
    }

    /// One node's view of [`Chain`]: a node that restarts between the calls keeps nothing but the chain.
    struct ChainParty {
        uuid: Uuid,
        chain: std::sync::Arc<Mutex<(Chain, usize)>>,
        broadcasts: std::sync::Arc<Mutex<Vec<bool>>>,
    }

    #[async_trait]
    impl V2OwnClaim for ChainParty {
        fn care_uuid(&self) -> &Uuid { &self.uuid }

        fn claimed_ticker(&self) -> &str { "RIN" }

        fn claim_hash(&self, claim: &BytesJson) -> String { hex::encode(&claim.0) }

        async fn read_claim(&self, _claim: &BytesJson, _wait_until: u64) -> Result<(), String> {
            panic!("the recovery reads no confirmation")
        }

        async fn look_at_claimed_payment(&self, _bound_secs: f64) -> V2ClaimLook {
            let mut state = self.chain.lock().unwrap();
            let (chain, call) = *state;
            state.1 += 1;
            if !chain.looks_answer[call.min(1)] {
                return V2ClaimLook::Undetermined;
            }
            match (chain.claim_seen, chain.refund) {
                (true, _) => V2ClaimLook::Claimed(bytes(1)),
                (false, Some(is_final)) => V2ClaimLook::Refunded {
                    refund: "ref".to_owned(),
                    is_final,
                },
                (false, None) => V2ClaimLook::Nothing,
            }
        }

        async fn counterparty_can_refund(&self, _bound_secs: f64) -> bool { panic!("the recovery asks no gate") }

        async fn broadcast_claim(&self, _claim: &BytesJson) -> Result<String, String> {
            let mut state = self.chain.lock().unwrap();
            let taken = state.0.servers_take;
            state.0.claim_seen |= taken;
            self.broadcasts.lock().unwrap().push(taken);
            match taken {
                true => Ok("taken".to_owned()),
                false => Err("refused".to_owned()),
            }
        }

        async fn send_failed_claim_again(&self) -> Result<BytesJson, String> { panic!("the recovery builds nothing") }
    }

    /// The property of two recoveries in a row, with and without a restart between them, over every chain of the
    /// model: at most one broadcast is taken in total, and no broadcast follows a taken one. The second call sees
    /// the first one's send by its look alone, a read of the chain, so a restart between the calls changes nothing.
    #[test]
    fn two_recoveries_in_a_row_send_at_most_once_in_total() {
        let mut chains = Vec::new();
        for claim_seen in [false, true] {
            for refund in [None, Some(false), Some(true)] {
                for first in [false, true] {
                    for second in [false, true] {
                        for servers_take in [false, true] {
                            chains.push(Chain {
                                claim_seen,
                                refund,
                                looks_answer: [first, second],
                                servers_take,
                            });
                        }
                    }
                }
            }
        }
        for chain in chains {
            for restart in [false, true] {
                let shared = std::sync::Arc::new(Mutex::new((chain, 0)));
                let broadcasts = std::sync::Arc::new(Mutex::new(Vec::new()));
                let node = || ChainParty {
                    uuid: Uuid::new_v4(),
                    chain: shared.clone(),
                    broadcasts: broadcasts.clone(),
                };
                let first_node = node();
                let first = common::block_on(recover_claim_at_care_end(&first_node, &bytes(1), 120.));
                let second = if restart {
                    drop(first_node);
                    common::block_on(recover_claim_at_care_end(&node(), &bytes(1), 120.))
                } else {
                    common::block_on(recover_claim_at_care_end(&first_node, &bytes(1), 120.))
                };
                let sent = broadcasts.lock().unwrap().clone();
                let taken = sent.iter().filter(|taken| **taken).count();
                assert!(taken <= 1, "{chain:?} restart {restart}: {sent:?}");
                if let Some(at) = sent.iter().position(|taken| *taken) {
                    assert_eq!(
                        at,
                        sent.len() - 1,
                        "{chain:?} restart {restart}: a send after a taken one"
                    );
                }
                if matches!(first, ClaimRecovery::Broadcast(Ok(_))) {
                    let seen = matches!(second, ClaimRecovery::OnChain { .. });
                    assert!(
                        seen || second == ClaimRecovery::Unanswered,
                        "{chain:?} restart {restart}"
                    );
                }
                // A seen claim, a refund, or a look without an answer sends nothing.
                if chain.claim_seen || chain.refund.is_some() {
                    assert!(sent.is_empty(), "{chain:?} restart {restart}: {sent:?}");
                }
            }
        }
    }

    /// The exact answer texts of the recovery branches.
    #[test]
    fn the_recovery_answers_name_the_payment_the_coin_and_what_is_sent() {
        assert_eq!(
            claim_on_chain_answer("taker payment", "BTC", "aa11"),
            "The claim aa11 of the taker payment on BTC is on the chain or waiting to be mined; nothing is sent"
        );
        assert_eq!(
            refund_not_final_answer("taker", "taker payment", "BTC", "bb22"),
            "The taker's refund bb22 of the taker payment on BTC is not confirmed yet; nothing is sent, run \
             `recover_funds_of_swap` again later"
        );
        assert_eq!(
            claim_look_unanswered_answer("maker payment", "RIN"),
            "The look at the maker payment on RIN gave no answer; nothing is sent, run `recover_funds_of_swap` again \
             once the coin answers"
        );
        assert_eq!(
            claim_broadcast_refused_answer("maker payment", "RIN", "cc33"),
            "The claim cc33 of the maker payment on RIN was broadcast again, and the servers did not take it; run \
             `recover_funds_of_swap` again later"
        );
        assert_eq!(
            claim_not_parsed_answer("maker payment", "RIN"),
            "The recorded claim of the maker payment on RIN cannot be read; nothing is sent"
        );
        assert_eq!(
            taker_nothing_left_answer("RIN", Some("dd44")),
            "The maker refunded the maker payment on RIN in dd44; nothing of the taker is left to refund, and nothing is \
             sent"
        );
        assert_eq!(
            taker_nothing_left_answer("RIN", None),
            "The maker refunded the maker payment on RIN before the claim was confirmed; nothing of the taker is left \
             to refund, and nothing is sent"
        );
        // No answer carries a node's text.
        for answer in [
            claim_broadcast_refused_answer("maker payment", "RIN", "cc33"),
            claim_look_unanswered_answer("maker payment", "RIN"),
        ] {
            assert!(!answer.contains("example") && !answer.contains("refused by"));
        }
    }
}
