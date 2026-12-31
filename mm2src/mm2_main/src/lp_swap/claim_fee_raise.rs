//! The raise of the fee of a pending legacy claim (plan `legacy-claim-finality-and-fee-raise`, parts 3 and 4).
//!
//! On a coin whose [`coins::SwapOps::raises_pending_claim_fee`] answers `true` (the EVM coins and the tokens with their
//! own cap, and, by the maintainer's decision of 2026-12-31, every standard UTXO coin but KMD and QTUM as a UTXO coin),
//! the maker's `STAGE-CONFIRM-SPEND` and the taker's `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` replace a claim that no look
//! shows mined with the same claim at a higher fee: signed with the same nonce on an EVM coin, spending the same
//! payment output on a UTXO coin. Every other coin never enters this module.
//!
//! On a UTXO coin the look also sees a claim that waits in a memory pool. A spend with the swap's secret that a look
//! finds there is adopted as on every coin, joins the variants held, and the raise goes on: the coin answers when a
//! variant is mined. When a raise is due it runs in the place of the broadcast of R138, which follows all the same when
//! the raise broadcast nothing, and while the raise has stopped for the run ([`RaiseStop`]) the broadcasts of R138 go on
//! alone. A broadcast of R138 that the servers refuse for its fee tells the raise the minimum they name, and on the
//! taker's side gets an attempt of its own ([`RaiseAsk::BroadcastRefused`]).
//!
//! The schedule: the first look and raise comes [`ClaimWaitPacing::raise_first_secs`] after the send of the claim,
//! then one every [`ClaimWaitPacing::raise_every_secs`], while the next one is before the half point between the send
//! of the first variant and the counterparty's refund time; from the half point on, one every
//! [`ClaimWaitPacing::raise_late_secs`]. A look that finds a spend with the swap's secret adopts it and nothing is
//! sent; a look without an agreed answer sends nothing; the schedule goes on either way. Raising has no end of its own
//! (plan `claim-care-by-chain-time`, Part A): it goes on until the care of the claim ends. Every raise also needs the
//! claimed coin's height to be above the height at the previous raise (decision 5): a raise that is due at an unmoved
//! height sends nothing, and the next one follows the schedule. A replacement sent for [`RaiseAsk::BroadcastRefused`]
//! needs no new block and keeps the previous height baseline, so the next raise may come at that same height. The cap
//! of the coin does not end it, on any coin: above the cap the coin sends one replacement at exactly the cap when that
//! is enough for the nodes, and otherwise nothing that time ([`ClaimReplacement::AtCap`]); each later raise computes
//! everything again, and the cap is warned about once per run.
//!
//! A replacement the nodes refuse for its signatures ([`ClaimReplacement::RefusedForSignatures`]) writes one line at
//! the error level with the step "claim fee raise", once per run, and the raise goes on as after any other answer that
//! did not take the replacement (CRD ch.51 §51.6M, status note of 2026-12-30, items 2 and 3).
//!
//! A replacement writes no swap event. It is written to the swap's recovery record as an entry of origin `swap`
//! ([`record_claim_variant`]), so a restart starts from the newest variant.

use super::legacy_claim_wait::{identifier, ClaimWaitPacing, OwnClaim};
use super::recovery_record::{newest_claim_entry_after, record_claim_variant};
use super::signature_refusal::{say_signature_refusal, CLAIM_FEE_RAISE_STEP};
use super::TransactionIdentifier;
use coins::utxo::claim_fee_raise::named_minimum_rate;
use coins::{ClaimReplacement, TransactionEnum};
use common::log::id_for_log;
use common::log::log_crate::Level;
use futures::compat::Future01CompatExt;

/// The raise of the fee of the claim in one run of a claim stage.
pub(super) struct ClaimRaise {
    /// The half point between the send of the first variant and the counterparty's refund time.
    half_point: u64,
    /// When the next look and raise is due.
    next_at: u64,
    /// The height of the claimed coin when the previous replacement was sent (decision 5): the next raise needs a
    /// height above it. `None` until a replacement was sent in this run.
    raised_at_height: Option<u64>,
    /// The variants of the claim this run holds, oldest first.
    variants: Vec<TransactionIdentifier>,
    /// The bytes of the first variant of the claim, whose worst-case fee sets the default cap of a token
    /// ([`coins::PendingClaimReplacement::first_variant`]).
    first: Vec<u8>,
    /// The bytes of the replacement the nodes last refused for its fee.
    fee_floor: Option<Vec<u8>>,
    /// The minimum the nodes named when they last refused a variant or a replacement for its fee, in base units per
    /// kilobyte ([`coins::PendingClaimReplacement::named_min_rate`]).
    named_min_rate: Option<u64>,
    /// Why the scheduled raises of this run have ended, once they have; the looks go on.
    stopped: Option<RaiseStop>,
    /// Whether the warning of the cap was written in this run.
    cap_warned: bool,
    /// Whether the line of a replacement refused for its signatures was written in this run (CRD ch.51 §51.6M, status
    /// note of 2026-12-30, item 3).
    signature_refusal_said: bool,
}

