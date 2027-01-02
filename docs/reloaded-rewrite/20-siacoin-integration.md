# Chapter 20 -- Siacoin Network Integration

**Status:** driving-spec

> **One-sentence claim:** the project shall provide a Siacoin
> coin-support module that activates a single-address Sia wallet
> over a walletd HTTP backend, reports balance and broadcasts
> value transfers in Sia's native units, and participates in the
> V1 atomic-swap protocol by realising the HTLC as a native Sia
> spend policy whose success path is unlocked by a SHA-256
> preimage and whose refund path is unlocked by a time lock
> (a Unix timestamp) -- conforming on the wire to the public Sia
> consensus/transaction formats and to the walletd HTTP API.

## 20.0 Executive Summary

Siacoin support is a coin-support module within the workspace's
multi-protocol coin crate. It is **not** a UTXO or EVM family
member: Sia has its own consensus model, its own address and
unit encodings, and its own daemon-side wallet (walletd) that
holds chain state. The module therefore owns no local persistent
chain store; it queries walletd on demand.

The integration delegates **all chain-side primitives** -- key
handling, address derivation, transaction construction and
signing, spend-policy HTLC construction, and the walletd HTTP
client -- to an external Sia Rust library bound through that
library's public API. This chapter's subject is the *KDF-side
adapter*: the code that makes a Sia wallet present as a coin to
the rest of the workspace (the coin trait surface, the
activation flow, the swap-protocol participation, the withdraw
path, and the deferred-work boundary).

The bound surface covers:

- a public coin type, generic over its HTTP backend, that the
  workspace's coin enum carries as a dedicated variant;
- a coin-activation RPC surface and a one-time DEX-fee address
  resolution keyed to the active network id;
- the protocol primitives and unit conventions Sia dictates;
- the atomic-swap HTLC realised as a native Sia spend policy,
  and the V1 swap-protocol obligations the module must meet;
- the walletd HTTP endpoints the module consumes;
- the value-transfer (withdraw) behaviour, including the
  transaction carrier the withdraw response and the legacy
  broadcast method exchange; and
- the explicitly deferred pieces (multi-account HD, history
  persistence, swap-spend search, message signing, V2 swap
  protocol, watcher eligibility).

> **Binding scope (R36).** Throughout this chapter, requirements
> bind observable *behaviour*, the *public* cross-crate interface
> the rest of the workspace calls, and externally *dictated*
> interop (the Sia consensus/transaction wire formats, the
> walletd HTTP API, the unit and address encodings, the SLIP-44
> coin type, the SHA-256 HTLC secret hash, and the public
> activation RPC method strings -- marked R29/R31/R33). The
> private types, field layouts, helper decomposition, control
> flow, local names, transaction-builder call chains, and
> diagnostic wording an implementation uses to meet these
> requirements are informative, not mandated. Where a fragment is
> reproduced because the wire format, the daemon API, or a public
> crate API dictates it, that is stated explicitly and
> distinguished from the discretionary Rust shape around it.

## 20.1 Baseline Verification

The Siacoin integration is a **post-2022** feature. It is absent
from the baseline anchor of [Chapter 02](02-baseline-state.md)
(commit `c1d46c0c1592faa0860f704008b2b2381bc3840f`, 3 June 2022):
no Siacoin coin-support module, no Sia activation path, and no
Sia variant in the workspace coin enum exist at that revision.
The classification here is by *component role and first-
introduction epoch only*; it is derived from the project's own
revision history and does **not** transcribe code.

| Component (role) | Basis |
| --- | --- |
| Siacoin coin-support module (coin type, activation, swap-ops, withdraw) | Introduced after the baseline anchor. |
| Sia variant in the workspace coin enum | Introduced after the baseline anchor. |
| Sia coin-activation task surface | Introduced after the baseline anchor. |

Per §1.3, the entire module is in clean-room remediation scope
(it is **not** baseline-carryforward). This chapter is therefore
a clean-room driving-spec: it states the integration's contract
by behaviour and public/dictated interface only, and does not
reproduce the authorial expression of the post-2022 module.

## 20.2 Subsystem Placement

The Sia coin-support module lives inside the workspace's
multi-protocol coin crate, alongside the UTXO, EVM, and
Tendermint families. The split of responsibilities is binding;
the file layout that realises it is discretionary (R36):

- a **public coin type** and its cross-crate trait
  implementations (§20.3, §20.7);
- a **configuration / activation-request** surface and the
  builder that produces an activated coin (§20.4);
- a **protocol-primitive / unit** surface mediating between Sia's
  native units and the workspace's decimal-amount type (§20.5);
- a **swap-protocol** surface realising the HTLC lifecycle
  (§20.6, §20.7);
- a **withdraw** surface (§20.9).

All chain-side primitives are supplied by an external Sia Rust
library consumed through its public API. The module binds that
library; it does not vendor or reproduce its internals. The
network-id-keyed DEX-fee configuration is read from the
workspace's network-config substrate (see
[Chapter 06](06-network-id-seed-node.md)).

## 20.3 Public Coin Type and Cross-Crate Surface

The module exposes a public coin type that is **generic over its
HTTP backend**: the coin is parameterised by the Sia API client
trait(s) it talks to, so that a test build can substitute a mock
client without compiling out production behaviour, and a public
type alias fixes the concrete production client for normal use.

> **Binding scope (R36).** The genericity over the API-client
> trait and the existence of a concrete production alias are
> binding architectural facts. The exact struct name, its field
> set, the interior-mutability choices (e.g. atomic vs. locked
> storage of the confirmation count), and the private field used
> to cache the fee address are discretionary realisation details.

Binding cross-crate facts:

**R-T1.** The coin type MUST implement the workspace's standard
coin trait surface -- the general coin trait, the market/
chain-operations trait, and the V1 swap-operations trait -- so
that the swap engine, the RPC layer, and the activation layer
interact with Sia through the same abstractions they use for
every other coin. These traits are the *public* cross-crate
contract; their method semantics are bound by the coin-trait
and swap chapters, not redefined here.

**R-T2.** The coin type MUST be carried by the workspace coin
enum as a dedicated Sia variant, so that coin-generic call sites
(swap engine, RPC dispatch, balance reporting) can dispatch on
it.

**R-T3.** The coin MUST carry a cross-coin private-key policy
value (the same policy abstraction used by other coins: legacy
single-key, derived HD account, hardware-wallet placeholder).
At the time of writing only the single-key and the single-
address HD-account paths reach a successfully activated coin;
every other policy value MUST fail activation with a typed
error rather than panicking.

**R-T4.** The DEX-fee destination address MUST be resolved
exactly once, at activation, and cached on the coin; per-swap
code MUST reference the cached value rather than re-deriving it.

## 20.4 Activation and Fee-Address Resolution

Siacoin activates through the workspace's **standalone-coin
task-activation** mechanism. The public RPC method strings are
dictated by the activation framework's namespace convention and
are part of the external API contract:

| Method string | Role |
| --- | --- |
| `task::enable_sia::init` | Begin Sia activation (long-running task) |
| `task::enable_sia::status` | Poll activation status |
| `task::enable_sia::user_action` | Shared task user-action method (a Sia task never waits for one) |
| `task::enable_sia::cancel` | Cancel activation |
| `enable_sia` | Flat alias of `task::enable_sia::init` (returns a task id, not a one-shot result) |
| `enable` (legacy v1) | Synchronous legacy activation of a Sia-protocol coin |

> **Binding scope (R36).** The method strings above are dictated
> public API (R33). The activation-request shape is a public
> deserialization contract: it MUST carry the walletd client
> configuration (base URL and auth, owned by the client) and MAY
> carry the required-confirmations setting, the `tx_history`
> switch, and a single-address-mode gap-limit field that is
> currently accepted but not yet acted upon. The concrete Rust
> type name and field identifiers of that request are
> discretionary except where a field name is itself part of the
> JSON contract a caller sends. The complete activation wire
> contract (request members and defaults, in-progress values,
> result shape, error discriminants and their HTTP statuses, the
> walletd-unreachable mapping, and the legacy `enable` leg) is
> bound by [Chapter 46](46-sia-v2-activation-rpcs.md).

**R-A1 (activation flow).** Activation MUST:

1. Parse the coin's static configuration (ticker, required
   confirmations) from the coin's JSON config entry.
2. Derive the active Sia keypair from the supplied private-key
   policy: a single-key policy yields the key directly; an
   HD-account policy yields a single derived address via SLIP-10
   ed25519 derivation (§20.4.1); any other policy fails with a
   typed error.
3. Construct the walletd HTTP client from the request's client
   configuration. The client owns the walletd base URL and auth;
   **no walletd URL is embedded in the module.**
4. Resolve the DEX-fee address for the active network id
   (§20.4.2) and cache it on the coin.

### 20.4.1 HD derivation path (dictated coin type)

When the HD-account policy is used, the module derives a single
address using SLIP-10 ed25519 derivation under the Sia BIP-44/
SLIP-44 registered **coin type 1991**. The coin-type value is
dictated by the public SLIP-44 registry; operating in
single-address mode (one derived address per HD account, rather
than full multi-account discovery) is a project convention bound
as behaviour (§20.10 D1 names the multi-account gap). The
account/change/index components below the coin type are fixed
for single-address mode.

> **Binding scope (R36).** Coin type `1991` and the SLIP-10
> ed25519 scheme are dictated (R29/R33). The exact derivation-
> path string constant, the lazy-static carrier, and the
> single-address-mode index choices are discretionary.

### 20.4.2 DEX-fee address resolution (dictated by fee routing)

The module MUST look up the DEX-fee public key configured for
the active network id (via the network-config substrate of
[Chapter 06](06-network-id-seed-node.md) / the fee-routing engine
of [Chapter 08](08-fee-routing-engine.md)), decode it as an
ed25519 public key, and derive the corresponding Sia address.
This is the only place the fee address is computed. The set of
per-network fee public keys is dictated by the fee-routing
configuration, not by this module.

## 20.5 Protocol Primitives and Units (dictated interop)

The following are dictated by the public Sia network protocol and
its public Rust library API; the module binds them, it does not
define them. They are reproduced here only as the interop contract
(R29/R31/R33):

| Primitive | Dictated form |
| --- | --- |
| Signature scheme | ed25519 |
| Public key | 32-byte ed25519 public key |
| Address | derived from the public key; Sia hex address with checksum |
| HTLC secret hash | SHA-256 of the swap preimage |
| Transaction model | Sia V2 transactions, JSON-serialised on the walletd wire |
| Transaction id | Sia transaction hash (`Hash256`) |
| Smallest unit | hastings; **1 SC = 10^24 hastings** |

