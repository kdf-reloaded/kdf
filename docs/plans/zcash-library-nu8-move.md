# Plan: moving the Zcash libraries to the NU8 line

**Status:** planning (route decided 2026-12-27: wait for the license answer of one new crate, then move; fallback a patched `pczt`) — **Last reviewed:** 2026-12-27

> **Context.** Since 0.6.1 (PR #729) the node reads ZEC version 7 transactions (ZIP 248, from NU8)
> through a **second copy** of `zcash_primitives` 0.32.1 with `zcash_protocol` 0.12.1, used only by
> the transaction reader. Everything else, above all the shielded wallet of ARRR, stays on the 0.6.0
> line: `zcash_primitives` 0.31.1, `zcash_client_backend` 0.25.0, `zcash_client_sqlite` 0.23.0,
> `zcash_transparent` 0.11.1, `orchard` 0.16, `sapling-crypto` 0.9.
>
> The second copy costs seven crates that exist twice (`zcash_primitives`, `zcash_protocol`,
> `zcash_transparent`, `zcash_script`, `zcash_encoding`, `orchard`, `sapling-crypto`): the release
> binary is about 0.6% larger (+0.5 MB), the wasm `coins` library also about 0.6%. The copy can be
> moved on its own when a later transaction format needs it, without touching ARRR.
>
> This plan is the move of the whole family to one line. It continues the library item that plan
> [`zec-v5-transactions`](zec-v5-transactions.md) left as a separate step.

## The move

One coherent line: `zcash_primitives` 0.32.1, `zcash_protocol` 0.12.1, `zcash_client_backend` 0.26.0,
`zcash_client_sqlite` 0.24.0, `zcash_keys` 0.18.1, `zcash_proofs` 0.32.0, `orchard` 0.17.0, `sapling-crypto`
0.10.1, `zcash_transparent` 0.13.1, `zcash_address` 0.15.1, `zcash_script` 0.7.1, `incrementalmerkletree` 0.9.1,
`zcash_encoding` 0.6.0; follow-on lock moves `shardtree` 0.8.2, `pczt` 0.11.0, `zip321` 0.11,
`zcash_pool_migration` 0.3.0, `sinsemilla` 0.2.1. Minimum Rust 1.91, below the toolchain of the tree.

Gains: the second copy goes away (one Zcash line to follow, the binary about back to its 0.6.0 size); the
shielded wallet gets the newer spendability rules and fixes of the library; the transparent ZEC code would sit on
a line that can also build version 6 and 7 transactions, should that ever be needed.

## Technical effects (measured on a trial branch, 2026-12-26)

### T1 — code migration: medium, mechanical

14 files follow the API changes of `zcash_transparent` 0.13: private `Bundle` fields (`vin()`, `vout()`,
`from_legacy_parts`), a value type parameter on `TxOut`, a fallible `PrecomputedSighashData::new`, a generic
`TransparentAuthorizingContext`, `InputSize::Known` renamed to `Legacy`, a fallible `TransactionData::from_parts`,
`pq_vin` and `pq_vout` on the compact transaction, and `NetworkUpgrade::Nu8` in exhaustive matches (Pirate answers
"not active", as for NU7). The trial compiled, and all `coins` tests passed except those of T2 and T3.

### T2 — ARRR cannot spend wallet notes while its wallet is behind

`zcash_client_sqlite` 0.24 gives the wallet an anchor, and a spendable balance, only when every block from the
checkpoint up to the confirmation depth has been scanned. A wallet that lags the chain tip by that depth or more
reports no spendable shielded balance, and a send fails with "scan required" until the scan catches up. 0.23
returned the latest checkpoint even with a gap. Each note's spendability also moved to a per-note settled-height
rule.

Effect in this tree: after a restart, or whenever the node is more than a few blocks behind, every transaction
that spends a shielded note of the wallet is refused, and the spendable ARRR balance shows 0, until the scan
catches up. These are a withdrawal, the DEX fee and the HTLC payment of a swap. Today such a send works between two
scan commits. Eight note-lock tests pin today's behavior and fail (one on re-selection after a scan, seven on a
send during a scan).

The HTLC claim and the HTLC refund do not depend on the anchor. Both spend only the transparent output of the
payment, build with an empty-tree anchor and take their height from the chain tip, not from the wallet database
(`z_p2sh_spend`). An ARRR claim before the lock time, and a refund after it, therefore keep working while the
wallet is behind.

The same library call also gives the target height that the node uses when it records a sent shielded transaction
in the wallet database and when it releases notes of a transaction that expired unmined. Whether both answer
"scan required" while the wallet is behind, and what that means for a payment that was broadcast, is checked in M3.

**Decided 2026-12-27: accept the library's rule and adapt.** The `None` anchor maps to the existing "shielded wallet
still scanning" answer with its wait budget; the spendable balance is shown as the library reports it; the eight
tests are rewritten to the new meaning ("waits for the scan, then sends"). Rejected: a local patch of the wallet
library back to the old rule (patch upkeep, and a transaction built on a tree state that is not complete at the
anchor depth).

To check in the lab: an ARRR maker or taker that restarts mid-swap before it has sent its HTLC payment must wait
for the scan before it can send it. If the wait outlasts the payment deadline, the swap stops before that payment;
the counterparty's funds already locked come back by refund after their lock time. Whether the swap deadlines and
the wait budget leave room for a long catch-up after downtime is open.