/// Why the scheduled raises of a run ended.
#[derive(Clone, Copy, Debug, PartialEq)]
enum RaiseStop {
    /// Another transaction of the node spends the output of the claim.
    OutputSpent,
    /// The claim cannot be replaced.
    NotReplaceable,
}

/// What asks for a raise.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum RaiseAsk {
    /// The schedule.
    Due,
    /// The servers refused the broadcast of the newest variant (R138) for its fee, so its bytes cannot get in any more.
    BroadcastRefused,
}

/// The moment of the next look and raise after `base`: `wait` seconds after it while that is before `half_point`,
/// otherwise the later of `late` seconds after it and the half point.
fn next_after(base: u64, wait: u64, late: u64, half_point: u64) -> u64 {
    let early = base.saturating_add(wait);
    if early < half_point {
        early
    } else {
        base.saturating_add(late).max(half_point)
    }
}

impl ClaimRaise {
    /// The raise of a stage whose first variant, `first`, was sent at `sent_at`; `variants` are the variants it holds,
    /// oldest first, and the newest of them was sent at `newest_sent_at`.
    fn new(
        variants: Vec<TransactionIdentifier>,
        first: Vec<u8>,
        sent_at: u64,
        newest_sent_at: u64,
        refund_at: u64,
        pacing: &ClaimWaitPacing,
    ) -> ClaimRaise {
        let half_point = sent_at.saturating_add(refund_at.saturating_sub(sent_at) / 2);
        ClaimRaise {
            half_point,
            next_at: next_after(
                newest_sent_at,
                pacing.raise_first_secs,
                pacing.raise_late_secs,
                half_point,
            ),
            raised_at_height: None,
            variants,
            first,
            fee_floor: None,
            named_min_rate: None,
            stopped: None,
            cap_warned: false,
            signature_refusal_said: false,
        }
    }

    /// Whether a look and raise is due at `now`.
    pub(super) fn is_due(&self, now: u64) -> bool { now >= self.next_at }

    /// The latest moment a read of the claim may wait until, at `now`: the next look and raise.
    pub(super) fn read_until(&self, now: u64) -> u64 { self.next_at.max(now) }

    /// [`Self::is_due`] on a coin whose claim is a UTXO transaction when `utxo` is set: there a raise that has stopped
    /// for the run is never due, so the broadcasts of R138 and their looks go on alone (plan part 4).
    pub(super) fn is_due_on(&self, now: u64, utxo: bool) -> bool {
        self.is_due(now) && !(utxo && self.stopped.is_some())
    }

    /// [`Self::read_until`] as [`Self::is_due_on`] has it: `None` for a raise that is never due again.
    pub(super) fn read_until_on(&self, now: u64, utxo: bool) -> Option<u64> {
        (!(utxo && self.stopped.is_some())).then(|| self.read_until(now))
    }

    /// Whether the next raise comes after `at`, the time of the next broadcast of R138: then the raise attempted now
    /// runs in the place of that broadcast, and otherwise R138 keeps its time (plan part 4).
    pub(super) fn is_the_last_before(&self, at: u64) -> bool { self.next_at > at }

    /// The newest variant held: the claim the broadcasts of R138 send on a UTXO coin (plan part 4).
    pub(super) fn newest(&self) -> Option<&TransactionIdentifier> { self.variants.last() }

    /// `claim`, a spend with the swap's secret that a look found, is held as a variant when it is not one already. It
    /// is put before the newest variant, which stays the newest (plan part 4).
    pub(super) fn hold(&mut self, claim: &TransactionIdentifier) {
        if self.variants.iter().any(|held| held.tx_hash == claim.tx_hash) {
            return;
        }
        let at = self.variants.len().saturating_sub(1);
        self.variants.insert(at, claim.clone());
    }

