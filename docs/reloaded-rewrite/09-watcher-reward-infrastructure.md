# Chapter 09 -- Third-Party Swap-Watcher Infrastructure

**Status:** driving-spec

> **One-sentence claim:** the codebase shall carry a
> third-party "watcher" substrate that lets any node on the
> gossip overlay (a) subscribe to a per-coin watcher topic,
> (b) receive a signed envelope from a taker carrying
> precomputed spend and refund preimages, and (c) on the
> taker's behalf broadcast the appropriate preimage if the
> taker disappears mid-swap, so that the maker is paid and
> the taker is refunded without the taker process being
> online; watcher operation requires no private-key material
> from either party.

## 9.0 Executive Summary

The atomic-swap protocol bound by this codebase is strictly
two-party at the cryptographic layer: a maker and a taker
exchange hash-time-locked-contract transactions, and if
either side disappears mid-swap the remaining party must
wait out the timelock and broadcast the refund itself.
Without an additional substrate, a taker that disconnects
between sending its payment and observing the maker's spend
imposes a multi-hour delay on the maker before the
maker-payment can be refunded.

The watcher substrate closes that gap by allowing any
volunteering node to monitor a specific in-flight swap and
to broadcast the taker's own precomputed preimages on the
taker's behalf. The substrate is **trustless**: the taker
publishes signed transactions before going offline; the
watcher only ever rebroadcasts them. A watcher does not
need (and cannot derive) any signing key from either party.

Two surfaces are bound:

- A wire surface: a per-coin gossip topic, a versioned
  message envelope, a signed-publish authentication
  contract, and the watcher's broadcast triggers.
- A coin-trait surface: a single per-coin opt-in predicate
  declaring whether the coin family permits third-party
  rebroadcast of its swap transactions.

A separate placeholder surface, the per-refund
`watcher_reward` boolean (§9.9), is present at the
coin-trait level but **inactive** in the codebase at the
time of writing: every construction site sets the field to
`false`, so no on-chain reward is ever owed to a watcher.
The watcher service in this codebase is voluntary and
unpaid.

## 9.1 Subsystem Shape

The substrate has the following behavioural regions:

| Region                        | Effect                                       |
|-------------------------------|----------------------------------------------|
| Per-coin gossip topic         | One topic per taker-coin ticker              |
| Watcher message envelope      | Versioned enum; presently one variant        |
| Taker-published payload       | Preimages + per-swap context                 |
| Signed-publish authentication | Sender authenticated via the gossip key      |
| Watcher state machine         | Six states; compile-time fixed transitions   |
| Per-node de-duplication       | RAII lock keyed by the taker-fee transaction |
| Coin-trait opt-in             | Single per-coin predicate                    |
| Inactive reward field         | Boolean placeholder, always `false` today    |

## 9.2 Wire Topic

R1. **Per-coin watcher topic.** The substrate shall expose
    one gossip topic per taker-coin ticker, derived from a
    fixed prefix and the ticker:
    `<watcher-prefix>/<TICKER>`.

R2. **Bound prefix.** The watcher topic prefix is the
    eight-byte ASCII string `swpwtchr`. The full topic for
    Bitcoin would therefore be `swpwtchr/BTC`. The prefix
    is a wire fact and shall not change without coordinated
    update across every participating node.

R3. **Subscription model.** A node shall subscribe to the
    watcher topic for a given ticker when, and only when,
    the corresponding coin is activated locally on that
    node. This gives operators per-coin opt-out by simply
    declining to activate the coin.

> **Status note (2026-12-20, KDF Spec Reader, watcher round; passed
> the KDF Dirty Gate on 2026-12-20, measure 0.02; attestation in §9.15).**
> At the reference rows the subscription
> of R3 and R21 happens on one activation route only. §9.10A item 12
> says which one, and what that means for relays.

## 9.3 Message Envelope

R4. **Versioned envelope.** The watcher payload shall be
    carried inside a versioned message enum so that
    additional watcher message shapes can be added without
    a topic split. At the time of writing exactly one
    variant exists, carrying the taker-published payload.

R5. **Signed publish.** Every watcher message shall be
    wrapped in the codebase's standard signed-envelope
    format and authenticated against the publisher's gossip
    identity at decode time. A receiver shall discard any
    message whose signature does not verify or whose
    embedded coin tickers it does not have enabled locally.

## 9.4 Taker-Published Payload

R6. **Self-contained per-swap context.** The taker's payload
    shall carry everything a watcher needs to act
    autonomously: the swap identifier; the secret hash; the
    two preimages (§9.5); the swap-start timestamp and lock
    duration; both coin tickers; the maker's public key; the
    transaction hashes for the taker-fee and the
    taker-payment; per-coin start-block, required-
    confirmations, and notarisation-required fields for the
    taker coin; and the start-block for the maker coin.

> **Clearance (chapter 01 T1, R40).** R6a and the
> informative block beneath it are forbidden-class-sourced
> material: both were authored by the KDF Spec Reader under
> the two-team procedure of chapter 01 §1.4A and **passed
> the KDF Dirty Gate** on 2026-10-24 before being relied on
> (PASS, finding list empty; the material's second gate
> pass). Their clearance is therefore *complete* and not
> pending — neither is a candidate awaiting a gate — while
> R6 above and R7 below were not part of that candidate.
> The extent and method of the pass, the measure, and the
> one attestation element the gate could not record, are in
> the *Dirty Gate clearance* item of §9.15 and are not
> restated here.

R6a. **The two transaction-hash fields carry hashes, and the
     fee hash is length-checked.** The taker-fee and
     taker-payment fields of R6 shall carry the respective
     transactions' **hash bytes**, not their serialized
     bodies. A watcher that receives a payload whose
     taker-fee field is not exactly 32 bytes shall refuse
     the payload and **not** spawn a state machine for it;
     the refusal happens before the Validate-taker-fee state
     of §9.6 is entered. This is a hard length check on the
     field, not a best-effort parse.

> **Code-quality finding (informative) — reloaded violates R6a
> today.** Reloaded's taker populates both fields with the
> **serialized transaction** rather than with its hash: the
> taker-fee field receives the fee transaction's raw bytes and
> the taker-payment field receives the taker-payment
> transaction's raw bytes. A watcher of the reference lineage
> receiving such a payload fails R6a's 32-byte check on the
> fee field and silently declines to help; a reloaded watcher
> receiving a *reference* taker's payload gets 32 bytes where
> its own taker would have put a whole transaction. So no
> watcher assists any reloaded taker's swap, in either
> direction, for any coin — which also means the defect has
> been invisible, because a watcher declining to help looks
> exactly like no watcher being present. No funds are at risk
> (the watcher substrate is a fallback, and both parties can
> always act for themselves), but the whole substrate is inert
> across the wire until the two fields carry hashes.
>
> The fix is to put each transaction's hash in its field; the
> hash is already computed on both paths. It is a parity
> **fix** with no compatibility switch, because R6a is both the
> chapter's existing rule (R6 already says "transaction
> hashes") and the reference's behaviour. It should be done
> together with a test that asserts the field's length is 32,
> since a test that only round-trips the payload through the
> project's own code cannot see the difference.

R6b. **What the fields carry, per coin family (reference contract).**
     *(Passed the KDF Dirty Gate on 2026-11-04, measure 0.05; Spec Reader 2026-11-04, rows
     `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A, identical at
     both.)* The taker-fee and taker-payment fields of R6 each carry the
     transaction's **32-byte identifier in the orientation the coin's
     own node and Electrum interfaces accept for a lookup**: for a
     UTXO-family coin the displayed transaction id -- the double-SHA256
     of the serialized transaction in **reversed** byte order, the same
     bytes a raw-transaction lookup takes; for an EVM coin the Keccak
     transaction hash in its natural order. The taker-payment field is
     therefore 32 bytes too, though only the fee field is length-checked
     (R6a). The two preimages (§9.5) are: for a UTXO-family coin,
     complete **signed** transactions spending the respective payment
     output to the taker's own address, the fee taken from the coin's
     HTLC-spend estimate at the watcher-preimage stage, the lock time
     set to the payment's lock time, and the input sequence final for
     the spend and final minus one for the refund; for an EVM coin, the
     **payment transaction itself** re-encoded -- the watcher builds the
     contract spend or refund call on its own, and the "preimage" only
     identifies the payment; for every other family the trait default,
     which yields no preimage and so no watcher message (R16, R17). The
     maker public key in the payload is the maker's per-coin HTLC key of
     chapter 51 R63, and the payload is signed by the taker's
     **taker-coin HTLC key** of that swap -- the key a watcher verifies
     the fee transaction's inputs against (R10b).

R7. **Public-key formats.** The maker's published public key
    on the canonical taker payload shape shall be the
    public-key format the underlying coin's swap script
    uses (33-byte compressed secp256k1 for UTXO-family
    coins, etc.). The substrate does not constrain the
    public-key bytes further; the validator at the watcher
    side delegates the format check to the coin family.

## 9.5 Two Preimages

R8. **Maker-payment-spend preimage.** The first preimage is
    a transaction that, when augmented with the secret
    revealed by the on-chain taker-payment spend, lets the
    taker claim the maker payment. The watcher fills in
    the secret and rebroadcasts.

R9. **Taker-payment-refund preimage.** The second preimage
    is the transaction that, after the timelock elapses,
    refunds the taker payment back to the taker. The
    watcher rebroadcasts it after the refund deadline.

R10. **Both preimages are precomputed by the taker.** Both
     preimages shall be authored and signed by the taker
     **before** the taker can go offline. The watcher
     therefore never holds or derives a taker private key.

## 9.6 Watcher State Machine

The watcher shall be implemented on top of the codebase's
state-machine runtime ([Chapter 14](14-state-machine-runtime.md))
with the following bound states and transitions:

| State                       | Role                                                   |
|-----------------------------|--------------------------------------------------------|
| Validate-taker-fee          | Locate the taker-fee transaction on-chain; validate it |
| Validate-taker-payment      | Wait for the taker-payment transaction with the        |
|                             | configured confirmation count; validate it             |
| Wait-for-taker-payment-spend| Poll for spend (success path) or refund deadline       |
| Spend-maker-payment         | On spend: extract secret; broadcast first preimage     |
| Refund-taker-payment        | On deadline: broadcast second preimage                 |
| Stopped (with outcome)      | Terminal; log the outcome                              |

> **Status note (2026-11-23, Reloaded-original, clean side;
> maintainer decision of 2026-11-22).** Under chapter 51
> §51.6G R100, Wait-for-taker-payment-spend moves to
> Refund-taker-payment at the refund deadline only after a
> search that answered that the taker payment is not spent;
> while its searches fail or are undetermined it keeps
> searching. A spend it finds is handled as before. An
> undetermined answer of the refundability check in
> Refund-taker-payment, or of the taker-payment validation, is
> retried as other errors are, with one warning that names the
> fix. This note is written in a clean session from the
> maintainer's decision and this workspace's own watcher code;
> no reference input was consulted, it makes no parity claim,
> and no Dirty Gate pass is needed.

> **Clearance (chapter 01 T1, R40).** R10a, and the
> deferred item D5 it records, are forbidden-class-sourced
> material: both were authored by the KDF Spec Reader under
> the two-team procedure of chapter 01 §1.4A and **passed
> the KDF Dirty Gate** on 2026-10-24 before being relied on
> (PASS, finding list empty; the material's second gate
> pass). Their clearance is therefore *complete* and not
> pending. The state table above and R11 and R12 below were
> not part of that candidate. The extent and method of the
> pass, the measure, and the one attestation element the
> gate could not record, are in the *Dirty Gate clearance*
> item of §9.15.

R10a. **No watcher assists a no-fee swap.** A taker whose
      swap carries no DEX fee — the network burn/waiver key
      case of [Chapter 8](08-fee-routing-engine.md) and
      [Chapter 51](51-legacy-v1-swap-state-machine.md) R14 —
      sends no fee transaction and therefore records an
      **empty** fee-transaction identifier. Its watcher
      payload consequently carries an empty taker-fee field,
      which fails the length check of R6a, and no watcher
      spawns a state machine for that swap.

      This is the **bound** behaviour and it is **parity**:
      the reference reaches exactly the same outcome by the
      same route — it records an empty fee-transaction
      identifier for a no-fee taker, publishes it in the
      payload, and refuses the payload on the fee-field
      length check before spawning. There is no special
      no-fee watcher path, no sentinel value, and no
      fee-validation bypass on either side.

      Consequences a Coder must not "fix" unilaterally:

      - The affected population is exactly the holders of the
        two network burn/waiver keys, so the practical loss of
        watcher coverage is negligible.
      - Making a reloaded watcher accept an empty fee field
        would be a **divergence**: a reference watcher would
        still refuse, so only reloaded watchers would act, and
        the asymmetry needs a `docs/COMPAT_SWITCHES.md` entry
        and a `docs/GLEEC_COMPATIBILITY.md` note. It would also
        require deciding what the Validate-taker-fee state of
        §9.6 means when there is no fee transaction to find —
        a skip is a real weakening, because that state is also
        where the watcher establishes that the publisher is
        the taker of a swap that actually began.
      - The honest minimum, which R6a already gives, is that
        the refusal is a deliberate decision on a
        length-checked field rather than an accident.
        Recorded as D5.

      > **Status note (2026-12-26, KDF Spec Reader, watcher-families
      > round; passed the KDF Dirty Gate on 2026-12-26, measure 0.02;
      > attestation in §9.15).** Re-read at the rows
      > `v2.6.0-beta` and `v3.0.0-beta`: R10a holds at both. §9.10C
      > item N adds that the no-fee taker still publishes its payload
      > and records `WatcherMessageSent`, and that a relay propagates
      > the payload although every watcher refuses it.

R10b. **What the watcher's fee validation checks (reference contract).**
      *(Passed the KDF Dirty Gate on 2026-11-04, measure 0.05; Spec Reader 2026-11-04, rows
      `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A, identical
      at both.)* For a UTXO-family coin the Validate-taker-fee state
      fetches the fee transaction by the payload's fee identifier
      (retrying a fetch failure a few times, ten seconds apart, before
      failing the state) and requires all of: every input is signed by
      the key that signed the watcher payload; the transaction was not
      confirmed before the swap's taker-coin start block; its lock time
      is not older than the swap's lock duration; and the output at the
      **standard fee position** pays the coin's DEX-fee address script.
      It checks **no amount** and inspects no other output, so the burn
      output of a burn-form fee (chapter 8) is neither required nor
      examined, and a fee transaction that pays the right script with
      any amount passes. For an EVM coin the state reuses the swap's own
      fee validation with the payload's signer as the expected sender
      and a zero expected amount, so again the sender and the fee
      contract's recipient are checked and the amount effectively is
      not. A no-fee taker (R10a) never reaches this state.

R11. **Compile-time legal transitions.** The set of legal
     transitions shall be fixed at compile time per the
     state-machine runtime's contract; no runtime-only
     transition decision is acceptable.

R12. **Four-variant terminal outcome.** The Stopped state
     shall carry a four-variant outcome: maker-payment-
     spent, taker-payment-refunded, completed-normally
     (the original parties beat the watcher to the
     broadcast), or stopped-on-error (with diagnostic
     payload).

## 9.7 Bound Constants and Defaults

R13. **Conservative timing defaults.** The substrate's
     defaults shall be conservative so that, under normal
     latency, the original parties always beat the watcher
     to the broadcast and the watcher is a fallback rather
     than a competitor. The bound defaults are:

| Constant                              | Value      | Purpose                                                                 |
|---------------------------------------|------------|-------------------------------------------------------------------------|
| Watcher message re-broadcast interval | 10 s       | Taker re-publishes its watcher payload at this cadence                  |
| Taker-fee validation attempts         | 6          | Validation retries before giving up                                     |
| Taker-fee validation retry delay      | 10 s       | Delay between validation retries                                        |
| Wait-for-taker-payment default        | 60 s       | Per-state wait before polling                                           |
| Spend/refund search poll interval     | 300 s      | Default poll cadence for the wait-for-spend state                       |
| Refund-start factor                   | 1.5 ×      | Refund window opens at `start + 1.5 × lock-duration`                    |
| Per-fee-hash watcher lock timeout     | 6 h        | RAII lock expiry guarding against orphaned locks                        |

These are first-party tuning choices; they are not derived
from outside literature.

> **Status note (2026-12-20, KDF Spec Reader, watcher round; passed
> the KDF Dirty Gate on 2026-12-20, measure 0.02; attestation in §9.15).**
> At the reference rows the taker publishes its
> watcher message once and then every 600 seconds, not every 10 seconds, and
> it stops when its wait for the spend of the taker payment ends, not at swap
> end (R20). §9.10A item 18 has the details. The watcher's timing values are
> operator-settable at the reference; §9.10A item 8 names the keys.

## 9.8 Per-Node De-duplication

R14. **One state machine per taker-fee hash per node.**
     A node shall not spawn two parallel watcher state
     machines for the same taker-fee transaction hash. The
     substrate shall enforce this via an RAII lock keyed
     by the fee hash and held in the swap context.

R15. **Lock expiry to handle abrupt termination.** The lock
     entry shall carry an expiry timestamp (R13: 6 hours)
     so that an entry orphaned by a process kill before
     its RAII drop ran is eventually reclaimed without
     operator intervention.

## 9.9 Coin-Trait Surface and the Inactive Reward Field

R16. **Per-coin opt-in predicate.** The swap-operations
     coin trait shall expose a single read-only predicate
     declaring whether the coin family permits third-party
     rebroadcast of its swap transactions. The default
     shall be **opt-out** (no watcher activity); coin
     families opt in by overriding the predicate to true.
     The watcher substrate shall short-circuit on any coin
     pair where either side reports opt-out.

