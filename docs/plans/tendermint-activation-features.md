# Plan: Tendermint activation features

**Status:** in progress (items 2, 3 and 5's refusal are done; item 4, transaction history, is built in PR #363 (0.5.0); the public-key form (item 1b) and the WalletConnect form (item 1a, PR #393; its lab row L3 is owed) are built (0.5.0); open: item 6 (not in 0.5.0), the hardware signing package (item 7), the per-swap lock choice and the chain-refund path (CRD ch.18 D18.11.1–D18.11.3), and turning Tendermint swaps on again; deferred by maintainer decision 2026-10-11, custom tokens and the HD `path_to_address` shipped in PR #319, the swap-path fixes and the priority fees in PRs #299 and #323) — **Last reviewed:** 2026-12-26

> **Status note (2026-12-26).** The Status line above is the maintainer's to update. Since it was written: item 6,
> the task form of `enable_tendermint_token`, is to be built in 0.7.0; item 7 is parked until the Trezor firmware
> supports Cosmos; the per-swap lock choice, the chain-refund path and turning Tendermint swaps on are planned in the
> section *Tendermint swaps on* (0.7.0) below.

> **Context:** created 2026-10-11 on
> `fix/activation-api-parity`. That branch brings Tendermint activation to wire
> parity (error names, `error_data` shapes, HTTP statuses, error placement and
> failure mapping, CRD ch. 36). The features below are what the reference
> implementation (GLEEC KDF `v3.0.0-beta`) supports and Reloaded does not; they
> were deferred by maintainer decision on 2026-10-11 and belong to a separate
> branch.

> **Beta availability (2026-10-26).** By maintainer decision Tendermint coins
> and tokens are wallet-only in 0.3.0-beta.1 and on `dev` as of 2026-11-08 (Tendermint
> swaps were added to the 0.4.0 scope on 2026-11-08 and put aside again on
> 2026-11-10): while
> `TENDERMINT_SWAPS_AVAILABLE` (`coins/lp_coins_ops.rs`) is `false`, activation,
> balances and `withdraw` work, while `setprice`, `buy`, `sell` and
> `start_swap` refuse the coin and an order with a Tendermint coin saved
> by an earlier version is cancelled at startup; a
> swap already in progress still completes or is recovered (CRD ch. 18 and
> ch. 36 availability notes). Swaps are planned to return in a later release.
> Until a dedicated Tendermint swap plan exists, turning swaps back on (setting
> the constant to `true` and retiring its refusal tests) is recorded here; its
> place in the order below is the maintainer's call.
>
> *2026-12-26:* by the maintainer's decision of this date the swap work stays in
> this plan; it is planned in the section *Tendermint swaps on* below.

> **Saved orders are kept (2026-11-22).** An order with a Tendermint coin saved
> by an earlier version is no longer cancelled at startup. It is kept, so
> `my_orders` lists it and `cancel_order` removes it, but it is never announced
> or matched, and one log line names it (CRD ch.60 R60.6.5, status note of this
> date).

## Interim behavior on `fix/activation-api-parity`

Reloaded used to accept any `activation_params` and ignore it, so a request for
a public-key (Ledger / watch-only) or WalletConnect activation silently
activated with the local context key. A user who asked for a device-backed
activation got a hot-key one without knowing. Until the features below land,
Reloaded rejects a request that carries a WalletConnect `activation_params` (the public-key form is built, 2026-11-16, item 1b) with
`PlatformCoinCreationError` (`{ticker, error}`, HTTP 500) -- the discriminant the
reference uses for an unsupported signing context -- instead of activating with
the local key. This is a deliberate, temporary divergence recorded in ch. 36
§36.7; the reference accepts these requests.

## Features to implement

References are to CRD ch. 36 (Dirty-Gate-passed).

1. **`activation_params` signing policies** (R36.1.3):
   - *Public-key form* `{"type": "WithPubkey", "params": {"pubkey": {"type":
     "secp256k1" | "ed25519", "value": [<bytes>]}, "is_ledger_connection":
     <bool>}}`: watch-only / Ledger-flagged activation from a caller-supplied
     key.
   - *WalletConnect form* `{"type": "WalletConnect", "params":
     {"session_topic": <string>}}` (ch. 22 for the WalletConnect side).
   - *Public-docs WalletConnect form* `{"priv_key_policy": {"type":
     "WalletConnect", "data": <topic>}}`, treated exactly as the WalletConnect
     form. The public docs show this form; the reference rejects it. The
     maintainer decided to accept both forms. The decision is taken; its
     implementation has not started (no PR, no code).
   - Malformed input is the dispatcher's `InvalidRequest`, never a crash (the
     reference panics on some malformed keys; Reloaded must not).
   - When this lands, drop the interim rejection above.
   - *State of the parts (2026-11-15).* The coin-side WalletConnect signer exists
     (`mm2src/coins/tendermint/wc_integration.rs`, `WcCoinSigner`, with unit tests).
     What does not exist is the activation side: no activation policy variant
     holds it and no construction site builds a coin with it, so a request cannot
     reach it. The WalletConnect form (item 1a) and the public-key form (item 1b)
     are the two remaining pieces of this item.
   - *Item 1b built (2026-11-16, 0.5.0).* The public-key form activates a
     watch-only coin: `TendermintActivationPolicy::PublicKey` holds the key and
     the Ledger flag, the account is derived by the public SDK rule of the key
     type (secp256k1 or ed25519, D36.17 (c)), and nothing is contacted at
     activation. A malformed `activation_params` is now an `InvalidRequest`
     parse failure at the request. `withdraw` and the staking requests answer
     the unsigned documents of R36.14.17 (D36.18 (a)), with the Amino form and
     the threefold fee under the Ledger flag; every path that would sign with a
     node-held key is refused with `PrivKeyNotAllowed::WatchOnlyCoin`; orders
     stay refused (R18.11.23a, D18.11.10 (a)). Lab row L4 (ATOM mainnet, any
     funded address) is owed before READY. The WalletConnect forms stay
     refused until item 1a.
     The unsigned result follows CRD ch.36 §36.14.8 (R36.14.29 -- R36.14.32;
     status note of 2026-11-16 there).
     This tree has no IBC `withdraw`, so a watch-only coin cannot produce an
     unsigned IBC document; that is a separate item (the IBC send route).
   - *Item 1a built (2026-11-16, 0.5.0).* Both WalletConnect forms
     (`{"type": "WalletConnect", "params": {"session_topic": ...}}` and the
     public-docs `{"priv_key_policy": {"type": "WalletConnect", "data": ...}}`,
     accepted exactly alike) activate a coin the paired wallet signs for:
     `TendermintActivationPolicy::WalletConnect` holds the session topic, the
     wallet's account key and the Ledger flag, and the interim rejection is gone.
     The activation reads the live session for the coin's chain (R36.14.14, with
     D36.16 (b): the key record of that chain, else one parameterless
     `cosmos_getAccounts`, and a refusal when the key does not give the session's
     account); `withdraw` and the staking requests are signed by the wallet
     (`cosmos_signDirect`, or `cosmos_signAmino` for a Ledger-backed session),
     `withdraw` answers the signed transaction and broadcasts nothing, the staking
     requests broadcast as they do with a local key; a wallet that does not sign
     fails with the typed `SigningError` (D36.15 (b), HTTP 500). Orders stay
     refused (R18.11.23a, D18.11.10 (a)); swaps are not in this item (R18.11.51).
     Lab row L3 (a WalletConnect-capable Cosmos wallet, ATOM mainnet, activation
     by key record and by enumeration, one withdraw signed in the wallet and
     broadcast, one refusal, a Ledger-backed wallet if available) is owed before
     READY. The top-level `priv_key_policy` request member keeps refusing the
     WalletConnect spelling at request parsing (`InvalidRequest`); only the
     `activation_params` spellings above activate.
