# Chapter 17 — Atomic-Swap V2 EVM Path & Contract Interaction

**Status:** driving-spec.

> **One-sentence claim:** the project's V2 atomic-swap protocol
> reaches EVM-native assets (ETH, ERC-20, ERC-721, ERC-1155) by
> driving two deployed Solidity contracts whose entry points
> implement the protocol's funding/payment split, on-chain
> reveal-on-spend, and atomic dex-fee delivery; the asset surface
> is integrated as the maker-side and taker-side branches of the
> project's V2 coin-trait families.

---

## 17.0 Executive Summary

The V2 atomic-swap protocol (described at chain-neutral level in
[Chapter 13](13-swap-version-negotiation.md) and the UTXO binding
in [Chapter 15](15-swap-v2-utxo-path.md)) needs a chain-side
representation on EVM chains. Unlike UTXO scripts, EVM gives no
in-transaction script slot for arbitrary commit/reveal logic, so
the protocol is realised by two purpose-built Solidity contracts
deployed once per supported EVM chain:

- A **maker-side payment contract** that locks the maker's funds
  under a payment id keyed on the protocol's lock time and secret
  hashes, and releases them either by reveal-of-secret (the taker
  spending) or by timelock (the maker reclaiming).
- A **taker-side payment contract** that holds the taker's deposit
  (which carries the dex fee) and the taker's payment, with a
  funding-vs-payment state split that lets the taker reclaim
  cheaply before the maker has confirmed the trade.

Both contracts expose typed entry points (one per asset class:
native coin, ERC-20, ERC-721, ERC-1155) that take the protocol
identifiers as call arguments. The contract recomputes the payment
id from those arguments so both sides converge on the same key in
the contract's payment-state mapping. Spend calls require the
caller to pass the counterparty's secret; the contract recomputes
its hash and rejects the call when it does not match the value
committed at payment time.

The Rust side of this chapter implements the project's V2 coin
traits (one for the maker side, one for the taker side) on the
project's EVM-coin type, dispatching each trait method to the
appropriate contract entry point through the ABI-encoded calldata
path that already exists for the V1 EVM swap surface. NFT support
is realised as a maker-side branch only: NFT-for-fungible-token
swaps use the NFT entry points on the maker side and the standard
fungible entry points on the taker side.

Permitted inputs that fix the shape of this chapter:

- EIP-20 (ERC-20 fungible-token interface).
- EIP-721 (ERC-721 non-fungible-token interface).
- EIP-1155 (ERC-1155 multi-token interface).
- The Solidity Contract ABI Specification (function selectors,
  argument encoding, event topic encoding).
- The Ethereum JSON-RPC `eth_call`, `eth_sendRawTransaction`,
  `eth_getLogs`, `eth_estimateGas`, and `eth_blockNumber` methods.
- The keccak-256 hash function (used for ABI selector derivation,
  event topic derivation, and the protocol's secret-hash check).
- The V2 atomic-swap protocol's chain-neutral state-machine shape,
  fixed in [Chapter 13](13-swap-version-negotiation.md) and
  reproduced for UTXO in [Chapter 15](15-swap-v2-utxo-path.md).

---

## 17.1 Why an EVM-specific V2 path exists

The V1 EVM atomic-swap path relies on a legacy contract whose
state model conflates funding with payment: there is no point at
which the taker can reclaim a deposit before the maker has acted.
The V2 protocol's funding-vs-payment split (necessary for early
abort, watcher rewards, and the dex-fee atomic-delivery property
fixed by [Chapter 8](08-fee-routing-engine.md) and
[Chapter 9](09-watcher-reward-infrastructure.md)) cannot be
expressed against the V1 contract; a new contract pair was
necessary.

The new contracts add, beyond the funding split:

1. **On-chain reveal-on-spend.** Each spend entry point takes the
   secret as a parameter; the contract recomputes the hash and
   accepts the call only when the recomputed hash matches the
   value committed at payment time. The secret is then visible
   in the spend transaction's calldata for the counterparty (and
   for any watcher) to recover.

2. **Dex-fee delivery in the same transaction as the taker
   payment claim.** The taker payment contract forwards the
   payment amount to the maker and the dex-fee amount to the
   network's fee-collection address atomically inside the same
   call frame, eliminating the V1 race between fee payment and
   payment release.

3. **NFT maker payments.** EIP-721 and EIP-1155 are supported as
   maker-side asset classes through dedicated entry points on
   the maker contract; the taker side remains fungible.

---

## 17.2 Contract architecture

Two contracts back the protocol; both are deployed once per EVM
chain and addressed from coin configuration.

### 17.2.1 The maker payment contract — `EtomicSwapMakerV2`

State map: `mapping(bytes32 => MakerPayment) public makerPayments;`

Entry points (signatures given by plain ABI types):

| Entry point                        | Behaviour                                                                 |
|------------------------------------|---------------------------------------------------------------------------|
| `ethMakerPayment`                  | Lock `msg.value` into a new `makerPayments[id]` entry (native coin).      |
| `erc20MakerPayment`                | Pull `amount` via `transferFrom` and lock under `makerPayments[id]`.      |
| `erc721MakerPayment`               | Receive an ERC-721 token; lock under `makerPayments[id]`.                 |
| `erc1155MakerPayment`              | Receive an ERC-1155 token (`amount` units); lock under `makerPayments[id]`.|
| `spendMakerPayment`                | Caller passes `makerSecret`; contract recomputes the hash, releases funds to caller (the taker). |
| `refundMakerPaymentTimelock`       | After `paymentLockTime`, maker reclaims.                                  |
| `refundMakerPaymentSecret`         | Cooperative abort: maker reclaims by revealing `takerSecret`.             |

Common arguments across all `*MakerPayment` entry points:
`(bytes32 id, address taker, bytes32 takerSecretHash, bytes32 makerSecretHash,
uint256 paymentLockTime)` plus the amount/token parameters
appropriate to the asset class.

### 17.2.2 The taker payment contract — `EtomicSwapTakerV2`

State map: `mapping(bytes32 => TakerPayment) public takerPayments;`

Entry points:

| Entry point                        | Behaviour                                                                                       |
|------------------------------------|-------------------------------------------------------------------------------------------------|
| `ethTakerPayment`                  | Lock `msg.value = paymentAmount + dexFee` into `takerPayments[id]` (native coin).               |
| `erc20TakerPayment`                | Pull `paymentAmount + dexFee` via `transferFrom` and lock.                                      |
| `takerPaymentApprove`              | (ERC-20 only) Confirm allowance; updates `takerPayments[id]` to *approved* state.               |
| `spendTakerPayment`                | Caller (the maker) passes `takerSecret`; contract sends `paymentAmount` to caller and `dexFee` to the network's fee-collection address. |
| `refundTakerPaymentTimelock`       | After `paymentLockTime`, taker reclaims everything.                                             |
| `refundTakerPaymentSecret`         | Cooperative abort: taker reclaims by revealing `makerSecret`.                                   |

Common arguments across `*TakerPayment` entry points:
`(bytes32 id, uint256 dexFee, uint256 paymentAmount, address maker,
bytes32 takerSecretHash, bytes32 makerSecretHash,
uint256 fundingLockTime, uint256 paymentLockTime)` plus token
address for the ERC-20 variant.