R17. **Siacoin is the eligible set today.** *(Amended
     2026-10-30, Decision BA.)* At the time of writing the only
     eligible family is Siacoin ([Chapter 20](20-siacoin-integration.md)
     §20.10 D7 — a non-UTXO family that opts in via the per-coin
     predicate of R16 despite its structurally different
     native-spend-policy HTLC), whose opt-in is paired with real
     implementations of four of the five non-trivial methods
     (Chapter 20 §20.10 D7). Every other coin family, the
     UTXO-standard, BCH (Bitcoin Cash) and QTUM families
     included, inherits the opt-out default. A family MUST NOT
     opt in before it implements the watcher methods its watcher
     states need, at least the taker-fee validation of the first
     state (§9.6): an opted-in family without them subscribes the
     node to its watcher topic (R3) and starts, for every payload
     it receives, a state machine that can only fail that first
     state after its retry budget (R13) and stop, broadcasting
     nothing.

     > **History.** Until 2026-10-30 the three UTXO-style families
     > opted in with none of the watcher methods overridden,
     > relying on the trait's graceful-error defaults. A Reloaded
     > seed on the public network then started a watcher for every
     > watcher payload of its enabled UTXO coins, each failing its
     > taker-fee validation six times over a minute and stopping,
     > and started it again for the next copy of the payload. The
     > maintainer decided to withdraw the opt-in until the methods
     > exist (Decision BA); restoring it is part of D3.

     > **Reference position (passed the KDF Dirty Gate on 2026-11-04, measure 0.05; Spec Reader
     > 2026-11-04, rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02
     > §2.15A, identical at both).** The reference's UTXO-standard, QTUM
     > and BCH families opt in **with** implementations of the taker-fee
     > validation (R10b), the taker-payment validation, both preimage
     > creators and both preimage senders; the UTXO-standard family's
     > opt-in is further conditioned on the coin's key policy giving the
     > node its private key (a single key or a software-HD key), so a
     > hardware-wallet or external-signer coin opts out. The EVM family
     > implements the same methods but its opt-in is held behind a
     > build-environment flag and is off in released binaries. The
     > shielded, Tendermint, **Sia** and SLP-token families opt out and
     > carry the trait defaults -- so Reloaded's Sia opt-in above is
     > Reloaded-original, not parity. A reference node with `is_watcher`
     > set therefore does watch UTXO-family swaps, which answers the
     > question the 2026-10-30 amendment left open: restoring the three
     > families' opt-in (D3) is parity once their methods exist.

     > **Status note (2026-12-20, KDF Spec Reader, watcher round; passed
     > the KDF Dirty Gate on 2026-12-20, measure 0.02; attestation in
     > §9.15).** Two points of the note above do not hold
     > the same at both rows. §9.10A items 10, 11 and C have the
     > per-row detail: the key-policy condition on the UTXO-standard opt-in,
     > and what holds the EVM opt-in back.

R18. **`watcher_reward` field placeholder.** The codebase
     shall carry a `watcher_reward` boolean field on the
     V2-swap refund-argument structures. At the time of
     writing every construction site sets this field to
     `false`; coin implementations may read it but shall
     only ever observe `false`. The field is bound as an
     **interface** so that adding a per-network reward
     policy in the future is an additive change at known
     construction sites; activating the field is deferred
     work (D1).

     > *Pointer (2026-12-26, KDF Spec Reader; passed the KDF Dirty
     > Gate on 2026-12-26, measure 0.01).* Version-two swaps and watchers are re-checked at the
     > reference rows in [chapter 52](52-swap-v2-state-machine.md):
     > the status notes of that date after R56 (no switch, no watcher
     > topic) and after R51 (what a third node can do with the taker's
     > signed preimage message). The version-two EVM contracts accept a
     > claim or a refund only from the party it pays
     > ([chapter 17](17-swap-v2-evm-path.md), the status note of that
     > date after §17.2.2). No sentence of this chapter is changed.

## 9.10 Entry-Point Wiring

R19. **Inbound dispatch on prefix match.** The codebase's
     incoming gossip-message handler shall route any
     message whose topic begins with the watcher prefix
     (R2) to the substrate's signed-envelope decoder.

R20. **Outbound broadcast cadence.** A taker, after sending
     its payment on-chain, shall populate the watcher
     payload (§9.4) and publish it on the appropriate
     watcher topic at the bound re-broadcast interval (R13:
     10 s) until the swap concludes. The cadence ensures
     newly-joining watchers can pick up an in-flight swap.

R21. **Coin-activation-time subscription.** A node shall
     subscribe to a coin's watcher topic at coin-activation
     time, per R3.

R22. **Node-level switches (reference contract).** *(Passed the KDF Dirty
     Gate on 2026-11-04, measure 0.05; Spec Reader 2026-11-04, rows `v2.6.0-beta` and
     `v3.0.0-beta` of chapter 02 §2.15A, identical at both.)* Two
     top-level `MM2.json` booleans govern the substrate on a node:
     `is_watcher` (default `false`) makes the node **act** as a watcher
     -- it subscribes to each enabled coin's watcher topic (R21) and
     runs a state machine per accepted payload (R19) -- and
     `use_watchers` (default `true`) makes the node, as a **taker**,
     publish watcher payloads at all; with it `false` the taker builds
     no preimage and publishes nothing. The two are independent, and a
     coin pair additionally needs both coins' opt-in (R16).

R23. **A relay's handling of the two swap-helper topics (reference
     contract).** *(Passed the KDF Dirty Gate on 2026-11-04, measure 0.05; same provenance as R22.)*
     A node that receives a watcher-topic message processes it only when
     `is_watcher` is set, and **propagates it onward if it is a relay in
     every case**, processed or not. The transaction-helper topic of
     chapter 51 R50B is handled differently, and its reference
     behavior -- including a finding that makes it inert there -- is
     recorded under that rule.

     > **Status note (2026-12-20, KDF Spec Reader, watcher round; passed
     > the KDF Dirty Gate on 2026-12-20, measure 0.02; attestation in
     > §9.15).** "In every case" has one exception at the
     > reference rows: a node with `is_watcher` set does not propagate a
     > watcher-topic message it cannot decode. §9.10A item 20 has the
     > details, including how this combines with a relay's forwarding on
     > receipt (chapter 28 R11a).

R24. **The publishing side of the transaction-helper topic (reference
     contract).** *(Spec Reader 2026-11-07, rows `v2.6.0-beta` and
     `v3.0.0-beta` of chapter 02 §2.15A, identical at both; **passed the
     KDF Dirty Gate on 2026-11-07**, measure 0.02.)* The second swap-helper topic, `txhlp/<TICKER>` (chapter 51
     R50B), is fed by the legacy (v1) swaps and by the watcher, and by
     nothing else:

     1. *Which steps publish.* Every **spend of the counterparty's payment**
        and every **refund of the node's own payment** that a legacy swap
        or the watcher attempts, in the running swap, in the recovery of a
        stuck swap, and in the watcher's two actions:
        - maker: the spend of the taker payment (on the taker coin's
          topic), the refund of the maker payment (maker coin), and the
          recovery refund of the maker payment (maker coin);
        - taker: the spend of the maker payment (maker coin), the refund
          of the taker payment (taker coin), and the recovery spend of the
          maker payment and recovery refund of the taker payment (their
          coins' topics);
        - watcher: the maker-payment spend it performs for the taker
          (maker coin) and the taker-payment refund (taker coin).
        The topic is always that of the coin the transaction belongs to.
     2. *When.* Once after the attempt, in both outcomes: when the node's
        own broadcast succeeded, the transaction is published; when the
        attempt failed **with a built transaction at hand** (a broadcast
        the node's backend refused), that transaction is published all the
        same, so that another node may broadcast it; an attempt that
        failed before a transaction existed publishes nothing. There is no
        repetition and no re-broadcast interval (contrast R20).
     3. *What is never published.* The taker fee, the maker payment and the
        taker payment -- the node's own payments -- are not published; nor
        is anything from the v2 swap protocol (chapter 52), which uses the
        topic on neither side.
     4. *Coin kinds.* A transaction of any coin family is published except a
        Lightning payment, which has no broadcastable transaction; on a
        browser build nothing is excluded.
     5. *Envelope and key.* The message is the raw transaction bytes in the
        signed envelope of chapter 51 R43, signed by the key that signs the
        swap's own messages -- the swap's per-swap P2P key when it has one,
        otherwise the node key; the watcher signs with the node key.
     6. *Receiver.* What a receiving node and a relay do with the message,
        who subscribes, and the finding that leaves the topic inert at the
        reference, are bound in chapter 51 R50B and D6 and are not
        restated here.

> **Compatibility (this repository, 2026-11-07; not corpus-sourced).**
> Reloaded publishes at the same steps (chapter 51 R50B, Decision BB) and,
> unlike the reference receiver, unwraps the envelope before broadcasting.
> R24 records the reference's publishing side so that chapter 51 R50B's
> "publisher side is parity" has its contract written down.

## 9.10A Reference Answers of the 2026-12-20 Watcher Round

> **Status (2026-12-20; KDF Spec Reader, watcher round).** This is a reference
> record, read at the rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02
> §2.15A. The two rows behave alike in every item below except where an item
> names a difference. **Gate status: passed the KDF Dirty Gate on
> 2026-12-20, measure 0.02, no findings (chapter 01 R40).** The candidate it
> cleared is this section, together with the four status notes of 2026-12-20
> that point to it (under R3, R13, R17 and R23), the status note of the same
> date under chapter 51 R30, the addition of the same date to §9.13 and the
> footer item of the same date in §9.15. The clearance is complete and not
> pending. The scope attestation is in that footer item.
>
> The items record what the reference does. On their own they bind nothing
> in Reloaded. Where an item disagrees with an earlier sentence of this
> chapter, the earlier sentence stays as written and item C states the
> difference. Each item is numbered after the question of the project's
> watcher question batch that it answers. Two questions are held back from
> this round and are not answered here: watcher rewards, and the second
> swap-protocol version. This was a source reading only; nothing was run on
> a reference node.

**Item 1 — The watcher's check of the taker payment, UTXO families.**

1. *When.* After the fee state of R10b passes, the watcher waits once for the
   configured `wait_taker_payment` time (item 8; 60 seconds by default). It
   then fetches the taker payment through the coin's raw-transaction lookup,
   using the payload's payment identifier (R6b). A failed fetch is not
   retried. The watcher stops with an error outcome. A later copy of the
   payload can start a new watcher once this one has ended (R14).
2. *Confirmations and notarization.* The watcher requires the smaller of two
   counts: the confirmation count carried in the payload, and one. So it
   waits for zero confirmations or for one, never more. It requires
   notarization only when the payload says so; a payload without the value
   means not required. The confirmation and notarization settings of the
   watcher's own local coin configuration are not consulted. The wait polls
   every 15 seconds and gives up at the swap start time plus four fifths of
   the lock duration. A wait that gives up stops the watcher with an error
   outcome.
3. *What is checked.* Once the wait has passed, all of the following must
   hold:
   - every input of the taker payment is signed by the key that signed the
     payload (the input-ownership rule of R10b);
   - output 0 pays the pay-to-script-hash address of the standard swap HTLC.
     The watcher builds that HTLC from the taker lock time (swap start plus
     lock duration), the payload's secret hash, the payload signer's key as
     the refunding side and the payload's maker key as the claiming side;
   - the last data push in the first input's scriptSig of the refund
     template is exactly that redeem script;
   - when the watcher reads the coin through Electrum, the coin has SPV
     validation configured locally and the required count is not zero: an
     SPV proof of the payment.
4. *What is not checked.* The amount: the payload carries none, and no other
   source is used. Any output other than output 0. The taker-coin start block,
   which only sets where the search of item 2 starts. The claim template.

**Item 2 — The search for the spend of the taker payment, UTXO families.**

1. *Cadence and bound.* The watcher searches for a transaction that spends
   output 0 of the taker payment. It repeats the search every `search_interval`
   (item 8; 300 seconds by default) until the swap start time plus
   `refund_start_factor` × lock duration (1.5 by default) has passed. Then
   it moves to the refund (item 5). A search that fails, or finds nothing,
   is repeated after the interval.
2. *How the spend is found.* Each search first checks that output 0 still
   matches the HTLC of item 1, with the same keys and lock time. It then looks
   for a spending transaction:
   - through Electrum, by the history of that output script's hash
     (`blockchain.scripthash.get_history`), fetching each transaction listed;
   - through a native node, by the node's `listsinceblock` from the payload's
     taker-coin start block.
   A spending input whose third scriptSig element is the `OP_0` branch
   selector counts as the claim. One whose second element is `OP_1` counts as
   the refund. Anything else is a search error.
3. *Refund found.* If the taker has already refunded the payment, the watcher
   stops with the outcome "refunded by the taker" and broadcasts nothing.
4. *Claim found.* What the watcher does depends on when it finds the claim:
   - *Before the taker lock time:* the watcher fetches the maker payment on
     the maker coin, using the payload's maker-payment identifier (item 9).
     A failed fetch stops the watcher with an error, and it claims nothing.
     Otherwise it waits, polling at the search interval, for any spend of the
     maker payment. The wait lasts until the swap start time plus
     `wait_maker_payment_spend_factor` × lock duration (1.0 by default, so
     the taker lock time). If a spend appears, the watcher stops with the
     outcome "claimed by the taker" and broadcasts nothing.
   - *At or after the taker lock time, or with no spend by the end of that
     wait:* the watcher reads the secret from the claim of the taker payment
     and goes on to claim the maker payment (item 4). If it cannot read the
     secret, it stops with an error.
5. *Outcomes.* The reference has four successful outcomes: claimed by the
   watcher, refunded by the watcher, claimed by the taker, and refunded by the
   taker. Every other end is an error outcome. R12's "completed normally"
   covers the last two successful outcomes.

> **Code-quality finding (informative; trigger: apparent while reading).**
> The native-node search of item 2.2 uses a node call that, by the node's
> public interface, lists only transactions of the node's own wallet. The
> watcher does not add the HTLC address to that wallet. So unless the node's
> wallet already tracks that address, a native-mode reference watcher never
> finds the claim. It then goes on to the refund, which the chain refuses
> because the output is already spent. An Electrum-mode watcher has no such
> gap. A Reloaded watcher that wants native-node support needs a search that
> does not depend on the wallet: an address-indexed lookup, a block scan, or
> importing the address before it searches.

**Item 3 — How the taker builds the two UTXO templates.** This item adds to
R6b.

1. *Both templates.* Each has one input, which spends output 0 of the
   payment, and one output, which pays the taker's own address on that coin
   in the coin's standard output script for that address. Under an HD login
   that address is the coin's activated address (item 6). The output value is
   the payment output's value minus the fee. The taker signs the template with
   its HTLC key for that coin, using `SIGHASH_ALL` under the coin's own
   signature-version and fork-id rules.
2. *Fee.* The fee is the coin's HTLC-spend fee for a fixed size of 496
   bytes, at the watcher-template stage. On that stage a dynamic fee rate is
   raised by the coin's fee-volatility percentage, the same raise as at swap
   start. A fixed per-kilobyte rate is used unchanged. The fee is never below
   the coin's minimum relay fee. If the fee is not less than the output's
   value, the template cannot be built, and no watcher message is published
   (item 18).
3. *Claim template.* The taker builds it on the maker coin, and it spends the
   maker payment. Its HTLC parameters are the maker payment's lock time (the
   maker lock), the secret hash, the maker's maker-coin HTLC key as the
   refunding side and the taker's maker-coin HTLC key as the claiming side.
   Its lock time is the maker lock and its input sequence is final. Its
   scriptSig is incomplete: it holds a signature push and a redeem-script push
   only, with no secret and no branch selector.
4. *Refund template.* The taker builds it on the taker coin, and it spends the
   taker payment. Its HTLC lock time is the taker payment's lock time. Its
   transaction lock time is exactly that value; it is not moved to the chain's
   median time past. Its input sequence is final minus one. Its scriptSig is
   complete: signature, the `OP_1` branch selector, redeem script.

**Item 4 — Inserting the secret into the claim template.** The watcher
replaces the scriptSig of the template's first input with four elements: the
template's first push (the signature), then the secret, then `OP_0`, then the
template's second push (the redeem script). So the secret goes between the
signature and the redeem script; it is not appended to the redeem script. Any
further element of the template's scriptSig is dropped. Nothing else changes:
outputs, fee, lock time, sequence and signature are the template's own. The
signature stays valid because the signature hash of a P2SH spend commits to
the redeem script and not to the scriptSig. The watcher then broadcasts the
transaction through the coin's backend. If the backend refuses it, the
watcher publishes the transaction on the transaction-helper topic (R24) and
stops with an error. It does not retry and does not rebuild the transaction.

**Item 5 — The refund.** The watcher enters the refund at the swap start time
plus `refund_start_factor` × lock duration (item 2.1). It then repeats the
taker coin's refundability check for the taker payment's lock time. This is
the same check the node uses for its own refunds of that coin (chapter 51
R88): for the UTXO families, the lock time must be strictly below the chain's
median time past, and KMD has its further condition. The watcher sleeps for
the time the check names and asks again. A check that fails is repeated every
30 seconds, with no bound. When the payment is refundable, the watcher
broadcasts the refund template exactly as it received it. If the backend
refuses it, the watcher publishes it on the transaction-helper topic and
stops with an error; it does not retry. If the broadcast succeeds, the
watcher publishes it on that topic and stops with the outcome "refunded by
the watcher".

**Item 6 — Which keys are used under HD.**

1. *The taker-coin key.* For the UTXO families the swap's HTLC key is not
   derived per swap. It is the coin's activated key: the node's key under a
   single-key login, and under HD the key of the address that the coin's
   activation selected (chapter 51 R74). The taker's HTLC key for the taker
   coin does three things:
   - it signs the payload envelope (the swap's per-swap P2P key and the
     node key are not used for this);
   - the gossip message's source identity is derived from it;
   - the watcher uses it as the taker's key in every check: it must have
     signed all inputs of the fee transaction (R10b) and of the taker
     payment (item 1), and it is the refunding side of the taker-payment
     HTLC.
2. *The template keys.* The taker's maker-coin HTLC key signs the claim
   template, and the taker-coin key signs the refund template. Each template
   pays to the activated address of its own coin. The watcher checks neither
   template's signing key.
3. *The maker key.* The payload's maker key is the maker's **maker-coin** HTLC
   key (R6b). The watcher also uses that key as the maker's key in the
   taker-coin HTLC (items 1 and 2).
4. *For a Reloaded HD taker.* A reference watcher accepts the payload when
   all of the following hold:
   - the envelope is signed with the taker-coin key that is the refunding
     side of the taker payment;
   - that key signed every input of the fee transaction and of the taker
     payment;
   - the maker-key field carries the maker's maker-coin HTLC key.

   Chapter 51 R74's compatibility note records that Reloaded's v1 HTLC keys
   differ from the reference's under HD for some coins. Where they differ,
   the first two conditions are what decides acceptance.

> **Code-quality finding (informative; trigger: contradiction apparent side
> by side).** Item 6.3 makes the reference watcher work only when the maker's
> HTLC keys on the two coins are equal. That holds under a single-key login.
> Under HD it holds only when the two coins share the same derivation path to
> the activated key (chapter 51 R74). For an HD maker whose two coin keys
> differ, the reference watcher's check of the taker payment fails, and it
> stops without helping. A Reloaded watcher that wants to cover such swaps
> needs the maker's taker-coin key as well. The legacy payload has no field
> for it, so this belongs to the Reloaded-original envelope extensions.

**Item 7 — Taker-side events.**

1. *`WatcherMessageSent`.* The taker records it as a success event in
   `STAGE-SEND-TAKER-PAYMENT`, right after `TakerPaymentSent` and in the same
   step. It records it only when all of the following hold:
   - `use_watchers` is on;
   - both coins opt in (R16);
   - both templates were built.

   Its data is a two-element array: the claim template's bytes, then the
   refund template's bytes. Each is a JSON array of byte values, not a hex
   string, and either can be `null`. The event is recorded once. When the
   swap is loaded again, the templates are taken from this event's data and
   are not built again.
2. *`MakerPaymentSpentByWatcher` and `TakerPaymentRefundedByWatcher`.* The
   taker records these only while it loads a saved swap at start-up, never
   while a swap is running. It does so only when the record holds
   `WatcherMessageSent` and both coins opt in. In release builds it does so
   only once the swap start time plus one lock duration (the taker lock time)
   has passed. For the refund stages the bound is the swap start time plus
   1.5 × lock duration. These factors are the defaults; the operator's
   `watcher_conf` does not change them. Depending on the stage at which the
   swap resumes, the taker then looks for a watcher's action:
   - *At `STAGE-AWAIT-TAKER-PAYMENT-SPEND`.* The taker searches for a spend of
     its own taker payment.
     - If it finds a claim, it records `TakerPaymentSpent` with the secret
       read from that claim. It then looks at the maker payment. A claim of
       the maker payment whose output 0 pays the taker's own address is
       recorded as `MakerPaymentSpentByWatcher`, and the swap resumes at
       `STAGE-CONFIRM-MAKER-PAYMENT-SPEND`. If the maker payment is not
       claimed, the swap resumes at `STAGE-SPEND-MAKER-PAYMENT`. If the maker
       payment was refunded, the swap fails to load.
     - If it finds a refund of the taker payment whose output 0 pays the
       taker's own address, it records `TakerPaymentRefundedByWatcher` and
       the swap resumes at `STAGE-FINISH`.
     - If it finds nothing, the swap resumes as recorded.
   - *At `STAGE-SPEND-MAKER-PAYMENT`.* The same look at the maker payment.
   - *At `STAGE-REFUND-PREPARE` or `STAGE-REFUND-EXECUTE`.* If the taker
     payment was refunded as above, the taker records
     `TakerPaymentRefundedByWatcher`. If it was claimed, the swap fails to
     load. If neither is found, the swap resumes as recorded.
   - *Any other stage:* nothing changes.

   The data of `MakerPaymentSpentByWatcher` is the claim's transaction
   identifier (`tx_hex`, `tx_hash`). The data of
   `TakerPaymentRefundedByWatcher` is the refund's identifier, or `null`.
   Each event is saved at once. A found transaction whose output 0 does not
   pay the taker's own address makes the swap fail to load. The events record
   what happened, not who did it: a matching claim or refund is recorded as a
   watcher's, whoever broadcast it.
3. *Vocabularies.* The `success_events` array has 14 entries when the swap
   uses watchers: the 12 watcher-free entries plus `WatcherMessageSent` and
   `MakerPaymentSpentByWatcher`. The `error_events` array has the same 17
   entries in both cases, `TakerPaymentRefundedByWatcher` among them. The
   taker chooses the success list when it first writes the swap's record: the
   watcher list if `use_watchers` is on and both coins opt in. The list does
   not depend on whether a watcher message is sent later. This agrees with
   chapter 51 R32A. The publicly documented 13-entry list matches neither
   row's output, and the corpus cannot say what that list was taken from.

**Item 8 — Configuration keys.** At neither row does the coins file have a
watcher key. `MM2.json` has three watcher keys:
- `is_watcher` (R22);
- `use_watchers` (R22);
- `watcher_conf`, an object with four numeric members:
  - `wait_taker_payment`: seconds, 60 by default (item 1.1);
  - `wait_maker_payment_spend_factor`: a factor of the lock duration, 1.0 by
    default (item 2.4);
  - `refund_start_factor`: a factor of the lock duration, 1.5 by default
    (items 2.1 and 5);
  - `search_interval`: seconds, 300 by default (item 2.1).

A missing member takes its default. A member of the wrong type anywhere in the
object replaces the whole object with the defaults. Unknown members are
ignored. The object is read each time a watcher starts, and it applies to that
watcher. The taker's own detection of item 7.2 always uses the defaults. The
retry budget of the fee validation (R13) and the six-hour entry expiry (R15)
are fixed and have no keys. No other watcher configuration key exists at
either row. *This repository (checked 2026-12-20; not corpus-sourced):* it
reads no `watcher_conf` key.

**Item 9 — The maker-payment field.** The payload's maker-payment identifier
carries the maker payment's 32-byte identifier, in the orientation of R6b:
the displayed, reversed transaction id for a UTXO coin, and the Keccak hash in
natural order for an EVM coin. It is taken from the maker payment that the
taker recorded. Admission does not check its length. The watcher uses the
field only in the first case of item 2.4, to fetch the maker payment. There,
a value the coin's lookup refuses stops the watcher without claiming (the
UTXO lookup needs exactly 32 bytes), and so does a payment that cannot be
found. When the claim of the taker payment is found at or after the taker
lock time, the field is not used.

