# Chapter 52 — Version-Two Atomic-Swap State Machine

**Status:** driving-spec.

The two role-specific event-sourced state machines that execute the
version-two (trading-protocol-upgrade) atomic swap — their complete
state and event sets, every success, failure, refusal, abort and
timeout transition with its exact triggering condition, the ordering of
each transition relative to wire output and persistence, the
resume mapping after a restart, the peer-to-peer message contract and
timeout budget that drives them, the per-state reserved-funds semantics
including release on unsuccessful termination, and the field and type
expectations the version-two messages impose on their counterparties.

This chapter is the version-two counterpart of
[chapter 51](51-legacy-v1-swap-state-machine.md) and is deliberately
structured to be read side by side with it.

## 52.1 Executive Summary

[Chapter 13](13-swap-version-negotiation.md) binds the version tag that
selects between the legacy protocol (value `1`) and the version-two
protocol (values `2` and `3`), and chapter 13 R13 reduces the question
"should the version-two path run?" to a single predicate on that tag.
What that predicate dispatches *into* has, until now, been specified
only in fragments. [Chapter 14](14-state-machine-runtime.md) binds the
generic persistent state-machine runtime the version-two machines are
built on, but not the graphs they drive.
[Chapters 15](15-swap-v2-utxo-path.md),
[16](16-swap-v2-pre-burn-output.md) and
[17](17-swap-v2-evm-path.md) bind the per-coin-family implementations of
the coin-trait surface the machines call, and chapter 17 §17.10 sketches
the happy-path state sequence without binding its conditions.
[Chapter 33](33-swap-v2-wire-schema-embedding.md) binds the wire schema
the messages are encoded in, but not which message is sent in which
state, by whom, how often, or for how long it is awaited.
[Chapter 44](44-database-persistence-and-migrations.md) R44.8.3 and
R44.8.4 bind the persisted row fields and the fact that an event log is
appended by UUID, but not the event vocabulary or its meaning. This
chapter closes the remaining gap: the two role graphs themselves.

The version-two swap replaces the legacy five-stage single-payment
exchange with a two-stage taker flow (a funding output that a
cooperatively co-signed spend converts into the taker payment) and a
dual-secret maker payment, as bound by chapter 15 R8–R10. Both sides run
the chapter-14 storable runtime rather than the hand-rolled loop of
chapter 51: every non-initial state produces exactly one event on entry,
the event is applied and persisted *before* the state's own work begins,
and recovery re-enters the state named by the last persisted event.

Five properties of the version-two machines are specified here for the
first time and are the practical reason this chapter exists:

1. **Both refusal signals are defined and neither is transmitted.** The
   version-two schema carries two distinct refusal encodings: the
   taker's abort action inside its negotiation message, and the maker's
   negative acknowledgement with an optional reason. Each side decodes
   and correctly acts on the refusal it may *receive*. Neither side ever
   *sends* one: on every negotiation rejection each role transitions
   straight to its terminal abort state with no wire output at all. The
   result is symmetric to — and worse than — the legacy defect bound by
   chapter 51 R34: a rejected counterparty always waits out its full
   receive budget. R37–R41 bind the transmission obligation on both
   sides.
2. **Reservations are tracked by a different mechanism than V1, and the
   swap-start balance check cannot see them.** Chapter 51 R51 binds the
   legacy reservation to membership of the running-swap registry.
   Version-two swaps do not join that registry; they record a separate
   per-coin ledger entry keyed by swap identifier. The aggregate
   locked-amount query reads both sources, but the *self-excluding*
   variant used by every swap-start balance check reads only the legacy
   registry. A node with live version-two swaps therefore admits new
   swaps against a balance it has already committed. R60 and R61 bind
   the correction.
3. **The terminal abort state does not mean "nothing was committed".**
   Both machines can reach their terminal abort state *after* their own
   payment is on chain — the maker when its refund broadcast fails, the
   taker when secret extraction or the maker-payment spend fails. A
   consumer that reads the terminal abort event as "no funds moved" is
   wrong in exactly the cases that matter. R21, R34 and R44 bind this.
4. **One receive budget is not a budget.** Every version-two receive is
   bounded by a duration plus a fixed grace allowance. One call site —
   the maker awaiting the taker's payment-spend preimage — supplies an
   absolute wall-clock deadline where a duration is required, making
   that wait effectively unbounded and leaving the maker's committed
   payment exposed with no timeout into its refund path. R51 binds the
   value as a duration.
5. **Key widths are coin-family-determined, not fixed.** Chapter 51 R62
   fixes every legacy public-key field at 33 bytes for every chain, with
   a dictated padding convention (R64) for chains whose native key is
   not a 33-byte secp256k1 point. Version two has no such rule: the
   fields are length-unconstrained byte sequences and each coin family
   transmits its own natural encoding — 33-byte compressed for the UTXO
   family, 64-byte uncompressed coordinates for the EVM family. One of
   the two deployed parse paths performs no length check and aborts the
   process on a wrong-width field supplied by a counterparty. R66–R71
   bind the width contract and the mandatory length check.

Bound rules R1–R9 cover the runtime binding and lifecycle; R10–R22 the
maker state graph; R23–R36 the taker state graph; R37–R46 the refusal,
abort and timeout contract; R47–R56 the message contract; R57–R65 the
reserved-funds semantics; R66–R73 the wire field and type expectations;
R74–R78 the reference-version split.

## 52.2 Subsystem Shape

The substrate is two parallel role-specific machines plus four shared
services they both consume:

| Surface                        | Responsibility                                                                     |
| ------------------------------ | ---------------------------------------------------------------------------------- |
| Maker state machine            | Twelve states, eleven event types (R10–R22).                                        |
| Taker state machine            | Sixteen states, fifteen event types (R23–R36).                                      |
| Per-swap message inbox         | Single-slot-per-message-kind store, sender-pinned (R47–R50).                        |
| Repeating broadcast service    | Re-transmits one message on an interval until cancelled or its state exits (R52).   |
| Per-coin reserved-amount ledger| Per-swap entries keyed by coin ticker; the version-two reservation record (R57).    |
| Per-swap exclusion lock        | Time-to-live lock preventing two runners for one swap identifier (R6).              |

Both machines are anchored to the same per-swap publish-subscribe topic,
which is the version-two swap topic prefix joined to the swap's
identifier. This topic is distinct from the legacy swap topic of
chapter 51; the two protocols never share a topic, so a peer that
understands only one of them never sees traffic it cannot decode.
Both machines subscribe to the topic when the run begins and unsubscribe
when it ends.

The substrate has five external dependencies it does not own: the
chapter-14 storable runtime; the version-two coin-trait surface bound by
chapters 15 and 17; the dex-fee descriptor and its arithmetic bound by
[chapter 08](08-fee-routing-engine.md) and
[chapter 16](16-swap-v2-pre-burn-output.md); the wire schema bound by
chapter 33; and the persistence layer bound by chapter 44. For a UTXO
coin with SPV configured, the chapter-15 payment-validation methods
this substrate calls (chapter 15 R12) additionally perform the
proof-of-inclusion check bound by
[chapter 37](37-utxo-spv-and-block-header-validation.md) §37.6; this is
a property of what that coin-trait method can conclude, not of this
chapter's own receive budgets or state transitions, which are the same
whether or not SPV is configured for either coin.

**Chapter-bound identifiers.** Every state name used in this chapter
except one is *also* the discriminant of the event that state emits on
entry, and those discriminants are externally dictated: they are
persisted verbatim in the swap's event log (chapter 44 R44.8.4) and
returned verbatim by the version-two swap-status RPC. Naming the state
by its event is therefore not a description of upstream internals but a
statement of the persisted contract. The single exception is each
machine's initial state, which emits no event; this chapter binds the
label `STATE-INITIALIZE` for it in both roles. The abort- and
refund-reason discriminants tabulated in R22, R36, R42 and R43 are
likewise persisted inside the corresponding event's payload and exposed
through the same RPC, and are bound here for that reason.

## 52.3 Bound Runtime Binding and Lifecycle Contract

**R1.** *The version-two machines are storable machines.* Both roles
MUST be implemented as chapter-14 storable state machines
(chapter 14 R20), not as a hand-rolled loop. This is the deliberate
architectural difference from the legacy machines, which chapter 51
R1–R7 binds to a hand-rolled loop and which chapter 51 D1 explicitly
declines to migrate. Consequently every rule chapter 14 binds about the
storable layer — the six-method storage contract (R19), the
transition helpers (R23, R24), the per-transition persistence auto-impl
(R25), the negative implementation that forbids the non-storable
transition helper (R26), and the recovery surface (R27–R30) — applies to
this substrate unchanged and is not restated here.

**R2.** *One event per state entry.* Every state other than
`STATE-INITIALIZE` MUST produce exactly one event when it is entered.
There is no state that produces two events, and no event that is
produced by two states. The event carries the full data the state needs
to be re-entered from storage alone (R8). This is a second deliberate
difference from the legacy machines, whose handlers return ordered
*lists* of events (chapter 51 R1) and several of whose events are
emitted from a state they do not name.

**R3.** *Transition ordering.* On every transition the runner MUST, in
this order: obtain the destination state's event; apply the event to
in-memory reservation state (R57) and emit it on the swap-status
notification stream; append it to the persistent per-swap event log and
await completion of that append; and only then invoke the destination
state's entry logic. A persistence failure MUST propagate as the
machine's error and MUST NOT allow the destination state to run.

**R4.** *Effects precede the event that records them, and the event
precedes the next state's effects.* Because of R2 and R3, a state's
wire output and chain broadcasts happen inside that state's own entry
logic, while the event describing their *results* is the entry event of
the state that follows. An implementation MUST NOT move an effect into
the event-producing accessor, and MUST NOT persist a destination event
before the source state's effect has been attempted. A crash between an
effect and its event is recovered by R8 re-entering the source state, so
every state's entry logic MUST tolerate being re-executed after a
partial effect.

**R5.** *Two entry modes.* The runner MUST support starting a fresh swap
at `STATE-INITIALIZE` and resuming a persisted swap from its event log.
The fresh-start path MUST, before the initial state runs: acquire the
exclusion lock of R6; store the initial persisted representation if no
record for the identifier already exists; start the lock-renewal
activity; subscribe to the swap topic; create the per-swap message inbox
pinned to the counterparty's peer-to-peer public key; and register the
swap in the active-swap index. On termination it MUST mark the swap
finished in storage and then perform the exact inverse: unsubscribe,
destroy the inbox, deregister from the active-swap index, and remove
every reserved-amount entry the swap holds (R59).