    /// The servers refused the broadcast of the bytes `sent` (R138) with the text `refusal`: when it is a refusal for
    /// the fee that names the servers' minimum, the next replacement pays at least that (plan part 4). A claim of a
    /// payment to a script hash has no witness, so the length of its bytes is its size.
    pub(super) fn note_refused_broadcast(&mut self, refusal: &str, sent: &[u8]) {
        if let Some(rate) = named_minimum_rate(refusal, sent.len() as u64) {
            self.named_min_rate = Some(rate);
        }
    }

    /// The scheduled raises end for `reason`. Answers whether that is news: the reason is said once.
    fn stop(&mut self, reason: RaiseStop) -> bool { self.stopped.replace(reason) != Some(reason) }

    /// A look before a raise is made at `now`: the next one follows the schedule, whatever the look finds.
    pub(super) fn attempted(&mut self, now: u64, pacing: &ClaimWaitPacing) {
        self.next_at = next_after(now, pacing.raise_every_secs, pacing.raise_late_secs, self.half_point);
    }

    /// `claim`, a new claim at another nonce, was sent at `now`, beside the variants held.
    pub(super) fn new_claim(&mut self, claim: &TransactionIdentifier, now: u64, pacing: &ClaimWaitPacing) {
        self.variants.push(claim.clone());
        self.fee_floor = None;
        self.named_min_rate = None;
        self.next_at = next_after(now, pacing.raise_first_secs, pacing.raise_late_secs, self.half_point);
    }

    /// `claim` was sent at `now` after the current claim was mined and failed (R130): it is the only variant held from
    /// now on, as the variants before it can no longer be mined, and the first variant of the claim.
    pub(super) fn restart_with(&mut self, claim: &TransactionIdentifier, now: u64, pacing: &ClaimWaitPacing) {
        self.variants.clear();
        self.first = claim.tx_hex.0.clone();
        self.new_claim(claim, now, pacing);
    }

    #[cfg(test)]
    pub(super) fn variants(&self) -> &[TransactionIdentifier] { &self.variants }
}

/// The start of the raise of a claim stage on a coin that raises the fee of a pending claim, whose stage holds `claim`
/// and was entered at `entered_at`. Answers the claim the stage reads from now on and the raise.
///
/// The first variant was sent when the saved swap recorded `claim`; without that moment, when the stage was entered.
/// After a restart the newest claim of the recovery record that ended after that moment is the newest variant and the
/// claim the stage reads; a look adopts an older variant that was mined. The first variant of the claim, whose
/// worst-case fee sets a token's default cap, is `claim`, the claim the swap's events record, also after a restart. A
/// saved swap or a recovery record that cannot be read gives no such claim, with one warning.
pub(super) async fn start_raise<C: OwnClaim + ?Sized>(
    party: &C,
    claim: &TransactionIdentifier,
    entered_at: u64,
    pacing: &ClaimWaitPacing,
) -> (TransactionIdentifier, ClaimRaise) {
    let coin = party.claim_coin();
    let ticker = coin.ticker();
    let uuid = party.claim_uuid();
    let warn = |what: &str, e: String| {
        (pacing.report)(
            Level::Warn,
            format!(
                "Swap {}: the {} could not be read, so the raise of the {} claim's fee starts from the recorded claim: {}",
                id_for_log(uuid),
                what,
                ticker,
                e
            ),
        )
    };
    let recorded_at = match party.claim_recorded_at().await {
        Ok(at) => at.filter(|at| *at > 0),
        Err(e) => {
            warn("saved swap", e);
            None
        },
    };
    let sent_at = recorded_at
        .map(|at| at / 1000)
        .filter(|at| *at <= entered_at)
        .unwrap_or(entered_at);
    let mut variants = vec![claim.clone()];
    // A token's default cap is four times its first fee: the first variant is the recorded claim, also after a
    // restart, whatever the recovery record holds.
    let first = claim.tx_hex.0.clone();
    let mut newest_sent_at = sent_at;
    if let Some(at) = recorded_at {
        match newest_claim_entry_after(party.claim_ctx(), uuid, ticker, &claim.tx_hash, at).await {
            Ok(Some((bytes, ended_at))) => match coin.tx_enum_from_bytes(&bytes) {
                Ok(tx) => {
                    variants.push(identifier(&tx));
                    newest_sent_at = (ended_at / 1000).clamp(sent_at, entered_at);
                },
                Err(e) => warn("newest claim of the recovery record", e),
            },
            Ok(None) => (),
            Err(e) => warn("recovery record", e),
        }
    }
    let mut raise = ClaimRaise::new(
        variants,
        first,
        sent_at,
        newest_sent_at,
        party.claimed_payment_lock(),
        pacing,
    );
    // Plan `claim-care-by-chain-time`, decision 5: the baseline of the first raise is the height of the claimed coin's
    // chain at the start of the care, which follows the send of the first variant at once; after a restart it is the
    // height at the resume. A height that cannot be read is taken at the first round that can read it.
    raise.raised_at_height = party.claim_coin().current_block().compat().await.ok();
    let current = raise.variants.last().cloned().unwrap_or_else(|| claim.clone());
    if current.tx_hash != claim.tx_hash {
        (pacing.report)(
            Level::Info,
            format!(
                "Swap {}: the {} claim {:02x} of the recovery record is the newest variant of the claim {:02x}; it is \
                 read from now on",
                id_for_log(uuid),
                ticker,
                current.tx_hash,
                claim.tx_hash
            ),
        );
    }
    (current, raise)
}