**R-U1 (units).** All amounts the module exchanges with the rest
of the workspace MUST be denominated in whole SC using the
workspace decimal-amount type, converting to/from hastings at the
dictated `10^24` ratio. Balance reporting, withdraw amounts, and
swap amounts all cross this boundary.

> **Binding scope (R36).** The ed25519 scheme, the SHA-256 secret
> hash, the address/units encodings, and the V2-transaction JSON
> wire form are dictated by Sia and walletd. The Rust types that
> carry them (supplied by the external Sia library) are that
> library's public API; the module's private unit-conversion
> helpers and constants are discretionary.

## 20.6 Atomic-Swap HTLC as a Native Spend Policy

Sia has no Bitcoin-style locking script and no Solidity contract.
The HTLC is realised as a **native Sia spend policy** constructed
through the external Sia library's public API. The behavioural
contract the module MUST meet:

**R-H1 (HTLC output).** A swap payment MUST fund a transaction
output locked to a spend policy that encodes: the two
counterparties' ed25519 public keys, a time lock given as a Unix
timestamp (the policy's `after` form; the refund path becomes
spendable once the chain's median block timestamp has passed it,
R-H4), and the SHA-256 secret hash. The funding output MUST be
placed at a fixed, deterministic position in the funding transaction so
that validation and spend code can locate it positionally without
scanning.

**R-H2 (success path).** The spending counterparty MUST be able
to claim the output by satisfying the policy with the secret
preimage together with a valid signature. A claim is only valid
when `SHA-256(preimage)` equals the secret hash embedded in the
output.

**R-H3 (refund path).** The original funder MUST be able to
reclaim the output after the time lock elapses by satisfying the
policy with a signature plus the elapsed time-lock condition.

**R-H4 (refund eligibility).** Whether the refund path is yet
spendable MUST be decided by comparing the chain's median block
timestamp against the locktime, using the walletd consensus
tip-state (§20.8), not local wall-clock time.

> **Binding scope (R36).** The atomic-swap spend-policy shape,
> its success/refund satisfaction forms, and the SHA-256 binding
> are dictated by the Sia consensus model and the external
> library's public spend-policy API (R29/R31). The local
> variable names, the builder/satisfier call chains, and the
> fixed output-index constant are discretionary.

## 20.7 V1 Swap-Protocol Obligations

The module implements the workspace's **V1** swap-operations
trait (the V2 protocol is deferred, §20.10 D5). This section
binds the swap obligations behaviourally; it does **not**
enumerate internal method bodies. The trait method *names* are
the public cross-crate contract defined by the coin crate and
bound by the swap chapters ([Chapter 13](13-swap-version-negotiation.md));
their per-coin realisation for Sia MUST provide:

**R-S1 (DEX fee).** Send the taker DEX fee as a Sia value
transfer to the resolved fee address (§20.4.2), carrying the swap
UUID in the transaction's arbitrary-data channel so the fee can
be correlated to the swap and validated.

**R-S2 (payments).** Send maker and taker HTLC funding payments
per §20.6 (R-H1).

**R-S3 (spends).** Spend a counterparty's HTLC payment via the
success path (R-H2), supplying the secret preimage; mirror for
both maker and taker roles.

**R-S4 (refunds).** Reclaim one's own HTLC payment via the refund
path (R-H3) once eligible (R-H4); mirror for both roles.

**R-S5 (validation).** Validate an observed DEX-fee transaction
(output destination, amount, embedded UUID, minimum height) and
an observed HTLC payment (output amount and that the output is
locked to the expected spend policy for the agreed parameters).

**R-S6 (secret extraction).** Given a spend transaction that took
the success path, recover the secret preimage from the satisfied
policy's revealed preimage(s) by matching `SHA-256(preimage)`
against the expected secret hash.

**R-S7 (payment lookup).** Answer "has my payment been sent" by
querying walletd for the relevant address event(s).

> **Pointer (2026-11-22).** [Chapter 39](39-zcash---z_coin-shielded-coin.md)
> §39.11.5A, R39.11.5A.8, records what the reference answers here at the rows
> `v2.6.0-beta` and `v3.0.0-beta`: a failed events request is answered as "not
> sent", an empty list likewise, and otherwise the first event decides.
> D39.11.5A.1 there asks whether this project classifies the failed request as
> undetermined instead, as R-S8 already requires for the spend search. The
> pointer is a Spec Reader addition and passed the KDF Dirty Gate with that
> subsection on 2026-11-22.

**R-S8 (swap-spend search).** The swap-spend search operations MUST
distinguish three outcomes, not two: a payment spent via the revealed
secret, a payment refunded via the timelock, and a payment that is
genuinely still unspent -- by walking the HTLC address's walletd
event log for the event that consumes the payment's HTLC output and
classifying it against the expected secret hash, as §20.10 D3
describes. Only a genuinely unspent payment MAY report "not found";
a query failure (the walletd lookup itself erroring) MUST NOT be
folded into "not found", because `recover_funds` (chapter 51 R33)
treats "not found" as a confirmed negative and acts on it -- collapsing
a real error into that outcome was the deferred-implementation-era gap
§20.10 D3 records, now closed.

**R-S9 (negotiated HTLC key).** The module MUST answer the two
coin-layer key operations the legacy negotiation depends on --
key derivation and counterparty-key validation, bound by
[Chapter 51](51-legacy-v1-swap-state-machine.md) R63 -- with its
own ed25519 key rather than with the node's secp256k1 key, which
Sia cannot sign with. Both sides use the fixed 33-byte field
width of chapter 51 R62, filled by the ed25519 convention that
chapter's R64 dictates: on send, the 32 native key bytes in the
leading positions with the final byte zero; on validate, exactly
33 bytes whose leading 32 bytes are a well-formed curve point; on
use, the leading 32 bytes. This is what makes the keys the two
peers negotiate agree with the keys the spend policies of §20.6
are built from.

**R-S10 (negotiated secret hash MUST be the 32-byte algorithm).**
The `secret_hash` a Sia-involved legacy swap negotiates and that
this module's payment-argument parsing consumes (R-S1 through
R-S5) MUST be the 32-byte `SHA-256(secret)` value, never the
20-byte default -- [Chapter 51](51-legacy-v1-swap-state-machine.md)
R72 makes this selection mandatory, on either the maker or the
taker side, precisely because §20.6's native spend-policy hash
lock (R-H1, R-H2) has no provision for being satisfied by, or
constructed from, any other width. This module's own argument
parsing is not the place that width is enforced or relaxed: it is
entitled to assume chapter 51's negotiation layer already
delivered a 32-byte value, and MUST continue to reject a
`secret_hash` of any other length as a parse failure rather than
attempt to pad or reinterpret it. *(Updated 2026-11-07.)* The
selection is performed: the legacy maker swap calls
`select_secret_hash_algo` (`lp_swap.rs`) once per swap and the taker
adopts the negotiated value, so a Sia-involved legacy swap negotiates
the 32-byte value. The other leg's coin layer derives what its own
construction needs from that shared value (chapter 51 R72A): the UTXO
layer and, as of this change, the EVM coin layer do. This module's own
parsing stays 32-byte-only, as above. Chapter 51 §51.9.1 records the
detail.

**R-S11 (trading floors; Spec Reader 2026-10-25, cleared by the
Dirty Gate with chapter 60 on 2026-10-25).** Sia's minimum trading volume and
minimum transaction amount are both one hasting (10^-24 SC) in both
reference designations (`v2.6.0-beta` and `v3.0.0-beta` agree) and in
reloaded (the minimum trading volume only until 2026-11-07; see the
revision note). Every Sia HTLC spend and refund deducts a fixed miner fee of
0.00002 SC from the HTLC value in both trees, so a Sia payment of 0.00002 SC or
less, which every order builder accepts, can be neither spent nor
refunded; the module MUST refuse such a spend or refund with an orderly
error rather than build it ([Chapter 60](60-trading-floors-and-refusal-contract.md)
row S1, R60.5.6 row 8, finding F2). Whether reloaded also raises its Sia
floor is a maintainer decision (chapter 60 D60.2).

> **Resolution (2026-10-25, clean-room-original).** The maintainer kept
> the Sia floors at parity and chose chapter 60's local pre-trade check
> (R60.6.7), which refuses an order of this node's own whose Sia leg does
> not exceed the miner fee; chapter 60 D60.2 records the decision.
>
> **Clean-side correction (2026-10-25).** The miner fee above was first
> given as 0.02 SC, the figure in the `sia-rust` constant's own comment.
> The constant is 2 × 10^19 hastings, which is 0.00002 SC. The text now
> says so. **As built in PR #73:** the legacy refund and the version-two
> spends and refund refuse a value not above the fee with an orderly error.
>
> **Observed rate (2026-11-04, informative).** Walletd's recommended fee
> (`GET /api/txpool/fee`, hastings per weight unit) was 10^19 on the public
> mainnet walletd, which is the absolute minimum the recommendation can take
> (1 SC per 100 KB, walletd/coreutils). The fixed miner fee of this section is
> 2 x 10^19 hastings in total. In mainnet tests (2026-11-04, seven
> completed Siacoin swaps and one refund, wire sizes of 912 to 1,735 bytes)
> every swap and refund transaction paid that fixed fee and was mined in the first block after it was
> broadcast, also with up to 50 transactions in the pool; the fee was about 450
> to 850 times below the recommended rate for the transaction's wire size. The
> txpool has no minimum-fee check on admission (it evicts the lowest fee
> density first when full). The fixed fee is therefore kept; whether it is
> enough under congestion, when a spend or refund could wait or be evicted, is a
> watch item. The size the withdraw estimator multiplies by the rate is the
> length of the transaction's signature-hash form, which is smaller than its
> wire form (§20.10 D6); the network accepted the resulting fees. The trade
> preimage showed 0.00001 SC as the miner fee of a Siacoin payment, half of the
> fixed fee actually paid (fixed 2026-11-07).
>
> **Observed rate, continued (2026-11-10, informative).** Six more swap
> transactions and two refunds (two swaps on netid 6133, one maker-side
> refund, one refund at a restart) paid the fixed fee; the refunds were mined
> in the next block. The watch item stands.
>
> **Revision (2026-11-07, clean-room-original).** Reloaded raises its Sia
> minimum trading volume to ten times the fixed miner fee (0.0002 SC). The
> one-hasting floor let the default minimum volume of a Sia order fall under
> the miner fee, which the pre-trade check of R60.6.7 then refused. The
> minimum transaction amount stays one hasting. The receiver's trade fee is
> reported as paid from the HTLC value, and all reported Sia miner-fee figures
> are the fixed 0.00002 SC.

