# Plan: Tron V1 atomic-swap participation

**Status:** in progress (the V1 swap series is built anew and switched on in PR #679, merged 2026-12-21, Reloaded-to-Reloaded only; the old branch stays parked) — **Last reviewed:** 2026-12-26

> **Context:** written 2026-10-18, when a review of three stale June-2026
> branches found a fully wired Tron V1 swap implementation and a 568-line
> rewrite of CRD ch.21 living only on `origin/feat/tron-swap-support`. The
> maintainer decided to park the branch: it is neither to be merged nor
> deleted. This plan, not a dangling ref, is what keeps the work findable. Read
> the blocker below before anything else -- it is a precondition on the whole
> branch, not a step that can run in parallel with the rest.

> **Beta availability (2026-10-26).** By maintainer decision TRON (TRX, TRC20)
> activation is switched off on `dev` for the coming beta: while
> `TRON_ACTIVATION_AVAILABLE` (`coins/lp_coins_ops.rs`) is `false`, every TRON
> activation route answers "TRON support is not available in this build" (CRD
> ch.21 availability note, ch.55 D55.5). Statements below about a Tron coin
> being activated describe `dev` with the constant set to `true`. TRON is
> planned to return in the next beta; turning activation back on (ch.21 D6)
> comes before, and is part of, any revival of this branch.

> **Status (2026-11-20).** TRON activation is switched on again, as a
> wallet-only coin family: `TRON_ACTIVATION_AVAILABLE` is `true`, and swaps stay
> off behind `TRON_SWAPS_AVAILABLE` (`false`) (CRD ch.21 D6 and its status
> note; plan `tron-support`). The box above describes the tree until that date.

> **Note (2026-11-22).** The TRON arm of the legacy pair selection is built:
> a TRX or TRC20 coin on either side selects the 32-byte SHA-256 secret hash
> (CRD ch.51, the status note after R72; ch.21, the note after R21.B6). The
> binding of the arm that the section "Discard the shared-driver change" and
> item 3 of "Revival sequence" below describe as open is therefore done, in
> the code and in the CRD.

> **Note (2026-12-19).** By the maintainer's decision of 2026-12-19 TRON swaps
> use the existing public deployments of the V1 contract, mainnet
> `TGXVt3xLM4771cZii7uGMyWkhogSiykTUw` and Nile
> `TTTzsLDg81qoUkiEbeHsKbXZ4rWi1uFpo3`; no deployment of Reloaded's own is made.
> Both deployments carry the code of the reviewed build (CRD ch.21, the status
> notes of that date after the table of F21.B5 and at D21.B2). The switch-on is
> planned for 0.6.0, Reloaded-to-Reloaded only.

> **Note (2026-12-20).** TRON V1 swaps are switched on: `TRON_SWAPS_AVAILABLE`
> is `true`. A TRX or TRC20 coin whose coins entry does not say `wallet_only`
> can trade, and its activation needs `swap_contract_address` (CRD ch.21, the
> status notes of 2026-12-20 at R21.B2 and R21.B3). TRON has V1 swaps only: a
> saved V2 swap that names a TRON coin is not resumed at startup. The
> counterparty set is Reloaded only (R21.B1). The sections below describe the
> parked branch and are kept as its record.

## Relation to the TRON work (2026-11-08)

TRON swaps are being built for 0.4.0 as a series of new PRs, from CRD ch.21 §21.11B and the maintainer decisions of
2026-11-08 on its open points D21.B1–D21.B9. This branch is not merged, rebased or revived, and its name is not
reused. The blocker below is settled: the KDF Dirty Gate failed the chapter rewrite, and §21.11B replaces it.

- **Chapter.** The gate failed this branch's ch.21 rewrite and its ch.30 index row; neither is reused. §21.11B
  (Spec Reader, 2026-11-08, gate PASS) records the reference state instead: no released reference build swaps TRON,
  so TRON swaps are a Reloaded extension between Reloaded nodes only (R21.B1), against the public MIT Tron-VM V1
  contract.
- **Code.** The gate passed the code and test hunks, with a few identifiers to rename before reuse. Its design is not
  taken over. Its test cases serve as fixtures for the new PRs: the hash and swap-id cases, the call encodings, the
  payment and fee validation cases, the allowance cases and the event cases, each re-checked against the public
  contract.
- **Where the new work differs from this branch:**
  - *Secret-hash choice.* The branch chooses per coin and widens the stored secret-hash field from 20 bytes to a
    variable length, which changes the saved-swap format. The new work adds a TRON arm to the pair-based choice of
    ch.51 R71/R72 (R21.B6); the saved-swap format does not change.
  - *Activation.* The branch reads the swap contract on the legacy route and adds a TRON-specific
    `event_indexer_url`. The new work adds the mmrpc 2.0 route for TRON and keeps the legacy route (D21.B1, decided),
    and binds the contract with the EVM rule (`swap_contract_address`, R21.B2).
  - *Contract.* The new work adopts the public MIT contract with Reloaded-operated deployments; the existing Nile
    instance serves lab rows only (D21.B2, decided).
  - *Contract encoding.* The branch uses `ethabi`, which is no longer a dependency. The new work uses dev's
    alloy-backed ABI layer, which gains log decoding.
  - *Spend and refund detection.* The branch reads the payment state from an event indexer. The new work reads it
    from the contract's `payments(id)` through the ordinary node API, takes only the revealed secret from the claim
    event, and falls back to reading blocks. It never refunds while the contract says the payment was spent (D21.B8,
    decided).
  - *Token approval.* The branch always resets the allowance to zero first. The new work approves the exact amount
    and resets to zero only when the current allowance is non-zero and too small (D21.B6, decided).
  - *Fees.* The branch uses fixed default energies. The new work caps each call at the dry-run energy times a fixed
    margin (D21.B5, decided).
  - *Node access.* The branch adds an event query to the old request loop. The new work first rewrites the TRON node
    client: 10 s per attempt, failover on an HTTP error status or a malformed answer, no lock held across requests,
    and optional per-node request headers for API keys.
  - *Hash width on the EVM path.* dev's EVM V1 path now embeds a 20-byte value derived from a 32-byte hash, which the
    branch predates. The TRON payment must not go through it and carries the 32-byte hash unchanged (R21.B6).
  - *Wallet path.* The branch leaves the TRON balance read and the wallet broadcast unwired: its balance read still
    returns an error, only the wording changed. With TRON switched on, dev's legacy activation fails at that same
    balance read (lab, 2026-11-08). The new work wires the balance and the broadcast first.
- **Topic coverage** ([coverage note](../reloaded-rewrite/notes/coverage-upstream-prs-2026-11-08.md) §A). The
  reference side of this topic is planning documents only: no pull request and no client code. Against ch.21 §21.11B:

  | Topic | Coverage note | Status |
  |---|---|---|
  | Contract, hash lock, ABI, swap id, non-boolean tokens | A.1, A.10, A.17 | Covered: §21.11B.2; D21.B2, D21.B4 decided |
  | Deployments | A.2 | Fact recorded (F21.B5); Reloaded-operated deployments (D21.B2) |
  | Address form, contract binding, orderbook address | A.3–A.5 | Covered: R21.B2, R21.B4, D21.B7 |
  | Fee cap and energy estimate | A.7 | D21.B5, decided |
  | Spend and refund discovery, finality | A.8, A.14 | D21.B8, decided; R21.B5 |
  | DEX fee | A.9 | D21.B9, decided: the EVM shape |
  | Trade-fee estimation | A.11 | Legacy preimage: D21.B5; V2 swaps deferred (§21.11 D2) |
  | Secret-hash choice | A.12 | Covered: R21.B6 with ch.51 R71/R72 |
  | Watcher-reward variants | A.13 | Pending (§21.11 D4) |
  | TRON swap test rows | A.15 | Open: part of the swap-operations PR |
  | Coins-file entries with the swap contract | A.16 | Open: coins repository |
  | EVM V1 ERC20 payment amount check | A.18 | Reloaded already compares the amount unconditionally, pinned by a regression test in PR #313 |

- **Order of the new PRs:** wallet path (balance and broadcast, node client, activation route), secret-hash arm,
  contract interop, swap operations, switch-on. Lab rows on Nile accompany each step.

The section "Revive as a rewrite from the gated chapter" below is superseded by this one: its step 1 is done (the
gate failed the chapter, and §21.11B replaces it), and steps 3–6 are covered by the new PRs.

## BLOCKER: the ch.21 swap chapter never passed the KDF Dirty Gate

> ### Hard precondition on any revival of this branch
>
> **Commit `ab87a0c2d` -- the commit that carries the entire 568-line Tron V1
> atomic-swap rewrite of `docs/reloaded-rewrite/21-tron-integration.md` --
> records NO KDF Dirty Gate verdict.**
>
> The only gate verdict anywhere on this branch is in `79ea5e8fb`, and it covers
> **only** the small R-AD2 order-display-address addendum: *"Gated PASS (score
> 0.06)."* That is a few paragraphs about rendering an address in base58check.
> It is **not** a verdict on the swap chapter.
>
> Meanwhile `ab87a0c2d`'s own provenance footer asserts *"Forbidden corpus: not
> consulted"* -- while the same chapter binds Tron-specific divergences for
> which **no clean public derivation could be found from inside this
> repository**: the `bytes32` / SHA-256 secret-hash variant of the deployed
> HTLC contract (R-SA1), its per-network deployment, and the
> indexed-contract-event discovery surface (R-L6).
>
> **Therefore: the chapter must pass the KDF Dirty Gate before one line of this
> branch is reused, and before any `kdf-coder` prompt is written from it.** Per
> `AGENTS.md` §2, a Spec Reader change "is not ready to cross the wall until
> this gate passes." An unverified "corpus not consulted" claim on a chapter
> binding corpus-shaped facts is the single item on these three June branches
> that should not be taken at face value.
>
> **If the gate fails, the chapter must be re-derived by `kdf-spec-reader` --
> not patched.** Patching a failed chapter by hand is exactly the move the
> clean-room wall exists to prevent, and a tainted orchestrator may not do it
> at all.