**Item 10 — The EVM watcher.**

1. *Contract methods.* The watcher always uses the reward form of the swap
   contract's methods:
   - it claims with `receiverSpendReward` and refunds with
     `senderRefundReward`;
   - it decodes the payment's call input as `ethPaymentReward` for the coin,
     and as `erc20PaymentReward` for a token.

   Before it sends either call, it reads the payment's state through the
   contract's `payments` view, and it goes on only while the state is "sent".
   The call goes to the contract that the payment transaction called. The
   watcher signs the call with its own account key on that chain, pays the
   gas, and uses the coin's gas limit for that operation.
2. *Claim arguments.* In order:
   - the payment id, from the payment call;
   - the amount: the transaction value for the coin, or the call's amount
     for a token;
   - the secret;
   - the token address (zero for the coin);
   - the sender: the payment transaction's sender;
   - the receiver: the address of the payload signer's key, that is the
     taker;
   - the payment call's three reward arguments, copied unchanged.
3. *Refund arguments.* In order:
   - the payment id;
   - the amount, as for the claim;
   - the secret hash, from the payment call;
   - the token address;
   - the sender: the payload signer's address;
   - the receiver, from the payment call;
   - the three reward arguments, copied unchanged.

   This record does not cover who pays the reward, how much, or how its
   recipient is bound. Those are the held-back reward question.
4. *Opt-in.* At both rows the EVM opt-in is decided at run time. It is on
   when the process environment variable `USE_WATCHER_REWARD` is set, to any
   value, and off otherwise. At `v2.6.0-beta` the EVM watcher methods are
   always compiled in. At `v3.0.0-beta` they are compiled in only by a
   non-default build feature. Without that feature, the EVM coin carries the
   trait defaults even when the variable is set.
5. *Contract interface at `v3.0.0-beta`.* At `v3.0.0-beta` the swap-contract
   interface bundled with the build no longer has any of the reward-form
   methods. So even a build that has the feature cannot encode either watcher
   action. At `v2.6.0-beta` the bundled interface has them.

> **Status note (2026-12-26, KDF Spec Reader, watcher-families round;
> passed the KDF Dirty Gate on 2026-12-26, measure 0.02; attestation in
> §9.15).** The reward question that item 10.3 and
> item 15 hold back is answered in §9.10C, items E1 to E9. This item's text
> stays as written.

**Item 11 — Tokens.** QRC20 opts out at both rows: it keeps the trait default
and implements no watcher method. An ERC-20 token is the same coin
implementation as its EVM platform coin, so it follows item 10 exactly: the
same environment variable at both rows, and the same build feature at
`v3.0.0-beta`. The EVM watcher methods refuse the NFT kinds. SLP opts out, as
R17's note says, and so do Lightning, the shielded coin, Tendermint and Sia.

**Item 12 — Watcher-topic subscription at relays and seeds.** A reference node
subscribes to a coin's watcher topic only when both hold:
- `is_watcher` is set;
- the coin was activated through the legacy `enable` RPC, the native-daemon
  route.

Activation through the legacy `electrum` RPC, or through any task-based or v2
activation method, subscribes to nothing. The same route subscribes to the
transaction-helper topic, and only for a native-mode UTXO coin. So a reference
relay or seed without `is_watcher` never subscribes to watcher topics.
Delivery to it and through it rests on chapter 28 R11a: a relay passes a
message to its consumer whether or not it is subscribed, and forwards it. A
non-relay forwards nothing. A relay with `is_watcher` set processes every
watcher message delivered to it, subscribed or not. The following is an
inference from the public gossipsub specification and was not checked further
in this round: a non-relay watcher whose coins were not activated through
`enable` receives no watcher messages.

Chapter 51 R50B's reference note says that a relay which is not subscribed
does not forward transaction-helper messages. That sentence and chapter 28
R11a's delivery to an unsubscribed relay cannot both hold. This round relied
on R11a and did not settle the conflict for the transaction-helper topic.

**Item 14 — Watcher jobs are not persisted.** A watcher's jobs live in memory
only: the running watcher and its de-duplication entry (R14, R15). Nothing is
written to storage, and a restarted watcher has no record of earlier jobs.
When an online taker publishes its payload again (item 18), the restarted
watcher treats the copy as a new payload: it admits it again (item 16) and
runs it from the first state. That works only while the age check of R10b
still passes, that is while the fee transaction's lock-time field is no older
than the lock duration. A taker that has gone offline publishes nothing more,
so a restarted watcher cannot pick up that taker's swap again.

**Item 15 — The maker side.** The maker publishes nothing on a watcher topic.
It has no handler for watcher messages, and its swap logic reads neither
`is_watcher` nor `use_watchers`. The node's own watcher skips a payload whose
swap id is one of the node's own legacy swaps (item 16). The maker's other
watcher-related surface is reward-related payment arguments. They belong to
the held-back reward question and are not described here. The maker's
publications on the transaction-helper topic are those of R24.

**Item 16 — Admission and limits.** At both rows there is no cap on running
watchers, neither per publisher nor in total, and no per-publisher throttling.
A node admits a payload only when all of the following hold:
- `is_watcher` is set;
- the envelope decodes and its signature verifies (item 20);
- the lock duration is exactly 7,800, 31,200 or 78,000 seconds: the
  reference's standard payment lock duration and its fourfold and tenfold
  multiples, in release builds;
- the swap id is not one of the node's own legacy swaps;
- no watcher for the same fee identifier is running on this node (R14, R15);
- the fee field is 32 bytes (R6a);
- both coins are enabled locally and opt in (R16).

A payload that fails any of these is dropped. A copy of a payload whose
watcher is already running is dropped silently. Each admitted fee identifier
starts its own watcher.

> **Code-quality finding (informative; trigger: the source states the gap).**
> The reference's own source marks two checks as incomplete: the admission
> checks before a watcher starts, and the absence of any validation of the
> maker payment. Two observable consequences follow:
> - a publisher can start one watcher per fee identifier it makes up, and
>   each such watcher costs the RPC lookups of the fee-validation retry
>   budget (R13, R10b) before it stops;
> - the claim depends on a maker payment the watcher never checked (items 1.4
>   and 9).
>
> A Reloaded watcher should bound admissions per publisher and in total
> before it accepts envelope extensions. On the wire this is parity-neutral,
> because a refused payload changes nothing a peer validates.

**Item 18 — When the taker hands off to watchers.**

1. *First message.* The taker publishes one watcher message as soon as the
   taker payment's broadcast has returned. This happens inside
   `STAGE-SEND-TAKER-PAYMENT`, before that step's events are saved. The legacy
   taker never waits for its own payment's confirmations, so this message
   comes before any confirmation wait. The watcher's own wait of item 1 comes
   later.
2. *Repeats.* In `STAGE-AWAIT-TAKER-PAYMENT-SPEND` the taker publishes the
   message again every 600 seconds. The first repeat comes 600 seconds after
   the stage begins, not at once.
3. *End.* Publication stops when that stage ends. It ends when the claim of
   the taker payment is found, or when the wait reaches the taker payment's
   lock time and the swap moves to the refund chain. It also stops when the
   swap or the node stops. Nothing is published in later stages: not during
   the claim, the refund wait or the refund.
4. *After a restart.* A swap that resumes in that stage with the templates
   recorded (item 7.1) publishes again on the 600-second cadence, the first
   message 600 seconds after the stage begins. There is no immediate single
   message on resumption.
5. *Without templates.* A swap without recorded templates publishes nothing.
   This covers the case where building a template failed (item 3.2).

R13's 10-second interval is Reloaded's own value. The reference interval is
the one chapter 51 R30 already states.

**Item 19 — The watcher's own transactions on the transaction-helper topic.**
This confirms R24 item 1 and item 5 for the watcher. The watcher's claim goes
on the maker coin's topic and its refund on the taker coin's topic. Each is
published once after the attempt, whether the broadcast succeeded or the
backend refused a transaction that had been built. The envelope is signed with
the node's own key, which belongs to no swap, never with the taker's key. The
transactions themselves are signed as follows. A UTXO transaction carries only
the taker's signature, and the watcher signs nothing in it. An EVM call is
signed by the watcher's own account key (item 10.1).

**Item 20 — A payload the watcher cannot decode.**

1. *Encoding.* The envelope and the payload are MessagePack, through the
   public `rmp-serde` crate at version 0.14.4, which both rows pin. The signed
   wrapper holds three things: the signer's public key, the signature and the
   payload bytes. The payload is the message enum, encoded as a map with one
   entry: the variant's index (0 for the taker payload of R6) maps to the
   variant's data. The taker payload is a record encoded by position, as an
   array, in this order:
   1. swap id;
   2. secret hash;
   3. claim template;
   4. refund template;
   5. swap start time;
   6. lock duration;
   7. taker-coin ticker;
   8. fee identifier;
   9. taker-payment identifier;
   10. taker-coin start block;
   11. taker-payment confirmations;
   12. taker-payment notarization flag (nil when absent);
   13. maker-coin ticker;
   14. maker key;
   15. maker-payment identifier;
   16. maker-coin start block.
2. *What fails.* Decoding fails on:
   - a signature that does not verify;
   - a variant index other than 0;
   - a variant map with more or fewer than one entry;
   - a record with fewer positions than these;
   - a value of the wrong type.

   At these rows the decoder reads the record's declared positions and
   ignores further trailing positions, so a record with extra trailing
   elements decodes and the extras are dropped.
3. *What happens.* A message that fails to decode is dropped with an error
   line in the log. The publisher is not banned, penalized or scored: no
   peer scoring is configured at either row. At a node with `is_watcher`
   set, a message that fails to decode is not passed on by the consumer's
   propagate call, even when the node is a relay. A relay's forwarding on
   receipt (chapter 28 R11a) still happens before that call, so a relay
   forwards such a message once rather than twice. A node without
   `is_watcher` does not decode watcher messages, and a relay forwards them
   as R23 says.

So a Reloaded-only variant on the legacy topic is dropped by reference
watchers, with no penalty to the publisher. A Reloaded-only field appended at
the end of the record is ignored by them.

**Item 21 — Template outputs.** The reference watcher checks neither
template's outputs (their count, destinations or values), its fee or its lock
time. It broadcasts the refund template exactly as it received it, and the
claim template with only its first input's scriptSig rebuilt (item 4). Its
only check on a template is the redeem-script push of the refund template
(item 1.3). Of the claim template it uses only the first two pushes. The
chain enforces the taker's `SIGHASH_ALL` signature over every output, so any
output a template carries was signed by the taker. The reference taker's
detection after restart (item 7.2) checks only that output 0 of a found claim
or refund pays the taker's own address. It looks at no further output. A
found transaction whose output 0 is not the taker's makes the swap fail to
load. So a UTXO template with more outputs after output 0 passes both a
reference watcher and a reference taker's restart, as long as output 0 stays
the taker's. An EVM watcher builds its own calls (item 10), so this question
does not arise there.

**Item C — Where this record differs from earlier text of this chapter.** The
earlier text stays as written (chapter 01).
- *R3, R21 and R22:* "subscribes at activation" holds at the reference
  only for the route that item 12 names.
- *R12:* the reference has four successful outcomes and one error outcome
  (item 2.5).
- *R13 and R20:* the reference cadence is a single message and then a
  600-second repeat, which ends with the wait for the spend (item 18).
  Reloaded's 10 seconds is a Reloaded value and not parity.
- *R17, the reference-position note:* at `v3.0.0-beta` the UTXO-standard
  opt-in depends on the key policy, as that note says. At `v2.6.0-beta` it is
  unconditional. The observable result is the same: at `v2.6.0-beta` a UTXO
  coin whose key policy withholds the private key cannot derive the swap's
  HTLC key, so it cannot run a swap at all. The note's "build-environment
  flag" for EVM is precisely the run-time variable of item 10.4, plus, at
  `v3.0.0-beta` only, a build feature.
- *R23:* the exception of item 20.3.
- *R6b, R10b, R22 and R24* otherwise agree with this record.

## 9.10B Reloaded Binding for v1 Taker Watchers (2026-12-22)

> **Status note (2026-12-22, Reloaded-original, clean side; maintainer
> decisions of 2026-12-22).** This section states what Reloaded binds for v1
> taker watchers and for watcher jobs kept over a restart. The plan
> `docs/plans/v1-taker-watchers.md` carries the work split and the reasons.
> The inputs are §9.10A as it passed the KDF Dirty Gate on 2026-12-20, the
> maintainer's decisions and this workspace's own code. No other reference
> input was consulted. Where this section and §9.10A agree, the binding is
> parity. Where they differ, the difference is named and is Reloaded's own.
> No Dirty Gate pass is needed. Earlier text of this chapter stays as
> written. Where it disagrees with this section, this section binds for the
> families of B1.

B1. **Families.** UTXO-standard (when the coin holds its private key: a
    single key or a software HD key, not a hardware or external signer),
    BCH and QTUM opt in (items 10 and 11), once their coin methods (B3) exist.
    No other family opts in. Siacoin's opt-in (R17) is withdrawn until a
    Siacoin analysis, because it has no claim template.

B2. **Message.** The payload is the 16-position record of item 20, signed
    with the taker's taker-coin HTLC key (item 6.1). The fee field and both
    payment fields carry 32-byte identifiers (R6a, R6b). A no-fee swap
    carries an empty fee field (R10a). The claim template is built on the
    maker coin and the refund template on the taker coin, as item 3
    describes them, including the fixed fee for 496 bytes.

B3. **Coin methods.** The fee check (R10b), the payment check (item 1), both
    templates (item 3), the secret insertion (item 4) and the spend search
    (item 2.2) behave as §9.10A records. Reloaded differences:
    - a failed fetch of the taker payment is tried again until the swap start
      plus 4/5 of the lock duration (item 1.1 fetches once);
    - on a native node the spend search does not use the node's wallet, so
      it does not depend on which addresses that wallet tracks, and it needs
      no transaction index. It first asks whether the output is still
      unspent (`gettxout`); if so, the answer is "not spent", and only this
      answer gives "not spent". Otherwise it reads the blocks from the
      taker-coin start block on, with their transactions decoded by the node
      (`getblock` at verbosity 2; where that is missing, the block's
      transaction identifiers and `getrawtransaction` with the block hash),
      so no block layout is parsed. On later searches it reads only the
      blocks it has not read yet. When the blocks hold no spend, it reads the
      node's mempool. A node that offers neither way to read a block gives
      undetermined. The same search, from the maker-coin start block, serves
      the wait for a spend of the maker payment (B8);
    - a lookup that fails is an error or undetermined, never "not spent".

B4. **Switches and configuration.** `is_watcher` (default false) and
    `use_watchers` (default true) are read as R22 says. `watcher_conf` has
    the four members of item 8 with their defaults. A member of the wrong
    type replaces the whole object with the defaults, and unknown members
    are ignored. Without `is_watcher` a node decodes no watcher message and
    starts no job. A relay forwards a watcher message as R23 says, whether
    it is subscribed to the topic or not. A message that does not decode is
    forwarded once (item 20.3). A watcher is allowed in the browser build.