> **Status note (2026-12-26, KDF Spec Reader; passed the KDF Dirty Gate
> on 2026-12-26, measure 0.03; attestation in §52.16).** *The fresh start
> at the reference rows.* This note records how
> the rows `v2.6.0-beta` and `v3.0.0-beta` of
> [chapter 02](02-baseline-state.md) §2.15A start a new version-two swap
> after a match. The two rows behave alike. Which tags and which coins
> select the version-two machines is recorded in
> [chapter 13](13-swap-version-negotiation.md) §13.7B. The reading was of
> source only. No existing sentence is changed; item 6 corrects R20 and
> R30 by addition.
>
> 1. *When each role starts.* The maker starts its machine when it
>    accepts the taker's `TakerConnect` for a reserved match; it records
>    the match as connected, starts the swap and then broadcasts
>    `MakerConnected`. The taker starts its machine when it accepts that
>    `MakerConnected`. The swap identifier is the identifier of the taker
>    request on both sides.
> 2. *Inputs of each role, and where they come from.*
>
>    | Input | Maker | Taker |
>    | --- | --- | --- |
>    | Start time | the node's clock when the machine is created; not taken from the order or the match | same |
>    | Lock duration | one value for the pair, by [chapter 51](51-legacy-v1-swap-state-machine.md) §51.6K, from the orderbook tickers of its order's coins and both sides' confirmation settings; the maker-locktime multiplier is not applied to it | the same rule, from its own order's coins and both sides' settings |
>    | Confirmation and notarization settings (the four values of §52.10A item 2) | chosen from its order's settings, the settings the request carries and the two coins' own requirements | chosen from its request's settings, the settings the reservation carries and the two coins' own requirements |
>    | Maker volume, taker volume | the base and rel amounts of the reservation | same |
>    | Premium | zero | zero |
>    | Dex fee | not an input; computed inside the machine from the taker coin, the maker coin's ticker and the taker volume, first without the taker's key (R12) and again with the taker's key from the negotiation (R17) | not an input; computed inside the machine from the same three values and the taker coin's own public key |
>    | Own secret | 32 fresh random bytes (the maker secret) | 32 fresh random bytes (the funding's immediate-refund secret) |
>    | Secret-hash algorithm | from the two coins' families (the status note after R70) | same |
>    | Own message key | the order's per-order key when it has one, otherwise the node's persistent peer-to-peer key (R47); only an order of a privacy coin gets a per-order key, so for the families of this chapter it is the persistent key | same |
>    | Counterparty's message key | the signer of the `TakerConnect` it accepted | the signer of the `MakerConnected` it accepted |
>    | Confirmation-order policy | fixed (item 6) | fixed (item 6) |
>    | `swap_version` | its own order's tag | its own request's tag |
>
> 3. *Checks before the first state, in order.*
>    1. Both coins must be found active on the node. If either is not, the
>       start ends with a log line: no record, no event, no message.
>    2. The start sequence of R5: the exclusion lock of R6 (one wait of a
>       full time-to-live, then the lock-contention failure), the record
>       (written with every column of §52.10A item 2 and `events_json`
>       `[]`, only when no record exists for the identifier), the lock
>       renewal, then the topic subscription, the inbox and the
>       active-swap index. A failure of the lock or of the record write
>       ends the run with an error, before any event, message or
>       reservation.
>    3. No balance check, no reservation and no coin-family test runs
>       before the first state. The balance check is the first state's
>       (R12; the taker's check counts the taker volume plus the premium
>       plus the whole dex-fee spend, with the two fee estimates), and the
>       reservation is made when the first state's event is applied (R58).
>       A failure of the first state (block heights, fee estimates,
>       balance) ends in `Aborted` with its reason of R22 or R36; the
>       record then holds that one event and the swap is finished.
>
>    A record whose event list stayed empty (the node stopped between the
>    record write and the first event) is refused on resume (R9, first
>    case) and is neither resumed nor marked finished.
> 4. *What happens to the order.* The match is consumed whatever the
>    start's outcome. The maker's match stays in its order as connected
>    and keeps its volume reserved (chapter 59 R59.4.4); the order
>    announces its reduced volume and is never matched again with that
>    request. The taker's order is removed as filled as soon as the start
>    is handed off. Neither side matches again for that swap, and neither
>    side runs the swap as a legacy swap after a version-two start failed
>    or aborted.
> 5. *Messages.* The topic is per swap: the prefix `swapv2`, a slash, and
>    the swap identifier in hyphenated lowercase text. A role subscribes
>    to it in item 3.2, before its first state, and leaves it when the run
>    finishes: after it marks the swap finished, together with the inbox,
>    the active-swap index entry and the reservations (R5, R59). The
>    taker waits for nothing from the maker before its first state: the
>    `MakerConnected` that started it is the last message it waits for.
>    Its first state reads the block heights, the fees and the balance;
>    only `Initialized` waits for the maker's negotiation message (R25).
>    The maker sends its first negotiation message in `Initialized`. Since
>    the maker starts before it broadcasts `MakerConnected`, that first
>    message can go out before the taker has subscribed; it is then not
>    received, and the taker takes the next repeat thirty seconds later
>    (R52), within the budget of R51.
> 6. *The confirmation-order policy is fixed.* At these rows no
>    configuration key and no RPC member selects the policy of R20 and
>    R30. A fresh start and a resume both use the defaults: the maker
>    proceeds on the visibility of the taker funding, the taker waits for
>    the maker payment's confirmations before the funding spend, and both
>    wait for the confirmation of their own claim before `Completed`. The
>    "operator-selectable stricter policy" of R20 and the "non-default
>    policy" of R30 exist at these rows only as unused alternatives inside
>    the machines; no operator can reach them.
>
> **Code-quality finding (informative; trigger: plainly visible while
> reading the start and finish sequence).** At these rows the release of
> item 5 runs only when the run finishes through a final state. A run that
> ends with a runtime error after the subscription (for example a failed
> event write) leaves the topic subscribed, the inbox, the active-swap
> index entry and the reservations in place until the node stops. R59
> already binds this project to release them on every exit; no change to
> R59 is proposed.

> **Status note (2026-12-28, Reloaded-original, clean side).** *The fresh
> start in this project, first step.* For a pair of two standard UTXO
> coins that chapter 13 §13.7B and its note of this date send to the
> version-two machines, each role starts its machine with the inputs of
> item 2 of the note above and the start sequence of its item 3.2. These
> points are this project's own:
>
> 1. *The taker's room check.* Before the start sequence the taker runs
>    the check of free chain places that a legacy taker runs at its fee
>    step, and reserves the places. When there is no room it starts no
>    swap, writes no record and logs the refusal. This differs from item
>    3.3 of the note above.
> 2. *The lock.* The lock of R6 is taken with its time-to-live of forty
>    seconds, one wait of a full time-to-live and one retry, and is
>    refreshed every thirty seconds. The refresh stops when the run ends.
>    This holds for a resumed swap too.
> 3. *Release on every exit.* After a start sequence that succeeded, the
>    topic, the inbox, the active-swap entry, every reserved amount and the
>    chain places are released however the run ends: through a final
>    state, after a runtime error, or after a failed write of the finished
>    mark (R59). This holds for a resumed swap too, and answers the
>    code-quality finding above. A start whose lock or record write fails
>    releases the chain places, and the lock if it took one.
> 4. *The dex-fee columns of a new record* are written as §52.10A item
>    2.2 states: the maker writes the estimate made without the taker's
>    key, the taker the fee its funding is built with. The known limit on
>    these columns in item 8 of the note of §52.10A no longer holds for a
>    record written from now on.
> 5. *The confirmation-order policy* of item 6 of the note above is one
>    fixed value in the code, read by a fresh start and by a resume; a
>    test pins it.

> **Status note (2027-01-02, Reloaded-original, clean side; maintainer's
> decision of 2027-01-02).** *The taker's room check counts the premium.*
> Item 1 of the note above checked the room for the volume and the dex
> fee only. Since the taker funding holds a premium (the second status
> note of 2027-01-01 after R12), this note adds it. No existing sentence
> is changed.
>
> 1. *One read.* The fresh start reads the premium once, before the room
>    check, and checks the room for the whole funding: the volume, the
>    dex fee and the premium. `Initialize` takes the same value and does
>    not read it again, so the room check, the balance check, the send-fee
>    estimate, the funding, the reservation and the event of `Initialized`
>    use one value. Nothing new is stored.
> 2. *A failed read.* The room check is skipped, since nothing can move
>    before `Initialize`, and `Initialize` ends the swap in `Aborted` with
>    `FailedToGetTakerFundingSpendFee`, after the two start-height reads
>    as before. A start whose height read fails too still ends with the
>    height's reason.
> 3. *Other swaps.* The amount that other starts see as held by a running
>    taker, from `Initialized` until its funding is sent, includes its
>    premium.
>
> The reference was not checked for this note. Tests: the tests of the
> version-two funding premium and of the send-fee reservation.

**R6.** *Single runner per swap.* Before any state runs, the runner MUST
acquire a per-swap-identifier exclusion lock with a forty-second
time-to-live. If the lock is held, the runner MUST wait one full
time-to-live period and retry exactly once; if it is still held the
runner MUST fail the run with a typed lock-contention error and MUST NOT
emit any event. While the run proceeds the lock MUST be refreshed on a
thirty-second interval, i.e. strictly more often than its time-to-live.
This contract is identical to chapter 51 R5 and the two protocols MUST
use the same lock namespace, so that a legacy and a version-two runner
can never both claim one swap identifier.

**R7.** *Resume requires both coins.* Before a persisted version-two
swap can be recreated, both its coins MUST be activated. The recovery
path MUST wait, polling at one-second resolution, until each coin is
found, and MUST abandon the attempt only on a hard lookup error. The
wait MUST NOT be bounded by a timeout: a swap whose coin the user has
not yet re-enabled must resume when they do, not be lost.

**R8.** *Resumption re-enters the state named by the last event.* The
resume map MUST be the identity: for every non-terminal event, the
machine resumes the state that emitted it, and that state's entry logic
runs again from the beginning. This is a total function and MUST NOT
depend on in-memory state. It is a deliberate simplification relative to
chapter 51 R7, R19 and R32, where the legacy resume map is a
many-to-one function that sends several events to a state other than the
one that produced them. Because the map is the identity, R4's
replay-tolerance requirement is the whole of the recovery contract.

**R9.** *Four refusals to resume.* Recreation MUST fail, emitting no
event and taking no reservation, in exactly four cases: the persisted
event list is empty; the last persisted event is `Aborted`; the last
persisted event is `Completed`; and the last persisted event is one of
the role's refund-terminal events (R22, R36). A fifth case — stored
transaction, preimage, signature, public-key or address bytes that no
longer parse — MUST also fail recreation, and MUST do so with a distinct
parse-failure error so that an operator can tell a corrupt record from a
finished one. A swap whose coin pair is not a supported version-two
combination MUST be left unfinished in storage and retried on a later
start rather than marked finished.

> **Status note (2026-12-15, Reloaded-original, clean side; maintainer
> decision of 2026-12-15).** *A state that fails while the node is
> stopping.* The rules of chapter 51 (its status note of 2026-12-15 after
> R58B) for the version-two machines. No existing sentence is changed.
>
> 1. *A failure is not stored.* When a state ends while the node is
>    stopping and its transition goes to `Aborted` or to a state whose
>    name ends in `RefundRequired`, the event of that transition is not
>    stored. The machine's own handling of the event does not run
>    either, so its reservations and the stream are unchanged. The run
>    ends, the swap is not marked finished, and at the next start it
>    resumes at the state that failed (R8).
> 2. *The exception.* The two states that pay from the wallet send
>    without looking for an earlier send of the same payment:
>    `TakerFundingReceived` (the maker payment) and `Negotiated` (the
>    taker funding). When such a send fails while the node is stopping,
>    its transition to `Aborted` is stored as before, unless the error
>    of the send says that nothing was signed because the node is
>    stopping. That error carries a fixed marker; the EVM send whose wait
>    for the nonce lock ends because the node is stopping is the first to
>    carry it (chapter 35, the status note of 2026-12-15 after T35.41).
>    With the marker, item 1 applies.
> 3. *No next state.* When a state ends while the node is stopping, the
>    machine stores what items 1 and 2 let it store and then ends the run
>    instead of running the next state. A transition to a final state
>    that is not a failure (`Completed`, or a state whose name ends in
>    `Refunded`) is stored and finishes the swap as before, and so does
>    the stored abort of item 2: the final state only finishes the swap,
>    and a stored final event that is not finished would not resume.
>
> The events and the reason vocabularies of R22 and R36 are unchanged. A
> fresh version-two swap does not start in Reloaded today (the status
> note of 2026-11-27 after R18), so the rules apply to swaps resumed from
> storage. The reference was not checked for this note. Test row T24.

## 52.4 Bound Maker State Graph

**R10.** *State set.* The maker machine MUST have exactly twelve states:
`STATE-INITIALIZE`, `Initialized`, `WaitingForTakerFunding`,
`TakerFundingReceived`, `MakerPaymentSentFundingSpendGenerated`,
`TakerPaymentReceived`,
`TakerPaymentReceivedAndPreimageValidationSkipped`, `TakerPaymentSpent`,
`MakerPaymentRefundRequired`, `MakerPaymentRefunded`, `Aborted`, and
`Completed`. The last three are terminal. `STATE-INITIALIZE` emits no
event; the other eleven emit the identically-named event (R2, R22).

**R11.** *Derived time values.* The maker MUST fix, from its own start
time and the negotiated lock duration, exactly these values, and MUST
NOT re-derive them later in the swap:

| Derived value                          | Definition                                  |
| -------------------------------------- | ------------------------------------------- |
| maker payment locktime                 | start time + 2 × lock duration              |
| taker-payment confirmation deadline    | start time + ⅔ × lock duration              |
| taker-funding confirmation deadline    | maker payment locktime                      |
| taker-payment-spend confirmation deadline | maker payment locktime                   |

The maker payment locktime is what the taker independently recomputes
and compares in R25; the ⅔ deadline bounds both the maker's search for
the funding spend (R18) and its wait for the taker payment's
confirmations (R19).

> **Pointer (informative; KDF Spec Reader 2026-12-08; passed the KDF
> Dirty Gate with chapter 51 §51.6K on 2026-12-08).**
> At the rows `v2.6.0-beta` and `v3.0.0-beta`, the matching step computes
> one lock duration for the pair before it chooses between the legacy and
> the version-two machine. The version-two machine receives that same
> value. Its rule (base value, slow-coin and notarization factors,
> orderbook-ticker input) is [chapter 51](51-legacy-v1-swap-state-machine.md)
> §51.6K R119–R124. R11 is not edited.

**R12.** *Initialize.* `STATE-INITIALIZE` MUST, in order: read the
maker coin's current block height; read the taker coin's current block
height; obtain the sender-side trade-fee estimate for the maker coin at
the swap-start approximation stage for exactly the maker volume; obtain
the receiver-side trade-fee estimate for the taker coin at the same
stage; and verify the node's balance covers the maker volume plus both
estimates, excluding amounts already reserved by *other* swaps (R61).
Failure of any of these five steps MUST transition to `Aborted` with the
corresponding reason of R22. On success it MUST transition to
`Initialized`, whose event carries both start-block heights and both
trade-fee estimates.

> **Status note (2026-12-28, Reloaded-original, clean side).** *The
> balance check at the first state, in this project.* The check of this
> rule, and the taker's check at its own first state, did not hold three
> points of this rule. The amounts that other swaps had reserved were not
> left out. The maker did not count the receiver-side estimate. And the
> send fee of a token, which its platform coin pays, was added to the
> token amount and compared with the token balance, so the platform
> coin's balance was not checked. A swap could therefore start and send,
> and then fail to pay a later fee; its funds came back by refund after
> the lock time. This note states the check as this project now runs it,
> for both roles. No existing sentence is changed.
>
> 1. *Per coin.* The check sums what the swap needs in each coin. The
>    own coin needs its amount: for the maker, the maker volume; for the
>    taker, the taker volume plus the total dex-fee spend plus the premium
>    (the note of 2026-12-22 after R58, item 5). Each of the two estimates
>    is added to the coin that pays it, so two amounts in one coin are
>    counted together. An estimate that is paid out of the trading volume
>    counts nothing, the predicate of R62.
> 2. *Other swaps.* For each coin, the spendable balance less the amounts
>    reserved by other swaps (R61), the swap itself excluded, must cover
>    the sum. A fee coin that is neither swap coin is read as the paying
>    coin's platform balance.
> 3. *The reason.* A shortfall, or a balance that cannot be read, ends
>    the swap with the balance-check reason of R22 (for the taker, its own
>    list). For a shortfall, its text names the coin, the amount
>    available, the amount required and the amounts locked by other
>    swaps; for a balance that cannot be read, it carries the error of
>    the read.
> 4. *The taker.* Item 6 of the note of 2026-12-22 after R58 still holds
>    for the dex fee. The send fee is no longer part of the taker coin's
>    amount; it is added to the coin that pays it, which for a UTXO taker
>    coin is the same coin. The taker now also counts the receiver-side
>    estimate, the fee to spend the maker payment.
>    The last bullet of T33, which names the send fee as part of the
>    amount the taker's check requires, is superseded for the send fee
>    by this item: the send fee is checked in the coin that pays it.
> 5. *Not changed.* The legacy check of chapter 51 is unchanged. A
>    failure to read a start height or a fee estimate still ends the swap
>    with an internal error instead of its own reason of R22.
>
> The reference was not checked for this note. Test row T34.

> **Status note (2026-12-31, Reloaded-original, clean side; maintainer's
> decision of 2026-12-30).** *The start reads end with their own
> reasons.* The last sentence of item 5 of the note above no longer
> holds. At the first state of either role, a failed read ends the swap
> in `Aborted` with its own discriminant:
>
> 1. *The start heights.* A failed read of the maker coin's height ends
>    with `FailedToGetMakerCoinBlock`, and of the taker coin's height
>    with `FailedToGetTakerCoinBlock`, for both roles.
> 2. *The maker's estimates.* The sender-side estimate for the maker
>    coin ends with `FailedToGetMakerPaymentFee`, and the receiver-side
>    estimate for the taker coin with `FailedToGetTakerPaymentSpendFee`
>    (R22).
> 3. *The taker's estimates.* The sender-side estimate for the taker
>    coin ends with `FailedToGetTakerPaymentFee`, and the receiver-side
>    estimate for the maker coin with `FailedToGetMakerPaymentSpendFee`
>    (R36).
> 4. *The text.* Each value is the error of the read, as for a balance
>    that cannot be read (item 3 of the note above). It reaches the same
>    places as the text of the internal error before.
> 5. *The order.* The reads keep the order of this rule. On a UTXO coin
>    the sender-side estimate is built from the wallet's unspent outputs,
>    so a wallet that cannot fund the swap can end at that estimate, with
>    its reason, before the balance check is reached.
>
> Each discriminant is stored in the form §52.10A item 4 gives for a text
> value, and a record that ends with one of them refuses resume as any
> `Aborted` record does. Other places that end with an internal error are
> not changed. The reference was not checked for this note. Test row T34
> (its status note of 2026-12-31).

> **Status note (2026-12-31, Reloaded-original, clean side).** *The
> taker's send-fee estimate.* The taker now obtains the sender-side
> estimate for the taker coin for the whole amount of its funding: the
> taker volume plus the total dex-fee spend plus the premium, the amount
> of item 1 of the status note of 2026-12-28 above. Before, it obtained
> it for the taker volume alone. On a UTXO coin whose funding needed one
> input more than the volume, the estimate, the balance check and the
> send-fee reservation then fell short by the fee of that input.
>
> 1. *The order.* The order of the reads is unchanged. The dex fee is
>    computed from values the swap already holds, not read. A dex fee
>    that cannot be computed now ends the swap before the two estimates.
> 2. *The wallet.* A wallet that covers the volume but not the whole
>    amount ends at the estimate with `FailedToGetTakerPaymentFee` (item
>    5 of the note above).
> 3. *The maker.* The maker's estimate is unchanged: the maker payment
>    is the maker volume.
>
> The reference was not checked for this note. Test row T34 (its second
> status note of 2026-12-31).

> **Status note (2027-01-01, Reloaded-original, clean side; maintainer's
> decision of 2026-12-31).** *The same estimate before the swap.* The
> balance check of a taker's `buy` or `sell` and the preview of a taker
> swap (`trade_preimage`) now ask the taker coin's sender-side estimate
> for the amount of the funding when this node would put the tag `2` on
> the new order of the pair (the plan `v2-swap-start-path`, section 3
> item 1). Before, they asked it for the taker volume alone.
>
> 1. *The amount.* The taker volume plus the total dex-fee spend of the
>    version-two dex fee, computed without the swap's own key, which is
>    not known yet. A new swap has no premium, so none is added.
> 2. *One estimate.* The preview reports the same estimate that its
>    balance check counts, so the preview and the order agree.
> 3. *A match that runs the legacy swap.* The other side may still turn
>    the match into the legacy swap; the estimate is then the higher one.
> 4. *Not changed.* A pair for which this node would put the tag `1`,
>    and the legacy swap's own start, keep the estimate for the volume.
>    The rest of the check is unchanged; it still counts the dex fee of
>    the legacy swap and the fee to send it as its own transaction.
>
> The reference was not checked for this note. Test row T34 (its status
> note of 2027-01-01).

> **Status note (2027-01-01, second, Reloaded-original, clean side;
> maintainer's decisions of 2027-01-01).** *The taker's premium.* The
> taker funding now holds a premium: the taker's own fee of the funding
> spend ([Chapter 15](15-swap-v2-utxo-path.md), the status note of
> 2027-01-01 after R22, item 1). This note adds it to the taker's first
> state and to the check before the swap. No existing sentence is
> changed.
>
> 1. *The read.* The taker reads the premium after the two start heights
>    and before the dex fee, the estimates and the balance check, so that
>    the amount of item 1 of the status note of 2026-12-28 above, and the
>    estimate of the status note of 2026-12-31 on the send fee, include
>    it. A failed read ends the swap in `Aborted` with its own
>    discriminant, `FailedToGetTakerFundingSpendFee`, whose value is the
>    error of the read (R36).
> 2. *The event.* The event of `Initialized` carries the premium, as a
>    member that is additive and defaulted. A resumed taker takes the
>    premium from that event; a record whose event has no such member
>    resumes with a premium of zero, and its funding is then refused by
>    the maker (the status note of 2027-01-01 after R17, item 5).
> 3. *Before the swap.* Item 1 of the status note of 2027-01-01 above no
>    longer holds for the premium: when this node would put the tag `2` on
>    the new order of the pair, the balance check of `buy` and `sell` and
>    the preview of `trade_preimage` read the premium in the same way and
>    add it, both to the amount whose send fee is estimated and to the
>    amount the balance must cover. The preview lists it as its own fee,
>    `fee_to_spend_taker_funding`, in the taker coin, and counts it in
>    `total_fees`. A pair with the tag `1` and a maker's preview are
>    unchanged.
> 4. *The status.* The status of a version-two taker swap, in
>    `my_swap_status`, `my_recent_swaps` and `active_swaps`, shows the
>    premium of the event of item 2; a record without it shows the stored
>    premium as before. The record's layout is unchanged.
>
> The reference was not checked for this note. Test row T34 (its second
> status note of 2027-01-01).

**R13.** *Negotiate.* `Initialized` MUST begin repeatedly broadcasting
the maker's negotiation message (R52) and then wait for the taker's
negotiation message within the negotiation budget (R51). It MUST then
apply, in this order:

| # | Check                                                                                   | On failure                          |
|---|------------------------------------------------------------------------------------------|-------------------------------------|
| 1 | A taker negotiation arrived within the receive budget.                                    | refuse (R38), `Aborted`             |
| 2 | The negotiation carries a data-bearing action rather than the abort action.                | `Aborted`, MUST NOT refuse (R40)    |
| 3 | The action is present at all (a message carrying neither branch is a protocol violation). | refuse, `Aborted`                   |
| 4 | The absolute difference between the two sides' declared start times is at most 60 seconds. | refuse, `Aborted`                  |
| 5 | The taker's declared funding locktime equals the taker's declared start time plus three lock durations, exactly. | refuse, `Aborted` |
| 6 | The taker's declared payment locktime equals the taker's declared start time plus one lock duration, exactly.    | refuse, `Aborted` |
| 7 | The taker coin accepts the taker's declared taker-coin public key.                        | refuse, `Aborted`                   |
| 8 | The maker coin accepts the taker's declared maker-coin public key.                        | refuse, `Aborted`                   |

On success it MUST cancel the negotiation repeat and transition to
`WaitingForTakerFunding`, whose event carries the two locktimes the
maker *recomputed* (not the values as received), the taker's two
per-coin public keys, the taker's optional per-coin swap-contract
addresses, and the taker's secret hash.

> **Pointer (informative; Spec Reader 2026-10-25, cleared by the Dirty
> Gate with chapter 60 on 2026-10-25).** None of R13's checks concerns volume. A trade too small
> for the fees it will deduct is not refused at negotiation; it fails at
> R17 (a funding value that does not match exactly, or that cannot cover
> the funding-spend fee plus dust) or at a later spend.
> [Chapter 60](60-trading-floors-and-refusal-contract.md) R60.5.4–R60.5.6
> binds each point and what each party observes, including the exact
> funding match that makes the taker coin's minimum transaction amount a
> value both peers must agree on.

**R14.** *Clock-skew bound.* The 60-second bound of R13 check 4 MUST be
exactly 60 seconds and MUST be the same value the legacy machines use
(chapter 51 R12). It is three times the peer-to-peer layer's per-peer
clock-gap tolerance. Implementations MUST NOT widen it and MUST NOT let
the two protocols drift apart on this value, because both sides derive
locktimes from their own clocks and checks 5 and 6 would otherwise admit
a pair whose locktimes disagree.

**R15.** *Locktime expectation asymmetry.* The maker's expectation of
the taker's *funding* locktime is three lock durations and of the
taker's *payment* locktime is one, while its own payment locktime is two
(R11). This three-tier ladder — taker payment first, maker payment
second, taker funding last — is the protocol's safety ordering and MUST
be preserved exactly. It is the version-two replacement for the
two-tier legacy ladder of chapter 51 R10 and R22, and the two MUST NOT
be conflated.

**R16.** *Await taker funding.* `WaitingForTakerFunding` MUST begin
repeatedly broadcasting the *positive* negotiation acknowledgement (R52)
and wait for the taker's funding-information message within the
negotiation budget (R51). A receive timeout, or funding transaction
bytes that do not parse, MUST transition to `Aborted` with the
corresponding reason. On success it MUST cancel the acknowledgement
repeat and transition to `TakerFundingReceived`, whose event carries the
funding transaction identifier.

**R17.** *Validate funding, gate on it, and pay.* `TakerFundingReceived`
MUST, in order:

1. validate the funding transaction semantically against the negotiated
   payment and funding locktimes, both secret hashes, the taker's
   taker-coin public key, the premium, the trading amount, and the
   dex-fee descriptor **recomputed with the taker's public key** rather
   than the pre-negotiation estimate (chapter 16 R12A, including the
   no-fee waiver of R7 and the netid-selected ticker exemption of
   R12B), requiring the funding output value to match exactly
   (chapter 15 R17);
2. apply the propagation gate of R20;
3. generate the funding-spend preimage and the maker's signature over
   it;
4. broadcast the maker payment.

Any failure MUST transition to `Aborted` with the corresponding reason
of R22. Step 4 is the last maker failure that terminates with nothing
committed; every failure after it routes into the refund state (R21).
On success it MUST transition to
`MakerPaymentSentFundingSpendGenerated`, whose event carries the maker
payment identifier, the funding identifier, and the funding-spend
preimage together with its signature.

> **Status note (2027-01-01, Reloaded-original, clean side; maintainer's
> decisions of 2027-01-01).** *The maker's minimum fee and its send
> window.* Step 1 no longer asks for an exact value: the funding must hold
> the taker payment and a premium of at least the maker's minimum fee of
> the funding spend ([Chapter 15](15-swap-v2-utxo-path.md), the status note
> of 2027-01-01 after R22). This note states how the maker reads that
> minimum and when it may still pay. No existing sentence is changed.
>
> 1. *The arrival.* `WaitingForTakerFunding` records when the funding
>    information arrived. The event of `TakerFundingReceived` carries that
>    time, as a member that is additive and defaulted.
> 2. *The read of the minimum, before step 1.* For a coin whose fee is
>    per size, the maker reads the node's minimum relay fee. A read that
>    cannot be made (no connected server, a broken connection, a timeout)
>    is made again every 5 seconds until 60 seconds after the arrival;
>    the first wait is logged as a warning, the later ones at debug
>    level. A native daemon that answers with an error, or with an answer
>    that cannot be read, ends the read at once. An Electrum server that
>    does so is passed over, and another connected server of the coin is
>    asked within the same 60 seconds; the read ends when no server is
>    left. A read that ends without a value ends the swap in `Aborted`
>    with the funding validation reason of R22, before the maker pays.
> 3. *The send window, just before step 4.* The maker signs and sends its
>    payment only while no more than 150 seconds have passed since the
>    arrival. After that, the swap ends in `Aborted` with its own
>    discriminant, `MakerPaymentSendWindowPassed`. The taker waits 180
>    seconds for the maker payment (R51), counted from its send of the
>    funding information, while the 150 seconds count from the maker's
>    arrival; a maker that pays stays inside that wait when the funding
>    information reaches it within 30 seconds of the send.
> 4. *A saved payment.* The re-entry that sends a saved maker payment
>    again (the status note of 2026-12-30 after R44) comes before the read
>    and the window and is not bound by them.
> 5. *Resumed swaps.* The rule applies to every swap, one resumed from
>    storage included. A record without an arrival time is refused right
>    after the re-entry of item 4, before the read of item 2, with the
>    discriminant of item 3; a funding with a premium of zero is refused
>    by the check. In both cases the maker has not paid, and the taker
>    refunds its funding.
> 6. *The status.* The event of `MakerPaymentSentFundingSpendGenerated`
>    carries the premium the checked funding holds, as a member that is
>    additive and defaulted, and the maker's status shows it. When a saved
>    payment is sent again, the premium is computed from the stored
>    funding; if that fails, the status shows the stored premium, and the
>    send is not delayed.
>
> The reference was not checked for this note. Test row T34 (its second
> status note of 2027-01-01).

**R18.** *Announce the payment and watch for the funding spend.*
`MakerPaymentSentFundingSpendGenerated` MUST begin repeatedly
broadcasting the maker-payment message — carrying the maker payment
bytes, the funding-spend preimage and the maker's signature over it —
and MUST keep that repeat running for the whole life of the state (R52).
It MUST then poll the taker coin for a spend of the funding output,
starting from the taker-coin start block, until the ⅔ deadline of R11,
sleeping thirty seconds between polls and after any transient
node error. The poll result determines the transition:

| Poll result                                   | Transition                                                                     |
|-----------------------------------------------|--------------------------------------------------------------------------------|
| Cooperative spend (funding became the taker payment) | `TakerPaymentReceived`, or `TakerPaymentReceivedAndPreimageValidationSkipped` when the taker coin declares the preimage exchange unnecessary (chapter 15 R25) |
| Timelock refund of the funding                | `MakerPaymentRefundRequired`                                                   |
| Secret-reveal refund of the funding           | `MakerPaymentRefundRequired`, carrying the taker secret recovered from the refund |
| Nothing found, or a transient node error      | sleep thirty seconds and poll again                                             |
| Any non-transient search error                | `MakerPaymentRefundRequired`                                                   |
| Deadline reached                              | `MakerPaymentRefundRequired`                                                   |

The maker MUST NOT expect a message announcing the taker payment. It
learns of the taker payment only by observing the chain. This is a
deliberate difference from the legacy protocol, where the taker payment
arrives as a message (chapter 51 R42).

> *Status note (2026-11-23, Reloaded-original; maintainer decision of
> 2026-11-23).* Chapter 51 §51.6G R100 binds the version-two machines in
> full. For the search for the funding spend: a failure to reach the node,
> and an answer of the node that cannot be decoded, are transient node
> errors for every coin family, and the state sleeps thirty seconds and
> polls again. Only an error that is not the node's (for example an input
> transaction that is not valid, or a missing contract setting) is a
> non-transient search error. No sentence of R18 is changed.

> *Status note (2026-11-24, Reloaded-original; maintainer decisions of
> 2026-11-23).* A search that chapter 51 §51.6G R100 item 3 calls
> undetermined is neither "nothing found" nor a transient node error.
> The state takes no transition on it and searches again after thirty
> seconds, also after the ⅔ deadline. The wait ends at the later of two
> moments (R100 item 9 with its notes): the maker payment locktime plus
> 3700 seconds, and 3700 seconds after the first undetermined answer
> that the state's current run reads at or after that locktime; an
> undetermined answer before the locktime is waited on and does not
> start the count. That first moment is not stored, so a resumed
> swap starts a new wait. A coin read whose answer can be undetermined
> MUST answer so, and never as timed out, nothing found or not
> confirmed. The state then ends in `Aborted` with its
> existing funding-spend-error discriminant. The text names the read,
> the coin and the fix (a node on a second host or `swap_evidence_node`,
> then `recover_funds_of_swap`) and carries no error text of a node
> read; the log has one warning per wait, also without error text. R44
> applies: the maker payment is on chain. A determined answer keeps the
> transitions of the table, with one exception: a cooperative spend that
> is found after an undetermined search and after the ⅔ deadline counts
> as not found in time, and the state goes to
> `MakerPaymentRefundRequired` as for a reached deadline, the maker's
> secret unused. The notes of this date after R19, R21, R30,
> R31 and R34 use the same wait, text and log rules. No sentence of R18
> is changed.

> *Status note (2026-11-27, Reloaded-original; maintainer decisions of
> 2026-11-23).* The version-two coin reads of the UTXO and EVM families
> now meet the coin-side rule of the note of 2026-11-24 and ask two
> nodes under the coin's evidence policy of chapter 51 §51.6G R100. This
> holds for the search for the funding spend, the search for the spend
> of the taker payment, the refund gate and the confirmation reads of
> the maker payment, the taker payment and the node's own claim. An
> agreed answer is the answer; with a trusted node its answer alone is
> taken; an undetermined read is answered with the marker of the swap
> evidence text and is never "timed out", "nothing found" or "not
> confirmed". A call whose limit has not passed asks its nodes at least
> once, and answers "timed out" only after a determined read that
> showed no spend or too few confirmations. A coin with no agreed-reads
> policy keeps its one node, and a failed read is an error that carries
> the marker. A spend of the taker payment that does not spend it at
> its first input is answered as undetermined. The family switch that
> lets a fresh version-two swap start is a later step. No sentence of
> R18 is changed.

> *Status note (2026-12-26, Reloaded-original; maintainer's decision of
> 2026-12-26).* The abort at the bound of the search for the funding
> spend (the note of 2026-11-24 above) is recovered by
> `recover_funds_of_swap`: one attempt of the refund of the maker
> payment ([chapter 51](51-legacy-v1-swap-state-machine.md), the second
> status note of 2026-12-26 after the note of 2026-11-26 on the
> recovery). Its text no longer names a node on a second host or
> `swap_evidence_node`: it says that the call, run once the servers of
> the swap's coins answer again, refunds the maker payment. No sentence
> of R18 is changed.

**R19.** *Spend the taker payment.* `TakerPaymentReceived` MUST wait for
the taker payment to reach the order's configured taker-coin
confirmation and notarisation settings, with the ⅔ deadline of R11 as
its cut-off and a ten-second poll interval; then await the taker's
payment-spend preimage message within the budget bound by R51; then
parse the preimage and the signature; then validate the preimage against
the spend the maker expects to make; then sign and broadcast the spend,
revealing the maker's secret. Every one of these five failures MUST
transition to `MakerPaymentRefundRequired` with the corresponding reason
of R22. On success it MUST transition to `TakerPaymentSpent`.

`TakerPaymentReceivedAndPreimageValidationSkipped` MUST behave
identically except that it neither awaits, parses nor validates a
preimage, and instead signs and broadcasts the spend directly. Its two
failure paths are the confirmation wait and the broadcast, both routing
to `MakerPaymentRefundRequired`.

> *Status note (2026-11-23, Reloaded-original; maintainer decision of
> 2026-11-23).* No refund follows the maker's own claim. In
> `TakerPaymentSpent` the spend of the taker payment is broadcast, and the
> state has no transition to `MakerPaymentRefundRequired`. When the
> confirmation of the spend is awaited, a failed or timed-out read is
> repeated at the ten-second poll interval. The state ends in `Completed`
> when the confirmation is read. It ends in `Aborted` when the read still
> fails at the later of two moments (chapter 51 §51.6G R100 item 9 with
> its notes): the maker payment locktime plus 3700 seconds, and 3700
> seconds after the state was entered in its current run. That moment of
> entry is not stored, so a resumed swap starts a new wait of 3700
> seconds. No discriminant is added to the reason vocabularies of R22
> and R36. The maker's abort carries the existing `InternalError`
> discriminant. Its text opens with one fixed phrase that both roles
> share, "Own claim was broadcast but its confirmation could not be
> read: " (one line in the text), and then names the coin and the claim
> transaction by its hash. The text is stored with the swap and shown by
> the status RPCs, so it carries no error text of a node read. While
> the read is repeated, the log has one warning per wait, which names
> the coin and the claim transaction and, as chapter 51 R80 says of its
> warning, no server address, URL, host or response text; the error
> text of a failed read is logged at debug level only. R44 applies:
> this `Aborted` is reached with the claim on the network, and the
> phrase is what tells it from an abort with nothing committed. No other
> abort text carries the phrase; in particular the maker's aborts on a
> confirmation timeout, which commit nothing, do not.

> *Status note (2026-11-24, Reloaded-original; maintainer decisions of
> 2026-11-23).* In both states of R19 the wait for the taker payment's
> confirmations follows the note of this date after R18. An undetermined
> read is repeated at the ten-second poll interval and does not lead to
> `MakerPaymentRefundRequired`. The bound is counted from the maker
> payment locktime. At the bound the state ends in `Aborted` with the
> existing `InternalError` discriminant, never with the
> confirmation-timeout one; its text says that the maker payment is on
> chain and that nothing was claimed or refunded. A read that follows an
> undetermined one is given a time limit that has not passed, also after
> the ⅔ deadline, so that it asks the nodes before it can end as timed
> out; the ⅔ deadline itself is judged by the state. A confirmation that
> is read after an undetermined read and after the ⅔ deadline counts as
> not read in time. A determined failure, a read that timed out after
> asking the nodes included, keeps R19's transition.

> *Status note (2026-11-26, Reloaded-original; maintainer decisions of
> 2026-11-23 and 2026-11-26).* In `TakerPaymentSpent` the wait for the
> confirmation of the maker's own claim tells a claim that is not
> confirmed yet from a claim that was mined but failed. A claim that was
> mined but failed is sent again, a limited number of times: the same
> spend of the taker payment, built and broadcast anew, before the bound
> of the note of 2026-11-23 above; the wait then reads the claim sent
> again, and after the last resend it only reads until the bound. A claim
> that is not confirmed yet is only read again. Neither leads to a
> refund. The coin
> tells a claim that was mined but failed by one fixed marker in the
> error text of its confirmation read; only a coin whose mined
> transactions can fail gives it, and a UTXO coin never does. The claim
> sent again is not stored with the swap; a resumed swap reads the claim
> its event holds. No state, event field or discriminant is added. No
> sentence of R19 is changed.

> *Pointer (2026-12-09, clean side; maintainer decisions LKC and LKD of
> 2026-12-09, LKJ, LKK, LKL and LKQ of 2026-12-10).* The legacy machines
> take over this own-claim wait in
> [chapter 51](51-legacy-v1-swap-state-machine.md) §51.6L (R128 to R139).
> Like this note, they count at most three resends per run in memory and
> record no resent claim. They differ in four points, which the
> informative note after §51.6L R130 records:
>
> - they look at the payment before each resend;
> - they raise the gas limit of each resend;
> - they end at once when the last resend has failed too;
> - they broadcast an unconfirmed claim on a UTXO-based coin again.
>
> None of these is applied to this chapter. The code-quality finding there
> (item 2) concerns the marker this note relies on: a QRC20 coin does not
> give it today, and §51.6L R136 binds it. No sentence of this chapter is
> changed.

> *Pointer (2026-12-26, KDF Spec Reader; passed the KDF Dirty Gate on
> 2026-12-26, measure 0.01).* Which signatures make the reference maker accept the taker's
> payment-spend preimage message in `TakerPaymentReceived`, and whether
> the message is tied to the gossip peer that delivered it, is recorded
> in the status note of this date after R51. No sentence of R19 is
> changed.

> *Status note (2026-12-26, Reloaded-original; maintainer's decision of
> 2026-12-26).* The abort at the bound of the read of the taker
> payment's confirmation (the note of 2026-11-24 above) is recovered by
> `recover_funds_of_swap`: one attempt of the refund of the maker
> payment, with the look at the taker payment that keeps two agreeing
> hosts ([chapter 51](51-legacy-v1-swap-state-machine.md), the second
> status note of 2026-12-26 after the note of 2026-11-26 on the
> recovery). Its text no longer names a node on a second host or
> `swap_evidence_node`: it says that the call, run once the servers of
> the swap's coins answer again, refunds the maker payment. No sentence
> of R19 is changed.

> **Status note (2026-12-31, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-29 and 2026-12-30; plan `claim-care-by-chain-time`,
> step A2).** *A version-two swap's care of its own claim ends on a chain
> fact.* No sentence above is changed. Where R19, R33 or the notes after
> R19, R33 and R34 say otherwise for the points below, this note wins.
>
> 1. *The ends.* The maker's `TakerPaymentSpent` cares for its claim of
>    the taker payment, on the taker coin. The taker's `MakerPaymentSpent`
>    cares for its claim of the maker payment, on the maker coin. The end
>    of the notes of 2026-11-23 after R19 and R33 (3700 seconds past a
>    lock time, and past the entry of the state) goes. The care ends in
>    one of three ways:
>    - *Done*: the claim has the confirmations of the gate of those notes.
>      The state goes to `Completed`.
>    - *Lost*: a look at the claimed payment finds the counterparty's
>      refund of it with the swap's confirmations of the claimed coin, at
>      least one. A refund below that count ends nothing.
>    - *30 days* after the swap's last lock time (the later of the two
>      payment lock times), by the wall clock.
>
>    A read, a refund gate or a look that gives no answer ends nothing.
> 2. *The rounds.* The care follows the pacing of the legacy stage
>    (chapter 51 §51.6M, status note of 2026-12-30). The claim is read
>    every 15 seconds. Every 600 seconds the claimed payment is looked at,
>    and after a look that found nothing the claim's bytes are broadcast
>    again as they stand, on every family. A spend of the claimed payment
>    that the look finds and that carries the swap's secret is read from
>    then on as the claim. A claim that was mined and failed is built and
>    sent anew as the note of 2026-11-26 after R19 says, at most three
>    times per run and not stored; the broadcasts of the failed claim
>    stop. While a read answers "mined and failed", no look is made, so
>    the *Lost* end is not reached in that time; only a coin whose mined
>    transactions can fail gives that answer, and a UTXO coin never does.
>    A restart resumes at the claim the swap's event holds and reaches
>    the same ends.
> 3. *The counterparty can refund.* Each round asks the claimed coin's
>    refund gate about the counterparty's payment, with that payment's
>    lock time, through `can_refund_htlc_of_payment` (chapter 51, status
>    note of 2026-12-30). The answer "can refund now" is said once in an
>    info line. It ends nothing, and the pauses do not change.
> 4. *The maker after a lost claim.* `TakerPaymentSpent` gets a
>    transition to `MakerPaymentRefundRequired`; the note of 2026-11-23
>    after R19 no longer holds where it says that no refund follows the
>    claim and that the state has no such transition. The reason is
>    `TakerPaymentSpendNotConfirmedInTime`. Its text names the taker
>    coin, the taker's refund and the claim, and does not open with the
>    fixed phrase of that note. The refund state looks at the taker
>    payment first (R21).
> 5. *The taker after a lost claim.* `MakerPaymentSpent` goes to
>    `Aborted` with `MakerPaymentSpendNotConfirmedInTime`. The text says
>    that the maker refunded the maker payment before the claim was
>    confirmed, and that nothing of the taker is left to refund: the
>    maker's spend of the taker payment gave the secret. It does not open
>    with the fixed phrase. Nothing is sent after it, and R35 is
>    unchanged.
> 6. *The 30-day end.* Both roles go to `Aborted` with the discriminant
>    and the fixed phrase of the notes of 2026-11-23. The text names the
>    coin and the claim and says that the claim is not confirmed 30 days
>    after the swap's last lock time and that nothing more is sent.
>    Nothing is sent after it; R44 applies.
> 7. *The taker's look at the maker payment.* The version-two maker coin
>    gets two reads: the spend of the maker payment, and whether that
>    spend is the maker's refund. Their default answers that it cannot
>    tell, so a coin without them has no *Lost* end in the taker role.
>    - A UTXO-based coin has both. The spend is searched on the agreed
>      path of the search for the spend of the taker payment. The
>      branch of the payment's script that the spend takes tells the
>      maker's refund from the taker's claim, and a claim is taken only
>      when the maker's secret is read from it.
>    - An EVM coin keeps the default: version-two swaps with EVM coins
>      are not part of release 0.7.0 (maintainer's decision of
>      2026-12-30).
>    - A record whose `MakerPaymentSpent` event lacks `maker_payment`
>      (item 9 of the note of 2026-12-22 after R34) has no look: the
>      claim is broadcast again without one.
> 8. *`recover_funds_of_swap` at the 30-day end.* On a UTXO-based claimed
>    coin the call makes one bounded look at the claimed payment, on
>    agreeing hosts, and sends at most the recorded claim, once:
>    - the claim, or a spend with the swap's secret, is on chain or
>      waiting to be mined: nothing is sent;
>    - the counterparty's refund is found and not yet final: nothing is
>      sent;
>    - the counterparty's refund is final: the maker makes one attempt of
>      its refund step with the reason of item 4, and answers as that
>      step does; the taker has nothing left, and nothing is sent;
>    - a determined "nothing spent the payment": the recorded claim is
>      broadcast once, and the answer names it;
>    - a look that gives no answer, or a recorded claim that does not
>      parse: nothing is sent.
>
>    A taker swap that ended as item 5 says answers that nothing is left.
>    A second call sees the claim the first one sent by its look, as the
>    servers hold it waiting or mined, also after a restart; two calls in
>    a row send at most one claim. A broadcast that the servers refused
>    may be sent again by the next call. On an EVM claimed coin, and for
>    a record that ended at the earlier 3700-second end, the call keeps
>    the "not recoverable" answer. `my_swap_recovery_status` answers that
>    a swap at the 30-day end is recoverable when the coins file gives the
>    claimed coin the protocol type `UTXO`, whether the coin is enabled or
>    not. The type is read from the coins file; the call itself acts on
>    the enabled coin of that type. A taker swap that ended as item 5
>    says stays not recoverable.
> 9. *`recovered_later`.* Item 8 of the note of 2026-12-22 after R34 says
>    that a record that holds a claim never shows a refund. That no
>    longer holds for the maker, whose recovery may now send its claim
>    and later a refund. For a maker swap a confirmed claim is taken
>    first; claims that are not confirmed are left out, and the other
>    entries are taken as for a legacy swap. A taker swap is unchanged.
> 10. *Known limits.*
>     - The follow-up of item 7 of the note of 2026-12-22 after R34 reads
>       a claim only within its window, which ends 30 days after the
>       maker payment's lock time. A claim that the call of item 8
>       broadcasts comes after that window. It never gets `confirmed_at`,
>       and `recovered_later` does not show it, even when the chain has
>       confirmed it.
>
> No message between the two nodes changes, no event type or
> discriminant is added and the record's layout does not change. The
> reference was not checked for this note. Built in PR #794.

