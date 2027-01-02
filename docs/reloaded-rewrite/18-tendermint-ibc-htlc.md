# Chapter 18 — Tendermint, IBC, and Cross-Chain HTLC Surfaces

**Status:** driving-spec

> **One-sentence claim:** the project supports atomic-swap and
> cross-chain transfer with Tendermint-based chains by speaking the
> Iris-mod and Nucleus HTLC protocols, the ICS-20 IBC transfer wire
> surface, and the V1 atomic-swap trait shape, against a platform
> coin and CW20-style token model that the baseline did not provide.

> **Availability in the beta (maintainer decision 2026-10-26).**
> Tendermint swap support is not finished, so for the coming beta every
> Tendermint platform coin and token is wallet-only: while the build
> constant `TENDERMINT_SWAPS_AVAILABLE` (`coins/lp_coins_ops.rs`) is
> `false`, activation, balances, addresses and `withdraw` work, while
> `setprice`, `buy`, `sell` and `start_swap` refuse the coin with the
> usual "… is wallet only" answer, Tendermint coins decline to match, and an
> order with a Tendermint coin saved by an earlier version is cancelled
> at startup. A swap that has already started still completes or is
> recovered. Swaps are postponed, not dropped: they are planned to
> return in a later release, and the swap rules of this chapter
> (§18.3, §18.5) stay the target for that return.

> **Status note (2026-11-22), a saved Tendermint order is kept, not
> cancelled (clean-side, not corpus-sourced).** From this date an order
> with a Tendermint coin saved by an earlier version is no longer
> cancelled at startup. It is kept, in memory and in the storage, so
> `my_orders` lists it and `cancel_order` removes it, but it is never
> announced and never matched, and one log line names it. The rule, which
> is the same for every coin that cannot trade, is in the status note of
> 2026-11-22 at
> [Chapter 60](60-trading-floors-and-refusal-contract.md) R60.6.5.
> Nothing else in the note above changes.

---

## 18.0 Executive Summary

Tendermint-based blockchains expose a JSON-RPC and gRPC interface
shape distinct from both UTXO chains and EVM chains: transactions
are signed Protobuf `SignDoc` bundles, accounts are bech32-encoded,
balances are multi-denom, and on-chain Hash-Time-Locked Contracts
are provided by a dedicated chain module rather than by a script
language or by a smart contract the wallet must deploy. This chapter
describes how the project speaks to that chain family for the
purposes of atomic swaps and IBC-routed transfers.

The design covers two HTLC dialects (Iris-mod and Nucleus), the
ICS-20 IBC transfer wire surface, a platform-coin type that holds
a single native denom, and a token type that rides on the same
platform-coin connection and holds a single additional denom
(native or CW20-encoded). The trait surface implemented on these
types is the project's existing V1 atomic-swap interface; an extra
branch is provided for the dex-fee burn variant introduced in
[Chapter 16](16-swap-v2-pre-burn-output.md).

Four sub-features are intentionally deferred from this chapter to
later work: a task-managed activation RPC for batching token
enablement, a stand-alone IBC transfer RPC handler that exposes the
wire surface to GUI callers, a balance-event Server-Sent-Events
producer wired into the streaming infrastructure of
[Chapter 10](10-sse-streaming.md), and an integration with the
project's v2 tx-history framework. They are listed in §18.7 with
the external inputs that fix their shape.

Permitted inputs that fix the shape of this chapter:

- The Cosmos SDK proto definitions for `cosmos.base.v1beta1.Coin`,
  `cosmos.bank.v1beta1.MsgSend`, and `cosmos.bank.v1beta1.MsgMultiSend`.
- The Iris-mod HTLC proto definitions published at
  `https://github.com/irismod/htlc`.
- The ICS-20 (`ibc.applications.transfer.v1.MsgTransfer`) wire
  definition published in the IBC specification family.
- BIP-173 bech32 encoding.
- The CometBFT ABCI-Query specification.
- The published JSON-RPC interface of CometBFT nodes for tx
  broadcast, block subscription, and tx search.

The chapter is structured as:

| Section | Topic |
|---------|-------|
| §18.1   | Tendermint chain landscape and dialect split (Iris vs Nucleus) |
| §18.2   | Platform-coin and CW20-style token types |
| §18.3   | HTLC protocol — wire types, ABCI query paths, lifecycle |
| §18.4   | IBC transfer (`MsgTransfer`) wire surface |
| §18.5   | V1 atomic-swap surface — payment, validation, secret extraction |
| §18.6   | Multi-denom and CW20-style token support |
| §18.6A  | Cosmos staking / delegation RPC surface (implemented) |
| §18.6B  | Priority gas price in the Cosmos fee formula (gated text; passed the KDF Dirty Gate on 2026-11-08) |
| §18.7   | Deferred + required-not-yet sub-features (activation RPC, IBC RPC, balance events, tx history, IBC swap-routing precondition) |
| §18.8   | External references |
| §18.9   | Baseline Verifications |
| §18.10  | Provenance Footer |
| §18.11  | Swap behavior of the reference (passed the KDF Dirty Gate on 2026-11-08): time lock, fee and gas, HTLC id, refund recognition, confirmations, fee validation, dialect refusal, watchers, designation agreement |

---

## 18.1 Tendermint chain landscape

The project supports two flavours of Tendermint-based chain:

- **Iris** — chains running the Iris-mod HTLC module (e.g. IRIS,
  ATOM via IBC bridges using the Iris HTLC fork). Wire prefix:
  `irismod.htlc`.
- **Nucleus** — chains running the Nucleus HTLC module (a derivative
  of Iris with adjustments). Wire prefix: `nucleus.htlc`.

The two dialects share an identical *message shape* (create-HTLC
and claim-HTLC) but differ in:

- The Protobuf type URL on the wire.
- The ABCI query path used to fetch HTLC state by id
  (`/irismod.htlc.Query/HTLC` vs `/nucleus.htlc.Query/HTLC`).
- The Iris dialect carries extra optional fields
  (`transfer`, `receiver_on_other_chain`, `sender_on_other_chain`)
  that record cross-chain provenance; Nucleus omits them.

Within the Tendermint coin module, a thin dialect-abstraction
layer reconciles the two dialects behind two sum types:

- a *create-HTLC message* that is a sum over the Iris and Nucleus
  create-HTLC forms;
- a *claim-HTLC message* that is a sum over the Iris and Nucleus
  claim-HTLC forms.

Higher-level swap code holds a trait object over the HTLC
abstraction and dispatches without knowing the dialect.

---

## 18.2 Platform-coin and CW20-style token types

The chain family is represented in the project as two cooperating
types:

- A **platform-coin type** that owns the connection to a chain's
  CometBFT RPC endpoints, the per-chain configuration (bech32 HRP,
  chain id, gas price, native denom, decimals), the signing key,
  and the implementation of the project's general-purpose coin
  trait surface and the V1 atomic-swap trait surface.
- A **CW20-style token type** that holds a per-token denom (either
  a native denom exposed by the chain's bank module, or a
  `cw20:<contract-addr>` denom that the chain's CW20 module
  resolves to a contract-managed balance) and forwards all RPC and
  signing operations to a shared reference to the platform-coin
  type.

Neither type holds its own networking state. Multiple token
instances created against the same platform-coin instance share its
RPC client, its mempool view, and its signing primitives; spawning
a new token costs one allocation plus a per-token denom string.

### 18.2.1 Configuration

The per-coin configuration record carries:

- `account_prefix` — bech32 HRP (e.g. `"cosmos"`, `"iaa"`,
  `"nuc"`).
- `chain_id` — string id used in tx signing (`SignDoc.chain_id`).
- `gas_price` — base gas price (e.g. `0.025uatom`); optional, with a
  built-in default when omitted.
- `denom` — platform-coin base denom.
- `decimals` — display decimals (typically 6 or 18).
- `ibc_channels` — optional map from a **target chain's bech32
  account-prefix** to the **integer IBC channel number** on this
  chain's transfer port toward that target (integer `N` denoting the
  ICS-20 channel id `channel-N`); seeds the destination-prefix →
  channel resolution used by the IBC transfer path (§18.4). Optional,
  defaults to empty.
- `chain_registry_name` — optional Cosmos-chain-registry name;
  carried for external tooling and not consumed by any swap/IBC path.
- `rpc_urls` — list of CometBFT RPC nodes for tx broadcast + query.

> **Config source of truth (informative).** These per-coin and
> per-token fields are carried in the coin-protocol `protocol_data`
> object under the `TENDERMINT` / `TENDERMINTTOKEN` protocol tags and
> are fully pinned — with required/optional status, wire types, and
> the `ibc_channels` map shape — in
> [Chapter 36 §36.3](36-tendermint-v2-activation-rpcs.md). Activation
> reads them from `protocol_data`, not from the top-level coin conf.

The per-token configuration record adds:

- `platform` — ticker of the platform coin this token rides on.
- `decimals` — token display decimals.
- `denom` — token denom (CW20 contract address encoded as a
  `cw20:{contract_addr}` denom, or a native denom for chains that
  expose native token modules).

### 18.2.2 Address derivation

Bech32: `bech32_encode(hrp = account_prefix, data = dhash160(pubkey))`.
The pubkey hash is the standard Cosmos `RIPEMD160(SHA256(pubkey))`
combination (i.e. the same `dhash160` used by Bitcoin); the HRP
disambiguates chains. Account id is the bech32 string in full,
case-sensitive.

> **Implemented in reloaded (informative).** In addition to the
> standard `cosmos.auth.v1beta1.BaseAccount` shape, account-state
> queries also decode the ethermint account proto variant
> (`ethermint.types.v1.EthAccount`) used by EVM-compatible Cosmos
> chains, so that the account number and sequence can be read on
> those chains. Address derivation itself is unchanged from the
> bech32 form above.

---

## 18.3 HTLC protocol

### 18.3.1 Lifecycle

```
Send:    sender calls   MsgCreateHTLC(to, amount, hashLock, timeLock, ...)
              → chain stores HTLC under id = sha256(hashLock || sender || to || amount-string)
                (exact derivation: §18.11.3 R18.11.12)
Spend:   recipient calls MsgClaimHTLC(id, secret)
              → chain verifies sha256(secret) == hashLock, transfers amount to recipient
Refund:  *no broadcast required* — the chain auto-refunds in the block whose
              height reaches expiration_height = creation height + timeLock
              (timeLock is a block count; corrected 2026-11-08, see §18.11.1).
```

The auto-refund is the most important divergence from the UTXO and
EVM HTLC families: there is no `MsgRefundHTLC` message; the funds
return to the sender automatically once the timelock elapses. The
project's V1 swap surface expects every coin to be able to
broadcast a refund transaction; for this family the refund-method
family is to answer with an outcome the swap state machine
recognises as "no refund tx is needed; the chain will auto-refund".

> **Reloaded status (informative).** Both refund methods answer an
> error whose text is "Tendermint HTLCs auto-refund on chain; no
> broadcast required.". The swap state machine does not yet recognise
> that answer as a distinct outcome; teaching it to is part of the
> Tendermint swap work planned for a later release (see the
> availability note at the top of this chapter).

### 18.3.2 Wire types

`MsgCreateHTLC` (Iris dialect; Nucleus omits the three
`*_on_other_chain` fields):

| Field                       | Type                  | Notes                                    |
|-----------------------------|-----------------------|------------------------------------------|
| `sender`                    | bech32 string         | Tx signer.                                |
| `to`                        | bech32 string         | Recipient when claimed.                  |
| `receiver_on_other_chain`   | string (Iris-only)    | Optional cross-chain provenance.         |
| `sender_on_other_chain`     | string (Iris-only)    | Optional cross-chain provenance.         |
| `amount`                    | `Vec<Coin>`           | Amount in `{denom, amount}` per denom.    |
| `hash_lock`                 | hex string            | `sha256(secret)`.                         |
| `timestamp`                 | uint64                | Hash-lock salt, not a lock parameter: non-zero makes the module hash secret and timestamp together; the swap surface sets it to 0 (§18.11.1 R18.11.2). |
| `time_lock`                 | uint64                | Block count from the creating block to expiry; module interval [50, 34560] (§18.11.1 R18.11.1). |
| `transfer`                  | bool (Iris-only)      | If `true`, this HTLC is part of an IBC transfer. |

`MsgClaimHTLC`:

| Field    | Type          | Notes                            |
|----------|---------------|----------------------------------|
| `sender` | bech32 string | The claimer (must equal `to`).   |
| `id`     | hex string    | HTLC id returned by `create`.    |
| `secret` | hex string    | Preimage of `hash_lock`.         |

### 18.3.3 ABCI query

To check whether a previously-broadcast HTLC is still active, the
Rust side issues an ABCI query against the chain's HTLC module
(path varies by dialect):

```
path = "/irismod.htlc.Query/HTLC"  (or "/nucleus.htlc.Query/HTLC")
data = Protobuf-encoded { id: <hex> }
response = Protobuf-encoded HTLC state (state, balance, ...)
```

The Rust client decodes the response and inspects the state field
(`State::Open`, `State::Completed`, `State::Refunded`).

---

## 18.4 IBC transfer

The IBC transfer wire type `MsgTransfer` matches the Cosmos SDK
proto definition `ibc.applications.transfer.v1.MsgTransfer`:

| Field               | Type                       | Default          |
|---------------------|----------------------------|------------------|
| `source_port`       | string                     | `"transfer"`     |
| `source_channel`    | string                     | per-route param  |
| `token`             | `Coin`                     | required         |
| `sender`            | bech32 string              | tx signer        |
| `receiver`          | bech32 string (other chain HRP) | required    |
| `timeout_height`    | `{revision_number, revision_height}` | unused (set to 0) |
| `timeout_timestamp` | uint64 nanoseconds         | `now + 15 min`   |

Defaults:

- `timeout_timestamp = block-time + 15 minutes` (configurable via
  the deferred RPC handler in §18.7.2).
- Gas limit: 150,000 gas units (the IBC transfer's default; swap transactions
  use 125,000, §18.11.2 R18.11.7; a request fee descriptor may override it,
  §18.6B R18.6B.3).

The transfer wire surface is fully defined here; the stand-alone
RPC handler that exposes it to GUI callers is one of the deferred
sub-features (§18.7.2).

---

## 18.5 V1 atomic-swap surface

The project's V1 atomic-swap trait (the baseline `SwapOps` surface,
which predates the baseline commit) is implemented on the
platform-coin type from §18.2. The implementation carries sixteen
methods; the table below lists the eleven that carry behavioural
intent for this chapter (the remaining five — the two refund
methods, the swap-contract-address negotiator, the HTLC key-pair
accessor, and the platform-coin pubkey helper — are either
auto-refund answers or thin delegations to chain-wide
configuration):

| Method                                  | Behaviour                                                                            |
|----------------------------------------|--------------------------------------------------------------------------------------|
| `send_taker_fee`                       | Branches on `DexFee`: `Standard` → single bank send; `WithBurn` → multi-output bank send (split). |
| `send_maker_payment`                   | Builds and broadcasts a create-HTLC message for the payment denom.                  |
| `send_taker_payment`                   | Builds and broadcasts a create-HTLC message for the payment denom.                  |
| `send_maker_spends_taker_payment`      | Builds and broadcasts a claim-HTLC message revealing the secret.                    |
| `send_taker_spends_maker_payment`      | Builds and broadcasts a claim-HTLC message revealing the secret.                    |
| `validate_fee`                         | Decodes the fee tx, asserts denoms and recipients per `DexFee`.                      |
| `validate_maker_payment`               | Validates the on-chain HTLC for the payment denom against negotiated parameters.    |
| `validate_taker_payment`               | Validates the on-chain HTLC for the payment denom against negotiated parameters.    |
| `check_if_my_payment_sent`             | Searches the coin's own create-HTLC transactions (`tx_search` on `create_htlc.sender`, newest first) and returns the one whose hash lock equals the swap's secret hash. |
| `search_for_swap_tx_spend_my/other`    | Cosmos-tx-search for a claim-HTLC referencing the HTLC id.                           |
| `extract_secret`                       | Decode a claim-HTLC from a spend tx and return the `secret` field.                  |

The two refund-method entries answer the auto-refund error of
§18.3.1, which the swap state machine does not yet recognise as a
distinct outcome (see the Reloaded status note there). The
swap-contract-address negotiator returns `None` (Tendermint HTLC
does not use a separate swap-contract address) and the HTLC
key-pair accessor returns the coin's activated key pair (the HTLC
key pair is the coin's primary signing key; a token returns its
platform coin's pair).

### 18.5.1 Pre-burn (`DexFee::WithBurn`) is supported

Tendermint implements the `DexFee::WithBurn` branch (introduced by
[Chapter 16](16-swap-v2-pre-burn-output.md)) on the V1 fee-send
path. Implementation:

- `WithBurn { fee_amount, burn_amount, burn_destination:
  PreBurnAccount { burn_pubkey } }` → build a `MsgMultiSend` with:
  - `inputs[0] = { address: sender, coins: fee_amount + burn_amount }`.
  - `outputs[0] = { address: fee_address, coins: fee_amount }`.
  - `outputs[1] = { address: bech32(dhash160(burn_pubkey)), coins: burn_amount }`.
- `WithBurn { burn_destination: KmdOpReturn }` → rejected
  (`KmdOpReturn` is a UTXO concept; Tendermint has no OP_RETURN).
- `Standard` → single `MsgSend`.
- `NoFee` → rejected with an internal error; no transaction is
  built or broadcast.

Tendermint is treated as a V1-only counterparty by the V2
state-machine driver. The V2 maker- and taker-side trait surfaces
are not implemented for this chain family in this chapter's scope;
treatment of a V2 path for Tendermint is out of scope here.

> **Code-quality finding (informative).** Tendermint's fee-send
> implementation rejects `DexFee::NoFee` with an error rather than
> completing a fee-less send. The UTXO fee-send implementation
> ([Chapter 16](16-swap-v2-pre-burn-output.md) family) treats
> `NoFee` as a zero-output, gracefully-completed case instead of an
> error. Since 2026-09-27 the factory of
> [Chapter 16 §16.4](16-swap-v2-pre-burn-output.md) returns `NoFee` for
> any non-privacy taker whose key equals the network burn key (Chapter
> 16 R7, Chapter 08 R15C), independent of the burn predicates. So a
> Tendermint taker can now receive `NoFee`. The legacy state machine
> never calls fee-send for `NoFee` (Chapter 51 R27), so the rejecting
> branch is still unreachable through a swap. It stays a latent
> inconsistency for any other caller. Aligning
> the Tendermint branch with the UTXO precedent (zero-output success
> rather than a rejection) is a reasonable fix; not applied here
> because it is untested production behavior change outside this
> chapter's documentation-accuracy scope.

### 18.5.2 Trading floors (Spec Reader 2026-10-25; cleared by the Dirty Gate with chapter 60 on 2026-10-25)

A Tendermint platform coin's, and a Tendermint token's, minimum trading
volume and minimum transaction amount are both one base unit of that
coin or token — `10^-decimals` of its own configured decimals — in both
reference designations (`v2.6.0-beta` and `v3.0.0-beta` agree), and in
reloaded. The HTLC claim fee is paid by the claiming account, not
deducted from the HTLC amount, so no fee deduction makes a floor-sized
Tendermint payment unspendable. Consumption and refusal points:
[Chapter 60](60-trading-floors-and-refusal-contract.md) (row C1).

---

## 18.6 Multi-denom and CW20-style token support

The platform-coin type owns a single native denom; each token
instance attached to it adds a single extra denom. Tokens share
the platform's RPC client and signing primitives by reference, so
attaching a new token costs one allocation plus a per-token denom
string. The HTLC and IBC wire types take `Vec<Coin>` (a list of
`{denom, amount}` pairs), so a single transaction can move multiple
denoms; the V1 swap surface only ever uses a single denom per HTLC
(no multi-asset swaps in the V1 protocol).

CW20-style tokens are represented by denom strings of the form
`cw20:<contract_addr>`; the platform coin's CW20 module handles
these natively and no separate code path is needed beyond
constructing the right denom string.

---

## 18.6A Cosmos staking RPC surface

This capability is **implemented in the reloaded baseline** (it is
not deferred). The Tendermint platform-coin family exposes a
staking/delegation RPC surface for proof-of-stake chains. Both a
flat set of method strings and an `experimental::staking::`
namespaced set route to the same handlers. The dictated JSON-RPC
method strings are:

| Method (flat) | Namespaced alias | Purpose |
| --- | --- | --- |
| `add_delegation` | `experimental::staking::delegate` | build, sign, and broadcast a delegation to a validator |
| `remove_delegation` | `experimental::staking::undelegate` | begin undelegation (unbonding) of a delegation |
| `claim_staking_rewards` | `experimental::staking::claim_rewards` | withdraw accrued staking rewards |
| `validators_info` | `experimental::staking::query::validators` | list validators with metadata and status |
| `delegations_info` | `experimental::staking::query::delegations` | list the account's active delegations |
| `ongoing_undelegations_info` | `experimental::staking::query::ongoing_undelegations` | list in-flight unbonding entries |
| `get_staking_infos` | — | summary staking position for the account |

Binding requirements:

- **R-S1.** The flat method names and the `experimental::staking::`
  namespaced aliases above MUST both be accepted and MUST route to
  the same handler, so existing callers and the namespaced surface
  remain interchangeable.
- **R-S2.** The delegation-mutating methods MUST construct, sign,
  and broadcast the corresponding Cosmos SDK staking and
  distribution messages
  (`cosmos.staking.v1beta1.MsgDelegate`,
  `cosmos.staking.v1beta1.MsgUndelegate`, and
  `cosmos.distribution.v1beta1.MsgWithdrawDelegatorReward`)
  using the same signing source as ordinary transfers.
- **R-S3.** The query methods MUST read validator, delegation,
  reward, and unbonding state from the chain's query endpoints and
  return decoded amounts in the coin's display precision.

