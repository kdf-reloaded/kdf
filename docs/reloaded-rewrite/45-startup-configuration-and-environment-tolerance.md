# Chapter 45 — Startup Configuration and Environment Tolerance

**Status:** driving-spec.

> **One-sentence claim:** the daemon shall remain launch-interchangeable with
> GLEEC-era / upstream nodes by treating unset, empty, and unexpected-type
> configuration fields and environment variables the way upstream does —
> starting in a tolerant default mode (including a no-signing-identity
> *no-login* mode when no passphrase is supplied) rather than aborting at
> startup.

This chapter binds the **startup-time tolerance contract**: what the daemon
must DO when a runtime-configuration field or a launch environment variable is
absent, empty, or carries a value of an unexpected type. It complements
[Chapter 02](02-baseline-state.md) §2.11 (the bound configuration surface),
[Chapter 06](06-network-id-seed-node.md) (network-id and seed-node accessors),
[Chapter 07](07-wallet-lifecycle-and-key-export.md) (the named-wallet startup
handshake), and [Chapter 43](43-daemon-rpc-dispatcher-and-misc-maintenance.md)
(RPC authentication and the `rpc_password` strength policy). It does not
redefine those surfaces; it binds the *unset / empty / unexpected* boundary
behaviour for launch success, and resolves it toward upstream compatibility.

> **Binding scope.** Configuration field names, environment-variable names,
> default values, file-name defaults, and start-versus-refuse semantics are
> dictated interoperability facts (a public config/launch contract authored by
> operators and by GUI frontends that drive the daemon) and are normative here.
> Private helper names, accessor decomposition, diagnostic text, and module
> layout are non-normative and are intentionally omitted.

> **Status note (2026-11-18; Spec Reader round 0.5.0-12; passed the KDF
> Dirty Gate on 2026-11-18, measure 0.03).** §45.3A is new. It lists which coin-entry keys tell the
> reference about the byte format of a UTXO coin's headers and transactions,
> and how a Kerrigan (`KRGN`) entry can and cannot use them, at the released
> rows and at the newest upstream state that knows the chain. No sentence of
> this chapter is changed.

## 45.1 Executive Summary

A graphical wallet, an integration harness, or an operator launches the binary
with only environment variables set (for example a coins-list path pointing at
a temporary file) plus a minimal runtime configuration, and expects the daemon
to start. Upstream and the public KomodoPlatform documentation do **not**
require a `passphrase`: a node may start with no signing identity at all
(*no-login* mode), deriving identity instead from a named wallet, from a
hardware wallet, or from a plaintext passphrase only when one is supplied.

The motivating defect this chapter closes is a launch-time refusal: the active
reloaded tree aborts startup when no `passphrase` is present and no
hardware-wallet identity is configured. That refusal is an unintended
divergence — it makes the binary non-interchangeable with upstream for launch
purposes and breaks GUI wallets that drive the daemon in no-login mode. This
chapter binds the tolerant, upstream-compatible behaviour: a missing passphrase
is a supported *no-login* start, not a fatal condition.

The chapter generalises the same discipline across the launch-relevant
configuration fields and environment variables: each unset/empty/unexpected
input maps to a bound outcome — a documented default, a documented degraded
mode, or (only where the daemon genuinely cannot proceed) a clean refusal — and
no launch input may be able to *panic* the process.

## 45.2 Scope and Cross-References

R45.2.1 This chapter binds startup-time behaviour only: the window from process
launch through the point at which the RPC surface begins serving. Runtime
reconfiguration is out of scope.

R45.2.2 Identity/wallet resolution detail for the named-wallet path
(`wallet_name` / `wallet_password`) is bound by Chapter 07 and is referenced,
not redefined, here. This chapter binds only the *passphrase-absent* identity
outcome and how it composes with the Chapter 07 handshake.

R45.2.3 RPC authentication and the `rpc_password` strength policy are bound by
Chapter 43 and are referenced, not redefined, here.

R45.2.4 Network-id and seed-node accessor semantics are bound by Chapter 06 and
are referenced, not redefined, here.

## 45.3 Configuration and Coins-List Resolution

R45.3.1 **Configuration source precedence.** The runtime configuration is a
single JSON document resolved in this order: (a) a JSON configuration supplied
directly as the process's first command-line argument, when present; otherwise
(b) the contents of the configuration file named by the `MM_CONF_PATH`
environment variable. When `MM_CONF_PATH` is unset, the bound default
configuration file name is `MM2.json`.

R45.3.2 When neither a command-line configuration nor a readable, non-empty
configuration file is available, the daemon shall refuse to start with a
configuration error. A configuration document that is present but is not valid
JSON shall likewise be refused. These are the only two genuinely
unrecoverable configuration-source conditions.

R45.3.3 The canonical configuration-path environment variable is `MM_CONF_PATH`.
No `MM2_CONF_PATH` alias is part of the contract; implementations shall not
introduce one as a silent synonym.

R45.3.4 **Coins-list resolution.** When the configuration document carries a
non-null inline `coins` array, that array is the coins list. When the inline
`coins` field is absent or null, the coins list shall be loaded from the file
named by the `MM_COINS_PATH` environment variable. When `MM_COINS_PATH` is
unset, the bound default coins file name is `coins`.

R45.3.5 When the inline `coins` field is absent **and** the resolved coins file
is absent or empty, the daemon shall refuse to start with a configuration
error. A coins file that is present but is not valid JSON shall likewise be
refused.

R45.3.6 An environment variable that selects a file path (R45.3.1, R45.3.4) but
is set to an empty string shall be treated as equivalent to a *missing* file at
that slot: the empty value selects neither a usable path nor the built-in
default, so the corresponding "file absent" rule applies.

> **Dirty-side derivation record (sanitized).** R45.3.7 and T45.9 were
> authored by the KDF Spec Reader under
> the chapter-01 two-team workflow (§1.4A), from the GLEEC KDF public release
> designations `v3.0.0-beta` (reference) and `v2.6.0-beta` (legacy
> cross-check), which agree. They carry only the externally observable
> tolerance of a coins-list entry towards keys the reader does not recognise.
>
> **Clearance (chapter 01 T1, R40).** That material -- R45.3.7 and T45.9 --
> **passed the KDF Dirty Gate** on 2026-10-24: PASS, discretionary-expression
> measure 0.01, finding list empty, and accordingly no remedy class for any
> line or for the candidate as a whole. Its clearance is therefore *complete*
> and not pending, and R40 withholds nothing in it. One limit of that pass
> belongs here and not only in the footer: the comparison reached material at
> the `v3.0.0-beta` designation only, so the agreement between the two
> designations that the record above asserts **is not attested by the
> clearance** and rests on the derivation record alone. The extent, method and
> measure of the pass are recorded once, in the *Dirty Gate clearance* item of
> §45.12, and are not restated here.

R45.3.7 **An unrecognised key in a coins-list entry is tolerated.** A coin
entry in the resolved coins list is a loosely-typed JSON object from which each
consumer reads the keys it needs by name. An entry carrying a **top-level key
no consumer recognises** shall be accepted: the daemon shall start, the coin
shall remain activatable, and the unknown key shall neither refuse the launch
nor refuse the coin's activation. Specifically:

- the key is **silently ignored**. No rejection, and no warning or diagnostic
  is emitted for it -- the daemon has no inventory of permitted coin-entry keys
  against which to notice one, so an unknown key is indistinguishable from a
  key belonging to a consumer that is not active in this build;
- the same tolerance holds for an unrecognised member *inside* a recognised
  nested object (for instance the per-coin gas-limit blocks of
  [Chapter 57](57-evm-fee-inputs.md) R57.5.1);
- the tolerance is a property of the reader, not of a version check. It
  therefore holds for **older** nodes reading a **newer** shared coins file:
  publishing a new top-level coin-entry key into the shared public coins file
  cannot break a node that predates the key. This is the interoperability fact
  the rule exists to record, because the shared coins file is consumed by nodes
  of many versions at once;
- what *is* rejected is a **recognised** key whose value fails to convert to
  the type that key's consumer expects. That is a per-coin activation error
  naming the key (R45.5.1's "unexpected type" column, and R57.5.1 for the
  gas-limit case), not a launch refusal, and it is unaffected by this rule;
- two keys are nonetheless load-bearing for startup and are **not** covered by
  this tolerance, because a consumer does read them for every entry: the
  entry's ticker key, and the order-book alias key that the order-matching
  subsystem reads across the whole list at startup. An entry whose ticker key
  is absent or not a string, or whose alias key is present but not a string,
  fails that whole-list read and refuses the launch with a clean configuration
  error (R45.3.5's class). A coins file is therefore tolerant of *extra* keys
  and intolerant of a *malformed* ticker or alias.

Reloaded shall preserve this tolerance exactly. A typed coins-entry schema
introduced under D45.1 shall be permissive about unknown members by
construction; making it strict would be a silent compatibility break against
every shared coins file that is newer than the binary reading it.

## 45.3A Coin-entry keys that describe a UTXO coin's byte formats

> **Clearance (chapter 01 R40) — passed the KDF Dirty Gate on 2026-11-18,
> measure 0.03 (attestation in §45.12).**
> This section was written on 2026-11-18 by the KDF Spec Reader (Spec Reader
> round 0.5.0-12)
> under the two-team procedure of chapter 01 §1.4A, from the reference lineage
> at the rows `v2.6.0-beta`, `v3.0.0-beta`, `main (as of 2026-10-07)` and
> `add-krgn-chain-variant (as of 2026-04-18)` of chapter 02 §2.15A (read
> read-only), the public coins file, the Kerrigan entry of the coins-registry
> pull request "list Kerrigan (KRGN)" (cited under chapter 01 R14:
> repository `GLEECBTC/coins`, pull-request head
> `9b1f85d43ecb9897a4a7f5306d1f808db7ab49a9`, the pull request's only commit and so
> the earliest one containing the entry; open), and this
> repository's chapters. It edits no sentence of this chapter. Numbering:
> R45.3A.1 -- R45.3A.4.

**R45.3A.1** *The keys, at the released rows.* The rows `v2.6.0-beta`,
`v3.0.0-beta` and `main (as of 2026-10-07)` agree. The coin-entry keys that
tell the reference how a UTXO coin's headers or transactions are laid out
or signed are these, and each is bound where named:

| Key | What it selects | Bound in |
| --- | --- | --- |
| `protocol.chain_variant` | the header family, from a closed set of eight values | chapter 37 R37.5.1 |
| `txversion`, `overwintered`, `version_group_id`, `consensus_branch_id` | the version and layout of the transactions the coin builds, and the Zcash-family digest | chapter 39 R39.11.4V.2 |
| `isPoS`, `isPoSV` | the time field of proof-of-stake transactions the coin builds; reading does not depend on them | chapter 38 §38.6.1 (which names `isPoS` only) |
| `signature_version`, `fork_id` | the signature-hash algorithm and its sighash byte | chapter 58 §58.2 |

Reloaded adds keys of its own that the reference ignores (R45.3.7), among them
`header_layout` (chapter 37 R37.5.9) and `sighash_suffix` (chapter 61).

Two further keys shape header use without describing a layout:
`mtp_block_count` sets the size of the median-time-past window (chapter 37
R37.6.2), and `spv_conf` / `enable_spv_proof` switch the proof machinery on
(chapter 37 §37.1, R37.6.1). A few format behaviors are tied to the ticker
itself rather than to a key; Komodo's lock-time (chapter 37, the note under
R37.6.2) is one. No key describes a Dash-layout special transaction: the
reference reads those for every coin without a setting (chapter 38 §38.6.10).
No key describes an algorithm-dependent header layout, a header size or a
block identity hash.