### T3 — wallet database schema: an in-place migration that cannot be undone

0.24 grows the wallet schema from 75 to 88 migrations (742 to 789 schema records). The node keeps its "back up,
then migrate in place" path. Three pins move (the schema identity and two migration counts), and the 0.23 schema
is added as a known previous generation; otherwise a wallet file of 0.6.x classifies as unknown. Migrating a real
0.6.x wallet file is not tested yet, and no fixture exists for it (only for 0.21.1 and 0.22.0). After the migration
an older build cannot open the wallet file; a downgrade goes through the backup or a rescan. This is a CHANGELOG
"Breaking changes and upgrade notes" item.

### T4 — other

- New optional library features (`zip-48`, `pq-transparent`, key import) stay off.
- WASM: the trial did not reach a wasm check on its final source; it is part of the work.

## License

The combined work is distributed under GPL-2.0-only ([`LEGAL/LICENSING-POLICY.md`](../../LEGAL/LICENSING-POLICY.md)
§1). Apache-2.0 is not compatible with GPLv2. `deny.toml` admits a plain `Apache-2.0` crate only through a
per-crate exception; a crate offered as `MIT OR Apache-2.0` is admitted through its MIT option.

The move brings in one new crate that fails `cargo deny check licenses`: **`zpq-blake2-160` 0.4.0**, published
under Apache-2.0 only (repository `github.com/valargroup/bonsai`, first published 2026-12-14). It implements a
post-quantum hash-based signature scheme for Zcash transparent outputs. Every other new or moved crate passes the
check.

How it gets in, feature by feature:

- The tree builds `zcash_client_sqlite` 0.24 with its `orchard` feature. That feature turns on the `pczt` 0.11
  features `spend-finalizer` and `tx-extractor`.
- In `pczt`, `spend-finalizer` turns on `io-finalizer`. Both `io-finalizer` and `tx-extractor` turn on the
  `pq-verification` feature of `zcash_transparent` 0.13. That feature pulls in `zpq-blake2-160`.
- A third `pczt` feature, `signer`, also turns on `pq-verification`. Nothing in the tree turns it on (it comes
  with the `pczt` feature of `zcash_client_backend`, which stays off).
- The tree turns on no `pczt` feature itself. In the whole graph only these `pczt` features turn
  `pq-verification` on; `zcash_primitives` turns it on only for its own tests.

The tree needs the `orchard` feature of `zcash_client_sqlite` (an ARRR wallet records a sent transaction that
carries an Ironwood bundle, CRD ch.39 R39.6.5g), so it cannot simply be switched off.

Routes, in the order decided on 2026-12-27:

1. **Ask the crate's authors** to offer it under `MIT OR Apache-2.0`, like the rest of the Zcash crate family.
   The move waits for their answer.
2. **If they decline: a patched `pczt` 0.11.0 under `vendor-patches/`**, with a `KDF-PATCH.md`. `zcash_transparent`
   builds without `pq-verification`. A build probe (2026-12-27, outside the repository: `zcash_client_sqlite` 0.24
   with the tree's features and a `pczt` copy without the `transparent/pq-verification` lines of
   `io-finalizer`, `signer` and `tx-extractor`) stopped at 13 places in
   `roles/signer`, `roles/spend_finalizer` and `roles/tx_extractor` that call functions of the verifier. The patch
   therefore removes those three lines, adds a `pq-verification` feature that forwards to
   `zcash_transparent`, and gates those 13 places and the `pq_signature_status` module so that without the feature
   a PCZT with post-quantum inputs is refused. The node never creates such a PCZT (ARRR has no post-quantum inputs,
   and the transparent ZEC path does not use `pczt`). Cost: one patched crate, re-applied at each `pczt` release;
   offering the same gating to librustzcash would let the copy go.

Rejected: a `deny.toml` exception for the crate (new Apache-2.0-only code in the binary).

## Triggers that would force the move earlier

- A security advisory on the 0.6.0 Zcash line that is fixed only in the new line.
- ARRR work that needs an API or a fix of `zcash_client_backend` 0.26 or `zcash_client_sqlite` 0.24.
- ZEC needs to **build** version 6 or 7 transactions (the network refusing version 5; not announced).

A later transaction format alone is not a trigger: the second copy moves by itself.

## Order with other work

The 0.7.0 ARRR Ironwood wallet work stays on the current line until the license answer.

## Work packages

| Id | What | State |
|---|---|---|
| M1 | License answer from the crate's authors, or the patched `pczt` of route 2 | Open (waits for the answer) |
| M2 | Library move and the T1 code migration; the second copy of the 0.6.1 reader goes away | Open (trial branch measured, not kept) |
| M3 | T2: the `None` anchor mapped to "still scanning", the spendable balance as reported, the eight tests rewritten; the recording of a sent transaction and the release of expired notes while the wallet is behind | Open |
| M4 | T3: schema pins, the 0.23 generation, a real 0.6.x wallet-file fixture, the CHANGELOG upgrade note | Open |
| M5 | Checks: wasm, `cargo deny`, the full test suites | Open |
| M6 | Lab: ARRR activation, rescan, a send after a restart, a swap with a restart mid-swap; a ZEC withdrawal and a ZEC/RIN swap | Open |

## Open points

- Whether the swap deadlines leave room for a long ARRR catch-up after downtime (T2, lab row in M6).