**R20.** *The propagation gate.* Before committing its own payment, the
maker MUST establish that the taker's funding transaction is actually on
the network. The gate MUST be: poll the taker coin for the transaction
by its hash for a thirty-second window at one-second resolution, and on
the first miss make exactly one best-effort re-broadcast of the
transaction the maker already holds. The default policy MUST then accept
mempool visibility alone. An operator-selectable stricter policy MUST
instead wait for `min(configured taker-coin confirmations, 1)`
confirmations with the maker payment locktime as its deadline and a
ten-second poll interval, consistent with chapter 15 R43. Under either
policy, failure MUST transition to `Aborted`. The default MUST remain
the visibility-only policy: on chains whose first confirmation routinely
exceeds the counterparty's receive budget, requiring a confirmation here
converts a healthy swap into a timeout.

> *Pointer (2026-12-26, KDF Spec Reader; passed the KDF Dirty Gate on
> 2026-12-26, measure 0.03; attestation in §52.16).*
> At the rows `v2.6.0-beta` and `v3.0.0-beta` the stricter policy of R20,
> and the non-default policy of R30, cannot be selected by an operator: no
> configuration key or RPC member reaches them, and every fresh start and
> resume uses the defaults. Item 6 of the status note of 2026-12-26 after
> R5 records this. R20 and R30 are not edited.

> **Status note (2026-12-30, Reloaded-original, clean side; maintainer's
> decision of 2026-12-30).** *The propagation gate is applied.* Both
> roles now apply the gate of this rule to the counterparty's
> transaction, through the coin of that transaction.
>
> 1. *The maker.* Under the default policy, `TakerFundingReceived`
>    applies the gate to the taker funding at R17 step 2, after the
>    validation and before the funding-spend preimage. When the funding
>    is not seen within the window, the state transitions to `Aborted`
>    with the discriminant that the stricter policy uses for its timeout,
>    and nothing of the maker's is sent. The stricter policy is not
>    changed. A re-entry that finds the maker payment saved (the status
>    note of 2026-12-30 after R44) broadcasts it without a second gate,
>    as the gate passed before the save.
> 2. *The taker.* `MakerPaymentAndFundingSpendPreimgReceived` applies the
>    gate to the maker payment at R29 step 3, after both validations and
>    before the branch of R30, under either policy. When the payment is
>    not seen within the window, the state transitions to
>    `TakerFundingRefundRequired` with the discriminant of a maker
>    payment not received (R36).
> 3. *Seen.* The transaction is seen when the backend returns it by its
>    identifier, or when the one re-broadcast is answered as a
>    transaction the backend already has. A failed read is a miss of
>    that second. The window is measured on the clock, so slow reads
>    never lengthen it.
> 4. *One backend.* The read asks one backend. Neither a refund step nor
>    a step that uses the secret rests on it (chapter 51 §51.6G R100): a
>    maker that is not shown the funding sends nothing, a taker that is
>    not shown the payment goes to its refund state, whose own reads
>    decide, and a taker that is shown the payment still waits for its
>    confirmations under the default policy of R30.
>
> The gate uses the coin's existing read by identifier and its broadcast
> of raw bytes, so it applies to every family; a version-two swap starts
> fresh only on standard UTXO coins. The events and the reason
> vocabularies of R22 and R36 are unchanged. The reference was not checked
> for this note. Test row T11 (its status note of 2026-12-30).

> *Pointer (2026-12-31, Reloaded-original, clean side).* To item 4 of the
> note above: under the non-default policy of R30, which no operator can
> select (item 6 of the status note of 2026-12-26 after R5), the funding
> spend would follow this read directly; R100 is not claimed for it.

**R21.** *Refund state.* `MakerPaymentRefundRequired` MUST branch on the
reason it carries:

- when the reason is that the taker reclaimed its funding by revealing
  its own secret, the maker MUST immediately broadcast the
  secret-reveal refund of its own payment using that recovered secret,
  with no timelock wait (chapter 15 R14);
- in every other case the maker MUST poll the coin until it reports the
  maker payment refundable — sleeping the duration the coin reports, and
  retrying after thirty seconds on a transient error — and then
  broadcast the timelock refund (chapter 15 R13). The duration itself is
  the coin layer's to bound; for UTXO coins
  [chapter 37](37-utxo-spv-and-block-header-validation.md) §37.6 records
  how it is derived from the median-time-past and a finding on its
  one-hour bound (added 2026-10-25; cleared by the KDF Dirty Gate the
  same day — see the `"BTC"`-family re-examination pass clearance item of
  chapter 37 §37.10).

On success it MUST transition to `MakerPaymentRefunded`, whose event
carries the payment identifier, the refund identifier and the reason,
and which is terminal. On failure of the refund broadcast it MUST
transition to `Aborted`. Implementations and consumers MUST NOT read the
maker's terminal `Aborted` event as "no maker funds were committed":
this path reaches it with the maker payment on chain and unrefunded.

> *Status note (2026-11-24, Reloaded-original; maintainer decisions of
> 2026-11-23).* The refundability poll follows the note of this date
> after R18. An undetermined answer is not "refundable": the poll is
> repeated after thirty seconds. The bound is counted from the maker
> payment locktime. At the bound the state ends in `Aborted` with the
> existing `InternalError` discriminant. A transient error that is not
> undetermined keeps its retry.

> *Status note (2026-11-26, Reloaded-original; maintainer decisions of
> 2026-11-23 and 2026-11-26).* `MakerPaymentRefundRequired` looks at the
> taker payment before it builds the refund, as chapter 51 R82 does for
> the legacy maker. Each attempt of the state reads the refund gate
> first; when the gate answers that the refund can be sent and the swap
> reached the claim of the taker payment, it searches the taker coin for
> the spend of the taker payment, from the taker-coin start block:
>
> 1. a spend that reveals the maker's own secret is the maker's claim:
>    the state goes to `TakerPaymentSpent` with that spend and never
>    refunds; this transition is added to the maker machine;
> 2. a spend without that secret (the taker's refund), or a search that
>    asked the nodes and found no spend, lets the refund go on;
> 3. a search that fails or is undetermined under chapter 51 §51.6G R100
>    builds no refund; the state reads again after thirty seconds. A
>    spend from which no secret can be extracted builds no refund either.
>
> The "no spend found" of item 2 rests on coin searches that answer
> "timed out" only after a read that was determined; a read that failed
> is an error and is never "timed out".
>
> A swap that did not reach the claim makes no search. The taker payment
> and whether the claim was reached are read from the swap's saved
> events, since the event of this state does not hold them. When the
> saved events hold neither the taker payment nor the maker payment's
> own event, the search cannot run, and the state waits as for an
> undetermined read. Every such wait follows the note of 2026-11-24
> above; at the bound the state ends in `Aborted` with the existing
> `InternalError` discriminant, whose text names the read, the coin and
> what is not refunded, says when the saved events lack what the read
> needs, and carries no error text of a node read. No state, event field
> or discriminant is added. No sentence of R21 is changed.

> *Status note (2026-11-27, Reloaded-original; maintainer decision of
> 2026-11-23).* The look of `MakerPaymentRefundRequired` tells the kind of
> a found spend of the taker payment by the structure of the spend, not
> by a failed extraction of a secret:
>
> 1. a spend that is the refund path of the taker payment (the taker's
>    own refund, which carries no secret) lets the refund go on; for a
>    UTXO coin the refund path is the input script that holds one
>    signature, the branch selector `OP_1` and the redeem script, and for
>    an EVM coin it is a call of one of the contract's taker payment
>    refund functions;
> 2. a claim whose secret matches the maker's own is the maker's claim,
>    as in item 1 of the note of 2026-11-26;
> 3. a claim whose secret cannot be extracted or does not match, or a
>    spend whose kind cannot be told, builds no refund; the look has no
>    determined answer and waits as for an undetermined read.
>
> A coin family that cannot tell the kind answers "undetermined" and
> builds no refund. The manual recovery of the maker's swap makes the same
> decision, since it runs the same attempt.

**R22.** *Maker event set, resume map, and reason vocabularies.* The
maker machine MUST use exactly the eleven event types below with exactly
these resume states.

| Event type                                          | Resumes at                                        |
|-----------------------------------------------------|---------------------------------------------------|
| `Initialized`                                       | `Initialized`                                     |
| `WaitingForTakerFunding`                            | `WaitingForTakerFunding`                          |
| `TakerFundingReceived`                              | `TakerFundingReceived`                            |
| `MakerPaymentSentFundingSpendGenerated`             | `MakerPaymentSentFundingSpendGenerated`           |
| `TakerPaymentReceived`                              | `TakerPaymentReceived`                            |
| `TakerPaymentReceivedAndPreimageValidationSkipped`  | `TakerPaymentReceivedAndPreimageValidationSkipped`|
| `TakerPaymentSpent`                                 | `TakerPaymentSpent`                               |
| `MakerPaymentRefundRequired`                        | `MakerPaymentRefundRequired`                      |
| `MakerPaymentRefunded`                              | (terminal, refuses resume)                        |
| `Aborted`                                           | (terminal, refuses resume)                        |
| `Completed`                                         | (terminal, refuses resume)                        |

The persisted abort-reason vocabulary MUST be exactly these eighteen
discriminants: failure to read the maker-coin block height; failure to
read the taker-coin block height; failure to estimate the maker-payment
fee; failure to estimate the taker-payment-spend fee; balance-check
failure; no taker negotiation received; taker aborted the negotiation;
invalid taker negotiation; start-time difference too large; invalid
taker funding locktime; invalid taker payment locktime; public-key parse
failure; no taker funding information received; taker funding parse
failure; taker funding validation failure; funding-spend generation
failure; maker-payment send failure; maker-payment refund failure.

The persisted refund-reason vocabulary carried by
`MakerPaymentRefundRequired` and `MakerPaymentRefunded` MUST be exactly
these thirteen discriminants: taker payment not received; taker payment
parse failure; taker payment not confirmed in time; taker
payment-spend preimage not received; taker payment-spend preimage
invalid; taker payment-spend not confirmed in time; taker preimage parse
failure; taker signature parse failure; taker payment-spend broadcast
failure; taker funding not spent in time; taker funding reclaimed by
timelock; taker funding reclaimed by secret (carrying the recovered
secret); error while searching for the funding spend.

Unlike the legacy record (chapter 51 R19, R32A), the version-two
persisted record MUST NOT carry `success_events` / `error_events`
arrays. There is no success/error partition of the version-two event
vocabulary; outcome is read from which terminal event the log ends with.

## 52.5 Bound Taker State Graph

**R23.** *State set.* The taker machine MUST have exactly sixteen
states: `STATE-INITIALIZE`, `Initialized`, `Negotiated`,
`TakerFundingSent`, `MakerPaymentAndFundingSpendPreimgReceived`,
`MakerPaymentConfirmed`, `TakerPaymentSent`,
`TakerPaymentSentAndPreimageSendingSkipped`, `TakerPaymentSpent`,
`MakerPaymentSpent`, `TakerFundingRefundRequired`,
`TakerPaymentRefundRequired`, `TakerFundingRefunded`,
`TakerPaymentRefunded`, `Aborted`, and `Completed`. The last four are
terminal.

**R24.** *Derived time values.*

| Derived value                        | Definition                     |
|--------------------------------------|--------------------------------|
| taker funding locktime               | start time + 3 × lock duration |
| taker payment locktime               | start time + 1 × lock duration |
| maker-payment confirmation deadline  | start time + ⅓ × lock duration |
| maker-payment-spend confirmation deadline | taker payment locktime    |

The taker's payment locktime is the shortest of the three swap
locktimes and its funding locktime the longest; the maker's payment
locktime sits between them (R11, R15).

**R25.** *Negotiate — receive first.* Unlike the maker, `Initialized`
MUST *first* wait for the maker's negotiation message within the
negotiation budget (R51), and only then reply. It MUST apply, in this
order:

| # | Check                                                                            | On failure                |
|---|-----------------------------------------------------------------------------------|---------------------------|
| 1 | A maker negotiation arrived within the receive budget.                            | refuse (R39), `Aborted`   |
| 2 | The start-time difference is at most 60 seconds.                                  | refuse, `Aborted`         |
| 3 | The maker's secret hash is exactly 20 or exactly 32 bytes long.                   | refuse, `Aborted`         |
| 4 | The maker's declared payment locktime equals the maker's declared start time plus two lock durations, exactly. | refuse, `Aborted` |
| 5 | The maker coin accepts the maker's declared maker-coin public key.                | refuse, `Aborted`         |
| 6 | The taker coin accepts the maker's declared taker-coin public key.                | refuse, `Aborted`         |
| 7 | The taker coin accepts the maker's declared taker-coin receiving address.         | refuse, `Aborted`         |

Check 3 is the only length check anywhere in the version-two negotiation
and MUST be preserved; R71 extends the symmetric obligation to the
maker.

> **Status note (2027-01-02, Reloaded-original, clean side; maintainer's
> decisions of 2027-01-02).** *The maker's address.* Check 7 above and
> R72 were not held in this project: the taker did not check the
> maker's taker-coin address, and it built the maker's output of its
> payment-spend preimage (chapter 16 R14, the rows `WithBurn` and
> `NoFee`) with its own address. The maker's check of that preimage
> refused it, and the swap ended in refunds. This note states the rule
> as this project now runs it. No existing sentence is changed.
>
> 1. *Check 7.* When the maker's negotiation arrives, after checks 5 and
>    6 and before the taker replies (R26), the taker coin maps the
>    maker's taker-coin address. A standard UTXO coin parses it in the
>    coin's address formats and takes only a base58 P2PKH address with
>    the coin's prefixes and checksum, a P2WPKH address under the coin's
>    Bech32 prefix, or a cash-address P2PKH address under the coin's
>    cash-address prefix. An EVM coin does not read the text and takes
>    the address of the maker's taker-coin public key. A value the coin
>    refuses ends the swap in `Aborted` with `NegotiationFailed` and a
>    fixed text, before anything is sent, and, as for the other checks,
>    with no refusal on the wire (property 1 of the introduction).
> 2. *The preimage (R31).* The taker pays the maker at that address,
>    mapped again from the `Negotiated` event in the same way. A value
>    the coin refuses, which only a record from before this rule can
>    carry, ends in `TakerPaymentRefundRequired` with
>    `FailedToParseAddress` and the same fixed text.
> 3. *The maker* builds and checks its payout with its own address, the
>    one it sent; it is unchanged. With `Standard` the maker appends its
>    payout itself (chapter 16 R14), so that variant was not affected.
>
> The reference was not checked for this note. Tests: the UTXO and EVM
> tests of the maker's payout address and the swap tests of the same
> name.

**R26.** *Reply then await acknowledgement.* After its checks pass the
taker MUST assemble its own negotiation payload — its start time, its
funding locktime, its payment locktime, its own secret hash, its two
per-coin public keys and its optional per-coin swap-contract addresses —
begin repeatedly broadcasting it (R52), and wait for the maker's
acknowledgement within the negotiation budget. It MUST then apply two
further checks:

| #  | Check                                             | On failure          |
|----|---------------------------------------------------|---------------------|
| 8  | An acknowledgement arrived within the budget.     | `Aborted`           |
| 9  | The acknowledgement's boolean value is positive.  | `Aborted`           |

Check 9 is the taker's handling of the maker's refusal signal and MUST
be present; the optional reason accompanying a negative value MUST be
preserved into the persisted abort reason, and MUST tolerate being
absent (chapter 33 R9). Neither check 8 nor check 9 causes the taker to
transmit its own refusal: by that point the taker has already replied
and the maker has already stopped listening for that slot. On success it
MUST cancel the negotiation repeat and transition to `Negotiated`, whose
event carries the maker's payment locktime, the maker's secret hash, the
maker's taker-coin receiving address, the maker's two per-coin public
keys and its optional swap-contract addresses.

**R27.** *Send funding.* `Negotiated` MUST construct and broadcast the
taker funding transaction, whose value is the trading amount plus the
premium plus the dex-fee total spend amount (fee plus any burn; zero
for `NoFee`) (chapter 15 R16, chapter 16 R12A/R12B). Failure
MUST transition to `Aborted`; this is the last taker failure that
terminates with nothing committed. On success it MUST transition to
`TakerFundingSent`, whose event carries the funding identifier.

Unlike the legacy taker (chapter 51 R27), the version-two taker MUST NOT
broadcast a separate dex-fee transaction, and there is therefore no
version-two counterpart of the legacy fee-send deadline or of the legacy
empty-transaction-identifier convention for a no-fee trade.

**R28.** *Await the maker payment.* `TakerFundingSent` MUST begin
repeatedly broadcasting the taker's funding-information message (R52)
and wait for the maker's payment message within the negotiation budget.
A receive timeout, or maker-payment bytes, funding-spend preimage bytes
or signature bytes that do not parse, MUST each transition to
`TakerFundingRefundRequired` with the corresponding reason of R36 — the
taker's funding is already on chain, so there is no abort path here. On
success it MUST cancel the repeat and transition to
`MakerPaymentAndFundingSpendPreimgReceived`.

**R29.** *Validate, gate, and convert funding into payment.*
`MakerPaymentAndFundingSpendPreimgReceived` MUST, in order:

1. validate the maker payment semantically against the negotiated maker
   payment locktime, both secret hashes, the maker volume and the
   maker's maker-coin public key;
2. validate the maker's funding-spend preimage and signature against the
   spend the taker expects (chapter 15 R22);
3. apply the propagation gate of R20 to the *maker payment*, with the
   same thirty-second window, one-second poll and one-shot re-broadcast;
4. branch on the confirmation policy of R30.

Failures at steps 1, 2 and 3 MUST each transition to
`TakerFundingRefundRequired`.

> *Pointer (2026-12-30, Reloaded-original, clean side).* Step 3 is
> applied as item 2 of the status note of 2026-12-30 after R20 states.

**R30.** *The taker's confirmation policy is the opposite of the
maker's.* The taker MUST by default require the maker payment to reach
the order's configured maker-coin confirmation and notarisation settings
*before* it broadcasts the funding spend, with the ⅓ deadline of R24 as
its cut-off and a ten-second poll interval; on timeout it MUST
transition to `TakerFundingRefundRequired`, and on success to
`MakerPaymentConfirmed`. Under the non-default policy it MUST instead
proceed directly from visibility to the funding spend, and MUST then
perform the confirmation wait afterwards in `TakerPaymentSent` (R31).
Exactly one of the two waits MUST happen: an implementation that
performs both, or neither, is non-conformant. The asymmetry with the
maker's default (R20) is deliberate and MUST be preserved — the maker
risks only a delayed refund by proceeding on visibility, whereas the
taker would be irreversibly converting its funding against a payment
that may still be replaced.

> *Status note (2026-11-24, Reloaded-original; maintainer decisions of
> 2026-11-23).* The taker's wait for the maker payment's confirmations
> follows the note of this date after R18. An undetermined read is
> repeated at the ten-second poll interval and does not lead to
> `TakerFundingRefundRequired`. The funding is the output at stake, so
> the bound is counted from the taker funding locktime. At the bound the
> state ends in `Aborted` with the existing discriminant of a maker
> payment not confirmed in time; R44 applies, the funding is on chain.
> The time limit of a read that follows an undetermined one is set as
> the note of this date after R19 says, and the ⅓ deadline is judged by
> the state. A confirmation that is read after an undetermined read and
> after the ⅓ deadline counts as not read in time. A determined failure
> keeps R30's transition.

> *Status note (2026-12-26, Reloaded-original; maintainer's decision of
> 2026-12-26).* The abort at the bound of the read of the maker
> payment's confirmation (the note of 2026-11-24 above) is recovered by
> `recover_funds_of_swap`: one attempt of the refund of the taker
> funding ([chapter 51](51-legacy-v1-swap-state-machine.md), the second
> status note of 2026-12-26 after the note of 2026-11-26 on the
> recovery). Its text no longer names a node on a second host or
> `swap_evidence_node`: it says that the call, run once the servers of
> the swap's coins answer again, refunds the taker funding. No sentence
> of R30 is changed.

**R31.** *Send the taker payment.* Both `MakerPaymentConfirmed` and the
direct branch of R29 MUST co-sign and broadcast the funding spend that
converts the funding output into the taker payment (chapter 15 R23).
Failure MUST transition to `TakerFundingRefundRequired`. On success the
machine MUST transition to `TakerPaymentSent`, or to
`TakerPaymentSentAndPreimageSendingSkipped` when the taker coin declares
the preimage exchange unnecessary (chapter 15 R25).

`TakerPaymentSent` MUST then, in order: perform the deferred
confirmation wait of R30 if and only if it was not performed earlier;
generate the taker payment-spend preimage and signature; begin
repeatedly broadcasting the preimage message and keep that repeat
running for the whole life of the state (R52); and poll the taker coin
for a spend of the taker payment, from the taker-coin start block, at a
ten-second interval, until the taker payment locktime. A failed
confirmation wait, a failed preimage generation, or a spend that is not
observed before the locktime MUST each transition to
`TakerPaymentRefundRequired` with the corresponding reason.
`TakerPaymentSentAndPreimageSendingSkipped` MUST behave identically
except that it neither generates nor broadcasts a preimage. On success
both transition to `TakerPaymentSpent`.

> *Status note (2026-11-24, Reloaded-original; maintainer decisions of
> 2026-11-23).* In both states the search for the spend of the taker
> payment follows the note of this date after R18. An undetermined
> search is not "a spend that is not observed": it is repeated at the
> ten-second interval, also after the taker payment locktime, and does
> not lead to `TakerPaymentRefundRequired`. The bound is counted from
> the taker payment locktime. At the bound the state ends in `Aborted`
> with the existing discriminant of a maker that did not spend in time;
> R44 applies, the taker payment is on chain. A search that follows an
> undetermined one is given a time limit that has not passed, so that it
> asks the nodes before it can end as timed out. A spend that is found
> keeps R31's transition at any time. A search that asked the nodes,
> found no spend and timed out after the locktime keeps R31's transition
> to `TakerPaymentRefundRequired`.

> **Status note (2026-12-26, KDF Spec Reader; passed the KDF Dirty Gate
> on 2026-12-26, measure 0.03; attestation in §52.16).** *A chain read
> that gives no answer, at the reference rows.*
> For comparison with the notes of 2026-11-23, 2026-11-24 and 2026-11-27
> after R18 and the note of 2026-11-24 above, which bind this project and
> stay as they are. The rows `v2.6.0-beta` and `v3.0.0-beta` behave alike;
> no sentence is changed.
>
> 1. *The taker after its payment.* In `TakerPaymentSent` and
>    `TakerPaymentSentAndPreimageSendingSkipped` the coin's search for the
>    spend of the taker payment takes a failed node read as "nothing found
>    yet": it polls again every ten seconds until the taker payment
>    locktime. After that time the search ends as timed out, whether the
>    last reads failed or answered "not spent". The state then goes to
>    `TakerPaymentRefundRequired` with `MakerDidNotSpendInTime`. That state
>    waits until the coin reports the payment refundable (retrying a
>    failed read every thirty seconds, without a bound) and broadcasts the
>    timelock refund; it does not search for a spend again. There is no
>    abort and no retry of the search beyond the locktime. The UTXO and
>    EVM families behave alike here.
> 2. *The maker after its payment.* In
>    `MakerPaymentSentFundingSpendGenerated` the search for the spend of
>    the taker funding differs by family. For a UTXO taker coin a failed
>    node request is retried every thirty seconds; any other search error
>    goes at once to `MakerPaymentRefundRequired` with
>    `ErrorOnTakerFundingSpendSearch`. For an EVM taker coin every failed
>    read, a failed node request included, goes at once to
>    `MakerPaymentRefundRequired` with `ErrorOnTakerFundingSpendSearch`.
>    In both families the ⅔ deadline is checked before each search; once
>    it has passed, the state goes to `MakerPaymentRefundRequired` with
>    `TakerFundingNotSpentInTime`, whatever the reads answered.
>    `MakerPaymentRefundRequired` then waits for refundability (retrying a
>    failed read every thirty seconds, without a bound) and broadcasts the
>    timelock refund of the maker payment without looking at the taker
>    payment.
> 3. *In short.* At both rows a chain that cannot be read leads each role
>    to its refund state, at the latest at its deadline; never to
>    `Aborted`, and never to a search that continues past the deadline.
>    This project's notes cited above diverge on purpose: an undetermined
>    read builds no refund and is waited on up to the bound of chapter 51
>    §51.6G R100 item 9.

> *Status note (2026-12-26, Reloaded-original; maintainer's decision of
> 2026-12-26).* The abort at the bound of the search for the spend of
> the taker payment (the note of 2026-11-24 above) is recovered by
> `recover_funds_of_swap`: one attempt of the refund of the taker
> payment, after the look for the maker's spend of it
> ([chapter 51](51-legacy-v1-swap-state-machine.md), the second status
> note of 2026-12-26 after the note of 2026-11-26 on the recovery). Its
> text no longer names a node on a second host or `swap_evidence_node`:
> it says that the call, run once the servers of the swap's coins answer
> again, looks for the maker's claim of the taker payment and otherwise
> refunds it. The refund step's own text is unchanged. No sentence of
> R31 is changed.

**R32.** *Claim the maker payment.* `TakerPaymentSpent` MUST extract the
maker's secret from the observed spend of the taker payment
(chapter 15 R30) and then broadcast the spend of the maker payment using
that secret (chapter 15 R15). Either failure MUST transition to
`Aborted`. On success it MUST transition to `MakerPaymentSpent`.

Both of these abort paths are reached with the taker's payment already
spent by the maker, i.e. with the taker having paid and not yet been
paid. R44 binds the consequence.

> *Status note (2026-11-23, Reloaded-original; maintainer decision of
> 2026-11-23).* For every coin family, the value read from the spend of
> the taker payment is the maker's secret only when its hash equals the
> maker's secret hash: `sha256` of the value for a 32-byte hash,
> `ripemd160(sha256)` of it for a 20-byte hash (chapter 51 R71). A value
> that does not match is refused with a typed error, and the state goes
> to `Aborted` with the secret-extraction reason as R32 says.

**R33.** *Complete.* `MakerPaymentSpent` MUST, when the post-spend
confirmation gate is enabled (the default), wait for the maker-payment
spend to reach the order's configured maker-coin confirmation and
notarisation settings, with the taker payment locktime as its cut-off
and a ten-second poll interval. Failure MUST transition to
`TakerPaymentRefundRequired`; success MUST transition to `Completed`.

> *Status note (2026-11-23, Reloaded-original; maintainer decision of
> 2026-11-23).* No refund follows the taker's own claim. In
> `MakerPaymentSpent` the spend of the maker payment is broadcast, and the
> state has no transition to `TakerPaymentRefundRequired`; of R35's list
> for that state, `MakerPaymentSpent` no longer applies. A failed or
> timed-out read of the confirmation is repeated at the ten-second poll
> interval. The state ends in `Completed` when the confirmation is read.
> It ends in `Aborted` when the read still fails at the later of two
> moments (chapter 51 §51.6G R100 item 9 with its notes): the taker
> payment locktime plus 3700 seconds, and 3700 seconds after the state
> was entered in its current run. That moment of entry is not stored, so
> a resumed swap starts a new wait of 3700 seconds. The abort carries
> the existing discriminant of a maker-payment spend that was not
> confirmed in time (`MakerPaymentSpendNotConfirmedInTime`), and its
> text opens with the fixed phrase of the note after R19, followed by
> the coin and the hash of the claim transaction; it carries no error
> text of a node read, and the log follows the same rule as that note
> states. R44 applies: this `Aborted` is reached with the claim on the
> network.

> *Status note (2026-11-26, Reloaded-original; maintainer decisions of
> 2026-11-23 and 2026-11-26).* In `MakerPaymentSpent` a claim of the
> maker payment that was mined but failed is sent again, as the note of
> this date after R19 states for the maker: the same spend, with the
> maker's secret read from the spend of the taker payment that the
> swap's saved events hold and used only when its hash matches (the note
> after R32). A claim that is not confirmed yet is only read again.
> Neither leads to a refund, and the bound of the note above is
> unchanged. No sentence of R33 is changed.