> *Status note (2026-12-26, KDF Spec Reader; passed the KDF Dirty
> Gate on 2026-12-26, measure 0.01). Who may call a release method, and whom it pays.* Source: the
> public ABI files of the maker, taker and NFT-maker contracts at the
> rows `v2.6.0-beta` and `v3.0.0-beta` of
> [chapter 02](02-baseline-state.md) §2.15A (identical at both), and the
> MIT-licensed contract source in the sibling public swap-contract
> repository at the row `etomic-swap dev (as of 2026-03-04)`. The rule
> below holds at every commit of that repository that contains the
> standalone version-two contracts. Whether the contracts deployed on a
> given chain were built from that source was not checked.
>
> *The rule.* Neither contract checks the caller against a stored
> address. When a payment is sent, the contract stores a 20-byte digest
> (RIPEMD-160) over the payment's terms. The terms are: the amount (on
> the taker contract also the dex fee), the taker's and the maker's
> addresses, both secret hashes, and the token address (zero for the
> native coin). On the NFT-maker contract the token id takes the place
> of the amount, and an ERC-1155 payment adds its unit count. A release
> call supplies those terms again, but the
> caller's own address always fills the slot of the party the method
> serves. A secret, where the method takes one, is hashed with SHA-256
> into its hash slot. If the recomputed digest differs from the stored
> one, the call reverts. So only the account named for that role at
> payment time can complete the call. A call from any other account
> reverts and moves nothing. That account pays its own gas; the
> payment stays as it was. Every release method pays the caller. No
> method takes a recipient argument, and none pays a third account.
>
> | Method | Caller must be | State required | Time condition | Pays |
> |---|---|---|---|---|
> | `spendMakerPayment` (taker claims the maker payment) | the taker the maker named | sent | none | the amount to the caller |
> | `refundMakerPaymentTimelock` | the maker who sent the payment | sent | at or after the payment lock time | the amount to the caller |
> | `refundMakerPaymentSecret` | the maker who sent the payment | sent | none | the amount to the caller |
> | `spendTakerPayment` (maker claims the taker payment) | the maker the taker named | approved | none | the amount to the caller, the dex fee to the fee address |
> | `refundTakerPaymentTimelock` | the taker who sent the payment | sent or approved | sent: at or after the funding lock time; approved: at or after the payment lock time | the amount plus the dex fee to the caller |
> | `refundTakerPaymentSecret` | the taker who sent the payment | sent (not after approval) | none | the amount plus the dex fee to the caller |
> | NFT spends, ERC-721 and ERC-1155 | the taker the maker named, and an externally owned account | sent | none | the token to the caller |
> | NFT refunds, timelock and secret | the maker who sent the payment | sent | timelock form: at or after the payment lock time; secret form: none | the token to the caller |
>
> The fee address is fixed when the taker contract is deployed
> (§17.7). `takerPaymentApprove` releases nothing, but the same rule
> holds for it: only the taker who sent the payment can approve it.
> The fungible methods do not refuse a contract account. The two NFT
> spends refuse any caller that is not the account that signed the
> transaction, so a contract cannot call them even for the taker.
>
> *Which secret each method takes.* `spendMakerPayment` and
> `spendTakerPayment` both take the **maker** secret.
> `refundMakerPaymentSecret` and `refundTakerPaymentSecret` both take
> the **taker** secret. The events that carry a secret are
> `TakerPaymentSpent` (the maker secret) and `TakerPaymentRefundedSecret`
> (the taker secret). `MakerPaymentSpent` and
> `MakerPaymentRefundedSecret` carry only the payment id.
>
> *Corrections to this chapter.* No cleared sentence is edited; the
> following statements are corrected here.
>
> - "Releases funds to caller" (§17.2.1) is right about the payee. But
>   the caller can only be the taker the maker named; it is not open to
>   any account that knows the secret.
> - §17.2.2 and §17.5.6 say the maker passes the taker secret to
>   `spendTakerPayment`. It passes the maker secret; the secret checked
>   there is the maker's.
> - §17.2.2 and §17.5.4 say the taker's secret refund reveals the maker
>   secret. It reveals the taker's own secret, and only before the
>   payment is approved.
> - §17.4.3 and §17.5.6 name keccak-256 as the secret hash the contract
>   checks. The contracts use SHA-256, as chapter 33's status note on
>   the 32-byte secret hash says. keccak-256 remains right for selectors
>   and event topics.
> - §17.0's "the counterparty's secret" holds for the taker's claim and
>   the maker's secret refund. The maker's claim takes its own secret,
>   and the taker's secret refund takes its own secret.
> - §17.0 and §17.4.1 say the contract recomputes the payment id. It
>   does not. The id is a key the payer chooses and the contract only
>   requires to be unused. The digest above is what ties a payment to
>   its terms.
> - §17.5.4 gates the taker's timelock refund on the payment lock time
>   alone. Before approval, the funding lock time governs.
> - §17.2.3 lists a secret in `MakerPaymentSpent` and in
>   `MakerPaymentRefundedSecret`. Neither carries one.
> - §17.5.7 describes the secret-extraction direction wrongly. The
>   maker secret reaches the taker through the maker's claim of the
>   taker payment: in its call data and in the `TakerPaymentSpent`
>   event. The taker then uses it to claim the maker payment. That
>   claim carries the same secret, which the maker already holds.
>
> *Reloaded.* Reloaded's version-two EVM calls already pass the maker
> secret to the maker's claim and the taker secret to the taker's secret
> refund, and check the 32-byte secret hash with SHA-256 (this
> repository's code, checked 2026-12-26). The errors above are in this
> chapter's text only.
>
> *For a version-two watcher (informative).* On EVM no third account
> can claim or refund a version-two payment for either party, not even
> with every secret known. A watcher for a version-two EVM leg would
> need a contract that accepts a non-party caller and pays the named
> party. That needs a contract redeployment, as §17.11 says of the
> reward; the reward argument alone would not be enough.

### 17.2.3 Events

Both contracts emit per-action events that consumers filter by
topic:

- `MakerPaymentSent(bytes32 id)`
- `MakerPaymentSpent(bytes32 id, bytes32 makerSecret)`
- `MakerPaymentRefundedTimelock(bytes32 id)`
- `MakerPaymentRefundedSecret(bytes32 id, bytes32 takerSecret)`
- `TakerPaymentSent(bytes32 id)`
- `TakerPaymentApproved(bytes32 id)`
- `TakerPaymentSpent(bytes32 id, bytes32 takerSecret)`
- `TakerPaymentRefundedTimelock(bytes32 id)`
- `TakerPaymentRefundedSecret(bytes32 id, bytes32 makerSecret)`

The on-disk ABI JSON files (one per contract) carry the canonical
ABI shape and are loaded at coin activation to drive calldata
encoding and event decoding.

> *Correction pointer (2026-12-26, KDF Spec Reader; passed the KDF
> Dirty Gate on 2026-12-26, measure 0.01).* At the reference rows `MakerPaymentSpent` and
> `MakerPaymentRefundedSecret` carry only the payment id. The secret
> fields are in the two taker-contract events listed above; the status
> note of this date after §17.2.2 says which secret each one carries.
> No sentence of this section is changed.

---

## 17.3 ABI files

Two JSON files capture the maker- and taker-contract ABIs
(function signatures, event signatures, parameter types). They
are loaded at coin activation by the project's standard ABI loader
and used to encode calldata and decode event payloads.

The files are *factual content* (machine-derivable from the
Solidity source) and ride under the same Conditions E/F licensing
treatment used for other contract ABIs in the tree — see
[Chapter 29 — License conditions E and F](29-license-conditions-e-f.md).

---

## 17.4 Maker-side coin-trait implementation

The project's V2 maker-side coin trait carries five methods
(payment send, payment validate, payment spend, payment refund by
timelock, payment refund by secret); the trait's chain-neutral
shape is set by [Chapter 15](15-swap-v2-utxo-path.md) and shared
across all V2-capable coin families.

The EVM implementation of each method:

### 17.4.1 Payment send

1. Derive `swapId` from the protocol-fixed combination of
   `paymentLockTime` (big-endian) and `makerSecretHash`. The
   contract recomputes the same id from the call arguments so
   both sides converge on the same key in `makerPayments`.
2. Branch on the EVM asset class:
   - Native coin → call `ethMakerPayment(id, taker,
     takerSecretHash, makerSecretHash, paymentLockTime)` with
     `msg.value = paymentAmount`.
   - ERC-20 → call `erc20MakerPayment(id, token, amount, taker,
     takerSecretHash, makerSecretHash, paymentLockTime)` after the
     usual `approve` flow.
   - NFT → dispatch to the maker contract's `erc721MakerPayment`
     or `erc1155MakerPayment` entry point per token standard
     (§17.9).
3. Sign and broadcast; return the signed transaction.

### 17.4.2 Payment validate

Given a signed transaction and the negotiation parameters, the
validator (the taker, in protocol terms):

1. Decodes the tx input via the loaded ABI; asserts the method
   selector matches one of the four `*MakerPayment` selectors.
2. Asserts decoded arguments match negotiation:
   `(takerSecretHash, makerSecretHash, paymentLockTime, taker)`.
3. Asserts `msg.value` (native coin) or `amount` (ERC-20) equals
   the expected payment amount.
4. Reads `makerPayments[id]` via `eth_call` and asserts the state
   is `Sent` (funds locked, not yet spent or refunded).

### 17.4.3 Payment spend

Called by the taker once they observe a valid maker payment and
have learned the maker secret (from the cooperative-spend tx —
§17.5.7). Builds and broadcasts a `spendMakerPayment(id, amount,
makerSecret, taker, ...)` call. The contract recomputes
`keccak256(makerSecret)` and accepts the call iff it equals the
committed `makerSecretHash`.

### 17.4.4 Refund paths

- *Timelock refund* — precondition `block.timestamp >=
  paymentLockTime`; the contract releases funds to the maker.
- *Secret refund* — cooperative abort. The maker passes the
  *taker* secret (which the maker learned via the cooperative-spend
  protocol); the contract recomputes the hash and releases.

> *Pointer (2026-12-26, KDF Spec Reader; passed the KDF Dirty Gate on
> 2026-12-26, measure 0.01).* Both refunds and the taker's claim of §17.4.3 succeed only when the
> caller is the party the method serves, and they pay only that
> caller. The secret hash checked is SHA-256. See the status note of
> this date after §17.2.2. No sentence of this section is changed.

---

## 17.5 Taker-side coin-trait implementation

The project's V2 taker-side coin trait carries 15 methods; the
taker side has more surface than the maker side because of the
funding-vs-payment split and the EVM-specific approval step. Each
method's role:

| Trait role                                  | EVM behaviour                                                                |
|--------------------------------------------|-------------------------------------------------------------------------------|
| Send funding                                | Call the `*TakerPayment` entry point appropriate to the asset class.          |
| Validate funding                            | Decode calldata + read `takerPayments[id]` state.                             |
| Refund funding by timelock                  | Use the consolidated funding+payment timelock-refund path (§17.5.4).          |
| Refund funding by secret                    | Cooperative abort by revealing the maker secret.                              |
| Search for funding spend                    | Poll `eth_getLogs` for the matching state-transition event (§17.5.5).         |
| Generate funding-spend preimage             | EVM stub: return the RLP-encoded funding tx as the "preimage"; dummy signature (§17.5.1). |
| Validate funding-spend preimage             | EVM stub: always `Ok` (§17.5.1).                                              |
| Sign and send funding spend                 | ERC-20 only: call `takerPaymentApprove(id)` to promote funding → payment (§17.5.2). Native-coin path is a no-op-equivalent. |
| Refund combined funding+payment             | EVM-specific timelock refund that handles both states in a single call (§17.5.4). |
| Generate payment-spend preimage             | EVM stub: returns `Ok` with empty preimage.                                   |
| Validate payment-spend preimage             | EVM stub: always `Ok`.                                                        |
| Skip payment-spend preimage                 | Returns `true` — the state machine skips the preimage exchange.               |
| Sign and broadcast payment spend            | Maker action: call `spendTakerPayment(id, amount, takerSecret, ...)` (§17.5.6).|
| Find payment-spend tx                       | Log polling for `TakerPaymentSpent` (§17.8).                                  |
| Extract secret from payment-spend tx        | Decode `takerSecret` from the spend tx calldata (§17.5.7).                    |

### 17.5.1 EVM "no real preimage" optimisation

The UTXO V2 protocol uses a preimage-exchange round so the taker
can partial-sign a transaction that the maker completes. EVM
cannot work the same way because every signed tx is already
broadcast-ready — there is no "preimage + partial sig" intermediate.
The trait implementation handles this by returning the RLP-encoded
funding tx as a stand-in preimage, accepting any value at validate
time, and instructing the state machine (via the
skip-payment-spend-preimage trait method returning `true`) to skip
the preimage round entirely. This is the correct behaviour for
EVM and is intentional, not a stub.

Those stand-in preimage bytes are a *serialized counterparty
transaction*, so the receiving side reads them through the
foreign-transaction decoding contract of
[Chapter 35](35-evm-v2-activation-rpcs.md) §35.6A, not through a
legacy-only reader. Which serialized form arrives is decided by the
sender's swap gas-fee policy (ch. 35 R35.6.3), by how that peer
activated the coin, and by that peer's per-coin cap on the emitted
transaction type (ch. 35 R35.6.7, D35.7 and the note after
R35.6A.19; a reference build and Reloaded both honour the cap and
differ only in what an absent key means): a peer on any non-legacy tier produces an EIP-2718 typed
envelope rather than an untyped legacy transaction. None of that may
narrow what the receiving side accepts (ch. 35 R35.6A.19). The same
applies to every other step of this chapter that reads a
counterparty's serialized transaction rather than its decoded
calldata.

### 17.5.2 The `takerPaymentApprove` step (ERC-20 only)

For ERC-20 tokens, `erc20TakerPayment` deposits funds into the
contract but leaves them in a *funding* state. The taker must
follow up with `takerPaymentApprove(id)` to promote the funds to
a *payment* state, which the maker can then claim via
`spendTakerPayment`. For native coin the funding and payment
states are unified — no separate approval call is needed.

The approval call exists because the ERC-20 path requires an
explicit allowance update before the contract can move tokens to
the fee-collection address inside `spendTakerPayment`.

In trait terms this is reached through the
"sign and send funding spend" entry from §17.5's table, which
branches on the asset class internally rather than being a
distinct trait method.

### 17.5.3 Funding-send and funding-validate

*Funding send* selects the `*TakerPayment` ABI entry point per
asset class, packs the arguments `(id, dexFee, paymentAmount,
maker, takerSecretHash, makerSecretHash, fundingLockTime,
paymentLockTime[, tokenAddr])`, signs the transaction, and
broadcasts it. For native coin, `msg.value = paymentAmount +
dexFee`; for ERC-20, `msg.value = 0` and the contract pulls
tokens via `transferFrom` (the taker's allowance must already
cover `paymentAmount + dexFee`).

*Funding validate* decodes the broadcast tx's calldata, asserts
the method selector and arguments match negotiation, and reads
`takerPayments[id]` via `eth_call` to confirm the on-chain state
is `Sent`.

### 17.5.4 Refund paths

- *Combined timelock refund* — invoked when `block.timestamp >=
  paymentLockTime` and no spend has been observed. Calls the
  contract's `refundTakerPaymentTimelock(id)`. On EVM the
  funding and payment states share a single refund path; the
  contract handles both cases (funding-only and funding+payment)
  from one entry.
- *Secret refund* — cooperative abort. The taker calls
  `refundTakerPaymentSecret(id, makerSecret)`; the contract
  recomputes the hash and releases.

> *Correction pointer (2026-12-26, KDF Spec Reader; passed the KDF
> Dirty Gate on 2026-12-26, measure 0.01).* The secret refund takes the taker's own secret, not the
> maker secret, and is accepted only before the payment is approved.
> Before approval, the timelock refund waits for the funding lock time;
> after approval, for the payment lock time. Both refunds pay only the
> taker that sent the payment, as its caller. See the status note of
> this date after §17.2.2. No sentence of this section is changed.

### 17.5.5 Searching for the funding spend

Given a funding tx hash, polls `eth_getLogs` for the matching
`TakerPaymentApproved` event (ERC-20 path) or scans subsequent
blocks for the state transition (native-coin path). Returns a
funding-spend descriptor when found; `None` otherwise. The
lookback range is bounded by the funding tx's confirmation
block.

### 17.5.6 Payment spend (maker action)

Called by the **maker** to claim the taker's payment. Builds and
broadcasts `spendTakerPayment(id, paymentAmount, takerSecret, ...)`.
The contract recomputes `keccak256(takerSecret)`, asserts it
equals `takerSecretHash`, then forwards `paymentAmount` to the
caller and `dexFee` to the network fee-collection address — both
transfers happen atomically in the same call frame.

### 17.5.7 Reveal-on-spend and secret extraction

When the taker calls `spendMakerPayment(id, ..., makerSecret, ...)`,
the maker observes the broadcast tx, decodes its calldata via the
loaded ABI, and extracts the `makerSecret` argument. This is the
EVM analogue of the UTXO "secret-in-script_sig" reveal. The
symmetric path extracts the `takerSecret` from a maker-issued
`spendTakerPayment` calldata.

> *Correction pointer (2026-12-26, KDF Spec Reader; passed the KDF
> Dirty Gate on 2026-12-26, measure 0.01).* This section and §17.5.6 are corrected by the status
> note of this date after §17.2.2. The maker's `spendTakerPayment`
> takes the maker secret, checked against its SHA-256 hash. It reveals
> that secret in its call data and in the `TakerPaymentSpent` event,
> and the taker reads it from there. The contract pays the claim only
> to the maker the taker named, as its caller. No sentence of either
> section is changed.

---

## 17.6 Native-coin vs ERC-20 differentiation

| Aspect                       | Native coin                                          | ERC-20                                                                                  |
|------------------------------|------------------------------------------------------|-----------------------------------------------------------------------------------------|
| Funds movement               | `msg.value` carries amount                           | `approve()` + `transferFrom()` inside the contract                                       |
| Maker payment entry          | `ethMakerPayment(...)`                               | `erc20MakerPayment(...)` with `token` argument                                          |
| Taker payment entry          | `ethTakerPayment(...)`, `msg.value = amt + fee`      | `erc20TakerPayment(...)`, no `msg.value`; tokens pulled via `transferFrom`              |
| Approval round               | None                                                 | `takerPaymentApprove(id)` between funding and payment states                            |
| Fee delivery                 | Contract forwards from `msg.value` on `spendTakerPayment` | Contract `transferFrom` taker's allowance, then `transfer` to fee address          |
| Dust / minimum               | Network-level gas floor                              | Token-contract-specific (no on-chain dust rule)                                          |

Each trait method's implementation branches on the EVM asset
class to select the appropriate entry point and pack the matching
argument list.

---

## 17.7 Dex-fee delivery

The V2 EVM contracts accept a flat `dexFee` `uint256` argument on
the `*TakerPayment` entry points and forward the entire amount to
the network's fee-collection address on `spendTakerPayment`. The
EVM path delivers only the `Standard` dex-fee shape, or a `dexFee`
of zero when the descriptor is `NoFee`.
[Chapter 16](16-swap-v2-pre-burn-output.md) fixes that the factory
returns `Standard` for an EVM taker coin, or `NoFee` under the waiver
of chapter 16 R7 or the netid-8762 version-two KMD-pair exemption of
chapter 16 R12B. The `WithBurn` variant therefore never reaches an EVM
contract argument, and the `dexFee` argument is the descriptor's fee
amount. Extending pre-burn to the EVM contracts
requires the ABI to grow `burnAmount` and `burnAddress`
parameters; that change is out of scope here.

> **Fee-collection-address resolution contrasts with the UTXO V2
> path (informative).** On this path the fee-collection address is
> a constructor argument of the deployed taker-payment contract —
> fixed once, on chain, at contract-deployment time. The project's
> Rust coin implementation never resolves or passes a
> fee-collection address for a V2 EVM call; only the `dexFee`
> amount travels in the calldata, and the deployed contract routes
> it to its own baked-in address. There is therefore no per-swap,
> per-network address-resolution step on this path for a
> network-identifier mismatch to corrupt. This is a structural
> contrast, not a parity gap, with the version-two
> unspent-transaction-output path, where the fee-collection address
> *is* resolved per swap by Rust code building an explicit output —
> and where [Chapter 29 §29.1.4](29-license-conditions-e-f.md#2914-the-fee-routing-logic-is-independently-re-expressed)
> records a code-quality finding that one such builder resolves the
> address from a deprecated global fixed to network identifier
> `8762` instead of through the active network's `NetConfig`. That
> finding is scoped to the unspent-transaction-output builder; it
> does not apply to this chapter's contracts.

---

## 17.8 Event monitoring

Finding a taker-payment spend uses an `eth_getLogs` filter over:

- the deployed taker-payment contract address,
- topic 0 = `keccak256("TakerPaymentSpent(bytes32,bytes32)")`,
- topic 1 = the `swapId`,
- a block range starting at the funding-tx confirmation block.

Once a matching log is found, the txhash is fetched and the
calldata decoded for the secret. Confirmations are tracked via
the standard `eth_blockNumber` polling mechanism shared with the
V1 EVM path. The symmetric pattern (a different topic, the
maker-payment contract address) covers `MakerPaymentSpent`.

Every `eth_getLogs`, `eth_blockNumber` and transaction read named in
this section is issued under the multi-node access contract of
[Chapter 35](35-evm-v2-activation-rpcs.md) §35.1.F (per-request failover
including on a JSON-RPC error body, sticky last-good node, 10 s per-node
cutoff, host-only node naming), and every signed swap transaction this
chapter broadcasts follows R35.1.12 there.

**R17.8.1. Bounded log windows (Reloaded-original, 2026-11-05).** Every
`eth_getLogs` that an EVM swap path issues covers at most `W` blocks, the
inclusive range `[from, from + W − 1]`. That includes V1 (the payment-sent,
spend and refund events, and the wait for a payment's spend) and V2 (this
section). A longer range is searched as consecutive windows that neither
overlap nor skip a block. `W` starts at the coin's `logs_block_range` (coins
file, default 1,000) and never rises above it.

> **Status note (2026-12-14, Spec Reader addition; to R17.8.1).** Two
> points R17.8.1 leaves open. Item 1 states Reloaded's behavior and the
> reference's, which are the same; item 2 is guidance to an operator. No
> existing sentence is changed.
>
> 1. *Where a token's window comes from.* A token that is activated
>    together with its platform, or added later to a platform that is
>    already enabled, takes `logs_block_range` from the platform's coins-file
>    entry; the token's own entry is not read for it. Only the legacy
>    single-coin activation of a token reads the token's own entry. Both
>    implementations follow this split; for the reference it holds at the
>    rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A. No
>    activation-request field sets the window, in either.
> 2. *A value for a node that limits its ranges.* For the same
>    `logs_block_range`, the reference's payment-sent query and its one-shot
>    search for a spend or a refund ask one block more per request than
>    Reloaded does (chapter 39 R39.11.5A.5); its wait for a spend asks the
>    same number of blocks as Reloaded (the status note of 2026-12-14 after
>    R17.8.4). For a node that answers at most N blocks per request, a value
>    of N therefore works for Reloaded but not for every request of the
>    reference, which does not narrow a refused range. A value of N − 1
>    works for both. The value is a request size only: no peer sees it.

**R17.8.2. Shrinking on a range refusal.** When a window fails on every node
with an answer that refuses its size, `W` shrinks and the window is retried at
once. An answer refuses the size when its JSON-RPC error code is -32005, or
when its message names a block range or a limit ("range", "limit",
"too large", "exceed" or "more than"). A bare -32602 without such a phrase is
an ordinary failure: it can come from a malformed request of our own, and
shrinking would hide that.
- `W` shrinks to the block count the message names, when it names one below
  `W`; otherwise to half of `W`; never below 1.
- The reduced `W` holds for the rest of the coin's session. Its first
  reduction is logged once at WARN, naming the coin, the new `W` and the node
  by host only (Chapter 35 §35.1.F).
- The window in effect is logged at INFO once, when the coin first queries
  logs, and again at INFO on every change of `W`, with its value. A node
  operator can therefore read it at the default log level.
- Any other failure keeps `W` and is retried as before.

> **Status note (2026-12-11, Reloaded-original, clean side; maintainer
> decisions of 2026-12-11 and 2026-12-12).** R17.8.2 was written for a window
> that fails on every node. Since the agreed reads of chapter 51 §51.6G (R100)
> a node is also asked for logs on its own. Some public nodes refuse
> `eth_getLogs` outright, with code -32005 for every range, one block included.
> Such a node, asked on its own, took `W` down to 1 for the whole coin session.
> Where this note differs from R17.8.2, this note holds. No existing sentence
> is changed.
>
> 1. *`W` shrinks only to a size that was answered.* A refusal of a
>    window's size does not change `W`. The query asks again at once, from
>    the same first block, with a smaller range: at most the block count the
>    message names, when that is below the blocks the refused request
>    covered; otherwise at most half of those blocks; never below one block.
>    When such a request is answered, its block count becomes `W` if it is
>    below the `W` in force, with the INFO line and the once-per-session
>    WARN line of R17.8.2. The rest of the range is searched with it.
> 2. *A refusal of a single block is an ordinary failure.* When a request
>    that covers one block is refused, `W` stays as it is and the query
>    fails. This holds on the failover path, which by then has asked every
>    node of the list, and for a node asked on its own.
> 3. *A node that refuses a single block is skipped for log reads.* This
>    holds for the reads that ask one node on its own. The node is
>    remembered for the coin session; a token shares the memory with its
>    platform. For 600 s after the refusal a log read of that node fails
>    without a request. The first read after that time asks the node for
>    the first block of its range only. When the node answers, it is no
>    longer skipped, and the read goes on with the rest of its range under
>    `W`; no block is asked twice and none is left out. When it refuses,
>    it is skipped for another 600 s from that refusal. One read at a time
>    makes this try; a read that comes meanwhile fails as a skipped one
>    does. When the try ends without an answer and without a refusal, the
>    node stays skipped and the next read tries again. In an agreed read a
>    node whose log read fails counts as a node without an answer, and the
>    next candidate is asked. The failover path keeps no such memory: it
>    moves on to the next node by itself.
> 4. *Log lines.* In the form of [chapter 35](35-evm-v2-activation-rpcs.md)
>    R35.1.16 (ticker of the node list, host, list position): one WARN line
>    when a node is skipped for the first time in the coin session, with
>    the node's answer; one INFO line each time a skipped node answers its
>    try and serves logs again. A later skip of the same node is logged at
>    DEBUG. The transport's own WARN line of a node that answered with an
>    error (chapter 35 R35.1.15) is written for the first refused request
>    of a node asked on its own. For the requests that follow while the
>    node has a next size (item 6), and for the single-block request that
>    tries a skipped node again, that line is written at DEBUG. A node that
>    refuses every range therefore writes two WARN lines when it is first
>    met: the transport's line and the line of its skip. When one of those
>    requests is answered with an error that is no refusal of the size, the
>    read writes that line at WARN itself and returns the error; the node's
>    next size and its skip stay as they are.
> 5. *Kept as it was.* What counts as a refusal of the size (the code and
>    the phrases of R17.8.2), the start value of `W` and its lower bound,
>    R17.8.1, R17.8.3 and R17.8.3a are unchanged. A read of one node is
>    still bounded in time as before.
> 6. *The descent of a node asked on its own outlives the read.* A read of
>    one node can reach its time bound before a smaller request is
>    answered, when the node answers slowly. So for such a node the size of
>    item 1 is kept in the coin's window state from the moment the refusal
>    is seen: the node's next size. The next read of that node asks at most
>    that size while it is below `W`; a next size at or above `W` is
>    dropped. An answered request that covered at least the next size makes
>    its block count `W` by item 1 and ends the next size; an answered
>    request that covered fewer blocks, because the rest of the range was
>    shorter, changes neither. A refusal of more than one block gives a
>    size by the rule of item 1, and the node keeps the smaller of that
>    size and the next size it has, so the next size never grows; a
>    refusal of one block ends it, and item 3 applies. The next size has no
>    time limit. Each refusal that sets it is logged at DEBUG in the form of
>    item 4. The failover path keeps the size of item 1 within one query, as
>    before.
>
> A log line is not peer-visible and no request to a node changes its form,
> so no switch exists. Whether the reference handles such a node was not
> checked. Detail: PR #594.

> **Status note (2026-12-14, Reloaded-original, clean side; maintainer
> decision of 2026-12-14).** By the note of 2026-12-11, a smaller range that
> one node answered became `W` of the whole coin, so one node with a low
> limit made every node of the coin search in small windows. A node that is
> asked on its own now has a window of its own. Where this note differs
> from the note of 2026-12-11, this note holds. No existing sentence is
> changed.
>
> 1. *The window of a node.* For the reads that ask one node on its own,
>    the block count of an answered smaller request (items 1 and 6 of the
>    note of 2026-12-11) becomes the window of that node when it is below
>    the window the node has. It does not change `W`. A node without a
>    window of its own asks at most `W`.
> 2. *Its bounds and its life.* The window of a node is never above `W`,
>    never below 1 and never grows. It is kept in the coin's window state
>    for the coin session, per node; a token shares it with its platform.
> 3. *The next size.* Item 6 of the note of 2026-12-11 holds with the
>    window of the node in the place of `W`: the node's next size is used
>    while it is below the node's window, and an answered request that
>    covered at least the next size makes its block count the window of the
>    node.
> 4. *`W` of the coin.* The failover path reduces `W` as R17.8.2 and item 1
>    of the note of 2026-12-11 state. A reduced `W` is the upper bound of
>    every node's window from then on.
> 5. *The search of a node's record* (the status note of 2026-12-13 after
>    R17.8.3a) cuts its windows by the window of the node it asks. The
>    blocks a node has scanned, the low end and the progress text are as
>    that note states them.
> 6. *Log lines.* In the form of [chapter 35](35-evm-v2-activation-rpcs.md)
>    R35.1.16: one WARN line when a node's window is reduced for the first
>    time in the coin session, with the new window; a later reduction of
>    the same node is logged at INFO. The lines of R17.8.2 about `W` are
>    written for a change of `W` only.
> 7. *Kept as it was.* What counts as a refusal of the size, the skip of a
>    node that refuses a single block, the time bound of a read, the
>    failover path and the form of every request.
>
> A log line is not peer-visible and no request to a node changes its form,
> so no switch exists. The reference's behavior on this point was not
> checked.

