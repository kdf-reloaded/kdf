# Plan: recovery of version-two swaps that ended at a capped read

**Status:** planning — **Last reviewed:** 2026-12-26

**CRD:** ch.51, the status note of 2026-11-26 on `recover_funds_of_swap` (the three recoverable
endings of a version-two swap) and the status note of 2026-12-26 after it (the gap this plan
closes); ch.52, the status notes on the bounds of the waits. Reloaded-original,
clean side. Target: the next version after 0.6.0.

> **Context:** written on 2026-12-26. A test of the 0.6.0 release candidate resumed a
> version-two taker swap with both servers of its taker coin blocked. The search for the
> maker's claim of the taker payment stayed undetermined until its bound, and the swap ended
> as aborted right after `TakerPaymentSent`. The abort text named `recover_funds_of_swap`, but
> the call refused the swap, because the ending is not one of the three it recovers. An
> earlier test of the same row passed because its search answered "no spend" after the lock
> time, so the swap entered the refund step and ended there. For 0.6.0 the gap is a known
> limitation (version-two swaps are not ready in that release); this plan builds the fix.

## 1. The gap

A step whose chain read stays undetermined waits until a bound and then ends in `Aborted`.
Every such abort text tells the user to fix the node list or set `swap_evidence_node` and then
run `recover_funds_of_swap`. The recovery accepts only an ending inside a refund step. Four
endings lie outside one, each with funds on chain:

- **E1, taker:** the search for the maker's claim of the taker payment, in `TakerPaymentSent` or
  `TakerPaymentSentAndPreimageSendingSkipped`; reason `MakerDidNotSpendInTime`; the taker payment is left on chain.
- **E2, taker:** the read of the maker payment's confirmation, in `MakerPaymentAndFundingSpendPreimgReceived`;
  reason `MakerPaymentNotConfirmedInTime`; the taker funding is left on chain.
- **E3, maker:** the search for the spend of the taker funding, in `MakerPaymentSentFundingSpendGenerated`; reason
  `FundingSpendError`; the maker payment is left on chain.
- **E4, maker:** the read of the taker payment's confirmation, in `TakerPaymentReceived` or
  `TakerPaymentReceivedPreimageSkipped`; reason `InternalError`; the maker payment is left on chain.

The abort text of these endings stops telling the user to add a second host and to call
`recover_funds_of_swap` while that call refuses; it names what the fix of this plan offers.

The state named is the one before `Aborted`. The states and reasons are those of the code at the 0.6.0 release
candidate.

## 2. The change (option A)

1. `recover_funds_of_swap` accepts each of the four endings, judged by the structure of the
   saved events as the three existing endings are: the last event is `Aborted` with the
   reason of the table, and the event before it is the state of the table.
2. It runs one attempt of the refund step that holds the funds, built from the saved events,
   with fresh reads and no wait, exactly as for the existing endings: E1 the refund of the
   taker payment, E2 the refund of the taker funding, E3 and E4 the refund of the maker
   payment. The abort reason is the step's reason.
3. The step's own reads come first. For E1 the look searches for the maker's claim of the
   taker payment: a claim whose secret matches the hash claims the maker payment
   (`SpentOtherPayment`); no claim refunds on determined reads; an undetermined read builds
   nothing. The same safety argument as in the note of 2026-11-26 holds: a record that ends
   this way for another cause is safe to recover, because every read is repeated.
4. A refund sent on one host's answer follows the existing rule (an entry with
   `sent_on_one_host`, confirmed by agreed reads).
5. No other change to a running swap: the bounds stay as they are, and only the abort texts of
   the four endings change (section 1).

## 3. Tests

1. The recovery gate accepts each of the four event lists (E1 in both of its states) and still
   refuses the same state followed by `Aborted` with any other reason.
2. E1 end to end over scripted nodes: both hosts undetermined, no refund and the "not
   determined" answer; one host back, `RefundedMyPayment` and an entry with
   `sent_on_one_host`; a found claim with the matching secret, `SpentOtherPayment`.
3. E2 to E4 end to end, one host back: the refund of the funding or of the maker payment.
4. The record of the 0.6.0 test row (the taker ending E1 after a resume) as a fixture.

## 4. Side note: attempt entries of refused calls

A call of `recover_funds_of_swap` that the gate refuses still adds an attempt entry
(`broadcast` `none`) to the swap's recovery record; twelve refused calls give twelve entries.
To be decided with this work: record no entry for a refused call, or keep one per call.

## 5. CRD work

A clean-side status note in ch.51 after the note of 2026-11-26 that adds the four endings to
the list, and a pointer in ch.52 after each of the four bound notes. Nothing cleared is edited.
No forbidden-class input is needed.

## 6. Built

2026-12-26: sections 1 to 3 in PR #NNN; section 4 is open, and a refused call still adds its attempt entry.
Where the code differs from the text above:

- After E3 the maker has not reached its claim step, so its recovery runs no look at the taker payment; after E4
  the look runs, with two agreeing hosts.
- For E1 the follow-up of a refund sent on one host's answer counts its 30 days from the lock time of the taker
  funding, because the saved events hold no refund-required event; it stays open longer than needed.
- The second states of E1 and E4 are stored as `TakerPaymentSentAndPreimageSendingSkipped` and
  `TakerPaymentReceivedAndPreimageValidationSkipped`.
- The refusal of every other ending now names both kinds of ending that are recovered.