/// What a raise did, for the stage.
pub(super) enum RaiseEnd {
    /// The stage reads its current claim on.
    Unchanged,
    /// The stage reads its current claim on, and the attempt broadcast nothing: on a UTXO coin the broadcast of R138
    /// is still due (plan part 4).
    NothingBroadcast,
    /// The stage reads this claim from now on: a replacement that was sent, or a variant that is mined.
    Claim(TransactionIdentifier),
    /// No node knows a variant and another transaction may hold the nonce: the stage sends a new claim through its
    /// ordinary send.
    FreshClaimDue,
}

/// One raise of the fee of `claim`, the stage's current claim, which `ask` asks for. Once the scheduled raises of the
/// run have ended nothing is asked of the coin, with one exception: after the output of the claim was spent, or the
/// claim could not be replaced, a refused broadcast gets one attempt, as the servers may have dropped what stood in the
/// way (plan part 4). The scheduled raises stay ended whatever that attempt does.
pub(super) async fn raise_pending_claim<C: OwnClaim + ?Sized>(
    party: &C,
    raise: &mut ClaimRaise,
    claim: &TransactionIdentifier,
    pacing: &ClaimWaitPacing,
    ask: RaiseAsk,
) -> RaiseEnd {
    match (raise.stopped, ask) {
        (None, _) => (),
        (Some(RaiseStop::OutputSpent | RaiseStop::NotReplaceable), RaiseAsk::BroadcastRefused) => (),
        (Some(_), _) => return RaiseEnd::Unchanged,
    }
    let ticker = party.claim_coin().ticker();
    let uuid = id_for_log(party.claim_uuid());
    let report = pacing.report;
    // Plan `claim-care-by-chain-time`, decision 5: a raise on the schedule needs a new block since the previous one. A
    // height that cannot be read is no proof of one, so that raise sends nothing; the schedule goes on either way. A
    // broadcast that the servers refused for its fee gets its attempt whatever the height is.
    let height = match ask {
        RaiseAsk::Due => match party.claim_coin().current_block().compat().await {
            Ok(height) if raise.raised_at_height.is_some_and(|previous| height <= previous) => {
                report(
                    Level::Debug,
                    format!(
                        "Swap {}: the {} chain has no new block since the last raise of the claim's fee; nothing is \
                         replaced",
                        uuid, ticker
                    ),
                );
                return RaiseEnd::NothingBroadcast;
            },
            // No baseline yet (the height could not be read at the start): this height is it, and nothing is replaced.
            Ok(height) if raise.raised_at_height.is_none() => {
                raise.raised_at_height = Some(height);
                report(
                    Level::Debug,
                    format!(
                        "Swap {}: the height of the {} chain is the baseline of the raises of the claim's fee; nothing \
                         is replaced",
                        uuid, ticker
                    ),
                );
                return RaiseEnd::NothingBroadcast;
            },
            Ok(height) => Some(height),
            Err(_) => {
                report(
                    Level::Debug,
                    format!(
                        "Swap {}: the height of the {} chain could not be read, so the claim's fee is not raised this \
                         time",
                        uuid, ticker
                    ),
                );
                return RaiseEnd::NothingBroadcast;
            },
        },
        RaiseAsk::BroadcastRefused => None,
    };
    let variants: Vec<Vec<u8>> = raise.variants.iter().map(|variant| variant.tx_hex.0.clone()).collect();
    match party
        .replace_claim(
            &variants,
            &raise.first,
            raise.fee_floor.as_deref(),
            raise.named_min_rate,
        )
        .await
    {
        ClaimReplacement::Sent { tx, nonce, fee } => {
            let sent = identifier(&tx);
            let at_nonce = nonce.map(|nonce| format!(" at nonce {nonce}")).unwrap_or_default();
            report(
                Level::Info,
                format!(
                    "Swap {}: the {} claim {:02x} is not mined yet; it is replaced by {:02x}{}, {}",
                    uuid, ticker, claim.tx_hash, sent.tx_hash, at_nonce, fee
                ),
            );
            // Plan part 3: no event; the variant goes to the recovery record.
            record_claim_variant(party.claim_ctx(), party.claim_uuid(), ticker, &tx).await;
            if !raise.variants.iter().any(|held| held.tx_hash == sent.tx_hash) {
                raise.variants.push(sent.clone());
            }
            raise.fee_floor = None;
            raise.named_min_rate = None;
            raise.raised_at_height = height.or(raise.raised_at_height);
            RaiseEnd::Claim(sent)
        },
        ClaimReplacement::Mined(tx) => {
            let mined = identifier(&tx);
            report(
                Level::Debug,
                format!(
                    "Swap {}: the {} claim {:02x} is mined; nothing is replaced, and it is read from now on",
                    uuid, ticker, mined.tx_hash
                ),
            );
            match mined.tx_hash == claim.tx_hash {
                true => RaiseEnd::Unchanged,
                false => RaiseEnd::Claim(mined),
            }
        },
        ClaimReplacement::NonceTaken => RaiseEnd::FreshClaimDue,
        ClaimReplacement::AtCap { node_answered } => {
            // The cap ends no raise, on any coin: the next raise computes everything again from the pending variant,
            // so a refused fee or a minimum a node named no longer counts once fees have fallen; while they have not,
            // the nodes refuse or name it again.
            raise.fee_floor = None;
            raise.named_min_rate = None;
            if !std::mem::replace(&mut raise.cap_warned, true) {
                report(
                    Level::Warn,
                    format!(
                        "Swap {}: the {} claim {:02x} is not mined yet; its fee is not raised, because a replacement \
                         would cost more than the cap of the coin",
                        uuid, ticker, claim.tx_hash
                    ),
                );
            }
            nothing_broadcast_unless(node_answered)
        },
        ClaimReplacement::OutputSpent => {
            if raise.stop(RaiseStop::OutputSpent) {
                report(
                    Level::Info,
                    format!(
                        "Swap {}: the output of the {} claim is spent by another transaction of the node, which carries \
                         the claim; its fee is not raised in this run",
                        uuid, ticker
                    ),
                );
            }
            RaiseEnd::NothingBroadcast
        },
        ClaimReplacement::NotReplaceable { node_answered } => {
            if raise.stop(RaiseStop::NotReplaceable) {
                report(
                    Level::Info,
                    format!(
                        "Swap {}: the {} claim {:02x} cannot be replaced; its fee is not raised in this run",
                        uuid, ticker, claim.tx_hash
                    ),
                );
            }
            nothing_broadcast_unless(node_answered)
        },
        ClaimReplacement::RefusedForFee {
            tx: refused,
            named_min_rate,
        } => {
            refused_for_fee(raise, &refused, named_min_rate, &uuid, ticker, report);
            RaiseEnd::Unchanged
        },
        // CRD ch.51 §51.6M, status note of 2026-12-30, items 2 and 3: the line once in the run, and otherwise as an
        // answer that did not take the replacement; a refusal for the fee of the first replacement of the attempt is
        // the floor of the next one, as without the refusal for the signatures.
        ClaimReplacement::RefusedForSignatures {
            refusal,
            fee_floor,
            named_min_rate,
        } => {
            if !std::mem::replace(&mut raise.signature_refusal_said, true) {
                say_signature_refusal(
                    party.claim_uuid(),
                    party.claim_role(),
                    ticker,
                    CLAIM_FEE_RAISE_STEP,
                    refusal,
                );
            }
            match fee_floor {
                Some(refused) => refused_for_fee(raise, &refused, named_min_rate, &uuid, ticker, report),
                None => report(Level::Debug, not_replaced_line(&uuid, ticker, claim, NOT_TAKEN)),
            }
            RaiseEnd::Unchanged
        },
        ClaimReplacement::NotSent(reason) => {
            report(Level::Debug, not_replaced_line(&uuid, ticker, claim, &reason));
            RaiseEnd::NothingBroadcast
        },
        ClaimReplacement::NotTaken(reason) => {
            report(Level::Debug, not_replaced_line(&uuid, ticker, claim, &reason));
            RaiseEnd::Unchanged
        },
    }
}