> *Pointer (2026-12-31, Reloaded-original, clean side; plan
> `claim-care-by-chain-time`, step A2).* The care of the taker's own claim
> in `MakerPaymentSpent` ends on a chain fact, as the status note of this
> date after R19 states for both roles. No sentence of R33 is changed.

**R34.** *Two independent refund states.*
`TakerFundingRefundRequired` MUST immediately broadcast the
secret-reveal refund of the funding output, revealing the taker's *own*
secret, with no timelock wait (chapter 15 R19), and transition to
`TakerFundingRefunded`. `TakerPaymentRefundRequired` MUST poll the coin
until the taker payment is refundable against the taker payment
locktime — sleeping the duration the coin reports, retrying after thirty
seconds on a transient error — and then broadcast the timelock refund
(chapter 15 R24), transitioning to `TakerPaymentRefunded`. Failure of
either broadcast MUST transition to `Aborted`.

The two refund states MUST remain distinct and MUST NOT be merged: they
refund different outputs by different script branches, one immediately
and one only after a timelock. The immediate path is what makes the
taker's exposure bounded when the maker walks away after funding, which
is the whole purpose of the two-stage taker flow.

> *Status note (2026-11-24, Reloaded-original; maintainer decisions of
> 2026-11-23).* In `TakerPaymentRefundRequired` the refundability poll
> follows the notes of this date after R18 and R21, with the bound
> counted from the taker payment locktime. At the bound the state ends
> in `Aborted` with the existing discriminant of a taker-payment refund
> failure.

> *Status note (2026-11-26, Reloaded-original; maintainer decisions of
> 2026-11-23 and 2026-11-26).* Both refund states read the chain before
> they broadcast, as chapter 51 R31a and §51.6G R100 bind.
>
> 1. *`TakerPaymentRefundRequired`.* Each attempt reads the refund gate
>    first; when it answers that the refund can be sent, the state
>    searches the taker coin for the maker's spend of the taker payment,
>    from the taker-coin start block. A spend whose secret matches the
>    maker's secret hash (chapter 51 R71) goes to `TakerPaymentSpent`,
>    the claim of the maker payment, and never refunds; this transition
>    is added. A search that asked the nodes and found no spend is a
>    determined "not spent", and the refund is built. A search that
>    fails or is undetermined, and a spend whose secret does not match,
>    build no refund; the state reads again after thirty seconds. The
>    "not spent" rests on coin searches that answer "timed out" only
>    after a read that was determined; a read that failed is an error
>    and is never "timed out".
> 2. *`TakerFundingRefundRequired`.* Each attempt first searches for
>    the spend of the funding. Only a determined "not spent" lets the
>    refund be built. Before the taker funding locktime the refund is
>    the one that reveals the taker's own secret, as R34 states; from
>    that locktime on it is the timelock refund of the funding, built
>    after the refund gate answers that it can be sent. A refund of the
>    funding found on chain ends in `TakerFundingRefunded` with it. A
>    funding found spent into the taker payment goes to
>    `TakerPaymentRefundRequired` with that payment, which then follows
>    item 1; this transition is added, and of R35's list
>    `TakerFundingRefundRequired` is a further state from which
>    `TakerPaymentRefundRequired` is reachable. A search or gate that
>    fails or is undetermined builds no refund; the state reads again
>    after thirty seconds.
> 3. *Inputs from the saved events.* The maker payment and both start
>    blocks that item 1 needs are read from the latest of the swap's
>    saved events that holds them, since the event of
>    `TakerPaymentRefundRequired` does not. When no saved event holds
>    them, the search cannot run, and the state waits as for an
>    undetermined read.
> 4. *Bound.* Every wait of items 1 to 3 follows the note of 2026-11-24
>    after R18. The bound is counted from the taker payment locktime in
>    item 1 and from the taker funding locktime in item 2. At the bound
>    the state ends in `Aborted` with the existing discriminant of its
>    refund failure (`TakerPaymentRefundFailed` or
>    `TakerFundingRefundFailed`), whose text names the read, the coin
>    and what is not refunded, says when the saved events lack what the
>    read needs, and carries no error text of a node read. A refund gate
>    that fails with a plain error, not an undetermined read, is read
>    again without a bound, which is safe because nothing is built. The
>    bound starts at the first unanswered read at or after the locktime,
>    which is the later, and so the safe, side.
>
> No state, event field or discriminant is added. No sentence of R34 or
> R35 is changed.

> *Status note (2026-12-22, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-19 and 2026-12-22). A refund sent on one host's
> answer.* The exception that chapter 51 §51.6G makes for a legacy swap
> (its status note of 2026-12-19) holds for the refunds of the node's own
> payment in a swap of version two, with the changes below. In that note,
> the sentence of item 1 that a swap of version two is unchanged and the
> known limit of item 11 that it is not covered no longer hold. Its items
> 2 to 4, 7 and 9 hold as written.
>
> 1. *Where.*
>    - `recover_funds_of_swap` for a swap of version two;
>    - the three refund steps of the run: the taker's refund of its
>      funding, the taker's refund of the taker payment (R34) and the
>      maker's refund of the maker payment (R21).
>
>    A step makes one more attempt only when its wait reaches the bound of
>    the note of 2026-11-24 after R18, and only when the reads of its last
>    attempt were undetermined because too few hosts answered. A spend
>    whose secret does not match, and saved events that lack the inputs of
>    a read, end the step as before.
> 2. *Families.* UTXO-based coins, and EVM coins with their tokens: the
>    families that run swaps of version two.
> 3. *Which reads.*
>    - The search for the spend of the funding and the taker's search for
>      the maker's spend of the taker payment may take a single answer
>      that the payment is not spent.
>    - On an EVM coin that answer counts only when the host shows the
>      payment in the swap contract as sent or approved. A host that shows
>      it unknown, spent or refunded answers otherwise than "not spent".
>    - The maker's look at the taker payment keeps two agreeing hosts
>      (item 3 of that note).
> 4. *The refund that reveals the secret.* The taker's refund of its
>    funding before the funding lock time reveals the taker's own secret.
>    It is never sent on one host's answer. The attempt decides its branch
>    from the clock before its first read. The attempt of that branch keeps
>    two agreeing hosts for every read, also in `recover_funds_of_swap`.
>    Only the timelock refund of the funding may take a single answer.
> 5. *The run.*
>    - When the one more attempt sends a refund that a server accepts, the
>      step ends in `Aborted` with its existing discriminant:
>      `TakerFundingRefundFailed`, `TakerPaymentRefundFailed`, or the
>      maker's internal error. The text says that the refund was sent on
>      one host's answer and waits for its confirmation by agreed reads,
>      and it names the transaction.
>    - The record gets an entry of origin `swap`, `accepted`, with the
>      transaction and `sent_on_one_host`.
>    - When the send fails and its error kept a transaction, the entry is
>      `unknown`, with that transaction and `sent_on_one_host`. Without a
>      kept transaction nothing is written.
>    - The node logs one warning per such step.
>    - A refund send of the run whose reads all agreed writes no entry, as
>      before.
>    - No event type, discriminant, message or field sent to the
>      counterparty is added.
> 6. *A failed refund send keeps its transaction.* The entry of an attempt
>    of `recover_funds_of_swap` whose refund send failed holds the
>    transaction that the error kept, also when every read agreed. The
>    known limit of the as-built note of 2026-12-07 at the end of chapter
>    51 §51.6H, that such an entry is `unknown` without a transaction, no
>    longer holds.
> 7. *The follow-up.* The task of item 10 of that note looks at these
>    entries too.
>    - It finds them at start-up from the finished swaps of version two
>      that failed.
>    - Its window counts from the lock time of the refunded payment: the
>      taker payment at one lock duration after the start, the maker
>      payment at two, the funding at three.
>    - An entry gets `confirmed_at` only from an agreed read of the
>      refund's own confirmation, at one confirmation on every coin.
>    - While that read does not confirm it, the task broadcasts the
>      recorded bytes again on a UTXO-based coin and reads the kept
>      transaction on an EVM coin.
>    - A refund that was mined and failed gets the warning of item 10.
>    - The task also reads the claims of item 8 that are not confirmed,
>      whatever their broadcast. A claim gets `confirmed_at` only from an
>      agreed read of its own confirmation. A claim that was mined and
>      failed gets one warning and is left alone until the node stops.
>      Any other answer, also one host's answer alone, writes nothing.
>      Nothing is broadcast again, built or signed for a claim.
>    - The window of a claim counts from the lock time of the maker
>      payment. Each check waits for its own coin: a refund for the own
>      coin, a claim for the counterparty's coin.
>    - A recovery that sends such a claim hands its swap to the task.
> 8. *`recovered_later`.* The member of chapter 51 §51.6M (the status note
>    of 2026-12-18 at its end, item 7) is given for a swap of version two
>    as well, in `my_swap_status`, `my_recent_swaps` and
>    `my_swap_recovery_status`.
>    - A swap of version two counts as failed when it is finished and its
>      last event is not `Completed`.
>    - A claim of the counterparty's payment counts only once it has
>      `confirmed_at` (item 7): only then did the chain show that it took
>      that payment. On a UTXO-based coin the claim spends the payment's
>      output. On an EVM coin a claim mined with success released the
>      payment to the taker (chapter 17 §17.2.1).
>    - A claim is sent only after the counterparty spent the node's own
>      payment. A record that holds a claim with a transaction therefore
>      shows only a confirmed claim, and never a refund.
>    - Without such a claim the entries are taken as for a legacy swap:
>      the newest one with `confirmed_at`, otherwise the newest accepted
>      or found one. An entry with `sent_on_one_host` is taken only once
>      it has `confirmed_at`.
>    - `active_swaps` does not hold the member.
> 9. *Unchanged.* The answer of `recover_funds_of_swap`; the preview and
>    `use_recorded_tx`, which stay refused for a swap of version two; every
>    decision taken on agreeing hosts.
> 10. *Known limits.*
>     - After such a step the swap ends right after its refund event and
>       can be recovered again. A new call of `recover_funds_of_swap` reads
>       the payment again and, while the refund is not mined, can sign a
>       second refund. The chain takes one of the two. On an EVM chain the
>       other can be mined, fail and cost its fee.
>     - The task runs in the native build only. A browser build has no
>       stored swap of version two that the task can read, so it never
>       shows a claim of version two in `recovered_later`.
>     - On a UTXO-based coin a claim that the counterparty's refund
>       spent first never confirms and is never "mined and failed". It
>       gets no warning and is read in every round until its window ends.
>     - On a UTXO-based coin the task cannot tell a refund that waits in
>       the mempool from one that no host knows. It broadcasts the
>       recorded bytes again in every round until the refund is confirmed.
>     - A maker whose look stays undetermined sends no refund this way.
>     - The task makes no claim.

> *Status note (2026-12-23, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-22 and 2026-12-23). One host's "not yet" of the
> refund gate.* The status note of 2026-12-23 after T83 in chapter 51
> holds for the three refund steps of item 1 above: in the one more
> attempt, a single "not yet" of the refund gate is a wait with doubling
> pauses of up to one hour, which ends 30 days after the lock time of the
> refunded payment. `recover_funds_of_swap` does not wait. No sentence
> above is changed.

> **Status note (2026-12-26, KDF Spec Reader; passed the KDF Dirty Gate
> on 2026-12-26, measure 0.03; attestation in §52.16).**
> *`recover_funds_of_swap` at the reference rows.* At the rows
> `v2.6.0-beta` and `v3.0.0-beta` of [chapter 02](02-baseline-state.md)
> §2.15A, `recover_funds_of_swap` is a legacy method only.
>
> 1. *Not on the mmrpc 2.0 surface.* The mmrpc 2.0 dispatcher has no
>    route for it. An authenticated mmrpc 2.0 request with that method
>    answers the standard error envelope with `error_type` `NoSuchMethod`
>    and HTTP status 400, whatever `params` holds, as chapter 13 R15 to
>    R17 state for `cancel_swap`. There are no versioned request members,
>    no versioned success body and no versioned error table.
> 2. *No version-two swaps in the legacy method.* The legacy method reads
>    only the legacy saved-swap store. The uuid of a version-two swap
>    therefore answers the not-found error of an unknown uuid
>    ([chapter 51](51-legacy-v1-swap-state-machine.md) R112), for every
>    ending of a version-two swap alike: `Completed`, a refund-terminal
>    event, `Aborted` before or after a refund-required event, and a swap
>    that is not finished.
> 3. *Consequence.* The reference has no manual recovery of a version-two
>    swap; its machines make their refunds themselves, also after a
>    restart (R8). The status note of 2026-11-26 in chapter 51 §51.6D,
>    which accepts version-two swaps in the legacy method, and the notes
>    of 2026-12-22 and 2026-12-23 above that name the method are
>    Reloaded-original. A client written against the reference does not
>    call the method for a version-two swap, and no answer shape of this
>    project's extension has a reference counterpart.
>
> No sentence above is changed.

**R35.** *No refund state is reachable from a state whose funds are not
yet committed.* `TakerFundingRefundRequired` MUST be reachable only from
`TakerFundingSent`, `MakerPaymentAndFundingSpendPreimgReceived` and
`MakerPaymentConfirmed`. `TakerPaymentRefundRequired` MUST be reachable
only from `TakerPaymentSent`,
`TakerPaymentSentAndPreimageSendingSkipped`, `MakerPaymentConfirmed` and
`MakerPaymentSpent`. Every earlier failure MUST go to `Aborted`.

**R36.** *Taker event set, resume map, and reason vocabularies.* The
taker machine MUST use exactly the fifteen event types below with
exactly these resume states.

| Event type                                    | Resumes at                                    |
|-----------------------------------------------|-----------------------------------------------|
| `Initialized`                                 | `Initialized`                                 |
| `Negotiated`                                  | `Negotiated`                                  |
| `TakerFundingSent`                            | `TakerFundingSent`                            |
| `MakerPaymentAndFundingSpendPreimgReceived`   | `MakerPaymentAndFundingSpendPreimgReceived`   |
| `MakerPaymentConfirmed`                       | `MakerPaymentConfirmed`                       |
| `TakerPaymentSent`                            | `TakerPaymentSent`                            |
| `TakerPaymentSentAndPreimageSendingSkipped`   | `TakerPaymentSentAndPreimageSendingSkipped`   |
| `TakerPaymentSpent`                           | `TakerPaymentSpent`                           |
| `MakerPaymentSpent`                           | `MakerPaymentSpent`                           |
| `TakerFundingRefundRequired`                  | `TakerFundingRefundRequired`                  |
| `TakerPaymentRefundRequired`                  | `TakerPaymentRefundRequired`                  |
| `TakerFundingRefunded`                        | (terminal, refuses resume)                    |
| `TakerPaymentRefunded`                        | (terminal, refuses resume)                    |
| `Aborted`                                     | (terminal, refuses resume)                    |
| `Completed`                                   | (terminal, refuses resume)                    |

The persisted abort-reason vocabulary MUST be exactly these eighteen
discriminants: failure to read the maker-coin block height; failure to
read the taker-coin block height; failure to estimate the taker-payment
fee; failure to estimate the maker-payment-spend fee; balance-check
failure; no maker negotiation received; start-time difference too large;
public-key parse failure; address parse failure; invalid maker locktime;
unexpected secret-hash length; no maker acknowledgement received; maker
declined to negotiate; taker-funding send failure; secret extraction
failure; maker-payment spend failure; taker-funding refund failure;
taker-payment refund failure.

The persisted funding-refund-reason vocabulary MUST be exactly these
eight discriminants: maker payment not received; funding-spend preimage
parse failure; funding-spend signature parse failure; taker-payment send
failure; maker-payment validation failure; funding-spend preimage
validation failure; maker-payment parse failure; maker payment not
confirmed in time. The persisted payment-refund-reason vocabulary MUST
be exactly these four: maker payment not confirmed in time;
maker-payment spend not confirmed in time; spend-preimage generation
failure; maker did not spend in time.

## 52.6 Bound Refusal, Abort and Timeout Contract

This section is normative for the behaviour that motivated the chapter.
Chapter 33 already binds the two refusal *encodings*; what it does not
bind, and what deployed peers therefore do not receive, is the
obligation to send them.

**R37.** *Two refusal signals exist and both are bidirectionally
meaningful.* The version-two protocol carries a refusal in each
direction: the taker's negotiation message can select an abort action
carrying a reason, and the maker's acknowledgement can carry a negative
value with an optional reason. Each role MUST be able to both transmit
and receive its own refusal, and to receive the counterparty's. This is
a structural improvement over the legacy protocol, whose single refusal
signal is maker-directional only (chapter 51 R33), and the version-two
implementation MUST realise it rather than leaving the sending half
unimplemented on both sides.

**R38.** *The maker's seven refusal conditions.* The maker MUST transmit
the negative acknowledgement, exactly once, immediately before
transitioning to `Aborted`, in each of the following seven conditions
and in no others:

| # | Condition                                                                                   |
|---|----------------------------------------------------------------------------------------------|
| 1 | The taker's negotiation did not arrive within the receive budget.                            |
| 2 | The taker's negotiation carried neither the data branch nor the abort branch.                |
| 3 | The two sides' declared start times differ by more than 60 seconds.                          |
| 4 | The taker's declared funding locktime is not exactly its start time plus three lock durations.|
| 5 | The taker's declared payment locktime is not exactly its start time plus one lock duration.  |
| 6 | The taker coin rejects the taker's declared taker-coin public key.                           |
| 7 | The maker coin rejects the taker's declared maker-coin public key.                           |

**R39.** *The taker's seven refusal conditions.* The taker MUST transmit
the abort action, exactly once, immediately before transitioning to
`Aborted`, in each of the following seven conditions and in no others:

| # | Condition                                                                          |
|---|-------------------------------------------------------------------------------------|
| 1 | The maker's negotiation did not arrive within the receive budget.                   |
| 2 | The two sides' declared start times differ by more than 60 seconds.                 |
| 3 | The maker's secret hash is neither 20 nor 32 bytes long.                            |
| 4 | The maker's declared payment locktime is not exactly its start time plus two lock durations. |
| 5 | The maker coin rejects the maker's declared maker-coin public key.                  |
| 6 | The taker coin rejects the maker's declared taker-coin public key.                  |
| 7 | The taker coin rejects the maker's declared taker-coin receiving address.           |

**R40.** *A refusal is never answered with a refusal.* A maker that
receives the taker's abort action MUST NOT transmit a negative
acknowledgement in response; it MUST simply terminate. A taker that
receives a negative acknowledgement MUST NOT transmit an abort action in
response. Without this rule the two roles would exchange refusals until
their repeat loops expired.

**R41.** *Refusal is one-shot; acceptance is repeated.* Every refusal
MUST be transmitted as a single broadcast, not on a repeating schedule.
The positive acknowledgement MUST be transmitted on a repeating schedule
for the duration of the subsequent state (R16, R52). The asymmetry is
the same one chapter 51 R35 binds for the legacy protocol and for the
same reason: the refusing party is about to stop running and has no
state in which to maintain a repeat loop.

**R42.** *Refusal precedes persistence.* The refusal broadcast MUST be
issued inside the refusing state's own entry logic, and therefore before
the terminal abort event is applied, streamed or persisted (R3, R4). A
role that persists first and transmits second can lose the refusal
entirely on a crash, leaving the counterparty to time out.

**R43.** *No refusal signal exists after the negotiation phase.* There
is no message by which either role can signal a later failure. Every
failure after the negotiation phase is communicated only by the absence
of the expected next message and, for on-chain stages, by the refund or
spend the counterparty observes on the chain. Implementations MUST NOT
invent additional refusal messages: the wire schema is closed by
chapter 33 R1, and a peer that receives an unknown inner variant treats
the envelope as carrying no variant at all, which chapter 33 R8 defines
as a protocol violation.

**R44.** *The terminal abort event does not imply that nothing was
committed.* Both roles reach `Aborted` from states in which their own
funds are already on chain: the maker when its refund broadcast fails
(R21), the taker when secret extraction or the maker-payment spend fails
(R32) and when either refund broadcast fails (R34). Any consumer of the
persisted log or the swap-status RPC — including recovery tooling, the
graphical client and the counterparty-statistics view — MUST determine
whether funds moved from the *reason* the abort event carries and from
the events preceding it, and MUST NOT infer it from the terminal
discriminant alone. Implementations MUST NOT "fix" this by re-routing
those transitions to a refund-terminal event, because the refund did not
happen.

> **Status note (2026-12-28, Reloaded-original, clean side).** *A send the
> backend already has counts as sent.* Each transaction of a version-two
> swap that spends a swap output is broadcast as chapter 51 R27a item 3
> states for saved bytes. An answer that means the backend already has the
> transaction, waiting or in a block, counts as sent. After any other error
> the backend is asked once more for the transaction by its id, and one it
> shows counts as sent too. Only when it does not is the error returned,
> and the step goes on as its rule states for a failed send. These are the
> claims of both roles (R19, R32), the move of the taker funding into the
> taker payment (R31), the two maker refunds (R21) and the three taker
> refunds (R34), on UTXO and EVM coins. Such a transaction spends a fixed
> output, and on an EVM coin it is signed at a fixed nonce, so a backend
> that has a transaction with its id has this one. On an EVM coin the
> nonce of a send that counts as sent is recorded, and the look after the
> send of chapter 35 R35.1.12 and its status notes is started for it. The
> sends of the maker payment and of the taker funding are not changed, nor
> are the sends of an NFT swap. The aborts of R44 stay for a send that the
> backend neither takes nor shows.

> **Status note (2026-12-30, Reloaded-original, clean side; maintainer's
> decision of 2026-12-30).** *The taker funding and the maker payment are
> saved before their broadcast.* On standard UTXO coins, the two states that
> pay from the wallet, `Negotiated` (the taker funding) and
> `TakerFundingReceived` (the maker payment), sign their transaction once
> and save its bytes before they broadcast it. This meets R4 and T2 for the
> two sends. For these coins it replaces the sentence of the note above that
> says these sends are not changed. On other coins the two sends are
> unchanged.
>
> 1. *Where.* In a file of the swap's own outside the swap database
>    (chapter 44, the status update of 2026-12-30 in §44.9A.4). The row of
>    the swap and its event list are not changed, so a record of the
>    reference and a record of an earlier release load as before. The
>    bytes are in no RPC answer, no event and no message until the
>    broadcast. The maker saves its funding-spend preimage and signature
>    with the payment in the same write, because the event of its next
>    state carries them.
> 2. *A step that runs again.* Each of the two states reads the file first.
>    With saved bytes, it broadcasts them again as chapter 51 R27a item 3
>    states for saved bytes, and signs nothing. A transaction the backend
>    already has counts as sent, and the state goes on as after its first
>    send. When the saved transaction is not taken, the state aborts with
>    the reason of a failed send that it has today. A file that cannot be
>    read ends the run, the state's event is not stored, and the swap
>    resumes at that state at the next start.
> 3. *The node is stopping.* A failed saved-first send while the node is
>    stopping is not stored (item 1 of the status note of 2026-12-15 after
>    R9). Item 2 of that note stays for the sends that are not saved
>    first.
> 4. *The taker's funding information.* The repeat of the taker's
>    funding-information message runs in `TakerFundingSent`, as R28
>    states, for that state's whole wait, also after a resume at that
>    state.
>
> The events and the reason vocabularies of R22 and R36 are unchanged. The
> reference was not checked for this note. Test rows T2 (its status note
> of 2026-12-30), T21 and T24.

> *Pointer (2026-12-30, Reloaded-original, clean side).* The file of item
> 1 of the note above is not removed when the swap ends, so a transaction
> saved before its broadcast stays readable after an abort.

**R45.** *No counterparty penalty.* The version-two machines MUST NOT
record a counterparty penalty on any transition. The legacy penalty
contract of chapter 51 R40 is legacy-only, and its interaction with
refusal — where a conforming refusal causes the refused party to
penalise the refuser — MUST NOT be carried into version two. A refusing
version-two peer is therefore penalty-free, which is what makes R38 and
R39 unambiguously safe to implement.

**R46.** *No terminal status broadcast.* The version-two machines MUST
NOT broadcast a terminal swap-status object on the swap topic. The
legacy two-attempt decode fallback and its redaction requirement
(chapter 51 R48–R50) are legacy-only and MUST NOT be replicated on the
version-two topic, where every payload is a signed envelope (R47) and an
unsigned JSON object would be discarded. The consequence — that a
version-two node never learns its counterparty's terminal outcome — is
recorded as deferred work (D4).

## 52.7 Bound Message Contract

Chapter 33 binds the message schema: the message names, field names,
field numbers, types and oneof tags, and the generated-binding location.
This section binds only what chapter 33 does not: who sends which
message in which state, how often, for how long it is awaited, and how
the envelope is authenticated and routed.

**R47.** *Signed envelope, pinned sender, matched identifier.* Every
version-two message MUST be encoded, wrapped in the signed envelope, and
broadcast on the swap's version-two topic. The signature MUST be
produced over the digest of the encoded inner message by the per-swap
signing key where the swap has one and by the node's persistent
peer-to-peer key otherwise, and the envelope MUST carry the
corresponding public key. On receipt the runner MUST, in this order:
reject the payload unless the envelope's sender key equals the
counterparty key pinned when the swap's inbox was created; verify the
signature; decode the inner message; and reject it unless the swap
identifier it carries equals the identifier the topic denotes. A payload
failing any of these MUST be discarded with no state change and MUST NOT
be logged at a level that reproduces its contents.

**R48.** *The inbox exists only for the run's lifetime.* The per-swap
inbox MUST be created before the initial state runs and destroyed when
the run terminates (R5). A message arriving for a swap with no inbox
MUST be discarded silently. This is what bounds the memory a hostile
peer can cause a node to allocate on the version-two topic.

**R49.** *Single-slot inbox with take-on-read.* The inbox MUST hold at
most one payload per message kind, and reading a slot MUST clear it. A
later message of the same kind overwrites an unread earlier one. The
consequences, which implementations MUST preserve, are that the repeated
broadcasts of R52 are idempotent at the receiver and that a message
arriving before its awaiting state begins is not lost. This matches the
legacy inbox contract of chapter 51 R44.

**R50.** *Direction and state.* Each message kind MUST be sent only in
the state and direction below.

| Kind                          | Direction        | Sent during                                                   | Awaited during                                          |
|-------------------------------|------------------|---------------------------------------------------------------|---------------------------------------------------------|
| Maker negotiation             | maker → taker    | maker `Initialized`                                           | taker `Initialized` (first half)                        |
| Taker negotiation (data)      | taker → maker    | taker `Initialized` (second half)                             | maker `Initialized`                                     |
| Taker negotiation (abort)     | taker → maker    | once, at taker refusal (R39)                                  | maker `Initialized`                                     |
| Maker negotiated (positive)   | maker → taker    | maker `WaitingForTakerFunding`                                | taker `Initialized` (second half)                       |
| Maker negotiated (negative)   | maker → taker    | once, at maker refusal (R38)                                  | taker `Initialized` (second half)                       |
| Taker funding information     | taker → maker    | taker `TakerFundingSent`                                      | maker `WaitingForTakerFunding`                          |
| Maker payment information     | maker → taker    | maker `MakerPaymentSentFundingSpendGenerated`                 | taker `TakerFundingSent`                                |
| Taker payment-spend preimage  | taker → maker    | taker `TakerPaymentSent`                                      | maker `TakerPaymentReceived`                            |
| Taker payment information     | —                | never sent                                                    | never awaited                                           |