---

## 18.6B Priority gas price in the Cosmos fee formula (gated text; passed the KDF Dirty Gate on 2026-11-08)

> **Provenance status: passed the KDF Dirty Gate on 2026-11-08, measure
> 0.03** (chapter 01 R40; attestation in the Provenance Footer). This
> section was written by the dirty-side specification author on
> 2026-11-08 (Spec Reader round 0.4.0-11) from the reference state
> `tendermint-priority-fee (as of 2025-07-24)` compared against its base
> `dev (as of 2025-07-18)` (both rows of chapter 02 §2.15A) and from
> this repository's own tree. The reference state is an unmerged,
> never-approved draft that no released designation carries; the
> maintainer decided on 2026-11-08 (decision FN (a)) to include the
> feature. The fee formula itself is **not** new: it is the formula of
> §18.11.2 (R18.11.6–R18.11.11, Spec Reader round 0.4.0-7, gated, not
> yet on `dev` at the time of writing), which both released designations
> and this repository already apply with the default gas price. This
> section binds only *which* gas price enters it. Rules are numbered
> R18.6B.x in the style of §18.11; the maintainer decision is D18.6B.1.

The Cosmos fee of a transaction the project signs is an amount in the
**platform denom** derived from a gas simulation and a gas price (the
simulate query of R18.11.6). Today that price is one figure per coin:
the `gas_price` member of the coin's `protocol_data` or the built-in
default 0.25 (chapter 36 R36.3.1). The reference draft makes the price
a *selected* figure.

- **R18.6B.1.** *The selected gas price.* Every Cosmos transaction the
  project builds — a withdraw bank send, an IBC transfer (§18.4), a
  delegation, undelegation or reward claim (§18.6A), a create-HTLC,
  claim-HTLC or dex-fee send (§18.5, §18.11), and every trade-fee
  simulation (R18.11.10) — MUST be priced with exactly one *selected
  gas price*, determined in this order:
  1. a request fee descriptor of the **explicit** Cosmos form (chapter
     49 R49.28) supplies the price directly;
  2. a request fee descriptor of the **priority** Cosmos form (chapter
     49 R49.29) names a level — low, average or high — and the selected
     price is the figure at that level's position in the coin's
     `priority_gas_prices` (chapter 36 R36.3.5); the level *default*,
     and any level when the coin has no `priority_gas_prices`, select
     the coin's default gas price;
  3. a swap transaction or trade-fee simulation carries no request
     descriptor; its level is the coin's current swap fee policy
     mapped by chapter 35 R35.6.8 (low → low, medium → average, high →
     high, every other policy value → default), resolved as in item 2;
  4. otherwise — no descriptor, or a descriptor that names no price —
     the selected price is the coin's default gas price.
  A token's transactions select from its **platform coin's**
  `priority_gas_prices`, policy and default (chapter 36 R36.3.6,
  R18.11.11).
- **R18.6B.2.** *Where the price enters, and the rounding.* The selected
  price replaces the default gas price in the formula of R18.11.6 and
  R18.11.9 and nowhere else: the fee amount in base units of the
  platform denom is `ceil(gas_used × 1.5 × selected_price)`, where
  `gas_used` is the simulation's reported gas usage, or the fixed 50,000
  when the coin has no local private key (R18.11.9). The product is
  computed in IEEE-754 double precision in the order written, rounded
  **up** to the next integer, and that integer is the amount; no other
  rounding, truncation or minimum applies, and the level selection
  itself involves no arithmetic (the configured figure is used as
  written). The explicit form's price (item 1 of R18.6B.1) enters the
  same formula: the amount is still simulation-derived, not
  `gas_limit × gas_price`.
- **R18.6B.3.** *The gas limit is independent of the selected price.*
  Selecting a level changes the price only. The transaction's gas limit
  stays the explicit `gas_limit` of the request descriptor when one is
  given (both Cosmos forms carry one), else the operation's default:
  125,000 for a bank send, a create-HTLC, a claim-HTLC and a dex-fee
  send (R18.11.7); 150,000 for an IBC transfer (R18.11.7); for the
  staking transactions of §18.6A the default is higher than the swap
  default — one and a half times it (187,500) for a delegation and for
  a reward claim, twice it (250,000) for an undelegation. The explicit
  gas limit does **not** enter the fee amount (R18.6B.2).
- **R18.6B.4.** *Scope of the swap-policy branch.* Item 3 of R18.6B.1
  applies to the create-HTLC of both payments, the claim of both
  payments, the dex-fee send (standard and burn forms, R18.11.20), and
  the three trade-fee preimage simulations of R18.11.10, for the
  platform coin and for its tokens alike; it applies in the external-
  signer branch of R18.11.9 as well. Withdraw, IBC and staking
  transactions never consult the swap fee policy (items 1, 2 and 4).

> **Reference behavior at the draft row (informative; a behavior fact,
> not a requirement).** With no `priority_gas_prices` configured, the
> draft prices every transaction exactly as its base does, whatever
> level or policy is named; with the array configured and no level or
> policy named, likewise. The draft adds no validation of the configured
> figures (chapter 36 §36.3.1A, divergence note) and no new error: a
> named level that cannot be honored is not an error, it is the default
> price.

> **Our side (informative; this repository's tree, 2026-11-08).**
> Reloaded applies the formula of R18.6B.2 with the default gas price for
> every transaction: its fee computation reads one price per coin and
> its withdraw-fee descriptor has no Cosmos form at all (chapter 57
> §57.7 finding; chapter 49 §49.2A), so items 1–3 of R18.6B.1 have no
> input today and a Cosmos fee descriptor fails request parsing. The
> staking requests already carry an optional `fee` member that the fee
> computation receives but, for want of a Cosmos form, cannot honor. The
> default gas limits of R18.6B.3 for swaps and bank sends match; the
> staking and IBC defaults are for the clean side to confirm against
> this repository's staking and withdraw paths when §49.2A is
> implemented.

- **D18.6B.1 (maintainer decision; resolved).** *Resolved: the
  maintainer's decision of 2026-11-09, option (a), refuse at activation
  (T36.17).* Whether a configured level
  figure of zero or less is refused at activation (chapter 36 §36.3.1A
  divergence note; T36.17), which R18.6B.2 otherwise turns into a zero
  fee that the chain rejects at broadcast. Recommended: refuse.

T18.6B.1 *Selected price in the amount (R18.6B.1, R18.6B.2).* Against a
mocked simulate query reporting `gas_used` 61,234 and a platform coin
with `priority_gas_prices: [0.015, 0.025, 0.04]`, `gas_price` 0.03 and 6
decimals: a withdraw with the priority descriptor at level high reports
`fee_details.amount` 0.003675 (ceil(61,234 × 1.5 × 0.04) = ceil(3,674.04)
= 3,675 base units); at level low 0.001378 (ceil(1,377.765)); at level
default 0.002756 (ceil(2,755.53)); the same withdraw on a coin without
the array at level high also 0.002756; the explicit descriptor with
`gas_price` 0.05 reports 0.004593 (ceil(4,592.55)) whatever its
`gas_limit`; a withdraw without a descriptor reports 0.002756. With the
coin's swap fee policy set to high (chapter 35 R35.6.8) the simulated
dex-fee send and create-HTLC fees use 0.04, and a withdraw in the same
state still uses 0.03 (R18.6B.4). *(Figures computed from the formula;
Reloaded-original test.)*

T18.6B.2 *Gas limit independence (R18.6B.3).* With the array of
T18.6B.1, a withdraw with the priority descriptor `gas_limit` 150,000 at
level high signs a transaction whose gas limit is 150,000 and whose fee
amount equals the level-high amount of T18.6B.1; the same at `gas_limit`
125,000 has the same fee amount; a delegation without a descriptor signs
with gas limit 187,500, an undelegation with 250,000, an IBC transfer
with 150,000.

> **As built (2026-11-09; R18.6B.1 -- R18.6B.4, T18.6B.1, T18.6B.2).**
> One function of the platform coin returns `(selected price, gas limit)` for a fee-intent value that is either a
> request (the request's optional fee descriptor and the operation's default gas limit) or a swap. A request
> takes the explicit price of `CosmosGas`, the level of `CosmosGasPriority` (positions 0, 1, 2 of
> `priority_gas_prices`; `Default`, or no array, the default price) and otherwise the default price; any
> descriptor of another family is ignored (ch.49 R49.30). A swap takes the level of the coin's swap fee policy
> (`Low`, `Medium`, `High` to positions 0, 1, 2; `Legacy` the default price) and the default gas limit
> 125,000. The amount stays `ceil((gas_used x 1.5) x price)` in `f64`, with the fixed 50,000 gas units of the
> external-signer branch. The explicit gas limit never enters the amount. A token passes its platform coin, so it
> uses that coin's array, policy and default. Wired to: withdraw (coin and token; the task route reaches the
> same `withdraw`), the three staking requests, the create-HTLC, claim-HTLC and DEX-fee sends, and the three
> trade-fee simulations. **Defaults found:** before this change every staking request used the 125,000 of a
> bank send; R18.6B.3's 187,500 (delegation, reward claim) and 250,000 (undelegation) are now the defaults the
> staking requests pass. **IBC transfer:** the transfer message exists but no request or withdraw route sends
> it yet (§18.7.2), so nothing is wired; the 150,000 default constant is the value the caller that will be
> added passes. **Open:** an explicit `CosmosGas` price of zero or less is not refused (the rules name no
> check); the amount would be zero, which the chain rejects at broadcast. An explicit `gas_limit` of 0 is not
> refused either.
> Test coverage: the staking requests, the task route and the swap sends are covered through the fee computation
> they share, not end to end (`docs/UNIT_TESTS.md`).

---

## 18.7 Deferred sub-features

Four sub-features lie within the natural scope of Tendermint support
but are deferred from this chapter. Each is described here at the
level of the external interface it must produce; the design work
that fixes their internals belongs to a later chapter.

### 18.7.1 Task-managed activation RPC

The project's general-purpose `enable` RPC activates a single coin
synchronously and returns once activation has completed or failed.
A Tendermint platform-coin commonly arrives together with several
CW20-style tokens and a list of CometBFT RPC endpoints that must
each be probed before activation can return; the synchronous shape
produces a slow, GUI-blocking call.

The deferred shape is a task-managed RPC pair following the
project's existing init/status pattern (see the HD-wallet and
hardware-wallet activations for the same shape elsewhere in the
project): an `init` call returns a task id immediately and a
`status` call polls progress, with intermediate states for
endpoint probing, per-token enablement, and final readiness. The
input parameters are the chain configuration, the list of token
definitions to bring online in the same call, and the choice of
signing source (the project's HD key derivation, or an active
WalletConnect session per [Chapter 22](22-walletconnect-v2.md)).

### 18.7.2 IBC transfer RPC handler

The `MsgTransfer` wire type defined in §18.4 is already constructed,
signed, and broadcast in code paths that handle cross-chain HTLC
resolution. The deferred sub-feature is a dedicated RPC handler
that exposes the same construction path to GUI callers as a
stand-alone operation: arguments are the destination chain's
channel id, the recipient bech32 address, the source-denom amount,
and an optional timeout override.

### 18.7.3 Balance-event streaming

The project carries a Server-Sent-Events producer infrastructure
described in [Chapter 10](10-sse-streaming.md). A balance-event
producer for a Tendermint chain subscribes to the CometBFT
WebSocket endpoint's `tm.event='Tx'` and `tm.event='NewBlock'`
streams, filters for transfers whose sender or recipient equals the
active account, and emits a balance-update event through the SSE
framework. The deferred sub-feature is the producer; the framework
it plugs into already exists.

### 18.7.4 Tx-history v2 integration

The project's v2 tx-history framework defines a coin-side trait for
tx ingestion, classification, and storage. A Tendermint binding for
that framework queries the chain's tx-search RPC, classifies each
entry by its message type (`MsgSend`, `MsgMultiSend`, `MsgCreateHTLC`,
`MsgClaimHTLC`, `MsgTransfer`), and persists the result through the
framework's storage layer. The framework's own chapter is the
authoritative description of the trait shape; this section records
only that a Tendermint binding is in scope and not yet written.

### 18.7.5 IBC swap-routing minimum-balance precondition (implemented)

> **STATUS: implemented in reloaded behind the
> `ibc-routing-for-swaps` feature flag.** Unlike §18.7.1–§18.7.4
> (informational deferrals), this sub-feature is a binding
> driving-spec item that is now ported.

When a maker offers an order whose two coins live on different
IBC-connected Cosmos chains, the swap's hash-time-locked leg is
settled on one chain and the proceeds are moved over an ICS-20 IBC
transfer (§18.4). To avoid publishing orders that cannot complete
for lack of routing funds, an order-making precondition checks
that the coin which will carry the HTLC leg holds at least a
configured minimum balance before the order is published.

Binding requirements:

- **R-IBC1.** The capability MUST be guarded by a build-time
  feature flag named `ibc-routing-for-swaps`; when the flag is
  off, order-making behaviour is unchanged from the current
  baseline.
- **R-IBC2.** A Tendermint coin MUST accept an optional per-coin
  configuration value `min_balance_for_ibc_routing` (a decimal
  number). When absent, the default minimum MUST be 2.0 units of
  the HTLC-carrying coin.
- **R-IBC3.** At order creation, when the order pairs coins that
  require IBC routing, the engine MUST compare the HTLC-carrying
  coin's spendable balance against the configured minimum and MUST
  reject order creation with a typed insufficient-balance error
  when the balance is below the minimum. The error MUST identify
  the HTLC coin ticker, the required minimum, and the current
  balance.

Acceptance criteria:

- With the feature flag enabled and a per-coin minimum configured
  (or defaulted to 2.0), creating an order that requires IBC
  routing while the HTLC coin balance is below the minimum is
  rejected before publication; raising the balance to or above the
  minimum allows the order to publish.
- With the feature flag disabled, order creation ignores the
  minimum entirely.

> **Implementation note (reloaded):** maker-order creation enforces
> this check in the ordermatch trading path; `min_balance_for_ibc_routing`
> is read from coin config (default `2.0`), cross-chain Tendermint pair
> routing is detected from protocol chain ids, and rejection includes
> ticker/required/current values.

External inputs that fix the shape: the ICS-20 transfer wire
surface of §18.4 and the project's existing order-creation
validation path. The internal decomposition is discretionary.

---

## 18.8 External References

- Cosmos SDK `Coin` type: `cosmos.base.v1beta1.Coin`.
- Cosmos SDK bank module: `cosmos.bank.v1beta1.MsgSend`,
  `cosmos.bank.v1beta1.MsgMultiSend`.
- Iris-mod HTLC proto definitions:
  `https://github.com/irismod/htlc`.
- Nucleus HTLC: post-fork derivative of the Iris-mod HTLC proto.
- ICS-20 IBC transfer: `ibc.applications.transfer.v1.MsgTransfer`.
- bech32 encoding: BIP 173.
- ABCI query: CometBFT specification §"ABCI: Query".
- CometBFT JSON-RPC: tx broadcast, block subscription, and tx-search
  endpoints of the CometBFT node interface.

---

## 18.9 Baseline Verifications

The chapter relies on one baseline-state claim:

- *Claim.* The baseline tree contains no Tendermint-family coin
  support, no IBC wire types, and no on-chain HTLC support for any
  Tendermint-based chain.
- *Verification.* `git ls-tree -r c1d46c0c1592faa0860f704008b2b2381bc3840f -- mm2src/coins/tendermint`
  returns the empty set; `git grep tendermint c1d46c0c1592faa0860f704008b2b2381bc3840f -- mm2src/coins/`
  matches nothing.
- *Cross-reference.* [Chapter 2 — Baseline State](02-baseline-state.md)
  enumerates the chain families present at the baseline; the
  Tendermint family is absent from that enumeration.

---

## 18.10 Provenance Footer

- *Status:* driving-spec.
- *Version:* v2.
- *Verified against:* baseline commit
  `c1d46c0c1592faa0860f704008b2b2381bc3840f`; chapter 31 (the
  central application-context substrate the Tendermint coins
  context is fetched through as a sub-context slot per chapter 31
  R7); [Chapter 16](16-swap-v2-pre-burn-output.md) (the `DexFee`
  descriptor and per-coin burn-policy substrate consumed by
  §18.5.1); the present-day working tree, re-verified for this
  revision against `mm2src/coins/tendermint/tendermint_swap_ops.rs`
  for the `DexFee` match arms bound in §18.5.1, and on 2026-10-26
  against the same file, `tendermint_token.rs` and the swap state
  machine for the refund answers, `check_if_my_payment_sent` and the
  HTLC key-pair accessor (§18.3.1, §18.5); Cosmos SDK proto
  definitions for `Coin`, `MsgSend`, `MsgMultiSend`; ICS-20
  (`ibc.applications.transfer.v1.MsgTransfer`); the Iris-mod HTLC
  proto repository at `https://github.com/irismod/htlc`; BIP-173
  bech32; the CometBFT ABCI-Query and JSON-RPC specifications.
- *Forbidden corpus:* not consulted, except for §18.5.2 (added
  2026-10-25): under the chapter-01 two-team procedure, at the
  designations `v2.6.0-beta` and `v3.0.0-beta`, only to establish that
  both report one base unit as a Tendermint coin's and token's minimum
  trading volume and minimum transaction amount. No discretionary
  expression was reproduced. §18.5.2 passed the KDF Dirty Gate on
  2026-10-25 with [Chapter 60](60-trading-floors-and-refusal-contract.md)
  (PASS, measure 0.02, no findings; scope attestation recorded in
  chapter 60 §60.12).
  §18.11 (added 2026-11-08, Spec Reader round 0.4.0-7) was distilled
  from the same two designations and from the `dev (as of 2026-03-27)`
  row, read read-only, for the swap behavior of the Tendermint module
  (time lock, fee and gas, HTLC id, refund, confirmations, fee
  validation, dialects, watchers); the §18.3.1 lifecycle, the
  §18.3.2 `timestamp`/`time_lock` rows and the §18.4 gas-unit line were
  corrected in the same pass from the public irismod module semantics.
  The verification notes of §18.11 name a public-network observation (a
  50-block HTLC on the public Iris testnet `nyancat-9` refunds in about
  four minutes, with state `Refunded` and no transaction); it is an input
  of permitted-input class R6.
  *Dirty Gate clearance (chapter 01 T1, R40).* **KDF Dirty Gate: PASS on
  2026-11-08, measure 0.05, no findings.** The pass covered §18.11 and
  the corrections of §18.3.1, §18.3.2 and §18.4 made in the same pass.
  *Extent:* the Tendermint HTLC swap subsystem: the construction and
  validation of the create and claim messages, fee and gas, the HTLC
  id, the spend search and refund recognition, confirmation and claim
  polling, the sending and validation of the DEX fee, the protocol
  dialects, the watcher and burn hooks, and the IBC gating; compared at
  `v3.0.0-beta` (10 files), at `v2.6.0-beta` (a 3-file difference
  against `v3.0.0-beta`) and at `dev (as of 2026-03-27)` (a 20-file
  comparison, identical). *Method:* line-by-line reading with a
  mechanical difference and token scan; the gate script was not run
  because there are no code blocks. *Measure:* 0.05 on the
  discretionary-expression basis.

- *Scoped addition (2026-11-08) -- §18.6B (R18.6B.1 -- R18.6B.4, the two
  informative notes, D18.6B.1, T18.6B.1, T18.6B.2) and the §18.0 table
  row.* **KDF Dirty Gate: PASS on 2026-11-08, measure 0.03, no findings**
  (chapter 01 R40; the attestation at the end of this item closes it).
  *Inputs:* the forbidden corpus at the rows `tendermint-priority-fee (as
  of 2025-07-24)` and `dev (as of 2025-07-18)` of chapter 02 §2.15A,
  consulted **only** to establish which gas price each class of Cosmos
  transaction is priced with when a level is named by a request descriptor
  or by the swap fee policy, that the level selection leaves the formula,
  its rounding and the gas limits unchanged, the default gas limits of the
  staking transactions, and that an unhonorable level falls back to the
  default price without an error; the released designations `v2.6.0-beta`
  and `v3.0.0-beta` were checked only for the staking gas-limit defaults
  and for the absence of any level selection. Behavior and arithmetic
  only; no private identifier, function body, helper decomposition, error,
  log, comment or test text was reproduced. The *Our side* note rests on
  this repository's own tree; the test figures of T18.6B.1 are computed
  from the formula, not taken from any test. *Dirty Gate clearance
  (chapter 01 T1, R40):* PASS, 2026-11-08. Extent: the Tendermint
  fee-computation and fee-descriptor surface — the Cosmos withdraw,
  staking and IBC fee descriptors, the swap fee-policy RPC pair and its
  policy enum, and the Tendermint protocol descriptor's gas-price members
  — compared at the row tendermint-priority-fee (as of 2025-07-24) against
  its base row dev (as of 2025-07-18) over the complete difference between
  those two states (nine source files, two of them test files), together
  with the public description, two review comments and three discussion
  comments of the draft pull request those rows record; and at the rows
  v2.6.0-beta and v3.0.0-beta for the released fee-policy method strings,
  request member and enum values, the explicit Cosmos fee descriptor, the
  handling of a foreign fee form on a Cosmos request, and the staking and
  IBC gas-limit defaults. Method: reading of the full inter-state
  difference and of the release-state passages, combined with mechanical
  text search of the candidate's added lines against identifier,
  numeric-constant, string-literal, name and number lists drawn from the
  compared states; no code-block tool run was needed (the candidate embeds
  only two one-line JSON wire examples). Measure: discretionary-similarity
  0.03, read against the per-token forced-vs-free standard of chapter 01
  R35/R39 (dictated wire, config, error-discriminant and contract-constant
  tokens excluded; FAIL on any private identifier, body or control-flow
  transcription, error/log wording, internal module tree or internal test
  name) — below threshold, PASS.