B5. **Subscription.** A node with `is_watcher` subscribes to
    `swpwtchr/<TICKER>` for each opting-in coin on every activation route.
    Item 12 records only the `enable` route; the other routes are Reloaded's
    own.

B6. **Admission.** In this order: the fee field is 32 bytes; in a release
    build the lock duration is 7,800, 31,200 or 78,000 s; the swap is not one
    of the node's own; both coins are enabled and opt in; the limits below;
    no running job with the same fee identifier, publishing key and
    taker-payment identifier. Reloaded differences from item 16:
    - the job entry is keyed by those three values, not by the fee identifier
      alone;
    - limits, counted only after a job's fee check has passed: 64 jobs per
      publishing key and 512 in total; at most 64 fee checks running and 256
      payloads queued, the rest dropped with one log line per minute.

B7. **A payment not yet on the chain.** A taker publishes once before its
    payment broadcast (B10). A watcher that receives such a message while the
    taker payment is not yet on the chain neither refuses nor drops the job.
    It keeps the job and looks for the payment again at the payment check's
    poll interval, within the job's bounds: the payment check's limit of B3
    and the job's end (B9). Admission (B6) does not look at the taker
    payment.

B8. **The job.** It runs items 1, 2, 4 and 5 with these Reloaded additions:
    - *The wait for the taker's own claim (item 2.4).* When the claim of the
      taker payment is found before the taker lock time, the watcher fetches
      the maker payment and waits for a spend of it until the swap start plus
      `wait_maker_payment_spend_factor` times the lock duration. A failed
      fetch is tried again at the search interval until that wait ends; then
      the watcher claims. Item 2.4 ends the job with an error on a failed
      fetch.
    - *After a refund.* The refund does not end the job. The job follows the
      taker payment's output until one spend of it is final at the swap's
      confirmation count. If that spend is the maker's claim, the job reads
      the secret and claims the maker payment for the taker.
    - *Refused broadcasts.* A claim or refund that the backend refuses is
      published on the transaction-helper topic (item 19) and then sent again,
      as the same bytes, at each search interval until it is in the chain,
      someone else spent the output, or the job ends.
    - *Outcomes.* The four successful outcomes and the error outcome of item
      2.5. A watcher's transaction counts as done only at the swap's
      confirmation count.

B9. **The job's end.** A job ends when it is settled (a final spend of the
    taker payment, and after a claim the final claim of the maker payment) or
    at the taker lock time plus 30 days, whichever comes first. A job that
    reaches that limit unsettled ends with the error outcome. The reference
    ends a job at the refund or at one refused broadcast.

B10. **Publication.** The taker publishes once after the signed taker payment
    is saved and before it is broadcast, once right after the broadcast
    returns, and at once when a swap resumes in the wait for the spend. It
    then repeats every 60 seconds while it waits for the spend; once watcher
    jobs are kept over a restart (B12), every 600 seconds. Publication ends
    when the wait for the spend ends. This replaces the 10-second interval of
    R13 and R20 for these families. Item 18 publishes once after the
    broadcast and then every 600 seconds; the copy before the broadcast, the
    copy on resume and the 60-second interval are Reloaded's own. Each saved
    version of the payment (a send refused for a fee below the node's minimum
    is signed again with a new identifier) gets its own copy before its
    broadcast.

B11. **The taker's record.** `WatcherMessageSent` is recorded right after
    `TakerPaymentSent`, with both templates (item 7.1), when `use_watchers` is
    on, both coins opt in and both templates were built. A resumed swap reuses
    the recorded templates. A record without data resumes and publishes
    nothing. A watcher's action is recorded as item 7.2 describes, with these
    Reloaded differences:
    - the look at start-up has no time bound;
    - the swap also looks while it runs: a watcher's claim as the node records
      it today, and a refund of its payment that pays the taker and that the
      taker did not send, recorded as `TakerPaymentRefundedByWatcher`;
    - where item 7.2 makes the swap fail to load, the swap logs a warning and
      resumes as recorded.
    The `success_events` and `error_events` lists are not changed by this
    work.

B12. **Jobs over a restart.** Reloaded keeps watcher jobs in the node's swap
    database on native builds; item 14 keeps none. A job is stored once its
    fee check has passed, keyed by fee identifier, publishing key and
    taker-payment identifier. The row holds the job's end (B9) and the
    furthest check that passed. At start-up a stored job resumes after that
    check, with deadlines counted from the swap start, and the fee age check
    of R10b does not refuse it. Templates are stored, never a secret. A job is
    deleted 7 days after its end. The browser build keeps jobs in memory
    only.

B13. **Tests this section adds** (beside those of the plan). A job received
    before its taker payment exists, whose payment appears later, runs to its
    outcome (B7). A payload with a different taker-payment identifier from a
    running job's starts its own job (B6). An unknown message variant is
    forwarded once and starts no job (B4). On a native node, a claim mined
    before the job started is found (B3).

> **Status note (2026-12-22, Reloaded-original, clean side; maintainer
> decision of 2026-12-22).** This note adds to B3 and B6; their text stays
> as written. The payment check (item 1) and the fetch of the maker payment
> (B8) look a transaction up by its identifier, as item 1.1 records. A
> coin's own daemon answers that lookup for a mined transaction only when it
> keeps a transaction index. So a coin read through its own daemon takes
> watcher jobs only when that daemon keeps one:
>
> - *Detection.* The node asks the daemon which indexes it keeps
>   (`getindexinfo`), where the daemon has that call. A transaction index
>   that is present and synced counts as kept. Where the call is missing,
>   the node looks up, by identifier alone, a transaction mined some blocks
>   below the tip none of whose outputs is unspent (an older daemon serves a
>   transaction that still has an unspent output without any index). A
>   served transaction counts as kept, and a refusal as not kept; the search
>   for such a transaction is bounded. Any other answer,
>   including an index that is not yet synced or a lookup that fails or is
>   unclear, counts as not kept. The answer is kept for a while and asked
>   again later, so a daemon that finishes building its index starts taking
>   jobs without a restart. A coin read through Electrum needs no detection.
> - *Admission.* In B6, after "both coins are enabled and opt in", a payload
>   is refused when either coin is read through a daemon that does not keep
>   a transaction index. The refusal is logged with the coin and this reason,
>   at most once per coin per hour.
> - *Spend searches.* B3's search of the spends stays as written; it needs
>   no transaction index.
> - *Operators.* The operator documentation of the release that switches
>   watchers on states that a watcher on a coin's own daemon needs that
>   daemon to keep a transaction index.

> **Status note (2026-12-23, Reloaded-original, clean side; maintainer
> decisions of 2026-12-23).** This note adds to B6 and B8; their text stays
> as written.
>
> - *A start in the future (B6).* Right after the lock-duration step, a
>   payload is refused when its swap start time lies more than 10 minutes
>   ahead of the node's clock. The start time sets the payment check's limit
>   and the job's end (B9), so without this step a payload with a start far
>   in the future would hold a job, and its place in the limits, for as long
>   as the start says. The step reads only the payload.
> - *Sending again after acceptance (B8).* Besides a claim or refund that
>   the backend refused, the watcher sends its claim or refund again, as the
>   same bytes, whenever a later round finds the output it spends determined
>   not spent (a transaction the backend accepted can still leave the
>   mempool). This ends under the same conditions as the resend of a refused
>   transaction: the transaction is in the chain, someone else spent the
>   output, or the job ends. The transaction is not published on the
>   transaction-helper topic again.

> **Status note (2026-12-23, Reloaded-original, clean side; maintainer
> decision of 2026-12-23).** This note adds to B2 and B8; their text stays
> as written. Under an HD login a maker's HTLC key on each coin is the key
> at that coin's own path (chapter 51 R74), so its two keys differ when the
> coins use different derivation paths, which is the normal case. The
> payload of item 20 carries only the maker-coin key, and a watcher that
> uses it for the taker-coin HTLC too (item 6.3) refuses every such swap.
>
> - *A 17th position (B2).* A Reloaded taker appends one position to the
>   record of item 20: the maker's **taker-coin** HTLC key, the claiming
>   side of the taker payment. Positions 1 to 16 stay as item 20 lists
>   them. Item 20.2 records that a reference watcher ignores trailing
>   positions; a lab check against a reference watcher confirms this before
>   the taker side that fills the 17th position is merged.
> - *The watcher's use (B8).* A Reloaded watcher that receives the 17th
>   position uses it as the maker's key wherever the taker-coin HTLC is
>   built or checked: the check of the taker payment, the search for its
>   spend and the refund. The maker-coin key of position 14 stays the
>   maker's key on the maker coin. A payload without the 17th position (a
>   reference taker, or a Reloaded taker before this note) is handled as
>   item 6.3 says, with the maker-coin key on both coins. A 17th position
>   that is not a usable key fails the check of the taker payment.
> - *Who covers which swap.* A swap whose maker holds two different keys
>   is covered by Reloaded watchers only; a reference watcher still refuses
>   it. A swap whose maker holds one key is covered by both.

> **Status note (2026-12-23, Reloaded-original, clean side; maintainer
> decision of 2026-12-23).** This note adds to B1 and B5; their text stays
> as written.
>
> - *The key condition covers all three families (B1).* A coin of the
>   UTXO-standard, BCH or QTUM family opts in only when it holds its private
>   key: a single key or a software HD key. A coin signed by a hardware or
>   external signer does not opt in, whichever of the three families it
>   belongs to. B1's wording attached the condition to UTXO-standard alone.
> - *The watcher role (B5).* The same opt-in decides a watcher's
>   subscription and its admission (B6, "both coins are enabled and opt
>   in"). A watcher node therefore does not watch a coin it activated with a
>   hardware signer, although a watcher signs nothing. This is accepted for
>   step 1.

> **Status note (2026-12-24, Reloaded-original, clean side; maintainer
> decision of 2026-12-24 on the duplicate rule).** This note adds to B10 and
> B12; their text stays as written.
>
> - *Where jobs are kept (B12).* B12 says "the node's swap database". Chapter
>   44 R44.9.5 allows no Reloaded table in `MM2.db` and no ledger state after
>   15, so the jobs are kept in a Reloaded-own file,
>   `RELOADED_WATCHER_JOBS.db`, in the same per-wallet directory as `MM2.db`.
>   It has its own layout version, and a file with a newer layout is
>   refused and left untouched. A node that is not a watcher never creates
>   the file. A file that cannot be opened leaves the node starting, with
>   its jobs kept in memory only.
> - *The duplicate rule (B12).* A stored job refuses a payload with the same
>   key, whether the job runs or ended, until its row is deleted 7 days after
>   the job's end. A watcher that keeps its jobs in memory only (item 14)
>   starts a new job when the same payload comes again after a job ended.
>   The maintainer accepted the 7-day refusal on 2026-12-24.
> - *What a resumed job does.* A resumed job counts toward the job limits of
>   plan D6 but is not refused by them, and the transaction-index condition
>   of the note of 2026-12-22 applies at every resume. A job that ends
>   because the node stops does not store its end, so it resumes after the
>   restart. A row that cannot be read is ended with the error outcome, and
>   the other rows still resume.
> - *The stored payload.* The payload is stored re-encoded from its decoded
>   form, so positions after the 17th are not kept. A later position needs
>   the stored form changed to the received bytes.
> - *The interval (B10).* With jobs kept over a restart, the taker repeats its
>   payload every 600 seconds.

> **Status note (2026-12-24, Reloaded-original, clean side): listing the
> stored jobs.** This note adds to B12; its text stays as written.
>
> - The method `watcher::jobs` (mmrpc 2.0, native builds only) lists the
>   stored jobs one page at a time: swap id, coins, state, the job's end,
>   when and how it ended, and the id of the watcher's own claim or refund.
>   It shows no payload, no template, no key and neither the fee nor the
>   payment identifier.
> - It opens the file read-only and never creates it, so it works on any
>   node, and a node that is not a watcher still creates no file. A missing
>   file gives an empty list; a newer layout and an unreadable file are
>   errors. A row this build cannot show is skipped with one warning per
>   call, and the count of the list still includes it.

> **Status note (2026-12-26, Reloaded-original, clean side; maintainer
> decision of 2026-12-26): the maker's claim is sent again.** This note adds
> to B8 and B9; their text stays as written.
>
> - *What.* Once the watcher has found the maker's claim of the taker
>   payment, it keeps that transaction's bytes. While that claim is not final
>   at the swap's confirmation count, the watcher broadcasts the same bytes
>   again at each search interval: during the wait for the taker's own claim
>   (item 2.4, B8) and during the wait for the claim of the maker payment to
>   become final, whether that claim is the watcher's own or the taker's.
>   The first send comes one search interval after each of these waits
>   starts.
> - *Why.* A watcher that uses the secret for the taker also helps the
>   maker's claim confirm, so the job acts in the interest of both parties.
>   The transaction is the maker's own and can pay nobody but the maker.
> - *What it is not.* It is not the watcher's own transaction: it is not
>   recorded as such, does not change the job's outcome, and is not published
>   on the transaction-helper topic. A refusal, for example because the
>   transaction is already known, is the normal answer and not an error; it
>   neither stops the job nor delays the next step.
> - *When it stops.* Once the claim is final at the swap's confirmation
>   count, the watcher stops sending it and does not check its finality
>   again; the end checks of B9 use the same kept answer. It also stops
>   when the job leaves those waits or ends (B9).
> - A watcher that holds a secret from the maker's claim still never sends
>   its refund of the taker payment.

> **Status note (2026-12-26, Reloaded-original, clean side; maintainer
> decision of 2026-12-26): after a refund, the watcher helps the maker's claim
> until a time bound.** This note adds to B8 and to the status note of the
> same date above ("the maker's claim is sent again"); their text stays as
> written.
>
> - *When it applies.* The watcher follows the taker payment's output (B8)
>   after one of two things: it has sent its own refund of the taker payment,
>   or it has seen a refund of the taker payment that it did not send.
> - *What.* In a round in which the watcher sees the maker's claim of the
>   taker payment, and that claim is not yet final, it does not send its own
>   refund again. Instead it sends that claim again, the claim seen in that
>   round, as the same bytes and in the same way as the status note above
>   describes: it is not the watcher's own transaction, it is not published on
>   the transaction-helper topic, and a refusal because the transaction is
>   already known is the normal answer. The first send comes one search
>   interval after the claim was first seen in this wait. A resumed job comes
>   back to this wait through the search of the taker payment and starts it
>   afresh, so its first send comes one search interval after it sees the
>   claim again. Once the claim is final, the watcher claims the maker payment
>   for the taker, as B8 says.
> - *A claim that disappears.* If the output reads as not spent in a later
>   round, the watcher sends the last claim it saw again, at each search
>   interval, because the claim has no time limit and stays valid. It neither
>   sends its own refund again nor starts a refund of its own. A round that
>   sees a refund that is not yet final sends nothing and keeps the last claim
>   seen.
> - *The time bound.* All of this holds only before the *help end*: the swap
>   start plus 1.75 times the lock duration. That is a quarter of the lock
>   duration before the maker payment's lock time (the swap start plus twice
>   the lock duration, chapter 51 R24). The help end is fixed and not
>   configurable. After the watcher's own refund, which starts at the refund
>   start (the swap start plus `refund_start_factor` times the lock duration,
>   1.5 by default), the help lasts at most 1.75 minus that factor lock
>   durations, a quarter at the default, and with a factor of 1.75 or more it
>   never applies. After a refund sent by the taker, which can be seen from
>   the taker lock time on, the help can start from then and last up to three
>   quarters of the lock duration. From the help end on, the watcher acts as
>   B8 says without this note: it sends its refund again as B8 says, or starts
>   its refund when it has not sent one, the output reads as not spent and the
>   refund may start. It does not send the maker's claim. If the maker's claim
>   becomes final after the help end, the watcher still claims the maker
>   payment for the taker.
> - *Why the bound.* If the maker's claim became final close to the maker
>   payment's lock time, the taker could lose its payment without getting the
>   maker's, because the maker can refund its own payment from that lock time
>   on. The quarter of the lock duration is left for the watcher's claim of
>   the maker payment to get into a block before the maker payment's lock
>   time. The maker's start may lie up to 60 seconds before the taker's
>   (chapter 51 R24), so the real margin can be that much shorter; with the
>   release lock durations (at least 7800 seconds) it is still at least about
>   31 minutes.
> - *What it is not.* The watcher never sends the maker's claim and its own
>   refund in the same round. It does not build or sign anything new.