**R51.** *Receive budgets.* Every receive MUST be bounded by a
per-receive budget expressed as a **duration**, plus a fixed
ninety-second grace allowance added to every budget, and MUST poll at
one-second resolution. Every version-two receive MUST use a
ninety-second budget, giving a total of one hundred and eighty seconds.
This explicitly includes the maker's wait for the taker's payment-spend
preimage in `TakerPaymentReceived`: an implementation MUST NOT supply an
absolute wall-clock timestamp where the duration is required, because
doing so makes the wait effectively unbounded and leaves the maker's
committed payment with no timeout into its refund path. Where a stage
also has an absolute deadline — the ⅔ deadline of R11 for the maker, the
⅓ deadline of R24 for the taker — that deadline bounds the *chain*
waits of that stage and is separate from the message budget.

> *Status note (2026-12-26, KDF Spec Reader; passed the KDF Dirty
> Gate on 2026-12-26, measure 0.01). The maker's acceptance of the taker's payment-spend preimage
> message.* Read at the rows `v2.6.0-beta` and `v3.0.0-beta` of
> [chapter 02](02-baseline-state.md) §2.15A, identical at both. It adds
> facts to R19, R47 and R49 and changes no sentence of them.
>
> 1. *Envelope key.* The reference maker takes the message into the
>    swap's inbox only when the signed envelope of chapter 33 §33.3.1
>    carries the counterparty key pinned at swap start and its signature
>    over the payload verifies against that key (R47). On the maker side
>    the pinned key is the public key that signed the taker's connect
>    message in order matching. The taker signs every version-two
>    message of the swap with the same key: its per-swap key where the
>    swap has one, its persistent peer-to-peer key otherwise (R47).
> 2. *Inner signature.* After taking the message, the maker checks the
>    taker's signature over the spend preimage against the taker's
>    public key for the taker coin, the one the taker sent in the
>    negotiation (R19's validation step). On a UTXO taker coin the
>    signature hash type follows the dex-fee form: one mode for a
>    standard fee, another for a fee with burn and for no fee
>    ([chapter 15](15-swap-v2-utxo-path.md), chapter 16 §16.5). On an
>    EVM taker coin the
>    message is never awaited, because the maker runs
>    `TakerPaymentReceivedAndPreimageValidationSkipped`
>    ([chapter 17](17-swap-v2-evm-path.md) §17.5.1).
> 3. *No tie to the gossip peer.* The receive path reads only the topic
>    and the message bytes. It does not look at the gossip author, the
>    gossip signature, or the peer that forwarded the message. Acceptance
>    rests on the envelope key alone.
> 4. *A copy from a third node.* An identical signed copy, published or
>    forwarded by any node, is accepted like the original. This holds
>    while the maker runs the swap, so that its inbox exists (R48). The
>    copy fills the preimage slot, or overwrites an unread earlier copy
>    with the same bytes (R49). A copy published anew by another node
>    carries that node's own gossip sequence number, so its gossip
>    message identifier differs from the original's (chapter 28 R13),
>    and the duplicate cache does not drop it as already seen. The
>    message carries no freshness value of its own. The checks of item
>    1, the swap identifier check of R47 and the preimage validation of
>    item 2 bind it to the swap and to the taker's keys.
> 5. *Consequence for a version-two watcher (informative).* A third
>    node can relay the taker's signed preimage message to the maker,
>    and the maker accepts it. A third node cannot create one: that
>    needs the taker's envelope key and the taker's coin key.

> **Pointer (2027-01-01, Reloaded-original, clean side).** The taker's
> wait for the maker payment, one budget of this rule (180 seconds),
> bounds the maker's work after the funding arrives: its read of the
> minimum fee ends 60 seconds after the arrival, and it pays only within
> 150 seconds of it. See the status note of 2027-01-01 after R17. The
> budgets of this rule are unchanged.

**R52.** *Repeat-until-cancelled broadcast, and repeat-until-state-exit
broadcast.* Outgoing messages other than the two refusals MUST be
broadcast on a repeating interval. Two cancellation disciplines exist
and MUST be applied as follows:

| Message                       | Interval | Repeat ends                                             |
|-------------------------------|----------|---------------------------------------------------------|
| Maker negotiation             | 30 s     | when the taker negotiation is received                  |
| Taker negotiation (data)      | 30 s     | when the maker acknowledgement is received              |
| Maker negotiated (positive)   | 30 s     | when the taker funding information is received          |
| Taker funding information     | 600 s    | when the maker payment information is received          |
| Maker payment information     | 600 s    | when the emitting state exits (up to the ⅔ deadline)    |
| Taker payment-spend preimage  | 600 s    | when the emitting state exits (up to the taker payment locktime) |

The last two have no reply to cancel on: the maker learns of the taker
payment from the chain (R18) and the taker learns of its payment's spend
from the chain (R31). Their repeats therefore MUST be bound to the
lifetime of the emitting state and MUST be stopped when it exits, so a
resumed or abandoned swap does not leave a broadcaster running.

> **Status note (2026-12-31, Reloaded-original, clean side; maintainer's
> decision of 2026-12-26).** *Faster repeats of two taker messages.* In
> this project the taker funding information and the taker payment-spend
> preimage are no longer repeated at the flat interval of the table
> above:
>
> 1. *The schedule.* Each is broadcast at once, then every 30 seconds
>    while less than 180 seconds have passed since that first broadcast,
>    then every 600 seconds. The broadcasts therefore fall at 0, 30, 60,
>    90, 120, 150 and 180 seconds, and every 600 seconds after the one at
>    180 seconds.
> 2. *Why.* The maker waits for each of the two with a receive budget of
>    180 seconds (R51). At the flat interval, one lost message used up
>    that whole budget; now the next copy comes within it.
> 3. *The window.* The 180 seconds count from the first broadcast of the
>    repeat, so a state that runs again after a resume starts with the
>    30-second interval again.
> 4. *Not changed.* The messages and their encoding, where each repeat
>    starts and when it ends (the table above and T21), and every other
>    repeat, the maker's included.
>
> A peer receives more copies of the same message; the single-slot inbox
> of R49 already makes repeated broadcasts idempotent at the receiver.
> The reference was not checked for this note. Test row T21 (its status
> note of 2026-12-31).

**R53.** *Non-message waits.* Waits that are not message receives MUST
use their own deadlines and poll intervals: every confirmation wait polls
at ten seconds against its stage-specific deadline (R11, R24); the
maker's funding-spend search polls at thirty seconds until the ⅔
deadline (R18); the taker's payment-spend search polls at ten seconds
until the taker payment locktime (R31); refundability polling sleeps the
duration the coin reports and retries after thirty seconds on a
transient error (R21, R34); the propagation gate polls at one second for
thirty seconds (R20).

**R54.** *One dead message kind.* The taker-payment-information kind of
chapter 33 §33.3.8 is neither sent nor awaited by either role (R50), but
its slot MUST remain present in the inbox and its decode path MUST
remain functional, because chapter 33 R1 forbids removing it from the
schema and a peer running a future revision may begin sending it. An
implementation MUST NOT treat its arrival as a protocol violation.

**R55.** *Instruction fields are unused but must round-trip.* The
forward-compatibility instruction fields chapter 33 §33.3.7–§33.3.9 bind
on three message kinds MUST be transmitted absent by both roles and MUST
be tolerated when present. There is no version-two counterpart of the
legacy payment-instruction validation of chapter 51 R13 and R16, and one
MUST NOT be introduced without a chapter revision.

**R56.** *No watcher participation.* The version-two machines MUST NOT
emit, await, or act on third-party watcher messages, and MUST NOT
broadcast on the watcher topic bound by
[chapter 09](09-watcher-reward-infrastructure.md). Watcher support is
legacy-only (chapter 51 R30, chapter 17 §17.11); a version-two swap has
no watcher-outcome events and its persisted log MUST NOT contain any.

> **Pointer (added 2026-10-27; passed the KDF Dirty Gate on 2026-10-28 with chapter 51 R50A).**
> *No terminal status report.* The version-two machines publish no
> terminal swap-status report of the kind chapter 51 R48/R50A binds for
> the legacy protocol — a reference fact at both rows of chapter 02 §2.15A
> that chapter 51 R50A item 1 records. A version-two swap's outcome
> therefore reaches no counterparty-statistics store by that path.

> **Pointer (added 2026-12-22 with chapter 51 §51.7A; KDF Spec Reader;
> passed the KDF Dirty Gate on 2026-12-22, measure 0.03).** Re-checked at the rows `v2.6.0-beta` and
> `v3.0.0-beta`: there is still no version-two status report, so chapter
> 51 R50C to R50E have no version-two counterpart. A reference node
> decodes a message on the version-two topic only as a signed version-two
> swap message for a swap it is running, with no status fallback. A
> version-two record placed in a status object on the legacy topic would
> not decode either, since a reference receiver accepts only the legacy
> maker and taker record shapes there (chapter 51 R50D item 2.1). A
> version-two status report would therefore be a Reloaded-original
> addition that no reference node reads.

> *Status note (2026-12-26, KDF Spec Reader; passed the KDF Dirty
> Gate on 2026-12-26, measure 0.01). R56 re-checked at the reference rows.* Read at the rows
> `v2.6.0-beta` and `v3.0.0-beta` of
> [chapter 02](02-baseline-state.md) §2.15A, identical at both, for the
> 0.7.0 planning of watchers for version-two swaps. R56 holds as
> written; no sentence of it is changed.
>
> 1. *The two switches.* No version-two code path reads `is_watcher` or
>    `use_watchers` (chapter 09 R22). This covers the maker and taker
>    machines, their shared runner, the version-two status RPCs, and the
>    choice to start a version-two swap in order matching. In the
>    reference, `use_watchers` is read by the legacy taker only.
>    `is_watcher` is read at two points shared by every swap version:
>    the gossip dispatcher decodes a message on the watcher topic only
>    when it is set, and legacy coin activation subscribes to the
>    watcher topic only when it is set (chapter 09 §9.10A item 12).
> 2. *Watcher topic.* No version-two path publishes on the watcher
>    topic or subscribes to it. A version-two swap publishes and
>    subscribes only on its own per-swap version-two topic (R5, R47).
>    The watcher message format has a single variant, the legacy taker
>    payload of chapter 09, and nothing of version two is carried in
>    it.
> 3. *Reward flag.* The version-two refund calls pass the watcher-reward
>    flag of chapter 09 R18 as a fixed off value.
> 4. *Reloaded.* Reloaded's version-two machines, runner and status
>    RPCs read neither switch and use no watcher topic either (this
>    repository's code, checked 2026-12-26).
> 5. *For the plan (informative).* A version-two watcher therefore has
>    no reference counterpart to be compatible with. Any message it
>    uses, and any topic it uses, would be a Reloaded-original
>    addition. On the EVM leg, the version-two contracts accept a claim
>    or a refund only from the party it pays
>    ([chapter 17](17-swap-v2-evm-path.md), the status note of this
>    date after §17.2.2). So a watcher cannot send one on a party's
>    behalf there. What a third node can do with a version-two message
>    is in the status note of this date after R51.

## 52.8 Bound Reserved-Funds Semantics

**R57.** *Reservation lives in a per-coin ledger, not the legacy
registry.* A version-two swap MUST record its reservation as an entry in
a per-coin-ticker ledger keyed by swap identifier, and MUST NOT join the
legacy running-swap registry that chapter 51 R51 binds. The entry MUST
carry the coin ticker, the reserved amount, and the associated trade fee
descriptor. Keying by swap identifier is what makes removal exact and
unconditional.

**R58.** *Entry creation and removal are driven by events.* Two entries
MUST be created when the role's initialisation event is applied, and
both removed together when the role's own funds leave the wallet:

| Role  | Entry created when applying | Reserved                                                                                  | Entry removed when applying                     |
|-------|-----------------------------|-------------------------------------------------------------------------------------------|-------------------------------------------------|
| Maker | `Initialized`               | (1) the maker volume, in the maker coin; (2) the maker-payment trade fee, in whichever coin the maker coin's sender-fee descriptor names | `MakerPaymentSentFundingSpendGenerated` |
| Taker | `Initialized`               | (1) the taker volume plus the total dex-fee spend plus the premium, in the taker coin; (2) the taker-payment trade fee, in whichever coin the taker coin's sender-fee descriptor names | `TakerFundingSent` |

The fee entry's coin MUST NOT be assumed to be the trading coin. It is
the fee descriptor's own coin, which chapter 08's `get_sender_trade_fee`
contract makes the trading coin's platform ticker — the same coin for
every coin family whose native asset pays its own fees, and the
platform coin rather than the token for a coin family whose asset does
not (an ERC20 token, for example, where the fee is gas billed to the
platform coin). The reserved amount is only the fee's reservable part
per R62 — zero if the fee's descriptor marks it payable out of the
trading volume, the full amount otherwise — evaluated once, when the
descriptor is still in hand at initialisation (R64 states the identical
evaluation for the receiving-side fee, and both are resolved at the same
point for the same reason).

The two entries MAY land in the same ledger bucket, when the fee's coin
happens to equal the trading coin, or in two different buckets, when it
does not; either way both share the same creation and removal points and
MUST be removed together. Filing the fee as a second same-coin-bucketed
entry rather than nesting it inside the volume entry is a requirement,
not an implementation choice: a per-coin-ticker ledger can only apply a
nested fee's coin-and-marker predicate against the bucket already being
queried, so a nested fee naming a *different* coin than the bucket it
was filed under is invisible to every bucket's total — the token-fee
failure mode V5 records.

The removal points are correct: at each of them the reserved funds have
just been committed to an on-chain output and are no longer spendable
balance. That last clause is an assumption about the coin layer, not
something this rule can enforce: the coin MUST stop offering the inputs
of a broadcast-but-unconfirmed payment as spendable, or removing the
reservation at broadcast hands the same funds back to the next trade. For
a Zcash-Sapling shielded coin in light mode that guarantee is bound by
[chapter 39](39-zcash---z_coin-shielded-coin.md) §39.8.0.7. Note the
consequence that the reservation window opens *after*
the swap's own start balance check has already passed, unlike the legacy
contract where the registry entry precedes the first stage
(chapter 51 R51).

This is not the role's only reservation: R64 binds a further one, on the
coin that pays for spending the *incoming* payment, with a longer
window. The removal above MUST remove only the two entries of this rule,
because all three can share a ledger bucket.

> **Status note (2026-12-22, Reloaded-original, clean side).** *Two entries
> in one bucket.* The code of this project kept at most one entry per swap,
> kind and coin, and filed the volume and the send fee of this rule under
> one kind. When the fee's coin was the trading coin, as for a UTXO coin or
> the native coin of an EVM chain, the second entry was dropped, and the
> swap reserved its volume without the fee to send it. The taker's volume
> entry also left out the dex fee, and so did the taker's balance check at
> initialisation. This note states how the entries are told apart and what
> the taker's volume entry holds. No existing sentence is changed.
>
> 1. *Three kinds of entry.* Each entry of a swap is one of three kinds:
>    the volume (entry 1 of this rule), the send fee (entry 2) and the
>    fee headroom (R64). The kind is part of the entry, whatever bucket
>    it lands in.
> 2. *Idempotency.* Re-creating an entry (R63) is a no-op when the swap
>    already holds an entry of the same kind in the same bucket. Two
>    entries of different kinds never stand in for each other, also when
>    they share a bucket.
> 3. *Removal.* The removal point of this rule removes the volume entry and
>    the send-fee entry of the swap, in whichever buckets they landed, and
>    no other entry. R59 still removes every entry.
> 4. *Totals.* A bucket that holds both entries of this rule counts both
>    amounts. A send-fee entry with the amount zero (R62) counts nothing.
> 5. *The taker's dex fee.* The taker's volume entry is the taker volume
>    plus the total dex-fee spend plus the premium, as the table of this
>    rule says. The total dex-fee spend is the whole amount the taker pays
>    for the dex fee, a burn part included, and zero when no dex fee
>    applies to the pair. It is computed from the same inputs as the dex
>    fee of the taker's funding step (the network's configuration, the
>    taker coin, the maker coin, the taker volume and the taker's public
>    key for the swap), each time the entry is created or re-created. No
>    new value is persisted, and a resumed swap reserves the same amount.
>    If it cannot be computed when the entry is re-created on resume, the
>    entry holds the taker volume plus the premium and an error is logged.
> 6. *The taker's balance check.* The balance check at the taker's
>    initialisation adds the total dex-fee spend of item 5 to the amount
>    it requires. Nothing else in the check changes. If the dex fee cannot
>    be computed there, the swap aborts with an internal error before its
>    initialisation event, so no entry is created.
>
> The reference was not checked for this note. Test rows T32 and T33.

**R59.** *Unconditional release on every exit path.* When the run
terminates for any reason — completion, abort, either refund terminal,
or a failure inside the runtime — the runner MUST remove **every** entry
the swap holds, in whatever coin it was filed under, unconditionally and
without consulting how the swap ended. The swap's own two coins are not
a sufficient search: the fee-headroom entry of R64 is filed in the coin
that pays the fee, which for a token leg is that token's platform coin
and need be neither of them. This MUST happen in the same process,
immediately, as part of the termination sequence of R5, and MUST NOT be
deferred to a restart, a garbage-collection pass, or the dropping of any
object. A swap that terminated during `STATE-INITIALIZE` never created
an entry; a swap that terminated at any later point MUST leave none
behind.

**R60.** *A terminated swap reserves nothing.* Once a version-two swap
has terminated, its contribution to every reservation total MUST be
zero, regardless of which transactions it did or did not broadcast. This
is the version-two statement of the rule chapter 51 R52 binds for the
legacy protocol, and it holds for the same reason: the reservation total
feeds the maximum-tradable-volume answer a user or a market-making
client may query in the next second.

**R61.** *The self-excluding total MUST read the version-two ledger.*
Two reservation totals exist: the aggregate total, and the variant that
excludes one named swap and is the form used by every swap-start balance
check so that a swap never blocks itself. Both MUST sum the legacy
registry **and** the version-two ledger. A self-excluding total that
reads only the legacy registry makes every live version-two reservation
invisible to the balance check of R12 and R23, so a node with
version-two swaps in flight admits further swaps against balance it has
already committed and discovers the shortfall only when a payment fails
to construct. This is the single most consequential rule in this
section.

**R62.** *Trade-fee inclusion rule.* A ledger entry's trade fee MUST
contribute to a coin's total only when the fee's coin matches that coin
and the fee is not marked as payable out of the trading volume itself.
This MUST be the same predicate the legacy total applies
(chapter 51 R53), so that a mixed node cannot compute two different
answers for one coin.

**R63.** *Reconstruction on resume.* When a swap is resumed, both R58
entries — the volume entry and its accompanying send-fee entry — MUST be
re-created together if and only if the resumed entry event is one at
which the role's funds had not yet been committed: for the maker,
`Initialized`, `WaitingForTakerFunding` or `TakerFundingReceived`; for
the taker, `Initialized` or `Negotiated`. For every other resumed event
neither MUST be created. Only the `Initialized` event carries the
send-fee entry's reservable amount (R58); recovering it for a resume at
a later event in the window means reading it back out of the
`Initialized` event earlier in the same persisted log, not out of the
event actually being resumed at.

The fee-headroom entry of R64 has a longer window and therefore a
different rule: it MUST be re-created at every resumed event except the
one at which the incoming payment was spent — `TakerPaymentSpent` for
the maker, `MakerPaymentSpent` for the taker — which is exactly the span
over which the legacy protocol reserves it. Re-creation MUST be
idempotent, so that applying the initialisation event on a resume does
not reserve a second time.

Re-creation on resume MUST NOT go through the live-transition
notification path, consistent with chapter 14 R29's requirement that
resume entry be distinguishable from first-time entry.

**R64.** *Fee-headroom reservation.* Each role MUST additionally reserve
the balance it will need to pay for spending the payment it is owed, so
that a concurrent trade cannot consume it and leave the swap unable to
collect. This is the version-two statement of what chapter 51 R54 and
R55 bind for the legacy protocol, and the two MUST produce the same
number, because one node runs both and a single maximum-tradable-volume
answer is computed over the union.

The amount is **not** simply the counterparty coin's spend fee. A coin
that reports its spend fee as payable out of the trading volume takes
that fee from the payment being claimed — a UTXO spend pays the miner
out of the hash-time-locked output itself — and therefore needs no
balance kept free at all. A coin that does not takes it from the account
balance. The reserved amount is therefore the fee amount when the fee is
not payable out of the trading volume and zero when it is; the coin it
is reserved *in* is the coin the fee descriptor names, which for a token
payment is the token's platform coin rather than the token. This is the
same predicate R62 and chapter 51 R53 apply to every other reserved
amount, applied here at the point the descriptor is still available.

| Role  | Entry created when applying | Reserved                                                        | Entry removed when applying |
|-------|-----------------------------|-----------------------------------------------------------------|-----------------------------|
| Maker | `Initialized`               | the reservable part of the taker-payment-spend fee, in the coin that pays it | `TakerPaymentSpent`        |
| Taker | `Initialized`               | the reservable part of the maker-payment-spend fee, in the coin that pays it | `MakerPaymentSpent`        |

Two consequences follow from the coin that pays it being neither role's
trading coin in general. First, the entry may share a ledger bucket with
that role's own volume entry — a token traded against its own platform
coin puts both there — so removing the volume entry at the point R58
binds MUST NOT remove the headroom entry with it. Second, the entry may
sit in a bucket that is neither of the swap's two coins, which is why
R59's release is stated over every bucket rather than over two.

Only the initialisation event records the amount, but it is owed for as
long as the incoming payment is unspent; a resumed swap MUST therefore
recover it from the persisted log rather than from the event it happens
to be resuming at (R63).

This rule is a deliberate KDF Reloaded divergence: the upstream
version-two implementation this chapter is contrasted against reserves
nothing here, which is why the requirement was first recorded as the gap
D2 rather than as a rule. It is stated as a requirement rather than
offered as an option because the alternative behaviour is a node that
can be left unable to collect a payment it has already been sent, and
because a node running both protocols must not answer the same balance
question two different ways depending on which protocol asked.

**R65.** *Reservation is process-local.* The ledger is in-memory only
and is cleared on restart; reservations are reconstructed by resuming
unfinished swaps from persistent storage (R5, R63). A reservation leak
is therefore unbounded within a process lifetime and cleared only by
restarting, which is why R59, R60 and R61 are stated as hard
requirements rather than as optimisations.

## 52.9 Bound Wire Field and Type Expectations

Chapter 33 binds the declared type of every field. This section binds
what the declared types do not say: the widths and encodings the two
roles actually put in them, and the validation each role owes the other.

**R66.** *There is no fixed public-key width in version two.* Every
public-key field on the version-two wire is a length-unconstrained byte
sequence, and the width is determined by the coin family that owns the
key, not by the protocol. This is a deliberate and total departure from
the legacy contract of chapter 51 R62 and R63, which fixes every legacy
key field at exactly 33 bytes for every chain. Implementations MUST NOT
apply the legacy 33-byte rule to version-two fields, and MUST NOT
introduce a protocol-level width constraint, because the two deployed
coin families already disagree on the width.

**R67.** *The two deployed encodings.* The value a role places in a
per-coin public-key field MUST be exactly what that coin's public
version-two key-derivation operation produces for the local node
(chapter 15 R36):

| Coin family | Encoding placed in the field                                                     |
|-------------|-----------------------------------------------------------------------------------|
| UTXO        | the 33-byte compressed secp256k1 point                                            |
| EVM         | the 64-byte uncompressed secp256k1 coordinate pair, with the uncompressed-form tag byte removed |

Both are secp256k1 keys; they differ only in encoding. The receiving
role MUST interpret the field with the parse operation of the coin that
field belongs to, and MUST NOT assume the two per-coin fields of one
message have the same width — in a cross-family swap they do not.

**R68.** *Parsing counterparty key bytes MUST be length-checked and MUST
NOT be able to abort the process.* Each coin family's parse operation
MUST reject a byte sequence whose length is not one this coin accepts,
and MUST report the rejection as a typed parse failure that the
negotiation states of R13 and R25 turn into a refusal and a terminal
abort. An implementation MUST NOT reach a fixed-width conversion that
terminates the process on a length mismatch, because the bytes are
supplied by an unauthenticated-at-that-point counterparty and a
wrong-width field is the cheapest possible remote denial of service.
This requirement is absolute and applies to every coin family that
implements the version-two surface, present and future.

**R69.** *Chains whose keys are not secp256k1 have no version-two
representation.* No chain whose native key is an Edwards-curve
(ed25519) value implements the version-two coin-trait surface, so the
dictated trailing-zero padding convention chapter 51 R64 binds for the
legacy wire has **no version-two counterpart**. Implementations MUST NOT
speculatively apply that convention to version-two fields. When such a
chain is added to the version-two surface, its field representation is a
new decision requiring a revision of this chapter and, if the chosen
representation is not self-describing, coordination with deployed peers;
it MUST NOT be inherited from chapter 51 by analogy.

**R70.** *Secret-hash widths.* The maker's secret hash MUST be exactly
20 or exactly 32 bytes, matching the two secret-hash algorithms the
protocol supports, and the taker MUST enforce this on receipt (R25 check
3). The version-two scripts of chapter 15 R6 consume the 32-byte form;
the 20-byte form remains acceptable on the wire for algorithm
compatibility. There is no shape-dependent width rule of the kind
chapter 51 R65 binds for the legacy negotiation payload, because the
version-two negotiation has exactly one shape.

> *Status note (2026-12-23, KDF Spec Reader; passed the KDF Dirty Gate
> on 2026-12-23, measure 0.03; attestation in chapter 15 §15.18).* The
> sentence of R70 that the version-two scripts consume the
> 32-byte form does not hold at the rows `v2.6.0-beta` and `v3.0.0-beta`
> of [chapter 02](02-baseline-state.md) §2.15A. There a version-two swap
> uses the 20-byte form (algorithm code `1`) when both coins are UTXO
> coins and the 32-byte form (code `2`) when at least one coin is an EVM
> coin, and the UTXO scripts take either form: a 20-byte hash goes into
> the script unchanged, a 32-byte hash is reduced by one RIPEMD-160 to
> the same 20 bytes. [Chapter 15](15-swap-v2-utxo-path.md) records this
> in the status notes after its R6 and R30. The width check of R25 check
> 3 and the maker's check of R71 are what keep any other width out of
> the scripts; the builders themselves do not check.

**R71.** *The maker owes the taker the symmetric secret-hash check.*
The maker MUST apply the same 20-or-32-byte length check to the taker's
secret hash that R25 check 3 requires of the taker, and MUST refuse and
abort on failure. Without it the maker carries an arbitrary-length value
into its own payment script construction and into its persisted record,
where it is a stored-data parse hazard on every subsequent resume.
This check is a required addition, not a restatement of existing
behaviour.

**R72.** *Contract-address fields and the address string.* The two
per-coin swap-contract fields MUST be present when either side of the
pair is a contract-based chain and absent otherwise (chapter 33 R6);
their contents are opaque to the message layer and MUST NOT be validated
by it. The maker's taker-coin receiving address is the one identity on
the version-two wire carried as a chain-specific *string* rather than
bytes; the taker MUST parse it with the taker coin's public address
parser and MUST refuse and abort if it does not parse (R25 check 7).
Neither role MUST attempt to interpret an address for a chain other than
the one the field names.

> **Pointer (2026-12-28, KDF Spec Reader; passed the KDF Dirty Gate on
> 2026-12-28, measure 0.02).** What the reference rows put into the two
> swap-contract fields for an EVM coin (the legacy contract address,
> present per coin) and how peers with different version-two contract
> addresses fail instead (at R17 step 1 or R29 step 1) is recorded in
> [chapter 17](17-swap-v2-evm-path.md) R17.10.1. Its per-coin presence
> does not match the first sentence of R72 above (with chapter 33 R6):
> at the reference a standard UTXO coin's field is absent also when the
> other coin is an EVM coin. Which presence rule this project follows is
> an open decision of this project (the *Reloaded* line of R17.10.1).
> The same section records, for EVM coins, the start estimate and balance
> check of R12 and its taker counterpart (R17.10.2), the `approve` wait
> inside the sends of R17 step 4 and R27, which the receive budgets of
> R51 do not bound (R17.10.4), and the hardware-wallet case (R17.10.5).
> No sentence of this chapter is changed.

**R73.** *Swap identifier.* The swap identifier carried by every message
MUST be the swap's 16-byte identifier and MUST equal the identifier the
topic denotes; a mismatch or a wrong length MUST cause the payload to be
discarded (R47, chapter 33 R10). Because the topic is per-swap, the
identifier is redundant on a well-formed message and is a cross-check,
not a routing key.

## 52.10 Bound Reference-Version Split

**R74.** *The version-two state machines are identical across both
reference lineages.* For the substrate this chapter binds — the state
sets, the event sets, the resume maps, the acceptance checks, the
refusal conditions, the message contract, the timeout budgets, the
propagation and confirmation gates, the reservation predicates and the
wire field expectations — the `v2.6.0-beta` contract and the current
v3-lineage contract are the same. This chapter therefore binds a single
contract for both, and an implementation does not need a
reference-version switch anywhere in the version-two swap machines.
This mirrors the legacy finding of chapter 51 R67.

**R75.** *The wire schema is identical across both lineages.* The
protobuf descriptor chapter 33 embeds is unchanged between
`v2.6.0-beta` and the v3 lineage: no message, field, field number, type
or oneof tag differs. An implementation MUST NOT gate any version-two
encoding or decoding decision on the reference version.

**R76.** *Differences that exist are outside this substrate.* Where the
v3 lineage differs in the version-two role modules it does so only in
the dex-fee exemption and discount policy applied to a named ticker set.
The exemption is the version-two no-fee ticker set of
[chapter 16](16-swap-v2-pre-burn-output.md) R12B: `"KMD"` under
`v2.6.0-beta`, none under the v3 lineage. The discount is bound by
[chapter 08](08-fee-routing-engine.md). Both are bound through the
network configuration and are therefore netid-selected, not
swap-machine-selected. That policy is consumed by this substrate at
exactly three points — the taker's start-time balance reservation, the
maker's funding validation, and both roles' spend construction — and at
each of them it MUST be reached through the fee descriptor, never
re-derived locally. No rule in this chapter changes with it.

**R77.** *Netid applicability.* Because R74 and R75 hold, the
version-two swap machines are netid-independent. Netid `8762` and netid
`6133` MUST run the identical version-two state machines. Everything
netid-specific a version-two swap consumes — the dex-fee policy, the
dex-fee recipient, the discount ticker set, the burn policy of
chapter 16, the no-fee waiver key of chapter 16 R7, and the
version-two no-fee ticker set of chapter 16 R12B (`"KMD"` on netid
8762, empty on netid 6133) — MUST be reached through the active network configuration,
consistent with the repository-wide rule that network-specific behaviour
is selected by configuration rather than by divergent code paths.

**R78.** *No silent upgrade.* An implementation MUST NOT allow a v3-era
change to alter any rule in this chapter for netid `8762` without an
explicit, documented compatibility boundary. In particular: the state
and event discriminants of R22 and R36 MUST NOT be renamed, because they
are the persisted log's vocabulary and the swap-status RPC's contract;
the three-tier locktime ladder of R15 MUST NOT be re-proportioned; and
the negotiation acknowledgement MUST NOT be widened beyond the boolean
plus optional reason that chapter 33 binds.

> **Status note (2026-12-26, KDF Spec Reader; passed the KDF Dirty Gate
> on 2026-12-26, measure 0.03; attestation in §52.16).** *Re-check of the
> state and event vocabularies at the current
> release row.* The row `v3.0.0-beta` was compared with the row
> `v2.6.0-beta` of [chapter 02](02-baseline-state.md) §2.15A for the two
> version-two machines and the version-two swap-status answers. No
> sentence of this chapter is changed.
>
> 1. *States, events and reasons.* No state, event or reason discriminant
>    is added, renamed or dropped. R10, R22, R23 and R36 hold at both rows
>    as written, and so do the event members and reason values of
>    §52.10A item 4. The only difference in the two machines is the
>    version-two dex-fee exemption that R76 already records.
> 2. *Swap-status answers.* The version-two record in the swap-status
>    answers (tag `MakerV2` or `TakerV2` under `swap_type`, the record
>    under `swap_data`) has the same members at both rows: `my_coin`,
>    `other_coin`, `uuid`, `started_at`, `is_finished`, `events`,
>    `maker_volume`, `taker_volume`, `premium`, `dex_fee`,
>    `lock_duration`, `maker_coin_confs`, `maker_coin_nota`,
>    `taker_coin_confs`, `taker_coin_nota` and `swap_version`. The five
>    amounts use the three-form answer shape of §52.10A item 3. No member
>    is new at `v3.0.0-beta`.

## 52.10A Reference Persisted Record of a Version-Two Swap, and What a Resuming Node Reads (passed the KDF Dirty Gate 2026-12-22)

> **Status note (2026-12-22, KDF Spec Reader; maintainer decision of
> 2026-12-22; passed the KDF Dirty Gate on 2026-12-22, measure 0.03;
> attestation in §52.16).** A user can move a database folder written by a reference node to
> this project with version-two swaps still running. The node then has to
> load the stored record of each such swap and finish it. This note
> records the persisted form at the rows `v2.6.0-beta` and `v3.0.0-beta`
> of [chapter 02](02-baseline-state.md) §2.15A. The form is the same at
> both rows, and the same at the row `PR #2712 (merged 2026-03-04)`, the
> state whose release build wrote the record of a black-box lab run of
> 2026-12-22 (a version-two taker swap stopped after its taker payment).
> Every column, member and value named below is persisted interface. No
> existing sentence of this chapter is changed.
>
> **1. Where the record lives.**
>
> 1. *Native build.* One row of the `my_swaps` table of
>    [chapter 44](44-database-persistence-and-migrations.md) §44.5 in the
>    wallet's `MM2.db`. There is no per-swap file. `swap_type` is `1` for
>    a maker and `2` for a taker (`0` is a legacy swap, chapter 51). The
>    migration ledger is at state `15` at both rows; no migration step
>    concerns version-two rows only.
> 2. *Browser build.* The IndexedDB database `swap` (schema version 2),
>    object store `my_swaps` (members `uuid`, `my_coin`, `other_coin`,
>    `started_at`, `is_finished` as `0`/`1`, `swap_type`; a combined index
>    on `is_finished` and `swap_type`) plus object store `saved_swap`
>    (members `uuid` and `saved_swap`, the record of item 5 as one JSON
>    object). D7 records that this project's browser storage of
>    version-two swaps is a stub; the browser form is recorded here only
>    so that a later implementation has it.
> 3. *Swap lock.* The native exclusion lock of R6 is the per-swap lock
>    file of chapter 44 R44.9A.6 to R44.9A.9, the same file the legacy
>    machines use. A reference node that was stopped leaves the file
>    behind; the resuming node takes it over once it is stale
>    (R44.9A.8), so the first resume can wait up to one time-to-live.
>
> **2. The row of a version-two swap.** A reference node writes every
> column below when the swap starts (before the first event), writes the
> events into `events_json`, and sets `is_finished` when the swap ends.
> All of them are non-null in a version-two row. The reference reader of
> both rows refuses a version-two row in which a column it reads is null,
> in which `secret` or `p2p_privkey` is not exactly 32 bytes, or in which
> `other_p2p_pub` is not a valid point.
>
> | Column | Maker row | Taker row | Encoding |
> | --- | --- | --- | --- |
> | `my_coin` / `other_coin` | maker coin / taker coin | taker coin / maker coin | ticker text |
> | `uuid` | swap identifier | swap identifier | hyphenated lowercase text |
> | `started_at` | own start time | own start time | integer, Unix seconds |
> | `is_finished` | `0`, then `1` at the end | same | integer `0`/`1` |
> | `events_json` | event array (item 4) | event array (item 4) | JSON text, `[]` until the first event |
> | `swap_type` | `1` | `2` | integer |
> | `maker_volume`, `taker_volume`, `premium` | the swap's amounts | same | rational text (item 3) |
> | `dex_fee`, `dex_fee_burn` | see item 2.2 | see item 2.2 | rational text (item 3) |
> | `secret` | the maker's secret | the taker's own secret (the funding's immediate-refund secret) | exactly 32 bytes |
> | `secret_hash` | hash of that secret | hash of that secret | 20 bytes (algorithm `1`) or 32 bytes (algorithm `2`) |
> | `secret_hash_algo` | algorithm code | algorithm code | integer: `1` = RIPEMD-160 of SHA-256, `2` = SHA-256; no other value is valid |
> | `p2p_privkey` | own per-swap peer-to-peer key | same | exactly 32 bytes; 32 zero bytes when the swap has no own per-swap key |
> | `lock_duration` | negotiated lock duration | same | integer seconds |
> | `maker_coin_confs`, `taker_coin_confs` | confirmation settings | same | integer |
> | `maker_coin_nota`, `taker_coin_nota` | notarisation settings | same | integer `0`/`1` |
> | `other_p2p_pub` | the taker's peer-to-peer key | the maker's peer-to-peer key | 33-byte compressed secp256k1 point |
> | `swap_version` | negotiated protocol version ([chapter 13](13-swap-version-negotiation.md)) | same | integer; `2` in the lab record |
>
> 2.1. *What a resume uses.* On resume the reference rebuilds the machine
> from the coins, the identifier, the start time, the lock duration, the
> three amount columns `maker_volume`, `taker_volume` and `premium`, the
> secret, the algorithm code, the four confirmation columns, the own
> peer-to-peer key, the counterparty's peer-to-peer key and
> `swap_version`. It does not use `secret_hash`: it hashes the stored
> secret again with the stored algorithm. A wrong algorithm code
> therefore gives a different secret hash than the one the payments were
> built with.
>
> 2.2. *The dex-fee columns.* `dex_fee` holds the part paid to the fee
> recipient (without the burn part) and `dex_fee_burn` the burn part of
> the fee descriptor of
> [chapter 16](16-swap-v2-pre-burn-output.md), as computed when the row
> was written; `dex_fee_burn` is `0` when the descriptor has no burn part
> (the standard form and the no-fee case), and both are `0` in the no-fee
> case. The maker writes the estimate made before it knows the taker's
> public key, so a maker row can show a fee for a swap whose real fee is
> waived (chapter 16 R12A). A resume does not use either column: each
> step that needs the fee recomputes it from the amounts and the public
> keys. The version-two swap-status answer returns `dex_fee` and does not
> return `dex_fee_burn`.
>
> **3. Number encodings.** Three encodings occur, each in its own place.
>
> | Where | Encoding | Examples |
> | --- | --- | --- |
> | The five amount columns of item 2 | *Rational text*: the numerator, a slash and the denominator, in lowest terms, the denominator positive; only the numerator when the denominator is 1; a minus sign, if any, before the numerator. Never a decimal point. | `1/777`, `1`, `0` |
> | The trade-fee `amount` inside events (item 4) | Decimal string, as the arbitrary-precision decimal type of the workspace prints it | `0.00000274` |
> | Amounts in the browser record (item 5) | The serialised rational: a two-element array of numerator and denominator, each a two-element array of a sign (`-1`, `0` or `1`) and an array of base-2³² digits, least significant first | `[[1,[1]],[1,[777]]]`; zero is `[[0,[]],[1,[1]]]` |
>
> The workspace's JSON number reader accepts a decimal string, the
> serialised rational and an object with string members `numer` and
> `denom`; it does not accept rational text. A rational-text column read
> through it fails for every non-integer value — the failure the lab run
> saw on `dex_fee` (`1/777`). The swap-status answers expose each amount
> as an object with members `decimal`, `rational` (the serialised
> rational) and `fraction` (`numer` and `denom` as strings); that is an
> answer shape, not a stored one.
>
> **4. The event array.** `events_json` (and the `events` member of the
> browser record) is a JSON array in event order. Each element is an
> object with the member `event_type`, the event name, and the member
> `event_data`, an object holding the event's members. `Completed` has no
> `event_data` member. The event names are those of R22 and R36. Shapes
> that recur:
>
> - *transaction*: `{"tx_hex": <hex>, "tx_hash": <hex>}` — the signed
>   transaction bytes and its identifier, lowercase hex without a prefix.
>   A resuming node parses the transaction from `tx_hex`.
> - *preimage*: `{"preimage": <hex>, "signature": <hex>}`.
> - *trade fee*: `{"coin": <ticker>, "amount": <decimal string>,
>   "paid_from_trading_vol": <bool>}`; a missing
>   `paid_from_trading_vol` reads as `false`.
> - *maker negotiation data*: `taker_payment_locktime`,
>   `taker_funding_locktime` (integers), `maker_coin_htlc_pub_from_taker`,
>   `taker_coin_htlc_pub_from_taker`, `taker_secret_hash` (hex), and
>   `maker_coin_swap_contract`, `taker_coin_swap_contract` (hex or
>   `null`).
> - *taker negotiation data*: `maker_payment_locktime` (integer),
>   `maker_secret_hash` (hex), `taker_coin_maker_address` (the maker's
>   taker-coin address as text), `maker_coin_htlc_pub_from_maker`,
>   `taker_coin_htlc_pub_from_maker` (hex), and
>   `maker_coin_swap_contract`, `taker_coin_swap_contract` (hex or
>   `null`).
> - *start blocks*: `maker_coin_start_block`, `taker_coin_start_block`
>   (integers).
> - *reason*: the discriminant of the vocabulary named in the tables. A
>   reason without a value is stored as the bare string of its
>   discriminant; a reason with a value as a one-member object whose key
>   is the discriminant (`{"<discriminant>": <value>}`).
>
> Maker events (`event_data` members):
>
> | `event_type` | Members |
> | --- | --- |
> | `Initialized` | start blocks; `maker_payment_trade_fee`, `taker_payment_spend_trade_fee` (trade fee) |
> | `WaitingForTakerFunding` | start blocks; `negotiation_data` (maker); `maker_payment_trade_fee` (trade fee) |
> | `TakerFundingReceived` | start blocks; `negotiation_data`; `taker_funding` (transaction); `maker_payment_trade_fee` |
> | `MakerPaymentSentFundingSpendGenerated` | start blocks; `negotiation_data`; `maker_payment`, `taker_funding` (transaction); `funding_spend_preimage` (preimage) |
> | `MakerPaymentRefundRequired` | start blocks; `negotiation_data`; `maker_payment` (transaction); `reason` (maker refund reason) |
> | `MakerPaymentRefunded` | `maker_payment`, `maker_payment_refund` (transaction); `reason` (maker refund reason) |
> | `TakerPaymentReceived` | start blocks; `negotiation_data`; `maker_payment`, `taker_payment` (transaction) |
> | `TakerPaymentReceivedAndPreimageValidationSkipped` | as `TakerPaymentReceived` |
> | `TakerPaymentSpent` | start blocks; `maker_payment`, `taker_payment`, `taker_payment_spend` (transaction); `negotiation_data` |
> | `Aborted` | `reason` (maker abort reason) |
> | `Completed` | none |
>
> Taker events (`event_data` members):
>
> | `event_type` | Members |
> | --- | --- |
> | `Initialized` | start blocks; `taker_payment_fee`, `maker_payment_spend_fee` (trade fee) |
> | `Negotiated` | start blocks; `negotiation_data` (taker); `taker_payment_fee`, `maker_payment_spend_fee` |
> | `TakerFundingSent` | start blocks; `negotiation_data`; `taker_funding` (transaction) |
> | `TakerFundingRefundRequired` | start blocks; `negotiation_data`; `taker_funding` (transaction); `reason` (funding refund reason) |
> | `MakerPaymentAndFundingSpendPreimgReceived` | start blocks; `negotiation_data`; `taker_funding`, `maker_payment` (transaction); `funding_spend_preimage` (preimage) |
> | `MakerPaymentConfirmed` | as `MakerPaymentAndFundingSpendPreimgReceived` |
> | `TakerPaymentSent` | start blocks; `taker_payment`, `maker_payment` (transaction); `negotiation_data` |
> | `TakerPaymentSentAndPreimageSendingSkipped` | as `TakerPaymentSent` |
> | `TakerPaymentRefundRequired` | `taker_payment` (transaction); `negotiation_data`; `reason` (payment refund reason) |
> | `TakerPaymentSpent` | start blocks; `maker_payment`, `taker_payment`, `taker_payment_spend` (transaction); `negotiation_data` |
> | `MakerPaymentSpent` | start blocks; `maker_payment`, `taker_payment`, `taker_payment_spend`, `maker_payment_spend` (transaction); `negotiation_data` |
> | `TakerFundingRefunded` | `funding_tx`, `funding_tx_refund` (transaction); `reason` (funding refund reason) |
> | `TakerPaymentRefunded` | `taker_payment`, `taker_payment_refund` (transaction); `reason` (payment refund reason) |
> | `Aborted` | `reason` (taker abort reason) |
> | `Completed` | none |
>
> Reason vocabularies. The meanings are the ones R22 and R36 give in
> words, in the same order; "text" is a free-text string, "integer" an
> unsigned integer, "secret" the 32-byte secret in hex.
>
> | Vocabulary | Discriminants (value) |
> | --- | --- |
> | maker abort reason | `FailedToGetMakerCoinBlock`, `FailedToGetTakerCoinBlock`, `FailedToGetMakerPaymentFee`, `FailedToGetTakerPaymentSpendFee`, `BalanceCheckFailure`, `DidNotReceiveTakerNegotiation`, `TakerAbortedNegotiation` (text each); `ReceivedInvalidTakerNegotiation` (none); `TooLargeStartedAtDiff`, `TakerProvidedInvalidFundingLocktime`, `TakerProvidedInvalidPaymentLocktime` (integer each); `FailedToParsePubkey`, `DidNotReceiveTakerFundingInfo`, `FailedToParseTakerFunding`, `TakerFundingValidationFailed`, `FailedToGenerateFundingSpend`, `FailedToSendMakerPayment`, `MakerPaymentRefundFailed` (text each) |
> | maker refund reason | `DidNotGetTakerPayment`, `FailedToParseTakerPayment`, `TakerPaymentNotConfirmedInTime`, `DidNotGetTakerPaymentSpendPreimage`, `TakerPaymentSpendPreimageIsNotValid`, `TakerPaymentSpendNotConfirmedInTime`, `FailedToParseTakerPreimage`, `FailedToParseTakerSignature`, `TakerPaymentSpendBroadcastFailed` (text each); `TakerFundingNotSpentInTime`, `TakerFundingReclaimedTimelock` (none); `TakerFundingReclaimedSecret` (secret); `ErrorOnTakerFundingSpendSearch` (text) |
> | taker abort reason | `FailedToGetMakerCoinBlock`, `FailedToGetTakerCoinBlock`, `FailedToGetTakerPaymentFee`, `FailedToGetMakerPaymentSpendFee`, `BalanceCheckFailure`, `DidNotReceiveMakerNegotiation` (text each); `TooLargeStartedAtDiff` (integer); `FailedToParsePubkey`, `FailedToParseAddress` (text); `MakerProvidedInvalidLocktime`, `SecretHashUnexpectedLen` (integer); `DidNotReceiveMakerNegotiated`, `MakerDidNotNegotiate`, `FailedToSendTakerFunding`, `CouldNotExtractSecret`, `FailedToSpendMakerPayment`, `TakerFundingRefundFailed`, `TakerPaymentRefundFailed` (text each) |
> | funding refund reason | `DidNotReceiveMakerPayment`, `FailedToParseFundingSpendPreimg`, `FailedToParseFundingSpendSig`, `FailedToSendTakerPayment`, `MakerPaymentValidationFailed`, `FundingSpendPreimageValidationFailed`, `FailedToParseMakerPayment`, `MakerPaymentNotConfirmedInTime` (text each) |
> | payment refund reason | `MakerPaymentNotConfirmedInTime`, `MakerPaymentSpendNotConfirmedInTime`, `FailedToGenerateSpendPreimage`, `MakerDidNotSpendInTime` (text each) |
>
> **5. The browser record.** The `saved_swap` member is one JSON object
> with the members `maker_coin`, `maker_volume`, `started_at`,
> `lock_duration`, `taker_coin`, `taker_volume`, `taker_premium`,
> `dex_fee_amount`, `dex_fee_burn`, `secret_hash_algo`, `conf_settings`
> (an object with `maker_coin_confs`, `maker_coin_nota`,
> `taker_coin_confs`, `taker_coin_nota`), `uuid`, `p2p_keypair`,
> `events` and `swap_version`, plus, for a maker, `maker_secret`,
> `maker_secret_hash` and `taker_p2p_pub`, and for a taker,
> `taker_secret`, `taker_secret_hash` and `maker_p2p_pub`. The amounts use
> the serialised rational of item 3; the secret and the secret hash are
> lowercase hex; `secret_hash_algo` is the name `DHASH160` or `SHA256`
> (not the integer of the native column); `p2p_keypair` is an array of the
> 32 key bytes as numbers, or `null`; the counterparty's peer-to-peer key
> is an array of its 33 bytes as numbers; a missing `swap_version` reads
> as `1`.
>
> **6. What else a resumed swap needs from the stored state.**
>
> 1. *Own HTLC keys are not stored.* Each role derives its own per-coin
>    HTLC key again from the activated coin's key and the swap's unique
>    data: for the maker its secret hash, for the taker the 16 bytes of
>    the swap identifier (chapter 15 R36). The resuming node must
>    therefore run with the same wallet secret, and with the same
>    hierarchical-deterministic account and address activated for both
>    coins, as the node that started the swap (R7 already waits for both
>    coins).
> 2. *The counterparty's keys and address* come from the stored
>    negotiation data and are parsed with the coin of the field: both HTLC
>    keys with that coin's public-key parser, the taker's stored maker
>    address with the taker coin's address parser. A value that does not
>    parse refuses the resume (R9, fifth case).
> 3. *Swap-contract members* of the stored negotiation data are written
>    but not read back at either row: a resumed machine takes the contract
>    addresses it needs from the coins' configuration. A resuming node
>    does not need them, and must still accept them.
> 4. *Secrets.* The maker's own secret and the taker's own secret are in
>    the row. The maker's secret, which the taker needs for its claim, is
>    not stored apart: the taker extracts it again from the spend of its
>    taker payment, which is stored in `TakerPaymentSpent`.
> 5. *Version markers.* `swap_type` selects the role and the protocol;
>    `swap_version` the negotiated version. A legacy row
>    (`swap_type` `0`) can carry a null `swap_version` (chapter 51
>    §51.10A item 1); a version-two row never does.
> 6. *Unknown content.* The reference reader of both rows ignores a member
>    it does not know inside `event_data` and inside the browser record,
>    and refuses the whole record when the array holds an event name it
>    does not know or a reason discriminant it does not know.
>
> **7. Requirements on this project.** A node of this project that resumes
> a version-two swap from a database written by a reference node:
>
> 1. MUST read the five amount columns as rational text, and MUST write
>    them as rational text. It MAY also accept a plain decimal in those
>    columns for rows that earlier builds of this project wrote.
> 2. MUST read `secret_hash_algo` `1` as RIPEMD-160 of SHA-256 and `2` as
>    SHA-256, MUST refuse any other value with the parse failure of R9
>    (fifth case), and MUST write the same codes.
> 3. MUST read and write each event as an object with `event_type` and
>    `event_data`, under the event names of R22 and R36.
> 4. MUST read and write the member shapes of item 4 (transaction,
>    preimage, trade fee, both negotiation-data forms, reasons) under the
>    member names given there.
> 5. MUST read the five reason vocabularies of item 4 in their own event
>    members. A record whose last event is a refund-required event carries
>    a refund reason; such a swap has committed funds, and a reader that
>    refuses the reason leaves those funds without the automatic refund.
> 6. MUST refuse, with the parse failure of R9 (fifth case), a `secret`
>    or `p2p_privkey` column that is not exactly 32 bytes and an
>    `other_p2p_pub` that is not a valid 33-byte point, and MUST NOT
>    shorten, pad or zero-fill such a value. It MUST read 32 zero bytes in
>    `p2p_privkey` as "no own key" and MUST write 32 zero bytes for that
>    case.
> 7. MUST append each new event in the shape of item 4 to the array it
>    read, so that one record never mixes two event shapes. It MAY add
>    members inside `event_data` that the reference does not know. It
>    MUST NOT write an event name or a reason discriminant outside the
>    vocabularies of item 4 into a record that a reference node may read
>    again, or that node can no longer load the swap (item 6.6).
> 8. MUST read the swap-status columns with the same rules, so that the
>    swap-status answers of a resumed swap work.
>
> **8. Where this project's tree differs today (origin `dev`, as of
> 2026-12-22).** Read from this repository's own code; each item is a
> mismatch the requirements of item 7 remove.
>
> 1. The native reader of a version-two row hands the five amount columns
>    to the JSON number reader of item 3, which refuses rational text; the
>    native writer stores each amount as a decimal, which the reference
>    reader refuses and which loses the exact value of a fee such as
>    `1/777`. This is the first error of the lab run.
> 2. The native writer stores the algorithm code as `0` for RIPEMD-160 of
>    SHA-256 and `1` for SHA-256, and the reader reads `1` as SHA-256 and
>    any other value as RIPEMD-160 of SHA-256. A reference row of a UTXO
>    pair (code `1`) is therefore read as SHA-256, and a reference row of
>    an EVM pair (code `2`) as RIPEMD-160 of SHA-256; a row this project
>    writes (code `0`) is refused by the reference.
> 3. The event types carry no tag and content setting, so an event is
>    read and written as a one-member object keyed by its name; a
>    reference event is refused at its first member. This is the second
>    error of the lab run (V4 recorded the shape difference).
> 4. Two event names differ (V4): the maker's preimage-skipping received
>    event and the taker's preimage-skipping sent event lack the
>    conjunction of the reference names.
> 5. Every transaction member is a bare hex string instead of the
>    transaction object.
> 6. The four trade-fee members are bare numbers instead of the trade-fee
>    object; the two defaulted members this project added to the
>    `Initialized` events (the headroom and the reservable part, V5) stand
>    in for the `coin` and `paid_from_trading_vol` members the reference
>    stores. V5 resolved the reservation, not the stored shape.
> 7. The negotiation-data member names differ: the maker form names the
>    taker's two HTLC keys without the `_from_taker` suffix, and the taker
>    form names the maker's two HTLC keys without the `_from_maker` suffix
>    and the maker's address `taker_coin_address`.
> 8. One shared abort vocabulary is used in every reason member, in place
>    of the five reference vocabularies; it lacks, among others, every
>    unit and secret-carrying maker refund reason. The status notes of
>    this chapter that name the `InternalError` discriminant refer to that
>    shared vocabulary, which no reference vocabulary contains.
> 9. The taker's `MakerPaymentSpent` event lacks the `maker_payment` and
>    `taker_payment_spend` members, which the reference requires.
> 10. The native writer stores an empty `p2p_privkey` when the swap has
>     no own key, where the reference requires 32 bytes; the native reader
>     copies at most 32 bytes of `secret` into a zero-filled value instead
>     of refusing a wrong width.
>
> No version-two swap starts in this project today (the status note of
> 2026-11-27 after R18), so the only version-two rows in the field are
> rows that reference nodes wrote. The correction therefore needs no
> migration of rows this project wrote.
>
> **Code-quality finding (informative; this repository's own code).** The
> reader of the version-two swap-status answer parses the four amount
> columns it selects as decimals, while its own comment says the columns
> hold fractions; it fails on the same `1/777` value. Proposed fix: one
> rational-text reader shared by the resume path and the status path
> (item 7.1, 7.8).

> *Status note (2026-12-22, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-22). What this project builds of §52.10A item 7.*
>
> 1. *Built.* Items 7.1 to 7.6 and 7.8, and item 7.7 with the change of
>    item 3 below, in the native build. The browser storage stays a stub
>    (D7).
> 2. *Every version is read.* Besides the reference forms, the reader
>    takes this project's older forms: a decimal in an amount column;
>    algorithm code `0`; an empty `p2p_privkey`, read as "no own key";
>    the event as a one-member object keyed by its name; a transaction as
>    bare hex; a trade fee as a bare number, read with the coin that pays
>    the fee (the platform of the leg's coin) and `paid_from_trading_vol`
>    `false`; the older member names and the two older event names.
> 3. *The newest version is written.* The writer uses the forms of items
>    2 to 4 and adds this project's own parts: the reason `InternalError`,
>    which no reference vocabulary has, and two members of the
>    `Initialized` events (the headroom and the reservable part of a
>    fee). The last sentence of item 7.7 does not hold here: a record this
>    project writes need not stay readable by a reference node, since the
>    move is one way. At the next append the whole event array is written
>    in the newest form; the row's other columns stay as they were.
> 4. *Secret-hash check.* Before a resume the stored secret is hashed with
>    the stored code read as item 2 gives it. When the result is not the
>    stored `secret_hash`, the code is read in this project's older
>    meaning: `0` RIPEMD-160 of SHA-256, `1` SHA-256. When neither matches,
>    or the code has neither meaning, the resume is refused with the parse
>    failure of R9 (fifth case). A reference row always matches the first
>    meaning, so the check never refuses one. The older meaning is
>    deprecated and is to be removed in a coming version. In T28, "neither
>    `1` nor `2`" reads accordingly: also not `0` with a matching hash.
> 5. *Reservation of a resumed reference swap.* The headroom is 0; the
>    reservable part of a fee is 0 when `paid_from_trading_vol` is true,
>    and the fee's amount otherwise.
> 6. *A secret in a reason.* The value of `TakerFundingReclaimedSecret` is
>    shown in the status answers as stored; it is public on chain after
>    that refund. No log line prints it.
> 7. *Status answers.* The `decimal` member of an amount is cut at the
>    coin's decimals, as for every other amount of these answers;
>    `rational` and `fraction` are exact. The event stream of a swap
>    carries the events in the written form of item 3.
> 8. *Known limits.* An older record of this project whose taker event
>    `MakerPaymentSpent` lacks `maker_payment` and `taker_payment_spend`
>    is rewritten without them. This project's writer of a new row, which
>    runs only when a swap starts here, stores `dex_fee` and
>    `dex_fee_burn` as `0`, unlike item 2.2.
>
> Test row T31.

> *Pointer (2026-12-23, KDF Spec Reader; passed the KDF Dirty Gate on
> 2026-12-23, measure 0.03; attestation in chapter 15 §15.18).*
> How the stored and negotiated secret hashes of item 2 (code `1`,
> 20 bytes; code `2`, 32 bytes) enter the version-two UTXO scripts, and
> how a secret is found again from them, is recorded in
> [chapter 15](15-swap-v2-utxo-path.md) in the status notes after R6 and
> R30. A resumed UTXO-to-UTXO record carries code `1`, so the code fix of
> item 8.2 has to land together with the builder fix those notes propose.

> **Status note (2027-01-02, Reloaded-original, clean side; maintainer's
> decisions of 2027-01-02).** *The maker's sent address.* The maker
> negotiation data of item 4 gains one member in this project:
> `taker_coin_maker_address`, the maker's taker-coin address as text,
> exactly as the maker sent it in its negotiation (R25 check 7). It has
> the name the taker negotiation data of item 4 uses for the same value.
> This note refines item 3 of the status note of that date after R25. No
> existing sentence is changed.
>
> 1. *Written.* The maker's first state writes the member with the value
>    it sends. A member without a value is left out.
> 2. *Used.* Where the maker checks the taker's payment-spend preimage,
>    spends the taker payment, or sends its claim again, it maps the
>    stored value with the taker coin as the taker does (item 1 of the
>    status note after R25), so both sides use the same address. With
>    the `Standard` dex fee the payout the maker appends goes to that
>    address as well (code reading). After a change of the address
>    format, the claimed amount is at the address in the format that was
>    sent, which the balance of the coin in its new format does not
>    show.
> 3. *Fallback.* A record without the member, written before this note
>    or by a reference node, or one with a value the coin refuses, uses
>    the maker's current address, as before. Neither ends the swap.
> 4. *What it covers.* A restart between the negotiation and the claim
>    with the coin's address format changed in the coins file (legacy
>    P2PKH or segwit P2WPKH, the same key); an activation request cannot
>    switch the format. A restart with another enabled HD address
>    changes the maker's HTLC key as well (code reading), so the stored
>    address alone does not make that swap claimable; a separate item
>    handles the key.
> 5. *Shown.* The member appears in the maker's events in the status
>    answers and the event stream. A node before this note ignores it
>    when reading.
>
> The reference was not checked for this note. Tests: the module
> `v2_maker_stored_address_tests` of `mm2_main/src/lp_swap/`.

## 52.11 Invariants

| Invariant                                                                     | Bound by      |
| ------------------------------------------------------------------------------ | ------------- |
| The version-two machines run the chapter-14 storable runtime; the legacy ones do not | R1, chapter 51 R1 |
| Exactly one event per state entry; no state emits two, no event has two sources | R2           |
| A state's effects run before the event that records them is persisted          | R3, R4        |
| The resume map is the identity; every state tolerates full replay              | R4, R8        |
| Resume refuses on an empty log, a terminal event, or unparseable stored data   | R9            |
| One runner per swap identifier, in a namespace shared with the legacy protocol | R6            |
| Clock-agreement tolerance is exactly 60 seconds and equals the legacy value    | R14, chapter 51 R12 |
| Three-tier locktime ladder: taker payment < maker payment < taker funding      | R11, R15, R24 |
| The maker learns of the taker payment from the chain, not from a message       | R18, R50      |
| Maker defaults to visibility; taker defaults to confirmation; exactly one taker confirmation wait happens | R20, R30 |
| Both refusal signals are transmitted, once, on seven conditions each           | R37–R39, R41  |
| A refusal is never answered with a refusal                                     | R40           |
| Refusal is broadcast before the terminal event is persisted                    | R42           |
| No refusal message exists after the negotiation phase                          | R43           |
| The terminal abort event does not imply that no funds were committed           | R21, R32, R44 |
| No counterparty penalty and no terminal status broadcast exist in version two  | R45, R46      |
| Signed envelope, pinned sender, identifier cross-check, inbox scoped to the run | R47, R48     |
| Single-slot take-on-read inbox makes repeated broadcast idempotent             | R49           |
| Every receive budget is a duration plus a fixed 90-second grace                | R51           |
| Chain-observed stages repeat their broadcast until the state exits, not until a reply | R52     |
| Reservation lives in the version-two ledger, released unconditionally on every exit | R57–R60   |
| The self-excluding reservation total reads both the legacy registry and the version-two ledger | R61 |
| Both roles reserve the fee headroom to claim the incoming payment, in the same amount the legacy protocol does | R64, chapter 51 R54, R55 |
| A role's send-fee reservation is filed by the fee's own coin, never assumed to be the trading coin | R58, R62 |
| Public-key width is coin-family-determined, never protocol-fixed               | R66, R67      |
| Counterparty key bytes are length-checked and can never abort the process      | R68           |
| Chapter 51's ed25519 padding convention has no version-two counterpart         | R69           |
| Secret hashes are 20 or 32 bytes and both roles check                          | R70, R71      |
| The machines and the wire schema are identical across lineages and netids      | R74, R75, R77 |

## 52.12 Tests

**T1.** *Resume map identity and totality.* For each role, every
non-terminal event type in R22 / R36 maps to the identically-named state
and every terminal event refuses resume; the set of event types the
persisted-log parser accepts equals the set in the resume map; and an
empty log and an unparseable stored transaction each produce their own
distinct recreation failure.

**T2.** *Replay safety of every state.* For each role, re-entering each
non-terminal state after its effect has already taken place — the
payment already broadcast, the funding already spent, the spend already
on chain — completes without producing a second transaction and without
failing on an elapsed deadline.

> **Status note (2026-12-30, Reloaded-original, clean side).** *The two
> sends saved first (the status note of 2026-12-30 after R44).* For a
> taker at `Negotiated` and a maker at `TakerFundingReceived`, on standard
> UTXO coins:
>
> 1. the signed bytes are saved before any broadcast, and a save that
>    fails broadcasts nothing;
> 2. a re-entry after the save and before the broadcast broadcasts the
>    saved bytes and signs nothing;
> 3. a re-entry after the broadcast and before the state's event counts
>    the saved transaction as sent and signs nothing;
> 4. a saved transaction the backend does not take aborts with the
>    state's existing reason, and a file that cannot be read ends the run
>    without an event;
> 5. a record of the reference at either state resumes with nothing
>    saved, and a save leaves the row and its events unchanged.

**T3.** *Refusal on each of the seven maker conditions.* Seven
maker-side tests, one per row of R38, drive the maker into that
condition and assert that a negative acknowledgement is broadcast
exactly once, that the terminal abort event is persisted after the
broadcast with the matching reason discriminant, and that no repeat loop
was created for the refusal.

**T4.** *Refusal on each of the seven taker conditions.* Seven
taker-side tests, one per row of R39, with the same assertions for the
abort action.

**T5.** *A refusal is not answered with a refusal.* A maker given a
taker abort action, and a taker given a negative acknowledgement, each
terminate without transmitting anything.

**T6.** *Counterparty honours each refusal.* A taker driven to the
acknowledgement wait and given a negative value terminates immediately
with the maker-declined reason, preserving the maker's supplied reason
string and also tolerating its absence; the same taker given no
acknowledgement at all terminates only after the full one-hundred-and-
eighty-second budget of R51 has elapsed — distinguishing the timeout
path from the refusal path by elapsed time. The symmetric pair of tests
covers the maker receiving the taker's abort action.

**T7.** *Clock-skew boundary.* Negotiation succeeds at a 60-second
start-time difference and both refuses and aborts at 61 seconds, on both
roles, and the boundary value is the same one the legacy tests assert.

**T8.** *Locktime ladder.* A maker refuses a taker reply whose funding
locktime is anything other than three lock durations and whose payment
locktime is anything other than one; a taker refuses a maker negotiation
whose payment locktime is anything other than two; and a legacy-shaped
locktime pair is refused by both roles.

**T9.** *Preimage receive budget is a duration.* The maker's wait for
the taker payment-spend preimage times out within one hundred and eighty
seconds of entering the state, for a swap whose lock duration and start
time place the ⅔ deadline far in the future, and the timeout routes to
the refund state with the preimage-not-received reason.

**T10.** *Exactly one taker confirmation wait.* Under the default
policy the taker waits for the maker payment's confirmations before the
funding spend and not after; under the non-default policy it waits after
and not before; in both cases the swap reaches the same next state and
the wait happens exactly once.

**T11.** *Propagation gate.* For each role, a counterparty transaction
that is invisible for the whole thirty-second window causes exactly one
re-broadcast attempt and then the bound failure transition; a
transaction that becomes visible within the window proceeds; and under
the maker's stricter policy a configured confirmation count of zero
remains zero while any higher value is capped to one.

> **Status note (2026-12-30, Reloaded-original, clean side).** *The gate
> of both roles (the status note of 2026-12-30 after R20).* On a clock
> that the test drives:
>
> 1. the window is thirty seconds at one-second resolution, and slow
>    reads do not lengthen it;
> 2. a transaction seen at once passes with no re-broadcast, and one seen
>    after the re-broadcast passes;
> 3. a transaction never seen fails after exactly one re-broadcast, and a
>    failed read counts as a miss;
> 4. a re-broadcast answered as a transaction the backend already has
>    passes, and a failed re-broadcast does not end the gate;
> 5. the gate reads the coin by the transaction's identifier and
>    re-broadcasts the bytes the node holds;
> 6. the maker applies it to the taker funding before its payment, and
>    the taker to the maker payment before the funding spend, with the
>    transitions of items 1 and 2 of that note.
>
> Item 6 is checked on the state source, as the two machines are not
> built in a unit test. The capping of the stricter policy is covered as
> before.

> *Pointer (2026-12-31, Reloaded-original, clean side).* To the reason
> given for item 6 of the note above: the two machines can be built and
> run up to the gate in a unit test. What keeps item 6 on the state
> source is the gate's clock: at both call sites the gate runs on the
> node's clock, which a test cannot drive without a change to the node's
> code, so a test of the order would wait the whole window of R20.

**T12.** *Reservation released on pre-commitment failure.* A swap driven
to the terminal abort state from any pre-commitment state, for both
roles, contributes zero to the reserved total for both coins immediately
after termination, in the same process and without a restart.

**T13.** *Reservation held and then released at commitment.* The maker
contributes exactly the amounts of R58 between its initialisation event
and its payment event and zero afterwards; the taker likewise between
its initialisation event and its funding event.

**T13a.** *Fee headroom, both families and both protocols.* For a spend
fee reported as payable out of the trading volume the reserved headroom
is zero, and for one that is not it is the whole fee amount — and for
each of the two, the version-two reservation and the legacy reservation
of chapter 51 R54 / R55 contribute the identical amount to the total.
The headroom is visible to the self-excluding total of R61 for another
swap's identifier and invisible for its own; reserving twice for one
swap reserves once; committing the volume entry from a shared bucket
leaves the headroom standing; and termination clears the bucket even
when it is neither of the swap's coins.

**T13b.** *Send-fee entry is filed by its own coin, not the trading
coin.* For each role, a sender-fee descriptor whose coin differs from
the trading coin — the platform-ticker case a token trading coin
produces — contributes its reservable amount to the fee's own coin's
total and not to the trading coin's total beyond the volume itself; the
two entries release together at the same event; re-applying the
initialisation event does not double-reserve either; and a descriptor
whose coin equals the trading coin, nested in the same bucket as the
volume entry under the shape R58 forbids, is shown to be invisible to
every total.

**T14.** *The self-excluding total sees version-two reservations.* With
one live version-two swap holding a reservation, the self-excluding
total computed for a *different* swap identifier includes that
reservation, and a second swap start that would exceed the remaining
balance is rejected. The same test computed for the holding swap's own
identifier excludes it, so a swap never blocks itself.

**T15.** *Reconstruction on resume.* Resuming at each of the events
listed in R63 re-creates the volume entry exactly once; resuming at any
other event creates none; and resuming twice does not duplicate an
entry. The fee-headroom entry is re-created at every resumed event but
the incoming-payment spend, including events whose own payload does not
carry the amount, which the resume path recovers from the persisted
initialisation event.

**T16.** *Key-width acceptance and rejection.* A UTXO-side field of 33
bytes and an EVM-side field of 64 bytes are both accepted in the same
cross-family negotiation; a field of any other length for either family
is rejected as a typed parse failure that produces a refusal and a
terminal abort; and the rejection path completes without terminating the
process. The EVM case MUST be asserted explicitly, including at least
one length shorter and one longer than the accepted width.

**T17.** *Secret-hash width, both directions.* A maker secret hash of 20
and of 32 bytes is accepted by the taker and any other length refused; a
taker secret hash of 20 and of 32 bytes is accepted by the maker and any
other length refused.

**T18.** *Sender pinning and identifier cross-check.* A correctly signed
message from a key other than the pinned counterparty key leaves every
inbox slot unchanged; so does a correctly signed message from the right
key whose carried swap identifier does not match the topic; so does any
message for a swap with no inbox.

**T19.** *Inbox overwrite and take-on-read.* Two successive messages of
one kind leave only the later payload readable, and reading a slot twice
yields the payload then nothing.

**T20.** *Dead message kind is tolerated.* A well-formed taker-payment-
information message delivered to either role is stored, is never
awaited, and causes no state change and no protocol-violation error.

**T21.** *Broadcast lifetimes.* The three negotiation-phase repeats stop
when their reply arrives; the funding-information repeat stops when the
maker payment arrives; and the maker-payment-information and
payment-spend-preimage repeats stop when their emitting state exits,
including when it exits into a refund state.

> **Status note (2026-12-31, Reloaded-original, clean side).** *The
> faster repeats (the status note of 2026-12-31 after R52).* The
> funding-information and payment-spend-preimage repeats broadcast at 0,
> 30, 60, 90, 120, 150 and 180 seconds and then every 600 seconds, on a
> clock the test controls; a receiver that misses the first broadcast
> gets the next one within the maker's budget of 180 seconds. Both
> repeats stop when their handle is dropped, as before. The maker's
> repeats keep the interval of 600 seconds.

**T22.** *Abort after commitment is distinguishable.* A maker whose
refund broadcast fails, and a taker whose maker-payment spend fails,
each terminate with the abort event carrying the reason discriminant
that identifies the post-commitment cause, and the preceding events in
the log show the payment on chain.

**T23.** *Reference-version and netid equivalence.* The state sets,
event sets, resume maps, acceptance checks, refusal conditions, budgets
and gates asserted by T1–T22 hold identically when the swap is
configured for netid `8762` and for netid `6133`, and the encoded bytes
of every message kind are identical to those produced against the
`v2.6.0-beta` schema (R74, R75, R77).

**T24.** *A state that fails while the node is stopping (the status note
of 2026-12-15 after R9).* For a maker and for a taker:

1. a transition to `Aborted` while the node is stopping is not stored,
   the machine's own handling of it does not run, and the run ends with
   the swap unfinished;
2. a transition to a success state while the node is stopping is stored
   and the run ends without running that state; a transition to
   `Completed` or to a refunded state is stored and the swap finishes;
3. nothing changes while the node is not stopping;
4. a failed send of the maker payment and of the taker funding while the
   node is stopping is stored as an abort when its error has no marker,
   and not stored when it has the marker;
5. the shared state-machine runtime answers each of the three outcomes
   (store and go on, store and end, do not store and end) with its own
   test storage.

**T25.** *(passed the KDF Dirty Gate with §52.10A on 2026-12-22.)* *A reference record resumes.*
A fixture database holding one maker row and one taker row in the form
of §52.10A items 2–4 — rational-text amounts including a non-integer
dex fee, algorithm code `1`, 32 zero bytes of own peer-to-peer key,
events in the `event_type`/`event_data` form with transaction and
trade-fee objects — is read into both role machines without error, and
each resumes at the state named by its last event (R8). A second
fixture with algorithm code `2` resumes with SHA-256 as its algorithm.

**T26.** *(passed the KDF Dirty Gate with §52.10A on 2026-12-22.)* *Every reference event and
reason reads.* Each maker and taker event of §52.10A item 4, and each
discriminant of the five reason vocabularies in its own event member,
reads from the reference JSON form; an unknown member inside
`event_data` is ignored.

**T27.** *(passed the KDF Dirty Gate with §52.10A on 2026-12-22.)* *Appends keep the reference
form.* After a resume from the T25 fixture, every event the node
appends has the shape of §52.10A item 4, the array holds one shape only,
and the amount columns and the algorithm code are written as §52.10A
items 2 and 3 require.

**T28.** *(passed the KDF Dirty Gate with §52.10A on 2026-12-22.)* *Wrong widths refuse.* A row
whose `secret` or `p2p_privkey` is not 32 bytes, whose `other_p2p_pub`
is not a valid point, or whose algorithm code is neither `1` nor `2`,
refuses the resume with the parse failure of R9 (fifth case), records no
event and takes no reservation.

**T29.** *(passed the KDF Dirty Gate with §52.10A on 2026-12-22.)* *Status of a reference record.*
The version-two swap-status answer for the T25 rows returns each amount,
including the `1/777` fee, with its `decimal`, `rational` and
`fraction` members.

**T30.** *A refund sent on one host's answer (the status note of
2026-12-22 after R34).* Over scripted nodes:

1. a single answer "not spent" of the funding search and of the taker's
   search is taken only inside the attempt's relaxing scope; a single
   answer "spent" is never taken;
2. on an EVM coin a single host that shows the payment unknown, spent or
   refunded gives no refund, and one that shows it sent or approved does;
3. the branch of the funding refund is decided before its first read,
   and the refund that reveals the taker's secret is never sent on one
   answer;
4. the maker's look at the taker payment stays strict;
5. a step makes its one more attempt only after reads undetermined for
   too few answers, and each of the three refund steps is wired for it;
6. a refund accepted after one answer writes its entry and names the
   transaction in the abort text; a failed send after one answer writes
   an `unknown` entry only with a kept transaction;
7. the entry of a failed refund send of `recover_funds_of_swap` holds
   the kept transaction;
8. the task confirms an entry only on an agreed confirmation, skips a
   swap past its window and waits for a coin that is not enabled;
9. `recovered_later` is given for a finished swap of version two that
   failed, never for one that completed, and takes an entry with
   `sent_on_one_host` only once it is confirmed;
10. `recovered_later` takes a claim only once it is confirmed, and a
    claim with a transaction hides every refund of the record;
11. the task confirms a claim only on an agreed confirmation, never on
    one host's answer, leaves a claim that was mined and failed alone,
    broadcasts no claim, keeps a window and a coin wait per check, and
    gets the swap of a recovery that sent a claim.

**T31.** *Older forms, the secret-hash check and the reservation (the
status note of 2026-12-22 after §52.10A).* A row of this project's older
form (decimal amounts, code `0`, older event form) reads, and at the next
append its events are written in the newest form with the transaction
hashes filled in from its coins, while its columns stay. Code `1` with a
RIPEMD-160 hash reads as RIPEMD-160 of SHA-256, code `1` with a SHA-256
hash as SHA-256, code `0` as RIPEMD-160 of SHA-256, code `2` as SHA-256,
and a hash that matches neither refuses. An older bare-number trade fee
reads with the platform coin of its leg. A resumed reference swap
reserves by `paid_from_trading_vol`. The value of
`TakerFundingReclaimedSecret` reads, shows in the status answer, and is
printed by no log line.

**T32.** *Volume and send fee in one bucket (the status note of
2026-12-22 after R58).* For each role, with a sender-fee descriptor whose
coin is the trading coin and whose reservable amount is not zero:
- after the initialisation event the trading coin's total is the amount
  of the role's volume entry plus that amount;
- re-applying the initialisation event, and resuming at each event of the
  R63 window, leaves the total the same;
- the removal event of R58 removes both amounts and leaves the fee
  headroom of R64 in the same bucket standing;
- with a reservable amount of zero, the total is the volume alone;
- termination removes every entry.

**T33.** *The taker's dex fee (the status note of 2026-12-22 after R58,
items 5 and 6).* For the taker:
- with a dex fee that is not zero, after the initialisation event the
  taker coin's volume entry is the taker volume plus the total dex-fee
  spend plus the premium;