> **Status note (2026-12-19, Reloaded-original, clean side; maintainer
> request of 2026-12-19).** *Log reads that converge and remember.* Public
> nodes showed three gaps. A node that refuses a range slowly never kept a
> smaller size, because one time bound covered every request of a window. A
> node that does not serve `eth_getLogs` at all was asked again on every read
> of the failover path. And a node's first descent wrote more than one WARN
> line. Where this note differs from the notes of 2026-12-11 and 2026-12-14
> above, this note holds. No existing sentence is changed.
>
> 1. *A time bound per request.* A read of one node bounds each request it
>    sends by the per-node cutoff of [chapter 35](35-evm-v2-activation-rpcs.md)
>    §35.1.F (10 s), and no longer bounds all the requests for one window
>    together. The read as a whole stays bounded by its caller.
> 2. *A refusal that comes late.* A request that the cutoff ends for its read
>    goes on until the node's own exchange timeout of chapter 35 (30 s after
>    its start). If it then ends with a refusal of the size of more than one
>    block, it sets the node's next size by item 1 of the note of 2026-12-11.
>    Any other ending, an answer included, changes nothing. At most one such
>    request runs per node. It ends when the coin is deactivated or the node
>    is stopped. A request of a coin instance that is not the active one of
>    its ticker is not kept.
> 3. *Logs not served.* For log reads, a node is either *serving* or
>    *refused*. Every node starts as serving; a token shares the state with
>    its platform. A node becomes refused when:
>    - it refuses the size of a request of one block (R17.8.2); or
>    - it answers `eth_getLogs` with JSON-RPC code -32601; or
>    - its message names the method together with "not found", "does not
>      exist", "not supported", "unsupported", "disabled" or "not available".
>
>    This replaces item 3 of the note of 2026-12-11, its 600 s included:
>    - A read that asks a refused node on its own fails without a request.
>      In an agreed read, that node counts as a node without an answer.
>    - The failover path asks a refused node for logs only after every node
>      that serves logs, and before the nodes that node health asks last
>      (chapter 35). For the other methods, its place in the list does not
>      change.
>    - The failover path returns the error of the last node it asked. When
>      that is a refusal of logs while another node of the same request
>      refused the size of more than one block, the descent goes on from the
>      smallest size such a refusal gave.
>    - One hour after the refusal, the first read that asks the node on its
>      own asks it for the first block of its range only, one read at a time.
>      An answer makes the node serving again, and the read goes on with the
>      rest of its range. A refusal keeps the node refused for another hour.
>      Any other ending leaves the node refused, and the next read tries
>      again.
>    - An answered log request of the failover path also makes a refused
>      node serving.
> 4. *What never makes a node refused.* A refusal of the size of more than
>    one block only lowers the node's size, as before.
>
>    An answer whose message says that the blocks asked are pruned or too old
>    is no refusal of the size and does not make the node refused. It is an
>    ordinary failure of that request. Such a message names one of
>    "pruned", "missing trie node", "header not found", "too old" or
>    "ancient", or the word "history" together with "not available" or
>    "unavailable". This phrase set is checked before the size phrases of
>    R17.8.2.
>
>    The same holds for an answer whose message says that the node limits
>    the rate or the number of requests, whatever its code. Such a message
>    names one of "rate limit", "rate-limit", "ratelimit", "request rate",
>    "too many requests", "request count", "credits", "quota" or
>    "throttl". This phrase set is also checked before the size phrases.
>    A bare "limit exceeded" without one of these phrases stays a refusal of
>    the size.
> 5. *Log lines.* All lines are in the form of chapter 35 R35.1.16.
>    - *One WARN at the first descent.* A node's first descent in the coin
>      session writes exactly one WARN line. That is the line of its first
>      smaller window (item 6 of the note of 2026-12-14), or the line of its
>      refusal when the node becomes refused first. No later window or
>      refusal of the node in the session writes a WARN line.
>    - *The transport's line.* Its own error line (chapter 35 R35.1.15) is
>      written at DEBUG for every answer that is a refusal of the size or a
>      refusal of logs, both for a node asked on its own and on the failover
>      path.
>    - *Changes of `W`.* On the failover path, the WARN line of the first
>      reduction of `W` (R17.8.2) is the only WARN line of a descent.
>    - *A refused node.* It writes one INFO line when it serves logs again. A
>      later refusal of the same node is logged at DEBUG.
>    - *Other errors.* An error that is no refusal keeps the transport's WARN
>      line.
> 6. *Kept as it was.* These stay unchanged:
>    - the code and the size phrases of R17.8.2;
>    - the next size and the window of a node, apart from item 2;
>    - `W` and its bounds, R17.8.1, R17.8.3 and R17.8.3a;
>    - the form of every request.
>
> The agreed spend read of a V2 payment asks each node on its own through
> the same reads, so items 1 to 5 hold for it too. The other V2 log reads go
> over the failover path, which asks refused nodes last. A log line is not
> peer-visible and no request to a node changes its form, so no switch
> exists. The reference's behavior on these points was not checked. Test
> rows T17.8.20 to T17.8.25.

> **Status note (2026-12-21, Reloaded-original, clean side).** *Logs through a
> filter.* Some public nodes refuse every `eth_getLogs` request, even one of
> one block, but serve the same logs through a filter: `eth_newFilter` with
> the same range, address and topics, then `eth_getFilterLogs`. Under the note
> above such a node stays refused. This note adds a second way to read logs
> from a refused node. Where it differs from the note above, this note holds.
> No existing sentence is changed.
>
> 1. *When.* The filter route is used only for a node whose logs state is
>    refused (item 3 of the note above). A serving node never sends a filter
>    request. A refusal of the size of more than one block lowers the node's
>    size, as before.
> 2. *The read.* For one log request of the range `from` to `to` on one node:
>    1. `eth_newFilter` with the same `fromBlock`, `toBlock`, `address` and
>       `topics` as the `eth_getLogs` request it replaces. Both block numbers
>       are numbers, never a tag such as `latest`.
>    2. `eth_getFilterLogs` with the filter id.
>    3. `eth_uninstallFilter` with the filter id. It is sent after every read
>       that got an id long enough for item 3, also after a failure of step 2,
>       and the read does not wait for it. Its answer and its failure are
>       ignored. It is background work of the coin and ends when the coin is
>       deactivated or the node is stopped.
>
>    All three requests go to the same node, never over the failover path: a
>    filter exists only on the node that installed it.
>
>    For the time bound of item 1 of the note above, the wait for the slot
>    (item 7), `eth_newFilter` and `eth_getFilterLogs` count together as one
>    request. A read that goes on after that bound ends 30 s after its start
>    at the latest, the wait for the slot included, as item 2 of the note
>    above says for a late request.
> 3. *The answer is checked before it is used.* A gateway that spreads
>    requests over several backends can hand a filter id to a backend that
>    holds another client's filter.
>    - A filter id with fewer than 16 hex digits after `0x` makes the filter
>      route of the node *not usable* (item 6), without steps 2 and 3. Such an
>      id is not uninstalled, because on another backend it can name another
>      client's filter.
>    - An answer of `eth_newFilter` that is no `0x` text of hex digits, and an
>      answer of `eth_getFilterLogs` that is no list, make the route not
>      usable.
>    - Every log returned must match the request: its address is the requested
>      address; at each topic position the request names, its topic is one of
>      the requested values; its `blockNumber` lies within `from` to `to`; and
>      `removed` is not true. A log without a `blockNumber` does not match.
>    - One log that does not match makes the whole answer a failure, and the
>      filter route of the node not usable.
>    - Limit: an empty answer of another filter cannot be told apart by these
>      checks. The length of the id, and the agreement of the nodes in
>      chapter 51 R100, bound it.
> 4. *Where.* The route sits inside the read of one node, at the place where
>    that read would send `eth_getLogs`, with the same `from` and `to`. So
>    every read of one node uses it: the direct reads of V1 and V2, the agreed
>    spend read, and the failover path. The agreement of chapter 51 R100, the
>    tips, the depth and the setting `swap_evidence_allow_single_host` apply
>    to its answer unchanged. No other path sends `eth_newFilter`. This
>    changes item 3 of the note above:
>    - A read that asks a refused node on its own reads it through the filter
>      route, unless that route is not usable. Only then does the read fail
>      without a request, and an agreed read count the node as a node without
>      an answer. The read during which a node becomes refused still fails;
>      the filter route is used from the next read on.
>    - The failover path still asks a refused node last. When its turn comes,
>      its log request goes over the filter route, unless that route is not
>      usable. When the path ends with a failure of that route, while another
>      node of the same request refused the size of more than one block, the
>      descent goes on from the smallest size such a refusal gave, as item 3
>      of the note above says for a refusal of logs. While the route is not
>      usable, the node is asked with `eth_getLogs`, as before.
>    - An answer through the filter route never makes the node serving.
>    - One hour after the refusal, a read still tries the node's first block
>      with `eth_getLogs` first (item 3 of the note above). When that try does
>      not make the node serving, the read goes on through the filter route.
>    - While the filter route is unknown or works, such a try is made at most
>      once an hour, counted from the start of the last try, however that try
>      ended: by a refusal, a rate limit, a time bound, a failure of the
>      transport, or because its read was dropped. In between, the reads go
>      straight to the filter route. While the route is not usable, the next
>      read tries again after such an ending, as item 3 of the note above
>      says.
> 5. *Errors.* An error answer of any of the three requests is sorted in the
>    order of the note above: lookback, then rate limit, then size, then not
>    served, then other.
>    - A lookback answer is an ordinary failure, and sets the node's lookback
>      as [chapter 35](35-evm-v2-activation-rpcs.md), status note of
>      2026-12-19 after T35.56, item 4, says for a log read.
>    - A rate-limit answer is an ordinary failure.
>    - A refusal of the size of more than one block lowers the node's size by
>      the descent of the note of 2026-12-11; the filter route reads in the
>      node's window like `eth_getLogs`. A refusal of the size of one block
>      makes the filter route not usable and removes the node's next size, as
>      it does for `eth_getLogs`. So a later try of the route asks the node's
>      whole window again.
>    - A not-served answer, or any other error answer, of `eth_newFilter`
>      makes the filter route not usable. So does an answer of
>      `eth_getFilterLogs` whose message names "filter not found", and a
>      not-served answer of `eth_getFilterLogs`.
>    - Every other ending is an ordinary failure of that read: another error
>      answer of `eth_getFilterLogs`, a time bound that ends a request, and a
>      failure of the transport.
> 6. *The state of the route.* Each node has a filter state: *unknown*,
>    *works* or *not usable since* a time. A token shares it with its
>    platform, like the logs state.
>    - It starts unknown. It becomes works after an answer of
>      `eth_getFilterLogs` whose logs pass item 3.
>    - It becomes not usable on one answer of the kinds of items 3 and 5. A
>      later answer that works does not undo it within the hour, because a
>      gateway can answer some filters and lose others.
>    - One hour after it became not usable, the first read that would use the
>      route tries it again, one read at a time. A read that works makes it
>      works. An answer of the kinds of items 3 and 5 keeps it not usable for
>      another hour. Any other ending leaves it not usable, and the next read
>      tries again.
>    - An answer that comes after the time bound of its read sets the state
>      like any other. An answer of the kinds of items 3 and 5 that comes
>      while the route is not usable starts its hour again.
>    - While the node's logs state is serving, the filter state is kept but
>      not used.
> 7. *Load.* At most one filter read is in flight per node. Another read on
>    the same node waits for it within its own time bound. When its turn
>    comes and the route has become not usable meanwhile, the read ends as an
>    ordinary failure without a request, and the state of the route and its
>    hour stay as they are. The slot is freed
>    when the read ends, including a request that goes on after its time
>    bound (item 2 of the note above). The uninstall does not hold the slot.
> 8. *Log lines.* All lines are in the form of chapter 35 R35.1.16.
>    - One INFO line per node and coin session when the filter route first
>      works for it.
>    - One INFO line when the route becomes not usable, and one when it works
>      again after that.
>    - The route itself writes no WARN line. The WARN line of the refusal of
>      the note above stays.
>    - The transport's own error line for an answer that makes the route not
>      usable, or for a refusal of the size on the route, is written at DEBUG.
>      For any other error answer, such as a rate limit, it stays a WARN line,
>      as in item 5 of the note above.
> 9. *Not in this note.* `eth_getBlockReceipts` and
>    `eth_getTransactionReceipt` need the block or the transaction first, so
>    they do not replace a search of logs. They are not used for it. The
>    `eth_getLogs` request of the transaction history of a token is no swap
>    read and does not use the filter route.
>
> A log line is not peer-visible, and the filter route sends only public
> methods to a node that already refuses `eth_getLogs`, so no switch exists.
> The reference's behavior on these points was not checked. Test rows
> T17.8.26 to T17.8.31.