**R-S12 (taker DEX fee by network; Spec Reader round 0.4.0-14, passed
the KDF Dirty Gate on 2026-11-10).**

> **Clearance (chapter 01 R40) -- passed the KDF Dirty Gate on
> 2026-11-10, measure 0.03 (attestation in §20.12).** R-S12, T-S1, the
> code-quality note under them and the matching §20.12 entry were
> authored in Spec Reader round 0.4.0-14 from forbidden-class input
> taken under chapter 01 §1.4A at the two designations `v2.6.0-beta` and
> `v3.0.0-beta` of [Chapter 02](02-baseline-state.md) §2.15A.

The facts below hold at `v2.6.0-beta` (the netid-8762 reference) and at
`v3.0.0-beta` (the netid-6133 reference); where the two differ the item
says so.

1. **Rate: the general schedule, no Sia-specific figure.** At neither
   designation does the Sia taker fee have a rate of its own. Its amount
   is the general fee descriptor of [Chapter 08](08-fee-routing-engine.md):
   the build's global base rate -- 1/777 at `v2.6.0-beta`, 2/100 at
   `v3.0.0-beta` -- or that build's discounted rate when either ticker of
   the pair is the build's discount ticker (`"KMD"` selecting 9/7770 at
   `v2.6.0-beta`; `"GLEEC"` selecting 1/100 at `v3.0.0-beta`), multiplied
   by the taker volume and floored at the taker coin's minimum
   transaction amount, which for Sia is one hasting (R-S11). The rate is
   selected by the pair's two tickers against the build's single global
   schedule ([Chapter 06](06-network-id-seed-node.md) §6.6A.4): not per
   netid, not per coin, not per coin family, and not by any field of the
   coin's configuration entry. Sia participates in no burn form at either
   designation; a Sia fee is always the plain single-output form of
   chapter 08 R15 (`Standard`). For Reloaded, this means the rate the
   active per-netid `NetConfig` returns under chapter 06 R17 (1/777 and
   9/7770 by `"KMD"` on netid 8762; 2/100 and 1/100 by `"GLEEC"` on netid
   6133) is exactly the rate the reference of that netid charges and
   expects for Sia, and **no Sia-specific rate field is to be added** to
   the network configuration.

2. **Destination: one ed25519 key, identical on both netids.** At both
   designations the fee output pays the Sia address derived from a single
   ed25519 public key compiled into the build's shared constants, derived
   once at load and reused for every swap; the secp256k1 fee key the swap
   engine hands the coin layer plays no part for Sia. That ed25519 key is
   the **same value** at `v2.6.0-beta` and at `v3.0.0-beta`, although the
   secp256k1 fee key and the burn key did change between those
   designations. The Sia fee destination is therefore identical on netid
   8762 and netid 6133. Reloaded already records that value as the
   ed25519 flavour of both netids (chapter 06 §6.1, R8), and §20.4.2
   derives the address from it. For both netids the value is a dictated
   inter-operability constant: changing it on either netid makes every
   reference maker of that netid refuse this node's Sia taker fee
   (item 3), so it MUST NOT be presented as an operator-tunable setting.

3. **Maker validation.** A maker of either designation accepts a Sia
   taker fee only if all of the following hold, in the taker coin's
   native units:
   - the fee transaction is found by its id either confirmed at a height
     not below the taker-coin start block of the swap, or else in the
     transaction pool while the current height is not below that block;
     no confirmation beyond visibility is required;
   - every input is spent from the taker's own address, the address of
     the taker's negotiated ed25519 key (R-S9);
   - the transaction has one or two outputs;
   - the first output pays the fee address of item 2 exactly;
   - the first output's value equals the expected fee amount in hastings
     **exactly** -- no tolerance in either direction, unlike the
     one-sided tolerance of chapter 08 R15B for UTXO coins;
   - the arbitrary-data channel carries the swap UUID (R-S1).
   Any mismatch is a validation error. The generic maker machine retries
   the validation the bounded number of times, with the fixed delay, of
   [Chapter 51](51-legacy-v1-swap-state-machine.md) R15 -- a
   deterministic mismatch such as a wrong amount or a wrong destination
   is retried just like a not-yet-visible transaction -- and then emits
   `TakerFeeValidateFailed` and finishes the swap (chapter 51 R13). It
   is a hard failure of that swap: no re-negotiation, no second rate, no
   request for another fee. The taker learns of it only indirectly, as
   the absence of a maker payment: it exhausts its maker-payment budget,
   emits `MakerPaymentValidateFailed` and finishes (chapter 51 R28),
   having paid its fee.

4. **Control: netid 8762 at `v2.6.0-beta`.** Items 2 and 3 are the same
   at both designations; the Sia module's fee construction and fee
   validation did not change between them. The only difference is the
   global schedule of item 1: 1/777 and 9/7770 by `"KMD"` at
   `v2.6.0-beta` against 2/100 and 1/100 by `"GLEEC"` at `v3.0.0-beta`.

5. **Consequence for a Reloaded taker on netid 6133.** A Reloaded taker
   whose coin is SC, paying the netid-6133 schedule rate of chapter 06
   R17 (2/100, or 1/100 with GLEEC on the other side of the pair) to the
   shared ed25519 destination, with the UUID embedded and every input
   from its own address, is **accepted** by a `v3.0.0-beta` maker,
   provided the hasting value it sends equals, to the hasting, the value
   the maker computes from the same rational rate and the same
   decimal-to-hasting conversion -- the one point a lab row has to prove
   (T-S1). A taker that paid the netid-8762 rate on netid 6133 would be
   **rejected** after the retries of item 3; on its side the rejection
   looks like a maker that never pays, ending in
   `MakerPaymentValidateFailed` after the maker-payment budget, and the
   fee is spent.

**T-S1 (lab proving row: Reloaded taker against a reference maker on
netid 6133; Spec Reader round 0.4.0-14, passed the KDF Dirty Gate on 2026-11-10).** On netid
6133 a reference `v3.0.0-beta` maker posts an order that **buys** SC (SC
is the order's rel coin, so the taker's coin -- and the fee coin -- is
SC); a Reloaded taker takes it. MUST pass: the maker records
`TakerFeeValidated` and sends its payment, and the swap completes on both
sides. MUST record, for every run: the taker's fee transaction id, the
first output's value in hastings, the rate case (base or discounted) and,
on a failure, the maker's reported expected value, so that a hasting-level
rounding difference is distinguishable from a destination or UUID
failure. MUST repeat with GLEEC on the other side of the pair, which
exercises the discounted rate. Companion row (optional): the same pair
with a Reloaded maker and a reference taker, which exercises Reloaded's
own exact-value check of item 3 against the reference's arithmetic.

> **Code-quality finding (informative; this repository's own code, not the
> corpus).** The netid-6133 network-configuration entry carries a comment
> presenting the ed25519 fee key as a value an operator may change to get a
> distinct destination on netid 6133. Item 2 shows that doing so breaks
> inter-operation with every reference maker on that netid, which refuses a
> fee paid elsewhere. Proposed fix: reword the comment to state that the
> value is a dictated inter-operability constant shared with netid 8762 and
> is not an operator setting. No code change is implied.

> **Lab status (2026-11-10, clean side, informative).** T-S1's base-rate
> run passed on netid 6133: a `v3.0.0-beta` maker buying SC with RIN
> recorded `TakerFeeValidated` and the swap completed on both sides; the
> fee transaction's first output was exactly 2 % of the taker volume in
> hastings, to the fee address of item 2 (release-tests page, "Siacoin
> taker fee validated by a reference maker on netid 6133"). The
> discounted-rate repeat with GLEEC on the other side of the pair has not
> been run (no GLEEC in the lab); T-S1's optional companion row (a KDF
> Reloaded maker against a reference taker) has not been run. The source
> comment the code-quality finding refers to (`netid_6133.rs`) was reworded
> in the change that added this note.
>
> *Later the same day:* the discounted rate was proven on netid 8762
> instead, with KMD on the other side of the pair (the maintainer's
> decision of 2026-11-10): a GLEEC KDF development build of the netid-8762
> lineage as the maker, behind the same kind of pool-reply proxy, recorded
> `TakerFeeValidated` on a fee of exactly 9/7770 of a 1 SC taker volume in
> hastings and the swap completed on both sides; two attempts without the
> proxy failed at the pool reply before the amount was checked (R-N4
> class). One case of each rate is therefore lab-proven, the base rate on
> netid 6133 and the discounted rate on netid 8762; the netid-6133
> discounted case (GLEEC in the pair) and the netid-8762 base case did not
> run. The exact-value check of item 3 was reached and passed on both
> netids.

> **Status (2026-11-23, as built).** The chain reads of a Sia swap follow
> ch.51 §51.6G R100. A Sia coin reads one walletd node, so it has no second
> node: the maintainer decided on 2026-11-22 that Sia takes only the route of a
> trusted node in this version. The coin trusts its node when
> `swap_evidence_node` names its `server_url`. Without the field it has fewer
> than two nodes: a new order or swap with SC is refused (R100 item 4), and a
> running SC swap waits at its next chain read and logs the fix (R100 item 9).
> The reads that follow R100 are the confirmation count of a payment, whether
> the node's own payment was already sent, the search for the spend of a
> payment, the wait for that spend, and the chain time of the refund gate. When
> the node does not answer, the read is undetermined and the step waits; it
> never refunds and never takes "not spent" as proven. A claim proves itself
> and is taken on the node's one answer also without the field: it spends the
> payment's HTLC output, satisfies the spend policy that the output's address
> commits to, and reveals a preimage whose SHA-256 equals the hash in that
> policy. A refund, and a spend without such a preimage, do not prove
> themselves. The watcher's spend search is not yet covered.

> **Binding scope (R36).** This section binds swap *behaviour*
> and references the public trait surface only. No per-method
> table keyed to private helpers, no method bodies, and no
> diagnostic strings are part of this contract.

## 20.8 Walletd HTTP Surface (dictated API)

All chain interaction goes through the external Sia library's
walletd HTTP client. The endpoint paths below are the **public
walletd HTTP API** (dictated interop, R29/R33); the module
consumes them, and the base URL plus auth come entirely from the
activation request -- no URL is embedded in the module:

| Endpoint | Module use |
| --- | --- |
| `GET /api/consensus/tip` | Current chain height and state |
| `GET /api/consensus/tipstate` | Recent block timestamps; the median is the refund-eligibility cutoff (R-H4) |
| `GET /api/addresses/:addr/events` | Address event/transaction history |
| `GET /api/addresses/:addr/outputs/siacoin` | UTXO set for funding |
| `GET /api/outputs/siacoin/:output_id/spent` | Locate a spending transaction |
| `GET /api/txpool/transactions` | Mempool inspection |
| `POST /api/txpool/broadcast` | Broadcast a signed transaction |

**R-N4 (reading the transaction pool; Reloaded; clean-room original;
decision 2026-11-07; no switch).** The transaction-pool reply
(`GET /api/txpool/transactions`) shall be read one transaction at a time, in both
its lists: a transaction that the Sia library cannot read is left out of the list,
and the rest of the reply is used. A lookup of a transaction in the pool (the
fee validation of a swap, the raw-transaction lookup, the wait for a spend) then
does not fail because of someone else's unreadable transaction in the same
pool. A left-out transaction is visible only in the debug log of the Sia library,
with its position in the list and the kind of its error, never its content;
the node's own log does not name it. A reply whose list is not a list at all is
still an error. This is a behavior of the pinned Sia library, not of the coin layer.

**R-N1 (host-only naming of the walletd server; Reloaded; clean-room
original; maintainer decision 2026-10-26; no switch).** Every log line, error
text and status message the Sia coin layer emits that names the walletd
server shall name it in the host-only form of
[Chapter 35](35-evm-v2-activation-rpcs.md) R35.1.14: scheme, host and, when
present, port of `client_conf.server_url` (ch. 46 R46.1.2). This covers the
activation failure of the construction-time probe, the errors of every
endpoint call of the table above, the history path's errors (ch. 53 §53.4),
and any text of the external Sia library or of its HTTP client that such a
text embeds. A full URL arriving from a lower layer is replaced by its
host-only form before the text is logged or returned.

**R-N2 (credentials in renderings; Reloaded; clean-room original;
maintainer decision 2026-10-26; no switch).** Chapter 35 R35.1.17 applies to
the Sia coin layer. No rendering of the activation request, of the client
configuration, of the client, or of a value that holds any of them shall print
the walletd password, the `Authorization` header value built from it, or the
value of any header the browser build's `client_conf.headers` supplies. The
server URL appears in host-only form only. The scope limit of R35.1.17 for the
RPC wire dump applies.

**R-N3 (walletd response bodies; Reloaded; clean-room original; maintainer
decision 2026-10-29; no switch).** When walletd answers a request with a
non-success HTTP status, the error text and any log line about it shall not
quote the response body as such. They carry the HTTP status, the size of the
body in bytes and walletd's error message, and nothing else of the body.
walletd answers an error with its message as plain text, so the message is
the body's text with surrounding white space trimmed, but only when that text
is a single line of at most 256 characters. Any other body, for example an
HTML page from a proxy or a multi-line text, is represented by its size only.
The same holds for a success answer whose body cannot be parsed: its text is
never quoted. The message is subject to R-N1 like any other text.

These rules bind the texts and renderings Reloaded emits, including those that
come from the external Sia library's own error and configuration types once
Reloaded renders them. None has an opt-back switch, for the reason
R35.1.14 gives: the walletd server is the operator's own and no peer observes
it, so by the second arm of the default-side rule (`docs/COMPAT_SWITCHES.md`)
the Reloaded form is the default. All three are recorded in
`docs/GLEEC_COMPATIBILITY.md` with "none -- no switch exists".

> **Status (2026-10-28).** Implemented at Reloaded's boundary (D10). In the
> bound revision of the external Sia library, the client configuration's
> debug form prints the password and the request errors carry the full
> request URL. Reloaded therefore gives the types that hold the configuration
> their own debug form and rewrites the library's error texts before it logs
> or returns them. A change in the library would make that rewriting
> unnecessary.

**T-N1.** Activate SC against a closed port with a `server_url` that carries a
path and a query string and with a `password` set. The activation error and
every captured log line contain the URL's host-only form and none of the path,
the query or the password. The debug forms of the parsed activation request
and of the coin's client configuration contain neither the password nor its
encoded header value (R-N1, R-N2).

**T-N2.** With a walletd stub that answers the probe and then fails a balance
read with a transport error, the `Transport` error text of ch. 46 R46.5.4
names the server in host-only form only. The same holds for the `RpcError`
text and the error sync state of the history path when walletd fails during a
pass (R-N1; ch. 53 R53.4.8).

**T-N3 (added 2026-10-29).** With a walletd stub, and a request that carries a
known marker:
- the stub answers HTTP 400 with the single line `insufficient balance` and a
  trailing newline: the error text contains the status, that line and the
  body's size;
- the stub answers HTTP 502 with a multi-line HTML page that carries a marker:
  the error text contains the status and the body's size, and no marker;
- the stub answers HTTP 400 with a single line longer than 256 characters
  that carries a marker: the error text contains no marker;
- the stub answers HTTP 200 with a body that is not JSON and carries a
  marker: the error text contains no marker.

No captured log line contains a marker in any case (R-N3).

## 20.9 Withdraw (Value Transfer) Behaviour

The module provides a withdraw path producing a signed,
broadcastable Sia transaction for a plain value transfer. The
behavioural contract:

**R-W1.** Resolve the source address from the active keypair and
the destination address by parsing the request string as a Sia
address.

> **Reloaded-original note (2027-01-02; not corpus-sourced; Reloaded
> status: as built).** The reference ignores `from` for Siacoin; the
> maintainer decision of 2026-11-04 keeps Reloaded's Siacoin HD account and
> address methods and makes `withdraw` honor `from`, so that every balance
> they show can be spent (plan `hd-key-unification`, item H6; chapter 05
> §5.9B R35, row "`withdraw`: Sia"). R-W1 to R-W4 above read as follows.
>
> 1. *Under a global-HD login*, `withdraw` and `task::withdraw::init` resolve
>    `from` against the coin's Siacoin HD wallet, before any request to
>    walletd. Both selector forms of the shared withdraw request are served:
>    the address id (`account_id`, `chain`, `address_id`) and the derivation
>    path. A derivation path must be a standard five-level address path of
>    the form the wallet reports for its addresses,
>    `m/44'/1991'/{account}'/0'/{index}'`: purpose `44'`, coin type `1991'`
>    (§20.4.1) and every level hardened, because SLIP-10 ed25519 has no
>    other kind. Any other path, coin type, length or hardening, and a chain
>    value other than `0` or `1`, answers `UnexpectedFromAddress`.
> 2. *What must hold.* The account must exist in the wallet, else
>    `UnknownAccount` with `account_id`. Siacoin has only the external
>    chain: a selector on the internal chain answers
>    `UnexpectedFromAddress`. The address must be already known, its index
>    below the external chain's known-address count, else
>    `UnexpectedFromAddress`. The refusals are checked in that order, use
>    the variants and the HTTP 400 of the UTXO and EVM routes (chapter 49
>    R49.27b item 3, R49.34 item 3), come before any request to walletd, and
>    record nothing: a withdraw never adds an address to the wallet (chapter
>    05 R35a item 4). On `task::withdraw::init` the refusal is the error of
>    the task's status, as for a UTXO coin.
> 3. *The selected address is the sender.* Its unspent outputs are listed,
>    the change output returns to it, the key derived at its path signs,
>    and `from` of the result is that address. `max: true` spends that
>    address's whole balance. The fee rules of R-W3 and the result of R-W4
>    are unchanged.
> 4. *`from` absent* keeps the behavior of before: the activated address
>    (account 0, external chain, index 0), signed with the activation
>    keypair. The wallet need not hold an account for it (activation does
>    not create one), and the transaction built for such a request is the
>    one built before this note (T-W11).
> 5. *A single key* (an iguana login, or `IguanaPrivKey` under an HD login)
>    has one address and nothing to choose: `from` is ignored, as at the
>    reference, and never refused (T-W13). This differs from the UTXO
>    family, whose single-key withdraw refuses a `from` (chapter 49
>    R49.27b item 1); that refusal is the reference's, and it has no Siacoin
>    counterpart to match.
> 6. *What does not change.* Swaps keep the activation key; Siacoin history
>    (chapter 53 D53.5) and balance events are not touched by this note.
>
> Tests T-W8 to T-W13 (§20.9.5). The change is a documented divergence from
> the reference, listed in `docs/GLEEC_COMPATIBILITY.md`: a request written
> for the reference, without `from`, is answered as there; a `from` that
> names an address the wallet does not know is refused here where the
> reference ignores it. Code: `mm2src/coins/siacoin/sia_withdraw.rs`
> (`sia_from_selector`, `select_hd_sender`), `sia_hd_wallet.rs`
> (`derive_address_keypair`).

**R-W2.** Fetch the source address's UTXO set from walletd and
assemble a V2 transaction with one output of the requested amount
and a change output back to the source address.

**R-W3.** Set the miner fee from a size-aware estimate: a probe
transaction's real serialized weight times walletd's current
hastings-per-byte rate, recomputed as each candidate input is
added (§20.10 D6, closed). The request's `fee` field is optional.
Absent, the fee is that estimate. Present, it shall be the
`UtxoPerKbyte` shape the shared withdraw request already defines,
`{"type":"UtxoPerKbyte","amount":"<n>"}`, with `amount` in SC **per
kilobyte** (1000 bytes) -- the value and unit the Komodo wallet's
custom-fee box already sends for SC. It replaces walletd's
hastings-per-byte rate and is applied to the same probe weight,
recomputed as each candidate input is added, so
`fee = ceil(hastings_per_kilobyte × weight / 1000)`. Any positive
`amount` that is a whole number of hastings per kilobyte is
accepted; there is **no floor** at walletd's estimate, and a fee one tenth of
that estimate was accepted by walletd and mined within about ten minutes
on an uncongested transaction pool (checked live 2026-10-26; a full pool is
untested). A zero, negative, fractional-hasting or
unrepresentable `amount`, or a rate × weight that overflows, is
rejected with the invalid-fee-policy error; so is any other `fee`
type (for example `UtxoFixed` or `EthGas`), the error naming the
accepted type. An invalid `fee` is rejected before any request to
walletd for its rate, and a valid one does not need that rate. The
response shape is unchanged; `fee_details.total_amount` is the
authoritative fee (R-W4), and `fee_details.policy` reports the
per-byte rate, rounded up when the override is not a multiple of
1000 hastings. *Reloaded-original:* the deployed reference uses a
fixed fee for SC and ignores the request's `fee` field; accepting it
is additive, and rejecting the other types ends a silent no-op the
reference has (`docs/GLEEC_COMPATIBILITY.md`).