**R45.3A.2** *A Kerrigan entry at the released rows.* The proposed entry is
protocol `UTXO` with addresses, fees, confirmations, block time, message prefix
and derivation path, and none of the keys of R45.3A.1. Nothing in that set can
describe the chain's headers:

- without `chain_variant`, the list read of the median fails in nearly every
  window (chapter 37 R37.5.11.5);
- `"BTC"` turns the failure into a silently wrong median;
- every other existing value misreads the headers the same way.

The transaction side needs no key, because the special transactions are read
by version (chapter 38 R38.6.10.2). With no `txversion`, the coin's own
transactions are built as version 1, type 0.

**R45.3A.3** *A new value of a recognized key is not tolerated.* R45.3.7
tolerates an unrecognized key, and that is all it tolerates.
`chain_variant` is a recognized key, so an entry that names a value outside the
reference's set (`"KRGN"`, for instance) refuses the activation of that coin.
The launch still succeeds, but the coin cannot be activated, at every released
row and in Reloaded (chapter 37 R37.5.1). A shared registry entry that names
`"KRGN"` would therefore take the coin away from every released reference
node, and from Reloaded unless D37.5.11.1 (d) is chosen. A Reloaded-only
`header_layout` value (chapter 37 R37.5.9) does not have that effect: the
reference ignores the unknown key (R45.3.7).

**R45.3A.4** *The newest upstream state.* `add-krgn-chain-variant (as of
2026-04-18)` adds the one value `"KRGN"` to the accepted `chain_variant` set
(chapter 37 R37.5.11.8). It adds no key and changes no transaction-format key.
The proposed registry entry does not name the value, so that state too reads
the entry under the default family.

## 45.4 Identity Resolution and Passphrase Tolerance

R45.4.1 **No-login mode is a supported start.** When no signing identity is
configured — that is, when `passphrase` is absent/null, no `wallet_name` is
configured, and no hardware-wallet identity is configured — the daemon shall
start normally in *no-login* mode: it initialises no signing-key context and
exposes the identity-free portion of its surface (for example public discovery
and orderbook-viewing functionality). A missing passphrase in this state is
**not** a fatal condition and shall not refuse the launch.

R45.4.2 **Plaintext passphrase.** When `passphrase` is present as a string and
no `wallet_name` is configured, the daemon shall derive its signing identity
directly from that passphrase (single-key by default, or a hierarchical-
deterministic identity when HD mode is enabled in the configuration). The
plaintext passphrase is not persisted in this legacy path.

R45.4.3 **Encrypted-passphrase object.** When `passphrase` is present as an
encrypted-data object (rather than a plaintext string), it shall be accepted
only in conjunction with a configured `wallet_name`, because storing and
verifying an encrypted passphrase requires a named-wallet slot (Chapter 07).
An encrypted-passphrase object supplied **without** a `wallet_name` shall be
refused as a configuration error.

R45.4.4 **Named-wallet path.** When `wallet_name` is configured, identity
resolution follows the Chapter 07 startup handshake (which requires a
`wallet_password`, may load an existing stored mnemonic, and may generate or
encrypt-and-persist one). The passphrase-present and passphrase-absent
sub-cases of that path are bound by Chapter 07; this chapter only requires that
the *passphrase-absent + wallet_name configured* combination is handled by that
handshake and is not short-circuited into a launch refusal by a passphrase
presence check.

R45.4.5 **Unexpected passphrase type.** A `passphrase` value that is neither a
string nor a valid encrypted-data object (for example a number, boolean, or
array) is a configuration type error and shall refuse the launch. The refusal
shall be a clean configuration error, never a panic.

R45.4.6 **Empty-string passphrase.** An empty-string `passphrase` is a *present*
(non-null) value and is routed to identity derivation (R45.4.2 / R45.4.4), not
to no-login mode. Whether an empty seed is itself acceptable is governed by the
identity-derivation layer (Chapters 05/07) and is out of scope here; this
chapter binds only that an empty string does not select no-login mode.

R45.4.7 **Hardware-wallet identity.** A configured hardware-wallet identity is
an alternative signing-identity source that, like a passphrase, satisfies the
"identity present" condition. Its presence shall not be required for a
successful launch, and its absence shall not by itself refuse a launch
(R45.4.1).

R45.4.8 **HD-mode identity selection (single source of truth).** The
configuration field `enable_hd` is a boolean that selects, for *every* path
that initialises a passphrase-derived signing identity — the plaintext-
passphrase path of R45.4.2 **and** the named-wallet path of R45.4.4 /
Chapter 07 — which key-pair policy the resolved seed is bound to. It shall be
parsed as a JSON boolean defaulting to `false` when absent, null, or of any
non-boolean type (the same truthy convention as `allow_weak_password`). When
`enable_hd` is truthy the resolved plaintext seed MUST initialise a **global-HD
account** context (the BIP-39 / BIP-32 hierarchical-deterministic identity of
Chapter 05); otherwise it MUST initialise the baseline **Iguana** single-key
context. This requirement is the single normative source that discharges the
"or a global-HD account when HD mode is enabled" clause of Chapter 07 R28 and
the parenthetical of R45.4.2: the selection MUST be applied at the **one**
startup identity-initialisation site that consumes the resolved seed, so that
no resolved-seed path (legacy plaintext, generate-and-persist, re-login load-
and-use, first-save, confirm, or import-and-save) can silently fall back to the
Iguana policy while HD mode is configured. An acceptance test MUST assert both
directions: a truthy `enable_hd` yields a global-HD key-pair policy (such that
HD-only operations — e.g. deriving an additional account/address — are
available), and an absent or `false` `enable_hd` yields the Iguana policy.

## 45.5 Per-Field Startup Tolerance

R45.5.1 The following launch-relevant configuration fields are bound to the
listed unset / empty / unexpected-value behaviour. "Tolerated" means the daemon
starts; "refuse" means the daemon declines to start with a clean configuration
error (never a panic).

| Field | Absent / null | Empty or unexpected type | Bound default / outcome |
| --- | --- | --- | --- |
| `passphrase` | Tolerated → no-login (R45.4.1) | Empty string → derivation (R45.4.6); wrong type → refuse (R45.4.5) | No signing identity unless supplied |
| `coins` (inline) | Falls back to coins file (R45.3.4) | Malformed → refuse (R45.3.5) | Loaded from coins file |
| `rpc_password` | See R45.5.2 / Chapter 43 | Empty treated as unset for auth purposes | Protected RPCs stay gated |
| `netid` | Tolerated → default network id `0` | Non-integer → default `0`; out-of-range → refuse (R45.5.3) | `0` |
| `seednodes` | Tolerated → empty seed set | Non-array → treated as empty | Empty list; feeds `disable_p2p` default |
| `disable_p2p` | Tolerated → derived default (R45.5.4) | Non-boolean → treated as unset | Derived from seednodes/bootstrap/in-memory presence |
| `i_am_seed` | Tolerated → `false` | Non-boolean → `false` | `false` |
| `gui` | Tolerated → unset metadata | Any value used only as metadata | No effect on launch success |
| `dbdir` | Tolerated → default data directory | Unwritable/uncreatable → refuse (R45.5.5) | Built-in default data directory |
| `rpcip` | Tolerated → loopback default | — | `127.0.0.1` |
| `rpcport` | Tolerated → default port | `0` → bind any free port; `<1024` non-zero → refuse; `>65535` → refuse; numeric string accepted | `7783` |
| `allow_weak_password` | Tolerated → `false` | Non-boolean → `false` | `false` |
| `enable_hd` | Tolerated → `false` (Iguana single-key identity) | Non-boolean → `false` | `false`; truthy selects the global-HD identity (R45.4.8) |
| `malloc_arena_max` *(Reloaded-original, §45.6A)* | Tolerated → limit `2` | Not a whole number from `0` to `2147483647` → warning and limit `2` (R45.6A.4) | `2`; `0` leaves the allocator's own default |

> **Pointer (2026-12-15, Reloaded-original).** The top-level keys
> `node_hold_start_s` and `node_hold_cap_s` are bound by
> [chapter 64](64-node-health.md) R64.5: absent or `null` gives the default, and
> a value outside its bounds refuses the launch with a clean configuration
> error (R45.7.1).

R45.5.2 **`rpc_password` absence/empty.** An absent or empty `rpc_password`
shall not silently grant unauthenticated access to protected methods: protected
RPCs remain gated (Chapter 43 R43.3.1). Any derivation of a default password
from the passphrase, and the startup strength-policy validation, are governed
by Chapter 43; in no-login mode (no passphrase) there is no passphrase to
derive from, and the node still starts with only its identity-free surface
reachable. (Chapter 43 §43.3 records a code-quality finding on a shipped
gap in this floor for the *absent*-`rpc_password` case specifically; the
binding requirement in this paragraph is unchanged.)

R45.5.3 **`netid` range.** An absent, empty, or non-integer `netid` resolves to
the default network id `0`. A `netid` value that exceeds the unsigned 16-bit
range is a configuration error and shall refuse the launch with a clean error.

R45.5.4 **`disable_p2p` default.** When `disable_p2p` is absent (or not a
boolean), its effective value is derived from whether the node is a bootstrap
node, whether any `seednodes` are configured, and whether an in-memory P2P
transport is selected. An explicit boolean value is honoured as given.

R45.5.5 **`dbdir` writability.** When `dbdir` is absent, the bound default data
directory is used. Whichever directory is selected MUST be creatable and
writable; if it cannot be created or written, the daemon shall refuse to start
with a clean filesystem error.

R45.5.6 **Networking-bootstrap inputs are not launch gates.** Absence of
`seednodes` (or of a reachable seed) affects the node's ability to *join* the
peer mesh at runtime but shall not by itself refuse the launch. A node may
start with an empty seed set.

## 45.6 Environment-Variable Tolerance

R45.6.1 `MM_CONF_PATH` — selects the configuration file path. Unset → the
default file name `MM2.json` (R45.3.1). Empty → treated as a missing
configuration file (R45.3.6).

R45.6.2 `MM_COINS_PATH` — selects the coins-list file path. Unset → the default
file name `coins` (R45.3.4). Empty → treated as a missing coins file
(R45.3.6).

R45.6.3 `MM_LOG` — selects an optional log-file destination. Unset → file
logging is not enabled and the daemon logs to its default sink. When set, the
value is expected to name a file ending in the `.log` suffix; a value that does
not end in `.log`, or that names a path that cannot be opened, shall disable
file logging and allow startup to continue. An invalid `MM_LOG` value shall
never refuse the launch.