> **Status note (2026-12-27, Reloaded-original, clean side; maintainer
> decision of 2026-12-27): a claim that is not final does not lead to the
> claim of the maker payment at once.** This note adds to B8 and to the two
> status notes of 2026-12-26 above; their text stays as written. No reference
> input was used. It needs no Dirty Gate pass.
>
> - *Where.* Two places led to the claim of the maker payment on a maker's
>   claim of the taker payment that was not yet final:
>   - the end of the wait for the taker's own claim (item 2.4, B8), when the
>     claim found before the taker lock time has not answered final by then;
>   - the search of the taker payment, when it finds the maker's claim at or
>     after the taker lock time. This also covers a resumed job, which comes
>     back through that search, for example after the watcher's own refund.
> - *What.* In both places a claim that answers final leads to the claim of
>   the maker payment, as before. A claim that does not leads to the wait that
>   follows the taker payment's output (B8), in a form of its own: *after a
>   claim*.
> - *Before the help end* (the swap start plus 1.75 times the lock duration,
>   status note above), that wait acts as after a refund that the watcher did
>   not send: it sends the maker's claim again, and the last claim seen if it
>   disappears; it never sends or starts a refund. The first send comes one
>   search interval after the wait's first round, as after a resume.
> - *From the help end on*, each round of that wait:
>   1. looks at the maker payment first. If the maker payment is claimed (in
>      practice by the taker's own claim), the watcher follows that claim as
>      in the wait for the claim of the maker payment to become final (B8,
>      B9), with the latest maker's claim seen, and never starts a refund of
>      the taker payment. If the maker payment is refunded (a refund that is
>      final at the swap's confirmation count), the watcher does not claim it
>      and starts its refund of the taker payment, also while the maker's
>      claim is still seen and not final, because that refund is the taker's
>      only way back. A watcher that has acted in this job (below) starts it
>      at once; any other watcher starts it once the refund may start. If the
>      maker's claim of the taker payment is final by then, nothing is left to
>      do and the job ends with the error outcome. A refund of the maker
>      payment that is not yet final holds any refund for that round, as an
>      undetermined answer does (item 3);
>   2. otherwise, if the round sees the maker's claim of the taker payment,
>      not yet final, the watcher claims the maker payment for the taker at
>      once, without waiting for that claim to become final;
>   3. otherwise, if the output reads as not spent, the watcher starts its
>      refund once the refund may start, but only in a round in which the look
>      at the maker payment gave a determined answer that it is not spent (a
>      determined answer that it is not found counts as not claimed). An
>      undetermined answer or an error holds the refund for that round only;
>      a refusal of the fetch or the search of the maker payment stops the
>      job, as in the other waits.
>   Once a refund has started, B8 and the status note above hold as after the
>   watcher's own refund. At any time, a final refund of the taker payment
>   ends the job, and a final maker's claim leads to the claim of the maker
>   payment, unless the maker payment is refunded (then the job ends with the
>   error outcome, as in item 1).
> - *A watcher that has acted.* A watcher has acted in a job when the job has
>   noted a transaction of its own: its claim of the maker payment or its
>   refund of the taker payment, as the job noted it after an accepted send,
>   and as its stored record keeps it across a restart. Sending the maker's
>   claim again is not a transaction of its own and does not count. A send
>   that the backend refused does not count until a later send of the same
>   transaction is accepted, even though it was already published on the
>   transaction-helper topic. A resumed job whose own refund was sent but
>   whose record of it could not be written counts as not acted, although it
>   still recognizes that refund as its own.
> - *A claim of the maker payment that loses to the maker's refund.* In the
>   wait for the claim of the maker payment to become final (B8, B9), a final
>   refund of the maker payment ended the job. It now leads to the wait after
>   a claim, marked as entered with the maker payment refunded, for every job:
>   whether the claim that lost was the watcher's own or the taker's. That
>   wait starts the refund of the taker payment at once for a job that has
>   acted and once the refund may start for any other, or ends the job with
>   the error outcome when the maker's claim of the taker payment is final.
>   In that marked wait, a look that finds the maker payment claimed leads
>   to the wait for that claim to become final only when the look one
>   search interval later finds it claimed again; any other answer keeps
>   the marked wait. So two backends that disagree cannot make the job
>   switch between the two waits without a pause.
> - *A wait that starts after the help end.* With a factor for the end of the
>   wait for the taker's own claim of 1.75 or more, the wait after a claim
>   starts at or after the help end, so only the rules from the help end on
>   apply. The help end bounds only this wait and the wait after a refund; the
>   resend of the maker's claim during the wait for the taker's own claim
>   (status note "the maker's claim is sent again") is not bounded by it.
> - *Why, and the trade-off.* From the taker lock time on, a refund of the
>   taker payment can replace a maker's claim that is not final. A claim of
>   the maker payment made before then could give the taker both payments, so
>   before the help end the watcher waits for finality. Waiting without a
>   bound would harm an offline taker instead: a maker's claim that stays
>   unconfirmed lets the maker refund its own payment from the maker payment's
>   lock time on, and the taker would lose its payment without getting the
>   maker's. So from the help end on the watcher claims the maker payment
>   while the maker's claim is still seen, which leaves a quarter of the lock
>   duration before the maker payment's lock time. The taker can still end
>   with both payments if a refund replaces the maker's claim after that; the
>   maker can prevent it by getting its claim confirmed. A refund is started
>   only when the maker payment is known not to be claimed, so the watcher
>   never starts a refund for a taker that already claimed the maker payment.
> - *What it is not.* It does not change the wait for the taker's own claim
>   before its end or the wait after a refund, and in the wait for the claim
>   of the maker payment to become final only a final refund of the maker
>   payment changes, as above. After the watcher's own refund, B8 and the
>   status note above hold unchanged, without the look at the maker payment.

> **Status note (2026-12-27, Reloaded-original, clean side; maintainer
> decisions of 2026-12-27 and 2026-12-28): each watcher job keeps two
> deadlines taken from the maker payment's lock time, and delays its own waits
> by a random share of up to a tenth.** This note adds to B3, B7, B8, B9 and
> to the status notes of 2026-12-26 and 2026-12-27 above; their text stays as
> written. Where they name the help end (the swap start plus 1.75 times the
> lock duration), this note replaces it as described below. No reference input
> was used. It needs no Dirty Gate pass.
>
> - *Deadlines and waits.* A *deadline* comes from the protocol. It is the
>   earliest moment the other party can take the funds that an action
>   protects, less a margin. A *wait* is the watcher's own choice: how long a
>   party is left to act alone, the search interval and the other pauses, and
>   the job's end.
> - *The maker payment's lock time* is read from the claim template: it is the
>   lock time in the script of the maker payment that the template spends. It
>   is not computed from the swap start and the lock duration. The job reads
>   it when it starts, before its first time limit. A template whose lock time
>   cannot be read stops the job at once with the error outcome, as a claim
>   template that cannot be used already does. A lock time that lies outside
>   the window from the taker lock time up to the swap start plus twice the
>   lock duration plus the admission's allowance for a swap start ahead of the
>   clock stops the job at once in the same way.
> - *The margin of a coin* is 3 times the average block time of the coin's
>   entry, at least 60 seconds; 600 seconds when the entry gives no average
>   block time.
> - *The two deadlines.*
>   - The *claim deadline*: the maker payment's lock time less the margin of
>     the maker coin. From that lock time on, the maker can refund its
>     payment, so the claim of the maker payment for the taker must be sent
>     before then.
>   - The *refund deadline*: the claim deadline less the margin of the taker
>     coin. The refund of the taker payment can be raced by the maker's claim
>     of it. When the maker's claim wins, the claim of the maker payment must
>     still be sent by the claim deadline, so the refund's deadline is one
>     more margin earlier.
>   - A deadline only says by when an action starts at the latest. It never
>     stops an action that is still possible after it, such as a refund of the
>     taker payment after the maker payment was refunded, or a send again of a
>     transaction already sent.
> - *The waits get the delay.* When a job starts, the watcher draws one share,
>   uniformly from 0 to 10 percent in steps of one hundredth of a percent. The
>   job keeps it in its stored record and uses the same share again after a
>   restart. A job stored before this change has no share recorded and runs
>   with no delay. The share makes longer, and never shorter:
>   - each wait the watcher chooses, from where that wait begins: the end of
>     the taker-payment check (B3, B7) is the swap start plus 0.8 times the
>     lock duration, made longer by the share; the end of the wait for the
>     taker's own claim (B8) is the swap start plus
>     `wait_maker_payment_spend_factor` times the lock duration, made longer
>     by the share; and the refund start is the taker lock time plus
>     (`refund_start_factor` − 1) times the lock duration, made longer by the
>     share (by default 1.5 to 1.55 times the lock duration after the swap
>     start). A factor below 1 gives no wait after the taker lock time; the
>     coin's refundability check holds the refund until then anyway;
>   - each pause and interval of the job: the search interval and every send
>     again at it, the poll of the taker-payment check, the wait for the taker
>     payment to appear, the pause between two checks of the taker fee, the
>     pause after a failed refundability check, and each pause between two
>     reads of the secret, its cap included. A pause still never runs past the
>     bound it waits for.
> - *The deadlines win.* They win over the delay and over the configuration:
>   - the end of the wait for the taker's own claim is never later than the
>     claim deadline;
>   - the refund start is never later than the refund deadline, and the wait
>     for a spend of the taker payment runs a round at the refund start, so
>     the refund starts at that second, not up to one search interval later.
>   A configured factor that puts its bound, without the delay, at or after
>   its deadline is logged as a warning when the job starts, and the deadline
>   applies. A refund deadline at or before the taker lock time is also logged
>   as a warning when the job starts: the coin's refundability check holds the
>   refund until the taker lock time, so it cannot start by that deadline.
>   Release lock durations do not reach this; short lock durations with large
>   margins can.
> - *Not delayed.* The deadlines themselves. The job's end (B9, as moved
>   below) and the limit of the secret read, which is the same time. The lock
>   times of the payments and the coin's refundability check,
>   including a wait whose length the coin's answer gives. The node's own
>   timers, which belong to no job (the sweep of the stored jobs, how long an
>   ended job is kept, the rate limits of log lines, the admission's limit on
>   a swap start ahead of the clock). The time limits of the coin calls
>   themselves. The taker's repeat of its watcher payload.
> - *The job's end follows the last lock time* (maintainer decision of
>   2026-12-28). B9's limit becomes the maker payment's lock time plus 30
>   days, 30 days after the last lock time of the swap, as for the jobs on the
>   maker side. The limit of the secret read moves with it. A resumed job,
>   also one stored before this change, ends at the new limit, and its stored
>   record is updated to that end when it resumes.
> - *The help end is replaced by the two deadlines.* The status notes of
>   2026-12-26 and 2026-12-27 above use one help end for two kinds of limit.
>   Each now takes the deadline of the action it holds back. In every form of
>   the wait that follows the taker payment after a refund or after a claim
>   (B8; after the watcher's own refund, after a refund that it did not send,
>   and after a claim), each round now works by these phases:
>   1. before the refund deadline, as before the help end: once the maker's
>      claim of the taker payment has been seen in this run of the wait, that
>      claim is sent again, and the watcher's own refund is not sent again and
>      no refund is started. Before such a claim is seen, the rules of the
>      earlier notes apply unchanged (a refused refund of the watcher's own is
>      sent again, and after a refund that it did not send, once that refund
>      is gone, a refund starts at the refund start). The form entered with
>      the maker payment refunded keeps its own rule: it looks at the maker
>      payment and may refund from its first round;
>   2. from the refund deadline on, the refund rules that applied from the
>      help end apply: the watcher sends its own refund again, or starts its
>      refund on the conditions of those notes (in the wait after a claim,
>      items 1 and 3 of the status note "a claim that is not final does not
>      lead to the claim of the maker payment at once"). A round of this phase
>      that sends no refund (it neither starts one nor sends the watcher's own
>      again) and sees the maker's claim of the taker payment, not yet final,
>      still sends that claim again; a round never sends both;
>   3. from the claim deadline on, also the claim rule: a round that sees the
>      maker's claim of the taker payment, not yet final, claims the maker
>      payment for the taker at once (item 2 of that status note), unless the
>      maker payment is refunded, and does not send the maker's claim again.
>      This now applies to the waits after a refund as well: while a refund of
>      the taker payment competes with the maker's claim, the claim of the
>      maker payment waits for that claim to become final only up to the claim
>      deadline, and at the deadline it is sent in any case. The job then
>      follows that claim as in the wait for the claim of the maker payment to
>      become final (B8, B9), also after the watcher's own refund, which it
>      then no longer sends again.
>   A round runs at each deadline: a pause of these waits ends at the next of
>   the two deadlines still ahead, so the first round of a phase comes at its
>   deadline, not up to one search interval after it. From the refund deadline
>   on, the waits that follow the taker payment, before and after a claim or
>   refund, also look more often: a pause is at most a third of the smaller of
>   the two coins' margins (at least 1 second, and not delayed), so a round
>   whose answer is undetermined is tried again well before the next deadline.
>   The end of the wait for the taker's own claim is never later than the
>   claim deadline, so the wait after a claim starts at the claim deadline at
>   the latest; a wait that starts in a later phase applies that phase from
>   its first round.
> - *A refund after a seen claim looks at the maker payment first* (maintainer
>   decision of 2026-12-28, the same for v1 and v2 watchers). From the refund
>   deadline on, in every form of these waits, once the maker's claim of the
>   taker payment has been seen in the current run of the wait, a round sends
>   the watcher's own refund again, or starts a refund, only after a look at
>   the maker payment in that round found it not claimed: not spent, or
>   refunded. A look that finds it claimed hands over to the wait for that
>   claim to become final, as in the wait after a claim. A look with no
>   determined answer holds the refund for that round, which then sends the
>   maker's claim again if that round's search sees it. A look that the maker
>   coin refuses stops the job with the error outcome, as it does in the wait
>   after a claim. This extends the look of the wait after a claim to the
>   waits after a refund: the watcher's own, and one that it did not send.
> - *A wait for the taker's own claim that ends before the taker lock time*
>   (maintainer decision of 2026-12-28). When the end of that wait, with its
>   delay, comes before the taker payment's lock time (the swap start plus the
>   lock duration), which can happen with `wait_maker_payment_spend_factor`
>   below 1 or when the claim deadline cuts that wait, a maker's claim of the
>   taker payment that is not yet final at that end leads to the claim of the
>   maker payment at once, as a final one does, because no refund of the taker
>   payment can replace that claim before the taker lock time. The test is the
>   time, not the factor: a factor below 1 whose delayed end comes at or after
>   the taker lock time follows the rule below. From the taker lock time on, a
>   claim that is not final leads to the wait after a claim, as above.
> - *Effect with release values.* At a lock duration of 7800 seconds and a
>   block time of 60 seconds on both coins (margin 180 seconds), the claim
>   deadline is 180 seconds and the refund deadline 360 seconds before the
>   maker payment's lock time, and the default waits (the end of the wait for
>   the taker's own claim at 1.0 to 1.1 times the lock duration, the refund
>   start at 1.5 to 1.55 times) are never cut. With a maker coin of 600
>   seconds' block time (margin 1800 seconds), the claim deadline is about
>   1.77 times the lock duration after the swap start; with such a taker coin
>   as well, the refund deadline is about 1.54 times, and a delayed refund
>   start later than that is cut to it.
> - *Why.* A watcher is a safety net that acts when a party does not act
>   although it should. Its own waits are spread between the watchers of a job
>   by the share, so that they do not all act at the same moment. Where an
>   action protects funds against a lock time, the protocol sets the limit,
>   and neither the spread nor the configuration may move the action past it.
> - *The stored record.* The file of the stored jobs gets the share as a new
>   value of each row, and its layout version rises by one. An older build
>   refuses the whole file after this change, as it refuses every newer
>   layout, so jobs in progress are not resumed after a downgrade. The
>   deadlines are not stored: a resumed job reads them again from its template
>   and the coins' entries.