**R-W4.** Sign the transaction with the active keypair and return
the serialised transaction together with fee/amount details
denominated in SC (converted from hastings per R-U1). The
withdraw (and tx-history) response's `fee_details` object MUST
carry the fee amount under the field name `total_amount`, not
`amount`. This is a bound wire-shape fact, not a discretionary
Rust field-naming choice: every other coin family's single-value
fee-details shape in this workspace's withdraw/tx-history response
contract names its comparable field `amount` (the convention this
project's own 2019-baseline UTXO fee-details shape established,
and that every later single-value fee-details shape except Sia's
has followed), but Sia's fee-details shape has been checked
against the reference corpus at both the stable-legacy and current
v3 reference points (AGENTS.md §3) and is confirmed, consistently
at both points, to name this field `total_amount`. Preserving that
name is required by this project's RPC-response wire-compatibility
policy; it is not an accidental repo-internal naming inconsistency
to be corrected by renaming to `amount`.

> **Binding scope (R36).** The `fee_details.total_amount` field
> name bound above is dictated wire-shape (a public JSON-RPC
> response contract field), sourced as Interop/wire-compatibility
> reuse, not private expression. The Rust struct name that carries
> it, its derive list, and its module location remain discretionary
> (§20.0, §20.3).

**R-W5.** This withdraw path is the coin-generic `WithdrawOps`
implementation the framework's shared withdraw RPC surface drives.
It is therefore reachable both through the direct `withdraw` method
and through the generic `task::withdraw::{init,status,user_action,
cancel}` family, on the same terms as every other coin family that
does not define coin-specific task-withdraw behaviour of its own;
the request/response wire contract for both paths is bound by
[Chapter 49](49-withdrawal-task-path.md), not by this chapter. This
chapter binds only the Sia-specific fee/signing behaviour of
R-W1--R-W4, the Sia-specific transaction-carrier and
record-identity fields of R-W6--R-W11, and the SC-specific part of
the legacy broadcast method's request contract (R-W8).

### 20.9.1 Transaction carrier in the withdraw response (dictated interop)

**R-W6 (`tx_hex` -- mandatory, authoritative).** The completed
transaction-details object a Sia withdrawal returns MUST carry
`tx_hex`, non-empty, on exactly the mandatory terms
[Chapter 49](49-withdrawal-task-path.md) R49.25 states for every
coin family. Sia is the case where a coin's *native* serialisation
of a signed transaction is **JSON text** rather than a binary
encoding, so for this coin `tx_hex` is the lowercase hex encoding
of the **UTF-8 bytes of that Sia-native transaction JSON** -- hex
of JSON text, not hex of a binary wire form. Hex-decoding `tx_hex`
MUST yield exactly the byte sequence the bound Sia library
(§20.2) produces when it serialises the signed V2 transaction, so
that the decoded bytes parse directly as that library's V2
transaction type. A withdrawal that cannot produce that
serialisation MUST fail with a structured withdrawal error;
returning an empty, default, or otherwise placeholder `tx_hex`
while reporting success is a defect, because R49.25 makes the
field mandatory for a completed withdrawal and every downstream
broadcast path reads it.

**R-W7 (`tx_json` -- additional carrier).** In addition to R-W6,
the Sia transaction-details object MUST carry a field named
exactly `tx_json`, placed at the **top level** of that object (a
sibling of `tx_hex`, `tx_hash`, `from`, `to`, `fee_details`, ...,
not nested inside any of them). Its value is the Sia-native
signed-transaction **JSON object itself** -- the identical
serialisation R-W6 hex-encodes, emitted unencoded. For one
completed withdrawal, hex-decoding `tx_hex` and parsing the result
as JSON MUST produce the same JSON value as `tx_json`: the two
fields are two encodings of one transaction and never two
different transactions. `tx_json` is coin-specific. It is absent
from the transaction-details object of a coin family that has no
native JSON transaction form, and a consumer MUST read its absence
as "this coin has no JSON carrier", never as an error.

> **Deliberate superset (informative).** The two external contracts
> this project tracks for SC disagree about the carrier. The
> platform's published public API reference documents `tx_hex` as
> the sole transaction carrier for a withdrawal and defines no
> `tx_json` field for any coin. The deployed interoperability
> reference for SC does the opposite: for this one coin it carries
> the signed transaction only as a top-level `tx_json` object and
> emits no `tx_hex` at all. This project resolves the disagreement
> by emitting **both** -- `tx_hex` stays authoritative and
> mandatory (R-W6), `tx_json` is added alongside it (R-W7) -- which
> is a strict superset of both shapes, so an integration written
> against either one keeps working unchanged. The addition is
> purely additive: it removes no field and changes no existing
> field's name, type, or meaning. A client that has only ever read
> `tx_hex` is unaffected; a client written against the SC-only
> shape finds `tx_json` where it expects it.

**R-W8 (broadcast contract -- `send_raw_transaction`).** The legacy
`send_raw_transaction` JSON-RPC method MUST accept a Sia
transaction in **either** carrier, so that a caller can feed back
whichever half of the R-W6/R-W7 pair it kept:

| Request field | JSON type | Interpretation for SC |
| --- | --- | --- |
| `tx_hex` | string | hex; the decoded bytes are the Sia-native transaction JSON text |
| `tx_json` | object | the Sia-native signed-transaction JSON object, taken as-is |

The contract is:

- **Precedence.** When both fields are present, `tx_hex` wins and
  `tx_json` is ignored. One deterministic precedence rule applies
  to every coin, so a caller that echoes back a whole
  transaction-details object -- which for SC carries both -- always
  broadcasts the same transaction regardless of which coin it
  holds.
- **Neither present.** The call MUST fail with a request-validation
  error that names both accepted fields, and MUST NOT broadcast.
- **Selected carrier unparseable.** When the selected carrier is
  present but cannot be decoded -- `tx_hex` is not valid hex, or
  `tx_json` is not a JSON object, or the resulting bytes do not
  parse as a signed Sia V2 transaction -- the call MUST fail with a
  structured error and MUST NOT silently fall through to the other
  carrier. A malformed `tx_hex` is an error, not a reason to try
  `tx_json`. Nothing is broadcast on any failure path.
- **Success.** On success the response carries the broadcast
  transaction's id under `tx_hash`, unchanged from the shape every
  other coin family returns from this method.

No chapter of this document set presently binds
`send_raw_transaction`'s request or response shape; the method is
recorded only as a supported legacy method in the document set's
RPC-method census
([`rpc-method-census.md`](rpc-method-census.md)), and
[Chapter 47](47-metamask-integration.md) refers to it for the EVM
MetaMask follow-up case only. R-W8 is therefore the binding
statement of the SC-specific part of that method's request
contract; the coin-generic part of the method is unchanged by this
chapter.

### 20.9.2 Record-identity fields in the withdraw response

**R-W9 (`transaction_type`).** A completed SC withdrawal's
transaction-details object MUST set `transaction_type` to the
v2-transaction wire value [Chapter 53](53-sia-transaction-history.md)
R53.5.10 reserves for Sia (`SiaV2Transaction`). It MUST NOT be
left at the shared enumeration's default standard-transfer member.
The reconciliation with ch. 53 is that the wire value denotes
*what the record is* -- a Sia v2 transaction -- and not *which
subsystem produced it*: a record the withdraw path returns and a
record the history path later projects from the same transaction's
walletd event (ch. 53 §53.5) describe one transaction and MUST
agree on this field. The deployed interoperability reference also
reports the Sia v2-transaction value on its withdraw path, so this
is compatibility restoration, not a divergence. Emitting the
default standard-transfer member for an SC withdrawal is a defect
against both ch. 53 R53.5.10 and the reference behaviour.

**R-W10 (`internal_id`).** A completed SC withdrawal's
transaction-details object MUST set `internal_id` to the **raw
bytes of the signed transaction's id** -- the same 32-byte value
whose lowercase hex form the same object reports as `tx_hash`.
This is the identity rule ch. 53 R53.5.2 already binds for a Sia
*history* record, applied to the withdraw path so that the two
paths agree: the record a caller receives from a withdrawal and
the record that later appears in that address's history for the
same transaction carry the same primary key, and a caller can join
them without re-deriving one from the other.

> **Upstream divergence (informative).** This is not
> compatibility restoration. The deployed interoperability
> reference leaves `internal_id` **empty** on its SC withdraw
> response, exactly as this project's current withdraw path does;
> only its history path populates the field. R-W10 is therefore a
> deliberate, documented improvement over the reference behaviour,
> not parity with it. It is safe as an additive change -- the
> field is mandatory in the R49.25 field set either way, and the
> reference merely returns an empty value for it, so populating it
> supplies information where a caller previously had none rather
> than changing the meaning of a value a caller could already rely
> on. A consumer that ignored `internal_id` on SC withdrawals
> because it was always empty is unaffected.

### 20.9.3 What a client can do with `tx_json` outside this project

**R-W11 (basis caveat).** The Sia-native V2-transaction JSON that
R-W6 hex-encodes and R-W7 emits does **not** include the
chain-index "basis" the walletd broadcast endpoint
(`POST /api/txpool/broadcast`, §20.8) requires alongside the
transaction: the basis is a broadcast-time parameter of the
endpoint, not a field of the Sia transaction structure, and it is
deliberately excluded from the transaction's serialised form. A
consumer that takes `tx_json` (or the decoded `tx_hex`) and
broadcasts it to walletd through its own client MUST therefore
supply a basis itself -- normally the current chain tip. This
chapter's own broadcast path (R-W8) and the bound Sia library
resolve the missing basis to the current tip, so a caller that
round-trips the transaction back through `send_raw_transaction`
never has to think about it; a caller that leaves this project's
RPC surface does. The transaction remains valid for broadcast only
while the inputs it spends remain unspent, so a `tx_json` held for
later is subject to the same staleness as any other pre-signed
transaction.

### 20.9.4 The same carrier pair on `get_raw_transaction`

This subsection sits with the other carrier rules rather than
with §20.10 D8's raw-transaction-fetch entry, because what it
binds is the carrier convention itself and a reader checking how
Sia carries a transaction should find every rule in one place.