**R17.8.3. The wait for a payment's spend.** While a node waits for one of its
own V1 payments to be spent, it searches forward from a cursor.
- The cursor starts at the block of the payment's receipt when that is known,
  because the spend cannot precede the payment; otherwise at the search's
  start block.
- Each poll scans windows from the cursor to the current tip, and moves the
  cursor past every window it scanned without error, but never higher than 12
  blocks below the tip seen by that poll. A reorganization can replace the
  newest blocks, so the next poll scans those 12 blocks again; that costs a
  small part of one window.
- The wait's deadline is checked on every poll, also after a failed query,
  and before each window of a poll. A node whose every query fails therefore
  still leaves the wait at the deadline and takes the refund path, instead of
  waiting forever, and a poll far behind the tip does not overrun the deadline
  by its whole scan. A spend found in a window already scanned is returned
  before the deadline is looked at. When the wait ends at its deadline with a
  spend found but its transaction not yet fetched, the timeout names that
  spend.
- Each poll also reads the payment's state from the swap contract. It is a
  signal only: the contract keeps no secret and no block. When the state reads
  as spent while no window has yet returned the spend, one WARN line says so
  for that wait.
- The V2 search for a funding spend (§17.5.5) likewise checks its deadline
  after a failed query, so persistent failures cannot keep it from ending. It
  also keeps a cursor across its polls, so a poll scans only the windows not
  yet scanned. Like the V1 wait's, that cursor stays at least 12 blocks below
  the tip.
- The cursor of the V1 wait and that of the V2 search go back to their start
  at most once every 60 seconds, after a poll that reached the tip without
  finding the spend or the event. A window that a lagging node answered as
  empty is therefore searched again within a minute.

**R17.8.3a. The search for a spend or refund of a V1 payment.** The search a
node runs to learn whether one of its V1 payments was spent or refunded runs in
bounded time per call, however late the spend or refund came. It is the look on
the chain of chapter 51 R31a, which runs under a budget of its own, and the
search of the fund recovery.
- For each payment, the node keeps the blocks it has already scanned, as a few
  block intervals, for the rest of its session. The search's low end is the
  higher of the search's start block and 12 blocks below the payment's receipt
  block, when that is known. A reorganization that moves the payment into an
  earlier block therefore cannot put the spend below the low end.
- Each call scans the blocks not yet scanned from the tip downwards, newest
  window first. Each window is the newest `W` blocks of the unscanned range
  below the previous one. Blocks above the scanned intervals therefore come
  first, then the gaps below them, down to the low end. A spend or refund that
  came late, near the tip, is found within the first few windows.
- The call ends when it finds the spend or the refund, or when no unscanned
  block is left down to the low end.
- A window is recorded as scanned after it has been searched without error and
  without a result. A call cut short by its caller's budget therefore loses no
  progress, and the next call rescans nothing it has already scanned. When a
  window has to shrink (R17.8.2), its parts may be queried oldest first.
- A node that is behind the tip can answer a window above its own head as
  empty, and the tip and the logs can come from different nodes. So when a
  call has scanned the whole range down to the low end without finding the
  spend or the refund, the node forgets that payment's record, and the next
  call scans the whole range again, newest first. A miss caused by a lagging
  node costs one more pass, not the rest of the session.
- A window in which an event matches but carries no transaction hash is not
  recorded and not passed by a cursor. It is searched again.
- A scan never records blocks closer than 12 below the tip it saw as scanned,
  the reorganization margin of R17.8.3. The next call scans those blocks
  again.

> **Status note (2026-12-13, Reloaded-original, clean side; maintainer
> decision of 2026-12-13).** R17.8.3a was written for a search that goes
> through the node failover. Since the agreed reads of chapter 51 §51.6G
> (R100), the search of an EVM coin asks nodes on their own: each node
> first answers the payment's state from the swap contract, and only for a
> payment the contract shows as claimed or refunded does the search read
> that node's logs, for the one event the state names. That log search
> started at the node's tip on every call, went downward only, and kept no
> record of the blocks it had scanned. A payment far behind the tip could
> therefore not be searched within a caller's budget, and a repeated call
> got no further. For the log search of a node asked on its own, the items
> below hold. No existing sentence is changed, and the search through the
> node failover is as R17.8.3a states it.
>
> 1. *The scanned blocks are kept per node.* For each node and each
>    payment, the blocks that node answered without the event are kept as
>    R17.8.3a keeps them: as a few block intervals, for the rest of the
>    coin's session, within the same bounds, and never a block closer than
>    12 below the tip that node showed. A token shares the record with its
>    platform. A read of the node scans only the blocks its record does not
>    hold, so a read that its caller cut short loses no progress. The
>    record belongs to the event the state named; when the state names the
>    other event, the record starts anew.
> 2. *Both ends in turn.* The read scans the blocks not yet scanned between
>    the low end and the node's tip in windows of at most `W`: first the
>    newest window of the highest unscanned run, then the oldest window of
>    the lowest unscanned run, and so on in turn. An event near the tip and
>    an event near the payment are both found within the first few
>    windows, however many blocks lie between the two.
> 3. *The low end without a receipt.* The low end is the higher of the
>    search's start block and 12 blocks below the block of the payment's
>    receipt. When the node returns no receipt, or its receipt read fails,
>    the low end is the search's start block, and the read goes on. A
>    receipt block that a node gave is kept with that node's record.
> 4. *The end of a read.* The read ends with the event; or with a failed
>    request, the blocks answered before it staying in the record; or when
>    no unscanned block is left. In the last case the logs contradict the
>    state: the read fails as before, and the scanned blocks and the
>    receipt block of the node's record of that payment are dropped, so the
>    next read asks for the receipt and scans the range again.
> 5. *What a failed read leaves.* With the record, the node's last failure
>    for that payment is kept as one of a fixed set of kinds: the node's
>    latest block was not read, the payment's state was not read, a log
>    request failed, the transaction of the event was not read, the node's
>    logs hold no event of the payment. A read that ends without a failure
>    clears it. The kind holds no text of the node. The bound of the fund
>    recovery reports it
>    ([chapter 39](39-zcash---z_coin-shielded-coin.md), status note of
>    2026-12-13 after R39.5.5).
>
> No request changes its form and no peer sees any of this, so no switch
> exists. Whether the reference has such a search of single nodes was not
> checked; chapter 51 R87 records its search through the logs.

**R17.8.4. Compatibility.** No switch. R17.8.1–R17.8.3 correct a defect: a V1
spend wait that queried from the swap's start block to the tip in one request
was refused by nodes that limit `eth_getLogs` ranges on chains with fast
blocks. It also never reached its deadline, so a taker could neither learn the
secret nor reach its refund path. Whether the reference bounds these queries
has not been established.

> **Pointer (2026-11-22).** For the payment-sent search and the one-shot spend
> and refund search this is now established:
> [Chapter 39](39-zcash---z_coin-shielded-coin.md) §39.11.5A, R39.11.5A.5,
> records the reference's request sizing, and that a refused range is an error
> answer there, with no narrowing. R39.11.5A.2 to R39.11.5A.6 record the whole
> V1 already-sent query of the reference: the order of its reads, the block the
> contract state is read at, and its answers when the state and the events
> disagree. The reference's wait for a payment's spend is still not established.
> The pointer changes no rule of this section. It is a Spec Reader addition and
> passed the KDF Dirty Gate with that subsection on 2026-11-22.

> **Status note (2026-12-14, Spec Reader addition; reference fact,
> informative).** The pointer of 2026-11-22 left the reference's wait for a
> payment's spend open. It is established now, at the rows `v2.6.0-beta`
> and `v3.0.0-beta` of chapter 02 §2.15A, with the same result at both. The
> note changes no rule of this section and edits no sentence of it or of
> the pointer.
>
> 1. *Windows.* The reference's wait for a spend (chapter 51 R87 item 1)
>    asks for exactly `logs_block_range` blocks per request, both ends
>    inclusive, in consecutive windows that neither overlap nor skip a
>    block. That is the form of R17.8.1 with `W` fixed at the field's value.
>    The value is the coin's, for a token as item 1 of the status note of
>    2026-12-14 to R17.8.1 states; the default is 1,000.
> 2. *Every poll from the start block.* Each poll searches again from the
>    swap's start block of that coin up to the tip that poll read. Nothing
>    scanned is carried from one poll to the next. The start block is the
>    coin's block number read once when the swap starts and saved with the
>    swap.
> 3. *No narrowing.* Each request goes through the coin's ordinary node
>    failover. A request that every node refuses, for its size or for any
>    other reason, leaves the window size as it is. The reference never
>    narrows a window and does not tell a refusal of the size from any other
>    failure.
> 4. *A refused window is asked again, past the deadline.* After such a
>    failure the wait pauses for its poll interval and asks for the same
>    window again. The wait's deadline does not end these repeats. A window
>    that every node keeps refusing therefore keeps the wait running after
>    its deadline, and the swap does not reach its refund path. R17.8.3
>    keeps Reloaded out of this: its wait checks the deadline after every
>    failed query.
> 5. *No receipt in any spend or refund search.* None of the reference's
>    searches for a V1 payment's spend or refund reads a transaction
>    receipt: not the wait, not the one-shot search (chapter 51 R87 item 2),
>    and not the payment-sent query (chapter 39 R39.11.5A.2). Their low end
>    is always the swap's start block, so a node that cannot serve a receipt
>    does not affect them. Among the reference's V1 swap reads of an EVM
>    coin, receipts are read in the confirmation wait, which asks again at
>    its poll interval after a failed receipt read, until its deadline.
> 6. *Reloaded's receipt fallback lands on the same bound.* Reloaded raises
>    the low end towards the payment's receipt block where a node gives one
>    (R17.8.3, R17.8.3a, and item 3 of the status note of 2026-12-13). When
>    a node's receipt read fails or returns no receipt, that node searches
>    from the search's start block; this holds for a trusted node
>    (`swap_evidence_node`) too (T17.8.17). That is the reference's bound, so
>    a failed receipt read leaves Reloaded searching the range the reference
>    searches.
> 7. *No switch.* Nothing here changes the form of a request or anything a
>    peer sees.

---

## 17.9 NFT variant

The NFT V2 variant is a maker-side extension of the EVM V2 path.
It covers EIP-721 and EIP-1155 maker payments through the
NFT-aware maker contract while the taker payment remains a
fungible EVM V2 payment. The maker-side state-machine dispatch
decision is therefore part of the production protocol contract,
not an optional optimisation or a test-only helper.

**R17.9.1. Maker-side NFT eligibility.** A candidate NFT V2 swap
MUST be considered only when the maker asset is an enabled EVM
NFT identified by token contract, token id, and token standard.
EIP-721 maker payments carry exactly one token id. EIP-1155 maker
payments carry token id plus amount. The payment id, secret-hash,
secret-reveal, and timelock semantics remain the maker-payment V2
semantics of §17.4.

**R17.9.2. Dispatch-decision interface.** Whenever a candidate
swap has an EVM NFT as the maker asset, the production swap
selection path MUST make a pure local decision before creating or
resuming any maker-payment state-machine action. The same decision
MUST be used by both local roles: the maker role before sending or
refunding its maker payment, and the taker role before validating
or spending the maker payment. The decision inputs are the maker's
advertised swap-version tag, the taker's advertised swap-version
tag, and whether activation configured an NFT-aware maker contract
address for a deployed contract on the maker chain. The decision
MUST return a typed outcome with the following three meanings:

- *Use NFT V2 path* — both advertised tags are NFT V2 and the
  maker chain has a deployed NFT-aware maker contract configured.
- *Version mismatch* — at least one advertised tag is not NFT V2;
  the caller MUST fall back to the negotiated fungible swap path
  when the requested trade is otherwise representable by that
  path; if the maker asset remains an NFT and cannot be represented
  by that path, the caller MUST refuse the candidate.
- *No NFT contract configured* — both advertised tags are NFT V2
  but the maker chain has no NFT-aware maker contract configured;
  the caller MUST refuse the trade.

The outcome MUST NOT be collapsed to a boolean. Callers need to
distinguish an intentional version downgrade from a chain
configuration error.

**R17.9.3. Production call-site contract.** The production
state-machine factory, swap-start/kickstart path, and restart
restoration path MUST route a maker-NFT candidate through a
maker-coin operation interface that exposes NFT maker-payment
send, validate, taker-spend, timelock-refund, and secret-refund
operations. It is not sufficient for the NFT operation surface to
exist only as directly callable coin methods or direct tests. The
normal fungible maker-payment interface MUST NOT be selected for a
candidate whose maker asset is still classified as an EVM NFT.

**R17.9.4. Use-branch behaviour.** When R17.9.2 returns *Use NFT
V2 path*, every production maker-payment action for the candidate
MUST dispatch through the maker-side NFT operation surface. The
ERC-721 path MUST address the selected token contract and token
id. The ERC-1155 path MUST additionally bind the negotiated
amount. In this branch the maker payment MUST NOT be sent,
validated, spent, or refunded through the native-coin or ERC-20
maker-payment entry points.

**R17.9.5. Version-mismatch behaviour.** When R17.9.2 returns
*Version mismatch*, the NFT maker branch MUST NOT be used. The
maker-side state machine MUST continue only with the negotiated
fungible V2 or legacy path selected by Chapter 13. No NFT-aware
maker contract call may be built or broadcast for this trade
decision. If the candidate cannot be represented by the negotiated
fungible path because the maker asset is an NFT, the swap MUST be
refused before any maker-payment transaction is built, signed,
broadcast, or persisted as sent.

