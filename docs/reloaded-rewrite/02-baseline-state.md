# Chapter 02 — Baseline State

**Status:** driving-spec (anchor-chapter).

The chapter binds the pinned baseline anchor every other chapter
in the document set refers to: the commit identifier, the
inherited workspace shape, the toolchain pin, the configuration
surface, the request-and-response surface, the build-target set,
the license posture, the explicit non-claims that scope what
this chapter is and is not authoritative on, and the
reference-state table that gives every later state of the
historical record the document set names its one bound
identifier.

## 2.1 Executive Summary

This chapter is the *anchor*. Every later chapter describes a delta
from the state bound here; this chapter is the agreed vocabulary
those later chapters refer to. The anchor consists of a single
chapter-bound commit, the workspace shape at that commit, the
toolchain pin at that commit, the configuration-and-request-
and-response surface at that commit, the build-target set at that
commit, and the license posture at that commit.

The inherited project at the bound anchor was an open-source
implementation of an atomic-swap exchange daemon. Its read-me at
the anchor gave it a public name; the distributed native binary
carried the chapter-bound short name `mm2`. The chapter-bound
license-directory file `LEGAL/LICENSE` at the anchor distributed
the project under the GNU General Public License version 2 with
copyright attributed to the chapter-02-bound copyright holder for
the years 2013–2018.

The anchor codebase supported atomic swaps across multiple
chapter-02-bound blockchain protocol families
(unspent-transaction-output chains, Ethereum-virtual-machine
chains, the chapter-02-bound QRC20 surface, the chapter-02-bound
Solana surface, the Lightning Network, and the chapter-02-bound
Zcash-style shielded surface), exposed those capabilities over a
request-and-response interface listening on the chapter-bound
default port (R6), and participated in a peer-to-peer mesh for
order discovery and swap negotiation. It ran on the chapter-02-
bound native-target trio (Linux x86-64, macOS, Windows x86-64) and
compiled to WebAssembly for in-browser deployment.

Bound rules R1–R3 anchor the commit, the workspace shape, and the
toolchain pin; R4–R5 anchor the workspace-member registry and the
patched-dependency registry; R6–R8 anchor the configuration
surface, the request-and-response surface, and the build-target
surface; R9 anchors the license posture; R10–R12 bound the chapter's
explicit non-claims; R13 anchors the reference-state table of
§2.15A. The chapter's substrate is the anchor itself, not a delta
from it; the table of §2.15A is the one place the chapter looks
past the anchor, and it records locators only.

## 2.2 Subsystem Shape

The anchor is a single chapter-bound commit on the historical
record the source tree descends from. The shape of the anchor is
the shape of the tree at that commit. The chapter's substrate is
the *anchor*, which is consumed by every later chapter via the
chapter-bound *the baseline tree* / *the baseline workspace*
referent (chapter 01 R15).

## 2.3 Bound Anchor Commit

**R1.** The bound anchor is a single chapter-bound commit on the
historical record the project source tree descends from. The
chapter-bound textual referent for the anchor is *the baseline
commit* or *the baseline* in any later chapter that consumes it.
The chapter-bound human-readable date is 3 June 2022. Anyone with
a working clone of the historical record reproduces the anchor by
checking out the chapter-bound commit identifier directly; later
chapters that verify claims against the anchor MUST consult the
chapter-bound commit, not a current branch tip.

## 2.4 Bound Top-Level Layout

**R2.** The chapter-bound top-level layout at the anchor is exactly:

| Bound path                                                  | Bound role                                                                                                       |
| ----------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| `Cargo.toml`, `Cargo.lock`                                  | The Cargo workspace manifest and the lockfile.                                                                    |
| The workspace source directory                              | The Rust workspace; all source code lives here. R4 binds the workspace-member registry.                            |
| `rust-toolchain.toml`                                       | Pins the Rust toolchain (R3).                                                                                    |
| `Cross.toml`, `deny.toml`, `rustfmt.toml`                   | Cross-compilation, dependency-policy, and formatting configuration.                                              |
| `Dockerfile`, the variant Dockerfiles, `.dockerignore`      | Container build definitions.                                                                                     |
| The Azure-Pipelines build-and-release configuration files   | Continuous-integration pipeline definitions for build, lint, release, and WebAssembly stages.                     |
| The wrapped-request-and-response shell-script directory `etomic_build/` | Shell scripts wrapping common request-and-response calls (`buy`, `enable`, `orderbook`, `seed`, `setpassphrase`, `stop`, `userpass`, `autoprice`, `client`). |
| The auxiliary-tooling directory `iguana/tools/`             | Auxiliary tooling, retained from a predecessor project.                                                          |
| The WebAssembly build-harness directory `js/`               | WebAssembly build harness (`Dockerfile`, `package.json`, `wasm-build.sh`).                                       |
| The chapter-bound developer-documentation directory `docs/` | Developer documentation: `DEV_ENVIRONMENT.md`, `GIT_FLOW_AND_WORKING_PROCESS.md`, `HEAPTRACK.md`, `PR_REVIEW_CHECKLIST.md`, `RASPBERRY_PI4_CROSS.md`, `WASM_BUILD.md`. |
| The license-materials directory `LEGAL/`                    | `AUTHORS`, `COPYING` (GPLv2 text), `LICENSE` (project-specific GPLv2 statement), `THIRDPARTY-LICENSES`, `DEVELOPER-AGREEMENT`. |
| The WebAssembly build-helpers directory `wasm_build/`       | WebAssembly build helpers complementary to `js/`.                                                                |
| The chapter-bound continuous-integration shell-script files `start_ONE_ANOTHER_trade.sh`, `travis_cmake_linux.sh`, `travis_cmake_mac.sh` | Continuous-integration test-and-build scripts.                                                                   |
| `parity.dev.chain.json`                                     | An Ethereum chain specification used by the development Ethereum-virtual-machine node implementation.            |
| `README.md`, `CONTRIBUTING.md`                              | Project description and contribution guide.                                                                       |
| `.github/`, `.vscode/`, `.cargo/`, `.editorconfig`, `.gitignore` | Tooling configuration.                                                                                       |