R45.6.4 `RUST_LOG` — selects the log-level filter. Unset or empty → the
daemon's built-in default log level. An unparsable filter value shall degrade
to the default log level and shall never refuse or panic the launch.

R45.6.5 No environment variable bound in this chapter is *required* for a
successful launch; each has a bound default or a bound degraded mode.

R45.6.6 *Startup path report (KDF Reloaded original addition; operator
diagnostics).* After the logger is initialized, startup shall report at INFO
level, as absolute paths (relative paths resolved against the working directory
without symlink resolution; the path as given if resolution fails):

- the source of the runtime configuration: the command-line argument, or the
  configuration file with whether it was selected via `MM_CONF_PATH` or by the
  default name; a host-supplied configuration (library entry point) is reported
  as such;
- the source of the coins list: inline in the configuration (noting an
  `MM_COINS_PATH` that is set but therefore ignored), or the coins file with
  whether it was selected via `MM_COINS_PATH` or by the default name;
- the log file named by a usable `MM_LOG` value (R45.6.3);
- the database root and the per-identity database directory;
- the optional file the configuration references, when configured: the
  named-wallet record file actually read (canonical or legacy). The report
  names **no** `wss_certs` file: the paths of the certificate and private-key
  files are not logged by it (the errors that report a bad file name the path
  as before).

The report names paths and source kinds only; it shall never include the
contents of any file, the command-line configuration text, or any configuration
value. Producing the report shall never fail or panic the launch (R45.7.1). The
log text is operator-facing and non-normative: it carries no wire or
compatibility obligation.

R45.6.7 *Version line (KDF Reloaded original addition; operator
diagnostics).* The daemon shall state its version in the form
`KDF-Reloaded DeFi Framework <crate version> (<short commit hash>) DT <build
datetime>` in the startup banner log line, which is also the output of the
`--version` and `version` command-line arguments, and in the form
`Version: <crate version> (<short commit hash>) DT <build datetime>` in the
second startup log line. The crate version is the version of the released binary
crate (`mm2_bin_lib`) as built, not that of an internal library crate (a
pre-release suffix is shown as it is). The short commit hash and the
build datetime are the same values as before; a build without Git information
shows its hash value as it does today. This requirement changes nothing else
that carries the hash: the result of the `version` RPC method and the version
recorded in swap records stay the bare short hash. The log text is
operator-facing and non-normative: it carries no wire or compatibility
obligation.

> **Status note (2026-11-28; R45.6.7; Reloaded-original rule, no corpus input).**
> The version the daemon reports is `R<crate version>-<hash part>`, for
> example `R0.5.0-beta.1-6ea8598`. `R` marks KDF Reloaded and there is no
> operating-system part. The crate version is the one R45.6.7 names. The hash
> part is what the build used before as its whole version value: normally the
> short commit hash, `UNKNOWN` without Git information, or the form derived
> from an `MM_VERSION` file. This one string is the result of the `version` RPC
> method (whose shape, `result` and `datetime`, is unchanged), the version
> recorded in swap records, the answer to the peer version-statistics request
> and the version in the Electrum client name. The startup banner (also the
> `--version` and `version` output) reads `KDF-Reloaded DeFi Framework
> <version> DT <build datetime>` and the second startup line reads
> `Version: <version> DT <build datetime>`; the crate version and the hash part
> are not repeated separately. This replaces the two line forms of R45.6.7 and
> its sentence that the RPC result and swap records stay the bare short hash.
> Release names and Git tags are not affected. Records saved earlier keep the
> value they were saved with.

## 45.6A Memory Allocator Arena Limit (Reloaded-original)

> **Reloaded-original (2026-10-31, Decision BJ).** This section binds a
> startup setting that the compatibility contract of this chapter does not
> cover. It changes how the process asks the system's memory allocator for
> memory. It changes no order, swap, wallet or network behavior, and no value
> any peer or client can observe. The plan is
> [`docs/plans/malloc-arena-cap.md`](../plans/malloc-arena-cap.md).

**Why.** On Linux with the standard (glibc) allocator, every thread that
allocates memory can get an allocation area of its own, an *arena*. The
daemon runs several hundred threads on a many-core host (about 780 on a
256-core host) and about 30 on an 8-core host. Memory that a thread frees
inside its arena is often not reusable by the others and cannot always be
returned to the system. Under heavy order updating the memory held by the
process then grows although the data the daemon holds does not. Limiting the
number of arenas removes that growth (R45.6A.7).

R45.6A.1 **Platform.** The limit is applied only by the native daemon process
on Linux built against glibc. On every other platform (other operating systems,
other C libraries) and in the embedded-library launch path, in which the daemon
runs inside the process of a host application, the daemon neither sets a limit
nor logs a line about it.

R45.6A.2 **Moment.** The limit is applied once per process, after the
configuration has been read and before the daemon starts any of its worker
threads. A limit set later does not reduce arenas that exist already, so the
moment is part of the contract.

R45.6A.3 **Source and precedence.** The limit in effect is taken from the first
of these that applies:

1. *The environment.* If the environment variable `MALLOC_ARENA_MAX` is set to
   a non-empty value, the operator has chosen. The daemon makes no allocator
   call of its own, so the allocator's own reading of that variable applies, and
   the configuration key is ignored.
2. *The configuration key `malloc_arena_max`.* A whole number from `0` to
   `2147483647` selects that limit; `0` means "leave the allocator's own
   default" and the daemon makes no allocator call of its own.
3. *The default.* If the key is absent or `null`, the limit is `2`.

R45.6A.4 **Tolerance.** A `malloc_arena_max` value that is not a whole number in
the range of R45.6A.3 item 2 (a string, a boolean, a fraction, a negative
number, a number above `2147483647`, an array or an object) is treated as
invalid: the daemon logs a warning that names the key and states that the
default is used, and the limit in effect is `2`. If the allocator refuses the
limit, the daemon logs a warning that states the value it asked for, and goes on
with the allocator's own default. Neither case refuses or aborts the launch
(R45.7.1).

R45.6A.5 **Startup line.** On a platform where R45.6A.1 applies, the daemon
logs exactly one information-level line at launch that states the outcome in
plain words and names the source, one of: the limit in effect set from the
default; the limit in effect set from the configuration; the limit left to the
environment, with the value of `MALLOC_ARENA_MAX` as given; or no limit set
because the configuration key is `0`. An invalid key (R45.6A.4) is reported by
its warning, and the line then states the default.

R45.6A.6 **What it is not.** The limit is not a cap on the memory of the
process. It does not change how much data the daemon holds. A value of `1` or
`2` makes threads wait for each other more often when they allocate at the same
time; the default `2` is chosen from the measurements in R45.6A.7, which show no
slowdown in the order-update workload they covered. The effect on activation
and swap workloads under the default is not measured (D45.4).

R45.6A.7 **Measured basis (informative).** One maker with 480 orders on 16
pairs, each order updated once about every 6 seconds (about 80 updates per
second) for 40 minutes, the same binary each time:

| Setting | Arenas | Memory growth per minute (from minute 10) | Data held by the daemon |
|---|---|---|---|
| Allocator default, 256-core host | about 780 | about +1.2 MB | about 63 MB, flat from minute 20 |
| Allocator default, 8 cores | 36 | about +1.0 MB | about 55 MB, flat from minute 20 |
| `MALLOC_ARENA_MAX=2`, 256-core host | 2 | about −0.04 MB (flat) | about 61 MB, flat from minute 20 |

With the limit the update rate (81.8 against 81.3 updates per second) and the
processor use (22.3 % against 21.7 % of one core) were the same within noise.
Whether the growth without the limit levels off in a longer run was not
measured when this table was made; R45.6A.8 reports it.

R45.6A.8 **Measured basis after the first beta (informative).** The measurements deferred as D45.4 and D45.5 were run on
2026-11-03 with one binary, the key `malloc_arena_max` set to `0` as the arm without the limit. Plateau runs at about 20
order updates per second on the 8-core setting, 6.5 hours per arm: both arms levelled off by the pre-registered rule
(minutes 180–360, fixed-phase points: resident memory +0.004 ± 0.003 MB/min with the limit, +0.019 ± 0.009 without;
60–180 and 180–360 are reported separately in the plan). With the limit, resident memory was about 17 MB lower, entirely in
memory the allocator keeps after freeing it, with 2 arenas against 36–37. This is an observation of consecutive runs, not a
pre-registered comparison. The limit is therefore not shown to be necessary for a plateau at that load on 8 cores; it
removed the growth measured at about 80 updates per second on 256 cores (R45.6A.7). Rows a–c: no cost of the limit was
resolved on start-up and activation (a UTXO set, an EVM coin with tokens, a shielded coin), on eight swaps (three UTXO
pairs, one EVM cell; no shielded swap) or on the latency of the query methods and of `update_maker_order` while 100 orders
were updated at 20 per second; the default of `2` stands. The figures, the deviations from the registered procedure and the
runs not made are in `docs/plans/malloc-arena-cap.md`.

## 45.6B Hostname Resolution (Reloaded-original)

> **Reloaded-original (2026-11-02, maintainer decision).** This
> section binds one setting for every hostname the native daemon looks up when
> it opens an outgoing connection: seeds and other peers, coin servers and every
> HTTP(S) service. It changes no wire shape and no order, swap or wallet
> behavior. It changes which DNS servers learn the names the node connects to.
> The plan is
> [`docs/plans/p2p-dialing-and-discovery.md`](../plans/p2p-dialing-and-discovery.md),
> item P5.