> ### Outcome (2026-11-08)
>
> - The ch.21 rewrite on this branch was put to the KDF Dirty Gate on 2026-11-08
>   and **failed**; it is not reusable. The reference's TRON swap state is
>   recorded instead by Spec Reader round 0.4.0-6, which passed the KDF Dirty
>   Gate on 2026-11-08; its new ch.21 section lands with the first TRON code PR.
> - No released reference build and no historical-record branch carries a TRON
>   swap client; the branch row holds planning documents only.
> - The `bytes32` / SHA-256 contract variant and one deployed Nile address now
>   have a public derivation outside this repository: a sibling MIT-licensed
>   swap-contract repository, cited in that ch.21 section, plus a public
>   observation of the Nile chain. The premise above that no clean public
>   derivation exists is therefore partly obsolete.
> - The discovery surface, approving an allowance to zero first, the base58
>   configuration form and all fee figures remain KDF Reloaded design choices,
>   recorded as decisions of that ch.21 section.

### What *is* legitimately baseline-derived, so the gate has a narrower target

The "not consulted" claim is partly plausible, and recording the split here
saves the gate from re-deciding it:

- **Clean, pre-existing project facts.** The method names `ethPayment`,
  `erc20Payment`, `receiverSpend` and `senderRefund`, and
  `etomic_swap_id(time_lock, secret_hash)`. `etomic_swap_id` is on `dev` today
  at `mm2src/coins/eth/eth_swap_ops.rs:36` (and `:61`, `:305`), and the method
  names also appear across `mm2src/coins/qrc20/*` and `mm2src/coins/eth/*`.