**R-W12 (`get_raw_transaction`).** A successful
`get_raw_transaction` response for SC MUST carry the fetched
transaction in both carriers, on exactly the terms R-W6 and R-W7
bind for the withdraw path: `tx_hex` holds the lowercase hex of
the UTF-8 bytes of Sia's native transaction JSON, and a top-level
`tx_json` field holds that same JSON unencoded. Hex-decoding
`tx_hex` and parsing the result MUST yield the same JSON value as
`tx_json`. As in R-W7, `tx_json` is coin-specific: it is absent
from the response of a coin family with no native JSON
transaction form, and a consumer MUST read its absence as "this
coin has no JSON carrier", never as an error.

A failure to serialise the fetched transaction MUST be reported
as a structured error. Returning a success response carrying an
empty or otherwise placeholder `tx_hex` is a defect for the same
reason R-W6 gives for the withdraw path: every consumer of this
method reads that field, and an empty one is not a transaction.

> **Upstream divergence (informative).** The deployed
> interoperability reference returns only `tx_hex` from this
> method for SC, hex-encoding the same native JSON. Adding
> `tx_json` alongside it is additive on the same reasoning R-W7
> records for the withdraw path -- no field is removed and no
> existing field changes name, type or meaning -- and it removes
> an inconsistency this project would otherwise carry, where one
> method offers the JSON carrier and another does not for the
> same coin and the same transaction.

### 20.9.5 Verification

**T-W6.** Withdraw SC with `fee` absent and with
`{"type":"UtxoPerKbyte","amount":"<n>"}`. Absent: the fee is
walletd's rate × the transaction weight, as before. Present: the
fee is `ceil(n in hastings × weight / 1000)`, recomputed per input
(a rate high enough to need one more input selects it), the same in
`max` mode with the no-change weight, and `NotSufficientBalance`
reports a `required` that includes it. A rate below walletd's
estimate is accepted. The same request through `task::withdraw::init`
behaves identically (R-W3, R-W5).

**T-W7.** Withdraw SC with a zero, negative or fractional-hasting
`amount`, and with each other fee type: every call fails with the
invalid-fee-policy error (naming `UtxoPerKbyte` for a wrong type)
and walletd is not asked for its fee rate (R-W3).

**T-W8.** *(Reloaded-original; R-W1, note of 2027-01-02.)* Under a
software global-HD login with account 0 holding three known external
addresses, withdraw SC with `from` naming address 1 of account 0 in the
address-id form, on `withdraw` and on `task::withdraw::init`. The inputs are
outputs of address 1 only (address 0 holds a larger balance and is not
listed), the change output goes to address 1, every input is satisfied by
the public key of address 1 with a signature that verifies over the
transaction's signing hash (and not by the activation key), and `from` of the
result is address 1.

**T-W9.** *(Reloaded-original.)* The same withdrawal with `from` in the
derivation-path form `m/44'/1991'/0'/0'/1'` is the same transaction, byte for
byte, on both routes.

**T-W10.** *(Reloaded-original.)* `max: true` with `from` naming address 1
spends exactly the outputs of address 1, leaves no change output, and pays
the whole balance less the fee.

**T-W11.** *(Reloaded-original.)* With `from` absent the activated address
(account 0, external chain, index 0) is the sender and its activation key
signs, on both routes, and the transaction equals the recorded transaction
the code before the note built on the same fixture (same outputs, rate and
keys). A wallet that holds no account still serves the request.

**T-W12.** *(Reloaded-original.)* Each of these answers the named error on
both routes, with HTTP 400 on the direct method, and walletd sees no request
at all: an account the wallet does not hold (`UnknownAccount` with
`account_id`), in both forms; an index equal to the known count, and one far
above it (`UnexpectedFromAddress`); the internal chain in both forms; and a
path of another coin type, of four or six levels, with a level that is not
hardened, of another purpose, with a chain value of 2, and text that is no
path (`UnexpectedFromAddress`).

**T-W13.** *(Reloaded-original.)* Under a single-key derivation a request
with any `from` (an address id, a path, a selector that would be refused
under HD, text that is no path) is accepted and builds the same transaction
as the request without it, on both routes.

**T-W1.** Complete an SC withdrawal and inspect the returned
transaction-details object. It carries a non-empty `tx_hex` and a
top-level `tx_json` object. Hex-decode `tx_hex`, parse the result
as JSON, and compare with `tx_json`: the two are the same JSON
value (R-W6, R-W7).

**T-W2.** Take the same completed withdrawal and broadcast it
three ways through `send_raw_transaction`: with `tx_hex` alone,
with `tx_json` alone, and with both present. All three select the
same transaction and report the same `tx_hash`. Repeat with a
`tx_hex` that is not valid hex while a well-formed `tx_json` is
also present: the call fails and does not fall through to
`tx_json` (R-W8).

**T-W3.** Call `send_raw_transaction` for SC with neither `tx_hex`
nor `tx_json` present: the call fails with a request-validation
error and broadcasts nothing (R-W8).

**T-W4.** Compare a completed SC withdrawal's transaction-details
object with the history record that the history path later
produces for the same transaction (ch. 53 §53.5). Both report the
same `transaction_type` v2-transaction wire value, the same
`tx_hash`, and the same `internal_id` bytes (R-W9, R-W10; ch. 53
R53.5.2, R53.5.10).

**T-W5.** Fetch the same transaction through `get_raw_transaction`
and inspect the response. It carries a non-empty `tx_hex` and a
top-level `tx_json`; hex-decoding `tx_hex` and parsing the result
yields the same JSON value as `tx_json`, and that value equals the
`tx_json` the withdraw response reported for the same transaction
(R-W12).

> **Code-quality finding (informative) -- resolved.** The failure
> branch of serialising the signed transaction into `tx_hex` used
> to substitute an empty default instead of propagating an error,
> so a serialisation failure would have returned a *successful*
> withdrawal response carrying an empty `tx_hex` -- contradicting
> R-W6 and ch. 49 R49.25, and substituting a placeholder value in
> a funds-moving path. Both the withdraw path and the
> `get_raw_transaction` path (R-W12) now propagate a structured
> error instead, and the same serialisation feeds `tx_json` in
> each, so one fix covers both fields in both methods.
>
> One instance of the pattern deliberately remains, recorded as
> §20.10 D9: the coin-generic transaction trait's own
> hex-serialisation method returns a byte vector with no error
> channel, so its Sia implementation still substitutes an empty
> vector on failure. Closing it requires changing a trait shared
> by every coin family, which is out of proportion to a
> serialisation that cannot fail for this type in practice.

## 20.10 Deferred Work

The following are explicit gaps, documented as deferred work
rather than defects. None is a correctness claim.

- **D1 -- Multi-account HD.** *Closed.* `HDWalletOps`/`HDAccountOps`
  are implemented for Sia (`sia_hd_wallet.rs`), with gap-limit
  honouring and address discovery, mirroring the existing UTXO/ETH
  trait-conformance shape. Architecturally, SLIP-10 ed25519 (unlike
  BIP32 secp256k1) has no extended-*public*-key derivation, so
  `SiaHDAccount` carries the account-level *private* signing key
  rather than an xpub -- a discretionary consequence of the
  already-dictated derivation scheme (§20.4.1), not a deviation from
  it. A dedicated test proves multi-account (account=0, External,
  address=0) derives the exact same address the single-address path
  (§20.4.1) already uses for the same seed, so the two mechanisms
  cannot silently disagree. `SiaCoinBuilder`/activation,
  `CoinWithDerivationMethod`, and the HD RPC surface
  (`HDWalletRpcOps`/`AccountBalanceRpcOps`/`InitCreateHDAccountRpcOps`)
  now consume this module: `SiaCoinGeneric` carries a
  `derivation_method` field, and activation (`sia_activation.rs`)
  currently reports `wallet_balance` via the same generic
  `EnableCoinBalanceOps` shape UTXO/ETH use, branching automatically
  on Iguana vs. HD-wallet mode. That HD branch is the deliberate
  divergence of ch.46 R46.2.4 (maintainer decision 2026-10-11): under
  HD the activation result is the HD report by default, and the
  compatibility switch `sia_activation_single_address_balance` restores
  the single-address `"Iguana"` form the reference reports in both
  modes *(corrected 2026-11-04)*. Per ch.46 R46.1.3,
  activation itself never grows the wallet past account 0; multi-
  account growth happens entirely through the post-activation HD RPC
  surface. `InitCreateHDAccountRpcOps` could not delegate to the
  shared cross-coin helper verbatim (it always forwards a hardware-
  wallet xpub extractor, which Sia's ed25519 derivation has no
  software-*or*-hardware public-key-only path for) -- a Sia-specific
  software-only account-creation path was written instead. While
  wiring this, a **pre-existing, coin-agnostic bug** was found (not
  fixed, not Sia-specific): `coins::rpc_command::init_create_account.rs`
  constructs its xpub extractor eagerly rather than lazily, so
  `task::create_new_account` fails for *any* software-keyed coin
  (UTXO/QTUM/ETH included) without a connected hardware wallet --
  Sia inherits this identically once wired. The existing
  single-address activation path is observably unaffected either
  way. *(Open until 2026-11-07. Plan `hd-key-unification` item H5.4 fixed
  it: the task builds the hardware-wallet extractor only under a hardware
  login, so it serves Sia under a software login, as a documented Reloaded
  extension (decision CC; chapter 05 R35c and its as-built note).)*
  Code: `mm2src/coins/siacoin/sia_hd_wallet.rs`,
  `siacoin_helpers.rs`, `mod.rs`,
  `mm2src/coins_activation/src/sia_activation.rs`.

  *Pointer (2026-11-22, Spec Reader round 0.5.0-26; passed the KDF Dirty
  Gate with chapter 49 §49.2.3).* What the reference releases do for a Sia
  coin under an HD login is recorded in
  [Chapter 49](49-withdrawal-task-path.md) R49.43: a single address, the
  single-address activation result, no account method
  (`get_new_address` and its task form, `account_balance` and its task
  form, the address scan, account creation), and no `scan_policy` in the
  activation request. The HD surface this item describes is therefore a
  Reloaded extension without a reference shape to match. This note binds
  nothing of its own and changes no sentence of D1.