**Why.** Every name the node looks up tells the DNS servers it asks which
seeds, coins and services the node uses. Before this section the node asked two
different resolvers: a fixed public resolver for the names of seeds (chapter
28, the reference note after R8c's rationale, item 4) and the operating
system's resolver for every other name. Neither was the operator's choice. This
section gives the operator one setting for all of them, with a default that
does not depend on the local network's resolver.

R45.6B.1 **Platform.** This section applies to the native daemon, including the
embedded-library launch path. A browser build leaves every lookup to the
browser and ignores the key.

R45.6B.2 **The key `dns_resolver`.** Its value selects the *mode*:

| Value | Mode |
|---|---|
| absent, `null` or `"google"` | **Google Public DNS**, the default: the servers `8.8.8.8`, `8.8.4.4`, `2001:4860:4860::8888` and `2001:4860:4860::8844`, port 53. |
| `"system"` | **The system resolver**: every name is looked up by the operating system's own name-lookup service, exactly as an application asks it, with no cache or added behavior of the node's own (R45.6B.4, R45.6B.5 do not apply). |
| a non-empty array of at most 8 strings | **Fixed servers**: only the listed DNS servers, preferred in the order given. Each string is `"<IPv4>"`, `"<IPv4>:<port>"`, `"<IPv6>"`, `"[<IPv6>]"` or `"[<IPv6>]:<port>"`; the port defaults to 53 and must be 1 to 65535. |

Any other value refuses the launch with a clean configuration error that names
the key, repeats the value and lists the accepted forms (R45.7.1). That includes
another string (the keywords are lowercase and exact), an empty array, an array
with more than 8 entries, an entry that is not a string or not an address in
one of the forms above (a hostname, for example), a port outside 1 to 65535, a
number, a boolean and an object. This is a deliberate exception to the
tolerance rule of §45.5: a resolver the operator did not choose would send every
name to servers the operator meant to avoid, so a mistyped value is refused,
never replaced by the default.

> **Status note (2026-12-13, Reloaded-original; maintainer decision of
> 2026-12-13).** The default of `dns_resolver` is the system resolver. This
> note amends R45.6B.2 and the statements listed in item (e). Their texts stay
> as written and are read with this note.
>
> (a) *The key.* An absent key and `null` select the system resolver.
> `"google"` selects Google Public DNS as before and is no longer the default.
> `"system"` and the array of fixed servers are unchanged. Every other value
> refuses the launch as before; the error lists `"system"` as the default
> among the accepted forms.
>
> (b) *A node that does not set the key.* Every name is looked up by the
> operating system's name-lookup service, with the resolver, the hosts file,
> the search domains, the cache and the waiting times the operating system is
> set up with. The queries of R45.6B.3, the node's cache (R45.6B.4) and its
> last known answers of up to 24 hours (R45.6B.5) do not apply. A name the
> system resolver cannot resolve fails the connection that needed it
> (R45.6B.6), and the node serves no earlier answer in its place. The names
> are learned by the resolver the operating system uses, which is usually the
> resolver of the local network or of a VPN, and not by Google Public DNS.
> A name that is an IP address needs no lookup, as before.
>
> (c) *Startup line (R45.6B.7).* The texts of the lines are unchanged. A node
> that does not set the key logs the line of the system resolver. The line
> that names Google Public DNS and points to `"system"` is logged for
> `"google"`.
>
> (d) *Failure line and metrics (R45.6B.6, R45.6B.10).* Unchanged. In the
> system mode `dns.stale_served.count` and `dns.last_known.entries` stay 0.
>
> (e) *Statements read with this note.*
> - *The "Why" paragraph above:* the default now is the resolver of the
>   computer, which depends on the local network. The operator still has one
>   setting for all names.
> - *R45.6B.12, third item:* Google Public DNS learns every name the node
>   looks up in the Google mode, which is no longer the default.
> - *R45.6B.13:* a node that does not set the key and is upgraded from a
>   release whose default was Google Public DNS uses the system resolver from
>   then on. Where the system resolver cannot resolve public names, such a
>   node resolves no name until `dns_resolver` is set to `"google"` or to a
>   reachable server. An operator who does not want the resolver of the local
>   network to learn the names sets `"google"` or fixed servers.
> - *T45.16:* absent and `null` → the system resolver; `"google"` → Google
>   Public DNS. The other rows are unchanged.
> - *T45.22, case 1:* it is the case of `"google"`. A node that does not set
>   the key behaves as in case 2.
> - *§45.11, the divergence note on name resolution:* with `dns_resolver`
>   absent, every name goes through the operating system's resolver, so coin
>   servers and services match the reference and seeds diverge. With
>   `"google"`, seeds match the reference and coin servers and services
>   diverge. No value reproduces the reference's mix, as before.
>
> *Why.* On a network that lets DNS queries through only to its own resolver,
> a node in the Google mode resolves no name (R45.6B.13): it reaches no seed
> that is given by name and no coin server. Some VPN services are such
> networks. Field reports of December 2026 came from users of a desktop wallet
> on a VPN; they were not reproduced here. A wallet application that writes
> the node's configuration itself leaves its user no way to set the key, so
> the default has to work on such a network. The system resolver is the one
> the other programs of the computer use: the node resolves names wherever
> they do. The price is stated in item (b): no cache and no last known
> answers of the node's own, and the local resolver learns the names.

> **Status note (2026-12-14, Reloaded-original; maintainer decision of
> 2026-12-14).** Lookups through the operating system's name-lookup service
> are bounded, shared and retried once. This note adds to R45.6B.2 and to
> item (b) of the status note of 2026-12-13. Their texts stay as written and
> are read with this note.
>
> (a) *Where it applies.* To every lookup the node makes through the
> operating system's name-lookup service: every lookup of the system mode,
> and the lookups of R45.6B.8 item 3. The Google and the fixed modes are
> unchanged.
>
> (b) *Bound.* At most 32 calls of the operating system's lookup service are
> in progress in the process at one time. A lookup that finds 32 in progress
> waits for its turn, in the order of arrival. A call stays in progress, and
> keeps its place among the 32, until the operating system has returned from
> it, also when no caller waits for its result any longer: the call cannot be
> stopped.
>
> (c) *One lookup per name.* While a lookup of a name waits for its turn or
> is in progress, a further lookup of the same name joins it and makes no
> call of its own. Two names are the same when they differ only in letter
> case or in a trailing dot. Every joined lookup receives the same outcome,
> the addresses or the failure, and applies its own port and its own address
> family to it. This is not a cache: when the lookup has ended, the next
> lookup of the name asks the operating system again.
>
> (d) *A caller that stops waiting.* It leaves the lookup, and the lookup
> goes on for the callers that remain. A lookup that no caller waits for any
> longer makes no further call: not the first one if its turn has not come,
> and not the second one of item (e).
>
> (e) *One retry.* When the operating system reports a temporary failure
> (the name could not be resolved now and may be resolved later), the node
> waits 1 second and asks once more. The lookup keeps its place among the 32
> during the wait and makes the second call in that place. The outcome of the
> second call is the outcome of the lookup. Every other failure, such as a
> name that does not exist or has no address, is not retried. A lookup that
> no caller waits for any longer (item (d)) gives its place up at once.
>
> (f) *How the temporary failure is known.* On Windows by the error code of
> the system (`WSATRY_AGAIN`). On the other systems the failure reaches the
> node as a text only, and the node compares it with the text that the
> system's own C library gives for the temporary failure (`EAI_AGAIN`). A
> failure the node cannot tell to be temporary is not retried, and the lookup
> fails as it did before this note.
>
> (g) *Time, failure line and metrics.* For its caller a lookup lasts from
> the moment it was asked to its outcome, the waiting for a turn and the
> retry included, and the caller's own time bound runs through all of it (for
> an Electrum server the bound of its connection attempt, chapter 38). The
> node adds no time bound of its own to a call: the waiting times of the
> operating system apply, as item (b) of the status note of 2026-12-13 says.
> Each lookup a caller asked for counts once in `dns.lookups.count`, whether
> it joined another and whether it was retried. `dns.failures.count` and the
> WARN line of R45.6B.6 count and report only the outcome a caller received,
> never a first call that the retry made good. The texts of the lines are
> unchanged.
>
> (h) *Statements read with this note.*
> - *R45.6B.2, the row of `"system"`, and item (b) of the status note of
>   2026-12-13:* the node still keeps no cache and no last known answer in
>   the system mode. The bound, the joined lookups and the one retry are
>   behavior of the node's own.
> - *R45.6B.6:* the connection's own logic still retries a failed lookup.
>   The retry of item (e) comes before it and is part of the one lookup.
>
> (i) *Tests.* None of them uses the operating system's resolver or the
> network: a stand-in takes the place of the operating system's call.
> - *T45.32, the bound (item (b)).* With a stand-in that records how many
>   calls are in progress, 360 lookups of distinct names started at once
>   never have more than 32 calls in progress, and all resolve. With a
>   stand-in that reports a temporary failure whenever more than 60 calls are
>   in progress, all 360 resolve. A call whose caller stopped waiting keeps
>   its place until the stand-in returns: with 32 such calls in progress, a
>   further lookup makes no call before one of them has returned.
> - *T45.33, one lookup per name (items (c) and (d)).* Lookups of one name
>   started at once, written in different letter case, with and without a
>   trailing dot, with different ports and address families, make one call;
>   each receives the addresses with its own port and of its own family. A
>   failure is received by all of them. A lookup after the end makes a second
>   call. When one of two callers stops waiting, the other still receives the
>   outcome. A lookup whose only caller stopped waiting before its turn makes
>   no call.
> - *T45.34, the retry (items (e) and (g)).* A temporary failure followed by
>   an answer: the lookup resolves after two calls, with the wait between
>   them, no failure is counted and no WARN line is logged. Two temporary
>   failures: the lookup fails after two calls, one failure is counted and
>   one WARN line is logged. A failure that is not temporary: one call, no
>   retry. During the wait the lookup keeps its place: with every place held
>   by a lookup in its wait, a further lookup makes no call before a wait has
>   ended. A lookup whose only caller stops waiting during the wait frees its
>   place and makes no second call.
> - *T45.35, the temporary failure (item (f)).* The failure that the
>   system's lookup reports as temporary is known as temporary; a name that
>   does not exist, a name without an address and an input/output error are
>   not.
> - *T45.36, lab.* A node without the key, in a network namespace whose only
>   DNS server takes 0.3 seconds for an answer and answers a refusal while
>   more than 150 queries are in work, activates 40 coins at once, each with
>   three servers given by name: every name is resolved. The same with a
>   limit of 60 queries in work: every name is resolved.
>
> *Why.* A field report of December 2026: a desktop wallet on a node with
> the system resolver as its default could not enable some coins. The node
> logged, in one second, that the system resolver could not resolve six
> server names, each with the system's text for a temporary failure. The
> cause on the reporter's computer was not established. It was reproduced
> here in this form: on one Linux host with the resolver of its local
> network, 360 lookups of distinct server names started at once failed for
> 221 names with that text; started at most 64 at a time, none failed with
> it. Before this note every connection attempt made its own call, and
> nothing bounded how many ran at once: a wallet that enables many coins at
> start made hundreds of calls at once, and several for a name that several
> coins list. The bound of 32 leaves a margin under the 64 that passed. The
> retry covers a failure that still comes through. A temporary failure can
> come back within milliseconds, and a place given up at once would go to the
> next waiting lookup, which would meet the same overloaded resolver: in a
> run against a DNS server that refuses queries above a limit, the lookups
> then failed one after another without waiting. So the lookup keeps its
> place for the second of the wait, and the node asks more slowly for as long
> as the resolver reports that it cannot keep up. A cache and last known
> answers in the system mode are not part of this note.

R45.6B.3 **Queries in the Google and fixed modes.** The node asks the servers
of its mode directly, over UDP, and repeats a query over TCP when the answer is
truncated. Each query waits up to 5 s for an answer, and a lookup as a whole
fails after at most 15 s. No other server is ever asked: there is no fallback
to the system resolver or to any other server, in any mode.
1. *Address families.* For a name with no family given (an HTTP(S) URL, an
   Electrum or lightwalletd server, a `/dns` address), the node uses the name's
   IPv4 addresses if it has any, and otherwise its IPv6 addresses. A `/dns4`
   address uses IPv4 only and a `/dns6` address IPv6 only.
2. *The local hosts file.* The operating system's hosts file (`/etc/hosts`,
   and its counterpart on Windows) is read when the resolver is installed
   (R45.6B.8). A name it lists is answered from it, without a query. A change
   to the file takes effect at the next start.
3. *Address literals and `localhost`.* A name that is an IP address needs no
   lookup, in any mode. In the Google and fixed modes, `localhost` and every
   name ending in `.localhost` resolve to the loopback addresses without a
   query, as RFC 6761 reserves them. Without this rule a hosts file that does
   not list `localhost` (the Windows default) would send it to the servers of
   the mode.