- **Not clean, and the actual target.** The Tron-specific divergences: the
  `bytes32` / SHA-256 secret-hash variant of the deployed contract, its
  per-network deployed addresses, and the indexed-contract-event discovery
  surface. These are the parts that look corpus-shaped and have no public
  derivation in our tree.

Dispatch the gate over the whole chapter regardless -- the split above is a
hypothesis about where the findings will land, not a license to gate only part
of it.

## Where the work lives

Branch `origin/feat/tron-swap-support`, three commits, 2026-06-19 to 2026-06-26,
`+3670 / -205` across 20 files. Merge base with `dev`:
`039dd3c290db0097d44e12b1b0a20c295e6011a1` (2026-06-25) -- note this is one
commit **earlier** than the base of the other two June branches, so this one
carries 499 commits of `dev` drift rather than 498.

| SHA | Date | Subject |
|---|---|---|
| `ab87a0c2d51a55a8fb65d38c6b7a4c8efe66fc9a` | 2026-06-19 | `crd(21): bind Tron V1 atomic-swap participation (feat/tron-swap-support)` |
| `dc7af3bf540ec47edffca6c2b2cf12520f0cdaab` | 2026-06-26 | `feat(tron): implement Tron V1 atomic-swap participation (ch.21)` |
| `79ea5e8fba7555f849d3a6721f2a065bd7871397` | 2026-06-26 | `crd(21): bind Tron order-display address derivation (R-AD2)` |

