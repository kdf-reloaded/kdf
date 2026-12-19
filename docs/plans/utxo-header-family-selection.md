# Plan: configuration-selected UTXO header families

**Status:** superseded (by [utxo-header-layouts.md](utxo-header-layouts.md), 2026-12-17) — **Last reviewed:** 2026-12-17

The new plan takes over every open step and the safety rules of this one.

| Step of this plan | State |
|---|---|
| H1 to H3: read `chain_variant`, use it on every header read | done, PR #74 |
| H4a, H4b: `header_layout` key and the fallback for RIC and MEWC | done, PRs #62, #67, #74 |
| H4: LBRY and PIVX readers | done, PR #82 |
| H4: plain-only `BTC` and `PPC`, the `RICK`/`MORTY` rule | new plan, L2 |
| H4: no KawPoW recognition without a key | new plan, L5 |
| H5: served bytes and identity hash | new plan, L1 |
| H5: linkage check | new plan, *Carried over* |
| H6: time-only read of the median time | done, PRs #220, #221 |

The rules of the finished steps are in CRD
[ch.37 §37.5](../reloaded-rewrite/37-utxo-spv-and-block-header-validation.md). The full text of this plan, with the record
of its decisions, is in the git history up to commit `eeed7acad`.