- resuming at each event of the R63 window re-creates the same amount;
- for a pair to which no dex fee applies, the entry is the taker volume
  plus the premium;
- when the dex fee cannot be computed on resume, the entry is the taker
  volume plus the premium;
- the amount the balance check at initialisation requires is the volume,
  the premium, the send fee and the dex fee; when the dex fee cannot be
  computed, the required amount is an error, not a smaller amount.

> **Status note (2027-01-01, Reloaded-original, clean side).** With the
> version-two ticker exemption not applied (chapter 16, the status note
> of 2027-01-01 after R12B), a pair with KMD on netid 8762 is a pair with
> a dex fee, and this project's test of the first item uses it, for KMD
> as the taker coin and as the maker coin. The third item stands; on a
> production netid only the waiver key of chapter 16 R7 gives such a
> pair, and the tests hold no swap key equal to it, so no test covers
> the third item now.

**T34.** *The balance check at the first state (the status note of
2026-12-28 after R12).* For each role:
- another swap's reservation in the own coin, or in the coin of either
  estimate, is subtracted; the swap's own reservation is not;
- an estimate paid from the balance is checked, and one paid out of the
  trading volume counts nothing;
- a token's send fee is checked in its platform coin, and a platform
  coin short of it refuses although the token balance would cover the
  amount and the fee;