## 2.5 Bound Toolchain Pin

**R3.** The chapter-bound Rust toolchain at the anchor is pinned by
the chapter-02-bound `rust-toolchain.toml` to the Rust *nightly*
channel of the chapter-bound date 2022-02-01 (`nightly-2022-02-01`).
The pin choice is part of the anchor; chapter 03 binds the
methodology by which the project migrates off the chapter-bound
unstable channel onto the chapter-03-bound stable channel.

## 2.6 Bound Workspace-Member Registry

**R4.** The chapter-bound workspace at the anchor consists of
exactly the following 33 workspace members, grouped by functional
area for legibility. Crate names below are the chapter-bound names
the later chapters cite verbatim:

*Application-core area:*

- The application-entry crate `mm2_main` (binary entry point and
  long-running daemon orchestration; §2.7 binds its top-level
  module layout).
- The central-application-context crate `mm2_core` (the chapter-
  bound shared context the rest of the workspace consults to reach
  configuration, key material, the database, and the network).
- The request-and-response data-types crate `mm2_rpc` (data types
  and protocol-level definitions shared between the dispatcher
  and the handlers).
- The error-handling-framework crate `mm2_err_handle` (the
  chapter-bound `MmError<T>`-style typed-errors framework the rest
  of the workspace consumes).
- The file-system input/output crate `mm2_io` (separated for
  portability so the WebAssembly target can substitute its own
  implementation).
- The IndexedDB-backed-storage crate `mm2_db` (storage abstraction
  for the WebAssembly target).
- The SQLite-backed-storage crate `db_common` (storage abstraction
  for the native targets).
- The HTTP-and-WebSocket networking crate `mm2_net`.
- The long-running-task crate `rpc_task` (a task framework for
  multi-step request-and-response operations that report progress
  and accept cancellation).
- The integration-test helpers crate `mm2_test_helpers` (declared
  as a workspace member; not a published crate).

*Coin-protocols area:*

- The multi-protocol coin crate `coins`. The chapter-bound coin
  sub-modules at the anchor are: the unspent-transaction-output
  module, the chapter-02-bound transaction-signing sibling, the
  Ethereum-virtual-machine module, the chapter-02-bound test-
  utilities module, the hierarchical-deterministic-wallet storage
  module, the Lightning Network module, the chapter-02-bound
  Lightning-persister and Lightning-background-processor modules,
  the chapter-02-bound QRC20 module, the coin-specific request-
  handler module, the chapter-02-bound Solana module, the chapter-
  02-bound Zcash-style shielded surface module.
- The unspent-transaction-output transaction-signing crate
  `utxo_signer` (factored out of the main coin crate for reuse).
- The Lightning-persister crate `lightning_persister` (persistent
  storage for Lightning Network channel data).
- The Lightning-background-processor crate
  `lightning_background_processor` (background-task processor for
  Lightning Network maintenance).
- The coin-activation crate `coins_activation` (so that adding a
  new coin protocol is a matter of implementing the activation
  contract here, without touching the core daemon).

*Cryptography and key-management area:*

- The key-management crate `crypto` (key management, hierarchical-
  deterministic derivation in its chapter-bound anchor form,
  passphrase handling, and the chapter-bound global key context;
  chapter 05 binds the substrate redesign).
- The Bitcoin-style primitives crate `mm2_bitcoin`, organised into
  workspace-member sub-crates: the chain sub-crate (block and
  transaction structures); the crypto sub-crate (hash functions
  used by Bitcoin-style chains, also known as `bitcrypto`); the
  keys sub-crate (Bitcoin-style address and key types); the
  primitives sub-crate (the chapter-bound `H160` / `H256` / `U256`
  types and arithmetic on them); the script sub-crate (Bitcoin
  scripting primitives); the serialization sub-crate (binary
  encoding for Bitcoin-style types); the serialization-derive
  proc-macro support sub-crate; the request-and-response sub-crate
  (request-and-response response types for Bitcoin-style node
  implementations); the test-helpers sub-crate.
- The hardware-wallet abstractions crate `hw_common` (shared
  between device-specific implementations).
- The Trezor device-protocol crate `trezor`.
- The chapter-02-bound Ledger device directory (present at the
  anchor as a directory under the workspace source directory; not
  a workspace member at the anchor; scaffolding only).

*Peer-to-peer-networking area:*