**Do not delete the branch.** `dev`'s
[ch.21](../reloaded-rewrite/21-tron-integration.md) still reads "wallet-only and
withdraw-capable today", with swap participation sitting in §21.11 Deferred Work
as D1/D2 under the `R-D1` gate invariant. The chapter rewrite and the pure
interop layer exist nowhere else.

## What is on the branch

- **`mm2src/coins/eth/tron/swap.rs`** -- new, 1214 lines, 22 tests. The pure,
  offline-testable dictated interop: the `bytes32` / SHA-256 HTLC contract ABI
  as an embedded JSON constant `TRON_SWAP_CONTRACT_ABI`, the swap-id derivation,
  payment / spend / refund call encoding and validation, contract-event
  normalization, DEX-fee transfer encode and validate, and the TRC20
  approve-to-zero-first allowance quirk. Its header comment states it does no
  node I/O, so it is fully unit-testable offline.
- **`mm2src/coins/eth/tron/swap_ops.rs`** -- new, 1055 lines, 6 tests. The async
  on-chain flows: `send_payment`, `spend_payment`, `refund_payment`,
  `validate_payment`, the trade-fee estimators over `getchainparameters` plus
  `getaccountresource` energy and bandwidth math, spend and refund discovery
  through a TronGrid-style contract-events indexer with fingerprint paging and
  `gettransactioninfobyid` confirmation, and the `wait_for_tx_spend` /
  search-for-swap-tx-spend polling.
- `tron/fee.rs` `+121` with 12 tests; `tron/activation.rs` `+111`, which now
  parses `swap_contract_address` -- something `dev`'s `activation.rs`
  **deliberately does not** (its header comment: "TRON activation deliberately
  does not parse `swap_contract_address` or V2 contracts because TRON-side
  atomic swaps are still pending"); `tron/api.rs` `+191` (the contract-events
  query); `tron/tx_builder.rs` `+40`; `tron/mod.rs` `+23`.
- **Real, reachable `SwapOps` dispatch** in `mm2src/coins/eth/eth_swap_ops.rs`
  (`+270`): `is_tron_family(coin_type)`, `tron_bytes32(label, bytes)`,
  `EthCoin::tron_swap_contract()`, `validate_tron_payment`, `send_tron_payment`,
  `spend_tron_payment`, `refund_tron_payment` -- plus `eth_market_ops.rs`
  (`+64`), `eth_mm_coin.rs` (`+66`), `eth_impl.rs` (`+57`), and typed refusals in
  `eth_swap_v2/eth_maker_swap_v2.rs` and `eth_taker_swap_v2.rs`.
- `TransactionEnum::TronTx(crate::eth::tron::SignedTronTx)` in
  `mm2src/coins/lp_coins_types.rs`, with its `From` impl and `Deref` arm.
- **Changes to the shared V1 swap drivers** -- see the next section, which is
  where they must go.