4. *Queries.* Each UDP query uses a random query ID and a fresh random source
   port, and an answer is accepted only for the question asked. A name is
   looked up as an absolute name: no search domain is appended.

R45.6B.4 **Cache (Google and fixed modes).** Answers are cached in memory for
at most 1,024 entries.
1. *Lifetimes.* An answer is kept for the lifetime its records carry, but at
   least 30 s and at most 1 hour. An answer that the name does not exist or has
   no address of the family asked for is kept at least 5 s and at most 5
   minutes.
2. *Never on disk.* Nothing about lookups is written to disk: a stored cache
   would reveal which coins the node runs. The cache starts empty at every
   start.

R45.6B.5 **Last known answer (Google and fixed modes).** For at most 1,024
names, the oldest dropped first, the node keeps the last successful answer in
memory.
1. *When it is used.* When a lookup fails because no server of the mode
   answered (no answer in time, connection refused, network unreachable) or
   because the server reported its own failure (a server failure or a refusal),
   and the name's last known answer expired at most 24 hours ago, the lookup
   returns that answer.
2. *When it is not.* Never when a server answered that the name does not exist
   or has no address. That answer is authoritative, not a glitch.
3. *Logging.* One WARN line per name per hour states that the last known
   answer is served for the name, and its age.
4. *What it is not.* It is not a fallback: no other resolver is asked.

R45.6B.6 **Failure.** A lookup that fails fails only the connection or request
that needed it. That connection's own logic retries it: the redial guards for
seeds (chapter 28 R27a), the peer-name record for peer exchange (chapter 28 R8c
item 7), the server rotation for Electrum (chapter 38 R38.6.4d), and the node
rotation for EVM and the other HTTP(S) families. A failed lookup never stops the
node or keeps it from starting. For each name, at most one WARN line per hour
says that the name could not be resolved, through which mode and why, and that
`dns_resolver` selects the resolver. The record of names logged holds at most
1,024 names.

R45.6B.7 **Startup line.** The daemon logs exactly one INFO line at launch that
names the mode:
- for the default, that the names of every seed, peer, coin server and service
  the node connects to are sent to Google Public DNS, and that `dns_resolver`
  set to `"system"` uses the operating system's resolver instead;
- for `"system"`, that the operating system's resolver is used;
- for fixed servers, the servers in order.

R45.6B.8 **One resolver per process, installed at start.**
1. *Moment.* The node's start-up reads the key and installs the resolver
   before it starts the peer-to-peer layer and before any coin activation or
   HTTP(S) request.
2. *Replacement.* A later node start in the same process (the embedded-library
   path stops a node and starts another) installs its own resolver, replacing
   the earlier one together with its cache and last known answers.
3. *A lookup before installation.* Inside the node this is a programming
   error, never a mode: a debug build fails an assertion, and a release build
   logs one ERROR line and looks the name up through the system resolver.
   Outside the node (unit tests and helper programs that never run the node's
   start-up), a lookup uses the system resolver.

R45.6B.9 **Where it applies.** In this release the resolver of the mode
answers:
1. *Peer-to-peer dials.* Every dial of a `/dns`, `/dns4` or `/dns6` address,
   by the node's own resolution layer under its TCP and WebSocket transports
   (chapter 28 R0b, R18). Every address a name resolves to is tried in turn
   until one connects. A WebSocket dial keeps the hostname for its TLS check.
   A `/dnsaddr` address is not supported: its dial fails with an error that
   says so. Configured seeds never produce one (chapter 28 R21), and peer
   exchange skips it (chapter 28 R8c).
2. *Peer-exchange names,* the lookups of chapter 28 R8c item 7.
3. *HTTP(S) requests* of the node's shared HTTP client and of the Tendermint
   RPC client: EVM nodes (chapter 35), Solana, Tendermint (chapter 36), UTXO
   native node RPC, the NFT providers, the coins-configuration fetch, the price
   sources of the simple market maker (chapter 42) and the other HTTP(S)
   services the node calls through that client.
4. *Electrum servers* over TCP and TLS (chapter 38 R38.6.4e item 1). TLS keeps
   the hostname for the server-name indication and the certificate check.
5. *lightwalletd servers* (chapter 39 R39.2.4). TLS keeps the hostname.

Sia, the WalletConnect relay, Lightning peer addresses and the statistics
method's address conversion still use the system resolver, whatever the key
says, until D45.6 is done.

R45.6B.10 **Metrics.** On an existing periodic tick, the node records four
gauges, each since the resolver was installed: `dns.lookups.count`,
`dns.failures.count`, `dns.stale_served.count` and `dns.last_known.entries`.

R45.6B.11 **One DNS library.** The node's hostname resolution uses one
maintained DNS library. The transport library's own DNS layer, and the
unmaintained resolver library it pulls in, are not built (chapter 28 R0b), and
the dependency policy bans them, so they cannot return unnoticed.

R45.6B.12 **Limits (informative).**
- Plain DNS on port 53 is visible to the networks it crosses, and they can
  block it. Encrypted DNS is deferred (D45.7).
- The names still appear in the TLS server-name indication and HTTP `Host`
  headers the node sends to the servers it connects to.
- In the default mode, Google Public DNS learns every name the node looks up.
- Seeds and servers given as IP addresses need no lookup in any mode.

R45.6B.13 **Upgrade note (informative).** Before this section, coin servers
and services were looked up through the operating system's resolver. On a
network that blocks Google Public DNS (some countries, many company networks,
captive portals), a node upgraded with the default can resolve no name, coin
servers included, until `dns_resolver` is set to `"system"` or to a reachable
server. The startup line (R45.6B.7) and the failure line (R45.6B.6) name the
key. Seeds were already resolved through Google Public DNS before this section.

## 45.6C Clock Check Against Time Servers (Reloaded-original)

> **Reloaded-original (2026-11-14, maintainer decision).** This section binds a
> check of the computer's clock against public time servers: at start, and
> repeated while the node runs. Like §45.6B it binds run-time behavior as well
> as the start. It changes no wire shape. A clock found wrong at start keeps
> the node, and so its running swaps, from starting (R45.6C.6); while the node
> runs, it never touches a running swap. The plan is [`docs/plans/startup-clock-check.md`](../plans/startup-clock-check.md).

**Why.** Swaps depend on the computer's clock: lock times, the deadlines of
each swap step and the started-at comparison of the version-2 swaps are
wall-clock times. Peers check each other's clocks (chapter 28 RP2), but that
check needs peers, and a disconnect does not tell the operator that the fault
is on this computer. This section measures the node's own clock against time
servers and stops the node, or its new swaps, while the clock is wrong.

R45.6C.1 **Platform.** This section applies to the native daemon, including
the embedded-library launch path. A browser build cannot send UDP: it behaves
as if the list of R45.6C.2 were empty, and ignores both keys.

R45.6C.2 **The key `ntp_servers`.** Its value selects the time servers:

| Value | Servers |
|---|---|
| absent or `null` | The default list: `0.pool.ntp.org`, `1.pool.ntp.org`, `2.pool.ntp.org` and `3.pool.ntp.org`, port 123. *Decided 2026-11-14, maintainer:* this list is the default, so the check is on unless configured off; the list is one constant in the implementation. |
| `[]` | None: the check is off (R45.6C.9). |
| a non-empty array of at most 8 strings | The listed servers. Each string is `"<host>"`, `"<host>:<port>"`, `"<IPv4>"`, `"<IPv4>:<port>"`, `"<IPv6>"`, `"[<IPv6>]"` or `"[<IPv6>]:<port>"`; the port defaults to 123 and must be 1 to 65535. |

Any other value refuses the launch with a clean configuration error that names
the key, repeats the value and lists the accepted forms: a string that is not
an array, an array with more than 8 entries, an entry that is empty, not a
string or has a port outside 1 to 65535, a number, a boolean and an object.
This is an unrecoverable launch input in the sense of R45.7.1. A mistyped list
would silently check against servers the operator did not choose, or not at
all, so it is refused, never replaced by the default.

R45.6C.3 **The key `ntp_required`.** A boolean, `false` when absent or `null`.
It decides what happens when no server answers a check (R45.6C.6, R45.6C.7).
Any other value refuses the launch with a clean configuration error that names
the key (R45.7.1). With the check off it has no effect.

R45.6C.4 **One check.**
1. *Queries.* The node asks every listed server at once, with one query each in
   the client mode of NTP version 4 (RFC 5905), as SNTP (RFC 4330) uses it, over
   UDP. A host name is looked up through the node's resolver (R45.6B), and the
   query goes to the first address the lookup returns. For each server, the
   lookup and the answer together get at most 5 s; a check therefore takes at
   most about 5 s.
2. *A valid answer.* An answer counts only when it comes from the address the
   query was sent to, is at least 48 bytes long, is in the server mode, carries
   in its originate field exactly the transmit time the query carried, has a
   non-zero transmit time, a stratum from 1 to 15 and a leap indicator other
   than "not synchronized". Anything else is no answer from that server.
3. *Offset.* From the query's send time and the answer's receive time on the
   local clock, and the server's receive and transmit times in the answer, the
   offset of the local clock is computed as in RFC 5905: half the sum of the
   two one-way differences. A positive offset means the local clock is behind.
4. *Median.* The check's offset is the median of the offsets of the valid
   answers; with an even number of answers, the mean of the two middle ones.
   One valid answer is enough.
5. *Result.* The check *passes* when the absolute median offset is at most the
   limit of R45.6C.5, *fails* when it is above it, and has *no answer* when no
   server gave a valid answer.

R45.6C.5 **The limit.** 10 seconds, a named constant, not a setting. It is
tighter than the peer-clock bound of chapter 28 RP2 and the started-at
comparison of the version-2 swaps, so a node that passes it also meets those.

R45.6C.6 **At start.**
1. *Moment.* The node's start-up reads both keys and runs one check after it
   installs the resolver (R45.6B.8) and before it opens the wallet, starts the
   peer-to-peer layer and resumes running swaps.
2. *A failed check* refuses the launch with a clean error and an orderly
   non-zero exit (R45.7.1). A node whose clock is that far off therefore does
   not resume its running swaps until the clock is right: with a clock known
   to be wrong, the node takes no swap decision at all. The error states the
   measured offset, whether the clock is ahead or behind, the limit and how
   many servers answered, and it says plainly that swaps in progress wait
   until the node starts with a correct clock and that setting the clock right
   is urgent, because the deadlines of those swaps keep running. *Decided
   2026-11-14, maintainer;* a start that resumes running swaps and refuses only
   new ones was considered and not chosen.
3. *No answer* with `ntp_required` `false`: one WARN line says that no time
   server answered, so the clock was not checked, and names both keys; the start
   goes on. With `ntp_required` `true`: the launch is refused as in item 2, with
   an error that says no time server answered.
4. *A passing check* logs one INFO line with the median offset and the number of
   answers.

