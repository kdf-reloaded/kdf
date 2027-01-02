# Plan: finish Solana support

**Status:** in progress (wallet support done through S10; SOL and SPL swaps in 0.7.0, off on mainnet until a coins entry names a deployed program; Token-2022 parked) — **Last reviewed:** 2027-01-02

> **Context:** created 2026-10-11 on
> `fix/activation-api-parity` when the coin-activation wire-parity work found
> that Reloaded's Solana activation differs from the reference implementation in
> every wire aspect. To be executed in a dedicated session.

> **Beta availability (2026-10-26).** By maintainer decision Solana (SOL, SPL)
> is switched off in 0.3.0-beta.1 and on `dev` as of 2026-11-08: while `SOLANA_ACTIVATION_AVAILABLE`
> (`coins/lp_coins_ops.rs`) is `false`, `enable_solana_with_tokens`,
> `enable_spl` and the legacy `enable` / `electrum` answer "Solana support is
> not available in this build" (CRD ch. 40 availability note). The release
> Solana returns in is not set; turning it back on (work package 7) is
> part of this plan. The decision below stands for that return.

> **Switched on as wallet-only (2026-11-22).** `SOLANA_ACTIVATION_AVAILABLE`
> and the "Solana support is not available in this build" refusal are removed
> (S9, PR #475): `enable_solana_with_tokens`, `enable_spl` and both
> `experimental::` methods activate SOL and SPL tokens on native and browser
> builds, and the legacy `enable` / `electrum` answer the mmrpc 2.0 rejection
> of CRD ch. 55 R55.4.7. Solana stays wallet-only: every order and swap entry
> point refuses a Solana coin or SPL token (the untradable-coin check, CRD
> ch. 60 R60.6.5), and there is no transaction history until S10 (CRD ch. 40
> D40.4 and its status note of this date). The box above describes the tree
> until this date.

## 0.7.0: swaps prepared without a mainnet program (added 2026-12-26)

**Maintainer decision (recorded 2026-12-26):** SOL and SPL swaps are in
0.7.0. Everything they need is built and tested, but swaps on mainnet stay
off until a deployed swap program exists. Reloaded deploys none itself. This
replaces the mainnet part of S11-D0 (a deployment from the maintainer's
wallet); the devnet deployment of S11-D0 stays and is used. Mainnet swaps
are off because no mainnet program is deployed, so no coins entry names one,
and a Solana entry without a program stays wallet-only (R40.6D.2).

**What can be built and tested without a mainnet program.** The devnet
deployment `Hebok2uz2WrP6aaMAiiQYX1VzusCUC8TuCXXphJpksxd` is immutable and
built from the reviewed source (CRD ch. 40 R40.6D.1 and its status note of
2026-11-22), so it runs the same bytes a mainnet deployment of that source
would run, apart from the declared address.

| Part | Built and tested without mainnet | How it is tested |
| --- | --- | --- |
| SOL legs (S11b, on `dev`, unreachable) | yes | unit tests over a scripted node (T40.6D.2 to T40.6D.14); devnet swaps once S11d opens them |
| SPL legs (S11c), classic Token program only | yes | the same, plus lab mints of the classic Token program on devnet, with and without a freeze authority; a Token-2022 mint stays refused |
| Program check at activation (R40.6D.2) | yes | unit tests; on devnet the program passes; an entry without a program stays wallet-only with its reason |
| Rent-exempt guard (S6c) | yes | unit tests; devnet withdraws and payments at and around the minimum |
| Token-2022 in the wallet (S6b) | parked (2027-01-02) | see section "S6b: Token-2022, parked" |
| Evidence rule (R40.6D.16, chapter 51 R100) | yes | unit tests over a scripted pool; devnet with two nodes and with one named node |
| Switch-on, admission, floors, preimages (S11d) | yes | unit tests; devnet swaps between two Reloaded nodes in both roles, a claim, a refund and a restart mid-swap |
| Swap tests on a local validator (S11f) | yes | the reviewed build loaded into a local test validator at the devnet address; by hand and in the lab |
| Mainnet tradability and the mainnet check with RIN | no | waits for a mainnet deployment that passes the check of S11e |

**Steps for 0.7.0, one pull request each, each branched from `dev`:**

1. This plan update.
2. S6c: the rent-exempt guard for SOL withdraws; a swap payment that would
   leave the sender's account below the rent-exempt minimum meets the same
   rule.
3. S6b: full Token-2022 support in the wallet (balance, source account and
   transfer under the token's own program, rent for the real account size, a
   stated rule for mints with a transfer fee). Parked on 2027-01-02 (section
   "S6b: Token-2022, parked"); Token-2022 activation stays refused in 0.7.0.
4. S11c: the SPL legs (R40.6D.6, R40.6D.9 and R40.6D.13 for tokens: the
   vault, the receiver's token account, the freeze checks and the SPL dex
   fee), for tokens of the classic Token program; a Token-2022 mint stays
   refused in a swap leg (R40.6D.6) while S6b is parked.
5. S11d: the switch-on per coins entry that names a program, the SHA-256
   pair rule, the whole-unit volume check, admission and the adoption of
   chapter 51 R100 for the Solana family (its entry in the adoption table of
   `coins/swap_evidence.rs` moves from swaps-off to adopted, with the
   CHANGELOG's list of covered families), preimages and floors; the
   operator's how-to with the check of S11e; devnet swaps before it is marked
   ready. Premise: the public coins file has four Solana entries and none of
   them names a program; its two devnet entries carry `wallet_only: false`,
   the mainnet ones `wallet_only: true` (F40.6E.3, F40.6E.4). Under R40.6D.2
   all four stay wallet-only in Reloaded, so devnet swaps use a local coins
   entry that names the devnet program.
6. S11f: swap tests against a local test validator, run by hand and in the
   lab.

**The program's public repository (checked 2026-12-26):** unchanged since the
reviewed state of chapter 02 §2.15A: the same branch tips, the reviewed
branch still at that state, no tag, no release and no license file. Its
deployment document names only the devnet program and calls the mainnet
deployment "still to come"; that program address has no account on mainnet.

**Waits for a mainnet program:** a mainnet coins entry that is tradable, the
mainnet check with RIN, the operator's how-to with a mainnet address, and the
proposal to the coins repository.

**Maintainer decisions (2026-12-26):**

- **No gate in the code.** The model stays as it is, the same as for EVM and
  TRON coins: the coins entry names the program, and the activation checks
  that it exists, is executable and has no upgrade authority (R40.6D.2).
  There is no list of programs in the code and no check of the cluster. A
  mainnet entry without `swap_program_id` stays wallet-only.
- **What counts as a deployed program** is checked at design time, before an
  address goes into a coins file (S11e): a deployment by anyone, without an
  upgrade authority, whose program data equals a build of a reviewed source
  state with only its declared address changed, built twice with equal
  results (the rule of R40.6D.1, applied to a deployment Reloaded did not
  make). The code trusts the program the coins file names, apart from the
  check of R40.6D.2.
- **Local-validator tests (S11f)** run by hand and in the lab only, not in CI.
- **S6c** comes in 0.7.0, before S11d.
- **Token-2022 (S6b)** comes in 0.7.0. Changed on 2027-01-02: S6b is parked
  and Token-2022 activation stays refused in 0.7.0 (section "S6b: Token-2022,
  parked").

**Reference questions** (one Spec Reader round on ch. 40, gated before use;
answered in CRD ch. 40 §40.6E, F40.6E.2 to F40.6E.8, which passed the KDF
Dirty Gate on 2026-12-26, PR #731; F40.6E.9 states what they mean for 0.7.0):

1. At the newest reference line, does the reference swap SOL or SPL tokens
   on chain? If it does: which program, which program address per cluster,
   which coins-file member names it, and what the swap messages carry for
   these coins (the contract field and the payment form).
2. Does the reference's coins configuration or code name a Solana swap
   program address for mainnet or devnet, and at which state of which source?
3. Has the Solana activation drifted since the last round (new members in
   `protocol_data` of `SOLANA` or `SOLANATOKEN`, new errors, new answer
   members)?
4. Does the reference now define the minimum trading volume, the trade-fee
   answers or the fee preimages for SOL and SPL tokens (CRD ch. 60 row P1,
   finding F6)?
5. Does the reference now support Token-2022 tokens (balance, source account
   and transfer under the token's own program, transfer-fee mints)?
6. Does the reference record a mainnet deployment of the public program of
   F40.6B.5, or a newer state of that program than the one in chapter 02
   §2.15A?

## Decision this plan follows

Recorded in CRD ch. 40 (maintainer decision of 2026-10-11):

- Reloaded's own activation surface, `enable_solana_with_tokens` and
  `enable_spl`, is the **primary** contract and stays routed. The reference
  implementation (GLEEC KDF `v3.0.0-beta`) marks its Solana activation as
  experimental and its key-policy handling as not production-ready; Reloaded's
  surface is further along and is not thrown out.
- Backward compatibility still matters. The reference's surface -- the
  `experimental::enable_solana_with_assets` and
  `experimental::enable_solana_token` methods and the `SOLANA` /
  `SOLANATOKEN` coin-configuration forms -- is to be added **alongside** the
  primary surface as a compatibility surface (ch. 40 §40.1-§40.3, D40.3). The
  decision is taken; its implementation has not started (no PR, no code; see
  gaps 1 to 3 below).

## Current gaps

From ch. 40 §40.6, `docs/reloaded-rewrite/UPSTREAM-PARITY-GAPS.md` and a check of
the code on 2026-11-15:

1. The `experimental::` methods are not routed.
2. Solana is routed on native targets only; the compatibility surface is bound
   for all targets, including WASM. The Solana crates themselves are not known
   to block a WASM build; the node client is, because it uses the native-only
   HTTP transport.
3. Coin configuration: Reloaded parses `{"type": "SOLANA"}` without
   `protocol_data` and `SPLTOKEN` with `token_contract_address`. The reference
   uses `SOLANA` with `protocol_data: {}` and `SOLANATOKEN` with
   `mint_address` and `program_id`. A coins file written for the reference
   cannot be read by Reloaded today.
4. The primary surface's own request, result and error shapes are not bound in
   the CRD; ch. 40 binds only the compatibility surface.
5. Errors: block-height and balance failures map to `Internal`; no mint-owner
   check; no `PlatformCoinMismatch` or `CustomTokenError`; token-creation
   failures map to `Internal`. Nodes are reached through a failover pool (in
   order, a failed node set aside for a while), but no `getHealth` request
   selects them as R40.1.5 binds.
6. Token-2022: Reloaded's token configuration carries the `program_id` (PR
   #361), but nothing uses it yet: the token's account, balance, transfer and
   receiver-account creation all use the SPL Token program. All four must use the token's `program_id` (the ch. 40
   code-quality finding names the balance; the reference has that defect,
   Reloaded must not copy it).
7. HD-wallet, hardware-wallet and WalletConnect policies (D40.2). Today the
   activation takes the legacy passphrase key in every login. Under a global-HD
   login it therefore activates where ch. 40 R40.1.4 binds a refusal, and
   ch. 05 R46 item 3 names Solana among the users of that key. The two chapters
   are reconciled with the key-policy package.
8. Transaction history (D40.1).
9. Market, swap, raw-transaction and fee-preimage operations that are still
   unimplemented in the Solana/SPL modules (`UPSTREAM-PARITY-GAPS.md`,
   "Solana / SPL swap and history surface"). Trading is refused before any of
   them is reached (ch. 60 R60.6.5), but several others are reached by ordinary
   RPCs (history, address conversion, raw transaction, confirmation settings)
   and end the request abnormally.
10. Withdraw: an SPL `withdraw` with `max: true` transfers the requested amount,
    not the balance it reports; the rent deposit of a receiver's token account
    that the withdraw creates is not counted in the balance check or in
    `fee_details`.

## Work packages, in order

Each package is one pull request that carries its code and every document it
affects. Packages S0 to S9 change no swap behavior. The compatibility surface
already has cleared text in ch. 40 §40.1-§40.3; the other packages are
Reloaded's own design on the public Solana JSON-RPC and SPL program
specifications unless a reference question below changes them.

| # | Package | State |
| --- | --- | --- |
| S0 | Correct this plan, ch. 40 §40.6 and `docs/DISABLED_TESTS.md` group 6 against the code of 2026-11-15 | done, PR #361 |
| S2 | Accept both coin-configuration forms: the reference's `SOLANA` with `protocol_data: {}` and `SOLANATOKEN` with `platform`, `decimals`, `mint_address` and `program_id`, besides Reloaded's own forms; each token keeps its `program_id` (the `SPLTOKEN` form means the SPL Token program); a test per form | done, PR #361 (WASM in PR #430) |
| S1 | Bind the primary surface (`enable_solana_with_tokens`, `enable_spl`) in ch. 40: request fields, results and a per-method error table, as the wire-parity plan (`docs/plans/rpc-api-reference-wire-parity.md`, R43.8.4) requires; failures map as on the compatibility surface (§40.2-§40.3), as typed errors; the platform's decimals fixed at 9 (R40.6B.2) | done, PR #371 (ch. 40 §40.3A) |
| S3 | Every operation an ordinary RPC reaches on a Solana coin answers a typed "not supported for this coin" error instead of ending the request; operations only a swap reaches stay behind the trading refusal. The minimum transaction amount becomes one lamport for SOL and one smallest unit of its own decimals for each SPL token (section "Trading floors"); `show_priv_key` answers the 64-byte keypair in base58 (maintainer decision of 2026-11-15) | done: part a PR #401, part b (`disable_coin`) PR #413 |
| S4 | Keys under each login: under a global-HD login an ed25519 key derived from the wallet seed at the coin's `derivation_path` and `path_to_address`; a typed refusal for hardware-wallet and WalletConnect requests; the single-key rule of R40.1.4 unchanged; the legacy passphrase key never used for Solana; ch. 05 R46 and ch. 40 R40.1.4 reconciled by status notes; layouts `bip44_change` (default, `m/44'/501'/N'/0'`) and `bip44` (`m/44'/501'/N'`) chosen per request, nothing stored | done, PR #392 (ch. 40 §40.1A) |
| S5 | Move the Solana crates to the 3.x line, which no longer pins `ed25519-dalek` 1 (see `solana-sdk-upgrade.md`), with address and signature regression vectors; before S6 and S8 | done, PR #465 (3.x crates, `spl-token` 9; regression vectors; RUSTSEC-2022-0093 cleared, RUSTSEC-2024-0344 stays through the peer-to-peer library) |
| S6 | Withdraw fixes for classic SPL tokens: the account and balance derived with the token's `program_id` (a wallet without an account reads zero), the whole amount for SPL `max`, rent counted and shown, the four-member `fee_details`, owner addresses only as recipients, the mint-owner check of R40.2.2; a token whose `program_id` is the Token-2022 program is refused at activation with a structured error (maintainer decision of 2026-11-15, ch. 40 D40.6B.4 (a)) | done, PR #425 |
| S6b | Full Token-2022 support: balance, source account and transfer under the token's own program, rent for the real account size, a stated rule for mints with a transfer fee (ch. 40 D40.6B.4 (b)) | parked (maintainer decision of 2027-01-02); the design is in section "S6b: Token-2022, parked"; until then ch. 40 D40.6B.4 (a) stays: every activation route refuses a Token-2022 token |
| S6c | A rent-exempt guard for SOL withdraws: a withdraw that would leave the sender's account between zero and Solana's rent-exempt minimum, or that sends less than that minimum to an address without an account, answers a structured error instead of a transaction the node refuses at broadcast (code-quality finding in ch. 40 R40.6B.10; kept out of S6 on 2026-11-18); the SPL withdraw's SOL remainder and the sending side's swap admission are covered too (maintainer decision of 2027-01-01) | done, PR #815 (0.7.0, step 2) |
| S7 | Compatibility methods `experimental::enable_solana_with_assets` and `experimental::enable_solana_token` over the same activation code, with the §40.2-§40.3 shapes, `getHealth` node selection and the §40.7 tests | done, PR #426 (WASM in PR #430) |
| S8 | WASM routing for both surfaces; a build probe early in the cycle decides how it is built (for example a node client on the target-neutral HTTP layer) | done, PR #430 (on the 2.x crates; WASM re-checked on the 3.x crates in PR #465) |
| S9 | Switch Solana back on (CRD ch. 40 D40.4): set `SOLANA_ACTIVATION_AVAILABLE` to `true`, re-enable `docs/DISABLED_TESTS.md` group 6, retire the refusal tests and the beta notes in ch. 40, ch. 55, `RELOADED_VS_GLEEC.md`, `docs/GLEEC_COMPATIBILITY.md` and the README; devnet lab rows before it is marked ready | done, PR #475 (the constant and its refusal removed, so no route reads a switch; the four activation methods activate on native and browser builds; legacy `enable` / `electrum` answer the R55.4.7 rejection; group 6 re-enabled; refusal tests replaced by tests that the four methods reach the activation; Solana wallet-only, no orders, swaps or history) |
| S10 | Transaction history for SOL and SPL, Reloaded's own design on the public JSON-RPC | done, PR #494 (design in CRD ch. 40 §40.6C; maintainer decisions of 2026-11-22: the whole history of each address, paced; a failed transaction whose fee was charged is a fee-only row; the coin's node pool, no new setting; every token account the wallet owns for the mint) |
| S11-D0 | Deployment of the public swap program for Reloaded (CRD ch. 40 R40.6D.1), operated by the maintainer: record the license: the evidence is the crate manifest's `license` field, read on 2026-11-22, which declares MIT at the state `satomic-swap fix/htlc-correctness (as of 2026-10-28)` of CRD ch. 02 §2.15A, while the repository has no license file; the Anchor and SPL crates (Apache-2.0) are compiled into the program, not into KDF; if the repository's owner states other terms, this step stops and the maintainer decides; a clean review of the program source at that state (a findings note, not an audit); a build of that reviewed state with only its declared program address changed to Reloaded's own, built twice with equal results, and its hash on chain verified after deployment (CRD ch. 40 R40.6D.1); the third-party devnet program is not matched: a build of the reviewed state did not equal it, and the commit the repository's record names for it is not in its public history; a deployment script in this lane; deployments without an upgrade authority: on devnet with a lab key and faucet SOL (the devnet lab runs on this deployment, so it tests the same bytes as mainnet; the public devnet program stays upgradeable by a third-party key), then on mainnet from the maintainer's own wallet; each program address recorded in a dated status note of ch. 40 §40.6D and in the operator's how-to for a local coins entry (a proposal to the coins repository follows after the release). Rent measured on 2026-11-22 for Reloaded's build (270,408 bytes): 1.37455148 SOL for the program data and 0.00083312 SOL for the program account, locked for good because the program cannot be closed, plus transaction fees; the deployment buffer needs about the same amount again for the duration of the deployment | devnet done (`Hebok2uz2WrP6aaMAiiQYX1VzusCUC8TuCXXphJpksxd`, built from the reviewed state with only its declared address changed, two equal builds, hash on chain `7d253acf…` equal, no upgrade authority); mainnet: Reloaded deploys none (maintainer decision recorded 2026-12-26); mainnet swaps wait for a deployment that passes the check of S11e |
| S11a | CRD ch. 40 §40.6D: Solana and SPL in the legacy swap protocol, Reloaded's own design on the public program's recorded interface (maintainer decisions of 2026-11-22) | done, PR #501 |
| S11b | SOL legs: the program check at activation (R40.6D.2), contract field, keys, amounts in whole units, payment, validation, claim and refund, refund gate, spend search and secret, dex fee with its memo, trade-fee answers and admission, the evidence rule (R40.6D.3 to R40.6D.16) | done, PR #503 (landed with the swap operations unreachable) |
| S11c | SPL legs: the same for tokens, with the vault, the receiver's token account and the SPL dex fee; tokens of the classic Token program only while S6b is parked | done, PR #831 (0.7.0, step 4; unreachable until S11d; the refund recreates a closed sender token account, maintainer decision of 2027-01-02) |
| S11d | Switch-on per coins entry that names a program (R40.6D.2), the SHA-256 pair rule (R40.6D.4), the whole-unit volume check at order placement and both swap starts (R40.6D.6), admission (R40.6D.14) including chapter 51 R100's refusal of a swap when the coin's pool has fewer than two nodes and no evidence node is named, preimages and floors; devnet swaps between two Reloaded nodes (both roles, claim and refund, a restart mid-swap) before it is marked ready; a mainnet check with RIN once S11-D0 has deployed the program; the dex-fee address the swap layer hands to an SPL leg is the network's key that the activation stores for the fee answers (S11c), with a test | 0.7.0, step 5; the mainnet check with RIN waits for a mainnet program |
| S11e | The check before a program address goes into a coins file: the rule of R40.6D.1 applied to a deployment by anyone, at design time; no code (maintainer decision of 2026-12-26, section "0.7.0") | 0.7.0, in the how-to of S11d |
| S11f | Swap tests against a local test validator that loads the reviewed build at the devnet address, by hand and in the lab | 0.7.0, step 6 |

## S6b: Token-2022, parked (2027-01-02)

**Maintainer decision (2027-01-02):** Token-2022 support is on hold, and a
Token-2022 token stays refused at activation in 0.7.0 (ch. 40 D40.6B.4 (a)
and its status note of 2026-11-18). Checked on 2027-01-02: each of the four
activation methods refuses it before any node is contacted, with the text
"<token>: Token-2022 tokens are not supported yet"
(`enable_solana_with_tokens` and `experimental::enable_solana_with_assets`:
`PlatformCoinCreationError`, HTTP 500; `enable_spl` and
`experimental::enable_solana_token`: `Internal`, HTTP 500), and legacy
`enable` / `electrum` refuse every Solana coin earlier.

**Why it is parked.** The published Token-2022 interface crate that fits the
`solana-*` 3.x crates (`spl-token-2022-interface` 2.1.0) builds on native and
browser targets and passes the advisory and ban checks, but adds 25 packages,
20 of them under Apache-2.0 only, which `deny.toml` does not admit
(`LEGAL/LICENSING-POLICY.md` §4). The reference has no Token-2022 support
(ch. 40 F40.6E.7), so there is no parity reason to grow the exception list.

**The way forward** when it is resumed: parse the public Token-2022 account
layout and fee rule in this project's own code, with no new crate, and test
it against values produced outside the repository and against public devnet
mints.

**The design, as decided on 2027-01-02** (binding when S6b resumes):

- *Transfer-fee mints:* a fee-aware withdraw. The recipient receives exactly
  the amount asked for, `X`; the wallet sends the smallest gross `G` with
  `G - fee(G) = X`, the fee being that of the mint's setting for the current
  epoch (basis points rounded up, capped at the maximum fee), with the
  fee-aware checked transfer, so a fee that changes before the transaction
  lands makes the program refuse it. `G` above the token balance answers
  `NotSufficientBalance` with `required` `G`; with no such `G` under a
  capped fee, `required` is `X` plus the maximum fee. `max` sends the whole
  balance, and the recipient gets the balance less the fee. The answer:
  `total_amount` what the recipient gets, `spent_by_me` `G`; `fee_details`
  gains `token_fee_amount` (the token fee, in token units), present only for
  such mints.
- *Which mints can be withdrawn:* an allow-list of mint extensions (close
  authority, metadata and its pointer, group and member with their pointers,
  permanent delegate, default account state, confidential-transfer mint,
  pausable when not paused, transfer hook with no hook program, transfer
  fee); every other extension, one added later included, refuses the
  withdraw. A paused mint, a frozen source or recipient account and a new
  account that would start frozen refuse it as well, for classic tokens too.
- *Interest-bearing and scaled-UI-amount mints* are refused at activation:
  a node reports their balance without the interest or the multiplier that
  wallets and explorers apply.
- *A recipient account that requires a memo* gets one: a memo instruction
  with the fixed text `withdraw`, directly before the transfer.
- *History:* Token-2022 transfers appear like classic ones.
- *Rent* for a created account is quoted for its real size (the account
  extensions the mint requires, plus the immutable-owner extension).
- Swaps keep refusing Token-2022 mints until this is built and S11c or a later
  step admits them.

## Open points

- **Maintainer decision (2027-01-02):** Token-2022 (S6b) is parked and stays
  refused at activation in 0.7.0 (section "S6b: Token-2022, parked").
- **Maintainer decision (recorded 2026-12-26):** SOL and SPL swaps are in
  0.7.0; the decision and its details are in section "0.7.0". It replaces the
  postponement below and the mainnet deployment from the maintainer's wallet.
- **Maintainer decision (2026-11-22), later the same day:** Solana swaps are
  postponed until after 0.5.0. S11b lands with the swap operations unreachable;
  S11c and S11d resume after 0.5.0; the mainnet deployment is decided then. The
  deployment gate is a reproducible build of the reviewed source with its hash
  verified on chain; the third-party devnet program is not matched (a build of
  the reviewed state did not equal it, and the commit named for it is not in
  the repository's public history). A release does not change the coins repository; an operator names
  the program in a local coins entry.
- **Maintainer decisions (2026-11-22), swaps (S11):** the swap client targets
  the public program of CRD ch. 40 F40.6B.5, and Reloaded deploys that
  program itself on devnet and mainnet, immutable, after a license check, a
  clean source review and a reproducible build matched to the devnet program;
  the program address comes from the coins entry (S11-D0). The dex fee goes to
  the Solana address of the network's ed25519 dex-fee key; an SPL fee creates
  the fee owner's token account for a mint that has none, once; the minimum
  trading volume stays 0.00777 for SOL and SPL; devnet swaps run before the
  switch-on is marked ready, and a mainnet check with RIN follows the mainnet
  deployment.
- **Maintainer decisions (2026-11-15):** S1 to S8 all land before the
  switch-on, WASM included; the minimum transaction amount is set in S3
  (section "Trading floors"); the crate upgrade (S5) happens in this cycle,
  before S6 and S8.
- **Maintainer decision (2026-11-15), keys:** under a global-HD login Solana
  activates with an ed25519 key derived from the wallet seed at the coin's
  path; hardware-wallet and WalletConnect requests get a typed refusal; the
  passphrase-hash key is never used for Solana under HD; an activation that
  asks for `IguanaPrivKey` gets the wallet's single internal key (decision of
  2026-11-17) (S4, before the
  switch-on). The path layout matches the reference if the reference derives
  HD Solana keys; otherwise it follows the layout common Solana wallets use,
  under a named public standard, with vectors from a public test mnemonic.
- **Order (maintainer decision of 2026-11-18, replaces the earlier order that put
  S5 before S6 and S8):** S5 waits for the Zcash library upgrade that lifts the
  `digest` pin. S6 and S7 are built on the current 2.x crates, S8 after S5 when
  that lands in time and otherwise on 2.x with a WASM re-check after S5, then S5
  (which also ports S6's token-account and transfer calls), and S9 last.
- **Maintainer decisions (2026-11-15), later the same day:** the HD path offers
  both layouts, `m/44'/501'/N'/0'` by default and `m/44'/501'/N'` through a
  request parameter whose design is under review (S4); a Token-2022 token is
  refused at activation until full support lands after the switch-on (S6,
  S6b); `show_priv_key` answers the 64-byte keypair in base58 (S3).
- **Chosen for planning (2026-11-15):** the primary surface's failures map as on
  the compatibility surface (S1); a one-window build probe decides how WASM is
  built (S8); Solana returns wallet-only, and swaps follow only after the
  reference question on the on-chain payment is answered and the swap
  architecture is decided (S11); history after the switch-on in this cycle
  (S10).
- **Reference questions** (one Spec Reader round on ch. 40, gated before use):
  activation drift at the newest reference line; key handling under HD,
  hardware-wallet and WalletConnect logins; whether and how Solana swaps are
  done on chain; history; the `withdraw` answer; the answer of the other RPCs on
  Solana coins; the reading of coins-file variants.
- **Lab:** rows on the public devnet (faucet funds only): activation on both
  surfaces and both configuration forms, SOL and SPL withdraws, a Token-2022
  mint refused at activation (S6; its withdraw rows follow with S6b), message
  signing and the key-policy refusal, `disable_coin` on a token, on a platform
  without tokens and on a platform with tokens, each followed by activating
  the coin again (S3), both `experimental::` methods (S7), the node pool (S7):
  an unhealthy node skipped, the random spread (two nodes each see requests
  from separate activations), `listed` keeping the order, and a set-aside node
  recovering, and address parity with GLEEC KDF as a black box. An optional mainnet check at the
  switch-on needs a small SOL amount.

## Out of scope here

Retiring the primary surface. It stays, per the decision above.

## Trading floors (added 2026-10-25)

The reference implements no minimum trading volume for Solana or SPL: its
request ends abnormally (CRD ch. 60 row P1, finding F6). Its minimum
transaction amount is one lamport for SOL and for every SPL token, whatever the
token's decimals. Reloaded reports 0.00777 and 0 today and does not crash, so
there is no parity target. Choose Solana's floors when this plan designs Solana
trading, and record the choice in ch. 40 §40.6A. Decided by the maintainer on
2026-10-25 under plan `trading-floors-parity`.

Decided by the maintainer on 2026-11-15: the minimum transaction amount is set
now, in package S3: one lamport (0.000000001) for SOL, and one smallest unit of
the token's own decimals for each SPL token (10^-decimals; one lamport would be
below one unit of most tokens). The minimum trading volume stays at 0.00777
until Solana trading is designed (S11); while trading is refused it cannot be
observed.