- **D2 -- History persistence.** *Closed by*
  [Chapter 53](53-sia-transaction-history.md), which binds Sia
  transaction history as a projection of walletd's per-address
  event log into the coin-generic runtime history store and gives
  the history-sync loop its contract. Sia still creates no
  per-coin SQL history tables and is still not classified through
  the shared history-coin-type contract; that residue is chapter
  53's D53.1.
- **D3 -- Swap-spend search.** *Closed.* The event-walk now walks
  the HTLC address's walletd event log (reusing
  `siacoin_history.rs`'s `fetch_all_events` paging), finds the event
  that consumes the payment's HTLC output, and classifies it
  spent-via-secret vs. refunded-via-timelock by reusing R-S6's
  secret-comparison logic. `search_for_swap_tx_spend_my`/`_other`
  return `Ok(Some(FoundSwapTxSpend::Spent(_)|Refunded(_)))` or
  `Ok(None)` (genuinely unspent) instead of the unconditional error
  this D3 entry previously described. `recover_funds` (chapter 51
  R33) can now correctly determine "already spent" instead of
  refusing outright. Code: `mm2src/coins/siacoin/siacoin_swap_ops.rs`.
  *Lab status (2026-11-10, informative):* the recovery method was
  called on a refunded swap, on a swap refunded at a restart and on two
  finished swaps; every call was refused from the swap record (the
  record already held the final event) and broadcast nothing, so the
  event-walk outcomes of R-S8 were not reached through recovery. The
  "unspent" outcome was exercised live only by the taker refund's chain
  look (chapter 51 R31a) of 2026-11-04; "spent" and "refunded" have unit
  tests only. A taker-side row that resumes a swap after the maker's
  spend is scheduled to exercise "spent". *Later the same day:* that row
  passed: a taker stopped after its payment and resumed after its lock
  entered the refund chain, and the chain look of chapter 51 R31a found
  the maker's spend by the event walk, read the secret (R-S6) and spent
  the maker payment; no refund was made (release-tests page, "Siacoin
  resumed taker"). "Spent" is therefore exercised live through the swap
  machine; "refunded" by the event walk still has unit tests only.

- **D4 -- Message signing.** *Closed.* `sign_message`/`verify_message`
  are wired to Sia's ed25519 keypair, using the bound Sia client
  library's only signing primitive (no dictated message-prefix
  convention exists to follow). `verify_message`'s third parameter is
  a Sia public key, not a wallet address -- a plain ed25519 signature
  cannot be verified against an address (a one-way hash, not
  invertible to a pubkey); this crate's other ed25519 coin
  ([Chapter 40](40-solana-coin.md)) resolves the identical constraint
  the same way. Code:
  `mm2src/coins/siacoin/siacoin_market_ops.rs`.

- **D5 -- V2 swap protocol.** Neither V2 swap-operations trait is
  implemented for Sia; swaps involving Sia run only over the V1
  protocol ([Chapter 13](13-swap-version-negotiation.md)). Binding
  design drafted in [Chapter 54](54-sia-swap-v2-path.md) (status:
  DRAFT, not yet approved for implementation). *Provenance
  (lab-verified 2026-11-04):* V1 swaps with Sia on one side are
  supported. On the live chain, seven swaps completed (two between
  KDF Reloaded nodes, the others against nodes of the two reference
  designations, with the interop limits recorded in the changelog's
  Known limitations), and one refund of a Sia payment between two KDF
  Reloaded nodes was mined. The earlier "postponed until after the
  beta" statement is withdrawn. *Lab-verified 2026-11-10, between two
  KDF Reloaded nodes:* the maker-side refund of a Sia payment
  (automatic; broadcast once the node's median block time passed the
  lock, about an hour and a half after it; mined in the next block),
  the automatic refund of a swap resumed at start, and an SC/RIN swap
  in both directions on netid 6133 with that network's fee schedule
  (2 %) and the same fee key as netid 8762.
- **D6 -- Size-aware fee estimation.** *Closed.* The withdraw path
  now estimates the fee from a probe transaction's real serialized
  size (`V2TransactionBuilder::weight()`) times the live
  `GET /api/txpool/fee` rate, recomputed as each candidate input is
  added, rather than a flat constant. Sia's V2 wire encoding writes
  every `Currency` as a fixed-width `u128`, so weight depends only on
  input/output counts, never amounts -- a zero-valued placeholder
  transaction is exact for the amounts. *Known inaccuracy (recorded
  2026-11-04, informative):* the length measured is the transaction's
  signature-hash form, in which each input counts only as its 32-byte
  output id, not the wire form with the input's proof and signatures. On
  mainnet a withdrawal of one input and two outputs paid for 217 length units
  while the signed transaction was 1,237 bytes; the network accepted and mined
  it. The fee stays as built (see R-S11, observed rate).
  Commit `836a6278c`.

- **D7 -- Watcher eligibility.** *Closed, partial by design.* Four of
  the five non-trivial `WatcherOps` methods are implemented for real:
  `watcher_validate_taker_fee` (partial -- `WatcherValidateTakerFeeInput`
  carries neither a swap uuid nor an amount, so it can only check the
  fee tx exists and pays the right address, not that it belongs to
  *this* swap or is the right amount), `watcher_validate_taker_payment`,
  `create_taker_payment_refund_preimage` (sound because Sia's V2
  signature hash provably excludes each input's `satisfied_policy`
  bytes, so a refund can be signed ahead of time using only this
  node's key), and `watcher_search_for_swap_tx_spend`.
  `create_maker_payment_spend_preimage` is judged infeasible and
  deliberately left on the trait's own graceful default rather than
  `unimplemented!()`: the trait supplies only `secret_hash`, never the
  secret, and this method is called before the secret exists to the
  caller; completing it needs `swap_watcher.rs`'s `SpendMakerPayment`
  state to splice a revealed secret into a pre-built transaction before
  broadcast, which it does not do for any coin today (a pre-existing,
  coin-agnostic gap, not Sia-specific). Commit `73ef8b608`.

- **D8 -- Raw-transaction fetch.** *Closed.* `get_raw_transaction` now
  parses the requested txid and tries a confirmed lookup via
  `sia_rust`'s `ApiClientHelpers::get_transaction` (verified, not
  assumed, against the bound library's own source: it is exactly
  `get_event(txid)` filtered to `EventDataWrapper::V2Transaction`, the
  same txid-scoped lookup D7's `watcher_validate_taker_fee` already
  uses), falling back to `get_unconfirmed_transaction` for a
  mempool-only transaction. Commit `02341d5d4`. The response's transaction carriers are bound
  by §20.9.4 R-W12, which this method satisfies on the same terms
  the withdraw path does.


- **D9 -- Placeholder byte vector in the coin-generic transaction
  trait.** The workspace's shared transaction trait exposes a
  hex-serialisation method returning a byte vector with no error
  channel, so Sia's implementation substitutes an empty vector if
  serialisation fails. This is the one surviving instance of the
  pattern §20.9.5's resolved code-quality note describes; the
  withdraw path and `get_raw_transaction` both propagate a
  structured error instead and no longer route through it.
  Serialising this type cannot fail in practice -- it is a plain
  struct with string-keyed maps and no non-finite numbers -- so the
  residual risk is theoretical. Closing it properly means giving
  that trait method a fallible signature, which touches every coin
  family and is therefore out of scope for a Sia change. Left open
  deliberately rather than worked around locally.

- **D10 -- walletd naming and credentials need the Sia library.** *Resolved
  2026-10-28, maintainer decision: Reloaded's boundary first, the library
  later.* R-N1 and R-N2 bind Reloaded's emitted texts and renderings,
  but the configuration type and the request errors they constrain are
  defined in the external Sia library (`sia-rust`, a tolerated sidecar fork
  this project maintains). The clean way to satisfy them is a change there --
  a debug form of the client configuration that hides the password, and
  request errors that carry the server's host-only form instead of the full
  URL -- followed by a bump of the revision this workspace pins. Until that
  lands, Reloaded can meet the rules only at its own boundary: by its own debug
  form for the types that hold the configuration, and by rewriting the
  library's error texts before it logs or returns them. Which of the two is
  done first was a maintainer choice. He chose Reloaded's boundary now and the
  change in the library later; once the library carries its own redaction,
  the boundary rewriting can be retired. The library's errors also quote the
  response body of a non-success answer. Whether that is allowed was chapter
  36 D36.3; the maintainer decided on 2026-10-29 that it is not, and R-N3
  binds it, also at Reloaded's boundary.
- **D11 -- A Sia-shaped withdraw fee form.** *Deferred until a client needs
  it.* R-W3 reads `UtxoPerKbyte` as SC per kilobyte, which is what the
  Komodo wallet already sends for SC, so no new fee variant was added. A
  Sia-specific form remains possible later: a hastings-per-byte rate, which
  the size-aware estimator would multiply by the real weight and so fits the
  coin's own fee model better, or a fixed total, which is easier for a user
  to understand. Either would be a new arm of the withdraw fee object, with
  its own invalid-fee-policy texts and verification items next to T-W6 and
  T-W7.

## 20.11 Baseline Verifications

The following are verifiable from the baseline state defined in
[Chapter 02](02-baseline-state.md), commit
`c1d46c0c1592faa0860f704008b2b2381bc3840f`:

V1. The baseline tree contains **no** Siacoin coin-support
    module. A directory listing of the baseline coin crate
    (`git ls-tree`) shows no Sia module directory, and a
    tree-wide `git grep -li 'siacoin'` against the baseline
    returns no coin-support matches, confirming the feature is
    post-2022.

V2. The baseline workspace coin enum carries no Sia variant, and
    the baseline activation layer registers no `enable_sia` /
    `task::enable_sia::init` surface. The activation method
    strings of §20.4 are therefore additions, dictated by the
    standalone-coin task-activation namespace convention.

V3. The unit ratio, ed25519 scheme, address encoding, walletd
    endpoint paths, and the SHA-256 HTLC secret hash of §20.5 and
    §20.8 are properties of the public Sia protocol and the
    walletd HTTP API, not artefacts of any project lineage.

## 20.12 Provenance Footer

- *Inputs:* the project's own revision history (used for the
  epoch classification of §20.1 and the baseline verifications of
  §20.11, by component role and first-introduction epoch only --
  no code transcribed); the baseline anchor of
  [Chapter 02](02-baseline-state.md); the public Sia network
  protocol (consensus/transaction V2 formats, ed25519 signatures,
  spend-policy model, hex address + checksum encoding, the
  hastings unit and the `1 SC = 10^24 hastings` ratio); the
  public walletd HTTP API (the endpoint paths of §20.8); the
  public SLIP-44 registry (Sia coin type `1991`) and SLIP-10
  ed25519 derivation; the public Sia Rust library API the module
  binds (the key/address/transaction/spend-policy and API-client
  types); the platform's published public API reference for the
  withdrawal response's transaction carrier (§20.9.1); and
  cross-chapter contracts (Chapters 06, 08, 13, 47, 49, 51, 53).