R45.6C.7 **While the node runs.**
1. *When.* The node checks again one hour after the last check. A tick every
   60 s compares how far the wall clock and the monotonic clock moved since the
   previous tick; when they differ by more than the limit (the clock was set,
   or the computer slept), or the tick came more than 60 s late (the process was
   paused), the node checks at once. While new swaps are refused (item 2), it
   checks every 5 minutes instead of every hour. One check runs at a time.
2. *Refusal.* A failed check, or no answer with `ntp_required` `true`, starts
   the refusal: one ERROR line with the content of R45.6C.6 item 2, or the
   no-answer statement, and from then on new orders and swap starts are refused
   (R45.6C.8). A check during the refusal that fails again logs nothing new.
3. *No answer* with `ntp_required` `false` does not change the state: at most
   one WARN line per 24 hours says that no time server answered.
4. *End.* The first passing check ends the refusal and logs one INFO line that
   new orders and swaps are allowed again, with the median offset.

R45.6C.8 **What the refusal covers.** While the refusal of R45.6C.7 lasts, the
node refuses, with an error that states the measured offset and the limit, or
that no time server answered:
1. a new order through `buy`, `sell` or `setprice`, and through every path that
   creates an order the same way (the market-maker bot);
2. the start of a matched swap, on the maker side and on the taker side, before
   anything is sent or paid.

These are the places of the Electrum disagreement state (chapter 38 R38.6.4o
item 12). Running swaps, their recovery and refunds, withdrawals, balance and
history queries and order cancellation are never affected. A maker order that
stood on the book before the refusal stays there; a match against it is not
started while the refusal lasts.

R45.6C.9 **The check off.** With `ntp_servers` set to `[]`, and in a browser
build, the node sends no time query, the refusal of R45.6C.7 never begins, and
the start logs one INFO line that the clock check is off.

R45.6C.10 **Logs and privacy.** Servers are named by host and port only.
Each check sends one UDP packet to each listed server; with the default list
the NTP pool learns the node's address and that it runs, at most about once an
hour and once per pause.

R45.6C.11 **One state per node.** The result and the refusal belong to the
node, not the process: a later node start in the same process (the
embedded-library path) runs its own start-up check and its own loop, and the
loop of a stopped node ends with it.

> **As built (2026-11-14; R45.6C.1 – R45.6C.11, T45.23 – T45.31; PR #348).**
> - *Code.* `mm2_main/src/lp_clock_check.rs`: the two keys, the SNTP request
>   and answer, the median, the start decision, the per-node state in the
>   node's context, the gate and the run-time loop. The start-up reads the
>   keys and runs the check in `lp_native_dex.rs` (`lp_init`) after the
>   resolver is installed and before the wallet; the loop is spawned at the end
>   of the start-up and holds a weak reference to the node.
> - *Decision constants.* The limit is `CLOCK_LIMIT_SECS` (10 s) and the default
>   list is `DEFAULT_NTP_HOSTS`. The outcome of R45.6C.6 item 2 has no switch.
> - *Gate.* The refusal is consulted in `ordermatch_trading.rs` at the six
>   places of the Electrum disagreement gate: `buy`, `sell`, the automatic
>   order of the market-maker bot (`lp_auto_buy`), the maker-order creation,
>   and the maker and taker swap starts. A refusal at a swap start is logged as
>   a WARN line with the swap's identifier; the ERROR line is logged once, when
>   the refusal begins. If the state cannot be read, the gate refuses.
> - *By construction, not by a test.* No withdrawal, recovery, refund or
>   cancellation path consults the gate, so none is refused (R45.6C.8); no test
>   runs a withdrawal for it. A running swap resumed at start goes through the
>   swap kick-start, which does not consult the gate either.
> - *Answers.* An answer from another address, or one that is not valid, is
>   ignored and the query waits for a valid one until its 5 s are over. A
>   receive error (for example a port-unreachable report on Windows) ends the
>   query for that server as no answer.
> - *Logging.* The no-answer WARN line of the start counts for the 24 hours of
>   R45.6C.7 item 3.
> - *Tests.* `lp_clock_check_tests.rs`: `t45_23_*` to `t45_31_*`, among them the
>   loopback server tests `t45_31_the_udp_source_talks_to_a_loopback_server` and
>   `t45_31_a_silent_loopback_server_gives_no_answer`. `ordermatch_tests.rs`:
>   `t45_29_a_clock_refusal_refuses_a_new_order_until_a_check_passes`,
>   `t45_29_a_clock_refusal_starts_no_new_maker_swap` and
>   `t45_29_a_clock_refusal_starts_no_new_taker_swap`.

## 45.7 No-Panic-On-Launch Obligation (security/robustness)

R45.7.1 No combination of unset, empty, or unexpected-type configuration fields
or environment variables shall be able to panic or crash the process during
startup. A genuinely unrecoverable launch input (R45.3.2, R45.3.5, R45.4.3,
R45.4.5, R45.5.3, R45.5.5, R45.6B.2) shall produce a clean, structured
configuration error and an orderly non-zero exit, not a panic or an aborted
backtrace.

R45.7.2 This obligation is the launch-time counterpart of the no-panic-via-RPC
obligation bound in Chapter 43 R43.4. Any change to the startup path must
preserve at least this floor.

## 45.8 Tests (test invariants)

T45.1 *No-login launch.* A configuration that omits `passphrase`, omits
`wallet_name`, and configures no hardware-wallet identity — combined with a
valid coins source — MUST start the daemon and reach its identity-free RPC
surface, and MUST NOT refuse the launch.

T45.2 *GUI-style env-only launch.* A launch driven by environment variables for
the coins-list path plus a minimal configuration that omits `passphrase` MUST
start successfully, exercising R45.3.4 and R45.4.1 together.

T45.3 *Plaintext passphrase launch.* A configuration with a string `passphrase`
and no `wallet_name` MUST start with a derived signing identity (R45.4.2).

T45.4 *Unexpected passphrase type.* A `passphrase` set to a number, boolean, or
array MUST refuse the launch with a clean configuration error and MUST NOT
panic (R45.4.5, R45.7.1).

T45.5 *Missing config / coins.* With neither a command-line configuration nor a
readable configuration file, the daemon MUST refuse cleanly; with a
configuration that omits inline `coins` and no readable coins file, the daemon
MUST refuse cleanly (R45.3.2, R45.3.5).

T45.6 *Empty env paths.* Setting the config-path or coins-path environment
variable to an empty string MUST behave as a missing file at that slot
(R45.3.6).

T45.7 *Field defaults.* Omitting each of `netid`, `i_am_seed`, `gui`, `rpcip`,
`rpcport`, and `allow_weak_password` MUST resolve to the bound defaults in
§45.5 and MUST start the daemon.

T45.8 *Bad logging env vars.* An `MM_LOG` value not ending in `.log`, and an
unparsable `RUST_LOG` value, MUST each allow the daemon to start (file logging
disabled / default level), not refuse or panic (R45.6.3, R45.6.4).

T45.9 *Unknown coin-entry key.* A coins list in which one entry carries an
extra top-level key no consumer reads MUST start the daemon and MUST leave that
coin activatable, with the key ignored (R45.3.7). The same list with the entry's
ticker key removed, and with the order-book alias key set to a non-string, MUST
each refuse the launch cleanly instead. The test MUST fail if a strict schema is
introduced that rejects the extra key: that is the regression the rule exists to
prevent, and it would break every node older than the shared coins file it
reads. *(Cleared with R45.3.7 -- see the clearance statement above that rule in
§45.3 and the record in §45.12.)*

T45.10 *Arena limit decision (R45.6A.3, R45.6A.4).* A table-driven test of the
decision from (environment value, configuration value) to (call to make, line
to log) MUST cover at least: nothing set → limit `2` from the default; key `4`
→ limit `4` from the configuration; key `0` → no call, "no limit set"; key
`null` → `2`; environment `3` with key `4` → no call, "left to the
environment"; environment empty with key `4` → `4`; key `"2"` (string), `-1`,
`1.5`, `true`, `2147483648` and `[]` → warning and `2`.

T45.11 *Arena limit call (R45.6A.1, R45.6A.4).* On Linux with glibc a test MUST
call the allocator to set the limit it already has and MUST see success; it
MUST NOT change the arena limit of the test process to a lower value. A failed
call is exercised through the decision function, which returns the warning
without any process-wide effect.

T45.12 *Arena limit in a running daemon (lab).* On Linux with glibc the
allocator statistics of a started daemon MUST show at most 3 arenas with the
default; with the key `0` they MUST show as many arenas as before this section
existed; with `MALLOC_ARENA_MAX` set they MUST follow the variable whatever the
key says. The startup line of R45.6A.5 MUST appear once, naming the matching
source. A 40-minute run of the workload of R45.6A.7 with the default MUST show a
memory growth below 0.3 MB per minute from minute 10.

T45.13 *Invalid key never refuses the launch (R45.6A.4, R45.7.1).* Each invalid
value listed in T45.10 MUST start the daemon.

T45.14 *Startup path report.* With the configuration taken from the command line,
from the default-named file, and from an `MM_CONF_PATH` file, and with coins
inline versus from the default-named file versus from an `MM_COINS_PATH` file,
the report MUST state the actual source of each, MUST show relative paths as
absolute, MUST note an ignored `MM_COINS_PATH` when coins are inline, and MUST
NOT contain any file content or configuration value (R45.6.6). With a
`wss_certs` configuration, the report MUST NOT contain either file's path.

T45.15 *Version line.* A formatter test MUST show, for explicit arguments, the
banner and the second startup line in the forms of R45.6.7, including a
pre-release crate version, an `UNKNOWN` hash and an empty build datetime; a
second test MUST show that the banner produced for the running build contains
the crate version and the short hash of that build, and that the bare short hash
is unchanged as the value the `version` RPC method returns (R45.6.7).

> **Status note (2026-11-28; T45.15; Reloaded-original rule, no corpus input).**
> Under the 2026-11-28 status note of R45.6.7, the formatter test shows both
> startup lines as `<version> DT <build datetime>` after their prefixes,
> including a pre-release crate version, an `UNKNOWN` hash part and an empty
> build datetime. Further tests show that the version of the running build is
> `R<crate version>-<hash part>` with a non-empty hash part of word characters,
> `.` and `-`, and that the startup text and the `version` RPC method carry that
> same string. This replaces the statement that the bare short hash is the value
> the method returns.

T45.16 *Resolver key (R45.6B.2).* A table-driven test of the parsing MUST
cover at least: absent, `null` and `"google"` → Google Public DNS; `"system"` →
the system resolver; `["192.0.2.53"]`, `["192.0.2.53:5353"]`,
`["2001:db8::53"]`, `["[2001:db8::53]"]` and `["[2001:db8::53]:5353"]` → fixed servers with the
right ports, in the given order. Each of `"Google"`, `""`, `"192.0.2.53"` (a
string, not an array), `[]`, `[""]`, `["dns.example.com"]`, `["192.0.2.53:0"]`,
`["192.0.2.53:65536"]`, `[53]`, nine entries, `true`, `5` and `{}` MUST refuse
the launch with a clean configuration error naming the key, and MUST NOT panic
(R45.7.1).

T45.17 *Cache and last known answer (R45.6B.3 to R45.6B.5).* Against a DNS
server run by the test on a loopback address, in the fixed mode:
- an answer with a record lifetime of 0 is served from the cache for 30 s, and
  one with a lifetime of a day is asked again after 1 hour (a test clock or the
  configured bounds may stand in for real time);
- a name the hosts file of the test lists is answered without a query;
- an IP literal makes no query, and `localhost` and `a.localhost` resolve to
  loopback with no query;
- a truncated UDP answer is repeated over TCP, and a first server that does not
  answer is followed by the second;
- with the server stopped after a first answer, a lookup after that answer
  expired returns it and logs the WARN line once; with the server answering
  that the name does not exist, it does not; an answer that expired more than
  24 hours ago is not served;
- a lookup through a server that never answers fails within 15 s, and the
  failure line of R45.6B.6 appears once per name per hour.

T45.18 *Peer-to-peer resolution (R45.6B.9 item 1).* With a test resolver
installed, a dial of `/dns4/<name>/tcp/<port>` reaches the address the name
resolves to; a dial of a name with two addresses, the first unreachable,
connects to the second; a `/dnsaddr` dial fails with its own error; and a WSS
dial to a hostname completes its TLS check against that hostname.

T45.19 *Coin and HTTP(S) resolution (R45.6B.9 items 3 to 5).* With a test
resolver that maps a name to a loopback address, an HTTP(S) request through
the shared client, an Electrum connection (TCP and TLS) and a lightwalletd
connection to that name each reach the loopback server, and each lookup is
counted in `dns.lookups.count`. The TLS cases verify the certificate against
the name, not the address.

T45.20 *Installation (R45.6B.7, R45.6B.8).* A started node logs the startup
line of its mode exactly once. A lookup inside the node before the resolver is
installed fails a debug assertion. A lookup outside the node uses the system
resolver. A second node start in the same process replaces the resolver.

T45.21 *One DNS library (R45.6B.11).* The dependency policy check fails if the
transport library's DNS layer or the unmaintained resolver library returns to
the dependency tree.

T45.22 *Lab (R45.6B.2 to R45.6B.9).* With a lab DNS server that logs every
query and answers one seed name, one RIN Electrum host, one EVM node host and
one lightwalletd host, none of them in the hosts file:
1. default mode, Google unable to answer the lab names: the failure line
   appears, the dials and activations fail and retry, a seed given by IP
   connects, and the lab server logs no query;
2. `"system"` with the system pointed at the lab server: every site resolves
   and connects, and the lab server logs every name;
3. fixed `[<lab server>]`: as in case 2;
4. fixed `[<unreachable address>]`: every site fails and retries, no other
   server is asked, and the failure line appears once per name per hour;
5. last known answer: resolve through the lab server, stop it, and reconnect
   after the answers expired: the last known answer is served with its WARN
   line, and the connection succeeds;
6. an invalid value: the node refuses to start;
7. activation in mode 3 of a UTXO coin over Electrum, an EVM coin, a
   Tendermint coin, a shielded coin over lightwalletd and Solana.

T45.23 *Clock-check keys (R45.6C.2, R45.6C.3).* A table-driven test of the
parsing MUST cover at least: `ntp_servers` absent and `null` → the four default
hosts on port 123; `[]` → off; `["time.example.com"]`,
`["time.example.com:1123"]`, `["192.0.2.1"]`, `["2001:db8::1"]`,
`["[2001:db8::1]"]` and `["[2001:db8::1]:1123"]` → the right hosts and ports, in
the given order. Each of `"pool.ntp.org"` (a string, not an array), `[""]`,
`["time.example.com:0"]`, `["time.example.com:65536"]`, `[123]`, nine entries,
`true`, `5` and `{}` MUST refuse the launch with a clean configuration error
naming the key, and MUST NOT panic. `ntp_required` absent and `null` → `false`;
`true` and `false` as given; `"true"`, `1` and `{}` refuse the launch.

T45.24 *Answer validation and offset (R45.6C.4 items 2 and 3).* On byte
buffers, with no network: an answer built from fixed times gives the offset of
RFC 5905, positive when the local clock is behind; an answer shorter than 48
bytes, in another mode, with a stratum of 0 or 16, with the leap indicator "not
synchronized", with a zero transmit time, or with an originate field that is
not the query's transmit time is not an answer.

T45.25 *Median (R45.6C.4 item 4).* Offsets `[0.1, 0.2, 100]` give 0.2 (one
outlier is outvoted); `[0.1, 0.2, 0.3, 100]` give 0.25; a single answer gives
its own offset.

T45.26 *Start within and above the limit (R45.6C.5, R45.6C.6).* With a stub
time source in place of the servers: offsets of 3 s, −3 s and exactly 10 s pass
and the start goes on with the INFO line; 10.5 s and −10.5 s refuse the start
with an error that names the offset, the direction and the limit, and says that
swaps in progress wait and that setting the clock right is urgent.

T45.27 *Start with no answer (R45.6C.6 item 3).* With a stub that never
answers: `ntp_required` `false` logs the WARN line once and the start goes on;
`true` refuses the start with the same statement about swaps in progress.

T45.28 *Check off (R45.6C.9).* With `ntp_servers` `[]`, the stub receives no
query, at start or later, and the INFO line appears once; with `ntp_required`
`true` as well, the start still goes on.

T45.29 *Refusal while running (R45.6C.7, R45.6C.8).* After a run-time check
fails: `buy`, `sell` and `setprice` are refused with the error of R45.6C.8, and
the maker and taker swap starts are not started; a withdrawal is not refused.
After a later check passes, the same requests are accepted again and the INFO
line appears once. The same holds for no answer with `ntp_required` `true`; with
`false`, no answer refuses nothing.

T45.30 *When the node checks (R45.6C.7 item 1).* With a stub wall clock and
monotonic clock: a tick at which the two moved by the same amount does not
check; a wall-clock jump of 11 s, or a tick that came 61 s late, checks at once;
an hour after the last check, a check runs; during a refusal, checks run every
5 minutes.

T45.31 *No real network.* Every test of this section uses the stub time source
or byte buffers; none sends a packet to a real time server.

## 45.9 Deferred Work

D45.1 A consolidated, typed startup-configuration schema (replacing ad-hoc
per-field access against a loosely-typed JSON document) is deferred. This
chapter binds the external tolerance contract; a typed loader may be introduced
later provided it preserves every outcome bound in §45.4–§45.6.

D45.2 A launch-time "configuration lint" that warns (without refusing) on
suspicious-but-tolerated inputs — for example an empty seed set on a non-seed
node, or a `gui` value that is present but not a string — is deferred as an
operator-experience enhancement.

D45.3 Sizing the worker threads of the daemon's three executors (two
multi-threaded runtimes and the async-std executor, each started with one
worker per core) explicitly, instead of one per core each, is deferred. It
would reduce threads and stacks on many-core hosts and is independent of
R45.6A.