- *Clean-context addition (2026-11-09, forbidden corpus not consulted):* the
  recorded resolution of D18.6B.1, the as-built note under §18.6B and its
  test-coverage sentence describe the maintainer's decision of 2026-11-09 and
  this repository's code. They take no forbidden-class input, so chapter 01
  R38 is not engaged and no gate pass is required.
- *Scoped addition (2026-11-10, Spec Reader round 0.4.0-12) -- §18.11.12
  (R18.11.29 -- R18.11.34, the Chapter 59 R59.4A.4 input note, the
  upstream-divergence note, D18.11.4, T18.11.1 -- T18.11.3).* **KDF Dirty
  Gate: PASS on 2026-11-10, measure 0.03, no findings** (chapter 01 R40;
  the attestation closes this item). *Inputs:* the forbidden corpus at the rows `v2.6.0-beta` and
  `v3.0.0-beta` of chapter 02 §2.15A, read read-only and consulted
  **only** to establish, for the Tendermint coin and token, the bytes
  sent as protocol information, the answer of the acceptance check to an
  absent, empty and non-empty counterparty value with and without the IBC
  swap-routing feature compiled in, where the routing channel identifier
  is kept and whether it is transmitted, which readers derive anything
  from the value (orderbook presentation, swap destination, swap layer),
  and the designations' agreement on these points (a read-only difference
  between the two rows over the Tendermint coin and token files and the
  order-match file). Behavior and public wire shape only; no private
  identifier, function body, helper decomposition, error, log, comment or
  test text was reproduced. The *Our side* rule R18.11.34, D18.11.4 and
  the three test rows rest on this repository's own tree and on Chapter
  59 §59.4A; T18.11.3 is a public-network observation of permitted-input
  class R6 to be made against release binaries run as black boxes.
  *Dirty Gate clearance (chapter 01 T1, R40):* PASS, 2026-11-10, measure 0.03
  on the discretionary-expression basis, no findings. Reference states
  (chapter 02 R13): the subsection names exactly two states, `v2.6.0-beta` and
  `v3.0.0-beta`, both rows of chapter 02 §2.15A; no untabled state was named
  or compared. Extent: the Tendermint coin and Tendermint token
  protocol-information hooks (own value and acceptance check); the order-match
  layer's production, transport, storage and consumption of the per-coin
  protocol-information bytes in the order announcement and both match messages
  (including wire-shape definitions and orderbook and best-orders address
  derivation); the IBC swap-routing feature's per-order channel storage and
  build-feature defaults; and the swap layer's absence of readers — compared
  at the rows `v2.6.0-beta` and `v3.0.0-beta`; 7 source files and 2 manifest
  files read per row, plus a row-to-row difference over the Tendermint coin
  and token files and the order-match files. Method: reading and mechanical
  text search at both tabled states; the candidate embeds no code blocks, so
  the repository's clean-room gate tool was not applicable.
- *Scoped addition (2026-11-15, Spec Reader round 0.5.0-3) -- §18.11.20
  (R18.11.50 -- R18.11.58, the informative notes, D18.11.10 -- D18.11.12,
  T18.11.10 -- T18.11.16).* **KDF Dirty Gate: PASS on 2026-11-15, measure 0.04, no findings**
  (chapter 01 R40; the attestation closes this item). *Inputs:* the forbidden corpus at
  the rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A, read
  read-only and consulted **only** to establish, for the Tendermint coin
  and token: whether a coin activated without a local key is refused at
  order time, which public key it announces as its HTLC key, and how its
  swap transactions are signed (the wallet method, and the external-data
  request with its event type and answer member); what the readers of the
  HTLC query take from the node's answer, and which outcomes of the
  own-payment check count as "not sent" and which as an error; which fee
  descriptor a Tendermint taker fee is validated against, the checks of
  the burn form, what the validation does not read, the retry figures and
  the single outcome; what record an automatic HTLC refund leaves; and the
  two rows' agreement on these points (a read-only difference between the
  two rows over the Tendermint coin and token files, the maker and taker
  swap files, the WalletConnect layer and the external-data request).
  Behavior and public wire shape only; no private identifier, function
  body, helper decomposition, error, log, comment or test text was
  reproduced. The query-code figures of R18.11.53 and the duplicate-id and
  input-sum rules are public Cosmos SDK and irismod module facts, named as
  such and owed a check against the published sources (T18.11.16). The
  *Our side* notes, the options of the D-items and the test rows rest on
  this repository's own tree, on `docs/plans/tendermint-activation-features.md`
  and on Chapters 16, 31, 36 and 51.
  *Dirty Gate clearance (chapter 01 T1, R40):* PASS, 2026-11-15, measure
  0.04 on the discretionary-expression basis of chapter 01 R35 and R39,
  judged per token, no findings (the round as a whole: PASS, measure 0.05);
  the subsection passed two full passes, the second after three passages of
  the round were reworded. Reference states (chapter 02 R13): exactly two
  states are named, `v2.6.0-beta` and `v3.0.0-beta`, both rows of §2.15A,
  compared at the rows' full identifiers; no untabled state was named or
  compared. Extent: the Tendermint coin's and token's swap-side behavior for
  a coin without a local key (the wallet-only decision, the announced HTLC
  public key, the send path through WalletConnect and through the
  external-data request with its event type and answer member); the readers
  of the HTLC query answer and the own-payment check's outcomes; the
  taker-fee validation in its standard and burn forms with the maker's retry
  figures and outcome event; the family's burn-policy answer — 9 source
  files read in the relevant parts at `v2.6.0-beta`, `v3.0.0-beta` by a
  row-to-row difference over the Tendermint coin and token files, the maker
  and taker swap files, the WalletConnect layer and the external-data
  request; the refund and manual-recovery paths, the order-time check and
  the taker swap file covered by the mechanical lists only. Second pass: the
  full added ranges read again and compared at both rows (mechanical search
  over 160 source-file instances across the two rows; six files read at
  `v2.6.0-beta`, row-to-row difference for `v3.0.0-beta`). Method: reading
  at the tabled states; mechanical comparison against a compound-identifier
  list and a word 4-gram list of comment and string-literal text from the
  compared files at both rows; search for every backticked token, each match
  judged forced or free; scan for identifier-shaped words outside backticks;
  row-to-row difference; the additions embed no code blocks, so the
  repository's clean-room gate tool was not applicable. The comparison
  concerns expression; it does not attest the accuracy of the statements.
- *Pointer added 2026-11-22, KDF Spec Reader, round 0.5.0-23 -- the pointer
  after R18.11.14.* It names chapter 51 §51.6E (R88, R91) and summarizes
  what those rules record; its reference content is that of its target and
  is judged with it. **KDF Dirty Gate: PASS on 2026-11-22, measure 0.03, no
  findings**, as recorded in chapter 51 §51.16. No cleared sentence was
  edited.
- *Status note added 2026-11-22, clean side.* The status note under the
  availability note at the head of this chapter, on a saved Tendermint
  order being kept, records this repository's own behavior and the
  maintainer's decision of 2026-11-22 on stored orders of untradable
  coins. It was written by a context that never read the forbidden
  corpus, takes no forbidden-class input and needs no Dirty Gate pass.
- *Status note added 2026-11-22, clean side (PR #493).* The status note
  after R18.11.19, on the claim lookup that the spend search and the claim
  polling share, records this repository's own behavior. It was written by
  a context that never read the forbidden corpus, takes no forbidden-class
  input and needs no Dirty Gate pass.
- *Added 2026-12-26, KDF Spec Reader, for the 0.7.0 Tendermint swaps-on
  work -- §18.11.21 (R18.11.59 -- R18.11.73, D18.11.13, T18.11.17 --
  T18.11.21), the correction note after R18.11.69, the pointer after
  D18.11.3, and the pointer after R13 in Chapter 13 §13.5.* Distilled under
  the two-team procedure of chapter 01 §1.4A from the rows `v2.6.0-beta`,
  `v3.0.0-beta` and `dev (as of 2026-03-27)`, read read-only, for the
  swap-start dispatch between the legacy and version-two machines, the
  family's version-two operation sets, the legacy restart path, the refund
  and claim stages, manual recovery, the transaction identifier and
  swap-error payload of the saved record, the trade-fee descriptors of a
  token, and the balance checks of swap start, order placement,
  `trade_preimage`, `max_maker_vol` and `max_taker_vol`; and from the rows
  `main (as of 2026-10-07)`, `feat/tron-swap-support (as of 2026-04-23)`
  and `feat/tron-gasfree (as of 2026-05-04)`, compared with `v3.0.0-beta`
  by a row-to-row difference only. No untabled state was read and no row
  was added to chapter 02 §2.15A. Behavior and public wire shape only; no
  private identifier, function body, helper decomposition, error, log,
  comment or test text was reproduced. The expiry-block ordering of
  R18.11.66 is a public-module fact owed a check (T18.11.19). The *Our
  side* note and the file names in it rest on this repository's own tree.
  *Dirty Gate clearance (chapter 01 T1, R40).* **KDF Dirty Gate: PASS on
  2026-12-26, measure 0.03 on the discretionary-expression basis of
  chapter 01 R35, no leaks; the reference-state check of chapter 02 R13
  found every named state tabled and compared at its row's identifier.**
  The pass covered §18.11.21, the correction note after R18.11.69, the
  pointer after D18.11.3, and the pointer after R13 in Chapter 13 §13.5.
  *Extent:* the Tendermint coin's and token's swap operations: the choice
  at swap start between the legacy and the version-two machines, the
  version-two operation sets, the legacy restart, the refund, claim and
  manual-recovery paths, the transaction identifiers and event payloads
  of the saved record, the trade-fee descriptors of a token, and the
  balance and volume checks; compared at `v2.6.0-beta` and `v3.0.0-beta`,
  with `dev (as of 2026-03-27)` confirmed tree-identical to `v3.0.0-beta`,
  and `main (as of 2026-10-07)`, `feat/tron-swap-support (as of
  2026-04-23)` and `feat/tron-gasfree (as of 2026-05-04)` compared by
  difference against `v3.0.0-beta` only; about seven source files read and
  three row-to-row differences. *Method:* reading at the tabled states,
  read-only inspection of the objects and differences of the historical
  record, and a forced-versus-free judgment of every backticked token; the
  additions embed no code blocks, so the repository's clean-room gate tool
  was not applicable. *Measure:* 0.03 on the R35 basis. The comparison
  concerns expression; it does not attest the accuracy of the statements.
- *Added 2026-12-28, KDF Spec Reader, for step S1 of the 0.7.0 Tendermint
  swaps-on work -- §18.11.22 (R18.11.74 -- R18.11.85, T18.11.22 --
  T18.11.27), the pointer after D18.11.2 and the pointer after D18.11.4.*
  Distilled under the two-team procedure of chapter 01 §1.4A from the rows
  `v2.6.0-beta`, `v3.0.0-beta` and `dev (as of 2026-03-27)`, read
  read-only, for the lock duration of a pair with a Tendermint coin, the
  block lock of both payments, the payment validation, the protocol
  information in the match messages and at swap start, the swap-start
  choice of the legacy machines, and the broadcast of a finished swap's
  record; and from the row `main (as of 2026-10-07)`, compared with
  `v3.0.0-beta` by a row-to-row difference only. No untabled state was read
  and no row was added to chapter 02 §2.15A. Behavior and public wire shape
  only; no private identifier, function body, helper decomposition, error,
  log, comment or test text was reproduced. R18.11.79 -- R18.11.85 are
  Reloaded-original and implement D18.11.1, D18.11.2 and D18.11.4; they were
  written by this dirty-side author and travel with the subsection through
  the gate. The *Our side* note rests on this repository's own tree.
  *Dirty Gate clearance (chapter 01 T1, R40).* **KDF Dirty Gate: PASS on
  2026-12-28, measure 0.03, no leaks.** The pass covered §18.11.22, the
  pointer after D18.11.2 and the pointer after D18.11.4; its extent, method
  and measure are recorded in the status block of §18.11.22. Edits made
  after the pass on 2026-12-28 are listed in that status block and passed
  the KDF Dirty Gate delta check on 2026-12-28, measure 0.00.
- *Status notes added 2027-01-01 and 2027-01-02, clean side (steps S3 and
  S5 of the 0.7.0 Tendermint swaps-on work).* The status notes of
  2027-01-01 after D18.11.11 (how this project reads the answer of the HTLC
  query) and after D18.11.12 (the result code of the fee transaction) and
  the status note of 2027-01-02 after D18.11.13 (saved records of a
  reference node) record the maintainer's decisions of
  2026-12-26 and 2027-01-02 and this repository's own behavior. The not-found answer of
  the HTLC query rests on the public interfaces of the two HTLC modules
  and of the Cosmos SDK (permitted-input class R4). They were written by a
  context that never read the forbidden corpus, take no forbidden-class
  input and need no Dirty Gate pass. No cleared sentence was edited.

---

## 18.11 Swap behavior of the reference

> **Provenance status: passed the KDF Dirty Gate on 2026-11-08, measure
> 0.05** (attestation in the provenance footer above). This
> section was written by the dirty-side specification author on
> 2026-11-08 (Spec Reader round 0.4.0-7) from the reference designations
> `v2.6.0-beta` and `v3.0.0-beta`, from the public Cosmos SDK and
> irismod HTLC module specifications, and from this repository's own
> tree. It answers the
> open questions of the project's Tendermint swap analysis (time lock,
> fee and gas, HTLC id and hash lock, refund recognition, confirmations
> and claim polling, fee validation, IBC denoms and dialect refusal,
> watchers, designation differences). Rules are numbered R18.11.x;
> maintainer decisions D18.11.x.

The two designations behave identically for everything in this section
(§18.11.9). The behavior below is the behavior of a reference node on
netid 8762 and on netid 6133 alike; nothing in it is network-dependent.

### 18.11.1 Time lock of the create-HTLC message

The on-chain HTLC module (public irismod `x/htlc` and its Nucleus
derivative) expresses the lock as a **number of blocks**: the module
records `expiration_height = inclusion height + time_lock` and refunds
the HTLC automatically in the block that reaches that height. The
`timestamp` field is not a lock parameter: when it is non-zero the module
derives the hash lock from the secret *and* the timestamp; when it is
zero the hash lock is the plain SHA-256 of the secret. The module accepts
`time_lock` only in the closed interval 50 to 34,560 blocks.

- **R18.11.1.** *Unit and derivation.* The `time_lock` field of a
  create-HTLC message MUST be a block count derived from the swap's
  negotiated payment lock duration in seconds (the "lock duration" of
  [Chapter 51 R10](51-legacy-v1-swap-state-machine.md), *not* the
  maker-side multiplied locktime) as the integer quotient of that
  duration by the coin's configured `avg_blocktime` (coins-file field,
  whole seconds, required for activation), then clamped into the module's
  interval [50, 34560]. The same formula applies to the maker payment and
  the taker payment: both reference sides pass the *base* lock duration.