**R17.9.6. Missing-contract behaviour.** When R17.9.2 returns *No
NFT contract configured*, the swap MUST be rejected before any
maker-payment transaction is built, signed, broadcast, persisted
as sent, or advertised to the peer. This branch MUST NOT silently
fall back to a fungible path because both peers explicitly chose
NFT V2 and the chain configuration is incomplete.

**R17.9.7. Taker-side NFT absence.** NFT V2 swaps are
maker-NFT-for-taker-fungible only. The taker-side state machine
MUST use the standard fungible EVM V2 path of §17.5 for funding,
payment, spend, refund, event monitoring, and secret extraction.
An attempted trade that requires the taker side to lock or pay an
NFT MUST be rejected as unsupported rather than mapped onto a
maker-side NFT operation.

**R17.9.8. NFT identity validation.** The maker-side NFT branch
MUST validate the NFT identity before a maker-payment transaction
is built. ERC-721 maker payments MUST carry a token contract,
token id, and token standard; their amount is implicit and equal
to one. An explicit ERC-721 amount other than one MUST be
rejected. ERC-1155 maker payments MUST carry a token contract,
token id, token standard, and a positive amount. A zero, missing,
or otherwise non-positive ERC-1155 amount MUST be rejected before
signing or broadcast.

**R17.9.9. Native `MM2.db` compatibility.** Candidate-1 NFT V2
support MUST preserve the native `MM2.db` schema and migration
lineage defined by Chapter 44. It MUST NOT add NFT-swap-specific
native `MM2.db` tables, `my_swaps` columns, migration states,
indexes, or versioning rules for token contract, token id, token
standard, ERC-1155 amount, or other selected-NFT swap intent. The
compatible native restart surface for V2 swaps is limited to the
corpus-compatible generic V2 persistence: `my_swaps`, the generic
scalar V2 fields defined for that table, `events_json`,
`swap_type`, `is_finished`, and `swap_version`. General NFT
wallet/cache metadata MAY exist for wallet inventory and history,
but it is not a swap restart source unless the selected NFT
identity is also bound to the swap by a clean protocol/state
contract. Any proposal to persist selected NFT swap intent by
adding a native `MM2.db` table, column, migration state, index, or
alternate versioning rule is a compatibility-breaking divergence
and requires explicit human approval before implementation.

**R17.9.10. Restart data sources.** NFT V2 restart recovery MUST
reconstruct state only from corpus-compatible generic V2
persistence and, after a maker-payment transaction is available,
from that transaction's public calldata and embedded HTLC
arguments. General NFT wallet/cache metadata MUST NOT be treated
as identifying the selected swap NFT unless a clean protocol/state
contract has bound that metadata to the swap. The recovery path
MUST NOT fabricate NFT identity fields, infer token standard from
an unreliable local default, select a token from wallet inventory,
or read a Reloaded-local native DB extension that is not part of
the Chapter-44-compatible `MM2.db` contract.

**R17.9.11. Pre-maker-payment restart boundary.** If the process
restarts before the NFT maker-payment transaction has been
broadcast or otherwise persisted in generic V2 state, recovery may
resume only when the token contract, token id, token standard, and
ERC-1155 amount when applicable are recoverable from existing
corpus-compatible state or from a clean protocol/state contract
that binds the selected NFT intent to the swap. When those fields
are not swap-bound and recoverable, the recovery handler MUST park
or refuse the unfinished NFT swap with a recoverable status; it
MUST NOT build, sign, or broadcast a maker-payment transaction
with invented NFT identity or with an NFT selected from general
wallet/cache metadata.

**R17.9.12. Post-maker-payment restart recovery.** Once the
maker-payment transaction is available, production restart MUST
route the restored swap through the NFT maker-operation surface
and MUST decode the maker-payment calldata before validating,
spending, or refunding that maker payment. The decoded public
calldata is the authoritative post-payment source for the token
contract, token id, transferred amount for ERC-1155, recipient
NFT-aware maker contract, swap id, taker address, secret hashes,
and payment lock time. The recovery path still MUST obtain the
token standard from a corpus-compatible source before selecting
the ERC-721 or ERC-1155 spend/refund path. If required calldata is
unavailable, malformed, or inconsistent with negotiation, or if
the token standard is unavailable, recovery MUST park or refuse
the NFT-specific on-chain action rather than selecting a path by
guessing. These calldata-decoding requirements are production
restart requirements, not validation-only or test-only substrate.

**T17.9.1. Use NFT V2 path.** Given an ERC-721 maker asset and an
ERC-1155 maker asset in separate cases, with both peers
advertising NFT V2 and the maker chain configured with a deployed
NFT-aware maker contract, the dispatch decision returns
*Use NFT V2 path*. The maker-side call site builds the NFT
maker-payment operation for the selected token standard, and the
taker side uses the fungible EVM V2 payment flow.

**T17.9.2. Production state-machine selection.** Given a
maker-NFT-for-taker-fungible candidate that satisfies T17.9.1,
the production swap-start path and the restart restoration path
select a state-machine binding whose maker-payment send,
validate, spend, timelock-refund, and secret-refund actions call
the NFT maker-operation surface. The test fails if the candidate
is routed to the native-coin or ERC-20 maker-payment surface or
if the NFT operation surface is reachable only by direct coin
method calls outside the production state machine.

**T17.9.3. Version mismatch fallback.** Given any case where the
maker advertises NFT V2 and the taker advertises only a lower
swap-version tag, or the taker advertises NFT V2 and the maker
advertises only a lower tag, the dispatch decision returns
*Version mismatch* and preserves both advertised values for the
caller. The test asserts that no NFT maker-payment operation is
built. For a fungible-compatible candidate, state-machine
selection continues through the negotiated fungible path. For a
candidate whose maker asset remains an NFT, state-machine
selection refuses the swap before maker-payment build or
broadcast.

**T17.9.4. No NFT contract refusal.** Given both peers advertising
NFT V2 and the maker chain lacking an NFT-aware maker contract
address, the dispatch decision returns *No NFT contract
configured*. The state machine rejects the trade before any maker
payment is built or broadcast and does not fall back to the
fungible path.

**T17.9.5. Taker-side NFT absence.** Given a trade request whose
taker payment asset is an NFT, the EVM V2 dispatcher rejects the
trade as unsupported. Given a maker-NFT-for-taker-fungible trade
that satisfies T17.9.1, the same test fixture asserts that the
taker funding and payment actions use the fungible EVM V2
surface, not an NFT-specific taker surface.

**T17.9.6. NFT identity validation.** Given an ERC-721 maker
asset with token contract, token id, and token standard, the
maker-payment builder accepts the implicit amount of one and
rejects any explicit non-one amount. Given an ERC-1155 maker
asset, the builder accepts only a positive amount and rejects a
missing, zero, or otherwise non-positive amount before signing or
broadcasting.

**T17.9.7. `MM2.db` schema compatibility.** A native database used
for candidate-1 NFT V2 support migrates through the Chapter-44
state-15 lineage without creating any NFT-swap-specific table,
column, index, migration state, or versioning rule. Schema
inspection in the test asserts that selected NFT swap intent
fields such as token contract, token id, token standard, and
ERC-1155 amount are not added to native `MM2.db` as swap
persistence.

**T17.9.8. Restart uses only compatible sources.** Given an
unfinished NFT V2 swap row, the recovery handler reads only the
generic V2 `my_swaps` fields, `events_json`, `swap_type`,
`is_finished`, `swap_version`, and any already-available
maker-payment transaction calldata. The test rejects any recovery
path that requires a Reloaded-local NFT metadata table, column, or
migration in native `MM2.db`, or that treats general NFT
wallet/cache metadata as the selected swap NFT without a
swap-bound protocol/state contract.

**T17.9.9. Pre-maker-payment recovery parks unsupported state.**
Given an unfinished NFT V2 swap whose process stops before a
maker-payment transaction is available, and whose token contract,
token id, token standard, or required ERC-1155 amount cannot be
recovered from corpus-compatible state or a clean protocol/state
contract that binds selected NFT intent to the swap, restart
recovery parks or refuses the swap. The test asserts that no
maker-payment transaction is built, signed, broadcast, or marked
sent from fabricated NFT identity or from a token selected out of
general wallet/cache metadata.

**T17.9.10. Post-maker-payment recovery decodes calldata but does
not guess standard.** Given an already-available NFT maker-payment
transaction, restart recovery routes through the NFT
maker-operation surface and decodes calldata to recover and
validate the token contract, token id, ERC-1155 amount when
present, recipient NFT-aware maker contract, swap id, taker
address, secret hashes, and payment lock time. If the token
standard is available from corpus-compatible state, the recovery
path selects the matching ERC-721 or ERC-1155 spend/refund
operation. If the token standard is unavailable, or if required
calldata is missing or inconsistent, the recovery path parks or
refuses the NFT-specific action and does not guess from amount,
coin ticker, or local defaults.

> **Upstream divergence (informative).** The observed lineage
> exposes maker-side NFT swap operations and direct tests for
> them, but does not show a production state-machine selector that
> forces the NFT branch at the maker call site. The same lineage
> decodes NFT maker-payment calldata inside the NFT operation
> surface, while the generic restart path restores ordinary V2
> state from generic persistence. R17.9.2 through R17.9.12 bind
> the missing production routing and restart behaviour for
> Reloaded without adding NFT-swap-specific native `MM2.db`
> schema.

See [Chapter 19 — NFT Module Layout](19-nft-module-layout.md) for
the broader NFT activation surface. Native `MM2.db` persistence
for candidate-1 NFT V2 remains constrained by R17.9.9 through
R17.9.12 and Chapter 44.

---

## 17.10 State-machine integration

The V2 maker-side state machine walks the sequence:

```
Initialized
  → WaitingForTakerFunding
  → TakerFundingReceived
  → MakerPaymentSentFundingSpendGenerated
  → TakerPaymentReceived
  → TakerPaymentSpent
  → Completed
```

with the error branch:

```
... (any state) → MakerPaymentRefundRequired → MakerPaymentRefunded
... (pre-payment) → Aborted
```

The V2 taker-side state machine walks:

```
Initialized
  → Negotiated
  → TakerFundingSent
  → MakerPaymentAndFundingSpendPreimgReceived
  → MakerPaymentConfirmed
  → TakerPaymentSent
  → TakerPaymentSpent
  → MakerPaymentSpent
  → Completed
```

with parallel error/abort branches.