D45.4 Measuring the arena limit under activation and swap workloads (start-up
time of a UTXO set, an EVM coin with tokens and a shielded coin; swap
completion; latency of the query methods under order updating) and re-checking
the default of `2` against them was done on 2026-11-03 (R45.6A.8): the default
stands. A shielded swap was not run and a swap set larger than one per pair and
arm was not measured.

D45.5 A 3-hour run at about 20 order updates per second, with and without the
limit, to learn whether the growth without the limit levels off, was done on
2026-11-03 as two 6.5-hour runs (R45.6A.8): both settings levelled off at that
load on the 8-core setting.

D45.6 Bringing the remaining lookups under R45.6B is deferred to the next
batch: Sia (its HTTP client sits in a sidecar library), the WalletConnect relay
connection, Lightning peer addresses (resolved today while a configuration
value is read, so the lookup must move to the moment of connecting) and the
statistics method's address conversion. Until then they use the system
resolver, and the operator documentation says so.

D45.7 Encrypted DNS (DNS over HTTPS or over TLS) for the Google and fixed modes
is deferred. It is a plan row without an effort estimate.

D45.8 *Library choice (decided 2026-11-03, maintainer decision).* The Google
and fixed modes are built on the message crate of the hickory DNS project
(`hickory-proto`, the 0.26 line) and the runtime's own UDP and TCP sockets, not
on its resolver crate. That resolver crate, from the 0.25 line on, depends on a cache crate
with files under Apache-2.0 only, which LEGAL/LICENSING-POLICY.md §4 does not
accept as a new dependency of the GPL-2.0-only combined work. Its 0.24 line has
no such dependency, but it carries an advisory that is fixed only in 0.26 and
gets no further fixes. The node therefore keeps its own cache (R45.6B.4), its
own reading of the hosts file (R45.6B.3 item 2), the server order and the TCP
retry on truncation (R45.6B.3) on top of that crate. Moving to the resolver
crate is deferred until it drops that dependency.

## 45.10 External References

- KomodoPlatform Komodo DeFi Framework documentation — *Configure the
  KDF/MM2 JSON* and the API walkthrough — for the operator-facing meaning of
  `passphrase`, `coins`, `rpc_password`, `netid`, `gui`, `rpcip`/`rpcport`,
  `i_am_seed`, `seednodes`, `dbdir`, and `allow_weak_password`, and for the
  environment variables `MM_CONF_PATH`, `MM_COINS_PATH`, and `MM_LOG`.
- The daemon's own `--help` / `-h` output, which documents the same
  configuration fields and environment variables and marks `rpc_password` as
  derivable from the passphrase when unset.
- Chapter 02 (baseline state) §2.11 — the bound two-file configuration surface
  (`MM2.json`, `coins`) and its status as a public interoperability contract.
- Chapter 06 (network-id and seed-node decoupling) — the `netid` and
  `seednodes` accessor semantics referenced in §45.5.
- Chapter 07 (wallet lifecycle) — the named-wallet startup handshake (§7.8)
  that owns the `wallet_name` / `wallet_password` identity path referenced in
  §45.4.4.
- Chapter 43 (daemon RPC dispatcher) — the `rpc_password` strength policy
  (§43.3.2) and the no-panic-via-RPC obligation (§43.4) referenced in §45.5.2
  and §45.7.
- Chapter 57 (EVM fee inputs) §57.5 — the per-coin gas-limit configuration
  blocks, whose own unknown-member tolerance (R57.5.1) and type-rejection
  behaviour are the nested-object instance of the coin-entry rule bound in
  R45.3.7.
- The public third-party coins-configuration file, consumed concurrently by
  nodes of many versions, which is the interoperability setting R45.3.7
  exists to protect.

## 45.11 Upstream Divergence (informative)

> **Upstream divergence (informative).** The active reloaded tree currently
> refuses to start when `passphrase` is absent and no hardware-wallet identity
> is configured, treating a missing passphrase as a fatal "field not found"
> condition. Upstream and the public documentation treat a missing passphrase
> as a supported *no-login* start. This chapter binds the upstream-compatible
> tolerant behaviour (§45.4.1) so the binary remains launch-interchangeable with
> GLEEC-era / upstream nodes and with GUI wallets that drive the daemon with
> only environment variables and a minimal, passphrase-free configuration.

