# Chapter 51 — Legacy (V1) Atomic-Swap State Machine

**Status:** driving-spec.

The two role-specific command-driven, event-sourced state machines that
execute the legacy (version-`1`) five-stage hash-time-locked-contract
atomic swap — their complete stage and event sets, every success,
failure, refusal and abort transition with its exact triggering
condition, the peer-to-peer message contract and timeout budget that
drives them, the per-stage reserved-funds semantics including release on
unsuccessful termination, and the fixed-width field expectations the
negotiation and swap-status messages impose on the wire.

## 51.1 Executive Summary

[Chapter 13](13-swap-version-negotiation.md) binds the version tag that
selects between the legacy swap protocol (value `1`) and the
version-two protocol (values `2` and `3`). Chapter 13 R4 names the
legacy value but deliberately does not specify the protocol it selects;
[chapter 14](14-state-machine-runtime.md) binds the generic persistent
state-machine runtime that the *version-two* paths of chapters 15, 16
and 17 are built on, and the legacy paths explicitly do **not** use that
runtime. [Chapter 44](44-database-persistence-and-migrations.md) binds
the persisted encoding of the legacy event vocabulary but not its
semantics. The legacy protocol itself — by far the most widely deployed
swap protocol on netid `8762` — has therefore had no governing chapter.
This chapter closes that gap.

The legacy swap is executed independently by both counterparties. Each
side runs a single-threaded loop over a *stage* value: the loop invokes
the handler for the current stage, the handler performs input/output and
returns a (possibly empty) ordered list of *events* plus the next stage,
each event is applied to in-memory state and appended to a persistent
per-swap event log, and the loop repeats until a handler returns no next
stage. The event log is the sole recovery record: on restart the last
persisted event alone determines which stage to resume at. There is no
compile-time transition validator, no reentrancy trait, and no storage
abstraction of the kind chapter 14 binds — the legacy machines predate
all of it and must not be retrofitted onto it, because doing so would
change the persisted log shape that deployed peers and graphical clients
already parse.

Three properties of the legacy machine are specified here for the first
time and are the practical reason this chapter exists:

1. **The refusal signal.** The negotiation acknowledgement carried on
   the wire is a boolean. Both a positive and a *negative* value are
   transmitted by conforming peers. A maker that rejects a taker's
   negotiation reply, for any of seven distinct reasons, transmits the
   negative value before terminating. A taker that receives the negative
   value terminates immediately and penalises the maker. An
   implementation that never emits the negative value leaves its
   counterparty waiting out the full receive budget on every rejected
   negotiation, and is therefore not wire conformant.
2. **Reservation release.** Every unfinished swap reserves trade volume
   and fee headroom against the node's tradable balance. The reservation
   is released by removing the swap from the in-memory running-swap
   registry when the run loop exits — including when it exits before any
   transaction has been broadcast. A registry that only releases the
   entry when the swap object is dropped, or that keys the reservation
   on whether a transaction was sent, permanently shrinks the node's
   tradable balance on every failed negotiation.
3. **Fixed-width key fields.** The negotiation message's public-key
   fields are fixed at 33 bytes on the wire and are rejected at any
   other length. Chains whose keys are not 33-byte secp256k1 values
   occupy the field by a dictated padding convention rather than by
   varying the length.

Bound rules R1–R7 cover the run loop and lifecycle; R8–R19 the maker
stage graph; R20–R32 the taker stage graph; R33–R40 the refusal and
abort contract; R41–R50A the message contract, timeout budget and
terminal status report;
R51–R58B the reserved-funds semantics and the registry and message-store
lifecycle; R59–R66 the wire field and type
expectations; R71–R73 the secret-hash algorithm selection; R67–R70 the
reference-version split.

## 51.2 Subsystem Shape

The substrate is two parallel role-specific machines plus four shared
services they both consume:

| Surface                          | Responsibility                                                                 |
| -------------------------------- | ------------------------------------------------------------------------------ |
| Maker stage machine              | Twelve stages, twenty-seven event types (R8–R19).                              |
| Taker stage machine              | Thirteen stages, thirty-one event types (R20–R32).                             |
| Per-swap message inbox           | Single-slot-per-message-kind store, sender-pinned (R41–R44).                    |
| Repeating broadcast service      | Re-transmits one message on an interval until cancelled (R45–R47).              |
| Running-swap registry            | Keyed set of live swaps; the sole source of trade-volume reservations (R51).    |
| Per-swap exclusion lock          | Time-to-live lock preventing two runners for one swap identifier (R5).          |

Both machines are anchored to the same per-swap publish-subscribe topic,
which is the swap topic prefix joined to the swap's identifier. All
legacy swap traffic for one swap, in both directions, travels on that
one topic.

The substrate has three external dependencies it does not own: the
coin-layer swap operations (payment construction, validation, spend,
refund, confirmation waiting), the fee descriptor and its arithmetic
bound by [chapter 08](08-fee-routing-engine.md), and the persistence
layer bound by [chapter 44](44-database-persistence-and-migrations.md).
For a UTXO coin with SPV configured, the coin-layer payment-validation
step this substrate calls (R17, R28) additionally performs the
proof-of-inclusion check bound by
[chapter 37](37-utxo-spv-and-block-header-validation.md) §37.6; this is
a property of what that opaque validation step can conclude, not of
this chapter's own timeout budgets or stage transitions, which are the
same whether or not SPV is configured for either coin.

**Chapter-bound identifiers.** The stage names used throughout this
chapter (`STAGE-START`, `STAGE-NEGOTIATE`, and the rest) are bound by
this chapter as its own contract surface. They are descriptive names for
positions in the state graph; they are not required to appear in any
implementation, and the graph is fully recoverable from the persisted
event vocabulary alone (R7). By contrast, every event-type name and
every message-kind name quoted in this chapter is externally dictated:
event-type names are the `type` discriminants of the persisted and
RPC-exposed event objects bound by chapter 44, and message-kind names
are the variant discriminants of the swap message envelope that a
counterparty must decode.

## 51.3 Bound Run-Loop and Lifecycle Contract

**R1.** *Two-value handler result.* Each stage handler MUST return a
pair: an optional next stage, and an ordered list of zero or more
events. Returning no next stage terminates the run. Every handler MUST
return successfully in normal operation; a stage's failure is expressed
as a failure *event* plus a next stage, never as a run-loop error. This
is what makes every failure path recoverable and inspectable rather than
losing the swap on an unwind.

**R2.** *Per-event ordering.* For each event a handler returns, in list
order, the runner MUST perform the following steps in exactly this
order:

1. evaluate the counterparty-penalty predicate for the event and, if it
   holds, record a time-bounded penalty against the counterparty's
   persistent public key (R40);
2. apply the event to the machine's in-memory state;
3. emit the event on the swap-status notification stream;
4. append the event, together with a millisecond timestamp, to the
   persistent per-swap event log and await completion of that append.

Only after every event of a handler's result has been appended may the
runner invoke the next stage's handler. A stage's wire output is
therefore always transmitted *before* the event describing it is
persisted; a crash between the two is recovered by the resumption rule
of R7 replaying the stage.

**R3.** *Persistence is blocking and fatal.* The event-log append of
R2 step 4 MUST be awaited. A failure to persist MUST NOT be swallowed
and MUST NOT allow the loop to advance, because the log is the only
recovery record and a gap in it silently changes the resume point.

**R4.** *Termination sequence.* When a handler returns no next stage,
the runner MUST, in order: mark the swap finished in persistent
storage; broadcast the node's own swap status to the swap topic (R48);
exit the loop; and then release the swap's entry in the running-swap
registry (R51). The registry release MUST occur on every exit path,
including exits caused by failure or refusal.

**R5.** *Single runner per swap.* Before any stage runs, the runner MUST
acquire a per-swap-identifier exclusion lock with a forty-second
time-to-live. If the lock is held, the runner MUST wait one full
time-to-live period and retry exactly once; if the lock is still held it
MUST abandon the run without emitting any event. While the run
proceeds, the lock MUST be refreshed on a thirty-second interval, i.e.
strictly more often than its time-to-live, so that a live runner never
appears expired.

> **Pointer (2026-11-22; passed the KDF Dirty Gate with its target).**
> The on-disk form of the persistence that R2 through R5 rely on, where a
> data directory is shared with a reference build, is bound by
> [Chapter 44](44-database-persistence-and-migrations.md) §44.9A: the lock
> file of R5 (its name, place, content form, and what the reference does with
> content it does not recognize) in R44.9A.6 through R44.9A.9, the saved-swap
> files behind the event log of R2 and R3 in R44.9A.10 through R44.9A.12, and
> the rules for RELOADED in R44.9A.13. This pointer changes no rule of this
> chapter.

> **Reloaded status note (2026-11-22, Reloaded-original; informative).** R5 is
> silent on a runner whose lock is no longer its own while the run proceeds.
> With PR #480 a RELOADED runner checks before each refresh that the lock
> still holds the value it wrote last (chapter 44 §44.9A, Reloaded status
> update). When it does not, the run is stopped where it stands, like an
> abrupt stop, with no event, and the swap is handed to the kick-start of a
> saved swap: that start takes the lock by this rule (wait one time-to-live,
> retry once, abandon without an event if still held) and, when it gets the
> lock, resumes the swap from its event log by R6 and R7. Detail: PR #480.

**R6.** *Two entry modes.* The runner MUST support starting a fresh swap
at `STAGE-START` and resuming a persisted swap from its event log. On
resume, if the log's last event yields no next stage, the swap is
already finished and the runner MUST abandon the run without emitting
any event.

> **Status note (2026-12-18, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15).** A finished legacy taker swap whose claim
> failed can be opened again by the node: the status note of 2026-12-18 at
> the end of §51.6M. No sentence above is changed.

**R7.** *Resumption is a total function of the last event.* Every event
type MUST map to exactly one resume stage, or to termination. The map is
bound per role by R19 and R32. Two consequences are load-bearing: the
resume point never depends on in-memory state, and a stage is replayed
in full when the crash occurred between its wire output and its event
append, so every stage handler MUST tolerate being re-executed after a
partial effect (for example, by first searching the chain for a payment
it may already have broadcast).

## 51.4 Bound Maker Stage Graph

**R8.** *Stage set.* The maker machine MUST have exactly twelve stages:
`STAGE-START`, `STAGE-NEGOTIATE`, `STAGE-AWAIT-TAKER-FEE`,
`STAGE-SEND-MAKER-PAYMENT`, `STAGE-AWAIT-TAKER-PAYMENT`,
`STAGE-VALIDATE-TAKER-PAYMENT`, `STAGE-SPEND-TAKER-PAYMENT`,
`STAGE-CONFIRM-SPEND`, `STAGE-REFUND-PREPARE`, `STAGE-REFUND-EXECUTE`,
`STAGE-REFUND-FINALIZE`, and `STAGE-FINISH`. `STAGE-FINISH` MUST emit
the terminal event and return no next stage.

**R9.** *Start.* `STAGE-START` MUST, in order: obtain the sender-side
trade-fee estimate for the maker coin at the swap-start approximation
stage; obtain the receiver-side trade-fee estimate for the taker coin;
verify the node's balance covers the maker volume plus both estimates,
excluding amounts already reserved by other swaps (R53); record the
current wall-clock second as the swap start time; and read the current
block height of both coins. Failure of any of these five steps MUST
emit `StartFailed` and transition to `STAGE-FINISH`. On success it MUST
emit `Started` carrying the swap's frozen parameter set and transition
to `STAGE-NEGOTIATE`.

**R10.** *Locktime derivation.* The `Started` parameter set MUST fix the
maker payment locktime as the swap start time plus the lock duration
scaled by the taker coin's maker-locktime multiplier, rounded up. The
lock duration itself is the negotiated payment locktime for the coin
pair. This value is what the counterparty independently recomputes and
compares in R11 and R25; it MUST NOT be re-derived later in the swap.

**R11.** *Negotiate.* `STAGE-NEGOTIATE` MUST begin repeatedly
broadcasting the maker's negotiation message (R41, R45) and then wait
for the taker's negotiation reply within the negotiation budget (R46).
It MUST then apply five acceptance checks, in this order:

| # | Check                                                                                      | On failure                       |
|---|---------------------------------------------------------------------------------------------|----------------------------------|
| 1 | The reply arrived within the receive budget.                                                | `NegotiateFailed`, refuse (R34)  |
| 2 | The absolute difference between the two sides' declared start times is at most 60 seconds.  | `NegotiateFailed`, refuse        |
| 3 | The taker's declared payment locktime equals the taker's declared start time plus the lock duration exactly. | `NegotiateFailed`, refuse |
| 4 | Each coin accepts the counterparty's declared swap-contract address for that coin.          | `NegotiateFailed`, refuse        |
| 5 | Each coin accepts the counterparty's declared per-coin hash-time-locked-contract public key as a well-formed key for that coin. | `NegotiateFailed`, refuse |

Every failure MUST transition to `STAGE-FINISH`. On success it MUST emit
`Negotiated`, carrying the taker's payment locktime, the two negotiated
swap-contract addresses, and the taker's two per-coin public keys, and
transition to `STAGE-AWAIT-TAKER-FEE`.

**R12.** *Clock-skew bound.* The 60-second bound of R11 check 2 is the
protocol's clock-agreement tolerance and MUST be exactly 60 seconds. It
is three times the peer-to-peer layer's per-peer clock-gap tolerance;
implementations MUST NOT widen it, because both sides derive locktimes
from their own clocks and check 3 would otherwise admit a pair whose
locktimes disagree.

**R13.** *Await taker fee.* `STAGE-AWAIT-TAKER-FEE` MUST begin
repeatedly broadcasting the *positive* negotiation acknowledgement
(R35) and wait for the taker's fee message within the fee budget (R46).
It MUST then: validate any payment instructions carried alongside the
fee against the maker's own secret hash, amount and maker-side lock
duration; compute the expected fee descriptor for the taker coin, the
maker coin ticker, the taker volume and the taker's taker-coin public
key; and — unless the descriptor is the no-fee form — decode and
validate the fee transaction against the expected sender, the expected
descriptor and the taker-coin start block. The output structure and
the one-sided value tolerance of that validation are bound by
[chapter 08](08-fee-routing-engine.md) R15B. Any failure MUST emit
`TakerFeeValidateFailed` and transition to `STAGE-FINISH`.

**R14.** *No-fee short circuit.* When the fee descriptor for the trade
is the no-fee form (on the legacy protocol this happens only through the
waiver of [chapter 08](08-fee-routing-engine.md) R15C / chapter 16 R7;
the version-two ticker exemption of chapter 16 R12B never applies here),
`STAGE-AWAIT-TAKER-FEE` MUST NOT require or decode a
fee transaction. It MUST emit `TakerFeeValidated` carrying an
empty transaction identifier — empty transaction bytes and empty hash
bytes — and proceed. The empty identifier is the dictated
representation of "no fee transaction exists" in the persisted log and
in the counterparty-visible status; it MUST NOT be replaced by an absent
field.

**R15.** *Fee-validation retries.* On-chain validation of the fee
transaction MUST be retried a bounded number of times with a fixed
delay between attempts before being treated as a failure, so that a
transaction not yet visible to the maker's node does not fail an
otherwise valid swap. Both the attempt bound and the delay are fixed
values shared with other fee-validating call sites and are not
per-swap-configurable.

**R16.** *Instructions event always emitted.* `STAGE-AWAIT-TAKER-FEE`
MUST emit `MakerPaymentInstructionsReceived` on the success path
regardless of whether instructions were present, carrying the validated
instructions or their absence. It MUST be emitted *before*
`TakerFeeValidated`. The event is a success event and resumes at the
same stage that produced it (R19), which is what makes the
re-entrant replay of R7 safe here.

**R17.** *Send maker payment and await taker payment.*
`STAGE-SEND-MAKER-PAYMENT` MUST first search the chain for a maker payment
it may already have broadcast, and adopt one it finds without a second
broadcast. Only if none is found MUST it check that the swap start time
plus one third of the lock duration has not passed, then construct and
broadcast the maker payment; either way it emits `MakerPaymentSent`,
transitioning to `STAGE-AWAIT-TAKER-PAYMENT`. Failure of the search, a
passed deadline, or failure to construct or broadcast MUST emit
`MakerPaymentTransactionFailed` and transition to `STAGE-FINISH` — this
is the last maker failure that terminates without a refund, because no
maker funds are yet committed. `STAGE-AWAIT-TAKER-PAYMENT` MUST then, in
order: assemble and repeatedly broadcast the maker payment message
(R45); wait for the maker payment to reach its required confirmation
count, with a deadline of the swap start time plus two fifths of the
lock duration; and wait for the taker's payment message for three
fifths of the lock duration. Failure to assemble the payment message
MUST emit `MakerPaymentDataSendFailed`; failure to confirm MUST emit
`MakerPaymentWaitConfirmFailed`; a missing, late or undecodable taker
payment MUST emit `TakerPaymentValidateFailed`. Each of these three MUST
be immediately followed by `MakerPaymentWaitRefundStarted` carrying the
refund deadline (R18) and MUST transition to `STAGE-REFUND-PREPARE`.

> **Pointer (2026-12-17, Reloaded-original, clean side).** A maker payment of
> a UTXO coin is saved before its broadcast, and one that a node refuses for a
> long chain of unconfirmed transactions is sent again: the status note of
> 2026-12-17 after R29. No sentence of R17 is changed.

**R18.** *Refund deadline and refund chain.* The maker's refund deadline
MUST be the maker payment locktime plus 3700 seconds. Every maker
failure occurring after `MakerPaymentSent` MUST route into the
three-stage refund chain: `STAGE-REFUND-PREPARE` notifies the taker coin
that a maker refund is beginning and emits `MakerPaymentRefundStarted`;
`STAGE-REFUND-EXECUTE` waits until the coin reports the
hash-time-locked contract refundable (polling, with a fixed retry delay
on transient errors), broadcasts the refund and emits
`MakerPaymentRefunded`, or emits `MakerPaymentRefundFailed` and goes to
`STAGE-FINISH`; `STAGE-REFUND-FINALIZE` notifies the taker coin of
refund success and emits `MakerPaymentRefundFinished`. For a coin that
refunds automatically the execute stage MUST instead wait for the coin's
own refund to complete and emit `MakerPaymentRefunded` with no
transaction identifier. For a shielded coin, when the refund becomes
permitted and what the refund transaction is are bound by
[chapter 39](39-zcash---z_coin-shielded-coin.md) R39.5.12, and for this
project R39.5.13 (Decision AP): the refund also waits for the chain's
median time past, and a refund rejected as non-final is retried instead
of ending in `MakerPaymentRefundFailed`. The taker chain of R31 follows
the same rules.

> **Status note (2026-12-13, Reloaded-original, clean side; maintainer
> decisions of 2026-12-12).** For Reloaded, a refund broadcast that ended
> with an error which kept the signed transaction is followed before
> `MakerPaymentRefundFailed` is emitted, on a coin that has the read for
> it: §51.6M (R140 to R144). No sentence of R18 is changed.

**R19.** *Maker event set and resume map.* The maker machine MUST use
exactly the twenty-seven event types below, with exactly these resume
stages. Twelve are success events and fifteen are error events; the
split MUST be exposed verbatim in the persisted record's
`success_events` and `error_events` arrays (R49).

| Event type                          | Class   | Resumes at                  |
|-------------------------------------|---------|-----------------------------|
| `Started`                           | success | `STAGE-NEGOTIATE`           |
| `StartFailed`                       | error   | `STAGE-FINISH`              |
| `Negotiated`                        | success | `STAGE-AWAIT-TAKER-FEE`     |
| `NegotiateFailed`                   | error   | `STAGE-FINISH`              |
| `MakerPaymentInstructionsReceived`  | success | `STAGE-AWAIT-TAKER-FEE`     |
| `TakerFeeValidated`                 | success | `STAGE-SEND-MAKER-PAYMENT`  |
| `TakerFeeValidateFailed`            | error   | `STAGE-FINISH`              |
| `MakerPaymentSent`                  | success | `STAGE-AWAIT-TAKER-PAYMENT` |
| `MakerPaymentTransactionFailed`     | error   | `STAGE-FINISH`              |
| `MakerPaymentDataSendFailed`        | error   | `STAGE-REFUND-PREPARE`      |
| `MakerPaymentWaitConfirmFailed`     | error   | `STAGE-REFUND-PREPARE`      |
| `TakerPaymentReceived`              | success | `STAGE-VALIDATE-TAKER-PAYMENT` |
| `TakerPaymentWaitConfirmStarted`    | success | `STAGE-VALIDATE-TAKER-PAYMENT` |
| `TakerPaymentValidatedAndConfirmed` | success | `STAGE-SPEND-TAKER-PAYMENT` |
| `TakerPaymentValidateFailed`        | error   | `STAGE-REFUND-PREPARE`      |
| `TakerPaymentWaitConfirmFailed`     | error   | `STAGE-REFUND-PREPARE`      |
| `TakerPaymentSpent`                 | success | `STAGE-CONFIRM-SPEND`       |
| `TakerPaymentSpendFailed`           | error   | `STAGE-REFUND-PREPARE`      |
| `TakerPaymentSpendConfirmStarted`   | success | `STAGE-CONFIRM-SPEND`       |
| `TakerPaymentSpendConfirmed`        | success | `STAGE-FINISH`              |
| `TakerPaymentSpendConfirmFailed`    | error   | `STAGE-REFUND-PREPARE`      |
| `MakerPaymentWaitRefundStarted`     | error   | `STAGE-REFUND-PREPARE`      |
| `MakerPaymentRefundStarted`         | error   | `STAGE-REFUND-EXECUTE`      |
| `MakerPaymentRefunded`              | error   | `STAGE-REFUND-FINALIZE`     |
| `MakerPaymentRefundFailed`          | error   | `STAGE-FINISH`              |
| `MakerPaymentRefundFinished`        | error   | `STAGE-FINISH`              |
| `Finished`                          | success | (terminates)                |

`MakerPaymentWaitRefundStarted` carries a refund deadline field; every
other error event carries a swap-error payload; the remaining events
carry the payloads bound by chapter 44 R44.8A.2.

The two intermediate stages not otherwise described are
`STAGE-VALIDATE-TAKER-PAYMENT`, which waits for the taker payment's
confirmations against a deadline of the swap start time plus four fifths
of the lock duration and then validates the payment's script, amount,
locktime, counterparty key and secret hash — emitting
`TakerPaymentWaitConfirmFailed` or `TakerPaymentValidateFailed` plus
`MakerPaymentWaitRefundStarted` into the refund chain on failure, and
`TakerPaymentValidatedAndConfirmed` on success — and
`STAGE-SPEND-TAKER-PAYMENT`, which first checks that the same four-fifths
deadline has not passed, then broadcasts the spend revealing the secret
and emits `TakerPaymentSpent` plus `TakerPaymentSpendConfirmStarted`.
`STAGE-CONFIRM-SPEND` waits for the spend's confirmations with the
refund deadline as its cut-off and emits `TakerPaymentSpendConfirmed`.

> **Status note (2026-11-23, Reloaded-original, clean side; maintainer decisions
> of 2026-11-22 and 2026-11-23).** Under §51.6G R100, when the validation of the
> taker payment in `STAGE-VALIDATE-TAKER-PAYMENT` answers that its read is
> undetermined, the maker repeats the validation every 15 seconds until the
> deadline of that stage (the swap start time plus four fifths of the lock
> duration). At the deadline, or on any other error, it emits
> `TakerPaymentValidateFailed` and goes into the refund chain as stated above.

> **Status note (2026-12-09, Reloaded-original, clean side; maintainer
> decisions LKC and LKD of 2026-12-09, LKJ, LKL and LKQ of 2026-12-10).** In
> `STAGE-CONFIRM-SPEND`, a claim of the taker payment that was mined and
> failed is sent again before the maker falls back to the refund chain
> (§51.6L R130 and R133). Each resend uses a higher gas limit, a run makes
> at most three of them, and none is recorded as an event. The four-fifths
> deadline of the spend stage does not bind a resend. On a UTXO-based taker
> coin, a claim that is not confirmed is broadcast again (R138). No sentence
> of R19 is changed.

> **Status note (2026-12-11, Reloaded-original, clean side; maintainer
> decision of 2026-12-11).** `STAGE-SEND-MAKER-PAYMENT` of R17 has a second
> bound for a new send: the maker starts none later than 600 s after it
> validated the taker fee. The status note of 2026-12-11 after R29 in §51.5
> states it, together with what the stage does after a send that ended with
> an error. No sentence of R17 is changed.

## 51.5 Bound Taker Stage Graph

**R20.** *Stage set.* The taker machine MUST have exactly thirteen
stages: `STAGE-START`, `STAGE-NEGOTIATE`, `STAGE-SEND-TAKER-FEE`,
`STAGE-AWAIT-MAKER-PAYMENT`, `STAGE-VALIDATE-MAKER-PAYMENT`,
`STAGE-SEND-TAKER-PAYMENT`, `STAGE-AWAIT-TAKER-PAYMENT-SPEND`,
`STAGE-SPEND-MAKER-PAYMENT`, `STAGE-CONFIRM-MAKER-PAYMENT-SPEND`,
`STAGE-REFUND-PREPARE`, `STAGE-REFUND-EXECUTE`, `STAGE-REFUND-FINALIZE`,
and `STAGE-FINISH`.

> **Status note (2026-12-09, Reloaded-original, clean side; maintainer
> decisions LKC and LKD of 2026-12-09).** Reloaded runs
> `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` as §51.6L (R128 to R132) binds. The
> stage reads the confirmation of the taker's own claim, sends a claim that
> was mined and failed again, and never leads into the refund chain. No
> sentence of R20 is changed.

**R21.** *Start.* `STAGE-START` MUST obtain three trade-fee estimates —
the fee to send the taker fee transaction, the taker payment's own trade
fee, and the fee to spend the maker payment — verify the balance covers
the taker volume plus the dex fee plus those estimates excluding other
swaps' reservations, and read both coins' current block heights. Any
failure MUST emit `StartFailed` and transition to `STAGE-FINISH`.

**R22.** *Taker deadlines.* The `Started` parameter set MUST fix:

| Derived value                | Definition                                                        |
|------------------------------|-------------------------------------------------------------------|
| taker payment locktime       | swap start time + lock duration                                   |
| maker-payment wait deadline  | swap start time + two fifths of the lock duration                 |
| taker-fee send deadline      | swap start time + one third of the lock duration                  |
| taker refund deadline        | taker payment locktime + 3700 seconds                             |

The taker's locktime is one lock duration where the maker's is the lock
duration scaled by the maker-locktime multiplier (R10); this asymmetry
is the protocol's safety margin and MUST be preserved.

**R23.** *Negotiate — receive first.* Unlike the maker, the taker's
`STAGE-NEGOTIATE` MUST *first* wait for the maker's negotiation message
within the negotiation budget, and only then reply. This ordering is
what makes the maker the party that adjudicates the negotiation and the
taker the party that can be refused.

**R24.** *Taker acceptance checks.* On receiving the maker's negotiation
message the taker MUST apply, in order: the same 60-second start-time
agreement check as R11 check 2; a check that the maker's declared
payment locktime equals the maker's declared start time plus *twice* the
lock duration; and per-coin acceptance of both declared swap-contract
addresses. Any failure MUST emit `NegotiateFailed` and transition to
`STAGE-FINISH`. The taker MUST NOT transmit a refusal signal — the
refusal signal is maker-directional only (R33).

> **Status note (2026-11-22, KDF Spec Reader, round 0.5.0-27; passed the KDF
> Dirty Gate with §51.6F).** How an EVM coin judges a declared swap-contract
> address, and the case in which the taker selects its own fallback contract
> instead of ending the swap, are recorded in §51.6F R98–R99. R24 is not
> edited.

**R25.** *Taker locktime expectation asymmetry.* The taker's expectation
in R24 is start time plus twice the lock duration, whereas the maker's
expectation in R11 check 3 is start time plus one lock duration. This
asymmetry is not an error and MUST be preserved exactly; it mirrors R22.

**R26.** *Reply then await acknowledgement.* After its checks pass, the
taker MUST derive its own negotiation reply — echoing the maker's secret
hash and the two negotiated swap-contract addresses, and carrying its
own two per-coin public keys and its own start time and payment
locktime — begin repeatedly broadcasting it (R45), and wait for the
negotiation acknowledgement within the negotiation budget. It MUST then
apply two further checks:

| # | Check                                                | On failure                      |
|---|------------------------------------------------------|---------------------------------|
| 6 | An acknowledgement arrived within the budget.        | `NegotiateFailed`, `STAGE-FINISH` |
| 7 | The acknowledgement's boolean value is positive.     | `NegotiateFailed`, `STAGE-FINISH` |

Check 7 is the taker's handling of the refusal signal and MUST be
present. On success the taker MUST emit `Negotiated` carrying the
maker's payment locktime, the maker's secret hash, the two negotiated
swap-contract addresses and the maker's two per-coin public keys, and
transition to `STAGE-SEND-TAKER-FEE`.

**R27.** *Send taker fee.* `STAGE-SEND-TAKER-FEE` MUST first check that
the taker-fee send deadline of R22 has not passed, emitting
`TakerFeeSendFailed` and transitioning to `STAGE-FINISH` if it has. It
MUST then compute the fee descriptor from the taker coin, the maker coin
ticker, the taker volume and the taker's own taker-coin public key. If
the descriptor is the no-fee form it MUST NOT broadcast anything and
MUST emit `TakerFeeSent` with the empty transaction identifier of R14.
Otherwise it MUST broadcast the fee transaction, emitting
`TakerFeeSendFailed` and transitioning to `STAGE-FINISH` on failure and
`TakerFeeSent` on success.

> **Status note (2026-12-13, Reloaded-original, clean side; maintainer
> decisions of 2026-12-12).** For Reloaded, a fee broadcast that ended with
> an error which kept the signed transaction is followed before
> `TakerFeeSendFailed` is emitted, on a coin that has the read for it:
> §51.6M (R140 to R144). No sentence of R27 is changed. The coin families
> of R27a item 6 have no such read, so their fee stage is as R27a states;
> an EVM coin sends its fee as R27 states and is followed by §51.6M. The
> text of `TakerFeeSendFailed` carries the placeholder of R27a item 2 in
> place of signed fee bytes after a wait of §51.6M as well.

**R27a.** *The taker fee is saved before it is broadcast.*
*(Reloaded-original, maintainer's decision of 2026-12-13; how the fee stage
meets R7 for a coin family of item 6.)* Within one swap at most one fee
transaction can be mined. The fee stage signs a fee transaction, saves its
bytes in the swap's own saved record, and broadcasts them only once the save
is durable. A fee stage that runs again broadcasts the saved bytes and signs
nothing. A second fee transaction is signed only to replace one that the
backend refused for its fee (item 4).

1. *Order.* The checks of R27 come first, also when the stage runs again:
   the deadline, the readiness of both coins (§51.6G), the no-fee
   descriptor. Then: a record that holds saved bytes goes to item 3;
   otherwise the coin signs, the swap saves, and the coin broadcasts. A
   save that fails emits `TakerFeeSendFailed`, and nothing was broadcast.
2. *Where the bytes are saved.* In one optional field of the taker's saved
   record, outside the event list, written with the durable replace of an
   event (ch.44 R44.8A.6). There is no new event and no new event type, and
   a record written by an earlier build loads unchanged. The field is in no
   RPC answer, no report and no statistics copy, and an error text of the
   stage that would quote the bytes carries a placeholder in their place.
   So before `TakerFeeSent` the bytes are in no answer, report or copy that
   the node makes; that event carries the fee transaction, as it always
   has. The field may stay in the record after `TakerFeeSent`. A save is
   refused when the record already holds other bytes, unless this run of
   the stage handed those bytes to its save before (the exception of item
   4); nothing is then broadcast, the record keeps the bytes it held, and
   the stage emits `TakerFeeSendFailed`. A save of the bytes the record
   already holds succeeds and writes nothing. The save reads the record
   once and then writes it; it does not serialize two writers of one
   record.
3. *Broadcast of saved bytes.* The coin first asks its backend for the
   transaction by its id. A transaction the backend shows, waiting or
   mined, counts as sent, and nothing is broadcast. Otherwise the bytes are
   broadcast as they are. An answer that means the backend already has the
   transaction, waiting or in a block, counts as sent. After any other
   error the backend is asked once more, and only if it still does not show
   the transaction is the error returned. The same one more look follows
   the first broadcast of newly signed bytes.
4. *No replacement, with one exception.* Saved bytes that cannot be
   broadcast and that the backend does not show end the stage with
   `TakerFeeSendFailed`; the stage does not sign another fee for the swap.
   The exception is inside a single send: the repeat at a raised fee rate
   after a refusal for a fee below the node's minimum (ch.38 R38.6.6o) signs
   a second transaction in place of the refused one. It is saved before its
   broadcast, so the record holds the bytes about to be broadcast, and it
   spends at least one input of the refused one, so at most one of the two
   can be mined.
5. *Inputs.* The save runs inside the coin's own send, while the family's
   exclusion of the fee's inputs from its other sends is held. A refused
   broadcast leaves the inputs free, as before.
6. *Families.* The rule holds for standard UTXO coins, BCH and QTUM, and for
   a shielded coin in Light mode (ch.39, status note of 2026-12-13 after
   R39.8.0ap). Every other family sends its fee as R27 states until it
   implements the two coin calls of this rule; a record that holds saved
   bytes for such a family ends the stage with `TakerFeeSendFailed`.
7. *Unchanged.* `TakerFeeSent` and its fields, the fee message of R45, the
   maker's validation of the fee, and both payment stages.

> **Notes to R27a (2026-12-13, as built; maintainer's decisions of that
> date).**
>
> - *A full node without a transaction index.* Asked by id, such a node
>   shows a waiting transaction only. A saved fee that is already mined is
>   then recognized by the node's answer to the broadcast, which says that
>   the transaction is already in the chain (item 3). Kept as built.
> - *Imported records.* `import_swaps` takes a taker record as it is given,
>   the field of item 2 included. Kept as built.

> **Status note (2026-12-16, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15).** *More families of R27a.* The rule holds for
> the families below too, in addition to those of item 6. No existing
> sentence is changed.
>
> 1. *A failed save.* In every family the error of a fee that could not be
>    saved holds no transaction, because that transaction was not broadcast.
>    When it is a repeat at a raised fee rate that could not be saved, the
>    send ends there, and the error does not say that the repeat was refused.
> 2. *QRC20.* The fee is a transfer of the token in a QTUM transaction. It
>    is saved and broadcast as the fee of a UTXO coin is, every repeat at a
>    raised fee rate included (item 4; chapter 38, the status note of
>    2026-12-16 before T38.6.6o.1), and its inputs are held by the guard
>    that every QRC20 send of the coin takes (item 5).
> 3. *SLP.* The fee is a transfer of the token in a transaction of the
>    platform coin. The token's check of a signed transaction comes before
>    the save, so a transaction that the check refuses is neither saved nor
>    broadcast, and the stage ends with `TakerFeeSendFailed`. Saved bytes
>    that the backend does not show are checked again before they are
>    broadcast. The guard of the platform coin is held from the listing of
>    the outputs to the entry of the spent ones, and an accepted broadcast
>    enters the token outputs and the plain outputs of the fee. There is no
>    repeat at a raised fee rate.
> 4. *Siacoin.* The saved bytes are the JSON of the signed transaction. Each
>    input carries a proof that is valid for one chain state, the basis,
>    which the JSON does not hold (chapter 20, R-W11). For this family item
>    3 reads: the proofs may change, the id and the signature do not. Before
>    saved bytes are broadcast, the unspent outputs of the own address are
>    listed, the mempool included, and each input gets the listed output
>    with its present proof; the transaction goes out with the basis of that
>    listing. A listing during which the basis changed is made again, and so
>    is one of several pages that lacks an input, because an output spent
>    between two pages can hide it; there are three listings at most. An
>    input that is still missing, or an id that would change, ends the send
>    with an error, and nothing is broadcast. The backend is asked for the
>    transaction once more before such an error is returned, as after a
>    failed broadcast (item 3). The error of a missing input says that this
>    run broadcast nothing and that the fee may have been sent before.
>    The event and the record hold the transaction as it was signed.
>    Siacoin has no lock on inputs between the listing and the broadcast, so
>    item 5 does not hold for it: two sends at the same moment can pick one
>    input, and the second is refused, as before. The save makes that time
>    longer by one write of the record. There is no repeat at a raised fee
>    rate. An error text carries the placeholder of item 2 also in place of
>    the JSON.
> 5. *A shielded coin in native mode.* The rule holds as in Light mode
>    (chapter 39, the status note of 2026-12-16 after R39.8.0ap). No swap
>    can use it while chapter 39 R39.11.1a refuses that mode.
> 6. *An EVM coin and its tokens.* The fee is saved after it is signed and
>    before a node gets it, under the lock that orders the sends of the
>    address. When the save fails, no nonce is recorded. So the sentence of
>    the status note of 2026-12-13 after R27 that an EVM coin sends its fee
>    as R27 states no longer holds; that its failed send is followed by
>    §51.6M still does. For saved bytes the coin first reads the state of
>    the transaction (§51.6M R141):
>    - a node returns it, or it is mined and succeeded: it is sent;
>    - it is mined and failed, or it is gone: the stage ends with
>      `TakerFeeSendFailed`;
>    - it is not taken: the same bytes are broadcast, after the look at the
>      nonce of chapter 35 (the status note of 2026-12-16 after R35.1.12);
>    - the read does not decide, or the broadcast was not made or not
>      taken: the stage follows the transaction as §51.6M states.
>
>    Bytes that are not a transaction of the coin's own address end the
>    stage with `TakerFeeSendFailed`, and no node is asked.
> 7. *Not covered.* A coin of the TRON family sends its fee as R27 states.
>    A coin family whose swaps are switched on later gets the two calls of
>    this rule first.

> **Status note (2026-12-17, Reloaded-original, clean side).** *No signed
> transaction in the text of a failed broadcast.* The last part of item 2
> of R27a holds for every broadcast of a UTXO-based coin (the standard UTXO
> coins, BCH, QTUM, and the SLP and QRC20 tokens), not for the taker fee
> only. When a server or a full node refuses a transaction, or does not
> answer, the error carries a placeholder in place of the transaction's
> hex, also where the answer quotes it. Everything else in the error stays,
> as the node reads from it why the transaction was refused. The answer of
> the check that an SLP transaction gets before its broadcast is treated
> alike. The debug form of a transaction that an error keeps is its id, for
> every coin family.
>
> Limits: a server that quotes a part of the transaction, or quotes it in
> another form than hex, is quoted as it answered, and so is an answer of
> the light-wallet server of a shielded coin.

> **Pointer (2026-12-30, Reloaded-original, clean side).** The same
> save-first order holds for the taker funding and the maker payment of a
> version-two swap on standard UTXO coins. Their bytes are saved in a file
> of the swap's own, not in a field of a saved record. A step that runs
> again broadcasts them as item 3 states. See
> [Chapter 52](52-swap-v2-state-machine.md), the status note of 2026-12-30
> after R44. R27a is unchanged.

**R28.** *Await and validate maker payment.* `STAGE-AWAIT-MAKER-PAYMENT`
MUST repeatedly broadcast the taker fee message (R45) and wait for the
maker payment message within the maker-payment budget (R46). Failure to
assemble the fee message, a receive timeout, invalid payment
instructions, or an undecodable maker payment MUST each emit
`MakerPaymentValidateFailed` and transition to `STAGE-FINISH`. On
success it MUST emit, in order, `TakerPaymentInstructionsReceived`,
`MakerPaymentReceived` and `MakerPaymentWaitConfirmStarted`.
`STAGE-VALIDATE-MAKER-PAYMENT` MUST then wait for the maker payment's
confirmations with the maker-payment wait deadline of R22 as its cut-off
— emitting `MakerPaymentWaitConfirmFailed` on timeout — and validate the
payment, emitting `MakerPaymentValidateFailed` on rejection. Both
transition to `STAGE-FINISH`: up to and including this point the taker
has committed only the dex fee, and there is nothing to refund.

> **Status note (2026-11-23, Reloaded-original, clean side; maintainer decisions
> of 2026-11-22 and 2026-11-23).** Under §51.6G R100, when the validation of the
> maker payment answers that its read is undetermined, the taker repeats the
> validation every 15 seconds until the maker-payment wait deadline of R22. At
> the deadline, or on any other error, it emits `MakerPaymentValidateFailed` as
> this rule states.

> **Status note (2026-12-12, as built).** For an EVM coin (ETH and ERC20 on
> the legacy path), a payment validation whose contract read shows the payment
> as sent, but whose node does not return the payment transaction, now answers
> an undetermined read instead of a refusal. This holds on every read path:
> one node without a policy, two nodes that agree under R100, and the node
> named by `swap_evidence_node`. So the repeat of this note, and the maker's
> under R17, reads again until the stage's deadline. A transaction that is
> returned and does not match is refused at once, and so is a contract state
> other than sent, as before. TRON validates through its own path and is
> unchanged. Tests: on each read path, a missing transaction is undetermined,
> a later read that returns it validates, and a wrong amount or a refunded
> state is refused at once.

**R29.** *Send taker payment.* `STAGE-SEND-TAKER-PAYMENT` MUST first
search the chain for a taker payment it may already have broadcast. Only
if none is found MUST it check that the maker-payment wait deadline has
not passed: the swap's stored `maker_payment_wait`, the swap start time
plus two fifths of the lock duration, the same deadline the taker's wait
for the maker payment's confirmations uses. Failure of the search or a passed deadline MUST emit
`TakerPaymentTransactionFailed` and transition to `STAGE-FINISH`. On
success it MUST emit `TakerPaymentSent`. This search-before-deadline
ordering is required by R7: a replayed stage must not refuse to continue
a swap whose payment is already on chain merely because the send window
has since closed.

> **Reloaded status note (2026-11-22, Reloaded-original; informative).** R17
> and R29 let a failed search end the swap. For a swap that the kick-start
> resumes with the payment stage as its next stage, this project asks the
> search again within a bound and then waits without sending, as the status
> note of 2026-11-22 after T39.11.5A.1 in
> [chapter 39](39-zcash---z_coin-shielded-coin.md) records. Every other swap
> keeps R17 and R29 as written. The event sets and resume maps of R19 and R32
> are unchanged. Detail: PR #489.

> **Status note (2026-11-28, Reloaded-original, clean side; maintainer
> decision of 2026-11-28).** For an EVM coin, R17 and R29 no longer end the
> swap when the search for the own payment cannot decide, or when the send
> ends with an error that kept the signed transaction. No existing sentence
> is changed.
>
> 1. *A search that cannot decide.* An EVM coin answers every search that
>    cannot decide with an error that carries the mark of an undetermined
>    read (§51.6G): a failed read of the contract's state, of the block
>    number, of the payment events or of the payment transaction; an event
>    without a transaction hash; an event whose transaction the node does
>    not return; a state that reports a payment while no event is found. A
>    failed read is named by its kind, without the node's error text. Where
>    R100 applies to the coin, the state read is agreed by two nodes, each
>    at its own tip, or taken from the trusted node. "Not sent" is answered
>    only for an agreed state `Uninitialized`; a disagreement, too few
>    answers and a silent trusted node are undetermined.
> 2. *What the stage does with it.* A swap that the kick-start did not
>    resume at the payment stage treats an answer with the mark as the
>    status note of 2026-11-22 after T39.11.5A.1 in
>    [chapter 39](39-zcash---z_coin-shielded-coin.md) describes for a
>    resumed swap. It asks again every 30 s, at most 10 times counting the
>    first and not later than 10 min after the stage began; "sent" adopts
>    the payment, and "not sent" goes on to the deadline check and the
>    send. After that nothing is sent any more, and it asks every 120 s
>    until the refund deadline of R18: "sent" adopts the payment, "not
>    sent" ends the stage with the payment-failed event, and so does an
>    answer that is still undetermined at the refund deadline, with a text
>    that names `recover_funds_of_swap`. An error without the mark ends the
>    stage with the payment-failed event at once, as R17 and R29 state, at
>    any attempt. A resumed swap asks again after every error, as before.
> 3. *A send that ended with an error.* When the error kept no signed
>    transaction, or the coin has no read for such a send, the stage ends
>    with the payment-failed event at once, as before. An EVM coin has the
>    read when the kept transaction is the swap's payment call; the
>    approval of a token is not. The payment is then treated as possibly
>    sent: nothing is sent again, and the read is asked at the pace of
>    item 2 until the refund deadline. A payment the contract holds is
>    adopted, and the swap goes on as after a successful send
>    (`MakerPaymentSent`, `TakerPaymentSent`), so its refund chain covers
>    the payment. "Not sent" is answered only while the contract's state
>    is `Uninitialized` (agreed where R100 applies) and either the kept
>    transaction is mined and failed, or no node of the coin returns it
>    and another transaction has used its nonce. Two such answers in a
>    row, 30 s apart, end the stage with the payment-failed event and the
>    send's error. A transaction that no node returns while its nonce is
>    unused, one that a node returns and that is not mined, one that is
>    mined while the state is still `Uninitialized`, a failed read and a
>    disagreement are undetermined and asked again. A send that no node
>    took and whose nonce stays unused is therefore asked until the
>    refund deadline. An answer still undetermined at the refund deadline
>    ends the stage with the payment-failed event; its text says that
>    nothing more was sent and names `recover_funds_of_swap`.
> 4. *Kept as it was.* No event is written while the stage waits, so a
>    restart resumes at the payment stage. A definite "not sent", a passed
>    send deadline, an error without the mark and a send error without a
>    kept transaction end with the payment-failed event as before. For an
>    answer with the mark, and for the read after a failed send, the stored
>    text and the warnings name the kind of the last error only. The reads
>    and the sends of the other coin families, the event sets and the
>    resume maps of R19 and R32 are unchanged. The stage acts on the mark
>    whichever coin gives it: a coin of another family whose search, agreed
>    under R100, is undetermined is asked again as item 2 says. No other
>    family has a read for a failed send. Detail: PR #558.

> **Status note (2026-12-03, Reloaded-original, clean side; maintainer
> decision of 2026-12-03).** The stage of item 2 of the note above asks at
> most 12 times, not 10, as the status note of 2026-12-03 before T39.11.5A.2
> in [chapter 39](39-zcash---z_coin-shielded-coin.md) records; the pace and
> the bound of 10 min are unchanged. No existing sentence is changed.
> Detail: PR #574.

> **Status note (2026-12-09, Reloaded-original, clean side; maintainer
> decision of 2026-12-09).** When the stage of item 2 of the note of
> 2026-11-28 above gets the first answer that it asks again, it writes one
> log line at the information level. This holds for a resumed swap and for
> a swap that was not resumed at the payment stage. The line names the
> swap, the payment (maker or taker) and the coin. It says that the check
> is undetermined and that the swap waits and asks again, and it gives the
> pace and the bound of the wait. It carries no part of the coin's error
> text. The line is not written for the read after a failed send (item 3),
> which writes a warning when it starts, and not when no further attempt
> of the first phase follows. The warnings, the stored texts, the pace and
> the bounds are unchanged. No existing sentence is changed.
> Detail: PR #588.

> **Status note (2026-12-11, Reloaded-original, clean side; maintainer
> decisions of 2026-12-11 and 2026-12-12).** A second bound for a new maker
> payment, and what the payment stages do after a send that ended with an
> error. It adds to R17 and R29 and to items 3 and 4 of the note of 2026-11-28
> above. No existing sentence is changed; where this note differs from that
> note, this note holds.
>
> 1. *A second bound for a new maker payment (every maker coin).* When the
>    search of R17 found no payment and the deadline of R17 has not passed,
>    the maker still starts no new send later than 600 s after it validated
>    the taker fee. Past that time the stage ends with
>    `MakerPaymentTransactionFailed` and goes to `STAGE-FINISH`. The 600 s
>    are the taker's budget for the maker payment message (R46): a taker
>    that waited so long has ended the swap. A running swap takes the time
>    at which it applies `TakerFeeValidated`, a swap restored from its
>    record the saved time of that event; no new field is stored. When the
>    time is not known, only the deadline of R17 applies. The order of R7
>    is kept: a payment found on chain is adopted past both bounds.
> 2. *The kept transaction is broadcast again (EVM).* While the read of
>    item 3 of that note answers that no node of the coin returns the kept
>    transaction and its nonce is unused, and for no other answer, the
>    stage has the coin send the same signed bytes again at each ask
>    ([chapter 35](35-evm-v2-activation-rpcs.md), status note of 2026-12-11
>    after R35.1.12, item 3). No new payment is signed. This is done within
>    a bound: for the maker the earlier of the deadline of R17 and of the
>    bound of item 1; for the taker the stored `maker_payment_wait`, the
>    deadline of R29. When a node holds the transaction, the payment counts
>    as sent and the swap goes on with the kept transaction
>    (`MakerPaymentSent`, `TakerPaymentSent`). Any other end of the
>    broadcast leaves the answer of the read as it was. The stage writes
>    one line at the information level at the first such broadcast, with
>    the pace and the time left, one when the bound has passed, and one
>    when a node holds the transaction.
> 3. *A send that every asked node refused.* When the send's error says
>    that every asked node refused the transaction (chapter 35, the same
>    note, item 2), the transaction is not broadcast again, and the answer
>    "no node returns it and its nonce is unused" counts as "not sent". Two
>    such answers in a row, 30 s apart, end the stage with the
>    payment-failed event and the send's error, as item 3 of that note
>    says for "not sent". Only an answer that refuses the transaction
>    counts here. A node's error that says nothing about the transaction,
>    such as a rate limit or an internal error, is a node without an
>    answer: such a send is broadcast again by item 2, and its wait ends
>    by item 4 or as before.
> 4. *The end of the maker's wait.* After the bound of item 2, five asks in
>    a row that answer "no node returns it and its nonce is unused" end the
>    maker's stage with `MakerPaymentTransactionFailed`. Any other answer
>    starts the count again. The stored text names the kind of the send
>    failure and `recover_funds_of_swap`. This holds whatever the kind of
>    the send failure. For the maker it replaces the wait until the refund
>    deadline that item 3 of that note gives such a send. The taker's wait
>    does not end this way: it runs to the refund deadline as before,
>    because the maker payment is on chain by then and a late taker payment
>    is handled by the running swap.
> 5. *Warnings and texts.* The warning at the start of the wait names the
>    kind of the send failure by a fixed phrase and says whether the signed
>    transaction is broadcast again. The kinds are those of chapter 35; a
>    send error without a kind has a phrase of its own. The warning carries
>    no text of a node. The warning of the slow phase no longer says that
>    the chain is asked until the refund deadline. The text of an answer
>    still undetermined at the refund deadline says that no new payment was
>    signed, in place of "nothing more was sent", and still names
>    `recover_funds_of_swap`.
> 6. *Kept as it was.* No event is written while the stage waits, so a
>    restart resumes at the payment stage; there item 1 binds a new send of
>    the maker. The reads, the pace and the two "not sent" answers of that
>    note are unchanged. No other coin family has the broadcast of item 2
>    or a read for a failed send. The event sets and the resume maps of R19
>    and R32 are unchanged, and no message between the two nodes changes.
>
> The reference's behavior on these points was not checked, so nothing
> here is bound against it. Detail: PR #594.

> **Status note (2026-12-17, Reloaded-original, clean side; maintainer
> decisions of 2026-12-14 and 2026-12-16).** *A swap payment refused for a long
> chain of unconfirmed transactions is sent again after the next block.* It
> adds to R17 and R29, for both payments of a legacy swap, on standard UTXO
> coins, BCH, QTUM, QRC20 and SLP tokens served by Electrum or by an own
> daemon. Shielded coins, coins over lightwalletd and every other family keep
> the stages as they are. No existing sentence is changed.
>
> 1. *Saved before the broadcast.* Every signed version of the payment, each
>    repeat at a raised fee rate included (ch.38 R38.6.6o), is saved in one
>    optional field of the swap's own record before it is broadcast, as R27a
>    item 2 says for the fee. This holds for every payment of these coins, not
>    only after a refusal. A save that fails broadcasts nothing and ends the
>    stage with the payment-failed event. A version replaces an earlier one of
>    the same send, or a payment that item 4 showed to be dead; every other
>    replacement is refused. The field is in no RPC answer, report or copy,
>    and an error text carries a placeholder in place of the bytes.
> 2. *The refusal.* A node derived from Bitcoin Core answers
>    `too-long-mempool-chain`, a later version `too-large-cluster`. Only the
>    node's answer counts, not the request or the transaction that an error
>    quotes. After it the stage waits. Any other error of the send ends the
>    stage as before.
> 3. *The wait.* The height of the coin is read every 10 s. At each new block
>    the stage, in this order, broadcasts the saved bytes again (R27a item 3);
>    asks the search of R17 or R29; asks whether the saved payment is dead
>    (item 4); asks the search once more; and only then signs a new payment,
>    saved first like the first one. An accepted broadcast and a payment that
>    a search finds end the stage with the payment-sent event. Every answer
>    that decides nothing waits for the next block.
> 4. *When a payment is dead.* The versions of one payment share their first
>    input for certain, and no other. The payment is dead when that input is
>    spent by a transaction that is in a block and is no version of this
>    payment. A version pays the swap's payment script; for QRC20 it carries a
>    payment call with the swap's id. The bytes of the spender are read and
>    checked. Over Electrum the answer follows R100; an own daemon answers for
>    itself. An unspent input, a spender that only waits, servers that do not
>    agree and an answer that cannot be read are "not dead".
> 5. *The deadline.* It is that of a first send: for the taker the stored
>    `maker_payment_wait`; for the maker the earlier of the deadline of R17
>    and 600 s after the validated taker fee. After it nothing is sent or
>    signed. The search is asked once more, and without a payment the stage
>    ends with the payment-failed event. The event holds the node's text and
>    keeps the saved payment (R50A), unless that payment was shown to be dead.
> 6. *After a restart.* The stage asks the search first, as before. When it
>    answers "not sent" and the record holds a payment, the stage goes on with
>    the wait and makes the first pass at once. It signs nothing before that
>    pass.
> 7. *While the node is stopping.* The stage ends with a failure that keeps no
>    transaction, which is not saved, so the swap resumes at this stage
>    (status note of 2026-12-15 after R58B). This holds for a failed send
>    too, which that note otherwise saves: the record holds the bytes, and
>    the next start sends them again.
> 8. *What §51.6M says.* Its sentence that a payment is never signed again
>    holds for the sends that §51.6M and the notes above follow, those of EVM
>    coins. The signing of item 3 is the only exception, and no coin has both.
> 9. *Known limits.* One confirmation shows that a payment is dead. If that
>    block is later replaced and the spender does not return, both payments
>    could be mined. Of several payments refused over the same output, one is
>    accepted per block at best, and the others need a new signature. The maker
>    has at most 600 s, which can pass without a block on a slow chain. If
>    the node dies after a version was refused for its fee and before the next
>    version is saved, the restarted stage sends only the version with the low
>    fee; that is safe, but the swap can fail.
>
> The event sets and resume maps of R19 and R32 and the messages between the
> two nodes are unchanged. Detail: PR #648; test row T72.

**R30.** *Await spend.* `STAGE-AWAIT-TAKER-PAYMENT-SPEND` MUST
repeatedly broadcast the taker payment message on a fifteen-second
interval and, when the coin pair supports third-party watchers and both
watcher preimages exist, repeatedly broadcast the watcher message on a
six-hundred-second interval on the watcher topic bound by
[chapter 09](09-watcher-reward-infrastructure.md), emitting
`WatcherMessageSent`. It MUST then poll for a spend of the taker payment
on a ten-second interval until the taker payment locktime. On timeout it
MUST emit `TakerPaymentWaitForSpendFailed` followed by
`TakerPaymentWaitRefundStarted` carrying the refund deadline, and
transition to `STAGE-REFUND-PREPARE`. On observing the spend it MUST
extract the secret from the spending transaction — emitting
`TakerPaymentWaitForSpendFailed` and transitioning to `STAGE-FINISH` if
extraction fails, which is the one post-payment taker failure that does
*not* enter the refund chain — and otherwise emit `TakerPaymentSpent`
carrying both the spending transaction and the recovered secret.

> **Status note (2026-11-22, KDF Spec Reader, round 0.5.0-23).** How each coin
> family waits for and searches a spend, where it reads the secret and
> whether it compares it with the secret hash, and on which clock a payment
> counts as refundable, is recorded for the reference rows in §51.6E
> (R85–R92, T36–T38). R30, R31 and R18 are unchanged. Gate status as §51.6E
> states.

> **Status note (2026-11-22, Reloaded-original, clean side; maintainer decision
> of 2026-11-22).** The taker, and a watcher acting for it, uses a value as
> the swap's secret only when it hashes to the swap's secret hash, for every
> coin family: RIPEMD-160 of SHA-256 for a 20-byte hash, SHA-256 for a 32-byte
> hash (R71). A value that does not match is an extraction error; R30's exit
> applies in the wait for the spend, and the manual recovery, the refund
> chain's look and the watcher keep the handling they already give an
> extraction error. An ETH or ERC20 coin reads
> the secret from the call input when that is a direct call of the swap
> contract's claim method, and otherwise from the `secret` word of a
> `ReceiverSpent` log in the transaction's receipt. A Tendermint coin examines
> every message of the transaction for a claim. This is stricter than the
> reference record of §51.6E (R85, R86, R91), which §51.6E permits; no message
> and no transaction a peer validates changes.

> **Status note (2026-12-09, KDF Spec Reader, parity round; maintainer
> decision of 2026-12-09).** Reloaded's taker differs from R30 here. In this
> stage it first waits for its own taker payment's confirmations (the swap's
> taker-payment confirmation count, until the start time plus four fifths of
> the lock duration) and only then looks for the maker's spend. When that wait
> fails it emits `TakerPaymentWaitConfirmFailed` and
> `TakerPaymentWaitRefundStarted` and enters the refund chain. R30 has no such
> wait. R31a keeps the funds safe, but the record shows a failure and the
> taker's claim of the maker payment comes later. R30 without the wait is not
> built in Reloaded as of 0.5.2; planned for 0.6.0: see
> [the 0.6.0 parity plan](../plans/0.6.0-crd-parity-gaps.md).

> **Status note (2026-12-12, as built; maintainer decision of 2026-12-12).**
> Reloaded deviation from R30, which supersedes the note of 2026-12-09 above.
> Reloaded's taker keeps its wait for its own taker payment's confirmations, but
> it now runs R30's search for the spend of the taker payment alongside that
> wait, from the start of this stage. A spend found while the wait runs ends the
> wait: the secret is extracted as R30 states, `TakerPaymentSpent` is emitted
> and the swap goes on to `STAGE-SPEND-MAKER-PAYMENT`. A wait that ends, with or
> without the confirmations, changes nothing else: a failed wait is written to
> the log, emits no event and does not enter the refund chain, and the search
> goes on until the taker payment locktime, where R30's timeout applies
> (`TakerPaymentWaitForSpendFailed`, `TakerPaymentWaitRefundStarted`, the refund
> chain with R31a's look). A search that fails before the locktime is started
> again after ten seconds, whether the wait still runs or has ended; the first
> restart of a stage is logged at info level, later ones at debug level. The
> taker no longer emits `TakerPaymentWaitConfirmFailed`. A record stored before
> this change that holds it still resumes into the refund chain by R32, so
> R31a's entry from that event remains for such records only. The broadcasts of
> this stage are unchanged. Tests: a failed wait with a found claim ends the
> swap successful with no failure event; a claim found during the wait cuts it
> short; a failed wait without a claim ends at R30's timeout; a confirmed
> payment and a later claim go on as before; a stored
> `TakerPaymentWaitConfirmFailed` still resumes in the refund chain.

> **Status note (2026-12-20, KDF Spec Reader, watcher round; passed the KDF
> Dirty Gate on 2026-12-20, measure 0.02; attestation in chapter 09
> §9.15).** At the reference rows `v2.6.0-beta` and `v3.0.0-beta`
> the taker records `WatcherMessageSent` in `STAGE-SEND-TAKER-PAYMENT`, right
> after `TakerPaymentSent` and in the same step. That step also publishes the
> watcher message once. This stage then repeats the publication, the first
> repeat 600 seconds after the stage begins, and stops when the stage ends.
> This stage records no `WatcherMessageSent` itself. The conditions, the
> event's data and the taker's detection of a watcher's action at start-up
> are in [chapter 09](09-watcher-reward-infrastructure.md) §9.10A, items 7 and
> 18. R30, R32 and R32A are otherwise unchanged.

**R31.** *Spend maker payment and refund chain.*
`STAGE-SPEND-MAKER-PAYMENT` MUST broadcast the spend of the maker
payment using the recovered secret, emitting `MakerPaymentSpent` on
success or `MakerPaymentSpendFailed` into the refund chain on failure.
`STAGE-CONFIRM-MAKER-PAYMENT-SPEND` MUST wait for that spend's
confirmations, emitting `MakerPaymentSpendConfirmed` or
`MakerPaymentSpendConfirmFailed`. The taker refund chain mirrors R18
with taker-side event names: prepare emits `TakerPaymentRefundStarted`,
execute emits `TakerPaymentRefunded` or `TakerPaymentRefundFailed`, and
finalize emits `TakerPaymentRefundFinished`.

> **Status note (2026-12-09, Reloaded-original, clean side; maintainer
> decisions LKC and LKD of 2026-12-09).** For Reloaded, §51.6L narrows the
> second sentence of R31. The confirm stage emits
> `MakerPaymentSpendConfirmFailed` only when it ends without a confirmation
> (R131). It then finishes the swap and does not enter the taker refund
> chain (R132). On the first sentence, the reference record (divergence note
> of §51.6L, item 5) is this: in a run, a failed send of the claim
> (`MakerPaymentSpendFailed`) ends the swap at `STAGE-FINISH`, and only a
> resume from that event enters the refund chain, by R32. In a run Reloaded
> does the same. On a resume it claims again instead (R137, decision LKP of
> 2026-12-10). No sentence of R31 is changed.

> **Status note (2026-12-13, Reloaded-original, clean side; maintainer
> decisions of 2026-12-12).** The note above says that in a run Reloaded
> ends the swap after a failed send of the claim. §51.6M replaces that: a
> claim send that fails in a run is the first send attempt of R137, on
> every coin family (R145), and on a coin that has the read for it the kept
> transaction of a claim or of a refund is followed first (R140 to R144).
> The note above stays as written; where the two differ, this note holds.
> No sentence of R31 is changed.

**R31a.** *The taker's refund chain claims a payment the maker has spent
(Reloaded addition, 2026-10-29, Decision AV).* The taker enters its
refund chain from failures that do not prove the maker has not spent the
taker payment: its own wait for the payment's confirmations failed
(`TakerPaymentWaitConfirmFailed`), or its wait for the spend ended at the
locktime (`TakerPaymentWaitForSpendFailed`) while the maker may spend just
after it. The maker can spend the taker payment until the taker's refund
is on chain, and such a spend makes the refund invalid. A refund chain
that only builds the refund ends in `TakerPaymentRefundFailed` with the
maker holding both payments until the maker payment locktime (R10, later
than the taker payment locktime of R22), after which the maker can refund
its own payment too. The taker execute stage therefore MUST look on chain
for a spend or a refund of the taker payment, with the swap's own HTLC
public key, at three points:

1. once on entry, before the refundability wait;
2. during the wait for the payment to become refundable, which is cut
   into steps of at most 300 seconds and at least 5 seconds: after a step,
   when at least 60 seconds have passed since the previous look, so that
   a spend made during the wait is claimed before the taker payment
   locktime rather than after it, while a refundability check that keeps
   answering "a few seconds more" (a chain whose median time has not yet
   reached the locktime) does not search the chain on every step;
3. once after a refund attempt is rejected for a reason that ends the
   chain, before `TakerPaymentRefundFailed` is emitted. A rejection that
   R18 retries (R39.5.13) is retried as before.

A spend found at any point MUST be handled as R30 handles the spend it
observes: the secret is extracted from the spending transaction,
`TakerPaymentSpent` is emitted carrying that transaction and the secret,
and the swap continues at `STAGE-SPEND-MAKER-PAYMENT` (R31). The
rejected refund is not published. A refund of the taker payment found on
chain (a restart after the refund was broadcast) MUST emit
`TakerPaymentRefunded` with that transaction and end the chain, without
building another refund. One look is bounded to 120 seconds. When the
search fails, does not finish within that bound, finds nothing, or finds
a spend whose secret cannot be extracted, the chain continues exactly as
R31 states. A swap whose record already holds a spend of the taker
payment (resumed after `MakerPaymentSpendFailed`, whose resume stage is
the refund chain, R32) MUST NOT look again, so that a failed spend of the
maker payment cannot lead back to the same spend; its refund chain is
the one R31 states.

A swap completed this way keeps the error events that sent it into the
refund chain (`TakerPaymentWaitConfirmFailed` or
`TakerPaymentWaitForSpendFailed`, and `TakerPaymentWaitRefundStarted`),
followed by `MakerPaymentSpent`, and `recover_funds_of_swap` reports it
as not recoverable because the maker payment is spent.

The event set and the resume map of R32 are unchanged: the addition
emits only existing event types, and the only new event order it
produces (`TakerPaymentSpent` after `TakerPaymentWaitRefundStarted`)
resumes where R32 already sends `TakerPaymentSpent`. The persisted log
shape of chapter 44 is unchanged. This rule records no claim about the
reference implementation; it closes a path on which a taker otherwise
depends on a manual `recover_funds_of_swap` within the maker payment's
locktime.

> **Status note (2026-11-21, Reloaded-original, clean side; maintainer
> decision of 2026-11-21).** For a taker coin that reads its chain through
> Electrum servers (a UTXO coin with an Electrum client), a look that ends
> without a spend or a refund (the search failed, did not finish within its
> bound, or found nothing) MUST repeat the search once on every usable
> server of the coin's rank, with directed requests (ch.38 R38.6.4g), before
> the chain continues. The servers are asked at the same time and share one
> bound of 120 seconds, which begins when the first search has ended, so a
> look can take up to two such bounds. The first spend or refund a server
> finds is handled as this rule states for a found spend or refund; when
> none is found, the chain continues exactly as R31 states. This applies at
> all three points above. Other coins keep their single search. The reason
> is a field report: a maker spent the taker payment a few seconds after its
> fourth confirmation, and the taker's looks did not find that spend until
> hours after the maker payment's locktime.

> **Status note (2026-11-22, Reloaded-original, clean side; maintainer decision
> of 2026-11-22).** For a coin whose swap payment is a script output (the UTXO
> family: standard UTXO coins, BCH, Qtum, SLP tokens and the transparent side of
> the shielded coins), a found spend of the payment is classified as a spend or
> a refund by the script of the input that spends the payment's output. This
> holds for every search this chapter names (R31a with the search on every
> server, R82, R83 and R84) and for the swap's other searches of the same
> payment. A spend whose spending input carries neither form is an error that
> names the input.

> **Pointer (2026-11-22, clean side).** The reference record of the same
> classification, and its difference from the baseline anchor, is §51.6E R90
> items 2 and 5.

> **Status note (2026-11-23, Reloaded-original, clean side; maintainer decisions
> of 2026-11-22 and 2026-11-23).** Under §51.6G R100 a look lets the chain
> continue only when it is a determined "not spent". A search that fails, or
> does not finish within its bound, leaves the look undetermined. A spend that
> the search on every server (status note of 2026-11-21) finds on one server is
> handled on that one answer when its secret matches the swap's secret hash
> (R100 item 3); a refund, or a spend whose secret does not match, found there
> on one server is not acted on, and the look is undetermined. A spend found by
> the coin's own search whose secret cannot be extracted continues as R31
> states, unless the read behind it was undetermined. While the look is
> undetermined the chain waits: it builds no refund, it does not emit
> `TakerPaymentRefundFailed` after a rejection, and it looks again after the
> chain's retry wait (30 seconds in the node), writing one warning, which names
> the fix when the read is undetermined under R100. The look also runs at a
> fourth point: each time the refundability check answers that the refund can be
> sent, before the refund is built, which happens only after a determined "not
> spent". An undetermined answer of the refundability check is retried the same
> way. A look or a refundability check that is still undetermined at the
> deadline of R100 item 9 ends the chain as chapter 51 R100 item 9 and its
> status notes of 2026-11-23 state: the later of the taker payment's lock time
> plus 3700 seconds and 3700 seconds after the refund step, in its current run,
> first could act (the refundability check first answered that the refund can be
> sent, or the check or a look first gave an undetermined answer at or after the
> lock time). The event set, the resume map of R32 and the persisted log shape
> are unchanged.

> **Status note (2026-12-09, Reloaded-original, clean side; maintainer
> decisions LKC and LKD of 2026-12-09).** Under §51.6L, a swap that R31a
> completes goes on from `MakerPaymentSpent` to the confirm stage of R128.
> Its record then ends with `MakerPaymentSpendConfirmed`, and the swap is
> not recoverable, or with `MakerPaymentSpendConfirmFailed`, and the swap is
> recoverable (R135). The last sentence of R31a's second paragraph holds for
> the first case. A swap whose record holds `TakerPaymentSpent` without
> `MakerPaymentSpendConfirmed` never runs the refund chain, so it makes none
> of the looks above (R132). That includes the swap resumed after
> `MakerPaymentSpendFailed` named in R31a's third paragraph, which claims
> again by R137 (decision LKP of 2026-12-10). No sentence of R31a is
> changed.

> **Status note (2026-12-18, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-18).** In a taker swap whose refund stages run by
> the exception to R132, the looks are made although the record holds
> `TakerPaymentSpent`, and a spend they find whose secret matches ends the
> stages: the second status note of 2026-12-18 at the end of §51.6M, item 3.

**R32.** *Taker event set and resume map.* The taker machine MUST use
exactly the thirty-one event types below with exactly these resume
stages.

| Event type                            | Class   | Resumes at                          |
|---------------------------------------|---------|-------------------------------------|
| `Started`                             | success | `STAGE-NEGOTIATE`                   |
| `StartFailed`                         | error   | `STAGE-FINISH`                      |
| `Negotiated`                          | success | `STAGE-SEND-TAKER-FEE`              |
| `NegotiateFailed`                     | error   | `STAGE-FINISH`                      |
| `TakerFeeSent`                        | success | `STAGE-AWAIT-MAKER-PAYMENT`         |
| `TakerFeeSendFailed`                  | error   | `STAGE-FINISH`                      |
| `TakerPaymentInstructionsReceived`    | success | `STAGE-VALIDATE-MAKER-PAYMENT`      |
| `MakerPaymentReceived`                | success | `STAGE-VALIDATE-MAKER-PAYMENT`      |
| `MakerPaymentWaitConfirmStarted`      | success | `STAGE-VALIDATE-MAKER-PAYMENT`      |
| `MakerPaymentValidatedAndConfirmed`   | success | `STAGE-SEND-TAKER-PAYMENT`          |
| `MakerPaymentValidateFailed`          | error   | `STAGE-FINISH`                      |
| `MakerPaymentWaitConfirmFailed`       | error   | `STAGE-FINISH`                      |
| `TakerPaymentSent`                    | success | `STAGE-AWAIT-TAKER-PAYMENT-SPEND`   |
| `WatcherMessageSent`                  | success | `STAGE-AWAIT-TAKER-PAYMENT-SPEND`   |
| `TakerPaymentTransactionFailed`       | error   | `STAGE-FINISH`                      |
| `TakerPaymentDataSendFailed`          | error   | `STAGE-REFUND-PREPARE`              |
| `TakerPaymentWaitConfirmFailed`       | error   | `STAGE-REFUND-PREPARE`              |
| `TakerPaymentSpent`                   | success | `STAGE-SPEND-MAKER-PAYMENT`         |
| `TakerPaymentWaitForSpendFailed`      | error   | `STAGE-REFUND-PREPARE`              |
| `MakerPaymentSpent`                   | success | `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` |
| `MakerPaymentSpendConfirmed`          | success | `STAGE-FINISH`                      |
| `MakerPaymentSpendConfirmFailed`      | error   | `STAGE-REFUND-PREPARE`              |
| `MakerPaymentSpentByWatcher`          | success | `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` |
| `MakerPaymentSpendFailed`             | error   | `STAGE-REFUND-PREPARE`              |
| `TakerPaymentWaitRefundStarted`       | error   | `STAGE-REFUND-PREPARE`              |
| `TakerPaymentRefundStarted`           | error   | `STAGE-REFUND-EXECUTE`              |
| `TakerPaymentRefunded`                | error   | `STAGE-REFUND-FINALIZE`             |
| `TakerPaymentRefundedByWatcher`       | error   | `STAGE-FINISH`                      |
| `TakerPaymentRefundFailed`            | error   | `STAGE-FINISH`                      |
| `TakerPaymentRefundFinished`          | error   | `STAGE-FINISH`                      |
| `Finished`                            | success | (terminates)                        |

Note the deliberate classification anomalies that MUST be preserved:
`TakerPaymentWaitForSpendFailed` is an error event that nevertheless
occurs on a swap the taker may still complete, and the entire refund
family including successful refunds is classified as error, because the
classification answers "did the swap complete as a trade", not "did the
node act correctly". `MakerPaymentSpentByWatcher` and
`TakerPaymentRefundedByWatcher` are watcher-outcome events that a node
may never emit itself but MUST accept in a persisted log
(chapter 44 R44.8A.5).

> **Status note (2026-12-09, Reloaded-original, clean side; maintainer
> decisions LKC and LKD of 2026-12-09, LKJ and LKP of 2026-12-10).** Reloaded
> follows the table for the three events of the claim-confirm stage. The two
> refund stages that `MakerPaymentSpendFailed`,
> `MakerPaymentSpendConfirmFailed`, `TakerPaymentWaitRefundStarted` and
> `TakerPaymentRefundStarted` resume at hand over a swap whose record holds
> `TakerPaymentSpent` without `MakerPaymentSpendConfirmed` (§51.6L R132).
> They hand it to `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` when a claim is
> recorded, and to `STAGE-SPEND-MAKER-PAYMENT` (R137) when none is. A claim
> sent again is not recorded (R130 item 5). The set of event types, their
> classes and the persisted log shape are unchanged.

**R32A.** *Two success-event vocabularies.* The persisted
`success_events` array (R49) MUST carry the twelve-entry watcher-free
vocabulary when the swap does not use watchers and the fourteen-entry
vocabulary that additionally contains `WatcherMessageSent` and
`MakerPaymentSpentByWatcher` when it does. The `error_events` array is
the same seventeen entries in both cases.

## 51.6 Bound Refusal and Abort Contract

This section is normative for the behaviour that motivated the chapter:
a conforming peer transmits an explicit negative negotiation
acknowledgement, and an implementation that cannot emit one is not wire
conformant.

**R33.** *The refusal signal exists and is maker-directional.* The
negotiation acknowledgement message carries a boolean. The positive
value means "negotiation accepted, proceed"; the negative value means
"negotiation refused, do not proceed". Only the maker transmits this
message, because only the maker adjudicates the counterparty's
negotiation reply (R23). The taker MUST be able to receive and act on
both values (R26 check 7); the maker MUST be able to transmit both.

**R34.** *The seven refusal conditions.* The maker MUST transmit the
negative acknowledgement, exactly once, immediately before emitting
`NegotiateFailed` and terminating, in each of the following seven
conditions and in no others:

| # | Condition                                                                                   |
|---|----------------------------------------------------------------------------------------------|
| 1 | The taker's negotiation reply did not arrive within the negotiation receive budget.          |
| 2 | The two sides' declared start times differ by more than 60 seconds.                          |
| 3 | The taker's declared payment locktime is not exactly the taker's start time plus the lock duration. |
| 4 | The maker coin rejects the counterparty's declared maker-coin swap-contract address.          |
| 5 | The taker coin rejects the counterparty's declared taker-coin swap-contract address.          |
| 6 | The maker coin rejects the counterparty's declared maker-coin public key as malformed.        |
| 7 | The taker coin rejects the counterparty's declared taker-coin public key as malformed.        |

Conditions 1 through 5 correspond to checks 1 through 4 of R11 with the
two contract-address checks separated; conditions 6 and 7 are R11
check 5 separated per coin.

**R35.** *Refusal is one-shot, acceptance is repeated.* The negative
acknowledgement MUST be transmitted as a single broadcast, not on a
repeating schedule. The positive acknowledgement MUST be transmitted on
a repeating schedule for the duration of the subsequent stage (R13,
R45). The asymmetry is deliberate: the refusing maker is about to stop
running and has no stage in which to maintain a repeat loop, whereas the
accepting maker must keep re-announcing acceptance until the taker's fee
arrives.

**R36.** *Refusal precedes persistence.* The refusal broadcast MUST be
issued before the `NegotiateFailed` event is returned by the stage
handler, and therefore before that event is applied, streamed or
persisted (R2). A maker that persists first and transmits second can
lose the refusal entirely on a crash, leaving the taker to time out.

**R37.** *Refusal on receive-timeout is still transmitted.* Condition 1
of R34 requires transmitting a refusal even though the reason for
refusing is that nothing was received. This is not vacuous: the taker
may have been broadcasting its reply on a channel the maker's node could
not read while the taker can read the maker's, and the refusal converts
the taker's remaining wait into an immediate termination.

**R38.** *No other refusal signal exists.* There is no refusal message
for any later stage. Every failure after negotiation is communicated
only by the absence of the expected next message and by the terminal
swap-status broadcast of R48. Implementations MUST NOT invent additional
refusal messages on the legacy topic, because a peer that does not
recognise the message kind will fail to decode the envelope.

> **Pointer (informative; Spec Reader 2026-10-25, cleared by the Dirty
> Gate with chapter 60 on 2026-10-25).** None of R34's conditions concerns volume: a swap is never
> refused at negotiation for being below a minimum trading volume, a dust
> limit, or the fees it will deduct. A volume too small to complete fails
> later, in the coin layer — for example as a spend failure of R31 when the
> spend fee reaches the payment value. Where each such failure occurs and
> what each party then observes is bound in
> [Chapter 60](60-trading-floors-and-refusal-contract.md) R60.5.5–R60.5.6.

**R39.** *Abort without any event.* Three conditions MUST abort a run
without emitting or persisting any event at all: failure to acquire the
per-swap exclusion lock after one retry (R5); resuming a swap whose
persisted log is already terminal (R6); and a failure to load the
persisted swap record on resume. An aborted run MUST still release its
running-swap registry entry if one was taken.

**R40.** *Counterparty penalty predicate.* The penalty step of R2 step 1
MUST fire on exactly these events: for the taker, `NegotiateFailed`,
`MakerPaymentValidateFailed`, and `TakerPaymentWaitForSpendFailed`; for
the maker, `TakerFeeValidateFailed` and `TakerPaymentValidateFailed`.
The penalty MUST be recorded against the counterparty's persistent
public key, MUST carry the swap identifier and the causing event as its
reason, and MUST expire after one hour. Note the direct consequence of
R33 and R34 together: a maker that transmits a refusal causes the
refused taker to penalise that maker's public key for an hour, because
the taker's refusal handling produces `NegotiateFailed`, which is in the
taker's penalty set. Refusal is therefore correct behaviour but not
cost-free, and MUST NOT be emitted outside R34's seven conditions.

## 51.6A Bound Refusal to Refund After the Maker's Own Spend of the Taker Payment

> **Status (Reloaded-original; decisions DK and DV, 2026-11-07).** These rules
> record no claim about the reference implementation. R75 item 1 states, as
> the intended behavior, a refusal that the code already applies; R75 item 2
> extends it to a spend that is sent but not yet confirmed.

Every terminated maker swap is marked finished (R4) and its log ends in
`Finished` (R19), a failed swap included. This section concerns the swaps
whose record holds the maker's own spend of the taker payment (the event
`TakerPaymentSpent`). Two cases are told apart:

- a *completed swap*: the record also holds the confirmation of that spend
  (the event `TakerPaymentSpendConfirmed`);
- a *swap with a sent spend*: the record holds the spend but not its
  confirmation, because the confirmation did not arrive in time or the node
  stopped before it did.

Every other terminated swap is a *swap without a spend*.

The spend of the taker payment is recorded only after it was broadcast, and the
broadcast published the secret. The claim branch of the maker payment's own
contract has no time lock (for a UTXO coin this is its script), so the taker can
claim the maker payment with that secret at any time until a refund is mined.
After the locktime the maker's refund is valid as well, and whichever of the two
transactions is mined first decides. A maker that refunds then holds both
payments, which is the outcome R31a closes for the taker. The maker's spend may
still be mined, or may have been dropped; in either case the secret is public,
and the maker payment is the taker's side of the trade.

**R75.** *The manual recovery never refunds the maker payment of a swap whose
record holds the spend of the taker payment.* `recover_funds_of_swap` for a
maker swap that has the spend in its record MUST NOT build a refund of the
maker payment, whatever the state of the maker payment on the chain and whether
or not its refund time has passed:

1. for a completed swap the call MUST refuse before any look at the chain and
   before any transaction is built, and its text MUST say that the taker payment
   spend was sent and confirmed;
2. for a swap with a sent spend the call looks at the chain as for a swap
   without a spend, and answers:
   - if the maker payment is *spent* (by the taker, or by a watcher): as for a
     swap without a spend, including the spend of the taker payment when it
     is still unspent (the maker then completes the trade it began);
   - if the maker payment is *refunded*: as for a swap without a spend;
   - if the maker payment is *unspent*: the call MUST refuse, whether or not its
     refund time has passed, before the refund time is looked at and before any
     transaction is built, and its text MUST say that the taker payment spend
     was sent and that the maker payment belongs to the taker.

The reason is honesty toward the taker: once the maker has spent the taker
payment, the maker payment belongs to the taker, whatever the technical chance to
refund it.

> **Status note (2026-11-12, Reloaded-original).** R83 narrows item 2: when the
> taker payment is shown on its own chain to be refunded by the taker, with a
> confirmation, the maker payment may be refunded by the manual recovery.

> **Status note (2026-11-13, Reloaded-original).** R84 narrows item 2 further: a
> record that holds no sent spend because the claim call failed is not covered by
> item 2, and the manual recovery looks at the taker payment first.

> **Status note (2026-12-20, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-18 and 2026-12-19).** Item 1, and the sentence of R83
> that keeps it, no longer refuse before a look: the call looks at the taker
> payment first, by the status note of 2026-12-20 at the end of §51.6M (the
> recovery looks at the confirmed claim again). A claim found at the swap's
> count is refused with the text of item 1. No sentence above is changed.

**R76.** *The refusal changes nothing.* A refusal of R75 MUST NOT append an
event to the log of the swap, change its status or its recoverable flag, or
write the swap record. The recoverable flag is derived from the events of the
swap and is not a statement about the chain; it is not consulted by the call.

> **Status note (2026-12-17, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15 and 2026-12-17).** The flag of a taker swap that
> is still claiming rests on a member of the saved swap besides its
> events: the second status note of 2026-12-17 at the end of §51.6M,
> item 7. It is still no statement about the chain, and no call consults
> it.

> **Status note (2026-12-18, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15).** The flag of a taker swap also rests on the
> member `maker_payment_settled` of the saved swap: the status note of
> 2026-12-18 at the end of §51.6M, item 8.

**R77.** *Nothing refunds a completed swap automatically.* No part of the node
refunds the maker payment of a completed swap on its own, at start-up or later.
The guards that precede R75 stay as they are: the swap MUST be finished, and a
swap whose record already holds the refund of the maker payment is refused as
not recoverable. The refund that the run loop makes after the confirmation of
the spend failed is not changed by this section (D8).

> **Status note (2026-11-12, Reloaded-original).** The refund that the run loop
> makes after the claim step is now bound by R82 (2026-11-12).

**R78.** *Other swaps are unchanged.* A swap without a spend keeps every answer
of the manual recovery as it is, including the refund of an unspent maker
payment after its refund time and the spend of the taker payment when the maker
payment is spent and the taker payment is not.

> **As built.** R75 item 2 is one check at the start of the
> "maker payment unspent" answer of the maker's `recover_funds`, ahead of the
> refund-time check, the refund gate and any transaction building: when the
> record holds the spend of the taker payment, the call returns the refusal of
> item 2. The guard of item 1, the "spent" and "refunded" answers and the run
> loop are unchanged; no state is written on the refusal. Tests T32 items 7 to
> 11: `test_recover_funds_sent_spend_unspent_maker_payment_after_the_lock_is_not_refunded`,
> `test_recover_funds_sent_spend_unspent_maker_payment_before_the_lock_gets_the_same_refusal`,
> `test_recover_funds_sent_spend_spent_maker_payment_still_spends_the_unspent_taker_payment`,
> `test_recover_funds_sent_spend_spent_maker_payment_and_spent_taker_payment_builds_nothing`,
> `test_recover_funds_sent_spend_refunded_maker_payment_is_refused_as_already_refunded`
> in `mm2src/mm2_main/src/lp_swap/maker_swap.rs`. Run on 2026-11-07:
> `cargo test -p mm2_main --lib test_recover_funds` passed, 42 tests of which these five
> are new, and the formatting check passed.

## 51.6B Bound Warning for a Refund Wait on a Stalled Node

> **Status (Reloaded-original; batch 4, 2026-11-08).** These rules record no
> claim about the reference implementation. They add a log line only; the
> events, the resume map (R19, R32) and the persisted log shape of chapter 44
> are unchanged.

While a maker or taker swap waits to refund its own payment, the wait
consults the coin only through the refundability check, which answers "wait
this many seconds" (at most an hour at a time) and never says why the answer
does not change. When the coin's node stops advancing, the answer stays
"wait", the swap keeps waiting and the log says nothing that points to the
node. A wait that outlives a stalled node therefore looks like an ordinary
wait.

**R79.** *A refund wait observes the coin's tip height, beside the wait.* While a
swap of this chapter waits for the refund of its own payment, the swap MUST read
the tip height of the paying coin once every 5 minutes, and MUST NOT read it more
often (a wait that is cut into shorter steps reads once per 5-minute period, not
once per step; one second of clock rounding is tolerated). The read runs
alongside the sleep of the step and is abandoned when that sleep ends, so it is
never on the path of the wait; a read that fails or does not finish by then is not
an observation and is skipped. The wait itself (its length, the refund decision,
the events and the state) MUST NOT change because of the observation.

**R80.** *A tip that does not advance is warned about, at most hourly.* When
the observed height has not changed for 60 minutes, the swap MUST write one
warning to the log that names the coin by its ticker, the height and the number
of whole minutes the height has not changed. While the height stays the same
the warning MUST NOT be repeated more often than once every 60 minutes. A
change of height ends the stall, and a later stall counts from the change. The
warning MUST NOT contain a server address, URL, host or response text; the
ticker is the only name of the coin's node source. The clock of the stall
starts at the first observation of the wait; a restart of the node starts it
again.

**R81.** *What the rule does not cover.* The warning exists for the refund waits
of the maker and the taker of this chapter. It is not written for the wait for
the confirmation of a payment, for the swaps of the second protocol version
or for the watcher. It is not written while the refundability check itself fails (that
case keeps its existing error line and 30-second retry). It does not name the
cause (a stopped node, a node that is behind, a chain that has stopped).

> **As built (batch 4, 2026-11-08).** The rule lives in
> `mm2src/mm2_main/src/lp_swap/stale_tip_watch.rs`: a pure `StaleTipWatch`
> (`observe(now_secs, height)`, no clock inside) and `sleep_observing_tip`, which
> cuts the wait into slices of at most 300 s. At the start of a slice, when the
> height is due, `current_block()` of the paying coin is read alongside the
> slice's sleep (`sleep_beside_read`: the read raced against the sleep). The slice
> ends exactly when the sleep ends. A read that finishes first is observed and the
> sleep is awaited on; a read that fails, or has not finished when the sleep
> ends, is dropped and skipped, so no read is ever awaited after its sleep and
> the wait is not lengthened. A read is due only when 300 s (less 1 s of clock
> rounding) have passed since the previous one, so the short steps of the taker's
> refund wait read the coin once per 5 minutes, not at every step. The maker's
> refund wait (`refund_maker_payment_retrying`) uses it in place of its
> `HaveToWait` sleep; the taker's (`refund_taker_payment_paced`) in place of its
> step sleep, one watch per refund wait, created before the inner loop. The `Err`
> arm (30 s retry) is unchanged. Tests: the `t33_*` tests of that module (fake
> clock, sleeper and reads); two existing taker tests that answer "wait" now mock
> `current_block`; only the taker's call site runs in a test (through those two
> tests), the maker's call site is covered by construction. A read is counted as
> made when it starts, so a maker wait that ends in very short sleeps (a wait of
> 0 to 2 seconds close to the lock time) whose read takes longer than the sleep
> has that read dropped and its 5-minute period used up; such a wait may observe
> rarely, while the taker's steps (5 to 300 seconds by default) and the
> 300-second slices of the maker's observe as the rule says.
> Run on 2026-11-08: `cargo test -p mm2_main --lib -- stale_tip_watch` passed (15
> tests), `-- r31a` passed (10 tests), and the formatting check passed. The warning
> is verified by these unit tests only: the timing is driven by a fake sleeper
> and a fake height source, and no real-time observation of it on a stalled
> node exists. A lab row that observes it on a frozen tip is an optional
> follow-up, not a condition of this rule.

## 51.6C Bound Automatic Refund After the Claim Step

> **Status (Reloaded-original; 2026-11-12).** This rule records no claim about
> the reference implementation. It binds the refund that the maker's run loop
> makes, which R77 and D8 left unchanged. It adds no event; the persisted log
> shape of chapter 44 and the resume map (R19, R32) are unchanged.

The maker's run loop goes to the refund of the maker payment when the claim of
the taker payment fails with a built transaction, when the wait for the
confirmation of the claim fails, and after a restart that finds either failure
in the log. None of these proves that the claim is not on the chain: the claim
may be mined while the answer that reached the node was an error or a lagging
backend. A refund after a mined claim leaves the maker holding both payments.

**R82.** *The refund after the claim step looks at the taker payment first.* When
the run loop reaches the refund of the maker payment of a swap that reached the
claim step (the claim was sent, the claim failed with a built transaction, or the
wait for its confirmation failed; the taker payment is known), the swap MUST
search the taker coin's chain for the spend of the taker payment, with the
swap's own keys, before it builds the refund, and decides as follows:

1. A *confirmed* spend of the taker payment by the maker's claim is found: the
   swap MUST NOT refund. The record completes: `TakerPaymentSpent` (only when the
   record does not hold the spend yet) and `TakerPaymentSpendConfirmed` are
   recorded, and the swap finishes. One info line names the swap and the ticker
   of the taker coin. A spend that is found but has no confirmation (it may be
   only in a mempool and may drop, after which the taker could refund) records
   nothing and is handled as item 3: the refund is held and the search is
   repeated, and at the deadline the failed-refund text says that the claim is
   found but not confirmed.
2. The taker's refund of the taker payment is found, or nothing is found: the
   refund goes on as before (a fair race of the two refund times is what the
   protocol intends).
3. The search fails or cannot decide, or a spend is found but not confirmed: the
   swap MUST NOT refund. It writes one warning naming the swap and the ticker of
   the taker coin (no server address, URL, host or response text) the first
   time each of the two situations occurs, logs the repeats at debug level,
   waits and searches again, until the refund deadline of the swap. At the
   deadline the swap records `MakerPaymentRefundFailed` with a text that says
   the state of the taker payment could not be determined on that coin (or that
   the claim of the taker payment on that coin is found but not confirmed),
   that the maker payment is not refunded, and that manual recovery applies; the
   swap then finishes.

No new event is added. A swap that did not reach the claim step (the refund
follows a failure before it, or the taker payment is not known) refunds as
before and searches nothing. The restart path is the same code: the claim step
is derived from the events of the saved log. The reverse case of D8 (the claim
dropped and the taker refunded) is not part of this rule.

> **As built (2026-11-12).** `MakerSwap::refund_maker_payment_retrying` in
> `mm2src/mm2_main/src/lp_swap/maker_swap.rs`: after the refund gate answers
> "refund now" and before the refund is built, a swap whose
> `taker_payment_spend_attempted` flag is set (set by `apply_event` for
> `TakerPaymentSpent`, `TakerPaymentSpendFailed` and
> `TakerPaymentSpendConfirmFailed`, so a restored swap has it) and that holds the
> taker payment calls `look_at_taker_payment`, which runs
> `search_for_swap_tx_spend_other` of the taker coin and hands the result to the
> pure `classify_taker_payment_search`
> (`TakerPaymentOutcome::{SpentByUs, RefundedByTaker, Unspent, Undetermined}`).
> A found spend is then checked with `wait_for_confirmations` of the taker coin
> for one confirmation, for at most the retry wait; a failed check turns it into
> `TakerPaymentOutcome::SpentUnconfirmed`, which is held like `Undetermined`.
> The wait between searches is the retry wait the refund stage already takes
> (30 s in the node). The warning is written once for each of the two held
> situations (undetermined, found but not confirmed) and the repeats go to the
> debug log; the search or confirmation error text is logged at debug level only.
> The deadline check comes before the sleep, so the last search may run up to one
> retry wait after the refund deadline; if that search answers "unspent" the
> refund is built just after the deadline, which is harmless on the chain.
> Tests (`maker_swap_tests` in the same file, 12 new):
> `a_taker_payment_spend_found_on_the_chain_stops_the_refund_and_completes_the_record`,
> `a_taker_payment_spend_found_after_the_confirmation_failed_adds_only_the_confirmation`,
> `a_taker_refund_found_on_the_chain_lets_the_maker_refund`,
> `an_unspent_taker_payment_lets_the_maker_refund`,
> `an_unreadable_taker_chain_holds_the_refund_until_the_deadline_and_reports_it`,
> `an_unreadable_taker_chain_after_the_deadline_reports_at_once`,
> `a_taker_payment_spend_that_is_found_but_not_confirmed_holds_the_refund_until_the_deadline`,
> `an_unconfirmed_taker_payment_spend_after_the_deadline_reports_at_once_and_records_nothing`,
> `a_swap_that_never_reached_the_claim_step_refunds_without_a_search`,
> `a_swap_without_a_taker_payment_refunds_without_a_search`,
> `a_restored_swap_after_a_failed_claim_confirmation_does_not_refund_a_spent_taker_payment`
> (also checks the lock time and key the restored swap passes to the search),
> `the_taker_payment_search_result_is_classified_into_the_four_outcomes`.
> Run on 2026-11-12: `cargo test -p mm2_main --lib lp_swap::maker_swap` passed, 81 tests of which these twelve
> are new, and the formatting check passed.

> **Status note (2026-11-21, Reloaded-original, clean side).** A restart
> before the outcome of the claim is saved is covered by this rule as it
> stands: the saved log then ends at `TakerPaymentValidatedAndConfirmed`, which
> resumes at `STAGE-SPEND-TAKER-PAYMENT` (R19). That stage runs again, and every
> way out of it records `TakerPaymentSpent` or `TakerPaymentSpendFailed` before
> the refund stage is reached, including the exit taken when four fifths of the
> lock duration have passed, which sends nothing. The swap has therefore
> reached the claim step as this rule defines it, and its refund stage makes
> the look of this rule, whether or not the claim sent before the restart
> reached the chain. A second send that is accepted records the claim, and the
> wait for its confirmation decides as before. T35 pins this path. No code is
> changed.

> **Status note (2026-11-23, Reloaded-original, clean side; maintainer decisions
> of 2026-11-22 and 2026-11-23).** Under §51.6G R100, a look of item 3 that
> fails or cannot decide, and an undetermined answer of the refundability check,
> are held as item 3 states, with one warning that names the fix when the read
> is undetermined under R100. Its bound is the one of R100 item 9 and its status
> notes of 2026-11-23: the later of the maker payment's lock time plus 3700
> seconds and 3700 seconds after the refund step, in its current run, first
> could act (the refundability check first answered that the refund can be sent,
> or the check or a look first gave an undetermined answer at or after the lock
> time). At that bound `MakerPaymentRefundFailed` names the kind of failure and,
> for a read undetermined under R100, the cause and the fix, and asks for
> `recover_funds_of_swap`; as R80 requires, neither the warning nor this text
> carries a server address, URL, host or response text, and the full reason goes
> to the debug log. A look held for another reason (a spend found but not
> confirmed) keeps the text and the deadline of item 3. The manual recovery of
> R83 and R84, and the taker's, answer as before; an error whose read is
> undetermined under R100 also names the fix.

> **Status note (2026-12-09, Reloaded-original, clean side; maintainer
> decisions LKC and LKD of 2026-12-09).** A claim that was mined and failed
> reaches the refund of this rule only after the resends of §51.6L R133 are
> used up, or after a look of R130 or R138 found the taker's refund. The
> look of this rule then finds no spend of the taker payment, because a
> failed claim does not spend it, or it finds the taker's refund, and the
> refund goes on by item 2 as before. No sentence of R82 is changed.

> **Status note (2026-12-19, Reloaded-original, clean side; maintainer's
> decision of 2026-12-18).** Item 1 records the spend as confirmed only at
> the swap's own confirmation count: the status note of 2026-12-19 at the
> end of §51.6M (the claim's count). A spend with fewer confirmations is
> held as item 3 states. The refund is held in both cases, as before.

## 51.6D Bound Manual Refund After a Lost Claim

> **Status (Reloaded-original; 2026-11-12).** This rule records no claim about
> the reference implementation. It narrows item 2 of R75 for the manual
> recovery only. It adds no event and no RPC field; the persisted log shape of
> chapter 44 and the resume map (R19, R32) are unchanged.

A maker swap can end with the log holding the sent claim of the taker payment
(`TakerPaymentSpent`) although the claim never reached the chain: the
transaction was built and logged as broadcast, the confirmation wait failed at
its deadline, and the search of R82 could not read the backend. The taker then
refunds the taker payment on its own chain. The record is not confirmed, the
maker payment is unspent, and R75 item 2 refuses the manual recovery: the maker
holds neither payment, and the taker, who knows the secret from the broadcast,
can still claim the maker payment. D8 described this case.

**R83.** *The manual recovery refunds after a lost claim only when the taker's
refund is shown.* For a swap whose record holds the sent spend of the taker
payment without its confirmation, and whose maker payment is unspent on its
chain, `recover_funds_of_swap` MUST look at the taker payment on the taker
coin's chain before it answers, with the key that rebuilds the taker payment's
script (the key the recovery's own spend of the taker payment uses), and a spend
or refund that is found counts only with at least one confirmation. It
answers:

1. the taker's refund of the taker payment is found with a confirmation: the
   maker payment MAY be refunded. One info line names the swap and both tickers.
   The refund time, the refund gate and the refund build are exactly as for a swap
   without a spend (R78);
2. the maker's own spend of the taker payment is found with a confirmation: the
   call MUST refuse with the text of R75 item 2, unchanged;
3. the maker's spend is found without a confirmation, or the refund is found
   without a confirmation, or the search fails or cannot decide: the call MUST
   refuse with a text that says the state of the taker payment on that coin could
   not be determined (or that the spend is found but not confirmed) and that the
   maker payment is not refunded, and MUST build no transaction;
4. nothing spent the taker payment: the call MUST refuse with the text of R75
   item 2 and MUST add that the taker payment is still unspent on that coin and
   that the call is to be repeated once the taker has refunded (the claim may
   still be in a mempool).

R75 item 1 (a completed swap, whose spend is confirmed) is unchanged and refuses
before any look at a chain. A refusal of this rule changes nothing (R76): no
event, no status, no recoverable flag and no record write. The run loop is not
changed by this rule.

> **As built (2026-11-12).** `MakerSwap::recover_funds_tracked` in
> `mm2src/mm2_main/src/lp_swap/maker_swap.rs`: in the arm of the maker payment
> search that finds the maker payment unspent, a record that holds the sent spend
> calls `look_at_taker_payment_for_recovery`, which resolves the recovery key of
> the taker payment with `resolve_recovery_htlc_key`, records the `SearchSpend`
> stage of the taker coin, runs `search_for_swap_tx_spend_other` and hands the
> result to `classify_taker_payment_search`. A found spend or refund is checked
> with `confirm_found_spend` (`wait_for_confirmations` of the taker coin, one
> confirmation, for at most the retry wait of the refund stage, which the
> run loop's look at the taker payment uses too); a found refund that cannot be
> confirmed is reported as undetermined. The answer to a confirmed refund goes on
> into the existing refund code (refund time, refund gate, build) unchanged.
> `TakerPaymentOutcome::RefundedByTaker` now carries the refund transaction.
> Tests (`maker_swap_tests` in the same file, 8 new, 2 adapted to mock the taker
> search):
> `test_recover_funds_lost_claim_taker_refund_confirmed_refunds_the_maker_payment`,
> `test_recover_funds_lost_claim_taker_refund_unconfirmed_is_refused`,
> `test_recover_funds_lost_claim_own_confirmed_spend_keeps_the_sent_spend_refusal`,
> `test_recover_funds_lost_claim_own_unconfirmed_spend_is_refused_naming_the_reason`,
> `test_recover_funds_lost_claim_unspent_taker_payment_is_refused_with_a_repeat_note`,
> `test_recover_funds_lost_claim_failed_taker_search_is_refused_as_undetermined`,
> `test_recover_funds_lost_claim_completed_swap_refuses_without_looking_at_the_chain`,
> `test_recover_funds_lost_claim_taker_refund_confirmed_before_the_lock_is_too_early`.
> Run on 2026-11-12: `cargo test -p mm2_main --lib lp_swap::maker_swap` passed, 89 tests of which these eight
> are new, and the formatting check passed.

> **Status note (2026-11-21, Reloaded-original, clean side; maintainer
> decision of 2026-11-21).** The run loop and the manual recovery answer
> differently in one case, and the difference is deliberate: the record holds
> the sent claim of the taker payment, no spend of the taker payment is found
> and the taker payment is unspent. The run loop refunds the maker payment
> (R82 item 2: at the maker payment's refund time the taker has had a full lock
> duration to claim it, and the two refund times race as the protocol intends).
> The manual recovery refuses (item 4 above), because a claim that is still
> waiting in a pool may not be visible to every coin's search, and refusing is
> the cautious answer until the taker's refund is shown. The manual recovery
> reaches this case only after the run loop ended without a refund: the look
> could not decide by the refund deadline (R82 item 3), or the look answered
> that nothing spent the taker payment and the refund that followed was
> rejected. In every other case the two answer alike.

> **Status note (2026-11-13, Reloaded-original).** R84 narrows R83: it covers the
> record without a sent spend, after a failed claim call.

> **Status (Reloaded-original; 2026-11-13).** This rule records no claim about
> the reference implementation. It adds no event and no RPC field; the persisted
> log shape of chapter 44 and the resume map (R19, R32) are unchanged.

**R84.** *The manual recovery looks at the taker payment after a failed claim
call.* For a swap whose claim step was reached (the log holds
`TakerPaymentSpent`, `TakerPaymentSpendFailed` or `TakerPaymentSpendConfirmFailed`,
the same condition R82 uses), whose record holds no sent spend (the claim call
returned an error, so the claim may still have been mined), whose record holds
the taker payment, and whose maker payment is unspent on its chain,
`recover_funds_of_swap` MUST look at the taker payment exactly as R83 does
(same key, same one-confirmation rule) before it answers:

1. the maker's own spend of the taker payment is found with a confirmation: the
   call MUST refuse with a text that says the claim of the taker payment on the
   taker coin is on the chain and that the maker payment on the maker coin belongs
   to the taker and is not refunded;
2. the spend is found without a confirmation, or the search fails or cannot
   decide: the call MUST refuse with the texts of R83 item 3, and MUST build no
   transaction;
3. the taker's refund of the taker payment is found with a confirmation, or
   nothing spent the taker payment: the maker payment MAY be refunded. One info
   line names the swap and both tickers and says which of the two applies. The
   refund time, the refund gate and the refund build are exactly as for a swap
   without a spend (R78). Unlike R83 item 4, an unspent taker payment does not
   refuse here, because no spend was recorded as sent (the same answer as R82
   item 2 gives in the run loop).

A swap that did not reach the claim step makes no search and is unchanged. R83
(a record that holds the sent spend) is unchanged. A refusal of this rule changes
nothing (R76). The automatic refund of the run loop (R82) is not changed by this
rule.

> **As built (2026-11-13).** `MakerSwap::recover_funds_tracked` in
> `mm2src/mm2_main/src/lp_swap/maker_swap.rs`: in the arm of the maker payment
> search that finds the maker payment unspent, a second branch, taken when the
> record holds no sent spend, `taker_payment_spend_attempted` is set (the replay of
> the saved events sets it) and the taker payment is known, calls
> `look_at_taker_payment_for_recovery` unchanged and answers as above; a refund or
> an unspent payment goes on into the existing refund code. Tests
> (`maker_swap_tests` in the same file, 7 new):
> `test_recover_funds_failed_claim_call_confirmed_own_claim_is_refused`,
> `test_recover_funds_failed_claim_call_unconfirmed_own_claim_is_refused`,
> `test_recover_funds_failed_claim_call_failed_taker_search_is_refused_as_undetermined`,
> `test_recover_funds_failed_claim_call_taker_refund_confirmed_refunds_the_maker_payment`,
> `test_recover_funds_failed_claim_call_unspent_taker_payment_refunds_the_maker_payment`,
> `test_recover_funds_failed_claim_call_unspent_taker_payment_before_the_lock_is_too_early`,
> `test_recover_funds_claim_step_not_reached_makes_no_taker_payment_search`.
> The six fixtures that reach the claim step are restored from a saved log in which
> `TakerPaymentSpendFailed` takes the place of `TakerPaymentSpent`; the seventh,
> `test_recover_funds_claim_step_not_reached_makes_no_taker_payment_search`, from the same log with
> `TakerPaymentSpent` replaced by `TakerPaymentValidatedAndConfirmed`, so that neither the spend nor
> its failure is in the log. One existing test (`test_recover_funds_maker_payment_refund_errored`, a
> restored swap that ended in the failed refund) now mocks the taker search, because its log holds
> the failed claim call.
> Run on 2026-11-13: `cargo test -p mm2_main --lib lp_swap::maker_swap` passed, 96 tests of which these
> seven are new.

> **Status note (2026-11-26, Reloaded-original, clean side; maintainer
> decisions of 2026-11-23, 2026-11-24 and 2026-11-26).** `recover_funds_of_swap`
> also accepts a swap of version two (chapter 52). It recovers a version-two
> swap only when the swap ended at the bound of a refund step, judged by the
> structure of its saved events: the last event is `Aborted`, the event before
> it is the refund-required event of that step, and the abort carries the
> discriminant that step ends with at its bound. The recoverable endings are:
>
> 1. the maker: `MakerPaymentRefundRequired`, then `Aborted` with
>    `InternalError`;
> 2. the taker's refund of its payment: `TakerPaymentRefundRequired`, then
>    `Aborted` with `TakerPaymentRefundFailed`;
> 3. the taker's refund of its funding: `TakerFundingRefundRequired`, then
>    `Aborted` with `TakerFundingRefundFailed`.
>
> No text marker is read. An abort of the same step with the same
> discriminant for another reason (a refund broadcast that failed) is
> recovered as well; that is safe because the recovery repeats every read
> and refunds only on determined answers. The recovery makes one attempt of
> that refund step, with fresh reads under §51.6G R100 (two agreeing nodes,
> or the node the operator trusts) and without any wait: the refund gate, the
> look at the taker payment (the maker after the claim step, the taker always)
> or the search for the spend of the funding, and then the refund. A read
> that is undetermined under R100, or that fails, builds no refund. Inputs
> the refund-required event does not hold are read from the swap's saved
> events, as chapter 52 states. It answers in the existing shapes:
>
> 1. the refund was broadcast: `RefundedMyPayment` with the refund;
> 2. the taker's look found the maker's spend of the taker payment, whose
>    secret matches the hash: the maker payment is claimed, and the answer
>    is `SpentOtherPayment` with the claim;
> 3. the taker's funding was spent into the taker payment: the attempt goes
>    on as the refund of that payment (items 1 and 2);
> 4. an error, building no transaction, when the maker's own claim of the
>    taker payment is found, when the funding is already refunded, when the
>    refund gate asks to wait (with the seconds), when a read gives no answer
>    the refund may rest on (naming the read, the coin and, for a read
>    undetermined under R100, the fix), when the saved events lack what a
>    read needs, or when the look finds the taker payment already spent
>    and no maker secret in the spend (the answer says so);
> 5. for every other ending of a version-two swap, the error that the swap is
>    not recoverable.
>
> The recovery of one version-two swap runs once at a time: a second call
> for the same swap while one is running gets an error answer at once. The
> maker's recovery does not look for its own earlier refund; a repeated call
> after a refund is refused by the chain. A recovery records no event with
> the swap. The answers for a legacy swap are
> unchanged.

> **Status note (2026-12-09, Reloaded-original, clean side; maintainer
> decisions LKC and LKD of 2026-12-09, LKO of 2026-12-10).** §51.6L does
> not change R84, and it adds one exception to R83 item 4 (R139). After a
> claim that was mined and failed, the taker payment is unspent on its
> chain. While the taker payment is found unspent (agreed under R100), the
> maker's manual recovery then sends the claim again instead of refusing,
> with no time condition (decision LKS of 2026-12-10). In every other case
> R83 item 4 refuses as before. The taker's manual recovery for a recorded
> claim that is not confirmed is bound by R135.

> **Status note (2026-12-19, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-19).** A refund of the node's own payment can be sent
> on one host's answer when fewer than two hosts answer: the status note of
> 2026-12-19 at the end of §51.6G. No sentence above is changed.

> **Status note (2026-12-26, Reloaded-original, clean side; maintainer's
> decision of 2026-12-26).** *A gap of the note of 2026-11-26.* A step of a
> version-two swap whose chain read stays undetermined until its bound ends
> in `Aborted` (chapter 52, the status notes on the bounds of its waits),
> and every such abort text names the fix and then
> `recover_funds_of_swap`. Four of these endings lie outside a refund step,
> so the note of 2026-11-26 refuses them (its item 5) although funds are on
> chain:
>
> 1. the taker's search for the spend of the taker payment, in
>    `TakerPaymentSent` or `TakerPaymentSentAndPreimageSendingSkipped`,
>    reason `MakerDidNotSpendInTime`: the taker payment is not refunded;
> 2. the taker's read of the maker payment's confirmation, in
>    `MakerPaymentAndFundingSpendPreimgReceived`, reason
>    `MakerPaymentNotConfirmedInTime`: the taker funding is neither spent
>    nor refunded;
> 3. the maker's search for the spend of the taker funding, in
>    `MakerPaymentSentFundingSpendGenerated`, reason `FundingSpendError`:
>    the maker payment is not refunded;
> 4. the maker's read of the taker payment's confirmation, in
>    `TakerPaymentReceived` or `TakerPaymentReceivedPreimageSkipped`,
>    reason `InternalError`: the maker payment is not refunded.
>
> A swap that ends inside a refund step keeps the recovery of the note of
> 2026-11-26. In release 0.6.0
> these four endings stay refused and are a known limitation; version-two
> swaps are not ready in that release. That release starts no new
> version-two swap; the swaps concerned are those loaded from a reference
> node, which are resumed whatever the version-two switch says. The fix, a
> recovery of each ending by one attempt of the refund step that holds the
> funds, is planned for the next version (plan
> `v2-recovery-of-capped-endings`). No sentence above is changed.

> *Pointer (2026-12-26, KDF Spec Reader; passed the KDF Dirty Gate on
> 2026-12-26, measure 0.03; attestation in chapter 52 §52.16).*
> At the rows `v2.6.0-beta` and `v3.0.0-beta`, `recover_funds_of_swap` is
> not on the mmrpc 2.0 surface (`NoSuchMethod`, HTTP 400), and its legacy
> form answers the not-found error for the uuid of every version-two swap
> (R112). The recovery of version-two swaps in the notes above therefore
> has no reference counterpart.
> [Chapter 52](52-swap-v2-state-machine.md), the status note of
> 2026-12-26 before R35, records this. No sentence above is changed.

> **Status note (2026-12-26, Reloaded-original, clean side; maintainer's
> decision of 2026-12-26).** *The four endings of the first status note
> of 2026-12-26 above, on the capped endings, are recovered.*
> `recover_funds_of_swap` accepts each of them, judged as the endings of
> the note of 2026-11-26 are: the last event is `Aborted` with the reason
> that note on the capped endings gives, and the event before it is a
> state it gives.
> The second states are stored as
> `TakerPaymentSentAndPreimageSendingSkipped` and
> `TakerPaymentReceivedAndPreimageValidationSkipped`. The same state
> followed by `Aborted` with another reason is still refused. In each of
> these states the only abort written without a refund-required state
> before it is the one at the bound of the read; every other failure there
> goes to a refund-required state first. So each accepted ending has funds
> on chain.
>
> The recovery makes one attempt of the refund step that holds the funds,
> built from the saved events, with fresh reads and without any wait, as
> the note of 2026-11-26 says:
>
> 1. ending 1: the refund of the taker payment, after the look for the
>    maker's spend of it; a spend whose secret matches the hash claims the
>    maker payment, and the answer is `SpentOtherPayment`;
> 2. ending 2: the refund of the taker funding;
> 3. endings 3 and 4: the refund of the maker payment. After ending 3 the
>    maker has not reached its claim step, so no look at the taker payment
>    runs; after ending 4 it runs, with two agreeing hosts.
>
> A refund may go out on one host's answer under the note of 2026-12-19
> at the end of §51.6G, with its entry and its follow-up. For ending 1 the
> follow-up counts its 30 days from the lock time of the taker funding,
> not of the taker payment, because the saved events hold no
> refund-required event; it stays open longer than needed. The answers
> are those of the note of 2026-11-26. `my_swap_recovery_status` shows
> these swaps as recoverable. The refusal of every other ending says that
> only a swap that ended at the deadline of its refund step, or at the
> deadline of a chain read with its own funds on chain, is recovered. A
> refused call still adds an attempt entry. The abort texts of the four
> endings no longer tell the user to add a server on a second host or to
> set `swap_evidence_node`; they say what the call does once the servers
> of the swap's coins answer again (chapter 52, the status notes of this
> date after R18, R19, R30 and R31). No sentence above is changed.

## 51.6E Reference Behavior of the Coin Families: Spend Search, Secret Extraction, Refund Eligibility

> **Status (2026-11-22; KDF Spec Reader, round 0.5.0-23).** Reference record,
> read at the rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A. The
> two rows behave alike except where a rule names a difference. **Gate status:
> passed the KDF Dirty Gate on 2026-11-22, measure 0.03 (chapter 01 R40;
> attestation in §51.16).** R85–R92 state what the reference does. They do not
> require Reloaded to copy a missing check: none of the behavior below is
> carried on the wire, so a stricter check on Reloaded's side changes no
> message and no transaction a peer validates. The findings are informative
> (chapter 01). The reading was of source only; nothing here was observed on a
> running reference node.

The legacy machines of this chapter rely on four operations that every coin
family supplies in its own way:

- the *wait for a spend* of a payment, which the taker uses in R30;
- the *search for a spend or a refund* of a payment, which the manual
  recovery `recover_funds_of_swap` uses on both sides (in Reloaded also
  R31a and R82–R84);
- the *extraction of the secret* from the transaction that spent the taker
  payment (R30 and the taker's manual recovery);
- the answer to *"can this payment be refunded now"*, which the refund
  stages (R18, R31) and the manual recovery ask before they build a refund.

**R85.** *The machine does not check the secret itself.* The swap machine
hands the swap's secret hash and the spending transaction to the taker
coin's extraction and uses the 32 bytes that come back as the secret: it
records them in `TakerPaymentSpent` and spends the maker payment with them.
The machine compares nothing. Whether the value was compared with the secret
hash therefore depends on the taker coin's family alone: it is compared for
the UTXO families (R90) and for QRC20 (R89), and it is not compared for
ETH/ERC20 (R86) and for Tendermint (R91). When the extraction answers an
error, the run loop takes the exit R30 states (`TakerPaymentWaitForSpendFailed`,
then `STAGE-FINISH`) and the manual recovery fails with that error. When the
extraction answers a value that is not the secret, the spend of the maker
payment is built with it; when that spend fails, the run loop records
`MakerPaymentSpendFailed`.

> **Observation (informative, 2026-11-22).** At both rows the run that
> records `MakerPaymentSpendFailed` ends at `STAGE-FINISH`. The refund chain
> that R31 names for this event is reached through the resume map (R32) when
> the swap is started again, not within the same run.

**R86.** *ETH and ERC20: the secret comes from the call input only.* The
extraction decodes the call input of the spending transaction as a call of
the swap contract's claim method and returns its third argument, the
`secret` of `receiverSpend(bytes32 id, uint256 amount, bytes32 secret,
address tokenAddress, address sender)`. Further:

1. The receipt and the logs of the transaction are not read. The
   `ReceiverSpent(bytes32 id, bytes32 secret)` event carries the secret too,
   and the reference found the transaction through that event (R87), but the
   secret in the event is never used.
2. The value is not compared with the swap's secret hash. The hash is handed
   to the extraction and is not used by it.
3. The recipient of the transaction is not compared with the swap contract,
   and the `id` argument is not compared with the swap's id.
4. A call input that is not a call of the claim method is an error. Only
   the transaction's own call input is read; a claim that reaches the swap
   contract through a call of another contract is not seen there, and R85's
   error exit applies although the event with the secret is on the chain.
5. *Row difference.* At `v2.6.0-beta` the expected method is chosen by the
   swap: `receiverSpendReward` when the swap uses the watcher reward,
   otherwise `receiverSpend`, and only that one is accepted. At `v3.0.0-beta`
   either method is accepted, recognized by its selector, whatever the swap
   uses; the secret is the third argument in both. At `v3.0.0-beta` a call
   input shorter than a selector is an error.

**R87.** *ETH and ERC20: a spend or a refund is found through the swap
contract's event logs.* Neither the wait nor the search scans transactions
or their call input. Both ask the node for logs (`eth_getLogs`) that the
swap contract's address emitted with the event's signature as the first
topic, over a block range, and accept a log whose data begins with the
32-byte swap id. The id is the first argument of the payment transaction's
own call input. The contract address is the one the swap negotiated; in the
wait, when none is given, it is the recipient of the payment transaction.

1. *Wait for a spend.* Only `ReceiverSpent` is asked for. The range runs
   from the swap's start block of that coin to the node's tip, in windows of
   the coin's `logs_block_range`, and the whole pass is repeated at the
   caller's interval until the deadline, which is measured on the local
   clock. A refund is not looked for. When a log matches, the transaction it
   names is fetched by its hash, repeatedly until the node returns it or the
   deadline passes, and that transaction is the result.
2. *Search.* The same range is walked in ascending windows. In each window
   `ReceiverSpent` is asked for first and `SenderRefunded` second; the first
   matching log decides between *spent* and *refunded*, and the transaction
   it names is the result. A matching log whose transaction the node does not
   return is an error. No match up to the tip is the answer *nothing found*.
3. *Not checked, in either.* The receipt of the transaction is not read, so
   its execution status is not checked. No number of confirmations is
   required. A marker that the node sets on a log of a block that left the
   chain is not read.
4. *Row difference.* At `v2.6.0-beta` the payment's call input is decoded as
   the method the swap's watcher-reward setting selects (`ethPayment` or
   `erc20Payment`, or their `...Reward` forms). At `v3.0.0-beta` the method is
   recognized by its selector.

> **Note (informative).** A log is produced only by a call that completed, so
> a transaction found through the event did execute the claim or the refund.
> That is a property of the chain, not a check the reference makes; item 3
> stands for everything the log does not prove, for example how deep the
> block is.

**R88.** *Refund eligibility: the local clock, except for the UTXO coins
that read the chain's median time past.* The answer to "can this payment be
refunded now" has one general rule and a few family rules.

1. *General rule.* The payment is refundable when the local wall clock is
   strictly later than the lock time. Otherwise the answer is to wait for
   the difference plus one second. No chain time is read (no tip timestamp,
   no median time past, no height) and there is no margin beyond that one
   second.
2. *Families under the general rule:* ETH and ERC20, QRC20, SLP and
   Tendermint. None of them has a rule of its own, at either row.
3. *Families with their own rule:* a standard UTXO coin, BCH and the QTUM
   base coin. While the local clock is before the lock time the answer is to
   wait, as in item 1 but at most 3600 seconds at a time. After it, the
   chain's median time past is read, and the payment is refundable when the
   lock time is strictly less than the median time past; otherwise the
   answer is to wait for the difference plus one second, at most 3600
   seconds. KMD has a further condition that this section does not restate.
   Sia has its own rule (chapters 20 and 54); the shielded coin follows the
   general rule (chapter 39 R39.5.12 item (a)).
4. *What the general rule means per family.* For ETH, ERC20 and QRC20 the
   swap contract applies its own lock-time condition when the refund call
   executes; the reference does not read the chain's time before it sends
   the call. For QRC20 the rule is the general one although the QTUM base
   coin reads the median time past. For SLP the rule is the general one
   although the refund is a transaction of the platform coin, whose own rule
   reads the median time past. For Tendermint the general rule is all the
   reference has, and the refund call it then makes answers an error
   (chapter 18 R18.11.15); the chain refunds by height on its own.
5. *Where the answer is used.* The refund stages of R18 and R31 sleep for
   the time the answer names and ask again; the manual recovery refuses with
   an error that names the time.

> **Code-quality finding (informative).** An SLP refund is asked for by the
> wall clock alone, while the platform chain's lock-time rule (BIP 113)
> counts a time-locked transaction as final only once the median time past
> has passed its lock time, and the median time past trails the wall clock.
> A refund sent in between is not final under that rule, which is the case
> the platform coin's own answer waits out. *Proposed fix:* answer an SLP token's refund
> eligibility with the platform coin's rule (item 3). The same reasoning
> suggests reading the chain's time for a contract-based family before the
> refund call is sent, for example the tip block's timestamp against the lock
> time, instead of relying on the local clock.

> **Status note (2026-12-12, as built).** The families of item 3 (the
> standard UTXO coins, KMD included, BCH and the QTUM base coin) and SLP
> tokens, whose refund is a transaction of the BCH chain, now answer a
> refund that the node rejects as not yet final as retriable, as the shielded
> coin does (chapter 39 R39.5.13): the refund stages of R18 and R31 wait, go
> back to the gate and send again, until the lock time plus 3700 seconds; at
> that bound the refund fails as before. A rejection is recognized by the text
> "non-final" in the node's or the Electrum server's error, in any case, by
> one helper that both families use. Every other rejection stays terminal, and
> the other families keep the default, which never retries. Tests: the
> classifier on coin-daemon and Electrum texts and on other rejections, the
> answer of each family, and a maker and a taker refund stage that is rejected
> as non-final and then accepted, or still rejected at the bound.

**R89.** *QRC20: candidates by token history and event presence, the match
by call data.* The search and the wait work on the token's `Transfer`
history (chapter 38 R38.6.4Q.8 for the Electrum methods).

1. *Search, the payment first.* The payment transaction must have at least
   one confirmation; without it the search answers an error. Its receipts
   are read, the `erc20Payment` call among its outputs is located, and the
   receipt of *that* output is checked: an `excepted` value other than none
   is an error. The swap id in the call must equal the id derived from the
   swap's lock time and secret hash, otherwise the search answers an error.
2. *Search, the spend.* The candidates are the receipts in the token's
   `Transfer` history of the payment's receiver address, from the swap's
   start block. A receipt qualifies when it holds a `Transfer` log and a log
   whose only topic is the `ReceiverSpent` signature. The transaction of a
   qualifying receipt is fetched, and all of its outputs are examined for a
   `receiverSpend` call whose `id` is the swap id and whose `secret` hashes
   to the swap's secret hash (item 6). The first such transaction is the
   answer *spent*.
3. *Search, the refund.* Only when no spend is found: the same procedure
   with the `SenderRefunded` signature, over the `Transfer` history of the
   node's own address, and a `senderRefund` call with the swap id in any
   output. The first such transaction is the answer *refunded*.
4. *Not checked for the spend and the refund.* The `excepted` value of the
   receipt is not read; the presence of the event log stands in for the
   outcome. The address that emitted the event log is not compared with the
   swap contract, and the log's data (the id) is not read. The event is not
   tied to the call that was matched: the event is looked for in a receipt,
   the call in the whole transaction, and the receipt's output index is not
   compared with the index of the output that holds the matched call. The
   contract address of the matched call's output is not compared with the
   swap contract. No confirmation is required of the spend or the refund.
5. *Wait for a spend.* Item 2 is repeated at the caller's interval until the
   deadline, with the id and the secret hash taken from the payment's own
   call; the payment's details are read first as in item 1, retried until
   they can be read. A refund is not looked for.
6. *Extraction.* Every output of the spending transaction is examined for a
   `receiverSpend` call. Its `secret` is accepted when
   RIPEMD-160(SHA-256(secret)) equals the swap's 20-byte secret hash; a
   32-byte secret hash is first reduced with RIPEMD-160. An output that does
   not match is skipped, and a transaction without a matching output is an
   error. The `id` is not compared here.
7. The two rows are identical for QRC20.

> **Code-quality finding (informative).** The search has one form for both
> directions (a payment of the node and a payment of the counterparty), and
> its refund step always reads the `Transfer` history of the node's own
> address. A refund of the counterparty's payment moves the tokens to the
> counterparty and does not appear there, so for a counterparty's payment the
> search can answer *spent* or *nothing found*, never *refunded*. *Proposed
> fix:* read the refund candidates from the history of the payment's sender.
> A second point follows from item 4: tie the event to the matched call by
> the receipt's output index, compare the emitting address with the swap
> contract, and read the receipt's `excepted` value.

**R90.** *UTXO families, including SLP: the input that spends the swap
output decides.* The search rebuilds the swap script from the lock time, the
secret hash and the two keys, and requires the payment transaction's swap
output to pay to that script's hash; otherwise it answers an error. The swap
output is output 0 for a standard UTXO coin and output 1 for an SLP token
(output 0 of an SLP transaction is its metadata output).

1. *Finding the spending transaction.* Over Electrum the history of the
   output's script is read (a history with fewer than two entries means
   *nothing found*), and each transaction in it is examined for an input
   that refers to the swap output. With a native node the wallet's
   transactions since the swap's start block are examined in the same way,
   leaving out conflicting ones. No confirmation is required. For an SLP
   token the lookup is the platform coin's; nothing token-specific is
   checked on the spending transaction.
2. *Classification.* The spending transaction is classified by the signature
   script of the input that refers to the swap output, wherever that input
   stands in the transaction; the first input has no special role. When the
   third element of that script is the empty push, the answer is *spent*;
   otherwise, when its second element is the push of the number one, the
   answer is *refunded*; otherwise the search answers an error. These are
   the two forms a spend of the swap script takes: signature, secret, empty
   push, script for a claim; signature, one, script for a refund. The secret
   is not examined at this step.
3. *Wait for a spend.* The lookup of item 1 is repeated at the caller's
   interval until the deadline, and the spending transaction is returned
   without classification. A refund found this way fails at the extraction.
4. *Extraction.* Every input of the spending transaction is examined, and in
   each signature script every 32-byte data push. The first push whose
   RIPEMD-160(SHA-256(push)) equals the swap's 20-byte secret hash is the
   secret; a 32-byte secret hash is first reduced with RIPEMD-160. The
   extraction is not limited to the input that spends the swap output or to
   a position in the script. Witness data is not examined. A transaction
   without such a push is an error.
5. The two rows are identical in all of this. The baseline anchor differs
   in two points: it classifies by the first input of the spending
   transaction, and it reads the secret from the second element of each
   input's signature script (with the same hash comparison).

**R91.** *Tendermint: the first message only, no comparison.* The extraction
decodes the first message of the spending transaction as the dialect's
claim message and returns its `secret` field, hex-decoded to exactly 32
bytes (chapter 18 R18.11.14). Other messages are not examined, so a
transaction that carries the claim in a later message is an error. The value
is not compared with the swap's secret hash. The search (chapter 18
R18.11.16) and the wait (chapter 18 R18.11.19) take the first result of the
transaction search `claim_htlc.id='<id>'`; neither examines the result code
of the transaction found, and neither establishes which of its messages is
the claim. The payment's own HTLC is read from the first message of the
payment transaction. The two rows are identical.

> **Code-quality finding (informative).** For ETH/ERC20 and Tendermint the
> value that becomes the swap's secret is taken from one fixed place of the
> spending transaction and is not compared with the secret hash (R86, R91),
> while the UTXO families and QRC20 compare it. *Proposed fix:* compare the
> extracted value with the swap's secret hash in the machine, for every
> family, using the hash algorithm the swap selected (R71), and treat a
> mismatch as "not found here" rather than as the secret. For ETH/ERC20 the
> `secret` word of the matching `ReceiverSpent` log is a second source when
> the call input does not decode; for Tendermint every message of the
> transaction can be examined for a claim with the swap's HTLC id.

**R92.** *Not established by this reading.*

1. Nothing was run. How a node answers the log request across a
   reorganization, and how real QTUM and Tendermint servers index failed
   calls, was not examined.
2. The KMD condition named in R88 item 3 and the Sia and shielded rules are
   not restated here.
3. The watcher's own search and extraction, the swaps of the second protocol
   version, and the Tron-VM form of the EVM family (chapter 21) are outside
   this section.
4. The QRC20 history of R89 was read for both clients; with a native node
   the candidates come from the node's log search over the token contract
   in steps of 100 blocks, filtered to receipts with a `Transfer` log. The
   server-side behavior of either source was not examined.
5. Whether this repository's code already differs from R85–R91 was not
   surveyed in this reading, apart from the baseline comparison in R90
   item 5.

> **Status note (2026-11-22, Reloaded-original, clean side; maintainer decision
> of 2026-11-22).** Reloaded answers "can this payment be refunded now" from the
> chain's time for three families that R88 item 2 records under the general
> rule. An SLP token answers with its platform coin's rule (R88 item 3). A QRC20
> token answers with the QTUM base coin's rule: the payment is refundable once
> the QTUM chain's median time past is past the lock time. An ETH or ERC20 coin
> waits on the local clock until the lock time, at most 3600 seconds at a time,
> then reads the latest block's timestamp: the payment is refundable when that
> timestamp is past the lock time; otherwise the answer is to wait for the
> difference plus one second, at most 60 seconds, so that a node that lags
> behind is asked again soon. A failed read is an error, which the refund stages
> of R18 and R31 retry. The Tron-VM form of the EVM family, which R92 item 3
> leaves outside §51.6E, keeps its current rule; Tendermint, Sia and the
> shielded coin keep the rules R88 records. Reloaded's manual recovery does not
> ask this answer: it has its own gate (the local clock past the lock time plus
> 3700 seconds, and for the shielded coin the chain's median time past), which
> is unchanged, as is the clock check before a refund. No message and no
> transaction a peer validates changes, which §51.6E permits.

> **Status note (2026-11-22, Reloaded-original, clean side; maintainer decision
> of 2026-11-22).** Reloaded's QRC20 search and wait take a candidate
> transaction as the spend (the refund) of the payment only when one of its
> outputs is the `receiverSpend` (`senderRefund`) call of the swap to the swap
> contract the payment used, and the receipt of that same output reports no
> exception and holds the `ReceiverSpent` (`SenderRefunded`) event, with the
> event signature as its only topic, emitted by that swap contract, its data
> beginning with the swap id. A candidate that fails is skipped and the search
> goes on. The refund candidates come from the history of the payment's
> sender, whichever side the node is. The payment checks of R89 item 1, the
> secret-hash check of the spend and the extraction of R89 item 6 are
> unchanged. This is stricter than the reference record of R89, which §51.6E
> permits; no message and no transaction a peer validates changes.

> **Status note (2026-12-30, Reloaded-original, clean side; maintainer
> decisions of 2026-12-29 and 2026-12-30): a spend of a UTXO swap payment is
> classified by the branch its script takes, and the secret is read by its
> hash.** This note adds to R90 and to R100; their text stays as written. It
> applies to the UTXO families of R90 (the standard UTXO coins, BCH, QTUM and
> SLP) and to the transparent side of the shielded coin (chapter 39). No
> reference input was used. It needs no Dirty Gate pass.
>
> - *The branch.* The input that spends the payment output pushes the redeem
>   script last. The item just below it is the one that the script's first
>   `OP_IF` reads. The spend took the claim branch when that item reads false
>   as the script engine reads it: empty, or every byte zero, the last byte
>   also allowed to be the sign byte `0x80`. It took the refund branch when
>   that item reads true. The form of the push does not matter: an opcode that
>   pushes a small number, a direct push and the longer push opcodes are all
>   read by the value they push.
> - *Always an answer.* A spend that a search found, and under R100 one that
>   the reads agree on, is therefore always a claim or a refund. There is no
>   third answer and no error for it. Only an input script that cannot be read
>   as a sequence of at least two pushes is classified by its content: a claim
>   when one of the pushes that can be read is a 32-byte preimage of the
>   swap's secret hash under the comparison of R72A, otherwise a refund. A
>   reader that does not know the secret hash takes, in that case, the hash
>   that the pushed redeem script commits to.
> - *The secret.* The secret of a claim is the 32-byte push whose hash matches
>   the swap's secret hash under the comparison of R72A, at any position of
>   the input and in any push form. A push of another length or with another
>   hash is not the secret.
> - *Who uses it.* The rule is shared by every reader of these spends: the
>   taker's wait for the maker's claim (R30), the searches for a spend or a
>   refund on both sides and in `recover_funds_of_swap`, the agreement and the
>   self-proving claim of R100, which also requires the claim branch, and the
>   swap watcher. The every-server look of R100 no longer counts a spend as
>   not found because its script could not be classified.
> - *Why.* A spend means what the script did with it, not where an item
>   stands. Reading it as the script engine does gives every reader the answer
>   the chain gave.

## 51.6F Reference Behavior of an EVM Token Leg: Fee Descriptors, Volume Limits, Swap-Contract Negotiation

> **Status (2026-11-22; KDF Spec Reader, round 0.5.0-27).** Reference record,
> read at the rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A. The
> two rows behave alike in every rule below. **Gate status: passed the KDF
> Dirty Gate on 2026-11-22, measure 0.03, no findings (chapter 01 R40;
> attestation in §51.16).** R93–R99 state what the reference does in a legacy
> swap when one coin is an ERC20 token of the EVM family. They complete R24 and
> R53–R55 and edit no sentence of this chapter. The reading was of source only;
> nothing here was observed on a running reference node. The gas figures
> themselves are bound in [chapter 57](57-evm-fee-inputs.md) and are not
> restated.

In this section the *token* is an ERC20 token and the *platform coin* is the
coin that pays its gas. "Available" means a coin's spendable balance minus
the amount running swaps reserve in that coin (R53).

**R93.** *Fee descriptor of a token.* Every fee figure of a swap is a
descriptor with the members `coin`, `amount` and `paid_from_trading_vol`.
For a token:

| Figure | `coin` | `paid_from_trading_vol` |
|---|---|---|
| fee to send the swap payment | platform coin's ticker | `false` |
| fee to spend the counterparty's payment | platform coin's ticker | `false` |
| fee to send the taker fee (DEX fee) | platform coin's ticker | `false` |
| the legacy `get_trade_fee` figure | platform coin's ticker | `false` |
| the taker fee (DEX fee) itself | the token's ticker | `false` |

`amount` of the first four is a quantity of the platform coin. The EVM
family never sets `paid_from_trading_vol` to `true`, for a token or for a
platform coin: no gas is taken out of the traded volume.

**R94.** *`trade_preimage` with a token.* The answer keeps its ordinary
members: `base_coin_fee`, `rel_coin_fee` and `total_fees`, for `buy` and
`sell` also `taker_fee` and `fee_to_send_taker_fee`, and for `setprice` with
`max` the volume members.

- The fee member of the side that pays (`base` of `setprice` and `sell`,
  `rel` of `buy`) is the fee to send the payment. The fee member of the
  other side is the fee to spend the counterparty's payment. When that side
  is a token, the member names the platform coin (R93).
- `taker_fee` names the paying coin, so a paying token is named there, and
  `fee_to_send_taker_fee` names its platform coin.
- `total_fees` has one entry per ticker named by the members above. An
  entry's `amount` is the sum of the figures naming that ticker, and its
  `required_balance` is the sum of those not paid from the trading volume,
  which for the EVM family is the same sum. An entry whose amount is zero is
  left out. A taker paying with a token therefore gets one entry for the
  token (the taker fee) and one for the platform coin (all gas figures in
  that coin, from both sides when both coins share the platform).

**R95.** *`trade_preimage` when the platform coin is short.* The answer is an
error and carries no fee figure.

1. *The typed refusal.* `NotSufficientBaseCoinBalance`, HTTP 400. Its data
   are `coin` (the platform coin's ticker), `available` (the platform coin's
   available balance), `required` and `locked_by_swaps` (the amount reserved
   in the platform coin). `required` is the platform-coin gas of one side
   only:
   - a maker paying with the token: the fee to send the payment;
   - a taker paying with the token: the fee to send the payment plus the fee
     to send the taker fee;
   - a token on the receiving side: the fee to spend the counterparty's
     payment.
2. *Order.* The paying side is checked first, and within it the platform
   coin before the token. The token's own check follows and compares the
   token's available balance with the volume, plus the taker fee for a
   taker; it answers `NotSufficientBalance` naming the token. No gas enters
   the token's `required`. The receiving side is checked last.
3. *No sum across sides.* Each side's figure is compared with the available
   balance on its own. Two sides that both need the platform coin are not
   added together.
4. *Token against its own platform coin.* When the other coin of the pair is
   the platform coin itself, that side's shortage is reported as
   `NotSufficientBalance` naming the platform coin, because the fee coin and
   the checked coin are the same.
5. *Earlier failure at an estimate.* Two figures ask the node for a gas
   estimate before any balance is compared: the fee to send the taker fee
   (chapter 57 §57.4), and the approve part of the payment fee when the
   token allowance is below the volume (chapter 57 R57.5.3b). A node that
   refuses the estimate makes the method answer `Transport`, HTTP 500,
   instead of item 1.
6. *`setprice` with `max`.* The volume is that of R97 item 1, with its
   platform-coin check, before the figures above are computed.

**R96.** *Swap start and the fee members of the swap status.* At
`STAGE-START` each side computes its descriptors anew and runs the checks of
R95 items 1–4, leaving out its own reservation (R53).

- *Failure.* A shortage of the platform coin, or a refused estimate, ends
  the swap with `StartFailed`. Nothing is sent to the peer. The event's
  error text is not bound.
- *Success.* The data of the `Started` event carry the descriptors, each
  with `coin`, `amount` (a decimal) and `paid_from_trading_vol`:
  - maker: `maker_payment_trade_fee`, `taker_payment_spend_trade_fee`;
  - taker: `fee_to_send_taker_fee`, `taker_payment_trade_fee`,
    `maker_payment_spend_trade_fee`.

  `my_swap_status` and `my_recent_swaps` show them as part of the event. For
  a token leg they name the platform coin with `false`, as in R93.
- *Quotes, not receipts.* The figures are the estimates made at the start.
  They are not replaced by the gas the transactions paid, and the payment
  events carry a transaction and its hash, no fee.
- *Reservation.* A descriptor naming the platform coin counts toward the
  platform coin's reserved total (R53–R55), not toward the token's.
- *Fee-exempt taker.* When the trade carries no DEX fee (chapter 08), the
  fee to send the taker fee is a zero descriptor that names the taker coin
  itself, for a token as well.

*Code-quality finding (informative; apparent from the reading, no audit was
made).* The taker's check requires the fee to send the taker fee and the fee
to send the payment to name the same coin. For a fee-exempt taker paying
with a token they do not: the first names the token (R96), the second the
platform coin (R93). As read, such a swap ends with `StartFailed` on an
internal error. *Possible remedy:* let the zero descriptor name the fee coin
of the payment, or skip the comparison when its amount is zero.

**R97.** *`max_maker_vol` and `max_taker_vol` for a token.*

1. *`max_maker_vol`.* The volume is the token's whole available balance.
   Nothing is taken off it for gas. The fee to send the payment is computed
   at the maker's upper-bound stage (chapter 57 R57.3.4) and compared with
   the platform coin's available balance. When that is short the method
   answers `NotSufficientBaseCoinBalance`, HTTP 400, with the four data
   members of R95 item 1; it does not answer a zero volume. The fee to
   spend the counterparty's payment is not reserved; no counterparty coin
   is known to the method.
2. *`max_taker_vol`.* The result is the largest volume that, with its DEX
   fee, fits into the token's whole available balance. **No platform-coin
   reserve is applied, the platform coin's balance is not read, and there is
   no error for a short platform coin**: the answer is the same with an
   empty platform-coin balance. The fee to send the taker fee is not
   computed for a token. The fee to send the payment is still computed, only
   to learn its coin, so the allowance read and a possible approve estimate
   happen and their failure fails the method with the legacy error body,
   HTTP 500.
3. *Token balance too small.* The floor is the coin's minimum transaction
   amount, which is zero for the EVM family (chapter 57 R57.7A.3). Below it,
   `max_maker_vol` answers `NotSufficientBalance` naming the token. The
   legacy `max_taker_vol` answers success with a zero `result` when the
   volume is not above the floor; it turns every insufficient-balance
   outcome into zero.
4. *Contrast.* For a platform coin both methods take the gas figures off
   the volume, because the fee coin is the coin itself.

*Code-quality finding (informative; apparent from the reading).* The two
methods disagree for a token. `max_maker_vol` refuses when the platform coin
cannot pay the gas; `max_taker_vol` returns a volume that `buy`, `sell` and
`trade_preimage` then refuse with `NotSufficientBaseCoinBalance`. *Possible
remedy:* run the platform-coin check of item 1 in `max_taker_vol` too, with
the payment fee plus the fee to send the taker fee as the required amount.

**R98.** *Which swap-contract addresses travel.* (Completes R26, R59.)

- *Maker's `Negotiation`.* `maker_coin_swap_contract` and
  `taker_coin_swap_contract` are, for each coin, the primary swap contract
  the maker's own coin holds from its activation: 20 bytes for an EVM coin
  or token, an empty byte string for a coin that has none. The maker never
  declares its fallback contract.
- *Taker's `NegotiationReply`.* The two members are the addresses the taker
  selected by R99. They are not always the taker's own primary contract.
- *Nowhere else.* No other legacy swap message carries a contract address;
  the payment messages carry transactions. The order-match messages carry
  none for an EVM coin ([chapter 59](59-legacy-ordermatch-negotiation.md)
  R59.4.7), and the watcher message carries none.
- *Status.* The `Started` data show the node's own primary addresses as
  `maker_coin_swap_contract_address` and `taker_coin_swap_contract_address`.
  The `Negotiated` data show the selected ones as
  `maker_coin_swap_contract_addr` and `taker_coin_swap_contract_addr`. From
  `Negotiated` on, the selected address is the one every payment, validation,
  spend and refund of that coin uses.

**R99.** *What an EVM coin does with the peer's address.* (Completes R11
check 4, R24 and R34 conditions 4 and 5.) The coin holds one primary swap
contract and optionally one fallback contract (chapter 35). For the value
the peer declared for that coin:

| Declared value | Outcome |
|---|---|
| 20 bytes equal to the primary contract | accepted; the primary is selected |
| 20 bytes equal to the fallback contract | accepted; the fallback is selected |
| any other 20 bytes | not accepted |
| a length other than 20 bytes, the empty string included | not accepted |
| no member at all (shape 1 of R59) | the fallback is selected when one is configured; otherwise not accepted |

- *Maker.* "Not accepted" is the refusal of R34 condition 4 or 5: one
  negative acknowledgement, `NegotiateFailed`, end. The maker never
  substitutes an address.
- *Taker with a fallback configured.* "Not accepted" does not end the swap.
  The taker selects its own fallback contract, whatever the maker declared,
  and sends it in its reply. The maker then applies the table: it goes on
  only when the taker's fallback equals the maker's primary or fallback
  contract. Otherwise the maker refuses and the taker ends with
  `NegotiateFailed` at R26 check 7.
- *Taker without a fallback.* "Not accepted" ends the swap at once with
  `NegotiateFailed`. The taker sends no reply and no refusal, and the maker
  ends by R34 condition 1 when its wait runs out.
- *When.* A difference is settled inside `STAGE-NEGOTIATE` on both sides,
  before the taker fee. Nothing compares contract addresses at order match,
  and no later stage refuses for this reason.
- *Other families.* A UTXO coin accepts every declared value and selects no
  address.

> **Status note (2026-12-09, KDF Spec Reader, parity round; maintainer
> decision of 2026-12-09).** Reloaded's taker does not follow the bullet
> *Taker with a fallback configured*. For an EVM or a QRC20 coin, a maker
> address it does not accept ends the swap at once with `NegotiateFailed` and
> no reply, as for a taker without a fallback; the taker never answers with its
> own fallback. So a maker whose new primary contract keeps the old one as
> fallback cannot trade with a Reloaded taker that knows only the old one. No
> funds are at risk: the swap ends before the taker fee. The maker side matches
> R99. This answers item 6 below for the EVM and QRC20 takers. For QRC20 it
> states Reloaded's own behavior only; item 4 stays open. Not built in
> Reloaded as of 0.5.2; planned for 0.6.0: see
> [the 0.6.0 parity plan](../plans/0.6.0-crd-parity-gaps.md).

> **Status note (2026-12-12, as built).** Reloaded's taker now follows the
> bullet *Taker with a fallback configured* for an EVM and a QRC20 coin, on
> both coins of the pair. A declared value the table does not accept (a
> length other than 20 bytes, or 20 bytes that are neither contract) selects
> the taker's own fallback when its coin has one, and the taker sends that
> address in its reply; the maker then applies the table, and a refusal ends
> the taker at R26 check 7. A taker without a fallback ends at once with
> `NegotiateFailed` and no reply, as before. Every other answer is kept: an
> accepted value, a missing member (row 5), and a coin without a swap
> contract, which never selects its fallback. The selected address is the one
> stored at `Negotiated` and used by every later step (R98 *Status*). The
> maker side is unchanged. A TRON coin, an EVM variant, follows the same
> rule once its swaps are switched on; while they are off, a TRON coin is
> wallet-only and no swap with it starts. This supersedes the note of
> 2026-12-09 above for the taker. Tests: T41's three cases at the taker, for
> the maker coin and the taker coin, and the table at the coin level for both
> families.

*Not established (R93–R99).*

1. No outcome was run against a reference binary.
2. Whether a given node refuses a gas estimate for an account that cannot
   pay the gas (R95 item 5, R97 item 2).
3. The error texts of `StartFailed` and `NegotiateFailed`, which are
   deliberately not recorded.
4. The contract-address rules of the QRC20, Tendermint, Sia and shielded
   families were not read for this section.
5. The second protocol version and the watcher's own checks are outside
   this section.
6. Whether this repository's code already differs from R93–R99 was not
   surveyed.

**T39.** *Reference characterization: fee descriptors (R93, R94, R96).* With
a token and its platform coin active and funded, `trade_preimage` for `sell`
with the token as `base`: `base_coin_fee.coin` and
`fee_to_send_taker_fee.coin` are the platform ticker, `taker_fee.coin` is
the token ticker, every `paid_from_trading_vol` is `false`, and `total_fees`
has one entry for each of the two tickers. A swap started from the same pair
shows the platform ticker and `false` in `taker_payment_trade_fee` and
`fee_to_send_taker_fee` of its `Started` event.

**T40.** *Reference characterization: short platform coin (R95, R97).* With
the token funded and the platform coin's balance below the gas figure, and a
node that answers the gas estimates: `trade_preimage` for `setprice` with the
token as `base` answers `NotSufficientBaseCoinBalance`, HTTP 400, whose
`coin` is the platform ticker and which carries `available`, `required` and
`locked_by_swaps`; `max_maker_vol` for the token answers the same type;
`max_taker_vol` for the token answers a non-zero `result`.

**T41.** *Reference characterization: contract addresses (R98, R99).* A
maker and a taker whose EVM coin has different primary contracts and no
fallback: the taker ends with `NegotiateFailed` without sending a reply, and
the maker ends with `NegotiateFailed` after its wait. With the taker's
fallback equal to the maker's primary contract the swap passes negotiation,
and both `Negotiated` events show the maker's primary address for that coin.
With a taker fallback the maker does not know, the taker ends with
`NegotiateFailed` after the maker's negative acknowledgement.

## 51.6G Bound Agreement of the Chain Reads a Swap Step Rests On

> **Status (Reloaded-original; maintainer decisions of 2026-11-22).** This
> section records no claim about the reference implementation. It is an
> operator's choice of trust: it governs only which chain answers a node acts
> on, and it has no compatibility effect, since no message and no transaction a
> peer validates changes. It edits no sentence of this chapter.

**R100.** *The chain reads behind a refund or a claim must agree.* Before a
swap takes a refund step, or a step that uses the swap's secret, the chain
reads that step rests on and that the node cannot prove for itself MUST agree
between two nodes of the coin's node pool. These are the counterparty's payment
state, whether a payment is claimed, refunded or not spent before a refund, and
the chain time of the refund gate. A secret read from a claim proves itself
when its hash equals the swap's secret hash (R71); it is used on one node's
answer.

1. *Agreement.* Two answers agree when each of them on its own satisfies the
   step's condition: both show the counterparty's payment in the same state;
   both show the payment as claimed, both as refunded, or both as not spent;
   both chain times are at or past the lock of the refund gate.
2. *A node the operator trusts.* An operator MAY instead name one node to trust
   through the optional activation field `swap_evidence_node`. The field holds
   one node address, which MUST also be in the coin's node list. With the field
   set, that node's answer alone is taken.
3. *Undetermined.* When the nodes disagree, or fewer than two answer (with the
   field set: when the named node does not answer; no other node and no single
   other answer is taken in its place), the read is undetermined. The step
   waits, and it MUST NOT refund or claim on an undetermined read. A claim that
   rests only on a secret proven by its hash (the last sentence of R100's head)
   needs no agreeing read, and an undetermined read does not hold it back.
4. *Admission.* A coin whose node list has fewer than two nodes and which has
   no `swap_evidence_node` does not start a swap: an order with it is refused
   at placement and at the swap start, with a reason that names
   `swap_evidence_node`.
5. *Scope.* R100 applies to every coin family.
6. *The operator's own daemon.* A coin activated in native mode reads its chain
   through the operator's own full-node daemon (native RPC); that daemon counts
   as the node the operator trusts (item 2), no `swap_evidence_node` is needed,
   and item 4 does not refuse the coin.
7. *Two nodes are two hosts.* The two nodes of R100 are two distinct hosts.
   Entries of the coin's node list that name the same host (for example its TCP
   and its SSL port) are one node. Whether two entries name the same host is
   judged by the host part of each address as written, compared without regard
   to letter case and without name resolution, so two names of one machine
   count as two nodes. Hosts run by the same operator count as two nodes, and
   no warning is given for them.
8. *No outvoting.* Each attempt of a read takes its own pair of answers. When
   the two disagree, the attempt is undetermined (item 3), and a later attempt
   needs a new pair that agrees; answers of different attempts are not
   combined, and a disagreement is not outvoted by further answers.
9. *Swaps already running.* A swap that is running when its coin stops meeting
   item 4 follows R100 as well: its reads are undetermined and wait (item 3),
   and the node logs how to fix it, by adding a second node to the coin's node
   list or by setting `swap_evidence_node`.

> *Status note (2026-11-23, Reloaded-original; maintainer decision of
> 2026-11-23).* Item 9 has a bound. A running swap whose refund reads stay
> undetermined waits at most until its refund deadline, the lock time of its
> own payment plus 3700 seconds, for the maker (R18) and for the taker (the
> deadline table of §51.5). Then it ends with its refund-failed event
> (`MakerPaymentRefundFailed` or `TakerPaymentRefundFailed`), whose text names
> the fix: add a node on a second host to the coin's node list, or set
> `swap_evidence_node`, and then run `recover_funds_of_swap`. No sentence of
> R100 is changed.

> *Status note (2026-11-23, a second one, Reloaded-original; maintainer
> decision of 2026-11-23).* The bound of the note above is refined; that note
> stays as written. A refund step of the maker or the taker whose reads stay
> undetermined waits until the later of two moments: the lock time of its own
> payment plus 3700 seconds, and 3700 seconds after the moment at which the
> refund step, in its current run, first could act. The refund step first could
> act when its refundability check first answered that the refund can be sent,
> or when a look or a refundability check of the step first gave an
> undetermined answer at or after the lock time; while that moment has not
> come, the step does not end. That moment is not stored, so a restart starts a
> new wait of 3700 seconds. A chain whose refundability check follows the
> median time past can open the refund up to about an hour after the lock time,
> and the later of the two moments keeps a full wait for it. Then the step ends
> with its refund-failed event, whose text names the kind of failure; only when
> the read is undetermined under R100 does it name the fix of the note above (a
> node on a second host, or `swap_evidence_node`, then
> `recover_funds_of_swap`). No sentence of R100 is changed.

**T42.** *Agreement of the reads (R100).* Over two scripted nodes: answers that
agree by item 1 let the refund step and the step that uses the secret go on
(including two chain times that differ but are both past the lock); answers
that differ, and a single answering node, leave the step waiting with no refund
and no claim; a secret whose hash matches is used on one node's answer, and one
whose hash does not is not used; with `swap_evidence_node` naming one of the
nodes, that node's answer alone is taken, and when it does not answer the step
waits; a `swap_evidence_node` outside the coin's node list is not accepted; a
coin with one node and no `swap_evidence_node` is refused at order placement
and at the swap start.

**T43.** *Refinements of R100 (items 6 to 9).* A coin read through the
operator's own daemon starts swaps and takes that daemon's answer alone; a node
list whose two entries name one host (TCP and SSL) counts as one node and is
refused by item 4; two hosts of one operator count as two nodes, with no
warning; after a disagreement, one further agreeing answer does not decide, and
a new agreeing pair does; a running swap whose coin loses its second node waits
and logs the two ways to fix it.

*Status note (2026-11-23, clean side; the maintainer's decisions of 2026-11-22
and 2026-11-23 and decisions within the lane). How the code applies R100.* It
changes no sentence above.

1. *Nodes.* Nodes are counted as item 7 defines them; two schemes of one host
   (for example `https` and `wss`) also name one node.
2. *The field.* `swap_evidence_node` matches a list entry with the same host;
   ports are compared only when both have one, and the default port of a scheme
   counts as written. The activation error `SwapEvidenceNodeNotInList` names the
   ticker and the node as host and port only, never a scheme, path, query or
   credential.
3. *Per family.* UTXO, BCH and QTUM over Electrum count the configured servers.
   In native mode the daemon is trusted as item 6 says; a field equal to the
   daemon's address is accepted, any other value refused. A QRC20 token takes
   its platform's policy, and the field is part of the shared QTUM client's key.
   An SLP token takes its platform's policy, but has too few nodes while its
   `bchd_urls` hold fewer than two hosts. EVM counts the nodes that passed the
   activation probe; the field may name a configured node that failed it, which
   is then a trusted node that does not answer. ZHTLC counts
   `light_wallet_d_servers`, and the field must be one of them. Sia has one node
   and starts swaps only with the field naming it. Tendermint counts its RPC
   nodes. A token of a platform takes the platform's policy.
4. *Adoption.* Each family switches to R100 through one table in the code once
   its reads ask two nodes; until then its coins keep today's reads and are not
   refused at admission. The table marks a family whose swaps are switched off
   in a release; R100 binds the families that swap. A release-gate test fails
   while a family that swaps has not switched, and a test in every build fails
   when a family's swaps are switched on while the table still marks them off. A
   release is not tagged before the gate passes.
5. *Asking two nodes.* Reads are asked as item 8 says: an attempt asks nodes of
   distinct hosts, in the order of preference the family's node list gives,
   until two have answered. Each node is read at its own tip, never at a height
   both share. Two different answers are a disagreement, also when the tips lie
   far apart. Two equal answers whose tips lie further apart than the read
   allows (a height or a time) leave the read undetermined. An answer that
   proves itself, as R100's head says of a secret, is taken alone from any node,
   also when too few nodes answered or the tips lie too far apart.
6. *Reporting.* An undetermined read is reported with its reason and what each
   node answered, each node named by host and port only. The swap step
   recognizes it by one marker in that text, wherever the text is wrapped.

*Pointer (2026-12-13, clean side).* How the spend read of an EVM coin
searches the logs of a node that is asked on its own, and what it keeps
between two reads, is stated in [chapter 17](17-swap-v2-evm-path.md), status
note of 2026-12-13 after R17.8.3a. It changes no sentence above.

*Status note (2026-11-24, clean side; Reloaded-original; maintainer decision of
2026-11-24). A coin listed with one host.* It changes no sentence above.

1. *The switch.* The top-level setting `swap_evidence_allow_single_host`, a
   boolean that is `true` when absent, relaxes item 4 for a coin with no
   `swap_evidence_node` whose node list, as configured, names exactly one host
   by item 7. That host is the node the operator trusts, exactly as if
   `swap_evidence_node` named it (item 2), and item 4 does not refuse the coin.
2. *The list as configured.* Whether a list names one host is judged by the list
   the coin was activated with, never by the hosts that answer: a coin listed
   with two or more hosts stays under items 1 to 4 while one of them does not
   answer, and a coin whose one host does not answer has a trusted node that
   does not answer (item 3).
3. *Unchanged.* A coin with `swap_evidence_node`, a coin read through the
   operator's own daemon (item 6) and a coin with an empty list are unchanged.
   With the setting `false`, item 4 applies as written.
4. *Visibility.* The activation answer of a relaxed coin carries
   `swap_evidence_single_host` with the value `true`, and the node logs one
   warning that names the coin and no node. Reads log nothing more for it.
5. *SLP tokens.* The setting covers the bchd servers of an SLP token's platform
   too: with it `true`, a platform whose `bchd_urls` name exactly one host
   trusts that host for the token's reads, and the token takes its platform's
   policy instead of having too few nodes; two or more bchd hosts stay under
   items 1 to 4. The platform's activation answer carries
   `swap_evidence_single_bchd_host` with the value `true`, and the node logs one
   warning that names the platform and no host.

*Status note (2026-11-26, clean side; Reloaded-original; maintainer decision of
2026-11-25). A readiness check before a swap starts.* It changes no sentence
above and adds no condition to R100: what R100 requires of a step is unchanged.
The check only keeps a swap from starting whose reads could not be agreed at
that moment.

1. *Ready.* A coin is ready when its reads can be agreed now: under items 1 and
   7, at least two distinct hosts of its list have answered a request within the
   last 60 seconds; with a trusted node (item 2, or a coin listed with one host
   by the status note of 2026-11-24), that node has; a coin read through the
   operator's own daemon (item 6) is ready while the daemon answers. A host not
   heard from within that time is asked once, with a 3-second limit and at most
   once a minute, and only when the hosts heard from are not enough. A family
   that has not adopted R100 is always ready.
2. *Maker.* A maker answers a taker's request only when both coins of the pair
   are ready; otherwise it sends nothing, so no message changes. While a coin is
   not ready, the maker's orders with it stay saved but are not announced, and
   they are announced again when it is ready. A new order on such a coin is
   accepted and starts paused. One log line names each change of a coin, with
   the ticker and the kind, and no host.
3. *Taker.* A taker refuses `buy` and `sell` when a coin of the pair is not
   ready, and a taker swap checks both coins again before it pays the taker fee;
   when either is not ready, the swap ends before the fee is sent.
4. *After the start.* A host that stops answering after the start is handled by
   items 3 and 9 as before.

*Status note (2026-11-27, clean side; Reloaded-original; maintainer decision of
2026-11-27). Retries of the readiness check.* It changes no sentence above and
adds no condition to R100. It replaces only the single question of item 1 of the
status note of 2026-11-26 with the following.

1. *Attempts.* A host not heard from is asked up to three times in a row, each
   attempt with a 5-second limit and about 2 seconds apart; an answer ends the
   series. A host counts as not answering only after the last attempt has
   failed, and from then on until it answers again: it is asked again a minute
   after the end of each series, and a new series does not count it as
   answering while its attempts are pending.
2. *A question still open.* A check that finds a question to a host still open
   waits for its answer, up to its limit, and does not count the host as not
   answering meanwhile.
3. *Swap start.* For a swap start (a maker answering a taker's request, a
   taker's `buy` or `sell`, the check before the taker fee) a host whose last
   attempt failed does not count as answering while further attempts are
   pending, so such a start is still declined at once.
4. *Maker's orders.* A maker's orders with a coin are paused only once a host
   the coin needs has failed every attempt; one failed attempt followed by an
   answer pauses nothing.
5. *Host lines.* The node logs one line per host that does not answer, naming
   the host as `host[:port]` only (no scheme, path or query) and the platform,
   with the number of coins affected, for example one line for an EVM node that
   serves several tokens. It logs the line when the host first fails, again when
   the set of silent hosts of the platform changes, and otherwise at most once
   an hour per host; one line marks a host that answers again. The operator's
   own daemon is named as such. The lines of each coin's pause and resume are
   unchanged.
6. *Settings.* The number of attempts, the limit of one attempt and the
   interval of the host lines are top-level settings of the node, with the
   defaults 3, 5 seconds and one hour.

*Status note (2026-11-28, clean side; Reloaded-original; maintainer decision of
2026-11-28). The answer tells when a new order starts paused.* It changes no
sentence above and adds no condition to R100. A new maker order that starts
paused under item 2 of the status note of 2026-11-26 is still accepted and
saved. The answer to `setprice`, in the legacy and the versioned form, then
carries two more members next to the order's own: `paused` with the value
`true`, and `paused_reason`, the text of each coin that is not ready
("<ticker>: swap evidence not available (<kind>)"), base first, joined by
"; ". The answers to `my_orders` and `order_status` carry `paused` with the
value `true` for an own maker order whose pair is paused at that moment, read
from the node's record without asking any host. When an order is not paused,
none of these members is present, so the answer is the same as before. The
answer to `update_maker_order` is unchanged. No member names a host. The node
also logs one warning per new order that starts paused:
"<base>/<rel>: new maker order <uuid> is saved but paused, not announced until
its coins are ready (<reason>)", with the same reason text.

*Status note (2026-12-05, clean side; Reloaded-original; maintainer decision of
2026-12-05). The taker's refusal points to the log.* It changes no sentence
above and adds no condition to R100. The refusal a taker gets under item 3 of
the status note of 2026-11-26 carries, after the coin's text
("<ticker>: swap evidence not available (<kind>)"), the words "the log names
the host that is not answering" when the kind is "fewer than two hosts
answering" or "the trusted node is not answering". These are the two kinds
whose silent host the node names in a host line (item 5 of the status note of
2026-11-27). For every other kind the refusal is as before. The refusal names
no host itself. Its `error_type`, the reason text of a paused order and the log
lines are unchanged.

*Status note (2026-12-16, clean side; Reloaded-original; maintainer decision of
2026-12-15). EVM counts the configured nodes.* It replaces, in item 3 of the
status note of 2026-11-23, the sentence that EVM counts the nodes that passed
the activation probe, and changes no other sentence above.

1. *The policy* of an EVM coin is judged by its configured node list, as item 2
   of the status note of 2026-11-24 judges a coin with one host. A coin whose
   list names two or more hosts needs two that agree, also when only one of them
   answered at activation.
2. *What that changes.* Such a coin was refused as having too few nodes until it
   was enabled again. It is now not ready while fewer than two hosts answer
   (status note of 2026-11-26), and ready when a second one does.
3. *Which nodes are asked.* A node that has not passed the check of its family,
   or is left out for another reason, is never asked by an agreed read and is no
   voice in it ([chapter 64](64-node-health.md) R64.2; chapter 35, status note
   of 2026-12-16 after T35.47). A node on hold is asked after the others, as item
   5 of the status note of 2026-11-23 lets the family's order decide.
4. *The trusted node* may have been down at activation. A read that needs it
   makes its check first and takes its answer once it has passed.

*Status note (2026-12-15, clean side; Reloaded-original; maintainer decisions
of 2026-12-14 and 2026-12-15). Room in the chain of unconfirmed transactions.*
It changes no sentence above and adds no condition to R100. Nodes derived from
Bitcoin Core refuse a transaction with too many unconfirmed ancestors in their
mempool. A UTXO coin therefore starts no swap, and sends no withdraw, when the
wallet's chain of unconfirmed transactions has no room for it.

1. *Rule.* A coin has room when A + U + N is at most L - 2. L is the coin's
   limit: 25, or the value of `unconfirmed_chain_limit` in the coin's entry of
   the coins file, where `0` means no limit and no check; a QRC20 or SLP token
   takes the value of its platform's entry, whose chain it shares. A is the number of
   unconfirmed transactions behind the outputs the send would spend: none when
   confirmed outputs cover the amount together with what running swaps still
   have to pay from the coin. U is the number of places reserved by running
   swaps of the coin. N is what this swap sends from the coin: a taker 2 (its
   fee and its payment; 1 without a fee), a maker 1, and a swap with a QRC20
   token 1 more on QTUM for each side. A withdraw counts N = 1 and reserves
   nothing, so it never takes a place a running swap holds. ZHTLC and coins
   that are not UTXO coins are not checked.
2. *Measurement.* With the operator's own daemon, A comes from the daemon's
   ancestor count of each unconfirmed output. With Electrum, it comes from the
   address's mempool list and the transactions in it. Every unconfirmed
   transaction that pays the address is on that list, so a listed transaction
   that spends an output of another listed one is this wallet's own send, and
   its parents that are not listed are confirmed. A listed transaction none of
   whose parents is listed is not known. The node's own sends that the
   server does not list yet are counted too. When A cannot be measured, only
   the node's own sends since its start count and the swap may start. Answers are kept until a
   new block or an own send. Among unconfirmed outputs, the listing offers
   those with the fewest known ancestors first.
3. *Places.* A swap reserves N places in the same step as the check, so two
   swaps judged at the same moment cannot both take the last place. The maker
   reserves when it answers a request, and gives the places back when the
   match is dropped or the swap does not start. The taker reserves right before
   its fee. A place is given back when its send is accepted, and all places
   when the swap ends. After a restart, the places of unfinished swaps are
   counted by every check and every withdraw of their coin from the start,
   before the swaps resume; the swaps are never refused. An unfinished swap
   counts all the sends of its role until it resumes, also when some of them
   were made before the restart. When its other coin is not enabled, it does
   not resume, and its places stay counted until that coin is enabled or the
   node stops. A check of a QRC20 token counts the places that unfinished
   swaps keep on QTUM, also when QTUM uses another address. A swap of version
   two reserves its places at its start without a check and gives them back at
   its end.
4. *Where.* The check runs where the readiness check of the status note of
   2026-11-26 runs. A maker declines a request without room without an
   answer. A taker's `buy` or `sell` is refused with the text "<ticker>: too
   many of this wallet's transactions are waiting for a block (<n> of
   <limit>); wait for the next block and try again", where n is A + U + N and
   limit is L - 2. A taker swap without room ends before its fee is sent. A
   withdraw without room is refused with the same text. The maker's orders are
   not paused by this check.

*Status note (2026-12-15, a second one; clean side; Reloaded-original;
maintainer decisions of 2026-12-14 and 2026-12-15). A maker's orders are paused
when none of them has room.* It adds no condition to R100. It replaces the last
sentence of item 4 of the status note above: the orders are now paused as
follows. It also adds one member to the answers that the status note of
2026-11-28 describes.

1. *Room of an order.* An own maker order has room when the check of the status
   note above would allow a swap of its minimum volume now. Nothing is
   reserved for this.
2. *Pause.* The unit is the order-book pair, which holds both directions and
   the tickers that share an order-book ticker. When at least one own order of
   the pair was judged and none has room, the pair is paused as under the
   status note of 2026-11-26: its keep-alives are not sent and its orders are
   not announced, so peers drop them. They stay saved, and nothing is
   cancelled. As long as one order has room, every order of the pair stays
   announced, and a request that its own amount leaves without room is
   declined as before.
3. *Resume.* When an order of the pair has room again, every order of the pair
   is announced again in full. A pair that is also paused for swap evidence
   stays paused until neither cause is left.
4. *When it is judged.* The orders are judged in the keep-alive loop, each coin
   once for all its orders, and only after a change: a new block, an own send,
   a change of the reserved places or of the locked amounts, or a change of the
   own orders or their minimum volumes. When the outputs cannot be listed, only
   the reserved places are counted, so a paused pair can be resumed, with the
   log line of item 7, before its room is known; the next pass judges it
   again. A judgement that takes longer than 10 seconds is dropped. An order
   that was judged before with the same minimum volume then keeps its last
   judgement until the next pass. An order without one, a new order or one
   whose minimum volume changed, does not count until it is judged, so a
   paused pair can be announced until the next pass.
5. *New orders.* `setprice` judges the new order before it answers. When its
   pair then has no order with room, the order starts paused. When another
   order of the pair has room, the new order is announced, also when it has no
   room itself. An order that is about to be replaced does not count. A taker
   order that becomes a maker order starts paused when its pair is paused, and
   is judged at the next pass.
6. *Answers.* `my_orders` and `order_status` carry `paused` with the value
   `true` and `paused_reason` for an own maker order whose pair is paused for
   either cause, and for one that has no room itself while its pair is
   announced. `paused_reason` is the not-ready text of the order's coins, the
   refusal text of item 4 of the status note above, or both, the not-ready
   text first, joined by "; ". The answer to `setprice` carries the same two
   members in the same cases. Both are absent when the order is not paused.
   They give the last judgement, and reading them sends no request.
7. *Log.* One line when a pair is paused by this check, "<base>/<rel>: no order
   has room (<refusal text>); its orders are paused", and one when it is
   resumed, "<base>/<rel>: an order has room again; its orders are resumed".
   The warning of the status note of 2026-11-28 for a new order that starts
   paused now says "not announced until the cause is gone" in place of "not
   announced until its coins are ready", since either cause can hold it back.
8. *Known limits.* A check that reserves nothing judges each coin of a swap on
   its own. When both coins use the places of one chain (QTUM and a QRC20
   token, or two QRC20 tokens), it can therefore allow one swap too many
   exactly at the limit: an order stays announced, or a `buy` or `sell` is
   accepted. The check that reserves, before the maker's answer and before the
   taker's fee, counts both coins, so the swap ends there and no fee is sent.
   A request that the maker has accepted holds its places until the match is
   connected or times out, so at the limit a pair can be paused for that time
   and until the next pass.

*Status note (2026-12-17, clean side; Reloaded-original; maintainer decision of
2026-12-17). A shielded coin's wallet scan in the readiness check.* It adds no
condition to R100 and changes no sentence above. It adds to item 1 of the
status note of 2026-11-26, for a shielded coin in Light mode only.

1. *Not ready.* Besides its servers, such a coin is not ready while its wallet
   scan has not finished its first pass, while the last pass of its wallet sync
   failed (until a pass succeeds), or while the scan is more than 3 blocks
   behind the chain tip the wallet knows. The margin of 3 blocks is fixed.
2. *Kinds.* The kinds in the coin's text are "the wallet scan has not finished
   its first pass", "the last wallet sync failed" and "the wallet scan is <n>
   blocks behind the chain tip". None of them names a host or an error text.
3. *Where.* Everything else is as under the status notes of 2026-11-26 and
   2026-11-27: a maker declines a request and pauses its orders, one log line
   names each change of the coin between ready and not ready, a taker refuses
   `buy` and `sell`, and a taker swap ends before its fee is sent. A swap that
   has sent its fee is not affected, and a maker still sends its payment.
4. *Taker's text.* For these three kinds the refusal a taker gets ends with
   "try again when the coin's wallet scan has caught up" in place of the advice
   about the coin's servers.
5. *Reads.* The check reads the scan's state from memory and never opens the
   wallet database, so a scan that holds the file does not delay it.
6. *Native mode* reads through the operator's own daemon and is unchanged.

*Status note (2026-12-17, a second one; clean side; Reloaded-original;
maintainer decision of 2026-12-17). The chain time in the readiness check.* It
adds no condition to R100 and changes no sentence above. It adds to item 1 of
the status note of 2026-11-26, for the UTXO, BCH and QTUM coins and their QRC20
and SLP tokens, and for a shielded coin in native mode, whose refund gate reads
the same value. A claim of these coins takes its lock time from the median time
past, and a refund waits for it. When that value cannot be read, a swap could be
paid for and then neither claimed nor refunded.

1. *Ready.* Besides what the notes above ask, the median time past must have
   been read from as many hosts as a refund needs: two distinct hosts, the
   trusted node, or the own daemon. It is read as the refund gate reads it, from
   a named server at its own tip, with the coin's own header reader. The values
   are not compared: the check shows only that they can be read. A server that
   answers a ping or another request does not count for that: only the read
   itself does. A QRC20 token may use every usable server here, not only those
   that serve the contract-event history, because its refund gate does the same.
2. *Cost.* A read that worked counts for 5 minutes, a failed one for one minute.
   After that the check asks only as many hosts as it needs, first those that
   answered another request recently: for two hosts, one tip request and one
   header request each. A maker's keep-alive loop does this for the coins of its
   orders; a node without orders asks only at a swap start. A token shares the
   reads of its platform.
3. *A slow or broken server.* When one of the hosts asked fails, every other
   host is asked in the same check, so one bad server pauses nothing while
   enough others can be read. Hosts whose last series failed are asked last, and
   when too few others are left, all are asked at once, so a coin that stays
   unreadable costs each check one wait for an attempt, not two. A host fails as
   under the status note of 2026-11-27: three attempts of 5 seconds, then again
   after a minute. A swap start is declined at once, and a maker's orders pause
   only after the last attempt. A coin with exactly two servers pauses when one
   of them keeps failing, as it does today when one of them does not answer at
   all.
4. *No exception for a coin whose claim takes the clock.* The lock time of a
   KMD claim comes from the clock, but its refund gate reads the median time
   past like that of every other coin.
5. *Native mode.* The own daemon is asked for the same value, which is a few
   local calls. A shielded coin in Light mode takes its chain time from its
   lightwalletd servers and is unchanged.
6. *Texts.* The kind is "the chain time cannot be read". The refusal a taker
   gets ends with "a claim or refund of this coin could not be built now; try
   again later" in place of the advice about the servers. The host lines of the
   status note of 2026-11-27 say "gives no chain time" in place of "is not
   answering" for this cause, and "gives the chain time again" at its end. None
   of them has the server's own text.
7. *Where.* Everything else is as under the status notes of 2026-11-26 and
   2026-11-27: a maker declines a request and pauses its orders, a taker
   refuses `buy` and `sell`, and a taker swap ends before its fee is sent. A
   swap that has sent its fee is not affected, and a maker still sends its
   payment.
8. *Known limits.* The check does not protect a swap that is already running
   when the chain changes its header. A swap can also still start for up to 5
   minutes after such a change, while a read counts; a shorter time would gain
   little, since a swap that started earlier is just as exposed. A host that
   failed and is then not needed is not asked again, so its "gives the chain time
   again" line can stay out.

**T76.** *The chain time in the readiness check.* Over scripted servers: a coin
whose servers answer pings but serve headers no reader takes is not ready, its
maker's orders pause, a `buy` is refused with the text of item 6, and a taker
swap ends before its fee; the coin resumes when the headers can be read. With
three servers of which one fails or never answers, the coin stays ready. Within
5 minutes no further header is asked for, and two hosts are asked after that. A
host that failed is asked again after one minute. Servers with a fresh ping
answer and unreadable headers are not ready. A coin whose hosts all failed
before is judged in one round. A shielded coin in native mode is checked too. A
trusted node and an own daemon are each judged alone. A token and its platform
share one read. A running swap sends its payment while the check fails. KMD is
checked like every other coin.

*Status note (2026-12-18, clean side; Reloaded-original; maintainer decisions
of 2026-12-18). Keep-alives on their own clock; the pause checks in their own
round.* It adds no condition to R100 and changes no sentence above. It changes
when the maker's checks of item 2 of the status note of 2026-11-26, of item 2
of the second status note of 2026-12-17 and of the chain-room pause (its item
4) run, not what they judge.

1. *Keep-alives.* The keep-alives of the own maker orders go out every 30
   seconds on their own and use the pause state the last check round set; they
   never wait for a check. A round that comes late, because the process was
   held up, goes out at once; rounds missed meanwhile are not made up, and the
   next one is due 30 seconds after the late one. A keep-alive round is never
   skipped: peers drop an order after 90 seconds without one, and a skipped
   round plus one lost message would reach that. The first keep-alive comes 30
   seconds after the start, as before; should the first check round not have
   ended by then, it goes out on the empty state. The round after a relay
   joined the relay mesh also uses the stored state.
2. *Check rounds.* A check round runs at the start and then every 30 seconds,
   counted from the start of the previous one, and never beside another: when
   a round runs longer, the next one waits for its end. If it can then start
   no more than 15 seconds after its due time it starts at once; otherwise it
   is dropped and the next one is due at the following tick. So rounds start
   at least 30 seconds apart, and a pause or a resume moves by at most one
   round.
3. *Together.* A round judges every coin of the own orders at the same time,
   and the chain-room check beside them. A coin's judgement that takes longer
   than 10 seconds is dropped, and the coin keeps its state until the next
   round; the questions to its hosts go on and count then. A coin found
   unreadable is therefore paused at the latest one round later.
4. *One step.* The results of a round and the pairs they pause are set in one
   step, in the order of the tickers, one log line per change as before. A
   new order that starts paused while a round runs stays paused after that
   round, also when the round's snapshot of the orders does not hold it yet.
5. *Precision of item 3 of the second status note of 2026-12-17.* "A swap start
   is declined at once" means: after its first failed attempt.
6. *Known limits.* An order whose coin resumes between the judgement of the new
   order and its entry among the own orders is announced only by the next
   maintenance pass. A pair paused for a new order stays paused while that
   order's coin is paused, also when the order is cancelled meanwhile; other
   orders of the same order-book pair (an alias ticker) then keep their pause
   until the coin is ready.

**T77.** *Keep-alives and check rounds.* With scripted coins whose judgement
takes a set time, relative to the limit (shorter under test): three coins
below the limit end a round in about the time of one; a coin above the limit
keeps its state and stays among the coins the chain-room check and the
re-announcement see; the log lines of a round come in ticker order whatever
order the judgements end in; a keep-alive round runs, on the stored state and
without a check, while a check round hangs; a check round longer than the
interval is not joined by a second one; the schedule rules of items 1 and 2
hold; a new order on a paused coin created while a round runs gets no
keep-alive after the round; the check loop ends when the node stops.

*Status note (2026-12-19, clean side; Reloaded-original; maintainer decisions
of 2026-12-19). Hosts that can read the swap history (EVM).* It adds no
condition to R100 and changes no sentence above. It adds to item 1 of the
status note of 2026-11-26, for EVM coins and their tokens.

1. *Ready.* Of the hosts that the notes above count, only those whose nodes
   are able for swap reads count (chapter 35, status note of 2026-12-19 after
   T35.56, item 5). A host is able when at least one of its nodes is.
   - *Two or more able hosts:* ready, as before.
   - *Listed with two or more hosts:* fewer than two able hosts means not
     ready, whatever `swap_evidence_allow_single_host` says. The coin's orders
     pause until a second able host answers. That setting keeps its meaning
     from the status note of 2026-11-24: it applies only to a coin *listed*
     with one host, which is then judged by item 2.
2. *A trusted node.* For a coin with a trusted node (`swap_evidence_node`, or
   the one host of a coin relaxed by the status note of 2026-11-24), the coin
   is not ready while that node is not able.
3. *What this gates.* Only an order's admission and a swap's start, on the
   existing paths:
   - a maker declines a request and pauses its orders;
   - a taker refuses `buy` and `sell`;
   - a taker swap ends before its fee is sent.

   A running swap is not affected. Its reads keep asking every node, a
   refused node last on the failover path, and they are never stopped or
   failed by this count.
4. *Texts.* The kinds are "fewer than two hosts can read the swap history"
   and "the trusted node cannot read the swap history". They name no node.
   Line forms and the refusal text are those of the status notes of
   2026-11-26 and 2026-11-27.
5. *Known limits.*
   - The check does not protect a swap that is already running when nodes
     stop serving logs.
   - V2 swaps are not part of this note.

*Status note (2026-12-19, clean side; Reloaded-original; maintainer decisions
of 2026-12-19). A refund sent on one host's answer.* It makes one exception to
item 3 for the refund of the node's own payment in a legacy swap. It changes
no other sentence above. A wrong answer of one host before a refund leads at
worst to a refund that the chain refuses: the chain takes no refund of a spent
output, and none before the lock time. On an EVM chain such a refund is still
mined and costs its fee.

1. *Where.* The route is used in two places:
   - a refund of the node's own payment by `recover_funds_of_swap` (§51.6D);
   - the refund step of the maker and of the taker, at the moment it would end
     with its refund-failed event because a refund read stays undetermined
     (the status notes after item 9). The step then makes one more attempt.
   A swap of version two is unchanged.
2. *Which answers.* A read of such an attempt can take a single answer. The
   coin's policy must be two hosts (items 1 and 7), or too few nodes (items 4
   and 9). Exactly one host must have answered, and no answer may contradict
   it. Then the read takes that answer, but only when the answer leads toward
   the send: the payment was sent, it is not spent, the refund gate is open.
   An answer that would end the attempt with a conclusion about the payment
   leaves the read undetermined, as before: not sent, spent, refunded, and
   the found transaction of R117. A refund gate that answers "not yet" is a
   wait, as before.
3. *Unchanged.*
   - Two answers that differ, and two equal answers whose tips lie too far
     apart. A host that shows the own payment refunded or spent, in the swap
     contract's state, in a history or in an index, answers otherwise than
     "not spent", also when its read of the spending transaction then fails.
   - A trusted node that does not answer, and the operator's own daemon.
   - A read with no answer at all.
   - Every read of a claim step.
   - Every read made to conclude that the own payment is refunded or spent,
     also where a family reads it from the swap contract's state. One is the
     read of the status note of 2026-12-19 after R118, which finds an EVM
     refund from the contract's state without its log. A host that gives
     that answer answers otherwise than "not spent".
   - Every read of the counterparty's payment, also inside a refund step.
     One is the maker's look at the taker payment before its refund
     (§51.6A). Another is a read that the counterparty's refund is
     confirmed. Another is the look of `recover_funds_of_swap` at the
     payment that a confirmed claim spends (the status note of 2026-12-20
     at the end of §51.6M). These keep two agreeing hosts. Only the reads of
     the own refund that follow them may take a single answer. A claim that
     this look sends again is a claim step.
   - The checks at the swap start, and the readiness check.
4. *No setting.* The route is fixed behavior. No parameter turns it on or off.
   The setting `swap_evidence_allow_single_host` does not change it, since
   that setting decides which host a swap trusts. A node whose setting is
   `false` uses the route as well.
5. *Families.* Every family that switched to R100 (item 4 of the status note of
   2026-11-23), TRON included (maintainer's decision of 2026-12-21). Sia reads
   through one trusted node, so the route never applies to it.
6. *The record.*
   - The entry of a refund (`RefundedMyPayment`) whose attempt took a single
     answer carries `sent_on_one_host` with the value `true`. That holds for
     an accepted refund and for one whose send failed. The member is absent
     in every other entry, also in a claim entry and in an entry without a
     transaction.
   - The node logs one warning per such attempt. It names the swap, the coin
     and how many hosts answered, and no host.
   - `my_swap_recovery_status` shows the member in `attempts`.
   - A manual refund of a TRON coin hands its signed transaction to the
     attempt before the broadcast, and then the outcome, as R114 and R115
     items 1 and 3 say for a covered path (maintainer's decision of
     2026-12-21). So the entry keeps the transaction also when the bound of
     the call ends the wait for the agreed receipt, and the task of item 10
     can confirm it. The outcome is `accepted` or `unknown`, never
     `refused`. TRON does not become a covered coin: its claim hands nothing
     over, its recorded bytes are not broadcast again, and a call with
     `use_recorded_tx` is refused when the record holds such an entry.
7. *Manual refund.* The answer of `recover_funds_of_swap` is as before: a
   refund that a server accepted is answered as `RefundedMyPayment`.
8. *The run.*
   - When the attempt of item 1 sends a refund that a server accepts, the step
     still ends with its refund-failed event (`MakerPaymentRefundFailed`,
     `TakerPaymentRefundFailed`). The text of the event says that the refund
     was sent on one host's answer and waits for a confirmation, and it names
     the transaction.
   - The record gets an entry of origin `swap` with `broadcast` `accepted`,
     the transaction and the member of item 6.
   - The swap stays recoverable. A wallet shows such a swap as failed until
     the confirmation of item 9. Then `recovered_later` shows the refund (the
     status note of 2026-12-18 at the end of §51.6M, item 7). Before that,
     `recovered_later` does not take an entry that has `sent_on_one_host`
     and no `confirmed_at`.
   - An attempt that sends nothing ends the step as before.
   - No event type is added.
9. *Concluded only under the normal rule.*
   - A refund entry gets `confirmed_at` only when its transaction is seen
     confirmed under R100: by two agreeing hosts, the trusted node or the
     operator's own daemon.
   - "Confirmed" means what it means at the end of the taker's claim stage on
     a refund (§51.6M, the first status note of 2026-12-17, item 5). On a
     UTXO-based coin: one confirmation, read under R134, also when the swap
     asks for more confirmations of its claims (the status note of
     2026-12-19 at the end of §51.6M). On the other coins: an agreed read of
     the chain state.
   - On an EVM coin, the agreed read of the status note of 2026-12-19 after
     R118 confirms the entry as well when it shows the own payment refunded,
     also without the refund's transaction: only the payment's sender can
     refund it (maintainer's decision of 2026-12-20).
   - The entry is then changed as a confirmed claim changes its entry (the
     status note of 2026-12-18 at the end of §51.6M, item 7).
10. *The follow-up.* One background task of the node:
    - Every 15 minutes it looks at each refund entry of a legacy swap that
      has `sent_on_one_host` and no `confirmed_at`. The lock time of the
      swap's own payment must be at most 30 days ago.
    - It finds these entries again at start-up from the records.
    - It needs only the coin of the refund, and waits while that coin is not
      enabled.
    - For one check it holds the guard of R104 and not the swap lock. It
      writes only the recovery record. While a check runs,
      `recover_funds_of_swap` for that swap is refused as R104 says.
    - A confirmation by item 9 sets `confirmed_at`.
    - When no host that answers knows the transaction, the task broadcasts
      the recorded bytes again. One answering host is enough for this,
      since the bytes are the same transaction. It never builds a
      transaction.
    - When an agreed read shows the refund mined and failed, the entry stays
      without `confirmed_at`. The node logs one warning that names the swap,
      the transaction and `recover_funds_of_swap`. The task leaves the entry
      alone until the node stops.
    - When an agreed read shows the payment spent by another transaction, the
      entry stays as it is. The node logs one warning that names the swap and
      `recover_funds_of_swap`, once per run of the node.
    - Anything else waits for the next round.
    - A coin that never gets a second answering host keeps its entry
      unconfirmed. A manual call can be repeated (R117 with
      `use_recorded_tx`).
11. *Known limits.*
    - A maker whose look at the taker payment stays undetermined sends no
      refund this way, also when the outage is on the other coin.
    - An attempt that gets no answer at all sends nothing. The manual call is
      the way on.
    - On an EVM chain a refund that the contract refuses, for example one
      sent before the lock time, is mined and failed and has cost one fee.
      The task does not send it again (item 10). On the other coins a
      refused refund is never mined, so the task sends its bytes again
      until a host knows it.
    - TRON is confirmed but not sent again. Its transaction expires 60 seconds
      after the head block it was built on, so its recorded bytes are of no
      use later. The task logs nothing about a TRON refund that is not mined
      while the payment is unspent. A new one needs another call of
      `recover_funds_of_swap`. That call does not look at the recorded
      refund: it signs a new one as soon as its read of the payment says "not
      refunded". The contract accepts one of the two, and the other can cost
      its fee. The task confirms the entry of the one that was mined. The
      entry of the other stays unconfirmed, with the warning of item 10 for a
      payment spent by another transaction.
    - QRC20 is confirmed but not sent again either, since this record keeps no
      rebroadcast for it.
    - A manual refund that paid the node's persistent key cannot be checked
      by the task, which reads with the swap's own key. After four rounds in
      a row that end in an error, the task writes one WARN per node run for
      that entry, then keeps waiting. The entry stays out of
      `recovered_later`.
    - The task makes no claim.
    - `recoverable` is read from the saved swap alone, so it stays `true`
      after item 9 has confirmed the refund. `recovered_later` tells the
      refund apart.
    - A swap of version two is not covered.

**T83.** *A refund sent on one host's answer.* Over scripted nodes, both by
`recover_funds_of_swap` and by the refund step at its end:
- **Single answer:** two listed hosts of which one answers, and a list too
  short for R100 with its one host, send the refund. The entry has the member
  and the warning is logged.
- **Undetermined, nothing sent:** answers that differ, a trusted node that does
  not answer, and no answer at all. Also a single answer of "spent",
  "refunded" or "not sent", and a host that shows the payment spent or
  refunded but fails to give the spending transaction, beside a host that
  answers "not spent".
- **Maker:** a maker whose look at the taker payment has a single answer sends
  nothing.
- **Unchanged:** a claim step with a single answer, and an attempt whose reads
  all agree, which has no member.
- **The run:** it ends with its refund-failed event naming the transaction, and
  the swap stays recoverable. `recovered_later` is absent until the
  confirmation.
- **The scope:** a read of another future polled on the same thread while the
  attempt waits is not relaxed.
- **The task:**
  - it sets `confirmed_at` only on an agreed confirmation, at one
    confirmation whatever the swap's count, and then `recovered_later`
    appears;
  - it warns once after four checks in a row that end in an error;
  - it confirms an EVM entry on an agreed read of the contract that shows
    the own payment refunded without its log;
  - it sends the bytes again when no host knows them;
  - it leaves a mined and failed EVM refund alone after one warning;
  - it warns once on a payment spent by another transaction;
  - of two TRON refunds of one payment it confirms the mined one only;
  - it skips an entry past 30 days, and waits for a coin that is not enabled;
  - it finds its entries again after a restart;
  - it never builds a transaction.
- **EVM:** an EVM coin whose list is too short asks its one host.
- **TRON:** a manual refund hands its transaction over before the broadcast
  request, and a claim hands nothing over. A call ended by its bound leaves an
  `unknown` entry with the transaction, and the task confirms it.

*Status note (2026-12-22, clean side; Reloaded-original; maintainer decisions
of 2026-12-22). Swaps of version two.* The refunds of the node's own payment in
a swap of version two follow the status note of 2026-12-19 above, with the
changes of chapter 52, the status note of 2026-12-22 after R34. Item 1 of the
note above no longer leaves a swap of version two unchanged, and its item 11 no
longer says that one is not covered. No other sentence above is changed.

*Status note (2026-12-23, clean side; Reloaded-original; maintainer decisions
of 2026-12-22 and 2026-12-23). One host's "not yet" of the refund gate.* It
makes precise the last sentence of item 2 of the status note of 2026-12-19
above, for the refund steps of a legacy swap and, through the status note of
2026-12-22 above, for those of a swap of version two. No other sentence above
is changed.

1. *The wait.* In the one more attempt of a refund step, a read of the refund
   gate to which exactly one host answers "not yet", while the other host
   gives no answer, is a wait. The step reads the gate again and keeps taking a
   single answer toward the send. When that answer turns to "open", the refund
   goes out on it as item 2 allows.
2. *The pauses.* They start at the step's short retry pause and double after
   each read, up to one hour. A pause is slept in short steps, as the step's
   other waits are.
3. *The end.* The wait ends 30 days after the lock time of the payment being
   refunded. The step then ends with its refund-failed event, as at the end of
   the one more attempt, and `recover_funds_of_swap` can then be called. The
   end counts from the lock time, so a restart of the node does not move it.
4. *Unchanged.* Two hosts that differ, and a gate that no host answers, end
   the one more attempt as before. `recover_funds_of_swap` makes one attempt
   and does not wait: a single "not yet" leaves its read undetermined, and its
   answer says so, as before.

Tests: over scripted nodes, for the maker and the taker step of a legacy swap,
a single "not yet" in the one more attempt is a wait, a later "open" sends the
refund on one host's answer, and past 30 days after the lock time the step
ends with its refund-failed event and sends nothing. For version two, the same
decisions are tested on the shared parts and the three refund loops.

> **Status note (2026-11-27, Reloaded-original, clean side; maintainer
> decision of 2026-11-27).** The confirmation wait of an EVM coin under
> the agreed-reads policy is agreed by two nodes for every caller. The
> confirmation waits of the legacy swap path (the maker and taker payment
> confirmations and the confirmation of a found spend) are therefore
> agreed as well, as the confirmation wait of a UTXO coin already is. The
> confirmation read is shared by the legacy and the v2 swap path. No
> sentence of R100 is changed.

*Status note (2026-12-20, clean side; Reloaded-original; maintainer decisions
of 2026-12-19). An undetermined read of the secret from a found spend.* It adds
no condition to R100 and changes no sentence above. It applies items 3 and 9 to
the read of the secret from the maker's spend of the taker payment, for every
coin family. The secret itself is proven by its hash (R71), but a coin that
reads it through its nodes, for example a TRON coin that reads it from an
agreed receipt, can get an undetermined answer before it has the secret.

1. *Taker.* When the taker has found the maker's spend of the taker payment and
   the read of the secret from that spend is undetermined, the swap does not
   end. It reads the secret again from the same spend, without searching for
   the spend again, and with no end by time: the maker holds the taker payment,
   so the maker payment is the taker's, and only the secret lets the taker
   claim it. The first pause is 10 seconds; it doubles with each round up to
   600 seconds. Once the secret is read, the swap goes on to its claim as for a
   secret read at once.
2. *A watcher's claim.* Each round also looks at the maker payment with the
   agreed look of the claim stage, from the first round on. The taker
   broadcasts its watcher data in this step, so a watcher that reads other
   nodes may claim the maker payment meanwhile. When the look finds a claim of
   the maker payment that carries the swap's secret, the taker reads the
   secret from that claim and records `TakerPaymentSpent` and then
   `MakerPaymentSpentByWatcher`; it builds and sends nothing, and the swap
   goes on to confirm that claim (R128 item 4). A claim whose read of the
   secret is undetermined, or fails, keeps the wait.
3. *A final refund of the maker.* From the lock time of the maker payment on,
   a look that finds the maker's refund of its payment, final (one
   confirmation for a UTXO claim, the agreed look itself for other coins),
   means that no claim can succeed. The swap then ends with
   `TakerPaymentWaitForSpendFailed`. Its text names the read, the coin, the
   refund's hash, that the maker payment cannot be claimed and how to fix the
   undetermined read; it names no `recover_funds_of_swap`, since nothing is
   left to recover. A look that is undetermined, a refund that is not final or
   nothing found keeps the wait. Before the lock time a refund found is not
   acted on.
4. *Stop.* The taker sleeps its pause in steps of 10 seconds and checks for a
   node stop between them. A node stop ends the wait and saves no event; the
   next start runs the step again, finds the spend and reads the secret again.
5. *Watcher.* A watcher whose read of the secret from a found spend is
   undetermined reads it again from the same spend. The first pause is the
   watcher's search interval (300 seconds by default); it doubles with each
   round up to 3600 seconds, and it is slept in steps of at most the search
   interval, with a check for a node stop between them. The wait ends 30 days
   after the lock time of the taker payment, the same look-back that the
   reopening of a finished taker swap for its claim uses. The bound covers a
   maker and a taker that are both offline for days: the maker cannot refund
   then, and a watcher's claim still helps. At the bound the watcher stops,
   with a text that names the read, the coin, the kind and the fix. A node
   stop ends the wait as well.
6. *The watcher's entry.* A node keeps one watcher per swap through an entry
   that expires 6 hours after it was written. During the wait the watcher
   renews its entry before each pause, to the later of 6 hours and twice the
   pause, so that the taker's repeated watcher data starts no second watcher
   for the same swap. A watcher that ends removes the entry only while it is
   still its own.
7. *Other errors.* A read that fails for any other reason (for example a spend
   without the swap's secret) ends the taker's step and the watcher as before.
8. *Logs.* Each kind of wait writes one warning when its state changes and
   debug lines after that, with the swap id. The coin's error text goes to the
   debug lines only; no text that is kept or shown as a warning names a node.
9. *Recovery.* A `recover_funds_of_swap` that finds the spend and whose read of
   the secret is undetermined answers an error that keeps the undetermined
   marker and the fix, and builds, signs and sends nothing.

**T85.** *An undetermined read of the secret from a found spend.* With a
scripted coin: a taker whose first read of the secret is undetermined reads it
again and claims; its pause doubles from 10 seconds and holds at 600 seconds; a
taker whose reads stay undetermined ends with `TakerPaymentWaitForSpendFailed`
once an agreed look finds a final refund of the maker, after two undetermined
looks, and its text names no node; a refund is acted on only from the maker
payment's lock time and only when final; a watcher's claim found before or
after that lock time is recorded as `TakerPaymentSpent` and
`MakerPaymentSpentByWatcher`, and nothing is sent; a watcher's claim whose
secret read is undetermined keeps the wait; a node stop during the wait saves
no event, and the next start claims; a recovery on an undetermined read builds
nothing. For the watcher: the pause doubles and holds at 3600 seconds; reads
that stay undetermined stop the watcher at its bound, never past it; the bound
is the taker lock time plus 30 days; a secret read after undetermined rounds
leads to the claim; another error ends the wait at once, and a node stop ends
it, also during a long pause; a watcher still waiting after 6 hours keeps a
second one from starting; the end of an old watcher does not remove a newer
one's entry.

> **Status note (2026-12-22, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-22).** When a coin is ready again (item 2 of the status
> note of 2026-11-26), a maker order of it is not announced again while its
> available amount is below its own minimum volume, for example while one
> match reserves all of it. An order in the order book keeps the copy it last
> announced; one that is not there is announced by the step for missing own
> orders (chapter 60 R60.4.6, second divergence note of 2026-12-22) once its
> match has connected or timed out, or canceled there when what is left is
> below its minimum. Before this, such an order was announced
> with no volume left, and the order book dropped it. No sentence above is
> changed. Tests: chapter 60 T60.7 (i), and the end of a pause that publishes
> nothing for a fully reserved order and announces an order left with exactly
> its minimum.

## 51.6H Bound Recovery Record and Recovery Status

> **Scope and provenance (2026-12-06).** Reloaded-original, clean side;
> maintainer decisions of 2026-12-06. Until this section the outcome of a
> `recover_funds_of_swap` call existed only in the answer of that call: R76
> and the status note of 2026-11-26 in §51.6D keep it out of the saved swap.
> A caller that lost the answer, or a node that was restarted, could learn
> the outcome only from the chain or the log. This section adds a local
> record of the recovery attempts and a method that reads it. It changes no
> sentence of R75 to R84 and no answer of `recover_funds_of_swap`, except
> for the second of two concurrent calls on a legacy swap (R104). Nothing of
> it is sent to a peer. The reference has no counterpart of the record, of
> the method or of the guard (§51.6I: R106, R110, R113); the shapes that
> §51.6I asks an extension to keep (R107, R110) are kept.

**R101.** *Each recovery attempt is recorded.* A call of
`recover_funds_of_swap` that finds the saved record of the swap, legacy or
version two, is one attempt. When the attempt ends, and before the call
answers, the node writes one entry to the recovery record of the swap. An
entry holds:

1. `started_at` and `ended_at`, in milliseconds since the epoch;
2. `stage`: the last recovery stage the attempt entered (chapter 39
   R39.5.5), as one of `resolve_htlc_key`, `check_payment_sent`,
   `search_spend`, `spend_other_payment`, `check_refund_gate`,
   `refund_my_payment`. The member is absent when the attempt ended before
   its first stage, and for a swap of version two;
3. `broadcast`, one of:
   - `none`: the attempt ended without entering a stage that sends
     (`spend_other_payment`, `refund_my_payment`); for a swap of version
     two, with an answer that builds no transaction (items 4 and 5 of the
     status note of 2026-11-26 in §51.6D). The attempt built and sent
     nothing;
   - `accepted`: the send returned its transaction, so a node accepted the
     broadcast;
   - `unknown`: a stage that sends was entered and the attempt ended with an
     error or at the total bound of R39.5.5; for a swap of version two, the
     send of a refund or of a claim ended with an error. A transaction may
     have reached the network;
4. `action` and `coin`, whenever `broadcast` is not `none`: the action in
   the spelling of the call's answer (`RefundedMyPayment`,
   `SpentOtherPayment`) and the ticker of the coin the transaction is on;
5. `tx_hash` and `tx_hex`: with `accepted` always; with `unknown` when the
   error kept the built transaction, and absent otherwise;
6. `error`: the text the call answered, absent when the call succeeded;
7. `repeats`: how many attempts the entry stands for (R102 item 3), at
   least 1.

An entry holds no private key. When an entry is written, or merged under
R102 item 3, the node logs one line at `info`:
"Swap <uuid>: recovery attempt recorded: broadcast <state>", followed by
", <action> on <coin>" when the entry has an action and by
", transaction <hash>" when it has a transaction.

**R102.** *The record is kept apart from the saved swap and survives a
restart.*

1. The recovery record is not an event of the swap and no part of the saved
   swap: R76 and the status note of 2026-11-26 in §51.6D stay as they are,
   and the bytes of the saved swap are not changed by an attempt.
2. There is one record per swap, in a store of the node that holds nothing
   else. In a native build it is the file `<uuid>.json` in the directory
   `SWAPS/RECOVERY/` of the node's database directory, written through a
   temporary file whose extension is not `json` and forced to stable
   storage before the call answers. In a browser build it is a database of
   its own; the swap database and its version are not changed.
3. When a new entry has no transaction and has the same `stage`,
   `broadcast` and `error` as the last entry of the record, and that entry
   has no transaction either, the node does not add it: it sets the last
   entry's `ended_at` to the new one and adds one to its `repeats`.
4. A record holds at most 50 entries. When a 51st would be added, the oldest
   entry without a transaction is removed; when every entry holds a
   transaction, the oldest entry.
5. When the record cannot be written, the node logs one error line with the
   swap's uuid and the reason, and the answer of the call is what it would
   have been (maintainer decision of 2026-12-06).
6. The node does not delete a record. A record that exists and cannot be
   read is left as it is: each further attempt for that swap answers as it
   would have, logs the error line of item 5 and writes nothing, and the
   method of R105 answers an error for that swap.

> **Status note (2026-12-17, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15 and 2026-12-17).** The taker's claim has a limit
> and an update of its own in the record, beside items 3 and 4 of R102:
> the status note of 2026-12-17 at the end of §51.6M, item 9. No sentence
> above is changed.

> **Status note (2026-12-18, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15).** An entry can hold `confirmed_at`, and a claim
> that is final changes its entry, found by its transaction: the status note
> of 2026-12-18 at the end of §51.6M, item 7. No sentence above is changed.

> **Status note (2026-12-19, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-19).** An entry can hold `sent_on_one_host`, and a
> refund entry can get `confirmed_at`: the status note of 2026-12-19 at the
> end of §51.6G, items 6, 9 and 10. No sentence above is changed.

> **Status note (2026-12-22, Reloaded-original, clean side; maintainer's
> decision of 2026-12-21).** For the refund of the own payment on a coin
> whose transactions expire, a call reads the record also without
> `use_recorded_tx`: the status note of 2026-12-22 after R117. No sentence
> above is changed.

**R103.** *An attempt runs to its end.* Once an attempt has begun it runs to
its end, within the total bound of R39.5.5, and writes its entry whether or
not the caller still waits for the answer.

**R104.** *One attempt per swap at a time.* The rule of the status note of
2026-11-26 in §51.6D, that a second call for the same swap while one is
running gets an error answer at once, holds for a legacy swap as well, with
the same text. The refused call builds nothing, is not an attempt and writes
no entry. The guard lives in memory.

**R105.** *The recovery status.* The method `my_swap_recovery_status` takes the
member `uuid` and answers from the saved swap and the recovery record only.
It asks no node, needs no coin to be activated, builds and sends nothing and
writes nothing. It exists in the versioned form and in the legacy form, like
`coins_needed_for_kick_start`. Its result holds:

1. `uuid`;
2. `role`: `maker` or `taker`; `version`: `legacy` or `v2`;
3. `finished`: whether the swap has ended;
4. `recoverable`: for a legacy swap the flag that `my_swap_status` gives,
   which is derived from the events and is no statement about the chain
   (R76); for a swap of version two, whether its saved events have one of
   the recoverable endings of the status note of 2026-11-26 in §51.6D;
5. `refund_not_before`, for a legacy swap only: the lock time of the node's
   own payment plus 3,700 seconds (R18, R31), in seconds since the epoch.
   Before that time `recover_funds_of_swap` refuses a refund by the clock;
   after it the chain can still ask for more time (chapter 39 R39.5.13).
   The member is about that call only. The run of the swap asks the coin
   when its refund can be sent, and that can be earlier: a lab run of
   2026-12-07 on a shielded coin refunded about eleven minutes after the
   lock time;
6. `recorded_by_swap`: the claim and the refund that the saved events of the
   swap hold, each with `action`, `coin`, `tx_hash`, `tx_hex` and `source`
   (`swap` for the node's own run, `watcher` for an event that names a
   watcher's transaction); an empty list when the events hold none. The
   saved events of a swap of version two hold the bytes of a transaction
   and not its hash, and the method reaches no coin that could compute it:
   for such a swap `tx_hash` is absent and `tx_hex` is given;
7. `recovery_running`: whether an attempt for this swap is running now
   (R104);
8. `attempts`: the entries of the recovery record, oldest first; an empty
   list when there is none.

A uuid without a saved swap is answered with an error. In the legacy form
the text is the one `recover_funds_of_swap` answers for it.

> **Compatibility.** The record and the method are local to the node. The
> reference neither reads the directory of R102 nor is asked anything new;
> what it does in this area is recorded in §51.6I.

> **As built (2026-12-07).** In `mm2src/mm2_main/src/lp_swap/`:
> `recovery_record.rs` holds the entry, the merge and cap rules and the two
> stores (native: `write_json_durable` to `SWAPS/RECOVERY/<uuid>.json`;
> browser: the database `swap_recovery`); `recovery_status.rs` holds the
> method; the stage tracker of `recovery_bound.rs` also keeps the last stage
> and the send that was begun, and the five legacy sends of
> `recover_funds_tracked` (maker: claim, refund; taker: two claims, refund)
> hand it the transaction a failed send kept. `recover_funds_of_swap` in
> `swap_rpc.rs` takes the guard and writes the entry. R103 needed no change:
> a native build runs the call on a task that does not end with the caller's
> connection, and a browser build handles its calls one at a time, so the
> guard of R104 never refuses there. Known limits: a failed refund send of a
> version-two swap keeps no transaction, so its entry is `unknown` without
> one; in a browser build the recovery of a version-two swap is not
> available, as before, while the status method answers for it; the `error`
> of an entry is the answered text as it is. Run on 2026-12-07:
> `cargo test -p mm2_main --lib` passed 1,539 tests; the 12 tests that start
> a node process did not run, because the node of this local build refuses
> the netid they use.

> **Status note (2026-12-14, Reloaded-original, clean side; maintainer
> decisions of 2026-12-12).** The result of `my_swap_recovery_status` gains
> one member. No sentence above is changed.
>
> 9. `failed_sends`: one item for each send-failure event of the saved swap
>    that holds the member `failed_tx` (the status note of 2026-12-14 after
>    R50A), in the order of the events. An item has `event` (the type name
>    of the event), `coin` (the ticker of the coin the transaction is of),
>    `tx_hash` and `tx_hex`, the bytes in full. The list is always present
>    and is empty when the events hold no such member. A swap of version two
>    answers an empty list.
> 10. *The bytes of a claim are answered on request (maintainer decision of
>    2026-12-14).* The request takes the optional boolean member
>    `include_claim_bytes`. When it is absent or false, an item of
>    `failed_sends` whose event is a claim (`TakerPaymentSpendFailed` in a
>    maker's record, `MakerPaymentSpendFailed` in a taker's record) has
>    `tx_hash` and an empty `tx_hex`. When it is true, the item has the
>    bytes in full. An item of a payment or of a refund has the bytes in
>    every case. Where this item differs from item 9, this item holds.
> 11. *The same member governs the claims of `attempts` and of
>    `recorded_by_swap` (maintainer decision of 2026-12-14).* A claim is an
>    entry or an item whose `action` is `SpentOtherPayment`. An entry of
>    `attempts` without an `action` that holds a transaction is answered
>    as a claim, since the record does not say what the transaction is.
>    When `include_claim_bytes` is absent or false:
>    - an entry of `attempts` that is a claim has `tx_hash` as recorded and,
>      when the recorded entry has `tx_hex`, an empty `tx_hex`;
>    - each item of that entry's `refused_before` has `tx_hash` and `error`
>      as recorded and an empty `tx_hex`;
>    - an item of `recorded_by_swap` that is a claim has an empty `tx_hex`,
>      whoever sent it. Its `tx_hash` is present or absent as before; for a
>      swap of version two it is absent, so the item then names the action,
>      the coin and the source only.
>
>    When the member is true, each of them answers as it did before this
>    item. An entry or an item of another action answers as before in both
>    cases, and an entry without a transaction has no bytes to answer. The
>    rule is of the answer alone: the record file (R101, R118) holds the
>    bytes as before, and the preview (R116) and the repeated recovery
>    (R117) read the record and not the answer. Where this item differs
>    from R101, from item 6 of R105 or from R118, this item holds for the
>    answer of this method. It changes an answer released with 0.5.2: a
>    client that read the bytes of a claim from `attempts` or from
>    `recorded_by_swap` sets the member.
>
> Items 10 and 11 state all that the member changes.
>
> The other members of the result are as before. The method reads the saved
> record itself, which holds the bytes; the copies of the record that leave
> the node through the other answers do not (§51.6I, status note of
> 2026-12-14).

## 51.6I Reference Behavior of Swap Recovery: Status Report, Repeated Recovery, Concurrent Recovery

> **Status (2026-12-06; KDF Spec Reader).** This section is a reference
> record. It was read at the rows `v2.6.0-beta` and `v3.0.0-beta` of
> chapter 02 §2.15A, and the two rows behave alike in every rule below.
> **Gate status: passed the KDF Dirty Gate on 2026-12-07, measure 0.03, no
> findings, at the reference rows `v2.6.0-beta` and `v3.0.0-beta` (chapter
> 01 R40; attestation in §51.16). The section may be relayed.**
> R106–R113 state what the reference does. They change no sentence of this
> chapter and bind no Reloaded behavior: none of what they describe is
> carried on the peer-to-peer wire. A Reloaded extension in this area must
> keep the RPC shapes of R107 and R110, because operators' tooling reads
> them. The reading was of source only. Nothing here was observed on a
> running reference node.

The section answers three questions. Its short answers are:

1. *Is there a read-only report of a swap's recovery state?* No dedicated
   method exists (R106). The closest reports are the derived members and the
   stored events that `my_swap_status` returns (R107–R109).
2. *Does a repeated recovery return the earlier result?* No. A repeat acts
   again, or answers an error once the chain shows the earlier transaction
   (R110–R112).
3. *Are two concurrent recoveries of one legacy swap stopped?* No (R113).

**R106.** *No recovery-status method.* Neither reference row has an RPC
method, on the legacy surface or on the versioned surface, that reports
the recovery state of a swap by its uuid without acting. In particular, no
method reports any of the following:

- whether a refund or a claim is possible now, or from which time;
- whether a recovery transaction was already built or broadcast;
- which coin and which transaction a recovery produced.

The one recovery method, `recover_funds_of_swap`, always acts (R110).

**R107.** *What `my_swap_status` reports read-only.* Both forms of the swap
status method read only the stored swap record. Neither looks at a chain,
so neither can say whether a refund is possible *now*.

1. *Legacy form* (`uuid` inside a `params` object). For a legacy maker or
   taker swap, `result` is the stored swap record: its `type`, `uuid`, the
   ordered `events` and its other record members, with the swap's secret
   material blanked. Four derived members are added:
   - `recoverable` (boolean). It is derived from the stored events only and
     is false while the swap is not finished. For a finished swap it is
     derived as follows.
     - *Maker swap:* false when the record holds a start failure, a
       negotiation failure, a failed validation of the taker fee, a
       confirmed spend of the taker payment, or a refund of the maker
       payment. Otherwise true.
     - *Taker swap:* false when the record holds a start failure, a
       negotiation failure, a failure to send the taker fee, a failed
       validation of the maker payment, a failed wait for the maker
       payment's confirmation, a refund of the taker payment (by the node or
       by a watcher), or a confirmed spend of the maker payment. It is also
       false when the record holds a spend of the maker payment (by the node
       or by a watcher) with no later failure to confirm that spend.
       Otherwise true.
   - `is_finished` (boolean): the last stored event is the finishing event.
   - `is_success` (boolean): present only when success can be determined.
   - `my_info` (object or null): the node's coins, amounts and start time.

   For a version-two swap, the legacy form returns the version-two record of
   item 2 as `result`, without these derived members.
2. *Versioned form* (request member `uuid`). `result` is the tagged swap
   record: `swap_type` is `MakerV1`, `TakerV1`, `MakerV2` or `TakerV2`, and
   `swap_data` holds the record.
   - *Legacy swap:* `swap_data` is the stored record as it is. It has none
     of the members `recoverable`, `is_finished`, `is_success` and `my_info`.
   - *Version-two swap:* `swap_data` carries `my_coin`, `other_coin`, `uuid`,
     `started_at`, `is_finished`, `events`, the two volumes, `premium`,
     `dex_fee`, `lock_duration`, the confirmation and notarization settings
     of both coins, and `swap_version`. It has no recoverable flag.
   - *Errors:* an unknown uuid answers an error of the not-found kind. An
     unknown stored swap kind answers an error of the unsupported-kind kind.

**R108.** *What the stored events tell.* The stored events are the only
read-only source of refund information. They record what the swap's own run
did and never what `recover_funds_of_swap` did (R110).

1. *Legacy swaps.* The events are tagged by `type` and `data`.
   - A wait for the refund time is recorded by
     `MakerPaymentWaitRefundStarted` or `TakerPaymentWaitRefundStarted`.
     Its data carries `wait_until`, an unsigned integer in seconds since the
     epoch.
   - A refund made by the run is recorded by `MakerPaymentRefunded` or
     `TakerPaymentRefunded`. A watcher's refund of the taker payment is
     recorded by `TakerPaymentRefundedByWatcher`. The data of these events is
     a transaction identifier (`tx_hex`, `tx_hash`) or null.
   - A failed refund is recorded by `MakerPaymentRefundFailed` or
     `TakerPaymentRefundFailed`, with an error text.
2. *Version-two swaps.* The events are tagged by `event_type` and
   `event_data`.
   - The refund-required events (`MakerPaymentRefundRequired`,
     `TakerPaymentRefundRequired`, `TakerFundingRefundRequired`) carry the
     payment or funding transaction and a reason.
   - The refunded events (`MakerPaymentRefunded`, `TakerPaymentRefunded`,
     `TakerFundingRefunded`) carry the original transaction, the refund
     transaction and a reason.
   - `Aborted` carries a reason.

   No version-two event carries a refund time.

**R109.** *Survival across a restart.* Everything R107 and R108 report
survives a restart, because each call reads it from the persisted swap
record. The `recoverable` flag is recomputed from the persisted events on
every call. What a recovery call did is never reported, before or after a
restart (R110).

**R110.** *The recovery keeps no record of its own.* `recover_funds_of_swap`
(legacy surface, request `params.uuid`) loads the stored record of a legacy
swap, acts, and answers. A successful answer is `result` with these members:

- `action`: `RefundedMyPayment` or `SpentOtherPayment`;
- `coin`: the coin's ticker, a string;
- `tx_hash`: a hex string;
- `tx_hex`: a hex string.

The call appends no event, writes no record and keeps no result in memory.
The answer exists only in the response to the call that made it.

**R111.** *A repeat acts again and never returns the earlier result.* No
request member and no condition makes the reference return an earlier
recovery answer. A repeated call reads the stored record and looks at the
chains again, exactly as the first call did:

1. *The earlier recovery transaction is already visible on its chain* as
   the spend or the refund of the payment concerned. The repeat answers an
   error (the legacy `error` string) saying that the payment was already
   refunded or already spent. The error names the transaction hash and, in
   most cases, the coin. No transaction is built.
2. *The earlier transaction is not yet visible to the chain search*, for
   example because it is unconfirmed and the coin's search does not find
   it. The repeat goes on as the first call did, and builds and broadcasts a
   recovery transaction again. Depending on the coin and its network, that
   second broadcast may succeed, may duplicate the first, or may be rejected
   by the chain. The answer follows from that: either the success shape of
   R110, or an error carrying the coin's broadcast failure.
3. *The guards that read the stored record* are evaluated from the record
   alone. They are: the swap must be finished; a record that already holds
   the run's own refund is refused; a record that already holds a confirmed
   claim is refused. Because a recovery writes nothing to the record, a
   refund made by an earlier *recovery* call never triggers these guards.

**R112.** *Scope of the recovery method.* `recover_funds_of_swap` covers
legacy maker and taker swaps only.

- It reads only the legacy swap store. The uuid of a version-two swap
  therefore answers the not-found error, the same as an unknown uuid.
- Both coins of the swap must be enabled. Otherwise the call answers an
  error that names the coin.
- The reference has no manual recovery method for version-two swaps. Their
  own state machines make their refunds, including after a restart.

**R113.** *No guard against concurrent recoveries.* The reference neither
serializes nor refuses two concurrent `recover_funds_of_swap` calls for the
same legacy swap.

- Each call reads the record and the chains on its own, and each may build
  and broadcast its own recovery transaction.
- There is no "in progress" answer and no error kind for "a recovery of
  this swap is already running".
- The second call gets whatever R111 item 1 or item 2 gives at the moment
  it looks at the chain.

The only exclusion is against the swap's own run. A swap that is not
finished is refused, so a recovery never overlaps the run loop of the same
swap.

> **Relation to this chapter (informative).**
>
> - R107 item 1 agrees with R76: the recoverable flag is derived from the
>   events and says nothing about the chain.
> - The status note of 2026-11-26 in §51.6D is Reloaded-original. It extends
>   `recover_funds_of_swap` to version-two swaps (the reference has no such
>   extension, R112), and it runs the recovery of one version-two swap once
>   at a time (the reference has no such guard, R113). Its statements that a
>   repeated call after a refund is refused by the chain, and that a
>   recovery records no event, agree with R110 and R111.
> - The response members of `recover_funds_of_swap` in chapter 43's
>   legacy-surface table agree with R110.
> - Any of the following would be a Reloaded-original extension with no
>   reference counterpart: a read-only recovery-status method, a repeat that
>   returns an earlier answer, or a concurrency guard for legacy swaps.

> **Upstream divergence (informative).** For a legacy swap, the two forms
> of `my_swap_status` disagree. Only the legacy form adds `recoverable`,
> `is_finished`, `is_success` and `my_info`, and only the legacy form blanks
> secret material (R107). This is the reference's own design and goes beyond
> any public specification.

> **Code-quality finding (informative; trigger: apparent with little extra
> effort, two paths read side by side).** For a legacy swap, the versioned
> form of `my_swap_status` returns the stored record without the redaction
> the legacy form applies. The response therefore carries the swap's secret
> and, when present, its temporary per-swap messaging key pair. Proposed
> remedy for Reloaded:
>
> - apply the same redaction on every surface that returns a legacy swap
>   record (status, recent swaps, active swaps);
> - test that no response of any surface carries those values.
>
> Whether Reloaded already does this was not checked in this pass.

*Status note (2026-12-07, clean side; Reloaded-original; maintainer decisions
of 2026-12-07). Reloaded returns a legacy swap record redacted wherever it
leaves the node.* It changes no sentence above. It answers the last sentence
of the finding: since PR #584 Reloaded applies the remedy the finding proposes,
and three rules that follow from it.

1. *The answers.* The RPC answers that return a legacy saved-swap record
   return a copy of it in which exactly the fields of R50A item 3 are altered,
   together with Reloaded's two per-swap HTLC private-key fields (the as-built
   note of 2026-10-28 under R50A). The answers are `my_swap_status`,
   `my_recent_swaps`, and `active_swaps` when `include_status` is set, each in
   the legacy request form and in the versioned form, where the record is the
   content of the `MakerV1` and `TakerV1` variants. An altered field keeps its
   place and its type, as in the published report: a fixed-width field holds
   its all-zero value and an emptied key field holds no value. The shapes of
   R107 are kept. The derived members of the legacy form (`recoverable`,
   `my_info`) are unchanged; neither is computed from an altered field. The
   error texts of the events are not changed in these answers, so the last
   sentence of the status note of 2026-11-28 under R50A still holds for the
   names of nodes. The answers for version-two swaps
   ([chapter 52](52-swap-v2-state-machine.md)) are built from named columns
   that hold neither the swap's secret nor a peer-to-peer key, and are
   unchanged.
2. *The swap-status stream.* The start event of a legacy swap that the node
   sends to the subscribers of its swap-status event stream is a copy with
   the same fields altered: the streamer alters every message it takes from
   its queue before it serializes it, so no sender can pass it by. Every
   other event, and the form of the stream message, is unchanged. The set of
   fields is written once per role and used for the record and for the
   stream.
3. *The saved record is not changed.* In both cases the copy is redacted
   after it is loaded or made. The node's own saved record is not changed,
   and the swap machines, the resumption of a swap after a restart and funds
   recovery read the saved record.
4. *A redacted copy is not imported.* A record copied from one of these
   answers, or from a published report, is not a complete saved record.
   `import_swaps` does not store such a record: its uuid is listed in
   `skipped` with a fixed text, nothing is written, and the other records of
   the call are imported as before. A redacted copy is recognized by the
   all-zero public key of the other side in its start event (`taker` in a
   maker's record, `maker` in a taker's record): a record that a swap wrote
   holds there the key that signed the other side's order-matching message.
   The maker's secret is not used for the rule, because a record made by
   `recreate_swap_data` holds an all-zero secret and is meant to be
   imported. A record without events, or whose first event is not the start
   event, is treated as before.
5. *An error text.* The error that a swap raises when it finds a saved
   record of the other role under its uuid names the uuid and the two roles
   only, not the record.

No configuration switch selects the earlier behavior of items 1, 2 and 4.

*Relation to the reference.* In the legacy form of `my_swap_status` the
reference blanks the swap's secret material (R107 item 1); Reloaded's set is
that of R50A item 3 with its own two fields. In the versioned form the
reference returns the stored record of a legacy swap as it is (R107 item 2):
there Reloaded differs on purpose, as a documented Reloaded-original
divergence. This chapter records no reference behavior for `my_recent_swaps`,
for `active_swaps`, for the event stream or for an import of a redacted copy;
items 1, 2 and 4 are Reloaded's own rules for them.

Tests: `swap_status_answer_tests.rs` (item 1) and `redacted_copy_tests.rs`
(items 2 and 4) in `mm2src/mm2_main/src/lp_swap/`.

*Status note (2027-01-02, clean side), to item 2 of the note of 2026-12-07.*
Under [chapter 10](10-sse-streaming.md) §10.19A R59 the swap-status stream
message of a legacy swap changes form: its `event` becomes the saved-event
object `{"timestamp", "event"}`, and the bare event sent so far becomes the
inner `event`. The sentence of item 2 that the form of the stream message is
unchanged describes the form before that change. The redaction of item 2
applies to the inner event.

*Status note (2026-12-12, clean side; Reloaded-original; maintainer decisions
of 2026-12-12). The answers and the stream show the amounts of a swap at the
decimals of their coins.* It changes no sentence above. It adds to items 1
and 2 of the note of 2026-12-07, and it narrows two of their sentences, as
said in items 1 and 5 below.

A swap amount is an exact fraction. Written as a decimal, a fraction that
does not end was shown with about one hundred decimal places. Since this
change an amount is shown with the decimal places its coin has.

1. *The answers of item 1 above.* In the copy that those answers return, the
   amounts are cut to the decimals of their coins as well: the top-level
   `maker_amount` and `taker_amount`; in the start event `maker_amount`,
   `taker_amount` and the `amount` of each fee descriptor
   (`maker_payment_trade_fee` and `taker_payment_spend_trade_fee` in a maker's
   record; `fee_to_send_taker_fee`, `taker_payment_trade_fee` and
   `maker_payment_spend_trade_fee` in a taker's record), each fee in the coin
   it names. The sentence "exactly the fields of R50A item 3 are altered"
   therefore holds for the secret material; the amounts keep their place and
   their type and name the same amount with fewer digits. The members
   `my_info.my_amount` and `my_info.other_amount` of the legacy form are
   computed from the cut copy and follow it.
2. *The direction.* An amount is cut toward zero. The conversion to the
   coin's smallest unit cuts toward zero as well for the UTXO family (and
   for the families that use its conversion: Tendermint, the shielded coins,
   SLP) and for the EVM family, which the tests compare with the cut, and by
   reading for Sia; for these the shown amount is the one the swap sends. A
   value that is exact at the coin's decimals is shown as it is.
3. *The decimals.* They are those of the active coin; for a coin that is not
   active, those of the coins configuration; for a coin that is in neither,
   24 places.
4. *The swap-status stream.* The start event of item 2 above is sent with the
   same amounts cut. The event that the swap saves and applies is not cut.
5. *Version-two swaps.* In the versioned answers for a version-two swap the
   `decimal` member of `maker_volume`, `taker_volume`, `premium` and
   `dex_fee` is cut in the same way; the `rational` and `fraction` members
   beside it are exact. The last sentence of item 1 above ("are unchanged")
   holds for everything else in those answers.
6. *What is not cut.* The node's own saved record (item 3 above), the copy
   in the peer-to-peer swap-status message and in the statistics, the answer
   of `recreate_swap_data`, and the record that the node's own market maker
   reads. `import_swaps` takes a record as before.
7. *The error texts of the events.* The answers still do not change them. A
   swap that fails its balance check at the start now saves a text whose
   figures are at the coin's decimals: what is available or locked is cut
   toward zero, what is required is rounded up, so that a balance that meets
   the shown figure is enough. A record saved before this change keeps its
   text.

No configuration switch selects the earlier form.

*Relation to the reference.* This chapter records no number of decimal
places for the reference's answers, and no rule above says that a decimal is
exact; items 1 to 7 are Reloaded's own rules.

Tests: `amount_display_tests.rs` and the `display_tests` of
`check_balance.rs` in `mm2src/mm2_main/src/lp_swap/`; the cut itself in
`mm2src/mm2_number/src/lib.rs` and, against the conversions to the smallest
unit, in `mm2src/coins/amount_display_tests.rs`.

*Status note (2026-12-14, clean side; Reloaded-original; maintainer decisions
of 2026-12-12). The answers and the stream give the id of the transaction of
a failed send and not its bytes.* It changes no sentence above. It adds to
items 1, 2 and 4 of the note of 2026-12-07, for the member `failed_tx` of
the six send-failure events (the status note of 2026-12-14 after R50A).

1. *The answers of item 1.* In the copy that those answers return, the
   member `failed_tx` of each of the six events keeps `tx_hash`, and its
   `tx_hex` is empty. The member keeps its place and its type. Every other
   member of the event is unchanged. A node writes the member in those six
   events only; a record that was imported can hold the key in another
   failure event, and the copy holds no bytes there either.
2. *The swap-status stream.* The stream's copy of a failure event is altered
   in the same way. So far the stream altered the start event only; it now
   alters the start event and the failure events. The failure events are
   written once per role and used for the record and for the stream.
3. *The saved record is not changed*, as item 3 of that note states; the
   event that the swap holds and applies has the bytes.
4. *Import.* The rule of item 4 is unchanged: a redacted copy is recognized
   by its start event and is not imported. A complete record with the member
   is imported and read back with it.
5. *The bytes.* `my_swap_recovery_status` answers them (the status note of
   2026-12-14 after R105). It is an answer about one swap of the node's own.

No configuration switch selects another form. This chapter records no such
member for the reference; items 1 to 5 are Reloaded's own rules.

*Status note (2026-12-16, clean side; Reloaded-original; maintainer's decision
of 2026-12-15). `import_swaps` does not replace the record of a running swap.*
It changes no sentence above and adds to item 4 of the note of 2026-12-07.

1. *The rule.* A record whose swap runs in this node, legacy or version two,
   is not stored: its uuid is listed in `skipped` with a fixed text, the saved
   record and the swap index are not written, and the other records of the
   call are imported as before. When the node cannot read its list of running
   swaps, the record is listed in `skipped` with that error. The check follows
   the one for a redacted copy. Both request forms answer the same.
2. *Why.* A running swap saves its events in its record. An import in between
   replaced that record.
3. *Two limits.* The check and the save are not one step: the record of a swap
   that starts in between can still be replaced. An unfinished swap that waits
   for its coins or for its swap lock after a start is not in the list of
   running swaps, so its record can still be replaced.

No configuration switch selects the earlier behavior. This chapter records no
reference behavior for such an import. Test:
`import_swaps_does_not_replace_the_record_of_a_running_swap_on_both_surfaces`
in `mm2src/mm2_main/src/rpc/lp_commands/swap_rpc_tests.rs`.

## 51.6J Bound Record Before a Broadcast, Recovery Preview, and Repeated Recovery

> **Scope and provenance (2026-12-07).** Reloaded-original, clean side;
> maintainer decisions of 2026-12-06. §51.6H writes the entry of a recovery
> attempt when the attempt ends. This section adds four things, for legacy
> swaps only: an entry that is written before a broadcast and that tells
> what the coin's server answered, for the two send paths of R114; a look at
> the chain that sends nothing (R116); a repeated recovery that answers a
> recorded transaction instead of building another one, when the caller asks
> for it (R117); and an entry for a claim or a refund that the swap's own
> run could not send (R118). A caller that sets none of the new request
> members gets every answer of `recover_funds_of_swap` and of
> `my_swap_recovery_status` as §51.6H leaves it; only an entry of the
> record gains values and members (R115, R118). Nothing of it is sent to a
> peer. The shapes that §51.6I asks an extension to keep (R107, R110) are
> kept: the new members are optional members of a request, and the answer
> of `recover_funds_of_swap` gains and loses no member. Swaps of version
> two, and the send paths of the coin families that R114 does not name, are
> not covered; for them §51.6H holds as it is.

**R114.** *The covered send paths report each built transaction and the
outcome of its broadcast.* Two send paths are covered:

- the HTLC spend of a shielded coin (chapter 39), which sends the claim
  and the refund of a legacy swap on such a coin;
- the legacy HTLC spend of the common UTXO path, which sends through the
  fee retry of chapter 38 R38.6.6o.

A coin is *covered* when its legacy claim and refund are sent by one of the
two. While a recovery attempt of a legacy swap (R101) is in a stage that
sends, a covered path:

1. hands the attempt each transaction it has built and signed, before it
   asks a server to broadcast that transaction;
2. hands the attempt the outcome of each broadcast, as one of:
   - *accepted*: a server took the transaction;
   - *refused*: the answer that ended the broadcast was a server's refusal
     of the transaction; the text of the refusal is kept. Only two answers
     count as such: the refusal a light-wallet server gives in its answer
     to the broadcast, and an Electrum error answer with code 1, the code
     a Fulcrum server gives a transaction that its daemon refused;
   - *unknown*: any other end: no answer, an answer that cannot be read, a
     connection error, a time limit, an Electrum error answer with another
     code, and every failed broadcast through a coin daemon's own RPC,
     whose answer does not tell a refusal from another failure.

Handing over changes nothing in what a path builds, in the order of its
calls to a server, in its result or in its error (text and kept
transaction). Outside a recovery attempt the two paths behave as before.

**R115.** *The entry of an attempt is written before the broadcast.*

1. When a covered path hands the attempt a built transaction, the node
   writes the entry of the attempt at once, before the broadcast is asked
   for: `broadcast` is `sending`, with `action`, `coin`, `tx_hash`,
   `tx_hex`, `stage` and `started_at`; `ended_at` is the time of this
   write. The write is forced to stable storage as R102 item 2 says.
2. When that write fails, the node logs the error line of R102 item 5 and
   broadcasts the transaction all the same (maintainer decision of
   2026-12-06).
3. When the attempt ends, its entry of R101 takes the place of the entry of
   item 1, so that one entry per attempt remains. Its `broadcast` is
   `accepted`, `unknown`, or the new value `refused`: the broadcast was
   refused as R114 item 2 says, and `error` holds the answered text.
   `refused` is no statement that the transaction is not on the chain: a
   server also refuses a transaction that it already has.
4. When a covered path builds a second transaction in the same attempt,
   the first one moves into the member `refused_before` of the entry: a
   list whose items hold `tx_hash`, `tx_hex` and `error`, the text of the
   outcome of its broadcast. Today the only such case is the fee retry of
   R38.6.6o, which builds again after a server refused the first
   transaction for its fee. The entry then carries the second transaction
   and is written again as item 1 says, before the second broadcast. The
   member is absent when no transaction was replaced.
5. An entry that still reads `sending` while no attempt runs
   (`recovery_running` false) was left by a node that stopped, or that
   could not write, before the end of the attempt. The node does not change
   such an entry afterwards. A reader treats it as `unknown`.
6. The line of R101 is logged for each write of this rule, with the state
   of the entry as written.
7. For a send path that is not covered, R101 holds unchanged: one entry at
   the end of the attempt, `accepted` or `unknown`.

> **Status note (2026-12-21, Reloaded-original, clean side; maintainer's
> decision of 2026-12-21).** The refund of a TRON coin is not a covered path,
> yet it writes the entry of item 1 before its broadcast: the status note of
> 2026-12-19 at the end of §51.6G, item 6. No sentence above is changed.

The values of `broadcast` are now `none`, `sending`, `accepted`, `refused`,
`unknown` and `found` (R117).

**R116.** *The recovery preview.* The method `my_swap_recovery_status`
takes the optional boolean member `include_recovery_preview` (maintainer
decision of 2026-12-07 on the names of this section). When it is absent or
false, R105 holds without change. When it is true and the swap is a legacy
swap, the node runs the recovery of the swap as `recover_funds_of_swap`
would run it at this moment, up to the point where that call would hand a
claim or a refund to the coin to be built and sent, and stops there. The
result of R105 gains the member `recovery_preview`:

1. `outcome`: `would_send` when the recovery reached that point, with
   `action` and `coin` in the spelling of R101 item 4; `would_refuse` when
   the recovery ended before it, with `error`, the error text that
   `recover_funds_of_swap` would have answered. The member `error` is
   present only with `would_refuse`;
2. the preview builds no transaction, sends nothing, writes no entry and
   changes no file. What its reads change in the memory of the node's
   clients (connections, the standing of a server, the progress of a
   search) is what the same reads of a recovery change;
3. the preview needs what the recovery needs: both coins activated, and
   servers that answer. A coin that is not activated, a read that fails,
   and the total bound of R39.5.5 each give `would_refuse` with the text of
   that case;
4. the preview counts as a running attempt for R104: while it runs,
   `recovery_running` is true and a `recover_funds_of_swap` call for the
   swap is refused with the text of R104. When an attempt or another
   preview of the swap is running, the preview is not run and the member
   is `would_refuse` with the text of R104;
5. the member tells what the node read at the moment of the preview. A
   later `recover_funds_of_swap` call reads the chain again and can answer
   otherwise;
6. the node logs at `info`, at the start of a preview that runs,
   "Swap <uuid>: recovery preview started; nothing is sent", and at the end
   "Swap <uuid>: recovery preview: would send <action> on <coin>" or
   "Swap <uuid>: recovery preview: would refuse: <error>". The stage lines
   of R39.5.5 appear as in a recovery.

For a swap of version two a request with `include_recovery_preview` true is
answered with an error whose text is "The recovery preview is not available
for a swap of version two"; no part of the result is given.

> **Status note (2026-12-17, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15 and 2026-12-17).** For a legacy taker swap that
> is still claiming, the preview makes no look at the chain: the second
> status note of 2026-12-17 at the end of §51.6M, item 6.

**R117.** *A repeated recovery can answer the recorded transaction.* The
method `recover_funds_of_swap` takes the optional boolean member
`use_recorded_tx` (maintainer decision of 2026-12-06: a member of the
request, no switch). When it is absent or false, the call acts as before.
When it is true and the swap is a legacy swap, the attempt runs the
recovery as without the member, with these differences:

1. *Recorded transactions.* They are the transactions of the entries of
   the swap's record, whatever the `origin` of an entry (R118).
   Transactions of a `refused_before` list are not among them. When the
   record holds none, the member changes nothing.
2. *A coin that is not covered, a record that cannot be read.* When a
   recorded transaction is on a coin that is not covered (R114), the call
   is refused before its first stage with the text "use_recorded_tx is not
   available for <coin>; call again without it". Nothing is read from a
   chain, built or sent, and the entry of the attempt is `none`. When the
   record of the swap exists and cannot be read (R102 item 6), the call is
   refused in the same way with the text "use_recorded_tx is not
   available: the recovery record of this swap cannot be read; call again
   without it".
3. *The spend the recovery finds.* Where the recovery finds that the
   payment it looks at was spent or refunded, and the transaction it found
   has the id of a recorded transaction, the call answers the `action`,
   `coin`, `tx_hash` and `tx_hex` of that entry, in the shape of a
   successful recovery, where without the member it answers an error
   text. This includes the maker's own claim of the taker payment that the
   recovery finds, with a confirmation, before a refund (R75 to R78); a
   claim found there without a confirmation is answered as without the
   member. The entry of the attempt holds the same four with `broadcast`
   `found`. Nothing is built or sent. A transaction that is not recorded is
   answered as without the member.
4. *The send.* Where the recovery would hand a claim or a refund to the
   coin to be built and sent, and the record holds a transaction of the
   same action on the same coin whose entry is not `refused`, the node
   broadcasts the bytes of the newest such transaction again and builds
   nothing. It writes the entry of the attempt first, as R115 item 1 says.
   Then:
   - the server takes it: the call answers that transaction in the shape
     of a successful recovery, and the entry is `accepted`;
   - the server refuses it (R114 item 2): for a coin read through a
     light-wallet server the node asks that server for the transaction by
     its id; when the server has it, the call answers as in item 3 and the
     entry is `found`. In every other case the attempt goes on as without
     the member: the coin builds and sends, and the entry of the attempt
     is the one that send gives, with the refused transaction in its
     `refused_before` list;
   - any other end: the call answers an error with the text "The recorded
     transaction <hash> on <coin> was broadcast again and the outcome is
     not known: <reason>", and the entry is `unknown` with that
     transaction. No other transaction is built. A later call looks at the
     chain again.
5. The second broadcast is a stage of the attempt, inside the total bound
   of R39.5.5 and under the guard of R104. Its name in `stage` is
   `send_recorded_again`, and it is a stage that sends. When the coin
   cannot read the bytes of a recorded transaction it would answer or
   broadcast, the call answers an error with the text "The recorded
   transaction <hash> on <coin> cannot be read: <reason>" before that
   stage is entered; nothing is sent, and the entry of the attempt is
   `none`.
6. The node logs at `info`: "Swap <uuid>: the spend found is the recorded
   transaction <hash> on <coin>; answering it", "Swap <uuid>: broadcasting
   the recorded transaction <hash> on <coin> again", and "Swap <uuid>: the
   recorded transaction <hash> on <coin> was refused on the second
   broadcast: <text>; going on with the recovery".

For a swap of version two a call with `use_recorded_tx` true is refused
with the text "use_recorded_tx is not available for a swap of version two;
call again without it", and the entry of the attempt is `none`.

Whether the search of item 3 sees a transaction that is not mined is the
behavior of the coin's server. Where it does not, item 4 applies while the
transaction waits, and what a server does with bytes it already has is its
behavior as well. In the lab run for this section a light-wallet server and
an Electrum server each took the same bytes a second time, and the entry
was `accepted`. Where a server refuses them and the second case of item 4
does not end as `found`, the send that follows builds a second transaction
on the same payment output. Only one of the two can be mined, and both pay
the same owner. With a coin daemon's own RPC a failed second broadcast is
always the last case of item 4; a caller that keeps getting that error
calls again without the member.

> **Status note (2026-12-22, Reloaded-original, clean side; maintainer's
> decision of 2026-12-21).** A recorded refund on a coin whose transactions
> expire (today the TRON family).
>
> 1. R117 says that without `use_recorded_tx` a call acts as before. For the
>    refund of the own payment on such a coin the call also reads the
>    record, with or without the member. Where it would hand the refund to
>    the coin, and the record holds a refund of the own payment on that coin
>    that can still be mined, whatever the `origin` and the `broadcast` of
>    its entry, it signs nothing and answers "Too early to refund again,
>    wait until <unix seconds>: the refund <hash> on <coin> that was signed
>    earlier can still be mined; nothing was signed". The time is absolute
>    and rounded up to the second, so that repeated calls add to one entry
>    (R102 item 3). The entry is `none`.
> 2. The wait ends at the expiration of the recorded refund plus 90
>    seconds: a grace of 30 seconds and the lag of 60 seconds of the
>    solidified state. It is never longer than 180 seconds; a refund whose
>    time left is longer comes from a local clock that was set back, does
>    not hold the call back, and does not cancel the wait of another
>    recorded refund.
> 3. The wait comes after the looks of the attempt: a payment found
>    refunded is answered as before.
> 4. A record that cannot be read (R102 item 6) does not stop the refund;
>    the node logs one line that the earlier refunds could not be read.
> 5. The recovery preview (R116) answers `would_refuse` with the same text.
> 6. Claims, `use_recorded_tx` and every other coin are unchanged.
> 7. The sentences on a new TRON refund in the status note of 2026-12-19 at
>    the end of §51.6G, item 11, from "A new one needs another call" to "the
>    other can cost its fee", are replaced by items 1 and 2.
>
> Test row T88.

**R118.** *The swap's own run records a claim or a refund it could not
send.* Every entry of the record has the member `origin`: `recovery` for an
entry of an attempt (R101), `swap` for an entry of this rule. An entry
stored without the member reads as `recovery`. In the run of a legacy swap,
when the maker's claim, the maker's refund, the taker's claim or the
taker's refund ends its step with the failure event of that step
(`TakerPaymentSpendFailed`, `MakerPaymentRefundFailed`,
`MakerPaymentSpendFailed`, `TakerPaymentRefundFailed`) and the error of the
send kept the built transaction, the node adds one entry with `origin`
`swap`, `broadcast` `unknown`, the `action`, the `coin`, `tx_hash`,
`tx_hex`, the text of the failure event as `error`, the stage that names
the send (`spend_other_payment` or `refund_my_payment`), and the time of
the write as `started_at` and as `ended_at`. A refund that is sent again
after a refusal for its lock time adds no entry for the refused sends, and
a step that ends without the failure event adds none. The events of the
swap, the saved swap and the course of the run are not changed. When the
write fails, the node logs the error line of R102 item 5 and the run goes
on as it would have. The run writes no entry before a broadcast: a run that
was interrupted is resumed and looks at the chain itself (R19, R32, R82).
Writes to the record of one swap do not overlap, whoever makes them.

> **Compatibility.** Local to the node, as §51.6H. A request without the
> new members is answered as before. The reference accepts neither member
> and has no counterpart of either (§51.6I: R106, R111).

> **As built (2026-12-07).** `mm2src/coins/broadcast_watch.rs` holds the
> hand-over: a watcher that is in scope only while the future of a recovery
> attempt is polled, so that the two send paths call it without a new
> argument and outside an attempt the calls do nothing. The paths are the
> broadcast step of the legacy HTLC spend in
> `utxo/utxo_common/utxo_common_swap.rs` and the HTLC spend in
> `z_coin/z_htlc.rs`. The covered coins are the standard UTXO coin, the
> Qtum coin, the BCH coin and, in a native build, the shielded coin; a
> coin tells so through `legacy_htlc_spend_is_covered` of its swap
> operations, and broadcasts recorded bytes through
> `rebroadcast_recorded_spend`. In `mm2src/mm2_main/src/lp_swap/`:
> `recovery_record.rs` writes the `sending` entry, the entry of the run
> (R118) and takes one lock per swap around each write;
> `recovery_bound.rs` holds what was handed over and the two places a
> recovery asks before it acts (`answer_found`, `before_send`), which the
> maker's and the taker's `recover_funds_tracked` call where they find a
> spend (maker: five places, taker: three) and before each of their five
> sends (maker: two, taker: three); `swap_rpc.rs` reads `use_recorded_tx`
> and runs the recovery preview; `recovery_status.rs` reads
> `include_recovery_preview`.
> Known limits:
> - the hand-over of the shielded HTLC spend has no unit test, because the
>   path needs a shielded coin with its prover; the light-wallet send and
>   the second broadcast under it are tested over a scripted server, and
>   the path itself is a row of the lab plan;
> - when the second broadcast of R117 item 4 is refused and the send that
>   follows fails before the coin hands over a transaction, the entry of
>   the attempt is `refused` with the recorded transaction, and its `error`
>   is the text the call answers; the refusal text is in the log line of
>   R117 item 6;
> - the stage of an entry `found` is the stage the recovery was in when it
>   found the spend, or `send_recorded_again` when the server had the
>   transaction after a refused second broadcast;
> - the end line of R116 item 6 is also logged for a preview that was not
>   run because an attempt was running;
> - when the total bound of R39.5.5 ends an attempt while the write of
>   R115 item 1 is still under way, that write can land after the entry of
>   the end of the attempt, and the record then keeps `sending` for that
>   attempt, which R115 item 5 reads as `unknown`;
> - the repeated recovery takes a recorded transaction by its action and
>   its coin. A swap has one payment per side, so a record holds no
>   transaction of the same action and coin for another payment;
> - a record with the values `sending`, `refused` or `found` is not read by
>   a build that has §51.6H without this section. No such build is
>   released: both are first released together.
>
> Run on 2026-12-07: `cargo test -p coins --lib` passed 3,751 tests;
> `cargo test -p mm2_main --lib` passed 1,580 tests, and the same 12 tests
> that start a node process failed as before this section.

> **Status note (2026-12-09, Reloaded-original, clean side; maintainer
> decisions LKC and LKD of 2026-12-09).** §51.6L adds two things to this
> section and to §51.6H:
>
> - a claim that the run sends again (R130) or sends after a resume (R137),
>   and whose send fails with a kept transaction, adds an entry as R118
>   states for a failed claim, although no failure event is written (R130
>   item 6, R137 item 2);
> - for a taker swap, R105 item 4, `recorded_by_swap` (R105 item 6) and the
>   preview of R116 answer as R135 states, and for a maker swap the preview
>   and `recorded_by_swap` answer as R139 states.
>
> No sentence of R101 to R118 is changed.

> **Status note (2026-12-14, Reloaded-original, clean side; maintainer
> order of 2026-12-12).** *EVM coins and ERC20 tokens are covered.* The
> send of a transaction that an EVM coin or an ERC20 token signs (chapter
> 35 R35.1.12) becomes the third covered send path of R114. It sends the
> claim and the refund of a legacy swap on such a coin. No sentence of R114
> to R118 is changed; for the two paths R114 names, every rule holds as it
> is.
>
> 1. *The hand-over (R114).* While a recovery attempt of a legacy swap is
>    in a stage that sends, the path hands the attempt the signed
>    transaction after it is signed and before a node is asked to broadcast
>    it, and then the outcome of the broadcast as one of:
>    - *accepted*: a node took the transaction;
>    - *refused*: no node took it, and every asked node answered an error
>      that refuses the transaction (the kind "every asked node refused the
>      transaction" of R35.1.12 step 2); the error text of the send is
>      kept;
>    - *unknown*: every other end of the broadcast, among them a node that
>      gave no answer about the transaction, and a node that answered that
>      it already has the transaction while no node took it.
>
>    A send that ends before a transaction is signed hands over nothing.
>    Outside a recovery attempt the path behaves as before: its result, its
>    error with the kept transaction, the nonce it records and the look
>    after an accepted send are not changed.
> 2. *The entry before the broadcast (R115).* It is written as R115 item 1
>    says, between the signing and the broadcast, while the send holds its
>    nonce lock, so another send of an EVM coin of the node waits for that
>    write. One send signs one transaction, so the member `refused_before`
>    is written for such a coin by item 4 only.
> 3. *The repeated recovery (R117).* An EVM coin and an ERC20 token are
>    covered coins for R117 item 2, and items 1, 3, 5 and 6 hold as stated.
> 4. *The second broadcast (R117 item 4) on such a coin.* The bytes of the
>    recorded transaction go to every node of the coin; nothing is signed.
>    - A node takes it, or a node answers that it already has it: the call
>      answers that transaction in the shape of a successful recovery, and
>      the entry is `accepted`. The nonce of the transaction is recorded as
>      the nonce of an accepted broadcast (R35.1.12A item 1). No look after
>      the send is started for a second broadcast.
>    - Every node refuses it: the node reads the state of the recorded
>      transaction as §51.6M R141 reads a kept transaction. *Held* (a node
>      returns it, or it is mined and succeeded): the call answers as R117
>      item 3 and the entry is `found`. *Mined and failed*, *gone* or *not
>      taken*: the attempt goes on as without the member, the coin signs
>      and sends, and the entry of the attempt is the one that send gives,
>      with the refused transaction in its `refused_before` list. A read
>      that cannot decide: the call answers the error of the last case of
>      R117 item 4, and the entry is `unknown` with that transaction.
>    - Any other end of the broadcast: the last case of R117 item 4, as
>      stated there.
>    - Recorded bytes that are not a transaction signed by the coin's own
>      address: nothing is sent, and the call answers the last case of R117
>      item 4.
>
>    The text that a second broadcast gives for a refusal or for an unknown
>    outcome is one of a fixed set and holds no text of a node.
> 5. *Not covered.* A TRON coin and its tokens are not covered by this
>    note; for them R101 holds unchanged and `use_recorded_tx` is refused
>    as R117 item 2 says. An entry of R118 is written for every coin
>    family as before.
> 6. *What a peer or a client sees.* Nothing that is sent to a peer
>    changes. A client sees, for a swap on such a coin, entries with
>    `sending`, `refused` and `found`, and a call with `use_recorded_tx`
>    that is no longer refused for the coin.
>
> Known limits: a recorded transaction that a node takes on the second
> broadcast is answered as `accepted` whatever its fee and its nonce are; a
> transaction whose fee is below what the chain asks now, or whose nonce
> is above the next one, can wait unmined, and a later call without the
> member signs a new transaction. The error text kept with a refused send
> of item 1 is the text of the send's error and can hold what a node
> answered, as the `error` of an entry does since R101. The reference has
> no counterpart (§51.6I: R110, R111).
>
> *Addition of 2026-12-14 (the look for a second broadcast).* It stands in
> place of the last sentence of the first case of item 4. A second
> broadcast of item 4 starts the look for a kept transaction that a node
> holds (chapter 35, status note of 2026-12-14 after R35.1.12 about that
> look, items 1 to 4), once per transaction:
>
> - when a node takes the recorded transaction, or answers that it already
>   has it;
> - when every node refuses it and the read shows that a node returns it
>   and it is not mined.
>
> A read that shows it mined and succeeded starts no look, and neither does
> any other end of the second broadcast. The answer of the call and the
> entry are as item 4 states, and the call does not wait for the look.
> Limits of the look: a coin whose nodes are all of one host has none, and
> a look ends when the node stops.
>
> *Addition of 2026-12-16 (the look at the nonce; maintainer's decisions of
> 2026-12-15).* Before the second broadcast of item 4 the coin looks at the
> nonce of the recorded transaction (chapter 35, the status note of
> 2026-12-16 after R35.1.12), and it can answer without a broadcast:
>
> - *Nonce taken*, another transaction of the address has the nonce: the
>   node reads the recorded transaction as after a refusal by every node,
>   with the same answers. So a transaction that no node holds is followed
>   by a new claim or refund, and it is in the `refused_before` list.
> - *Not made*, or a nonce that is taken while that read does not decide:
>   nothing is signed and nothing is sent. The call answers an error with
>   the text "The recorded transaction <hash> on <coin> was not broadcast
>   again, and its outcome is not known: <reason>", and the entry is
>   `unknown` with that transaction.
>
> The third line of R117 item 6 also stands for a transaction that was not
> broadcast, so in its place the node logs, for every coin: "Swap <uuid>:
> the recorded transaction <hash> on <coin> cannot be used: <text>; going
> on with the recovery".

> **Status note (2026-12-17, Reloaded-original, clean side).** *The
> taker's refund whose look does not decide.* After a refund send that
> failed, the taker looks at the chain once more (R31a item 3). When that
> look stays undetermined until its cap, the step ends with
> `TakerPaymentRefundFailed`, and R118 holds for this end too: when the
> error of the send kept the transaction, the entry is written, with the
> text of that event as its `error`. The event holds no transaction, as
> before. A look that finds a spend or a refund writes no entry. Until
> this note the step ended here without the entry, and a recovery then
> signed a new refund. Test row T73.

> **Status note (2026-12-17, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15 and 2026-12-17).** R118 for the taker's claim:
> an entry is written for a failed try of the claim also when no failure
> event follows, and a try that kept the same transaction updates the
> entry there is: item 9 of the status note of 2026-12-17 at the end of
> §51.6M. The maker's claim and both refunds keep R118 as written and
> as the note above extends it.

> **Status note (2026-12-19, Reloaded-original, clean side; maintainer
> decisions of 2026-12-19).** *An EVM refund that the contract shows
> without a log.* The swap contract of an EVM coin can show a node's own
> V1 payment as refunded while no node returns the `SenderRefunded` log of
> that refund. For example, the refund is older than any node keeps logs.
> Until now the read of R100 was then undetermined. The taker waited until
> its cap and ended with `TakerPaymentRefundFailed`. The maker sent its
> refund again; the contract refused it, and the step ended with
> `MakerPaymentRefundFailed`. No existing sentence is changed.
>
> 1. *When the contract decides.* A refund step of an EVM coin or token
>    ends as refunded when an agreed read of R100 finds both of these for
>    the swap's own payment:
>    - The contract's payment state is refunded (3).
>    - The stored payment hash of the contract equals the hash that this
>      node computes from the swap's own values: the receiver, the sender
>      (this node's address), the secret hash, the token address (zero for
>      the coin itself) and the amount. The contract computes it in the
>      same way.
>
>    Only the payment's sender can refund it, so the two together show a
>    refund of this node's own payment. The state and the hash are read
>    at a confirmed block: the coin's required confirmations below each
>    node's tip, at least one block, never at the tip.
> 2. *An agreed read.* This read is one of the agreed reads of R100: two
>    hosts, the trusted node or the own daemon as R100 states. It is not
>    one of the reads that one host may answer alone. The one-host
>    refund route of the plan `docs/plans/forced-single-host-evidence.md`
>    does not apply to it either. A wrong answer of that route only sends
>    a refund that the chain refuses. A wrong answer of this read would
>    send no refund at all. A node that finds
>    the `SenderRefunded` log agrees with a node that finds only the
>    state and the hash; the transaction of the log is then used.
> 3. *The event.* The step ends with the refund event it ends with today
>    (`TakerPaymentRefunded`, `MakerPaymentRefunded`). When no agreeing
>    node returned the log, the event carries the empty transaction
>    identifier of R14: empty transaction bytes and an empty hash. No new
>    event is added.
> 4. *The maker.* Before it sends its refund, the maker runs the read of
>    item 1 once. If the read concludes, the maker sends nothing.
>    - A refund that the coin's own check before the send refuses,
>      because a node shows the payment no longer in the sent state, only
>      starts that read once more. It never concludes on its own.
>    - Any other refusal, such as a node's failed fee estimate, leaves the
>      step as it is today, apart from the one read before the send.
>    - A read that does not conclude leaves the step as it is today.
> 5. *Readers of the refund's transaction.* No reader acts on an empty
>    identifier:
>    - no step waits for confirmations of the swap's own refund, so no
>      wait ever takes the empty identifier;
>    - `recover_funds_of_swap` and the repeated recovery of R117, which
>      answer as for a refunded swap and never look up, sign or broadcast
>      a refund for it;
>    - `my_swap_status`, `my_recent_swaps` and the other status answers,
>      which show the event with an empty `tx_hex` and `tx_hash`, as R14
>      does for the fee;
>    - the look at the taker payment of the claim stages and of the check
>      of finished swaps (the second status note of 2026-12-18 at the end
>      of §51.6M), which counts this answer as a refund in the chain, the
>      same as a refund with a transaction. The refund step it leads to
>      then ends as item 3 states.
> 6. *Proof first.* A test against the swap contract that the test suite
>    deploys shows the two things item 1 rests on: a refund by any
>    address other than the payment's sender is refused, and the stored
>    hash equals this node's computation. The computation follows that
>    contract. On 2026-12-19, reads of `payments(id)` on the swap contract
>    that the coins file names for BNB returned this computation for
>    eight public payments, two of the coin itself and six of tokens.
> 7. *Known limits.*
>    - A swap contract that computes its stored hash in another way never
>      matches. Its refunds stay with today's undetermined read.
>    - V2 swaps are not part of this note.
>    - A client that needs the refund's transaction hash does not get it
>      in this case.
>
> Test row T81.

## 51.6K Bound Lock Duration of a Coin Pair and Its Slow-Coin Factors

> **Status (2026-12-08; KDF Spec Reader; decision LJV).** This section
> states the rule behind the *lock duration* of R10, R11, R22, R24 and
> R25. It was read at the rows `v2.4.0-beta`, `v2.6.0-beta` and
> `v3.0.0-beta` of chapter 02 §2.15A. The three rows behave alike in
> every rule below. R126 also rests on the rows `v1.0.0-beta` to
> `v2.3.0-beta`, on `mm2-af57160` and on `PR #1548 (merged 2022-11-18)`,
> which were read for one fact only: which ticker the rule takes. It also
> rests on the baseline anchor. **Gate status: passed the KDF Dirty Gate on
> 2026-12-08, measure 0.03, no findings (chapter 01 R40; record in §51.16).
> The section may be relayed.** It changes no
> earlier sentence of this chapter. The reading was of source only.
> Nothing here was observed on a running reference node.

The *lock duration* is one number of seconds for the coin pair of a
swap. Both sides compute it when the swap starts. The taker payment
locks for one lock duration (R22). The maker payment locks for the lock
duration times the maker-locktime multiplier of the taker coin, rounded
up (R10). The section answers three questions:

1. *How is the lock duration of a pair made?* A base value, times at
   most one factor (R119–R123).
2. *Which name of each coin does the rule look at?* The coin's orderbook
   ticker, as the node's own coin configuration sets it (R124).
3. *How does each side check the other?* Each side computes the value on
   its own, and each checks the other's declared locktime for exact
   equality (R125).

**R119.** *Base value.* The base value is 7800 seconds (two hours and
ten minutes). A release build of the reference has this value fixed. It
cannot be changed by configuration or by an RPC call.

> *Informative.* A test build of the reference instead reads the base
> value from the startup configuration key `payment_locktime`. When the
> key is missing, it uses 900 seconds. A release build ignores the key.
> No peer on the public mesh runs such a build on purpose. This chapter
> binds the release value.

**R120.** *Two forms of the rule, and which one applies.* The rule has
two forms: the *plain form* (R121) and the *settings form* (R122). Each
side picks the form from the order-matching message it received from the
other side ([chapter 59](59-legacy-ordermatch-negotiation.md)):

- The maker looks at the taker's request.
- The taker looks at the maker's reservation.

If that message carries the confirmation and notarization settings, the
side uses the settings form. If not, it uses the plain form. At every
reference row read here, a request or reservation that arrives over the
network always carries the settings, because the network form of both
messages has them as a required member. Between two reference nodes the
settings form is therefore the one that applies. The plain form is
reached only when the settings are absent.

**R121.** *Plain form.* The lock duration is:

1. ten times the base value, if the maker coin or the taker coin is
   `BTC` (by the name of R124);
2. otherwise, four times the base value, if the maker coin or the taker
   coin is `BCH`, `BTG` or `SBTC`;
3. otherwise, the base value.

The plain form looks at no notarization setting and at no Lightning
coin.

**R122.** *Settings form.* The lock duration is:

1. twelve times the base value, if the name of the taker coin (R124)
   contains the text `-lightning`. This case comes first and is checked
   only on the taker coin. A Lightning maker coin does not trigger it;
2. otherwise, four times the base value, if any of these holds:
   - the maker coin or the taker coin is `BTC`;
   - the maker coin or the taker coin is `BCH`, `BTG` or `SBTC`;
   - either of the two settings sets the side holds asks for
     notarization of either coin. These are its own settings and its
     view of the other side's settings, so four flags in all;
3. otherwise, the base value.

In both forms at most one factor applies. Factors are never multiplied
together. A pair of `BTC` and a notarized coin gets four times the base
value, not sixteen.

**R123.** *The complete list of conditions that add a factor, and how the
list is defined.*

| Condition | Plain form | Settings form | How it is defined |
| --- | --- | --- | --- |
| Either coin is `BTC` | × 10 | × 4 | Fixed ticker, exact and case-sensitive match on the name of R124 |
| Either coin is `BCH`, `BTG` or `SBTC` | × 4 | × 4 | Fixed list of three tickers, exact and case-sensitive match on the name of R124 |
| The taker coin's name contains `-lightning` | none | × 12 (checked first) | Text search in the name of R124; the taker coin only |
| A notarization flag is set for either coin in either side's settings | none | × 4 | The swap's confirmation and notarization settings (below) |
| Anything else | × 1 | × 1 | |

Nothing else adds a factor. In particular:

- the block time of a coin does not;
- its protocol type, UTXO or other, does not;
- no coin-configuration field marks a coin as slow. The only
  configuration value the rule reads is the orderbook ticker of R124.

The list is written into the software. A coin that is not named in it
gets no factor, however slow its blocks are, unless notarization applies.
`LTC` is not in the list. Neither is any `LTC` variant.

The notarization flags come from the per-order settings: the `base_nota`
and `rel_nota` parameters of the order RPC methods (chapter 43). When an
order does not set them, a coin's flag defaults to the coin's own
requirement. That requirement is the `requires_notarization` activation
parameter, or, when that is absent, the coin-configuration field of the
same name. Its default is false. The two sides then settle the flags as
chapter 59 R59.4.3 describes. A coin without notarization support, such
as `BTC` or `LTC`, normally has every flag false.

**R124.** *The name each side gives the rule.* For each coin, each side
gives the rule the coin's *orderbook ticker*, never its own ticker:

- The orderbook ticker is the value of the coin-configuration field
  `orderbook_ticker` in that node's own coin configuration.
- When the field is absent, the orderbook ticker is the coin's own
  ticker.
- The tickers carried in the counterpart's messages are not used for the
  rule. Each side maps its own coins through its own configuration.

The maker gives the rule its order's base and rel coins. The taker
gives it the maker coin and the taker coin of its own order, so both
sides pass the same coin in the same role.

A variant ticker counts as its orderbook ticker. In the public coin
configuration:

- `BTC-segwit` has orderbook ticker `BTC`, so it counts as `BTC`. With
  the settings form, a pair with `BTC-segwit` on either side gets four
  times the base value.
- `LTC-segwit` has orderbook ticker `LTC`, so it gets no factor.

If two nodes' coin configurations differ in this field for a coin of the
pair, the two nodes compute different lock durations. The swap then
fails at negotiation (R125).

**R125.** *Each side computes its value on its own, and checks the other
for exact equality.* No message carries the lock duration. Each side
computes it once, when the swap starts, from its own inputs (R120–R124).
It stores the value with the swap's start parameters and does not
compute it again (R10). Each side then checks the other side's declared
payment locktime in the negotiation step:

- *Taker side.* The taker receives the maker's negotiation message first
  (R23). After the 60-second start-time check, the taker requires the
  maker's declared payment locktime to equal the maker's declared start
  time plus its own lock duration times the taker coin's maker-locktime
  multiplier, rounded up. The multiplier is 2 for every coin except a
  Lightning taker coin, for which it is 1.5. This is the "twice the lock
  duration" of R24. Any difference fails the swap with `NegotiateFailed`
  (R24). The taker sends no refusal (R33). The maker's wait for the reply
  then ends at the receive budget (R11 check 1, R46).
- *Maker side.* If the taker accepted, the maker requires the taker's
  declared payment locktime to equal the taker's declared start time plus
  its own lock duration, with no multiplier (R11 check 3). Any difference
  ends the swap with `NegotiateFailed` and the refusal signal (R34).

Both checks use exact equality, with no tolerance. The only tolerance in
negotiation is the 60 seconds of R11 check 2 and R12. It bounds the
difference between the two start times only, and it does not apply to
the locktime. Both sides compare the other side's locktime with the other
side's own declared start time, so clock skew cannot cause a mismatch
here. Only a different lock duration, or a different multiplier, can.

The same lock duration is used before the swap starts, in the
protocol-support check of the matching step (chapter 59 R59.4.5). In
that check the maker scales it by the multiplier and the taker does not.
The payment-validation steps later compare each payment's time lock
with the locktime fixed in negotiation, not with a new computation.

**R126.** *Stability across reference states.* At the rows
`v2.4.0-beta`, `v2.6.0-beta` and `v3.0.0-beta`, these are all the same:

- the base value;
- both forms and their factors;
- the fixed ticker list;
- the Lightning case;
- the notarization condition;
- what selects the form;
- the orderbook-ticker input;
- the maker-locktime multipliers;
- both exact-equality checks.

The orderbook-ticker input of R124 is present at every tabled release
from `v1.0.0-beta` on. It first appears at `PR #1548 (merged
2022-11-18)`. At the baseline anchor the rule took each coin's own
ticker. The anchor also had no Lightning case. A reference node of any
tabled release therefore gives `BTC-segwit` the `BTC` factor.

> *Worked case (informative).* A taker with `BTC-segwit` as taker coin
> swaps with a `v2.4.0-beta` maker whose maker coin is `LTC-segwit`. The
> maker uses the settings form (R120) and maps `BTC-segwit` to `BTC`
> (R124), so its lock duration is 4 × 7800 = 31200 seconds. It declares a
> maker payment locktime of its start time plus 2 × 31200 = 62400
> seconds. A taker that maps `BTC-segwit` to itself gets no factor. It
> computes 7800 seconds and expects start plus 15600 seconds. The
> taker's check of R125 fails. This is a rule difference, not clock skew:
> the check compares the maker's locktime with the maker's own declared
> start time.

**R127.** *Bound for Reloaded.* Reloaded MUST compute the lock duration
of a legacy swap exactly as R119–R125 state, at both the maker's and the
taker's swap start:

- it MUST give the rule each coin's orderbook ticker, as R124 defines
  it;
- it MUST keep the fixed ticker list, the factors, the precedence of the
  Lightning case and the selection of the form unchanged, on netid `8762`
  and on netid `6133` (R69);
- it MUST keep both checks of R125 as exact equality.

The same value MUST feed the protocol-support check of chapter 59
R59.4.5.

> **Code-quality finding (informative).** At the time of this pass,
> Reloaded's legacy swap start, on both the maker side and the taker side,
> gives the lock-duration rule each coin's *own* ticker. That is the
> baseline anchor's input, not the orderbook ticker. Reloaded's copy of
> the rule otherwise matches R119–R121 and the non-Lightning part of
> R122. So for a coin whose own ticker differs from an orderbook ticker in
> the list, Reloaded computes a shorter lock duration than every reference
> release since `v1.0.0-beta`. `BTC-segwit` is the case in the public coin
> configuration. Every swap of such a coin against a reference peer fails
> at negotiation:
>
> - as taker, by R125's taker check;
> - as maker, by the reference taker's check of Reloaded's declared
>   locktime.
>
> This is the field failure of decision LJV. *Proposed fix:* at both swap
> starts, pass the orderbook tickers that the order already holds,
> instead of the coins' own tickers. Leave the rule itself unchanged.
> Then add a test that a `BTC-segwit` and `LTC-segwit` pair gets four
> times the base value under the settings form and ten times under the
> plain form.
>
> Two smaller gaps sit beside it, and both concern only a Lightning taker
> coin. Reloaded's copy of the settings form has no Lightning case
> (R122 item 1). Reloaded's legacy machines also scale the maker leg by a
> fixed 2 rather than by the taker coin's multiplier (R10, R125). Neither
> matters for a pair of on-chain coins. *(Trigger: a contradiction
> between the reference's input and Reloaded's, apparent while reading
> both side by side; the dispatch also asked for this comparison.)*

> **As built (2026-12-08, clean side; PR #586).** The fix proposed in the
> finding above is made. In
> `mm2src/mm2_main/src/lp_ordermatch/ordermatch_trading.rs` the maker's and
> the taker's legacy swap start give the rule the two names that
> `maker_lock_duration_tickers` and `taker_lock_duration_tickers` answer:
> the orderbook tickers the order holds, the maker coin first. For a taker
> order the action of the order says which of its base and rel is the maker
> coin. An order that holds no orderbook ticker for a coin names the coin
> by its own ticker (R124). The rule itself (`lp_atomic_locktime` in
> `lp_swap.rs`) is not changed, and the checks of R125 are not changed.
>
> - These two starts are the only places that compute a lock duration from
>   coin names. The matching step of Reloaded starts the legacy machines
>   only; a version-two machine reads its lock duration from its stored
>   data.
> - An order holds the orderbook tickers it was created with. A change of
>   the coin configuration during the life of an order does not change the
>   names that order gives the rule.
> - The tests call the two functions, not the two swap starts: a test
>   that reaches the lock duration inside a swap start needs a running
>   swap. The starts themselves are covered by the lab rows of the pull
>   request.
> - The protocol-support check of chapter 59 R59.4.5 takes no lock duration
>   in Reloaded (chapter 59 D1), so the last sentence of R127 has nothing
>   to feed yet.
> - The two gaps for a Lightning taker coin that the finding names (the
>   case of R122 item 1, and the multiplier of the maker leg) are not
>   closed here: D9.
> - A build before this change and a build with it compute different lock
>   durations for a pair with a coin whose orderbook ticker is in the list
>   of R123 while its own ticker is not. The two fail each other's check
>   of R125 before a payment is made. In the public coin configuration
>   `BTC-segwit` is the only such coin.
>
> Tests: T51.

## 51.6L Bound Confirmation of a Node's Own Claim, Claim Resend, and Recovery After an Unconfirmed Claim

> **Scope and provenance (2026-12-09).** Reloaded-original, clean side,
> written by the KDF Spec Reader on the maintainer's decisions LKC (the
> change belongs in 0.5.2-beta.1) and LKD (the behavior follows Reloaded's
> own version-two wait, not the reference) of 2026-12-09, and on the
> maintainer's answers LKI to LKR of 2026-12-10. R128 to R139 are
> Reloaded's own requirements. They do six things:
>
> - they give the legacy taker the stage `STAGE-CONFIRM-MAKER-PAYMENT-SPEND`
>   that R20, R31 and R32 name, without the reference's move from a failed
>   confirmation into the refund chain;
> - they let both roles send again, with a higher gas limit, a claim that
>   was mined and failed;
> - they let both roles broadcast again the same bytes of a claim on a
>   UTXO-based coin that is not confirmed;
> - they let a taker that resumes after a failed claim send claim again
>   instead of refunding;
> - they let the taker's manual recovery act on a claim that is recorded
>   but not confirmed;
> - they let the maker's manual recovery send again a claim that was mined
>   and failed, while the taker payment is unspent.
>
> The model is the own-claim wait of the version-two machines (chapter 52,
> the status notes of 2026-11-23 and 2026-11-26 after R19 and R33). No
> message and no transaction a peer validates changes, no event type is
> added, and the persisted log shape of chapter 44 is kept. A claim sent
> again is logged only and is not recorded as an event (R130 item 5). What
> the reference does is recorded in the divergence note at the end of this
> section.

**R128.** *The taker confirms its own claim (Reloaded-own).* After the taker
records its claim of the maker payment (`MakerPaymentSpent`, R31, also when
the refund chain of R31a found the maker's spend), it MUST go to
`STAGE-CONFIRM-MAKER-PAYMENT-SPEND`, not to `STAGE-FINISH`. A swap resumed
with `MakerPaymentSpent` or `MakerPaymentSpentByWatcher` as its last event
resumes there, as R32 states. The stage reads, on the maker coin, the
confirmation of its *current claim*. When the stage is entered, the current
claim is the latest claim the record holds: the transaction of the last
`MakerPaymentSpent` or `MakerPaymentSpentByWatcher` event. A resend (R130)
or an adopted spend (R130 item 2) replaces it in memory for the rest of the
run.

1. *Count.* The confirmation count is the one the swap applies to the maker
   payment (the maker-coin confirmation setting of the swap's `Started`
   parameters). No notarization is required.
2. *One read.* A read is the coin's confirmation wait, given the stage
   deadline of R129 as its limit and polling every 15 seconds.
3. *Three answers.* The stage tells three answers apart:
   - *confirmed*;
   - *mined and failed*: the transaction is in a block and the chain reports
     that it failed. The coin tells it by the one marker it gives for that
     case in the error of its confirmation read (chapter 52, the status note
     of 2026-11-26 after R19);
   - *not confirmed*: every other end of a read, including a timeout, a
     failed node call and a read that is undetermined under R100.
4. *A watcher's claim.* When the current claim is a watcher's
   (`MakerPaymentSpentByWatcher`, found only in a record that a reference
   build wrote, because Reloaded runs no legacy watcher), the stage waits
   for it in the same way. When it is mined and failed, the taker sends its
   own claim (R130), and that claim counts as a resend.

> *Status note (2026-12-20, Reloaded-original, clean side; maintainer
> decisions of 2026-12-19).* The parenthesis of item 4 no longer holds
> alone: a Reloaded taker records `MakerPaymentSpentByWatcher` too, after
> `TakerPaymentSpent`, when its read of the secret from the maker's spend
> was undetermined and its look found a claim of the maker payment that
> carries the secret (§51.6G, the status note of 2026-12-20 under R100,
> item 2). The stage handles it as item 4 says. No sentence of R128 is
> changed.

**R129.** *Until when the taker keeps trying (Reloaded-own).* The stage
deadline is the later of two moments:

- the maker payment locktime (R10) plus 3700 seconds;
- 3700 seconds after the moment the stage was entered in its current run.

That moment is not stored, so a resumed swap starts a new wait of at least
3700 seconds, as the version-two wait and the second note under R100 item 9
do. The stage stands in this relation to the swap's other times:

| Time | Value (R10, R22) | Effect on the stage |
|---|---|---|
| taker payment locktime | start + lock duration | None. The record holds `TakerPaymentSpent`, so the maker has spent the taker payment, and no refund is due (R132). |
| taker refund deadline | taker payment locktime + 3700 s | None. It is the reference's cut-off for this wait (divergence note), not Reloaded's. |
| maker payment locktime | start + lock duration × the maker-locktime multiplier | From here on the maker can refund its payment. Reads and resends go on: a claim mined before the refund still wins, and the coin's claim send refuses a payment that can no longer be claimed. |
| stage deadline | the later of (maker payment locktime + 3700 s) and (stage entry + 3700 s) | The stage ends (R131). |

The maker payment locktime is never earlier than the taker payment
locktime (R10, R22), so the stage deadline is never earlier than the taker
refund deadline: the stage never ends before the reference's wait would
have.

Between two reads that end without *confirmed*, the stage waits 15 seconds.
The first read of a wait that ends without *confirmed* gives one warning.
The warning names the maker coin's ticker and the hash of the claim. As R80
requires, it carries no server address, URL, host or response text. The
error text of a read goes to the debug log only.

> **Status note (2026-12-17, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15 and 2026-12-17).** The taker's two claim stages
> have no deadline any more: the status note of 2026-12-17 at the end of
> §51.6M, items 1 and 7. Where R129, R130, R131, R134 item 4 or R137 name
> the taker's stage deadline, or three attempts of the taker as an end of
> its stage, that note holds. The maker's stage (R133) is unchanged.

**R130.** *A claim that was mined and failed is sent again (Reloaded-own;
both roles).* This rule applies to the taker's stage of R128 and to the
maker's `STAGE-CONFIRM-SPEND` (R133).

1. *When.* A resend happens only on the answer *mined and failed* (R128
   item 3) for the current claim, and only before the stage deadline. The
   answer *not confirmed* never leads to a resend: it is read again, and on
   a UTXO-based coin R138 applies.
2. *A look first.* Before each resend the stage searches the counterparty's
   payment for a spend or a refund. It uses the coin's spend search, agreed
   under R100 (R134), with a bound of 120 seconds. The answers:
   - a spend by a claim that carries the swap's secret is found: the stage
     adopts that transaction as its current claim, sends nothing, and reads
     its confirmation. This finds a resend that a restart has forgotten
     (item 5). An adoption is not an attempt;
   - a refund of the payment is found: nothing is sent, and the stage ends
     at once (R131 item 2 for the taker, R133 item 2 for the maker);
   - nothing is found: the resend goes ahead;
   - the search fails, runs past its bound or is undetermined: nothing is
     sent this time, and the stage reads the current claim again after 15
     seconds. This is not an attempt either.
3. *What.* The resend is the claim the claim step builds: the spend of the
   counterparty's payment with the swap's secret, the swap's own HTLC key
   and the swap contract address the swap selected (R98). It is built and
   broadcast anew, with the gas limit of item 10 and the coin's fee rules
   otherwise unchanged. The deadline that guards the first claim does not
   apply to a resend; for the maker that is four fifths of the lock
   duration (R19). The reason: once a claim was mined, its input, the
   secret included, is public on the chain.
4. *Bound, per run.* A run of the stage makes at most three resend
   attempts. The count starts at zero when the stage is entered and lives
   in memory. Every attempt adds one, whether its send succeeds or fails,
   so a restart starts a new count. One read is followed by at most one
   attempt, and the next read starts 15 seconds after the attempt.
5. *Not recorded (decision LKJ).* A resend writes no event. The stage keeps
   the resent claim in memory as its current claim and reads it from then
   on. The log line of item 8 is its only trace in the node, besides the
   entry of item 6 for a failed send. A restart therefore enters the stage
   again with the latest claim of the record, which is the claim that was
   mined and failed. The first read answers *mined and failed* again. The
   look of item 2 then decides:
   - a forgotten resend that was mined and spent the payment is adopted;
   - a payment refunded meanwhile ends the stage;
   - a payment still unspent gets a resend under the new run's count.

   A forgotten resend that is still waiting to be mined is not seen by the
   look on an EVM coin, where only a mined claim changes the payment's
   state. The new resend then competes with it: only one of the two can
   succeed, and the other fails and costs its fee. The record keeps one
   claim event per claim the claim step sent, so R32, R19 and chapter 44
   R44.8A.6 to R44.8A.8 hold without exception.
6. *A failed send.* A resend whose send ends with an error writes no event.
   When the error kept the built transaction, the node adds a recovery-record
   entry with `origin` `swap`, as R118 states for a failed claim: action
   `SpentOtherPayment`, on the coin of the counterparty's payment, with the
   send's error text. The stage then reads its current claim again after 15
   seconds.
7. *Funds.* The reservations of R54 and R55 are not changed: a claim counts
   as sent once it is recorded. A resend that fails because the balance no
   longer covers its fee is a failed attempt under item 6.
8. *Logs.* Each resend writes one warning. It names:
   - the coin's ticker;
   - the hash of the claim that failed and the hash of the new claim;
   - the number of the attempt in this run (for example 2 of 3);
   - the gas limit used, for a coin of item 10.

   It carries no node text. An adoption under item 2 writes one info line
   with the hash of the adopted transaction.
9. *Agreement.* A resend rests on the answer *mined and failed* and on a
   look that found nothing. Both count only when they are agreed under R100
   (R134).
10. *A higher gas limit (decision LKL).* On a coin whose claim carries a gas
    limit, attempt *n* of a run uses the claim's normal gas limit times
    1.5, 2 and 3 for *n* = 1, 2 and 3, rounded up to a whole unit of gas.
    Those coins are EVM platform coins, ERC20 tokens and QRC20 tokens.
    - *The normal limit* is the one the claim step uses. For an EVM coin it
      is the claim limit of the coin's `gas_limit` block (chapter 57
      R57.5.2: `eth_receiver_spend` for a platform coin, `erc20_receiver_spend`
      for a token). For a QRC20 token it is the fixed claim limit of its coin
      layer, 100,000.
    - *The cap.* Three times the normal limit is the highest any resend
      uses. The multiplier `estimate_gas_mult` and an estimate of the node
      are not used.
    - *The price.* The gas price follows the coin's existing price rule
      unchanged (chapters 56 and 57).
    - *Why these bounds.* A claim that runs out of gas consumes its whole
      limit, while a claim that succeeds pays only for the gas it uses, so
      a higher limit costs nothing when the claim succeeds. 1.5 covers the
      difference between the gas schedules of two chains that the plan
      `docs/plans/evm-swap-gas-multiplier.md` measured for the same token
      (1.3 to 1.6). 2 and 3 cover a token with a costly transfer and a
      chain with a steeper schedule. The cap bounds what three failed
      resends of one run can burn to 6.5 times the fee of one claim that
      fails at the normal limit. The cap stays far below the block gas
      limit of any chain in the public coin configuration: 3 times 150,000
      is 450,000.
    - *Funds.* A node accepts an EVM transaction only when the account
      covers the limit times the price. A QRC20 claim carries the limit
      times the price as gas in its outputs, and the chain returns what is
      not used. A shortfall, and a node that refuses the limit, make a
      failed attempt under item 6.
    - *Scope.* The first claim keeps the fixed limit. That plan records why
      the fixed V1 limits stay as they are; this item changes resends only.

> *Relation to the version-two wait (informative).* Like the version-two
> wait, this rule counts its resends in memory per run and records no
> resent claim. It differs in four points:
>
> - it looks at the payment before each resend (item 2);
> - it raises the gas limit (item 10);
> - it ends at once when the last attempt of the run has failed too (R131
>   item 2, R133 item 2), where the version-two wait reads on until its
>   bound;
> - on a UTXO-based coin it broadcasts the claim again (R138).
>
> An implementation shared by both machines is fine when it takes those
> differences as inputs.

> **Status note (2026-12-20, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-19).** On EVM coins and their tokens a claim that is
> not mined also gets replacements with a higher fee under its nonce: the
> third status note of 2026-12-20 at the end of §51.6M (the fee raise). The
> resend of this rule is unchanged.

> **Status note (2026-12-21, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-19).** A UTXO-based coin with the setting
> `claim_replaceable` also gets such replacements, out of the claimed
> amount: the status note of 2026-12-21 at the end of §51.6M. The resend of
> this rule is unchanged, and on such a coin it is built replaceable with
> the lock time 0.

**R131.** *How the taker's stage ends (Reloaded-own).*

1. *Confirmed.* The stage emits `MakerPaymentSpendConfirmed` and goes to
   `STAGE-FINISH`.
2. *Not confirmed.* The stage ends in one of three cases:
   - the stage deadline has passed and the current claim is not confirmed;
   - the current claim is mined and failed and no attempt is left in this
     run (R130 item 4). The stage ends at once, without waiting for the
     deadline;
   - a look of R130 item 2 or R138 item 2 found the maker payment refunded
     by the maker. The stage ends at once.

   It then emits `MakerPaymentSpendConfirmFailed` and goes to
   `STAGE-FINISH`. It emits no `TakerPaymentWaitRefundStarted` and enters no
   refund chain.
3. *The text.* The text of `MakerPaymentSpendConfirmFailed` opens with the
   fixed phrase that chapter 52 binds for an own claim whose confirmation
   could not be read ("Own claim was broadcast but its confirmation could
   not be read: "). It goes on with the following:
   - the maker coin's ticker and the current claim's hash;
   - which of the three cases of item 2 ended the stage, with the number of
     resends of this run for the second case and the hash of the refund
     for the third;
   - that `recover_funds_of_swap` applies.

   When the last read was undetermined under R100, the text also names the
   fix of the notes under R100 item 9: a node on a second host, or
   `swap_evidence_node`. The text carries no server address, URL, host or
   response text.
4. *Error, not success.* `MakerPaymentSpendConfirmFailed` is an error event
   (R32), so a swap that ends this way counts as an error, even when its
   claim is mined later. The chain, the manual recovery (R135) or the
   recovery preview tells the outcome. The swap is finished, and its
   `recoverable` flag is true (R135 item 1).

**R132.** *No refund of a taker payment the maker has spent (Reloaded-own).*
This rule covers a taker swap whose record holds `TakerPaymentSpent` and no
`MakerPaymentSpendConfirmed`. `TakerPaymentSpent` means that the maker has
spent the taker payment and the taker holds the secret. Such a swap MUST
NOT build, broadcast or wait for a refund of the taker payment. When it
reaches or resumes at `STAGE-REFUND-PREPARE` or `STAGE-REFUND-EXECUTE`, it
goes elsewhere and writes no event for the hand-over:

- to `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` (R128 to R131) when the record
  also holds a claim of the maker payment (`MakerPaymentSpent` or
  `MakerPaymentSpentByWatcher`);
- to `STAGE-SPEND-MAKER-PAYMENT` (R137) when it holds no claim (decision
  LKP).

By R32 those two refund stages are the resume stages of
`MakerPaymentSpendFailed`, `MakerPaymentSpendConfirmFailed`,
`TakerPaymentWaitRefundStarted` and `TakerPaymentRefundStarted`. The look of
R31a is not made, because the refund chain does not run. A saved swap,
written by a reference build or by an earlier Reloaded build, resumes as
follows:

| Last event of the saved record | R32 resume stage | Reloaded |
|---|---|---|
| `MakerPaymentSpent`, `MakerPaymentSpentByWatcher` | `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` | the same; the stage reads the latest recorded claim |
| `MakerPaymentSpendConfirmed` | `STAGE-FINISH` | the same |
| `MakerPaymentSpendConfirmFailed` | `STAGE-REFUND-PREPARE` | handed over to the confirm stage: a new wait of R129 |
| `MakerPaymentSpendFailed` (a claim send that failed; no claim recorded) | `STAGE-REFUND-PREPARE` | handed over to the claim stage of R137; no refund is built |
| `TakerPaymentWaitRefundStarted`, `TakerPaymentRefundStarted`, in a record that holds `TakerPaymentSpent` and no `MakerPaymentSpendConfirmed` | `STAGE-REFUND-PREPARE`, `STAGE-REFUND-EXECUTE` | handed over to the confirm stage when a claim is recorded, else to the claim stage of R137; no refund is built |
| `TakerPaymentWaitRefundStarted`, `TakerPaymentRefundStarted`, in a record without `TakerPaymentSpent` | as R32 | the same: the refund chain of R31 and R31a |
| `TakerPaymentRefunded` | `STAGE-REFUND-FINALIZE` | the same: a refund in the record was made, and nothing is built |
| `TakerPaymentRefundFailed`, `TakerPaymentRefundFinished`, `TakerPaymentRefundedByWatcher` | `STAGE-FINISH` | the same; a finished swap is then handled by R135 |
| `Finished` | (terminates) | the same |

The third row also covers a Reloaded run that stopped between
`MakerPaymentSpendConfirmFailed` and `Finished` (R131 item 2). Such a swap
reads for one more wait. The fourth row covers a Reloaded run that stopped
between `MakerPaymentSpendFailed` and `Finished`. A run that ends with
`MakerPaymentSpendFailed` and `Finished` is finished and does not resume.
The table of R32 is not changed: the hand-over is a property of the two
refund stages.

> **Status note (2026-12-18, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-18).** A swap whose maker payment refund is
> confirmed, recorded by `maker_payment_settled` with `refunded`, is not
> handed back to the claim stages: the second status note of 2026-12-18 at
> the end of §51.6M, item 2. No sentence above is changed.

**R133.** *The maker sends a claim that was mined and failed again before its
refund wait (Reloaded-own).* In `STAGE-CONFIRM-SPEND` (R19) the maker reads
the confirmation of its current claim of the taker payment as Reloaded does
today. The current claim is the one the record holds when the stage is
entered, and a resend or an adopted spend replaces it in memory, as R128
states for the taker. The maker reads for one confirmation, or none when
the swap's taker-coin confirmation setting is zero. It requires no
notarization and uses the maker refund deadline of R18 as its cut-off. R130
applies in full: the look before each resend, at most three attempts per
run, the higher gas limit, and no event for a resend. On a UTXO-based taker
coin R138 applies. The stage then ends as follows:

1. *Confirmed:* `TakerPaymentSpendConfirmed`, then `STAGE-FINISH`, as R19
   states.
2. *Ended at once:* the claim is mined and failed with no attempt left in
   this run, or a look of R130 item 2 or R138 item 2 found the taker's
   refund of the taker payment. The stage emits
   `TakerPaymentSpendConfirmFailed` and `MakerPaymentWaitRefundStarted` at
   once, and the refund chain follows with the look of R82, as for any
   failed confirmation today. The text of `TakerPaymentSpendConfirmFailed`
   says which of the two happened. It names the taker coin's ticker and the
   claim's hash, and the refund's hash in the second case, and carries no
   node text.
3. *Not confirmed at the cut-off:* as R19 and R82 state today.

The record keeps the one `TakerPaymentSpent` of the claim step, so R75, R82
and R84 are not changed. R83 is not changed except for the exception of
R139.

> **Status note (2026-12-19, Reloaded-original, clean side; maintainer's
> decision of 2026-12-18).** The maker reads its claim for the swap's
> taker-coin confirmation setting, not for one confirmation: the status
> note of 2026-12-19 at the end of §51.6M (the claim's count). No sentence
> above is changed.

**R134.** *Agreement of the confirmation reads (Reloaded-own; R100).*

1. *Agreed reads.* The reads of R128 and R133 are the coin's confirmation
   wait. For a family that has adopted R100, that wait is agreed by two
   nodes, or answered by the trusted node or by the operator's own daemon
   (R100 items 2 and 6; the status note of 2026-11-27 after R100). The
   looks of R130 item 2, R137 and R138 item 2, and the reads of R139, are
   the coin's spend search and confirmation wait under the same policy.
   "Nothing found" and "refunded" count only as agreed answers. A spend
   that carries the swap's secret proves itself (R100's head), so it may be
   adopted on one node's answer. Its confirmation is then read under this
   rule.
2. *What counts.* *Confirmed* and *mined and failed* count only as such
   agreed answers. One node that reports the claim as failed while the other
   reports it as pending, unknown or confirmed is a disagreement, and so is
   a single answering node without a trust setting. Both are undetermined:
   the stage reads again and does not send the claim again.
3. *No outvoting.* Answers of different attempts are not combined, and a
   disagreement is not outvoted (R100 item 8).
4. *At the deadline.* An undetermined read never ends a stage before its
   deadline. At the deadline the stage ends as R131 item 2 or R133 item 3
   state, with the fix named.
5. *The secret.* A resend needs no further agreement for the secret. The
   taker's secret was proven by its hash when it was read (the status note
   of 2026-11-22 after R30), and the maker's is its own.
6. *Families without R100.* A family that has not adopted R100 reads as the
   status notes of R100 state for it. Today only families whose swaps are
   switched off are in that state.

**R135.** *Recoverable flag, manual recovery and recovery preview of the taker
(Reloaded-own).*

1. *The flag.* The taker's `recoverable` flag (R76, R105 item 4, R107
   item 1) is derived as R107 item 1 records for the reference. For a
   finished swap it is false in two cases:
   - the record holds a start failure, a negotiation failure, a failed send
     of the taker fee, a failed validation of the maker payment, a failed
     wait for the maker payment's confirmation, a refund of the taker
     payment (by the node or by a watcher), or `MakerPaymentSpendConfirmed`;
   - the record holds a claim of the maker payment and no
     `MakerPaymentSpendConfirmFailed`.

   Otherwise it is true. A swap that ended by R131 item 2 is recoverable.
2. *Records written before this section.* A finished taker swap that a
   Reloaded build without the stage of R128 wrote ends with
   `MakerPaymentSpent` followed by `Finished`. It holds neither confirm
   event. By item 1 such a record is not recoverable, and its flag does not
   change. The manual recovery still accepts it (R76: the flag is not
   consulted) and acts by item 4, on what the chain shows. For a past swap
   whose claim was mined successfully, it answers that the maker payment is
   already spent. For a past swap whose claim was mined and failed, it sends
   the claim again.
3. *The guard.* `recover_funds_of_swap` refuses a taker swap before any look
   at a chain when the record holds `MakerPaymentSpendConfirmed`. Its text
   says that the maker payment is spent and the claim confirmed. A record
   that holds a claim without that event is not refused because of the
   claim. The other guards (a swap that is not finished, a refund in the
   record, a maker payment that is not known) are unchanged.
4. *What the recovery does.* It acts as for any record that holds
   `TakerPaymentSpent`. It searches the maker coin's chain for a spend or a
   refund of the maker payment, agreed under R100, and answers:
   - a spend: the error that the maker payment is already spent, naming the
     transaction, or the answer of R117 item 3 when that transaction is
     recorded;
   - a refund: the error that the maker payment is already refunded;
   - a search that fails or is undetermined: an error, and nothing is
     built;
   - nothing found: the claim of the maker payment is sent again
     (`SpentOtherPayment` on the maker coin), and R114 to R118 apply to that
     send. When the record holds a claim, that send uses the capped gas
     limit of R130 item 10, three times the normal limit, on a coin with a
     gas limit. When the record holds no claim (a failed claim send), it
     uses the normal limit.

   On an EVM coin, a claim that was mined and failed leaves the maker
   payment unspent, so this last answer is the one such a claim gets.
5. *A claim still waiting (informative).* A claim that is still waiting to be
   mined also leaves the maker payment unspent, so the recovery then sends a
   second claim. Only one of the two can be mined, and both pay the taker.
   On an EVM coin the other one fails and costs its fee. A caller who wants
   to know first uses the preview of item 6.
6. *The preview.* With `include_recovery_preview` (R116), the answer is
   `would_send`, with `SpentOtherPayment` and the maker coin, when item 4
   ends in "nothing found". Otherwise it is `would_refuse`, with the text of
   item 3 or item 4. R116 is not otherwise changed.
7. *The status.* `my_swap_recovery_status` (R105) answers the flag of item 1.
   Its `recorded_by_swap` lists the claim events of the record as R105
   item 6 states. A claim the run sent again is not recorded (R130 item 5)
   and is not listed. A claim the recovery sends appears in `attempts`.
8. *No event.* R76 holds: the recovery writes no event.

> **Status note (2026-12-17, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15 and 2026-12-17).** Items 1, 3 and 6 of R135 hold
> for a swap that is finished. A swap that is still claiming has the flag,
> the answer and the preview of the second status note of 2026-12-17 at
> the end of §51.6M.

> **Status note (2026-12-18, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15).** A taker swap whose saved swap holds
> `maker_payment_settled` is not recoverable, and a failed swap that got its
> funds later has the answer member `recovered_later`: the status note of
> 2026-12-18 at the end of §51.6M, items 7 and 8.

> **Status note (2026-12-18, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-18).** Items 1, 4 and 6 do not hold for a taker swap
> whose saved swap holds `maker_payment_settled` with `refunded`: its flag
> and its recovery refund the taker payment, by the second status note of
> 2026-12-18 at the end of §51.6M, item 5.

> **Status note (2026-12-20, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-18 and 2026-12-19).** Item 3 no longer refuses
> before a look: the call looks at the maker payment first, by the status
> note of 2026-12-20 at the end of §51.6M (the recovery looks at the
> confirmed claim again). A claim found at the swap's count is refused with
> the text of item 3. No sentence above is changed.

**R136.** *Families (Reloaded-own).* Whether a claim can be mined and still
fail depends on the coin family. A coin MUST give the marker of R128 item 3
exactly for a transaction that is mined and has failed. It gives it from
both its single-node read and its agreed read.

| Family | Can a mined claim fail? | What the stages of R128 and R133 do |
|---|---|---|
| EVM (platform coins and ERC20 tokens, legacy contract) | yes: a receipt with a failed status | They read, send again with the higher gas limit of R130 item 10, and end as R128 to R133 state. Both read paths already give the marker. No broadcast of the same bytes (R138 item 5). |
| QRC20 | yes: a swap contract call whose receipt has an `excepted` value other than none | They send again as for EVM, with the higher gas limit, and broadcast the same bytes as R138 states (a QRC20 claim is a QTUM transaction). Its confirmation read MUST answer such a transaction with the marker, on the single-server path and when two servers agree on it under R100. Today it refuses such a call without the marker (code-quality finding below). |
| UTXO family (standard UTXO coins, BCH, the QTUM base coin, SLP tokens, the transparent side of the shielded coins) | no: a transaction is either mined as the spend of the payment output or not mined | The answer is never *mined and failed*, and the stages never send again. They broadcast the same bytes as R138 states until their deadline. A claim that is still not confirmed afterwards is sent again by the manual recovery (R135 item 4). |
| Sia | no | The answer is never *mined and failed*, and the stages never send again. They broadcast the same bytes as R138 states, through Sia's own read and broadcast paths. The manual recovery acts as for the UTXO family. |
| TRON | yes | Swaps are not available in this release (chapter 21). When they are switched on, the TRON confirmation read MUST give the marker for a mined transaction whose result is not success. |
| Tendermint | yes: a transaction included in a block with a non-zero result code | Swaps are switched off (the adoption table of R100). When they are switched on, the confirmation read MUST give the marker for such a transaction. |
| Solana | yes | Swaps are parked. The same requirement applies when they are switched on. |
| Lightning | not applicable | Swaps are refused. |

**R137.** *A taker that resumes after a failed claim send claims again
(Reloaded-own; decision LKP).* A taker swap reaches this rule through R132,
whose record holds `TakerPaymentSpent`, no claim of the maker payment and
no `MakerPaymentSpendConfirmed`. That is a swap resumed from
`MakerPaymentSpendFailed`, or from a refund stage after it. Such a swap runs
`STAGE-SPEND-MAKER-PAYMENT` as follows, and never the refund chain:

1. *A look first.* Before each send it searches the maker payment for a
   spend or a refund (the coin's spend search, agreed under R134, with a
   bound of 120 seconds). The answers:
   - a spend that carries the swap's secret is found: the stage records
     `MakerPaymentSpent` with that transaction, sends nothing, and goes to
     the confirm stage of R128;
   - a refund by the maker is found: the stage emits
     `MakerPaymentSpendFailed`, with a text that names the maker coin's
     ticker and the refund's hash and says that the maker refunded its
     payment, and then goes to `STAGE-FINISH`;
   - nothing is found: the stage sends the claim as R31 states, with the
     normal gas limit. When the send returns its transaction, the stage
     records `MakerPaymentSpent` and goes to the confirm stage of R128;
   - the search fails, runs past its bound or is undetermined: nothing is
     sent, and the look is made again after 30 seconds.
2. *A failed send.* A send that ends with an error is an attempt. It writes
   no event, adds the R118 entry when the error kept the transaction, and
   is followed by a new look after 15 seconds.
3. *Bound and deadline.* A run makes at most three send attempts, counted
   in memory from zero, so a restart starts a new count. The stage deadline
   is the one of R129: the later of the maker payment locktime plus 3700
   seconds and 3700 seconds after the stage was entered in its current run.
4. *The end.* When the attempts are used up or the deadline has passed, the
   stage emits `MakerPaymentSpendFailed` and goes to `STAGE-FINISH`. The
   text says that the claim of the maker payment could not be sent. It
   names the maker coin's ticker and `recover_funds_of_swap`, and names the
   fix when the last look was undetermined under R100. It carries no server
   address, URL, host or response text.
5. *In a run.* A claim send that fails in a run, not after a resume, still
   ends the swap at `STAGE-FINISH`, as the reference record of R31 states.
   The manual recovery then sends the claim (R135 item 4).

> **Status note (2026-12-13, Reloaded-original, clean side; maintainer
> decisions of 2026-12-12).** Item 5 is replaced by R145 of §51.6M: a claim
> send that fails in a run is the first of the at most three send attempts
> of this rule, on every coin family. Items 1 to 4 are unchanged. Item 5
> stays as written; where it and R145 differ, R145 holds.

> **Status note (2026-12-17, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15 and 2026-12-17).** Items 1, 3 and 4 of R137 are
> replaced for the taker by the status note of 2026-12-17 at the end of
> §51.6M: the tries go on until a claim is in or the maker's refund is
> confirmed.

**R138.** *A claim on a UTXO-based coin that is not confirmed is broadcast
again (Reloaded-own; both roles; decisions LKQ and LKT).* While the confirm
stage of the taker (R128) or of the maker (R133) waits for a claim on a coin
whose claim is a UTXO-based transaction, it broadcasts the same bytes of its
current claim again. Those coins are:

- standard UTXO coins, BCH, the QTUM base coin, QRC20 tokens and SLP
  tokens;
- the transparent HTLC side of a shielded coin, through its light-wallet
  server;
- Sia, through its own node (decision LKT of 2026-12-10). For Sia the look
  of item 2 is its own spend search of the HTLC output, and the broadcast
  of item 3 is its own transaction broadcast. Its one node is the trusted
  node of R100 (the status note of 2026-11-23 after T43, item 3), so the
  look takes that node's answer alone.

1. *Pacing.* The first broadcast again is 600 seconds after the stage was
   entered or the current claim was sent, whichever is later. The next ones
   follow every 600 seconds. Broadcasting stops when a read answers
   *confirmed* or *mined and failed*, and at the stage deadline. 600
   seconds is the repeat interval of the watcher message (R30). A claim
   dropped from a mempool comes back within ten minutes, while the servers
   see one extra request per claim in that time.
2. *A look first.* Before each broadcast the stage searches the
   counterparty's payment (the taker: the maker payment; the maker: the
   taker payment), agreed under R134, with a bound of 120 seconds. The
   answers:
   - a spend by the current claim is found: nothing is broadcast, and the
     read goes on;
   - a spend by another transaction that carries the swap's secret is
     found: that transaction is adopted as R130 item 2 states;
   - a refund is found: the stage ends at once (R131 item 2, R133 item 2);
   - nothing is found: the same bytes are broadcast;
   - the search fails, runs past its bound or is undetermined: nothing is
     broadcast this time.
3. *The broadcast.* It is a raw send of the stored bytes through the coin's
   servers. Its outcome (taken, refused as already known or as a conflict,
   or unknown) changes nothing else and is logged at debug level only. It
   writes no event and no recovery-record entry. It is not an attempt of
   R130 and needs no gas.
4. *Logs.* Each broadcast again writes one info line that names the coin's
   ticker and the claim's hash, with no node text.
5. *Not covered.* EVM coins are not covered: a pending EVM claim stays in
   the node's pool under its nonce, and chapter 35 R35.1.12A governs
   nonces. The coins whose swaps are switched off are not covered either.

> **Status note (2026-12-17, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15 and 2026-12-17).** For the taker, the broadcast
> of R138 goes on without a deadline. A look without an agreed answer is
> followed by it as well, and a refusal for the fee leads to a new claim:
> the status note of 2026-12-17 at the end of §51.6M, item 7. The maker
> keeps R138 as written.

> **Status note (2026-12-20, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-19).** On an EVM coin a claim that is not mined gets
> replacements with a higher fee under its nonce (the third status note of
> 2026-12-20 at the end of §51.6M). The UTXO-based coins keep this rule.

> **Status note (2026-12-21, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-19).** On a UTXO-based coin with the setting
> `claim_replaceable` a raise that is due runs in the place of the
> broadcast; between raises the broadcast sends the newest variant of the
> claim, and when a raise sends nothing this rule goes on at its own
> pace: the status note of 2026-12-21 at the end of §51.6M. The other
> UTXO-based coins keep this rule as written.

**R139.** *The maker's manual recovery may send again a claim that was mined
and failed (Reloaded-own; decision LKO).* This rule adds one exception to
R83 item 4. It covers a maker swap with all of the following:

- the record holds the sent claim of the taker payment without its
  confirmation;
- the maker payment is unspent on its chain;
- the look of R83 finds the taker payment unspent, as an agreed answer
  (R134).

For such a swap, `recover_funds_of_swap` sends the claim of the taker
payment again (`SpentOtherPayment` on the taker coin) instead of refusing,
when one read of the recorded claim's confirmation answers *mined and
failed* (R128 item 3). That read is bounded like the confirmation checks of
R83 and agreed under R134. No time condition applies (decision LKS of
2026-12-10). The exception holds while the taker payment is found unspent,
agreed under R100, also after the taker payment locktime.

*Why no time condition.* The claim branch of the legacy contract has no
time condition (§51.6A). After the taker payment locktime the taker's
refund is valid as well, and whichever of the two is mined first decides.
A race that the taker's refund wins costs the maker at most the fee of one
claim:

- on an EVM coin, the claim send refuses a payment that is no longer
  claimable before it sends anything, or the claim is mined and fails;
- on a QRC20 coin, the claim is mined and fails;
- on a UTXO-based coin a refund that has won makes the claim a conflict
  that is never mined, though such a coin never meets the exception
  anyway.

The claim is built as R130 item 3 states and uses the capped gas limit of
R130 item 10, three times the normal limit. The attempt enters the stage
`spend_other_payment`, and R114 to R118 apply. In every other case R83 item
4 refuses as before. A claim on a UTXO-based coin is never mined and failed,
so the exception never applies there. The answers of the other methods:

- *Preview.* With `include_recovery_preview` (R116), the answer is
  `would_send`, with `SpentOtherPayment` and the taker coin, when the
  exception applies. Otherwise it is `would_refuse` with the text R83
  gives.
- *Status.* `recorded_by_swap` (R105 item 6) lists the recorded claim
  (`TakerPaymentSpent`) as before. The claim the recovery sends is listed
  in `attempts`, not in `recorded_by_swap`. R76 holds: no event is written.
- *Reach (informative).* A maker swap that runs to its end in this version
  finishes only after its refund step. Under R82 the refund is built only
  after a look that found no spend of the taker payment, or found the
  taker's refund. The exception therefore reaches a maker swap whose own
  refund did not happen: its refund step ended in
  `MakerPaymentRefundFailed`, or it ended early with the maker payment
  unspent.

> **Upstream divergence (informative).** At the rows `v2.6.0-beta` and
> `v3.0.0-beta` of chapter 02 §2.15A, which agree here, the reference does
> the following:
>
> 1. *The taker's wait.* After `MakerPaymentSpent`, and after a resume from
>    `MakerPaymentSpentByWatcher`, the taker waits for the confirmations of
>    the claim: the count the swap applies to the maker payment, with no
>    notarization, polled every 15 seconds, and with the taker refund
>    deadline of R22 (the taker payment locktime plus 3700 seconds) as the
>    cut-off. A confirmation emits `MakerPaymentSpendConfirmed` and
>    finishes.
> 2. *Its failure.* Any failure of that wait, a claim mined and failed
>    included, emits `MakerPaymentSpendConfirmFailed` and
>    `TakerPaymentWaitRefundStarted` with the taker refund deadline, and
>    enters the taker refund chain. That chain then tries to refund a taker
>    payment the maker has already spent. The claim is not sent again.
> 3. *The flag and the recovery.* The `recoverable` flag is the one R107
>    item 1 records. The manual recovery refuses before any look at a chain
>    only when the record holds the claim and its confirmation. With a claim
>    recorded and not confirmed, it searches the maker payment, answers an
>    error when the payment is spent or refunded, and otherwise sends the
>    claim again.
> 4. *The maker.* The maker waits for its claim's confirmations, with the
>    count the swap applies to the taker payment and the maker refund
>    deadline as the cut-off. Any failure enters the maker refund chain, and
>    the claim is not sent again.
> 5. *A failed claim send.* In a run, a failed send of the taker's claim
>    (`MakerPaymentSpendFailed`) ends the swap at `STAGE-FINISH`. Only a
>    resume from that event enters the refund chain, by R32. In a run,
>    Reloaded does the same; on a resume it claims again instead (R137).
>
> Reloaded differs on purpose (decisions LKC, LKD and LKI to LKR) in these
> points:
>
> - items 1 and 2 (R128 to R132);
> - the claim sent again on both sides, with a higher gas limit (R130,
>   R133);
> - the same bytes broadcast again on a UTXO-based coin (R138);
> - the claim after a resume from a failed claim send (R137);
> - the guard of item 3 (R135, which gives the same answers as the reference
>   for every record the reference writes);
> - the maker's recovery exception (R139);
> - the maker's confirmation count (R133 keeps Reloaded's existing count of
>   at most one).
>
> None of this is visible to a peer, except that a claim sent again or
> broadcast again appears on the chain or in a mempool.

> **Code-quality finding (informative; trigger: a contradiction between this
> chapter and this repository's code, read side by side).**
>
> 1. *The taker's stage.* In Reloaded's legacy taker as of `staging` on
>    2026-12-09, the stage of R20 does not exist. The resume map sends
>    `MakerPaymentSpent`, `MakerPaymentSpentByWatcher` and
>    `MakerPaymentSpendConfirmFailed` to the finish. The recovery refuses
>    every record that holds a claim, and the `recoverable` flag is false for
>    every such record, even when it also holds
>    `MakerPaymentSpendConfirmFailed`. Applying the confirmation event is
>    also a no-op there, so nothing in memory reflects
>    `MakerPaymentSpendConfirmed`. R128 to R137 close this.
> 2. *QRC20.* The QRC20 confirmation read refuses a mined transaction whose
>    swap contract call is excepted, but its error lacks the marker of R128
>    item 3. Every own-claim wait (this section, and chapter 52 for a
>    version-two swap) therefore treats such a claim as not confirmed and
>    never sends it again. R136 binds the fix: give the marker for that
>    case.
> 3. *Tendermint.* The Tendermint confirmation read answers a transaction
>    included with a non-zero result code with an error that lacks the
>    marker. Its swaps are switched off today; R136 binds the fix for when
>    they are switched on.

> **As built (2026-12-10, Reloaded-original, clean side; PR #591).** How
> R128 to R139 were made, and what a reader of the code should know. No
> sentence of this section is changed.
>
> 1. *Where.* Both roles run one wait, in the swap engine's
>    `legacy_claim_wait.rs`: the reads, the look before a resend, the
>    resend with its count, and the broadcast of the same bytes. The taker
>    has two new stages in its command set: the confirm stage of R128 and
>    the claim stage of R137. The hand-over of R132 sits at the entry of
>    the taker's refund stage. The version-two machines keep their own
>    wait and its constants.
> 2. *The coin layer.* A coin answers three questions through its swap
>    interface: the claim sent again at a gas step (R130 item 10), the gas
>    limit of that step for the log line, and whether its claim is a
>    UTXO-based transaction (R138). EVM coins and QRC20 answer the first
>    two. The coins of R138's list answer the third. Every other coin
>    sends its normal claim and is never broadcast again. Every call site
>    that existed before keeps the normal limit.
> 3. *The maker's reads.* In `STAGE-CONFIRM-SPEND` a read that ends with an
>    error before the cut-off is followed by another read after 15
>    seconds. Before this section, the first error of the one wait ended
>    the stage. This follows the three endings of R133 and R134 item 4.
>    The text of the ending at the cut-off is the one used before.
> 4. *The maker's recovery exception.* R139 is tried only on a taker coin
>    of R136 whose claim can be mined and fail and whose swaps are on.
>    Today that means EVM and QRC20; the gas limit is how the code finds
>    them. On every other coin the recovery refuses as R83 item 4 states,
>    without the read of R139. When swaps of another family of R136 are
>    switched on, this condition has to follow.
> 5. *The warning of R129* is written by the taker's stage. The maker's
>    stage writes no such warning, as before.
> 6. *The helper message.* An R130 resend sends no transaction-helper
>    message. The R137 claim does send one, as R31 states.
> 7. *Coverage.* T52 to T62 are unit tests with scripted coins and a
>    scripted clock: 34 engine tests in the modules `ch51_claim_confirm` of
>    the taker and the maker, the gas steps on an EVM coin and on QRC20
>    (`t59_…`), the QRC20 marker (`t58_2_…`), and Sia's own broadcast and
>    spend search (`t61_8_…`). T55 item 4 is asserted by the deadline test
>    of T52 (items 6 and 7). T55 items 1, 3 and 5 and T58 item 1 rest on
>    the agreement tests of the EVM confirmation read that existed before.
>    T58 item 3 is shown by the engine tests in which a plain read error
>    leads to no resend. T61 item 8 is split: the engine's part runs
>    through the shared path with a scripted UTXO-based coin, and Sia's
>    part is tested at the coin with the stub its read tests use.
> 8. *An older test.* The test of R31a for a record that already holds a
>    spend still passes. It calls the refund function directly, which a
>    swap with a recorded spend no longer reaches through the stage (R132).

## 51.6M Bound Follow-up of a Fee, Claim or Refund Send That Ended With an Error

> **Scope and provenance (2026-12-13).** Reloaded-original, clean side;
> maintainer decisions of 2026-12-12. R140 to R146 are Reloaded's own
> requirements. They extend to the taker fee, to both claims and to both
> refunds of a legacy swap what the status note of 2026-12-11 after R29
> gives the two payments: after a send that ended with an error which kept
> the signed transaction, the step asks the chain about that transaction
> and broadcasts the same bytes again within a bound, before it records a
> failure. They also let a taker whose claim send failed in a run claim
> again in that run. No message between the two nodes changes, no event
> type is added, and the event sets and resume maps of R19 and R32 are
> kept. The reference's behavior on these points was not checked, except
> for the record R145 names, so nothing else here is bound against it.

**R140.** *Which sends are followed.* The follow-up of this section exists
for five sends of a legacy swap: the taker fee (R27), the maker's claim of
the taker payment, the taker's claim of the maker payment (R31), the
maker's refund (R18) and the taker's refund (R31, R31a). A send is
followed when it ended with an error that kept the signed transaction and
the coin has the read of R141 for that transaction. An EVM coin has the
read for a transaction that the coin's own address signed; a coin of the
TRON family and every other coin family have none. A send that is not
followed ends its step as before this section; R145 is the one exception.
The sends of the manual recovery (§51.6J), the claim that the confirm
stage sends again (R130) and a swap of version two are not followed.

**R141.** *The read of the kept transaction.* The coin answers one of
four things about the kept transaction
([chapter 35](35-evm-v2-activation-rpcs.md), status note of 2026-12-13
after R35.1.12):

1. *Held.* A node of the coin returns the transaction, or it is mined and
   succeeded. For a claim, a transaction that is mined and failed is held
   as well: the confirm stage owns that case (R130, R133).
2. *Gone.* The transaction can no longer take effect: it is mined and
   failed (fee and refunds), or another transaction used its nonce and no
   node returns it.
3. *Not taken.* No node returns the transaction and its nonce is unused.
4. *Undetermined.* A read failed, or the nodes do not agree (R100).

The reads are those of the payment's read after a failed send; where the
coin has agreed swap reads (R100), they are agreed in the same way.

**R142.** *The wait.* A followed send starts a wait at the pace of the
payment stages (the note of 2026-11-28 after R29: asks 30 s apart in the
fast phase):

1. *Held* ends the wait at once: R143.
2. *Gone*, answered twice in a row, ends the wait: R144.
3. *Not taken:* the step has the coin broadcast the same signed bytes
   again, to every node of the coin, at each ask made not later than
   120 s after the send's error. Nothing is signed. When a node takes the
   transaction, it is held (R143). A send that every asked node refused
   (chapter 35, the kinds of a failed broadcast) is not broadcast again,
   and for it this answer counts as *gone*. After the 120 s, two asks in
   a row with this answer end the wait: R144.
4. *Undetermined* is asked again.
5. *Bound.* The wait runs no longer than the earlier of 600 s after the
   send's error and the step's own deadline, where the step has one: the
   fee send deadline of R22, the four-fifths deadline of the maker's
   `STAGE-SPEND-TAKER-PAYMENT` (R19), the taker's stage deadline of
   R129. A wait that reaches the bound ends as R144, and the stored text
   says that the state of the transaction could not be read.
6. *Lines.* One warning when the wait starts, with the kind of the send
   failure by its fixed phrase and whether the transaction is broadcast
   again; one line at the information level at the first broadcast, one
   when the 120 s have passed, one when a node holds the transaction. The
   lines name the swap, the role, the coin and the step. They carry no
   text of a node, no address of a server and no URL.

No event is written while the wait runs. A restart during the wait
resumes at the step, as R19 and R32 state for the last stored event.

**R143.** *A held transaction counts as sent.* The step goes on as after a
send that returned the kept transaction: it records the success event of
the step with that transaction (`TakerFeeSent`, `TakerPaymentSpent`,
`MakerPaymentSpent`, `MakerPaymentRefunded`, `TakerPaymentRefunded`) and
moves to the stage that follows a successful send. No failure event is
written and no entry of R118 is added. A claim then goes through its
confirm stage (R128, R133), which owns everything that can still happen
to it.

**R144.** *A transaction that no node holds.* The step ends as it ended
before this section, with the same events and the same next stage:

- the taker fee: `TakerFeeSendFailed`, then `STAGE-FINISH`;
- the maker's claim: the entry of R118, `TakerPaymentSpendFailed`, then
  the refund chain, which looks at the taker payment first (R82);
- the maker's refund and the taker's refund: the entry of R118 and the
  failure event of the step; the taker's look of R31a item 3 stays in
  its place, after the wait and before the event;
- the taker's claim: R145.

The transaction-helper message of a failed claim or refund (R50B) is sent
at the send's error, before the wait, as before this section. The stored
text of the failure event is the send's error; when the wait ended by
R142 item 3 or item 5, a fixed phrase after it says so.

**R145.** *A taker whose claim send fails in a run claims again (replaces
R137 item 5).* A send of the taker's claim that ends with an error in a
run is the first send attempt of R137, on every coin family: it writes
no event, adds the entry of R118 when the error kept the transaction, and
is followed by the look of R137 item 1 after 15 seconds. The run makes
at most three sends of the claim, the first one included, within the
stage deadline of R129, and ends as R137 item 4 states. On a coin that
has the read of R141, the wait of R142 comes before the look, after the
first send and after each later send of R137 that kept its transaction;
a held transaction ends the stage by R143, and the fixed phrase of a wait
that ended by R142 item 3 or item 5 goes into the text of the R118 entry.
The reference record for this
point is item 5 of the divergence note of §51.6L: there a failed claim
send in a run ends the swap. Reloaded now differs from it in a run as it
already does after a resume.

**R146.** *Kept as it was.* The steps of a send that returned its
transaction, the refusal of a refund for its lock time (R39.5.13), the
reads and looks of R82, R31a and R137, the record of §51.6H and §51.6J,
the two payment stages (the notes after R29), and every send on a coin
without the read of R141, R145 excepted.

> **Compatibility.** Local to the node. A peer sees a fee, a claim or a
> refund later by the length of the wait at most, inside the budgets it
> already allows; a taker fee is not sent later than R22 allows. The
> success events carry a transaction as before.

> **Status note (2026-12-16, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15).** *A kept transaction whose nonce another
> transaction has.* Additions to R142, R144 and R145. No existing sentence
> is changed. K is the kept transaction.
>
> 1. *Two further answers.* Before a broadcast of R142 item 3 an EVM coin
>    looks at the nonce of K (chapter 35, the status note of 2026-12-16
>    after R35.1.12). It can answer *nonce taken* or *not made*; then
>    nothing was broadcast. Both are asked again at the next ask, and no
>    line says that K was broadcast. The first *nonce taken* of a wait
>    gives one warning that another transaction of the address has the
>    nonce. The same holds for the wait of the two payments (the status
>    note of 2026-12-11 after R29). A fee and a payment keep the ends of
>    their waits. The bounds of a wait and the deadline of the step are
>    checked before the coin is asked to broadcast; with the wait for the
>    lock and the read of the nonce, 30 s each at most, the broadcast can
>    come that much later.
> 2. *A claim or a refund keeps its time.* The end of R142 item 3 for K
>    that no node takes needs one second broadcast that was really made.
>    Until then K can still be broadcast after the 120 s, and the wait goes
>    on to the bound of item 5 at most. A send that every asked node
>    refused is not broadcast again, as before.
> 3. *The new end.* The wait of a claim or of a refund ends with *nonce
>    used* when the coin answered *nonce taken* at two asks in a row, or
>    when R142 item 2 ends it and another transaction used the nonce. K can
>    then never be mined. K that is mined and failed keeps its end.
> 4. *One new send.* After that end the maker's claim, the maker's refund
>    and the taker's refund write the entry of R118 for K and make their
>    send once more, at most once in a run of the stage. The new send is
>    followed as the first one, and a second end of this kind ends the
>    stage as R144 states.
>    - *The maker's claim.* Its deadline (R19) is checked, and the taker
>      payment is looked at first. A spend that is found is recorded as
>      `TakerPaymentSpent`, as after a held claim (R143). A refund that is
>      found ends the stage as R144 states. A look that does not decide is
>      made again after 30 s until the deadline. Only a look that finds
>      nothing lets the claim be sent.
>    - *The two refunds.* The refund gate and the look at the other payment
>      are made again before the new send. When the new send fails, K is
>      read once more before a failure is recorded: when it is held, it is
>      the refund of the stage (R143).
>    - *The taker's claim.* R145 sends again already, three times in all.
>      The new end only makes the wait shorter.
> 5. *The failure event* holds the transaction that the last send kept. When
>    the last send kept none, it holds K. While the node is stopping it
>    does not hold K: the event is then not saved, and the swap resumes at
>    this stage (the status note of 2026-12-15 after R58B). When the stage
>    ends at a cap of its gate or of its look before the new send, the
>    event holds no transaction. The entry of R118 holds K in every case.
> 6. *A fee and a payment are never signed again*, whatever the nonce
>    shows: a second one could pay twice. A claim or a refund of one swap
>    payment can take effect once only.
>
> No message between the two nodes changes and no event type is added. A
> coin without the read of R141 has none of this. The reference was not
> checked for this note. Test row T71.

> **Status note (2026-12-17, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15 and 2026-12-17).** *The taker claims until its
> claim is in or the maker's refund is confirmed.* It replaces, for the
> taker only, the stage deadline of R129 and the limit of three attempts
> in R130 item 4, R131 item 2, R137 items 3 and 4 and R145. The maker's
> claim, both refunds, the two payments, the taker fee and a swap of
> version two are unchanged.
>
> Once the maker has spent the taker payment, the maker payment is the
> taker's, and the claim is the only way to it. A try costs little, and an
> end of the tries can cost the payment.
>
> 1. *No end by time.* Neither `STAGE-SPEND-MAKER-PAYMENT` nor
>    `STAGE-CONFIRM-MAKER-PAYMENT-SPEND` has a deadline or a highest number
>    of tries.
> 2. *The order of a try.* The stage looks at the maker payment (R137
>    item 1), then asks about the claim it has kept (item 6), then sends.
>    When more than 120 seconds have passed since the look, it looks again
>    before anything is signed. The first claim of a swap that was not
>    resumed is sent without a look, as R31 states.
> 3. *The pauses after a failed try.* Between the first three tries: 15
>    seconds. After the third and the later ones: 1, 2, 5, 10 and then
>    always 15 minutes. From 30 minutes before the maker payment locktime
>    to 1 hour after it a pause is at most 5 minutes, and a pause that
>    would run past the moment 30 minutes before the locktime ends at that
>    moment. From 24 hours after the locktime the tries are 60 minutes
>    apart.
> 4. *A look without an agreed answer* (R134).
>    - On a coin whose claim is a UTXO-based transaction (the coins R138
>      names) it is followed by the send, and the send counts as a try. Such
>      a claim costs nothing when the payment is spent already. Every other
>      read of these coins keeps R100.
>    - On every other coin nothing is sent. The look is made again every 30
>      seconds for 10 minutes and then at the pauses of item 3, and it is
>      no try. The one exception is the first send of a swap that resumed at
>      this stage.
>    - Such looks give one warning per stage, with the way to fix it (the
>      notes under R100 item 9).
> 5. *The end on a refund.* A refund of the maker payment ends a stage only
>    when it is confirmed. On a UTXO-based coin, whose look also sees
>    transactions that wait for a block, the refund needs one confirmation,
>    read under R134. The look of the other coins reads the state of the
>    chain and is enough. While a refund is not confirmed, nothing is sent,
>    and the look is made again after at most 5 minutes; a refund that
>    disappears lets the tries go on. The events are those of R131 item 2
>    and R137 item 1. Before the event the stage looks once at the taker
>    payment. When that is agreed to be unspent, the text of the event ends
>    with `; the <ticker> taker payment is unspent`.
>    `MakerPaymentSpendFailed` holds no `failed_tx` any more (the status
>    note of 2026-12-14 after R50A), because no failed send ends the stage;
>    the failed claims are in the recovery record (item 9).
> 6. *The kept claim* (a coin that has the read of R141). The end of the
>    wait of R142 decides:
>    - *held:* the claim counts as sent (R143);
>    - *nonce used*, *no node held it*, or a send that is not followed: a
>      look, then a new claim;
>    - *its state could not be read:* nothing is signed, and the same claim
>      is asked about again at the next pause; that is no try. This ends 30
>      minutes before the maker payment locktime. From then on a look that
>      is agreed unspent is followed by a new claim, because a second claim
>      can cost its gas and a missing one costs the payment. One
>      warning per stage names the claim and that moment.
>
>    Slow blocks alone do not make the state unreadable: a claim that a node
>    returns while it waits for a block counts as held. Before a later try
>    the stage asks about the kept claim again, with one read; only a
>    transaction that no node returns starts a new wait of R142. After
>    *nonce used* the claim is forgotten. A resumed swap takes the kept
>    claim from the recovery record.
> 7. *The confirm stage.* It reads the claim until it is confirmed.
>    - One confirmation read takes at most 600 seconds.
>    - After a read without a confirmation, the stage looks at the maker
>      payment on every coin family, at most every 600 seconds. A spend with
>      the swap's secret is adopted (R130 item 2), and a refund goes to
>      item 5.
>    - A claim that was mined and failed is sent again as R130 states. After
>      the third resend, one follows every 60 minutes, and one at the moment
>      30 minutes before the maker payment locktime.
>    - A UTXO-based claim is broadcast again every 600 seconds (R138), also
>      after a look without an agreed answer. When the servers refuse the
>      bytes for their fee (chapter 38 R38.6.6o), the taker builds and sends
>      a new claim.
>    - A claim on a coin that has the read of R141 is asked about as in
>      item 6, at most every 600 seconds, and is replaced under the same
>      conditions. After three replacements of claims whose state could not
>      be read, the next ones are 60 minutes apart.
>    - A failed new send leaves the current claim in its place. No event is
>      written for a claim that replaces another one (R130 item 5). After a
>      restart the recorded claim is read again, and the look adopts the one
>      that was mined.
> 8. *The state of the tries.* From the third failed try on, the saved swap
>    of the taker holds the optional member `claim_retry`: `attempts`,
>    `first_failed_at`, `last_tried_at`, `next_try_at` (seconds since the
>    epoch) and `last_error`. `last_error` is the kind of the failure by a
>    fixed phrase, with the closing clause of chapter 38 R38.6.6o item 10
>    for a refused fee; it holds no text of a server, no address and no
>    transaction. The count goes on after a restart. The member is removed
>    when the stage ends. `my_swap_status`, `my_recent_swaps`,
>    `active_swaps` with the status and `my_swap_recovery_status` show it.
>    The report to the network and the node's own statistics do not hold it.
>    It is no event, and a reader that does not know it ignores it.
> 9. *The recovery record.* A failed try of the taker's claim in the swap's
>    own run writes its entry after the wait of item 6. When the try kept
>    the transaction of the newest such entry, that entry gets the new end
>    time and text and one more in `repeats`. Otherwise an entry is added,
>    and the record keeps the newest five of them. No other entry is removed
>    for this limit. The limit of 50 entries (R102 item 4) stays.
> 10. *A stop of the node* ends either stage within about a second of its
>     pause, without an event, and the next start resumes there. A send that
>     signed nothing because the node was stopping is no try.
> 11. *`recover_funds_of_swap`* still refuses a swap that is not finished.
>     When the saved swap holds `claim_retry`, the text gives the number of
>     failed tries, the last error and the time of the next try.
> 12. *Known limits.*
>     - A swap whose claim can never be sent, and whose maker never takes
>       the refund, stays unfinished. Its coins count as used by a swap. No
>       method ends such a swap yet.
>     - A stop of the node during the wait of R142 loses the kept claim. The
>       next start can then sign a second claim while the first one still
>       waits. Only one of them can take effect; the other one costs its fee
>       at most.
>     - A swap that ended before this rule is not opened again.
>
> No message between the two nodes changes and no event type is added. The
> reference was not checked for this note beyond the record R145 names. Test
> row T74.

> **Status note (2026-12-17, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15 and 2026-12-17).** *`recover_funds_of_swap` for
> a swap that is still claiming.* It replaces item 11 of the first status
> note of 2026-12-17 above for a legacy taker swap that runs and is in one
> of its two claim stages. Every other swap that is not finished is refused
> as before.
>
> 1. *One sender.* The call builds, signs and sends nothing. It asks the
>    run of the swap for a try and waits for its end. Every claim comes from
>    the run, one after the other.
> 2. *What the call meets.*
>    - The send stage waits between two tries: the pause ends within about a
>      second and the try begins.
>    - A try is running: the call waits for that one. No second try follows
>      for it.
>    - The claim is sent: an error that names the claim's id.
>    - The stage has ended and the swap is finishing: an error that says to
>      call again.
> 3. *A requested try* follows items 2, 4, 5 and 6 of the note above: the
>    look, the kept claim, the send. The kept claim is asked about in every
>    requested try and in the planned try after it, however short the time
>    since the last ask. Nothing is signed that the run would not sign by
>    itself at that moment.
> 4. *The run's own tries keep their times.* A requested try changes neither
>    the moment of the next planned try nor the place in the pauses of
>    item 3 of the note above. A requested try that ends after the planned
>    moment takes the place of the planned one. `attempts` of `claim_retry`
>    counts a requested try whose send failed, as it counts every other.
>    After a restart the place in the pauses comes from `attempts`.
> 5. *The answers.* Success has the members of R39.5.4, with
>    `SpentOtherPayment`, the maker coin and the claim. A claim that the look
>    finds in the chain, or that a node holds already, is a success too. An
>    error says which of these cases it is:
>    - the send failed, with the kind of the failure and the time of the
>      next try;
>    - the look had no agreed answer and nothing was sent, with the fix of
>      the notes under R100 item 9;
>    - the state of the kept claim could not be read and nothing was signed,
>      with the time from which a new claim can be signed;
>    - a refund by the maker is seen and not confirmed;
>    - the maker's refund is confirmed;
>    - no end of the try within the bound of R39.5.5. The run goes on, and
>      the outcome is not known yet;
>    - the node is stopping;
>    - the run was interrupted. The node starts it again by itself.
>
>    No text holds a server address, URL, host, text of a node or raw
>    transaction. A caller that goes away changes nothing for the run.
> 6. *The other members and methods.*
>    - The guard of R104 is taken before the saved swap is read and held
>      while the call waits.
>    - With `use_recorded_tx` the call is refused: the run handles its
>      recorded claims itself (item 6 of the note above).
>    - The preview of R116 answers `would_send` with `SpentOtherPayment` and
>      the maker coin while the send stage waits or tries. It says that a
>      call would start or join a try. It makes no look and wakes nothing. Once
>      the claim is sent it answers `would_refuse` with the text of the call.
>    - A failed try has the entry the run writes (item 9 of the note above).
>      The call adds none.
> 7. *The flag.* `recoverable` is also true for a taker swap that is not
>    finished, holds `claim_retry` and holds no claim. The saved swap holds
>    `claim_retry` from the third failed try on; a call works before that
>    too. A swap with the flag that does not run at the moment, for example
>    because a coin is not active, is refused by the call with the reason.
> 8. *Known limit.* A call does not bring forward the resend of a claim that
>    was mined and failed.
>
> No message between the two nodes changes and no event type is added. The
> reference was not checked for this note. Test row T75.

> **Status note (2026-12-18, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-15).** *Swaps that ended while the taker could not
> claim are opened again.* It replaces the third known limit of item 12 of
> the first status note of 2026-12-17 above. A legacy taker swap that ended
> before that note, or that ended on a refund of the maker that the node
> saw confirmed, is looked at again by the node, and claimed when the maker
> payment is still unspent.
>
> 1. *Which saved swaps.* At start-up the node reads its saved swaps as R6
>    states. A finished legacy taker swap is a candidate when all of these
>    hold:
>    - its events hold `TakerPaymentSpent` and no refund of the taker
>      payment;
>    - its last two events are `MakerPaymentSpendFailed` and `Finished`, and
>      it holds no claim (`MakerPaymentSpent` or
>      `MakerPaymentSpentByWatcher`); or its last two events are
>      `MakerPaymentSpendConfirmFailed` and `Finished`, and it holds the
>      claim;
>    - the maker payment locktime is at most 30 days ago;
>    - the saved swap holds no `maker_payment_settled` (item 5).
>
>    A swap that the start-up skips for its coin is skipped here too.
>    Finding the candidates makes no read of a chain and needs no coin, so
>    the start of the other swaps is not delayed.
> 2. *Waiting for the coins.* A candidate waits until both of its coins are
>    enabled. Its coins are not named by `coins_needed_for_kick_start`. One
>    log line per candidate names the swap and the two coins. A candidate
>    without its coins holds up no other one.
> 3. *The check.* The node checks one candidate at a time in one background
>    task. For one check it holds the swap lock (R5) and the guard of R104,
>    and gives both back at its end. It reads the saved swap again, checks
>    the conditions of item 1 again, checks that the wallet's keys fit the
>    swap as a resume does, and looks at the maker payment (R137 item 1).
>    When the lock is lost during the look, nothing is written. While a check
>    runs, `recover_funds_of_swap` for that swap answers that an attempt is
>    running (R104).
> 4. *The outcomes.*
>    - *Unspent:* the node removes the last event `Finished` from the saved
>      swap in one write and hands the swap to the start of R6. By R7 it
>      resumes at its claim: after `MakerPaymentSpendFailed` in the send
>      stage, after `MakerPaymentSpendConfirmFailed` in the confirm stage
>      with its recorded claim. From then on it claims by the first status
>      note of 2026-12-17 above, and the call of the second status note of
>      that date starts a try in it. Between the end of the check and the
>      start of the run the call refuses the swap as not finished.
>    - *Unspent, and worth no more than the normal claim fee and the dust
>      limit of the coin:* one warning, and the swap stays as it is. The two
>      are compared only when the claim fee is paid in the coin of the
>      payment. A token payment is opened without the comparison.
>    - *Spent or refunded, and final* (item 5 of the first status note of
>      2026-12-17, for a spend as for a refund): the saved swap gets
>      `maker_payment_settled` (item 5). No event is added or removed. A
>      claim is first written to the recovery record (item 7).
>    - *Keys that do not fit:* one warning, and the swap stays as it is.
>    - *Spent or refunded and not final, no agreed answer, a lock or guard
>      that another task holds, or a claim fee that cannot be read:* the swap
>      stays as it is, and the node checks it again after 15 minutes while it
>      runs. A candidate that waits holds neither the lock nor the guard.
>
>    A stop of the node before the write of an outcome leaves the finished
>    swap, and the next start checks it again. A stop after the removal of
>    `Finished` leaves a swap that is not finished, and the next start
>    resumes it.
> 5. *`maker_payment_settled`.* An optional member of the saved taker swap:
>    `result` (`claimed` or `refunded`) and `at` (milliseconds since the
>    epoch). It says that the end of the maker payment is final and that the
>    node does not look at the swap again. Besides item 4, a taker run saves
>    it with `refunded` in the same write as `MakerPaymentSpendFailed` or
>    `MakerPaymentSpendConfirmFailed`, which a run writes only after the
>    maker's refund is confirmed. A later `MakerPaymentSpent`,
>    `MakerPaymentSpentByWatcher` or `MakerPaymentSpendConfirmed` removes
>    it. `my_swap_status`, `my_recent_swaps` and `my_swap_recovery_status`
>    show it as part of the saved swap. The report to the network and the
>    node's own statistics do not hold it. It is no event, and a reader that
>    does not know it ignores it.
> 6. *The kept EVM claim.*
>    - In the send stage the kept claim is the newest claim entry on the
>      maker coin in the recovery record, of any origin, also one of
>      `recover_funds_of_swap`. The limit of five entries of item 9 of the
>      first status note of 2026-12-17 still counts the entries of the
>      swap's own run only.
>    - In the confirm stage the recorded claim stays the claim of the stage.
>      A claim entry of the recovery record is asked about as well when it is
>      another transaction and ended after the event that recorded the
>      claim. Before every new signature, also before a resend of R130, the
>      stage asks about it: while a node holds it, it becomes the claim of
>      the stage and nothing is signed; while its state cannot be read,
>      nothing is signed until the moment of item 6 of that note. A claim
>      that is mined and failed becomes the claim of the stage too, the next
>      read finds the failure, and its resend follows.
>    - A claim that another address signed (`MakerPaymentSpentByWatcher`, or
>      an entry made with another address of the wallet) is not judged by
>      the nonces of this wallet's address. While a node holds it, nothing is
>      signed; a claim that no node holds lets a new claim be signed after a
>      look that finds the payment unspent.
> 7. *`recovered_later`.* An optional member of the answers of
>    `my_swap_status`, `my_recent_swaps` and `my_swap_recovery_status`. In
>    the legacy answers it stands beside `recoverable`; in the versioned
>    answers it is a member of the data of the swap. It tells a client that a
>    swap that ended as failed got its funds later. It is computed when the
>    answer is built and is no part of the saved swap.
>    - Members: `action` (`SpentOtherPayment` or `RefundedMyPayment`, the
>      names of R39.5.4), `coin`, `tx_hash`, `timestamp` (when the
>      transaction was accepted or found) and `confirmed_at` (when the node
>      saw it final); both times in milliseconds since the epoch.
>      `confirmed_at` is absent when the node has not seen that.
>    - Source: the recovery record. An entry gets the optional member
>      `confirmed_at`. When the confirm stage of a swap that holds a failure
>      event, or the check of item 4, finds a claim final, the node writes
>      the transaction that is final: an entry with that transaction becomes
>      `found` with `confirmed_at` and without `error`, and keeps its origin;
>      otherwise an entry of origin `swap` is added. A second write of the
>      same claim changes nothing. The entry is written before the event or
>      the member that ends the swap.
>    - Present for a finished legacy swap of either role whose `is_success`
>      is false and whose record has such an entry; absent in every other
>      case. The claim entries of a taker swap whose `maker_payment_settled`
>      says `refunded` are not used. Of the rest the newest entry with
>      `confirmed_at` is taken, otherwise the newest accepted or found one.
>    - `active_swaps`, the answer of `recover_funds_of_swap` (R39.5.4), the
>      report to the network, the statistics and the event stream do not
>      hold it. When the recovery record cannot be read, `my_swap_status`
>      and `my_recent_swaps` leave the member out, log one line and answer;
>      `my_swap_recovery_status` answers as R102 item 6 states.
> 8. *The flag.* `recoverable` of a taker swap is false while the saved swap
>    holds `maker_payment_settled`. Without the member the rules of R135 and
>    of item 7 of the second status note of 2026-12-17 hold.
> 9. *Unchanged.* The failure event stays in the swap, so `is_success` stays
>    false after a late claim. The run ends with its normal report, and the
>    row of the swap in the statistics stays a failed one. The browser build
>    behaves the same.
> 10. *Known limits.*
>     - A swap whose maker payment locktime passed more than 30 days before
>       the start is not looked at.
>     - `maker_payment_settled` records only what happened to the maker
>       payment. When the maker's spend of the taker payment never got into
>       the chain, the taker payment can be unspent, and `recoverable` is
>       false for that swap although the text of its failure event names the
>       unspent taker payment.
>
> No message between the two nodes changes and no event type is added. The
> reference was not checked for this note. Test row T78.

> **Status note (2026-12-18, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-18).** *The taker refunds its payment when the
> maker's refund is confirmed and the taker payment is unspent.* A legacy
> taker swap whose record holds `TakerPaymentSpent` can have a taker
> payment that is still unspent: the maker's spend of it never got into the
> chain. Once the maker's refund of the maker payment is confirmed, the
> maker payment cannot be claimed any more, and the taker refunds its own
> payment.
>
> 1. *The end of the claim stages.* Where a claim stage ends on the maker's
>    confirmed refund (item 5 of the first status note of 2026-12-17), it
>    looks at the taker payment once. Spent, or a swap that holds no taker
>    payment: the stage ends as before. Unspent, a refund already on the
>    chain, or a look without an answer: the same failure event, with the
>    clause of that item only for unspent, and then `STAGE-REFUND-PREPARE`
>    in place of `STAGE-FINISH`.
> 2. *An exception to R132.* A swap whose saved swap holds
>    `maker_payment_settled` with `refunded` (item 5 of the status note of
>    2026-12-18 above), or whose claim stage ended by item 1 in the same
>    run, is not handed back to the claim stages: its refund stages run, in
>    the running swap and after a resume. The failure events alone never
>    make the exception. A swap with `claimed`, or without the member, keeps
>    R132 in full.
> 3. *The looks of the refund stages* (R31a and its status note of
>    2026-11-23) are made in such a swap although the record holds
>    `TakerPaymentSpent`. A spend of the taker payment that a look finds
>    ends the stages only when the secret read from it matches the swap's
>    secret hash, whether the coin's own search or the search on every
>    server found it (R100 item 3): no event is written, one log line names
>    the spend, and the swap finishes. No second `TakerPaymentSpent` is
>    written and no claim follows. A spend whose secret cannot be read is
>    handled as R31a and its status note of 2026-11-23 state for the coin's
>    own search: the look is undetermined when the read behind it was, and
>    otherwise the refund goes on. A refund already on the chain, and a look
>    without an answer, are handled as R31a and its status notes state. The
>    rest of the refund stages is unchanged.
> 4. *Finished swaps.* Where the check of item 4 of the status note of
>    2026-12-18 above finds the maker payment refunded and final, it also
>    looks at the taker payment. Unspent, or a refund already on the chain:
>    the saved swap gets `maker_payment_settled` with `refunded` and loses
>    `Finished` in one write, and the swap resumes into its refund stages by
>    item 2. The comparison of the claim fee with the payment does not
>    apply. Spent: the member is saved as before. No answer: nothing is
>    written, and the swap is checked again after 15 minutes. The line that
>    names a candidate at the start names both payments.
> 5. *The flag and the call.* `recoverable` of a taker swap with
>    `maker_payment_settled` `refunded` is true when the record holds
>    `TakerPaymentRefundFailed` and no refund of the taker payment, and false
>    otherwise. For such a swap `recover_funds_of_swap` does not claim. It
>    looks at the taker payment and refunds it (`RefundedMyPayment`) as for
>    any taker refund. It refuses on a found spend with a text that names
>    it. A refund already on the chain gets the error that names it, or the
>    answer of R117 item 3. The preview of R116 answers the same way. For
>    these swaps this replaces item 8 and the second known limit of item 10
>    of the status note of 2026-12-18 above.
> 6. *Known limits.*
>    - When the first look said that the taker payment is unspent and the
>      refund stages later find a spend, the text of the failure event still
>      says unspent; only the log names the spend.
>    - In the run whose claim stage ended by item 1, a call of
>      `recover_funds_of_swap` during the refund stages answers that the
>      swap is finishing. After a restart it answers as for any swap that is
>      not finished.
>
> No message between the two nodes changes and no event type is added. The
> reference was not checked for this note. Test row T79.

> **Status note (2026-12-19, Reloaded-original, clean side; maintainer's
> decision of 2026-12-18).** *A legacy swap's own claim is confirmed at the
> swap's own count.* A swap records its own claim as confirmed only when
> the claim has the swap's confirmation setting for the coin it claims: the
> maker's claim of the taker payment at the taker-coin setting, the taker's
> claim of the maker payment at the maker-coin setting.
>
> 1. *The maker's confirm stage (R133).* The stage reads the current claim
>    for the taker-coin setting. A setting of zero needs no read, as
>    before. A read that ends with fewer confirmations, also after a chain
>    reorganization took some away, is not a failure and leads to no
>    resend: the stage reads again until its cut-off, and at the cut-off
>    item 3 of R133 applies. A claim that a look adopted is read for the
>    same count.
> 2. *The maker's look after the claim step (R82).* A spend of the taker
>    payment by the maker's claim is recorded (`TakerPaymentSpent` when the
>    record does not hold it, then `TakerPaymentSpendConfirmed`) only when
>    it has the taker-coin setting, and at least one confirmation. With
>    fewer it is a spend found but not confirmed (R82 item 3): the refund is
>    held, the look is repeated, and at the deadline the failed-refund text
>    says that the claim is found but not confirmed.
> 3. *The taker's confirm stage (R128 item 1).* It already reads for the
>    maker-coin setting; a test now pins it. Unchanged.
> 4. *The check of finished swaps at start-up (item 4 of the first status
>    note of 2026-12-18 above).* A found claim of the maker payment is final
>    only with the maker-coin setting, and at least one confirmation. With a
>    setting of one the check reads as before. With a higher setting it
>    reads the claim's confirmations on every coin family, within the bound
>    of its other reads. With fewer confirmations, or a read that fails,
>    nothing is written, and the swap is checked again in the next round. A
>    found refund is final as before.
> 5. *Unchanged.* The looks that only decide whether a refund may go ahead
>    (R31a, R82 for holding the refund, R83, R84) keep their one
>    confirmation and record nothing as confirmed. No notarization is
>    required. The rebuild of a maker record from the taker's record
>    (`recreate_swap_data`) reads no chain and is not changed.
> 6. *Impact.* A swap ends only when its claim has as many confirmations as
>    the swap waits for on the payment it claims. On a coin with a setting
>    above one, a swap shows as running for longer.
> 7. *Known limit.* When the maker's look of item 2 reaches the refund
>    deadline while its claim is mined but below the count, the swap ends
>    with `MakerPaymentRefundFailed`, where before it recorded the claim as
>    confirmed. Nothing later corrects that record: the maker has no check
>    of finished swaps at start-up, so the swap stays shown as failed
>    although its claim is in.
>
> No message between the two nodes changes and no event type is added. The
> reference was not checked for this note. Test row T80.

> **Status note (2026-12-20, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-18 and 2026-12-19).** *The recovery of a finished
> swap looks at its confirmed claim again.* `recover_funds_of_swap` no
> longer refuses a legacy swap whose record holds its own confirmed claim
> before a look at the chain: the maker's record with the spend of the
> taker payment and its confirmation (R75 item 1), the taker's record with
> `MakerPaymentSpendConfirmed` (R135 item 3). A claim recorded as
> confirmed can be gone later, after a chain reorganization or on a record
> rebuilt without a chain read. Every other record is answered as before.
>
> 1. *The look.* The call looks at the payment the claim spends (the maker:
>    the taker payment; the taker: the maker payment) with the look of the
>    claim stages (R134), bounded at 120 s. A spend counts as the claim
>    only when it carries the swap's secret. It answers:
>    - the claim found with the swap's own count (the status note of
>      2026-12-19 above): the call refuses with the text of before;
>    - the claim found below the count, or its read fails: the call refuses
>      with a text that the claim is found and not confirmed yet;
>    - nothing found, as an agreed answer: the claim is sent again (item 2);
>    - the counterparty's refund of that payment, final: the node's own
>      payment may be refunded (item 3); found but not final: the call
>      refuses;
>    - a spend without the swap's secret, a refund shown without its
>      transaction (the status note of 2026-12-19 after R118), a look that
>      fails or cannot decide: the call refuses with a text that the state
>      of the payment could not be determined.
>
>    A refusal builds nothing and changes nothing (R76).
> 2. *The claim sent again* (`SpentOtherPayment`, on the coin of the
>    claimed payment). Its secret is the swap's own when it matches the
>    swap's secret hash, otherwise the one the recorded claim carries; a
>    maker record rebuilt from the taker's record holds no secret of its
>    own. Without either the call refuses. On a coin whose claim is a
>    UTXO-based transaction the recorded claim's bytes are broadcast first:
>    - taken, or a node that answers that it holds them already: the answer
>      names that transaction;
>    - refused because an input is spent, missing or in conflict on that
>      node: the call refuses, and a later call looks again;
>    - refused for any other reason, such as the fee, or bytes that cannot
>      be read: a new claim is built.
>
>    On the other coins a new claim is built. A new claim is the ordinary
>    send, with the normal gas limit, not the capped one of R135 item 4.
>    R114 to R118 apply to the broadcast of the recorded bytes and to the
>    new claim: the record is written before the broadcast, the preview
>    (R116) stops there with `would_send`, and a failed send is recorded.
>    After a look that found nothing, R117 item 3 answers only for the
>    broadcast of this call: a recorded claim that never got into the chain
>    is broadcast again or replaced, never only named.
> 3. *The own payment refunded.* The maker's look counts the taker's refund
>    with one confirmation, as R83 reads it; the maker payment is then
>    refunded as R83 item 1 states. The taker's look counts the maker's
>    refund by the rule of the claim stages (item 5 of the first status note
>    of 2026-12-17 above); the taker payment is then refunded by the refund
>    of the second status note of 2026-12-18 above, item 5, on the finding
>    of this look alone: the member `maker_payment_settled` and the event
>    `TakerPaymentRefundFailed` are not needed. That refund looks at the
>    taker payment first and refuses on a spend that carries the swap's
>    secret.
> 4. *The preview.* With `include_recovery_preview` (R116) each case of
>    item 1 gives the answer of the call, and nothing is sent.
> 5. *Unchanged.* No event is written, and the flag of such a record stays
>    false: it is derived from the record and a look needs a chain. The
>    call keeps the mark of a running recovery (R104); the check of
>    finished swaps at start-up takes the same mark and selects other
>    records. The run of a swap, its events and swaps of the second
>    protocol version are not changed.
>
> No message between the two nodes changes and no event type is added. The
> reference was not checked for this note. Test row T84.

> **Status note (2026-12-20, second, Reloaded-original, clean side).** *A
> node whose own payment is refunded does not claim the counterparty's
> payment.* Where the status note of 2026-12-20 above sends the claim again
> (its item 2), the call first reads the node's own payment once (the
> maker: the maker payment; the taker: the taker payment), with the coin's
> spend search of its own payment, bounded at 120 s, on every coin family.
> The read uses the HTLC keys the record holds, as the node's own refund
> does; a payment that these keys do not rebuild reads as unspent, and the
> claim then goes on as before this note.
>
> 1. Unspent, or spent by the counterparty: the claim is sent as that note
>    states.
> 2. Refunded, with its transaction or shown refunded without it (the status
>    note of 2026-12-19 after R118): the call refuses with a text that the
>    own payment is refunded on that coin and that no claim is sent.
> 3. A read that fails or does not finish: the call refuses with a text that
>    the state of the own payment could not be determined, to be called again
>    later or on another server. When the bound of the whole call ends first,
>    the call ends with its usual deadline error.
>
> In each refusal nothing is built and nothing changes (R76); the preview
> (R116) answers `would_refuse`. The other cases of item 1 of that note make
> no read of the own payment. No message between the two nodes changes and
> no event type is added. The reference was not checked for this note. Test
> row T84a.

> **Status note (2026-12-20, third, Reloaded-original, clean side;
> maintainer's decisions of 2026-12-19 and 2026-12-21).** *The fee of a
> pending claim is raised on EVM coins.* While a legacy swap waits for its
> own claim to be mined (the maker's stage of R133, the taker's stage of
> R128) on an EVM coin or one of its tokens, the claim gets a replacement
> with a higher fee under the same nonce. TRON and every other family keep
> their behavior.
>
> 1. *When.* From the send of the claim to the counterparty's refund time
>    (the maker: the taker payment's lock time; the taker: the maker
>    payment's lock time), the first raise comes 600 s after the send while
>    the stage is in the first half of that time, then every 600 s; in the
>    second half every 180 s, also for a claim sent there. Raising stops
>    when a variant of the claim is mined, at the cap (item 4), and for good
>    at the stage's end. The maker's reads on these coins end at the next
>    raise or look time, as the taker's already do and as R138 does on
>    UTXO-based coins.
> 2. *The look first.* Before each raise the stage looks at the payment as
>    R130 item 2 does. A spend with the swap's secret, also by an older
>    variant, is adopted as the claim and raising stops; a refund ends the
>    stage as before; a look without an answer sends nothing that time.
> 3. *The replacement.* Under the address's nonce lock the variants of this
>    run are read by hash:
>    - a variant read as mined: nothing is sent that time; the next look
>      adopts it, or R130 sends a failed one again;
>    - a variant known to a node and not mined, at nonce N: the same claim
>      (same call, secret, key, value, gas limit and transaction type) is
>      signed again at N, with each fee field raised by at least 10 %,
>      rounded up, and to at least the coin's current fee;
>    - no variant known: when the address's pending nonce count is past N,
>      another transaction may hold N, and a new claim goes out through the
>      ordinary send with a new nonce; otherwise the send at N is a plain
>      send.
>
>    A node that holds the bytes already counts as a send. A refusal for
>    the fee sends nothing, and the next raise starts from the refused fee;
>    a refusal for a nonce that is too low sends nothing. A new claim at a
>    new nonce can still lose to a late variant at N, then it fails and
>    pays its fee.
> 4. *The cap.* The largest fee a variant can cost (its gas limit times its
>    gas price or fee cap) never exceeds 10 % of the claimed value on the
>    platform coin. For a token (maintainer's decision of 2026-12-21) it
>    never exceeds four times the largest fee of the claim's first variant:
>    the claim the swap's events record, or, after a resend of R130 in the
>    same run, that resend. The token's coin setting `claim_fee_raise_cap`,
>    in units of the platform coin and read from the token's own entry,
>    replaces that cap; 0 means no raise, and a malformed value refuses the
>    token's activation. When the current fee is more than four times the
>    first variant's, already the first raise is above the default cap; the
>    setting is the way to allow raises for such a token. A raise above the
>    cap is not sent: one warning names the swap and the coin, no further
>    raise is made in that run, and the looks go on.
> 5. *Which transaction counts.* The count of the status note of 2026-12-19
>    above is read only on the variant that the look adopted. A chain
>    reorganization that removes it before the count sends the stage back
>    to waiting, and raising may resume.
> 6. *Trace.* A replacement writes no event (R130 item 5). Each variant of
>    the claim that the run sends on such a coin (a raise, a new claim of
>    item 3 or for another reason, a resend of R130) is written to the
>    swap's recovery record as an accepted entry of origin `swap`; up to 40
>    such entries are kept per swap, the oldest giving way.
>    `my_swap_recovery_status` lists them. The taker's limit of five entries
>    for failed claim sends counts failed sends only. After a restart the
>    stage starts from the newest variant of the record, and the look
>    adopts an older one that was mined.
>
> No message between the two nodes changes and no event type is added. The
> reference was not checked for this note. Test row T86.

> **Status note (2026-12-21, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-19 and 2026-12-21).** *The fee of a pending claim
> is raised on UTXO-based coins that are marked for it.* The third status
> note of 2026-12-20 above applies to such a coin with the following items;
> on every other UTXO-based coin nothing changes.
>
> 1. *Which coins.* A UTXO coin entry may carry the setting
>    `claim_replaceable`, a JSON boolean; absent or `null` means false, and
>    any other value refuses the coin's activation. `true` refuses the
>    activation of KMD, whose claim carries a lock time for its interest,
>    and of a coin of the BCH protocol type. The setting acts only on the
>    claims built by the common UTXO claim path (the standard UTXO coins and
>    QTUM as a UTXO coin); z-coins, SLP tokens and QRC20 tokens build their
>    claims elsewhere and are not changed. No coins file entry is changed.
> 2. *The claim.* On a coin with the setting every claim of a legacy swap
>    (the first one, the resend of R130, a new claim after a refused fee,
>    the claim of the manual recovery, and every replacement) carries the
>    input sequence `0xfffffffd`, which signals replaceability (BIP 125),
>    and the lock time 0. The claim branch of the HTLC script has no time
>    lock, so the counterparty validates nothing new. Refunds and payments
>    keep the final sequence and their lock time.
> 3. *The replacement.* It spends the same payment output with the same
>    script data, key, sequence and lock time 0, to the same single output
>    of the node's address; only the output value is lower. Its fee is the
>    largest of: the base raised by 10 %, rounded up; the base plus the
>    coin's minimum relay rate (1 base unit per byte where the coin has
>    none) for the replacement's size (BIP 125 rule 4); the coin's current
>    fee for that size; and the minimum a node named when it last refused a
>    replacement or a broadcast of R138 for the fee. The base is the
>    largest fee among the swap's variants, or the fee of a refused
>    replacement, whichever is larger. The size is taken with the longest
>    signature.
> 4. *The cap.* A replacement never pays more than 10 % of the value of the
>    payment output, and its output never falls below the coin's dust
>    limit (maintainer's decision of 2026-12-21). When the fee of item 3 is
>    above that, one replacement at exactly the cap is sent, if the cap is
>    enough: it covers a named minimum, and it also covers the base plus
>    the rule-4 fee, or, while the backend holds no variant, is above the
>    base. Otherwise nothing is sent and one warning per run names the swap
>    and the coin. Raising does not end: each later raise computes the fee
>    anew, without the earlier refusals, so that the claim follows when the
>    fees fall. The first claim of a swap is built as before; this cap does
>    not apply to it.
> 5. *The claim's output spent first.* After the look and before each
>    raise the output of every variant of this run is checked. When the
>    node's record of recently spent outputs shows one spent, nothing is
>    sent and raising ends for the run with one info line: the transaction
>    that spends it carries the claim. When the backend holds a variant and
>    does not list its output as unspent, nothing is sent that time; the
>    two answers can come from different servers, so the next raise checks
>    again. The absence of the output of a variant that the backend does
>    not hold proves nothing. An answer that cannot be read sends nothing
>    that time. The node's record stays locked from its check until the
>    broadcast is answered, so that no send of the node takes the output in
>    between.
> 6. *Answers of the node.* Taken, or already known: sent. A refusal for
>    the fee that names a higher minimum: one more replacement at once that
>    pays it, under the same cap, unless the coin's retry for the node's
>    minimum is off; a second refusal, or one without a minimum, waits for
>    the next raise. Missing or spent inputs: nothing more is sent, the
>    next look decides. A pending claim that does not signal
>    replaceability (sent before the setting was on), or a held spend of
>    the payment output with this swap's key that is not of the claim's
>    shape, is not replaced: raising ends for the run with one info line.
>    Any other answer: nothing more is sent.
> 7. *The look.* On these coins the look also sees a claim that is not
>    mined. A spend with the swap's secret that is not mined is kept as a
>    variant of the claim and the raise goes on; raising stops when a
>    variant of the claim has a confirmation. A refund ends the stage as
>    before.
> 8. *R138 and the raise.* When a raise is due after a look that agreed on
>    the payment, it runs in the place of the broadcast of R138; between
>    raises R138 broadcasts the newest variant, and a read ends at the
>    earlier of the two times. When the raise broadcast nothing, the
>    broadcast of R138 follows at its own pace. The taker's broadcast also
>    follows a look without an agreed answer, as R138 has it, and nothing
>    is replaced then. When the servers refuse the taker's broadcast for
>    the fee, the claim is replaced as in item 3, not built anew. This
>    holds also after raising has ended for the run, with one attempt per
>    refused broadcast and every check above; a broadcast that followed a
>    raise in the same step only records the minimum the node named.
>    The maker's refused broadcast also only records that minimum, for the
>    next raise; after raising has ended the maker sends no replacement.
>
> The trace and the restart are those of item 6 of the third status note
> of 2026-12-20. No message between the two nodes changes and no event type
> is added. The reference was not checked for this note. Test row T87.

> **Status note (2026-12-23, Reloaded-original, clean side; maintainer's
> decision of 2026-12-23).** *The cap of an EVM raise does not end the
> raising.* Item 4 of the third status note of 2026-12-20 above holds with
> the following change to its last sentence; the cap itself is unchanged.
>
> 1. *At the cap.* When the fee of item 3 there would make a replacement
>    cost more than the cap, one replacement with the fee at exactly the
>    cap is signed at the same nonce: the gas price, or the fee cap of a
>    type-2 transaction, is the cap divided by the gas limit, rounded down,
>    and a type-2 tip is not above that fee cap. It is sent only when each
>    of its fee fields is still at least 10 % above the same field of the
>    pending variant, or of the refused fee after a refusal for the fee;
>    it need not reach the current fee. Otherwise nothing is sent. No
>    replacement costs more than the cap.
> 2. *Raising goes on.* Reaching the cap no longer ends the raises of the
>    run: each later raise reads and computes everything anew, and after a
>    raise that sends nothing at the cap the next one starts again from
>    the pending variant, without the earlier refused fee. The looks go on
>    as before, and the warning of the cap is written once per run. A
>    replacement at the cap that the nodes refused for its fee is sent
>    again on every second raise: the raise after the refusal finds no fee
>    a step above the refused one and sends nothing. Once a replacement at
>    the cap is held, later raises send nothing new.
> 3. *The log.* The info line of a replacement at the cap ends with "at
>    the cap of the coin".
>
> A new claim at another nonce (item 3 there) is sent through the ordinary
> send, as before, and this cap does not apply to it, as on UTXO-based
> coins. TRON coins, and a token whose `claim_fee_raise_cap` is 0, still
> raise nothing. No message between the two nodes changes and no event type
> is added. The reference was not checked for this note. Test row T86,
> addition of 2026-12-23.

> **Status note (2026-12-29, Reloaded-original, clean side; maintainer's
> decision of 2026-12-29).** *A refusal of the signature type is named,
> with a hint to the coins file.* A UTXO node that refuses a transaction
> for its signatures says so in its answer, and an Electrum server passes
> that answer on inside its own error text, which can also hold the whole
> transaction. Reloaded keeps no server text in what it shows, so the user
> learned only that the send ended with an error. This note adds a fixed
> phrase for these refusals. No existing sentence changes.
>
> 1. *Which answers.* The text of a node's or a server's refusal of a
>    broadcast is matched, ignoring case, against two groups:
>    - *the signature type:* `old-style-sig-fork-id` or
>      `new-style-sig-fork-id`, which a node with a change of the
>      signature hash at a height gives for a transaction signed for the
>      other side of that height;
>    - *a signature:* `mandatory-script-verify-flag-failed (` or
>      `non-mandatory-script-verify-flag (` followed at once by one of
>      the script errors of a failed signature check: "Script evaluated
>      without error but finished with a false/empty top stack element",
>      "Script failed an OP_CHECKSIGVERIFY operation", "Script failed an
>      OP_CHECKMULTISIGVERIFY operation", "Signature must be zero for
>      failed CHECK(MULTI)SIG operation", "Signature hash type missing or
>      not understood", "Signature must use SIGHASH_FORKID" or "Illegal
>      use of SIGHASH_FORKID".
>
>    The texts are those of the node software of the Bitcoin family as
>    Rincoin 1.2.x has them; the last two are those of a node that
>    requires a fork identifier in the signature hash. Any other refusal
>    keeps the text it has now.
> 2. *The phrases.* `<TICKER>` is the coin that sent the transaction.
>    - the signature type: "the node refused the signature type of the
>      transaction; check fork_id and signature_version of <TICKER> in
>      the coins file";
>    - a signature: "the node refused a signature of the transaction; if
>      <TICKER> needs another signature type, check fork_id and
>      signature_version of <TICKER> in the coins file".
>
>    A phrase holds no other part of the refusal: no text of a node or a
>    server, no address and no transaction.
> 3. *Where.* For every send of a legacy swap that broadcasts a
>    transaction the swap signed: the two payments, the taker fee, both
>    claims and both refunds, followed (R140) or not.
>    - The stored text of the step's failure event gets the phrase, before
>      the send's error that it holds now. The taker's claim writes no
>      such event (R145); the text of its entry in the record file (R118)
>      gets the phrase in the same way.
>    - The answer of `recover_funds_of_swap` that names the last error of
>      the claim's tries (ch.38 R38.6.6o, item 10) gives the phrase as
>      that error, in the place of "the send ended with an error after
>      the claim was signed" or "the send of the claim ended with an
>      error". When the error also holds a refusal for the fee, for
>      example a send whose retry at the node's minimum fee was then
>      refused for its signatures, the phrase comes first and the kind
>      for the fee follows it: the user learns first what to change
>      before the next try (the maintainer's decision of 2026-12-29). Any
>      other answer of it that gives the kind of a send's error gives the
>      phrase in the same way.
>    - One line at the error level for each refused broadcast, with the
>      swap, the role, the coin, the step and the phrase.
>
>    A broadcast again of a transaction already sent once, and the fee
>    raise of a claim that was already sent, are not covered by this
>    note.
> 4. *Kept as it was.* The refusal is still a refusal of every asked node
>    where it is one, so R142 item 3 and the tries of R145 and ch.38 go on
>    as before. The phrase changes no event type and no stage, and no
>    message between the two nodes.
>
> The reference was not checked for this note. Test row T91.

> **Status note (2026-12-30, Reloaded-original, clean side).** *The
> signature refusal of a broadcast again and of a fee raise.* The note of
> 2026-12-29 above left out two kinds of broadcast. This note adds them,
> with the same two groups (its item 1) and the same two phrases (its
> item 2). No existing sentence changes, except R138 item 3 as item 1
> below says.
>
> 1. *A broadcast again of the same bytes.* The broadcasts of R138 in the
>    claim stage of both roles, and the broadcast of the recorded claim in
>    the recovery of a finished swap, that the servers refuse with a
>    refusal of one of the two groups write one line at the error level
>    with the swap, the role, the coin, the step "claim broadcast" and the
>    phrase. Apart from that line the outcome still changes nothing: R138
>    item 3 otherwise stays as it is, the debug line stays, and no event,
>    no entry of the record file and no try changes.
> 2. *A fee raise.* When the servers refuse a replacement of the claim at
>    a raised fee (plan `legacy-claim-finality-and-fee-raise`, part 4)
>    with a refusal of one of the two groups, the answer of the coin says
>    so, with the group and with no text of a server, and the swap writes
>    one line at the error level as in item 1, with the step "claim fee
>    raise". The raise then goes on as after any other answer that did
>    not take the replacement: nothing was sent, and the next attempt
>    comes at its time. When the first replacement of an attempt was
>    refused for its fee and the one at the minimum the refusal named is
>    refused for its signatures, the line is written as well, and the
>    floor that the first refusal set stays for the next attempt. This
>    holds for a refusal that gives no other reason. A text that also
>    holds one of the other answers of a replacement (a refusal for the
>    fee, a pending claim that cannot be replaced, an input that is
>    missing or spent, or a node that holds the replacement already)
>    keeps that answer as before and writes no line; after a refusal for
>    the fee, the replacement at the minimum it named follows as before.
> 3. *How often.* In one run of the claim stage the line of a step is
>    written at the first such refusal only; the later ones of that step
>    give the debug lines they give now. A restart starts a new run. The
>    broadcasts of these steps come every few minutes until the claim is
>    in, so one line per refusal would repeat the same advice for hours.
>    The broadcast of the recorded claim in a recovery writes its line at
>    each call that is refused so (the maintainer's decision of
>    2026-12-30).
> 4. *The answer of `recover_funds_of_swap`.* When the text of a claim's
>    failure holds a refusal for the fee, a refusal of one of the two
>    groups and the marker of an undetermined answer, the kind for the
>    fee wins over the kind of an undetermined answer, as it does without
>    the refusal of the signatures, and the phrase comes first in it, as
>    item 3 of the note above says. No order of that answer changes.
>
> A send of a claim after one was mined and failed (R130), and a new claim
> at another nonce after a fee raise, are not covered by this note. The
> reference was not checked for this note. Test row T92.

> **Status note (2026-12-30, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-29 and 2026-12-30; plan `claim-care-by-chain-time`,
> step A1).** *A legacy swap's care of its own claim ends on a chain fact.*
> No sentence above is changed. Where R19, R128 to R133, R137, R138 or the
> fee raise notes above say otherwise for the points below, this note wins.
>
> 1. *The maker's ends.* `STAGE-CONFIRM-SPEND` (R133) has no cut-off by the
>    wall clock any more: the maker refund deadline of R18 no longer ends
>    it. It ends in one of four ways:
>    - *Confirmed*: R133 item 1, unchanged.
>    - *Lost*: a look at the taker payment finds the taker's refund of it
>      with the swap's taker-coin confirmation count, at least one; a
>      refund by the chain is final at once. The stage emits
>      `TakerPaymentSpendConfirmFailed` and `MakerPaymentWaitRefundStarted`,
>      and the refund chain follows with the look of R82, as R133 item 2
>      states. A refund below that count ends nothing.
>    - *Attempts used up*: the claim is mined and failed with no attempt
>      left in this run, as R133 item 2 states, unchanged; no claim is sent
>      after it.
>    - *30 days* after the swap's last lock time (the later of the two
>      payment lock times), by the wall clock:
>      `TakerPaymentSpendConfirmFailed` alone, then `STAGE-FINISH`. No
>      claim, refund or other send follows. The text opens with the fixed
>      phrase of R131 item 3 and says that `recover_funds_of_swap`
>      applies.
>
>    The look at the taker payment is made at the interval of R138 on every
>    coin, not only where R138 broadcasts, so a refund is seen on every
>    coin. A read that cannot be trusted ends nothing.
> 2. *The taker's ends.* The confirm stage (R128 to R131) keeps its ends.
>    It and the claim tries of R137 get the 30-day end of item 1:
>    `MakerPaymentSpendConfirmFailed` or `MakerPaymentSpendFailed`, then
>    `STAGE-FINISH`, with nothing looked at, sent or refunded, and a text
>    that says that `recover_funds_of_swap` applies.
> 3. *A resume after the 30-day end.* No resume sends anything after the
>    30-day end. The rule is read from the record and the clock, with no
>    new event:
>    - a maker record whose last event is `TakerPaymentSpendConfirmFailed`,
>      with no `MakerPaymentWaitRefundStarted` after it, resumed at or past
>      the limit, finishes without a refund attempt;
>    - a taker record whose last event is `MakerPaymentSpendConfirmFailed`
>      or `MakerPaymentSpendFailed`, resumed at or past the limit, finishes
>      and is not handed over to the claim stages of R132. A record whose
>      maker payment refund is confirmed (`maker_payment_settled` with
>      `refunded`) keeps the path of the second status note of 2026-12-18.
>
>    Before the limit both resume as before. A record of an earlier version
>    in those states, resumed past the limit, also finishes;
>    `recover_funds_of_swap` applies to it.
> 4. *The counterparty can refund.* Each round asks the claimed coin's
>    refund gate about the counterparty's payment, with that payment's lock
>    time (the maker: the taker payment; the taker: the maker payment),
>    through the new swap-trait method `can_refund_htlc_of_payment`. Its
>    default is the gate of the lock time, so only a Tendermint coin
>    answers differently (ch.18, status note of 2026-12-30). The answer
>    "can refund now" opens the race: one info line says that the
>    counterparty can now refund. A gate that cannot be read counts as "not
>    yet". The answer ends nothing.
> 5. *The pauses while the race is open.* While the race is open and the
>    claim is not confirmed, the pauses do not grow:
>    - the taker's claim tries (R137) come at most 5 minutes apart, without
>      the 15-minute and hourly steps; the quick tries after a failed try
>      stay;
>    - the taker's new claim after a mined failure, and its replacement of a
>      claim that is not read, come at most 600 s apart instead of hourly
>      (maintainer's decision of 2026-12-30);
>    - a look without an answer is followed by the same capped pause;
>    - the sending again of R138 stays at 600 s.
>
>    Before the race every pause stays as it was.
> 6. *The fee raise.* The raise of the note of 2026-12-23 above, and its
>    UTXO form, no longer stop at the stage's end time; they go on at the
>    pace of the second half until the care ends. The half point and the
>    first pace are unchanged. A raise also needs a new block of the
>    claimed coin (maintainer's decision of 2026-12-29):
>    - the baseline is the claimed coin's height read when the care starts
>      (the send of the first variant, or the resume after a restart), then
>      the height at each replacement that was sent;
>    - a raise that is due at a height that has not risen, or that cannot be
>      read, sends nothing, and the next raise time follows the schedule;
>    - when the baseline cannot be read at the start, the first due raise
>      that reads a height takes it as the baseline and sends nothing;
>    - a replacement after a refusal for its fee needs no new block.
>
>    The cap of the coin still ends no raise.
> 7. *The 30 days* are the limit the watcher and the one-host follow-up
>    already use, counted from the later of the two payment lock times.
>
> No message between the two nodes changes, no event type is added and the
> record's layout does not change. The reference was not checked for this
> note. Built in PR #782.

> **Status note (2026-12-31, Reloaded-original, clean side; plan
> `claim-care-by-chain-time`, step A2).** *The maker's resume past the
> 30-day end tells the ends apart.* The status note of 2026-12-30 just
> above is not changed. Its item 3 says that a maker record whose last
> event is `TakerPaymentSpendConfirmFailed`, with no
> `MakerPaymentWaitRefundStarted` after it, finishes without a refund
> attempt when it is resumed at or past the limit. That holds for the
> 30-day end and for every other text, the cut-off texts of earlier
> versions included. Two ends of item 1 of that note emit the refund
> events at once: *Lost* and *Attempts used up*. A record that stopped
> between the two events of one of those ends goes on, also past the
> limit, to the refund of the maker payment, as it does before the limit.
> The record's text tells the ends apart: the resume matches the two texts
> by the same constants the stage writes them with. The reference was not
> checked for this note. Built in PR #794.

> **Status note (2026-12-31, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-31).** *The claims of UTXO-based coins are always
> replaceable.* No sentence above is changed. Where the status note of
> 2026-12-21 above that starts "The fee of a pending claim is raised on
> UTXO-based coins that are marked for it" says otherwise for the points
> below, this note wins.
>
> 1. *No setting.* The coin setting `claim_replaceable` of its item 1 is
>    removed, with no opt-out. Items 2 to 4 of that note apply to every
>    coin of the common UTXO claim path (the standard UTXO coins and QTUM
>    as a UTXO coin) without a setting, except two coins whose claims stay
>    as they were without the setting, final and with no raise: KMD,
>    until a replaceable KMD claim has passed a regtest check, and a coin
>    of the BCH protocol type. z-coins, SLP tokens and QRC20 tokens are
>    not changed. The rule covers the claims the node sends itself; the
>    claim that a node prepares for a swap watcher to send (ch.09
>    §9.10A item 3) stays final.
> 2. *The former key.* A coin entry that still carries
>    `claim_replaceable`, with any value, activates as without it. The key
>    is ignored, and the activation writes one debug line that names it
>    and the coin. No value refuses an activation any more.
> 3. *A daemon that refuses replacements.* A refusal that says the pending
>    claim cannot be replaced, and a memory-pool conflict while the backend
>    holds a variant of the claim, with no input named as missing or
>    spent, end the raises of that claim for the run with one info line.
>    The node keeps no record of it: after a restart it tries once more.
>
> No message between the two nodes changes, no event type is added and the
> record's layout does not change. The reference was not checked for this
> note. Built in PR #797.

## 51.7 Bound Message Contract

**R41.** *Six message kinds, one envelope.* The legacy swap message
envelope MUST carry exactly six kinds, in this discriminant order:
`Negotiation` (negotiation data), `NegotiationReply` (negotiation data),
`Negotiated` (boolean), `TakerFee` (opaque payload), `MakerPayment`
(opaque payload), `TakerPayment` (opaque payload). The order is
wire-significant; a new kind is appended, never inserted, and no kind is
removed.

**R42.** *Direction and stage.* Each kind MUST be sent only in the stage
and direction below.

| Kind               | Direction        | Sent during                                     | Awaited during                                  |
|--------------------|------------------|-------------------------------------------------|-------------------------------------------------|
| `Negotiation`      | maker → taker    | maker `STAGE-NEGOTIATE`                         | taker `STAGE-NEGOTIATE` (first half)            |
| `NegotiationReply` | taker → maker    | taker `STAGE-NEGOTIATE` (second half)           | maker `STAGE-NEGOTIATE`                         |
| `Negotiated`       | maker → taker    | maker `STAGE-AWAIT-TAKER-FEE` (positive) or once at maker `STAGE-NEGOTIATE` refusal (negative) | taker `STAGE-NEGOTIATE` (second half) |
| `TakerFee`         | taker → maker    | taker `STAGE-AWAIT-MAKER-PAYMENT`               | maker `STAGE-AWAIT-TAKER-FEE`                   |
| `MakerPayment`     | maker → taker    | maker `STAGE-AWAIT-TAKER-PAYMENT`               | taker `STAGE-AWAIT-MAKER-PAYMENT`               |
| `TakerPayment`     | taker → maker    | taker `STAGE-AWAIT-TAKER-PAYMENT-SPEND`         | maker `STAGE-AWAIT-TAKER-PAYMENT`               |

Note that each side broadcasts its outgoing message during the stage in
which it awaits the *reply*, not during the stage that produced it. This
is what makes the repeat loop of R45 terminate naturally when the reply
arrives.

**R43.** *Signed envelope, pinned sender.* Every message MUST be
serialised, signed, and broadcast on the swap topic. On receipt the
runner MUST decode and verify the signature, then MUST accept the
message only if the recovered sender key equals the counterparty key
pinned when the swap's inbox was created. A message from any other
sender MUST be discarded without effect. Where the swap uses a
per-swap ephemeral signing key, that key signs; otherwise the node's
persistent key signs.

**R44.** *Single-slot inbox with take-on-read.* The per-swap inbox MUST
hold at most one payload per message kind, and reading a slot MUST clear
it. A later message of the same kind overwrites an unread earlier one.
The consequence, which implementations MUST preserve, is that the
repeated broadcasts of R45 are idempotent at the receiver and that a
message arriving before its awaiting stage begins is not lost.

**R45.** *Repeat-until-cancelled broadcast.* Outgoing messages other
than the negative acknowledgement MUST be broadcast on a repeating
interval, and the repeat MUST be cancelled as soon as the awaited reply
is received. The intervals are:

| Message                                       | Interval                        |
|-----------------------------------------------|---------------------------------|
| `Negotiation`, `NegotiationReply`             | negotiation budget ÷ 6 = 15 s   |
| `Negotiated` (positive)                       | fee budget ÷ 6 = 100 s          |
| `TakerFee`                                    | maker-payment budget ÷ 6 = 100 s |
| `MakerPayment`, `TakerPayment`                | 15 s (fixed)                    |
| Watcher message (watcher topic, chapter 09)   | 600 s (fixed)                   |

The fixed fifteen-second interval on the two payment messages is
deliberately shorter than a sixth of its budget so that a
mobile client that is foregrounded only briefly still transmits or
receives it.

**R46.** *Receive budgets.* Every receive MUST be bounded by a
per-stage budget plus a fixed ninety-second grace allowance added to
every budget, and MUST poll at one-second resolution. The stage budgets
are:

| Await                                            | Stage budget            | Total with grace |
|--------------------------------------------------|-------------------------|------------------|
| Negotiation message / reply / acknowledgement    | 90 s                    | 180 s            |
| Taker fee message (maker side)                   | 600 s                   | 690 s            |
| Maker payment message (taker side)               | 600 s                   | 690 s            |
| Taker payment message (maker side)               | ⅗ × lock duration       | + 90 s           |

**R47.** *Non-message waits.* Waits that are not message receives MUST
use their own deadlines and poll intervals: confirmation waits poll at
fifteen seconds against a stage-specific deadline (R17, R19, R28); the
taker's spend search polls at ten seconds until the taker payment
locktime (R30); refundability polling retries after thirty seconds on a
transient coin error (R18).

**R48.** *Terminal swap-status broadcast.* On termination (R4) each side
MUST load its own completed swap record, redact secret material from
it (the complete redaction set is R50A item 3), and broadcast it on the
swap topic as an unsigned JSON object with exactly two members: a
`method` member whose value is the fixed string `swapstatus`, and a
`data` member carrying the redacted record. This message is deliberately
*not* wrapped in the signed envelope of R43. R50A binds when the report
is made, for which swaps, what it contains, and what a receiver does
with it.

**R49.** *Receiver handling of the status broadcast.* A receiver that
fails to decode an incoming payload as the signed envelope of R43 MUST
attempt to decode it as the R48 status object, and on success MUST store
the record in its counterparty-statistics store. Only if both decodes
fail is the payload discarded. Implementations MUST retain this
two-attempt fallback: it is the only mechanism by which a node learns
its counterparty's terminal outcome.

**R50.** *Secret redaction is mandatory.* The redaction of R48 MUST
remove the maker's secret from the broadcast record. The record is
broadcast on a public topic; a maker that broadcasts an unredacted
record before its own spend confirms discloses the secret to any
observer. R50A item 3 binds the full set of fields the redaction
touches; the secret is the one whose omission is a loss of funds.

**R50A.** *The terminal status report: scope, content, redaction and
receiver storage.* (Authored by the KDF Spec Reader 2026-10-27 from the
rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A, identical at
both; **passed the KDF Dirty Gate on 2026-10-28**, see §51.16.) The broadcast of R48
is the legacy protocol's only report of a swap's outcome to the network,
and the counterparty-statistics store of R49 is populated from nothing
else. Its complete contract:

1. *When, and for which swaps.* The report MUST be made on **every**
   termination of a legacy maker or taker run loop (R4) — after the swap
   is marked finished and before the registry entry is released —
   whatever the terminal outcome: success, failure at any stage, refusal
   and abort alike. The report MUST be made for a swap in which either
   coin, or both, is a privacy (shielded) coin: there is **no**
   privacy-coin suppression at either reference row, so a node of either
   row publishes and expects to receive privacy-coin reports. Version-two swaps
   ([chapter 52](52-swap-v2-state-machine.md)) make no such report at
   either row. The report carries no netid logic and is identical on
   netid `8762` and `6133` (R69).
2. *What is published.* The `data` member of R48 is the node's complete
   persisted saved-swap record for the swap — the role-tagged record of
   [chapter 44](44-database-persistence-and-migrations.md) §44.8A with its
   identifiers, coins, amounts, GUI and daemon-version metadata, success
   and error vocabularies and full ordered event array — after the
   redaction of item 3 and nothing else is removed, added or renamed. A
   successful swap's record already carries the two fiat reference prices
   the node set on it at completion (both roles, both rows; chapter 42
   §42.6); a failed swap's record carries none; a receiver replaces
   whatever it finds with its own fetch (item 4). On a native build the
   node MUST first store the same redacted record in its own aggregate
   statistics store (item 5), then publish it; a browser build publishes
   without storing. A failure to load, store or publish
   the report MUST be logged and MUST NOT alter the termination sequence
   of R4.
3. *Redaction.* Exactly the following fields of the **start event's**
   payload (the first event of the record, type `Started` in both role
   vocabularies of chapter 44 R44.8A.3 / R44.8A.4) are altered; no other
   event and no other field is touched:
   - maker record: the maker's **secret** is replaced by the all-zero
     value of its 32-byte field (R50); the **taker's public key** field is
     replaced by the all-zero value of its fixed-width field;
   - taker record: the **maker's public key** field is replaced by the
     all-zero value of its fixed-width field;
   - both records: when the swap signed its peer-to-peer traffic with a
     per-swap ephemeral key (R43) — which is the case whenever the node's
     own coin in the swap is a privacy coin — the node's **own persistent
     public key** field is replaced by the all-zero value of its
     fixed-width 33-byte field; and, in every case, the **ephemeral key**
     field is emptied so that the published record carries no key
     material for it.
   Two consequences are the point of the design and MUST be preserved:
   each party's report identifies, by persistent key, **at most itself**,
   never its counterparty; and a privacy-coin party's report identifies
   neither party. The per-coin HTLC public keys and swap-contract
   addresses of the start event are not redacted (but see the
   code-quality finding below).
4. *What a receiver does.* A native-build node subscribed to the swap
   topic that receives a payload which is not the signed envelope of R43
   and decodes as the R48 object (R49) MUST fetch the current fiat
   reference prices of the two coins ([chapter 42](42-price-service-and-makerbot.md)
   §42.6), set them on the record, and store the record in the aggregate
   statistics store of item 5; a decode or storage failure is logged and
   the payload dropped. A browser build does not attempt the second
   decode and stores nothing. The report is unauthenticated (R48): the
   store is statistics, and nothing in the swap machines or the
   reservation rules of §51.8 MUST ever read it as a trust input.
5. *What the store keeps.* The aggregate statistics store is the
   `stats_swaps` table whose schema, index and migrations
   [chapter 44](44-database-persistence-and-migrations.md) §44.6 binds;
   this item binds only how a received or self-published record fills
   it. A record whose swap identifier is not yet present creates the row
   with the base and split-coin columns (ch. 44 §44.6.1, §44.6.3); a
   record whose identifier is present creates nothing. In both cases the
   optional columns are then updated from the record: the fiat price
   columns (§44.6.4) from the prices of item 4, the GUI and version
   columns (§44.6.6) from the record's metadata, and the two public-key
   columns (§44.6.5) **from the record's own role only** — a maker record
   supplies `maker_pubkey` from the maker's persistent key in its start
   event and never `taker_pubkey`; a taker record supplies `taker_pubkey`
   and never `maker_pubkey`. A swap's two key columns are therefore both
   filled only once both parties' reports have been received, and a
   privacy-coin party's column stays empty by item 3. The state-15
   backfill of ch. 44 R44.6.3 applies the same own-role derivation to
   historical records.

> **Reloaded divergence (2026-10-27).** Reloaded diverges on three points
> of R50A, the first by a decision the maintainer has since reversed in
> favor of parity. (i) *Suppression.* Reloaded still skips the report
> when either coin is a privacy coin
> (`mm2src/mm2_main/src/lp_swap/maker_swap.rs:2056` computes the
> condition and `:2117` gates the broadcast on it;
> `mm2src/mm2_main/src/lp_swap/taker_swap.rs:369` and `:419` likewise;
> the shielded coin answers the predicate at `mm2src/coins/z_coin.rs:2661`).
> The maintainer decided parity: **publish**, as item 1 binds. (ii)
> *Redaction set.* Reloaded's redaction
> (`mm2src/mm2_main/src/lp_swap/saved_swap.rs`, the redaction method)
> zeroes the maker's secret and empties the ephemeral key, and
> additionally empties two per-swap HTLC private-key fields that
> Reloaded's start-event payload carries and the reference's does not —
> those two removals are correct and MUST stay — but it leaves the
> counterparty's public key and the node's own persistent key in place,
> so a Reloaded report identifies both parties even for a privacy-coin
> swap. Item 3 binds the reference set on top of Reloaded's own two
> fields. (iii) *Key columns.* Reloaded's statistics fill
> (`mm2src/mm2_main/src/database/stats_swaps.rs`, the per-role key
> derivation) takes **both** parties' keys from each record — its own
> from the start event and the counterparty's from the negotiation
> event — and writes both columns from either role's report, which item
> 5 forbids; ch. 44 R44.6.3's backfill in Reloaded does the same. A Coder
> closing R50A changes the three together: remove the suppression, widen
> the redaction, and narrow the column fill to own-role, so that a
> published Reloaded record and a received reference record are stored
> by the same rule.

> **As built (2026-10-28, PR #108).** The three points above are closed:
> the report is made on every legacy termination with no privacy-coin
> condition; the redaction zeroes exactly the start-event fields of item
> 3 on top of Reloaded's two HTLC private-key fields (the negotiation
> event is untouched); the statistics fill and the state-15 backfill set
> only the record's own-role key column, and leave it unset (not an
> all-zero value) when the own key is zero or absent. Open: for a swap
> identifier that is already present, Reloaded sets the own-role key
> column only; the fiat price, GUI and version columns of item 5 are
> still not refreshed from the later report. State 15 is already applied
> on existing databases, so their stored key columns keep the old
> both-parties values until a later migration corrects them. Tests:
> T26–T28 in `mm2src/mm2_main/src/lp_swap/terminal_report_tests.rs`.

> **Code-quality finding (informative; trigger: a contradiction between
> two things read side by side).** At both reference rows the redaction
> of item 3 removes the counterparty's persistent public key from the
> start event, with the stated intent that a statistics node learn each
> party's key only from that party's own report. The same record's
> negotiation event (`Negotiated` in both role vocabularies of chapter 44
> R44.8A.3 / R44.8A.4) still carries the counterparty's negotiation
> payload, whose fields include the counterparty's **persistent public
> key itself** (the `persistent_pubkey` of R59) and its two per-coin HTLC
> public keys, so a receiver recovers the redacted key from the second
> event in the array. The redaction therefore achieves its attribution
> intent only when the swap failed before negotiation completed. R50A
> binds the reference set as-is for wire and storage parity. Proposed
> resolution for the maintainer, not a Coder: if attribution hygiene is
> wanted, extend item 3 to zero the counterparty's key fields of the
> negotiation event as well; because the record is unsigned and consumed
> only by statistics stores, the extension breaks no peer, but it should
> be adopted as a documented Reloaded-original divergence, not silently.

*Status note (2026-11-28, clean side; Reloaded-original; maintainer decision of
2026-11-28). The published report names no node in an error text.* It changes
no sentence above. It is a documented Reloaded-original divergence from item 2
("nothing else is removed") and from item 3 ("no other event and no other field
is touched") of R50A. Besides the redaction of item 3, the copy of the record
that a Reloaded node makes for the report is changed in one more way: in the
error text of every event that carries one, each name of a node is replaced by
the word `<node>`. A name of a node is a URL, an IPv4 address, an IPv6 address
in brackets, a dotted host name, or a name followed by a port. The text of an
undetermined swap read (R100) keeps its marker and the kind of the reason, and
the part that lists the nodes is dropped. The coin tickers, the source
positions that an error text carries and the rest of the text are kept. A
dotted word that is not a host name, such as the name of a method, is replaced
as well. The event types, their names, their order and every other member are
unchanged, so a receiver decodes and stores the report as before (R49). The
same copy is the one stored in the node's own statistics store (item 2). The
node's own saved swap record, its log and the answers about its own swaps
(`my_swap_status`, `my_recent_swaps`) are not changed and still name the node.

*Status note (2026-12-14, clean side; Reloaded-original; maintainer decisions
of 2026-12-12). A send-failure event names the transaction whose send
failed.* It changes no sentence above. Six events of a legacy swap end a
send: `MakerPaymentTransactionFailed`, `TakerPaymentTransactionFailed`,
`TakerPaymentSpendFailed`, `MakerPaymentSpendFailed`,
`MakerPaymentRefundFailed` and `TakerPaymentRefundFailed`. Their payload is
the swap error with its text (`error`).

1. *The member.* When one of the six events ends a send whose error kept the
   signed transaction, its payload has one more member, `failed_tx`, with
   the id of that transaction (`tx_hash`) and its bytes (`tx_hex`), in the
   form the success events give a transaction. An event of the six that ends
   for another reason (a deadline, a refusal before a send, an error that
   kept no transaction) has no such member, and its JSON has no such key. No
   other event type is written with the member; the failure event of the
   taker fee has none. The taker's claim stage sends up to three times in a
   run (R137, R145): the event that ends the stage after its sends are used
   up names the transaction that the last failed send kept, when it kept
   one; an end of the stage at its deadline, or at a maker payment found
   refunded, has no member.
2. *The saved record.* The record that the swap saves, applies and reads
   back holds the member with id and bytes. A record saved before this
   change has no such member and reads as before.
3. *The published report.* In the copy of the record that is made for the
   report, the member keeps `tx_hash`, and its `tx_hex` is empty. The same
   copy is the one stored in the node's own statistics store (item 2 of
   R50A). The member is an addition to the report of a Reloaded node: R50A
   records no such member for the reference.
4. *The answers and the stream.* The rule for the copies that the RPC
   answers and the swap-status stream carry is in the status note of
   2026-12-14 in §51.6I.
5. *The bytes.* They are answered by `my_swap_recovery_status` (the status
   note of 2026-12-14 after R105).
6. *Nothing else changes.* The course of a swap, the order and the texts of
   its events, the resume maps, the entries of R118 and the messages between
   the two nodes are as before. No read of the chain is added.

**R50B.** *The transaction-helper topic (2026-10-30, Decision BB; the
publisher side is parity, the receiver side a Reloaded correction of a
reference defect -- see the notes below and D6).* Each side publishes the spend and refund transactions it
builds on the coin's transaction-helper topic (`txhlp/<ticker>`), so that
other nodes can broadcast them too: after its own broadcast succeeded, and
also when its own broadcast failed with the transaction at hand. The
message is the transaction's bytes in the signed envelope that R43 uses,
signed by the key that signs the swap's messages. A node that receives such
a message for a coin it has enabled MUST decode and verify the envelope and
broadcast the transaction inside it through that coin, never the message
itself. A message that does not decode or verify is discarded with a
warning. A broadcast that the network refuses is the usual outcome, since
the parties have normally broadcast the transaction already (it is in the
mempool or in a block), and is logged at debug level only. Which nodes act
on the topic is open (D6). What a reference receiver does with the message
was open too; the note below records it (passed the KDF Dirty Gate on
2026-11-04, PR #232, merged 2026-11-05). *(Pointer added 2026-11-07.)* The reference's publishing side --
which steps of the maker, the taker, their recovery paths and the watcher
publish, in which outcomes, for which coin kinds, and with which key -- is
recorded in [Chapter 09](09-watcher-reward-infrastructure.md) R24, which
passed the KDF Dirty Gate on 2026-11-07.

> **Reference behavior of the transaction-helper receiver (passed the KDF
> Dirty Gate on 2026-11-04, measure 0.04; Spec Reader 2026-11-04, rows `v2.6.0-beta` and `v3.0.0-beta` of
> chapter 02 §2.15A, identical at both).** The reference subscribes a node to
> a coin's transaction-helper topic only when that coin is activated through
> the legacy `enable` method in **native** (local daemon) mode; an Electrum
> or task-route activation subscribes nothing, so such a node never receives
> the topic's messages, and a relay that is not subscribed does not forward
> them. A subscribed receiver, relay or not, looks the coin up by the topic's
> ticker, requires the message to parse as a raw transaction of that coin,
> and -- only when the coin is in native mode -- broadcasts it through the
> coin's daemon; a message that fails to parse is logged and dropped
> **without propagation**, and a message for a coin the receiver has not
> enabled is propagated without action. The sender, as R50B says, publishes
> the transaction **inside the signed envelope of R43**.
>
> **Code-quality finding (informative; trigger: a contradiction between two
> things read side by side, the sender and the receiver).** The reference
> receiver applies the coin's raw-transaction parser to the **whole received
> message**, not to the transaction inside the envelope: it neither unwraps
> nor verifies the envelope. An envelope is not a raw transaction of any
> coin, so at both reference rows every helper message a reference node
> receives for a coin it has enabled fails to parse, is dropped, and is
> neither submitted to the chain nor propagated; the topic is inert on the reference side. This is a finding
> against the reference, **not** a convergence target: R50B's rule -- decode
> and verify the envelope, broadcast the transaction inside it -- is the
> correct behavior, and a Coder shall not adopt the reference's. For D6 it
> settles the open question: a reference receiver does nothing useful with a
> helper message in native or Electrum mode, so the topic helps only between
> Reloaded nodes. Chapter 09 R23 records a relay's handling of the watcher
> topic, which does propagate.

## 51.7A Reference Members, Decoding and Size of the Terminal Status Report (passed the KDF Dirty Gate 2026-12-22)

> **Status note (2026-12-22, KDF Spec Reader; maintainer decisions of
> 2026-12-22; passed the KDF Dirty Gate on 2026-12-22, measure 0.03;
> attestation in §51.16).** The maintainer decided that the terminal status report of
> R48 and R50A that a Reloaded node publishes carries the further record
> members the reference carries, in the reference's form. This section
> records, for the rows `v2.6.0-beta` and `v3.0.0-beta` of
> [chapter 02](02-baseline-state.md) §2.15A (identical at both for this
> subject), which members the reference report carries, how a reference
> receiver decodes it, and what bounds its size. No sentence of R48 to
> R50B is removed. Two points refine earlier sentences and say so where
> they stand: R50C item 3 (store before publish, R50A item 2) and R50D
> item 4 (the prices a receiver stores, R50A item 2 and
> [chapter 62](62-price-service.md) R62.7.2 to R62.7.3).

**R50C.** *Which record members the reference report carries.*

1. *Everything the record holds, after the start-event redaction.* The
   `data` member of R48 is the whole saved record of chapter 44 §44.8A
   with only the start-event fields of R50A item 3 altered. Every other
   member of the record and every event with its payload is carried as
   saved. In particular:
   1. *The fiat price members.* `maker_coin_usd_price` and
      `taker_coin_usd_price` are present as keys in every reference
      report, of both roles, each a decimal string or `null`. They hold
      what the node set on the record when it saved the last event of a
      successful swap ([chapter 62](62-price-service.md) R62.7.1). They
      are `null` when the swap failed, and when that completion fetch
      yielded no rate. The redaction does not touch them, and the
      publishing node does not fetch again.
   2. *The taker's watcher payload.* A taker record that holds
      `WatcherMessageSent` carries that event's payload unchanged: a JSON
      array of exactly two elements, first the maker-payment-spend
      preimage and second the taker-payment-refund preimage of
      [chapter 09](09-watcher-reward-infrastructure.md) R6 and §9.5. Each
      element is the transaction's raw bytes written as a JSON array of
      integers from 0 to 255 (not a hex string), or `null`. At both rows a
      taker records the event only after it has published its watcher
      message, and then with both elements present. These are the same
      transactions the taker has already published on the watcher topic
      of chapter 09; the report makes public no transaction that the
      watcher topic did not. A maker record has no such event.
   3. *The rest.* Also carried as saved: `my_order_uuid`, the amounts and
      coins, `gui`, `mm_version`, `success_events` and `error_events`,
      every transaction object of the event array with its full `tx_hex`
      and `tx_hash`, the taker's spend-observed payload with the secret it
      read from the chain, and the deadlines of the refund-wait events. A
      build with the optional new database layout also carries
      `maker_address` (§51.10A item 2).
2. *When.* As R50A item 1: on every termination of a legacy maker or
   taker run loop, whatever the outcome, success, any failure, refund,
   refusal and abort alike. The report is published once, not repeated.
   The manual recovery call (§51.6H) publishes no further report.
3. *Store before publish (refines R50A item 2).* At both rows, when a
   native node cannot write its own statistics record (the per-role
   statistics file of chapter 44 R44.9A.10), it does not publish the
   report. A failure inside the table fill of R50A item 5 does not stop
   the publish. The termination sequence of R4 is unaffected in either
   case, as R50A item 2 says.

**R50D.** *How a reference receiver decodes the report.* A native
receiver (R49, R50A item 4) decodes `data` into its own record shape for
the role that `type` names. The decode is tolerant in one direction and
strict in the other.

1. *Tolerated.*
   1. An unknown member anywhere is ignored: in the outer object beside
      `method` and `data`, in the record, in an event envelope, in the
      `event` object beside `type` and `data`, and in any payload object.
   2. A missing member whose value may be `null` reads as `null`. These
      are: both price members, `my_order_uuid`, the amounts and coins of
      the record, `gui` and `mm_version`; in the start events the two
      notarization flags, the trade-fee objects, the contract addresses,
      the HTLC public keys, the ephemeral key and the maker's secret
      hash. A trade-fee object without `paid_from_trading_vol` reads it
      as false.
   3. An event type that has no payload is accepted without `data` and
      with `"data": null`.
   4. The record's own swap identifier is not compared with the
      identifier in the topic name; the topic name only has to hold a
      valid identifier.
2. *Refused, the whole report.* Each of the following makes the decode
   fail for the whole report:
   1. a `type` other than `Maker` or `Taker`, a record without
      `uuid`, `events`, `success_events` or `error_events`, or an event
      envelope without `timestamp` or `event`;
   2. an event whose `type` is not in the receiver's vocabulary for that
      role (chapter 44 R44.8A.3 and R44.8A.4);
   3. a payload whose shape differs from that of its type: a payload
      object that lacks a member that may not be `null` (in a start event
      the coins, the keys, the amounts, the confirmation counts, the lock
      values, the identifier, the start time and the start blocks, plus
      the maker's secret and the taker's maker-payment wait); a
      transaction object without `tx_hex` or `tx_hash`; a failure payload
      without `error`; any value other than `null` given as `data` to a
      type that has no payload; `null` in place of a member that may not
      be `null`;
   4. for `WatcherMessageSent`: no `data`, an array of other than exactly
      two elements, or an element that is neither `null` nor an array of
      byte values (a hex string is refused);
   5. on a build with the optional new database layout, a record without
      `maker_address`.
3. *What follows a refused report.* The receiver logs the failure and
   stores nothing; there is no partial store. A relay has already
   forwarded the message once when it received it
   ([chapter 28](28-libp2p-modernization.md) R11a), but it does not make
   the second forward that R11a ties to the consumer's propagate call; a
   non-relay forwards nothing in any case. A report that one peer cannot
   decode is therefore lost to that peer's statistics only; relays'
   forwards on receipt still carry it on.
4. *What the receiver keeps (refines R50A item 2 and chapter 62 R62.7.2
   to R62.7.3).* The receiver stores its own re-encoding of the decoded
   record, not the bytes it received: the per-role statistics file of
   chapter 44 R44.9A.10, which a later report of the same role and
   identifier overwrites, and the table fill of R50A item 5. Members it
   does not know are therefore not kept. It sets the two prices from its
   own fetch only when that fetch yields a rate. When the fetch yields
   none, the record keeps the prices the report carried (the publisher's
   completion prices for a successful swap, none for a failed one), and
   these are written to the file and to the price columns of chapter 44
   §44.6.4. The last clause of R50A item 2 ("a receiver replaces whatever
   it finds with its own fetch") and R62.7.2 to R62.7.3 hold only for a
   receive-time fetch that yields a rate. Reloaded MUST follow the
   reference here (maintainer decision of 2026-12-22, recorded in
   chapter 62 §62.10): when its own receive-time fetch yields no rate, a
   Reloaded receiver keeps the prices the report carried and writes them
   to the statistics file and to the two price columns.
5. *What adding members does to reference peers.* Adding a member to an
   existing object of the report, or giving a value to a member that may
   be `null` and was absent, breaks no reference receiver at either row.
   A new event type, a payload on a type that has none, a changed payload
   shape, or a member that may not be `null` left out or set to `null`
   makes every reference receiver refuse the whole report. The two
   members of R50C items 1.1 and 1.2 are ones the reference itself
   publishes in that form, so a reference receiver decodes them. A report
   that carries `WatcherMessageSent` without its payload (the form that
   §51.10A item 3.2 describes for a rewritten record) is refused whole.

**R50E.** *Wire encoding and size of the report.*

1. *Encoding.* The gossip message's data is the compact JSON text, in
   UTF-8, of the two-member object of R48. It is not compressed and not
   signed at the application level (R48). One message per termination,
   on the swap's topic.
2. *Size limit.* The only bound is the gossip layer's maximum transmit
   size of chapter 28 R13 (slightly under one mebibyte, 1024 × 1024 − 100
   bytes, counted over the whole encoded frame). The application checks
   no size of its own. A larger report is refused by the gossip layer at
   publish and is lost, which counts as a failed publish under R50A item
   2; a receiver's gossip layer refuses such a frame.
3. *What the bytes cost.* A transaction object of an event writes its
   bytes as a hex string, two characters per byte. The two watcher
   preimages are written as arrays of decimal byte values, two to four
   characters per byte (about 3.6 on average for evenly spread byte
   values). For a UTXO taker each preimage is a single-input,
   single-output transaction of a few hundred bytes (chapter 09 R6), so
   the payload adds a few kilobytes; for an EVM taker each element is the
   re-encoded payment transaction (chapter 09 R6), of the same order. A
   report reaches the limit only when the transactions it carries total
   several hundred kilobytes, so the limit is no practical constraint on
   carrying the two members.

> **Reloaded state (informative, this repository at origin `dev` as of
> 2026-12-22).** (i) A Reloaded report carries neither price member: the
> record has no such members, and the completion prices go straight to
> the statistics table ([chapter 42](42-price-service-and-makerbot.md)
> §42.6 status update, chapter 44 R44.8.6, §51.10A item 3.3). A reference
> receiver reads the absent members as `null` (R50D item 1.2), so today's
> report is accepted, but a receiver whose own fetch fails stores no
> price for it. (ii) A Reloaded report carries no `WatcherMessageSent`
> payload. As far as this pass read, the Reloaded taker publishes its
> watcher message but does not record the event; a reference record that
> holds the event and is resumed here is rewritten without the payload
> (§51.10A item 3.2), and its report would then be refused whole by
> reference receivers (R50D item 2.4). (iii) Reloaded's event
> vocabularies of both roles equal the reference's by name, so no
> Reloaded event type is unknown to a reference receiver; the members
> Reloaded adds (`failed_tx` and the start events' emptied HTLC private
> keys) are ignored by it (R50D item 1.1). (iv) The status note of
> 2026-12-14 after R50A empties `tx_hex` of `failed_tx` in the report;
> the reference form of R50C item 1.2 carries both preimages in full, so
> emptying them would not be the reference form. Test row T90.

## 51.8 Bound Reserved-Funds Semantics

**R51.** *Reservation follows registry membership.* A swap's funds are
reserved for exactly as long as the swap has an entry in the in-memory
running-swap registry. The entry MUST be created before the first stage
runs and MUST be removed when the run loop exits (R4, R39). The registry
MUST be keyed by swap identifier so that removal is exact and
unconditional; a design in which entries expire only when the swap
object is dropped, or in which removal is conditional on how the swap
ended, does not satisfy this rule.

**R52.** *A terminated swap reserves nothing.* Once a swap has
terminated, its contribution to every reservation total MUST be zero,
regardless of which transactions it did or did not broadcast. This
explicitly includes swaps that terminated during `STAGE-START` or
`STAGE-NEGOTIATE`, before any transaction existed. Any implementation
whose per-stage reservation predicates are phrased purely as "has
transaction X been sent yet?" MUST additionally short-circuit on
termination, because such predicates answer "not sent" forever for a
swap that ended before sending anything.

**R53.** *Reservation totals.* The reserved total for a coin MUST be the
sum, over all registry entries, of each entry's declared reserved
amounts for that coin, plus each declared trade fee whose coin matches
and which is not marked as payable out of the trading volume itself. A
variant of the total that excludes one named swap MUST exist and MUST be
the form used when checking the balance for that same swap, so a swap
never blocks itself.

**R54.** *Maker per-stage reservations.* The maker MUST declare:

| Condition                                    | Reserved                                                        |
|----------------------------------------------|-----------------------------------------------------------------|
| Maker payment not yet broadcast              | the full maker volume in the maker coin, plus the maker payment's trade fee |
| Taker payment not yet spent                  | zero volume in the taker coin, plus the taker-payment-spend trade fee |
| Swap terminated                              | nothing (R52)                                                   |

The zero-volume-with-fee entry is not redundant: it reserves the taker
coin fee headroom needed to claim the incoming payment, which would
otherwise be spendable by another trade and leave the swap unable to
collect. What it is worth is decided by R53 and can be nothing: a coin
that pays its spend fee out of the payment being claimed marks the fee
accordingly and contributes zero, while a coin that pays it from the
account balance contributes the fee in whichever coin the descriptor
names. Chapter 52 R64 binds the same reservation for the version-two
protocol and MUST arrive at the same amount; a node runs both and
computes one maximum-tradable-volume answer over the union.

**R55.** *Taker per-stage reservations.* The taker MUST declare:

| Condition                                    | Reserved                                                        |
|----------------------------------------------|-----------------------------------------------------------------|
| Taker fee not yet broadcast                  | the dex fee amount in the taker coin, plus the fee-sending trade fee |
| Taker payment not yet broadcast              | the full taker volume in the taker coin, plus the taker payment's trade fee |
| Maker payment not yet spent                  | zero volume in the maker coin, plus the maker-payment-spend trade fee |
| Swap terminated                              | nothing (R52)                                                   |

**R56.** *Dex fee reservation uses the taker's own key.* The dex fee
amount reserved by R55 MUST be computed with the same inputs the taker
will later use to construct it — taker coin, maker coin ticker, taker
volume, and the taker's own taker-coin public key — so that a discounted
or no-fee trade (chapter 08) reserves the amount it will actually spend
rather than the undiscounted amount.

**R57.** *Release is not deferred to persistence.* The release of R51
MUST be observable immediately on termination in the same process. It
MUST NOT depend on the swap being marked finished in persistent storage,
on a subsequent restart, or on any garbage-collection pass, because the
reservation total feeds the maximum-tradable-volume computation that a
user or a market-making client may query in the next second.

**R58.** *Reservation is process-local.* The running-swap registry is
in-memory only and is cleared on restart; reservations are reconstructed
by resuming unfinished swaps from persistent storage (R6). It follows
that a reservation leak is unbounded within a process lifetime and is
cleared only by restarting, which is why R52 and R57 are stated as hard
requirements rather than as optimisations.

**R58A.** *Registry lifecycle.* (Authored by the KDF Spec Reader
2026-10-27 from the rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02
§2.15A, identical at both; passed the KDF Dirty Gate on 2026-10-27, see §51.16.) The
running-swap registry of R51 is a map from swap identifier to a strong
(owning) handle on the running swap, with this lifecycle:

1. *Insertion.* An entry is inserted when the swap's run loop begins —
   for a maker swap and a taker swap alike, and whether the swap was
   freshly negotiated or resumed from storage at node start (R6). A
   resumed swap and a fresh one enter the same run loop and therefore
   the same insertion point; there is no separate kick-start path that
   could miss it.
2. *Removal.* The entry is removed by key when the run loop exits, on
   the maker path and on the taker path (R4), on every exit — normal
   completion, failure, refusal and abort. Removal is an explicit
   operation and never depends on the last handle being dropped.
3. *Shutdown.* When the node is stopping, the registry is cleared in one
   step once the stop signal has been observed. The node does **not**
   wait for the number of running swaps to reach zero. Clearing stops no
   swap — swaps are stopped by canceling the task scopes they run
   under — it only drops the strong handles so that the shared
   application context can be released.
4. *Reads.* Every question about running swaps — the count, the list of
   active swaps with their protocol versions, the swaps that use a given
   coin set, and the reservation totals of R53 — is answered from the
   map's entries directly. There is no liveness probe: an entry is a
   running swap, by construction of items 1–3.

> **Reloaded divergence (2026-10-27).** Reloaded today keeps the
> baseline's shape (V3): a vector of weak handles, appended at swap start
> and never pruned. A finished swap leaves a dead entry behind, the
> count is the number of entries whose weak handle still upgrades, every
> count and reservation query walks all entries, and shutdown spins until
> that count reaches zero. For a market maker the vector grows by one
> dead entry per completed swap for the process lifetime. R51 and R57
> already forbid the reservation side of this shape; R58A binds the rest.

**R58B.** *Per-swap message store (shared weakness; Reloaded-original
improvement).* The legacy protocol keeps, per running swap, a store for
the counterparty messages received for that swap: keyed by swap
identifier, created when the swap starts, and accepting a message only
from the negotiated counterparty's key (a message for an identifier with
no store, or from any other key, is ignored). At both rows the reference
never removes a legacy store entry — the map grows by one entry per swap
for the process lifetime — whereas the version-two engine (the subsystem
of [Chapter 52](52-swap-v2-state-machine.md)) removes its store entry
when its swap finishes; that is a reference fact at both rows, not a rule
chapter 52 states. Reloaded is in the same state today (V7). Reloaded
SHALL remove the store entry when the run loop exits, at the point of
R58A item 2. The two observable effects are intended: a late message for
a finished swap is ignored exactly as a message for an unknown swap is;
and the watcher-side check that declines to watch a swap this node is
itself a party to, which consults the store, no longer recognizes a
finished swap — a difference only for a reused identifier, which
version-4 random identifiers make negligible. This is a
Reloaded-original divergence from both rows, documented here as such.

> **Status note (2026-12-15, Reloaded-original, clean side; maintainer
> decision of 2026-12-15).** *A step that fails while the node is
> stopping.* Three rules for the run loop of R4. No existing sentence is
> changed.
>
> 1. *A failure is not saved.* When a stage ends while the node is
>    stopping, an event of a failure that the stage returns is not saved.
>    A failure event is an event whose type name ends in `Failed`; the
>    refund events of R19 and R32 are not failure events. The events that
>    the stage returned before the failure are saved as always. The event
>    that is not saved has no other effect: no ban or penalty of the
>    counterparty, no status line, no stream event, no published report,
>    no change of the swap's state. The run loop then exits. At the next
>    start the swap resumes from its record (R6, R7), at the stage that
>    failed. A payment stage resumed there first asks whether its
>    payment is already on chain, as it does after any stop.
> 2. *The exceptions.* These failure events are saved as before:
>    - a failure event of a send that holds the kept signed transaction
>      (the `failed_tx` member, T68), because the follow of that
>      transaction needs it;
>    - `StartFailed` of either role. It is the first event of its swap, so
>      without it the swap has no record and nothing to resume;
>    - `TakerFeeSendFailed`, unless the resumed fee stage cannot pay a
>      second fee. It is not saved only when the stage ended before the
>      send, at the fee deadline of R22 or because a coin is not ready
>      (§51.6G); when the swap's record holds a signed fee after the send
>      (R27a); or when the error of the send says that nothing was signed
>      because the node is stopping (the marker of chapter 35, the status
>      note of 2026-12-15 after T35.41). In every other case it is saved
>      and the swap ends, also when the record cannot be read or the
>      signed fee could not be saved, and when a coin has no room in its
>      chain of unconfirmed transactions (the status note of 2026-12-15 in
>      §51.6G): a resumed swap takes its places without a check. The event
>      holds no transaction, as R27a item 2 requires. Known limit: a swap
>      that stopped at the fee stage before its room was checked resumes
>      there without that check, so its fee can be sent although its
>      payment then finds no room.
> 3. *No next stage.* When a stage ends while the node is stopping, the
>    run loop saves what items 1 and 2 let it save and exits instead of
>    starting the next stage. The swap is not marked finished and no
>    report of R48 is made. A stage after which the swap has no next
>    stage, and whose events are all saved, ends the run as before,
>    with its report. One exception: after a saved `StartFailed` the run
>    goes on to the end of the swap, so `Finished` is saved and the report
>    is made. A record that does not begin with `Started` cannot be
>    resumed, so the next start could not finish that swap.
>
> The stop signal of a running swap is unchanged. A swap whose loop has
> not yet observed it still ends at its next stage end by item 3.
> Chapter 52 has the same rules for version-two swaps (its status note of
> 2026-12-15 after R9), and chapter 35 the EVM send that ends because the
> node is stopping (its status note of 2026-12-15 after T35.41). The
> reference was not checked for this note. Test row T70.

## 51.9 Bound Wire Field and Type Expectations

**R59.** *Three negotiation-data shapes, untagged.* The negotiation
payload of the `Negotiation` and `NegotiationReply` kinds MUST be one of
three shapes, discriminated by *structure* rather than by a tag, and
attempted in declaration order:

| Shape | Fields                                                                                                                   |
|-------|--------------------------------------------------------------------------------------------------------------------------|
| 1     | `started_at`, `payment_locktime`, `secret_hash`, `persistent_pubkey`                                                     |
| 2     | shape 1 plus `maker_coin_swap_contract`, `taker_coin_swap_contract`                                                       |
| 3     | `started_at`, `payment_locktime`, `secret_hash`, `maker_coin_swap_contract`, `taker_coin_swap_contract`, `maker_coin_htlc_pub`, `taker_coin_htlc_pub` |

Field names and their order are dictated interop and MUST NOT change.

**R60.** *Shape selection on send.* A sender MUST emit shape 3 whenever
its two per-coin hash-time-locked-contract public keys differ from each
other or either differs from its persistent public key; otherwise it MUST
emit shape 2. Shape 1 MUST be accepted on receipt but MUST NOT be
emitted. This keeps a single-key node's messages decodable by peers that
predate the two-key split.

**R61.** *Accessor collapse.* A receiver MUST expose the two per-coin
public keys uniformly across all three shapes: for shapes 1 and 2 both
per-coin keys MUST resolve to `persistent_pubkey`; for shape 3 they
resolve to their own fields. Likewise, the two swap-contract fields MUST
resolve to absent for shape 1 and to their own values otherwise. A
receiver MUST NOT branch on shape anywhere else.

**R62.** *Public-key fields are exactly 33 bytes.* Every public-key
field in R59 — `persistent_pubkey`, `maker_coin_htlc_pub`,
`taker_coin_htlc_pub` — MUST be a fixed-width 33-byte value. It MUST be
serialised as a byte sequence of exactly 33 elements. A deserialiser
MUST accept either a byte string or a sequence and MUST reject, as a
length error, any input whose length is not exactly 33. There is no
variable-length public-key form on this wire.

**R63.** *The coin-layer key contract is 33 bytes for every chain.* The
coin-layer operation that derives a node's per-coin
hash-time-locked-contract public key MUST return exactly 33 bytes for
every supported chain, and the coin-layer operation that validates a
counterparty's key MUST accept exactly 33 bytes. This chapter binds
these two operations as `derive_htlc_pubkey` and `validate_other_pubkey`
respectively. Neither the swap machines nor the negotiation message may
be made key-length-polymorphic; the 33-byte width is a property of the
deployed wire format, not of secp256k1. For a shielded coin, the HTLC key
behind that public key is derived per swap and never stored
([chapter 39](39-zcash---z_coin-shielded-coin.md) R39.5.6--R39.5.9).

> **Reloaded status under an HD login (informative, 2026-11-04).** For a
> secp256k1 coin the machines resolve the coin's own HTLC key where the coin
> supplies one, and the node's persistent key otherwise. Under an iguana login
> these are one key. Under a global-HD login
> ([chapter 45](45-startup-configuration-and-environment-tolerance.md)
> R45.4.8) they differ. A UTXO coin activated through the HD task route
> supplies its activated HD key, and its spend and refund outputs go to that
> key's address; it funds the swap from its first address (account `0`, chain
> `External`, address `0`), so the two agree only when it was activated there.
> A coin that supplies no key of its own gets the node's persistent key, which
> under HD is the hash of the passphrase text. For EVM coins and for coins
> enabled through legacy `enable` or `electrum` that is not the key the coin
> pays from. A swap of such a coin under an HD login does not complete as
> intended. Plan
> [`hd-key-unification`](../plans/hd-key-unification.md) first refuses those
> swaps (item H1, chapter 05 §5.12B R36), then gives every coin its own
> key (item H3, chapter 05 §5.12C R41–R43). R74 states the target: the internal key as
> the persistent key and the coin's own key as each HTLC key; chapter 05
> §5.9B tabulates the keys.

**R64.** *Representation of non-secp256k1 keys — the dictated padding
convention.* A chain whose native key is not a 33-byte secp256k1 point
MUST occupy the 33-byte field by a fixed, chain-specific convention
rather than by shortening the field. For a chain whose native key is a
32-byte Edwards-curve (ed25519) value, the dictated convention is:

- **on send:** place the 32 native key bytes in the field's *first* 32
  byte positions and set the final byte to zero;
- **on validate:** require the received field to be exactly 33 bytes,
  then interpret the *first* 32 bytes as the native key and ignore the
  final byte;
- **on use:** every downstream consumer that needs the native key MUST
  take the leading 32 bytes.

Both the padding position (trailing) and the pad value (zero) are
dictated by the deployed format and MUST be reproduced exactly; a
leading pad or a non-zero pad is not interoperable. A chain whose native
key is genuinely a 33-byte secp256k1 value (which includes chains built
on Cosmos-family software configured for secp256k1) uses the field
directly with no padding, and its validator MUST reject any input that
is not a well-formed secp256k1 point.

> *Status note added 2026-11-17 (Reloaded-original, clean side; the cleared text
> above is unchanged; no forbidden-class input).* The Sia key this rule pads is
> the ed25519 key of the single Sia address. Under a global-HD login that key is
> derived at the fixed single-address path by default; when the Sia activation
> request carries `priv_key_policy: IguanaPrivKey`, it is built from the
> internal key's secret bytes instead, as under an iguana login, and the HTLC
> key follows it (padded as above). See chapter 05 R46, status note of
> 2026-11-17.

**R65.** *Secret-hash field width is shape-dependent.* The `secret_hash`
field MUST be a fixed-width 20-byte value in shape 1 and a
variable-length byte sequence in shapes 2 and 3. This asymmetry is
deliberate and MUST be preserved: shape 1 predates the introduction of
32-byte secret-hash algorithms, and widening it would make shape 1
ambiguous with shape 2 under the structural discrimination of R59.
A receiver MUST NOT assume 20 bytes when reading shapes 2 or 3.

**R66.** *Contract-address fields are opaque byte sequences.* The two
swap-contract fields MUST be variable-length byte sequences with no
length constraint, and an empty sequence MUST be the encoding of
"this coin has no swap contract". The per-coin acceptance check of R11
check 4 and R24 is the coin layer's, not the message layer's; the
message layer MUST NOT validate these fields.

### 51.9.1 Secret-Hash Algorithm Selection (dictated interop)

**R71.** *The secret-hash algorithm is coin-pair-selected, not
universal.* The `secret_hash` value carried by R59 MUST be produced by
a hash algorithm chosen once per swap from the negotiated maker/taker
coin pair, not by applying one hash algorithm unconditionally to every
swap. Exactly two algorithms are in scope: a 20-byte default (the
`RIPEMD160(SHA-256(secret))` composition already assumed by R65's
shape-1 width) and a 32-byte alternate (`SHA-256(secret)`). The
selection MUST be a pure function of the two coins' identities, MUST
be evaluated independently and identically by both counterparties (it
is not itself carried on the wire — only its 20- or 32-byte result
is), and MUST agree with the algorithm every other conforming peer
implementation selects for the same coin pair; disagreement is a
protocol-level incompatibility, not a display concern.

**R72.** *A native-32-byte-hash-lock coin on either side forces the
32-byte algorithm.* A coin family whose own atomic-swap payment
construction commits to a native 32-byte hash value — at minimum, the
Cosmos/Tendermint IBC-HTLC family ([Chapter 18](18-tendermint-ibc-htlc.md)),
Bitcoin Lightning ([Chapter 41](41-lightning-network.md)), and Siacoin's
native spend-policy HTLC ([Chapter 20](20-siacoin-integration.md) R-H1,
R-H2) — MUST cause the 32-byte alternate of R71 to be selected whenever
that coin family appears on **either** the maker or the taker side of
the pair, regardless of what the other side would otherwise select.
Every coin pairing not covered by this rule MUST select the 20-byte
default. This "widest-commitment wins" selection is dictated (R29/R33):
it is the only way a swap paired against one of these coin families can
produce a `secret_hash` value the native hash-lock on that side is
actually capable of verifying — the native construction has no
provision for accepting or being satisfied by a differently-sized
external value, and this chapter's own wire contract (R65) already
anticipates a 32-byte secret hash existing on shapes 2 and 3. No coin
pairing in scope of this rule is refused at negotiation time, or
restricted to a different swap-protocol version, merely because it
requires the 32-byte alternate: the legacy V1 path selects the wider
algorithm per R71/R72 and proceeds like any other pairing, including
pairings where the *other* side is a coin family that has no native
32-byte hash-lock of its own.

> **Status note (2026-11-22, Reloaded-original, clean side; maintainer
> decision of 2026-11-08).** TRON (a TRX coin and a TRC20 token) joins
> the forcing families of this rule, as
> [Chapter 21](21-tron-integration.md) R21.B6 requires: the Tron-VM V1
> swap contract chosen there (chapter 21 D21.B2) locks with SHA-256 over
> 32 bytes. `select_secret_hash_algo` has the arm: a TRX or TRC20 coin on
> either side of the pair selects the 32-byte alternate. An ETH or ERC20
> coin is not in the family and keeps the 20-byte default, unless the
> other side of its pair forces the alternate. No TRON swap runs until
> the TRON swap switch is on (chapter 21, the status note at R21.B3), so
> the arm changes no swap that can run today. A saved swap keeps the
> secret hash it was started with: the selection is evaluated once, by
> the maker at the start of a new swap, and the result is saved with the
> swap. The TRON payment path that carries the 32-byte value unnarrowed
> (R72A) is not built yet; it comes with the TRON swap operations. The
> remark that "the TRON V1 path has no secret hash", at the end of the
> note of 2026-11-08 on the EVM leg further below, describes the tree
> before this note; the TRON payment path will carry the 32-byte value
> as R72A requires. The cleared text above is unchanged.

> *Status note (2026-12-20, Reloaded-original), the TRON leg of R72A.*
> The TRON payment path is built and carries the 32-byte value: the
> payment send, the validation of the counterparty payment and the spend
> search take the swap's secret hash as 32 bytes and refuse another width
> with a typed error, before any transaction is built or any node is
> asked. TRON swaps are switched on from this date (chapter 21, the status
> notes of 2026-12-20), so the arm above now selects the secret hash of
> every new swap with a TRON coin.

**R72A.** *Every leg consumes the one shared value; each coin family's
own construction decides how.* R71's `secret_hash` is computed once per
swap and used identically by both legs (R71); it is never renegotiated,
recomputed, or replaced per leg. What differs per leg is entirely
downstream of that shared value, inside each coin family's own
payment-construction, payment-validation, and secret-extraction
operations (the external coin-layer dependency named in §51.2). Every
such operation MUST treat the shared `secret_hash` as its sole source of
truth for the hash commitment and MUST derive whatever value it embeds,
compares, or reconstructs from it in a manner appropriate to what that
coin family's own native hash-lock construction is actually capable of
verifying, rather than assuming the shared value's raw bytes are always
the value to use:

- A coin family whose native construction accepts the hash commitment as
  an opaque value of whatever width R71/R72 produced — verifying a
  revealed secret against it by the coin's own logic rather than by a
  fixed-width on-chain primitive applied to the secret — MUST use
  `secret_hash` unchanged, at whichever width R71/R72 selected.
- A coin family whose native construction instead verifies a revealed
  secret by applying its own fixed-width, non-configurable hash
  primitive to the secret at spend time — for example, a hash-time-lock
  construction whose satisfaction opcode has no form capable of
  consuming a hash wider than that primitive's output — MUST derive the
  value it embeds and compares as follows: when `secret_hash` already
  carries that native output width, use it unchanged; when
  `secret_hash` carries the 32-byte alternate of R72, derive the
  embedded/compared value by applying that same fixed-width primitive
  once, directly to the 32-byte `secret_hash` value itself, with no
  further hashing of the secret. For every coin family in scope of R72
  today, the 32-byte alternate is defined as the wide half of that
  coin's narrower composite primitive's own construction (R71), so this
  single-application derivation is mathematically guaranteed to equal
  what the coin's on-chain primitive independently computes from the
  real secret at spend time.

A coin-layer implementation that instead uses the shared `secret_hash`'s
raw bytes unconditionally in a fixed-width embed/compare, or that
rejects a `secret_hash` wider than its own native output instead of
deriving from it per the second case above, cannot construct, validate,
or spend a payment for any pairing where R72 selects the wide algorithm
on that coin's side — even though negotiation (R71/R72) and any
validation step that only reconstructs and structurally compares the
construction (rather than executing it) both complete without error,
because neither observes the mismatch that only on-chain execution of
the native primitive against the real secret would reveal.

**R72B.** *The derivation of R72A is a coin-layer duty, not a
swap-machine duty.* The maker and taker stage graphs of §51.4 and §51.5
MUST pass R71's single `secret_hash` value to the external coin-layer
operations of §51.2 unchanged, at every stage that constructs,
validates, spends, refunds, or extracts a secret from a payment (R17,
R28–R31 and their maker-side counterparts). Neither stage graph may
itself branch on `secret_hash`'s width, substitute a derived value
before calling into the coin layer, or assume that the value one
coin-layer operation is given is the literal byte value another chain's
construction exposes on-chain. Any derivation R72A requires MUST happen
entirely inside the coin-layer operation for that specific coin family.

**R73.** *Algorithm selection is orthogonal to shape selection.* The
negotiation-shape choice of R60 (shape 2 vs. shape 3) turns solely on
per-coin HTLC-public-key equality; it MUST NOT be influenced by, and
MUST NOT influence, which secret-hash algorithm R71/R72 selects. A
32-byte `secret_hash` therefore always lands inside the
already-variable-length field that shape 2 or shape 3 carries (R65); no
additional shape and no widening of shape 1 is needed, or permitted, to
carry it.

> **Code-quality finding (informative).** This repository's own legacy
> maker- and taker-swap state machines compute `secret_hash` with the
> 20-byte default algorithm unconditionally, for every coin pair, with
> no coin-pair-based selection step anywhere in that computation. A
> coin-pair hash-algorithm-selection primitive matching R71/R72 already
> exists elsewhere in this repository's cryptography surface, but the
> legacy swap state machines never call it. The practical consequence is
> that a swap pairing any coin governed by R72 (Sia, Lightning, or a
> Tendermint-family coin) still receives the 20-byte value, which that
> coin's own native hash-lock construction cannot consume — for Sia
> concretely, this is the field-width mismatch a live swap in this
> defect area was observed to fail on. Wiring the selection into both
> state machines' secret-hash computation is a genuine correctness gap
> to close, not a discretionary style choice.
>
> A second, compounding gap sits downstream of the first: this
> repository's own taker-side negotiation-result storage and its
> maker-negotiation-data carrier both type `secret_hash` as a
> fixed-20-byte value rather than the variable-length byte sequence R65
> already requires for shapes 2 and 3. Even after the selection gap
> above is closed, a received 32-byte `secret_hash` would still fail or
> be truncated when the taker stores the negotiated value, because the
> carrying type cannot hold more than 20 bytes. Both gaps must be closed
> together for a swap against an R72 coin to complete; closing only the
> selection gap would move the failure from "wrong hash sent" to "wrong
> hash received," not remove it.
>
> A third gap, independent of the first two and confirmed against a
> reproduced live-network failure, sits inside this repository's own
> UTXO-family coin-layer payment construction, payment-validation
> reconstruction, and spend-secret-extraction functions: none of them
> perform the width-dependent derivation R72A now requires. Each of them
> instead uses the shared `secret_hash` value's raw bytes unconditionally
> — embedding it directly into the fixed-width hash-comparison slot of
> the constructed payment, reconstructing the identical fixed-width
> comparison on the validating side, and comparing an observed spend's
> revealed secret's fixed-width digest directly against `secret_hash`'s
> raw bytes rather than against a derived comparator. UTXO's native
> hash-lock satisfaction opcode is fixed-width and non-configurable and
> is exactly the second case R72A describes, so once the first two gaps
> are closed and a UTXO-paired swap actually receives and stores the
> 32-byte alternate, this third gap makes the constructed payment one the
> native opcode can never be satisfied against — for anyone, including
> the legitimate secret holder — because a fixed-width on-chain primitive
> applied to the real secret can never equal a differently-sized embedded
> value. This is invisible at both construction and validation time
> because validation only reconstructs and structurally compares the
> same (uniformly wrong) expected construction that construction itself
> produced; nothing on either side executes the on-chain primitive until
> an actual spend is attempted, which is the point at which a live swap
> in this defect area was observed to fail, after which the payment
> remains spendable only via the refund timelock. All three gaps — the
> selection gap, the storage-width gap, and this construction/validation/
> extraction-derivation gap — must be closed together for a legacy V1
> swap pairing an R72-governed coin against a UTXO-family coin to
> complete on the honest-spend path; closing any subset moves the failure
> to a different one of the three without removing it. The same class of
> gap is plausible in this repository's other coin families whose native
> hash-lock construction is likewise built on a fixed-width,
> non-configurable primitive rather than an opaque-width comparison, but
> confirming that is outside what this chapter's UTXO-focused reading
> covers.
>
> **Resolved.** All three stacked gaps this finding described are closed.
> The selection gap: the maker machine now calls `select_secret_hash_algo`
> once per swap and persists its result as `secret_hash`
> (`maker_swap.rs`, commit `bfa0e41b3`); the taker machine never computed
> its own value in the first place (it adopts whatever the maker sent in
> the `Negotiated` message, R59), so closing the maker side closes both
> roles. The storage-width gap: both `MakerSwapData::secret_hash` and
> `TakerSwapData::secret_hash` are `BytesJson` (variable-length), not a
> fixed-20-byte type, so a 32-byte value round-trips through persistence
> and the negotiation wire intact. The UTXO construction/validation/
> extraction-derivation gap: `htlc_hash160_comparator` now performs the
> exact R72A derivation -- a 20-byte `secret_hash` is used unchanged, a
> 32-byte one has `RIPEMD160` applied to it once -- and every UTXO
> payment-construction, payment-validation-reconstruction, and
> spend-secret-extraction call site routes through it instead of
> embedding `secret_hash`'s raw bytes (`utxo_common_swap.rs`, commit
> `8ae48f460`). A Sia-paired (or Lightning- or Tendermint-family-paired)
> legacy swap negotiated by this repository today gets the 32-byte
> algorithm and a UTXO counterparty that can actually spend against it.
> This does **not** retroactively fix a swap already persisted with the
> pre-fix 20-byte value -- recovering that swap's payment still fails
> exactly as this finding described, now surfaced as a named error
> instead of a raw parse failure (`SiaCheckIfMyPaymentSentArgsError::
> WrongSecretHashLength`, `SiaValidatePaymentInputError::
> WrongSecretHashLength`) rather than something recovery can act on.
>
> **EVM leg: closed in code and verified in the lab as of 2026-11-08.** The
> "plausible in other coin families" remark above held for the EVM legacy
> swap contract. That contract takes the hash as a `bytes20` argument and
> verifies a spend with `ripemd160(sha256(secret))`, which is exactly the
> second case of R72A. Before this change the EVM coin layer put the shared
> `secret_hash` into that slot unchanged: with the 32-byte alternate the
> ABI encoder accepted the value, the counterparty decoded only its leading
> 20 bytes and refused the payment ("secret_hash arg ... is invalid"), and
> such a payment could not have been spent. Now the EVM layer derives the
> slot value with one helper, `contract_secret_hash`
> (`mm2src/coins/eth/secret_hash_value.rs`): 20 bytes unchanged, 32 bytes
> `RIPEMD160` applied once, any other width an error with the text of the
> UTXO comparator. The payment build (`send_hash_time_locked_payment`, ETH
> and ERC20 arms, `eth_impl.rs`) embeds the derived value and fails before
> building when the width is wrong; the payment validation
> (`validate_payment`, both arms) compares the decoded slot with the derived
> value through `check_payment_secret_hash_arg`, and its error names the
> derived value as the expected one. The swap id (`etomic_swap_id`) is still
> computed over the shared value on both sides, unchanged. Spend and refund
> read the payment's own arguments from the payment transaction, which hold
> the derived value already, and secret extraction reads the revealed secret
> from the spend call, so they needed no change (R72B holds: the maker and
> taker stage graphs pass the shared value unchanged). The 20-byte path is
> byte-for-byte as before. Tests: `eth_secret_hash_tests.rs`, all prefixed
> `r72a_` (helper, payment build for ETH and ERC20 against literal vectors,
> swap id, validation). Run on 2026-11-08: `cargo test -p coins --lib -- eth::`
> passed (425 tests, the new ones included) and the formatting check passed.
> Lab (2026-11-08, build of PR #290, Siacoin against USDC-MON on Monad, 32-byte
> secret hash H32, contract value D20 = RIPEMD-160(H32)): cell A (the maker sells
> SC) and cell A2 (the maker sells USDC-MON) passed, payment and spend, and cell
> B, the refund case (maker USDC-MON, taker Siacoin), passed. In cell B the
> maker's real payment carried D20 left-aligned in the hash slot (payment word 4)
> and the leading 20 bytes of H32 (the value before the fix) appeared in no
> word; the maker's refund transaction carried D20 in its payment-hash slot
> (refund word 2); the maker ended
> MakerPaymentRefunded and Finished with no "secret_hash arg ... is invalid" line
> in either log; the taker never sent its Siacoin payment and ended cleanly. The
> maker's USDC-MON balance was exactly back to its starting amount after the refund (the
> token is not reduced by gas; gas is paid in MON). A run of the build before
> the fix, for comparison, was not done.
>
> The QRC20 legacy swap uses the same contract and the same `bytes20` slot,
> and has the same defect and the same fix, with the same helpers
> (`mm2src/coins/qrc20/swap.rs`). `erc20_payment_call_bytes` derives the slot
> value (a wrong width is an `InvalidParams` error, so no payment is built);
> both the payment build and the validation's expected call bytes come from
> it. `validate_payment` also compares the decoded slot with the derived
> value through `check_payment_secret_hash_arg`, before the call-bytes
> comparison, so the error names the derived value as expected.
> `extract_secret_impl` and `search_for_swap_tx_spend` compare the
> `dhash160` of a revealed secret with the derived value instead of the
> shared one, which for a 32-byte shared value could never match.
> Unchanged, with reasons: the swap id (`qrc20_swap_id`, over the shared
> value on both sides); the refund (`refund_hash_time_locked_payment`,
> `sender_refund_output`) and `wait_for_tx_spend_impl`, which read the
> `secret_hash` of the payment transaction, already the derived value; the
> trade-fee estimate, which uses a 20-byte dummy. The QRC20 path is covered
> by unit tests only (`r72a_qrc20_*` in `qrc20_tests.rs`; run on 2026-11-08:
> 9 passed); the live lab row is Siacoin against an EVM token. The v2 EVM
> swap contracts take 32-byte hashes (`bytes32`) and the TRON V1 path has no
> secret hash; neither is affected.

**R74.** *Which key each side puts on the wire under a global-HD login.*
*(Passed the KDF Dirty Gate on 2026-11-04, measure 0.04. Reference fact, Spec Reader 2026-11-04, rows
`v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A, identical at both.)*
Under a global-HD login (chapter 05 R20) the `persistent_pubkey` of R59, the
own-key field of the start event and the own-key column of the swap
statistics record (R50A) are the node's **internal key** of chapter 05 R16;
each per-coin HTLC public key of R63 is the **coin's own key** -- for a
UTXO-family, QTUM, BCH, SLP, QRC20, EVM or Tendermint coin the key activated
at the coin's `path_to_address`, for a shielded coin the per-swap derivation
of chapter 39 R39.5.6, for Sia the padded account key of R64. No key derived
by hashing the mnemonic string appears anywhere on the swap wire under a
global-HD login. Because the two HTLC keys then differ from the persistent
key, the sender emits shape 3 under R60. The reference performs no
key-consistency check before a swap (chapter 05 R34): the key on the wire is
the key that signs. Under the legacy single-key login all of these are the
one key, and shape 2 results.

> **Compatibility (this repository; not corpus-sourced).** Reloaded's v1
> machines put a hash of the mnemonic string on the wire as the persistent
> key and, for every coin that supplies no swap key (EVM; UTXO-family coins
> activated through the legacy route), as the HTLC key too, so the payments
> that follow are signed by a different key than the one announced. This is
> recorded in plan [`hd-key-unification`](../plans/hd-key-unification.md)
> (items H3 and H4) and is a divergence from R74, not a retained parity
> behavior. Chapter 05 §5.12C (item H3) binds Reloaded to R74's HTLC keys
> and to the UTXO funding address, and §5.12D (item H4) binds it to R74's
> persistent key. A swap that recorded the passphrase hash keeps it
> (chapter 05 R47). Correcting it changes the key Reloaded
> announces for its own swaps and is therefore visible to peers and to swap
> statistics at upgrade; a swap in flight must keep the key its start event
> recorded.

## 51.10 Bound Reference-Version Split

**R67.** *The legacy state machine is identical across both reference
lineages.* For the substrate this chapter binds — the stage sets, the
event sets, the resume maps, the acceptance checks, the refusal
conditions, the message contract, the timeout budgets, the reservation
predicates, and the wire field widths — the `v2.6.0-beta` legacy
contract and the current v3-lineage legacy contract are the same. This
chapter therefore binds a single contract for both, and an
implementation does not need a reference-version switch anywhere in the
legacy swap machines.

**R68.** *Differences that exist are outside this substrate.* Where the
v3 lineage differs in the legacy files it does so only in: the dex-fee
rate and discount policy and the KMD direct-burn policy (on netid 8762
a KMD taker fee has three ranges, dust-only, clamped split and 75/25
split; on netid 6133 it is always a single output), which are bound
by [chapter 08](08-fee-routing-engine.md) R8/R15B and by the network
configuration and are therefore netid-selected, not
swap-machine-selected; the
plumbing by which a watcher-reward amount reaches the coin layer, which
is an internal detail carrying no wire or persisted-log consequence; and
the argument lists of two coin-layer operations, likewise with no wire
consequence. None of these change any rule in this chapter.

> **Status note (2026-12-26, KDF Spec Reader, watcher-families round;
> passed the KDF Dirty Gate on 2026-12-26, measure 0.02; attestation in
> chapter 09 §9.15).** R68 concerns the legacy swap files. The
> coin layer's reward values do differ between the two rows: the fixed gas
> amount, a 1.5 factor that the payer applies at `v3.0.0-beta`, and the
> band in which a validator accepts the reward. These differences reach the
> wire only when a node has the reward variable set, which a released node
> does not by default. At `v3.0.0-beta`, a node with the variable set cannot
> make a reward-form EVM payment at all. [Chapter
> 09](09-watcher-reward-infrastructure.md) §9.10C, items E1 and E2, has the
> details. R68's text stays as written.

**R69.** *Netid applicability.* Because R67 holds, the legacy swap
machines are netid-independent. Netid `8762` and netid `6133` MUST run
the identical legacy state machine. Everything netid-specific that a
legacy swap consumes — the dex fee policy, the dex fee recipient, the
discount ticker set — MUST be reached through the active network
configuration, consistent with the repository-wide rule that
network-specific behaviour is selected by configuration rather than by
divergent code paths.

**R70.** *No silent upgrade.* An implementation MUST NOT allow a v3-era
change to alter any rule in this chapter for netid `8762` without an
explicit, documented compatibility boundary. In particular the boolean
acknowledgement of R33 MUST NOT be widened into a richer refusal type,
and the 33-byte key width of R62 MUST NOT be relaxed, on either netid.

## 51.10A Reference Saved Record of a Legacy Swap: What a Resuming Node Must Accept (passed the KDF Dirty Gate 2026-12-22)

> **Status note (2026-12-22, KDF Spec Reader; maintainer decision of
> 2026-12-22; passed the KDF Dirty Gate on 2026-12-22, measure 0.03;
> attestation in §51.16).** The counterpart of [chapter 52](52-swap-v2-state-machine.md)
> §52.10A for legacy swaps: a database folder that a reference node wrote
> is moved to this project with legacy swaps still running, and the node
> has to load and finish them. This note compares the saved record of the
> rows `v2.6.0-beta` and `v3.0.0-beta` of
> [chapter 02](02-baseline-state.md) §2.15A (identical at both, and at
> the row `PR #2712 (merged 2026-03-04)`) with
> [chapter 44](44-database-persistence-and-migrations.md) §44.8A and with
> this project's reader at origin `dev` as of 2026-12-22. Item 3 lists
> only what this project does not accept or does not keep today. No
> existing sentence of this chapter or of chapter 44 is changed.
>
> **1. Where the record lives.**
>
> 1. *Native build.* The role-tagged record of chapter 44 §44.8A is the
>    per-swap file `SWAPS/MY/<uuid>.json` of chapter 44 R44.9A.10.
>    The swap's row in `my_swaps` (`swap_type` `0`) holds only `my_coin`,
>    `other_coin`, `uuid`, `started_at` and `is_finished`, which is set to
>    `1` when the swap finishes; its `events_json` stays `[]` and its
>    version-two columns stay null. `swap_version` is `1` in rows that
>    existed when the migration step `13 -> 14` ran and null in legacy
>    rows inserted later (all legacy rows of the lab database of
>    2026-12-22 are null). A reader MUST treat a null `swap_version` in a
>    legacy row as `1`.
> 2. *Browser build.* The same JSON record in the object store
>    `saved_swap` of the IndexedDB database `swap`, with its filter row in
>    the object store `my_swaps`.
> 3. *Swap lock.* The per-swap lock file of chapter 44 R44.9A.6 to
>    R44.9A.9, in the same folder.
>
> **2. What matches.** These parts of a reference record read in this
> project's tree as the reference writes them: the record members `type`,
> `uuid`, `my_order_uuid`, `events`, `maker_amount`, `maker_coin`,
> `taker_amount`, `taker_coin`, `gui`, `mm_version`, `success_events`
> and `error_events`; the event envelope (`timestamp`, and `event` with
> `type` and `data`); every event type of chapter 44 R44.8A.3 and
> R44.8A.4; every member of both start events, including the keys
> `taker` (maker role) and `maker` (taker role) for the counterparty's
> key, the amounts as decimal strings, the trade-fee objects, the
> contract-address members (absent when not set), the HTLC public keys,
> and `p2p_privkey` (an array of 32 byte values, or `null`); both
> negotiation payloads; the taker's spend-observed payload (the
> transaction object and the secret); the `wait_until` member of the two
> refund-wait events; and a payment-instructions event whose `data` is
> `null`. A build with the optional new database layout adds a
> `maker_address` member to the record; the release builds the lab ran do
> not, and a reader that does not know it ignores it. The members this
> project adds (the start events' HTLC private keys, `failed_tx`,
> `claim_retry`, `signed_payment`, `signed_taker_fee`) are ignored by the
> reference readers, which refuse no unknown member.
>
> **3. What this project does not accept or does not keep.**
>
> 1. *A refund event with a null payload.* `MakerPaymentRefunded` and
>    `TakerPaymentRefunded` carry `"data": null` when the coin refunds its
>    payment by itself (at both rows, the Lightning coin). This project's
>    reader requires a transaction object and refuses the whole record.
>    Requirement: a reader MUST accept `null` there, meaning the refund
>    completed without a refund transaction of the node's own, and a
>    rewrite MUST keep `null`.
> 2. *The payload of `WatcherMessageSent`.* The reference writes a
>    two-element array: the maker-payment-spend preimage and the
>    taker-payment-refund preimage the taker handed to watchers, each an
>    array of byte values or `null`. This project reads the event, drops
>    the payload, and when it rewrites the record (chapter 44 R44.8A.6)
>    writes the event without a `data` member. The reference readers
>    require the payload of this event, so a record rewritten this way
>    can no longer be loaded by a reference node, and both preimages are
>    lost. Requirement: a rewrite MUST keep the payload as read. (V6 left
>    the payload shape unbound; this item records it.)
> 3. *The fiat price members.* The record members
>    `maker_coin_usd_price` and `taker_coin_usd_price` (decimal strings or
>    `null`) are ignored on read and dropped on rewrite. The reference
>    sets them when the swap completes, so an unfinished record usually
>    holds `null`. Requirement: a rewrite MUST keep them as read.
>
> A record that this project has rewritten after item 3.2 or 3.3 applied
> is no longer the record the reference wrote; a user who moves the
> folder back would meet item 3.2 as a load failure.
>
> **4. What a resumed legacy swap needs besides the record.** Everything
> else the swap needs is in the start event: the maker's secret (or, for
> the taker, the secret it later reads from the maker's spend and stores
> in its spend-observed event), the secret hash, the counterparty's keys,
> the lock times and the contract addresses. The start event stores the
> node's own HTLC public keys, but at both rows no own HTLC private key:
> the node derives the key pair again from the activated coin's key and
> the swap's data, so the resuming node needs the same wallet secret and
> the same activated account and address for both coins. Migration state
> and lock are as in item 1.

> *Status note (2026-12-22, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-22 and 2026-12-23). What this project builds of
> item 3, and of §51.7A.* No sentence above or in §51.7A is changed.
>
> 1. *A refund with a null payload.* `MakerPaymentRefunded` and
>    `TakerPaymentRefunded` read `"data": null` and write it back. Inside
>    the swap it means what the empty transaction identifier of R14
>    means: the payment is refunded, recovery sends nothing, and the
>    recovery status lists the refund as it lists that identifier. The
>    swap's own writers keep writing a transaction or the empty
>    identifier.
> 2. *The watcher payload.* `WatcherMessageSent` keeps its payload in the
>    form of §51.7A R50C item 1.2, `[null, null]` included. A record
>    without the payload, as earlier builds of this project wrote it,
>    keeps it absent; a payload of any other shape reads as absent. This
>    project does not fill the payload yet; the taker side of the watcher
>    work (chapter 09 §9.10B) will. Until then T90 item 1 is tested over a
>    stored record that holds the event.
> 3. *The price members.* Both are kept as read: absent, `null`, or the
>    stored value unchanged. When a swap ends with success, both are set
>    from the completion prices the node fetches once for its statistics,
>    a decimal string each or `null` without a rate (R50C item 1.1).
> 4. *The report.* The published copy, and the copy the node stores in
>    its own statistics first, is taken after item 3 has set the prices.
>    It carries both price keys, `null` where the record has none, and a
>    `WatcherMessageSent` without payload as `"data": [null, null]`, so
>    that no reference receiver refuses it (R50D items 2.4 and 5). The
>    node's own statistics copy is the published copy (R50A item 2) and
>    carries the same form; the node's own record and the RPC answers keep
>    the event as stored.
> 5. *The receiver.* As R50D item 4. A received price fills its price
>    column only when it is a string of plain digits with at most one
>    decimal point, digits on both sides of it, and no sign or exponent.
>    Any other value is kept in the statistics file as received and fills
>    no price column.
> 6. *Null `swap_version`.* No reader of a legacy row reads the column;
>    a row with null is listed and loaded as any legacy row.
>
> Test rows T89 and T90.

> **Status note (2026-12-26, KDF Spec Reader; passed the KDF Dirty Gate
> on 2026-12-26, measure 0.03; attestation in chapter 52 §52.16).**
> *Which legacy events carry `data`, release by release.* Cleared at the
> baseline anchor, at `v1.1.0` of the older lineage, and at the rows
> `v1.0.0-beta`, `v1.0.4-beta`, `v2.0.0-beta`, `mm2-af57160`,
> `v2.2.0-beta`, `v2.4.0-beta`, `v2.6.0-beta` and `v3.0.0-beta` of
> [chapter 02](02-baseline-state.md) §2.15A. *Gate scope (2026-12-26):*
> the other release rows between `v1.0.0-beta` and `v3.0.0-beta` were
> read by the specification author but not compared one by one by the
> gate; where items 4 and 5 speak of "every row" or "any release row",
> that statement is cleared for the rows named here only. `v1.1.0` has
> the event types and `data` forms of the baseline
> anchor; its start objects lack the HTLC key members and `p2p_privkey`,
> and its negotiation objects lack the HTLC public-key members, all of
> which the baseline anchor adds as optional members. Source only.
> It completes chapter 44 R44.8A.2 to R44.8A.5 and item 2 of §51.10A. No
> sentence above or in chapter 44 is changed.
>
> 1. *Envelope.* An event is the object `{"type": <name>, "data":
>    <payload>}`. An event that has no payload is written as `{"type":
>    <name>}`, with no `data` member; no release writes `"data": null` for
>    it. An event whose payload is an optional value that is unset is
>    written with `"data": null`.
> 2. *Maker events and what `data` holds.*
>
>    | `data` | Events |
>    | --- | --- |
>    | absent | `TakerPaymentWaitConfirmStarted`, `TakerPaymentValidatedAndConfirmed`, `TakerPaymentSpendConfirmStarted`, `TakerPaymentSpendConfirmed`, `MakerPaymentRefundStarted`, `MakerPaymentRefundFinished`, `Finished` |
>    | the start object | `Started` |
>    | the negotiation object | `Negotiated` |
>    | a transaction object | `TakerFeeValidated`, `MakerPaymentSent`, `TakerPaymentReceived`, `TakerPaymentSpent` |
>    | a transaction object or `null` | `MakerPaymentRefunded` |
>    | payment instructions or `null` | `MakerPaymentInstructionsReceived` |
>    | `{"wait_until": <integer>}` | `MakerPaymentWaitRefundStarted` |
>    | a swap error | `StartFailed`, `NegotiateFailed`, `TakerFeeValidateFailed`, `MakerPaymentTransactionFailed`, `MakerPaymentDataSendFailed`, `MakerPaymentWaitConfirmFailed`, `TakerPaymentValidateFailed`, `TakerPaymentWaitConfirmFailed`, `TakerPaymentSpendFailed`, `TakerPaymentSpendConfirmFailed`, `MakerPaymentRefundFailed` |
>
> 3. *Taker events and what `data` holds.*
>
>    | `data` | Events |
>    | --- | --- |
>    | absent | `MakerPaymentWaitConfirmStarted`, `MakerPaymentValidatedAndConfirmed`, `MakerPaymentSpendConfirmed`, `TakerPaymentRefundStarted`, `TakerPaymentRefundFinished`, `Finished` |
>    | the start object | `Started` |
>    | the negotiation object | `Negotiated` |
>    | a transaction object | `TakerFeeSent`, `MakerPaymentReceived`, `TakerPaymentSent`, `MakerPaymentSpent`, `MakerPaymentSpentByWatcher` |
>    | `{"transaction": <transaction object>, "secret": <hex>}` | `TakerPaymentSpent` |
>    | a transaction object or `null` | `TakerPaymentRefunded`, `TakerPaymentRefundedByWatcher` |
>    | payment instructions or `null` | `TakerPaymentInstructionsReceived` |
>    | a two-element array, each element an array of byte values or `null` | `WatcherMessageSent` |
>    | `{"wait_until": <integer>}` | `TakerPaymentWaitRefundStarted` |
>    | a swap error | `StartFailed`, `NegotiateFailed`, `TakerFeeSendFailed`, `MakerPaymentValidateFailed`, `MakerPaymentWaitConfirmFailed`, `TakerPaymentTransactionFailed`, `TakerPaymentDataSendFailed`, `TakerPaymentWaitConfirmFailed`, `TakerPaymentWaitForSpendFailed`, `MakerPaymentSpendConfirmFailed`, `MakerPaymentSpendFailed`, `TakerPaymentRefundFailed` |
>
>    A transaction object is `{"tx_hex": <hex>, "tx_hash": <hex>}`; a swap
>    error is `{"error": <text>}`; payment instructions are a one-member
>    object, `{"Lightning": <invoice text>}` or, from `v1.0.4-beta`,
>    `{"WatcherReward": <decimal string>}`.
> 4. *When each event type first appears.* Every event type of items 2
>    and 3 is present at the baseline anchor, except:
>    - from `v1.0.0-beta`: the maker's `MakerPaymentInstructionsReceived`,
>      `MakerPaymentRefundStarted` and `MakerPaymentRefundFinished`, and
>      the taker's `TakerPaymentInstructionsReceived`,
>      `WatcherMessageSent`, `TakerPaymentRefundStarted` and
>      `TakerPaymentRefundFinished`;
>    - from `v2.0.0-beta`: the taker's `MakerPaymentSpentByWatcher` and
>      `TakerPaymentRefundedByWatcher`;
>    - from `v2.2.0-beta`: the taker's `MakerPaymentSpendConfirmed` and
>      `MakerPaymentSpendConfirmFailed`.
>
>    No event type is removed or renamed at any release row, and no event
>    changes between having a `data` member and having none.
> 5. *Payload changes between releases.* There are three, all at
>    `v1.0.0-beta`, plus the payment-instructions form of item 3:
>    1. `MakerPaymentRefunded` and `TakerPaymentRefunded` can carry `null`
>       from `v1.0.0-beta` on; at the baseline anchor they always carry a
>       transaction object.
>    2. The maker start object's `secret_hash` and the secret hash in the
>       taker's `Negotiated` object are a hex value of exactly 20 bytes at
>       the baseline anchor and a hex value of any length from
>       `v1.0.0-beta` on (20 or 32 bytes in practice, §51.9.1).
>    3. Both start objects carry the members `maker_coin_htlc_privkey`
>       and `taker_coin_htlc_privkey` (an object or `null`) at the baseline
>       anchor and no longer from `v1.0.0-beta` on.
>
>    The member rename inside the start objects at `v2.4.0-beta` keeps the
>    stored keys `taker` (maker role) and `maker` (taker role), so it
>    changes nothing stored. Everything else is the same at every row: the
>    transaction object, the swap error, the trade-fee object (`coin`,
>    `amount`, and `paid_from_trading_vol`, read as `false` when missing),
>    contract-address members absent when unset, HTLC public-key members
>    written as `null` when unset, and the `wait_until` objects.
> 6. *What a reference reader accepts.* This follows from the public
>    JSON-serialisation library both rows pin, confirmed in its published
>    source. An event that has no payload is accepted with `data` absent
>    or `null`. An event whose payload is optional is read as unset when
>    `data` is absent. Every other event is refused when `data` is
>    absent, and so is the whole record. A member inside a payload object
>    that the reader does not know is ignored; an event type it does not
>    know refuses the whole record (chapter 44 R44.8A.10 leaves that case
>    to this project).
> 7. *Requirements on a derived reader and writer of this project.* A
>    reader that keeps today's tolerance (chapter 44 R44.8A.2, R44.8A.5
>    and its implementation note) MUST accept:
>    - an event of the "absent" rows with `data` absent or `null`, plus
>      the extra refund-start form that the implementation note after
>      chapter 44 R44.8A.10 names, which no release row writes;
>    - records of the older lineage without the HTLC public-key members
>      and `p2p_privkey`, read as unset;
>    - an event whose payload is optional with an object, `null`, or no
>      `data`;
>    - a secret hash of any length in hex, and start objects with or
>      without the two HTLC private-key members;
>    - payment instructions in either one-member form, or `null`;
>    - `WatcherMessageSent` as in the status note of 2026-12-22 above
>      (item 2).
>
>    A writer MUST write the forms of items 2 and 3: no `data` member for
>    an event of the "absent" rows, and `null` for an unset optional
>    payload.

## 51.11 Invariants

| Invariant                                                              | Bound by      |
| ---------------------------------------------------------------------- | ------------- |
| Failure is an event plus a next stage, never a run-loop error          | R1            |
| Wire output precedes event persistence; persistence precedes next stage | R2, R3       |
| Resume point is a total function of the last persisted event           | R7, R19, R32  |
| Stage handlers tolerate full replay                                    | R7, R17, R29  |
| One runner per swap identifier, lock refreshed faster than its TTL     | R5            |
| Clock-agreement tolerance is exactly 60 seconds on both sides          | R12, R24      |
| Maker locktime uses the multiplier; taker locktime does not            | R10, R22, R25 |
| A negative negotiation acknowledgement is transmitted, once, on seven conditions | R33, R34, R35 |
| A taker in its refund chain claims a taker payment the maker has spent, instead of failing the refund | R31a |
| A completed maker swap (its record holds a confirmed spend of the taker payment) is never refunded, by the manual recovery or on its own | R75, R76, R77, R78 |
| Refusal is broadcast before the failure event is persisted             | R36           |
| No refusal message exists after the negotiation stage                  | R38           |
| Refusal causes the refused taker to penalise the maker for one hour    | R40           |
| Six message kinds in fixed discriminant order, signed, sender-pinned   | R41, R43      |
| Single-slot take-on-read inbox makes repeated broadcast idempotent     | R44           |
| Every receive budget carries a fixed 90-second grace allowance         | R46           |
| Terminal status broadcast is unsigned JSON with a fixed method string  | R48, R49      |
| The maker's secret is redacted from the terminal broadcast             | R50           |
| The terminal report is made on every legacy terminal, privacy coins included, V2 never | R50A item 1 |
| A report identifies by persistent key at most its own author; a privacy-coin party identifies no one | R50A items 3, 5 |
| A reference receiver ignores unknown report members but refuses the whole report on an unknown event type or a missing required member | R50D |
| Reservation exists exactly while the registry entry exists             | R51           |
| A terminated swap reserves nothing, even if it never broadcast anything | R52, R57     |
| Public-key fields are exactly 33 bytes on every chain                  | R62, R63      |
| Ed25519 keys occupy the field by trailing zero pad, read from the front | R64          |
| Secret-hash width is 20 bytes in shape 1, variable in shapes 2 and 3   | R65           |
| Secret-hash algorithm is coin-pair-selected; a native-32-byte-hash-lock coin on either side forces the 32-byte algorithm | R71, R72 |
| The shared secret_hash is never refused, renegotiated, or replaced per leg; each coin family's own construction derives what it needs from it | R72A, R72B |
| Algorithm selection never changes which negotiation shape is emitted   | R73           |
| The legacy machine is identical across reference lineages and netids   | R67, R69      |

## 51.12 Tests

**T1.** *Resume map totality.* For each role, every event type in R19 /
R32 maps to exactly one resume stage or to termination, and the set of
event types accepted by the persisted-log parser (chapter 44 R44.8A.3 /
R44.8A.4) equals the set in the resume map.

**T2.** *Success/error partition.* For each role, the success and error
classifications of R19 / R32 partition the event set with no overlap and
no omission, and the emitted `success_events` / `error_events` arrays
equal the bound vocabularies of R32A.

**T3.** *Refusal on each of the seven conditions.* Seven maker-side
tests, one per row of R34, drive the maker into that condition and
assert that a negative acknowledgement is broadcast exactly once, that a
`NegotiateFailed` event is persisted after the broadcast, and that the
next stage is terminal.

**T4.** *Acceptance is repeated, refusal is not.* Asserts the positive
acknowledgement is re-broadcast on the R45 interval for the duration of
the fee-await stage, and that the negative acknowledgement is broadcast
exactly once with no repeat loop created.

**T5.** *Taker honours the refusal.* A taker driven to the
acknowledgement wait, given a negative value, terminates with
`NegotiateFailed` without sending a fee transaction, and records the
one-hour penalty against the maker's key (R40).

**T6.** *Taker honours the acknowledgement timeout.* The same taker,
given no acknowledgement at all, terminates with `NegotiateFailed` only
after the full 180-second budget of R46 has elapsed — distinguishing the
timeout path from the refusal path by elapsed time.

**T7.** *Clock-skew boundary.* Negotiation succeeds at a 60-second
start-time difference and both refuses and fails at 61 seconds, on both
roles.

**T8.** *Locktime expectation asymmetry.* A maker refuses a reply whose
payment locktime is start plus twice the lock duration, and a taker
fails a negotiation whose payment locktime is start plus one lock
duration — i.e. each role rejects the other role's formula.

**T9.** *Reservation released on pre-transaction failure.* A swap driven
to `NegotiateFailed` (both roles) contributes zero to the reserved total
for both coins immediately after termination, and the maximum tradable
volume returns to its pre-swap value in the same process without a
restart.

**T10.** *Reservation held while running.* The same swap, paused before
its first broadcast, contributes exactly the amounts of R54 / R55 to the
reserved total.

**T11.** *Self-exclusion.* The balance check performed for a swap
excludes that swap's own reservation, so a swap that is already
registered does not fail its own start check.

**T12.** *Trade-fee inclusion rule.* A declared trade fee marked as
payable out of the trading volume contributes zero to the reserved
total, while an unmarked one of the same amount contributes its amount.

**T13.** *Key-field length rejection.* Deserialising a negotiation
payload whose public-key field is 32 or 34 bytes fails with a length
error; exactly 33 bytes succeeds. Both the byte-string and the sequence
input forms are covered.

**T14.** *Ed25519 padding round trip.* For an ed25519-keyed chain, the
derived key field is 33 bytes whose final byte is zero and whose leading
32 bytes equal the native key; validation of that field succeeds;
validation of a 33-byte field whose leading 32 bytes are not a valid
curve point fails; and validation of a field of any other length fails.

**T15.** *Negotiation shape selection.* A node whose two per-coin keys
equal each other and its persistent key emits shape 2; a node whose keys
differ emits shape 3; a receiver resolves both per-coin keys to the
persistent key when given shape 1 or 2.

**T16.** *Secret-hash width.* A shape-1 payload with a 32-byte secret
hash is rejected; a shape-2 or shape-3 payload with a 32-byte secret
hash is accepted.

**T16a.** *Secret-hash algorithm selection.* For a coin pair where
neither side is governed by R72, the emitted `secret_hash` is the
20-byte default algorithm's output on the swap secret. For a coin pair
where an R72-governed coin is the maker, the taker, or both, the
emitted `secret_hash` is the 32-byte algorithm's output, and this holds
independently of which negotiation shape (R60) the same swap emits.

**T16b.** *Per-coin-family construction derivation (R72A).* For a coin
family whose native hash-lock construction verifies via a fixed-width
primitive applied to the raw secret, driving a swap through the 32-byte
branch of T16a produces, on that coin's leg: a constructed payment whose
on-chain construction the real secret actually satisfies; a
validation-by-reconstruction step on the counterparty's side that
accepts the identical construction; and, from an observed honest spend
of it, correct secret extraction. The same three checks pass for the
20-byte branch of T16a on a coin family that requires the opaque-width
form. Both a fixed-width-primitive coin family and an opaque-width coin
family are covered.

**T17.** *Sender pinning.* A correctly signed message from a key other
than the pinned counterparty key leaves every inbox slot unchanged.

**T18.** *Inbox overwrite and take-on-read.* Two successive messages of
one kind leave only the later payload readable, and reading a slot twice
yields the payload then nothing.

**T19.** *Status-broadcast fallback.* A payload that is not a valid
signed envelope but is a valid status object is stored in the
counterparty-statistics store; a payload that is neither is discarded
with no state change.

**T20.** *Secret redaction.* The terminal broadcast of a maker swap that
has revealed its secret on chain contains no secret material.

**T21.** *Replay safety of the payment stages.* Re-entering the maker
payment stage and the taker payment stage after the payment is already
on chain does not broadcast a second payment, and the taker payment
stage does not fail on an expired send deadline when its payment is
already on chain (R29).

**T22.** *Terminal-log resume aborts silently.* Resuming a swap whose
last persisted event is terminal emits no event and takes no registry
entry.

**T23.** *Reference-version equivalence.* The stage sets, event sets,
resume maps, acceptance checks, refusal conditions and budgets asserted
by T1–T22 hold identically when the swap is configured for netid `8762`
and for netid `6133` (R67, R69).

**T24.** *Registry returns to empty (R58A).* Run N legacy swaps to
completion on one node — any mix of maker and taker roles, successful
and failed. After the last run loop exits, the registry has no entries,
the running-swap count is zero, and the reservation total of every coin
is zero. Run N more: the registry's size never exceeds the number of
swaps concurrently running at any instant. A resumed swap (R6) counts
exactly once while it runs and zero after it exits.

**T25.** *Shutdown with a running swap, and store removal (R58A item 3,
R58B).* Stop a node while a legacy swap is in a waiting stage. The stop
completes without waiting for the swap to finish, the registry is empty
afterwards, and the swap's persisted event log is intact and resumes
under R6 at the next start. Separately, after a swap finishes normally
the node holds no message store for its identifier, and a message
addressed to that identifier is ignored.

**T26.** *A privacy-coin swap end publishes a redacted report (R50A
items 1–3).* Run a legacy swap between a shielded coin and a transparent
UTXO coin (for example ARRR against RIN) to each of: success, a
negotiation refusal, and a payment-stage failure, in both roles. On every
termination exactly one R48 object is published on the swap topic by
each side, after the swap is marked finished and before the registry
entry is released (R4); the test MUST fail if the publication is skipped
because either coin is a privacy coin. Repeat for a swap between two
transparent coins and assert the same. A version-two swap on the same
node publishes nothing of the kind. *(Added 2026-10-27 with R50A; passed the KDF Dirty Gate on 2026-10-28.)*

**T27.** *Redaction fields, exactly (R50A item 3).* For a published maker
record: the start event's secret is the all-zero 32-byte value, the
taker's public-key field is all-zero, and when the swap used a per-swap
signing key the maker's own persistent-key field is all-zero and the
ephemeral-key field carries no key; when the swap used the persistent key,
the own persistent-key field is intact. For a published taker record: the
maker's public-key field is all-zero and the same two conditional
redactions apply. In both: every other event, including the negotiation
event's key fields, and every other start-event field equals the stored
record byte for byte; and the node's own stored record (its `my_swaps`
copy) is **not** redacted. The test MUST fail if the two Reloaded-specific
HTLC private-key fields are present with a value. *(Added 2026-10-27 with R50A; passed the KDF Dirty Gate on 2026-10-28.)*

**T28.** *A receiver stores it (R50A items 4–5).* Deliver a published
maker report for an unknown swap identifier to a native-build node: a
`stats_swaps` row is created, `maker_pubkey` equals the maker's persistent
key from the record, `taker_pubkey` is unset, and the two fiat price
columns are set from the price source. Deliver the matching taker report:
no second row; `taker_pubkey` is now set and `maker_pubkey` is unchanged.
Deliver a maker report whose own persistent key is all-zero (privacy-coin
author): `maker_pubkey` stays unset. Deliver the same payloads to a
browser-build node: nothing is stored. Deliver a payload that is neither
the signed envelope nor the R48 object: it is dropped with no store
change. *(Added 2026-10-27 with R50A; passed the KDF Dirty Gate on 2026-10-28.)*

**T29.** *The refund chain claims a spent taker payment (R31a).* With a
taker swap in its refund chain and the chain answers mocked:

1. a spend found on entry emits `TakerPaymentSpent` with the extracted
   secret and continues at `STAGE-SPEND-MAKER-PAYMENT`; the
   refundability wait is not entered and no refund is built;
2. with the wait answering "not yet" and the spend appearing after its
   second step, the same outcome follows after exactly two steps, and no
   refund is built;
3. a refund rejected for a terminal reason, with the spend appearing
   then, gives the same outcome instead of `TakerPaymentRefundFailed`,
   and the rejected refund is not published;
4. with nothing on chain, the rejection ends in `TakerPaymentRefundFailed`
   as R31 states, after the entry look and the post-rejection look;
5. a swap whose record already holds a spend of the taker payment does
   not look and refunds as R31 states;
6. a refund already on chain emits `TakerPaymentRefunded` with that
   transaction, builds nothing and publishes nothing;
7. a refundability check that answers "wait 0 s" five times before the
   payment becomes refundable leads, within the 60-second look interval,
   to no look besides the one on entry, and the refund goes through;
8. a search that fails, a spend whose secret cannot be extracted, and a
   search that does not finish within its bound each leave the chain as
   R31 states (a terminal rejection still ends in
   `TakerPaymentRefundFailed`; an accepted refund still ends in
   `TakerPaymentRefunded`).

*(Added 2026-10-29 with R31a; items 7 and 8 added 2026-10-30 after
review.)*

**T30.** *The transaction-helper receiver unwraps the envelope (R50B).* A
transaction's bytes signed as a transaction-helper message yield exactly
those bytes, which are what is broadcast; a bare transaction and an envelope
with a changed signed byte are both refused.

**T31.** *HD login keys on the v1 wire (R74).* Under a global-HD login, a v1
swap of a UTXO coin activated at a non-default `path_to_address` and a v1
swap of an EVM coin shall each emit a shape-3 negotiation payload whose
`persistent_pubkey` is the internal key and whose per-coin HTLC key is the
coin's activated key; the payment, spend and refund transactions of each
shall verify against that HTLC key; and no field of the payload shall equal
a key derived by hashing the mnemonic string.

**T32.** *Refusal to refund after the maker's own spend (R75-R78).* A maker
swap whose log ends in `Finished`:

1. with the record holding `TakerPaymentSpendConfirmed`, the maker payment
   unspent and the refund time passed, a call refuses, the text says that the
   taker payment spend was sent and confirmed, and no transaction is built or
   broadcast;
2. with the same record and the refund time not passed, a call refuses the same
   way;
3. with the same record and the maker payment spent, a call refuses the same way
   and builds nothing;
4. after any of these calls the log, the status and the recoverable flag of the
   swap are unchanged;
5. a swap that has not terminated is refused by the "must be finished" guard,
   and a swap whose record holds the refund of the maker payment is refused as
   not recoverable;
6. a swap without a spend is answered as before (R78);
7. with the record holding `TakerPaymentSpent` but not its confirmation, the
   maker payment unspent and the refund time passed, a call refuses, the text
   says that the taker payment spend was sent and that the maker payment belongs
   to the taker, and no refund is built or broadcast;
8. with the same record and the refund time not passed, a call refuses the same
   way, with the same text;
9. with the same record, the maker payment spent and the taker payment unspent,
   a call spends the taker payment, as for a swap without a spend;
10. with the same record, the maker payment spent and the taker payment already
    spent, a call refuses and builds nothing;
11. with the same record and the maker payment refunded on the chain, a call
    refuses as for a swap without a spend.

Existing unit tests that cover items 1 to 3 and 5:
`test_recover_funds_should_not_refund_on_the_successful_swap` (items 1 to 3),
`test_recover_funds_maker_swap_not_finished` and
`test_recover_funds_maker_swap_maker_payment_refunded` (item 5).

**T33.** *The stale-tip warning (R79-R81).* With a height source and a clock
that the test controls:

1. a height that has not changed for 59 minutes of observation gives no
   warning; at 60 minutes it gives exactly one, naming the ticker, the
   height and 60 minutes;
2. while the height stays the same, no second warning before 120 minutes; at
   120 minutes a second one, naming 120 minutes;
3. a change of height gives no warning and starts a new stall clock; a stall of
   59 minutes after the change gives none;
4. a read that fails, or does not finish before the sleep of its step ends, is skipped: it neither warns nor resets the clock, and the
   observation after it counts from the last successful read;
5. the first observation of a wait only records the height;
6. the text of the warning contains the ticker and no address, URL or host;
7. in the maker's and the taker's refund wait the sleep is cut into slices of
   at most 5 minutes, the height is read once per 5-minute period (not once per
   shorter step), the total sleep and the refund decision are those of the
   unchanged wait, and the warning is written once the stall reaches 60 minutes.

**T34.** *The refund chain's look asks every Electrum server (R31a, status
note of 2026-11-21).* With a taker swap in its refund chain and an
Electrum-backed taker coin whose spread search fails, or finds nothing,
while another server of the coin's rank holds the maker's spend of the taker
payment:

1. the look on entry emits `TakerPaymentSpent` with the extracted secret
   and continues at `STAGE-SPEND-MAKER-PAYMENT`; no refund is built;
2. the same outcome follows from the look after a refund rejected for a
   terminal reason, and the rejected refund is not published;
3. a refund of the taker payment found on another server emits
   `TakerPaymentRefunded` with that transaction and ends the chain;
4. when every server fails, does not answer within the shared bound, or
   finds nothing, the chain continues as R31 states;
5. a taker coin that is not Electrum-backed makes its single search only.

*(Added 2026-11-21 with the status note under R31a.)*

**T35.** *A restart before the outcome of the claim is saved (R82, status
note of 2026-11-21).* With a maker swap restored from a saved log that ends at
`TakerPaymentValidatedAndConfirmed`, the taker payment known:

1. the restored swap resumes at `STAGE-SPEND-TAKER-PAYMENT`;
2. the claim is sent again and the send fails (the claim sent before the
   restart is already on the chain): `TakerPaymentSpendFailed` is recorded, the
   refund stage searches the taker payment, finds the maker's confirmed claim,
   records `TakerPaymentSpent` and `TakerPaymentSpendConfirmed` and finishes
   without building a refund;
3. the same log after four fifths of the lock duration have passed:
   `TakerPaymentSpendFailed` is recorded without a send, and the outcome is as
   in item 2;
4. the same log with nothing found by the search: the refund is built once the
   maker payment's refund time has passed.

A second send that is accepted records `TakerPaymentSpent`, and the wait for
the claim's confirmation decides as before; T35 has no item for it.

*(Added 2026-11-21 with the status note under R82.)*

**T36.** *Reference characterization: where the secret is read and whether
it is compared (R85, R86, R89 item 6, R90 item 4, R91).* These items
describe the reference; they are not acceptance tests for a Reloaded check
that is stricter. Given a spending transaction and the swap's secret hash:

1. ETH/ERC20: a transaction whose call input is a `receiverSpend` call
   yields the third argument, whether or not it hashes to the secret hash; a
   transaction with any other call input yields an error, whatever its logs
   hold;
2. QRC20: a transaction with two `receiverSpend` outputs, of which only the
   second hashes to the secret hash, yields the second secret; with none
   that hashes, an error;
3. UTXO and SLP: a transaction whose matching 32-byte push stands in an
   input other than the first, or at a position other than the second
   element, yields that push; a transaction whose 32-byte pushes do not hash
   to the secret hash yields an error;
4. Tendermint: a transaction whose first message is a claim yields its
   secret, whether or not it hashes to the secret hash; a transaction whose
   claim is the second message yields an error.

**T37.** *Reference characterization: how a spend or a refund is found and
classified (R87, R89 items 1–5, R90 items 1–3).*

1. ETH/ERC20: a `ReceiverSpent` log of the swap contract whose data begins
   with the swap id gives *spent* with the transaction the log names; a
   `SenderRefunded` log likewise gives *refunded*; with both in one window,
   *spent*; the receipt of the named transaction is not requested;
2. ETH/ERC20: the wait returns for a `ReceiverSpent` log only and keeps
   waiting through a `SenderRefunded` log until its deadline;
3. QRC20: a payment transaction without a confirmation, or whose
   `erc20Payment` receipt has an `excepted` value other than none, gives an
   error; a spend candidate is taken from a receipt that holds the event log
   and is matched by a `receiverSpend` call in any output of the same
   transaction; the candidate's `excepted` value is not read;
4. UTXO and SLP: a spending transaction whose second input spends the swap
   output is classified by that input's signature script (empty push as
   third element: *spent*; the number one as second element: *refunded*;
   neither: an error), whatever the first input holds; the swap output is
   output 0, and output 1 for an SLP token.

**T38.** *Reference characterization: refund eligibility (R88).* With a lock
time `L`:

1. ETH/ERC20, QRC20, SLP and Tendermint: at local time `L` the answer is to
   wait one second; at `L + 1` the answer is *refundable*; no request to the
   chain is made for the answer;
2. a standard UTXO coin, BCH and the QTUM base coin (not KMD): at local time
   `L − 5000` the answer is to wait 3600 seconds without a request to the
   chain; at local time `L + 10` with a median time past of `L` the answer is
   to wait one second; with a median time past of `L + 1` the answer is
   *refundable*.

*(T36–T38 added 2026-11-22 with §51.6E; gate status as §51.6E states.)*

**T44.** *The recovery record (R101, R102).* With stub coins and a legacy
swap, for the maker and for the taker:

1. a call refused by the clock ("Too early to refund") writes an entry with
   `broadcast` `none`, the stage the attempt was in, the answered text as
   `error`, and no `action`, `coin`, `tx_hash` or `tx_hex`;
2. a call that ends before its first stage (a coin of the swap is not
   activated) writes an entry without `stage`, with `broadcast` `none`;
3. a refund whose send returns the transaction writes `accepted` with
   `RefundedMyPayment`, the coin, the hash and the hex, and no `error`; a
   claim likewise with `SpentOtherPayment`;
4. a send that ends with an error that kept the transaction writes
   `unknown` with the action, the coin, the hash, the hex and the text; a
   send that ends with an error without a transaction writes `unknown` with
   the action, the coin and the text, and no hash or hex;
5. the total bound reached in a stage that sends writes `unknown`; reached
   in any other stage it writes `none`;
6. three equal refusals in a row leave one entry with `repeats` 3, the
   `started_at` of the first and the `ended_at` of the third; a different
   refusal after them adds a second entry;
7. with 50 entries of which the oldest holds a transaction and the second
   holds none, one more entry removes the second;
8. a store opened anew on the same directory answers the same entries;
9. with a store that cannot be written the call answers exactly as with one
   that can, and one error line names the uuid;
10. the bytes of the saved swap are the same before and after each of these
    calls.
11. each of these calls logs the line of R101 once, with the state, the
    action, the coin and the hash of its entry.

For a swap of version two: an answer of items 4 and 5 of the status note of
2026-11-26 in §51.6D writes `none` without `stage`; a refund that was
broadcast writes `accepted`.

**T45.** *An attempt runs to its end, one at a time (R103, R104).* For a
legacy swap: a call whose caller stops waiting while the attempt is in a
stage still writes its entry; a second call while the first runs is answered
at once with the text of the version-two guard, enters no stage and writes
no entry; after the first has ended a further call runs.

**T46.** *The recovery status (R105).* With no coin activated: the result
for a legacy maker swap and a legacy taker swap holds every member of R105,
with `refund_not_before` equal to the own payment's lock time plus 3,700;
`recorded_by_swap` names the refund or the claim of the saved events with
its source; `attempts` gives the entries of T44 in order;
`recovery_running` is true while an attempt runs and false after it. For a
swap of version two the result has no `refund_not_before`, and an entry of
`recorded_by_swap` has `tx_hex` and no `tx_hash`. A uuid without a
saved swap is an error in both forms of the method. No call of the method
changes a file of the saved swap or of the record.

*(T44–T46 added 2026-12-06 with §51.6H, Reloaded-original.)*

**T47.** *The entry before a broadcast (R114, R115).* For each covered
path, over a scripted server: the built transaction is handed over before
the broadcast is asked for; a server that takes the transaction gives
*accepted*; a light-wallet server's refusal and an Electrum error answer
with code 1 give *refused* with the text; no answer, a connection error and
an Electrum error answer with another code give *unknown*, and so does
every failure through a client that is not an Electrum client; with no
attempt running, the path's calls, result and error are the same as before.
For the common UTXO path with the fee retry: a first transaction refused
for its fee and a second one taken hand over two transactions, the first
with *refused*. For a recovery attempt of a legacy swap, maker and taker,
with a stub coin that hands over as a covered path does:

1. at the moment the stub is asked to broadcast, the record on disk holds
   the entry of the attempt with `broadcast` `sending`, the action, the
   coin, the hash and the hex;
2. after the attempt the record holds one entry for it: `accepted` when the
   server took the transaction, `refused` with the text when it refused,
   `unknown` when the broadcast ended any other way or at the total bound;
3. with a store that cannot be written the transaction is broadcast all the
   same, the call answers as with a store that can, and the error line
   names the uuid;
4. a second transaction of the same attempt leaves one entry that carries
   it, with the first in `refused_before`;
5. a record whose last entry reads `sending`, read with no attempt running,
   is answered by the status method as it is stored;
6. each write logs the line of R101 with the state written;
7. a send path that hands nothing over writes its entry as T44 says.

**T48.** *The recovery preview (R116).* For a legacy maker swap and a
legacy taker swap with stub coins: before the refund time the member is
`would_refuse` with, as `error`, the text `recover_funds_of_swap` answers at
that moment; after it, with the payment unspent, it is `would_send` with
`RefundedMyPayment` and the coin, and has no `error`; with the other payment
to claim it is `would_send` with `SpentOtherPayment`; in none of these cases
is a send of the stub coin called, an entry written or a file changed; a
coin that is not activated gives `would_refuse` with the text of that case;
while a preview runs, a `recover_funds_of_swap` call is refused with the
text of R104, and while an attempt runs the preview is `would_refuse` with
that text; without the member, and with it false, the result has no
`recovery_preview` and no coin is reached; for a swap of version two a
request with the member true is an error with the text of R116 in both
forms of the method; the three log lines appear with their texts.

**T49.** *A repeated recovery with `use_recorded_tx` (R117).* For a legacy
swap, maker and taker, with a stub coin that is covered, with the member
true:

1. an empty record: the attempt runs as without the member;
2. the recovery finds its payment refunded by a recorded transaction: the
   call answers the action, coin, hash and hex of that entry in the shape
   of a successful recovery, no send of the stub is called, and the entry
   is `found`; the same for a claim found, and for the maker's own claim
   of the taker payment found before a refund;
3. the recovery finds a spend whose id is not recorded: the answer is the
   one without the member;
4. the recovery reaches a send, and the record holds a transaction of that
   action and coin whose entry is not `refused`: the bytes of the newest
   such transaction are broadcast again, the record holds `sending` at
   that moment, and no build of the stub is called. Taken: the success
   shape and `accepted`. Refused, with a stub that answers for the
   transaction by its id: the success shape and `found`. Refused
   otherwise: the stub builds and sends as without the member. No answer:
   the error text of R117 item 4, and the entry is `unknown` with that
   transaction;
5. the recovery reaches a send, and the only recorded transaction of that
   action is in an entry that is `refused`, or is of the other action: the
   stub builds and sends as without the member, and nothing is broadcast
   again;
6. an entry with `origin` `swap` is taken like any other;
7. a recorded transaction on a coin that is not covered: the refusal text
   of R117 item 2, no stage entered, entry `none`; a record that cannot be
   read: the second refusal text of R117 item 2, no stage entered; recorded
   bytes the coin cannot read: the error text of R117 item 5, nothing
   sent, entry `none`;
8. a swap of version two: the refusal text of R117, entry `none`;
9. the member absent or false: every case of T44 as before, and a spend
   found that is recorded is answered with the error text as before.

The stage `send_recorded_again` appears in the entries of case 4, and the
log lines of R117 item 6 appear with their texts.

**T50.** *The run's own entry (R118).* In the run of a legacy swap with a
stub coin, for each of the four sends: a step that ends with its failure
event after an error that kept the transaction adds one entry with `origin`
`swap`, `broadcast` `unknown`, the action, the coin, the hash, the hex and
the text of the event; an error without a transaction adds none; a refund
that is refused for its lock time and sent again adds none for the refused
send; the events of the swap and the bytes of the saved swap are what they
are without this rule; with a store that cannot be written the run ends as
it would have, and one error line names the uuid. An entry stored without
`origin` reads as `recovery`, and every entry of an attempt is written with
`origin` `recovery`. Two writes to the record of one swap that are started
together both end up in the record.

*(T47–T50 added 2026-12-07 with §51.6J, Reloaded-original.)*

**T51.** *The names given to the lock-duration rule (R124, R127).* Without
a node:

1. a maker order with base `BTC-segwit` (orderbook ticker `BTC`) and rel
   `LTC-segwit` (orderbook ticker `LTC`) gives the rule `BTC` and `LTC`,
   and the same pair the other way round gives `LTC` and `BTC`; the lock
   duration is four times the base value under the settings form with no
   notarization flag set, and ten times under the plain form;
2. a taker order gives the same two names in the same roles for both
   actions of the order, with the same lock durations, and the two sides
   of one match give the rule the same coin in the same role;
3. an order that holds no orderbook ticker names each coin by its own
   ticker: `BTC` gets the factor, `BTC-segwit` held that way gets none,
   and a pair of two coins outside the list gets the base value;
4. `LTC-segwit` with the orderbook ticker `LTC`, against a coin outside the
   list, gets the base value.

*(T51 added 2026-12-08 with the as-built note of §51.6K, clean side.)*

**T52.** *The taker's confirm stage (R128, R129, R131).* With a scripted
maker coin and clock:

1. after the claim, the run goes to the confirm stage, not to the finish;
   a confirmed claim gives `MakerPaymentSpent`, `MakerPaymentSpendConfirmed`
   and `Finished`, in that order;
2. a swap resumed with `MakerPaymentSpent` or `MakerPaymentSpentByWatcher`
   as its last event reads the latest claim of the record;
3. the read asks for the swap's maker-coin confirmation count, without
   notarization;
4. a claim that is not confirmed is read again every 15 seconds and is never
   sent again;
5. the deadline is the maker payment locktime plus 3700 seconds when the
   stage starts before that locktime, and the stage entry plus 3700 seconds
   when it starts later;
6. at the deadline the run records `MakerPaymentSpendConfirmFailed` and
   `Finished`, with no `TakerPaymentWaitRefundStarted`. No refund is built
   and the refundability check is not asked;
7. the text of that event opens with the fixed phrase of R131 item 3,
   names the coin, the claim hash and `recover_funds_of_swap`, and holds no
   server address or node text;
8. the warning of R129 is written once per wait.

> **Status note (2026-12-17, clean side).** Items 5 and 6 no longer hold:
> the stage has no deadline (T74). Item 4 holds for a claim that a node
> holds. No sentence above is changed.

**T53.** *Claim resend (R130).* With a scripted EVM coin whose read answers
with the marker of R128 item 3:

1. a claim that was mined and failed is sent again after a look that finds
   nothing. The resend writes no event, and the next read reads the new
   claim;
2. a confirmed resend ends the stage as T52 item 1 does; the record holds
   one `MakerPaymentSpent`;
3. three resends that were all mined and failed end the stage at once
   with `MakerPaymentSpendConfirmFailed`, before the deadline;
4. a restart after two resends starts a new count of three. When the first
   read of the recorded claim answers mined and failed, a look that finds a
   spend with the swap's secret adopts it, sends nothing and reads it, and
   a look that finds nothing leads to a resend;
5. a look that finds the maker's refund ends the stage at once, and a look
   that is undetermined sends nothing and is not an attempt;
6. a failed send counts as an attempt and writes no event; when the error
   kept the transaction, it adds a recovery-record entry with `origin`
   `swap` and action `SpentOtherPayment`;
7. one read is followed by at most one attempt, and the next read comes 15
   seconds later;
8. a watcher's claim that was mined and failed leads to the taker's own
   claim, which counts as a resend.

> **Status note (2026-12-17, clean side).** Item 3 no longer holds for the
> taker: after three resends the next ones are an hour apart (T74 item 9).
> In item 5 the refund ends the stage once it is confirmed.

**T54.** *Saved swaps and the refund stages (R132).* For each row of the
table of R132, a record ending with that event resumes as the table
states. In particular:

1. a record that ends with `MakerPaymentSpendConfirmFailed`,
   `TakerPaymentWaitRefundStarted` or `TakerPaymentRefundStarted` after a
   claim that is not confirmed reaches the confirm stage. It writes no event
   for the hand-over, builds no refund and makes no look of R31a;
2. a record that holds `TakerPaymentSpent` and ends with
   `MakerPaymentSpendFailed`, with no claim, reaches the claim stage of
   R137 and builds no refund;
3. a record without `TakerPaymentSpent` that ends with
   `TakerPaymentWaitRefundStarted` enters the refund chain as R31 and R31a
   state;
4. a record that ends with `TakerPaymentRefunded` is finalized without a
   build.

**T55.** *Agreement (R134).* Over two scripted nodes of a coin under R100:

1. both nodes reporting the claim as mined and failed lead to a resend;
2. one node reporting it failed while the other reports it pending or
   unknown leads to no resend, and the stage reads again;
3. with `swap_evidence_node` set, that node's answer alone is taken;
4. a read still undetermined at the deadline ends the stage with a text
   that names the fix;
5. confirmations shown by one node only do not end the stage.

**T56.** *The maker's resend (R133).* With a scripted EVM taker coin:

1. a claim of the taker payment that was mined and failed is sent again
   after four fifths of the lock duration have passed;
2. the resend writes no event, and the record keeps one
   `TakerPaymentSpent`;
3. a confirmed resend gives `TakerPaymentSpendConfirmed`;
4. after three resends of a run that all failed, the run records
   `TakerPaymentSpendConfirmFailed` and `MakerPaymentWaitRefundStarted` at
   once, and the refund chain makes the look of R82 before it builds the
   refund. A look before a resend that finds the taker's refund does the
   same at once;
5. a claim that is not confirmed by the cut-off follows R19 and R82 as
   before;
6. the read asks for one confirmation, and for none when the swap's
   taker-coin setting is zero.

**T57.** *Flag, recovery and preview of the taker (R135).*

1. *The flag:* `recoverable` is false for a record with a claim and
   `MakerPaymentSpendConfirmed`, and for a record that ends
   `MakerPaymentSpent`, `Finished` (the form before this section). It is
   true for a record that ends `MakerPaymentSpent`,
   `MakerPaymentSpendConfirmFailed`, `Finished`, and for a record saved by
   the reference that holds the confirm-failed event and a failed refund.
2. *The guard:* `recover_funds_of_swap` refuses a record with
   `MakerPaymentSpendConfirmed` before any chain read.
3. *Claim without confirmation, or an old record with a claim:*
   - a maker payment found unspent gets the claim sent again
     (`SpentOtherPayment`);
   - a spent one gets the error naming the transaction;
   - a refunded one gets its error;
   - an undetermined search gets an error and nothing is built.
4. *The preview* answers `would_send` and `would_refuse` for the same cases.
5. *The status:* `recorded_by_swap` lists the one recorded claim after a
   run that sent its claim again, and the recovery's claim appears in
   `attempts`.
6. *No event:* the recovery appends no event.
7. *The gas limit:* the recovery's claim on an EVM coin uses three times
   the normal limit when the record holds a claim, and the normal limit
   when it holds none.

> **Status note (2026-12-17, clean side).** In item 1, a record that is not
> finished, holds `claim_retry` and holds no claim has the flag as well
> (T75).

**T58.** *Families (R136).*

1. An EVM coin's single-node read and agreed read each give the marker for
   a receipt with a failed status.
2. A QRC20 coin's single-server read and agreed read each give the marker
   for a mined swap contract call with an `excepted` value other than none,
   and not for one with none.
3. A UTXO coin's read never gives the marker, and its stages never send
   again.

*(T52 to T58 added 2026-12-09 with §51.6L, clean side; T53, T54, T56 and
T57 amended and T59 to T62 added on 2026-12-10 with decisions LKJ to LKQ.)*

**T59.** *The higher gas limit (R130 item 10).* With a scripted EVM coin
and a scripted QRC20 coin:

1. the first claim uses the normal limit;
2. resend attempts 1, 2 and 3 of a run use 1.5, 2 and 3 times it, rounded
   up;
3. a restart starts again at 1.5;
4. the limits follow a configured `gas_limit` block when the coin has one;
5. the gas price is the one the coin's price rule gives without a resend;
6. a send refused for funds or for its limit is a failed attempt.

**T60.** *Claim after a failed claim send (R137).* A taker record that ends
with `MakerPaymentSpendFailed` after `TakerPaymentSpent`, on resume:

1. a maker payment found unspent gets the claim sent, `MakerPaymentSpent`
   recorded and the confirm stage entered;
2. a found spend with the swap's secret is recorded as `MakerPaymentSpent`
   with nothing sent;
3. a found refund by the maker ends with `MakerPaymentSpendFailed` naming
   it, then `Finished`;
4. an undetermined look sends nothing and looks again after 30 seconds;
5. three failed sends in a run, or the deadline, end with
   `MakerPaymentSpendFailed` and `Finished`;
6. no refund of the taker payment is built on any path;
7. a claim send that fails in a run, not after a resume, still ends at
   `STAGE-FINISH`.

> **Status note (2026-12-13, clean side).** R145 replaces R137 item 5, so
> item 7 no longer holds: T67 item 1 takes its place. No sentence above is
> changed.

> **Status note (2026-12-17, clean side).** Item 5 no longer holds, and the
> refund of item 3 ends the stage once it is confirmed. Item 4 holds for a
> coin whose claim is not a UTXO-based transaction; also there the first
> send after a resume is made (T74).

**T61.** *The same bytes broadcast again (R138).* With a scripted UTXO coin,
for the taker's and for the maker's confirm stage:

1. an unconfirmed claim is broadcast again with the same bytes 600 seconds
   after the stage began, and every 600 seconds after that, until it is
   confirmed or the deadline passes;
2. a look that finds the payment spent by the current claim broadcasts
   nothing;
3. a look that finds the counterparty's refund ends the stage at once;
4. an undetermined look broadcasts nothing;
5. a refused broadcast changes nothing and writes no event;
6. the same holds for a QRC20 claim;
7. an EVM claim is never broadcast again;
8. with a scripted Sia node, an unconfirmed Sia claim is broadcast again
   with the same bytes at the same pacing, through Sia's own broadcast, and
   only after a look through Sia's own spend search. A look that finds the
   counterparty's refund ends the stage at once, and a look that is not
   answered broadcasts nothing.

> **Status note (2026-12-17, clean side).** For the taker the deadline of
> item 1 and the rule of item 4 no longer hold, and the refund of items 3
> and 8 ends the stage once it is confirmed (T74). For the maker all items
> hold.

**T62.** *The maker's recovery exception (R139).* For a maker record with the
sent claim unconfirmed, the maker payment unspent and the taker payment
found unspent:

1. a recorded claim that reads mined and failed gets the claim sent again
   (`SpentOtherPayment` on the taker coin) with three times the normal
   limit, before the taker payment locktime and after it alike;
2. a taker payment found refunded with a confirmation is answered by R83
   item 1, and a look that is undetermined by R83 item 3; neither sends a
   claim;
3. a recorded claim that reads as pending or not known, or a read that is
   undetermined, refuses as R83 item 4 does;
4. the preview answers `would_send` in case 1 and `would_refuse` otherwise;
5. `recorded_by_swap` lists the one recorded claim, and `attempts` lists the
   recovery's claim;
6. no event is written;
7. a UTXO taker coin never meets the exception.

**T63.** *The fee is signed once (R27a).* With a scripted coin that gives a
new transaction for every signature and notes every broadcast it is asked
for:

1. a fee stage that broadcast its fee and ended before `TakerFeeSent` was
   saved, run again from the saved record, asks for the broadcast of one
   distinct transaction in all, and signs once;
2. a save that fails broadcasts nothing and ends the stage with
   `TakerFeeSendFailed`;
3. saved bytes that cannot be broadcast and are not on the chain end the
   stage with `TakerFeeSendFailed`, and nothing is signed;
4. a coin on the default sends its fee as before;
5. a record of an earlier build loads and runs, and the saved field is in
   no redacted copy of the record;
6. an error text that quotes the saved bytes carries the placeholder;
7. for a UTXO coin: the bytes are saved before they are broadcast, the
   transaction of the repeat of R38.6.6o is saved before its own broadcast
   and spends an input of the refused one, a transaction the backend shows
   is not broadcast again, an "already known" answer counts as sent, and a
   refused broadcast leaves the inputs free;
8. for a shielded coin in Light mode: the same order, the three records and
   the confirmation wait after a broadcast of saved bytes, and a saved fee
   past its expiry height that the backend does not show ends the send;
9. a save that finds other bytes in the record, which this run of the stage
   did not save, is refused, nothing is broadcast and the record keeps its
   bytes; the second save of one send replaces the first; a save of the
   same bytes succeeds.

> **Status note (2026-12-16, Reloaded-original).** *T63 for the families of
> the status note of 2026-12-16 after R27a.*
>
> - *Every family.* The save comes before any broadcast; a save that fails
>   broadcasts nothing, leaves the inputs free and answers an error without
>   a transaction; saved bytes that the backend shows are not broadcast;
>   saved bytes that it does not show are broadcast once, as they are; bytes
>   that are not a transaction are refused, and the error does not quote
>   them; a failed broadcast whose transaction the backend then shows counts
>   as sent.
> - *A UTXO coin.* A repeat whose save fails is not broadcast, and the error
>   holds no transaction and does not say that the repeat was refused. This
>   holds for the first and for the second repeat.
> - *QRC20.* Every repeat at a raised fee rate is saved before its broadcast
>   and spends the inputs of all the refused transactions before it; saved
>   bytes whose input is spent end the send with an error, and nothing is
>   signed.
> - *SLP.* The order is sign, check, save, broadcast, with the guard of the
>   platform coin held. A fee that the check refuses is not saved and not
>   broadcast; saved bytes that it refuses are not broadcast; neither error
>   quotes the transaction. After a broadcast of saved bytes, the next
>   sends of the token and of the platform coin select none of the fee's
>   inputs.
> - *Siacoin.* The saved bytes read back have the id, the outputs, the swap's
>   identifier and the signatures of the sent fee. After new blocks the fee
>   goes out with the new proofs and their basis, its id is the same and its
>   signatures hold. An input on a later page of the list is found; a basis
>   that changes between two pages starts the listing again, and so does an
>   input that is missing after several pages; an input that stays missing
>   ends the send without a broadcast, and the error does not say that the
>   fee was never sent. An
>   input that waited in the mempool at the signature gets its proof once it
>   is mined. No error text quotes the transaction. The plain send makes the
>   same requests as before.
> - *A shielded coin in native mode.* The save runs inside the serialized
>   section of the sends. A broadcast of saved bytes goes through the full
>   node, lists no note, signs nothing and does not open the wallet
>   database. A saved fee past its expiry height fails without a broadcast,
>   unless the node shows it.
> - *An EVM coin and a token.* The saved bytes are the broadcast bytes. A
>   failed save records no nonce. A saved fee that a node returns or that
>   is mined is sent without a broadcast; one that is not taken is
>   broadcast once, and the next send takes the next nonce; one that is
>   gone or mined and failed ends with an error that holds no transaction.
>   After a refusal, an open broadcast, a nonce that is taken or a read
>   that does not decide, the error holds the transaction, and the resumed
>   stage follows it and signs nothing. A coin of the TRON family answers
>   neither call.
> - *The swap.* A run that ended after the save and before `TakerFeeSent`
>   resumes with the saved fee and signs nothing.

**T64.** *The read of a kept transaction (R141).* With scripted EVM nodes
and a kept claim transaction:

1. a transaction that a node returns, and one that is mined and succeeded,
   is held;
2. a transaction that is mined and failed is answered as such;
3. a transaction that no node returns, with its nonce used, is gone;
4. a transaction that no node returns, with its nonce unused, is not taken;
5. nodes that disagree leave the read undetermined;
6. a coin without agreed reads reads through its node failover;
7. a TRON coin, a transaction of another family and a transaction that
   another address signed have no read and no broadcast;
8. a broadcast that a node takes answers held and records the nonce as
   that of an accepted broadcast; a broadcast that no node takes answers
   refused or open.

**T65.** *The wait (R142).* With a scripted read and a scripted broadcast:

1. held at the first ask ends the wait with the kept transaction;
2. mined and failed is held for a claim and gone for a fee and a refund;
3. gone, answered twice in a row, ends the wait without a phrase;
4. not taken is broadcast again, and a broadcast that a node takes is held;
5. a send that every node refused is not broadcast again and ends after
   two asks;
6. not taken past the 120 seconds ends after two asks, with its phrase;
7. an undetermined wait ends at its bound, with the phrase of the bound;
8. nothing is broadcast past the deadline of the step;
9. the lines name the swap, the role, the coin and the step, and no line
   and no stored text carries a text of a node;
10. a send without a kept transaction, and a send on a coin without the
    read, is not followed.

**T66.** *The followed steps (R143, R144).* For the taker fee, the maker's
claim, the maker's refund and the taker's refund, each on a scripted coin:

1. held at the first ask records the success event of the step with the
   kept transaction, no failure event and no entry of R118;
2. not taken and then taken at a broadcast does the same;
3. a send that every node refused fails as before, without a broadcast;
4. not taken past the bound fails as before, with its phrase in the stored
   text;
5. undetermined to the bound fails as before, with the phrase of the bound;
6. mined and failed is held for the maker's claim and gone for the fee and
   the two refunds;
7. a send that is not followed fails at once, as before;
8. the transaction-helper message of a followed claim or refund is sent
   once;
9. the look of the taker's refund (R31a item 3) runs after the wait.

**T67.** *The taker's claim in a run (R145).*

1. a claim send that fails in a run writes no event and is the first send
   of the run;
2. three failed sends of a run end as the resumed stage ends (R137 item 4);
3. the look after a failed first send can end the stage;
4. a later send of the run that kept its transaction is followed;
5. the wait of a claim ends at the stage deadline;
6. on a coin with the read: held at the first ask, and a broadcast that a
   node takes, record `MakerPaymentSpent` with the kept transaction;
   mined and failed is held; a wait that ends without a held transaction
   goes on to the look, with its phrase in the entry of R118;
7. a send that is not followed goes on to the look at once.

> **Status note (2026-12-17, clean side).** Items 2 and 5 no longer hold:
> the tries go on, and the stage has no deadline (T74). In item 6, a wait
> that ends because the state of the claim could not be read is followed by
> another ask, not by a send.

**T68.** *The transaction of a failed send in the events (the status notes
of 2026-12-14 after R50A, after R105 and in §51.6I).*

1. an event of each of the six types with the member is saved, loaded and
   equal; its JSON has `failed_tx` with `tx_hash` and `tx_hex`; the same
   event without the member has no such key;
2. a record saved before this change, whose failure event has `error` only,
   loads, and its event has no member;
3. at each of the six send sites, on a scripted coin: an error that kept its
   transaction gives an event with that transaction's id and bytes; an error
   without one, and an end without a send, give none;
4. the copy for the RPC answers, the copy for the published report and the
   stream's copy of an event keep `tx_hash` and hold an empty `tx_hex`, for
   each of the six events and both roles; every other member is equal, an
   event without a swap error is unchanged, and the saved record is
   unchanged; a member in another failure event loses its bytes as well;
5. `my_swap_recovery_status` lists `failed_sends` in the order of the events
   with the bytes in full, for a maker's and for a taker's record; the list
   is empty for a record without such an event and for a swap of version
   two;
6. a redacted copy is still not imported; a complete record with the member
   is imported and read back with it;
7. without `include_claim_bytes`, and with it false, the item of a claim in
   `failed_sends` has its id and an empty `tx_hex`, for a maker's and for a
   taker's record, while the items of a payment and of a refund have their
   bytes; with it true every item has its bytes; the member is read on both
   surfaces of the method;
8. without `include_claim_bytes`, a claim entry of `attempts` has its id and
   an empty `tx_hex`, and so has each item of its `refused_before`; a claim
   item of `recorded_by_swap` has an empty `tx_hex`, for a maker's and for
   a taker's legacy record, sent by the swap or by a watcher, and for a
   record of version two; an entry without an action that holds a
   transaction answers as a claim entry does; a refund entry, a refund
   item and an entry without a transaction answer as before; with the
   member true every one of them has its bytes; the record file is the
   same, byte for byte, before and after a call.

> **Status note (2026-12-17, clean side).** The taker's claim no longer ends
> with a `failed_tx` in `MakerPaymentSpendFailed` (T74). A record that holds
> one reads and is answered as before.

**T69.** *EVM coins and ERC20 tokens in the recovery record (the status note
of 2026-12-14 in §51.6J).* With scripted EVM nodes:

1. inside a recovery attempt, a claim and a refund hand over the signed
   transaction before a node sees a broadcast, and then the outcome:
   accepted when a node takes it, refused when every asked node refuses it,
   unknown when a node gives no answer about it and when a node answers
   that it already has it while none took it;
2. a send that ends before signing hands over nothing; outside an attempt
   the result, the error and its kept transaction are the same as before;
3. the second broadcast of recorded bytes: taken, and already held by a
   node, answer accepted and record the nonce; refused by every node with
   the transaction held answers found; refused by every node with the
   transaction mined and failed, gone or not taken lets the recovery go on;
   refused by every node with an undecided read, and a node without an
   answer, give the unknown outcome; bytes that are not a transaction of
   the coin's own address give it too and nothing is sent; a second
   broadcast that a node takes starts no look; nothing is signed;
4. an EVM coin and an ERC20 token answer that they are covered, a TRON coin
   answers that it is not;
5. a repeated recovery with `use_recorded_tx` on an EVM coin is not
   refused before its first stage, answers a recorded transaction that the
   recovery finds as the spend, and broadcasts recorded bytes again;
6. the recorded bytes of a legacy and of a type-2 transaction are read
   back as the transaction with the recorded id;
7. in place of the clause of item 3 about the look (the addition of
   2026-12-14 in §51.6J): a second broadcast that a node takes starts one
   look, which asks the nodes for the transaction and sends the same bytes
   again while nodes of fewer than two hosts return it; one that a node
   answers with "already known" starts it too; when every node refuses and
   a node returns the transaction not mined, the look starts and the
   answer is found; when it is mined and succeeded, and at every other
   end, none starts; a second broadcast of the same recorded transaction
   starts no second look; the answers are those of item 3.

**T70.** *A stage that fails while the node is stopping (the status note
of 2026-12-15 after R58B).* For a maker and for a taker:

1. a failure event without a kept transaction, returned while the node is
   stopping, is not saved, causes no ban, penalty, status line or stream
   event, and the run loop exits; the record resumes at that stage;
2. the same event while the node is not stopping is saved as before;
3. a send failure with a kept transaction, returned while the node is
   stopping, is saved and the run loop exits;
4. a success event followed by a failure in one return, while the node is
   stopping, saves the success event only;
5. a success event returned while the node is stopping is saved and the
   run loop exits without starting the next stage;
6. a success event after which the swap has no next stage, returned
   while the node is stopping, is saved and the report is made;
7. every failure event type of both roles is covered, with `StartFailed`
   saved in both roles; the record of a swap that could not start while
   the node is stopping holds `StartFailed` and `Finished`;
8. a failed taker fee while the node is stopping: not saved at the fee
   deadline, for a coin that is not ready, when the record holds the
   signed fee, and when the error has the marker; the resumed stage signs
   no fee when the record holds one, and exactly one after the marker.
   Saved when the error kept the transaction but the record holds no fee,
   for a plain error without the marker, when the save of the fee failed,
   when the record cannot be read before the send, and when a coin has no
   room in its chain of unconfirmed transactions. The event holds no
   transaction in any case.

**T71.** *A kept transaction whose nonce another transaction has (the
status note of 2026-12-16 at the end of §51.6M).* For the maker's claim,
the maker's refund and the taker's refund, on a scripted coin:

1. the nonce taken at two asks in a row, and K gone by a used nonce, give
   one new send: the entry of R118 for K is written before it, and the
   success event holds the new transaction;
2. the nonce taken at one ask and free at the next gives no new send, and
   K that is mined and failed gives none;
3. a second end of this kind ends the stage, after two sends, with an
   entry for each;
4. a claim or a refund that could not be broadcast within the 120 s is
   broadcast at the first ask that allows it, and the end "no node held
   it" comes only after that; one that can never be broadcast ends at the
   bound or at the deadline of the stage;
5. the look before the new claim: a spend is recorded without a new send,
   a refund sends nothing, an undecided look is made again, and nothing is
   sent past the deadline;
6. a spend that the look before a new refund finds ends the stage, and no
   second refund is sent; a new refund that fails while K is held ends
   with the refund event of K;
7. a new send that signs nothing leaves K in the failure event; while the
   node is stopping the event holds no transaction and is not saved, and a
   new send that kept its own transaction is saved with it;
8. a fee and a payment whose nonce is taken at every ask are signed once
   and keep the ends of their waits; the taker's claim makes at most three
   sends;
9. the second broadcast of a recorded transaction: the nonce taken and K
   not held gives a new transaction; K held is answered as found; a
   broadcast that was not made gives the error of §51.6J, and nothing is
   signed.

> **Status note (2026-12-17, clean side).** In item 8, the taker's claim is
> sent until it is in: the limit of three sends no longer holds (T74).

**T72.** *A payment refused for a long chain of unconfirmed transactions (the
status note of 2026-12-17 after R29).* For both roles:

1. the refused payment is accepted after a block as the same bytes, and one
   signature was made;
2. of two payments over one output, the second is signed anew once after the
   first is in a block, and the two are never both valid;
3. with several signed versions, a spent second input gives no new signature,
   also after a restart; a first input spent in a block by another
   transaction gives one;
4. no new signature for a spender that only waits, a spender that is a version
   of the payment (for QRC20 also a reverted one), servers that do not agree,
   an error, and an output that is only missing from a listing;
5. every version is in the record before its broadcast, in each family, and a
   save that fails broadcasts nothing;
6. a run that is cut off after a broadcast signs nothing after the restart
   while that payment can be mined; a restart past the deadline broadcasts
   nothing;
7. a payment found by the search is adopted, during the wait and after the
   deadline;
8. the bytes are in no RPC answer, report, redacted copy or event text;
9. a stop during the wait, right before a signature or during a broadcast that
   fails saves no failure, and the swap resumes at the stage;
10. on a regtest node with stopped blocks, one swap per role goes through after
    one block, with the refused transaction.

**T73.** *The taker's refund whose look ends at its cap (R118, the status
note of 2026-12-17 before §51.6K).* With a scripted coin whose refund send
fails:

1. the error kept the transaction, and the look after it stays undetermined
   until its cap: one entry with that transaction and the text of the
   failure event, and the event holds no transaction;
2. the error kept none: no entry;
3. the look finds the maker's spend, or the payment already refunded: no
   entry;
4. the refund was sent once more because another transaction used its nonce:
   a cap of the look before the new send leaves the one entry of the first
   refund, and a cap of the look after the new send leaves one entry for
   each of the two.

**T74.** *The taker claims until the claim is in (the status note of
2026-12-17 at the end of §51.6M).* With a scripted coin and clock:

1. a claim that is accepted at a late try gives one `MakerPaymentSpent`,
   and `claim_retry` is gone;
2. the pause after each try follows item 3, also around the locktime and
   24 hours after it;
3. a refund that is not confirmed sends nothing and ends nothing; when it
   disappears the claim is sent; a confirmed one ends the stage, and the
   text names a taker payment that is agreed unspent;
4. without an agreed answer a UTXO-based coin sends at the pauses, and an
   EVM coin sends nothing, except once after a resume;
5. each end of the wait for a kept claim is followed by what item 6
   states; while its state cannot be read nothing is signed until 30
   minutes before the locktime, and then one new claim follows a look that
   is agreed unspent;
6. a resumed swap asks about the claim of the recovery record before it
   signs, and its count goes on;
7. a claim that is mined but short of its confirmations is never replaced;
8. in the confirm stage a claim on every coin family ends with the maker's
   confirmed refund, and the kept claim is asked about at most every 600
   seconds, also when every read fails at once;
9. after three resends of a failed claim the next ones are an hour apart,
   and one is made 30 minutes before the locktime;
10. a UTXO-based claim that is refused for its fee is built again;
11. many failed tries leave the newest five entries of the taker's claim in
    the recovery record and every other entry; tries that kept one
    transaction leave one entry; the entries of the maker's claim and of
    the refunds are written as before;
12. a stop during a pause ends the run within two seconds and leaves the
    record unchanged; a send that signed nothing because of a stop is no
    try;
13. `claim_retry` is in the answers of the four methods and not in the
    report to the network, and neither it nor the refusal of
    `recover_funds_of_swap` holds a text of a server.

**T75.** *`recover_funds_of_swap` for a swap that is still claiming (the
second status note of 2026-12-17 at the end of §51.6M).* With a scripted
coin and clock:

1. a call during a pause gives one look and one send, and its answer is the
   claim the swap records;
2. a call during a try waits for that try, and one send is made in total;
3. a call that comes exactly when a pause ends is answered, in a thousand
   repeats;
4. ten calls in a row leave the planned try and the pause after it where
   they would have been; a requested try that ends after the planned moment
   is followed by the pause of the table;
5. each error of item 5 has its text, and none holds a text of a server;
6. a stop of the node and a lost swap lock while a call waits answer it at
   once, each with its own text; a caller that goes away and the bound
   leave the run as it is;
7. a kept EVM claim is asked about in every requested try: one that a node
   holds meanwhile is the answer, and one whose state cannot be read gives
   no second signature in ten calls;
8. the error for a sent claim names the current claim, also after each way
   the confirm stage changes it;
9. `use_recorded_tx`, the preview and `recoverable` answer as items 6 and 7
   state; the preview wakes nothing;
10. a swap in an earlier stage, one without its coins, a finished one and a
    maker's swap are answered as before;
11. a failed requested try leaves one entry in the recovery record.

**T78.** *Swaps that ended while the taker could not claim (the status note
of 2026-12-18 at the end of §51.6M).* With a scripted coin and clock:

1. a reopened swap that is claimed has the whole list of events of a failed
   swap that claimed, `is_success` false and `recoverable` false;
2. each condition of item 1 broken once leaves the saved swap byte for byte
   as it was;
3. a final spend or refund saves the member, and the next start does not
   look; one that is not final saves nothing and is looked at again in the
   next round;
4. a swap of the second ending whose claim is final is settled, and one
   whose claim waits is opened in the confirm stage and writes its final
   claim once;
5. coins enabled late, a candidate without its coins beside one with them,
   a payment worth less than the fee, a token payment, keys that do not
   fit, a lock or guard held elsewhere and a lock lost during the look
   answer as items 2 to 4 state;
6. a stop during the check, and between the entry of item 7 and the member,
   ends at the next start in one entry and the member, or in the resumed
   swap;
7. a call of `recover_funds_of_swap` during the check answers that an
   attempt is running;
8. a run that ends on the maker's confirmed refund saves the member in the
   same write as the failure event; a run that claims after the failure
   event removes it;
9. the kept EVM claim of item 6: a claim of a call in the send stage, an
   older and a newer entry in the confirm stage, and a claim of another
   sender give no second signature while a node holds them;
10. `recovered_later` is present in each answer that item 7 names, for both
    roles, names the transaction that is final, holds one entry after a
    repeated write, and is absent in `active_swaps`, in the report and in
    the other cases of item 7; an unreadable recovery record leaves it out;
11. a saved swap with the member, and a recovery record of an older build,
    are read.

**T79.** *The taker refunds its payment when the maker's refund is confirmed
(the second status note of 2026-12-18 at the end of §51.6M).* With a
scripted coin and clock:

1. both claim stages, with the maker's refund confirmed and the taker
   payment unspent, end with the whole list of events up to
   `TakerPaymentRefunded` and `Finished`, with one refund sent, for a claim
   of a UTXO and of a non-UTXO coin;
2. a look without an answer leads to the refund stages, whose own look then
   decides; a spent taker payment at the first look gives the events of
   before;
3. a spend with a matching secret found by the looks of the refund stages,
   also right before the send, ends the swap without an event and without
   a claim; a spend whose secret cannot be read lets the refund go on, and
   a failed refund leaves the swap recoverable;
4. a resume after the failure event refunds; a swap with `claimed` and an
   older swap without the member keep R132, with no look and no refund;
5. the flag is true after `TakerPaymentRefundFailed` only;
   `recover_funds_of_swap` and the preview refund, refuse on a spend, and
   answer a refund on the chain;
6. a finished swap of the check of item 4 is reopened and refunded when its
   taker payment is unspent, also when its maker payment is worth less than
   the claim fee; settled when it is spent; left unchanged for the next
   round without an answer; and named by its start line.

**T80.** *A legacy swap's own claim is confirmed at the swap's own count
(the status note of 2026-12-19 at the end of §51.6M).* With a scripted coin
and clock:

1. the maker's confirm stage reads for the taker-coin setting (three, one
   and zero); a claim that stays below the count is read until the cut-off
   and ends as R133 item 3 states, without a look, a send, a broadcast or
   a counted attempt;
2. the maker's look after the claim step holds the refund for a spend below
   the count and ends at the deadline with the found-but-not-confirmed
   text, building no refund; a spend at the count, and a spend at one
   confirmation with a setting of zero, record `TakerPaymentSpent` and
   `TakerPaymentSpendConfirmed`;
3. the taker's confirm stage ends as confirmed only when its read reaches
   the maker-coin setting;
4. the check at start-up writes nothing for a claim below the setting, on a
   UTXO-based coin and on another coin, and writes the entry and the member
   once the claim reaches it; with a setting of one it makes no
   confirmation read on a coin that is not UTXO-based.

**T81.** *An EVM refund that the contract shows without a log (the status
note of 2026-12-19 after R118).*
1. *The contract.* Against the swap contract the test suite deploys:
   - a refund by an address other than the payment's sender is refused;
   - the stored payment hash equals this node's computation, for the coin
     itself and for a token.
2. *The taker.* Over scripted nodes on two hosts, both nodes answer state
   3 and the matching hash at the confirmed block, and neither returns the
   log. The taker's refund step ends with `TakerPaymentRefunded` and the
   empty identifier, and sends nothing.
3. *The maker.* The same for the maker: it sends nothing and ends with
   `MakerPaymentRefunded` and the empty identifier.
4. *A refusal of the maker's send.* "Not in the sent state" from one node
   starts the read; with only that node answering, the step ends as
   today.
5. *Nothing concludes in these cases:*
   - a hash that does not match, such as a payment of another sender with
     the same id;
   - state 3 at the tip, but not yet at the confirmed block;
   - only one host answering under a two-host policy.
6. *A log on one node.* When one node returns the log and the other
   answers only the state and the hash, the event carries the log's
   transaction.
7. *Readers of the empty identifier.* After the empty event:
   - no confirmation wait is asked;
   - `recover_funds_of_swap` answers as for a refunded swap and sends
     nothing;
   - `my_swap_status` shows an empty `tx_hex` and `tx_hash`;
   - a saved swap with the event is read again after a restart.
8. *The look of the claim stages.* An answer of a refund without a log
   is a refund in the chain for the look at the taker payment, as a
   refund with a transaction is.

**T82.** *Hosts that can read the swap history (the status note of
2026-12-19 after the keep-alives note of 2026-12-18 under R100).* Over
scripted EVM nodes on three hosts:
- *Two refused hosts:* with two hosts refused, the coin is not ready, with
  `swap_evidence_allow_single_host` `true` and with `false`. Then a maker's
  orders pause, a `buy` is refused with the kind's text, and a taker swap ends
  before its fee. The orders resume when a second host becomes able.
- *Listed with one host:* a coin listed with one host and relaxed by the
  setting is ready while that host is able, and not ready while it is
  refused.
- *Three refused hosts:* not ready.
- *Unknown hosts:* all three unknown is ready.
- *A trusted node:* it is not ready while the trusted node is short at *D*.
- *A running swap:* a swap that is running when the count drops below two
  goes on to its end. Its reads still ask every node.

**T84.** *The recovery looks at a confirmed claim again (the status note of
2026-12-20 at the end of §51.6M).* With a scripted coin and clock, for both
roles:

1. a claim found at the swap's count is refused with the text of before,
   after one look and one read; below the count it is refused as not
   confirmed yet;
2. nothing found: on an EVM coin a new claim is sent; on a UTXO-based coin
   the recorded bytes are broadcast and answered, also when the node holds
   them already; bytes refused for their fee, unreadable, or whose
   broadcast failed on the way (an unknown outcome) are followed by a new
   claim; bytes refused as spent, missing or in conflict are refused, with
   nothing built;
3. the counterparty's refund is refused until it is final, and then the
   own payment is refunded; the taker's record with
   `MakerPaymentSpendConfirmed` only, without the member and the failed
   refund, refunds when its taker payment is unspent and refuses when it is
   spent with the secret;
4. a look that cannot decide, and a spend without the secret, are refused;
5. the preview answers each case as the call does;
6. a second call after a claim that was taken but never mined broadcasts or
   sends again;
7. a maker record rebuilt from the taker's record looks at its claim and
   claims with the secret read from the recorded claim;
8. a record without a confirmed claim is answered as before; each test
   leaves the saved events and the flag unchanged.

**T84a.** *The own payment is read before a claim is sent again (the second
status note of 2026-12-20 at the end of §51.6M).* With a scripted coin and
clock, for both roles:

1. an unspent own payment, and one spent by the counterparty: one read,
   after the look and before the send, and the claim is sent;
2. an own payment refunded, with its transaction and without: refused,
   nothing built, no broadcast, the record unchanged;
3. a read that fails, and a read that does not finish: refused as
   undetermined; a bound of the whole call shorter than the read ends the
   call with nothing built;
4. the preview refuses in the cases of items 2 and 3;
5. the other cases of the look make no read of the own payment.

**T86.** *The fee of a pending claim is raised on EVM coins (the third
status note of 2026-12-20 at the end of §51.6M).* With a scripted coin,
node and clock, for both roles where the stage has the step:

1. the schedule: no raise before 600 s, then every 600 s in the first half
   and every 180 s in the second, also for a claim sent there; none after
   the stage's end;
2. one look before each raise: a found spend, also by an older variant, is
   adopted; a refund ends the stage; a look without an answer sends
   nothing;
3. the replacement keeps the nonce, the gas limit, the call and the
   transaction type, raises each fee field by at least 10 %, rounded up,
   and to at least the current fee;
4. the nonce rule: a mined variant sends nothing; a held variant gives N;
   no variant known with the count at N gives a plain send at N; a count
   past N gives a new claim through the ordinary send;
5. the cap: 10 % of the claimed value on the platform coin; four times
   the first variant's fee for a token without the setting, also after a
   restart whose record starts with a raise; the token setting, read from
   the token's entry, replacing it, 0 without a raise, a malformed value
   refusing the activation; at the cap one warning and no further raise;
6. node answers: "already known" counts as sent; a refusal for the fee is
   the floor of the next raise; a nonce too low sends nothing;
7. the trace: one accepted entry of origin `swap` per variant, the newest
   40 kept; a restart starts from the newest; a mined older variant is
   adopted; the taker's failure limit counts failures only;
8. a TRON coin and the coins that do not raise behave as before.

*Addition of 2026-12-23 to item 5 (the status note of that date at the end
of §51.6M).* Above the cap one replacement whose fee is at exactly the cap,
rounded down, on a legacy and on a type-2 claim, with the tip not above
the fee cap, sent only when each field is a step above the base; a token
with its setting and a token on the default cap alike; nothing sent when
the cap is not a step above; no replacement above the cap, also after a
refusal for the fee; raising goes on after the cap, a refused replacement
at the cap going out again on every second raise; one warning per run; a
token whose setting is 0 never raising; the info line of a replacement at
the cap saying so.

**T87.** *The fee of a pending claim is raised on UTXO-based coins that are
marked for it (the status note of 2026-12-21 at the end of §51.6M).* With a
scripted coin, backend and clock, for both roles where the stage has the
step:

1. the setting: absent or false builds the claim final with its lock time
   and raises nothing; true builds every claim with the sequence
   `0xfffffffd` and the lock time 0; a value that is not a boolean, and
   true on KMD or on a coin of the BCH protocol type, refuse the
   activation; a refund keeps the final sequence and its lock time;
2. the replacement changes only the output value; its fee is the largest
   of the step of 10 %, the rule-4 minimum, the current fee and a minimum
   a node named;
3. the cap: a higher fee becomes exactly the cap where that is enough, and
   nothing is sent where it is not, with one warning per run; a later raise
   goes through when the fees have fallen; no replacement pays more than 10 %
   or leaves less than the dust limit, the immediate second one included;
4. the claim's output spent first: spent in the node's record sends nothing
   and ends raising for the run; absent from the unspent list for any
   variant the backend holds sends nothing that time; a backend that holds
   only an older variant, or none, lets the raise go on; an unreadable
   answer sends nothing that time; a send of the node waits until the
   replacement is answered;
5. node answers: taken or already known counts as sent; a named minimum is
   paid by one immediate second replacement, and a second refusal waits; a
   named minimum from a refused broadcast reaches the next replacement, in
   both roles; a pending claim that does not signal replaceability or is of
   another shape ends raising for the run; missing or spent inputs and any
   other answer send nothing more; a mined variant ends the replacement;
6. a look that finds the pending claim goes on to the raise; a due raise
   runs in the place of the broadcast; a raise that sent nothing leaves the
   broadcast at R138's pace, for both roles; between raises the newest
   variant is broadcast; reads end at the earlier of the two times; a taker
   with only undetermined looks broadcasts and never replaces;
7. the taker's refusal for the fee replaces the claim on a coin with the
   setting, also once after raising has ended, and builds a new one on a
   coin without it; a restart starts from the newest variant;
8. a coin without the setting and the coins that do not raise behave as
   before.

**T88.** *A repeated recovery waits for a recorded refund that can still
be mined (the status note of 2026-12-22 after R117).* With a stub coin
and record, for both roles:

1. a recorded refund that still blocks: the answer is the text of the
   note with the time rounded up, no refund is asked of the coin, and the
   entry is `none`; a second call adds to that entry;
2. the same record after its time: one refund is sent;
3. an entry left as `sending`, an `accepted` entry and an entry of origin
   `swap` hold the refund back; a recorded claim and a refund on another
   coin do not;
4. a claim is sent while a recorded refund blocks;
5. the preview answers `would_refuse` with the same text and writes no
   entry, and `would_send` after the time;
6. a payment found refunded is answered as before;
7. a record that cannot be read, and recorded bytes the coin cannot read,
   do not hold the refund back; a coin without the wait does not read the
   record;
8. a refund past the limit of 180 seconds does not hold the call back and
   does not cancel the wait of another one;
9. the coin: TRX and TRC20 wait until the expiration plus 90 seconds,
   exactly 180 seconds left still waits and 1 ms more does not, a call at
   the second the text names is not held back, and an EVM coin and an
   ERC20 token never wait.

**T89.** *(passed the KDF Dirty Gate with §51.10A on 2026-12-22.)* *A reference legacy record
reads and is rewritten unchanged.* A maker record holding
`MakerPaymentRefunded` with `"data": null`, and a taker record holding
`TakerPaymentRefunded` with `"data": null`, a `WatcherMessageSent` with
its two-element payload, and both fiat price members, load without
error. Appending one event and saving keeps the `null` payloads, the
`WatcherMessageSent` payload and both price members as they were read.
A legacy `my_swaps` row with a null `swap_version` reads as version `1`.

**T90.** *(passed the KDF Dirty Gate with §51.7A on 2026-12-22.)* *The report carries the price members and the watcher payload in
the reference form (R50C, R50D, R50E).* Over a stub coin pair and a stub
price source, capture the report each side publishes:

1. a successful taker swap that published its watcher message: the
   report's record has `maker_coin_usd_price` and `taker_coin_usd_price`
   as decimal strings equal to the completion prices, and a
   `WatcherMessageSent` whose `data` is an array of exactly two arrays of
   integers 0 to 255, equal to the two preimages published on the watcher
   topic; the start-event redaction is as T27;
2. a successful maker swap: both price keys with the completion prices,
   and no `WatcherMessageSent`;
3. a failed swap of either role, and a successful one whose completion
   fetch yields no rate: both price keys present with `null`;
4. every captured report decodes under the strict rules of R50D item 2:
   each event type is in the role's vocabulary, every member that may not
   be `null` is present, and no type without a payload has a non-null
   `data`;
5. a received reference-form report with both prices and the watcher
   payload, plus an unknown member at each level, is stored; with a
   receive-time fetch that yields a rate the stored prices are the
   fetched ones, and with one that yields none they are the prices the
   report carried, in the statistics file and in the two price columns
   (R50D item 4); a report that carried none is stored without prices.

## 51.13 Deferred Work

**D1.** *Migration of the legacy machines onto the chapter-14 runtime.*
The legacy machines predate the persistent state-machine runtime and use
a hand-rolled loop. Migration is possible in principle but would have to
preserve the persisted log shape byte for byte (chapter 44) and the
resume maps of R19 / R32 exactly; it is not in scope.

**D2.** *A structured refusal reason.* R33 binds a boolean. A refusing
maker cannot tell the taker *why* it refused, so a taker cannot
distinguish a clock-skew refusal (retryable after a clock fix) from a
malformed-key refusal (not retryable). Widening the type is a wire break
and is prohibited by R70 on the current netids; carrying a reason in a
new, additively-numbered message kind (R41) is the migration path if it
is ever taken.

**D3.** *Penalty proportionality.* R40 applies the same one-hour penalty
to a counterparty that refused a negotiation for a clock-skew reason as
to one that sent an invalid payment. Differentiating the penalty by
cause is deferred.

**D4.** *Persistent reservation ledger.* R58 records that reservations
are process-local and rebuilt by resume. A persisted reservation ledger
would make the maximum-tradable-volume answer correct across a restart
before resumption completes; not in scope.

**D5.** *Refusal on the receive-timeout condition is unacknowledged.*
R37 requires transmitting a refusal to a peer the maker could not hear
from. Whether the peer hears the refusal is unverifiable, and no
retransmission is specified. A bounded retransmission of the negative
acknowledgement is deferred.

**D6.** *Who acts on the transaction-helper topic.* A node subscribes to a
coin's transaction-helper topic only for a UTXO coin in native mode
([Chapter 55](55-coin-activation-wire-contract.md) R55.4.6), where its own
daemon is an independent path to the network; a relay receives every topic
and today acts on R50B for any enabled coin, so a relay with Electrum-mode
coins broadcasts through the same kind of servers the parties use. Limiting
the receiver to native-mode coins, and confirming what a reference node does
with the message (whether it unwraps the envelope, and whether a relay acts
on a topic it has not subscribed to), are deferred to a Spec Reader pass.

> *Reference answer (2026-11-04; passed the KDF Dirty Gate on 2026-11-04,
> measure 0.04; last clause corrected after micro-run 0.4.0-2c, PASS 0.03).*
> The two questions D6 deferred are answered in the note under R50B: a
> reference node subscribes only for a native-mode legacy activation, acts
> only for a native-mode coin, does not unwrap the envelope and in
> consequence never gets a received helper transaction onto the chain; it
> forwards a received helper message (when it is a relay) only for a coin it
> has not enabled, and it does publish helper messages itself after its own
> spend and refund attempts, exactly as R50B describes for Reloaded. What
> remains of D6 is this project's own choice of receiver scope.

**D7.** *No automatic refund of a completed maker swap, by decision.*
Nothing looks at the maker payment of a completed swap again after
`Finished`, and nothing refunds it (R77). An automatic refund watch was
considered and rejected on 2026-11-07: the maker payment of a completed swap
belongs to the taker. A log line at the end of a completed swap about the state
of the maker payment is not specified.

**D8.** *A refund after a sent spend, under consideration.* R75 item 2 refuses
the refund of an unspent maker payment whenever the record holds a sent spend.
A case it gives up on purpose: the spend was dropped, replaced or reorganized
out of the chain, and the taker refunded the taker payment. The maker then holds
neither payment, and the taker, who knows the secret from the broadcast, can
still claim the maker payment and end up holding both. That is the reverse of
the honesty argument of R75, and it is what makes this item worth deciding. A
later version may allow the manual recovery to refund in that case only, when the
taker payment is shown on its own chain to be refunded and no spend of ours is
waiting in the pool of that chain. That needs a detection per coin family (the
families differ in how a refund is found), must fail closed on any search error,
and needs its own rule and tests; it is under consideration and not specified.
The refund that the run loop makes after the confirmation of the spend failed
(the confirmation wait ends, the log records the failure, and the refund chain
follows) makes no look at the taker payment either; it is a separate decision and
is not changed here.

> **Status note (2026-11-12, Reloaded-original).** The automatic half is
> decided: see R82. The reverse case (claim dropped, taker refunded) stays under
> consideration.

> **Status note (2026-11-12, Reloaded-original).** The reverse case is decided
> for this version: see R83 (manual recovery only; the run loop is unchanged).

**D9.** *The lock duration of a pair with a Lightning taker coin.* The
finding under R127 names two differences that concern only a taker coin
whose name contains `-lightning`: Reloaded's settings form has no case of
R122 item 1, and Reloaded's legacy machines scale the maker leg by a fixed
2 where R10 and R125 state the taker coin's multiplier. They are not
closed by the change that made the names of R124 the rule's input
(as-built note of §51.6K), because either one alone leaves the two sides
with different values. Until both are closed, the two sides of a legacy
swap with such a taker coin, one of them a reference peer, compute
different values, and the swap fails the checks of R125 as it did before
that change. The public coin configuration holds no such coin.
*(Added 2026-12-08, clean side.)*

## 51.14 Baseline Verifications

The following are verifiable against the baseline state defined in
[chapter 02](02-baseline-state.md), commit
`c1d46c0c1592faa0860f704008b2b2381bc3840f`.

**V1.** The baseline tree contains both legacy role machines, their
stage enumerations, their event enumerations, and the six-kind message
envelope of R41. This chapter documents an existing baseline substrate;
it does not introduce one.

**V2.** The baseline tree contains the boolean negotiation
acknowledgement of R33 and the taker-side handling of its negative value
(R26 check 7). The baseline tree does **not** contain any maker-side
path that transmits the negative value. R34 is therefore the rule whose
absence from the present tree must be corrected; the receiving half of
the contract is already present and correct.

**V3.** The baseline tree's reservation predicates are phrased as
transaction-sent questions without a termination short-circuit, and the
baseline running-swap registry is a collection of weak references with
no keyed removal at termination. R51, R52 and R57 are therefore the
rules whose satisfaction requires a keyed registry with unconditional
removal on every exit path.

**V4.** The baseline tree's negotiation public-key fields are
variable-length byte sequences rather than the fixed 33-byte fields of
R62. Verifiable by inspection of the baseline negotiation payload
types. R62 through R64 are therefore tightening rules relative to the
baseline, and are required for interoperability with deployed peers that
reject any other length.

**V5.** The baseline maker refund path is a single stage, whereas R18
binds a three-stage prepare/execute/finalize chain with distinct
persisted events for each. The taker refund path is likewise a single
stage against R31's three. The additional events are already bound as
acceptable persisted values by chapter 44 R44.8A.3 and R44.8A.4, so no
persisted-log migration is implied.

**V6.** The baseline `WatcherMessageSent` event carries no payload,
whereas the reference lineages carry payload data on it. Chapter 44
R44.8A.5 already requires tolerant parsing of this event; this chapter
does not bind its payload shape.

**V7.** The baseline tree's legacy per-swap message store is created at
swap start and never removed, and its running-swap registry is the weak
vector of V3. R58A restores the keyed, owning registry the reference
rows carry; R58B is a tightening relative to the baseline and to both
reference rows alike.

## 51.15 External References

- The hash-time-locked-contract atomic-swap construction that the
  five-stage legacy dance implements; the version tag that selects it is
  bound by [chapter 13](13-swap-version-negotiation.md) R4.
- The publish-subscribe overlay carrying the swap topic; per-netid
  scoping is bound by [chapter 06](06-network-id-seed-node.md) and the
  substrate by [chapter 28](28-libp2p-modernization.md).
- The dex-fee descriptor, its rational arithmetic and its discount and
  burn forms — [chapter 08](08-fee-routing-engine.md).
- The third-party-watcher protocol and its topic naming —
  [chapter 09](09-watcher-reward-infrastructure.md).
- The persisted legacy swap record and its event `type` vocabulary —
  [chapter 44](44-database-persistence-and-migrations.md) §44.8A; the
  aggregate statistics table the terminal report of R48/R50A fills —
  chapter 44 §44.6; and the fiat price snapshot a receiver sets on the
  record — [chapter 42](42-price-service-and-makerbot.md) §42.6.
- The generic persistent state-machine runtime that the legacy machines
  deliberately do not use — [chapter 14](14-state-machine-runtime.md).
- The published JSON serialisation framework's byte-sequence
  serialisation and length-checked deserialisation semantics, on which
  R62 depends.
- Ed25519 public-key encoding (32-byte compressed Edwards point), on
  which R64's padding convention operates.
- The negotiation exchange that precedes this chapter's stage graphs —
  the four-message order-match loop, its selection and timeout
  semantics, and the one-hour counterparty penalty a taker applies when
  negotiation fails — [chapter 59](59-legacy-ordermatch-negotiation.md).
  That penalty is triggered by the `NegotiateFailed` taker event of
  §51.6, so §51.6's refusal conditions are what arm it: ch. 59 R59.5.2
  and R59.5.4 bind the penalty side, and ch. 59 R59.5.4 records that
  reloaded does not yet arm it from this event.
- The per-coin signature-hash selection every signing site of a UTXO
  coin in this chapter's stage graphs goes through —
  [chapter 58](58-utxo-signature-version-and-radiant-sighash.md) §58.2,
  including the sighash byte that the coin's fork-identifier value forms
  (ch. 58 R58.2.5), which this chapter's DEX-fee, payment, spend and
  refund transactions all carry.

## 51.16 Provenance Footer

- *Inputs:* the baseline workspace at the pinned baseline-revision
  commit of chapter 02 (the legacy role machines, the message envelope,
  the negotiation payload shapes and the reservation predicates all
  exist at baseline); chapter 01 (clean-room rules and the canonical
  chapter shape); chapter 08 (the fee descriptor consumed by R13, R27
  and R56); chapter 09 (the watcher topic referenced by R30 and R45);
  chapter 13 (the version tag that dispatches into this substrate);
  chapter 14 (the runtime this substrate is explicitly distinguished
  from); chapter 44 (the persisted event vocabulary this chapter gives
  semantics to); the publicly documented hash-time-locked-contract
  atomic-swap construction; published ed25519 key-encoding
  documentation; published JSON-serialisation attribute semantics;
  behavioural observation of deployed peers on the public mesh,
  including observation of a peer transmitting a negative negotiation
  acknowledgement.
- *Permitted-input classes used:* R1 (baseline source), R3 (external
  public specifications), R4 (dictated wire formats and interfaces the
  project must inter-operate with), R6 (behavioural observation of
  public networks), R7 (independent work).
- *Sibling-allowlist consultations:* none.
- *Addition of 2026-11-07 (Reloaded-original, no Spec Reader input):*
  §51.6A (R75-R78), T32 and D7 rest on the project's own reading of the
  manual-recovery call and on the project's decision DK; they record no claim
  about the reference implementation.
- *Forbidden corpus:* (addition of 2026-10-25: the informative pointer
  after R38 restates chapter 60's corpus-sourced finding that no volume
  check precedes or accompanies negotiation; cleared by the Dirty Gate
  with [Chapter 60](60-trading-floors-and-refusal-contract.md) on
  2026-10-25, attestation in its §60.12.) (Addition of 2026-10-27, KDF
  Spec Reader, passed the KDF Dirty Gate on 2026-10-27: R58A, R58B, T24, T25 and V7 rest on
  the rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A,
  identical at both, compared with the baseline anchor. The facts taken
  are the keyed strong-handle registry, its insertion and removal
  points, the one-step clearing at shutdown without waiting, the
  map-based reads, and the never-removed legacy message store beside a
  removed version-two one. No private identifier, function body, helper
  decomposition, log or error literal was reproduced. Dirty Gate
  clearance (chapter 01 T1, R40): PASS, measure 0.02, no leaks; every
  reference fact confirmed at both rows. *Extent:* the registry lifecycle,
  the shutdown path and the per-swap message stores, five files per row and two
  baseline files, with the row-to-row difference. *Method:* reading of the
  compared regions plus a mechanical regex scan of every added line against
  private identifiers, literals and distinctive phrases; the mechanical gate
  tool was not run (prose). *Measure:* 0.02 against the 0.10 threshold.)
  (Addition of 2026-10-27, KDF Spec Reader, **passed the KDF Dirty Gate on 2026-10-28**: R50A,
  T26–T28, the pointer sentences added to R48 and R50, the two invariant
  rows, the §51.1 range text and the §51.15 item rest on the rows
  `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A, read at both and
  identical at both for every fact stated; The facts taken are: that the report is made on every
  legacy terminal with no privacy-coin suppression and never for a
  version-two swap; that the published object is the complete saved
  record after redaction; the exact redaction set — maker secret,
  counterparty persistent key, own persistent key when a per-swap key
  signed, and the per-swap key itself — confined to the start event; the
  native-only self-store before publication; the native-only receive path
  with fiat prices fetched at receive time; and the own-role-only fill of
  the two statistics key columns on insert-or-update. The Reloaded
  divergence note and the file:line citations in it are from this
  workspace. No private identifier, function body, control-flow
  transcription, helper decomposition, log or error literal was
  reproduced. Dirty Gate clearance (chapter 01 T1, R40): PASS on 2026-10-28, measure
  0.02, no leaks; every reference fact was confirmed at both rows. *Extent:* the
  legacy swap run-loop termination, the terminal swap-status report, its
  redaction, the swap-topic receive path and the swap-statistics store fill and
  backfill; the order-matching site that chooses a per-swap signing key; and the
  version-two swap machines for the absence claim, at `v2.6.0-beta` and
  `v3.0.0-beta` (eleven files per row). *Method:* reading of the candidate
  hunks against the reference regions at both rows, and a mechanical regex
  comparison of every added line against identifier, literal, comment-phrase,
  path and version-control-identifier lists; the mechanical gate tool was not
  run (prose). *Measure:* 0.02 against the 0.10 threshold.)
  (Addition of 2026-10-29: R31a, its invariant row and T29 are a
  Reloaded addition written in a clean session from this workspace's own
  taker refund chain and recovery code and from R30, R31 and R32 of this
  chapter; no reference input was consulted, the rule makes no parity
  claim, and no Dirty Gate pass is needed.)
  (Addition of 2026-11-21: the status note under R31a and T34 are a
  Reloaded addition written in a clean session from the maintainer's
  decision of 2026-11-21, a field report, this project's own reads of public
  LCC and RVN Electrum servers and this workspace's own refund chain and
  Electrum client code; no reference input was consulted, the note makes no
  parity claim, and no Dirty Gate pass is needed.)
  (Addition of 2026-11-22: the status note after the 2026-11-21 note under
  R31a is a Reloaded addition written in a clean session from the
  maintainer's decision of 2026-11-22 and this workspace's own UTXO spend
  search; no reference input was consulted, the note makes no parity claim,
  and no Dirty Gate pass is needed.)
  (Addition of 2026-11-22, a second one: the status note before R31 that
  follows the round-0.5.0-23 note, and the pointer after the 2026-11-22 note
  under R31a, are a Reloaded addition written in a clean session from the
  maintainer's decision of 2026-11-22, the cleared §51.6E and this
  workspace's own secret extraction code; no other reference input was
  consulted, the note makes no parity claim, and no Dirty Gate pass is
  needed.)
  (Addition of 2026-11-22, a third one: the status note after §51.6E R92 is
  a Reloaded addition written in a clean session from the maintainer's
  decision of 2026-11-22, the cleared §51.6E and this workspace's own refund
  gate code; no other reference input was consulted, the note makes no
  parity claim, and no Dirty Gate pass is needed.)
  (Addition of 2026-11-22, a fourth one: the status note after §51.6E R92
  on the QRC20 search is a Reloaded addition written in a clean session from
  the maintainer's decision of 2026-11-22, the cleared §51.6E and this
  workspace's own QRC20 search code; no other reference input was consulted,
  the note makes no parity claim, and no Dirty Gate pass is needed.)
  (Addition of 2026-11-23: the status note after the 2026-11-22 pointer
  under R31a is a Reloaded addition written in a clean session from the
  maintainer's decisions of 2026-11-22 and 2026-11-23, §51.6G and this
  workspace's own refund chain code; no reference input was consulted, the
  note makes no parity claim, and no Dirty Gate pass is needed.)
  (Addition of 2026-11-23, a second one: the status notes after the
  description of `STAGE-VALIDATE-TAKER-PAYMENT`, after R28 and at the end
  of §51.6C are a Reloaded addition written in a clean session from the
  maintainer's decisions of 2026-11-22 and 2026-11-23, §51.6G and this
  workspace's own swap engine code; no reference input was consulted, the
  notes make no parity claim, and no Dirty Gate pass is needed.)
  (Addition of 2026-11-21, a second one: the status notes under R82 and
  R83 and T35 are a Reloaded addition written in a clean session from the
  maintainer's decision of 2026-11-21, an issue report, and this workspace's
  own maker run loop, resume map and recovery code; no reference input was
  consulted, the notes make no parity claim, and no Dirty Gate pass is
  needed.)
  (Addition of 2026-10-30: R50B, T30 and D6 are a Reloaded addition
  written in a clean session from this workspace's own transaction-helper
  sender and receiver and from R43 of this chapter, prompted by a Reloaded
  seed's own log from a field run on the public network, where every
  received transaction-helper message failed to broadcast; no reference
  input was consulted, the rule makes no parity claim, and no Dirty Gate
  pass is needed.)
  Otherwise
  consulted, under the chapter-01 two-team
  clean-room workflow, for upstream parity of the legacy swap state
  machine only — specifically the refusal-transmission conditions of
  R34, the reservation-release mechanism of R51, the fixed-width
  key-field contract of R62 through R64, the refund-chain stage split of
  R18 and R31, the reference-lineage equivalence of R67, the coin-pair
  secret-hash-algorithm-selection contract of R71 through R73 (added
  prompted by a reproduced Siacoin V1-swap failure), and — added in this
  revision, prompted by a reproduced UTXO-family V1-swap spend failure —
  the per-coin-family construction/validation/extraction derivation
  contract of R72A and R72B and the no-refusal clarification appended to
  R72. For R71–R73 and for R72A/R72B alike, both the `v2.6.0-beta`
  legacy reference and the current v3-lineage reference were consulted
  and agree, byte-for-byte identical at the two consulted call sites:
  the selection and per-family derivation are dictated interop
  (R29/R33), reproduced here only as the two-algorithm choice, the
  widest-commitment-wins selection rule, the coin families it currently
  covers, the opaque-width-vs-fixed-width-primitive distinction between
  coin families, and the single-application derivation's cryptographic
  identity with the coin's own on-chain primitive — not as any internal
  function name, argument list, helper decomposition, or per-branch
  internal structure. The same fixed-width-primitive derivation pattern
  was also observed, at both reference points, in this workspace's
  EVM-legacy and QRC20-family coin-layer swap code, confirming R72A's
  two-case shape is the general one and not UTXO-specific; those other
  families' own chapters are not amended here and this observation is
  not a claim about this repository's EVM or QRC20 code, which this
  reading did not inspect. No source text, private helper structure,
  internal decomposition, log or error string, or per-method internal
  table was copied; every rule above is stated as an externally
  observable behavioural or cryptographic requirement.
  (Addition of 2026-11-04, KDF Spec Reader, **KDF Dirty Gate: PASS on 2026-11-04, measure 0.04**:
  R74, T31, the compatibility note under R74, the reference-behavior note
  and code-quality finding under R50B, and the answer note under D6 rest on
  the rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A, identical at
  both. The facts taken are: which key is the v1 persistent key and which key
  each coin family's HTLC public key is under a global-HD login, the
  consequent negotiation shape, and the absence of any key-consistency check;
  and, for the transaction-helper topic, who subscribes, what a receiver
  requires of a message, when it broadcasts, when it propagates, and that the
  receiver parses the whole message rather than the envelope's content. No
  private identifier, function body, helper decomposition, log or error
  literal was reproduced. The compatibility note rests on this repository's
  own code, as inventoried in plan `hd-key-unification`; T31 is Reloaded-original.
  *Dirty Gate clearance (chapter 01 T1, R40).* PASS on 2026-11-04, measure
  0.04, no findings. *Extent:* the legacy swap's negotiation keys under a
  global-HD login and the transaction-helper topic, at `v3.0.0-beta` with
  `v2.6.0-beta` as cross-check; for the whole batch, 30 source files and one
  dependency manifest were read at `v3.0.0-beta`, 29 of them checked by hash
  against the tagged states of both rows. *Method:* side-by-side reading of
  the compared regions against every added or changed line, plus that hash
  check; the gate script was not run because the candidate has no code blocks.
  *Measure:* 0.04, read against the standard that any discretionary finding
  fails a file; dictated-interop and public-surface tokens were excluded from
  the measured set.)
  (Correction of 2026-11-04, KDF Spec Reader micro-run 0.4.0-2c, gated
  2026-11-04, **KDF Dirty Gate: PASS on 2026-11-04, measure 0.03**: the last
  clause of the answer note under D6, the last sentence of the code-quality
  finding under R50B, and the label of R50B. The micro-run re-read the rows
  `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A, identical at both,
  only to establish whether the reference publishes transaction-helper
  messages itself and when a relay forwards a received one: it publishes after
  its own spend and refund attempts as R50B states, and it forwards only for a
  coin it has not enabled or for bytes that parse as a raw transaction of an
  enabled coin. The corrected wording is Reloaded-original. No private
  identifier, function body, helper decomposition, log or error literal was
  reproduced. *Dirty Gate clearance (chapter 01 T1, R40).* PASS on 2026-11-04,
  measure 0.03, no finding in the passages used here. *Extent:* the
  transaction-helper topic publisher, including its call sites in the legacy
  maker and taker swaps and the watcher, and the receiver and relay-forwarding
  handler for that topic, at `v2.6.0-beta` and `v3.0.0-beta`, within a
  micro-run that read seven source files at each row. *Method:* reading, plus
  a mechanical diff between the two rows; the gate script was not run because
  the candidate has no code blocks. *Measure:* 0.03, read against the judgment
  standard of chapter 01 R35.)
- *Reloaded-original note (2026-11-04) -- "Reloaded status under an HD
  login" under R63.* It records which key the machines resolve per coin
  under a global-HD login and points to plan `hd-key-unification`. Written
  by a context that never read the forbidden corpus, from this repository's
  own swap, coin-key and activation code. No reference implementation was
  consulted, and it needs no Dirty Gate pass. *Pointer added 2026-11-05:*
  its last sentence now names R74 as the target; it carries no reference
  content of its own.
- *Pointer added 2026-11-05 -- the HD status note under R63 and the
  compatibility note under R74.* Both now name chapter 05 §5.12C (plan item
  H3). Written by a context that never read the forbidden corpus. It carries
  no reference content of its own and needs no Dirty Gate pass.
- *Pointer added 2026-11-05 -- the compatibility note under R74.* It names
  chapter 05 §5.12D and R47 (plan item H4). Written by a context that never
  read the forbidden corpus. It carries no reference content of its own and
  needs no Dirty Gate pass.
- *Pointer added 2026-11-07 -- the sentence under R50B naming chapter 09 R24.*
  It carries no reference content of its own; its target passed the KDF Dirty
  Gate on 2026-11-07, as chapter 09 records. **KDF Dirty Gate: PASS on 2026-11-07, measure 0.00.**
  *Dirty Gate clearance (chapter 01 T1, R40).* PASS on 2026-11-07, measure
  0.00, no findings; the pointer was judged with its target, whose clearance
  is recorded in chapter 09's provenance footer of the same date.
- *Pointer added 2026-11-22 -- the note under R5 naming chapter 44 §44.9A.*
  Written by the KDF Spec Reader in round 0.5.0-24. It carries no reference
  content of its own beyond naming what its target binds; the reference
  facts are in chapter 44 §44.9A, whose provenance footer records the rows
  read. **KDF Dirty Gate: PASS on 2026-11-22, measure 0.00, no findings**, as
  recorded for §44.9A in chapter 44's provenance footer.
- *Scoped addition (2026-11-22), KDF Spec Reader, round 0.5.0-23 -- §51.6E
  (R85–R92, the observation under R85, the note under R87, the three
  code-quality findings) and T36–T38.* Forbidden-class input was taken
  through the two-team procedure of chapter 01 §1.4A, from the rows
  `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A; the comparison in R90
  item 5 rests on the row *baseline anchor (R1)*. The facts taken are, for
  the ETH/ERC20, QRC20, UTXO, SLP and Tendermint families of the legacy
  swap: where the secret is read in a spending transaction and whether it is
  compared with the secret hash; by which chain data a spend or a refund of
  a payment is found and classified, and what is not checked while doing so;
  and on which clock, with which margin, a payment counts as refundable. The
  method and event names used are those of the public swap contract's ABI,
  the public JSON-RPC and Electrum method names, and the public transaction
  search key of the HTLC module. No private identifier, function body,
  helper decomposition, log or error literal was reproduced. The proposed
  fixes in the findings are the author's own. **KDF Dirty Gate: PASS on
  2026-11-22, measure 0.03, no findings** (chapter 01 R40; the attestation
  closes this item).
  *Dirty Gate clearance (chapter 01 T1, R40):* PASS, 2026-11-22, measure 0.03,
  no findings, in a single pass; the chapter 02 §2.15A rows were verified
  (`v2.6.0-beta`, `v3.0.0-beta` and the baseline anchor (R1)). *Extent:* the
  legacy-swap operations of the coin families -- the spend wait, the spend and
  refund search, the secret extraction and the refund-eligibility answer --
  for ETH/ERC20, QRC20, the standard UTXO family, BCH, the QTUM base coin, SLP
  and Tendermint, and the taker's use of the extraction; the row `v3.0.0-beta`
  read in full (nine source files), the row `v2.6.0-beta` in part (the
  differences of the EVM family) and the baseline anchor in part (the UTXO
  extraction and classification), with a mechanical pass over 275, 263 and 105
  files of these three rows respectively; not read: KMD, Sia, the shielded
  coins, the watcher, the version-two swap and the TRON virtual machine; on
  the candidate side, the 413 added lines. *Method:* reading plus a per-token
  forced-versus-free test and a five-word sequence comparison; the
  repository's clean-room gate tool was not applicable because the additions
  embed no code blocks. *Measure:* 0.03, on the discretionary-expression
  basis.
- *Clean-side addition of 2026-11-22 (PR #480):* the Reloaded status note
  under R5 on a runner that lost its lock. It is Reloaded-original, rests only
  on this repository's own lock and kick-start code and the cleared text of
  R5 to R7 and chapter 44 §44.9A, and changes no sentence of the chapter.
- *Clean-side addition of 2026-11-22 (PR #489):* the Reloaded status note
  after R29 on a swap resumed at its payment stage. It is Reloaded-original,
  rests only on this repository's own swap code and the cleared text of R7,
  R17 and R29, and changes no sentence of the chapter.
- *Scoped addition (2026-11-22), KDF Spec Reader, round 0.5.0-27 -- §51.6F
  (R93–R99, the two code-quality findings, T39–T41) and the status note
  after R24.* Forbidden-class input was taken through the two-team procedure
  of chapter 01 §1.4A, from the rows `v2.6.0-beta` and `v3.0.0-beta` of
  chapter 02 §2.15A; no untabled state was read. The facts taken are, for a
  legacy swap with an ERC20 token of the EVM family: which coin each fee
  figure names and the value of its trading-volume flag; the answer of
  `trade_preimage`, of the swap start and of the two maximum-volume methods
  when the platform coin cannot pay the gas; which swap-contract addresses
  the negotiation messages and the swap status carry; and how a declared
  address is accepted, replaced by the fallback contract or refused. The
  names used are those of the public RPC methods, their answer and error
  members, the swap status members and the negotiation message members. No
  private identifier, function body, helper decomposition, log or error
  literal was reproduced. The proposed remedies in the findings are the
  author's own. No cleared sentence was edited. **KDF Dirty Gate: PASS on
  2026-11-22, measure 0.03, no findings** (chapter 01 R40; the attestation
  closes this item).
  *Dirty Gate clearance (chapter 01 T1, R40):* PASS, 2026-11-22, measure 0.03,
  no findings; the chapter 02 §2.15A rows `v2.6.0-beta` and `v3.0.0-beta` are
  tabled. *Extent:* the legacy swap subsystem as §51.6F scopes it for an ERC20
  token leg of the EVM family: the `trade_preimage` and swap-start fee
  descriptors, the swap balance checks including the platform coin, both
  maximum-volume calculations, the EVM swap-contract address acceptance rule,
  and the maker and taker start and negotiation stages with their event data,
  compared at both release rows; four source files read, the address rule and
  the taker side at one row each and the rest at `v3.0.0-beta`, with the
  differences between the rows checked by their size only; QRC20, Tendermint,
  Sia, the shielded coins, the watcher and the second protocol version are out
  of scope. *Method:* reading all 304 added lines and the reference material,
  a forced-versus-free test of every backticked token (53, all public or
  serialized surface), and a check of the shape of the difference against the
  base; the repository's clean-room gate tool was not applicable because the
  additions embed no code blocks. *Measure:* 0.03, on the
  discretionary-expression basis.
- *Clean-side addition of 2026-11-22:* §51.6G (R100, T42), the agreement of
  the chain reads a refund or a claim rests on, with the optional activation
  field `swap_evidence_node`. It is Reloaded-original, records only the
  maintainer's decisions of 2026-11-22, takes no reference input and no
  forbidden-class input, and changes no sentence of the chapter.
- *Clean-side addition of 2026-11-22:* the status note after R72 on TRON
  as a forcing family. It is Reloaded-original, rests only on the cleared
  text of R71, R72 and R72A, of chapter 21 §21.11B.2, R21.B3 and R21.B6, the
  maintainer's decision of 2026-11-08 on chapter 21 D21.B2 and D21.B4, and
  this repository's own swap code, and changes no sentence of the chapter.
- *Clean-side addition of 2026-11-22, a third one:* R100 items 6 to 9 and
  T43, the maintainer's refinements of 2026-11-22 (the operator's own daemon,
  two hosts, no outvoting, swaps already running). Reloaded-original; no
  reference input and no forbidden-class input; no sentence of the chapter is
  changed.
- *Clean-side addition of 2026-11-23:* the status note after R100 item 9 on
  the bound of a waiting running swap (its refund deadline, then the
  refund-failed event naming the fix). Reloaded-original; it records the
  maintainer's decision of 2026-11-23, takes no reference input and no
  forbidden-class input, and changes no sentence of the chapter.
- *Clean-side addition of 2026-11-23 (PR #521):* the status note after T43,
  how the code of PRs #508 and #519 applies R100: nodes, the field, the policy
  per family, adoption and the release gate, asking two nodes, and reporting.
  It records the maintainer's decisions of 2026-11-22 and 2026-11-23 and
  decisions within the lane, takes no reference input, and changes no sentence
  of the chapter.
- *Clean-side addition of 2026-11-23, a second one:* the second status note
  after R100 item 9, which refines the bound of the first (the later of the
  payment's lock time plus 3700 seconds and 3700 seconds after the refund step
  first could act in its current run). Reloaded-original; it records the
  maintainer's decision of 2026-11-23, takes no reference input and no
  forbidden-class input, and changes no sentence of the chapter.
- *Clean-side addition of 2026-11-24 (PR #536):* the status note before §51.7
  on a coin listed with one host (`swap_evidence_allow_single_host`).
  Reloaded-original; it records the maintainer's decision of 2026-11-24,
  takes no reference input and no forbidden-class input, and changes no
  sentence of the chapter.
- *Clean-side addition of 2026-11-26 (PR #547):* the status note before §51.7
  on a readiness check before a swap starts. Reloaded-original; it records the
  maintainer's decision of 2026-11-25, takes no reference input and no
  forbidden-class input, and changes no sentence of the chapter.
- *Clean-side addition of 2026-11-27 (PR #549):* the status note before §51.7
  on the confirmation wait of an EVM coin under the agreed-reads policy, which
  is agreed by two nodes for the legacy swap path as well. Reloaded-original;
  it records the maintainer's decision of 2026-11-27, takes no reference input
  and no forbidden-class input, and changes no sentence of the chapter.
- *Clean-side addition of 2026-11-27 (readiness retries):* the status note
  before §51.7 on the retries of the readiness check and the host lines.
  Reloaded-original; it records the maintainer's decision of 2026-11-27, takes
  no reference input and no forbidden-class input, and changes no sentence of
  the chapter.
- *Clean-side addition of 2026-11-28:* the status note before §51.7 on the
  `paused` and `paused_reason` members of the `setprice` answer and the
  `paused` member of `my_orders` and `order_status`. Reloaded-original; it
  records the maintainer's decision of 2026-11-28, takes no reference input
  and no forbidden-class input, and changes no sentence of the chapter.
- *Clean-side addition of 2026-11-28, a second one:* the status note after R50A
  on the error texts of the published swap report, which name no node.
  Reloaded-original; it records the maintainer's decision of 2026-11-28, takes
  no reference input and no forbidden-class input, and changes no sentence of
  the chapter.
- *Clean-side addition of 2026-11-28 (PR #558):* the status note after R29 on
  the payment stage of an EVM coin when the search for the own payment
  cannot decide or the send ends with an error that kept the signed
  transaction. Reloaded-original; it records the maintainer's decision of
  2026-11-28, takes no reference input and no forbidden-class input, and
  changes no sentence of the chapter.
- *Clean-side addition of 2026-12-03 (PR #574):* the status note after R29,
  a second one, on the number of times the payment stage asks for its own
  payment (12, not 10). Reloaded-original; it records the maintainer's
  decision of 2026-12-03, takes no reference input and no forbidden-class
  input, and changes no sentence of the chapter.
- *Clean-side addition of 2026-12-05 (PR #578):* the status note of that
  date in
  §51.6G, on the words a taker's refusal carries about the log.
  Reloaded-original; it records the maintainer's decision of 2026-12-05,
  takes no reference input and no forbidden-class input, and changes no
  sentence of the chapter.
- *Status notes added 2026-12-09 -- after R30 (the taker's wait for its own
  payment's confirmations) and after R99 (the taker's answer to a maker
  address it does not accept).* KDF Spec Reader, parity round; they record
  the maintainer's decision of 2026-12-09 to note each mismatch between the
  CRD and the code found by the relevance round of that date. *Extent:* this
  repository's legacy taker, its await-spend stage
  (`mm2src/mm2_main/src/lp_swap/taker_swap.rs`, lines 2018–2039 at
  `origin/staging`, 0.5.2-beta.1 content) and its negotiation stage, with
  the contract-address negotiation of the EVM and QRC20 coins, at
  `origin/staging` and `origin/dev`; read against R30, R31a, R99 and item 6
  of the list after R99. *Method:* side-by-side reading of chapter and code.
  The notes state no reference fact beyond the cleared text of R30 and R99.
  The relevance round that found the mismatches took forbidden-class input
  through the two-team procedure of chapter 01 §1.4A and passed the KDF
  Dirty Gate on 2026-12-09; none of that input is carried here. No cleared
  sentence is changed.
  **KDF Dirty Gate: PASS on 2026-12-09, measure 0.00, no findings** (chapter
  01 R40; the attestation closes this item).
  *Dirty Gate clearance (chapter 01 T1, R40):* PASS, 2026-12-09, measure
  0.00, no findings, in one pass with the notes of the same date in
  chapters 37 and 38. *Extent:* the reference at the row `dev (as of
  2026-03-27)` of chapter 02 §2.15A, for the legacy taker's stage graph and
  the EVM contract-address negotiation (and, for the other two chapters,
  the PoSV format and its key and SPV chain selection); on the candidate
  side, the added lines of the three chapters, none removed. *Method:*
  reading plus targeted searches. *Measure:* 0.00.
- *Clean-side addition of 2026-12-07 (PR #583):* §51.6H (R101 to R105) and
  T44 to T46, the recovery record and the recovery status. Reloaded-original; it
  records the maintainer's decisions of 2026-12-06 and changes no sentence
  of the chapter. It was written before §51.6I reached the clean side; its
  pointers to §51.6I are to cleared text, and it takes no other reference
  input and no forbidden-class input. The guard of the status note of
  2026-11-26 in §51.6D is extended to legacy swaps by R104.
- *Clean-side addition of 2026-12-07 (PR #585):* §51.6J (R114 to R118) and
  T47 to T50: the entry written before a broadcast, the recovery preview, the
  repeated recovery that answers a recorded transaction, and the entry of
  the swap's own run. Reloaded-original; it records the maintainer's
  decisions of 2026-12-06 and of 2026-12-07 (the names of the request and
  result members). It adds two sentences to R105 item 5, on the time the
  swap's own run can refund, after a lab run of 2026-12-07, and changes no
  other sentence of the chapter. Its pointers to §51.6I are to cleared
  text; the Electrum error code of R114 item 2 is read from the published
  source of the Fulcrum server. It takes no other reference input and no
  forbidden-class input.
- *Scoped addition (2026-12-06), KDF Spec Reader -- §51.6I (R106–R113,
  one upstream-divergence note, one code-quality finding).* The
  forbidden-class input was taken through the two-team procedure of
  chapter 01 §1.4A, from the rows `v2.6.0-beta` and `v3.0.0-beta` of
  chapter 02 §2.15A. No state outside the table was read.
  - *Facts taken:* which RPC methods report or act on a swap's recovery;
    the request and response members of the swap status method and of the
    recovery method; how the recoverable flag is derived; which stored
    events carry refund information; what a repeated recovery and two
    concurrent recoveries answer; and which swap kinds the recovery
    covers.
  - *Names used:* public RPC methods, their request and response members,
    and the serialized event tags of the swap record.
  - *Not reproduced:* no private identifier, function body, helper
    decomposition, log literal or error literal.
  - *Authorship and edits:* the proposed remedy in the finding is the
    author's own. No cleared sentence was edited.
  - **KDF Dirty Gate: PASS on 2026-12-07, measure 0.03, no findings**
    (chapter 01 R40), at the chapter 02 §2.15A rows `v2.6.0-beta` and
    `v3.0.0-beta`, both of which are tabled. The section may be relayed. The
    renumbering was re-gated on 2026-12-07 with the same result.
  - *Dirty Gate clearance (chapter 01 T1, R40):* PASS, 2026-12-07, measure
    0.03, no findings.
    - *Extent:* swap recovery and swap-status reporting at the rows
      `v2.6.0-beta` and `v3.0.0-beta`. The comparison covered nine files:
      the legacy and versioned swap-status methods, the recovery method, how
      the recoverable flag is derived, the stored legacy and version-two
      event tags, the conditions under which a recovery is refused, the
      checks that both coins are enabled, and which methods the dispatcher
      exposes.
    - *Method:* line-by-line reading against the compared state. Every
      backticked name is a public RPC or serialized name. The section embeds
      no code blocks.
    - *Measure:* 0.03.
- *Clean-side addition of 2026-12-07 (PR #584):* the status note of that
  date at the end of §51.6I, on the redaction of a legacy record in the
  answers about a node's own swaps (`my_swap_status`, `my_recent_swaps`,
  `active_swaps`) and on the swap-status event stream, and on `import_swaps`
  and a redacted copy. Reloaded-original; it records the maintainer's
  decisions of 2026-12-07. Its two sentences on the reference point to R107,
  which is cleared text; it takes no other reference input and no
  forbidden-class input, and changes no sentence of the chapter.
- *Scoped addition (2026-12-08), KDF Spec Reader -- §51.6K (R119–R127,
  one code-quality finding), decision LJV.* The forbidden-class input was
  taken through the two-team procedure of chapter 01 §1.4A. It came from
  the rows `v2.4.0-beta`, `v2.6.0-beta` and `v3.0.0-beta` of chapter 02
  §2.15A. For the ticker input only, it also came from the rows
  `v1.0.0-beta` to `v2.3.0-beta`, `mm2-af57160` and
  `PR #1548 (merged 2022-11-18)`. The last of these is added to the table
  in this pass. The baseline anchor was read as permitted input. No state
  outside the table was read.
  - *Facts taken:*
    - the base value of the lock duration;
    - the two forms of the rule, their factors and their precedence;
    - the fixed ticker list and the Lightning case;
    - the notarization condition and where its flags come from;
    - what selects the form;
    - which ticker each side gives the rule;
    - the maker-locktime multipliers;
    - the two exact-equality negotiation checks;
    - that all of these are the same at the three rows, and the state at
      which the ticker input changed.
  - *Names used:* public coin tickers, public coin-configuration fields,
    public activation and order RPC parameters, a public startup
    configuration key, and event names this chapter already binds.
  - *Not reproduced:* no private identifier, function body, helper
    decomposition, log literal, error literal or test content.
  - *Authorship and edits:* the proposed fix in the finding is the
    author's own. No cleared sentence was edited.
  - **KDF Dirty Gate: PASS on 2026-12-08, measure 0.03, no findings**
    (chapter 01 R40), together with the row `PR #1548 (merged
    2022-11-18)` of chapter 02 §2.15A and the pointer notes after chapter
    52 R11 and chapter 59 R59.4.5. The section may be relayed.
  - *Dirty Gate clearance (chapter 01 T1, R40):* PASS, 2026-12-08, measure
    0.03, no findings.
    - *Extent:* the reference rule for a legacy swap's lock duration and
      its inputs. That covers the base value and its test-build override;
      both forms and what selects them; the fixed ticker list and the
      Lightning case; the notarization condition and its flag sources;
      the orderbook-ticker input at both swap starts and in both
      matching-step protocol-support checks; the network form of the
      request and reservation messages; the maker-locktime multipliers;
      both exact-equality negotiation checks; and the hand-off to the
      version-two machine. All of it was read in full at the rows
      `v2.4.0-beta`, `v2.6.0-beta` and `v3.0.0-beta`, about eight source
      files per row. The ticker input alone was also read at every
      release row from `v1.0.0-beta` to `v2.3.0-beta`, including
      `mm2-af57160`, at `PR #1548 (merged 2022-11-18)` and its parent, and
      at the baseline anchor. The hand-off to the version-two machine was
      read at `v3.0.0-beta`.
    - *Method:* reading plus a mechanical search across the listed
      states. The comparison tool was not run, because the candidate
      embeds no code block.
    - *Measure:* 0.03 on the discretionary-expression basis of chapter 01
      R35; zero discretionary leaks.
- *Clean-side addition of 2026-12-08 (PR #586):* the as-built note at the
  end of §51.6K, the test T51 and the deferred item D9. Reloaded-original;
  it records how the fix proposed under R127 was made and what stays open.
  It edits no sentence of §51.6K and takes no reference input besides the
  cleared text of that section.
- *Clean-side addition of 2026-12-09 (PR #588):* the status note after R29,
  a third one, on the log line that the payment stage writes when it
  starts to wait for the answer about its own payment. Reloaded-original;
  it records the maintainer's decision of 2026-12-09, takes no reference
  input and no forbidden-class input, and changes no sentence of the
  chapter.
- *Scoped addition (2026-12-09), KDF Spec Reader: §51.6L.* The addition
  holds R128 to R136, T52 to T58, one upstream divergence note and one
  code-quality finding. It adds status notes under R19, R20, R31, R31a,
  R32, R82, at the end of §51.6D and at the end of §51.6J, and pointer notes
  in chapter 44 (after R44.8A.8) and chapter 52 (after the status note of
  2026-11-26 that follows R19). It rests on the maintainer's decisions LKC
  and LKD of 2026-12-09. R128 to R136 are Reloaded's own requirements. The
  forbidden-class input was taken through the two-team procedure of chapter
  01 §1.4A. It came from the rows `v2.6.0-beta` and `v3.0.0-beta` of
  chapter 02 §2.15A only, and from the gated relevance report of
  2026-12-09 (group A, items 1b, 6 and 7). No state outside those rows was
  read, so no row was added to the table.
  - *Extent:* at both rows:
    - the legacy taker's claim-confirm stage: the confirmation count, the
      cut-off, the poll interval, the events on failure and the next stage;
    - the resume targets of the claim, confirmed and confirm-failed events;
    - the taker's recoverable predicate;
    - the taker recovery's guard, and its handling of a recorded claim that
      is not confirmed;
    - the legacy maker's claim-confirm stage: its count, its cut-off, its
      failure transition, and that it sends no claim again;
    - the transition in a run after a failed send of the taker's claim.

    That is three source files per row: the two role machines and the
    shared swap module for the poll interval. The two rows were compared
    region by region and agree.
  - *Method:* targeted reading of the named regions, located by mechanical
    search. Side-by-side comparison with Reloaded `staging` as of
    2026-12-09 (the legacy taker and maker machines, the version-two
    own-claim wait, the EVM, QRC20 and Tendermint confirmation reads, the
    marker of a mined and failed transaction, the R100 adoption table, the
    recovery status), and with chapters 44 and 52.
  - *Measure:* not applicable yet. This addition has not been gated and is
    to be read by the KDF Dirty Gate before any of it is relayed to a clean
    context.
  - *Facts taken:*
    - which confirmation count, cut-off and poll interval each role's wait
      uses;
    - where a failed wait leads, and that neither role sends a claim again;
    - when the recovery refuses and when it sends the claim again;
    - the recoverable predicate, which R107 already records;
    - that a failed claim send in a run finishes the swap.
  - *Names used:* event and stage names that this chapter already binds;
    public RPC methods and members; public coin-configuration and receipt
    field names; Reloaded's own fixed phrase of chapter 52.
  - *Not reproduced:* no private identifier, function body, helper
    decomposition, error or log literal, comment or test content of the
    reference.
  - *Authorship and edits:* the design of R128 to R136 is the author's own,
    on the maintainer's decisions. No cleared sentence was edited: every
    change to existing rules is a dated status note.
  - *Temporary copies:* none. Every read of the reference went to the
    terminal only.
- *Dirty Gate clearance of the addition of 2026-12-09 (chapter 01 T1,
  R40):* **PASS, 2026-12-09, measure 0.02, no findings.** The entry above
  stays as written; its "not applicable yet" is answered here.
  - *Extent:* the rows `v2.6.0-beta` and `v3.0.0-beta`, three source files
    per row, for the regions that entry lists.
  - *Method:* reading, plus mechanical checks.
  - *Measure:* 0.02.
- *Delta of 2026-12-10 to §51.6L, KDF Spec Reader, on the maintainer's
  answers LKI to LKR of 2026-12-10.* The delta changes the not yet
  committed text of the addition of 2026-12-09 and adds R137, R138, R139
  and T59 to T62. It also amends T53, T54, T56 and T57, the status notes of
  2026-12-09 (under R19, R31, R31a, R32 and R82, and at the ends of §51.6D
  and §51.6J), and the pointers in chapters 44 and 52.
  - *What changed:*
    - LKJ: a resent claim is logged only. The count is per run, and a look
      before each resend finds a resend that a restart forgot.
    - LKL: resends use 1.5, 2 and 3 times the normal gas limit, with 3
      times as the cap, for EVM and QRC20.
    - LKO: the maker's recovery exception (R139).
    - LKP: the claim after a resume from a failed claim send (R137), and
      the wider hand-over of R132.
    - LKQ: the same bytes of a claim on a UTXO-based coin are broadcast
      again every 600 seconds (R138).
    - LKI, LKK and LKR confirm the text as it was.
  - *Input:* no forbidden-class input was read for the delta. It rests on
    the cleared text of the addition, on the maintainer's answers, on
    Reloaded's own code (the QRC20 claim gas limit) and on the plan
    `docs/plans/evm-swap-gas-multiplier.md`.
  - *Measure:* not applicable yet. The delta is to be read by the KDF Dirty
    Gate before it is relayed.
- *Delta of 2026-12-10 (LKS, LKT), KDF Spec Reader.* It makes two changes:
  - LKS: R139 drops its condition on the clock against the taker payment
    locktime. The exception now holds while the taker payment is found
    unspent (agreed under R100). The rule states that the legacy claim has
    no time condition, so a race with the taker's refund costs at most one
    fee, and its informative note on reach, the status note at the end of
    §51.6D and T62 follow.
  - LKT: R138 also covers Sia, through Sia's own read and broadcast paths.
    The R136 table and T61 item 8 follow.

  No forbidden-class input was read. The delta goes to the KDF Dirty Gate
  with the delta of 2026-12-10 above, in one pass.
- *Dirty Gate clearance of the two deltas of 2026-12-10 (chapter 01 T1,
  R40):* **PASS, 2026-12-10, measure 0.02, no findings.** The two delta
  entries above stay as written; their "not applicable yet" is answered
  here. The gate read the whole uncommitted change of §51.6L and of its
  notes and pointers in chapters 44, 51 and 52, as one pass.
  - *Extent:* the rows `v2.6.0-beta` and `v3.0.0-beta`, three source files
    per row, the same scope as the clearance of 2026-12-09.
  - *Method:* reading, mechanical checks of tokens and commit identifiers,
    and a search of the reference for each new token.
  - *Measure:* 0.02. **The section may be relayed.**
- *Clean-side addition of 2026-12-10 (PR #591):* the as-built note at the
  end of §51.6L. Reloaded-original; it records how R128 to R139 were made
  and how T52 to T62 are covered. It edits no sentence of §51.6L and takes
  no reference input besides the cleared text of that section.
- *Clean-side addition of 2026-12-11 (PR #594):* the status note of
  2026-12-11 after R29 (a second bound for a new maker payment, the
  broadcast of the kept transaction after a failed send, a send that every
  asked node refused, the end of the maker's wait, the warnings and texts)
  and the pointer note of the same date at the end of §51.4.
  Reloaded-original; they record the maintainer's decisions of 2026-12-11
  and 2026-12-12 and rest on public chain data of BNB Smart Chain and on this
  repository's code. The reference's behavior on these points was not
  checked and nothing is bound against it. They take no reference input
  and no forbidden-class input, and change no sentence of the chapter.
- *Clean-side addition of 2026-12-12 (PR #613):* the status note of
  2026-12-12 at the end of §51.6I (swap amounts shown at the decimals of
  their coins). Reloaded-original; it edits no sentence of the chapter and
  takes no reference input. No forbidden-class input; it needs no Dirty Gate
  pass.
- *Clean-side addition of 2026-12-13 (PR #622):* R27a with T63.
  Reloaded-original; it records the maintainer's decision of 2026-12-13 and
  this repository's code, edits no sentence of the chapter and takes no
  reference input. No forbidden-class input; it needs no Dirty Gate pass.
- *Clean-side addition of 2026-12-13 (PR #625):* §51.6M (R140 to R146: the
  follow-up of a fee, claim or refund send that ended with an error, and the
  taker's
  claim sent again in a run), the test rows T64 to T67, and the status
  notes of 2026-12-13 after R18, R27, R31, R137 and T60 that point at
  them. Reloaded-original; they record the maintainer's decisions of
  2026-12-12 and rest on this repository's code.
  The reference's behavior on these points was not checked and nothing is
  bound against it. They take no reference input besides the cleared text
  of §51.6L (item 5 of its divergence note, which R145 names) and no
  forbidden-class input, and change no sentence of the chapter.
- *Clean-side addition of 2026-12-14 (PR #627):* the status notes of 2026-12-14
  after R50A, after R105 and in §51.6I (the transaction of a failed send in six
  failure events of a legacy swap, what the copies of a record carry of it,
  the member `failed_sends` of the recovery status and its request member
  `include_claim_bytes`), and the test row T68. Reloaded-original; they
  record the maintainer's decisions of 2026-12-12 and of 2026-12-14 and
  rest on this repository's code. They take no
  forbidden-class input and no reference input besides the cleared text of
  R50A and §51.6I that they name, and change no sentence of the chapter.
- *Clean-side addition of 2026-12-14 (PR #630):* the status note of
  2026-12-14 in
  §51.6J (EVM coins and ERC20 tokens as covered coins of the recovery
  record and of the repeated recovery) and the test row T69.
  Reloaded-original; it records the maintainer's order of 2026-12-12 and
  rests on this repository's code and on the cleared text of §51.6J, §51.6M
  and chapter 35 R35.1.12. It takes no forbidden-class input and changes no
  sentence of the chapter. The addition of 2026-12-14 at the end of that
  note (the look for a second broadcast) and item 7 of T69 belong to it;
  they record the maintainer's decision of 2026-12-14 and rest on the
  status note of 2026-12-14 after chapter 35 R35.1.12 about the look.
- *Clean-side addition of 2026-12-15:* the status note of 2026-12-15
  after R58B (a stage that fails while the node is stopping) and the test
  row T70. Reloaded-original; it records the maintainer's decisions of
  2026-12-15 and rests on this repository's code and on the cleared text
  of R4, R6, R7, R19 and R32. It takes no forbidden-class input and
  changes no sentence of the chapter.
- *Clean-side addition of 2026-12-15 (PR #636):* the status note before §51.7
  on the room in the chain of unconfirmed transactions. Reloaded-original; it
  records the maintainer's decisions of 2026-12-14 and 2026-12-15, rests on
  this repository's code and on the public mempool rules of Bitcoin Core,
  takes no forbidden-class input and changes no sentence of the chapter.
- *Clean-side addition of 2026-12-15 (PR #640):* the second status note of that
  date before §51.7, on the pause of a maker's orders without room and on the
  `paused_reason` member of `my_orders` and `order_status`. Reloaded-original;
  it records the maintainer's decisions of 2026-12-14 and 2026-12-15, rests on
  this repository's code, takes no forbidden-class input and changes no
  sentence of the chapter besides the one of the status note it names.
- *Clean-side addition of 2026-12-16 (PR #639):* the status note of that date
  in §51.6I (`import_swaps` does not replace the record of a running swap).
  Reloaded-original; it records the maintainer's decision of 2026-12-15 and
  rests on this repository's code. It takes no reference input and no
  forbidden-class input and changes no sentence of the chapter.
- *Clean-side addition of 2026-12-16:* the status note of that date under R100,
  before the one on the chain of unconfirmed transactions (EVM counts the
  configured nodes). Reloaded-original; it records the maintainer's decision of
  2026-12-15 and rests on chapter 64 and on this repository's code. It takes no
  reference input and no forbidden-class input and changes no sentence of the
  chapter besides the one it names.
- *Clean-side addition of 2026-12-16 (PR #637):* the status notes of that date
  after R27a (more coin families save the taker fee before its broadcast),
  after T63 and at the end of §51.6M (a kept transaction whose nonce another
  transaction has), the addition of that date in §51.6J, and the test row
  T71. Reloaded-original; they record the maintainer's decisions of
  2026-12-15 and rest on this repository's code. They take no reference input
  and no forbidden-class input and change no sentence of the chapter.
- *Clean-side addition of 2026-12-17 (PR #648):* the pointer after R17, the
  status note of that date after R29 (a payment of a UTXO coin is saved before
  its broadcast, and sent again after a refusal for a long chain of
  unconfirmed transactions) and the test row T72. Reloaded-original; they
  record the maintainer's decisions of 2026-12-14 and 2026-12-16 and rest on
  this repository's code and on the public mempool rules of Bitcoin Core. They
  take no reference input and no forbidden-class input and change no sentence
  of the chapter.
- *Clean-side addition of 2026-12-17 (PR #650):* the status notes of that
  date after R27a (no signed transaction in the text of a failed broadcast)
  and before §51.6K (the taker's refund whose look does not decide), and the
  test row T73. Reloaded-original; they rest on this repository's code, take
  no reference input and no forbidden-class input and change no sentence of
  the chapter.
- *Clean-side addition of 2026-12-17:* the status note of that date at the
  end of §51.6M (the taker claims until its claim is in or the maker's refund
  is confirmed), the notes of that date after R102, R118, R129, R137, R138,
  T52, T53, T60, T61, T67, T68 and T71 that point at it, and the test row T74.
  Reloaded-original; they record the maintainer's decisions of 2026-12-15 and
  2026-12-17 and rest on this repository's code. They take no reference input
  besides the cleared text of §51.6L and §51.6M that they name, and no
  forbidden-class input, and change no sentence of the chapter.
- *Clean-side addition of 2026-12-17 (PR #653):* the status note of that date
  under R100 (a shielded coin's wallet scan in the readiness check). It records
  the maintainer's decision of 2026-12-17 and rests on this repository's code;
  its tests are T39.8.0o in chapter 39. Reloaded-original; it takes no
  reference input and no forbidden-class input and changes no sentence of the
  chapter.
- *Clean-side addition of 2026-12-17 (PR #654):* the second status
  note of that date at the end of §51.6M (`recover_funds_of_swap` for a swap
  that is still claiming), the notes of that date after R76, R116, R135 and
  T57 that point at it, and the test row T75. Reloaded-original; they
  record the maintainer's decisions of 2026-12-15 and 2026-12-17 and rest on
  this repository's code. They take no reference input and no forbidden-class
  input and change no sentence of the chapter.
- *Clean-side addition of 2026-12-17 (PR #656):* the second status note of that
  date under R100 (the chain time in the readiness check) and T76. It records
  the maintainer's decision of 2026-12-17 and rests on this repository's code.
  Reloaded-original; it takes no reference input and no forbidden-class input
  and changes no sentence of the chapter.
- *Clean-side addition of 2026-12-18:* the status note of that date under R100
  (keep-alives on their own clock; the pause checks in their own round) and
  T77. It records the maintainer's decisions of 2026-12-18 and rests on this
  repository's code. Reloaded-original; it takes no reference input and no
  forbidden-class input and changes no sentence of the chapter.
- *Clean-side addition of 2026-12-18 (PR #658):* the status note of that
  date at the end of §51.6M (swaps that ended while the taker could not
  claim are opened again), the notes of that date after R6, R76, R102 and
  R135 that point at it, and the test row T78. Reloaded-original; they
  record the maintainer's decisions of 2026-12-15 and rest on this
  repository's code. They take no reference input and no forbidden-class
  input and change no sentence of the chapter.
- *Clean-side addition of 2026-12-18 (PR #659):* the second status note of
  that date at the end of §51.6M (the taker refunds its payment when the
  maker's refund is confirmed), the notes of that date after R31a, R132 and
  R135 that point at it, and the test row T79. Reloaded-original; they
  record the maintainer's decisions of 2026-12-18 and rest on this
  repository's code. They take no reference input and no forbidden-class
  input and change no sentence of the chapter.
- *Clean-side addition of 2026-12-19 (PR #665):* the status note of that
  date at the end of §51.6M (a legacy swap's own claim is confirmed at the
  swap's own count), the notes of that date after R82 and R133 that point
  at it, and the test row T80. Reloaded-original; they record the
  maintainer's decision of 2026-12-18 and rest on this repository's code.
  They take no reference input and no forbidden-class input and change no
  sentence of the chapter.
- *Clean-side addition of 2026-12-19 (PR #670):* the status note of that
  date after R118 (an EVM refund that the contract shows without a log)
  and the test row T81. Reloaded-original; it records the maintainer's
  decisions of 2026-12-19 and rests on this repository's code and on the
  swap contract the test suite deploys. It takes no reference input and no
  forbidden-class input and changes no sentence of the chapter.
- *Clean-side addition of 2026-12-19 (PR #677):* the status note of that date
  after the keep-alives note of 2026-12-18 under R100 (hosts that can read the
  swap history) and the test row T82. Reloaded-original; it records the
  maintainer's decisions of 2026-12-19 and rests on chapter 35 and on this
  repository's code. It takes no reference input and no forbidden-class input
  and changes no sentence of the chapter.
- *Clean-side addition of 2026-12-19 (PR #678):* the status note of
  that date at the end of §51.6G (a refund sent on one host's answer), the
  notes of that date at the end of §51.6D and after R102 and the note of
  2026-12-21 after R115 item 7 that point at it, and the test row T83.
  Reloaded-original; they record the maintainer's
  decisions of 2026-12-19 to 2026-12-21 and rest on this repository's
  code. They take no reference input and no forbidden-class input and
  change no sentence of the chapter.
- *Clean-side addition of 2026-12-20 (PR #675):* the status note of that
  date under R100 (an undetermined read of the secret from a found spend),
  the note of that date after R128 item 4 that points at it, and the test row
  T85. They record the maintainer's decisions of 2026-12-19 and rest on this
  repository's code. Reloaded-original; they take no reference input and no
  forbidden-class input and change no sentence of the chapter.
- *Clean-side addition of 2026-12-20 (PR #676):* the status note of that
  date at the end of §51.6M (the recovery of a finished swap looks at its
  confirmed claim again), the notes of that date after R75 and R135 that
  point at it, and the test row T84. Reloaded-original; they record the
  maintainer's decisions of 2026-12-18 and 2026-12-19 and rest on this
  repository's code. They take no reference input and no forbidden-class
  input and change no sentence of the chapter.
- *Scoped addition (2026-12-20, KDF Spec Reader, watcher round) -- the
  status note of that date under R30.* **KDF Dirty Gate: PASS on
  2026-12-20, measure 0.02, no leak findings (chapter 01 R40).** The
  clearance is complete and not pending. Its scope attestation (extent,
  method, measure) is recorded in chapter 09 §9.15, in the footer item of
  2026-12-20. *Inputs:* the forbidden corpus at the rows `v2.6.0-beta` and
  `v3.0.0-beta` of chapter 02 §2.15A, consulted only to establish in which
  step the taker records `WatcherMessageSent` and when it publishes the
  watcher message. This is behavior and public event names only. The
  record of the same round is chapter 09 §9.10A and its footer item of
  2026-12-20, which carries the scope for both chapters. The note changes no
  sentence of this chapter.
- *Clean-side addition of 2026-12-20 (PR #682):* the second status note of
  that date at the end of §51.6M (a node whose own payment is refunded does
  not claim the counterparty's payment) and the test row T84a.
  Reloaded-original; they follow the review of PR #676 and rest on this
  repository's code. They take no reference input and no forbidden-class
  input and change no sentence of the chapter.
- *Clean-side addition of 2026-12-20 (TRON swaps on):* the status note of
  that date after the note on the TRON arm of R72 (the TRON leg of R72A).
  It rests on this repository's code and on chapter 21. Reloaded-original;
  it takes no reference input and no forbidden-class input and changes no
  sentence of the chapter.
- *Clean-side addition of 2026-12-20 (PR #683):* the third status note of
  that date at the end of §51.6M (the fee of a pending claim is raised on
  EVM coins), the notes of that date after R130 and R138 that point at it,
  and the test row T86. Reloaded-original; they record the maintainer's
  decisions of 2026-12-19 and 2026-12-21 and rest on this repository's
  code. They take no reference input and no forbidden-class input and
  change no sentence of the chapter.
- *Clean-side addition of 2026-12-21 (PR #688):* the status note of that
  date at the end of §51.6M (the fee of a pending claim is raised on
  UTXO-based coins that are marked for it), the notes of that date after
  R130 and R138 that point at it, and the test row T87. Reloaded-original;
  they record the maintainer's decisions of 2026-12-19 and 2026-12-21 and
  rest on this repository's code. They take no reference input and no
  forbidden-class input and change no sentence of the chapter.
- *Clean-side addition of 2026-12-22 (TRON refund wait):* the status note
  of that date after R117 (a recorded refund on a coin whose transactions
  expire), the note of that date after R102 that points at it, and the
  test row T88. Reloaded-original; they record the maintainer's decision of
  2026-12-21 and rest on this repository's code. They take no reference
  input and no forbidden-class input and change no sentence of the chapter.
- *Clean-side addition of 2026-12-22 (announcement at the end of a pause):*
  the status note of that date at the end of §51.6G. Reloaded-original; it
  records the maintainer's decisions of 2026-12-22 and rests on this
  repository's code. It takes no reference input and no forbidden-class input
  and changes no sentence of the chapter. Implemented in PR #702.
- *Clean-side addition of 2026-12-22 (legacy swap records):* the status
  note of that date after §51.10A (what this project builds of its item 3
  and of §51.7A). Reloaded-original; it records the maintainer's decisions
  of 2026-12-22 and 2026-12-23 and rests on §51.10A, §51.7A and this
  repository's code. It takes no forbidden-class input and changes no
  sentence of the chapter.
- *Clean-side addition of 2026-12-23 (the cap of an EVM raise):* the
  status note of that date at the end of §51.6M and the addition of that
  date to test row T86. Reloaded-original; they record the maintainer's
  decision of 2026-12-23 and rest on this repository's code. They take no
  reference input and no forbidden-class input and change no sentence of
  the chapter. Implemented in PR #707.
- *Clean-side addition of 2026-12-23 (one host's "not yet"):* the status
  note of that date after T83 (the wait of the one more attempt on one
  host's "not yet" of the refund gate, and its end). Reloaded-original; it
  records the maintainer's decisions of 2026-12-22 and 2026-12-23 and rests
  on this repository's code. It takes no reference input and no
  forbidden-class input and changes no sentence of the chapter.
- *Clean-side addition of 2026-12-26 (capped endings of version-two
  swaps):* the status note of that date in §51.6D (four endings that the
  recovery of version-two swaps refuses, a known limitation of 0.6.0).
  Reloaded-original; it records the maintainer's decision of 2026-12-26
  and rests on this repository's code. It takes no reference input and no
  forbidden-class input and changes no sentence of the chapter.
- *KDF Spec Reader addition of 2026-12-22 (passed the KDF Dirty Gate on
  2026-12-22, measure 0.03; no leak findings):* §51.10A and the test row T89, on
  the maintainer's decision of 2026-12-22 that this project must load and
  finish a swap that a reference node started and saved. Forbidden-class
  input taken, under the chapter-01 two-team procedure, for the saved
  record of legacy maker and taker swaps only — its members, the payload
  of three event types, where the record and its row live, and which own
  keys are stored — at the rows `v2.6.0-beta` and `v3.0.0-beta`, compared
  with the row `PR #2712 (merged 2026-03-04)`. Also used: the saved
  records and database rows of a black-box lab run of 2026-12-22, and
  this repository's own reader for item 3. No source text, private helper
  structure, log or error string, or internal decomposition was copied;
  the names given are persisted member and event names. No sentence of
  the chapter is changed.
  Scope attestation of the clearance (one gate pass covering this
  chapter's §51.10A, chapter 52 §52.10A, the chapter 44 pointers and the
  chapter 02 row `PR #2712 (merged 2026-03-04)`):
  - *Extent:* the version-two maker and taker persisted record as
    written, read back and resumed, in native database and browser
    storage; the legacy saved-swap record members and payloads; the
    swap-version migration step; the number reader; the fee columns. The
    rows `v2.6.0-beta` and `v3.0.0-beta` were read in full for this
    subject; the row `PR #2712 (merged 2026-03-04)` was compared by
    difference; about ten source files per state, plus the baseline
    anchor for the number reader.
  - *Method:* reading, plus read-only checks of the historical record's
    reference metadata for the state rows.
  - *Measure:* 0.03, against the standard that any verbatim body,
    transcribed control flow, private name that is not stored, or
    discretionary message text fails.
- *KDF Spec Reader addition of 2026-12-22 (passed the KDF Dirty Gate on
  2026-12-22, measure 0.03; no leak findings):*
  §51.7A (R50C to R50E with its status note and the Reloaded-state note),
  the invariant row for R50D and the test row T90, on the maintainer
  decision of 2026-12-22 that the Reloaded terminal status report carries
  the further members the reference carries, in the reference's form.
  Forbidden-class input taken, under the chapter-01 two-team procedure,
  for the terminal status report only: which saved-record members it
  carries, the trigger and store-before-publish order, the receiver's
  decode tolerance and storage, the propagation of an undecodable report,
  and the gossip size limit, at the rows `v2.6.0-beta` and `v3.0.0-beta`
  (identical for this subject). Also used: the public JSON-serialisation
  library's documented decoding behavior for tagged enumerations, tuple
  payloads, optional members and unknown members, confirmed by a scratch
  decode run outside this repository; chapter 28 R11a and R13; chapter 09
  R6; and this repository's own code for the Reloaded-state note. No
  source text, private helper structure, log or error string, or internal
  decomposition was copied; the names given are persisted member and
  event names. No sentence of the chapter is removed; R50C item 3 and
  R50D item 4 refine sentences of R50A item 2 and say so. The last two
  sentences of R50D item 4 and item 5 of T90 record the maintainer
  decision of 2026-12-22 that Reloaded follows the reference on the
  prices a receiver keeps; they take no further reference input.
  Scope attestation of the clearance (one gate pass covering this
  chapter's §51.7A, T90 and invariant row, the chapter 52 pointer of
  2026-12-22, the chapter 62 correction note after R62.7.4 and the
  chapter 44 pointer after R44.9A.10):
  - *Extent:* the legacy terminal swap-status report: the members it
    carries, including the two USD price members and the taker's watcher
    payload; when it is published; the store-before-publish order; how a
    receiver decodes, stores and propagates it; receive-time pricing; the
    absence of a version-two counterpart; and the gossip size bound.
    Compared at the rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02
    §2.15A: six subject source files examined at the first row, and a
    row-to-row difference showing no change at the second.
  - *Method:* reading, plus mechanical identifier extraction from the
    candidate diff and targeted searches of the candidate for
    private-name and string-literal patterns, each matching token checked
    by the forced-versus-free test; the clean-room gate tool was not run
    because the candidate has no code blocks.
  - *Measure:* 0.03, PASS, no leak findings.
- *KDF Spec Reader addition of 2026-12-26 (passed the KDF Dirty Gate on
  2026-12-26, measure 0.03, no leak findings, reference-state check
  clean, in one pass with the chapter 13, 52 and 59 additions of that
  date; the payload-form note was judged forced (record and API wire
  shape); scope attestation in chapter 52 §52.16, which records that the
  gate compared the legacy events at the baseline anchor, `v1.1.0`,
  `v1.0.0-beta`, `v1.0.4-beta`, `v2.0.0-beta`, `mm2-af57160`,
  `v2.2.0-beta`, `v2.4.0-beta`, `v2.6.0-beta` and `v3.0.0-beta` only, and
  not the other intermediate release rows that the author read):* the
  status note after the 2026-12-22 note of §51.10A (which
  legacy events carry `data`, release by release) and the pointer after
  the 2026-12-26 note of §51.6D (`recover_funds_of_swap` at the reference
  rows). Forbidden-class input taken, under the chapter-01 two-team
  procedure, for the legacy maker and taker event types, their payload
  types and the payload members that changed, at the baseline anchor, at
  `v1.1.0`, at every release row from `v1.0.0-beta` to `v3.0.0-beta` and
  at `mm2-af57160` (compared by difference), and for the dispatch of
  `recover_funds_of_swap` at `v2.6.0-beta` and `v3.0.0-beta`. Also used:
  the public JSON-serialisation library's handling of an adjacently
  tagged event without its content member and with `null` content,
  confirmed in that library's published source. No source text, private
  helper structure, log or error string, or internal decomposition was
  copied; the names given are persisted event, member and payload-form
  names and public RPC and error-type names. No sentence of the chapter
  is changed.
- *Clean-side addition of 2026-12-30 (PR #768):* the status note at the end of
  §51.6E on the classification of a spend of a UTXO swap payment by the branch
  its script takes, and on the secret read by its hash. It is
  Reloaded-original, records the maintainer's decisions of 2026-12-29 and
  2026-12-30, rests only on this repository's own script and swap code and the
  cleared text of R30, R72A, R90 and R100, takes no reference input and no
  forbidden-class input, and changes no sentence of the chapter.
- *Reloaded-original addition (2026-12-30): the pointer at the end of the
  notes to R27a on the version-two sends saved first.* Written from this
  repository's own code and chapter 52. The forbidden corpus was not
  consulted, and it needs no Dirty Gate pass. No cleared sentence was
  edited.
- *Clean-side addition of 2027-01-02 (KDF Dirty Gate: PASS on 2027-01-02,
  measure 0.03, no findings; extent: the reference event-streaming surface at
  the row `v3.0.0-beta` (32 files), with the row `v2.6.0-beta` compared
  mechanically and found identical there; method: reading plus mechanical
  comparison; measure read on the chapter 01 R35 discretionary basis; gated
  together with chapter 10 §10.19A):* the status note of that date after the
  status note of 2026-12-07 in §51.6I. It points to chapter 10 §10.19A,
  records the maintainer's decision of 2027-01-02 on the event frame, and was
  written by a session that never read the forbidden corpus. No cleared
  sentence of the chapter is changed.