> **Status note (2026-12-29, Reloaded-original, clean side; maintainer
> decisions of 2026-12-29): the wait for the refund to become possible keeps
> searching the taker payment.** This note adds to item 5 of §9.10A, to B8 and
> to the status notes of 2026-12-26 to 2026-12-28 above; their text stays as
> written. No reference input was used. It needs no Dirty Gate pass.
>
> - *The gap.* A job that decided to refund the taker payment waited for the
>   taker coin to let the refund go (the coin's refundability check, item 5)
>   and did nothing else meanwhile. It did not search the taker payment, and
>   it slept a pause that the coin's answer gave in full. When the taker
>   coin's chain stalls, its chain time can stay before the taker payment's
>   lock time for a long time. A maker's claim of the taker payment can then
>   wait in that chain's mempool, with the secret public in it, while the
>   maker coin goes on. The job did not see that claim, so it did not claim
>   the maker payment before the maker payment's lock time; the claim came
>   only after the job's own refund, if at all.
> - *Each round searches.* Each round of that wait searches the taker payment
>   first. Only a determined "not spent" goes on to the refundability check,
>   and the refund is sent when the coin lets it go in that round. The first
>   round of the wait is the exception: it goes to the refundability check
>   with the answer that led to the wait, which is always one that would let
>   it go there (a determined "not spent", or, after a refund of the maker
>   payment, a claim that is not final). So the move into the wait is never
>   followed by a second search at the same moment. A round whose search is
>   not determined, not readable yet or failed sends no refund and waits for
>   the next round, also when the coin would let the refund go (maintainer
>   decision of 2026-12-29): a refund follows only a determined answer, as a
>   refund from the refund deadline on follows only a look that found the
>   maker payment not claimed. A search that the taker coin refuses stops the
>   job with the error outcome, as it does in the wait for the spend.
> - *A claim found.* A maker's claim of the taker payment found in such a
>   round leads where the wait for the spend would lead with the same answer
>   at that time: before the taker lock time to the wait for the taker's own
>   claim; from the taker lock time on, a final claim to the claim of the
>   maker payment and a claim that is not final to the wait after a claim. The
>   wait after a claim then applies the rule of 2026-12-28: it holds the
>   refund and sends the maker's claim again before the refund deadline,
>   refunds from the refund deadline on only after a look found the maker
>   payment not claimed, and claims the maker payment from the claim deadline
>   on. In a v1 swap the secret is public only in that claim, so the search
>   for the claim is the search for the secret.
> - *A refund found.* A refund of the taker payment found in such a round
>   leads to the wait after a refund that the watcher did not send.
> - *After a refund of the maker payment.* A job that came to the refund wait
>   because the maker payment was refunded has nothing left to claim. There, a
>   maker's claim that is not final does not hold the refund and is not sent
>   again: the round goes on to the refundability check as on "not spent". A
>   final claim stops the job with the error outcome, as in the wait after a
>   claim. A refund found leads as above.
> - *The pauses.* A pause of that wait is the shorter of the coin's answer
>   (not delayed) and the search interval (delayed), and after a failed
>   refundability check the shorter of its retry pause (delayed) and the
>   search interval. It ends at the next of the two deadlines still ahead, so
>   a round runs at each deadline. From the refund deadline on it is also at
>   most the short pause of the waits that follow the taker payment.
> - *Moves between the waits.* The wait after a claim comes to the refund wait
>   only on a determined "not spent" or, with the maker payment refunded, on a
>   claim that is not final, which the refund wait does not hand back; the
>   refund wait goes back only on a claim it found without that mark. A claim
>   that two backends see differently therefore moves the job between the two
>   waits at most once per round, never without a pause, because the first
>   round of the refund wait does not search again.
> - *Why.* A refund that the taker coin does not let go yet protects nothing,
>   while the secret may already be public. The watcher keeps looking for the
>   one thing that lets it act for the taker on the other coin.

> **Status note (2026-12-30, Reloaded-original, clean side; maintainer
> decisions of 2026-12-29 and 2026-12-30): from the maker payment's lock time
> on, the waits of a job back off.** This note adds to B9 and to the status
> notes of 2026-12-27 on the two deadlines and of 2026-12-29 above; their text
> stays as written. No reference input was used. It needs no Dirty Gate pass.
>
> - *The gap.* From the refund deadline on, the waits that follow the taker
>   payment paused at most a third of the smaller margin, and they kept that
>   short pause until the job's end, 30 days after the maker payment's lock
>   time. The short pause serves the two deadlines, and both lie before that
>   lock time. After it, a job that only waits (for a chain that does not let
>   its refund go yet, or for a backend that gives no clear answer) read the
>   chains every few seconds or minutes for up to 30 days. The read of the
>   secret had the opposite gap: it doubled its pause from the first unclear
>   read on, up to an hour, also before the claim deadline, so a pause could
>   run past that deadline.
> - *One rule for every wait.* A deadline ahead: a round runs at the deadline,
>   and the pauses before it are short. Nothing ahead and nothing changes: the
>   pause doubles from the wait's own interval up to one hour. A change sets the
>   pause back. No pause stops the looks, and the coin's own answer ("wait so
>   many seconds") never replaces a look and never makes a pause longer than one
>   hour. The one hour and the interval are made longer by the job's delay
>   share; the deadlines are not.
> - *Before the maker payment's lock time.* The pauses stay as the earlier notes
>   say: the delayed search interval, a round at each deadline still ahead, and
>   from the refund deadline on at most the short pause. The read of the secret
>   of a found claim now paces the same way as the waits that follow the taker
>   payment, so a round of it runs at each deadline still ahead; it no longer
>   doubles before the maker payment's lock time. The wait for the claim of the
>   maker payment to become final paces the same way: it pauses the delayed
>   search interval, at most the short pause from the refund deadline on, and a
>   round of it runs at each deadline still ahead.
> - *From the maker payment's lock time on.* The short pause ends there, in
>   every wait. A wait then pauses the delayed search interval after a round
>   that saw a change, and each further round that changes nothing doubles the
>   pause, up to one hour with the delay. A pause is never shorter than the
>   delayed search interval because of the one hour. This holds in every wait
>   of the job that can last past that lock time: the fetch of the taker payment
>   on a resume, the wait for a spend of the taker payment, the read of the
>   secret, the wait for the claim of the maker payment to become final, the
>   wait for the refund to become possible, and the waits after a claim or a
>   refund.
> - *Only while no spend is open.* A wait backs off only while no spend of
>   either payment is seen that is not yet final. A round that sees such a spend
>   (the maker's claim of the taker payment, a refund of the taker payment, or a
>   claim or refund of the maker payment, not final yet) pauses the delayed
>   search interval, and the doubling starts again after it. While such a spend
>   is seen, a look can still win or lose something. In the read of the secret,
>   a claim that is not known final is asked for its finality once per round
>   from the maker payment's lock time on; once it answers final, the read backs
>   off.
> - *What a change is.* A change is a clear answer of a look that differs from
>   the last clear answer of the same look in that wait: for example a "not
>   spent" after a refund was seen, or a look at the maker payment that finds it
>   refunded. An unclear look, a look that cannot be read yet and a failed look
>   are no change and no clear answer. Entering another wait is a change: each
>   wait starts with the delayed search interval.
> - *A held refund.* In the wait for the refund to become possible, from the
>   maker payment's lock time on, a round that does not send the refund
>   (because the coin does not let it go yet, its check failed, or the look at
>   the taker payment was unclear) backs off by the same rule. The coin's answer
>   shortens a pause when it is shorter. The retry pause after a failed check
>   applies only before that lock time.
> - *A long pause and a stop.* A pause longer than the delayed search interval
>   is slept in steps of at most that interval, with a check for a stop of the
>   node before each step. The job's end ends a pause as before.
> - *Why.* After the maker payment's lock time no deadline of the job is left:
>   the maker may refund the maker payment, and the taker's refund of the taker
>   payment is late but still useful. A watcher that reads every few seconds for
>   30 days costs its backends and the hosts it asks much and gains little; a
>   wait that doubles to one hour still finds a change within the hour, and
>   gets back to the short interval as soon as something moves.

> **Status note (2027-01-01, Reloaded-original, clean side; maintainer
> decision of 2027-01-01): the finality of the maker's claim is read from the
> current spend of the taker payment.** This note adds to B8, B9 and the
> status notes of 2026-12-26 ("the maker's claim is sent again") and
> 2026-12-30 above; their text stays as written. No reference input was used.
> It needs no Dirty Gate pass.
>
> - *The gap.* A pending claim of a UTXO swap payment now has its fee raised
>   (chapter 51, status note of 2026-12-31 at the end of §51.6M), so the
>   maker's claim of the taker payment can be replaced by a variant with
>   another transaction id. The wait for the taker's own claim, the read of the
>   secret and the wait for the claim of the maker payment to become final
>   kept the claim they were given and asked for the finality of those bytes.
>   A replaced claim never answers final that way. The wait for the claim of
>   the maker payment to become final then ran to the job's end with the error
>   outcome, and kept the delayed search interval as its pause, because a
>   claim that is not known final is an open spend.
> - *The rule.* In these three waits, a round that needs the finality of the
>   maker's claim while that claim is not known final searches the taker
>   payment once, as the wait that follows the taker payment does. A claim
>   found is the current claim: its finality is asked, and it takes the place
>   of the kept claim in that wait and in the states that follow, so the
>   watcher also sends the current claim again and passes it on. Any other
>   answer (the taker payment not spent, a refund of it, an answer that is not
>   clear, or a failed search) leaves the claim not known final for that
>   round, and the kept claim stays.
> - *What does not change.* A claim that answered final is kept and not asked
>   again. A claim that is not replaced reads as before, because the search
>   finds the same claim. The secret is the same in every variant of the
>   claim. The pauses follow the status note of 2026-12-30: a claim that is not
>   known final is an open spend, and once the current claim answers final the
>   wait backs off or ends as that note and B9 say.
> - *The cost.* At most one search of the taker payment per round of these
>   waits, and only while the maker's claim is not known final. A search that
>   keeps failing or keeps finding no claim leaves the claim not known final,
>   even where the kept claim would have answered final; the wait for the
>   claim of the maker payment to become final then runs to the job's end.

## 9.10C Reference Answers of the 2026-12-26 Watcher-Families Round

> **Status (2026-12-26; KDF Spec Reader, watcher-families round).** This is
> a reference record, read at the rows
> `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A. The two rows behave
> alike in every item below except where an item names a difference. The
> candidate is this section, the status notes of 2026-12-26 under R10a and
> after §9.10A item 10, the addition of the same date to §9.13, the footer
> item of the same date in §9.15, and the status note of the same date under
> chapter 51 R68. **Gate status: passed the KDF Dirty Gate on 2026-12-26,
> measure 0.02, no findings (chapter 01 R40).** The clearance is complete and
> not pending. The scope attestation is in the footer item of that date in
> §9.15.
>
> The items record what the reference does. On their own they bind nothing in
> Reloaded. Where an item disagrees with earlier text of this chapter, the
> earlier text stays as written and item R names the difference. Each item is
> named after the question it answers in the project's watcher-families
> question batch (G1 to G3, E1 to E9), plus item N for the queued question on
> the no-fee taker. This was a source reading only; nothing was run on a
> reference node. The record answers the reward question that §9.10A held
> back; it does not cover the second swap-protocol version.

**Terms used below.** *The variable* is the process environment variable
`USE_WATCHER_REWARD` of §9.10A item 10.4; it counts as set when it is present
with any value. *The reward form* is the set of swap-contract methods with
the three extra arguments: `ethPaymentReward`, `erc20PaymentReward`,
`receiverSpendReward` and `senderRefundReward`. *The plain form* is
`ethPayment`, `erc20Payment`, `receiverSpend` and `senderRefund`. The three
extra arguments are, in order: a reward-target code (`uint8`), a
contract-reward flag (`bool`) and a reward amount (`uint256`). The
reward-target codes are: 0, no target; 1, the contract; 2, the payment's
sender; 3, the payment's spender; 4, the payment's receiver. On an EVM chain
the reference writes only the codes 0 to 3.

**Item G1 — A payload whose coins do not opt in.**

1. *Where it is dropped.* A node with `is_watcher` set decodes the payload
   (§9.10A item 20) and applies the admission conditions of §9.10A item 16,
   the opt-in test (R16) among them. The opt-in test and the test that both
   coins are enabled use only the node's own coin registry, not a chain or
   network request. A payload whose taker coin or maker coin does not opt in
   is dropped at admission, with a log line, before any request to a chain
   backend, and it leaves no de-duplication entry behind (R14). The same holds for every family the
   question lists: an SLP token, ARRR, Siacoin, QRC20, and an EVM coin or
   ERC-20 token without the variable. A TRON coin is a variant of the EVM
   coin implementation at both rows and follows the same variable; with the
   variable unset it opts out. What a watcher does with a TRON payload when
   the variable is set was not followed in this round. A TRON coin cannot be
   activated through the legacy `enable` route at the reference
   ([chapter 21](21-tron-integration.md)), so it never subscribes the watcher
   topic there (§9.10A item 12).
2. *Propagation.* A payload that decodes is propagated exactly as an
   accepted one, whatever the admission steps decide: a relay propagates it,
   and a non-relay propagates nothing. Only a payload that fails to decode is
   held back by the consumer of a node with `is_watcher` set (§9.10A item
   20.3). A node without `is_watcher` does not decode it, and a relay
   forwards it as R23 says.

**Item G2 — Variant indices of the watcher message.** At both rows the
message of the watcher topic has exactly one variant, index 0, the taker
payload. No index above 0 is defined, reserved or read anywhere in the node:
the watcher topic has a single consumer, the decoder of §9.10A item 20, and
no other code decodes watcher-topic messages. The maker side has no watcher
message at either row (§9.10A item 15). A Reloaded-only variant with index 1
or higher collides with nothing at the reference. A reference watcher fails
to decode it and drops it, as §9.10A item 20 records.

**Item G3 — The transaction-helper topic for coins that are not native-mode
UTXO coins.**

1. *Receiving.* The receiver behaves the same for every family. It looks up
   the coin by the topic's ticker. For a coin it has not enabled it does
   nothing more, and a relay propagates the message. For an enabled coin it
   decodes the whole message with that coin's own transaction decoder. If
   that fails, it logs an error and drops the message without propagating
   it. If the decode succeeds, the message is broadcast only when the coin
   reads its chain through a native daemon, and a relay propagates it. The
   native-daemon test covers the UTXO-standard, QTUM, QRC20, BCH and SLP
   families and, on native builds, ARRR. It never covers an EVM coin, an
   ERC-20 token, Siacoin, Tendermint or Lightning. For those families the
   receiver never broadcasts, and a message that decodes produces no log.
2. *What this means for real messages.* Every publisher wraps the
   transaction in the signed envelope (R24 item 5), and the receiver does not
   unwrap it (chapter 51 R50B, reference note). So the finding of that note
   applies to every family here as well: the envelope is not a transaction
   of the coin's family, the decode fails, and the message is logged,
   dropped and not propagated by that node's consumer. A relay's forwarding
   on receipt (chapter 28 R11a) is not affected.
3. *Subscription.* Only the legacy `enable` route subscribes the topic, and
   only for a coin that passes the native-daemon test of item 1. So an SLP,
   QRC20 or ARRR coin on a native daemon subscribes; an EVM coin and Siacoin
   never do.

**Item E1 — When a reference node pays with the reward form.**

1. *Who decides.* Each side decides for itself, from its own process
   environment. A maker or taker swap whose node has the variable set at
   the swap's start step treats the whole swap as a reward swap; otherwise
   it is a plain swap. No negotiation message carries the choice, and
   neither side asks the other. An EVM or ERC-20 payment of a reward swap is
   made with the reward form; a payment of a plain swap with the plain form.
   The choice is held in memory only and is not saved with the swap; item E3
   says what this does after a restart.
2. *The one message that carries reward data.* A taker whose swap is a
   reward swap, and whose taker coin is an EVM coin or ERC-20 token, adds the
   maker-payment reward it expects to its `TakerFee` message when the maker
   coin is also an EVM coin or ERC-20 token. The `TakerFee` payload then has
   its second form: instead of the bare transaction bytes it is a
   two-element array of the transaction bytes and the instruction bytes. The
   instruction bytes are the reward amount as a UTF-8 decimal string, in
   whole units of the EVM platform coin. The maker records the parsed amount
   in `MakerPaymentInstructionsReceived` (chapter 51 R16). A maker coin that
   is not EVM never yields instructions. The maker's `MakerPayment` message
   never carries reward instructions for an EVM taker coin, and an EVM taker
   that receives instructions there refuses them and ends the swap.
3. *How the amount is set.* The base value is the platform coin's gas price
   for swap transactions at that moment (chapters 56 and 57), multiplied by a
   fixed gas amount: 70,000 at `v2.6.0-beta` and 150,000 at `v3.0.0-beta`.
   The gas-price read is retried every 10 seconds until a deadline. At
   `v3.0.0-beta` the payer multiplies the amount by 1.5 when it builds the
   payment; at `v2.6.0-beta` it writes the amount unchanged.
4. *Taker payment, EVM taker coin.* Target code 1 when the maker coin is an
   EVM coin or token, otherwise 2. The contract-reward flag is false. The
   amount is the base value in the platform coin's units. For the coin the
   payment's value is the trade amount plus the reward. For an ERC-20 token
   the token amount is the trade amount and the reward is the call's whole
   value in the platform coin.
5. *Maker payment, EVM maker coin.* Target code 0 when the taker coin is an
   EVM coin or token, otherwise 3. The contract-reward flag is true exactly
   when the taker coin is an EVM coin or token. The amount is the taker's
   announced amount of item 2 when there is one. Otherwise the maker computes
   it. For the coin it is the base value. For an ERC-20 token it is the base
   value when the taker coin is EVM. When the taker coin is not EVM, it is
   the base value converted into the token through the node's price source
   (the same endpoints as chapter 62). The value of the call:
   - for the coin, the trade amount, plus the reward unless the target is 0
     and the flag is false;
   - for a token with target 3, the reward is added to the token amount and
     the value is zero;
   - for a token with target 0 and the flag set, the reward is the call's
     value in the platform coin.
6. *UTXO-family side of a reward swap.* With the variable set, a taker whose
   taker coin is UTXO-standard or BCH adds a reward to its taker payment's
   HTLC output value, with target code 4 in its own accounting, and only
   when the maker coin is an EVM coin or token. Otherwise the reward cannot
   be computed and the taker payment is not sent. The amount is the base
   value converted into the taker coin: by the trade's own price when the
   maker coin is the EVM platform coin itself, otherwise through the price
   source. A UTXO maker coin adds no reward to the maker payment. Every
   other taker coin has no reward computation, so with the variable set a
   reference taker cannot send a taker payment in it: QRC20, SLP, ARRR,
   Tendermint, Siacoin and the rest. For QTUM the computation is an
   unimplemented placeholder; see the finding below.

**Item E2 — Accepting a counterparty payment made with the reward form.**

1. *The form must match.* Both the maker's check of the taker payment and
   the taker's check of the maker payment decode the payment's call input
   as one method only: the reward form in a reward swap, the plain form in a
   plain swap. A call whose selector is not that method's is refused. So a
   validator without the variable refuses a reward-form payment, and a
   validator with the variable refuses a plain-form one. A maker that
   refuses the taker payment goes to its refund of the maker payment; a
   taker that refuses the maker payment ends the swap without paying.
2. *What a reward-form check covers, beyond the plain checks.* The target
   code and the contract-reward flag must equal what the validator computes
   for that payment by the rules of item E1. The reward amount is compared
   with the validator's own estimate at validation time, or with the
   announced amount where the validator has one. A maker that received an
   announced amount of item E1.2 uses it as its expected value for the taker
   payment too. The value of the call, and for a token the token amount,
   must equal the trade amount plus the reward wherever item E1 adds it.
   - *Amount band at `v2.6.0-beta`:* within 10 % of the expected value,
     above and below.
   - *Amount band at `v3.0.0-beta`:* at least 90 % of it, with no upper
     bound.
   - Every check of a counterparty's payment uses the band, also where the
     expected value is an announced amount. A maker that has an announced
     amount builds its own maker payment with it (multiplied by 1.5 at
     `v3.0.0-beta`).
3. *At `v3.0.0-beta`.* The bundled contract interface there has no
   reward-form method (§9.10A item 10.5). A validator without the variable
   refuses a reward-form payment by item 1. A validator with the variable
   fails because it cannot load the method it needs, and refuses as well. A
   payer with the variable cannot encode a reward-form payment and does not
   send one: its payment step fails and the swap ends. So at
   `v3.0.0-beta` no reward-form payment is made or accepted.
4. *Against Reloaded (this repository, checked 2026-12-26; not
   corpus-sourced).* Reloaded's EVM payment check recognizes only the plain
   form, and its legacy `TakerFee` message is only the bare byte-string
   form. So a reference node with the variable set cannot complete a legacy
   EVM swap with a Reloaded node. A reference node without the variable
   (the released default) pays and expects the plain form, as Reloaded does.

> **Code-quality finding (informative; trigger: apparent while reading).**
> At both rows, the check of an ERC-20 payment made with the plain form
> does not compare the payment's token amount with the trade amount. It
> compares the amount only inside the reward-form branch. The value of the
> call is checked to be zero, and the contract state only to be "sent". So
> a reference maker would accept a plain ERC-20 taker payment carrying less
> than the agreed amount, and a reference taker would do the same for a
> maker payment. The fix is to compare the token amount argument with the
> trade amount in the plain form as well. *This repository (checked
> 2026-12-26; not corpus-sourced):* Reloaded's ERC-20 check already compares
> the amount argument, so no change is needed on the Reloaded side.

> **Code-quality finding (informative; trigger: an unimplemented placeholder
> apparent while reading).** At both rows, the QTUM coin's reward
> computations for the taker and the maker are placeholders that stop the
> running task when reached. With the variable set, a reference swap whose
> taker coin or maker coin is QTUM reaches one of them at its payment or
> validation step. The fix is to answer with a reward error, as every other
> family without a reward computation does.

**Item E3 — A party's own claim or refund of a reward-form payment.** In a
reward swap a node claims the counterparty's EVM payment with
`receiverSpendReward` and refunds its own with `senderRefundReward`. It
copies the payment call's three extra arguments unchanged, and names itself
as the receiver of the claim or the sender of the refund. In a plain swap it
uses the plain form. Before either call it reads the payment's state through
the `payments` view and goes on only while the state is "sent". The
reference node itself sends nothing to anyone as a reward. The contract's
code is not part of the historical record, only its interface. So which
account the contract pays the reward to is a property of the deployed
contract. The reference expects the caller of a reward-form claim or refund
to receive it, so a party that acts for itself gets the reward back.

Because the reward choice is held in memory only (item E1.1), a reward swap
that is resumed from its saved record runs as a plain swap. Its claim and
refund then decode the reward-form payment as the plain form, and that
fails.

> **Code-quality finding (informative; trigger: apparent while reading).**
> The reward choice of item E1.1 is set at the swap's start step and is not
> part of the saved record. A reward swap resumed after a restart cannot
> claim or refund its EVM payments, because it uses the plain form for a
> payment made with the reward form. The fix is to save the choice with the
> swap, for example in its start event, and read it back on resume.

**Item E4 — Contract address.** The reward form lives at the same contract
address as the plain form. No separate address and no separate coin setting
exist for it. A party's own payment, claim and refund go to the swap's
negotiated contract address, as in a plain swap. The watcher accepts a taker
payment that called either the coin's configured `swap_contract_address` or
its `fallback_swap_contract`, and sends its own call to the contract that
the payment called (§9.10A item 10.1). The activation parameter
`contract_supports_watchers` is read and stored at both rows, but it decides
nothing ([chapter 35](35-evm-v2-activation-rpcs.md)).

**Item E5 — The template positions for an EVM coin.** In the claim template
position the taker puts the maker payment's own signed transaction,
RLP-encoded, when the maker coin is EVM. In the refund template position it
puts its own taker payment's signed transaction when the taker coin is EVM.
Where the other coin is UTXO, its position holds the template of §9.10A item
3. The taker builds the templates and publishes only when `use_watchers` is
on and both coins opt in (§9.10A item 7.1). An EVM coin without the variable
opts out, so nothing is published for that swap. At `v3.0.0-beta`, a build
without the non-default build feature of §9.10A item 10.4 cannot produce the
EVM position. If the variable is set there, the taker logs the failure and
publishes nothing. It records no `WatcherMessageSent`. In practice a
`v3.0.0-beta` swap with an EVM payment and the variable set does not get
this far (item E2.3).

**Item E6 — How the EVM watcher finds spends, and when its own call counts
as done.**

1. *The taker payment.* The watcher checks the taker payment once, after the
   wait and the confirmation rule of §9.10A item 1 (that wait is common to
   every family). The payment must be in the reward form: the watcher
   decodes it as the reward-form payment only, so it refuses a plain-form
   taker payment. Beyond the sender (the address of the payload signer's
   key), the contract (item E4), the swap id, the receiver (the address of
   the payload's maker key), the secret hash and the lock time, it checks:
   - the payment's state through `payments`: "sent" or "spent";
   - the target code and the contract-reward flag against its own taker
     rule of item E1.4;
   - the reward amount against its own estimate at that moment, with the
     band of item E2.2;
   - for a token, that the call's value equals the reward amount.
   It does not check the value of a coin payment.
2. *A spend of the taker payment.* The watcher searches the event logs of
   the contract that the taker payment called, from the payload's taker-coin
   start block, as chapter 51 R87 item 2 describes. A `ReceiverSpent` log
   with the payment's id is a claim; a `SenderRefunded` log is a refund. The
   claim's secret is read from its call input (chapter 51 R86). At
   `v2.6.0-beta` the watcher accepts only a `receiverSpendReward` claim
   there; any other call is an error that stops it without claiming. At
   `v3.0.0-beta` either claim method is accepted.
3. *A spend of the maker payment.* The wait of §9.10A item 2.4 uses chapter
   51 R87 item 1 on the maker payment: `ReceiverSpent` logs only, of the
   contract the maker payment called, from the payload's maker-coin start
   block, until the deadline.
4. *Its own call.* The watcher's claim or refund counts as done once the
   node accepts the transaction and reports the watcher account's nonce
   above the call's nonce. The node is polled every second without a bound.
   No receipt is read, no execution status is checked and no confirmation is
   counted. The watcher then stops with the claimed or refunded outcome.

**Item E7 — QRC20 and the reward form.** No. At both rows a QRC20 swap
never pays with the reward form. Its payment, claim and refund calls are
always the plain form, whatever the variable says, and it recognizes only
plain-form calls. A QRC20 payment carrying a reward-form call is not
recognized as a swap payment and is refused. A QRC20 coin has no reward
computation. So with the variable set, a reference swap whose taker coin or
maker coin is QRC20 fails at its payment step, or at the check of the QRC20
payment (item E1.6).

**Item E8 — Storage and events of a reward-form payment.** The reference
reads a reward-form payment through the same surface as a plain one:
- the `payments` view, keyed by the 32-byte payment id; of its three
  outputs (a 20-byte hash, a 64-bit lock time and an 8-bit state) the
  reference reads only the state, for both forms, and never the stored hash
  or lock time;
- the same three events, `PaymentSent`, `ReceiverSpent` and
  `SenderRefunded`. In the bundled interface of `v2.6.0-beta` they are
  declared once for both forms, and the id is their first argument, not
  indexed.

A party finds its own earlier payment by the `PaymentSent` log whose data
begins with the id. Claims and refunds are found by the logs of
item E6, whatever form the payment used. The interface declares no
reward-specific event or view. Whether the deployed contract really keeps a
reward-form payment in the same storage is a property of that contract, not
of the historical record. The reference relies on it in every read above.

**Item E9 — Reward amount and gas price at the time of the watcher's call.**
The reward is fixed in the payment when the payer builds it (item E1.3); it
cannot change afterwards. The watcher compares it with its own estimate only
once, when it checks the taker payment (item E6.1). A reward below the band
stops the watcher there with an error, and so does one above the band at
`v2.6.0-beta`. When it later claims or refunds, the watcher does not compare
the reward with the gas cost of its call and skips nothing. It sends the
call at the coin's current swap gas price, with the coin's configured gas
limit for that operation (§9.10A item 10.1). The watcher does not check the
maker payment's reward at all.

**Item N — A taker that pays no DEX fee (network burn or waiver key).** This
confirms R10a at both rows and adds three points.
1. *The hand-off is not skipped.* The no-fee taker records an empty fee
   identifier (chapter 51 R14). It still builds both templates when
   `use_watchers` is on and both coins opt in. It publishes the payload with
   an empty fee field, records `WatcherMessageSent`, and repeats the payload
   on the cadence of §9.10A item 18. No other value and no sentinel is sent
   in the fee field.
2. *The watcher refuses it at admission.* A reference watcher decodes the
   payload and refuses it on the 32-byte step of §9.10A item 16 (R6a). That
   happens before any chain lookup and before the fee validation of R10b,
   which it never reaches. The refusal is logged and leaves no
   de-duplication entry behind. Every later copy is refused the same way.
3. *Propagation.* The payload decodes, so a relay propagates it as item G1.2
   says.

**Item R — Where this record differs from earlier text of this chapter.** The
earlier text stays as written (chapter 01).
- *§9.10A item 10.3 and item 15:* the reward question they held back is
  answered by items E1 to E9.
- *§9.10A item 10.1:* "the watcher always uses the reward form" holds for
  its EVM calls, and also for its check of the taker payment (item E6.1),
  so a reference EVM watcher helps only a taker whose EVM payment is in the
  reward form.
- *R16 and R17's reference-position note:* the EVM opt-in also governs the
  reward form of the swap itself (item E1.1); the two cannot be set apart at
  the reference.
- *R10a:* confirmed at both rows; item N adds that the taker still
  publishes.
- *R18 and D1:* the field there is the second protocol version's refund
  argument and is unrelated to the legacy reward form of these items.

## 9.11 Tests

T1. **Topic-shape test.** The substrate shall include a
    unit test asserting that the topic constructor returns
    the expected `<prefix>/<TICKER>` shape for at least
    one well-known ticker (e.g. `swpwtchr/BTC` for the
    Bitcoin ticker).

T2. **Versioned-envelope round-trip.** The envelope shall
    round-trip through the codebase's standard serde
    format for all defined variants.

T3. **State-machine transition table coverage.** Each
    legal transition listed in §9.6 shall have at least
    one unit test that exercises it; each illegal
    transition shall be a compile-time error per R11.

T4. **Field contents (R6b).** A taker's published payload for a
    UTXO-family swap shall carry, in the fee and payment fields, the
    32-byte displayed transaction ids of the fee and payment
    transactions (reversed hash order), and its two preimages shall
    deserialize as signed transactions whose single output pays the
    taker's own address.

T5. **Switches (R22, R23).** With `use_watchers: false` a taker shall
    publish no watcher payload; with `is_watcher` absent a node shall
    neither subscribe to a watcher topic nor start a state machine, and
    a relay shall still forward a watcher-topic message it does not
    process.

T6. **Publishing side of the transaction-helper topic (R24).**
    *(Reloaded-original; passed the KDF Dirty Gate with R24 on 2026-11-07.)* In a
    scripted legacy swap, the maker's taker-payment spend and the taker's
    maker-payment spend shall each produce exactly one message on the
    spent coin's `txhlp/` topic, signed as R24 item 5 says, carrying the
    transaction's bytes; a refund path shall produce one on the refunded
    coin's topic; a spend whose broadcast the backend refuses shall still
    produce one; the taker fee and the two payments shall produce none;
    and a v2 swap shall produce none at all.

## 9.12 Deferred Work

D1. **Activate the `watcher_reward` field.** Requires (a) a
    per-network policy parameter on the registry of
    [Chapter 6](06-network-id-seed-node.md) parallel to
    the burn-related entries; (b) code at the three
    refund-argument construction sites that derives the
    boolean from the policy; (c) coin-side handling for
    the `true` branch in each refund implementation. None
    of this is in scope at the time of writing.

D2. **Cryptographically-bound watcher attribution.** R5
    authenticates the publisher of the watcher message,
    not the watcher that subsequently broadcasts a
    preimage. A receipt-style mechanism that lets the
    network attribute a specific rebroadcast to a specific
    watcher would be required before any reward economy
    (D1) could distinguish honest watchers from
    free-riders. Not in scope today.

D3. **Eligible-coin-family expansion.** *Partially
    discharged.* R17 lists one eligible family today. The three
    UTXO-style families this entry originally described opted
    in until 2026-10-30 without any watcher method and were
    withdrawn by Decision BA; restoring them needs their
    watcher methods first (R17), together with the taker-side
    hand-off of R6a. Chapter 20 §20.10 D7 is the record
    of Siacoin's addition, including which of the coin-trait's
    non-trivial watcher methods it implements and which one
    (`create_maker_payment_spend_preimage`) it judges
    infeasible and deliberately leaves on the trait's own
    graceful default. Adding any further family still requires
    the family's transaction format to permit deterministic
    third-party rebroadcast given the watcher payload; each new
    family remains an additive opt-in (R16).

D4. **Operator-tunable timing.** R13's constants are
    literals. Exposing them as operator-tunables (per-coin
    or per-network) would let operators trade aggression
    for safety margin in environments with non-default
    latency profiles. Not in scope today.

D5. **Watcher coverage for a no-fee swap.** R10a records that
    neither this project nor the reference lets a watcher assist
    a swap that pays no DEX fee, and that the gap is structural
    rather than accidental: the watcher's first state is a
    fee-transaction validation, and that validation is also what
    binds the publisher to a swap that really started. Giving
    no-fee swaps watcher coverage therefore needs a replacement
    for that binding — the obvious candidate being the taker
    payment itself, validated first instead of second — and it
    needs the divergence treatment named in R10a, because a
    reference watcher would go on refusing. It is deferred, not
    rejected: the population affected is the two network
    burn/waiver keys, so the cost of leaving it open is small
    and the cost of getting the replacement binding wrong is
    not. Also, nothing in it should be attempted before the R6a
    defect is fixed, since no watcher assists any reloaded swap
    at all until then.

D6. **Per-node de-duplication keyed on a variable-length field.**
    R14 keys the one-state-machine-per-swap lock on the
    taker-fee hash. Under R6a that key is a fixed 32 bytes, so
    the keying is sound once the fee field carries a hash. Two
    residual cases are unaddressed and are not worth separate
    rules until R6a lands: a no-fee swap's empty field, which
    would collide across all such swaps if the lock were ever
    taken before the length check (this project should take it
    after), and a payload whose fee field is 32 bytes of a
    hash that names no on-chain transaction, which the lock
    accepts and the Validate-taker-fee state then rejects
    after its retry budget (R13) has elapsed.

## 9.13 External References

- The atomic-cross-chain-swap pattern (informal references
  and public wiki) on which the maker/taker
  secret-reveal protocol is based.
- The publish-subscribe overlay protocol the substrate
  uses for topic-based gossip (referenced via
  [Chapter 28](28-libp2p-modernization.md)).
- The gossip peer-identity scheme used by R5 for
  signed-envelope authentication.
- The state-machine runtime
  ([Chapter 14](14-state-machine-runtime.md)) on which the
  watcher state machine of §9.6 is built.
- The per-network-id configuration registry
  ([Chapter 6](06-network-id-seed-node.md)) on which D1's
  reward-policy parameter would be added.
- The fee-routing substrate
  ([Chapter 8](08-fee-routing-engine.md)) whose
  validate-fee surface the watcher invokes during the
  validate-taker-fee state of §9.6.
- The Siacoin integration
  ([Chapter 20](20-siacoin-integration.md) §20.10 D7), the
  fourth family added to R17's eligible set and the record
  of which coin-trait watcher methods it implements.
- *Added 2026-12-20 with §9.10A (passed the KDF Dirty Gate on 2026-12-20,
  measure 0.02, as part of that candidate):*
  - the MessagePack specification, and the published crate `rmp-serde`
    version 0.14.4, the version both reference rows pin. The crate's
    behavior is what item 20 records. Earliest-commit identifier not
    recorded (chapter 01 R14 gap).
  - the Electrum protocol method `blockchain.scripthash.get_history`, and
    the Bitcoin Core RPC `listsinceblock` with its wallet-only scope
    (item 2).
  - BIP 113 (median-time-past lock-time rule), through chapter 51 R88
    (item 5).
  - the public gossipsub specification, through chapter 28 R11a (item 12).
- *Added 2026-12-26 with §9.10C (passed the KDF Dirty Gate on 2026-12-26,
  measure 0.02, as part of that candidate):*
  - the public interface of the legacy EVM swap contract as bundled at each
    reference row: its method names, argument order and types, the
    `payments` view and its three outputs, and the three events with their
    non-indexed arguments (items E1 to E8). The contract's code is not part
    of the historical record and was not read.
  - the Ethereum contract ABI encoding (four-byte selector, then the
    arguments), and the RLP encoding of a signed transaction (item E5).

## 9.14 Baseline Verifications

The following are verifiable from the baseline state defined
in [Chapter 02](02-baseline-state.md), commit
`c1d46c0c1592faa0860f704008b2b2381bc3840f`:

V1. The baseline tree carries no watcher substrate. A
    tree-wide
    `git grep -E 'swap_watcher|swpwtchr|is_supported_by_watchers|watcher_reward'`
    against the baseline returns no matches.

V2. The baseline atomic-swap path treats refunds as the
    exclusive responsibility of the original transaction
    sender; the gap that R6-R10 close is therefore a
    pre-existing operational property, not one introduced
    after the baseline.

V3. The publish-subscribe overlay the substrate rides on is
    present at the baseline; the watcher substrate does
    not introduce the overlay, only a new topic family on
    it.

## 9.15 Provenance Footer

- *Status:* driving-spec.
- *Version:* v2.
- *Verified against:* baseline commit
  `c1d46c0c1592faa0860f704008b2b2381bc3840f`; absence of
  the watcher substrate and its identifiers at baseline
  verified via tree-wide `git grep`; the
  publicly-documented atomic-cross-chain-swap protocol
  pattern; the publish-subscribe overlay protocol used
  by the codebase; the state-machine runtime substrate
  bound by Chapter 14; the per-network configuration
  registry of Chapter 6 (referenced by D1); the fee-
  routing substrate of Chapter 8 (referenced by §9.6's
  validate-taker-fee state); the Siacoin integration of
  Chapter 20 §20.10 D7 (R17's fourth eligible family,
  cross-checked against this repository's own
  `is_supported_by_watchers` overrides across
  `mm2src/coins/`, not the forbidden corpus).
- *Forbidden corpus:* not consulted for anything in this chapter
  **except** R6a, R10a and deferred items D5 and D6, which were
  authored under the chapter-01 §1.4A two-team workflow and are
  scoped to three facts: that the taker-fee field of the watcher
  payload carries 32 hash bytes and that a watcher length-checks
  it and declines the payload before entering its first state;
  that a taker paying no DEX fee records an empty
  fee-transaction identifier and therefore publishes an empty
  field, so no watcher assists such a swap; and that the
  reference has no no-fee-specific watcher path, sentinel, or
  fee-validation bypass. Established under the public release
  designations `v2.6.0-beta` and `v3.0.0-beta`; the record is no
  more precise than those designations. The code-quality finding
  under R6a concerns **this repository's** own code and takes no
  forbidden-class input. No discretionary expression — no private
  type, field or function name, no body, control-flow
  transcription, local name, or error literal — was reproduced.
- *Dirty Gate clearance (chapter 01 T1, R40, R43) for R6a, R10a, D5
  and D6:* the forbidden-class-sourced material in this chapter is
  exactly what the scoped item above names — R6a and the informative
  block beneath it, R10a, and the deferred items D5 and D6 — together
  with the two footer items as they stood when that material was
  committed: the scoped record above, and the pending statement this
  item replaces. All of it was authored by the KDF Spec Reader under
  the two-team procedure of chapter 01 §1.4A and **passed the KDF
  Dirty Gate** on 2026-10-24: PASS, discretionary-expression measure
  0.00, finding list empty, and accordingly no remedy class for any
  line or for the candidate as a whole. The clearance is therefore
  **complete and not pending** for that material, and R40 withholds
  nothing in it. This item is written on the clean side from the
  verdict, which is record-keeping and adds no chapter content.

  *A second pass, and what the first one decided.* The first pass
  returned FAIL with one finding: one clause of the deferred item now
  numbered D6, leak category an ordering transcription, remedy class
  `remove`. It was remediated by deletion and not by rewording, as
  R40 requires. The second pass confirms that the removal is genuine,
  that no statement of equivalent content appears anywhere else in
  the chapter — inside the gated material or outside it — and it
  upholds rather than overturns the first pass's reasoning on both
  halves of that finding: the ordering requirement R6a states
  distinguishes two orderings whose difference an outside observer
  sees, which makes it abstract behavioral and lifecycle content,
  while the removed clause was the same form of statement with no
  such difference. The first verdict is superseded by the second and
  is not relayed further.

  **Only the named material was gated.** The remainder of the chapter
  was not re-examined in either pass and its earlier position is
  untouched by the verdict, so the `not consulted` position of the
  scoped item above continues to cover it; that item keeps its scoped
  form and is not generalized.

  *Which parts carry an inline pointer to this item, and why those.*
  R6a and R10a each carry a short clearance pointer, so that a reader
  or an implementer entering at the material passes the notice where
  the material appears (R40) and not only on reaching this footer.
  The set follows from what the gated material consists of: two of
  its four items are numbered, rule-bearing text — a hard length
  check an implementer codes from, and a bound behavior whose point
  is to tell a Coder what not to "fix" — inserted among R-numbers
  that have stood in this chapter since earlier revisions, which is
  exactly the case in which long-settled requirement and
  newly-cleared requirement are easy to confuse. The pointers sit at
  those two rules rather than at the heads of §9.4 and §9.6, because
  the surrounding rules of both sections (R6, R7, the state table,
  R11, R12) were never part of the candidate and a section-head
  notice would claim more than the verdict covers. D5 and D6 carry no
  pointer: a deferral binds nothing, so there is nothing in either to
  implement from, and each hands back to the rule that binds its
  subject — D5 to R10a, which names it, and D6 to R14 read under R6a
  — so a reader entering at either reaches a rule that does carry the
  notice. The footer items carry none for the reason that this
  section is where the record lives.

  The three elements of the R39 scope attestation, carried forward
  here in corpus-free terms as chapter 01 T1 requires. One of the
  three is a gap, and it is recorded as a gap:

  - *Extent.* The forbidden-class material corresponding to the
    subject matter this chapter names in its own terms: the
    third-party swap-watcher subsystem — the gossip payload surface
    of §9.4, the watcher lifecycle and the path by which a watcher is
    or is not started, the taker-side swap path that populates the
    payload, and the coin-layer watcher fee-validation surface.
    Quantity examined: **four files** of that subsystem — one in
    full, two in targeted regions, one at search level — together
    with a tree-wide identifier search across the compared tree to
    establish that no further material of the subsystem was left out
    of the comparison. **Reference version: not recorded, and not
    recordable in a record of this kind.** The gate reports that this
    element cannot be given within R39's limits: the single reference
    state available to it carries no publicly published release
    designation of its own, so identifying it would take a
    post-anchor commit identifier or a branch state, which chapter 01
    R11 and the reference-version limit of §1.7 withhold. The element
    is therefore absent rather than approximated, and T1 is satisfied
    by saying so — a completed clearance statement carries the three
    elements **or** states that an element is not recorded. Nothing
    in this clearance attests that the comparison was made against
    any named release. In particular, the two public release
    designations the scoped item above names are that item's record
    of where the Spec Reader established its three facts; **this
    clearance supplies no support for either of them**. Whether each
    is a publicly published release designation of the kind R11's
    carve-out admits is a separate question, checkable on the clean
    side against public release records, and it is not answered here.

  - *Method.* **Combined.** Reading, together with mechanical
    identifier and pattern searches over both the candidate and the
    compared tree, and a line-level comparison of the candidate's
    committed additions against the immediately preceding revision of
    this chapter to fix the gated extent. **This repository's own
    mechanical chapter-comparison tooling was not applicable and was
    not run:** the gated material embeds no code block, so the
    instrument had no operand. The absence is stated so that it is
    visible rather than implied.

  - *Measure.* **0.00** on the discretionary-expression basis — the
    same figure the leak report carries, not a second one — with
    dictated-interop and pinned-interface content excluded from the
    measured set before the judgment was made. **Judgment standard
    read against:** zero tolerance — one item of genuine
    discretionary expression fails a candidate however much
    legitimately dictated content surrounds it. The measured set was
    empty, so the PASS rests on that and not on a numeric margin.
    What the gated material touches the reference on is, in the
    verdict's terms: a field width that is part of the wire contract,
    outcome-level behavior, lifecycle ordering with externally
    observable consequences, the chapter's own descriptive labels,
    and statements about this repository's own code. Two further
    ordering statements in the gated material — the parity passage of
    R10a and the second residual case of D6 — were tested on the same
    standard as the first pass's finding and are clean, each
    distinguishing orderings whose difference is externally
    observable and each entailed by rules the chapter already
    carried. Absent throughout, as the verdict's classification
    records: private type, field, variable and function names;
    verbatim and near-verbatim bodies; step-by-step control-flow
    transcription; error and log string literals; per-method behavior
    tables keyed to internal names; internal module trees; and
    internal test-function names.
- *Reloaded-original amendment (2026-10-30, Decision BA): R17 and
  D3.* The UTXO-standard, BCH and QTUM families no longer opt in
  to watching. *Inputs:* this repository's own coin-trait
  overrides and watcher substrate, and a Reloaded seed's own log
  from a field run on the public network. No reference input was
  used, the amendment makes no parity claim, and it needs no
  Dirty Gate pass. Whether a reference node watches swaps of
  these families was open then and queued for a Spec Reader pass;
  the scoped addition of 2026-11-04 below answers it (PR #232,
  merged 2026-11-05).
- *Scoped addition (2026-11-04) -- R6b, R10b, R22, R23, T4, T5 and the
  reference-position note under R17.* **KDF Dirty Gate: PASS on 2026-11-04, measure 0.05.** Prompted
  by the watcher questions of the 0.4.0 cycle, including the one the
  2026-10-30 amendment queued. *Inputs:* the forbidden corpus at the rows
  `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A, identical at both,
  consulted **only** to establish: the orientation and width of the two
  transaction-identifier fields and what each coin family's two preimages
  are; which key signs the payload; what the fee validation of the first
  watcher state checks and does not check, for the UTXO and EVM families;
  which families opt in at the reference and under which key-policy
  condition; the two node-level configuration booleans and their defaults;
  and a relay's processing and propagation of watcher-topic messages. What
  crosses is behavior, dictated configuration keys (`is_watcher`,
  `use_watchers`) and wire-observable field properties; no private
  identifier, function body, helper decomposition, error, log or comment text
  was reproduced. The T-items are Reloaded-original.
  *Dirty Gate clearance (chapter 01 T1, R40).* PASS on 2026-11-04, measure
  0.05, no findings. *Extent:* the watcher substrate's payload contents, fee
  validation, family opt-in, node switches and relay handling, at
  `v3.0.0-beta` with `v2.6.0-beta` as cross-check; for the whole batch, 30
  source files and one dependency manifest were read at `v3.0.0-beta`, 29 of
  them checked by hash against the tagged states of both rows. *Method:*
  side-by-side reading of the compared regions against every added or changed line,
  plus that hash check; the gate script was not run because the candidate has
  no code blocks. *Measure:* 0.05, read against the standard that any
  discretionary finding fails a file; dictated-interop and public-surface
  tokens were excluded from the measured set.
- *Scoped addition (2026-11-07) -- R24, T6 and the compatibility note under
  R24.* **KDF Dirty Gate: PASS on 2026-11-07, measure 0.02.** *Inputs:* the forbidden corpus at the rows `v2.6.0-beta`
  and `v3.0.0-beta` of chapter 02 §2.15A, identical at both, consulted
  **only** to establish the publishing side of the transaction-helper topic:
  which swap steps publish, on success and on failure, in the legacy maker
  and taker swaps, their recovery paths and the watcher; which transactions
  never are; which coin kinds are excluded; which key signs; and that the v2
  swap protocol publishes nothing on the topic. Behavior and the dictated
  topic shape only; no private identifier, function body, helper
  decomposition, error, log or comment text was reproduced. The receiver
  facts R24 points to are those of chapter 51 R50B, gated 2026-11-04. T6 is
  Reloaded-original.
  *Dirty Gate clearance (chapter 01 T1, R40).* PASS on 2026-11-07, measure
  0.02, no findings. *Extent:* the publishing side of the transaction-helper
  topic in the legacy maker and taker swaps, their recovery paths, the watcher
  and the v2 swaps, at `v3.0.0-beta` with `v2.6.0-beta` as cross-check; for
  the whole batch, about 24 source files were read in full or in the relevant
  regions at the `dev (as of 2026-03-27)` row, whose source tree is identical
  to `v3.0.0-beta`, and the same modules were diffed against `v2.6.0-beta`.
  *Method:* reading, with mechanical cross-checks (diffs between the tabled
  states; pattern searches of the added lines for paths, identifiers and
  markers); the gate script was not run because the candidate has no code
  blocks. *Measure:* 0.02, read against the standard that any discretionary
  finding fails a chapter; dictated-interop and public-surface tokens were
  excluded from the measured set.
- *Scoped addition (2026-12-20, KDF Spec Reader, watcher round) -- §9.10A
  with its three code-quality findings, the status notes of that
  date under R3, R13, R17 and R23, the addition of that date to §9.13, and
  the status note of that date under chapter 51 R30.* **KDF Dirty Gate:
  PASS on 2026-12-20, measure 0.02, no leak findings (chapter 01 R40).**

  *Dirty Gate clearance (chapter 01 T1, R40).* The clearance covers the
  candidate this item names. It is complete and not pending. The three
  elements of the R39 scope attestation, in corpus-free terms:
  - *Extent.* The watcher subsystem of the legacy (v1) swap protocol:
    - lifecycle and admission;
    - the taker's hand-off, publication and restart detection;
    - for UTXO coins: building the templates, validation, the spend search
      and inserting the secret;
    - the EVM watcher's contract surface and its opt-in;
    - topic subscription and message dispatch;
    - payload encoding and the pinned encoder version.

    The comparison was at `v3.0.0-beta`, with about 15 files read, and at
    `v2.6.0-beta`, with a between-row diff of 5 watcher-related files and
    about 5 more files read. The held-back questions (rewards; the second
    swap-protocol version) were not compared.
  - *Method.* Reading, with mechanical cross-checks: row diffs, a
    tree-identity check, inspection of the contract interface, and pattern
    scans of the added lines. This repository's gate script was not run,
    because the candidate has no code blocks.
  - *Measure.* 0.02, read against the standard that any discretionary
    finding fails the candidate.

  *Inputs.* The forbidden corpus at the rows `v2.6.0-beta` and `v3.0.0-beta`
  of chapter 02 §2.15A. The working tree read for the second row has a tree
  identical to that row's tagged commit. The first row was read from its
  tagged commit and compared with the second. The corpus was consulted only
  to establish the following:
  - what the watcher checks on the taker payment of a UTXO coin, and how it
    searches for that payment's claim or refund;
  - the parameters of the two UTXO templates;
  - how the watcher inserts the secret into the claim template, and how it
    refunds;
  - which keys sign which object, single-key and HD;
  - the taker's watcher events, their data and the start-up detection of a
    watcher's action, and the two event vocabularies;
  - the `MM2.json` watcher keys and their defaults;
  - the maker-payment field;
  - the EVM watcher's contract methods, its arguments and its opt-in;
  - the token families' opt-in;
  - the activation route that subscribes the watcher topic;
  - that watcher jobs are not persisted;
  - that the maker has no hand-off;
  - the admission conditions and the absence of limits;
  - when the taker publishes;
  - the watcher's transaction-helper publications;
  - the decode outcome for a payload that does not parse;
  - that the watcher does not check template outputs.

  *What crosses.* Behavior; dictated configuration keys (`is_watcher`,
  `use_watchers`, `watcher_conf` and its four members); the operator-facing
  environment variable `USE_WATCHER_REWARD`; public RPC and event names;
  public contract-interface method names; and wire-observable encoding facts.
  No private identifier, function body, helper decomposition, error, log or
  comment text was reproduced. The two findings that a source comment
  prompted are restated as behavior.

  *Other inputs.* The public crate `rmp-serde` 0.14.4 (R5, crates.io). This
  repository's own code was used for two cross-checks: the watcher message
  interval constant, and the absence of a `watcher_conf` read. The vendored
  gossipsub copy was also consulted, for relay delivery to the consumer
  (chapter 28 R11a). None of these is corpus-sourced.

  *Not covered.* The two held-back questions (rewards; the second
  swap-protocol version). Nothing was run.
- *Reloaded-original amendment (2026-12-22): §9.10B.* What Reloaded binds
  for v1 taker watchers of the UTXO-standard, BCH and QTUM families and for
  watcher jobs kept over a restart. *Inputs:* §9.10A as cleared on
  2026-12-20, the maintainer's decisions of 2026-12-22 and this repository's
  own code. No other reference input was used. It needs no Dirty Gate pass.
- *Reloaded-original addition (2026-12-23): the key condition of §9.10B B1.*
  A status note at the end of §9.10B extends B1's key condition to BCH and
  QTUM and states that it also decides the watcher role. *Inputs:* the
  maintainer's decision of 2026-12-23 and this repository's own code. No
  reference input was used. It needs no Dirty Gate pass.
- *Reloaded-original addition (2026-12-24): stored jobs (§9.10B B10, B12).*
  A status note at the end of §9.10B records where the jobs are kept, the
  duplicate rule, what a resumed job does, the stored payload and the
  interval. *Inputs:* chapter 44 R44.9.5, the maintainer's decision of
  2026-12-24 and this repository's own code. No reference input was used.
  It needs no Dirty Gate pass.
- *Reloaded-original addition (2026-12-24): listing the stored jobs
  (§9.10B B12).* A second status note of this date, at the end of §9.10B,
  records the method `watcher::jobs`. *Inputs:* this repository's own code
  and plan. No reference input was used. It needs no Dirty Gate pass.
- *Reloaded-original addition (2026-12-26): the maker's claim is sent again
  (§9.10B B8, B9).* A status note of this date, at the end of §9.10B,
  records that the watcher broadcasts the maker's unconfirmed claim of the
  taker payment again. *Inputs:* the maintainer's decision of 2026-12-26 and
  this repository's own code. No reference input was used. It needs no Dirty
  Gate pass.
- *Reloaded-original addition (2026-12-26): after a refund, the watcher
  helps the maker's claim until a time bound (§9.10B B8).* A status note of
  this date, at the end of §9.10B, records that the watcher sends the
  maker's claim of the taker payment again instead of its own refund until
  the swap start plus 1.75 times the lock duration. *Inputs:* the
  maintainer's decision of 2026-12-26 and this repository's own code. No
  reference input was used. It needs no Dirty Gate pass.
- *Scoped addition (2026-12-26, KDF Spec Reader, watcher-families round) --
  §9.10C with its three code-quality findings, the status notes of that date
  under R10a and after §9.10A item 10, the addition of that date to §9.13,
  and the status note of that date under chapter 51 R68.* **KDF Dirty Gate:
  PASS on 2026-12-26, measure 0.02, no leak findings (chapter 01 R40).** The
  reference-state check found every row name used to be tabled and to be the
  state compared.

  *Dirty Gate clearance (chapter 01 T1, R40).* The clearance covers the
  candidate this item names. It is complete and not pending. The gate
  classified the contract method, view and event names and the argument
  codes as public, forced interface, and the gas amounts, the 1.5 factor,
  the validation band and the retry interval as interop behavior constants.
  The three elements of the R39 scope attestation, in corpus-free terms:
  - *Extent.* The legacy (v1) watcher-reward and EVM swap-contract surface:
    reward computation and validation, the message shape that carries
    payment instructions, the selection of a reward swap in the maker and
    taker machines, and the bundled legacy contract interface. The
    comparison was at `v2.6.0-beta` and at `v3.0.0-beta`, with about seven
    files at each row. Watcher admission, propagation and the
    transaction-helper receiver were read only as far as needed to classify
    the lines; they had no full accuracy review.
  - *Method.* Reading, with a token search of every code token and numeric
    constant of the candidate at both tagged commits. This repository's gate
    script was not run.
  - *Measure.* 0.02, on the basis of chapter 01 R35.

  *Inputs.* The forbidden corpus at the rows `v2.6.0-beta` and
  `v3.0.0-beta` of chapter 02 §2.15A, both read from their tagged commits.
  It was consulted only to establish:
  - how a watcher admits, drops and propagates a payload whose coins do not
    opt in, and which variants the watcher message has;
  - what a receiver of the transaction-helper topic does for each coin
    family, and which activation route subscribes it;
  - when a legacy maker or taker uses the reward form of the EVM swap
    contract, how the reward arguments and amount are set, and which message
    carries reward data;
  - how a counterparty payment in either form is validated, and what a party
    calls when it claims or refunds for itself;
  - the contract address the reward form uses, and the EVM template
    positions of the payload;
  - how the EVM watcher validates the taker payment, finds spends, and
    treats its own call;
  - QRC20's use of the reward form, the storage and events read for a
    reward-form payment, and how the reward relates to gas at the watcher's
    call;
  - what the taker and the watcher do in a swap that pays no DEX fee.

  *What crosses.* Behavior; the operator-facing environment variable
  `USE_WATCHER_REWARD`; dictated configuration and activation keys
  (`is_watcher`, `use_watchers`, `swap_contract_address`,
  `fallback_swap_contract`, `contract_supports_watchers`); public contract
  method, view and event names with their argument order, types and on-chain
  codes; public event and wire message names; and wire-observable encoding
  facts. No private identifier, function body, helper decomposition, error,
  log or comment text was reproduced.

  *Other inputs.* This repository's own code, for two cross-checks: the
  form of Reloaded's legacy `TakerFee` message, and which form and which
  arguments Reloaded's EVM payment check accepts. None of these is
  corpus-sourced.

  *Not covered.* The second swap-protocol version. What a watcher does with
  a TRON payload when the variable is set. Nothing was run.
- *KDF Spec Reader addition (2026-12-26): pointer after R18.* A
  cross-reference to the chapter 52 and chapter 17 notes of that date on
  version-two swaps and watchers. It states no reference fact beyond
  those notes, and is gated together with them. *Dirty Gate clearance:*
  **passed the KDF Dirty Gate** on 2026-12-26 (PASS, 0.01, no leaks), in
  one pass with those notes, run by a context other than the one that
  authored them (chapter 01 R41). *Extent:* the version-two contract
  ABIs, the version-two EVM and NFT coin operations, the version-two
  machines, runner, status RPCs and message receive path, the gossip
  dispatcher's watcher-topic branch, where the watcher switches are
  read, the topic subscriptions of legacy coin activation and the
  order-matching start of a version-two swap; twelve source files at
  each of the rows `v2.6.0-beta` and `v3.0.0-beta`, plus a search across
  the whole record for the switches, the topic and the reward flag.
  *Method:* reading plus a mechanical six-word-sequence comparison,
  which found no shared sequence; `tools/clean_room_gate.py` was not
  run. *Measure:* 0.01 on the chapter 01 R35 basis. No sentence of this
  chapter is changed.
- *Reloaded-original addition (2026-12-27): a claim that is not final does
  not lead to the claim of the maker payment at once (§9.10B B8).* A status
  note of this date, at the end of §9.10B, records that a maker's claim of
  the taker payment that is not yet final leads to the wait that follows the
  taker payment, which claims the maker payment from the help end on while
  that claim is still seen, and refunds the taker payment only when the maker
  payment is known not to be claimed or is refunded. *Inputs:* the
  maintainer's decisions of 2026-12-27 and this repository's own code. No
  reference input was used. It needs no Dirty Gate pass.
- *Reloaded-original addition (2026-12-27): each watcher job keeps two
  deadlines taken from the maker payment's lock time and delays its own waits
  by a random share of up to a tenth (§9.10B B3, B7, B8, B9).* A status note
  of this date, at the end of §9.10B, records the claim deadline and the
  refund deadline of a job, the margin they keep from the lock times, the
  random share that stretches each wait from where it begins, and how the
  deadlines replace the help end. *Inputs:* the maintainer's decisions of
  2026-12-27 and 2026-12-28 and this repository's own code. No reference input
  was used. It needs no Dirty Gate pass.
- *Reloaded-original addition (2026-12-29): the wait for the refund to become
  possible keeps searching the taker payment (§9.10A item 5, §9.10B B8).* A
  status note of this date, at the end of §9.10B, records that each round of
  that wait searches the taker payment, that a refund goes only after a
  determined "not spent", that a maker's claim found there leads to the claim
  of the maker payment or to the wait after a claim, and how the pauses of
  that wait are cut at the deadlines. *Inputs:* the maintainer's decisions of
  2026-12-29 and this repository's own code. No reference input was used. It
  needs no Dirty Gate pass.
- *Reloaded-original addition (2026-12-30): from the maker payment's lock
  time on, the waits of a job back off (§9.10B B9).* A status note of this
  date, at the end of §9.10B, records one rule for the pauses of every wait:
  short pauses and a round at each deadline ahead, and from the maker
  payment's lock time on a pause that doubles up to one hour while nothing
  changes and no spend is open, set back by a change. The read of the secret
  follows the same rule. *Inputs:* the maintainer's decisions of 2026-12-29
  and 2026-12-30 and this repository's own code. No reference input was
  used. It needs no Dirty Gate pass.
- *Reloaded-original addition (2027-01-01): the finality of the maker's
  claim is read from the current spend of the taker payment (§9.10B B8,
  B9).* A status note of this date, at the end of §9.10B, records that the
  wait for the taker's own claim, the read of the secret and the wait for the
  claim of the maker payment to become final search the taker payment once
  per round while the maker's claim is not known final, and take the claim
  found as the current one, so a claim replaced by a fee raise still answers
  final. *Inputs:* the maintainer's decision of 2027-01-01 and this
  repository's own code. No reference input was used. It needs no Dirty Gate
  pass.