> **Upstream divergence (informative).** An out-of-range `netid` is handled in
> some upstream lineages by aborting the process abruptly. This chapter binds a
> clean configuration-error refusal instead (§45.5.3, §45.7.1), consistent with
> the no-panic-on-launch obligation; the externally observable result (the node
> does not run on an invalid network id) is unchanged.

> **Upstream divergence (informative).** The reference resolves seed names
> through Google Public DNS (chapter 28) and, as far as the source inherited at
> the anchor shows, every other name (coin servers, HTTP(S) services,
> lightwalletd) through the operating system's resolver. It has no setting for
> either. With `dns_resolver` absent, this node resolves every name
> through Google Public DNS, so coin servers and services diverge. With
> `"system"`, every name goes through the operating system's resolver, so coin
> servers match the reference and seeds diverge. No value reproduces the
> reference's mix; the maintainer chose one resolver for all names (§45.6B).

## 45.12 Provenance Footer

- *Inputs consulted for this chapter:* the bound configuration surface of
  Chapter 02 §2.11; the network/seed accessors referenced from Chapter 06; the
  named-wallet startup handshake of Chapter 07 §7.8; the RPC authentication and
  password-policy bindings of Chapter 43 §43.3–§43.4; the daemon `--help`
  configuration/environment documentation; and the public KomodoPlatform KDF
  configuration and API-walkthrough documentation.
- *Permitted-input classes used:* reloaded source and sibling-chapter bindings;
  chapter-bound configuration field names and environment-variable names
  introduced here as the public launch/config contract; default values and
  start-versus-refuse semantics stated abstractly; public project
  documentation.
- *Sibling chapters cross-referenced:* Chapter 02, Chapter 06, Chapter 07,
  Chapter 43, Chapter 57.
- *Section 45.6A (arena limit):* Reloaded-original, written from our own
  measurements (R45.6A.7) and the documentation of the system allocator; no
  reference material was consulted for it.
- *Addition R45.6.6 / T45.14 (startup path report) and R45.6.7 / T45.15 (version line):* two KDF Reloaded original
  operator-diagnostics requirements, authored independently from this
  repository's code and public documentation, without consulting the forbidden
  corpus.
- *Section 45.6B (hostname resolution):* Reloaded-original, written from the
  maintainer's decisions of 2026-11-02 and 2026-11-03, this repository's own
  source, the licenses and advisories of the candidate DNS crates, and the
  documentation of the DNS library and of Google Public DNS; no reference
  material was consulted for it. Its one statement about the reference, that
  seed names are resolved through Google Public DNS, restates chapter 28's
  reference note after R8c's rationale, item 4, which has passed the KDF Dirty
  Gate. The statement that the reference resolves other names through the
  operating system restates this repository's own source as inherited at the
  anchor; later reference releases were not examined for it.
- *Clean-side addition of 2026-12-13 (PR #617):* the status note after
  R45.6B.2, on the default of `dns_resolver`. Reloaded-original; it records
  the maintainer's decision of 2026-12-13; its inputs are field reports of a
  node that resolved no name on a VPN and this repository's code and
  documents. Its statements about the reference restate the divergence note
  of §45.11 with the two values exchanged; no reference input and no
  forbidden-class input; no sentence of the chapter is changed.
- *Clean-side addition of 2026-12-14 (PR #623):* the status note after
  R45.6B.2 on lookups through the operating system's name-lookup service
  (bound, one lookup per name, one retry), with the tests T45.32 to T45.36.
  Reloaded-original; it records the maintainer's decision of 2026-12-14; its
  inputs are a field report of names that a node could not resolve, runs on
  this project's own host and this repository's code and documents. No
  reference input and no forbidden-class input; no sentence of the chapter is
  changed.
- *Section 45.6C (clock check against time servers):* Reloaded-original,
  written on 2026-11-14 from the maintainer's order of that day, this
  repository's own source (chapter 28 RP2 and the version-2 swap started-at
  comparison as implemented here, and the refusal places of chapter 38 R38.6.4o
  item 12), and the public NTP and SNTP specifications (RFC 5905, RFC 4330); no
  reference material was consulted for it, and it makes no statement about the
  reference.
- *Author of this chapter:* clean-room driving-spec working set.
- *Forbidden corpus:* consulted only to recover the externally observable
  startup tolerance contract (which unset/empty/unexpected inputs start the
  daemon, in what mode, and which refuse), and -- for R45.3.7 and T45.9, under
  the chapter-01 two-team workflow of §1.4A and at the GLEEC KDF public release
  designations `v3.0.0-beta` and `v2.6.0-beta` -- the coins-list entry's
  tolerance of an unrecognised key. No private identifiers, function
  bodies, control flow, or error/log string literals were carried across; all
  behaviour is restated as functional requirements. R45.3.7 and T45.9 have
  passed KDF Dirty Gate clearance, as their derivation record in §45.3 states
  and as the item below records; that item also records the one element of the
  attestation that is a gap.
- *Dirty Gate clearance (chapter 01 T1, R40, R43) for R45.3.7 and T45.9:* the
  forbidden-class-sourced material this item covers is exactly what the
  derivation record in §45.3 names: R45.3.7 and T45.9. The two
  external-reference entries added in §45.10 were inside the gated extent too,
  but they only name R45.3.7 and the public coins-configuration file and carry
  no fact beyond what that rule states, so they are not separately consulted
  material. The rule and the test were authored by the KDF Spec Reader under
  the two-team procedure of chapter 01 §1.4A and **passed the KDF Dirty Gate**
  on 2026-10-24: PASS, discretionary-expression measure 0.01, finding list
  empty, and accordingly no remedy class for any line or for the candidate as
  a whole. That was the first gate pass on this material; no earlier verdict
  for it exists or was relayed. The clearance is therefore **complete and not
  pending**, and R40 withholds nothing in it. This item is written on the
  clean side from the verdict, which reached the clean side as relayed text
  rather than as a gate-written file; that is record-keeping and adds no
  chapter content.

  **Only the named material was gated.** The rest of this chapter was not
  re-examined, and the first clause of the *Forbidden corpus* item above --
  the externally observable startup tolerance contract this chapter rests on
  elsewhere -- keeps the position it already had. This pass neither extends to
  it nor reopens it.

  *Which parts carry an inline pointer to this item, and why those.* R45.3.7
  carries the clearance statement at the point the material appears (R40), and
  T45.9 carries a one-line pointer back to it, because those two are the
  numbered, rule-bearing and test-bearing text an implementer codes from and
  they sit among R- and T-numbers that have stood in this chapter through
  earlier revisions, which is the case in which long-settled requirement and
  newly-cleared requirement are easiest to confuse. Nothing else carries a
  pointer, and that is a scope judgment rather than an oversight: the two
  §45.10 entries are external-reference citations that bind nothing and name
  R45.3.7 as the rule they serve, §45.11's divergence note was not part of the
  candidate, and every other section of this chapter rests on the position the
  item above already records. §45.12 is where the record lives and carries
  none.

  The three elements of the R39 scope attestation, carried forward here in
  corpus-free terms as chapter 01 T1 requires. One of the three is incomplete,
  and it is recorded as a gap rather than completed from elsewhere:

  - *Extent.* The forbidden-class material corresponding to the subject matter
    this chapter names in its own terms: the startup read of the resolved coin
    registry -- how a registry entry is consumed key by key by each consumer,
    what becomes of a top-level key no consumer reads, the equivalent case
    inside a recognised nested object, the distinction between an unrecognised
    key and a recognised key of the wrong type, and the whole-list read the
    order-matching subsystem performs at launch together with the two entry
    keys that read requires. Quantity examined: **one file** read in
    substance, together with token-level searches across the startup and
    order-matching file set, of the order of five files. Reference
    designation: the publicly published release designation `v3.0.0-beta`.
    **The record is no more precise than that designation** -- no post-anchor
    commit identifier, no branch state and no location within the compared
    material is given (chapter 01 R11 and the reference-version limit of
    §1.7).

    **The gap in this element, left visible rather than completed.** The
    derivation record in §45.3 establishes its facts at two designations and
    asserts that they agree. This clearance reached material at one of them
    only: no material at the `v2.6.0-beta` designation was available to the
    pass, so **the asserted agreement between the two designations is not
    attested here**. The element is incomplete rather than approximated, and
    chapter 01 T1 is satisfied by saying so -- a completed clearance statement
    carries the three elements **or** states that an element is not recorded.
    Nothing in this clearance supports the legacy-cross-check half of the
    derivation record: that half rests on the Spec Reader's record alone, and
    this item neither confirms nor contradicts it. Whether either designation
    is a publicly published release designation of the kind R11's carve-out
    admits is a separate question, checkable on the clean side against public
    release records, and is not answered here.

  - *Method.* **Combined.** Reading, together with a mechanical token
    comparison: the extent was fixed by a line-level comparison of this
    chapter against the branch tip so that only added and modified lines were
    judged, and every quoted token on an added line was then extracted
    mechanically and put through the forced-versus-free test individually. No
    aggregate match-density judgment was used or admitted. **This
    repository's own clean-room gate tooling under `tools/` was not applicable
    and was not run:** the added material embeds no code block and that
    tooling's test is defined over source-file bodies, so the instrument had
    no operand. The absence is stated so that it is visible rather than
    implied.

  - *Measure.* **0.01** on the discretionary-expression basis -- the same
    figure the leak report carries, not a second one -- read against the
    standard that a measure at or near zero passes only if, in addition, no
    added line falls into any leak category, one item of genuine discretionary
    expression being enough to fail a candidate however much legitimately
    dictated content surrounds it. The added material quotes no identifier at
    all from the compared surface: it states both load-bearing entry keys by
    their function rather than by name, so the measured set is effectively
    empty and the figure is a floor rather than the measurement of a residue.
    With the finding list empty, no added line was classified into any leak
    category -- no private identifier, no body or control-flow transcription,
    no error or log literal, no internal module tree, and no internal test
    identifier.

- *Scoped addition (2026-11-18, Spec Reader round 0.5.0-12) -- §45.3A (R45.3A.1 -- R45.3A.4) and the status note at the head of this
  chapter; cleared together with chapter 37 §37.5.11. No other text of this
  chapter was changed.*
  **KDF Dirty Gate: PASS on 2026-11-18, measure 0.03, no findings** (chapter
  01 R40; the attestation closes this item). *Inputs:* as the clearance
  block of the section states them.
  *Dirty Gate clearance (chapter 01 T1, R40):* PASS, 2026-11-18, measure
  0.03, no leak findings. *Extent:* the UTXO header reads for every family,
  the transaction reader and writer including the special-transaction
  payload, the choice of lock-time and sequence for claims and refunds, the
  median-time query, refund readiness and the errors of the version-two
  history, at the rows `v2.6.0-beta`, `v3.0.0-beta`, `main (as of
  2026-10-07)` and `add-krgn-chain-variant (as of 2026-04-18)`.
  *Clean-side form edit at clearance, on the gate's advice:* the citation of
  the coins-registry pull request in the clearance block carries the chapter
  01 R14 form (repository and earliest commit). No row was added to chapter
  02 §2.15A for it: a sibling-repository citation under chapter 01 R14 is the
  second place chapter 02 R13 admits for a sibling commit identifier. No
  other gated sentence was changed.