40 tests in all. Unlike the GasFree branch, this one **is fully wired and
reachable** once TRON activation is switched on again (see the beta
availability note above): a Tron coin activated with a swap-contract address becomes
swap-capable, gated only by `tron_swap_contract()` erroring on a zero address.
That makes it a new live funds path, and it is the reason this branch must not
land near a beta: ch.21 T6 is feature-gated testnet work and **no commit message
on the branch claims any end-to-end run was ever performed** -- `dc7af3bf5`
records no test run at all.

### The chapter

The 568-line ch.21 rewrite is thorough and canonical: rescoped one-sentence
claim, rescoped executive summary, updated §21.1 epoch table, §21.12 and §21.14
binding-scope notes distinguishing dictated ABI from discretionary Rust shape,
T1-T6, §21.18 deferrals, V4/V5, §21.20 external references and a rewritten
§21.21 provenance footer. It also updates
[ch.30](../reloaded-rewrite/30-provenance-attribution.md) -- the ch.21 row of
the chapter index and the external-specification list.

| Branch §21.x | Binds |
|---|---|
| R-P2 | swap dispatch through the EVM-family facade by chain family |
| R-T5 | the `TransactionEnum` Tron case |
| R-A3 | swap-contract binding from `swap_contract_address` config |
| R-AD2 | base58check order-display address derivation |
| §21.11 R-S1, R-S2 | chain-family dispatch; **SHA-256 32-byte secret hash** |
| §21.12 R-SA1, R-SA2 | the contract ABI table; swap id = `SHA-256(LE u32 lockTime ‖ secretHash)` |
| §21.13 R-L1-R-L7 | payment send / validate / spend / refund / secret extraction / discovery / confirmation |
| §21.14 R-AP1 | TRC20 approve-to-zero-first and non-boolean-return tolerance |
| §21.15 R-DF1, R-DF2 | DEX taker-fee send and validation |
| §21.16 R-TF1 | trade-fee estimators over the bandwidth and energy model |
| §21.17 T1-T6 | the verification surface (T6 = feature-gated testnet end-to-end) |
| §21.18 D1-D3, R-D1 | rescoped deferrals: V2 swaps, watcher-reward paths, NFT withdraw |
| §21.19 V4, V5 | baseline-absence verifications for the swap feature and the ABI |

The chapter edits ch.21 **in place**. Unlike the GasFree chapter, it needs no
renumbering.

## Discard the shared-driver change: `dev` already solved it, and solved it better

The branch adds a default trait method
`SwapOps::swap_secret_hash(&self, secret: &[u8]) -> Vec<u8>`
(`mm2src/coins/lp_coins_traits.rs:103`) and calls it from
`mm2src/mm2_main/src/lp_swap/{maker_swap.rs,taker_swap.rs,recreate_swap_data.rs}`,
together with an `H160Json` to `BytesJson` widening of
`MakerSwapData::secret_hash` and `MakerNegotiationData::secret_hash`.

`dev` landed both halves independently in commit **`bfa0e41b3`** (2026-08-19,
*"fix(swap): select the secret-hash algorithm the coin pair actually needs"*),
bound as **CRD ch.51 R71 / R72 / R72A / R72B**
([`51-legacy-v1-swap-state-machine.md`](../reloaded-rewrite/51-legacy-v1-swap-state-machine.md),
from line 903) with
`select_secret_hash_algo(maker_coin, taker_coin)` at
`mm2src/mm2_main/src/lp_swap.rs:938`.

**The branch's approach is not merely redundant -- it is unsound for a
cross-family pairing.** `dev` selects on the **coin pair**, once, when the
secret is first chosen, then persists the result and reads it everywhere (with a
`dhash160` fallback only when resuming a swap persisted before the field
existed). The branch selects **per coin**, at each call site, using whichever
coin happens to be local to that site: `MakerSwap::get_my_negotiation_data`
sends `self.maker_coin.swap_secret_hash(...)` while the taker-payment spec at
`mm2src/mm2_main/src/lp_swap/maker_swap.rs:822` uses
`self.taker_coin.swap_secret_hash(...)`. With Tron (32-byte SHA-256) on one side
and a UTXO coin (20-byte `dhash160`) on the other, the two legs disagree about
the hash width -- **a stuck cross-family swap with funds locked**. That is
precisely the failure `bfa0e41b3` describes diagnosing from a live SC/RIN taker
swap:

```
taker_swap:1477] [chk-payment] arg parse failed: secret_hash parse failed:
Hash256::TryFrom<&[u8]> invalid slice length: expected 32 byte slice, found [20 bytes]
```

**The right Tron change is a one-arm extension of `dev`'s design**, not the
branch's. The inner helper `commits_to_a_native_32_byte_hash` at
`lp_swap.rs:939-946` currently matches
`MmCoinEnum::SiaCoin | MmCoinEnum::TendermintCoin | MmCoinEnum::TendermintToken`
plus `MmCoinEnum::LightningCoin` on native targets. **The wrinkle: Tron lives
inside `MmCoinEnum::EthCoin`**, so the new arm cannot match a top-level variant
-- it must inspect `EthCoinType::Tron | EthCoinType::Trc20 { .. }` on the coin
inside. And `dev`'s ch.51 R71/R72 does **not** name Tron, so the CRD needs the
Tron arm bound as well as the code.

Wire note, verified: the `H160Json` to `BytesJson` widening is JSON-compatible
for 20-byte values. `mm2src/kdf_rpc_types/src/v1/types/bytes.rs:50` serializes as
lowercase hex with no `0x` prefix, and the `json_hash!` macro in
`mm2src/kdf_rpc_types/src/v1/types/hash.rs` does the same; `H160`'s
deserializer requires exactly 40 hex characters while `Bytes`' accepts any even
length. Reading existing persisted swaps therefore works and writing a 20-byte
value is byte-identical. This holds for `dev`'s version as much as the
branch's -- it is not a reason to prefer the branch's.

## Revive as a rewrite from the gated chapter, not as a rebase

**A rebase produces something that neither compiles nor matches the architecture
`dev` settled on.** Two independent reasons, neither of which conflict
resolution surfaces:

1. **The event-decoding path has no landing place.**
   `mm2src/coins/eth/tron/swap.rs:15` imports `ethabi::{Contract, Event, RawLog,
   Token}` and the file further uses `ethabi::Function` (line 208),
   `ethabi::Log` (line 707) and `ethabi::encode` (lines 867, 1172, 1186, 1208).
   **`ethabi` is no longer a dependency of `mm2src/coins`**: `mm2src/coins/Cargo.toml`
   carries only the comment "alloy ABI codec (migration target, replacing
   ethabi)" above `alloy-dyn-abi` / `alloy-json-abi` / `alloy-primitives`
   `= "1.5"`. `dev` replaced it with `mm2src/coins/eth/abi.rs`, an alloy-backed
   facade whose entire public surface is `Token` (line 27), `AbiError` (43),
   `Function` (174), `Contract` (225), `Event` (277) and `encode` (289) --
   **there is no `RawLog`, no `Log` and no `parse_log`.**
2. **The shared-driver change must be discarded**, per the section above, in
   favor of `dev`'s ch.51 R71/R72 mechanism.

`git merge-tree --write-tree --name-only origin/dev origin/feat/tron-swap-support`
reports five conflicts, which understate the problem by a wide margin:

```
docs/reloaded-rewrite/30-provenance-attribution.md    (trivial: one table row, one list line)
mm2src/coins/eth/eth_market_ops.rs
mm2src/coins/eth/eth_mm_coin.rs
mm2src/mm2_main/src/lp_swap/maker_swap.rs
mm2src/mm2_main/src/lp_swap/taker_swap.rs
```

**Keep the branch's test vectors as fixtures.** `swap.rs`'s 22 offline tests are
reusable even when the code around them is rewritten, and so is the design
recorded in `swap_ops.rs`: Tron exposes no Ethereum-style log filtering, so
spend and refund discovery is **indexer**-based with fingerprint paging, with
`gettransactioninfobyid` used only to confirm an already-known transaction. That
is structurally different from every other EVM coin in the tree and is recorded
nowhere else. Its R-L6 requirement -- that a missing event endpoint yield a
**typed failure** rather than a silent "not found" -- is the safety-relevant
half of it: the alternative is a swap that believes it was never spent and
refunds over a completed leg.

