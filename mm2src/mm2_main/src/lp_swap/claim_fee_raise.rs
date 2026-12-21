//! The raise of the fee of a pending legacy claim (plan `legacy-claim-finality-and-fee-raise`, part 3).
//!
//! On a coin whose [`coins::SwapOps::raises_pending_claim_fee`] answers `true` (the EVM coins and the tokens with their
//! own cap), the maker's `STAGE-CONFIRM-SPEND` and the taker's `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` replace a claim that
//! no look shows mined with the same claim at a higher fee, signed with the same nonce by the coin. Every other coin
//! never enters this module.
//!
//! The schedule: the first look and raise comes [`ClaimWaitPacing::raise_first_secs`] after the send of the claim,
//! then one every [`ClaimWaitPacing::raise_every_secs`], while the next one is before the half point between the send
//! of the first variant and the counterparty's refund time; from the half point on, one every
//! [`ClaimWaitPacing::raise_late_secs`]. A look that finds a spend with the swap's secret adopts it and nothing is
//! sent; a look without an agreed answer sends nothing; the schedule goes on either way. Raising ends for good at the
//! stage's deadline, and at the cap of the coin, after which the looks go on without raises.
//!
//! A replacement writes no swap event. It is written to the swap's recovery record as an entry of origin `swap`
//! ([`record_claim_variant`]), so a restart starts from the newest variant.

use super::legacy_claim_wait::{identifier, ClaimWaitPacing, OwnClaim};
use super::recovery_record::{newest_claim_entry_after, record_claim_variant};
use super::TransactionIdentifier;
use coins::ClaimReplacement;
use common::log::id_for_log;
use common::log::log_crate::Level;
use futures::compat::Future01CompatExt;

/// The raise of the fee of the claim in one run of a claim stage.
pub(super) struct ClaimRaise {
    /// The half point between the send of the first variant and the counterparty's refund time.
    half_point: u64,
    /// When the next look and raise is due.
    next_at: u64,
    /// The stage's deadline, after which nothing is raised; `None` for a stage without one.
    end_at: Option<u64>,
    /// The variants of the claim this run holds, oldest first.
    variants: Vec<TransactionIdentifier>,
    /// The bytes of the first variant of the claim, whose worst-case fee sets the default cap of a token
    /// ([`coins::PendingClaimReplacement::first_variant`]).
    first: Vec<u8>,
    /// The bytes of the replacement the nodes last refused for its fee.
    fee_floor: Option<Vec<u8>>,
    /// The cap was reached: no replacement is tried again in this run, and the looks go on.
    at_cap: bool,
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
        end_at: Option<u64>,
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
            end_at,
            variants,
            first,
            fee_floor: None,
            at_cap: false,
        }
    }

    /// Whether a look and raise is due at `now`.
    pub(super) fn is_due(&self, now: u64) -> bool { now >= self.next_at && self.end_at.is_none_or(|end| now < end) }

    /// The latest moment a read of the claim may wait until, at `now`: the next look and raise.
    pub(super) fn read_until(&self, now: u64) -> u64 { self.next_at.max(now) }

    /// A look before a raise is made at `now`: the next one follows the schedule, whatever the look finds.
    pub(super) fn attempted(&mut self, now: u64, pacing: &ClaimWaitPacing) {
        self.next_at = next_after(now, pacing.raise_every_secs, pacing.raise_late_secs, self.half_point);
    }

    /// `claim`, a new claim at another nonce, was sent at `now`, beside the variants held.
    pub(super) fn new_claim(&mut self, claim: &TransactionIdentifier, now: u64, pacing: &ClaimWaitPacing) {
        self.variants.push(claim.clone());
        self.fee_floor = None;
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
/// and was entered at `entered_at`; `end_at` is the stage's deadline. Answers the claim the stage reads from now on and
/// the raise.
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
    end_at: Option<u64>,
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
    let raise = ClaimRaise::new(
        variants,
        first,
        sent_at,
        newest_sent_at,
        party.claimed_payment_lock(),
        end_at,
        pacing,
    );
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
    /// The stage reads this claim from now on: a replacement that was sent, or a variant that is mined.
    Claim(TransactionIdentifier),
    /// No node knows a variant and another transaction may hold the nonce: the stage sends a new claim through its
    /// ordinary send.
    FreshClaimDue,
}

/// One raise of the fee of `claim`, the stage's current claim, after a look that found the claimed payment unspent.
/// Nothing is asked of the coin once the cap was reached in this run.
pub(super) async fn raise_pending_claim<C: OwnClaim + ?Sized>(
    party: &C,
    raise: &mut ClaimRaise,
    claim: &TransactionIdentifier,
    pacing: &ClaimWaitPacing,
) -> RaiseEnd {
    if raise.at_cap {
        return RaiseEnd::Unchanged;
    }
    let ticker = party.claim_coin().ticker();
    let uuid = id_for_log(party.claim_uuid());
    let report = pacing.report;
    let variants: Vec<Vec<u8>> = raise.variants.iter().map(|variant| variant.tx_hex.0.clone()).collect();
    match party
        .replace_claim(&variants, &raise.first, raise.fee_floor.as_deref())
        .await
    {
        ClaimReplacement::Sent { tx, nonce, fee } => {
            let sent = identifier(&tx);
            report(
                Level::Info,
                format!(
                    "Swap {}: the {} claim {:02x} is not mined yet; it is replaced by {:02x} at nonce {}, {}",
                    uuid, ticker, claim.tx_hash, sent.tx_hash, nonce, fee
                ),
            );
            // Plan part 3: no event; the variant goes to the recovery record.
            record_claim_variant(party.claim_ctx(), party.claim_uuid(), ticker, &tx).await;
            if !raise.variants.iter().any(|held| held.tx_hash == sent.tx_hash) {
                raise.variants.push(sent.clone());
            }
            raise.fee_floor = None;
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
        ClaimReplacement::AtCap => {
            raise.at_cap = true;
            report(
                Level::Warn,
                format!(
                    "Swap {}: the {} claim {:02x} is not mined yet; its fee is not raised, because a replacement would \
                     cost more than the cap of the coin",
                    uuid, ticker, claim.tx_hash
                ),
            );
            RaiseEnd::Unchanged
        },
        ClaimReplacement::RefusedForFee(refused) => {
            report(
                Level::Debug,
                format!(
                    "Swap {}: the nodes refused the replacement {:02x} of the {} claim for its fee; the next one is \
                     raised from it",
                    uuid,
                    refused.tx_hash(),
                    ticker
                ),
            );
            raise.fee_floor = Some(refused.tx_hex());
            RaiseEnd::Unchanged
        },
        ClaimReplacement::NotSent(reason) => {
            report(
                Level::Debug,
                format!(
                    "Swap {}: the {} claim {:02x} is not replaced this time: {}",
                    uuid, ticker, claim.tx_hash, reason
                ),
            );
            RaiseEnd::Unchanged
        },
    }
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