/// The end of a raise that sent no replacement: whether a node answered a broadcast of the attempt decides whether the
/// broadcast of R138 is still due.
fn nothing_broadcast_unless(node_answered: bool) -> RaiseEnd {
    match node_answered {
        true => RaiseEnd::Unchanged,
        false => RaiseEnd::NothingBroadcast,
    }
}

/// The reason of the debug line of a replacement the nodes refused for its signatures, as the coin gives it for a
/// replacement that no server took.
const NOT_TAKEN: &str = "no server took the replacement";

/// A replacement `refused` that the nodes refused for its fee, naming `named_min_rate`: its debug line, and it is the
/// floor of the next attempt with that minimum.
fn refused_for_fee(
    raise: &mut ClaimRaise,
    refused: &TransactionEnum,
    named_min_rate: Option<u64>,
    uuid: &str,
    ticker: &str,
    report: fn(Level, String),
) {
    report(
        Level::Debug,
        format!(
            "Swap {}: the nodes refused the replacement {:02x} of the {} claim for its fee; the next one is raised from \
             it",
            uuid,
            refused.tx_hash(),
            ticker
        ),
    );
    raise.fee_floor = Some(refused.tx_hex());
    raise.named_min_rate = named_min_rate.or(raise.named_min_rate);
}

/// The debug line of a claim that was not replaced for `reason`, which names no node.
fn not_replaced_line(uuid: &str, ticker: &str, claim: &TransactionIdentifier, reason: &str) -> String {
    format!(
        "Swap {}: the {} claim {:02x} is not replaced this time: {}",
        uuid, ticker, claim.tx_hash, reason
    )
}

