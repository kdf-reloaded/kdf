# Plan: Clippy CI gate and vendored-tree follow-up

**Status:** done (the gate shipped 2026-10-14; the vendor-filter follow-up in §3 was built 2026-12-26) — **Last reviewed:** 2026-12-26

> **Context:** shipped 2026-10-14 (PR #27). The `clippy` job in `.github/workflows/test.yml`
> enforces clippy on all first-party crates, and `docs/CODING_STANDARDS.md`'s
> hard rule was reconciled to the invocation CI actually runs. The one structural
> follow-up (§3) was out of scope for the gate's introduction and was built on
> 2026-12-26.

## 1. What shipped

`docs/CODING_STANDARDS.md` has always required
`cargo clippy ... -- -D warnings` to pass, but there was no clippy job in CI, so
the rule drifted from reality. This change adds the gate and makes the doc and CI
agree.

The enforced invocation, per first-party package, with default features:

```sh
cargo clippy -p <package> --all-targets --no-deps -- -D warnings
```

run across all first-party crates in one invocation (package list from
`scripts/first-party-packages.sh`, the same as the `fmt` job; see §3). This is
the form `AGENTS.md` §6 mandates, **not** the bare `--workspace --all-features` sweep the
hard rule literally used to spell out:

- `--workspace` fails outright — the vendored, patched
  `rust-lightning-patched/lightning` crate trips 13 deny-level clippy lints
  against its own source, so a workspace sweep never reaches first-party code.
- `--all-features` would enable features that never ship in the `kdf` binary
  (`mm2_main`'s `regtest-netid`, `unsafe-rpc-wire-dump-release-override`,
  `custom-swap-locktime`) plus test-only Trezor-emulator / Foundry scaffolding,
  i.e. it would gate CI on code that never ships. Default features are what the
  `kdf` binary builds, so that is what CI lints.

The clippy job is a separate top-level job (not a prerequisite of `unit-tests`),
so a clippy-only failure does not force a full unit-test rebuild on
"Re-run failed jobs" — the same granularity rationale as the `fmt` job.

## 2. Coverage

The gate covers every first-party crate. Two crates under `mm2src/coins/` are
not first-party and stay out of it:

- `lightning_persister` (package `lightning-persister`)
- `lightning_background_processor` (package `lightning-background-processor`)

These are vendored/adapted LDK (rust-lightning) companion crates. `AGENTS.md` §6
says not to turn clippy warnings in vendored trees into opportunistic edits, so
their findings are left unenforced rather than rewritten. For the record, the
findings as of 2026-10-14 are:

| Crate | Findings |
| --- | --- |
| `lightning_persister` | `iter_overeager_cloned` ×6, `unnecessary_sort_by` ×3, `permissions_set_readonly_false` ×1 (all in test code) |
| `lightning_background_processor` | `type_complexity` ×5 |

The `permissions_set_readonly_false` finding is in a `#[cfg(test)]` helper that
restores permissions on a temp directory it created itself so it can delete it;
it is not a shipped path and has no security relevance.

## 3. Follow-up: vendor filters key on provenance, not location

`lightning_persister` and `lightning_background_processor` are LDK 0.0.106
companion crates (MIT OR Apache-2.0) that live under `mm2src/coins/`, while their
three siblings — `lightning`, `lightning-invoice`, `lightning-net-tokio` — live
under `rust-lightning-patched/`. Same provenance, different location.

The `fmt` job, the `clippy` job and `.githooks/pre-commit` used to exclude
vendored trees by **path** (`test("-patched/")`). The two crates slipped through
that filter: the `clippy` job excluded them by name, and the other two did not
exclude them at all.

What was built (option 2 of the two considered; moving the two crate
directories under `rust-lightning-patched/` was rejected as path churn with no
functional gain):

- **One list.** The root `Cargo.toml` names every vendored workspace package in
  `[workspace.metadata.provenance] vendored`: `lightning`, `lightning-invoice`,
  `lightning-net-tokio`, `lightning-background-processor` and
  `lightning-persister`. `cargo metadata` returns that table as its top-level
  `metadata` field.
- **One selector.** `scripts/first-party-packages.sh` prints every workspace
  package not in the list. All three consumers call it, so they select the same
  set; the path test and the name-based carve-out are gone.
- **A guard.** Before printing anything, the script fails when a workspace
  package's manifest is under a `*-patched/` directory (relative to the
  workspace root) but the package is not listed, when the list names a package
  that is not in the workspace, or when the list is missing. A stale list
  therefore stops the `fmt` job, the `clippy` job and the hook.

Effect on the selected sets: the `clippy` set is unchanged; the `fmt` job and
the hook no longer format `lightning-persister` and
`lightning-background-processor`.

The guard can only catch a vendored package under a `*-patched/` directory. A
vendored package added anywhere else must be added to the list by hand, in the
same change that records it in `docs/reloaded-rewrite/34-provenance-ledger.md`.

## 4. Minor observation (not addressed)

`coins_activation` emits unused-import warnings on `wasm32-unknown-unknown` only
(`l2/mod.rs` re-exports that are unused under the wasm cfg). These predate this
work and are not flagged by the clippy gate, which runs on the native target.
Noted for whoever next touches `coins_activation`'s module layout.