- two amounts in one coin are summed: the maker volume and both
  estimates for an ETH maker coin with an ERC20 taker coin on the same
  chain, and the two fees for two tokens on one platform;
- another swap's lock in a shared platform coin is subtracted once;
- a shortfall ends the swap with the balance-check reason.
For the taker funding of an ERC20 taker coin, an allowance below the
payment plus the dex fee is raised, and one that covers both is not
(chapter 17 §17.5.3).

> **Status note (2026-12-31, Reloaded-original, clean side).** *The start
> reads (the status note of 2026-12-31 after R12).* For each role, each of
> the two height reads and the two estimates that fails ends the swap in
> `Aborted` with its own discriminant, whose text carries the read's
> error; the record holds that one event and refuses resume; nothing is
> reserved or held afterwards, and nothing is broadcast. Each of the
> discriminants is written in the form of §52.10A item 4 and read back
> unchanged.

> **Status note (2026-12-31, Reloaded-original, clean side).** *The
> taker's send-fee estimate (the second status note of 2026-12-31 after
> R12).* A taker coin whose unspent outputs cover the volume and its
> send fee, but not the whole funding amount, ends the swap at the
> estimate with `FailedToGetTakerPaymentFee`; nothing is reserved or
> held afterwards, and nothing is broadcast. When the whole amount needs
> one input more than the volume, the stored estimate is the one for the
> whole amount, higher than the one for the volume alone.

> **Status note (2026-12-31, Reloaded-original, clean side).** *The
> premium (the note above).* With a non-zero premium, a taker coin whose
> unspent outputs cover the volume, the dex fee and the send fee, but not
> the premium on top, ends the swap at the estimate in the same way, and
> its record holds the premium. When the premium makes the whole amount
> need one input more, the stored estimate is the one for the whole
> amount with the premium.

> **Status note (2027-01-01, Reloaded-original, clean side).** *The
> estimate before the swap (the status note of that date after R12).*
> For a pair that this node runs as version two, the order check of
> `buy` and `sell` and the preview ask the estimate for the volume and
> the total dex-fee spend: a balance that covers what the check required
> with the estimate for the volume, but not with the estimate for the
> funding, is refused, and the preview reports the estimate its check
> counts. With the setting off, for a pair that this node runs as the
> legacy swap, and at the legacy swap's own start, the estimate is the
> one for the volume alone.

> **Status note (2027-01-01, second, Reloaded-original, clean side).**
> *The premium (the status notes of 2027-01-01 after R12 and R17).* The
> tests of the version-two funding premium pin:
>
> 1. *The taker.* The premium is read at the first state and stored in
>    its event; a failed read ends with its own reason; a resumed taker
>    takes the premium from the event, and an event without it gives
>    zero; the balance check at the start refuses a balance short of the
>    premium and passes one that covers it.
> 2. *Before the swap.* A version-two preview lists the premium as its
>    own fee and counts it in the totals, and its check refuses one unit
>    less than it reports; a legacy preview and a maker's preview give
>    the answer they gave before.
> 3. *The maker's read.* A read that is not ready, then answers, passes;
>    one still not ready 60 seconds after the arrival refuses; a refused
>    read ends at once; a bad answer from one Electrum server asks
>    another at once, and a read with no usable server refuses.
> 4. *The send window.* 150 seconds after the arrival still pays, 151
>    seconds does not, and a missing arrival time does not; the window
>    guards the first send only, and the time limits stay below the
>    taker's 180-second wait.
> 5. *The records.* A resumed maker keeps its arrival time and its
>    premium, and an older record has neither; the status of both roles
>    shows the premium of the event and falls back to the stored one.
>
> The UTXO tests of the same name pin the funding check, the exact output
> of the funding spend and of its preimage check, the two fees of the
> ZIP 317 rule and the classification of a failed read of the relay fee.
> After the review of 2027-01-01 they also pin the taker's premium at no
> less than its node's minimum relay fee for the spend, whether or not
> the coin forces that fee, and a failed read of that fee as an error of
> the premium; the tests above pin a record without an arrival time as
> refused before the read, and a failed read as a refused version-two
> order and preview.

## 52.13 Deferred Work

**D1.** *A structured refusal taxonomy.* R38 and R39 bind seven
conditions per role, but the wire carries only a free-text reason
alongside the refusal. A refused peer therefore cannot programmatically
distinguish a clock-skew refusal (retryable after a clock fix) from a
malformed-key refusal (not retryable). A machine-readable reason code
would need a new field on an existing message and is deferred; the
free-text reason MUST NOT be parsed as if it were one.

**D2.** *(Resolved by §52.8, R64.)* *Fee-headroom reservation.* R64 now
binds the reservation on both roles, deriving the amount so that it
equals what chapter 51 R54 / R55 already reserve for the legacy
protocol; the legacy side needed no change. The maximum-tradable-volume
answer shrinks by the incoming-payment spend fee while a version-two
swap is live against a coin that pays that fee from the account balance,
and is unchanged for coins that pay it out of the payment being claimed.

**D3.** *Per-swap key isolation for the taker's spend path.* The
maker's spend of the taker payment on the preimage-skipping branch
supplies empty per-swap derivation data where the ordinary branch
supplies the swap's own. This is harmless for the coin families
currently on the version-two surface, whose key derivation ignores it,
but it blocks the per-swap key isolation chapter 15 D2 defers and MUST
be resolved before that work lands.

**D4.** *Terminal outcome visibility.* R46 records that version two has
no counterpart of the legacy terminal status broadcast, so a node never
learns how its counterparty's side of a swap ended and the
counterparty-statistics store receives nothing for version-two swaps. A
signed terminal-outcome message on the version-two topic is the natural
migration path and is deferred.

**D5.** *Counterparty reputation.* R45 records that version two carries
no penalty mechanism. Whether the legacy time-bounded penalty
(chapter 51 R40) should be extended to version two, or replaced for both
protocols by something proportional, is deferred; the two decisions
should be taken together.

**D6.** *Bounded resume wait on coin activation.* R7 requires an
unbounded wait for both coins to be activated before a swap can resume.
A swap whose coin the user never re-enables therefore never resumes and
never times out. Surfacing such swaps to the operator, rather than
bounding the wait, is the likely resolution and is deferred.