> **As-built note (2026-11-08, clean side, PR #299).** `TendermintConf`
> refuses an `avg_blocktime` of 0 at activation with the existing
> `TendermintInitError` shape, naming the key; the block-count division
> keeps a divisor of at least 1 regardless.
- **R18.11.2.** *Timestamp.* The `timestamp` field MUST be zero, so that
  the hash lock is the plain 32-byte SHA-256 of the swap secret
  ([Chapter 51 R72](51-legacy-v1-swap-state-machine.md): a Tendermint
  coin on either side forces the 32-byte algorithm).
- **R18.11.3.** *Hash lock encoding.* `hash_lock` MUST be the
  hex encoding of the 32-byte secret hash; the reference emits lower-case
  hex and compares hash locks case-insensitively, while HTLC ids are
  upper-case hex. An implementation MUST accept either case of a hash
  lock on input.
- **R18.11.4.** *Other create fields.* `sender` is the payer's own bech32
  account; `to` is the bech32 account derived from the counterparty's
  HTLC public key (`dhash160`, §18.2.2) with the coin's own prefix;
  `amount` is exactly one `{denom, amount}` coin in base units of the
  payment denom (platform denom for the platform coin, the token's denom
  for a token); the Iris-only fields `receiver_on_other_chain` and
  `sender_on_other_chain` are empty strings and `transfer` is `false`.
  The transaction memo is empty.
- **R18.11.5.** *Counterparty lock validation (receiving side).* The
  receiving side MUST decode the counterparty's create-HTLC message
  (exactly one message in the transaction body, of the dialect the coin's
  account prefix selects) and MUST require it to be *field-for-field
  equal* to the message it would itself have built from the swap
  parameters: sender = counterparty's derived account, `to` = own
  account, the single expected coin, the hex secret hash, `timestamp` 0,
  and `time_lock` recomputed by R18.11.1 from the same base lock
  duration. It MUST then fetch the transaction from a node by its hash
  (SHA-256 of the raw transaction bytes, upper-case hex), require the
  node's copy to equal the supplied bytes, query the HTLC by its id
  (§18.11.3) and require the module state `Open`. Any other state is the
  distinct unexpected-payment-state validation error.

> **Upstream divergence (informative).** The validation of R18.11.5 is an
> equality check, not a sufficiency check: a counterparty's lock is
> accepted only when it equals the receiver's own estimate, which couples
> the two peers to the same `avg_blocktime` value and the same clamping.
> Two peers whose coins files disagree on `avg_blocktime` for the same
> chain cannot swap with each other. The reference does not check that
> the lock is *long enough* for the swap in any other way.

> **Code-quality finding (informative; trigger: contradiction between two
> things read side by side).** The reference derives the *maker* payment's
> block lock from the base lock duration (R18.11.1), while the swap
> machine fixes the maker payment's locktime at start time plus the lock
> duration scaled by the maker-locktime multiplier (default two; Chapter
> 51 R10/R22/R25 call this asymmetry the protocol's safety margin). For a
> Tendermint maker payment the on-chain expiry therefore falls at roughly
> *half* the time the machine assumes, at about the same moment the
> taker's payment on the other chain becomes refundable. The maker, who
> knows the secret, can wait for its own HTLC to auto-refund and then
> claim the taker's payment; the machine's refund deadlines (Chapter 51
> R18) do not protect against this because they are computed from the
> doubled locktime. Proposed fix (decision D18.11.1): derive the maker
> payment's block lock from the *multiplied* maker locktime, and make the
> taker's validation of a maker payment require at least that; this
> breaks message equality with a reference counterparty and so must be
> paired with the compatibility decision below.

- **D18.11.1 (maintainer decision).** Interoperability versus safety for
  the maker lock: (a) reproduce R18.11.1 exactly so that a reference
  counterparty's equality check passes, accepting the halved maker
  margin on Tendermint maker payments; (b) use the multiplied maker
  locktime for our own maker payments and require a minimum relative
  lock when validating, giving up swaps with reference makers/takers on
  the affected leg; (c) a negotiated or network-conditional choice.
  Chapter 51 R10 and the 8762 contract (`AGENTS.md` §3) favor (a) for
  netid 8762 unless the maintainer accepts the incompatibility.
- **D18.11.2 (maintainer decision).** Whether validation should tolerate
  a lock *longer* than the receiver's estimate (a sufficiency check in
  addition to, or instead of, equality), which the reference does not do.
  *Decided 2026-11-09, together with D18.11.1: the maintainer's decision,
  option (c), asymmetric.* Two Reloaded nodes that both declare a
  Tendermint lock capability in their protocol information use the
  multiplied maker lock. The receiving side then requires a lock of at
  least the expected value. Toward a counterparty without that
  capability, in either role, the reference derivation of R18.11.1 and
  the equality check of R18.11.5 apply, with no decline and no switch.
  The choice is made per swap when the match is made, and the saved swap
  keeps it. *Not implemented yet: a later change implements it, and its
  rule lands with that change.*

> **Pointer (2026-12-28, KDF Spec Reader; passed the KDF Dirty Gate on
> 2026-12-28, measure 0.03, attestation in §18.11.22).** The seconds
> figure behind R18.11.1 at the reference, the complete list of checks
> behind R18.11.5, and a precision on the hash-lock comparison of R18.11.3
> are in §18.11.22 (R18.11.74 -- R18.11.76 and the precision note after
> R18.11.76). The rules that implement D18.11.1 and D18.11.2 are
> R18.11.79 -- R18.11.85 there. No sentence of this section is changed.

### 18.11.2 Fee and gas for create, claim and the dex fee

- **R18.11.6.** *Simulation-based fee.* Before broadcasting a create,
  claim or fee-send transaction the sender MUST simulate the signed
  transaction through the Cosmos tx service's simulate query
  (`/cosmos.tx.v1beta1.Service/Simulate`) with a zero fee and the fixed
  gas limit of R18.11.7, and MUST set the fee amount to
  `ceil(gas_used × 1.5 × gas_price)` in base units of the **platform
  denom**, where `gas_price` is the coin's configured gas price or 0.25
  when the configuration omits it. A simulation rejected for an account
  sequence mismatch MUST be retried with the sequence the node reports;
  any other non-zero simulation code is a fee-estimation failure.
- **R18.11.7.** *Gas limit.* Every swap transaction (create, claim, fee
  send) carries the fixed gas limit 125,000 gas units. The figure 150,000
  is the gas limit of an IBC `MsgTransfer` withdrawal (§18.4) and plays
  no role in swaps. Both are gas units; neither is a nanosecond value.
- **R18.11.8.** *Height timeout.* Every swap transaction MUST carry a
  body `timeout_height` of the current chain height plus 100 blocks.
- **R18.11.9.** *External signer fallback.* When the coin has no local
  private key (external signing session), the fee MUST be computed from a
  fixed assumed gas usage of 50,000 instead of a simulation:
  `ceil(50,000 × 1.5 × gas_price)`.
- **R18.11.10.** *Trade-fee preimages.* The sender-side trade fee MUST be
  estimated by simulating a create-HTLC to the fee-address account for the
  requested amount with a fresh random 32-byte hash lock and a 1,750-block
  lock; the receiver-side trade fee MUST reuse the same simulation (the
  reference treats claim and create cost as equal because a claim cannot
  be simulated before the HTLC exists); the fee-to-send-the-dex-fee MUST
  be estimated by simulating a bank send of the fee amount to the
  fee-address account. All three report `paid_from_trading_vol = false`.
  The amount does not influence the fee, so the generic trade-fee query
  uses the minimum transaction amount.
- **R18.11.11.** *Tokens pay in the platform denom.* A token's HTLC and
  fee-send transactions carry the token denom in the message amount and
  the platform denom in the fee; a token's receiver-side trade fee is the
  platform coin's.

> **Code-quality finding (informative; trigger: apparent with little
> extra effort).** For a token, the reference labels the sender-side
> trade fee and the fee-to-send-the-dex-fee with the *token's* ticker
> although the amount is paid in the platform denom (and, in the second
> case, converts the base-unit figure with the token's decimals). The
> swap machine reserves and checks balances by that label, so a token
> taker's platform-coin fee is checked against the token balance. The
> receiver-side fee is labeled with the platform coin, as its own comment
> says it must be. Proposed fix: label all three with the platform ticker
> and convert with the platform decimals.

> **As-built note (2026-11-08, clean side, PR #299).** The proposed fix is
> applied: for a token, the sender-side trade fee and the
> fee-to-send-the-dex-fee are labeled with the platform ticker and
> converted with the platform decimals. The two `_for_denom` helpers take
> the payment denom and its decimals for the amount only; the fee label
> and decimals are the platform coin's own. The receiver-side fee is
> unchanged.

### 18.11.3 HTLC id, hash lock and the claim

- **R18.11.12.** *HTLC id.* The id under which the module stores an HTLC
  is the upper-case hex SHA-256 of the concatenation: the 32 raw bytes of
  the hash lock, the raw bytes of the sender account, the raw bytes of the
  `to` account, and the ASCII string of the amount in the module's coin
  notation (`<integer amount><denom>`, several coins joined by commas in
  the module's sorted order). This is the public module's own id
  derivation; an implementation MUST reproduce it exactly, because every
  query, claim and spend search addresses the HTLC by this id.
- **R18.11.13.** *Claim message.* A claim MUST carry the claimer's own
  bech32 account as `sender`, the id of R18.11.12 and the 32-byte secret
  hex-encoded. The claimer derives the id from the counterparty's
  create-HTLC transaction (its sender, `to` and amount fields) together
  with the swap's secret hash; it does not trust an id carried in the
  payment. The claim transaction's memo is empty, its fee and gas follow
  §18.11.2.
- **R18.11.14.** *Secret extraction.* The secret is recovered from a
  claim transaction by decoding its first message as the dialect's claim
  message and hex-decoding its `secret` field to exactly 32 bytes.

> **As-built note (2026-11-08, clean side, PR #299).** `extract_secret`
> (coin and token) refuses a secret whose hex decodes to any length other
> than 32 bytes, with an error naming the length.

> **Pointer (2026-11-22, KDF Spec Reader, round 0.5.0-23; gate status as
> chapter 51 §51.6E states).** What the reference does not check around
> R18.11.14, R18.11.16 and R18.11.19 is recorded in
> [chapter 51](51-legacy-v1-swap-state-machine.md) R91: only the first
> message of the spending transaction is read, the secret is not compared
> with the secret hash, and the result code of a claim transaction found by
> the search is not examined. The refund-eligibility answer of the family is
> the wall-clock rule of chapter 51 R88, which agrees with R18.11.15. The
> rules of this section are unchanged.

### 18.11.4 Refund: what the reference does and what it reports

The module refunds an expired HTLC itself; there is no refund message
(§18.3.1).

- **R18.11.15.** *Reference refund outcome (both designations).* The
  reference does **not** declare the Tendermint family auto-refundable to
  the swap machine: both refund methods answer a plain error, the family
  does not override the wall-clock refundability hook, and the machine's
  execute stage therefore waits until the locktime has passed, calls the
  refund method, receives the error and records a *refund-failed* event
  (`MakerPaymentRefundFailed` / `TakerPaymentRefundFailed`, Chapter 51
  R18/R31) even though the funds have returned on chain. Manual recovery
  of such a swap reports the payment as already refunded (R18.11.16) and
  stops. Reloaded MUST NOT copy this outcome; it is the behavior the
  reference exhibits, recorded here so that the field can be read.
- **R18.11.16.** *Refund recognition by query.* The spend search for a
  payment MUST compute the HTLC id (R18.11.12) from the payment
  transaction's create message and the swap secret hash, query the module
  state, and answer: `Open` → no spend; `Completed` → the claim
  transaction found by a transaction search `claim_htlc.id='<id>'`
  (ascending, first result; its absence is an error); `Refunded` → a
  *refunded* result whose transaction is an **empty placeholder** (the
  module records no transaction for an automatic refund). Any other
  state is an error.
- **R18.11.17.** *Reloaded refund path.* Reloaded MUST treat
  the family as auto-refundable in the sense of Chapter 51 R18: the
  execute stage waits for the chain's own refund instead of broadcasting.
  The wait MUST be **height-based**: poll the HTLC state (R18.11.16) and
  finish with `*PaymentRefunded` carrying no transaction identifier when
  the state is `Refunded`; finish as a *spend* if the state turns
  `Completed` meanwhile (the counterparty claimed; the machine's spend
  path applies); and keep polling while the state is `Open`, because the
  module's expiry is `inclusion height + time_lock` and a wall-clock
  estimate from `avg_blocktime` can be early. The wall-clock locktime
  remains the deadline for giving up with a refund-failed event.
- **D18.11.3 (maintainer decision).** Whether the refunded outcome
  should carry an empty placeholder transaction as the reference does
  (which the recovery and history surfaces print as an all-zero hash), a
  synthetic marker naming the HTLC id and the closing block height
  (`closed_block` from the module's HTLC record), or no transaction at
  all (as Chapter 51 R18 already allows for auto-refunding coins).
  *Decided 2026-11-09: the maintainer's decision, option (b), the synthetic
  marker in the swap event.* How a coin's transaction history shows the
  refund is decided with Tendermint history fetching (chapter 36, plan
  item 4). *Not implemented yet: R18.11.17 lands with a later change.*

> **Pointer (2026-12-26, KDF Spec Reader; passed the KDF Dirty Gate on
> 2026-12-26, measure 0.03, attestation in §18.10).**
> The parenthesis of D18.11.3 on how the empty placeholder is printed is
> corrected by the note after R18.11.69: the reference prints the SHA-256
> of the empty byte string, not an all-zero hash, and only in the error
> answer of manual recovery. What a restart and manual recovery record for
> this family, and what the refund-failed event carries, are in §18.11.21
> (R18.11.62 -- R18.11.68). No sentence of D18.11.3 is changed.

> **Status note (2026-12-29, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-29).** *The refund by the chain, as this project
> builds it (step S2 of the plan `tendermint-activation-features`).* These
> points rest on R18.11.12, R18.11.15 -- R18.11.17, D18.11.3, R18.11.62 --
> R18.11.69, R18.11.83, the note on the refund deadline after R18.11.84,
> and Chapter 51 R18, R31, R137 and §51.6M. They take no input from the
> reference. Everything stays behind the Tendermint swap switch. No
> sentence above is changed.
>
> 1. *The expiry height.* The node reads `expiration_height` and
>    `closed_block` from the module's HTLC record, in both dialects, next
>    to the state it reads already (R18.11.16). The expiry height is the
>    one the module records; it is not estimated from `avg_blocktime`.
> 2. *The wait for the chain's refund.* The family is auto-refundable in
>    the sense of Chapter 51 R18 and R31. Where a machine would broadcast
>    the refund of its own payment, it polls the state of its own HTLC
>    instead, at an interval of the coin's `avg_blocktime` and never more
>    often than every five seconds:
>    - `Refunded`: the refund event of item 3, then the events the machine
>      already writes after a successful refund;
>    - `Completed`: the counterparty claimed. A taker finds the maker's
>      claim by the transaction search of R18.11.16 and takes the path it
>      already takes when it finds that claim. When the search finds no
>      claim, the taker reads the secret from the module's HTLC record,
>      which keeps it after a claim in both dialects (public module
>      source; to be confirmed by a required lab row of step S6), and takes
>      the same path with that secret, so it claims the maker payment; a
>      record secret that does not match the swap's secret hash is not
>      used, and the taker then keeps searching and does not write the
>      refund-failed event while the HTLC is `Completed`. The search ends
>      with the refund-failed event, with a text saying that the payment
>      was claimed by the other side and its secret was not read, once
>      the maker payment is refunded or the maker coin's refund gate
>      answers that the maker payment has reached its refund time (by
>      the wall clock for a coin with the default gate). A maker needs no
>      claim transaction, because it knows its own secret: the state alone
>      leads it on (maintainer's decision of 2026-12-29). A maker with a
>      recorded taker payment claims that payment first, and writes the
>      refund-failed event only when the claim fails or is past its
>      deadline; a maker without one writes the refund-failed event at
>      once;
>    - `Open`: it keeps polling.
>
>    The machine gives up only when the chain height is past the expiry
>    height plus ten blocks with the HTLC still `Open`, and never before
>    the refund deadline the machine already has (the payment locktime
>    plus 3,700 seconds). It then writes the refund-failed event, as
>    before. The same
>    rule holds under the base and the multiplied lock choice (R18.11.81),
>    which settles the note on the refund deadline after R18.11.84.
> 3. *The refund event (D18.11.3 option (b)).* `MakerPaymentRefunded` and
>    `TakerPaymentRefunded` carry the identifier of the empty placeholder
>    (an empty `tx_hex`, and as `tx_hash` the SHA-256 of the empty byte
>    string, as the correction note after R18.11.69 gives it) with one
>    more member, `chain_refund`, an object with `htlc_id` (the id of
>    R18.11.12, upper-case hex) and `closed_block` (the module's closing
>    height, a number). The member is written only for a refund by the
>    chain and is optional when read: a record without it reads as
>    before, and a record with a null payload still reads as a refund by
>    the coin itself.
> 4. *Where the refund is shown.* Wherever this node finds a refund by
>    the chain, its text names the HTLC id and the closing height in place
>    of the placeholder's hash: the answer of manual recovery (R18.11.64
>    item 1) and the look of Chapter 51 R137 item 1. The claim until the
>    claim or the refund is in (Chapter 51 §51.6M) treats a `Refunded`
>    state as a final refund, as it already does.
> 5. *Restart and recovery.* A resumed stage that reaches the wait of
>    item 2 reads the state at once, so a swap whose HTLC the chain
>    refunded while the node was off writes the refund event of item 3
>    without waiting for the wall-clock locktime. A taker that waits for
>    the maker's claim and finds its own HTLC `Refunded` goes to that
>    wait at once as well (T18.11.18). Manual recovery of a swap whose
>    record ends with a refund-failed event answers by item 4 and writes
>    nothing to the record (Chapter 51 R108).
> 6. *No claim into the expiry block.* Before it broadcasts a claim of a
>    Tendermint HTLC, in a swap or in manual recovery, the node reads the
>    HTLC's expiry height. When the current chain height plus one is at
>    least the expiry height, it broadcasts nothing, spends no fee, and
>    the claim step fails as a claim the chain refuses does (R18.11.65).
>    For the Iris dialect this rests on the public module source (the
>    module refunds an expired HTLC at the start of the block of its
>    expiry height); the Nucleus dialect is treated the same until the lab
>    row of T18.11.19 shows otherwise.
> 7. *The broadcast and its deadline.* The broadcast of a swap
>    transaction sends nothing once the deadline it is given has passed.
>    A failure that leaves no doubt that no node received the
>    transaction, such as no node to send to or a transaction that cannot
>    be encoded, is a definite failure and is not waited for; this is
>    decided by the kind of the error, not by its text. A transaction
>    whose outcome is unknown after it was sent is waited for until it is
>    included, its delivery fails, or the chain passes its
>    `timeout_height`; the deadline does not cut that wait short, because
>    the transaction can be included until then. When the chain height
>    cannot be read, the wait ends at the time the timeout height is
>    expected to be reached at the coin's `avg_blocktime`, with an error
>    that the outcome is unknown. When the height can be read but does
>    not move, a claim ends its wait with the same error once the height
>    has stayed the same for the time of `TIMEOUT_HEIGHT_DELTA` (100)
>    blocks at the coin's `avg_blocktime`, and the claim's retry sends the
>    same transaction again; the creation of an HTLC keeps waiting through
>    a chain that does not move (maintainer's decision of 2026-12-29).
>    Other transactions of the family, such
>    as staking, are broadcast as before this note (maintainer's decision
>    of 2026-12-29).
> 8. *Records read by other implementations.* A record with
>    `chain_refund` is not guaranteed to load in other implementations;
>    this project's policy requires loading in one direction only (their
>    records in this project).
>
> Tests (Reloaded-original, without a chain unless named):
>
> 1. The HTLC record of each dialect yields its expiry and closing heights.
> 2. Item 2 for each state, for the maker and the taker, under both lock
>    choices: `Refunded` writes the event of item 3; `Completed` takes the
>    claim path; for the taker, a `Completed` state whose claim the
>    search does not find leads to the claim of the maker payment with
>    the secret from the HTLC record, and a record secret that does not
>    match leads to no refund-failed event; `Open` past the expiry height
>    plus ten and past the machine's refund deadline writes the
>    refund-failed event, and not before both; the taker's search for a
>    secret it cannot read ends once the maker payment is refunded or
>    can be; a maker whose taker-payment HTLC is `Completed` finishes
>    with its claim counted as confirmed.
> 3. Item 3: the event round-trips with and without `chain_refund`, and a
>    reference record with a null payload loads as before.
> 4. Item 4: the recovery answer and the look name the HTLC id and the
>    closing height and not the placeholder's hash.
> 5. Item 5: a resumed swap whose HTLC is `Refunded` writes the refund
>    event without waiting for the locktime (T18.11.18).
> 6. Item 6: no broadcast at the current height plus one equal to the
>    expiry height, a broadcast one block earlier; the lab row of
>    T18.11.19 for both dialects.
> 7. Item 7: no send after the deadline; a sent transaction is waited for
>    up to its timeout height; a failure with no node to send to is not
>    waited for; the wait ends when the height cannot be read; with a
>    height that does not move, a claim ends its wait after the time of
>    100 blocks and its retry sends the same bytes, and an HTLC creation
>    keeps waiting; a staking broadcast behaves as before.
>
> **As built (2026-12-29; PR #761).** The node carries the refund by the
> chain inside the Tendermint transaction value: the placeholder is the
> default raw transaction plus the optional `chain_refund` member, so every
> consumer of a found refund keeps working and the text sites read the
> member. The refund event identifier gained the optional `chain_refund`
> member (`htlc_id`, `closed_block`), written only for a refund by the
> chain. The wait of item 2 is a provided capability of the swap trait
> (off by default, on for the Tendermint coin and its tokens), so other
> families are unchanged. For the maker, a `Completed` state found while
> waiting, with or without the claim transaction found, leads to the claim
> of a recorded taker payment under the guard of item 6; the refund-failed
> event, with a text saying that the payment was claimed by the other
> side, follows only when there is no recorded taker payment or its claim
> fails. A broadcast failure has a kind set where it arises: not sent (the
> bytes do not encode, or no node client), refused (a failed check or
> delivery), a sequence mismatch, or unknown (the node call failed after
> the send was tried). Only the HTLC creation and claim sends of a swap
> check their deadline and wait for an unknown outcome as item 7 says;
> every other broadcast of the family, staking included, behaves as before.
> The claim guard of item 6 refuses when the HTLC record cannot be read or
> is missing. A swap send carries its kind, a claim or another send; only a
> claim measures the time since the read height last rose, and its retry
> signs again, which at an unmoved height and an unchanged account
> sequence gives the same bytes. When the HTLC record is `Completed` and
> the search finds no claim, the coin builds a stand-in claim that carries
> only the record's secret, after checking it against the secret hash; it
> is never broadcast, every reader of a found claim reads the secret from
> it, and a record keeps for it the empty placeholder identifier of item 3
> without the `chain_refund` member. The stand-in is final: a maker that
> finds one for the taker payment counts its claim as confirmed without
> a confirmation read, in the swap and in recovery, and logs name it as
> read from the HTLC record, not by a hash. Until the stand-in or the
> claim is found, the taker's refund look keeps waiting and its
> undetermined-look cap does not end the step; that search ends once
> the maker coin's refund gate answers that the maker payment has
> reached its refund time, or the maker payment is refunded. Rebuilding a taker record from a maker record
> takes the maker's own secret where the identifier is that placeholder.
> The lab rows of T18.11.19 are not part of this change.

> **Status note (2026-12-30, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-29 and 2026-12-30; plan `claim-care-by-chain-time`,
> decision 7, step A1).** *The refund gate of a Tendermint HTLC reads the
> HTLC.* No sentence above is changed.
>
> 1. *The method.* The swap trait gets a provided method,
>    `can_refund_htlc_of_payment`, that is given the payment's bytes, the
>    secret hash and the lock time. Its default answers as `can_refund_htlc`
>    with that lock time, so every other family is unchanged.
> 2. *The Tendermint answer.* The coin reads the HTLC from the module and
>    answers by its state:
>    - `Refunded`: can refund now; the chain has made the refund;
>    - `Completed`: never can refund now; it waits the cap of 3,600 s;
>    - `Open`: can refund now when the current height plus one is at least
>      the expiry height, the threshold of the claim guard of item 6 of the
>      note of 2026-12-29. Below it, it waits the blocks left times the
>      coin's `avg_blocktime` (at least 1 s), rounded up, from 1 s to
>      3,600 s;
>    - an HTLC, a height or a state that cannot be read: not yet, with the
>      poll interval of the auto-refund wait.
>
>    A token asks its platform coin.
> 3. *Who asks it.* The legacy claim care of both roles asks it about the
>    counterparty's payment (ch.51, status note of 2026-12-30 at the end of
>    §51.6M, item 4). So does the end of the taker's search in the As-built
>    note above ("once the maker coin's refund gate answers that the maker
>    payment has reached its refund time"), which is otherwise unchanged
>    here. The refund steps of both legacy roles, the version-two swaps and
>    the watcher keep `can_refund_htlc`.
>
> The reference was not checked for this note. Built in PR #782.

### 18.11.5 Confirmations, reorgs and claim polling

- **R18.11.18.** *Confirmation rule.* A Tendermint coin and token report
  zero required confirmations and no notarization requirement, and ignore
  attempts to set either. Waiting for a payment's confirmation MUST poll
  the tx service (`/cosmos.tx.v1beta1.Service/GetTx`) by the transaction
  hash (SHA-256 of the raw bytes, upper-case hex) at the machine's
  check interval (Chapter 51: 15 seconds) until the deadline; a found
  transaction with result code 0 is confirmed; a found transaction with a
  non-zero code is a definitive failure; an absent transaction is not yet
  confirmed. No block-depth or reorg handling exists: Tendermint
  consensus gives instant finality, so inclusion is final.
- **R18.11.19.** *Claim polling.* Waiting for a payment to be spent MUST
  derive the HTLC id from the payment's create message and the swap
  secret hash and repeat the transaction search `claim_htlc.id='<id>'`
  (ascending, one result) every 5 seconds until a claim is found or the
  deadline passes; the found claim is returned re-encoded as a raw
  transaction (body, auth info, signatures).

> **Reloaded status note (2026-11-22, Reloaded-original; informative; PR
> #493).** The spend search of R18.11.16 and the claim polling of
> R18.11.19 share one lookup. It runs the same transaction search,
> ascending, 100 results per page, until the results are exhausted or 10
> pages have been read, and takes the oldest result whose result code is 0
> and one of whose messages has the claim message type of the coin's
> dialect and the id of this HTLC (compared without regard to letter
> case). Other results are skipped. When none passes, the search answers
> that the claim was not found and the polling continues until its
> deadline. Chapter 51 R91 records that the reference takes the first
> result. No message or transaction a peer sees changes.

### 18.11.6 Dex-fee transaction, its validation, and "my payment sent"

- **R18.11.20.** *Fee transaction.* The taker fee is a bank `MsgSend` of
  the fee amount to the fee address (bech32 of the dex pubkey hash with
  the coin's prefix) for the standard descriptor, or a `MsgMultiSend`
  with one input (sender, fee + burn) and two outputs (fee address with
  the fee amount, then burn address — bech32 of the burn pubkey hash —
  with the burn amount) for the burn descriptor (§18.5.1). Its memo MUST
  be the swap uuid in hyphenated textual form. Fee and gas follow
  §18.11.2. The broadcast is bounded by the fee-send deadline passed in
  by the machine.
- **R18.11.21.** *Fee validation.* The maker MUST decode the fee
  transaction body and require: exactly one message; for the standard
  descriptor a `MsgSend` whose recipient is the fee address, whose amount
  list has exactly one coin equal (denom and decimal string) to the
  expected fee in base units, and whose sender is the taker's derived
  account; for the burn descriptor a `MsgMultiSend` with exactly two
  outputs — the first to the fee address with exactly one coin equal to
  the fee, the second to the burn address with exactly one coin equal to
  the burn amount — and exactly one input whose address is the taker's
  derived account. The memo MUST equal the swap uuid. The maker MUST then
  fetch the transaction by hash from a node and require byte equality
  with the supplied transaction. A no-fee descriptor is rejected on both
  the sending and the validating side (see the §18.5.1 finding).

> **As-built note (2026-11-08, clean side, PR #299).** The validation
> also requires the message type URL of the form (`MsgSend` or
> `MsgMultiSend`). The node's copy is fetched with the tx-service
> `GetTx` query that the confirmation wait uses; its decoded transaction
> is re-encoded to the raw form for the byte comparison. The maker's fee
> validation repeats on any error, up to three more times 10 seconds
> apart, so a transaction the node has not indexed yet is retried.
- **R18.11.22.** *My-payment-sent check.* To find its own payment after a
  restart the sender MUST compute the HTLC id from its own account, the
  counterparty account derived from the counterparty pubkey, the single
  expected coin and the secret hash (R18.11.12), query the module: no
  HTLC → not sent; state `Open`, `Completed` or `Refunded` → search
  `create_htlc.id='<id>'` (descending, one result), fail if that
  transaction's result code is non-zero, decode its create message and
  accept it when its hash lock equals the module's recorded hash lock
  case-insensitively. Amount and counterparty therefore participate
  through the id.

> **As-built note (2026-11-08, clean side, PR #299).** The swap machine
> asks the new provided trait method `check_if_my_payment_sent_for_amount`
> (same arguments plus the payment amount, default: the old method), at
> its four call sites with the amount the payment send uses. The
> Tendermint coin and token override it with the id-first lookup (the
> token with its own denom and decimals, the platform's account and node)
> and answer an error from the old method, which carries no amount.

### 18.11.7 Dialects, IBC denominations and chains without an HTLC module

- **R18.11.23.** *Dialect selection and refusal.* The HTLC dialect is
  selected by the coin's bech32 account prefix: `iaa` → Iris
  (`irismod.htlc`), `nuc` → Nucleus (`nucleus.htlc`). For any other
  prefix the create, claim, validate, query and search operations fail
  with an unsupported-account-type error at the moment they are
  attempted. The reference performs **no** refusal at
  order or negotiation time in its default build: its counterparty
  protocol-info check always accepts and its protocol-info payload is
  empty; the operative guard for chains without the module (ATOM, OSMO)
  is the coins-file `wallet_only` flag. Reloaded SHOULD refuse such
  coins at order time (Chapter 60 refusal contract) rather than at
  payment time.

> **As-built note (2026-11-08, clean side, PR #299).** A coin or token
> whose account prefix selects no dialect (a token uses its platform
> coin's prefix) reports `wallet_only` true in addition to the build
> switch and the coins-file flag, so the existing order refusal applies.
> Chapter 60 R60.2.3 asks for an orderly error for a coin that cannot
> trade, which that refusal is; it needs no other shape.

- **R18.11.23a.** *A coin without a local key is refused at order time
  (Reloaded-original).* A Tendermint coin whose activation policy holds no
  private key that this node signs with, and every token on such a coin (a
  token uses its platform coin's policy), SHALL be refused at order
  placement with the same refusal as R18.11.23: the coin reports
  `wallet_only` true. The refusal is unconditional; no switch turns it off.
  A swap that has already started never asks. The reference has no such
  rule. The legacy swap path takes the HTLC public key from the key the coin
  signs with, and for a coin that has none it falls back to this node's own
  persistent public key without an error, so a counterparty would lock its
  payment to an account derived from that key, which the coin cannot sign
  for, and this node's own payment would fail later at broadcast. Refusing
  at order time keeps that public key from ever being announced. No such
  policy can be built at runtime today (the activation builds a software-key
  policy under an iguana login and under an HD login, both with a local
  key); the rule is in place so that a later activation mode that holds no
  local key (a public-key, hardware or external-signer policy) cannot enable
  Tendermint swaps by accident. It extends R18.11.23's refusal contract
  (Chapter 60 R60.2.3) and is independent of the account-prefix test of
  R18.11.23.

> **As-built note (PR #319).** `tendermint_wallet_only`
> (`mm2src/coins/tendermint/tendermint_types.rs`) takes `has_local_key`,
> which is `true` when the activation policy yields a private key
> (`TendermintActivationPolicy::has_local_key`); `wallet_only()` of the coin
> and of the token passes it (the token passes its platform coin's policy).
> The test `tm_act_the_predicate_is_true_for_each_reason_alone` checks that
> the lack of a local key alone makes the answer wallet-only. The test
> `tm_act_a_coin_and_token_without_a_local_key_are_wallet_only` builds the
> one policy without a local key that exists (the hardware-wallet policy)
> for a coin and a token and checks that both are wallet-only, and that a
> coin and a token with a key are not made wallet-only by this term.

- **R18.11.24.** *IBC denominations.* A token whose denom is an IBC
  voucher (`ibc/<HASH>`) or a CW20 denom is swapped exactly like a native
  token: the denom appears in the HTLC amount coin; the fee is paid in
  the platform denom (R18.11.11). No denom translation occurs.
- **R18.11.25.** *IBC-routed swaps do not exist at either designation.*
  The IBC swap-routing capability of §18.7.5 is compiled out of both
  designations' default builds (the feature is not a default feature of
  any crate), and even when enabled its swap-start hooks are unfinished:
  the two match-connection paths that would cross-check the routing
  channel stop unconditionally. The only live pieces are the order-time
  minimum-balance check and the channel id carried in order metadata.
  Reloaded MUST NOT advertise or accept an IBC-routed swap.

> **As-built note (2026-11-08, clean side, PR #299).** With the feature
> `ibc-routing-for-swaps` on, its only hook is the order-time
> minimum-balance check, which neither advertises a route nor accepts a
> request. The coin and token advertise empty protocol information, and
> their acceptance check now also declines a counterparty's non-empty
> protocol information (where a routing channel would travel), with or
> without the feature.

### 18.11.8 Watchers

- **R18.11.26.** The Tendermint coin and token do not override the
  watcher-support hook, so the family answers *not supported*; every
  watcher branch of the taker machine (Chapter 09, Chapter 51) is skipped
  when either side of a swap is a Tendermint coin. This is an opt-out at
  both designations and in reloaded; §18.3.1's trait-shape remark that
  the family's watcher trait is empty remains accurate.

### 18.11.9 Designations and the baseline anchor

- **R18.11.27.** *Designation agreement.* `v2.6.0-beta` and `v3.0.0-beta`
  agree on every rule of this section. The reference's Tendermint module
  differs between the two only in: a saturating subtraction replacing an
  equivalent checked-subtraction-with-default when computing broadcast
  deadlines; the secret-extraction trait method losing a watcher-reward
  parameter the family never used; and test fixtures. The `dev (as of
  2026-03-27)` state is identical to `v3.0.0-beta` for the module.
- **R18.11.28.** *Burn flag.* At both designations the family reports
  that the dex fee should not be burned (Chapter 16 table), with a code
  comment deferring the burn to a future negotiation version; a reference
  Tendermint taker therefore always sends the standard fee form while
  still being able to validate the burn form it receives.
- *Baseline anchor.* The baseline tree has no Tendermint support (§18.9);
  every rule here is post-anchor behavior distilled through the two-team
  procedure.

> **Code-quality finding (informative; trigger: apparent with little
> extra effort).** The reference's broadcast helper shortens the deadline
> it is given by five seconds with an unchecked duration subtraction. A
> claim attempted when fewer than five seconds remain before the lock, or
> after it (the machine passes the remaining lock time, saturating at
> zero), or a fee send with an already-passed deadline, overflows that
> subtraction and aborts the swap task. Proposed fix: saturate the
> subtraction (or treat a deadline under five seconds as expired).

### 18.11.10 Our side (informative, from this repository's tree)

Checked against the present working tree on 2026-11-08: the HTLC id
derivation, the create message shape (timestamp 0, block lock clamped
to [50, 34560]), the spend search by module state with an empty
placeholder for `Refunded`, the 5-second claim poll, the confirmation
wait by transaction status, zero required confirmations and the dialect
selection by prefix already match R18.11.1–R18.11.4, R18.11.12–R18.11.14,
R18.11.16, R18.11.18–R18.11.19 and R18.11.23. Differences to close before
swaps return:

- the lock duration passed to the create message is derived from the
  absolute locktime minus the current time (so the maker payment gets the
  multiplied duration — safer, but not equal to a reference
  counterparty's recomputation; D18.11.1);
- payment validation checks hash lock, sender, receiver and amount but
  neither `time_lock`, `timestamp`, node byte-equality nor the `Open`
  state (R18.11.5);
- burn-form fee validation checked only the sender and the first output's
  address, not the amounts, the burn output or the message/output counts
  (R18.11.21): closed (PR #299);
- the my-payment-sent check searched the sender's recent create
  transactions and matched the hash lock only (R18.11.22): closed
  (PR #299);
- the refund methods answer an error and the machine records a
  refund-failed event — the same outcome as the reference, R18.11.15,
  which R18.11.17 replaces;
- the broadcast helper ignores the deadline it is given (no five-second
  overflow, but also no bounded wait);
- tokens' trade-fee labels followed the reference (finding in §18.11.2):
  closed (PR #299).

### 18.11.11 Verification notes

- The lock interval [50, 34560] blocks, the `expiration_height`
  semantics, the id derivation and the hash-lock-with-timestamp rule are
  public irismod `x/htlc` module facts; verify them against the module's
  published source and its `HTLC` proto (`expiration_height`,
  `closed_block`, `state`), not against the reference.
- `v2.6.0-beta` versus `v3.0.0-beta` agreement was established by a
  read-only diff of the reference's Tendermint module between the two
  tags (both tabled in chapter 02 §2.15A); no untabled state was read.
- Live checks for the lab: a 50-block HTLC on the Iris testnet
  (`nyancat-9`) refunds in about four minutes; the module returns state
  `Refunded` with no transaction, which is what R18.11.16/R18.11.17 rely
  on.

### 18.11.12 Protocol information of the Tendermint family

> **Clearance (chapter 01 R40) — passed the KDF Dirty Gate on 2026-11-10,
> measure 0.03 (attestation in §18.10).**
> This subsection was written on 2026-11-10 by the KDF Spec Reader (Spec
> Reader round 0.4.0-12) under the two-team procedure of chapter 01 §1.4A,
> from the reference designations `v2.6.0-beta` and `v3.0.0-beta` (both rows
> of chapter 02 §2.15A, read read-only; no untabled state was read) and from
> this repository's own tree. It answers, for the protocol-information bytes
> that every order and both match messages carry per coin ([Chapter
> 59](59-legacy-ordermatch-negotiation.md) R59.4.7 and §59.4A), what the
> reference Tendermint coin and token send, how they judge a counterparty's
> value, who reads the value, and what a value longer than the reference
> expects does. The two designations agree on every rule of this subsection,
> with and without the IBC swap-routing feature of §18.7.5 compiled in
> (R18.11.27 continues to hold).

- **R18.11.29.** *Own protocol information (both designations, both
  builds).* A reference Tendermint coin sends an **empty** byte string as
  its protocol information in every message that carries one (the order
  announcement, `TakerRequest`, `MakerReserved`), in both roles, whatever
  amount the order-match layer passes to it. A Tendermint token sends
  exactly what its platform coin sends, so also an empty string. The value
  is fixed; nothing about it is derived from the coin's configuration,
  denomination, account prefix, chain, or IBC channels. Compiling the IBC
  swap-routing feature in does not change the value.
- **R18.11.30.** *Acceptance check (both designations, both builds).* The
  reference Tendermint coin's and token's acceptance check, the hook the
  order-match layer calls on a `TakerRequest` (R59.4.3) and on a
  `MakerReserved` (R59.3.2), **accepts every counterparty value**: an
  absent value, an empty value, and a non-empty value of any length and
  any content, in both roles. It does **not** decode the bytes, so there
  is no decoding target and no failure arm for undecodable bytes; the
  amount, lock-duration and maker-role inputs of R59.4.5 do not enter
  the answer. The token's check is its platform coin's check. The IBC
  swap-routing feature changes neither hook: with the feature compiled
  in, the check is the same unconditional acceptance.
- **R18.11.31.** *Where the routing channel is, and is not.* With the
  IBC swap-routing feature compiled in, the channel identifier that the
  order-time check of §18.7.5 selects for a chain without an HTLC module
  is kept in a separate per-order metadata member of the node's **own**
  order record, and only there. It is not written into the protocol
  information, and the wire shapes of the order announcement,
  `TakerRequest` and `MakerReserved` carry no member for it: a request or
  reservation received from a peer is given an empty metadata set. The
  channel identifier therefore never reaches a counterparty at either
  designation, and a counterparty's protocol information can never carry
  one. The premise recorded in the as-built note under R18.11.25, that a
  routing channel would travel in non-empty protocol information, does
  not hold at the reference; the note's *behavior* (Reloaded advertises
  empty and declines non-empty) is unaffected and stands as this
  repository's own choice (R18.11.34).
- **R18.11.32.** *No reader derives anything from it (both
  designations).* No reader at the reference derives the displayed
  address, the swap destination or anything else from a Tendermint coin's
  or token's protocol information:
  1. the `orderbook` and `best_orders` responses derive a Tendermint
     entry's `address` as the bech32 account of the order's public key
     under the coin's configured account prefix (a token under its
     platform coin's prefix); the address-format descriptor that the
     generic presentation step decodes from the protocol information
     (R59.4.7 item 5) is passed along but is not used by this family's
     derivation, so the bytes have no effect on the shown address;
  2. the swap destination, the `to` account of a create-HTLC message
     (R18.11.4), is derived from the counterparty's HTLC public key
     exchanged in the negotiation of Chapter 51, never from protocol
     information;
  3. the swap layer has no reader of protocol information at all; the
     order-match layer carries the bytes unchanged in the three messages
     and in the synchronization side channel (Chapter 32 R-W2a) and
     stores them with the order (R59.4A.5, R59.4A.7).
- **R18.11.33.** *Longer bytes are ignored, not rejected and not
  misread.* A reference node at either designation that receives, for a
  Tendermint coin or token, a protocol-information value longer than the
  empty string it expects, in particular a first value followed by an
  additional capability word of Chapter 59 R59.4A.1 or a word standing
  alone, **ignores** it: the acceptance check accepts without reading
  (R18.11.30), the match proceeds, and the order is shown under the
  address derived from the public key (R18.11.32). Nothing in the value
  is interpreted, so nothing can be misread. The only effect of the value
  at the reference is that it is stored and re-sent with the order.

> **Input for Chapter 59 R59.4A.4 (Tendermint row; this note does not
> edit Chapter 59).** The answer R59.4A.4 requires before a further coin
> family opts in is given by R18.11.30 and R18.11.33: at both reference
> release rows a Tendermint coin's and token's longer bytes are accepted
> without being read and have no effect on matching or presentation, so
> the Tendermint family may opt in through this chapter. The row for the
> table of R59.4A.4 has the shape `| <key> | Tendermint coin and token
> (Chapter 18) | This node builds the Tendermint maker payment with the
> multiplied maker lock and requires at least that lock from a capable
> counterparty (D18.11.2, decided 2026-11-09). | Chapter 18 R18.11.x |`,
> where `<key>` and `R18.11.x` are fixed by the rule that implements
> D18.11.2 (that rule lands with its change, as D18.11.2 records). One
> point needs a decision before that rule can be written, because this
> family's first value is empty (R18.11.29): see D18.11.4.

> **Upstream divergence (informative).** At the reference the
> protocol-information surface of this family is inert in both directions:
> empty on the way out, unread on the way in. Reloaded's decline of a
> non-empty value (as-built note under R18.11.25) and its decline of
> every match while Tendermint swaps are switched off in the build are
> Reloaded-original; neither has a counterpart at the reference, and the
> reference performs no order-time or negotiation-time check for this
> family at all (R18.11.23).

- **R18.11.34.** *Our side (binding for the swaps-on work).* Reloaded
  sends an empty value for a Tendermint coin and token (same as
  R18.11.29). Its acceptance check declines a non-empty value and, while
  the build's Tendermint swap switch is off, declines every value. Since
  the reference never sends a non-empty value for this family
  (R18.11.29), the decline of non-empty bytes can only ever reject
  another Reloaded node that sends a capability word; it rejects no
  reference counterparty. When the capability word of D18.11.2 is
  introduced, this check SHALL be replaced by the reading of R59.4A.2 (the
  word is read, unknown keys are ignored, a malformed word declares
  nothing) so that a capable Reloaded counterparty is not declined for
  being capable; until then the present decline stays.
- **D18.11.4 (maintainer decision).** *Layout of a capability word on an
  empty first value.* R59.4A.1 puts the word immediately after the coin's
  first value, and R59.4A.2 reads it by skipping exactly one MessagePack
  value first. For this family the first value is empty (R18.11.29), so a
  word sent under R59.4A.1 would itself be the first MessagePack value
  and R59.4A.2's reader would skip it. The reference accepts any bytes
  (R18.11.33), so interoperability constrains none of the options:
  (a) when a Tendermint coin sends a word, it sends one MessagePack nil
  as its first value, followed by the word; the generic reader of
  R59.4A.2 then applies unchanged, and the first value still decodes as
  nothing a presentation step uses (R18.11.32); (b) a family-specific
  reader that, when the coin's own first value is empty, reads the word
  at the start of the value; (c) a Chapter 59 amendment that lets
  R59.4A.2 treat a value consisting of a single map with string keys as
  the word when the coin's first value is empty. Option (a) keeps the
  Chapter 59 rule single-shaped and is recommended; it requires a
  one-sentence addition to R59.4A.1 naming the empty-first-value case.
  The key name goes into the R59.4A.4 table with the rule that implements
  D18.11.2.

  > **Pointer (2026-12-28, KDF Spec Reader; passed the KDF Dirty Gate on
  > 2026-12-28, measure 0.03, attestation in §18.11.22).** Decided
  > 2026-12-26 by the maintainer: option (a), as the plan of the Tendermint
  > swaps-on work records. The key, its bytes, the acceptance check that
  > replaces the decline of R18.11.34, and the row for the R59.4A.4 table
  > are in §18.11.22 (R18.11.79, R18.11.80 and the input note for Chapter
  > 59 there). No sentence of D18.11.4 is changed.

Tests (derivable from the rules above; T18.11.n is new numbering for
this section):

- **T18.11.1.** *Empty value in every form.* For a Tendermint coin and for
  a token on it, the protocol information produced for an order, for a
  `TakerRequest` and for a `MakerReserved`, with and without an amount
  argument, in both roles, is the empty byte string (R18.11.29, until the
  rule implementing D18.11.2 changes it for the word).
- **T18.11.2.** *Presentation ignores the bytes.* An orderbook entry for a
  Tendermint coin or token whose stored protocol information is (i)
  empty, (ii) a well-formed capability word, (iii) arbitrary non-empty
  bytes shows, in `orderbook` and `best_orders`, the same `address`: the
  bech32 account of the order's public key under the coin's account
  prefix (R18.11.32).
- **T18.11.3.** *Lab row against a reference release binary (R6
  observation, black box).* A Reloaded maker order whose Tendermint-side
  protocol information carries a capability word is matched by a
  reference taker (`v2.6.0-beta` on netid 8762 and `v3.0.0-beta` on netid
  6133): the reference sends `TakerConnect`, and its `orderbook` shows the
  order under the Reloaded maker's bech32 account; mirrored for a
  Reloaded taker whose `TakerRequest` carries the word, where the
  reference maker sends `MakerReserved` (R18.11.33). The row needs the
  Tendermint swap switch on and is a swaps-on lab item.

### 18.11.20 Key-less coins in swaps, the own-payment query, burn-form fee validation and the automatic refund in wallet records

> **Clearance (chapter 01 R40) — passed the KDF Dirty Gate on 2026-11-15,
> measure 0.04 (attestation in §18.10).**
> This subsection was written on 2026-11-15 by the KDF Spec Reader (Spec
> Reader round 0.5.0-3) under the two-team procedure of chapter 01 §1.4A,
> from the reference designations `v2.6.0-beta` and `v3.0.0-beta` (both rows
> of chapter 02 §2.15A, read read-only; no untabled state was read), from
> the public Cosmos SDK, irismod and CometBFT interface definitions, and
> from this repository's own tree. The two designations agree on every rule
> of this subsection (R18.11.27 continues to hold). **Numbering:** the
> subsection number 18.11.20, the rules R18.11.50 -- R18.11.58, the
> decisions D18.11.10 -- D18.11.12 and the tests T18.11.10 -- T18.11.16 are
> set well apart from those of §18.11.12 (R18.11.29 -- R18.11.34, D18.11.4,
> T18.11.1 -- T18.11.3) and from the numbers directly after them, which work
> in preparation may take. The subsection **completes** R18.11.9, R18.11.15
> -- R18.11.17, R18.11.20 -- R18.11.22, R18.11.23a and R18.11.28; it adds
> one precision to R18.11.21 (the table of R18.11.56) and restates none of
> the others; the activation side of a coin without a local key, and
> transaction history, are in [Chapter
> 36](36-tendermint-v2-activation-rpcs.md) §36.14.

**Coins without a local key (completes R18.11.9 and R18.11.23a).**

- **R18.11.50.** *Order time and the HTLC key at the reference.* At both
  designations a Tendermint coin activated by public key or through
  WalletConnect (Chapter 36 §36.14.2, §36.14.3) is **not** refused at
  order time for lacking a key. It is wallet-only for the reasons any
  coin is, plus one: the Ledger flag of Chapter 36 R36.14.18. A token is
  wallet-only exactly when its platform coin is; the token's own
  coins-file flag is not read. In the negotiation of
  [Chapter 51](51-legacy-v1-swap-state-machine.md) such a coin announces,
  as its HTLC public key, **the account public key it was activated
  with**: the wallet's key for WalletConnect, the supplied key for the
  public-key form. A counterparty's payment is therefore locked to the
  account the external wallet controls (R18.11.4). No key of the node
  takes part. Watchers stay off for the family (R18.11.26).
- **R18.11.51.** *WalletConnect in a swap at the reference.* Every swap
  transaction of such a coin (the fee send, the HTLC creation, the claim)
  is signed by one `cosmos_signDirect` request to the wallet (Chapter 36
  R36.14.15) and broadcast by the node. A broadcast that a node refuses
  for an account-sequence mismatch is signed again with the corrected
  sequence, which asks the wallet again. The whole send, the wallet's
  approval included, must finish within the deadline the swap machine
  gives the step, less five seconds (the finding at the end of §18.11.9
  on that subtraction applies). The fee is that of R18.11.9. A refusal,
  a missing answer or a lost session fails the send, and the machine
  records the failure event of that step (Chapter 51). A Ledger-backed
  session never gets here: it is wallet-only, and the Amino form it
  would need exists for the bank send only.
- **R18.11.52.** *The public-key form in a swap at the reference.*
  Without the Ledger flag, a coin activated by public key sends each swap
  transaction through the external-data request of
  [Chapter 31](31-central-application-context.md) R19. The node publishes
  a data-needed event of type `TX_HASH:<platform ticker>` (stream category
  `DATA_NEEDED:TX_HASH:<platform ticker>`) whose `data` is the unsigned
  document of Chapter 36 R36.14.17 and whose `timeout_secs` is the step's
  time bound. The client has its own wallet sign and broadcast the
  transaction and answers `send_asked_data` with `{"hash": <transaction
  hash>}`. The node then reads that transaction from a node, once, and
  requires its encoded body to equal the body it asked for. A missing
  answer, a transaction the node cannot find yet, and a body that differs
  each fail the send.

> **Note on R18.11.23a, and our side (informative).** R18.11.23a refuses
> an order for a coin without a local key and says the reference has no
> such rule; R18.11.50 confirms that. Its sentence about a fallback to
> the node's own persistent public key describes **this repository's**
> legacy swap path (`docs/plans/tendermint-activation-features.md`, the
> section on the latent hazard), not the reference: the reference
> announces the account public key and never the node's. The refusal
> itself is unaffected and stays in force for both key-less forms that
> the 0.5.0 cycle builds.

- **D18.11.10 (maintainer decision).** *Swaps for a coin without a local
  key.* (a) Keep R18.11.23a for both key-less forms; they are wallet
  coins. (b) Later, let a WalletConnect coin that is not Ledger-backed
  swap as the reference does, with the account public key as the HTLC
  key (never a key of the node) and signing per R18.11.51; preconditions
  are the body comparison proposed in Chapter 36 §36.14.2 (finding 3)
  and a lab row with a real wallet, because every swap step then waits
  for a person to approve it inside the step's deadline. (c) Also the
  public-key form through R18.11.52, which additionally needs a client
  that implements the exchange. Recommended: (a) for 0.5.0, (b) as a
  plan item of its own, (c) not planned.

  > **Status note (2026-11-16, Reloaded-original).** Decided 2026-11-15:
  > (a). The public-key form is built in 0.5.0 as a watch-only coin
  > (Chapter 36 §36.14.3, as-built note): its orders and those of its tokens
  > are refused as wallet-only with and without the Ledger flag
  > (R18.11.23a), and every swap send, claim and refund call of such a coin
  > is refused with the typed error `PrivKeyNotAllowed::WatchOnlyCoin` before
  > any node is contacted. The reference accepts the orders of a public-key
  > coin without the flag; the refusal is the recorded difference.

**The own-payment check and the query answer (completes R18.11.22).**

- **R18.11.53.** *The code of the query answer is not read.* At both
  designations every reader of the HTLC query (the own-payment check of
  R18.11.22, the spend search of R18.11.16 and the payment validation of
  R18.11.5) takes only the **value bytes** of the node's `abci_query`
  answer and decodes them as the dialect's query response. The answer's
  `code`, `codespace` and `log` are never read. An answer without value
  bytes decodes to "no HTLC record". The reference therefore does **not**
  tell the module's not-found answer from any other non-zero answer:
  every answer without value bytes reads as "no record", whatever its
  code. In the public Cosmos SDK a
  query handler's not-found status surfaces as code 22 of codespace
  `sdk`, an invalid request as code 18 and an unserved path as code 6;
  these figures are public SDK facts, owed a check against the published
  source and a live node (T18.11.16), and are not taken from the
  reference, which reads none of them.
- **R18.11.54.** *What counts as "not sent" and what as an error.* For
  the own-payment check at the reference:

  | Observation | Result |
  | --- | --- |
  | the answer holds no HTLC record, whatever its code (R18.11.53) | **not sent** |
  | a record in state `Open`, `Completed` or `Refunded`, and the creation search of R18.11.22 returns no transaction | **not sent** |
  | a record in one of those states, a creation transaction with result code zero, and its hash lock differs from the recorded one | **not sent** |
  | the same, and the hash locks are equal | sent; that transaction is returned |
  | a creation transaction is found and its result code is not zero | error |
  | a record in any other state | error |
  | no usable node, a failed call to the node, or an answer or a creation transaction that does not decode | error |

  An answer with a non-zero code and no value therefore counts as **not
  sent**; only a failure to get or decode an answer is an error. What
  the swap machine does with either result is bound by Chapter 51 R17.
  For the spend
  search an answer without a record means "no spend yet"; for the payment
  validation it is a validation failure.

> **Code-quality finding (informative; trigger: apparent with little
> extra effort) and our side.** At the reference a "not sent" result
> does not establish that the module holds no HTLC under the id
> (R18.11.53, R18.11.54). Proposed remedy: D18.11.11.
> This repository's check (PR #299, as built under R18.11.22)
> already answers an error, not "not sent", when the record exists and
> the creation transaction is not found or does not match; like the
> reference it does not read the query answer's code.

- **D18.11.11 (maintainer decision).** *Non-zero query answers in the
  own-payment check.* (a) The reference's reading: every answer without
  a record is "not sent". (b) "Not sent" only for an answer with code
  zero and no record or with the module's not-found code; any other
  non-zero code is a node-side failure, retried against the node set
  within the stage's time budget, and an error if it persists. (c) As
  (b) without the retry. Recommended: (b). It changes no message a peer
  sees. The same reading would then serve the spend search, where an
  error answer is today "no spend yet", and the payment validation.

> **Status note (2027-01-01, Reloaded-original, clean side; maintainer's
> decision of 2026-12-26, option (b)).** *How this project reads the
> answer of the HTLC query (step S3 of the plan
> `tendermint-activation-features`).* These points rest on R18.11.5,
> R18.11.16, R18.11.22, R18.11.53, R18.11.54 and D18.11.11, on the status
> note of 2026-12-29 after D18.11.3, and on the public interfaces of the
> Cosmos SDK and of the two HTLC modules (permitted-input class R4). They
> take no input from the reference. Everything stays behind the Tendermint
> swap switch. No sentence above is changed.
>
> 1. *One reading for every reader.* Every read of the HTLC query (the
>    own-payment check of R18.11.22, the spend search of R18.11.16, the
>    payment validation of R18.11.5, and the reads of the status note of
>    2026-12-29: the wait for the chain's refund, the check before a claim
>    and manual recovery) looks at the answer's `code` and `codespace`
>    before its value:
>    - code 0 with value bytes: the HTLC record, decoded as before;
>    - code 0 without value bytes, or codespace `sdk` with code 22: **no
>      record**. In the public sources of both modules the query answers an
>      unknown id with the gRPC status "not found", which the SDK (read at
>      cosmos-sdk v0.46.16) turns into its key-not-found error, code 22 of
>      codespace `sdk`;
>    - any other non-zero code, for example code 18 of codespace `sdk` for
>      an id the module cannot read: a **failure on the node's side**, never
>      "no record".
> 2. *A failure on the node's side* counts as a failed call to the node
>    (the last row of R18.11.54): the read answers an error, and each
>    reader treats it as it already treats a failed call, within the time
>    its step has; no repetition is added. The text of such an error names the coin, the code and
>    the codespace; it names no node address and does not quote the
>    answer's `log`.
> 3. *What each reader does with the three results.*
>
>    | Reader | no record | failure on the node's side |
>    | --- | --- | --- |
>    | own-payment check (R18.11.22, R18.11.54) | not sent | an error (what the machine does with it: Chapter 51 R17) |
>    | spend search (R18.11.16) | no spend yet | an error; before this note it read as "no spend yet" |
>    | payment validation (R18.11.5) | the validation fails | the validation fails with an error that names the failure, not with "no HTLC" |
>    | the reads of the status note of 2026-12-29 | as that note says | as a failed read in that note |
>
> 4. *Tests.* T18.11.12 under option (b): (ii) the answer with code 22 of
>    codespace `sdk` and no value is not sent; (iii) an answer with another
>    non-zero code and no value is an error after the check's tries, and is
>    never "not sent". Also: code 0 without value bytes reads as no record;
>    the spend search and the payment validation give an error, not "no
>    spend yet" or a plain validation failure, for an answer with code 18.
>    The real code and codespace of the not-found answer on an Iris and a
>    Nucleus node stay owed as row (i) of T18.11.16 (an observation of
>    class R6), which must pass before the swaps are switched on.

**Taker fee with a burn part (completes R18.11.20, R18.11.21 and R18.11.28).**

- **R18.11.55.** *The burn form is not reached by a swap at either
  designation.* The maker validates the fee transaction against a
  descriptor it computes itself (Chapter 51 R13) from the taker coin's
  burn policy, and the taker builds its fee from the same policy. A
  Tendermint coin and token report no burning at both designations
  (R18.11.28; [Chapter 16](16-swap-v2-pre-burn-output.md) R3), so the
  descriptor of a Tendermint taker fee is the standard form or the
  no-fee form, never the burn form. The burn-form validation of
  R18.11.21 exists at both designations and no swap reaches it
  (R18.11.28's remark that the family can validate a burn form it
  receives names a capability that no swap exercises). Two
  consequences: no reference peer sends or expects a `MsgMultiSend` fee
  for this family, so a taker that sent one would fail a reference
  maker's standard-form validation and a maker that expected one would
  refuse every reference taker; and interoperability binds the standard
  form only, the burn form being this project's own contract for the day
  both peers of a swap have agreed on it.
- **R18.11.56.** *The checks of the burn form and their one outcome.* The
  reference's burn-form validation makes these checks, and no others
  (R18.11.57):

  | Check | What is compared |
  | --- | --- |
  | message | the transaction body holds exactly one message |
  | outputs | the message has exactly two outputs |
  | fee output | the first output's address is the fee address (R18.11.20); it holds exactly one coin; the coin's denomination is the payment denom, exactly, and its amount is the descriptor's fee amount in base units |
  | burn output | the second output's address is the burn address; it holds exactly one coin, of the same denomination, whose amount is the descriptor's burn amount in base units |
  | input | the message has exactly one input, and its address is the taker's account derived from the taker's HTLC public key |
  | memo | the transaction memo equals the swap uuid in its hyphenated text form |
  | node copy | the transaction a node returns for the hash of the supplied bytes equals those bytes |

  The payment denom is the platform denom for the platform coin and the
  token's denom for a token; both amounts are converted to base units
  with that coin's or token's decimals, as payment amounts are, and are
  compared as coins (denomination and decimal amount text). Every failed
  check, and a failure to obtain the node's copy, has the **same**
  wire-visible outcome. The validation is attempted up to seven times,
  ten seconds apart, whatever the failure (Chapter 51 R15; this
  repository's as-built figure under R18.11.21 is four). Then the maker
  records `TakerFeeValidateFailed`, sends no payment and finishes
  (Chapter 51 R13), the taker's key is penalized for an hour (Chapter 51
  R40), and the taker's swap ends through its own wait for the maker
  payment. Which check failed is visible only in the event's error text,
  which is not bound; no typed distinction reaches the wire. The standard
  form has the same single outcome.
- **R18.11.57.** *What the fee validation does not read.* At both
  designations, for both forms: the coins of the burn form's input (the
  public bank module itself requires inputs and outputs to balance); the
  message's type URL (the first message is decoded as the expected bank
  message whatever its type; this repository checks the type, as-built
  note under R18.11.21); the **execution result code** and the height of
  the node's copy; the start-block figure the swap machine passes along;
  and the transaction's gas, fee and timeout height.

> **Code-quality finding (informative; trigger: contradiction between two
> things read side by side).** The own-payment check refuses a creation
> transaction whose result code is not zero (R18.11.22) and the
> confirmation wait treats such a transaction as failed (R18.11.18), but
> the fee validation accepts the node's copy of the fee transaction
> without reading its result code (R18.11.57). Proposed remedy: D18.11.12.

- **D18.11.12 (maintainer decision).** *The execution result of the fee
  transaction.* (a) The reference's validation, which does not read it.
  (b) The maker also requires result code zero of the node's copy, which
  the same query answer carries. Recommended: (b). It refuses no fee
  transaction whose execution succeeded, so interoperability is unchanged.

> **Status note (2027-01-01, Reloaded-original, clean side; maintainer's
> decision of 2026-12-26, option (b)).** *The result code of the fee
> transaction (step S3 of the plan `tendermint-activation-features`).*
> This point rests on R18.11.21, R18.11.56, R18.11.57 and D18.11.12. It
> takes no input from the reference. No sentence above is changed.
>
> 1. The maker's fee validation, in the standard and in the burn form,
>    also requires result code 0 of the node's copy of the fee
>    transaction, which the answer that returns the copy carries. A
>    non-zero code fails the validation as any other failed check does
>    (R18.11.56: the same outcome, after the same tries). An answer that
>    carries no result code fails the validation as well, because it cannot
>    show that the execution succeeded (maintainer's decision of
>    2027-01-02); the node logs one warning for it, which names the coin and
>    the transaction and no node address. No fee transaction whose execution
>    succeeded, as the node's answer shows, is refused.
> 2. *Tests.* T18.11.15, in both forms, and the answer without a result
>    code in both forms, with its warning.

**The automatic refund in wallet records (completes R18.11.15 -- R18.11.17).**

- **R18.11.58.** *What a reference node shows after the chain has
  refunded an HTLC.* At both designations an automatic refund leaves
  these traces at the node that created the HTLC, and no others:
  1. the account's balance grows by the HTLC amount at the expiry height
     (R18.11.1);
  2. **no history row and no other wallet record** is written (Chapter 36
     D36.14): the refund is not a transaction, the history source returns
     transactions only, and the reference synthesizes nothing; the HTLC
     creation stays in the history as spent;
  3. the swap's own record carries the refund-failed event of R18.11.15,
     although the funds have returned;
  4. manual recovery answers that the payment is already refunded, with
     the empty placeholder of R18.11.16.

  No transaction hash for the refund exists anywhere, because the module
  creates none. Whether the node's balance stream reports the change
  could not be established by reading (Chapter 36 T36.44). For Reloaded,
  R18.11.17 and D18.11.3 (decided: the synthetic marker in the swap
  event) govern the swap record, and by the maintainer's decision of
  2026-11-15 no history row is written in 0.5.0; Chapter 36 D36.14
  holds the options for the plan.

Tests (derivable from the rules above; the numbering continues apart
from T18.11.1 -- T18.11.3):

- **T18.11.10.** *A coin without a local key places no order (R18.11.23a;
  D18.11.10 (a)).* A coin activated by public key, with and without the
  Ledger flag, a coin activated through WalletConnect, and a token on
  each are refused by `setprice`, `buy` and `sell` as wallet-only, with
  the build's swap switch on.
- **T18.11.11.** *HTLC key of a WalletConnect coin (R18.11.50; only if
  D18.11.10 (b) is taken).* The HTLC public key the coin announces equals
  the account public key read at activation, and the `to` account a
  counterparty derives from it (R18.11.4) is the coin's own address.
- **T18.11.12.** *Own-payment check against a mocked node (R18.11.54;
  D18.11.11).* (i) A record in state `Open` and a matching creation
  transaction: the transaction is returned. (ii) An answer with the
  not-found code and no value: not sent. (iii) An answer with another
  non-zero code and no value: not sent under D18.11.11 (a); retried, then
  an error, under (b). (iv) No node reachable: an error. (v) A record and
  an empty creation search: not sent at the reference; an error in this
  repository as built. (vi) A creation transaction with a non-zero
  result code: an error.
- **T18.11.13.** *Burn-form validation, one deviation at a time
  (R18.11.56; a unit row, since no swap reaches the form).* A fee
  transaction that satisfies every check passes. Each of these fails:
  two messages; one output; three outputs; the outputs in the opposite
  order; a fee output with two coins; a fee amount one base unit off; a
  burn amount one base unit off; a burn output in another denomination;
  two inputs; an input from another account; an empty memo; a memo of
  another swap; a node copy that differs.
- **T18.11.14.** *The standard form stays the wire form (R18.11.55; lab
  row, swap switch on).* The fee of a Reloaded Tendermint taker is one
  bank send to the fee address with the swap uuid as memo, and a
  reference maker at `v2.6.0-beta` (netid 8762) and at `v3.0.0-beta`
  (netid 6133) validates it.
- **T18.11.15.** *Result code of the fee transaction (D18.11.12 (b)).* A
  fee transaction whose node copy carries a non-zero result code fails
  validation with `TakerFeeValidateFailed`; the same transaction with
  result code zero passes.
- **T18.11.16.** *Lab rows on a public test network (permitted-input
  class R6).* (i) An HTLC query for an id that does not exist, on an
  Iris and on a Nucleus node: record `code`, `codespace` and that the
  value is empty (R18.11.53). (ii) A second HTLC creation with the id of
  an existing one is refused by the module (D18.11.11).
  (iii) After a 50-block HTLC has been refunded by the chain: the module
  state is `Refunded`, `tx_search` returns no transaction for the refund,
  and the creator's balance has grown by the amount (R18.11.58).

### 18.11.21 Version two, restart and recovery, claims near expiry, saved records and balance checks

> **Provenance status: passed the KDF Dirty Gate on 2026-12-26, measure
> 0.03** (attestation in §18.10). This subsection was
> written on 2026-12-26 by the KDF Spec Reader for the 0.7.0 work that turns
> Tendermint swaps back on, under the two-team procedure of chapter 01
> §1.4A. Inputs: the rows `v2.6.0-beta`, `v3.0.0-beta` and `dev (as of
> 2026-03-27)` of chapter 02 §2.15A, read read-only; the newer rows `main (as
> of 2026-10-07)`, `feat/tron-swap-support (as of 2026-04-23)` and
> `feat/tron-gasfree (as of 2026-05-04)`, compared with `v3.0.0-beta` by a
> row-to-row difference only (R18.11.73); the public Cosmos SDK and irismod
> interface definitions; and this repository's own tree. No untabled state
> was read. **Numbering:** the highest rule number in use in §18.11
> before this pass is R18.11.58 (§18.11.20), so the rules here continue at
> R18.11.59, the decisions at D18.11.13 and the tests at T18.11.17. The
> subsection **completes** R18.11.15 -- R18.11.17, R18.11.19, R18.11.22,
> R18.11.26, R18.11.27 and the finding at the end of §18.11.9, and corrects
> one statement of D18.11.3 by the note after R18.11.69; it restates none of
> them. Everything below holds at both release rows and at `dev (as of
> 2026-03-27)`, whose tree is identical to `v3.0.0-beta`, on netid 8762 and
> netid 6133 alike.

**Swap protocol version.**

- **R18.11.59.** *The family has no version-two swap at the reference.* At
  both release rows neither the Tendermint coin nor the Tendermint token
  provides any of the version-two coin operation sets (maker, taker, the
  common set, or the non-fungible-token set) of
  [Chapter 52](52-swap-v2-state-machine.md). A Tendermint coin or token
  therefore never takes part in a version-two swap, as maker or as taker,
  on either network. The lock and refund questions of version two do not
  arise for the family; every rule of §18.11 is a rule of the legacy
  protocol of [Chapter 51](51-legacy-v1-swap-state-machine.md).
- **R18.11.60.** *A version-two announcement on a Tendermint pair falls back
  to the legacy protocol; nothing is declined.* A reference node announces
  the version it is configured for in the order, in `TakerRequest` and in
  `MakerReserved` (the `swap_version` member of
  [Chapter 13](13-swap-version-negotiation.md) §13.4; absent means legacy),
  whatever the coins of the order are. At swap start each side decides on
  its own, from the two announced values and the two coins:
  1. when either announced value is the legacy value, the legacy machines of
     Chapter 51 run;
  2. when both are version two, the version-two machines run only when
     each of the two coins is either a standard UTXO coin or an EVM-family
     coin (all four combinations); for every other pair, and so for every
     pair with a Tendermint coin or token on either side, the legacy
     machines run instead.

  The fallback is silent and needs no message: both sides reach the same
  choice because they see the same pair. The match is not declined, no
  error is reported, the announced values in the order and in the match
  messages stay as they were, and the swap uses the legacy swap topic and is
  stored as a legacy swap. The acceptance check of the family takes no part
  in it (R18.11.30). The swap's hash algorithm is the one of Chapter 51 R72.
- **R18.11.61.** *Reloaded keeps every Tendermint pair on the legacy
  protocol.* Reloaded MUST start the legacy machines for a pair with a
  Tendermint coin or token on either side, whatever the two peers announce,
  so that it reaches the choice a reference counterparty reaches by
  R18.11.60. A Reloaded node that ran a version-two swap on such a pair
  would wait on the version-two topic while the reference counterparty runs
  the legacy protocol, and the swap would fail at negotiation on both
  sides. The rule binds until the family has version-two operations of its
  own and a way to agree on them that a reference node either understands
  or ignores. Chapter 13 R11 is completed by the pointer after it.

**Restart and manual recovery.**

- **R18.11.62.** *A restart reads no chain state for this family on its
  own.* When a reference node starts again, an unfinished legacy swap
  resumes at the stage its last saved event names (Chapter 51 R19 and R32).
  The step that, at restart, looks for what a counterparty or a watcher did
  while the node was off runs only when both coins support watchers; the
  family does not (R18.11.26), so for a swap with a Tendermint leg nothing
  is looked up at restart. Only the resumed stage itself reads the chain,
  as R18.11.63 lists.
- **R18.11.63.** *What a resumed stage records when the node's own HTLC was
  refunded by the chain or claimed by the counterparty during the
  absence.* The "own HTLC" is the payment this node created on the
  Tendermint chain.

  | Stage resumed | What happened while off | What the reference records |
  | --- | --- | --- |
  | the send stage of its own payment (the payment was broadcast, its sent event not saved) | the HTLC is `Open`, `Completed` or `Refunded` | the own-payment check of R18.11.22 accepts the create transaction in any of the three states; the payment-sent event is recorded with it and the swap goes on as though the HTLC were open |
  | taker, waiting for the maker's claim (after `TakerPaymentSent`) | the maker claimed | the claim search of R18.11.19 finds the claim at once; `TakerPaymentSpent` with the claim transaction and the extracted secret; then the claim of the maker payment (R18.11.65 when that claim is refused) |
  | taker, waiting for the maker's claim | the chain refunded the HTLC | the claim search finds nothing; it is repeated every 5 seconds until the wall clock passes the taker payment locktime (Chapter 51 R22); then `TakerPaymentWaitForSpendFailed`, `TakerPaymentWaitRefundStarted`, `TakerPaymentRefundStarted`, and at the refund time of Chapter 51 R88 `TakerPaymentRefundFailed` (R18.11.68) and `Finished`; the HTLC state is not queried |
  | taker, in the refund chain (its wait for the claim had already failed) | either | at the refund time `TakerPaymentRefundFailed` and `Finished`; a claim by the maker is not looked for, so a secret that a late claim revealed is not used by the run |
  | maker, at any stage after `MakerPaymentSent` that leads into the refund chain (the wait for the taker payment, a failed or late claim of the taker payment, the refund chain itself) | either | the own HTLC is not queried; at the maker payment locktime (wall clock) `MakerPaymentRefundFailed` and `Finished` |
  | maker, after its own claim of the taker payment (`TakerPaymentSpent` saved) | the taker claimed the maker payment | the confirmation wait of the maker's own claim and the success events; the taker's claim of the maker payment is never read and leaves no trace in the maker's record |

  The table states, per stage, the consequence of R18.11.15 and R18.11.62:
  the only reads of the own HTLC in a resumed run are the own-payment check
  and the claim search, and neither treats the `Refunded` state as an end.
  On this family the maker payment locktime of the swap machine lies about
  one lock duration after the chain's own refund of the maker's HTLC (the
  finding under R18.11.5), so a maker's `MakerPaymentRefundFailed` is
  written long after the funds are back.
- **R18.11.64.** *Manual recovery of a Tendermint payment.* A finished
  legacy swap whose record ends with a refund-failed event of this family
  shows `recoverable` as true in the legacy form of `my_swap_status`
  (Chapter 51 R107). `recover_funds_of_swap` then runs the spend search of
  R18.11.16 on the node's own payment, taken from the record or, when the
  record lacks it, found by the own-payment check of R18.11.22, and answers
  by the HTLC state:
  1. `Refunded`: an error saying that the payment was already refunded,
     naming the empty placeholder of R18.11.16 as the refund (its hash is
     the SHA-256 of the empty byte string, correction note after
     R18.11.69);
  2. `Completed`: the counterparty claimed. A maker claims the taker
     payment with its own secret, after checking that the taker payment
     is neither spent nor refunded; a taker extracts the secret from the
     maker's claim (R18.11.14) and claims the maker payment, after the
     same check on the maker payment. Success answers `SpentOtherPayment`
     with the claim transaction;
  3. `Open`, which includes an HTLC still open after the swap's lock time
     of that payment because the chain has not reached the expiry height
     yet: the family is not declared auto-refunding (R18.11.15), so the
     refund eligibility of Chapter 51 R88 is asked. Before the lock time
     the answer is the error that it is too early, naming the time to
     wait until. After it, the refund call is made, answers its plain
     error, and recovery answers that error. No transaction is built or
     sent and nothing is written to the record (Chapter 51 R108). A
     second call after the chain has refunded the HTLC answers item 1.

  A taker whose record already holds `TakerPaymentSpent` goes straight to
  the claim of the maker payment, as in item 2. Every error answer has the
  legacy error body; its text is not bound.

**Claims refused near or after expiry.**

- **R18.11.65.** *A claim the chain refuses is a failed send; the
  reference does not retry it.* Before it broadcasts a claim, the
  reference estimates its fee by simulating it (R18.11.6). When the HTLC
  is no longer `Open` (refunded by the chain, or already claimed), the
  module refuses the simulated claim, the estimate fails, nothing is
  broadcast and the claim call answers an error that carries no
  transaction. (A coin without a local key estimates without a simulation,
  R18.11.9; its claim is broadcast, the chain refuses it, and the claim
  call answers an error without a transaction all the same.) The swap
  machine then records the failure event of the claim step and does not
  try again in the same run:
  1. *maker* (claiming the taker payment): `TakerPaymentSpendFailed`,
     then `MakerPaymentWaitRefundStarted`, and the refund chain of Chapter
     51 R18, which on this family ends with `MakerPaymentRefundFailed`
     (R18.11.15). Before it tries, the maker checks the four-fifths
     deadline of its claim stage (Chapter 51 §51.4); past it, the same two
     events are recorded without a claim attempt;
  2. *taker* (claiming the maker payment): `MakerPaymentSpendFailed`, and
     the run ends with `Finished` (Chapter 51 R31 and the observation
     after R85). The refund chain is entered only when such a swap is
     resumed from that event (Chapter 51 R32), and then ends with
     `TakerPaymentRefundFailed`.

  The deadline the claim's broadcast is given is the swap machine's lock
  time of the payment being claimed. For the taker's claim that is the
  maker payment locktime, which on this family lies after the chain's
  refund of the maker's HTLC (finding under R18.11.5): a taker that learns
  the secret late finds the maker's HTLC refunded and records
  `MakerPaymentSpendFailed`. The overflow of the finding at the end of
  §18.11.9 is reached only when the simulation passed, that is while the
  HTLC is still `Open`; a claim of an HTLC that is no longer open fails at
  the simulation first and reports its error.
- **R18.11.66.** *A claim that lands in the expiry block.* The public module
  refunds an expired HTLC in the block that reaches its expiration height
  (§18.11.1) and accepts a claim only for an HTLC in state `Open`. A claim
  simulated while the HTLC was still open and included in the expiry block
  or later is therefore executed with a non-zero result code. The
  reference broadcasts, waits for the block, sees the failed delivery and
  answers an error without a transaction; the outcome is that of
  R18.11.65, and the chain charges the claim's fee. Whether the module's
  refund runs before the transactions of the expiry block is a
  public-module fact owed a check against the published module source and
  a lab chain (T18.11.19); the reference does not depend on it, because it
  never times a claim by height.

**Saved records and status events.**

- **R18.11.67.** *Form of a transaction identifier.* In a reference node's
  saved swap record, in its swap status events and in the
  `my_swap_status` and `my_recent_swaps` answers, a Tendermint transaction
  appears as the legacy transaction identifier of Chapter 51 R108 with two
  members:
  - `tx_hex`: the lower-case hex of the protobuf encoding of the
    transaction as a Cosmos SDK `TxRaw` (body bytes, auth-info bytes,
    signatures), with no prefix. For a transaction the node built itself
    (taker fee, own HTLC creation, own claim) these are the bytes it
    broadcast. For the counterparty's claim found by the search of
    R18.11.16 or R18.11.19 they are the `TxRaw` put together again from
    the node's decoded copy (body and auth info encoded again, signatures
    as found). For a counterparty payment received in a swap message they
    are the bytes received, read as a `TxRaw` and encoded again;
  - `tx_hash`: the SHA-256 of exactly those bytes, as 64 **lower-case**
    hex characters with no prefix. In value it is the chain's transaction
    hash, which the chain's RPC and explorers print in upper case
    (R18.11.5, R18.11.18).

  The data of `TakerPaymentSpent` in a taker's record carries this
  identifier as `transaction` together with the extracted `secret`
  (lower-case hex). No event of a reference record carries an HTLC id, a
  block height or the empty placeholder of R18.11.16: the swap's own run
  never records a refund for this family (R18.11.15).
- **R18.11.68.** *What the refund-failed event carries.* The event of
  R18.11.15 (`MakerPaymentRefundFailed` or `TakerPaymentRefundFailed`)
  carries only the swap-error payload of Chapter 51 R19, an object with the
  single member `error` holding a text. The text names the failed refund
  call and the coin's answer that its HTLC needs no refund transaction; it
  is not bound. The event carries no transaction identifier, no HTLC id and
  no height. It follows `MakerPaymentRefundStarted` or
  `TakerPaymentRefundStarted` and is followed by `Finished`; a taker's
  record also holds the earlier `TakerPaymentWaitRefundStarted` with its
  `wait_until`, a maker's the earlier `MakerPaymentWaitRefundStarted`.
- **R18.11.69.** *Fee descriptors in the `Started` data of a token swap.* At
  both rows a reference node labels a Tendermint token's sender-side
  figures (the fee to send the payment, and the fee to send the taker fee)
  with the **token's** ticker, and the receiver-side figure with the
  platform coin's ticker (the finding in §18.11.2). The descriptors of the
  `Started` event (Chapter 51 R96 names them) keep those labels:
  `maker_payment_trade_fee` of a maker paying with the token, and
  `taker_payment_trade_fee` and `fee_to_send_taker_fee` of a taker paying
  with it, name the token, while the amounts are platform-coin gas (the
  first two in the platform coin's decimals, the fee to send the taker fee
  converted with the token's decimals). The spend figures of a token on
  the receiving side name the platform coin. All carry
  `paid_from_trading_vol` false.

> **Correction note (2026-12-26, KDF Spec Reader; passed the KDF Dirty
> Gate on 2026-12-26, measure 0.03, attestation in §18.10) on D18.11.3.** D18.11.3 says that the empty placeholder of the
> refunded outcome is printed by the recovery and history surfaces as an
> all-zero hash. That is not what the reference prints. The placeholder is
> an empty `TxRaw`, whose protobuf encoding is the empty byte string, so
> the hash printed for it is the SHA-256 of the empty byte string
> (`e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855`),
> and its `tx_hex` is empty. The only reference surface that prints it is
> the error answer of manual recovery (R18.11.64 item 1); no history row
> exists (R18.11.58) and no swap event carries it (R18.11.67). The options
> and the decision of D18.11.3 are unaffected. This repository's spend
> search returns the same placeholder (`tendermint_helpers.rs`), so the
> look of Chapter 51 R137 item 1 would name that hash in its text for a
> refund by the chain unless the marker of D18.11.3 takes its place.

- **D18.11.13 (maintainer decision).** *Reading reference fee descriptors
  when a Reloaded node loads or resumes a reference record.* (a) Take the
  descriptors as recorded, so a token-labeled descriptor counts toward the
  token's reserved total although it is platform-coin gas; (b) when a
  descriptor of a paying Tendermint token names the token, count it toward
  the platform coin, in the platform coin's decimals for the payment fee
  (the fee to send the taker fee cannot be converted back exactly and is
  taken as recorded); (c) ignore the recorded figures of such a record and
  estimate again at resume. Recommended: (b). The decision changes no
  message a peer sees and no stored record.

> **Status note (2027-01-02, Reloaded-original, clean side; maintainer's
> decisions of 2026-12-26, option (b), and of 2027-01-02).** *Saved
> records of a reference node (step S5 of the plan
> `tendermint-activation-features`).* These
> points rest on R18.11.62 -- R18.11.69, the correction note after
> R18.11.69, D18.11.13 and the status note of 2026-12-29 after D18.11.3.
> They take no input from the reference beyond those rules. No sentence
> above is changed.
>
> 1. *Identifiers.* A Tendermint transaction identifier of a reference
>    record (R18.11.67) loads as it is stored, and `my_swap_status` and
>    `my_recent_swaps` show it so. Wherever this node compares the hash of
>    a Tendermint transaction with a recorded one, it compares without
>    regard to letter case, so a hash given in upper case, as the chain's
>    RPC and explorers print it, matches the same transaction.
> 2. *The refund-failed event.* A reference record whose last events are
>    `MakerPaymentRefundFailed` or `TakerPaymentRefundFailed` with only the
>    payload of R18.11.68, then `Finished`, loads. Manual recovery of such a
>    record reads the HTLC as the status note of 2026-12-29 says and
>    answers by its state (R18.11.64); it writes nothing to the record.
> 3. *Fee descriptors (D18.11.13 (b)).* Where a resumed swap reserves
>    amounts from the descriptors of a record's `Started` data, the payment
>    fee of a paying Tendermint token that names the token
>    (`maker_payment_trade_fee` of a maker, `taker_payment_trade_fee` of a
>    taker) counts toward the token's platform coin, with the amount as
>    recorded: by R18.11.69 it is platform-coin gas in the platform coin's
>    decimals. A taker's fee to send the taker fee
>    (`fee_to_send_taker_fee`) that names the token also counts toward the
>    platform coin, with the amount as recorded and not converted, although
>    it was converted with the token's decimals (maintainer's decision of
>    2027-01-02 on the reading of D18.11.13 (b)). A descriptor that names
>    the platform coin, as this
>    project writes them, is read as before. The record is not changed,
>    and `my_swap_status` shows the descriptors as before: as stored, with
>    the amount displayed in the decimals of the coin the descriptor
>    names.
> 4. *Tests.* T18.11.20, with maker and taker records of a token swap
>    written from the rules of R18.11.67 -- R18.11.69 (no record saved by a
>    reference node is copied into the tests): they load, they show the
>    identifiers as stored, a hash given in upper case matches, manual
>    recovery answers by the HTLC state, and the reserved amounts follow
>    item 3.

**Volume and fee checks for a token.**

- **R18.11.70.** *A paying token: the platform coin's balance is not read.*
  At both rows, for a Tendermint token on the paying side (the maker's coin
  of a `setprice` order, the taker's coin of `buy` or `sell`), the checks
  made by `max_maker_vol`, `max_taker_vol`, `trade_preimage`, order
  placement and swap start compare everything with the **token's**
  balance, because the sender-side figures name the token (R18.11.69):
  1. the start and order checks add the fee to send the payment, and for a
     taker also the fee to send the taker fee and the taker fee itself, to
     the token volume, and compare the sum with the token's available
     balance; a shortage answers `NotSufficientBalance` naming the token
     (at swap start, `StartFailed`);
  2. `max_maker_vol` and `max_taker_vol` take those figures off the token's
     available balance; `max_maker_vol` answers the rest, `max_taker_vol`
     the largest volume that fits into the rest together with its DEX fee.
     A rest below the token's minimum answers `NotSufficientBalance` naming
     the token;
  3. the platform coin's balance is never read on this side, and no answer
     names the platform coin. With an empty platform coin, all of these
     succeed.

  The gas figures themselves come from a simulation with a zero fee
  (R18.11.6), so they need no platform-coin balance either.
- **R18.11.71.** *A receiving token: the platform coin is checked.* For a
  Tendermint token on the receiving side, the fee to claim the
  counterparty's payment names the platform coin, and `trade_preimage`,
  order placement and swap start compare it with the platform coin's
  available balance less what running swaps reserve in it. A shortage
  answers `NotSufficientBaseCoinBalance` with `coin` (the platform coin's
  ticker), `available`, `required` (that one fee) and `locked_by_swaps`, in
  the status and shape Chapter 51 R95 item 1 states; at swap start it ends
  the swap with `StartFailed` (Chapter 51 R96). When the other coin of the
  pair is the platform coin itself, the shortage is reported as
  `NotSufficientBalance` naming the platform coin, as in Chapter 51 R95
  item 4. The platform coin as a paying coin is checked as one coin:
  volume plus all its fees against its own balance, `NotSufficientBalance`.
- **R18.11.72.** *Where a short platform coin surfaces for a paying token.*
  Since nothing before the swap reads the platform coin of a paying token
  (R18.11.70), a token swap with too little platform coin for gas starts,
  and the first transaction the token side sends fails when the chain
  refuses its fee: for a taker the taker fee send (`TakerFeeSendFailed`,
  before any funds are locked), for a maker its payment
  (`MakerPaymentTransactionFailed`, Chapter 51 R17). The counterparty sees
  the ordinary consequence of that failure.

> **Our side (informative, from this repository's tree).** By the
> as-built note under R18.11.11 (PR #299), this repository labels a
> token's sender-side figures with the platform coin's ticker and converts
> them with the platform coin's decimals. The platform-coin check of
> R18.11.71 therefore also applies to a paying token here: order placement,
> `trade_preimage` and swap start compare the platform-coin gas with the
> platform coin's balance and answer `NotSufficientBaseCoinBalance`, as
> Chapter 51 R95 and R96 state for an EVM token. This is a local refusal
> that no peer sees. The transaction identifier of R18.11.67 and the
> placeholder of R18.11.16 are built the same way in this repository
> (`tendermint_types.rs`, `tendermint_helpers.rs`).

**Newer rows.**

- **R18.11.73.** *No tabled row newer than `v3.0.0-beta` changes the
  Tendermint swap behavior of §18.11.* Compared with `v3.0.0-beta` over the
  Tendermint coin and token files, the legacy and version-two swap files,
  the swap-start dispatch and the order-match file, the shared coin
  interface and the balance checks:
  1. `dev (as of 2026-03-27)`: the tree is identical to `v3.0.0-beta`;
  2. `main (as of 2026-10-07)`: differs only in the read-me notice that
     the repository is unmaintained;
  3. `feat/tron-gasfree (as of 2026-05-04)`: changes only TRON and EVM
     withdrawal and activation code and adds optional withdrawal-request
     members; none of it reaches a Tendermint swap;
  4. `feat/tron-swap-support (as of 2026-04-23)`: changes TRON code and
     planning documents and, for every coin alike, the public key from
     which the fee address and the burn address are derived. At that
     branch tip, and only there, the fee address of R18.11.20 and R18.11.21
     for a Tendermint swap is therefore a different account. This is not a
     Tendermint change and no release carries it; the fee address per
     network is owned by [Chapter 8](08-fee-routing-engine.md).

  R18.11.27 continues to hold, and every rule of §18.11 describes all
  tabled rows from `v2.6.0-beta` on, the branch tip of item 4 excepted for
  the fee address.

Tests (derivable from the rules above; the numbering continues apart from
T18.11.10 -- T18.11.16):

- **T18.11.17.** *Legacy on a Tendermint pair (R18.11.61).* Two Reloaded
  nodes that both announce version two, and a Reloaded node with a
  reference node announcing version two (`v3.0.0-beta` on netid 6133, the
  version-two setting on), match an order of a Tendermint coin against a
  UTXO coin and of a Tendermint token against an EVM coin: the swap runs
  the legacy machines on the legacy topic on both sides and completes, and
  the record is a legacy record.
- **T18.11.18.** *Restart after the chain's refund (R18.11.63; lab row with
  short lock times).* A reference taker (`v2.6.0-beta` on netid 8762)
  stopped after `TakerPaymentSent` and started again after the chain has
  refunded its HTLC records the sequence of the third row of the table,
  ending with `TakerPaymentRefundFailed`; `recover_funds_of_swap` then
  answers item 1 of R18.11.64, and before the expiry height item 3. The
  same with a Reloaded taker records the outcome of R18.11.17 instead.
- **T18.11.19.** *Claim at the expiry height (R18.11.66; public test chain
  and lab chain, permitted-input class R6).* A claim included in the block
  before the expiration height succeeds; a claim included in the expiry
  block fails with a non-zero result code and its fee is charged; record
  the module's code and codespace.
- **T18.11.20.** *Loading a reference record (R18.11.67 -- R18.11.69,
  D18.11.13).* A legacy maker record and a legacy taker record of a
  Tendermint token swap saved by a reference node, one ending in
  `MakerPaymentRefundFailed` and one in `TakerPaymentRefundFailed`, load
  in Reloaded; `my_swap_status` shows the identifiers with lower-case
  hashes, a hash given in upper case matches the same transaction, and the
  token-labeled descriptors are read as D18.11.13 decides.
- **T18.11.21.** *Platform coin short (R18.11.70 -- R18.11.72).* With the
  platform coin's balance at zero and enough token: at a reference node
  `max_taker_vol` for the token and `trade_preimage` for a taker paying
  with the token answer without error, and the swap ends with
  `TakerFeeSendFailed`; `trade_preimage` with the token on the receiving
  side answers `NotSufficientBaseCoinBalance` naming the platform coin. At
  a Reloaded node `trade_preimage` with the token on either side answers
  `NotSufficientBaseCoinBalance`.

### 18.11.22 Lock choice per swap: what the reference does, and the rules for it

> **Status (2026-12-28; KDF Spec Reader). Clearance (chapter 01 T1, R40):
> passed the KDF Dirty Gate on 2026-12-28, measure 0.03, no leaks.** The
> pass covered this subsection, the pointer after D18.11.2 and the pointer
> after D18.11.4. *Extent:* the Tendermint coin's and token's swap surface,
> compared at `v3.0.0-beta` (with `dev (as of 2026-03-27)`, tree-identical
> to it) and at `v2.6.0-beta`, and at `main (as of 2026-10-07)` by
> difference only. *Method:* reading at the tabled states, read-only
> difference comparisons, and a forced-versus-free judgment of every token
> and statement. *Measure:* 0.03 on the discretionary-expression basis of
> chapter 01 R35. The comparison concerns expression; it does not attest
> the accuracy of the statements. Written for step S1 of the 0.7.0 work
> that turns Tendermint swaps back on, under the two-team procedure of
> chapter 01 §1.4A. Inputs: the rows `v2.6.0-beta`, `v3.0.0-beta` and
> `dev (as of 2026-03-27)` of chapter 02 §2.15A, read read-only (the last is
> tree-identical to `v3.0.0-beta`); the row `main (as of 2026-10-07)`,
> compared with `v3.0.0-beta` by a row-to-row difference only (no source
> change); chapter 51 §51.6K and chapter 59 §59.4A, §59.4C; this
> repository's own tree; and a clean-side draft of 2026-11-10 for the same
> step, which was never part of this chapter and whose statements were
> checked against the rows above. No untabled state was read and no row was
> added to chapter 02 §2.15A. The reading was of source only; nothing here
> was observed on a running reference node.
> **Numbering:** rules continue at R18.11.74 after R18.11.73, tests at
> T18.11.22 after T18.11.21; no decision is added (the next free number
> stays D18.11.14). R18.11.74 -- R18.11.78 state reference behavior;
> R18.11.79 -- R18.11.85 are Reloaded-original and implement D18.11.1 and
> D18.11.2 (decided 2026-11-09, option (c)) and D18.11.4 (decided
> 2026-12-26, option (a)). *Not implemented yet: R18.11.79 -- R18.11.85
> land with step S1.* The subsection completes R18.11.1, R18.11.3,
> R18.11.5, R18.11.29 -- R18.11.34, R18.11.60 and the decisions named; it
> restates none of them and edits no sentence of this chapter.
>
> **Edits after the gate (2026-12-28, KDF Spec Reader; passed the KDF
> Dirty Gate delta check on 2026-12-28, measure 0.00).** After the pass
> above, and by the maintainer's decisions and a review of 2026-12-28,
> this subsection was
> changed in these places only: the capability key is renamed to
> `maker_lock_multiplied` in R18.11.79 (with its bytes), R18.11.81, the
> input note for Chapter 59 and T18.11.24; a sentence on the notarization
> flag is added to R18.11.74; sentences are added to R18.11.82 and to the
> clamp note under R18.11.83; a note on the refund deadline is added after
> R18.11.84; and three paragraphs (the pointer after D18.11.2, the pointer
> after D18.11.4 and this status block) are rewrapped without a change of
> wording. The clearance above covers the text before these edits.

**What the reference does.**

- **R18.11.74.** *The seconds figure behind the block lock.* At both release
  rows the seconds figure that R18.11.1 turns into a block count is the
  lock duration of the swap's coin pair of
  [Chapter 51](51-legacy-v1-swap-state-machine.md) §51.6K (R119 --
  R125), computed by each side on its own at swap start and kept with the
  swap's start parameters. The family adds no input of its own: no
  Tendermint ticker is in the fixed list of R123, the coin's own
  notarization requirement is always false (R18.11.18), and the coin's
  `avg_blocktime`, chain, denomination, account prefix and protocol
  information take no part. For a pair with a Tendermint coin or token the
  figure is therefore the base value of 7,800 seconds, or four times it
  when the other coin of the pair is named in R123 or when a notarization
  flag of the swap's settings is set. A flag that an order sets explicitly
  for the Tendermint coin (the `base_nota` or `rel_nota` parameter) counts
  as well: the coin does not refuse it, although it has no notarization.
  *Reloaded (maintainer's decision of 2026-12-28):* Reloaded does not
  refuse such a flag either; both sides compute the same, longer lock, so
  the factor of four stands as at the reference. The Lightning case and
  the plain form of §51.6K apply as to every pair. Nothing else varies
  from swap to swap.
- **R18.11.75.** *One figure for both payments; the negotiated locktimes
  stay apart from the on-chain lock.* At both rows the maker payment and
  the taker payment on a Tendermint coin or token each carry the
  `time_lock` that R18.11.1 gives for that one lock duration. Neither the
  maker payment locktime of Chapter 51 R10 nor the taker payment locktime
  enters it, and neither does the role. The absolute locktimes of the
  negotiation (R10, R11, R125) are computed and checked as for any coin
  and are independent of the block count: no negotiation message carries
  the block count, and no negotiation check reads it. A different on-chain
  lock therefore changes no negotiation message and no negotiation
  outcome; it is seen only by the payment validation of R18.11.76. The same
  seconds figure is the bound the reference gives the broadcast of the
  HTLC creation (the finding at the end of §18.11.9). *Worked case
  (informative):* with `avg_blocktime` 6 and the base value, both payments
  lock for 1,300 blocks, about 7,800 seconds, while the swap machine fixes
  the maker payment locktime at the start time plus 15,600 seconds.
- **R18.11.76.** *Payment validation at the reference, complete
  (completes R18.11.5).* The receiving side (the taker for the maker
  payment, the maker for the taker payment) makes these checks, and no
  others; a token makes them with its own denomination and decimals and
  with its platform coin's account, account prefix, `avg_blocktime` and
  nodes:

  | Check | What is required |
  | --- | --- |
  | form | the supplied bytes decode as a Cosmos SDK transaction (body, auth info, signatures), and its body holds exactly one message |
  | dialect | the receiver's own account prefix selects a dialect (R18.11.23); otherwise the validation fails |
  | message | the one message's value decodes as that dialect's create-HTLC message, with valid bech32 accounts; its type URL is not read |
  | equality | the decoded message equals, field for field, the message the receiver builds itself: `sender` is the account of the counterparty's HTLC public key for this coin under the receiver's prefix; `to` is the receiver's own account; `amount` is a list of exactly one coin, of the payment denomination, whose amount is the swap amount in base units of that coin's decimals, compared as a number; `hash_lock` is the lower-case hex of the swap's secret hash, compared as text; `timestamp` is 0; `time_lock` is the block count R18.11.1 gives for the lock duration (R18.11.74), with the receiver's own `avg_blocktime` and clamp; in the Iris dialect `receiver_on_other_chain` and `sender_on_other_chain` are empty and `transfer` is false |
  | node copy | the transaction a node returns for the upper-case hex SHA-256 of the supplied bytes, through the tx service's `GetTx` query, encodes to exactly the supplied bytes; an answer without a transaction fails |
  | HTLC record | the HTLC under the id of R18.11.12, computed from the expected sender, the receiver's own account, the expected coin and the secret hash, exists (an answer without a record fails, R18.11.53) and is in state `Open`; any other state, `Completed` and `Refunded` included, fails with the distinct unexpected-payment-state error |

  Not read: the memo, the fee, the gas limit, the timeout height, the
  signer information, the result code and height of the node's copy, the
  absolute payment locktime the swap machine passes, and the other machine
  inputs that only other coin families use. The validation runs once per
  swap, directly after the confirmation wait of R18.11.18 on the same
  transaction, which has already treated a non-zero result code as a
  failure; it is not repeated. A failure records, on the taker,
  `MakerPaymentValidateFailed` and `Finished`, with no taker payment sent;
  on the maker, `TakerPaymentValidateFailed` and
  `MakerPaymentWaitRefundStarted`, followed by the refund chain that on
  this family ends with the refund-failed event of R18.11.15. Every check
  has that same outcome; which check failed shows only in the event's
  error text, which is not bound.

> **Precision on R18.11.3.** The case-insensitive comparison of hash locks
> that R18.11.3 names is that of the own-payment check (R18.11.22). The
> payment validation of R18.11.76 compares the hash-lock text exactly, and
> the reference itself writes lower case. A create-HTLC message whose hash
> lock is upper-case hex therefore fails a reference receiver's validation;
> a Reloaded node MUST write the hash lock in lower case. R18.11.3's
> requirement to accept either case on input is this project's own
> tolerance and changes no outcome toward a reference sender. R18.11.3 is
> not edited.

- **R18.11.77.** *No capability and no protocol information at swap start.*
  At both rows the family has no notion of a capability: it sends an empty
  value and accepts every value unread (R18.11.29, R18.11.30), and its
  lock is fixed by R18.11.74 and R18.11.75 alone. Neither swap start reads
  protocol information: what each side's start takes from the order and
  the match message (among it the coins, the amounts, the swap versions and
  the confirmation and notarization settings) does not include it. A value
  in the layout of D18.11.4 option (a), one MessagePack nil followed by
  a capability word, is one of the longer values of R18.11.33: it is
  accepted unread, stored and re-sent with the order, and carried
  unchanged by a relay (Chapter 59 §59.4B). Its first value does not
  decode as an address format, so the generic presentation step falls back
  to the standard format (Chapter 59 R59.4.7 item 5), which this family's
  address derivation does not use (R18.11.32); the order is shown under the
  account of its public key. In the match messages the two members are
  placed as follows: in `MakerReserved` the base member belongs to the
  maker coin and the rel member to the taker coin; in `TakerRequest` they
  follow the request's own base and rel, so the maker coin is the base of a
  buy request and the rel of a sell request. The maker builds the values of
  its reservation from its coins when it reserves, not from the stored
  order.
- **R18.11.78.** *Legacy-only pairs (checked again; R18.11.60 holds).* What
  makes a Tendermint pair legacy-only at both rows is the swap-start choice
  of R18.11.60 by coin pair, and only that. The order builders give every
  order the version tag of the node's setting, whatever its coins, and no
  match message, acceptance check or refusal treats a Tendermint coin as
  special for the version. When a legacy swap finishes, a reference node
  broadcasts its record, secrets hidden, on the swap's topic as JSON; a
  reference receiver decodes such a record with unknown members ignored and
  keeps it for its swap statistics. A member that Reloaded adds to the data
  of the `Started` event (R18.11.82) is therefore ignored by a reference
  node that receives such a record.

> **Code-quality finding (informative; trigger: apparent with little
> extra effort).** At both rows the coin's activation accepts an
> `avg_blocktime` of 0 (any whole number from 0 to 255 passes), and every
> later block-count computation (the payment send and the payment
> validation of R18.11.76) then divides by it, which aborts the swap task
> instead of answering an error. Proposed fix: refuse 0 at activation. This
> repository already does (as-built note under R18.11.1).

**The rules for Reloaded (Reloaded-original).**

- **R18.11.79.** *The capability word.* A Tendermint platform coin, and a
  token through its platform coin, SHALL send as its protocol information,
  in every message that carries one (the order announcement,
  `TakerRequest`, `MakerReserved`), one MessagePack nil followed by the
  capability word of Chapter 59 R59.4A.1 that declares the key
  `maker_lock_multiplied` (D18.11.4 option (a); key name by the
  maintainer's decision of 2026-12-28, the same as the saved member of
  R18.11.82): the bytes `c0 81 b5` (nil, a map of one entry, a text of 21
  bytes), the 21 ASCII bytes of the key, and `c3` (true), 25 bytes in all.
  The key declares that
  this node builds the block lock of a Tendermint maker payment from the
  multiplied maker lock (R18.11.83) and requires at least that lock from a
  maker payment it validates (R18.11.84), whenever both sides of the swap
  declare the key for the maker coin (R18.11.81). The value is the same in
  every message and both roles, and is not derived from the amount, the
  configuration, the chain or the IBC channels. The opt-in condition of
  Chapter 59 R59.4A.4 is met by R18.11.30 and R18.11.33 (the input note
  after R18.11.33). The family's required set of Chapter 59 R59.4C.1 is
  empty: no counterparty is declined for lacking the key, so no order of
  the family is left out of an answer by §59.4C.
- **R18.11.80.** *Acceptance check.* While the build's Tendermint swap
  switch is on, the acceptance check of the coin and the token SHALL accept
  every counterparty value, absent, empty or of any content, as the
  reference does (R18.11.30); the word is read only for the choice of
  R18.11.81, by the reading of Chapter 59 R59.4A.2 (unknown keys ignored, a
  key whose value is not `true` not declared, a malformed or absent word
  declaring nothing). This replaces the decline of a non-empty value, as
  R18.11.34 requires. While the switch is off, the check declines every
  value, unchanged.
- **R18.11.81.** *The choice is made at the match.* At swap start each
  side SHALL derive the swap's lock choice from exactly two values: the
  maker coin's protocol information in the `TakerRequest` and in the
  `MakerReserved` of this match (R18.11.77 places them). The choice is
  *multiplied* exactly when the maker coin is a Tendermint platform coin
  or token and both values declare `maker_lock_multiplied`; it is *base*
  in every other case, a maker coin of another family included. The taker
  coin's
  values and the order announcement are not read. Both sides see the same
  two values, so they reach the same choice without a message. Nothing is
  declined and there is no switch (D18.11.2). The swap-version
  announcements do not enter: such a pair runs the legacy machines
  (R18.11.61).
- **R18.11.82.** *The saved swap keeps the choice.* The data of the
  `Started` event of the legacy maker and taker records SHALL carry the
  member `maker_lock_multiplied` with the value `true` when the choice is
  multiplied, and SHALL omit it otherwise. An absent member reads as base,
  so every record saved by an earlier build or by a reference node, and
  every record of another coin family, reads unchanged. A resumed swap,
  restart and manual recovery read the member and never derive the choice
  again. The member is visible wherever the `Started` data is shown
  (`my_swap_status`, `my_recent_swaps`) and nowhere else; a reference
  node ignores it (R18.11.78). A Reloaded build older than this change
  ignores the member too, so after a downgrade such a swap resumes with
  the base choice.
- **R18.11.83.** *Lock derivation under each choice.* The seconds figure
  that R18.11.1 divides by `avg_blocktime` and clamps into [50, 34560]
  SHALL be a figure the swap machine holds, never an absolute locktime
  minus the current time:
  - *base*: the lock duration (R18.11.74) for the maker payment and for
    the taker payment, exactly as at the reference (R18.11.75);
  - *multiplied*: for the maker payment, the maker payment locktime minus
    the swap's start time, that is the lock duration times the taker
    coin's maker-locktime multiplier, rounded up (Chapter 51 R10; 2 in
    this repository, chapter 51 §51.6K finding); for the taker payment,
    still the lock duration.

  Only `time_lock` depends on the choice. Every other field and property of
  the create transaction (R18.11.2 -- R18.11.4, §18.11.2) and the
  negotiation (R18.11.75) is the same under both choices.
  *Informative:* the clamp can shorten a multiplied lock. With the
  settings form and a pair factor of four, the multiplied figure exceeds
  34,560 blocks only at an `avg_blocktime` of 1, where it is clamped to
  34,560 blocks against a base of 31,200; with the plain form and a factor
  of ten, both figures reach the clamp at an `avg_blocktime` of 1 or 2, and
  the multiplied lock then gives no margin over the base. By the
  maintainer's decision of 2026-12-28 no minimum-margin rule is added for
  such small values now, because every Tendermint coin in the coins file
  uses an `avg_blocktime` of 7.
- **R18.11.84.** *Validation under each choice.* Toward every counterparty
  the receiving side SHALL make all checks of R18.11.76, with the
  `time_lock` requirement read as follows: under *base*, and for every
  taker payment under either choice, `time_lock` equals the block count
  R18.11.83 gives for that payment; under *multiplied*, the taker requires
  the maker payment's `time_lock` to be **at least** the block count
  R18.11.83 gives for the multiplied maker lock, any larger value the
  module accepts passing. The outcomes of R18.11.76 are unchanged: the same
  events, and the distinct unexpected-payment-state error for a record
  that is not `Open`. A maker that declares the key and then builds a base
  lock toward a capable taker therefore fails the taker's validation
  before the taker pays.

> **Refund deadline under the multiplied choice.** A multiplied maker
> payment is refunded by the chain at about its inclusion plus twice the
> lock duration, which is after the swap machine's maker payment locktime
> (start time plus twice the lock duration), so for such a payment the
> give-up deadline of R18.11.17 MUST come from the block lock and not from
> that wall-clock locktime, and the closing sentence of R18.11.63 holds for
> the base choice only; this is settled with the change that implements
> R18.11.17, and it concerns the outcome and the event recorded, not the
> funds, which the chain refunds either way.
- **R18.11.85.** *Log.* At swap start the node SHALL log one debug line
  naming the swap, the maker coin and the choice. The choice appears in no
  RPC answer other than through the `Started` data of R18.11.82.

| Maker | Taker | Choice | What happens |
| --- | --- | --- | --- |
| Reloaded with this change | Reloaded with this change | multiplied | the maker payment locks for the multiplied figure; the taker requires at least that |
| Reloaded with this change | reference, or any node without the key | base | the maker builds the reference lock, and the reference taker's equality check passes |
| reference, or any node without the key | Reloaded with this change | base | the taker accepts the reference lock by the equality check, as a reference taker would |

> **Why asymmetric (informative).** Toward a counterparty without the key
> the halved margin of the code-quality finding under R18.11.5 stays as it
> is between two reference nodes; the reference's equality check leaves no
> other choice that still swaps (D18.11.1). Between two nodes that both
> declare the key the multiplied lock closes the gap, and the at-least
> check also lets a capable taker accept a maker whose `avg_blocktime` is
> smaller than its own, which the equality check refuses (the divergence
> note under R18.11.5).

> **Input for Chapter 59 (this note does not edit Chapter 59).** The row
> for the table of R59.4A.4: `| maker_lock_multiplied | Tendermint coin
> and token (Chapter 18) | This node builds the Tendermint maker payment
> with the multiplied maker lock and requires at least that lock from a
> maker payment, when both sides declare the key for the maker coin. |
> Chapter 18 R18.11.79 -- R18.11.84 |`. The sentence for R59.4A.1 that
> D18.11.4 option (a) asks for: a coin whose first value is empty sends one
> MessagePack nil as its first value when it sends a word. The family
> requires nothing, so R59.4C.1 needs no line for it ("for every other
> coin, nothing" already covers it).

> **Our side (informative, from this repository's tree).** Today the coin
> and the token send an empty value, decline a non-empty value, and decline
> every value while the swap switch is off (R18.11.34); the create message
> takes its seconds figure from the absolute locktime minus the current
> time, and the payment validation checks the hash lock (without regard to
> case), the sender, the receiver and the amount only (§18.11.10, first two
> differences). The protocol-information methods of this repository take no
> amount and no lock duration (Chapter 59 D1); R18.11.79 -- R18.11.81 need
> neither. Step S1 closes the first two differences of §18.11.10 through
> R18.11.83 and R18.11.84.

> **As-built note (2026-12-28; PR #756).** R18.11.79 -- R18.11.85 are built
> and stay behind the Tendermint swap switch. The coin and the token send
> the 25 bytes of R18.11.79; while the switch is on the acceptance check
> accepts every value (R18.11.80), so the decline of R18.11.34 and the
> sentence under *Our side* above no longer describe the code; while it is
> off the check declines every value. The choice (R18.11.81) is made in
> the match step of each role from the two values and is carried into the
> machine, which writes `maker_lock_multiplied` into the `Started` data
> only when it is `true` (R18.11.82). The machines hold the seconds figure
> of each payment (R18.11.83) and pass it to the coin through the send and
> validate operations that take a block lock; the operations without a
> block lock answer an error for this family, so no block count is derived
> from an absolute locktime and the clock. The payment validation makes
> every check of the table of R18.11.76, with the hash lock compared
> exactly and written in lower case, and the block count rule of
> R18.11.84. The seconds figure of the payment sent is also passed as the
> broadcast bound, which the send does not use; the timeout height bounds
> the inclusion.
> A pair with a Tendermint coin or token already starts the legacy
> machines (R18.11.61), and a test now holds it (T18.11.17, the part that
> needs no chain). The note on the refund deadline after R18.11.84 is not
> built; it is settled with the change that implements R18.11.17.

Tests (derivable from the rules above; the numbering continues apart from
T18.11.17 -- T18.11.21):

- **T18.11.22.** *Seconds figure and block count (R18.11.74, R18.11.75).*
  A pair of a Tendermint coin and a UTXO coin without notarization gives
  7,800 seconds; a pair with a coin whose orderbook ticker is `BTC` gives
  31,200 seconds under the settings form; an order that sets the
  notarization flag of its Tendermint coin gives 31,200 seconds. With
  `avg_blocktime` 6 the block counts are 1,300 and 5,200, for the maker
  and the taker payment alike under the reference rule.
- **T18.11.23.** *The choice (R18.11.81).* For a Tendermint maker coin and
  for a token maker coin: both values declare the key gives multiplied;
  only one declares it, neither does, a word with the key `false`, a word
  with unknown keys only, a truncated word, and absent values give base. A
  maker coin of another family with both values declaring the key gives
  base. A Tendermint taker coin with both values declaring the key gives
  base, and its taker payment carries the base block count. Buy and sell
  requests both locate the maker coin's member correctly.
- **T18.11.24.** *Protocol information and acceptance (R18.11.79,
  R18.11.80).* The coin and the token produce exactly the 25 bytes of
  R18.11.79, with the key `maker_lock_multiplied`, in the order
  announcement, `TakerRequest` and `MakerReserved`.
  With the switch on, the acceptance check accepts an absent value, an
  empty value, the word, a word with unknown keys and arbitrary bytes; with
  the switch off, it declines each of them. An orderbook entry with the word
  shows the account of its public key (T18.11.2).
- **T18.11.25.** *Saved choice (R18.11.82).* A record whose `Started` data
  holds `maker_lock_multiplied` `true` resumes with the multiplied lock
  without reading protocol information; a record without the member, and a
  reference record, resume with the base lock.
- **T18.11.26.** *Validation, one deviation at a time (R18.11.76,
  R18.11.84; mocked node).* A payment that satisfies every check passes.
  Each of these fails: two messages; another sender; another `to`; two
  coins; another denomination; an amount one base unit off; a `timestamp`
  other than 0; in the Iris dialect a non-empty other-chain field and
  `transfer` true; a node copy that differs; no transaction at the node; no
  HTLC record; state `Completed`; state `Refunded` (the last two with the
  unexpected-payment-state error). Under base, `time_lock` one block more
  and one block less each fail. Under multiplied, the base block count
  fails, the multiplied block count passes, and one block more passes. A
  create message written by this repository carries a lower-case hash lock.
- **T18.11.27.** *Lab rows against reference release binaries (R6
  observation, black box; swap switch on).* A Reloaded maker with a
  reference taker (`v2.6.0-beta` on netid 8762, `v3.0.0-beta` on netid
  6133): the maker payment's `time_lock` is the base block count and the
  swap completes; a reference maker with a Reloaded taker: the same; two
  Reloaded nodes: the maker payment's `time_lock` on chain is the
  multiplied block count, the taker payment's the base block count, and the
  swap completes. These are rows 1 to 3 of the plan's list of lab rows
  still owed.