## Revival sequence

In this order. Step 1 is a precondition, not a parallel task.

1. **Gate `ab87a0c2d`'s chapter through `kdf-dirty-gate`.** If it fails,
   re-derive via `kdf-spec-reader` before anything else.
2. **Migrate the gate verdict into the chapter text.** Once the chapter passes,
   record the clearance inline, the way recent `dev` chapters do -- see
   [ch.47](../reloaded-rewrite/47-metamask-integration.md) (lines 359 and 877)
   and [ch.55](../reloaded-rewrite/55-coin-activation-wire-contract.md) (§55.16
   provenance footer). `79ea5e8fb`'s `0.06` for the R-AD2 addendum currently exists **only in
   a commit message**, and a squash merge would destroy it; fold it in at the
   same time.
3. **Bind the Tron arm of the secret-hash selection** in ch.51 (R71/R72 name
   only Sia, Lightning and the Tendermint family today) and in ch.21 R-S2,
   consistent with `dev`'s pair-based design rather than the branch's per-coin
   trait method.
4. **Decide the `abi.rs` question**: extend the facade with log parsing, or
   rewrite the event decoding against alloy directly -- and re-prove the
   encodings against the frozen calldata vectors in
   `mm2src/coins/eth/abi_golden_tests.rs` either way.
5. **Hand the gated chapter to `kdf-coder`** to reimplement against today's
   `dev`, reusing the branch's test vectors as fixtures. **Do not paste branch
   code into a Coder prompt if the gate verdict is anything other than a clean
   pass.**
6. **Do not land it near a beta.** Tron swaps are a new live funds path for a
   coin family with no end-to-end verification recorded anywhere on the branch.
   Require the ch.21 T6 testnet end-to-end run before release, not after.

## If both Tron branches are revived

The two Tron branches -- this one and [`tron-gasfree`](./tron-gasfree.md) -- are
**independent of each other** and either can be revived alone. They overlap in
exactly two places: one `pub mod` line each in `mm2src/coins/eth/tron/mod.rs`,
and ch.21, where gasfree adds an 8-line cross-reference paragraph to §21.10
while this branch rewrites §21.11 onward.

**Ordering, if both are revived: this branch's ch.21 rescoping goes in first,
and gasfree's §21.10 cross-reference paragraph is re-applied after it.** The
reverse order loses the paragraph in the rewrite. This note is repeated in the
gasfree plan, because two separate plans will not otherwise see it.

## Standing caveat

> **"the code of those three branches comes from a foreign PRs, that does not
> guarantee their correctness automatically. It should be checked and tested."**
> -- the maintainer, 2026-10-18

This governs every step above, and it bites hardest here, because this branch is
the one that is already reachable. **A Dirty Gate score attests that a chapter is
clean, never that the behavior it describes is correct** -- so even a clean pass
on step 1 leaves the whole of the maintainer's caveat outstanding.

Every "the reference does X" statement in the branch's ch.21 and in this plan is
this repository's June-2026 record of the reference, quoted from our own commit
messages and chapter text, **independently verified nowhere**. Specifically in
that class: the Tron HTLC contract ABI, the SHA-256 secret-hash divergence, the
swap-id derivation, the event-indexer discovery contract and the USDT approval
quirk. Those are also exactly the items behind the gate blocker, which is not a
coincidence.

## Open questions for a KDF Spec Reader

To be dispatched when the work is picked up. **Question 1 is the gate-blocking
question and must be answered before anything else on this branch proceeds.**

1. **The Tron-deployed V1 HTLC contract: is the `bytes32` / SHA-256 variant
   published, and where?** The central provenance question. Establish whether
   the Tron build's ABI, its deployed per-network addresses and the SHA-256
   choice are **publicly published** (contract source, verified deployment, SDK)
   or recoverable only from the corpus. **The answer decides whether the chapter
   can stand as written or must be re-derived -- and the chapter must go through
   the Dirty Gate either way, which it never did.**