- *Permitted-input classes used:* baseline source (epoch
  classification and absence verification only); external public
  specifications (the Sia protocol and consensus/transaction
  formats, the walletd HTTP API, SLIP-44/SLIP-10, the public Sia
  Rust library API); cross-chapter contracts (Chapters 06, 08,
  13, 47, 49, 51, 53); Interop / wire-and-API-bound reuse (R29/R31/R33) for the
  dictated fragments embedded in §20.4 (the `enable_sia` /
  `task::enable_sia::*` public method strings), §20.4.1 (the
  SLIP-44 coin type and SLIP-10 scheme), §20.5 (the ed25519
  scheme, SHA-256 secret hash, address/units encodings, and V2
  transaction wire form), §20.6 (the spend-policy HTLC shape and
  its success/refund satisfaction forms), §20.8 (the walletd
  endpoint paths), and -- added in this revision -- §20.9 (the
  `fee_details.total_amount` withdraw/tx-history response field
  name) and -- added in this revision -- §20.9.1 (the `tx_hex` /
  `tx_json` withdraw-response carrier fields, their top-level
  placement, and the `tx_hex` / `tx_json` request fields and
  precedence of the legacy broadcast method) and §20.9.2 (the Sia
  v2-transaction `transaction_type` wire value, already bound by
  chapter 53 R53.5.10) -- whose authoritative source is the bytes and
  calls any conforming Sia node, walletd instance, or library
  consumer must exchange for interoperability, not the historical
  lineage's discretionary expression.
- *Sibling-allowlist consultations:* Chapter 06 (the network-id
  configuration the fee-address resolution reads); Chapter 08
  (the fee-routing engine that owns the per-network DEX-fee
  public keys); Chapter 13 (the swap version-negotiation path and
  the V1/V2 trait boundary the Sia swap-ops sit on); Chapter 51
  (the legacy negotiation's fixed-width key field, the two
  coin-layer key operations, and the ed25519 padding convention
  that R-S9 applies, and -- added in this revision -- the
  coin-pair secret-hash-algorithm-selection contract of R71
  through R73 that R-S10 applies); Chapter 49 (the mandatory
  completed-withdrawal field set of R49.25 that §20.9.1 R-W6
  extends for this coin); Chapter 53 (the record-identity and
  transaction-type rules R53.5.2 / R53.5.10 that §20.9.2
  R-W9 / R-W10 reconcile the withdraw path with).
- *Forbidden corpus:* (addition of 2026-10-25, R-S11, cleared by the
  Dirty Gate with [Chapter 60](60-trading-floors-and-refusal-contract.md)
  on 2026-10-25, attestation in its §60.12; the Sia spend construction was
  checked by token inspection only: also consulted under the chapter-01
  two-team procedure, at `v2.6.0-beta` and `v3.0.0-beta`, only to
  establish the one-hasting floors and that every HTLC spend and refund
  deducts the shared crate's fixed miner fee; no discretionary expression
  reproduced.) Otherwise
  consulted **only** to recover the
  externally-dictated public method strings of §20.4, the
  dictated derivation/coin-type and protocol/units facts of
  §20.4.1 and §20.5, the dictated spend-policy HTLC contract of
  §20.6, the dictated walletd endpoint paths of §20.8, and --
  added in this revision -- the `fee_details.total_amount` wire
  field name of §20.9 R-W4, the withdraw-response transaction-carrier
  facts of §20.9.1 (that the reference shape for this coin carries
  the signed transaction as a top-level `tx_json` object and emits
  no `tx_hex`, that its legacy broadcast method accepts either
  `tx_hex` or `tx_json` with `tx_hex` taking precedence, and that
  neither-present is a request-validation failure) and the
  record-identity facts of §20.9.2 (that the reference withdraw
  response reports the Sia v2-transaction `transaction_type` value
  and leaves `internal_id` empty), checked at both the `v2.6.0-beta`
  stable-legacy reference and the current `dev`/v3 reference per
  AGENTS.md §3, with no disagreement between the two -- embedded
  as Interop/wire-compatibility reuse. While checking §20.9's
  withdraw-response construction for the same category of
  unvalidated wire-shape choice, the module's DEX-fee-address
  resolution (activation-time lookup keyed by network id, already
  bound at §20.4.2) was also compared against the corpus and found
  to carry no additional wire-visible field or response-shape fact
  beyond what §20.4.2 already binds; it is an internal computation,
  not a JSON-RPC-visible contract, so no further R-W-series or
  R-A-series rule was added for it. R-S10 embeds no
  further corpus fact beyond what chapter 51 already records; it
  is a cross-reference stating this module's obligation given
  chapter 51's R72. In the activation-wire-parity revision, the
  §20.4 method table and binding-scope note and the §20.10 D1
  `wallet_balance` remark were aligned with chapter 46, whose
  facts (the flat `enable_sia` alias returning a task id, legacy
  `enable` support for Sia-protocol coins, and the single-address
  activation balance form) were checked at the `v3.0.0-beta` and
  `v2.6.0-beta` release tags; chapter 46's footer records that
  consultation. No discretionary
  expression from the post-2022 module -- no struct field lists,
  internal type or enum definitions, private method names or
  bodies, transaction-builder/satisfier call chains, local
  variable names, per-method tables keyed to internal names,
  control-flow transcription, or diagnostic / panic / log string
  literals -- crosses into this chapter. All other content is
  clean-room driving-spec stated by behaviour and public/dictated
  interface. Any residual similarity of a conformant realisation
  to the historical lineage is governed by the R35 gate and the
  R36 binding-scope notes that head every code-bearing section of
  this chapter.
- *Clean-context addition (2026-10-28, forbidden corpus not consulted):* R-N1,
  R-N2 with their status note, T-N1, T-N2 and D10 are Reloaded-original. They
  rest on the maintainer decision of 2026-10-26 (host-only node naming
  everywhere, except the RPC wire dump, which keeps its own secrets switch),
  on his decision of 2026-10-28 on D10, on this repository's own code and on
  the bound revision of the external Sia
  library, read as a permitted sibling source. They take no forbidden-class
  input, so chapter 01 R38 is not engaged and no gate pass is required.
- *Clean-context addition (2026-10-29, forbidden corpus not consulted):* R-N3
  and T-N3 are Reloaded-original, written on the same terms. They rest on the
  maintainer decision AU of 2026-10-29 (chapter 36 D36.3), on walletd's public
  error format (an error answer carries its message as plain text) and on the
  bound revision of the external Sia library.
- *Clean-context correction (2026-11-04, forbidden corpus not consulted):*
  the D1 note now calls the HD activation result the deliberate divergence
  of chapter 46 R46.2.4 instead of a wire deviation, and records that the
  account-creation bug was still open then (plan item H5.4 fixed it in
  PR #279, merged 2026-11-07; see the D1 note). Written from this repository's own
  code and chapter 46; it takes no forbidden-class input and needs no gate
  pass.
- *Spec Reader round 0.4.0-14 (2026-11-10; forbidden corpus consulted):*
  R-S12, T-S1 and the code-quality note under them rest on
  forbidden-class input taken under the two-team procedure of chapter 01
  §1.4A at exactly the two designations `v2.6.0-beta` and `v3.0.0-beta`
  of [Chapter 02](02-baseline-state.md) §2.15A, for exactly three
  subject areas: the taker DEX-fee rate schedule and the inputs that
  select it; the Sia fee-destination key, its derivation and its value
  across the two designations; and the maker-side validation of a Sia
  taker fee with its retry and failure outcome. They also rest on this
  repository's own network-configuration crate and Sia swap-ops code and
  on chapters 06, 08 and 51. The round established no fact that
  contradicts §6.6A of chapter 06; it adds the one qualification chapter
  06 now cross-references under its §6.6A.5 table. No discretionary
  expression -- no private identifier, body, control-flow transcription,
  local name, or error or log literal -- was reproduced. **KDF Dirty
  Gate: PASS on 2026-11-10, measure 0.03, no findings** (chapter 01 R40;
  R13 check clean). *Dirty Gate clearance (chapter 01 T1, R40):* PASS,
  2026-11-10. *Extent:* compared at the two rows `v2.6.0-beta` and
  `v3.0.0-beta` of chapter 02 §2.15A, for the four subject areas the
  dispatch named — the taker DEX-fee rate schedule and its selection
  inputs; the Siacoin taker-fee construction (amount, destination key
  and derived address, data field); the Siacoin maker-side fee
  validation and its failure path; and the legacy swap state machines'
  fee-validation retry and failure events plus the taker's
  maker-payment-wait failure event — five source files per state (ten
  reads) and the inter-state diff of the same five files. Reloaded's own
  network-configuration crate was also read to verify the premise of the
  informative code-quality note. *Method:* by reading, plus mechanical
  `git diff` between the two tabled states. No embedded code blocks are
  present in the candidate, so `tools/clean_room_gate.py` was not run.
  *Measure:* 0.03 on the R35 discretionary-expression basis
  (dictated-interop and pinned-interface tokens excluded), read against
  the standard that any single item of discretionary expression fails
  regardless of score; none was found. For orientation only, the
  repository tooling's absolute cap of 0.50 was not approached.
- *Pointer added 2026-11-22 (Spec Reader round 0.5.0-26) -- under D1 of
  §20.10.* It names chapter 49 R49.43 and states no behavior of its own; it
  travels with chapter 49 §49.2.3 for the KDF Dirty Gate. **KDF Dirty
  Gate: PASS on 2026-11-22, measure 0.03, no findings**, as recorded for §49.2.3
  in chapter 49's provenance footer. No cleared sentence was edited.
- *Clean-context addition (2027-01-02, forbidden corpus not consulted):* the
  Reloaded-original note after R-W1 and T-W8 to T-W13 rest on the maintainer
  decision of 2026-11-04 (plan `hd-key-unification`, item H6), on chapter 05
  §5.9B R35, chapter 49 R49.27b and R49.34, on this repository's own code and
  tests, and on the bound revision of the external Sia library, read as a
  permitted sibling source. They take no forbidden-class input, so chapter 01
  R38 is not engaged and no gate pass is required.