Both state machines dispatch through the V2 maker- and taker-side
coin traits — the same dispatch surface used by the UTXO V2 path
([Chapter 15 §15.3](15-swap-v2-utxo-path.md#153-bound-coin-trait-implementation-surface)).
A single state-machine driver therefore supports UTXO×UTXO,
EVM×EVM, and cross-asset combinations (UTXO×EVM, EVM×Tendermint,
and so on). When the maker asset is an EVM NFT, the production
selection and restart rules in §17.9 override the normal fungible
maker-payment dispatch for maker-payment send, validate, spend,
and refund actions.

### 17.10.1 Reference behavior when a version-two swap starts with an EVM coin (KDF Spec Reader 2026-12-28)

> **Status (2026-12-28, KDF Spec Reader).** Passed the KDF Dirty Gate on
> 2026-12-28, measure 0.02; attestation in §17.16. Source: the rows
> `v2.6.0-beta` and `v3.0.0-beta` of [chapter 02](02-baseline-state.md)
> §2.15A. The two rows behave alike in every item below unless an item
> says otherwise. The reading was of source only; nothing here was
> observed on a running node. "EVM coin" means a coin of the ETH platform
> family: the platform coin or one of its ERC-20 tokens; NFT coins are
> left to §17.9. "Lock duration", "start time" and the state names are
> those of [chapter 52](52-swap-v2-state-machine.md). No cleared sentence
> of this chapter or of another chapter is changed; the corrections at the
> end of this section are made by addition. Each requirement states what
> the reference does; the *Reloaded* line under it names the decision of
> this project that the answer feeds, and is not reference behavior.

**R17.10.1. The swap-contract fields of the negotiation messages.**

1. *What is sent.* In the maker's negotiation message and in the taker's
   negotiation reply, each of the two per-coin swap-contract fields
   (`maker_coin_swap_contract`, `taker_coin_swap_contract`,
   [chapter 33](33-swap-v2-wire-schema-embedding.md) §33.3.2 and
   §33.3.4) carries, for an EVM coin, that coin's **legacy (version-one)**
   swap-contract address: the 20 bytes of the `swap_contract_address` it
   was activated with (a token carries its platform coin's). It never
   carries a version-two contract address. For a standard UTXO coin the
   field is absent. Presence is therefore decided per coin, not per pair:
   in a pair of a UTXO coin and an EVM coin exactly one of the two fields
   is present, in a pair of two EVM coins both are. This does not match
   chapter 33 R6 and chapter 52 R72, which require both fields for any
   pair with an EVM side; neither rule says what a UTXO coin's field
   would then carry.
2. *What the receiver does with it.* Neither role reads it for any
   decision. It is not length-checked, not compared with the receiver's
   own configuration, and its absence is not refused. The receiver copies
   it into the negotiation data of its next event (chapter 52 §52.10A,
   member names there) and never reads it back, also not on a resume
   (chapter 52 §52.10A item 6.3). The field is opaque.
3. *What the two sides must agree on instead.* Each role takes its
   version-two contract addresses from its own activation only
   ([chapter 35](35-evm-v2-activation-rpcs.md), `swap_v2_contracts`). When
   it validates the counterparty's payment it requires the transaction's
   destination to equal its **own** configured contract: the maker
   contract for a maker payment, the taker contract for a taker funding.
   The negotiation neither carries nor compares version-two addresses, so
   two peers configured with different version-two addresses find out
   only at that validation: the maker at its funding validation
   (chapter 52 R17 step 1, `Aborted`, nothing of its own committed), the
   taker at its maker-payment validation (chapter 52 R29 step 1, its
   funding already committed, so `TakerFundingRefundRequired`).
4. *Interop consequence.* A reference peer accepts any content in either
   field, or none, so what a node of this project sends there has no
   effect on a reference peer; and a node of this project MUST accept
   whatever a reference peer sends there (chapter 52 R72).

*Reloaded:* feeds an open decision of this project on the two fields:
whether it keeps chapter 33 R6 and chapter 52 R72 (both fields present
whenever a side is an EVM coin, with a stated content for a UTXO coin's
field) or follows the reference's per-coin presence of item 1; which
address it puts into an EVM coin's field; and whether it compares the
fields with anything. Either presence rule is accepted by a reference
peer (item 4).

**R17.10.2. The trade-fee estimate and balance check before a version-two
EVM swap starts.**

1. *No version-two estimate exists.* The first state of each role
   (chapter 52 R12 for the maker, its taker counterpart for the taker)
   obtains the same sender-side and receiver-side trade-fee estimates a
   legacy swap uses, at the swap-start stage (the 3 percent raise of
   [chapter 57](57-evm-fee-inputs.md) R57.3.3), with the gas price of the
   coin's swap gas-fee policy. The per-coin version-two gas limits of
   chapter 57 §57.6 are not used by any estimate.
2. *The sender-side estimate (the role's own payment).* The value it is
   computed for is the maker volume for the maker, and for the taker the
   taker volume plus the premium plus the total dex-fee spend (computed
   with the taker's key, R17.10.3).

   | Own coin | Gas counted |
   | --- | --- |
   | Platform coin | the legacy `eth_payment` limit of the `gas_limit` block (chapter 57 R57.5.2), nothing else |
   | ERC-20 token | the legacy `erc20_payment` limit; plus, only when the allowance the wallet has granted to the coin's **legacy** swap contract is below the value, a node gas estimate of an ERC-20 `approve` (the raw estimate, chapter 57 R57.5.3b item 6) |

   The allowance granted to the version-two contracts is not read by the
   estimate.
3. *The receiver-side estimate (spending the incoming payment).* The
   legacy `eth_receiver_spend` limit for a platform coin and the legacy
   `erc20_receiver_spend` limit for a token. The version-two spend
   limits are not used.
4. *Not counted.* The version-two payment's own fixed limit; the taker's
   `takerPaymentApprove` call, which the reference makes for a
   platform-coin payment and for a token payment alike, under the
   version-two `approve_payment` limit (see the corrections below); an
   ERC-20 `approve` to a version-two contract whenever the legacy
   allowance already suffices; any refund.
5. *The coin each amount is checked in.* Every EVM fee figure is
   denominated in the platform coin and is never marked as payable out of
   the trading volume. Balances are taken net of what other swaps
   reserve in the same coin.

   | Role's own coin | Checked in the trading coin | Checked in the platform coin |
   | --- | --- | --- |
   | Platform coin, maker | maker volume plus the sender-side fee | (the same coin) |
   | Platform coin, taker | taker volume plus premium plus dex fee plus the sender-side fee | (the same coin) |
   | ERC-20 token, maker | maker volume, in the token | the sender-side fee |
   | ERC-20 token, taker | taker volume plus premium plus dex fee, in the token | the sender-side fee |

   The receiver-side fee is checked against the counterparty coin's own
   balance when that coin is a platform coin, and against its platform
   coin's balance when it is a token. The reference's reservation of a
   token swap's platform-coin fee is invisible to these totals
   (chapter 52 R58 and V5), so concurrent version-two token swaps on one
   platform do not see each other's gas.
6. *What happens at the send instead.* The allowance granted to the
   version-two contract is read only when the role sends its token
   payment, after the start: the maker compares it with its maker volume,
   the taker with the taker volume plus the premium, **without the dex
   fee**. When it is short, the role broadcasts an ERC-20 `approve` of
   the largest representable amount to that version-two contract (gas
   limit by node estimate, scaled by `estimate_gas_mult` where the coin
   sets it), then waits as R17.10.4 states, then sends the payment. When
   it is not short, no `approve` is sent. A platform-coin payment needs
   no allowance.

> **Code-quality finding (informative; trigger: a contradiction between
> two things read side by side).** The taker contract pulls the payment
> amount *plus the dex fee* from the taker when the token funding is
> sent (§17.2.2, §17.5.3), but the reference taker compares the existing
> allowance with the payment amount alone. A wallet whose allowance to the
> version-two taker contract lies between the two amounts sends no
> `approve`, and its funding transaction then fails on chain, its gas
> spent. With the unlimited `approve` of item 6 this occurs only after an
> allowance was set to a finite value by other means. Proposed fix for
> this project: compare with the payment amount plus the dex fee, the
> amount the contract pulls.

*Reloaded:* feeds whether this project's start estimate and balance
check keep the reference's legacy-shaped figures or price the
version-two calls, the version-two allowance and the
`takerPaymentApprove` call. It also feeds a known divergence of the send:
this project estimates the gas limit of its version-two allowance
`approve` and leaves the estimate unscaled (chapter 57, the *As built
(2026-10-28, PR #107)* note to R57.5.3b), while the reference scales it by
`estimate_gas_mult` (item 6); whether to scale it is this project's
decision.

**R17.10.3. The dex-fee waiver for an EVM taker.**

1. *Never applied.* The waiver of [chapter 16](16-swap-v2-pre-burn-output.md)
   R7 compares the taker's taker-coin swap public key, byte for byte and
   without conversion, with the burn key resolved by chapter 16 R4. An
   EVM coin, platform coin or token, has no burn key of its own at either
   row: the value it reports is the network's waiver key itself, so the
   resolved key is that network key, which both rows hold only in its
   33-byte compressed form. For an EVM taker coin the key the taker
   derives for itself and the key it sends in negotiation is the 64-byte
   uncompressed key without its prefix byte. The two never compare equal,
   so on the version-two protocol the waiver never applies when the taker
   coin is an EVM coin: not at either row, not on either network, not for
   the taker's own estimate, record and funding, and not for the maker's
   recomputation after negotiation. A taker holding the waiver key's
   private key pays the dex fee on an EVM taker coin.
2. *What still applies.* When the taker coin is a standard UTXO coin and
   the maker coin an EVM coin, the compared key is the taker's 33-byte
   UTXO key and the waiver applies as chapter 16 R7 states. The
   ticker exemption of chapter 16 R12B (netid 8762, `KMD` on either side)
   is decided before the key comparison and is not affected.
3. *Interop consequence.* The reference maker requires the dex-fee
   argument of the taker funding to equal its own recomputation exactly,
   and for a platform coin the transaction value to equal the payment plus
   that fee. A taker that waives where the reference maker does not is
   therefore refused at the maker's funding validation (chapter 52 R17
   step 1); the maker aborts and the taker's funding goes to its refund.

*Reloaded:* feeds whether this project keeps the never-matching
comparison for an EVM taker, as interop with a reference maker requires,
or records a divergence.

**R17.10.4. The wait for an ERC-20 `approve` before a version-two payment.**

1. *When there is a wait.* Only when R17.10.2 item 6 broadcast an
   `approve`. A platform-coin payment and a token payment whose allowance
   already suffices do not wait.
2. *What the wait is.* The role reads the allowance at the node's latest
   block every five seconds until it is at least the amount of R17.10.2
   item 6. The first read that satisfies it ends the wait. The approve's
   confirmations are not counted (the coin's confirmation setting is not
   applied) and its receipt is not read; the wait ends on the node's view
   of the allowance. A transport failure of a read is retried at the next
   poll; any other error of the node ends the wait with an error.
3. *What bounds it.* Only the lock time the send is given: for the maker
   the maker payment locktime (start time plus two lock durations,
   chapter 52 R11), for the taker the taker funding locktime (start time
   plus three lock durations, chapter 52 R24). There is no fixed timeout,
   and neither the counterparty's receive budget (chapter 52 R51, one
   hundred and eighty seconds in total) nor the coin's confirmation
   settings bound it.
4. *When it expires.* The payment send fails. The maker then ends in
   `Aborted` at chapter 52 R17 step 4, with the taker's funding already
   committed; the taker ends in `Aborted` at chapter 52 R27, with only the
   `approve` committed.
5. *Consequence.* An `approve` that takes longer than the counterparty's
   receive budget lets that budget run out first: a maker waiting for the
   taker's funding information aborts (chapter 52 R16), a taker waiting
   for the maker's payment message goes to its funding refund
   (chapter 52 R28). The waiting role does not notice; when the allowance
   arrives it still sends its payment, which then has no counterparty and
   ends in its own refund path.

*Reloaded:* feeds the bound this project puts on its own `approve` wait
relative to the counterparty's receive budget.

**R17.10.5. A hardware-wallet (Trezor) EVM signer in a version-two swap.**

1. *No defined behavior.* The reference neither supports nor cleanly
   refuses it. No check on the order, match or swap-start path refuses an
   EVM coin activated under the hardware policy for a version-two swap.
   The coin's version-two swap public key is not implemented for that
   policy: the first time the swap needs it, the swap's run stops
   abruptly (an unfinished branch), with no abort event and without the
   finishing sequence of chapter 52 R5.
2. *Where it stops.* If the hardware coin is the taker's taker coin: at
   the start, while the taker's initial record is built (its dex fee is
   computed from that key), before the record is written. If it is the
   taker's maker coin: in the taker's `Initialized`, before its
   negotiation reply. If it is either coin of the maker: in the maker's
   `Initialized`, before its first negotiation message, when the record
   already holds the `Initialized` event and its reservations exist. In
   every case no transaction of either side has been sent. A resume of
   such a record re-enters the same state and stops at the same point.
3. *The send path.* The reference's swap-transaction send does refuse the
   hardware policy with an ordinary error, a path shared with the legacy
   protocol, but a version-two swap never reaches it.

*Reloaded:* feeds whether this project refuses a version-two start with a
hardware-wallet EVM coin before anything moves, as
[chapter 50](50-evm-trezor-signing.md) R50.24 already requires of its
swap sends.

**R17.10.6. No check that the version-two contracts exist on chain.**

1. *No code read.* The reference never reads the code at a configured
   swap-contract address, legacy or version-two: not at activation, not
   when an order is made, not when a swap starts, not before a send. Its
   node client offers the code-read request, but nothing calls it.
2. *What is checked.* Only configuration, at activation: through the
   platform route of chapter 35, a trading-capable coin needs a non-zero
   legacy `swap_contract_address`, and with `use_trading_proto_v2` set to
   `true` also `swap_v2_contracts` with all three members non-zero. With
   the setting off, a supplied `swap_v2_contracts` is kept without that
   check. The legacy `enable` route binds no version-two contracts
   (chapter 13 §13.7B item 1.6). At `v2.6.0-beta` the legacy address is
   required non-zero also for a wallet-only coin; `v3.0.0-beta` exempts
   wallet-only coins from both checks. Neither difference reaches a swap.
3. *Before the start.* Nothing about version-two contracts is checked:
   the coin test of chapter 13 §13.7B item 3.2 is a family test, and a
   coin without version-two contracts fails only at the first step that
   needs one (chapter 13 §13.7B item 4.3).
4. *The first contact.* A role's first transaction to a version-two
   contract is its own payment, sent with a fixed gas limit
   (chapter 57 §57.6), so no gas estimate touches the contract before it.
   Validation of the counterparty's payment, the maker payment and the
   taker funding alike, works on the transaction's sender, destination,
   value and call data only and reads no contract state, at both rows (see
   the corrections note below). The first read of a version-two
   contract's state comes after the maker's payment, when the maker looks
   for the taker's approval of the funding.
5. *Consequence (public EVM semantics, not observed).* A call that carries
   value to an address without code succeeds and leaves the value at that
   address, and a call to a token-pulling method there succeeds and moves
   nothing. A configured version-two address without code is therefore
   not detected by the reference before a platform-coin payment's value
   has moved to it.

*Reloaded:* feeds whether this project checks for code at the configured
version-two addresses before it tags an order `2` or starts a swap.

> **Corrections to this chapter (2026-12-28, KDF Spec Reader; by
> addition).** No cleared sentence is edited; the following statements are
> corrected here. At both rows the reference taker calls
> `takerPaymentApprove` after a platform-coin funding as well as after a
> token funding, under the `approve_payment` limit of chapter 57 R57.6.2.
> `spendTakerPayment` requires the approved state for both asset kinds
> (the status note after §17.2.2). So the "ERC-20 only" of §17.2.2, of the
> *Sign and send funding spend* row of the table in §17.5, of §17.5.2 and
> of the *Approval round* row of §17.6 does not hold, and neither does
> §17.5.2's reason for the call: it is the taker's confirmation that moves
> the funding into the payment state, not an allowance update. The ERC-20
> allowance is granted by a separate ERC-20 `approve` before the funding
> (R17.10.2 item 6).
>
> Payment validation reads no contract state. At both rows the
> validation of a maker payment and of a taker funding checks the
> transaction's sender, destination, value and call data against the
> negotiated terms, and nothing else. So step 4 of §17.4.2 (reading the
> maker payment's state through a contract call), the "read
> `takerPayments[id]` state" of the *Validate funding* row of the table in
> §17.5, and the contract-call read of the funding's state in the *Funding
> validate* paragraph of §17.5.3 do not hold at the reference rows. The
> first read of a version-two contract's state comes later (R17.10.6
> item 4).
>
> Swap-contract field presence. Chapter 33 R6 and chapter 52 R72 require
> both swap-contract fields whenever one side of the pair is an EVM coin.
> At both rows the field of a standard UTXO coin is absent, also in a pair
> with an EVM coin (R17.10.1 item 1). Both rules state more than the
> reference does; which rule this project follows is its own decision
> (the *Reloaded* line of R17.10.1).

**T17.10.1. The swap-contract fields** (R17.10.1). A lab row with a
reference node as maker of a pair of a standard UTXO coin and an EVM coin
shows, in the reference's stored negotiation data, the EVM coin's legacy
swap-contract address and a null for the UTXO coin. A negotiation reply
whose fields carry 20 arbitrary bytes, or are left out, is accepted by
the reference maker and the swap proceeds. A node of this project, as
receiver, accepts a field that is absent, of any length, or different
from its own configuration, and stores it unchanged.

**T17.10.2. The start estimate** (R17.10.2). A lab row with a reference
taker on an ERC-20 token whose allowance to the legacy contract is
unlimited and to the version-two taker contract zero: the taker payment
fee in its `Initialized` event equals the legacy `erc20_payment` limit
times the raised gas price, with no `approve` part, and the swap then
broadcasts an `approve` to the version-two contract before its funding.
With the two allowances the other way round, the fee includes an
`approve` estimate and no `approve` is broadcast. A platform-coin row
shows the legacy `eth_payment` limit, not the version-two one.

**T17.10.3. The waiver for an EVM taker** (R17.10.3). Where this project
keeps the reference behavior: the dex fee computed for an EVM taker coin
whose 64-byte key is the uncompressed form of the waiver key is not the
no-fee variant, while a UTXO taker coin whose key equals the waiver key
gets the no-fee variant. A reference maker refuses a taker funding whose
dex-fee argument is zero for an EVM taker coin outside the R12B exemption.

**T17.10.4. A slow `approve`** (R17.10.4). Against a stub EVM node that
reports the raised allowance only after more than one hundred and eighty
seconds, a reference taker keeps waiting after its maker has aborted,
then sends its funding, and that funding ends in its refund; with the
stub never raising the allowance, the taker ends in `Aborted` at its
funding locktime with only the `approve` sent.

**T17.10.5. A hardware-wallet EVM coin** (R17.10.5). A reference node
with an EVM coin activated under the hardware policy, started as maker of
a version-two swap of that coin: the record holds `Initialized` and no
later event, no negotiation message and no transaction is sent, and the
swap never reaches a final state. This needs a device and is a lab row,
not an automated test.

**T17.10.6. A version-two address without code** (R17.10.6). On a local
development chain only, never with real funds: a reference node activated
with a version-two contract address that holds no code activates, makes
orders and starts a swap, and its node request log shows no code read of
that address before its payment is sent.

> **Status note (2026-12-28, Reloaded-original, clean side).** *The
> capability key of an EVM coin.* An EVM coin publishes empty protocol
> information (chapter 59 R59.4.7 item 1). When this project's EVM
> version-two start is built (plan `v2-swap-start-path` step 2), an EVM
> coin declares the key `swap_v2_1` of
> [chapter 59](59-legacy-ordermatch-negotiation.md) §59.4A with the
> MessagePack nil as its first value and the word after it. At the
> reference rows an EVM coin accepts every value (R59.4.7 item 2). In
> this release the layout is built and tested, but no EVM coin sends
> it, so an EVM coin's protocol information stays empty. See
> [chapter 13](13-swap-version-negotiation.md), status note of
> 2026-12-28, *Version two only between nodes of this project*.

---

## 17.11 Watcher reward

The V2 EVM contracts have no `watcherReward` parameter; the
watcher-reward feature (see
[Chapter 9](09-watcher-reward-infrastructure.md)) is therefore a
V1-only opt-in on the EVM path. Extending it to V2 EVM requires
contract redeployment with a `watcherReward` argument across the
relevant entry points.

> *Pointer (2026-12-26, KDF Spec Reader; passed the KDF Dirty Gate on
> 2026-12-26, measure 0.01).* A reward argument alone would not make a version-two EVM watcher
> possible. Every release method of the published version-two contracts accepts
> only the party it serves as caller and pays only that caller (the
> status note of this date after §17.2.2). A redeployment for watchers
> would also need a release path open to a non-party caller that still
> pays the named party. No sentence of this section is changed.

---

## 17.12 Tests

Unit tests are collocated with each EVM-side V2 implementation
module. End-to-end V2 EVM coverage runs against an Anvil node as
part of the docker test fleet (gated behind the `docker_tests`
feature). NFT dispatch and restart-compatibility acceptance
requirements are enumerated in T17.9.1 through T17.9.10 because
those branches are part of the maker-side state-machine and
native persistence contract.

**T17.8.1. Shrinking windows.** Against a stub EVM node that refuses any
`eth_getLogs` range above 100 blocks with -32602 "block range too large", a
spend search from 3,600 blocks below the tip with `W` = 1,000 shrinks `W` to
500, 250, 125 and 62, then finds the spend. It logs the first-use INFO line,
one WARN, and an INFO line per change of `W`.

**T17.8.2. A named limit.** When the refusal names a limit (for example "limited
to 100 blocks"), `W` becomes that count at once.

**T17.8.3. Unrelated errors and failover.** A bare -32602 without a range or
limit phrase leaves `W` unchanged and counts as an ordinary failure. A -32005
shrinks `W` whatever its message says. A node that refuses a window which
another node accepts causes a failover, not a shrink: `W` shrinks only when the
window fails on every node. One node refusing and the next accepting is
therefore the designed behavior, not a missed reduction.

**T17.8.4. Windows.** With `W` = 1,000 and a range of blocks 0 to 2,499, the
windows of the forward searches (the spend wait, the payment-sent search and the
V2 event search) are [0, 999], [1,000, 1,999] and [2,000, 2,499]. Those of the
spend and refund search of R17.8.3a, which runs newest first, are
[1,500, 2,499], [500, 1,499] and [0, 499]. No block is queried twice, and none is
skipped. `W` never exceeds the coin's `logs_block_range`.

**T17.8.5. The cursor.** With the payment in block P and the swap's start block
P − 3,555, the spend wait's first query starts at P.

**T17.8.6. The deadline.** With every query failing, for any reason, the V1
spend wait and the V2 funding-spend search each return their timeout error once
their deadline has passed. With many windows still to scan when the deadline passes,
the V1 wait returns its timeout before scanning them all. With the spend found but
its transaction fetch failing, the timeout text names the spend.

**T17.8.8. The reorganization margin.** The tip block of one poll is scanned
without the spend, and is then replaced by a block that carries the spend. The
next poll of the V1 wait finds the spend.

**T17.8.9. A late spend.** On a node that refuses ranges above 100 blocks, with
the payment 18,000 blocks below the tip and the spend 50 blocks below the tip,
one search finds the spend within a budget of a few windows. It does not first
walk up from the payment block.

**T17.8.10. Progress across calls.** With a spend early in a range larger than one
call can scan before its budget ends, a later call finds it without rescanning
any window an earlier call scanned, except the newest 12 blocks. Blocks added
above the scanned interval between calls are scanned first.

**T17.8.11. The V2 cursor.** Across polls, the V2 funding-spend search scans each
window once, except the newest 12 blocks.

**T17.8.12. A reorganized block.** For the search of R17.8.3a and the V2 cursor:
a block within 12 of the tip, scanned empty and then replaced by one carrying
the spend or the event, is found by the next call or poll.

**T17.8.13. A lagging node.** A node answers the window that holds the spend
as empty once, then answers it correctly.
- The search of R17.8.3a finds the spend on its next pass, after a pass that
  reached the low end.
- The V1 wait and the V2 search find it after their cursor goes back to the
  start, within 60 seconds.
- An event without a transaction hash is found again by the next poll or call.
- The low end lies 12 blocks below the receipt block.

*Lab case (2026-11-05).* The maker is held stopped until the taker's wait for
the spend has ended at its deadline, then resumed so that it spends the taker
payment. The taker's look on the chain (chapter 51 R31a) finds the late spend
within its budget and claims the maker payment.

**T17.8.7. The contract state.** With the contract reporting the payment as
spent while the logs keep failing, one WARN line is logged for the wait.

The rows below test the status note of 2026-12-13 after R17.8.3a, over
scripted nodes that are asked on their own.

**T17.8.14. An old payment.** The contract reports the payment as claimed,
the claim event lies a few blocks above the payment, and the tip is more
than fifty windows above it. The read returns the claim after at most four
log requests of a node. The same holds for a refunded payment and its event.

**T17.8.15. Both ends in turn.** With the event in the middle of the range,
the windows asked alternate between the top and the bottom of the unscanned
blocks; no block is asked twice and none is left out. An event in the
newest window is found by the first log request.

**T17.8.16. Progress per node.** A read that ends early, by a failed request
or by its caller's budget, leaves the windows it was answered recorded. The
next read of that node asks none of them again, except the newest 12 blocks
below the tip the node showed. A read of another node is not shortened by
them.

**T17.8.17. No receipt.** A node whose receipt read fails, and a node that
returns no receipt, search from the start block and return the event. The
same holds for a trusted node (`swap_evidence_node`), which decides alone.

**T17.8.18. Logs against the state.** A node whose logs hold no event in the
whole range fails the read as before; the scanned blocks and the receipt
block of its record are dropped, the next read asks for the receipt and the
range again, and the node is reported with that kind of failure. A receipt
that then names a lower block moves the low end down. When the state names
the other event, the record starts anew.

**T17.8.19. A window per node.** Two scripted nodes are asked on their own;
one answers every range, the other refuses a range above 1,000 blocks and
names that limit (the status note of 2026-12-14 after R17.8.2):
- after a read of each, the first node still asks windows of `W` blocks and
  the second asks 1,000; `W` is unchanged;
- the window of a node only becomes smaller, and a later refusal that names
  a lower limit lowers it again;
- a `W` that the failover path reduced below a node's window is the bound
  of that node's next read;
- a token asks with the window its platform's node has;
- the search of a node's record cuts its windows by that node's window;
- the first reduction of a node writes one WARN line and a later one an
  INFO line.

**T17.8.20. A time bound per request** (the status note of 2026-12-19 after
R17.8.2, item 1). A scripted node refuses ranges above 100 blocks. Each of
its requests is answered inside the per-node cutoff, but all of them
together take longer than the cutoff. One read of a window of 1,000 blocks
ends with the node's window at 100. The test runs without real waits: a
time source or a cutoff that the test controls.

**T17.8.21. A refusal that comes late** (item 2). A scripted node refuses
a range only after the read's cutoff has ended its request:
- once the refusal arrives, the node's next size is set, and the next read
  asks at most that size;
- a late answer that is no refusal of the size changes nothing;
- a second cut request of the same node starts no second background
  request while the first one runs;
- deactivating the coin ends the background request.

**T17.8.22. Logs not served** (item 3):
- *What makes a node refused.* Each of these makes the node refused:
  - code -32601;
  - a message such as "the method eth_getLogs does not exist/is not
    available";
  - a refusal of the size of one block.
- *Reads of a refused node.* A read of that node on its own fails without a
  request. On the failover path, a log read asks the other nodes first and
  the refused node last.
- *After one hour.* A read asks the refused node for one block. An answer
  makes it serving again and the read goes on with the rest of its range.
  A refusal keeps it refused for another hour.
- *A token.* It sees the state of its platform's node.

**T17.8.23. What never makes a node refused** (item 4). A refusal of 500
blocks lowers the node's size and leaves it serving. An answer to a request
of one block that says the block is pruned or missing trie node is an
ordinary failure. It neither makes the node refused nor shrinks a size.

**T17.8.24. One WARN at the first descent** (item 5):
- A node with a range limit, asked on its own, writes exactly one WARN line
  from its first refusal to its first answered smaller window. The
  transport's lines are at DEBUG.
- A node that refuses every range writes exactly one WARN line, the line
  of its refusal.
- On the failover path, a descent writes only the WARN line of the first
  reduction of `W`.
- An error that is no refusal still writes the transport's WARN line.

**T17.8.25. A running read keeps its nodes.** A node that becomes refused
while an agreed read is running is skipped by the reads that follow. The
read that is running goes on with the other nodes, as before.

**T17.8.26. Logs through a filter** (the status note of 2026-12-21 after
R17.8.2, items 1, 2 and 4). A scripted node refuses `eth_getLogs` for one
block and serves filters:
- the swap read finds the log with three requests, `eth_newFilter`,
  `eth_getFilterLogs` and `eth_uninstallFilter`, all to that node, with
  number blocks;
- when `eth_getFilterLogs` fails, the uninstall is still sent;
- a node that serves `eth_getLogs` sends no filter request;
- on the failover path, a refused node reached last answers through the
  filter route;
- on the failover path, a serving node refuses the size of more than one
  block and the filter read of the refused node after it fails, by a
  rate-limit answer and without an answer: the read goes on with the smaller
  size;
- the uninstall that is still running ends when the coin is deactivated.

**T17.8.27. An answer that is not used** (items 3 and 6):
- a gateway that answers "filter not found" once makes the route not usable;
  no filter request goes to it for an hour; then one read tries it again;
- a node that hands out the id `0x1` is not usable, without
  `eth_getFilterLogs` and without `eth_uninstallFilter`;
- an answer with a log of another address, another topic, a block outside
  the range, `removed` true, or no block number is a failure and makes the
  route not usable;
- a later answer that works within the hour does not make it works.

**T17.8.28. Errors on the filter route** (item 5):
- a refusal of the size of more than one block lowers the node's size, and
  the next filter read asks the smaller range, also when the refusal comes
  after the time bound of its read;
- a lookback answer sets the node short at that depth;
- a rate-limit answer, a time bound that ends a request, or a failure of the
  transport, on any of the three requests, leaves the route as it was;
- a descent on the filter route ends with a refusal of one block. One hour
  later the `eth_getLogs` try ends with a rate limit and the filter route
  works: that read asks the node's whole window through the filter, and the
  node gets no window of its own.

**T17.8.29. One filter read per node** (item 7):
- two reads on one node at once: the second waits, and no two filters are in
  flight;
- after a read whose request went on past its time bound, the slot is free
  again when that request ends, and at the latest 30 s after the start of
  the read, also when the node answers neither request;
- a read waits for the slot, and the read before it makes the route not
  usable: the waiting read fails without a request, and the hour of the
  route is not started again.

**T17.8.31. The hourly try of a node that is read through a filter** (item 4).
A refused node whose filter route works does not answer `eth_getLogs`, or
answers it with a rate limit:
- one hour after the refusal, one read tries `eth_getLogs` and goes on through
  the filter route; the next reads within the hour send no `eth_getLogs`
  request and answer through the filter route;
- after another hour, one read tries `eth_getLogs` again;
- the same holds when the read that makes the try is dropped;
- when the filter route is not usable, the read after such a try makes the try
  again;
- the node probe reads the block at the swap depth through the filter route
  after its first log request was the try that got no answer.

**T17.8.30. Agreement over both routes** (item 4):
- one node read through a filter and one node read by `eth_getLogs` that
  give the same answer agree;
- the same pair with different answers does not agree;
- a coin with one host allowed by `swap_evidence_allow_single_host` gives
  the same result through the filter route as through `eth_getLogs`.

---

## 17.13 Out of scope / known limitations

1. **Pre-burn on EVM** — see [Chapter 16](16-swap-v2-pre-burn-output.md).
   Requires contract ABI extension.
2. **Watcher reward on V2 EVM** — requires contract redeployment.
3. **NFT taker side** — intentional design decision; NFT trades
   are maker-NFT-for-taker-fungible only.
4. **Cross-EVM-chain swap atomicity** — each side runs its own
   contract; cross-chain finality is at-most-once per chain's
   confirmation policy.
5. **Gas estimation** — gas estimates use `eth_estimateGas` with
   the standard +10% safety margin shared with the V1 EVM path;
   documented in [Chapter 8](08-fee-routing-engine.md). This is the
   gas-**limit** estimate; the distinct EIP-1559 fee-per-gas
   (`maxFeePerGas` / priority-fee) estimation derived from
   `eth_feeHistory` is bound in
   [Chapter 56](56-evm-eip1559-fee-estimation.md).
6. **Per-coin gas limits for the V2 entry points** — the V2
   maker, taker and non-fungible-maker entry points are priced
   from a per-coin `gas_limit_v2` coin-configuration block whose
   complete member set, selection matrix and absent-member
   defaults are bound by
   [Chapter 57](57-evm-fee-inputs.md) §57.6. Reloaded does not
   read that block and uses its own differing defaults
   (ch. 57 R57.6.4), so the gas limits this chapter's contract
   calls carry are not yet configurable and not yet at parity.
   The fee *price* those limits are multiplied by is bound by
   ch. 57 Part A.

---

## 17.14 External References

- EIP-20 (ERC-20 fungible-token standard).
- EIP-721 (ERC-721 non-fungible-token standard).
- EIP-1155 (ERC-1155 multi-token standard).
- Solidity Contract ABI Specification (function selectors,
  argument encoding, event topic encoding).
- Ethereum JSON-RPC: `eth_call`, `eth_sendRawTransaction`,
  `eth_getLogs`, `eth_estimateGas`, `eth_blockNumber`. Reference:
  `https://ethereum.org/developers/docs/apis/json-rpc`.
- keccak-256 hash (used for ABI selector derivation, event topic
  derivation, and the protocol secret-hash check).

---

## 17.15 Baseline Verifications

The chapter relies on one baseline-state claim:

- *Claim.* The baseline tree contains no V2 EVM swap surface —
  no V2 maker-side or taker-side coin-trait family, no V2 EVM
  module, no V2 EVM contract ABIs, and no V2 maker/taker state
  machines.
- *Verification.* `git ls-tree -r c1d46c0c1592faa0860f704008b2b2381bc3840f -- mm2src/coins/eth/eth_swap_v2/`
  returns the empty set;
  `git ls-tree c1d46c0c1592faa0860f704008b2b2381bc3840f -- mm2src/mm2_main/src/lp_swap/`
  shows only the V1 `maker_swap.rs` and `taker_swap.rs` (no
  `*_v2.rs` entries); `git grep -l 'MakerCoinSwapOpsV2\|TakerCoinSwapOpsV2\|EtomicSwapMakerV2\|EtomicSwapTakerV2'
  c1d46c0c1592faa0860f704008b2b2381bc3840f` returns nothing.
- *Cross-reference.* [Chapter 2 — Baseline State](02-baseline-state.md)
  enumerates the V1-only swap surface present at the baseline.

---

## 17.16 Provenance Footer

> **Shape conformance (informative).** This chapter does not yet meet
> chapter 01 §1.7 in three respects, each left for the chapter's
> author because closing it means stating what only the author's
> derivation record holds. (1) R20: the footer below carries only one
> of the four bound items, *Forbidden corpus*; *Inputs*,
> *Permitted-input classes used* and *Sibling-allowlist
> consultations* are missing, and the footer carries items R20 does
> not enumerate. (2) R19: there is no *Deferred Work* section with
> D-numbered entries (§17.13 carries numbered prose instead), and
> §17.15 states its baseline claim in prose rather than as a
> V-numbered verification. (3) R40: the §17.5.1 clause added on
> 2026-10-16 recorded its pending clearance only in this footer, not
> at the point where it appears; the clearance has since been given,
> so the point is procedural.

- *Status:* driving-spec.
- *Version:* v2.
- *Verified against:* baseline commit
  `c1d46c0c1592faa0860f704008b2b2381bc3840f`; EIP-20, EIP-721,
  EIP-1155; the Solidity Contract ABI Specification; the
  Ethereum JSON-RPC method definitions for `eth_call`,
  `eth_sendRawTransaction`, `eth_getLogs`, `eth_estimateGas`,
  `eth_blockNumber`; keccak-256; the on-disk taker- and
  maker-contract ABI JSON files under `mm2src/coins/eth/`
  (constructor argument shape, §17.7); [Chapter 15](15-swap-v2-utxo-path.md)
  (the coin-trait dispatch surface shared with the UTXO V2 path,
  §17.10); [Chapter 29](29-license-conditions-e-f.md) (the
  UTXO-side dex-fee-address resolution finding contrasted in
  §17.7); [Chapter 35](35-evm-v2-activation-rpcs.md) §35.6 and
  §35.6A (the swap gas-fee policy that decides which serialized
  transaction form a peer emits, and the contract for reading a
  counterparty's serialized transaction, cited from §17.5.1).
- *Forbidden corpus:* consulted by the KDF Spec Reader for
  upstream-compatible behaviour; no private implementation
  expression is normative in this chapter. The §17.5.1 paragraph on
  reading a counterparty's serialized transaction through chapter 35
  §35.6A, and this footer item, were cleared by the KDF Dirty Gate
  together with that section. Chapter 35 §35.6A's *Clearance record*
  is the single authority for that clearance's extent, method and
  measure; this chapter does not restate them. The clause added to
  that paragraph on 2026-10-16, naming the activation route and the
  reference's per-coin cap on the emitted transaction type as further
  influences on the form that arrives, comes from the later Spec
  Reader pass chapter 35's footer records. (Later the same day the
  words "on a reference peer" were dropped from that clause and the
  parenthesis after "R35.6A.19" was added, by a context that never read
  the forbidden corpus, once Reloaded implemented the cap itself; the
  added words state Reloaded's own decided behavior from ch. 35 D35.7
  and carry no reference content beyond what that clause already
  cited. The Dirty Gate clearance below does not cover that wording.)
  That authority does not
  extend to it: the clause **passed the KDF Dirty Gate** on 2026-10-16
  (PASS, 0.00, no findings) in a pass of this chapter's own, whose
  subject was which serialized forms a counterparty may send and
  which a receiving node must accept, and whose comparison ran over
  the whole chapter text. Its record:
  - *Extent.* The EVM-native V2 atomic-swap coin-side surface: the
    maker-side and taker-side V2 payment operations, the NFT
    maker-side surface, the shared coin-trait definitions, the V2
    maker and taker state machines and their persisted event
    surface, the EVM activation routes and shared
    activation-parameter helpers, the swap signing and emission path
    including the per-coin transaction-type gate, and the public ABI
    documents of the maker, taker and NFT-maker contracts. Reference:
    17 files at each of `v2.6.0-beta` and `v3.0.0-beta`, with an
    identical result at both, plus a comparison against a further
    working state for which no release designation can be given
    within R11's limits; that gap is left visible here.
  - *Method.* By reading, combined with two mechanical comparisons,
    each run separately at both named designations: normalised
    word-n-gram overlap at lengths 4 to 7 between the full chapter
    text (6,257 words) and the full text of the compared files; and
    a containment check of 509 declared identifiers against the
    chapter. `tools/clean_room_gate.py` was not run, because the
    chapter embeds no source-code block for its file test to
    measure.
  - *Measure.* 0.00, read against the per-token forced-versus-free
    standard and against the basis of the repository's absolute
    discretionary-similarity cap of 0.50. The only residual overlap
    at any length was two five-word sequences, both dictated, and
    none at six words or more; the 20 of the 509 identifiers that
    appear in the chapter are all serialized-schema tag values or
    public ERC-20 and ABI names.
- *Clean-side addition (2026-11-05) -- R17.8.1–R17.8.4 and T17.8.1–T17.8.7.*
  Reloaded-original. Written by a session that never read the forbidden corpus,
  from this repository's own code and a laboratory observation of public node
  behavior (nodes that refuse `eth_getLogs` ranges above a node-specific
  limit). They take no forbidden-class input, so chapter 01 R38 is not
  engaged and no gate pass is required.
- *Clean-side addition (2026-11-05) -- R17.8.3a, the V2 cursor sentence of
  R17.8.3 and T17.8.9–T17.8.12.* Reloaded-original. A second-session review of
  PR #248 found that the look on the chain of chapter 51 R31a could not reach a
  late spend within its budget. Written by a session that never read the
  forbidden corpus, from this repository's own code. It takes no
  forbidden-class input, so chapter 01 R38 is not engaged and no gate pass is
  required.
- *Clean-side addition (2026-12-11, PR #594) -- the status note of 2026-12-11
  after R17.8.2.* Reloaded-original. It records the maintainer's decisions of
  2026-12-11 and 2026-12-12 on a node that refuses `eth_getLogs` for every
  range. Written by a session that never read the forbidden corpus, from this
  repository's own code and from the answers of public nodes of BNB Smart Chain
  to `eth_getLogs` requests of several sizes. The reference's behavior on this
  point was not checked. It takes no forbidden-class input, so chapter 01 R38
  is not engaged and no gate pass is required. No cleared sentence was edited.
- *Clean-side addition (2026-12-13, PR #624) -- the status note of
  2026-12-13 after R17.8.3a and T17.8.14–T17.8.18.* Reloaded-original. It
  records the maintainer's decision of 2026-12-13 on the log search of a
  node that is
  asked on its own. Written by a session that never read the forbidden
  corpus, from this repository's own code. The reference's behavior on this
  point was not checked. It takes no forbidden-class input, so chapter 01 R38
  is not engaged and no gate pass is required. No cleared sentence was edited.
- *Spec Reader addition (2026-12-14) -- the status note of 2026-12-14 to
  R17.8.1 and the status note of 2026-12-14 after R17.8.4.* Authored by the
  KDF Spec Reader from the rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02
  §2.15A and from this repository's own code. The notes record behavior, a
  coins-file field name and a Reloaded field name only; no private
  implementation expression. They take forbidden-class input, so chapter 01
  R38 is engaged and a KDF Dirty Gate pass is required. *Dirty Gate clearance:* submitted on 2026-12-14. Its
  verdict and scope attestation are recorded in an entry added after this
  one; this entry is not edited. No cleared sentence was edited.
- *Dirty Gate clearance (2026-12-14) -- the two status notes of 2026-12-14
  named in the entry above, and that entry.* The 81 lines added with them
  **passed the KDF Dirty Gate** on 2026-12-14 (PASS, 0.02, no leaks, no
  chapter 02 R13 findings), in a pass run by a context other than the one
  that authored them (chapter 01 R41). Its record:
  - *Extent.* The 81 added lines, compared against the rows `v2.6.0-beta`
    and `v3.0.0-beta` of chapter 02 §2.15A. Covered at each row: the EVM
    coin's V1 swap operations (the payment-sent query, the one-shot search
    for a spend or a refund, the wait for a spend and the confirmation
    wait), token and platform activation as far as the window field goes,
    the shared event-search helper, the per-request node failover layer,
    and the taker's read of the start block; about seven source units per
    row. Not compared: two merges of 2021, which precede the baseline
    anchor and are an allowed input class, and three reports of the
    reference epoch that were not identified to the gate. That gap is left
    visible here.
  - *Method.* By reading, combined with a mechanical token search across
    both rows and the forced-versus-free test on every code-shaped token.
    `tools/clean_room_gate.py` was not run, because the added lines embed
    no source-code block for its file test to measure.
  - *Measure.* 0.02 on the chapter 01 R35 discretionary-expression basis.
    The only matching token is the public coins-file field name, which is
    dictated.
- *Clean-side addition (2026-12-14, PR #631) -- the status note of
  2026-12-14 after R17.8.2 and T17.8.19.* Reloaded-original. It records the
  maintainer's decision of 2026-12-14 on the window of a node that is asked
  on its own.
  Written by a session that never read the forbidden corpus, from this
  repository's own code. The reference's behavior on this point was not
  checked. It takes no forbidden-class input, so chapter 01 R38 is not
  engaged and no gate pass is required. No cleared sentence was edited.
- *Clean-side addition (2026-12-19) -- the status note of 2026-12-19 after
  R17.8.2 and T17.8.20 to T17.8.25.* Reloaded-original. It records the
  maintainer's request of 2026-12-19 on log reads that converge and
  remember. Written by a session that never read the forbidden corpus, from
  this repository's own code. The reference's behavior on these points was
  not checked. It takes no forbidden-class input, so chapter 01 R38 is not
  engaged and no gate pass is required. No cleared sentence was edited.
- *Clean-side addition (2026-12-21, PR #687) -- the status note of
  2026-12-21 after R17.8.2 (logs through a filter) and T17.8.26 to T17.8.31.*
  Reloaded-original. It records the plan of 2026-12-19 for log reads of
  EVM nodes and the public answers of two BNB Smart Chain hosts to the
  filter methods. Written by a session that never read the forbidden
  corpus, from this repository's own code. The reference's behavior on
  these points was not checked. It takes no forbidden-class input, so
  chapter 01 R38 is not engaged and no gate pass is required. No cleared
  sentence was edited.
- *Spec Reader addition (2026-12-26) -- the status note of 2026-12-26
  after §17.2.2 and the five pointers of that date after §17.2.3, §17.4.4,
  §17.5.4, §17.5.7 and §17.11.* Authored by the KDF Spec Reader. Inputs:
  the public ABI files of the maker, taker and NFT-maker contracts at the
  rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02 §2.15A; the
  version-two EVM coin operations at those rows, read only for which
  secret each call passes; and this repository's own code. The notes
  record contract behavior, public ABI method and event names and
  Reloaded's own behavior; no private implementation expression. They
  take forbidden-class input, so chapter 01 R38 is engaged and a KDF
  Dirty Gate pass is required. *Dirty Gate clearance:* **passed the KDF
  Dirty Gate** on 2026-12-26 (PASS, 0.01, no leaks, chapter 02
  reference-state check clean), in one pass with the chapter 52 and
  chapter 09 additions and the chapter 02 row of that date, run by a
  context other than the one that authored them (chapter 01 R41). No
  cleared sentence was edited. Its record:
  - *Extent.* The version-two contract ABIs (maker, taker, NFT maker),
    the version-two EVM and NFT coin operations, the version-two maker
    and taker machines and their runner, the version-two status RPCs,
    the version-two message receive path, the gossip dispatcher's
    watcher-topic branch, the points where the watcher switches are
    read, the topic subscriptions of legacy coin activation, and the
    order-matching start of a version-two swap. Twelve source files
    compared at each of the rows `v2.6.0-beta` and `v3.0.0-beta`, plus
    a search across the whole record at both rows for the two
    switches, the watcher topic and the reward flag.
  - *Method.* By reading, combined with a mechanical comparison of
    six-word sequences between the added text and the compared files,
    which found no shared sequence. `tools/clean_room_gate.py` was not
    run.
  - *Measure.* 0.01 on the chapter 01 R35 discretionary-expression
    basis.
  - *Sibling-repository citation (chapter 01 R14):* the public
    swap-contract repository `KomodoPlatform/etomic-swap` (mirrored
    commit-for-commit at `GLEECBTC/etomic-swap`; both serve the same
    `dev` tip). The earliest commit containing the standalone version-two
    maker, taker and NFT-maker contracts is
    `d2de9a539818af6cfabd6e7b26c19c9565ffa268` (2024-04-17). The state
    read is the row `etomic-swap dev (as of 2026-03-04)`. The contracts'
    license is MIT by their SPDX headers. Not part of the forbidden
    corpus. Between the earliest commit and that row the contracts
    changed only in formatting, compiler pin, and the dropped refusal
    of a zero dex fee on the ERC-20 taker payment. The caller and payee
    rule did not change.
  - *Not determined:* whether the contract code deployed at the
    addresses in the coins file was built from that source (no on-chain
    code comparison was made).
- *Spec Reader addition (2026-12-28) -- §17.10.1 (R17.10.1 to R17.10.6,
  the corrections note of that date and T17.10.1 to T17.10.6), and the
  pointers of that date in chapters 13, 16, 33, 50, 52 and 57.* Authored by
  the KDF Spec Reader. Inputs: the rows `v2.6.0-beta` and `v3.0.0-beta` of
  chapter 02 §2.15A (the version-two maker and taker machines, the
  version-two EVM coin operations, the EVM coin's trade-fee estimates,
  allowance handling, key derivation and swap-transaction send, the
  shared swap balance checks and reservation totals, the dex-fee factory,
  and EVM activation), public EVM and ERC-20 semantics, and this
  repository's CRD. The additions record behavior, public wire, ABI and
  configuration names only; no private implementation expression. They
  take forbidden-class input, so chapter 01 R38 is engaged and a KDF
  Dirty Gate pass is required. *Dirty Gate clearance:* pending; its verdict
  and scope attestation are to be recorded in an entry added after this
  one. No cleared sentence was edited.
- *Dirty Gate clearance (2026-12-28) -- the additions named in the entry
  above, and that entry.* **Passed the KDF Dirty Gate** on 2026-12-28
  (PASS, 0.02, no findings), compared at the rows `v2.6.0-beta` and
  `v3.0.0-beta` of chapter 02 §2.15A, in a pass run by a context other than
  the one that authored them (chapter 01 R41). Its record:
  - *Extent.* The version-two swap start path for EVM coins at both rows:
    the version-two maker and taker state machines and their negotiation
    messages; the EVM coin's version-two swap operations, allowance
    handling and the wait for an allowance; the EVM trade-fee estimates
    and swap balance checks; the EVM swap-key derivation per signing
    policy, the dex-fee computation and its waiver comparison; EVM
    activation of version-two contracts and the node code-read request.
    About six source units per row were read in part; phrase searches
    covered 1,506 source files across both rows.
  - *Method.* By reading, combined with targeted phrase and identifier
    searches at both rows, each row read at its full commit and not
    through the working tree of the clone. The candidate embeds no
    source-code block, so `tools/clean_room_gate.py` does not apply. A
    further word-sequence check against comments and string literals
    could not run in the gate's context, because the shell guard blocks
    it there; that gap is left visible here, not worked around.
  - *Measure.* 0.02 on the chapter 01 R35 discretionary-expression basis.
    Every matching token passed the forced-versus-free test as dictated
    or public, or as already established in cleared chapters: wire
    fields, activation and coin-configuration keys (the gas-limit keys
    and the gas-estimate multiplier among them), contract ABI method
    names and the ERC-20 `approve`, serialized swap state and event
    names, and dex-fee variant names. No private identifier, error or log
    string, copied comment, module tree, internal test name or
    transcribed body was found.
- *Review revision (2026-12-28) -- §17.10.1 and the six pointers of that
  date in chapters 13, 16, 33, 50, 52 and 57.* After a review of the
  additions above, before they were merged, the KDF Spec Reader changed
  its own unmerged text only; no cleared sentence was edited. The
  changes: R17.10.1, the corrections note and the chapter 33 and 52
  pointers now say that the reference's per-coin presence of the
  swap-contract fields does not match chapter 33 R6 and chapter 52 R72,
  and the *Reloaded* line of R17.10.1 states the presence rule as an open
  decision of this project. R17.10.6 item 4 states that validation of the
  maker payment and of the taker funding reads no contract state at
  either row, and the corrections note names the three passages of
  §17.4.2, §17.5 and §17.5.3 that say otherwise. The *Reloaded* line of
  R17.10.2 and the chapter 57 pointer name this project's unscaled
  estimate of the version-two allowance `approve` as a divergence from
  the reference, with a pointer to the chapter 57 *As built* note of
  PR #107. R17.10.3 item 1 states that an EVM coin has no burn key of its
  own, so the resolved key is the network's 33-byte key. R17.10.1 item 2
  cites chapter 52 §52.10A item 6.3 in place of item 3. The chapter 50
  pointer no longer calls R50.24 an early refusal: it acts at the swap
  send, which for the maker comes after the taker's funding. The six
  pointers were rewrapped to the chapter width. *Dirty Gate clearance:*
  **passed the KDF Dirty Gate** on 2026-12-28 (PASS, 0.00, delta only),
  compared at the rows `v2.6.0-beta` and `v3.0.0-beta` of chapter 02
  §2.15A, in a pass run by a context other than the one that authored the
  revision (chapter 01 R41). Its record:
  - *Extent.* The working-tree delta against the committed state of this
    section in chapters 13, 16, 17, 33, 50, 52 and 57: the swap-contract
    fields of the negotiation, the EVM coin's burn and waiver key, the
    validation of the version-two maker payment and taker funding, and the
    scaling of the allowance `approve` estimate. About seven reference
    source files per row were read, plus targeted searches. The rest of
    the additions was not gated again; the clearance entry above covers it.
  - *Method.* By reading, combined with mechanical searches and a
    comparison of the payment-validation area between the two rows. The
    delta embeds no source-code block. The cross-references inside this
    repository were checked and resolve.
  - *Measure.* 0.00 on the chapter 01 R35 discretionary-expression basis.
    Every matching token is a public configuration key, a public ABI name,
    or already in gated text.
- *Reloaded-original addition (2026-12-28): the status note at the end of
  §17.10.1 on the key `swap_v2_1`.* Written from this repository's own code
  and the cleared facts of chapter 59 R59.4.7. The forbidden corpus was not
  consulted, and it needs no Dirty Gate pass. No cleared sentence was
  edited.