2. **The deployed Tron swap-contract addresses per network**, and whether they
   are operator-configured -- as the branch's R-A3 assumes, reusing the EVM
   family's existing `swap_contract_address` parameter -- or **pinned per
   network** at the reference. If the reference pins them, R-A3 is a divergence
   and must be recorded as one.
3. **How does the reference select the secret-hash algorithm for a Tron
   pairing?** Given that `dev` has independently settled on pair-based selection
   (ch.51 R71/R72, `lp_swap.rs:938`): does the reference key the choice on the
   **coin pair** or on the **local coin**; is the negotiated `secret_hash` ever
   renegotiated per leg; and for a Tron-to-UTXO pairing, which width goes on the
   wire and what does the narrower leg derive from it (ch.51 R72A's question,
   applied to Tron)? **This is the one place where getting it wrong produces a
   stuck cross-family swap with funds locked**, so this dispatch should
   explicitly request correctness analysis of the reference code in this area,
   not merely a chapter-matches-code confirmation.
4. **The event-discovery contract.** Tron exposes no Ethereum-style log
   filtering, so the branch uses a TronGrid-style indexed-event query with
   fingerprint paging. Establish the reference's endpoint, query parameters,
   paging and ordering semantics, and -- importantly -- its behavior when **no**
   event-capable endpoint is configured. R-L6 requires a typed failure rather
   than a silent "not found"; confirm the reference agrees, because the
   alternative is a swap that believes it was never spent and refunds over a
   completed leg.
5. **Watcher-path status for Tron.** The branch's §21.18 D2 asserts that Tron V1
   swaps do **not** support watcher-reward variants and refuse them with a typed
   error. Confirm: a watcher that accepts a Tron swap it cannot resolve is a
   funds hazard, and this interacts with the watcher-reward chapter (ch.09).
6. **The TRC20 approve-to-zero-first sequence and the safe-transfer wrapper**
   (R-AP1): confirm the exact allowance sequence, which token behaviors trigger
   it, and whether the deployed Tron swap contract's transfer wrapper tolerates
   non-boolean-returning TRC20s (mainnet USDT). The branch states this as
   dictated by the token contracts; a wrong allowance sequence means a payment
   that cannot be locked.
7. **The swap-id derivation for Tron.** R-SA2 binds
   `SHA-256( little-endian uint32(lockTime) ‖ secretHash )`. Confirm whether this
   is identical to the project's existing `etomic_swap_id`
   (`mm2src/coins/eth/eth_swap_ops.rs:36`) applied over a 32-byte hash, or a
   Tron-specific variant. If identical, the fact is baseline-derived and clean;
   if not, it falls inside question 1's scope.

## Governing CRD

- [Chapter 21](../reloaded-rewrite/21-tron-integration.md) -- Tron integration.
  `dev`'s version is wallet-and-withdraw-only, with swap participation deferred
  in §21.11 as D1/D2 under `R-D1`. The branch's 568-line rewrite at
  `ab87a0c2d` / `79ea5e8fb` replaces it in place, and is the artifact the Dirty
  Gate blocker is about.
- [Chapter 51](../reloaded-rewrite/51-legacy-v1-swap-state-machine.md) -- R71,
  R72, R72A, R72B: `dev`'s pair-based secret-hash selection, which supersedes the
  branch's shared-driver change and needs a Tron arm bound.
- [Chapter 30](../reloaded-rewrite/30-provenance-attribution.md) -- the chapter
  index row and external-specification list the branch also updates.
- [Chapter 09](../reloaded-rewrite/09-watcher-reward-infrastructure.md) -- watcher rewards,
  which §21.18 D2 refuses for Tron (Spec Reader question 5).

## Trading floors (added 2026-10-25)

TRON coins share the EVM coin family's floor code. PR #66 sets TRX's minimum
trading volume to one smallest unit (10^-6, previously 10^-2); the minimum
transaction amount stays zero (CRD ch. 21 §21.11A, ch. 60 row T1). When TRON
swaps land, these are the values the order builders consume. No further floor
work is needed here.