/// The new claim of a stage whose coin answered that another transaction may hold the nonce of the claim
/// ([`RaiseEnd::FreshClaimDue`]), sent through the ordinary send. Answers the claim when it was sent; a send that
/// failed and kept its transaction gets the entry of R118.
pub(super) async fn send_fresh_claim<C: OwnClaim + ?Sized>(
    party: &C,
    raise: &mut ClaimRaise,
    claim: &TransactionIdentifier,
    pacing: &ClaimWaitPacing,
) -> Option<TransactionIdentifier> {
    let ticker = party.claim_coin().ticker();
    let uuid = id_for_log(party.claim_uuid());
    match party.send_claim(None).compat().await {
        Ok(tx) => {
            let sent = identifier(&tx);
            (pacing.report)(
                Level::Warn,
                format!(
                    "Swap {}: no node knows the {} claim {:02x}, and another transaction may hold its nonce; sent a \
                     new claim {:02x}",
                    uuid, ticker, claim.tx_hash, sent.tx_hash
                ),
            );
            record_claim_variant(party.claim_ctx(), party.claim_uuid(), ticker, &tx).await;
            raise.new_claim(&sent, (pacing.now_secs)(), pacing);
            Some(sent)
        },
        Err(err) => {
            (pacing.report)(
                Level::Warn,
                format!(
                    "Swap {}: no node knows the {} claim {:02x}, and another transaction may hold its nonce; sending a \
                     new claim failed",
                    uuid, ticker, claim.tx_hash
                ),
            );
            let text = ERRL!("{}", err.get_plain_text_format());
            party.record_failed_claim(err.get_tx(), &text).await;
            None
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The schedule of plan part 3 with its default numbers: 600 s before the half point, 180 s from it on; a claim
    /// sent at or after the half point gets its first raise 180 s after its send.
    #[test]
    fn the_schedule_follows_the_half_point() {
        assert_eq!(next_after(1_000, 600, 180, 10_000), 1_600);
        assert_eq!(next_after(9_000, 600, 180, 10_000), 9_600);
        assert_eq!(next_after(9_500, 600, 180, 10_000), 10_000);
        assert_eq!(next_after(9_900, 600, 180, 10_000), 10_080);
        assert_eq!(next_after(10_000, 600, 180, 10_000), 10_180);
        assert_eq!(next_after(12_000, 600, 180, 10_000), 12_180);
    }
}