2. **HD-wallet mode**: honor `path_to_address` under the coin's derivation path
   (R36.1.2, R36.1.4 step 3). The ch. 36 code-quality finding applies: derive
   the public key from the activated private key, not the wallet's root public
   key, and verify with an HD signing test.
   *Implemented (PR #319).* Under an HD login the coin's key is derived from the
   seed at the coin's `derivation_path` plus `path_to_address`, with the
   derivation the UTXO coins use; an iguana login is unchanged. The public key is
   derived from the activated private key, and a test signs a withdrawal at a
   non-default path and verifies it against that path's public key. Tendermint no
   longer runs on the passphrase-hash key; the address changes at the upgrade
   (changelog upgrade note).
3. **Custom tokens**: the `protocol` member of `tokens_params[]` and of
   `enable_tendermint_token`, with `CustomTokenError`
   (`{"DuplicateTickerInConfig": {"ticker_in_config": ...}}`).
   A custom token must be wallet-only, as for EVM (ch. 35 R35.2.7); the EVM
   side was fixed by `e18eca319` of 2026-10-12, merged with PR #21 on
   2026-10-13 (issue #16, closed).
   *Implemented (PR #319).* Both methods accept the inline `TENDERMINTTOKEN`
   protocol; a duplicate of a configured ticker is the `CustomTokenError`; the
   token is marked custom and is wallet-only.
4. **`tx_history: true`** starts background transaction-history fetching
   (Reloaded accepts the flag and does nothing).
   *Built in PR #363 (0.5.0).* `tx_history: true` on the platform coin starts the
   fetcher of CRD ch.36 R36.14.3; `my_tx_history` serves the platform coin and
   its tokens from the platform's store (R36.14.1, R36.14.2). Decided
   2026-11-15: the history state is `InProgress` during the first pass
   (D36.10 (b)); the store is meant to be byte-compatible with the reference as R36.14.10
   states it (D36.11 (a); unit-tested against the chapter's wording and checked in the lab
   (TH-3, 2026-11-15 and 2026-11-16) with a reference build on the lab network as
   the other writer, in both directions: a fresh store written by each program,
   each program continuing the other's store, and a store written by an earlier
   head backfilled and then listed by the other program, with the same rows,
   identifiers and address-index entries; the other reference binary refuses
   that network and was not run; the position counting follows the cleared
   §36.14.6); amounts follow D36.12 (b); denominations resolve as at the
   reference (D36.13 (a'): the platform `denom`, else the first coins-file entry
   of any platform), and the store is read again from the chain when that lookup
   changes (D36.21 (b)); the fee, the empty fee list and the staking events
   without a delegator follow D36.19 (b) and D36.20 (b); no row for a
   chain-side HTLC refund or a completed undelegation (D36.14), which stays a
   planning question. Native builds only. Limitation: the history of a custom
   token that is absent from the coins file does not exist in 0.5.0. A later
   package, not scheduled: a Reloaded-side identifier scheme for transfers the
   reference does not count (such custom-token transfers). *Address index for every store-served
   family (built in PR #380, the follow-up to PR #363, 0.5.0).* The store's address index
   is created and written for every coin the SQLite history store serves (BCH and
   SLP tokens included; their listing is unchanged), and the BCH/SLP fetcher
   prepares it at start; in PR #363 only Tendermint coins wrote it. Owed before the 0.5.0 beta
   freeze: the SLP token store comparison against the reference writer. The BCH row (one transaction, fresh stores
   of both programs, each listing the other's) was run on 2026-11-16 with equal results, and the
   interrupted-first-pass leg of the TH-2 row on a local chain passed in the lab on 2026-11-16.
5. **Hardware `priv_key_policy`.** The reference ignores `priv_key_policy` for
   Tendermint, so `"Trezor"` silently activates with the context key (ch. 36
   code-quality finding).
   *Decision (2026-11-15).* An explicit typed refusal of a hardware policy is
   built (the change that adds this note): the request member is declared, an
   absent value or `ContextPrivKey` activates as before, and a hardware value
   is refused before any network access with a typed Tendermint init error,
   answered as `PlatformCoinCreationError` like the interim rejection of
   `activation_params`. A deliberate divergence from the reference until
   hardware signing exists (ch. 36 §36.7, status note of 2026-11-15). Any
   other value of the member, such as the WalletConnect form, fails request
   parsing (`InvalidRequest`, HTTP 400) until item 1 builds its activation.
   Building
   Trezor signing for Cosmos coins is a future package, item 7.
6. **Task-managed single token family** `task::enable_tendermint_token::*`
   (D36.2). *Not in 0.5.0 (decision 2026-11-15).*
   *Build in 0.7.0 (maintainer's decision of 2026-12-26)*, in one PR of its
   own, apart from the swap steps of *Tendermint swaps on*. The family mirrors
   `task::enable_erc20::*` on `dev`: `init`, `status`, `user_action` and
   `cancel` over an active Tendermint platform coin, served by the same generic
   token-task handlers. The request takes the fields of `enable_tendermint_token`
   and the finished task returns its result; task states, errors and the
   already-active check follow `task::enable_erc20`. The reference routes no such
   family (D36.2), so the change also adds a row to
   `docs/API_REFERENCE_DEVIATIONS.md` and a dated status note under D36.2 in
   ch. 36; a node or wallet that never calls the family sees no change.
7. **Trezor signing for Cosmos coins** (future package, not scheduled). A
   device-backed signer for Tendermint activations; it would replace the
   refusal of item 5 for the policies it serves.
   *Parked (maintainer's decision of 2026-12-26)* until the Trezor firmware
   supports Cosmos; public Trezor sources show no native Cosmos signing. A
   Ledger account already signs through a WalletConnect wallet (item 1a).

## Order

Items 2 and 3 are done, item 4 is built (PR #363) and item 1b, the public-key
form, is built (0.5.0). Item 1a, the WalletConnect form, is built (0.5.0, note
under item 1; its lab row L3 is owed). The remaining order: item 5's future
package (item 7). Item 6 is not in 0.5.0.

*2026-12-26:* item 6 is built in 0.7.0, independent of the swap steps; the swap work is ordered in *Tendermint swaps
on* below.

## Tendermint swaps on (0.7.0)

> **Context (2026-12-26).** This section plans the return of Tendermint swaps for 0.7.0. While
> `TENDERMINT_SWAPS_AVAILABLE` is `false`, `setprice`, `buy`, `sell` and `start_swap` refuse the coins, they decline
> every match, and a saved order is kept but never announced. Work on the swaps was started on 2026-11-10 and parked
> the same day by the maintainer's decision, before any code was committed; it starts again from `dev` at
> 0.7.0-alpha.1. Governing CRD: ch.18 §18.11 (the swap behavior of the reference and the decisions D18.11.1 --
> D18.11.4, D18.11.10 -- D18.11.13; §18.11.21 merged with PR #732), ch.13 (the pointer after R13), ch.36,
> ch.51 (R18, R100, R137, §51.6M), ch.59 §59.4A and ch.60.

### What exists on `dev`

- The legacy (v1) swap operations of the coin and the token: the taker fee in the standard and the burn form, the
  HTLC creation and claim, payment and fee validation, the spend search by the HTLC state, secret extraction and the
  confirmation wait (CRD ch.18 §18.11).
- The fixes of PR #299: the fee validation of the burn form, the own-payment check by HTLC id, the trade-fee labels of
  tokens, `avg_blocktime` 0 refused, and the decline of non-empty protocol information (R18.11.34).
- The claim lookup shared by the spend search and the claim wait (PR #493, status note after R18.11.19).
- Trade-fee estimates under each swap fee policy level (PR #323). Lab row PASSED on 2026-11-10 on a local chain with
  the HTLC module.
- The order-time refusal of a coin without a local key, also for its tokens (R18.11.23a, PR #319). It covers the
  watch-only and the WalletConnect coins of 0.5.0.
- A coin whose account prefix selects no HTLC dialect (ATOM, OSMO) is wallet-only (as-built note under R18.11.23).
- Saved orders of a Tendermint coin are kept, not cancelled (ch.60 R60.6.5, status note of 2026-11-22).
- The R100 table lists the family as `SwapsOff` (`coins/swap_evidence.rs`). A test ties that entry to the switch, so
  switching swaps on without adopting R100 fails CI.

### Decided

1. **The maker lock, per swap (D18.11.1 and D18.11.2, maintainer's decision of 2026-11-09, option (c), asymmetric).**
   Two Reloaded nodes that both declare a Tendermint lock capability use the multiplied maker lock, and the receiver
   requires at least the expected lock. Toward a counterparty without the capability, in either role, the reference
   derivation (R18.11.1) and the equality check (R18.11.5) apply, with no decline and no switch. The choice is made
   at the match and kept in the saved swap.
2. **The refund by the chain (D18.11.3, maintainer's decision of 2026-11-09, option (b)).** The swap waits for the
   chain's own refund by height (R18.11.17) and records the refund event with a marker that names the HTLC id and the
   closing block. How a coin history shows the refund is decided separately (ch.36 D36.14; the future package at
   the end of this plan).
3. **No watchers for the family** (R18.11.26), as at the reference.
4. **No IBC-routed swaps** (R18.11.25).
5. **The claim fee raise of 0.6.0 does not apply.** It covers EVM and UTXO claims only
   ([legacy-claim-finality-and-fee-raise.md](legacy-claim-finality-and-fee-raise.md), non-goals).
6. **Fee descriptors of a reference record (D18.11.13, maintainer's decision of 2026-12-26, option (b)).** When a
   reference record of a paying Tendermint token is loaded or resumed, a payment fee labeled with the token counts
   toward the platform coin in the amounts a resumed swap reserves; the fee to send the taker fee counts as recorded.
   The record is shown as stored, and `docs/GLEEC_COMPATIBILITY.md` documents the reading.
7. **The platform-coin check for a paying token's gas stays (maintainer's decision of 2026-12-26).** Order
   placement, `trade_preimage` and swap start refuse with `NotSufficientBaseCoinBalance` when the platform coin
   cannot pay the gas of a paying token (the *Our side* note after R18.11.72), where the reference starts the swap
   and fails at its first send (R18.11.70 -- R18.11.72). It is documented as a difference from the reference.
8. **The capability word after an empty first value (D18.11.4, maintainer's decision of 2026-12-26, option (a)).**
   When the coin's first value of the protocol information is empty, one MessagePack nil takes its place and the word
   follows. Ch.59 gets one sentence for the empty-first-value case.
9. **Swaps of a WalletConnect coin (D18.11.10, maintainer's decision of 2026-12-26, option (b); it was (a) for 0.5.0
   on 2026-11-15).** A coin activated through WalletConnect without the Ledger flag, and its tokens, may swap as at
   the reference: the account public key is the HTLC key, and every swap transaction waits for the person's approval
   in the wallet. A Ledger-backed session and the public-key form stay refused (R18.11.23a). Planned in S7.
10. **A non-zero HTLC query answer (D18.11.11, maintainer's decision of 2026-12-26, option (b)).** Only code 0 without
    a record, or the module's not-found code, means "not sent". Any other code is retried within the step's time and
    then answers an error. The same reading serves the spend search and the payment validation.
11. **The result code of the fee transaction (D18.11.12, maintainer's decision of 2026-12-26, option (b)).** The maker
    requires result code 0 of the taker's fee transaction.

### Spec Reader answers (2026-12-26)

The six questions sent on 2026-12-26 are answered in CRD ch.18 §18.11.21 (R18.11.59 -- R18.11.73, T18.11.17 --
T18.11.21), which passed the Dirty Gate on 2026-12-26 and was merged with PR #732.

1. *Version two* (R18.11.59 -- R18.11.61, pointer after ch.13 R13): the family has no version-two swap at the
   reference. A pair with a Tendermint coin or token runs the legacy protocol even when both sides announce version
   two, silently and without a decline. Reloaded must do the same (R18.11.61); S1 carries it.
2. *Restart and manual recovery* (R18.11.62 -- R18.11.64): a restart reads no chain state for the family; the resumed
   stage reads only the own-payment check and the claim search, and neither treats `Refunded` as an end. Manual
   recovery answers by the HTLC state. S2 carries it.
3. *Claims near or after expiry* (R18.11.65, R18.11.66): a claim of an HTLC that is no longer `Open` fails at the fee
   simulation and is not retried in the run; a claim that lands in the expiry block fails on chain and its fee is
   charged. The block order at expiry is owed a check (T18.11.19); the public irismod reading in S2 is the expected
   result. S2 carries it.
4. *Saved records* (R18.11.67 -- R18.11.69, correction note after R18.11.69): the transaction identifier is the
   `TxRaw` hex and the lower-case SHA-256 of those bytes; the refund-failed event carries only the swap-error text; a
   paying token's fee descriptors in `Started` name the token although the amounts are platform-coin gas. How Reloaded
   reads those descriptors is D18.11.13 (*Decided*, item 6). The correction note also says that the placeholder of a
   chain refund hashes to the SHA-256 of the empty byte string. S5 carries it.
5. *Platform-coin balance for a token's gas* (R18.11.70 -- R18.11.72): the reference never reads the platform coin of
   a paying token before the swap, so a token swap with too little platform coin starts and fails at its first send.
   A receiving token's claim fee is checked against the platform coin. Reloaded already checks the platform coin for
   a paying token as well (the *Our side* note after R18.11.72); this is a local refusal that no peer sees, and it
   stays (*Decided*, item 7).
6. *Newer rows* (R18.11.73): no tabled row newer than `v3.0.0-beta` changes the family's swap behavior.

### Work packages

One pull request each. Every change before S6 stays behind the switch, so nothing becomes reachable from the RPC.

#### S1. Lock choice per swap

*Built in PR #756, behind the swap switch (CRD ch.18 §18.11.22, as-built note).*

- The capability word in the protocol information of the coin and its tokens, in the layout of D18.11.4 (*Decided*,
  item 8: one MessagePack nil, then the word; the sentence for ch.59 lands with this change). The decline
  of non-empty protocol information (R18.11.34) is replaced by the reading of ch.59 R59.4A.2: the word is read,
  unknown keys are ignored, and a malformed word declares nothing. The R59.4A.4 table gets its Tendermint row.
- The choice is made at the match from both words and carried into the swap's start, and the saved swap keeps it.
  A record without the choice is the reference lock, so older records and resumed swaps stay as they are.
- The lock derivation (R18.11.1) and the validation (R18.11.5) read the choice: the multiplied maker lock and the
  minimum-lock check between capable nodes, the base lock and the equality check otherwise.
- The rest of R18.11.5 toward every counterparty: `time_lock`, `timestamp` 0, the node's copy equal to the supplied
  bytes, and the state `Open` (ch.18 §18.11.10, the open differences).
- A pair with a Tendermint coin or token starts the legacy machines whatever the peers announce (R18.11.61), with a
  test for both announcements (T18.11.17).
- CRD: Reloaded-original rules in ch.18 with this change. Lab: rows 1 to 3, 5 and 9 of *Still owed* below.

#### S2. Refund by the chain, restart and recovery

*Built in PR #761, behind the swap switch (CRD ch.18, status note of 2026-12-29 after D18.11.3, and its as-built
note).*

- The family is auto-refundable in the sense of ch.51 R18: the swap waits by height for the chain's refund (R18.11.17)
  and finishes with the refund event and the marker of D18.11.3. A claim found during the wait ends it as a spend.
- The broadcast honors the deadline it is given (ch.18 §18.11.10 names that it does not).
- Restart and manual recovery of a swap whose HTLC was claimed or refunded while the node was off: the reference
  records what R18.11.63 and R18.11.64 state; Reloaded records the refund of R18.11.17 instead (T18.11.18). A refused
  claim (R18.11.65, R18.11.66) follows the 0.6.0 claim rules below, with the HTLC state as the proof of a refund.
- Where a chain refund is found, the marker of D18.11.3 takes the place of the empty placeholder of R18.11.16 in
  every text that would name it: the look of ch.51 R137 item 1, which names the refund's hash, and the answer of
  manual recovery. Otherwise those texts name the SHA-256 of the empty byte string (correction note after
  R18.11.69).
- The public irismod source (`modules/htlc` as of commit `6b0685e98`, the last change to the module on `master` as of
  2026-12-26) refunds an expired HTLC at the start of the block whose height is the expiration height, before that
  block's transactions, and a claim requires the state `Open`. So a claim counts only when it is included in an
  earlier block; one in the expiry block or later fails with the module's "htlc not open" error (code 13). The claim
  deadline of a swap is therefore the block before the expiration height. This covers the Iris dialect
  (`irismod.htlc`) only; the Nucleus dialect (`nucleus.htlc`) needs its own check. Both are to be confirmed on a lab
  chain, since the module version a chain runs may differ (T18.11.19).
- The rules of 0.6.0 for a legacy taker's claim (claiming until the claim or the maker's refund is in; ch.51 §51.6M)
  and the Tendermint item of [swap-recovery-made-complete.md](swap-recovery-made-complete.md) (item 7, what a refused
  broadcast is), with the HTLC state as the proof of a refund.
- Lab: rows 4 and 10 of *Still owed* below; they need a lab build with short lock times.

#### S3. Query and fee result codes

*Built in PR #835, behind the swap switch (CRD ch.18, status notes of 2027-01-01 after D18.11.11 and after
D18.11.12).*

- D18.11.11 (*Decided*, item 10) changes the own-payment check (R18.11.22, R18.11.54), the spend search (R18.11.16)
  and the payment validation (R18.11.5), which read the same query answer: code 0 without a record or the module's
  not-found code is "not sent", any other code is retried within the step's time and then an error (T18.11.12
  item iii under (b)).
- D18.11.12 (*Decided*, item 11) changes the maker's fee validation (R18.11.21) only: result code 0 is required.
- CRD: Reloaded-original status notes under D18.11.11 and D18.11.12 with this change.
- Small; it may ride with S1 or S2.

#### S4. Two-node agreement (R100)

The family adopts CRD ch.51 R100 for its swap reads: the HTLC query, the transaction search and the transaction
lookup by hash. The R100 table entry changes from `SwapsOff` to `Adopted` in S6, together with the switch.

#### S5. Saved records from other nodes

*Built in PR #835, behind the swap switch (CRD ch.18, status note of 2027-01-02 after D18.11.13).*

A Tendermint swap saved by a GLEEC or Komodo node loads in Reloaded and is shown and recovered as Reloaded shows its
own. Records written by Reloaded need not load elsewhere.

- The identifiers of R18.11.67: a hash given in upper case matches the same transaction.
- The refund-failed event of R18.11.68 loads; such a record is recoverable by R18.11.64.
- The fee descriptors of a paying token (R18.11.69) are read as D18.11.13 decides (*Decided*, item 6): a payment
  fee labeled with the token counts toward the platform coin in what a resumed swap reserves until its own payment
  is sent; `my_swap_status` shows the record as stored. A row in `docs/GLEEC_COMPATIBILITY.md` documents it.
- Lab: row 11 of *Still owed* below (T18.11.20).

#### S6. Switching swaps on

- `TENDERMINT_SWAPS_AVAILABLE` becomes `true`; the refusal tests retire; the R100 entry becomes `Adopted`.
- Precondition: row (i) of T18.11.16 has shown, on an Iris and a Nucleus node, the code and codespace of the HTLC
  query's answer for an unknown id. S3 reads code 22 of codespace `sdk` as "no record" (the status note of 2027-01-01
  after D18.11.11); a chain that answered otherwise would stop every swap before its payment.
- The coins file decides per coin through `wallet_only`; a chain without an HTLC dialect stays wallet-only.
- Documentation: CHANGELOG (highlight and upgrade note), `RELOADED_VS_GLEEC.md`, `docs/GLEEC_COMPATIBILITY.md`,
  `README.md`, and dated status notes under the availability notes of ch.18 and ch.36. The difference of *Decided*
  item 7 goes into `RELOADED_VS_GLEEC.md` and `docs/GLEEC_COMPATIBILITY.md`.
- A dated status note after the *Our side* note after R18.11.72 and one after T18.11.21: the Reloaded behavior
  they describe is reached once Tendermint swaps are switched on; while the switch is off, orders of the family are
  refused before any balance check.
- Rows 1 to 12 and 14 of *Still owed* below have passed, on the build of this change or on a lab build of an earlier
  change of this section with the switch set. Rows 6, 7, 8 and 12 run on the lab build of this change. Row 13 belongs
  to S7.

#### S7. Swaps of a WalletConnect coin

Comes after S6, so that switching swaps on does not wait for a lab row that needs a person at a wallet.

- The order-time refusal of R18.11.23a is lifted for a coin activated through WalletConnect without the Ledger flag,
  and for its tokens. A Ledger-backed session and the public-key form stay refused, so T18.11.10 keeps those cases.
- The coin announces the account public key it was activated with as its HTLC key; no key of the node takes part
  (R18.11.50, T18.11.11).
- Every swap transaction (the fee send, the HTLC creation, the claim) is signed by one `cosmos_signDirect` request
  to the wallet and broadcast by the node, within the step's deadline less five seconds; a sequence mismatch is
  signed again; a refusal, a missing answer or a lost session fails the send, and the machine records that step's
  failure event (R18.11.51). The echoed-body comparison that D18.11.10 (b) names as a precondition is built (ch.36,
  as-built note of 0.5.0 on direct mode).
- The person must stay at the wallet for the whole swap. The documentation says so, and that a maker order of such a
  coin can be taken at any time.
- CRD: a Reloaded-original status note under D18.11.10 with this change.
- Lab: row 13 of *Still owed* below, with a real wallet.

### Not in this section

- Watchers, IBC-routed swaps and the claim fee raise (see *Decided* above).
- Swap protocol version two: the reference has none for the family (R18.11.59), and Reloaded keeps every Tendermint
  pair on the legacy protocol (R18.11.61).
- Hardware signing (item 7 above).
- The task form of `enable_tendermint_token` (item 6 above): built in 0.7.0 in its own PR; no swap step waits for
  it.

### Order and size

| Step | Needs | Size |
|---|---|---|
| S1 | none | medium to large |
| S2 | none | medium |
| S3 | none | small |
| S4 | none | small to medium |
| S5 | none | small |
| S6 | S1 to S5, the lab rows | small |
| S7 | S6; the real-wallet lab row | medium |

## Lab rows owed before swaps are switched on

These rows run on a chain with the HTLC module before `TENDERMINT_SWAPS_AVAILABLE`
becomes `true`, in the change that switches swaps on:

- **Trade-fee estimate under the swap fee policy (PR #323).** With a funded account
  and a lab-only `priority_gas_prices` array on the coin, `get_trade_fee` under each
  policy value (`Legacy`, `Low`, `Medium`, `High`) gives fees in the ratio of the
  selected gas prices (CRD ch.18 T18.6B.1, ch.35 T35.38). PR #323 covers this with
  unit tests only.
  *2026-11-10: PASSED on a local single-validator chain with the HTLC module: all four
  policy values gave fees in the ratio of the selected gas prices.*
- **Activation-feature rows (PR #319).**
  *2026-11-09: PASSED on the PR #319 build:* the activation and balance of a custom IBC
  token; the refusal of a duplicate ticker; the refusal of a wallet-only order; HD
  addresses equal to an independent BIP-44 derivation for the default path and for
  `address_id` 1; the iguana address identical to that of a control build.
- **Trade-fee estimate under each swap-fee-policy level (PR #323).**
  *2026-11-10: PASSED on a local single-validator chain: all four policy values gave
  fees in the ratio of the gas prices.*

### Still owed (2026-12-26)

Run on the local chain with the HTLC module and on the public test chains IRISTEST and NUCLEUSTEST. Reference
builds are release binaries run as black boxes: `v2.6.0-beta` on netid 8762 and `v3.0.0-beta` on netid 6133, as
ch.18 T18.11.3 names them (rows 2, 3, 5 and 9 to 12).

1. Reloaded with Reloaded: a swap with the multiplied maker lock on the chain.
2. A Reloaded maker with a reference taker: the base lock, and the reference's equality check passes.
3. A reference maker with a Reloaded taker: the base lock, and the swap completes.
4. A refund by the chain: the height-based wait ends with the refund event and the marker; a restart during the wait.
5. The protocol information toward a reference node (ch.18 T18.11.3).
6. The standard fee form validated by a reference maker (T18.11.14).
7. The public-network observations of T18.11.16.
8. A token swap (an IBC denomination) against a UTXO coin and against an EVM coin.
9. Legacy on a Tendermint pair when both sides announce version two, Reloaded with Reloaded and with a reference
   node (T18.11.17).
10. A restart after the chain's refund, and a claim at the expiry height with the module's code and codespace
    recorded, on the Iris and the Nucleus dialect (T18.11.18, T18.11.19).
11. Reference records of a token swap loaded in Reloaded (T18.11.20).
12. A token with the platform coin's balance at zero (T18.11.21).
13. A WalletConnect coin in a swap, with a real wallet (S7): a complete swap in each role, every step approved in the
    wallet; a refusal in the wallet and a lost session, each ending with that step's failure event; the HTLC key
    equal to the account public key (T18.11.11).
14. The secret kept by a claimed HTLC: on IRISTEST, and on NUCLEUSTEST, the module's record of an HTLC claimed in a
    swap still holds the claim's secret, and a taker whose transaction search finds no claim claims the maker
    payment with it (ch.18, status note of 2026-12-29 after D18.11.3, item 2). Required for S6 by the maintainer's
    decision of 2026-12-29.

Row 13 does not cover lab row L3 of item 1a: L3 checks the WalletConnect activation and a signed withdraw on ATOM,
which cannot swap. One session with the same wallet can run L3 first and then row 13.

### What the WalletConnect lab row needs on the maintainer's side

A WalletConnect-capable Cosmos wallet (mobile or extension) holding a small ATOM
balance, the pairing performed against a lab node, and about two hours of
availability for the row.

*2026-12-26:* row 13 of *Still owed* needs more. ATOM is wallet-only (no HTLC
dialect), so the swap row needs a wallet that holds a coin with an HTLC dialect,
on a public chain or on a test chain that the wallet can add, a funded
counterparty node, and the person at the wallet for the whole swap, about two
hours per role.

## Latent hazard: a key-less policy on the legacy HTLC path

Found 2026-10-18 while designing the WalletConnect availability switches of CRD
ch. 22 §22.9B. This is not a feature of its own; it is a constraint that items 1
and 5 above must satisfy, because both introduce an activation policy that has
no local key. The hazard is Tendermint's and exists independently of
WalletConnect -- any key-less policy triggers it.

**The path.** `TendermintCoin::get_htlc_key_pair` resolves the activation
policy's local key and returns `Option<KeyPair>`
(`mm2src/coins/tendermint/tendermint_swap_ops.rs:892`, via
`TendermintActivationPolicy::activated_key_or_err`); a policy with no local key
yields `None`. The legacy (v1) maker and taker state machines call it at swap
start (`mm2src/mm2_main/src/lp_swap/maker_swap.rs:616`,
`mm2src/mm2_main/src/lp_swap/taker_swap.rs:1113`) and pass the result to
`derive_htlc_pubkeys` (`mm2src/mm2_main/src/lp_swap.rs:1027`), which resolves it
as `map_or(node_pubkey, |k| k.public())` (lines 1035 and 1038): a coin that
returns no key pair does not fail the swap -- it **silently substitutes this
node's own persistent secp256k1 public key**. Tendermint does not override
`SwapOps::derive_htlc_pubkey`, so the default (the secp256k1 case of ch. 51 R64)
carries that key unchanged into the negotiation as the coin's HTLC pubkey.

**Why that matters.** Both legs read the announcement:

- The counterparty derives the HTLC recipient account from it --
  `send_htlc_for_denom` builds `AccountId::new(prefix, dhash160(other_pub))`
  (`tendermint_swap_ops.rs:173`) -- so the counterparty's payment is locked to
  an account derived from our node's internal key, not to the account the
  paired external wallet controls.
- Our own leg then fails late rather than early: every broadcast signs with
  `activated_key_or_err` (`mm2src/coins/tendermint/tendermint_helpers.rs:595`),
  which errors for a key-less policy, so the swap aborts mid-flight with a
  transaction error.

The dangerous property is the **silent substitution**, not the late failure. A
fix that only turns the late failure into a cleaner error still puts a pubkey
the wallet cannot sign with on the wire and still lets the counterparty lock
funds to the wrong account.

**Latent today, not live.** `TendermintActivationPolicy` has exactly one
variant, `PrivateKey(PrivKeyPolicy<TendermintKeyPair>)`
(`mm2src/coins/tendermint/tendermint_types.rs:242`). That alone is not the
guarantee: `PrivKeyPolicy` does have a key-less variant, `Trezor`, whose
`key_pair()` returns `None` (`mm2src/coins/lp_coins_context.rs:305`, `325`), and
`TendermintActivationPolicy::public_key` already handles it with an
`Unsupported` error. The guarantee is the construction site --
`tendermint_coin_from_conf_and_request` is the only place in the tree that
builds a Tendermint activation policy, and it always builds
`PrivKeyPolicy::KeyPair` or `HDWallet`, both from a concrete private key
(`mm2src/coins/tendermint/tendermint_coin.rs:174` and `192`). Nothing can hand
Tendermint `PrivKeyPolicy::Trezor` today. The hazard goes live the moment item 1
or item 5 adds a second policy variant or a second construction site.

*Update (2026-11-16, item 1b).* The second policy variant now exists:
`TendermintActivationPolicy::PublicKey` (a watch-only coin). It holds no local
key, so the wallet-only predicate refuses its orders (`has_local_key` is false for
it), a token uses its platform coin's policy, `get_htlc_key_pair` answers `None`,
and every swap send, claim, refund, message-signing and private-key path refuses
with `PrivKeyNotAllowed::WatchOnlyCoin` before any node is asked. The gate
described below stands unchanged; only the order-time refusal is relied on.

*Update (2026-11-16, item 1a).* The third policy variant exists:
`TendermintActivationPolicy::WalletConnect`. It holds no local key either
(`has_local_key` is false, so the same order-time refusal covers the coin and its
tokens, `get_htlc_key_pair` answers `None`, and every node-key signing path
refuses with `PrivKeyNotAllowed::WalletConnectCoin`). The wallet signs only the
transactions of `withdraw` and the staking requests; the swap paths are not
routed through it (CRD ch.18 R18.11.51).

**Not covered by the existing early-refusal duties.** Ch. 22 RP11.1 binds the
swap-protocol-v2 HTLC paths and the watcher-message paths; ch. 47 R47.5.13a
binds the EVM-family HTLC paths plus those same two, and explicitly declines to
be a blanket ban on every key-less policy. Neither reaches the Tendermint
**legacy (v1)** HTLC paths described above.

**Remedy: an unconditional gate, not a switch.** Refuse the operation at the
earliest lifecycle point (order placement / swap start, consistent with
R47.5.13a) when the coin's activation policy has no local key. There is nothing
here an operator should be able to turn on, so this is deliberately *not* a
compatibility switch and takes no default-side weighing under
[`../COMPAT_SWITCHES.md`](../COMPAT_SWITCHES.md).

*Implemented (PR #319).* The wallet-only predicate of the Tendermint coin and
token (`tendermint_wallet_only`, `mm2src/coins/tendermint/tendermint_types.rs`)
now also answers `true` when the activation policy holds no local private key,
so order placement refuses the coin; a token uses its platform coin's policy.
The test builds the one key-less policy that exists today
(`PrivKeyPolicy::Trezor`) and checks a coin and a token of it. The refusal is
the order-time one only; a swap that has already started never asks.
The construction site now builds two policies, `PrivKeyPolicy::KeyPair` (iguana login) and
`PrivKeyPolicy::HDWallet` (HD login); both hold a local key, so the hazard stays latent.

**The gate must cover tokens as well as the platform coin.**
`TendermintToken::get_htlc_key_pair` delegates straight to the platform coin
(`mm2src/coins/tendermint/tendermint_token.rs:401`), so every IBC/CW20-style
token on a key-less platform coin inherits the hazard unchanged. A fix or a
regression test written only against the platform coin would miss them.

## Future package: show an HTLC auto-refund in the coin history

*Not in 0.5.0 (decision 2026-11-15).* An HTLC that expires and refunds itself on
the chain would appear in the coin's transaction history. It needs the history
fetch of item 4 first, and a check with the wallet applications before a new
transaction type is added to the history output.