**D7.** *WebAssembly persistence is a no-op.* `swap_v2_common.rs`'s
`wasm` module implements `StateMachineStorage` for both
`MakerSwapStorage` and `TakerSwapStorage` entirely as stubs:
`store_repr`/`store_event`/`mark_finished` return `Ok(())` without
writing anything, `has_record_for` always returns `false`, and
`get_unfinished` always returns an empty list (`get_repr` is the one
honest member, returning an explicit "not yet implemented" error). A
version-two swap run from a WebAssembly build therefore persists
nothing: a page reload or tab close during a live swap is
indistinguishable, on resume, from a swap that never started — no
event log to replay, no record for kickstart to find. This is a gap
against [Chapter 26](26-cross-platform-and-wasm.md) R8, which binds
every persistence consumer in the workspace — the version-two swap
state stores named explicitly among R8's chapter-bound consumers — to
a real native-SQLite-plus-WebAssembly-IndexedDB pair, not one working
implementation and one silent stub. Native (non-WASM) resume/kickstart
is unaffected; this is WebAssembly-only. Closing it means a real
IndexedDB-backed implementation following R9's substrate, which is its
own project (data shape, migration from nothing since no prior WASM
V2 swap was ever actually recorded, and coordination with R8's other
consumers' established shape) — deferred rather than attempted inline.
Until closed, a WebAssembly-based GUI or SDK integration that offers
version-two swaps should treat an in-progress swap as unsafe to leave
unattended (no crash/reload recovery exists), and this limitation
should be stated to users, not left implicit.

**D8.** *Closed.* `MakerPaymentSpent`'s confirmation-timeout abort no
longer persists an unusable, empty payment record. `taker_payment:
BytesJson` is now threaded through `TakerPaymentSpent` and
`MakerPaymentSpent` (both the state structs and the persisted
`TakerSwapEvent::TakerPaymentSpent`/`::MakerPaymentSpent` variants) as
an additive, `#[serde(default)]` field, following the same
backward-compatible-add convention already established for R64's
headroom field — a log written before this field existed resumes with
empty bytes, which is safe only because no V2 swap logged that far
back can still be waiting at `MakerPaymentSpent` today, not because
empty bytes are fine going forward. `MakerPaymentSpent::on_changed`'s
confirmation-timeout branch now passes the real, carried-forward
`self.taker_payment` to `TakerPaymentRefundRequired` instead of
`BytesJson::default()`. Two regression tests cover it: one proves
`taker_payment` round-trips through `get_event()` (would not have
compiled against the pre-fix code, the strongest available form of
"fails before, passes after"); one is a source-text meta-test, mirroring
the existing `dex_fee.rs` `include_str!` idiom, proving the fixed call
site no longer contains the empty-bytes fallback. Full
`on_changed()`-level end-to-end coverage was not attempted: this
codebase has no mock/test-double infrastructure for
`MakerCoinSwapOpsV2`/`TakerCoinSwapOpsV2` anywhere, and building one is
its own scoped effort, not part of this fix. Code:
`mm2src/mm2_main/src/lp_swap/taker_swap_v2.rs`.

**D9.** *R9's "fifth case" is not implemented for persisted P2P pubkey
bytes, and only incidentally covered for some other byte types.*
`recreate_machine` (both maker and taker) does not itself validate any
stored transaction, preimage, signature, public-key, or address bytes
before accepting a persisted record and constructing the state
machine — it checks only event-list emptiness and terminal-event
exclusion (R9's first four cases). For transaction and HTLC-pubkey
bytes this gap is largely masked in practice: the states that actually
consume them re-parse independently in their own `on_changed`, so a
malformed value still produces a clean abort, just later and via a
different code path than R9 describes. It is not masked for the
per-swap P2P identity pubkey (`maker_p2p_pubkey`/`taker_p2p_pubkey`):
this value is consumed exactly once, inside
`StorableStateMachine::init_additional_context` — a hook that is
infallible by trait signature (returns `()`, not a `Result`) — via
`secp256k1::PublicKey::from_slice(...).expect(...)`. A malformed
persisted value here reaches that `.expect()` and panics, which R9
explicitly says should not happen: recreation should fail up front,
distinctly, not panic deep inside a later, unrelated-looking hook.
Found while investigating whether that `.expect()` could safely become
a logged degrade instead of a panic (it was judged it should not,
absent this fix — skipping `init_v2_msg_store` would silently break
the swap's P2P routing instead of failing loudly); the real fix
belongs in `recreate_machine` validating the fifth case up front, as
R9 already requires, not in patching the symptom at the consuming
hook. Deferred rather than fixed inline, since it touches both roles'
recreation paths and deserves its own scoped pass. Code:
`mm2src/mm2_main/src/lp_swap/{taker_swap_v2,maker_swap_v2}.rs`
(`recreate_machine`, `init_additional_context`).

## 52.14 Baseline and Repository Verifications

The version-two substrate does not exist in the baseline state defined
by [chapter 02](02-baseline-state.md), so unlike chapter 51 this chapter
cannot be verified against the baseline tree. Chapter 14 V1 and V2
already record that the baseline contains no event-sourced or
kickstart-capable state-machine infrastructure and that the baseline
swap subsystem drives swaps by hand-rolled control flow with no generic
resume contract; it follows that neither version-two role machine, the
version-two message inbox, the version-two topic, nor the version-two
reserved-amount ledger exists at baseline. The verifications below are
therefore stated against the present reloaded tree, which already
carries an independently authored version-two implementation.

**V1.** The present tree contains both version-two role machines, the
storable-runtime binding of R1, the per-swap inbox, the version-two
topic and the reserved-amount ledger. This chapter governs an existing
substrate; it does not introduce one.

**V2.** The present tree implements the receiving half of both refusal
signals — the maker acts on a received abort action, the taker acts on a
received negative acknowledgement — and implements neither sending half:
on every negotiation rejection each role transitions straight to its
terminal abort state with no wire output. R38, R39 and R41 are therefore
the rules whose absence must be corrected on both roles; the receiving
halves are already present and correct.

**V3.** The present tree's self-excluding reservation total reads only
the legacy running-swap registry, while the aggregate total reads both
that registry and the version-two ledger. R61 is therefore a required
correction, and it is the one rule in this chapter whose absence
silently over-admits swaps rather than failing visibly.

**V4.** The present tree's version-two event enumerations carry no
serialisation tag and content attributes, so the persisted event objects
are encoded in a different JSON shape from the one deployed peers and
graphical clients read. Two event discriminants also differ from the
bound vocabulary — the maker's preimage-skipping received event and the
taker's preimage-skipping sent event are each spelled without the
conjunction the deployed vocabulary uses. R22, R36 and R78 are therefore
tightening rules relative to the present tree, and correcting them
changes only the persisted encoding, not the state graph.

**V5.** *(Resolved by §52.8, R58.)* The present tree stored the two
trade-fee estimates in the initialisation events as bare numbers rather
than as full fee descriptors carrying the fee's coin and its
payable-out-of-trading-volume marker. R58 and R62 require the
descriptor, because the inclusion predicate of R62 cannot be evaluated
without it, and the ledger's per-coin-ticker bucketing made the gap
concrete rather than cosmetic: a volume entry that nested the send fee
as a `TradeFee` naming a coin other than the bucket it was filed under
was invisible to `get_locked_amount` in *every* bucket, because the
fold logic checks a nested fee's coin only against the bucket it is
already iterating, never against the bucket the fee's own coin would
name. This was live for a token trading coin, whose sender-side fee is
billed to its platform coin (R58's second table row) rather than to the
token; a token maker or taker reserved nothing for its own payment's
gas.

Both estimates are now resolved into full descriptors where they are
computed, at initialisation, rather than persisted as bare numbers: each
initialisation event carries the send fee's reservable amount as an
additional defaulted field, alongside the existing estimate. The paying
coin is recovered from the live coin rather than persisted, since it is
that coin's platform ticker and does not vary over a swap. The ledger
entry for the two is likewise no longer one entry with a nested fee, but
two entries under `Volume` sharing the coin's own bucket when the fee's
coin agrees with the trading coin and separate buckets when it does not
— eliminating the nested-fee-versus-bucket mismatch rather than working
around it. A log written before this field existed falls back to
reserving the full persisted estimate, in the newly correct bucket,
which changes only which bucket a token's send-fee reservation lands in
on resume, never how much is reserved.

> **Pointer (2026-12-22, KDF Spec Reader; passed the KDF Dirty Gate with
> §52.10A on 2026-12-22, measure 0.03).**
> V4 and V5 concern the stored shape of the events. §52.10A records the
> whole persisted record of the reference rows and lists, in its item 8,
> every place where this project's tree reads or writes another shape.
> V5's resolution changed what is reserved; the stored trade-fee members
> are still bare numbers (§52.10A item 8.6). V4 and V5 are not edited.

**V6.** The present tree's maker machine reaches its terminal abort
state from the refund state on a failed refund, and its taker machine
reaches it from the post-spend states, exactly as R21, R32 and R44
describe. No change is required; R44 exists to stop a future
implementation from "tidying" these transitions into a refund-terminal
event.

**V7.** The present tree's embedded wire descriptor declares a package
name that differs from the deployed one. Because a proto3 package name
does not appear in the encoded bytes, this has no wire consequence and
no swap can fail because of it; it does change the generated-binding
path and would change any descriptor-set or reflection consumer.
Chapter 33 R3 binds the present name; this chapter records the
divergence rather than resolving it.

## 52.15 External References

- The two-stage taker flow and dual-secret maker payment this machine
  drives, and the coin-trait surface it calls —
  [chapter 15](15-swap-v2-utxo-path.md) and
  [chapter 17](17-swap-v2-evm-path.md).
- The generic persistent state-machine runtime, its transition
  helpers, its persistence auto-implementation and its recovery surface
  — [chapter 14](14-state-machine-runtime.md).
- The version tag that dispatches into this substrate —
  [chapter 13](13-swap-version-negotiation.md) R4, R13.
- The peer-to-peer wire schema every message in R50 is encoded in —
  [chapter 33](33-swap-v2-wire-schema-embedding.md).
- The dex-fee descriptor, its rational arithmetic, and its discount and
  burn forms — [chapter 08](08-fee-routing-engine.md) and
  [chapter 16](16-swap-v2-pre-burn-output.md).
- The persisted version-two row fields and the event-log append and
  unfinished-swap selection paths —
  [chapter 44](44-database-persistence-and-migrations.md) R44.8.3,
  R44.8.4.
- The legacy protocol this chapter is the counterpart of, including the
  legacy refusal contract, reservation registry and fixed-width key
  fields — [chapter 51](51-legacy-v1-swap-state-machine.md).
- The publish-subscribe overlay carrying the version-two swap topic;
  per-netid scoping is bound by
  [chapter 06](06-network-id-seed-node.md) and the substrate by
  [chapter 28](28-libp2p-modernization.md).
- The Protocol Buffers proto3 language specification, for the
  encoded-bytes independence of the package name recorded in V7.
- secp256k1 point encodings — the 33-byte compressed form and the
  65-byte uncompressed form whose 64-byte tagless remainder R67 binds
  for the EVM family.

## 52.16 Provenance Footer

- *Inputs:* chapter 01 (clean-room rules and the canonical chapter
  shape); chapter 02 (the baseline state, which contains none of this
  substrate); chapter 08 and chapter 16 (the fee descriptor consumed by
  R12, R17, R27 and R58); chapter 13 (the version tag that dispatches
  into this substrate); chapter 14 (the storable runtime this substrate
  is built on, whose rules R1 incorporates by reference); chapters 15
  and 17 (the coin-trait surface every state calls, and the happy-path
  sequence sketched in chapter 17 §17.10); chapter 33 (the wire schema
  this chapter's message contract sits above); chapter 44 (the persisted
  row and event-log contract this chapter gives semantics to);
  chapter 51 (the legacy machine this chapter is contrasted against
  throughout); the present reloaded workspace (the independently
  authored version-two implementation the verifications of §52.14 are
  stated against); published Protocol Buffers proto3 documentation;
  published secp256k1 point-encoding documentation.
- *Permitted-input classes used:* R1 (baseline source, for the absence
  findings of §52.14); R3 (external public specifications); R4 (dictated
  wire formats, persisted vocabularies and interfaces the project must
  inter-operate with); R7 (independent work).
- *Sibling-allowlist consultations:* none beyond the cross-chapter
  references listed in *Inputs*.
- *Forbidden corpus:* (addition of 2026-10-25: the informative pointer
  after R13 restates chapter 60's corpus-sourced finding that the
  version-two machines have no volume-based abort; cleared by the Dirty
  Gate with [Chapter 60](60-trading-floors-and-refusal-contract.md) on
  2026-10-25, attestation in its §60.12, where the version-two funding
  check is recorded as token-inspected only.)
  Otherwise consulted, under the chapter-01 two-team
  clean-room workflow, for upstream parity of the version-two swap state
  machines only — specifically the state and event vocabularies and
  resume maps of R22 and R36, the transition conditions of R12–R21 and
  R25–R34, the untransmitted refusal signals of R37–R39, the receive and
  repeat budgets of R51 and R52, the reservation mechanism and its
  ledger-versus-registry split of R57–R61, the coin-family key
  encodings of R67, and the reference-lineage equivalence of R74 and
  R75. No source text, private helper structure, internal decomposition,
  log or error string, or per-method internal table was copied; every
  rule above is stated as an externally observable behavioural, wire, or
  persisted-contract requirement.
- *Clean-side addition of 2026-11-23:* the status notes after R18, R19,
  R32 and R33, the maintainer's decision of 2026-11-23 that chapter 51
  §51.6G R100 binds the version-two machines: transient node errors of
  the search for the funding spend, no refund after the node's own
  claim with the bound of R100 item 9 on the confirmation read, and the
  secret of a spend checked against its hash for every coin family.
  Reloaded-original; no forbidden-class input.
- *Clean-side addition of 2026-11-24:* the status notes of that date
  after R18, R19, R21, R30, R31 and R34, the maintainer's decisions of
  2026-11-23 on how the version-two states wait on an undetermined read
  and on the bound of that wait. Reloaded-original; no forbidden-class
  input.
- *Clean-side addition of 2026-11-26:* the status notes of that date
  after R19, R21, R33 and R34, the maintainer's decisions of 2026-11-23
  and 2026-11-26: the reads of the counterparty before each refund, the
  refund inputs read from the saved events, the funding refund with its
  secret and timelock branches, three added transitions, and a claim
  that was mined but failed sent again. Reloaded-original; no
  forbidden-class input.
- *Clean-side addition of 2026-11-27:* the status note of that date
  after R21: the maker's look tells the taker's refund of the taker
  payment by the structure of the spend. Reloaded-original; no
  forbidden-class input.
- *Clean-side addition of 2026-11-27, a second one:* the status note of
  that date after R18: the version-two coin reads of the UTXO and EVM
  families ask two nodes under the coin's evidence policy.
  Reloaded-original; no forbidden-class input.
- *Clean-side addition of 2026-12-15:* the status note of that date
  after R9 (a state that fails while the node is stopping) and the test
  row T24. Reloaded-original; it records the maintainer's decisions of
  2026-12-15 and rests on this repository's code. No forbidden-class
  input.
- *KDF Spec Reader addition of 2026-12-22 (passed the KDF Dirty Gate on
  2026-12-22, measure 0.03; no leak findings):* §52.10A, the pointer after V5
  and the test rows T25–T29, on the maintainer's decision of 2026-12-22
  that this project must load and finish a version-two swap that a
  reference node started and saved. Forbidden-class input taken, under
  the chapter-01 two-team procedure, for the persisted record of the
  version-two maker and taker swaps only — the row columns and their
  encodings, the event and reason vocabularies with their member names,
  the browser record, and which stored values a resume reads — at the
  rows `v2.6.0-beta` and `v3.0.0-beta`, compared with the row
  `PR #2712 (merged 2026-03-04)`. Also used: the persisted output of a
  black-box lab run of 2026-12-22 (a release build of that row; its
  database rows and its swap-status answer), and this repository's own
  code for item 8. No source text, private helper structure, log or
  error string, or internal decomposition was copied; the names given
  are persisted column, member, event and discriminant names.
  Scope attestation of the clearance (one gate pass covering this
  chapter's §52.10A, chapter 51 §51.10A, the chapter 44 pointers and the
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
  2026-12-22, measure 0.03, no leak findings, in one pass with chapter 51
  §51.7A; scope attestation in chapter 51 §51.16):* the second pointer after the version-two message contract (no
  version-two status report; no status fallback on the version-two topic),
  written with chapter 51 §51.7A. Forbidden-class input taken, under the
  chapter-01 two-team procedure, for the version-two topic's receive path
  and the absence of a version-two status publish only, at the rows
  `v2.6.0-beta` and `v3.0.0-beta`. No source text, private helper
  structure, log or error string, or internal decomposition was copied. No
  sentence of the chapter is changed.
- *Clean-side addition of 2026-12-22:* the status note of that date after
  R58 (the volume and the send fee in one bucket; the taker's dex fee) and
  the test rows T32 and T33.
  Reloaded-original; it rests on R58, R63 and this repository's code. No
  forbidden-class input, so chapter 01 R38 is not engaged and no gate pass
  is required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-22, a third one:* the status note of
  that date after §52.10A (what this project builds of item 7, with the
  maintainer's decisions of 2026-12-22 on the reason `InternalError`, the
  one-way move, the reading of every version and the secret-hash check)
  and the test row T31. Reloaded-original; it rests on §52.10A and on
  this repository's code. No forbidden-class input. No sentence of
  §52.10A is changed.
- *KDF Spec Reader addition of 2026-12-23 (passed the KDF Dirty Gate on
  2026-12-23, measure 0.03, no leak findings, in one pass with the chapter 15
  status notes after R6 and R30; scope attestation in chapter 15 §15.18):* the status
  note after R70 and the pointer after §52.10A. Forbidden-class input
  taken, under the chapter-01 two-team procedure, for the secret-hash
  algorithm selection of version-two swaps and the version-two UTXO script
  builders only, at the rows `v2.6.0-beta` and `v3.0.0-beta`. No source
  text, private helper structure, log or error string, or internal
  decomposition was copied. No sentence of the chapter is changed.
- *Clean-side addition of 2026-12-22:* the status note of that date
  after R34 (a refund of the node's own payment sent on one host's
  answer, and `recovered_later` for a swap of version two) and the test
  row T30. Reloaded-original; it records the maintainer's decisions of
  2026-12-19 and 2026-12-22 and rests on this repository's code. No
  forbidden-class input.
- *Clean-side addition of 2026-12-23:* the status note of that date
  before R35 (one host's "not yet" of the refund gate), which points at
  chapter 51. Reloaded-original; it records the maintainer's decisions of
  2026-12-22 and 2026-12-23. No forbidden-class input.
- *KDF Spec Reader addition of 2026-12-26 (passed the KDF Dirty Gate on
  2026-12-26, measure 0.03, no leak findings, reference-state check
  clean):* the status note after R5 (the fresh start, with its
  code-quality finding), the pointer after R20, the status note after the
  notes of R31 (a chain read that gives no answer), the status note
  before R35 (`recover_funds_of_swap` at the reference rows) and the
  status note after R78 (re-check of the vocabularies and the
  swap-status members). Forbidden-class input taken, under the chapter-01
  two-team procedure, for the start of a version-two swap after a match,
  the inputs and checks before the first state, the topic subscription
  and release, the fixed confirmation-order policy, the spend searches
  of the taker payment and of the taker funding on a failed read, the
  dispatch surfaces of `recover_funds_of_swap`, and the event, reason and
  status-answer vocabularies, at the rows `v2.6.0-beta` and
  `v3.0.0-beta` (the second compared with the first by difference). No
  source text, private helper structure, log or error string, or internal
  decomposition was copied; the names given are persisted event and
  discriminant names, public RPC, error-type and answer-member names, and
  the dictated topic prefix. No sentence of the chapter is changed.
  Scope attestation of the clearance (one gate pass covering these
  additions, chapter 13 §13.7B, the chapter 51 status note after §51.10A
  and pointer after §51.6D, and the chapter 59 pointer after R59.4.3, all
  of 2026-12-26):
  - *Extent:* the fresh start of a version-two swap; the version tag and
    the setting that selects it; the choice between the legacy and the
    version-two machines at swap start; the positional members of the
    order and match messages; the version-two start and finish lifecycle,
    the error exit included; the version-two spend searches after a
    failed read; the dispatch of `recover_funds_of_swap`; the version-two
    swap-status members; and the legacy event vocabulary and payload
    forms. The rows `v3.0.0-beta` and `v2.6.0-beta` of chapter 02 §2.15A
    were read in full for this subject, together with their difference.
    The legacy events were also checked at the baseline anchor, `v1.1.0`,
    `v1.0.0-beta`, `v1.0.4-beta`, `v2.0.0-beta`, `mm2-af57160`,
    `v2.2.0-beta` and `v2.4.0-beta`. The other intermediate release rows
    were not compared one by one by the gate. About twelve source files
    across ten states.
  - *Method:* reading, plus a per-token forced-versus-free check; the
    clean-room gate tool was not run. The payload-form note of chapter 51
    was judged forced (record and API wire shape).
  - *Measure:* 0.03 on the R35 basis, PASS, no leak findings; the
    reference-state check was clean.
- *KDF Spec Reader addition of 2026-12-26 (passed the KDF Dirty Gate on
  2026-12-26, measure 0.01, no leak findings, chapter 02 reference-state
  check clean, in one pass with the chapter 17 and chapter 09 additions
  and the chapter 02 row `etomic-swap dev (as of 2026-03-04)` of that
  date):* the status note of that date after R56 (the switches and the
  watcher topic re-checked), the status note of that date after R51 (the
  maker's acceptance of the taker's payment-spend preimage message) and
  the pointer of that date after R19. Forbidden-class input taken, under
  the chapter-01 two-team procedure, at the rows `v2.6.0-beta` and
  `v3.0.0-beta`. The inputs were: the version-two machines and runner,
  the version-two message receive path, the gossip dispatcher's
  watcher-topic branch, legacy coin activation's subscriptions, the
  maker side of order matching as far as the pinned key goes, and the
  UTXO payment-spend preimage check. This repository's own code was read
  for item 4 of the R56 note. No source text, private helper structure,
  log or error string, or internal decomposition was copied. No sentence
  of the chapter is changed. Scope attestation of the clearance, run by
  a context other than the one that authored the additions (chapter 01
  R41):
  - *Extent:* the version-two contract ABIs (maker, taker, NFT maker),
    the version-two EVM and NFT coin operations, the version-two maker
    and taker machines and their runner, the version-two status RPCs,
    the version-two message receive path, the gossip dispatcher's
    watcher-topic branch, the points where the watcher switches are
    read, the topic subscriptions of legacy coin activation, and the
    order-matching start of a version-two swap. Twelve source files
    compared at each of the rows `v2.6.0-beta` and `v3.0.0-beta`, plus
    a search across the whole record at both rows for the two
    switches, the watcher topic and the reward flag.
  - *Method:* reading, combined with a mechanical comparison of
    six-word sequences between the added text and the compared files,
    which found no shared sequence. `tools/clean_room_gate.py` was not
    run.
  - *Measure:* 0.01 on the chapter 01 R35 discretionary-expression
    basis.
- *Clean-side addition of 2026-12-28:* the status note of that date
  after R12 (the balance check at the first state, per coin, for both
  roles) and the test row T34. Reloaded-original; it rests on R12, R58,
  R61, R62, chapter 17 §17.5.3 and this repository's code. No
  forbidden-class input, so chapter 01 R38 is not engaged and no gate
  pass is required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-30:* the status note of that date after
  R44 (the taker funding and the maker payment saved before their
  broadcast) and the status note of that date after T2. Reloaded-original;
  it rests on R4, R8, R9 and its note of 2026-12-15, R28, T2, chapter 51
  R27a, chapter 44 §44.9A and this repository's code. No forbidden-class
  input, so chapter 01 R38 is not engaged and no gate pass is required.
  No cleared sentence was edited.
- *Clean-side addition of 2026-12-30, the propagation gate:* the status
  note of that date after R20, the pointer after R29, the pointer after
  the status note of that date after R44, and the status note of that
  date after T11. Reloaded-original; it rests on R17, R20, R29, R30, R36,
  R44, T11, chapter 51 §51.6G R100 and this repository's code. No
  forbidden-class input, so chapter 01 R38 is not engaged and no gate
  pass is required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-31:* the status note of that date after
  R12 (the start reads end with their own reasons), the pointer after the
  status note of 2026-12-30 after R20, and the status note of that date
  after T34. Reloaded-original; it rests on R5, R12 and its note of
  2026-12-28, R20, R22, R30, R36, §52.10A item 4, T34 and this
  repository's code. No forbidden-class input, so chapter 01 R38 is not
  engaged and no gate pass is required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-31, the taker's send-fee estimate:* the
  second status note of that date after R12 and the second status note
  of that date after T34. Reloaded-original; it rests on R12 and its
  notes of 2026-12-28 and 2026-12-31, R36, R58, T34 and this
  repository's code. No forbidden-class input, so chapter 01 R38 is not
  engaged and no gate pass is required. No cleared sentence was edited.
- *Clean-side addition of 2026-12-31, the faster repeats:* the status
  note of that date after R52 and the status note of that date after
  T21. Reloaded-original; it rests on R49, R51, R52, T21, the plan
  `v2-swap-start-path` (section 3 item 8, decided by the maintainer on
  2026-12-26) and this repository's code. No forbidden-class input, so
  chapter 01 R38 is not engaged and no gate pass is required. No cleared
  sentence was edited.
- *Clean-side addition of 2026-12-31, two test notes:* the third status
  note of that date after T34 (the premium) and the pointer after the
  status note of 2026-12-30 after T11 (the reason item 6 stays on the
  state source). Reloaded-original; it rests on R12 and its notes of
  2026-12-31, R20, T11, T34 and this repository's tests. No
  forbidden-class input, so chapter 01 R38 is not engaged and no gate
  pass is required. No cleared sentence was edited.
- *Clean-side addition of 2027-01-01, the estimate before the swap:* the
  status note of that date after R12 and the status note of that date
  after T34. Reloaded-original; it rests on R12 and its notes of
  2026-12-28 and 2026-12-31, T34, the plan `v2-swap-start-path` (section
  3 item 1) and this repository's code. No forbidden-class input, so
  chapter 01 R38 is not engaged and no gate pass is required. No cleared
  sentence was edited.
- *Clean-side addition of 2027-01-01, the version-two KMD fee:* the
  status note of that date after T33. Reloaded-original; it rests on
  T33, chapter 16 R7 and its status note of 2027-01-01 after R12B, and
  this repository's tests. No forbidden-class input, so chapter 01 R38
  is not engaged and no gate pass is required. No cleared sentence was
  edited.
- *Clean-side addition of 2027-01-01, the taker's premium:* the second
  status note of that date after R12, the status note of that date after
  R17, the pointer of that date after R51's status note and the second
  status note of that date after T34. Reloaded-original; it rests on R12
  and its notes, R17, R22, R36, R44 and its note of 2026-12-30, R51, T34,
  chapter 15 and its status note of 2027-01-01 after R22, the
  maintainer's decisions of 2027-01-01 and this repository's code. No
  forbidden-class input, so chapter 01 R38 is not engaged and no gate
  pass is required. No cleared sentence was edited.
- *Clean-side addition of 2027-01-02, the taker's room check:* the status
  note of that date after the status note of 2026-12-28 after R5.
  Reloaded-original; it rests on R5 and its notes, R12 and its second
  status note of 2027-01-01, the maintainer's decision of 2027-01-02 and
  this repository's code. No forbidden-class input, so chapter 01 R38 is
  not engaged and no gate pass is required. No cleared sentence was
  edited.
- *Clean-side addition of 2027-01-02, the maker's address:* the status
  note of that date after R25. Reloaded-original; it rests on R25, R26,
  R31, R72, the introduction's property 1, chapter 16 R14, the
  maintainer's decisions of 2027-01-02 and this repository's code. No
  forbidden-class input, so chapter 01 R38 is not engaged and no gate
  pass is required. No cleared sentence was edited.
- *Clean-side addition of 2027-01-02, the maker's sent address:* the
  status note of that date after §52.10A. Reloaded-original; it rests on
  §52.10A item 4, R25, the status note of that date after R25, the
  maintainer's decisions of 2027-01-02 and this repository's code. No
  forbidden-class input, so chapter 01 R38 is not engaged and no gate
  pass is required. No cleared sentence was edited.