- The chapter-02-bound peer-to-peer behaviour crate `mm2-libp2p`
  (declared at workspace path `mm2_libp2p`; the project's
  peer-to-peer behaviour including transport setup, swarm wiring,
  and the project's gossip and request-response protocols).
- The in-tree gossipsub crate `gossipsub` (a chapter-bound in-tree
  copy of the gossipsub publish-and-subscribe protocol, brought
  in-tree to allow project-specific modifications).
- The in-tree floodsub crate `floodsub` (a chapter-bound in-tree
  copy of floodsub, brought in-tree on the same rationale).
- The chapter-02-bound `peers` directory (present at the anchor as
  a directory under the workspace source directory; not a
  workspace member at the anchor).

*Procedural-macro support area:*

- The serialise-error-marker trait crate `ser_error` (defines a
  trait used to mark error types as safe to serialise on request-
  and-response responses).
- The serialise-error-marker proc-macro crate `ser_error_derive`
  (proc-macro implementing the marker trait above).

*Shared-utilities area:*

- The shared-utility crate `common` (shared utility code; not
  itself declared as a workspace member in the root manifest at the
  anchor, but present as a directory under the workspace source
  directory).
- The debug-instrumented reference-counter sub-crate
  `shared_ref_counter` under the shared-utility crate.

## 2.7 Bound Patched-Dependency Registry

**R5.** The chapter-bound root manifest at the anchor pins two
sibling-allowlist patched dependencies (R5-allowlist consultation;
sibling repository under a chapter-bound compatible license, cited
per chapter 01 R14). The patch addresses a chapter-bound Android-
target backtrace issue documented in the manifest comments and
unrelated to the substantive work the document set binds. The
patched dependencies and the patch source are:

- The `backtrace` crate and the `backtrace-sys` crate, both patched
  to a chapter-bound sibling-allowlist clone of the original public
  repository, with the chapter-bound clone retained as part of the
  baseline tree by the chapter-bound `[patch.crates-io]` table.

## 2.8 Bound Application-Entry Crate Layout

The bound application-entry crate `mm2_main` houses the binary
entry point and the long-running orchestration that holds the
workspace together. The chapter-bound top-level module layout at
the anchor is:

| Bound module                          | Bound role                                                                                                       |
| ------------------------------------- | ---------------------------------------------------------------------------------------------------------------- |
| `mm2`, `mm2_bin`, `mm2_lib`           | The `mm2` binary entry point and the library shape used by the WebAssembly target.                                |
| `lp_native_dex`                       | Native-target startup: parsing configuration, initialising key material, launching the network, the database, the order-matching loop, the swap loop, and the request-and-response server. |
| `lp_network`                          | Wiring between the application core and the peer-to-peer behaviour — message dispatch, peer reputation, network events. |
| `lp_ordermatch` plus its sub-modules  | Order book, order placement, order matching, cancellation.                                                       |
| `lp_swap` plus its sub-modules        | Atomic-swap state machines (the chapter-bound version-one protocol at the anchor).                                |
| `lp_dispatcher`                       | Cross-subsystem event dispatch.                                                                                  |
| `lp_message_service`                  | A small message-passing facility used by the order matcher and swap loop.                                         |
| `lp_stats`                            | Network-wide statistics gathering.                                                                                |
| `database` plus its sub-modules       | Persistence schema and migrations.                                                                                |
| `rpc` plus its sub-modules            | Request-and-response dispatcher and handler routing.                                                              |
| `mm2_lib` sub-directory               | Library-mode helpers for the WebAssembly target.                                                                  |
| `notification`, `for_tests`, `docker_tests`, `mm2_tests` | Notification helpers and test scaffolding.                                                                 |

The chapter-bound `lp_*` module-name prefix (short for the chapter-
bound long-poll naming convention inherited from the predecessor
project) is part of the anchor vocabulary later chapters refer to.
A later chapter that refers to *the order-matching code* means the
chapter-bound `lp_ordermatch` module and its sub-modules; a later
chapter that refers to *the swap state machine* means the chapter-
bound `lp_swap` module and its sub-modules.

## 2.9 Bound Coin-Layer Layout

The bound multi-protocol coin crate `coins` is the workspace's
plug-point for blockchain protocols. The chapter-02-bound coin sub-
module set is bound by R4 (coin-protocols area enumeration).
Tendermint, Cosmos, the Inter-Blockchain Communication standard
surface, the TRON surface, the non-fungible-token surface, the
Siacoin surface, the WalletConnect surface, and the chapter-bound
browser-extension wallet surface are *not* present at the anchor;
later chapters (chapters 18, 19, 20, 21, 22) bind the substrate by
which the project adds them.

## 2.10 Bound Peer-to-Peer Layer

The chapter-bound peer-to-peer layer at the anchor is built on a
sibling-allowlist in-tree copy of the libp2p stack extended with
the project's own behaviour. The chapter-bound substrate wires
together:

- a publish-and-subscribe protocol for orderbook gossip, layered
  on the in-tree gossipsub copy of R4, with the in-tree floodsub
  copy of R4 retained as a chapter-bound compatibility option;
- a request-and-response protocol for direct peer queries;
- a peer-discovery and peer-reputation layer.

Bringing the in-tree gossipsub and floodsub copies in-tree allowed
the chapter-bound protocol-level modifications the project required
and that the chapter-bound off-the-shelf libp2p stack did not offer
at the anchor. Chapter 28 binds the substrate by which the project
modernises this layer onto the chapter-28-bound consolidated
libp2p stack.

## 2.11 Bound Configuration Surface

**R6.** The chapter-bound configuration surface at the anchor is
exactly two files:

| Bound file | Bound role                                                                                                                                                                              |
| ---------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `MM2.json` | User-facing runtime configuration. The chapter-bound documented-by-anchor-read-me minimum field set is `gui`, `netid`, `rpc_password`, `passphrase`. The chapter-bound `netid` value selects the peer-to-peer mesh; the chapter-bound anchor read-me states `7777` as the chapter-bound main-network identifier. |
| `coins`    | A request-and-response-shaped list of supported assets, with one record per coin describing its protocol family, network parameters, and default servers. The chapter-bound anchor read-me points readers to a chapter-bound sister repository as the authoritative source for the asset list. |

Both file formats are part of the chapter-bound externally-visible
inter-operability surface (chapter 01 R4): the configuration files
are authored by users and by the chapter-bound graphical-user-
interface frontends that drive the daemon, and any substantive
change to either format is a change to a public contract.

## 2.12 Bound Request-and-Response Surface

**R7.** The chapter-bound daemon at the anchor exposes a request-
and-response interface on a chapter-bound TCP port — `7783` by
default per the chapter-bound anchor read-me. The chapter-bound
read-me documents the `enable` method and a handful of related
calls; the full request-and-response surface at the anchor lives
in the chapter-bound dispatcher module of the application-entry
crate (R8 of §2.8). Request-and-response method names, payload
field names, and error codes are part of the chapter-bound
externally-visible inter-operability surface (chapter 01 R4) and
are part of the vocabulary later chapters quote verbatim.

## 2.13 Bound Build-Target Surface

**R8.** The chapter-bound build-target surface at the anchor is
exactly five primary targets:

| Bound target | Bound build path |
| ------------ | ---------------- |
| Native Linux x86-64    | Direct `cargo build`.                                              |
| Native macOS (Intel and the chapter-bound Apple-Silicon architecture) | Direct `cargo build`.                                              |
| Native Windows x86-64  | `cargo build` with the chapter-bound Microsoft C-runtime toolchain. |
| WebAssembly            | The chapter-bound WebAssembly build-harness directory `js/` and the chapter-bound complementary build-helpers directory `wasm_build/`. |
| Cross-compiled targets (Android `aarch64`, ARM Linux)              | The chapter-bound `Cross.toml` configuration.                       |

The chapter-bound Azure-Pipelines build-and-release configuration
files codify how each of these targets is built, linted, tested,
and released in the chapter-bound then-active continuous-
integration environment. The continuous-integration infrastructure
itself was migrated off Azure Pipelines onto a chapter-bound
sibling-allowlist hosted-continuous-integration provider later;
chapter 03 binds the substrate by which the project performs that
migration.

## 2.14 Bound License Posture

**R9.** The chapter-bound license-materials directory `LEGAL/` at
the anchor carries:

| Bound file | Bound role |
| ---------- | ---------- |
| `COPYING`  | The verbatim text of the GNU General Public License version 2. |
| `LICENSE`  | The chapter-bound project-specific GNU-General-Public-License-version-2 statement attributing copyright to the chapter-02-bound copyright holder for the years 2013–2018, with the chapter-bound permission-to-redistribute-and-modify clause. |
| `AUTHORS`  | The contributor list known to the project at the anchor. |
| `THIRDPARTY-LICENSES` | The chapter-bound accumulated license texts for in-tree third-party material. |
| `DEVELOPER-AGREEMENT` | The chapter-bound contribution-terms statement then in force. |

The chapter-bound anchor tree is therefore distributed under the
GNU General Public License version 2 in its entirety, with the
exception of in-tree third-party material whose own licenses are
recorded in the chapter-bound `THIRDPARTY-LICENSES` file. The
document set treats any artefact present at the anchor — code,
comment, documentation, identifier name, schema field,
configuration key — as a chapter-01 R1 permitted-input class
(*the baseline itself*).

## 2.15 Bound Non-Claims

**R10.** This chapter is a *snapshot*; it MUST NOT describe any
code, comment, or document produced under the chapter-01-bound
relicensed terms of R8 of chapter 01. Any such material is a
chapter-01 R8 forbidden-input class and MUST NOT be carried here.

**R11.** This chapter MUST NOT claim that the bound workspace-
member registry of R4 is still organised as at the anchor in the
present source tree (it is not; chapters 03 through 28 bind the
delta).

**R12.** This chapter MUST NOT describe the chapter-bound live
peer-to-peer-mesh protocol (the chapter-bound `netid 7777` shape
or otherwise). The chapter-bound version-one swap protocol is
characterised by the chapter-bound anchor source itself; later
chapters that bind the substrate of a chapter-bound version-two
swap protocol do so on their own terms (chapters 13 / 15 / 16 /
17).

## 2.15A Bound Reference States

Chapter 01 R11 and §1.7 keep post-anchor commit identifiers and
branch states out of chapter prose, so until 2026-10-25 a chapter
could name a state of the historical record only by a published
release designation. Branch tips, pull-request merge states and
tags whose names do not say what they point at were unnameable;
two clearance records had to leave visible gaps for exactly that
reason, and one earlier pass attested a release it had not read,
because the tree it had checked out was a near-twin of the tag.
This section supplies the one place such identifiers live. It is
numbered §2.15A because §2.16–§2.20 were already bound and cited
from other chapters when it was added; the pattern is chapter 01
§1.4A's.

**R13.** *Bound reference-state table.* Every name the document set
uses for a state of the historical record — the baseline anchor of
R1, a release tag, a branch tip as of a date, a pull-request merge
commit, or a specially named state — and every name it uses for a
branch or tag state of a sibling public repository (chapter 01 R5/R14;
amendment of 2026-11-08, passed the KDF Dirty Gate with chapter 21
§21.11B on 2026-11-08) MUST have a row in the table below, and the row MUST give the
name, the kind of state, the full commit identifier, and the date. A
sibling-repository row names the repository in its kind column and
does not make that repository part of the historical record. The table is the single place in
the document set at which a post-anchor commit identifier or a
branch state may appear (chapter 01 R11, carve-out class
*reference-state table entry*; chapter 01 §1.7 as amended
2026-10-25). Chapter prose, provenance footers, scoped records,
clearance statements and scope attestations name a state by its
row name only. *Note (2026-11-08):* a sibling-repository citation under
chapter 01 R14 is the second admitted place for a commit identifier; it
carries an identifier of that sibling repository only, never one of the
historical record. The following discipline binds the table:

- *Name discipline.* A release-tag name labels only that tag's
  commit and MUST NOT be reused for any other commit. A branch
  state gets its own row named `<branch> (as of YYYY-MM-DD)`. A pull
  request gets a row for its merge commit named `PR #N (merged
  YYYY-MM-DD)`; its pre-merge revisions are not tabled. A tag whose
  name embeds an abbreviation of some other commit is recorded as a
  *special name*, with the discrepancy noted in its kind column.
- *Gate duty.* In every pass, the clean-room gate of chapter 01 R37
  verifies that each name the candidate uses has a row, and that
  the row's commit identifier is the state the gate actually
  compared against. A name with no row is a finding; a row whose
  identifier is not what was compared is a finding.
- *Author duty.* The dirty-side specification author of chapter 01
  R37 adds a row whenever it reads a state not yet tabled, and lists
  the identifiers it read in its report. Rows are added as states
  are read; the table is not a catalogue of the historical record.
- *Who edits.* The specification author MAY add rows, because the
  table sits in a chapter of the document set; the table is
  gateable like any other chapter text. Commit identifiers, tag
  names and dates are reference metadata of a public repository,
  not expression; they carry no R8–R10 content, and R10 of this
  chapter is not engaged, because a row describes no code, comment
  or document.
- *Verification.* A row is entered only after its identifier and
  date have been confirmed by read-only inspection of the historical
  record's reference metadata (V4).
- *Short forms.* The short forms *the baseline* and *the anchor*, used
  throughout the document set, refer to the row *baseline anchor
  (R1)*; R13 does not require them to be rewritten.
- *Dates.* Every date in the table is a UTC date: the commit's date
  for the baseline anchor, a release tag or a branch tip, and the merge
  date for a pull-request merge.

The historical record is the public repository the project source
tree descends from; it is unmaintained but reachable, under its
current owner's name and, by redirect, under its former owner's
name. The local clone's tag set was verified complete against the
live remote on 2026-10-24 (255 tags).

| Name | Kind | Full commit identifier | Date |
| --- | --- | --- | --- |
| baseline anchor (R1) | the pre-anchor baseline commit | `c1d46c0c1592faa0860f704008b2b2381bc3840f` | 2022-06-03 |
| `v1.0.1172` | release tag (lightweight; older lineage, predates the baseline anchor) | `b3acd14ed0e50a062d5ef1fd7514d1fc4630ab5a` | 2019-02-20 |
| `v1.1.0` | release tag (lightweight; older lineage, predates the baseline anchor) | `41170748db961f23aa8a10fffc3de09a2bd81aa9` | 2021-08-23 |
| `v1.0.0-beta` | release tag (lightweight; same commit as `v1.0.1-beta`) | `6bb79b3d81d1a6a3a4e2cf858e000440d6543140` | 2023-03-27 |
| `v1.0.1-beta` | release tag (lightweight; same commit as `v1.0.0-beta`) | `6bb79b3d81d1a6a3a4e2cf858e000440d6543140` | 2023-03-27 |
| `v1.0.2-beta` | release tag (lightweight) | `fa745617dfe44a532dac9a4898ea5769202831ec` | 2023-04-11 |
| `v1.0.3-beta` | release tag (lightweight) | `46535e882896e10aa16f3d6364007ba2a8c0cc3d` | 2023-04-28 |
| `v1.0.4-beta` | release tag (lightweight) | `371595d6c0d322e677669544aa37ec6304140fe8` | 2023-05-22 |
| `v1.0.5-beta` | release tag (lightweight) | `1d8bebd150785123168e770b33e87fac236f0949` | 2023-06-08 |
| `v1.0.6-beta` | release tag (lightweight) | `ef896149506899fd76f983bb82d9b210699c7707` | 2023-07-24 |
| `v1.0.7-beta` | release tag (lightweight) | `79f620559a635704959d3e88067f7ffe5ee30f1f` | 2023-09-08 |
| `v2.0.0-beta` | release tag (lightweight) | `b0fd99e8406e67ea06435dd028991caa5f522b5c` | 2023-12-18 |
| `mm2-af57160` | release tag (special name) | `af571608c34f38d82e3c421f9bd61c5265db0cf8` | 2024-02-21 (released 2024-06-26) |
| `v2.1.0-beta` | release tag | `35e92394928825c337f246f8e19fbfab1f65c4a8` | 2024-08-01 |
| `v2.2.0-beta` | release tag | `bb749a99344fb61e92410cb64b035dba1de35779` | 2024-11-22 |
| `v2.3.0-beta` | release tag (annotated; tag object `4b8702af207f6d045558e44044ada8731d0d1277`) | `8206c6ef61ee5c0f697fab5fcfd7256e3ebe13ac` | 2024-12-19 |
| `v2.4.0-beta` | release tag | `c800ea03f12dab33d2dc04a1d858ee6da111203f` | 2025-05-02 |
| `v2.5.0-beta` | release tag | `fbab8ec85d65f3bb014d894eabd98717f97ec29a` | 2025-07-04 |
| `v2.5.1-beta` | release tag | `a9fbf6096257b802e0aac4d936dcc5d2f0c28461` | 2025-07-28 |
| `v2.5.2-beta` | release tag | `a295579b8b29815f5aa2d8a999c992bbbec754a8` | 2025-10-21 |
| `v2.5.2-bebdc9a` | release tag (special name: the embedded abbreviation is of a *different* commit, `bebdc9a17d201d63e09513e5da8ef201be17c24c`, not of the tagged one) | `7f60b3435f6eda64640a6c560bd56c5abc329a92` | 2025-11-01 |
| `v2.6.0-beta` | release tag | `475cdb49bc343a8fefdc2caaa1635d5ec426990b` | 2025-11-30 |
| `v3.0.0-beta` | release tag (lightweight; a merge commit joining `main` with the `staging (as of 2026-03-27)` state) | `d56a7bc5028f10b9c1bb8370bb2ee16444796a23` | 2026-04-01 |
| `dev (as of 2026-03-27)` | branch tip | `e686ef3500585f01c9f0e89c8c01bc036c42253c` | 2026-03-27 |
| `staging (as of 2026-03-27)` | branch tip | `1f984dd119d360a0523719909705b6df58fc8187` | 2026-03-27 |
| `feat/tron-swap-support (as of 2026-04-23)` | branch tip | `df3a2ded4dbef38a6c9f2528b921b85da623b367` | 2026-04-23 |
| `main (as of 2026-10-07)` | branch tip (two commits after `v3.0.0-beta`: a read-me notice that the repository is unmaintained, and the merge of the pull request that added it) | `9b3fd7026e9e5ad4c8bd2cba5a5499cecba8d957` | 2026-10-07 |
| `PR #1457 (merged 2022-09-26)` | pull-request merge (squash) | `67ede86106635709eff485070ae015a2d5ce43b6` | 2022-09-26 |
| `PR #1971 (merged 2023-10-03)` | pull-request merge | `3c078b6a2aed2e4f9e534907e77deca466df091f` | 2023-10-03 |
| `PR #2112 (merged 2025-03-24)` | pull-request merge (squash) | `5b2f045d27e3ececcd5f3447910de257c7df3d3f` | 2025-03-24 |
| `PR #2483 (merged 2025-06-13)` | pull-request merge (squash) | `585e8b5aa359397c90785b529edfac3f473091b5` | 2025-06-13 |
| `PR #2454 (merged 2025-07-30)` | pull-request merge (squash) | `a19e442b8fd9814ae50aba318df2a42e30512d5f` | 2025-07-30 |
| `PR #2563 (merged 2025-08-04)` | pull-request merge | `c93adea548d4a80f5a66a2007001f2c73aa08760` | 2025-08-04 |
| `PR #2572 (merged 2025-08-05)` | pull-request merge | `6172ba8d1df0541dd319d4193cad1cb26df50eee` | 2025-08-05 |
| `PR #2564 (merged 2025-08-12)` | pull-request merge | `32b9e2d7b9dd92cd8b0d59fb43759dd5ffe850d0` | 2025-08-12 |
| `PR #2583 (merged 2025-08-12)` | pull-request merge | `1d96f9afe05180c31178fd66ed0d4d6c98ac8f45` | 2025-08-12 |
| `PR #2692 (merged 2025-11-25)` | pull-request merge | `82bcc7a5877075adf32c9d293f6725f53cdb2419` | 2025-11-25 |
| `PR #2566 (merged 2026-01-12)` | pull-request merge | `f86c911a6399c28e6d812b2086e3aac0f4e8ffa5` | 2026-01-12 |
| `PR #2713 (merged 2026-02-23)` | pull-request merge (squash) | `02a8a3ce69b6ce9a945acf40216b6e24008f0868` | 2026-02-23 |
| `PR #2710 (merged 2026-03-06)` | pull-request merge | `8309b0bdbb5acf8fc8f5965f12cec4b4640e46a6` | 2026-03-06 |
| `PR #2715 (merged 2026-03-06)` | pull-request merge (changelog bump) | `b9a8627e46feb702229f645cf78fc3ccbda8d194` | 2026-03-06 |
| `PR #1878 (merged 2023-10-02)` | pull-request merge (squash) | `a2cb99bfff328da74f9fb5cdfc877ffa1ef7bafe` | 2023-10-02 |
| `PR #2580 (merged 2025-08-12)` | pull-request merge (squash) | `f5f0b18ccda65fbd363192a4d7631a75786f008a` | 2025-08-12 |
| `PR #2605 (merged 2025-09-10)` | pull-request merge (squash) | `c6c3cc1b3053571ca785812634b077b8e114e415` | 2025-09-10 |
| `PR #1548 (merged 2022-11-18)` | pull-request merge (squash); row added 2026-12-08 by the specification author for chapter 51 §51.6K, passed the KDF Dirty Gate with that section on 2026-12-08 | `3c08e14084ba8a1d5bce40f303c6562163a1c1bb` | 2022-11-18 |
| `PR #2631 (merged 2025-10-06)` | pull-request merge (reverts the changes of the rows `PR #2580` and `PR #2605`; both release rows from `v2.6.0-beta` on descend from it) | `4025b8cd4374439a963047f804d924031abefbb3` | 2025-10-06 |
| `feat/tron-gasfree (as of 2026-05-04)` | branch tip (the head of an open, unmerged draft pull request against `dev`, opened 2026-03-23; the branch carries nine commits over its base `dev (as of 2026-03-16)`) | `7f8d735d3f5715a15d260f5c98a4e6fddc3e2d16` | 2026-05-04 |
| `dev (as of 2026-03-16)` | branch tip (the base of the `feat/tron-gasfree (as of 2026-05-04)` row; a first-parent commit of `dev` between the rows `PR #2715 (merged 2026-03-06)` and `dev (as of 2026-03-27)`) | `5d1c6979f312dbe45b947a168d5a4c788550657a` | 2026-03-16 |
| `tendermint-priority-fee (as of 2025-07-24)` | branch tip (the head of an open, unmerged draft pull request against `dev`, opened 2024-11-26; three commits over its base `dev (as of 2025-07-18)`) | `0de3f962c5f5bcb56b119cc77c847244e8cdf1b1` | 2025-07-24 |
| `dev (as of 2025-07-18)` | branch tip (the base of the `tendermint-priority-fee (as of 2025-07-24)` row) | `b59860b32cebad69eeb7dc56fac2bd1fe0addd7c` | 2025-07-18 |
| `PR #2712 (merged 2026-03-04)` | pull-request merge (squash; the first-parent commit of `dev` after the row `PR #2713 (merged 2026-02-23)`, between that row and `PR #2710 (merged 2026-03-06)`; not an ancestor of `v2.6.0-beta`, an ancestor of `dev (as of 2026-03-27)` and `v3.0.0-beta`; the state whose abbreviated identifier a reference release build run in a lab on 2026-12-22 carries in its version string; row added 2026-12-22 by the specification author for chapter 52 §52.10A and chapter 51 §51.10A, passed the KDF Dirty Gate with those sections on 2026-12-22, measure 0.03; attestation in chapter 52 §52.16) | `a12695e138a0a838095f4a4068da0af5a702c96d` | 2026-03-04 |
| `dev (as of 2026-03-09)` | branch tip (the base of the `feat/tron-swap-support (as of 2026-04-23)` row; the next first-parent commit of `dev` after the version-bump row `PR #2715 (merged 2026-03-06)`, four commits after it in total; row added 2026-11-08 by the specification author, passed the KDF Dirty Gate with chapter 21 §21.11B on 2026-11-08) | `5b12235d090abdc4ccab4909736768b6c1f8a036` | 2026-03-09 |
| `etomic-swap feat/tron-v1-swap (as of 2026-09-01)` | branch tip of the **sibling public swap-contract repository** (`KomodoPlatform/etomic-swap`, mirrored commit-for-commit at `GLEECBTC/etomic-swap`), not of the historical record; MIT-licensed Tron-VM V1 swap contract and its Nile deployment record; same commit on both mirrors; row added 2026-11-08 by the specification author, passed the KDF Dirty Gate with chapter 21 §21.11B on 2026-11-08 | `9888569f1ab234b0965091909c8cb9fc3829d43e` | 2026-09-01 |
| `etomic-swap dev (as of 2026-03-04)` | branch tip of the same **sibling public swap-contract repository** (`KomodoPlatform/etomic-swap`, mirrored commit-for-commit at `GLEECBTC/etomic-swap`; the same `dev` tip on both mirrors when read on 2026-12-26), not of the historical record; MIT-licensed version-two maker, taker and NFT-maker swap contracts; row added 2026-12-26 by the specification author for the chapter 17 status note of that date after §17.2.2, passed the KDF Dirty Gate with that note on 2026-12-26; commit and date confirmed (V4) from both mirrors' public commit metadata, author and committer date 2026-03-04 | `38645a913d7ee7649dcf592949ed217d6956cc08` | 2026-03-04 |
| `add-krgn-chain-variant (as of 2026-04-18)` | branch tip in a contributor's fork, reachable in the historical record as the head reference of open pull request #2727 against `main` (opened 2026-04-18, unmerged); one commit whose parent is the `v3.0.0-beta` commit; row added 2026-11-18 by the specification author (Spec Reader round 0.5.0-12), passed the KDF Dirty Gate with chapter 37 §37.5.11 on 2026-11-18 | `1e80e75f2b39c594a84984c48a2cde91e48e96fa` | 2026-04-18 |
| `coins solana-integration (as of 2026-11-08)` | branch tip of the **sibling public coins-registry repository** (`GLEECBTC/coins`), not of the historical record; four Solana registry entries, an integration document, registry tooling and generated fixtures; the branch carries no license file, so its text is treated as reference-side material; row added 2026-11-15 by the specification author, passed the KDF Dirty Gate with chapter 40 §40.6B on 2026-11-15 | `58534ebf14503c4c7b29928fb6b6730cc69eb4b7` | 2026-11-08 |
| `satomic-swap dev (as of 2024-06-18)` | branch tip of the **sibling public Solana swap-program repository** (`KomodoPlatform/satomic-swap`; the same references are served under `GLEECBTC/satomic-swap`), not of the historical record; the first-generation swap program the `v2.1.0-beta` row depended on; no license statement at this state; row added 2026-11-15 by the specification author, passed the KDF Dirty Gate with chapter 40 §40.6B on 2026-11-15 | `413e4725a97f2c4d5d34101b3d2c49009c95cb28` | 2024-06-18 |
| `satomic-swap fix/htlc-correctness (as of 2026-10-28)` | branch tip of the same sibling public Solana swap-program repository, not of the historical record; a rewritten swap program with a checked-in interface description, a deployment document and a devnet deployment record; the program crate declares the MIT license in its package metadata (the repository root carries no license file at this state); row added 2026-11-15 by the specification author, passed the KDF Dirty Gate with chapter 40 §40.6B on 2026-11-15 | `777539908b3593676e234dac245dd4bbd5edf8da` | 2026-10-28 |
| `librustzcash k-1.4.2` | release tag (lightweight) of the **sibling public Zcash library repository** (`KomodoPlatform/librustzcash`), not of the historical record; the fork of the public Zcash Rust libraries that the rows `v2.6.0-beta` and `v3.0.0-beta` pin for their shielded-coin dependencies (its proofs library is version 0.5.0 at this tag); its crates declare `MIT OR Apache-2.0` in their package metadata; row added 2026-11-15 by the specification author, passed the KDF Dirty Gate with chapter 39 §39.6.6 on 2026-11-15 | `4e030a0f44cc17f100bf5f019563be25c5b8755f` | 2025-01-28 |
| `lr-swap-wip-3 (as of 2025-12-03)` | branch tip (an unmerged development branch; not an ancestor of the `dev (as of 2026-03-27)` or `main (as of 2026-10-07)` rows and contained in no release tag; row added 2026-11-22 by the specification author, read only for the `MM2.db` migration step list of chapter 44 §44.9A, passed the KDF Dirty Gate with that section on 2026-11-22) | `94c238142b7c8dfa4e262f6ab6ca23bff7934f6c` | 2025-12-03 |
| `tpu-status (as of 2026-01-08)` | branch tip (an unmerged development branch; not an ancestor of the `dev (as of 2026-03-27)` or `main (as of 2026-10-07)` rows and contained in no release tag; row added 2026-11-22 by the specification author, read only for the `MM2.db` migration step list of chapter 44 §44.9A, passed the KDF Dirty Gate with that section on 2026-11-22) | `dd65d4628c6101e5ee55d297dd0cc3c259a5dc10` | 2026-01-08 |
| `coins solana-integration (as of 2026-11-30)` | branch tip of the **sibling public coins-registry repository** (`GLEECBTC/coins`), not of the historical record; a descendant of the row `coins solana-integration (as of 2026-11-08)`; the same four Solana registry entries, the devnet pair now marked tradable, the integration document and fixtures removed; no license file, so its text is treated as reference-side material; row added 2026-12-26 by the specification author for chapter 40 §40.6E, passed the KDF Dirty Gate with that section on 2026-12-26 | `9d3c6bdcd4cd2f594f68c1c76cc1955101e5bb42` | 2026-11-30 |
| `coins master (as of 2026-12-24)` | branch tip of the same **sibling public coins-registry repository**, not of the historical record; contains the row `coins solana-integration (as of 2026-11-30)` (merged into this branch on 2026-11-30), so the public coins file carries the four Solana entries; no license file (the root holds a read-me only), so its text is treated as reference-side material; row added 2026-12-26 by the specification author for chapter 40 §40.6E, passed the KDF Dirty Gate with that section on 2026-12-26 | `59612867d3bf1cd88e3412b9bc2528711fdb1f8b` | 2026-12-24 |

The `v1.0.0-beta` to `v1.0.7-beta`, `v1.1.0` and `v1.0.1172` rows were
added on 2026-10-25 under the author duty above. The other `v1.0.N`
release tags of the older lineage are not tabled; their identifiers
have not been collected. Rows are added as states are read, under the
author duty above.

## 2.16 Tests

This chapter binds an anchor; it has no test surface of its own.
The chapter-bound verification discipline that the anchor is
correctly stated is carried by V1–V3 of §2.18.

## 2.17 Deferred Work

**D1.** A chapter-bound mechanical verification harness that
re-derives the bound workspace-member registry of R4, the bound
patched-dependency registry of R5, and the bound module layout of
§2.8 from the anchor commit is deferred to chapter 30 D1 (the
audit-tooling-gap binding).

## 2.18 Baseline Verifications

**V1.** The chapter-bound anchor commit identifier MUST be
confirmed to exist on the historical record the source tree
descends from, and MUST be confirmed to carry the chapter-bound
anchor date.

**V2.** The chapter-bound workspace-member registry of R4 MUST be
confirmed against the chapter-bound root manifest of R2 at the
anchor: the chapter-bound 33-member count, the chapter-bound
member names, and the chapter-bound functional-area groupings of
R4 MUST all match.

**V3.** The chapter-bound license-materials directory `LEGAL/` of
R9 MUST be confirmed to carry the chapter-bound files and the
chapter-bound license-statement text at the anchor.

**V4.** Every row of the reference-state table of R13 MUST be
confirmed, by read-only inspection of the historical record's
reference metadata, to name a commit that exists on that record and
carries the row's date; a tag row MUST be confirmed to name the
commit the tag resolves to, with an annotated tag's own object
identifier recorded in the kind column and not in the commit
column; a branch-tip row MUST be confirmed to name the commit the
branch pointed at on the row's date; a pull-request row MUST be
confirmed to name the merge commit, not a pre-merge revision. The
inspection reads names, identifiers and dates only, and no content
of any post-anchor commit.

## 2.19 External References

- The GNU General Public License version 2 of June 1991 (Free
  Software Foundation, Inc.). The full text is reproduced at the
  anchor as the chapter-02-bound `LEGAL/COPYING` file.
- The chapter-bound Komodo Platform sibling-repository for the
  asset list referenced by the anchor read-me (chapter 01 R14
  sibling-allowlist citation).
- The Rust toolchain nightly channel of 2022-02-01
  (`nightly-2022-02-01`), pinned at the anchor by the chapter-
  bound `rust-toolchain.toml` of R3.
- The chapter-bound Cargo feature-resolver version two
  documentation page, and the chapter-bound `resolver = "2"`
  selection in the root manifest of R2.

## 2.20 Provenance Footer

- *Inputs:* the baseline workspace at the pinned baseline-revision
  commit of R1; chapter 01 (the methodology this chapter is shaped
  by, the chapter-01 R15 baseline-citation rule, the chapter-01
  R1–R5 permitted-input classes the chapter consumes); chapter 30
  (the audit-tooling-gap this chapter's D1 hands off to); the
  chapter-bound anchor read-me, the chapter-bound anchor root
  manifest, the chapter-bound license-materials directory of R9 —
  all consulted directly at the chapter-bound anchor commit per
  R1. For §2.15A and V4: the reference metadata of the historical
  record — tag names, branch names, commit identifiers and commit
  dates — read by read-only inspection of a clone's references and
  verified complete against the live remote on 2026-10-24; chapter
  01 §1.5 and §1.7 as amended 2026-10-25, which carve the table out
  of the identifier-hygiene constraint.
- *Permitted-input classes used:* the baseline itself
  (chapter 01 R1); for the table of §2.15A, public facts about a
  publicly reachable repository of the kind chapter 01 R6 admits
  (names, identifiers and dates only).
- *Sibling-allowlist consultations:* the chapter-bound Komodo
  Platform sibling-repository asset-list citation of §2.19; the
  chapter-bound sibling-allowlist clone of the public backtrace
  repository cited by R5.
- *Forbidden corpus:* not consulted. The table of §2.15A records
  reference metadata of the historical record — names, commit
  identifiers and dates — which chapter 01 §1.7 as amended
  2026-10-25 treats as locators that disclose nothing non-public
  and carry no expression; no code, comment, documentation, commit
  message or request-discussion thread of any post-anchor commit
  entered this chapter, so no R8–R10 input was taken and R38
  required no clearance.
